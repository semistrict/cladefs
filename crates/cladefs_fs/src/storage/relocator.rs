// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What relocates for a cell (doc-27): the cell's writer asks the block device over it to empty the
//! extents of its sparse segments (`local_cell::Relocation`), as only the block device knows which
//! of their blocks are live, and a [`Relocator`] of whoever opened the block device has it do so
//! ([`BlockDevice`]'s module docs, Relocating): it reads what is live in them beside whatever its
//! user does with the block device, and writes that again between its flushes.
//!
//! A block device whose extents a guest's window maps may not free them until the window maps what
//! replaced them. Its user does that ([`Relocator::start_with`], [`relocate`], [`free_dying`]):
//! `cladefsd`'s `BLOCK_ATTACH` images and DAX disks.

use anyhow::{Context as _, Error};
use block_device::{BlockDevice, Relocated, Relocating, Unflushed};
use cladefs_core::OpenCell;
use local_cell::{Relocation, Relocations};
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::{oneshot, watch};

/// How long it waits for a block device's user to flush what changed before it tries again, and how
/// often it does before it leaves the rest for the cell's next round.
const BUSY: (Duration, u32) = (Duration::from_millis(20), 50);

/// A task that relocates for a cell over a block device, until stopped or dropped: declared before
/// the block device in what holds both.
pub struct Relocator {
    stop: watch::Sender<bool>,
    /// Done once the task holds nothing of the block device any more.
    ended: Mutex<Option<oneshot::Receiver<()>>>,
}

/// Whether a [`Relocator`] is to stop.
#[derive(Clone)]
pub struct Stopping(watch::Receiver<bool>);

impl Stopping {
    /// Resolves once it is. May be dropped, and awaited again.
    pub async fn stopped(&mut self) {
        // An error is its sender dropped: the relocator.
        let _ = self.0.wait_for(|stop| *stop).await;
    }
}

impl Relocator {
    /// Relocates for `cell` over `blocks`, the block device it is written through, whose dying
    /// extents may be freed whenever nothing pins them, doing with what its user has not flushed as
    /// `unflushed` says.
    pub fn start(
        cell: &OpenCell,
        blocks: &Arc<BlockDevice>,
        unflushed: Unflushed,
    ) -> Result<Self, Error> {
        Self::start_with(cell, blocks, move |blocks, relocating, stopping| {
            empty(blocks, relocating, unflushed, stopping)
        })
    }

    /// As [`Relocator::start`], but that `empty` has the block device relocate what was read, if
    /// anything is live, and free what is dying: the bytes written to, or none if it did not,
    /// which leaves it for the cell's next round. The relocator stops only once it returns, soon
    /// after it is told to.
    pub fn start_with<F, E>(
        cell: &OpenCell,
        blocks: &Arc<BlockDevice>,
        empty: F,
    ) -> Result<Self, Error>
    where
        F: Fn(Arc<BlockDevice>, Option<Relocating>, Stopping) -> E + Send + Sync + 'static,
        E: Future<Output = Result<Option<u64>, Error>> + Send,
    {
        let runtime = cladefs_core::bucket::bucket_runtime_on(&cell.host)
            .context("the runtime to relocate on")?;
        let (stop, stopping) = watch::channel(false);
        let (ending, ended) = oneshot::channel();
        let (requests, blocks) = (cell.relocations(), Arc::downgrade(blocks));
        runtime.spawn(async move {
            run(requests, &blocks, empty, Stopping(stopping)).await;
            drop(ending);
        });
        Ok(Self { stop, ended: Mutex::new(Some(ended)) })
    }

    /// Stops it, and waits until it holds nothing of the block device any more, which may be closed
    /// then: for a relocation's commit under way, but for no read of one, which may wait for the
    /// bucket.
    pub async fn stop(&self) {
        if let Some(ended) = self.stopping() {
            // Dropped, never sent: it ended.
            let _ = ended.await;
        }
    }

    /// [`Relocator::stop`], blocking the thread.
    #[cfg(not(madsim))]
    pub fn stop_blocking(&self) {
        futures::executor::block_on(self.stop());
    }

    /// Tells it to stop: what to wait for, unless waited for already.
    fn stopping(&self) -> Option<oneshot::Receiver<()>> {
        self.stop.send_replace(true);
        self.ended.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl Drop for Relocator {
    /// Stops it, so that whoever drops the block device next is the last to hold it, and closes its
    /// cell, not a task of the bucket's runtime.
    fn drop(&mut self) {
        #[cfg(not(madsim))]
        self.stop_blocking();
        // A simulated host's is a task's to stop first (`Relocator::stop`).
        #[cfg(madsim)]
        drop(self.stopping());
    }
}

async fn run<F, E>(
    mut requests: Relocations,
    blocks: &Weak<BlockDevice>,
    empty: F,
    mut stopping: Stopping,
) where
    F: Fn(Arc<BlockDevice>, Option<Relocating>, Stopping) -> E,
    E: Future<Output = Result<Option<u64>, Error>>,
{
    loop {
        let request = tokio::select! {
            biased;
            () = stopping.stopped() => return,
            request = requests.next() => request,
        };
        let (Some(request), Some(blocks)) = (request, blocks.upgrade()) else { return };
        let read = tokio::select! {
            biased;
            () = stopping.stopped() => return,
            read = blocks.read_relocating(&request.extents) => read,
        };
        let emptied = match read {
            Ok(read) => empty(Arc::clone(&blocks), read, stopping.clone()).await,
            Err(error) => Err(error.context("reading what is live")),
        };
        answer(request, emptied);
        if blocks.is_failed() {
            return;
        }
    }
}

fn answer(request: Relocation, emptied: Result<Option<u64>, Error>) {
    match emptied {
        Ok(Some(written)) => request.done(Ok(written)),
        // Not done, and the request dropped: its round asks for no more.
        Ok(None) => {}
        Err(error) => request.done(Err(error)),
    }
}

/// Relocates, waiting for the block device's user to flush its changes if `unflushed` says so, and
/// frees what is dying.
async fn empty(
    blocks: Arc<BlockDevice>,
    relocating: Option<Relocating>,
    unflushed: Unflushed,
    mut stopping: Stopping,
) -> Result<Option<u64>, Error> {
    let mut written = 0;
    if let Some(mut relocating) = relocating {
        let mut waits = 0;
        written = loop {
            match relocate(&blocks, relocating, unflushed).await? {
                Relocated::Emptied(written) => break written,
                Relocated::Busy(again) => relocating = again,
            }
            bucket_cell::buggify::probe("relocation_waits_for_a_flush");
            let (wait, most) = BUSY;
            if waits == most {
                return Ok(None);
            }
            waits += 1;
            tokio::select! {
                biased;
                () = stopping.stopped() => return Ok(None),
                () = tokio::time::sleep(wait) => {}
            }
        };
    }
    if bucket_cell::buggify!() {
        // A crash finds them dying, named by the root alone.
        bucket_cell::buggify::probe("relocated_not_freed_yet");
        tokio::time::sleep(BUSY.0).await;
    }
    free_dying(&blocks).await?;
    Ok(Some(written))
}

/// [`BlockDevice::relocate`], from a task.
pub async fn relocate(
    blocks: &Arc<BlockDevice>,
    relocating: Relocating,
    unflushed: Unflushed,
) -> Result<Relocated, Error> {
    #[cfg(not(madsim))]
    let relocated = {
        let blocks = Arc::clone(blocks);
        // cladefs: outside the simulation: the block device's own, blocking.
        tokio::task::spawn_blocking(move || blocks.relocate(relocating, unflushed)).await?
    };
    #[cfg(madsim)]
    let relocated = blocks.relocate_async(relocating, unflushed).await;
    relocated.context("writing what is live again")
}

/// [`BlockDevice::free_dying`], from a task.
pub async fn free_dying(blocks: &Arc<BlockDevice>) -> Result<(), Error> {
    let cancel = std::sync::atomic::AtomicBool::new(false);
    #[cfg(not(madsim))]
    let freed = {
        let blocks = Arc::clone(blocks);
        // cladefs: outside the simulation: the block device's own, blocking.
        tokio::task::spawn_blocking(move || blocks.free_dying(&cancel)).await?
    };
    #[cfg(madsim)]
    let freed = blocks.free_dying_async(&cancel).await;
    freed.context("freeing what was relocated")
}
