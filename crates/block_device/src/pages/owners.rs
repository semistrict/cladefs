// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Extent owner trailer cache, survivor scanning, sparse compaction, and liveness accounting.

use super::*;

/// Maximum number of committed extents whose owner trailers stay cached in [`Pages::owners`]:
/// populated on commit (`Pages::apply`) and on demand (`Pages::load_owners`), pruned as extents
/// die. Avoids re-reading recently written extents' owner blocks from the cell on every commit.
pub(super) const MAX_CACHED_OWNERS: usize = 131_072;

/// The owners of `blocks` blocks of `extent`, which follow them (`format`), as they are encoded.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(super) async fn read_encoded_owners(
    source: Source<'_>,
    extent: ExtentId,
    blocks: u32,
    block_size: usize,
) -> Result<Vec<u8>, Error> {
    let len = format::owner_bytes(blocks, block_size).with_context(|| {
        format!("unbounded owners list for {extent:?}: {blocks} blocks of {block_size} bytes")
    })?;
    let offset = u64::from(blocks)
        .checked_mul(block_size as u64)
        .with_context(|| format!("owners offset overflow for {extent:?}"))?;
    read_bytes(source, extent, offset, len).await
}

/// The owners of `blocks` blocks of `extent`.
pub(super) async fn read_owners(
    source: Source<'_>,
    extent: ExtentId,
    blocks: u32,
    block_size: usize,
) -> Result<Vec<Owner>, Error> {
    let bytes = read_encoded_owners(source, extent, blocks, block_size).await?;
    format::decode_owners(&bytes, blocks).with_context(|| format!("the owners of {extent:?}"))
}

/// The owners of each of `extents`, which hold the blocks given, read at once.
pub(super) async fn read_all_owners(
    source: Source<'_>,
    extents: impl IntoIterator<Item = (ExtentId, u32)>,
    block_size: usize,
) -> Result<HashMap<ExtentId, Vec<Owner>>, Error> {
    let mut reads = futures::stream::iter(extents)
        .map(|(extent, blocks)| async move {
            Ok::<_, Error>((extent, read_owners(source, extent, blocks, block_size).await?))
        })
        .buffered(source.in_flight());
    let mut owners = HashMap::new();
    while let Some(read) = reads.next().await {
        let (extent, read) = read?;
        owners.insert(extent, read);
    }
    Ok(owners)
}

pub(super) struct OwnerCache {
    pub(super) entries: HashMap<ExtentId, (u64, Box<[Owner]>)>,
    pub(super) tick: u64,
    /// The extents it keeps the owners of, past which it evicts some: [`MAX_CACHED_OWNERS`].
    pub(super) most: usize,
}

impl Default for OwnerCache {
    fn default() -> Self {
        Self { entries: HashMap::new(), tick: 0, most: MAX_CACHED_OWNERS }
    }
}

impl OwnerCache {
    pub(super) fn next_tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    pub(super) fn contains(&self, extent: &ExtentId) -> bool {
        self.entries.contains_key(extent)
    }

    pub(super) fn get(&self, extent: &ExtentId) -> &[Owner] {
        &self.entries[extent].1
    }

    pub(super) fn insert_untrimmed(&mut self, extent: ExtentId, owners: Box<[Owner]>) {
        let now = self.next_tick();
        self.entries.insert(extent, (now, owners));
    }

    pub(super) fn remove(&mut self, extent: &ExtentId) {
        self.entries.remove(extent);
    }

    pub(super) fn insert_many(&mut self, extents: &[(ExtentId, u32)], owners: &[Owner]) {
        let now = self.next_tick();
        let mut first = 0;
        for &(extent, blocks) in extents {
            let blocks = blocks as usize;
            let slice = owners[first..first + blocks].to_vec().into_boxed_slice();
            self.entries.insert(extent, (now, slice));
            first += blocks;
        }
        self.trim(&BTreeSet::new());
    }

    pub(super) fn trim(&mut self, keep: &BTreeSet<ExtentId>) {
        if self.entries.len() <= self.most {
            return;
        }
        // Evict with 25% hysteresis so steady-state commits past `most` do not run an O(`most`)
        // scan + `select_nth_unstable` on every single flush.
        let target = self.most - self.most / 4;
        let excess = self.entries.len() - target;
        let mut evictable: Vec<(u64, ExtentId)> = self
            .entries
            .iter()
            .filter_map(|(&extent, &(used, _))| (!keep.contains(&extent)).then_some((used, extent)))
            .collect();
        if evictable.len() > excess {
            evictable.select_nth_unstable(excess);
            evictable.truncate(excess);
        }
        for (_, extent) in evictable {
            self.entries.remove(&extent);
        }
    }

    pub(super) async fn load(
        &mut self,
        source: Source<'_>,
        block_size: usize,
        extents: impl IntoIterator<Item = (ExtentId, u32)>,
    ) -> Result<(), Error> {
        let now = self.next_tick();
        let mut missing = Vec::new();
        let mut keep = BTreeSet::new();
        for (extent, blocks) in extents {
            if !keep.insert(extent) {
                continue;
            }
            if let Some((used, _)) = self.entries.get_mut(&extent) {
                *used = now;
            } else {
                missing.push((extent, blocks));
            }
        }
        if !missing.is_empty() {
            let read = read_all_owners(source, missing, block_size).await?;
            for (extent, owners) in read {
                self.entries.insert(extent, (now, owners.into_boxed_slice()));
            }
            self.trim(&keep);
        }
        Ok(())
    }
}

pub(super) const SURVIVOR_LOOKUP_BATCH: usize = 512;

/// Check owner records against the committed tree in bounded batches, keeping
/// nodes needed for the rebuild cached across lookups.
pub(super) struct SurvivorScan<'a> {
    pub(super) left: &'a [Place],
    pub(super) holes: &'a [Range<u64>],
    pub(super) touched: &'a [(ExtentId, u32, u32)],
    pub(super) live_rem: &'a mut [u32],
    pub(super) rebuilt: BTreeSet<Place>,
    pub(super) survivors: Vec<(ExtentId, u32)>,
    pub(super) places: Vec<Place>,
}

impl<'a> SurvivorScan<'a> {
    /// A scan of `touched`, sorted, whose live blocks it adds to `live_rem`: but `released`, places
    /// and ranges of chunks. It keeps the nodes `rebuilt` cached.
    pub(super) fn new(
        (left, holes): (&'a [Place], &'a [Range<u64>]),
        touched: &'a [(ExtentId, u32, u32)],
        live_rem: &'a mut [u32],
        rebuilt: BTreeSet<Place>,
    ) -> Self {
        let survivors = Vec::with_capacity(SURVIVOR_LOOKUP_BATCH);
        let places = Vec::with_capacity(SURVIVOR_LOOKUP_BATCH);
        Self { left, holes, touched, live_rem, rebuilt, survivors, places }
    }

    pub(super) fn consider(&mut self, extent: ExtentId, block: u32, owner: &Owner) {
        let place = (owner.level(), owner.index());
        if self.left.binary_search(&place).is_err()
            && !(place.0 == 0 && holes_contain(self.holes, place.1))
        {
            self.survivors.push((extent, block));
            self.places.push(place);
        }
    }

    pub(super) fn full(&self) -> bool {
        self.places.len() >= SURVIVOR_LOOKUP_BATCH
    }

    pub(super) async fn flush(
        &mut self,
        source: Source<'_>,
        tree: &mut Tree,
        cancel: Option<&AtomicBool>,
    ) -> Result<(), Error> {
        if self.places.is_empty() {
            return Ok(());
        }
        check_cancel(cancel)?;
        let found = tree.lookup_keeping(source, &self.places, &self.rebuilt, cancel).await?;
        for ((extent, block), at) in self.survivors.iter().zip(found) {
            if at.is_some_and(|at| at.extent == *extent && at.block == *block)
                && let Ok(idx) = self.touched.binary_search_by_key(extent, |&(e, _, _)| e)
            {
                self.live_rem[idx] += 1;
            }
        }
        self.survivors.clear();
        self.places.clear();
        Ok(())
    }

    /// Adds the live blocks of `uncounted`, extents of `touched` and the blocks each holds, to
    /// `live_rem`, reading their owners, but those `owners_cache` has, which keeps those of the ones
    /// with any live.
    pub(super) async fn count(
        &mut self,
        source: Source<'_>,
        block_size: usize,
        (tree, owners_cache): (&mut Tree, &mut OwnerCache),
        uncounted: &[(ExtentId, u32)],
        cancel: Option<&AtomicBool>,
    ) -> Result<(), Error> {
        // Bound in-flight decoded owner trailers and survivor lookups so cold discards over
        // large committed ranges stay O(tree nodes) in heap memory instead of holding every
        // extent's owners simultaneously (board 2564, review 498 #3124, review 499 #3128).
        const OWNER_READ_BLOCKS: u64 = 4096;
        const OWNER_STREAM_BLOCKS: usize = 2048;
        let mut cursor = 0usize;
        while cursor < uncounted.len() {
            check_cancel(cancel)?;
            let (first_extent, first_blocks) = uncounted[cursor];
            if u64::from(first_blocks) > OWNER_READ_BLOCKS {
                // Oversized extent (e.g. `max_extent_blocks = 32768`): stream its owner
                // trailer in block-aligned chunks without ever holding the whole trailer or
                // more than `SURVIVOR_LOOKUP_BATCH` survivors at once (review 499 #3128).
                cursor += 1;
                if owners_cache.contains(&first_extent) {
                    let cached_len = owners_cache.get(&first_extent).len();
                    let mut offset = 0usize;
                    while offset < cached_len {
                        let end = (offset + SURVIVOR_LOOKUP_BATCH).min(cached_len);
                        let owners = &owners_cache.get(&first_extent)[offset..end];
                        for (i, owner) in owners.iter().enumerate() {
                            let block = (offset + i) as u32;
                            self.consider(first_extent, block, owner);
                        }
                        self.flush(source, tree, cancel).await?;
                        offset = end;
                    }
                } else {
                    let total_bytes =
                        format::owner_bytes(first_blocks, block_size).with_context(|| {
                            format!(
                                "unbounded owners list for {first_extent:?}: \
                                 {first_blocks} blocks of {block_size} bytes"
                            )
                        })?;
                    let base_offset = u64::from(first_blocks)
                        .checked_mul(block_size as u64)
                        .with_context(|| format!("owners offset overflow for {first_extent:?}"))?;
                    let chunk_bytes = OWNER_STREAM_BLOCKS
                        .saturating_mul(format::OWNER_BYTES)
                        .div_ceil(block_size)
                        .max(1)
                        .saturating_mul(block_size);
                    let mut byte_off = 0usize;
                    let mut block_idx = 0u32;
                    let mut carry = [0u8; format::OWNER_BYTES];
                    let mut carry_len = 0usize;
                    while byte_off < total_bytes {
                        check_cancel(cancel)?;
                        let read_len = (total_bytes - byte_off).min(chunk_bytes);
                        let read_off =
                            base_offset.checked_add(byte_off as u64).with_context(|| {
                                format!("owners chunk offset overflow for {first_extent:?}")
                            })?;
                        let bytes = read_bytes(source, first_extent, read_off, read_len).await?;
                        let mut slice: &[u8] = &bytes;
                        if byte_off == 0 {
                            format::check_owners_header(slice, first_blocks)
                                .with_context(|| format!("the owners of {first_extent:?}"))?;
                            slice = slice.get(format::OWNERS_HEADER..).with_context(|| {
                                format!("the owners of {first_extent:?}: list ends early")
                            })?;
                        }
                        if carry_len > 0 && block_idx < first_blocks {
                            let take = (format::OWNER_BYTES - carry_len).min(slice.len());
                            carry[carry_len..carry_len + take].copy_from_slice(&slice[..take]);
                            carry_len += take;
                            slice = &slice[take..];
                            if carry_len == format::OWNER_BYTES {
                                let owner = Owner::from_le_bytes(carry);
                                self.consider(first_extent, block_idx, &owner);
                                block_idx += 1;
                                carry_len = 0;
                                if self.full() {
                                    self.flush(source, tree, cancel).await?;
                                }
                            }
                        }
                        while block_idx < first_blocks && slice.len() >= format::OWNER_BYTES {
                            let (head, rest) = slice.split_at(format::OWNER_BYTES);
                            let raw: [u8; format::OWNER_BYTES] = head.try_into().unwrap();
                            let owner = Owner::from_le_bytes(raw);
                            self.consider(first_extent, block_idx, &owner);
                            block_idx += 1;
                            slice = rest;
                            if self.full() {
                                self.flush(source, tree, cancel).await?;
                            }
                        }
                        if block_idx < first_blocks && !slice.is_empty() {
                            carry[..slice.len()].copy_from_slice(slice);
                            carry_len = slice.len();
                        }
                        self.flush(source, tree, cancel).await?;
                        byte_off += read_len;
                    }
                    ensure!(
                        block_idx == first_blocks,
                        "the owners of {first_extent:?}: list ends early"
                    );
                }
                continue;
            }
            let start = cursor;
            let mut batch_blocks = 0u64;
            while cursor < uncounted.len() {
                let blocks = u64::from(uncounted[cursor].1);
                if blocks > OWNER_READ_BLOCKS || batch_blocks + blocks > OWNER_READ_BLOCKS {
                    break;
                }
                batch_blocks += blocks;
                cursor += 1;
            }
            let batch = &uncounted[start..cursor];
            let missing: Vec<(ExtentId, u32)> = batch
                .iter()
                .copied()
                .filter(|(extent, _)| !owners_cache.contains(extent))
                .collect();
            let fetched = if missing.is_empty() {
                HashMap::new()
            } else {
                read_all_owners(source, missing, block_size).await?
            };
            for &(extent, _) in batch {
                let owners_len =
                    fetched.get(&extent).map_or_else(|| owners_cache.get(&extent).len(), Vec::len);
                let mut offset = 0usize;
                while offset < owners_len {
                    let end = (offset + SURVIVOR_LOOKUP_BATCH).min(owners_len);
                    let owners: &[Owner] = fetched
                        .get(&extent)
                        .map(Vec::as_slice)
                        .unwrap_or_else(|| owners_cache.get(&extent));
                    for (i, owner) in owners[offset..end].iter().enumerate() {
                        let block = (offset + i) as u32;
                        self.consider(extent, block, owner);
                    }
                    if self.full() {
                        self.flush(source, tree, cancel).await?;
                    }
                    offset = end;
                }
            }
            self.flush(source, tree, cancel).await?;
            // Cache owners only for extents that still have live blocks so dead extents'
            // trailers drop at the end of each batch instead of accumulating in `owners_cache`.
            let mut inserted = false;
            for (extent, owners) in fetched {
                let still_live = self
                    .touched
                    .binary_search_by_key(&extent, |&(e, _, _)| e)
                    .is_ok_and(|idx| self.live_rem[idx] > 0);
                if still_live {
                    owners_cache.insert_untrimmed(extent, owners.into_boxed_slice());
                    inserted = true;
                }
            }
            if inserted {
                owners_cache.trim(&BTreeSet::new());
            }
        }
        Ok(())
    }
}

/// Reads the chunks `reads` names, each by its extent, the block of it and the chunk's index,
/// neighbours in one read, into `rewritten`. None is kept in the device's cache of extents
/// ([`Device::read_no_fill`]): they are read to be written elsewhere.
pub(super) async fn read_rewrites(
    source: Source<'_>,
    block_size: usize,
    reads: Vec<(ExtentId, u32, u64)>,
    rewritten: &mut BTreeMap<u64, RewrittenEntry>,
    cancel: Option<&AtomicBool>,
) -> Result<(), Error> {
    check_cancel(cancel)?;
    let max_run = (TRANSFER_PIECE / block_size).max(1);
    let mut runs: Vec<(ExtentId, u32, Vec<u64>)> = Vec::new();
    for (extent, block, index) in reads {
        match runs.last_mut() {
            Some((e, start, indices))
                if *e == extent
                    && *start + indices.len() as u32 == block
                    && indices.len() < max_run =>
            {
                indices.push(index);
            }
            _ => runs.push((extent, block, vec![index])),
        }
    }
    let mut fetches = futures::stream::iter(runs)
        .map(|(extent, start, indices)| async move {
            let offset = u64::from(start) * block_size as u64;
            let len = indices.len() * block_size;
            Ok::<_, Error>((indices, read_bytes_no_fill(source, extent, offset, len).await?))
        })
        .buffered(source.in_flight());
    while let Some(fetched) = fetches.next().await {
        check_cancel(cancel)?;
        let (indices, bytes) = fetched?;
        for (index, chunk) in indices.into_iter().zip(bytes.chunks_exact(block_size)) {
            rewritten.insert(index, RewrittenEntry::Owned(chunk.into()));
        }
    }
    Ok(())
}

impl Pages {
    /// The extents the contents hold as of the last commit: every one its tree names, read whole,
    /// none of it kept.
    pub async fn extents(&self, device: &dyn Device) -> Result<BTreeSet<ExtentId>, Error> {
        let mut tree = self.tree.detached(HashMap::new(), self.tree.max_nodes);
        let mut extents = BTreeSet::new();
        for entry in &self.journal.entries {
            extents.insert(entry.extent);
        }
        tree.visit(device, 0..u64::MAX, |_, at| {
            extents.insert(at.extent);
        })
        .await?;
        Ok(extents)
    }

    pub(super) async fn compact_sparse(
        &mut self,
        source: Source<'_>,
        shape: &PlanShape,
        promoted_chunks: &[(u64, Ref)],
        rewritten: &mut BTreeMap<u64, RewrittenEntry>,
        emptying: Option<&Emptying<'_>>,
        cancel: Option<&AtomicBool>,
    ) -> Result<BTreeSet<Place>, Error> {
        let block_size = self.block_size();
        // The chunks to write: those written, those folded from the delta journal, and the live
        // ones of the extents left sparse, or of those to empty, whose live nodes are written
        // again too; and those discarded, holes. The written ones borrowed, not copied: a
        // commit's data is copied once, into the plan (TASK-583).
        let mut forced = BTreeSet::new();
        let sparse_extents =
            emptying.map_or_else(|| self.sparse.clone(), |emptying| emptying.treed.clone());
        if !sparse_extents.is_empty() {
            check_cancel(cancel)?;
            self.owners.load(source, block_size, sparse_extents.iter().copied()).await?;
            check_cancel(cancel)?;
            let sparse_owned: Vec<(ExtentId, u32, Place)> = sparse_extents
                .iter()
                .flat_map(|(extent, _)| {
                    let owners = self.owners.get(extent);
                    (0..)
                        .zip(owners.iter())
                        .map(|(block, owner)| (*extent, block, (owner.level(), owner.index())))
                })
                .collect();
            let places: Vec<Place> = sparse_owned.iter().map(|(_, _, place)| *place).collect();
            let found = self.tree.lookup_keeping(source, &places, &BTreeSet::new(), cancel).await?;
            let mut sparse_reads: Vec<(ExtentId, u32, u64)> = Vec::new();
            for ((extent, block, (level, index)), at) in sparse_owned.into_iter().zip(found) {
                let live = at.is_some_and(|at| at.extent == extent && at.block == block);
                if !live {
                    continue;
                }
                if level == 0 {
                    if index < self.cut
                        && !self.dirty.contains_key(&index)
                        && !self.discarded(index)
                        && promoted_chunks.binary_search_by_key(&index, |&(c, _)| c).is_err()
                        && !rewritten.contains_key(&index)
                    {
                        if self.recent.contains_key(&index) {
                            rewritten.insert(index, RewrittenEntry::Recent);
                        } else if let Some(mapped) =
                            self.mapped(index * block_size as u64, block_size as u64)
                        {
                            let mut chunk = vec![0; block_size].into_boxed_slice();
                            // SAFETY: `self.mapped` checked the window maps the chunk read-only,
                            // valid until `mark_stale` (which requires `&mut self`).
                            chunk.copy_from_slice(unsafe {
                                std::slice::from_raw_parts(mapped, block_size)
                            });
                            rewritten.insert(index, RewrittenEntry::Owned(chunk));
                        } else {
                            sparse_reads.push((extent, block, index));
                        }
                    }
                } else if shape.contains((level, index)) {
                    forced.insert((level, index));
                }
            }
            if !sparse_reads.is_empty() {
                read_rewrites(source, block_size, sparse_reads, rewritten, cancel).await?;
            }
        }
        Ok(forced)
    }

    pub(super) async fn scan_liveness(
        &mut self,
        source: Source<'_>,
        shape: &PlanShape,
        scratch: &mut PlanScratch,
        cancel: Option<&AtomicBool>,
    ) -> Result<(), Error> {
        let (block_size, fanout) = (self.block_size(), self.tree.fanout);

        // The extents it leaves blocks of, and how many of their blocks live on after it: when an
        // extent's exact live count is tracked in `self.live_counts`, subtract the blocks released
        // in O(1); otherwise fall back to scanning its owners in the tree once and cache the result
        // on `apply`. Coalesce per-extent directly in `touched_map` so large hole punches stay
        // O(distinct extents) rather than O(punched chunks).
        scratch.touched_map.clear();
        for &place in &scratch.left {
            if let Some(at) = self.tree.at(place) {
                scratch
                    .touched_map
                    .entry(at.extent)
                    .and_modify(|(_, count)| *count += 1)
                    .or_insert((at.blocks, 1));
            }
        }
        for range in &self.holes {
            for leaf in self.tree.leaves(range) {
                if !shape.contained((1, leaf)) {
                    continue;
                }
                let Some((_, node)) = self.tree.nodes.get(&(1, leaf)) else {
                    continue;
                };
                if node.is_empty() {
                    continue;
                }
                let leaf_start = leaf * fanout;
                let slot_start = range.start.saturating_sub(leaf_start) as usize;
                let slot_end =
                    range.end.min(leaf_start + fanout).saturating_sub(leaf_start) as usize;
                for slot in slot_start..slot_end {
                    if let Some(at) = node.get(slot) {
                        scratch
                            .touched_map
                            .entry(at.extent)
                            .and_modify(|(_, count)| *count += 1)
                            .or_insert((at.blocks, 1));
                    }
                }
            }
        }
        scratch.touched.clear();
        scratch.touched.reserve(scratch.touched_map.len());
        for (extent, (blocks, count)) in scratch.touched_map.drain() {
            scratch.touched.push((extent, blocks, count));
        }
        scratch.touched.sort_unstable_by_key(|&(extent, _, _)| extent);

        scratch.live_rem.clear();
        scratch.live_rem.reserve(scratch.touched.len());
        scratch.uncached.clear();
        for &(extent, blocks, released_n) in &scratch.touched {
            if let Some(counted) = source.counted(extent) {
                self.live_counts.entry(extent).or_insert(counted);
            }
            if let Some(&prev_live) = self.live_counts.get(&extent) {
                let remaining = prev_live.checked_sub(released_n).with_context(|| {
                    format!(
                        "corrupt tree metadata for {extent:?}: released {released_n} blocks \
                         exceeds {prev_live} live blocks"
                    )
                })?;
                scratch.live_rem.push(remaining);
            } else if released_n >= blocks {
                ensure!(
                    released_n == blocks,
                    "corrupt tree metadata for {extent:?}: released {released_n} blocks \
                     exceeds {blocks} total blocks"
                );
                // All blocks of this extent were just released, so zero blocks can survive: skip
                // downloading its owner trailer from storage (board 18707).
                scratch.live_rem.push(0);
            } else {
                scratch.live_rem.push(0);
                scratch.uncached.push((extent, blocks));
            }
        }
        source.may_count(&scratch.uncached)?;
        if !scratch.uncached.is_empty() {
            let rebuilt = scratch.rebuilt.iter().copied().collect();
            let released = (&scratch.left[..], &self.holes[..]);
            let mut scan =
                SurvivorScan::new(released, &scratch.touched, &mut scratch.live_rem, rebuilt);
            let to = (&mut self.tree, &mut self.owners);
            scan.count(source, block_size, to, &scratch.uncached, cancel).await?;
        }
        Ok(())
    }
}
