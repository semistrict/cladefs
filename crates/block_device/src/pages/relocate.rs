// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Extents to empty because of where they are, not of how much of them is live: what the device
//! under a block device asks of it ([`crate::BlockDevice::relocate`]). A commit writes their live
//! blocks again, as it does a sparse extent's, so that they die.
//!
//! What that takes may be in the bucket alone, and the block device's user waits for its commits. So
//! the plan of one that empties extents reads nothing of the device ([`Source::Held`]). It goes by
//! what was read before, and lacking some, notes it and fails, nothing changed; that is then read
//! with nothing locked ([`Held::read`]), and the commit planned anew. As a block written once never
//! changes, what was read stays good whatever is committed meanwhile. No guess is made of what a
//! plan takes: only the plan says.

use super::*;
use crate::memory::Charge;
use extent_device::NoExtent;
use std::sync::{Mutex, PoisonError};

/// The nodes kept counting what is live in extents ([`TreeSnapshot::count_live`]).
const COUNTING_NODES: usize = 1024;

/// The extents counted at once.
const COUNTED_AT_ONCE: usize = 16;

/// How often a commit is planned from what is held alone. A tree's levels, its owners and its data
/// take a dozen; past that, it lacks only what the block device's user committed since the last,
/// which one that never pauses would have it lack for ever. So the plan after these reads what it
/// lacks, as that user's own next commit would, with the block device locked.
const TRIES: u32 = 32;

/// The error of a plan that lacks some of what it takes ([`Source::Held`]).
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("not all it takes is read yet")]
pub(crate) struct Unread;

/// What the contents are read from.
#[derive(Clone, Copy)]
pub(crate) enum Source<'a> {
    Device(&'a dyn Device),
    /// What was read of the device before, alone.
    Held(&'a Held),
    /// The same, and the device for the rest.
    HeldFirst(&'a Held, &'a dyn Device),
}

impl<'a> From<&'a dyn Device> for Source<'a> {
    fn from(device: &'a dyn Device) -> Self {
        Self::Device(device)
    }
}

impl Source<'_> {
    /// Reads `len` bytes of `extent` at `offset`: keeping them in the device's cache of extents, if
    /// it is to `fill` that.
    pub(super) async fn read(
        self,
        extent: ExtentId,
        offset: u64,
        len: usize,
        fill: bool,
    ) -> Result<Vec<u8>, Error> {
        let device = match self {
            Self::Device(device) => device,
            Self::Held(held) => return held.read_held(extent, offset, len).await,
            Self::HeldFirst(held, device) => match held.get(extent, offset, len)? {
                Ok(bytes) => return Ok(bytes),
                // Blocks not held, no error.
                Err(_missing) => device,
            },
        };
        let mut buffer = device.allocate_buffer(len).await;
        match fill {
            true => device.read(extent, offset, buffer.as_mut()).await,
            false => device.read_no_fill(extent, offset, buffer.as_mut()).await,
        }
        .with_context(|| format!("reading {len} bytes of {extent:?} at {offset}"))?;
        Ok(buffer.as_ref().to_vec())
    }

    /// The reads to keep in flight: all there are, of what is held, so that a plan notes at once
    /// all it lacks of them.
    pub(super) fn in_flight(self) -> usize {
        match self {
            Self::Held(_) => usize::MAX,
            Self::Device(_) | Self::HeldFirst(..) => READS_IN_FLIGHT,
        }
    }

    /// How many blocks of `extent` the committed tree names, if that was counted.
    pub(super) fn counted(self, extent: ExtentId) -> Option<u32> {
        match self {
            Self::Device(_) => None,
            Self::Held(held) | Self::HeldFirst(held, _) => held.counts.get(&extent).copied(),
        }
    }

    /// Fails if the blocks of `extents` live, each of the blocks given, are to be counted first,
    /// not by the plan.
    pub(super) fn may_count(self, extents: &[(ExtentId, u32)]) -> Result<(), Error> {
        match self {
            Self::Held(held) if !extents.is_empty() => {
                held.lacking().counts.extend(extents.iter().copied());
                Err(Unread.into())
            }
            _ => Ok(()),
        }
    }
}

/// What was read of a device to plan a commit from, and what the last plan lacked.
#[derive(Default)]
pub(crate) struct Held {
    block_size: usize,
    /// Blocks of extents, by their place in them.
    blocks: HashMap<(ExtentId, u64), Box<[u8]>>,
    /// Extents the device held no more, freed since a plan asked for them.
    gone: BTreeSet<ExtentId>,
    /// How many blocks of an extent the tree names: as of the last commit, unless the contents say
    /// otherwise ([`Pages::live_counts`]), as they do of any a commit since took a block of.
    counts: HashMap<ExtentId, u32>,
    lacking: Mutex<Lacking>,
    /// Of `blocks`.
    charge: Charge,
}

#[derive(Default)]
struct Lacking {
    blocks: BTreeSet<(ExtentId, u64)>,
    /// Extents to count, and the blocks each holds.
    counts: BTreeMap<ExtentId, u32>,
}

impl Held {
    fn lacking(&self) -> std::sync::MutexGuard<'_, Lacking> {
        self.lacking.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `len` bytes of `extent` at `offset`, whole blocks; or those of its blocks not held.
    #[allow(clippy::type_complexity)]
    fn get(
        &self,
        extent: ExtentId,
        offset: u64,
        len: usize,
    ) -> Result<Result<Vec<u8>, Vec<(ExtentId, u64)>>, Error> {
        let block_size = self.block_size as u64;
        ensure!(
            offset.is_multiple_of(block_size) && (len as u64).is_multiple_of(block_size),
            "{len} bytes of {extent:?} at {offset}, not whole blocks of {block_size}"
        );
        if self.gone.contains(&extent) {
            return Err(NoExtent(extent).into());
        }
        let first = offset / block_size;
        let blocks = || (first..first + len as u64 / block_size).map(|block| (extent, block));
        let missing: Vec<_> = blocks().filter(|at| !self.blocks.contains_key(at)).collect();
        if !missing.is_empty() {
            return Ok(Err(missing));
        }
        let mut bytes = Vec::with_capacity(len);
        for at in blocks() {
            bytes.extend_from_slice(&self.blocks[&at]);
        }
        Ok(Ok(bytes))
    }

    /// [`Held::get`], noting what isn't held, for which it fails: once whatever is read beside it
    /// was asked for too.
    async fn read_held(&self, extent: ExtentId, offset: u64, len: usize) -> Result<Vec<u8>, Error> {
        let missing = match self.get(extent, offset, len)? {
            Ok(bytes) => return Ok(bytes),
            Err(missing) => missing,
        };
        self.lacking().blocks.extend(missing);
        let mut asked = false;
        std::future::poll_fn(|cx| match std::mem::replace(&mut asked, true) {
            true => std::task::Poll::Ready(()),
            false => {
                cx.waker().wake_by_ref();
                std::task::Poll::Pending
            }
        })
        .await;
        Err(Unread.into())
    }

    /// Reads what the last plan lacked of `device`, whose committed tree `tree` is.
    async fn read(&mut self, device: &dyn Device, tree: TreeSnapshot) -> Result<(), Error> {
        let block_size = self.block_size;
        let lacking = std::mem::take(&mut *self.lacking());
        let most = (TRANSFER_PIECE / block_size).max(1) as u64;
        let mut runs: Vec<(ExtentId, Range<u64>)> = Vec::new();
        for &(extent, block) in &lacking.blocks {
            match runs.last_mut() {
                Some((last, run))
                    if *last == extent && run.end == block && block - run.start < most =>
                {
                    run.end += 1;
                }
                _ => runs.push((extent, block..block + 1)),
            }
        }
        self.charge.add(lacking.blocks.len() * block_size);
        let mut reads = futures::stream::iter(runs)
            .map(|(extent, run)| async move {
                let len = (run.end - run.start) as usize * block_size;
                let offset = run.start * block_size as u64;
                (extent, run.start, read_bytes_no_fill(device, extent, offset, len).await)
            })
            .buffer_unordered(READS_IN_FLIGHT);
        while let Some((extent, first, read)) = reads.next().await {
            match read {
                Ok(bytes) => {
                    let blocks = (first..).zip(bytes.chunks_exact(block_size));
                    self.blocks.extend(blocks.map(|(at, block)| ((extent, at), block.into())));
                }
                // Freed since: the next plan asks for it only if the root is corrupt.
                Err(error) if error.is::<NoExtent>() => {
                    self.gone.insert(extent);
                }
                Err(error) => return Err(error),
            }
        }
        if !lacking.counts.is_empty() {
            let _nodes = Charge::new(self.charge.tracker(), COUNTING_NODES * block_size);
            self.counts.extend(tree.count_live(device, lacking.counts).await?);
        }
        Ok(())
    }
}

/// Extents to empty, and what was read for that so far ([`crate::BlockDevice::relocating`]): in
/// memory, their live blocks, each node above those and above what the delta journal holds, and the
/// extents' owners.
pub struct Relocating {
    /// Those that may have anything live, and their bytes.
    asked: Vec<(ExtentId, u64)>,
    held: Held,
    /// How often a commit of it was planned.
    tries: u32,
    /// The block device's rollbacks as of the last plan ([`Relocating::plan_from`]).
    rollbacks: u64,
}

impl std::fmt::Debug for Relocating {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} blocks read to empty ", self.held.blocks.len())?;
        f.debug_list().entries(self.asked.iter().map(|(extent, _)| extent)).finish()
    }
}

impl Relocating {
    pub(crate) fn new(asked: Vec<(ExtentId, u64)>, block_size: usize) -> Self {
        let held = Held { block_size, ..Held::default() };
        Self { asked, held, tries: 0, rollbacks: 0 }
    }

    /// Gets it ready for a plan of the contents as they are, all of it but `dying`, extents with
    /// nothing live. `rollbacks` is how often the contents went back to what the last commit left,
    /// forgetting which extents the commits before it took blocks of. `memory` counts what it holds.
    pub(crate) fn plan_from(
        &mut self,
        dying: &BTreeSet<ExtentId>,
        rollbacks: u64,
        memory: Option<&Arc<MemoryTracker>>,
    ) {
        self.asked.retain(|(extent, _)| !dying.contains(extent));
        if std::mem::replace(&mut self.rollbacks, rollbacks) != rollbacks {
            self.held.counts.clear();
        }
        self.held.charge.count_with(memory);
        *self.held.lacking() = Lacking::default();
        self.tries += 1;
    }

    /// What a plan is made from.
    fn source<'a>(held: &'a Held, tries: u32, device: &'a dyn Device) -> Source<'a> {
        match tries > TRIES {
            true => Source::HeldFirst(held, device),
            false => Source::Held(held),
        }
    }

    /// Reads what the last plan lacked ([`Held::read`]).
    pub(crate) async fn read(
        &mut self,
        device: &dyn Device,
        tree: TreeSnapshot,
    ) -> Result<(), Error> {
        self.held.read(device, tree).await
    }
}

/// What a commit empties: extents with something live in them, none if both are empty.
pub(crate) struct Emptying<'a> {
    /// Those the delta journal names, which the commit folds: written again, not promoted.
    pub(super) journaled: BTreeSet<ExtentId>,
    /// Those the tree names, and the blocks each holds. Their owners are cached.
    pub(super) treed: Vec<(ExtentId, u32)>,
    pub(crate) source: Source<'a>,
}

impl Pages {
    /// What a commit has to empty of what is `relocating`, whose extents with nothing live, or whose
    /// owners don't decode, it leaves out from now on: none, if it has nothing to.
    pub(crate) async fn emptying<'a>(
        &mut self,
        device: &'a dyn Device,
        relocating: &'a mut Relocating,
    ) -> Result<Option<Emptying<'a>>, Error> {
        let block_size = self.block_size();
        let Relocating { asked, held, tries, .. } = relocating;
        let source = Relocating::source(held, *tries, device);
        let (mut journaled, mut treed) = (BTreeSet::new(), Vec::new());
        for &(extent, len) in &*asked {
            if self.journal.entries.iter().any(|entry| entry.extent == extent) {
                journaled.insert(extent);
            } else if let Some(blocks) = format::blocks_within(len, block_size) {
                treed.push((extent, blocks));
            }
            // Else its bytes are no blocks and their owners, and it is none of the tree's.
        }
        self.load_owners_asked(source, &mut treed).await?;

        let owners = |(extent, _): &(ExtentId, u32)| self.owners.get(extent).iter();
        let places: Vec<Place> =
            treed.iter().flat_map(owners).map(|owner| (owner.level(), owner.index())).collect();
        let found = self.tree.lookup_keeping(source, &places, &BTreeSet::new(), None).await?;
        let mut found = found.into_iter();
        treed.retain(|&(extent, blocks)| {
            let named = (0..blocks).zip(found.by_ref());
            let named = named.filter(|&(block, at)| {
                at.is_some_and(|at: Ref| at.extent == extent && at.block == block)
            });
            let live = named.count() as u32;
            if live > 0 {
                self.live_counts.entry(extent).or_insert(live);
            }
            live > 0
        });
        asked.retain(|(extent, _)| {
            journaled.contains(extent) || treed.iter().any(|(treed, _)| treed == extent)
        });
        let any = !journaled.is_empty() || !treed.is_empty();
        Ok(any.then_some(Emptying { journaled, treed, source }))
    }

    /// Caches the owners of `extents`, which hold the blocks given, taking out those the device
    /// holds no more, freed since they were asked for, and those whose owners don't decode, which
    /// stay as they are: the others can be emptied, and nothing is lost by leaving one, as a commit
    /// that needs its owners fails on them itself.
    async fn load_owners_asked(
        &mut self,
        source: Source<'_>,
        extents: &mut Vec<(ExtentId, u32)>,
    ) -> Result<(), Error> {
        let block_size = self.block_size();
        let uncached = extents.iter().filter(|(extent, _)| !self.owners.contains(extent));
        let uncached: Vec<(ExtentId, u32)> = uncached.copied().collect();
        let mut reads = futures::stream::iter(uncached)
            .map(|(extent, blocks)| async move {
                (extent, blocks, read_encoded_owners(source, extent, blocks, block_size).await)
            })
            .buffered(source.in_flight());
        let mut left_out = BTreeSet::new();
        while let Some((extent, blocks, read)) = reads.next().await {
            let bytes = match read {
                Ok(bytes) => bytes,
                Err(error) if error.is::<NoExtent>() => {
                    left_out.insert(extent);
                    continue;
                }
                Err(error) => return Err(error),
            };
            match format::decode_owners(&bytes, blocks) {
                Ok(owners) => self.owners.insert_untrimmed(extent, owners.into_boxed_slice()),
                Err(error) => {
                    log::warn!("block_device: not relocating {extent:?}: {error:#}");
                    left_out.insert(extent);
                }
            }
        }
        extents.retain(|(extent, _)| !left_out.contains(extent));
        Ok(())
    }
}

impl TreeSnapshot {
    /// How many blocks of each of `extents`, which hold the blocks given, the tree names; but of
    /// those freed since they were asked for, and of others counted with them. In memory, however
    /// many there are, [`COUNTING_NODES`] nodes and a batch's owners.
    async fn count_live(
        mut self,
        device: &dyn Device,
        extents: BTreeMap<ExtentId, u32>,
    ) -> Result<HashMap<ExtentId, u32>, Error> {
        let block_size = self.tree.block_size;
        self.tree.max_nodes = COUNTING_NODES;
        let touched: Vec<_> = extents.into_iter().map(|(extent, held)| (extent, held, 0)).collect();
        let mut counts = HashMap::with_capacity(touched.len());
        for touched in touched.chunks(COUNTED_AT_ONCE) {
            let uncounted: Vec<_> =
                touched.iter().map(|&(extent, held, _)| (extent, held)).collect();
            let mut live = vec![0; touched.len()];
            let mut scan = SurvivorScan::new((&[], &[]), touched, &mut live, BTreeSet::new());
            let mut owners = OwnerCache::default();
            let to = (&mut self.tree, &mut owners);
            match scan.count(device.into(), block_size, to, &uncounted, None).await {
                Ok(()) => counts.extend(uncounted.iter().map(|(extent, _)| *extent).zip(live)),
                // Its blocks replaced since the plan that asked: the next asks for the others.
                Err(error) if error.is::<NoExtent>() => {}
                Err(error) => return Err(error),
            }
        }
        Ok(counts)
    }
}
