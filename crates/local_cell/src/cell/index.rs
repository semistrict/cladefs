// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: what a cell in memory has on its host's disk that its bucket lacks ([`CellIndex`]).
//!
//! A cell's state is in memory alone, and its files say nothing of it. So a hand-over to another
//! host gives the files and this index of them, and the target opens the cell from the two
//! ([`crate::Host::bring`]).

use super::*;
use crate::layout::LocalPunchTail;

/// What a cell holds that its bucket lacks: the segments of its write-ahead log, each framed in a file
/// of its own. See the module's docs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CellIndex {
    /// The cell's commit that the segments go on from: the last that its bucket acknowledged, if any.
    pub start: Option<u64>,
    /// A number past every segment's, for the next.
    pub next: u64,
    /// The segments, by their numbers, in the order of their commits.
    pub segments: Vec<u64>,
    /// The extents of theirs stored in files of their own, by their sequence numbers, in order.
    pub extents: Vec<u64>,
    /// What of their data was punched out, as nothing refers to it, if any was.
    pub punched: Option<LocalPunchTail>,
}

impl CellIndex {
    /// Whether it may be one of a cell's: refused, as its caller has it from another host.
    pub fn check(&self) -> Result<(), Error> {
        ensure!(self.segments.is_sorted_by(|a, b| a < b), "segments out of order");
        ensure!(self.extents.is_sorted_by(|a, b| a < b), "extents out of order");
        ensure!(
            self.segments.last().is_none_or(|&last| last < self.next),
            "a segment past the next"
        );
        ensure!(self.next < u64::MAX, "no number for the next segment");
        Ok(())
    }

    /// The index of what `wal` holds, from `next` on.
    pub(super) fn of(wal: &Queue, next: u64, punched: Option<LocalPunchTail>) -> Self {
        let mut extents: Vec<u64> =
            wal.all().flat_map(|queued| &queued.own).map(|&(sequence, _)| sequence).collect();
        extents.sort_unstable();
        let segments = wal.all().map(|queued| queued.number).collect();
        Self { start: wal.start(), next, segments, extents, punched }
    }
}

/// Whether the file at `path`, in the directory of a cell, goes with the cell to another host: what it
/// is described by, and what `index` has of its data; or, for an ephemeral cell, which has none, every
/// segment and its checkpoint, as it has no commit after that.
pub fn handed_over(path: &str, index: Option<&CellIndex>) -> bool {
    let named = |name: &str, numbers: fn(&CellIndex) -> &[u64]| match index {
        Some(index) => crate::layout::parse_number(name)
            .is_some_and(|number| numbers(index).binary_search(&number).is_ok()),
        None => !name.starts_with(crate::layout::FRAMING),
    };
    match path.split('/').collect::<Vec<_>>()[..] {
        [kind, _, name] if kind == SEGMENTS => named(name, |index| &index.segments),
        [kind, _, name] if kind == EXTENTS => named(name, |index| &index.extents),
        [kind, ..] if crate::layout::KINDS.contains(&kind) => false,
        [name] if name == crate::wal::START || name == crate::layout::LOCAL_PUNCH => {
            index.is_none()
        }
        _ => true,
    }
}

impl<D: Dir> LocalCell<D> {
    /// Frames all that the cell committed and its bucket lacks, and returns the index of it: none of an
    /// ephemeral cell, whose checkpoint then holds all of it. Its caller keeps the cell from changing,
    /// and its uploader from letting any of it go ([`crate::upload::Uploader::offer`]), for as long as
    /// it goes by that.
    pub async fn index(&self) -> Result<Option<CellIndex>, Error> {
        self.flush().await?;
        // One closes at a time: those filled since the last commit, and then the open one.
        while self.start_close_for_upload(false).await? {}
        self.flush().await?;
        self.wait_framed().await?;
        if self.is_ephemeral() {
            self.checkpoint(true).await?;
            self.wait_idle().await?;
            return Ok(None);
        }
        let punched = self.punched();
        let state = self.state()?;
        ensure!(
            !state.segments.has_commits(state.epoch),
            "cell {} committed while it was indexed",
            self.cell
        );
        let index = CellIndex::of(&state.wal, state.segments.open_segment().number, punched);
        index.check()?;
        Ok(Some(index))
    }
}

impl<D: Dir> Recovering<D> {
    /// Whether a hand-over brought its directory, with all that the cell had and its bucket lacks
    /// ([`crate::Host::bring`]).
    pub(crate) fn is_brought(&self) -> bool {
        self.brought
    }
}
