// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Workload choices that must stay exhaustive as the supported modes change.

#![deny(clippy::wildcard_enum_match_arm)]

use cladefs_config::RatchetPolicy;
use serde::{Deserialize, Serialize};

/// Active fsync durability modes exercised by the unified simulator.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SimFsync {
    Ordered,
    Wal,
}

impl SimFsync {
    pub const ALL: &'static [Self] = &[Self::Ordered, Self::Wal];

    pub const fn from_index(idx: u8) -> Self {
        Self::ALL[(idx as usize) % Self::ALL.len()]
    }
}

/// Active cell kinds exercised by the unified simulator.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SimCellKind {
    Disk,
    Memory,
    Sqlite,
}

impl SimCellKind {
    pub const ALL: &'static [Self] = &[Self::Disk, Self::Memory, Self::Sqlite];

    pub const fn from_index(idx: u8) -> Self {
        Self::ALL[(idx as usize) % Self::ALL.len()]
    }
}

/// Active guest commit barrier levels exercised by the unified simulator.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SimCommit {
    Ordered,
    Uploaded,
}

impl SimCommit {
    pub const ALL: &'static [Self] = &[Self::Ordered, Self::Uploaded];

    pub const fn from_index(idx: u8) -> Self {
        Self::ALL[(idx as usize) % Self::ALL.len()]
    }
}

/// Object-storage bucket backend modes exercised by the unified simulator.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BucketBackend {
    /// Fast in-memory seeded bucket with randomized request ordering and faults.
    InMemory,
    /// In-memory seeded bucket with GCS 1-second same-key rewrite spacing.
    InMemorySpaced,
    /// Simulated GCS gRPC server (regional bucket) over the simulated network.
    GcsRegional,
    /// Simulated GCS gRPC server (zonal appendable bucket) over the simulated network.
    GcsZonal,
}

impl BucketBackend {
    pub const ALL: &'static [Self] =
        &[Self::InMemory, Self::InMemorySpaced, Self::GcsRegional, Self::GcsZonal];

    pub const fn from_index(idx: u8) -> Self {
        Self::ALL[(idx as usize) % Self::ALL.len()]
    }
}

/// Compile-time exhaustive audit of `cladefs_config::RatchetPolicy`.
pub const RATCHET_POLICIES: &[RatchetPolicy] = &[RatchetPolicy::Manual, RatchetPolicy::Latest];

pub const fn classify_ratchet_policy(policy: RatchetPolicy) -> u8 {
    match policy {
        RatchetPolicy::Manual => 0,
        RatchetPolicy::Latest => 1,
    }
}

/// The storage versions a simulated bucket starts at, beside a fresh one's
/// (`ClusterConfig::initial_storage`): every one this build writes, as in a rolling upgrade. It
/// ratchets none from before.
pub const INITIAL_STORAGE_VERSIONS: [u32; 2] =
    [formats::gates::OLDEST_WRITABLE_STORAGE, formats::gates::CURRENT_STORAGE];

const _: () = {
    let versions = formats::gates::CURRENT_STORAGE - formats::gates::OLDEST_WRITABLE_STORAGE + 1;
    assert!(versions as usize == INITIAL_STORAGE_VERSIONS.len());
};
