// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the cells of a host whose bucket may lack commits they answered for ([`Unuploaded`]):
//! what a daemon draining asks before it says every commit is uploaded, as a host whose disk goes
//! with it is ended once it says so.
//!
//! A cell is one from the moment its uploader opens it, and is struck off as an uploader of its
//! stops having shown the bucket lacks nothing of it. So whatever else ends an uploader, a failure,
//! a panic, its runtime's stop, a stop cut short for an opening that never came, leaves the cell
//! here, with nothing to remember to do; and an uploader that failed, its cell opened again since
//! and uploaded, leaves nothing.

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
    fn cells(&self) -> MutexGuard<'_, BTreeMap<PathBuf, CellId>> {
        // Each change is one call on the map, which a panic leaves whole.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `cell`, in the directory at `dir`, has an uploader from now on.
    pub(crate) fn opened(&self, dir: &Path, cell: CellId) {
        self.cells().insert(dir.to_owned(), cell);
    }

    /// The bucket lacks nothing of the cell in the directory at `dir`, whose uploader stops.
    pub(crate) fn uploaded(&self, dir: &Path) {
        self.cells().remove(dir);
    }

    /// The directory at `from` is at `to` from now on.
    pub(crate) fn moved(&self, from: &Path, to: &Path) {
        let (from, to) = (crate::deferral::key(from), crate::deferral::key(to));
        let mut cells = self.cells();
        if let Some(cell) = cells.remove(&from) {
            cells.insert(to, cell);
        }
    }

    /// The cells left: but for those whose directories went since, deleted, dropped or handed over
    /// to another host, or hold another cell. A directory whose cell can't be told counts.
    pub(crate) fn left(&self) -> Vec<CellId> {
        let cells = self.cells().clone();
        let there = |dir: &Path, cell: CellId| match crate::host::host_cell(dir) {
            Ok(found) => found == cell,
            Err(err) => !err.downcast_ref::<std::io::Error>().is_some_and(crate::dir::not_found),
        };
        cells.into_iter().filter(|(dir, cell)| there(dir, *cell)).map(|(_, cell)| cell).collect()
    }
}
