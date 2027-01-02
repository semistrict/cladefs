// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Cells deleted, dropped and given up, and the removal of their directories
//! ([`local_cell::Stage::Removing`]): from when one begins, nothing finds a cell there, and what fails
//! to go is tried again until it does ([`crate::copies::sweep_all`]).

use super::*;
use bucket_cell::lifecycle::UnmadeHead;

/// The ephemeral cell in the directory at `path` on `daemon`, if one is, whose files are all there is
/// of it.
fn ephemeral_at(daemon: &Daemon, path: &Path) -> Option<CellId> {
    let described = daemon.host.local().cell_at(path)?;
    described.ephemeral.then_some(described.cell)
}

/// Whether nothing of what is at `path` on `daemon` is ever its bucket's to get: of an ephemeral cell,
/// or of a cell at a version.
pub(crate) fn never_uploads(daemon: &Daemon, path: &Path) -> bool {
    let described = daemon.host.local().cell_at(path);
    described.is_some_and(|cell| cell.ephemeral || cell.version.is_some())
}

/// Whether a cell is in the directory at `path` on `daemon`, or is being made there.
pub(crate) fn is_cell(daemon: &Daemon, path: &Path) -> bool {
    daemon.host.local().cell_at(path).is_some()
}

/// Deletes the cell at `path` on `daemon`, and its branch in its bucket: `EBUSY` while a connection
/// has it open.
pub(crate) async fn delete(daemon: &Arc<Daemon>, path: PathBuf) -> Result<(), CellError> {
    delete_alone(daemon, path, true).await
}

/// Deletes the cell at `path` on `daemon` alone, its branch in its bucket left as it is, but for an
/// ephemeral cell, which is nowhere else.
pub(crate) async fn drop_here(daemon: &Arc<Daemon>, path: PathBuf) -> Result<(), CellError> {
    delete_alone(daemon, path, false).await
}

/// Deletes the cell at `path` on `daemon`, and its branch in its bucket if `in_bucket`.
async fn delete_alone(
    daemon: &Arc<Daemon>,
    path: PathBuf,
    in_bucket: bool,
) -> Result<(), CellError> {
    // Before the cell is held, as a hand-over of it takes them in this order too (review 331
    // #1953/#1957).
    let ephemeral = ephemeral_at(daemon, &path);
    let _taking = match ephemeral {
        Some(cell) => Some(crate::migration::target::taking_cancelable(daemon, cell).await?),
        None => None,
    };
    // Ephemeral cells have no durable copy outside this host, so `DropCell` destroys them and must
    // end `<child>head` in the bucket just like `DeleteCell` (storage v11).
    let whole = in_bucket || ephemeral.is_some();
    let _held = match whole {
        // Ended in its bucket first if it is in memory: its commits need go nowhere then.
        true => hold_given_up(daemon, &path, true).await?,
        // All it has is uploaded, its copy here alone going.
        false => hold_alone_within(daemon, &path, CLOSE_WAIT).await?,
    };
    bucket_cell::buggify::maybe_yield("cells::delete_alone").await;
    let deleted = match whole {
        true => {
            let token = || cladefs_core::host_cell::token_on(&daemon.host);
            cladefs_core::host_cell::delete_on(&daemon.host, &path, token).await
        }
        false => {
            // Offered to another host, whose move may land yet, or never: this may be all there is
            // of its last commits. What ends its branch too ends the offer with it. Or brought by a
            // hand-over that isn't done.
            crate::copies::refuse_handed_over(daemon, &path)?;
            cladefs_core::host_cell::drop_on(&daemon.host, &path).await
        }
    };
    deleted.map_err(|err| error_of(format_args!("deleting {}", path.display()), err))?;
    no_cell_any_more(daemon, &path);
    Ok(())
}

/// Forgets what `daemon` keeps of the cell that was in the directory at `path`.
fn no_cell_any_more(daemon: &Daemon, path: &Path) {
    remove_upload_interval(daemon, path);
    if let Some(pool) = daemon.disk_pool() {
        pool.forget(path);
    }
}

/// Has the directory at `path`, which `hold` holds, be no cell's from now on, and go, with what there
/// is of the cell in memory; and first, if `owes` says one, the head that its making made in its
/// bucket, unless another writer has it. What fails is said, and left for
/// [`crate::copies::sweep_all`].
pub(crate) async fn remove_held(
    daemon: &Arc<Daemon>,
    path: &Path,
    hold: &Arc<Hold>,
    owes: Option<UnmadeHead>,
) {
    daemon.host.local().begin_removal(path, owes);
    if let Err(err) = go_on_removing(daemon, path, hold).await {
        log::warn!("cladefsd: removing {}, for later: {err}", path.display());
    }
}

/// Goes on with the removal of the directory at `path`, if one is under way: waiting at most `wait`
/// for whoever holds it (`EBUSY`).
pub(crate) async fn finish_removal(
    daemon: &Arc<Daemon>,
    path: &Path,
    wait: std::time::Duration,
) -> Result<(), Errno> {
    let hold = hold_as_it_is(daemon, path, wait).await?;
    match is_cell(daemon, path) {
        true => Ok(()),
        false => go_on_removing(daemon, path, &hold).await,
    }
}

/// Goes on with the removal of the directory at `path`, which `hold` holds and no cell is in.
///
/// Its future boxed, made in a frame of its own, as [`open_cell_at`]'s (board 16360):
/// `Connection::open_held` awaits it too.
fn go_on_removing<'a>(
    daemon: &'a Arc<Daemon>,
    path: &'a Path,
    hold: &'a Arc<Hold>,
) -> futures::future::BoxFuture<'a, Result<(), Errno>> {
    Box::pin(async move {
        no_cell_any_more(daemon, path);
        give_up_held(daemon, path, hold).await?;
        if bucket_cell::buggify_fault!("cells::go_on_removing", 0.10) {
            return Err(Errno::EIO);
        }
        let gone = cladefs_core::host_cell::finish_removal_on(&daemon.host, path).await;
        gone.map_err(|failure| {
            let err = cladefs_core::bucket::failed(failure);
            errno_of(format_args!("removing {}", path.display()), err)
        })
    })
}
