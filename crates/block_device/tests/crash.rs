// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A VM's memory (TASK-456.2) and sparse disk, crashed at each commit barrier.

use std::collections::BTreeSet;

use block_device::{BlockDevice, Contents, Options};
use extent_device::DeviceHolder;
use extent_device::fake_device::{Crashes, FakeDevice};
use futures::executor::block_on;
use rand::{RngExt as _, SeedableRng as _};

const PAGE: usize = 4096;
const PAGES: usize = 300;

/// The bytes of a memory of `PAGES` pages, page `page` of `round`.
fn page(round: u64, page: usize) -> Vec<u8> {
    let mut bytes = vec![(round as u8).wrapping_mul(31) ^ page as u8; PAGE];
    bytes[..8].copy_from_slice(&(page as u64).to_le_bytes());
    bytes
}

fn read_image(blocks: &BlockDevice) -> Vec<u8> {
    let mut image = vec![0xee; PAGES * PAGE];
    assert_eq!(blocks.read(0, &mut image).unwrap(), PAGES * PAGE);
    image
}

/// Keep only the probes in memory. The first page above 16 TiB and page zero
/// alias if a page index ever narrows to 32 bits. The 10 TiB boundary goes
/// from end of disk to a pair of neighbours that we discard together.
#[test]
fn sparse_disk_recovers_growth_and_discard_across_wide_page_indices() {
    const P: u64 = PAGE as u64;
    const INITIAL: u64 = 10 << 40;
    const WRAP: u64 = (1 << 32) * P;
    const GROWN: u64 = WRAP + 2 * P;
    let offsets = [0, P, INITIAL - P, INITIAL, WRAP - P, WRAP, WRAP + P];
    let check = |disk: &BlockDevice, size: u64, tags: &[u8]| {
        assert_eq!(disk.size().unwrap(), size);
        assert_eq!(tags.len(), offsets.iter().filter(|&&at| at < size).count());
        for (&at, &tag) in offsets.iter().zip(tags) {
            let mut data = [!tag; PAGE];
            assert_eq!(disk.read(at, &mut data).unwrap(), PAGE);
            if let Some(i) = data.iter().position(|&b| b != tag) {
                panic!("byte {:#x}: got {}, expected {tag}", at + i as u64, data[i]);
            }
        }
    };

    let crashes = Crashes::every(0, 6);
    let device = FakeDevice::new(4096, PAGE as u32).record_crashes(crashes.clone());
    let options = Options { max_extent_blocks: 64 };
    let disk = BlockDevice::open(DeviceHolder::new(device), options).unwrap();
    disk.resize(INITIAL).unwrap();
    disk.write(0, &[1; PAGE]).unwrap();
    disk.write(INITIAL - P, &[2; PAGE]).unwrap();
    disk.flush().unwrap();

    crashes.mark(0);
    disk.resize(GROWN).unwrap();
    check(&disk, GROWN, &[1, 0, 2, 0, 0, 0, 0]);
    disk.write(INITIAL, &[3; PAGE]).unwrap();
    disk.write(WRAP - P, &[[4; PAGE], [5; PAGE], [6; PAGE]].concat()).unwrap();
    disk.flush().unwrap();

    crashes.mark(1);
    disk.discard(INITIAL - P, 2 * P).unwrap();
    disk.discard(WRAP, P).unwrap();
    disk.flush().unwrap();

    crashes.mark(2);
    disk.write(WRAP, &[7; PAGE]).unwrap();
    disk.flush().unwrap();
    check(&disk, GROWN, &[1, 0, 0, 0, 4, 7, 6]);

    let mut seen = [false; 3];
    for (mark, device) in crashes.take() {
        let reopened = BlockDevice::open(DeviceHolder::new(device), options).unwrap();
        assert_eq!(reopened.device().extents(), reopened.extents().unwrap());
        match mark {
            0 => check(&reopened, INITIAL, &[1, 0, 2]),
            1 => check(&reopened, GROWN, &[1, 0, 2, 3, 4, 5, 6]),
            2 => check(&reopened, GROWN, &[1, 0, 0, 0, 4, 0, 6]),
            _ => unreachable!(),
        }
        seen[mark as usize] = true;
    }
    assert_eq!(seen, [true; 3]);
}

/// A crash at any barrier of a run of commits, each of pages written and discarded, leaves
/// the memory as one commit made it, whole, and the device holding what it names alone.
#[test]
fn a_crash_leaves_the_memory_as_a_commit_made_it() {
    for seed in 0..4 {
        let crashes = Crashes::new(seed, 1);
        let device = FakeDevice::new(1 << 18, PAGE as u32).record_crashes(crashes.clone());
        let options = Options { max_extent_blocks: 64 };
        let blocks = BlockDevice::open(DeviceHolder::new(device), options).unwrap();
        blocks.resize((PAGES * PAGE) as u64).unwrap();
        blocks.flush().unwrap();
        let mut model = vec![0; PAGES * PAGE];
        let mut committed = vec![model.clone()];
        crashes.mark(0);
        let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
        for round in 1..=30u64 {
            for _ in 0..rng.random_range(1..40) {
                let at = rng.random_range(0..PAGES);
                let bytes = page(round, at);
                blocks.write((at * PAGE) as u64, &bytes).unwrap();
                model[at * PAGE..][..PAGE].copy_from_slice(&bytes);
            }
            let start = rng.random_range(0..PAGES);
            let end = (start + rng.random_range(1..30)).min(PAGES);
            blocks.discard((start * PAGE) as u64, ((end - start) * PAGE) as u64).unwrap();
            model[start * PAGE..end * PAGE].fill(0);
            blocks.flush().unwrap();
            assert_eq!(read_image(&blocks), model, "seed {seed}, round {round}");
            committed.push(model.clone());
            crashes.mark(round);
        }

        let mut recovered = 0;
        for (mark, device) in crashes.take() {
            let reopened = BlockDevice::open(DeviceHolder::new(device), options).unwrap();
            assert_eq!(reopened.device().extents(), reopened.extents().unwrap(), "seed {seed}");
            let image = read_image(&reopened);
            assert!(image == committed[mark as usize], "seed {seed}, mark {mark}: another image");
            recovered += 1;
        }
        assert_eq!(recovered, 30, "seed {seed}");
    }
}

/// Regression test for board #16700: `BlockDevice::stage()` writes uncommitted, open (unsealed)
/// extents. Concurrent DAX mappers (`runs*`, `try_runs_cached*`, `warm_tree*`,
/// `resolve_extents_async`) must continue seeing only the last committed, sealed extents until
/// `flush()` seals the staged batch (while `read` / `read_unlocked` still see staged writes),
/// and `flush()` after a `stage()` with no further writes must still bump `tree_epoch`.
#[test]
fn staged_writes_never_expose_open_extents_to_runs_or_warmers() {
    let device = FakeDevice::new(1 << 16, PAGE as u32);
    let options = Options { max_extent_blocks: 8 };
    let blocks = BlockDevice::open(DeviceHolder::new(device), options).unwrap();
    let len = (32 * PAGE) as u64;
    blocks.resize(len).unwrap();

    // Commit initial data across multiple extents so later staging triggers both sibling-page
    // updates and sparse-extent compaction.
    let initial: Vec<u8> = (0..len as usize).map(|i| ((i / PAGE) as u8).wrapping_add(1)).collect();
    blocks.write(0, &initial).unwrap();
    blocks.flush().unwrap();

    let committed_epoch = blocks.tree_epoch();
    // Snapshot captures only sealed extents (open extents are excluded on crash recovery).
    let sealed_before: BTreeSet<_> =
        blocks.device().snapshot().unwrap().extents().into_iter().collect();
    assert!(!sealed_before.is_empty());

    let assert_all_sealed = |label: &str, runs: &[(std::ops::Range<u64>, Option<Contents>)]| {
        let mut saw_extent = false;
        for (_, contents) in runs {
            if let Some(Contents::Extent { extent, .. }) = contents {
                saw_extent = true;
                assert!(
                    sealed_before.contains(extent),
                    "{label}: exposed unsealed/staged extent {extent:?} (sealed={sealed_before:?})"
                );
            }
        }
        assert!(saw_extent, "{label}: expected at least one committed extent");
    };

    // Stage two chunks (overwriting pages 0..12 and discarding 12..16 to force compaction).
    let staged_a = vec![0xaa; 6 * PAGE];
    blocks.write(0, &staged_a).unwrap();
    blocks.stage().unwrap();

    let staged_b = vec![0xbb; 6 * PAGE];
    blocks.write((6 * PAGE) as u64, &staged_b).unwrap();
    blocks.discard((12 * PAGE) as u64, (4 * PAGE) as u64).unwrap();
    blocks.stage().unwrap();

    // `tree_epoch` must not change on `stage()` because the committed view is unchanged.
    assert_eq!(blocks.tree_epoch(), committed_epoch);

    // Every `runs*` / `warm_tree*` / `resolve_extents_async` query must return ONLY sealed extents
    // from before `stage()`.
    let runs = blocks.runs(0, len).unwrap();
    assert_all_sealed("runs", &runs);

    let (runs_pinned, epoch_pinned, _lease1) = blocks.runs_pinned(0, len).unwrap();
    assert_eq!(epoch_pinned, committed_epoch);
    assert_all_sealed("runs_pinned", &runs_pinned);

    let (runs_async, epoch_async, _lease2) = block_on(blocks.runs_async_pinned(0, len)).unwrap();
    assert_eq!(epoch_async, committed_epoch);
    assert_all_sealed("runs_async_pinned", &runs_async);

    if let Some((hot, epoch_hot, _lease3)) = blocks.try_runs_cached_pinned(0, len).unwrap() {
        assert_eq!(epoch_hot, committed_epoch);
        assert_all_sealed("try_runs_cached_pinned", &hot);
    }
    if let Some(hot) = blocks.try_runs_cached(0, len).unwrap() {
        assert_all_sealed("try_runs_cached", &hot);
    }

    let runs_with = block_on(blocks.runs_async_with(0, len, |eid, _, _| {
        assert!(
            sealed_before.contains(&eid),
            "runs_async_with read_node saw unsealed/staged extent {eid:?}"
        );
        async { Ok(None) }
    }))
    .unwrap();
    if let Some(runs_with) = runs_with {
        assert_all_sealed("runs_async_with", &runs_with);
    }

    let _ = block_on(blocks.warm_tree_async_with(
        64,
        || true,
        |eid, _, _| {
            assert!(
                sealed_before.contains(&eid),
                "warm_tree_async_with read_node saw unsealed/staged extent {eid:?}"
            );
            async { Ok(None) }
        },
    ))
    .unwrap();

    let resolved = block_on(blocks.resolve_extents_async(&[(0, len)], || true)).unwrap();
    assert!(!resolved.is_empty());
    for (eid, _, _) in &resolved {
        assert!(
            sealed_before.contains(eid),
            "resolve_extents_async returned unsealed/staged extent {eid:?}"
        );
    }

    // `read` and `read_unlocked` still see the staged writes (used by nested backing-page faults),
    // and `read_unlocked` must not pollute `committed_pages()` with staged nodes.
    let mut buf = vec![0u8; len as usize];
    assert_eq!(blocks.read(0, &mut buf).unwrap(), len as usize);
    assert_eq!(&buf[..6 * PAGE], staged_a.as_slice());
    assert_eq!(&buf[6 * PAGE..12 * PAGE], staged_b.as_slice());
    assert!(buf[12 * PAGE..16 * PAGE].iter().all(|&b| b == 0));
    assert_eq!(&buf[16 * PAGE..], &initial[16 * PAGE..]);

    let mut unlocked_buf = vec![0u8; len as usize];
    assert_eq!(block_on(blocks.read_async(0, &mut unlocked_buf)).unwrap(), len as usize);
    assert_eq!(unlocked_buf, buf);

    // Re-check `try_runs_cached_pinned` after `read_unlocked` to confirm no staged nodes leaked
    // into `staged.committed`.
    if let Some((hot, _, _lease4)) = blocks.try_runs_cached_pinned(0, len).unwrap() {
        assert_all_sealed("try_runs_cached_pinned after read_unlocked", &hot);
    }

    // Flush with NO further writes after `stage()`: must seal all staged extents, bump
    // `tree_epoch`, and expose the newly sealed extents to `runs_pinned`.
    blocks.flush().unwrap();
    assert!(blocks.tree_epoch() > committed_epoch);
    let sealed_after: BTreeSet<_> =
        blocks.device().snapshot().unwrap().extents().into_iter().collect();
    let (runs_after, _, _lease5) = blocks.runs_pinned(0, len).unwrap();
    assert!(runs_after.iter().any(|(_, c)| matches!(
        c,
        Some(Contents::Extent { extent, .. }) if sealed_after.contains(extent) && !sealed_before.contains(extent)
    )));
}

/// Block an actual Device::free_extents round trip, then drop its caller. Every
/// extent on disk must still have an owner, even after the next root advances.
#[test]
fn cancelled_cleanup_keeps_reclamation_across_commits() {
    use extent_device::fake_device::Op;
    use futures::FutureExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug)]
    enum Cut {
        FailedFlush,
        FailedStage,
        Committed,
        Restage,
        Abort,
        Close,
    }
    for cut in
        [Cut::FailedFlush, Cut::FailedStage, Cut::Committed, Cut::Restage, Cut::Abort, Cut::Close]
    {
        let gate = Arc::new(futures::lock::Mutex::new(()));
        let mut device = FakeDevice::new(4096, PAGE as u32).calm().with_frees_held_by(gate.clone());
        let writes = Arc::new(AtomicUsize::new(0));
        let frees = Arc::new(AtomicUsize::new(0));
        let (count, started) = (writes.clone(), frees.clone());
        device.set_op_callback(move |op| {
            match op {
                Op::Write if count.fetch_add(1, Ordering::Relaxed) == 1 => {
                    anyhow::bail!("second write refused before root publication");
                }
                Op::Free => {
                    started.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
            Ok(())
        });
        writes.store(2, Ordering::Relaxed);
        let blocks =
            BlockDevice::open(DeviceHolder::new(device), Options { max_extent_blocks: 2 }).unwrap();
        let size = PAGES * PAGE;
        blocks.resize(size as u64).unwrap();
        blocks.write(0, &vec![1; size]).unwrap();
        blocks.flush().unwrap();
        // Overwrite an entire journal entry, leaving its extent dying
        // but below the batch threshold at the cut (review 1267).
        blocks.write(0, &[2; PAGE]).unwrap();
        blocks.flush().unwrap();
        let prior = blocks.runs(0, PAGE as u64).unwrap();
        let Some(Contents::Extent { extent: dying, .. }) = prior[0].1 else {
            panic!("expected a journal extent");
        };
        blocks.write(0, &[6; PAGE]).unwrap();
        blocks.flush().unwrap();
        assert_ne!(blocks.runs(0, PAGE as u64).unwrap(), prior);
        assert!(blocks.device().extents().contains(&dying));
        let committed = read_image(&blocks);
        let staged = vec![3; size];
        blocks.write(0, &staged).unwrap();
        if matches!(cut, Cut::Abort | Cut::Close | Cut::Restage | Cut::FailedFlush) {
            blocks.stage().unwrap();
        }
        if matches!(cut, Cut::Restage | Cut::FailedFlush) {
            blocks.write(0, &vec![4; size]).unwrap();
        }
        if matches!(cut, Cut::FailedFlush | Cut::FailedStage) {
            writes.store(0, Ordering::Relaxed);
        }
        frees.store(0, Ordering::Relaxed);
        let held = block_on(gate.lock());
        let pending = match cut {
            Cut::FailedFlush | Cut::Committed => blocks.flush_async().now_or_never(),
            Cut::FailedStage | Cut::Restage => blocks.stage_async().now_or_never(),
            Cut::Abort => blocks.abort_staged_async().now_or_never(),
            Cut::Close => blocks.close_async().now_or_never(),
        };
        assert!(
            pending.is_none() && frees.load(Ordering::Relaxed) > 0,
            "{cut:?} missed free: {pending:?}"
        );
        drop(held);
        blocks.abort_staged().unwrap();
        let expected = if matches!(cut, Cut::Committed) { staged } else { committed };
        assert!(read_image(&blocks) == expected, "{cut:?} restored the wrong view");
        blocks.write(0, &[5; PAGE]).unwrap();
        blocks.flush().unwrap();
        blocks.reclaim_deferred_dying(&Default::default());
        assert!(!blocks.device().extents().contains(&dying), "{cut:?} lost a pending free");
        assert_eq!(blocks.device().extents(), blocks.extents().unwrap(), "{cut:?}");
    }
}

/// A missing write answer is different from a refused write. No free may
/// race a delayed write, and a fresh open must recover the previous root.
#[test]
fn cancelled_cleanup_fences_unanswered_writes_until_reopen() {
    use futures::FutureExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    for staging in [false, true] {
        let mut device = FakeDevice::new(4096, PAGE as u32).calm();
        let writes = Arc::new(AtomicUsize::new(2));
        let count = writes.clone();
        device.set_write_hook(move |_| {
            if count.fetch_add(1, Ordering::Relaxed) == 1 {
                std::future::pending().boxed()
            } else {
                std::future::ready(()).boxed()
            }
        });
        let options = Options { max_extent_blocks: 2 };
        let blocks = BlockDevice::open(DeviceHolder::new(device), options).unwrap();
        blocks.resize((PAGES * PAGE) as u64).unwrap();
        blocks.write(0, &[1; PAGE]).unwrap();
        blocks.flush().unwrap();
        let prior = read_image(&blocks);
        blocks.write(0, &vec![2; PAGES * PAGE]).unwrap();
        writes.store(0, Ordering::Relaxed);
        let result = if staging {
            blocks.stage_async().now_or_never()
        } else {
            blocks.flush_async().now_or_never()
        };
        assert!(result.is_none());
        assert_eq!(writes.load(Ordering::Relaxed), 2);
        assert!(blocks.is_failed());
        assert!(blocks.abort_staged().is_err());
        assert!(blocks.flush().is_err());
        let reopened = BlockDevice::open(blocks.device().snapshot().unwrap(), options).unwrap();
        assert!(read_image(&reopened) == prior);
        assert_eq!(reopened.device().extents(), reopened.extents().unwrap());
    }
}

#[test]
fn cancelled_cleanup_close_retries_failed_staged_frees() {
    use extent_device::fake_device::Op;
    use futures::FutureExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    for cancel in [false, true] {
        let gate = Arc::new(futures::lock::Mutex::new(()));
        let mut device = FakeDevice::new(4096, PAGE as u32).calm().with_frees_held_by(gate.clone());
        let refuse = Arc::new(AtomicBool::new(true));
        let fault = refuse.clone();
        device.set_op_callback(move |op| {
            anyhow::ensure!(
                !matches!(op, Op::Free) || !fault.load(Ordering::Relaxed),
                "free refused"
            );
            Ok(())
        });
        let blocks = BlockDevice::open(DeviceHolder::new(device), Options::default()).unwrap();
        blocks.resize(PAGE as u64).unwrap();
        blocks.write(0, &[1; PAGE]).unwrap();
        blocks.stage().unwrap();
        if cancel {
            let held = block_on(gate.lock());
            assert!(blocks.close_async().now_or_never().is_none());
            drop(held);
        } else {
            assert!(blocks.close().is_err());
        }
        assert!(blocks.close().is_err(), "close accepted a repeated refusal");
        refuse.store(false, Ordering::Relaxed);
        blocks.close().unwrap();
        assert!(blocks.device().extents().is_empty());
    }
}

/// A pin can arrive after preflight, while close awaits staged cleanup.
/// The final drain must refuse before it loses ownership of the old queue.
#[test]
fn close_rechecks_pins_after_staged_cleanup() {
    use futures::FutureExt;
    use std::sync::Arc;

    let gate = Arc::new(futures::lock::Mutex::new(()));
    let device = FakeDevice::new(4096, PAGE as u32).calm().with_frees_held_by(gate.clone());
    let blocks =
        Arc::new(BlockDevice::open(DeviceHolder::new(device), Options::default()).unwrap());
    blocks.resize(PAGE as u64).unwrap();
    for value in [1, 2, 3] {
        blocks.write(0, &[value; PAGE]).unwrap();
        blocks.flush().unwrap();
    }
    blocks.write(0, &[4; PAGE]).unwrap();
    blocks.stage().unwrap();
    let held = block_on(gate.lock());
    let mut closing = Box::pin(blocks.close_async());
    assert!(closing.as_mut().now_or_never().is_none());
    let pin = blocks.pin_runs();
    drop(held);
    assert!(block_on(closing).is_err(), "closed while pinned");
    drop(pin);
    blocks.close().unwrap();
    let mut data = [0; PAGE];
    let reopened =
        BlockDevice::open(blocks.device().snapshot().unwrap(), Options::default()).unwrap();
    reopened.read(0, &mut data).unwrap();
    assert_eq!(data, [3; PAGE]);
    assert_eq!(reopened.device().extents(), reopened.extents().unwrap());
}
