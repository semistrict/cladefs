// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Explicit-state Stateright protocol model for clean-close `open_host` tracking
//! and challenger-writes (ping/pong) per-host leases in object storage.
//!
//! Models:
//! - Persistent cells whose `<C>head` records `open_host: Option<HostId>` (cleared on
//!   clean close after all durable commits upload, left set if a host crashes).
//! - Per-host challenger-writes leases (`hosts/<h>/ping` with monotonic `seq`, and
//!   `hosts/<h>/pong` with `seq` + the host's currently open `(cell, epoch)` set):
//!   zero steady-state PUTs when nobody is checking, strongly consistent GETs by the host.
//! - Online sweepers / challengers that snapshot `<C>head` (including ETag `head_ver`),
//!   skip cleanly closed cells with zero pings, challenge live hosts, reclaim crashed/timed-out
//!   cells by freezing the old epoch, skip ancestors of open cells, and never fence a live
//!   unpartitioned host or lose committed data.
//! - A sweeper's take of a cell, one request at a time: its claim of the head, which names the
//!   sweeper in `open_host`; its read of the newest state and copy of the checkpoint; its epoch's
//!   first state; the GET that counts it; the old checkpoint's deletion; and the clearing of
//!   `open_host`. It may die between any two, and answers no ping, so that another may overtake it.
//! - Takers with no lease (a `cladefs_wasm` client, a hand-over's target): their take names no
//!   `open_host`, so nothing tells whether they are gone, and no sweeper may take the cell.
//!
//! Covers intact configurations (`DEFAULT`, `ANCESTOR`, `CONCURRENT_CHALLENGERS`, `SWEEP_CRASH`),
//! rule-removal mutations (`No*`), reachability witnesses (`Reaches*`), and exact TLA+ `WF`
//! liveness checks (`EventuallyReclaimedAfterCrash`, `EventuallyResolvedWhenLive`,
//! `EventuallyFinishedAfterSweepCrash`).

use stateright::{Model, Property, Representative};

use crate::check::{check_intact_sym, check_mutation, check_reaches};
use crate::liveness::{Fairness, StateGraph};

pub const MAX_CELLS: usize = 2;
pub const MAX_HOSTS: usize = 2;
pub const MAX_CHALLENGERS: usize = 2;
pub const T_WAIT: u8 = 1;
/// Everything `open_host` may name: the hosts, then the challengers.
pub const MAX_LEASES: usize = MAX_HOSTS + MAX_CHALLENGERS;

/// What challenger `ch` signs its takes with in `open_host`: no host's, and nobody answers for it.
/// A run after one that died signs as it did, which only makes the two harder to tell apart.
#[inline]
const fn sweep_id(ch: usize) -> u8 {
    (MAX_HOSTS + ch) as u8
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum CellId {
    Parent = 0,
    Child = 1,
}

impl CellId {
    #[inline]
    pub const fn idx(self) -> usize {
        self as usize
    }

    #[inline]
    pub const fn from_idx(i: usize) -> Self {
        match i {
            0 => Self::Parent,
            _ => Self::Child,
        }
    }

    #[inline]
    pub const fn parent(self) -> Option<Self> {
        match self {
            Self::Parent => None,
            Self::Child => Some(Self::Parent),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum Format {
    Old,
    New,
}

/// The protocol rules verified by `No*` rule-removal mutations.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Rules {
    /// Register `(cell, next_epoch)` in host memory *before* sending the `head::take` CAS,
    /// so an in-flight CAS already committed in object storage is never reported as closed in `pong`.
    pub register_before_take: bool,
    /// Keep a closing cell reported as open in `pong` until all durable commits are uploaded.
    pub keep_open_until_uploaded: bool,
    /// Clean-close CAS clearing `open_host = None` checks that `<C>head` still matches `(epoch, host)`.
    pub close_cas_checks_owner: bool,
    /// Challenger snapshots `<C>head` (capturing `epoch`, `head_ver`, `open_host`) *before* bumping
    /// `hosts/<h>/ping.seq`, and only trusts `pong` with `pong.seq >= my_seq`.
    pub snapshot_head_before_challenge: bool,
    /// Challenger's head write uses conditional CAS on the exact `head_ver` read at snapshot time.
    pub cas_head_on_snapshot_ver: bool,
    /// When reclaiming a cell whose `open_host` timed out (crashed or partitioned host), challenger
    /// bumps `epoch` and writes an `EpochState` freezing the previous epoch so a late upload from a
    /// healed partitioned host cannot land in the active segment range.
    pub freeze_epoch_on_timeout: bool,
    /// Challenger skips ancestors (`Parent`) of cells observed open (`Child`).
    pub skip_ancestors_of_open: bool,
    /// Writer's `states::count` verifies `<C>head` still carries `epoch == handle.epoch` AND
    /// `open_host == Some(h)`, fencing a partitioned host immediately on reconnect.
    pub check_open_host_on_count: bool,
    /// A challenger's claim names the challenger in `open_host` until its take is over, so that a
    /// later one finds who left the cell mid-take.
    pub sign_sweep_claim: bool,
    /// The challenger clears that only once its epoch's first state is written and counted.
    pub clear_after_state: bool,
    /// The clearing is conditional on the head being as the claim left it.
    pub clear_cas_on_claim: bool,
    /// A cell mid-take is skipped unless its `open_host` timed out: of one that names none, nobody
    /// can tell whether its taker is gone.
    pub skip_unfinished_take: bool,
    /// The challenger deletes the checkpoint it copied only once its state counted.
    pub count_before_delete: bool,
}

impl Rules {
    pub const ALL: Self = Self {
        register_before_take: true,
        keep_open_until_uploaded: true,
        close_cas_checks_owner: true,
        snapshot_head_before_challenge: true,
        cas_head_on_snapshot_ver: true,
        freeze_epoch_on_timeout: true,
        skip_ancestors_of_open: true,
        check_open_host_on_count: true,
        sign_sweep_claim: true,
        clear_after_state: true,
        clear_cas_on_claim: true,
        skip_unfinished_take: true,
        count_before_delete: true,
    };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct HostLeaseModel {
    pub num_cells: usize,
    pub num_hosts: usize,
    pub num_challengers: usize,
    pub max_epoch: u8,
    pub max_time: u8,
    pub max_pings: u8,
    pub allow_crash: bool,
    pub allow_partition: bool,
    pub allow_transient_close_fail: bool,
    /// Require at least one host to have already opened a cell before `ChallengerScan` in compact
    /// configs (false in full configs).
    pub allow_challenger_reset: bool,
    /// How many times a host opens again a cell it closed, in the same epoch.
    pub max_reopens: u8,
    /// How many challengers die with a take of theirs unfinished, a new run in the place of each.
    pub max_sweep_crashes: u8,
    /// Whether a taker with no lease takes cell 0 once.
    pub unleased_taker: bool,
    pub rules: Rules,
}

impl HostLeaseModel {
    /// Core single-cell, two-host, single-challenger exhaustive configuration covering
    /// in-flight takes, commits, uploads, clean close, transient close failure, crash,
    /// partition/heal, and lease timeout reclaim.
    pub const DEFAULT: Self = Self {
        num_cells: 1,
        num_hosts: 2,
        num_challengers: 1,
        max_epoch: 3,
        max_time: 2,
        max_pings: 2,
        allow_crash: true,
        allow_partition: true,
        allow_transient_close_fail: true,
        allow_challenger_reset: false,
        max_reopens: 1,
        max_sweep_crashes: 0,
        unleased_taker: false,
        rules: Rules::ALL,
    };

    /// Two-cell (Parent + Child fork) configuration verifying ancestor protection when Child
    /// is open on a live host.
    pub const ANCESTOR: Self = Self {
        num_cells: 2,
        num_hosts: 1,
        num_challengers: 1,
        max_epoch: 2,
        max_time: 1,
        max_pings: 2,
        allow_crash: true,
        allow_partition: false,
        allow_transient_close_fail: true,
        allow_challenger_reset: false,
        max_reopens: 0,
        max_sweep_crashes: 0,
        unleased_taker: false,
        rules: Rules::ALL,
    };

    /// Two concurrent challengers sharing one host's `ping`/`pong` keys without clobbering
    /// each other's checks.
    pub const CONCURRENT_CHALLENGERS: Self = Self {
        num_cells: 2,
        num_hosts: 1,
        num_challengers: 2,
        max_epoch: 2,
        max_time: 1,
        max_pings: 2,
        allow_crash: true,
        allow_partition: false,
        allow_transient_close_fail: true,
        allow_challenger_reset: false,
        max_reopens: 0,
        max_sweep_crashes: 0,
        unleased_taker: false,
        rules: Rules::ALL,
    };

    /// Two challengers, one of which may die with a take unfinished, one host, and a taker with no
    /// lease.
    pub const SWEEP_CRASH: Self = Self {
        num_cells: 1,
        num_hosts: 1,
        num_challengers: 2,
        max_epoch: 3,
        max_time: 2,
        max_pings: 2,
        allow_crash: false,
        allow_partition: false,
        allow_transient_close_fail: false,
        allow_challenger_reset: false,
        max_reopens: 1,
        max_sweep_crashes: 1,
        unleased_taker: true,
        rules: Rules::ALL,
    };

    /// Compact liveness configuration for what a dead challenger left
    /// (`EventuallyFinishedAfterSweepCrash`).
    pub const LIVENESS_SWEEP_CRASH: Self = Self {
        num_challengers: 1,
        max_epoch: 2,
        max_reopens: 0,
        allow_challenger_reset: true,
        ..Self::SWEEP_CRASH
    };

    /// Compact liveness configuration for crash-reclaim (`EventuallyReclaimedAfterCrash`).
    pub const LIVENESS_CRASH: Self = Self {
        num_cells: 1,
        num_hosts: 1,
        num_challengers: 1,
        max_epoch: 2,
        max_time: 2,
        max_pings: 2,
        allow_crash: true,
        allow_partition: false,
        allow_transient_close_fail: false,
        allow_challenger_reset: true,
        max_reopens: 0,
        max_sweep_crashes: 0,
        unleased_taker: false,
        rules: Rules::ALL,
    };

    /// Compact liveness configuration for live-host ping resolution (`EventuallyResolvedWhenLive`).
    pub const LIVENESS_LIVE: Self = Self {
        num_cells: 1,
        num_hosts: 1,
        num_challengers: 1,
        max_epoch: 2,
        max_time: 1,
        max_pings: 2,
        allow_crash: false,
        allow_partition: false,
        allow_transient_close_fail: true,
        allow_challenger_reset: false,
        max_reopens: 0,
        max_sweep_crashes: 0,
        unleased_taker: false,
        rules: Rules::ALL,
    };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct BucketCell {
    pub format: Format,
    pub seg_format: Format,
    pub epoch: u8,
    pub open_host: Option<u8>,
    pub head_ver: u8,
    /// The epoch of the newest `EpochState`: those before it are frozen, and ignored by future
    /// readers. Below `epoch`, a take is mid-way ([`BucketCell::mid_take`]).
    pub frozen_epoch: u8,
    /// The epoch of the checkpoint the newest `EpochState` names. That of epoch 1 is of the old
    /// format: a sweep takes the cell to copy it, whoever has it open without an `open_host`.
    pub named_checkpoint: u8,
    /// The checkpoints in the bucket, by their epochs (`epoch_bit`).
    pub checkpoints: u8,
    /// The host whose clean close wrote the head last: it may open the cell again in the same epoch.
    pub closed_by: Option<u8>,
    /// Whether an `Old`-format segment exists in the active (unfrozen) range of this cell.
    pub active_old_seg: bool,
    /// True once a challenger reclaimed this cell after lease timeout (or confirmed closed).
    pub reclaimed: bool,
}

impl BucketCell {
    pub const INIT: Self = Self {
        format: Format::Old,
        seg_format: Format::Old,
        epoch: 1,
        open_host: None,
        head_ver: 1,
        frozen_epoch: 1,
        named_checkpoint: 1,
        checkpoints: epoch_bit(1),
        closed_by: None,
        active_old_seg: true,
        reclaimed: false,
    };

    /// Whether a take is mid-way: its epoch has no state yet.
    pub fn mid_take(&self) -> bool {
        self.frozen_epoch < self.epoch
    }

    /// Writes the first state of `epoch`, naming the checkpoint of `checkpoint`. One of an epoch
    /// before the newest state's is read by nobody.
    fn write_state(&mut self, epoch: u8, checkpoint: u8) {
        if epoch > self.frozen_epoch {
            self.frozen_epoch = epoch;
            self.named_checkpoint = checkpoint;
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct HostLeaseObjects {
    pub ping_seq: u8,
    pub ping_time: u8,
    pub pong_seq: u8,
    /// Per cell, bitmask of epochs `(1 << (epoch - 1))` reported open in `pong`.
    pub pong_open_epochs: [u8; MAX_CELLS],
}

impl HostLeaseObjects {
    pub const INIT: Self =
        Self { ping_seq: 0, ping_time: 0, pong_seq: 0, pong_open_epochs: [0; MAX_CELLS] };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum HostCellPc {
    Idle,
    /// `head::take` in flight: `landed == true` means S3 already committed `<C>head` before
    /// the HTTP reply returned to the host.
    Taking {
        expected_ver: u8,
        next_epoch: u8,
        writes_old: bool,
        registered: bool,
        landed: bool,
    },
    Open {
        epoch: u8,
        writes_old: bool,
        dirty: bool,
        /// Set when a challenger legitimately timed out this host while it was partitioned.
        missed_lease: bool,
    },
    Closing {
        epoch: u8,
        writes_old: bool,
        dirty: bool,
        reported_open: bool,
        missed_lease: bool,
    },
    Fenced,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct HostState {
    pub alive: bool,
    pub partitioned: bool,
    pub cells: [HostCellPc; MAX_CELLS],
    pub last_acked_seq: u8,
}

impl HostState {
    pub const INIT: Self = Self {
        alive: true,
        partitioned: false,
        cells: [HostCellPc::Idle; MAX_CELLS],
        last_acked_seq: 0,
    };

    /// Epochs of `cell` that this host reports as open in `pong`.
    pub fn reported_open_mask(&self, cell: usize) -> u8 {
        match self.cells[cell] {
            HostCellPc::Idle | HostCellPc::Fenced => 0,
            HostCellPc::Taking { next_epoch, registered, .. } => {
                if registered {
                    epoch_bit(next_epoch)
                } else {
                    0
                }
            }
            HostCellPc::Open { epoch, .. } => epoch_bit(epoch),
            HostCellPc::Closing { epoch, reported_open, .. } => {
                if reported_open {
                    epoch_bit(epoch)
                } else {
                    0
                }
            }
        }
    }

    /// Whether this host genuinely holds `cell` active at `epoch` (taking-landed, open, or
    /// closing with un-uploaded dirty commits) without having missed a lease while partitioned.
    pub fn holds_healthy_active_at(&self, cell: usize, epoch: u8) -> bool {
        match self.cells[cell] {
            HostCellPc::Taking { next_epoch, landed: true, .. } => next_epoch == epoch,
            HostCellPc::Open { epoch: e, missed_lease: false, .. } => e == epoch,
            HostCellPc::Closing { epoch: e, dirty: true, missed_lease: false, .. } => e == epoch,
            HostCellPc::Idle
            | HostCellPc::Taking { landed: false, .. }
            | HostCellPc::Open { missed_lease: true, .. }
            | HostCellPc::Closing { dirty: false, .. }
            | HostCellPc::Closing { missed_lease: true, .. }
            | HostCellPc::Fenced => false,
        }
    }

    pub fn has_healthy_dirty_at(&self, cell: usize, epoch: u8) -> bool {
        matches!(
            self.cells[cell],
            HostCellPc::Open { epoch: e, dirty: true, missed_lease: false, .. }
                | HostCellPc::Closing { epoch: e, dirty: true, missed_lease: false, .. }
                if e == epoch
        )
    }

    pub fn holds_any_healthy_open(&self, cell: usize) -> bool {
        matches!(
            self.cells[cell],
            HostCellPc::Taking { landed: true, .. }
                | HostCellPc::Open { missed_lease: false, .. }
                | HostCellPc::Closing { dirty: true, missed_lease: false, .. }
        )
    }

    pub fn mark_missed_lease(&mut self, cell: usize) {
        match &mut self.cells[cell] {
            HostCellPc::Open { missed_lease, .. } | HostCellPc::Closing { missed_lease, .. } => {
                *missed_lease = true
            }
            _ => {}
        }
    }
}

#[inline]
const fn epoch_bit(epoch: u8) -> u8 {
    if epoch == 0 || epoch > 8 { 0 } else { 1u8 << (epoch - 1) }
}

/// Resolution of a cell during a challenger's pass.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CellDisposition {
    /// Cleanly closed (`open_host == None`) or already `New`.
    Closed,
    /// `open_host == Some(h)`, not yet checked.
    NeedsCheck(u8),
    /// Host answered `pong` confirming the cell is open -> skip.
    SkipOpen,
    /// Ancestor of a cell marked `SkipOpen` -> skip.
    SkipAncestor,
    /// Live host answered `pong` confirming the cell is NOT open -> safe to clear & convert.
    ConfirmedClosed,
    /// Host did not answer `pong` within `T_WAIT` -> crashed/partitioned, must freeze epoch.
    TimedOut,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum ChallengerPc {
    Idle,
    /// Only used when `!rules.snapshot_head_before_challenge`: challenger reads `pong` before
    /// snapshotting `<C>head`.
    PreReadPong {
        host: u8,
        pong_open_epochs: [u8; MAX_CELLS],
    },
    /// Snapshotted heads; still has hosts to challenge or ready to convert.
    Scanned,
    /// Waiting on `hosts/<host>/pong` with `pong_seq >= my_seq`, or `clock >= sent_at + T_WAIT`.
    Pinging {
        host: u8,
        my_seq: u8,
        sent_at: u8,
    },
    /// Converting non-skipped cells one by one.
    Converting {
        next_cell: u8,
    },
    /// Its take of `cell` under way, its claim's head written at `ver`.
    Taking {
        cell: u8,
        epoch: u8,
        ver: u8,
        step: TakeStep,
        /// Whether it took the cell over from a challenger that died.
        recovers: bool,
    },
    Done,
}

/// What a challenger's take does next.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum TakeStep {
    /// Read the newest state, and copy the checkpoint it names to one of its own epoch.
    Freeze,
    /// Write its epoch's first state, which names that copy of the checkpoint of `old`.
    State { old: u8 },
    /// Find by a GET of the head that the cell is its own still.
    Count { old: u8 },
    /// Delete the checkpoint of `old`. Who else may read it, forks and versions, is
    /// `spec_models::bucket`'s.
    Delete { old: u8 },
    /// Clear `open_host`.
    Clear,
}

/// The taker with no lease.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Unleased {
    Idle,
    /// Its claim landed, its epoch's first state not yet.
    Taking {
        epoch: u8,
        /// The checkpoint named by the newest state as it read that, which its own will name.
        checkpoint: Option<u8>,
    },
    Open {
        epoch: u8,
    },
    Fenced,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct ChallengerState {
    pub pc: ChallengerPc,
    pub snap_ver: [u8; MAX_CELLS],
    pub snap_epoch: [u8; MAX_CELLS],
    pub snap_format: [Format; MAX_CELLS],
    /// Whether the newest state named a checkpoint of the old format, read once the pings were over.
    pub snap_old_checkpoint: [bool; MAX_CELLS],
    pub disposition: [CellDisposition; MAX_CELLS],
    /// Whether `Child` was already genuinely open on a live unpartitioned host at scan time.
    pub child_was_open_at_scan: bool,
    /// It skipped no cell, and lost none to another: its run would say that the bucket is done.
    pub clean: bool,
}

impl ChallengerState {
    pub const INIT: Self = Self {
        pc: ChallengerPc::Idle,
        snap_ver: [0; MAX_CELLS],
        snap_epoch: [0; MAX_CELLS],
        snap_format: [Format::Old; MAX_CELLS],
        snap_old_checkpoint: [true; MAX_CELLS],
        disposition: [CellDisposition::Closed; MAX_CELLS],
        child_was_open_at_scan: false,
        clean: true,
    };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct State {
    pub cells: [BucketCell; MAX_CELLS],
    pub leases: [HostLeaseObjects; MAX_LEASES],
    pub hosts: [HostState; MAX_HOSTS],
    pub challengers: [ChallengerState; MAX_CHALLENGERS],
    pub clock: u8,
    pub unleased: Unleased,
    pub reopens: u8,
    pub sweep_crashes: u8,

    // Safety violation latches
    pub fenced_live_unpartitioned: bool,
    pub lost_committed_data: bool,
    pub converted_ancestor_of_live_open: bool,
    pub counted_after_reclaim: bool,
    pub fenced_unleased: bool,
    pub done_beside_a_take: bool,

    // Reachability witnesses
    pub pings_sent: u8,
    pub reached_clean_close_zero_pings: bool,
    pub reached_live_ping_skipped_open: bool,
    pub reached_live_ping_confirmed_closed: bool,
    pub reached_crash_timeout_reclaim: bool,
    pub reached_partition_healed_fenced: bool,
    pub reached_concurrent_challengers: bool,
    pub reached_raced_open_skipped: bool,
    pub reached_sweep_overtaken: bool,
    pub reached_sweep_take_finished: bool,
    pub reached_unleased_take_skipped: bool,
    pub reached_open_before_clear: bool,
}

/// Projects away reachability-only witnesses and canonicalizes identical challenger ordering
/// for symmetry-reduced safety model checking (`check_intact_sym`), matching TLC `VIEW`/`SYMMETRY`.
impl Representative for State {
    fn representative(&self) -> Self {
        let mut r = *self;
        r.pings_sent = 0;
        r.reached_clean_close_zero_pings = false;
        r.reached_live_ping_skipped_open = false;
        r.reached_live_ping_confirmed_closed = false;
        r.reached_crash_timeout_reclaim = false;
        r.reached_partition_healed_fenced = false;
        r.reached_concurrent_challengers = false;
        r.reached_raced_open_skipped = false;
        r.reached_sweep_overtaken = false;
        r.reached_sweep_take_finished = false;
        r.reached_unleased_take_skipped = false;
        r.reached_open_before_clear = false;
        r
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Action {
    // Host lifecycle & cell operations
    HostStartTake { host: u8, cell: u8 },
    HostStartReopen { host: u8, cell: u8 },
    HostTakeLand { host: u8, cell: u8 },
    HostTakeComplete { host: u8, cell: u8 },
    HostCommit { host: u8, cell: u8 },
    HostUpload { host: u8, cell: u8 },
    HostBeginClose { host: u8, cell: u8 },
    HostFinishClose { host: u8, cell: u8 },
    HostCloseTransientFail { host: u8, cell: u8 },
    HostPollLease { host: u8 },
    HostCrash { host: u8 },
    HostPartition { host: u8 },
    HostHeal { host: u8 },

    // Challenger / sweeper operations
    ChallengerPreReadPong { ch: u8, host: u8 },
    ChallengerScan { ch: u8 },
    ChallengerSendPing { ch: u8, host: u8 },
    ChallengerObservePong { ch: u8 },
    ChallengerObserveTimeout { ch: u8 },
    ChallengerBeginConvert { ch: u8 },
    ChallengerConvertStep { ch: u8 },
    ChallengerTakeStep { ch: u8 },
    ChallengerCrash { ch: u8 },
    ChallengerReset { ch: u8 },

    // The taker with no lease
    UnleasedTake,
    UnleasedFreeze,
    UnleasedOpen,

    // Bucket clock
    Tick,
}

impl State {
    pub fn no_fence_live_open(&self) -> bool {
        !self.fenced_live_unpartitioned
    }

    pub fn no_lost_committed_data(&self) -> bool {
        !self.lost_committed_data
    }

    pub fn no_convert_ancestor_of_live_open(&self) -> bool {
        !self.converted_ancestor_of_live_open
    }

    pub fn no_count_after_reclaim(&self) -> bool {
        !self.counted_after_reclaim
    }

    /// No sweep takes a cell from a taker with no lease before that taker's first state. After it, the
    /// cell reads as closed, and one whose checkpoint is of the old format is taken: the taker is
    /// fenced, and opens it again (docs/operating.md).
    pub fn no_fence_unleased(&self) -> bool {
        !self.fenced_unleased
    }

    /// A challenger that would say the bucket is done leaves no other's take unfinished in it, as far as
    /// this goes: its run ends with its last cell, where the real one writes `metadata.json` after,
    /// and no host crashes beside two challengers here. One that does, in a cell already converted,
    /// another sweep may take and die, just as the first writes that (docs/operating.md).
    pub fn no_done_beside_a_take(&self) -> bool {
        !self.done_beside_a_take
    }

    /// The checkpoint that a cell's newest state names is in the bucket.
    pub fn named_checkpoint_exists(&self, num_cells: usize) -> bool {
        (self.cells.iter().take(num_cells))
            .all(|cell| cell.checkpoints & epoch_bit(cell.named_checkpoint) != 0)
    }

    /// Cell 0 as a dead challenger left it: nobody's take of it is under way, and it is mid-take, or
    /// names a challenger still.
    pub fn left_by_a_dead_sweep(&self) -> bool {
        let cell = &self.cells[0];
        let taken = self.challengers.iter().any(|ch| {
            matches!(ch.pc, ChallengerPc::Taking { cell: 0, epoch, .. } if epoch == cell.epoch)
        });
        let signed = cell.open_host.is_some_and(|by| by as usize >= MAX_HOSTS);
        let hosts = cell.open_host.is_some() && !signed;
        let unleased =
            matches!(self.unleased, Unleased::Taking { epoch, .. } if epoch == cell.epoch);
        self.sweep_crashes > 0 && !taken && !hosts && !unleased && (cell.mid_take() || signed)
    }

    /// Once a cell is converted (`format == New && seg_format == New`), no `Old`-format segment
    /// may exist in its active (unfrozen) range.
    pub fn no_stale_format_in_active_range(&self, num_cells: usize) -> bool {
        (0..num_cells).all(|c| {
            let cell = &self.cells[c];
            !(cell.format == Format::New && cell.seg_format == Format::New && cell.active_old_seg)
        })
    }

    /// If `<C>head.open_host` is `None`, no live unpartitioned host may currently hold `cell`
    /// open at `<C>head.epoch` (unless `close_cas_checks_owner` was broken and cleared it!).
    pub fn live_open_marked_in_head(&self, num_cells: usize, num_hosts: usize) -> bool {
        for c in 0..num_cells {
            let cell = &self.cells[c];
            if cell.open_host.is_none() {
                for h in 0..num_hosts {
                    let host = &self.hosts[h];
                    if host.alive
                        && !host.partitioned
                        && host.holds_healthy_active_at(c, cell.epoch)
                    {
                        return false;
                    }
                }
            }
        }
        true
    }
}

impl HostLeaseModel {
    fn next_host_to_ping(&self, ch: &ChallengerState) -> Option<u8> {
        for c in 0..self.num_cells {
            if let CellDisposition::NeedsCheck(h) = ch.disposition[c] {
                return Some(h);
            }
        }
        None
    }

    /// Has challenger `ci` go on from cell `cell` to the next; after the last, its run is over.
    fn next_cell(&self, s: &mut State, ci: usize, cell: u8) {
        let next = cell + 1;
        if (next as usize) < self.num_cells {
            s.challengers[ci].pc = ChallengerPc::Converting { next_cell: next };
            return;
        }
        s.challengers[ci].pc = ChallengerPc::Done;
        let signed = |cell: &BucketCell| cell.open_host.is_some_and(|by| by as usize >= MAX_HOSTS);
        if s.challengers[ci].clean && s.cells[..self.num_cells].iter().any(signed) {
            s.done_beside_a_take = true;
        }
    }

    /// Challenger `ci` clears `open_host` of cell `c`, if the head is as its claim left it, at `ver`.
    fn clear(&self, s: &mut State, ci: usize, c: usize, ver: u8) {
        if !self.rules.clear_cas_on_claim || s.cells[c].head_ver == ver {
            s.cells[c].open_host = None;
            s.cells[c].head_ver = s.cells[c].head_ver.saturating_add(1);
        } else {
            s.challengers[ci].clean = false;
        }
    }

    fn apply_ancestor_skips(&self, ch: &mut ChallengerState) {
        if !self.rules.skip_ancestors_of_open {
            return;
        }
        for c in 0..self.num_cells {
            if ch.disposition[c] == CellDisposition::SkipOpen
                && let Some(parent) = CellId::from_idx(c).parent()
            {
                let p = parent.idx();
                if p < self.num_cells && ch.disposition[p] != CellDisposition::SkipOpen {
                    ch.disposition[p] = CellDisposition::SkipAncestor;
                }
            }
        }
    }
}

impl Model for HostLeaseModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<State> {
        vec![State {
            cells: [BucketCell::INIT; MAX_CELLS],
            leases: [HostLeaseObjects::INIT; MAX_LEASES],
            hosts: [HostState::INIT; MAX_HOSTS],
            challengers: [ChallengerState::INIT; MAX_CHALLENGERS],
            clock: 0,
            unleased: Unleased::Idle,
            reopens: 0,
            sweep_crashes: 0,
            fenced_live_unpartitioned: false,
            lost_committed_data: false,
            converted_ancestor_of_live_open: false,
            counted_after_reclaim: false,
            fenced_unleased: false,
            done_beside_a_take: false,
            pings_sent: 0,
            reached_clean_close_zero_pings: false,
            reached_live_ping_skipped_open: false,
            reached_live_ping_confirmed_closed: false,
            reached_crash_timeout_reclaim: false,
            reached_partition_healed_fenced: false,
            reached_concurrent_challengers: false,
            reached_raced_open_skipped: false,
            reached_sweep_overtaken: false,
            reached_sweep_take_finished: false,
            reached_unleased_take_skipped: false,
            reached_open_before_clear: false,
        }]
    }

    fn actions(&self, s: &State, actions: &mut Vec<Action>) {
        // Host actions
        for h in 0..self.num_hosts {
            let host = &s.hosts[h];
            if !host.alive {
                continue;
            }
            let h_u8 = h as u8;
            if self.allow_crash {
                // Only crash if the host holds at least one cell (avoids useless dead-idle states).
                let has_work = (0..self.num_cells).any(|c| {
                    matches!(
                        host.cells[c],
                        HostCellPc::Open { .. }
                            | HostCellPc::Closing { .. }
                            | HostCellPc::Taking { landed: true, .. }
                    )
                });
                if has_work {
                    actions.push(Action::HostCrash { host: h_u8 });
                }
            }
            if self.allow_partition {
                if !host.partitioned {
                    let has_open = (0..self.num_cells)
                        .any(|c| matches!(host.cells[c], HostCellPc::Open { .. }));
                    if has_open {
                        actions.push(Action::HostPartition { host: h_u8 });
                    }
                } else {
                    actions.push(Action::HostHeal { host: h_u8 });
                }
            }
            // Background lease poller (runs when alive and unpartitioned, only if ping > last_acked).
            if !host.partitioned && s.leases[h].ping_seq > host.last_acked_seq {
                actions.push(Action::HostPollLease { host: h_u8 });
            }

            for c in 0..self.num_cells {
                let c_u8 = c as u8;
                let cell = &s.cells[c];
                match host.cells[c] {
                    HostCellPc::Idle => {
                        if !host.partitioned && cell.epoch < self.max_epoch {
                            actions.push(Action::HostStartTake { host: h_u8, cell: c_u8 });
                        }
                        if !host.partitioned
                            && cell.closed_by == Some(h_u8)
                            && s.reopens < self.max_reopens
                        {
                            actions.push(Action::HostStartReopen { host: h_u8, cell: c_u8 });
                        }
                    }
                    HostCellPc::Taking { landed: false, .. } => {
                        if !host.partitioned {
                            actions.push(Action::HostTakeLand { host: h_u8, cell: c_u8 });
                        }
                    }
                    HostCellPc::Taking { landed: true, .. } => {
                        actions.push(Action::HostTakeComplete { host: h_u8, cell: c_u8 });
                    }
                    HostCellPc::Open { dirty, .. } => {
                        if !dirty {
                            actions.push(Action::HostCommit { host: h_u8, cell: c_u8 });
                            actions.push(Action::HostBeginClose { host: h_u8, cell: c_u8 });
                        } else {
                            if !host.partitioned {
                                actions.push(Action::HostUpload { host: h_u8, cell: c_u8 });
                            }
                            // A host can also initiate close while dirty (drains uploads before finishing).
                            actions.push(Action::HostBeginClose { host: h_u8, cell: c_u8 });
                        }
                    }
                    HostCellPc::Closing { dirty: true, .. } => {
                        if !host.partitioned {
                            actions.push(Action::HostUpload { host: h_u8, cell: c_u8 });
                        }
                    }
                    HostCellPc::Closing { dirty: false, .. } => {
                        if !host.partitioned {
                            actions.push(Action::HostFinishClose { host: h_u8, cell: c_u8 });
                            if self.allow_transient_close_fail {
                                actions.push(Action::HostCloseTransientFail {
                                    host: h_u8,
                                    cell: c_u8,
                                });
                            }
                        }
                    }
                    HostCellPc::Fenced => {}
                }
            }
        }

        // Challenger actions
        for ch_idx in 0..self.num_challengers {
            let ch = &s.challengers[ch_idx];
            let ch_u8 = ch_idx as u8;
            match ch.pc {
                ChallengerPc::Idle => {
                    actions.push(Action::ChallengerScan { ch: ch_u8 });
                    if !self.rules.snapshot_head_before_challenge {
                        for h in 0..self.num_hosts {
                            actions
                                .push(Action::ChallengerPreReadPong { ch: ch_u8, host: h as u8 });
                        }
                    }
                }
                ChallengerPc::PreReadPong { .. } => {
                    actions.push(Action::ChallengerScan { ch: ch_u8 });
                }
                ChallengerPc::Scanned => {
                    if let Some(host) = self.next_host_to_ping(ch) {
                        if s.leases[host as usize].ping_seq < self.max_pings {
                            actions.push(Action::ChallengerSendPing { ch: ch_u8, host });
                        }
                    } else {
                        actions.push(Action::ChallengerBeginConvert { ch: ch_u8 });
                    }
                }
                ChallengerPc::Pinging { host, my_seq, sent_at } => {
                    let lease = &s.leases[host as usize];
                    if lease.pong_seq >= my_seq {
                        actions.push(Action::ChallengerObservePong { ch: ch_u8 });
                    } else if s.clock >= sent_at.saturating_add(T_WAIT) {
                        actions.push(Action::ChallengerObserveTimeout { ch: ch_u8 });
                    }
                }
                ChallengerPc::Converting { .. } => {
                    actions.push(Action::ChallengerConvertStep { ch: ch_u8 });
                }
                ChallengerPc::Taking { .. } => {
                    actions.push(Action::ChallengerTakeStep { ch: ch_u8 });
                    if s.sweep_crashes < self.max_sweep_crashes {
                        actions.push(Action::ChallengerCrash { ch: ch_u8 });
                    }
                }
                ChallengerPc::Done => {
                    if self.allow_challenger_reset {
                        let any_work = (0..self.num_cells).any(|c| {
                            s.cells[c].format == Format::Old
                                || s.cells[c].active_old_seg
                                || s.cells[c].open_host.is_some()
                                || s.cells[c].named_checkpoint == 1
                                || s.cells[c].mid_take()
                        });
                        if any_work {
                            actions.push(Action::ChallengerReset { ch: ch_u8 });
                        }
                    }
                }
            }
        }

        match s.unleased {
            Unleased::Idle if self.unleased_taker => actions.push(Action::UnleasedTake),
            Unleased::Taking { checkpoint: None, .. } => actions.push(Action::UnleasedFreeze),
            Unleased::Taking { .. } => actions.push(Action::UnleasedOpen),
            Unleased::Idle | Unleased::Open { .. } | Unleased::Fenced => {}
        }

        // Bucket clock tick: only when some challenger is waiting on a ping timeout AND no
        // alive, unpartitioned host has an unanswered ping (models `T_poll < T_wait`: healthy
        // unpartitioned hosts respond before timeout; stalls/partitions are modeled explicitly
        // by `HostPartition`).
        if s.clock < self.max_time {
            let waiting = (0..self.num_challengers).any(|i| {
                matches!(s.challengers[i].pc, ChallengerPc::Pinging { host, my_seq, .. }
                    if s.leases[host as usize].pong_seq < my_seq)
            });
            let healthy_host_pending = (0..self.num_hosts).any(|h| {
                s.hosts[h].alive
                    && !s.hosts[h].partitioned
                    && s.leases[h].ping_seq > s.hosts[h].last_acked_seq
            });
            if waiting && !healthy_host_pending {
                actions.push(Action::Tick);
            }
        }
    }

    fn next_state(&self, last: &State, action: Action) -> Option<State> {
        let mut s = *last;
        match action {
            Action::HostStartTake { host, cell } => {
                let (h, c) = (host as usize, cell as usize);
                let bcell = &s.cells[c];
                let next_epoch = bcell.epoch + 1;
                s.hosts[h].cells[c] = HostCellPc::Taking {
                    expected_ver: bcell.head_ver,
                    next_epoch,
                    writes_old: bcell.format == Format::Old,
                    registered: self.rules.register_before_take,
                    landed: false,
                };
            }

            // `head::set_open_host`: the epoch it has, its conditional write on what its close left.
            Action::HostStartReopen { host, cell } => {
                let (h, c) = (host as usize, cell as usize);
                let bcell = &s.cells[c];
                s.hosts[h].cells[c] = HostCellPc::Taking {
                    expected_ver: bcell.head_ver,
                    next_epoch: bcell.epoch,
                    writes_old: bcell.format == Format::Old,
                    registered: self.rules.register_before_take,
                    landed: false,
                };
                s.reopens += 1;
            }

            Action::HostTakeLand { host, cell } => {
                let (h, c) = (host as usize, cell as usize);
                let HostCellPc::Taking {
                    expected_ver,
                    next_epoch,
                    writes_old,
                    registered,
                    landed: false,
                } = s.hosts[h].cells[c]
                else {
                    return None;
                };
                if s.cells[c].head_ver == expected_ver {
                    if s.cells[c].open_host.is_some_and(|by| by as usize >= MAX_HOSTS)
                        && !s.cells[c].mid_take()
                    {
                        s.reached_open_before_clear = true;
                    }
                    s.cells[c].closed_by = None;
                    // CAS succeeds in S3; reply not yet back at host.
                    s.cells[c].epoch = next_epoch;
                    s.cells[c].open_host = Some(host);
                    s.cells[c].head_ver = s.cells[c].head_ver.saturating_add(1);
                    s.cells[c].reclaimed = false;
                    s.hosts[h].cells[c] = HostCellPc::Taking {
                        expected_ver,
                        next_epoch,
                        writes_old,
                        registered,
                        landed: true,
                    };
                } else {
                    // CAS raced with another take or challenger conversion: abort take cleanly.
                    s.hosts[h].cells[c] = HostCellPc::Idle;
                }
            }

            Action::HostTakeComplete { host, cell } => {
                let (h, c) = (host as usize, cell as usize);
                let HostCellPc::Taking { next_epoch, writes_old, landed: true, .. } =
                    s.hosts[h].cells[c]
                else {
                    return None;
                };
                s.hosts[h].cells[c] = HostCellPc::Open {
                    epoch: next_epoch,
                    writes_old,
                    dirty: false,
                    missed_lease: false,
                };
            }

            Action::HostCommit { host, cell } => {
                let (h, c) = (host as usize, cell as usize);
                let HostCellPc::Open { epoch, writes_old, dirty: false, missed_lease } =
                    s.hosts[h].cells[c]
                else {
                    return None;
                };
                s.hosts[h].cells[c] =
                    HostCellPc::Open { epoch, writes_old, dirty: true, missed_lease };
            }

            Action::HostUpload { host, cell } => {
                let (h, c) = (host as usize, cell as usize);
                let (epoch, writes_old, is_closing, reported_open, missed_lease) =
                    match s.hosts[h].cells[c] {
                        HostCellPc::Open { epoch, writes_old, dirty: true, missed_lease } => {
                            (epoch, writes_old, false, true, missed_lease)
                        }
                        HostCellPc::Closing {
                            epoch,
                            writes_old,
                            dirty: true,
                            reported_open,
                            missed_lease,
                        } => (epoch, writes_old, true, reported_open, missed_lease),
                        _ => return None,
                    };
                // Segment upload to `e/<epoch>/seg/*`. If it writes `Old` format and `<epoch>` has
                // not been frozen out by a newer `EpochState`, it lands in the active segment range.
                if writes_old && epoch >= s.cells[c].frozen_epoch {
                    s.cells[c].active_old_seg = true;
                }
                // `states::count`: GET `<C>head` to confirm this writer still holds the cell.
                let still_holds = if self.rules.check_open_host_on_count {
                    s.cells[c].epoch == epoch && s.cells[c].open_host == Some(host)
                } else {
                    s.cells[c].epoch == epoch
                };
                if still_holds {
                    // Writing `EpochState(epoch, _)` freezes every earlier epoch `< epoch`.
                    // It reads the checkpoint as it writes the state that names it: between, a host
                    // that took the cell does nothing a sweep can see but by its claim.
                    let checkpoint = s.cells[c].named_checkpoint;
                    s.cells[c].write_state(epoch, checkpoint);
                    if s.cells[c].reclaimed {
                        s.counted_after_reclaim = true;
                    }
                    s.hosts[h].cells[c] = if is_closing {
                        HostCellPc::Closing {
                            epoch,
                            writes_old,
                            dirty: false,
                            reported_open,
                            missed_lease,
                        }
                    } else {
                        HostCellPc::Open { epoch, writes_old, dirty: false, missed_lease }
                    };
                } else {
                    s.hosts[h].cells[c] = HostCellPc::Fenced;
                    if s.cells[c].reclaimed {
                        s.reached_partition_healed_fenced = true;
                    }
                }
            }

            Action::HostBeginClose { host, cell } => {
                let (h, c) = (host as usize, cell as usize);
                let HostCellPc::Open { epoch, writes_old, dirty, missed_lease } =
                    s.hosts[h].cells[c]
                else {
                    return None;
                };
                // With `keep_open_until_uploaded`, closing cells remain reported open in `pong`
                // while `dirty` (and until close completes). Without it, they drop out immediately.
                let reported_open = self.rules.keep_open_until_uploaded;
                s.hosts[h].cells[c] =
                    HostCellPc::Closing { epoch, writes_old, dirty, reported_open, missed_lease };
            }

            Action::HostFinishClose { host, cell } => {
                let (h, c) = (host as usize, cell as usize);
                let HostCellPc::Closing { epoch, dirty: false, .. } = s.hosts[h].cells[c] else {
                    return None;
                };
                if self.rules.close_cas_checks_owner {
                    if s.cells[c].epoch == epoch && s.cells[c].open_host == Some(host) {
                        // Clean close ensures `EpochState(epoch, _)` stands (freezing `< epoch`)
                        // before clearing `open_host = None`.
                        let checkpoint = s.cells[c].named_checkpoint;
                        s.cells[c].write_state(epoch, checkpoint);
                        s.cells[c].closed_by = Some(host);
                        s.cells[c].open_host = None;
                        s.cells[c].head_ver = s.cells[c].head_ver.saturating_add(1);
                    }
                } else {
                    // Mutated: blind clear of `open_host` without checking `(epoch, host)`!
                    s.cells[c].open_host = None;
                    s.cells[c].head_ver = s.cells[c].head_ver.saturating_add(1);
                }
                s.hosts[h].cells[c] = HostCellPc::Idle;
            }

            Action::HostCloseTransientFail { host, cell } => {
                let (h, c) = (host as usize, cell as usize);
                let HostCellPc::Closing { dirty: false, .. } = s.hosts[h].cells[c] else {
                    return None;
                };
                // Clean-close CAS failed transiently: all commits are already uploaded (`dirty == false`),
                // host drops the handle from its open table, leaving `open_host = Some(host)` stale
                // in the bucket until either background retry or a challenger's ping/pong resolves it.
                s.hosts[h].cells[c] = HostCellPc::Idle;
            }

            Action::HostPollLease { host } => {
                let h = host as usize;
                let ping_seq = s.leases[h].ping_seq;
                let mut open_epochs = [0u8; MAX_CELLS];
                for c in 0..self.num_cells {
                    open_epochs[c] = s.hosts[h].reported_open_mask(c);
                }
                s.leases[h].pong_seq = ping_seq;
                s.leases[h].pong_open_epochs = open_epochs;
                s.hosts[h].last_acked_seq = ping_seq;
            }

            Action::HostCrash { host } => {
                let h = host as usize;
                s.hosts[h].alive = false;
                s.hosts[h].partitioned = false;
                s.hosts[h].cells = [HostCellPc::Idle; MAX_CELLS];
            }

            Action::HostPartition { host } => {
                s.hosts[host as usize].partitioned = true;
            }

            Action::HostHeal { host } => {
                s.hosts[host as usize].partitioned = false;
            }

            Action::ChallengerPreReadPong { ch, host } => {
                let ci = ch as usize;
                let h = host as usize;
                s.challengers[ci].pc = ChallengerPc::PreReadPong {
                    host,
                    pong_open_epochs: s.leases[h].pong_open_epochs,
                };
            }

            Action::ChallengerScan { ch } => {
                let ci = ch as usize;
                let pre_pong = match s.challengers[ci].pc {
                    ChallengerPc::PreReadPong { host, pong_open_epochs } => {
                        Some((host, pong_open_epochs))
                    }
                    _ => None,
                };
                let mut state = ChallengerState::INIT;
                state.pc = ChallengerPc::Scanned;
                if self.num_cells >= 2 {
                    let child = CellId::Child.idx();
                    state.child_was_open_at_scan = (0..self.num_hosts).any(|h| {
                        s.hosts[h].alive
                            && !s.hosts[h].partitioned
                            && s.hosts[h].holds_any_healthy_open(child)
                    });
                }
                for c in 0..self.num_cells {
                    let cell = &s.cells[c];
                    state.snap_ver[c] = cell.head_ver;
                    state.snap_epoch[c] = cell.epoch;
                    state.snap_format[c] = cell.format;
                    state.disposition[c] = match cell.open_host {
                        None => CellDisposition::Closed,
                        Some(h) => {
                            if let Some((pre_h, pre_open)) = pre_pong
                                && pre_h == h
                            {
                                // Mutated (`!snapshot_head_before_challenge`): reuse pre-scan pong!
                                if (pre_open[c] & epoch_bit(cell.epoch)) != 0 {
                                    CellDisposition::SkipOpen
                                } else {
                                    CellDisposition::ConfirmedClosed
                                }
                            } else {
                                CellDisposition::NeedsCheck(h)
                            }
                        }
                    };
                }
                s.challengers[ci] = state;
            }

            Action::ChallengerSendPing { ch, host } => {
                let ci = ch as usize;
                let h = host as usize;
                let next_seq = s.leases[h].ping_seq.saturating_add(1);
                s.leases[h].ping_seq = next_seq;
                s.leases[h].ping_time = s.clock;
                s.pings_sent = s.pings_sent.saturating_add(1);
                s.challengers[ci].pc =
                    ChallengerPc::Pinging { host, my_seq: next_seq, sent_at: s.clock };
                // Detect two challengers concurrently pinging the same host.
                let other_pinging = (0..self.num_challengers).any(|other| {
                    other != ci
                        && matches!(s.challengers[other].pc, ChallengerPc::Pinging { host: oh, .. } if oh == host)
                });
                if other_pinging {
                    s.reached_concurrent_challengers = true;
                }
            }

            Action::ChallengerObservePong { ch } => {
                let ci = ch as usize;
                let ChallengerPc::Pinging { host, my_seq, .. } = s.challengers[ci].pc else {
                    return None;
                };
                let lease = s.leases[host as usize];
                if lease.pong_seq < my_seq {
                    return None;
                }
                for c in 0..self.num_cells {
                    if lease.pong_open_epochs[c] != 0 {
                        // Host currently holds `c` open (at `snap_epoch` or a newer reopened epoch):
                        // skip `c` and protect its ancestors.
                        s.challengers[ci].disposition[c] = CellDisposition::SkipOpen;
                        s.reached_live_ping_skipped_open = true;
                    } else if s.challengers[ci].disposition[c] == CellDisposition::NeedsCheck(host)
                    {
                        s.challengers[ci].disposition[c] = CellDisposition::ConfirmedClosed;
                        s.reached_live_ping_confirmed_closed = true;
                    }
                }
                s.challengers[ci].pc = ChallengerPc::Scanned;
            }

            Action::ChallengerObserveTimeout { ch } => {
                let ci = ch as usize;
                let ChallengerPc::Pinging { host, .. } = s.challengers[ci].pc else {
                    return None;
                };
                for c in 0..self.num_cells {
                    if s.challengers[ci].disposition[c] == CellDisposition::NeedsCheck(host) {
                        s.challengers[ci].disposition[c] = CellDisposition::TimedOut;
                        if (host as usize) < MAX_HOSTS {
                            s.hosts[host as usize].mark_missed_lease(c);
                        }
                    }
                }
                s.challengers[ci].pc = ChallengerPc::Scanned;
            }

            Action::ChallengerBeginConvert { ch } => {
                let ci = ch as usize;
                let mut cs = s.challengers[ci];
                // The newest state is read once every ping is answered or waited out, under the head as
                // it was scanned: one of an earlier epoch is of a cell mid-take, one of a later epoch
                // of a cell taken since (`Joined::Behind`), and both are skipped.
                for c in 0..self.num_cells {
                    cs.snap_old_checkpoint[c] = s.cells[c].named_checkpoint == 1;
                    if self.rules.skip_unfinished_take
                        && cs.disposition[c] != CellDisposition::TimedOut
                        && s.cells[c].frozen_epoch != cs.snap_epoch[c]
                    {
                        cs.disposition[c] = CellDisposition::SkipOpen;
                        if c == 0 && matches!(s.unleased, Unleased::Taking { .. }) {
                            s.reached_unleased_take_skipped = true;
                        }
                    }
                }
                self.apply_ancestor_skips(&mut cs);
                cs.pc = ChallengerPc::Converting { next_cell: 0 };
                s.challengers[ci] = cs;
            }

            Action::ChallengerConvertStep { ch } => {
                let ci = ch as usize;
                let ChallengerPc::Converting { next_cell } = s.challengers[ci].pc else {
                    return None;
                };
                let c = next_cell as usize;
                if c >= self.num_cells {
                    return None;
                }
                let disp = s.challengers[ci].disposition[c];
                let snap_ver = s.challengers[ci].snap_ver[c];
                // By what it read, never by how the cell is now, which its CAS alone finds out. With
                // the rule removed, a cell mid-take is one to take.
                let must_take = s.challengers[ci].snap_format[c] == Format::Old
                    || s.challengers[ci].snap_old_checkpoint[c]
                    || (!self.rules.skip_unfinished_take && s.cells[c].mid_take());
                let should_convert = match disp {
                    CellDisposition::Closed
                    | CellDisposition::ConfirmedClosed
                    | CellDisposition::TimedOut => must_take || disp != CellDisposition::Closed,
                    CellDisposition::SkipOpen
                    | CellDisposition::SkipAncestor
                    | CellDisposition::NeedsCheck(_) => false,
                };
                s.challengers[ci].clean &=
                    !matches!(disp, CellDisposition::SkipOpen | CellDisposition::SkipAncestor);
                let mut taking = None;
                if should_convert {
                    let cas_ok =
                        !self.rules.cas_head_on_snapshot_ver || s.cells[c].head_ver == snap_ver;
                    if cas_ok {
                        // Check safety invariants before mutating `<C>head`!
                        for h in 0..self.num_hosts {
                            let host = &s.hosts[h];
                            if host.alive
                                && !host.partitioned
                                && host.holds_healthy_active_at(c, s.cells[c].epoch)
                            {
                                s.fenced_live_unpartitioned = true;
                                if host.has_healthy_dirty_at(c, s.cells[c].epoch) {
                                    s.lost_committed_data = true;
                                }
                            }
                        }
                        if c == 0
                            && let Unleased::Taking { epoch, .. } = s.unleased
                            && epoch == s.cells[c].epoch
                        {
                            s.fenced_unleased = true;
                        }
                        if c == CellId::Parent.idx()
                            && self.num_cells >= 2
                            && s.challengers[ci].child_was_open_at_scan
                        {
                            let child = CellId::Child.idx();
                            let child_epoch = s.challengers[ci].snap_epoch[child];
                            let child_still_live = (0..self.num_hosts).any(|h| {
                                s.hosts[h].alive
                                    && !s.hosts[h].partitioned
                                    && s.hosts[h].holds_healthy_active_at(child, child_epoch)
                            });
                            if child_still_live {
                                s.converted_ancestor_of_live_open = true;
                            }
                        }

                        // Its head write: a take of the next epoch, which the steps after finish; or,
                        // of a cell already converted that a live host closed, `open_host` cleared in
                        // place.
                        let needs_freeze = disp == CellDisposition::TimedOut || must_take;
                        let taken = needs_freeze && self.rules.freeze_epoch_on_timeout;
                        // Of a take whose challenger died, not of one still at it.
                        let recovers = c == 0
                            && s.left_by_a_dead_sweep()
                            && s.cells[c].open_host.is_some_and(|by| by as usize >= MAX_HOSTS);
                        if disp == CellDisposition::TimedOut {
                            s.cells[c].reclaimed = true;
                            if (0..self.num_hosts).any(|h| !s.hosts[h].alive) {
                                s.reached_crash_timeout_reclaim = true;
                            }
                        } else if disp == CellDisposition::ConfirmedClosed {
                            s.cells[c].reclaimed = true;
                        }
                        s.cells[c].open_host = None;
                        s.cells[c].closed_by = None;
                        s.cells[c].format = Format::New;
                        s.cells[c].head_ver = s.cells[c].head_ver.saturating_add(1);
                        if taken {
                            let epoch = s.cells[c].epoch.saturating_add(1);
                            s.cells[c].epoch = epoch;
                            if self.rules.sign_sweep_claim {
                                s.cells[c].open_host = Some(sweep_id(ci));
                            }
                            taking = Some(ChallengerPc::Taking {
                                cell: next_cell,
                                epoch,
                                ver: s.cells[c].head_ver,
                                step: TakeStep::Freeze,
                                recovers,
                            });
                        } else {
                            s.cells[c].seg_format = Format::New;
                            s.cells[c].active_old_seg = false;
                        }

                        if disp == CellDisposition::Closed
                            && s.pings_sent == 0
                            && s.cells[c].epoch > 1
                        {
                            s.reached_clean_close_zero_pings = true;
                        }
                    } else {
                        // Head changed concurrently (raced open/close/delete): skip cell untouched!
                        s.challengers[ci].clean = false;
                        s.reached_raced_open_skipped = true;
                    }
                }

                if !should_convert
                    && disp == CellDisposition::Closed
                    && s.cells[c].format == Format::New
                {
                    // Objects of the old format under a head of the new one: converted in place.
                    s.cells[c].seg_format = Format::New;
                    s.cells[c].active_old_seg = false;
                }
                match taking {
                    Some(pc) => s.challengers[ci].pc = pc,
                    None => self.next_cell(&mut s, ci, next_cell),
                }
            }

            Action::ChallengerTakeStep { ch } => {
                let ci = ch as usize;
                let ChallengerPc::Taking { cell, epoch, ver, step, recovers } =
                    s.challengers[ci].pc
                else {
                    return None;
                };
                let c = cell as usize;
                let next = match step {
                    TakeStep::Freeze => {
                        if !self.rules.clear_after_state {
                            // Mutated: cleared before its state is written.
                            self.clear(&mut s, ci, c, ver);
                        }
                        let old = s.cells[c].named_checkpoint;
                        s.cells[c].checkpoints |= epoch_bit(epoch);
                        Some(TakeStep::State { old })
                    }
                    TakeStep::State { old } => {
                        if epoch > s.cells[c].frozen_epoch {
                            s.cells[c].seg_format = Format::New;
                            s.cells[c].active_old_seg = false;
                        }
                        s.cells[c].write_state(epoch, epoch);
                        match self.rules.count_before_delete {
                            true => Some(TakeStep::Count { old }),
                            false => Some(TakeStep::Delete { old }),
                        }
                    }
                    TakeStep::Count { old } => match s.cells[c].epoch == epoch {
                        true => Some(TakeStep::Delete { old }),
                        // Fenced: whoever took the cell since has it.
                        false => {
                            s.challengers[ci].clean = false;
                            s.reached_sweep_overtaken = true;
                            None
                        }
                    },
                    TakeStep::Delete { old } => {
                        s.cells[c].checkpoints &= !epoch_bit(old);
                        self.rules.clear_after_state.then_some(TakeStep::Clear)
                    }
                    TakeStep::Clear => {
                        s.reached_sweep_take_finished |= recovers && s.cells[c].head_ver == ver;
                        self.clear(&mut s, ci, c, ver);
                        None
                    }
                };
                match next {
                    Some(step) => {
                        s.challengers[ci].pc =
                            ChallengerPc::Taking { cell, epoch, ver, step, recovers };
                    }
                    None => self.next_cell(&mut s, ci, cell),
                }
            }

            Action::ChallengerCrash { ch } => {
                s.challengers[ch as usize] = ChallengerState::INIT;
                s.sweep_crashes += 1;
            }

            // Its head, of the new format, names no `open_host`, whatever the one before did.
            Action::UnleasedTake => {
                let cell = &mut s.cells[0];
                cell.epoch = cell.epoch.saturating_add(1);
                cell.format = Format::New;
                cell.open_host = None;
                cell.closed_by = None;
                cell.reclaimed = false;
                cell.head_ver = cell.head_ver.saturating_add(1);
                s.unleased = Unleased::Taking { epoch: cell.epoch, checkpoint: None };
            }

            Action::UnleasedFreeze => {
                let Unleased::Taking { epoch, .. } = s.unleased else { return None };
                let checkpoint = Some(s.cells[0].named_checkpoint);
                s.unleased = Unleased::Taking { epoch, checkpoint };
            }

            Action::UnleasedOpen => {
                let Unleased::Taking { epoch, checkpoint: Some(checkpoint) } = s.unleased else {
                    return None;
                };
                s.cells[0].write_state(epoch, checkpoint);
                s.unleased = match s.cells[0].epoch == epoch {
                    true => Unleased::Open { epoch },
                    false => Unleased::Fenced,
                };
            }

            Action::ChallengerReset { ch } => {
                s.challengers[ch as usize] = ChallengerState::INIT;
            }

            Action::Tick => {
                s.clock = s.clock.saturating_add(1);
            }
        }
        Some(s)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("NoFenceLiveOpen", |_, s: &State| s.no_fence_live_open()),
            Property::always("NoLostCommittedData", |_, s: &State| s.no_lost_committed_data()),
            Property::always("NoConvertAncestorOfLiveOpen", |_, s: &State| {
                s.no_convert_ancestor_of_live_open()
            }),
            Property::always("NoStaleFormatInActiveRange", |m: &Self, s: &State| {
                s.no_stale_format_in_active_range(m.num_cells)
            }),
            Property::always("NoCountAfterReclaim", |_, s: &State| s.no_count_after_reclaim()),
            Property::always("NoFenceUnleased", |_, s: &State| s.no_fence_unleased()),
            Property::always("NoDoneBesideATake", |_, s: &State| s.no_done_beside_a_take()),
            Property::always("NamedCheckpointExists", |m: &Self, s: &State| {
                s.named_checkpoint_exists(m.num_cells)
            }),
            Property::always("LiveOpenMarkedInHead", |m: &Self, s: &State| {
                s.live_open_marked_in_head(m.num_cells, m.num_hosts)
            }),
        ]
    }
}

pub fn run_all(threads: usize) {
    // 1. Intact exhaustive configurations (VIEW-reduced to strip reachability-only witnesses).
    check_intact_sym(HostLeaseModel::DEFAULT, threads);
    check_intact_sym(HostLeaseModel::ANCESTOR, threads);
    check_intact_sym(HostLeaseModel::CONCURRENT_CHALLENGERS, threads);
    check_intact_sym(HostLeaseModel::SWEEP_CRASH, threads);

    // 2. Rule-removal mutations: each must violate its expected safety invariant.
    check_mutation(
        "NoRegisterBeforeTake",
        HostLeaseModel {
            rules: Rules { register_before_take: false, ..Rules::ALL },
            allow_crash: false,
            allow_partition: false,
            allow_transient_close_fail: false,
            num_hosts: 1,
            max_time: 1,
            ..HostLeaseModel::DEFAULT
        },
        "NoFenceLiveOpen",
        |_, s| s.no_fence_live_open(),
        threads,
    );
    check_mutation(
        "NoKeepOpenUntilUploaded",
        HostLeaseModel {
            rules: Rules { keep_open_until_uploaded: false, ..Rules::ALL },
            allow_crash: false,
            allow_partition: false,
            allow_transient_close_fail: false,
            num_hosts: 1,
            max_time: 1,
            ..HostLeaseModel::DEFAULT
        },
        "NoLostCommittedData",
        |_, s| s.no_lost_committed_data(),
        threads,
    );
    check_mutation(
        "NoCloseCasChecksOwner",
        HostLeaseModel {
            rules: Rules { close_cas_checks_owner: false, ..Rules::ALL },
            allow_crash: false,
            allow_partition: false,
            allow_transient_close_fail: false,
            max_time: 1,
            ..HostLeaseModel::DEFAULT
        },
        "LiveOpenMarkedInHead",
        |m, s| s.live_open_marked_in_head(m.num_cells, m.num_hosts),
        threads,
    );
    check_mutation(
        "NoSnapshotHeadBeforeChallenge",
        HostLeaseModel {
            rules: Rules { snapshot_head_before_challenge: false, ..Rules::ALL },
            allow_crash: false,
            allow_partition: false,
            allow_transient_close_fail: false,
            num_hosts: 1,
            max_time: 1,
            ..HostLeaseModel::DEFAULT
        },
        "NoFenceLiveOpen",
        |_, s| s.no_fence_live_open(),
        threads,
    );
    check_mutation(
        "NoCasHeadOnSnapshotVer",
        HostLeaseModel {
            rules: Rules { cas_head_on_snapshot_ver: false, ..Rules::ALL },
            allow_crash: false,
            allow_partition: false,
            allow_transient_close_fail: false,
            num_hosts: 1,
            max_time: 1,
            ..HostLeaseModel::DEFAULT
        },
        "NoFenceLiveOpen",
        |_, s| s.no_fence_live_open(),
        threads,
    );
    check_mutation(
        "NoFreezeEpochOnTimeout",
        HostLeaseModel {
            rules: Rules { freeze_epoch_on_timeout: false, ..Rules::ALL },
            allow_crash: false,
            allow_partition: true,
            allow_transient_close_fail: false,
            num_hosts: 1,
            max_time: 1,
            ..HostLeaseModel::DEFAULT
        },
        "NoStaleFormatInActiveRange",
        |m, s| s.no_stale_format_in_active_range(m.num_cells),
        threads,
    );
    check_mutation(
        "NoSkipAncestorsOfOpen",
        HostLeaseModel {
            rules: Rules { skip_ancestors_of_open: false, ..Rules::ALL },
            ..HostLeaseModel::ANCESTOR
        },
        "NoConvertAncestorOfLiveOpen",
        |_, s| s.no_convert_ancestor_of_live_open(),
        threads,
    );
    check_mutation(
        "NoCheckOpenHostOnCount",
        HostLeaseModel {
            rules: Rules {
                check_open_host_on_count: false,
                freeze_epoch_on_timeout: false,
                ..Rules::ALL
            },
            allow_crash: false,
            allow_partition: true,
            allow_transient_close_fail: false,
            num_hosts: 1,
            max_time: 1,
            ..HostLeaseModel::DEFAULT
        },
        "NoCountAfterReclaim",
        |_, s| s.no_count_after_reclaim(),
        threads,
    );

    check_mutation(
        "NoSkipUnfinishedTake",
        HostLeaseModel {
            rules: Rules { skip_unfinished_take: false, ..Rules::ALL },
            ..HostLeaseModel::SWEEP_CRASH
        },
        "NoFenceUnleased",
        |_, s| s.no_fence_unleased(),
        threads,
    );
    check_mutation(
        "NoClearCasOnClaim",
        HostLeaseModel {
            rules: Rules { clear_cas_on_claim: false, ..Rules::ALL },
            ..HostLeaseModel::SWEEP_CRASH
        },
        "LiveOpenMarkedInHead",
        |m, s| s.live_open_marked_in_head(m.num_cells, m.num_hosts),
        threads,
    );
    check_mutation(
        "NoCountBeforeDelete",
        HostLeaseModel {
            rules: Rules { count_before_delete: false, ..Rules::ALL },
            ..HostLeaseModel::SWEEP_CRASH
        },
        "NamedCheckpointExists",
        |m, s| s.named_checkpoint_exists(m.num_cells),
        threads,
    );

    // 3. Reachability witnesses: prove every key scenario is actually exercised.
    check_reaches(
        "ReachesCleanCloseZeroPings",
        HostLeaseModel::DEFAULT,
        "CleanCloseZeroPings",
        |_, s| s.reached_clean_close_zero_pings,
        threads,
    );
    check_reaches(
        "ReachesLivePingSkippedOpen",
        HostLeaseModel::ANCESTOR,
        "LivePingSkippedOpen",
        |_, s| s.reached_live_ping_skipped_open,
        threads,
    );
    check_reaches(
        "ReachesLivePingConfirmedClosed",
        HostLeaseModel::DEFAULT,
        "LivePingConfirmedClosed",
        |_, s| s.reached_live_ping_confirmed_closed,
        threads,
    );
    check_reaches(
        "ReachesCrashTimeoutReclaim",
        HostLeaseModel::DEFAULT,
        "CrashTimeoutReclaim",
        |_, s| s.reached_crash_timeout_reclaim,
        threads,
    );
    check_reaches(
        "ReachesPartitionHealedFenced",
        HostLeaseModel::DEFAULT,
        "PartitionHealedFenced",
        |_, s| s.reached_partition_healed_fenced,
        threads,
    );
    check_reaches(
        "ReachesConcurrentChallengers",
        HostLeaseModel::CONCURRENT_CHALLENGERS,
        "ConcurrentChallengers",
        |_, s| s.reached_concurrent_challengers,
        threads,
    );
    check_reaches(
        "ReachesRacedOpenSkipped",
        HostLeaseModel::DEFAULT,
        "RacedOpenSkipped",
        |_, s| s.reached_raced_open_skipped,
        threads,
    );

    check_reaches(
        "ReachesSweepOvertaken",
        HostLeaseModel::SWEEP_CRASH,
        "SweepOvertaken",
        |_, s| s.reached_sweep_overtaken,
        threads,
    );
    check_reaches(
        "ReachesSweepTakeFinished",
        HostLeaseModel::SWEEP_CRASH,
        "SweepTakeFinished",
        |_, s| s.reached_sweep_take_finished,
        threads,
    );
    check_reaches(
        "ReachesUnleasedTakeSkipped",
        HostLeaseModel::SWEEP_CRASH,
        "UnleasedTakeSkipped",
        |_, s| s.reached_unleased_take_skipped,
        threads,
    );
    check_reaches(
        "ReachesOpenBeforeClear",
        HostLeaseModel::SWEEP_CRASH,
        "OpenBeforeClear",
        |_, s| s.reached_open_before_clear,
        threads,
    );

    // 4. Exact TLA+ WF liveness checks.
    run_liveness_checks();
}

/// Whether what a dead challenger left of a cell may stay so for good in `model`, its challengers
/// run again under weak fairness, while pings and the clock are left: a take that nobody finishes.
fn sweep_take_abandoned(model: HostLeaseModel) -> bool {
    let fairness = Fairness::new()
        .wf(|_, a: &Action| {
            matches!(
                a,
                Action::ChallengerScan { .. }
                    | Action::ChallengerSendPing { .. }
                    | Action::ChallengerObservePong { .. }
                    | Action::ChallengerObserveTimeout { .. }
                    | Action::ChallengerBeginConvert { .. }
                    | Action::ChallengerConvertStep { .. }
                    | Action::ChallengerTakeStep { .. }
                    | Action::ChallengerReset { .. }
            )
        })
        .wf(|_, a: &Action| matches!(a, Action::Tick))
        .wf(|_, a: &Action| matches!(a, Action::HostPollLease { .. }));
    let graph = StateGraph::build_sym(&model, &fairness);
    let res = graph.check_leads_to(
        |s| {
            s.left_by_a_dead_sweep()
                && s.leases[MAX_HOSTS].ping_seq < model.max_pings
                && s.clock < model.max_time
        },
        |s| {
            let cell = &s.cells[0];
            let whole = cell.open_host.is_none() && !cell.mid_take();
            // Or someone took it since, whose take it is now.
            let hosts = cell.open_host.is_some_and(|by| (by as usize) < MAX_HOSTS);
            let unleased = matches!(s.unleased, Unleased::Taking { epoch, .. } | Unleased::Open { epoch }
                if epoch == cell.epoch);
            whole || hosts || unleased
        },
    );
    res.violated
}

fn run_liveness_checks() {
    // Property 3: what a dead challenger left is finished by a later run; and is not if the
    // challenger did not sign its claim, or cleared its name before its state was written.
    let model = HostLeaseModel::LIVENESS_SWEEP_CRASH;
    assert!(!sweep_take_abandoned(model), "EventuallyFinishedAfterSweepCrash violated");
    for (label, rules) in [
        ("NoSignSweepClaim", Rules { sign_sweep_claim: false, ..Rules::ALL }),
        ("NoClearAfterState", Rules { clear_after_state: false, ..Rules::ALL }),
    ] {
        assert!(
            sweep_take_abandoned(HostLeaseModel { rules, ..model }),
            "mutation {label} must violate EventuallyFinishedAfterSweepCrash"
        );
    }

    // Property 1: After the host crashes holding cell 0 open, under weak fairness of
    // challenger progress and clock ticks, cell 0 is eventually reclaimed & converted.
    let crash_fairness = Fairness::new()
        .wf(|_, a: &Action| {
            matches!(
                a,
                Action::ChallengerScan { .. }
                    | Action::ChallengerSendPing { .. }
                    | Action::ChallengerObservePong { .. }
                    | Action::ChallengerObserveTimeout { .. }
                    | Action::ChallengerBeginConvert { .. }
                    | Action::ChallengerConvertStep { .. }
                    | Action::ChallengerTakeStep { .. }
                    | Action::ChallengerReset { .. }
            )
        })
        .wf(|_, a: &Action| matches!(a, Action::Tick));
    let crash_graph = StateGraph::build_sym(&HostLeaseModel::LIVENESS_CRASH, &crash_fairness);
    let res = crash_graph.check_leads_to(
        |s| {
            !s.hosts[0].alive
                && s.cells[0].open_host == Some(0)
                && s.leases[0].ping_seq < HostLeaseModel::LIVENESS_CRASH.max_pings
                && s.clock < HostLeaseModel::LIVENESS_CRASH.max_time
        },
        |s| {
            let cell = &s.cells[0];
            cell.format == Format::New && cell.open_host.is_none() && !cell.mid_take()
        },
    );
    assert!(
        !res.violated,
        "EventuallyReclaimedAfterCrash violated (states={})",
        res.distinct_states
    );

    // Property 2: Whenever a challenger pings a live, unpartitioned host, under weak fairness
    // of the host's lease poller and challenger observation, the challenger eventually leaves
    // `Pinging` (receives `pong`).
    let live_fairness = Fairness::new()
        .wf(|_, a: &Action| matches!(a, Action::HostPollLease { .. }))
        .wf(|_, a: &Action| matches!(a, Action::ChallengerObservePong { .. }));
    let live_graph = StateGraph::build_sym(&HostLeaseModel::LIVENESS_LIVE, &live_fairness);
    let res = live_graph.check_leads_to(
        |s| {
            s.hosts[0].alive
                && !s.hosts[0].partitioned
                && matches!(s.challengers[0].pc, ChallengerPc::Pinging { .. })
        },
        |s| !matches!(s.challengers[0].pc, ChallengerPc::Pinging { .. }),
    );
    assert!(!res.violated, "EventuallyResolvedWhenLive violated (states={})", res.distinct_states);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::default_threads;

    #[test]
    fn host_lease_model_mutations_and_liveness_hold() {
        run_all(default_threads());
    }
}
