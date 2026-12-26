// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Emptying extents their cell wants gone ([`BlockDevice::relocate`]): what it costs, and what
//! else goes on meanwhile. That it loses nothing, `crash.rs` and `fuzz_block_device.rs` check too.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};

use anyhow::Error;
use block_device::testing::relocate;
use block_device::{BlockDevice, Contents, Options, Relocated, Unflushed};
use extent_device::fake_device::{FakeDevice, Op};
use extent_device::{DeviceHolder, ExtentId};
use futures::executor::block_on;
use rand::{RngExt as _, SeedableRng as _};

const PAGE: usize = 4096;
/// The pages an extent holds.
const HELD: usize = 64;
/// More extents than may be dying before a flush frees them itself.
const MANY: usize = 96;
/// The pages a node of the tree's lowest level names.
const LEAF: usize = 170;

/// Extents of `held` pages, three quarters of them written again.
fn options(held: usize) -> Options {
    Options { max_extent_blocks: held as u32 }
}

type OnOp = Box<dyn FnMut(Op, &BlockDevice) -> Result<(), Error> + Send>;

/// A block device whose operations on its device a test sees, over a device that keeps, crashing,
/// what was committed and nothing after, as a cell does.
struct Watched {
    options: Options,
    blocks: Arc<BlockDevice>,
    opened: Arc<Mutex<Weak<BlockDevice>>>,
    /// What each operation on the device begins with, if set.
    on_op: Arc<Mutex<Option<OnOp>>>,
}

impl Watched {
    fn new(options: Options) -> Self {
        let on_op: Arc<Mutex<Option<OnOp>>> = Arc::default();
        let opened: Arc<Mutex<Weak<BlockDevice>>> = Arc::default();
        let mut device = FakeDevice::new(1 << 18, PAGE as u32).with_atomic_commits();
        let (hook, operating) = (on_op.clone(), opened.clone());
        device.set_op_callback(move |op| {
            // Taken while it runs, as it may operate on the device too.
            let taken = hook.lock().unwrap().take();
            let Some(mut taken) = taken else { return Ok(()) };
            let blocks = operating.lock().unwrap().upgrade().expect("open");
            let done = taken(op, &blocks);
            hook.lock().unwrap().get_or_insert(taken);
            done
        });
        let blocks = Self::open(DeviceHolder::new(device), options);
        *opened.lock().unwrap() = Arc::downgrade(&blocks);
        Self { options, blocks, opened, on_op }
    }

    fn open(device: DeviceHolder, options: Options) -> Arc<BlockDevice> {
        let blocks = BlockDevice::open(device, options).unwrap();
        // As a VM's disk has it: sparse extents of its own accord only once nearly dead.
        blocks.set_sparse_denom(8);
        blocks
    }

    /// The same, opened anew, with nothing of it read yet.
    fn reopened(self) -> Self {
        let Self { options, blocks, opened, on_op } = self;
        let device = blocks.device().take_when_dropped();
        drop(blocks);
        let blocks = Self::open(block_on(device), options);
        *opened.lock().unwrap() = Arc::downgrade(&blocks);
        Self { options, blocks, opened, on_op }
    }

    /// Calls `on_op` as each operation on the device begins, but those begun while it runs, until
    /// `done` returns.
    fn watching<T>(
        &self,
        on_op: impl FnMut(Op, &BlockDevice) -> Result<(), Error> + Send + 'static,
        done: impl FnOnce(&BlockDevice) -> T,
    ) -> T {
        *self.on_op.lock().unwrap() = Some(Box::new(on_op));
        let done = done(&self.blocks);
        self.on_op.lock().unwrap().take();
        done
    }

    /// Empties `asked`, calling `meanwhile` before each time it reads: the bytes written, and how
    /// many reads of the device it took, in all, and with the block device locked.
    fn relocate(
        &self,
        asked: &[(ExtentId, u64)],
        mut meanwhile: impl FnMut(&BlockDevice),
    ) -> (u64, u64, u64) {
        let (reads, locked) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let (counted, held) = (reads.clone(), locked.clone());
        let count = move |op, blocks: &BlockDevice| {
            if matches!(op, Op::Read) {
                counted.fetch_add(1, Ordering::Relaxed);
                held.fetch_add(u64::from(blocks.try_flush_stats().is_none()), Ordering::Relaxed);
            }
            Ok(())
        };
        let written = self.watching(count, |blocks| {
            relocate(blocks, asked, Unflushed::Wait, || {
                // Its own reads count for nothing.
                let counting = self.on_op.lock().unwrap().take();
                meanwhile(blocks);
                *self.on_op.lock().unwrap() = counting;
            })
        });
        let written = written.unwrap().expect("busy, with nothing to flush");
        (written, reads.load(Ordering::Relaxed), locked.load(Ordering::Relaxed))
    }

    /// What a crash now leaves of the device.
    fn crashed(&self) -> DeviceHolder {
        let crashed = self.blocks.device().snapshot().unwrap();
        crashed.discard_random_since_last_flush().unwrap();
        crashed
    }
}

/// The extents `bytes` are in, and their own bytes.
fn extents_of(blocks: &BlockDevice, bytes: std::ops::Range<usize>) -> Vec<(ExtentId, u64)> {
    let runs = blocks.runs(bytes.start as u64, bytes.len() as u64).unwrap();
    let mut extents: Vec<_> = (runs.iter())
        .filter_map(|(_, contents)| match contents {
            Some(Contents::Extent { extent, .. }) => Some(*extent),
            _ => None,
        })
        .map(|extent| (extent, blocks.device().extent_len(extent).unwrap()))
        .collect();
    extents.sort();
    extents.dedup();
    extents
}

fn image_of(pages: usize) -> Vec<u8> {
    (0..pages * PAGE).map(|at| (at / PAGE % 100) as u8 + 1).collect()
}

/// Has `pages` of `image` and `blocks` hold `byte`, flushed: the extents they are in.
fn overwrite(
    blocks: &BlockDevice,
    image: &mut [u8],
    pages: std::ops::Range<usize>,
    byte: u8,
) -> Vec<(ExtentId, u64)> {
    let bytes = pages.start * PAGE..pages.end * PAGE;
    image[bytes.clone()].fill(byte);
    blocks.write(bytes.start as u64, &image[bytes.clone()]).unwrap();
    blocks.flush().unwrap();
    extents_of(blocks, bytes)
}

/// A block device whose first `extents` extents, of `held` pages, are a quarter live; their IDs and
/// bytes; and what it holds. Opened anew since.
fn quarter_live(extents: usize, held: usize) -> (Watched, Vec<(ExtentId, u64)>, Vec<u8>) {
    let pages = extents * held;
    let mut image = image_of(pages);
    let watched = Watched::new(options(held));
    let blocks = &watched.blocks;
    blocks.write(0, &image).unwrap();
    blocks.flush().unwrap();
    let asked = extents_of(blocks, 0..image.len());
    assert_eq!(asked.len(), extents);
    for (nth, first) in (0..pages).step_by(held).enumerate() {
        let dead = first * PAGE..(first + dead(held)) * PAGE;
        image[dead.clone()].fill(0x80 + nth as u8);
        blocks.write(dead.start as u64, &image[dead]).unwrap();
    }
    blocks.flush().unwrap();
    (watched.reopened(), asked, image)
}

/// The pages of an extent of `held` written again, its first: the rest stay live.
fn dead(held: usize) -> usize {
    held / 4 * 3
}

fn assert_emptied(blocks: &BlockDevice, asked: &[(ExtentId, u64)], image: &[u8]) {
    let live = blocks.live_extents().unwrap();
    assert!(asked.iter().all(|(extent, _)| !live.contains(extent)));
    let mut read = vec![0; image.len()];
    blocks.read(0, &mut read).unwrap();
    assert!(read == image, "another image");
}

/// A block device of pages scattered over as many leaves as an extent holds pages, all of them in
/// that one, and their extent. Opened anew since, caching next to no nodes.
fn scattered() -> (Watched, Vec<(ExtentId, u64)>) {
    let watched = Watched::new(options(HELD));
    let blocks = &watched.blocks;
    blocks.resize((HELD * LEAF * PAGE) as u64).unwrap();
    for leaf in 0..HELD {
        blocks.write((leaf * LEAF * PAGE) as u64, &[leaf as u8 + 1; PAGE]).unwrap();
    }
    blocks.flush().unwrap();
    let asked = extents_of(blocks, 0..PAGE);
    assert_eq!(asked, extents_of(blocks, 0..HELD * LEAF * PAGE), "more than one extent");
    let watched = watched.reopened();
    watched.blocks.set_max_cached_nodes(4);
    (watched, asked)
}

fn assert_scattered(blocks: &BlockDevice, asked: &[(ExtentId, u64)], pages: &[u8]) {
    let live = blocks.live_extents().unwrap();
    assert!(asked.iter().all(|(extent, _)| !live.contains(extent)));
    for (leaf, &byte) in pages.iter().enumerate() {
        let mut read = [0; PAGE];
        blocks.read((leaf * LEAF * PAGE) as u64, &mut read).unwrap();
        assert!(read == [byte; PAGE], "page of leaf {leaf}");
    }
}

/// It writes the live blocks and what names them, not the extents whole; and reads what that takes
/// with the block device unlocked, as a guest's flush would wait for a read of the bucket.
#[test]
fn it_writes_live_blocks_alone_and_reads_nothing_locked() {
    let (watched, asked, image) = quarter_live(2, HELD);
    let (written, reads, locked) = watched.relocate(&asked, |_| {});
    assert!(reads > 0, "opened anew, it had read nothing yet");
    assert_eq!(locked, 0);
    let live = 2 * (HELD - dead(HELD));
    // The one node naming them, and the owners of its extent and of theirs.
    assert_eq!(written, ((live + 1 + 2) * PAGE) as u64);
    assert_emptied(&watched.blocks, &asked, &image);
    assert_eq!(watched.relocate(&asked, |_| {}).0, 0);
}

/// The same of extents of nodes alone, with nothing of the data they name asked for.
#[test]
fn it_reads_nodes_unlocked() {
    // Enough for the nodes to have extents of their own.
    let image = image_of(MANY * HELD);
    let watched = Watched::new(options(HELD));
    let blocks = &watched.blocks;
    blocks.write(0, &image).unwrap();
    blocks.flush().unwrap();
    let data = extents_of(blocks, 0..image.len());
    let nodes: Vec<_> = (blocks.live_extents().unwrap().into_iter())
        .filter(|extent| data.iter().all(|(data, _)| data != extent))
        .map(|extent| (extent, blocks.device().extent_len(extent).unwrap()))
        .collect();
    assert!(!nodes.is_empty(), "none is of nodes alone");
    let watched = watched.reopened();
    let (written, reads, locked) = watched.relocate(&nodes, |_| {});
    assert!(written > 0);
    assert!(reads > 0);
    assert_eq!(locked, 0);
    assert_emptied(&watched.blocks, &nodes, &image);
}

/// The same of more leaves than it caches.
#[test]
fn it_reads_nodes_it_does_not_cache_unlocked() {
    let (watched, asked) = scattered();
    let (written, reads, locked) = watched.relocate(&asked, |_| {});
    assert!(written >= (2 * HELD * PAGE) as u64, "{written}: each page, and each leaf");
    assert!(reads > 0);
    assert_eq!(locked, 0);
    let pages: Vec<_> = (0..HELD).map(|leaf| leaf as u8 + 1).collect();
    assert_scattered(&watched.blocks, &asked, &pages);
}

/// The same of an extent the delta journal names, which the commit folds: as the block device that
/// wrote it knows it, sparse and to be written again anyway, and as one opened since does, to which
/// each entry may be.
#[test]
fn it_reads_the_journals_unlocked() {
    for reopened in [false, true] {
        let mut image = image_of(2 * HELD);
        let mut watched = Watched::new(options(HELD));
        let blocks = &watched.blocks;
        // In order, as whole extents' pages, so that those written after are few of the tree's.
        blocks.write(0, &image).unwrap();
        blocks.flush().unwrap();
        let journaled = overwrite(blocks, &mut image, 8..24, 0xa1);
        assert_eq!(journaled.len(), 1);
        // One of theirs left live, another entry's asked for by none.
        overwrite(blocks, &mut image, 8..23, 0xa2);
        let asked = extents_of(blocks, 0..PAGE);
        if reopened {
            watched = watched.reopened();
        }
        for asked in [&asked, &journaled] {
            let (_, reads, locked) = watched.relocate(asked, |_| {});
            assert!(reads > 0 || asked == &journaled, "reopened: {reopened}");
            assert_eq!(locked, 0, "reopened: {reopened}");
            assert_emptied(&watched.blocks, asked, &image);
        }
    }
}

/// A block device that is written to and flushed each time what a plan lacked is read, so that the
/// next lacks something more, is relocated nonetheless, in the end.
#[test]
fn a_writer_that_never_pauses_does_not_hold_it_up() {
    let (watched, asked) = scattered();
    let pages: Vec<_> = (0..HELD).map(|leaf| leaf as u8 + 1).collect();
    let mut flushes = 0;
    let (written, ..) = watched.relocate(&asked, |blocks| {
        // More leaves than are cached, each written anew by a commit of the tree.
        for leaf in 0..16 {
            let beside = (leaf * LEAF + 1) * PAGE;
            blocks.write(beside as u64, &[flushes as u8; PAGE]).unwrap();
        }
        blocks.flush_with_capacity(1 << 30).unwrap();
        flushes += 1;
        assert!(flushes < 1000, "still at it");
    });
    assert!(written > 0);
    assert_scattered(&watched.blocks, &asked, &pages);
}

/// Whatever its user does between its reads, it loses nothing, and leaves nothing on the device that
/// nothing names.
#[test]
fn whatever_goes_on_meanwhile_nothing_is_lost_or_leaked() {
    const THREADS: u64 = 4;
    let raced: u32 = std::thread::scope(|threads| {
        let each = |first| move || raced_by((first..200).step_by(THREADS as usize));
        let threads = (0..THREADS).map(|first| threads.spawn(each(first))).collect::<Vec<_>>();
        threads.into_iter().map(|thread| thread.join().unwrap()).sum()
    });
    assert!(raced > 1000, "{raced}");
}

/// Relocates, of a block device a seed, something else done meanwhile: how many things.
fn raced_by(seeds: impl Iterator<Item = u64>) -> u32 {
    const PAGES: usize = 6 * 16;
    let mut raced = 0;
    for seed in seeds {
        let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
        let mut watched = Watched::new(options(16));
        let mut image = image_of(PAGES);
        watched.blocks.write(0, &image).unwrap();
        watched.blocks.flush().unwrap();
        for round in 0..8 {
            // Knowing no longer how much of which extent is live, nor which of the journal's it may
            // promote.
            if rng.random() {
                watched = watched.reopened();
            }
            let blocks = &watched.blocks;
            let asked: Vec<_> = (blocks.live_extents().unwrap().into_iter())
                .filter(|_| rng.random_bool(0.5))
                .map(|extent| (extent, blocks.device().extent_len(extent).unwrap()))
                .collect();
            let written = relocate(blocks, &asked, Unflushed::Wait, || {
                for _ in 0..rng.random_range(0..3) {
                    raced += 1;
                    let first = rng.random_range(0..PAGES);
                    let pages = first..rng.random_range(first..PAGES) + 1;
                    match rng.random_range(0..4) {
                        // Written, and taken back.
                        0 => {
                            let bytes = vec![0xff; pages.len() * PAGE];
                            blocks.write((first * PAGE) as u64, &bytes).unwrap();
                            blocks.abort_staged().unwrap();
                        }
                        1 => blocks.free_dying(&AtomicBool::new(false)).unwrap(),
                        _ => drop(overwrite(blocks, &mut image, pages, rng.random_range(1..255))),
                    }
                }
            });
            assert!(written.unwrap().is_some(), "busy, with nothing to flush");
            assert_emptied(blocks, &asked, &image);
            blocks.free_dying(&AtomicBool::new(false)).unwrap();
            let left = blocks.device().extents().into_iter().collect::<BTreeSet<_>>();
            let named = blocks.extents().unwrap().into_iter().collect::<BTreeSet<_>>();
            assert_eq!(left, named, "seed {seed}, round {round}");
            blocks.check().unwrap();
        }
    }
    raced
}

/// What it empties, a crash after [`BlockDevice::free_dying`] doesn't bring back, whether that freed
/// them or the relocation's flush did, as many are dying: nothing need be written after. And it says
/// how much it wrote, a list of those dying too.
#[test]
fn what_it_frees_is_committed() {
    for (extents, held) in [(2, HELD), (MANY, 4)] {
        let (watched, asked, image) = quarter_live(extents, held);
        let blocks = &watched.blocks;
        let before = blocks.device().extents();
        let (written, ..) = watched.relocate(&asked, |_| {});
        let new: Vec<_> = (blocks.device().extents().into_iter())
            .filter(|extent| !before.contains(extent))
            .map(|extent| blocks.device().extent_len(extent).unwrap())
            .collect();
        assert_eq!(written, new.iter().sum::<u64>(), "of {extents}");
        blocks.free_dying(&AtomicBool::new(false)).unwrap();
        let crashed = watched.crashed();
        let left = crashed.extents();
        assert!(asked.iter().all(|(extent, _)| !left.contains(extent)), "of {extents}");
        assert_emptied(&BlockDevice::open(crashed, options(held)).unwrap(), &asked, &image);
    }
}

/// The same if another is freeing them just then: it commits what that frees.
#[test]
fn what_another_frees_is_committed() {
    let (watched, asked, _) = quarter_live(2, HELD);
    watched.relocate(&asked, |_| {});
    let (freeing, begun) = mpsc::channel();
    let (go, on) = mpsc::channel::<()>();
    let freed = move |op, _: &BlockDevice| {
        if matches!(op, Op::Free) {
            // The first waits, those after go on: told of no more, none is waited for.
            let _ = freeing.send(());
            let _ = on.recv();
        }
        Ok(())
    };
    watched.watching(freed, |blocks| {
        std::thread::scope(|threads| {
            threads.spawn(|| blocks.reclaim_deferred_dying(&AtomicBool::new(false)));
            begun.recv().unwrap();
            let committed = threads.spawn(|| blocks.free_dying(&AtomicBool::new(false)));
            // For it to find nothing to free, if it is going to.
            std::thread::sleep(std::time::Duration::from_millis(100));
            drop(go);
            committed.join().unwrap().unwrap();
        });
    });
    let left = watched.crashed().extents();
    assert!(asked.iter().all(|(extent, _)| !left.contains(extent)));
}

/// One whose writes fail changes nothing, and what it wrote and freed again is committed as freed.
#[test]
fn what_a_failed_one_frees_is_committed() {
    let (watched, asked, image) = quarter_live(MANY, 4);
    let mut writes = 0;
    let failing = move |op, _: &BlockDevice| {
        writes += usize::from(matches!(op, Op::Write));
        anyhow::ensure!(!matches!(op, Op::Write) || writes < 3, "a write made to fail");
        Ok(())
    };
    let failed = |blocks: &BlockDevice| relocate(blocks, &asked, Unflushed::Wait, || {});
    let error = watched.watching(failing, failed).unwrap_err();
    assert!(format!("{error:#}").contains("made to fail"), "{error:#}");
    let blocks = &watched.blocks;
    assert!(!blocks.is_failed());
    let commits = Arc::new(AtomicU64::new(0));
    let counted = commits.clone();
    let count = move |op, _: &BlockDevice| {
        counted.fetch_add(u64::from(matches!(op, Op::Flush)), Ordering::Relaxed);
        Ok(())
    };
    watched.watching(count, |blocks| blocks.free_dying(&AtomicBool::new(false))).unwrap();
    assert!(commits.load(Ordering::Relaxed) > 0, "its frees left for a commit that may not come");
    watched.relocate(&asked, |_| {});
    assert_emptied(blocks, &asked, &image);
}

/// It commits nothing of a change its maker has not flushed, unless told it may flush it; and what
/// it read before is as good once it is.
#[test]
fn it_leaves_changes_not_flushed_alone_unless_told() {
    for told in [false, true] {
        let (watched, asked, mut image) = quarter_live(2, HELD);
        let blocks = &watched.blocks;
        let refused = |relocating, unflushed| match blocks.relocate(relocating, unflushed).unwrap()
        {
            Relocated::Busy(back) => back,
            other => panic!("{other:?}, with changes not flushed"),
        };
        let page = dead(HELD) * PAGE..(dead(HELD) + 1) * PAGE;
        image[page.clone()].fill(0xcc);
        blocks.write(page.start as u64, &image[page]).unwrap();
        let relocating = refused(blocks.relocating(asked.clone()), Unflushed::Wait);
        let unflushed = if told {
            Unflushed::Flush
        } else {
            blocks.stage().unwrap();
            // Whatever it is told, what is staged is its flush's.
            let relocating = refused(relocating, Unflushed::Wait);
            drop(refused(relocating, Unflushed::Flush));
            blocks.flush().unwrap();
            Unflushed::Wait
        };
        let written = relocate(blocks, &asked, unflushed, || {}).unwrap();
        assert!(matches!(written, Some(1..)), "{written:?}");
        assert_emptied(blocks, &asked, &image);
        // Flushed, all of it.
        let crashed = BlockDevice::open(watched.crashed(), options(HELD)).unwrap();
        assert_emptied(&crashed, &asked, &image);
    }
}
