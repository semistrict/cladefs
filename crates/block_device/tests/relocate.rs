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
const PAGES: usize = 128;
/// The pages an extent holds.
const HELD: usize = 64;
/// Of them, the first ones, which are written again: the rest stay live.
const DEAD: usize = 48;
const OPTIONS: Options = Options { max_extent_blocks: HELD as u32 };

type OnRead = Box<dyn FnMut(&Arc<BlockDevice>) + Send>;

/// A block device just opened, nothing of it read yet, whose first extents are a quarter live;
/// their IDs and bytes; what it holds; and what each read of its device calls first, if set.
fn quarter_live() -> (Arc<BlockDevice>, Vec<(ExtentId, u64)>, Vec<u8>, Arc<Mutex<Option<OnRead>>>) {
    let on_read: Arc<Mutex<Option<OnRead>>> = Arc::default();
    let opened: Arc<Mutex<Option<Arc<BlockDevice>>>> = Arc::default();
    let mut device = FakeDevice::new(1 << 16, PAGE as u32);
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
    let blocks = BlockDevice::open(holder, OPTIONS).unwrap();
    // As a VM's disk has it: sparse extents of its own accord only once nearly dead.
    blocks.set_sparse_denom(8);
    let mut image: Vec<u8> = (0..PAGES * PAGE).map(|at| (at / PAGE) as u8 + 1).collect();
    blocks.write(0, &image).unwrap();
    blocks.flush().unwrap();
    let runs = blocks.runs(0, image.len() as u64).unwrap();
    let mut asked: Vec<_> = (runs.iter())
        .filter_map(|(_, contents)| match contents {
            Some(Contents::Extent { extent, .. }) => Some(*extent),
            _ => None,
        })
        .map(|extent| (extent, blocks.device().extent_len(extent).unwrap()))
        .collect();
    asked.dedup();
    assert_eq!(asked.len(), PAGES / HELD);
    for held in (0..PAGES).step_by(HELD) {
        let bytes = held * PAGE..(held + DEAD) * PAGE;
        image[bytes.clone()].fill(0xd0 + (held / HELD) as u8);
        blocks.write(bytes.start as u64, &image[bytes]).unwrap();
    }
    blocks.flush().unwrap();
    drop(blocks);

    let blocks = BlockDevice::open(block_on(again), OPTIONS).unwrap();
    blocks.set_sparse_denom(8);
    *opened.lock().unwrap() = Some(blocks.clone());
    (blocks, asked, image, on_read)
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
/// with the block device unlocked, as a guest's flush would wait for a read of the bucket. Once
/// done, there is nothing left to do but free them.
#[test]
fn it_writes_live_blocks_alone_and_reads_nothing_locked() {
    let (blocks, asked, image, on_read) = quarter_live();
    let (reads, locked) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let (counted, held) = (reads.clone(), locked.clone());
    *on_read.lock().unwrap() = Some(Box::new(move |blocks| {
        counted.fetch_add(1, Ordering::Relaxed);
        held.fetch_add(u64::from(blocks.try_flush_stats().is_none()), Ordering::Relaxed);
    }));
    let written = relocate(&blocks, &asked).expect("nothing written meanwhile");
    on_read.lock().unwrap().take();
    assert!(reads.load(Ordering::Relaxed) > 0, "opened anew, it had read nothing yet");
    assert_eq!(locked.load(Ordering::Relaxed), 0);

    let live = PAGES / HELD * (HELD - DEAD);
    // The one node naming them, and the owners of its extent and of theirs.
    assert_eq!(written, ((live + 1 + 2) * PAGE) as u64);
    assert_emptied(&blocks, &asked, &image);
    assert_eq!(relocate(&blocks, &asked), Some(0));

    blocks.free_dying(&AtomicBool::new(false)).unwrap();
    // Committed, not only freed: a crash now doesn't bring them back.
    let crashed = blocks.device().snapshot().unwrap().extents();
    assert!(asked.iter().all(|(extent, _)| !crashed.contains(extent)));
}

/// A page written and flushed after its extent was read, before the live blocks are written again,
/// is the one kept.
#[test]
fn a_flush_meanwhile_wins() {
    let (blocks, asked, mut image, on_read) = quarter_live();
    let page = DEAD * PAGE..(DEAD + 1) * PAGE;
    image[page.clone()].fill(0xee);
    let mut writing = Some((page.start as u64, image[page].to_vec()));
    *on_read.lock().unwrap() = Some(Box::new(move |blocks| {
        // Once all that names the page is read, so that what it reads of it is stale.
        if blocks.try_runs_cached((DEAD * PAGE) as u64, PAGE as u64).unwrap().is_none() {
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
        let (blocks, asked, mut image, _) = quarter_live();
        let mut relocating = block_on(blocks.read_relocating(&asked)).unwrap().unwrap();
        let refused = |relocating, unflushed| match blocks.relocate(relocating, unflushed).unwrap()
        {
            Relocated::Busy(back) => back,
            Relocated::Emptied(written) => panic!("{written} bytes, with changes not flushed"),
        };
        let page = DEAD * PAGE..(DEAD + 1) * PAGE;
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
        let crashed = blocks.device().snapshot().unwrap();
        assert_emptied(&BlockDevice::open(crashed, OPTIONS).unwrap(), &asked, &image);
    }
}
