// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The daemon's control API (TASK-43.3): gRPC over a Unix socket, for the host's VM manager, which
//! launches the VMMs. Its calls and their errors are `proto/cladefs/cladefsd/v1/cladefsd.proto`'s.
//!
//! The cell operations it serves are futures ([`super::cells`], TASK-43.6): their waits, for
//! uploads, guests' answers, and cells to be let go, hold no thread, and their cells' I/O runs on
//! the runtime's blocking threads, so that many calls waiting, syncs while object storage is slow,
//! keep no other call waiting.

mod cells;
mod disks_stats;
mod exports;
mod migration;
mod status;
mod tenants_kms;
mod transport;

use crate::Daemon;
use crate::cells as daemon_cells;
use crate::grants::Grants;
use crate::grpc::boxed_service;
use proto::cladefsd_server::Cladefsd;
use proto::*;
use std::path::PathBuf;
use std::sync::Arc;
use tonic::Status;

pub use cells::ServedMemory;
pub use status::{ERRNO, errno, failed};
pub(crate) use status::{saying, status};
pub(super) use transport::Drained;
#[cfg(not(madsim))]
pub(super) use transport::Refusal;
#[cfg(not(madsim))]
pub(crate) use transport::routes;
#[cfg(madsim)]
pub(super) use transport::serve_control_on;
pub use transport::{channel, client, connect};
#[cfg(not(madsim))]
pub use transport::{serve_control, unix_channel};
#[cfg(not(madsim))]
pub(super) use transport::{serve_control_async, serve_control_on};

/// The API's messages and services, generated from its .proto.
#[allow(missing_docs)]
pub mod proto {
    pub use cladefs_proto::cladefsd_v1::*;
}

/// How many threads the calls' cells' I/O runs on at most: what waits holds none of them, so that
/// many calls waiting, for uploads or guests, leave them to the others' I/O.
pub const BLOCKING_THREADS: usize = 32;

/// cladefs: the most bytes an answer of the API is, encoded, as its .proto says (board 8581): the
/// daemon refuses to send a larger one ([`status::bounded`]), and its clients, this module's and
/// the Go one's, take one of this size, where gRPC's default, 4 MiB, failed `GetStats` at some
/// hundreds of VMs at the most (each VM process some 2 KiB of it, 40 KiB with a guest saying near
/// the most it may, as `GetStats` says). 64 MiB is some 30,000 VMs at what a guest says today,
/// 1,600 at the most each may say; past it, `GetStats` leaves out what its caller chooses. The
/// client holds an answer whole, once.
pub const MAX_MESSAGE_BYTES: usize = 64 << 20;

/// The API's calls, served from `daemon`'s cells, its managed disk pool, and its grants.
pub(super) struct Control {
    pub(super) daemon: Arc<Daemon>,
    pub(super) grants: Arc<Grants>,
}

impl Control {
    #[cfg(all(target_os = "linux", not(madsim)))]
    pub(super) async fn memory_key(&self, tenant: u64, cell: u64) -> Result<PathBuf, Status> {
        let (_, path) = self.resolve_cell(tenant, cell).await?;
        daemon_cells::blocking(move || Ok(daemon_cells::cell_dir_key(&path))).await.map_err(status)
    }

    /// Formats `errno` as a gRPC `Status`, preserving the missing bucket number when `ENOENT` came
    /// from an unrecorded routed bucket (board 14543).
    pub(super) async fn status_for_cell(
        &self,
        _cell: cladefs_core::CellId,
        err: impl Into<daemon_cells::CellError>,
    ) -> Status {
        status::cell_status(err.into())
    }

    /// Returns the daemon's managed [`super::disks::DiskPool`], or `ENOTSUP` if unconfigured.
    pub(super) fn disk_pool(&self) -> Result<&Arc<crate::disks::DiskPool>, Status> {
        disks_stats::disk_pool_of(&self.daemon)
    }

    /// Resolves `(tenant, cell)` to its canonical local cell directory across the managed disk
    /// pool, returning `ENOENT` if no disk on this host holds it.
    pub(super) async fn resolve_cell(
        &self,
        tenant: u64,
        cell: u64,
    ) -> Result<(cladefs_core::CellId, PathBuf), Status> {
        let id = status::cell_id(tenant, cell)?;
        crate::migration::handover::finish_pending_install(&self.daemon, id)
            .await
            .map_err(status)?;
        let path = daemon_cells::managed_cell_dir(self.disk_pool()?, id).await.map_err(status)?;
        Ok((id, path))
    }

    /// Resolves `(tenant, cell)` for migration hand-over / abort.
    pub(super) async fn resolve_migrating_cell(
        &self,
        tenant: u64,
        cell: u64,
    ) -> Result<(cladefs_core::CellId, PathBuf), Status> {
        let id = status::cell_id(tenant, cell)?;
        if let Some(path) = crate::migration::outgoing_path(&self.daemon, id) {
            return Ok((id, path));
        }
        self.resolve_cell(tenant, cell).await
    }
}

/// Server-side response stream for `Cladefsd.ServeVmCells`.
pub(super) type ServeVmCellsStream =
    std::pin::Pin<Box<dyn futures::Stream<Item = Result<ServeVmCellsResponse, Status>> + Send>>;

boxed_service! {
    impl Cladefsd for Control {
        type ServeVmCellsStream = ServeVmCellsStream;

        rpc create_cell(CreateCellRequest) -> CreateCellResponse = create_cell_rpc;
        rpc import_image(ImportImageRequest) -> ImportImageResponse = import_image_rpc;
        rpc import_memory(ImportMemoryRequest) -> ImportMemoryResponse = import_memory_rpc;
        rpc fork_cell(ForkCellRequest) -> ForkCellResponse = fork_cell_rpc;
        rpc warm_version(WarmVersionRequest) -> WarmVersionResponse = warm_version_rpc;
        rpc migrate_ephemeral_cell(MigrateEphemeralCellRequest)
            -> MigrateEphemeralCellResponse = migrate_ephemeral_cell_rpc;
        rpc hand_over_ephemeral_cell(HandOverEphemeralCellRequest)
            -> HandOverEphemeralCellResponse = hand_over_ephemeral_cell_rpc;
        rpc abort_ephemeral_migration(AbortEphemeralMigrationRequest)
            -> AbortEphemeralMigrationResponse = abort_ephemeral_migration_rpc;
        rpc wait_ephemeral_hand_over(WaitEphemeralHandOverRequest)
            -> WaitEphemeralHandOverResponse = wait_ephemeral_hand_over_rpc;
        rpc prepare_ephemeral_promotion(PrepareEphemeralPromotionRequest)
            -> PrepareEphemeralPromotionResponse = prepare_ephemeral_promotion_rpc;
        rpc promote_ephemeral_cell(PromoteEphemeralCellRequest)
            -> PromoteEphemeralCellResponse = promote_ephemeral_cell_rpc;
        rpc abort_ephemeral_promotion(AbortEphemeralPromotionRequest)
            -> AbortEphemeralPromotionResponse = abort_ephemeral_promotion_rpc;
        rpc serve9p(Serve9pRequest) -> Serve9pResponse = serve9p_rpc;
        rpc stop9p(Stop9pRequest) -> Stop9pResponse = stop9p_rpc;
        rpc list9p_exports(List9pExportsRequest) -> List9pExportsResponse = list9p_exports_rpc;
        rpc serve_nfs(ServeNfsRequest) -> ServeNfsResponse = serve_nfs_rpc;
        rpc stop_nfs(StopNfsRequest) -> StopNfsResponse = stop_nfs_rpc;
        rpc list_nfs_exports(ListNfsExportsRequest)
            -> ListNfsExportsResponse = list_nfs_exports_rpc;
        rpc decommission_host(DecommissionHostRequest)
            -> DecommissionHostResponse = decommission_host_rpc;
        rpc list_ephemeral_hosts(ListEphemeralHostsRequest)
            -> ListEphemeralHostsResponse = list_ephemeral_hosts_rpc;
        rpc serve_memory(ServeMemoryRequest) -> ServeMemoryResponse = serve_memory_rpc;
        rpc start_memory_post_copy(StartMemoryPostCopyRequest)
            -> StartMemoryPostCopyResponse = start_memory_post_copy_rpc;
        rpc serve_post_copy_memory(ServePostCopyMemoryRequest)
            -> ServeMemoryResponse = serve_post_copy_memory_rpc;
        rpc allow_cell_pre_copy(AllowCellPreCopyRequest)
            -> AllowCellPreCopyResponse = allow_cell_pre_copy_rpc;
        rpc cancel_cell_pre_copy(CancelCellPreCopyRequest)
            -> CancelCellPreCopyResponse = cancel_cell_pre_copy_rpc;
        rpc pre_copy_cell_handover(PreCopyCellHandoverRequest)
            -> PreCopyCellHandoverResponse = pre_copy_cell_handover_rpc;
        rpc quiesce_cell_handover(QuiesceCellHandoverRequest)
            -> QuiesceCellHandoverResponse = quiesce_cell_handover_rpc;
        rpc start_cell_handover(StartCellHandoverRequest)
            -> StartCellHandoverResponse = start_cell_handover_rpc;
        rpc receive_cell_handover(ReceiveCellHandoverRequest)
            -> ReceiveCellHandoverResponse = receive_cell_handover_rpc;
        rpc abort_cell_handover(AbortCellHandoverRequest)
            -> AbortCellHandoverResponse = abort_cell_handover_rpc;
        rpc finish_vm_migration(FinishVmMigrationRequest)
            -> FinishVmMigrationResponse = finish_vm_migration_rpc;
        rpc finish_host_migration(FinishHostMigrationRequest)
            -> FinishHostMigrationResponse = finish_host_migration_rpc;
        rpc wait_memory_post_copy(WaitMemoryPostCopyRequest)
            -> WaitMemoryPostCopyResponse = wait_memory_post_copy_rpc;
        rpc end_memory_post_copy(EndMemoryPostCopyRequest)
            -> EndMemoryPostCopyResponse = end_memory_post_copy_rpc;
        rpc delete_cell(DeleteCellRequest) -> DeleteCellResponse = delete_cell_rpc;
        rpc drop_cell(DropCellRequest) -> DropCellResponse = drop_cell_rpc;
        rpc resize_cell(ResizeCellRequest) -> ResizeCellResponse = resize_cell_rpc;
        rpc place_cell(PlaceCellRequest) -> PlaceCellResponse = place_cell_rpc;
        rpc make_public(MakePublicRequest) -> MakePublicResponse = make_public_rpc;
        rpc make_version(MakeVersionRequest) -> MakeVersionResponse = make_version_rpc;
        rpc list_versions(ListVersionsRequest) -> ListVersionsResponse = list_versions_rpc;
        rpc drop_versions(DropVersionsRequest) -> DropVersionsResponse = drop_versions_rpc;
        rpc share_version(ShareVersionRequest) -> ShareVersionResponse = share_version_rpc;
        rpc sync_cell(SyncCellRequest) -> SyncCellResponse = sync_cell_rpc;
        rpc stat_cell(StatCellRequest) -> StatCellResponse = stat_cell_rpc;
        rpc get_cell_disk_usage(GetCellDiskUsageRequest)
            -> GetCellDiskUsageResponse = get_cell_disk_usage_rpc;
        rpc list_cells(ListCellsRequest) -> ListCellsResponse = list_cells_rpc;
        rpc get_counters(GetCountersRequest) -> GetCountersResponse = get_counters_rpc;
        rpc get_stats(GetStatsRequest) -> GetStatsResponse = get_stats_rpc;
        rpc grant(GrantRequest) -> GrantResponse = grant_rpc;
        rpc revoke(RevokeRequest) -> RevokeResponse = revoke_rpc;
        rpc set_memory_limit(SetMemoryLimitRequest)
            -> SetMemoryLimitResponse = set_memory_limit_rpc;
        rpc set_memory_weight(SetMemoryWeightRequest)
            -> SetMemoryWeightResponse = set_memory_weight_rpc;
        rpc set_tenant_in_flight(SetTenantInFlightRequest)
            -> SetTenantInFlightResponse = set_tenant_in_flight_rpc;
        rpc shrink_memory(ShrinkMemoryRequest) -> ShrinkMemoryResponse = shrink_memory_rpc;
        rpc set_disk_limit(SetDiskLimitRequest) -> SetDiskLimitResponse = set_disk_limit_rpc;
        rpc get_tenant_disk(GetTenantDiskRequest) -> GetTenantDiskResponse = get_tenant_disk_rpc;
        rpc set_disk_weight(SetDiskWeightRequest) -> SetDiskWeightResponse = set_disk_weight_rpc;
        rpc set_scoped_peers(SetScopedPeersRequest) -> SetPeersResponse = set_scoped_peers_rpc;
        rpc shred_cell(ShredCellRequest) -> ShredCellResponse = shred_cell_rpc;
        rpc forget_tenant_keys(ForgetTenantKeysRequest)
            -> ForgetTenantKeysResponse = forget_tenant_keys_rpc;
        rpc shred_tenant(ShredTenantRequest) -> ShredTenantResponse = shred_tenant_rpc;
        rpc reload_kms(ReloadKmsRequest) -> ReloadKmsResponse = reload_kms_rpc;
        rpc list_disks(ListDisksRequest) -> ListDisksResponse = list_disks_rpc;
        rpc set_disk_governance(SetDiskGovernanceRequest)
            -> SetDiskGovernanceResponse = set_disk_governance_rpc;
        rpc serve_vm_cells(tonic::Streaming<ServeVmCellsRequest>)
            -> ServeVmCellsStream = serve_vm_cells_rpc;
        rpc verify_disk_dax(VerifyDiskDaxRequest) -> VerifyDiskDaxResponse = verify_disk_dax_rpc;
    }
}
