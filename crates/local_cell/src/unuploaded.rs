// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the cells of a host whose bucket may lack commits they answered for ([`Unuploaded`]):
//! what a daemon draining asks before it says every commit is uploaded, as a host whose disk goes
//! with it is ended once it says so.
//!
//! A cell is one from the moment its directory may be the host's to upload: about to be the cell by a
//! hand-over's move ([`crate::Host::count_handing_over`]), or as its uploader opens it. It is struck
//! off as an uploader of its stops having shown the bucket lacks nothing of it
//! ([`crate::Host::strike_closed`]), or as its directory goes, deleted, dropped or handed over, its
//! commits with it. So whatever else ends an uploader, a failure, a panic, its runtime's stop, leaves
//! the cell here, with nothing to remember to do; and an uploader that failed, its cell opened again
//! since and uploaded, leaves nothing.

use crate::by_dir::ByDir;
use bucket_cell::layout::CellId;
use std::path::Path;

#[derive(Clone, Copy)]
struct Counted {
    cell: CellId,
    /// Whether an uploader of it runs.
    uploading: bool,
}

/// The cells of a host whose bucket may lack commits they answered for, by their directories.
#[derive(Default)]
pub(crate) struct Unuploaded(ByDir<Counted>);

impl Unuploaded {
    /// Counts `cell`, in the directory of the key `dir`, whose uploader runs, if `uploading`.
    pub(crate) fn set(&self, dir: &Path, cell: CellId, uploading: bool) {
        self.0.set(dir, Counted { cell, uploading });
    }

    /// The uploader of the cell in the directory of the key `dir` stopped, its bucket lacking some of
    /// its commits still, for all that is known: nothing if the directory went meanwhile.
    pub(crate) fn leave(&self, dir: &Path) {
        self.0.update(dir, |counted| Counted { uploading: false, ..counted });
    }

    /// The bucket lacks nothing of the cell in the directory of the key `dir`, or it is gone.
    pub(crate) fn remove(&self, dir: &Path) {
        self.0.remove(dir);
    }

    /// [`Self::remove`], unless an uploader of it runs by now.
    pub(crate) fn remove_closed(&self, dir: &Path) {
        self.0.remove_if(dir, |counted| !counted.uploading);
    }

    pub(crate) fn all(&self) -> Vec<CellId> {
        self.0.all().into_iter().map(|(_, counted)| counted.cell).collect()
    }

    /// The one in the directory of the key `dir`, if its uploader doesn't run.
    pub(crate) fn unattended_at(&self, dir: &Path) -> Option<CellId> {
        self.0.get(dir).filter(|counted| !counted.uploading).map(|counted| counted.cell)
    }
}
