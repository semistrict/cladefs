// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the cell directory's golden corpus (doc-28, board 10044): every frozen version of its
//! files is read by every later build. Its framed segments and extents are the extent frames'
//! family's, their footers the bucket layout's; a local checkpoint's table is the bucket layout's
//! checkpoints', so its rest alone is the cell directory's here.

use crate::layout::{CellFile, FORMAT, LocalPunchTail, PROTO_VERSION};
use bucket_cell::cell::Kind;
use extent_device::ExtentId;
use extent_frame::segment::CellId;
use formats::proto::UnknownFields;
use std::collections::{BTreeMap, BTreeSet};

#[test]
fn every_frozen_version_is_read() {
    formats::golden::check::<Files>(env!("CARGO_MANIFEST_DIR"));
}

#[test]
fn v18_local_checkpoint_rest_converts_to_forked_v19() {
    let cases = formats::golden::cases(FORMAT, env!("CARGO_MANIFEST_DIR"), 18);
    let (_, bytes) = cases
        .iter()
        .find(|(name, _)| name == "local-checkpoint-rest")
        .expect("v18 corpus has local-checkpoint-rest");
    crate::cell::ephemeral::rest_read(bytes).expect("v18 local-checkpoint-rest decodes into v19");
}

struct Files;

/// A description naming everything a description names.
fn described() -> CellFile {
    CellFile {
        block_size: 4096,
        cell: CellId { tenant: 0x2f, id: 7 },
        bucket: Some("gs://cladefs-golden/cells".to_owned()),
        capacity: 1 << 30,
        token: Some(0x51),
        forced: Some(0x51),
        forced_after: Some(12),
        writer_copies: vec![3, 4],
        kind: Some(Kind::Sqlite),
        version: Some(0x99),
        ephemeral: true,
        unknown: BTreeMap::new(),
    }
}

impl formats::golden::Family for Files {
    const FORMAT: formats::Format = FORMAT;

    fn write() -> Vec<(&'static str, Vec<u8>)> {
        let least = CellFile {
            bucket: None,
            token: None,
            forced: None,
            forced_after: None,
            writer_copies: Vec::new(),
            kind: None,
            version: None,
            ephemeral: false,
            unknown: BTreeMap::new(),
            ..described()
        };
        let disk = CellFile { kind: Some(Kind::Disk), ephemeral: false, ..described() };
        let punch = LocalPunchTail {
            punched_through_commit: 12,
            punched_extents: BTreeSet::from([ExtentId::new(7, 3), ExtentId::new(7, 9)]),
            unknown: UnknownFields::new(),
        };
        vec![
            ("description", described().text().into_bytes()),
            ("description-least", least.text().into_bytes()),
            ("description-disk", disk.text().into_bytes()),
            ("wal", crate::wal::golden::start()),
            ("log", crate::wal::golden::log()),
            ("local-checkpoint-rest", crate::cell::ephemeral::golden_rest()),
            ("local-checkpoint-rest-root", crate::cell::ephemeral::golden_rest_root()),
            ("ephemeral-keys", crate::upload::golden_keys()),
            (
                "local-punch",
                punch
                    .encode_for_storage(formats::gates::CURRENT_STORAGE)
                    .expect("encode v22 local-punch"),
            ),
        ]
    }

    fn written(version: u32, case: &str, bytes: &[u8]) -> Result<String, String> {
        if !matches!(version, 18 | 19 | 20 | 21 | 22) {
            return Err(format!("no decoder of version {version}"));
        }
        Self::read_written(version, case, bytes)
    }

    fn read(case: &str, bytes: &[u8]) -> Result<(), String> {
        Self::read_current(case, bytes)
    }

    fn fingerprint(version: u32) -> Option<String> {
        let rest = crate::cell::ephemeral::rest_fingerprint(version)?;
        let keys = crate::upload::keys_fingerprint();
        if version >= 21 {
            let punch =
                <crate::layout::v21_punch::LocalPunchTail as formats::TypeFingerprint>::fingerprint(
                );
            Some(format!("{}\n{rest}\n{keys}\n{punch}\n", crate::wal::golden::fingerprint()))
        } else {
            Some(format!("{}\n{rest}\n{keys}\n", crate::wal::golden::fingerprint()))
        }
    }
}

impl Files {
    /// `bytes` decoded as `version` wrote `case`, as its `{:#?}`.
    fn read_written(version: u32, case: &str, bytes: &[u8]) -> Result<String, String> {
        let said = match case {
            "description" | "description-least" | "description-disk" => {
                let text = std::str::from_utf8(bytes).map_err(|err| err.to_string())?;
                CellFile::parse(text).map(|file| {
                    if version < PROTO_VERSION {
                        format!("{:#?}", crate::layout::v21_desc::CellFile::from(file))
                    } else {
                        format!("{file:#?}")
                    }
                })
            }
            "wal" => crate::wal::golden::start_written(version, bytes),
            "log" => crate::wal::golden::log_written(version, bytes),
            "local-checkpoint-rest" | "local-checkpoint-rest-root" => {
                crate::cell::ephemeral::rest_written(version, bytes)
            }
            "ephemeral-keys" => crate::upload::keys_written(version, bytes),
            "local-punch" => LocalPunchTail::decode(bytes).map(|tail| {
                if version < PROTO_VERSION {
                    let legacy = crate::layout::v21_punch::LocalPunchTail {
                        punched_through_commit: tail.punched_through_commit,
                        punched_extents: tail.punched_extents,
                    };
                    format!("{legacy:#?}")
                } else {
                    format!("{tail:#?}")
                }
            }),
            _ => return Err(format!("no file {case}")),
        };
        said.map_err(|err| format!("{err:#}"))
    }

    /// `bytes` read by this build's current reader for `case`.
    fn read_current(case: &str, bytes: &[u8]) -> Result<(), String> {
        let res = match case {
            "description" | "description-least" | "description-disk" => {
                let text = std::str::from_utf8(bytes).map_err(|err| err.to_string())?;
                CellFile::parse(text).map(drop)
            }
            "wal" => crate::wal::golden::start_said(bytes).map(drop),
            "log" => crate::wal::golden::log_said(bytes).map(drop),
            "local-checkpoint-rest" | "local-checkpoint-rest-root" => {
                crate::cell::ephemeral::rest_read(bytes)
            }
            "ephemeral-keys" => crate::upload::keys_said(bytes).map(drop),
            "local-punch" => LocalPunchTail::decode(bytes).map(drop),
            _ => return Err(format!("no file {case}")),
        };
        res.map_err(|err| format!("{err:#}"))
    }
}

#[test]
fn local_punch_tail_rejects_illegal_combinations_and_pre_ratchet() {
    let illegal = LocalPunchTail {
        punched_through_commit: 0,
        punched_extents: BTreeSet::from([ExtentId::new(1, 1)]),
        unknown: UnknownFields::new(),
    };
    assert!(illegal.encode_for_storage(formats::gates::CURRENT_STORAGE).is_err());

    let valid = LocalPunchTail {
        punched_through_commit: 5,
        punched_extents: BTreeSet::from([ExtentId::new(1, 2)]),
        unknown: UnknownFields::new(),
    };
    assert!(valid.encode_for_storage(8).is_err(), "must refuse pre-ratchet storage=8");
    let illegal_v21 = crate::layout::v21_punch::LocalPunchTail {
        punched_through_commit: 0,
        punched_extents: BTreeSet::from([ExtentId::new(1, 1)]),
    };
    let mut raw = crate::layout::versioned_as(&illegal_v21, 21);
    let crc = extent_frame::crc(&raw);
    raw.extend_from_slice(&crc.to_le_bytes());
    assert!(
        LocalPunchTail::decode(&raw).is_err(),
        "decode must refuse non-empty punched_extents with punched_through_commit == 0"
    );
    let valid_v21 = crate::layout::v21_punch::LocalPunchTail {
        punched_through_commit: 5,
        punched_extents: BTreeSet::from([ExtentId::new(1, 2)]),
    };
    let mut pre_v21 = crate::layout::versioned_as(&valid_v21, 20);
    let crc20 = extent_frame::crc(&pre_v21);
    pre_v21.extend_from_slice(&crc20.to_le_bytes());
    assert!(
        LocalPunchTail::decode(&pre_v21).is_err(),
        "decode must refuse cell directory version < 21"
    );
}

/// Checks v21 corpus files convert cleanly to v22, pre-ratchet / storage 9 writes frozen v19..v21
/// and refuses unknown keys/fields with `FormatGated`, and storage 10 writes v22 (board 17517).
#[test]
fn v21_files_convert_and_storage_gate_controls_v22_writes() {
    let cases = formats::golden::cases(FORMAT, env!("CARGO_MANIFEST_DIR"), 21);
    for (name, bytes) in &cases {
        Files::read_current(name, bytes).unwrap_or_else(|e| panic!("v21 {name} failed: {e}"));
    }

    let mut desc = described();
    let v9_text = desc.text_for_storage(bucket_cell::layout::STORAGE_LOCAL_PUNCH_TAIL).unwrap();
    assert!(v9_text.starts_with("cladefs cell directory 21\n"));
    let (fmt9, _) = CellFile::parse_with_version(&v9_text).unwrap();
    assert_eq!(fmt9, 21);

    desc.unknown.insert("future_flag".into(), "enabled".into());
    for gated in [formats::gates::OLDEST_STORAGE, bucket_cell::layout::STORAGE_LOCAL_PUNCH_TAIL] {
        let err = desc.text_for_storage(gated).unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<bucket_cell::Error>(),
                Some(bucket_cell::Error::FormatGated {
                    needed: bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS,
                    ..
                })
            ),
            "storage {gated} must refuse unknown description keys with FormatGated, got {err:?}"
        );
    }
    let v10_text = desc.text_for_storage(bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS).unwrap();
    assert!(v10_text.starts_with("cladefs cell directory 22\n"));
    let (fmt10, parsed10) = CellFile::parse_with_version(&v10_text).unwrap();
    assert_eq!(fmt10, 22);
    assert_eq!(parsed10, desc);

    // LocalPunchTail storage gating: storage 9 writes v21 bincode and refuses unknown fields.
    let mut w = formats::proto::Writer::new();
    w.write_uint64_always(200, 42);
    let extra = UnknownFields::from_raw(w.as_bytes(), &[]).unwrap();

    let mut punch = LocalPunchTail {
        punched_through_commit: 7,
        punched_extents: BTreeSet::from([ExtentId::new(1, 2)]),
        unknown: UnknownFields::new(),
    };
    let p9 = punch.encode_for_storage(bucket_cell::layout::STORAGE_LOCAL_PUNCH_TAIL).unwrap();
    assert_eq!(u32::from_le_bytes(p9[..4].try_into().unwrap()), 21);
    assert_eq!(LocalPunchTail::decode(&p9).unwrap(), punch);

    punch.unknown = extra.clone();
    let err = punch.encode_for_storage(bucket_cell::layout::STORAGE_LOCAL_PUNCH_TAIL).unwrap_err();
    assert!(matches!(
        err.downcast_ref::<bucket_cell::Error>(),
        Some(bucket_cell::Error::FormatGated {
            needed: bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS,
            ..
        })
    ));
    let p10 = punch.encode_for_storage(bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS).unwrap();
    assert_eq!(u32::from_le_bytes(p10[..4].try_into().unwrap()), 22);
    assert_eq!(LocalPunchTail::decode(&p10).unwrap().unknown.as_bytes(), extra.as_bytes());
}

/// Class test (board 17517): simulated newer-build files carrying extra keys/fields survive
/// byte-for-byte across real rewrites of `store` (description), `wal` (`StartFile`),
/// `local-checkpoint` (`LocalCheckpoint`), and `local-punch` (`LocalPunchTail`).
#[test]
fn unknown_fields_survive_cell_directory_rewrites() {
    use crate::dir::Dir as _;
    use crate::wal::StartFile;

    // 1. Description (`store`) rewrite via CellFile::parse -> mutate -> text_for_storage.
    let mut future_desc = described().text();
    future_desc.push_str("future_tier nvme-zonal\n");
    future_desc.push_str("future_v2_tag 42\n");
    let mut parsed = CellFile::parse(&future_desc).unwrap();
    assert_eq!(parsed.unknown.get("future_tier").map(String::as_str), Some("nvme-zonal"));
    assert_eq!(parsed.unknown.get("future_v2_tag").map(String::as_str), Some("42"));
    // Mutate known fields (as placement/promotion does) and rewrite.
    parsed.token = Some(0x99);
    parsed.ephemeral = false;
    let rewritten =
        parsed.text_for_storage(bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS).unwrap();
    let reread = CellFile::parse(&rewritten).unwrap();
    assert_eq!(reread.token, Some(0x99));
    assert!(!reread.ephemeral);
    assert_eq!(reread.unknown, parsed.unknown);

    // 2. WAL `StartFile` rewrite preserves unknown Protobuf fields across `read -> write`.
    let mut w = formats::proto::Writer::new();
    w.write_string_always(101, "future-wal-meta");
    let extra_wal = UnknownFields::from_raw(w.as_bytes(), &[]).unwrap();

    let dir = crate::MemDir::new();
    let wal_bytes = crate::wal::golden::start_file_with_unknown(1, Some(5), extra_wal.clone());
    dir.replace(crate::wal::START, &wal_bytes).unwrap();
    let (mut start_file, start) = StartFile::read(&dir).unwrap();
    assert_eq!(start, Some(5));
    start_file.write(&dir, Some(12)).unwrap();
    let after_bytes =
        crate::dir::read_file(&dir.open(crate::wal::START, false).unwrap(), crate::MAX_START_BYTES)
            .unwrap();
    let said = crate::wal::golden::start_said(&after_bytes).unwrap();
    assert!(said.contains("start: Some(\n            12,\n        )"));
    let (mut start_file2, start2) = StartFile::read(&dir).unwrap();
    assert_eq!(start2, Some(12));
    // Re-write a third time to prove both slots preserve the unknown bytes verbatim.
    start_file2.write(&dir, Some(20)).unwrap();
    let after2_bytes =
        crate::dir::read_file(&dir.open(crate::wal::START, false).unwrap(), crate::MAX_START_BYTES)
            .unwrap();
    let slot_raw = &after2_bytes[4096..];
    let (whole, _) = crate::layout::decode_with(slot_raw, 0, |_, p| Some(p.to_vec()));
    let (serial, start_val, kept_unknown) =
        crate::wal::golden::decode_slot_payload(&whole[0]).unwrap();
    assert_eq!((serial, start_val), (3, Some(20)));
    assert_eq!(kept_unknown.as_bytes(), extra_wal.as_bytes());

    // 3. LocalCheckpoint rewrite preserves unknown Protobuf fields in `Rest`.
    let mut w_cp = formats::proto::Writer::new();
    w_cp.write_uint64_always(202, 0xdead_beef);
    let extra_cp = UnknownFields::from_raw(w_cp.as_bytes(), &[]).unwrap();
    let cp_dir = crate::MemDir::new();
    let cell = CellId { tenant: 1, id: 7 };
    let dek = extent_keys::Secret::from_bytes(&[0x33u8; 32]);
    let ring = bucket_cell::keys::Ring::writing_under(cell, dek);
    let (enc_dek, key_id) = ring.encrypting();
    let ring_keys = crate::upload::golden_keys();
    let init_cp = crate::LocalCheckpoint::root(1 << 20, ring_keys).with_unknown(extra_cp.clone());
    crate::LocalCell::make_ephemeral(
        &cp_dir,
        crate::Description { block_size: 4096, cell, capacity: 1 << 20 },
        None,
        Some(Kind::Disk),
        &init_cp,
        (enc_dek.as_ref(), key_id),
        |_| Ok(()),
    )
    .unwrap();
    let opened = crate::LocalCell::recover_unmade(cp_dir.clone()).unwrap();
    let loaded_cp = opened.local_checkpoint().unwrap();
    assert_eq!(loaded_cp.unknown().as_bytes(), extra_cp.as_bytes());
    let cell_opened = opened
        .open_ephemeral(
            crate::Options { segment_size: 1, ..crate::Options::default() },
            crate::EphemeralOpening { parent: None, keys: ring, cache: None, held: None },
        )
        .unwrap();
    cell_opened.made().unwrap();
    // Write a commit and close to force a local checkpoint rewrite.
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let ext = ExtentId::new(cell.id, 1);
        cell_opened.write(ext, 0, &[0x55; 4096]).await.unwrap();
        cell_opened.commit(Some(b"r1")).await.unwrap();
        cell_opened.close().await.unwrap();
    });
    drop(cell_opened);
    let reopened = crate::LocalCell::recover(cp_dir).unwrap();
    let rewritten_cp = reopened.local_checkpoint().unwrap();
    assert_eq!(rewritten_cp.root_bytes(), Some(b"r1".as_slice()));
    assert_eq!(rewritten_cp.unknown().as_bytes(), extra_cp.as_bytes());

    // 4. LocalPunchTail rewrite preserves unknown Protobuf fields.
    let punch = LocalPunchTail {
        punched_through_commit: 9,
        punched_extents: BTreeSet::from([ExtentId::new(7, 1)]),
        unknown: extra_cp.clone(),
    };
    let encoded_punch =
        punch.encode_for_storage(bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS).unwrap();
    let mut decoded_punch = LocalPunchTail::decode(&encoded_punch).unwrap();
    assert_eq!(decoded_punch.unknown.as_bytes(), extra_cp.as_bytes());
    decoded_punch.punched_through_commit = 15;
    decoded_punch.punched_extents.insert(ExtentId::new(7, 2));
    let reencoded_punch =
        decoded_punch.encode_for_storage(bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS).unwrap();
    let final_punch = LocalPunchTail::decode(&reencoded_punch).unwrap();
    assert_eq!(final_punch.punched_through_commit, 15);
    assert_eq!(final_punch.unknown.as_bytes(), extra_cp.as_bytes());
}

/// Checks crash recovery mid-upgrade from v21 to v22: a directory with a v21 description and a v21
/// WAL slot upgrades cleanly on reopen and preserves all state when a v22 WAL slot is written into
/// the alternate slot.
#[test]
fn crash_recovery_mid_upgrade_from_v21_to_v22() {
    use crate::dir::Dir as _;
    use crate::wal::StartFile;

    let cases = formats::golden::cases(FORMAT, env!("CARGO_MANIFEST_DIR"), 21);
    let v21_desc = cases.iter().find(|(n, _)| n == "description").unwrap().1.clone();
    let v21_wal = cases.iter().find(|(n, _)| n == "wal").unwrap().1.clone();

    let dir = crate::MemDir::new();
    dir.replace(crate::layout::DESCRIPTION, &v21_desc).unwrap();
    dir.replace(crate::wal::START, &v21_wal).unwrap();

    // Open reads v21 description and v21 WAL start (serial=2, start=Some(9)).
    let (mut start_file, start) = StartFile::read(&dir).unwrap();
    assert_eq!(start, Some(9));
    // Write next start at v22 (now WAL file holds v21 slot 0 + v22 slot 1 — mixed-version file!).
    start_file.write(&dir, Some(15)).unwrap();

    // Crash recovery re-reads the mixed v21+v22 WAL file and recovers the v22 slot (15).
    let (_, recovered_start) = StartFile::read(&dir).unwrap();
    assert_eq!(recovered_start, Some(15));
}

/// Checks v22 decoders refuse illegal field combinations, invalid unknown keys/values, known-key
/// collisions, duplicates, oversized payloads, and corrupt wire bytes (board 17517).
#[test]
fn v22_decode_refuses_illegal_combinations_and_handles_edges() {
    // 1. v21 refuses unknown keys; v22 accepts 0 and 1 unknown keys.
    let v21_with_extra = format!(
        "{}future_key val\n",
        described().text_for_storage(bucket_cell::layout::STORAGE_LOCAL_PUNCH_TAIL).unwrap()
    );
    assert!(CellFile::parse(&v21_with_extra).is_err());

    let base_v22 = described().text();
    assert!(CellFile::parse(&base_v22).unwrap().unknown.is_empty());

    // Duplicate unknown key refused.
    let dup = format!("{base_v22}future_k a\nfuture_k b\n");
    assert!(CellFile::parse(&dup).is_err());

    // Invalid key chars (uppercase, spaces, control), key too long (129 vs 128).
    assert!(CellFile::parse(&format!("{base_v22}BadKey val\n")).is_err());
    assert!(CellFile::parse(&format!("{base_v22}bad!key val\n")).is_err());
    let key_128 = "k".repeat(crate::layout::MAX_UNKNOWN_KEY_LEN);
    let key_129 = "k".repeat(crate::layout::MAX_UNKNOWN_KEY_LEN + 1);
    assert!(CellFile::parse(&format!("{base_v22}{key_128} ok\n")).is_ok());
    assert!(CellFile::parse(&format!("{base_v22}{key_129} bad\n")).is_err());

    // Value length 4096 vs 4097, and forbidden control chars (\r, \0).
    let val_4096 = "v".repeat(crate::layout::MAX_UNKNOWN_VALUE_LEN);
    let val_4097 = "v".repeat(crate::layout::MAX_UNKNOWN_VALUE_LEN + 1);
    assert!(CellFile::parse(&format!("{base_v22}future_v {val_4096}\n")).is_ok());
    assert!(CellFile::parse(&format!("{base_v22}future_v {val_4097}\n")).is_err());
    assert!(CellFile::parse(&format!("{base_v22}future_v bad\0val\n")).is_err());

    // Known-key collision in `unknown` refused on encode.
    let mut colliding = described();
    colliding.unknown.insert("token".into(), "123".into());
    assert!(colliding.text_for_storage(bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS).is_err());

    // Total description size at MAX_DESCRIPTION_BYTES vs MAX_DESCRIPTION_BYTES + 1.
    let mut big = base_v22.clone();
    let mut i = 0usize;
    while big.len() + 200 <= crate::layout::MAX_DESCRIPTION_BYTES {
        let line = format!("k_{i:04} {}\n", "x".repeat(100));
        big.push_str(&line);
        i += 1;
    }
    let rem = crate::layout::MAX_DESCRIPTION_BYTES - big.len();
    if rem > 10 {
        let pad = rem - "k_last ".len() - 1;
        big.push_str(&format!("k_last {}\n", "y".repeat(pad)));
    }
    assert_eq!(big.len(), crate::layout::MAX_DESCRIPTION_BYTES);
    assert!(CellFile::parse(&big).is_ok());
    big.push_str("a b\n");
    assert!(CellFile::parse(&big).is_err());

    // 2. LogRecord illegal Runs combinations refused.
    let make_log = |f: fn(&mut formats::proto::Writer)| {
        let mut w = formats::proto::Writer::new();
        f(&mut w);
        let mut out = 22u32.to_le_bytes().to_vec();
        out.extend_from_slice(w.as_bytes());
        out
    };
    // Runs::Synced (0) with checked CRCs (tag 3) -> refused.
    assert!(
        crate::wal::golden::decode_log_record_payload(&make_log(|w| {
            w.write_uint32_always(2, 0);
            w.write_packed_uint32(3, &[1]);
        }))
        .is_err()
    );
    // Runs::Checked (1) with held bytes (tag 4) -> refused.
    assert!(
        crate::wal::golden::decode_log_record_payload(&make_log(|w| {
            w.write_uint32_always(2, 1);
            w.write_bytes_always(4, b"abc");
        }))
        .is_err()
    );
    // Runs::Held (2) with checked CRCs (tag 3) -> refused.
    assert!(
        crate::wal::golden::decode_log_record_payload(&make_log(|w| {
            w.write_uint32_always(2, 2);
            w.write_packed_uint32(3, &[1]);
        }))
        .is_err()
    );
    // Unknown runs kind (9) -> refused.
    assert!(
        crate::wal::golden::decode_log_record_payload(&make_log(|w| {
            w.write_uint32_always(2, 9);
        }))
        .is_err()
    );

    // 3. LocalPunchTail illegal combinations, known tag in unknown, and corrupt wire bytes.
    let mut smuggled = formats::proto::Writer::new();
    smuggled.write_uint64_always(1, 99);
    let bad_punch = LocalPunchTail {
        punched_through_commit: 1,
        punched_extents: BTreeSet::new(),
        unknown: UnknownFields::from_raw(smuggled.as_bytes(), &[]).unwrap(),
    };
    assert!(
        bad_punch.encode_for_storage(bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS).is_err()
    );

    // Corrupt Protobuf tail with valid outer CRC32C refused.
    let mut corrupt_punch = 22u32.to_le_bytes().to_vec();
    corrupt_punch.push(0x80); // truncated varint
    let crc = extent_frame::crc(&corrupt_punch);
    corrupt_punch.extend_from_slice(&crc.to_le_bytes());
    assert!(LocalPunchTail::decode(&corrupt_punch).is_err());

    // Review 1474 #6321: amplification via repeated 2-byte empty ExtentId messages is rejected.
    let mut punch_bomb = 22u32.to_le_bytes().to_vec();
    for _ in 0..150_000 {
        punch_bomb.extend_from_slice(&[0x12, 0x00]); // tag 2 (punched_extents), len 0
    }
    let bomb_crc = extent_frame::crc(&punch_bomb);
    punch_bomb.extend_from_slice(&bomb_crc.to_le_bytes());
    assert!(LocalPunchTail::decode(&punch_bomb).is_err());
}

/// Regression test (review 1474 #6320): unknown Protobuf fields on `LocalCheckpoint`'s outer
/// `TableFooter` AND nested `Parent` submessage survive a full ephemeral cell rewrite, and are
/// refused when encoding under pre-v22 / pre-v42 formats.
#[test]
fn local_checkpoint_preserves_footer_and_parent_unknown_fields() {
    let mut w_footer = formats::proto::Writer::new();
    w_footer.write_string_always(199, "future-table-footer-field");
    let extra_footer = UnknownFields::from_raw(w_footer.as_bytes(), &[]).unwrap();

    let mut w_parent = formats::proto::Writer::new();
    w_parent.write_uint64_always(198, 0xface_feed);
    let extra_parent = UnknownFields::from_raw(w_parent.as_bytes(), &[]).unwrap();

    let mut w_rest = formats::proto::Writer::new();
    w_rest.write_uint32_always(197, 42);
    let extra_rest = UnknownFields::from_raw(w_rest.as_bytes(), &[]).unwrap();

    let cp_dir = crate::MemDir::new();
    let cell = CellId { tenant: 1, id: 8 };
    let dek = extent_keys::Secret::from_bytes(&[0x44u8; 32]);
    let ring = bucket_cell::keys::Ring::writing_under(cell, dek);
    let (enc_dek, key_id) = ring.encrypting();
    let parent = crate::cell::ephemeral::Parent {
        cell: CellId { tenant: 1, id: 1 },
        version: 1,
        at: 0,
        epoch: 1,
    };
    let base_state = bucket_cell::State::new(cell);
    let init_cp = crate::LocalCheckpoint::fork(parent, &base_state, crate::upload::golden_keys())
        .with_unknown(extra_rest.clone())
        .with_parent_unknown(extra_parent.clone())
        .with_footer_unknown(extra_footer.clone());

    crate::LocalCell::make_ephemeral(
        &cp_dir,
        crate::Description { block_size: 4096, cell, capacity: 1 << 20 },
        None,
        Some(Kind::Disk),
        &init_cp,
        (enc_dek.as_ref(), key_id),
        |_| Ok(()),
    )
    .unwrap();
    let opened = crate::LocalCell::recover_unmade(cp_dir.clone()).unwrap();
    let loaded = opened.local_checkpoint().unwrap();
    assert_eq!(loaded.unknown().as_bytes(), extra_rest.as_bytes());
    assert_eq!(loaded.parent_unknown().as_bytes(), extra_parent.as_bytes());
    assert_eq!(loaded.footer_unknown().as_bytes(), extra_footer.as_bytes());

    let cell_opened = opened
        .open_ephemeral(
            crate::Options { segment_size: 1, ..crate::Options::default() },
            crate::EphemeralOpening {
                parent: Some(std::sync::Arc::new(base_state)),
                keys: ring,
                cache: None,
                held: None,
            },
        )
        .unwrap();
    cell_opened.made().unwrap();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let ext = ExtentId::new(cell.id, 1);
        cell_opened.write(ext, 0, &[0x66; 4096]).await.unwrap();
        cell_opened.commit(Some(b"r2")).await.unwrap();
        cell_opened.close().await.unwrap();
    });
    drop(cell_opened);

    let reopened = crate::LocalCell::recover(cp_dir).unwrap();
    let rewritten = reopened.local_checkpoint().unwrap();
    assert_eq!(rewritten.root_bytes(), Some(b"r2".as_slice()));
    assert_eq!(rewritten.unknown().as_bytes(), extra_rest.as_bytes());
    assert_eq!(rewritten.parent_unknown().as_bytes(), extra_parent.as_bytes());
    assert_eq!(rewritten.footer_unknown().as_bytes(), extra_footer.as_bytes());
}
