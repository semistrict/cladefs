// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: an ephemeral cell (doc-25, TASK-698.2, board 6905): a child of a version of a cell kept
//! in the bucket, or of none, kept on one host's disk alone, never uploaded. Its parent's version is
//! its lower layer, read as every fork reads its origin; its own extents are its upper layer, in its
//! segments.
//!
//! - **Its segments** close and frame through the same pipeline as any cell's, always in place as
//!   `Encryption::Sectors`. Reads decrypt sector by sector (`Source::Raw`), so that the runs it
//!   frees are given back in place ([`crate::File::punch`]) without invalidating 1 MiB part tags:
//!   once their segment is framed, and nothing reads them ([`PunchPins`]). A segment left with no
//!   extent goes whole. Its extents are all in segments: none is stored on its own.
//! - **Its state** is its host's memory's alone. Closed, as it is for a hand-over to another host,
//!   it leaves an index of it ([`EphemeralIndex`]), which its next opening starts from. One just made
//!   has none, and is its parent's version, or empty.

use super::index::{EphemeralIndex, Index, Run, keep_indexed};
use super::*;
use extent_frame::spent::Spent;

/// What an ephemeral cell opens with, besides its directory ([`Recovering::open_ephemeral`]).
pub struct EphemeralOpening {
    /// Its parent's state at the version it was forked from, as decoded once for every fork of it
    /// ([`bucket_cell::Recovered::layer`]): its extents its lower layer; `None` for a standalone
    /// (parentless) ephemeral cell.
    pub parent: Option<Arc<bucket_cell::State>>,
    /// Its keys: its own DEK, which its segments are encrypted under, and those it inherits.
    pub keys: Arc<Ring>,
    /// The host's cache of the bucket's objects, which its parent's are read through.
    pub cache: Option<Arc<Cache>>,
    /// What holds the parts of segments packed as they fill ([`Opening::held`]).
    pub held: Option<Arc<HeldParts>>,
}

impl EphemeralIndex {
    /// That of an ephemeral cell just made, of `capacity` bytes, if `parent`, the state at the version
    /// it is forked from, says no other.
    fn made(parent: Option<&bucket_cell::State>, capacity: u64) -> Self {
        let of = |parent: &bucket_cell::State| Self {
            committed: parent.last_commit.map_or(0, epoch_of),
            root: parent.root.clone().unwrap_or_default(),
            next_sequence: parent.next_sequence,
            capacity: parent.capacity.unwrap_or(capacity),
            ..Self::default()
        };
        parent.map(of).unwrap_or(Self { capacity, ..Self::default() })
    }
}

impl<D: Dir> Recovering<D> {
    /// Whether it is an ephemeral cell (doc-25, TASK-698.2), which opens as one
    /// ([`Recovering::open_ephemeral`]).
    pub fn is_ephemeral(&self) -> bool {
        self.file.ephemeral
    }

    /// Opens an ephemeral cell as `opening` says (see the module's docs): what its index has, over its
    /// parent's version; another segment opens, past those it has. Its extents are all in segments:
    /// `options`' large extents are none.
    pub fn open_ephemeral(
        self,
        mut options: Options,
        opening: EphemeralOpening,
    ) -> Result<LocalCell<D>, Error> {
        let Self { dir, taken, claim, file, index, bucket_ratchet } = self;
        let Described { block_size, cell, bucket, capacity, kind, version, ephemeral, .. } = file;
        ensure!(ephemeral, "cell {cell} is no ephemeral cell's");
        ensure!(version.is_none(), "an ephemeral cell is at no version");
        options.large_extent = u64::MAX;
        let EphemeralOpening { parent, keys, cache, held } = opening;
        keep_indexed(&*dir, cell.id, index.as_deref())?;
        let index = match index.as_deref() {
            Some(Index::Ephemeral(index)) => index.clone(),
            Some(Index::Kept(_)) => bail!("cell {cell}'s index is of a cell kept in a bucket"),
            None => EphemeralIndex::made(parent.as_deref(), capacity),
        };
        let EphemeralIndex { committed: epoch, next, root, next_sequence, capacity, .. } = index;

        let mut extents = match parent {
            Some(parent) => Extents::over(parent.extents.clone(), Some(parent), cell),
            None => Extents::over(bucket_cell::recovery::Extents::new(), None, cell),
        };
        for extent in &index.freed {
            let freed = extents.remove(extent);
            ensure!(
                freed.is_some(),
                "{extent:?}, which cell {cell} freed, is none it was forked with"
            );
        }
        let mut tracked: BTreeMap<SegmentId, (u64, bool)> = BTreeMap::new();
        for &Run { sequence, segment, offset, len } in &index.extents {
            let segment = SegmentId { cell: cell.id, number: segment };
            // Nothing acknowledges what no bucket has: it is the cell's only copy from the first.
            let (held, _) = tracked.entry(segment).or_insert((0, true));
            *held = held.saturating_add(len);
            let data = Data::Pieces(vec![Piece { segment, offset, extent_offset: 0, len }]);
            extents.insert(ExtentId::new(cell.id, sequence), Extent { len, data });
        }
        let mut spent = Spent::default();
        for (start, end) in index.spent {
            spent.insert_run(start, end);
        }
        let holding = Holding::try_of(cell.id, extents.lens())?;
        let opened = (epoch, next, Chain::new(cell, 0, next, 0));
        let files = (options.open_files, keys.clone());
        let mut segments = Segments::open(&*dir, (cell.id, tracked), opened, files, true)?;
        for &Run { sequence, segment, offset, len } in &index.extents {
            let data = segments.len(SegmentId { cell: cell.id, number: segment });
            let end = offset.checked_add(len);
            ensure!(
                end.is_some_and(|end| end <= data),
                "extent {sequence} of cell {cell} is past the {data} bytes of segment {segment}"
            );
        }
        for (extent, entry) in extents.own() {
            segments.place(*extent, &entry.data);
        }
        let assembled = Assembled {
            options,
            extents,
            capacity,
            restate: false,
            holding,
            epoch,
            root,
            next_sequence,
            spent,
            segments,
            own_sizes: HashMap::new(),
            queue: Queue::new(None, []),
            version: false,
            cuts: BTreeMap::new(),
            unreferenced: Vec::new(),
            cache,
            held,
            keys,
            ephemeral: true,
            bucket_ratchet,
            local_punch_enabled: false,
            local_punch: LocalPunchState::default(),
        };
        let parts = (dir, taken, claim);
        Ok(LocalCell::assemble(parts, (block_size, cell, bucket, kind, version), assembled))
    }
}

impl<D: Dir> LocalCell<D> {
    /// cladefs: whether its cell is ephemeral (doc-25, TASK-698.2).
    pub fn is_ephemeral(&self) -> bool {
        self.ephemeral
    }
}
