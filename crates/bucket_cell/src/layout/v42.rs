// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Format 42+ Protobuf wire encoders and decoders for every extensible `bucket layout` object
//! (doc-28, board 17516).
//!
//! Every versioned object begins with its 4-byte little-endian `u32` format version (`>= 42`),
//! followed by standard Protobuf 3 binary wire bytes encoded/decoded via [`formats::proto`].
//! Unknown fields from newer builds are validated for wire integrity and kept verbatim across
//! every rewrite and copy.

use super::{
    ActiveWal, CellId, EpochState, FastWal, Fsync, Location, Mirror, MirrorState, Origin, Record,
    Reference, Retired, SharedWal, SharedWalKey, Version,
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
use formats::proto::{Reader, UnknownFields, Writer};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// First bucket layout version whose objects encode in Protobuf with unknown-field preservation.
pub const PROTO_VERSION: u32 = 42;

/// Maximum encoded size for small fixed-role metadata objects (`Reference`, `Retired`, `Mirror`,
/// `Identity`, `BlockTaker`, own-extent footer): bounds untrusted unknown-field amplification.
pub const MAX_SMALL_OBJECT_BYTES: usize = 64 << 10;

/// Maximum encoded size for rich metadata objects (`Record`, `EpochState`, `CollectorLease`,
/// `Registry`, checkpoint `State`, checkpoint appendix, evidence footer/units).
pub const MAX_OBJECT_BYTES: usize = 16 << 20;

// Pre-allocation collection bounds so repeated empty/tiny Protobuf submessages cannot amplify
// heap memory far past `MAX_OBJECT_BYTES` (review 1474 #6321).
const MAX_EPOCH_RUNS: usize = MAX_OBJECT_BYTES / std::mem::size_of::<(u64, u64)>();
const MAX_EPOCH_VERSIONS: usize = MAX_OBJECT_BYTES / 64;
const MAX_EPOCH_DROPPED: usize = MAX_OBJECT_BYTES / 16;
const MAX_KEY_RECORDS: usize = 16_384;
const MAX_USAGE_KINDS: usize = 4_096;
const MAX_REGISTRY_BUCKETS: usize = (u16::MAX as usize) - 1;
const MAX_CHECKPOINT_EXTENTS: usize = MAX_OBJECT_BYTES / 64;
const MAX_SPENT_RUNS: usize = MAX_OBJECT_BYTES / 32;
const MAX_APPENDIX_ENTRIES: usize = MAX_OBJECT_BYTES / std::mem::size_of::<(u64, u64, u64)>();

// Known Protobuf tag sets (used to refuse known tags smuggled inside `unknown`).
pub(crate) const RECORD_KNOWN_TAGS: &[u32] =
    &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18];
const ORIGIN_KNOWN_TAGS: &[u32] = &[1, 2, 3];
const MADE_KNOWN_TAGS: &[u32] = &[1, 2, 3];
const KEK_KNOWN_TAGS: &[u32] = &[1, 2];
const DEK_KNOWN_TAGS: &[u32] = &[1, 2, 3];
const INHERITED_DEK_KNOWN_TAGS: &[u32] = &[1, 2];
pub(crate) const EPOCH_STATE_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4, 5, 6, 7, 8, 9];
const PAIR_KNOWN_TAGS: &[u32] = &[1, 2];
const VERSION_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4];
const FAST_WAL_KNOWN_TAGS: &[u32] = &[1, 2];
const ACTIVE_WAL_KNOWN_TAGS: &[u32] = &[1, 2, 3];
const SHARED_WAL_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4];
const SHARED_WAL_KEY_KNOWN_TAGS: &[u32] = &[1, 2];
pub(crate) const REFERENCE_KNOWN_TAGS: &[u32] = &[1];
pub(crate) const MIRROR_KNOWN_TAGS: &[u32] = &[1, 2];
pub(crate) const RETIRED_KNOWN_TAGS: &[u32] = &[];
pub(crate) const COLLECTOR_LEASE_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4, 5];
pub(crate) const PASSED_KNOWN_TAGS: &[u32] = &[1, 2];
pub(crate) const USAGE_KNOWN_TAGS: &[u32] = &[1, 2];
pub(crate) const IDENTITY_KNOWN_TAGS: &[u32] = &[1, 2];
pub(crate) const REGISTRY_KNOWN_TAGS: &[u32] = &[1, 2];
pub(crate) const ENTRY_KNOWN_TAGS: &[u32] = &[1, 2, 3];
pub(crate) const DETAILS_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4, 5, 6];
#[cfg(feature = "full")]
pub(crate) const BLOCK_TAKER_KNOWN_TAGS: &[u32] = &[1];
#[cfg(feature = "full")]
pub(crate) const EVIDENCE_FOOTER_KNOWN_TAGS: &[u32] = &[1];
#[cfg(feature = "full")]
pub(crate) const STATE_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4, 5, 6, 7, 8, 9];

fn corrupt(what: &str, err: impl std::fmt::Display) -> Error {
    Error::Corrupt(format!("{what}: {err}"))
}

fn check_len(what: &str, len: usize, limit: usize) -> Result<(), Error> {
    if len > limit {
        return Err(Error::Corrupt(format!("{what}: {len} bytes exceeds limit {limit}")));
    }
    Ok(())
}

fn wrap_version(format: u32, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&format.to_le_bytes());
    out.extend_from_slice(body);
    out
}

// ---------------------------------------------------------------------------
// Shared primitive helpers
// ---------------------------------------------------------------------------

fn write_cell_id(w: &mut Writer, tag: u32, cell: CellId) {
    w.write_message(tag, |sub| {
        sub.write_uint64(1, cell.tenant);
        sub.write_uint64(2, cell.id);
    });
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn decode_cell_id(what: &str, bytes: &[u8]) -> Result<CellId, Error> {
    let mut r = Reader::new(bytes);
    let mut cell = CellId { tenant: 0, id: 0 };
    while let Some(f) = r.next_field().map_err(|e| corrupt(what, e))? {
        match f.tag {
            1 => cell.tenant = f.u64().map_err(|e| corrupt(what, e))?,
            2 => cell.id = f.u64().map_err(|e| corrupt(what, e))?,
            _ => {}
        }
    }
    Ok(cell)
}

fn write_origin(w: &mut Writer, tag: u32, origin: Origin, unknown: &UnknownFields) {
    w.write_message(tag, |sub| {
        write_cell_id(sub, 1, origin.parent);
        sub.write_uint64(2, origin.at);
        sub.write_uint64(3, origin.epoch);
        sub.write_unknown(unknown);
    });
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn decode_origin(what: &str, bytes: &[u8]) -> Result<(Origin, UnknownFields), Error> {
    let mut r = Reader::new(bytes);
    let mut parent = CellId { tenant: 0, id: 0 };
    let mut at = 0u64;
    let mut epoch = 0u64;
    let mut unknown = UnknownFields::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt(what, e))? {
        match f.tag {
            1 => parent = decode_cell_id(what, f.bytes().map_err(|e| corrupt(what, e))?)?,
            2 => at = f.u64().map_err(|e| corrupt(what, e))?,
            3 => epoch = f.u64().map_err(|e| corrupt(what, e))?,
            _ => unknown.push_raw_field(f.raw),
        }
    }
    Ok((Origin { parent, at, epoch }, unknown))
}

fn write_made(
    w: &mut Writer,
    tag: u32,
    made: Made,
    unknown: &UnknownFields,
    origin_unknown: &UnknownFields,
) {
    w.write_message(tag, |sub| {
        match made {
            Made::Root => sub.write_uint32_always(1, 0),
            Made::Own => sub.write_uint32_always(1, 1),
            Made::Forking { origin, version } => {
                sub.write_uint32_always(1, 2);
                write_origin(sub, 2, origin, origin_unknown);
                sub.write_uint64_always(3, version);
            }
            Made::Clone(origin) => {
                sub.write_uint32_always(1, 3);
                write_origin(sub, 2, origin, origin_unknown);
            }
        }
        sub.write_unknown(unknown);
    });
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn decode_made(what: &str, bytes: &[u8]) -> Result<(Made, UnknownFields, UnknownFields), Error> {
    let mut r = Reader::new(bytes);
    let mut kind = 1u32; // default Made::Own
    let mut origin = None;
    let mut origin_unknown = UnknownFields::new();
    let mut version = None;
    let mut unknown = UnknownFields::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt(what, e))? {
        match f.tag {
            1 => kind = f.u32().map_err(|e| corrupt(what, e))?,
            2 => {
                let (o, ou) = decode_origin(what, f.bytes().map_err(|e| corrupt(what, e))?)?;
                origin = Some(o);
                origin_unknown = ou;
            }
            3 => version = Some(f.u64().map_err(|e| corrupt(what, e))?),
            _ => unknown.push_raw_field(f.raw),
        }
    }
    let made = match kind {
        0 => {
            if origin.is_some() || version.is_some() {
                return Err(corrupt(what, "Made::Root cannot carry origin or version"));
            }
            Made::Root
        }
        1 => {
            if origin.is_some() || version.is_some() {
                return Err(corrupt(what, "Made::Own cannot carry origin or version"));
            }
            Made::Own
        }
        2 => {
            let origin =
                origin.ok_or_else(|| corrupt(what, "Made::Forking missing required origin"))?;
            Made::Forking { origin, version: version.unwrap_or(0) }
        }
        3 => {
            if version.is_some() {
                return Err(corrupt(what, "Made::Clone cannot carry forking version"));
            }
            let origin =
                origin.ok_or_else(|| corrupt(what, "Made::Clone missing required origin"))?;
            Made::Clone(origin)
        }
        other => return Err(corrupt(what, format!("unknown Made kind {other}"))),
    };
    Ok((made, unknown, origin_unknown))
}

fn cell_kind_to_u32(kind: CellKind) -> u32 {
    match kind {
        CellKind::RemovedFxfs => 0,
        CellKind::Sqlite => 1,
        CellKind::Memory => 2,
        CellKind::Disk => 3,
    }
}

fn cell_kind_from_u32(what: &str, v: u32) -> Result<CellKind, Error> {
    match v {
        0 => Ok(CellKind::RemovedFxfs),
        1 => Ok(CellKind::Sqlite),
        2 => Ok(CellKind::Memory),
        3 => Ok(CellKind::Disk),
        other => Err(corrupt(what, format!("unknown cell kind {other}"))),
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

fn fsync_from_u32(what: &str, v: u32) -> Result<Fsync, Error> {
    match v {
        0 => Ok(Fsync::Ordered),
        1 => Ok(Fsync::Replicated),
        2 => Ok(Fsync::FastWal),
        3 => Ok(Fsync::Wal),
        other => Err(corrupt(what, format!("unknown fsync {other}"))),
    }
}

fn write_kek(w: &mut Writer, tag: u32, kek: &Kek, unknown: Option<&UnknownFields>) {
    w.write_message(tag, |sub| {
        sub.write_uint32(1, kek.generation);
        sub.write_bytes(2, &kek.wrapped.0);
        if let Some(u) = unknown {
            sub.write_unknown(u);
        }
    });
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn decode_kek(what: &str, bytes: &[u8]) -> Result<(Kek, UnknownFields), Error> {
    let mut r = Reader::new(bytes);
    let mut generation = 0u32;
    let mut wrapped = Vec::new();
    let mut unknown = UnknownFields::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt(what, e))? {
        match f.tag {
            1 => generation = f.u32().map_err(|e| corrupt(what, e))?,
            2 => wrapped = f.bytes().map_err(|e| corrupt(what, e))?.to_vec(),
            _ => unknown.push_raw_field(f.raw),
        }
    }
    Ok((Kek { generation, wrapped: Wrapped(wrapped) }, unknown))
}

fn write_dek(w: &mut Writer, tag: u32, dek: &Dek, unknown: Option<&UnknownFields>) {
    w.write_message(tag, |sub| {
        sub.write_uint32(1, dek.generation);
        sub.write_uint32(2, dek.kek);
        sub.write_bytes(3, &dek.wrapped.0);
        if let Some(u) = unknown {
            sub.write_unknown(u);
        }
    });
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn decode_dek(what: &str, bytes: &[u8]) -> Result<(Dek, UnknownFields), Error> {
    let mut r = Reader::new(bytes);
    let mut generation = 0u32;
    let mut kek = 0u32;
    let mut wrapped = Vec::new();
    let mut unknown = UnknownFields::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt(what, e))? {
        match f.tag {
            1 => generation = f.u32().map_err(|e| corrupt(what, e))?,
            2 => kek = f.u32().map_err(|e| corrupt(what, e))?,
            3 => wrapped = f.bytes().map_err(|e| corrupt(what, e))?.to_vec(),
            _ => unknown.push_raw_field(f.raw),
        }
    }
    Ok((Dek { generation, kek, wrapped: Wrapped(wrapped) }, unknown))
}

fn write_inherited_dek(
    w: &mut Writer,
    tag: u32,
    inherited: &InheritedDek,
    unknown: Option<&UnknownFields>,
    dek_unknown: Option<&UnknownFields>,
) {
    w.write_message(tag, |sub| {
        write_cell_id(sub, 1, inherited.cell);
        write_dek(sub, 2, &inherited.dek, dek_unknown);
        if let Some(u) = unknown {
            sub.write_unknown(u);
        }
    });
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn decode_inherited_dek(
    what: &str,
    bytes: &[u8],
) -> Result<(InheritedDek, UnknownFields, UnknownFields), Error> {
    let mut r = Reader::new(bytes);
    let mut cell = CellId { tenant: 0, id: 0 };
    let mut dek = Dek { generation: 0, kek: 0, wrapped: Wrapped(Vec::new()) };
    let mut unknown = UnknownFields::new();
    let mut dek_unknown = UnknownFields::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt(what, e))? {
        match f.tag {
            1 => cell = decode_cell_id(what, f.bytes().map_err(|e| corrupt(what, e))?)?,
            2 => {
                let (d, du) = decode_dek(what, f.bytes().map_err(|e| corrupt(what, e))?)?;
                dek = d;
                dek_unknown = du;
            }
            _ => unknown.push_raw_field(f.raw),
        }
    }
    Ok((InheritedDek { cell, dek }, unknown, dek_unknown))
}

#[cfg(feature = "full")]
fn write_pair(w: &mut Writer, tag: u32, a: u64, b: u64) {
    write_pair_with_unknown(w, tag, a, b, None);
}

fn write_pair_with_unknown(
    w: &mut Writer,
    tag: u32,
    a: u64,
    b: u64,
    unknown: Option<&UnknownFields>,
) {
    w.write_message(tag, |sub| {
        sub.write_uint64(1, a);
        sub.write_uint64(2, b);
        if let Some(u) = unknown {
            sub.write_unknown(u);
        }
    });
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn decode_pair(what: &str, bytes: &[u8]) -> Result<(u64, u64), Error> {
    decode_pair_with_unknown(what, bytes).map(|(pair, _)| pair)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn decode_pair_with_unknown(
    what: &str,
    bytes: &[u8],
) -> Result<((u64, u64), UnknownFields), Error> {
    let mut r = Reader::new(bytes);
    let mut a = 0u64;
    let mut b = 0u64;
    let mut unknown = UnknownFields::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt(what, e))? {
        match f.tag {
            1 => a = f.u64().map_err(|e| corrupt(what, e))?,
            2 => b = f.u64().map_err(|e| corrupt(what, e))?,
            _ => unknown.push_raw_field(f.raw),
        }
    }
    Ok(((a, b), unknown))
}

fn write_version(w: &mut Writer, tag: u32, version: &Version, unknown: Option<&UnknownFields>) {
    w.write_message(tag, |sub| {
        sub.write_uint64(1, version.id);
        sub.write_uint64(2, version.at);
        sub.write_uint64(3, version.epoch);
        sub.write_bool(4, version.shared);
        if let Some(u) = unknown {
            sub.write_unknown(u);
        }
    });
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn decode_version(what: &str, bytes: &[u8]) -> Result<(Version, UnknownFields), Error> {
    let mut r = Reader::new(bytes);
    let mut id = 0u64;
    let mut at = 0u64;
    let mut epoch = 0u64;
    let mut shared = false;
    let mut unknown = UnknownFields::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt(what, e))? {
        match f.tag {
            1 => id = f.u64().map_err(|e| corrupt(what, e))?,
            2 => at = f.u64().map_err(|e| corrupt(what, e))?,
            3 => epoch = f.u64().map_err(|e| corrupt(what, e))?,
            4 => shared = f.bool().map_err(|e| corrupt(what, e))?,
            _ => unknown.push_raw_field(f.raw),
        }
    }
    Ok((Version { id, at, epoch, shared }, unknown))
}

fn write_fast_wal(
    w: &mut Writer,
    tag: u32,
    fw: &FastWal,
    nested: Option<&super::StateNestedUnknown>,
) {
    w.write_message(tag, |sub| {
        sub.write_uint32_always(1, fsync_to_u32(fw.fsync));
        if let Some(active) = &fw.active {
            sub.write_message(2, |act| {
                act.write_uint64(1, active.epoch);
                act.write_string(2, &active.bucket);
                if let Some(shared) = active.shared {
                    act.write_message(3, |sh| {
                        sh.write_uint64(1, shared.host_incarnation);
                        sh.write_uint64(2, shared.stream_epoch);
                        sh.write_uint64(3, shared.start_seg);
                        if let Some(key) = shared.key {
                            sh.write_message(4, |k| {
                                k.write_uint32(1, key.dek_generation);
                                k.write_bytes_always(2, &key.wrapped);
                                if let Some(n) = nested {
                                    k.write_unknown(&n.shared_wal_key);
                                }
                            });
                        }
                        if let Some(n) = nested {
                            sh.write_unknown(&n.shared_wal);
                        }
                    });
                }
                if let Some(n) = nested {
                    act.write_unknown(&n.active_wal);
                }
            });
        }
        if let Some(n) = nested {
            sub.write_unknown(&n.fast_wal);
        }
    });
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn decode_fast_wal(
    what: &str,
    bytes: &[u8],
    nested: &mut Option<Box<super::StateNestedUnknown>>,
) -> Result<FastWal, Error> {
    let mut r = Reader::new(bytes);
    let mut fsync = Fsync::Ordered;
    let mut active = None;
    let mut fw_unk = UnknownFields::new();
    let mut aw_unk = UnknownFields::new();
    let mut sw_unk = UnknownFields::new();
    let mut swk_unk = UnknownFields::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt(what, e))? {
        match f.tag {
            1 => fsync = fsync_from_u32(what, f.u32().map_err(|e| corrupt(what, e))?)?,
            2 => {
                let mut act = Reader::new(f.bytes().map_err(|e| corrupt(what, e))?);
                let mut epoch = 0u64;
                let mut bucket = String::new();
                let mut shared = None;
                aw_unk = UnknownFields::new();
                sw_unk = UnknownFields::new();
                swk_unk = UnknownFields::new();
                while let Some(af) = act.next_field().map_err(|e| corrupt(what, e))? {
                    match af.tag {
                        1 => epoch = af.u64().map_err(|e| corrupt(what, e))?,
                        2 => bucket = af.str().map_err(|e| corrupt(what, e))?.to_owned(),
                        3 => {
                            let mut sh = Reader::new(af.bytes().map_err(|e| corrupt(what, e))?);
                            let mut host_incarnation = 0u64;
                            let mut stream_epoch = 0u64;
                            let mut start_seg = 0u64;
                            let mut key = None;
                            sw_unk = UnknownFields::new();
                            swk_unk = UnknownFields::new();
                            while let Some(sf) = sh.next_field().map_err(|e| corrupt(what, e))? {
                                match sf.tag {
                                    1 => host_incarnation = sf.u64().map_err(|e| corrupt(what, e))?,
                                    2 => stream_epoch = sf.u64().map_err(|e| corrupt(what, e))?,
                                    3 => start_seg = sf.u64().map_err(|e| corrupt(what, e))?,
                                    4 => {
                                        let mut kr =
                                            Reader::new(sf.bytes().map_err(|e| corrupt(what, e))?);
                                        let mut dek_generation = 0u32;
                                        let mut wrapped = None;
                                        swk_unk = UnknownFields::new();
                                        while let Some(kf) =
                                            kr.next_field().map_err(|e| corrupt(what, e))?
                                        {
                                            match kf.tag {
                                                1 => {
                                                    dek_generation =
                                                        kf.u32().map_err(|e| corrupt(what, e))?;
                                                }
                                                2 => {
                                                    wrapped = Some(
                                                        kf.fixed_bytes::<{ extent_keys::WRAPPED_LEN }>()
                                                            .map_err(|e| corrupt(what, e))?,
                                                    );
                                                }
                                                _ => swk_unk.push_raw_field(kf.raw),
                                            }
                                        }
                                        let wrapped = wrapped.ok_or_else(|| {
                                            corrupt(what, "SharedWalKey missing wrapped key bytes")
                                        })?;
                                        key = Some(SharedWalKey { dek_generation, wrapped });
                                    }
                                    _ => sw_unk.push_raw_field(sf.raw),
                                }
                            }
                            shared = Some(SharedWal {
                                host_incarnation,
                                stream_epoch,
                                start_seg,
                                key,
                            });
                        }
                        _ => aw_unk.push_raw_field(af.raw),
                    }
                }
                active = Some(ActiveWal { epoch, bucket, shared });
            }
            _ => fw_unk.push_raw_field(f.raw),
        }
    }
    if !fw_unk.is_empty() || !aw_unk.is_empty() || !sw_unk.is_empty() || !swk_unk.is_empty() {
        let slot = nested.get_or_insert_with(Default::default);
        slot.fast_wal = fw_unk;
        slot.active_wal = aw_unk;
        slot.shared_wal = sw_unk;
        slot.shared_wal_key = swk_unk;
    } else if let Some(slot) = nested.as_deref_mut() {
        slot.fast_wal = UnknownFields::new();
        slot.active_wal = UnknownFields::new();
        slot.shared_wal = UnknownFields::new();
        slot.shared_wal_key = UnknownFields::new();
    }
    Ok(FastWal { fsync, active })
}

// ---------------------------------------------------------------------------
// EpochState
// ---------------------------------------------------------------------------

pub(crate) fn encode_epoch_state_body(state: &EpochState, w: &mut Writer) -> Result<(), Error> {
    state
        .unknown
        .validate(EPOCH_STATE_KNOWN_TAGS)
        .map_err(|e| corrupt("epoch state", e))?;
    if state.runs.len() > MAX_EPOCH_RUNS {
        return Err(corrupt("epoch state", format!("runs exceed limit {MAX_EPOCH_RUNS}")));
    }
    if state.versions.len() > MAX_EPOCH_VERSIONS {
        return Err(corrupt("epoch state", format!("versions exceed limit {MAX_EPOCH_VERSIONS}")));
    }
    if state.dropped.len() > MAX_EPOCH_DROPPED {
        return Err(corrupt("epoch state", format!("dropped exceed limit {MAX_EPOCH_DROPPED}")));
    }
    let mut seen_runs = BTreeSet::new();
    for &pair in &state.runs {
        if !seen_runs.insert(pair) {
            return Err(corrupt("epoch state", format!("duplicate run {pair:?}")));
        }
    }
    let mut seen_versions = BTreeSet::new();
    for version in &state.versions {
        if !seen_versions.insert(version.id) {
            return Err(corrupt("epoch state", format!("duplicate version id {}", version.id)));
        }
    }
    let nested = state.nested_unknown.as_deref();
    if let Some(n) = nested {
        for u in n.runs.values() {
            u.validate(PAIR_KNOWN_TAGS).map_err(|e| corrupt("epoch state run", e))?;
        }
        if let Some((_, u)) = &n.checkpoint {
            u.validate(PAIR_KNOWN_TAGS).map_err(|e| corrupt("epoch state checkpoint", e))?;
        }
        for u in n.versions.values() {
            u.validate(VERSION_KNOWN_TAGS).map_err(|e| corrupt("epoch state version", e))?;
        }
        n.fast_wal
            .validate(FAST_WAL_KNOWN_TAGS)
            .map_err(|e| corrupt("epoch state fast_wal", e))?;
        n.active_wal
            .validate(ACTIVE_WAL_KNOWN_TAGS)
            .map_err(|e| corrupt("epoch state active_wal", e))?;
        n.shared_wal
            .validate(SHARED_WAL_KNOWN_TAGS)
            .map_err(|e| corrupt("epoch state shared_wal", e))?;
        n.shared_wal_key
            .validate(SHARED_WAL_KEY_KNOWN_TAGS)
            .map_err(|e| corrupt("epoch state shared_wal_key", e))?;
    }
    w.write_uint64(1, state.epoch);
    w.write_uint64(2, state.n);
    w.write_uint64(3, state.end);
    for &(from, epoch) in &state.runs {
        write_pair_with_unknown(w, 4, from, epoch, nested.and_then(|n| n.runs.get(&(from, epoch))));
    }
    w.write_uint64(5, state.closed_end);
    if let Some((seg, epoch)) = state.checkpoint {
        let cp_unk = nested
            .and_then(|n| n.checkpoint.as_ref())
            .filter(|(saved, _)| *saved == (seg, epoch))
            .map(|(_, u)| u);
        write_pair_with_unknown(w, 6, seg, epoch, cp_unk);
    }
    for version in &state.versions {
        write_version(w, 7, version, nested.and_then(|n| n.versions.get(&version.id)));
    }
    w.write_packed_uint64(8, &state.dropped);
    if let Some(fw) = &state.fast_wal {
        write_fast_wal(w, 9, fw, nested);
    }
    w.write_unknown(&state.unknown);
    Ok(())
}

pub(crate) fn encode_epoch_state(state: &EpochState, format: u32) -> Result<Vec<u8>, Error> {
    let mut w = Writer::new();
    encode_epoch_state_body(state, &mut w)?;
    check_len("epoch state", 4 + w.len(), MAX_OBJECT_BYTES)?;
    Ok(wrap_version(format, w.as_bytes()))
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_epoch_state_body(format: u32, bytes: &[u8]) -> Result<EpochState, Error> {
    check_len("epoch state", bytes.len().saturating_add(4), MAX_OBJECT_BYTES)?;
    let mut r = Reader::new(bytes);
    let mut out = EpochState { format, ..EpochState::default() };
    let mut seen_runs = BTreeSet::new();
    let mut seen_versions = BTreeSet::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt("epoch state", e))? {
        match f.tag {
            1 => out.epoch = f.u64().map_err(|e| corrupt("epoch state", e))?,
            2 => out.n = f.u64().map_err(|e| corrupt("epoch state", e))?,
            3 => out.end = f.u64().map_err(|e| corrupt("epoch state", e))?,
            4 => {
                if out.runs.len() >= MAX_EPOCH_RUNS {
                    return Err(corrupt(
                        "epoch state",
                        format!("runs exceed limit {MAX_EPOCH_RUNS}"),
                    ));
                }
                let (pair, pu) = decode_pair_with_unknown(
                    "epoch state",
                    f.bytes().map_err(|e| corrupt("epoch state", e))?,
                )?;
                if !seen_runs.insert(pair) {
                    return Err(corrupt("epoch state", format!("duplicate run {pair:?}")));
                }
                if !pu.is_empty() {
                    out.nested_unknown.get_or_insert_with(Default::default).runs.insert(pair, pu);
                }
                out.runs.push(pair);
            }
            5 => out.closed_end = f.u64().map_err(|e| corrupt("epoch state", e))?,
            6 => {
                let (pair, pu) = decode_pair_with_unknown(
                    "epoch state",
                    f.bytes().map_err(|e| corrupt("epoch state", e))?,
                )?;
                out.checkpoint = Some(pair);
                if !pu.is_empty() {
                    out.nested_unknown.get_or_insert_with(Default::default).checkpoint =
                        Some((pair, pu));
                } else if let Some(slot) = out.nested_unknown.as_deref_mut() {
                    slot.checkpoint = None;
                }
            }
            7 => {
                if out.versions.len() >= MAX_EPOCH_VERSIONS {
                    return Err(corrupt(
                        "epoch state",
                        format!("versions exceed limit {MAX_EPOCH_VERSIONS}"),
                    ));
                }
                let (v, vu) = decode_version(
                    "epoch state",
                    f.bytes().map_err(|e| corrupt("epoch state", e))?,
                )?;
                if !seen_versions.insert(v.id) {
                    return Err(corrupt(
                        "epoch state",
                        format!("duplicate version id {}", v.id),
                    ));
                }
                if !vu.is_empty() {
                    out.nested_unknown
                        .get_or_insert_with(Default::default)
                        .versions
                        .insert(v.id, vu);
                }
                out.versions.push(v);
            }
            8 => f
                .packed_u64s_bounded(&mut out.dropped, MAX_EPOCH_DROPPED)
                .map_err(|e| corrupt("epoch state", e))?,
            9 => {
                out.fast_wal = Some(decode_fast_wal(
                    "epoch state",
                    f.bytes().map_err(|e| corrupt("epoch state", e))?,
                    &mut out.nested_unknown,
                )?);
            }
            _ => out.unknown.push_raw_field(f.raw),
        }
    }
    if out.nested_unknown.as_deref().is_some_and(super::StateNestedUnknown::is_empty) {
        out.nested_unknown = None;
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Record
// ---------------------------------------------------------------------------

pub(crate) fn encode_record(record: &Record, format: u32) -> Result<Vec<u8>, Error> {
    record.unknown.validate(RECORD_KNOWN_TAGS).map_err(|e| corrupt("record", e))?;
    if record.keks.len() > MAX_KEY_RECORDS {
        return Err(corrupt("record", format!("keks exceed limit {MAX_KEY_RECORDS}")));
    }
    if record.deks.len() > MAX_KEY_RECORDS {
        return Err(corrupt("record", format!("deks exceed limit {MAX_KEY_RECORDS}")));
    }
    if record.inherited.len() > MAX_KEY_RECORDS {
        return Err(corrupt("record", format!("inherited keys exceed limit {MAX_KEY_RECORDS}")));
    }
    let mut seen_keks = BTreeSet::new();
    for kek in &record.keks {
        if !seen_keks.insert(kek.generation) {
            return Err(corrupt("record", format!("duplicate kek generation {}", kek.generation)));
        }
    }
    let mut seen_deks = BTreeSet::new();
    for dek in &record.deks {
        if !seen_deks.insert(dek.generation) {
            return Err(corrupt("record", format!("duplicate dek generation {}", dek.generation)));
        }
    }
    let mut seen_inherited = BTreeSet::new();
    for inh in &record.inherited {
        let key = (inh.cell, inh.dek.generation);
        if !seen_inherited.insert(key) {
            return Err(corrupt("record", format!("duplicate inherited key {key:?}")));
        }
    }
    let nested = record.nested_unknown.as_deref();
    if let Some(n) = nested {
        n.made.validate(MADE_KNOWN_TAGS).map_err(|e| corrupt("record made", e))?;
        n.made_origin
            .validate(ORIGIN_KNOWN_TAGS)
            .map_err(|e| corrupt("record made origin", e))?;
        for u in n.keks.values() {
            u.validate(KEK_KNOWN_TAGS).map_err(|e| corrupt("record kek", e))?;
        }
        for u in n.deks.values() {
            u.validate(DEK_KNOWN_TAGS).map_err(|e| corrupt("record dek", e))?;
        }
        for u in n.inherited.values() {
            u.validate(INHERITED_DEK_KNOWN_TAGS).map_err(|e| corrupt("record inherited", e))?;
        }
        for u in n.inherited_deks.values() {
            u.validate(DEK_KNOWN_TAGS).map_err(|e| corrupt("record inherited dek", e))?;
        }
    }
    if let Some(legacy) = &record.legacy {
        legacy
            .unknown
            .validate(EPOCH_STATE_KNOWN_TAGS)
            .map_err(|e| corrupt("record legacy state", e))?;
    }
    let empty = UnknownFields::new();
    let mut w = Writer::new();
    w.write_uint64(1, record.owner);
    write_made(
        &mut w,
        2,
        record.made,
        nested.map_or(&empty, |n| &n.made),
        nested.map_or(&empty, |n| &n.made_origin),
    );
    if let Some(kind) = record.kind {
        w.write_uint32_always(3, cell_kind_to_u32(kind));
    }
    for kek in &record.keks {
        write_kek(&mut w, 4, kek, nested.and_then(|n| n.keks.get(&kek.generation)));
    }
    w.write_bool(5, record.shredded);
    for dek in &record.deks {
        write_dek(&mut w, 6, dek, nested.and_then(|n| n.deks.get(&dek.generation)));
    }
    for inherited in &record.inherited {
        let key = (inherited.cell, inherited.dek.generation);
        write_inherited_dek(
            &mut w,
            7,
            inherited,
            nested.and_then(|n| n.inherited.get(&key)),
            nested.and_then(|n| n.inherited_deks.get(&key)),
        );
    }
    w.write_uint64(8, record.epoch);
    w.write_uint64(9, record.holder);
    w.write_uint64(10, record.token);
    w.write_uint64(11, record.swaps);
    w.write_opt_uint64(12, record.promoting);
    w.write_opt_uint64(13, record.opened);
    if let Some(legacy) = &record.legacy {
        // Encoding `legacy` as `encode_epoch_state(legacy, legacy.format.max(PROTO_VERSION))`
        // preserves `legacy.format` AND `legacy.unknown` cleanly in one length-delimited field.
        let legacy_bytes = encode_epoch_state(legacy, legacy.format.max(PROTO_VERSION))?;
        w.write_bytes_always(14, &legacy_bytes);
    }
    w.write_uint64(15, record.paths_from);
    w.write_opt_uint64(16, record.origin_paths_from);
    if let Some(level) = record.level {
        w.write_uint32_always(17, fsync_to_u32(level));
    }
    if let Some(wal) = record.wal {
        w.write_bytes_always(18, &wal);
    }
    w.write_unknown(&record.unknown);
    check_len("record", 4 + w.len(), MAX_OBJECT_BYTES)?;
    Ok(wrap_version(format, w.as_bytes()))
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_record_body(format: u32, bytes: &[u8]) -> Result<Record, Error> {
    check_len("record", bytes.len().saturating_add(4), MAX_OBJECT_BYTES)?;
    let mut r = Reader::new(bytes);
    let mut out = Record { format, ..Record::default() };
    let mut seen_keks = BTreeSet::new();
    let mut seen_deks = BTreeSet::new();
    let mut seen_inherited = BTreeSet::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt("record", e))? {
        match f.tag {
            1 => out.owner = f.u64().map_err(|e| corrupt("record", e))?,
            2 => {
                let (made, mu, ou) =
                    decode_made("record", f.bytes().map_err(|e| corrupt("record", e))?)?;
                out.made = made;
                if !mu.is_empty() || !ou.is_empty() {
                    let slot = out.nested_unknown.get_or_insert_with(Default::default);
                    slot.made = mu;
                    slot.made_origin = ou;
                } else if let Some(slot) = out.nested_unknown.as_deref_mut() {
                    slot.made = UnknownFields::new();
                    slot.made_origin = UnknownFields::new();
                }
            }
            3 => {
                out.kind = Some(cell_kind_from_u32(
                    "record",
                    f.u32().map_err(|e| corrupt("record", e))?,
                )?);
            }
            4 => {
                if out.keks.len() >= MAX_KEY_RECORDS {
                    return Err(corrupt(
                        "record",
                        format!("keks exceed limit {MAX_KEY_RECORDS}"),
                    ));
                }
                let (kek, ku) =
                    decode_kek("record", f.bytes().map_err(|e| corrupt("record", e))?)?;
                if !seen_keks.insert(kek.generation) {
                    return Err(corrupt(
                        "record",
                        format!("duplicate kek generation {}", kek.generation),
                    ));
                }
                if !ku.is_empty() {
                    out.nested_unknown
                        .get_or_insert_with(Default::default)
                        .keks
                        .insert(kek.generation, ku);
                }
                out.keks.push(kek);
            }
            5 => out.shredded = f.bool().map_err(|e| corrupt("record", e))?,
            6 => {
                if out.deks.len() >= MAX_KEY_RECORDS {
                    return Err(corrupt(
                        "record",
                        format!("deks exceed limit {MAX_KEY_RECORDS}"),
                    ));
                }
                let (dek, du) =
                    decode_dek("record", f.bytes().map_err(|e| corrupt("record", e))?)?;
                if !seen_deks.insert(dek.generation) {
                    return Err(corrupt(
                        "record",
                        format!("duplicate dek generation {}", dek.generation),
                    ));
                }
                if !du.is_empty() {
                    out.nested_unknown
                        .get_or_insert_with(Default::default)
                        .deks
                        .insert(dek.generation, du);
                }
                out.deks.push(dek);
            }
            7 => {
                if out.inherited.len() >= MAX_KEY_RECORDS {
                    return Err(corrupt(
                        "record",
                        format!("inherited keys exceed limit {MAX_KEY_RECORDS}"),
                    ));
                }
                let (inh, iu, du) = decode_inherited_dek(
                    "record",
                    f.bytes().map_err(|e| corrupt("record", e))?,
                )?;
                let key = (inh.cell, inh.dek.generation);
                if !seen_inherited.insert(key) {
                    return Err(corrupt("record", format!("duplicate inherited key {key:?}")));
                }
                if !iu.is_empty() {
                    out.nested_unknown
                        .get_or_insert_with(Default::default)
                        .inherited
                        .insert(key, iu);
                }
                if !du.is_empty() {
                    out.nested_unknown
                        .get_or_insert_with(Default::default)
                        .inherited_deks
                        .insert(key, du);
                }
                out.inherited.push(inh);
            }
            8 => out.epoch = f.u64().map_err(|e| corrupt("record", e))?,
            9 => out.holder = f.u64().map_err(|e| corrupt("record", e))?,
            10 => out.token = f.u64().map_err(|e| corrupt("record", e))?,
            11 => out.swaps = f.u64().map_err(|e| corrupt("record", e))?,
            12 => out.promoting = Some(f.u64().map_err(|e| corrupt("record", e))?),
            13 => out.opened = Some(f.u64().map_err(|e| corrupt("record", e))?),
            14 => {
                let legacy_bytes = f.bytes().map_err(|e| corrupt("record", e))?;
                let (ver_bytes, body) = legacy_bytes
                    .split_first_chunk::<4>()
                    .ok_or_else(|| corrupt("record legacy state", "missing version"))?;
                let legacy_fmt = u32::from_le_bytes(*ver_bytes);
                if legacy_fmt < PROTO_VERSION || legacy_fmt > super::FORMAT.current {
                    return Err(corrupt(
                        "record legacy state",
                        format!("unexpected legacy format {legacy_fmt}"),
                    ));
                }
                out.legacy = Some(decode_epoch_state_body(legacy_fmt, body)?);
            }
            15 => out.paths_from = f.u64().map_err(|e| corrupt("record", e))?,
            16 => out.origin_paths_from = Some(f.u64().map_err(|e| corrupt("record", e))?),
            17 => {
                out.level =
                    Some(fsync_from_u32("record", f.u32().map_err(|e| corrupt("record", e))?)?);
            }
            18 => {
                out.wal = Some(f.fixed_bytes::<16>().map_err(|e| corrupt("record", e))?);
            }
            _ => out.unknown.push_raw_field(f.raw),
        }
    }
    if out.nested_unknown.as_deref().is_some_and(super::RecordNestedUnknown::is_empty) {
        out.nested_unknown = None;
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Reference, Mirror, Retired
// ---------------------------------------------------------------------------

pub(crate) fn encode_reference(r: &Reference, format: u32) -> Result<Vec<u8>, Error> {
    r.unknown.validate(REFERENCE_KNOWN_TAGS).map_err(|e| corrupt("reference", e))?;
    let mut w = Writer::new();
    w.write_uint64(1, r.owner);
    w.write_unknown(&r.unknown);
    check_len("reference", 4 + w.len(), MAX_SMALL_OBJECT_BYTES)?;
    Ok(wrap_version(format, w.as_bytes()))
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_reference_body(format: u32, bytes: &[u8]) -> Result<Reference, Error> {
    check_len("reference", bytes.len().saturating_add(4), MAX_SMALL_OBJECT_BYTES)?;
    let mut r = Reader::new(bytes);
    let mut owner = 0u64;
    let mut unknown = UnknownFields::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt("reference", e))? {
        match f.tag {
            1 => owner = f.u64().map_err(|e| corrupt("reference", e))?,
            _ => unknown.push_raw_field(f.raw),
        }
    }
    Ok(Reference { format, owner, unknown })
}

pub(crate) fn encode_mirror(m: &Mirror, format: u32) -> Result<Vec<u8>, Error> {
    m.unknown.validate(MIRROR_KNOWN_TAGS).map_err(|e| corrupt("mirror", e))?;
    let mut w = Writer::new();
    match m.state {
        MirrorState::Marked => w.write_bool_always(1, true),
        MirrorState::Copying { owner } => w.write_uint64_always(2, owner),
    }
    w.write_unknown(&m.unknown);
    check_len("mirror", 4 + w.len(), MAX_SMALL_OBJECT_BYTES)?;
    Ok(wrap_version(format, w.as_bytes()))
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_mirror_body(format: u32, bytes: &[u8]) -> Result<Mirror, Error> {
    check_len("mirror", bytes.len().saturating_add(4), MAX_SMALL_OBJECT_BYTES)?;
    let mut r = Reader::new(bytes);
    let mut marked = None;
    let mut copying_owner = None;
    let mut unknown = UnknownFields::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt("mirror", e))? {
        match f.tag {
            1 => marked = Some(f.bool().map_err(|e| corrupt("mirror", e))?),
            2 => copying_owner = Some(f.u64().map_err(|e| corrupt("mirror", e))?),
            _ => unknown.push_raw_field(f.raw),
        }
    }
    let state = match (marked, copying_owner) {
        (Some(true), None) => MirrorState::Marked,
        (None, Some(owner)) | (Some(false), Some(owner)) => MirrorState::Copying { owner },
        (Some(true), Some(_)) => {
            return Err(corrupt("mirror", "cannot be both Marked and Copying"));
        }
        (None | Some(false), None) => {
            return Err(corrupt("mirror", "missing MirrorState (neither Marked nor Copying)"));
        }
    };
    Ok(Mirror { format, state, unknown })
}

pub(crate) fn encode_retired(r: &Retired, format: u32) -> Result<Vec<u8>, Error> {
    r.unknown.validate(RETIRED_KNOWN_TAGS).map_err(|e| corrupt("retired", e))?;
    let mut w = Writer::new();
    w.write_unknown(&r.unknown);
    check_len("retired", 4 + w.len(), MAX_SMALL_OBJECT_BYTES)?;
    Ok(wrap_version(format, w.as_bytes()))
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_retired_body(format: u32, bytes: &[u8]) -> Result<Retired, Error> {
    check_len("retired", bytes.len().saturating_add(4), MAX_SMALL_OBJECT_BYTES)?;
    let mut r = Reader::new(bytes);
    let mut unknown = UnknownFields::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt("retired", e))? {
        unknown.push_raw_field(f.raw);
    }
    Ok(Retired { format, unknown })
}

// ---------------------------------------------------------------------------
// CollectorLease, Passed, Usage
// ---------------------------------------------------------------------------

pub(crate) fn encode_collector_lease(
    lease: &CollectorLease,
    format: u32,
) -> Result<Vec<u8>, Error> {
    lease
        .unknown
        .validate(COLLECTOR_LEASE_KNOWN_TAGS)
        .map_err(|e| corrupt("collector lease", e))?;
    if let Some(p) = &lease.passed {
        if p.usage.kinds.len() > MAX_USAGE_KINDS {
            return Err(corrupt(
                "collector lease",
                format!("usage kinds exceed limit {MAX_USAGE_KINDS}"),
            ));
        }
        p.unknown.validate(PASSED_KNOWN_TAGS).map_err(|e| corrupt("collector lease passed", e))?;
        p.usage
            .unknown
            .validate(USAGE_KNOWN_TAGS)
            .map_err(|e| corrupt("collector lease usage", e))?;
    }
    let mut w = Writer::new();
    w.write_uint64(1, lease.epoch);
    w.write_uint64(2, lease.holder);
    w.write_uint64(3, lease.until);
    w.write_uint64(4, lease.ended);
    if let Some(passed) = &lease.passed {
        w.write_message(5, |p| {
            if let Some(listing) = passed.listing {
                p.write_bytes_always(1, &listing);
            }
            p.write_message(2, |u| {
                u.write_uint64(1, passed.usage.measured);
                for (kind, sum) in &passed.usage.kinds {
                    u.write_message(2, |entry| {
                        entry.write_string(1, kind);
                        entry.write_uint64(2, sum.objects);
                        entry.write_uint64(3, sum.bytes);
                    });
                }
                u.write_unknown(&passed.usage.unknown);
            });
            p.write_unknown(&passed.unknown);
        });
    }
    w.write_unknown(&lease.unknown);
    check_len("collector lease", 4 + w.len(), MAX_OBJECT_BYTES)?;
    Ok(wrap_version(format, w.as_bytes()))
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_collector_lease_body(
    format: u32,
    bytes: &[u8],
) -> Result<CollectorLease, Error> {
    check_len("collector lease", bytes.len().saturating_add(4), MAX_OBJECT_BYTES)?;
    let mut r = Reader::new(bytes);
    let mut epoch = 0u64;
    let mut holder = 0u64;
    let mut until = 0u64;
    let mut ended = 0u64;
    let mut passed = None;
    let mut unknown = UnknownFields::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt("collector lease", e))? {
        match f.tag {
            1 => epoch = f.u64().map_err(|e| corrupt("collector lease", e))?,
            2 => holder = f.u64().map_err(|e| corrupt("collector lease", e))?,
            3 => until = f.u64().map_err(|e| corrupt("collector lease", e))?,
            4 => ended = f.u64().map_err(|e| corrupt("collector lease", e))?,
            5 => {
                let mut pr = Reader::new(f.bytes().map_err(|e| corrupt("collector lease", e))?);
                let mut listing = None;
                let mut usage = Usage::default();
                let mut p_unknown = UnknownFields::new();
                while let Some(pf) = pr.next_field().map_err(|e| corrupt("collector lease", e))? {
                    match pf.tag {
                        1 => {
                            listing = Some(
                                pf.fixed_bytes::<32>().map_err(|e| corrupt("collector lease", e))?,
                            );
                        }
                        2 => {
                            let mut ur = Reader::new(
                                pf.bytes().map_err(|e| corrupt("collector lease", e))?,
                            );
                            let mut measured = 0u64;
                            let mut kinds = BTreeMap::new();
                            let mut u_unknown = UnknownFields::new();
                            while let Some(uf) =
                                ur.next_field().map_err(|e| corrupt("collector lease", e))?
                            {
                                match uf.tag {
                                    1 => {
                                        measured =
                                            uf.u64().map_err(|e| corrupt("collector lease", e))?;
                                    }
                                    2 => {
                                        if kinds.len() >= MAX_USAGE_KINDS {
                                            return Err(corrupt(
                                                "collector lease",
                                                format!("usage kinds exceed limit {MAX_USAGE_KINDS}"),
                                            ));
                                        }
                                        let mut er = Reader::new(
                                            uf.bytes()
                                                .map_err(|e| corrupt("collector lease", e))?,
                                        );
                                        let mut name = String::new();
                                        let mut objects = 0u64;
                                        let mut bytes_sum = 0u64;
                                        while let Some(ef) = er
                                            .next_field()
                                            .map_err(|e| corrupt("collector lease", e))?
                                        {
                                            match ef.tag {
                                                1 => {
                                                    name = ef
                                                        .str()
                                                        .map_err(|e| corrupt("collector lease", e))?
                                                        .to_owned();
                                                }
                                                2 => {
                                                    objects = ef
                                                        .u64()
                                                        .map_err(|e| corrupt("collector lease", e))?;
                                                }
                                                3 => {
                                                    bytes_sum = ef
                                                        .u64()
                                                        .map_err(|e| corrupt("collector lease", e))?;
                                                }
                                                _ => {}
                                            }
                                        }
                                        kinds.insert(name, Sum { objects, bytes: bytes_sum });
                                    }
                                    _ => u_unknown.push_raw_field(uf.raw),
                                }
                            }
                            usage = Usage { measured, kinds, unknown: u_unknown };
                        }
                        _ => p_unknown.push_raw_field(pf.raw),
                    }
                }
                passed = Some(Passed { listing, usage, unknown: p_unknown });
            }
            _ => unknown.push_raw_field(f.raw),
        }
    }
    Ok(CollectorLease { format, epoch, holder, until, ended, passed, unknown })
}

// ---------------------------------------------------------------------------
// Identity, Registry, Entry, Details
// ---------------------------------------------------------------------------

pub(crate) fn encode_identity(id: &Identity, format: u32) -> Result<Vec<u8>, Error> {
    id.unknown.validate(IDENTITY_KNOWN_TAGS).map_err(|e| corrupt("identity", e))?;
    let mut w = Writer::new();
    w.write_uint32(1, u32::from(id.number));
    w.write_uint64(2, id.id);
    w.write_unknown(&id.unknown);
    check_len("identity", 4 + w.len(), MAX_SMALL_OBJECT_BYTES)?;
    Ok(wrap_version(format, w.as_bytes()))
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_identity_body(format: u32, bytes: &[u8]) -> Result<Identity, Error> {
    check_len("identity", bytes.len().saturating_add(4), MAX_SMALL_OBJECT_BYTES)?;
    let mut r = Reader::new(bytes);
    let mut number = 0u16;
    let mut id = 0u64;
    let mut unknown = UnknownFields::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt("identity", e))? {
        match f.tag {
            1 => number = f.u16().map_err(|e| corrupt("identity", e))?,
            2 => id = f.u64().map_err(|e| corrupt("identity", e))?,
            _ => unknown.push_raw_field(f.raw),
        }
    }
    Ok(Identity { format, number, id, unknown })
}

pub(crate) fn encode_registry(reg: &Registry, format: u32) -> Result<Vec<u8>, Error> {
    if reg.buckets.len() > MAX_REGISTRY_BUCKETS {
        return Err(corrupt(
            "registry",
            format!("bucket entries exceed limit {MAX_REGISTRY_BUCKETS}"),
        ));
    }
    reg.unknown.validate(REGISTRY_KNOWN_TAGS).map_err(|e| corrupt("registry", e))?;
    for entry in &reg.buckets {
        entry.unknown.validate(ENTRY_KNOWN_TAGS).map_err(|e| corrupt("registry entry", e))?;
        entry
            .details
            .unknown
            .validate(DETAILS_KNOWN_TAGS)
            .map_err(|e| corrupt("registry details", e))?;
    }
    let mut w = Writer::new();
    w.write_uint64(1, reg.version);
    for entry in &reg.buckets {
        w.write_message(2, |e| {
            e.write_uint32(1, u32::from(entry.number));
            e.write_uint64(2, entry.id);
            e.write_message(3, |d| {
                d.write_opt_string(1, entry.details.provider.as_deref());
                d.write_opt_string(2, entry.details.region.as_deref());
                d.write_opt_string(3, entry.details.url.as_deref());
                d.write_opt_string(4, entry.details.endpoint.as_deref());
                d.write_opt_string(5, entry.details.kms.as_deref());
                d.write_opt_string(6, entry.details.master_key_id.as_deref());
                d.write_unknown(&entry.details.unknown);
            });
            e.write_unknown(&entry.unknown);
        });
    }
    w.write_unknown(&reg.unknown);
    check_len("registry", 4 + w.len(), MAX_OBJECT_BYTES)?;
    Ok(wrap_version(format, w.as_bytes()))
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_registry_body(format: u32, bytes: &[u8]) -> Result<Registry, Error> {
    check_len("registry", bytes.len().saturating_add(4), MAX_OBJECT_BYTES)?;
    let mut r = Reader::new(bytes);
    let mut version = 0u64;
    let mut buckets = Vec::new();
    let mut unknown = UnknownFields::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt("registry", e))? {
        match f.tag {
            1 => version = f.u64().map_err(|e| corrupt("registry", e))?,
            2 => {
                if buckets.len() >= MAX_REGISTRY_BUCKETS {
                    return Err(corrupt(
                        "registry",
                        format!("bucket entries exceed limit {MAX_REGISTRY_BUCKETS}"),
                    ));
                }
                let mut er = Reader::new(f.bytes().map_err(|e| corrupt("registry", e))?);
                let mut number = 0u16;
                let mut id = 0u64;
                let mut details = Details::default();
                let mut e_unknown = UnknownFields::new();
                while let Some(ef) = er.next_field().map_err(|e| corrupt("registry", e))? {
                    match ef.tag {
                        1 => number = ef.u16().map_err(|e| corrupt("registry", e))?,
                        2 => id = ef.u64().map_err(|e| corrupt("registry", e))?,
                        3 => {
                            let mut dr =
                                Reader::new(ef.bytes().map_err(|e| corrupt("registry", e))?);
                            let mut d = Details::default();
                            while let Some(df) =
                                dr.next_field().map_err(|e| corrupt("registry", e))?
                            {
                                match df.tag {
                                    1 => {
                                        d.provider = Some(
                                            df.str()
                                                .map_err(|e| corrupt("registry", e))?
                                                .to_owned(),
                                        );
                                    }
                                    2 => {
                                        d.region = Some(
                                            df.str()
                                                .map_err(|e| corrupt("registry", e))?
                                                .to_owned(),
                                        );
                                    }
                                    3 => {
                                        d.url = Some(
                                            df.str()
                                                .map_err(|e| corrupt("registry", e))?
                                                .to_owned(),
                                        );
                                    }
                                    4 => {
                                        d.endpoint = Some(
                                            df.str()
                                                .map_err(|e| corrupt("registry", e))?
                                                .to_owned(),
                                        );
                                    }
                                    5 => {
                                        d.kms = Some(
                                            df.str()
                                                .map_err(|e| corrupt("registry", e))?
                                                .to_owned(),
                                        );
                                    }
                                    6 => {
                                        d.master_key_id = Some(
                                            df.str()
                                                .map_err(|e| corrupt("registry", e))?
                                                .to_owned(),
                                        );
                                    }
                                    _ => d.unknown.push_raw_field(df.raw),
                                }
                            }
                            details = d;
                        }
                        _ => e_unknown.push_raw_field(ef.raw),
                    }
                }
                buckets.push(Entry { number, id, details, unknown: e_unknown });
            }
            _ => unknown.push_raw_field(f.raw),
        }
    }
    Ok(Registry { format, version, buckets, unknown })
}

// ---------------------------------------------------------------------------
// BlockTaker (objectid), OwnExtent, Evidence
// ---------------------------------------------------------------------------

#[cfg(feature = "full")]
pub(crate) fn encode_block_taker(
    bt: &crate::objectid::BlockTaker,
    format: u32,
) -> Result<Vec<u8>, Error> {
    bt.unknown.validate(BLOCK_TAKER_KNOWN_TAGS).map_err(|e| corrupt("objectid", e))?;
    let mut w = Writer::new();
    w.write_uint64(1, bt.taker);
    w.write_unknown(&bt.unknown);
    check_len("objectid", 4 + w.len(), MAX_SMALL_OBJECT_BYTES)?;
    Ok(wrap_version(format, w.as_bytes()))
}

#[cfg(all(test, feature = "full"))]
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_block_taker_body(
    format: u32,
    bytes: &[u8],
) -> Result<crate::objectid::BlockTaker, Error> {
    check_len("objectid", bytes.len().saturating_add(4), MAX_SMALL_OBJECT_BYTES)?;
    let mut r = Reader::new(bytes);
    let mut taker = 0u64;
    let mut unknown = UnknownFields::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt("objectid", e))? {
        match f.tag {
            1 => taker = f.u64().map_err(|e| corrupt("objectid", e))?,
            _ => unknown.push_raw_field(f.raw),
        }
    }
    Ok(crate::objectid::BlockTaker { format, taker, unknown })
}

pub(crate) fn encode_own_extent(extent: ExtentId, format: u32) -> Vec<u8> {
    let mut w = Writer::new();
    w.write_uint64(1, extent.cell);
    w.write_uint64(2, extent.sequence);
    wrap_version(format, w.as_bytes())
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_own_extent_body(bytes: &[u8]) -> Result<ExtentId, Error> {
    check_len("own extent footer", bytes.len(), MAX_SMALL_OBJECT_BYTES)?;
    let mut r = Reader::new(bytes);
    let mut cell = 0u64;
    let mut sequence = 0u64;
    while let Some(f) = r.next_field().map_err(|e| corrupt("own extent footer", e))? {
        match f.tag {
            1 => cell = f.u64().map_err(|e| corrupt("own extent footer", e))?,
            2 => sequence = f.u64().map_err(|e| corrupt("own extent footer", e))?,
            _ => {}
        }
    }
    Ok(ExtentId::new(cell, sequence))
}

#[cfg(feature = "full")]
pub(crate) fn encode_evidence_footer(
    footer: &crate::evidence::Footer,
    format: u32,
) -> Result<Vec<u8>, Error> {
    footer
        .unknown
        .validate(EVIDENCE_FOOTER_KNOWN_TAGS)
        .map_err(|e| corrupt("evidence footer", e))?;
    let mut w = Writer::new();
    w.write_string(1, &footer.key);
    w.write_unknown(&footer.unknown);
    check_len("evidence footer", 4 + w.len(), MAX_SMALL_OBJECT_BYTES)?;
    Ok(wrap_version(format, w.as_bytes()))
}

#[cfg(feature = "full")]
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_evidence_footer_body(
    format: u32,
    bytes: &[u8],
) -> Result<crate::evidence::Footer, Error> {
    check_len("evidence footer", bytes.len().saturating_add(4), MAX_SMALL_OBJECT_BYTES)?;
    let mut r = Reader::new(bytes);
    let mut key = String::new();
    let mut unknown = UnknownFields::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt("evidence footer", e))? {
        match f.tag {
            1 => key = f.str().map_err(|e| corrupt("evidence footer", e))?.to_owned(),
            _ => unknown.push_raw_field(f.raw),
        }
    }
    Ok(crate::evidence::Footer { format, key, unknown })
}

#[cfg(feature = "full")]
pub(crate) fn encode_evidence_units(units: &[crate::evidence::Unit]) -> Vec<u8> {
    let mut w = Writer::new();
    for unit in units {
        w.write_message(1, |sub| {
            sub.write_uint64(1, unit.extent.cell);
            sub.write_uint64(2, unit.extent.sequence);
            sub.write_uint64(3, unit.mib);
            sub.write_uint32(4, unit.first);
        });
    }
    w.into_bytes()
}

#[cfg(feature = "full")]
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_evidence_units(bytes: &[u8]) -> Result<Vec<crate::evidence::Unit>, Error> {
    check_len("evidence units", bytes.len(), MAX_OBJECT_BYTES)?;
    let mut r = Reader::new(bytes);
    let mut units = Vec::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt("evidence units", e))? {
        if f.tag == 1 {
            if units.len() >= crate::evidence::MOST_UNITS {
                return Err(corrupt(
                    "evidence units",
                    format!("units exceed limit {}", crate::evidence::MOST_UNITS),
                ));
            }
            let mut ur = Reader::new(f.bytes().map_err(|e| corrupt("evidence units", e))?);
            let mut cell = 0u64;
            let mut sequence = 0u64;
            let mut mib = 0u64;
            let mut first = 0u32;
            while let Some(uf) = ur.next_field().map_err(|e| corrupt("evidence units", e))? {
                match uf.tag {
                    1 => cell = uf.u64().map_err(|e| corrupt("evidence units", e))?,
                    2 => sequence = uf.u64().map_err(|e| corrupt("evidence units", e))?,
                    3 => mib = uf.u64().map_err(|e| corrupt("evidence units", e))?,
                    4 => first = uf.u32().map_err(|e| corrupt("evidence units", e))?,
                    _ => {}
                }
            }
            units.push(crate::evidence::Unit {
                extent: ExtentId::new(cell, sequence),
                mib,
                first,
            });
        }
    }
    Ok(units)
}

// ---------------------------------------------------------------------------
// Checkpoint State & Appendix
// ---------------------------------------------------------------------------

#[cfg(feature = "full")]
pub(crate) fn encode_checkpoint_state(state: &State, format: u32) -> Result<Vec<u8>, Error> {
    state.unknown.validate(STATE_KNOWN_TAGS).map_err(|e| corrupt("checkpoint state", e))?;
    if state.extents.len() > MAX_CHECKPOINT_EXTENTS {
        return Err(corrupt(
            "checkpoint state",
            format!("extents exceed limit {MAX_CHECKPOINT_EXTENTS}"),
        ));
    }
    if state.spent.runs().count() > MAX_SPENT_RUNS {
        return Err(corrupt(
            "checkpoint state",
            format!("spent runs exceed limit {MAX_SPENT_RUNS}"),
        ));
    }
    if let Some(begun) = &state.begun
        && begun.runs.len() > MAX_CHECKPOINT_EXTENTS
    {
        return Err(corrupt(
            "checkpoint state",
            format!("begun runs exceed limit {MAX_CHECKPOINT_EXTENTS}"),
        ));
    }
    let mut w = Writer::new();
    write_cell_id(&mut w, 1, state.cell);
    for (extent, loc) in &state.extents {
        w.write_message(2, |e| {
            e.write_uint64(1, extent.cell);
            e.write_uint64(2, extent.sequence);
            e.write_string(3, &loc.key);
            e.write_uint64(4, loc.offset);
            e.write_uint64(5, loc.len);
        });
    }
    w.write_uint64(3, state.next_sequence);
    w.write_opt_bytes(4, state.root.as_deref());
    w.write_opt_uint64(5, state.last_commit);
    w.write_opt_uint64(6, state.through);
    for (start, end) in state.spent.runs() {
        write_pair(&mut w, 7, start, end);
    }
    w.write_opt_uint64(8, state.capacity);
    if let Some(begun) = &state.begun {
        w.write_message(9, |b| {
            b.write_uint64(1, begun.commit);
            for (extent, loc) in &begun.runs {
                b.write_message(2, |run| {
                    run.write_uint64(1, extent.cell);
                    run.write_uint64(2, extent.sequence);
                    run.write_string(3, &loc.key);
                    run.write_uint64(4, loc.offset);
                    run.write_uint64(5, loc.len);
                });
            }
        });
    }
    w.write_unknown(&state.unknown);
    check_len("checkpoint state", 4 + w.len(), MAX_OBJECT_BYTES)?;
    Ok(wrap_version(format, w.as_bytes()))
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_checkpoint_state_body(bytes: &[u8]) -> Result<State, Error> {
    check_len("checkpoint state", bytes.len().saturating_add(4), MAX_OBJECT_BYTES)?;
    let mut r = Reader::new(bytes);
    let mut cell = CellId { tenant: 0, id: 0 };
    let mut extents = imbl::OrdMap::new();
    let mut next_sequence = 0u64;
    let mut root = None;
    let mut last_commit = None;
    let mut through = None;
    let mut spent = Spent::default();
    let mut spent_runs: usize = 0;
    let mut capacity = None;
    let mut begun = None;
    let mut unknown = UnknownFields::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt("checkpoint state", e))? {
        match f.tag {
            1 => {
                cell = decode_cell_id(
                    "checkpoint state",
                    f.bytes().map_err(|e| corrupt("checkpoint state", e))?,
                )?;
            }
            2 => {
                if extents.len() >= MAX_CHECKPOINT_EXTENTS {
                    return Err(corrupt(
                        "checkpoint state",
                        format!("extents exceed limit {MAX_CHECKPOINT_EXTENTS}"),
                    ));
                }
                let (id, loc) = decode_extent_location(
                    "checkpoint state",
                    f.bytes().map_err(|e| corrupt("checkpoint state", e))?,
                )?;
                extents.insert(id, loc);
            }
            3 => next_sequence = f.u64().map_err(|e| corrupt("checkpoint state", e))?,
            4 => {
                root = Some(f.bytes().map_err(|e| corrupt("checkpoint state", e))?.to_vec());
            }
            5 => last_commit = Some(f.u64().map_err(|e| corrupt("checkpoint state", e))?),
            6 => through = Some(f.u64().map_err(|e| corrupt("checkpoint state", e))?),
            7 => {
                if spent_runs >= MAX_SPENT_RUNS {
                    return Err(corrupt(
                        "checkpoint state",
                        format!("spent runs exceed limit {MAX_SPENT_RUNS}"),
                    ));
                }
                spent_runs = spent_runs.saturating_add(1);
                let (start, end) = decode_pair(
                    "checkpoint state",
                    f.bytes().map_err(|e| corrupt("checkpoint state", e))?,
                )?;
                spent.insert_run(start, end);
            }
            8 => capacity = Some(f.u64().map_err(|e| corrupt("checkpoint state", e))?),
            9 => {
                let mut br = Reader::new(f.bytes().map_err(|e| corrupt("checkpoint state", e))?);
                let mut commit = 0u64;
                let mut runs = Vec::new();
                while let Some(bf) = br.next_field().map_err(|e| corrupt("checkpoint state", e))? {
                    match bf.tag {
                        1 => commit = bf.u64().map_err(|e| corrupt("checkpoint state", e))?,
                        2 => {
                            if runs.len() >= MAX_CHECKPOINT_EXTENTS {
                                return Err(corrupt(
                                    "checkpoint state",
                                    format!("begun runs exceed limit {MAX_CHECKPOINT_EXTENTS}"),
                                ));
                            }
                            let (id, loc) = decode_extent_location(
                                "checkpoint state",
                                bf.bytes().map_err(|e| corrupt("checkpoint state", e))?,
                            )?;
                            runs.push((id, loc));
                        }
                        _ => {}
                    }
                }
                begun = Some(Begun { commit, runs });
            }
            _ => unknown.push_raw_field(f.raw),
        }
    }
    Ok(State {
        cell,
        extents,
        next_sequence,
        root,
        last_commit,
        through,
        spent,
        capacity,
        begun,
        lengths: Default::default(),
        unknown,
        footer_unknown: UnknownFields::new(),
    })
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn decode_extent_location(what: &str, bytes: &[u8]) -> Result<(ExtentId, Location), Error> {
    let mut r = Reader::new(bytes);
    let mut cell = 0u64;
    let mut sequence = 0u64;
    let mut key: Arc<str> = Arc::from("");
    let mut offset = 0u64;
    let mut len = 0u64;
    while let Some(f) = r.next_field().map_err(|e| corrupt(what, e))? {
        match f.tag {
            1 => cell = f.u64().map_err(|e| corrupt(what, e))?,
            2 => sequence = f.u64().map_err(|e| corrupt(what, e))?,
            3 => key = Arc::from(f.str().map_err(|e| corrupt(what, e))?),
            4 => offset = f.u64().map_err(|e| corrupt(what, e))?,
            5 => len = f.u64().map_err(|e| corrupt(what, e))?,
            _ => {}
        }
    }
    Ok((ExtentId::new(cell, sequence), Location { key, offset, len }))
}

#[cfg(feature = "full")]
pub(crate) fn encode_checkpoint_appendix(
    numbered: &[(u64, u64, u64)],
    format: u32,
) -> Result<Vec<u8>, Error> {
    if numbered.len() > MAX_APPENDIX_ENTRIES {
        return Err(corrupt(
            "checkpoint appendix",
            format!("entries exceed limit {MAX_APPENDIX_ENTRIES}"),
        ));
    }
    let mut w = Writer::new();
    for &(segment, epoch, len) in numbered {
        w.write_message(1, |sub| {
            sub.write_uint64(1, segment);
            sub.write_uint64(2, epoch);
            sub.write_uint64(3, len);
        });
    }
    check_len("checkpoint appendix", 4 + w.len(), MAX_OBJECT_BYTES)?;
    Ok(wrap_version(format, w.as_bytes()))
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_checkpoint_appendix_body(bytes: &[u8]) -> Result<Vec<(u64, u64, u64)>, Error> {
    check_len("checkpoint appendix", bytes.len(), MAX_OBJECT_BYTES)?;
    let mut r = Reader::new(bytes);
    let mut out = Vec::new();
    while let Some(f) = r.next_field().map_err(|e| corrupt("checkpoint appendix", e))? {
        if f.tag == 1 {
            if out.len() >= MAX_APPENDIX_ENTRIES {
                return Err(corrupt(
                    "checkpoint appendix",
                    format!("entries exceed limit {MAX_APPENDIX_ENTRIES}"),
                ));
            }
            let mut sr = Reader::new(f.bytes().map_err(|e| corrupt("checkpoint appendix", e))?);
            let mut segment = 0u64;
            let mut epoch = 0u64;
            let mut len = 0u64;
            while let Some(sf) = sr.next_field().map_err(|e| corrupt("checkpoint appendix", e))? {
                match sf.tag {
                    1 => segment = sf.u64().map_err(|e| corrupt("checkpoint appendix", e))?,
                    2 => epoch = sf.u64().map_err(|e| corrupt("checkpoint appendix", e))?,
                    3 => len = sf.u64().map_err(|e| corrupt("checkpoint appendix", e))?,
                    _ => {}
                }
            }
            out.push((segment, epoch, len));
        }
    }
    Ok(out)
}
