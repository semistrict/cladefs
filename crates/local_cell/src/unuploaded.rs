// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the cells of a host whose bucket may lack commits they answered for ([`Unuploaded`]):
//! what a daemon draining asks before it says every commit is uploaded, as a host whose disk goes
//! with it is ended once it says so.
//!
//! A cell is one from the moment its uploader opens it, and is struck off as an uploader of its
//! stops having shown the bucket lacks nothing of it, or as its directory goes, deleted, dropped or
//! handed over, its commits with it. So whatever else ends an uploader, a failure, a panic, its
//! runtime's stop, a stop cut short for an opening that never came, leaves the cell here, with
//! nothing to remember to do; and an uploader that failed, its cell opened again since and
//! uploaded, leaves nothing.

use bucket_cell::layout::CellId;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The cells of a host whose bucket may lack commits they answered for, by their directories'
/// canonical paths ([`crate::footprint::Footprint::path`], [`crate::deferral::key`]): one cell may
/// be open in two, as another placement takes it here while the first's closes.
#[derive(Default)]
pub(crate) struct Unuploaded(Mutex<BTreeMap<PathBuf, CellId>>);

impl Unuploaded {
    fn by_dir(&self) -> MutexGuard<'_, BTreeMap<PathBuf, CellId>> {
        // Each change is one call on the map, which a panic leaves whole.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `cell`, in the directory at `dir`, has an uploader from now on.
    pub(crate) fn opened(&self, dir: &Path, cell: CellId) {
        self.by_dir().insert(dir.to_owned(), cell);
    }

    /// The bucket lacks nothing of the cell in the directory at `dir`, whose uploader stops.
    pub(crate) fn uploaded(&self, dir: &Path) {
        self.by_dir().remove(dir);
    }

    /// The directory at `dir` is gone, and what its cell held here alone.
    pub(crate) fn gone(&self, dir: &Path) {
        self.by_dir().remove(dir);
    }

    /// The directory at `from` is at `to` from now on.
    pub(crate) fn moved(&self, from: &Path, to: &Path) {
        let (from, to) = (crate::deferral::key(from), crate::deferral::key(to));
        let mut by_dir = self.by_dir();
        if let Some(cell) = by_dir.remove(&from) {
            by_dir.insert(to, cell);
        }
    }

    /// The cells on it, in their directories' order.
    pub(crate) fn cells(&self) -> Vec<CellId> {
        self.by_dir().values().copied().collect()
    }
}
