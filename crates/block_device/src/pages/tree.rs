// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Radix tree node representation, LRU cache, asynchronous traversal, and unlocked read snapshots.

use super::*;

/// Maximum number of committed radix-tree nodes cached in [`Tree::nodes`] (board 11677).
/// At `block_size = 4096` (`fanout = 170`, ~5.4 KiB/node), 4096 nodes cap memory at ~22 MiB
/// (~2.7 GiB of contiguous hot working set) instead of growing unboundedly to ~540 MiB on a
/// 64 GiB memory cell.
pub(crate) const MAX_CACHED_NODES: usize = 4096;

/// Maximum pooled recycled node blocks kept on [`Tree`] to avoid per-flush heap alloc/free.
pub(super) const MAX_NODE_POOL: usize = 128;

/// A cached radix-tree node stored directly in its on-disk encoded block form alongside its live
/// child count (board 15419): uses 25% less memory than `Box<[Option<Ref>]>` at 4 KiB blocks,
/// patches changed slots in place, and copies straight into `Plan::data` with no re-encoding.
pub(super) struct Node {
    pub(super) block: Box<[u8]>,
    pub(super) live: u32,
}

impl Node {
    pub(super) fn empty(
        block_size: usize,
        level: u32,
        index: u64,
        pool: &mut Vec<Box<[u8]>>,
    ) -> Self {
        let mut block = pool.pop().unwrap_or_else(|| vec![0; block_size].into_boxed_slice());
        format::init_node_block(&mut block, level, index);
        Self { block, live: 0 }
    }

    pub(super) fn clone_pooled(&self, pool: &mut Vec<Box<[u8]>>) -> Self {
        let mut block = pool.pop().unwrap_or_else(|| vec![0; self.block.len()].into_boxed_slice());
        block.copy_from_slice(&self.block);
        Self { block, live: self.live }
    }

    #[inline]
    pub(super) fn get(&self, slot: usize) -> Option<Ref> {
        format::read_ref_slot(&self.block, slot)
    }

    #[inline]
    pub(super) fn set(&mut self, slot: usize, val: Option<Ref>) {
        let prev = format::slot_is_some(&self.block, slot);
        let next = val.is_some();
        if prev != next {
            if next {
                self.live += 1;
            } else {
                self.live -= 1;
            }
        }
        format::encode_ref_slot(&mut self.block, slot, val);
    }

    pub(super) fn clear_range(&mut self, range: Range<usize>) {
        for slot in range {
            if format::slot_is_some(&self.block, slot) {
                self.live -= 1;
                format::encode_ref_slot(&mut self.block, slot, None);
            }
        }
    }

    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.live == 0
    }
}

/// A tree node's place: its level, and its index at that level.
pub(super) type Place = (u32, u64);

/// Opaque node updates produced by [`Pages::apply`] for incremental
/// [`CommittedTree::apply_tree_delta`].
pub(crate) struct TreeDelta(pub(super) Vec<(Place, Option<Arc<Node>>)>);

/// The chunks of contents of `size` bytes, in blocks of `block_size`.
pub(super) fn chunks(size: u64, block_size: usize) -> u64 {
    size.div_ceil(block_size as u64)
}

/// How many of each level a tree of `chunks` holds: chunks first, the top's one last. A tree of
/// no chunks has no nodes; one of any has one level of nodes at least.
pub(super) fn level_counts(chunks: u64, fanout: u64) -> Vec<u64> {
    let mut counts = vec![chunks];
    while chunks > 0 && (counts.len() == 1 || *counts.last().unwrap() > 1) {
        counts.push(counts.last().unwrap().div_ceil(fanout));
    }
    counts
}

/// A committed tree's shape and the nodes of it read: what lookups in it need. See the module
/// docs.
pub(super) struct Tree {
    pub(super) block_size: usize,
    pub(super) fanout: u64,
    /// The root's top node, if any.
    pub(super) top: Option<Ref>,
    /// The counts of its levels ([`level_counts`]).
    pub(super) counts: Vec<u64>,
    /// The nodes read, or written by a commit: their last-used tick and children, bounded by
    /// `max_nodes` via [`Self::trim_keeping`] (board 11677). Stored in `Arc<Node>` so committed
    /// read views and unlocked [`TreeSnapshot`]s share cached 4 KiB blocks zero-copy.
    pub(super) nodes: HashMap<Place, (u64, Arc<Node>)>,
    /// Recycled `block_size`-byte buffers from replaced or evicted nodes (board 15419).
    pub(super) node_pool: Vec<Box<[u8]>>,
    /// Monotonic recency counter for LRU eviction of clean cached nodes.
    pub(super) tick: u64,
    /// Maximum cached nodes retained after a lookup/visit/apply completes.
    pub(super) max_nodes: usize,
}

/// Geometry copied into each concurrent read so the tree can cache completed nodes.
#[derive(Clone, Copy)]
pub(super) struct NodeLevel {
    pub(super) level: u32,
    pub(super) children: u64,
    pub(super) fanout: u64,
    pub(super) block_size: usize,
}

impl NodeLevel {
    pub(super) fn child_count(self, index: u64) -> usize {
        (self.children - index * self.fanout).min(self.fanout) as usize
    }

    pub(super) fn decode(self, index: u64, block: Box<[u8]>) -> Result<Node, Error> {
        if block.len() != self.block_size {
            anyhow::bail!(
                "tree node reader returned {} bytes, expected {}",
                block.len(),
                self.block_size
            );
        }
        Tree::decode(block, (self.level, index), self.child_count(index))
    }

    pub(super) async fn read(
        self,
        device: &dyn Device,
        index: u64,
        at: Ref,
        no_fill: bool,
    ) -> Result<Node, Error> {
        let mut block = vec![0; self.block_size].into_boxed_slice();
        if no_fill {
            read_block_no_fill(device, at.extent, at.block, &mut block).await?;
        } else {
            read_block(device, at.extent, at.block, &mut block).await?;
        }
        self.decode(index, block)
    }

    pub(super) async fn warm<F, Fut>(
        self,
        index: u64,
        at: Ref,
        read_node: &mut F,
    ) -> Result<Option<Node>, Error>
    where
        F: FnMut(ExtentId, u64, usize) -> Fut,
        Fut: std::future::Future<Output = Result<Option<Box<[u8]>>, Error>>,
    {
        let offset = u64::from(at.block) * self.block_size as u64;
        read_node(at.extent, offset, self.block_size)
            .await?
            .map(|block| self.decode(index, block))
            .transpose()
    }

    pub(super) fn empty(self, index: u64) -> Node {
        Node::empty(self.block_size, self.level, index, &mut Vec::new())
    }
}

impl Tree {
    pub(super) fn level(&self, level: u32) -> NodeLevel {
        NodeLevel {
            level,
            children: self.counts[level as usize - 1],
            fanout: self.fanout,
            block_size: self.block_size,
        }
    }

    pub(crate) fn cached_node_memory_bytes(&self) -> u64 {
        let per_node = (self.block_size + std::mem::size_of::<Node>() + 64) as u64;
        let cached = (self.nodes.len() as u64).saturating_mul(per_node);
        let pooled = (self.node_pool.len() as u64).saturating_mul(self.block_size as u64);
        cached.saturating_add(pooled)
    }

    pub(super) fn decode(
        mut block: Box<[u8]>,
        (level, index): Place,
        count: usize,
    ) -> Result<Node, Error> {
        let live = format::validate_node_block(&mut block, level, index, count)?;
        Ok(Node { block, live })
    }

    pub(super) fn detached(
        &self,
        nodes: HashMap<Place, (u64, Arc<Node>)>,
        max_nodes: usize,
    ) -> Self {
        Self {
            block_size: self.block_size,
            fanout: self.fanout,
            top: self.top,
            counts: self.counts.clone(),
            nodes,
            node_pool: Vec::new(),
            tick: 0,
            max_nodes,
        }
    }

    /// Leaf indices spanning a nonempty range of chunks.
    pub(super) fn leaves(&self, chunks: &Range<u64>) -> Range<u64> {
        chunks.start / self.fanout..(chunks.end - 1) / self.fanout + 1
    }

    pub(super) fn wanted(
        &mut self,
        places: impl IntoIterator<Item = Place>,
        now: u64,
    ) -> Option<BTreeSet<Place>> {
        let mut wanted: Option<BTreeSet<Place>> = None;
        for place in places {
            let mut place = place;
            while place.0 >= 1 && self.has(place) {
                if let Some((used, _)) = self.nodes.get_mut(&place) {
                    if *used == now {
                        break;
                    }
                    *used = now;
                    place = self.parent(place);
                    continue;
                }
                if !wanted.get_or_insert_with(BTreeSet::new).insert(place) {
                    break;
                }
                place = self.parent(place);
            }
        }
        wanted
    }

    pub(super) fn reads(&self, wanted: &BTreeSet<Place>, level: u32) -> Vec<(u64, Option<Ref>)> {
        wanted
            .range((level, 0)..=(level, u64::MAX))
            .map(|&(_, index)| (index, self.at((level, index))))
            .collect()
    }

    pub(super) fn recycle(&mut self, node: Arc<Node>) {
        if self.node_pool.len() < self.max_nodes.min(MAX_NODE_POOL)
            && let Ok(owned) = Arc::try_unwrap(node)
        {
            self.node_pool.push(owned.block);
        }
    }
    pub(super) fn height(&self) -> u32 {
        self.counts.len() as u32 - 1
    }

    /// Whether the tree has `place`, of any level, chunks being level 0.
    pub(super) fn has(&self, (level, index): Place) -> bool {
        level <= self.height() && index < self.counts[level as usize]
    }

    /// The node above `place`.
    pub(super) fn parent(&self, (level, index): Place) -> Place {
        (level + 1, index / self.fanout)
    }

    pub(super) fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    /// Evicts least-recently-used unpinned cached nodes past `self.max_nodes` (evicting lower
    /// levels before upper internal levels so upper radix-tree paths stay hot), keeping the top
    /// node (when `max_nodes > 0`) and any node in `keep` (board 11677).
    ///
    /// `self.max_nodes` bounds the non-`keep` cache capacity so a large `keep` set (such as
    /// `rebuilt` during a large cold discard's `scan_liveness`, board 18707) never evicts all
    /// non-`keep` internal and leaf nodes to zero on every lookup batch.
    pub(super) fn trim_keeping(&mut self, keep: &BTreeSet<Place>) {
        self.trim_keeping_with(keep, None);
    }

    pub(super) fn trim_collecting(&mut self, evicted: &mut Vec<Arc<Node>>) {
        if self.nodes.len() > self.max_nodes {
            self.trim_keeping_with(&BTreeSet::new(), Some(evicted));
        }
    }

    /// Trims excess cached nodes without populating `self.node_pool` (used by [`CommittedTree`],
    /// which never runs `Pages::rebuild` and therefore does not consume `node_pool`).
    pub(super) fn trim_discarding(&mut self) {
        if self.nodes.len() > self.max_nodes {
            let mut dropped = Vec::new();
            self.trim_keeping_with(&BTreeSet::new(), Some(&mut dropped));
        }
    }

    fn trim_keeping_with(
        &mut self,
        keep: &BTreeSet<Place>,
        mut evicted: Option<&mut Vec<Arc<Node>>>,
    ) {
        let kept_in_cache = if keep.is_empty() {
            0
        } else {
            keep.iter().filter(|place| self.nodes.contains_key(place)).count()
        };
        if self.nodes.len() <= self.max_nodes.saturating_add(kept_in_cache) {
            return;
        }
        let top = (self.max_nodes > 0 && self.height() > 0).then_some((self.height(), 0));
        let top_kept = usize::from(top.is_some());
        let budget = self.max_nodes.saturating_sub(top_kept);
        let mut evictable: Vec<(u32, u64, Place)> = self
            .nodes
            .iter()
            .filter_map(|(&place, &(used, _))| {
                if Some(place) == top || keep.contains(&place) {
                    None
                } else {
                    Some((place.0, used, place))
                }
            })
            .collect();
        if evictable.len() <= budget {
            return;
        }
        // Evict with 25% hysteresis for large caches so hitting `max_nodes` does not trigger an
        // O(max_nodes) scan and `select_nth_unstable` on every subsequent commit/lookup.
        let target =
            if self.max_nodes >= 16 { self.max_nodes - self.max_nodes / 4 } else { self.max_nodes };
        let target_evictable = target.saturating_sub(top_kept);
        let excess = evictable.len().saturating_sub(target_evictable);
        if evictable.len() > excess {
            evictable.select_nth_unstable(excess);
            evictable.truncate(excess);
        }
        for (_, _, place) in evictable {
            if let Some((_, old)) = self.nodes.remove(&place) {
                if let Some(out) = evicted.as_deref_mut() {
                    out.push(old);
                } else {
                    self.recycle(old);
                }
            }
        }
    }

    pub(super) fn trim(&mut self) {
        if self.nodes.len() > self.max_nodes {
            self.trim_keeping(&BTreeSet::new());
        }
    }

    /// Resolves `chunks` from cached nodes + `journal` overlay without I/O, touching LRU recency.
    pub(super) fn try_runs_cached(
        &mut self,
        journal: &BTreeMap<u64, Ref>,
        chunks: Range<u64>,
    ) -> Option<Extents> {
        let committed = self.counts[0];
        let known = chunks.start.min(committed)..chunks.end.min(committed);
        if !known.is_empty() && !journal_covers(journal, &known) {
            let nodes = self.leaves(&known);
            let now = self.next_tick();
            for index in nodes {
                let mut place = (1, index);
                while place.0 >= 1 && self.has(place) {
                    let (used, _) = self.nodes.get_mut(&place)?;
                    if *used == now {
                        break;
                    }
                    *used = now;
                    place = self.parent(place);
                }
            }
        }
        Some(runs_from_tree(self, journal, chunks))
    }

    /// Snapshots this tree's root, `journal` overlay, and cached nodes along the paths to `chunks`
    /// (zero-copy via `Arc<Node>`) for unlocked node loading.
    pub(super) fn snapshot_for(
        &self,
        journal: &Arc<BTreeMap<u64, Ref>>,
        chunks: Range<u64>,
        epoch: u64,
    ) -> TreeSnapshot {
        let committed = self.counts[0];
        let known = chunks.start.min(committed)..chunks.end.min(committed);
        let mut nodes = HashMap::new();
        let mut preloaded = BTreeSet::new();
        if !known.is_empty() {
            let leaves = self.leaves(&known);
            for index in leaves {
                let mut place = (1, index);
                while place.0 >= 1 && self.has(place) {
                    if !preloaded.contains(&place)
                        && let Some((_, node)) = self.nodes.get(&place)
                    {
                        nodes.insert(place, (0, Arc::clone(node)));
                        preloaded.insert(place);
                    }
                    place = self.parent(place);
                }
            }
        }
        TreeSnapshot {
            tree: self.detached(nodes, usize::MAX),
            journal: Arc::clone(journal),
            preloaded,
            epoch,
        }
    }

    /// The ref at `place`, a chunk or a node, its node above it read: none for a hole, or outside
    /// the tree.
    pub(super) fn at(&self, place: Place) -> Option<Ref> {
        if !self.has(place) {
            return None;
        }
        if place.0 == self.height() {
            return self.top;
        }
        let (_, node) = self.nodes.get(&self.parent(place)).expect("the node above a lookup read");
        node.get((place.1 % self.fanout) as usize)
    }

    /// Whether no chunk of `chunks` holds data, as far as the nodes read say: false too if one that
    /// would say wasn't read.
    pub(super) fn known_empty(&self, chunks: &Range<u64>) -> bool {
        self.top.is_none() || self.known_empty_under((self.height(), 0), chunks)
    }

    /// [`Self::known_empty`], of the chunks under the node at `place`, which some of `chunks` are.
    fn known_empty_under(&self, (level, index): Place, chunks: &Range<u64>) -> bool {
        let Some((_, node)) = self.nodes.get(&(level, index)) else { return false };
        // The chunks each slot stands for. A top level's product may pass a u64, its only node then
        // covering them all.
        let each = self.fanout.saturating_pow(level - 1);
        let first = index * self.fanout;
        (0..self.fanout)
            .map(|slot| (slot, (first + slot).saturating_mul(each)))
            .skip_while(|&(_, start)| start.saturating_add(each) <= chunks.start)
            .take_while(|&(_, start)| start < chunks.end)
            .filter(|&(slot, _)| node.get(slot as usize).is_some())
            .all(|(slot, _)| level > 1 && self.known_empty_under((level - 1, first + slot), chunks))
    }

    /// Reads the nodes of `places`, and those above them, that it hasn't read: a level at a time,
    /// top down, reads in flight at once. Places outside the tree are left out.
    pub(super) async fn load(
        &mut self,
        device: &dyn Device,
        places: impl IntoIterator<Item = Place>,
    ) -> Result<(), Error> {
        self.load_cancellable(device, places, None).await
    }

    /// Cancellable variant of [`Tree::load`] that stops between levels/batches when `cancel` is
    /// set (board 18707).
    pub(super) async fn load_cancellable(
        &mut self,
        device: &dyn Device,
        places: impl IntoIterator<Item = Place>,
        cancel: Option<&AtomicBool>,
    ) -> Result<(), Error> {
        check_cancel(cancel)?;
        let done = self
            .load_checked_with(device, places, false, || {
                !cancel.is_some_and(|c| c.load(Ordering::Acquire))
            })
            .await?;
        if done.is_none() {
            return Err(crate::Cancelled.into());
        }
        Ok(())
    }

    /// Variant of [`Tree::load`] that reads missing radix blocks via [`Device::read_no_fill`] so
    /// cold metadata traversal during reclaim verification does not allocate `ExtentCache` slabs
    /// (board 15816, review 461 #2936).
    pub(super) async fn load_no_fill(
        &mut self,
        device: &dyn Device,
        places: impl IntoIterator<Item = Place>,
    ) -> Result<(), Error> {
        self.load_checked_with(device, places, true, || true).await?;
        Ok(())
    }

    pub(super) async fn load_checked_with(
        &mut self,
        device: &dyn Device,
        places: impl IntoIterator<Item = Place>,
        no_fill: bool,
        mut should_continue: impl FnMut() -> bool,
    ) -> Result<Option<usize>, Error> {
        let now = self.next_tick();
        let Some(wanted) = self.wanted(places, now) else {
            return Ok(Some(0));
        };
        let mut blocks_read = 0usize;
        for level in (1..=self.height()).rev() {
            let reads = self.reads(&wanted, level);
            if reads.is_empty() {
                continue;
            }
            if !should_continue() {
                return Ok(None);
            }
            let level_reads = reads.iter().filter(|(_, at)| at.is_some()).count();
            blocks_read = blocks_read.saturating_add(level_reads);
            let geometry = self.level(level);
            let mut read = futures::stream::iter(reads)
                .map(|(index, at)| async move {
                    let node = match at {
                        Some(at) => geometry.read(device, index, at, no_fill).await?,
                        None => geometry.empty(index),
                    };
                    Ok::<_, Error>((index, node))
                })
                .buffered(READS_IN_FLIGHT);
            while let Some(read) = read.next().await {
                let (index, node) = read?;
                if let Some((_, old)) = self.nodes.insert((level, index), (now, Arc::new(node))) {
                    self.recycle(old);
                }
            }
        }
        Ok(Some(blocks_read))
    }

    /// Variant of [`Tree::load`] that delegates each cold node-block read to `read_node(extent,
    /// offset, block_size)`, returning `Ok(false)` if `read_node` aborts early (e.g. speculative
    /// lookahead budget exhaustion, pressure, or cancellation; review 389 finding 2357).
    pub(super) async fn load_with<F, Fut>(
        &mut self,
        places: impl IntoIterator<Item = Place>,
        mut read_node: F,
    ) -> Result<bool, Error>
    where
        F: FnMut(ExtentId, u64, usize) -> Fut,
        Fut: std::future::Future<Output = Result<Option<Box<[u8]>>, Error>>,
    {
        let now = self.next_tick();
        let Some(wanted) = self.wanted(places, now) else {
            return Ok(true);
        };
        let block_size = self.block_size;
        for level in (1..=self.height()).rev() {
            let reads = self.reads(&wanted, level);
            if reads.is_empty() {
                continue;
            }
            let geometry = self.level(level);
            for (index, at) in reads {
                let node = if let Some(at) = at {
                    let offset = (at.block as u64) * (block_size as u64);
                    let Some(block) = read_node(at.extent, offset, block_size).await? else {
                        return Ok(false);
                    };
                    geometry.decode(index, block)?
                } else {
                    geometry.empty(index)
                };
                if let Some((_, old)) = self.nodes.insert((level, index), (now, Arc::new(node))) {
                    self.recycle(old);
                }
            }
        }
        Ok(true)
    }

    /// Visits allocated places on paths to `chunks`, top down, each level in order: reading the
    /// nodes holding any, and no node of holes. Processes each level in bounded chunks and trims
    /// cached nodes so full-tree walks stay within `max_nodes` (board 11677).
    pub(super) async fn visit(
        &mut self,
        device: &dyn Device,
        chunks: Range<u64>,
        visit: impl FnMut(Place, Ref),
    ) -> Result<(), Error> {
        self.visit_cancellable(device, chunks, None, visit).await
    }

    pub(super) async fn visit_cancellable(
        &mut self,
        device: &dyn Device,
        chunks: Range<u64>,
        cancel: Option<&AtomicBool>,
        mut visit: impl FnMut(Place, Ref),
    ) -> Result<(), Error> {
        let Some(top) = self.top else { return Ok(()) };
        let chunks = chunks.start..chunks.end.min(self.counts[0]);
        if chunks.is_empty() {
            return Ok(());
        }
        // The first and last places of each level on paths to them.
        let mut boundary = vec![(chunks.start, chunks.end - 1)];
        for level in 1..=self.height() {
            let (first, last) = boundary[level as usize - 1];
            boundary.push((first / self.fanout, last / self.fanout));
        }
        visit((self.height(), 0), top);
        let chunk_len = self.max_nodes.clamp(1, 256);
        let mut nodes = vec![0];
        for level in (1..=self.height()).rev() {
            let mut below = Vec::new();
            for batch in nodes.chunks(chunk_len) {
                check_cancel(cancel)?;
                self.load_cancellable(device, batch.iter().map(|&index| (level, index)), cancel)
                    .await?;
                for &index in batch {
                    let node = &self.nodes[&(level, index)].1;
                    let (first, last) = boundary[level as usize - 1];
                    let base = index * self.fanout;
                    let slot_start = first.saturating_sub(base) as usize;
                    let slot_end = ((last + 1).saturating_sub(base)).min(self.fanout) as usize;
                    for slot in slot_start..slot_end {
                        if let Some(child) = node.get(slot) {
                            let child_index = base + slot as u64;
                            visit((level - 1, child_index), child);
                            if level > 1 {
                                below.push(child_index);
                            }
                        }
                    }
                }
                self.trim();
            }
            nodes = below;
        }
        Ok(())
    }

    /// The refs at `places`, read as needed, keeping `keep` pinned during eviction.
    pub(super) async fn lookup_keeping(
        &mut self,
        device: &dyn Device,
        places: &[Place],
        keep: &BTreeSet<Place>,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<Option<Ref>>, Error> {
        let parents: Vec<Place> = places.iter().map(|place| self.parent(*place)).collect();
        self.load_cancellable(device, parents, cancel).await?;
        let found = places.iter().map(|place| self.at(*place)).collect();
        self.trim_keeping(keep);
        Ok(found)
    }
}

/// Computes contiguous committed runs for `chunks` from a tree whose needed nodes are already
/// loaded, overlaid by any committed delta-journal entries.
pub(super) fn runs_from_tree(
    tree: &Tree,
    journal: &BTreeMap<u64, Ref>,
    chunks: Range<u64>,
) -> Extents {
    let committed = tree.counts[0];
    let block_size = tree.block_size as u64;
    let contents = |index: u64| {
        if index >= committed {
            return None;
        }
        let at = journal.get(&index).copied().or_else(|| tree.at((0, index)));
        match at {
            None => Some(Contents::Zeros),
            Some(at) => {
                Some(Contents::Extent { extent: at.extent, offset: at.block as u64 * block_size })
            }
        }
    };
    let mut runs: Extents = Vec::new();
    for index in chunks {
        let next = contents(index);
        if let Some((run, last)) = runs.last_mut() {
            let follows = match (last, next) {
                (None, None) | (Some(Contents::Zeros), Some(Contents::Zeros)) => true,
                (
                    Some(Contents::Extent { extent, offset }),
                    Some(Contents::Extent { extent: next_extent, offset: next_offset }),
                ) => {
                    *extent == next_extent
                        && *offset + (run.end - run.start) * block_size == next_offset
                }
                _ => false,
            };
            if follows {
                run.end = index + 1;
                continue;
            }
        }
        runs.push((index..index + 1, next));
    }
    runs
}

/// Point-in-time snapshot of a committed tree's root, delta-journal overlay, and cached ancestor
/// nodes so missing nodes can be loaded from `device` without holding `BlockDevice`'s mutex
/// (review 380 finding 2300).
pub(crate) struct TreeSnapshot {
    pub(super) tree: Tree,
    pub(super) journal: Arc<BTreeMap<u64, Ref>>,
    pub(super) preloaded: BTreeSet<Place>,
    pub(super) epoch: u64,
}

/// A single contiguous extent read piece coalesced up to [`TRANSFER_PIECE`] (board 16872).
pub(crate) struct ExtentPiece {
    pub(super) buf_offset: usize,
    pub(super) copy_len: usize,
    pub(super) extent: ExtentId,
    pub(super) extent_offset: u64,
    pub(super) within: usize,
    pub(super) transfer_len: usize,
}

/// One uncommitted-miss chunk scheduled for unlocked committed reading (board 16872).
pub(crate) struct UnresolvedChunk {
    pub(crate) index: u64,
    pub(crate) buf_offset: usize,
    pub(crate) within: usize,
    pub(crate) len: usize,
}

/// Plan returned by [`Pages::plan_unlocked_read`] under a brief `BlockDevice` lock so radix node
/// loading and extent reads can execute without holding the mutex (board 16872).
pub(crate) struct UnlockedReadPlan {
    pub(crate) total_len: usize,
    pub(crate) unresolved: Vec<UnresolvedChunk>,
    pub(crate) runs: Option<Result<Extents, TreeSnapshot>>,
}

/// Appends one committed chunk to `pieces`, coalescing contiguous blocks of the same extent up to
/// [`TRANSFER_PIECE`] when both destination and extent offsets are adjacent.
pub(super) fn push_extent_piece(
    pieces: &mut Vec<ExtentPiece>,
    block_size: usize,
    buf_offset: usize,
    within: usize,
    len: usize,
    extent: ExtentId,
    extent_offset: u64,
) {
    let max_transfer = TRANSFER_PIECE.max(block_size);
    if let Some(prev) = pieces.last_mut()
        && prev.buf_offset + prev.copy_len == buf_offset
        && within == 0
        && prev.within + prev.copy_len == prev.transfer_len
        && prev.extent == extent
        && prev.extent_offset + prev.transfer_len as u64 == extent_offset
        && prev.transfer_len + block_size <= max_transfer
    {
        prev.copy_len += len;
        prev.transfer_len += block_size;
        return;
    }
    pieces.push(ExtentPiece {
        buf_offset,
        copy_len: len,
        extent,
        extent_offset,
        within,
        transfer_len: block_size,
    });
}

/// Resolves `unresolved` chunks against committed `runs`: fills holes with zeros in `buf` and
/// returns coalesced [`ExtentPiece`] reads for extent-backed chunks (board 16872).
pub(crate) fn build_extent_pieces_from_runs(
    block_size: u64,
    buf: &mut [u8],
    unresolved: &[UnresolvedChunk],
    runs: &Extents,
) -> Vec<ExtentPiece> {
    let mut pieces = Vec::new();
    let mut run_idx = 0usize;
    for chunk in unresolved {
        while run_idx < runs.len() && runs[run_idx].0.end <= chunk.index {
            run_idx += 1;
        }
        let contents = runs.get(run_idx).filter(|(r, _)| r.contains(&chunk.index));
        match contents {
            Some((range, Some(Contents::Extent { extent, offset }))) => {
                let extent_offset = offset + (chunk.index - range.start) * block_size;
                push_extent_piece(
                    &mut pieces,
                    block_size as usize,
                    chunk.buf_offset,
                    chunk.within,
                    chunk.len,
                    *extent,
                    extent_offset,
                );
            }
            _ => {
                buf[chunk.buf_offset..chunk.buf_offset + chunk.len].fill(0);
            }
        }
    }
    pieces
}

/// Executes coalesced [`ExtentPiece`] reads into disjoint slices of `buf`, issuing multi-extent
/// reads concurrently up to [`READS_IN_FLIGHT`] while allocating each transfer buffer inside its
/// bounded task to avoid `TransferBudget` deadlocks (board 16872).
pub(crate) async fn read_extent_pieces(
    device: &dyn Device,
    no_fill: bool,
    buf: &mut [u8],
    pieces: Vec<ExtentPiece>,
) -> Result<(), Error> {
    if pieces.is_empty() {
        return Ok(());
    }
    if pieces.len() == 1 {
        let p = pieces.into_iter().next().unwrap();
        let mut transfer = device.allocate_buffer(p.transfer_len).await;
        if no_fill {
            device.read_no_fill(p.extent, p.extent_offset, transfer.as_mut()).await?;
        } else {
            device.read(p.extent, p.extent_offset, transfer.as_mut()).await?;
        }
        transfer
            .subslice(p.within..p.within + p.copy_len)
            .copy_to_slice(&mut buf[p.buf_offset..p.buf_offset + p.copy_len]);
        return Ok(());
    }
    pub(super) async fn read_one(
        device: &dyn Device,
        no_fill: bool,
        p: ExtentPiece,
        dst: &mut [u8],
    ) -> Result<(), Error> {
        let mut transfer = device.allocate_buffer(p.transfer_len).await;
        if no_fill {
            device.read_no_fill(p.extent, p.extent_offset, transfer.as_mut()).await?;
        } else {
            device.read(p.extent, p.extent_offset, transfer.as_mut()).await?;
        }
        transfer.subslice(p.within..p.within + p.copy_len).copy_to_slice(dst);
        Ok(())
    }
    let mut cursor = 0usize;
    let mut rest = buf;
    let mut futs = Vec::with_capacity(pieces.len());
    for p in pieces {
        debug_assert!(p.buf_offset >= cursor);
        let skip = p.buf_offset - cursor;
        let (_, after_skip) = rest.split_at_mut(skip);
        let (dst, tail) = after_skip.split_at_mut(p.copy_len);
        cursor = p.buf_offset + p.copy_len;
        rest = tail;
        futs.push(read_one(device, no_fill, p, dst));
    }
    let mut stream = futures::stream::iter(futs).buffer_unordered(READS_IN_FLIGHT);
    while let Some(res) = stream.next().await {
        res?;
    }
    Ok(())
}

/// Tree nodes loaded during an unlocked [`TreeSnapshot::runs_checked`] call, tagged with
/// `Inner::tree_epoch` so they are merged back only if no commit, stage, or rollback replaced the
/// tree meanwhile (review 387 finding 2327).
pub(crate) struct LoadedNodes {
    pub(crate) epoch: u64,
    pub(super) nodes: HashMap<Place, Arc<Node>>,
}

impl LoadedNodes {
    pub(crate) fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }
}

/// Committed radix tree + delta-journal overlay held behind `BlockDevice::committed` (never held
/// across device I/O) so `runs*`, `try_runs_cached*`, `warm_tree*`, and `resolve_extents_async`
/// never block behind concurrent cold flushes, discards, or staging.
pub(crate) struct CommittedTree {
    tree: Tree,
    journal: Arc<BTreeMap<u64, Ref>>,
    merge_gen: u64,
}

impl CommittedTree {
    pub(crate) fn from_pages(pages: &Pages) -> Self {
        let mut nodes = HashMap::with_capacity(pages.tree.nodes.len());
        for (&place, &(used, ref node)) in &pages.tree.nodes {
            nodes.insert(place, (used, Arc::clone(node)));
        }
        Self {
            tree: pages.tree.detached(nodes, pages.tree.max_nodes),
            journal: Arc::clone(&pages.journal.overlay),
            merge_gen: 0,
        }
    }

    pub(crate) fn merge_gen(&self) -> u64 {
        self.merge_gen
    }

    pub(crate) fn set_max_nodes(&mut self, max_nodes: usize) {
        self.tree.max_nodes = max_nodes;
        self.tree.node_pool.clear();
        self.tree.node_pool.shrink_to_fit();
        self.tree.trim_discarding();
        self.tree.nodes.shrink_to(max_nodes);
    }

    pub(crate) fn cached_node_memory_bytes(&self) -> u64 {
        self.tree.cached_node_memory_bytes()
    }

    pub(crate) fn try_runs_cached(&mut self, chunks: Range<u64>) -> Option<Extents> {
        self.tree.try_runs_cached(&self.journal, chunks)
    }

    /// Whether the last commit holds nothing in `chunks`, as far as is known without a read.
    pub(crate) fn known_empty(&self, chunks: Range<u64>) -> bool {
        self.journal.range(chunks.clone()).next().is_none() && self.tree.known_empty(&chunks)
    }

    pub(crate) fn snapshot_tree_for(&self, chunks: Range<u64>, epoch: u64) -> TreeSnapshot {
        self.tree.snapshot_for(&self.journal, chunks, epoch)
    }

    pub(crate) fn snapshot_tree_root(&self, epoch: u64) -> TreeSnapshot {
        let mut nodes = HashMap::new();
        let mut preloaded = BTreeSet::new();
        let copy_all = self.tree.nodes.len() <= 64;
        for (&place, (_, node)) in &self.tree.nodes {
            if copy_all || place.0 >= 2 {
                nodes.insert(place, (0, Arc::clone(node)));
                preloaded.insert(place);
            }
        }
        TreeSnapshot {
            tree: self.tree.detached(nodes, usize::MAX),
            journal: Arc::clone(&self.journal),
            preloaded,
            epoch,
        }
    }

    pub(crate) fn merge_loaded_nodes(&mut self, loaded: LoadedNodes) {
        if loaded.nodes.is_empty() {
            return;
        }
        let now = self.tree.next_tick();
        let mut inserted = false;
        for (place, node) in loaded.nodes {
            if self.tree.has(place) && !self.tree.nodes.contains_key(&place) {
                self.tree.nodes.insert(place, (now, node));
                inserted = true;
            }
        }
        if inserted {
            self.tree.trim_discarding();
            self.merge_gen = self.merge_gen.wrapping_add(1);
        }
    }

    pub(crate) fn apply_journal_overlay(&mut self, overlay: Arc<BTreeMap<u64, Ref>>) {
        self.journal = overlay;
    }

    /// Absorbs any cached nodes from `pages.tree` (when both reference the same committed tree
    /// root), trims `self.tree` to `max_nodes`, and either clears `pages.tree.nodes` (unmapped
    /// devices, leaving `self.tree` as the sole cache at rest) or prunes `pages.tree.nodes` to
    /// keys retained in `self.tree`. Returns evicted nodes so `Pages::recycle_nodes` can refill
    /// `node_pool` after releasing the committed lock.
    pub(crate) fn absorb_and_prune_pages(
        &mut self,
        pages: &mut Pages,
        clear_pages: bool,
    ) -> RetiredNodes {
        let mut retired = Vec::new();
        if pages.tree.top == self.tree.top && pages.tree.counts == self.tree.counts {
            let now = self.tree.next_tick();
            for (&place, (_, node)) in &pages.tree.nodes {
                if self.tree.has(place) && !self.tree.nodes.contains_key(&place) {
                    self.tree.nodes.insert(place, (now, Arc::clone(node)));
                }
            }
            self.tree.trim_collecting(&mut retired);
        }
        if clear_pages {
            pages.tree.nodes.clear();
        } else {
            pages.tree.nodes.retain(|place, _| self.tree.nodes.contains_key(place));
        }
        RetiredNodes(retired)
    }

    /// Applies `delta` from `Pages::apply` onto the committed view, absorbs any newly loaded nodes
    /// from `pages.tree` so both stay bounded by a single `max_nodes` budget, and returns
    /// replaced/evicted nodes so the caller can recycle their 4 KiB buffers back into
    /// `pages.tree.node_pool` once the committed lock is released.
    pub(crate) fn apply_tree_delta(
        &mut self,
        pages: &mut Pages,
        delta: &TreeDelta,
        clear_pages: bool,
    ) -> RetiredNodes {
        let counts = &pages.tree.counts;
        let n = counts[0];
        let old_n = self.tree.counts[0];
        let height = counts.len() as u32 - 1;
        let now = self.tree.next_tick();
        let mut retired = Vec::with_capacity(delta.0.len());
        if height < self.tree.height() || n < old_n {
            self.tree.nodes.retain(|(level, index), (_, node)| {
                let keep =
                    *level <= height && *index < counts.get(*level as usize).copied().unwrap_or(0);
                if !keep {
                    retired.push(Arc::clone(node));
                }
                keep
            });
        }
        for (place, node) in &delta.0 {
            let old = match node {
                Some(node) => self.tree.nodes.insert(*place, (now, Arc::clone(node))),
                None => self.tree.nodes.remove(place),
            };
            if let Some((_, old)) = old {
                retired.push(old);
            }
        }
        self.tree.top = pages.tree.top;
        self.tree.counts.clone_from(counts);
        for (&place, (_, node)) in &pages.tree.nodes {
            if self.tree.has(place) && !self.tree.nodes.contains_key(&place) {
                self.tree.nodes.insert(place, (now, Arc::clone(node)));
            }
        }
        self.tree.trim_collecting(&mut retired);
        if clear_pages {
            pages.tree.nodes.clear();
        } else {
            pages.tree.nodes.retain(|place, _| self.tree.nodes.contains_key(place));
        }
        self.journal = Arc::clone(&pages.journal.overlay);
        RetiredNodes(retired)
    }

    /// Replaces the committed view from `pages` (when sealing a `stage()` batch), keeping both
    /// caches unified under one `max_nodes` budget and returning replaced nodes for recycling.
    pub(crate) fn replace_from_pages(
        &mut self,
        pages: &mut Pages,
        clear_pages: bool,
    ) -> RetiredNodes {
        let mut retired: Vec<Arc<Node>> =
            self.tree.nodes.drain().map(|(_, (_, node))| node).collect();
        self.tree.top = pages.tree.top;
        self.tree.counts.clone_from(&pages.tree.counts);
        let now = self.tree.next_tick();
        for (&place, (_, node)) in &pages.tree.nodes {
            self.tree.nodes.insert(place, (now, Arc::clone(node)));
        }
        self.tree.trim_collecting(&mut retired);
        if clear_pages {
            pages.tree.nodes.clear();
        } else {
            pages.tree.nodes.retain(|place, _| self.tree.nodes.contains_key(place));
        }
        self.journal = Arc::clone(&pages.journal.overlay);
        RetiredNodes(retired)
    }

    /// Seeds `pages.tree` with any newly warmed `Arc<Node>`s cached by unlocked readers when both
    /// point to the same committed tree root.
    pub(crate) fn seed_into_pages(&self, pages: &mut Pages) {
        if pages.tree.top != self.tree.top || pages.tree.counts != self.tree.counts {
            return;
        }
        let now = pages.tree.next_tick();
        let mut inserted = false;
        for (&place, (_, node)) in &self.tree.nodes {
            if !pages.tree.nodes.contains_key(&place) {
                pages.tree.nodes.insert(place, (now, Arc::clone(node)));
                inserted = true;
            }
        }
        if inserted {
            pages.tree.trim();
        }
    }
}

/// Opaque batch of replaced/evicted committed-view nodes handed back to [`Pages::recycle_nodes`]
/// so the final unique `Arc<Node>` owner can return its 4 KiB buffer to `Tree::node_pool`.
pub(crate) struct RetiredNodes(pub(super) Vec<Arc<Node>>);

impl TreeSnapshot {
    pub(super) fn into_loaded(self) -> LoadedNodes {
        let preloaded = self.preloaded;
        let nodes = self
            .tree
            .nodes
            .into_iter()
            .filter(|(place, _)| !preloaded.contains(place))
            .map(|(place, (_, node))| (place, node))
            .collect();
        LoadedNodes { epoch: self.epoch, nodes }
    }

    pub(super) fn empty_loaded(&self) -> LoadedNodes {
        LoadedNodes { epoch: self.epoch, nodes: HashMap::new() }
    }

    pub(crate) async fn runs_checked(
        self,
        device: &dyn Device,
        chunks: Range<u64>,
        should_continue: impl FnMut() -> bool,
    ) -> Result<Option<(Extents, LoadedNodes, usize)>, Error> {
        self.runs_checked_with(device, chunks, false, should_continue).await
    }

    pub(crate) async fn runs_checked_with(
        mut self,
        device: &dyn Device,
        chunks: Range<u64>,
        no_fill: bool,
        should_continue: impl FnMut() -> bool,
    ) -> Result<Option<(Extents, LoadedNodes, usize)>, Error> {
        let committed = self.tree.counts[0];
        let known = chunks.start.min(committed)..chunks.end.min(committed);
        let blocks_read = if !known.is_empty() && !journal_covers(&self.journal, &known) {
            let nodes = self.tree.leaves(&known);
            let Some(read) = self
                .tree
                .load_checked_with(device, nodes.map(|index| (1, index)), no_fill, should_continue)
                .await?
            else {
                return Ok(None);
            };
            read
        } else {
            0
        };
        let runs = runs_from_tree(&self.tree, &self.journal, chunks);
        Ok(Some((runs, self.into_loaded(), blocks_read)))
    }

    pub(crate) async fn runs_with<F, Fut>(
        mut self,
        chunks: Range<u64>,
        read_node: F,
    ) -> Result<Option<(Extents, LoadedNodes)>, Error>
    where
        F: FnMut(ExtentId, u64, usize) -> Fut,
        Fut: std::future::Future<Output = Result<Option<Box<[u8]>>, Error>>,
    {
        let committed = self.tree.counts[0];
        let known = chunks.start.min(committed)..chunks.end.min(committed);
        if !known.is_empty() && !journal_covers(&self.journal, &known) {
            let nodes = self.tree.leaves(&known);
            if !self.tree.load_with(nodes.map(|index| (1, index)), read_node).await? {
                return Ok(None);
            }
        }
        let runs = runs_from_tree(&self.tree, &self.journal, chunks);
        Ok(Some((runs, self.into_loaded())))
    }

    /// Walks only non-hole committed radix-tree subtrees overlapping sorted, disjoint `chunk_ranges`
    /// top-down (DFS, `O(height)` peak node memory, `no_fill = true` so cold metadata reads never
    /// allocate `ExtentCache` slabs), returning sorted, disjoint chunk ranges that hold a committed
    /// data extent (including delta-journal overrides). Empty images and holes allocate zero leaf
    /// buffers and perform zero I/O.
    pub(crate) async fn non_hole_runs(
        &self,
        device: &dyn Device,
        chunk_ranges: &[Range<u64>],
    ) -> Result<Vec<Range<u64>>, Error> {
        let committed = self.tree.counts[0];
        if committed == 0 || chunk_ranges.is_empty() {
            return Ok(Vec::new());
        }
        let mut clipped: Vec<Range<u64>> = Vec::new();
        for r in chunk_ranges {
            let s = r.start.min(committed);
            let e = r.end.min(committed);
            if s < e {
                match clipped.last_mut() {
                    Some(last) if s <= last.end => last.end = last.end.max(e),
                    _ => clipped.push(s..e),
                }
            }
        }
        if clipped.is_empty() {
            return Ok(Vec::new());
        }
        let overlaps = |lo: u64, hi: u64| -> bool {
            let idx = clipped.partition_point(|r| r.end <= lo);
            clipped.get(idx).is_some_and(|r| r.start < hi)
        };
        let push_chunk = |out: &mut Vec<Range<u64>>, c: u64| match out.last_mut() {
            Some(last) if last.end == c => last.end = c + 1,
            Some(last) if last.start <= c && c < last.end => {}
            _ => out.push(c..c + 1),
        };
        let mut out: Vec<Range<u64>> = Vec::new();
        let h = self.tree.height();
        if let Some(top_ref) = self.tree.top
            && h > 0
        {
            let fanout = self.tree.fanout;
            let mut strides = vec![1u64; (h + 1) as usize];
            for lvl in 1..=h as usize {
                strides[lvl] = strides[lvl - 1].saturating_mul(fanout);
            }
            let mut stack: Vec<(u32, u64, Ref)> = vec![(h, 0, top_ref)];
            while let Some((level, index, node_ref)) = stack.pop() {
                let node_stride = strides[level as usize];
                let node_lo = index.saturating_mul(node_stride);
                let node_hi = node_lo.saturating_add(node_stride).min(committed);
                if !overlaps(node_lo, node_hi) {
                    continue;
                }
                let node: Arc<Node> = match self.tree.nodes.get(&(level, index)) {
                    Some((_, cached)) => Arc::clone(cached),
                    None => {
                        Arc::new(self.tree.level(level).read(device, index, node_ref, true).await?)
                    }
                };
                let slots = self.tree.level(level).child_count(index);
                if level == 1 {
                    let first_clip = clipped.partition_point(|r| r.end <= node_lo);
                    for clip in &clipped[first_clip..] {
                        if clip.start >= node_hi {
                            break;
                        }
                        let s_lo = (clip.start.max(node_lo) - node_lo) as usize;
                        let s_hi = (clip.end.min(node_hi) - node_lo).min(slots as u64) as usize;
                        for slot in s_lo..s_hi {
                            if node.get(slot).is_some() {
                                push_chunk(&mut out, node_lo + slot as u64);
                            }
                        }
                    }
                } else {
                    let child_level = level - 1;
                    let child_stride = strides[child_level as usize];
                    let first_clip = clipped.partition_point(|r| r.end <= node_lo);
                    let mut children: Vec<(u32, u64, Ref)> = Vec::new();
                    for slot in 0..slots {
                        let c_lo =
                            node_lo.saturating_add((slot as u64).saturating_mul(child_stride));
                        let c_hi = c_lo.saturating_add(child_stride).min(committed);
                        let rel = clipped[first_clip..].partition_point(|r| r.end <= c_lo);
                        if !clipped[first_clip + rel..].first().is_some_and(|r| r.start < c_hi) {
                            continue;
                        }
                        if let Some(child_ref) = node.get(slot) {
                            let c_idx = index.saturating_mul(fanout).saturating_add(slot as u64);
                            children.push((child_level, c_idx, child_ref));
                        }
                    }
                    stack.extend(children.into_iter().rev());
                }
            }
        }
        if !self.journal.is_empty() {
            let mut j_runs: Vec<Range<u64>> = Vec::new();
            for clip in &clipped {
                for (&idx, _) in self.journal.range(clip.clone()) {
                    push_chunk(&mut j_runs, idx);
                }
            }
            if !j_runs.is_empty() {
                if out.is_empty() {
                    out = j_runs;
                } else {
                    out.extend(j_runs);
                    out.sort_unstable_by_key(|r| r.start);
                    let mut merged: Vec<Range<u64>> = Vec::with_capacity(out.len());
                    for r in out {
                        match merged.last_mut() {
                            Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
                            _ => merged.push(r),
                        }
                    }
                    out = merged;
                }
            }
        }
        Ok(out)
    }

    /// Walks non-hole committed radix-tree nodes top-down, delegating each missing node block to
    /// `read_node(extent, offset, block_size)` (which returns `Ok(None)` for non-resident blocks so
    /// warming triggers zero I/O) and stopping early if `should_continue()` returns `false` or
    /// `max_leaves` leaf nodes have been visited (board 15654).
    pub(crate) async fn warm_with<F, Fut>(
        mut self,
        max_leaves: usize,
        mut should_continue: impl FnMut() -> bool,
        mut read_node: F,
    ) -> Result<(LoadedNodes, usize), Error>
    where
        F: FnMut(ExtentId, u64, usize) -> Fut,
        Fut: std::future::Future<Output = Result<Option<Box<[u8]>>, Error>>,
    {
        let h = self.tree.height();
        let Some(top_ref) = self.tree.top else {
            return Ok((self.empty_loaded(), 0));
        };
        if max_leaves == 0 || h == 0 || !should_continue() {
            return Ok((self.empty_loaded(), 0));
        }
        let fanout = self.tree.fanout;
        let mut loaded_count = 0usize;

        let top_place = (h, 0);
        if !self.tree.nodes.contains_key(&top_place) {
            let Some(node) = self.tree.level(h).warm(0, top_ref, &mut read_node).await? else {
                return Ok((self.empty_loaded(), 0));
            };
            self.tree.nodes.insert(top_place, (0, Arc::new(node)));
            loaded_count += 1;
        }

        let mut parent_indices: Vec<u64> = vec![0];
        let mut stopped = false;
        for level in (1..h).rev() {
            if stopped || parent_indices.is_empty() {
                break;
            }
            let geometry = self.tree.level(level);
            let mut next_refs: Vec<(u64, Ref)> = Vec::new();
            'parents: for &p_idx in &parent_indices {
                let Some((_, parent_node)) = self.tree.nodes.get(&(level + 1, p_idx)) else {
                    continue;
                };
                let slots = self.tree.level(level + 1).child_count(p_idx);
                for slot in 0..slots {
                    if let Some(child_ref) = parent_node.get(slot) {
                        let c_idx = p_idx * fanout + slot as u64;
                        next_refs.push((c_idx, child_ref));
                        if level == 1 && next_refs.len() >= max_leaves {
                            break 'parents;
                        }
                    }
                }
            }
            parent_indices.clear();
            for (c_idx, child_ref) in next_refs {
                if !should_continue() {
                    stopped = true;
                    break;
                }
                let place = (level, c_idx);
                if self.tree.nodes.contains_key(&place) {
                    parent_indices.push(c_idx);
                    continue;
                }
                let Some(node) = geometry.warm(c_idx, child_ref, &mut read_node).await? else {
                    continue;
                };
                self.tree.nodes.insert(place, (0, Arc::new(node)));
                loaded_count += 1;
                parent_indices.push(c_idx);
            }
        }

        Ok((self.into_loaded(), loaded_count))
    }

    /// Walks non-hole committed radix-tree nodes top-down from `device`, fetching each BFS level's
    /// missing nodes concurrently up to [`READS_IN_FLIGHT`], stopping early if `should_continue()`
    /// returns `false` or `max_leaves` leaf nodes have been visited (board 16874).
    pub(crate) async fn warm_device(
        mut self,
        device: &dyn Device,
        max_leaves: usize,
        should_continue: impl Fn() -> bool,
    ) -> Result<(LoadedNodes, usize), Error> {
        let h = self.tree.height();
        let Some(top_ref) = self.tree.top else {
            return Ok((self.empty_loaded(), 0));
        };
        if max_leaves == 0 || h == 0 || !should_continue() {
            return Ok((self.empty_loaded(), 0));
        }
        let fanout = self.tree.fanout;
        let mut loaded_count = 0usize;

        let top_place = (h, 0);
        if !self.tree.nodes.contains_key(&top_place) {
            let node = self.tree.level(h).read(device, 0, top_ref, false).await?;
            self.tree.nodes.insert(top_place, (0, Arc::new(node)));
            loaded_count += 1;
        }

        let mut parent_indices: Vec<u64> = vec![0];
        for level in (1..h).rev() {
            if !should_continue() || parent_indices.is_empty() {
                break;
            }
            let geometry = self.tree.level(level);
            let mut missing: Vec<(u64, Ref)> = Vec::new();
            let mut next_parents: Vec<u64> = Vec::new();
            'parents: for &p_idx in &parent_indices {
                let Some((_, parent_node)) = self.tree.nodes.get(&(level + 1, p_idx)) else {
                    continue;
                };
                let slots = self.tree.level(level + 1).child_count(p_idx);
                for slot in 0..slots {
                    if let Some(child_ref) = parent_node.get(slot) {
                        let c_idx = p_idx * fanout + slot as u64;
                        let place = (level, c_idx);
                        if self.tree.nodes.contains_key(&place) {
                            next_parents.push(c_idx);
                        } else {
                            missing.push((c_idx, child_ref));
                        }
                        if level == 1 && next_parents.len() + missing.len() >= max_leaves {
                            break 'parents;
                        }
                    }
                }
            }
            if !missing.is_empty() {
                let mut stream = futures::stream::iter(missing)
                    .map(|(c_idx, child_ref)| async move {
                        Ok::<_, Error>((
                            c_idx,
                            geometry.read(device, c_idx, child_ref, false).await?,
                        ))
                    })
                    .buffered(READS_IN_FLIGHT);
                while let Some(res) = stream.next().await {
                    if !should_continue() {
                        break;
                    }
                    let (c_idx, node) = res?;
                    self.tree.nodes.insert((level, c_idx), (0, Arc::new(node)));
                    loaded_count += 1;
                    next_parents.push(c_idx);
                }
            }
            parent_indices = next_parents;
        }

        Ok((self.into_loaded(), loaded_count))
    }
}
