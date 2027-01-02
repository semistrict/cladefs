// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The commits a lost writer's backup peer holds, made again in the cell opened from the bucket
//! ([`crate::peer_wal::Takeover`]): ordinary commits, each of what its writer's was, of its number
//! and its tag, whose flushes wait for no disk, as the peer has them until the bucket does.
//!
//! The cell is nobody's until it has them all ([`Replay::finish`]). Closed before, or dropped, it
//! leaves nothing in its directory: a log of some of them, found by a later opening here, would
//! bring back what the cell moved on without.

use super::*;
use crate::layout::KINDS;
use std::sync::atomic::Ordering;

/// How many bytes of commits are made before a flush records them.
const FLUSHED_AT_ONCE: u64 = 1 << 20;

/// What a commit's record takes, whatever it seals: so that commits of little are flushed too.
const RECORD: u64 = 4 << 10;

/// The cell, taking the commits that the writer of an epoch before made after its last.
pub(crate) struct Replay<'a, D: Dir> {
    cell: &'a LocalCell<D>,
    /// The bytes of the commits made since the last flush.
    unflushed: u64,
}

impl<D: Dir> LocalCell<D> {
    /// Has the cell, just opened from the bucket, take the commits that the writer of epoch
    /// `writer` made after its last.
    pub(crate) fn replay(&self, writer: u64) -> Replay<'_, D> {
        self.taking_over.store(true, Ordering::Release);
        self.lock().segments.commits_of(Some(writer));
        Replay { cell: self, unflushed: 0 }
    }

    /// Whether the cell is taking a lost writer's commits still ([`LocalCell::replay`]).
    pub(super) fn is_taking_over(&self) -> bool {
        self.taking_over.load(Ordering::Acquire)
    }

    /// Removes the files of all that the cell holds here, its takeover cut short: it was opened
    /// with no log, so that they are all of commits made again.
    pub(super) fn remove_all(&self) {
        for kind in KINDS {
            let dir = cell_dir(kind, self.cell.id);
            match self.dir.list(&dir) {
                Ok(names) => self.remove(names.into_iter().map(|name| format!("{dir}/{name}"))),
                Err(err) => log::warn!("extent store: failed to list {dir}: {err}"),
            }
        }
    }
}

impl<D: Dir> Replay<'_, D> {
    /// The next commit seals `extent`, of `len` bytes, those that `fill(at, buf)` gives at `at`.
    pub async fn extent(
        &mut self,
        extent: ExtentId,
        len: u64,
        fill: impl FnMut(u64, &mut [u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let held = match self.cell.writable()?.life(extent) {
            Life::Held(entry) => Some(entry.len()),
            _ => None,
        };
        if let Some(held) = held {
            // Its writer moved it out of a sparse segment, which the cell may read it in still.
            ensure!(held == len, "{extent:?}, of {held} bytes, is moved as one of {len}");
            return Ok(());
        }
        // Its commit may set the capacity that has room for it, and checks that.
        let _room = self.cell.stage_capacity_growth(u64::MAX)?;
        let piece = extent_frame::PART as usize;
        self.cell.try_write_with(extent, 0, len, piece, fill).await?;
        self.unflushed = self.unflushed.saturating_add(len);
        Ok(())
    }

    /// Makes commit `commit`, its tag, of `contents`, the extents it seals given
    /// ([`Replay::extent`]).
    pub async fn commit(&mut self, commit: u64, contents: &Contents) -> Result<(), Error> {
        let Self { cell, .. } = *self;
        host_fs::blocking_async(|| {
            contents.frees.iter().try_for_each(|&extent| cell.free(extent))?;
            let mut state = cell.writable()?;
            state.next_sequence = state.next_sequence.max(contents.next_sequence);
            Ok::<_, Error>(())
        })
        .await?;
        let (root, capacity) = (contents.root.as_deref(), contents.capacity);
        match contents.versions[..] {
            [] => {
                let committing = cell.acquire_committing().await?;
                cell.commit_locked(&committing, root, capacity).await?;
            }
            [cut] => {
                ensure!(root.is_none(), "the commit of version {} sets a root", cut.id);
                cell.commit_version_inner(cut, true, capacity).await?;
            }
            _ => bail!("a commit cuts {} versions", contents.versions.len()),
        }
        let (made, number) = (cell.last_commit()?, epoch_of(commit));
        ensure!(made == number, "commit {number} of cell {} made again as {made}", cell.cell);
        self.unflushed = self.unflushed.saturating_add(RECORD);
        if self.unflushed >= FLUSHED_AT_ONCE {
            cell.flush().await?;
            self.unflushed = 0;
        }
        Ok(())
    }

    /// The cell has every commit there was, and is its new writer's to use: but for the last, if
    /// its parts didn't all come, which was answered to nobody, and goes.
    pub async fn finish(self) -> Result<(), Error> {
        let Self { cell, .. } = self;
        let unended = {
            let mut state = cell.writable()?;
            state.segments.commits_of(None);
            let begun = !state.uncommitted.is_quiet() || state.segments.has_full();
            begun.then(|| state.uncommitted.open_extents())
        };
        if let Some(extents) = unended {
            host_fs::blocking_async(|| {
                extents.into_iter().try_for_each(|extent| cell.free(extent))
            })
            .await?;
            // Of nothing, and the new writer's own: it closes the segments that the parts filled,
            // without which the cell would not be at rest.
            cell.commit_ordered(None).await?;
        }
        // For the uploader at once: no peer is attached until the bucket has them all.
        cell.start_close_for_upload(false).await?;
        cell.flush().await?;
        cell.taking_over.store(false, Ordering::Release);
        Ok(())
    }
}
