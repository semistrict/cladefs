// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Unified linearizability and durability model for all cladefs cell modes (persistent `Ordered`,
//! Peer WAL `Fsync::Wal`, ephemeral + live migration + promotion, versions, forks, and pinned
//! `VersionReader`s).

use super::coverage_guards::{SimCellKind, SimCommit, SimFsync};
use super::observer::{CellAbstractState, WalPhase};
use super::rpc::{TakeSpec, take_cell_req};
use cladefs::cladefsd::control::proto::CreateCellRequest;
use cladefs_core::ExtentId;
use std::collections::{BTreeMap, BTreeSet};

/// Compact deterministic specification of one extent's bytes (never stores raw 96 KiB / 1 MiB
/// buffers in the model, keeping fuzz heap usage tiny while verifying every single byte).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BlockSpec {
    pub cell: u64,
    pub sequence: u64,
    pub len: usize,
    pub salt: u8,
}

impl BlockSpec {
    pub fn bytes(&self) -> Vec<u8> {
        let mut out = vec![0u8; self.len];
        let seed = self.cell.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            ^ self.sequence.wrapping_mul(0xbf58_476d_1ce4_e5b9)
            ^ u64::from(self.salt).wrapping_mul(0x94d0_49bb_1331_11eb)
            ^ (self.len as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
        // 4-way unrolled independent SplitMix64 lanes so large 4 MiB extents fill at memory
        // bandwidth instead of stalling on serial loop-carried dependency chains.
        let mut s0 = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut s1 = seed.wrapping_add(0x3c6e_f372_fe94_f82a);
        let mut s2 = seed.wrapping_add(0xdaa6_6d2c_7de2_743f);
        let mut s3 = seed.wrapping_add(0x78dd_e6e5_fd2f_f054);
        const STEP: u64 = 0x9e37_79b9_7f4a_7c15u64.wrapping_mul(4);
        let mut chunks = out.chunks_exact_mut(32);
        for chunk in &mut chunks {
            let mut z0 = s0;
            let mut z1 = s1;
            let mut z2 = s2;
            let mut z3 = s3;
            s0 = s0.wrapping_add(STEP);
            s1 = s1.wrapping_add(STEP);
            s2 = s2.wrapping_add(STEP);
            s3 = s3.wrapping_add(STEP);
            z0 = (z0 ^ (z0 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z1 = (z1 ^ (z1 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z2 = (z2 ^ (z2 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z3 = (z3 ^ (z3 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z0 = (z0 ^ (z0 >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z1 = (z1 ^ (z1 >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z2 = (z2 ^ (z2 >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z3 = (z3 ^ (z3 >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            chunk[0..8].copy_from_slice(&(z0 ^ (z0 >> 31)).to_le_bytes());
            chunk[8..16].copy_from_slice(&(z1 ^ (z1 >> 31)).to_le_bytes());
            chunk[16..24].copy_from_slice(&(z2 ^ (z2 >> 31)).to_le_bytes());
            chunk[24..32].copy_from_slice(&(z3 ^ (z3 >> 31)).to_le_bytes());
        }
        for chunk in chunks.into_remainder().chunks_exact_mut(8) {
            let mut z = s0;
            s0 = s0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            chunk.copy_from_slice(&(z ^ (z >> 31)).to_le_bytes());
        }
        out
    }
}

/// Returns `true` if a control-API or guest error message indicates data loss or corruption
/// (always a protocol bug — never an acceptable transient failure).
pub fn is_loss_error(message: &str) -> bool {
    ["lost:", "corrupt:", "missing during recovery", "checksum mismatch", "truncated extent"]
        .iter()
        .any(|needle| message.contains(needle))
}

/// Point-in-time snapshot of a cell's model when `MakeVersion` succeeded.
#[derive(Clone, Debug)]
pub struct VersionSnapshot {
    pub id: u64,
    pub durable: BTreeMap<ExtentId, BlockSpec>,
    pub freed: BTreeSet<ExtentId>,
    pub unsure: BTreeMap<ExtentId, BlockSpec>,
    pub shared: bool,
    pub dropped: bool,
}

/// An open read-only `VersionReader` handle pinned on a host to exercise GC ref-retention.
#[derive(Clone, Debug)]
pub struct PinnedReader {
    pub tenant: u64,
    pub cell_id: u64,
    pub version_id: u64,
    pub host: u8,
    pub expected_durable: BTreeMap<ExtentId, BlockSpec>,
    pub expected_unsure: BTreeMap<ExtentId, BlockSpec>,
}

/// Ephemeral-cell lifecycle state tracked alongside [`CellModel`].
#[derive(Clone, Debug)]
pub struct EphemeralModel {
    /// Target host currently holding a prepared live-migration receiver (`MigrateEphemeral`).
    pub migrating_to: Option<u8>,
    /// True after `PrepareEphemeralPromotion` staged cold data before `PromoteEphemeral`.
    /// Prepared, or asked to be without an answer.
    pub promotion_prepared: bool,
    /// True after `PromoteEphemeral` got no answer, or a refusal: it may have landed.
    pub promotion_unanswered: bool,
    /// Host ephemeral incarnation (`GetStatsResponse.incarnation`) that owns local state.
    pub owner_incarnation: u64,
}

/// Peer WAL lifecycle state tracked for `SimFsync::Wal` cells.
#[derive(Clone, Debug)]
pub struct WalModel {
    pub phase: WalPhase,
    /// Backup host index observed as attached (`head.wal_peer`), if known.
    pub attached_backup: Option<u8>,
    /// Backup host incarnation UUIDv7 bytes observed as attached, if known.
    pub attached_incarnation: Option<[u8; 16]>,
    /// True once `DeclareWalLost` or `TakeCell(force_drop_wal: true)` explicitly gave up WAL.
    pub declared_lost: bool,
    /// True once the writer's host lost power, its log written without a sync
    /// (`docs/design/peer-wal.md`): the backup alone is sure to have what was told Wal, until
    /// another taking.
    pub log_unsynced: bool,
    /// True when the writer lost local disk AND the attached backup is down/lost, meaning normal
    /// `TakeCell(force_drop_wal: false)` must refuse with `WalHeld` until backup returns or
    /// `DeclareWalLost` is invoked.
    pub wal_held_expected: bool,
    /// True from a `TakeCell(force_drop_wal: true)` that timed out until a later take or placement
    /// succeeds.
    /// The timed-out take may still land, and drops then whatever the WAL alone holds, writes
    /// acknowledged after the timeout included; a later token fences it off.
    pub forced_take_in_flight: bool,
}

impl Default for WalModel {
    fn default() -> Self {
        Self {
            phase: WalPhase::NotWal,
            attached_backup: None,
            attached_incarnation: None,
            declared_lost: false,
            log_unsynced: false,
            wal_held_expected: false,
            forced_take_in_flight: false,
        }
    }
}

/// What a host lost as it went down, each with what is before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Crash {
    /// What its daemon had in memory: its kernel stays, and so all that was written.
    Stopped,
    /// What was written and not synced.
    PowerLost,
    /// Its disks.
    DiskLost,
}

/// A `DropCell` that didn't say whether it dropped the host's copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropTried {
    /// It failed on its way, and does no more.
    Failed,
    /// No answer: it may be under way for as long as that boot of `host`'s daemon runs.
    Unanswered { host: u8, boots: u64 },
}

/// Model of one cell's linearizable & durable state across hosts, faults, crashes, Peer WAL
/// replication/failover, ephemeral migrations/promotions, versions, and forks.
#[derive(Clone, Debug)]
pub struct CellModel {
    pub cell: u64,
    pub tenant: u64,
    pub kind: SimCellKind,
    pub fsync: SimFsync,
    pub capacity: u64,
    pub owner: u8,
    pub token: u64,
    pub next_seq: u64,
    /// True once cold storage has a durable head (`Commit::Uploaded`, `SyncCell`, `MakeVersion`,
    /// `PromoteEphemeral`, or observed bucket head).
    pub head_durable: bool,
    /// True when the cell is still ephemeral (not yet promoted to persistent).
    pub ephemeral: Option<EphemeralModel>,
    /// True after the owning host crashed/restarted and the cell must be taken/reopened.
    pub needs_reopen: bool,
    /// True while a hand-over of it isn't settled: the source has it, or the destination.
    pub moving: bool,
    /// True from its closing with its host's disk in trouble, or the disk's going as it may be
    /// closing, until it is opened again: its close may wait for the disk still, its last commits in
    /// its daemon's memory alone.
    pub closing_refused: bool,
    /// True from a commit of the guest that has it open failing until one succeeds, or another guest
    /// opens it: that guest reads what it wrote, which its close drops if it was never committed.
    pub uncommitted: bool,
    /// True once its deletion was asked for, answered or not.
    pub delete_tried: bool,
    /// Its host was asked to drop its copy, and may have, or may yet.
    pub drop_tried: Option<DropTried>,
    /// The worst crash of its host's since a hand-over or a promotion of it left its place unknown.
    pub crash: Option<Crash>,
    /// Tokens of takings that got no answer, or a refusal: any may have landed, or land yet.
    pub takes_unanswered: BTreeSet<u64>,
    /// Its host has it back with the log it had before another host took it: one that the other's
    /// commits overtook opens only once it is dropped (doc-14, "Opening a cell").
    pub log_may_diverge: bool,
    /// Its promotion landed, and wasn't answered: it opens nowhere until it is asked for again.
    pub promotion_unfinished: bool,
    /// True if the cell has been permanently deleted or shredded.
    pub deleted: bool,
    /// True if the cell was shredded (cryptographically erased; reads must fail).
    pub shredded: bool,
    /// True if `MakePublic` was asked of this cell: its host may refuse to open it to write.
    pub public: bool,
    /// True if a long-lived guest session is currently open on `owner`.
    pub guest_open: bool,
    /// Extents acknowledged durable in cold storage (survive any crash/takeover): of an ephemeral
    /// cell, on its host's disk (survive any crash but one that loses the disk).
    pub durable: BTreeMap<ExtentId, BlockSpec>,
    /// Extents durably freed in cold storage.
    pub freed: BTreeSet<ExtentId>,
    /// Extents acknowledged via `Commit::Ordered` on a `SimFsync::Wal` cell (replicated to backup
    /// peer before ack; survive single-host crash + local NVMe loss via remote `PeerWalFenceAndRead`).
    pub wal_durable: BTreeMap<ExtentId, BlockSpec>,
    /// Extents freed via `Commit::Ordered` on a `SimFsync::Wal` cell.
    pub wal_freed: BTreeSet<ExtentId>,
    /// Extents written with `Commit::Ordered` on `SimFsync::Ordered` or ephemeral since last sync.
    pub ordered_pending: BTreeMap<ExtentId, BlockSpec>,
    /// Extents freed with `Commit::Ordered` on `SimFsync::Ordered` or ephemeral since last sync.
    pub ordered_freed: BTreeSet<ExtentId>,
    /// Extents whose write or free was interrupted by error, crash, forced takeover, or rival race:
    /// allowed to read either exact `BlockSpec::bytes()` or `ENOENT`, NEVER corrupted bytes.
    pub unsure: BTreeMap<ExtentId, BlockSpec>,
    /// Peer WAL state for `SimFsync::Wal` cells.
    pub wal: WalModel,
    /// Point-in-time versions created via `MakeVersion`.
    pub versions: Vec<VersionSnapshot>,
    /// True if forked from another cell's version.
    pub forked: bool,
    /// Number of host moves (`TakeCell` / `HandOverEphemeral` / `HandoverCell`).
    pub moves: u8,
    /// Older ownership tokens (used by `StaleManagerAsk` to test fencing).
    pub stale_tokens: Vec<u64>,
}

impl CellModel {
    /// The request that takes the cell at `token`, dropping no log of it.
    pub fn taking(&self, token: u64) -> CreateCellRequest {
        take_cell_req(TakeSpec {
            tenant: self.tenant,
            cell: self.cell,
            capacity: self.capacity,
            kind: self.kind,
            fsync: self.fsync,
            token,
            force_drop_wal: false,
        })
    }

    pub fn new(
        cell: u64,
        tenant: u64,
        kind: SimCellKind,
        fsync: SimFsync,
        capacity: u64,
        owner: u8,
        token: u64,
        ephemeral_incarnation: Option<u64>,
    ) -> Self {
        let wal = if fsync == SimFsync::Wal && ephemeral_incarnation.is_none() {
            WalModel { phase: WalPhase::Detached, ..WalModel::default() }
        } else {
            WalModel::default()
        };
        Self {
            cell,
            tenant,
            kind,
            fsync,
            capacity,
            owner,
            token,
            next_seq: 1,
            head_durable: false,
            ephemeral: ephemeral_incarnation.map(|owner_incarnation| EphemeralModel {
                migrating_to: None,
                promotion_prepared: false,
                promotion_unanswered: false,
                owner_incarnation,
            }),
            needs_reopen: false,
            moving: false,
            closing_refused: false,
            uncommitted: false,
            delete_tried: false,
            drop_tried: None,
            crash: None,
            takes_unanswered: BTreeSet::new(),
            promotion_unfinished: false,
            log_may_diverge: false,
            deleted: false,
            shredded: false,
            public: false,
            guest_open: false,
            durable: BTreeMap::new(),
            freed: BTreeSet::new(),
            wal_durable: BTreeMap::new(),
            wal_freed: BTreeSet::new(),
            ordered_pending: BTreeMap::new(),
            ordered_freed: BTreeSet::new(),
            unsure: BTreeMap::new(),
            wal,
            versions: Vec::new(),
            forked: false,
            moves: 0,
            stale_tokens: Vec::new(),
        }
    }

    pub fn is_ephemeral(&self) -> bool {
        self.ephemeral.is_some()
    }

    pub fn is_wal(&self) -> bool {
        self.fsync == SimFsync::Wal && self.ephemeral.is_none()
    }

    /// Creates a child cell model forked from `ver` on `owner`.
    pub fn fork_from(
        &self,
        ver: &VersionSnapshot,
        child: u64,
        tenant: u64,
        owner: u8,
        token: u64,
        fsync: SimFsync,
        ephemeral_incarnation: Option<u64>,
    ) -> Self {
        let mut child_model = Self::new(
            child,
            tenant,
            self.kind,
            fsync,
            self.capacity,
            owner,
            token,
            ephemeral_incarnation,
        );
        child_model.durable = ver.durable.clone();
        child_model.freed = ver.freed.clone();
        child_model.unsure = ver.unsure.clone();
        child_model.forked = true;
        child_model
    }

    /// Snapshot of currently expected visible state for `MakeVersion` (after cold upload).
    pub fn snapshot_version(&self, id: u64) -> VersionSnapshot {
        VersionSnapshot {
            id,
            durable: self.durable.clone(),
            freed: self.freed.clone(),
            unsure: self.unsure.clone(),
            shared: false,
            dropped: false,
        }
    }

    /// Compact abstract protocol state for `StateTrace` novelty tracking.
    pub fn abstract_state(&self) -> CellAbstractState {
        let bit = |set: bool, at: u32| u32::from(set) << at;
        let bits = bit(self.head_durable, 0)
            | bit(self.needs_reopen, 1)
            | bit(!self.ordered_pending.is_empty() || !self.ordered_freed.is_empty(), 2)
            | bit(!self.wal_durable.is_empty() || !self.wal_freed.is_empty(), 3)
            | bit(!self.unsure.is_empty(), 4)
            | bit(!self.freed.is_empty(), 5)
            | bit(self.durable.keys().any(|e| e.cell == self.cell), 6)
            | bit(self.forked, 7)
            | bit(self.is_ephemeral(), 8)
            | bit(self.ephemeral.as_ref().is_some_and(|e| e.migrating_to.is_some()), 9)
            | bit(self.ephemeral.as_ref().is_some_and(|e| e.promotion_prepared), 10)
            | bit(self.guest_open, 11)
            | bit(!self.versions.is_empty(), 12)
            | bit(self.deleted, 13)
            | (u32::from(self.moves.min(3)) << 14)
            | (u32::from(self.kind as u8) << 16);
        CellAbstractState { bits, wal_phase: self.wal.phase }
    }

    /// `owner` took the cell at `token`.
    pub fn taken(&mut self, owner: u8, token: u64) {
        self.owner = owner;
        self.closing_refused = false;
        self.needs_reopen = false;
        self.wal.log_unsynced = false;
        self.fenced(token);
    }

    /// The cell is at `token`, taken or placed: what still comes with an older one is refused.
    pub fn fenced(&mut self, token: u64) {
        self.token = token;
        self.wal.forced_take_in_flight = false;
    }

    /// A take that was to drop the WAL was given up on, and may yet land.
    pub fn forced_take_timed_out(&mut self) {
        self.demote_wal_to_unsure();
        self.wal.declared_lost = true;
        self.wal.phase = WalPhase::DeclaredLost;
        self.wal.forced_take_in_flight = true;
    }

    /// Whether what this cell's WAL alone holds may be dropped, as asked, at any moment.
    fn wal_may_be_dropped(&self) -> bool {
        self.is_wal() && self.wal.forced_take_in_flight
    }

    /// The write of `extent` was acknowledged by a commit of `commit`.
    pub fn write_acknowledged(&mut self, extent: ExtentId, spec: BlockSpec, commit: SimCommit) {
        self.next_seq = self.next_seq.max(extent.sequence + 1);
        self.uncommitted = false;
        if commit == SimCommit::Ordered && self.wal_may_be_dropped() {
            self.unsure.insert(extent, spec);
            return;
        }
        self.unsure.remove(&extent);
        match commit {
            SimCommit::Uploaded => {
                // Its sequence was another's perhaps, which a crash or a refused commit left unmade.
                self.freed.remove(&extent);
                self.ordered_freed.remove(&extent);
                self.wal_freed.remove(&extent);
                self.durable.insert(extent, spec);
            }
            SimCommit::Ordered if self.is_wal() => {
                self.wal_freed.remove(&extent);
                self.wal_durable.insert(extent, spec);
            }
            SimCommit::Ordered => {
                self.ordered_freed.remove(&extent);
                self.ordered_pending.insert(extent, spec);
            }
        }
    }

    /// The free of `extent` was acknowledged by a commit of `commit`. An `Ordered` one leaves the
    /// extent in `durable`, for losing the free brings the uploaded extent back.
    pub fn free_acknowledged(&mut self, extent: ExtentId, commit: SimCommit) {
        self.uncommitted = false;
        if commit == SimCommit::Ordered && self.wal_may_be_dropped() {
            self.free_interrupted(extent);
            return;
        }
        // A Peer WAL cell has extents in `ordered_pending` too: `settle` puts them there.
        self.wal_durable.remove(&extent);
        self.ordered_pending.remove(&extent);
        match commit {
            SimCommit::Uploaded => {
                self.durable.remove(&extent);
                self.unsure.remove(&extent);
                self.freed.insert(extent);
            }
            SimCommit::Ordered if self.is_wal() => {
                self.wal_freed.insert(extent);
            }
            SimCommit::Ordered => {
                self.ordered_freed.insert(extent);
            }
        }
    }

    /// The free of `extent` failed, or its commit did: it may have landed all the same.
    pub fn free_interrupted(&mut self, extent: ExtentId) {
        let held = [&mut self.durable, &mut self.wal_durable, &mut self.ordered_pending]
            .map(|extents| extents.remove(&extent));
        if let Some(spec) = held.into_iter().flatten().next() {
            self.unsure.insert(extent, spec);
        }
    }

    /// Settles `unsure` extents by what the live owner read. That proves an extent present or
    /// absent on that host, NOT that the cold bucket has it so: it goes into `ordered_pending` or
    /// `ordered_freed`, which later reads on this host check, and which a crash that loses the
    /// disk before the upload demotes back to `unsure`.
    pub fn settle(&mut self, present: Vec<(ExtentId, BlockSpec)>, absent: Vec<ExtentId>) {
        if self.wal_may_be_dropped() || self.uncommitted {
            return;
        }
        for (extent, spec) in present {
            self.unsure.remove(&extent);
            self.ordered_freed.remove(&extent);
            self.ordered_pending.insert(extent, spec);
        }
        for extent in absent {
            self.unsure.remove(&extent);
            self.ordered_pending.remove(&extent);
            self.ordered_freed.insert(extent);
        }
    }

    /// Promote all `ordered_pending` and `wal_durable` extents to cold-storage `durable`
    /// (after `Commit::Uploaded`, `SyncCell`, `MakeVersion`, or `PromoteEphemeral`).
    pub fn promote_all_to_cold(&mut self) {
        self.head_durable = true;
        for (extent, spec) in std::mem::take(&mut self.wal_durable) {
            self.freed.remove(&extent);
            self.unsure.remove(&extent);
            self.durable.insert(extent, spec);
        }
        for extent in std::mem::take(&mut self.wal_freed) {
            self.durable.remove(&extent);
            self.unsure.remove(&extent);
            self.freed.insert(extent);
        }
        for (extent, spec) in std::mem::take(&mut self.ordered_pending) {
            self.freed.remove(&extent);
            self.unsure.remove(&extent);
            self.durable.insert(extent, spec);
        }
        for extent in std::mem::take(&mut self.ordered_freed) {
            self.durable.remove(&extent);
            self.unsure.remove(&extent);
            self.freed.insert(extent);
        }
        self.wal.wal_held_expected = false;
    }

    /// Demote non-WAL `ordered_pending`/`ordered_freed` to `unsure` (e.g., on host crash or
    /// un-synced cross-host takeover). Notice `wal_durable` is NOT demoted here — Peer WAL
    /// guarantees survival across single-host crash + local NVMe loss!
    pub fn demote_ordered_to_unsure(&mut self) {
        for (extent, spec) in std::mem::take(&mut self.ordered_pending) {
            self.unsure.insert(extent, spec);
        }
        for extent in std::mem::take(&mut self.ordered_freed) {
            if let Some(prev) = self.durable.remove(&extent) {
                self.unsure.insert(extent, prev);
            } else if let Some(prev) = self.wal_durable.remove(&extent) {
                self.unsure.insert(extent, prev);
            }
        }
    }

    /// It is the host's still that crashed meanwhile, if one did.
    pub fn settle_crash(&mut self) {
        match self.crash.take() {
            Some(Crash::DiskLost) if self.is_ephemeral() => self.deleted = true,
            Some(_) => self.demote_ordered_to_unsure(),
            None => {}
        }
    }

    /// Demote `wal_durable` / `wal_freed` to `unsure` (ONLY permitted once writer and backup both lost
    /// power, or after explicit `DeclareWalLost`, `TakeCell(force_drop_wal: true)`, or when testing disabled WAL rules).
    pub fn demote_wal_to_unsure(&mut self) {
        for (extent, spec) in std::mem::take(&mut self.wal_durable) {
            self.unsure.insert(extent, spec);
        }
        for extent in std::mem::take(&mut self.wal_freed) {
            if let Some(prev) = self.durable.remove(&extent) {
                self.unsure.insert(extent, prev);
            }
        }
        self.wal.wal_held_expected = false;
    }

    /// Returns every extent currently guaranteed to be readable (cold + WAL + ordered if still on
    /// same live owner without crash).
    pub fn must_read_extents(&self, include_local_ordered: bool) -> BTreeMap<ExtentId, BlockSpec> {
        let mut expected = self.durable.clone();
        for (k, v) in &self.wal_durable {
            expected.insert(*k, *v);
        }
        for k in &self.wal_freed {
            expected.remove(k);
        }
        if include_local_ordered {
            for (k, v) in &self.ordered_pending {
                expected.insert(*k, *v);
            }
            for k in &self.ordered_freed {
                expected.remove(k);
            }
        }
        expected
    }

    /// Returns every extent currently guaranteed to be absent (`ENOENT`): freed, and not to be read
    /// by [`Self::must_read_extents`], which leaves out what is freed but still in `durable`.
    pub fn must_be_freed(&self, include_local_ordered: bool) -> BTreeSet<ExtentId> {
        let mut freed = self.freed.clone();
        for k in &self.wal_freed {
            freed.insert(*k);
        }
        if include_local_ordered {
            for k in &self.ordered_freed {
                freed.insert(*k);
            }
        }
        for k in self.must_read_extents(include_local_ordered).keys().chain(self.unsure.keys()) {
            freed.remove(k);
        }
        freed
    }
}

/// Top-level model of the simulated cluster across all cells, hosts, and open version readers.
#[derive(Clone, Debug, Default)]
pub struct ClusterModel {
    pub cells: Vec<CellModel>,
    pub readers: Vec<PinnedReader>,
    pub next_cell_id: u64,
    pub next_token: u64,
    /// Host ephemeral incarnations whose disks were destroyed (`CrashHost { lose_disk: true }`),
    /// available for `DecommissionHost`.
    pub lost_incarnations: Vec<(u8, u64)>,
    /// Per-host crashed state (`true` = down / stopped).
    pub host_down: Vec<bool>,
    /// Per-host disk-lost flag since last restart (for tracking double-loss Peer WAL).
    pub host_disk_lost: Vec<bool>,
}

impl ClusterModel {
    pub fn new(host_count: u8) -> Self {
        let n = usize::from(host_count);
        Self {
            cells: Vec::new(),
            readers: Vec::new(),
            next_cell_id: 1,
            next_token: 1,
            lost_incarnations: Vec::new(),
            host_down: vec![false; n],
            host_disk_lost: vec![false; n],
        }
    }

    pub fn alloc_cell_id(&mut self) -> u64 {
        let id = self.next_cell_id;
        self.next_cell_id += 1;
        id
    }

    pub fn alloc_token(&mut self) -> u64 {
        let tok = self.next_token;
        self.next_token += 1;
        tok
    }

    pub fn live_cell_indices(&self) -> Vec<usize> {
        self.cells.iter().enumerate().filter_map(|(i, c)| (!c.deleted).then_some(i)).collect()
    }

    pub fn pick_live_cell(&self, selector: u8) -> Option<usize> {
        let live = self.live_cell_indices();
        if live.is_empty() { None } else { Some(live[usize::from(selector) % live.len()]) }
    }

    pub fn pick_wal_cell(&self, selector: u8) -> Option<usize> {
        let wal: Vec<usize> = self
            .cells
            .iter()
            .enumerate()
            .filter_map(|(i, c)| (!c.deleted && c.is_wal()).then_some(i))
            .collect();
        if wal.is_empty() { None } else { Some(wal[usize::from(selector) % wal.len()]) }
    }

    pub fn pick_ephemeral_cell(&self, selector: u8) -> Option<usize> {
        let eph: Vec<usize> = self
            .cells
            .iter()
            .enumerate()
            .filter_map(|(i, c)| (!c.deleted && c.is_ephemeral()).then_some(i))
            .collect();
        if eph.is_empty() { None } else { Some(eph[usize::from(selector) % eph.len()]) }
    }

    pub fn down_host_count(&self) -> u8 {
        self.host_down.iter().filter(|&&d| d).count() as u8
    }

    fn host_idx(host: u8) -> usize {
        usize::from(host.saturating_sub(1))
    }

    /// Record a host crash (`Crash::DiskLost` wipes local NVMe/ephemeral data on `host`).
    pub fn on_host_crash(&mut self, host: u8, crash: Crash, ephemeral_incarnation: u64) {
        let lose_disk = crash == Crash::DiskLost;
        let h = Self::host_idx(host);
        if h < self.host_down.len() {
            self.host_down[h] = true;
            if lose_disk {
                self.host_disk_lost[h] = true;
                if ephemeral_incarnation != 0 {
                    self.lost_incarnations.push((host, ephemeral_incarnation));
                }
            }
        }
        // Drop pinned version readers on the crashed host.
        self.readers.retain(|r| r.host != host);

        for cell in &mut self.cells {
            if cell.deleted {
                continue;
            }
            // If `host` was this cell's attached Peer WAL backup, update Peer WAL phase.
            if cell.is_wal() && cell.wal.attached_backup == Some(host) {
                cell.wal.phase = WalPhase::BackupFailed;
                let owner_idx = Self::host_idx(cell.owner);
                let owner_disk_lost = self.host_disk_lost.get(owner_idx).copied().unwrap_or(false);
                if cell.owner == host || (cell.needs_reopen && owner_disk_lost) {
                    // Both writer local disk and backup are gone!
                    if !cell.wal_durable.is_empty() || !cell.wal_freed.is_empty() {
                        cell.wal.phase = WalPhase::DoubleLossHeld;
                        cell.wal.wal_held_expected = true;
                    }
                }
            }
            if cell.owner == host {
                cell.guest_open = false;
                let unanswered = cell.ephemeral.as_ref().is_some_and(|e| e.promotion_unanswered);
                let unknown = cell.moving || (lose_disk && unanswered);
                if unknown {
                    // Its new host has all of it, or the bucket: known once it is settled.
                    cell.crash = cell.crash.max(Some(crash));
                }
                // Closed before it was handed over, it lost nothing if it moved: unless its close
                // was waiting for the disk, and another hand-over moves what the crash left.
                if std::mem::take(&mut cell.closing_refused) || !cell.moving {
                    cell.demote_ordered_to_unsure();
                }
                if cell.is_ephemeral() {
                    // On a wiped disk it is lost for good, with no cold copy; on one kept, it is
                    // there once its host is up again, at what was durable.
                    cell.deleted = lose_disk && !unknown;
                    continue;
                }
                cell.needs_reopen = true;
                cell.wal.log_unsynced |= cell.is_wal() && crash >= Crash::PowerLost;
                if cell.is_wal() && lose_disk {
                    if !cell.wal_durable.is_empty() || !cell.wal_freed.is_empty() {
                        // A Peer WAL backup store is process-scoped: once the backup host crashed
                        // (`BackupFailed`), its old incarnation is permanently gone even if that
                        // host subsequently restarted with a fresh incarnation.
                        let backup_lost = cell.wal.phase == WalPhase::BackupFailed
                            || cell.wal.attached_backup.is_some_and(|b| {
                                let bi = Self::host_idx(b);
                                self.host_down.get(bi).copied().unwrap_or(false)
                                    || self.host_disk_lost.get(bi).copied().unwrap_or(false)
                            });
                        if backup_lost {
                            cell.wal.phase = WalPhase::DoubleLossHeld;
                            cell.wal.wal_held_expected = true;
                        } else {
                            cell.wal.phase = WalPhase::WriterLostLocal;
                        }
                    }
                }
            }
        }
    }

    /// Record a host restart (`disk_preserved = true` means local NVMe files survived).
    pub fn on_host_restart(&mut self, host: u8, disk_preserved: bool) {
        let h = Self::host_idx(host);
        if h < self.host_down.len() {
            self.host_down[h] = false;
            if disk_preserved {
                self.host_disk_lost[h] = false;
            }
        }
    }
}
