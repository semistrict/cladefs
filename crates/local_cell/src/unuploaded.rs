// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the cells of a host whose bucket may lack commits they answered for ([`Unuploaded`]):
//! what a daemon draining asks before it says every commit is uploaded, as a host whose disk goes
//! with it is ended once it says so.
//!
//! A cell is one from the moment its directory is the host's to upload: found on its disk or
//! brought by a hand-over, nobody having opened it yet ([`crate::Host::count_unattended`]), or as
//! its uploader opens it. It is struck off as an uploader of its stops having shown the bucket lacks
//! nothing of it, as a look at the bucket shows so ([`crate::Host::strike_closed`]), or as its
//! directory goes, deleted, dropped or handed over, its commits with it. So whatever else ends an
//! uploader, a failure, a panic, its runtime's stop, a stop cut short for an opening that never
//! came, leaves the cell here, with nothing to remember to do; and an uploader that failed, its cell
//! opened again since and uploaded, leaves nothing.
//!
//! Each says who sees to its commits ([`SeenTo`]): those nobody does, the daemon uploads itself.

use crate::by_dir::ByDir;
use bucket_cell::layout::CellId;
use std::path::{Path, PathBuf};

/// Who sees to the commits of a cell that its bucket may lack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SeenTo {
    /// Its uploader, which runs.
    Uploader,
    /// The hand-over it was closed for: its commits go with its files, and another taking of it
    /// would end the hand-over.
    HandOver,
    /// Nobody: no uploader of it runs.
    Nobody,
}

#[derive(Clone, Copy)]
struct Counted {
    cell: CellId,
    by: SeenTo,
}

/// The cells of a host whose bucket may lack commits they answered for, by their directories.
#[derive(Default)]
pub(crate) struct Unuploaded {
    cells: ByDir<Counted>,
    /// Told of each cell that nobody sees to from then on.
    unattended: tokio::sync::Notify,
}

impl Unuploaded {
    /// Counts `cell`, in the directory of the key `dir`, whose commits `by` sees to.
    pub(crate) fn set(&self, dir: &Path, cell: CellId, by: SeenTo) {
        self.cells.set(dir, Counted { cell, by });
        self.told(by);
    }

    /// The uploader of the cell in the directory of the key `dir` stopped, and left what the bucket
    /// lacks to `by`: nothing if the directory went meanwhile.
    pub(crate) fn leave(&self, dir: &Path, by: SeenTo) {
        self.cells.update(dir, |counted| Counted { by, ..counted });
        self.told(by);
    }

    fn told(&self, by: SeenTo) {
        if by == SeenTo::Nobody {
            self.unattended.notify_one();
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

    /// Those nobody sees to.
    pub(crate) fn unattended(&self) -> Vec<(PathBuf, CellId)> {
        let unattended = |(_, counted): &(PathBuf, Counted)| counted.by == SeenTo::Nobody;
        let all = self.cells.all().into_iter().filter(unattended);
        all.map(|(dir, counted)| (dir, counted.cell)).collect()
    }

    /// Returns once a cell is left to nobody, if none was since this last returned.
    pub(crate) async fn left_unattended(&self) {
        self.unattended.notified().await;
    }
}
