// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the cells of a host whose bucket may lack commits they answered for ([`Unuploaded`]):
//! what a daemon draining asks before it says every commit is uploaded, as a host whose disk goes
//! with it is ended once it says so.
//!
//! A cell is one from the moment its directory may be the host's to upload: found on its disk
//! ([`crate::Host::count_unattended`]), about to be the cell by a hand-over's move
//! ([`crate::Host::count_handing_over`]), or as its uploader opens it. It is struck off as an
//! uploader of its stops having shown the bucket lacks nothing of it, as a look at the bucket shows
//! so ([`crate::Host::strike_closed`]), or as its directory goes, deleted, dropped or handed over,
//! its commits with it. So whatever else ends an uploader, a failure, a panic, its runtime's stop, a
//! stop cut short for an opening that never came, leaves the cell here, with nothing to remember to
//! do; and an uploader that failed, its cell opened again since and uploaded, leaves nothing.
//!
//! Each says who sees to its commits ([`SeenTo`]): those no uploader does, the daemon uploads
//! itself ([`Unattended`]), and hears of each as it comes to be so ([`Unuploaded::told`]).

use crate::by_dir::ByDir;
use bucket_cell::layout::CellId;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

/// Who sees to the commits of a cell that its bucket may lack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SeenTo {
    /// Its uploader, which runs.
    Uploader,
    /// A hand-over: the one it was closed for, which its commits go with, and which another taking
    /// of it would end; or the one that brings it, whose move may have landed.
    HandOver,
    /// Nobody: no uploader of it runs.
    Nobody,
}

#[derive(Clone, Copy)]
struct Counted {
    cell: CellId,
    by: SeenTo,
    change: u64,
}

/// A cell whose bucket may lack commits it answered for, and whose uploader doesn't run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unattended {
    pub cell: CellId,
    /// Whether a hand-over has it: closed for one, begun, given up or not begun yet, or brought by
    /// one that hasn't said that its move landed.
    pub handing_over: bool,
    /// Which change of the host's record had it so: another each time.
    pub change: u64,
}

/// The cells of a host whose bucket may lack commits they answered for, by their directories.
#[derive(Default)]
pub(crate) struct Unuploaded {
    cells: ByDir<Counted>,
    /// Counts the changes that left a cell to no uploader.
    changes: AtomicU64,
    /// The directories of the cells left to no uploader since [`Self::told`] last returned.
    left: Mutex<BTreeSet<PathBuf>>,
    leaving: tokio::sync::Notify,
}

impl Unuploaded {
    /// Counts `cell`, in the directory of the key `dir`, whose commits `by` sees to.
    pub(crate) fn set(&self, dir: &Path, cell: CellId, by: SeenTo) {
        self.cells.set(dir, Counted { cell, by, change: self.change() });
        self.tell(dir, by);
    }

    /// The uploader of the cell in the directory of the key `dir` stopped, and left what the bucket
    /// lacks to `by`: nothing if the directory went meanwhile.
    pub(crate) fn leave(&self, dir: &Path, by: SeenTo) {
        let change = self.change();
        self.cells.update(dir, |counted| Counted { by, change, ..counted });
        self.tell(dir, by);
    }

    /// A number for a change: another each time is all it says.
    fn change(&self) -> u64 {
        self.changes.fetch_add(1, Ordering::Relaxed)
    }

    fn tell(&self, dir: &Path, by: SeenTo) {
        if by != SeenTo::Uploader {
            // Each change is one call on the set, which a panic leaves whole.
            self.left.lock().unwrap_or_else(PoisonError::into_inner).insert(dir.to_owned());
            self.leaving.notify_one();
        }
    }

    /// The bucket lacks nothing of the cell in the directory of the key `dir`, or it is gone.
    pub(crate) fn remove(&self, dir: &Path) {
        self.cells.remove(dir);
    }

    /// [`Self::remove`], unless an uploader of it runs by now.
    pub(crate) fn remove_closed(&self, dir: &Path) {
        self.cells.remove_if(dir, |counted| counted.by != SeenTo::Uploader);
    }

    pub(crate) fn all(&self) -> Vec<CellId> {
        self.cells.all().into_iter().map(|(_, counted)| counted.cell).collect()
    }

    /// Those whose uploaders don't run.
    pub(crate) fn unattended(&self) -> Vec<(PathBuf, Unattended)> {
        let all = self.cells.all().into_iter();
        all.filter_map(|(dir, counted)| Some((dir, counted.unattended()?))).collect()
    }

    /// The one in the directory of the key `dir`, if its uploader doesn't run.
    pub(crate) fn unattended_at(&self, dir: &Path) -> Option<Unattended> {
        self.cells.get(dir)?.unattended()
    }

    /// The directories of the cells that came to be [`Self::unattended`] since this last returned,
    /// or changed as such, once there is any.
    pub(crate) async fn told(&self) -> BTreeSet<PathBuf> {
        loop {
            let left =
                std::mem::take(&mut *self.left.lock().unwrap_or_else(PoisonError::into_inner));
            if !left.is_empty() {
                return left;
            }
            self.leaving.notified().await;
        }
    }
}

impl Counted {
    fn unattended(self) -> Option<Unattended> {
        let Self { cell, by, change } = self;
        let unattended = Unattended { cell, handing_over: by == SeenTo::HandOver, change };
        (by != SeenTo::Uploader).then_some(unattended)
    }
}
