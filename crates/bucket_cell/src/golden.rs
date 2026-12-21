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
        keks: vec![Kek {
            generation: 1,
            wrapped: Wrapped(vec![1, 2, 3, 4]),
            unknown: extent_frame::UnknownFields::new(),
        }],
        shredded: false,
        deks: vec![Dek {
            generation: 1,
            kek: 1,
            wrapped: Wrapped(vec![5, 6, 7, 8]),
            unknown: extent_frame::UnknownFields::new(),
        }],
        inherited: vec![InheritedDek {
            cell: PARENT,
            dek: Dek {
                generation: 2,
                kek: 1,
                wrapped: Wrapped(vec![9, 10]),
                unknown: extent_frame::UnknownFields::new(),
            },
            unknown: extent_frame::UnknownFields::new(),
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
/// `SharedWal` coordinates and pre-floor storage gates.
#[test]
fn epoch_state_validates_shared_wal_and_storage_gates() {
    let keyed = head_keyed_shared_fast_wal();
    let state = EpochState::of(&keyed, 4, 1);
    let decoded = EpochState::decode(CELL, 4, 1, &state.encode()).unwrap();
    assert_eq!(decoded.fast_wal, keyed.fast_wal);
    for gated in 1u32..formats::gates::OLDEST_STORAGE {
        assert!(matches!(
            state.encode_for_storage(gated),
            Err(crate::Error::Gates(formats::GateError::IncompatibleGate { knob: "storage", .. }))
        ));
    }
    for gated in formats::gates::OLDEST_STORAGE..formats::gates::OLDEST_WRITABLE_STORAGE {
        assert!(matches!(
            state.encode_for_storage(gated),
            Err(crate::Error::Gates(formats::GateError::BelowWriteFloor { .. }))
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

/// Checks format 39 records and states convert cleanly to format 40+ (`wal: None`), while
/// `encode_for_storage` refuses storage levels below `OLDEST_WRITABLE_STORAGE` and writes format 41
/// for both writable storage levels (board 18791).
#[test]
fn v39_records_convert_and_encode_enforces_write_floor() {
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
    let state = EpochState::of(&head_root(), 4, 1);
    for below in formats::gates::OLDEST_STORAGE..formats::gates::OLDEST_WRITABLE_STORAGE {
        assert!(matches!(
            wal_rec.encode_for_storage(below),
            Err(crate::Error::Gates(formats::GateError::BelowWriteFloor { gated, floor }))
                if gated == below && floor == formats::gates::OLDEST_WRITABLE_STORAGE
        ));
        assert!(matches!(
            state.encode_for_storage(below),
            Err(crate::Error::Gates(formats::GateError::BelowWriteFloor { gated, floor }))
                if gated == below && floor == formats::gates::OLDEST_WRITABLE_STORAGE
        ));
    }
    for (writable, expected_fmt) in [
        (formats::gates::OLDEST_WRITABLE_STORAGE, 44u32),
        (formats::gates::CURRENT_STORAGE, FORMAT.current),
    ] {
        let (fmt, bytes) = wal_rec.encode_for_storage(writable).unwrap();
        assert_eq!(fmt, expected_fmt);
        let decoded = Record::decode(CELL, &bytes).unwrap();
        assert_eq!(decoded.format, expected_fmt);
        assert_eq!(decoded.level, Some(Fsync::Wal));
        assert_eq!(decoded.wal, Some(GOLDEN_WAL_UUID));

        let (sfmt, sbytes) = state.encode_for_storage(writable).unwrap();
        assert_eq!(sfmt, expected_fmt);
        assert_eq!(EpochState::decode(CELL, 4, 1, &sbytes).unwrap().format, expected_fmt);
    }
}

/// Checks format 40 records and states remain readable at format 42+, and expiring GC `ReaderPin`
/// creation works at the write floor and is refused below it (board 16957, board 18791).
#[test]
fn v40_records_convert_and_reader_pins_work_at_write_floor() {
    let cases = formats::golden::cases(FORMAT, env!("CARGO_MANIFEST_DIR"), 40);
    for (name, bytes) in cases {
        if name.starts_with("head-") {
            let decoded = Record::decode(CELL, &bytes).unwrap();
            assert_eq!(decoded.format, 40, "{name}");
        } else if name.starts_with("state-") {
            let raw: EpochState = layout::decode(&bytes).unwrap();
            let decoded = EpochState::decode(CELL, raw.epoch, raw.n, &bytes).unwrap();
            assert_eq!(decoded.format, 40, "{name}");
        }
    }

    let wal_rec = Record::of(&Head { paths: Paths::NEW, ..head_wal() });
    let (fmt_floor, bytes_floor) =
        wal_rec.encode_for_storage(formats::gates::OLDEST_WRITABLE_STORAGE).unwrap();
    assert_eq!(fmt_floor, 44);
    assert_eq!(Record::decode(CELL, &bytes_floor).unwrap().format, 44);

    futures::executor::block_on(async {
        let base = crate::testing::SimBucket::new();
        let below = formats::gates::OLDEST_WRITABLE_STORAGE - 1;
        let v7 = crate::testing::Direct(base.with_ratchet(crate::testing::ratchet_at(below)));
        let err = crate::reader_pin::ReaderPin::acquire(&v7, CELL, 0)
            .await
            .expect_err("storage below write floor must refuse ReaderPin::acquire");
        assert!(
            matches!(
                err,
                crate::Error::Gates(formats::GateError::BelowWriteFloor {
                    gated,
                    floor: formats::gates::OLDEST_WRITABLE_STORAGE,
                }) if gated == below
            ),
            "unexpected error for below-floor ReaderPin::acquire: {err:?}"
        );
        let v8 = crate::testing::Direct(
            base.with_ratchet(crate::testing::ratchet_at(formats::gates::OLDEST_WRITABLE_STORAGE)),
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
        passed: Some(Passed::new(Some([0xaa; 32]), Usage { measured: 1_700_000_000_000, kinds })),
        unknown: extent_frame::UnknownFields::new(),
    }
}

fn identity_obj() -> Identity {
    Identity {
        format: FORMAT.current,
        number: 3,
        id: 0xdead_beef_cafe_0003,
        unknown: extent_frame::UnknownFields::new(),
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
                },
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
                },
            },
        ],
        unknown: layout::v45::RegistryLeftovers::new(),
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
            unknown: extent_frame::segment::ContentsLeftovers::new(),
        },
        unknown: extent_frame::UnknownFields::new(),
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
    state.begun = Some(Begun::new(
        layout::tag(4, 13),
        vec![(
            ExtentId::new(CELL.id, 14),
            Location { key: layout::flat::segment(CELL, 9, 4).into(), offset: 4096, len: 8192 },
        )],
    ));
    TableFooter {
        rest: checkpoint::encode_state_as(&state, FORMAT.current).expect("checkpoint state"),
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
        unknown: table::TableFooterLeftovers::new(),
    }
}

fn evidence_key() -> String {
    layout::evidence(PARENT, 7, 5, 0x2a)
}

fn evidence_footer() -> evidence::Footer {
    evidence::Footer {
        format: FORMAT.current,
        key: evidence_key(),
        unknown: extent_frame::UnknownFields::new(),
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
            ("head-transfer", record(head_transfer())),
            (
                "head-transfer-accepted",
                record({
                    let mut head = head_transfer();
                    head.transfer = Some(head.transfer.unwrap().decided(layout::Decision::Accept));
                    head
                }),
            ),
            ("head-ephemeral", record(head_ephemeral())),
            ("head-ephemeral-transfer", record(head_ephemeral_transfer())),
            ("head-peer-wal", record(head_peer_wal())),
            ("state-root", EpochState::of(&head_root(), 4, 2).encode()),
            ("state-first", EpochState::of(&head_root(), 5, 0).encode()),
            ("state-fast-wal", EpochState::of(&head_fast_wal(), 3, 0).encode()),
            ("state-shared-fast-wal", EpochState::of(&head_shared_fast_wal(), 4, 1).encode()),
            (
                "state-keyed-shared-fast-wal",
                EpochState::of(&head_keyed_shared_fast_wal(), 4, 1).encode(),
            ),
            ("collector-lease", collector_lease().encode_bytes().unwrap()),
            ("identity", identity_obj().encode_bytes().unwrap()),
            ("registry", registry_obj().encode_bytes().unwrap()),
            ("reference", Reference::of(0x77).encode_bytes().unwrap()),
            ("retired", Retired::now().encode_bytes().unwrap()),
            ("mirror", Mirror::now().encode_bytes().unwrap()),
            ("mirror-copying", Mirror::copying(0x42).encode_bytes().unwrap()),
            ("objectid", BlockTaker::of(0x88).encode_bytes().unwrap()),
            ("segment-footer", layout::encode_segment_footer(&segment_footer())),
            ("own-extent-footer", layout::own_extent_footer(ExtentId::new(CELL.id, 42))),
            ("checkpoint-footer", table::encode_footer(&checkpoint_table_footer(), FORMAT.current)),
            ("checkpoint-appendix", checkpoint::encode_appendix(&[(8, 4, 4096), (9, 4, 8192)])),
            ("evidence-footer", evidence_footer().encode_bytes().unwrap()),
            ("evidence-units", layout::v45::encode_evidence_units(&evidence_units())),
            ("keys", grammar_keys().join("\n").into_bytes()),
        ]
    }

    fn written(version: u32, case: &str, bytes: &[u8]) -> Result<String, String> {
        let strip_empty_unknown = |s: String| -> String {
            // Frozen bincode versions (39..=44) predate `#[serde(skip)] *unknown` fields.
            // Strip only empty `unknown`/`*_unknown` fields for <= 44 so frozen `.txt` golden
            // snapshots remain untouched.
            let mut out = Vec::new();
            let lines: Vec<&str> = s.lines().collect();
            let mut i = 0;
            while i < lines.len() {
                let trimmed = lines[i].trim();
                if (trimmed.ends_with("unknown: UnknownFieldList {")
                    && i + 2 < lines.len()
                    && lines[i + 1].trim() == "fields: {},"
                    && lines[i + 2].trim() == "},")
                    || (trimmed.starts_with("unknown: ")
                        && trimmed.ends_with("Leftovers(")
                        && i + 2 < lines.len()
                        && lines[i + 1].trim() == "None,"
                        && lines[i + 2].trim() == "),")
                {
                    i += 3;
                    continue;
                }
                if trimmed.ends_with("_unknown: {},") {
                    i += 1;
                    continue;
                }
                out.push(lines[i]);
                i += 1;
            }
            let trailing_nl = s.ends_with('\n');
            let mut joined = out.join("\n");
            if trailing_nl {
                joined.push('\n');
            }
            joined
        };
        let format_v45_golden = |s: String| -> String {
            // Match the committed v45 `.txt` snapshots (which predate boxing nested wire
            // leftovers into single-pointer `*Leftovers` fields) without touching `formats/`.
            // Only empty `*Leftovers(None)` expand; non-empty leftovers remain unexpanded and
            // fail the golden comparison.
            let push_empty_list = |out: &mut Vec<String>, indent: &str, name: &str| {
                out.push(format!("{indent}{name}: UnknownFieldList {{"));
                out.push(format!("{indent}    fields: {{}},"));
                out.push(format!("{indent}}},"));
            };
            let mut out: Vec<String> = Vec::new();
            let lines: Vec<&str> = s.lines().collect();
            let mut structs: Vec<(usize, &str)> = Vec::new();
            let mut i = 0;
            while i < lines.len() {
                let line = lines[i];
                let indent_len = line.len() - line.trim_start().len();
                let indent = &line[..indent_len];
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("unknown: ")
                    && let Some(kind) = rest.strip_suffix("Leftovers(")
                    && i + 2 < lines.len()
                    && lines[i + 1].trim() == "None,"
                    && lines[i + 2].trim() == "),"
                {
                    match kind {
                        "Record" => {
                            push_empty_list(&mut out, indent, "unknown");
                            push_empty_list(&mut out, indent, "made_unknown");
                            push_empty_list(&mut out, indent, "made_variant_unknown");
                            push_empty_list(&mut out, indent, "origin_unknown");
                        }
                        "EpochState" => {
                            push_empty_list(&mut out, indent, "unknown");
                            push_empty_list(&mut out, indent, "checkpoint_unknown");
                            out.push(format!("{indent}versions_unknown: {{}},"));
                        }
                        "Contents" => {
                            push_empty_list(&mut out, indent, "unknown");
                            out.push(format!("{indent}versions_unknown: {{}},"));
                        }
                        "State" => {
                            push_empty_list(&mut out, indent, "unknown");
                            push_empty_list(&mut out, indent, "footer_unknown");
                            push_empty_list(&mut out, indent, "table_appendix_unknown");
                            push_empty_list(&mut out, indent, "appendix_unknown");
                        }
                        "Passed" | "Registry" | "TableFooter" => {
                            push_empty_list(&mut out, indent, "unknown");
                        }
                        _ => {
                            out.push(line.to_owned());
                            out.push(lines[i + 1].to_owned());
                            out.push(lines[i + 2].to_owned());
                        }
                    }
                    i += 3;
                    continue;
                }
                if (trimmed == "}," || trimmed == "}")
                    && structs.last().is_some_and(|&(d, _)| d == indent_len)
                {
                    let (_, name) = structs.pop().unwrap();
                    let field_indent = format!("{indent}    ");
                    match name {
                        "WalPeer" | "FastWal" | "Details" | "Entry" | "Continued" | "Block"
                        | "Appendix" => {
                            push_empty_list(&mut out, &field_indent, "unknown");
                        }
                        "ActiveWal" => {
                            push_empty_list(&mut out, &field_indent, "unknown");
                            push_empty_list(&mut out, &field_indent, "shared_unknown");
                            push_empty_list(&mut out, &field_indent, "shared_key_unknown");
                        }
                        "Usage" => {
                            push_empty_list(&mut out, &field_indent, "unknown");
                            out.push(format!("{field_indent}kind_unknown: {{}},"));
                        }
                        _ => {}
                    }
                }
                if let Some(before_brace) = trimmed.strip_suffix(" {") {
                    let name = before_brace.rsplit_once(": ").map_or(before_brace, |(_, n)| n);
                    structs.push((indent_len, name));
                }
                out.push(line.to_owned());
                i += 1;
            }
            let trailing_nl = s.ends_with('\n');
            let mut joined = out.join("\n");
            if trailing_nl {
                joined.push('\n');
            }
            joined
        };
        match version {
            39 => match case {
                "head-root" | "head-forking" | "head-clone" | "head-promoting" | "head-disk"
                | "head-legacy" | "head-made" => {
                    let record: layout::v39::Record =
                        layout::decode(bytes).map_err(|err| err.to_string())?;
                    if record.format != 39 {
                        return Err(format!("expected format 39 record, got {}", record.format));
                    }
                    Ok(strip_empty_unknown(format!("{record:#?}")))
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
                    Ok(strip_empty_unknown(format!("{state:#?}")))
                }
                _ => Self::read_as(case, bytes, Some(39)).map(strip_empty_unknown),
            },
            40 | 41 if case.starts_with("head-") => {
                let record: layout::v41::Record =
                    layout::decode(bytes).map_err(|e| e.to_string())?;
                Ok(strip_empty_unknown(format!("{record:#?}")))
            }
            42 if case.starts_with("head-") => {
                let record: layout::v42::Record =
                    layout::decode(bytes).map_err(|e| e.to_string())?;
                Ok(strip_empty_unknown(format!("{record:#?}")))
            }
            43 if case.starts_with("head-") => {
                let record: layout::v43::Record =
                    layout::decode(bytes).map_err(|e| e.to_string())?;
                Ok(strip_empty_unknown(format!("{record:#?}")))
            }
            40..=44 => Self::read_as(case, bytes, Some(version)).map(strip_empty_unknown),
            45 => Self::read_as(case, bytes, Some(45)).map(format_v45_golden),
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
            42 => layout::v42::Record::fingerprint(),
            43 => layout::v43::Record::fingerprint(),
            44 => Record::fingerprint(),
            // v45+ uses self-describing Protobuf wire encoding, not bincode.
            _ => return None,
        };
        let mirror = match version {
            39..=44 => Mirror::fingerprint(),
            _ => return None,
        };
        let states = match version {
            39 => vec![format!("EpochState = {}", layout::v39::EpochState::fingerprint())],
            40..=44 => vec![format!("EpochState = {}", EpochState::fingerprint())],
            _ => Vec::new(),
        };
        Some(
            [
                format!("Head = {head}"),
                format!("CollectorLease = {}", CollectorLease::fingerprint()),
                format!("Identity = {}", Identity::fingerprint()),
                format!("Registry = {}", Registry::fingerprint()),
                format!("Reference = {}", Reference::fingerprint()),
                format!("Retired = {}", Retired::fingerprint()),
                format!("Mirror = {mirror}"),
                format!("BlockTaker = {}", BlockTaker::fingerprint()),
                format!("Footer = {}", Footer::fingerprint()),
                format!("OwnExtent = {}", ExtentId::fingerprint()),
                format!("TableFooter = {}", TableFooter::fingerprint()),
                format!("State = {}", State::fingerprint()),
                format!("EvidenceFooter = {}", evidence::Footer::fingerprint()),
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
            | "head-transfer-accepted"
            | "head-transfer"
            | "head-ephemeral"
            | "head-ephemeral-transfer"
            | "head-peer-wal"
            | "head-wal-clear" => {
                fmt(Record::decode(CELL, bytes).map(|record| format!("{record:#?}")))
            }
            "state-root"
            | "state-first"
            | "state-fast-wal"
            | "state-shared-fast-wal"
            | "state-keyed-shared-fast-wal" => {
                let fmt_ver: u32 =
                    layout::decode(bytes.get(..4).unwrap_or(bytes)).map_err(|e| e.to_string())?;
                let fmt_ver = FORMAT.check(fmt_ver).map_err(|e| e.to_string())?;
                let (epoch, n) = if fmt_ver >= layout::v45::PROTO_MIN_VERSION {
                    let s = layout::v45::decode_epoch_state(fmt_ver, bytes)
                        .map_err(|e| e.to_string())?;
                    (s.epoch, s.n)
                } else {
                    let s: EpochState = layout::decode(bytes).map_err(|e| e.to_string())?;
                    (s.epoch, s.n)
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
                let res = if version.is_some_and(|v| v >= layout::v45::PROTO_MIN_VERSION) {
                    layout::v45::decode_evidence_units(bytes)
                } else if version.is_some() {
                    layout::decode::<Vec<Unit>>(bytes)
                } else {
                    layout::decode::<Vec<Unit>>(bytes)
                        .or_else(|_| layout::v45::decode_evidence_units(bytes))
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

fn head_transfer() -> Head {
    let mut target_wal = GOLDEN_WAL_UUID;
    target_wal[15] ^= 1;
    Head {
        kind: Some(CellKind::Disk),
        transfer: Some(layout::Transfer::new(
            [7; 16],
            vec![(CELL.id, 1)],
            0x22,
            4,
            Some(target_wal),
        )),
        token: 3,
        swaps: 3,
        ..head_wal_attached()
    }
}

fn head_ephemeral() -> Head {
    let origin = Origin { parent: PARENT, at: 11, epoch: 2 };
    Head {
        format: FORMAT.current,
        owner: 0xbeef_0043,
        made: Made::Clone(origin),
        kind: Some(CellKind::Disk),
        ephemeral_owner: Some(0xfeed_face_0001),
        ..Head::default()
    }
}

fn head_ephemeral_transfer() -> Head {
    Head {
        swaps: 2,
        transfer: Some(layout::Transfer::new(
            [9; 16],
            vec![(CELL.id, 1)],
            0xfeed_face_0002,
            0,
            None,
        )),
        ..head_ephemeral()
    }
}

fn head_peer_wal() -> Head {
    Head {
        format: FORMAT.current,
        level: Some(layout::Fsync::Wal),
        wal: None,
        wal_peer: Some(layout::WalPeer {
            epoch: 1,
            incarnation: GOLDEN_WAL_UUID,
            addr: "10.0.1.42:9100".to_owned(),
        }),
        ..head_wal()
    }
}

#[test]
fn wal_peer_rejects_illegal_combinations_and_gates_at_write_floor() {
    let base = Record::of(&Head { paths: Paths::NEW, ..head_peer_wal() });
    for storage in 1..formats::gates::OLDEST_STORAGE {
        assert!(matches!(
            base.encode_for_storage(storage),
            Err(crate::Error::Gates(formats::GateError::IncompatibleGate { knob: "storage", .. }))
        ));
    }
    for storage in formats::gates::OLDEST_STORAGE..formats::gates::OLDEST_WRITABLE_STORAGE {
        assert!(matches!(
            base.encode_for_storage(storage),
            Err(crate::Error::Gates(formats::GateError::BelowWriteFloor { gated, floor }))
                if gated == storage && floor == formats::gates::OLDEST_WRITABLE_STORAGE
        ));
    }
    let (fmt12, bytes12) = base.encode_for_storage(layout::STORAGE_PEER_WAL).unwrap();
    assert_eq!(fmt12, 44);
    assert_eq!(Record::decode(CELL, &bytes12).unwrap(), Record { format: 44, ..base.clone() });

    let (fmt13, bytes13) = base.encode_for_storage(layout::STORAGE_KEEP_UNKNOWN_FIELDS).unwrap();
    assert_eq!(fmt13, 45);
    assert_eq!(Record::decode(CELL, &bytes13).unwrap(), base);

    // Illegal combinations must be rejected at decode (both v44 bincode and v45 Protobuf).
    let peer = base.wal_peer.clone().unwrap();
    let mut bad_uuid = GOLDEN_WAL_UUID;
    bad_uuid[6] = 0x40; // UUIDv4, not UUIDv7
    let bad_records = [
        Record { epoch: 0, ..base.clone() },
        Record { epoch: Head::FINAL, ..base.clone() },
        Record { shredded: true, ..base.clone() },
        Record { promoting: Some(7), ..base.clone() },
        Record { ephemeral_owner: Some(7), ..base.clone() },
        Record { wal: Some(GOLDEN_WAL_UUID), ..base.clone() },
        Record { wal_peer: Some(layout::WalPeer { epoch: 0, ..peer.clone() }), ..base.clone() },
        Record {
            wal_peer: Some(layout::WalPeer { epoch: base.epoch + 1, ..peer.clone() }),
            ..base.clone()
        },
        Record {
            wal_peer: Some(layout::WalPeer { incarnation: bad_uuid, ..peer.clone() }),
            ..base.clone()
        },
        Record {
            wal_peer: Some(layout::WalPeer { addr: String::new(), ..peer.clone() }),
            ..base.clone()
        },
        Record {
            wal_peer: Some(layout::WalPeer {
                addr: "a".repeat(layout::MAX_WAL_PEER_ADDR_LEN + 1),
                ..peer.clone()
            }),
            ..base.clone()
        },
        Record {
            wal_peer: Some(layout::WalPeer { addr: "10.0.1.42:9100\n".to_owned(), ..peer }),
            ..base.clone()
        },
    ];
    for bad in bad_records {
        assert!(
            Record::decode(CELL, &layout::encode(&Record { format: 44, ..bad.clone() })).is_err(),
            "accepted v44 {bad:?}"
        );
        assert!(Record::decode(CELL, &bad.encode()).is_err(), "accepted v45 {bad:?}");
    }
}

#[test]
fn ephemeral_owner_rejects_illegal_combinations_and_gates_at_write_floor() {
    let base = Record::of(&Head { paths: Paths::NEW, ..head_ephemeral() });
    for storage in 1..formats::gates::OLDEST_STORAGE {
        assert!(matches!(
            base.encode_for_storage(storage),
            Err(crate::Error::Gates(formats::GateError::IncompatibleGate { knob: "storage", .. }))
        ));
    }
    for storage in formats::gates::OLDEST_STORAGE..formats::gates::OLDEST_WRITABLE_STORAGE {
        assert!(matches!(
            base.encode_for_storage(storage),
            Err(crate::Error::Gates(formats::GateError::BelowWriteFloor { gated, floor }))
                if gated == storage && floor == formats::gates::OLDEST_WRITABLE_STORAGE
        ));
    }
    let (fmt, bytes) = base.encode_for_storage(layout::STORAGE_PEER_WAL).unwrap();
    assert_eq!(fmt, 44);
    assert_eq!(Record::decode(CELL, &bytes).unwrap(), Record { format: 44, ..base.clone() });

    let xfer = Record::of(&Head { paths: Paths::NEW, ..head_ephemeral_transfer() });
    let (fmt, bytes) = xfer.encode_for_storage(layout::STORAGE_KEEP_UNKNOWN_FIELDS).unwrap();
    assert_eq!(fmt, 45);
    assert_eq!(Record::decode(CELL, &bytes).unwrap(), xfer);

    // Illegal combinations must be rejected at decode.
    let bad_records = [
        Record { ephemeral_owner: Some(0), ..base.clone() },
        Record { epoch: 1, ..base.clone() },
        Record { epoch: Head::FINAL, ..base.clone() },
        Record { promoting: Some(0xfeed_face_0001), ..base.clone() },
        Record { shredded: true, ..base.clone() },
        Record { wal: Some(GOLDEN_WAL_UUID), ..base.clone() },
        Record { holder: 1, ..base.clone() },
        Record { token: 1, ..base.clone() },
        Record { made: Made::Own, ..base.clone() },
        Record {
            transfer: Some(layout::Transfer::new(
                [9; 16],
                vec![(CELL.id, 1)],
                0xfeed_face_0001,
                0,
                None,
            )),
            swaps: 2,
            ..base.clone()
        },
        Record {
            transfer: Some(layout::Transfer::new(
                [9; 16],
                vec![(CELL.id, 1)],
                0xfeed_face_0002,
                1,
                None,
            )),
            swaps: 2,
            ..base.clone()
        },
        Record {
            transfer: Some(layout::Transfer::new(
                [9; 16],
                vec![(CELL.id, 1)],
                0xfeed_face_0002,
                0,
                Some(GOLDEN_WAL_UUID),
            )),
            swaps: 2,
            ..base.clone()
        },
    ];
    for bad in bad_records {
        assert!(
            Record::decode(CELL, &layout::encode(&Record { format: 44, ..bad.clone() })).is_err(),
            "accepted v44 {bad:?}"
        );
        assert!(Record::decode(CELL, &bad.encode()).is_err(), "accepted v45 {bad:?}");
    }
    let state = EpochState { epoch: 0, end: 1, ..EpochState::default() };
    assert!(Head::joined(CELL, base, Some(state)).is_err());
}

#[test]
fn transfer_rejects_illegal_owners_and_downlevel_encoders() {
    let head = Head { paths: Paths::NEW, ..head_transfer() };
    let record = Record::of(&head);
    for storage in 1..formats::gates::OLDEST_STORAGE {
        assert!(matches!(
            record.encode_for_storage(storage),
            Err(crate::Error::Gates(formats::GateError::IncompatibleGate { knob: "storage", .. }))
        ));
    }
    for storage in formats::gates::OLDEST_STORAGE..formats::gates::OLDEST_WRITABLE_STORAGE {
        assert!(matches!(
            record.encode_for_storage(storage),
            Err(crate::Error::Gates(formats::GateError::BelowWriteFloor { gated, floor }))
                if gated == storage && floor == formats::gates::OLDEST_WRITABLE_STORAGE
        ));
    }
    let (fmt12, bytes12) = record.encode_for_storage(12).unwrap();
    assert_eq!(fmt12, 44);
    assert_eq!(Record::decode(CELL, &bytes12).unwrap(), Record { format: 44, ..record.clone() });
    let (fmt13, bytes13) = record.encode_for_storage(13).unwrap();
    assert_eq!(fmt13, 45);
    assert_eq!(Record::decode(CELL, &bytes13).unwrap(), record);
    for invalid in [
        layout::Transfer::new([0; 16], vec![(CELL.id, 1)], 22, 4, Some(layout::new_wal_uuid_v7())),
        layout::Transfer::new(
            [1; 16],
            vec![(CELL.id, 1)],
            record.holder,
            4,
            Some(layout::new_wal_uuid_v7()),
        ),
        layout::Transfer::new(
            [1; 16],
            vec![(CELL.id, 1)],
            22,
            record.token,
            Some(layout::new_wal_uuid_v7()),
        ),
        layout::Transfer::new([1; 16], vec![(CELL.id, 1)], 22, 4, Some(GOLDEN_WAL_UUID)),
        layout::Transfer::new([1; 16], vec![(CELL.id, 1)], 22, 4, Some([0; 16])),
        layout::Transfer::new([1; 16], vec![(CELL.id, 1)], 22, 4, None),
    ] {
        let bad = Record { transfer: Some(invalid), ..record.clone() };
        assert!(bad.encode_for_storage(12).is_err());
        assert!(bad.encode_for_storage(13).is_err());
        assert!(Record::decode(CELL, &bad.encode()).is_err());
    }
}

#[test]
fn transfer_reserves_room_for_either_decision_with_unknown_fields() {
    let record = Record::of(&Head { paths: Paths::NEW, ..head_transfer() });
    let plan = record.transfer.as_ref().unwrap();
    let encoded = serde_json::to_value(plan).unwrap();
    let mut fields: serde_json::Value = serde_json::from_str(encoded.as_str().unwrap()).unwrap();
    fields["extension"] = "".into();
    let base = serde_json::to_string(&fields).unwrap().len();
    for len in 4091..=4097 {
        fields["extension"] = "x".repeat(len - base).into();
        let wire = layout::encode(&fields.to_string());
        let transfer: layout::Transfer = match layout::decode(&wire) {
            Ok(t) => t,
            Err(_) if len > 4096 => continue,
            Err(err) => panic!("{err}"),
        };
        let pending = Record { transfer: Some(transfer.clone()), ..record.clone() };
        if len > 4092 {
            assert!(pending.encode_for_storage(12).is_err(), "accepted {len} bytes");
            assert!(pending.encode_for_storage(13).is_err(), "accepted {len} bytes");
            assert!(Record::decode(CELL, &pending.encode()).is_err());
        } else {
            let (_, bytes12) = pending.encode_for_storage(12).unwrap();
            assert_eq!(
                Record::decode(CELL, &bytes12).unwrap(),
                Record { format: 44, ..pending.clone() }
            );
            let (_, bytes13) = pending.encode_for_storage(13).unwrap();
            assert_eq!(Record::decode(CELL, &bytes13).unwrap(), pending);
        }
        for (decision, extra) in [(layout::Decision::Accept, 4), (layout::Decision::Abort, 3)] {
            let decided = Record { transfer: Some(transfer.decided(decision)), ..record.clone() };
            if len + extra > 4096 {
                assert!(decided.encode_for_storage(12).is_err());
                assert!(decided.encode_for_storage(13).is_err());
            } else {
                let (_, bytes12) = decided.encode_for_storage(12).unwrap();
                assert_eq!(
                    Record::decode(CELL, &bytes12).unwrap(),
                    Record { format: 44, ..decided.clone() }
                );
                let (_, bytes13) = decided.encode_for_storage(13).unwrap();
                assert_eq!(Record::decode(CELL, &bytes13).unwrap(), decided);
            }
        }
    }
}

fn make_unknown(tag: u32, label: &str) -> prost::UnknownFieldList {
    use prost::Message as _;
    let mut buf = Vec::new();
    prost::encoding::bytes::encode(tag, &label.as_bytes().to_vec(), &mut buf);
    prost::UnknownFieldList::decode(buf.as_slice()).unwrap()
}

fn make_unknown_varint(tag: u32, val: u64) -> prost::UnknownFieldList {
    use prost::Message as _;
    let mut buf = Vec::new();
    prost::encoding::encode_key(tag, prost::encoding::WireType::Varint, &mut buf);
    prost::encoding::encode_varint(val, &mut buf);
    prost::UnknownFieldList::decode(buf.as_slice()).unwrap()
}

#[test]
fn v44_objects_convert_and_storage_gate_controls_v45_writes() {
    let cases = formats::golden::cases(FORMAT, env!("CARGO_MANIFEST_DIR"), 44);
    for (name, bytes) in cases {
        if name.starts_with("head-") {
            let decoded = Record::decode(CELL, &bytes).unwrap();
            assert_eq!(decoded.format, 44, "{name}");
            assert!(decoded.unknown.is_empty(), "{name}");
        } else if name.starts_with("state-") {
            let raw: EpochState = layout::decode(&bytes).unwrap();
            let decoded = EpochState::decode(CELL, raw.epoch, raw.n, &bytes).unwrap();
            assert_eq!(decoded.format, 44, "{name}");
            assert!(decoded.unknown.is_empty(), "{name}");
        }
    }

    let extra = make_unknown_varint(200, 0xfeed_face);
    let extra_uf = extent_frame::UnknownFields::from_list(extra.clone());
    let floor = formats::gates::OLDEST_WRITABLE_STORAGE;
    let current = formats::gates::CURRENT_STORAGE;

    // Storage 12 (write floor) writes frozen v44 bincode and refuses unknown fields.
    let plain_rec = Record::of(&Head { paths: Paths::NEW, opened: Some(1), ..head_root() });
    let (fmt_floor, bytes_floor) = plain_rec.encode_for_storage(floor).unwrap();
    assert_eq!(fmt_floor, 44);
    assert_eq!(Record::decode(CELL, &bytes_floor).unwrap().format, 44);

    let mut rec_with_unknown = plain_rec.clone();
    rec_with_unknown.unknown = layout::RecordLeftovers::new().with_record(extra.clone());
    assert!(matches!(
        rec_with_unknown.encode_for_storage(floor),
        Err(crate::Error::FormatGated {
            family: "storage",
            needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS,
            gated,
        }) if gated == floor
    ));
    assert!(matches!(
        rec_with_unknown.encode_for_storage(floor - 1),
        Err(crate::Error::Gates(formats::GateError::BelowWriteFloor { .. }))
    ));

    // Storage 13 writes v45 Protobuf and round-trips unknown fields verbatim.
    let (fmt_curr, bytes_curr) = rec_with_unknown.encode_for_storage(current).unwrap();
    assert_eq!(fmt_curr, 45);
    let decoded_curr = Record::decode(CELL, &bytes_curr).unwrap();
    assert_eq!(decoded_curr.format, 45);
    assert_eq!(decoded_curr.unknown.record_fields(), Some(&extra));

    // Same gate check for EpochState, Registry, CollectorLease, Reference, Retired, Mirror.
    let mut state = EpochState::of(&head_root(), 4, 2);
    state.unknown = layout::EpochStateLeftovers::new().with_state(extra.clone());
    assert!(matches!(
        state.encode_for_storage(floor),
        Err(crate::Error::FormatGated { needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS, .. })
    ));
    let (sfmt, sbytes) = state.encode_for_storage(current).unwrap();
    assert_eq!(sfmt, 45);
    assert_eq!(
        EpochState::decode(CELL, 4, 2, &sbytes).unwrap().unknown.state_fields(),
        Some(&extra)
    );

    let mut reg = Registry {
        format: 44,
        unknown: layout::v45::RegistryLeftovers::new().with_registry(extra.clone()),
        ..registry_obj()
    };
    assert!(matches!(
        reg.encode_bytes(),
        Err(crate::Error::FormatGated { needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS, .. })
    ));
    reg.format = 45;
    let rbytes = reg.encode_bytes().unwrap();
    assert_eq!(identity::parse_registry(&rbytes).unwrap().unknown.registry_fields(), Some(&extra));

    let mut lease = CollectorLease { format: 44, unknown: extra_uf.clone(), ..collector_lease() };
    assert!(matches!(
        lease.encode_bytes(),
        Err(crate::Error::FormatGated { needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS, .. })
    ));
    lease.format = 45;
    let lbytes = lease.encode_bytes().unwrap();
    assert_eq!(CollectorLease::decode(CELL, &lbytes).unwrap().unknown, extra_uf);

    let mut reference = Reference { format: 44, unknown: extra_uf.clone(), ..Reference::of(0x77) };
    assert!(matches!(
        reference.encode_bytes(),
        Err(crate::Error::FormatGated { needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS, .. })
    ));
    reference.format = 45;
    let ref_bytes = reference.encode_bytes().unwrap();
    assert_eq!(Reference::decode(&ref_bytes).unwrap().unknown, extra_uf);

    let mut retired = Retired { format: 44, unknown: extra_uf.clone(), ..Retired::now() };
    assert!(matches!(
        retired.encode_bytes(),
        Err(crate::Error::FormatGated { needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS, .. })
    ));
    retired.format = 45;
    let ret_bytes = retired.encode_bytes().unwrap();
    assert_eq!(Retired::decode(&ret_bytes).unwrap().unknown, extra_uf);

    let mut mirror = Mirror { format: 44, unknown: extra_uf.clone(), ..Mirror::now() };
    assert!(matches!(
        mirror.encode_bytes(),
        Err(crate::Error::FormatGated { needed: layout::STORAGE_KEEP_UNKNOWN_FIELDS, .. })
    ));
    mirror.format = 45;
    let mbytes = mirror.encode_bytes().unwrap();
    assert_eq!(Mirror::decode(&mbytes).unwrap().unknown, extra_uf);
}

/// Class test: unknown Protobuf fields survive real rewrites and copies across every extensible
/// `bucket layout` v45 object family (`Record` + `WalPeer`, `EpochState`, `CollectorLease` +
/// `Passed` + `Usage`, `Identity`, `Registry` + `Entry` + `Details`, `Reference`, `Retired`,
/// `Mirror`, `BlockTaker`, `evidence::Footer`, `checkpoint::State` + `TableFooter`).
#[test]
fn unknown_fields_survive_rewrite_and_copy() {
    use crate::bucket::{Bucket as _, PutMode};
    use crate::testing::{Direct, SimBucket};

    let u_rec = make_unknown(101, "future-record");
    let u_peer = make_unknown(102, "future-wal-peer");
    let u_state = make_unknown(103, "future-epoch-state");
    let u_lease = make_unknown(104, "future-lease");
    let u_passed = make_unknown(105, "future-passed");
    let u_usage = make_unknown(106, "future-usage");
    let u_id = make_unknown(107, "future-identity");
    let u_reg = make_unknown(108, "future-registry");
    let u_entry = make_unknown(109, "future-entry");
    let u_details = make_unknown(110, "future-details");
    let u_ref = make_unknown(111, "future-reference");
    let u_ret = make_unknown(112, "future-retired");
    let u_mir = make_unknown(113, "future-mirror");
    let u_bt = make_unknown(114, "future-block-taker");
    let u_ev = make_unknown(115, "future-evidence-footer");
    let u_cp_state = make_unknown(116, "future-cp-state");
    let u_cp_footer = make_unknown(117, "future-cp-footer");
    let u_cp_table_app = make_unknown(118, "future-cp-table-appendix");
    let u_cp_app = make_unknown(119, "future-cp-appendix");
    let u_made = make_unknown(120, "future-made");
    let u_made_var = make_unknown(121, "future-made-forking");
    let u_origin = make_unknown(122, "future-origin");
    let u_kek = make_unknown(123, "future-kek");
    let u_dek = make_unknown(124, "future-dek");
    let u_inh = make_unknown(125, "future-inherited");
    let u_inh_dek = make_unknown(126, "future-inherited-dek");
    let u_ckpt_ref = make_unknown(127, "future-ckpt-ref");
    let u_ver = make_unknown(128, "future-version");
    let u_fast_wal = make_unknown(129, "future-fast-wal");
    let u_active_wal = make_unknown(130, "future-active-wal");
    let u_shared_wal = make_unknown(131, "future-shared-wal");
    let u_shared_key = make_unknown(132, "future-shared-wal-key");
    let u_kind_sum = make_unknown(133, "future-kind-sum");
    let u_begun = make_unknown(134, "future-begun");

    // 1. Record + all nested sub-messages + EpochState + all nested sub-messages survive
    //    Head::joined -> mutate -> re-encode.
    let origin = Origin { parent: PARENT, at: 11, epoch: 2 };
    let peer = head_peer_wal().wal_peer.unwrap();
    let fast_wal = head_keyed_shared_fast_wal().fast_wal.unwrap();
    let active_wal = fast_wal.active.as_ref().unwrap();
    let shared_wal = active_wal.shared.as_ref().unwrap();
    let shared_key = shared_wal.key.as_ref().unwrap();
    let mut head = Head {
        paths: Paths::NEW,
        opened: Some(1),
        made: Made::Forking { origin, version: 0xcd },
        origin_paths: Some(Paths::NEW),
        wal_peer: Some(peer.clone()),
        fast_wal: Some(fast_wal.clone()),
        ..head_root()
    };
    let rec_leftovers = layout::RecordLeftovers::new()
        .with_record(u_rec.clone())
        .with_made(u_made.clone())
        .with_made_variant(head.made, u_made_var.clone())
        .with_origin(origin, u_origin.clone())
        .with_wal_peer(peer, u_peer.clone());
    let state_leftovers = layout::EpochStateLeftovers::new()
        .with_state(u_state.clone())
        .with_checkpoint(head.checkpoint.unwrap(), u_ckpt_ref.clone())
        .with_version(head.versions[0].id, u_ver.clone())
        .with_fast_wal(fast_wal.fsync, u_fast_wal.clone())
        .with_active_wal(active_wal.epoch, active_wal.bucket.clone(), u_active_wal.clone())
        .with_shared_wal(shared_wal, u_shared_wal.clone())
        .with_shared_wal_key(shared_key, u_shared_key.clone());
    head.unknown = layout::HeadLeftovers::from_parts(rec_leftovers, state_leftovers);
    head.keks[0].unknown = extent_frame::UnknownFields::from_list(u_kek.clone());
    head.deks[0].unknown = extent_frame::UnknownFields::from_list(u_dek.clone());
    head.inherited[0].unknown = extent_frame::UnknownFields::from_list(u_inh.clone());
    head.inherited[0].dek.unknown = extent_frame::UnknownFields::from_list(u_inh_dek.clone());

    let rec = Record::of(&head);
    // Write-floor v44 refuses nested unknown fields cleanly with FormatGated.
    assert!(rec.encode_for_storage(formats::gates::OLDEST_WRITABLE_STORAGE).is_err());
    let (_, rec_bytes) = rec.encode_for_storage(formats::gates::CURRENT_STORAGE).unwrap();
    let dec_rec = Record::decode(CELL, &rec_bytes).unwrap();
    let state = EpochState::of(&head, head.epoch, 2);
    assert!(state.encode_for_storage(formats::gates::OLDEST_WRITABLE_STORAGE).is_err());
    let (_, state_bytes) = state.encode_for_storage(formats::gates::CURRENT_STORAGE).unwrap();
    let dec_state = EpochState::decode(CELL, head.epoch, 2, &state_bytes).unwrap();
    let layout::Joined::Head(mut joined) = Head::joined(CELL, dec_rec, Some(dec_state)).unwrap()
    else {
        panic!("expected Joined::Head");
    };
    joined.swaps += 1;
    joined.end += 1;
    let (_, rec_bytes2) =
        Record::of(&joined).encode_for_storage(formats::gates::CURRENT_STORAGE).unwrap();
    let (_, state_bytes2) = EpochState::of(&joined, joined.epoch, 3)
        .encode_for_storage(formats::gates::CURRENT_STORAGE)
        .unwrap();
    let dec_rec2 = Record::decode(CELL, &rec_bytes2).unwrap();
    let dec_state2 = EpochState::decode(CELL, joined.epoch, 3, &state_bytes2).unwrap();
    assert_eq!(dec_rec2.unknown.record_fields(), Some(&u_rec));
    assert_eq!(dec_rec2.unknown.made_fields(), Some(&u_made));
    assert_eq!(dec_rec2.unknown.made_variant_fields_for(dec_rec2.made), Some(&u_made_var));
    assert_eq!(dec_rec2.unknown.origin_fields_for(dec_rec2.made), Some(&u_origin));
    assert_eq!(dec_rec2.unknown.wal_peer_fields_for(dec_rec2.wal_peer.as_ref()), Some(&u_peer));
    assert_eq!(dec_rec2.keks[0].unknown.as_list(), Some(&u_kek));
    assert_eq!(dec_rec2.deks[0].unknown.as_list(), Some(&u_dek));
    assert_eq!(dec_rec2.inherited[0].unknown.as_list(), Some(&u_inh));
    assert_eq!(dec_rec2.inherited[0].dek.unknown.as_list(), Some(&u_inh_dek));
    assert_eq!(dec_state2.unknown.state_fields(), Some(&u_state));
    assert_eq!(dec_state2.unknown.checkpoint_fields_for(dec_state2.checkpoint), Some(&u_ckpt_ref));
    assert_eq!(dec_state2.unknown.version_fields(head.versions[0].id), Some(&u_ver));
    assert_eq!(
        dec_state2.unknown.fast_wal_fields_for(dec_state2.fast_wal.as_ref()),
        Some(&u_fast_wal)
    );
    assert_eq!(
        dec_state2.unknown.active_wal_fields_for(dec_state2.fast_wal.as_ref()),
        Some(&u_active_wal)
    );
    assert_eq!(
        dec_state2.unknown.shared_wal_fields_for(dec_state2.fast_wal.as_ref()),
        Some(&u_shared_wal)
    );
    assert_eq!(
        dec_state2.unknown.shared_wal_key_fields_for(dec_state2.fast_wal.as_ref()),
        Some(&u_shared_key)
    );

    // 2. CollectorLease + Passed + Usage + KindSum survive bucket rewrite.
    futures::executor::block_on(async {
        let bucket = Direct(SimBucket::new());
        crate::gates::ensure_formatted(&bucket).await.unwrap();
        let mut lease = collector_lease();
        let first_kind = lease.passed.as_ref().unwrap().usage.kinds.keys().next().unwrap().clone();
        lease.unknown = extent_frame::UnknownFields::from_list(u_lease.clone());
        lease.passed.as_mut().unwrap().unknown = layout::v45::PassedLeftovers::new()
            .with_passed(u_passed.clone())
            .with_usage(u_usage.clone())
            .with_usage_kind(first_kind.clone(), u_kind_sum.clone());
        let lease_key = layout::collector_lease(CELL);
        bucket
            .put(&lease_key, lease.encode_bytes().unwrap().into(), PutMode::Overwrite)
            .await
            .unwrap();
        let raw_loaded = crate::bucket::get(&bucket, &lease_key).await.unwrap().unwrap();
        let loaded = CollectorLease::decode(CELL, &raw_loaded.bytes).unwrap();
        let updated = CollectorLease { epoch: loaded.epoch + 1, ..loaded };
        bucket
            .put(&lease_key, updated.encode_bytes().unwrap().into(), PutMode::Overwrite)
            .await
            .unwrap();
        let raw_reread = crate::bucket::get(&bucket, &lease_key).await.unwrap().unwrap();
        let reread = CollectorLease::decode(CELL, &raw_reread.bytes).unwrap();
        assert_eq!(reread.unknown.as_list(), Some(&u_lease));
        let reread_passed = reread.passed.as_ref().unwrap();
        assert_eq!(reread_passed.unknown.passed_fields(), Some(&u_passed));
        assert_eq!(reread_passed.unknown.usage_fields(), Some(&u_usage));
        assert_eq!(reread_passed.unknown.usage_kind_fields(&first_kind), Some(&u_kind_sum));

        // 3. Registry + Entry + Details survive `identity::record_master_key`.
        let mut reg = registry_obj();
        let first_num = reg.buckets[0].number;
        reg.buckets[0].details.master_key_id = Some("kms://old-key".into());
        reg.unknown = layout::v45::RegistryLeftovers::new()
            .with_registry(u_reg.clone())
            .with_entry(first_num, u_entry.clone())
            .with_entry_details(first_num, u_details.clone());
        let root_id = Identity {
            format: FORMAT.current,
            number: reg.buckets[0].number,
            id: reg.buckets[0].id,
            unknown: extent_frame::UnknownFields::from_list(u_id.clone()),
        };
        bucket
            .put(layout::IDENTITY, root_id.encode_bytes().unwrap().into(), PutMode::Overwrite)
            .await
            .unwrap();
        bucket
            .put(layout::BUCKETS, reg.encode_bytes().unwrap().into(), PutMode::Overwrite)
            .await
            .unwrap();
        let reread_reg =
            identity::record_master_key(&bucket, "kms://rotated-key").await.unwrap().unwrap();
        assert_eq!(
            reread_reg.buckets[0].details.master_key_id.as_deref(),
            Some("kms://rotated-key")
        );
        assert_eq!(reread_reg.unknown.registry_fields(), Some(&u_reg));
        assert_eq!(reread_reg.unknown.entry_fields(first_num), Some(&u_entry));
        assert_eq!(reread_reg.unknown.entry_details_fields(first_num), Some(&u_details));
    });

    // 4. Identity, Reference, Retired, Mirror, BlockTaker, evidence::Footer round-trip unknown.
    let id = Identity {
        unknown: extent_frame::UnknownFields::from_list(u_id.clone()),
        ..identity_obj()
    };
    assert_eq!(
        identity::parse(&id.encode_bytes().unwrap()).unwrap().unknown.as_list(),
        Some(&u_id)
    );

    let rf = Reference {
        unknown: extent_frame::UnknownFields::from_list(u_ref.clone()),
        ..Reference::of(0x77)
    };
    assert_eq!(
        Reference::decode(&rf.encode_bytes().unwrap()).unwrap().unknown.as_list(),
        Some(&u_ref)
    );

    let rt = Retired {
        unknown: extent_frame::UnknownFields::from_list(u_ret.clone()),
        ..Retired::now()
    };
    assert_eq!(
        Retired::decode(&rt.encode_bytes().unwrap()).unwrap().unknown.as_list(),
        Some(&u_ret)
    );

    let mir =
        Mirror { unknown: extent_frame::UnknownFields::from_list(u_mir.clone()), ..Mirror::now() };
    assert_eq!(
        Mirror::decode(&mir.encode_bytes().unwrap()).unwrap().unknown.as_list(),
        Some(&u_mir)
    );

    let bt = BlockTaker {
        unknown: extent_frame::UnknownFields::from_list(u_bt.clone()),
        ..BlockTaker::of(0xdead_beef)
    };
    assert_eq!(
        BlockTaker::decode(&bt.encode_bytes().unwrap()).unwrap().unknown.as_list(),
        Some(&u_bt)
    );

    let ev = evidence::Footer {
        unknown: extent_frame::UnknownFields::from_list(u_ev.clone()),
        ..evidence_footer()
    };
    assert_eq!(
        evidence::Footer::decode(&ev.encode_bytes().unwrap()).unwrap().unknown.as_list(),
        Some(&u_ev)
    );

    // 5. Bucket checkpoint preserves State.unknown, Begun.unknown, TableFooter.unknown,
    //    TableFooter::Appendix.unknown, and CheckpointAppendix.unknown.
    let dek = extent_frame::Secret::from_bytes(&[0x55; 32]);
    let key_id = extent_frame::KeyId { cell: CELL.id, generation: 1 };
    let keys =
        std::collections::HashMap::from([(key_id, extent_frame::Secret::from_bytes(&[0x55; 32]))]);
    let mut cp_state = State::new(CELL);
    cp_state.next_sequence = 42;
    cp_state.unknown = layout::v45::StateLeftovers::new()
        .with_state(u_cp_state.clone())
        .with_table_footer(
            table::TableFooterLeftovers::new()
                .with_footer(u_cp_footer.clone())
                .with_appendix(u_cp_table_app.clone()),
        )
        .with_appendix(u_cp_app.clone());
    cp_state.begun = Some(Begun {
        commit: layout::tag(4, 13),
        runs: Vec::new(),
        unknown: extent_frame::UnknownFields::from_list(u_begun.clone()),
    });
    assert!(checkpoint::encode_kept_as(&cp_state, (&dek, key_id), 44).is_err());
    let (cp_bytes, _) =
        checkpoint::encode_kept_as(&cp_state, (&dek, key_id), FORMAT.current).unwrap();
    let (mut dec_cp, _) = checkpoint::decode_under_with_key(&cp_bytes, &keys, Paths::NEW).unwrap();
    assert_eq!(dec_cp.unknown.state_fields(), Some(&u_cp_state));
    assert_eq!(dec_cp.begun.as_ref().unwrap().unknown.as_list(), Some(&u_begun));
    assert_eq!(dec_cp.unknown.table_footer().and_then(|t| t.footer_fields()), Some(&u_cp_footer));
    assert_eq!(
        dec_cp.unknown.table_footer().and_then(|t| t.appendix_fields()),
        Some(&u_cp_table_app)
    );
    assert_eq!(dec_cp.unknown.appendix_fields(), Some(&u_cp_app));
    dec_cp.next_sequence = 43;
    let (cp_bytes2, _) =
        checkpoint::encode_kept_as(&dec_cp, (&dek, key_id), FORMAT.current).unwrap();
    let (dec_cp2, _) = checkpoint::decode_under_with_key(&cp_bytes2, &keys, Paths::NEW).unwrap();
    assert_eq!(dec_cp2.next_sequence, 43);
    assert_eq!(dec_cp2.unknown.state_fields(), Some(&u_cp_state));
    assert_eq!(dec_cp2.begun.as_ref().unwrap().unknown.as_list(), Some(&u_begun));
    assert_eq!(dec_cp2.unknown.table_footer().and_then(|t| t.footer_fields()), Some(&u_cp_footer));
    assert_eq!(
        dec_cp2.unknown.table_footer().and_then(|t| t.appendix_fields()),
        Some(&u_cp_table_app)
    );
    assert_eq!(dec_cp2.unknown.appendix_fields(), Some(&u_cp_app));
}

/// Regression test (hotbed review #1611 finding 6648): replacing or clearing a nested sub-message
/// (`WalPeer`, `Made`/`Origin`, `FastWal`/`ActiveWal`/`SharedWal`/`SharedWalKey`/`checkpoint`,
/// `Passed`, `Begun`) drops its old unknown fields instead of leaking them onto a fresh replacement
/// or blocking pre-v45 encoding with `FormatGated`.
#[test]
fn replaced_or_cleared_submessages_drop_stale_unknown_fields() {
    use crate::testing::{Direct, SimBucket};

    let floor = formats::gates::OLDEST_WRITABLE_STORAGE;
    let current = formats::gates::CURRENT_STORAGE;
    let u_peer = make_unknown(102, "peer-a-field");
    let u_made_var = make_unknown(121, "forking-field");
    let u_origin = make_unknown(122, "origin-field");
    let u_ckpt = make_unknown(127, "ckpt-field");
    let u_fw = make_unknown(129, "fw-field");
    let u_aw = make_unknown(130, "aw-field");
    let u_sh = make_unknown(131, "sh-field");
    let u_sk = make_unknown(132, "sk-field");
    let u_lease = make_unknown(104, "lease-field");
    let u_passed = make_unknown(105, "passed-field");
    let u_usage = make_unknown(106, "usage-field");
    let u_kind = make_unknown(133, "kind-field");
    let u_state = make_unknown(116, "state-field");
    let u_begun = make_unknown(134, "begun-field");

    // 1. WalPeer replaced (A -> B) and cleared then re-set (A -> None -> A through head::write).
    let peer_a = head_peer_wal().wal_peer.unwrap();
    let peer_b = layout::WalPeer { addr: "10.0.1.99:9100".to_owned(), ..peer_a.clone() };
    let mut head_a = Head { paths: Paths::NEW, ..head_peer_wal() };
    head_a.unknown = layout::HeadLeftovers::from_parts(
        layout::RecordLeftovers::new().with_wal_peer(peer_a.clone(), u_peer.clone()),
        layout::EpochStateLeftovers::new(),
    );
    // Replacing peer A with peer B drops peer A's unknown fields and allows v44 encode.
    let head_b = Head { wal_peer: Some(peer_b), ..head_a.clone() };
    let rec_b = Record::of(&head_b);
    assert!(rec_b.unknown.is_empty());
    assert!(rec_b.encode_for_storage(floor).is_ok());
    let (_, raw_b) = rec_b.encode_for_storage(current).unwrap();
    let dec_b = Record::decode(CELL, &raw_b).unwrap();
    assert!(dec_b.unknown.is_empty());

    // Clearing peer A via head::swap drops leftovers from Held.head so re-setting peer A later
    // does not resurrect peer A's old unknown fields.
    futures::executor::block_on(async {
        let bucket = Direct(SimBucket::new());
        crate::gates::ensure_formatted(&bucket).await.unwrap();
        let held_a = crate::head::birth(&bucket, CELL, head_a.clone()).await.unwrap();
        let cleared = Head { wal_peer: None, ..held_a.head.clone() };
        let held_none = crate::head::swap(&bucket, CELL, &held_a, cleared).await.unwrap();
        assert!(held_none.head.unknown.is_empty());
        let reset = Head { wal_peer: Some(peer_a), ..held_none.head.clone() };
        let held_reset = crate::head::swap(&bucket, CELL, &held_none, reset).await.unwrap();
        assert!(held_reset.head.unknown.is_empty());
        let rec_reset = Record::of(&held_reset.head);
        assert!(rec_reset.encode_for_storage(floor).is_ok());
    });

    // 2. Made transition: Forking -> Clone keeps matching Origin leftovers, drops Forking variant;
    //    Forking -> Root drops both and allows v44 encode.
    let origin = Origin { parent: PARENT, at: 11, epoch: 2 };
    let mut head_fork = Head {
        paths: Paths::NEW,
        opened: Some(1),
        made: Made::Forking { origin, version: 0xcd },
        origin_paths: Some(Paths::NEW),
        ..head_root()
    };
    head_fork.unknown = layout::HeadLeftovers::from_parts(
        layout::RecordLeftovers::new()
            .with_made_variant(head_fork.made, u_made_var)
            .with_origin(origin, u_origin.clone()),
        layout::EpochStateLeftovers::new(),
    );
    let rec_clone = Record::of(&Head { made: Made::Clone(origin), ..head_fork.clone() });
    assert_eq!(rec_clone.unknown.made_variant_fields_for(rec_clone.made), None);
    assert_eq!(rec_clone.unknown.origin_fields_for(rec_clone.made), Some(&u_origin));
    let rec_root = Record::of(&Head { made: Made::Root, origin_paths: None, ..head_fork });
    assert!(rec_root.unknown.is_empty());
    assert!(rec_root.encode_for_storage(floor).is_ok());

    // 3. EpochState: replacing/clearing checkpoint or fast_wal drops stale leftovers and allows v44.
    let fw = head_keyed_shared_fast_wal().fast_wal.unwrap();
    let aw = fw.active.as_ref().unwrap();
    let sh = aw.shared.as_ref().unwrap();
    let sk = sh.key.as_ref().unwrap();
    let mut head_st = Head { fast_wal: Some(fw.clone()), ..head_root() };
    head_st.unknown = layout::HeadLeftovers::from_parts(
        layout::RecordLeftovers::new(),
        layout::EpochStateLeftovers::new()
            .with_checkpoint(head_st.checkpoint.unwrap(), u_ckpt)
            .with_fast_wal(fw.fsync, u_fw)
            .with_active_wal(aw.epoch, aw.bucket.clone(), u_aw)
            .with_shared_wal(sh, u_sh)
            .with_shared_wal_key(sk, u_sk),
    );
    let replaced_st =
        EpochState::of(&Head { checkpoint: Some((99, 4)), fast_wal: None, ..head_st }, 4, 3);
    assert!(replaced_st.unknown.is_empty());
    assert!(replaced_st.encode_for_storage(floor).is_ok());

    // 4. CollectorLease: replacing Passed drops old Passed/Usage/KindSum leftovers while keeping
    //    CollectorLease.unknown; with empty CollectorLease.unknown, v44 encode succeeds.
    let mut lease = collector_lease();
    let first_kind = lease.passed.as_ref().unwrap().usage.kinds.keys().next().unwrap().clone();
    lease.unknown = extent_frame::UnknownFields::from_list(u_lease.clone());
    lease.passed.as_mut().unwrap().unknown = layout::v45::PassedLeftovers::new()
        .with_passed(u_passed)
        .with_usage(u_usage)
        .with_usage_kind(first_kind, u_kind);
    let fresh_passed = Passed::new(None, Usage::default());
    let updated_lease = CollectorLease { passed: Some(fresh_passed.clone()), ..lease };
    let dec_lease = CollectorLease::decode(CELL, &updated_lease.encode_bytes().unwrap()).unwrap();
    assert_eq!(dec_lease.unknown.as_list(), Some(&u_lease));
    assert!(dec_lease.passed.as_ref().unwrap().unknown.is_empty());
    let floor_lease = CollectorLease {
        format: 44,
        passed: Some(fresh_passed),
        unknown: extent_frame::UnknownFields::new(),
        ..updated_lease
    };
    assert!(floor_lease.encode_bytes().is_ok());

    // 5. recovery::State: clearing or replacing Begun drops old Begun.unknown while keeping
    //    State.unknown; with empty State.unknown, v44 checkpoint encode succeeds.
    let dek = extent_frame::Secret::from_bytes(&[0x55; 32]);
    let key_id = extent_frame::KeyId { cell: CELL.id, generation: 1 };
    let keys =
        std::collections::HashMap::from([(key_id, extent_frame::Secret::from_bytes(&[0x55; 32]))]);
    let mut cp = State::new(CELL);
    cp.unknown = layout::v45::StateLeftovers::new().with_state(u_state.clone());
    cp.begun = Some(Begun {
        commit: layout::tag(4, 13),
        runs: Vec::new(),
        unknown: extent_frame::UnknownFields::from_list(u_begun),
    });
    cp.begun = Some(Begun::new(layout::tag(4, 14), Vec::new()));
    let (cp_bytes, _) = checkpoint::encode_kept_as(&cp, (&dek, key_id), FORMAT.current).unwrap();
    let (dec_cp, _) = checkpoint::decode_under_with_key(&cp_bytes, &keys, Paths::NEW).unwrap();
    assert_eq!(dec_cp.unknown.state_fields(), Some(&u_state));
    assert!(dec_cp.begun.as_ref().unwrap().unknown.is_empty());

    let mut cp_floor = State::new(CELL);
    cp_floor.begun = Some(Begun::new(layout::tag(4, 14), Vec::new()));
    assert!(checkpoint::encode_kept_as(&cp_floor, (&dek, key_id), 44).is_ok());
}

/// Regression test (hotbed review #1592 finding 6599 & review #1596 finding 6615):
/// 1. A fragmented cell with a near-`MAX_FOOTER_LEN` (64 MiB) `Spent` set at v44 — even with
///    worst-case sequence spread across `0..u64::MAX` — encodes strictly smaller at v45 (packed
///    delta varints) and round-trips identically without panicking or hitting the 64 MiB cap.
/// 2. A checkpoint appendix with more than `1 << 20` (1,048,577) live segments encodes and decodes
///    cleanly at v45 with no artificial entry cap.
#[test]
fn large_v44_checkpoint_state_encodes_at_v45() {
    // Full encrypted checkpoint roundtrip at 300k high-sequence runs.
    let mut state = State::new(CELL);
    let base = 1u64 << 50;
    state.next_sequence = base + 1_000_000;
    state.through = Some(50);
    for i in 0..300_000u64 {
        state.spent.insert_run(base + i * 2, base + i * 2 + 1);
    }
    let dek = extent_frame::Secret::from_bytes(&[0x33; 32]);
    let key_id = extent_frame::KeyId { cell: CELL.id, generation: 1 };
    let keys =
        std::collections::HashMap::from([(key_id, extent_frame::Secret::from_bytes(&[0x33; 32]))]);

    let (cp44, _) = checkpoint::encode_kept_as(&state, (&dek, key_id), 44).unwrap();
    let (dec44, _) = checkpoint::decode_under_with_key(&cp44, &keys, Paths::NEW).unwrap();
    assert_eq!(dec44.spent, state.spent);

    let (cp45, _) = checkpoint::encode_kept_as(&state, (&dek, key_id), 45).unwrap();
    assert!(
        cp45.len() < cp44.len(),
        "expected delta-encoded v45 ({}) smaller than v44 ({})",
        cp45.len(),
        cp44.len()
    );
    let (dec45, _) = checkpoint::decode_under_with_key(&cp45, &keys, Paths::NEW).unwrap();
    assert_eq!(dec45.spent, state.spent);

    // Near-64-MiB v44 state with worst-case spread across 0..u64::MAX (4,000,000 runs = > 61 MiB
    // in v44 fixint bincode, <= 50 MiB in v45 packed delta varints).
    let mut near_cap = State::new(CELL);
    let n: u64 = 4_000_000;
    let step: u64 = u64::MAX / (n * 2);
    near_cap.next_sequence = u64::MAX - 1;
    near_cap.through = Some(51);
    for i in 0..n {
        let start = i * (step * 2);
        near_cap.spent.insert_run(start, start + step);
    }
    let raw44 = checkpoint::encode_state_as(&near_cap, 44).unwrap();
    assert!(
        raw44.len() > (60 << 20) && (raw44.len() as u64) <= extent_frame::MAX_FOOTER_LEN,
        "expected v44 state near 64 MiB cap, got {}",
        raw44.len()
    );
    let raw45 = checkpoint::encode_state_as(&near_cap, 45).unwrap();
    assert!(
        raw45.len() < raw44.len() && (raw45.len() as u64) <= extent_frame::MAX_FOOTER_LEN,
        "expected v45 ({}) < v44 ({}) <= MAX_FOOTER_LEN",
        raw45.len(),
        raw44.len()
    );
    let dec_near = checkpoint::decode_state(&raw45).unwrap();
    assert_eq!(dec_near.spent.len(), near_cap.spent.len());
    assert_eq!(dec_near.spent, near_cap.spent);

    // Checkpoint appendix past 1 << 20 live segments (no artificial 1Mi-entry cap).
    let big_appendix: Vec<(u64, u64, u64)> =
        (0..((1u64 << 20) + 1)).map(|i| (i, 1, 4096)).collect();
    let app45 = checkpoint::encode_appendix_as(&big_appendix, 45).unwrap();
    let dec_app = checkpoint::decode_appendix(&app45).unwrap();
    assert_eq!(dec_app.len(), big_appendix.len());
    assert_eq!(dec_app[0], big_appendix[0]);
    assert_eq!(dec_app.last(), big_appendix.last());
}

#[test]
fn crash_recovery_mid_upgrade_from_v44_to_v45() {
    use crate::testing::{Direct, SimBucket, ratchet_at};

    futures::executor::block_on(async {
        let base = SimBucket::new();
        let floor = formats::gates::OLDEST_WRITABLE_STORAGE;
        let current = formats::gates::CURRENT_STORAGE;

        // Create and take a cell under storage 12 (v44 bincode).
        let b12 = Direct(base.with_ratchet(ratchet_at(floor)));
        crate::lifecycle::create(&b12, CELL, 1).await.unwrap();
        let held12 = crate::head::take(
            &b12,
            CELL,
            crate::head::read(&b12, CELL).await.unwrap(),
            &crate::head::Taking { holder: 1, token: 1, ..crate::head::Taking::default() },
        )
        .await
        .unwrap();
        assert_eq!(crate::head::get(&b12, CELL).await.unwrap().unwrap().format, 44);
        drop(held12);

        // Simulate crash + ratchet to storage 13 (v45 Protobuf): read v44, take writes v45.
        let b13 = Direct(base.with_ratchet(ratchet_at(current)));
        let read_after = crate::head::read(&b13, CELL).await.unwrap();
        assert_eq!(read_after.head().unwrap().unwrap().format, 44);
        let held13 = crate::head::take(
            &b13,
            CELL,
            read_after,
            &crate::head::Taking { holder: 2, token: 2, ..crate::head::Taking::default() },
        )
        .await
        .unwrap();
        assert_eq!(crate::head::get(&b13, CELL).await.unwrap().unwrap().format, 45);
        assert_eq!(held13.head.token, 2);
    });
}

#[test]
fn v45_decode_refuses_illegal_combinations_and_handles_edges() {
    // Edge values (0, 1, max live epoch/swaps, u64::MAX) round-trip cleanly on Record & EpochState.
    let mut edge_rec =
        Record::of(&Head { paths: Paths::NEW, opened: Some(u64::MAX - 2), ..head_root() });
    edge_rec.owner = u64::MAX;
    edge_rec.epoch = u64::MAX - 2;
    edge_rec.holder = u64::MAX;
    edge_rec.token = u64::MAX;
    edge_rec.swaps = u64::MAX - 1;
    edge_rec.unknown =
        layout::RecordLeftovers::new().with_record(make_unknown_varint(300, u64::MAX));
    let (_, raw_edge) = edge_rec.encode_for_storage(formats::gates::CURRENT_STORAGE).unwrap();
    assert_eq!(Record::decode(CELL, &raw_edge).unwrap(), edge_rec);

    // Exhausted swaps counter (u64::MAX) is refused at decode.
    let exhausted = Record { swaps: u64::MAX, ..edge_rec.clone() };
    let (_, raw_exhausted) = exhausted.encode_for_storage(formats::gates::CURRENT_STORAGE).unwrap();
    assert!(Record::decode(CELL, &raw_exhausted).is_err());

    // Duplicate KEK generation refused.
    let dup_kek = Record {
        keks: vec![
            Kek {
                generation: 1,
                wrapped: Wrapped(vec![1]),
                unknown: extent_frame::UnknownFields::new(),
            },
            Kek {
                generation: 1,
                wrapped: Wrapped(vec![2]),
                unknown: extent_frame::UnknownFields::new(),
            },
        ],
        ..edge_rec.clone()
    };
    assert!(dup_kek.encode_for_storage(formats::gates::CURRENT_STORAGE).is_err());

    // Duplicate DEK generation refused.
    let dup_dek = Record {
        deks: vec![
            Dek {
                generation: 2,
                kek: 1,
                wrapped: Wrapped(vec![1]),
                unknown: extent_frame::UnknownFields::new(),
            },
            Dek {
                generation: 2,
                kek: 1,
                wrapped: Wrapped(vec![2]),
                unknown: extent_frame::UnknownFields::new(),
            },
        ],
        ..edge_rec.clone()
    };
    assert!(dup_dek.encode_for_storage(formats::gates::CURRENT_STORAGE).is_err());

    // Duplicate Version ID in EpochState refused.
    let mut dup_ver = EpochState::of(&head_root(), 4, 2);
    dup_ver.versions = vec![
        Version { id: 7, at: 1, epoch: 1, shared: false },
        Version { id: 7, at: 2, epoch: 2, shared: true },
    ];
    assert!(dup_ver.encode_for_storage(formats::gates::CURRENT_STORAGE).is_err());

    // Duplicate bucket number in Registry refused.
    let mut dup_reg = registry_obj();
    dup_reg.buckets.push(dup_reg.buckets[0].clone());
    assert!(dup_reg.encode_bytes().is_err());

    // Known tag smuggled in unknown_fields refused.
    let smuggled = extent_frame::UnknownFields::from_list(make_unknown_varint(1, 1));
    let bad_ref = Reference { unknown: smuggled, ..Reference::of(1) };
    assert!(bad_ref.encode_bytes().is_err());

    // Corrupt Protobuf tails refused on Reference/Record/EpochState.
    for bad_tail in [
        &[0x00u8][..],       // tag 0
        &[0x80u8][..],       // truncated varint
        &[0x0au8, 0xff][..], // truncated length-delimited
        &[0x0cu8][..],       // stray end-group
    ] {
        let mut raw = 45u32.to_le_bytes().to_vec();
        raw.extend_from_slice(bad_tail);
        assert!(Reference::decode(&raw).is_err(), "corrupt tail {bad_tail:?} accepted");
        assert!(Record::decode(CELL, &raw).is_err(), "corrupt tail {bad_tail:?} accepted");
    }
}

proptest::proptest! {
    #[test]
    fn proptest_v45_unknown_fields_roundtrip(
        tag1 in 100u32..5000u32,
        v1 in proptest::prop_oneof![
            proptest::strategy::Just(0u64),
            proptest::strategy::Just(1),
            proptest::strategy::Just(u64::MAX - 1),
            proptest::strategy::Just(u64::MAX),
            proptest::prelude::any::<u64>(),
        ],
        tag2 in 5001u32..10000u32,
        bytes in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..128),
    ) {
        use prost::Message as _;
        let mut buf = Vec::new();
        prost::encoding::encode_key(tag1, prost::encoding::WireType::Varint, &mut buf);
        prost::encoding::encode_varint(v1, &mut buf);
        prost::encoding::bytes::encode(tag2, &bytes, &mut buf);
        let extra = prost::UnknownFieldList::decode(buf.as_slice()).unwrap();

        let mut rec = Record::of(&Head { paths: Paths::NEW, opened: Some(1), ..head_root() });
        rec.unknown = layout::RecordLeftovers::new().with_record(extra.clone());
        let (_, raw) = rec.encode_for_storage(formats::gates::CURRENT_STORAGE).unwrap();
        let dec = Record::decode(CELL, &raw).unwrap();
        proptest::prop_assert_eq!(dec, rec);

        let mut st = EpochState::of(&head_root(), 4, 2);
        st.unknown = layout::EpochStateLeftovers::new().with_state(extra);
        let (_, raw_s) = st.encode_for_storage(formats::gates::CURRENT_STORAGE).unwrap();
        let dec_s = EpochState::decode(CELL, 4, 2, &raw_s).unwrap();
        proptest::prop_assert_eq!(dec_s, st);
    }
}

/// Microbenchmark comparing frozen v44 bincode vs v45 prost Protobuf size and encode/decode time.
/// Run with:
/// `bazel build --config=sim //crates/bucket_cell:bucket_cell_test_bin && ./bazel-bin/crates/bucket_cell/bucket_cell_test_bin golden::bench_v44_vs_v45_prost --exact --ignored --nocapture`
#[test]
#[ignore = "a microbenchmark, run by hand to record profiles/runs; not a check"]
fn bench_v44_vs_v45_prost() {
    use std::hint::black_box;
    use std::time::Instant;

    const WARMUP: usize = 5_000;
    const ITERS: usize = 50_000;

    fn summarize(mut samples: Vec<u128>) -> (f64, u128, u128) {
        samples.sort_unstable();
        let sum: u128 = samples.iter().sum();
        let mean = sum as f64 / samples.len() as f64;
        let p50 = samples[samples.len() / 2];
        let p99 = samples[(samples.len() * 99) / 100];
        (mean, p50, p99)
    }

    let floor = formats::gates::OLDEST_WRITABLE_STORAGE;
    let current = formats::gates::CURRENT_STORAGE;

    let records = [
        (
            "record/head-root",
            Record::of(&Head { paths: Paths::NEW, opened: Some(1), ..head_root() }),
        ),
        (
            "record/head-disk",
            Record::of(&Head { paths: Paths::NEW, opened: Some(1), ..head_disk() }),
        ),
        (
            "record/head-peer-wal",
            Record::of(&Head { paths: Paths::NEW, opened: Some(1), ..head_peer_wal() }),
        ),
    ];
    for (name, rec) in &records {
        for (label, storage) in [("v44-bincode", floor), ("v45-prost", current)] {
            let (_, encoded) = rec.encode_for_storage(storage).unwrap();
            for _ in 0..WARMUP {
                black_box(rec.encode_for_storage(storage).unwrap());
                black_box(Record::decode(CELL, &encoded).unwrap());
            }
            let mut enc_ns = Vec::with_capacity(ITERS);
            for _ in 0..ITERS {
                let t = Instant::now();
                black_box(rec.encode_for_storage(storage).unwrap());
                enc_ns.push(t.elapsed().as_nanos());
            }
            let mut dec_ns = Vec::with_capacity(ITERS);
            for _ in 0..ITERS {
                let t = Instant::now();
                black_box(Record::decode(CELL, &encoded).unwrap());
                dec_ns.push(t.elapsed().as_nanos());
            }
            let (em, ep50, ep99) = summarize(enc_ns);
            let (dm, dp50, dp99) = summarize(dec_ns);
            println!(
                "{name}/{label}: bytes={} enc_mean={em:.1}ns enc_p50={ep50}ns enc_p99={ep99}ns dec_mean={dm:.1}ns dec_p50={dp50}ns dec_p99={dp99}ns",
                encoded.len()
            );
        }
    }

    let states = [
        ("epoch-state/state-root", EpochState::of(&head_root(), 4, 2)),
        (
            "epoch-state/state-keyed-shared-fast-wal",
            EpochState::of(&head_keyed_shared_fast_wal(), 4, 2),
        ),
    ];
    for (name, st) in &states {
        for (label, storage) in [("v44-bincode", floor), ("v45-prost", current)] {
            let (_, encoded) = st.encode_for_storage(storage).unwrap();
            for _ in 0..WARMUP {
                black_box(st.encode_for_storage(storage).unwrap());
                black_box(EpochState::decode(CELL, st.epoch, st.n, &encoded).unwrap());
            }
            let mut enc_ns = Vec::with_capacity(ITERS);
            for _ in 0..ITERS {
                let t = Instant::now();
                black_box(st.encode_for_storage(storage).unwrap());
                enc_ns.push(t.elapsed().as_nanos());
            }
            let mut dec_ns = Vec::with_capacity(ITERS);
            for _ in 0..ITERS {
                let t = Instant::now();
                black_box(EpochState::decode(CELL, st.epoch, st.n, &encoded).unwrap());
                dec_ns.push(t.elapsed().as_nanos());
            }
            let (em, ep50, ep99) = summarize(enc_ns);
            let (dm, dp50, dp99) = summarize(dec_ns);
            println!(
                "{name}/{label}: bytes={} enc_mean={em:.1}ns enc_p50={ep50}ns enc_p99={ep99}ns dec_mean={dm:.1}ns dec_p50={dp50}ns dec_p99={dp99}ns",
                encoded.len()
            );
        }
    }
}
