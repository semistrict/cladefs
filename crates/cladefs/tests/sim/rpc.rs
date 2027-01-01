// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Canonical control-API request constructors for the unified simulator.
//!
//! Every request struct is constructed with **every field initialized explicitly** (no
//! `..Default::default()`), so adding a new proto field immediately forces a compile-time
//! decision here rather than silently defaulting to `Ordered` / `Disk` / `false`.

use super::coverage_guards::{SimCellKind, SimFsync, proto_fsync, proto_kind};
use cladefs::cladefsd::control::proto::{
    CreateCellRequest, DiskPlacementMode, ForkCellRequest, PeerEndpoint, SetDiskGovernanceRequest,
    SetScopedPeersRequest,
};

/// Parameters for creating a brand-new cell (`cell == 0`).
#[derive(Clone, Copy, Debug)]
pub struct CreateSpec {
    pub tenant: u64,
    pub capacity: u64,
    pub kind: SimCellKind,
    pub fsync: SimFsync,
    pub token: Option<u64>,
    pub ephemeral: bool,
    pub upload_interval_ms: Option<u64>,
}

/// Parameters for taking an existing bucket-backed cell (`cell != 0`).
#[derive(Clone, Copy, Debug)]
pub struct TakeSpec {
    pub tenant: u64,
    pub cell: u64,
    pub capacity: u64,
    pub kind: SimCellKind,
    pub fsync: SimFsync,
    pub token: u64,
    pub force_drop_wal: bool,
}

/// Parameters for forking an immutable version (`version != 0`).
#[derive(Clone, Copy, Debug)]
pub struct ForkSpec {
    pub tenant: u64,
    pub cell: u64,
    pub version: u64,
    pub target_tenant: Option<u64>,
    pub persistent: bool,
    pub warm: bool,
    pub token: Option<u64>,
    pub capacity: Option<u64>,
    pub fsync: SimFsync,
}

pub fn create_cell_req(spec: CreateSpec) -> CreateCellRequest {
    CreateCellRequest {
        capacity: spec.capacity,
        token: if spec.ephemeral { None } else { spec.token },
        tenant: spec.tenant,
        cell: 0,
        kind: proto_kind(spec.kind).into(),
        fsync: if spec.ephemeral {
            proto_fsync(SimFsync::Ordered).into()
        } else {
            proto_fsync(spec.fsync).into()
        },
        upload_interval_ms: if spec.ephemeral { None } else { spec.upload_interval_ms },
        ephemeral: spec.ephemeral,
        force_drop_wal: false,
    }
}

pub fn take_cell_req(spec: TakeSpec) -> CreateCellRequest {
    CreateCellRequest {
        capacity: spec.capacity,
        token: Some(spec.token),
        tenant: spec.tenant,
        cell: spec.cell,
        kind: proto_kind(spec.kind).into(),
        fsync: proto_fsync(spec.fsync).into(),
        upload_interval_ms: None,
        ephemeral: false,
        force_drop_wal: spec.force_drop_wal,
    }
}

pub fn fork_cell_req(spec: ForkSpec) -> ForkCellRequest {
    ForkCellRequest {
        version: spec.version,
        tenant: spec.tenant,
        cell: spec.cell,
        target_tenant: spec.target_tenant,
        persistent: Some(spec.persistent),
        warm: Some(spec.warm),
        token: if spec.persistent { spec.token } else { None },
        capacity: if spec.persistent { spec.capacity } else { None },
        fsync: if spec.persistent {
            proto_fsync(spec.fsync).into()
        } else {
            proto_fsync(SimFsync::Ordered).into()
        },
    }
}

pub fn set_scoped_peers_req(site: &str, peers: Vec<(String, String)>) -> SetScopedPeersRequest {
    SetScopedPeersRequest {
        peers: peers
            .into_iter()
            .map(|(address, zone)| PeerEndpoint { address, site: Some(site.to_owned()), zone })
            .collect(),
    }
}

pub fn set_disk_governance_req(
    id: String,
    cap_bytes: Option<u64>,
    clear_cap: bool,
    placement: Option<DiskPlacementMode>,
) -> SetDiskGovernanceRequest {
    SetDiskGovernanceRequest {
        id,
        cap_bytes,
        clear_cap,
        cache_cap_bytes: None,
        clear_cache_cap: false,
        headroom_bytes: None,
        headroom_percent: None,
        clear_headroom: false,
        dirty_budget_bytes: None,
        clear_dirty_budget: false,
        placement: placement.map(Into::into),
    }
}
