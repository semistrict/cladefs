// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the cells of a host that closed without commits they had answered for ([`Lost`]):
//! what asks before it takes what such a cell's directory holds for the cell (board 19668).
//!
//! An `Ordered` commit is answered from memory, and a flush makes it local behind it. A cell whose
//! last flush fails for good as it closes loses those no flush made local, with no crash: its
//! directory holds an older state, whole, which an opening can't tell from the newest. Its host
//! lives on and remembers, from the close until the directory goes or a VM opens the cell again,
//! which finds what a crash of its host would have left it.
//!
//! In memory alone, as the commits were: a host that died has lost its cells' last commits
//! anyway, which is what `Ordered` allows of a crash.

use crate::by_dir::ByDir;
use bucket_cell::layout::CellId;

/// The commits a cell closed without, whose user was answered for its commits. The last of them may
/// have been answered with an error, its flush the one that failed: counted too, as its user knows
/// no more than that.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "cell {cell} closed without its last commits: it had made them up to {committed}{}, and its \
     directory holds them up to {local}",
    and_unmade(.unmade)
)]
pub struct LostCommits {
    pub cell: CellId,
    /// The last commit it made.
    pub committed: u64,
    /// The last its directory holds.
    pub local: u64,
    /// Whether its user was answered for commits it never made
    /// ([`crate::LocalCell::lose_unmade_commits`]).
    pub unmade: bool,
}

fn and_unmade(unmade: &bool) -> &'static str {
    match unmade {
        true => ", and was to make more",
        false => "",
    }
}

/// What the cells of a host closed without, of the commits they had answered for, by their
/// directories.
pub(crate) type Lost = ByDir<LostCommits>;
