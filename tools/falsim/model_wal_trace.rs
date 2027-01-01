// Copyright 2027 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Real-VM Peer WAL trace collector, normalizer, and independent Stateright validator for
//! `//tools/falsim:model_exploration`.
//!
//! Guest `cladefsd` processes built with `--config=falsim*` stream `PeerWalTraceEnvelope` JSON
//! lines from `bucket_cell::spec_trace` to the driver VM when `CLADEFS_PEER_WAL_TRACE_ADDR` is
//! set. This module collects, orders, normalizes, and validates those real post-state traces
//! against `spec_models::peer_wal_trace::validate_peer_wal_trace`, mirroring
//! `crates/cladefs/tests/madsim/wal_trace.rs`.

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::Value;
use spec_models::peer_wal::{Action, PeerRef, Rules as ModelRules, State};
use spec_models::peer_wal_trace::{
    PEER_WAL_CORE_ACTIONS, PeerWalTraceAdapter, PeerWalTraceEvent, validate_peer_wal_trace,
};
use spec_models::trace::{AttemptFailure, TraceCoverage, TraceMismatch, TraceReport};
use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};
use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const TRACE_COLLECTOR_PORT: u16 = 9199;
pub const TRACE_COLLECTOR_ADDR: &str = "10.0.0.10:9199";
const MAX_COLLECTOR_CONNS: usize = 64;
const MAX_COLLECTOR_EVENTS: usize = 16_384;
const MAX_ENVELOPE_LINE_BYTES: usize = 65_536;
const MAX_CAUSAL_EDGES: usize = 200_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum RawWalId {
    Boot(u64),
    LegacyUuid([u8; 16]),
}

impl RawWalId {
    pub fn display_cli(&self) -> String {
        match *self {
            Self::Boot(id) => base32_id::Short(id).to_string(),
            Self::LegacyUuid(b) => format!(
                "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                b[0],
                b[1],
                b[2],
                b[3],
                b[4],
                b[5],
                b[6],
                b[7],
                b[8],
                b[9],
                b[10],
                b[11],
                b[12],
                b[13],
                b[14],
                b[15]
            ),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RawPeerSnap {
    pub epoch: u64,
    pub incarnation: RawWalId,
    pub addr: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RawPeerWalEvent {
    pub cell: Option<(u64, u64)>,
    pub host: u64,
    pub kind: RawPeerWalEventKind,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RawPeerWalEventKind {
    RegisterHost {
        incarnation: RawWalId,
    },
    Take {
        head_epoch: u64,
        head_peer: Option<RawPeerSnap>,
        as_orphan_drain: bool,
        forced_lost: bool,
    },
    FenceAndRead {
        backup_host: u64,
        backup_inc: RawWalId,
        writer_epoch: u64,
        promised_epoch: u64,
        replica_end: u64,
    },
    UploadToS3 {
        writer_epoch: u64,
        cold: u64,
    },
    FinishRecovery {
        writer_epoch: u64,
        old_peer: RawPeerSnap,
        orphan_drain: bool,
        cold: u64,
        head_peer: Option<RawPeerSnap>,
    },
    StartAttach {
        writer_epoch: u64,
        target: RawPeerSnap,
        base_commit: u64,
    },
    IssueAttachCas {
        writer_epoch: u64,
        target: RawPeerSnap,
    },
    LandAttachCas {
        writer_epoch: u64,
        peer: RawPeerSnap,
    },
    LocalCommit {
        writer_epoch: u64,
        seq: u64,
        mid_segment: bool,
    },
    PeerAppend {
        backup_host: u64,
        backup_inc: RawWalId,
        writer_epoch: u64,
        seq: u64,
        replica_end: u64,
    },
    FailHandoffNewAppend {
        writer_epoch: u64,
        seq: u64,
        need_cold: u64,
    },
    AckViaPeer {
        writer_epoch: u64,
        seq: u64,
        max_peer_acked: u64,
        acked: u64,
    },
    AckViaS3 {
        writer_epoch: u64,
        seq: u64,
        cold: u64,
        acked: u64,
    },
    StartBackupDrain {
        backup_host: u64,
        backup_inc: RawWalId,
    },
    StartHandoff {
        writer_epoch: u64,
        old_peer: RawPeerSnap,
        new_peer: RawPeerSnap,
        watermark: u64,
        need_cold: u64,
    },
    IssueHandoffCas {
        writer_epoch: u64,
        old_peer: RawPeerSnap,
        new_peer: RawPeerSnap,
        cold: u64,
        need_cold: u64,
    },
    LandHandoffCas {
        writer_epoch: u64,
        old_peer: RawPeerSnap,
        new_peer: RawPeerSnap,
    },
    DetectBackupFailed {
        writer_epoch: u64,
        old_peer: RawPeerSnap,
        max_peer_acked: u64,
    },
    FinishFailover {
        writer_epoch: u64,
        old_peer: RawPeerSnap,
        cold: u64,
        head_peer: Option<RawPeerSnap>,
    },
    StartDetach {
        writer_epoch: u64,
        committed: u64,
        max_peer_acked: u64,
    },
    FinishDetach {
        writer_epoch: u64,
        cold: u64,
        head_peer: Option<RawPeerSnap>,
    },
    SendDropReplica {
        backup_inc: RawWalId,
        writer_epoch: u64,
        drop_id: u64,
    },
    DropReplica {
        backup_host: u64,
        backup_inc: RawWalId,
        writer_epoch: u64,
        is_sweep: bool,
        drop_id: Option<u64>,
    },
    CrashHost {
        crashed_host: u64,
    },
    DeclarePeerLoss {
        backup_inc: RawWalId,
    },
}

#[derive(Clone, Debug)]
struct RawEnvelope {
    proc_id: u64,
    ts_ns: u64,
    seq: u64,
    dropped: u64,
    arrival: u64,
    event: RawPeerWalEvent,
}

fn req_u64(v: &Value, key: &str) -> Result<u64> {
    v.get(key).and_then(Value::as_u64).with_context(|| format!("missing u64 field {key:?} in {v}"))
}

fn req_bool(v: &Value, key: &str) -> Result<bool> {
    v.get(key)
        .and_then(Value::as_bool)
        .with_context(|| format!("missing bool field {key:?} in {v}"))
}

fn parse_wal_id(v: &Value) -> Result<RawWalId> {
    if let Some(id) = v.get("Boot").and_then(Value::as_u64) {
        return Ok(RawWalId::Boot(id));
    }
    if let Some(arr) = v.get("LegacyUuid").and_then(Value::as_array) {
        ensure!(arr.len() == 16, "LegacyUuid expected 16 bytes, got {}", arr.len());
        let mut bytes = [0u8; 16];
        for (i, item) in arr.iter().enumerate() {
            bytes[i] = u8::try_from(item.as_u64().context("LegacyUuid byte not u64")?)?;
        }
        return Ok(RawWalId::LegacyUuid(bytes));
    }
    bail!("invalid WalId JSON: {v}")
}

fn parse_peer_snap(v: &Value) -> Result<RawPeerSnap> {
    let epoch = req_u64(v, "epoch")?;
    let inc_val = v.get("incarnation").context("PeerSnap missing incarnation")?;
    let incarnation = parse_wal_id(inc_val)?;
    let addr = v.get("addr").and_then(Value::as_str).context("PeerSnap missing addr")?.to_owned();
    Ok(RawPeerSnap { epoch, incarnation, addr })
}

fn parse_opt_peer_snap(v: &Value, key: &str) -> Result<Option<RawPeerSnap>> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(obj) => Ok(Some(parse_peer_snap(obj)?)),
    }
}

fn parse_event_kind(v: &Value) -> Result<RawPeerWalEventKind> {
    let obj = v.as_object().context("PeerWalEventKind must be JSON object")?;
    let (tag, body) = obj.iter().next().context("empty PeerWalEventKind object")?;
    Ok(match tag.as_str() {
        "RegisterHost" => RawPeerWalEventKind::RegisterHost {
            incarnation: parse_wal_id(
                body.get("incarnation").context("RegisterHost missing incarnation")?,
            )?,
        },
        "Take" => RawPeerWalEventKind::Take {
            head_epoch: req_u64(body, "head_epoch")?,
            head_peer: parse_opt_peer_snap(body, "head_peer")?,
            as_orphan_drain: req_bool(body, "as_orphan_drain")?,
            forced_lost: req_bool(body, "forced_lost")?,
        },
        "FenceAndRead" => RawPeerWalEventKind::FenceAndRead {
            backup_host: req_u64(body, "backup_host")?,
            backup_inc: parse_wal_id(
                body.get("backup_inc").context("FenceAndRead missing backup_inc")?,
            )?,
            writer_epoch: req_u64(body, "writer_epoch")?,
            promised_epoch: req_u64(body, "promised_epoch")?,
            replica_end: req_u64(body, "replica_end")?,
        },
        "UploadToS3" => RawPeerWalEventKind::UploadToS3 {
            writer_epoch: req_u64(body, "writer_epoch")?,
            cold: req_u64(body, "cold")?,
        },
        "FinishRecovery" => RawPeerWalEventKind::FinishRecovery {
            writer_epoch: req_u64(body, "writer_epoch")?,
            old_peer: parse_peer_snap(
                body.get("old_peer").context("FinishRecovery missing old_peer")?,
            )?,
            orphan_drain: req_bool(body, "orphan_drain")?,
            cold: req_u64(body, "cold")?,
            head_peer: parse_opt_peer_snap(body, "head_peer")?,
        },
        "StartAttach" => RawPeerWalEventKind::StartAttach {
            writer_epoch: req_u64(body, "writer_epoch")?,
            target: parse_peer_snap(body.get("target").context("StartAttach missing target")?)?,
            base_commit: req_u64(body, "base_commit")?,
        },
        "IssueAttachCas" => RawPeerWalEventKind::IssueAttachCas {
            writer_epoch: req_u64(body, "writer_epoch")?,
            target: parse_peer_snap(body.get("target").context("IssueAttachCas missing target")?)?,
        },
        "LandAttachCas" => RawPeerWalEventKind::LandAttachCas {
            writer_epoch: req_u64(body, "writer_epoch")?,
            peer: parse_peer_snap(body.get("peer").context("LandAttachCas missing peer")?)?,
        },
        "LocalCommit" => RawPeerWalEventKind::LocalCommit {
            writer_epoch: req_u64(body, "writer_epoch")?,
            seq: req_u64(body, "seq")?,
            mid_segment: req_bool(body, "mid_segment")?,
        },
        "PeerAppend" => RawPeerWalEventKind::PeerAppend {
            backup_host: req_u64(body, "backup_host")?,
            backup_inc: parse_wal_id(
                body.get("backup_inc").context("PeerAppend missing backup_inc")?,
            )?,
            writer_epoch: req_u64(body, "writer_epoch")?,
            seq: req_u64(body, "seq")?,
            replica_end: req_u64(body, "replica_end")?,
        },
        "FailHandoffNewAppend" => RawPeerWalEventKind::FailHandoffNewAppend {
            writer_epoch: req_u64(body, "writer_epoch")?,
            seq: req_u64(body, "seq")?,
            need_cold: req_u64(body, "need_cold")?,
        },
        "AckViaPeer" => RawPeerWalEventKind::AckViaPeer {
            writer_epoch: req_u64(body, "writer_epoch")?,
            seq: req_u64(body, "seq")?,
            max_peer_acked: req_u64(body, "max_peer_acked")?,
            acked: req_u64(body, "acked")?,
        },
        "AckViaS3" => RawPeerWalEventKind::AckViaS3 {
            writer_epoch: req_u64(body, "writer_epoch")?,
            seq: req_u64(body, "seq")?,
            cold: req_u64(body, "cold")?,
            acked: req_u64(body, "acked")?,
        },
        "StartBackupDrain" => RawPeerWalEventKind::StartBackupDrain {
            backup_host: req_u64(body, "backup_host")?,
            backup_inc: parse_wal_id(
                body.get("backup_inc").context("StartBackupDrain missing backup_inc")?,
            )?,
        },
        "StartHandoff" => RawPeerWalEventKind::StartHandoff {
            writer_epoch: req_u64(body, "writer_epoch")?,
            old_peer: parse_peer_snap(
                body.get("old_peer").context("StartHandoff missing old_peer")?,
            )?,
            new_peer: parse_peer_snap(
                body.get("new_peer").context("StartHandoff missing new_peer")?,
            )?,
            watermark: req_u64(body, "watermark")?,
            need_cold: req_u64(body, "need_cold")?,
        },
        "IssueHandoffCas" => RawPeerWalEventKind::IssueHandoffCas {
            writer_epoch: req_u64(body, "writer_epoch")?,
            old_peer: parse_peer_snap(
                body.get("old_peer").context("IssueHandoffCas missing old_peer")?,
            )?,
            new_peer: parse_peer_snap(
                body.get("new_peer").context("IssueHandoffCas missing new_peer")?,
            )?,
            cold: req_u64(body, "cold")?,
            need_cold: req_u64(body, "need_cold")?,
        },
        "LandHandoffCas" => RawPeerWalEventKind::LandHandoffCas {
            writer_epoch: req_u64(body, "writer_epoch")?,
            old_peer: parse_peer_snap(
                body.get("old_peer").context("LandHandoffCas missing old_peer")?,
            )?,
            new_peer: parse_peer_snap(
                body.get("new_peer").context("LandHandoffCas missing new_peer")?,
            )?,
        },
        "DetectBackupFailed" => RawPeerWalEventKind::DetectBackupFailed {
            writer_epoch: req_u64(body, "writer_epoch")?,
            old_peer: parse_peer_snap(
                body.get("old_peer").context("DetectBackupFailed missing old_peer")?,
            )?,
            max_peer_acked: req_u64(body, "max_peer_acked")?,
        },
        "FinishFailover" => RawPeerWalEventKind::FinishFailover {
            writer_epoch: req_u64(body, "writer_epoch")?,
            old_peer: parse_peer_snap(
                body.get("old_peer").context("FinishFailover missing old_peer")?,
            )?,
            cold: req_u64(body, "cold")?,
            head_peer: parse_opt_peer_snap(body, "head_peer")?,
        },
        "StartDetach" => RawPeerWalEventKind::StartDetach {
            writer_epoch: req_u64(body, "writer_epoch")?,
            committed: req_u64(body, "committed")?,
            max_peer_acked: req_u64(body, "max_peer_acked")?,
        },
        "FinishDetach" => RawPeerWalEventKind::FinishDetach {
            writer_epoch: req_u64(body, "writer_epoch")?,
            cold: req_u64(body, "cold")?,
            head_peer: parse_opt_peer_snap(body, "head_peer")?,
        },
        "SendDropReplica" => RawPeerWalEventKind::SendDropReplica {
            backup_inc: parse_wal_id(
                body.get("backup_inc").context("SendDropReplica missing backup_inc")?,
            )?,
            writer_epoch: req_u64(body, "writer_epoch")?,
            drop_id: req_u64(body, "drop_id")?,
        },
        "DropReplica" => RawPeerWalEventKind::DropReplica {
            backup_host: req_u64(body, "backup_host")?,
            backup_inc: parse_wal_id(
                body.get("backup_inc").context("DropReplica missing backup_inc")?,
            )?,
            writer_epoch: req_u64(body, "writer_epoch")?,
            is_sweep: req_bool(body, "is_sweep")?,
            drop_id: match body.get("drop_id") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    Some(v.as_u64().with_context(|| format!("DropReplica drop_id not u64: {v}"))?)
                }
            },
        },
        "CrashHost" => {
            RawPeerWalEventKind::CrashHost { crashed_host: req_u64(body, "crashed_host")? }
        }
        "DeclarePeerLoss" => RawPeerWalEventKind::DeclarePeerLoss {
            backup_inc: parse_wal_id(
                body.get("backup_inc").context("DeclarePeerLoss missing backup_inc")?,
            )?,
        },
        other => bail!("unknown PeerWalEventKind variant {other:?}"),
    })
}

fn parse_envelope(line: &str, arrival: u64) -> Result<RawEnvelope> {
    let val: Value = serde_json::from_str(line.trim())?;
    let proc_id = req_u64(&val, "proc_id")?;
    let ts_ns = req_u64(&val, "ts_ns")?;
    let seq = req_u64(&val, "seq")?;
    let dropped = req_u64(&val, "dropped")?;
    let ev = val.get("event").context("envelope missing event")?;
    let cell = match ev.get("cell") {
        None | Some(Value::Null) => None,
        Some(obj) => Some((req_u64(obj, "tenant")?, req_u64(obj, "id")?)),
    };
    let host = req_u64(ev, "host")?;
    let kind = parse_event_kind(ev.get("kind").context("event missing kind")?)?;
    Ok(RawEnvelope {
        proc_id,
        ts_ns,
        seq,
        dropped,
        arrival,
        event: RawPeerWalEvent { cell, host, kind },
    })
}

fn now_wall_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

struct CollectorShared {
    events: Mutex<Vec<RawEnvelope>>,
    arrival_seq: AtomicU64,
    parse_errors: AtomicU64,
    first_parse_error: Mutex<Option<String>>,
    overflowed: AtomicBool,
    active_conns: AtomicUsize,
    stop: AtomicBool,
}

impl CollectorShared {
    fn note_parse_error(&self, msg: String) {
        let mut first =
            self.first_parse_error.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if first.is_none() {
            *first = Some(msg);
        }
        drop(first);
        self.parse_errors.fetch_add(1, Ordering::Release);
    }
}

struct ConnGuard(Arc<CollectorShared>);
impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.active_conns.fetch_sub(1, Ordering::AcqRel);
    }
}

/// TCP trace collector running inside the `driver` VM on `0.0.0.0:9199`.
pub struct PeerWalTraceCollector {
    shared: Arc<CollectorShared>,
}

impl PeerWalTraceCollector {
    pub fn start() -> Result<Self> {
        let listener = TcpListener::bind(("0.0.0.0", TRACE_COLLECTOR_PORT)).with_context(|| {
            format!("binding Peer WAL trace collector on {TRACE_COLLECTOR_PORT}")
        })?;
        listener.set_nonblocking(true)?;
        let shared = Arc::new(CollectorShared {
            events: Mutex::new(Vec::new()),
            arrival_seq: AtomicU64::new(1),
            parse_errors: AtomicU64::new(0),
            first_parse_error: Mutex::new(None),
            overflowed: AtomicBool::new(false),
            active_conns: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
        });

        let bg = Arc::clone(&shared);
        std::thread::spawn(move || {
            while !bg.stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let prev = bg.active_conns.fetch_add(1, Ordering::AcqRel);
                        if prev >= MAX_COLLECTOR_CONNS {
                            bg.active_conns.fetch_sub(1, Ordering::AcqRel);
                            bg.overflowed.store(true, Ordering::Release);
                            drop(stream);
                            continue;
                        }
                        let conn_shared = Arc::clone(&bg);
                        std::thread::spawn(move || handle_trace_conn(stream, conn_shared));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self { shared })
    }

    pub fn mark(&self) -> usize {
        self.shared.events.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len()
    }

    pub fn record_host_boot(&self, host: u8, boot_id: u64) {
        if boot_id == 0 {
            return;
        }
        let arrival = self.shared.arrival_seq.fetch_add(1, Ordering::Relaxed);
        let mut guard =
            self.shared.events.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let max_ts = guard.iter().map(|e| e.ts_ns).max().unwrap_or(0);
        let env = RawEnvelope {
            proc_id: 0,
            ts_ns: now_wall_ns().max(max_ts.saturating_add(1)),
            seq: u64::MAX,
            dropped: 0,
            arrival,
            event: RawPeerWalEvent {
                cell: None,
                host: u64::from(host),
                kind: RawPeerWalEventKind::RegisterHost { incarnation: RawWalId::Boot(boot_id) },
            },
        };
        guard.push(env);
    }

    pub fn record_crash_host(&self, host: u8) {
        // Let any in-flight TCP trace packets from the dying host arrive before stamping CrashHost.
        std::thread::sleep(Duration::from_millis(30));
        let arrival = self.shared.arrival_seq.fetch_add(1, Ordering::Relaxed);
        let mut guard =
            self.shared.events.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let max_ts = guard.iter().map(|e| e.ts_ns).max().unwrap_or(0);
        let env = RawEnvelope {
            proc_id: 0,
            ts_ns: now_wall_ns().max(max_ts.saturating_add(1)),
            seq: u64::MAX,
            dropped: 0,
            arrival,
            event: RawPeerWalEvent {
                cell: None,
                host: u64::from(host),
                kind: RawPeerWalEventKind::CrashHost { crashed_host: u64::from(host) },
            },
        };
        guard.push(env);
    }

    pub fn snapshot_since(
        &self,
        start_idx: usize,
        seed_boots: &[(u8, u64)],
    ) -> Result<Vec<RawPeerWalEvent>> {
        // Wait until active daemon trace streams go quiet (no new envelopes for 50ms, up to 2s)
        // and fail hard if events are still arriving at the deadline rather than validating a
        // truncated mid-stream snapshot.
        let settle_deadline = Instant::now() + Duration::from_secs(2);
        let mut last_len =
            self.shared.events.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len();
        let mut quiet_since = Instant::now();
        let mut settled = false;
        while Instant::now() < settle_deadline {
            std::thread::sleep(Duration::from_millis(15));
            let cur_len =
                self.shared.events.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len();
            if cur_len != last_len {
                last_len = cur_len;
                quiet_since = Instant::now();
            } else if quiet_since.elapsed() >= Duration::from_millis(50) {
                settled = true;
                break;
            }
        }
        ensure!(
            settled,
            "Peer WAL trace stream did not quiesce within 2s before snapshot (len={last_len})"
        );
        let parse_errs = self.shared.parse_errors.load(Ordering::Acquire);
        if parse_errs > 0 {
            let sample = self
                .shared
                .first_parse_error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
                .unwrap_or_default();
            bail!("Peer WAL trace collector observed {parse_errs} parse/frame error(s): {sample}");
        }
        ensure!(
            !self.shared.overflowed.load(Ordering::Acquire),
            "Peer WAL trace collector overflowed (event or connection limit exceeded)"
        );
        let (prefix_max_by_proc, prefix_drops, slice): (
            HashMap<u64, u64>,
            PrefixDropState,
            Vec<RawEnvelope>,
        ) = {
            let guard =
                self.shared.events.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let split = start_idx.min(guard.len());
            let mut prefix_max: HashMap<u64, u64> = HashMap::new();
            for env in guard.get(..split).unwrap_or(&[]) {
                if env.proc_id > 0 {
                    let entry = prefix_max.entry(env.proc_id).or_insert(0);
                    *entry = (*entry).max(env.seq);
                }
            }
            let prefix_drops = PrefixDropState::scan(guard.get(..split).unwrap_or(&[]))?;
            (prefix_max, prefix_drops, guard.get(split..).unwrap_or(&[]).to_vec())
        };
        check_envelope_completeness(&slice, &prefix_max_by_proc)?;
        let ordered = causal_sort_envelopes(slice, &prefix_drops)?;
        let mut out = Vec::with_capacity(seed_boots.len() + ordered.len());
        for &(host, boot_id) in seed_boots {
            if boot_id != 0 {
                out.push(RawPeerWalEvent {
                    cell: None,
                    host: u64::from(host),
                    kind: RawPeerWalEventKind::RegisterHost {
                        incarnation: RawWalId::Boot(boot_id),
                    },
                });
            }
        }
        out.extend(ordered.into_iter().map(|e| e.event));
        Ok(out)
    }

    pub fn wait_for<F>(&self, start_idx: usize, timeout: Duration, pred: F) -> bool
    where
        F: Fn(&RawPeerWalEvent) -> bool,
    {
        self.wait_for_matching(start_idx, timeout, |ev| pred(ev).then_some(())).is_some()
    }

    pub fn wait_for_matching<F, T>(
        &self,
        start_idx: usize,
        timeout: Duration,
        extract: F,
    ) -> Option<T>
    where
        F: Fn(&RawPeerWalEvent) -> Option<T>,
    {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            {
                let guard =
                    self.shared.events.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(found) =
                    guard.get(start_idx..).unwrap_or(&[]).iter().find_map(|e| extract(&e.event))
                {
                    return Some(found);
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        None
    }
}

impl Drop for PeerWalTraceCollector {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
    }
}

fn handle_trace_conn(mut stream: TcpStream, shared: Arc<CollectorShared>) {
    let _guard = ConnGuard(Arc::clone(&shared));
    // Short read timeout so reader threads check `stop` promptly and never leak on shutdown.
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let mut pending: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut idle_ticks = 0u32;
    while !shared.stop.load(Ordering::Acquire) {
        match stream.read(&mut chunk) {
            Ok(0) => {
                if !pending.is_empty() {
                    shared.note_parse_error(format!(
                        "truncated trailing frame ({} bytes without newline)",
                        pending.len()
                    ));
                }
                break;
            }
            Ok(n) => {
                idle_ticks = 0;
                pending.extend_from_slice(&chunk[..n]);
                while let Some(nl) = pending.iter().position(|&b| b == b'\n') {
                    let frame: Vec<u8> = pending.drain(..=nl).collect();
                    let line = match std::str::from_utf8(&frame) {
                        Ok(s) => s,
                        Err(err) => {
                            shared.note_parse_error(format!("non-UTF-8 trace frame: {err}"));
                            continue;
                        }
                    };
                    let arrival = shared.arrival_seq.fetch_add(1, Ordering::Relaxed);
                    match parse_envelope(line, arrival) {
                        Ok(env) => {
                            let mut guard = shared
                                .events
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if guard.len() >= MAX_COLLECTOR_EVENTS {
                                shared.overflowed.store(true, Ordering::Release);
                            } else {
                                guard.push(env);
                            }
                        }
                        Err(err) => {
                            shared.note_parse_error(format!("parse_envelope failed: {err}"));
                        }
                    }
                }
                if pending.len() > MAX_ENVELOPE_LINE_BYTES {
                    shared.note_parse_error(format!(
                        "trace frame exceeded {MAX_ENVELOPE_LINE_BYTES} bytes"
                    ));
                    break;
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                idle_ticks = idle_ticks.saturating_add(1);
                // Bound stalled connections (~120s idle) while keeping active daemon streams alive.
                if idle_ticks > 480 {
                    break;
                }
                continue;
            }
            Err(err) => {
                if !pending.is_empty() {
                    shared.note_parse_error(format!(
                        "read error ({err}) with {} buffered byte(s)",
                        pending.len()
                    ));
                }
                break;
            }
        }
    }
}

/// Verifies that no daemon dropped events and that every process's `seq` numbers are strictly
/// contiguous from its boundary at `start_idx` (or `1` for newly started processes) with no
/// prefix gaps, internal gaps, or duplicates.
fn check_envelope_completeness(
    slice: &[RawEnvelope],
    prefix_max_by_proc: &HashMap<u64, u64>,
) -> Result<()> {
    let mut seqs_by_proc: HashMap<u64, Vec<u64>> = HashMap::new();
    for env in slice {
        if env.dropped > 0 {
            bail!(
                "Peer WAL trace sender proc_id={} reported {} dropped event(s) at seq={}",
                env.proc_id,
                env.dropped,
                env.seq
            );
        }
        if env.proc_id > 0 {
            seqs_by_proc.entry(env.proc_id).or_default().push(env.seq);
        }
    }
    for (proc_id, mut seqs) in seqs_by_proc {
        seqs.sort_unstable();
        let expected_first =
            prefix_max_by_proc.get(&proc_id).copied().unwrap_or(0).saturating_add(1);
        if let Some(&first) = seqs.first()
            && first != expected_first
        {
            bail!(
                "Peer WAL trace prefix gap for proc_id={proc_id}: expected first seq={expected_first}, saw seq={first}"
            );
        }
        for pair in seqs.windows(2) {
            if pair[0] == pair[1] {
                bail!("Peer WAL trace duplicate seq={} for proc_id={proc_id}", pair[0]);
            }
            if pair[0].saturating_add(1) != pair[1] {
                bail!("Peer WAL trace seq gap for proc_id={proc_id}: {} -> {}", pair[0], pair[1]);
            }
        }
    }
    Ok(())
}

/// Drop correlation state accumulated before `start_idx` so a trailing remote `DropReplica`
/// from an already-finished prior cell can still be correlated without relaxing validation for
/// cells active in the current snapshot.
#[derive(Default)]
struct PrefixDropState {
    send_drops: HashMap<u64, ((u64, u64), u64, RawWalId)>,
    matched_drops: HashSet<u64>,
    replicas: ReplicaCounts,
}

/// How often each replica `(cell, writer_epoch, backup_inc)` was opened and removed. Two requests
/// may name one replica, and only the first finds it. Counts need no order between hosts, so
/// requests are not counted: a taker's may arrive before the event that opened the replica.
#[derive(Clone, Default)]
struct ReplicaCounts {
    cells: HashSet<(u64, u64)>,
    replicas: HashMap<((u64, u64), u64, RawWalId), (usize, usize)>,
}

impl ReplicaCounts {
    fn note(&mut self, event: &RawPeerWalEvent) {
        let Some(cell) = event.cell else { return };
        self.cells.insert(cell);
        match &event.kind {
            RawPeerWalEventKind::StartAttach { writer_epoch, target: peer, .. }
            | RawPeerWalEventKind::StartHandoff { writer_epoch, new_peer: peer, .. } => {
                self.replicas.entry((cell, *writer_epoch, peer.incarnation)).or_default().0 += 1;
            }
            RawPeerWalEventKind::DropReplica { backup_inc, writer_epoch, .. } => {
                self.replicas.entry((cell, *writer_epoch, *backup_inc)).or_default().1 += 1;
            }
            _ => {}
        }
    }

    /// The model sees no cell whose history a snapshot splits, so this checks those with any event
    /// in `prefix`. A stream given up before any event names it still opened a replica.
    fn check_split_cells(&self, prefix: &Self) -> Result<()> {
        for (replica, &(opened, removed)) in &self.replicas {
            ensure!(
                !prefix.cells.contains(&replica.0) || removed <= opened.max(1),
                "Peer WAL trace removes replica {replica:?} {removed} times, opened {opened} times"
            );
        }
        Ok(())
    }
}

impl PrefixDropState {
    fn scan(prefix: &[RawEnvelope]) -> Result<Self> {
        let mut state = Self::default();
        for env in prefix {
            state.replicas.note(&env.event);
            match &env.event.kind {
                RawPeerWalEventKind::SendDropReplica { backup_inc, writer_epoch, drop_id } => {
                    let cell = env.event.cell.with_context(|| {
                        format!("Peer WAL trace SendDropReplica drop_id={drop_id} missing cell")
                    })?;
                    ensure!(
                        state
                            .send_drops
                            .insert(*drop_id, (cell, *writer_epoch, *backup_inc))
                            .is_none(),
                        "Peer WAL trace duplicate SendDropReplica drop_id={drop_id}"
                    );
                }
                RawPeerWalEventKind::DropReplica { drop_id: Some(did), .. } => {
                    ensure!(
                        state.matched_drops.insert(*did),
                        "Peer WAL trace duplicate DropReplica for drop_id={did}"
                    );
                }
                _ => {}
            }
        }
        Ok(state)
    }
}

/// Orders envelopes collected from independent guest VMs by per-process FIFO sequence (`proc_id`)
/// plus indexed physical cross-VM send->receive causality (including exact `drop_id` correlation
/// from writer `SendDropReplica` to remote backup `DropReplica`), breaking concurrent ties by
/// `(ts_ns, arrival)` without comparing unrelated per-VM sequence numbers. Never reorders protocol
/// safety checks (`PeerAppend` vs `AckViaPeer`, `FenceAndRead` vs `FinishRecovery`,
/// `DeclarePeerLoss` vs `Take`, or `SweepReplica`), rejects uncorrelated or ambiguous non-sweep
/// `DropReplica` events, bounds graph size, and fails hard on any cycle.
fn causal_sort_envelopes(
    slice: Vec<RawEnvelope>,
    prefix_drops: &PrefixDropState,
) -> Result<Vec<RawEnvelope>> {
    let mut replicas = prefix_drops.replicas.clone();
    slice.iter().for_each(|env| replicas.note(&env.event));
    replicas.check_split_cells(&prefix_drops.replicas)?;
    let n = slice.len();
    if n == 0 {
        return Ok(slice);
    }
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut indeg: Vec<usize> = vec![0; n];
    let mut edge_count: usize = 0;
    let mut add_edge = |u: usize, v: usize| -> Result<()> {
        if u != v {
            edge_count = edge_count.saturating_add(1);
            ensure!(
                edge_count <= MAX_CAUSAL_EDGES,
                "Peer WAL trace causal graph exceeded {MAX_CAUSAL_EDGES} edges ({n} envelopes)"
            );
            adj[u].push(v);
            indeg[v] += 1;
        }
        Ok(())
    };

    // 1. Exact per-process FIFO order across reconnects, keyed by `proc_id`.
    let mut by_proc: HashMap<u64, Vec<usize>> = HashMap::new();
    for (idx, env) in slice.iter().enumerate() {
        if env.proc_id > 0 {
            by_proc.entry(env.proc_id).or_default().push(idx);
        }
    }
    for mut idxs in by_proc.into_values() {
        idxs.sort_by_key(|&i| (slice[i].seq, slice[i].arrival));
        for pair in idxs.windows(2) {
            add_edge(pair[0], pair[1])?;
        }
    }

    // 2. Synchronous driver-stamped CrashHost and post-restart RegisterHost happen after all
    //    events already delivered before the driver recorded them. Connect only the latest prior
    //    envelope per `proc_id` (and latest prior `proc_id == 0` barrier) so edge count is O(P)
    //    per barrier while preserving full transitivity via per-process FIFO chains.
    let mut by_arrival: Vec<usize> = (0..n).collect();
    by_arrival.sort_by_key(|&i| slice[i].arrival);
    let mut latest_per_proc: HashMap<u64, usize> = HashMap::new();
    let mut latest_driver_barrier: Option<usize> = None;
    for idx in by_arrival {
        let env = &slice[idx];
        if env.proc_id == 0
            && matches!(
                env.event.kind,
                RawPeerWalEventKind::CrashHost { .. } | RawPeerWalEventKind::RegisterHost { .. }
            )
        {
            if let Some(prev_bar) = latest_driver_barrier {
                add_edge(prev_bar, idx)?;
            }
            for &prev_idx in latest_per_proc.values() {
                add_edge(prev_idx, idx)?;
            }
            latest_driver_barrier = Some(idx);
        } else if env.proc_id > 0 {
            latest_per_proc.insert(env.proc_id, idx);
        }
    }

    // 3. Indexed physical cross-VM RPC happens-before edges (never ordering protocol safety
    //    properties such as PeerAppend -> AckViaPeer, FenceAndRead -> FinishRecovery, or
    //    SweepReplica; explicit DropReplica is ordered strictly from its correlated
    //    SendDropReplica RPC).
    let mut local_commits: HashMap<((u64, u64), u64, u64), Vec<usize>> = HashMap::new();
    let mut start_attaches: HashMap<((u64, u64), u64, RawWalId), Vec<usize>> = HashMap::new();
    let mut start_handoffs: HashMap<((u64, u64), u64, RawWalId), Vec<usize>> = HashMap::new();
    let mut start_drains: HashMap<RawWalId, Vec<usize>> = HashMap::new();
    let mut takes_by_epoch: HashMap<((u64, u64), u64), Vec<usize>> = HashMap::new();
    let mut send_drops: HashMap<u64, (usize, (u64, u64), u64, RawWalId)> = HashMap::new();
    let mut active_cas_cells: HashSet<(u64, u64)> = HashSet::new();

    for (u, eu) in slice.iter().enumerate() {
        let cell = eu.event.cell;
        match &eu.event.kind {
            RawPeerWalEventKind::LocalCommit { writer_epoch, seq, .. } => {
                if let Some(c) = cell {
                    local_commits.entry((c, *writer_epoch, *seq)).or_default().push(u);
                }
            }
            RawPeerWalEventKind::StartAttach { writer_epoch, target, .. } => {
                if let Some(c) = cell {
                    start_attaches
                        .entry((c, *writer_epoch, target.incarnation))
                        .or_default()
                        .push(u);
                }
            }
            RawPeerWalEventKind::StartHandoff { writer_epoch, new_peer, .. } => {
                if let Some(c) = cell {
                    start_handoffs
                        .entry((c, *writer_epoch, new_peer.incarnation))
                        .or_default()
                        .push(u);
                }
            }
            RawPeerWalEventKind::StartBackupDrain { backup_inc, .. } => {
                start_drains.entry(*backup_inc).or_default().push(u);
            }
            RawPeerWalEventKind::Take { head_epoch, .. } => {
                if let Some(c) = cell {
                    takes_by_epoch.entry((c, *head_epoch)).or_default().push(u);
                    active_cas_cells.insert(c);
                }
            }
            RawPeerWalEventKind::FinishDetach { .. }
            | RawPeerWalEventKind::LandHandoffCas { .. }
            | RawPeerWalEventKind::FinishRecovery { .. }
            | RawPeerWalEventKind::FinishFailover { .. } => {
                if let Some(c) = cell {
                    active_cas_cells.insert(c);
                }
            }
            RawPeerWalEventKind::SendDropReplica { backup_inc, writer_epoch, drop_id } => {
                ensure!(
                    *drop_id != 0,
                    "Peer WAL trace SendDropReplica has zero drop_id at proc_id={} seq={}",
                    eu.proc_id,
                    eu.seq
                );
                let Some(c) = cell else {
                    bail!(
                        "Peer WAL trace SendDropReplica drop_id={drop_id} missing cell at proc_id={} seq={}",
                        eu.proc_id,
                        eu.seq
                    );
                };
                ensure!(
                    !prefix_drops.send_drops.contains_key(drop_id),
                    "Peer WAL trace duplicate SendDropReplica drop_id={drop_id} across snapshot boundary"
                );
                if send_drops.insert(*drop_id, (u, c, *writer_epoch, *backup_inc)).is_some() {
                    bail!("Peer WAL trace duplicate SendDropReplica drop_id={drop_id}");
                }
            }
            _ => {}
        }
    }

    let mut matched_drop_ids: HashSet<u64> = HashSet::new();
    for (v, ev) in slice.iter().enumerate() {
        let cell = ev.event.cell;
        match &ev.event.kind {
            RawPeerWalEventKind::PeerAppend { backup_inc, writer_epoch, seq, .. } => {
                if let Some(c) = cell {
                    if let Some(us) = local_commits.get(&(c, *writer_epoch, *seq)) {
                        for &u in us {
                            add_edge(u, v)?;
                        }
                    }
                    if let Some(us) = start_attaches.get(&(c, *writer_epoch, *backup_inc)) {
                        for &u in us {
                            add_edge(u, v)?;
                        }
                    }
                    if let Some(us) = start_handoffs.get(&(c, *writer_epoch, *backup_inc)) {
                        for &u in us {
                            add_edge(u, v)?;
                        }
                    }
                }
            }
            RawPeerWalEventKind::StartHandoff { old_peer, .. } => {
                if let Some(us) = start_drains.get(&old_peer.incarnation) {
                    for &u in us {
                        add_edge(u, v)?;
                    }
                }
            }
            RawPeerWalEventKind::FenceAndRead { writer_epoch, .. } => {
                if let Some(c) = cell
                    && let Some(us) = takes_by_epoch.get(&(c, *writer_epoch))
                {
                    for &u in us {
                        add_edge(u, v)?;
                    }
                }
            }
            RawPeerWalEventKind::DropReplica {
                backup_host,
                backup_inc,
                writer_epoch,
                is_sweep,
                drop_id,
            } => {
                if *is_sweep {
                    ensure!(
                        drop_id.is_none(),
                        "Peer WAL trace SweepReplica (backup_host={backup_host}, writer_epoch={writer_epoch}) must not carry drop_id={drop_id:?}"
                    );
                } else {
                    let Some(did) = *drop_id else {
                        bail!(
                            "Peer WAL trace uncorrelated non-sweep DropReplica (cell={cell:?}, backup_host={backup_host}, writer_epoch={writer_epoch}) missing drop_id"
                        );
                    };
                    ensure!(
                        did != 0,
                        "Peer WAL trace non-sweep DropReplica (cell={cell:?}, backup_host={backup_host}, writer_epoch={writer_epoch}) has zero drop_id"
                    );
                    let Some(c) = cell else {
                        bail!("Peer WAL trace non-sweep DropReplica drop_id={did} missing cell");
                    };
                    ensure!(
                        !prefix_drops.matched_drops.contains(&did) && matched_drop_ids.insert(did),
                        "Peer WAL trace duplicate DropReplica for drop_id={did}"
                    );
                    if let Some(&(u, sc, s_epoch, s_inc)) = send_drops.get(&did) {
                        ensure!(
                            (sc, s_epoch, s_inc) == (c, *writer_epoch, *backup_inc),
                            "Peer WAL trace DropReplica drop_id={did} mismatch: send=({sc:?}, epoch={s_epoch}, inc={s_inc:?}) vs drop=({c:?}, epoch={writer_epoch}, inc={backup_inc:?})"
                        );
                        add_edge(u, v)?;
                    } else if let Some(&(sc, s_epoch, s_inc)) = prefix_drops.send_drops.get(&did) {
                        ensure!(
                            (sc, s_epoch, s_inc) == (c, *writer_epoch, *backup_inc),
                            "Peer WAL trace DropReplica drop_id={did} mismatch against prefix SendDropReplica: send=({sc:?}, epoch={s_epoch}, inc={s_inc:?}) vs drop=({c:?}, epoch={writer_epoch}, inc={backup_inc:?})"
                        );
                        ensure!(
                            !active_cas_cells.contains(&c),
                            "Peer WAL trace ambiguous cross-snapshot DropReplica drop_id={did} for active cell {c:?}: SendDropReplica occurred before snapshot boundary"
                        );
                    } else {
                        bail!(
                            "Peer WAL trace uncorrelated non-sweep DropReplica drop_id={did} (cell={c:?}, backup_host={backup_host}, writer_epoch={writer_epoch}): no matching SendDropReplica"
                        );
                    }
                }
            }
            _ => {}
        }
    }

    let mut heap: BinaryHeap<Reverse<((u64, u64), usize)>> = BinaryHeap::new();
    for (i, &deg) in indeg.iter().enumerate() {
        if deg == 0 {
            let e = &slice[i];
            heap.push(Reverse(((e.ts_ns, e.arrival), i)));
        }
    }
    let mut order = Vec::with_capacity(n);
    let mut seen = vec![false; n];
    while let Some(Reverse((_, u))) = heap.pop() {
        seen[u] = true;
        order.push(u);
        for &v in &adj[u] {
            indeg[v] -= 1;
            if indeg[v] == 0 {
                let e = &slice[v];
                heap.push(Reverse(((e.ts_ns, e.arrival), v)));
            }
        }
    }
    if order.len() < n {
        let cyclic: Vec<String> = (0..n)
            .filter(|&i| !seen[i])
            .take(8)
            .map(|i| {
                format!(
                    "#{i}(proc={},seq={},kind={:?})",
                    slice[i].proc_id, slice[i].seq, slice[i].event.kind
                )
            })
            .collect();
        bail!(
            "Peer WAL trace causal cycle detected ({}/{} envelopes unorderable): {}",
            n - order.len(),
            n,
            cyclic.join(", ")
        );
    }

    let mut slots: Vec<Option<RawEnvelope>> = slice.into_iter().map(Some).collect();
    Ok(order.into_iter().filter_map(|i| slots[i].take()).collect())
}

/// Normalizes a raw real-VM Peer WAL trace for `cell` into `PeerWalTraceEvent`s (exact counterpart
/// of `crates/cladefs/tests/madsim/wal_trace.rs::normalize_cell_trace`).
pub fn normalize_cell_trace(
    raw: &[RawPeerWalEvent],
    cell: (u64, u64),
) -> Result<Vec<PeerWalTraceEvent>> {
    let mut raw_commits: BTreeSet<u64> = BTreeSet::new();
    let mut raw_epochs: BTreeSet<u64> = BTreeSet::new();
    let mut record_epoch = |e: u64| {
        if e > 0 {
            raw_epochs.insert(e);
        }
    };
    for ev in raw {
        if ev.cell != Some(cell) {
            continue;
        }
        match &ev.kind {
            RawPeerWalEventKind::LocalCommit { writer_epoch, seq, .. } => {
                record_epoch(*writer_epoch);
                if *seq > 0 {
                    raw_commits.insert(*seq);
                }
            }
            RawPeerWalEventKind::Take { head_epoch, head_peer, .. } => {
                record_epoch(*head_epoch);
                if let Some(p) = head_peer {
                    record_epoch(p.epoch);
                }
            }
            RawPeerWalEventKind::FenceAndRead { writer_epoch, promised_epoch, .. } => {
                record_epoch(*writer_epoch);
                record_epoch(*promised_epoch);
            }
            RawPeerWalEventKind::UploadToS3 { writer_epoch, .. }
            | RawPeerWalEventKind::PeerAppend { writer_epoch, .. }
            | RawPeerWalEventKind::FailHandoffNewAppend { writer_epoch, .. }
            | RawPeerWalEventKind::AckViaPeer { writer_epoch, .. }
            | RawPeerWalEventKind::AckViaS3 { writer_epoch, .. }
            | RawPeerWalEventKind::StartDetach { writer_epoch, .. }
            | RawPeerWalEventKind::SendDropReplica { writer_epoch, .. }
            | RawPeerWalEventKind::DropReplica { writer_epoch, .. } => {
                record_epoch(*writer_epoch);
            }
            RawPeerWalEventKind::FinishRecovery { writer_epoch, old_peer, head_peer, .. }
            | RawPeerWalEventKind::FinishFailover { writer_epoch, old_peer, head_peer, .. } => {
                record_epoch(*writer_epoch);
                record_epoch(old_peer.epoch);
                if let Some(p) = head_peer {
                    record_epoch(p.epoch);
                }
            }
            RawPeerWalEventKind::FinishDetach { writer_epoch, head_peer, .. } => {
                record_epoch(*writer_epoch);
                if let Some(p) = head_peer {
                    record_epoch(p.epoch);
                }
            }
            RawPeerWalEventKind::StartAttach { writer_epoch, target, .. }
            | RawPeerWalEventKind::IssueAttachCas { writer_epoch, target } => {
                record_epoch(*writer_epoch);
                record_epoch(target.epoch);
            }
            RawPeerWalEventKind::LandAttachCas { writer_epoch, peer } => {
                record_epoch(*writer_epoch);
                record_epoch(peer.epoch);
            }
            RawPeerWalEventKind::StartHandoff { writer_epoch, old_peer, new_peer, .. }
            | RawPeerWalEventKind::IssueHandoffCas { writer_epoch, old_peer, new_peer, .. }
            | RawPeerWalEventKind::LandHandoffCas { writer_epoch, old_peer, new_peer } => {
                record_epoch(*writer_epoch);
                record_epoch(old_peer.epoch);
                record_epoch(new_peer.epoch);
            }
            RawPeerWalEventKind::DetectBackupFailed { writer_epoch, old_peer, .. } => {
                record_epoch(*writer_epoch);
                record_epoch(old_peer.epoch);
            }
            RawPeerWalEventKind::RegisterHost { .. }
            | RawPeerWalEventKind::StartBackupDrain { .. }
            | RawPeerWalEventKind::CrashHost { .. }
            | RawPeerWalEventKind::DeclarePeerLoss { .. } => {}
        }
    }

    let seq_list: Vec<u64> = raw_commits.into_iter().collect();
    let map_seq = |s: u64| -> u8 {
        if s == 0 {
            return 0;
        }
        match seq_list.binary_search(&s) {
            Ok(i) => u8::try_from(i + 1).unwrap_or(u8::MAX),
            Err(_) => u8::MAX,
        }
    };

    let epoch_list: Vec<u64> = raw_epochs.into_iter().collect();
    let map_epoch = |e: u64| -> u8 {
        if e == 0 {
            return 0;
        }
        match epoch_list.binary_search(&e) {
            Ok(i) => u8::try_from(i + 1).unwrap_or(u8::MAX),
            Err(_) => u8::MAX,
        }
    };

    let valid_host = |raw_host: u64| -> Option<u8> {
        let h = u8::try_from(raw_host).ok()?;
        (1..=3).contains(&h).then_some(h)
    };

    let mut host_inc = [1u8; 3];
    let mut inc_map: HashMap<RawWalId, (u8, u8)> = HashMap::new();
    let mut has_writer = [false; 3];
    let mut has_replica = [false; 3];
    let mut out = Vec::new();

    let map_peer = |peer: &RawPeerSnap,
                    inc_map: &HashMap<RawWalId, (u8, u8)>,
                    map_epoch: &dyn Fn(u64) -> u8|
     -> Result<PeerRef> {
        let &(host, inc) = inc_map.get(&peer.incarnation).ok_or_else(|| {
            anyhow!("unknown peer incarnation {:?} ({})", peer.incarnation, peer.addr)
        })?;
        Ok(PeerRef { epoch: map_epoch(peer.epoch), host, inc })
    };

    for ev in raw {
        match &ev.kind {
            RawPeerWalEventKind::RegisterHost { incarnation } => {
                if let Some(h) = valid_host(ev.host) {
                    inc_map.entry(*incarnation).or_insert((h, host_inc[usize::from(h - 1)]));
                }
            }
            RawPeerWalEventKind::CrashHost { crashed_host } => {
                if let Some(h) = valid_host(*crashed_host) {
                    let i = usize::from(h - 1);
                    if has_writer[i] || has_replica[i] {
                        out.push(PeerWalTraceEvent::CrashHost { host: h });
                        has_writer[i] = false;
                        has_replica[i] = false;
                        host_inc[i] = host_inc[i].saturating_add(1);
                    }
                }
            }
            RawPeerWalEventKind::StartBackupDrain { backup_host, .. } => {
                if let Some(b) = valid_host(*backup_host)
                    && has_replica[usize::from(b - 1)]
                {
                    out.push(PeerWalTraceEvent::StartBackupDrain { backup_host: b });
                }
            }
            RawPeerWalEventKind::DeclarePeerLoss { backup_inc } => {
                if let Some(&(backup_host, backup_inc)) = inc_map.get(backup_inc) {
                    out.push(PeerWalTraceEvent::DeclarePeerLoss { backup_host, backup_inc });
                }
            }
            kind if ev.cell == Some(cell) => match kind {
                RawPeerWalEventKind::Take {
                    head_epoch,
                    head_peer,
                    as_orphan_drain,
                    forced_lost,
                } => {
                    let Some(host) = valid_host(ev.host) else { continue };
                    let head_epoch = map_epoch(*head_epoch);
                    let head_peer = head_peer
                        .as_ref()
                        .map(|p| map_peer(p, &inc_map, &map_epoch))
                        .transpose()?;
                    has_writer[usize::from(host - 1)] = true;
                    out.push(PeerWalTraceEvent::Take {
                        host,
                        head_epoch,
                        head_peer,
                        as_orphan_drain: *as_orphan_drain,
                        forced_lost: *forced_lost,
                    });
                }
                RawPeerWalEventKind::FenceAndRead {
                    backup_host,
                    backup_inc,
                    writer_epoch,
                    promised_epoch,
                    replica_end,
                } => {
                    let Some(bh) = valid_host(*backup_host) else { continue };
                    let b_inc = match inc_map.get(backup_inc) {
                        Some(&(reg_host, inc)) if reg_host == bh => inc,
                        _ => u8::MAX,
                    };
                    out.push(PeerWalTraceEvent::FenceAndRead {
                        backup_host: bh,
                        backup_inc: b_inc,
                        writer_epoch: map_epoch(*writer_epoch),
                        promised_epoch: map_epoch(*promised_epoch),
                        replica_end: map_seq(*replica_end),
                    });
                }
                RawPeerWalEventKind::UploadToS3 { writer_epoch, cold } => {
                    let c = map_seq(*cold);
                    if c == 0 {
                        continue;
                    }
                    let Some(host) = valid_host(ev.host) else { continue };
                    out.push(PeerWalTraceEvent::UploadToS3 {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        cold: c,
                    });
                }
                RawPeerWalEventKind::FinishRecovery {
                    writer_epoch,
                    old_peer,
                    orphan_drain,
                    cold,
                    head_peer,
                } => {
                    let Some(host) = valid_host(ev.host) else { continue };
                    let old_peer = map_peer(old_peer, &inc_map, &map_epoch)?;
                    let head_peer = head_peer
                        .as_ref()
                        .map(|p| map_peer(p, &inc_map, &map_epoch))
                        .transpose()?;
                    has_replica[usize::from(old_peer.host - 1)] = false;
                    if *orphan_drain {
                        has_writer[usize::from(host - 1)] = false;
                    }
                    out.push(PeerWalTraceEvent::FinishRecovery {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        old_peer,
                        orphan_drain: *orphan_drain,
                        cold: map_seq(*cold),
                        head_peer,
                    });
                }
                RawPeerWalEventKind::StartAttach { writer_epoch, target, .. } => {
                    let Some(host) = valid_host(ev.host) else { continue };
                    let target = map_peer(target, &inc_map, &map_epoch)?;
                    has_replica[usize::from(target.host - 1)] = true;
                    out.push(PeerWalTraceEvent::StartAttach {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        target,
                    });
                }
                RawPeerWalEventKind::IssueAttachCas { writer_epoch, target } => {
                    let Some(host) = valid_host(ev.host) else { continue };
                    let target = map_peer(target, &inc_map, &map_epoch)?;
                    out.push(PeerWalTraceEvent::IssueAttachCas {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        target,
                    });
                }
                RawPeerWalEventKind::LandAttachCas { writer_epoch, peer } => {
                    let Some(host) = valid_host(ev.host) else { continue };
                    let peer = map_peer(peer, &inc_map, &map_epoch)?;
                    out.push(PeerWalTraceEvent::LandAttachCas {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        peer,
                    });
                }
                RawPeerWalEventKind::LocalCommit { writer_epoch, seq, mid_segment } => {
                    let Some(host) = valid_host(ev.host) else { continue };
                    out.push(PeerWalTraceEvent::LocalCommit {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        seq: map_seq(*seq),
                        mid_segment: *mid_segment,
                    });
                }
                RawPeerWalEventKind::PeerAppend {
                    backup_host,
                    backup_inc,
                    writer_epoch,
                    seq,
                    replica_end,
                } => {
                    let Some(bh) = valid_host(*backup_host) else { continue };
                    let b_inc = match inc_map.get(backup_inc) {
                        Some(&(reg_host, inc)) if reg_host == bh => inc,
                        _ => u8::MAX,
                    };
                    out.push(PeerWalTraceEvent::PeerAppend {
                        backup_host: bh,
                        backup_inc: b_inc,
                        writer_epoch: map_epoch(*writer_epoch),
                        seq: map_seq(*seq),
                        replica_end: map_seq(*replica_end),
                    });
                }
                RawPeerWalEventKind::FailHandoffNewAppend { writer_epoch, seq, need_cold } => {
                    let Some(host) = valid_host(ev.host) else { continue };
                    out.push(PeerWalTraceEvent::FailHandoffNewAppend {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        seq: map_seq(*seq),
                        need_cold: map_seq(*need_cold),
                    });
                }
                RawPeerWalEventKind::AckViaPeer { writer_epoch, seq, max_peer_acked, acked } => {
                    let Some(host) = valid_host(ev.host) else { continue };
                    out.push(PeerWalTraceEvent::AckViaPeer {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        seq: map_seq(*seq),
                        max_peer_acked: map_seq(*max_peer_acked),
                        acked: map_seq(*acked),
                    });
                }
                RawPeerWalEventKind::AckViaS3 { writer_epoch, seq, cold, acked } => {
                    let Some(host) = valid_host(ev.host) else { continue };
                    out.push(PeerWalTraceEvent::AckViaS3 {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        seq: map_seq(*seq),
                        cold: map_seq(*cold),
                        acked: map_seq(*acked),
                    });
                }
                RawPeerWalEventKind::StartHandoff {
                    writer_epoch,
                    old_peer,
                    new_peer,
                    watermark,
                    need_cold,
                } => {
                    let Some(host) = valid_host(ev.host) else { continue };
                    let old_peer = map_peer(old_peer, &inc_map, &map_epoch)?;
                    let new_peer = map_peer(new_peer, &inc_map, &map_epoch)?;
                    has_replica[usize::from(new_peer.host - 1)] = true;
                    let nc = map_seq(*need_cold);
                    let wm = if nc != u8::MAX && need_cold.checked_add(1) == Some(*watermark) {
                        nc.saturating_add(1)
                    } else {
                        u8::MAX
                    };
                    out.push(PeerWalTraceEvent::StartHandoff {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        old_peer,
                        new_peer,
                        watermark: wm,
                        need_cold: nc,
                    });
                }
                RawPeerWalEventKind::IssueHandoffCas {
                    writer_epoch,
                    old_peer,
                    new_peer,
                    cold,
                    need_cold,
                } => {
                    let Some(host) = valid_host(ev.host) else { continue };
                    let old_peer = map_peer(old_peer, &inc_map, &map_epoch)?;
                    let new_peer = map_peer(new_peer, &inc_map, &map_epoch)?;
                    out.push(PeerWalTraceEvent::IssueHandoffCas {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        old_peer,
                        new_peer,
                        cold: map_seq(*cold),
                        need_cold: map_seq(*need_cold),
                    });
                }
                RawPeerWalEventKind::LandHandoffCas { writer_epoch, old_peer, new_peer } => {
                    let Some(host) = valid_host(ev.host) else { continue };
                    let old_peer = map_peer(old_peer, &inc_map, &map_epoch)?;
                    let new_peer = map_peer(new_peer, &inc_map, &map_epoch)?;
                    has_replica[usize::from(old_peer.host - 1)] = false;
                    out.push(PeerWalTraceEvent::LandHandoffCas {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        old_peer,
                        new_peer,
                    });
                }
                RawPeerWalEventKind::DetectBackupFailed {
                    writer_epoch,
                    old_peer,
                    max_peer_acked,
                } => {
                    let Some(host) = valid_host(ev.host) else { continue };
                    let old_peer = map_peer(old_peer, &inc_map, &map_epoch)?;
                    out.push(PeerWalTraceEvent::DetectBackupFailed {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        old_peer,
                        max_peer_acked: map_seq(*max_peer_acked),
                    });
                }
                RawPeerWalEventKind::FinishFailover { writer_epoch, old_peer, cold, head_peer } => {
                    let Some(host) = valid_host(ev.host) else { continue };
                    let old_peer = map_peer(old_peer, &inc_map, &map_epoch)?;
                    let head_peer = head_peer
                        .as_ref()
                        .map(|p| map_peer(p, &inc_map, &map_epoch))
                        .transpose()?;
                    out.push(PeerWalTraceEvent::FinishFailover {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        old_peer,
                        cold: map_seq(*cold),
                        head_peer,
                    });
                }
                RawPeerWalEventKind::StartDetach { writer_epoch, committed, max_peer_acked } => {
                    let Some(host) = valid_host(ev.host) else { continue };
                    out.push(PeerWalTraceEvent::StartDetach {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        committed: map_seq(*committed),
                        max_peer_acked: map_seq(*max_peer_acked),
                    });
                }
                RawPeerWalEventKind::FinishDetach { writer_epoch, cold, head_peer } => {
                    let Some(host) = valid_host(ev.host) else { continue };
                    let head_peer = head_peer
                        .as_ref()
                        .map(|p| map_peer(p, &inc_map, &map_epoch))
                        .transpose()?;
                    has_writer[usize::from(host - 1)] = false;
                    out.push(PeerWalTraceEvent::FinishDetach {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        cold: map_seq(*cold),
                        head_peer,
                    });
                }
                RawPeerWalEventKind::SendDropReplica { backup_inc, writer_epoch, .. } => {
                    let Some(host) = valid_host(ev.host) else { continue };
                    let &(backup_host, b_inc) = inc_map.get(backup_inc).ok_or_else(|| {
                        anyhow!("SendDropReplica unknown backup incarnation {backup_inc:?}")
                    })?;
                    out.push(PeerWalTraceEvent::SendDropReplica {
                        host,
                        backup_host,
                        backup_inc: b_inc,
                        writer_epoch: map_epoch(*writer_epoch),
                    });
                }
                RawPeerWalEventKind::DropReplica {
                    backup_host,
                    backup_inc,
                    writer_epoch,
                    is_sweep,
                    ..
                } => {
                    let Some(b) = valid_host(*backup_host) else { continue };
                    let b_inc = match inc_map.get(backup_inc) {
                        Some(&(reg_host, inc)) if reg_host == b => {
                            has_replica[usize::from(b - 1)] = false;
                            inc
                        }
                        _ => u8::MAX,
                    };
                    let epoch = map_epoch(*writer_epoch);
                    if *is_sweep {
                        out.push(PeerWalTraceEvent::SweepReplica {
                            backup_host: b,
                            backup_inc: b_inc,
                            writer_epoch: epoch,
                        });
                    } else {
                        out.push(PeerWalTraceEvent::DropReplica {
                            backup_host: b,
                            backup_inc: b_inc,
                            writer_epoch: epoch,
                        });
                    }
                }
                RawPeerWalEventKind::RegisterHost { .. }
                | RawPeerWalEventKind::CrashHost { .. }
                | RawPeerWalEventKind::StartBackupDrain { .. }
                | RawPeerWalEventKind::DeclarePeerLoss { .. } => {}
            },
            _ => {}
        }
    }
    Ok(out)
}

pub enum PreserveOnTakeVerdict {
    IntactValid(TraceReport<State, Action>),
    /// The intact `PeerWalModel` rejected the missing `head_peer` on `Take`, AND the mutated
    /// `PeerWalModel` (`preserve_peer_on_take = false`) confirmed `InvariantViolated("AckedNeverLost")`.
    BrokenPreserveOnTake {
        intact_err: String,
        defect_err: String,
    },
    /// Any other unexpected trace mismatch.
    OtherMismatch(String),
}

pub fn check_preserve_on_take_trace(trace: &[PeerWalTraceEvent]) -> PreserveOnTakeVerdict {
    match validate_peer_wal_trace(ModelRules::ALL, trace) {
        Ok(report) => PreserveOnTakeVerdict::IntactValid(report),
        Err(intact_err) => {
            let take_host = match trace.get(intact_err.failed_at) {
                Some(PeerWalTraceEvent::Take {
                    host, head_peer: None, forced_lost: false, ..
                }) => *host,
                _ => return PreserveOnTakeVerdict::OtherMismatch(format!("{intact_err}")),
            };
            let missing_head_peer = intact_err.failures.iter().any(|f| {
                matches!(
                    f,
                    AttemptFailure::PostStateMismatch { action: Action::Take { h, .. }, reason }
                        if *h == take_host
                            && reason.contains("Take head_peer: model=Some(")
                            && reason.contains("impl=None")
                )
            });
            if !missing_head_peer {
                return PreserveOnTakeVerdict::OtherMismatch(format!("{intact_err}"));
            }
            let mutated_rules = ModelRules { preserve_peer_on_take: false, ..ModelRules::ALL };
            match validate_peer_wal_trace(mutated_rules, trace) {
                Err(defect_err)
                    if defect_err.failed_at == intact_err.failed_at
                        && defect_err.failures.iter().any(|f| {
                            matches!(
                                f,
                                AttemptFailure::InvariantViolated {
                                    action: Action::Take { h, .. },
                                    property: "AckedNeverLost",
                                } if *h == take_host
                            )
                        }) =>
                {
                    PreserveOnTakeVerdict::BrokenPreserveOnTake {
                        intact_err: format!("{intact_err}"),
                        defect_err: format!("{defect_err}"),
                    }
                }
                Err(other_err) => PreserveOnTakeVerdict::OtherMismatch(format!(
                    "intact rejected missing head_peer at step {} ({intact_err}), but mutated model did not flag AckedNeverLost at the same Take ({other_err})",
                    intact_err.failed_at
                )),
                Ok(_) => PreserveOnTakeVerdict::OtherMismatch(format!(
                    "intact rejected missing head_peer at step {} ({intact_err}), but mutated model unexpectedly passed",
                    intact_err.failed_at
                )),
            }
        }
    }
}

pub fn validate_intact_trace(
    trace: &[PeerWalTraceEvent],
) -> std::result::Result<TraceReport<State, Action>, TraceMismatch<State, Action>> {
    validate_peer_wal_trace(ModelRules::ALL, trace)
}

pub fn record_trace_coverage(cov: &mut TraceCoverage, report: &TraceReport<State, Action>) {
    cov.record(report, &PeerWalTraceAdapter);
}

pub fn summarize_trace_coverage(cov: &TraceCoverage) -> (usize, usize, Vec<&'static str>) {
    cov.against(PEER_WAL_CORE_ACTIONS)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CELL: (u64, u64) = (0, 77);
    const WRITER_PROC: u64 = 101;
    const BACKUP_PROC: u64 = 202;
    const WRITER_INC: RawWalId = RawWalId::Boot(11);
    const BACKUP_INC: RawWalId = RawWalId::Boot(23);

    fn snap(epoch: u64, inc: RawWalId, addr: &str) -> RawPeerSnap {
        RawPeerSnap { epoch, incarnation: inc, addr: addr.to_owned() }
    }

    fn env(
        proc_id: u64,
        ts_ns: u64,
        seq: u64,
        arrival: u64,
        cell: Option<(u64, u64)>,
        host: u64,
        kind: RawPeerWalEventKind,
    ) -> RawEnvelope {
        RawEnvelope {
            proc_id,
            ts_ns,
            seq,
            dropped: 0,
            arrival,
            event: RawPeerWalEvent { cell, host, kind },
        }
    }

    /// Common attach + StartDetach prefix up to writer seq 7.
    fn detach_prefix_envelopes() -> Vec<RawEnvelope> {
        let peer = snap(1, BACKUP_INC, "10.0.0.2:7000");
        vec![
            env(
                WRITER_PROC,
                100,
                1,
                1,
                None,
                1,
                RawPeerWalEventKind::RegisterHost { incarnation: WRITER_INC },
            ),
            env(
                BACKUP_PROC,
                100,
                1,
                2,
                None,
                2,
                RawPeerWalEventKind::RegisterHost { incarnation: BACKUP_INC },
            ),
            env(
                WRITER_PROC,
                200,
                2,
                3,
                Some(CELL),
                1,
                RawPeerWalEventKind::Take {
                    head_epoch: 1,
                    head_peer: None,
                    as_orphan_drain: false,
                    forced_lost: false,
                },
            ),
            env(
                WRITER_PROC,
                300,
                3,
                4,
                Some(CELL),
                1,
                RawPeerWalEventKind::StartAttach {
                    writer_epoch: 1,
                    target: peer.clone(),
                    base_commit: 0,
                },
            ),
            env(
                WRITER_PROC,
                400,
                4,
                5,
                Some(CELL),
                1,
                RawPeerWalEventKind::IssueAttachCas { writer_epoch: 1, target: peer.clone() },
            ),
            env(
                WRITER_PROC,
                500,
                5,
                6,
                Some(CELL),
                1,
                RawPeerWalEventKind::LandAttachCas { writer_epoch: 1, peer },
            ),
            env(
                WRITER_PROC,
                600,
                6,
                7,
                Some(CELL),
                1,
                RawPeerWalEventKind::StartDetach {
                    writer_epoch: 1,
                    committed: 0,
                    max_peer_acked: 0,
                },
            ),
        ]
    }

    #[test]
    fn f13_same_tick_premature_drop_with_opposing_seqs_fails_validation() {
        // Exact F13 failure scenario (part A): writer issues SendDropReplica BEFORE FinishDetach
        // on the same clock tick (`ts_ns = 1000`), with writer seq 8/9 and backup seq 12 (and
        // arrival order putting FinishDetach before DropReplica). Validation MUST reject the
        // premature drop rather than masking `drop_after_cas`.
        let mut envs = detach_prefix_envelopes();
        envs.push(env(
            WRITER_PROC,
            1000,
            7,
            8,
            Some(CELL),
            1,
            RawPeerWalEventKind::SendDropReplica {
                backup_inc: BACKUP_INC,
                writer_epoch: 1,
                drop_id: 9001,
            },
        ));
        envs.push(env(
            WRITER_PROC,
            1000,
            8,
            9,
            Some(CELL),
            1,
            RawPeerWalEventKind::FinishDetach { writer_epoch: 1, cold: 0, head_peer: None },
        ));
        envs.push(env(
            BACKUP_PROC,
            1000,
            12,
            10,
            Some(CELL),
            2,
            RawPeerWalEventKind::DropReplica {
                backup_host: 2,
                backup_inc: BACKUP_INC,
                writer_epoch: 1,
                is_sweep: false,
                drop_id: Some(9001),
            },
        ));

        let ordered = causal_sort_envelopes(envs, &PrefixDropState::default())
            .expect("correlated envelopes form a valid DAG");
        let raw: Vec<RawPeerWalEvent> = ordered.into_iter().map(|e| e.event).collect();
        let trace = normalize_cell_trace(&raw, CELL).expect("normalize_cell_trace");
        let err = validate_intact_trace(&trace)
            .expect_err("premature SendDropReplica before FinishDetach must fail validation");
        assert!(
            err.event_debug.contains("SendDropReplica"),
            "expected failure at premature SendDropReplica, got: {err}"
        );
    }

    #[test]
    fn f13_uncorrelated_same_tick_drop_replica_rejected() {
        // Exact F13 failure scenario (part B): a rogue/uncorrelated non-sweep DropReplica on the
        // same clock tick (`ts_ns = 1000`) with writer seq 8 and backup seq 12 (no matching
        // SendDropReplica) must be rejected outright by `causal_sort_envelopes` instead of letting
        // a timestamp/seq tie emit FinishDetach first.
        let mut envs = detach_prefix_envelopes();
        envs.push(env(
            WRITER_PROC,
            1000,
            8,
            8,
            Some(CELL),
            1,
            RawPeerWalEventKind::FinishDetach { writer_epoch: 1, cold: 0, head_peer: None },
        ));
        envs.push(env(
            BACKUP_PROC,
            1000,
            12,
            9,
            Some(CELL),
            2,
            RawPeerWalEventKind::DropReplica {
                backup_host: 2,
                backup_inc: BACKUP_INC,
                writer_epoch: 1,
                is_sweep: false,
                drop_id: None,
            },
        ));
        let err = causal_sort_envelopes(envs, &PrefixDropState::default())
            .expect_err("uncorrelated non-sweep DropReplica must be rejected");
        assert!(
            err.to_string().contains("uncorrelated non-sweep DropReplica"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn f13_post_cas_correlated_drop_passes_despite_adverse_clock_skew_and_seq_order() {
        // Reversed tie / severe clock skew: backup clock is far behind writer (`ts_ns = 50` vs
        // `1000`), backup arrival is earlier (`1` vs `9`), and backup seq is smaller (`2` vs `8`),
        // yet the causal chain `FinishDetach -> SendDropReplica(9002) -> DropReplica(9002)` MUST
        // order FinishDetach first and pass intact validation.
        let mut envs = detach_prefix_envelopes();
        envs.push(env(
            WRITER_PROC,
            1000,
            7,
            8,
            Some(CELL),
            1,
            RawPeerWalEventKind::FinishDetach { writer_epoch: 1, cold: 0, head_peer: None },
        ));
        envs.push(env(
            WRITER_PROC,
            1000,
            8,
            9,
            Some(CELL),
            1,
            RawPeerWalEventKind::SendDropReplica {
                backup_inc: BACKUP_INC,
                writer_epoch: 1,
                drop_id: 9002,
            },
        ));
        envs.push(env(
            BACKUP_PROC,
            50,
            2,
            1,
            Some(CELL),
            2,
            RawPeerWalEventKind::DropReplica {
                backup_host: 2,
                backup_inc: BACKUP_INC,
                writer_epoch: 1,
                is_sweep: false,
                drop_id: Some(9002),
            },
        ));

        let ordered = causal_sort_envelopes(envs, &PrefixDropState::default())
            .expect("correlated post-CAS drop must sort cleanly");
        let raw: Vec<RawPeerWalEvent> = ordered.into_iter().map(|e| e.event).collect();
        let trace = normalize_cell_trace(&raw, CELL).expect("normalize_cell_trace");
        validate_intact_trace(&trace)
            .expect("causally post-CAS correlated drop must pass regardless of clock skew");
    }

    #[test]
    fn rejects_ambiguous_mismatched_and_duplicate_drop_correlations() {
        // 1. Unknown drop_id
        let unknown = vec![env(
            BACKUP_PROC,
            1000,
            2,
            1,
            Some(CELL),
            2,
            RawPeerWalEventKind::DropReplica {
                backup_host: 2,
                backup_inc: BACKUP_INC,
                writer_epoch: 1,
                is_sweep: false,
                drop_id: Some(404),
            },
        )];
        assert!(causal_sort_envelopes(unknown, &PrefixDropState::default()).is_err());

        // 2. Metadata mismatch (wrong writer_epoch)
        let mismatch = vec![
            env(
                WRITER_PROC,
                1000,
                1,
                1,
                Some(CELL),
                1,
                RawPeerWalEventKind::SendDropReplica {
                    backup_inc: BACKUP_INC,
                    writer_epoch: 1,
                    drop_id: 500,
                },
            ),
            env(
                BACKUP_PROC,
                1000,
                1,
                2,
                Some(CELL),
                2,
                RawPeerWalEventKind::DropReplica {
                    backup_host: 2,
                    backup_inc: BACKUP_INC,
                    writer_epoch: 2,
                    is_sweep: false,
                    drop_id: Some(500),
                },
            ),
        ];
        assert!(causal_sort_envelopes(mismatch, &PrefixDropState::default()).is_err());

        // 3. Duplicate DropReplica for the same drop_id
        let dup_drop = vec![
            env(
                WRITER_PROC,
                1000,
                1,
                1,
                Some(CELL),
                1,
                RawPeerWalEventKind::SendDropReplica {
                    backup_inc: BACKUP_INC,
                    writer_epoch: 1,
                    drop_id: 501,
                },
            ),
            env(
                BACKUP_PROC,
                1000,
                1,
                2,
                Some(CELL),
                2,
                RawPeerWalEventKind::DropReplica {
                    backup_host: 2,
                    backup_inc: BACKUP_INC,
                    writer_epoch: 1,
                    is_sweep: false,
                    drop_id: Some(501),
                },
            ),
            env(
                BACKUP_PROC,
                1001,
                2,
                3,
                Some(CELL),
                2,
                RawPeerWalEventKind::DropReplica {
                    backup_host: 2,
                    backup_inc: BACKUP_INC,
                    writer_epoch: 1,
                    is_sweep: false,
                    drop_id: Some(501),
                },
            ),
        ];
        assert!(causal_sort_envelopes(dup_drop, &PrefixDropState::default()).is_err());

        // 4. Duplicate SendDropReplica with the same drop_id
        let dup_send = vec![
            env(
                WRITER_PROC,
                1000,
                1,
                1,
                Some(CELL),
                1,
                RawPeerWalEventKind::SendDropReplica {
                    backup_inc: BACKUP_INC,
                    writer_epoch: 1,
                    drop_id: 502,
                },
            ),
            env(
                WRITER_PROC,
                1001,
                2,
                2,
                Some(CELL),
                1,
                RawPeerWalEventKind::SendDropReplica {
                    backup_inc: BACKUP_INC,
                    writer_epoch: 1,
                    drop_id: 502,
                },
            ),
        ];
        assert!(PrefixDropState::scan(&dup_send).is_err(), "nor before a snapshot");
        assert!(causal_sort_envelopes(dup_send, &PrefixDropState::default()).is_err());

        // 5. SweepReplica carrying a drop_id
        let bad_sweep = vec![env(
            BACKUP_PROC,
            1000,
            1,
            1,
            Some(CELL),
            2,
            RawPeerWalEventKind::DropReplica {
                backup_host: 2,
                backup_inc: BACKUP_INC,
                writer_epoch: 1,
                is_sweep: true,
                drop_id: Some(503),
            },
        )];
        assert!(causal_sort_envelopes(bad_sweep, &PrefixDropState::default()).is_err());

        // 6. Cross-snapshot trailing DropReplica for an already-finished prior cell succeeds,
        //    whereas a cross-snapshot DropReplica for a cell with active CAS in this slice fails.
        let mut prefix = PrefixDropState::default();
        prefix.send_drops.insert(600, ((0, 999), 1, BACKUP_INC));
        let trailing_prior_cell = vec![env(
            BACKUP_PROC,
            1000,
            1,
            1,
            Some((0, 999)),
            2,
            RawPeerWalEventKind::DropReplica {
                backup_host: 2,
                backup_inc: BACKUP_INC,
                writer_epoch: 1,
                is_sweep: false,
                drop_id: Some(600),
            },
        )];
        assert!(causal_sort_envelopes(trailing_prior_cell, &prefix).is_ok());

        // 7. Two requests for one replica remove it once, wherever the snapshot falls.
        let send = |seq, drop_id| {
            env(
                WRITER_PROC,
                1000,
                seq,
                seq,
                Some(CELL),
                1,
                RawPeerWalEventKind::SendDropReplica {
                    backup_inc: BACKUP_INC,
                    writer_epoch: 1,
                    drop_id,
                },
            )
        };
        let removal = |seq, drop_id: Option<u64>| {
            env(
                BACKUP_PROC,
                1000,
                seq,
                seq + 2,
                Some(CELL),
                2,
                RawPeerWalEventKind::DropReplica {
                    backup_host: 2,
                    backup_inc: BACKUP_INC,
                    writer_epoch: 1,
                    is_sweep: drop_id.is_none(),
                    drop_id,
                },
            )
        };
        for first in [Some(701), None] {
            // A taker's request may arrive before the event that opened the replica.
            let history = [
                env(
                    WRITER_PROC,
                    1000,
                    1,
                    1,
                    Some(CELL),
                    1,
                    RawPeerWalEventKind::Take {
                        head_epoch: 1,
                        head_peer: None,
                        as_orphan_drain: false,
                        forced_lost: false,
                    },
                ),
                RawEnvelope { proc_id: 303, ..send(1, 701) },
                env(
                    WRITER_PROC,
                    1000,
                    2,
                    2,
                    Some(CELL),
                    1,
                    RawPeerWalEventKind::StartAttach {
                        writer_epoch: 1,
                        target: snap(1, BACKUP_INC, "10.0.0.2:7000"),
                        base_commit: 0,
                    },
                ),
                send(3, 702),
                removal(1, first),
                removal(2, Some(702)),
            ];
            for split in 1..=history.len() {
                let (before, after) = history.split_at(split);
                let prefix = PrefixDropState::scan(before).unwrap();
                let err = causal_sort_envelopes(after.to_vec(), &prefix)
                    .expect_err("one replica must not be removed twice");
                assert!(err.to_string().contains("removes replica"), "split {split}: {err}");
                // Without the second removal, it is legal wherever the snapshot falls.
                if let Some((_, legal)) = after.split_last() {
                    causal_sort_envelopes(legal.to_vec(), &prefix).unwrap();
                }
            }
        }

        let mut active_prefix = PrefixDropState::default();
        active_prefix.send_drops.insert(601, (CELL, 1, BACKUP_INC));
        let cross_boundary_active = vec![
            env(
                WRITER_PROC,
                1000,
                8,
                1,
                Some(CELL),
                1,
                RawPeerWalEventKind::FinishDetach { writer_epoch: 1, cold: 0, head_peer: None },
            ),
            env(
                BACKUP_PROC,
                1000,
                12,
                2,
                Some(CELL),
                2,
                RawPeerWalEventKind::DropReplica {
                    backup_host: 2,
                    backup_inc: BACKUP_INC,
                    writer_epoch: 1,
                    is_sweep: false,
                    drop_id: Some(601),
                },
            ),
        ];
        assert!(causal_sort_envelopes(cross_boundary_active, &active_prefix).is_err());
    }

    #[test]
    fn parses_send_drop_and_drop_replica_json_envelopes() {
        let send_json = r#"{"proc_id":101,"ts_ns":1000,"seq":8,"dropped":0,"event":{"cell":{"tenant":0,"id":77},"host":1,"kind":{"SendDropReplica":{"backup_inc":{"Boot":23},"writer_epoch":1,"drop_id":777}}}}"#;
        let send_env = parse_envelope(send_json, 1).expect("parse SendDropReplica");
        assert_eq!(
            send_env.event.kind,
            RawPeerWalEventKind::SendDropReplica {
                backup_inc: BACKUP_INC,
                writer_epoch: 1,
                drop_id: 777,
            }
        );

        let drop_json = r#"{"proc_id":202,"ts_ns":1000,"seq":12,"dropped":0,"event":{"cell":{"tenant":0,"id":77},"host":2,"kind":{"DropReplica":{"backup_host":2,"backup_inc":{"Boot":23},"writer_epoch":1,"is_sweep":false,"drop_id":777}}}}"#;
        let drop_env = parse_envelope(drop_json, 2).expect("parse DropReplica with drop_id");
        assert_eq!(
            drop_env.event.kind,
            RawPeerWalEventKind::DropReplica {
                backup_host: 2,
                backup_inc: BACKUP_INC,
                writer_epoch: 1,
                is_sweep: false,
                drop_id: Some(777),
            }
        );

        let sweep_json = r#"{"proc_id":202,"ts_ns":1000,"seq":13,"dropped":0,"event":{"cell":{"tenant":0,"id":77},"host":2,"kind":{"DropReplica":{"backup_host":2,"backup_inc":{"Boot":23},"writer_epoch":1,"is_sweep":true,"drop_id":null}}}}"#;
        let sweep_env = parse_envelope(sweep_json, 3).expect("parse SweepReplica");
        assert_eq!(
            sweep_env.event.kind,
            RawPeerWalEventKind::DropReplica {
                backup_host: 2,
                backup_inc: BACKUP_INC,
                writer_epoch: 1,
                is_sweep: true,
                drop_id: None,
            }
        );
    }
}
