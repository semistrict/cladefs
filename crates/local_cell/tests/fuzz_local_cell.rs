// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Tier 2 fuzzer of a cell's framed files, seeded from `formats/extent-frame` and with live-encoded
//! sample objects; and Tier 3A stateful reference-model fuzzer for `local_cell`, driving
//! `LocalCell<MemDir>` through writes, overwrites, reads, frees, commits, segment closes, version cuts,
//! and closes and crashes + reopens against a `BTreeMap` model.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use bucket_cell::layout::{CellId, NewVersion, test_cell};
use extent_device::{ExtentId, SealedExtent};
use fuzz_engine::{FuzzConfig, InputCursor};
use local_cell::{Description, Dir as _, File as _, LocalCell, MemDir, NotQuiescent, Options};

#[global_allocator]
static ALLOCATOR: fuzz_engine::BoundedAlloc = fuzz_engine::BoundedAlloc;

fn formats_seed_dir(family: &str) -> PathBuf {
    PathBuf::from("formats").join(family)
}

/// A cell's framed files, and the bucket's objects.
fn sample_framed_seeds() -> Vec<Vec<u8>> {
    let mut seeds = Vec::new();
    let rt = tokio::runtime::Builder::new_current_thread().build().expect("tokio runtime");
    rt.block_on(async {
        let dir = MemDir::serial();
        let cell_id = test_cell(7);
        let desc = Description { block_size: BLOCK as u32, capacity: 4 << 20, cell: cell_id };
        let cell =
            LocalCell::create(dir.clone(), desc, STATEFUL_OPTIONS).expect("create seed cell");
        cell.write(ExtentId::new(cell_id.id, 1), 0, &[0x5au8; BLOCK]).await.expect("write small");
        cell.write(ExtentId::new(cell_id.id, 2), 0, &[0xa5u8; 4 * BLOCK]).await.expect("write own");
        cell.commit(Some(b"seed-root")).await.expect("commit 1");
        cell.close_segment().expect("close_segment");
        cell.write(ExtentId::new(cell_id.id, 3), 0, &[0x3cu8; BLOCK]).await.expect("write seg 1");
        cell.commit(None).await.expect("commit 2");
        cell.close().await.expect("close");
        for (_, bytes) in dir.files() {
            if !bytes.is_empty() && bytes.len() <= 16 * 1024 {
                seeds.push(bytes);
            }
        }
    });

    for bucket_cell::samples::Sample { bytes, .. } in bucket_cell::samples::objects() {
        if !bytes.is_empty() && bytes.len() <= 16 * 1024 {
            seeds.push(bytes);
        }
    }
    seeds
}

#[test]
fn fuzz_framed_files() {
    let cfg = FuzzConfig::new("local_cell_framed")
        .max_len(16 * 1024)
        .seed_dir(formats_seed_dir("extent-frame"))
        .seeds(sample_framed_seeds())
        .dictionary([b"cladefs3".to_vec()]);

    let stats = fuzz_engine::run(cfg, |input| {
        let dir = MemDir::serial();
        let file = dir.create("framed", false).expect("create a file");
        file.write_at(input, 0).expect("write it");
        let _ = local_cell::read_whole(&file);
        let _ = local_cell::read_object(&file);
    });

    if std::env::var_os("CLADEFS_FUZZ_REPLAY_HEX").is_none()
        && std::env::var_os("CLADEFS_FUZZ_REPLAY_FILE").is_none()
    {
        assert!(stats.seeds_loaded >= 10, "expected golden seeds from formats/extent-frame");
    }
    assert!(stats.executions > 0);
}

const BLOCK: usize = 4096;
const STATEFUL_CELL: CellId = test_cell(5);

const STATEFUL_OPTIONS: Options = Options {
    max_extent: 24 << 10,
    segment_size: 16 << 10,
    segment_age: Duration::from_secs(3600),
    large_extent: 12 << 10,
    open_files: 3,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct CellModel {
    extents: BTreeMap<ExtentId, Vec<u8>>,
    root: Vec<u8>,
}

fn snapshot_cell(cell: &LocalCell<MemDir>) -> CellModel {
    let mut extents = BTreeMap::new();
    for (extent, len) in cell.extents().expect("list extents") {
        let mut buf = vec![0u8; len as usize];
        cell.read(extent, 0, &mut buf).expect("read recovered extent");
        extents.insert(extent, buf);
    }
    let root = cell.root().expect("read root");
    CellModel { extents, root }
}

fn make_block_payload(cur: &mut InputCursor<'_>, blocks: usize) -> Vec<u8> {
    let byte = cur.u8();
    let incompressible = cur.bool();
    let total = blocks * BLOCK;
    if !incompressible {
        // Compressible pattern (exercises zstd framing).
        (0..total).map(|i| byte.wrapping_add((i / BLOCK) as u8)).collect()
    } else {
        // Pseudo-random incompressible bytes (exercises in-place raw sector framing).
        let mut state = u64::from(byte).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0xa076_1d64_78bd_642f;
        (0..total)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect()
    }
}

fn verify_model_reads(cell: &LocalCell<MemDir>, model: &CellModel, cur: &mut InputCursor<'_>) {
    assert_eq!(cell.root().expect("read root"), model.root, "root mismatch against model");
    let live = cell.extents().expect("list extents");
    assert_eq!(live.len(), model.extents.len(), "extent count mismatch");
    if model.extents.is_empty() {
        return;
    }
    // Check one chosen extent (partial block slice + full read) so reads stay fast per step.
    let idx = cur.usize_below(model.extents.len());
    if let Some((&extent, expected)) = model.extents.iter().nth(idx) {
        let blocks = expected.len() / BLOCK;
        let start_block = cur.usize_below(blocks.max(1));
        let max_len_blocks = (blocks - start_block).max(1);
        let len_blocks = 1 + cur.usize_below(max_len_blocks);
        let offset = start_block * BLOCK;
        let len = len_blocks * BLOCK;
        let mut got = vec![0u8; len];
        cell.read(extent, offset as u64, &mut got).expect("read live extent");
        assert_eq!(
            got.as_slice(),
            &expected[offset..offset + len],
            "extent {extent:?} bytes diverged at {offset}..{}",
            offset + len
        );
    }
}

#[test]
fn fuzz_local_cell_stateful() {
    let rt = tokio::runtime::Builder::new_current_thread().build().expect("tokio runtime");

    // Seed with structured operation sequences covering write/overwrite/read/free/commit/crash.
    let seeds = vec![
        vec![0, 1, 2, 1, 4, 3, 2, 5, 1, 0, 2, 4, 6, 0, 2],
        vec![0, 3, 0, 1, 1, 0, 4, 5, 2, 0, 2, 3, 6, 1, 3],
        vec![0, 2, 0, 2, 4, 7, 4, 6, 2, 0, 1, 4, 2, 6, 0],
    ];

    let cfg = FuzzConfig::new("local_cell_stateful")
        .max_len(1024)
        .max_iters(if fuzz_engine::sancov_active() { None } else { Some(48) })
        .seeds(seeds);

    let stats = fuzz_engine::run(cfg, |input| {
        rt.block_on(async {
            let mut cur = InputCursor::new(input);
            let mut dir = MemDir::serial();
            let description =
                Description { block_size: BLOCK as u32, capacity: 4 << 20, cell: STATEFUL_CELL };
            let mut cell =
                LocalCell::create(dir.clone(), description, STATEFUL_OPTIONS).expect("create cell");

            let mut model = CellModel::default();
            let mut epochs: Vec<CellModel> = vec![model.clone()];
            let mut epoch_base: usize = cell.last_commit().expect("last_commit") as usize;
            let mut open_extents: Vec<ExtentId> = Vec::new();
            let mut next_sequence: u64 = 1;
            let mut version_id: u64 = 1;

            let max_ops = 28;
            for _ in 0..max_ops {
                if cur.is_empty() {
                    break;
                }
                let op = cur.u8() % 9;
                match op {
                    // 0: Write new extent (small or large -> exercises both segments & own files).
                    0 => {
                        let blocks = 1 + cur.usize_below(4);
                        let data = make_block_payload(&mut cur, blocks);
                        let extent = ExtentId::new(STATEFUL_CELL.id, next_sequence);
                        next_sequence += 1;
                        cell.write(extent, 0, &data).await.expect("write new extent");
                        model.extents.insert(extent, data);
                        open_extents.push(extent);
                    }
                    // 1: Overwrite or extend an open extent (multi-piece / in-place overwrite).
                    1 => {
                        if let Some(&extent) = cur.choose(&open_extents) {
                            let held_blocks = model.extents[&extent].len() / BLOCK;
                            let max_blocks = (STATEFUL_OPTIONS.max_extent as usize) / BLOCK;
                            let start_block = cur.usize_below(held_blocks.saturating_add(1));
                            let room = max_blocks.saturating_sub(start_block);
                            if room > 0 {
                                let write_blocks = 1 + cur.usize_below(room.min(2));
                                let data = make_block_payload(&mut cur, write_blocks);
                                let off = start_block * BLOCK;
                                cell.write(extent, off as u64, &data)
                                    .await
                                    .expect("write open extent");
                                let entry = model.extents.get_mut(&extent).expect("model extent");
                                if entry.len() < off + data.len() {
                                    entry.resize(off + data.len(), 0);
                                }
                                entry[off..off + data.len()].copy_from_slice(&data);
                            }
                        }
                    }
                    // 2: Read & verify against reference model.
                    2 => {
                        verify_model_reads(&cell, &model, &mut cur);
                    }
                    // 3: Discard / Free an open or sealed extent.
                    3 => {
                        if !model.extents.is_empty() {
                            let idx = cur.usize_below(model.extents.len());
                            let extent = *model.extents.keys().nth(idx).expect("extent");
                            cell.free(extent).expect("free extent");
                            model.extents.remove(&extent);
                            open_extents.retain(|&id| id != extent);
                        }
                    }
                    // 4: Commit (optional root update).
                    4 => {
                        let new_root = cur.bool().then(|| {
                            let len = cur.usize_below(24);
                            cur.take_exact_or_rest(len).to_vec()
                        });
                        if let Some(root) = &new_root {
                            model.root = root.clone();
                        }
                        epochs.push(model.clone());
                        open_extents.clear();
                        cell.commit(new_root.as_deref()).await.expect("commit");
                    }
                    // 5: Seal / close open segment (`close_segment` or `close_now`).
                    5 => {
                        if cur.bool() {
                            cell.close_segment().expect("close_segment");
                        } else {
                            let _ = cell.close_now().await.expect("close_now");
                        }
                    }
                    // 6: Reopen: closed, as of the last commit; or, its host crashed, as its bucket has
                    //    it, which is nothing here, whatever its directory holds.
                    6 => {
                        let crash = cur.bool().then(|| cur.u64());
                        if let Some(seed) = crash {
                            dir = dir.crash(seed);
                            epochs = vec![CellModel::default()];
                            epoch_base = 0;
                            next_sequence = 1;
                        } else {
                            cell.close().await.expect("clean close");
                        }
                        drop(cell);
                        cell = LocalCell::open(dir.clone(), description, STATEFUL_OPTIONS)
                            .expect("reopen");
                        let recovered_abs = cell.last_commit().expect("last_commit") as usize;
                        let rel = epochs.len() - 1;
                        assert_eq!(recovered_abs, epoch_base + rel, "reopened at another commit");
                        let recovered = snapshot_cell(&cell);
                        assert_eq!(
                            recovered, epochs[rel],
                            "recovered cell state at epoch {rel} diverged from model"
                        );
                        // Sealed extents must refuse rewrites after recovery.
                        if let Some((&sealed_id, _)) = recovered.extents.iter().next() {
                            let err = cell
                                .write(sealed_id, 0, &[0u8; BLOCK])
                                .await
                                .expect_err("rewrote sealed extent");
                            assert_eq!(
                                err.downcast_ref::<SealedExtent>(),
                                Some(&SealedExtent(sealed_id))
                            );
                        }
                        model = recovered;
                        epochs = vec![model.clone()];
                        epoch_base = recovered_abs;
                        open_extents.clear();
                        next_sequence = next_sequence.max(cell.info().expect("info").next_sequence);
                    }
                    // 7: Fork / version cut (`commit_version`).
                    7 => {
                        let cut = NewVersion { id: version_id, keep_last: None };
                        version_id += 1;
                        match cell.commit_version(cut, false).await {
                            Ok(_) => {
                                // Version commits snapshot the last committed epoch without sealing
                                // open extents (boards 14745, 14746).
                                let last_committed = epochs.last().expect("initial epoch").clone();
                                epochs.push(last_committed);
                            }
                            Err(err) if err.is::<NotQuiescent>() => {}
                            Err(err) => panic!("commit_version failed unexpectedly: {err:?}"),
                        }
                    }
                    // 8: Simulate write-then-discard (truncation/abort of uncommitted extent).
                    _ => {
                        if let Some(&extent) = cur.choose(&open_extents) {
                            cell.free(extent).expect("free open extent");
                            model.extents.remove(&extent);
                            open_extents.retain(|&id| id != extent);
                        }
                    }
                }
            }

            // Final consistency check before finishing this input.
            verify_model_reads(&cell, &model, &mut cur);
        });
    });

    assert!(stats.executions > 0);
}
