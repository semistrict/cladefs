// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What a cell keeps in its directory. See the crate's docs.

use crate::dir::Dir;
use anyhow::{Context as _, Error};
use base32_id::Padded;
use extent_device::ExtentId;
use extent_frame::segment::CellId;
use extent_frame::segment::Location;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// The storage version a cell's bucket is at: `bucket_ratchet`'s, a routed bucket's own, or its
/// host's bucket's.
pub(crate) fn storage_for<'a>(
    host: impl FnOnce() -> Option<&'a std::sync::Arc<crate::Host>>,
    bucket_ratchet: Option<&formats::Ratchet>,
) -> u32 {
    bucket_ratchet
        .map(formats::Ratchet::storage)
        .or_else(|| host().map(|host| host.bucket().ratchet().storage()))
        .unwrap_or(formats::gates::CURRENT_STORAGE)
}

/// The storage version `dir`'s host's bucket is at: this build's current for a directory of no
/// host's, a test's.
pub(crate) fn storage_for_dir<D: Dir>(dir: &D) -> u32 {
    storage_for(|| dir.host(), None)
}

/// A cell, as its user sees it: the size of the blocks extents are read and written in, the most
/// bytes its extents may hold, and its cell, whose extents its user mints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Description {
    pub block_size: u32,
    pub capacity: u64,
    pub cell: CellId,
}

/// The directory of segments, a directory for each cell's.
pub(crate) const SEGMENTS: &str = "segments";
/// The directory of extents stored on their own, a directory for each cell's.
pub(crate) const EXTENTS: &str = "extents";
/// The directory of open segments' files, raw, a directory for each cell's.
pub(crate) const OPEN_SEGMENTS: &str = "open-segments";
/// The directory of the files of open extents stored on their own, raw, a directory for each
/// cell's.
pub(crate) const OPEN_EXTENTS: &str = "open-extents";

/// The directory of `cell`'s files of `kind` (`SEGMENTS`, `EXTENTS`, ...).
pub(crate) fn cell_dir(kind: &'static str, cell: u64) -> String {
    format!("{kind}/{}", Padded(cell))
}

/// The path of file `number` of `cell`'s of `kind`: a segment's, an extent's.
fn numbered_path(kind: &'static str, cell: u64, number: u64) -> String {
    format!("{}/{}", cell_dir(kind, cell), Padded(number))
}

/// A segment: the cell that wrote it, and its number among the cell's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) struct SegmentId {
    pub cell: u64,
    pub number: u64,
}

/// The path of a segment.
pub(crate) fn segment_path(segment: SegmentId) -> String {
    numbered_path(SEGMENTS, segment.cell, segment.number)
}

/// The path of the raw file of a segment while it is open.
pub(crate) fn open_segment_path(segment: SegmentId) -> String {
    numbered_path(OPEN_SEGMENTS, segment.cell, segment.number)
}

/// The path of the raw file of `extent`, stored on its own, for a specific `opening` while it is
/// open: opening-qualified so a deferred unlink of a freed opening never collides with a later
/// reopening of the same `ExtentId` (board 15270, review 273 #1514).
pub(crate) fn open_extent_path(extent: ExtentId, opening: u64) -> String {
    format!("{}/{}-{opening:x}", cell_dir(OPEN_EXTENTS, extent.cell), Padded(extent.sequence))
}

/// The path of the file of `extent`, stored on its own, in its cell's directory.
pub(crate) fn extent_path(extent: ExtentId) -> String {
    numbered_path(EXTENTS, extent.cell, extent.sequence)
}

/// The number in a file's name: a segment's, an extent's sequence number, or a cell's directory's.
pub(crate) fn parse_number(name: &str) -> Option<u64> {
    base32_id::parse_padded(name)
}

/// cladefs: the path that `segment`'s framed file is written at, in the cell's directory of
/// segments, until it is whole.
pub(crate) fn framing_path(segment: SegmentId) -> String {
    format!("{}/framing-{}", cell_dir(SEGMENTS, segment.cell), Padded(segment.number))
}

/// Whether `path`, in a cell directory, is of a segment or an extent framed whole: one still being framed
/// has another name ([`framing_path`]), and raw files are of other kinds.
pub fn is_framed(path: &str) -> bool {
    path.split_once('/').is_some_and(|(kind, rest)| {
        let number = rest.split_once('/').and_then(|(_cell, name)| parse_number(name));
        [SEGMENTS, EXTENTS].contains(&kind) && number.is_some()
    })
}

/// The directories of a cell's files, each a directory for each cell's: what a cell directory has, by
/// which the guest tests' harness tells one from others.
pub const KINDS: [&str; 4] = [SEGMENTS, EXTENTS, OPEN_SEGMENTS, OPEN_EXTENTS];

/// Creates the directories of segments, extents and open files, and `cell`'s in each, where there are
/// none.
pub(crate) fn create_cell_dirs<D: Dir>(dir: &D, cell: u64) -> Result<(), Error> {
    for kind in KINDS {
        make_dir(dir, kind)?;
        make_dir(dir, &cell_dir(kind, cell))?;
    }
    Ok(())
}

/// cladefs: makes the directory at `path` in `dir`, unless it is there.
pub(crate) fn make_dir<D: Dir>(dir: &D, path: &str) -> Result<(), Error> {
    match dir.create_dir(path) {
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        made => made.with_context(|| format!("creating {path}")),
    }
}

/// `len` bytes of an extent's data, from `extent_offset` in the extent, at `offset` in segment
/// `segment`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Piece {
    pub segment: SegmentId,
    pub offset: u64,
    pub extent_offset: u64,
    pub len: u64,
}

impl Piece {
    /// cladefs: this piece and `other` as one, if they are one run: one right after the other in
    /// the extent, and so in the segment, whichever comes first.
    fn joined(&self, other: &Piece) -> Option<Piece> {
        let (first, second) =
            if self.extent_offset < other.extent_offset { (self, other) } else { (other, self) };
        let run = first.segment == second.segment
            && first.extent_offset + first.len == second.extent_offset
            && first.offset + first.len == second.offset;
        run.then(|| Piece { len: first.len + second.len, ..*first })
    }
}

/// Adds `piece`, written last, to `pieces`, an extent's, joined to the last while they are one run:
/// they hold none of each other's bytes, so that which is painted over which does not matter.
/// cladefs: an extent written in runs one after another in a segment, as the guest's device splits
/// a write larger than its most I/O, is so one piece, which its commit seals where it is, rather
/// than reading it back and writing it again (TASK-92.1).
pub(crate) fn add_piece(pieces: &mut Vec<Piece>, mut piece: Piece) {
    while let Some(joined) = pieces.last().and_then(|last| last.joined(&piece)) {
        pieces.pop();
        piece = joined;
    }
    pieces.push(piece);
}

/// Where an extent's data is: pieces in segments, the later of overlapping pieces holding the data
/// written last, or a file of its own; or, cladefs, in the bucket, at its location there, which the
/// cell's user reads it from (TASK-165.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Data {
    Pieces(Vec<Piece>),
    Own,
    Bucket(Location),
}

/// An extent: its length, the end of its furthest write, and where its data is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Extent {
    pub len: u64,
    pub data: Data,
}

/// A change a commit makes to the cell, which the next commit records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Change {
    /// A piece of the extent's data was written to a segment.
    Write { extent: ExtentId, piece: Piece },
    /// The extent's own file was written, which it holds `len` bytes of now.
    WriteOwn { extent: ExtentId, len: u64 },
    /// The extent was freed.
    Free(ExtentId),
    /// The extent's data was copied to the pieces, which replace its others: sealing it in one
    /// run.
    Move { extent: ExtentId, pieces: Vec<Piece> },
    /// The extent's data was copied to its own file, sealing it at its length.
    MoveOwn { extent: ExtentId },
}

/// cladefs: of `changes`, an epoch's, the extents it freed that a commit held: but those written in
/// it, open, which their frees let go of before any commit held them (TASK-79.1). Those of them
/// that are the cell's own it spends, as the cell spends them as it frees them (TASK-79.6);
/// and a footer frees them alone, so that what its readers spend of it, all its frees, is that
/// too (TASK-160.15).
pub(crate) fn held_frees(changes: &[Change]) -> HashSet<ExtentId> {
    let (mut written, mut freed) = (HashSet::new(), HashSet::new());
    for change in changes {
        match change {
            Change::Write { extent, .. } | Change::WriteOwn { extent, .. } => {
                written.insert(*extent);
            }
            Change::Free(extent) if !written.contains(extent) => {
                freed.insert(*extent);
            }
            _ => {}
        }
    }
    freed
}

/// Where an extent's data is, as a cell's user sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// One run in a segment of a cell's, at an offset: the extent is sealed.
    Run { cell: u64, number: u64, offset: u64 },
    /// Its own file.
    Own,
    /// cladefs: in the bucket, at its location there.
    Bucket(Location),
    /// Pieces, as it was written: the extent is open.
    Pieces,
}
