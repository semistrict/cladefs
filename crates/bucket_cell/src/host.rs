// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Explicit per-host state for `bucket_cell` (board 10962): replaces `node_local!` statics for
//! host disks, governor wakeups, and the shared recent/unpacked part cache.

use crate::fetch::{PartMemory, RECENT};
use crate::host_disk::Disks;
use std::sync::Arc;
#[cfg(not(madsim))]
use std::sync::OnceLock;

/// Per-host state owned explicitly by a `local_cell::Host` (and in turn by `cladefs::Host` /
/// `cladefsd::Daemon`).
pub struct Host {
    pub(crate) disks: Disks,
    parts: Arc<PartMemory>,
    ratchet: Arc<formats::Ratchet>,
    /// Unified odd non-zero per-boot ID shared across host leases (`Record::open_host`,
    /// `hosts/<boot_id>/{ping,pong}`), Peer WAL (`WalPeer::incarnation`), and ephemeral cells
    /// (`Record::ephemeral_owner`, `ephemeral/<bucket>/<boot_id>.decommissioned`). Never persisted
    /// across restarts.
    boot_id: u64,
}

fn new_boot_id() -> u64 {
    node_local::sim_boot_id().unwrap_or_else(|| {
        let mut bytes = [0u8; 8];
        extent_keys::random::fill(&mut bytes);
        u64::from_le_bytes(bytes)
    }) | 1
}

impl Host {
    /// Creates a fresh, isolated `bucket_cell` host context with a fresh odd non-zero `boot_id`.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            disks: Disks::new(),
            parts: PartMemory::new(RECENT),
            ratchet: Arc::new(formats::Ratchet::unread()),
            boot_id: new_boot_id(),
        })
    }

    /// The process's default `bucket_cell` host context outside `madsim`.
    #[cfg(not(madsim))]
    pub fn process() -> &'static Arc<Self> {
        // Outside the simulation: single default host context for standalone CLIs and tests.
        static PROCESS: OnceLock<Arc<Host>> = OnceLock::new();
        PROCESS.get_or_init(Self::new)
    }

    /// This host process's unified odd non-zero per-boot ID.
    pub fn boot_id(&self) -> u64 {
        self.boot_id
    }

    /// This host's unified recent/unpacked part cache (`PartMemory`).
    pub fn parts(&self) -> &Arc<PartMemory> {
        &self.parts
    }

    /// Its home bucket's ratchet (doc-28): loaded at boot, and raised as the bucket is.
    pub fn ratchet(&self) -> &Arc<formats::Ratchet> {
        &self.ratchet
    }
}
