// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Protobuf wire codecs (`prost::Message` with `#[prost(unknown_fields)]`) for `cell directory`
//! v22+ (`STORAGE_KEEP_UNKNOWN_FIELDS`): `wal` (`Slot`), `log` (`LogRecord`), `local-punch`
//! (`LocalPunchTail`), `local-checkpoint` (`Rest`), and `ephemeral-keys` (`EphemeralKeys`).

use crate::layout::{LocalPunchTail, MAX_LOCAL_PUNCH_BYTES};
use crate::wal::{Bytes, LogRecord, Runs};
use anyhow::{Error, bail, ensure};
use bucket_cell::keys::{Dek, InheritedDek, Kek};
use extent_device::ExtentId;
use extent_frame::segment::{CellId, Contents};
use extent_frame::spent::Spent;
use extent_keys::Wrapped;
use std::collections::{BTreeSet, HashSet};

/// First cell directory version using Protobuf wire encoding for binary metadata records and
/// unknown-key preservation for text `store` descriptions.
pub const PROTO_MIN_VERSION: u32 = 22;

const MAX_SLOT_PAYLOAD_BYTES: usize = 4096;
const MAX_LOG_RECORD_BYTES: usize = 64 << 20;
const MAX_KEYS_BYTES: usize = 1 << 20;
const MAX_REST_BYTES: usize = 64 << 20;
const MAX_PUNCH_EXTENTS: usize = 1 << 20;
const MAX_SPENT_RUNS: usize = MAX_REST_BYTES / 2;
const MAX_DEKS: usize = 1024;
const MAX_INHERITED: usize = 4096;

pub(crate) fn check_unknown_tags(
    what: &str,
    unknown: &prost::UnknownFieldList,
    known: &[u32],
) -> Result<(), Error> {
    for (tag, _) in unknown.iter() {
        if known.contains(&tag) {
            bail!("{what}: unknown_fields collides with known tag {tag}");
        }
    }
    Ok(())
}

fn reject_tuple_unknown(what: &str, unknown: &prost::UnknownFieldList) -> Result<(), Error> {
    ensure!(unknown.is_empty(), "{what}: unexpected unknown fields on fixed tuple");
    Ok(())
}

fn finish_encode<M: prost::Message>(
    what: &str,
    format: u32,
    msg: &M,
    max: usize,
) -> Result<Vec<u8>, Error> {
    let total = 4usize.saturating_add(msg.encoded_len());
    ensure!(total <= max, "{what}: encoded size {total} exceeds limit {max}");
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&format.to_le_bytes());
    msg.encode(&mut out).expect("Vec<u8> has unbounded capacity");
    Ok(out)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn decode_payload<M: prost::Message + Default>(
    what: &str,
    payload: &[u8],
    max: usize,
) -> Result<M, Error> {
    ensure!(
        payload.len().saturating_add(4) <= max,
        "{what}: payload of {} bytes exceeds limit {max}",
        payload.len()
    );
    M::decode(payload).map_err(|err| anyhow::anyhow!("{what}: protobuf decode: {err}"))
}

// ---------------------------------------------------------------------------
// Shared small wire messages
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoExtentId {
    #[prost(uint64, tag = "1")]
    cell: u64,
    #[prost(uint64, tag = "2")]
    sequence: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

// ---------------------------------------------------------------------------
// wal (`Slot`)
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoSlot {
    #[prost(uint64, tag = "1")]
    serial: u64,
    #[prost(uint64, optional, tag = "2")]
    start: Option<u64>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

pub(crate) fn encode_slot(
    serial: u64,
    start: Option<u64>,
    unknown: &extent_frame::UnknownFields,
    format: u32,
) -> Result<Vec<u8>, Error> {
    if let Some(u) = unknown.as_list() {
        check_unknown_tags("wal slot", u, &[1, 2])?;
    }
    let proto = ProtoSlot { serial, start, unknown_fields: unknown.to_list() };
    finish_encode("wal slot", format, &proto, MAX_SLOT_PAYLOAD_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_slot(
    payload: &[u8],
) -> Result<(u64, Option<u64>, extent_frame::UnknownFields), Error> {
    let p: ProtoSlot = decode_payload("wal slot", payload, MAX_SLOT_PAYLOAD_BYTES)?;
    check_unknown_tags("wal slot", &p.unknown_fields, &[1, 2])?;
    Ok((p.serial, p.start, extent_frame::UnknownFields::from_list(p.unknown_fields)))
}

// ---------------------------------------------------------------------------
// log (`LogRecord`)
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoLogRecord {
    #[prost(bytes = "vec", tag = "1")]
    contents: Vec<u8>,
    #[prost(uint32, tag = "2")]
    runs_kind: u32,
    #[prost(uint32, repeated, tag = "3")]
    checked_crcs: Vec<u32>,
    #[prost(bytes = "vec", optional, tag = "4")]
    held_bytes: Option<Vec<u8>>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

pub(crate) fn encode_log_record(record: &LogRecord, format: u32) -> Result<Vec<u8>, Error> {
    if let Some(u) = record.unknown.as_list() {
        check_unknown_tags("log record", u, &[1, 2, 3, 4])?;
    }
    let contents = record.contents.encode_proto()?;
    let (runs_kind, checked_crcs, held_bytes) = match &record.runs {
        Runs::Synced => (0u32, Vec::new(), None),
        Runs::Checked(crcs) => (1u32, crcs.clone(), None),
        Runs::Held(Bytes(bytes)) => (2u32, Vec::new(), Some(bytes.clone())),
    };
    let proto = ProtoLogRecord {
        contents,
        runs_kind,
        checked_crcs,
        held_bytes,
        unknown_fields: record.unknown.to_list(),
    };
    finish_encode("log record", format, &proto, MAX_LOG_RECORD_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_log_record(payload: &[u8]) -> Result<LogRecord, Error> {
    let p: ProtoLogRecord = decode_payload("log record", payload, MAX_LOG_RECORD_BYTES)?;
    check_unknown_tags("log record", &p.unknown_fields, &[1, 2, 3, 4])?;
    let contents = Contents::decode_proto(&p.contents)?;
    let runs = match p.runs_kind {
        0 => {
            ensure!(
                p.checked_crcs.is_empty() && p.held_bytes.is_none(),
                "log record: Synced cannot carry checked_crcs or held_bytes"
            );
            Runs::Synced
        }
        1 => {
            ensure!(p.held_bytes.is_none(), "log record: Checked cannot carry held_bytes");
            Runs::Checked(p.checked_crcs)
        }
        2 => {
            ensure!(p.checked_crcs.is_empty(), "log record: Held cannot carry checked_crcs");
            let bytes = p
                .held_bytes
                .ok_or_else(|| anyhow::anyhow!("log record: Held missing held_bytes"))?;
            Runs::Held(Bytes(bytes))
        }
        other => bail!("log record: unknown runs kind {other}"),
    };
    Ok(LogRecord {
        contents,
        runs,
        unknown: extent_frame::UnknownFields::from_list(p.unknown_fields),
    })
}

// ---------------------------------------------------------------------------
// local-punch (`LocalPunchTail`)
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoLocalPunchTail {
    #[prost(uint64, tag = "1")]
    punched_through_commit: u64,
    #[prost(message, repeated, tag = "2")]
    punched_extents: Vec<ProtoExtentId>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

pub(crate) fn encode_local_punch(tail: &LocalPunchTail, format: u32) -> Result<Vec<u8>, Error> {
    if let Some(u) = tail.unknown.as_list() {
        check_unknown_tags("local-punch", u, &[1, 2])?;
    }
    ensure!(
        tail.punched_extents.len() <= MAX_PUNCH_EXTENTS,
        "local-punch: {} extents exceeds {MAX_PUNCH_EXTENTS}",
        tail.punched_extents.len()
    );
    let proto = ProtoLocalPunchTail {
        punched_through_commit: tail.punched_through_commit,
        punched_extents: tail
            .punched_extents
            .iter()
            .map(|id| ProtoExtentId {
                cell: id.cell,
                sequence: id.sequence,
                unknown_fields: prost::UnknownFieldList::new(),
            })
            .collect(),
        unknown_fields: tail.unknown.to_list(),
    };
    finish_encode("local-punch", format, &proto, MAX_LOCAL_PUNCH_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_local_punch(payload: &[u8]) -> Result<LocalPunchTail, Error> {
    let p: ProtoLocalPunchTail = decode_payload("local-punch", payload, MAX_LOCAL_PUNCH_BYTES)?;
    check_unknown_tags("local-punch", &p.unknown_fields, &[1, 2])?;
    ensure!(
        p.punched_extents.len() <= MAX_PUNCH_EXTENTS,
        "local-punch: {} extents exceeds {MAX_PUNCH_EXTENTS}",
        p.punched_extents.len()
    );
    let mut punched_extents = BTreeSet::new();
    for ext in p.punched_extents {
        reject_tuple_unknown("local-punch extent", &ext.unknown_fields)?;
        let id = ExtentId::new(ext.cell, ext.sequence);
        ensure!(punched_extents.insert(id), "local-punch: duplicate extent {id:?}");
    }
    Ok(LocalPunchTail {
        punched_through_commit: p.punched_through_commit,
        punched_extents,
        unknown: extent_frame::UnknownFields::from_list(p.unknown_fields),
    })
}

// ---------------------------------------------------------------------------
// local-checkpoint `Rest`
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoParent {
    #[prost(uint64, tag = "1")]
    cell_tenant: u64,
    #[prost(uint64, tag = "2")]
    cell_id: u64,
    #[prost(uint64, tag = "3")]
    version: u64,
    #[prost(uint64, tag = "4")]
    at: u64,
    #[prost(uint64, tag = "5")]
    epoch: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoPunchRun {
    #[prost(uint64, tag = "1")]
    segment: u64,
    #[prost(uint64, tag = "2")]
    offset: u64,
    #[prost(uint64, tag = "3")]
    len: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoLocalCheckpointRest {
    #[prost(message, optional, tag = "1")]
    parent: Option<ProtoParent>,
    #[prost(message, repeated, tag = "2")]
    freed: Vec<ProtoExtentId>,
    #[prost(bytes = "vec", optional, tag = "3")]
    root: Option<Vec<u8>>,
    #[prost(uint64, tag = "4")]
    next_sequence: u64,
    #[prost(uint64, optional, tag = "5")]
    last_commit: Option<u64>,
    /// Packed delta-encoded spent runs: `[start_0, len_0, gap_1, len_1, ...]`.
    #[prost(uint64, repeated, tag = "6")]
    spent_deltas: Vec<u64>,
    #[prost(uint64, optional, tag = "7")]
    capacity: Option<u64>,
    #[prost(message, repeated, tag = "8")]
    punch: Vec<ProtoPunchRun>,
    #[prost(uint64, optional, tag = "9")]
    through: Option<u64>,
    #[prost(bytes = "vec", tag = "10")]
    keys: Vec<u8>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

const REST_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
const PARENT_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4, 5];

pub(crate) struct DecodedRest {
    pub parent: Option<crate::Parent>,
    pub freed: Vec<ExtentId>,
    pub root: Option<Vec<u8>>,
    pub next_sequence: u64,
    pub last_commit: Option<u64>,
    pub spent: Spent,
    pub capacity: Option<u64>,
    pub punch: Vec<(u64, u64, u64)>,
    pub through: Option<u64>,
    pub keys: Vec<u8>,
    pub unknown: prost::UnknownFieldList,
    pub parent_unknown: prost::UnknownFieldList,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_local_checkpoint_rest(
    parent: Option<crate::Parent>,
    freed: &[ExtentId],
    root: Option<&[u8]>,
    next_sequence: u64,
    last_commit: Option<u64>,
    spent: &Spent,
    capacity: Option<u64>,
    punch: &[(u64, u64, u64)],
    through: Option<u64>,
    keys: &[u8],
    unknown: &prost::UnknownFieldList,
    parent_unknown: &prost::UnknownFieldList,
    format: u32,
) -> Result<Vec<u8>, Error> {
    check_unknown_tags("local checkpoint rest", unknown, REST_KNOWN_TAGS)?;
    check_unknown_tags("local checkpoint parent", parent_unknown, PARENT_KNOWN_TAGS)?;
    ensure!(
        parent.is_some() || parent_unknown.is_empty(),
        "local checkpoint rest: parent_unknown requires parent"
    );
    let run_count = spent.len();
    ensure!(
        run_count <= MAX_SPENT_RUNS,
        "local checkpoint rest: {run_count} spent runs exceeds {MAX_SPENT_RUNS}"
    );
    let mut spent_deltas = Vec::with_capacity(run_count.saturating_mul(2));
    let mut prev_end = 0u64;
    for (idx, (start, end)) in spent.runs().enumerate() {
        let gap = if idx == 0 { start } else { start.saturating_sub(prev_end) };
        let len = end.saturating_sub(start);
        spent_deltas.push(gap);
        spent_deltas.push(len);
        prev_end = end;
    }
    let proto = ProtoLocalCheckpointRest {
        parent: parent.map(|p| ProtoParent {
            cell_tenant: p.cell.tenant,
            cell_id: p.cell.id,
            version: p.version,
            at: p.at,
            epoch: p.epoch,
            unknown_fields: parent_unknown.clone(),
        }),
        freed: freed
            .iter()
            .map(|id| ProtoExtentId {
                cell: id.cell,
                sequence: id.sequence,
                unknown_fields: prost::UnknownFieldList::new(),
            })
            .collect(),
        root: root.map(ToOwned::to_owned),
        next_sequence,
        last_commit,
        spent_deltas,
        capacity,
        punch: punch
            .iter()
            .map(|&(segment, offset, len)| ProtoPunchRun {
                segment,
                offset,
                len,
                unknown_fields: prost::UnknownFieldList::new(),
            })
            .collect(),
        through,
        keys: keys.to_vec(),
        unknown_fields: unknown.clone(),
    };
    finish_encode("local checkpoint rest", format, &proto, MAX_REST_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_local_checkpoint_rest(payload: &[u8]) -> Result<DecodedRest, Error> {
    let p: ProtoLocalCheckpointRest =
        decode_payload("local checkpoint rest", payload, MAX_REST_BYTES)?;
    check_unknown_tags("local checkpoint rest", &p.unknown_fields, REST_KNOWN_TAGS)?;
    let (parent, parent_unknown) = match p.parent {
        Some(pr) => {
            check_unknown_tags("local checkpoint parent", &pr.unknown_fields, PARENT_KNOWN_TAGS)?;
            (
                Some(crate::Parent {
                    cell: CellId { tenant: pr.cell_tenant, id: pr.cell_id },
                    version: pr.version,
                    at: pr.at,
                    epoch: pr.epoch,
                }),
                pr.unknown_fields,
            )
        }
        None => (None, prost::UnknownFieldList::new()),
    };
    ensure!(
        p.spent_deltas.len().checked_rem(2) == Some(0),
        "local checkpoint rest: odd spent_deltas length"
    );
    let run_count = p.spent_deltas.len().checked_div(2).unwrap_or(0);
    ensure!(
        run_count <= MAX_SPENT_RUNS,
        "local checkpoint rest: {run_count} spent runs exceeds {MAX_SPENT_RUNS}"
    );
    let mut spent = Spent::default();
    let mut prev_end = 0u64;
    let mut it = p.spent_deltas.into_iter();
    let mut first = true;
    while let Some(gap) = it.next() {
        let Some(len) = it.next() else {
            bail!("local checkpoint rest: odd spent_deltas length");
        };
        let start = if first {
            first = false;
            gap
        } else {
            ensure!(gap > 0, "local checkpoint rest: non-increasing spent run gap");
            prev_end
                .checked_add(gap)
                .ok_or_else(|| anyhow::anyhow!("local checkpoint rest: spent run start overflow"))?
        };
        ensure!(len > 0, "local checkpoint rest: empty spent run");
        let end = start
            .checked_add(len)
            .ok_or_else(|| anyhow::anyhow!("local checkpoint rest: spent run end overflow"))?;
        spent.insert_run(start, end);
        prev_end = end;
    }
    let mut freed = Vec::with_capacity(p.freed.len());
    for id in p.freed {
        reject_tuple_unknown("local checkpoint freed extent", &id.unknown_fields)?;
        freed.push(ExtentId::new(id.cell, id.sequence));
    }
    let mut punch = Vec::with_capacity(p.punch.len());
    for r in p.punch {
        reject_tuple_unknown("local checkpoint punch run", &r.unknown_fields)?;
        punch.push((r.segment, r.offset, r.len));
    }
    Ok(DecodedRest {
        parent,
        freed,
        root: p.root,
        next_sequence: p.next_sequence,
        last_commit: p.last_commit,
        spent,
        capacity: p.capacity,
        punch,
        through: p.through,
        keys: p.keys,
        unknown: p.unknown_fields,
        parent_unknown,
    })
}

// ---------------------------------------------------------------------------
// ephemeral-keys (`EphemeralKeys`)
// ---------------------------------------------------------------------------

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
struct ProtoEphemeralKeys {
    #[prost(uint64, tag = "1")]
    owner: u64,
    #[prost(message, optional, tag = "2")]
    kek: Option<ProtoKek>,
    #[prost(message, repeated, tag = "3")]
    deks: Vec<ProtoDek>,
    #[prost(message, repeated, tag = "4")]
    inherited: Vec<ProtoInheritedDek>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

pub(crate) struct DecodedEphemeralKeys {
    pub owner: u64,
    pub kek: Option<Kek>,
    pub deks: Vec<Dek>,
    pub inherited: Vec<InheritedDek>,
    pub unknown: extent_frame::UnknownFields,
}

fn validate_ephemeral_keys(
    kek: Option<&Kek>,
    deks: &[Dek],
    inherited: &[InheritedDek],
    unknown: &extent_frame::UnknownFields,
) -> Result<(), Error> {
    if let Some(u) = unknown.as_list() {
        check_unknown_tags("ephemeral keys", u, &[1, 2, 3, 4])?;
    }
    if let Some(k) = kek
        && let Some(u) = k.unknown.as_list()
    {
        check_unknown_tags("ephemeral keys kek", u, &[1, 2])?;
    }
    ensure!(deks.len() <= MAX_DEKS, "ephemeral keys: {} DEKs exceeds {MAX_DEKS}", deks.len());
    let mut dek_gens = HashSet::with_capacity(deks.len());
    for d in deks {
        if let Some(u) = d.unknown.as_list() {
            check_unknown_tags("ephemeral keys dek", u, &[1, 2, 3])?;
        }
        ensure!(
            dek_gens.insert(d.generation),
            "ephemeral keys: duplicate DEK gen {}",
            d.generation
        );
    }
    ensure!(
        inherited.len() <= MAX_INHERITED,
        "ephemeral keys: {} inherited DEKs exceeds {MAX_INHERITED}",
        inherited.len()
    );
    let mut inh_keys = HashSet::with_capacity(inherited.len());
    for inh in inherited {
        if let Some(u) = inh.unknown.as_list() {
            check_unknown_tags("ephemeral keys inherited", u, &[1, 2, 3])?;
        }
        if let Some(u) = inh.dek.unknown.as_list() {
            check_unknown_tags("ephemeral keys inherited dek", u, &[1, 2, 3])?;
        }
        ensure!(
            inh_keys.insert((inh.cell, inh.dek.generation)),
            "ephemeral keys: duplicate inherited DEK ({}, gen {})",
            inh.cell,
            inh.dek.generation
        );
    }
    Ok(())
}

pub(crate) fn encode_ephemeral_keys(
    owner: u64,
    kek: Option<&Kek>,
    deks: &[Dek],
    inherited: &[InheritedDek],
    unknown: &extent_frame::UnknownFields,
    format: u32,
) -> Result<Vec<u8>, Error> {
    validate_ephemeral_keys(kek, deks, inherited, unknown)?;
    let proto = ProtoEphemeralKeys {
        owner,
        kek: kek.map(|k| ProtoKek {
            generation: k.generation,
            wrapped: k.wrapped.0.clone(),
            unknown_fields: k.unknown.to_list(),
        }),
        deks: deks
            .iter()
            .map(|d| ProtoDek {
                generation: d.generation,
                kek: d.kek,
                wrapped: d.wrapped.0.clone(),
                unknown_fields: d.unknown.to_list(),
            })
            .collect(),
        inherited: inherited
            .iter()
            .map(|inh| ProtoInheritedDek {
                cell_tenant: inh.cell.tenant,
                cell_id: inh.cell.id,
                dek: Some(ProtoDek {
                    generation: inh.dek.generation,
                    kek: inh.dek.kek,
                    wrapped: inh.dek.wrapped.0.clone(),
                    unknown_fields: inh.dek.unknown.to_list(),
                }),
                unknown_fields: inh.unknown.to_list(),
            })
            .collect(),
        unknown_fields: unknown.to_list(),
    };
    finish_encode("ephemeral keys", format, &proto, MAX_KEYS_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_ephemeral_keys(payload: &[u8]) -> Result<DecodedEphemeralKeys, Error> {
    let p: ProtoEphemeralKeys = decode_payload("ephemeral keys", payload, MAX_KEYS_BYTES)?;
    let kek = p.kek.map(|k| Kek {
        generation: k.generation,
        wrapped: Wrapped(k.wrapped),
        unknown: extent_frame::UnknownFields::from_list(k.unknown_fields),
    });
    let deks: Vec<Dek> = p
        .deks
        .into_iter()
        .map(|d| Dek {
            generation: d.generation,
            kek: d.kek,
            wrapped: Wrapped(d.wrapped),
            unknown: extent_frame::UnknownFields::from_list(d.unknown_fields),
        })
        .collect();
    let mut inherited = Vec::with_capacity(p.inherited.len());
    for inh in p.inherited {
        let dek =
            inh.dek.ok_or_else(|| anyhow::anyhow!("ephemeral keys: missing inherited DEK"))?;
        inherited.push(InheritedDek {
            cell: CellId { tenant: inh.cell_tenant, id: inh.cell_id },
            dek: Dek {
                generation: dek.generation,
                kek: dek.kek,
                wrapped: Wrapped(dek.wrapped),
                unknown: extent_frame::UnknownFields::from_list(dek.unknown_fields),
            },
            unknown: extent_frame::UnknownFields::from_list(inh.unknown_fields),
        });
    }
    let unknown = extent_frame::UnknownFields::from_list(p.unknown_fields);
    validate_ephemeral_keys(kek.as_ref(), &deks, &inherited, &unknown)?;
    Ok(DecodedEphemeralKeys { owner: p.owner, kek, deks, inherited, unknown })
}
