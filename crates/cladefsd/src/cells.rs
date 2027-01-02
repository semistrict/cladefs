// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The daemon's cells, by the paths that name them: those VM processes' connections have open,
//! and what the daemon does to a cell by its path, for a connection or the control API
//! ([`super::control`]), holding it meanwhile, so that no connection opens it then.
//!
//! What the control API asks for is a future (TASK-43.6): its waits, for uploads, a guest's
//! answer, and a connection's letting a cell go, hold no thread, and its cells' I/O runs on the
//! runtime's blocking threads ([`blocking`]), as do opening and closing a cell, which waits for
//! another process's lock of it, and its cell's take from object storage.
//!
//! Who holds a cell, and the cell in memory ([`LiveCell`]), is the daemon's one table's
//! (`crate::cell_table`, TASK-160.8), each hold a value that lets the cell go as it is dropped. There
//! is one cell in memory however many use it, each through a view of its own ([`OpenCell`]), which
//! has its user's hold: its writer, if a connection writes it, which the daemon's work on it goes
//! through; or the daemon. It stays there until all of it is uploaded and nobody has it
//! ([`in_memory`]), so that a VM that comes back attaches to its cell as it is.

use crate::Daemon;
use crate::disks::DiskPool;
use crate::storage::{daemon_bucket_on, part_cache, upload_closed, upload_interval_on};
use bucket_cell::cell::Kind;
use cladefs_core::cell_table::{self, CellTable, Holding};
use cladefs_core::open_cell::{LiveCell, Opening, release};
use cladefs_core::pages::Arena;
use cladefs_core::read_only::VersionReader;
use cladefs_core::{CellId, CellOf, Errno, ExtentInfo, OpenCell};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

mod capacity;
mod delete;
mod fork;
mod hold;
mod leftovers;
mod live;
mod open;
mod stat;
mod wal;

pub(crate) use capacity::*;
pub(crate) use delete::*;
pub(crate) use fork::*;
pub(crate) use hold::*;
pub(crate) use leftovers::*;
pub(crate) use live::*;
pub(crate) use open::*;
pub(crate) use stat::*;
pub(crate) use wal::*;

/// The daemon's cells, by their keys ([`cell_dir_key`]): who holds each, a writer (a VM process's
/// connection, or a cell embedded in the daemon's process) or the daemon working on it, and the
/// cell in memory, whoever holds it.
pub(super) type Table = CellTable<dyn CellWriter, LiveCell>;

/// A cell held (`daemon.table`): by a writer, or by the daemon working on it, which no writer
/// opens meanwhile; until it is dropped.
pub(super) type Hold = cell_table::Hold<dyn CellWriter, LiveCell>;

/// cladefs: what writes a cell the daemon holds (board 13909): a VM process's connection
/// ([`crate::server::Connection`]), or a cell the daemon's own process has open, with no VM process
/// ([`crate::embedded::EmbeddedCell`]). What the daemon's work on a cell asks of its writer.
pub(super) trait CellWriter: cell_table::Writer {
    /// Its cell, once open.
    fn cell(&self) -> Option<&Arc<OpenCell>>;
    /// Drains any buffered async commits already acknowledged to this writer's client (such as a
    /// daemon-managed `BlockImage`'s coalesced `Ordered` flusher) into the open cell before a
    /// control operation uploads, versions, forks, or quiesces the cell.
    fn drain_pending(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), Errno>> + Send + '_>> {
        Box::pin(std::future::ready(Ok(())))
    }
    /// Sets its cell's capacity to `capacity` bytes (the control API's `ResizeCell`), as its user,
    /// a guest or the process, agrees.
    fn resize(
        &self,
        capacity: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), Errno>> + Send + '_>>;
    /// The PID of the VM process it writes its cell for, that process's own while this isn't
    /// [going](cell_table::Writer::going): none of one in the daemon's own process, whose VMs, a
    /// test's or an embedder's, it doesn't tell apart.
    fn vm_process(&self) -> std::io::Result<Option<libc::pid_t>>;
    /// It, if it is a VM process's connection.
    #[cfg_attr(
        not(all(target_os = "linux", not(madsim))),
        allow(dead_code, reason = "used only on non-madsim Linux builds")
    )]
    fn connection(self: Arc<Self>) -> Option<Arc<crate::server::Connection>>;
}

/// An ephemeral cell that the VM process `pid` has open, a disk's or its memory's, if it has any.
pub(super) fn ephemeral_cell_of(
    daemon: &Daemon,
    pid: libc::pid_t,
) -> std::io::Result<Option<CellId>> {
    for (key, cell) in daemon.table.cells() {
        if cell.is_ephemeral()
            && let Some(writer) = daemon.table.writer(&key)
            && writer.vm_process()? == Some(pid)
            && !writer.going()
        {
            return Ok(Some(cell.cell()));
        }
    }
    Ok(None)
}

/// Holds the cell `key` names on `daemon` for `connection` to write it, once a connection whose VM
/// process is gone lets it go, or the daemon, waiting at most [`CLOSING_WAIT`] (`EBUSY`), holding no
/// thread meanwhile: `EBUSY` while a connection not going writes it.
pub(super) async fn hold_to_write(
    daemon: &Daemon,
    key: &Path,
    connection: Weak<dyn CellWriter>,
) -> Result<Hold, Errno> {
    daemon.table.hold_to_write(key, connection, CLOSING_WAIT).await
}

/// How long holding a cell waits for a connection whose VM process is gone, or the daemon at work on
/// the cell, to let it go: as a VM restored from a snapshot at once opens the cell its VM had
/// (TASK-39.1). Must exceed two `ZOMBIE_HOLD`s (16 s) so an in-flight `head::take` or close step
/// delayed by bucket tail latency does not return `EBUSY`.
pub(super) const CLOSING_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// cladefs: how long control operations (`SyncCell`, `MakeVersion`, `DeleteCell`, `DropVersions`,
/// `ShareVersion`, `Versions`, `StatCell`, `LogicalCapacity`, `ForkCell`, `PlaceCell`,
/// `MakePublic`) wait for a going connection's close upload/checkpoint or another daemon operation
/// to release the cell (board 16200, board 16427): waiting only [`CLOSING_WAIT`] returned `EBUSY`
/// whenever a closing connection's segment upload / checkpoint PUT and acknowledgement took more than
/// 10 s over a slow uplink, even though nobody else held the cell. Live non-going writers are
/// either used directly (where allowed) or refused `EBUSY` immediately (for exclusive ops like
/// `DeleteCell`), mounted cells fail `EBUSY` immediately, and caller disconnects still abort the
/// RPC promptly via `until_gone`.
pub(crate) const CLOSE_WAIT: std::time::Duration = std::time::Duration::MAX;

/// The path that names the cell at `path` in the daemon's [`table`]: whichever way a request
/// names it.
pub(super) fn cell_dir_key(path: &Path) -> PathBuf {
    local_cell::upload::blocking(|| {
        // sync host_fs: synchronous table/grant key canonicalization called from lock guards and sync APIs.
        if let Ok(path) = host_fs::canonicalize(&path) {
            return path;
        }
        // A cell not yet made: where it will be.
        // sync host_fs: synchronous table/grant key canonicalization called from lock guards and sync APIs.
        match (path.parent().map(host_fs::canonicalize), path.file_name()) {
            (Some(Ok(parent)), Some(name)) => parent.join(name),
            _ => path.to_owned(),
        }
    })
}

#[cfg(all(any(test, feature = "testing"), not(madsim)))]
pub fn daemon_bucket() -> Result<Arc<bucket_cell::object_bucket::ObjectBucket>, Errno> {
    daemon_bucket_on(Daemon::process())
}

#[cfg(all(test, target_os = "linux", not(madsim)))]
pub(super) fn use_bucket(bucket: impl Into<Arc<bucket_cell::object_bucket::ObjectBucket>>) {
    crate::storage::use_bucket_on(Daemon::process(), bucket);
}

#[cfg(all(test, feature = "shuttle"))]
mod shuttle_tests {
    use super::*;
    use shuttle::{future::block_on, thread};
    use std::time::Duration;

    #[test]
    fn exclusive_operations_and_fork_openers_cannot_overlap() {
        shuttle::check_random(
            || {
                let daemon = Daemon::new();
                let path = Path::new("pending-cell");
                let fork = {
                    let daemon = daemon.clone();
                    thread::spawn(move || {
                        match block_on(hold_within(&daemon, path, Duration::ZERO)) {
                            Ok(held) => {
                                thread::yield_now();
                                assert!(daemon.table.try_hold(&cell_dir_key(path)).is_none());
                                drop(held);
                            }
                            Err(errno) => assert_eq!(errno, Errno::EBUSY),
                        }
                    })
                };
                match block_on(hold_alone_within(&daemon, path, Duration::ZERO)) {
                    Ok(held) => {
                        thread::yield_now();
                        assert!(daemon.table.try_hold(&cell_dir_key(path)).is_none());
                        drop(held);
                    }
                    Err(errno) => assert_eq!(errno, Errno::EBUSY),
                }
                fork.join().unwrap();
                // Neither a failed claim nor a completed operation may prevent the next migration.
                drop(block_on(hold_alone_within(&daemon, path, Duration::ZERO)).unwrap());
            },
            32,
        );
    }
}
