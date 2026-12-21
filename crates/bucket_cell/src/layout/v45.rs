// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Protobuf wire codecs (`prost::Message` with `#[prost(unknown_fields)]`) for `bucket layout`
//! v45+ (`STORAGE_KEEP_UNKNOWN_FIELDS`).
//!
//! Every object keeps its 4-byte LE format version prefix followed by a Protobuf message. Untrusted
//! input is size-capped before `prost::Message::decode`, then validated once at the boundary
//! (collection limits, duplicate IDs, exact fixed-array sizes, known enum values, and non-colliding
//! unknown tags). Writers enforce the same limits.

use super::{
    ActiveWal, CellId, EpochState, FastWal, Fsync, Location, MAX_VERSIONS, Mirror, MirrorState,
    Origin, Record, Reference, Retired, SharedWal, SharedWalKey, Transfer, Version, WalPeer,
};
use crate::Error;
use crate::cell::Kind as CellKind;
use crate::identity::{Details, Entry, Identity, Registry};
use crate::keys::{Dek, InheritedDek, Kek};
use crate::passed::{CollectorLease, Passed, Sum, Usage};
use crate::record::Made;
use crate::recovery::{Begun, State};
use extent_device::ExtentId;
use extent_frame::spent::Spent;
use extent_keys::Wrapped;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

/// First bucket layout version using Protobuf wire encoding so fields added by newer builds are
/// preserved across rewrites and copies.
pub const PROTO_MIN_VERSION: u32 = 45;

pub(crate) const MAX_RECORD_BYTES: usize = 4 << 20;
pub(crate) const MAX_STATE_BYTES: usize = 4 << 20;
/// Checkpoint `recovery::State` wire limit matches v44's `extent_frame::MAX_FOOTER_LEN` (64 MiB).
/// Spent runs are packed delta-encoded varints so every `Spent` set that fit inside v44's 64 MiB
/// fixint bincode footer (up to 4,194,304 runs) encodes strictly smaller in v45 (worst-case
/// <= 50.3 MiB across `0..=u64::MAX`, and ~2–4 B/run for typical fragmented cells).
pub(crate) const MAX_CHECKPOINT_STATE_BYTES: usize = extent_frame::MAX_FOOTER_LEN as usize;
pub(crate) const MAX_LEASE_BYTES: usize = 1 << 20;
pub(crate) const MAX_REGISTRY_BYTES: usize = 1 << 20;
pub(crate) const MAX_SMALL_BYTES: usize = 64 << 10;
/// Checkpoint appendix lives in table data (not the footer), bounded by `MAX_PARTS * PART` as in
/// v44 rather than `MAX_FOOTER_LEN` or an artificial entry cap.
pub(crate) const MAX_APPENDIX_BYTES: u64 = extent_frame::MAX_PARTS * extent_frame::PART;
#[cfg(feature = "full")]
pub(crate) const MAX_EVIDENCE_BYTES: usize = 16 << 20;

pub(crate) const MAX_KEKS: usize = 1024;
pub(crate) const MAX_DEKS: usize = 1024;
pub(crate) const MAX_INHERITED: usize = 4096;
pub(crate) const MAX_RUNS: usize = 65_536;
pub(crate) const MAX_DROPPED: usize = 65_536;
pub(crate) const MAX_USAGE_KINDS: usize = 1024;
pub(crate) const MAX_REGISTRY_BUCKETS: usize = 4096;
/// Consistent with `MAX_CHECKPOINT_STATE_BYTES` (2 B/run minimum for packed delta varints); the
/// byte cap above is the hard wire bound.
pub(crate) const MAX_SPENT_RUNS: usize = MAX_CHECKPOINT_STATE_BYTES / 2;
pub(crate) const MAX_BEGUN_RUNS: usize = MAX_CHECKPOINT_STATE_BYTES / 16;

fn corrupt(what: &str, why: impl std::fmt::Display) -> Error {
    Error::Corrupt(format!("{what}: {why}"))
}

fn check_len(what: &str, len: usize, max: usize) -> Result<(), Error> {
    if len > max {
        return Err(corrupt(what, format!("{len} bytes exceeds limit of {max}")));
    }
    Ok(())
}

pub(crate) fn check_unknown_tags(
    what: &str,
    unknown: &prost::UnknownFieldList,
    known: &[u32],
) -> Result<(), Error> {
    for (tag, _) in unknown.iter() {
        if known.contains(&tag) {
            return Err(corrupt(what, format!("unknown_fields collides with known tag {tag}")));
        }
    }
    Ok(())
}

fn reject_tuple_unknown(what: &str, unknown: &prost::UnknownFieldList) -> Result<(), Error> {
    if !unknown.is_empty() {
        return Err(corrupt(what, "unexpected unknown fields on fixed tuple"));
    }
    Ok(())
}

fn finish_encode<M: prost::Message>(
    what: &str,
    format: u32,
    msg: &M,
    max: usize,
) -> Result<Vec<u8>, Error> {
    let body_len = msg.encoded_len();
    let total = 4usize.saturating_add(body_len);
    check_len(what, total, max)?;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&format.to_le_bytes());
    msg.encode(&mut out).expect("Vec<u8> has unbounded capacity");
    Ok(out)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn decode_body<M: prost::Message + Default>(
    what: &str,
    full_bytes: &[u8],
    max: usize,
) -> Result<M, Error> {
    check_len(what, full_bytes.len(), max)?;
    let rest = full_bytes.get(4..).ok_or_else(|| corrupt(what, "missing version"))?;
    M::decode(rest).map_err(|err| corrupt(what, format!("protobuf decode: {err}")))
}

fn cell_kind_to_u32(kind: CellKind) -> u32 {
    match kind {
        CellKind::RemovedFxfs => 0,
        CellKind::Sqlite => 1,
        CellKind::Memory => 2,
        CellKind::Disk => 3,
    }
}

fn cell_kind_from_u32(val: u32) -> Result<CellKind, Error> {
    match val {
        0 => Ok(CellKind::RemovedFxfs),
        1 => Ok(CellKind::Sqlite),
        2 => Ok(CellKind::Memory),
        3 => Ok(CellKind::Disk),
        other => Err(corrupt("record", format!("unknown cell kind {other}"))),
    }
}

fn fsync_to_u32(fsync: Fsync) -> u32 {
    match fsync {
        Fsync::Ordered => 0,
        Fsync::Replicated => 1,
        Fsync::FastWal => 2,
        Fsync::Wal => 3,
    }
}

fn fsync_from_u32(val: u32) -> Result<Fsync, Error> {
    match val {
        0 => Ok(Fsync::Ordered),
        1 => Ok(Fsync::Replicated),
        2 => Ok(Fsync::FastWal),
        3 => Ok(Fsync::Wal),
        other => Err(corrupt("fsync", format!("unknown fsync level {other}"))),
    }
}

// ---------------------------------------------------------------------------
// Record & EpochState
// ---------------------------------------------------------------------------

// Fixed tuple wire wrappers (`ProtoRunPair`, `ProtoBegunRun`, `ProtoEvidenceUnit`) capture
// unknown fields only to refuse them loudly as `Corrupt` on decode so the non-extensible contract
// never silently drops fields. Every structured domain message and nested sub-message below
// preserves unknown fields verbatim across rewrites and copies.

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoEmpty {
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoOrigin {
    #[prost(uint64, tag = "1")]
    parent_tenant: u64,
    #[prost(uint64, tag = "2")]
    parent_id: u64,
    #[prost(uint64, tag = "3")]
    at: u64,
    #[prost(uint64, tag = "4")]
    epoch: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoForking {
    #[prost(message, optional, tag = "1")]
    origin: Option<ProtoOrigin>,
    #[prost(uint64, tag = "2")]
    version: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Oneof)]
enum ProtoMadeKind {
    #[prost(message, tag = "1")]
    Root(ProtoEmpty),
    #[prost(message, tag = "2")]
    Own(ProtoEmpty),
    #[prost(message, tag = "3")]
    Forking(ProtoForking),
    #[prost(message, tag = "4")]
    Clone(ProtoOrigin),
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoMade {
    #[prost(oneof = "ProtoMadeKind", tags = "1, 2, 3, 4")]
    kind: Option<ProtoMadeKind>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoKek {
    #[prost(uint32, tag = "1")]
    generation: u32,
    #[prost(bytes = "vec", tag = "2")]
    wrapped: Vec<u8>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoDek {
    #[prost(uint32, tag = "1")]
    generation: u32,
    #[prost(uint32, tag = "2")]
    kek: u32,
    #[prost(bytes = "vec", tag = "3")]
    wrapped: Vec<u8>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoInheritedDek {
    #[prost(uint64, tag = "1")]
    cell_tenant: u64,
    #[prost(uint64, tag = "2")]
    cell_id: u64,
    #[prost(message, optional, tag = "3")]
    dek: Option<ProtoDek>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoWalPeer {
    #[prost(uint64, tag = "1")]
    epoch: u64,
    #[prost(bytes = "vec", tag = "2")]
    incarnation: Vec<u8>,
    #[prost(string, tag = "3")]
    addr: String,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoRunPair {
    #[prost(uint64, tag = "1")]
    from: u64,
    #[prost(uint64, tag = "2")]
    epoch: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoCheckpointRef {
    #[prost(uint64, tag = "1")]
    segment: u64,
    #[prost(uint64, tag = "2")]
    epoch: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoVersion {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(uint64, tag = "2")]
    at: u64,
    #[prost(uint64, tag = "3")]
    epoch: u64,
    #[prost(bool, tag = "4")]
    shared: bool,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoSharedWalKey {
    #[prost(uint32, tag = "1")]
    dek_generation: u32,
    #[prost(bytes = "vec", tag = "2")]
    wrapped: Vec<u8>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoSharedWal {
    #[prost(uint64, tag = "1")]
    host_incarnation: u64,
    #[prost(uint64, tag = "2")]
    stream_epoch: u64,
    #[prost(uint64, tag = "3")]
    start_seg: u64,
    #[prost(message, optional, tag = "4")]
    key: Option<ProtoSharedWalKey>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoActiveWal {
    #[prost(uint64, tag = "1")]
    epoch: u64,
    #[prost(string, tag = "2")]
    bucket: String,
    #[prost(message, optional, tag = "3")]
    shared: Option<ProtoSharedWal>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoFastWal {
    #[prost(uint32, tag = "1")]
    fsync: u32,
    #[prost(message, optional, tag = "2")]
    active: Option<ProtoActiveWal>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoEpochState {
    #[prost(uint64, tag = "1")]
    epoch: u64,
    #[prost(uint64, tag = "2")]
    n: u64,
    #[prost(uint64, tag = "3")]
    end: u64,
    #[prost(message, repeated, tag = "4")]
    runs: Vec<ProtoRunPair>,
    #[prost(uint64, tag = "5")]
    closed_end: u64,
    #[prost(message, optional, tag = "6")]
    checkpoint: Option<ProtoCheckpointRef>,
    #[prost(message, repeated, tag = "7")]
    versions: Vec<ProtoVersion>,
    #[prost(uint64, repeated, tag = "8")]
    dropped: Vec<u64>,
    #[prost(message, optional, tag = "9")]
    fast_wal: Option<ProtoFastWal>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoRecord {
    #[prost(uint64, tag = "1")]
    owner: u64,
    #[prost(message, optional, tag = "2")]
    made: Option<ProtoMade>,
    #[prost(uint32, optional, tag = "3")]
    kind: Option<u32>,
    #[prost(message, repeated, tag = "4")]
    keks: Vec<ProtoKek>,
    #[prost(bool, tag = "5")]
    shredded: bool,
    #[prost(message, repeated, tag = "6")]
    deks: Vec<ProtoDek>,
    #[prost(message, repeated, tag = "7")]
    inherited: Vec<ProtoInheritedDek>,
    #[prost(uint64, tag = "8")]
    epoch: u64,
    #[prost(uint64, tag = "9")]
    holder: u64,
    #[prost(uint64, tag = "10")]
    token: u64,
    #[prost(uint64, tag = "11")]
    swaps: u64,
    #[prost(uint64, optional, tag = "12")]
    promoting: Option<u64>,
    #[prost(uint64, optional, tag = "13")]
    opened: Option<u64>,
    #[prost(message, optional, tag = "14")]
    legacy: Option<ProtoEpochState>,
    #[prost(uint64, tag = "15")]
    paths_from: u64,
    #[prost(uint64, optional, tag = "16")]
    origin_paths_from: Option<u64>,
    #[prost(uint32, optional, tag = "17")]
    level: Option<u32>,
    #[prost(bytes = "vec", optional, tag = "18")]
    wal: Option<Vec<u8>>,
    #[prost(string, optional, tag = "19")]
    transfer_json: Option<String>,
    #[prost(uint64, optional, tag = "20")]
    ephemeral_owner: Option<u64>,
    #[prost(message, optional, tag = "21")]
    wal_peer: Option<ProtoWalPeer>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

const RECORD_KNOWN_TAGS: &[u32] =
    &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21];
const MADE_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4];
const FORKING_KNOWN_TAGS: &[u32] = &[1, 2];
const ORIGIN_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4];
const KEK_KNOWN_TAGS: &[u32] = &[1, 2];
const DEK_KNOWN_TAGS: &[u32] = &[1, 2, 3];
const INHERITED_DEK_KNOWN_TAGS: &[u32] = &[1, 2, 3];
const WAL_PEER_KNOWN_TAGS: &[u32] = &[1, 2, 3];
const EPOCH_STATE_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4, 5, 6, 7, 8, 9];
const CHECKPOINT_REF_KNOWN_TAGS: &[u32] = &[1, 2];
const VERSION_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4];
const FAST_WAL_KNOWN_TAGS: &[u32] = &[1, 2];
const ACTIVE_WAL_KNOWN_TAGS: &[u32] = &[1, 2, 3];
const SHARED_WAL_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4];
const SHARED_WAL_KEY_KNOWN_TAGS: &[u32] = &[1, 2];

fn origin_to_proto(o: Origin, unknown: &prost::UnknownFieldList) -> ProtoOrigin {
    ProtoOrigin {
        parent_tenant: o.parent.tenant,
        parent_id: o.parent.id,
        at: o.at,
        epoch: o.epoch,
        unknown_fields: unknown.clone(),
    }
}

fn origin_from_proto(o: ProtoOrigin) -> (Origin, prost::UnknownFieldList) {
    (
        Origin {
            parent: CellId { tenant: o.parent_tenant, id: o.parent_id },
            at: o.at,
            epoch: o.epoch,
        },
        o.unknown_fields,
    )
}

fn state_to_proto(s: &EpochState) -> Result<ProtoEpochState, Error> {
    validate_epoch_state_collections(s)?;
    Ok(ProtoEpochState {
        epoch: s.epoch,
        n: s.n,
        end: s.end,
        runs: s
            .runs
            .iter()
            .map(|&(from, epoch)| ProtoRunPair {
                from,
                epoch,
                unknown_fields: prost::UnknownFieldList::new(),
            })
            .collect(),
        closed_end: s.closed_end,
        checkpoint: s.checkpoint.map(|(segment, epoch)| ProtoCheckpointRef {
            segment,
            epoch,
            unknown_fields: s.checkpoint_unknown.clone(),
        }),
        versions: s
            .versions
            .iter()
            .map(|v| ProtoVersion {
                id: v.id,
                at: v.at,
                epoch: v.epoch,
                shared: v.shared,
                unknown_fields: s.versions_unknown.get(&v.id).cloned().unwrap_or_default(),
            })
            .collect(),
        dropped: s.dropped.clone(),
        fast_wal: s.fast_wal.as_ref().map(|fw| ProtoFastWal {
            fsync: fsync_to_u32(fw.fsync),
            active: fw.active.as_ref().map(|a| ProtoActiveWal {
                epoch: a.epoch,
                bucket: a.bucket.clone(),
                shared: a.shared.map(|sh| ProtoSharedWal {
                    host_incarnation: sh.host_incarnation,
                    stream_epoch: sh.stream_epoch,
                    start_seg: sh.start_seg,
                    key: sh.key.map(|k| ProtoSharedWalKey {
                        dek_generation: k.dek_generation,
                        wrapped: k.wrapped.to_vec(),
                        unknown_fields: a.shared_key_unknown.clone(),
                    }),
                    unknown_fields: a.shared_unknown.clone(),
                }),
                unknown_fields: a.unknown.clone(),
            }),
            unknown_fields: fw.unknown.clone(),
        }),
        unknown_fields: s.unknown.clone(),
    })
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn state_from_proto(format: u32, p: ProtoEpochState) -> Result<EpochState, Error> {
    let fast_wal = match p.fast_wal {
        None => None,
        Some(fw) => {
            let fsync = fsync_from_u32(fw.fsync)?;
            let active = match fw.active {
                None => None,
                Some(a) => {
                    let mut shared_unknown = prost::UnknownFieldList::new();
                    let mut shared_key_unknown = prost::UnknownFieldList::new();
                    let shared = match a.shared {
                        None => None,
                        Some(sh) => {
                            shared_unknown = sh.unknown_fields;
                            let key = match sh.key {
                                None => None,
                                Some(k) => {
                                    shared_key_unknown = k.unknown_fields;
                                    let wrapped: [u8; extent_keys::WRAPPED_LEN] =
                                        k.wrapped.try_into().map_err(|v: Vec<u8>| {
                                            corrupt(
                                                "epoch state",
                                                format!("shared WAL key length {}", v.len()),
                                            )
                                        })?;
                                    Some(SharedWalKey { dek_generation: k.dek_generation, wrapped })
                                }
                            };
                            Some(SharedWal {
                                host_incarnation: sh.host_incarnation,
                                stream_epoch: sh.stream_epoch,
                                start_seg: sh.start_seg,
                                key,
                            })
                        }
                    };
                    Some(ActiveWal {
                        epoch: a.epoch,
                        bucket: a.bucket,
                        shared,
                        unknown: a.unknown_fields,
                        shared_unknown,
                        shared_key_unknown,
                    })
                }
            };
            Some(FastWal { fsync, active, unknown: fw.unknown_fields })
        }
    };
    let (checkpoint, checkpoint_unknown) = match p.checkpoint {
        None => (None, prost::UnknownFieldList::new()),
        Some(c) => (Some((c.segment, c.epoch)), c.unknown_fields),
    };
    let mut versions = Vec::with_capacity(p.versions.len());
    let mut versions_unknown = BTreeMap::new();
    for v in p.versions {
        if !v.unknown_fields.is_empty() {
            versions_unknown.insert(v.id, v.unknown_fields);
        }
        versions.push(Version { id: v.id, at: v.at, epoch: v.epoch, shared: v.shared });
    }
    let mut runs = Vec::with_capacity(p.runs.len());
    for r in p.runs {
        reject_tuple_unknown("epoch state run", &r.unknown_fields)?;
        runs.push((r.from, r.epoch));
    }
    let state = EpochState {
        format,
        epoch: p.epoch,
        n: p.n,
        end: p.end,
        runs,
        closed_end: p.closed_end,
        checkpoint,
        versions,
        dropped: p.dropped,
        fast_wal,
        unknown: p.unknown_fields,
        checkpoint_unknown,
        versions_unknown,
    };
    validate_epoch_state_collections(&state)?;
    Ok(state)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn validate_epoch_state_collections(s: &EpochState) -> Result<(), Error> {
    check_unknown_tags("epoch state", &s.unknown, EPOCH_STATE_KNOWN_TAGS)?;
    check_unknown_tags("checkpoint ref", &s.checkpoint_unknown, CHECKPOINT_REF_KNOWN_TAGS)?;
    for u in s.versions_unknown.values() {
        check_unknown_tags("version", u, VERSION_KNOWN_TAGS)?;
    }
    if let Some(fw) = &s.fast_wal {
        check_unknown_tags("fast_wal", &fw.unknown, FAST_WAL_KNOWN_TAGS)?;
        if let Some(a) = &fw.active {
            check_unknown_tags("active_wal", &a.unknown, ACTIVE_WAL_KNOWN_TAGS)?;
            check_unknown_tags("shared_wal", &a.shared_unknown, SHARED_WAL_KNOWN_TAGS)?;
            check_unknown_tags("shared_wal_key", &a.shared_key_unknown, SHARED_WAL_KEY_KNOWN_TAGS)?;
        }
    }
    if s.runs.len() > MAX_RUNS {
        return Err(corrupt("epoch state", format!("{} runs exceeds {MAX_RUNS}", s.runs.len())));
    }
    if s.versions.len() > MAX_VERSIONS {
        return Err(corrupt(
            "epoch state",
            format!("{} versions exceeds {MAX_VERSIONS}", s.versions.len()),
        ));
    }
    let mut version_ids = HashSet::with_capacity(s.versions.len());
    for v in &s.versions {
        if !version_ids.insert(v.id) {
            return Err(corrupt("epoch state", format!("duplicate version id {}", v.id)));
        }
    }
    if s.dropped.len() > MAX_DROPPED {
        return Err(corrupt(
            "epoch state",
            format!("{} dropped versions exceeds {MAX_DROPPED}", s.dropped.len()),
        ));
    }
    Ok(())
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn validate_record_collections(r: &Record) -> Result<(), Error> {
    check_unknown_tags("record", &r.unknown, RECORD_KNOWN_TAGS)?;
    check_unknown_tags("made", &r.made_unknown, MADE_KNOWN_TAGS)?;
    match r.made {
        Made::Forking { .. } => {
            check_unknown_tags("made forking", &r.made_variant_unknown, FORKING_KNOWN_TAGS)?;
            check_unknown_tags("origin", &r.origin_unknown, ORIGIN_KNOWN_TAGS)?;
        }
        Made::Clone(_) => {
            check_unknown_tags("origin", &r.origin_unknown, ORIGIN_KNOWN_TAGS)?;
        }
        Made::Root | Made::Own => {}
    }
    if let Some(peer) = &r.wal_peer {
        check_unknown_tags("wal_peer", &peer.unknown, WAL_PEER_KNOWN_TAGS)?;
    }
    if r.keks.len() > MAX_KEKS {
        return Err(corrupt("record", format!("{} keks exceeds {MAX_KEKS}", r.keks.len())));
    }
    let mut kek_gens = HashSet::with_capacity(r.keks.len());
    for k in &r.keks {
        check_unknown_tags("kek", &k.unknown, KEK_KNOWN_TAGS)?;
        if !kek_gens.insert(k.generation) {
            return Err(corrupt("record", format!("duplicate KEK generation {}", k.generation)));
        }
    }
    if r.deks.len() > MAX_DEKS {
        return Err(corrupt("record", format!("{} deks exceeds {MAX_DEKS}", r.deks.len())));
    }
    let mut dek_gens = HashSet::with_capacity(r.deks.len());
    for d in &r.deks {
        check_unknown_tags("dek", &d.unknown, DEK_KNOWN_TAGS)?;
        if !dek_gens.insert(d.generation) {
            return Err(corrupt("record", format!("duplicate DEK generation {}", d.generation)));
        }
    }
    if r.inherited.len() > MAX_INHERITED {
        return Err(corrupt(
            "record",
            format!("{} inherited DEKs exceeds {MAX_INHERITED}", r.inherited.len()),
        ));
    }
    let mut inh_keys = HashSet::with_capacity(r.inherited.len());
    for inh in &r.inherited {
        check_unknown_tags("inherited dek", &inh.unknown, INHERITED_DEK_KNOWN_TAGS)?;
        check_unknown_tags("inherited dek inner", &inh.dek.unknown, DEK_KNOWN_TAGS)?;
        if !inh_keys.insert((inh.cell, inh.dek.generation)) {
            return Err(corrupt(
                "record",
                format!("duplicate inherited DEK ({}, gen {})", inh.cell, inh.dek.generation),
            ));
        }
    }
    if let Some(legacy) = &r.legacy {
        validate_epoch_state_collections(legacy)?;
    }
    Ok(())
}

pub(crate) fn encode_record(r: &Record, format: u32) -> Result<Vec<u8>, Error> {
    validate_record_collections(r)?;
    let made = ProtoMade {
        kind: Some(match r.made {
            Made::Root => {
                ProtoMadeKind::Root(ProtoEmpty { unknown_fields: r.made_variant_unknown.clone() })
            }
            Made::Own => {
                ProtoMadeKind::Own(ProtoEmpty { unknown_fields: r.made_variant_unknown.clone() })
            }
            Made::Forking { origin, version } => ProtoMadeKind::Forking(ProtoForking {
                origin: Some(origin_to_proto(origin, &r.origin_unknown)),
                version,
                unknown_fields: r.made_variant_unknown.clone(),
            }),
            Made::Clone(origin) => ProtoMadeKind::Clone(origin_to_proto(origin, &r.origin_unknown)),
        }),
        unknown_fields: r.made_unknown.clone(),
    };
    let transfer_json = r.transfer.as_ref().map(Transfer::to_json).transpose()?;
    let legacy = r.legacy.as_ref().map(state_to_proto).transpose()?;
    let proto = ProtoRecord {
        owner: r.owner,
        made: Some(made),
        kind: r.kind.map(cell_kind_to_u32),
        keks: r
            .keks
            .iter()
            .map(|k| ProtoKek {
                generation: k.generation,
                wrapped: k.wrapped.0.clone(),
                unknown_fields: k.unknown.clone(),
            })
            .collect(),
        shredded: r.shredded,
        deks: r
            .deks
            .iter()
            .map(|d| ProtoDek {
                generation: d.generation,
                kek: d.kek,
                wrapped: d.wrapped.0.clone(),
                unknown_fields: d.unknown.clone(),
            })
            .collect(),
        inherited: r
            .inherited
            .iter()
            .map(|inh| ProtoInheritedDek {
                cell_tenant: inh.cell.tenant,
                cell_id: inh.cell.id,
                dek: Some(ProtoDek {
                    generation: inh.dek.generation,
                    kek: inh.dek.kek,
                    wrapped: inh.dek.wrapped.0.clone(),
                    unknown_fields: inh.dek.unknown.clone(),
                }),
                unknown_fields: inh.unknown.clone(),
            })
            .collect(),
        epoch: r.epoch,
        holder: r.holder,
        token: r.token,
        swaps: r.swaps,
        promoting: r.promoting,
        opened: r.opened,
        legacy,
        paths_from: r.paths_from,
        origin_paths_from: r.origin_paths_from,
        level: r.level.map(fsync_to_u32),
        wal: r.wal.map(|w| w.to_vec()),
        transfer_json,
        ephemeral_owner: r.ephemeral_owner,
        wal_peer: r.wal_peer.as_ref().map(|p| ProtoWalPeer {
            epoch: p.epoch,
            incarnation: p.incarnation.to_vec(),
            addr: p.addr.clone(),
            unknown_fields: p.unknown.clone(),
        }),
        unknown_fields: r.unknown.clone(),
    };
    finish_encode("record", format, &proto, MAX_RECORD_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_record(format: u32, bytes: &[u8]) -> Result<Record, Error> {
    let p: ProtoRecord = decode_body("record", bytes, MAX_RECORD_BYTES)?;
    let made_msg = p.made.ok_or_else(|| corrupt("record", "missing made"))?;
    let made_unknown = made_msg.unknown_fields;
    let mut made_variant_unknown = prost::UnknownFieldList::new();
    let mut origin_unknown = prost::UnknownFieldList::new();
    let made = match made_msg.kind {
        Some(ProtoMadeKind::Root(e)) => {
            made_variant_unknown = e.unknown_fields;
            Made::Root
        }
        Some(ProtoMadeKind::Own(e)) => {
            made_variant_unknown = e.unknown_fields;
            Made::Own
        }
        Some(ProtoMadeKind::Forking(f)) => {
            made_variant_unknown = f.unknown_fields;
            let proto_origin =
                f.origin.ok_or_else(|| corrupt("record", "missing Forking origin"))?;
            let (origin, ou) = origin_from_proto(proto_origin);
            origin_unknown = ou;
            Made::Forking { origin, version: f.version }
        }
        Some(ProtoMadeKind::Clone(proto_origin)) => {
            let (origin, ou) = origin_from_proto(proto_origin);
            origin_unknown = ou;
            Made::Clone(origin)
        }
        None => return Err(corrupt("record", "missing made variant")),
    };
    let kind = p.kind.map(cell_kind_from_u32).transpose()?;
    let level = p.level.map(fsync_from_u32).transpose()?;
    let wal = match p.wal {
        None => None,
        Some(w) => {
            let arr: [u8; 16] = w
                .try_into()
                .map_err(|v: Vec<u8>| corrupt("record", format!("WAL UUID length {}", v.len())))?;
            Some(arr)
        }
    };
    let transfer = p.transfer_json.as_deref().map(Transfer::from_json).transpose()?;
    let wal_peer = match p.wal_peer {
        None => None,
        Some(wp) => {
            let inc: [u8; 16] = wp.incarnation.try_into().map_err(|v: Vec<u8>| {
                corrupt("record", format!("wal_peer incarnation length {}", v.len()))
            })?;
            Some(WalPeer {
                epoch: wp.epoch,
                incarnation: inc,
                addr: wp.addr,
                unknown: wp.unknown_fields,
            })
        }
    };
    let legacy = p.legacy.map(|s| state_from_proto(format, s)).transpose()?;
    let mut inherited = Vec::with_capacity(p.inherited.len());
    for inh in p.inherited {
        let dek = inh.dek.ok_or_else(|| corrupt("record", "missing inherited DEK"))?;
        inherited.push(InheritedDek {
            cell: CellId { tenant: inh.cell_tenant, id: inh.cell_id },
            dek: Dek {
                generation: dek.generation,
                kek: dek.kek,
                wrapped: Wrapped(dek.wrapped),
                unknown: dek.unknown_fields,
            },
            unknown: inh.unknown_fields,
        });
    }
    let record = Record {
        format,
        owner: p.owner,
        made,
        kind,
        keks: p
            .keks
            .into_iter()
            .map(|k| Kek {
                generation: k.generation,
                wrapped: Wrapped(k.wrapped),
                unknown: k.unknown_fields,
            })
            .collect(),
        shredded: p.shredded,
        deks: p
            .deks
            .into_iter()
            .map(|d| Dek {
                generation: d.generation,
                kek: d.kek,
                wrapped: Wrapped(d.wrapped),
                unknown: d.unknown_fields,
            })
            .collect(),
        inherited,
        epoch: p.epoch,
        holder: p.holder,
        token: p.token,
        swaps: p.swaps,
        promoting: p.promoting,
        opened: p.opened,
        legacy,
        paths_from: p.paths_from,
        origin_paths_from: p.origin_paths_from,
        level,
        wal,
        transfer,
        ephemeral_owner: p.ephemeral_owner,
        wal_peer,
        unknown: p.unknown_fields,
        made_unknown,
        made_variant_unknown,
        origin_unknown,
    };
    validate_record_collections(&record)?;
    Ok(record)
}

pub(crate) fn encode_epoch_state(s: &EpochState, format: u32) -> Result<Vec<u8>, Error> {
    let proto = state_to_proto(s)?;
    finish_encode("epoch state", format, &proto, MAX_STATE_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_epoch_state(format: u32, bytes: &[u8]) -> Result<EpochState, Error> {
    let proto: ProtoEpochState = decode_body("epoch state", bytes, MAX_STATE_BYTES)?;
    state_from_proto(format, proto)
}

// ---------------------------------------------------------------------------
// CollectorLease
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoKindSum {
    #[prost(string, tag = "1")]
    kind: String,
    #[prost(uint64, tag = "2")]
    objects: u64,
    #[prost(uint64, tag = "3")]
    bytes: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoUsage {
    #[prost(uint64, tag = "1")]
    measured: u64,
    #[prost(message, repeated, tag = "2")]
    kinds: Vec<ProtoKindSum>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoPassed {
    #[prost(bytes = "vec", optional, tag = "1")]
    listing: Option<Vec<u8>>,
    #[prost(message, optional, tag = "2")]
    usage: Option<ProtoUsage>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoCollectorLease {
    #[prost(uint64, tag = "1")]
    epoch: u64,
    #[prost(uint64, tag = "2")]
    holder: u64,
    #[prost(uint64, tag = "3")]
    until: u64,
    #[prost(uint64, tag = "4")]
    ended: u64,
    #[prost(message, optional, tag = "5")]
    passed: Option<ProtoPassed>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

const LEASE_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4, 5];
const PASSED_KNOWN_TAGS: &[u32] = &[1, 2];
const USAGE_KNOWN_TAGS: &[u32] = &[1, 2];
const KIND_SUM_KNOWN_TAGS: &[u32] = &[1, 2, 3];

pub(crate) fn encode_collector_lease(l: &CollectorLease, format: u32) -> Result<Vec<u8>, Error> {
    check_unknown_tags("collector lease", &l.unknown, LEASE_KNOWN_TAGS)?;
    let passed = match &l.passed {
        None => None,
        Some(p) => {
            check_unknown_tags("collector lease passed", &p.unknown, PASSED_KNOWN_TAGS)?;
            check_unknown_tags("collector lease usage", &p.usage.unknown, USAGE_KNOWN_TAGS)?;
            for u in p.usage.kind_unknown.values() {
                check_unknown_tags("collector lease kind sum", u, KIND_SUM_KNOWN_TAGS)?;
            }
            if p.usage.kinds.len() > MAX_USAGE_KINDS {
                return Err(corrupt(
                    "collector lease",
                    format!("{} usage kinds exceeds {MAX_USAGE_KINDS}", p.usage.kinds.len()),
                ));
            }
            Some(ProtoPassed {
                listing: p.listing.map(|h| h.to_vec()),
                usage: Some(ProtoUsage {
                    measured: p.usage.measured,
                    kinds: p
                        .usage
                        .kinds
                        .iter()
                        .map(|(k, s)| ProtoKindSum {
                            kind: k.clone(),
                            objects: s.objects,
                            bytes: s.bytes,
                            unknown_fields: p
                                .usage
                                .kind_unknown
                                .get(k)
                                .cloned()
                                .unwrap_or_default(),
                        })
                        .collect(),
                    unknown_fields: p.usage.unknown.clone(),
                }),
                unknown_fields: p.unknown.clone(),
            })
        }
    };
    let proto = ProtoCollectorLease {
        epoch: l.epoch,
        holder: l.holder,
        until: l.until,
        ended: l.ended,
        passed,
        unknown_fields: l.unknown.clone(),
    };
    finish_encode("collector lease", format, &proto, MAX_LEASE_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_collector_lease(format: u32, bytes: &[u8]) -> Result<CollectorLease, Error> {
    let p: ProtoCollectorLease = decode_body("collector lease", bytes, MAX_LEASE_BYTES)?;
    check_unknown_tags("collector lease", &p.unknown_fields, LEASE_KNOWN_TAGS)?;
    let passed = match p.passed {
        None => None,
        Some(pp) => {
            check_unknown_tags("collector lease passed", &pp.unknown_fields, PASSED_KNOWN_TAGS)?;
            let listing = match pp.listing {
                None => None,
                Some(v) => {
                    let arr: [u8; 32] = v.try_into().map_err(|bad: Vec<u8>| {
                        corrupt("collector lease", format!("listing digest length {}", bad.len()))
                    })?;
                    Some(arr)
                }
            };
            let pu = pp.usage.unwrap_or_default();
            check_unknown_tags("collector lease usage", &pu.unknown_fields, USAGE_KNOWN_TAGS)?;
            if pu.kinds.len() > MAX_USAGE_KINDS {
                return Err(corrupt(
                    "collector lease",
                    format!("{} usage kinds exceeds {MAX_USAGE_KINDS}", pu.kinds.len()),
                ));
            }
            let mut kinds = BTreeMap::new();
            let mut kind_unknown = BTreeMap::new();
            for ks in pu.kinds {
                check_unknown_tags(
                    "collector lease kind sum",
                    &ks.unknown_fields,
                    KIND_SUM_KNOWN_TAGS,
                )?;
                if !ks.unknown_fields.is_empty() {
                    kind_unknown.insert(ks.kind.clone(), ks.unknown_fields);
                }
                if kinds
                    .insert(ks.kind.clone(), Sum { objects: ks.objects, bytes: ks.bytes })
                    .is_some()
                {
                    return Err(corrupt(
                        "collector lease",
                        format!("duplicate usage kind {:?}", ks.kind),
                    ));
                }
            }
            Some(Passed {
                listing,
                usage: Usage {
                    measured: pu.measured,
                    kinds,
                    unknown: pu.unknown_fields,
                    kind_unknown,
                },
                unknown: pp.unknown_fields,
            })
        }
    };
    Ok(CollectorLease {
        format,
        epoch: p.epoch,
        holder: p.holder,
        until: p.until,
        ended: p.ended,
        passed,
        unknown: p.unknown_fields,
    })
}

// ---------------------------------------------------------------------------
// Identity & Registry
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoIdentity {
    #[prost(uint32, tag = "1")]
    number: u32,
    #[prost(uint64, tag = "2")]
    id: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoDetails {
    #[prost(string, optional, tag = "1")]
    provider: Option<String>,
    #[prost(string, optional, tag = "2")]
    region: Option<String>,
    #[prost(string, optional, tag = "3")]
    url: Option<String>,
    #[prost(string, optional, tag = "4")]
    endpoint: Option<String>,
    #[prost(string, optional, tag = "5")]
    kms: Option<String>,
    #[prost(string, optional, tag = "6")]
    master_key_id: Option<String>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoRegistryEntry {
    #[prost(uint32, tag = "1")]
    number: u32,
    #[prost(uint64, tag = "2")]
    id: u64,
    #[prost(message, optional, tag = "3")]
    details: Option<ProtoDetails>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoRegistry {
    #[prost(uint64, tag = "1")]
    version: u64,
    #[prost(message, repeated, tag = "2")]
    buckets: Vec<ProtoRegistryEntry>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

const IDENTITY_KNOWN_TAGS: &[u32] = &[1, 2];
const DETAILS_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4, 5, 6];
const ENTRY_KNOWN_TAGS: &[u32] = &[1, 2, 3];
const REGISTRY_KNOWN_TAGS: &[u32] = &[1, 2];

pub(crate) fn encode_identity(id: &Identity, format: u32) -> Result<Vec<u8>, Error> {
    check_unknown_tags("identity", &id.unknown, IDENTITY_KNOWN_TAGS)?;
    let proto = ProtoIdentity {
        number: u32::from(id.number),
        id: id.id,
        unknown_fields: id.unknown.clone(),
    };
    finish_encode("identity", format, &proto, MAX_SMALL_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_identity(format: u32, bytes: &[u8]) -> Result<Identity, Error> {
    let p: ProtoIdentity = decode_body("identity", bytes, MAX_SMALL_BYTES)?;
    check_unknown_tags("identity", &p.unknown_fields, IDENTITY_KNOWN_TAGS)?;
    let number = u16::try_from(p.number)
        .map_err(|_| corrupt("identity", format!("bucket number {} past u16::MAX", p.number)))?;
    Ok(Identity { format, number, id: p.id, unknown: p.unknown_fields })
}

pub(crate) fn encode_registry(reg: &Registry, format: u32) -> Result<Vec<u8>, Error> {
    check_unknown_tags("registry", &reg.unknown, REGISTRY_KNOWN_TAGS)?;
    if reg.buckets.len() > MAX_REGISTRY_BUCKETS {
        return Err(corrupt(
            "registry",
            format!("{} buckets exceeds {MAX_REGISTRY_BUCKETS}", reg.buckets.len()),
        ));
    }
    let mut seen = HashSet::with_capacity(reg.buckets.len());
    let mut buckets = Vec::with_capacity(reg.buckets.len());
    for entry in &reg.buckets {
        if !seen.insert(entry.number) {
            return Err(corrupt("registry", format!("duplicate bucket number {}", entry.number)));
        }
        check_unknown_tags("registry entry", &entry.unknown, ENTRY_KNOWN_TAGS)?;
        check_unknown_tags("registry details", &entry.details.unknown, DETAILS_KNOWN_TAGS)?;
        buckets.push(ProtoRegistryEntry {
            number: u32::from(entry.number),
            id: entry.id,
            details: Some(ProtoDetails {
                provider: entry.details.provider.clone(),
                region: entry.details.region.clone(),
                url: entry.details.url.clone(),
                endpoint: entry.details.endpoint.clone(),
                kms: entry.details.kms.clone(),
                master_key_id: entry.details.master_key_id.clone(),
                unknown_fields: entry.details.unknown.clone(),
            }),
            unknown_fields: entry.unknown.clone(),
        });
    }
    let proto =
        ProtoRegistry { version: reg.version, buckets, unknown_fields: reg.unknown.clone() };
    finish_encode("registry", format, &proto, MAX_REGISTRY_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_registry(format: u32, bytes: &[u8]) -> Result<Registry, Error> {
    let p: ProtoRegistry = decode_body("registry", bytes, MAX_REGISTRY_BYTES)?;
    check_unknown_tags("registry", &p.unknown_fields, REGISTRY_KNOWN_TAGS)?;
    if p.buckets.len() > MAX_REGISTRY_BUCKETS {
        return Err(corrupt(
            "registry",
            format!("{} buckets exceeds {MAX_REGISTRY_BUCKETS}", p.buckets.len()),
        ));
    }
    let mut seen = HashSet::with_capacity(p.buckets.len());
    let mut buckets = Vec::with_capacity(p.buckets.len());
    for entry in p.buckets {
        check_unknown_tags("registry entry", &entry.unknown_fields, ENTRY_KNOWN_TAGS)?;
        let number = u16::try_from(entry.number).map_err(|_| {
            corrupt("registry", format!("bucket number {} past u16::MAX", entry.number))
        })?;
        if !seen.insert(number) {
            return Err(corrupt("registry", format!("duplicate bucket number {number}")));
        }
        let d = entry.details.unwrap_or_default();
        check_unknown_tags("registry details", &d.unknown_fields, DETAILS_KNOWN_TAGS)?;
        buckets.push(Entry {
            number,
            id: entry.id,
            details: Details {
                provider: d.provider,
                region: d.region,
                url: d.url,
                endpoint: d.endpoint,
                kms: d.kms,
                master_key_id: d.master_key_id,
                unknown: d.unknown_fields,
            },
            unknown: entry.unknown_fields,
        });
    }
    Ok(Registry { format, version: p.version, buckets, unknown: p.unknown_fields })
}

// ---------------------------------------------------------------------------
// Small objects: Reference, Retired, Mirror, BlockTaker, OwnExtent, Evidence
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoReference {
    #[prost(uint64, tag = "1")]
    owner: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoRetired {
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoMirror {
    #[prost(uint32, tag = "1")]
    state_kind: u32,
    #[prost(uint64, optional, tag = "2")]
    owner: Option<u64>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[cfg(feature = "full")]
#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoBlockTaker {
    #[prost(uint64, tag = "1")]
    taker: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoOwnExtent {
    #[prost(uint64, tag = "1")]
    cell: u64,
    #[prost(uint64, tag = "2")]
    sequence: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[cfg(feature = "full")]
#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoEvidenceFooter {
    #[prost(string, tag = "1")]
    key: String,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[cfg(feature = "full")]
#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoEvidenceUnit {
    #[prost(uint64, tag = "1")]
    cell: u64,
    #[prost(uint64, tag = "2")]
    sequence: u64,
    #[prost(uint64, tag = "3")]
    mib: u64,
    #[prost(uint32, tag = "4")]
    first: u32,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[cfg(feature = "full")]
#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoEvidenceUnits {
    #[prost(message, repeated, tag = "1")]
    units: Vec<ProtoEvidenceUnit>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

pub(crate) fn encode_reference(r: &Reference, format: u32) -> Result<Vec<u8>, Error> {
    check_unknown_tags("reference", &r.unknown, &[1])?;
    let proto = ProtoReference { owner: r.owner, unknown_fields: r.unknown.clone() };
    finish_encode("reference", format, &proto, MAX_SMALL_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_reference(format: u32, bytes: &[u8]) -> Result<Reference, Error> {
    let p: ProtoReference = decode_body("reference", bytes, MAX_SMALL_BYTES)?;
    check_unknown_tags("reference", &p.unknown_fields, &[1])?;
    Ok(Reference { format, owner: p.owner, unknown: p.unknown_fields })
}

pub(crate) fn encode_retired(r: &Retired, format: u32) -> Result<Vec<u8>, Error> {
    let proto = ProtoRetired { unknown_fields: r.unknown.clone() };
    finish_encode("retired", format, &proto, MAX_SMALL_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_retired(format: u32, bytes: &[u8]) -> Result<Retired, Error> {
    let p: ProtoRetired = decode_body("retired", bytes, MAX_SMALL_BYTES)?;
    Ok(Retired { format, unknown: p.unknown_fields })
}

pub(crate) fn encode_mirror(m: &Mirror, format: u32) -> Result<Vec<u8>, Error> {
    check_unknown_tags("mirror", &m.unknown, &[1, 2])?;
    let (state_kind, owner) = match m.state {
        MirrorState::Copying { owner } => (0, Some(owner)),
        MirrorState::Marked => (1, None),
    };
    let proto = ProtoMirror { state_kind, owner, unknown_fields: m.unknown.clone() };
    finish_encode("mirror", format, &proto, MAX_SMALL_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_mirror(format: u32, bytes: &[u8]) -> Result<Mirror, Error> {
    let p: ProtoMirror = decode_body("mirror", bytes, MAX_SMALL_BYTES)?;
    check_unknown_tags("mirror", &p.unknown_fields, &[1, 2])?;
    let state = match (p.state_kind, p.owner) {
        (0, Some(owner)) => MirrorState::Copying { owner },
        (0, None) => return Err(corrupt("mirror", "Copying missing owner")),
        (1, None) => MirrorState::Marked,
        (1, Some(_)) => return Err(corrupt("mirror", "Marked cannot carry owner")),
        (other, _) => return Err(corrupt("mirror", format!("unknown mirror state {other}"))),
    };
    Ok(Mirror { format, state, unknown: p.unknown_fields })
}

#[cfg(feature = "full")]
pub(crate) fn encode_block_taker(
    b: &crate::objectid::BlockTaker,
    format: u32,
) -> Result<Vec<u8>, Error> {
    check_unknown_tags("block taker", &b.unknown, &[1])?;
    let proto = ProtoBlockTaker { taker: b.taker, unknown_fields: b.unknown.clone() };
    finish_encode("block taker", format, &proto, MAX_SMALL_BYTES)
}

#[cfg(all(test, feature = "full"))]
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_block_taker(
    format: u32,
    bytes: &[u8],
) -> Result<crate::objectid::BlockTaker, Error> {
    let p: ProtoBlockTaker = decode_body("block taker", bytes, MAX_SMALL_BYTES)?;
    check_unknown_tags("block taker", &p.unknown_fields, &[1])?;
    Ok(crate::objectid::BlockTaker { format, taker: p.taker, unknown: p.unknown_fields })
}

pub(crate) fn encode_own_extent_footer(extent: ExtentId, format: u32) -> Vec<u8> {
    let proto = ProtoOwnExtent {
        cell: extent.cell,
        sequence: extent.sequence,
        unknown_fields: prost::UnknownFieldList::new(),
    };
    finish_encode("own extent footer", format, &proto, MAX_SMALL_BYTES)
        .expect("own extent footer within limit")
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_own_extent_footer(bytes: &[u8]) -> Result<ExtentId, Error> {
    let p: ProtoOwnExtent = decode_body("own extent footer", bytes, MAX_SMALL_BYTES)?;
    check_unknown_tags("own extent footer", &p.unknown_fields, &[1, 2])?;
    Ok(ExtentId::new(p.cell, p.sequence))
}

#[cfg(feature = "full")]
pub(crate) fn encode_evidence_footer(
    f: &crate::evidence::Footer,
    format: u32,
) -> Result<Vec<u8>, Error> {
    check_unknown_tags("evidence footer", &f.unknown, &[1])?;
    let proto = ProtoEvidenceFooter { key: f.key.clone(), unknown_fields: f.unknown.clone() };
    finish_encode("evidence footer", format, &proto, MAX_SMALL_BYTES)
}

#[cfg(feature = "full")]
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_evidence_footer(
    format: u32,
    bytes: &[u8],
) -> Result<crate::evidence::Footer, Error> {
    let p: ProtoEvidenceFooter = decode_body("evidence footer", bytes, MAX_SMALL_BYTES)?;
    check_unknown_tags("evidence footer", &p.unknown_fields, &[1])?;
    Ok(crate::evidence::Footer { format, key: p.key, unknown: p.unknown_fields })
}

#[cfg(feature = "full")]
pub(crate) fn encode_evidence_units(units: &[crate::evidence::Unit]) -> Vec<u8> {
    let proto = ProtoEvidenceUnits {
        units: units
            .iter()
            .map(|u| ProtoEvidenceUnit {
                cell: u.extent.cell,
                sequence: u.extent.sequence,
                mib: u.mib,
                first: u.first,
                unknown_fields: prost::UnknownFieldList::new(),
            })
            .collect(),
        unknown_fields: prost::UnknownFieldList::new(),
    };
    prost::Message::encode_to_vec(&proto)
}

#[cfg(feature = "full")]
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_evidence_units(bytes: &[u8]) -> Result<Vec<crate::evidence::Unit>, Error> {
    check_len("evidence units", bytes.len(), MAX_EVIDENCE_BYTES)?;
    let p: ProtoEvidenceUnits = prost::Message::decode(bytes)
        .map_err(|err| corrupt("evidence units", format!("protobuf decode: {err}")))?;
    check_unknown_tags("evidence units", &p.unknown_fields, &[1])?;
    let mut out = Vec::with_capacity(p.units.len());
    for u in p.units {
        reject_tuple_unknown("evidence unit", &u.unknown_fields)?;
        out.push(crate::evidence::Unit {
            extent: ExtentId::new(u.cell, u.sequence),
            mib: u.mib,
            first: u.first,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Checkpoint State & Appendix
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoBegunRun {
    #[prost(uint64, tag = "1")]
    cell: u64,
    #[prost(uint64, tag = "2")]
    sequence: u64,
    #[prost(string, tag = "3")]
    key: String,
    #[prost(uint64, tag = "4")]
    offset: u64,
    #[prost(uint64, tag = "5")]
    len: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoBegun {
    #[prost(uint64, tag = "1")]
    commit: u64,
    #[prost(message, repeated, tag = "2")]
    runs: Vec<ProtoBegunRun>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoRecoveryState {
    #[prost(uint64, tag = "1")]
    cell_tenant: u64,
    #[prost(uint64, tag = "2")]
    cell_id: u64,
    #[prost(uint64, tag = "3")]
    next_sequence: u64,
    #[prost(bytes = "vec", optional, tag = "4")]
    root: Option<Vec<u8>>,
    #[prost(uint64, optional, tag = "5")]
    last_commit: Option<u64>,
    #[prost(uint64, optional, tag = "6")]
    through: Option<u64>,
    /// Packed delta-encoded spent runs: `[start_0, len_0, gap_1, len_1, ...]` where `len_i = end_i
    /// - start_i >= 1` and `gap_i = start_i - end_{i-1} >= 1`.
    #[prost(uint64, repeated, tag = "7")]
    spent_deltas: Vec<u64>,
    #[prost(uint64, optional, tag = "8")]
    capacity: Option<u64>,
    #[prost(message, optional, tag = "9")]
    begun: Option<ProtoBegun>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoCheckpointAppendix {
    /// Packed triples `[segment_0, epoch_0, len_0, segment_1, epoch_1, len_1, ...]`.
    #[prost(uint64, repeated, tag = "1")]
    entries: Vec<u64>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

const RECOVERY_STATE_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4, 5, 6, 7, 8, 9];
const BEGUN_KNOWN_TAGS: &[u32] = &[1, 2];

#[cfg(any(feature = "full", test))]
pub(crate) fn encode_recovery_state(state: &State, format: u32) -> Result<Vec<u8>, Error> {
    check_unknown_tags("checkpoint state", &state.unknown, RECOVERY_STATE_KNOWN_TAGS)?;
    let run_count = state.spent.len();
    if run_count > MAX_SPENT_RUNS {
        return Err(corrupt(
            "checkpoint state",
            format!("{run_count} spent runs exceeds {MAX_SPENT_RUNS}"),
        ));
    }
    let mut spent_deltas = Vec::with_capacity(run_count.saturating_mul(2));
    let mut prev_end = 0u64;
    for (idx, (start, end)) in state.spent.runs().enumerate() {
        let gap = if idx == 0 { start } else { start.saturating_sub(prev_end) };
        let len = end.saturating_sub(start);
        spent_deltas.push(gap);
        spent_deltas.push(len);
        prev_end = end;
    }
    let begun = match &state.begun {
        None => None,
        Some(b) => {
            check_unknown_tags("checkpoint begun", &b.unknown, BEGUN_KNOWN_TAGS)?;
            if b.runs.len() > MAX_BEGUN_RUNS {
                return Err(corrupt(
                    "checkpoint state",
                    format!("{} begun runs exceeds {MAX_BEGUN_RUNS}", b.runs.len()),
                ));
            }
            Some(ProtoBegun {
                commit: b.commit,
                runs: b
                    .runs
                    .iter()
                    .map(|(id, loc)| ProtoBegunRun {
                        cell: id.cell,
                        sequence: id.sequence,
                        key: loc.key.to_string(),
                        offset: loc.offset,
                        len: loc.len,
                        unknown_fields: prost::UnknownFieldList::new(),
                    })
                    .collect(),
                unknown_fields: b.unknown.clone(),
            })
        }
    };
    let proto = ProtoRecoveryState {
        cell_tenant: state.cell.tenant,
        cell_id: state.cell.id,
        next_sequence: state.next_sequence,
        root: state.root.clone(),
        last_commit: state.last_commit,
        through: state.through,
        spent_deltas,
        capacity: state.capacity,
        begun,
        unknown_fields: state.unknown.clone(),
    };
    finish_encode("checkpoint state", format, &proto, MAX_CHECKPOINT_STATE_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_recovery_state(bytes: &[u8]) -> Result<State, Error> {
    let p: ProtoRecoveryState = decode_body("checkpoint state", bytes, MAX_CHECKPOINT_STATE_BYTES)?;
    check_unknown_tags("checkpoint state", &p.unknown_fields, RECOVERY_STATE_KNOWN_TAGS)?;
    if p.spent_deltas.len().checked_rem(2) != Some(0) {
        return Err(corrupt("checkpoint state", "odd spent_deltas length"));
    }
    let run_count = p.spent_deltas.len().checked_div(2).unwrap_or(0);
    if run_count > MAX_SPENT_RUNS {
        return Err(corrupt(
            "checkpoint state",
            format!("{run_count} spent runs exceeds {MAX_SPENT_RUNS}"),
        ));
    }
    let mut spent = Spent::default();
    let mut prev_end = 0u64;
    let mut it = p.spent_deltas.into_iter();
    let mut first = true;
    while let Some(gap) = it.next() {
        let Some(len) = it.next() else {
            return Err(corrupt("checkpoint state", "odd spent_deltas length"));
        };
        let start = if first {
            first = false;
            gap
        } else {
            if gap == 0 {
                return Err(corrupt("checkpoint state", "non-increasing spent run gap"));
            }
            prev_end
                .checked_add(gap)
                .ok_or_else(|| corrupt("checkpoint state", "spent run start overflow"))?
        };
        if len == 0 {
            return Err(corrupt("checkpoint state", "empty spent run"));
        }
        let end = start
            .checked_add(len)
            .ok_or_else(|| corrupt("checkpoint state", "spent run end overflow"))?;
        spent.insert_run(start, end);
        prev_end = end;
    }
    let begun = match p.begun {
        None => None,
        Some(b) => {
            check_unknown_tags("checkpoint begun", &b.unknown_fields, BEGUN_KNOWN_TAGS)?;
            if b.runs.len() > MAX_BEGUN_RUNS {
                return Err(corrupt(
                    "checkpoint state",
                    format!("{} begun runs exceeds {MAX_BEGUN_RUNS}", b.runs.len()),
                ));
            }
            let mut runs = Vec::with_capacity(b.runs.len());
            for r in b.runs {
                reject_tuple_unknown("checkpoint begun run", &r.unknown_fields)?;
                runs.push((
                    ExtentId::new(r.cell, r.sequence),
                    Location { key: Arc::from(r.key), offset: r.offset, len: r.len },
                ));
            }
            Some(Begun { commit: b.commit, runs, unknown: b.unknown_fields })
        }
    };
    let mut state = State::new(CellId { tenant: p.cell_tenant, id: p.cell_id });
    state.next_sequence = p.next_sequence;
    state.root = p.root;
    state.last_commit = p.last_commit;
    state.through = p.through;
    state.spent = spent;
    state.capacity = p.capacity;
    state.begun = begun;
    state.unknown = p.unknown_fields;
    Ok(state)
}

#[cfg(feature = "full")]
pub(crate) fn encode_checkpoint_appendix(
    numbered: &[(u64, u64, u64)],
    unknown: &prost::UnknownFieldList,
    format: u32,
) -> Result<Vec<u8>, Error> {
    check_unknown_tags("checkpoint appendix", unknown, &[1])?;
    let mut entries = Vec::with_capacity(numbered.len().saturating_mul(3));
    for &(segment, epoch, len) in numbered {
        entries.push(segment);
        entries.push(epoch);
        entries.push(len);
    }
    let proto = ProtoCheckpointAppendix { entries, unknown_fields: unknown.clone() };
    let body_len = prost::Message::encoded_len(&proto);
    let total = (body_len as u64).saturating_add(4);
    if total > MAX_APPENDIX_BYTES {
        return Err(corrupt(
            "checkpoint appendix",
            format!("{total} bytes exceeds limit of {MAX_APPENDIX_BYTES}"),
        ));
    }
    let mut out = Vec::with_capacity(4usize.saturating_add(body_len));
    out.extend_from_slice(&format.to_le_bytes());
    prost::Message::encode(&proto, &mut out).expect("Vec<u8> has unbounded capacity");
    Ok(out)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_checkpoint_appendix(
    bytes: &[u8],
) -> Result<(Vec<(u64, u64, u64)>, prost::UnknownFieldList), Error> {
    if (bytes.len() as u64) > MAX_APPENDIX_BYTES {
        return Err(corrupt(
            "checkpoint appendix",
            format!("{} bytes exceeds limit of {MAX_APPENDIX_BYTES}", bytes.len()),
        ));
    }
    let rest = bytes.get(4..).ok_or_else(|| corrupt("checkpoint appendix", "missing version"))?;
    let p: ProtoCheckpointAppendix = prost::Message::decode(rest)
        .map_err(|err| corrupt("checkpoint appendix", format!("protobuf decode: {err}")))?;
    check_unknown_tags("checkpoint appendix", &p.unknown_fields, &[1])?;
    if p.entries.len().checked_rem(3) != Some(0) {
        return Err(corrupt("checkpoint appendix", "entries length not a multiple of 3"));
    }
    let mut out = Vec::with_capacity(p.entries.len().checked_div(3).unwrap_or(0));
    let mut it = p.entries.into_iter();
    while let Some(segment) = it.next() {
        let (Some(epoch), Some(len)) = (it.next(), it.next()) else {
            return Err(corrupt("checkpoint appendix", "entries length not a multiple of 3"));
        };
        out.push((segment, epoch, len));
    }
    Ok((out, p.unknown_fields))
}
