// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: which copy of its cell a cell directory is (`bucket_cell::layout::Head::copy`,
//! `spec_models::handover`).
//!
//! A host may have several directories of one cell: what a hand-over left behind, what one that
//! failed staged, the one the cell is in. The cell's record names that one, by the copy in its
//! directory's name, `<CELL>.<COPY>`. A directory has its name from when it is made, and is never
//! renamed: a name that could be given twice is one the record can't tell apart.

use base32_id::Padded;
use bucket_cell::layout::CellId;
use std::path::{Path, PathBuf};

/// The copy of a directory whose name gives none: one its maker chose the path of, outside an
/// extent daemon's disks, where a cell has the one directory and is never handed over. No copy
/// drawn is it ([`draw`]).
pub const UNNAMED: u64 = bucket_cell::layout::UNNAMED_COPY;

/// A new copy, no directory's yet.
pub fn draw() -> u64 {
    loop {
        let copy = node_local::sim_random_u64().unwrap_or_else(rand::random);
        if copy > UNNAMED {
            return copy;
        }
    }
}

/// The directory of `copy` of `cell`, in `parent`, its tenant's.
pub fn path(parent: &Path, cell: CellId, copy: u64) -> PathBuf {
    parent.join(format!("{}.{}", Padded(cell.id), Padded(copy)))
}

/// The cell's ID and the copy the directory's name `name` gives, if it is one of [`path`]'s.
pub fn parse(name: &str) -> Option<(u64, u64)> {
    let (cell, copy) = name.split_once('.')?;
    let copy = base32_id::parse_padded(copy).filter(|&copy| copy > UNNAMED)?;
    Some((base32_id::parse_padded(cell)?, copy))
}

/// The copy the directory at `path` is.
pub fn at(path: &Path) -> u64 {
    let name = path.file_name().and_then(|name| name.to_str());
    name.and_then(parse).map_or(UNNAMED, |(_, copy)| copy)
}
