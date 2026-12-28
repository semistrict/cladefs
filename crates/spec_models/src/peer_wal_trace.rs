// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Trace validation adapter for [`crate::peer_wal::PeerWalModel`].
//!
//! Normalizes real implementation Peer WAL events (host IDs, incarnations, epochs, commit
//! sequences) into the bounded `1..=NUM_HOSTS` domain of [`PeerWalModel`] and validates every
//! observable post-state field against the model via [`crate::trace::check_trace`].

use crate::peer_wal::{
    Action, NUM_HOSTS, PeerCtrl, PeerRef, PeerWalModel, Rules, State, WriterPhase,
};
use crate::trace::{TraceAdapter, TraceMismatch, TraceReport, check_trace};

/// Code-counterpart actions of [`PeerWalModel`] tracked for trace coverage.
///
/// Excludes mutation-only (`DropReplica`) and synthetic/optional (`TrimPeer`, `LoseRecord`,
/// `AbortHandoff`) actions that are either disabled under intact rules or not triggered in
/// standard fault scenarios.
pub const PEER_WAL_CORE_ACTIONS: &[&str] = &[
    "Take",
    "FenceAndRead",
    "UploadRecovered",
    "FinishRecovery",
    "ForceRecover",
    "StartAttach",
    "IssueAttachCas",
    "LandAttachCas",
    "LocalCommit",
    "PeerAppend",
    "AckViaPeer",
    "UploadToS3",
    "AckViaS3",
    "StartBackupDrain",
    "StartHandoff",
    "IssueHandoffCas",
    "LandHandoffCas",
    "DetectBackupFailed",
    "FinishFailover",
    "StartDetach",
    "FinishDetach",
    "SweepReplica",
    "CrashHost",
    "DeclarePeerLoss",
];

/// Normalized single-cell Peer WAL trace event ready for [`PeerWalTraceAdapter`].
///
/// All host IDs are in `1..=NUM_HOSTS`, incarnations start at `1` and increment on crash,
/// epochs start at `1`, and commit sequences are dense `1..=8` (`0` = none).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PeerWalTraceEvent {
    Take {
        host: u8,
        head_epoch: u8,
        head_peer: Option<PeerRef>,
        as_orphan_drain: bool,
        forced_lost: bool,
    },
    FenceAndRead {
        backup_host: u8,
        backup_inc: u8,
        writer_epoch: u8,
        promised_epoch: u8,
        replica_end: u8,
    },
    UploadToS3 {
        host: u8,
        writer_epoch: u8,
        cold: u8,
    },
    FinishRecovery {
        host: u8,
        writer_epoch: u8,
        old_peer: PeerRef,
        orphan_drain: bool,
        cold: u8,
    },
    StartAttach {
        host: u8,
        writer_epoch: u8,
        target: PeerRef,
    },
    IssueAttachCas {
        host: u8,
        writer_epoch: u8,
        target: PeerRef,
    },
    LandAttachCas {
        host: u8,
        writer_epoch: u8,
        peer: PeerRef,
    },
    LocalCommit {
        host: u8,
        writer_epoch: u8,
        seq: u8,
        mid_segment: bool,
    },
    PeerAppend {
        backup_host: u8,
        backup_inc: u8,
        writer_epoch: u8,
        seq: u8,
        replica_end: u8,
    },
    FailHandoffNewAppend {
        host: u8,
        writer_epoch: u8,
        seq: u8,
        need_cold: u8,
    },
    AckViaPeer {
        host: u8,
        writer_epoch: u8,
        seq: u8,
        max_peer_acked: u8,
        acked: u8,
    },
    AckViaS3 {
        host: u8,
        writer_epoch: u8,
        seq: u8,
        cold: u8,
        acked: u8,
    },
    StartBackupDrain {
        backup_host: u8,
    },
    StartHandoff {
        host: u8,
        writer_epoch: u8,
        old_peer: PeerRef,
        new_peer: PeerRef,
        watermark: u8,
        need_cold: u8,
    },
    IssueHandoffCas {
        host: u8,
        writer_epoch: u8,
        old_peer: PeerRef,
        new_peer: PeerRef,
        cold: u8,
        need_cold: u8,
    },
    LandHandoffCas {
        host: u8,
        writer_epoch: u8,
        old_peer: PeerRef,
        new_peer: PeerRef,
    },
    DetectBackupFailed {
        host: u8,
        writer_epoch: u8,
        old_peer: PeerRef,
        max_peer_acked: u8,
    },
    FinishFailover {
        host: u8,
        writer_epoch: u8,
        old_peer: PeerRef,
        cold: u8,
    },
    StartDetach {
        host: u8,
        writer_epoch: u8,
        committed: u8,
        max_peer_acked: u8,
    },
    FinishDetach {
        host: u8,
        writer_epoch: u8,
        cold: u8,
    },
    SweepReplica {
        backup_host: u8,
    },
    CrashHost {
        host: u8,
    },
    DeclarePeerLoss {
        backup_host: u8,
        backup_inc: u8,
    },
}

/// Returns a [`PeerWalModel`] configured for trace validation with relaxed step budgets and
/// all protocol features enabled (`rules` defaults to `Rules::ALL`; pass a mutated `Rules` to
/// confirm trace validation catches broken code as an invariant violation).
pub fn trace_model(rules: Rules) -> PeerWalModel {
    PeerWalModel {
        max_commits: 8,
        max_epochs: 16,
        max_crashes: 16,
        allow_handoff: true,
        allow_mid_segment: true,
        allow_lost_records: false,
        allow_lost_drops: true,
        recovery_limit: 0,
        allow_failover: true,
        allow_orphan_drain: true,
        allow_double_loss: true,
        allow_moves: false,
        asks_again: false,
        track_witnesses: true,
        rules,
    }
}

/// Validates a normalized single-cell Peer WAL trace against [`PeerWalModel`].
pub fn validate_peer_wal_trace(
    rules: Rules,
    trace: &[PeerWalTraceEvent],
) -> Result<TraceReport<State, Action>, TraceMismatch<State, Action>> {
    let model = trace_model(rules);
    let adapter = PeerWalTraceAdapter;
    check_trace(&model, &adapter, trace)
}

#[inline]
const fn hidx(h: u8) -> usize {
    (h - 1) as usize
}

/// Stateright [`TraceAdapter`] for [`PeerWalModel`] with full observable post-state validation.
pub struct PeerWalTraceAdapter;

impl PeerWalTraceAdapter {
    /// Finds the host currently holding `writer_epoch` in `state`.
    fn writer_host_for_epoch(state: &State, writer_epoch: u8) -> Option<u8> {
        for h in 1..=(NUM_HOSTS as u8) {
            match state.writer[hidx(h)] {
                Some(
                    WriterPhase::Serving { epoch, .. } | WriterPhase::Recovering { epoch, .. },
                ) if epoch == writer_epoch => return Some(h),
                _ => {}
            }
        }
        None
    }
}

impl TraceAdapter<PeerWalModel> for PeerWalTraceAdapter {
    type Event = PeerWalTraceEvent;

    fn max_silent_per_event(&self) -> usize {
        // S3 can acknowledge a multi-commit segment in one batch while `allow_mid_segment`
        // advances `cold` by 1 per `UploadToS3` step (at most 8 commits in `held_mask: u8`).
        8
    }

    fn match_event(
        &self,
        _model: &PeerWalModel,
        state: &State,
        event: &Self::Event,
        candidates: &mut Vec<Action>,
    ) {
        match *event {
            PeerWalTraceEvent::Take { host, as_orphan_drain, .. } => {
                candidates.push(Action::Take { h: host, as_orphan_drain });
            }
            PeerWalTraceEvent::FenceAndRead { writer_epoch, .. } => {
                if let Some(h) = Self::writer_host_for_epoch(state, writer_epoch) {
                    candidates.push(Action::FenceAndRead { h });
                }
            }
            PeerWalTraceEvent::UploadToS3 { host, .. } => match state.writer[hidx(host)] {
                Some(WriterPhase::Recovering { .. }) => {
                    candidates.push(Action::UploadRecovered { h: host });
                }
                Some(WriterPhase::Serving { .. }) => {
                    candidates.push(Action::UploadToS3 { h: host });
                }
                None => {}
            },
            PeerWalTraceEvent::FinishRecovery { host, .. } => {
                candidates.push(Action::FinishRecovery { h: host, drop_lost: false });
                candidates.push(Action::FinishRecovery { h: host, drop_lost: true });
            }
            PeerWalTraceEvent::StartAttach { host, target, .. } => {
                candidates.push(Action::StartAttach { h: host, b: target.host });
            }
            PeerWalTraceEvent::IssueAttachCas { host, .. } => {
                candidates.push(Action::IssueAttachCas { h: host });
            }
            PeerWalTraceEvent::LandAttachCas { host, .. } => {
                candidates.push(Action::LandAttachCas { h: host });
            }
            PeerWalTraceEvent::LocalCommit { host, mid_segment, .. } => {
                candidates.push(Action::LocalCommit { h: host, mid_segment });
            }
            PeerWalTraceEvent::PeerAppend { backup_host, writer_epoch, seq, .. } => {
                if let Some(h) = Self::writer_host_for_epoch(state, writer_epoch) {
                    candidates.push(Action::PeerAppend { h, b: backup_host, seq });
                }
            }
            PeerWalTraceEvent::FailHandoffNewAppend { host, seq, .. } => {
                candidates.push(Action::FailHandoffNewAppend { h: host, seq });
            }
            PeerWalTraceEvent::AckViaPeer { host, seq, .. } => {
                candidates.push(Action::AckViaPeer { h: host, seq });
            }
            PeerWalTraceEvent::AckViaS3 { host, .. } => {
                candidates.push(Action::AckViaS3 { h: host });
            }
            PeerWalTraceEvent::StartBackupDrain { backup_host } => {
                candidates.push(Action::StartBackupDrain { b: backup_host });
            }
            PeerWalTraceEvent::StartHandoff { host, new_peer, .. } => {
                candidates.push(Action::StartHandoff { h: host, b2: new_peer.host });
            }
            PeerWalTraceEvent::IssueHandoffCas { host, .. } => {
                candidates.push(Action::IssueHandoffCas { h: host });
            }
            PeerWalTraceEvent::LandHandoffCas { host, .. } => {
                candidates.push(Action::LandHandoffCas { h: host });
            }
            PeerWalTraceEvent::DetectBackupFailed { host, .. } => {
                candidates.push(Action::DetectBackupFailed { h: host });
            }
            PeerWalTraceEvent::FinishFailover { host, .. } => {
                candidates.push(Action::FinishFailover { h: host });
            }
            PeerWalTraceEvent::StartDetach { host, .. } => {
                candidates.push(Action::StartDetach { h: host });
            }
            PeerWalTraceEvent::FinishDetach { host, .. } => {
                candidates.push(Action::FinishDetach { h: host, drop_lost: false });
                candidates.push(Action::FinishDetach { h: host, drop_lost: true });
            }
            PeerWalTraceEvent::SweepReplica { backup_host } => {
                candidates.push(Action::SweepReplica { b: backup_host });
            }
            PeerWalTraceEvent::CrashHost { host } => {
                candidates.push(Action::CrashHost { h: host });
            }
            PeerWalTraceEvent::DeclarePeerLoss { backup_host, backup_inc } => {
                candidates.push(Action::DeclarePeerLoss { b: backup_host, inc: backup_inc });
            }
        }
    }

    fn validate_post_state(
        &self,
        _model: &PeerWalModel,
        _prev: &State,
        _action: &Action,
        next: &State,
        event: &Self::Event,
    ) -> Result<(), String> {
        match *event {
            PeerWalTraceEvent::Take {
                host,
                head_epoch,
                head_peer,
                as_orphan_drain,
                forced_lost,
            } => {
                if next.head_epoch != head_epoch {
                    return Err(format!(
                        "Take head_epoch: model={} impl={head_epoch}",
                        next.head_epoch
                    ));
                }
                if !forced_lost && next.head_peer != head_peer {
                    return Err(format!(
                        "Take head_peer: model={:?} impl={head_peer:?}",
                        next.head_peer
                    ));
                }
                if forced_lost {
                    // Production `head::take` collapses `Take` + `ForceRecover` into one CAS when
                    // `peer_lost` is true, so impl reports `head_peer == None` while the model
                    // enters `Recovering` with `lost_peer` set and takes silent `ForceRecover` next.
                    if head_peer.is_some() {
                        return Err(format!(
                            "forced_lost Take expected impl head_peer=None, got {head_peer:?}"
                        ));
                    }
                    match next.writer[hidx(host)] {
                        Some(WriterPhase::Recovering { prev_peer, .. })
                            if next.lost_peer == Some((prev_peer.host, prev_peer.inc)) => {}
                        other => {
                            return Err(format!(
                                "forced_lost Take requires Recovering with matching lost_peer, got writer={other:?} lost_peer={:?}",
                                next.lost_peer
                            ));
                        }
                    }
                } else {
                    match next.writer[hidx(host)] {
                        Some(WriterPhase::Recovering { epoch, orphan_drain, .. })
                            if epoch == head_epoch && orphan_drain == as_orphan_drain => {}
                        Some(WriterPhase::Serving { epoch, .. })
                            if epoch == head_epoch && head_peer.is_none() => {}
                        other => {
                            return Err(format!("Take writer[{host}] phase mismatch: {other:?}"));
                        }
                    }
                }
                Ok(())
            }
            PeerWalTraceEvent::FenceAndRead {
                backup_host,
                backup_inc,
                writer_epoch,
                promised_epoch,
                replica_end,
            } => {
                if next.inc[hidx(backup_host)] != backup_inc {
                    return Err(format!(
                        "FenceAndRead inc[{backup_host}]: model={} impl={backup_inc}",
                        next.inc[hidx(backup_host)]
                    ));
                }
                if next.promised[hidx(backup_host)] != promised_epoch {
                    return Err(format!(
                        "FenceAndRead promised[{backup_host}]: model={} impl={promised_epoch}",
                        next.promised[hidx(backup_host)]
                    ));
                }
                let taker = Self::writer_host_for_epoch(next, writer_epoch)
                    .ok_or_else(|| format!("FenceAndRead no writer at epoch {writer_epoch}"))?;
                match next.writer[hidx(taker)] {
                    Some(WriterPhase::Recovering { fenced: true, recovered_end, .. }) => {
                        let expected_end = replica_end.max(next.cold);
                        if recovered_end != expected_end {
                            return Err(format!(
                                "FenceAndRead recovered_end: model={recovered_end} impl={expected_end} (replica_end={replica_end}, cold={})",
                                next.cold
                            ));
                        }
                        Ok(())
                    }
                    other => Err(format!("FenceAndRead writer[{taker}] not fenced: {other:?}")),
                }
            }
            PeerWalTraceEvent::UploadToS3 { host: _, writer_epoch: _, cold } => {
                if next.cold != cold {
                    return Err(format!("UploadToS3 cold: model={} impl={cold}", next.cold));
                }
                Ok(())
            }
            PeerWalTraceEvent::FinishRecovery {
                host, writer_epoch, orphan_drain, cold, ..
            } => {
                if next.head_peer.is_some() {
                    return Err(format!(
                        "FinishRecovery head_peer not cleared: {:?}",
                        next.head_peer
                    ));
                }
                if next.cold < cold {
                    return Err(format!("FinishRecovery cold: model={} < impl={cold}", next.cold));
                }
                if orphan_drain {
                    if next.writer[hidx(host)].is_some() {
                        return Err(format!(
                            "FinishRecovery orphan_drain left writer[{host}]={:?}",
                            next.writer[hidx(host)]
                        ));
                    }
                } else {
                    match next.writer[hidx(host)] {
                        Some(WriterPhase::Serving { epoch, ctrl: PeerCtrl::Detached, .. })
                            if epoch == writer_epoch => {}
                        other => {
                            return Err(format!(
                                "FinishRecovery writer[{host}] expected Serving/Detached at epoch {writer_epoch}, got {other:?}"
                            ));
                        }
                    }
                }
                Ok(())
            }
            PeerWalTraceEvent::StartAttach { host, writer_epoch, target } => {
                match next.writer[hidx(host)] {
                    Some(WriterPhase::Serving {
                        epoch,
                        ctrl: PeerCtrl::Attaching { target: m_target, cas_sent: false },
                        ..
                    }) if epoch == writer_epoch && m_target == target => {}
                    other => {
                        return Err(format!(
                            "StartAttach writer[{host}]: expected Attaching({target:?}, cas_sent=false) at epoch {writer_epoch}, got {other:?}"
                        ));
                    }
                }
                if next.replica[hidx(target.host)].is_none() {
                    return Err(format!("StartAttach replica[{}] is None", target.host));
                }
                Ok(())
            }
            PeerWalTraceEvent::IssueAttachCas { host, writer_epoch, target } => {
                match next.writer[hidx(host)] {
                    Some(WriterPhase::Serving {
                        epoch,
                        ctrl: PeerCtrl::Attaching { target: m_target, cas_sent: true },
                        ..
                    }) if epoch == writer_epoch && m_target == target => Ok(()),
                    other => Err(format!(
                        "IssueAttachCas writer[{host}]: expected Attaching({target:?}, cas_sent=true), got {other:?}"
                    )),
                }
            }
            PeerWalTraceEvent::LandAttachCas { host, writer_epoch, peer } => {
                if next.head_peer != Some(peer) {
                    return Err(format!(
                        "LandAttachCas head_peer: model={:?} impl={peer:?}",
                        next.head_peer
                    ));
                }
                match next.writer[hidx(host)] {
                    Some(WriterPhase::Serving {
                        epoch,
                        ctrl: PeerCtrl::Attached { peer: m_peer },
                        ..
                    }) if epoch == writer_epoch && m_peer == peer => Ok(()),
                    other => Err(format!(
                        "LandAttachCas writer[{host}]: expected Attached({peer:?}), got {other:?}"
                    )),
                }
            }
            PeerWalTraceEvent::LocalCommit { host, writer_epoch, seq, .. } => {
                match next.writer[hidx(host)] {
                    Some(WriterPhase::Serving { epoch, committed, .. })
                        if epoch == writer_epoch && committed == seq =>
                    {
                        Ok(())
                    }
                    other => Err(format!(
                        "LocalCommit writer[{host}]: expected epoch={writer_epoch} committed={seq}, got {other:?}"
                    )),
                }
            }
            PeerWalTraceEvent::PeerAppend {
                backup_host,
                backup_inc,
                writer_epoch,
                seq,
                replica_end,
            } => {
                if next.inc[hidx(backup_host)] != backup_inc {
                    return Err(format!(
                        "PeerAppend inc[{backup_host}]: model={} impl={backup_inc}",
                        next.inc[hidx(backup_host)]
                    ));
                }
                match next.replica[hidx(backup_host)] {
                    Some(log)
                        if log.writer_epoch == writer_epoch && log.end == replica_end.max(seq) =>
                    {
                        Ok(())
                    }
                    other => Err(format!(
                        "PeerAppend replica[{backup_host}]: expected epoch={writer_epoch} end={}, got {other:?}",
                        replica_end.max(seq)
                    )),
                }
            }
            PeerWalTraceEvent::FailHandoffNewAppend { host, need_cold, .. } => {
                match next.writer[hidx(host)] {
                    Some(WriterPhase::Serving {
                        ctrl: PeerCtrl::Handoff { need_cold: m_need_cold, .. },
                        ..
                    }) if m_need_cold == need_cold => Ok(()),
                    other => Err(format!(
                        "FailHandoffNewAppend writer[{host}]: expected need_cold={need_cold}, got {other:?}"
                    )),
                }
            }
            PeerWalTraceEvent::AckViaPeer { host, max_peer_acked, acked, .. } => {
                if next.acked != acked {
                    return Err(format!("AckViaPeer acked: model={} impl={acked}", next.acked));
                }
                match next.writer[hidx(host)] {
                    Some(WriterPhase::Serving { max_peer_acked: m_max, .. })
                        if m_max == max_peer_acked =>
                    {
                        Ok(())
                    }
                    other => Err(format!(
                        "AckViaPeer writer[{host}]: expected max_peer_acked={max_peer_acked}, got {other:?}"
                    )),
                }
            }
            PeerWalTraceEvent::AckViaS3 { cold, acked, .. } => {
                if next.cold < cold {
                    return Err(format!("AckViaS3 cold: model={} < impl={cold}", next.cold));
                }
                if next.acked < acked {
                    return Err(format!("AckViaS3 acked: model={} < impl={acked}", next.acked));
                }
                Ok(())
            }
            PeerWalTraceEvent::StartBackupDrain { backup_host } => {
                if !next.draining[hidx(backup_host)] {
                    return Err(format!("StartBackupDrain draining[{backup_host}] is false"));
                }
                Ok(())
            }
            PeerWalTraceEvent::StartHandoff {
                host,
                writer_epoch,
                old_peer,
                new_peer,
                watermark,
                need_cold,
            } => match next.writer[hidx(host)] {
                Some(WriterPhase::Serving {
                    epoch,
                    ctrl:
                        PeerCtrl::Handoff {
                            old,
                            new_peer: m_new,
                            watermark: m_wm,
                            need_cold: m_nc,
                            cas_sent: false,
                        },
                    ..
                }) if epoch == writer_epoch
                    && old == old_peer
                    && m_new == new_peer
                    && m_wm == watermark
                    && m_nc == need_cold =>
                {
                    Ok(())
                }
                other => Err(format!(
                    "StartHandoff writer[{host}]: expected Handoff({old_peer:?}->{new_peer:?}, wm={watermark}, nc={need_cold}), got {other:?}"
                )),
            },
            PeerWalTraceEvent::IssueHandoffCas {
                host,
                writer_epoch,
                old_peer,
                new_peer,
                cold,
                need_cold,
            } => {
                if next.cold < cold {
                    return Err(format!("IssueHandoffCas cold: model={} < impl={cold}", next.cold));
                }
                if next.head_peer != Some(new_peer) {
                    return Err(format!(
                        "IssueHandoffCas head_peer: model={:?} expected={new_peer:?}",
                        next.head_peer
                    ));
                }
                match next.writer[hidx(host)] {
                    Some(WriterPhase::Serving {
                        epoch,
                        ctrl:
                            PeerCtrl::Handoff {
                                old,
                                new_peer: m_new,
                                need_cold: m_nc,
                                cas_sent: true,
                                ..
                            },
                        ..
                    }) if epoch == writer_epoch
                        && old == old_peer
                        && m_new == new_peer
                        && m_nc == need_cold =>
                    {
                        Ok(())
                    }
                    other => Err(format!("IssueHandoffCas writer[{host}]: got {other:?}")),
                }
            }
            PeerWalTraceEvent::LandHandoffCas { host, writer_epoch, new_peer, .. } => {
                if next.head_peer != Some(new_peer) {
                    return Err(format!(
                        "LandHandoffCas head_peer: model={:?} impl={new_peer:?}",
                        next.head_peer
                    ));
                }
                match next.writer[hidx(host)] {
                    Some(WriterPhase::Serving {
                        epoch,
                        ctrl: PeerCtrl::Attached { peer: m_peer },
                        ..
                    }) if epoch == writer_epoch && m_peer == new_peer => Ok(()),
                    other => Err(format!(
                        "LandHandoffCas writer[{host}]: expected Attached({new_peer:?}), got {other:?}"
                    )),
                }
            }
            PeerWalTraceEvent::DetectBackupFailed {
                host,
                writer_epoch,
                old_peer,
                max_peer_acked,
            } => match next.writer[hidx(host)] {
                Some(WriterPhase::Serving {
                    epoch,
                    max_peer_acked: m_max,
                    ctrl: PeerCtrl::Failover { old },
                    ..
                }) if epoch == writer_epoch && old == old_peer && m_max == max_peer_acked => Ok(()),
                other => Err(format!(
                    "DetectBackupFailed writer[{host}]: expected Failover({old_peer:?}, max={max_peer_acked}), got {other:?}"
                )),
            },
            PeerWalTraceEvent::FinishFailover { host, writer_epoch, cold, .. } => {
                if next.head_peer.is_some() {
                    return Err(format!(
                        "FinishFailover head_peer not cleared: {:?}",
                        next.head_peer
                    ));
                }
                if next.cold < cold {
                    return Err(format!("FinishFailover cold: model={} < impl={cold}", next.cold));
                }
                match next.writer[hidx(host)] {
                    Some(WriterPhase::Serving { epoch, ctrl: PeerCtrl::Detached, .. })
                        if epoch == writer_epoch =>
                    {
                        Ok(())
                    }
                    other => Err(format!(
                        "FinishFailover writer[{host}]: expected Serving/Detached, got {other:?}"
                    )),
                }
            }
            PeerWalTraceEvent::StartDetach { host, writer_epoch, .. } => {
                match next.writer[hidx(host)] {
                    Some(WriterPhase::Serving {
                        epoch, ctrl: PeerCtrl::Detaching { .. }, ..
                    }) if epoch == writer_epoch => Ok(()),
                    other => Err(format!(
                        "StartDetach writer[{host}]: expected Detaching, got {other:?}"
                    )),
                }
            }
            PeerWalTraceEvent::FinishDetach { host, cold, .. } => {
                if next.head_peer.is_some() {
                    return Err(format!(
                        "FinishDetach head_peer not cleared: {:?}",
                        next.head_peer
                    ));
                }
                if next.cold < cold {
                    return Err(format!("FinishDetach cold: model={} < impl={cold}", next.cold));
                }
                if next.writer[hidx(host)].is_some() {
                    return Err(format!(
                        "FinishDetach writer[{host}] still active: {:?}",
                        next.writer[hidx(host)]
                    ));
                }
                Ok(())
            }
            PeerWalTraceEvent::SweepReplica { backup_host } => {
                if next.replica[hidx(backup_host)].is_some() {
                    return Err(format!("SweepReplica replica[{backup_host}] still Some"));
                }
                Ok(())
            }
            PeerWalTraceEvent::CrashHost { host } => {
                if next.writer[hidx(host)].is_some()
                    || next.replica[hidx(host)].is_some()
                    || next.promised[hidx(host)] != 0
                {
                    return Err(format!(
                        "CrashHost host {host} state not wiped: writer={:?} replica={:?} promised={}",
                        next.writer[hidx(host)],
                        next.replica[hidx(host)],
                        next.promised[hidx(host)]
                    ));
                }
                Ok(())
            }
            PeerWalTraceEvent::DeclarePeerLoss { backup_host, backup_inc } => {
                if next.lost_peer != Some((backup_host, backup_inc)) {
                    return Err(format!(
                        "DeclarePeerLoss lost_peer: model={:?} impl=({backup_host},{backup_inc})",
                        next.lost_peer
                    ));
                }
                Ok(())
            }
        }
    }

    fn silent_actions(
        &self,
        _model: &PeerWalModel,
        state: &State,
        next_event: Option<&Self::Event>,
        actions: &mut Vec<Action>,
    ) {
        // 1. Complete `Take` + `ForceRecover` atomicity when `head::take` cleared a declared-lost
        //    peer in one CAS.
        for h in 1..=(NUM_HOSTS as u8) {
            if let Some(WriterPhase::Recovering { prev_peer, fenced: false, .. }) =
                state.writer[hidx(h)]
                && state.lost_peer == Some((prev_peer.host, prev_peer.inc))
            {
                actions.push(Action::ForceRecover { h });
            }
        }
        // 2. When object storage batch-uploads multiple commits in one segment (`UploadToS3`
        //    jumps `cold` by > 1 under `allow_mid_segment`, where the model increments `cold` by
        //    1 per step), allow intermediate `UploadToS3` / `UploadRecovered` steps strictly
        //    below the event's observed `cold`.
        if let Some(PeerWalTraceEvent::UploadToS3 { host, cold, .. }) = next_event
            && state.cold + 1 < *cold
        {
            match state.writer[hidx(*host)] {
                Some(WriterPhase::Recovering { .. }) => {
                    actions.push(Action::UploadRecovered { h: *host });
                }
                Some(WriterPhase::Serving { .. }) => {
                    actions.push(Action::UploadToS3 { h: *host });
                }
                None => {}
            }
        }
    }

    fn action_label(&self, action: &Action) -> &'static str {
        match action {
            Action::Take { .. } => "Take",
            Action::FenceAndRead { .. } => "FenceAndRead",
            Action::SkipPeer { .. } => "SkipPeer",
            Action::UploadRecovered { .. } => "UploadRecovered",
            Action::FinishRecovery { .. } => "FinishRecovery",
            Action::ForceRecover { .. } => "ForceRecover",
            Action::StartAttach { .. } => "StartAttach",
            Action::IssueAttachCas { .. } => "IssueAttachCas",
            Action::LandAttachCas { .. } => "LandAttachCas",
            Action::LocalCommit { .. } => "LocalCommit",
            Action::LoseRecord { .. } => "LoseRecord",
            Action::PeerAppend { .. } => "PeerAppend",
            Action::TrimPeer { .. } => "TrimPeer",
            Action::FailHandoffNewAppend { .. } => "FailHandoffNewAppend",
            Action::AckViaPeer { .. } => "AckViaPeer",
            Action::UploadToS3 { .. } => "UploadToS3",
            Action::AckViaS3 { .. } => "AckViaS3",
            Action::StartBackupDrain { .. } => "StartBackupDrain",
            Action::StartHandoff { .. } => "StartHandoff",
            Action::IssueHandoffCas { .. } => "IssueHandoffCas",
            Action::LandHandoffCas { .. } => "LandHandoffCas",
            Action::AbortHandoff { .. } => "AbortHandoff",
            Action::DetectBackupFailed { .. } => "DetectBackupFailed",
            Action::FinishFailover { .. } => "FinishFailover",
            Action::Close { .. } => "Close",
            Action::GiveUpOpening { .. } => "GiveUpOpening",
            Action::Move { .. } => "Move",
            Action::SayAgain { .. } => "SayAgain",
            Action::StartDetach { .. } => "StartDetach",
            Action::FinishDetach { .. } => "FinishDetach",
            Action::DropReplica { .. } => "DropReplica",
            Action::SweepReplica { .. } => "SweepReplica",
            Action::CrashHost { .. } => "CrashHost",
            Action::DeclarePeerLoss { .. } => "DeclarePeerLoss",
        }
    }
}
