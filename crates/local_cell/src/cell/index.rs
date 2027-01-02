// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: what a cell closed has on its host's disk that its bucket lacks ([`Index`]).
//!
//! A cell's state is in memory alone, and its files say nothing of it. So a cell that closes before
//! its bucket has all of it leaves this index of its files with its host, by which its next opening
//! there finds them ([`crate::Host::index_of`]); and a hand-over to another host gives it with the
//! files. Without one, whatever a directory holds is nothing.

use super::punch::MAX_PUNCHED_EXTENTS;
use super::*;
use crate::layout::{KINDS, parse_number};

/// What a cell's files have of it. See the module's docs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Index {
    /// What its bucket lacks yet.
    Kept(CellIndex),
    /// All that an ephemeral cell is, over the version that it was forked from, if it was.
    Ephemeral(EphemeralIndex),
}

/// What a cell kept in a bucket holds that the bucket lacks: its segments closed and not
/// acknowledged, each framed in a file of its own.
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
    pub punched: Option<Punched>,
}

/// What a cell gave back to its host's disk of segments that its bucket lacks (board 17310).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Punched {
    /// The last commit that freed any of it: an upload of a segment of its is to have all up to that
    /// commit, without which the bucket would hold extents whose data is gone.
    pub through: u64,
    /// The extents whose data it is, each sealed in one of the segments, and freed since.
    pub extents: BTreeSet<ExtentId>,
}

/// An ephemeral cell, as of its last commit: its segments' footers say what it was as each closed,
/// not what it is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EphemeralIndex {
    /// The cell's last commit.
    pub committed: u64,
    /// A number past every segment's, for the next.
    pub next: u64,
    /// Its own extents, in the order of their sequence numbers.
    pub extents: Vec<Run>,
    /// The extents that it freed of those it was forked with, in order.
    pub freed: Vec<ExtentId>,
    pub root: Vec<u8>,
    pub next_sequence: u64,
    /// The runs of sequence numbers it spent, each's first, and its end, past its last, in order.
    pub spent: Vec<(u64, u64)>,
    pub capacity: u64,
}

/// Where an extent of an ephemeral cell's own is: in one run of one of its segments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    /// The extent, by its sequence number.
    pub sequence: u64,
    /// The segment, by its number.
    pub segment: u64,
    pub offset: u64,
    pub len: u64,
}

/// An index as it came from another host may be none of a cell's: refused.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
impl Index {
    /// Whether it may be one of a cell's.
    pub fn check(&self) -> Result<(), Error> {
        match self {
            Self::Kept(index) => index.check(),
            Self::Ephemeral(index) => index.check(),
        }
    }

    /// Whether the file at `path`, in the cell's directory, is one of those it has.
    pub fn has(&self, path: &str) -> bool {
        let Some((kind, number)) = file_at(path) else { return false };
        match (self, kind) {
            (Self::Kept(index), SEGMENTS) => index.segments.binary_search(&number).is_ok(),
            (Self::Kept(index), EXTENTS) => index.extents.binary_search(&number).is_ok(),
            (Self::Ephemeral(index), SEGMENTS) => {
                index.extents.iter().any(|run| run.segment == number)
            }
            _ => false,
        }
    }

    /// The paths of the files it has, in `cell`'s directory.
    pub fn files(&self, cell: u64) -> BTreeSet<String> {
        let segment = |&number: &u64| segment_path(SegmentId { cell, number });
        match self {
            Self::Kept(CellIndex { segments, extents, .. }) => {
                let own = extents.iter().map(|&at| extent_path(ExtentId::new(cell, at)));
                segments.iter().map(segment).chain(own).collect()
            }
            Self::Ephemeral(index) => {
                index.extents.iter().map(|run| segment(&run.segment)).collect()
            }
        }
    }

    /// Whether its cell's bucket lacks none of it, if it is kept in one.
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Kept(index) if index.segments.is_empty())
    }
}

/// The kind and the number of the file at `path` in a cell's directory, if it is one of a cell's.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn file_at(path: &str) -> Option<(&'static str, u64)> {
    let mut parts = path.split('/');
    let kind = parts.next().and_then(|kind| KINDS.into_iter().find(|&of| of == kind))?;
    let (_cell, name) = (parts.next()?, parts.next()?);
    parts.next().is_none().then(|| parse_number(name)).flatten().map(|number| (kind, number))
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
impl CellIndex {
    fn check(&self) -> Result<(), Error> {
        ensure!(self.segments.is_sorted_by(|a, b| a < b), "segments out of order");
        ensure!(self.extents.is_sorted_by(|a, b| a < b), "extents out of order");
        let last = self.segments.last();
        ensure!(last.is_none_or(|&last| last < self.next), "a segment past the next");
        ensure!(self.next < u64::MAX, "no number for the next segment");
        if let Some(Punched { through, extents }) = &self.punched {
            ensure!(*through > 0 && !extents.is_empty(), "nothing punched out, or by no commit");
            ensure!(extents.len() <= MAX_PUNCHED_EXTENTS, "{} extents punched", extents.len());
        }
        Ok(())
    }

    /// The index of what `wal` holds, from `next` on.
    fn of(wal: &Queue, next: u64, punched: Option<Punched>) -> Self {
        let own = wal.all().flat_map(|queued| &queued.own);
        let mut extents: Vec<u64> = own.map(|&(sequence, _)| sequence).collect();
        extents.sort_unstable();
        let segments = wal.all().map(|queued| queued.number).collect();
        Self { start: wal.start(), next, segments, extents, punched }
    }
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
impl EphemeralIndex {
    fn check(&self) -> Result<(), Error> {
        let Self { next, extents, freed, next_sequence, spent, .. } = self;
        ensure!(*next < u64::MAX, "no number for the next segment");
        ensure!(extents.is_sorted_by(|a, b| a.sequence < b.sequence), "extents out of order");
        ensure!(freed.is_sorted_by(|a, b| a < b), "the extents freed out of order");
        ensure!(spent.iter().all(|(start, end)| start < end), "a run of no sequence number");
        ensure!(spent.is_sorted_by(|a, b| a.1 < b.0), "the sequence numbers spent out of order");
        let used = extents.last().is_none_or(|run| run.sequence < *next_sequence)
            && spent.last().is_none_or(|(_, end)| end <= next_sequence);
        ensure!(used, "a sequence number past the next");
        let mut runs: Vec<Run> = extents.clone();
        runs.sort_unstable_by_key(|run| (run.segment, run.offset, run.len));
        let mut before = (0, 0);
        for Run { sequence, segment, offset, len } in runs {
            ensure!(segment < *next, "extent {sequence} in segment {segment}, past the next");
            let end = offset.checked_add(len);
            let end = end.with_context(|| format!("extent {sequence}'s run overflows"))?;
            ensure!(before <= (segment, offset), "extent {sequence} in another's run");
            before = (segment, end);
        }
        Ok(())
    }

    /// The index of an ephemeral cell in `state`, which changed nothing since its last commit, its
    /// segments framed.
    fn of<F: File>(state: &State<F>) -> Result<Self, Error> {
        let mut extents = Vec::new();
        for (extent, entry) in state.extents.own() {
            let pieces = match &entry.data {
                Data::Pieces(pieces) => pieces,
                // One it was forked with, freed and held again.
                Data::Bucket(_) => continue,
                Data::Own => bail!("{extent:?} of an ephemeral cell is stored on its own"),
            };
            let &[piece] = &pieces[..] else { bail!("{extent:?}, sealed, is not in one run") };
            extents.push(Run {
                sequence: extent.sequence,
                segment: piece.segment.number,
                offset: piece.offset,
                len: entry.len,
            });
        }
        extents.sort_unstable_by_key(|run| run.sequence);
        let mut freed: Vec<ExtentId> = state.extents.freed().collect();
        freed.sort_unstable();
        Ok(Self {
            committed: state.epoch,
            next: state.segments.open_segment().number,
            extents,
            freed,
            root: state.root.clone(),
            next_sequence: state.next_sequence,
            spent: state.spent.runs().collect(),
            capacity: state.space.capacity(),
        })
    }
}

impl<D: Dir> LocalCell<D> {
    /// Frames all that the cell committed and its bucket lacks, and returns the index of it. Its
    /// caller keeps the cell from changing, and its uploader from letting any of it go
    /// ([`crate::upload::Uploader::offer`]), for as long as it goes by that.
    pub async fn index(&self) -> Result<Index, Error> {
        if self.is_ephemeral() {
            self.take_back_uncommitted().await?;
        }
        self.indexed().await
    }

    /// [`LocalCell::index`], of a cell that may be closing, which nothing changes.
    pub(super) async fn indexed(&self) -> Result<Index, Error> {
        // One closes at a time: those filled since the last commit, and then the open one.
        while self.start_close_for_upload(false).await? {}
        self.wait_framed().await?;
        let punched = self.punched();
        let state = self.state()?;
        ensure!(
            !state.segments.has_commits(state.epoch),
            "cell {} committed while it was indexed",
            self.cell
        );
        let index = match self.is_ephemeral() {
            true => Index::Ephemeral(EphemeralIndex::of(&state)?),
            false => {
                let next = state.segments.open_segment().number;
                Index::Kept(CellIndex::of(&state.wal, next, punched))
            }
        };
        index.check()?;
        Ok(index)
    }
}

/// Removes every file of a cell's in its directory `dir` but those that `index` has, if it has any.
pub(super) fn keep_indexed<D: Dir>(
    dir: &D,
    cell: u64,
    index: Option<&Index>,
) -> Result<(), Error> {
    let kept = index.map(|index| index.files(cell)).unwrap_or_default();
    for kind in KINDS {
        let of = cell_dir(kind, cell);
        for name in dir.list(&of)? {
            let path = format!("{of}/{name}");
            if !kept.contains(&path) {
                dir.remove(&path).with_context(|| format!("removing {path}"))?;
            }
        }
    }
    Ok(())
}
