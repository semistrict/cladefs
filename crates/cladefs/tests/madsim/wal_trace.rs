// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Specular-style trace validation for `spec_models::peer_wal` against real `cladefsd` /
//! `local_cell` / `bucket_cell` executions under deterministic `madsim`.
//!
//! Each scenario runs real daemons (no mocks), records real post-state snapshots via
//! `bucket_cell::spec_trace::PeerWalRecorder`, normalizes host/incarnation/epoch/commit IDs into
//! `PeerWalModel`'s domain, and validates every transition and safety invariant with
//! `spec_models::peer_wal_trace::validate_peer_wal_trace`.

use super::*;
use bucket_cell::faults::Odds;
use bucket_cell::layout::CellId;
use bucket_cell::object_bucket::ObjectBucket;
use bucket_cell::spec_trace::{PeerSnap, PeerWalEvent, PeerWalEventKind, PeerWalRecorder};
use cladefs::cladefsd::control::proto::{
    CellKind, CreateCellRequest, DropCellRequest, FsyncLevel, SyncCellRequest,
};
use spec_models::peer_wal::{Action, PeerRef, Rules as ModelRules, State};
use spec_models::peer_wal_trace::{
    PEER_WAL_CORE_ACTIONS, PeerWalTraceAdapter, PeerWalTraceEvent, validate_peer_wal_trace,
};
use spec_models::trace::{AttemptFailure, TraceCoverage, TraceReport};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

/// Normalizes a raw `madsim` Peer WAL trace for a single `cell` into `PeerWalTraceEvent`s.
fn normalize_cell_trace(
    raw: &[PeerWalEvent],
    cell: CellId,
    host_nodes: &[madsim::task::NodeId],
) -> Vec<PeerWalTraceEvent> {
    let mut node_to_host: HashMap<u64, u8> = HashMap::new();
    for (i, &nid) in host_nodes.iter().enumerate() {
        node_to_host.insert(node_local::node_id_u64(nid), (i + 1) as u8);
    }

    // Strictly order-preserving dense commit sequence mapping for this cell (`0 -> 0`, observed
    // `LocalCommit` sequences in ascending raw order -> `1..=N`, unknown non-zero values ->
    // `u8::MAX` so fabricated/out-of-range values fail post-state validation rather than silently
    // clamping to a prior commit).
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
            PeerWalEventKind::LocalCommit { writer_epoch, seq, .. } => {
                record_epoch(*writer_epoch);
                if *seq > 0 {
                    raw_commits.insert(*seq);
                }
            }
            PeerWalEventKind::Take { head_epoch, head_peer, .. } => {
                record_epoch(*head_epoch);
                if let Some(p) = head_peer {
                    record_epoch(p.epoch);
                }
            }
            PeerWalEventKind::FenceAndRead { writer_epoch, promised_epoch, .. } => {
                record_epoch(*writer_epoch);
                record_epoch(*promised_epoch);
            }
            PeerWalEventKind::UploadToS3 { writer_epoch, .. }
            | PeerWalEventKind::PeerAppend { writer_epoch, .. }
            | PeerWalEventKind::FailHandoffNewAppend { writer_epoch, .. }
            | PeerWalEventKind::AckViaPeer { writer_epoch, .. }
            | PeerWalEventKind::AckViaS3 { writer_epoch, .. }
            | PeerWalEventKind::StartDetach { writer_epoch, .. }
            | PeerWalEventKind::SendDropReplica { writer_epoch, .. }
            | PeerWalEventKind::DropReplica { writer_epoch, .. } => {
                record_epoch(*writer_epoch);
            }
            PeerWalEventKind::FinishRecovery { writer_epoch, old_peer, head_peer, .. }
            | PeerWalEventKind::FinishFailover { writer_epoch, old_peer, head_peer, .. } => {
                record_epoch(*writer_epoch);
                record_epoch(old_peer.epoch);
                if let Some(p) = head_peer {
                    record_epoch(p.epoch);
                }
            }
            PeerWalEventKind::FinishDetach { writer_epoch, head_peer, .. } => {
                record_epoch(*writer_epoch);
                if let Some(p) = head_peer {
                    record_epoch(p.epoch);
                }
            }
            PeerWalEventKind::StartAttach { writer_epoch, target, .. }
            | PeerWalEventKind::IssueAttachCas { writer_epoch, target } => {
                record_epoch(*writer_epoch);
                record_epoch(target.epoch);
            }
            PeerWalEventKind::LandAttachCas { writer_epoch, peer } => {
                record_epoch(*writer_epoch);
                record_epoch(peer.epoch);
            }
            PeerWalEventKind::StartHandoff { writer_epoch, old_peer, new_peer, .. }
            | PeerWalEventKind::IssueHandoffCas { writer_epoch, old_peer, new_peer, .. }
            | PeerWalEventKind::LandHandoffCas { writer_epoch, old_peer, new_peer } => {
                record_epoch(*writer_epoch);
                record_epoch(old_peer.epoch);
                record_epoch(new_peer.epoch);
            }
            PeerWalEventKind::DetectBackupFailed { writer_epoch, old_peer, .. } => {
                record_epoch(*writer_epoch);
                record_epoch(old_peer.epoch);
            }
            PeerWalEventKind::RegisterHost { .. }
            | PeerWalEventKind::StartBackupDrain { .. }
            | PeerWalEventKind::CrashHost { .. }
            | PeerWalEventKind::DeclarePeerLoss { .. } => {}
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

    // Order-preserving epoch mapping: sorting raw epochs ensures a decreasing raw epoch remains
    // decreasing after projection and cannot be disguised as monotonic.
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

    // Track per-host incarnation counter and whether a host currently holds writer or replica
    // state for `cell` (strictly for filtering host-wide events like `CrashHost` and
    // `StartBackupDrain`, never for deriving post-state fields).
    let mut host_inc = [1u8; 3];
    let mut inc_map: HashMap<bucket_cell::layout::WalId, (u8, u8)> = HashMap::new();
    let mut send_drops: HashMap<u64, (u64, bucket_cell::layout::WalId)> = HashMap::new();
    let mut matched_drops: HashSet<u64> = HashSet::new();
    let mut has_writer = [false; 3];
    let mut has_replica = [false; 3];
    let mut out = Vec::new();

    let map_peer = |peer: &PeerSnap,
                    inc_map: &HashMap<bucket_cell::layout::WalId, (u8, u8)>,
                    map_epoch: &dyn Fn(u64) -> u8|
     -> PeerRef {
        let &(host, inc) = inc_map.get(&peer.incarnation).unwrap_or_else(|| {
            panic!("unknown peer incarnation {:?} ({})", peer.incarnation, peer.addr)
        });
        PeerRef { epoch: map_epoch(peer.epoch), host, inc }
    };

    for ev in raw {
        match &ev.kind {
            PeerWalEventKind::RegisterHost { incarnation } => {
                if let Some(&h) = node_to_host.get(&ev.host) {
                    inc_map.insert(*incarnation, (h, host_inc[(h - 1) as usize]));
                }
            }
            PeerWalEventKind::CrashHost { crashed_host } => {
                if let Some(&h) = node_to_host.get(crashed_host) {
                    let i = (h - 1) as usize;
                    if has_writer[i] || has_replica[i] {
                        out.push(PeerWalTraceEvent::CrashHost { host: h });
                        has_writer[i] = false;
                        has_replica[i] = false;
                        host_inc[i] += 1;
                    }
                }
            }
            PeerWalEventKind::StartBackupDrain { backup_host, .. } => {
                if let Some(&b) = node_to_host.get(backup_host)
                    && has_replica[(b - 1) as usize]
                {
                    out.push(PeerWalTraceEvent::StartBackupDrain { backup_host: b });
                }
            }
            PeerWalEventKind::DeclarePeerLoss { backup_inc } => {
                if let Some(&(backup_host, backup_inc)) = inc_map.get(backup_inc) {
                    out.push(PeerWalTraceEvent::DeclarePeerLoss { backup_host, backup_inc });
                }
            }
            kind if ev.cell == Some(cell) => match kind {
                PeerWalEventKind::Take { head_epoch, head_peer, as_orphan_drain, forced_lost } => {
                    let Some(&host) = node_to_host.get(&ev.host) else { continue };
                    let head_epoch = map_epoch(*head_epoch);
                    let head_peer = head_peer.as_ref().map(|p| map_peer(p, &inc_map, &map_epoch));
                    has_writer[(host - 1) as usize] = true;
                    out.push(PeerWalTraceEvent::Take {
                        host,
                        head_epoch,
                        head_peer,
                        as_orphan_drain: *as_orphan_drain,
                        forced_lost: *forced_lost,
                    });
                }
                PeerWalEventKind::FenceAndRead {
                    backup_host,
                    backup_inc,
                    writer_epoch,
                    promised_epoch,
                    replica_end,
                } => {
                    let Some(&bh) = node_to_host.get(backup_host) else { continue };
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
                PeerWalEventKind::UploadToS3 { writer_epoch, cold } => {
                    let c = map_seq(*cold);
                    if c == 0 {
                        continue;
                    }
                    let Some(&host) = node_to_host.get(&ev.host) else { continue };
                    out.push(PeerWalTraceEvent::UploadToS3 {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        cold: c,
                    });
                }
                PeerWalEventKind::FinishRecovery {
                    writer_epoch,
                    old_peer,
                    orphan_drain,
                    cold,
                    head_peer,
                } => {
                    let Some(&host) = node_to_host.get(&ev.host) else { continue };
                    let old_peer = map_peer(old_peer, &inc_map, &map_epoch);
                    let head_peer = head_peer.as_ref().map(|p| map_peer(p, &inc_map, &map_epoch));
                    has_replica[(old_peer.host - 1) as usize] = false;
                    if *orphan_drain {
                        has_writer[(host - 1) as usize] = false;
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
                PeerWalEventKind::StartAttach { writer_epoch, target, .. } => {
                    let Some(&host) = node_to_host.get(&ev.host) else { continue };
                    let target = map_peer(target, &inc_map, &map_epoch);
                    has_replica[(target.host - 1) as usize] = true;
                    out.push(PeerWalTraceEvent::StartAttach {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        target,
                    });
                }
                PeerWalEventKind::IssueAttachCas { writer_epoch, target } => {
                    let Some(&host) = node_to_host.get(&ev.host) else { continue };
                    let target = map_peer(target, &inc_map, &map_epoch);
                    out.push(PeerWalTraceEvent::IssueAttachCas {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        target,
                    });
                }
                PeerWalEventKind::LandAttachCas { writer_epoch, peer } => {
                    let Some(&host) = node_to_host.get(&ev.host) else { continue };
                    let peer = map_peer(peer, &inc_map, &map_epoch);
                    out.push(PeerWalTraceEvent::LandAttachCas {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        peer,
                    });
                }
                PeerWalEventKind::LocalCommit { writer_epoch, seq, mid_segment } => {
                    let Some(&host) = node_to_host.get(&ev.host) else { continue };
                    out.push(PeerWalTraceEvent::LocalCommit {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        seq: map_seq(*seq),
                        mid_segment: *mid_segment,
                    });
                }
                PeerWalEventKind::PeerAppend {
                    backup_host,
                    backup_inc,
                    writer_epoch,
                    seq,
                    replica_end,
                } => {
                    let Some(&bh) = node_to_host.get(backup_host) else { continue };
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
                PeerWalEventKind::FailHandoffNewAppend { writer_epoch, seq, need_cold } => {
                    let Some(&host) = node_to_host.get(&ev.host) else { continue };
                    out.push(PeerWalTraceEvent::FailHandoffNewAppend {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        seq: map_seq(*seq),
                        need_cold: map_seq(*need_cold),
                    });
                }
                PeerWalEventKind::AckViaPeer { writer_epoch, seq, max_peer_acked, acked } => {
                    let Some(&host) = node_to_host.get(&ev.host) else { continue };
                    out.push(PeerWalTraceEvent::AckViaPeer {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        seq: map_seq(*seq),
                        max_peer_acked: map_seq(*max_peer_acked),
                        acked: map_seq(*acked),
                    });
                }
                PeerWalEventKind::AckViaS3 { writer_epoch, seq, cold, acked } => {
                    let Some(&host) = node_to_host.get(&ev.host) else { continue };
                    out.push(PeerWalTraceEvent::AckViaS3 {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        seq: map_seq(*seq),
                        cold: map_seq(*cold),
                        acked: map_seq(*acked),
                    });
                }
                PeerWalEventKind::StartHandoff {
                    writer_epoch,
                    old_peer,
                    new_peer,
                    watermark,
                    need_cold,
                } => {
                    let Some(&host) = node_to_host.get(&ev.host) else { continue };
                    let old_peer = map_peer(old_peer, &inc_map, &map_epoch);
                    let new_peer = map_peer(new_peer, &inc_map, &map_epoch);
                    has_replica[(new_peer.host - 1) as usize] = true;
                    let nc = map_seq(*need_cold);
                    // Validate raw successor relation before projecting to dense commit IDs so
                    // sparse commit IDs cannot mask a wrong watermark as the next dense commit.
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
                PeerWalEventKind::IssueHandoffCas {
                    writer_epoch,
                    old_peer,
                    new_peer,
                    cold,
                    need_cold,
                } => {
                    let Some(&host) = node_to_host.get(&ev.host) else { continue };
                    let old_peer = map_peer(old_peer, &inc_map, &map_epoch);
                    let new_peer = map_peer(new_peer, &inc_map, &map_epoch);
                    out.push(PeerWalTraceEvent::IssueHandoffCas {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        old_peer,
                        new_peer,
                        cold: map_seq(*cold),
                        need_cold: map_seq(*need_cold),
                    });
                }
                PeerWalEventKind::LandHandoffCas { writer_epoch, old_peer, new_peer } => {
                    let Some(&host) = node_to_host.get(&ev.host) else { continue };
                    let old_peer = map_peer(old_peer, &inc_map, &map_epoch);
                    let new_peer = map_peer(new_peer, &inc_map, &map_epoch);
                    has_replica[(old_peer.host - 1) as usize] = false;
                    out.push(PeerWalTraceEvent::LandHandoffCas {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        old_peer,
                        new_peer,
                    });
                }
                PeerWalEventKind::DetectBackupFailed { writer_epoch, old_peer, max_peer_acked } => {
                    let Some(&host) = node_to_host.get(&ev.host) else { continue };
                    let old_peer = map_peer(old_peer, &inc_map, &map_epoch);
                    out.push(PeerWalTraceEvent::DetectBackupFailed {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        old_peer,
                        max_peer_acked: map_seq(*max_peer_acked),
                    });
                }
                PeerWalEventKind::FinishFailover { writer_epoch, old_peer, cold, head_peer } => {
                    let Some(&host) = node_to_host.get(&ev.host) else { continue };
                    let old_peer = map_peer(old_peer, &inc_map, &map_epoch);
                    let head_peer = head_peer.as_ref().map(|p| map_peer(p, &inc_map, &map_epoch));
                    out.push(PeerWalTraceEvent::FinishFailover {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        old_peer,
                        cold: map_seq(*cold),
                        head_peer,
                    });
                }
                PeerWalEventKind::StartDetach { writer_epoch, committed, max_peer_acked } => {
                    let Some(&host) = node_to_host.get(&ev.host) else { continue };
                    out.push(PeerWalTraceEvent::StartDetach {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        committed: map_seq(*committed),
                        max_peer_acked: map_seq(*max_peer_acked),
                    });
                }
                PeerWalEventKind::FinishDetach { writer_epoch, cold, head_peer } => {
                    let Some(&host) = node_to_host.get(&ev.host) else { continue };
                    let head_peer = head_peer.as_ref().map(|p| map_peer(p, &inc_map, &map_epoch));
                    has_writer[(host - 1) as usize] = false;
                    out.push(PeerWalTraceEvent::FinishDetach {
                        host,
                        writer_epoch: map_epoch(*writer_epoch),
                        cold: map_seq(*cold),
                        head_peer,
                    });
                }
                PeerWalEventKind::SendDropReplica { backup_inc, writer_epoch, drop_id } => {
                    let Some(&host) = node_to_host.get(&ev.host) else { continue };
                    assert!(*drop_id != 0, "SendDropReplica must carry non-zero drop_id");
                    assert!(
                        send_drops.insert(*drop_id, (*writer_epoch, *backup_inc)).is_none(),
                        "duplicate SendDropReplica drop_id={drop_id}"
                    );
                    let &(backup_host, b_inc) = inc_map.get(backup_inc).unwrap_or_else(|| {
                        panic!("SendDropReplica unknown backup incarnation {backup_inc:?}")
                    });
                    out.push(PeerWalTraceEvent::SendDropReplica {
                        host,
                        backup_host,
                        backup_inc: b_inc,
                        writer_epoch: map_epoch(*writer_epoch),
                    });
                }
                PeerWalEventKind::DropReplica {
                    backup_host,
                    backup_inc,
                    writer_epoch,
                    is_sweep,
                    drop_id,
                } => {
                    let Some(&b) = node_to_host.get(backup_host) else { continue };
                    let b_inc = match inc_map.get(backup_inc) {
                        Some(&(reg_host, inc)) if reg_host == b => {
                            has_replica[(b - 1) as usize] = false;
                            inc
                        }
                        _ => u8::MAX,
                    };
                    let epoch = map_epoch(*writer_epoch);
                    if *is_sweep {
                        assert!(
                            drop_id.is_none(),
                            "SweepReplica must not carry drop_id={drop_id:?}"
                        );
                        out.push(PeerWalTraceEvent::SweepReplica {
                            backup_host: b,
                            backup_inc: b_inc,
                            writer_epoch: epoch,
                        });
                    } else {
                        let did =
                            drop_id.expect("explicit non-sweep DropReplica must carry a drop_id");
                        assert!(did != 0, "non-sweep DropReplica drop_id must be non-zero");
                        assert!(
                            matched_drops.insert(did),
                            "duplicate DropReplica for drop_id={did}"
                        );
                        let &(send_epoch, send_inc) = send_drops.get(&did).unwrap_or_else(|| {
                            panic!("uncorrelated DropReplica drop_id={did} without SendDropReplica")
                        });
                        assert_eq!(
                            (send_epoch, send_inc),
                            (*writer_epoch, *backup_inc),
                            "DropReplica drop_id={did} metadata mismatch"
                        );
                        out.push(PeerWalTraceEvent::DropReplica {
                            backup_host: b,
                            backup_inc: b_inc,
                            writer_epoch: epoch,
                        });
                    }
                }
                PeerWalEventKind::RegisterHost { .. }
                | PeerWalEventKind::CrashHost { .. }
                | PeerWalEventKind::StartBackupDrain { .. }
                | PeerWalEventKind::DeclarePeerLoss { .. } => {}
            },
            _ => {}
        }
    }
    out
}

async fn create_wal_cell(mgr: &madsim::runtime::NodeHandle) -> u64 {
    mgr.spawn(async move {
        let mut c = connect(1).await;
        let cell = c
            .create_cell(CreateCellRequest {
                tenant: 0,
                cell: 0,
                capacity: 64 << 20,
                kind: CellKind::Disk as i32,
                token: Some(1),
                fsync: FsyncLevel::Wal as i32,
                ..Default::default()
            })
            .await
            .unwrap()
            .into_inner()
            .cell;
        c.sync_cell(SyncCellRequest { tenant: 0, cell }).await.unwrap();
        cell
    })
    .await
    .unwrap()
}

async fn take_cell_on(host: u8, cell: u64, token: u64) -> Result<(), tonic::Status> {
    let mut client = connect(host).await;
    let req = CreateCellRequest {
        tenant: 0,
        cell,
        capacity: 64 << 20,
        kind: CellKind::Disk as i32,
        token: Some(token),
        fsync: FsyncLevel::Wal as i32,
        ..Default::default()
    };
    for _ in 0..40 {
        match client.create_cell(req.clone()).await {
            Ok(_) => return Ok(()),
            Err(status) if status.code() == tonic::Code::AlreadyExists => {
                let _ = client.drop_cell(DropCellRequest { tenant: 0, cell }).await;
                madsim::time::sleep(Duration::from_millis(100)).await;
            }
            Err(status)
                if status.code() == tonic::Code::FailedPrecondition
                    && cladefs::cladefsd::control::errno(&status)
                        != Some(cladefs::Errno::EBUSY) =>
            {
                return Err(status);
            }
            Err(_) => madsim::time::sleep(Duration::from_millis(100)).await,
        }
    }
    Err(tonic::Status::deadline_exceeded("take timed out"))
}

async fn wait_wal_peer(bucket: &Arc<ObjectBucket>, cell: u64) -> bucket_cell::layout::WalPeer {
    let id = CellId { tenant: 0, id: cell };
    let bound = Bound::new(Duration::from_secs(10));
    loop {
        if let Ok(Some(h)) = bucket_cell::head::get(&**bucket, id).await
            && let Some(p) = h.wal_peer
        {
            return p;
        }
        assert!(!bound.passed(), "cell {cell} never attached a backup peer");
        madsim::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_wal_peer_cleared(bucket: &Arc<ObjectBucket>, cell: u64) {
    let id = CellId { tenant: 0, id: cell };
    let bound = Bound::new(Duration::from_secs(15));
    loop {
        if let Ok(Some(h)) = bucket_cell::head::get(&**bucket, id).await
            && h.wal_peer.is_none()
        {
            return;
        }
        assert!(!bound.passed(), "cell {cell} head.wal_peer did not clear");
        madsim::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn commit_one(g: &cladefs::cladefsd::guest::Guest, cell: u64, tag: u64) {
    let seq = g.next_sequence().await.unwrap();
    let bytes = block_of(tag, seq);
    g.write(cladefs::ExtentId { cell, sequence: seq }, 0, &bytes).await.unwrap();
    g.commit(cladefs::Commit::Ordered).await.unwrap();
}

async fn run_steady_state_and_clean_detach() -> TraceReport<State, Action> {
    let recorder = PeerWalRecorder::start();
    let (bucket, faults) = world();
    bucket_cell::buggify::disable();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peer_wal(2));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    mgr.spawn(async {
        let _ = connect(1).await;
        let _ = connect(2).await;
    })
    .await
    .unwrap();

    let cell = create_wal_cell(&mgr).await;
    let (attached_tx, attached_rx) = futures::channel::oneshot::channel();
    let (unblock_tx, unblock_rx) = futures::channel::oneshot::channel();
    let writer = nodes[0].spawn(async move {
        let g = guest().await;
        assert!(g.open_cell(CellId { tenant: 0, id: cell }).await.is_ok());
        commit_one(&g, cell, 1).await;
        attached_tx.send(()).unwrap();
        unblock_rx.await.unwrap();
        for i in 2..=4u64 {
            commit_one(&g, cell, i).await;
        }
        g.close();
    });

    attached_rx.await.unwrap();
    let _peer = wait_wal_peer(&bucket, cell).await;
    faults.set(Odds { fail_before: 1.0, ..Odds::NONE });
    unblock_tx.send(()).unwrap();
    writer.await.unwrap();

    faults.set(Odds::NONE);
    wait_wal_peer_cleared(&bucket, cell).await;

    let raw = recorder.snapshot();
    let node_ids: Vec<_> = nodes.iter().map(|n| n.id()).collect();
    let trace = normalize_cell_trace(&raw, CellId { tenant: 0, id: cell }, &node_ids);
    let report = validate_peer_wal_trace(ModelRules::ALL, &trace).unwrap_or_else(|err| {
        panic!("steady-state trace failed spec validation:\n{err}\ntrace={trace:#?}");
    });
    assert!(report.events_matched >= 10, "expected rich trace, got {}", report.events_matched);
    assert!(report.final_state.w_steady_peer_ack, "must witness steady-state peer ACK");
    report
}

/// When the guest of [`run_zero_pause_handoff`] closes its cell.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Closes {
    /// Once the drained peer is gone.
    Later,
    /// As soon as the hand-off's head write is issued, whatever the run's BUGGIFY sites hold back.
    AsIssued,
}

async fn run_zero_pause_handoff(closes: Closes) -> TraceReport<State, Action> {
    let recorder = PeerWalRecorder::start();
    let (bucket, faults) = world();
    match closes {
        Closes::Later => bucket_cell::buggify::disable(),
        // Its writer hears of it late, unless the run has BUGGIFY off.
        Closes::AsIssued => bucket_cell::buggify::force("peer_wal.named_unheard"),
    }
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(3, &bucket, Kept::peer_wal(3));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    mgr.spawn(async {
        for h in 1..=3 {
            let _ = connect(h).await;
        }
    })
    .await
    .unwrap();

    let cell = create_wal_cell(&mgr).await;
    let (attached_tx, attached_rx) = futures::channel::oneshot::channel();
    let (handoff_tx, handoff_rx) = futures::channel::oneshot::channel();
    let (during_done_tx, during_done_rx) = futures::channel::oneshot::channel();
    let (close_tx, close_rx) = futures::channel::oneshot::channel();

    let writer = nodes[0].spawn(async move {
        let g = guest().await;
        assert!(g.open_cell(CellId { tenant: 0, id: cell }).await.is_ok());
        commit_one(&g, cell, 10).await;
        attached_tx.send(()).unwrap();
        handoff_rx.await.unwrap();
        // Commits while S3 uploads are paused and `Ctrl::Handoff` is waiting on `need_cold`:
        // MUST be acknowledged via peer(s) during handoff (zero pause).
        for i in 11..=13u64 {
            commit_one(&g, cell, i).await;
        }
        during_done_tx.send(()).unwrap();
        close_rx.await.unwrap();
        g.close();
    });

    attached_rx.await.unwrap();
    let b1 = wait_wal_peer(&bucket, cell).await;
    let b1_idx = host_at(&b1.addr, 3).unwrap() as usize - 1;

    // Pause bucket uploads before initiating drain so `StartHandoff` waits on `need_cold` until
    // our overlapping commits are acknowledged through peer(s) during handoff.
    faults.set(Odds { fail_before: 1.0, ..Odds::NONE });
    let drain_id = nodes[b1_idx].id();
    let drain_task = nodes[b1_idx]
        .spawn(async move { daemon_on(drain_id).unwrap().drain(Duration::from_secs(60)).await });
    let bound = Bound::new(Duration::from_secs(10));
    loop {
        if recorder.snapshot().iter().any(|ev| {
            ev.cell == Some(CellId { tenant: 0, id: cell })
                && matches!(ev.kind, PeerWalEventKind::StartHandoff { .. })
        }) {
            break;
        }
        assert!(!bound.passed(), "handoff never started before timeout");
        madsim::time::sleep(Duration::from_millis(10)).await;
    }
    handoff_tx.send(()).unwrap();
    during_done_rx.await.unwrap();
    // Unblock S3 so `need_cold` uploads, handoff CAS lands, and B1 drain finishes cleanly.
    faults.set(Odds::NONE);
    if closes == Closes::AsIssued {
        let issued = || {
            recorder.snapshot().iter().any(|ev| {
                ev.cell == Some(CellId { tenant: 0, id: cell })
                    && matches!(ev.kind, PeerWalEventKind::IssueHandoffCas { .. })
            })
        };
        let bound = Bound::new(Duration::from_secs(30));
        while !issued() {
            assert!(!bound.passed(), "the hand-off's head write is never issued, {bound}");
            madsim::time::sleep(Duration::from_micros(100)).await;
        }
        close_tx.send(()).unwrap();
        drain_task.await.unwrap().unwrap();
    } else {
        drain_task.await.unwrap().unwrap();
        close_tx.send(()).unwrap();
    }
    writer.await.unwrap();
    wait_wal_peer_cleared(&bucket, cell).await;

    let raw = recorder.snapshot();
    let node_ids: Vec<_> = nodes.iter().map(|n| n.id()).collect();
    let trace = normalize_cell_trace(&raw, CellId { tenant: 0, id: cell }, &node_ids);
    let report = validate_peer_wal_trace(ModelRules::ALL, &trace).unwrap_or_else(|err| {
        panic!("handoff trace failed spec validation:\n{err}\ntrace={trace:#?}");
    });
    let mut cov = TraceCoverage::default();
    cov.record(&report, &PeerWalTraceAdapter);
    assert!(cov.observed_counts.contains_key("StartHandoff"));
    assert!(cov.observed_counts.contains_key("IssueHandoffCas"));
    assert!(cov.observed_counts.contains_key("LandHandoffCas"));
    assert!(
        report.final_state.w_zero_pause_handoff,
        "handoff pilot must witness a commit acknowledged during handoff"
    );
    report
}

async fn run_writer_crash_recovery() -> TraceReport<State, Action> {
    let recorder = PeerWalRecorder::start();
    let (bucket, faults) = world();
    bucket_cell::buggify::disable();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(3, &bucket, Kept::peer_wal(3));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    mgr.spawn(async {
        for h in 1..=3 {
            let _ = connect(h).await;
        }
    })
    .await
    .unwrap();

    let cell = create_wal_cell(&mgr).await;
    let (attached_tx, attached_rx) = futures::channel::oneshot::channel();
    let (tail_tx, tail_rx) = futures::channel::oneshot::channel();
    let (ready_tx, ready_rx) = futures::channel::oneshot::channel();
    let writer = nodes[0].spawn(async move {
        let g = guest().await;
        assert!(g.open_cell(CellId { tenant: 0, id: cell }).await.is_ok());
        commit_one(&g, cell, 20).await;
        attached_tx.send(()).unwrap();
        tail_rx.await.unwrap();
        commit_one(&g, cell, 21).await;
        ready_tx.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    attached_rx.await.unwrap();
    let b1 = wait_wal_peer(&bucket, cell).await;
    let b1_host = host_at(&b1.addr, 3).unwrap();
    let taker = if b1_host == 2 { 3 } else { 2 };

    faults.set(Odds { fail_before: 1.0, ..Odds::NONE });
    tail_tx.send(()).unwrap();
    ready_rx.await.unwrap();
    writer.abort();
    kill_down(nodes[0].id()).await;
    faults.set(Odds::NONE);

    mgr.spawn(async move { take_cell_on(taker, cell, 10).await.unwrap() }).await.unwrap();
    wait_wal_peer_cleared(&bucket, cell).await;

    let raw = recorder.snapshot();
    let node_ids: Vec<_> = nodes.iter().map(|n| n.id()).collect();
    let trace = normalize_cell_trace(&raw, CellId { tenant: 0, id: cell }, &node_ids);
    let report = validate_peer_wal_trace(ModelRules::ALL, &trace).unwrap_or_else(|err| {
        panic!("writer-crash recovery trace failed:\n{err}\ntrace={trace:#?}");
    });
    assert!(report.final_state.w_writer_crash_recovered);
    report
}

async fn run_backup_crash_failover() -> TraceReport<State, Action> {
    let recorder = PeerWalRecorder::start();
    let (bucket, faults) = world();
    bucket_cell::buggify::disable();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(3, &bucket, Kept::peer_wal(3));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    mgr.spawn(async {
        for h in 1..=3 {
            let _ = connect(h).await;
        }
    })
    .await
    .unwrap();

    let cell = create_wal_cell(&mgr).await;
    let (attached_tx, attached_rx) = futures::channel::oneshot::channel();
    let (after_kill_tx, after_kill_rx) = futures::channel::oneshot::channel();
    let writer = nodes[0].spawn(async move {
        let g = guest().await;
        assert!(g.open_cell(CellId { tenant: 0, id: cell }).await.is_ok());
        commit_one(&g, cell, 30).await;
        attached_tx.send(()).unwrap();
        after_kill_rx.await.unwrap();
        commit_one(&g, cell, 31).await;
        g.close();
    });
    attached_rx.await.unwrap();
    let b1 = wait_wal_peer(&bucket, cell).await;
    let b1_idx = host_at(&b1.addr, 3).unwrap() as usize - 1;
    kill_down(nodes[b1_idx].id()).await;
    after_kill_tx.send(()).unwrap();
    writer.await.unwrap();
    wait_wal_peer_cleared(&bucket, cell).await;

    let raw = recorder.snapshot();
    let node_ids: Vec<_> = nodes.iter().map(|n| n.id()).collect();
    let trace = normalize_cell_trace(&raw, CellId { tenant: 0, id: cell }, &node_ids);
    let report = validate_peer_wal_trace(ModelRules::ALL, &trace).unwrap_or_else(|err| {
        panic!("backup-crash failover trace failed:\n{err}\ntrace={trace:#?}");
    });
    assert!(report.final_state.w_backup_crash_failover);
    report
}

async fn run_double_loss_declare_and_force_recover() -> TraceReport<State, Action> {
    let recorder = PeerWalRecorder::start();
    let (bucket, faults) = world();
    bucket_cell::buggify::disable();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(3, &bucket, Kept::peer_wal(3));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    mgr.spawn(async {
        for h in 1..=3 {
            let _ = connect(h).await;
        }
    })
    .await
    .unwrap();

    let cell = create_wal_cell(&mgr).await;
    let (attached_tx, attached_rx) = futures::channel::oneshot::channel();
    let (tail_tx, tail_rx) = futures::channel::oneshot::channel();
    let (ready_tx, ready_rx) = futures::channel::oneshot::channel();
    let writer = nodes[0].spawn(async move {
        let g = guest().await;
        assert!(g.open_cell(CellId { tenant: 0, id: cell }).await.is_ok());
        commit_one(&g, cell, 40).await;
        attached_tx.send(()).unwrap();
        tail_rx.await.unwrap();
        commit_one(&g, cell, 41).await;
        ready_tx.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    attached_rx.await.unwrap();
    let b1 = wait_wal_peer(&bucket, cell).await;
    let b1_host = host_at(&b1.addr, 3).unwrap();
    let survivor = if b1_host == 2 { 3 } else { 2 };

    faults.set(Odds { fail_before: 1.0, ..Odds::NONE });
    tail_tx.send(()).unwrap();
    ready_rx.await.unwrap();
    writer.abort();
    kill_down(nodes[0].id()).await;
    kill_down(nodes[(b1_host - 1) as usize].id()).await;
    faults.set(Odds::NONE);

    bucket_cell::wal_loss::declare(&*bucket, b1.incarnation, "trace double loss").await.unwrap();
    mgr.spawn(async move { take_cell_on(survivor, cell, 20).await.unwrap() }).await.unwrap();
    // Commit one new block on the surviving host so the silent `ForceRecover` transition is
    // exercised before the new writer serves (`UploadToS3` + `AckViaS3` with no surviving peer).
    nodes[(survivor - 1) as usize]
        .spawn(async move {
            let g = guest().await;
            assert!(g.open_cell(CellId { tenant: 0, id: cell }).await.is_ok());
            commit_one(&g, cell, 42).await;
            g.close();
        })
        .await
        .unwrap();

    let raw = recorder.snapshot();
    let node_ids: Vec<_> = nodes.iter().map(|n| n.id()).collect();
    let trace = normalize_cell_trace(&raw, CellId { tenant: 0, id: cell }, &node_ids);
    let report = validate_peer_wal_trace(ModelRules::ALL, &trace).unwrap_or_else(|err| {
        panic!("double-loss trace failed:\n{err}\ntrace={trace:#?}");
    });
    assert!(report.final_state.w_double_loss_declared);
    report
}

async fn run_orphan_self_drain() -> TraceReport<State, Action> {
    let recorder = PeerWalRecorder::start();
    let (bucket, faults) = world();
    bucket_cell::buggify::disable();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peer_wal(2));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    mgr.spawn(async {
        let _ = connect(1).await;
        let _ = connect(2).await;
    })
    .await
    .unwrap();

    let cell = create_wal_cell(&mgr).await;
    let (attached_tx, attached_rx) = futures::channel::oneshot::channel();
    let (tail_tx, tail_rx) = futures::channel::oneshot::channel();
    let (ready_tx, ready_rx) = futures::channel::oneshot::channel();
    let writer = nodes[0].spawn(async move {
        let g = guest().await;
        assert!(g.open_cell(CellId { tenant: 0, id: cell }).await.is_ok());
        commit_one(&g, cell, 60).await;
        attached_tx.send(()).unwrap();
        tail_rx.await.unwrap();
        commit_one(&g, cell, 61).await;
        ready_tx.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    attached_rx.await.unwrap();
    let _peer = wait_wal_peer(&bucket, cell).await;
    faults.set(Odds { fail_before: 1.0, ..Odds::NONE });
    tail_tx.send(()).unwrap();
    ready_rx.await.unwrap();

    writer.abort();
    kill_down(nodes[0].id()).await;
    faults.set(Odds::NONE);

    let b1_id = nodes[1].id();
    nodes[1]
        .spawn(async move { daemon_on(b1_id).unwrap().drain(Duration::from_secs(60)).await })
        .await
        .unwrap()
        .unwrap();
    wait_wal_peer_cleared(&bucket, cell).await;

    let raw = recorder.snapshot();
    let node_ids: Vec<_> = nodes.iter().map(|n| n.id()).collect();
    let trace = normalize_cell_trace(&raw, CellId { tenant: 0, id: cell }, &node_ids);
    let report = validate_peer_wal_trace(ModelRules::ALL, &trace).unwrap_or_else(|err| {
        panic!("orphan self-drain trace failed:\n{err}\ntrace={trace:#?}");
    });
    assert!(report.final_state.w_orphan_self_drained);
    report
}

#[madsim::test]
async fn peer_wal_trace_steady_state_and_clean_detach() {
    let _ = run_steady_state_and_clean_detach().await;
}

#[madsim::test]
async fn peer_wal_trace_zero_pause_handoff() {
    let _ = run_zero_pause_handoff(Closes::Later).await;
}

/// A writer that closes once its hand-off's head write is issued may not give the new peer up as
/// though it never was.
#[madsim::test]
async fn peer_wal_trace_closing_as_a_handoff_is_issued() {
    let _ = run_zero_pause_handoff(Closes::AsIssued).await;
}

#[madsim::test]
async fn peer_wal_trace_writer_crash_recovery() {
    let _ = run_writer_crash_recovery().await;
}

#[madsim::test]
async fn peer_wal_trace_backup_crash_failover() {
    let _ = run_backup_crash_failover().await;
}

#[madsim::test]
async fn peer_wal_trace_orphan_self_drain() {
    let _ = run_orphan_self_drain().await;
}

#[madsim::test]
async fn peer_wal_trace_double_loss_declare_and_force_recover() {
    let _ = run_double_loss_declare_and_force_recover().await;
}

/// Runs the core Peer WAL trace scenarios in separate deterministic runtimes and asserts real
/// observed action coverage across `PEER_WAL_CORE_ACTIONS` (Specular `trace-coverage` discipline).
#[test]
fn peer_wal_trace_suite_coverage() {
    let mut coverage = TraceCoverage::default();
    let run =
        |seed: u64, fut: futures::future::LocalBoxFuture<'static, TraceReport<State, Action>>| {
            let rt = madsim::runtime::Runtime::with_seed_and_config(seed, Default::default());
            rt.block_on(fut)
        };
    coverage.record(&run(1, Box::pin(run_steady_state_and_clean_detach())), &PeerWalTraceAdapter);
    coverage.record(&run(2, Box::pin(run_zero_pause_handoff(Closes::Later))), &PeerWalTraceAdapter);
    coverage.record(&run(3, Box::pin(run_writer_crash_recovery())), &PeerWalTraceAdapter);
    coverage.record(&run(4, Box::pin(run_backup_crash_failover())), &PeerWalTraceAdapter);
    coverage.record(&run(5, Box::pin(run_orphan_self_drain())), &PeerWalTraceAdapter);
    coverage.record(
        &run(6, Box::pin(run_double_loss_declare_and_force_recover())),
        &PeerWalTraceAdapter,
    );
    let (covered, total, missing) = coverage.against(PEER_WAL_CORE_ACTIONS);
    eprintln!(
        "Peer WAL trace real coverage: {covered}/{total} ({:.1}%), observed={:?}, silent={:?}, missing={missing:?}",
        (covered as f64 / total as f64) * 100.0,
        coverage.observed_counts,
        coverage.silent_counts,
    );
    assert!(
        covered >= 18,
        "expected >=18 observed core Peer WAL actions covered, got {covered}/{total} (missing={missing:?})"
    );
}

/// Negative self-test: mutating `bucket_cell::Rules::wal_preserve_on_take = false` in real code
/// drops `<C>head.wal_peer` on takeover after a writer crash. Proves our trace validator has teeth:
/// 1. Against intact `PeerWalModel` (`Rules::ALL`), validation fails with `PostStateMismatch`.
/// 2. Against mutated `PeerWalModel` (`preserve_peer_on_take = false`), validation catches the
///    real code defect as `InvariantViolated("AckedNeverLost")`.
#[madsim::test]
async fn peer_wal_trace_rejects_broken_preserve_peer_on_take() {
    let recorder = PeerWalRecorder::start();
    let (bucket, faults) = world();
    bucket_cell::buggify::disable();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(3, &bucket, Kept::peer_wal(3));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    mgr.spawn(async {
        for h in 1..=3 {
            let _ = connect(h).await;
        }
    })
    .await
    .unwrap();

    let cell = create_wal_cell(&mgr).await;
    let (attached_tx, attached_rx) = futures::channel::oneshot::channel();
    let (tail_tx, tail_rx) = futures::channel::oneshot::channel();
    let (ready_tx, ready_rx) = futures::channel::oneshot::channel();
    let writer = nodes[0].spawn(async move {
        let g = guest().await;
        assert!(g.open_cell(CellId { tenant: 0, id: cell }).await.is_ok());
        commit_one(&g, cell, 50).await;
        attached_tx.send(()).unwrap();
        tail_rx.await.unwrap();
        commit_one(&g, cell, 51).await;
        ready_tx.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    attached_rx.await.unwrap();
    let b1 = wait_wal_peer(&bucket, cell).await;
    let b1_host = host_at(&b1.addr, 3).unwrap();
    let taker = if b1_host == 2 { 3 } else { 2 };

    faults.set(Odds { fail_before: 1.0, ..Odds::NONE });
    tail_tx.send(()).unwrap();
    ready_rx.await.unwrap();
    writer.abort();
    kill_down(nodes[0].id()).await;
    faults.set(Odds::NONE);

    // Inject the real protocol bug (`NoPreservePeerOnTake`) during takeover!
    let mut broken = bucket_cell::Rules::ALL;
    broken.wal_preserve_on_take = false;
    bucket_cell::set_rules(broken);
    let taken = mgr.spawn(async move { take_cell_on(taker, cell, 10).await }).await.unwrap();
    bucket_cell::set_rules(bucket_cell::Rules::ALL);
    taken.unwrap();

    let raw = recorder.snapshot();
    let node_ids: Vec<_> = nodes.iter().map(|n| n.id()).collect();
    let trace = normalize_cell_trace(&raw, CellId { tenant: 0, id: cell }, &node_ids);

    // 1. Intact model rejects the broken implementation trace on `Take` post-state (`head_peer`).
    let intact_err = validate_peer_wal_trace(ModelRules::ALL, &trace)
        .expect_err("intact model must reject broken wal_preserve_on_take=false trace");
    assert!(
        intact_err
            .failures
            .iter()
            .any(|f| matches!(f, AttemptFailure::PostStateMismatch { reason, .. } if reason.contains("head_peer"))),
        "expected PostStateMismatch on head_peer, got:\n{intact_err}"
    );

    // 2. Mutated model accepts the broken `Take` transition and flags `AckedNeverLost`!
    let mutated_rules = ModelRules { preserve_peer_on_take: false, ..ModelRules::ALL };
    let defect_err = validate_peer_wal_trace(mutated_rules, &trace)
        .expect_err("mutated model must catch AckedNeverLost violation on the broken trace");
    assert!(
        defect_err.failures.iter().any(|f| {
            matches!(f, AttemptFailure::InvariantViolated { property: "AckedNeverLost", .. })
        }),
        "expected InvariantViolated(AckedNeverLost), got:\n{defect_err}"
    );
}
