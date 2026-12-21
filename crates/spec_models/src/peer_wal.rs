// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Explicit-state Stateright protocol model for process-scoped NVMe Peer WAL (`f = 1`).
//!
//! Models `docs/design/peer-wal.md`:
//! - Bucket `<C>head` (`head_epoch`, `head_peer`, `cold` acknowledged S3 end, `lost_peer`).
//! - Per-host process-scoped NVMe replica logs (`replica[h]`) and in-memory fence promises
//!   (`promised[h]`), wiped on daemon restart with a fresh `inc[h]`.
//! - Live and zombie writers, in-flight conditional writes (CAS), zero-pause make-before-break
//!   controlled backup handoff (`B1 -> B2`), uncontrolled backup failover via S3, uncontrolled
//!   writer crash recovery (`Take -> FenceAndRead -> Upload -> Reanchor`), orphan self-drain on
//!   the backup peer, and explicit operator double-loss declaration.

use peer_wal_fsm::{CtrlPolicy, HandoffCasStep, ReplicateDecision, WriterCtrl};
use stateright::{Model, Property, Representative};

pub const NUM_HOSTS: usize = 3;

#[inline]
const fn idx(h: u8) -> usize {
    (h - 1) as usize
}

/// Identifies a specific backup peer process attached to `<C>head`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct PeerRef {
    pub epoch: u8,
    pub host: u8,
    pub inc: u8,
}

impl PeerRef {
    fn permute(self, map: [u8; NUM_HOSTS]) -> Self {
        Self { host: map[idx(self.host)], ..self }
    }
}

/// Process-scoped NVMe replica log held on a backup host for one writer epoch.
/// Stores contiguous commits in `(base..=end]` (and per-commit bitmask `held_mask` when
/// `allow_mid_segment` is enabled so skipped mid-segment continuations and failed handoff appends
/// are checked for gap-free recovery).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ReplicaLog {
    pub writer_epoch: u8,
    pub base: u8,
    pub end: u8,
    pub held_mask: u8,
}

impl ReplicaLog {
    #[inline]
    const fn bit(seq: u8) -> u8 {
        1u8 << (seq - 1)
    }

    #[inline]
    fn holds(&self, seq: u8, mid_segment_mode: bool) -> bool {
        if mid_segment_mode {
            seq >= 1 && (self.held_mask & Self::bit(seq)) != 0
        } else {
            self.end >= seq
        }
    }

    /// Walks contiguous commits strictly above `cold`. Returns `Err(())` if the replica holds any
    /// commit past a missing commit (gap corruption).
    fn contiguous_from(&self, cold: u8, mid_segment_mode: bool) -> Result<u8, ()> {
        if !mid_segment_mode {
            return if self.base > cold { Err(()) } else { Ok(self.end.max(cold)) };
        }
        let mut cur = cold;
        while cur < 8 && (self.held_mask & (1u8 << cur)) != 0 {
            cur += 1;
        }
        if cur < 8 && (self.held_mask >> cur) != 0 { Err(()) } else { Ok(cur) }
    }
}

/// Control state of a serving writer's backup peer attachment (shared directly with
/// `local_cell::peer_wal::replicator` via [`peer_wal_fsm`]).
pub type PeerCtrl = peer_wal_fsm::PeerCtrl<PeerRef, u8>;

/// Per-host writer session (may remain live as a zombie after another host bumps `head_epoch`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum WriterPhase {
    /// Took `<C>head` (`epoch`) preserving `prev_peer`; must fence & read `prev_peer` and upload
    /// recovered tail to S3 before clearing/replacing `head_peer` and serving.
    Recovering {
        epoch: u8,
        prev_peer: PeerRef,
        fenced: bool,
        recovered_end: u8,
        orphan_drain: bool,
    },
    /// Active (or zombie) writer serving commits in `epoch`, running the shared [`WriterCtrl`]
    /// state machine.
    ///
    /// Bitmasks (`cont_mask`, `old_only_mask`, `cold_only_mask`) are only non-zero when
    /// `allow_mid_segment` is enabled, tracking mid-segment continuations and per-commit routing
    /// decisions returned by [`WriterCtrl::plan_replicate`].
    Serving {
        epoch: u8,
        writer: WriterCtrl<PeerRef, u8>,
        cont_mask: u8,
        old_only_mask: u8,
        cold_only_mask: u8,
    },
}

impl WriterPhase {
    fn serving(epoch: u8, initial_cold: u8) -> Self {
        Self::Serving {
            epoch,
            writer: WriterCtrl::new(initial_cold),
            cont_mask: 0,
            old_only_mask: 0,
            cold_only_mask: 0,
        }
    }

    fn permute(self, map: [u8; NUM_HOSTS]) -> Self {
        match self {
            Self::Recovering { epoch, prev_peer, fenced, recovered_end, orphan_drain } => {
                Self::Recovering {
                    epoch,
                    prev_peer: prev_peer.permute(map),
                    fenced,
                    recovered_end,
                    orphan_drain,
                }
            }
            Self::Serving { epoch, writer, cont_mask, old_only_mask, cold_only_mask } => {
                Self::Serving {
                    epoch,
                    writer: writer.map_peers(|p| p.permute(map)),
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                }
            }
        }
    }
}

/// Toggleable protocol rules; removing any single rule must violate a safety invariant.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Rules {
    pub cas_before_ack: bool,
    pub preserve_peer_on_take: bool,
    pub check_peer_before_take: bool,
    pub check_incarnation: bool,
    pub open_checks_epoch: bool,
    pub fence_before_read: bool,
    pub enforce_promise: bool,
    pub upload_before_clear: bool,
    pub handoff_waits_cold_watermark: bool,
    pub dual_ack_until_cas_done: bool,
    pub abort_only_before_cas: bool,
    pub extend_need_cold_on_old_only: bool,
    pub handoff_old_only_before_cas: bool,
    pub drop_after_cas: bool,
    pub failover_waits_cold_ack: bool,
    pub detach_waits_cold_ack: bool,
    pub refuse_lost_peer_without_declare: bool,
}

impl Rules {
    pub const ALL: Self = Self {
        cas_before_ack: true,
        preserve_peer_on_take: true,
        check_peer_before_take: true,
        check_incarnation: true,
        open_checks_epoch: true,
        fence_before_read: true,
        enforce_promise: true,
        upload_before_clear: true,
        handoff_waits_cold_watermark: true,
        dual_ack_until_cas_done: true,
        abort_only_before_cas: true,
        extend_need_cold_on_old_only: true,
        handoff_old_only_before_cas: true,
        drop_after_cas: true,
        failover_waits_cold_ack: true,
        detach_waits_cold_ack: true,
        refuse_lost_peer_without_declare: true,
    };
}

impl CtrlPolicy for Rules {
    #[inline]
    fn cas_before_ack(self) -> bool {
        self.cas_before_ack
    }
    #[inline]
    fn handoff_waits_cold_watermark(self) -> bool {
        self.handoff_waits_cold_watermark
    }
    #[inline]
    fn dual_ack_until_cas_done(self) -> bool {
        self.dual_ack_until_cas_done
    }
    #[inline]
    fn abort_only_before_cas(self) -> bool {
        self.abort_only_before_cas
    }
    #[inline]
    fn extend_need_cold_on_old_only(self) -> bool {
        self.extend_need_cold_on_old_only
    }
    #[inline]
    fn handoff_old_only_before_cas(self) -> bool {
        self.handoff_old_only_before_cas
    }
    #[inline]
    fn failover_waits_cold_ack(self) -> bool {
        self.failover_waits_cold_ack
    }
    #[inline]
    fn detach_waits_cold_ack(self) -> bool {
        self.detach_waits_cold_ack
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct PeerWalModel {
    pub max_commits: u8,
    pub max_epochs: u8,
    pub max_crashes: u8,
    pub allow_handoff: bool,
    pub allow_mid_segment: bool,
    pub allow_failover: bool,
    pub allow_orphan_drain: bool,
    pub allow_double_loss: bool,
    pub track_witnesses: bool,
    pub rules: Rules,
}

impl PeerWalModel {
    pub const CORE: Self = Self {
        max_commits: 2,
        max_epochs: 2,
        max_crashes: 2,
        allow_handoff: false,
        allow_mid_segment: false,
        allow_failover: true,
        allow_orphan_drain: true,
        allow_double_loss: true,
        track_witnesses: false,
        rules: Rules::ALL,
    };

    pub const DEEP_TAKEOVER: Self = Self {
        max_commits: 1,
        max_epochs: 3,
        max_crashes: 2,
        allow_handoff: false,
        allow_mid_segment: false,
        allow_failover: false,
        allow_orphan_drain: true,
        allow_double_loss: true,
        track_witnesses: false,
        rules: Rules::ALL,
    };

    pub const HANDOFF: Self = Self {
        max_commits: 2,
        max_epochs: 2,
        max_crashes: 1,
        allow_handoff: true,
        allow_mid_segment: false,
        allow_failover: false,
        allow_orphan_drain: false,
        allow_double_loss: false,
        track_witnesses: false,
        rules: Rules::ALL,
    };

    pub const HANDOFF_MID_SEGMENT: Self = Self {
        max_commits: 2,
        max_epochs: 2,
        max_crashes: 1,
        allow_handoff: true,
        allow_mid_segment: true,
        allow_failover: false,
        allow_orphan_drain: false,
        allow_double_loss: false,
        track_witnesses: false,
        rules: Rules::ALL,
    };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct State {
    /// `<C>head.epoch` in object storage.
    pub head_epoch: u8,
    /// `<C>head.wal_peer` in object storage.
    pub head_peer: Option<PeerRef>,
    /// Highest commit acknowledged in S3 (`EpochState` + `GET <C>head`).
    pub cold: u8,
    /// Operator double-loss declaration (`lost-wal-peers/<inc>`).
    pub lost_peer: Option<(u8, u8)>,
    /// Per-host process incarnation (incremented on crash/restart, wiping NVMe + promises).
    pub inc: [u8; NUM_HOSTS],
    /// Per-host in-memory fence epoch (`promised_epoch`).
    pub promised: [u8; NUM_HOSTS],
    /// Per-host controlled shutdown (`SIGTERM`) draining flag.
    pub draining: [bool; NUM_HOSTS],
    /// Per-host process-scoped NVMe replica log.
    pub replica: [Option<ReplicaLog>; NUM_HOSTS],
    /// Per-host writer session (may include zombies from earlier epochs).
    pub writer: [Option<WriterPhase>; NUM_HOSTS],
    /// Highest commit ever acknowledged to the guest.
    pub acked: u8,
    /// True once an operator explicitly authorized loss via `DeclarePeerLoss`.
    pub forced: bool,
    /// True if both the writer and its attached `head_peer` were simultaneously lost while
    /// `cold < acked` (exceeding `f = 1`).
    pub double_loss_occurred: bool,
    /// True if recovery ever read a replica log whose `base > cold` (silent gap corruption).
    pub gap_corrupted: bool,
    /// Crash counter.
    pub crashes: u8,

    // Reachability witnesses (set only when `track_witnesses == true`).
    pub w_steady_peer_ack: bool,
    pub w_zero_pause_handoff: bool,
    pub w_saw_handoff_old_only: bool,
    pub w_handoff_mid_segment: bool,
    pub w_handoff_new_append_failed: bool,
    pub w_handoff_cas_cutoff: bool,
    pub w_writer_crash_recovered: bool,
    pub w_backup_crash_failover: bool,
    pub w_orphan_self_drained: bool,
    pub w_zombie_fenced: bool,
    pub w_double_loss_declared: bool,
}

impl State {
    fn permute(&self, perm: [usize; NUM_HOSTS]) -> Self {
        // `perm[new_idx] = old_idx`, so old host `old_idx + 1` maps to new host `new_idx + 1`.
        let mut map = [0u8; NUM_HOSTS];
        for (new_i, &old_i) in perm.iter().enumerate() {
            map[old_i] = (new_i + 1) as u8;
        }
        Self {
            head_epoch: self.head_epoch,
            head_peer: self.head_peer.map(|p| p.permute(map)),
            cold: self.cold,
            lost_peer: self.lost_peer.map(|(h, i)| (map[idx(h)], i)),
            inc: [self.inc[perm[0]], self.inc[perm[1]], self.inc[perm[2]]],
            promised: [self.promised[perm[0]], self.promised[perm[1]], self.promised[perm[2]]],
            draining: [self.draining[perm[0]], self.draining[perm[1]], self.draining[perm[2]]],
            replica: [self.replica[perm[0]], self.replica[perm[1]], self.replica[perm[2]]],
            writer: [
                self.writer[perm[0]].map(|w| w.permute(map)),
                self.writer[perm[1]].map(|w| w.permute(map)),
                self.writer[perm[2]].map(|w| w.permute(map)),
            ],
            acked: self.acked,
            forced: self.forced,
            double_loss_occurred: self.double_loss_occurred,
            gap_corrupted: self.gap_corrupted,
            crashes: self.crashes,
            w_steady_peer_ack: self.w_steady_peer_ack,
            w_zero_pause_handoff: self.w_zero_pause_handoff,
            w_saw_handoff_old_only: self.w_saw_handoff_old_only,
            w_handoff_mid_segment: self.w_handoff_mid_segment,
            w_handoff_new_append_failed: self.w_handoff_new_append_failed,
            w_handoff_cas_cutoff: self.w_handoff_cas_cutoff,
            w_writer_crash_recovered: self.w_writer_crash_recovered,
            w_backup_crash_failover: self.w_backup_crash_failover,
            w_orphan_self_drained: self.w_orphan_self_drained,
            w_zombie_fenced: self.w_zombie_fenced,
            w_double_loss_declared: self.w_double_loss_declared,
        }
    }
}

impl Representative for State {
    fn representative(&self) -> Self {
        const PERMS: [[usize; NUM_HOSTS]; 5] =
            [[0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]];
        let mut best = *self;
        for perm in PERMS {
            let cand = self.permute(perm);
            if cand < best {
                best = cand;
            }
        }
        best
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Action {
    /// Host `h` takes `<C>head` (`head_epoch -> head_epoch + 1`).
    Take { h: u8, as_orphan_drain: bool },
    /// Recovering host `h` fences and reads `prev_peer`.
    FenceAndRead { h: u8 },
    /// Recovering host `h` uploads recovered tail to S3 (`cold = max(cold, recovered_end)`).
    UploadRecovered { h: u8 },
    /// Recovering host `h` finishes recovery, clearing `head_peer = None` (and entering `Serving`
    /// unless `orphan_drain`, in which case it closes cleanly).
    FinishRecovery { h: u8 },
    /// Recovering host `h` takes past a dead `prev_peer` (allowed only if declared lost).
    ForceRecover { h: u8 },

    /// Serving host `h` begins attaching backup peer `b`.
    StartAttach { h: u8, b: u8 },
    /// Serving host `h` issues attach CAS (`head_peer = Some(target)`).
    IssueAttachCas { h: u8 },
    /// In-flight attach CAS of `h` lands in `<C>head`.
    LandAttachCas { h: u8 },

    /// Serving host `h` creates the next local commit (`committed + 1`), either opening a new
    /// segment (`mid_segment == false`) or continuing the prior segment without a 4 KiB header
    /// (`mid_segment == true`), routed via [`WriterCtrl::plan_replicate`].
    LocalCommit { h: u8, mid_segment: bool },
    /// Serving host `h` appends commit `seq` to backup peer `b` (over TCP stream).
    PeerAppend { h: u8, b: u8, seq: u8 },
    /// Serving host `h` observes a `new_peer` append failure during `HandoffDual`, invoking
    /// [`WriterCtrl::note_handoff_new_append_failed`] and falling back to S3 cold ack for `seq`.
    FailHandoffNewAppend { h: u8, seq: u8 },
    /// Serving host `h` acknowledges commit `seq` to guest via peer(s).
    AckViaPeer { h: u8, seq: u8 },
    /// Serving host `h` uploads `committed` to S3 (`EpochState` + `GET <C>head` verifies epoch).
    UploadToS3 { h: u8 },
    /// Serving host `h` acknowledges `cold` to guest via S3 `Uploaded`.
    AckViaS3 { h: u8 },

    /// Host `b` enters controlled shutdown (`SIGTERM` draining).
    StartBackupDrain { b: u8 },
    /// Serving host `h` begins zero-pause handoff `old -> b2` at watermark `committed + 1`.
    StartHandoff { h: u8, b2: u8 },
    /// Serving host `h` issues handoff CAS (`old -> new_peer`).
    IssueHandoffCas { h: u8 },
    /// In-flight handoff CAS of `h` lands in `<C>head` (atomically before `h` learns it, then
    /// `LearnHandoffCas` notifies `h`, modeling in-flight CAS races!).
    LandHandoffCas { h: u8 },
    /// Serving host `h` aborts handoff back to `old` (safe only if CAS was never issued!).
    AbortHandoff { h: u8 },

    /// Serving host `h` detects uncontrolled backup failure and enters `Failover`.
    DetectBackupFailed { h: u8 },
    /// Serving host `h` completes failover once S3 caught up, clearing `old` and moving to `Detached`.
    FinishFailover { h: u8 },

    /// Serving host `h` starts clean writer shutdown (`Detach`).
    StartDetach { h: u8 },
    /// Serving host `h` issues & lands detach CAS (`head_peer = None`).
    FinishDetach { h: u8 },
    /// Serving host `h` sends `Drop` to peer `b` (deletes `b`'s replica log).
    DropReplica { h: u8, b: u8 },

    /// Host `h` crashes and restarts (wipes its `replica[h]`, `promised[h]`, `writer[h]`, bumps `inc[h]`).
    CrashHost { h: u8 },
    /// Operator declares `(b, inc)` permanently lost (`lost-wal-peers/<inc>`).
    DeclarePeerLoss { b: u8, inc: u8 },
}

impl State {
    fn init() -> Self {
        Self {
            head_epoch: 0,
            head_peer: None,
            cold: 0,
            lost_peer: None,
            inc: [1; NUM_HOSTS],
            promised: [0; NUM_HOSTS],
            draining: [false; NUM_HOSTS],
            replica: [None; NUM_HOSTS],
            writer: [None; NUM_HOSTS],
            acked: 0,
            forced: false,
            double_loss_occurred: false,
            gap_corrupted: false,
            crashes: 0,
            w_steady_peer_ack: false,
            w_zero_pause_handoff: false,
            w_saw_handoff_old_only: false,
            w_handoff_mid_segment: false,
            w_handoff_new_append_failed: false,
            w_handoff_cas_cutoff: false,
            w_writer_crash_recovered: false,
            w_backup_crash_failover: false,
            w_orphan_self_drained: false,
            w_zombie_fenced: false,
            w_double_loss_declared: false,
        }
    }

    fn peer_holds(&self, p: PeerRef, seq: u8, mid_segment_mode: bool) -> bool {
        if self.inc[idx(p.host)] != p.inc {
            return false;
        }
        matches!(
            self.replica[idx(p.host)],
            Some(log) if log.writer_epoch == p.epoch && log.holds(seq, mid_segment_mode)
        )
    }

    /// Mirrors `TrackedStream::can_accept`: a peer accepts any commit opening a fresh segment
    /// (`!is_cont`), and accepts a mid-segment continuation only if it already holds `seq - 1`
    /// (having received that segment's 4 KiB `LogHeader` without an intervening append failure).
    fn peer_can_accept(&self, p: PeerRef, seq: u8, cont_mask: u8, mid_segment_mode: bool) -> bool {
        if !mid_segment_mode || seq <= 1 || (cont_mask & ReplicaLog::bit(seq)) == 0 {
            return true;
        }
        self.peer_holds(p, seq - 1, true)
    }

    fn peer_is_live(&self, p: PeerRef) -> bool {
        self.inc[idx(p.host)] == p.inc
    }

    fn current_serving_writer(&self) -> Option<(u8, u8, PeerCtrl)> {
        for h in 1..=(NUM_HOSTS as u8) {
            if let Some(WriterPhase::Serving { epoch, writer, .. }) = self.writer[idx(h)] {
                if epoch == self.head_epoch {
                    return Some((h, writer.committed, writer.ctrl));
                }
            }
        }
        None
    }

    fn current_recovering_writer(&self) -> Option<(u8, PeerRef, bool, u8)> {
        for h in 1..=(NUM_HOSTS as u8) {
            if let Some(WriterPhase::Recovering {
                epoch, prev_peer, fenced, recovered_end, ..
            }) = self.writer[idx(h)]
            {
                if epoch == self.head_epoch {
                    return Some((h, prev_peer, fenced, recovered_end));
                }
            }
        }
        None
    }

    pub fn type_ok(&self, model: &PeerWalModel) -> bool {
        self.head_epoch <= model.max_epochs
            && self.cold <= model.max_commits
            && self.acked <= model.max_commits
            && self.crashes <= model.max_crashes
            && self.inc.iter().all(|&i| i >= 1 && i <= model.max_crashes + 1)
    }

    /// Core durability invariant: unless an explicit double-node loss occurred (exceeding `f = 1`)
    /// or the operator forced loss, every acknowledged commit `<= acked` is either:
    /// 1. Already in S3 (`cold >= acked`),
    /// 2. Held by the live current-epoch writer (`committed >= acked`), or
    /// 3. Recoverable contiguously from `head_peer` (or currently in `Recovering` with
    ///    `recovered_end >= acked`).
    pub fn acked_never_lost(&self, model: &PeerWalModel) -> bool {
        if self.forced || self.double_loss_occurred || self.cold >= self.acked {
            return true;
        }
        // If there is a live serving writer at `head_epoch`, it must hold `>= acked` AND
        // if it is NOT relying on S3 alone, its recovery source must still hold `acked`.
        if let Some((_, committed, _)) = self.current_serving_writer() {
            if committed < self.acked {
                return false;
            }
            // Even while the current writer is alive, check that if it crashed right now,
            // `head_peer` (when present) OR `cold` would preserve `acked`.
            // Wait: while a writer is alive in `Failover` (backup just died!), the writer itself
            // holds `committed >= acked` and is about to upload to S3; that's still 1 live copy
            // (not lost!). Only if `head_peer` points to a LIVE peer that dropped or never
            // received `acked` (or `head_peer` was cleared to `None` while `cold < acked`) would
            // a single writer crash lose `acked`!
            return true;
        }
        // If a taker is currently recovering at `head_epoch` and already read `>= acked`:
        if let Some((_, _, true, recovered_end)) = self.current_recovering_writer() {
            if recovered_end >= self.acked {
                return true;
            }
        }
        // Otherwise (no live writer at `head_epoch`, e.g., writer crashed!), `head_peer` MUST
        // point to a live backup holding a contiguous tail covering `cold..=acked`!
        let Some(p) = self.head_peer else {
            return false;
        };
        if !self.peer_is_live(p) {
            return false;
        }
        matches!(
            self.replica[idx(p.host)],
            Some(log)
                if log.writer_epoch == p.epoch
                    && matches!(
                        log.contiguous_from(self.cold, model.allow_mid_segment),
                        Ok(end) if end >= self.acked
                    )
        )
    }

    /// Strengthened single-fault durability: whenever a serving writer at `head_epoch` is NOT in
    /// `Failover` (where the backup already crashed once), if `acked > cold`, then `head_peer`
    /// MUST either be `Some(p)` where `p` is live with a contiguous tail covering `cold..=acked`
    /// OR `p` already crashed (triggering failover). In particular, `head_peer` can NEVER be
    /// `None` while `acked > cold`!
    pub fn single_fault_durable(&self, model: &PeerWalModel) -> bool {
        if self.forced || self.double_loss_occurred || self.cold >= self.acked {
            return true;
        }
        if let Some((_, _, ctrl)) = self.current_serving_writer() {
            match ctrl {
                PeerCtrl::Failover { .. } => return true,
                _ => {
                    let Some(p) = self.head_peer else {
                        return false;
                    };
                    if !self.peer_is_live(p) {
                        // Backup just crashed; writer hasn't noticed yet (will enter Failover).
                        return true;
                    }
                    return matches!(
                        self.replica[idx(p.host)],
                        Some(log)
                            if log.writer_epoch == p.epoch
                                && matches!(
                                    log.contiguous_from(self.cold, model.allow_mid_segment),
                                    Ok(end) if end >= self.acked
                                )
                    );
                }
            }
        }
        true
    }

    pub fn no_gap_corruption(&self) -> bool {
        !self.gap_corrupted
    }

    pub fn no_silent_double_loss(&self) -> bool {
        if self.forced {
            return true;
        }
        // If double loss occurred and `cold < acked`, no writer may be serving without `forced`.
        if self.double_loss_occurred && self.cold < self.acked {
            return self.current_serving_writer().is_none();
        }
        true
    }
}

impl Model for PeerWalModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<Self::State> {
        vec![State::init()]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        // 1. Take `<C>head` on any host `h` that does not currently hold a session at `head_epoch`.
        if state.head_epoch < self.max_epochs {
            let peer_ready_for_take = match state.head_peer {
                None => true,
                Some(p) => {
                    !self.rules.check_peer_before_take
                        || state.peer_is_live(p)
                        || state.lost_peer == Some((p.host, p.inc))
                        || !self.rules.check_incarnation
                        || !self.rules.refuse_lost_peer_without_declare
                }
            };
            if peer_ready_for_take {
                for h in 1..=(NUM_HOSTS as u8) {
                    let already_current = matches!(
                        state.writer[idx(h)],
                        Some(
                            WriterPhase::Serving { epoch, .. }
                                | WriterPhase::Recovering { epoch, .. }
                        ) if epoch == state.head_epoch
                    );
                    if already_current || state.draining[idx(h)] {
                        continue;
                    }
                    // Normal take (any host when no current writer, or takeover racing a zombie).
                    actions.push(Action::Take { h, as_orphan_drain: false });
                    // Orphan self-drain: backup peer `h` takes when `head_peer` points to `h` and
                    // no live writer at `head_epoch` exists.
                    if self.allow_orphan_drain {
                        if let Some(p) = state.head_peer {
                            if p.host == h
                                && state.inc[idx(h)] == p.inc
                                && state.current_serving_writer().is_none()
                                && state.current_recovering_writer().is_none()
                            {
                                actions.push(Action::Take { h, as_orphan_drain: true });
                            }
                        }
                    }
                }
            }
        }

        // 2. Per-host writer actions (including zombie writers!).
        for h in 1..=(NUM_HOSTS as u8) {
            let Some(phase) = state.writer[idx(h)] else {
                continue;
            };
            match phase {
                WriterPhase::Recovering { epoch, prev_peer, fenced, recovered_end, .. } => {
                    if !fenced {
                        // Can fence & read if `prev_peer` is live (or if `check_incarnation` rule
                        // is mutated off, even a restarted host with wrong incarnation!).
                        if state.peer_is_live(prev_peer) || !self.rules.check_incarnation {
                            actions.push(Action::FenceAndRead { h });
                        } else if state.lost_peer == Some((prev_peer.host, prev_peer.inc))
                            || !self.rules.refuse_lost_peer_without_declare
                        {
                            actions.push(Action::ForceRecover { h });
                        }
                    } else {
                        if state.cold < recovered_end && epoch == state.head_epoch {
                            actions.push(Action::UploadRecovered { h });
                        }
                        if state.cold >= recovered_end || !self.rules.upload_before_clear {
                            actions.push(Action::FinishRecovery { h });
                        }
                    }
                }
                WriterPhase::Serving {
                    epoch,
                    writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                } => {
                    let committed = writer.committed;
                    let mid = self.allow_mid_segment;
                    let is_cold_only =
                        |seq: u8| mid && (cold_only_mask & ReplicaLog::bit(seq)) != 0;
                    let is_old_only = |seq: u8| mid && (old_only_mask & ReplicaLog::bit(seq)) != 0;

                    // Local commit (new segment, plus mid-segment continuation when enabled).
                    // In `local_cell::upload::wal_attach`, `peer_wal_send_lock` serializes
                    // `replicate()` calls: while a prior `ColdOnly` commit is still waiting for
                    // S3 (`cold_only_mask != 0`), later commits cannot enter `plan_replicate` or
                    // replicate/ACK on peers ahead of it.
                    let send_blocked = mid && cold_only_mask != 0;
                    if committed < self.max_commits && !send_blocked {
                        actions.push(Action::LocalCommit { h, mid_segment: false });
                        if mid && committed >= 1 {
                            actions.push(Action::LocalCommit { h, mid_segment: true });
                        }
                    }
                    // Upload to S3 (succeeds only if `epoch == head_epoch`, modeling doc-33
                    // `EpochState` + `GET <C>head` check).
                    if epoch == state.head_epoch && committed > state.cold {
                        actions.push(Action::UploadToS3 { h });
                    }
                    // Ack via S3 `Uploaded`.
                    if epoch == state.head_epoch && state.cold > state.acked {
                        actions.push(Action::AckViaS3 { h });
                    }
                    // Ack next commit allowed by the shared `WriterCtrl::can_ack_via_peer` policy
                    // (or routed as `HandoffOldOnly` under a rule-removal mutation).
                    if !send_blocked {
                        for seq in (state.acked + 1)..=committed {
                            if is_cold_only(seq) {
                                continue;
                            }
                            let via_ctrl = writer.can_ack_via_peer(
                                seq,
                                |p| state.peer_holds(*p, seq, mid),
                                self.rules,
                            );
                            let via_old_only = is_old_only(seq)
                                && matches!(
                                    writer.ctrl,
                                    PeerCtrl::Handoff { old, .. } if state.peer_holds(old, seq, mid)
                                );
                            if self.rules.extend_need_cold_on_old_only
                                && self.rules.handoff_old_only_before_cas
                            {
                                debug_assert!(
                                    !via_old_only || via_ctrl,
                                    "HandoffOldOnly commit {seq} must be accepted by can_ack_via_peer (ctrl={:?})",
                                    writer.ctrl
                                );
                            }
                            if via_ctrl || via_old_only {
                                actions.push(Action::AckViaPeer { h, seq });
                                break;
                            }
                        }
                    }

                    match writer.ctrl {
                        PeerCtrl::Detached => {
                            // Pick a healthy non-draining peer `b != h` to attach.
                            for b in 1..=(NUM_HOSTS as u8) {
                                if b != h && !state.draining[idx(b)] {
                                    actions.push(Action::StartAttach { h, b });
                                }
                            }
                        }
                        PeerCtrl::Attaching { target, cas_sent } => {
                            if !cas_sent {
                                actions.push(Action::IssueAttachCas { h });
                            } else {
                                actions.push(Action::LandAttachCas { h });
                            }
                            // Allow appending to `target` while attaching.
                            if !send_blocked {
                                for seq in (state.cold + 1)..=committed {
                                    if !is_cold_only(seq)
                                        && state.peer_can_accept(target, seq, cont_mask, mid)
                                        && !state.peer_holds(target, seq, mid)
                                    {
                                        actions.push(Action::PeerAppend { h, b: target.host, seq });
                                        break;
                                    }
                                }
                            }
                        }
                        PeerCtrl::Attached { peer } => {
                            // Append next unsent commit to `peer`.
                            if !send_blocked {
                                for seq in (state.cold + 1)..=committed {
                                    if !is_cold_only(seq)
                                        && state.peer_can_accept(peer, seq, cont_mask, mid)
                                        && !state.peer_holds(peer, seq, mid)
                                    {
                                        actions.push(Action::PeerAppend { h, b: peer.host, seq });
                                        break;
                                    }
                                }
                            }
                            // Start controlled handoff when `peer` is draining (or proactively).
                            if self.allow_handoff && state.draining[idx(peer.host)] {
                                for b2 in 1..=(NUM_HOSTS as u8) {
                                    if b2 != h && b2 != peer.host && !state.draining[idx(b2)] {
                                        actions.push(Action::StartHandoff { h, b2 });
                                    }
                                }
                            }
                            // Detect uncontrolled backup failure.
                            if self.allow_failover && !state.peer_is_live(peer) {
                                actions.push(Action::DetectBackupFailed { h });
                            }
                            // Start clean writer shutdown (`Detach`).
                            actions.push(Action::StartDetach { h });
                            // Mutation check: premature Drop while still attached!
                            if !self.rules.drop_after_cas && state.replica[idx(peer.host)].is_some()
                            {
                                actions.push(Action::DropReplica { h, b: peer.host });
                            }
                        }
                        PeerCtrl::Handoff { old, new_peer, watermark, cas_sent, .. } => {
                            if !send_blocked {
                                // Append to `old` (any un-uploaded commit `old` can accept).
                                for seq in (state.cold + 1)..=committed {
                                    if !is_cold_only(seq)
                                        && state.peer_can_accept(old, seq, cont_mask, mid)
                                        && !state.peer_holds(old, seq, mid)
                                    {
                                        actions.push(Action::PeerAppend { h, b: old.host, seq });
                                        break;
                                    }
                                }
                                // Tee commits `>= watermark` that `new_peer` can accept (excluding
                                // `HandoffOldOnly` and `ColdOnly` commits).
                                let new_start =
                                    if mid { watermark.max(state.cold + 1) } else { watermark };
                                for seq in new_start..=committed {
                                    if !is_cold_only(seq)
                                        && !is_old_only(seq)
                                        && state.peer_can_accept(new_peer, seq, cont_mask, mid)
                                        && !state.peer_holds(new_peer, seq, mid)
                                    {
                                        actions.push(Action::PeerAppend {
                                            h,
                                            b: new_peer.host,
                                            seq,
                                        });
                                        if mid {
                                            actions.push(Action::FailHandoffNewAppend { h, seq });
                                        }
                                        break;
                                    }
                                }
                            }
                            // Issue handoff CAS once `cold >= need_cold` (`>= watermark - 1`).
                            if writer.can_issue_handoff_cas(state.cold, self.rules) {
                                actions.push(Action::IssueHandoffCas { h });
                            }
                            if cas_sent {
                                actions.push(Action::LandHandoffCas { h });
                            }
                            // Abort handoff (allowed only before CAS is sent!).
                            if writer.can_abort_handoff(self.rules) {
                                actions.push(Action::AbortHandoff { h });
                            }
                        }
                        PeerCtrl::Failover { .. } => {
                            if writer.can_finish_failover(state.cold, self.rules) {
                                actions.push(Action::FinishFailover { h });
                            }
                        }
                        PeerCtrl::Detaching { .. } => {
                            if writer.can_finish_detach(state.cold, self.rules) {
                                actions.push(Action::FinishDetach { h });
                            }
                        }
                    }
                }
            }
        }

        // 3. Controlled backup shutdown (`SIGTERM`).
        if self.allow_handoff {
            for b in 1..=(NUM_HOSTS as u8) {
                if !state.draining[idx(b)] && state.replica[idx(b)].is_some() {
                    actions.push(Action::StartBackupDrain { b });
                }
            }
        }

        // 4. Uncontrolled host crash/restart.
        if state.crashes < self.max_crashes {
            for h in 1..=(NUM_HOSTS as u8) {
                let has_state = state.writer[idx(h)].is_some() || state.replica[idx(h)].is_some();
                if has_state {
                    actions.push(Action::CrashHost { h });
                }
            }
        }

        // 5. Operator double-loss declaration (`lost-wal-volumes/<inc>`): only after confirming
        //    both the backup peer AND any live current-epoch writer/recoverer are gone.
        if self.allow_double_loss && state.lost_peer.is_none() {
            if let Some(p) = state.head_peer {
                if !state.peer_is_live(p)
                    && state.current_serving_writer().is_none()
                    && state.current_recovering_writer().is_none()
                {
                    actions.push(Action::DeclarePeerLoss { b: p.host, inc: p.inc });
                }
            }
        }
    }

    fn next_state(&self, last: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut s = *last;
        match action {
            Action::Take { h, as_orphan_drain } => {
                let new_epoch = last.head_epoch + 1;
                s.head_epoch = new_epoch;
                match last.head_peer {
                    Some(prev_peer) if self.rules.preserve_peer_on_take => {
                        s.writer[idx(h)] = Some(WriterPhase::Recovering {
                            epoch: new_epoch,
                            prev_peer,
                            fenced: false,
                            recovered_end: last.cold,
                            orphan_drain: as_orphan_drain,
                        });
                    }
                    _ => {
                        // Either no `head_peer` existed, or `preserve_peer_on_take` was mutated off!
                        s.head_peer = None;
                        s.writer[idx(h)] = Some(WriterPhase::serving(new_epoch, last.cold));
                    }
                }
            }
            Action::FenceAndRead { h } => {
                let Some(WriterPhase::Recovering { epoch, prev_peer, orphan_drain, .. }) =
                    last.writer[idx(h)]
                else {
                    return None;
                };
                if self.rules.fence_before_read {
                    if last.promised[idx(prev_peer.host)] < epoch {
                        s.promised[idx(prev_peer.host)] = epoch;
                    }
                }
                let recovered_end = match last.replica[idx(prev_peer.host)] {
                    Some(log) if log.writer_epoch == prev_peer.epoch => {
                        match log.contiguous_from(last.cold, self.allow_mid_segment) {
                            Ok(end) => end,
                            Err(()) => {
                                s.gap_corrupted = true;
                                last.cold
                            }
                        }
                    }
                    _ => last.cold,
                };
                s.writer[idx(h)] = Some(WriterPhase::Recovering {
                    epoch,
                    prev_peer,
                    fenced: true,
                    recovered_end,
                    orphan_drain,
                });
            }
            Action::UploadRecovered { h } => {
                let Some(WriterPhase::Recovering { epoch, recovered_end, .. }) =
                    last.writer[idx(h)]
                else {
                    return None;
                };
                if epoch != last.head_epoch {
                    // Fenced by a newer take!
                    s.writer[idx(h)] = None;
                    return Some(s);
                }
                if recovered_end > s.cold {
                    s.cold = recovered_end;
                }
            }
            Action::FinishRecovery { h } => {
                let Some(WriterPhase::Recovering {
                    epoch,
                    prev_peer,
                    recovered_end,
                    orphan_drain,
                    ..
                }) = last.writer[idx(h)]
                else {
                    return None;
                };
                if epoch != last.head_epoch {
                    s.writer[idx(h)] = None;
                    return Some(s);
                }
                s.head_peer = None;
                // Drop old peer replica after clearing `head_peer`.
                if last.inc[idx(prev_peer.host)] == prev_peer.inc {
                    if matches!(
                        last.replica[idx(prev_peer.host)],
                        Some(log) if log.writer_epoch == prev_peer.epoch
                    ) {
                        s.replica[idx(prev_peer.host)] = None;
                    }
                }
                if self.track_witnesses && (recovered_end > last.cold || last.acked > 0) {
                    if orphan_drain {
                        s.w_orphan_self_drained = true;
                    } else if last.crashes > 0 {
                        s.w_writer_crash_recovered = true;
                    }
                }
                if orphan_drain {
                    s.writer[idx(h)] = None;
                } else {
                    s.writer[idx(h)] = Some(WriterPhase::serving(epoch, s.cold));
                }
            }
            Action::ForceRecover { h } => {
                let Some(WriterPhase::Recovering { epoch, .. }) = last.writer[idx(h)] else {
                    return None;
                };
                if epoch != last.head_epoch {
                    s.writer[idx(h)] = None;
                    return Some(s);
                }
                if last.lost_peer.is_some() {
                    s.forced = true;
                    if self.track_witnesses {
                        s.w_double_loss_declared = true;
                    }
                }
                s.head_peer = None;
                s.writer[idx(h)] = Some(WriterPhase::serving(epoch, last.cold));
            }
            Action::StartAttach { h, b } => {
                let Some(WriterPhase::Serving {
                    epoch,
                    mut writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                }) = last.writer[idx(h)]
                else {
                    return None;
                };
                if self.rules.open_checks_epoch {
                    // Backup refuses `PeerWalOpen` if `epoch < promised[b]` or if an un-dropped
                    // replica of another epoch already lives on `b`.
                    if epoch < last.promised[idx(b)]
                        || last.replica[idx(b)].is_some_and(|r| r.writer_epoch != epoch)
                    {
                        return Some(s);
                    }
                    if epoch > s.promised[idx(b)] {
                        s.promised[idx(b)] = epoch;
                    }
                }
                let target = PeerRef { epoch, host: b, inc: last.inc[idx(b)] };
                if !writer.start_attach(target) {
                    return None;
                }
                s.replica[idx(b)] = Some(ReplicaLog {
                    writer_epoch: epoch,
                    base: last.cold,
                    end: last.cold,
                    held_mask: 0,
                });
                s.writer[idx(h)] = Some(WriterPhase::Serving {
                    epoch,
                    writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                });
            }
            Action::IssueAttachCas { h } => {
                let Some(WriterPhase::Serving {
                    epoch,
                    mut writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                }) = last.writer[idx(h)]
                else {
                    return None;
                };
                if !writer.issue_attach_cas() {
                    return None;
                }
                s.writer[idx(h)] = Some(WriterPhase::Serving {
                    epoch,
                    writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                });
            }
            Action::LandAttachCas { h } => {
                let Some(WriterPhase::Serving {
                    epoch,
                    mut writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                }) = last.writer[idx(h)]
                else {
                    return None;
                };
                let target = writer.complete_attach_cas()?;
                if epoch != last.head_epoch {
                    // Fenced!
                    s.writer[idx(h)] = None;
                    return Some(s);
                }
                s.head_peer = Some(target);
                s.writer[idx(h)] = Some(WriterPhase::Serving {
                    epoch,
                    writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                });
            }
            Action::LocalCommit { h, mid_segment } => {
                let Some(WriterPhase::Serving {
                    epoch,
                    mut writer,
                    mut cont_mask,
                    mut old_only_mask,
                    mut cold_only_mask,
                }) = last.writer[idx(h)]
                else {
                    return None;
                };
                let seq = writer.committed + 1;
                if mid_segment {
                    cont_mask |= ReplicaLog::bit(seq);
                }
                let decision = writer.plan_replicate(
                    seq,
                    false,
                    |p| last.peer_can_accept(*p, seq, cont_mask, self.allow_mid_segment),
                    self.rules,
                );
                if self.allow_mid_segment {
                    let bit = ReplicaLog::bit(seq);
                    match decision {
                        ReplicateDecision::HandoffOldOnly { urge_upload, .. } => {
                            old_only_mask |= bit;
                            if self.track_witnesses && urge_upload {
                                s.w_saw_handoff_old_only = true;
                            }
                        }
                        ReplicateDecision::ColdOnly => {
                            if self.track_witnesses
                                && mid_segment
                                && matches!(writer.ctrl, PeerCtrl::Handoff { cas_sent: true, .. })
                            {
                                s.w_handoff_cas_cutoff = true;
                            }
                            if matches!(
                                writer.ctrl,
                                PeerCtrl::Attached { .. } | PeerCtrl::Handoff { .. }
                            ) {
                                cold_only_mask |= bit;
                            }
                        }
                        ReplicateDecision::NeedAttach
                        | ReplicateDecision::Attached(_)
                        | ReplicateDecision::HandoffDual { .. } => {}
                    }
                }
                s.writer[idx(h)] = Some(WriterPhase::Serving {
                    epoch,
                    writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                });
            }
            Action::PeerAppend { h, b, seq } => {
                let Some(WriterPhase::Serving { epoch, writer, .. }) = last.writer[idx(h)] else {
                    return None;
                };
                let expected_inc = match writer.ctrl {
                    PeerCtrl::Attaching { target, .. } if target.host == b => target.inc,
                    PeerCtrl::Attached { peer } if peer.host == b => peer.inc,
                    PeerCtrl::Handoff { old, .. } if old.host == b => old.inc,
                    PeerCtrl::Handoff { new_peer, .. } if new_peer.host == b => new_peer.inc,
                    _ => return None,
                };
                if self.rules.check_incarnation && last.inc[idx(b)] != expected_inc {
                    return Some(s);
                }
                if self.rules.enforce_promise && epoch < last.promised[idx(b)] {
                    if self.track_witnesses {
                        s.w_zombie_fenced = true;
                    }
                    return Some(s);
                }
                if let Some(mut log) = last.replica[idx(b)] {
                    if self.allow_mid_segment {
                        let bit = ReplicaLog::bit(seq);
                        if log.writer_epoch == epoch && (log.held_mask & bit) == 0 {
                            log.held_mask |= bit;
                            if seq > log.end {
                                log.end = seq;
                            }
                            s.replica[idx(b)] = Some(log);
                        }
                    } else if log.writer_epoch == epoch && seq == log.end + 1 {
                        log.end = seq;
                        s.replica[idx(b)] = Some(log);
                    }
                }
            }
            Action::FailHandoffNewAppend { h, seq } => {
                let Some(WriterPhase::Serving {
                    epoch,
                    mut writer,
                    cont_mask,
                    old_only_mask,
                    mut cold_only_mask,
                }) = last.writer[idx(h)]
                else {
                    return None;
                };
                if !matches!(writer.ctrl, PeerCtrl::Handoff { .. }) {
                    return None;
                }
                writer.note_handoff_new_append_failed(seq, self.rules);
                cold_only_mask |= ReplicaLog::bit(seq);
                if self.track_witnesses {
                    s.w_handoff_new_append_failed = true;
                }
                s.writer[idx(h)] = Some(WriterPhase::Serving {
                    epoch,
                    writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                });
            }
            Action::AckViaPeer { h, seq } => {
                let Some(WriterPhase::Serving {
                    epoch,
                    mut writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                }) = last.writer[idx(h)]
                else {
                    return None;
                };
                if seq > s.acked {
                    s.acked = seq;
                }
                if self.track_witnesses && seq > last.cold {
                    s.w_steady_peer_ack = true;
                }
                writer.note_peer_ack(seq);
                s.writer[idx(h)] = Some(WriterPhase::Serving {
                    epoch,
                    writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                });
            }
            Action::UploadToS3 { h } => {
                let Some(WriterPhase::Serving {
                    epoch,
                    writer,
                    mut cont_mask,
                    mut old_only_mask,
                    mut cold_only_mask,
                }) = last.writer[idx(h)]
                else {
                    return None;
                };
                if epoch != last.head_epoch {
                    return Some(s);
                }
                if writer.committed > s.cold {
                    s.cold = if self.allow_mid_segment { s.cold + 1 } else { writer.committed };
                    if self.allow_mid_segment {
                        // Commits `<= cold` are already durable in S3; prune their segment and
                        // routing bits so equivalent post-upload states collapse in BFS.
                        let live_bits = !((1u8 << s.cold) - 1);
                        cont_mask &= live_bits;
                        old_only_mask &= live_bits;
                        cold_only_mask &= live_bits;
                        s.writer[idx(h)] = Some(WriterPhase::Serving {
                            epoch,
                            writer,
                            cont_mask,
                            old_only_mask,
                            cold_only_mask,
                        });
                    }
                }
            }
            Action::AckViaS3 { h } => {
                let Some(WriterPhase::Serving { epoch, .. }) = last.writer[idx(h)] else {
                    return None;
                };
                if epoch == last.head_epoch && last.cold > s.acked {
                    s.acked = last.cold;
                }
            }
            Action::StartBackupDrain { b } => {
                s.draining[idx(b)] = true;
            }
            Action::StartHandoff { h, b2 } => {
                let Some(WriterPhase::Serving {
                    epoch,
                    mut writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                }) = last.writer[idx(h)]
                else {
                    return None;
                };
                let PeerCtrl::Attached { peer: old } = writer.ctrl else {
                    return None;
                };
                if self.rules.open_checks_epoch {
                    if epoch < last.promised[idx(b2)]
                        || last.replica[idx(b2)].is_some_and(|r| r.writer_epoch != epoch)
                    {
                        return Some(s);
                    }
                    if epoch > s.promised[idx(b2)] {
                        s.promised[idx(b2)] = epoch;
                    }
                }
                let new_peer = PeerRef { epoch, host: b2, inc: last.inc[idx(b2)] };
                let (_, need_cold) = writer.start_handoff(&old, new_peer)?;
                s.replica[idx(b2)] = Some(ReplicaLog {
                    writer_epoch: epoch,
                    base: need_cold,
                    end: need_cold,
                    held_mask: 0,
                });
                s.writer[idx(h)] = Some(WriterPhase::Serving {
                    epoch,
                    writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                });
            }
            Action::IssueHandoffCas { h } => {
                let Some(WriterPhase::Serving {
                    epoch,
                    mut writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                }) = last.writer[idx(h)]
                else {
                    return None;
                };
                let PeerCtrl::Handoff { old, new_peer, .. } = writer.ctrl else {
                    return None;
                };
                if writer.handoff_cas_step(last.cold, self.rules) != HandoffCasStep::IssueCas {
                    return None;
                }
                // Model the CAS landing in `<C>head` while `h` hasn't learned the reply yet:
                // `IssueHandoffCas` can either land immediately (leaving `h` in `cas_sent = true`!)
                // so a crash or abort while CAS is in flight is exhaustively explored!
                if epoch == last.head_epoch && last.head_peer == Some(old) {
                    s.head_peer = Some(new_peer);
                }
                s.writer[idx(h)] = Some(WriterPhase::Serving {
                    epoch,
                    writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                });
            }
            Action::LandHandoffCas { h } => {
                let Some(WriterPhase::Serving {
                    epoch,
                    mut writer,
                    cont_mask,
                    old_only_mask: _,
                    cold_only_mask,
                }) = last.writer[idx(h)]
                else {
                    return None;
                };
                let (old, new_peer, watermark) = writer.complete_handoff_cas()?;
                if epoch != last.head_epoch {
                    s.writer[idx(h)] = None;
                    return Some(s);
                }
                s.head_peer = Some(new_peer);
                // Drop `old`'s replica now that CAS succeeded.
                if last.inc[idx(old.host)] == old.inc {
                    s.replica[idx(old.host)] = None;
                }
                if self.track_witnesses && last.acked >= watermark {
                    s.w_zero_pause_handoff = true;
                    if last.w_saw_handoff_old_only {
                        s.w_handoff_mid_segment = true;
                    }
                }
                s.writer[idx(h)] = Some(WriterPhase::Serving {
                    epoch,
                    writer,
                    cont_mask,
                    old_only_mask: 0,
                    cold_only_mask,
                });
            }
            Action::AbortHandoff { h } => {
                let Some(WriterPhase::Serving {
                    epoch,
                    mut writer,
                    cont_mask,
                    old_only_mask: _,
                    cold_only_mask,
                }) = last.writer[idx(h)]
                else {
                    return None;
                };
                let new_peer = writer.abort_handoff(self.rules)?;
                if last.inc[idx(new_peer.host)] == new_peer.inc {
                    s.replica[idx(new_peer.host)] = None;
                }
                s.writer[idx(h)] = Some(WriterPhase::Serving {
                    epoch,
                    writer,
                    cont_mask,
                    old_only_mask: 0,
                    cold_only_mask,
                });
            }
            Action::DetectBackupFailed { h } => {
                let Some(WriterPhase::Serving {
                    epoch,
                    mut writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                }) = last.writer[idx(h)]
                else {
                    return None;
                };
                let PeerCtrl::Attached { peer: old } = writer.ctrl else {
                    return None;
                };
                writer.enter_failover_from_attached(&old)?;
                s.writer[idx(h)] = Some(WriterPhase::Serving {
                    epoch,
                    writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                });
            }
            Action::FinishFailover { h } => {
                let Some(WriterPhase::Serving {
                    epoch,
                    mut writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                }) = last.writer[idx(h)]
                else {
                    return None;
                };
                writer.finish_failover(last.cold, self.rules)?;
                if epoch != last.head_epoch {
                    s.writer[idx(h)] = None;
                    return Some(s);
                }
                s.head_peer = None;
                if self.track_witnesses {
                    s.w_backup_crash_failover = true;
                }
                s.writer[idx(h)] = Some(WriterPhase::Serving {
                    epoch,
                    writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                });
            }
            Action::StartDetach { h } => {
                let Some(WriterPhase::Serving {
                    epoch,
                    mut writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                }) = last.writer[idx(h)]
                else {
                    return None;
                };
                if !writer.start_detach() {
                    return None;
                }
                s.writer[idx(h)] = Some(WriterPhase::Serving {
                    epoch,
                    writer,
                    cont_mask,
                    old_only_mask,
                    cold_only_mask,
                });
            }
            Action::FinishDetach { h } => {
                let Some(WriterPhase::Serving { epoch, mut writer, .. }) = last.writer[idx(h)]
                else {
                    return None;
                };
                let old = writer.finish_detach(last.cold, self.rules)?;
                if epoch != last.head_epoch {
                    s.writer[idx(h)] = None;
                    return Some(s);
                }
                s.head_peer = None;
                if last.inc[idx(old.host)] == old.inc {
                    s.replica[idx(old.host)] = None;
                }
                s.writer[idx(h)] = None;
            }
            Action::DropReplica { b, .. } => {
                s.replica[idx(b)] = None;
            }
            Action::CrashHost { h } => {
                s.crashes = last.crashes + 1;
                s.inc[idx(h)] = last.inc[idx(h)] + 1;
                s.promised[idx(h)] = 0;
                s.draining[idx(h)] = false;
                s.replica[idx(h)] = None;
                s.writer[idx(h)] = None;

                // Check if this crash completed a simultaneous double-node loss (no live writer or
                // already-read recovering taker holds `acked`, and `head_peer` is also dead while
                // `cold < acked`).
                let recovered_in_flight = matches!(
                    s.current_recovering_writer(),
                    Some((_, _, true, end)) if end >= s.acked
                );
                if s.cold < s.acked && s.current_serving_writer().is_none() && !recovered_in_flight
                {
                    if let Some(p) = s.head_peer {
                        if !s.peer_is_live(p) {
                            s.double_loss_occurred = true;
                        }
                    }
                }
            }
            Action::DeclarePeerLoss { b, inc } => {
                s.lost_peer = Some((b, inc));
            }
        }
        Some(s)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("TypeOK", |m: &Self, s: &State| s.type_ok(m)),
            Property::always("AckedNeverLost", |m: &Self, s: &State| s.acked_never_lost(m)),
            Property::always("SingleFaultDurable", |m: &Self, s: &State| s.single_fault_durable(m)),
            Property::always("NoGapCorruption", |_, s: &State| s.no_gap_corruption()),
            Property::always("NoSilentDoubleLoss", |_, s: &State| s.no_silent_double_loss()),
        ]
    }
}

pub fn run_all(threads: usize) {
    // 1. Intact models with host symmetry reduction (`Representative`):
    //    - CORE: 2 commits, 2 epochs, 2 crashes, failover + orphan self-drain + double loss.
    //    - DEEP_TAKEOVER: 3 epochs, 2 crashes (cascading takeovers & zombie fences).
    //    - HANDOFF: zero-pause controlled backup drain B1 -> B2 with in-flight CAS races.
    //    - HANDOFF_MID_SEGMENT: mid-segment continuations, `HandoffOldOnly` `need_cold` extension,
    //      `cas_sent` cutoff, and `note_handoff_new_append_failed`.
    let (core_unique, _) = crate::check::check_intact_sym(PeerWalModel::CORE, threads);
    assert!(core_unique > 1_000, "unexpectedly small Core state space: {core_unique}");
    let (deep_unique, _) = crate::check::check_intact_sym(PeerWalModel::DEEP_TAKEOVER, threads);
    assert!(deep_unique > 500, "unexpectedly small DeepTakeover state space: {deep_unique}");
    let (handoff_unique, _) = crate::check::check_intact_sym(PeerWalModel::HANDOFF, threads);
    assert!(handoff_unique > 500, "unexpectedly small Handoff state space: {handoff_unique}");
    let (mid_seg_unique, _) =
        crate::check::check_intact_sym(PeerWalModel::HANDOFF_MID_SEGMENT, threads);
    assert!(
        mid_seg_unique > 1_000,
        "unexpectedly small HandoffMidSegment state space: {mid_seg_unique}"
    );

    let base_mut = PeerWalModel {
        max_commits: 1,
        max_epochs: 2,
        max_crashes: 1,
        allow_handoff: false,
        allow_mid_segment: false,
        allow_failover: false,
        allow_orphan_drain: false,
        allow_double_loss: false,
        track_witnesses: false,
        rules: Rules::ALL,
    };

    // 2. Failing mutations: removing ANY single rule must violate its safety invariant.
    let mutations: &[(&str, PeerWalModel, &'static str, fn(&PeerWalModel, &State) -> bool)] = &[
        (
            "NoCasBeforeAck",
            PeerWalModel {
                max_epochs: 1,
                rules: Rules { cas_before_ack: false, ..Rules::ALL },
                ..base_mut
            },
            "AckedNeverLost",
            |m, s| s.acked_never_lost(m),
        ),
        (
            "NoPreservePeerOnTake",
            PeerWalModel {
                rules: Rules { preserve_peer_on_take: false, ..Rules::ALL },
                ..base_mut
            },
            "AckedNeverLost",
            |m, s| s.acked_never_lost(m),
        ),
        (
            "NoCheckPeerBeforeTake",
            PeerWalModel {
                rules: Rules { check_peer_before_take: false, ..Rules::ALL },
                ..base_mut
            },
            "AckedNeverLost",
            |m, s| s.acked_never_lost(m),
        ),
        (
            "NoCheckIncarnation",
            PeerWalModel {
                max_crashes: 2,
                rules: Rules { check_incarnation: false, ..Rules::ALL },
                ..base_mut
            },
            "NoSilentDoubleLoss",
            |_, s| s.no_silent_double_loss(),
        ),
        (
            "NoOpenChecksEpoch",
            PeerWalModel { rules: Rules { open_checks_epoch: false, ..Rules::ALL }, ..base_mut },
            "AckedNeverLost",
            |m, s| s.acked_never_lost(m),
        ),
        (
            "NoFenceBeforeRead",
            PeerWalModel {
                max_crashes: 0,
                rules: Rules { fence_before_read: false, ..Rules::ALL },
                ..base_mut
            },
            "AckedNeverLost",
            |m, s| s.acked_never_lost(m),
        ),
        (
            "NoEnforcePromise",
            PeerWalModel {
                max_crashes: 0,
                rules: Rules { enforce_promise: false, ..Rules::ALL },
                ..base_mut
            },
            "AckedNeverLost",
            |m, s| s.acked_never_lost(m),
        ),
        (
            "NoUploadBeforeClear",
            PeerWalModel { rules: Rules { upload_before_clear: false, ..Rules::ALL }, ..base_mut },
            "AckedNeverLost",
            |m, s| s.acked_never_lost(m),
        ),
        (
            "NoHandoffWaitsColdWatermark",
            PeerWalModel {
                rules: Rules { handoff_waits_cold_watermark: false, ..Rules::ALL },
                ..PeerWalModel::HANDOFF
            },
            "NoGapCorruption",
            |_, s| s.no_gap_corruption(),
        ),
        (
            "NoDualAckUntilCasDone",
            PeerWalModel {
                rules: Rules { dual_ack_until_cas_done: false, ..Rules::ALL },
                ..PeerWalModel::HANDOFF
            },
            "AckedNeverLost",
            |m, s| s.acked_never_lost(m),
        ),
        (
            "NoAbortOnlyBeforeCas",
            PeerWalModel {
                rules: Rules { abort_only_before_cas: false, ..Rules::ALL },
                ..PeerWalModel::HANDOFF
            },
            "AckedNeverLost",
            |m, s| s.acked_never_lost(m),
        ),
        (
            "NoExtendNeedColdOnOldOnly",
            PeerWalModel {
                max_commits: 2,
                rules: Rules { extend_need_cold_on_old_only: false, ..Rules::ALL },
                ..PeerWalModel::HANDOFF_MID_SEGMENT
            },
            "AckedNeverLost",
            |m, s| s.acked_never_lost(m),
        ),
        (
            "NoHandoffOldOnlyBeforeCas",
            PeerWalModel {
                max_commits: 2,
                rules: Rules { handoff_old_only_before_cas: false, ..Rules::ALL },
                ..PeerWalModel::HANDOFF_MID_SEGMENT
            },
            "AckedNeverLost",
            |m, s| s.acked_never_lost(m),
        ),
        (
            "NoDropAfterCas",
            PeerWalModel {
                max_epochs: 1,
                rules: Rules { drop_after_cas: false, ..Rules::ALL },
                ..base_mut
            },
            "AckedNeverLost",
            |m, s| s.acked_never_lost(m),
        ),
        (
            "NoFailoverWaitsColdAck",
            PeerWalModel {
                max_epochs: 1,
                max_crashes: 2,
                allow_failover: true,
                rules: Rules { failover_waits_cold_ack: false, ..Rules::ALL },
                ..base_mut
            },
            "AckedNeverLost",
            |m, s| s.acked_never_lost(m),
        ),
        (
            "NoDetachWaitsColdAck",
            PeerWalModel {
                max_epochs: 1,
                max_crashes: 0,
                rules: Rules { detach_waits_cold_ack: false, ..Rules::ALL },
                ..base_mut
            },
            "AckedNeverLost",
            |m, s| s.acked_never_lost(m),
        ),
        (
            "NoRefuseLostPeerWithoutDeclare",
            PeerWalModel {
                max_crashes: 2,
                allow_double_loss: true,
                rules: Rules { refuse_lost_peer_without_declare: false, ..Rules::ALL },
                ..base_mut
            },
            "NoSilentDoubleLoss",
            |_, s| s.no_silent_double_loss(),
        ),
    ];

    for &(label, model, expected_invariant, invariant) in mutations {
        crate::check::check_mutation(label, model, expected_invariant, invariant, threads);
    }

    // 3. Reachability witnesses.
    let w_core = PeerWalModel { track_witnesses: true, ..PeerWalModel::CORE };
    let w_handoff = PeerWalModel { track_witnesses: true, ..PeerWalModel::HANDOFF };
    let w_mid_seg = PeerWalModel {
        max_commits: 2,
        max_epochs: 1,
        max_crashes: 0,
        track_witnesses: true,
        ..PeerWalModel::HANDOFF_MID_SEGMENT
    };
    let reaches: &[(&str, PeerWalModel, &'static str, fn(&PeerWalModel, &State) -> bool)] = &[
        (
            "ReachesSteadyPeerAck",
            PeerWalModel { max_commits: 1, max_epochs: 1, max_crashes: 0, ..w_core },
            "SteadyPeerAck",
            |_, s| s.w_steady_peer_ack,
        ),
        ("ReachesZeroPauseHandoff", w_handoff, "ZeroPauseHandoff", |_, s| s.w_zero_pause_handoff),
        ("ReachesHandoffMidSegment", w_mid_seg, "HandoffMidSegment", |_, s| {
            s.w_handoff_mid_segment
        }),
        ("ReachesHandoffNewAppendFailed", w_mid_seg, "HandoffNewAppendFailed", |_, s| {
            s.w_handoff_new_append_failed
        }),
        ("ReachesHandoffCasCutoff", w_mid_seg, "HandoffCasCutoff", |_, s| s.w_handoff_cas_cutoff),
        (
            "ReachesWriterCrashRecovery",
            PeerWalModel { max_commits: 1, max_epochs: 2, max_crashes: 1, ..w_core },
            "WriterCrashRecovery",
            |_, s| s.w_writer_crash_recovered,
        ),
        (
            "ReachesBackupCrashFailover",
            PeerWalModel { max_commits: 1, max_epochs: 1, max_crashes: 1, ..w_core },
            "BackupCrashFailover",
            |_, s| s.w_backup_crash_failover,
        ),
        (
            "ReachesOrphanSelfDrain",
            PeerWalModel { max_commits: 1, max_epochs: 2, max_crashes: 1, ..w_core },
            "OrphanSelfDrain",
            |_, s| s.w_orphan_self_drained,
        ),
        (
            "ReachesZombieFenced",
            PeerWalModel { max_commits: 1, max_epochs: 2, max_crashes: 0, ..w_core },
            "ZombieFenced",
            |_, s| s.w_zombie_fenced,
        ),
        (
            "ReachesDoubleLossDeclared",
            PeerWalModel { max_commits: 1, max_epochs: 2, max_crashes: 2, ..w_core },
            "DoubleLossDeclared",
            |_, s| s.w_double_loss_declared,
        ),
    ];

    for &(label, model, witness_name, witness) in reaches {
        crate::check::check_reaches(label, model, witness_name, witness, threads);
    }
}
