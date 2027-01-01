// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Unified linearizability and durability model for all cladefs cell modes (persistent `Ordered`,
//! Peer WAL `Fsync::Wal`, ephemeral + live migration, versions, forks, and pinned
//! `VersionReader`s).

use super::coverage_guards::{SimCellKind, SimCommit, SimFsync};
use super::logs::Logs;
use super::observer::{CellAbstractState, WalPhase};
use extent_device::ExtentId;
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
    /// True once a drop of it, by its ID, ended without a sure outcome.
    pub maybe_dropped: bool,
    /// How many versions its making kept, if it dropped the rest.
    pub keeps: Option<usize>,
    /// If a making may have dropped it, the versions gone before the first that may have.
    pub maybe_pruned: Option<BTreeSet<u64>>,
}

impl VersionSnapshot {
    /// Whether its cell's head names it, for all its manager was told.
    fn surely_there(&self) -> bool {
        !self.dropped && !self.maybe_dropped && self.maybe_pruned.is_none()
    }

    /// Whether its manager asked for its drop by its ID, or a making surely dropped it.
    fn told_to_go(&self) -> bool {
        self.dropped || self.maybe_dropped
    }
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

/// A call that ends a cell for good. A shredding outranks a deletion: asked again, it settles both.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Ending {
    Delete,
    Shred,
}

/// Whether a host's copy of a cell is a public base, for all its manager was told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Publicness {
    No,
    /// Its making ended without a sure outcome: the marker may be there.
    Maybe,
    Yes,
}

impl Publicness {
    /// What it is once its marker, if there, may be gone.
    fn doubted(self) -> Self {
        match self {
            Self::No => Self::No,
            Self::Maybe | Self::Yes => Self::Maybe,
        }
    }
}

/// Ephemeral-cell lifecycle state tracked alongside [`CellModel`].
#[derive(Clone, Debug)]
pub struct EphemeralModel {
    /// Host ephemeral incarnation (`GetStatsResponse.incarnation`) that owns local state.
    pub owner_incarnation: u64,
}

/// An extent whose fate a read of its cell's owner told ([`CellModel::settle`]).
#[derive(Clone, Copy, Debug)]
pub struct Settled {
    pub spec: BlockSpec,
    /// Whether the read found it.
    pub there: bool,
}

/// What a hand-over copies of its cell's files, whatever becomes of its source since.
#[derive(Clone, Debug)]
pub struct Moving {
    /// Whether the destination's copy is a public base, as the source's was when it was copied.
    pub public: Publicness,
    /// The extents its log may hold commits of ([`Logs::of`]).
    pub log: BTreeSet<ExtentId>,
}

/// Peer WAL lifecycle state tracked for `SimFsync::Wal` cells.
#[derive(Clone, Debug)]
pub struct WalModel<Incarnation> {
    pub phase: WalPhase,
    /// Backup host index observed as attached (`head.wal_peer`), if known.
    pub attached_backup: Option<u8>,
    /// Backup host boot ID (or legacy UUIDv7) observed as attached, if known.
    pub attached_incarnation: Option<Incarnation>,
    /// True once its backup was declared lost while its owner, up since it opened the cell, holds
    /// all it told in its own files: they are kept as long as those files are, and the cell stays.
    pub sole_copy: bool,
    /// True when the writer lost local disk AND the attached backup is down/lost, meaning normal
    /// `TakeCell(force_drop_wal: false)` must refuse with `WalHeld` until backup returns or
    /// `DeclareWalLost` is invoked.
    pub wal_held_expected: bool,
    /// True from a `TakeCell(force_drop_wal: true)` that ended without a sure outcome until a later
    /// take or placement succeeds.
    /// That take may still land, and drops then whatever the WAL alone holds, writes acknowledged
    /// after it was given up included; a later token fences it off.
    pub forced_take_in_flight: bool,
}

impl<Incarnation> Default for WalModel<Incarnation> {
    fn default() -> Self {
        Self {
            phase: WalPhase::NotWal,
            attached_backup: None,
            attached_incarnation: None,
            sole_copy: false,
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

/// Model of one cell's linearizable & durable state across hosts, faults, crashes, Peer WAL
/// replication/failover, ephemeral migrations, versions, and forks.
#[derive(Clone, Debug)]
pub struct CellModel<Incarnation> {
    pub cell: u64,
    pub tenant: u64,
    pub kind: SimCellKind,
    pub fsync: SimFsync,
    pub capacity: u64,
    pub owner: u8,
    pub token: u64,
    pub next_seq: u64,
    /// True once cold storage has a durable head (`Commit::Uploaded`, `SyncCell`, `MakeVersion`,
    /// or observed bucket head).
    pub head_durable: bool,
    /// Set when the cell is ephemeral, which it stays for good.
    pub ephemeral: Option<EphemeralModel>,
    /// True after the owning host crashed/restarted and the cell must be taken/reopened.
    pub needs_reopen: bool,
    /// True if the owner's disk was lost since it took the cell: its local files are gone.
    pub disk_lost: bool,
    /// True once a guest opened the cell on its owner, which has been up since: what the Peer WAL
    /// kept of it, that opening recovered into its owner's files.
    pub opened_by_owner: bool,
    /// True once initialized as a `CLADEBLK` block image (mutually exclusive with raw-extent
    /// `GuestWriteCommit` / `GuestFreeCommit`).
    pub block_image: bool,
    /// True while its owner was placed on a copy the cell may have moved on from, and no guest
    /// opened it since: the opening may be refused as stale, which its placing did not say.
    pub on_left_copy: bool,
    /// True once a take or a drop ended without a sure outcome: another host, or another token, may
    /// hold the cell now, or its files be gone. Cleared as a take or a hand-over succeeds. A
    /// hand-over under way says so by itself ([`Self::is_moving`]), so that ending it in the source's
    /// favour leaves this doubt as it is (board 19981).
    pub contested: bool,
    /// The tokens it was asked to be taken at, or placed: any that got no answer, or a refusal, may
    /// have landed, or land yet.
    pub takes_asked: BTreeSet<u64>,
    /// While a hand-over of it isn't settled, so that the source has it, or the destination.
    pub moving: Option<Moving>,
    /// The worst crash of its host's since a hand-over of it left its place unknown.
    pub crash: Option<Crash>,
    /// True from its closing with its host's disk in trouble, or the disk's going as it may be
    /// closing, until it is opened again: its close may wait for the disk still, its last commits in
    /// its daemon's memory alone.
    pub closing_refused: bool,
    /// True from a commit of the guest that has it open failing until one succeeds, or another guest
    /// opens it: that guest reads what it wrote, which its close drops if it was never committed.
    pub uncommitted: bool,
    /// True once a deletion or a shredding ended without a sure outcome.
    pub maybe_deleted: bool,
    /// The deletion or the shredding that gave no answer, if any did: its host goes on with it, so
    /// that it may land at any moment, until asked again and answered.
    pub ending: Option<Ending>,
    /// True if the last commit was told uploaded with nothing written, freed or failed since: a
    /// fresh daemon finds the cell as its owner has it.
    pub at_rest: bool,
    /// True if the cell has been permanently deleted or shredded, or went with its host's disk
    /// (`lost`): no op picks it again.
    pub deleted: bool,
    /// True if the cell, ephemeral, went with its host's disk: nothing was told to delete it, so
    /// its head stays until its host is decommissioned.
    pub lost: bool,
    /// True while the capacity the model holds is what its owner told: not once it moved, its owner
    /// died, or its setting gave no answer.
    pub capacity_told: bool,
    /// True if the cell was shredded (cryptographically erased; reads must fail).
    pub shredded: bool,
    /// The host that acknowledged `ShredCell` (so its local KMS already forgot the cell).
    pub shredded_by: Option<u8>,
    /// True if a `ShredCell` call returned an error (not `EBUSY`) where `keys::shred` may have
    /// landed on the bucket while `events::publish` did not complete.
    pub shred_unsure: bool,
    /// The hosts whose copy of the cell is a public base, or may be: a file of each copy's own says
    /// so, which a copy the cell left keeps until it is dropped, and has when the cell is placed on
    /// it again (board 19988). [`Self::public`] is its owner's.
    public_on: BTreeMap<u8, Publicness>,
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
    /// Extents freed via `Commit::Ordered` on a `SimFsync::Wal` cell, as they were.
    pub wal_freed: BTreeMap<ExtentId, BlockSpec>,
    /// Extents written with `Commit::Ordered` on `SimFsync::Ordered` or ephemeral since last sync.
    pub ordered_pending: BTreeMap<ExtentId, BlockSpec>,
    /// Extents freed with `Commit::Ordered` on `SimFsync::Ordered` or ephemeral since last sync, as
    /// they were.
    pub ordered_freed: BTreeMap<ExtentId, BlockSpec>,
    /// Extents that were `unsure` until a read of the owner told: so on that host, until the cell
    /// moves, its host dies, or [`Self::promote_all_to_cold`] finds them so for good.
    pub settled: BTreeMap<ExtentId, Settled>,
    /// What a read settled last of each extent, there or not, whatever became of it since.
    pub last_settled: BTreeMap<ExtentId, bool>,
    /// What its hosts' logs and its Peer WAL may hold that the bucket lacks, and may bring back
    /// whatever the hosts between read.
    pub logs: Logs,
    /// True once a commit that changed the cell was told on its owner, or on the one that handed it
    /// over to it, since that took it: in the bucket, it ends every other host's log.
    pub changed_by_owner: bool,
    /// Extents whose write or free was interrupted by error, crash, forced takeover, or rival race:
    /// allowed to read either exact `BlockSpec::bytes()` or `ENOENT`, NEVER corrupted bytes.
    pub unsure: BTreeMap<ExtentId, BlockSpec>,
    /// Peer WAL state for `SimFsync::Wal` cells.
    pub wal: WalModel<Incarnation>,
    /// Point-in-time versions created via `MakeVersion`.
    pub versions: Vec<VersionSnapshot>,
    /// How many versions its head may name besides: makings that ended without a sure outcome.
    pub unseen_versions: usize,
    /// How many versions those makings kept, of those that dropped the rest.
    pub unseen_keeps: BTreeSet<usize>,
    /// By host, the fewest versions that a making asked of it which gave no answer keeps, if any
    /// drops the rest: it may be made yet, after others told made since, until its daemon ends.
    pub late_keeps: BTreeMap<u8, usize>,
    /// Hosts where a `DropCell` asked of this cell gave no answer: it names no plan or token, so it
    /// may still drop a copy on that host (including one moved or taken there since) until that
    /// host's daemon ends (`docs/operating.md`).
    pub late_drops: BTreeSet<u8>,
    /// True if forked from another cell's version.
    pub forked: bool,
    /// Number of host moves (`TakeCell` / `HandoverCell`).
    pub moves: u8,
    /// Older ownership tokens (used by `StaleManagerAsk` to test fencing).
    pub stale_tokens: Vec<u64>,
}

/// How many versions a making told `keep_last` keeps, if it drops the rest.
fn window(keep_last: u8) -> Option<usize> {
    (keep_last > 0).then_some(usize::from(keep_last))
}

impl<Incarnation> CellModel<Incarnation> {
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
            ephemeral: ephemeral_incarnation
                .map(|owner_incarnation| EphemeralModel { owner_incarnation }),
            needs_reopen: false,
            disk_lost: false,
            opened_by_owner: false,
            block_image: false,
            on_left_copy: false,
            contested: false,
            takes_asked: BTreeSet::new(),
            moving: None,
            crash: None,
            closing_refused: false,
            uncommitted: false,
            maybe_deleted: false,
            ending: None,
            at_rest: false,
            deleted: false,
            lost: false,
            capacity_told: true,
            shredded: false,
            shredded_by: None,
            shred_unsure: false,
            public_on: BTreeMap::new(),
            guest_open: false,
            durable: BTreeMap::new(),
            freed: BTreeSet::new(),
            wal_durable: BTreeMap::new(),
            wal_freed: BTreeMap::new(),
            ordered_pending: BTreeMap::new(),
            ordered_freed: BTreeMap::new(),
            settled: BTreeMap::new(),
            last_settled: BTreeMap::new(),
            logs: Logs::new(owner),
            changed_by_owner: false,
            unsure: BTreeMap::new(),
            wal,
            versions: Vec::new(),
            unseen_versions: 0,
            unseen_keeps: BTreeSet::new(),
            late_keeps: BTreeMap::new(),
            late_drops: BTreeSet::new(),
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
        child_model.block_image = self.block_image;
        // Its capacity is the version's, which the parent may have outgrown since.
        child_model.capacity_told = false;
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
            maybe_dropped: false,
            keeps: None,
            maybe_pruned: None,
        }
    }

    /// Compact abstract protocol state for `StateTrace` novelty tracking.
    pub fn abstract_state(&self) -> CellAbstractState {
        let bit = |set: bool, at: u32| u32::from(set) << at;
        let bits = bit(self.head_durable, 0)
            | bit(self.needs_reopen, 1)
            | bit(self.local_dirty() > 0, 2)
            | bit(!self.wal_durable.is_empty() || !self.wal_freed.is_empty(), 3)
            | bit(!self.unsure.is_empty(), 4)
            | bit(!self.freed.is_empty(), 5)
            | bit(self.durable.keys().any(|e| e.cell == self.cell), 6)
            | bit(self.forked, 7)
            | bit(self.is_ephemeral(), 8)
            | bit(self.is_moving(), 9)
            | bit(self.guest_open, 10)
            | bit(!self.versions.is_empty(), 11)
            | bit(self.deleted, 12)
            | (u32::from(self.moves.min(3)) << 13)
            | (u32::from(self.kind as u8) << 15);
        CellAbstractState { bits, wal_phase: self.wal.phase }
    }

    /// How many extents only the owner's files are known to have as they are.
    pub fn local_dirty(&self) -> usize {
        self.ordered_pending.len() + self.ordered_freed.len() + self.settled.len()
    }

    /// The cell is at `token`, taken or placed: what still comes with an older one is refused.
    pub fn fenced(&mut self, token: u64) {
        self.token = token;
        self.wal.forced_take_in_flight = false;
    }

    /// A take that was to drop the WAL ended without a sure outcome: it did, or may yet.
    pub fn forced_take_unsure(&mut self) {
        self.wal_dropped();
        self.wal.forced_take_in_flight = true;
    }

    /// Whether what this cell's WAL alone holds may be dropped, as asked, at any moment.
    fn wal_may_be_dropped(&self) -> bool {
        self.is_wal() && self.wal.forced_take_in_flight
    }

    /// Whether an unanswered `DropCell` on the current owner may still drop its local copy at any
    /// moment (`docs/operating.md`).
    fn copy_may_be_dropped(&self) -> bool {
        self.late_drops.contains(&self.owner)
    }

    /// The write of `extent` was acknowledged by a commit of `commit`.
    pub fn write_acknowledged(&mut self, extent: ExtentId, spec: BlockSpec, commit: SimCommit) {
        self.next_seq = self.next_seq.max(extent.sequence + 1);
        self.uncommitted = false;
        self.committed(extent);
        if commit == SimCommit::Ordered && self.wal_may_be_dropped() {
            self.unsure.insert(extent, spec);
            return;
        }
        self.changed_by_owner = true;
        self.unsure.remove(&extent);
        // Its sequence was another's perhaps, which a crash or a refused commit left unmade.
        self.settled.remove(&extent);
        self.last_settled.remove(&extent);
        match commit {
            SimCommit::Uploaded => {
                self.logs.uploaded(self.owner, extent);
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
        self.committed(extent);
        // One freed before changes nothing.
        let held = self.must_read_extents(true).remove(&extent);
        self.changed_by_owner |= held.is_some();
        self.wal_durable.remove(&extent);
        self.ordered_pending.remove(&extent);
        self.settled.remove(&extent);
        match commit {
            SimCommit::Uploaded => {
                self.logs.uploaded(self.owner, extent);
                self.durable.remove(&extent);
                self.unsure.remove(&extent);
                self.freed.insert(extent);
            }
            SimCommit::Ordered if self.is_wal() => self.wal_freed.extend(held.map(|s| (extent, s))),
            SimCommit::Ordered => self.ordered_freed.extend(held.map(|s| (extent, s))),
        }
    }

    /// The free of `extent` failed, or its commit did: it may have landed all the same.
    pub fn free_interrupted(&mut self, extent: ExtentId) {
        self.committed(extent);
        let held = [&mut self.durable, &mut self.wal_durable, &mut self.ordered_pending]
            .map(|extents| extents.remove(&extent));
        let settled = self.settled.remove(&extent).map(|settled| settled.spec);
        if let Some(spec) = held.into_iter().flatten().next().or(settled) {
            self.unsure.insert(extent, spec);
        }
    }

    /// A commit that wrote or freed `extent` may have landed on its owner.
    fn committed(&mut self, extent: ExtentId) {
        self.logs.committed(self.owner, extent, self.is_wal());
    }

    /// Settles `unsure` extents by what the live owner read. That proves an extent present or
    /// absent on that host, NOT that the cold bucket has it so, nor that no other host's log says
    /// otherwise: later reads on this host check it, a crash that loses the disk before the upload
    /// or a move demotes it back to `unsure`, and an upload seals it only once no other host's log
    /// may hold a commit of it.
    /// Whether any reads otherwise than when it was settled last: a log left went on.
    pub fn settle(&mut self, present: Vec<(ExtentId, BlockSpec)>, absent: Vec<ExtentId>) -> bool {
        if self.wal_may_be_dropped() || self.uncommitted {
            return false;
        }
        let mut turned = false;
        let present = present.into_iter().map(|(extent, _)| (extent, true));
        for (extent, there) in present.chain(absent.into_iter().map(|extent| (extent, false))) {
            if let Some(spec) = self.unsure.remove(&extent) {
                self.settled.insert(extent, Settled { spec, there });
                turned |= self.last_settled.insert(extent, there).is_some_and(|last| last != there);
            }
        }
        turned
    }

    /// Promote all `ordered_pending` and `wal_durable` extents to cold-storage `durable`
    /// (after `Commit::Uploaded`, `SyncCell` or `MakeVersion`), and with them what reads settled, but
    /// for what a host the cell left may bring back from its log yet. Whether anything a read
    /// settled is so for good now.
    pub fn promote_all_to_cold(&mut self) -> bool {
        self.head_durable = true;
        let mut written = std::mem::take(&mut self.wal_durable);
        written.append(&mut self.ordered_pending);
        let mut freed = std::mem::take(&mut self.wal_freed);
        freed.append(&mut self.ordered_freed);
        if std::mem::take(&mut self.changed_by_owner) {
            self.logs.end_all_but(self.owner);
        }
        let settled = std::mem::take(&mut self.settled);
        let before = settled.len();
        for (extent, settled) in settled {
            match settled.there {
                _ if self.logs.left(self.owner, extent) => {
                    self.settled.insert(extent, settled).map(drop)
                }
                true => written.insert(extent, settled.spec).map(drop),
                false => freed.insert(extent, settled.spec).map(drop),
            };
        }
        let sealed = self.settled.len() < before;
        for extent in written.keys().chain(freed.keys()) {
            self.logs.uploaded(self.owner, *extent);
        }
        for (extent, spec) in written {
            self.freed.remove(&extent);
            self.unsure.remove(&extent);
            self.durable.insert(extent, spec);
        }
        for extent in freed.into_keys() {
            self.durable.remove(&extent);
            self.unsure.remove(&extent);
            self.freed.insert(extent);
        }
        (self.wal.wal_held_expected, self.wal.sole_copy) = (false, false);
        self.at_rest = self.unsure.is_empty();
        sealed
    }

    /// The host whose disk has the cell drained, and said that the bucket has all it answered for.
    pub fn drained(&mut self) {
        self.closing_refused = false;
        // A cell it made and nobody wrote may have no head yet (doc-33 "Cells made off the bucket
        // path").
        let head_durable = self.told_durable()
            || !(self.ordered_pending.is_empty() && self.ordered_freed.is_empty());
        self.promote_all_to_cold();
        self.head_durable = head_durable;
    }

    /// A commit of `commit` was acknowledged, and with it every commit before it.
    pub fn commit_acknowledged(&mut self, commit: SimCommit) {
        match commit {
            SimCommit::Uploaded => {
                self.promote_all_to_cold();
            }
            // Acknowledged with its backup gone, a commit is in the bucket, or with a new backup, which
            // the head names only once the bucket has all before it.
            SimCommit::Ordered => self.wal.sole_copy = false,
        }
    }

    /// Whether anything told of the cell makes it durable: a commit uploaded, or one a backup
    /// peer keeps. Until then a host lost may lose the cell whole (doc-33 "Cells made off the
    /// bucket path").
    pub fn told_durable(&self) -> bool {
        self.head_durable || !self.wal_durable.is_empty() || !self.wal_freed.is_empty()
    }

    /// The cell taken on `owner`, with `token`, its Peer WAL dropped as told if `force_drop_wal`.
    pub fn taken(&mut self, owner: u8, token: u64, force_drop_wal: bool) {
        if force_drop_wal {
            self.wal_dropped();
            self.logs.taken_without_wal(owner);
        } else {
            self.logs.taken(owner);
        }
        if self.owner != owner {
            self.stale_tokens.push(self.token);
            self.moves = self.moves.saturating_add(1);
            self.demote_ordered_to_unsure();
            self.owner_files_left();
            self.changed_by_owner = false;
        }
        self.capacity_told &= self.owner == owner && !self.needs_reopen;
        self.owner = owner;
        self.fenced(token);
        self.needs_reopen = false;
        self.contested = false;
        self.disk_lost = false;
        self.closing_refused = false;
        if self.copy_may_be_dropped() {
            self.maybe_dropped();
        }
    }

    /// Whether its owner has it for sure, by the token the model has: no other host may, nor may
    /// its files be gone.
    pub fn surely_its_owners(&self) -> bool {
        !self.contested && !self.is_moving()
    }

    pub fn is_moving(&self) -> bool {
        self.moving.is_some()
    }

    /// A hand-over of it is asked for.
    pub fn begins_to_move(&mut self) {
        self.moving = Some(Moving { public: self.public(), log: self.logs.of(self.owner) });
    }

    /// The cell's drop from its host ended without a sure outcome: its local files may be gone.
    pub fn maybe_dropped(&mut self) {
        self.contested = true;
        self.copy_in_doubt(self.owner);
        self.files_left();
    }

    /// A `DropCell` asked of `host` gave no answer: it names no plan or token, so it may still
    /// remove a copy of this cell on `host` (even one taken or handed over there later) until
    /// `host`'s daemon ends (`docs/operating.md`). While a guest holds the cell open on `host`,
    /// `hold_for_removal` excludes `DropCell` until [`Self::guest_released`].
    pub fn drop_unanswered(&mut self, host: u8) {
        self.late_drops.insert(host);
        self.copy_in_doubt(host);
        if host == self.owner && !self.guest_open {
            self.maybe_dropped();
        }
    }

    /// The last guest holding this cell on `host` released it: if an unanswered `DropCell` is still
    /// in flight on `host`, it can now acquire `hold_for_removal` and drop the local copy.
    pub fn guest_released(&mut self, host: u8) {
        if host == self.owner && self.copy_may_be_dropped() {
            self.maybe_dropped();
        }
    }

    /// The cell's files are gone from its host, as with the host's disk.
    pub fn dropped(&mut self) {
        self.copy_gone(self.owner);
        self.files_left();
    }

    /// Whether its owner's copy is a public base, which opens to no writer.
    pub fn public(&self) -> Publicness {
        self.public_on.get(&self.owner).copied().unwrap_or(Publicness::No)
    }

    /// Its owner's copy is a public base.
    pub fn made_public(&mut self) {
        self.public_on.insert(self.owner, Publicness::Yes);
        self.moves_as_either(Publicness::No);
    }

    /// `host` has no copy of the cell from before now, neither its log nor its public base's marker:
    /// what it has, if any, was made since.
    pub fn copy_gone(&mut self, host: u8) {
        self.public_on.remove(&host);
        self.logs.dropped(host);
    }

    /// The files of `host`'s copy may be gone, each for itself.
    pub fn copy_in_doubt(&mut self, host: u8) {
        if let Some(public) = self.public_on.get_mut(&host) {
            *public = public.doubted();
        }
        if host == self.owner {
            self.moves_as_either(Publicness::Yes);
        }
    }

    /// Its owner's copy, `before` until now, may be a public base or not from now on: a hand-over
    /// under way may copy it as it was, or as it is.
    fn moves_as_either(&mut self, before: Publicness) {
        if let Some(moving) = self.moving.as_mut().filter(|moving| moving.public == before) {
            moving.public = Publicness::Maybe;
        }
    }

    /// Its owner goes on from its files no more, if it has them still.
    fn files_left(&mut self) {
        self.disk_lost = true;
        self.demote_ordered_to_unsure();
        self.owner_files_left();
    }

    /// The files its owner had it open in are no longer what it goes on from: what they alone held
    /// may be gone.
    pub fn owner_files_left(&mut self) {
        self.opened_by_owner = false;
        if self.wal.sole_copy {
            self.demote_wal_to_unsure();
        }
    }

    /// Its backup was declared lost: what it was told of its WAL is kept by its owner's files, if
    /// they surely have it, or may be gone.
    pub fn backup_declared_lost(&mut self) {
        match self.opened_by_owner {
            true => self.wal.sole_copy = true,
            false => self.demote_wal_to_unsure(),
        }
        self.wal.wal_held_expected = false;
        self.wal.phase = WalPhase::DeclaredLost;
    }

    /// Its WAL was dropped by a take told to, or may be yet by one ([`Self::forced_take_unsure`]).
    fn wal_dropped(&mut self) {
        self.demote_wal_to_unsure();
        self.wal.phase = WalPhase::DeclaredLost;
    }

    /// The commit of `written` ended without a sure outcome.
    pub fn maybe_written(&mut self, written: Vec<(ExtentId, BlockSpec)>) {
        for (extent, _) in &written {
            self.committed(*extent);
        }
        self.unsure.extend(written);
    }

    /// `ending`, asked of the cell's owner, gave no answer.
    pub fn ending_unanswered(&mut self, ending: Ending) {
        self.deletion_unsure();
        self.ending = self.ending.max(Some(ending));
    }

    /// Its making a public base ended without a sure outcome.
    pub fn maybe_made_public(&mut self) {
        self.public_on.entry(self.owner).or_insert(Publicness::Maybe);
        self.moves_as_either(Publicness::No);
    }

    /// A deletion of it was refused past its beginning, or got no answer: it may have ended the
    /// cell, or do so yet, and had it close without the last commits that its disk refused.
    pub fn deletion_unsure(&mut self) {
        self.maybe_deleted = true;
        self.demote_ordered_to_unsure();
    }

    /// A plan moved it to `host`, at `token`, with all its files; `since` is the worst crash of that
    /// host's since it was asked to.
    pub fn handed_over(&mut self, host: u8, token: u64, since: Option<Crash>) {
        self.stale_tokens.push(self.token);
        self.copy_gone(host);
        // Its marker is one of the files, and so is its log. What a copy that came after the disk's
        // loss has isn't known.
        let Moving { public, log } = self.moving.take().expect("a cell handed over was moving");
        let public = if since == Some(Crash::DiskLost) { public.doubted() } else { public };
        if public != Publicness::No {
            self.public_on.insert(host, public);
        }
        self.logs.handed(host, log);
        self.owner = host;
        self.fenced(token);
        self.moves = self.moves.saturating_add(1);
        // What its source lost since, crashing, the copy has.
        (self.crash, self.closing_refused, self.contested) = (None, false, false);
        self.opened_by_owner = false;
        self.crashed_since(since);
        if self.copy_may_be_dropped() {
            self.maybe_dropped();
        }
    }

    /// It was taken on `host`, at `token`, from under its hand-over there, whose source's files stay
    /// behind; `since` is the worst crash of that host's since.
    pub fn taken_beside(&mut self, host: u8, token: u64, since: Option<Crash>) {
        self.copy_gone(host);
        self.on_left_copy = false;
        self.taken(host, token, false);
        (self.moving, self.crash) = (None, None);
        self.crashed_since(since);
        if self.copy_may_be_dropped() {
            self.maybe_dropped();
        }
    }

    /// Its owner, which has it since a moment ago, crashed as `since` says, if it did.
    fn crashed_since(&mut self, since: Option<Crash>) {
        self.needs_reopen = since.is_some();
        self.disk_lost = since == Some(Crash::DiskLost);
        if since.is_some() {
            self.changed_by_owner = false;
            self.capacity_told = false;
            self.demote_ordered_to_unsure();
            self.owner_files_left();
        }
    }

    /// The ephemeral cell was handed over to `host`, whose incarnation is `incarnation`: whole, and
    /// on its disk.
    pub fn ephemeral_handed_over(&mut self, host: u8, incarnation: u64) {
        // Its source has it no more, and no host takes it.
        let moving = self.moving.take();
        let log = moving.map_or_else(|| self.logs.of(self.owner), |moving| moving.log);
        self.logs.handed(host, log);
        self.owner = host;
        self.logs.end_all_but(host);
        self.moves = self.moves.saturating_add(1);
        // What its source lost since, crashing, the copy has.
        (self.crash, self.closing_refused, self.needs_reopen) = (None, false, false);
        self.opened_by_owner = false;
        self.promote_all_to_cold();
        if let Some(ephemeral) = self.ephemeral.as_mut() {
            ephemeral.owner_incarnation = incarnation;
        }
    }

    /// The ephemeral cell went with its host's disk.
    pub fn lost_with_its_disk(&mut self) {
        (self.deleted, self.lost) = (true, true);
    }

    /// It didn't: its target had a whole copy by then.
    pub fn moved_from_a_lost_disk(&mut self) {
        (self.deleted, self.lost) = (false, false);
    }

    /// It is the host's still that crashed meanwhile, if one did.
    pub fn settle_crash(&mut self) {
        match self.crash.take() {
            Some(Crash::DiskLost) if self.is_ephemeral() => self.lost_with_its_disk(),
            Some(_) => self.demote_ordered_to_unsure(),
            None => {}
        }
    }

    /// Version `id` was made of all it holds, uploaded, and the last `keep` were kept, if not 0.
    /// Whether anything a read settled is so for good now.
    pub fn version_made(&mut self, id: u64, keep: u8) -> bool {
        // A version is a commit of its own, whether the guest changed anything or not.
        self.changed_by_owner = true;
        let sealed = self.promote_all_to_cold();
        let made = VersionSnapshot { keeps: window(keep), ..self.snapshot_version(id) };
        self.versions.push(made);
        self.kept_last(window(keep), None);
        sealed
    }

    /// A version's making that keeps the last `keep`, if not 0, was refused: it may be made all the
    /// same, but no later than now.
    pub fn version_maybe_made(&mut self, keep: u8) {
        self.unseen_versions += 1;
        self.unseen_keeps.extend(window(keep));
        self.kept_last(None, window(keep));
    }

    /// A version's making that keeps the last `keep`, if not 0, gave no answer: it may be made at
    /// any time from now on, and drop versions told made after it was asked for (board 20058).
    pub fn version_unanswered(&mut self, keep: u8) {
        if let Some(keep) = window(keep) {
            let late = self.late_keeps.entry(self.owner).or_insert(keep);
            *late = keep.min(*late);
        }
        self.version_maybe_made(keep);
    }

    /// A version was made, keeping the last `surely` if given, or perhaps, keeping the last
    /// `perhaps`: one with as many newer ones in the head, as it was before, went. An unseen one may
    /// be newer than any, and drop as many as it was told to.
    fn kept_last(&mut self, surely: Option<usize>, perhaps: Option<usize>) {
        let late = self.late_keeps.get(&self.owner).copied();
        let perhaps = surely.into_iter().chain(perhaps).chain(late).min();
        let gone: BTreeSet<u64> =
            self.versions.iter().filter(|version| version.dropped).map(|gone| gone.id).collect();
        let (mut sure_newer, mut maybe_newer) = (0, self.unseen_versions);
        for version in self.versions.iter_mut().rev().filter(|v| !v.dropped) {
            let sure = version.surely_there();
            if surely.is_some_and(|keep| sure_newer >= keep) {
                version.dropped = true;
                (version.maybe_dropped, version.maybe_pruned) = (false, None);
            } else if perhaps.is_some_and(|keep| maybe_newer >= keep) {
                version.maybe_pruned.get_or_insert_with(|| gone.clone());
            }
            sure_newer += usize::from(sure);
            maybe_newer += 1;
        }
    }

    /// Why the cell's head can't name `named`, in this order and no more, if it can't.
    pub fn versions_unexplained(&self, named: &[u64]) -> Option<String> {
        let there = |version: &VersionSnapshot| named.contains(&version.id);
        if let Some(back) = self.versions.iter().find(|version| version.dropped && there(version)) {
            return Some(format!("version {} was dropped", back.id));
        }
        let lost = |version: &&VersionSnapshot| !there(version) && version.surely_there();
        if let Some(lost) = self.versions.iter().find(lost) {
            return Some(format!("nothing dropped version {}", lost.id));
        }
        // A making drops the oldest: none older than the newest it dropped is there.
        let pruned = |version: &VersionSnapshot| !there(version) && !version.told_to_go();
        let newest = self.versions.iter().rposition(pruned)?;
        let id = self.versions[newest].id;
        if let Some(older) = self.versions[..newest].iter().find(|version| there(version)) {
            return Some(format!("version {id} went before {}, older", older.id));
        }
        (!self.pruned_up_to(newest, named))
            .then(|| format!("no making that drops version {id} leaves those"))
    }

    /// Whether a making can have dropped version `newest`, by its index, and those older, and left
    /// `named`.
    ///
    /// The last that dropped any left just as many as it keeps, itself the newest. None of them went
    /// since, but by its ID, and what is newer was made later.
    fn pruned_up_to(&self, newest: usize, named: &[u64]) -> bool {
        let index = |id: u64| self.versions.iter().position(|version| version.id == id);
        let before = self.versions[newest].maybe_pruned.clone().unwrap_or_default();
        // How many of those older than version `end`, by its index, may have been left, and went.
        let went_since = |end: usize| {
            let since = self.versions.get(newest + 1..end).unwrap_or_default();
            let went = |version: &&VersionSnapshot| {
                !named.contains(&version.id)
                    && version.told_to_go()
                    && !before.contains(&version.id)
            };
            since.iter().filter(went).count()
        };
        let next_told =
            |at: usize| named[at..].iter().find_map(|&id| index(id)).unwrap_or(self.versions.len());
        // It is there: one its manager was told of, or one it wasn't, whose place says when.
        let there = named.iter().enumerate().any(|(at, &id)| {
            let left = at + 1;
            let fits = |keep: usize, end: usize| (left..=left + went_since(end)).contains(&keep);
            match index(id) {
                Some(told) => self.versions[told].keeps.is_some_and(|keep| fits(keep, told)),
                None => self.unseen_keeps.iter().any(|&keep| fits(keep, next_told(left))),
            }
        });
        // Or it went by its ID, from between two that are there.
        let gone = self.versions.iter().enumerate().skip(newest + 1).any(|(told, version)| {
            let Some(keep) = version.keeps.filter(|_| version.told_to_go()) else { return false };
            if named.contains(&version.id) || before.contains(&version.id) {
                return false;
            }
            let older = |&id: &u64| index(id).is_some_and(|at| at < told);
            let newer = |&id: &u64| index(id).is_some_and(|at| at > told);
            let fewest = named.iter().rposition(older).map_or(0, |at| at + 1);
            let most = named.iter().position(newer).unwrap_or(named.len());
            (fewest..=most + went_since(told + 1)).contains(&keep)
        });
        there || gone
    }

    /// Demote non-WAL `ordered_pending`/`ordered_freed`, and what a read settled, to `unsure` (e.g.,
    /// on host crash or un-synced cross-host takeover). Notice `wal_durable` is NOT demoted here —
    /// Peer WAL guarantees survival across single-host crash + local NVMe loss!
    pub fn demote_ordered_to_unsure(&mut self) {
        self.at_rest = false;
        if !self.is_wal() {
            self.changed_by_owner = false;
        }
        self.unsure.append(&mut self.ordered_pending);
        let settled = std::mem::take(&mut self.settled).into_iter();
        for (extent, spec) in settled
            .map(|(extent, settled)| (extent, settled.spec))
            .chain(std::mem::take(&mut self.ordered_freed))
        {
            self.durable.remove(&extent);
            self.unsure.insert(extent, spec);
        }
    }

    /// Demote `wal_durable` / `wal_freed` to `unsure` (ONLY permitted after explicit
    /// `DeclareWalLost`, `TakeCell(force_drop_wal: true)`, or when testing disabled WAL rules).
    pub fn demote_wal_to_unsure(&mut self) {
        self.at_rest = false;
        self.changed_by_owner = false;
        self.unsure.append(&mut self.wal_durable);
        for (extent, spec) in std::mem::take(&mut self.wal_freed) {
            self.durable.remove(&extent);
            self.unsure.insert(extent, spec);
        }
        (self.wal.wal_held_expected, self.wal.sole_copy) = (false, false);
    }

    /// Takes from the model what it knows of the extents of `cell`, shredded.
    pub fn forget_extents_of(&mut self, cell: u64) {
        for extents in [
            &mut self.durable,
            &mut self.wal_durable,
            &mut self.wal_freed,
            &mut self.ordered_pending,
            &mut self.ordered_freed,
            &mut self.unsure,
        ] {
            extents.retain(|extent, _| extent.cell != cell);
        }
        self.settled.retain(|extent, _| extent.cell != cell);
        self.logs.forget_extents_of(cell);
        for version in &mut self.versions {
            version.durable.retain(|extent, _| extent.cell != cell);
            version.unsure.retain(|extent, _| extent.cell != cell);
        }
    }

    /// Returns every extent currently guaranteed to be readable (cold + WAL + ordered if still on
    /// same live owner without crash).
    pub fn must_read_extents(&self, include_local_ordered: bool) -> BTreeMap<ExtentId, BlockSpec> {
        let mut expected = self.durable.clone();
        for (k, v) in &self.wal_durable {
            expected.insert(*k, *v);
        }
        for k in self.wal_freed.keys() {
            expected.remove(k);
        }
        if include_local_ordered {
            for (k, v) in &self.ordered_pending {
                expected.insert(*k, *v);
            }
            for k in self.ordered_freed.keys() {
                expected.remove(k);
            }
            for (k, settled) in &self.settled {
                match settled.there {
                    true => expected.insert(*k, settled.spec),
                    false => expected.remove(k),
                };
            }
        }
        expected
    }

    /// Returns every extent currently guaranteed to be absent (`ENOENT`): freed, and not to be read
    /// by [`Self::must_read_extents`], which leaves out what is freed but still in `durable`.
    pub fn must_be_freed(&self, include_local_ordered: bool) -> BTreeSet<ExtentId> {
        // A free since outdoes the write it frees, which `durable` holds until the free uploads.
        let mut freed = self.freed.clone();
        freed.extend(self.wal_freed.keys());
        if include_local_ordered {
            freed.extend(self.ordered_freed.keys());
            freed.extend(self.settled.iter().filter(|(_, settled)| !settled.there).map(|(k, _)| k));
        }
        for k in self.must_read_extents(include_local_ordered).keys().chain(self.unsure.keys()) {
            freed.remove(k);
        }
        freed
    }
}

/// Top-level model of the simulated cluster across all cells, hosts, and open version readers.
#[derive(Clone, Debug, Default)]
pub struct ClusterModel<Incarnation> {
    pub cells: Vec<CellModel<Incarnation>>,
    pub readers: Vec<PinnedReader>,
    pub next_cell_id: u64,
    pub next_token: u64,
    /// Host ephemeral incarnations whose disks were destroyed (`CrashHost { lose_disk: true }`),
    /// available for `DecommissionHost`.
    pub lost_incarnations: Vec<(u8, u64)>,
    /// Per-host crashed state (`true` = down / stopped).
    pub host_down: Vec<bool>,
    /// Uploaded `CLADEBLK` disk versions created by `Op::ReadVersion`: `(cell, version)` ->
    /// `(capacity, expected_head_bytes)`.
    pub block_versions: BTreeMap<(u64, u64), (u64, Vec<u8>)>,
}

impl<Incarnation> ClusterModel<Incarnation> {
    pub fn new(host_count: u8) -> Self {
        let n = usize::from(host_count);
        Self {
            cells: Vec::new(),
            readers: Vec::new(),
            next_cell_id: 1,
            next_token: 1,
            lost_incarnations: Vec::new(),
            host_down: vec![false; n],
            block_versions: BTreeMap::new(),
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

    pub fn down_host_count(&self) -> u8 {
        self.host_down.iter().filter(|&&d| d).count() as u8
    }

    fn host_idx(host: u8) -> usize {
        usize::from(host.saturating_sub(1))
    }

    /// `host` drained, and said that the bucket has every commit it answered for: those of the
    /// persistent cells its disk has, whoever opened them last or nobody, `Ordered` ones too, as a
    /// clean stop is no crash.
    ///
    /// Not of one that may be another host's by now, whose taking may have left some of its commits
    /// behind, nor of one this host was given with nothing of it on its disk.
    ///
    /// Whether that was more than its guests' cells' uploaders had to see to: a cell nobody opened
    /// there, with commits not known to be in the bucket until now.
    pub fn on_host_drained(&mut self, host: u8) -> bool {
        let its = |cell: &&mut CellModel<Incarnation>| cell.owner == host && !cell.deleted;
        let mut unopened = false;
        for cell in self.cells.iter_mut().filter(its) {
            let has_it = !cell.disk_lost && !cell.on_left_copy && cell.surely_its_owners();
            if cell.is_ephemeral() || !has_it {
                continue;
            }
            let uploaded = cell.ordered_pending.is_empty() && cell.wal_durable.is_empty();
            unopened |= !cell.opened_by_owner && !uploaded;
            cell.drained();
        }
        unopened
    }

    /// Record a host crash (`Crash::DiskLost` wipes local NVMe data on `host`; any crash ends the
    /// host's boot ID, so ephemeral cells never survive a crash-restart).
    pub fn on_host_crash(&mut self, host: u8, crash: Crash, ephemeral_incarnation: u64) {
        let lose_disk = crash == Crash::DiskLost;
        let h = Self::host_idx(host);
        if h < self.host_down.len() {
            self.host_down[h] = true;
            if ephemeral_incarnation != 0 {
                self.lost_incarnations.push((host, ephemeral_incarnation));
            }
        }
        // Drop pinned version readers on the crashed host.
        self.readers.retain(|r| r.host != host);

        for cell in &mut self.cells {
            if cell.deleted {
                continue;
            }
            // What its daemon was asked ended with it.
            cell.late_keeps.remove(&host);
            cell.late_drops.remove(&host);
            if lose_disk {
                cell.copy_gone(host);
            }
            // If `host` was this cell's attached Peer WAL backup, update Peer WAL phase.
            if cell.is_wal() && cell.wal.attached_backup == Some(host) {
                cell.wal.phase = WalPhase::BackupFailed;
                if cell.owner == host || (cell.needs_reopen && cell.disk_lost) {
                    // Both writer local disk and backup are gone!
                    if !cell.wal_durable.is_empty() || !cell.wal_freed.is_empty() {
                        cell.wal.phase = WalPhase::DoubleLossHeld;
                        cell.wal.wal_held_expected = true;
                    }
                }
            }
            if cell.owner == host {
                cell.guest_open = false;
                cell.capacity_told = false;
                cell.disk_lost |= lose_disk;
                cell.owner_files_left();
                if cell.is_moving() {
                    // Its new host may have all of it: known once it is settled.
                    cell.crash = cell.crash.max(Some(crash));
                }
                // Closed before it was handed over, it lost nothing if it moved: unless its close
                // was waiting for the disk, and another hand-over moves what the crash left.
                if std::mem::take(&mut cell.closing_refused) || !cell.is_moving() {
                    cell.demote_ordered_to_unsure();
                }
                cell.needs_reopen = true;
                if cell.is_ephemeral() {
                    // Ephemeral cells are bound to the host's per-boot ID and do not survive a
                    // crash-restart (unless a live hand-over already moved them to another host).
                    if !cell.is_moving() {
                        cell.lost_with_its_disk();
                    }
                    continue;
                }
                if cell.is_wal() && lose_disk {
                    if !cell.wal_durable.is_empty() || !cell.wal_freed.is_empty() {
                        // A Peer WAL backup store is process-scoped: once the backup host crashed
                        // (`BackupFailed`), its old incarnation is permanently gone even if that
                        // host subsequently restarted with a fresh incarnation.
                        let backup_lost = cell.wal.phase == WalPhase::BackupFailed
                            || cell.wal.attached_backup.is_some_and(|b| {
                                self.host_down.get(Self::host_idx(b)).copied().unwrap_or(false)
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

    /// Record a host restart, with what its crash left of its disk.
    pub fn on_host_restart(&mut self, host: u8) {
        let h = Self::host_idx(host);
        if h < self.host_down.len() {
            self.host_down[h] = false;
        }
    }
}
