// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Emptying extents their cell wants gone ([`BlockDevice::relocate`]): what it costs, and what
//! else goes on meanwhile. That it loses nothing, `crash.rs` and `fuzz_block_device.rs` check.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use block_device::{BlockDevice, Contents, Options, Relocated, Unflushed};
use extent_device::fake_device::{FakeDevice, Op};
use extent_device::{DeviceHolder, ExtentId};
use futures::executor::block_on;

const PAGE: usize = 4096;
/// The pages an extent holds.
const HELD: usize = 64;
/// More extents than may be dying before a flush frees them itself.
const MANY: usize = 96;

/// Extents of `held` pages, three quarters of them written again.
fn options(held: usize) -> Options {
    Options { max_extent_blocks: held as u32 }
}

type OnRead = Box<dyn FnMut(&Arc<BlockDevice>) + Send>;

/// A block device whose reads of its device a test sees, over a device that keeps, crashing, what
/// was committed and nothing after, as a cell does.
struct Watched {
    blocks: Arc<BlockDevice>,
    /// What each read of the device calls first, if set.
    on_read: Arc<Mutex<Option<OnRead>>>,
}

impl Watched {
    /// One `made` left what it did in, opened anew, with nothing of it read yet.
    fn reopened<T>(options: Options, made: impl FnOnce(&BlockDevice) -> T) -> (Self, T) {
        let on_read: Arc<Mutex<Option<OnRead>>> = Arc::default();
        let opened: Arc<Mutex<Option<Arc<BlockDevice>>>> = Arc::default();
        let mut device = FakeDevice::new(1 << 16, PAGE as u32).with_atomic_commits();
        let (hook, reading) = (on_read.clone(), opened.clone());
        device.set_op_callback(move |op| {
            if matches!(op, Op::Read) {
                // Taken while it runs, as it may read too.
                let taken = hook.lock().unwrap().take();
                if let Some(mut taken) = taken {
                    let blocks = reading.lock().unwrap().clone().expect("opened");
                    taken(&blocks);
                    hook.lock().unwrap().get_or_insert(taken);
                }
            }
            Ok(())
        });
        let holder = DeviceHolder::new(device);
        let again = holder.take_when_dropped();
        let blocks = BlockDevice::open(holder, options).unwrap();
        // As a VM's disk has it: sparse extents of its own accord only once nearly dead.
        blocks.set_sparse_denom(8);
        let made = made(&blocks);
        drop(blocks);

        let blocks = BlockDevice::open(block_on(again), options).unwrap();
        blocks.set_sparse_denom(8);
        *opened.lock().unwrap() = Some(blocks.clone());
        (Self { blocks, on_read }, made)
    }

    /// What `done` returns, and how many reads of the device it took: in all, and with the block
    /// device locked.
    fn reads<T>(&self, done: impl FnOnce(&BlockDevice) -> T) -> (T, u64, u64) {
        let (reads, locked) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let (counted, held) = (reads.clone(), locked.clone());
        *self.on_read.lock().unwrap() = Some(Box::new(move |blocks| {
            counted.fetch_add(1, Ordering::Relaxed);
            held.fetch_add(u64::from(blocks.try_flush_stats().is_none()), Ordering::Relaxed);
        }));
        let done = done(&self.blocks);
        self.on_read.lock().unwrap().take();
        (done, reads.load(Ordering::Relaxed), locked.load(Ordering::Relaxed))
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
    extents.dedup();
    extents
}

/// A block device whose first `extents` extents, of `held` pages, are a quarter live; their IDs and
/// bytes; and what it holds.
fn quarter_live(extents: usize, held: usize) -> (Watched, Vec<(ExtentId, u64)>, Vec<u8>) {
    let pages = extents * held;
    let mut image: Vec<u8> = (0..pages * PAGE).map(|at| (at / PAGE % 100) as u8 + 1).collect();
    let (watched, asked) = Watched::reopened(options(held), |blocks| {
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
        asked
    });
    (watched, asked, image)
}

/// The pages of an extent of `held` written again, its first: the rest stay live.
fn dead(held: usize) -> usize {
    held / 4 * 3
}

/// What a crash now leaves of `blocks`' device.
fn crashed(blocks: &BlockDevice) -> DeviceHolder {
    let crashed = blocks.device().snapshot().unwrap();
    crashed.discard_random_since_last_flush().unwrap();
    crashed
}

/// Empties `asked`: the bytes written to, or none if it was busy.
fn relocate(blocks: &BlockDevice, asked: &[(ExtentId, u64)]) -> Option<u64> {
    match block_on(blocks.read_relocating(asked)).unwrap() {
        Some(relocating) => match blocks.relocate(relocating, Unflushed::Wait).unwrap() {
            Relocated::Emptied(written) => Some(written),
            Relocated::Busy(_) => None,
        },
        None => Some(0),
    }
}

fn assert_emptied(blocks: &BlockDevice, asked: &[(ExtentId, u64)], image: &[u8]) {
    let live = blocks.live_extents().unwrap();
    assert!(asked.iter().all(|(extent, _)| !live.contains(extent)));
    let mut read = vec![0; image.len()];
    blocks.read(0, &mut read).unwrap();
    assert!(read == image, "another image");
}

/// It writes the live blocks and what names them, not the extents whole; and reads what that takes
/// with the block device unlocked, as a guest's flush would wait for a read of the bucket.
#[test]
fn it_writes_live_blocks_alone_and_reads_nothing_locked() {
    let (watched, asked, image) = quarter_live(2, HELD);
    let (written, reads, locked) = watched.reads(|blocks| relocate(blocks, &asked));
    assert!(reads > 0, "opened anew, it had read nothing yet");
    assert_eq!(locked, 0);
    let live = 2 * (HELD - dead(HELD));
    // The one node naming them, and the owners of its extent and of theirs.
    assert_eq!(written, Some(((live + 1 + 2) * PAGE) as u64));
    assert_emptied(&watched.blocks, &asked, &image);
    assert_eq!(relocate(&watched.blocks, &asked), Some(0));
}

/// The same of extents of nodes alone, with nothing of the data they name asked for.
#[test]
fn it_reads_nodes_unlocked() {
    // Enough for the nodes to have extents of their own.
    let image: Vec<u8> = (0..MANY * HELD * PAGE).map(|at| (at / PAGE % 100) as u8 + 1).collect();
    let (watched, nodes) = Watched::reopened(options(HELD), |blocks| {
        blocks.write(0, &image).unwrap();
        blocks.flush().unwrap();
        let data = extents_of(blocks, 0..image.len());
        let nodes = (blocks.live_extents().unwrap().into_iter())
            .filter(|extent| data.iter().all(|(data, _)| data != extent))
            .map(|extent| (extent, blocks.device().extent_len(extent).unwrap()));
        nodes.collect::<Vec<_>>()
    });
    assert!(!nodes.is_empty(), "none is of nodes alone");
    let (written, reads, locked) = watched.reads(|blocks| relocate(blocks, &nodes));
    assert!(matches!(written, Some(1..)), "{written:?}");
    assert!(reads > 0);
    assert_eq!(locked, 0);
    assert_emptied(&watched.blocks, &nodes, &image);
}

/// The same of an extent the delta journal names, which the commit folds.
#[test]
fn it_reads_the_journals_unlocked() {
    const PAGES: usize = 2 * HELD;
    let mut image: Vec<u8> = (0..PAGES * PAGE).map(|at| (at / PAGE % 100) as u8 + 1).collect();
    let mut wrote = |blocks: &BlockDevice, pages: std::ops::Range<usize>, byte: u8| {
        let bytes = pages.start * PAGE..pages.end * PAGE;
        image[bytes.clone()].fill(byte);
        blocks.write(bytes.start as u64, &image[bytes.clone()]).unwrap();
        blocks.flush().unwrap();
        extents_of(blocks, bytes)
    };
    let (watched, asked) = Watched::reopened(options(HELD), |blocks| {
        for page in 0..PAGES {
            blocks.write((page * PAGE) as u64, &[(page % 100) as u8 + 1; PAGE]).unwrap();
        }
        blocks.flush().unwrap();
        let journaled = wrote(blocks, 8..16, 0xa1);
        assert_eq!(journaled.len(), 1);
        // Live enough to be promoted, were it not to be emptied.
        wrote(blocks, 8..12, 0xa2);
        journaled
    });
    let (written, reads, locked) = watched.reads(|blocks| relocate(blocks, &asked));
    assert!(matches!(written, Some(1..)), "{written:?}");
    assert!(reads > 0);
    assert_eq!(locked, 0);
    assert_emptied(&watched.blocks, &asked, &image);
}

/// What it empties, a crash after [`BlockDevice::free_dying`] doesn't bring back, whether that freed
/// them or the relocation's flush did, as many are dying: nothing need be written after.
#[test]
fn what_it_frees_is_committed() {
    for (extents, held) in [(2, HELD), (MANY, 4)] {
        let (Watched { blocks, .. }, asked, image) = quarter_live(extents, held);
        relocate(&blocks, &asked).expect("nothing written meanwhile");
        blocks.free_dying(&AtomicBool::new(false)).unwrap();
        let crashed = crashed(&blocks);
        let left = crashed.extents();
        assert!(asked.iter().all(|(extent, _)| !left.contains(extent)), "of {extents}");
        assert_emptied(&BlockDevice::open(crashed, options(held)).unwrap(), &asked, &image);
    }
}

/// A page written and flushed after its extent was read, before the live blocks are written again,
/// is the one kept.
#[test]
fn a_flush_meanwhile_wins() {
    let (Watched { blocks, on_read }, asked, mut image) = quarter_live(2, HELD);
    let page = dead(HELD) * PAGE..(dead(HELD) + 1) * PAGE;
    image[page.clone()].fill(0xee);
    let mut writing = Some((page.start as u64, image[page.clone()].to_vec()));
    *on_read.lock().unwrap() = Some(Box::new(move |blocks| {
        // Once all that names the page is read, so that what it reads of it is stale.
        if blocks.try_runs_cached(page.start as u64, PAGE as u64).unwrap().is_none() {
            return;
        }
        if let Some((at, bytes)) = writing.take() {
            let blocks = blocks.clone();
            let write = move || blocks.write(at, &bytes).and_then(|()| blocks.flush());
            std::thread::spawn(write).join().unwrap().unwrap();
        }
    }));
    // Warm, so that the first read is of the extents' owners.
    let _ = blocks.runs(0, image.len() as u64).unwrap();
    let written = relocate(&blocks, &asked);
    on_read.lock().unwrap().take();
    assert!(matches!(written, Some(1..)), "{written:?}");
    assert_emptied(&blocks, &asked, &image);
}

/// It commits nothing of a change its maker has not flushed, unless told it may flush it; and what
/// it read before is as good once it is.
#[test]
fn it_leaves_changes_not_flushed_alone_unless_told() {
    for told in [false, true] {
        let (Watched { blocks, .. }, asked, mut image) = quarter_live(2, HELD);
        let mut relocating = block_on(blocks.read_relocating(&asked)).unwrap().unwrap();
        let refused = |relocating, unflushed| match blocks.relocate(relocating, unflushed).unwrap()
        {
            Relocated::Busy(back) => back,
            Relocated::Emptied(written) => panic!("{written} bytes, with changes not flushed"),
        };
        let page = dead(HELD) * PAGE..(dead(HELD) + 1) * PAGE;
        image[page.clone()].fill(0xcc);
        blocks.write(page.start as u64, &image[page]).unwrap();
        relocating = refused(relocating, Unflushed::Wait);
        let unflushed = if told {
            Unflushed::Flush
        } else {
            blocks.stage().unwrap();
            // Whatever it is told, what is staged is its flush's.
            relocating = refused(relocating, Unflushed::Wait);
            relocating = refused(relocating, Unflushed::Flush);
            blocks.flush().unwrap();
            Unflushed::Wait
        };
        let relocated = blocks.relocate(relocating, unflushed).unwrap();
        assert!(matches!(relocated, Relocated::Emptied(1..)), "{relocated:?}");
        assert_emptied(&blocks, &asked, &image);
        // Flushed, all of it.
        assert_emptied(
            &BlockDevice::open(crashed(&blocks), options(HELD)).unwrap(),
            &asked,
            &image,
        );
    }
}
