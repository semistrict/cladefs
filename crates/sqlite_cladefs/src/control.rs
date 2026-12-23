// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the extension's control of SQLite cells (board 16891), what `sqlite_cladefs_ext`'s
//! shared library exports beside its grants (`include/sqlite_cladefs.h`): making a cell, taking one
//! onto this host at a placement's fencing token, forking a live one, syncing, dropping this
//! host's copy and deleting, through the daemon's control API, for a program that speaks no gRPC
//! (workerd's cluster, board 16889).
//!
//! Each call blocks, on a runtime of its own over a connection of its own: a program calls one off
//! any thread an async runtime drives (`tokio::task::spawn_blocking`), as cells move seldom, once an
//! object's leadership does.

use cladefs::CellId;
use cladefs::cladefsd::control::proto::cladefsd_client::CladefsdClient;
use cladefs::cladefsd::control::proto::{
    CellKind, CreateCellRequest, DeleteCellRequest, DropCellRequest, DropVersionsRequest,
    ForkCellRequest, FsyncLevel, MakeVersionRequest, PlaceCellRequest, SyncCellRequest,
};
use cladefs::cladefsd::control::{self, errno};
use std::ffi::c_int;
use std::path::Path;
use tonic::transport::Channel;

/// A flag of [`create`], [`take`] and [`fork`]: wait for the cell's commits to reach
/// its durable volume (`FSYNC_LEVEL_WAL`).
pub const WAL: u32 = 1;
/// A flag of [`take`]: a cell whose head names another host's WAL is taken from what the bucket
/// holds, its commits that only that WAL held lost (`force_drop_wal`, board 16717).
pub const DROP_WAL: u32 = 2;

/// The bytes a cell's ID takes written (`TENANT/CELL`): 13 digits of base 32 each, at most, the
/// slash and a NUL.
pub const CELL_BYTES: usize = 28;

/// A call's failure: its errno, as the daemon says it, or `EIO` for a daemon not reached.
type Failed = c_int;

/// Translates a control RPC status to its errno, logging unexpected `EIO` failures.
fn rpc_errno(what: &str, status: tonic::Status) -> Failed {
    let errno = errno(&status).map_or(libc::EIO, |errno| errno.raw());
    // A refusal is the caller's to read by its errno; what else failed is said here.
    if errno == libc::EIO {
        log::error!("sqlite_cladefs: {what}: {status}");
    }
    errno
}

/// Runs `op` against the control API of the daemon listening at `socket`, on a runtime of its own:
/// its answer, or the errno it failed with.
fn with_client<T>(
    socket: &Path,
    what: &str,
    op: impl AsyncFnOnce(&mut CladefsdClient<Channel>) -> Result<T, Failed>,
) -> Result<T, Failed> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
    let runtime = runtime.map_err(|error| {
        log::error!("sqlite_cladefs: {what}: a runtime: {error}");
        libc::EIO
    })?;
    runtime.block_on(async {
        let mut client = control::connect(socket).await.map_err(|error| {
            log::error!("sqlite_cladefs: {what}: the control socket {}: {error}", socket.display());
            libc::EIO
        })?;
        op(&mut client).await
    })
}

/// Runs a single RPC `call` against the control API of the daemon listening at `socket`.
fn call<T>(
    socket: &Path,
    what: &str,
    call: impl AsyncFnOnce(&mut CladefsdClient<Channel>) -> Result<tonic::Response<T>, tonic::Status>,
) -> Result<T, Failed> {
    with_client(socket, what, async |client| {
        let answered = call(client).await.map_err(|status| rpc_errno(what, status))?;
        Ok(answered.into_inner())
    })
}

/// The fsync level `flags` ask for.
fn fsync(flags: u32) -> i32 {
    match flags & WAL {
        0 => FsyncLevel::Ordered as i32,
        _ => FsyncLevel::Wal as i32,
    }
}

/// Makes a new SQLite cell of `tenant`, holding `capacity` bytes at most, on the daemon whose
/// control socket is `socket`: its ID. `flags`: [`WAL`] alone.
pub fn create(socket: &Path, tenant: u64, capacity: u64, flags: u32) -> Result<CellId, Failed> {
    if flags & !WAL != 0 {
        return Err(libc::EINVAL);
    }
    let request = CreateCellRequest {
        capacity,
        tenant,
        kind: CellKind::Sqlite as i32,
        fsync: fsync(flags),
        ..CreateCellRequest::default()
    };
    let made = call(socket, "making a cell", async |client| client.create_cell(request).await)?;
    Ok(CellId { tenant: made.tenant, id: made.cell })
}

/// Takes the SQLite cell `cell` (`cell.id != 0`) onto this host at the placement whose fencing
/// token is `token` (`CreateCell` with its `cell`); or, if this host has a copy already, places
/// that copy at `token` (`PlaceCell`). `flags`: [`WAL`], [`DROP_WAL`].
///
/// The caller is responsible for assigning each distinct placement a strictly greater fencing token
/// than every earlier placement. A remote take with a strictly smaller token (`token < head.token`)
/// fails with `ESTALE`; an equal token (`token == head.token`) is accepted as an idempotent retry
/// and can replace a previous writer if reused on another host.
///
/// A copy this host kept while another host wrote the cell opens as the bucket holds the cell, its
/// own commits after; one whose own commits another writer moved past refuses to open (`ESTALE`):
/// drop it ([`drop_copy`]) then, and take the cell again. Placing an existing non-WAL local copy
/// with [`WAL`] (without [`DROP_WAL`]) fails with `ENOTSUP`: drop the local copy first.
pub fn take(
    socket: &Path,
    cell: CellId,
    token: u64,
    capacity: u64,
    flags: u32,
) -> Result<(), Failed> {
    if cell.id == 0 || flags & !(WAL | DROP_WAL) != 0 {
        return Err(libc::EINVAL);
    }
    let request = CreateCellRequest {
        capacity,
        token: Some(token),
        tenant: cell.tenant,
        cell: cell.id,
        kind: CellKind::Sqlite as i32,
        fsync: fsync(flags),
        force_drop_wal: flags & DROP_WAL != 0,
        ..CreateCellRequest::default()
    };
    with_client(socket, "taking a cell", async |client| {
        let err = match client.create_cell(request.clone()).await {
            Ok(_) => return Ok(()),
            Err(status) => rpc_errno("taking a cell", status),
        };
        if err != libc::EEXIST {
            return Err(err);
        }
        // A copy here: asked to drop another host's WAL, remove the local copy first so the cell
        // is taken fresh from the bucket with the requested durability level.
        if flags & DROP_WAL != 0 {
            client
                .drop_cell(DropCellRequest { tenant: cell.tenant, cell: cell.id })
                .await
                .map_err(|status| rpc_errno("dropping a cell", status))?;
            client
                .create_cell(request)
                .await
                .map_err(|status| rpc_errno("taking a cell", status))?;
            return Ok(());
        }
        // PlaceCell verifies `require_fsync` atomically under the cell's exclusive hold before
        // mutating local or bucket state, refusing non-WAL copies with ENOTSUP when WAL is asked.
        let place = PlaceCellRequest {
            token,
            tenant: cell.tenant,
            cell: cell.id,
            require_fsync: (flags & WAL != 0).then_some(FsyncLevel::Wal as i32),
        };
        let placed = client
            .place_cell(place)
            .await
            .map_err(|status| rpc_errno("placing a cell", status))?
            .into_inner();
        // Older daemons ignore unknown `require_fsync` and leave `PlaceCellResponse.fsync` unset;
        // require explicit confirmation of `FSYNC_LEVEL_WAL` before reporting WAL placement.
        if flags & WAL != 0 && placed.fsync != Some(FsyncLevel::Wal as i32) {
            return Err(libc::ENOTSUP);
        }
        Ok(())
    })
}

/// Forks the SQLite cell `cell` (`cell.id != 0`), live on this host, as it is now: cuts a fenced
/// immutable version (`MakeVersion`), forks it (`ForkCell`) into a new cell placed at `token`, and
/// drops the temporary version (`DropVersions`). `flags`: [`WAL`] alone.
pub fn fork(socket: &Path, cell: CellId, token: u64, flags: u32) -> Result<CellId, Failed> {
    if cell.id == 0 || flags & !WAL != 0 {
        return Err(libc::EINVAL);
    }
    with_client(socket, "forking a cell", async |client| {
        let version = client
            .make_version(MakeVersionRequest {
                tenant: cell.tenant,
                cell: cell.id,
                ..MakeVersionRequest::default()
            })
            .await
            .map_err(|status| rpc_errno("making a version to fork", status))?
            .into_inner()
            .version;
        let request = ForkCellRequest {
            version,
            tenant: cell.tenant,
            cell: cell.id,
            token: Some(token),
            fsync: fsync(flags),
            ..ForkCellRequest::default()
        };
        let forked = client
            .fork_cell(request)
            .await
            .map(|response| response.into_inner())
            .map_err(|status| rpc_errno("forking a cell", status));
        // Always release the private temporary version cut for this fork without touching any
        // other versions on the source cell; a successful fork has already inherited its extents.
        let dropped = client
            .drop_versions(DropVersionsRequest {
                tenant: cell.tenant,
                cell: cell.id,
                versions: vec![version],
            })
            .await
            .map_err(|status| rpc_errno("dropping temporary fork version", status));
        match (forked, dropped) {
            (Ok(forked), Ok(_)) => Ok(CellId { tenant: forked.tenant, id: forked.cell }),
            // ForkCell already committed and returned the new cell ID; returning an error here
            // would leak the created cell without its ID, so log the cleanup failure and return
            // the fork ID.
            (Ok(forked), Err(drop_err)) => {
                log::warn!(
                    "sqlite_cladefs: failed to drop temporary fork version {version} of {cell}: \
                     errno {drop_err}"
                );
                Ok(CellId { tenant: forked.tenant, id: forked.cell })
            }
            (Err(fork_err), Ok(_)) => Err(fork_err),
            (Err(fork_err), Err(drop_err)) => {
                log::warn!(
                    "sqlite_cladefs: failed to drop temporary fork version {version} of {cell} \
                     after fork failed (errno {fork_err}): errno {drop_err}"
                );
                Err(fork_err)
            }
        }
    })
}

/// Waits until the bucket holds every commit `cell` made before the call.
pub fn sync(socket: &Path, cell: CellId) -> Result<(), Failed> {
    if cell.id == 0 {
        return Err(libc::EINVAL);
    }
    let request = SyncCellRequest { tenant: cell.tenant, cell: cell.id };
    call(socket, "syncing a cell", async |client| client.sync_cell(request).await).map(|_| ())
}

/// Deletes this host's copy of `cell`, the bucket's kept: what only the copy held goes with it.
pub fn drop_copy(socket: &Path, cell: CellId) -> Result<(), Failed> {
    if cell.id == 0 {
        return Err(libc::EINVAL);
    }
    let request = DropCellRequest { tenant: cell.tenant, cell: cell.id };
    call(socket, "dropping a cell", async |client| client.drop_cell(request).await).map(|_| ())
}

/// Deletes `cell`, the bucket's copy too: what forks of it share stays theirs.
pub fn delete(socket: &Path, cell: CellId) -> Result<(), Failed> {
    if cell.id == 0 {
        return Err(libc::EINVAL);
    }
    let request = DeleteCellRequest { tenant: cell.tenant, cell: cell.id };
    call(socket, "deleting a cell", async |client| client.delete_cell(request).await).map(|_| ())
}
