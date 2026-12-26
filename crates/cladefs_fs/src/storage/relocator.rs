// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What relocates for a cell (doc-27): the cell's writer asks the block device over it to empty the
//! extents of its sparse segments (`local_cell::Relocation`), as only the block device knows which
//! of their blocks are live, and a [`Relocator`] of whoever opened the block device has it do so
//! ([`BlockDevice`]'s module docs, Relocating): it reads what that takes beside whatever its user
//! does with the block device, and has what is live written again between its flushes.
//!
//! A block device whose extents a guest's window maps may not free them until the window maps what
//! replaced them. Its user does that ([`Relocator::start_with`], [`relocate`], [`free_dying`]):
//! `cladefsd`'s `BLOCK_ATTACH` images and DAX disks.

use anyhow::{Context as _, Error};
use block_device::{BlockDevice, Relocated, Relocating, Unflushed};
use cladefs_core::OpenCell;
use local_cell::Relocations;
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
        Self::start_with(cell, blocks, move |blocks, relocating, _| async move {
            let free = free_dying(&blocks);
            relocate(&blocks, relocating, unflushed, free).await.map(Some)
        })
    }

    /// As [`Relocator::start`], but that `empty` has the block device relocate what it is given, and
    /// free what is dying ([`relocate`]); or answers none, which leaves it for the cell's next
    /// round. The relocator stops only once it returns, soon after it is told to.
    ///
    /// No commit but the block device's own falls in with what `empty` does
    /// ([`OpenCell::hold_relocations`]).
    pub fn start_with<F, E>(
        cell: &OpenCell,
        blocks: &Arc<BlockDevice>,
        empty: F,
    ) -> Result<Self, Error>
    where
        F: Fn(Arc<BlockDevice>, Relocating, Stopping) -> E + Send + Sync + 'static,
        E: Future<Output = Result<Option<Relocated>, Error>> + Send,
    {
        let runtime = cladefs_core::bucket::bucket_runtime_on(&cell.host)
            .context("the runtime to relocate on")?;
        let (stop, stopping) = watch::channel(false);
        let (ending, ended) = oneshot::channel();
        let (requests, blocks) = (cell.relocations(), Arc::downgrade(blocks));
        let run = Run { turn: cell.relocating(), empty, stopping: Stopping(stopping) };
        runtime.spawn(async move {
            run.serve(requests, &blocks).await;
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

/// A [`Relocator`]'s task.
struct Run<F> {
    /// The cell's, held while anything is relocated.
    turn: Arc<tokio::sync::Mutex<()>>,
    empty: F,
    stopping: Stopping,
}

impl<F, E> Run<F>
where
    F: Fn(Arc<BlockDevice>, Relocating, Stopping) -> E,
    E: Future<Output = Result<Option<Relocated>, Error>>,
{
    async fn serve(mut self, mut requests: Relocations, blocks: &Weak<BlockDevice>) {
        loop {
            let request = tokio::select! {
                biased;
                () = self.stopping.stopped() => return,
                request = requests.next() => request,
            };
            let (Some(request), Some(blocks)) = (request, blocks.upgrade()) else { return };
            let relocating = blocks.relocating(request.extents.clone());
            let emptied = self.relocate(&blocks, relocating).await;
            match emptied {
                Ok(Some(written)) => request.done(Ok(written)),
                // Not done, and the request dropped: its round asks for no more.
                Ok(None) => {}
                Err(error) => request.done(Err(error)),
            }
            if blocks.is_failed() {
                return;
            }
        }
    }

    /// Has `blocks` empty what is `relocating`, reading what that takes as it says, and waiting for
    /// its user to flush its changes if it is to: the bytes written, or none if it did not in time,
    /// or takes no more.
    async fn relocate(
        &mut self,
        blocks: &Arc<BlockDevice>,
        mut relocating: Relocating,
    ) -> Result<Option<u64>, Error> {
        let (wait, most) = BUSY;
        let mut waited = 0;
        loop {
            let tried = {
                let _turn = tokio::select! {
                    biased;
                    () = self.stopping.stopped() => return Ok(None),
                    turn = self.turn.lock() => turn,
                };
                (self.empty)(Arc::clone(blocks), relocating, self.stopping.clone()).await?
            };
            // Its turn over, for others meanwhile.
            relocating = match tried {
                Some(Relocated::Emptied(written)) => return Ok(Some(written)),
                Some(Relocated::Unread(mut lacking)) => tokio::select! {
                    biased;
                    () = self.stopping.stopped() => return Ok(None),
                    read = blocks.read_relocating(&mut lacking) => {
                        read.context("reading what is live")?;
                        lacking
                    }
                },
                Some(Relocated::Busy(again)) if waited < most => {
                    bucket_cell::buggify::probe("relocation_waits_for_a_flush");
                    waited += 1;
                    tokio::select! {
                        biased;
                        () = self.stopping.stopped() => return Ok(None),
                        () = tokio::time::sleep(wait) => again,
                    }
                }
                Some(Relocated::Busy(_)) | None => return Ok(None),
            };
        }
    }
}

/// Has `blocks` empty what is `relocating` ([`BlockDevice::relocate`]), and, unless it is to be
/// tried again, runs `free`, which frees what is dying then ([`free_dying`]), and commits that: if it
/// failed too, unless the block device did, as it freed what it wrote before. `free` failing is
/// logged alone: what was written is, and the extents stay dying, named by the image's root, for a
/// later flush or relocation to free.
pub async fn relocate(
    blocks: &Arc<BlockDevice>,
    relocating: Relocating,
    unflushed: Unflushed,
    free: impl Future<Output = Result<(), Error>>,
) -> Result<Relocated, Error> {
    let relocated = write_again(blocks, relocating, unflushed).await;
    let again = matches!(relocated, Ok(Relocated::Busy(_) | Relocated::Unread(_)));
    if !again && !blocks.is_failed() {
        if bucket_cell::buggify!() {
            // A crash finds them dying, named by the root alone.
            bucket_cell::buggify::probe("relocated_not_freed_yet");
            tokio::time::sleep(BUSY.0).await;
        }
        if let Err(error) = free.await {
            log::warn!("cladefs: freeing what was relocated, left for later: {error:#}");
        }
    }
    relocated
}

/// [`BlockDevice::relocate`], from a task.
async fn write_again(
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
    freed.context("freeing what is dying")
}
