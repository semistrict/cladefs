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
    CellKind, CreateCellRequest, DeleteCellRequest, DropCellRequest, ForkCellRequest, FsyncLevel,
    MakeVersionRequest, PlaceCellRequest, SyncCellRequest,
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

/// Runs `call` against the control API of the daemon listening at `socket`, on a runtime of its
/// own: its answer, or the errno it failed with.
fn call<T>(
    socket: &Path,
    what: &str,
    call: impl AsyncFnOnce(&mut CladefsdClient<Channel>) -> Result<tonic::Response<T>, tonic::Status>,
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
        let answered = call(&mut client).await.map_err(|status| {
            let errno = errno(&status).map_or(libc::EIO, |errno| errno.raw());
            // A refusal is the caller's to read by its errno; what else failed is said here.
            if errno == libc::EIO {
                log::error!("sqlite_cladefs: {what}: {status}");
            }
            errno
        })?;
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

/// Takes the SQLite cell `cell` onto this host at the placement whose fencing token is `token`,
/// greater than every earlier placement's of it, so that the writer it had is fenced
/// (`CreateCell` with its `cell`); or, if this host has a copy already, places that copy at `token`
/// (`PlaceCell`). `flags`: [`WAL`], [`DROP_WAL`].
///
/// A copy this host kept while another host wrote the cell opens as the bucket holds the cell, its
/// own commits after; one whose own commits another writer moved past refuses to open (`ESTALE`):
/// drop it ([`drop_copy`]) then, and take the cell again.
pub fn take(
    socket: &Path,
    cell: CellId,
    token: u64,
    capacity: u64,
    flags: u32,
) -> Result<(), Failed> {
    if flags & !(WAL | DROP_WAL) != 0 {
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
    match call(socket, "taking a cell", async |client| client.create_cell(request.clone()).await) {
        Ok(_) => Ok(()),
        // A copy here: placed at `token` (PlaceCell, which checks no WAL: its opening does, and
        // refuses one another host's WAL holds, EBUSY). Asked to drop that WAL, the copy goes
        // first, as only a taking from the bucket can drop it.
        Err(libc::EEXIST) if flags & DROP_WAL != 0 => {
            drop_copy(socket, cell)?;
            call(socket, "taking a cell", async |client| client.create_cell(request).await)?;
            Ok(())
        }
        Err(libc::EEXIST) => {
            let request = PlaceCellRequest { token, tenant: cell.tenant, cell: cell.id };
            call(socket, "placing a cell", async |client| client.place_cell(request).await)?;
            Ok(())
        }
        Err(errno) => Err(errno),
    }
}

/// Forks the SQLite cell `cell`, live on this host, as it is now: cuts a fenced immutable version
/// (`MakeVersion`) and forks it (`ForkCell`) into a new cell placed at `token`. `flags`: [`WAL`]
/// alone.
pub fn fork(socket: &Path, cell: CellId, token: u64, flags: u32) -> Result<CellId, Failed> {
    if flags & !WAL != 0 {
        return Err(libc::EINVAL);
    }
    let version = call(socket, "making a version to fork", async |client| {
        client
            .make_version(MakeVersionRequest {
                tenant: cell.tenant,
                cell: cell.id,
                ..MakeVersionRequest::default()
            })
            .await
    })?
    .version;
    let request = ForkCellRequest {
        version,
        tenant: cell.tenant,
        cell: cell.id,
        token: Some(token),
        fsync: fsync(flags),
        ..ForkCellRequest::default()
    };
    let forked = call(socket, "forking a cell", async |client| client.fork_cell(request).await)?;
    Ok(CellId { tenant: forked.tenant, id: forked.cell })
}

/// Waits until the bucket holds every commit `cell` made before the call.
pub fn sync(socket: &Path, cell: CellId) -> Result<(), Failed> {
    let request = SyncCellRequest { tenant: cell.tenant, cell: cell.id };
    call(socket, "syncing a cell", async |client| client.sync_cell(request).await).map(|_| ())
}

/// Deletes this host's copy of `cell`, the bucket's kept: what only the copy held goes with it.
pub fn drop_copy(socket: &Path, cell: CellId) -> Result<(), Failed> {
    let request = DropCellRequest { tenant: cell.tenant, cell: cell.id };
    call(socket, "dropping a cell", async |client| client.drop_cell(request).await).map(|_| ())
}

/// Deletes `cell`, the bucket's copy too: what forks of it share stays theirs.
pub fn delete(socket: &Path, cell: CellId) -> Result<(), Failed> {
    let request = DeleteCellRequest { tenant: cell.tenant, cell: cell.id };
    call(socket, "deleting a cell", async |client| client.delete_cell(request).await).map(|_| ())
}
