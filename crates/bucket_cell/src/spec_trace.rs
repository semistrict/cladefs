// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zero-cost-in-production protocol trace recording for Stateright trace validation
//! (`spec_models::trace`).
//!
//! Under `#[cfg(all(feature = "full", any(test, feature = "testing")))]`, instrumented production
//! paths emit typed events carrying real post-state snapshots into an opt-in, runtime-scoped
//! recorder (keyed by `node_local::runtime_id()` under `madsim` so parallel simulated tests never
//! mix traces). Outside `testing` builds (including release binaries and `wasm32` `keyless-gc`),
//! [`emit_peer_wal`] is an `#[inline(always)]` no-op so LLVM eliminates event construction with
//! zero runtime cost.

use crate::layout::{CellId, WalId, WalPeer};
use serde::{Deserialize, Serialize};

/// Emits a [`PeerWalEvent`] when a [`PeerWalRecorder`] is active in a `testing` build;
/// `emit_peer_wal` is an `#[inline(always)]` no-op in production builds.
#[macro_export]
macro_rules! trace_peer_wal {
    ($cell:expr, $kind:expr) => {{
        $crate::spec_trace::emit_peer_wal(|| $crate::spec_trace::PeerWalEvent {
            cell: $cell,
            host: $crate::spec_trace::current_host_id(),
            kind: $kind,
        });
    }};
    (host: $host:expr, cell: $cell:expr, $kind:expr) => {{
        $crate::spec_trace::emit_peer_wal(|| $crate::spec_trace::PeerWalEvent {
            cell: $cell,
            host: $host,
            kind: $kind,
        });
    }};
}

/// Snapshot of a `WalPeer` captured from real implementation state.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PeerSnap {
    pub epoch: u64,
    pub incarnation: WalId,
    pub addr: String,
}

impl From<&WalPeer> for PeerSnap {
    fn from(peer: &WalPeer) -> Self {
        Self { epoch: peer.epoch, incarnation: peer.incarnation, addr: peer.addr.clone() }
    }
}

/// Wire envelope sent by Linux `--config=falsim*` daemons when `CLADEFS_PEER_WAL_TRACE_ADDR` is
/// configured so the driver VM can order and validate real multi-host Peer WAL traces.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PeerWalTraceEnvelope {
    pub ts_ns: u64,
    pub seq: u64,
    pub event: PeerWalEvent,
}

/// One recorded Peer WAL implementation event with real post-state fields.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PeerWalEvent {
    /// Cell this event pertains to (`None` for host-wide events like drain, crash, or loss
    /// declaration).
    pub cell: Option<CellId>,
    /// Numeric host identity (under `madsim`, `node_local::current_node_id()`; under Falsim,
    /// `CLADEFS_FALSIM_HOST_ID`).
    pub host: u64,
    pub kind: PeerWalEventKind,
}

/// Real Peer WAL protocol transitions captured directly from production code paths.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PeerWalEventKind {
    /// A `PeerWalStore` booted on `host` with process-scoped `incarnation`.
    RegisterHost { incarnation: WalId },
    /// `<C>head` conditional take succeeded on `host`.
    Take { head_epoch: u64, head_peer: Option<PeerSnap>, as_orphan_drain: bool, forced_lost: bool },
    /// Backup host fenced `cell` at `writer_epoch` and snapshotted its replica tail.
    FenceAndRead {
        backup_host: u64,
        backup_inc: WalId,
        writer_epoch: u64,
        promised_epoch: u64,
        replica_end: u64,
    },
    /// Object storage acknowledged commits through `cold` for `writer_epoch`.
    UploadToS3 { writer_epoch: u64, cold: u64 },
    /// Recovery cleared `<C>head.wal_peer = None` after uploading recovered commits.
    FinishRecovery {
        writer_epoch: u64,
        old_peer: PeerSnap,
        orphan_drain: bool,
        cold: u64,
        head_peer: Option<PeerSnap>,
    },
    /// Writer opened a backup stream to `target` (setting `promised_epoch` on backup).
    StartAttach { writer_epoch: u64, target: PeerSnap, base_commit: u64 },
    /// Writer is issuing `<C>head.wal_peer = Some(target)` CAS.
    IssueAttachCas { writer_epoch: u64, target: PeerSnap },
    /// Attach CAS succeeded and writer transitioned to `Ctrl::Attached`.
    LandAttachCas { writer_epoch: u64, peer: PeerSnap },
    /// Writer submitted local commit `seq` to the Peer WAL replicator.
    LocalCommit { writer_epoch: u64, seq: u64, mid_segment: bool },
    /// Backup host durably wrote commit `seq` (`completes_commit == true`) to its replica.
    PeerAppend {
        backup_host: u64,
        backup_inc: WalId,
        writer_epoch: u64,
        seq: u64,
        replica_end: u64,
    },
    /// Writer observed `new_peer` append failure during `HandoffDual`.
    FailHandoffNewAppend { writer_epoch: u64, seq: u64, need_cold: u64 },
    /// Writer acknowledged commit `seq` via backup peer(s).
    AckViaPeer { writer_epoch: u64, seq: u64, max_peer_acked: u64, acked: u64 },
    /// Writer acknowledged commit `seq` via object storage (`cold >= seq`).
    AckViaS3 { writer_epoch: u64, seq: u64, cold: u64, acked: u64 },
    /// Backup host entered controlled shutdown (`SIGTERM` drain).
    StartBackupDrain { backup_host: u64, backup_inc: WalId },
    /// Writer entered zero-pause `Ctrl::Handoff { old -> new_peer }`.
    StartHandoff {
        writer_epoch: u64,
        old_peer: PeerSnap,
        new_peer: PeerSnap,
        watermark: u64,
        need_cold: u64,
    },
    /// Writer observed `cold >= need_cold` and set `cas_issued = true` for handoff CAS.
    IssueHandoffCas {
        writer_epoch: u64,
        old_peer: PeerSnap,
        new_peer: PeerSnap,
        cold: u64,
        need_cold: u64,
    },
    /// Handoff CAS succeeded and writer transitioned to `Ctrl::Attached { new_peer }`.
    LandHandoffCas { writer_epoch: u64, old_peer: PeerSnap, new_peer: PeerSnap },
    /// Writer detected backup failure (or no replacement during drain) and entered `Failover`.
    DetectBackupFailed { writer_epoch: u64, old_peer: PeerSnap, max_peer_acked: u64 },
    /// Failover cleared `<C>head.wal_peer = None` and entered `Ctrl::Detached`.
    FinishFailover { writer_epoch: u64, old_peer: PeerSnap, cold: u64, head_peer: Option<PeerSnap> },
    /// Clean writer shutdown started (`closing = true` while `Attached`).
    StartDetach { writer_epoch: u64, committed: u64, max_peer_acked: u64 },
    /// Clean writer shutdown cleared `<C>head.wal_peer = None`.
    FinishDetach { writer_epoch: u64, cold: u64, head_peer: Option<PeerSnap> },
    /// Backup host dropped its replica for `(cell, writer_epoch)`.
    DropReplica { backup_host: u64, backup_inc: WalId, writer_epoch: u64, is_sweep: bool },
    /// Simulated host crashed and lost process-scoped NVMe state.
    CrashHost { crashed_host: u64 },
    /// Operator declared `backup_inc` permanently lost (`lost-wal-volumes/<id>`).
    DeclarePeerLoss { backup_inc: WalId },
}

/// Returns the numeric host identity for the current execution context.
#[inline(always)]
pub fn current_host_id() -> u64 {
    #[cfg(all(
        feature = "full",
        falsim_cov,
        target_os = "linux",
        not(any(test, feature = "testing"))
    ))]
    {
        falsim::host_id()
    }
    #[cfg(all(
        feature = "full",
        not(all(falsim_cov, target_os = "linux", not(any(test, feature = "testing"))))
    ))]
    {
        node_local::current_node_id()
    }
    #[cfg(not(feature = "full"))]
    {
        0
    }
}

/// No-op in production and `keyless-gc` builds so LLVM eliminates event closures completely.
#[cfg(not(any(
    all(feature = "full", any(test, feature = "testing")),
    all(feature = "full", falsim_cov, target_os = "linux")
)))]
#[inline(always)]
pub fn emit_peer_wal(_make: impl FnOnce() -> PeerWalEvent) {}

/// Linux `--config=falsim*` Peer WAL trace streaming sink.
///
/// Inactive (zero allocations/syscalls) unless `CLADEFS_PEER_WAL_TRACE_ADDR` is explicitly set in
/// the guest daemon environment. Never compiled into production builds.
#[cfg(all(feature = "full", falsim_cov, target_os = "linux", not(any(test, feature = "testing"))))]
mod falsim {
    use super::{PeerWalEvent, PeerWalTraceEnvelope};
    use std::collections::VecDeque;
    use std::io::Write as _;
    use std::net::{SocketAddr, TcpStream};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{LazyLock, Mutex};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    const MAX_PENDING_LINES: usize = 4096;

    // Per-process Falsim host ID configured by the cluster spec (`1`, `2`, `3`, ...).
    static HOST_ID: LazyLock<u64> = LazyLock::new(|| {
        std::env::var("CLADEFS_FALSIM_HOST_ID")
            .ok() // Absent when trace streaming is unused; default to 0.
            .and_then(|raw| raw.trim().parse::<u64>().ok()) // Non-numeric defaults to 0.
            .unwrap_or(0)
    });

    // Per-process Falsim driver trace collector address (`None` when tracing is disabled).
    static TRACE_ADDR: LazyLock<Option<SocketAddr>> = LazyLock::new(|| {
        std::env::var("CLADEFS_PEER_WAL_TRACE_ADDR")
            .ok() // Absent in all non-trace Falsim runs.
            .and_then(|raw| raw.trim().parse::<SocketAddr>().ok()) // Invalid address disables tracing.
    });

    // Per-process monotonic sequence number breaking ties within the same virtual nanosecond.
    static NEXT_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TraceSink {
        stream: Option<TcpStream>,
        pending: VecDeque<Vec<u8>>,
    }

    // Per-process TCP sink and bounded boot-time queue for Falsim Peer WAL trace events.
    static SINK: LazyLock<Mutex<TraceSink>> =
        LazyLock::new(|| Mutex::new(TraceSink { stream: None, pending: VecDeque::new() }));

    pub fn host_id() -> u64 {
        *HOST_ID
    }

    fn flush_sink(addr: SocketAddr, sink: &mut TraceSink) {
        if sink.pending.is_empty() {
            return;
        }
        if sink.stream.is_none() {
            let timeout = Duration::from_millis(100);
            if let Ok(stream) = TcpStream::connect_timeout(&addr, timeout) {
                // Best-effort low-latency TCP options on trace socket.
                let _ = stream.set_nodelay(true);
                // Best-effort bounded write timeout so trace I/O never stalls daemon tasks.
                let _ = stream.set_write_timeout(Some(timeout));
                sink.stream = Some(stream);
            } else {
                return;
            }
        }
        while let Some(front) = sink.pending.front() {
            let Some(stream) = sink.stream.as_mut() else {
                break;
            };
            if stream.write_all(front).is_err() {
                sink.stream = None;
                break;
            }
            sink.pending.pop_front();
        }
    }

    pub fn emit_peer_wal(make: impl FnOnce() -> PeerWalEvent) {
        let Some(addr) = *TRACE_ADDR else {
            return;
        };
        // Falsim guest virtual clock shared across VMs for cross-host causal trace ordering.
        let ts_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
        let envelope = PeerWalTraceEnvelope { ts_ns, seq, event: make() };
        let Ok(mut line) = serde_json::to_vec(&envelope) else {
            return;
        };
        line.push(b'\n');
        let mut sink = SINK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if sink.pending.len() >= MAX_PENDING_LINES {
            sink.pending.pop_front();
        }
        sink.pending.push_back(line);
        flush_sink(addr, &mut sink);
    }
}

#[cfg(all(
    feature = "full",
    falsim_cov,
    target_os = "linux",
    not(any(test, feature = "testing"))
))]
pub use falsim::emit_peer_wal;

#[cfg(all(feature = "full", any(test, feature = "testing")))]
mod active {
    use super::PeerWalEvent;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    type Subscription = (u64, Arc<Mutex<Vec<PeerWalEvent>>>);

    /// Process-wide test-only counter of active trace recorders; acquire load avoids locking when
    /// tracing is off, and entries in `RECORDERS` are keyed per madsim runtime ID.
    static ACTIVE_RECORDERS: AtomicUsize = AtomicUsize::new(0);

    /// Process-wide test-only monotonic subscription ID so overlapping recorders in the same
    /// scope (e.g. concurrent non-madsim tests) keep independent buffers and never erase one
    /// another on start or drop.
    static NEXT_RECORDER_ID: AtomicU64 = AtomicU64::new(1);

    /// Process-wide test-only trace map keyed per madsim runtime ID (`None` outside madsim) so
    /// parallel simulated tests never mix traces and each guard removes only its own subscription.
    static RECORDERS: OnceLock<Mutex<HashMap<Option<u64>, Vec<Subscription>>>> = OnceLock::new();

    fn recorders() -> &'static Mutex<HashMap<Option<u64>, Vec<Subscription>>> {
        RECORDERS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn current_scope() -> Option<u64> {
        #[cfg(madsim)]
        {
            node_local::runtime_id()
        }
        #[cfg(not(madsim))]
        {
            None
        }
    }

    /// Records an event if one or more [`PeerWalRecorder`]s are active for the current simulation
    /// runtime.
    pub fn emit_peer_wal(make: impl FnOnce() -> PeerWalEvent) {
        if ACTIVE_RECORDERS.load(Ordering::Acquire) == 0 {
            return;
        }
        let scope = current_scope();
        let subs: Vec<Arc<Mutex<Vec<PeerWalEvent>>>> = {
            let map = recorders().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            match map.get(&scope) {
                Some(list) if !list.is_empty() => {
                    list.iter().map(|(_, buf)| Arc::clone(buf)).collect()
                }
                _ => return,
            }
        };
        let ev = make();
        if subs.len() == 1 {
            subs[0].lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(ev);
        } else {
            for buf in subs {
                buf.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(ev.clone());
            }
        }
    }

    /// RAII guard that enables Peer WAL trace recording for the current simulation runtime and
    /// removes only its own subscription on drop.
    pub struct PeerWalRecorder {
        scope: Option<u64>,
        id: u64,
        buf: Arc<Mutex<Vec<PeerWalEvent>>>,
    }

    impl PeerWalRecorder {
        pub fn start() -> Self {
            let scope = current_scope();
            let id = NEXT_RECORDER_ID.fetch_add(1, Ordering::Relaxed);
            let buf = Arc::new(Mutex::new(Vec::new()));
            let mut map = recorders().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            map.entry(scope).or_default().push((id, Arc::clone(&buf)));
            ACTIVE_RECORDERS.fetch_add(1, Ordering::Release);
            Self { scope, id, buf }
        }

        pub fn snapshot(&self) -> Vec<PeerWalEvent> {
            self.buf.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
        }

        pub fn drain(&self) -> Vec<PeerWalEvent> {
            std::mem::take(&mut *self.buf.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
        }
    }

    impl Drop for PeerWalRecorder {
        fn drop(&mut self) {
            let mut map = recorders().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(list) = map.get_mut(&self.scope) {
                let before = list.len();
                list.retain(|(id, _)| *id != self.id);
                if list.len() < before {
                    ACTIVE_RECORDERS.fetch_sub(1, Ordering::Release);
                }
                if list.is_empty() {
                    map.remove(&self.scope);
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::spec_trace::PeerWalEventKind;

        #[test]
        fn overlapping_recorders_stay_independent() {
            let a = PeerWalRecorder::start();
            emit_peer_wal(|| PeerWalEvent {
                cell: None,
                host: 1,
                kind: PeerWalEventKind::CrashHost { crashed_host: 1 },
            });
            let b = PeerWalRecorder::start();
            emit_peer_wal(|| PeerWalEvent {
                cell: None,
                host: 2,
                kind: PeerWalEventKind::CrashHost { crashed_host: 2 },
            });
            assert_eq!(a.snapshot().len(), 2);
            assert_eq!(b.snapshot().len(), 1);
            drop(a);
            emit_peer_wal(|| PeerWalEvent {
                cell: None,
                host: 3,
                kind: PeerWalEventKind::CrashHost { crashed_host: 3 },
            });
            assert_eq!(b.snapshot().len(), 2);
        }
    }
}

#[cfg(all(feature = "full", any(test, feature = "testing")))]
pub use active::{PeerWalRecorder, emit_peer_wal};
