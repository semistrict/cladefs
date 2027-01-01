// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Compile-time exhaustiveness guards for the unified MadSim simulator.
//!
//! Every production distributed enum, daemon config section, and protocol rule table is matched
//! exhaustively here with `#[deny(clippy::wildcard_enum_match_arm)]` so adding a new `Fsync`,
//! `CellKind`, `Commit`, `gcs_server::Layout`, `RatchetPolicy`, `DiskPlacement`, `DrainMode`,
//! `Config` field, or `bucket_cell::Rules` entry fails to compile until wired into the unified
//! simulator (or explicitly classified with a reason).

#![deny(clippy::wildcard_enum_match_arm)]

use bucket_cell::cell::Kind as StorageKind;
use bucket_cell::gcs_server::Layout as GcsLayout;
use bucket_cell::layout::Fsync;
use cladefs::Commit;
use cladefs::cladefsd::control::proto::{CellKind, FsyncLevel};
use cladefs_core::config::{
    BucketConfig, DaemonConfig, DiskDefaultsConfig, DiskEntryConfig, DiskPlacement, DrainMode,
    MemoryConfig, PeersConfig,
};

pub use cladefs_model::coverage_guards::*;

pub const fn proto_fsync(value: SimFsync) -> FsyncLevel {
    match value {
        SimFsync::Ordered => FsyncLevel::Ordered,
        SimFsync::Wal => FsyncLevel::Wal,
    }
}

pub const fn storage_fsync(value: SimFsync) -> Fsync {
    match value {
        SimFsync::Ordered => Fsync::Ordered,
        SimFsync::Wal => Fsync::Wal,
    }
}

/// Compile-time exhaustive audit of `bucket_cell::layout::Fsync`.
pub const fn classify_storage_fsync(fsync: Fsync) -> Option<SimFsync> {
    match fsync {
        Fsync::Ordered => Some(SimFsync::Ordered),
        Fsync::Wal => Some(SimFsync::Wal),
    }
}

/// Compile-time exhaustive audit of `proto::FsyncLevel`.
pub const fn classify_proto_fsync(level: FsyncLevel) -> Option<SimFsync> {
    match level {
        FsyncLevel::Ordered => Some(SimFsync::Ordered),
        FsyncLevel::Wal => Some(SimFsync::Wal),
    }
}

pub const fn proto_kind(value: SimCellKind) -> CellKind {
    match value {
        SimCellKind::Disk => CellKind::Disk,
        SimCellKind::Memory => CellKind::Memory,
        SimCellKind::Sqlite => CellKind::Sqlite,
    }
}

pub const fn storage_kind(value: SimCellKind) -> StorageKind {
    match value {
        SimCellKind::Disk => StorageKind::Disk,
        SimCellKind::Memory => StorageKind::Memory,
        SimCellKind::Sqlite => StorageKind::Sqlite,
    }
}

/// Compile-time exhaustive audit of `bucket_cell::cell::Kind`.
pub const fn classify_storage_kind(kind: StorageKind) -> Option<SimCellKind> {
    match kind {
        StorageKind::Disk => Some(SimCellKind::Disk),
        StorageKind::Memory => Some(SimCellKind::Memory),
        StorageKind::Sqlite => Some(SimCellKind::Sqlite),
    }
}

/// Compile-time exhaustive audit of `proto::CellKind`.
pub const fn classify_proto_kind(kind: CellKind) -> Option<SimCellKind> {
    match kind {
        CellKind::Disk => Some(SimCellKind::Disk),
        CellKind::Memory => Some(SimCellKind::Memory),
        CellKind::Sqlite => Some(SimCellKind::Sqlite),
        CellKind::Unspecified => None,
    }
}

pub const fn to_commit(value: SimCommit) -> Commit {
    match value {
        SimCommit::Ordered => Commit::Ordered,
        SimCommit::Uploaded => Commit::Uploaded,
    }
}

/// Compile-time exhaustive audit of `cladefs::Commit`.
pub const fn classify_commit(commit: Commit) -> SimCommit {
    match commit {
        Commit::Ordered => SimCommit::Ordered,
        Commit::Uploaded => SimCommit::Uploaded,
    }
}

pub const fn gcs_layout(value: BucketBackend) -> Option<GcsLayout> {
    match value {
        BucketBackend::InMemory | BucketBackend::InMemorySpaced => None,
        BucketBackend::GcsRegional => Some(GcsLayout::Regional),
        BucketBackend::GcsZonal => Some(GcsLayout::Zonal),
    }
}

/// Compile-time exhaustive audit of `bucket_cell::gcs_server::Layout`.
pub const fn classify_gcs_layout(layout: GcsLayout) -> BucketBackend {
    match layout {
        GcsLayout::Regional => BucketBackend::GcsRegional,
        GcsLayout::Zonal => BucketBackend::GcsZonal,
    }
}

/// Compile-time exhaustive audit of `cladefs_core::config::DiskPlacement`.
pub const DISK_PLACEMENTS: &[DiskPlacement] =
    &[DiskPlacement::ReadWrite, DiskPlacement::Drain, DiskPlacement::ReadOnly];

pub const fn classify_disk_placement(placement: DiskPlacement) -> u8 {
    match placement {
        DiskPlacement::ReadWrite => 0,
        DiskPlacement::Drain => 1,
        DiskPlacement::ReadOnly => 2,
    }
}

/// Compile-time exhaustive audit of `cladefs_core::config::DrainMode`.
pub const fn classify_drain_mode(mode: DrainMode) -> u8 {
    match mode {
        DrainMode::Bucket => 0,
    }
}

/// Compile-time exhaustive audit of every field in `cladefs_core::config`'s daemon configuration
/// sections. Adding any new daemon knob fails compilation here until it is wired into
/// [`super::config::ClusterConfig`] (or explicitly documented as outside MadSim).
pub fn audit_daemon_config_fields(
    bucket: &BucketConfig,
    daemon: &DaemonConfig,
    disk: &DiskDefaultsConfig,
    disk_entry: &DiskEntryConfig,
    memory: &MemoryConfig,
    peers: &PeersConfig,
) {
    let BucketConfig {
        url: _,
        // Simulated via ClusterConfig / defaults:
        upload_memory: _,
        upload_interval_secs: _,
        zstd_level: _,
        ratchet: _,
        threads: _, // MadSim is single-threaded
        defer_warm: _,
        inline_cleanup: _,
    } = bucket;

    let DaemonConfig {
        vm_socket: _,
        control_socket: _,
        tenants_dir: _,
        token: _,
        drain_secs: _,
        drain_mode: _,
        events_poll_ms: _,
        pager_threads: _, // MadSim runs tasks inline
    } = daemon;

    let DiskDefaultsConfig {
        cap: _,
        headroom: _,
        cache_cap: _,
        dirty_budget: _,
        ephemeral_journal: _,
        part_cache: _,
        part_cache_dirs: _,
    } = disk;

    let DiskEntryConfig {
        id: _,
        path: _,
        cap: _,
        headroom: _,
        cache_cap: _,
        dirty_budget: _,
        placement: _,
    } = disk_entry;

    let MemoryConfig {
        bytes: _,
        headroom: _,
        floor: _,
        vm_cgroup_delegated: _, // Linux cgroup-only
        disk_private_bytes: _,  // Linux DAX pmem-only
    } = memory;

    let PeersConfig {
        address: _,
        site: _,
        zone: _,
        peers: _,
        tls_dir: _,
        insecure_disable_mtls: _,
        migration_idle_secs: _,
        wal_recovery_limit: _,
    } = peers;
}

/// Compile-time exhaustive audit of `bucket_cell::Rules`: adding any new protocol safety rule
/// fails compilation here until classified into a MadSim negative rule search or documented as
/// spec-model-only.
pub const fn audit_bucket_rules(rules: bucket_cell::Rules) -> usize {
    let bucket_cell::Rules {
        head_swap,
        epoch_keys,
        collector_epochs,
        epoch_sequences,
        candidates_first,
        tokens,
        delete_tokens,
        forks_check_versions,
        forks_pending,
        collector_abandons,
        wal_follows,
        references,
        clones_refer_first,
        references_held,
        references_relisted,
        origins_kept,
        clones_record_first,
        retirements_marked,
        versions_kept,
        versions_carried,
        versions_acked,
        prefix_before_get,
        states_trusted,
        collector_reread,
        reread_after_listing,
        contiguous_prefix,
        dropped_named,
        collector_to_state_end,
        record_before_upload,
        trusted_cleanup,
        wal_preserve_on_take,
        wal_coalesce_covers_punched,
        writer_counts,
        writer_lists_after,
        writer_keeps_recovery,
    } = rules;
    head_swap as usize
        + epoch_keys as usize
        + collector_epochs as usize
        + epoch_sequences as usize
        + candidates_first as usize
        + tokens as usize
        + delete_tokens as usize
        + forks_check_versions as usize
        + forks_pending as usize
        + collector_abandons as usize
        + wal_follows as usize
        + references as usize
        + clones_refer_first as usize
        + references_held as usize
        + references_relisted as usize
        + origins_kept as usize
        + clones_record_first as usize
        + retirements_marked as usize
        + versions_kept as usize
        + versions_carried as usize
        + versions_acked as usize
        + prefix_before_get as usize
        + states_trusted as usize
        + collector_reread as usize
        + reread_after_listing as usize
        + contiguous_prefix as usize
        + dropped_named as usize
        + collector_to_state_end as usize
        + record_before_upload as usize
        + trusted_cleanup as usize
        + wal_preserve_on_take as usize
        + wal_coalesce_covers_punched as usize
        + writer_counts as usize
        + writer_lists_after as usize
        + writer_keeps_recovery as usize
}
