// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Extents to empty because of where they are, not of how much of them is live: what the device
//! under a block device asks of it ([`crate::BlockDevice::relocate`]). A commit writes their live
//! blocks again, as it does a sparse extent's, so that they die. What that takes of them is read
//! before the commit, with nothing locked, as they may be in the bucket alone.

use super::*;
use crate::memory::Charge;

/// The most bytes of owners read of extents a commit leaves blocks of, about: each node it rewrites
/// may be in another extent, long as any. Past it, fewer extents are emptied at once. And the most
/// of the nodes naming what those own.
const MOST_LEFT: usize = 4 << 20;

/// What is read of extents to empty them ([`crate::BlockDevice::read_relocating`]): a block written
/// once never changes, so the commit takes from here those the tree still names.
pub struct Relocating {
    /// Those the tree names, and what their blocks hold.
    owners: Vec<(ExtentId, Box<[Owner]>)>,
    /// The owners of extents the commit leaves blocks of, to count what it leaves.
    left: Vec<(ExtentId, Box<[Owner]>)>,
    /// Those the delta journal names, which the commit folds: written again, not promoted.
    journaled: BTreeSet<ExtentId>,
    /// The live data blocks of either, and of the journal's other extents the commit writes again.
    blocks: HashMap<(ExtentId, u32), Box<[u8]>>,
    /// All of that.
    _charge: Charge,
}

impl std::fmt::Debug for Relocating {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let extents = self.owners.iter().map(|(extent, _)| extent).chain(&self.journaled);
        write!(f, "{} live blocks of ", self.blocks.len())?;
        f.debug_list().entries(extents).finish()
    }
}

impl Relocating {
    /// Whether it empties the journal's `extent`.
    pub(super) fn empties(&self, extent: ExtentId) -> bool {
        self.journaled.contains(&extent)
    }

    /// The tree's extents it empties, and their owners.
    pub(super) fn take_owners(&mut self) -> Vec<(ExtentId, Box<[Owner]>)> {
        std::mem::take(&mut self.owners)
    }

    /// The owners of extents the commit leaves blocks of.
    pub(super) fn take_left(&mut self) -> Vec<(ExtentId, Box<[Owner]>)> {
        std::mem::take(&mut self.left)
    }

    /// Block `block` of `extent`, if it was live when read.
    pub(super) fn take_block(&mut self, extent: ExtentId, block: u32) -> Option<Box<[u8]>> {
        self.blocks.remove(&(extent, block))
    }
}

/// The owners of each of `extents`, which hold the blocks given; but of one the device holds no
/// more, freed since it was asked for, or whose owners don't decode, which stays as it is.
async fn read_owners_held(
    device: &dyn Device,
    extents: Vec<(ExtentId, u32)>,
    block_size: usize,
) -> Result<Vec<(ExtentId, Box<[Owner]>)>, Error> {
    let mut reads = futures::stream::iter(extents)
        .map(|(extent, blocks)| async move {
            let len = format::owner_bytes(blocks, block_size)
                .with_context(|| format!("{extent:?} of {blocks} blocks"))?;
            let offset = u64::from(blocks) * block_size as u64;
            match read_bytes_no_fill(device, extent, offset, len).await {
                Ok(bytes) => Ok(Some((extent, blocks, bytes))),
                Err(error) if error.is::<extent_device::NoExtent>() => Ok(None),
                Err(error) => Err(error),
            }
        })
        .buffered(READS_IN_FLIGHT);
    let mut owners = Vec::new();
    while let Some(read) = reads.next().await {
        let Some((extent, blocks, bytes)) = read? else { continue };
        match format::decode_owners(&bytes, blocks) {
            Ok(read) => owners.push((extent, read.into_boxed_slice())),
            // The others can be emptied, and nothing is lost by leaving this one: a commit that
            // needs its owners fails on them itself.
            Err(error) => log::warn!("block_device: not relocating {extent:?}: {error:#}"),
        }
    }
    Ok(owners)
}

impl TreeSnapshot {
    /// Reads what a commit takes to empty those of `asked`, extents and their bytes, the snapshot
    /// names, `journal` being the extents of its delta journal, each with whether the commit may
    /// promote it, writing none of it again: none if it names nothing live in any of them. Of
    /// extents whose nodes are scattered over many others, it takes the first alone
    /// ([`MOST_LEFT`]). `memory` counts what it returns.
    ///
    /// It loads the nodes the commit goes through too, to be merged into the committed tree, and
    /// the owners of the extents the commit takes blocks out of: what it would read otherwise with
    /// the block device locked.
    pub(crate) async fn read_relocating(
        mut self,
        device: &dyn Device,
        asked: &[(ExtentId, u64)],
        journal: &BTreeMap<ExtentId, bool>,
        memory: Option<Arc<MemoryTracker>>,
    ) -> Result<(Option<Relocating>, LoadedNodes), Error> {
        let block_size = self.tree.block_size;
        let mut journaled = BTreeSet::new();
        let mut treed = Vec::new();
        for &(extent, len) in asked {
            if journal.contains_key(&extent) {
                journaled.insert(extent);
            } else if let Some(blocks) = format::blocks_within(len, block_size) {
                treed.push((extent, blocks));
            }
            // Else its bytes are no blocks and their owners, and it is none of the tree's.
        }

        // The journal's blocks it writes again.
        let promoted = |at: &Ref| {
            !journaled.contains(&at.extent) && journal.get(&at.extent).copied().unwrap_or(false)
        };
        let folded: Vec<Ref> = self.journal.values().filter(|at| !promoted(at)).copied().collect();
        let (mut owners, mut live) = (Vec::new(), Vec::new());
        for (extent, blocks) in read_owners_held(device, treed, block_size).await? {
            let mut named = self.live_blocks(device, extent, &blocks).await?;
            // One the journal holds newer, the commit folds from there.
            named.retain(|(_, (level, index))| *level > 0 || !self.journal.contains_key(index));
            // One left for the journal's alone is dead once they are folded.
            if !named.is_empty() {
                owners.push((extent, blocks));
                live.push(named);
            }
        }
        // The journal names its extents until it is folded, whatever is live in them.
        if owners.is_empty() && journaled.is_empty() {
            return Ok((None, self.into_loaded()));
        }
        let left = loop {
            // The chunks and nodes the commit names anew: all the journal's, which it folds.
            let places = (self.journal.keys().map(|&index| (0, index)))
                .chain(live.iter().flatten().map(|&(_, place)| place));
            let left = self.left(device, places.collect(), &owners).await?;
            let bytes: usize = left
                .iter()
                .filter_map(|(_, blocks)| format::owner_bytes(*blocks, block_size))
                .sum();
            if bytes <= MOST_LEFT || owners.len() <= 1 {
                break left;
            }
            owners.truncate(owners.len() / 2);
            live.truncate(owners.len());
        };
        let left = read_owners_held(device, left, block_size).await?;
        // Those of nodes first, few: the pages of one extent may be anywhere, each under a leaf of
        // its own, and the commit looks up itself what is past the bound.
        let above: BTreeSet<Place> = (left.iter().flat_map(|(_, owners)| owners.iter()))
            .map(|owner| self.tree.parent((owner.level(), owner.index())))
            .collect();
        let above = above.into_iter().rev().take(MOST_LEFT / block_size);
        self.tree.load_checked_with(device, above, true, || true).await?;

        let mut reads: Vec<(ExtentId, u32, (ExtentId, u32))> =
            (folded.iter()).map(|at| (at.extent, at.block, (at.extent, at.block))).collect();
        for ((extent, _), live) in owners.iter().zip(&live) {
            let data = live.iter().filter(|(_, (level, _))| *level == 0);
            reads.extend(data.map(|&(block, _)| (*extent, block, (*extent, block))));
        }
        let owned = owners.iter().chain(&left).map(|(_, owners)| size_of_val(&**owners));
        let charge = Charge::new(memory, reads.len() * block_size + owned.sum::<usize>());
        reads.sort_unstable();
        let mut blocks = HashMap::with_capacity(reads.len());
        read_blocks(device, block_size, reads, None, |at, block| {
            blocks.insert(at, block);
        })
        .await?;
        let relocating = Relocating { owners, left, journaled, blocks, _charge: charge };
        Ok((Some(relocating), self.into_loaded()))
    }

    /// The blocks of `extent` the tree names where `owners`, theirs, say, and those places.
    async fn live_blocks(
        &mut self,
        device: &dyn Device,
        extent: ExtentId,
        owners: &[Owner],
    ) -> Result<Vec<(u32, Place)>, Error> {
        let places = || owners.iter().map(|owner| (owner.level(), owner.index()));
        let above: BTreeSet<Place> = places().map(|place| self.tree.parent(place)).collect();
        self.tree.load_checked_with(device, above, true, || true).await?;
        let named = |(block, place): &(u32, Place)| {
            self.tree.at(*place).is_some_and(|at| at.extent == extent && at.block == *block)
        };
        Ok((0..).zip(places()).filter(named).collect())
    }

    /// The extents a commit writing `places` again leaves blocks of, theirs and those of the nodes
    /// above them, and the blocks each holds: but of `emptied`, which it leaves nothing of. Loads
    /// the nodes it writes again, those of `places` among them.
    async fn left(
        &mut self,
        device: &dyn Device,
        places: BTreeSet<Place>,
        emptied: &[(ExtentId, Box<[Owner]>)],
    ) -> Result<Vec<(ExtentId, u32)>, Error> {
        let mut nodes = BTreeSet::new();
        for &place in &places {
            let mut node = if place.0 > 0 { place } else { self.tree.parent(place) };
            while self.tree.has(node) && nodes.insert(node) {
                node = self.tree.parent(node);
            }
        }
        self.tree.load_checked_with(device, nodes.iter().copied(), true, || true).await?;
        let chunks = places.iter().copied().filter(|(level, _)| *level == 0);
        let mut extents: BTreeMap<ExtentId, u32> = (nodes.into_iter().chain(chunks))
            .filter_map(|node| self.tree.at(node))
            .map(|at| (at.extent, at.blocks))
            .collect();
        for (extent, _) in emptied {
            extents.remove(extent);
        }
        Ok(extents.into_iter().collect())
    }
}
