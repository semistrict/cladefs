// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Tenant grants, memory/disk quotas, peer configuration, key shredding, and KMS reload RPCs.

use super::Control;
use super::proto::*;
use super::status::{cell_id, reply, saying, status};
use crate::cells;
use crate::disk;
use crate::memory;
use crate::storage;
use cladefs_core::Errno;
use std::sync::Arc;
use tonic::{Request, Response, Status};

/// cladefs: what a host forgot of a tenant's or a cell's keys, as the API has it (TASK-411.7).
fn forgotten_of(forgotten: cladefs_core::bucket::Forgotten) -> Forgotten {
    let count = |count: usize| u32::try_from(count).unwrap_or(u32::MAX);
    let cladefs_core::bucket::Forgotten { stores, rings, kept, extents, bytes } = forgotten;
    Forgotten { stores: count(stores), rings: count(rings), kept: count(kept), extents, bytes }
}

impl Control {
    pub(super) async fn grant_rpc(
        &self,
        request: Request<GrantRequest>,
    ) -> Result<Response<GrantResponse>, Status> {
        let GrantRequest { tenant, uid, gid } = request.into_inner();
        let pool = Arc::clone(self.disk_pool()?);
        let grants = self.grants.clone();
        let all_dirs = match pool.ensure_tenant_dirs(tenant).await {
            Ok(dirs) => dirs,
            Err(errno) => return reply(Err(errno)),
        };
        let granted = cells::blocking(move || {
            let socket = grants.grant_many(tenant, &all_dirs, (uid, gid))?;
            let socket = socket.into_os_string().into_string().map_err(|_| Errno::EINVAL)?;
            Ok(GrantResponse { socket })
        });
        reply(granted.await)
    }

    pub(super) async fn revoke_rpc(
        &self,
        request: Request<RevokeRequest>,
    ) -> Result<Response<RevokeResponse>, Status> {
        let tenant = request.into_inner().tenant;
        let grants = self.grants.clone();
        reply(cells::blocking(move || grants.revoke(tenant).map(|()| RevokeResponse {})).await)
    }

    pub(super) async fn set_memory_limit_rpc(
        &self,
        request: Request<SetMemoryLimitRequest>,
    ) -> Result<Response<SetMemoryLimitResponse>, Status> {
        let SetMemoryLimitRequest { tenant, bytes } = request.into_inner();
        reply(memory::set_limit_on(&self.daemon, tenant, bytes).map(|()| SetMemoryLimitResponse {}))
    }

    pub(super) async fn set_memory_weight_rpc(
        &self,
        request: Request<SetMemoryWeightRequest>,
    ) -> Result<Response<SetMemoryWeightResponse>, Status> {
        let SetMemoryWeightRequest { tenant, weight } = request.into_inner();
        reply(
            memory::set_weight_on(&self.daemon, tenant, weight)
                .map(|()| SetMemoryWeightResponse {}),
        )
    }

    pub(super) async fn set_tenant_in_flight_rpc(
        &self,
        request: Request<SetTenantInFlightRequest>,
    ) -> Result<Response<SetTenantInFlightResponse>, Status> {
        let SetTenantInFlightRequest { tenant, bytes } = request.into_inner();
        reply(
            memory::set_in_flight_on(&self.daemon, tenant, bytes)
                .map(|()| SetTenantInFlightResponse {}),
        )
    }

    pub(super) async fn shrink_memory_rpc(
        &self,
        request: Request<ShrinkMemoryRequest>,
    ) -> Result<Response<ShrinkMemoryResponse>, Status> {
        bucket_cell::buggify::maybe_yield("control::shrink_memory").await;
        let ShrinkMemoryRequest { tenant, target_bytes } = request.into_inner();
        if tenant == 0 {
            self.daemon.versions.clear_block_readers();
        } else {
            self.daemon.versions.invalidate_tenant_block_readers(tenant);
        }
        // cladefs: on the call's task: its evictions' passes are synchronous, and it waits for the
        // pages they evict holding no thread (board 2946).
        let shrunk = memory::shrink_on(&self.daemon, tenant, target_bytes).await;
        reply(shrunk.map(|bytes| ShrinkMemoryResponse { bytes }))
    }

    pub(super) async fn set_disk_limit_rpc(
        &self,
        request: Request<SetDiskLimitRequest>,
    ) -> Result<Response<SetDiskLimitResponse>, Status> {
        let SetDiskLimitRequest { tenant, bytes } = request.into_inner();
        reply(disk::set_limit_on(&self.daemon, tenant, bytes).map(|()| SetDiskLimitResponse {}))
    }

    pub(super) async fn get_tenant_disk_rpc(
        &self,
        request: Request<GetTenantDiskRequest>,
    ) -> Result<Response<GetTenantDiskResponse>, Status> {
        let tenant = request.into_inner().tenant;
        let response = |disk::Counted { bytes, limit, reserved }| GetTenantDiskResponse {
            bytes,
            limit_bytes: limit,
            reserved_bytes: reserved,
        };
        reply(disk::count_on(&self.daemon, tenant).map(response))
    }

    pub(super) async fn set_disk_weight_rpc(
        &self,
        request: Request<SetDiskWeightRequest>,
    ) -> Result<Response<SetDiskWeightResponse>, Status> {
        let SetDiskWeightRequest { tenant, weight } = request.into_inner();
        reply(disk::set_weight_on(&self.daemon, tenant, weight).map(|()| SetDiskWeightResponse {}))
    }

    pub(super) async fn set_scoped_peers_rpc(
        &self,
        request: Request<SetScopedPeersRequest>,
    ) -> Result<Response<SetPeersResponse>, Status> {
        let _update = self.daemon.peers_update.lock().await;
        let SetScopedPeersRequest { peers } = request.into_inner();
        let resolved = match crate::peers::resolve_scoped_peers(&self.daemon, peers) {
            Ok(resolved) => resolved,
            Err(errno) => return reply(Err(errno)),
        };
        reply(
            crate::peers::set_local_with_zones_on(&self.daemon, resolved)
                .map(|()| SetPeersResponse {}),
        )
    }

    pub(super) async fn shred_cell_rpc(
        &self,
        request: Request<ShredCellRequest>,
    ) -> Result<Response<ShredCellResponse>, Status> {
        let ShredCellRequest { tenant, cell } = request.into_inner();
        let cell = cell_id(tenant, cell)?;
        self.daemon.versions.invalidate_cell_block_readers(cell);
        let bucket = storage::daemon_bucket_on(&self.daemon).map_err(status)?;
        let shredded = cladefs_core::bucket::shred_cell_on(&self.daemon.host, &bucket, cell)
            .await
            .map_err(|err| {
                let failure = local_cell::upload::Failure::Bucket(err);
                let errno = cladefs_core::bucket::errno(&failure).unwrap_or(Errno::EIO);
                log::error!("cladefsd: shredding cell {cell}: {failure}");
                saying(errno, format!("shredding cell {cell}: {failure}"))
            })?;
        let (removed, forgotten) = shredded;
        let keks_removed = u32::try_from(removed).unwrap_or(u32::MAX);
        Ok(Response::new(ShredCellResponse {
            keks_removed,
            forgotten: Some(forgotten_of(forgotten)),
        }))
    }

    pub(super) async fn forget_tenant_keys_rpc(
        &self,
        request: Request<ForgetTenantKeysRequest>,
    ) -> Result<Response<ForgetTenantKeysResponse>, Status> {
        let ForgetTenantKeysRequest { tenant, why } = request.into_inner();
        self.daemon.versions.invalidate_tenant_block_readers(tenant);
        let why = match why.is_empty() {
            true => {
                format!("tenant {tenant}: its KEK is revoked or destroyed, the control API says")
            }
            false => why,
        };
        let scope = bucket_cell::keys::Scope::Tenant(tenant);
        let host = Arc::clone(&self.daemon.host);
        let forgotten =
            cells::blocking(move || Ok(cladefs_core::bucket::forget_on(&host, scope, &why))).await;
        reply(
            forgotten.map(|forgotten| ForgetTenantKeysResponse {
                forgotten: Some(forgotten_of(forgotten)),
            }),
        )
    }

    pub(super) async fn shred_tenant_rpc(
        &self,
        request: Request<ShredTenantRequest>,
    ) -> Result<Response<ShredTenantResponse>, Status> {
        use cladefs_core::bucket::ShredError;
        let ShredTenantRequest { tenant } = request.into_inner();
        self.daemon.versions.invalidate_tenant_block_readers(tenant);
        let (destroyed, forgotten) =
            cladefs_core::bucket::shred_tenant_on(&self.daemon.host, tenant).await.map_err(
                |err| {
                    let errno = match &err {
                        ShredError::InvalidTenant(_) => Errno::EINVAL,
                        ShredError::Unsupported(_) => Errno::ENOTSUP,
                        ShredError::Failed(_) => Errno::EIO,
                    };
                    log::error!("cladefsd: shredding tenant {tenant}: {err}");
                    saying(errno, err.to_string())
                },
            )?;
        let shredded_now = destroyed == bucket_cell::bucket_kms::Destroyed::Now;
        Ok(Response::new(ShredTenantResponse {
            shredded_now,
            forgotten: Some(forgotten_of(forgotten)),
        }))
    }

    pub(super) async fn reload_kms_rpc(
        &self,
        request: Request<ReloadKmsRequest>,
    ) -> Result<Response<ReloadKmsResponse>, Status> {
        use bucket_cell::bucket_kms::Unreloaded;
        let ReloadKmsRequest {} = request.into_inner();
        let reloaded =
            cladefs_core::bucket::reload_kms_on(&self.daemon.host).await.map_err(|refused| {
                let errno = match &refused {
                    Unreloaded::Malformed(_) => Errno::EINVAL,
                    Unreloaded::InUse(_) => Errno::EBUSY,
                    Unreloaded::Unreached(_) => Errno::EIO,
                    Unreloaded::Unsupported(_) => Errno::ENOTSUP,
                };
                log::error!("cladefsd: reloading the KMS: {refused}");
                saying(errno, format!("reloading the KMS: {refused}"))
            })?;
        let ids = |ids: Vec<extent_keys::kms::master::MasterKeyId>| {
            ids.iter().map(ToString::to_string).collect()
        };
        let master_keys = (reloaded.master_keys.into_iter())
            .map(|changed| MasterKeysReloaded {
                bucket: changed.bucket.into(),
                added: ids(changed.added),
                removed: ids(changed.removed),
            })
            .collect();
        Ok(Response::new(ReloadKmsResponse { renamed: reloaded.renamed, master_keys }))
    }
}
