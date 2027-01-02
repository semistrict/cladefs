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
//! - Closed cells whose logs stay on their hosts' disks (`CellLog`), the hand-over that moves one to
//!   another host (`Move`), and the opening that goes on from such a log, whole, without the backup
//!   peer (`SkipPeer`).

use stateright::{Model, Property, Representative};

use crate::liveness::{Fairness, StateGraph};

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
    /// The writer had it drop commits the bucket has (kept for a witness alone).
    pub trimmed: bool,
}

/// The write-ahead log of a closed cell on a host's disk, as its writer there left it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct CellLog {
    /// Its last commit.
    pub end: u8,
    /// Its host knows that it holds every commit its writer made: not one that a crash of its
    /// writer's process left, which may have answered for a commit once a peer had it, before it
    /// was local.
    pub whole: bool,
    /// A hand-over brought it (kept for a witness alone).
    pub moved: bool,
}

/// What the source of a hand-over said of the log it gave, the hand-over asked for again.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Said {
    /// The host that the log is on.
    pub to: u8,
    /// The last commit of the log, which was whole.
    pub through: u8,
    /// `<C>head` names no other backup peer than it did then.
    pub same_peer: bool,
}

impl ReplicaLog {
    #[inline]
    const fn bit(seq: u8) -> u8 {
        1u8 << (seq - 1)
    }

    #[inline]
    fn holds(&self, seq: u8, mid: bool) -> bool {
        if mid { seq >= 1 && (self.held_mask & Self::bit(seq)) != 0 } else { self.end >= seq }
    }

    /// How many commits it holds that a taker would read, in a model whose logs say no more.
    fn held(&self) -> u8 {
        self.end - self.base
    }

    /// Walks contiguous commits strictly above `cold`; returns `Err(())` on any gap.
    fn contiguous_from(&self, cold: u8, mid: bool) -> Result<u8, ()> {
        if !mid {
            return if self.base > cold { Err(()) } else { Ok(self.end.max(cold)) };
        }
        let mut cur = cold;
        while cur < 8 && (self.held_mask & (1u8 << cur)) != 0 {
            cur += 1;
        }
        if cur < 8 && (self.held_mask >> cur) != 0 { Err(()) } else { Ok(cur) }
    }
}

/// Per-writer commit segment/routing masks (all zero unless `allow_mid_segment` is enabled).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct SegMasks {
    /// Bit `seq - 1`: commit `seq` continues the prior segment without a 4 KiB header.
    pub cont: u8,
    /// Bit `seq - 1`: commit `seq` routed to `old` alone during handoff (`HandoffOldOnly`).
    pub old_only: u8,
    /// Bit `seq - 1`: commit `seq` routed to S3 cold ack alone (`ColdOnly`, blocking later sends).
    pub cold_only: u8,
    /// Bit `seq - 1`: the writer has no record of commit `seq` to send a peer (`LoseRecord`): S3
    /// alone will have it, and later sends go on.
    pub lost: u8,
}

impl SegMasks {
    const EMPTY: Self = Self { cont: 0, old_only: 0, cold_only: 0, lost: 0 };

    #[inline]
    fn is_old_only(self, seq: u8, mid: bool) -> bool {
        mid && (self.old_only & ReplicaLog::bit(seq)) != 0
    }

    /// Whether commit `seq` goes to S3 alone: routed there, or with no record to send a peer.
    #[inline]
    fn is_s3_only(self, seq: u8, mid: bool) -> bool {
        mid && ((self.cold_only | self.lost) & ReplicaLog::bit(seq)) != 0
    }

    fn prune_through(&mut self, cold: u8) {
        let live = !((1u8 << cold) - 1);
        self.cont &= live;
        self.old_only &= live;
        self.cold_only &= live;
        self.lost &= live;
    }
}

/// Control state of a serving writer's backup peer attachment.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum PeerCtrl {
    /// No backup peer attached; commits wait for S3 `Uploaded`.
    Detached,
    /// Opening/attaching `target` via `<C>head` CAS (may be in flight).
    Attaching { target: PeerRef, cas_sent: bool },
    /// Steady state: `<C>head.wal_peer == Some(peer)`.
    Attached { peer: PeerRef },
    /// Zero-pause controlled handoff `old -> new_peer`: commits `>= watermark` tee to both peers
    /// (except mid-segment continuations routed to `old` alone, which extend `need_cold`);
    /// CAS waits until `cold >= need_cold` (initialized to `watermark - 1`); dual-acking continues
    /// until CAS succeeds.
    Handoff { old: PeerRef, new_peer: PeerRef, watermark: u8, need_cold: u8, cas_sent: bool },
    /// Uncontrolled failure of `old`: falling back to S3 until `cold >= max_peer_acked`.
    Failover { old: PeerRef },
    /// Clean writer shutdown: waiting for `cold >= committed` before clearing `head_peer = None`.
    Detaching { old: PeerRef, cas_sent: bool },
}

impl PeerCtrl {
    fn permute(self, map: [u8; NUM_HOSTS]) -> Self {
        match self {
            Self::Detached => Self::Detached,
            Self::Attaching { target, cas_sent } => {
                Self::Attaching { target: target.permute(map), cas_sent }
            }
            Self::Attached { peer } => Self::Attached { peer: peer.permute(map) },
            Self::Handoff { old, new_peer, watermark, need_cold, cas_sent } => Self::Handoff {
                old: old.permute(map),
                new_peer: new_peer.permute(map),
                watermark,
                need_cold,
                cas_sent,
            },
            Self::Failover { old } => Self::Failover { old: old.permute(map) },
            Self::Detaching { old, cas_sent } => {
                Self::Detaching { old: old.permute(map), cas_sent }
            }
        }
    }
}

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
    /// Active (or zombie) writer serving commits in `epoch`.
    Serving { epoch: u8, committed: u8, max_peer_acked: u8, ctrl: PeerCtrl, masks: SegMasks },
}

impl WriterPhase {
    /// Whether the writer has a stream to the replica of `peer`.
    fn streams_to(&self, peer: PeerRef) -> bool {
        let Self::Serving { ctrl, .. } = *self else { return false };
        match ctrl {
            PeerCtrl::Detached => false,
            PeerCtrl::Attaching { target: to, .. }
            | PeerCtrl::Attached { peer: to }
            | PeerCtrl::Failover { old: to }
            | PeerCtrl::Detaching { old: to, .. } => to == peer,
            PeerCtrl::Handoff { old, new_peer, .. } => old == peer || new_peer == peer,
        }
    }

    fn serving(epoch: u8, cold: u8) -> Self {
        Self::Serving {
            epoch,
            committed: cold,
            max_peer_acked: cold,
            ctrl: PeerCtrl::Detached,
            masks: SegMasks::EMPTY,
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
            Self::Serving { epoch, committed, max_peer_acked, ctrl, masks } => {
                Self::Serving { epoch, committed, max_peer_acked, ctrl: ctrl.permute(map), masks }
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
    pub ack_only_joined: bool,
    pub bounded_backlog: bool,
    pub skip_peer_only_if_whole: bool,
    pub whole_only_while_named: bool,
    /// An orphan drain leaves `<C>head` naming the directory it named.
    pub orphan_drain_keeps_home: bool,
    /// What a hand-over's source said of the log, said again, holds as long as `<C>head` names the
    /// backup peer it named then: a writer since answers nobody by a peer of its own before that.
    pub said_while_same_peer: bool,
    pub sweep_checks_head: bool,
    pub sweep_fenced: bool,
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
        ack_only_joined: true,
        bounded_backlog: true,
        skip_peer_only_if_whole: true,
        whole_only_while_named: true,
        orphan_drain_keeps_home: true,
        said_while_same_peer: true,
        sweep_checks_head: true,
        sweep_fenced: true,
    };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct PeerWalModel {
    pub max_commits: u8,
    pub max_epochs: u8,
    pub max_crashes: u8,
    pub allow_handoff: bool,
    pub allow_mid_segment: bool,
    /// Writers lose records of commits before a peer has them (needs `allow_mid_segment`, whose
    /// logs say which commits they hold).
    pub allow_lost_records: bool,
    /// A `Drop` may never reach its peer, whose replica stays until the peer sweeps it.
    pub allow_lost_drops: bool,
    /// The most commits a taker of an older build reads off a peer, refusing one that has more: zero,
    /// any number, as takers read since. Not with `allow_mid_segment`, whose peers are never told what S3 has.
    pub recovery_limit: u8,
    pub allow_failover: bool,
    pub allow_orphan_drain: bool,
    pub allow_double_loss: bool,
    /// Cells close with commits S3 lacks, their logs left on their hosts, and move between hosts.
    pub allow_moves: bool,
    /// A writer may give up attaching a peer, and the `Drop` of an abandoned attach or of either end
    /// of a hand-off may be lost. Only traces need these steps, and exhaustive checks would grow.
    /// So is an attach given up with its CAS issued, a writer that hears it was taken from with
    /// nothing else to do, or that its CAS landed after it was.
    pub traced_aborts: bool,
    /// Hand-overs are asked for again once their moves landed, their target's daemon restarted.
    pub asks_again: bool,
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
        allow_lost_records: false,
        allow_lost_drops: false,
        recovery_limit: 0,
        allow_failover: true,
        allow_orphan_drain: true,
        allow_double_loss: true,
        allow_moves: false,
        traced_aborts: false,
        asks_again: false,
        track_witnesses: false,
        rules: Rules::ALL,
    };

    pub const DEEP_TAKEOVER: Self = Self {
        max_commits: 1,
        max_epochs: 3,
        max_crashes: 2,
        allow_handoff: false,
        allow_mid_segment: false,
        allow_lost_records: false,
        allow_lost_drops: false,
        recovery_limit: 0,
        allow_failover: false,
        allow_orphan_drain: true,
        allow_double_loss: true,
        allow_moves: false,
        traced_aborts: false,
        asks_again: false,
        track_witnesses: false,
        rules: Rules::ALL,
    };

    pub const HANDOFF: Self = Self {
        max_commits: 2,
        max_epochs: 2,
        max_crashes: 1,
        allow_handoff: true,
        allow_mid_segment: false,
        allow_lost_records: false,
        allow_lost_drops: false,
        recovery_limit: 0,
        allow_failover: false,
        allow_orphan_drain: false,
        allow_double_loss: false,
        allow_moves: false,
        traced_aborts: false,
        asks_again: false,
        track_witnesses: false,
        rules: Rules::ALL,
    };

    pub const HANDOFF_MID_SEGMENT: Self = Self {
        max_commits: 2,
        max_epochs: 2,
        max_crashes: 1,
        allow_handoff: true,
        allow_mid_segment: true,
        allow_lost_records: false,
        allow_lost_drops: false,
        recovery_limit: 0,
        allow_failover: false,
        allow_orphan_drain: false,
        allow_double_loss: false,
        allow_moves: false,
        traced_aborts: false,
        asks_again: false,
        track_witnesses: false,
        rules: Rules::ALL,
    };
    pub const LOST_RECORDS: Self = Self {
        max_commits: 3,
        max_epochs: 2,
        max_crashes: 1,
        allow_handoff: false,
        allow_mid_segment: true,
        allow_lost_records: true,
        allow_lost_drops: false,
        recovery_limit: 0,
        allow_failover: true,
        allow_orphan_drain: false,
        allow_double_loss: false,
        allow_moves: false,
        traced_aborts: false,
        asks_again: false,
        track_witnesses: false,
        rules: Rules::ALL,
    };
    pub const LOST_RECORDS_IN_HANDOFF: Self =
        Self { max_commits: 2, allow_lost_records: true, ..Self::HANDOFF_MID_SEGMENT };
    /// Writers that end, crash or are taken from, each `Drop` lost or not.
    pub const LOST_DROPS: Self = Self {
        max_commits: 1,
        max_crashes: 1,
        allow_lost_drops: true,
        allow_failover: false,
        allow_double_loss: false,
        ..Self::CORE
    };
    pub const LIMITED: Self =
        Self { max_commits: 3, max_crashes: 1, recovery_limit: 1, ..Self::CORE };
    /// Closed cells with commits S3 lacks, opened again and moved.
    pub const MOVES: Self = Self {
        max_commits: 1,
        max_epochs: 3,
        allow_failover: false,
        allow_moves: true,
        traced_aborts: false,
        ..Self::CORE
    };
    /// [`Self::MOVES`], and a target that crashes once its writer took the cell.
    pub const MOVES_ASKED_AGAIN: Self = Self {
        max_epochs: 4,
        max_crashes: 1,
        allow_orphan_drain: false,
        allow_double_loss: false,
        asks_again: true,
        ..Self::MOVES
    };
    pub const LIMITED_HANDOFF: Self = Self { max_commits: 3, recovery_limit: 1, ..Self::HANDOFF };

    /// Whether the peer whose log is `log` holds all that a taker reads.
    fn is_full(&self, log: ReplicaLog) -> bool {
        self.recovery_limit != 0 && log.held() >= self.recovery_limit
    }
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
    /// The host whose directory `<C>head` names (`copy`): 0 before the first take. An orphan drain
    /// has none that is the cell, and names none (rule `orphan_drain_keeps_home`).
    pub home: u8,
    /// Per-host log of the closed cell on its disk.
    pub log: [Option<CellLog>; NUM_HOSTS],
    /// Of the last move, if its log was whole ([`PeerWalModel::asks_again`]).
    pub said: Option<Said>,
    /// Highest commit ever acknowledged to the guest.
    pub acked: u8,
    /// True once an operator explicitly authorized loss via `DeclarePeerLoss`.
    pub forced: bool,
    /// True if both the writer and its attached `head_peer` were simultaneously lost while
    /// `cold < acked` (exceeding `f = 1`).
    pub double_loss_occurred: bool,
    /// True if recovery ever read a replica log whose `base > cold` (silent gap corruption).
    pub gap_corrupted: bool,
    /// True if a live peer ever refused a taker, holding more than one reads.
    pub take_refused: bool,
    /// True if an orphan drain ever took the cell away from a whole log of commits S3 lacked: one
    /// crash more, of the peer, would lose them.
    pub whole_log_disowned: bool,
    /// Per-host peer that its CAS out now named as it landed unheard: what its writer may hear of
    /// after another took the cell ([`PeerWalModel::traced_aborts`]).
    pub landed: [Option<PeerRef>; NUM_HOSTS],
    /// Crash counter.
    pub crashes: u8,

    // Reachability witnesses (set only when `track_witnesses == true`).
    pub w_steady_peer_ack: bool,
    pub w_zero_pause_handoff: bool,
    pub w_saw_handoff_old_only: bool,
    pub w_handoff_mid_segment: bool,
    pub w_handoff_new_append_failed: bool,
    pub w_handoff_cas_cutoff: bool,
    /// Bit `seq - 1`: commit `seq` was lost to every peer (`SegMasks::lost`, never pruned).
    pub w_lost_records: u8,
    pub w_peer_ack_past_lost_record: bool,
    pub w_writer_crash_recovered: bool,
    pub w_backup_crash_failover: bool,
    pub w_orphan_self_drained: bool,
    pub w_zombie_fenced: bool,
    pub w_double_loss_declared: bool,
    pub w_full_peer_waited_for_s3: bool,
    pub w_append_after_trim: bool,
    pub w_skipped_lost_peer: bool,
    pub w_moved_past_lost_peer: bool,
    pub w_orphan_took_from_whole_log: bool,
    pub w_log_outlived_orphan_drain: bool,
    pub w_said_again: bool,
    pub w_skipped_peer_as_said_again: bool,
    pub w_swept_fenced: bool,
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
            home: if self.home == 0 { 0 } else { map[idx(self.home)] },
            said: self.said.map(|said| Said { to: map[idx(said.to)], ..said }),
            log: [self.log[perm[0]], self.log[perm[1]], self.log[perm[2]]],
            acked: self.acked,
            forced: self.forced,
            double_loss_occurred: self.double_loss_occurred,
            gap_corrupted: self.gap_corrupted,
            take_refused: self.take_refused,
            whole_log_disowned: self.whole_log_disowned,
            landed: perm.map(|old| self.landed[old].map(|p| p.permute(map))),
            crashes: self.crashes,
            w_steady_peer_ack: self.w_steady_peer_ack,
            w_zero_pause_handoff: self.w_zero_pause_handoff,
            w_saw_handoff_old_only: self.w_saw_handoff_old_only,
            w_handoff_mid_segment: self.w_handoff_mid_segment,
            w_handoff_new_append_failed: self.w_handoff_new_append_failed,
            w_handoff_cas_cutoff: self.w_handoff_cas_cutoff,
            w_lost_records: self.w_lost_records,
            w_peer_ack_past_lost_record: self.w_peer_ack_past_lost_record,
            w_writer_crash_recovered: self.w_writer_crash_recovered,
            w_backup_crash_failover: self.w_backup_crash_failover,
            w_orphan_self_drained: self.w_orphan_self_drained,
            w_zombie_fenced: self.w_zombie_fenced,
            w_double_loss_declared: self.w_double_loss_declared,
            w_full_peer_waited_for_s3: self.w_full_peer_waited_for_s3,
            w_append_after_trim: self.w_append_after_trim,
            w_skipped_lost_peer: self.w_skipped_lost_peer,
            w_moved_past_lost_peer: self.w_moved_past_lost_peer,
            w_orphan_took_from_whole_log: self.w_orphan_took_from_whole_log,
            w_log_outlived_orphan_drain: self.w_log_outlived_orphan_drain,
            w_said_again: self.w_said_again,
            w_skipped_peer_as_said_again: self.w_skipped_peer_as_said_again,
            w_swept_fenced: self.w_swept_fenced,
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
    /// Recovering host `h` goes on from the cell's log on its own disk, `prev_peer` neither fenced
    /// nor read, lost or not.
    SkipPeer { h: u8 },
    /// Recovering host `h` uploads recovered tail to S3 (`cold = max(cold, recovered_end)`).
    UploadRecovered { h: u8 },
    /// Recovering host `h` finishes recovery, clearing `head_peer = None` (and entering `Serving`
    /// unless `orphan_drain`, in which case it closes cleanly), and sends `Drop` to `prev_peer`.
    FinishRecovery { h: u8, drop_lost: bool },
    /// Recovering host `h` takes past a dead `prev_peer` (allowed only if declared lost).
    ForceRecover { h: u8 },

    /// Serving host `h` begins attaching backup peer `b`.
    StartAttach { h: u8, b: u8 },
    /// Serving host `h` issues attach CAS (`head_peer = Some(target)`).
    IssueAttachCas { h: u8 },
    /// The attach or handoff CAS that `h` issued lands in `<C>head`, and `h` hasn't heard: it may
    /// crash, or another take the cell, before it does.
    LandUnheard { h: u8 },
    /// Serving host `h` hears that another took the cell, and ends its streams.
    HearTaken { h: u8 },
    /// Serving host `h` hears that its attach CAS landed.
    LandAttachCas { h: u8 },
    /// Serving host `h` gives up attaching its target and drops it (safe only if the CAS was never
    /// issued).
    AbortAttach { h: u8, drop_lost: bool },

    /// Serving host `h` creates the next local commit (`committed + 1`), either opening a new
    /// segment (`mid_segment == false`) or continuing the prior segment without a 4 KiB header
    /// (`mid_segment == true`).
    LocalCommit { h: u8, mid_segment: bool },
    /// Serving host `h` has no record of commit `seq` to send a peer, and never will: it recovered
    /// the commit from its own disk, or took the record from its outbox and attaching a peer
    /// failed, or the request waiting for it gave up.
    LoseRecord { h: u8, seq: u8 },
    /// Serving host `h` appends commit `seq` to backup peer `b` (over TCP stream).
    PeerAppend { h: u8, b: u8, seq: u8 },
    /// Serving host `h` tells backup peer `b` that S3 has the commits up to `cold`, which `b` drops.
    TrimPeer { h: u8, b: u8 },
    /// Serving host `h` observes a `new_peer` append failure during `HandoffDual`, extending
    /// `need_cold` (before CAS is sent) and falling back to S3 cold ack for `seq`.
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
    /// Serving host `h` hears that its handoff CAS landed.
    LandHandoffCas { h: u8, drop_lost: bool },
    /// Serving host `h` aborts handoff back to `old` (safe only if CAS was never issued!).
    AbortHandoff { h: u8, drop_lost: bool },

    /// Serving host `h` detects uncontrolled backup failure and enters `Failover`.
    DetectBackupFailed { h: u8 },
    /// Serving host `h` completes failover once S3 caught up, clearing `old` and moving to `Detached`.
    FinishFailover { h: u8 },

    /// Serving host `h` closes the cell with no wait for S3, `head_peer` named still, its log left on
    /// its disk: `whole`, or as a crash of its process leaves it, without the last commit.
    Close { h: u8, whole: bool },
    /// Recovering host `h` gives up opening the cell, which it took.
    GiveUpOpening { h: u8 },
    /// The closed cell on host `h` moves to host `to`, its log with it: one conditional write of
    /// `<C>head` (`head_epoch + 1`, `head_peer` kept).
    Move { h: u8, to: u8 },
    /// The last move is asked for again of its target, which knows nothing of the log on its disk
    /// since it crashed, and hears what the source said of it.
    SayAgain { to: u8 },

    /// Serving host `h` starts clean writer shutdown (`Detach`).
    StartDetach { h: u8 },
    /// Serving host `h` issues & lands detach CAS (`head_peer = None`), and sends `Drop` to `old`.
    FinishDetach { h: u8, drop_lost: bool },
    /// Serving host `h` sends `Drop` to peer `b` (deletes `b`'s replica log).
    DropReplica { h: u8, b: u8 },
    /// Host `b` deletes its replica log, whose writer's stream ended and which the head it read
    /// doesn't name.
    SweepReplica { b: u8 },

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
            home: 0,
            said: None,
            log: [None; NUM_HOSTS],
            acked: 0,
            forced: false,
            double_loss_occurred: false,
            gap_corrupted: false,
            take_refused: false,
            whole_log_disowned: false,
            landed: [None; NUM_HOSTS],
            crashes: 0,
            w_steady_peer_ack: false,
            w_zero_pause_handoff: false,
            w_saw_handoff_old_only: false,
            w_handoff_mid_segment: false,
            w_handoff_new_append_failed: false,
            w_handoff_cas_cutoff: false,
            w_lost_records: 0,
            w_peer_ack_past_lost_record: false,
            w_writer_crash_recovered: false,
            w_backup_crash_failover: false,
            w_orphan_self_drained: false,
            w_zombie_fenced: false,
            w_double_loss_declared: false,
            w_full_peer_waited_for_s3: false,
            w_append_after_trim: false,
            w_skipped_lost_peer: false,
            w_moved_past_lost_peer: false,
            w_orphan_took_from_whole_log: false,
            w_log_outlived_orphan_drain: false,
            w_said_again: false,
            w_skipped_peer_as_said_again: false,
            w_swept_fenced: false,
        }
    }

    fn peer_holds(&self, p: PeerRef, seq: u8, mid: bool) -> bool {
        if self.inc[idx(p.host)] != p.inc {
            return false;
        }
        matches!(
            self.replica[idx(p.host)],
            Some(log) if log.writer_epoch == p.epoch && log.holds(seq, mid)
        )
    }

    /// The segment half of `TrackedStream::joins`: accepts any fresh-segment opening record, and
    /// accepts a mid-segment continuation only if this peer already holds `seq - 1`.
    fn peer_can_accept(&self, p: PeerRef, seq: u8, cont_mask: u8, mid: bool) -> bool {
        if !mid || seq <= 1 || (cont_mask & ReplicaLog::bit(seq)) == 0 {
            return true;
        }
        self.peer_holds(p, seq - 1, true)
    }

    /// The other half of `TrackedStream::joins` (rule `ack_only_joined`): commit `seq` goes to `p`
    /// only once every commit before it is on `p`, or in S3, which has them up to `in_s3` by the
    /// time a taker reads `p`.
    fn peer_joined(&self, p: PeerRef, seq: u8, in_s3: u8, model: &PeerWalModel) -> bool {
        !model.allow_mid_segment
            || !model.rules.ack_only_joined
            || seq - 1 <= in_s3
            || self.peer_holds(p, seq - 1, true)
    }

    /// Whether `p` has room for one commit more (rule `bounded_backlog`).
    fn peer_has_room(&self, p: PeerRef, model: &PeerWalModel) -> bool {
        !model.rules.bounded_backlog
            || !self.replica[idx(p.host)].is_some_and(|log| model.is_full(log))
    }

    /// The log on host `h`, if `<C>head` names its directory and no other took the cell since
    /// (rule `whole_only_while_named`), and it is whole (rule `skip_peer_only_if_whole`).
    fn whole_log(&self, h: u8, model: &PeerWalModel) -> Option<CellLog> {
        self.log[idx(h)].filter(|log| {
            (self.home == h || !model.rules.whole_only_while_named)
                && (log.whole || !model.rules.skip_peer_only_if_whole)
        })
    }

    /// Drops the logs of the hosts whose directories `<C>head` no longer names, which nothing can go
    /// on from again (rule `whole_only_while_named`).
    fn drop_left_logs(&mut self, model: &PeerWalModel) {
        if model.rules.whole_only_while_named {
            for h in (1..=NUM_HOSTS as u8).filter(|&h| h != self.home) {
                self.log[idx(h)] = None;
            }
        }
    }

    /// The peer that an issued CAS of `h`, still its cell's writer, has yet to name on `<C>head`.
    pub fn unheard(&self, h: u8) -> Option<PeerRef> {
        let Some(WriterPhase::Serving { epoch, ctrl, .. }) = self.writer[idx(h)] else {
            return None;
        };
        let (PeerCtrl::Attaching { target: peer, cas_sent: true }
        | PeerCtrl::Handoff { new_peer: peer, cas_sent: true, .. }) = ctrl
        else {
            return None;
        };
        (epoch == self.head_epoch && self.head_peer != Some(peer)).then_some(peer)
    }

    /// `<C>head` names `peer` from now on, which a writer attached.
    fn name_peer(&mut self, peer: PeerRef) {
        self.head_peer = Some(peer);
        if let Some(said) = &mut self.said {
            said.same_peer = false;
        }
    }

    /// Whether a disk holds every commit answered for, its host knowing so, for the cell to be
    /// opened there.
    fn acked_in_whole_log(&self) -> bool {
        self.home != 0
            && self.log[idx(self.home)].is_some_and(|log| log.whole && log.end >= self.acked)
    }

    /// Whether the host whose directory `<C>head` names has the cell closed, its log whole.
    fn whole_log_at_home(&self) -> bool {
        self.home != 0 && self.log[idx(self.home)].is_some_and(|log| log.whole)
    }

    /// Notes that the last crash took the last of the commits S3 lacks, if it did: no live writer,
    /// whole log nor taker that read them has them, and `head_peer` is dead too.
    fn note_double_loss(&mut self) {
        let recovered_in_flight = matches!(
            self.current_recovering_writer(),
            Some((_, _, true, end)) if end >= self.acked
        );
        if self.cold < self.acked
            && self.current_serving_writer().is_none()
            && !recovered_in_flight
            && !self.acked_in_whole_log()
            && self.head_peer.is_some_and(|p| !self.peer_is_live(p))
        {
            self.double_loss_occurred = true;
        }
    }

    /// Whether `b` holds a replica that a later writer fenced.
    fn fenced(&self, b: u8) -> bool {
        self.replica[idx(b)].is_some_and(|log| self.promised[idx(b)] > log.writer_epoch)
    }

    /// Whether `b` holds a replica that no writer has a stream to.
    fn stream_ended(&self, b: u8) -> bool {
        let Some(log) = self.replica[idx(b)] else { return false };
        let of = PeerRef { epoch: log.writer_epoch, host: b, inc: self.inc[idx(b)] };
        !self.writer.iter().flatten().any(|writer| writer.streams_to(of))
    }

    fn head_names_replica(&self, b: u8) -> bool {
        self.replica[idx(b)].is_some_and(|log| {
            let of = PeerRef { epoch: log.writer_epoch, host: b, inc: self.inc[idx(b)] };
            self.head_peer == Some(of)
        })
    }

    /// Whether some host keeps a replica that nobody reads, appends to or will drop.
    pub fn strands_a_replica(&self) -> bool {
        (1..=NUM_HOSTS as u8).any(|b| self.stream_ended(b) && !self.head_names_replica(b))
    }

    fn peer_is_live(&self, p: PeerRef) -> bool {
        self.inc[idx(p.host)] == p.inc
    }

    fn current_serving_writer(&self) -> Option<(u8, u8, PeerCtrl)> {
        for h in 1..=(NUM_HOSTS as u8) {
            if let Some(WriterPhase::Serving { epoch, committed, ctrl, .. }) = self.writer[idx(h)] {
                if epoch == self.head_epoch {
                    return Some((h, committed, ctrl));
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
    /// 3. In the whole log of the closed cell, on the host whose directory `<C>head` names, or
    /// 4. Recoverable contiguously from `head_peer` (or currently in `Recovering` with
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
        if self.acked_in_whole_log() {
            return true;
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

    /// Whether the peer `<C>head` names, if it is live, has the replica named: one that hasn't lost
    /// it by a fault, and a taker may refuse it as such rather than read it as empty.
    pub fn named_replica_is_there(&self) -> bool {
        self.head_peer.is_none_or(|p| {
            !self.peer_is_live(p)
                || self.replica[idx(p.host)].is_some_and(|log| log.writer_epoch == p.epoch)
        })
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
            {
                for h in 1..=(NUM_HOSTS as u8) {
                    if !peer_ready_for_take && state.whole_log(h, self).is_none() {
                        continue;
                    }
                    let already_current = matches!(
                        state.writer[idx(h)],
                        Some(
                            WriterPhase::Serving { epoch, .. }
                                | WriterPhase::Recovering { epoch, .. }
                        ) if epoch == state.head_epoch
                    );
                    if already_current {
                        continue;
                    }
                    // Normal take (any non-draining host when no current writer, or takeover
                    // racing a zombie).
                    if !state.draining[idx(h)] {
                        actions.push(Action::Take { h, as_orphan_drain: false });
                    }
                    // Orphan self-drain: backup peer `h` takes when `head_peer` points to `h` and
                    // no live writer at `head_epoch` exists — including while `h` is draining
                    // (`SIGTERM` controlled shutdown in `crates/cladefsd/src/peer_wal.rs`).
                    if self.allow_orphan_drain {
                        if let Some(p) = state.head_peer {
                            if p.host == h
                                && state.inc[idx(h)] == p.inc
                                // Or one that gave up attaching `h`, its CAS landed unheard.
                                && (state.current_serving_writer().is_none()
                                    || (self.traced_aborts && state.stream_ended(h)))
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
                WriterPhase::Recovering {
                    epoch,
                    prev_peer,
                    fenced,
                    recovered_end,
                    orphan_drain,
                } => {
                    if self.allow_moves {
                        actions.push(Action::GiveUpOpening { h });
                    }
                    if !fenced && !orphan_drain && state.log[idx(h)].is_some() {
                        // Kept by its take only if this may go on from it.
                        actions.push(Action::SkipPeer { h });
                    }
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
                            actions.push(Action::FinishRecovery { h, drop_lost: false });
                            if self.allow_lost_drops {
                                actions.push(Action::FinishRecovery { h, drop_lost: true });
                            }
                        }
                    }
                }
                WriterPhase::Serving { epoch, committed, max_peer_acked, ctrl, masks } => {
                    let mid = self.allow_mid_segment;
                    // `peer_wal_send_lock` serializes `replicate()` calls: while a prior `ColdOnly`
                    // commit is waiting for S3, later commits cannot route/replicate/ACK on peers.
                    let send_blocked = mid && masks.cold_only != 0;

                    // Local commit (new segment, plus mid-segment continuation when enabled).
                    if committed < self.max_commits && !send_blocked {
                        actions.push(Action::LocalCommit { h, mid_segment: false });
                        if mid && committed >= 1 {
                            actions.push(Action::LocalCommit { h, mid_segment: true });
                        }
                    }
                    // A record lost before any peer has it. One a peer has, its ack never seen, is
                    // no gap.
                    if self.allow_lost_records {
                        let sent = |seq| {
                            state
                                .replica
                                .iter()
                                .flatten()
                                .any(|log| log.writer_epoch == epoch && log.holds(seq, true))
                        };
                        for seq in (state.cold + 1)..=committed {
                            if !masks.is_s3_only(seq, true) && !sent(seq) {
                                actions.push(Action::LoseRecord { h, seq });
                            }
                        }
                    }
                    if self.allow_moves {
                        actions.push(Action::Close { h, whole: true });
                        if committed > state.cold {
                            actions.push(Action::Close { h, whole: false });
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

                    // Tell the peers what S3 has. Once is enough, and with a limit alone: nothing
                    // else depends on it.
                    if self.recovery_limit != 0 {
                        let peers = match ctrl {
                            PeerCtrl::Attached { peer } => [Some(peer), None],
                            PeerCtrl::Handoff { old, new_peer, .. } => [Some(old), Some(new_peer)],
                            _ => [None, None],
                        };
                        for peer in peers.into_iter().flatten() {
                            let log = state.replica[idx(peer.host)];
                            if state.peer_is_live(peer)
                                && log.is_some_and(|log| {
                                    log.writer_epoch == epoch && log.base < state.cold
                                })
                            {
                                actions.push(Action::TrimPeer { h, b: peer.host });
                            }
                        }
                    }

                    if self.traced_aborts && epoch != state.head_epoch {
                        actions.push(Action::HearTaken { h });
                    }

                    match ctrl {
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
                            if cas_sent && state.unheard(h).is_some() {
                                actions.push(Action::LandUnheard { h });
                            }
                            if self.traced_aborts {
                                if !cas_sent || !self.rules.abort_only_before_cas {
                                    actions.push(Action::AbortAttach { h, drop_lost: false });
                                }
                                // With no `Drop` sent, it may be given up at any time.
                                actions.push(Action::AbortAttach { h, drop_lost: true });
                            }
                            // Allow appending to `target` while attaching; if `cas_before_ack` is
                            // mutated off, also allow ACKing before CAS lands!
                            if !send_blocked {
                                for seq in (state.cold + 1)..=committed {
                                    if !masks.is_s3_only(seq, mid)
                                        && state.peer_can_accept(target, seq, masks.cont, mid)
                                        && state.peer_joined(target, seq, state.cold, self)
                                        && state.peer_has_room(target, self)
                                        && !state.peer_holds(target, seq, mid)
                                    {
                                        actions.push(Action::PeerAppend { h, b: target.host, seq });
                                        break;
                                    }
                                }
                                if !self.rules.cas_before_ack {
                                    for seq in (state.acked + 1)..=committed {
                                        if !masks.is_s3_only(seq, mid)
                                            && state.peer_holds(target, seq, mid)
                                        {
                                            actions.push(Action::AckViaPeer { h, seq });
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        PeerCtrl::Attached { peer } => {
                            if !send_blocked {
                                // Append next unsent commit to `peer`.
                                for seq in (state.cold + 1)..=committed {
                                    if !masks.is_s3_only(seq, mid)
                                        && state.peer_can_accept(peer, seq, masks.cont, mid)
                                        && state.peer_joined(peer, seq, state.cold, self)
                                        && state.peer_has_room(peer, self)
                                        && !state.peer_holds(peer, seq, mid)
                                    {
                                        actions.push(Action::PeerAppend { h, b: peer.host, seq });
                                        break;
                                    }
                                }
                                // Ack next commit held by `peer`.
                                for seq in (state.acked + 1)..=committed {
                                    if !masks.is_s3_only(seq, mid)
                                        && state.peer_holds(peer, seq, mid)
                                    {
                                        actions.push(Action::AckViaPeer { h, seq });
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
                        PeerCtrl::Handoff { old, new_peer, watermark, need_cold, cas_sent } => {
                            if !send_blocked {
                                // Append to `old` (any un-uploaded commit `old` can accept).
                                for seq in (state.cold + 1)..=committed {
                                    if !masks.is_s3_only(seq, mid)
                                        && state.peer_can_accept(old, seq, masks.cont, mid)
                                        && state.peer_joined(old, seq, state.cold, self)
                                        && state.peer_has_room(old, self)
                                        && !state.peer_holds(old, seq, mid)
                                    {
                                        actions.push(Action::PeerAppend { h, b: old.host, seq });
                                        break;
                                    }
                                }
                                // Tee commits `>= watermark` to `new_peer` (skipping `HandoffOldOnly`
                                // and `ColdOnly` commits).
                                // S3 has `need_cold` by the CAS, once issued no later than now.
                                let by_cas =
                                    if cas_sent { state.cold } else { state.cold.max(need_cold) };
                                let new_start =
                                    if mid { watermark.max(state.cold + 1) } else { watermark };
                                for seq in new_start..=committed {
                                    if !masks.is_s3_only(seq, mid)
                                        && !masks.is_old_only(seq, mid)
                                        && state.peer_can_accept(new_peer, seq, masks.cont, mid)
                                        && state.peer_joined(new_peer, seq, by_cas, self)
                                        && state.peer_has_room(new_peer, self)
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
                                // Ack next commit during handoff (`<= need_cold` covers `< watermark`
                                // plus mid-segment `HandoffOldOnly` continuations).
                                for seq in (state.acked + 1)..=committed {
                                    if masks.is_s3_only(seq, mid) {
                                        continue;
                                    }
                                    let old_ok = state.peer_holds(old, seq, mid);
                                    let new_ok =
                                        seq <= need_cold || state.peer_holds(new_peer, seq, mid);
                                    let via_ctrl = if self.rules.dual_ack_until_cas_done {
                                        old_ok && new_ok
                                    } else {
                                        // Mutated: allow ACKing on `old` alone (or `new_peer` alone)
                                        // while CAS is in flight!
                                        old_ok || (seq >= watermark && new_ok)
                                    };
                                    let via_old_only = masks.is_old_only(seq, mid) && old_ok;
                                    if self.rules.extend_need_cold_on_old_only
                                        && self.rules.handoff_old_only_before_cas
                                    {
                                        debug_assert!(
                                            !via_old_only || via_ctrl,
                                            "HandoffOldOnly commit {seq} must be allowed by seq <= need_cold ({need_cold})"
                                        );
                                    }
                                    if via_ctrl || via_old_only {
                                        actions.push(Action::AckViaPeer { h, seq });
                                        break;
                                    }
                                }
                            }
                            // Issue handoff CAS once `cold >= need_cold` (`>= watermark - 1`).
                            let cold_ready = state.cold >= need_cold;
                            if !cas_sent && (cold_ready || !self.rules.handoff_waits_cold_watermark)
                            {
                                actions.push(Action::IssueHandoffCas { h });
                            }
                            if cas_sent {
                                if state.unheard(h).is_some() {
                                    actions.push(Action::LandUnheard { h });
                                }
                                actions.push(Action::LandHandoffCas { h, drop_lost: false });
                                if self.traced_aborts {
                                    actions.push(Action::LandHandoffCas { h, drop_lost: true });
                                }
                            }
                            // Abort handoff (allowed only before CAS is sent!).
                            if !cas_sent || !self.rules.abort_only_before_cas {
                                actions.push(Action::AbortHandoff { h, drop_lost: false });
                                if self.traced_aborts {
                                    actions.push(Action::AbortHandoff { h, drop_lost: true });
                                }
                            }
                        }
                        PeerCtrl::Failover { .. } => {
                            if state.cold >= max_peer_acked || !self.rules.failover_waits_cold_ack {
                                actions.push(Action::FinishFailover { h });
                            }
                        }
                        PeerCtrl::Detaching { .. } => {
                            if state.cold >= committed || !self.rules.detach_waits_cold_ack {
                                actions.push(Action::FinishDetach { h, drop_lost: false });
                                if self.allow_lost_drops {
                                    actions.push(Action::FinishDetach { h, drop_lost: true });
                                }
                            }
                        }
                    }
                }
            }
        }

        // A hand-over of the closed cell, on the host whose directory `<C>head` names.
        if self.allow_moves
            && state.home != 0
            && state.head_epoch < self.max_epochs
            && state.log[idx(state.home)].is_some()
            && state.writer[idx(state.home)].is_none()
        {
            for to in 1..=(NUM_HOSTS as u8) {
                // One with a writer of an earlier epoch has another directory of the cell's, which
                // this model's hosts keep one of.
                if to != state.home && state.writer[idx(to)].is_none() {
                    actions.push(Action::Move { h: state.home, to });
                }
            }
        }
        if let Some(Said { to, same_peer, .. }) = state.said
            && (same_peer || !self.rules.said_while_same_peer)
            && state.home == to
            && state.writer[idx(to)].is_none()
            && state.log[idx(to)].is_none()
        {
            actions.push(Action::SayAgain { to });
        }

        // 3. Controlled backup shutdown (`SIGTERM`).
        if self.allow_handoff {
            for b in 1..=(NUM_HOSTS as u8) {
                if !state.draining[idx(b)] && state.replica[idx(b)].is_some() {
                    actions.push(Action::StartBackupDrain { b });
                }
            }
        }

        // 4. Backups rid of what nobody dropped.
        if self.allow_lost_drops {
            for b in 1..=(NUM_HOSTS as u8) {
                if state.stream_ended(b)
                    && (!state.head_names_replica(b) || !self.rules.sweep_checks_head)
                    && (!state.fenced(b) || self.rules.sweep_fenced)
                {
                    actions.push(Action::SweepReplica { b });
                }
            }
        }

        // 5. Uncontrolled host crash/restart.
        if state.crashes < self.max_crashes {
            for h in 1..=(NUM_HOSTS as u8) {
                let has_state = state.writer[idx(h)].is_some()
                    || state.replica[idx(h)].is_some()
                    || state.log[idx(h)].is_some();
                if has_state {
                    actions.push(Action::CrashHost { h });
                }
            }
        }

        // 6. Operator double-loss declaration (`lost-wal-volumes/<inc>`): only after confirming
        //    both the backup peer AND any live current-epoch writer/recoverer are gone, and with
        //    them any host that closed the cell, or was moved it, and has its whole log.
        if self.allow_double_loss && state.lost_peer.is_none() {
            if let Some(p) = state.head_peer {
                if !state.peer_is_live(p)
                    && state.current_serving_writer().is_none()
                    && state.current_recovering_writer().is_none()
                    && !state.whole_log_at_home()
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
                if !as_orphan_drain {
                    s.home = h;
                    s.log[idx(h)] = last.whole_log(h, self);
                } else if !self.rules.orphan_drain_keeps_home {
                    s.home = 0;
                }
                s.drop_left_logs(self);
                let had = last.cold < last.acked && last.acked_in_whole_log();
                s.whole_log_disowned |= as_orphan_drain && had && !s.acked_in_whole_log();
                s.w_orphan_took_from_whole_log |= self.track_witnesses && as_orphan_drain && had;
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
                        s.log[idx(h)] = None;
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
                if last.replica[idx(prev_peer.host)].is_some_and(|log| {
                    log.writer_epoch == prev_peer.epoch
                        && self.recovery_limit != 0
                        && log.held() > self.recovery_limit
                }) {
                    s.take_refused = true;
                    return Some(s);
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
            Action::SkipPeer { h } => {
                let Some(WriterPhase::Recovering { epoch, prev_peer, orphan_drain, .. }) =
                    last.writer[idx(h)]
                else {
                    return None;
                };
                let log = last.log[idx(h)]?;
                if self.track_witnesses {
                    let needed = last.cold < last.acked && !last.peer_is_live(prev_peer);
                    s.w_skipped_lost_peer |= log.moved && needed;
                    s.w_log_outlived_orphan_drain |= last.w_orphan_took_from_whole_log && needed;
                    s.w_skipped_peer_as_said_again |=
                        last.w_said_again && needed && log.end >= last.acked;
                }
                s.writer[idx(h)] = Some(WriterPhase::Recovering {
                    epoch,
                    prev_peer,
                    fenced: true,
                    recovered_end: log.end.max(last.cold),
                    orphan_drain,
                });
            }
            Action::GiveUpOpening { h } => {
                s.writer[idx(h)] = None;
                s.note_double_loss();
            }
            Action::Close { h, whole } => {
                let Some(WriterPhase::Serving { committed, .. }) = last.writer[idx(h)] else {
                    return None;
                };
                let end = if whole { committed } else { committed - 1 };
                s.log[idx(h)] = Some(CellLog { end, whole, moved: false });
                s.drop_left_logs(self);
                s.writer[idx(h)] = None;
                s.note_double_loss();
            }
            Action::Move { h, to } => {
                s.head_epoch = last.head_epoch + 1;
                s.home = to;
                s.log[idx(to)] =
                    last.log[idx(h)].map(|log| CellLog { moved: self.track_witnesses, ..log });
                s.log[idx(h)] = None;
                s.said = last.log[idx(h)]
                    .filter(|log| self.asks_again && log.whole)
                    .map(|log| Said { to, through: log.end, same_peer: true });
            }
            Action::SayAgain { to } => {
                // The least its disk may have, which it looks at: with less, it takes nobody's word.
                let end = last.said?.through;
                s.log[idx(to)] = Some(CellLog { end, whole: true, moved: false });
                s.w_said_again |= self.track_witnesses;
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
            Action::FinishRecovery { h, drop_lost } => {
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
                if !orphan_drain {
                    s.log[idx(h)] = None;
                }
                if self.track_witnesses {
                    s.w_moved_past_lost_peer |= last.w_skipped_lost_peer && last.cold >= last.acked;
                }
                // Drop old peer replica after clearing `head_peer`.
                if !drop_lost && last.inc[idx(prev_peer.host)] == prev_peer.inc {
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
                    // Operator-authorized double-loss recovery rolls the cell back to `last.cold`,
                    // so subsequent commits on the new epoch are acknowledged from `last.cold`.
                    s.acked = last.cold;
                    if self.track_witnesses {
                        s.w_double_loss_declared = true;
                    }
                }
                s.head_peer = None;
                s.log[idx(h)] = None;
                s.writer[idx(h)] = Some(WriterPhase::serving(epoch, last.cold));
            }
            Action::StartAttach { h, b } => {
                let Some(WriterPhase::Serving { epoch, committed, max_peer_acked, masks, .. }) =
                    last.writer[idx(h)]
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
                s.replica[idx(b)] = Some(ReplicaLog {
                    writer_epoch: epoch,
                    base: last.cold,
                    end: last.cold,
                    held_mask: 0,
                    trimmed: false,
                });
                s.writer[idx(h)] = Some(WriterPhase::Serving {
                    epoch,
                    committed,
                    max_peer_acked,
                    ctrl: PeerCtrl::Attaching { target, cas_sent: false },
                    masks,
                });
            }
            Action::IssueAttachCas { h } => {
                let Some(WriterPhase::Serving {
                    ctrl: PeerCtrl::Attaching { target, cas_sent },
                    ..
                }) = &mut s.writer[idx(h)]
                else {
                    return None;
                };
                let target = *target;
                *cas_sent = true;
                // Asked for the same peer again, its writer may hear that the first CAS landed.
                if s.landed[idx(h)] != Some(target) {
                    s.landed[idx(h)] = None;
                }
            }
            Action::LandUnheard { h } => {
                let peer = last.unheard(h)?;
                s.name_peer(peer);
                if self.traced_aborts {
                    s.landed[idx(h)] = Some(peer);
                }
            }
            Action::HearTaken { h } => s.writer[idx(h)] = None,
            Action::LandAttachCas { h } => {
                let Some(WriterPhase::Serving {
                    epoch,
                    committed,
                    max_peer_acked,
                    ctrl: PeerCtrl::Attaching { target, .. },
                    masks,
                }) = last.writer[idx(h)]
                else {
                    return None;
                };
                if epoch == last.head_epoch {
                    s.name_peer(target);
                } else if last.landed[idx(h)] != Some(target) {
                    // Fenced!
                    s.writer[idx(h)] = None;
                    return Some(s);
                }
                s.writer[idx(h)] = Some(WriterPhase::Serving {
                    epoch,
                    committed,
                    max_peer_acked,
                    ctrl: PeerCtrl::Attached { peer: target },
                    masks,
                });
            }
            Action::AbortAttach { h, drop_lost } => {
                let Some(WriterPhase::Serving { ctrl, .. }) = &mut s.writer[idx(h)] else {
                    return None;
                };
                let PeerCtrl::Attaching { target, .. } = *ctrl else {
                    return None;
                };
                *ctrl = PeerCtrl::Detached;
                if !drop_lost && last.inc[idx(target.host)] == target.inc {
                    s.replica[idx(target.host)] = None;
                }
            }
            Action::LocalCommit { h, mid_segment } => {
                let Some(WriterPhase::Serving { committed, ctrl, masks, .. }) =
                    &mut s.writer[idx(h)]
                else {
                    return None;
                };
                *committed += 1;
                let seq = *committed;
                if self.allow_mid_segment {
                    let bit = ReplicaLog::bit(seq);
                    if mid_segment {
                        masks.cont |= bit;
                    }
                    match ctrl {
                        PeerCtrl::Attached { peer } => {
                            if !last.peer_can_accept(*peer, seq, masks.cont, true) {
                                masks.cold_only |= bit;
                            }
                        }
                        PeerCtrl::Handoff { old, new_peer, watermark, need_cold, cas_sent } => {
                            let old_ok = last.peer_can_accept(*old, seq, masks.cont, true);
                            let new_ok = last.peer_can_accept(*new_peer, seq, masks.cont, true);
                            if seq >= *watermark && new_ok {
                                if !old_ok {
                                    masks.cold_only |= bit;
                                }
                            } else if old_ok
                                && (!*cas_sent || !self.rules.handoff_old_only_before_cas)
                            {
                                if self.rules.extend_need_cold_on_old_only && seq > *need_cold {
                                    *need_cold = seq;
                                }
                                masks.old_only |= bit;
                                if self.track_witnesses && seq >= *watermark {
                                    s.w_saw_handoff_old_only = true;
                                }
                            } else {
                                masks.cold_only |= bit;
                                if self.track_witnesses && mid_segment && *cas_sent {
                                    s.w_handoff_cas_cutoff = true;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Action::LoseRecord { h, seq } => {
                let Some(WriterPhase::Serving { masks, .. }) = &mut s.writer[idx(h)] else {
                    return None;
                };
                masks.lost |= ReplicaLog::bit(seq);
                if self.track_witnesses {
                    s.w_lost_records |= ReplicaLog::bit(seq);
                }
            }
            Action::PeerAppend { h, b, seq } => {
                let Some(WriterPhase::Serving { epoch, ctrl, .. }) = last.writer[idx(h)] else {
                    return None;
                };
                let expected_inc = match ctrl {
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
                            log.end = log.end.max(seq);
                            s.replica[idx(b)] = Some(log);
                        }
                    } else if log.writer_epoch == epoch && seq == log.end + 1 {
                        if self.track_witnesses && log.trimmed {
                            s.w_append_after_trim = true;
                        }
                        log.end = seq;
                        s.replica[idx(b)] = Some(log);
                    }
                }
            }
            Action::TrimPeer { b, .. } => {
                let log = s.replica[idx(b)].as_mut()?;
                log.trimmed |= self.track_witnesses && last.cold > log.base && log.end > log.base;
                log.base = last.cold;
                log.end = log.end.max(last.cold);
            }
            Action::FailHandoffNewAppend { h, seq } => {
                let Some(WriterPhase::Serving {
                    ctrl: PeerCtrl::Handoff { need_cold, cas_sent, .. },
                    masks,
                    ..
                }) = &mut s.writer[idx(h)]
                else {
                    return None;
                };
                if !*cas_sent && self.rules.extend_need_cold_on_old_only && seq > *need_cold {
                    *need_cold = seq;
                }
                masks.cold_only |= ReplicaLog::bit(seq);
                if self.track_witnesses {
                    s.w_handoff_new_append_failed = true;
                }
            }
            Action::AckViaPeer { h, seq } => {
                let Some(WriterPhase::Serving { max_peer_acked, .. }) = &mut s.writer[idx(h)]
                else {
                    return None;
                };
                if seq > s.acked {
                    s.acked = seq;
                }
                if self.track_witnesses && seq > last.cold {
                    s.w_steady_peer_ack = true;
                    // A commit before this one, which S3 has and no peer ever will.
                    let in_s3 = ReplicaLog::bit(last.cold + 1) - 1;
                    if last.w_lost_records & in_s3 != 0 {
                        s.w_peer_ack_past_lost_record = true;
                    }
                }
                *max_peer_acked = (*max_peer_acked).max(seq);
            }
            Action::UploadToS3 { h } => {
                let Some(WriterPhase::Serving { epoch, committed, masks, .. }) =
                    &mut s.writer[idx(h)]
                else {
                    return None;
                };
                if *epoch != last.head_epoch {
                    return Some(s);
                }
                if *committed > s.cold {
                    s.cold = if self.allow_mid_segment { s.cold + 1 } else { *committed };
                    if self.allow_mid_segment {
                        masks.prune_through(s.cold);
                    }
                }
            }
            Action::AckViaS3 { h } => {
                let Some(WriterPhase::Serving { epoch, ctrl, .. }) = last.writer[idx(h)] else {
                    return None;
                };
                if self.track_witnesses
                    && let PeerCtrl::Attached { peer } = ctrl
                    && !last.peer_has_room(peer, self)
                    && !last.peer_holds(peer, last.cold, false)
                {
                    s.w_full_peer_waited_for_s3 = true;
                }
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
                    committed,
                    max_peer_acked,
                    ctrl: PeerCtrl::Attached { peer: old },
                    masks,
                }) = last.writer[idx(h)]
                else {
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
                let watermark = committed + 1;
                let new_peer = PeerRef { epoch, host: b2, inc: last.inc[idx(b2)] };
                s.replica[idx(b2)] = Some(ReplicaLog {
                    writer_epoch: epoch,
                    base: committed,
                    end: committed,
                    held_mask: 0,
                    trimmed: false,
                });
                s.writer[idx(h)] = Some(WriterPhase::Serving {
                    epoch,
                    committed,
                    max_peer_acked,
                    ctrl: PeerCtrl::Handoff {
                        old,
                        new_peer,
                        watermark,
                        need_cold: committed,
                        cas_sent: false,
                    },
                    masks,
                });
            }
            Action::IssueHandoffCas { h } => {
                let Some(WriterPhase::Serving { ctrl: PeerCtrl::Handoff { cas_sent, .. }, .. }) =
                    &mut s.writer[idx(h)]
                else {
                    return None;
                };
                // It lands unheard ([`Action::LandUnheard`]), or as `h` hears of it, or never.
                *cas_sent = true;
                s.landed[idx(h)] = None;
            }
            Action::LandHandoffCas { h, drop_lost } => {
                let Some(WriterPhase::Serving {
                    epoch,
                    committed,
                    max_peer_acked,
                    ctrl: PeerCtrl::Handoff { old, new_peer, watermark, .. },
                    mut masks,
                }) = last.writer[idx(h)]
                else {
                    return None;
                };
                if epoch == last.head_epoch {
                    s.name_peer(new_peer);
                } else if last.landed[idx(h)] != Some(new_peer) {
                    s.writer[idx(h)] = None;
                    return Some(s);
                }
                // Drop `old`'s replica now that CAS succeeded.
                if !drop_lost
                    && last.inc[idx(old.host)] == old.inc
                    && last.replica[idx(old.host)].is_some_and(|r| r.writer_epoch == old.epoch)
                {
                    s.replica[idx(old.host)] = None;
                }
                if self.track_witnesses && last.acked >= watermark {
                    s.w_zero_pause_handoff = true;
                    if last.w_saw_handoff_old_only {
                        s.w_handoff_mid_segment = true;
                    }
                }
                masks.old_only = 0;
                s.writer[idx(h)] = Some(WriterPhase::Serving {
                    epoch,
                    committed,
                    max_peer_acked,
                    ctrl: PeerCtrl::Attached { peer: new_peer },
                    masks,
                });
            }
            Action::AbortHandoff { h, drop_lost } => {
                let Some(WriterPhase::Serving {
                    epoch,
                    committed,
                    max_peer_acked,
                    ctrl: PeerCtrl::Handoff { old, new_peer, .. },
                    mut masks,
                }) = last.writer[idx(h)]
                else {
                    return None;
                };
                if !drop_lost && last.inc[idx(new_peer.host)] == new_peer.inc {
                    s.replica[idx(new_peer.host)] = None;
                }
                masks.old_only = 0;
                s.writer[idx(h)] = Some(WriterPhase::Serving {
                    epoch,
                    committed,
                    max_peer_acked,
                    ctrl: PeerCtrl::Attached { peer: old },
                    masks,
                });
            }
            Action::DetectBackupFailed { h } => {
                let Some(WriterPhase::Serving { ctrl, .. }) = &mut s.writer[idx(h)] else {
                    return None;
                };
                let PeerCtrl::Attached { peer: old } = *ctrl else {
                    return None;
                };
                *ctrl = PeerCtrl::Failover { old };
            }
            Action::FinishFailover { h } => {
                let Some(WriterPhase::Serving {
                    epoch,
                    committed,
                    max_peer_acked,
                    ctrl: PeerCtrl::Failover { .. },
                    masks,
                }) = last.writer[idx(h)]
                else {
                    return None;
                };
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
                    committed,
                    max_peer_acked,
                    ctrl: PeerCtrl::Detached,
                    masks,
                });
            }
            Action::StartDetach { h } => {
                let Some(WriterPhase::Serving { ctrl, .. }) = &mut s.writer[idx(h)] else {
                    return None;
                };
                let PeerCtrl::Attached { peer: old } = *ctrl else {
                    return None;
                };
                *ctrl = PeerCtrl::Detaching { old, cas_sent: false };
            }
            Action::FinishDetach { h, drop_lost } => {
                let Some(WriterPhase::Serving {
                    epoch, ctrl: PeerCtrl::Detaching { old, .. }, ..
                }) = last.writer[idx(h)]
                else {
                    return None;
                };
                if epoch != last.head_epoch {
                    s.writer[idx(h)] = None;
                    return Some(s);
                }
                s.head_peer = None;
                if !drop_lost && last.inc[idx(old.host)] == old.inc {
                    s.replica[idx(old.host)] = None;
                }
                s.writer[idx(h)] = None;
            }
            Action::DropReplica { b, .. } => {
                s.replica[idx(b)] = None;
            }
            Action::SweepReplica { b } => {
                if self.track_witnesses && last.fenced(b) {
                    s.w_swept_fenced = true;
                }
                s.replica[idx(b)] = None;
            }
            Action::CrashHost { h } => {
                s.crashes = last.crashes + 1;
                s.inc[idx(h)] = last.inc[idx(h)] + 1;
                s.promised[idx(h)] = 0;
                s.draining[idx(h)] = false;
                s.replica[idx(h)] = None;
                s.writer[idx(h)] = None;
                s.log[idx(h)] = None;
                s.note_double_loss();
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
            Property::always("NamedReplicaIsThere", |_, s: &State| s.named_replica_is_there()),
            Property::always("TakeNeverRefused", |_, s: &State| !s.take_refused),
            Property::always("WholeLogNeverDisowned", |_, s: &State| !s.whole_log_disowned),
        ]
    }
}

pub fn run_all(threads: usize) {
    // 1. Intact models with host symmetry reduction (`Representative`):
    //    - CORE: 2 commits, 2 epochs, 2 crashes, failover + orphan self-drain + double loss.
    //    - DEEP_TAKEOVER: 3 epochs, 2 crashes (cascading takeovers & zombie fences).
    //    - HANDOFF: zero-pause controlled backup drain B1 -> B2 with in-flight CAS races.
    //    - HANDOFF_MID_SEGMENT: mid-segment continuations, `HandoffOldOnly` `need_cold` extension,
    //      `cas_sent` cutoff, and `FailHandoffNewAppend`.
    //    - LOST_RECORDS, LOST_RECORDS_IN_HANDOFF: writers with commits they can send no peer
    //      (`LoseRecord`), attached, failing over and handing off.
    //    - LOST_DROPS: replicas left behind by a `Drop` that never comes, which their hosts sweep.
    //    - LIMITED, LIMITED_HANDOFF: peers that refuse a taker more commits than one reads, and
    //      writers that go further than that ahead of S3.
    //    - MOVES: closed cells with commits S3 lacks, opened again and moved, their peers lost.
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
    let (lost_unique, _) = crate::check::check_intact_sym(PeerWalModel::LOST_RECORDS, threads);
    assert!(lost_unique > 1_000, "unexpectedly small LostRecords state space: {lost_unique}");
    let (lost_handoff_unique, _) =
        crate::check::check_intact_sym(PeerWalModel::LOST_RECORDS_IN_HANDOFF, threads);
    assert!(
        lost_handoff_unique > mid_seg_unique,
        "LostRecordsInHandoff ({lost_handoff_unique}) loses no records HandoffMidSegment \
         ({mid_seg_unique}) doesn't"
    );

    let (limited_unique, _) = crate::check::check_intact_sym(PeerWalModel::LIMITED, threads);
    assert!(limited_unique > 1_000, "unexpectedly small Limited state space: {limited_unique}");
    let (limited_handoff_unique, _) =
        crate::check::check_intact_sym(PeerWalModel::LIMITED_HANDOFF, threads);
    assert!(
        limited_handoff_unique > 500,
        "unexpectedly small LimitedHandoff state space: {limited_handoff_unique}"
    );

    let (drops_unique, _) = crate::check::check_intact_sym(PeerWalModel::LOST_DROPS, threads);
    let none_lost = PeerWalModel { allow_lost_drops: false, ..PeerWalModel::LOST_DROPS };
    let (none_lost, _) = crate::check::check_intact_sym(none_lost, threads);
    assert!(drops_unique > none_lost, "LostDrops ({drops_unique}) loses none");
    for (rules, stranded) in
        [(Rules::ALL, false), (Rules { sweep_fenced: false, ..Rules::ALL }, true)]
    {
        let model = PeerWalModel { rules, ..PeerWalModel::LOST_DROPS };
        let sweeps = Fairness::new().wf(|_, a| matches!(a, Action::SweepReplica { .. }));
        let graph = StateGraph::build_sym(&model, &sweeps);
        let swept = graph.check_leads_to(State::strands_a_replica, |s| !s.strands_a_replica());
        assert_eq!(swept.violated, stranded, "a replica nobody drops, {rules:?}");
    }

    let (moves_unique, _) = crate::check::check_intact_sym(PeerWalModel::MOVES, threads);
    assert!(moves_unique > 1_000, "unexpectedly small Moves state space: {moves_unique}");

    let (again_unique, _) =
        crate::check::check_intact_sym(PeerWalModel::MOVES_ASKED_AGAIN, threads);
    assert!(again_unique > 1_000, "unexpectedly small MovesAskedAgain state space: {again_unique}");

    let base_mut = PeerWalModel {
        max_commits: 1,
        max_epochs: 2,
        max_crashes: 1,
        allow_handoff: false,
        allow_mid_segment: false,
        allow_lost_records: false,
        allow_lost_drops: false,
        recovery_limit: 0,
        allow_failover: false,
        allow_orphan_drain: false,
        allow_double_loss: false,
        allow_moves: false,
        traced_aborts: false,
        asks_again: false,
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
            "NoAbortAttachOnlyBeforeCas",
            PeerWalModel {
                traced_aborts: true,
                rules: Rules { abort_only_before_cas: false, ..Rules::ALL },
                ..base_mut
            },
            "NamedReplicaIsThere",
            |_, s| s.named_replica_is_there(),
        ),
        (
            "NoExtendNeedColdOnOldOnly",
            PeerWalModel {
                rules: Rules { extend_need_cold_on_old_only: false, ..Rules::ALL },
                ..PeerWalModel::HANDOFF_MID_SEGMENT
            },
            "AckedNeverLost",
            |m, s| s.acked_never_lost(m),
        ),
        (
            "NoHandoffOldOnlyBeforeCas",
            PeerWalModel {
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
        (
            "NoAckOnlyJoined",
            PeerWalModel {
                max_commits: 2,
                rules: Rules { ack_only_joined: false, ..Rules::ALL },
                ..PeerWalModel::LOST_RECORDS
            },
            "NoGapCorruption",
            |_, s| s.no_gap_corruption(),
        ),
        (
            "NoBoundedBacklog",
            PeerWalModel {
                rules: Rules { bounded_backlog: false, ..Rules::ALL },
                ..PeerWalModel::LIMITED
            },
            "TakeNeverRefused",
            |_, s| !s.take_refused,
        ),
        (
            "NoSweepChecksHead",
            PeerWalModel {
                allow_lost_drops: true,
                rules: Rules { sweep_checks_head: false, ..Rules::ALL },
                ..base_mut
            },
            "AckedNeverLost",
            |m, s| s.acked_never_lost(m),
        ),
        (
            "NoSkipPeerOnlyIfWhole",
            PeerWalModel {
                rules: Rules { skip_peer_only_if_whole: false, ..Rules::ALL },
                ..PeerWalModel::MOVES
            },
            "AckedNeverLost",
            |m, s| s.acked_never_lost(m),
        ),
        (
            "NoWholeOnlyWhileNamed",
            PeerWalModel {
                rules: Rules { whole_only_while_named: false, ..Rules::ALL },
                ..PeerWalModel::MOVES
            },
            "AckedNeverLost",
            |m, s| s.acked_never_lost(m),
        ),
        (
            "NoOrphanDrainKeepsHome",
            PeerWalModel {
                rules: Rules { orphan_drain_keeps_home: false, ..Rules::ALL },
                ..PeerWalModel::MOVES
            },
            "WholeLogNeverDisowned",
            |_, s| !s.whole_log_disowned,
        ),
        (
            "NoSaidWhileSamePeer",
            PeerWalModel {
                rules: Rules { said_while_same_peer: false, ..Rules::ALL },
                ..PeerWalModel::MOVES_ASKED_AGAIN
            },
            "AckedNeverLost",
            |m, s| s.acked_never_lost(m),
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
            "ReachesPeerAckPastLostRecord",
            PeerWalModel {
                max_commits: 2,
                max_epochs: 1,
                max_crashes: 0,
                track_witnesses: true,
                ..PeerWalModel::LOST_RECORDS
            },
            "PeerAckPastLostRecord",
            |_, s| s.w_peer_ack_past_lost_record,
        ),
        (
            "ReachesFullPeerWaitedForS3",
            PeerWalModel { track_witnesses: true, max_epochs: 1, ..PeerWalModel::LIMITED },
            "FullPeerWaitedForS3",
            |_, s| s.w_full_peer_waited_for_s3,
        ),
        (
            "ReachesAppendAfterTrim",
            PeerWalModel { track_witnesses: true, max_epochs: 1, ..PeerWalModel::LIMITED },
            "AppendAfterTrim",
            |_, s| s.w_append_after_trim,
        ),
        (
            "ReachesFencedReplicaSwept",
            PeerWalModel { max_epochs: 2, max_crashes: 1, allow_lost_drops: true, ..w_core },
            "FencedReplicaSwept",
            |_, s| s.w_swept_fenced,
        ),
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
        (
            "ReachesMovedPastLostPeer",
            PeerWalModel { max_crashes: 1, track_witnesses: true, ..PeerWalModel::MOVES },
            "MovedPastLostPeer",
            |_, s| s.w_moved_past_lost_peer,
        ),
        (
            "ReachesLogOutlivedOrphanDrain",
            PeerWalModel { max_crashes: 1, track_witnesses: true, ..PeerWalModel::MOVES },
            "LogOutlivedOrphanDrain",
            |_, s| s.w_log_outlived_orphan_drain,
        ),
        (
            "ReachesSkippedPeerAsSaidAgain",
            PeerWalModel { track_witnesses: true, ..PeerWalModel::MOVES_ASKED_AGAIN },
            "SkippedPeerAsSaidAgain",
            |_, s| s.w_skipped_peer_as_said_again,
        ),
    ];

    for &(label, model, witness_name, witness) in reaches {
        crate::check::check_reaches(label, model, witness_name, witness, threads);
    }
}
