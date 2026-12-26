// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Extents to empty because of where they are, not of how much of them is live: what the device
//! under a block device asks of it ([`crate::BlockDevice::relocate`]). A commit writes their live
//! blocks again, as it does a sparse extent's, so that they die. What that takes of them is read
//! before the commit, with nothing locked, as they may be in the bucket alone.

use super::*;

/// What is read of extents to empty them ([`crate::BlockDevice::read_relocating`]): a block written
/// once never changes, so the commit takes from here those the tree still names.
pub struct Relocating {
    /// Those the tree names, and what their blocks hold.
    owners: Vec<(ExtentId, Box<[Owner]>)>,
    /// The owners of extents the commit leaves blocks of, to count what it leaves.
    left: Vec<(ExtentId, Box<[Owner]>)>,
    /// Those the delta journal names, which the commit folds: written again, not promoted.
    journaled: BTreeSet<ExtentId>,
    /// The live data blocks of either.
    blocks: HashMap<(ExtentId, u32), Box<[u8]>>,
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
    /// names, `journal` being the extents of its delta journal: none if it names nothing live in
    /// any of them.
    ///
    /// It loads the nodes the commit goes through too, to be merged into the committed tree, and
    /// the owners of the extents the commit takes nodes out of: what it would read otherwise with
    /// the block device locked.
    pub(crate) async fn read_relocating(
        mut self,
        device: &dyn Device,
        asked: &[(ExtentId, u64)],
        journal: &BTreeSet<ExtentId>,
    ) -> Result<(Option<Relocating>, LoadedNodes), Error> {
        let block_size = self.tree.block_size;
        let mut journaled = BTreeSet::new();
        let mut treed = Vec::new();
        for &(extent, len) in asked {
            if journal.contains(&extent) {
                journaled.insert(extent);
            } else if let Some(blocks) = format::blocks_within(len, block_size) {
                treed.push((extent, blocks));
            }
            // Else its bytes are no blocks and their owners, and it is none of the tree's.
        }

        let mut reads: Vec<(ExtentId, u32, (ExtentId, u32))> = Vec::new();
        // The chunks and nodes the commit writes again.
        let mut places: Vec<Place> = Vec::new();
        for (&index, at) in self.journal.iter().filter(|(_, at)| journaled.contains(&at.extent)) {
            reads.push((at.extent, at.block, (at.extent, at.block)));
            places.push((0, index));
        }
        let owners = read_owners_held(device, treed, block_size).await?;
        for (extent, blocks) in &owners {
            for (block, place) in self.live_blocks(device, *extent, blocks).await? {
                if place.0 > 0 {
                    places.push(place);
                } else if !self.journal.contains_key(&place.1) {
                    // One the journal holds newer, the commit folds from there.
                    places.push(place);
                    reads.push((*extent, block, (*extent, block)));
                }
            }
        }
        // The journal names its extents until it is folded, whatever is live in them.
        if places.is_empty() && journaled.is_empty() {
            return Ok((None, self.into_loaded()));
        }
        let left = self.read_left(device, &places, &owners).await?;

        reads.sort_unstable();
        let mut blocks = HashMap::with_capacity(reads.len());
        read_blocks(device, block_size, reads, None, |at, block| {
            blocks.insert(at, block);
        })
        .await?;
        Ok((Some(Relocating { owners, left, journaled, blocks }), self.into_loaded()))
    }

    /// The blocks of `extent` the tree names where `owners`, theirs, say, and those places.
    async fn live_blocks(
        &mut self,
        device: &dyn Device,
        extent: ExtentId,
        owners: &[Owner],
    ) -> Result<Vec<(u32, Place)>, Error> {
        let places = || owners.iter().map(|owner| (owner.level(), owner.index()));
        self.load(device, places()).await?;
        let named = |(block, place): &(u32, Place)| {
            self.tree.at(*place).is_some_and(|at| at.extent == extent && at.block == *block)
        };
        Ok((0..).zip(places()).filter(named).collect())
    }

    /// The owners of the extents a commit writing `places` again leaves nodes of, those above
    /// them: but of `emptied`, which it leaves nothing of. Loads what looking those up takes.
    async fn read_left(
        &mut self,
        device: &dyn Device,
        places: &[Place],
        emptied: &[(ExtentId, Box<[Owner]>)],
    ) -> Result<Vec<(ExtentId, Box<[Owner]>)>, Error> {
        self.load(device, places.iter().copied()).await?;
        let mut above = BTreeSet::new();
        for &place in places {
            let mut place = self.tree.parent(place);
            while self.tree.has(place) && above.insert(place) {
                place = self.tree.parent(place);
            }
        }
        let mut extents: BTreeMap<ExtentId, u32> = (above.into_iter())
            .filter_map(|place| self.tree.at(place))
            .map(|at| (at.extent, at.blocks))
            .collect();
        for (extent, _) in emptied {
            extents.remove(extent);
        }
        let block_size = self.tree.block_size;
        let left = read_owners_held(device, extents.into_iter().collect(), block_size).await?;
        // Of nodes alone, whose lookups take only the few nodes above leaves: an extent of data
        // has no nodes, but one an older build wrote, which the commit looks up itself.
        let nodes = (left.iter().flat_map(|(_, owners)| owners.iter()))
            .map(|owner| (owner.level(), owner.index()))
            .filter(|(level, _)| *level > 0);
        self.load(device, nodes).await?;
        Ok(left)
    }

    /// Loads the nodes above `places`.
    async fn load(
        &mut self,
        device: &dyn Device,
        places: impl IntoIterator<Item = Place>,
    ) -> Result<(), Error> {
        let above: Vec<Place> = places.into_iter().map(|place| self.tree.parent(place)).collect();
        self.tree.load_checked_with(device, above, true, || true).await?;
        Ok(())
    }
}
