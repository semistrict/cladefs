// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: an object of every kind a bucket holds, each field set to something, and what decodes
//! it: the bucket layout's golden cases, what the tests of every kind go over (each refuses every
//! other version and any byte past its end), and the fuzzers' seeds.

use crate::cell::Kind as CellKind;
use crate::evidence;
use crate::host_lease::{LeasePing, LeasePong, OpenCellEntry};
use crate::identity::{self, Details, Entry, Identity, Registry};
use crate::keys::{Dek, InheritedDek, Kek};
use crate::layout::{
    self, CellId, Contents, Continued, EpochState, FORMAT, Footer, Fsync, Head, Location, Mirror,
    NewVersion, Origin, Record, Reference, Retired, Version, WalId, WalPeer,
};
use crate::objectid::BlockTaker;
use crate::passed::{CollectorLease, Passed, Sum, Usage};
use crate::record::Made;
use crate::recovery::{Begun, State};
use crate::{Error, checkpoint, events, metadata};
use extent_device::ExtentId;
use extent_frame::spent::Spent;
use extent_frame::table::{self, Appendix, Block, TableFooter};
use extent_keys::Wrapped;
use std::collections::BTreeMap;

/// The cell the samples are of.
pub const CELL: CellId = CellId { tenant: 0x2f, id: (3 << 48) | 7 };
const PARENT: CellId = CellId { tenant: 0x2f, id: (1 << 48) | 5 };
/// A backup peer's legacy storage-14 UUIDv7 incarnation (for validation tests).
#[cfg(test)]
const PEER_LEGACY: [u8; 16] = [
    0x01, 0x95, 0xa3, 0xb2, 0xc4, 0xd5, 0x7a, 0xbc, 0x91, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef,
];
/// A backup peer's unified boot ID (storage 15 / bucket layout 47).
const PEER_BOOT: u64 = 0xfeed_face_cafe_0001;

/// A kind of a bucket's objects, or of a part of one that says a version of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Object {
    Record,
    EpochState,
    CollectorLease,
    Identity,
    Registry,
    Reference,
    Retired,
    Mirror,
    BlockTaker,
    SegmentFooter,
    OwnExtentFooter,
    CheckpointFooter,
    CheckpointAppendix,
    EvidenceFooter,
    HostLeasePing,
    HostLeasePong,
    Events,
    Metadata,
}

impl Object {
    /// Each kind, by its number.
    pub const ALL: [Self; 18] = [
        Self::Record,
        Self::EpochState,
        Self::CollectorLease,
        Self::Identity,
        Self::Registry,
        Self::Reference,
        Self::Retired,
        Self::Mirror,
        Self::BlockTaker,
        Self::SegmentFooter,
        Self::OwnExtentFooter,
        Self::CheckpointFooter,
        Self::CheckpointAppendix,
        Self::EvidenceFooter,
        Self::HostLeasePing,
        Self::HostLeasePong,
        Self::Events,
        Self::Metadata,
    ];

    /// Decodes `bytes` as one of it, as production does: what it holds, printed.
    pub fn decode(self, bytes: &[u8]) -> Result<String, Error> {
        fn shown<T: std::fmt::Debug>(decoded: Result<T, Error>) -> Result<String, Error> {
            decoded.map(|decoded| format!("{decoded:#?}"))
        }
        match self {
            Self::Record => shown(Record::decode(CELL, bytes)),
            Self::EpochState => shown(EpochState::decode(CELL, 4, 2, bytes)),
            Self::CollectorLease => shown(CollectorLease::decode(CELL, bytes)),
            Self::Identity => shown(identity::parse(bytes)),
            Self::Registry => shown(identity::parse_registry(bytes)),
            Self::Reference => shown(Reference::decode(bytes)),
            Self::Retired => shown(Retired::decode(bytes)),
            Self::Mirror => shown(Mirror::decode(bytes)),
            Self::BlockTaker => shown(BlockTaker::decode(bytes)),
            Self::SegmentFooter => shown(layout::decode_segment_footer(bytes)),
            Self::OwnExtentFooter => shown(layout::decode_own_extent_footer(bytes)),
            Self::CheckpointFooter => shown(checkpoint::Table::decode(bytes)),
            Self::CheckpointAppendix => shown(checkpoint::decode_appendix(bytes, FORMAT)),
            Self::EvidenceFooter => shown(evidence::Footer::decode(bytes)),
            Self::HostLeasePing => shown(LeasePing::decode(bytes)),
            Self::HostLeasePong => shown(LeasePong::decode(bytes)),
            Self::Events => shown(events::decode(bytes)),
            Self::Metadata => shown(metadata::Metadata::decode(bytes).map_err(Error::from)),
        }
    }
}

/// An object of a bucket's.
pub struct Sample {
    /// Its case's, in the golden corpus.
    pub name: &'static str,
    pub kind: Object,
    /// As it is encoded.
    pub bytes: Vec<u8>,
}

/// An object of every kind, of some more than one.
pub fn objects() -> Vec<Sample> {
    let sample = |name, kind, bytes| Sample { name, kind, bytes };
    let head = |name, head: Head| sample(name, Object::Record, Record::of(&head).encode().unwrap());
    let forking = Made::Forking { origin: origin(), version: 0xcd };
    let shredded = Head { shredded: true, epoch: Head::FINAL, token: u64::MAX, ..clone() };
    let own_extent = layout::own_extent_footer(ExtentId::new(CELL.id, 42));
    let checkpoint = table::encode_footer(&checkpoint_footer(), FORMAT.current);
    let appendix = checkpoint::encode_appendix_as(&[(8, 4, 4096), (9, 4, 8192)], FORMAT.current);
    let metadata = metadata::Metadata::at(formats::gates::CURRENT_STORAGE);
    vec![
        head("head-root", root()),
        head("head-forking", Head { made: forking, ..Head::default() }),
        sample("head-promoting", Object::Record, promoting().encode().unwrap()),
        head("head-shredded", shredded),
        head("head-peered", peered()),
        head("head-open", Head { open_host: Some(0xbeef_cafe_0007), ..root() }),
        head("head-without-copy", Head { copy: None, ..root() }),
        head("head-ephemeral", ephemeral()),
        sample("state", Object::EpochState, EpochState::of(&root(), 4, 2).encode()),
        sample("collector-lease", Object::CollectorLease, layout::encode(&collector_lease())),
        sample("identity", Object::Identity, layout::encode(&identity())),
        sample("registry", Object::Registry, layout::encode(&registry())),
        sample("reference", Object::Reference, layout::encode(&Reference::of(0x77))),
        sample("retired", Object::Retired, layout::encode(&Retired::NOW)),
        sample("mirror", Object::Mirror, layout::encode(&Mirror::NOW)),
        sample("mirror-copying", Object::Mirror, layout::encode(&Mirror::copying(0x42))),
        sample(
            "objectid",
            Object::BlockTaker,
            layout::encode(&BlockTaker::of_format(0x88, FORMAT.current)),
        ),
        sample(
            "segment-footer",
            Object::SegmentFooter,
            layout::encode_segment_footer(&segment_footer()),
        ),
        sample("own-extent-footer", Object::OwnExtentFooter, own_extent),
        sample("checkpoint-footer", Object::CheckpointFooter, checkpoint),
        sample("checkpoint-appendix", Object::CheckpointAppendix, appendix),
        sample("evidence-footer", Object::EvidenceFooter, layout::encode(&evidence_footer())),
        sample(
            "host-lease-ping",
            Object::HostLeasePing,
            LeasePing { format: FORMAT.current, generation: 1, seq: 7 }.encode().unwrap(),
        ),
        sample(
            "host-lease-pong",
            Object::HostLeasePong,
            LeasePong::of(1, 7, vec![OpenCellEntry { cell: CELL, epoch: 4 }]).encode().unwrap(),
        ),
        sample("events", Object::Events, events::encode(&events::EventLog::default())),
        sample("metadata", Object::Metadata, metadata.encode().unwrap()),
    ]
}

fn origin() -> Origin {
    Origin { parent: PARENT, at: 11, epoch: 2 }
}

/// The head of a cell taken, committed to and cut into a version.
fn root() -> Head {
    Head {
        owner: 0x1234_5678,
        made: Made::Root,
        kind: Some(CellKind::Disk),
        keks: vec![Kek { generation: 1, wrapped: Wrapped(vec![1, 2, 3, 4]) }],
        deks: vec![Dek { generation: 1, kek: 1, wrapped: Wrapped(vec![5, 6, 7, 8]) }],
        inherited: vec![InheritedDek {
            cell: PARENT,
            dek: Dek { generation: 2, kek: 1, wrapped: Wrapped(vec![9, 10]) },
        }],
        epoch: 4,
        opened: Some(1),
        holder: 0x99,
        token: 12,
        copy: Some(0xc0b0),
        end: 5,
        swaps: 7,
        runs: vec![(0, 1), (3, 4)],
        checkpoint: Some((3, 4)),
        versions: vec![Version { id: 0xab, at: 3, epoch: 4, shared: true }],
        ..Head::default()
    }
}

/// The head of a fork, never taken.
fn clone() -> Head {
    Head { owner: 0x66, made: Made::Clone(origin()), kind: Some(CellKind::Disk), ..Head::default() }
}

/// The head of a cell whose commits a backup peer keeps.
fn peered() -> Head {
    let addr = "10.0.1.42:9100".to_owned();
    let wal_peer = Some(WalPeer { epoch: 1, incarnation: WalId::Boot(PEER_BOOT), addr });
    Head { level: Some(Fsync::Wal), wal_peer, ..root() }
}

/// The head of an ephemeral cell.
fn ephemeral() -> Head {
    Head { ephemeral_owner: Some(0xfeed_face_0001), copy: Some(0xc0b1), ..clone() }
}

/// The record of an ephemeral cell whose promotion a build before began ([`Record::promoting`]).
fn promoting() -> Record {
    let ephemeral = Record::of(&ephemeral());
    Record { promoting: ephemeral.ephemeral_owner, ephemeral_owner: None, ..ephemeral }
}

fn collector_lease() -> CollectorLease {
    let kinds = BTreeMap::from([
        ("head".into(), Sum { objects: 1, bytes: 128 }),
        ("segment".into(), Sum { objects: 4, bytes: 65536 }),
    ]);
    CollectorLease {
        format: FORMAT.current,
        epoch: 9,
        holder: 0x42,
        until: 1_700_000_060_000,
        ended: 1_700_000_000_000,
        passed: Some(Passed {
            listing: Some([0xaa; 32]),
            usage: Usage { measured: 1_700_000_000_000, kinds },
        }),
    }
}

fn identity() -> Identity {
    Identity { format: FORMAT.current, number: 3, id: 0xdead_beef_cafe_0003 }
}

fn registry() -> Registry {
    let details = Details {
        provider: Some("s3".into()),
        region: Some("us-east-1".into()),
        url: Some("s3://cladefs-root/prefix".into()),
        endpoint: None,
        kms: Some("aws-kms://us-east-1?key=alias/cladefs-{tenant}".into()),
        master_key_id: Some("0123456789abcdef".into()),
    };
    let entry = |number, id| Entry { number, id, details: details.clone() };
    Registry {
        format: FORMAT.current,
        version: 2,
        buckets: vec![entry(1, 0x1111), entry(2, 0x2222)],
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
        },
    }
}

fn checkpoint_footer() -> TableFooter {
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
            Location { key: layout::segment(CELL, 9, 4).into(), offset: 4096, len: 8192 },
        )],
    });
    TableFooter {
        rest: layout::encode_versioned(&state),
        keys: vec![layout::segment(CELL, 8, 4).into(), layout::segment(CELL, 9, 4).into()],
        blocks: vec![Block {
            first: ExtentId::new(CELL.id, 5),
            offset: 0,
            len: 36,
            crc: 0x1234_5678,
        }],
        appendix: Appendix { offset: 36, len: 10, crc: 0x8765_4321 },
    }
}

fn evidence_footer() -> evidence::Footer {
    evidence::Footer { format: FORMAT.current, key: layout::evidence(PARENT, 7, 5, 0x2a) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// Every kind of object is read as it was written, refuses a version older or newer than this
    /// build's by name, and a byte past its end; and no change of its bytes panics its decoder.
    #[test]
    fn every_object_refuses_other_versions_and_trailing_bytes() {
        let mut seen = BTreeSet::new();
        for Sample { kind, bytes, .. } in objects() {
            seen.insert(kind);
            kind.decode(&bytes).unwrap_or_else(|err| panic!("{kind:?}: {err}"));
            formats::adversarial::assert_decoder_survives(&format!("{kind:?}"), &bytes, |bytes| {
                kind.decode(bytes)
            });
            // JSON, and a log of a magic number first: their own tests hold them to their versions.
            if matches!(kind, Object::Metadata | Object::Events) {
                continue;
            }
            let trailing = [&bytes[..], &[0]].concat();
            assert!(kind.decode(&trailing).is_err(), "{kind:?}: a trailing byte was accepted");
            for wrong in [0, FORMAT.oldest - 1, FORMAT.current + 1, u32::MAX] {
                let mut other = bytes.clone();
                other[..4].copy_from_slice(&wrong.to_le_bytes());
                let err = kind.decode(&other).expect_err("another version").to_string();
                let named = format!("bucket layout version {wrong}");
                assert!(err.contains(&named), "{kind:?}: version {wrong} refused as: {err}");
            }
        }
        assert_eq!(seen, BTreeSet::from(Object::ALL), "a kind with no sample");
    }

    /// A record or a state is written at the version of its bucket's storage version, and at none
    /// this build doesn't write (doc-28).
    #[test]
    fn a_record_is_of_its_buckets_version() {
        use formats::gates::{CURRENT_STORAGE, OLDEST_WRITABLE_STORAGE};
        let (record, state) = (Record::of(&root()), EpochState::of(&root(), 4, 2));
        for storage in 0..=CURRENT_STORAGE + 1 {
            let (record, state) =
                (record.encode_for_storage(storage), state.encode_for_storage(storage));
            if (OLDEST_WRITABLE_STORAGE..=CURRENT_STORAGE).contains(&storage) {
                let format = layout::format_for_storage(storage).unwrap();
                for (said, bytes) in [record.unwrap(), state.unwrap()] {
                    assert_eq!((said, &bytes[..4]), (format, &format.to_le_bytes()[..]));
                }
            } else {
                assert!(matches!(record, Err(Error::Gates(_))), "wrote at {storage}");
                assert!(matches!(state, Err(Error::Gates(_))), "wrote at {storage}");
            }
        }
    }

    /// Neither writes nor reads any of `records`.
    fn refused(records: impl IntoIterator<Item = Record>) {
        for bad in records {
            assert!(bad.encode().is_err(), "wrote {bad:?}");
            assert!(Record::decode(CELL, &layout::encode(&bad)).is_err(), "read {bad:?}");
        }
    }

    #[test]
    fn a_backup_peer_is_an_active_cells_alone() {
        let base = Record::of(&peered());
        let peer = base.wal_peer.clone().unwrap();
        let mut not_v7 = PEER_LEGACY;
        not_v7[6] = 0x40;
        let non_canonical_legacy = layout::wal_uuid_of_boot_id(PEER_BOOT);
        let of = |wal_peer| Record { wal_peer: Some(wal_peer), ..base.clone() };
        refused([
            Record { epoch: 0, ..base.clone() },
            Record { epoch: Head::FINAL, ..base.clone() },
            Record { shredded: true, ..base.clone() },
            Record { promoting: Some(7), ..base.clone() },
            Record { ephemeral_owner: Some(7), ..base.clone() },
            of(WalPeer { epoch: 0, ..peer.clone() }),
            of(WalPeer { epoch: base.epoch + 1, ..peer.clone() }),
            of(WalPeer { incarnation: WalId::Boot(0), ..peer.clone() }),
            of(WalPeer { incarnation: WalId::LegacyUuid(not_v7), ..peer.clone() }),
            of(WalPeer { incarnation: WalId::LegacyUuid(non_canonical_legacy), ..peer.clone() }),
            of(WalPeer { addr: String::new(), ..peer.clone() }),
            of(WalPeer { addr: "a".repeat(layout::MAX_WAL_PEER_ADDR_LEN + 1), ..peer.clone() }),
            of(WalPeer { addr: "10.0.1.42:9100\n".to_owned(), ..peer }),
        ]);
        // Storage 14 (layout 46) encodes `WalId::Boot` via deterministic wire UUIDv7 and decodes
        // right back to `WalId::Boot(PEER_BOOT)`.
        let (fmt14, bytes14) = base.encode_for_storage(14).unwrap();
        assert_eq!(fmt14, 46);
        let decoded14 = Record::decode(CELL, &bytes14).unwrap();
        assert_eq!(decoded14.wal_peer, base.wal_peer);
        // Legacy UUIDv7 also round-trips cleanly across v46 and v47.
        let legacy = Record {
            wal_peer: Some(WalPeer {
                epoch: 1,
                incarnation: WalId::LegacyUuid(PEER_LEGACY),
                addr: "10.0.1.42:9100".to_owned(),
            }),
            ..base
        };
        for storage in [14, 15] {
            let (_, bytes) = legacy.encode_for_storage(storage).unwrap();
            let decoded = Record::decode(CELL, &bytes).unwrap();
            assert_eq!(decoded.wal_peer, legacy.wal_peer, "storage {storage}");
        }
    }

    #[test]
    fn an_ephemeral_cell_is_owned_and_never_taken() {
        let base = Record::of(&ephemeral());
        refused([
            Record { ephemeral_owner: Some(0), ..base.clone() },
            Record { epoch: 1, ..base.clone() },
            Record { epoch: Head::FINAL, ..base.clone() },
            Record { promoting: Some(0xfeed_face_0001), ..base.clone() },
            Record { shredded: true, ..base.clone() },
            Record { holder: 1, ..base.clone() },
            Record { token: 1, ..base.clone() },
            Record { made: Made::Own, ..base.clone() },
        ]);
        // It uploads nothing: no state of it has an end.
        let state = EpochState { epoch: 0, end: 1, ..EpochState::default() };
        assert!(Head::joined(CELL, base, Some(state)).is_err());
    }

    #[test]
    fn an_open_host_is_an_active_persistent_cells_alone() {
        let taken = Record::of(&root());
        let on_host = Record::of(&ephemeral());
        refused([
            Record { open_host: Some(0), ..taken.clone() },
            Record {
                epoch: 0,
                holder: 0,
                token: 0,
                opened: None,
                copy: None,
                open_host: Some(7),
                ..taken.clone()
            },
            Record { epoch: Head::FINAL, copy: None, open_host: Some(7), ..taken.clone() },
            Record { shredded: true, open_host: Some(7), ..taken },
            Record { open_host: Some(7), ..on_host },
            Record { open_host: Some(7), ..promoting() },
        ]);
        // Storage 14 (layout 46) encodes without `open_host` and decodes back with `open_host: None`.
        let opened = Record::of(&Head { open_host: Some(0xbeef), ..root() });
        let (fmt14, bytes14) = opened.encode_for_storage(14).unwrap();
        assert_eq!(fmt14, 46);
        let decoded14 = Record::decode(CELL, &bytes14).unwrap();
        assert_eq!(decoded14.open_host, None);
        let (fmt15, bytes15) = opened.encode_for_storage(15).unwrap();
        assert_eq!(fmt15, 47);
        let decoded15 = Record::decode(CELL, &bytes15).unwrap();
        assert_eq!(decoded15.open_host, Some(0xbeef));
    }

    #[test]
    fn a_copy_is_a_live_cells_and_a_hosts_cell_has_one() {
        let [taken, on_host] = [root(), ephemeral()].map(|head| Record::of(&head));
        let never_taken = Record { epoch: 0, holder: 0, token: 0, opened: None, ..taken.clone() };
        refused([
            Record { copy: Some(0), ..taken.clone() },
            Record { epoch: Head::FINAL, ..taken },
            Record { copy: Some(0), ..on_host.clone() },
            Record { copy: None, ..on_host },
            Record { copy: None, ..promoting() },
            never_taken,
        ]);
    }
    /// A cell whose promotion a build before never finished reads as what it is, and is written so
    /// that it reads as that again: on its host, with whatever epoch and keys the promotion's take
    /// gave it, until a state holds its segments; persistent from then on, of no host's.
    #[test]
    fn a_cell_left_half_promoted_is_ephemeral_until_a_state_holds_it() {
        let joined = |record: &Record, state| match Head::joined(CELL, record.clone(), state) {
            Ok(crate::layout::Joined::Head(head)) => head,
            other => panic!("{record:?}: {other:?}"),
        };
        let untaken = promoting();
        let taken = Record { epoch: 2, holder: 9, swaps: 3, ..promoting() };
        for record in [&untaken, &taken] {
            let empty = EpochState { epoch: record.epoch, ..EpochState::default() };
            for state in [None, Some(empty)] {
                let head = joined(record, state);
                assert_eq!((head.ephemeral_owner, head.copy), (record.promoting, record.copy));
                let again = Record::decode(CELL, &Record::of(&head).encode().unwrap()).unwrap();
                assert_eq!(joined(&again, None).ephemeral_owner, record.promoting);
                assert_eq!((again.epoch, again.holder), (record.epoch, record.holder));
            }
        }
        let state = EpochState { epoch: 2, end: 1, closed_end: 0, ..EpochState::default() };
        let head = joined(&taken, Some(state));
        assert_eq!((head.ephemeral_owner, head.copy, head.end), (None, None, 1));
        let again = Record::decode(CELL, &Record::of(&head).encode().unwrap()).unwrap();
        assert_eq!((again.promoting, again.ephemeral_owner, again.copy), (None, None, None));
    }
}
