// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Opening a cell, and looking at a closed one.

use super::index::{CellIndex, Index, keep_indexed};
use super::*;

impl<D: Dir> Recovering<D> {
    /// Binds this cell to its owning bucket's live storage ratchet (board 15225) so open cells
    /// observe monotonic ratchet advances without closing and reopening.
    pub fn with_bucket_ratchet(&mut self, ratchet: Arc<formats::Ratchet>) {
        self.bucket_ratchet = Some(ratchet);
    }

    /// The cell.
    pub fn cell(&self) -> CellId {
        self.file.cell
    }

    /// Its directory's host context, if backed by a host directory.
    pub(crate) fn host(&self) -> Option<&Arc<crate::Host>> {
        self.dir.host()
    }

    /// Goes by `index`, as its host does by what a closing left or a hand-over brought: for a
    /// directory of no host's, a test's.
    pub fn with_index(mut self, index: Index) -> Self {
        self.index = Some(Arc::new(index));
        self
    }

    /// Goes by nothing that its directory has: the cell moved on without it, or may have.
    pub fn without_index(mut self) -> Self {
        self.index = None;
        self
    }

    /// Whether its directory has what its bucket may lack ([`Index`]).
    pub fn is_indexed(&self) -> bool {
        self.index.is_some()
    }

    /// The URL of the bucket its cell is kept in, if it is kept in one.
    pub fn bucket(&self) -> Option<&str> {
        self.file.bucket.as_deref()
    }

    /// The fencing token of its placement, if it was placed (TASK-39.7).
    pub fn token(&self) -> Option<u64> {
        self.file.token
    }

    /// cladefs: its cell's kind, if it has one (TASK-364, doc-20).
    pub fn kind(&self) -> Option<Kind> {
        self.file.kind
    }

    /// cladefs: the version of its cell it is at, if it is one: its cell's state at it, which
    /// nothing writes (doc-18, TASK-476).
    pub fn version(&self) -> Option<u64> {
        self.file.version
    }

    /// Opens the cell as `opening` says the bucket holds its cell (doc-14, Opening a cell): its
    /// state is the bucket's, its extents there; with the segments that its index has, if any, put
    /// after the cell's end, by their commits: those that landed are let go of, and the rest, stamped
    /// anew on the writer's chain ([`Wal::rebase`]), applied over it, their extents here. None of
    /// them, if the cell moved on from them elsewhere: they are no commits of the cell's any more.
    /// Another segment opens, past them. Whatever else its directory has goes: nothing of this cell refers to it. A version's
    /// cell holds its state alone.
    pub fn open(self, options: Options, opening: Opening) -> Result<LocalCell<D>, Error> {
        ensure!(!self.file.ephemeral, "an ephemeral cell opens as one (open_ephemeral)");
        let Self { dir, taken, claim, file, index, bucket_ratchet } = self;
        let Described { block_size, cell, bucket, capacity, kind, version, .. } = file;
        let Opening { state, layer, taken: found, cache, keys, held } = opening;
        ensure!(state.cell == cell, "cell {cell} opened as {}", state.cell);
        keep_indexed(&*dir, cell.id, index.as_deref())?;
        let mut index = match index.as_deref() {
            Some(Index::Kept(index)) => index.clone(),
            Some(Index::Ephemeral(_)) => bail!("cell {cell}'s index is of an ephemeral cell"),
            None => CellIndex::default(),
        };
        let indexed = indexed_segments(&*dir, cell, &index, &keys)?;
        // cladefs: what the bucket acknowledged goes into the host's cache by a rename when they
        // share a filesystem, or seeded from in-RAM upload buffers when the cache was explicitly
        // configured on separate NVMe mounts (`allows_cross_device`, board 17308). Accidental
        // cross-FS mismatches on single-mount setups are still refused up front (TASK-359).
        if let (Some(cache), Some(here)) = (&cache, dir.disk().and_then(|disk| disk.dev())) {
            ensure!(
                cache.accepts_cell_dev(here),
                "the cell is on another filesystem than the host's cache at {}: the cell's \
                 segments go into the cache by renaming them",
                cache.dirs_display()
            );
        }
        // Stamped as their files are: those the rebase stamps anew upload so.
        let stamped: BTreeMap<u64, Footer> =
            indexed.iter().map(|(footer, number, _)| (*number, footer.clone())).collect();
        let indexed = indexed.into_iter().map(|(footer, number, _)| (footer, number));
        let mut wal = Wal::of(index.start, indexed);
        let (Rebased { landed }, chain) = match &found {
            Some(found) => {
                let rebased = match wal.rebase(found) {
                    Err(bucket_cell::Error::Diverged) => {
                        log::error!(
                            "extent store: cell {cell} moved on from commit {:?} elsewhere, without \
                             those after it that {} segments here have: they are dropped",
                            index.start.map(epoch_of),
                            index.segments.len()
                        );
                        keep_indexed(&*dir, cell.id, None)?;
                        // A number past theirs for the next, as their names were used.
                        index = CellIndex { next: index.next, ..CellIndex::default() };
                        wal = Wal::of(found.last_commit, []);
                        Rebased { landed: Vec::new() }
                    }
                    rebased => rebased?,
                };
                // Its footers from now on follow those stamped anew.
                let mut chain = found.chain;
                for (footer, _) in wal.segments() {
                    chain = chain.admit(footer).expect("a log rebased follows the writer's chain");
                }
                (rebased, chain)
            }
            None => {
                ensure!(wal.is_empty(), "the cell at version {cell} holds commits of its own");
                (Rebased { landed: Vec::new() }, Chain::new(cell, 0, 0, 0))
            }
        };
        // What landed is in the bucket: its files go WITHOUT being adopted into the host's
        // part-cache, because coalesced repacking can upload a repacked object at
        // `(footer.segment, footer.epoch)` whose layout differs from this un-repacked local file
        // (part-cache was already seeded with exact repacked bytes on PUT).
        let mut leaving = Vec::new();
        for (footer, number) in landed {
            leaving.push(segment_path(SegmentId { cell: cell.id, number }));
            leaving.extend(footer.own().map(|(extent, _)| extent_path(extent)));
        }

        // The cell: the bucket's state, the log's footers applied over it. cladefs: the bucket's
        // map of its extents its layer, shared, not copied, the log's its own over it (TASK-453).
        let mut replay = state.placed(|extents| Local {
            extents: Extents::over(extents, layer, cell),
            segments: HashMap::new(),
        });
        for (footer, number) in wal.segments() {
            let key = layout::segment(cell, footer.segment, footer.epoch);
            replay.extents.segments.insert(key, SegmentId { cell: cell.id, number: *number });
            replay.apply_contents(footer.segment, footer.epoch, &footer.contents);
        }
        // cladefs: what an index has ends with no commit unended (TASK-92.41).
        ensure!(replay.begun.is_none(), "cell {cell}'s log ends inside a commit");
        let head = wal.head().or(replay.last_commit);
        let epoch = head.map_or(0, epoch_of);
        let restate = replay.capacity.is_none() && found.is_some();
        let capacity = replay.capacity.unwrap_or(capacity);
        let bucket_cell::State { extents: Local { mut extents, .. }, root, spent, lengths, .. } =
            replay;
        // cladefs: the lengths of its segments' data the bucket's state knows: what their density
        // is measured against, with no request (doc-27).
        for (key, len) in &lengths {
            extents.sized(key, *len);
        }
        // Past every extent of its own the cell holds: fxfs looks for what a crash left below
        // it (`Allocator::open`). Not the footers' next sequence, which their writers stamped
        // past their own floors (`Chain::close`), the next floor being the uploader's to say.
        let own = extents.lens().filter(|(extent, _)| extent.cell == cell.id);
        // cladefs: the bucket's state is authenticated, and its extents a cell's, of no last
        // sequence ([`LastSequence`]): saturating all the same, as no arithmetic on what was read
        // wraps (board 2762).
        let next_sequence =
            own.map(|(extent, _)| extent.sequence.saturating_add(1)).max().unwrap_or(0);
        let root = root.unwrap_or_default();

        // The segments it holds extents' data in, with the bytes of it each holds, and its own
        // extents' files. They must be there.
        let mut tracked: BTreeMap<SegmentId, (u64, bool)> = BTreeMap::new();
        for (_, number) in wal.segments() {
            tracked.insert(SegmentId { cell: cell.id, number: *number }, (0, false));
        }
        let holding = Holding::try_of(cell.id, extents.lens())?;
        let mut own_sizes = HashMap::new();
        // What of their data is here is in its own layer: the bucket's layer's is in the bucket.
        for (extent, entry) in extents.own() {
            match &entry.data {
                Data::Pieces(pieces) => {
                    for piece in pieces {
                        let bytes = &mut tracked.entry(piece.segment).or_insert((0, false)).0;
                        *bytes = bytes.checked_add(piece.len).with_context(|| {
                            format!("segment {:?} tracked bytes overflow", piece.segment)
                        })?;
                    }
                }
                Data::Own => {
                    let path = extent_path(*extent);
                    let file = dir.open(&path, true);
                    let file = file.with_context(|| format!("extent {extent:?}'s file"))?;
                    own_sizes.insert(*extent, file.size()?);
                }
                Data::Bucket(_) => {}
            }
        }
        let opened = (epoch, index.next, chain);
        let files = (options.open_files, keys.clone());
        let mut segments = Segments::open(&*dir, (cell.id, tracked), opened, files, false)?;
        let local_punch_enabled = found.as_ref().is_some_and(|taken| taken.head.epoch > 0);
        if local_punch_enabled && wal.segments().len() >= crate::upload::IN_FLIGHT {
            segments.set_sector_in_place(true);
        }
        let local_punch = LocalPunchState::of_index(
            index.punched,
            &wal,
            found.as_ref(),
            cell,
            &extents,
            &mut segments,
        )?;
        // cladefs: the sealed extents in each, read in the bucket once it is acknowledged there
        // (TASK-165.8).
        for (extent, entry) in extents.own() {
            segments.place(*extent, &entry.data);
        }
        let mut queued = Vec::new();
        let mut queued_total: u64 = 0;
        for (footer, number) in wal.segments() {
            let restamped = stamped.get(number) != Some(footer);
            let own = footer.contents.own.iter().try_fold(0u64, |acc, &(_, len)| {
                acc.checked_add(len)
                    .with_context(|| format!("segment {number} own extent bytes overflow"))
            })?;
            let bytes = segments
                .len(SegmentId { cell: cell.id, number: *number })
                .checked_add(own)
                .with_context(|| format!("segment {number} queued bytes overflow"))?;
            queued_total = queued_total
                .checked_add(bytes)
                .context("the bytes that its bucket lacks overflow")?;
            queued.push(Queued::new(*number, footer.clone(), restamped, bytes));
        }
        // cladefs: the versions its log's segments cut, which its cell's head names once their
        // segments are acknowledged (TASK-476).
        let cuts = version_cuts(&wal);
        // Nothing fails from here on: an opening that did left the directory as its index has it, to
        // be opened again. Open, the cell is what its memory says.
        let unreferenced = framer::remove_files(&*dir, leaving);
        if let Some((host, path)) = on_host(&*dir) {
            host.indexes.remove(path);
        }
        let queue = Queue::new(wal.start(), queued);
        let assembled = Assembled {
            options,
            extents,
            capacity,
            restate,
            holding,
            epoch,
            root,
            next_sequence,
            spent,
            segments,
            own_sizes,
            queue,
            version: found.is_none(),
            cuts,
            unreferenced,
            cache,
            held,
            keys,
            ephemeral: false,
            bucket_ratchet,
            local_punch_enabled,
            local_punch,
        };
        Ok(LocalCell::assemble(
            (dir, taken, claim),
            (block_size, cell, bucket, kind, version),
            assembled,
        ))
    }
}

/// The host of the cell directory `dir`, and the key by which it keeps what it does of it: none of one
/// in memory.
fn on_host<D: Dir>(dir: &D) -> Option<(&Arc<crate::Host>, &std::path::Path)> {
    Some((dir.host()?, dir.footprint()?.path()?))
}

/// The segments that `index` has of `cell`, in `dir`: each by its footer and its number, with the
/// bytes of its data. Each must be there whole, and authentic under `keys`, the cell's.
fn indexed_segments<D: Dir>(
    dir: &D,
    cell: CellId,
    index: &CellIndex,
    keys: &Ring,
) -> Result<Vec<(Footer, u64, u64)>, Error> {
    let of = |&number: &u64| {
        let path = segment_path(SegmentId { cell: cell.id, number });
        let file = dir.open(&path, true).with_context(|| format!("segment {path}"))?;
        let framed = crate::framed::read_frame(&file, &keys.of(cell.id))?;
        let (parts, footer) = framed.with_context(|| format!("{path} is no whole framed file"))?;
        let footer = segments::segment_footer(&footer).with_context(|| path.clone())?;
        let footer = footer.with_context(|| format!("{path} has no footer"))?;
        let len = parts.frame.data_len;
        footer.validate_runs_within(len).with_context(|| path.clone())?;
        Ok((footer, number, len))
    };
    index.segments.iter().map(of).collect()
}

fn version_cuts<T>(wal: &Wal<T>) -> BTreeMap<u64, NewVersion> {
    (wal.segments())
        .filter_map(|(footer, _)| {
            let last = footer.contents.commits.last()?;
            Some(footer.contents.versions.iter().map(move |cut| (epoch_of(*last), *cut)))
        })
        .flatten()
        .collect()
}

impl<D: Dir> ClaimedReadOnly<D> {
    pub fn dir(&self) -> &D {
        &self.dir
    }

    pub fn cell(&self) -> CellId {
        self.file.cell
    }

    pub fn bucket(&self) -> Option<&str> {
        self.file.bucket.as_deref()
    }

    pub fn token(&self) -> Option<u64> {
        self.file.token
    }

    pub fn kind(&self) -> Option<Kind> {
        self.file.kind
    }

    pub fn version(&self) -> Option<u64> {
        self.file.version
    }

    /// Computes metadata strictly in memory from a remote state (e.g. a version cell) without
    /// reading what the directory has (board 16190, review 724 #4455, #4459).
    pub fn inspect_remote(
        &self,
        state: bucket_cell::State,
        durability: Option<crate::upload::InspectedDurability>,
    ) -> Result<InspectedMetadata, Error> {
        ensure!(state.cell == self.file.cell, "cell {} opened as {}", self.file.cell, state.cell);
        let capacity = state.capacity.unwrap_or(self.file.capacity);
        let committed = state.last_commit.map_or(0, epoch_of);
        let info = inspected_info(self.file.cell, capacity, &state.extents)?;
        let root = state.root.unwrap_or_default();
        let (disk_bytes, disk_charged) =
            self.dir.footprint().map_or((0, 0), |fp| (fp.bytes(), fp.charged()));
        Ok(InspectedMetadata {
            cell: self.file.cell,
            kind: self.file.kind,
            info,
            root,
            committed,
            versions: Default::default(),
            durability,
            disk_bytes,
            disk_charged,
            granted: 0,
        })
    }

    /// The cell's metadata, and the bytes its bucket lacks: as the bucket holds it, in `state`, with
    /// the segments its index has, if any, over that, put after what a writer would find, `taken`.
    /// Reads alone (board 16190, review 724 #4453, #4454, #4459, #4460).
    pub fn inspect_local(
        &self,
        mut state: bucket_cell::State,
        taken: &bucket_cell::TakenCell,
        keys: &Arc<Ring>,
        cold_uploaded: u64,
        published: bool,
    ) -> Result<InspectedMetadata, crate::upload::Failure> {
        if state.cell != self.file.cell {
            return Err(crate::upload::Failure::msg(format!(
                "cell {} opened as {}",
                self.file.cell, state.cell
            )));
        }
        let index = match self.index.as_deref() {
            Some(Index::Kept(index)) => index.clone(),
            _ => CellIndex::default(),
        };
        let indexed = indexed_segments(&*self.dir, self.file.cell, &index, keys)?;
        let lens: BTreeMap<u64, u64> = indexed.iter().map(|(_, at, len)| (*at, *len)).collect();
        let indexed = indexed.into_iter().map(|(footer, number, _)| (footer, number));
        let mut wal = Wal::of(index.start, indexed);
        if wal.rebase(taken).is_err() {
            return Err(bucket_cell::Error::Diverged.into());
        }
        let mut pending_bytes = 0u64;
        for (footer, number) in wal.segments() {
            state.apply_contents(footer.segment, footer.epoch, &footer.contents);
            let seg_bytes = lens[number];
            let own_bytes = footer.contents.own.iter().try_fold(0u64, |acc, &(_, len)| {
                acc.checked_add(len)
                    .with_context(|| format!("segment {number} own extent bytes overflow"))
            })?;
            pending_bytes = pending_bytes
                .checked_add(seg_bytes)
                .and_then(|total| total.checked_add(own_bytes))
                .context("the bytes that its bucket lacks overflow")?;
        }
        if state.begun.is_some() {
            return Err(crate::upload::Failure::msg(format!(
                "what cell {}'s bucket lacks ends inside a commit",
                self.file.cell
            )));
        }
        let head = wal.head().or(state.last_commit);
        let committed = head.map_or(0, epoch_of);
        let capacity = state.capacity.unwrap_or(self.file.capacity);
        let info = inspected_info(self.file.cell, capacity, &state.extents)?;
        let root = state.root.unwrap_or_default();
        let (disk_bytes, disk_charged) =
            self.dir.footprint().map_or((0, 0), |fp| (fp.bytes(), fp.charged()));
        let durability = crate::upload::InspectedDurability {
            published,
            uploaded: cold_uploaded,
            pending_bytes,
            fsync: taken.head.level.unwrap_or(bucket_cell::layout::Fsync::Ordered),
            wal: taken.head.wal_peer.as_ref().map(|peer| peer.incarnation),
        };
        Ok(InspectedMetadata {
            cell: self.file.cell,
            kind: self.file.kind,
            info,
            root,
            committed,
            versions: crate::upload::Versions::combine(
                taken.head.versions.clone(),
                version_cuts(&wal)
                    .into_iter()
                    .filter(|(commit, _)| *commit > cold_uploaded)
                    .collect(),
            ),
            durability: Some(durability),
            disk_bytes,
            disk_charged,
            granted: 0,
        })
    }
}

fn inspected_info(
    cell: CellId,
    capacity: u64,
    extents: &bucket_cell::recovery::Extents,
) -> Result<Info, Error> {
    let holding = Holding::try_of(cell.id, extents.iter().map(|(&id, loc)| (id, loc.len)))?;
    let next_sequence = extents
        .keys()
        .filter(|id| id.cell == cell.id)
        .map(|id| id.sequence.saturating_add(1))
        .max()
        .unwrap_or(0);
    Ok(Space::new(capacity, holding).info(next_sequence, 0))
}

impl<D: Dir> LocalCell<D> {
    /// cladefs: makes `dir`, which holds no cell, the directory of a new one, as `description`
    /// describes. Its cell is the bucket's, which opening it takes ([`LocalCell::recover`]).
    pub fn make(dir: &D, description: Description) -> Result<(), Error> {
        Self::make_with(dir, description, |_| Ok(()))
    }

    /// cladefs: makes `dir` a new cell's directory as [`LocalCell::make`] does, `extra` writing what
    /// else it holds first. Nothing of a making is synced: a cell directory is no one's after the
    /// process that made it.
    pub fn make_with(
        dir: &D,
        description: Description,
        extra: impl FnOnce(&D) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let Description { block_size, capacity, cell } = description;
        ensure!(
            block_size.is_power_of_two() && block_size as usize <= crate::framed::ALIGNMENT,
            "bad block size {block_size}"
        );
        ensure!(capacity >= block_size as u64, "the cell is smaller than a block");
        // cladefs: what a cell made takes, within its disk's allowance and its tenant's limits
        // (doc-22, TASK-539.8).
        let _pledge = dir.footprint().map(|footprint| footprint.admit_made()).transpose()?;
        dir.take().context("taking the cell directory")?;
        let made = create_cell_dirs(dir, cell.id).and_then(|()| extra(dir));
        dir.let_go();
        made
    }

    /// cladefs: makes a new cell in `dir` as [`LocalCell::make`] does, whole, kept nowhere, and
    /// opens it: one whose cell the bucket holds nothing of ([`Opening::new`]), as the cell's own
    /// tests' are.
    #[cfg(any(test, feature = "unkept"))]
    pub fn create(dir: D, description: Description, options: Options) -> Result<Self, Error> {
        Self::make(&dir, description)?;
        Self::open(dir, description, options)
    }

    /// cladefs: opens the cell in `dir`, which `description` describes, and whose bucket holds
    /// nothing of it ([`Opening::new`]), as the cell's own tests' is: refused if any commit of
    /// it was acknowledged.
    #[cfg(any(test, feature = "unkept"))]
    pub fn open(dir: D, description: Description, options: Options) -> Result<Self, Error> {
        Self::recover(dir, description)?.open(options, Opening::new(description.cell))
    }

    /// Takes `dir`, the directory of the cell `described`, for this process ([`Dir::take`]), and claims
    /// it for an opening ([`Dir::claim`]), to be opened as the bucket holds the cell
    /// ([`Recovering::open`]). Fails while this process has it open.
    pub fn recover(dir: D, described: impl Into<Described>) -> Result<Recovering<D>, Error> {
        Self::recover_as(dir, || Ok(described.into()))
    }

    /// Claims `dir` strictly read-only for metadata inspection, without reading what
    /// the directory has (board 16190, review 724 #4455): the directory of the cell that `described` gives once it
    /// is claimed, which is to be no ephemeral one.
    pub fn claim_read_only(
        dir: D,
        described: impl FnOnce() -> Result<Described, Error>,
    ) -> Result<ClaimedReadOnly<D>, Error> {
        dir.take().context("taking the cell directory")?;
        let dir = Arc::new(dir);
        let taken = Arc::new(TakenDir(dir.clone()));
        dir.claim().context("taking the cell directory")?;
        let claim = Claim(dir.clone());
        let file = described()?;
        ensure!(
            !file.ephemeral,
            "an ephemeral cell is looked at in memory alone"
        );
        let index = on_host(&*dir).and_then(|(host, path)| host.indexes.get(path));
        Ok(ClaimedReadOnly { dir, _taken: taken, _claim: claim, file, index })
    }

    /// [`LocalCell::recover`], the cell being what `described` gives once its directory is claimed: as
    /// no one removes it from then on, nor places it.
    pub(crate) fn recover_as(
        dir: D,
        described: impl FnOnce() -> Result<Described, Error>,
    ) -> Result<Recovering<D>, Error> {
        dir.take().context("taking the cell directory")?;
        let dir = Arc::new(dir);
        // Dropped, as an opening that fails drops them, they let the directory go.
        let taken = Arc::new(TakenDir(dir.clone()));
        dir.claim().context("taking the cell directory")?;
        let claim = Claim(dir.clone());
        let file = described()?;
        let index = on_host(&*dir).and_then(|(host, path)| host.indexes.get(path));
        Ok(Recovering { dir, taken, claim, file, index, bucket_ratchet: None })
    }
}
