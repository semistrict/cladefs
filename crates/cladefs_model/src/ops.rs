// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Single canonical operation vocabulary (`Op`) and `Schedule` shared by coverage-guided fuzzing
//! (`tape.rs`) and deterministic seeded profiles (`seed_gen.rs`).

use super::config::{BucketFaultLevel, ClusterConfig};
use super::coverage_guards::{SimCellKind, SimCommit, SimFsync};
use serde::{Deserialize, Serialize};

/// Payload size classes exercised by `Op::GuestWriteCommit`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WriteSize {
    /// Standard 4 KiB block.
    Block4K,
    /// Medium 16 KiB extent.
    Medium16K,
    /// Multi-part 96 KiB Peer WAL extent (exercises chunked Peer WAL framing).
    MultiPart96K,
    /// Large extent (`local_cell::Options::default().large_extent`) uploaded as its own object.
    LargeExtent,
}

impl WriteSize {
    pub const ALL: &'static [Self] =
        &[Self::Block4K, Self::Medium16K, Self::MultiPart96K, Self::LargeExtent];

    pub const fn from_index(idx: u8) -> Self {
        Self::ALL[(idx as usize) % Self::ALL.len()]
    }

    pub fn byte_len(self, large_extent: u64) -> usize {
        match self {
            Self::Block4K => 4096,
            Self::Medium16K => 16 * 1024,
            Self::MultiPart96K => 96 * 1024,
            Self::LargeExtent => usize::try_from(large_extent).unwrap(),
        }
    }
}

/// Network fault actions exercised by `Op::NetworkFault`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NetFaultKind {
    Heal,
    CutHost { host: u8 },
    OneWayIn { host: u8 },
    OneWayOut { host: u8 },
    Shifting { host_a: u8, host_b: u8 },
    Lossy { rate_pct: u8, latency_ms: u8 },
    CutFromGcs { host: u8 },
}

/// Stale VM manager requests sent to a host cut off from the real manager (`workloads::stale`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StaleAsk {
    Sync,
    Delete,
    TakeBackOldToken,
}

/// Actions of a cell's handover, of either kind (`AllowCellPreCopy`, `PreCopyCellHandover`,
/// `QuiesceCellHandover`, `StartCellHandover`, `ReceiveCellHandover`, `FinishCellHandover`,
/// `AbortCellHandover`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HandoverAction {
    PreCopyAndCommit,
    PreCopyAndCancel,
    /// Its caller goes away with the live copy made, and never ends it.
    PreCopyAndLeave,
    CommitWithoutPreCopy,
    StartAndAbort,
}

/// What happens to a hand-over while it is under way.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum During {
    Nothing,
    /// The host loses power, its disk kept.
    CrashSource,
    CrashTarget,
    /// The host is lost with its disk, another taking its place.
    LoseSource,
    LoseTarget,
    /// The daemon dies alone, all it wrote kept, synced or not.
    StopSource,
    StopTarget,
    /// The disk the cell is on, or is to be on, is gone until it is brought back.
    SourceDiskOut,
    TargetDiskOut,
    CutPeers,
    /// Its caller asks for its end.
    Abort,
    /// Its caller asks for it once more.
    Again,
    OpenOnSource,
    OpenOnTarget,
    DeleteOnSource,
    /// Another call takes the persistent cell there, at the token that the move would give it.
    TakeOnTarget,
    /// An operator takes the target's host for lost, and then it is.
    DecommissionTarget,
}

impl During {
    pub const ALL: [Self; 17] = [
        Self::Nothing,
        Self::CrashSource,
        Self::CrashTarget,
        Self::LoseSource,
        Self::LoseTarget,
        Self::StopSource,
        Self::StopTarget,
        Self::SourceDiskOut,
        Self::TargetDiskOut,
        Self::CutPeers,
        Self::Abort,
        Self::Again,
        Self::OpenOnSource,
        Self::OpenOnTarget,
        Self::DecommissionTarget,
        Self::DeleteOnSource,
        Self::TakeOnTarget,
    ];

    pub fn from_index(i: u8) -> Self {
        Self::ALL[usize::from(i) % Self::ALL.len()]
    }

    /// Its place among [`Self::ALL`], for [`Self::from_index`].
    pub fn index(self) -> u8 {
        Self::ALL.iter().position(|&during| during == self).expect("every one is among them") as u8
    }
}

/// How a hand-over goes beside other steps: `during` comes a while `after` it was asked for, and
/// it is left under way. [`Beside::WAIT`], and its answer is waited for.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Beside {
    pub after: u8,
    pub during: During,
}

impl Beside {
    pub const WAIT: Self = Self { after: 0, during: During::Nothing };
    pub const UNDER_WAY: Self = Self { after: 1, during: During::Nothing };
}

/// Governor pressure / limit actions (`SetMemoryLimit`, `SetMemoryWeight`, `SetTenantInFlight`,
/// `ShrinkMemory`, `SetDiskLimit`, `SetDiskWeight`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PressureAction {
    TightMemory { mib: u8 },
    ShrinkMemory,
    TightDisk { mib: u8 },
    WeightsAndInFlight,
    LiftAll,
}

/// Per-disk governance actions (`ListDisks` + `SetDiskGovernance`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DiskGovAction {
    ListOnly,
    SetDrain,
    SetReadWrite,
    CapAndClear,
}

/// Of an [`Op::SetPeers`]'s mask, past any host's bit: the host is given its peers by their names,
/// which they don't know themselves by.
pub const PEERS_BY_NAME: u8 = 1 << 7;

/// One step of a unified distributed simulation schedule.
///
/// Every variant name matches its entry in `rpc_inventory.rs` so `test_sim_exhaustiveness.py`
/// statically verifies that every simulated RPC maps to a real `Op` variant.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Op {
    // Cell lifecycle & placement
    CreateCell {
        host: u8,
        tenant: u8,
        kind: SimCellKind,
        fsync: SimFsync,
        ephemeral: bool,
        large_cap: bool,
        short_upload_interval: bool,
    },
    TakeCell {
        cell_idx: u8,
        target_host: u8,
        force_drop_wal: bool,
    },
    PlaceCell {
        cell_idx: u8,
    },
    DropCell {
        cell_idx: u8,
    },
    DeleteCell {
        cell_idx: u8,
    },
    ResizeCell {
        cell_idx: u8,
        grow_steps: u8,
    },
    StatCell {
        cell_idx: u8,
    },
    SyncCell {
        cell_idx: u8,
    },
    MakePublic {
        cell_idx: u8,
    },

    // Versions, forks, & read-only readers
    MakeVersion {
        cell_idx: u8,
        keep_last: u8,
    },
    ListVersions {
        cell_idx: u8,
        on_host: u8,
    },
    DropVersion {
        cell_idx: u8,
        ver_idx: u8,
    },
    ShareVersion {
        cell_idx: u8,
        ver_idx: u8,
        shared: bool,
    },
    WarmVersion {
        cell_idx: u8,
        ver_idx: u8,
        on_host: u8,
    },
    ForkCell {
        cell_idx: u8,
        ver_idx: u8,
        target_host: u8,
        target_tenant: u8,
        persistent: bool,
        fsync: SimFsync,
        warm: bool,
    },
    OpenVersionReader {
        cell_idx: u8,
        ver_idx: u8,
        on_host: u8,
    },
    VerifyCloseVersionReader {
        reader_idx: u8,
    },
    ReadOnlyOpenVerify {
        cell_idx: u8,
        on_host: u8,
    },

    // Guest I/O & long-lived sessions
    GuestOpen {
        cell_idx: u8,
    },
    GuestClose {
        cell_idx: u8,
    },
    GuestWriteCommit {
        cell_idx: u8,
        commit: SimCommit,
        size: WriteSize,
        burst_len: u8,
        salt: u8,
    },
    GuestFreeCommit {
        cell_idx: u8,
        commit: SimCommit,
    },
    GuestReadVerify {
        cell_idx: u8,
    },

    // Host decommission
    DecommissionHost {
        inc_idx: u8,
    },

    // Handover of a cell of either kind (pre-copy / quiesce / receive / finish / abort)
    HandoverCell {
        cell_idx: u8,
        target_host: u8,
        action: HandoverAction,
        /// Whether the host's other cells of the tenant go at the same time, of either kind, by a
        /// plan each.
        with_others: bool,
        beside: Beside,
    },

    // Peer WAL & cluster control
    DrainHost {
        host: u8,
        restart_after: bool,
        /// Whether the host's disk goes with it, if it drained cleanly, as a pod's does.
        lose_disk: bool,
    },
    DeclareWalLost {
        cell_idx: u8,
    },
    SetPeers {
        host: u8,
        /// A bit for each host it is given for a peer, and [`PEERS_BY_NAME`].
        peer_mask: u8,
    },
    DiskGovernance {
        host: u8,
        action: DiskGovAction,
    },
    GovernorPressure {
        host: u8,
        action: PressureAction,
    },
    TenantControl {
        host: u8,
        tenant: u8,
        grant: bool,
    },
    InspectHost {
        host: u8,
    },
    ShredCell {
        cell_idx: u8,
    },
    ForgetTenantKeys {
        host: u8,
        tenant: u8,
    },
    CollectPass {
        cell_idx: u8,
        one_cell: bool,
        kill_midway: bool,
    },
    CheckReopenEquivalence {
        host: u8,
    },

    // Faults, crashes, zombies, stale managers, & time
    CrashHost {
        host: u8,
        lose_disk: bool,
        restart_now: bool,
    },
    RestartHost {
        host: u8,
    },
    PauseHost {
        host: u8,
        millis: u16,
    },
    StaleManagerAsk {
        cell_idx: u8,
        host: u8,
        ask: StaleAsk,
        pause: bool,
    },
    RivalTake {
        cell_idx: u8,
        rival_host: u8,
    },
    NetworkFault {
        kind: NetFaultKind,
    },
    BucketFault {
        level: BucketFaultLevel,
    },
    DiskFault {
        io_faults: bool,
        nvme_latency: bool,
        crash_cut: bool,
    },
    AdvanceTime {
        millis: u16,
    },
    /// An operator's `cladefsctl ratchet` to this build's storage version, hosts serving.
    RatchetBucket,
    /// The disk that has the cell goes out from under its guest, until it is brought back: what the
    /// guest commits next is answered from memory, and its close can't make it local.
    TakeDiskOut {
        cell_idx: u8,
    },
    /// Reads a byte range from an uploaded immutable disk version via `Cladefsd.ReadVersion`.
    ReadVersion {
        cell_idx: u8,
        ver_idx: u8,
        on_host: u8,
    },
}

impl Op {
    /// Total number of distinct `Op` variants (used for opcode decoding & coverage tracking).
    pub const VARIANT_COUNT: usize = 48;

    /// Stable discriminant tag (`0..VARIANT_COUNT`) for `StateTrace` and corpus coverage tracking.
    pub const fn tag(&self) -> u8 {
        match self {
            Self::CreateCell { .. } => 0,
            Self::TakeCell { .. } => 1,
            Self::PlaceCell { .. } => 2,
            Self::DropCell { .. } => 3,
            Self::DeleteCell { .. } => 4,
            Self::ResizeCell { .. } => 5,
            Self::StatCell { .. } => 6,
            Self::SyncCell { .. } => 7,
            Self::MakePublic { .. } => 8,
            Self::MakeVersion { .. } => 9,
            Self::ListVersions { .. } => 10,
            Self::DropVersion { .. } => 11,
            Self::ShareVersion { .. } => 12,
            Self::WarmVersion { .. } => 13,
            Self::ForkCell { .. } => 14,
            Self::OpenVersionReader { .. } => 15,
            Self::VerifyCloseVersionReader { .. } => 16,
            Self::ReadOnlyOpenVerify { .. } => 17,
            Self::GuestOpen { .. } => 18,
            Self::GuestClose { .. } => 19,
            Self::GuestWriteCommit { .. } => 20,
            Self::GuestFreeCommit { .. } => 21,
            Self::GuestReadVerify { .. } => 22,
            Self::DecommissionHost { .. } => 23,
            Self::HandoverCell { .. } => 24,
            Self::DrainHost { .. } => 25,
            Self::DeclareWalLost { .. } => 26,
            Self::SetPeers { .. } => 27,
            Self::DiskGovernance { .. } => 28,
            Self::GovernorPressure { .. } => 29,
            Self::TenantControl { .. } => 30,
            Self::InspectHost { .. } => 31,
            Self::ShredCell { .. } => 32,
            Self::ForgetTenantKeys { .. } => 33,
            Self::CollectPass { .. } => 34,
            Self::CheckReopenEquivalence { .. } => 35,
            Self::CrashHost { .. } => 36,
            Self::RestartHost { .. } => 37,
            Self::PauseHost { .. } => 38,
            Self::StaleManagerAsk { .. } => 39,
            Self::RivalTake { .. } => 40,
            Self::NetworkFault { .. } => 41,
            Self::BucketFault { .. } => 42,
            Self::DiskFault { .. } => 43,
            Self::AdvanceTime { .. } => 44,
            Self::RatchetBucket => 45,
            Self::TakeDiskOut { .. } => 46,
            Self::ReadVersion { .. } => 47,
        }
    }

    /// Human-readable variant name matching `rpc_inventory.rs`.
    pub const fn name(&self) -> &'static str {
        match self {
            Self::CreateCell { .. } => "CreateCell",
            Self::TakeCell { .. } => "TakeCell",
            Self::PlaceCell { .. } => "PlaceCell",
            Self::DropCell { .. } => "DropCell",
            Self::DeleteCell { .. } => "DeleteCell",
            Self::ResizeCell { .. } => "ResizeCell",
            Self::StatCell { .. } => "StatCell",
            Self::SyncCell { .. } => "SyncCell",
            Self::MakePublic { .. } => "MakePublic",
            Self::MakeVersion { .. } => "MakeVersion",
            Self::ListVersions { .. } => "ListVersions",
            Self::DropVersion { .. } => "DropVersion",
            Self::ShareVersion { .. } => "ShareVersion",
            Self::WarmVersion { .. } => "WarmVersion",
            Self::ForkCell { .. } => "ForkCell",
            Self::OpenVersionReader { .. } => "OpenVersionReader",
            Self::VerifyCloseVersionReader { .. } => "VerifyCloseVersionReader",
            Self::ReadOnlyOpenVerify { .. } => "ReadOnlyOpenVerify",
            Self::GuestOpen { .. } => "GuestOpen",
            Self::GuestClose { .. } => "GuestClose",
            Self::GuestWriteCommit { .. } => "GuestWriteCommit",
            Self::GuestFreeCommit { .. } => "GuestFreeCommit",
            Self::GuestReadVerify { .. } => "GuestReadVerify",
            Self::DecommissionHost { .. } => "DecommissionHost",
            Self::HandoverCell { .. } => "HandoverCell",
            Self::DrainHost { .. } => "DrainHost",
            Self::DeclareWalLost { .. } => "DeclareWalLost",
            Self::SetPeers { .. } => "SetPeers",
            Self::DiskGovernance { .. } => "DiskGovernance",
            Self::GovernorPressure { .. } => "GovernorPressure",
            Self::TenantControl { .. } => "TenantControl",
            Self::InspectHost { .. } => "InspectHost",
            Self::ShredCell { .. } => "ShredCell",
            Self::ForgetTenantKeys { .. } => "ForgetTenantKeys",
            Self::CollectPass { .. } => "CollectPass",
            Self::CheckReopenEquivalence { .. } => "CheckReopenEquivalence",
            Self::CrashHost { .. } => "CrashHost",
            Self::RestartHost { .. } => "RestartHost",
            Self::PauseHost { .. } => "PauseHost",
            Self::StaleManagerAsk { .. } => "StaleManagerAsk",
            Self::RivalTake { .. } => "RivalTake",
            Self::NetworkFault { .. } => "NetworkFault",
            Self::BucketFault { .. } => "BucketFault",
            Self::DiskFault { .. } => "DiskFault",
            Self::AdvanceTime { .. } => "AdvanceTime",
            Self::RatchetBucket => "RatchetBucket",
            Self::TakeDiskOut { .. } => "TakeDiskOut",
            Self::ReadVersion { .. } => "ReadVersion",
        }
    }
}

/// Complete deterministic input to the unified simulation engine.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Schedule {
    pub madsim_seed: u64,
    pub buggify_salt: u16,
    pub config: ClusterConfig,
    pub ops: Vec<Op>,
    /// Whether to run collector sweeps at heal and assert zero garbage leaked.
    pub verify_gc_quiet: bool,
}
