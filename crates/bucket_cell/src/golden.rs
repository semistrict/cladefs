// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the bucket layout's golden corpus (doc-28, board 10038): every frozen version of every
//! bucket object kind and the key grammar is read by every later build. Framed envelopes are tested
//! in `formats/extent-frame/`; here each object's versioned payload (and the key grammar) is pinned
//! alongside `formats::TypeFingerprint` of every serde type.

use crate::cell::Kind as CellKind;
use crate::checkpoint;
use crate::evidence::{self, Unit};
use crate::identity::{self, Details, Entry, Identity, Registry};
use crate::keys::{Dek, InheritedDek, Kek};
use crate::layout::{
    self, ActiveWal, CellId, Contents, Continued, EpochState, FORMAT, FastWal, Footer, Fsync, Head,
    Keys as _, Kind, Location, Mirror, NewVersion, Origin, Paths, Record, Reference, Retired,
    Version,
};
use crate::objectid::BlockTaker;
use crate::passed::{CollectorLease, Passed, Sum, Usage};
use crate::record::Made;
use crate::recovery::{Begun, State};
use extent_device::ExtentId;
use extent_frame::spent::Spent;
use extent_frame::table::{self, Appendix, Block, TableFooter};
use extent_keys::Wrapped;
use formats::TypeFingerprint;
use formats::golden::Family as _;
use std::collections::BTreeMap;

const CELL: CellId = CellId { tenant: 0x2f, id: (3 << 48) | 7 };
const PARENT: CellId = CellId { tenant: 0x2f, id: (1 << 48) | 5 };
const CHILD: CellId = CellId { tenant: 0x3a, id: (2 << 48) | 9 };
/// Deterministic RFC 9562 UUIDv7 pinned in `formats/bucket-layout/40/`.
const GOLDEN_WAL_UUID: [u8; 16] = [
    0x01, 0x95, 0xa3, 0xb2, 0xc4, 0xd5, 0x7a, 0xbc, 0x91, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef,
];

#[test]
fn every_frozen_version_is_read() {
    formats::golden::check::<BucketLayout>(env!("CARGO_MANIFEST_DIR"));
}

/// Checks every versioned bucket object kind refuses versions outside [`FORMAT`] and trailing bytes
/// (doc-28, board 10038).
#[test]
fn every_object_kind_refuses_other_versions_and_trailing_bytes() {
    for (name, bytes) in BucketLayout::write() {
        if name == "keys" || name == "evidence-units" {
            continue;
        }
        // Trailing byte refused.
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(
            BucketLayout::read_as(name, &trailing, None).is_err(),
            "{name}: trailing byte was accepted"
        );
        // Older and newer versions refused before decoding the rest. Unchanged immutable framed
        // data footers stay readable from `DATA_FOOTER_FORMAT.oldest` (31) so metadata-only
        // migrations need no data copy; all metadata objects require `FORMAT.oldest` (39).
        let oldest = match name {
            "segment-footer"
            | "checkpoint-footer"
            | "checkpoint-appendix"
            | "own-extent-footer"
            | "evidence-footer" => crate::layout::DATA_FOOTER_FORMAT.oldest,
            _ => FORMAT.oldest,
        };
        for wrong in [oldest - 1, FORMAT.current + 1] {
            let mut changed = bytes.clone();
            changed[..4].copy_from_slice(&wrong.to_le_bytes());
            let err = BucketLayout::read_as(name, &changed, None)
                .expect_err(&format!("{name}: version {wrong} was accepted"));
            assert!(
                err.contains(&format!("bucket layout version {wrong}")),
                "{name}: unexpected refusal for version {wrong}: {err}"
            );
        }
    }
}

struct BucketLayout;

fn head_root() -> Head {
    Head {
        format: FORMAT.current,
        owner: 0x1234_5678,
        made: Made::Root,
        kind: Some(CellKind::RemovedFxfs),
        keks: vec![Kek { generation: 1, wrapped: Wrapped(vec![1, 2, 3, 4]) }],
        shredded: false,
        deks: vec![Dek { generation: 1, kek: 1, wrapped: Wrapped(vec![5, 6, 7, 8]) }],
        inherited: vec![InheritedDek {
            cell: PARENT,
            dek: Dek { generation: 2, kek: 1, wrapped: Wrapped(vec![9, 10]) },
        }],
        epoch: 4,
        holder: 0x99,
        token: 12,
        end: 5,
        swaps: 7,
        runs: vec![(0, 1), (3, 4)],
        checkpoint: Some((3, 4)),
        versions: vec![Version { id: 0xab, at: 3, epoch: 4, shared: true }],
        fast_wal: None,
        promoting: None,
        ..Head::default()
    }
}

fn head_fast_wal() -> Head {
    Head {
        format: FORMAT.current,
        owner: 0x7777,
        made: Made::Root,
        kind: Some(CellKind::RemovedFxfs),
        epoch: 3,
        holder: 0x55,
        token: 4,
        end: 2,
        swaps: 5,
        runs: vec![(0, 1), (1, 3)],
        fast_wal: Some(FastWal {
            fsync: Fsync::FastWal,
            active: Some(ActiveWal {
                epoch: 3,
                bucket: "s3://cladefs-wal--use1-az4--x-s3".into(),
                shared: None,
            }),
        }),
        ..Head::default()
    }
}

fn head_promoting() -> Head {
    let origin = Origin { parent: PARENT, at: 11, epoch: 2 };
    Head {
        format: FORMAT.current,
        owner: 0x8888,
        made: Made::Clone(origin),
        kind: Some(CellKind::RemovedFxfs),
        promoting: Some(0xfeed_face_0001),
        ..Head::default()
    }
}

fn head_forking() -> Head {
    let origin = Origin { parent: PARENT, at: 11, epoch: 2 };
    Head {
        format: FORMAT.current,
        owner: 0x55,
        made: Made::Forking { origin, version: 0xcd },
        kind: Some(CellKind::Sqlite),
        ..Head::default()
    }
}

fn head_clone() -> Head {
    let origin = Origin { parent: PARENT, at: 11, epoch: 2 };
    Head {
        format: FORMAT.current,
        owner: 0x66,
        made: Made::Clone(origin),
        kind: Some(CellKind::Memory),
        shredded: true,
        epoch: Head::FINAL,
        token: u64::MAX,
        ..Head::default()
    }
}

fn head_shared_fast_wal() -> Head {
    Head {
        format: FORMAT.current,
        owner: 0x99,
        made: Made::Root,
        kind: Some(CellKind::Disk),
        epoch: 4,
        holder: 0x55,
        token: 5,
        end: 2,
        swaps: 6,
        runs: vec![(0, 1), (1, 4)],
        fast_wal: Some(FastWal {
            fsync: Fsync::FastWal,
            active: Some(ActiveWal {
                epoch: 4,
                bucket: "s3://cladefs-wal--use1-az4--x-s3".into(),
                shared: Some(layout::SharedWal {
                    host_incarnation: 0x42,
                    stream_epoch: 3,
                    start_seg: 7,
                    key: None,
                }),
            }),
        }),
        ..Head::default()
    }
}

/// A state naming a stream of `fast wal` v3 (doc-33, board 16189): its key K wrapped under
/// the cell's DEK.
fn head_keyed_shared_fast_wal() -> Head {
    let mut head = head_shared_fast_wal();
    let active = head.fast_wal.as_mut().and_then(|fw| fw.active.as_mut()).expect("its WAL");
    let shared = active.shared.as_mut().expect("its stream");
    let wrapped = std::array::from_fn(|at| u8::try_from(at).expect("40 bytes") ^ 0xa5);
    shared.key = Some(layout::SharedWalKey { dek_generation: 2, wrapped });
    head
}

/// Checks `EpochState::decode` round-trips keyed shared WAL streams and rejects illegal
/// `SharedWal` coordinates and pre-layout-39 storage gates.
#[test]
fn epoch_state_validates_shared_wal_and_storage_gates() {
    let keyed = head_keyed_shared_fast_wal();
    let state = EpochState::of(&keyed, 4, 1);
    let decoded = EpochState::decode(CELL, 4, 1, &state.encode()).unwrap();
    assert_eq!(decoded.fast_wal, keyed.fast_wal);
    for gated in 1u32..layout::STORAGE_EPOCH_STATES {
        assert!(matches!(
            state.encode_for_storage(gated),
            Err(crate::Error::FormatGated { needed: layout::STORAGE_EPOCH_STATES, .. })
        ));
    }

    // Illegal SharedWal coordinates must be rejected at decode.
    let shared_head = head_shared_fast_wal();
    for bad in [
        layout::SharedWal { host_incarnation: 0, stream_epoch: 1, start_seg: 0, key: None },
        layout::SharedWal { host_incarnation: 1, stream_epoch: 0, start_seg: 0, key: None },
        layout::SharedWal { host_incarnation: 1, stream_epoch: 1, start_seg: u64::MAX, key: None },
    ] {
        let mut h = shared_head.clone();
        h.fast_wal.as_mut().unwrap().active.as_mut().unwrap().shared = Some(bad);
        let raw = EpochState::of(&h, 4, 1).encode();
        assert!(
            matches!(EpochState::decode(CELL, 4, 1, &raw), Err(crate::Error::Corrupt(_))),
            "illegal shared WAL {bad:?} must be refused"
        );
    }
}

/// A record of 39 a claim converted a 38 head into: its progress kept whole as its legacy, its
/// epochs from the claim's under their own paths (doc-33, Keys).
fn head_legacy() -> Head {
    let head = head_root();
    let legacy = Some(EpochState::of(&head, 4, 0));
    Head { epoch: 5, holder: 0x9a, legacy, paths: Paths { from: 5 }, ..head }
}

/// The record of a cell made at the Fast WAL level (board 16425), as its maker creates it, in its
/// zonal made record too: claimed at epoch 1, opened there, naming the level it was made at.
fn head_made() -> Head {
    Head { epoch: 1, opened: Some(1), level: Some(Fsync::FastWal), ..head_root() }
}

/// Format 40 (board 16717): a cell created at `Fsync::Wal` with an attached POSIX WAL UUIDv7.
fn head_wal() -> Head {
    Head {
        epoch: 1,
        opened: Some(1),
        level: Some(Fsync::Wal),
        wal: Some(GOLDEN_WAL_UUID),
        ..head_root()
    }
}

/// Format 40 (board 16717): a pre-existing cell (`level: None`) with an attached POSIX WAL UUIDv7.
fn head_wal_attached() -> Head {
    Head { opened: Some(1), level: None, wal: Some(GOLDEN_WAL_UUID), ..head_root() }
}

/// Format 40 (board 16717): a cell created at `Fsync::Wal` after cold uploads caught up and
/// detached its POSIX WAL (`wal: None`).
fn head_wal_clear() -> Head {
    Head { epoch: 1, opened: Some(1), level: Some(Fsync::Wal), wal: None, ..head_root() }
}

/// Checks format 39 records and states convert cleanly to format 40 (`wal: None`), while storage
/// v6 writes frozen format 39 and refuses `Record::wal` / `Fsync::Wal` until storage v7.
#[test]
fn v39_records_convert_and_wal_is_gated_until_storage_v7() {
    let cases = formats::golden::cases(FORMAT, env!("CARGO_MANIFEST_DIR"), 39);
    for (name, bytes) in cases {
        if name.starts_with("head-") {
            let decoded = Record::decode(CELL, &bytes).unwrap();
            assert_eq!(decoded.format, 39, "{name}");
            assert_eq!(decoded.wal, None, "{name}");
        } else if name.starts_with("state-") {
            let raw: layout::v39::EpochState = layout::decode(&bytes).unwrap();
            let decoded = EpochState::decode(CELL, raw.epoch, raw.n, &bytes).unwrap();
            assert_eq!(decoded.format, 39, "{name}");
        }
    }

    let wal_rec = Record::of(&Head { paths: Paths::NEW, ..head_wal() });
    assert!(matches!(
        wal_rec.encode_for_storage(layout::STORAGE_EPOCH_STATES),
        Err(crate::Error::FormatGated {
            family: "storage",
            needed: layout::STORAGE_WAL,
            gated: layout::STORAGE_EPOCH_STATES,
        })
    ));
    let plain = Record::of(&Head { paths: Paths::NEW, opened: Some(1), ..head_root() });
    let (fmt6, bytes6) = plain.encode_for_storage(layout::STORAGE_EPOCH_STATES).unwrap();
    assert_eq!(fmt6, layout::FORMAT_STORAGE_V6);
    assert_eq!(Record::decode(CELL, &bytes6).unwrap().format, 39);
    let (fmt7, bytes7) = wal_rec.encode_for_storage(layout::STORAGE_WAL).unwrap();
    assert_eq!(fmt7, 40);
    let decoded7 = Record::decode(CELL, &bytes7).unwrap();
    assert_eq!(decoded7.format, 40);
    assert_eq!(decoded7.level, Some(Fsync::Wal));
    assert_eq!(decoded7.wal, Some(GOLDEN_WAL_UUID));
}

/// Checks format 40 records and states remain readable at format 41, storage v7 still writes
/// format 40, and expiring GC `ReaderPin` creation is gated until storage v8 (board 16957).
#[test]
fn v40_records_convert_and_reader_pins_are_gated_until_storage_v8() {
    let cases = formats::golden::cases(FORMAT, env!("CARGO_MANIFEST_DIR"), 40);
    for (name, bytes) in cases {
        if name.starts_with("head-") {
            let decoded = Record::decode(CELL, &bytes).unwrap();
            assert_eq!(decoded.format, 40, "{name}");
        } else if name.starts_with("state-") {
            let raw: layout::v41::EpochState = layout::decode(&bytes).unwrap();
            let decoded = EpochState::decode(CELL, raw.epoch, raw.n, &bytes).unwrap();
            assert_eq!(decoded.format, 40, "{name}");
        }
    }

    let wal_rec = Record::of(&Head { paths: Paths::NEW, ..head_wal() });
    let (fmt7, bytes7) = wal_rec.encode_for_storage(layout::STORAGE_WAL).unwrap();
    assert_eq!(fmt7, layout::FORMAT_STORAGE_V7);
    assert_eq!(Record::decode(CELL, &bytes7).unwrap().format, 40);
    let (fmt8, bytes8) = wal_rec.encode_for_storage(layout::STORAGE_READER_PINS).unwrap();
    assert_eq!(fmt8, 41);
    assert_eq!(Record::decode(CELL, &bytes8).unwrap().format, 41);

    futures::executor::block_on(async {
        let base = crate::testing::SimBucket::new();
        let v7 = crate::testing::Direct(
            base.with_ratchet(crate::testing::ratchet_at(layout::STORAGE_WAL)),
        );
        let err = crate::reader_pin::ReaderPin::acquire(&v7, CELL, 0)
            .await
            .expect_err("storage v7 must refuse ReaderPin::acquire");
        assert!(
            matches!(
                err,
                crate::Error::FormatGated {
                    family: "storage",
                    needed: layout::STORAGE_READER_PINS,
                    gated: layout::STORAGE_WAL,
                }
            ),
            "unexpected error for storage v7 ReaderPin::acquire: {err:?}"
        );
        let v8 = crate::testing::Direct(
            base.with_ratchet(crate::testing::ratchet_at(layout::STORAGE_READER_PINS)),
        );
        let pin = crate::reader_pin::ReaderPin::acquire(&v8, CELL, 0).await.unwrap();
        assert!(matches!(
            layout::kind(pin.key()),
            Kind::ReaderPin { parent, at: 0 } if parent == CELL
        ));
        pin.release(&v8).await.unwrap();
    });
}

/// The record of `head`, a cell made of 39: every epoch's objects under its own path.
fn record(head: Head) -> Vec<u8> {
    Record::of(&Head { paths: Paths::NEW, origin_paths: Some(Paths::NEW), ..head }).encode()
}

fn head_disk() -> Head {
    Head {
        format: FORMAT.current,
        owner: 0x77,
        made: Made::Root,
        kind: Some(CellKind::Disk),
        epoch: 1,
        holder: 0x101,
        token: 3,
        ..Head::default()
    }
}

fn collector_lease() -> CollectorLease {
    let mut kinds = BTreeMap::new();
    kinds.insert("head".into(), Sum { objects: 1, bytes: 128 });
    kinds.insert("segment".into(), Sum { objects: 4, bytes: 65536 });
    CollectorLease {
        format: FORMAT.current,
        epoch: 9,
        holder: 0x42,
        until: 1_700_000_060_000,
        ended: 1_700_000_000_000,
        passed: Some(Passed {
            listing: Some([0xaa; 32]),
            usage: Usage {
                measured: 1_700_000_000_000,
                kinds,
                unknown: formats::proto::UnknownFields::new(),
            },
            unknown: formats::proto::UnknownFields::new(),
        }),
        unknown: formats::proto::UnknownFields::new(),
    }
}

fn identity_obj() -> Identity {
    Identity {
        format: FORMAT.current,
        number: 3,
        id: 0xdead_beef_cafe_0003,
        unknown: formats::proto::UnknownFields::new(),
    }
}

fn registry_obj() -> Registry {
    Registry {
        format: FORMAT.current,
        version: 2,
        buckets: vec![
            Entry {
                number: 1,
                id: 0x1111,
                details: Details {
                    provider: Some("s3".into()),
                    region: Some("us-east-1".into()),
                    url: Some("s3://cladefs-root/prefix".into()),
                    endpoint: None,
                    kms: Some("aws-kms://us-east-1?key=alias/cladefs-{tenant}".into()),
                    master_key_id: None,
                    unknown: formats::proto::UnknownFields::new(),
                },
                unknown: formats::proto::UnknownFields::new(),
            },
            Entry {
                number: 2,
                id: 0x2222,
                details: Details {
                    provider: Some("gcs".into()),
                    region: Some("us-central1".into()),
                    url: Some("gs://cladefs-two".into()),
                    endpoint: Some("https://storage.googleapis.com".into()),
                    kms: None,
                    master_key_id: Some("0123456789abcdef".into()),
                    unknown: formats::proto::UnknownFields::new(),
                },
                unknown: formats::proto::UnknownFields::new(),
            },
        ],
        unknown: formats::proto::UnknownFields::new(),
    }
}

fn segment_footer() -> Footer {
    Footer {
        cell: CELL,
        segment: 9,
        epoch: 4,
        contents: Contents {
            commits: vec![layout::tag(4, 11), layout::tag(4, 12)],
            extents: vec![(ExtentId::new(CELL.id, 5), 0, 4096)],
            own: vec![(6, 8192)],
            frees: vec![ExtentId::new(PARENT.id, 1)],
            root: Some(b"root".to_vec()),
            next_sequence: 13,
            capacity: Some(1 << 30),
            continued: Some(Continued {
                commit: layout::tag(4, 13),
                extents: vec![(ExtentId::new(CELL.id, 14), 4096, 8192)],
            }),
            versions: vec![NewVersion { id: 0xbe, keep_last: Some(3) }],
            unknown: formats::proto::UnknownFields::new(),
        },
        unknown: formats::proto::UnknownFields::new(),
    }
}

fn checkpoint_table_footer() -> TableFooter {
    let mut spent = Spent::default();
    spent.insert(2);
    spent.insert(3);
    let mut state = State::new(CELL);
    state.next_sequence = 20;
    state.root = Some(b"ckpt-root".to_vec());
    state.last_commit = Some(layout::tag(4, 12));
    state.through = Some(9);
    state.spent = spent;
    state.capacity = Some(2 << 30);
    state.begun = Some(Begun {
        commit: layout::tag(4, 13),
        runs: vec![(
            ExtentId::new(CELL.id, 14),
            Location { key: layout::flat::segment(CELL, 9, 4).into(), offset: 4096, len: 8192 },
        )],
    });
    TableFooter {
        rest: checkpoint::encode_state_as(&state, FORMAT.current).unwrap(),
        keys: vec![
            layout::flat::segment(CELL, 8, 4).into(),
            layout::flat::segment(CELL, 9, 4).into(),
        ],
        blocks: vec![Block {
            first: ExtentId::new(CELL.id, 5),
            offset: 0,
            len: 36,
            crc: 0x1234_5678,
        }],
        appendix: Appendix { offset: 36, len: 10, crc: 0x8765_4321 },
        unknown: formats::proto::UnknownFields::new(),
    }
}

fn evidence_key() -> String {
    layout::evidence(PARENT, 7, 5, 0x2a)
}

fn evidence_footer() -> evidence::Footer {
    evidence::Footer {
        format: FORMAT.current,
        key: evidence_key(),
        unknown: formats::proto::UnknownFields::new(),
    }
}

fn evidence_units() -> Vec<Unit> {
    vec![
        Unit { extent: ExtentId::new(PARENT.id, 1), mib: 0, first: 9 },
        Unit { extent: ExtentId::new(PARENT.id, 2), mib: 3, first: 14 },
    ]
}

/// One key for every [`Kind`] variant (including `Former` format 28 head slots), pinning the key
/// grammar including base-32 bucket numbers (doc-28, board 10038).
fn grammar_keys() -> Vec<String> {
    vec![
        layout::flat::segment(CELL, 7, 2),
        layout::flat::extent(CELL, 2, 4, ExtentId::new(CELL.id, 9)),
        layout::flat::checkpoint(CELL, 7, 2),
        layout::head(CELL),
        layout::objectid_block(0x2a),
        layout::IDENTITY.to_owned(),
        layout::BUCKETS.to_owned(),
        layout::kek(0x2a),
        layout::collector_lease(CELL),
        format!("{}head/0000000000003", CELL.prefix()),
        layout::reference(PARENT, 7, CHILD),
        layout::retired(PARENT, 7, CHILD),
        layout::legacy_pin(PARENT, 7),
        layout::pin(PARENT, 7, 0x2a),
        layout::reader_pin(PARENT, 7, 0x2a),
        layout::legacy_hold(PARENT, 7, 0x1234),
        layout::hold(PARENT, 7, 0x1234, 0x2a),
        layout::mirror(PARENT, 7),
        layout::ephemeral_reference(PARENT, 7, 0x2a, CHILD),
        layout::ephemeral_index(0x2a, CELL, 7, CHILD),
        layout::decommissioned(0x1234, 0x2a),
        evidence_key(),
        layout::flat::wal(CELL, 2, 7),
        layout::state(CELL, 4, 2),
        layout::made(CELL),
        // cladefs: an epoch's objects under its own path (doc-33, Keys).
        Paths::NEW.segment(CELL, 7, 2),
        Paths::NEW.extent(CELL, 2, 4, ExtentId::new(CELL.id, 9)),
        Paths::NEW.checkpoint(CELL, 7, 2),
        Paths::NEW.wal(CELL, 2, 7),
        "unknown/key".to_owned(),
    ]
}

impl formats::golden::Family for BucketLayout {
    const FORMAT: formats::Format = FORMAT;

    fn write() -> Vec<(&'static str, Vec<u8>)> {
        vec![
            ("head-root", record(Head { opened: Some(1), ..head_root() })),
            ("head-forking", record(head_forking())),
            ("head-clone", record(head_clone())),
            ("head-promoting", record(head_promoting())),
            ("head-disk", record(Head { opened: Some(1), ..head_disk() })),
            ("head-legacy", Record::of(&head_legacy()).encode()),
            ("head-made", record(head_made())),
            ("head-wal", record(head_wal())),
            ("head-wal-attached", record(head_wal_attached())),
            ("head-wal-clear", record(head_wal_clear())),
            ("state-root", EpochState::of(&head_root(), 4, 2).encode()),
            ("state-first", EpochState::of(&head_root(), 5, 0).encode()),
            ("state-fast-wal", EpochState::of(&head_fast_wal(), 3, 0).encode()),
            ("state-shared-fast-wal", EpochState::of(&head_shared_fast_wal(), 4, 1).encode()),
            (
                "state-keyed-shared-fast-wal",
                EpochState::of(&head_keyed_shared_fast_wal(), 4, 1).encode(),
            ),
            ("collector-lease", collector_lease().encode()),
            ("identity", identity_obj().encode()),
            ("registry", registry_obj().encode()),
            ("reference", Reference::of(0x77).encode()),
            ("retired", Retired::NOW.encode()),
            ("mirror", Mirror::NOW.encode()),
            ("mirror-copying", Mirror::copying(0x42).encode()),
            ("objectid", BlockTaker::of(0x88).encode()),
            ("segment-footer", layout::encode_segment_footer(&segment_footer())),
            ("own-extent-footer", layout::own_extent_footer(ExtentId::new(CELL.id, 42))),
            ("checkpoint-footer", table::encode_footer(&checkpoint_table_footer(), FORMAT.current)),
            ("checkpoint-appendix", checkpoint::encode_appendix(&[(8, 4, 4096), (9, 4, 8192)])),
            ("evidence-footer", evidence_footer().encode()),
            ("evidence-units", layout::v42::encode_evidence_units(&evidence_units())),
            ("keys", grammar_keys().join("\n").into_bytes()),
        ]
    }

    fn written(version: u32, case: &str, bytes: &[u8]) -> Result<String, String> {
        match version {
            39 => match case {
                "head-root" | "head-forking" | "head-clone" | "head-promoting" | "head-disk"
                | "head-legacy" | "head-made" => {
                    let record: layout::v39::Record =
                        layout::decode(bytes).map_err(|err| err.to_string())?;
                    if record.format != 39 {
                        return Err(format!("expected format 39 record, got {}", record.format));
                    }
                    Ok(format!("{record:#?}"))
                }
                "state-root"
                | "state-first"
                | "state-fast-wal"
                | "state-shared-fast-wal"
                | "state-keyed-shared-fast-wal" => {
                    let state: layout::v39::EpochState =
                        layout::decode(bytes).map_err(|err| err.to_string())?;
                    if state.format != 39 {
                        return Err(format!("expected format 39 state, got {}", state.format));
                    }
                    Ok(format!("{state:#?}"))
                }
                _ => Self::read_v41(case, bytes, 39),
            },
            40 | 41 => Self::read_v41(case, bytes, version),
            42 => Self::read_as(case, bytes, Some(42)),
            _ => Err(format!("no decoder of version {version}")),
        }
    }

    fn read(case: &str, bytes: &[u8]) -> Result<(), String> {
        Self::read_as(case, bytes, None).map(drop)
    }

    fn fingerprint(version: u32) -> Option<String> {
        let head = match version {
            39 => layout::v39::Record::fingerprint(),
            40 | 41 => layout::v41::Record::fingerprint(),
            // v42+ uses self-describing Protobuf wire encoding, not bincode.
            _ => return None,
        };
        let mirror = match version {
            39..=41 => layout::v41::Mirror::fingerprint(),
            _ => return None,
        };
        let states = match version {
            39 => vec![format!("EpochState = {}", layout::v39::EpochState::fingerprint())],
            40..=41 => vec![format!("EpochState = {}", layout::v41::EpochState::fingerprint())],
            _ => Vec::new(),
        };
        Some(
            [
                format!("Head = {head}"),
                format!("CollectorLease = {}", layout::v41::CollectorLease::fingerprint()),
                format!("Identity = {}", layout::v41::Identity::fingerprint()),
                format!("Registry = {}", layout::v41::Registry::fingerprint()),
                format!("Reference = {}", layout::v41::Reference::fingerprint()),
                format!("Retired = {}", layout::v41::Retired::fingerprint()),
                format!("Mirror = {mirror}"),
                format!("BlockTaker = {}", layout::v41::BlockTaker::fingerprint()),
                format!("Footer = {}", extent_frame::segment::v41::Footer::fingerprint()),
                format!("OwnExtent = {}", ExtentId::fingerprint()),
                format!("TableFooter = {}", extent_frame::table::v41::TableFooter::fingerprint()),
                format!("State = {}", layout::v41::State::fingerprint()),
                format!("EvidenceFooter = {}", layout::v41::Footer::fingerprint()),
                format!("EvidenceUnit = {}", Unit::fingerprint()),
            ]
            .into_iter()
            .chain(states)
            .collect::<Vec<_>>()
            .join("\n")
                + "\n",
        )
    }
}

impl BucketLayout {
    /// Renders frozen bincode versions `31..=41` using their frozen `v41` types so immutable
    /// `formats/bucket-layout/31..41/*.txt` snapshots match byte-for-byte.
    fn read_v41(case: &str, bytes: &[u8], version: u32) -> Result<String, String> {
        let fmt = |res: Result<String, crate::Error>| res.map_err(|err| err.to_string());
        match case {
            "head-root"
            | "head-forking"
            | "head-clone"
            | "head-fast-wal"
            | "head-shared-fast-wal"
            | "head-promoting"
            | "head-disk"
            | "head-legacy"
            | "head-made"
            | "head-wal"
            | "head-wal-attached"
            | "head-wal-clear" => {
                let record: layout::v41::Record =
                    layout::decode(bytes).map_err(|err| err.to_string())?;
                if record.format != version {
                    return Err(format!("expected format {version} record, got {}", record.format));
                }
                Ok(format!("{record:#?}"))
            }
            "state-root"
            | "state-first"
            | "state-fast-wal"
            | "state-shared-fast-wal"
            | "state-keyed-shared-fast-wal" => {
                let state: layout::v41::EpochState =
                    layout::decode(bytes).map_err(|err| err.to_string())?;
                if state.format != version {
                    return Err(format!("expected format {version} state, got {}", state.format));
                }
                Ok(format!("{state:#?}"))
            }
            "collector-lease" => {
                let lease: layout::v41::CollectorLease =
                    layout::decode(bytes).map_err(|err| err.to_string())?;
                Ok(format!("{lease:#?}"))
            }
            "identity" => {
                let id: layout::v41::Identity =
                    layout::decode(bytes).map_err(|err| err.to_string())?;
                Ok(format!("{id:#?}"))
            }
            "registry" => {
                let reg: layout::v41::Registry =
                    layout::decode(bytes).map_err(|err| err.to_string())?;
                Ok(format!("{reg:#?}"))
            }
            "reference" => {
                let r: layout::v41::Reference =
                    layout::decode(bytes).map_err(|err| err.to_string())?;
                Ok(format!("{r:#?}"))
            }
            "retired" => {
                let r: layout::v41::Retired =
                    layout::decode(bytes).map_err(|err| err.to_string())?;
                Ok(format!("{r:#?}"))
            }
            "mirror" | "mirror-copying" => {
                let m: layout::v41::Mirror =
                    layout::decode(bytes).map_err(|err| err.to_string())?;
                Ok(format!("{m:#?}"))
            }
            "objectid" => {
                let b: layout::v41::BlockTaker =
                    layout::decode(bytes).map_err(|err| err.to_string())?;
                Ok(format!("{b:#?}"))
            }
            "segment-footer" => {
                let (_, rest) = layout::check_version(bytes).map_err(|e| e.to_string())?;
                let f: extent_frame::segment::v41::Footer =
                    layout::decode(rest).map_err(|err| err.to_string())?;
                Ok(format!("{f:#?}"))
            }
            "checkpoint-footer" => {
                #[derive(Debug)]
                #[allow(dead_code)]
                struct Table {
                    footer: extent_frame::table::v41::TableFooter,
                    state: layout::v41::State,
                }
                let (_, rest) = layout::check_version(bytes).map_err(|e| e.to_string())?;
                let footer: extent_frame::table::v41::TableFooter =
                    layout::decode(rest).map_err(|err| err.to_string())?;
                let (_, state_rest) =
                    layout::check_version(&footer.rest).map_err(|e| e.to_string())?;
                let decoded: layout::v41::State<BTreeMap<ExtentId, Location>> =
                    layout::decode(state_rest).map_err(|err| err.to_string())?;
                let state = layout::v41::State {
                    cell: decoded.cell,
                    extents: decoded.extents.into_iter().collect(),
                    next_sequence: decoded.next_sequence,
                    root: decoded.root,
                    last_commit: decoded.last_commit,
                    through: decoded.through,
                    spent: decoded.spent,
                    capacity: decoded.capacity,
                    begun: decoded.begun,
                    lengths: decoded.lengths,
                };
                Ok(format!("{:#?}", Table { footer, state }))
            }
            "evidence-footer" => {
                let f: layout::v41::Footer =
                    layout::decode(bytes).map_err(|err| err.to_string())?;
                Ok(format!("{f:#?}"))
            }
            "evidence-units" => {
                fmt(layout::decode::<Vec<Unit>>(bytes).map(|units| format!("{units:#?}")))
            }
            _ => Self::read_as(case, bytes, Some(version)),
        }
    }

    fn read_as(case: &str, bytes: &[u8], version: Option<u32>) -> Result<String, String> {
        let fmt = |res: Result<String, crate::Error>| res.map_err(|err| err.to_string());
        match case {
            "head-root"
            | "head-forking"
            | "head-clone"
            | "head-fast-wal"
            | "head-shared-fast-wal"
            | "head-promoting"
            | "head-disk"
            | "head-legacy"
            | "head-made"
            | "head-wal"
            | "head-wal-attached"
            | "head-wal-clear" => {
                fmt(Record::decode(CELL, bytes).map(|record| format!("{record:#?}")))
            }
            "state-root"
            | "state-first"
            | "state-fast-wal"
            | "state-shared-fast-wal"
            | "state-keyed-shared-fast-wal" => {
                let format = bytes.get(..4).and_then(|b| b.try_into().ok()).map(u32::from_le_bytes);
                let (epoch, n) = match format {
                    Some(39) => {
                        let s: layout::v39::EpochState =
                            layout::decode(bytes).map_err(|err| err.to_string())?;
                        (s.epoch, s.n)
                    }
                    Some(40 | 41) => {
                        let s: layout::v41::EpochState =
                            layout::decode(bytes).map_err(|err| err.to_string())?;
                        (s.epoch, s.n)
                    }
                    Some(42) => {
                        let s = layout::v42::decode_epoch_state_body(
                            42,
                            bytes.get(4..).unwrap_or(&[]),
                        )
                        .map_err(|err| err.to_string())?;
                        (s.epoch, s.n)
                    }
                    _ => (0, 0),
                };
                fmt(EpochState::decode(CELL, epoch, n, bytes).map(|state| format!("{state:#?}")))
            }
            "collector-lease" => {
                fmt(CollectorLease::decode(CELL, bytes).map(|lease| format!("{lease:#?}")))
            }
            "identity" => fmt(identity::parse(bytes).map(|id| format!("{id:#?}"))),
            "registry" => fmt(identity::parse_registry(bytes).map(|reg| format!("{reg:#?}"))),
            "reference" => fmt(Reference::decode(bytes).map(|r| format!("{r:#?}"))),
            "retired" => fmt(Retired::decode(bytes).map(|r| format!("{r:#?}"))),
            "mirror" | "mirror-copying" => fmt(Mirror::decode(bytes).map(|m| format!("{m:#?}"))),
            "objectid" => fmt(BlockTaker::decode(bytes).map(|b| format!("{b:#?}"))),
            "segment-footer" => {
                fmt(layout::decode_segment_footer(bytes).map(|f| format!("{f:#?}")))
            }
            "own-extent-footer" => {
                fmt(layout::decode_own_extent_footer(bytes).map(|e| format!("{e:#?}")))
            }
            "checkpoint-footer" => {
                fmt(checkpoint::Table::decode(bytes).map(|table| format!("{table:#?}")))
            }
            "checkpoint-appendix" => {
                fmt(checkpoint::decode_appendix(bytes).map(|lengths| format!("{lengths:#?}")))
            }
            "evidence-footer" => fmt(evidence::Footer::decode(bytes).map(|f| format!("{f:#?}"))),
            "evidence-units" => {
                let res = if version.is_some_and(|v| v >= 42)
                    || (version.is_none() && bytes.first() == Some(&0x0a))
                {
                    layout::v42::decode_evidence_units(bytes)
                } else {
                    layout::decode::<Vec<Unit>>(bytes)
                };
                fmt(res.map(|units| format!("{units:#?}")))
            }
            "keys" => {
                let text = std::str::from_utf8(bytes).map_err(|err| err.to_string())?;
                let mut seen = Vec::new();
                let mut lines = Vec::new();
                for key in text.lines() {
                    let kind = layout::kind(key);
                    seen.push(kind.name());
                    let routed = layout::routed_to(key);
                    let owner = layout::owner(key);
                    lines.push(format!(
                        "{key} => {kind:?} (name={}, owner={owner:?}, routed={routed:?})",
                        kind.name()
                    ));
                }
                // Exhaustive check: every Kind variant is exercised by the corpus.
                for required in [
                    Kind::Segment { cell: CELL, segment: 0, epoch: 0 }.name(),
                    Kind::Extent { cell: CELL, epoch: 0, segment: 0, sequence: 0 }.name(),
                    Kind::Checkpoint { cell: CELL, segment: 0, epoch: 0 }.name(),
                    Kind::Head { cell: CELL }.name(),
                    Kind::ObjectIds { block: 0 }.name(),
                    Kind::Identity.name(),
                    Kind::Buckets.name(),
                    Kind::Kek { tenant: 0 }.name(),
                    Kind::CollectorLease { cell: CELL }.name(),
                    Kind::Former { cell: CELL, format: 28 }.name(),
                    Kind::Reference { parent: CELL, at: 0, child: CELL }.name(),
                    Kind::Retired { parent: CELL, at: 0, child: CELL }.name(),
                    Kind::Pin { parent: CELL, at: 0 }.name(),
                    Kind::Hold { parent: CELL, at: 0, bucket: 0 }.name(),
                    Kind::Mirror { cell: CELL, at: 0 }.name(),
                    Kind::Ephemeral { parent: CELL, at: 0, incarnation: 0, child: CELL }.name(),
                    Kind::EphemeralIndex { incarnation: 0 }.name(),
                    Kind::Decommissioned { incarnation: 0 }.name(),
                    Kind::Evidence { parent: CELL, at: 0, tenant: 0 }.name(),
                    Kind::Unknown.name(),
                ] {
                    if !seen.contains(&required) {
                        return Err(format!("missing key kind {required:?}"));
                    }
                }
                if version.is_some_and(|v| v >= 35) {
                    let wal = Kind::Wal { cell: CELL, epoch: 0, segment: 0 }.name();
                    if !seen.contains(&wal) {
                        return Err(format!("missing key kind {wal:?}"));
                    }
                }
                if version.is_some_and(|v| v >= 39) {
                    let state = Kind::State { cell: CELL, epoch: 0, n: 0 }.name();
                    let made = Kind::Made { cell: CELL }.name();
                    for required in [state, made] {
                        if !seen.contains(&required) {
                            return Err(format!("missing key kind {required:?}"));
                        }
                    }
                }
                if version.is_some_and(|v| v >= 41) {
                    let reader_pin = Kind::ReaderPin { parent: CELL, at: 0 }.name();
                    if !seen.contains(&reader_pin) {
                        return Err(format!("missing key kind {reader_pin:?}"));
                    }
                }
                Ok(lines.join("\n") + "\n")
            }
            _ => Err(format!("no case {case}")),
        }
    }
}

/// Checks v41 objects convert cleanly to v42, buckets gated at storage 1..=9 (including pre-ratchet
/// buckets with no `formats` object) keep writing frozen bincode and refuse unknown fields with
/// `Error::FormatGated`, and storage 10 writes v42 Protobuf (board 17516).
#[test]
fn v41_objects_convert_and_storage_gate_controls_v42_writes() {
    let cases = formats::golden::cases(FORMAT, env!("CARGO_MANIFEST_DIR"), 41);
    for (name, bytes) in cases {
        if name.starts_with("head-") {
            let decoded = Record::decode(CELL, &bytes).unwrap();
            assert_eq!(decoded.format, 41, "{name}");
            assert!(!decoded.has_unknown(), "{name}");
        } else if name.starts_with("state-") {
            let raw: layout::v41::EpochState = layout::decode(&bytes).unwrap();
            let decoded = EpochState::decode(CELL, raw.epoch, raw.n, &bytes).unwrap();
            assert_eq!(decoded.format, 41, "{name}");
            assert!(!decoded.has_unknown(), "{name}");
        }
    }

    let mut future_w = formats::proto::Writer::new();
    future_w.write_uint64_always(200, 0xfeed_face);
    let extra = formats::proto::UnknownFields::from_raw(future_w.as_bytes(), &[]).unwrap();

    // Storage 9 (v41) writes frozen bincode and refuses unknown fields.
    let plain_rec = Record::of(&Head { paths: Paths::NEW, opened: Some(1), ..head_root() });
    let (fmt9, bytes9) = plain_rec.encode_for_storage(layout::STORAGE_LOCAL_PUNCH_TAIL).unwrap();
    assert_eq!(fmt9, layout::FORMAT_STORAGE_V8);
    assert_eq!(Record::decode(CELL, &bytes9).unwrap().format, 41);

    let mut rec_with_unknown = plain_rec.clone();
    rec_with_unknown.unknown = extra.clone();
    assert!(matches!(
        rec_with_unknown.encode_for_storage(layout::STORAGE_LOCAL_PUNCH_TAIL),
        Err(crate::Error::FormatGated {
            family: "storage",
            needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS,
            gated: layout::STORAGE_LOCAL_PUNCH_TAIL,
        })
    ));
    assert!(matches!(
        rec_with_unknown.encode_for_storage(formats::gates::OLDEST_STORAGE),
        Err(crate::Error::FormatGated {
            family: "storage",
            needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS,
            gated: formats::gates::OLDEST_STORAGE,
        })
    ));

    // Storage 10 writes v42 Protobuf and round-trips unknown fields verbatim.
    let (fmt10, bytes10) =
        rec_with_unknown.encode_for_storage(layout::STORAGE_KEEP_UNKNOWN_FIELDS).unwrap();
    assert_eq!(fmt10, 42);
    let decoded10 = Record::decode(CELL, &bytes10).unwrap();
    assert_eq!(decoded10.format, 42);
    assert_eq!(decoded10.unknown, extra);

    // Same gate check for EpochState, Registry, CollectorLease, Reference, Mirror.
    let mut state = EpochState::of(&head_root(), 4, 2);
    state.unknown = extra.clone();
    assert!(matches!(
        state.encode_for_storage(layout::STORAGE_LOCAL_PUNCH_TAIL),
        Err(crate::Error::FormatGated { needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS, .. })
    ));
    let (sfmt, sbytes) = state.encode_for_storage(layout::STORAGE_KEEP_UNKNOWN_FIELDS).unwrap();
    assert_eq!(sfmt, 42);
    assert_eq!(EpochState::decode(CELL, 4, 2, &sbytes).unwrap().unknown, extra);

    let mut reg = registry_obj();
    reg.unknown = extra.clone();
    assert!(matches!(
        reg.encode_for_storage(layout::STORAGE_LOCAL_PUNCH_TAIL),
        Err(crate::Error::FormatGated { needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS, .. })
    ));
    let rbytes = reg.encode_for_storage(layout::STORAGE_KEEP_UNKNOWN_FIELDS).unwrap();
    assert_eq!(identity::parse_registry(&rbytes).unwrap().unknown, extra);

    let mut lease = collector_lease();
    lease.unknown = extra.clone();
    assert!(matches!(
        lease.encode_for_storage(layout::STORAGE_LOCAL_PUNCH_TAIL),
        Err(crate::Error::FormatGated { needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS, .. })
    ));
    let lbytes = lease.encode_for_storage(layout::STORAGE_KEEP_UNKNOWN_FIELDS).unwrap();
    assert_eq!(CollectorLease::decode(CELL, &lbytes).unwrap().unknown, extra);

    let mut reference = Reference::of(0x77);
    reference.unknown = extra.clone();
    assert!(matches!(
        reference.encode_for_storage(layout::STORAGE_LOCAL_PUNCH_TAIL),
        Err(crate::Error::FormatGated { needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS, .. })
    ));
    let ref_bytes = reference.encode_for_storage(layout::STORAGE_KEEP_UNKNOWN_FIELDS).unwrap();
    assert_eq!(Reference::decode(&ref_bytes).unwrap().unknown, extra);

    let mut mirror = Mirror::NOW;
    mirror.unknown = extra.clone();
    assert!(matches!(
        mirror.encode_for_storage(layout::STORAGE_LOCAL_PUNCH_TAIL),
        Err(crate::Error::FormatGated { needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS, .. })
    ));
    let mbytes = mirror.encode_for_storage(layout::STORAGE_KEEP_UNKNOWN_FIELDS).unwrap();
    assert_eq!(Mirror::decode(&mbytes).unwrap().unknown, extra);
}

/// Class test (board 17516): simulated newer-build objects carrying extra Protobuf fields survive
/// byte-for-byte across every real rewrite and cross-bucket copy path (`head::take`/`head::swap`,
/// `states::create`, `identity::add` + `identity::spread`, `passed::take` + `passed::change`, and
/// `mirror` `Copying -> Marked` + `Reference` copy).
#[test]
fn unknown_fields_survive_rewrite_and_copy() {
    use crate::bucket::{Bucket as _, PutMode};
    use crate::testing::{Direct, SimBucket, ratchet_at};

    let mut w1 = formats::proto::Writer::new();
    w1.write_uint64_always(201, 0x1122_3344_5566_7788);
    w1.write_string_always(202, "future-record-field");
    let extra_record = formats::proto::UnknownFields::from_raw(w1.as_bytes(), &[]).unwrap();

    let mut w2 = formats::proto::Writer::new();
    w2.write_bytes_always(203, b"future-state-bytes");
    let extra_state = formats::proto::UnknownFields::from_raw(w2.as_bytes(), &[]).unwrap();

    let mut w3 = formats::proto::Writer::new();
    w3.write_fixed64(204, 0xcafe_babe_dead_beef);
    let extra_entry = formats::proto::UnknownFields::from_raw(w3.as_bytes(), &[]).unwrap();

    let mut w4 = formats::proto::Writer::new();
    w4.write_string_always(205, "future-details-flag");
    let extra_details = formats::proto::UnknownFields::from_raw(w4.as_bytes(), &[]).unwrap();

    let mut w5 = formats::proto::Writer::new();
    w5.write_uint32_always(206, 777);
    let extra_lease = formats::proto::UnknownFields::from_raw(w5.as_bytes(), &[]).unwrap();

    futures::executor::block_on(async {
        let bucket = Direct(SimBucket::new());

        // 1. Taking Record + EpochState rewritten via head::take and states::create.
        let mut init_head = Head {
            format: 42,
            owner: 0x5555,
            made: Made::Root,
            kind: Some(CellKind::Disk),
            keks: vec![Kek { generation: 1, wrapped: Wrapped(vec![1, 2, 3]) }],
            deks: vec![Dek { generation: 1, kek: 1, wrapped: Wrapped(vec![4, 5, 6]) }],
            epoch: 1,
            holder: 10,
            token: 1,
            swaps: 1,
            opened: Some(1),
            paths: Paths::NEW,
            unknown: extra_record.clone(),
            state_unknown: extra_state.clone(),
            ..Head::default()
        };
        let init_rec = Record::of(&init_head);
        let (_, rec_bytes) =
            init_rec.encode_for_storage(layout::STORAGE_KEEP_UNKNOWN_FIELDS).unwrap();
        bucket.put(&layout::head(CELL), rec_bytes.into(), PutMode::Create).await.unwrap();
        let init_state = EpochState::of(&init_head, 1, 0);
        crate::states::create(&bucket, CELL, &init_state).await.unwrap();

        // Take the cell with a newer fencing token: head::take rewrites the taking Record!
        let taking = crate::head::Taking {
            token: 2,
            holder: 20,
            kind: Some(CellKind::Disk),
            ..crate::head::Taking::default()
        };
        let found = crate::head::read(&bucket, CELL).await.unwrap();
        let held = crate::head::take(&bucket, CELL, found, &taking).await.unwrap();
        assert_eq!(held.head.epoch, 2);
        assert_eq!(held.head.unknown, extra_record);
        assert_eq!(held.head.state_unknown, extra_state);

        // Re-read raw bytes from bucket to confirm Record unknown fields survived on disk.
        let raw_head = bucket.get(&layout::head(CELL)).await.unwrap();
        let reread_rec = Record::decode(CELL, &raw_head.bytes).unwrap();
        assert_eq!(reread_rec.epoch, 2);
        assert_eq!(reread_rec.unknown.as_bytes(), extra_record.as_bytes());

        // Write next EpochState from held.head and confirm state unknown fields survived on disk.
        init_head = held.head.clone();
        let next_state = EpochState::of(&init_head, 2, 0);
        crate::states::create(&bucket, CELL, &next_state).await.unwrap();
        let raw_state = bucket.get(&layout::state(CELL, 2, 0)).await.unwrap();
        let reread_state = EpochState::decode(CELL, 2, 0, &raw_state.bytes).unwrap();
        assert_eq!(reread_state.unknown.as_bytes(), extra_state.as_bytes());

        // 2. Registry + Entry + Details rewritten via identity::add and copied via identity::spread.
        let root_bucket = Direct(SimBucket::new());
        let member_bucket = Direct(SimBucket::new());
        let copy_bucket = Direct(SimBucket::new());
        crate::gates::ensure_formatted(&root_bucket).await.unwrap();
        crate::gates::ensure_formatted(&copy_bucket).await.unwrap();
        let root_id = Identity {
            format: 42,
            number: identity::ROOT,
            id: 0xabcd,
            unknown: formats::proto::UnknownFields::new(),
        };
        root_bucket
            .put(layout::IDENTITY, root_id.encode().into(), PutMode::Create)
            .await
            .unwrap();
        let mut root_reg = Registry {
            format: 42,
            version: 1,
            buckets: vec![Entry {
                number: identity::ROOT,
                id: 0xabcd,
                details: Details {
                    provider: Some("memory".into()),
                    url: Some("memory:///root".into()),
                    unknown: extra_details.clone(),
                    ..Details::default()
                },
                unknown: extra_entry.clone(),
            }],
            unknown: extra_record.clone(),
        };
        root_bucket
            .put(layout::BUCKETS, root_reg.encode().into(), PutMode::Create)
            .await
            .unwrap();

        let (_, updated_reg) = identity::add(
            &root_bucket,
            &Details { region: Some("us-east-1".into()), ..Details::default() },
            &member_bucket,
            Details { url: Some("memory:///member".into()), ..Details::default() },
        )
        .await
        .unwrap();
        assert_eq!(updated_reg.unknown.as_bytes(), extra_record.as_bytes());
        let root_entry = updated_reg.bucket(identity::ROOT).unwrap();
        assert_eq!(root_entry.unknown.as_bytes(), extra_entry.as_bytes());
        assert_eq!(root_entry.details.unknown.as_bytes(), extra_details.as_bytes());

        // Spread cross-bucket copy and re-read from copy_bucket.
        identity::spread(&updated_reg, &copy_bucket).await.unwrap();
        let copied_raw = copy_bucket.get(layout::BUCKETS).await.unwrap();
        let copied_reg = identity::parse_registry(&copied_raw.bytes).unwrap();
        assert_eq!(copied_reg.unknown.as_bytes(), extra_record.as_bytes());
        let copied_root = copied_reg.bucket(identity::ROOT).unwrap();
        assert_eq!(copied_root.unknown.as_bytes(), extra_entry.as_bytes());
        assert_eq!(copied_root.details.unknown.as_bytes(), extra_details.as_bytes());

        // Spread into a lagging storage-9 bucket must refuse dropping unknown fields.
        let lagging_bucket = Direct(
            SimBucket::new().with_ratchet(ratchet_at(layout::STORAGE_LOCAL_PUNCH_TAIL)),
        );
        let gates9 = crate::gates::Gates {
            storage: layout::STORAGE_LOCAL_PUNCH_TAIL,
            removed_fxfs: formats::gates::CURRENT_REMOVED_FXFS,
        };
        crate::gates::spread(gates9, &lagging_bucket).await.unwrap();
        assert!(matches!(
            identity::spread(&updated_reg, &lagging_bucket).await,
            Err(crate::Error::FormatGated { needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS, .. })
        ));
        root_reg.version = updated_reg.version;

        // 3. CollectorLease + Passed + Usage rewritten via passed::take and passed::change.
        let mut lease = collector_lease();
        lease.until = 0; // expired so take succeeds
        lease.unknown = extra_lease.clone();
        if let Some(p) = &mut lease.passed {
            p.unknown = extra_entry.clone();
            p.usage.unknown = extra_details.clone();
        }
        bucket
            .put(&layout::collector_lease(CELL), lease.encode().into(), PutMode::Create)
            .await
            .unwrap();
        let found_obj = crate::passed::found(&bucket, CELL).await.unwrap();
        let taken = crate::passed::take(
            &bucket,
            CELL,
            found_obj,
            0x999,
            crate::collector::Holding { lease: 60_000, since: None },
        )
        .await
        .unwrap();
        let changed = crate::passed::change(&bucket, CELL, &taken, |mut l| {
            l.until = 0;
            l
        })
        .await
        .unwrap();
        assert!(changed);
        let reread_lease = crate::passed::read(&bucket, CELL).await.unwrap().unwrap();
        assert_eq!(reread_lease.unknown.as_bytes(), extra_lease.as_bytes());
        let reread_passed = reread_lease.passed.unwrap();
        assert_eq!(reread_passed.unknown.as_bytes(), extra_entry.as_bytes());
        assert_eq!(reread_passed.usage.unknown.as_bytes(), extra_details.as_bytes());

        // 4. Segment Footer & TableFooter unknown fields survive re-encode.
        let mut seg = segment_footer();
        seg.unknown = extra_record.clone();
        seg.contents.unknown = extra_state.clone();
        let seg_bytes = layout::encode_segment_footer(&seg);
        let seg_dec = layout::decode_segment_footer(&seg_bytes).unwrap();
        assert_eq!(seg_dec.unknown.as_bytes(), extra_record.as_bytes());
        assert_eq!(seg_dec.contents.unknown.as_bytes(), extra_state.as_bytes());

        let mut tf = checkpoint_table_footer();
        tf.unknown = extra_lease.clone();
        let tf_bytes = table::encode_footer(&tf, FORMAT.current);
        let tf_dec = TableFooter::decode(&tf_bytes, FORMAT).unwrap();
        assert_eq!(tf_dec.unknown.as_bytes(), extra_lease.as_bytes());
    });
}

/// Checks crash recovery mid-upgrade from v41 (storage 9) to v42 (storage 10): a cell whose
/// earlier epoch states are v41 bincode and whose taking record was upgraded to v42 Protobuf
/// recovers cleanly across both formats, and a v41-only node can still read pre-ratchet records.
#[test]
fn crash_recovery_mid_upgrade_from_v41_to_v42() {
    use crate::bucket::{Bucket as _, PutMode};
    use crate::testing::{Direct, SimBucket, ratchet_at};

    futures::executor::block_on(async {
        let base = SimBucket::new();
        let v9 = Direct(base.with_ratchet(ratchet_at(layout::STORAGE_LOCAL_PUNCH_TAIL)));

        let head_v41 = Head {
            format: 41,
            owner: 0x3333,
            made: Made::Root,
            kind: Some(CellKind::Disk),
            keks: vec![Kek { generation: 1, wrapped: Wrapped(vec![1, 2]) }],
            deks: vec![Dek { generation: 1, kek: 1, wrapped: Wrapped(vec![3, 4]) }],
            epoch: 1,
            holder: 11,
            token: 1,
            swaps: 1,
            opened: Some(1),
            paths: Paths::NEW,
            ..Head::default()
        };
        let (fmt_r, rec_v41) = Record::of(&head_v41)
            .encode_for_storage(layout::STORAGE_LOCAL_PUNCH_TAIL)
            .unwrap();
        assert_eq!(fmt_r, 41);
        v9.put(&layout::head(CELL), rec_v41.into(), PutMode::Create).await.unwrap();
        let state_v41 = EpochState::of(&head_v41, 1, 0);
        crate::states::create(&v9, CELL, &state_v41).await.unwrap();

        // Bucket ratchets to storage 10; next taker claims (writing v42 record) then "crashes"
        // before writing its epoch 2 state — leaving v42 Record + v41 EpochState (epoch 1).
        let v10 = Direct(base.with_ratchet(ratchet_at(layout::STORAGE_KEEP_UNKNOWN_FIELDS)));
        let found1 = crate::head::read(&v10, CELL).await.unwrap();
        let held = crate::head::take(
            &v10,
            CELL,
            found1,
            &crate::head::Taking {
                token: 2,
                holder: 22,
                kind: Some(CellKind::Disk),
                ..crate::head::Taking::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(held.head.format, 42);
        assert_eq!(held.head.epoch, 2);
        assert!(held.head.mid_take());

        // Recovery after crash: a third taker reads v42 Record joined with v41 EpochState and
        // takes epoch 3 cleanly, writing v42 EpochState.
        let found2 = crate::head::read(&v10, CELL).await.unwrap();
        let recovered = found2.head().unwrap().unwrap();
        assert_eq!(recovered.format, 42);
        assert_eq!(recovered.epoch, 2);
        assert_eq!(recovered.state, Some((1, 0)));
        let held3 = crate::head::take(
            &v10,
            CELL,
            found2,
            &crate::head::Taking {
                token: 3,
                holder: 33,
                kind: Some(CellKind::Disk),
                ..crate::head::Taking::default()
            },
        )
        .await
        .unwrap();
        let state_v42 = EpochState::of(&held3.head, 3, 0);
        crate::states::create(&v10, CELL, &state_v42).await.unwrap();
        let final_head = crate::head::read(&v10, CELL).await.unwrap().head().unwrap().unwrap();
        assert_eq!(final_head.format, 42);
        assert_eq!(final_head.epoch, 3);
        assert_eq!(final_head.state, Some((3, 0)));
        assert!(!final_head.mid_take());
    });
}

/// Checks v42 decoders refuse illegal field combinations, known tags smuggled in `unknown`,
/// oversized payloads, corrupt wire bytes, and handle 0, 1, duplicate, and limit-sized unknown
/// fields (board 17516).
#[test]
fn v42_decode_refuses_illegal_combinations_and_handles_edges() {
    // 1. Illegal Mirror combinations: both Marked and Copying, or neither.
    let mut both = formats::proto::Writer::new();
    both.write_bool_always(1, true);
    both.write_uint64_always(2, 99);
    let mut both_bytes = 42u32.to_le_bytes().to_vec();
    both_bytes.extend_from_slice(both.as_bytes());
    assert!(Mirror::decode(&both_bytes).is_err());

    let empty_mirror = 42u32.to_le_bytes().to_vec();
    assert!(Mirror::decode(&empty_mirror).is_err());

    // 2. Illegal Made combinations: Made::Root carrying origin; Made::Clone carrying version.
    let mut bad_made = formats::proto::Writer::new();
    bad_made.write_message(2, |m| {
        m.write_uint32_always(1, 0); // Root
        m.write_message(2, |o| o.write_uint64(2, 1)); // origin forbidden on Root
    });
    bad_made.write_uint64(15, 1);
    let mut bad_rec = 42u32.to_le_bytes().to_vec();
    bad_rec.extend_from_slice(bad_made.as_bytes());
    assert!(Record::decode(CELL, &bad_rec).is_err());

    let mut bad_clone = formats::proto::Writer::new();
    bad_clone.write_message(2, |m| {
        m.write_uint32_always(1, 3); // Clone
        m.write_message(2, |o| o.write_uint64(2, 1));
        m.write_uint64_always(3, 42); // version forbidden on Clone
    });
    bad_clone.write_uint64(15, 1);
    let mut bad_clone_bytes = 42u32.to_le_bytes().to_vec();
    bad_clone_bytes.extend_from_slice(bad_clone.as_bytes());
    assert!(Record::decode(CELL, &bad_clone_bytes).is_err());

    // 3. Known tag smuggled inside `unknown` is refused on encode.
    let mut smuggled = formats::proto::Writer::new();
    smuggled.write_uint64_always(1, 999); // tag 1 is `owner` on Reference
    let bad_unknown = formats::proto::UnknownFields::from_raw(smuggled.as_bytes(), &[]).unwrap();
    let mut ref_bad = Reference::of(1);
    ref_bad.unknown = bad_unknown;
    assert!(ref_bad.encode_for_format(42).is_err());

    // 4. Edge cases: 0 unknown fields, 1 unknown field, duplicate unknown tags, limit & limit+1.
    let r0 = Reference::of(1);
    assert_eq!(Reference::decode(&r0.encode()).unwrap(), r0);

    let mut dup_w = formats::proto::Writer::new();
    dup_w.write_uint64_always(500, 1);
    dup_w.write_uint64_always(500, 2);
    let dup = formats::proto::UnknownFields::from_raw(dup_w.as_bytes(), &[]).unwrap();
    let mut r_dup = Reference::of(7);
    r_dup.unknown = dup.clone();
    assert_eq!(Reference::decode(&r_dup.encode()).unwrap().unknown, dup);

    // At MAX_SMALL_OBJECT_BYTES vs MAX_SMALL_OBJECT_BYTES + 1.
    let base_len = Reference::of(7).encode().len();
    // Overhead for tag 500 bytes field: tag varint (2B: (500<<3)|2 = 4002 -> 2B) + len varint (3B).
    let header_overhead = 2 + 3;
    let exact_payload = layout::v42::MAX_SMALL_OBJECT_BYTES - base_len - header_overhead;
    let mut at_limit_w = formats::proto::Writer::new();
    at_limit_w.write_bytes_always(500, &vec![0xab; exact_payload]);
    let mut r_limit = Reference::of(7);
    r_limit.unknown =
        formats::proto::UnknownFields::from_raw(at_limit_w.as_bytes(), &[]).unwrap();
    let encoded_limit = r_limit.encode_for_format(42).unwrap();
    assert_eq!(encoded_limit.len(), layout::v42::MAX_SMALL_OBJECT_BYTES);
    assert_eq!(Reference::decode(&encoded_limit).unwrap(), r_limit);

    let mut over_limit_w = formats::proto::Writer::new();
    over_limit_w.write_bytes_always(500, &vec![0xab; exact_payload + 1]);
    let mut r_over = Reference::of(7);
    r_over.unknown =
        formats::proto::UnknownFields::from_raw(over_limit_w.as_bytes(), &[]).unwrap();
    assert!(r_over.encode_for_format(42).is_err());

    // Direct decode past MAX_SMALL_OBJECT_BYTES is also refused.
    let mut raw_over = Reference::of(7).encode();
    raw_over.extend_from_slice(over_limit_w.as_bytes());
    assert_eq!(raw_over.len(), layout::v42::MAX_SMALL_OBJECT_BYTES + 1);
    assert!(Reference::decode(&raw_over).is_err());

    // 5. Corrupt wire bytes (truncated varint, field tag 0, invalid wire type 6).
    for bad_tail in [&[0x80u8][..], &[0x00], &[0x0e], &[0x12, 0x05, 0x01]] {
        let mut raw = 42u32.to_le_bytes().to_vec();
        raw.extend_from_slice(bad_tail);
        assert!(Reference::decode(&raw).is_err(), "corrupt tail {bad_tail:?} accepted");
    }
}

/// Regression tests for review 1474 findings #6317–#6321 and #6323:
/// - #6317: storage-9 buckets never bypass their ratchet when reading v42 objects.
/// - #6318: `collector::collect` preserves `Passed.unknown` and `Usage.unknown`.
/// - #6319: nested v42 submessages in `Record` and `EpochState` preserve unknown fields.
/// - #6320: bucket checkpoint `TableFooter.unknown` survives `decode_under_with_key -> encode_kept_as`.
/// - #6321: repeated 2-byte empty submessages are refused by pre-allocation collection bounds.
/// - #6323: oversized checkpoint state returns `Err` instead of panicking in `encode_kept_as`.
#[test]
fn review_1474_regressions() {
    use crate::bucket::{Bucket as _, PutMode};
    use crate::testing::{Direct, SimBucket, ratchet_at};

    let make_unk = |tag: u32, label: &str| {
        let mut w = formats::proto::Writer::new();
        w.write_string_always(tag, label);
        formats::proto::UnknownFields::from_raw(w.as_bytes(), &[]).unwrap()
    };

    // --- #6319: nested v42 submessage unknown fields in Record and EpochState ---
    let u_made = make_unk(99, "made-extra");
    let u_origin = make_unk(99, "origin-extra");
    let u_kek = make_unk(99, "kek-extra");
    let u_dek = make_unk(99, "dek-extra");
    let u_inh = make_unk(99, "inh-extra");
    let u_inh_dek = make_unk(99, "inh-dek-extra");
    let u_ver = make_unk(99, "ver-extra");
    let u_fw = make_unk(99, "fw-extra");
    let u_aw = make_unk(99, "aw-extra");
    let u_sw = make_unk(99, "sw-extra");
    let u_swk = make_unk(99, "swk-extra");

    let parent_cell = CellId { tenant: 1, id: 1 };
    let origin = Origin { parent: parent_cell, at: 0, epoch: 1 };
    let mut rec = Record {
        format: 42,
        owner: 0x1111,
        made: Made::Clone(origin),
        kind: Some(CellKind::Disk),
        keks: vec![Kek { generation: 1, wrapped: Wrapped(vec![1, 2]) }],
        deks: vec![Dek { generation: 2, kek: 1, wrapped: Wrapped(vec![3, 4]) }],
        inherited: vec![InheritedDek {
            cell: parent_cell,
            dek: Dek { generation: 5, kek: 1, wrapped: Wrapped(vec![5, 6]) },
        }],
        epoch: 1,
        holder: 7,
        token: 1,
        swaps: 1,
        opened: Some(1),
        paths_from: 1,
        origin_paths_from: Some(1),
        nested_unknown: Some(Box::new(layout::RecordNestedUnknown {
            made: u_made.clone(),
            made_origin: u_origin.clone(),
            keks: std::collections::BTreeMap::from([(1, u_kek.clone())]),
            deks: std::collections::BTreeMap::from([(2, u_dek.clone())]),
            inherited: std::collections::BTreeMap::from([((parent_cell, 5), u_inh.clone())]),
            inherited_deks: std::collections::BTreeMap::from([(
                (parent_cell, 5),
                u_inh_dek.clone(),
            )]),
        })),
        ..Record::default()
    };
    assert!(rec.has_unknown());
    assert!(matches!(
        rec.encode_for_storage(layout::STORAGE_LOCAL_PUNCH_TAIL),
        Err(crate::Error::FormatGated { needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS, .. })
    ));
    let (_, rec_bytes) = rec.encode_for_storage(layout::STORAGE_KEEP_UNKNOWN_FIELDS).unwrap();
    let dec_rec = Record::decode(CELL, &rec_bytes).unwrap();
    assert_eq!(dec_rec.nested_unknown, rec.nested_unknown);

    let u_run = make_unk(99, "run-extra");
    let u_cp_pair = make_unk(99, "cp-pair-extra");
    let state = EpochState {
        format: 42,
        epoch: 2,
        n: 0,
        end: 3,
        runs: vec![(0, 1)],
        closed_end: 2,
        checkpoint: Some((1, 1)),
        versions: vec![Version { id: 77, at: 1, epoch: 1, shared: true }],
        dropped: vec![],
        fast_wal: Some(FastWal {
            fsync: Fsync::FastWal,
            active: Some(ActiveWal {
                epoch: 2,
                bucket: "memory:///wal".into(),
                shared: Some(layout::SharedWal {
                    host_incarnation: 9,
                    stream_epoch: 3,
                    start_seg: 0,
                    key: Some(layout::SharedWalKey {
                        dek_generation: 2,
                        wrapped: [0xaa; extent_keys::WRAPPED_LEN],
                    }),
                }),
            }),
        }),
        unknown: formats::proto::UnknownFields::new(),
        nested_unknown: Some(Box::new(layout::StateNestedUnknown {
            runs: std::collections::BTreeMap::from([((0, 1), u_run.clone())]),
            checkpoint: Some(((1, 1), u_cp_pair.clone())),
            versions: std::collections::BTreeMap::from([(77, u_ver.clone())]),
            fast_wal: u_fw.clone(),
            active_wal: u_aw.clone(),
            shared_wal: u_sw.clone(),
            shared_wal_key: u_swk.clone(),
        })),
    };
    assert!(state.has_unknown());
    assert!(matches!(
        state.encode_for_storage(layout::STORAGE_LOCAL_PUNCH_TAIL),
        Err(crate::Error::FormatGated { needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS, .. })
    ));
    let (_, state_bytes) = state.encode_for_storage(layout::STORAGE_KEEP_UNKNOWN_FIELDS).unwrap();
    let dec_state = EpochState::decode(CELL, 2, 0, &state_bytes).unwrap();
    assert_eq!(dec_state.nested_unknown, state.nested_unknown);

    // Round-trip through Head::joined -> Record::of / EpochState::of rewrite.
    rec.epoch = 2;
    let (_, rec2_bytes) = rec.encode_for_storage(layout::STORAGE_KEEP_UNKNOWN_FIELDS).unwrap();
    let dec_rec = Record::decode(CELL, &rec2_bytes).unwrap();
    let layout::Joined::Head(joined_head) =
        Head::joined(CELL, dec_rec, Some(dec_state)).unwrap()
    else {
        panic!("expected joined head");
    };
    let rewritten_rec = Record::of(&joined_head);
    let (_, rw_rec_bytes) =
        rewritten_rec.encode_for_storage(layout::STORAGE_KEEP_UNKNOWN_FIELDS).unwrap();
    assert_eq!(
        Record::decode(CELL, &rw_rec_bytes).unwrap().nested_unknown,
        rec.nested_unknown
    );
    let rewritten_state = EpochState::of(&joined_head, 2, 1);
    let (_, rw_state_bytes) =
        rewritten_state.encode_for_storage(layout::STORAGE_KEEP_UNKNOWN_FIELDS).unwrap();
    assert_eq!(
        EpochState::decode(CELL, 2, 1, &rw_state_bytes).unwrap().nested_unknown,
        state.nested_unknown
    );
    rec.nested_unknown = None;

    // --- #6357 & #6361: duplicate IDs and writer-side collection limits refused ---
    let mut dup_ver_state = EpochState {
        format: 42,
        epoch: 1,
        n: 0,
        end: 2,
        versions: vec![
            Version { id: 7, at: 0, epoch: 1, shared: false },
            Version { id: 7, at: 1, epoch: 1, shared: false },
        ],
        ..EpochState::default()
    };
    assert!(dup_ver_state.encode_for_storage(layout::STORAGE_KEEP_UNKNOWN_FIELDS).is_err());
    dup_ver_state.versions.clear();
    let mut dup_ver_wire = formats::proto::Writer::new();
    dup_ver_wire.write_uint64(1, 1);
    dup_ver_wire.write_uint64(3, 2);
    for at in [0u64, 1u64] {
        dup_ver_wire.write_message(7, |v| {
            v.write_uint64(1, 7);
            v.write_uint64(2, at);
            v.write_uint64(3, 1);
        });
    }
    let mut dup_ver_bytes = 42u32.to_le_bytes().to_vec();
    dup_ver_bytes.extend_from_slice(dup_ver_wire.as_bytes());
    assert!(EpochState::decode(CELL, 1, 0, &dup_ver_bytes).is_err());

    let mut too_many_keks = Record {
        format: 42,
        keks: (0..16_385u32)
            .map(|g| Kek { generation: g, wrapped: Wrapped(vec![1]) })
            .collect(),
        paths_from: 1,
        ..Record::default()
    };
    assert!(too_many_keks.encode_for_storage(layout::STORAGE_KEEP_UNKNOWN_FIELDS).is_err());
    too_many_keks.keks.clear();

    // --- #6320 & #6323: checkpoint TableFooter.unknown preservation & oversized Err (no panic) ---
    let dek = extent_keys::Secret::from_bytes(&[0x55; 32]);
    let key_id = extent_frame::KeyId { cell: CELL.id, generation: 1 };
    let mut cp_state = State::new(CELL);
    cp_state.next_sequence = 3;
    cp_state.unknown = make_unk(120, "state-extra");
    cp_state.footer_unknown = make_unk(121, "footer-extra");
    // Storage < 10 / format 41 refuses non-empty footer_unknown.
    assert!(matches!(
        checkpoint::encode_kept_as(&cp_state, (&dek, key_id), layout::FORMAT_STORAGE_V8),
        Err(crate::Error::FormatGated { needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS, .. })
    ));
    let (cp_bytes, _) =
        checkpoint::encode_kept_as(&cp_state, (&dek, key_id), FORMAT.current).unwrap();
    let keys_map =
        std::collections::HashMap::from([(key_id, extent_keys::Secret::from_bytes(&[0x55; 32]))]);
    let (dec_cp, _) =
        checkpoint::decode_under_with_key(&cp_bytes, &keys_map, Paths::NEW).unwrap();
    assert_eq!(dec_cp.unknown.as_bytes(), cp_state.unknown.as_bytes());
    assert_eq!(dec_cp.footer_unknown.as_bytes(), cp_state.footer_unknown.as_bytes());
    // Re-encode and verify raw TableFooter still carries tag 121.
    let (cp_rewritten, _) =
        checkpoint::encode_kept_as(&dec_cp, (&dek, key_id), FORMAT.current).unwrap();
    let raw_tf = TableFooter::decode(
        extent_frame::footer(&cp_rewritten, &keys_map).unwrap(),
        FORMAT,
    )
    .unwrap();
    assert_eq!(raw_tf.unknown.as_bytes(), cp_state.footer_unknown.as_bytes());

    // #6323: oversized checkpoint state returns Err instead of panicking.
    let mut huge_w = formats::proto::Writer::new();
    huge_w.write_bytes_always(200, &vec![0xab; layout::v42::MAX_OBJECT_BYTES + 64]);
    let mut huge_state = State::new(CELL);
    huge_state.unknown = formats::proto::UnknownFields::from_raw(huge_w.as_bytes(), &[]).unwrap();
    assert!(matches!(
        checkpoint::encode_kept_as(&huge_state, (&dek, key_id), FORMAT.current),
        Err(crate::Error::Corrupt(_))
    ));

    // --- #6321: pre-allocation collection bounds reject amplification inputs ---
    // Registry with 65,535 empty Entry messages (131 KiB wire payload).
    let mut reg_bomb = 42u32.to_le_bytes().to_vec();
    for _ in 0..=usize::from(u16::MAX) {
        reg_bomb.extend_from_slice(&[0x12, 0x00]); // tag 2 (buckets), len 0
    }
    assert!(identity::parse_registry(&reg_bomb).is_err());

    // Evidence units with MOST_UNITS + 1 empty Unit messages (131 KiB wire payload).
    let mut ev_bomb = Vec::with_capacity((evidence::MOST_UNITS + 1) * 2);
    for _ in 0..=evidence::MOST_UNITS {
        ev_bomb.extend_from_slice(&[0x0a, 0x00]); // tag 1 (unit), len 0
    }
    assert!(layout::v42::decode_evidence_units(&ev_bomb).is_err());

    // Record with 16,385 empty Kek messages (32 KiB wire payload).
    let mut rec_bomb = 42u32.to_le_bytes().to_vec();
    for _ in 0..16_385 {
        rec_bomb.extend_from_slice(&[0x22, 0x00]); // tag 4 (keks), len 0
    }
    assert!(Record::decode(CELL, &rec_bomb).is_err());

    // Bucket events (review 1479 #6359): repeated empty Event messages (tag 3 = 0x1a, len 0) fail
    // immediately, while a valid frozen v1 log with 524,289 sorted shredded_tenants (~1.6 MiB <
    // 4 MiB) stays 100% readable.
    let mut ev_log_body = Vec::with_capacity(200_000 * 2);
    for _ in 0..200_000 {
        ev_log_body.extend_from_slice(&[0x1a, 0x00]); // tag 3 (events), len 0
    }
    let mut ev_log = Vec::with_capacity(8 + ev_log_body.len());
    ev_log.extend_from_slice(b"CFEV");
    ev_log.extend_from_slice(&1u32.to_le_bytes());
    ev_log.extend_from_slice(&ev_log_body);
    assert!(crate::events::decode(&ev_log).is_err());

    let large_v1_log = crate::events::EventLog {
        latest_seq: 1,
        oldest_seq: 1,
        shredded_tenants: (1..=524_289u64).collect(),
        ..crate::events::EventLog::default()
    };
    let large_v1_bytes = crate::events::encode(&large_v1_log);
    assert!(large_v1_bytes.len() < crate::events::MAX_BYTES);
    let large_v1_decoded = crate::events::decode(&large_v1_bytes).unwrap();
    assert_eq!(large_v1_decoded.shredded_tenants.len(), 524_289);

    // #6360: checkpoint appendix writer enforces MAX_APPENDIX_ENTRIES (same as decoder).
    let oversized_appendix = vec![(1u64, 1u64, 4096u64); (layout::v42::MAX_OBJECT_BYTES / 24) + 1];
    assert!(layout::v42::encode_checkpoint_appendix(&oversized_appendix, FORMAT.current).is_err());

    // --- #6317 & #6318: storage-9 gate adherence + collector::collect unknown preservation ---
    futures::executor::block_on(async {
        let v9 = Direct(
            SimBucket::new().with_ratchet(ratchet_at(layout::STORAGE_LOCAL_PUNCH_TAIL)),
        );
        // 1. passed::take & passed::change on storage 9 with a v42 lease:
        //    - clean v42 lease -> rewritten as v41 (never v42)
        //    - v42 lease with unknown fields -> FormatGated (never bypasses ratchet)
        let mut clean_lease = collector_lease();
        clean_lease.until = 0;
        v9.put(&layout::collector_lease(CELL), clean_lease.encode().into(), PutMode::Create)
            .await
            .unwrap();
        let found_clean = crate::passed::found(&v9, CELL).await.unwrap();
        let taken_clean = crate::passed::take(
            &v9,
            CELL,
            found_clean,
            0x701,
            crate::collector::Holding { lease: 60_000, since: None },
        )
        .await
        .unwrap();
        let raw_after_take = v9.get(&layout::collector_lease(CELL)).await.unwrap();
        assert_eq!(
            u32::from_le_bytes(raw_after_take.bytes[..4].try_into().unwrap()),
            layout::FORMAT_STORAGE_V8
        );
        assert!(crate::passed::change(&v9, CELL, &taken_clean, |mut l| {
            l.until = 0;
            l
        })
        .await
        .unwrap());
        let raw_after_change = v9.get(&layout::collector_lease(CELL)).await.unwrap();
        assert_eq!(
            u32::from_le_bytes(raw_after_change.bytes[..4].try_into().unwrap()),
            layout::FORMAT_STORAGE_V8
        );

        let cell_unk = CellId { tenant: 1, id: 77 };
        let mut unk_lease = collector_lease();
        unk_lease.until = 0;
        unk_lease.unknown = make_unk(250, "lease-extra");
        v9.put(&layout::collector_lease(cell_unk), unk_lease.encode().into(), PutMode::Create)
            .await
            .unwrap();
        let found_unk = crate::passed::found(&v9, cell_unk).await.unwrap();
        assert!(matches!(
            crate::passed::take(
                &v9,
                cell_unk,
                found_unk,
                0x702,
                crate::collector::Holding { lease: 60_000, since: None },
            )
            .await,
            Err(crate::Error::FormatGated { needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS, .. })
        ));

        // 2. identity::add on storage 9 with a v42 root registry:
        //    - clean v42 registry -> rewritten as v41
        //    - v42 registry with unknown fields -> FormatGated
        let root_v9 = Direct(
            SimBucket::new().with_ratchet(ratchet_at(layout::STORAGE_LOCAL_PUNCH_TAIL)),
        );
        let member_v9 = Direct(
            SimBucket::new().with_ratchet(ratchet_at(layout::STORAGE_LOCAL_PUNCH_TAIL)),
        );
        let gates9 = crate::gates::Gates {
            storage: layout::STORAGE_LOCAL_PUNCH_TAIL,
            removed_fxfs: formats::gates::CURRENT_REMOVED_FXFS,
        };
        crate::gates::spread(gates9, &root_v9).await.unwrap();
        let root_id = Identity {
            format: 42,
            number: identity::ROOT,
            id: 0xbeef,
            unknown: formats::proto::UnknownFields::new(),
        };
        root_v9
            .put(layout::IDENTITY, root_id.encode().into(), PutMode::Create)
            .await
            .unwrap();
        let clean_reg = Registry {
            format: 42,
            version: 1,
            buckets: vec![Entry {
                number: identity::ROOT,
                id: 0xbeef,
                details: Details::default(),
                unknown: formats::proto::UnknownFields::new(),
            }],
            unknown: formats::proto::UnknownFields::new(),
        };
        root_v9
            .put(layout::BUCKETS, clean_reg.encode().into(), PutMode::Create)
            .await
            .unwrap();
        let (_, added_reg) = identity::add(
            &root_v9,
            &Details::default(),
            &member_v9,
            Details::default(),
        )
        .await
        .unwrap();
        assert_eq!(added_reg.format, layout::FORMAT_STORAGE_V8);
        let raw_reg = root_v9.get(layout::BUCKETS).await.unwrap();
        assert_eq!(
            u32::from_le_bytes(raw_reg.bytes[..4].try_into().unwrap()),
            layout::FORMAT_STORAGE_V8
        );

        let root_v9_unk = Direct(
            SimBucket::new().with_ratchet(ratchet_at(layout::STORAGE_LOCAL_PUNCH_TAIL)),
        );
        let member_v9_unk = Direct(
            SimBucket::new().with_ratchet(ratchet_at(layout::STORAGE_LOCAL_PUNCH_TAIL)),
        );
        crate::gates::spread(gates9, &root_v9_unk).await.unwrap();
        root_v9_unk
            .put(layout::IDENTITY, root_id.encode().into(), PutMode::Create)
            .await
            .unwrap();
        let mut unk_reg = clean_reg.clone();
        unk_reg.unknown = make_unk(251, "reg-extra");
        root_v9_unk
            .put(layout::BUCKETS, unk_reg.encode().into(), PutMode::Create)
            .await
            .unwrap();
        assert!(matches!(
            identity::add(&root_v9_unk, &Details::default(), &member_v9_unk, Details::default())
                .await,
            Err(crate::Error::FormatGated { needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS, .. })
        ));

        // 3. #6318: collector::collect preserves Passed.unknown and Usage.unknown across a pass.
        let v10 = Direct(SimBucket::new());
        let mut cell_head = Head {
            format: 42,
            owner: 0x4444,
            made: Made::Root,
            kind: Some(CellKind::Disk),
            keks: vec![Kek { generation: 1, wrapped: Wrapped(vec![1]) }],
            deks: vec![Dek { generation: 1, kek: 1, wrapped: Wrapped(vec![2]) }],
            epoch: 1,
            holder: 1,
            token: 1,
            swaps: 1,
            opened: Some(1),
            paths: Paths::NEW,
            ..Head::default()
        };
        let (_, h_bytes) = Record::of(&cell_head)
            .encode_for_storage(layout::STORAGE_KEEP_UNKNOWN_FIELDS)
            .unwrap();
        v10.put(&layout::head(CELL), h_bytes.into(), PutMode::Create).await.unwrap();
        let s_init = EpochState::of(&cell_head, 1, 0);
        crate::states::create(&v10, CELL, &s_init).await.unwrap();
        cell_head.swaps = 1;

        let u_lease = make_unk(260, "col-lease-extra");
        let u_passed = make_unk(261, "col-passed-extra");
        let u_usage = make_unk(262, "col-usage-extra");
        let mut seed_lease = collector_lease();
        seed_lease.until = 0; // expired so collector::collect takes and runs a pass
        seed_lease.unknown = u_lease.clone();
        if let Some(p) = &mut seed_lease.passed {
            p.unknown = u_passed.clone();
            p.usage.unknown = u_usage.clone();
        }
        v10.put(&layout::collector_lease(CELL), seed_lease.encode().into(), PutMode::Create)
            .await
            .unwrap();

        let _ = crate::collector::collect(&v10, 0x9999).await.unwrap();
        let after_collect = crate::passed::read(&v10, CELL).await.unwrap().unwrap();
        assert_eq!(after_collect.unknown.as_bytes(), u_lease.as_bytes());
        let after_passed = after_collect.passed.expect("collector pass wrote Passed");
        assert_eq!(after_passed.unknown.as_bytes(), u_passed.as_bytes());
        assert_eq!(after_passed.usage.unknown.as_bytes(), u_usage.as_bytes());

        // 4. Review 1479 #6355: head::take and states::create on storage 9 with a v42 record/state
        //    must honor the storage-9 gate (writing v41 when clean, returning FormatGated when
        //    unknown fields are present).
        let cell_r9 = CellId { tenant: 1, id: 88 };
        let clean_v42_head = Head {
            format: 42,
            owner: 0x6666,
            made: Made::Root,
            kind: Some(CellKind::Disk),
            keks: vec![Kek { generation: 1, wrapped: Wrapped(vec![1]) }],
            deks: vec![Dek { generation: 1, kek: 1, wrapped: Wrapped(vec![2]) }],
            epoch: 1,
            holder: 1,
            token: 1,
            swaps: 1,
            opened: Some(1),
            paths: Paths::NEW,
            ..Head::default()
        };
        let (_, clean_r_bytes) = Record::of(&clean_v42_head)
            .encode_for_storage(layout::STORAGE_KEEP_UNKNOWN_FIELDS)
            .unwrap();
        v9.put(&layout::head(cell_r9), clean_r_bytes.into(), PutMode::Create).await.unwrap();
        let found_r9 = crate::head::read(&v9, cell_r9).await.unwrap();
        let held_r9 = crate::head::take(
            &v9,
            cell_r9,
            found_r9,
            &crate::head::Taking {
                token: 2,
                holder: 2,
                kind: Some(CellKind::Disk),
                ..crate::head::Taking::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(held_r9.head.format, layout::FORMAT_STORAGE_V8);
        let raw_head_r9 = v9.get(&layout::head(cell_r9)).await.unwrap();
        assert_eq!(
            u32::from_le_bytes(raw_head_r9.bytes[..4].try_into().unwrap()),
            layout::FORMAT_STORAGE_V8
        );
        let clean_s9 = EpochState::of(&held_r9.head, 2, 0);
        crate::states::create(&v9, cell_r9, &clean_s9).await.unwrap();
        let raw_s9 = v9.get(&layout::state(cell_r9, 2, 0)).await.unwrap();
        assert_eq!(
            u32::from_le_bytes(raw_s9.bytes[..4].try_into().unwrap()),
            layout::FORMAT_STORAGE_V8
        );
        let mut unk_s9 = EpochState::of(&held_r9.head, 2, 1);
        unk_s9.unknown = make_unk(270, "state-gated");
        assert!(matches!(
            crate::states::create(&v9, cell_r9, &unk_s9).await,
            Err(crate::Error::FormatGated { needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS, .. })
        ));
    });
}
