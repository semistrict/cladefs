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
use crate::trace::{AttemptFailure, TraceAdapter, TraceMismatch, TraceReport, check_trace};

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
        head_peer: Option<PeerRef>,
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
        head_peer: Option<PeerRef>,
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
        head_peer: Option<PeerRef>,
    },
    SendDropReplica {
        host: u8,
        backup_host: u8,
        backup_inc: u8,
        writer_epoch: u8,
    },
    DropReplica {
        backup_host: u8,
        backup_inc: u8,
        writer_epoch: u8,
    },
    SweepReplica {
        backup_host: u8,
        backup_inc: u8,
        writer_epoch: u8,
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
        traced_aborts: true,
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
    let report = check_trace(&model, &adapter, trace)?;
    verify_drop_requests(trace, &report)?;
    Ok(report)
}

/// What one host may ask of its backups, from its own events alone.
#[derive(Clone, Default)]
struct SenderPeers {
    /// The epoch this host last took the cell at.
    epoch: u8,
    /// The peer the head names as far as this host knows: it has not taken it off itself.
    published: Option<PeerRef>,
    /// The peers it asked the head to name, with no write of its own answered since: the head may
    /// name one for all it knows, and it may not ask them to drop (`abort_only_before_cas`), nor
    /// through a stream it opens again.
    issued: Vec<PeerRef>,
    /// Peers it took off the head, or opened and never asked the head to name.
    droppable: Vec<PeerRef>,
}

impl SenderPeers {
    fn issue(&mut self, peer: PeerRef) {
        self.droppable.retain(|&p| p != peer);
        self.issued.push(peer);
    }

    fn open(&mut self, peer: PeerRef) {
        if !self.issued.contains(&peer) && self.published != Some(peer) {
            self.droppable.push(peer);
        }
    }

    /// Its own CAS that names `peer` landed: the head names no other it asked for before.
    fn publish(&mut self, peer: PeerRef) {
        self.droppable.append(&mut self.issued);
        self.droppable.retain(|&p| p != peer);
        self.published = Some(peer);
    }

    /// Its own CAS landed, and the head names none of the peers it did, or may have.
    fn release(&mut self) {
        self.droppable.extend(self.published.take());
        self.droppable.append(&mut self.issued);
    }
}

/// Verifies that each drop was asked for by a host that may: one whose own CAS took the peer off
/// the head, or that gives up a stream it opened (the model then keeps it from landing). Another
/// host's CAS is no excuse, as nothing orders it before the request. Each `DropReplica` uses up a
/// request and the replica it removes: a failover asks twice, and the second must not remove a
/// later replica.
fn verify_drop_requests(
    trace: &[PeerWalTraceEvent],
    report: &TraceReport<State, Action>,
) -> Result<(), TraceMismatch<State, Action>> {
    let mut senders: [SenderPeers; NUM_HOSTS] = Default::default();
    let mut requested: Vec<PeerRef> = Vec::new();
    let mut opened: Vec<PeerRef> = Vec::new();
    let mut replicas: Vec<PeerRef> = Vec::new();
    for (ev_idx, event) in trace.iter().enumerate() {
        let checked = match *event {
            PeerWalTraceEvent::Take { host, head_epoch, head_peer, .. } => {
                let sender = &mut senders[hidx(host)];
                sender.epoch = head_epoch;
                sender.published = head_peer;
                sender.issued.clear();
                Ok(())
            }
            PeerWalTraceEvent::StartAttach { host, target, .. }
            | PeerWalTraceEvent::StartHandoff { host, new_peer: target, .. } => {
                senders[hidx(host)].open(target);
                opened.push(target);
                // Opened again, it replaces the replica that was there.
                if !replicas.contains(&target) {
                    replicas.push(target);
                }
                Ok(())
            }
            PeerWalTraceEvent::IssueAttachCas { host, target, .. }
            | PeerWalTraceEvent::IssueHandoffCas { host, new_peer: target, .. } => {
                senders[hidx(host)].issue(target);
                Ok(())
            }
            PeerWalTraceEvent::LandAttachCas { host, peer, .. } => {
                senders[hidx(host)].publish(peer);
                Ok(())
            }
            PeerWalTraceEvent::LandHandoffCas { host, new_peer, .. } => {
                let sender = &mut senders[hidx(host)];
                sender.release();
                sender.publish(new_peer);
                Ok(())
            }
            PeerWalTraceEvent::FinishRecovery { host, .. }
            | PeerWalTraceEvent::FinishFailover { host, .. }
            | PeerWalTraceEvent::FinishDetach { host, .. } => {
                senders[hidx(host)].release();
                Ok(())
            }
            PeerWalTraceEvent::SendDropReplica { host, backup_host, backup_inc, writer_epoch } => {
                let target = PeerRef { epoch: writer_epoch, host: backup_host, inc: backup_inc };
                let sender = &senders[hidx(host)];
                // A writer may open a stream and give it up before any event names it.
                let unnamed = sender.epoch == writer_epoch && !opened.contains(&target);
                if unnamed {
                    opened.push(target);
                    replicas.push(target);
                }
                if unnamed || sender.droppable.contains(&target) {
                    requested.push(target);
                    Ok(())
                } else {
                    Err(format!(
                        "host {host} asked {target:?} to drop, which the head may name as far as it knows"
                    ))
                }
            }
            PeerWalTraceEvent::DropReplica { backup_host, backup_inc, writer_epoch } => {
                let target = PeerRef { epoch: writer_epoch, host: backup_host, inc: backup_inc };
                let request = requested.iter().position(|&p| p == target);
                let replica = replicas.iter().position(|&p| p == target);
                match (request, replica) {
                    (Some(request), Some(replica)) => {
                        requested.swap_remove(request);
                        replicas.swap_remove(replica);
                        Ok(())
                    }
                    (None, _) => Err(format!("DropReplica for {target:?} has no unused request")),
                    (_, None) => Err(format!("DropReplica for {target:?} has no replica left")),
                }
            }
            PeerWalTraceEvent::SweepReplica { backup_host, backup_inc, writer_epoch } => {
                let target = PeerRef { epoch: writer_epoch, host: backup_host, inc: backup_inc };
                requested.retain(|&p| p != target);
                replicas.retain(|&p| p != target);
                Ok(())
            }
            PeerWalTraceEvent::CrashHost { host } => {
                senders[hidx(host)] = SenderPeers::default();
                requested.retain(|p| p.host != host);
                replicas.retain(|p| p.host != host);
                Ok(())
            }
            _ => Ok(()),
        };
        if let Err(reason) = checked {
            let best_path: Vec<_> = report
                .steps
                .iter()
                .take_while(|step| step.event_index.is_none_or(|i| i < ev_idx))
                .cloned()
                .collect();
            return Err(TraceMismatch {
                failed_at: ev_idx,
                trace_len: trace.len(),
                event_debug: format!("{event:?}"),
                states_explored: report.states_explored,
                frontier_states: best_path.last().map(|step| step.state).into_iter().collect(),
                failures: vec![AttemptFailure::ObservationMismatch { reason }],
                best_path,
            });
        }
    }
    Ok(())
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

    /// Returns true if any active writer in `state` still depends on `target` for durability
    /// (meaning sending a drop to `target` before the head CAS completes would violate
    /// `drop_after_cas`), or may have named it on the head (`abort_only_before_cas`). Excludes
    /// `Attaching.target` and `Handoff.new_peer` before their CAS is issued, which may be dropped
    /// on abort.
    fn writer_still_depends_on_peer(state: &State, target: PeerRef) -> bool {
        for w in state.writer.iter().flatten() {
            match *w {
                // Fenced by a newer take: the model keeps it until it next acts, but it can
                // acknowledge nothing more, and the head says what the newer writer needs.
                WriterPhase::Recovering { epoch, .. } | WriterPhase::Serving { epoch, .. }
                    if epoch != state.head_epoch => {}
                WriterPhase::Recovering { prev_peer, .. } if prev_peer == target => return true,
                WriterPhase::Serving { ctrl, .. } => match ctrl {
                    PeerCtrl::Attached { peer: p }
                    | PeerCtrl::Failover { old: p }
                    | PeerCtrl::Detaching { old: p, .. }
                    | PeerCtrl::Attaching { target: p, cas_sent: true }
                    | PeerCtrl::Handoff { new_peer: p, cas_sent: true, .. }
                    | PeerCtrl::Handoff { old: p, .. }
                        if p == target =>
                    {
                        return true;
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        false
    }

    /// Returns true if any active writer in `state` still references `target` in its control
    /// state (meaning a non-sweep drop of `target` would be premature).
    fn writer_still_holds_peer(state: &State, target: PeerRef) -> bool {
        for w in state.writer.iter().flatten() {
            match *w {
                // Fenced by a newer take: the model keeps it until it next acts, but it can
                // acknowledge nothing more, and the head says what the newer writer needs.
                WriterPhase::Recovering { epoch, .. } | WriterPhase::Serving { epoch, .. }
                    if epoch != state.head_epoch => {}
                WriterPhase::Recovering { prev_peer, .. } if prev_peer == target => return true,
                WriterPhase::Serving { ctrl, .. } => match ctrl {
                    PeerCtrl::Attaching { target: p, .. }
                    | PeerCtrl::Attached { peer: p }
                    | PeerCtrl::Failover { old: p }
                    | PeerCtrl::Detaching { old: p, .. }
                        if p == target =>
                    {
                        return true;
                    }
                    PeerCtrl::Handoff { old, new_peer, .. }
                        if old == target || new_peer == target =>
                    {
                        return true;
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        false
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
            PeerWalTraceEvent::Take { host, as_orphan_drain, forced_lost: false, .. } => {
                candidates.push(Action::Take { h: host, as_orphan_drain });
            }
            PeerWalTraceEvent::Take { forced_lost: true, .. }
            | PeerWalTraceEvent::SendDropReplica { .. }
            | PeerWalTraceEvent::DropReplica { .. } => {
                // Handled in `match_event_steps` (composite atomic Take+ForceRecover, or
                // post-CAS drop correlation).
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
                candidates.push(Action::LandHandoffCas { h: host, drop_lost: false });
                candidates.push(Action::LandHandoffCas { h: host, drop_lost: true });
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
            PeerWalTraceEvent::SweepReplica { backup_host, .. } => {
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

    fn match_event_steps(
        &self,
        model: &PeerWalModel,
        state: &State,
        event: &Self::Event,
        candidates: &mut Vec<Vec<Action>>,
    ) {
        match *event {
            PeerWalTraceEvent::Take { host, as_orphan_drain, forced_lost: true, .. } => {
                // Production `head::take` collapses `Take` + `ForceRecover` into a single atomic
                // CAS when `lost_peer` authorizes clearing the dead peer. Executing both model
                // actions atomically guarantees `head_peer` is cleared immediately (even at end of
                // trace) and prevents non-forced takes from ever silently invoking `ForceRecover`.
                candidates.push(vec![
                    Action::Take { h: host, as_orphan_drain },
                    Action::ForceRecover { h: host },
                ]);
            }
            PeerWalTraceEvent::SendDropReplica { host, backup_host, backup_inc, writer_epoch } => {
                let target = PeerRef { epoch: writer_epoch, host: backup_host, inc: backup_inc };
                if state.head_peer == Some(target)
                    || Self::writer_still_depends_on_peer(state, target)
                {
                    // Writer issued a drop request before `<C>head` cleared/replaced this peer
                    // (or while still depending on it in Handoff/Detaching/Failover/Recovering):
                    // emit `Action::DropReplica`, disabled under `Rules::ALL` (`drop_after_cas`)
                    // and violating `SingleFaultDurable` / `AckedNeverLost` when mutated off.
                    let writer_h = Self::writer_host_for_epoch(state, writer_epoch).unwrap_or(host);
                    candidates.push(vec![Action::DropReplica { h: writer_h, b: backup_host }]);
                } else {
                    // `verify_drop_requests` checks that this sender may ask.
                    match state.writer[hidx(host)] {
                        Some(WriterPhase::Serving {
                            ctrl: PeerCtrl::Attaching { target: p, cas_sent: false },
                            ..
                        }) if p == target => candidates.extend(
                            [false, true]
                                .map(|drop_lost| vec![Action::AbortAttach { h: host, drop_lost }]),
                        ),
                        Some(WriterPhase::Serving {
                            ctrl: PeerCtrl::Handoff { new_peer, cas_sent: false, .. },
                            ..
                        }) if new_peer == target => candidates
                            .extend([false, true].map(|drop_lost| {
                                vec![Action::AbortHandoff { h: host, drop_lost }]
                            })),
                        _ => candidates.push(Vec::new()),
                    }
                }
            }
            PeerWalTraceEvent::DropReplica { backup_host, backup_inc, writer_epoch } => {
                let target = PeerRef { epoch: writer_epoch, host: backup_host, inc: backup_inc };
                if state.head_peer == Some(target) {
                    // Premature drop while `<C>head` still names this backup peer: emit
                    // `Action::DropReplica`, which is disabled under `Rules::ALL` (`drop_after_cas`)
                    // and violates `SingleFaultDurable` / `AckedNeverLost` when mutated off.
                    let writer_h = Self::writer_host_for_epoch(state, writer_epoch).unwrap_or(1);
                    candidates.push(vec![Action::DropReplica { h: writer_h, b: backup_host }]);
                } else if state.inc[hidx(backup_host)] == backup_inc
                    && state.replica[hidx(backup_host)]
                        .is_some_and(|log| log.writer_epoch == writer_epoch)
                {
                    // Replica still present in model (e.g. after `FinishFailover` on a live
                    // draining backup, or `FinishRecovery`/`FinishDetach` with `drop_lost=true`,
                    // or prematurely during `Attaching`/`Handoff`): `SweepReplica` succeeds ONLY
                    // if the stream has ended and `<C>head` no longer names this replica.
                    candidates.push(vec![Action::SweepReplica { b: backup_host }]);
                } else {
                    // Replica was already cleared atomically by `LandHandoffCas`,
                    // `FinishRecovery(drop_lost=false)`, or `FinishDetach(drop_lost=false)`.
                    // Confirm post-CAS legality via `validate_post_state_steps`.
                    candidates.push(Vec::new());
                }
            }
            // A writer that closes while it hands over gives the new peer up first.
            PeerWalTraceEvent::StartDetach { host, .. }
                if matches!(
                    state.writer[hidx(host)],
                    Some(WriterPhase::Serving {
                        ctrl: PeerCtrl::Handoff { cas_sent: false, .. },
                        ..
                    })
                ) =>
            {
                candidates.extend([false, true].map(|drop_lost| {
                    vec![
                        Action::AbortHandoff { h: host, drop_lost },
                        Action::StartDetach { h: host },
                    ]
                }));
            }
            _ => {
                let mut single = Vec::new();
                self.match_event(model, state, event, &mut single);
                for act in single {
                    candidates.push(vec![act]);
                }
            }
        }
    }

    fn validate_post_state(
        &self,
        model: &PeerWalModel,
        prev: &State,
        action: &Action,
        next: &State,
        event: &Self::Event,
    ) -> Result<(), String> {
        self.validate_post_state_steps(model, prev, std::slice::from_ref(action), next, event)
    }

    fn validate_post_state_steps(
        &self,
        _model: &PeerWalModel,
        prev: &State,
        actions: &[Action],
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
                if next.head_peer != head_peer {
                    return Err(format!(
                        "Take head_peer: model={:?} impl={head_peer:?}",
                        next.head_peer
                    ));
                }
                if forced_lost {
                    if head_peer.is_some() {
                        return Err(format!(
                            "forced_lost Take expected impl head_peer=None, got {head_peer:?}"
                        ));
                    }
                    if !next.forced {
                        return Err("forced_lost Take did not set model forced=true".into());
                    }
                    match next.writer[hidx(host)] {
                        Some(WriterPhase::Serving { epoch, ctrl: PeerCtrl::Detached, .. })
                            if epoch == head_epoch => {}
                        other => {
                            return Err(format!(
                                "forced_lost Take expected Serving/Detached at epoch {head_epoch}, got {other:?}"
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
            PeerWalTraceEvent::UploadToS3 { host, writer_epoch, cold } => {
                match prev.writer[hidx(host)] {
                    Some(
                        WriterPhase::Serving { epoch, .. } | WriterPhase::Recovering { epoch, .. },
                    ) if epoch == writer_epoch => {}
                    other => {
                        return Err(format!(
                            "UploadToS3 prev writer[{host}] epoch mismatch: expected {writer_epoch}, got {other:?}"
                        ));
                    }
                }
                if next.cold != cold {
                    return Err(format!("UploadToS3 cold: model={} impl={cold}", next.cold));
                }
                Ok(())
            }
            PeerWalTraceEvent::FinishRecovery {
                host,
                writer_epoch,
                old_peer,
                orphan_drain,
                cold,
                head_peer,
            } => {
                if prev.head_epoch != writer_epoch {
                    return Err(format!(
                        "FinishRecovery writer_epoch={writer_epoch} is fenced by head_epoch={}",
                        prev.head_epoch
                    ));
                }
                if head_peer.is_some() {
                    return Err(format!(
                        "FinishRecovery impl head_peer not cleared: {head_peer:?}"
                    ));
                }
                if next.head_peer.is_some() {
                    return Err(format!(
                        "FinishRecovery model head_peer not cleared: {:?}",
                        next.head_peer
                    ));
                }
                match prev.writer[hidx(host)] {
                    Some(WriterPhase::Recovering {
                        epoch,
                        prev_peer,
                        orphan_drain: m_orphan_drain,
                        ..
                    }) if epoch == writer_epoch
                        && prev_peer == old_peer
                        && m_orphan_drain == orphan_drain => {}
                    other => {
                        return Err(format!(
                            "FinishRecovery prev writer[{host}]: expected Recovering(epoch={writer_epoch}, prev_peer={old_peer:?}, orphan_drain={orphan_drain}), got {other:?}"
                        ));
                    }
                }
                if next.cold != cold {
                    return Err(format!("FinishRecovery cold: model={} impl={cold}", next.cold));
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
                // As a late [`PeerWalTraceEvent::LandHandoffCas`].
                let late = prev.head_epoch != writer_epoch && prev.landed[hidx(host)] == Some(peer);
                if !late && next.head_peer != Some(peer) {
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
                if replica_end < seq {
                    return Err(format!("PeerAppend impl replica_end={replica_end} < seq={seq}"));
                }
                match next.replica[hidx(backup_host)] {
                    Some(log) if log.writer_epoch == writer_epoch && log.end == replica_end => {
                        Ok(())
                    }
                    other => Err(format!(
                        "PeerAppend replica[{backup_host}]: expected epoch={writer_epoch} end={replica_end}, got {other:?}"
                    )),
                }
            }
            PeerWalTraceEvent::FailHandoffNewAppend { host, writer_epoch, seq, need_cold } => {
                if need_cold < seq {
                    return Err(format!("FailHandoffNewAppend need_cold={need_cold} < seq={seq}"));
                }
                match next.writer[hidx(host)] {
                    Some(WriterPhase::Serving {
                        epoch,
                        ctrl: PeerCtrl::Handoff { need_cold: m_need_cold, .. },
                        ..
                    }) if epoch == writer_epoch && m_need_cold == need_cold => Ok(()),
                    other => Err(format!(
                        "FailHandoffNewAppend writer[{host}]: expected epoch={writer_epoch} need_cold={need_cold}, got {other:?}"
                    )),
                }
            }
            PeerWalTraceEvent::AckViaPeer { host, writer_epoch, seq, max_peer_acked, acked } => {
                if seq == 0 || seq > max_peer_acked || seq > acked {
                    return Err(format!(
                        "AckViaPeer invalid watermarks: seq={seq} max_peer_acked={max_peer_acked} acked={acked}"
                    ));
                }
                if next.acked != acked {
                    return Err(format!("AckViaPeer acked: model={} impl={acked}", next.acked));
                }
                match next.writer[hidx(host)] {
                    Some(WriterPhase::Serving { epoch, max_peer_acked: m_max, .. })
                        if epoch == writer_epoch && m_max == max_peer_acked =>
                    {
                        Ok(())
                    }
                    other => Err(format!(
                        "AckViaPeer writer[{host}]: expected epoch={writer_epoch} max_peer_acked={max_peer_acked}, got {other:?}"
                    )),
                }
            }
            PeerWalTraceEvent::AckViaS3 { host, writer_epoch, seq, cold, acked } => {
                match next.writer[hidx(host)] {
                    Some(WriterPhase::Serving { epoch, .. }) if epoch == writer_epoch => {}
                    other => {
                        return Err(format!(
                            "AckViaS3 writer[{host}]: expected Serving at epoch={writer_epoch}, got {other:?}"
                        ));
                    }
                }
                if next.cold != cold {
                    return Err(format!("AckViaS3 cold: model={} impl={cold}", next.cold));
                }
                if next.acked != acked {
                    return Err(format!("AckViaS3 acked: model={} impl={acked}", next.acked));
                }
                if seq == 0 || seq > next.cold || seq > next.acked {
                    return Err(format!(
                        "AckViaS3 seq={seq} out of range for cold={} acked={}",
                        next.cold, next.acked
                    ));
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
                if next.cold != cold {
                    return Err(format!("IssueHandoffCas cold: model={} impl={cold}", next.cold));
                }
                if cold < need_cold {
                    return Err(format!("IssueHandoffCas cold={cold} < need_cold={need_cold}"));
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
            PeerWalTraceEvent::LandHandoffCas { host, writer_epoch, old_peer, new_peer } => {
                // Its writer may hear of it after another took the cell, if it landed before.
                let late = prev.head_epoch != writer_epoch;
                if late && prev.landed[hidx(host)] != Some(new_peer) {
                    return Err(format!(
                        "LandHandoffCas writer_epoch={writer_epoch} is fenced by head_epoch={}",
                        prev.head_epoch
                    ));
                }
                match prev.writer[hidx(host)] {
                    Some(WriterPhase::Serving {
                        epoch,
                        ctrl: PeerCtrl::Handoff { old, new_peer: m_new, cas_sent: true, .. },
                        ..
                    }) if epoch == writer_epoch && old == old_peer && m_new == new_peer => {}
                    other => {
                        return Err(format!(
                            "LandHandoffCas prev writer[{host}]: expected Handoff({old_peer:?}->{new_peer:?}, cas_sent=true) at epoch {writer_epoch}, got {other:?}"
                        ));
                    }
                }
                if !late && next.head_peer != Some(new_peer) {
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
            PeerWalTraceEvent::FinishFailover { host, writer_epoch, old_peer, cold, head_peer } => {
                if prev.head_epoch != writer_epoch {
                    return Err(format!(
                        "FinishFailover writer_epoch={writer_epoch} is fenced by head_epoch={}",
                        prev.head_epoch
                    ));
                }
                if head_peer.is_some() {
                    return Err(format!(
                        "FinishFailover impl head_peer not cleared: {head_peer:?}"
                    ));
                }
                if next.head_peer.is_some() {
                    return Err(format!(
                        "FinishFailover model head_peer not cleared: {:?}",
                        next.head_peer
                    ));
                }
                match prev.writer[hidx(host)] {
                    Some(WriterPhase::Serving {
                        epoch, ctrl: PeerCtrl::Failover { old }, ..
                    }) if epoch == writer_epoch && old == old_peer => {}
                    other => {
                        return Err(format!(
                            "FinishFailover prev writer[{host}]: expected Failover({old_peer:?}) at epoch {writer_epoch}, got {other:?}"
                        ));
                    }
                }
                if next.cold != cold {
                    return Err(format!("FinishFailover cold: model={} impl={cold}", next.cold));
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
            PeerWalTraceEvent::StartDetach { host, writer_epoch, committed, max_peer_acked } => {
                match next.writer[hidx(host)] {
                    Some(WriterPhase::Serving {
                        epoch,
                        committed: m_committed,
                        max_peer_acked: m_max,
                        ctrl: PeerCtrl::Detaching { .. },
                        ..
                    }) if epoch == writer_epoch
                        && m_committed == committed
                        && m_max == max_peer_acked =>
                    {
                        Ok(())
                    }
                    other => Err(format!(
                        "StartDetach writer[{host}]: expected Detaching(epoch={writer_epoch}, committed={committed}, max_peer_acked={max_peer_acked}), got {other:?}"
                    )),
                }
            }
            PeerWalTraceEvent::FinishDetach { host, writer_epoch, cold, head_peer } => {
                if prev.head_epoch != writer_epoch {
                    return Err(format!(
                        "FinishDetach writer_epoch={writer_epoch} is fenced by head_epoch={}",
                        prev.head_epoch
                    ));
                }
                if head_peer.is_some() {
                    return Err(format!("FinishDetach impl head_peer not cleared: {head_peer:?}"));
                }
                if next.head_peer.is_some() {
                    return Err(format!(
                        "FinishDetach model head_peer not cleared: {:?}",
                        next.head_peer
                    ));
                }
                match prev.writer[hidx(host)] {
                    Some(WriterPhase::Serving {
                        epoch, ctrl: PeerCtrl::Detaching { .. }, ..
                    }) if epoch == writer_epoch => {}
                    other => {
                        return Err(format!(
                            "FinishDetach prev writer[{host}]: expected Detaching at epoch {writer_epoch}, got {other:?}"
                        ));
                    }
                }
                if next.cold != cold {
                    return Err(format!("FinishDetach cold: model={} impl={cold}", next.cold));
                }
                if next.writer[hidx(host)].is_some() {
                    return Err(format!(
                        "FinishDetach writer[{host}] still active: {:?}",
                        next.writer[hidx(host)]
                    ));
                }
                Ok(())
            }
            PeerWalTraceEvent::SendDropReplica { host, backup_host, backup_inc, writer_epoch } => {
                if !(1..=(NUM_HOSTS as u8)).contains(&host) {
                    return Err(format!("SendDropReplica invalid host={host}"));
                }
                if !(1..=(NUM_HOSTS as u8)).contains(&backup_host) {
                    return Err(format!("SendDropReplica invalid backup_host={backup_host}"));
                }
                if backup_inc == 0 || backup_inc == u8::MAX {
                    return Err(format!("SendDropReplica invalid backup_inc={backup_inc}"));
                }
                let target = PeerRef { epoch: writer_epoch, host: backup_host, inc: backup_inc };
                if writer_epoch == 0 || writer_epoch > next.head_epoch {
                    return Err(format!(
                        "SendDropReplica writer_epoch={writer_epoch} invalid for head_epoch={}",
                        next.head_epoch
                    ));
                }
                if next.head_peer == Some(target) {
                    return Err(format!(
                        "SendDropReplica premature: head_peer still names {target:?}"
                    ));
                }
                if actions.is_empty() && Self::writer_still_depends_on_peer(next, target) {
                    return Err(format!(
                        "SendDropReplica premature: active writer still depends on {target:?}"
                    ));
                }
                Ok(())
            }
            PeerWalTraceEvent::DropReplica { backup_host, backup_inc, writer_epoch } => {
                let target = PeerRef { epoch: writer_epoch, host: backup_host, inc: backup_inc };
                if next.inc[hidx(backup_host)] != backup_inc {
                    return Err(format!(
                        "DropReplica inc[{backup_host}]: model={} impl={backup_inc}",
                        next.inc[hidx(backup_host)]
                    ));
                }
                if writer_epoch == 0 || writer_epoch > next.head_epoch {
                    return Err(format!(
                        "DropReplica writer_epoch={writer_epoch} invalid for head_epoch={}",
                        next.head_epoch
                    ));
                }
                if next.head_peer == Some(target) {
                    return Err(format!("DropReplica premature: head_peer still names {target:?}"));
                }
                if actions.is_empty() && Self::writer_still_holds_peer(next, target) {
                    return Err(format!(
                        "DropReplica premature: active writer still references {target:?}"
                    ));
                }
                if next.replica[hidx(backup_host)]
                    .is_some_and(|log| log.writer_epoch == writer_epoch)
                {
                    return Err(format!(
                        "DropReplica replica[{backup_host}] still holds epoch {writer_epoch}"
                    ));
                }
                Ok(())
            }
            PeerWalTraceEvent::SweepReplica { backup_host, backup_inc, writer_epoch } => {
                if prev.inc[hidx(backup_host)] != backup_inc {
                    return Err(format!(
                        "SweepReplica prev inc[{backup_host}]: model={} impl={backup_inc}",
                        prev.inc[hidx(backup_host)]
                    ));
                }
                match prev.replica[hidx(backup_host)] {
                    Some(log) if log.writer_epoch == writer_epoch => {}
                    other => {
                        return Err(format!(
                            "SweepReplica prev replica[{backup_host}]: expected epoch {writer_epoch}, got {other:?}"
                        ));
                    }
                }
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
        // When object storage batch-uploads multiple commits in one segment (`UploadToS3` jumps
        // `cold` by > 1 under `allow_mid_segment`, where the model increments `cold` by 1 per
        // step), allow intermediate `UploadToS3` / `UploadRecovered` steps strictly below the
        // event's observed `cold`.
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
        // A head write whose writer died, or was taken from, before it heard of it: it landed if
        // the next taker finds its peer named.
        match next_event {
            Some(PeerWalTraceEvent::CrashHost { host }) => {
                actions.push(Action::LandUnheard { h: *host });
            }
            Some(PeerWalTraceEvent::Take { head_peer: Some(peer), as_orphan_drain, .. }) => {
                // The peer itself takes it from a writer that gave up attaching it.
                if *as_orphan_drain && let Some(h) = Self::writer_host_for_epoch(state, peer.epoch)
                {
                    actions.push(Action::AbortAttach { h, drop_lost: true });
                }
                let writers = 1..=(NUM_HOSTS as u8);
                actions.extend(
                    writers
                        .filter(|&h| state.unheard(h) == Some(*peer))
                        .map(|h| Action::LandUnheard { h }),
                );
            }
            // A writer may give an attach up unheard of, and begin another. What it issued before
            // landed or not.
            Some(PeerWalTraceEvent::StartAttach { host, .. }) => {
                actions.push(Action::LandUnheard { h: *host });
                actions.push(Action::AbortAttach { h: *host, drop_lost: true });
            }
            // A backup sweeps once the stream ended of a writer that heard it was taken from, or
            // gave its attach up.
            Some(PeerWalTraceEvent::SweepReplica { writer_epoch, .. }) => {
                if let Some(h) = Self::writer_host_for_epoch(state, *writer_epoch) {
                    actions.push(Action::HearTaken { h });
                    actions.push(Action::AbortAttach { h, drop_lost: true });
                }
            }
            _ => {}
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
            Action::LandUnheard { .. } => "LandUnheard",
            Action::HearTaken { .. } => "HearTaken",
            Action::LandAttachCas { .. } => "LandAttachCas",
            Action::AbortAttach { .. } => "AbortAttach",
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

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(epoch: u8, host: u8, inc: u8) -> PeerRef {
        PeerRef { epoch, host, inc }
    }

    #[test]
    fn rejects_impossible_durability_snapshots_and_premature_drop() {
        // AckViaS3 with bogus seq/epoch/cold/acked must be rejected.
        let bad_ack = vec![
            PeerWalTraceEvent::Take {
                host: 1,
                head_epoch: 1,
                head_peer: None,
                as_orphan_drain: false,
                forced_lost: false,
            },
            PeerWalTraceEvent::LocalCommit { host: 1, writer_epoch: 1, seq: 1, mid_segment: false },
            PeerWalTraceEvent::UploadToS3 { host: 1, writer_epoch: 1, cold: 1 },
            PeerWalTraceEvent::AckViaS3 { host: 1, writer_epoch: 9, seq: 2, cold: 0, acked: 0 },
        ];
        assert!(validate_peer_wal_trace(Rules::ALL, &bad_ack).is_err());

        // PeerAppend with truncated replica_end=0 must be rejected.
        let p = peer(1, 2, 1);
        let bad_append = vec![
            PeerWalTraceEvent::Take {
                host: 1,
                head_epoch: 1,
                head_peer: None,
                as_orphan_drain: false,
                forced_lost: false,
            },
            PeerWalTraceEvent::StartAttach { host: 1, writer_epoch: 1, target: p },
            PeerWalTraceEvent::IssueAttachCas { host: 1, writer_epoch: 1, target: p },
            PeerWalTraceEvent::LandAttachCas { host: 1, writer_epoch: 1, peer: p },
            PeerWalTraceEvent::LocalCommit { host: 1, writer_epoch: 1, seq: 1, mid_segment: false },
            PeerWalTraceEvent::PeerAppend {
                backup_host: 2,
                backup_inc: 1,
                writer_epoch: 1,
                seq: 1,
                replica_end: 0,
            },
        ];
        assert!(validate_peer_wal_trace(Rules::ALL, &bad_append).is_err());

        // Premature DropReplica right after AckViaPeer (before head clear) must be rejected.
        let premature_drop = vec![
            PeerWalTraceEvent::Take {
                host: 1,
                head_epoch: 1,
                head_peer: None,
                as_orphan_drain: false,
                forced_lost: false,
            },
            PeerWalTraceEvent::StartAttach { host: 1, writer_epoch: 1, target: p },
            PeerWalTraceEvent::IssueAttachCas { host: 1, writer_epoch: 1, target: p },
            PeerWalTraceEvent::LandAttachCas { host: 1, writer_epoch: 1, peer: p },
            PeerWalTraceEvent::LocalCommit { host: 1, writer_epoch: 1, seq: 1, mid_segment: false },
            PeerWalTraceEvent::PeerAppend {
                backup_host: 2,
                backup_inc: 1,
                writer_epoch: 1,
                seq: 1,
                replica_end: 1,
            },
            PeerWalTraceEvent::AckViaPeer {
                host: 1,
                writer_epoch: 1,
                seq: 1,
                max_peer_acked: 1,
                acked: 1,
            },
            PeerWalTraceEvent::DropReplica { backup_host: 2, backup_inc: 1, writer_epoch: 1 },
        ];
        assert!(validate_peer_wal_trace(Rules::ALL, &premature_drop).is_err());
    }

    #[test]
    fn forced_take_completes_atomically_and_non_forced_take_cannot_force_recover() {
        let p = peer(1, 2, 1);
        let prefix = vec![
            PeerWalTraceEvent::Take {
                host: 1,
                head_epoch: 1,
                head_peer: None,
                as_orphan_drain: false,
                forced_lost: false,
            },
            PeerWalTraceEvent::StartAttach { host: 1, writer_epoch: 1, target: p },
            PeerWalTraceEvent::IssueAttachCas { host: 1, writer_epoch: 1, target: p },
            PeerWalTraceEvent::LandAttachCas { host: 1, writer_epoch: 1, peer: p },
            PeerWalTraceEvent::LocalCommit { host: 1, writer_epoch: 1, seq: 1, mid_segment: false },
            PeerWalTraceEvent::PeerAppend {
                backup_host: 2,
                backup_inc: 1,
                writer_epoch: 1,
                seq: 1,
                replica_end: 1,
            },
            PeerWalTraceEvent::AckViaPeer {
                host: 1,
                writer_epoch: 1,
                seq: 1,
                max_peer_acked: 1,
                acked: 1,
            },
            PeerWalTraceEvent::CrashHost { host: 1 },
            PeerWalTraceEvent::CrashHost { host: 2 },
            PeerWalTraceEvent::DeclarePeerLoss { backup_host: 2, backup_inc: 1 },
        ];

        // Truncated right after forced Take: final_state must already have head_peer=None and
        // writer Serving/Detached (atomic Take + ForceRecover).
        let mut forced = prefix.clone();
        forced.push(PeerWalTraceEvent::Take {
            host: 3,
            head_epoch: 2,
            head_peer: None,
            as_orphan_drain: false,
            forced_lost: true,
        });
        let report = validate_peer_wal_trace(Rules::ALL, &forced)
            .expect("forced Take must atomically complete ForceRecover");
        assert!(report.final_state.head_peer.is_none());
        assert!(report.final_state.forced);
        assert!(matches!(
            report.final_state.writer[hidx(3)],
            Some(WriterPhase::Serving { epoch: 2, ctrl: PeerCtrl::Detached, .. })
        ));

        // Non-forced Take preserving head_peer=Some(p) followed directly by LocalCommit must NOT
        // be allowed to silently ForceRecover.
        let mut non_forced = prefix;
        non_forced.push(PeerWalTraceEvent::Take {
            host: 3,
            head_epoch: 2,
            head_peer: Some(p),
            as_orphan_drain: false,
            forced_lost: false,
        });
        non_forced.push(PeerWalTraceEvent::LocalCommit {
            host: 3,
            writer_epoch: 2,
            seq: 1,
            mid_segment: false,
        });
        assert!(validate_peer_wal_trace(Rules::ALL, &non_forced).is_err());
    }

    #[test]
    fn drop_replica_requires_single_use_prior_cas_removal() {
        // Unbacked DropReplica with no prior attach or clear must be rejected.
        let unbacked = vec![
            PeerWalTraceEvent::Take {
                host: 1,
                head_epoch: 1,
                head_peer: None,
                as_orphan_drain: false,
                forced_lost: false,
            },
            PeerWalTraceEvent::DropReplica { backup_host: 2, backup_inc: 1, writer_epoch: 1 },
        ];
        assert!(validate_peer_wal_trace(Rules::ALL, &unbacked).is_err());

        // Real post-detach DropReplica succeeds once, but duplicating it must be rejected.
        let p = peer(1, 2, 1);
        let mut valid_detach = vec![
            PeerWalTraceEvent::Take {
                host: 1,
                head_epoch: 1,
                head_peer: None,
                as_orphan_drain: false,
                forced_lost: false,
            },
            PeerWalTraceEvent::StartAttach { host: 1, writer_epoch: 1, target: p },
            PeerWalTraceEvent::IssueAttachCas { host: 1, writer_epoch: 1, target: p },
            PeerWalTraceEvent::LandAttachCas { host: 1, writer_epoch: 1, peer: p },
            PeerWalTraceEvent::StartDetach {
                host: 1,
                writer_epoch: 1,
                committed: 0,
                max_peer_acked: 0,
            },
            PeerWalTraceEvent::FinishDetach { host: 1, writer_epoch: 1, cold: 0, head_peer: None },
            PeerWalTraceEvent::SendDropReplica {
                host: 1,
                backup_host: 2,
                backup_inc: 1,
                writer_epoch: 1,
            },
            PeerWalTraceEvent::DropReplica { backup_host: 2, backup_inc: 1, writer_epoch: 1 },
        ];
        validate_peer_wal_trace(Rules::ALL, &valid_detach)
            .expect("single post-detach DropReplica must succeed");

        valid_detach.push(PeerWalTraceEvent::DropReplica {
            backup_host: 2,
            backup_inc: 1,
            writer_epoch: 1,
        });
        assert!(validate_peer_wal_trace(Rules::ALL, &valid_detach).is_err());

        // A fenced writer's FinishDetach after takeover must be rejected and cannot grant
        // a second drop authorization after a sweep already removed the replica.
        let fenced_detach = vec![
            PeerWalTraceEvent::Take {
                host: 1,
                head_epoch: 1,
                head_peer: None,
                as_orphan_drain: false,
                forced_lost: false,
            },
            PeerWalTraceEvent::StartAttach { host: 1, writer_epoch: 1, target: p },
            PeerWalTraceEvent::IssueAttachCas { host: 1, writer_epoch: 1, target: p },
            PeerWalTraceEvent::LandAttachCas { host: 1, writer_epoch: 1, peer: p },
            PeerWalTraceEvent::StartDetach {
                host: 1,
                writer_epoch: 1,
                committed: 0,
                max_peer_acked: 0,
            },
            PeerWalTraceEvent::Take {
                host: 3,
                head_epoch: 2,
                head_peer: Some(p),
                as_orphan_drain: false,
                forced_lost: false,
            },
            PeerWalTraceEvent::FenceAndRead {
                backup_host: 2,
                backup_inc: 1,
                writer_epoch: 2,
                promised_epoch: 2,
                replica_end: 0,
            },
            PeerWalTraceEvent::FinishRecovery {
                host: 3,
                writer_epoch: 2,
                old_peer: p,
                orphan_drain: false,
                cold: 0,
                head_peer: None,
            },
            PeerWalTraceEvent::FinishDetach { host: 1, writer_epoch: 1, cold: 0, head_peer: None },
            PeerWalTraceEvent::SweepReplica { backup_host: 2, backup_inc: 1, writer_epoch: 1 },
            PeerWalTraceEvent::DropReplica { backup_host: 2, backup_inc: 1, writer_epoch: 1 },
        ];
        assert!(validate_peer_wal_trace(Rules::ALL, &fenced_detach).is_err());
    }

    #[test]
    fn send_drop_replica_must_follow_cas_and_rejects_premature_detach_drop() {
        let p = peer(1, 2, 1);
        let p2 = peer(1, 3, 1);

        // Legal post-detach SendDropReplica -> DropReplica passes.
        let valid_detach = vec![
            PeerWalTraceEvent::Take {
                host: 1,
                head_epoch: 1,
                head_peer: None,
                as_orphan_drain: false,
                forced_lost: false,
            },
            PeerWalTraceEvent::StartAttach { host: 1, writer_epoch: 1, target: p },
            PeerWalTraceEvent::IssueAttachCas { host: 1, writer_epoch: 1, target: p },
            PeerWalTraceEvent::LandAttachCas { host: 1, writer_epoch: 1, peer: p },
            PeerWalTraceEvent::StartDetach {
                host: 1,
                writer_epoch: 1,
                committed: 0,
                max_peer_acked: 0,
            },
            PeerWalTraceEvent::FinishDetach { host: 1, writer_epoch: 1, cold: 0, head_peer: None },
            PeerWalTraceEvent::SendDropReplica {
                host: 1,
                backup_host: 2,
                backup_inc: 1,
                writer_epoch: 1,
            },
            PeerWalTraceEvent::DropReplica { backup_host: 2, backup_inc: 1, writer_epoch: 1 },
        ];
        validate_peer_wal_trace(Rules::ALL, &valid_detach)
            .expect("post-detach SendDropReplica + DropReplica must succeed");

        // Premature SendDropReplica before FinishDetach MUST fail even if DropReplica lands after
        // FinishDetach (F13 scenario).
        let premature_detach = vec![
            PeerWalTraceEvent::Take {
                host: 1,
                head_epoch: 1,
                head_peer: None,
                as_orphan_drain: false,
                forced_lost: false,
            },
            PeerWalTraceEvent::StartAttach { host: 1, writer_epoch: 1, target: p },
            PeerWalTraceEvent::IssueAttachCas { host: 1, writer_epoch: 1, target: p },
            PeerWalTraceEvent::LandAttachCas { host: 1, writer_epoch: 1, peer: p },
            PeerWalTraceEvent::StartDetach {
                host: 1,
                writer_epoch: 1,
                committed: 0,
                max_peer_acked: 0,
            },
            PeerWalTraceEvent::SendDropReplica {
                host: 1,
                backup_host: 2,
                backup_inc: 1,
                writer_epoch: 1,
            },
            PeerWalTraceEvent::FinishDetach { host: 1, writer_epoch: 1, cold: 0, head_peer: None },
            PeerWalTraceEvent::DropReplica { backup_host: 2, backup_inc: 1, writer_epoch: 1 },
        ];
        let err = validate_peer_wal_trace(Rules::ALL, &premature_detach)
            .expect_err("premature SendDropReplica before FinishDetach must fail");
        assert_eq!(err.failed_at, 5, "must fail right at premature SendDropReplica: {err}");

        // Premature SendDropReplica of old peer between IssueHandoffCas and LandHandoffCas MUST
        // fail: its writer hasn't heard whether the head names it still.
        let premature_handoff_drop = vec![
            PeerWalTraceEvent::Take {
                host: 1,
                head_epoch: 1,
                head_peer: None,
                as_orphan_drain: false,
                forced_lost: false,
            },
            PeerWalTraceEvent::StartAttach { host: 1, writer_epoch: 1, target: p },
            PeerWalTraceEvent::IssueAttachCas { host: 1, writer_epoch: 1, target: p },
            PeerWalTraceEvent::LandAttachCas { host: 1, writer_epoch: 1, peer: p },
            PeerWalTraceEvent::StartBackupDrain { backup_host: 2 },
            PeerWalTraceEvent::StartHandoff {
                host: 1,
                writer_epoch: 1,
                old_peer: p,
                new_peer: p2,
                watermark: 1,
                need_cold: 0,
            },
            PeerWalTraceEvent::IssueHandoffCas {
                host: 1,
                writer_epoch: 1,
                old_peer: p,
                new_peer: p2,
                cold: 0,
                need_cold: 0,
            },
            PeerWalTraceEvent::SendDropReplica {
                host: 1,
                backup_host: 2,
                backup_inc: 1,
                writer_epoch: 1,
            },
            PeerWalTraceEvent::LandHandoffCas {
                host: 1,
                writer_epoch: 1,
                old_peer: p,
                new_peer: p2,
            },
            PeerWalTraceEvent::DropReplica { backup_host: 2, backup_inc: 1, writer_epoch: 1 },
        ];
        let err = validate_peer_wal_trace(Rules::ALL, &premature_handoff_drop)
            .expect_err("premature SendDropReplica before LandHandoffCas must fail");
        assert_eq!(err.failed_at, 7, "must fail right at premature handoff drop: {err}");
    }

    #[test]
    fn taker_may_drop_old_backup_while_the_fenced_writer_still_runs() {
        // Host 3 takes the cell from host 1, which has not crashed and has not noticed. The
        // model keeps host 1 attached to the old backup, which must not make the taker's
        // post-CAS drop look premature.
        let p = peer(1, 2, 1);
        let taken = vec![
            PeerWalTraceEvent::Take {
                host: 1,
                head_epoch: 1,
                head_peer: None,
                as_orphan_drain: false,
                forced_lost: false,
            },
            PeerWalTraceEvent::StartAttach { host: 1, writer_epoch: 1, target: p },
            PeerWalTraceEvent::IssueAttachCas { host: 1, writer_epoch: 1, target: p },
            PeerWalTraceEvent::LandAttachCas { host: 1, writer_epoch: 1, peer: p },
            PeerWalTraceEvent::Take {
                host: 3,
                head_epoch: 2,
                head_peer: Some(p),
                as_orphan_drain: false,
                forced_lost: false,
            },
            PeerWalTraceEvent::FenceAndRead {
                backup_host: 2,
                backup_inc: 1,
                writer_epoch: 2,
                promised_epoch: 2,
                replica_end: 0,
            },
        ];
        let finish = PeerWalTraceEvent::FinishRecovery {
            host: 3,
            writer_epoch: 2,
            old_peer: p,
            orphan_drain: false,
            cold: 0,
            head_peer: None,
        };
        let send = PeerWalTraceEvent::SendDropReplica {
            host: 3,
            backup_host: 2,
            backup_inc: 1,
            writer_epoch: 1,
        };
        let drop =
            PeerWalTraceEvent::DropReplica { backup_host: 2, backup_inc: 1, writer_epoch: 1 };

        let mut legal = taken.clone();
        legal.extend([finish.clone(), send.clone(), drop.clone()]);
        validate_peer_wal_trace(Rules::ALL, &legal)
            .expect("the taker's post-CAS drop must pass with the fenced writer still running");

        // The fenced writer never took the peer off the head, and nothing orders its request after
        // the taker's CAS, so arriving later is no excuse.
        let mut borrowed = taken.clone();
        borrowed.extend([
            finish.clone(),
            PeerWalTraceEvent::SendDropReplica {
                host: 1,
                backup_host: 2,
                backup_inc: 1,
                writer_epoch: 1,
            },
            drop.clone(),
        ]);
        let err = validate_peer_wal_trace(Rules::ALL, &borrowed)
            .expect_err("a fenced writer's drop must not borrow the taker's CAS");
        assert_eq!(err.failed_at, 7, "must fail at the fenced writer's request: {err}");

        // Nor may a host that never had the peer.
        let mut stranger = taken[..4].to_vec();
        stranger.extend([
            PeerWalTraceEvent::StartDetach {
                host: 1,
                writer_epoch: 1,
                committed: 0,
                max_peer_acked: 0,
            },
            PeerWalTraceEvent::FinishDetach { host: 1, writer_epoch: 1, cold: 0, head_peer: None },
            send.clone(),
            drop.clone(),
        ]);
        let err = validate_peer_wal_trace(Rules::ALL, &stranger)
            .expect_err("a host that never had the peer must not drop it");
        assert_eq!(err.failed_at, 6, "must fail at the stranger's request: {err}");

        // Before the taker clears the head, the same drop is premature.
        let mut premature = taken;
        premature.extend([send, finish, drop]);
        let err = validate_peer_wal_trace(Rules::ALL, &premature)
            .expect_err("the taker's drop before FinishRecovery must fail");
        assert_eq!(err.failed_at, 6, "must fail right at the premature SendDropReplica: {err}");
    }

    #[test]
    fn a_dropped_attempt_may_not_land() {
        let (p, p2) = (peer(1, 2, 1), peer(1, 3, 1));
        let send = |p: PeerRef| PeerWalTraceEvent::SendDropReplica {
            host: 1,
            backup_host: p.host,
            backup_inc: p.inc,
            writer_epoch: p.epoch,
        };
        let drop = |p: PeerRef| PeerWalTraceEvent::DropReplica {
            backup_host: p.host,
            backup_inc: p.inc,
            writer_epoch: p.epoch,
        };
        let start_detach = PeerWalTraceEvent::StartDetach {
            host: 1,
            writer_epoch: 1,
            committed: 0,
            max_peer_acked: 0,
        };
        let finish_detach =
            PeerWalTraceEvent::FinishDetach { host: 1, writer_epoch: 1, cold: 0, head_peer: None };
        let land = PeerWalTraceEvent::LandAttachCas { host: 1, writer_epoch: 1, peer: p };
        let attaching = vec![
            PeerWalTraceEvent::Take {
                host: 1,
                head_epoch: 1,
                head_peer: None,
                as_orphan_drain: false,
                forced_lost: false,
            },
            PeerWalTraceEvent::StartAttach { host: 1, writer_epoch: 1, target: p },
            PeerWalTraceEvent::IssueAttachCas { host: 1, writer_epoch: 1, target: p },
        ];

        // Giving the attach up is legal before its CAS is issued.
        let mut aborted = attaching[..2].to_vec();
        aborted.extend([send(p), drop(p)]);
        validate_peer_wal_trace(Rules::ALL, &aborted).expect("an abandoned attach may drop");

        // The request may be lost, and the backup then sweeps the replica itself.
        aborted.pop();
        aborted.push(PeerWalTraceEvent::SweepReplica {
            backup_host: p.host,
            backup_inc: p.inc,
            writer_epoch: p.epoch,
        });
        validate_peer_wal_trace(Rules::ALL, &aborted).expect("or be swept");

        // Two requests for one replica, as a failover sends, remove it once.
        let mut twice = attaching.clone();
        twice.extend([
            land.clone(),
            start_detach.clone(),
            finish_detach.clone(),
            send(p),
            send(p),
            drop(p),
        ]);
        validate_peer_wal_trace(Rules::ALL, &twice).expect("a second request may find nothing");
        twice.push(drop(p));
        let err = validate_peer_wal_trace(Rules::ALL, &twice)
            .expect_err("one replica must not be dropped twice");
        assert_eq!(err.failed_at, 9, "must fail at the second removal: {err}");

        // Once it is issued, the head may name the peer, whatever lands or is done later.
        let mut issued = attaching.clone();
        issued.extend([
            send(p),
            land.clone(),
            start_detach.clone(),
            finish_detach.clone(),
            drop(p),
        ]);
        let err = validate_peer_wal_trace(Rules::ALL, &issued)
            .expect_err("a peer the head may name must not be asked to drop");
        assert_eq!(err.failed_at, 3, "must fail at the request: {err}");

        // Closing while a hand-off waits for S3 clears the head, then drops both peers.
        let mut closed = attaching;
        closed.extend([
            land,
            PeerWalTraceEvent::StartBackupDrain { backup_host: 2 },
            PeerWalTraceEvent::StartHandoff {
                host: 1,
                writer_epoch: 1,
                old_peer: p,
                new_peer: p2,
                watermark: 1,
                need_cold: 0,
            },
            start_detach,
            finish_detach,
            send(p),
            send(p2),
            drop(p2),
            drop(p),
        ]);
        validate_peer_wal_trace(Rules::ALL, &closed).expect("closing in a hand-off may drop both");

        // Either request may be lost, and the backup then sweeps its replica.
        let sweep = |p: PeerRef| PeerWalTraceEvent::SweepReplica {
            backup_host: p.host,
            backup_inc: p.inc,
            writer_epoch: p.epoch,
        };
        closed.truncate(closed.len() - 2);
        closed.extend([sweep(p2), sweep(p)]);
        validate_peer_wal_trace(Rules::ALL, &closed).expect("or leave both to be swept");

        let start =
            closed.iter().position(|ev| matches!(ev, PeerWalTraceEvent::StartDetach { .. }));
        let mut handed = closed[..start.unwrap()].to_vec();
        handed.extend([
            PeerWalTraceEvent::IssueHandoffCas {
                host: 1,
                writer_epoch: 1,
                old_peer: p,
                new_peer: p2,
                cold: 0,
                need_cold: 0,
            },
            PeerWalTraceEvent::LandHandoffCas {
                host: 1,
                writer_epoch: 1,
                old_peer: p,
                new_peer: p2,
            },
            send(p),
            sweep(p),
        ]);
        validate_peer_wal_trace(Rules::ALL, &handed).expect("a hand-off's old peer may be swept");
    }
    /// A CAS that names a peer, of an attach or a hand-off, issued and not heard of as another host
    /// takes the cell: whether it landed, the head the taker finds says, and its writer may not ask
    /// the peer to drop either way.
    #[test]
    fn a_cas_nobody_heard_of_may_have_landed() {
        let (p, p2) = (peer(1, 2, 1), peer(1, 3, 1));
        let take = |host, head_epoch, head_peer| PeerWalTraceEvent::Take {
            host,
            head_epoch,
            head_peer,
            as_orphan_drain: false,
            forced_lost: false,
        };
        let attach = vec![
            take(1, 1, None),
            PeerWalTraceEvent::StartAttach { host: 1, writer_epoch: 1, target: p },
            PeerWalTraceEvent::IssueAttachCas { host: 1, writer_epoch: 1, target: p },
        ];
        let mut handoff = attach.clone();
        handoff.extend([
            PeerWalTraceEvent::LandAttachCas { host: 1, writer_epoch: 1, peer: p },
            PeerWalTraceEvent::StartBackupDrain { backup_host: 2 },
            PeerWalTraceEvent::StartHandoff {
                host: 1,
                writer_epoch: 1,
                old_peer: p,
                new_peer: p2,
                watermark: 1,
                need_cold: 0,
            },
            PeerWalTraceEvent::IssueHandoffCas {
                host: 1,
                writer_epoch: 1,
                old_peer: p,
                new_peer: p2,
                cold: 0,
                need_cold: 0,
            },
        ]);
        for (issued, before, named) in [(attach, None, p), (handoff, Some(p), p2)] {
            for crashed in [false, true] {
                for found in [before, Some(named)] {
                    let mut taken = issued.clone();
                    if crashed {
                        taken.push(PeerWalTraceEvent::CrashHost { host: 1 });
                    }
                    taken.push(take(3, 2, found));
                    validate_peer_wal_trace(Rules::ALL, &taken).unwrap_or_else(|err| {
                        panic!("{named:?} issued, {found:?} found, crashed {crashed}: {err}")
                    });
                    if crashed {
                        continue;
                    }
                    // Its writer hears that it was taken from, or nothing: the peer the head doesn't
                    // name sweeps its replica.
                    if found != Some(named) {
                        let mut swept = taken.clone();
                        swept.push(PeerWalTraceEvent::SweepReplica {
                            backup_host: named.host,
                            backup_inc: named.inc,
                            writer_epoch: named.epoch,
                        });
                        validate_peer_wal_trace(Rules::ALL, &swept).unwrap_or_else(|err| {
                            panic!("{named:?} swept, {found:?} found: {err}")
                        });
                    }
                    // Or that it landed, which it did only if the taker found it.
                    let mut heard = taken.clone();
                    heard.push(match before {
                        None => PeerWalTraceEvent::LandAttachCas {
                            host: 1,
                            writer_epoch: 1,
                            peer: named,
                        },
                        Some(old_peer) => PeerWalTraceEvent::LandHandoffCas {
                            host: 1,
                            writer_epoch: 1,
                            old_peer,
                            new_peer: named,
                        },
                    });
                    let landed = validate_peer_wal_trace(Rules::ALL, &heard);
                    assert_eq!(landed.is_ok(), found == Some(named), "{named:?}, {found:?} found");
                    let request = PeerWalTraceEvent::SendDropReplica {
                        host: 1,
                        backup_host: named.host,
                        backup_inc: named.inc,
                        writer_epoch: named.epoch,
                    };
                    taken.push(request);
                    let err = validate_peer_wal_trace(Rules::ALL, &taken)
                        .expect_err("a peer the head may have named must not be asked to drop");
                    assert_eq!(err.failed_at + 1, taken.len(), "{named:?}, {found:?}: {err}");
                }
            }
        }
    }
    /// An attach given up with its CAS out, which may land, unheard of, until its writer hears of a
    /// later one: its peer may sweep the replica, but not be asked to drop it, even through the
    /// stream of a second attach, nor may its landing stand in for that of a later hand-off.
    #[test]
    fn an_attach_given_up_may_still_have_landed() {
        let (p, p2) = (peer(1, 3, 1), peer(1, 2, 1));
        let take = |host, head_epoch, head_peer| PeerWalTraceEvent::Take {
            host,
            head_epoch,
            head_peer,
            as_orphan_drain: false,
            forced_lost: false,
        };
        let start = |target| PeerWalTraceEvent::StartAttach { host: 1, writer_epoch: 1, target };
        let issue = |target| PeerWalTraceEvent::IssueAttachCas { host: 1, writer_epoch: 1, target };
        let given_up = vec![take(1, 1, None), start(p), issue(p)];

        let mut swept = given_up.clone();
        swept.push(PeerWalTraceEvent::SweepReplica {
            backup_host: p.host,
            backup_inc: p.inc,
            writer_epoch: p.epoch,
        });
        validate_peer_wal_trace(Rules::ALL, &swept).expect("its stream ended with it");

        let mut asked = given_up.clone();
        asked.extend([
            start(p),
            PeerWalTraceEvent::SendDropReplica {
                host: 1,
                backup_host: p.host,
                backup_inc: p.inc,
                writer_epoch: p.epoch,
            },
        ]);
        let err = validate_peer_wal_trace(Rules::ALL, &asked)
            .expect_err("the head may name the peer since the first attach");
        assert_eq!(err.failed_at, 4, "must fail at the request: {err}");

        let mut handed = given_up;
        handed.extend([
            start(p2),
            issue(p2),
            PeerWalTraceEvent::LandAttachCas { host: 1, writer_epoch: 1, peer: p2 },
            PeerWalTraceEvent::StartBackupDrain { backup_host: p2.host },
            PeerWalTraceEvent::StartHandoff {
                host: 1,
                writer_epoch: 1,
                old_peer: p2,
                new_peer: p,
                watermark: 1,
                need_cold: 0,
            },
            PeerWalTraceEvent::IssueHandoffCas {
                host: 1,
                writer_epoch: 1,
                old_peer: p2,
                new_peer: p,
                cold: 0,
                need_cold: 0,
            },
            take(3, 2, Some(p2)),
        ]);
        validate_peer_wal_trace(Rules::ALL, &handed).expect("the hand-off never landed");
        handed.push(PeerWalTraceEvent::LandHandoffCas {
            host: 1,
            writer_epoch: 1,
            old_peer: p2,
            new_peer: p,
        });
        let err = validate_peer_wal_trace(Rules::ALL, &handed)
            .expect_err("the taker found that it never landed");
        assert_eq!(err.failed_at + 1, handed.len(), "must fail as it lands: {err}");

        // Its peer, which the head names since it landed, takes the cell to drain it.
        let mut drained = vec![take(1, 1, None), start(p), issue(p)];
        drained.push(PeerWalTraceEvent::Take {
            host: p.host,
            head_epoch: 2,
            head_peer: Some(p),
            as_orphan_drain: true,
            forced_lost: false,
        });
        validate_peer_wal_trace(Rules::ALL, &drained).expect("its stream ended");
        let mut attached = vec![take(1, 1, None), start(p), issue(p)];
        attached.push(PeerWalTraceEvent::LandAttachCas { host: 1, writer_epoch: 1, peer: p });
        attached.extend(drained.last().cloned());
        validate_peer_wal_trace(Rules::ALL, &attached)
            .expect_err("a writer with a stream to it isn't lost");

        // Tried again for the same peer after another took the cell, the writer hears that it landed.
        let mut again = vec![take(1, 1, None), start(p), issue(p), take(2, 2, Some(p))];
        again.extend([
            start(p),
            issue(p),
            PeerWalTraceEvent::LandAttachCas { host: 1, writer_epoch: 1, peer: p },
        ]);
        validate_peer_wal_trace(Rules::ALL, &again).expect("the first landed");

        // Once a later one lands, naming another, the first peer may be asked.
        let request = |peer: PeerRef| PeerWalTraceEvent::SendDropReplica {
            host: 1,
            backup_host: peer.host,
            backup_inc: peer.inc,
            writer_epoch: peer.epoch,
        };
        let mut superseded = vec![take(1, 1, None), start(p), issue(p), start(p2), issue(p2)];
        superseded.push(PeerWalTraceEvent::LandAttachCas { host: 1, writer_epoch: 1, peer: p2 });
        superseded.push(request(p));
        validate_peer_wal_trace(Rules::ALL, &superseded).expect("the head names the other");
        superseded.pop();
        superseded.push(request(p2));
        validate_peer_wal_trace(Rules::ALL, &superseded).expect_err("the head names it");
    }
}
