// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the bucket layout's golden corpus (doc-28, board 10038): every version this build
//! reads, of every kind of a bucket's objects ([`crate::samples`]), and the grammar of its keys.
//! The frames that hold them are pinned in `formats/extent-frame/`, and the objects that say a
//! version of a family of their own in that family's.

use crate::evidence::{self, Unit};
use crate::host_lease::{LeasePing, LeasePong};
use crate::identity::{Identity, Registry};
use crate::layout::{
    self, CellId, EpochState, FORMAT, Footer, Kind, Mirror, Record, Reference, Retired,
};
use crate::objectid::BlockTaker;
use crate::passed::CollectorLease;
use crate::recovery::State;
use crate::samples::{self, CELL, Object, Sample};
use extent_device::ExtentId;
use extent_frame::table::TableFooter;
use formats::TypeFingerprint;
use formats::golden::Family;
use std::collections::BTreeSet;

const CHILD: CellId = CellId { tenant: 0x3a, id: (2 << 48) | 9 };

#[test]
fn every_frozen_version_is_read() {
    formats::golden::check::<BucketLayout>(env!("CARGO_MANIFEST_DIR"));
}

/// Semantic conversion check for frozen v46 heads (doc-28, review #2006 #7780):
/// decodes every frozen `formats/bucket-layout/46/head-*.bin` as both `v46::Record` and current
/// `Record::decode`, asserts every field survives conversion with `open_host == None`, and
/// verifies `encode_for_storage(14)` reproduces the exact frozen v46 bytes.
#[test]
fn v46_heads_convert_semantically_to_current_and_roundtrip_to_v46() {
    let dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../formats/bucket-layout/46");
    let mut checked = 0usize;
    // Unit test outside the simulation: reads committed golden corpus files from the source tree.
    for entry in std::fs::read_dir(&dir).expect("formats/bucket-layout/46 missing") {
        let path = entry.unwrap().path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else { continue };
        if !name.starts_with("head-") || !name.ends_with(".bin") {
            continue;
        }
        // Unit test outside the simulation: reads committed golden corpus bytes from disk.
        let bytes = std::fs::read(&path).unwrap();
        let frozen: layout::v46::Record = layout::decode(&bytes).unwrap();
        let current = Record::decode(samples::CELL, &bytes).unwrap();
        assert_eq!(current.format, 46, "{name}");
        assert_eq!(current.owner, frozen.owner, "{name}");
        assert_eq!(current.made, frozen.made, "{name}");
        assert_eq!(current.kind, frozen.kind, "{name}");
        assert_eq!(current.keks, frozen.keks, "{name}");
        assert_eq!(current.shredded, frozen.shredded, "{name}");
        assert_eq!(current.deks, frozen.deks, "{name}");
        assert_eq!(current.inherited, frozen.inherited, "{name}");
        assert_eq!(current.epoch, frozen.epoch, "{name}");
        assert_eq!(current.holder, frozen.holder, "{name}");
        assert_eq!(current.token, frozen.token, "{name}");
        assert_eq!(current.swaps, frozen.swaps, "{name}");
        assert_eq!(current.promoting, frozen.promoting, "{name}");
        assert_eq!(current.opened, frozen.opened, "{name}");
        assert_eq!(current.level, frozen.level, "{name}");
        assert_eq!(current.copy, frozen.copy, "{name}");
        assert_eq!(current.ephemeral_owner, frozen.ephemeral_owner, "{name}");
        assert_eq!(current.wal_peer, frozen.wal_peer.map(layout::WalPeer::from), "{name}");
        assert_eq!(current.open_host, None, "{name}");
        let (fmt, reencoded) = current.encode_for_storage(14).unwrap();
        assert_eq!(fmt, 46, "{name}");
        assert_eq!(reencoded, bytes, "{name}: encode_for_storage(14) diverged from frozen v46");
        checked += 1;
    }
    assert!(checked >= 5, "expected at least 5 frozen v46 head cases, checked {checked}");
}

struct BucketLayout;

/// The samples of a bucket layout version.
fn objects() -> impl Iterator<Item = Sample> {
    samples::objects()
        .into_iter()
        // Of families of their own.
        .filter(|sample| !matches!(sample.kind, Object::Events | Object::Metadata))
}

fn evidence_units() -> Vec<Unit> {
    vec![
        Unit { extent: ExtentId::new(CELL.id, 1), mib: 0, first: 9 },
        Unit { extent: ExtentId::new(CELL.id, 2), mib: 3, first: 14 },
    ]
}

/// A key of every [`Kind`].
fn keys() -> Vec<String> {
    vec![
        layout::segment(CELL, 7, 2),
        extent_frame::segment::extent_key(CELL, 2, 4, ExtentId::new(CELL.id, 9)),
        layout::checkpoint(CELL, 7, 2),
        layout::state(CELL, 4, 2),
        layout::head(CELL),
        layout::objectid_block(0x2a),
        layout::IDENTITY.to_owned(),
        layout::BUCKETS.to_owned(),
        layout::kek(0x2a),
        layout::collector_lease(CELL),
        layout::reference(CELL, 7, CHILD),
        layout::retired(CELL, 7, CHILD),
        layout::pin(CELL, 7, 0x2a),
        layout::reader_pin(CELL, 7, 0x2a),
        layout::hold(CELL, 7, 0x1234, 0x2a),
        layout::mirror(CELL, 7),
        layout::decommissioned(0x1234, 0x2a),
        layout::host_lease_ping(0x2a),
        layout::host_lease_pong(0x2a),
        layout::evidence(CELL, 7, 5, 0x2a),
        "unknown/key".to_owned(),
    ]
}

/// The kinds of key there are: a new one is added here, or this doesn't compile.
const KINDS: usize = {
    let any = Kind::Unknown;
    match any {
        Kind::Segment { .. }
        | Kind::Extent { .. }
        | Kind::Checkpoint { .. }
        | Kind::State { .. }
        | Kind::Head { .. }
        | Kind::ObjectIds { .. }
        | Kind::Identity
        | Kind::Buckets
        | Kind::Kek { .. }
        | Kind::CollectorLease { .. }
        | Kind::Reference { .. }
        | Kind::Retired { .. }
        | Kind::Pin { .. }
        | Kind::ReaderPin { .. }
        | Kind::Hold { .. }
        | Kind::Mirror { .. }
        | Kind::Decommissioned { .. }
        | Kind::HostLeasePing { .. }
        | Kind::HostLeasePong { .. }
        | Kind::Evidence { .. }
        | Kind::Unknown => 21,
    }
};

/// What each of `keys`, a line each, says.
fn read_keys(keys: &[u8]) -> Result<String, String> {
    let keys = std::str::from_utf8(keys).map_err(|err| err.to_string())?;
    let mut said = String::new();
    for key in keys.lines() {
        let (kind, owner, routed) = (layout::kind(key), layout::owner(key), layout::routed_to(key));
        let name = kind.name();
        said += &format!("{key} => {kind:?} (name={name}, owner={owner:?}, routed={routed:?})\n");
    }
    Ok(said)
}

impl Family for BucketLayout {
    const FORMAT: formats::Format = FORMAT;

    fn write() -> Vec<(&'static str, Vec<u8>)> {
        let written = keys();
        let kinds: BTreeSet<_> = written.iter().map(|key| layout::kind(key).name()).collect();
        assert_eq!(kinds.len(), KINDS, "a kind with no key: {kinds:?}");
        objects()
            .map(|sample| (sample.name, sample.bytes))
            .chain([
                ("evidence-units", layout::encode(&evidence_units())),
                ("keys", written.join("\n").into_bytes()),
            ])
            .collect()
    }

    fn written(version: u32, case: &str, bytes: &[u8]) -> Result<String, String> {
        match version {
            46 => decoded_v46(case, bytes),
            47 => decoded(case, bytes),
            _ => Err(format!("no decoder of version {version}")),
        }
    }

    fn read(case: &str, bytes: &[u8]) -> Result<(), String> {
        decoded(case, bytes).map(drop)
    }

    fn fingerprint(version: u32) -> Option<String> {
        let base = |record_fp: String| {
            vec![
                ("Record", record_fp),
                ("EpochState", EpochState::fingerprint()),
                ("CollectorLease", CollectorLease::fingerprint()),
                ("Identity", Identity::fingerprint()),
                ("Registry", Registry::fingerprint()),
                ("Reference", Reference::fingerprint()),
                ("Retired", Retired::fingerprint()),
                ("Mirror", Mirror::fingerprint()),
                ("BlockTaker", BlockTaker::fingerprint()),
                ("Footer", Footer::fingerprint()),
                ("OwnExtent", ExtentId::fingerprint()),
                ("TableFooter", TableFooter::fingerprint()),
                ("State", State::fingerprint()),
                ("EvidenceFooter", evidence::Footer::fingerprint()),
                ("EvidenceUnit", Unit::fingerprint()),
            ]
        };
        let types = match version {
            46 => base(layout::v46::Record::fingerprint()),
            47 => {
                let mut t = base(Record::fingerprint());
                t.push(("LeasePing", LeasePing::fingerprint()));
                t.push(("LeasePong", LeasePong::fingerprint()));
                t
            }
            _ => panic!("no types of version {version}"),
        };
        Some(types.into_iter().map(|(name, layout)| format!("{name} = {layout}\n")).collect())
    }
}

/// Decodes a frozen v46 case using v46's frozen types (`v46::Record`).
fn decoded_v46(case: &str, bytes: &[u8]) -> Result<String, String> {
    if case.starts_with("head-") {
        let record: layout::v46::Record = layout::decode(bytes).map_err(|err| err.to_string())?;
        return Ok(format!("{record:#?}"));
    }
    decoded(case, bytes)
}

/// `bytes`, the case `case`, as this build's readers read it, as its `{:#?}`.
fn decoded(case: &str, bytes: &[u8]) -> Result<String, String> {
    match case {
        "keys" => read_keys(bytes),
        "evidence-units" => layout::decode::<Vec<Unit>>(bytes)
            .map(|units| format!("{units:#?}"))
            .map_err(|err| err.to_string()),
        _ => {
            let sample = objects().find(|sample| sample.name == case);
            let sample = sample.ok_or_else(|| format!("no case {case}"))?;
            sample.kind.decode(bytes).map_err(|err| err.to_string())
        }
    }
}
