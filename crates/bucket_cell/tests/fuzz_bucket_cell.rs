// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Bazel-native coverage-guided fuzz tests for `bucket_cell` untrusted object decoders:
//! - `object_tail`: segment/object tails (`object::Tail::of`) with CRC-repairing fixup
//! - `checkpoint`: keyless checkpoint decoding (`checkpoint::decode`) with CRC-repairing fixup
//! - `small_objects`: all small bucket metadata decoders seeded with an object of each kind (`samples`)

use bucket_cell::layout::{self, Location};
use bucket_cell::recovery::State;
use bucket_cell::samples::{self, Object};
use extent_device::ExtentId;
use fuzz_engine::mutator::Rng;
use fuzz_engine::{FuzzConfig, run, run_with_fixup};

#[global_allocator]
static ALLOCATOR: fuzz_engine::BoundedAlloc = fuzz_engine::BoundedAlloc;

const TRAILER_LEN: usize = extent_frame::TRAILER as usize;
const FOOTER_CRC_OFF: usize = 24;
const TABLE_CRC_OFF: usize = TRAILER_LEN - 16;
const ENTRY_LEN: usize = extent_frame::ENTRY as usize;

/// Repairs the `extent_frame` footer and table CRC32C fields (and keeps `footer_len` aligned with
/// the buffer length when structurally valid) on ~50% of mutated tails so SanCov + CmpLog explores
/// past CRC checks while still fuzzing corrupt CRCs on the remaining ~50%.
fn repair_tail_crcs(buf: &mut Vec<u8>, rng: &mut Rng) {
    if !rng.bool() {
        return;
    }
    repair_tail_crcs_unconditional(buf);
}

fn repair_tail_crcs_unconditional(buf: &mut [u8]) {
    if buf.len() < TRAILER_LEN {
        return;
    }
    let trailer_start = buf.len() - TRAILER_LEN;
    let Ok(data_len_bytes): Result<[u8; 8], _> = buf[trailer_start..trailer_start + 8].try_into()
    else {
        return;
    };
    let data_len = u64::from_le_bytes(data_len_bytes);
    let parts = data_len.div_ceil(extent_frame::PART);
    if parts > extent_frame::MAX_PARTS {
        return;
    }
    let Some(table_len_u64) = parts.checked_mul(extent_frame::ENTRY) else {
        return;
    };
    let Ok(table_len) = usize::try_from(table_len_u64) else {
        return;
    };
    let Some(table_start) = trailer_start.checked_sub(table_len) else {
        return;
    };

    // Keep `footer_len` consistent with `[0..table_start]` so length-changing mutations still
    // reach `Parts::of_suffix` and `check_footer`.
    buf[trailer_start + 16..trailer_start + 24]
        .copy_from_slice(&(table_start as u64).to_le_bytes());

    let footer_crc = extent_frame::crc(&buf[..table_start]);
    buf[trailer_start + FOOTER_CRC_OFF..trailer_start + FOOTER_CRC_OFF + 4]
        .copy_from_slice(&footer_crc.to_le_bytes());

    let table_crc = extent_frame::crc(&buf[table_start..trailer_start + TABLE_CRC_OFF]);
    buf[trailer_start + TABLE_CRC_OFF..trailer_start + TABLE_CRC_OFF + 4]
        .copy_from_slice(&table_crc.to_le_bytes());
}

/// Repairs part, footer, and table CRC32C fields on ~50% of mutated checkpoint buffers so SanCov + CmpLog penetrates into `TableFooter`, `State`,
/// block entry, and appendix decoders while still exercising CRC rejections on the other ~50%.
fn repair_checkpoint_crcs(buf: &mut Vec<u8>, rng: &mut Rng) {
    if !rng.bool() {
        return;
    }
    repair_checkpoint_crcs_unconditional(buf);
}

fn repair_checkpoint_crcs_unconditional(obj: &mut [u8]) {
    if obj.len() < TRAILER_LEN {
        return;
    }
    let trailer_start = obj.len() - TRAILER_LEN;
    let Ok(data_len_bytes): Result<[u8; 8], _> = obj[trailer_start..trailer_start + 8].try_into()
    else {
        return;
    };
    let Ok(stored_len_bytes): Result<[u8; 8], _> =
        obj[trailer_start + 8..trailer_start + 16].try_into()
    else {
        return;
    };
    let data_len = u64::from_le_bytes(data_len_bytes);
    let stored_len = u64::from_le_bytes(stored_len_bytes);
    let parts = data_len.div_ceil(extent_frame::PART);
    if parts > extent_frame::MAX_PARTS {
        return;
    }
    let Some(table_len_u64) = parts.checked_mul(extent_frame::ENTRY) else {
        return;
    };
    let Ok(table_len) = usize::try_from(table_len_u64) else {
        return;
    };
    let Some(table_start) = trailer_start.checked_sub(table_len) else {
        return;
    };
    let Ok(stored_len_usize) = usize::try_from(stored_len) else {
        return;
    };
    if stored_len_usize > table_start {
        return;
    }

    // Align `footer_len` to `[stored_len..table_start]` so mutated footers pass `Frame::of`.
    let footer_len = (table_start - stored_len_usize) as u64;
    obj[trailer_start + 16..trailer_start + 24].copy_from_slice(&footer_len.to_le_bytes());

    // Repair each part entry's stored-bytes CRC32C when its range sits within `0..stored_len`.
    for part_idx in 0..(parts as usize) {
        let entry_off = table_start + part_idx * ENTRY_LEN;
        let Ok(off_bytes): Result<[u8; 8], _> = obj[entry_off..entry_off + 8].try_into() else {
            break;
        };
        let Ok(len_bytes): Result<[u8; 4], _> = obj[entry_off + 8..entry_off + 12].try_into()
        else {
            break;
        };
        let Ok(part_off) = usize::try_from(u64::from_le_bytes(off_bytes)) else {
            continue;
        };
        let part_len = u32::from_le_bytes(len_bytes) as usize;
        if let Some(part_end) = part_off.checked_add(part_len)
            && part_end <= stored_len_usize
        {
            let part_crc = extent_frame::crc(&obj[part_off..part_end]);
            obj[entry_off + 12..entry_off + 16].copy_from_slice(&part_crc.to_le_bytes());
        }
    }

    let footer_crc = extent_frame::crc(&obj[stored_len_usize..table_start]);
    obj[trailer_start + FOOTER_CRC_OFF..trailer_start + FOOTER_CRC_OFF + 4]
        .copy_from_slice(&footer_crc.to_le_bytes());

    let table_crc = extent_frame::crc(&obj[table_start..trailer_start + TABLE_CRC_OFF]);
    obj[trailer_start + TABLE_CRC_OFF..trailer_start + TABLE_CRC_OFF + 4]
        .copy_from_slice(&table_crc.to_le_bytes());
}

fn sample_checkpoint_state(extents: u64) -> State {
    let cell = layout::test_cell(3);
    let mut state = State::new(cell);
    for seq in 0..extents {
        let key: std::sync::Arc<str> = std::sync::Arc::from(layout::segment(cell, seq / 2, 1));
        state
            .extents
            .insert(ExtentId::new(cell.id, seq), Location { key, offset: seq * 4096, len: 4096 });
    }
    for seg in 0..extents.div_ceil(2) {
        state.lengths.insert(std::sync::Arc::from(layout::segment(cell, seg, 1)), 8192);
    }
    state.root = Some(b"root-seed".to_vec());
    state.through = Some(7);
    state.capacity = Some(1 << 24);
    state
}

#[test]
fn fuzz_object_tail() {
    let cell = layout::test_cell(1);
    let key = bucket_cell::testing::encrypting(cell);

    // Build valid framed object tails of varying data/footer sizes so fuzzing starts past magic
    // and CRC checks, and verify our CRC repair helper preserves a valid tail identically.
    let mut seeds = Vec::new();
    for (data, footer) in [
        (&[][..], &b""[..]),
        (&[1u8; 64][..], &b"footer"[..]),
        (&[0x5au8; 5000][..], &b"segment-footer-seed"[..]),
    ] {
        let framed = layout::with_footer(data, &footer.to_vec(), key);
        let tail_start = extent_frame::Frame::of(&framed).unwrap().tail().start as usize;
        let tail = framed[tail_start..].to_vec();
        let mut repaired = tail.clone();
        repair_tail_crcs_unconditional(&mut repaired);
        assert_eq!(repaired, tail, "CRC fixup must be a no-op on a valid tail");
        assert!(
            bucket_cell::object::Tail::of(
                "cells/0000000000001/segments/0000000000002",
                tail.clone()
            )
            .is_ok()
        );
        seeds.push(tail);
    }

    // Every kind of footer, wrapped into a valid framed tail.
    let id = extent_frame::KeyId { cell: cell.id, generation: 0 };
    let dek = extent_frame::Secret::from_bytes(&[7; 32]);
    for samples::Sample { kind, bytes, .. } in samples::objects() {
        if matches!(
            kind,
            Object::SegmentFooter
                | Object::OwnExtentFooter
                | Object::CheckpointFooter
                | Object::EvidenceFooter
        ) {
            let framed = extent_frame::framed(&[0xabu8; 128], &bytes, (&dek, id));
            let tail_start = extent_frame::Frame::of(&framed).unwrap().tail().start as usize;
            seeds.push(framed[tail_start..].to_vec());
        }
    }

    seeds.push(Vec::new());
    seeds.push(vec![0u8; TRAILER_LEN]);

    let cfg =
        FuzzConfig::new("bucket_cell_object_tail").max_len(16 * 1024).seeds(seeds).dictionary([
            b"cladefs3".to_vec(),
            b"cladefs2".to_vec(),
            3u32.to_le_bytes().to_vec(),
            extent_frame::PART.to_le_bytes().to_vec(),
            extent_frame::ALIGN.to_le_bytes().to_vec(),
        ]);

    let stats = run_with_fixup(
        cfg,
        |input| {
            // Untrusted tail rejection is expected; exercise follow-up accessors on valid tails.
            if let Ok(tail) = bucket_cell::object::Tail::of(
                "cells/0000000000001/segments/0000000000002",
                input.to_vec(),
            ) {
                let _ = tail.footer();
                // Keyless open checks CRC/encryption handling without holding DEKs.
                let _ = tail.open(&extent_frame::NoKeys);
                for idx in 0..tail.parts.stored.len().min(64) as u64 {
                    // Bounds-checked part metadata accessor on valid parsed tail.
                    let _ = tail.parts.part(idx);
                }
            }
        },
        repair_tail_crcs,
    );

    assert!(stats.executions > 0);
    if fuzz_engine::sancov_active() {
        assert!(stats.covered_edges > 0);
    }
}

#[test]
fn fuzz_checkpoint() {
    let key = bucket_cell::testing::encrypting(layout::test_cell(1));
    let mut seeds = Vec::new();
    for extents in [0u64, 1, 8] {
        let encoded = bucket_cell::checkpoint::encode(&sample_checkpoint_state(extents), key);
        let mut repaired = encoded.clone();
        repair_checkpoint_crcs_unconditional(&mut repaired);
        assert_eq!(repaired, encoded, "CRC fixup must be a no-op on a valid checkpoint");
        assert!(bucket_cell::checkpoint::decode(&encoded).is_ok());
        seeds.push(encoded);
    }
    seeds.push(Vec::new());
    seeds.push(vec![0u8; TRAILER_LEN]);

    let cfg =
        FuzzConfig::new("bucket_cell_checkpoint").max_len(32 * 1024).seeds(seeds).dictionary([
            b"cladefs3".to_vec(),
            3u32.to_le_bytes().to_vec(),
            layout::FORMAT.current.to_le_bytes().to_vec(),
        ]);

    let stats = run_with_fixup(
        cfg,
        |input| {
            // Fuzz target: decoder refusal on corrupted/mutated checkpoints is expected.
            let _ = bucket_cell::checkpoint::decode(input);
        },
        repair_checkpoint_crcs,
    );

    assert!(stats.executions > 0);
    if fuzz_engine::sancov_active() {
        assert!(stats.covered_edges > 0);
    }
}

#[test]
fn fuzz_small_objects() {
    // An object of every kind, and nothing for each, after the number that picks its decoder.
    let selector = |kind: Object| {
        let at =
            Object::ALL.iter().position(|&other| other == kind).expect("a kind of Object::ALL");
        u8::try_from(at).expect("few kinds")
    };
    let seeds: Vec<Vec<u8>> = samples::objects()
        .into_iter()
        .map(|sample| (sample.kind, sample.bytes))
        .chain(Object::ALL.map(|kind| (kind, Vec::new())))
        .map(|(kind, bytes)| [&[selector(kind)], &bytes[..]].concat())
        .collect();

    let cfg =
        FuzzConfig::new("bucket_cell_small_objects").max_len(16 * 1024).seeds(seeds).dictionary([
            b"fxev".to_vec(),
            b"\"storage_versions\"".to_vec(),
            layout::FORMAT.current.to_le_bytes().to_vec(),
            bucket_cell::events::FORMAT.current.to_le_bytes().to_vec(),
        ]);

    let stats = run(cfg, |input| {
        let Some((&which, bytes)) = input.split_first() else { return };
        let kind = Object::ALL[usize::from(which) % Object::ALL.len()];
        // Fuzz target: malformed objects are expected to return Err cleanly.
        let _ = kind.decode(bytes);
    });

    assert!(stats.executions > 0);
    if fuzz_engine::sancov_active() {
        assert!(stats.covered_edges > 0);
    }
}
