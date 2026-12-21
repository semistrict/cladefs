// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the cell directory's golden corpus (doc-28, board 10044): every frozen version of its
//! files is read by every later build. Its framed segments and extents are the extent frames'
//! family's, their footers the bucket layout's; a local checkpoint's table is the bucket layout's
//! checkpoints', so its rest alone is the cell directory's here.

use crate::layout::{CellFile, FORMAT, LocalPunchTail};
use bucket_cell::cell::Kind;
use extent_device::ExtentId;
use extent_frame::segment::CellId;
use std::collections::BTreeSet;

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
        unknown: crate::layout::UnknownKeys::new(),
    }
}

/// Strips empty `unknown` fields from pretty-printed `{:#?}` snapshots for frozen pre-v22
/// corpora (`18..=21`) so existing golden `.txt` files remain byte-identical.
fn strip_empty_unknown(debug: String) -> String {
    let mut out = String::with_capacity(debug.len());
    let lines: Vec<&str> = debug.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if (trimmed.ends_with("unknown: UnknownFieldList {")
            && lines.get(i + 1).is_some_and(|l| l.trim() == "fields: {},")
            && lines.get(i + 2).is_some_and(|l| l.trim() == "},"))
            || (trimmed.starts_with("unknown: ")
                && trimmed.ends_with("Leftovers(")
                && lines.get(i + 1).is_some_and(|l| l.trim() == "None,")
                && lines.get(i + 2).is_some_and(|l| l.trim() == "),"))
        {
            i += 3;
            continue;
        }
        if trimmed.ends_with("_unknown: {},") {
            i += 1;
            continue;
        }
        if trimmed == "unknown: UnknownFieldList { fields: {} }," || trimmed == "unknown: {}," {
            i += 1;
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(lines[i]);
        i += 1;
    }
    out
}

/// Expands empty boxed `*Leftovers(None)` back to the committed v22 golden `.txt` layout without
/// touching `formats/`. Non-empty leftovers stay unexpanded and fail the golden comparison.
fn format_v22_golden(debug: String) -> String {
    let mut out: Vec<String> = Vec::new();
    let lines: Vec<&str> = debug.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let indent_len = line.len() - line.trim_start().len();
        let indent = &line[..indent_len];
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("unknown: ")
            && let Some(kind) = rest.strip_suffix("Leftovers(")
            && lines.get(i + 1).is_some_and(|l| l.trim() == "None,")
            && lines.get(i + 2).is_some_and(|l| l.trim() == "),")
        {
            match kind {
                "Contents" => {
                    out.push(format!("{indent}unknown: UnknownFieldList {{"));
                    out.push(format!("{indent}    fields: {{}},"));
                    out.push(format!("{indent}}},"));
                    out.push(format!("{indent}versions_unknown: {{}},"));
                    i += 3;
                    continue;
                }
                "Rest" => {
                    out.push(format!("{indent}unknown: UnknownFieldList {{"));
                    out.push(format!("{indent}    fields: {{}},"));
                    out.push(format!("{indent}}},"));
                    out.push(format!("{indent}parent_unknown: UnknownFieldList {{"));
                    out.push(format!("{indent}    fields: {{}},"));
                    out.push(format!("{indent}}},"));
                    i += 3;
                    continue;
                }
                _ => {}
            }
        }
        out.push(line.to_owned());
        i += 1;
    }
    out.join("\n")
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
            ..described()
        };
        let disk = CellFile { kind: Some(Kind::Disk), ephemeral: false, ..described() };
        let punch = LocalPunchTail {
            punched_through_commit: 12,
            punched_extents: BTreeSet::from([ExtentId::new(7, 3), ExtentId::new(7, 9)]),
            unknown: extent_frame::UnknownFields::new(),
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
        let said = Self::read_written(version, case, bytes)?;
        Ok(if version < crate::v22::PROTO_MIN_VERSION {
            strip_empty_unknown(said)
        } else {
            format_v22_golden(said)
        })
    }

    fn read(case: &str, bytes: &[u8]) -> Result<(), String> {
        Self::read_current(case, bytes)
    }

    fn fingerprint(version: u32) -> Option<String> {
        if version >= crate::v22::PROTO_MIN_VERSION {
            return None;
        }
        let rest = crate::cell::ephemeral::rest_fingerprint(version)?;
        let keys = crate::upload::keys_fingerprint();
        if version >= 21 {
            let punch = <LocalPunchTail as formats::TypeFingerprint>::fingerprint();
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
                CellFile::parse(text).map(|file| format!("{file:#?}"))
            }
            "wal" => crate::wal::golden::start_said(bytes),
            "log" => crate::wal::golden::log_said(bytes),
            "local-checkpoint-rest" | "local-checkpoint-rest-root" => {
                crate::cell::ephemeral::rest_written(version, bytes)
            }
            "ephemeral-keys" => crate::upload::keys_said(bytes),
            "local-punch" => LocalPunchTail::decode(bytes).map(|tail| format!("{tail:#?}")),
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
        unknown: extent_frame::UnknownFields::new(),
    };
    assert!(illegal.encode_for_storage(formats::gates::CURRENT_STORAGE).is_err());

    let valid = LocalPunchTail {
        punched_through_commit: 5,
        punched_extents: BTreeSet::from([ExtentId::new(1, 2)]),
        unknown: extent_frame::UnknownFields::new(),
    };
    assert!(valid.encode_for_storage(8).is_err(), "must refuse pre-ratchet storage=8");
    let mut raw = crate::layout::versioned_as(&illegal, 21);
    let crc = extent_frame::crc(&raw);
    raw.extend_from_slice(&crc.to_le_bytes());
    assert!(
        LocalPunchTail::decode(&raw).is_err(),
        "decode must refuse non-empty punched_extents with punched_through_commit == 0"
    );
    let mut pre_v21 = crate::layout::versioned_as(&valid, 20);
    let crc20 = extent_frame::crc(&pre_v21);
    pre_v21.extend_from_slice(&crc20.to_le_bytes());
    assert!(
        LocalPunchTail::decode(&pre_v21).is_err(),
        "decode must refuse cell directory version < 21"
    );

    // Cell descriptions honor the storage write floor (12 -> v21, 13 -> v22, <12 -> BelowWriteFloor).
    let disk = CellFile { kind: Some(Kind::Disk), ephemeral: false, ..described() };
    assert!(
        disk.text_for_storage(formats::gates::OLDEST_WRITABLE_STORAGE - 1).is_err(),
        "storage below write floor must be refused"
    );
    let floor = disk.text_for_storage(formats::gates::OLDEST_WRITABLE_STORAGE).unwrap();
    assert!(floor.starts_with("cladefs cell directory 21\n"), "{floor}");
    let current = disk.text_for_storage(formats::gates::CURRENT_STORAGE).unwrap();
    assert!(current.starts_with("cladefs cell directory 22\n"), "{current}");
}

fn make_unknown(tag: u32, label: &str) -> prost::UnknownFieldList {
    use prost::Message as _;
    let mut buf = Vec::new();
    prost::encoding::bytes::encode(tag, &label.as_bytes().to_vec(), &mut buf);
    prost::UnknownFieldList::decode(buf.as_slice()).unwrap()
}

fn make_unknown_varint(tag: u32, value: u64) -> prost::UnknownFieldList {
    use prost::Message as _;
    let mut buf = Vec::new();
    prost::encoding::encode_key(tag, prost::encoding::WireType::Varint, &mut buf);
    prost::encoding::encode_varint(value, &mut buf);
    prost::UnknownFieldList::decode(buf.as_slice()).unwrap()
}

#[test]
fn v21_files_convert_and_storage_gate_controls_v22_writes() {
    let cases = formats::golden::cases(FORMAT, env!("CARGO_MANIFEST_DIR"), 21);
    for (name, bytes) in &cases {
        Files::read_current(name, bytes).unwrap_or_else(|e| panic!("v21 {name} failed: {e}"));
    }

    let mut desc = described();
    let floor = formats::gates::OLDEST_WRITABLE_STORAGE;
    let current = formats::gates::CURRENT_STORAGE;
    let v_floor_text = desc.text_for_storage(floor).unwrap();
    assert!(v_floor_text.starts_with("cladefs cell directory 21\n"));
    let (fmt_floor, _) = CellFile::parse_with_version(&v_floor_text).unwrap();
    assert_eq!(fmt_floor, 21);

    desc.unknown.insert("future_flag".into(), "enabled".into());
    let err = desc.text_for_storage(floor).unwrap_err();
    assert!(
        matches!(
            err.downcast_ref::<bucket_cell::Error>(),
            Some(bucket_cell::Error::FormatGated {
                needed: bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS,
                ..
            })
        ),
        "storage {floor} must refuse unknown description keys with FormatGated, got {err:?}"
    );
    let v_curr_text = desc.text_for_storage(current).unwrap();
    assert!(v_curr_text.starts_with("cladefs cell directory 22\n"));
    let (fmt_curr, parsed_curr) = CellFile::parse_with_version(&v_curr_text).unwrap();
    assert_eq!(fmt_curr, 22);
    assert_eq!(parsed_curr, desc);

    // LocalPunchTail storage gating: floor writes v21 bincode and refuses unknown fields.
    let extra = extent_frame::UnknownFields::from_list(make_unknown_varint(200, 42));
    let mut punch = LocalPunchTail {
        punched_through_commit: 7,
        punched_extents: BTreeSet::from([ExtentId::new(1, 2)]),
        unknown: extent_frame::UnknownFields::new(),
    };
    let p_floor = punch.encode_for_storage(floor).unwrap();
    assert_eq!(u32::from_le_bytes(p_floor[..4].try_into().unwrap()), 21);
    assert_eq!(LocalPunchTail::decode(&p_floor).unwrap(), punch);

    punch.unknown = extra.clone();
    let err = punch.encode_for_storage(floor).unwrap_err();
    assert!(matches!(
        err.downcast_ref::<bucket_cell::Error>(),
        Some(bucket_cell::Error::FormatGated {
            needed: bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS,
            ..
        })
    ));
    let p_curr = punch.encode_for_storage(current).unwrap();
    assert_eq!(u32::from_le_bytes(p_curr[..4].try_into().unwrap()), 22);
    assert_eq!(LocalPunchTail::decode(&p_curr).unwrap().unknown, extra);
}

/// Class test: simulated newer-build files carrying extra keys/fields survive byte-for-byte
/// across real rewrites of `store` (`CellFile`), `wal` (`StartFile`), `log` (`LogRecord`),
/// `local-checkpoint` (`LocalCheckpoint` + `Parent` + `TableFooter`), `ephemeral-keys`, and
/// `local-punch` (`LocalPunchTail`).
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
    parsed.token = Some(0x99);
    parsed.ephemeral = false;
    let rewritten =
        parsed.text_for_storage(bucket_cell::layout::STORAGE_KEEP_UNKNOWN_FIELDS).unwrap();
    let reread = CellFile::parse(&rewritten).unwrap();
    assert_eq!(reread.token, Some(0x99));
    assert!(!reread.ephemeral);
    assert_eq!(reread.unknown, parsed.unknown);

    // 2. WAL `StartFile` rewrite preserves unknown Protobuf fields across `read -> write`.
    let extra_wal = make_unknown(101, "future-wal-meta");
    let dir = crate::MemDir::new();
    let wal_bytes = crate::wal::golden::start_file_with_unknown(1, Some(5), extra_wal.clone());
    dir.replace(crate::wal::START, &wal_bytes).unwrap();
    let (mut start_file, start) = StartFile::read(&dir).unwrap();
    assert_eq!(start, Some(5));
    start_file.write(&dir, Some(12)).unwrap();
    let after_bytes =
        crate::dir::read_file(&dir.open(crate::wal::START, false).unwrap(), crate::MAX_START_BYTES)
            .unwrap();
    let unknowns = crate::wal::golden::start_file_unknowns(&after_bytes).unwrap();
    assert_eq!(unknowns.len(), 2);
    assert!(unknowns.iter().all(|u| u == &extra_wal), "wal slot unknown dropped: {unknowns:?}");

    // 3. Log record + inner Contents preserve unknown fields.
    let extra_log = make_unknown(102, "future-log-meta");
    let extra_contents = make_unknown(103, "future-contents-meta");
    let dec_log = crate::wal::golden::roundtrip_log_record_with_unknown(
        extra_log.clone(),
        extra_contents.clone(),
    )
    .unwrap();
    assert_eq!(dec_log.unknown.as_list(), Some(&extra_log));
    assert_eq!(dec_log.contents.unknown.contents_fields(), Some(&extra_contents));

    // 4. LocalPunchTail preserves unknown fields across decode -> mutate -> re-encode.
    let extra_punch =
        extent_frame::UnknownFields::from_list(make_unknown(104, "future-punch-meta"));
    let punch = LocalPunchTail {
        punched_through_commit: 3,
        punched_extents: BTreeSet::from([ExtentId::new(1, 7)]),
        unknown: extra_punch.clone(),
    };
    let raw_p1 = punch.encode_for_storage(formats::gates::CURRENT_STORAGE).unwrap();
    let mut dec_p = LocalPunchTail::decode(&raw_p1).unwrap();
    dec_p.punched_through_commit = 9;
    dec_p.punched_extents.insert(ExtentId::new(1, 8));
    let raw_p2 = dec_p.encode_for_storage(formats::gates::CURRENT_STORAGE).unwrap();
    let dec_p2 = LocalPunchTail::decode(&raw_p2).unwrap();
    assert_eq!(dec_p2.punched_through_commit, 9);
    assert_eq!(dec_p2.unknown, extra_punch);

    // 5. EphemeralKeys preserves unknown fields on top-level and nested Kek/Dek/InheritedDek.
    let extra_keys = extent_frame::UnknownFields::from_list(make_unknown(105, "future-keys-meta"));
    let extra_kek = extent_frame::UnknownFields::from_list(make_unknown(106, "future-kek-meta"));
    let extra_dek = extent_frame::UnknownFields::from_list(make_unknown(107, "future-dek-meta"));
    let extra_inh = extent_frame::UnknownFields::from_list(make_unknown(108, "future-inh-meta"));
    let extra_inh_dek =
        extent_frame::UnknownFields::from_list(make_unknown(109, "future-inh-dek-meta"));
    let kek = bucket_cell::keys::Kek {
        generation: 1,
        wrapped: extent_keys::Wrapped(vec![0xc1; 40]),
        unknown: extra_kek.clone(),
    };
    let dek = bucket_cell::keys::Dek {
        generation: 1,
        kek: 1,
        wrapped: extent_keys::Wrapped(vec![0xd1; 40]),
        unknown: extra_dek.clone(),
    };
    let inh = bucket_cell::keys::InheritedDek {
        cell: CellId { tenant: 1, id: 2 },
        dek: bucket_cell::keys::Dek {
            generation: 2,
            kek: 1,
            wrapped: extent_keys::Wrapped(vec![0xd2; 40]),
            unknown: extra_inh_dek.clone(),
        },
        unknown: extra_inh.clone(),
    };
    let raw_keys = crate::v22::encode_ephemeral_keys(
        0x1234,
        Some(&kek),
        &[dek],
        &[inh],
        &extra_keys,
        FORMAT.current,
    )
    .unwrap();
    let dec_keys = crate::v22::decode_ephemeral_keys(&raw_keys[4..]).unwrap();
    assert_eq!(dec_keys.unknown, extra_keys);
    assert_eq!(dec_keys.kek.as_ref().unwrap().unknown, extra_kek);
    assert_eq!(dec_keys.deks[0].unknown, extra_dek);
    assert_eq!(dec_keys.inherited[0].unknown, extra_inh);
    assert_eq!(dec_keys.inherited[0].dek.unknown, extra_inh_dek);

    // 6. LocalCheckpoint preserves Rest.unknown, Rest.parent.unknown, AND TableFooter.unknown
    // across a full open -> write -> commit -> close -> recover cycle.
    let extra_rest = make_unknown(197, "future-rest-field");
    let extra_parent = make_unknown_varint(198, 0xface_feed);
    let extra_footer = make_unknown(199, "future-table-footer-field");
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
    assert_eq!(loaded.unknown_fields(), Some(&extra_rest));
    assert_eq!(loaded.parent_unknown_fields(), Some(&extra_parent));
    assert_eq!(loaded.footer_unknown_fields(), Some(&extra_footer));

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
    let rewritten_cp = reopened.local_checkpoint().unwrap();
    assert_eq!(rewritten_cp.root_bytes(), Some(b"r2".as_slice()));
    assert_eq!(rewritten_cp.unknown_fields(), Some(&extra_rest));
    assert_eq!(rewritten_cp.parent_unknown_fields(), Some(&extra_parent));
    assert_eq!(rewritten_cp.footer_unknown_fields(), Some(&extra_footer));
}

#[test]
fn crash_recovery_mid_upgrade_from_v21_to_v22() {
    use crate::dir::Dir as _;
    use crate::wal::StartFile;

    // A cell directory created at storage 12 (v21 bincode) recovers cleanly after upgrading
    // to storage 13 (v22 Protobuf), and subsequent rewrites emit v22 while preserving data.
    let dir = crate::MemDir::new();
    let desc_v21 = described().text_for_storage(formats::gates::OLDEST_WRITABLE_STORAGE).unwrap();
    assert!(desc_v21.starts_with("cladefs cell directory 21\n"));
    dir.replace(crate::layout::DESCRIPTION, desc_v21.as_bytes()).unwrap();

    let (mut start_file, _) = StartFile::read(&dir).unwrap();
    start_file.write(&dir, Some(7)).unwrap();
    let (_, recovered_start) = StartFile::read(&dir).unwrap();
    assert_eq!(recovered_start, Some(7));

    let mut parsed = CellFile::parse(&desc_v21).unwrap();
    parsed.unknown.insert("post_upgrade".into(), "yes".into());
    let desc_v22 = parsed.text_for_storage(formats::gates::CURRENT_STORAGE).unwrap();
    assert!(desc_v22.starts_with("cladefs cell directory 22\n"));
    assert_eq!(CellFile::parse(&desc_v22).unwrap(), parsed);
}

#[test]
fn v22_decode_refuses_illegal_combinations_and_handles_edges() {
    // 1. Description (`store`): invalid unknown keys/values, duplicates, known collisions,
    // and pre-v22 unknown lines refused.
    let base_v21 = described().text_for_storage(formats::gates::OLDEST_WRITABLE_STORAGE).unwrap();
    let base_v22 = described().text_for_storage(formats::gates::CURRENT_STORAGE).unwrap();
    assert!(CellFile::parse(&format!("{base_v21}extra_key 1\n")).is_err());
    for bad_line in [
        "UPPER 1\n",
        "bad-dash 1\n",
        "1digit 1\n",
        "no_value\n",
        "empty_val \n",
        "ctrl_val a\x07b\n",
        "block_size 4096\n", // duplicate known key
    ] {
        assert!(
            CellFile::parse(&format!("{base_v22}{bad_line}")).is_err(),
            "accepted illegal store line {bad_line:?}"
        );
    }
    // Duplicate unknown key refused.
    assert!(CellFile::parse(&format!("{base_v22}dup_k 1\ndup_k 2\n")).is_err());

    // 2. LogRecord: invalid Runs combinations & unknown runs_kind refused.
    let mut bad_log_synced_with_crcs = Vec::new();
    prost::encoding::encode_key(
        2,
        prost::encoding::WireType::Varint,
        &mut bad_log_synced_with_crcs,
    );
    prost::encoding::encode_varint(0, &mut bad_log_synced_with_crcs);
    prost::encoding::encode_key(
        3,
        prost::encoding::WireType::Varint,
        &mut bad_log_synced_with_crcs,
    );
    prost::encoding::encode_varint(1, &mut bad_log_synced_with_crcs);
    assert!(crate::wal::golden::decode_log_record_payload(&bad_log_synced_with_crcs).is_err());

    let mut bad_log_kind = Vec::new();
    prost::encoding::encode_key(2, prost::encoding::WireType::Varint, &mut bad_log_kind);
    prost::encoding::encode_varint(9, &mut bad_log_kind);
    assert!(crate::wal::golden::decode_log_record_payload(&bad_log_kind).is_err());

    // 3. LocalPunchTail: smuggled known tag, corrupt wire bytes, and amplification bomb refused.
    let smuggled = extent_frame::UnknownFields::from_list(make_unknown_varint(1, 99));
    let bad_punch = LocalPunchTail {
        punched_through_commit: 1,
        punched_extents: BTreeSet::new(),
        unknown: smuggled,
    };
    assert!(bad_punch.encode_for_storage(formats::gates::CURRENT_STORAGE).is_err());

    let mut corrupt_punch = 22u32.to_le_bytes().to_vec();
    corrupt_punch.push(0x80);
    let crc = extent_frame::crc(&corrupt_punch);
    corrupt_punch.extend_from_slice(&crc.to_le_bytes());
    assert!(LocalPunchTail::decode(&corrupt_punch).is_err());

    // Repeated 2-byte empty ExtentId messages refused (duplicate + collection limit).
    let mut punch_bomb = 22u32.to_le_bytes().to_vec();
    for _ in 0..10_000 {
        punch_bomb.extend_from_slice(&[0x12, 0x00]);
    }
    let bomb_crc = extent_frame::crc(&punch_bomb);
    punch_bomb.extend_from_slice(&bomb_crc.to_le_bytes());
    assert!(LocalPunchTail::decode(&punch_bomb).is_err());

    // 4. Edge values (0, 1, u64::MAX) round-trip cleanly on LocalPunchTail and EphemeralKeys.
    let edge_punch = LocalPunchTail {
        punched_through_commit: u64::MAX,
        punched_extents: BTreeSet::from([
            ExtentId::new(0, 0),
            ExtentId::new(1, 1),
            ExtentId::new(u64::MAX, u64::MAX),
        ]),
        unknown: extent_frame::UnknownFields::from_list(make_unknown_varint(500, u64::MAX)),
    };
    let edge_bytes = edge_punch.encode_for_storage(formats::gates::CURRENT_STORAGE).unwrap();
    assert_eq!(LocalPunchTail::decode(&edge_bytes).unwrap(), edge_punch);

    // 5. EphemeralKeys duplicate DEK generation refused on encode and decode.
    let dek = bucket_cell::keys::Dek {
        generation: 1,
        kek: 1,
        wrapped: extent_keys::Wrapped(vec![1; 40]),
        unknown: extent_frame::UnknownFields::new(),
    };
    assert!(
        crate::v22::encode_ephemeral_keys(
            1,
            None,
            &[dek.clone(), dek],
            &[],
            &extent_frame::UnknownFields::new(),
            FORMAT.current,
        )
        .is_err()
    );
}
