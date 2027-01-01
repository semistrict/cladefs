// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Tier 2 persistent on-disk format fuzzers and Tier 3A stateful crash-recovery reference-model
//! fuzzer for `local_cell`:
//! - Cell directory, WAL start/log, local checkpoint, and framed file formats seeded from
//!   `formats/cell-directory` and `formats/cell-records`, and with live-encoded sample objects,
//!   with hash/CRC-repairing fixup.
//! - Tier 3A stateful crash-recovery reference-model fuzzing driving `LocalCell<MemDir>` through
//!   writes, overwrites, reads, frees, commits (durable & ordered), flushes, segment closes,
//!   version cuts, and clean/killed/power-loss/torn crashes + reopens against a `BTreeMap` model.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use base32_id::Padded;
use bucket_cell::layout::{CellId, NewVersion, test_cell};
use extent_device::{ExtentId, SealedExtent};
use extent_frame::NoKeys;
use extent_keys::{MAC_LEN, SALT_LEN};
use fuzz_engine::mutator::Rng;
use fuzz_engine::{FuzzConfig, InputCursor};
use local_cell::{
    Description, Dir as _, File as _, LocalCell, LocalCheckpoint, MemDir, NotQuiescent, Options,
};

#[global_allocator]
static ALLOCATOR: fuzz_engine::BoundedAlloc = fuzz_engine::BoundedAlloc;

// Mirrors `local_cell::layout::SEED` and `local_cell::wal::LOG_HEADER` for hash-aware mutation.
const RECORD_HASH_SEED: u64 = 0x6678_6461_7832_0001;
const LOG_FIELDS: usize = 8 + 3 * 8;
const LOG_HEADER_LEN: usize = LOG_FIELDS + 8 + 4 + SALT_LEN + MAC_LEN + 8;
const LOG_HASHED_LEN: usize = LOG_HEADER_LEN - 8;
const LOG_RECORDS_OFF: usize = 4096;

fn formats_seed_dir(family: &str) -> PathBuf {
    PathBuf::from("formats").join(family)
}

fn sample_cell_directory_seeds(valid_store: &str) -> Vec<Vec<u8>> {
    let mut seeds = vec![valid_store.as_bytes().to_vec()];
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
        for (_, bytes) in dir.files() {
            if !bytes.is_empty() && bytes.len() <= 16 * 1024 {
                seeds.push(bytes);
            }
        }
        for closed in cell.closed(usize::MAX).await.expect("closed") {
            cell.acknowledged(closed.number).await.expect("acknowledged");
        }
        for (_, bytes) in dir.files() {
            if !bytes.is_empty() && bytes.len() <= 16 * 1024 {
                seeds.push(bytes);
            }
        }
        drop(cell);
    });

    let eph_dir = MemDir::serial();
    let eph_cell = test_cell(9);
    let eph_desc = Description { block_size: BLOCK as u32, capacity: 1 << 20, cell: eph_cell };
    let checkpoint = LocalCheckpoint::root(1 << 20, Vec::new());
    LocalCell::make_ephemeral(
        &eph_dir,
        eph_desc,
        None,
        Some(local_cell::Kind::Disk),
        &checkpoint,
        bucket_cell::testing::encrypting(eph_cell),
        |_| Ok(()),
    )
    .expect("make ephemeral seed");
    for (_, bytes) in eph_dir.files() {
        if !bytes.is_empty() && bytes.len() <= 16 * 1024 {
            seeds.push(bytes);
        }
    }

    for bucket_cell::samples::Sample { bytes, .. } in bucket_cell::samples::objects() {
        if !bytes.is_empty() && bytes.len() <= 16 * 1024 {
            seeds.push(bytes);
        }
    }
    seeds
}

fn repair_salted_records(slice: &mut [u8], salt: u64) {
    let mut at = 0usize;
    while at + 12 <= slice.len() {
        let len = u32::from_le_bytes(slice[at..at + 4].try_into().expect("4 bytes")) as usize;
        if len == 0 || at + 12 + len > slice.len() {
            break;
        }
        let payload = &slice[at + 12..at + 12 + len];
        let secrets = rapidhash::v1::RapidSecrets::seed_cpp(RECORD_HASH_SEED ^ len as u64);
        let expected =
            rapidhash::v1::rapidhash_v1_inline::<true, false, false, true>(payload, &secrets)
                ^ salt;
        slice[at + 4..at + 12].copy_from_slice(&expected.to_le_bytes());
        at += 12 + len;
    }
}

/// Repairs rapidhash integrity hashes on candidate cell-directory log headers, log records, and
/// WAL start slots ~50% of the time so SanCov+CmpLog explores past hash verification gates.
fn repair_cell_dir_hashes(buf: &mut Vec<u8>, rng: &mut Rng) {
    if !rng.bool() {
        return;
    }
    if buf.starts_with(b"FXLG") && buf.len() >= LOG_HEADER_LEN {
        let header_hash = rapidhash::v1::rapidhash_v1_inline::<true, false, false, true>(
            &buf[..LOG_HASHED_LEN],
            &rapidhash::v1::DEFAULT_RAPID_SECRETS,
        );
        buf[LOG_HASHED_LEN..LOG_HEADER_LEN].copy_from_slice(&header_hash.to_le_bytes());
        if buf.len() > LOG_RECORDS_OFF {
            let salt = u64::from_le_bytes(buf[8..16].try_into().expect("8 bytes"));
            repair_salted_records(&mut buf[LOG_RECORDS_OFF..], salt);
        }
        return;
    }
    if buf.len() >= 12 {
        let first_slot = buf.len().min(4096);
        repair_salted_records(&mut buf[..first_slot], 0);
        if buf.len() > 4096 {
            let second_end = buf.len().min(8192);
            repair_salted_records(&mut buf[4096..second_end], 0);
        }
    }
}

fn write_mem_file(dir: &MemDir, path: &str, bytes: &[u8]) {
    if let Ok(file) = dir.create(path, false) {
        let _ = file.write_at(bytes, 0);
    }
}

#[test]
fn fuzz_cell_directory_and_framed_formats() {
    let valid_store = format!(
        "{}{}\nblock_size 4096\ncell {}/{}\ncapacity 1048576\n",
        local_cell::DESCRIPTION_HEADER,
        local_cell::FORMAT.current,
        base32_id::Short(0x2f),
        base32_id::Short(7),
    );

    let cfg = FuzzConfig::new("local_cell_directory")
        .max_len(16 * 1024)
        .seed_dir(formats_seed_dir("cell-directory"))
        .seed_dir(formats_seed_dir("cell-records"))
        .seeds(sample_cell_directory_seeds(&valid_store))
        .dictionary([
            local_cell::DESCRIPTION_HEADER.as_bytes().to_vec(),
            b"FXLG".to_vec(),
            b"FXLOG\0\0".to_vec(),
            b"cladefs3".to_vec(),
            b"block_size ".to_vec(),
            b"capacity ".to_vec(),
            b"ephemeral yes\n".to_vec(),
            b"kind disk\n".to_vec(),
        ]);

    let stats = fuzz_engine::run_with_fixup(
        cfg,
        |input| {
            // 1. Local checkpoint decoding (extent_frame::table + cell-directory rest).
            let _ = LocalCheckpoint::decode_unauthenticated(input);
            let _ = LocalCheckpoint::decode_under(input, &NoKeys);

            // 2. Cell description (`store`) parsing via `peek_bucket` and `recover`.
            let desc_dir = MemDir::serial();
            write_mem_file(&desc_dir, local_cell::DESCRIPTION, input);
            let _ = LocalCell::peek_bucket(&desc_dir);
            let _ = LocalCell::recover(desc_dir);

            // 3. WAL start (`wal`), segment log (`logs/<cell>/<seg>`), framed segment, and
            //    `read_whole` / `read_object` through `MemDir` + `LocalCell::recover`.
            let wal_dir = MemDir::serial();
            write_mem_file(&wal_dir, local_cell::DESCRIPTION, valid_store.as_bytes());
            let cell_pad = Padded(7u64).to_string();
            let seg_pad = Padded(3u64).to_string();
            for sub in [
                "segments".to_owned(),
                format!("segments/{cell_pad}"),
                "extents".to_owned(),
                format!("extents/{cell_pad}"),
                "logs".to_owned(),
                format!("logs/{cell_pad}"),
                "open-segments".to_owned(),
                format!("open-segments/{cell_pad}"),
                "open-extents".to_owned(),
                format!("open-extents/{cell_pad}"),
            ] {
                let _ = wal_dir.create_dir(&sub);
            }

            if input.starts_with(b"FXLG") || input.starts_with(b"FXLOG") {
                write_mem_file(&wal_dir, &format!("logs/{cell_pad}/{seg_pad}"), input);
                write_mem_file(&wal_dir, &format!("open-segments/{cell_pad}/{seg_pad}"), &[]);
            } else if input.ends_with(b"cladefs3") {
                let seg_path = format!("segments/{cell_pad}/{seg_pad}");
                write_mem_file(&wal_dir, &seg_path, input);
                if let Ok(file) = wal_dir.open(&seg_path, false) {
                    let _ = local_cell::read_whole(&file);
                    let _ = local_cell::read_object(&file);
                }
            } else {
                write_mem_file(&wal_dir, "wal", input);
            }
            let _ = LocalCell::recover(wal_dir);
        },
        repair_cell_dir_hashes,
    );

    if std::env::var_os("CLADEFS_FUZZ_REPLAY_HEX").is_none()
        && std::env::var_os("CLADEFS_FUZZ_REPLAY_FILE").is_none()
    {
        assert!(stats.seeds_loaded >= 10, "expected golden seeds from formats/cell-directory");
    }
    assert!(stats.executions > 0);
}

/// Builds a synthetic `FXLG` segment log for cell 7 / segment 3 containing a single `Runs::Held`
/// record at `(offset, run_len)` carrying `held_len` bytes, with valid header and record hashes.
fn synthetic_held_run_log(offset: u64, run_len: u64, held_len: usize) -> Vec<u8> {
    let salt: u64 = 0x5a1d;
    let mut buf = vec![0u8; LOG_RECORDS_OFF];
    buf[..4].copy_from_slice(b"FXLG");
    buf[4..8].copy_from_slice(&local_cell::FORMAT.current.to_le_bytes());
    buf[8..16].copy_from_slice(&salt.to_le_bytes());
    buf[16..24].copy_from_slice(&7u64.to_le_bytes());
    buf[24..32].copy_from_slice(&3u64.to_le_bytes());
    buf[32..40].copy_from_slice(&7u64.to_le_bytes());
    buf[40..44].copy_from_slice(&1u32.to_le_bytes());
    buf[44..44 + SALT_LEN].fill(0x33);
    let header_hash = rapidhash::v1::rapidhash_v1_inline::<true, false, false, true>(
        &buf[..LOG_HASHED_LEN],
        &rapidhash::v1::DEFAULT_RAPID_SECRETS,
    );
    buf[LOG_HASHED_LEN..LOG_HEADER_LEN].copy_from_slice(&header_hash.to_le_bytes());

    // Bincode-encoded versioned `LogRecord { contents, runs: Runs::Held(Bytes(..)) }` + 32-byte MAC.
    let mut payload = Vec::new();
    payload.extend_from_slice(&local_cell::FORMAT.current.to_le_bytes());
    payload.extend_from_slice(&1u64.to_le_bytes()); // commits.len()
    payload.extend_from_slice(&0x0010_0002u64.to_le_bytes()); // commits[0]
    payload.extend_from_slice(&1u64.to_le_bytes()); // extents.len()
    payload.extend_from_slice(&7u64.to_le_bytes()); // ExtentId.cell
    payload.extend_from_slice(&1u64.to_le_bytes()); // ExtentId.sequence
    payload.extend_from_slice(&offset.to_le_bytes());
    payload.extend_from_slice(&run_len.to_le_bytes());
    payload.extend_from_slice(&0u64.to_le_bytes()); // own.len()
    payload.extend_from_slice(&0u64.to_le_bytes()); // frees.len()
    payload.push(0); // root: None
    payload.extend_from_slice(&2u64.to_le_bytes()); // next_sequence
    payload.push(0); // capacity: None
    payload.push(0); // continued: None
    payload.extend_from_slice(&0u64.to_le_bytes()); // versions.len()
    payload.extend_from_slice(&2u32.to_le_bytes()); // Runs::Held variant
    payload.extend_from_slice(&(held_len as u64).to_le_bytes());
    payload.extend(std::iter::repeat_n(0xabu8, held_len));
    payload.extend_from_slice(&[0u8; MAC_LEN]);

    let start = buf.len();
    buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    buf.extend_from_slice(&0u64.to_le_bytes());
    buf.extend_from_slice(&payload);
    repair_salted_records(&mut buf[start..], salt);
    buf
}

#[test]
fn recover_rejects_sparse_held_run_without_large_allocation() {
    let valid_store = format!(
        "{}{}\nblock_size 4096\ncell {}/{}\ncapacity 1048576\n",
        local_cell::DESCRIPTION_HEADER,
        local_cell::FORMAT.current,
        base32_id::Short(0x2f),
        base32_id::Short(7),
    );
    let cell_pad = Padded(7u64).to_string();
    let seg_pad = Padded(3u64).to_string();

    // Case 1: Hunt ci-4fb5e395 reproducer shape — zero-length run at 1008 MiB with 16 held bytes.
    // Case 2: Matching length run at 1008 MiB with 16 held bytes on a 0-byte raw segment file.
    for (offset, run_len, held_len) in
        [(0x3f00_000f_u64, 0u64, 16usize), (1008u64 << 20, 16u64, 16usize)]
    {
        let log = synthetic_held_run_log(offset, run_len, held_len);
        let dir = MemDir::serial();
        write_mem_file(&dir, local_cell::DESCRIPTION, valid_store.as_bytes());
        for sub in [
            "segments".to_owned(),
            format!("segments/{cell_pad}"),
            "extents".to_owned(),
            format!("extents/{cell_pad}"),
            "logs".to_owned(),
            format!("logs/{cell_pad}"),
            "open-segments".to_owned(),
            format!("open-segments/{cell_pad}"),
            "open-extents".to_owned(),
            format!("open-extents/{cell_pad}"),
        ] {
            let _ = dir.create_dir(&sub);
        }
        write_mem_file(&dir, &format!("logs/{cell_pad}/{seg_pad}"), &log);
        write_mem_file(&dir, &format!("open-segments/{cell_pad}/{seg_pad}"), &[]);

        // Must stay within `BoundedAlloc` without allocating ~1 GiB for the sparse offset.
        let _guard = fuzz_engine::HeapGuard::enter(64 << 20);
        let _ = LocalCell::recover(dir);
    }
}

const BLOCK: usize = 4096;
const STATEFUL_CELL: CellId = test_cell(5);

const STATEFUL_OPTIONS: Options = Options {
    max_extent: 24 << 10,
    segment_size: 16 << 10,
    segment_age: Duration::from_secs(3600),
    large_extent: 12 << 10,
    open_files: 3,
    held_most: 4 << 10,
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
fn fuzz_local_cell_stateful_crash_recovery() {
    let rt = tokio::runtime::Builder::new_current_thread().build().expect("tokio runtime");

    // Seed with structured operation sequences covering write/overwrite/read/free/commit/crash.
    let seeds = vec![
        vec![0, 1, 2, 1, 4, 3, 2, 7, 1, 0, 2, 5, 8, 1, 2],
        vec![0, 3, 0, 1, 1, 0, 4, 6, 7, 2, 0, 2, 3, 8, 3],
        vec![0, 2, 0, 2, 5, 9, 4, 8, 2, 0, 1, 4, 2, 8, 0],
        vec![0, 0, 0, 11, 0, 0, 4, 0, 3, 0, 11, 9, 8, 1, 2],
    ];

    let cfg = FuzzConfig::new("local_cell_stateful_crash")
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
            let mut durable_epoch: usize = 0;
            let mut open_extents: Vec<ExtentId> = Vec::new();
            let mut next_sequence: u64 = 1;
            let mut version_id: u64 = 1;

            let max_ops = 28;
            for _ in 0..max_ops {
                if cur.is_empty() {
                    break;
                }
                let op = cur.u8() % 12;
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
                    // 4: Durable commit (optional root update).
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
                        cell.commit(new_root.as_deref()).await.expect("durable commit");
                        durable_epoch = epochs.len() - 1;
                    }
                    // 5: Ordered (non-durable) commit (can be lost or kept across crash).
                    5 => {
                        let new_root = cur.bool().then(|| {
                            let len = cur.usize_below(16);
                            cur.take_exact_or_rest(len).to_vec()
                        });
                        if let Some(root) = &new_root {
                            model.root = root.clone();
                        }
                        epochs.push(model.clone());
                        open_extents.clear();
                        cell.commit_ordered(new_root.as_deref()).await.expect("ordered commit");
                    }
                    // 6: Flush pending ordered commits to durable.
                    6 => {
                        cell.flush().await.expect("flush");
                        durable_epoch = epochs.len() - 1;
                    }
                    // 7: Seal / close open segment (`close_segment` or `close_now`).
                    7 => {
                        if cur.bool() {
                            cell.close_segment().expect("close_segment");
                        } else {
                            let _ = cell.close_now().await.expect("close_now");
                        }
                    }
                    // 8: Crash + Reopen (clean close, process kill, power loss, or torn power loss).
                    8 => {
                        let mode = cur.u8() % 4;
                        let crash_seed = cur.u64();
                        let next_dir = match mode {
                            0 => {
                                // Clean close + reopen: must recover latest committed state.
                                cell.close().await.expect("clean close");
                                durable_epoch = epochs.len() - 1;
                                drop(cell);
                                dir.clone()
                            }
                            1 => {
                                drop(cell);
                                dir.killed()
                            }
                            2 => {
                                drop(cell);
                                dir.crash(crash_seed)
                            }
                            _ => {
                                drop(cell);
                                dir.crash_corrupting(crash_seed)
                            }
                        };
                        dir = next_dir;
                        cell = LocalCell::open(dir.clone(), STATEFUL_OPTIONS)
                            .expect("reopen after crash");
                        let recovered_abs = cell.last_commit().expect("last_commit") as usize;
                        assert!(
                            recovered_abs >= epoch_base + durable_epoch
                                && recovered_abs < epoch_base + epochs.len(),
                            "recovered commit {recovered_abs} outside durable..latest ({}..{})",
                            epoch_base + durable_epoch,
                            epoch_base + epochs.len()
                        );
                        let rel = recovered_abs - epoch_base;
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
                        durable_epoch = 0;
                        open_extents.clear();
                        next_sequence = next_sequence.max(cell.info().expect("info").next_sequence);
                    }
                    // 9: Fork / version cut (`commit_version`).
                    9 => {
                        let cut = NewVersion { id: version_id, keep_last: None };
                        version_id += 1;
                        match cell.commit_version(cut, false).await {
                            Ok(_) => {
                                // Version commits snapshot the last committed epoch without sealing
                                // open extents (boards 14745, 14746).
                                let last_committed = epochs.last().expect("initial epoch").clone();
                                epochs.push(last_committed);
                                durable_epoch = epochs.len() - 1;
                            }
                            Err(err) if err.is::<NotQuiescent>() => {}
                            Err(err) => panic!("commit_version failed unexpectedly: {err:?}"),
                        }
                    }
                    // 11: Commit the frees alone (`commit_frees`): nothing with an extent open, which
                    // stays open; else the cell is at rest.
                    11 => {
                        let was_at_rest = cell.at_rest().expect("at_rest");
                        let committed = cell.commit_frees().await.expect("commit_frees");
                        assert_eq!(committed, open_extents.is_empty() && !was_at_rest);
                        assert_eq!(cell.at_rest().expect("at_rest"), open_extents.is_empty());
                        if committed {
                            epochs.push(model.clone());
                        }
                        if let Some(&extent) = cur.choose(&open_extents) {
                            let data = make_block_payload(&mut cur, 1);
                            cell.write(extent, 0, &data).await.expect("write still open extent");
                            let entry = model.extents.get_mut(&extent).expect("model extent");
                            entry[..data.len()].copy_from_slice(&data);
                        }
                    }
                    // 10: Simulate write-then-discard (truncation/abort of uncommitted extent).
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
