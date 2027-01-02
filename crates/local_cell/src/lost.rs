// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the cells of a host that closed without commits they had answered for ([`Lost`]):
//! what asks before it takes what the bucket holds of such a cell for the cell (board 19668).
//!
//! An `Ordered` commit is answered from memory. A cell that fails, as its disk refuses its segments
//! for good, closes without those that its bucket doesn't have, with no crash: what opens it next
//! finds an older state, whole, which it can't tell from the newest. Its host lives on and
//! remembers, from the close until the directory goes or a VM opens the cell again, which finds what
//! a crash of its host would have left it.
//!
//! In memory alone, as the commits were: a host that died has lost its cells' last commits
//! anyway, which is what `Ordered` allows of a crash.

use crate::by_dir::ByDir;
use bucket_cell::layout::CellId;

/// The commits a cell closed without, whose user was answered for its commits. The last of them may
/// not have been answered yet: counted too.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("cell {cell} closed without its last commits: of {committed}, {kept} are kept elsewhere")]
pub struct LostCommits {
    pub cell: CellId,
    /// The last commit it made.
    pub committed: u64,
    /// The last that its bucket has, or its backup peer.
    pub kept: u64,
}

/// What the cells of a host closed without, of the commits they had answered for, by their
/// directories.
pub(crate) type Lost = ByDir<LostCommits>;
