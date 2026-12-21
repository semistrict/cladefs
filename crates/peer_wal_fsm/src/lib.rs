// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Pure Sans-I/O writer-side Peer WAL (`f = 1`) control state machine.
//!
//! Shared directly between:
//! - Production replication (`local_cell::peer_wal::replicator::PeerWalReplicator`), parameterized
//!   with `P = WalPeer`, `S = u64`, and [`StrictPolicy`] (zero-sized, zero runtime cost).
//! - Exhaustive model checking (`spec_models::peer_wal::PeerWalModel`), parameterized with
//!   `P = PeerRef`, `S = u8`, and its toggleable `Rules` policy so every rule-removal mutation
//!   exercises the exact same transition logic production runs.

use core::fmt::Debug;
use core::hash::Hash;

/// Commit sequence number domain (`u64` in production, `u8` in Stateright models for compact BFS
/// state fingerprints).
pub trait Seq: Copy + Ord + Eq + Hash + Debug {
    /// Zero / no-commit sequence number.
    const ZERO: Self;
    /// Next sequence number, saturating at the type's maximum.
    fn saturating_next(self) -> Self;
    /// Previous sequence number, saturating at `ZERO`.
    fn saturating_prev(self) -> Self;
}

impl Seq for u8 {
    const ZERO: Self = 0;

    #[inline]
    fn saturating_next(self) -> Self {
        self.saturating_add(1)
    }

    #[inline]
    fn saturating_prev(self) -> Self {
        self.saturating_sub(1)
    }
}

impl Seq for u64 {
    const ZERO: Self = 0;

    #[inline]
    fn saturating_next(self) -> Self {
        self.saturating_add(1)
    }

    #[inline]
    fn saturating_prev(self) -> Self {
        self.saturating_sub(1)
    }
}

/// Protocol safety policy for [`WriterCtrl`].
///
/// Production uses [`StrictPolicy`] (a ZST whose methods are constant `true`, so every branch
/// compiles away). `spec_models::peer_wal` implements this trait for its `Rules` struct to verify
/// that disabling any single rule violates a safety invariant.
pub trait CtrlPolicy: Copy {
    /// `<C>head.wal_peer = Some(peer)` must land before any commit ACKs via `peer`.
    #[inline]
    fn cas_before_ack(self) -> bool {
        true
    }

    /// Handoff CAS `old -> new_peer` must wait until `cold >= need_cold` (`>= watermark - 1`).
    #[inline]
    fn handoff_waits_cold_watermark(self) -> bool {
        true
    }

    /// During handoff, commits `>= watermark` must dual-ack on both `old` and `new_peer` until CAS
    /// succeeds.
    #[inline]
    fn dual_ack_until_cas_done(self) -> bool {
        true
    }

    /// Handoff may abort back to `Attached { peer: old }` only before the handoff CAS is issued.
    #[inline]
    fn abort_only_before_cas(self) -> bool {
        true
    }

    /// Mid-segment continuations routed to `old` alone during handoff (and failed `new_peer`
    /// appends before CAS is issued) must extend `need_cold` so S3 covers them before CAS swaps
    /// `old -> new_peer`.
    #[inline]
    fn extend_need_cold_on_old_only(self) -> bool {
        true
    }

    /// Routing a handoff commit to `old` alone (`HandoffOldOnly`) is allowed only before the
    /// handoff CAS is issued (`!cas_sent`).
    #[inline]
    fn handoff_old_only_before_cas(self) -> bool {
        true
    }

    /// Uncontrolled failover must wait for `cold >= max_peer_acked` before clearing `old`.
    #[inline]
    fn failover_waits_cold_ack(self) -> bool {
        true
    }

    /// Clean writer detach must wait for `cold >= max(committed, max_peer_acked)` before clearing
    /// `old`.
    #[inline]
    fn detach_waits_cold_ack(self) -> bool {
        true
    }
}

/// Production policy: every safety invariant is unconditionally enforced at zero runtime cost.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct StrictPolicy;

impl CtrlPolicy for StrictPolicy {}

/// Control state of a serving writer's backup peer attachment.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum PeerCtrl<P, S> {
    /// No backup peer attached; commits wait for S3 `Uploaded`.
    Detached,
    /// Opening/attaching `target` via `<C>head` CAS (may be in flight).
    Attaching { target: P, cas_sent: bool },
    /// Steady state: `<C>head.wal_peer == Some(peer)`.
    Attached { peer: P },
    /// Zero-pause controlled handoff `old -> new_peer`:
    /// - commits `>= watermark` whose segment `new_peer` can decode tee to both `old` and
    ///   `new_peer` (dual-acked until CAS lands),
    /// - mid-segment continuations routed to `old` alone extend `need_cold` so S3 holds that
    ///   segment before CAS swaps `old -> new_peer`,
    /// - CAS waits until `cold >= need_cold` (initialized to `watermark - 1`),
    /// - `old` is dropped only after CAS succeeds.
    Handoff { old: P, new_peer: P, watermark: S, need_cold: S, cas_sent: bool },
    /// Uncontrolled failure or no-replacement drain of `old`: falling back to S3 until
    /// `cold >= max_peer_acked` before clearing `old` from `<C>head` and dropping it.
    Failover { old: P },
    /// Clean writer shutdown: waiting for `cold >= committed` before clearing `head_peer = None`.
    Detaching { old: P, cas_sent: bool },
}

impl<P, S: Copy> PeerCtrl<P, S> {
    /// Maps every peer identifier in this control state (used by Stateright's `Representative`
    /// host-symmetry reduction).
    pub fn map_peers<Q>(self, mut f: impl FnMut(P) -> Q) -> PeerCtrl<Q, S> {
        match self {
            Self::Detached => PeerCtrl::Detached,
            Self::Attaching { target, cas_sent } => {
                PeerCtrl::Attaching { target: f(target), cas_sent }
            }
            Self::Attached { peer } => PeerCtrl::Attached { peer: f(peer) },
            Self::Handoff { old, new_peer, watermark, need_cold, cas_sent } => PeerCtrl::Handoff {
                old: f(old),
                new_peer: f(new_peer),
                watermark,
                need_cold,
                cas_sent,
            },
            Self::Failover { old } => PeerCtrl::Failover { old: f(old) },
            Self::Detaching { old, cas_sent } => PeerCtrl::Detaching { old: f(old), cas_sent },
        }
    }
}

/// Replication route chosen for one commit record by [`WriterCtrl::plan_replicate`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplicateDecision<P> {
    /// Detached and caller allowed eager attachment before routing.
    NeedAttach,
    /// Steady state: replicate to `peer` (racing S3 cold ack).
    Attached(P),
    /// Controlled handoff: dual-ack on both `old` and `new_peer` (racing S3 cold ack).
    HandoffDual { old: P, new_peer: P },
    /// Controlled handoff mid-segment continuation (or pre-watermark commit): replicate to `old`
    /// alone and extend `need_cold`; `urge_upload` is true when `seq >= watermark`.
    HandoffOldOnly { old: P, urge_upload: bool },
    /// Do not ACK on any peer; wait for S3 cold ack.
    ColdOnly,
}

/// Next step of the controlled handoff CAS barrier returned by [`WriterCtrl::handoff_cas_step`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HandoffCasStep<S> {
    /// `cold >= need_cold` (or policy mutated off): `cas_sent` is now `true`; issue `<C>head` CAS.
    IssueCas,
    /// `cold < need_cold`: urge and wait for S3 cold ack to reach `need_cold` before retrying.
    WaitCold(S),
    /// Not in `Handoff`, or CAS has already been issued.
    NotReady,
}

/// Pure writer-side Peer WAL control state: tracks highest submitted/committed sequence, highest
/// peer-acknowledged sequence, and the active [`PeerCtrl`] attachment state machine.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct WriterCtrl<P, S> {
    /// Highest local commit submitted/created by this writer.
    pub committed: S,
    /// Highest commit acknowledged to a guest via a backup peer.
    pub max_peer_acked: S,
    /// Current backup peer attachment/handoff/failover/detach control state.
    pub ctrl: PeerCtrl<P, S>,
}

impl<P, S: Seq> WriterCtrl<P, S> {
    /// Initializes a serving writer at `initial_cold` with no backup peer attached.
    #[inline]
    pub const fn new(initial_cold: S) -> Self {
        Self { committed: initial_cold, max_peer_acked: initial_cold, ctrl: PeerCtrl::Detached }
    }

    /// Maps every peer identifier in `ctrl` (used for Stateright host-symmetry canonicalization).
    pub fn map_peers<Q>(self, f: impl FnMut(P) -> Q) -> WriterCtrl<Q, S> {
        WriterCtrl {
            committed: self.committed,
            max_peer_acked: self.max_peer_acked,
            ctrl: self.ctrl.map_peers(f),
        }
    }

    /// Records a newly created/submitted local commit sequence.
    #[inline]
    pub fn note_commit(&mut self, seq: S) {
        if seq > self.committed {
            self.committed = seq;
        }
    }

    /// Records that `seq` was acknowledged to the guest via a backup peer.
    #[inline]
    pub fn note_peer_ack(&mut self, seq: S) {
        if seq > self.max_peer_acked {
            self.max_peer_acked = seq;
        }
    }

    /// Backup peer currently published in `<C>head.wal_peer`, if any.
    pub fn head_peer(&self) -> Option<&P> {
        match &self.ctrl {
            PeerCtrl::Attached { peer } => Some(peer),
            PeerCtrl::Handoff { old, .. }
            | PeerCtrl::Failover { old }
            | PeerCtrl::Detaching { old, .. } => Some(old),
            PeerCtrl::Detached | PeerCtrl::Attaching { .. } => None,
        }
    }

    /// True if currently in steady-state `Attached` or zero-pause `Handoff`.
    #[inline]
    pub fn is_attached_or_handoff(&self) -> bool {
        matches!(self.ctrl, PeerCtrl::Attached { .. } | PeerCtrl::Handoff { .. })
    }

    /// Begins attaching `target` (`Detached -> Attaching { target, cas_sent: false }`).
    pub fn start_attach(&mut self, target: P) -> bool {
        if matches!(self.ctrl, PeerCtrl::Detached) {
            self.ctrl = PeerCtrl::Attaching { target, cas_sent: false };
            true
        } else {
            false
        }
    }

    /// Marks the attach `<C>head` CAS as in flight (`cas_sent: false -> true`).
    pub fn issue_attach_cas(&mut self) -> bool {
        match &mut self.ctrl {
            PeerCtrl::Attaching { cas_sent, .. } if !*cas_sent => {
                *cas_sent = true;
                true
            }
            _ => false,
        }
    }

    /// Completes an in-flight attach CAS (`Attaching { target, cas_sent: true } -> Attached`).
    pub fn complete_attach_cas(&mut self) -> Option<P>
    where
        P: Clone,
    {
        if !matches!(self.ctrl, PeerCtrl::Attaching { cas_sent: true, .. }) {
            return None;
        }
        let PeerCtrl::Attaching { target, .. } =
            core::mem::replace(&mut self.ctrl, PeerCtrl::Detached)
        else {
            unreachable!();
        };
        self.ctrl = PeerCtrl::Attached { peer: target.clone() };
        Some(target)
    }

    /// Aborts an attachment attempt back to `Detached`, returning the unused `target`.
    pub fn abort_attach(&mut self) -> Option<P> {
        if !matches!(self.ctrl, PeerCtrl::Attaching { .. }) {
            return None;
        }
        let PeerCtrl::Attaching { target, .. } =
            core::mem::replace(&mut self.ctrl, PeerCtrl::Detached)
        else {
            unreachable!();
        };
        Some(target)
    }

    /// Plans how to replicate commit `seq`, advancing `committed` and (during handoff mid-segment
    /// continuations before CAS is issued) extending `need_cold`.
    pub fn plan_replicate<Pol: CtrlPolicy>(
        &mut self,
        seq: S,
        allow_attach: bool,
        mut can_accept: impl FnMut(&P) -> bool,
        policy: Pol,
    ) -> ReplicateDecision<P>
    where
        P: Clone,
    {
        self.note_commit(seq);
        match &mut self.ctrl {
            PeerCtrl::Detached => {
                if allow_attach {
                    ReplicateDecision::NeedAttach
                } else {
                    ReplicateDecision::ColdOnly
                }
            }
            PeerCtrl::Attaching { .. } | PeerCtrl::Failover { .. } | PeerCtrl::Detaching { .. } => {
                ReplicateDecision::ColdOnly
            }
            PeerCtrl::Attached { peer } => {
                if can_accept(peer) {
                    ReplicateDecision::Attached(peer.clone())
                } else {
                    ReplicateDecision::ColdOnly
                }
            }
            PeerCtrl::Handoff { old, new_peer, watermark, need_cold, cas_sent } => {
                if seq >= *watermark && can_accept(new_peer) {
                    if can_accept(old) {
                        ReplicateDecision::HandoffDual {
                            old: old.clone(),
                            new_peer: new_peer.clone(),
                        }
                    } else {
                        ReplicateDecision::ColdOnly
                    }
                } else if can_accept(old) && (!*cas_sent || !policy.handoff_old_only_before_cas()) {
                    if policy.extend_need_cold_on_old_only() && seq > *need_cold {
                        *need_cold = seq;
                    }
                    ReplicateDecision::HandoffOldOnly {
                        old: old.clone(),
                        urge_upload: seq >= *watermark,
                    }
                } else {
                    ReplicateDecision::ColdOnly
                }
            }
        }
    }

    /// Returns whether commit `seq` may be acknowledged to the guest via backup peer(s) given
    /// `holds(peer)` indicating whether `peer` durably holds `seq`.
    ///
    /// During `Handoff`, commits `<= need_cold` (covering both `< watermark` and any mid-segment
    /// `HandoffOldOnly` continuations that extended `need_cold`) are guaranteed to reach S3 before
    /// CAS swaps `old -> new_peer`, so `old` alone suffices; commits `> need_cold` must dual-ack
    /// on both `old` and `new_peer`.
    pub fn can_ack_via_peer<Pol: CtrlPolicy>(
        &self,
        seq: S,
        mut holds: impl FnMut(&P) -> bool,
        policy: Pol,
    ) -> bool {
        match &self.ctrl {
            PeerCtrl::Detached | PeerCtrl::Failover { .. } | PeerCtrl::Detaching { .. } => false,
            PeerCtrl::Attaching { target, .. } => !policy.cas_before_ack() && holds(target),
            PeerCtrl::Attached { peer } => holds(peer),
            PeerCtrl::Handoff { old, new_peer, watermark, need_cold, .. } => {
                let old_ok = holds(old);
                let new_ok = seq <= *need_cold || holds(new_peer);
                if policy.dual_ack_until_cas_done() {
                    old_ok && new_ok
                } else {
                    old_ok || (seq >= *watermark && new_ok)
                }
            }
        }
    }

    /// Records that `new_peer`'s append failed during a `HandoffDual` commit before CAS was
    /// issued, extending `need_cold` so S3 must cover `seq` before swapping to `new_peer`.
    pub fn note_handoff_new_append_failed<Pol: CtrlPolicy>(&mut self, seq: S, policy: Pol) {
        if let PeerCtrl::Handoff { need_cold, cas_sent, .. } = &mut self.ctrl
            && !*cas_sent
            && policy.extend_need_cold_on_old_only()
            && seq > *need_cold
        {
            *need_cold = seq;
        }
    }

    /// Begins zero-pause controlled handoff `expected_old -> new_peer`.
    ///
    /// Computes `watermark = max(committed, max_peer_acked) + 1` and `need_cold = watermark - 1`
    /// atomically so every prior commit ACKed on `old` alone is uploaded to S3 before CAS swaps
    /// `old -> new_peer`.
    pub fn start_handoff(&mut self, expected_old: &P, new_peer: P) -> Option<(S, S)>
    where
        P: PartialEq,
    {
        if !matches!(&self.ctrl, PeerCtrl::Attached { peer } if peer == expected_old) {
            return None;
        }
        let PeerCtrl::Attached { peer: old } =
            core::mem::replace(&mut self.ctrl, PeerCtrl::Detached)
        else {
            unreachable!();
        };
        let base = self.committed.max(self.max_peer_acked);
        let watermark = base.saturating_next();
        let need_cold = watermark.saturating_prev();
        self.ctrl = PeerCtrl::Handoff { old, new_peer, watermark, need_cold, cas_sent: false };
        Some((watermark, need_cold))
    }

    /// Read-only check for whether the handoff CAS may be issued at S3 watermark `cold`.
    pub fn can_issue_handoff_cas<Pol: CtrlPolicy>(&self, cold: S, policy: Pol) -> bool {
        matches!(
            self.ctrl,
            PeerCtrl::Handoff { need_cold, cas_sent: false, .. }
                if cold >= need_cold || !policy.handoff_waits_cold_watermark()
        )
    }

    /// Atomically checks the handoff cold barrier and marks `cas_sent = true` when ready.
    pub fn handoff_cas_step<Pol: CtrlPolicy>(&mut self, cold: S, policy: Pol) -> HandoffCasStep<S> {
        match &mut self.ctrl {
            PeerCtrl::Handoff { need_cold, cas_sent, .. } if !*cas_sent => {
                if cold >= *need_cold || !policy.handoff_waits_cold_watermark() {
                    *cas_sent = true;
                    HandoffCasStep::IssueCas
                } else {
                    HandoffCasStep::WaitCold(*need_cold)
                }
            }
            _ => HandoffCasStep::NotReady,
        }
    }

    /// Completes an in-flight handoff CAS (`Handoff { cas_sent: true } -> Attached { new_peer }`),
    /// returning `(old, new_peer, watermark)` so the caller can drop `old` (`drop_after_cas`).
    pub fn complete_handoff_cas(&mut self) -> Option<(P, P, S)>
    where
        P: Clone,
    {
        if !matches!(self.ctrl, PeerCtrl::Handoff { cas_sent: true, .. }) {
            return None;
        }
        let PeerCtrl::Handoff { old, new_peer, watermark, .. } =
            core::mem::replace(&mut self.ctrl, PeerCtrl::Detached)
        else {
            unreachable!();
        };
        self.ctrl = PeerCtrl::Attached { peer: new_peer.clone() };
        Some((old, new_peer, watermark))
    }

    /// Read-only check for whether an in-progress handoff may abort back to `Attached { old }`.
    pub fn can_abort_handoff<Pol: CtrlPolicy>(&self, policy: Pol) -> bool {
        matches!(
            self.ctrl,
            PeerCtrl::Handoff { cas_sent, .. } if !cas_sent || !policy.abort_only_before_cas()
        )
    }

    /// Aborts a handoff back to `Attached { peer: old }`, returning the discarded `new_peer`.
    pub fn abort_handoff<Pol: CtrlPolicy>(&mut self, policy: Pol) -> Option<P> {
        if !self.can_abort_handoff(policy) {
            return None;
        }
        let PeerCtrl::Handoff { old, new_peer, .. } =
            core::mem::replace(&mut self.ctrl, PeerCtrl::Detached)
        else {
            unreachable!();
        };
        self.ctrl = PeerCtrl::Attached { peer: old };
        Some(new_peer)
    }

    /// Transitions `Attached { expected_old } -> Failover { old }`, returning the cold watermark
    /// target (`max(committed, max_peer_acked)`) that S3 should cover before clearing `old`.
    pub fn enter_failover_from_attached(&mut self, expected_old: &P) -> Option<S>
    where
        P: PartialEq,
    {
        if !matches!(&self.ctrl, PeerCtrl::Attached { peer } if peer == expected_old) {
            return None;
        }
        let PeerCtrl::Attached { peer: old } =
            core::mem::replace(&mut self.ctrl, PeerCtrl::Detached)
        else {
            unreachable!();
        };
        self.ctrl = PeerCtrl::Failover { old };
        Some(self.failover_cold_target())
    }

    /// Transitions `Handoff { old, new_peer, .. } -> Failover { old }` after a failed handoff CAS,
    /// returning `(old, new_peer)`.
    pub fn enter_failover_from_handoff(&mut self) -> Option<(P, P)>
    where
        P: Clone,
    {
        if !matches!(self.ctrl, PeerCtrl::Handoff { .. }) {
            return None;
        }
        let PeerCtrl::Handoff { old, new_peer, .. } =
            core::mem::replace(&mut self.ctrl, PeerCtrl::Detached)
        else {
            unreachable!();
        };
        self.ctrl = PeerCtrl::Failover { old: old.clone() };
        Some((old, new_peer))
    }

    /// Registers a predecessor's backup peer `old` preserved across takeover so background S3
    /// upload finishes through `recovered_commit` before clearing `<C>head.wal_peer`.
    pub fn start_recovery_failover(&mut self, old: P, recovered_commit: S) {
        self.note_peer_ack(recovered_commit);
        self.note_commit(recovered_commit);
        self.ctrl = PeerCtrl::Failover { old };
    }

    /// Cold watermark target to urge during failover (`max(committed, max_peer_acked)`).
    #[inline]
    pub fn failover_cold_target(&self) -> S {
        self.committed.max(self.max_peer_acked)
    }

    /// Read-only check for whether failover may clear `<C>head.wal_peer` at S3 watermark `cold`.
    pub fn can_finish_failover<Pol: CtrlPolicy>(&self, cold: S, policy: Pol) -> bool {
        matches!(self.ctrl, PeerCtrl::Failover { .. })
            && (cold >= self.max_peer_acked || !policy.failover_waits_cold_ack())
    }

    /// Completes failover (`Failover { old } -> Detached`) once the cold barrier is satisfied.
    pub fn finish_failover<Pol: CtrlPolicy>(&mut self, cold: S, policy: Pol) -> Option<P> {
        if !self.can_finish_failover(cold, policy) {
            return None;
        }
        let PeerCtrl::Failover { old } = core::mem::replace(&mut self.ctrl, PeerCtrl::Detached)
        else {
            unreachable!();
        };
        Some(old)
    }

    /// Starts clean writer shutdown (`Attached { old } -> Detaching { old, cas_sent: false }`).
    pub fn start_detach(&mut self) -> bool {
        if !matches!(self.ctrl, PeerCtrl::Attached { .. }) {
            return false;
        }
        let PeerCtrl::Attached { peer: old } =
            core::mem::replace(&mut self.ctrl, PeerCtrl::Detached)
        else {
            unreachable!();
        };
        self.ctrl = PeerCtrl::Detaching { old, cas_sent: false };
        true
    }

    /// Cold watermark target required before clean writer shutdown clears `<C>head.wal_peer`.
    #[inline]
    pub fn detach_cold_target(&self, external_committed: S) -> S {
        self.committed.max(self.max_peer_acked).max(external_committed)
    }

    /// Read-only check for whether clean writer detach may clear `<C>head.wal_peer` at `cold`.
    pub fn can_finish_detach<Pol: CtrlPolicy>(&self, cold: S, policy: Pol) -> bool {
        matches!(self.ctrl, PeerCtrl::Detaching { .. })
            && (cold >= self.committed.max(self.max_peer_acked) || !policy.detach_waits_cold_ack())
    }

    /// Completes clean writer detach (`Detaching { old } -> Detached`) once the cold barrier holds.
    pub fn finish_detach<Pol: CtrlPolicy>(&mut self, cold: S, policy: Pol) -> Option<P> {
        if !self.can_finish_detach(cold, policy) {
            return None;
        }
        let PeerCtrl::Detaching { old, .. } =
            core::mem::replace(&mut self.ctrl, PeerCtrl::Detached)
        else {
            unreachable!();
        };
        Some(old)
    }

    /// Resets `ctrl` to `Detached` during final writer shutdown, returning the previous state so
    /// the caller can drop any attached peer streams after `<C>head.wal_peer = None` lands.
    pub fn take_for_shutdown(&mut self) -> PeerCtrl<P, S> {
        core::mem::replace(&mut self.ctrl, PeerCtrl::Detached)
    }
}
