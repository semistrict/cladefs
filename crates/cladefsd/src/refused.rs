// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Commits of a disk's image its client was answered for, on their way to the cell, that the cell
//! refuses (boards 19753 and 19855).
//!
//! A block image's queue ([`crate::wire::server`]) and a VM's `F_DISK`s' (`memory_backend`) answer an
//! `Ordered` commit before the cell has it. Refused by a disk in trouble, full or failing for a
//! moment, it is tried again for as long as its client is there, whose disk would be of no use to it
//! without. They ask here whether and why ([`Refusals`]), so that both hold on to a commit as long.
//!
//! Its client gone, a commit refused is dropped, as a crash would have it: `Ordered` promises that a
//! commit survives what leaves the daemon alive and its disk working, no more.

use block_device::BlockDevice;
use cladefs_core::Errno;
use cladefs_core::open_cell::{FLUSH_RETRY_FIRST, FLUSH_RETRY_MOST, OpenCell, is_cell_full};
use std::time::Duration;

/// How long a batch is tried again that the cell itself has no room for, once no uploads are under
/// way to make some: nothing else of the image's can, as all of it waits behind the batch, and the
/// cell could never close. A disk that is full is waited for, and so is a tenant's limit.
const FULL_CELL_TRIES: Duration = Duration::from_secs(5);

/// How long no upload ends before those that are to make room for a batch are taken to be stalled, as
/// the bucket is out of reach, and what waits behind the batch is told that there is no room.
const UPLOADS_STALLED_AFTER: Duration = Duration::from_secs(5);

/// How long a disk refuses a batch before that is no blip, and what waits behind it is told: as long
/// as a cell's close is patient with its last commits.
const STUCK_AFTER: Duration = Duration::from_secs(1);

/// Extracts the most specific POSIX errno from a `BlockDevice` error chain so `ENOSPC` stays
/// `ENOSPC` rather than collapsing to `EIO` (board 17396).
pub(crate) fn commit_errno(err: &anyhow::Error) -> Errno {
    cell_errno(err).unwrap_or(Errno::EIO)
}

/// The errno the cell failed the `BlockDevice` with, if it is the cell's that `err` says, not the
/// block device's own, as of an image it can't make out.
fn cell_errno(err: &anyhow::Error) -> Option<Errno> {
    // One that says more was put over its cause, which only the error itself tells, not its chain.
    if let Some(&errno) = err.downcast_ref::<Errno>() {
        return Some(errno);
    }
    for cause in err.chain() {
        if let Some(&errno) = cause.downcast_ref::<Errno>() {
            return Some(errno);
        }
        if cause.downcast_ref::<local_cell::footprint::DiskFull>().is_some() {
            return Some(Errno::ENOSPC);
        }
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>()
            && let Some(raw) = io_err.raw_os_error()
        {
            if raw == libc::ENOSPC {
                return Some(Errno::ENOSPC);
            }
            if raw == libc::EIO {
                return Some(Errno::EIO);
            }
        }
    }
    None
}

/// Why `open_cell` refused `blocks` a batch, `err`, if it may take it yet: neither failed, nor
/// halted, nor its uploader stopped for good, its errno one a disk or a bucket in trouble gives,
/// which passes.
fn refused_for_now(
    err: &anyhow::Error,
    blocks: &BlockDevice,
    open_cell: &OpenCell,
) -> Option<Errno> {
    if blocks.is_failed()
        || open_cell.halted().is_some()
        || open_cell.committed().is_err()
        || open_cell.uploading().is_err()
    {
        return None;
    }
    cell_errno(err).filter(|&errno| {
        [Errno::EIO, Errno::ENOSPC, Errno::ENOMEM, Errno::EAGAIN, Errno::ETIMEDOUT].contains(&errno)
    })
}

/// The tries of a batch its cell refuses, from the first refused.
struct Tries {
    began: tokio::time::Instant,
    wait: Duration,
}

impl Tries {
    /// Refused just now, once.
    fn new() -> Self {
        Self { began: tokio::time::Instant::now(), wait: FLUSH_RETRY_FIRST }
    }

    /// Whether that is past a blip of the disk's, and what waits for the batch is to be told.
    fn are_stuck(&self) -> bool {
        self.began.elapsed() >= STUCK_AFTER
    }

    /// How long to wait before the next.
    fn wait(&mut self) -> Duration {
        let wait = self.wait;
        self.wait = (wait * 2).min(FLUSH_RETRY_MOST);
        wait
    }
}

/// How far the uploads got that are to make room for a batch, on the disk and in the cell: the last
/// commit uploaded, and the last whose room was released, which is later.
type UploadsAt = (u64, u64);

/// How far `open_cell`'s uploads got, if any are left to make room.
fn uploads_pending(open_cell: &OpenCell) -> Option<UploadsAt> {
    match (open_cell.committed(), open_cell.upload_status()) {
        (Ok(last), Ok(Some(status))) if status.pending_bytes > 0 && status.released < last => {
            Some((status.uploaded, status.released))
        }
        _ => None,
    }
}

/// The uploads that are to make room for a batch, as it waits for it.
struct Uploads {
    /// How far they got, if any are pending, and since when that is so.
    at: Option<UploadsAt>,
    since: tokio::time::Instant,
}

impl Uploads {
    /// None pending, from now on.
    fn new() -> Self {
        Self { at: None, since: tokio::time::Instant::now() }
    }

    fn are_at(&mut self, at: Option<UploadsAt>) {
        if self.at != at {
            *self = Self { at, since: tokio::time::Instant::now() };
        }
    }

    /// Whether those pending got somewhere of late, so that what waits for room may wait for them.
    fn get_on(&self) -> bool {
        self.at.is_some() && self.since.elapsed() < UPLOADS_STALLED_AFTER
    }

    /// Whether none are to make room any more, and the batch was tried long enough with what they
    /// made.
    fn are_no_help(&self) -> bool {
        self.at.is_none() && self.since.elapsed() >= FULL_CELL_TRIES
    }
}

fn urge_upload(open_cell: &OpenCell) {
    if let Some(disk) = open_cell.disk_footprint().upgrade().and_then(|fp| fp.disk().cloned()) {
        disk.urge();
    }
}

/// A batch its cell refused, that is to be tried again.
pub(crate) struct Refused {
    /// Why.
    pub(crate) errno: Errno,
    /// Whether that is so past a blip.
    pub(crate) is_stuck: bool,
    /// Whether uploads are on their way to make room.
    pub(crate) waits_for_uploads: bool,
    /// How long to wait before the next try.
    pub(crate) again_after: Duration,
}

/// One batch's refusals, from the first.
pub(crate) struct Refusals {
    tries: Tries,
    uploads: Uploads,
    /// Since when every try found the cell itself full, though what those before had wasted of its
    /// room was taken back.
    cell_full_since: Option<tokio::time::Instant>,
}

impl Refusals {
    /// None yet: made as the first is.
    pub(crate) fn new() -> Self {
        Self { tries: Tries::new(), uploads: Uploads::new(), cell_full_since: None }
    }

    /// `open_cell` refused `blocks` a batch, for `err`. Fails with the errno to give the batch up for
    /// if the cell won't ever take it, by what can be told: failed, or without room of its own.
    ///
    /// Each try wrote the batch's extents anew, up to the one refused, which wastes room of the
    /// cell's until its next commit: what they wasted is taken back, if much, before the next, so that
    /// no batch is without room for its own tries.
    ///
    /// That is a commit, which would seal what a relocation of the cell's is writing: whoever calls
    /// it does the relocations itself, between its batches, or holds them off
    /// ([`OpenCell::hold_relocations`]).
    pub(crate) async fn refused(
        &mut self,
        err: &anyhow::Error,
        blocks: &BlockDevice,
        open_cell: &OpenCell,
    ) -> Result<Refused, Errno> {
        let Some(errno) = refused_for_now(err, blocks, open_cell) else {
            return Err(commit_errno(err));
        };
        // Not taken back, as the disk is in trouble, the waste may be what leaves the batch no room. A
        // try may waste much by itself, in a small cell, so it isn't whether there was any that says.
        // If the cell failed for good, so does the next try.
        let is_rid_of_waste = open_cell.take_back_waste().await.is_ok();
        let full_since = (is_rid_of_waste && is_cell_full(err))
            .then(|| self.cell_full_since.unwrap_or_else(tokio::time::Instant::now));
        self.cell_full_since = full_since;
        let mut waits_for_uploads = false;
        if errno == Errno::ENOSPC {
            urge_upload(open_cell);
            self.uploads.are_at(uploads_pending(open_cell));
            waits_for_uploads = self.uploads.get_on();
            let is_full = full_since.is_some_and(|since| since.elapsed() >= FULL_CELL_TRIES);
            if is_full && self.uploads.are_no_help() {
                return Err(errno);
            }
        }
        Ok(Refused {
            errno,
            is_stuck: self.tries.are_stuck(),
            waits_for_uploads,
            again_after: self.tries.wait(),
        })
    }
}

#[cfg(all(test, not(madsim)))]
mod tests {
    use super::*;

    /// A batch without room is tried as long after the last upload released some as one no upload
    /// was to help, however long they took.
    #[tokio::test(start_paused = true)]
    async fn uploads_that_took_long_leave_a_batch_its_tries() {
        let mut uploads = Uploads::new();
        for at in [Some((1, 0)), Some((2, 0)), Some((2, 1)), None] {
            uploads.are_at(at);
            assert!(!uploads.are_no_help());
            tokio::time::advance(FULL_CELL_TRIES).await;
            assert!(!uploads.get_on());
        }
        assert!(uploads.are_no_help());
    }
}
