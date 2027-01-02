// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The daemon's holds of its cells, and closing a cell held.

use super::*;
use std::time::Duration;

/// Holds the cell at `path` for `daemon`, which no connection opens meanwhile.
pub(crate) async fn hold(daemon: &Daemon, path: &Path) -> Result<Hold, Errno> {
    hold_within(daemon, path, CLOSING_WAIT).await
}

/// cladefs: holds the cell at `path` for `daemon`, as [`hold`] does, waiting at most `wait`.
pub(super) async fn hold_within(
    daemon: &Daemon,
    path: &Path,
    wait: Duration,
) -> Result<Hold, Errno> {
    daemon.table.hold_async(&cell_dir_key(path), wait).await
}

/// Holds the cell at `path` for `daemon` as it is, in memory or not, as [`hold`] does, waiting at most
/// `wait`.
pub(crate) async fn hold_as_it_is(
    daemon: &Daemon,
    path: &Path,
    wait: Duration,
) -> Result<Arc<Hold>, Errno> {
    hold_within(daemon, path, wait).await.map(Arc::new)
}

/// A cell held that isn't in memory: its directory is all there is of it here.
pub(crate) struct AloneHold {
    _hold: Arc<Hold>,
}

/// cladefs: holds the cell at `path` on `daemon`, which nothing has open (`EBUSY` otherwise), closed
/// if it was in memory still, and waits for whatever else of this process has its directory to let
/// it go before anyone looks at its files (TASK-698.4, board 11530).
pub(crate) async fn hold_cell_alone(daemon: &Arc<Daemon>, path: &Path) -> Result<AloneHold, Errno> {
    hold_cell_alone_within(daemon, path, CLOSE_WAIT).await
}

/// [`hold_cell_alone`], waiting at most `wait`: a background sweep, which has no caller to give up
/// for it, waits for nothing, and leaves a cell in memory as it is (`EBUSY`).
pub(crate) async fn hold_cell_alone_within(
    daemon: &Arc<Daemon>,
    path: &Path,
    wait: Duration,
) -> Result<AloneHold, Errno> {
    let hold = hold_alone_within(daemon, path, wait).await?;
    unclaimed(daemon, path).await?;
    Ok(hold)
}

/// cladefs: returns once nothing of `daemon`'s process has the directory at `path` claimed, waiting
/// for a close in flight (`EBUSY` if it lasts, `ECONNABORTED` if the caller goes).
pub(super) async fn unclaimed(daemon: &Daemon, path: &Path) -> Result<(), Errno> {
    cladefs_core::caller::until_gone(local_cell::unclaimed_on(daemon.host.local(), path))
        .await
        .ok_or(Errno::ECONNABORTED)?
        .map_err(|err| match err.kind() {
            std::io::ErrorKind::WouldBlock => Errno::EBUSY,
            _ => {
                log::warn!("cladefsd: waiting for {} to close: {err}", path.display());
                Errno::EIO
            }
        })
}

/// cladefs: fails (`EIO`, saying what is lost) if the cell in the directory at `path` closed without
/// commits it had answered for ([`local_cell::Host::lost_commits`], board 19668): what the directory
/// holds is an older state of it, which nothing is to copy, move or work on as if it were the
/// cell's. Only a VM opening the cell goes on from it, as from a crash of its host. Asked once a
/// close in flight has ended, which may yet lose some.
pub(crate) async fn check_whole(daemon: &Daemon, path: &Path) -> Result<(), CellError> {
    unclaimed(daemon, path).await?;
    match host_fs::blocking_async(|| daemon.host.local().lost_commits(path)).await {
        None => Ok(()),
        Some(lost) => Err(CellError { errno: Errno::EIO, reason: Some(lost.to_string()) }),
    }
}

/// Holds the cell at `path`, which nothing has open (`EBUSY` at once if a writer that isn't going
/// does), for what needs it gone from memory, waiting at most `wait` for a writer going or the
/// daemon to let it go (`ECONNABORTED` if the caller gives up, board 16427). One in memory is closed
/// once all it has is uploaded, which is waited for with the cell let go, for its VM to come back to
/// meanwhile; or left so, with no `wait`, or if it is offered to another host (`EBUSY`).
pub(super) async fn hold_alone_within(
    daemon: &Arc<Daemon>,
    path: &Path,
    wait: Duration,
) -> Result<AloneHold, Errno> {
    loop {
        let hold = Arc::new(hold_within(daemon, path, wait).await?);
        let Some(live) = hold.cell() else { return Ok(AloneHold { _hold: hold }) };
        if wait.is_zero() || live.is_offered() {
            return Err(Errno::EBUSY);
        }
        if !live.is_usable() || live.is_ephemeral() || live.is_uploaded()? {
            close_held(daemon, &hold).await?;
            return Ok(AloneHold { _hold: hold });
        }
        drop(hold);
        let uploaded = cladefs_core::caller::until_gone(uploaded(&live)).await;
        if let Err(errno) = uploaded.ok_or(Errno::ECONNABORTED)?
            && live.is_usable()
        {
            return Err(errno);
        }
    }
}

/// Holds the cell at `path`, which nothing has open, and nobody needs any more, whatever it holds:
/// closed at once, if it was in memory, its last commits left as they are. Ended in its bucket
/// first if `ending`, as it is there still, and left as it is should that fail.
pub(super) async fn hold_given_up(
    daemon: &Arc<Daemon>,
    path: &Path,
    ending: bool,
) -> Result<AloneHold, CellError> {
    let hold = Arc::new(hold_within(daemon, path, CLOSE_WAIT).await?);
    if let Some(live) = hold.cell() {
        if ending {
            let refused = |err| error_of(format_args!("deleting {}", path.display()), err);
            live.delete().await.map_err(refused)?;
        }
    }
    give_up_held(daemon, path, &hold).await?;
    Ok(AloneHold { _hold: hold })
}

/// How long the close of a cell that is dropped may take over its last requests of its bucket, which
/// lose nothing by being cut short.
const LAST_REQUESTS: Duration = Duration::from_secs(2);

/// Holds the cell at `path`, which nothing has open, for its directory to go while its bucket goes on:
/// closed if it was in memory, waiting for no upload. Commits its bucket lacks go with it, unless
/// somebody had it upload them first. With none such, it has [`LAST_REQUESTS`] to tell its bucket that
/// it closed, as any cell does.
///
/// `EBUSY`, and the cell as it was, if it is offered to another host, whose move may land yet, or never:
/// this may be all there is of its last commits. Or if a hand-over that isn't done brought it.
pub(super) async fn hold_dropped(
    daemon: &Arc<Daemon>,
    path: &Path,
) -> Result<AloneHold, CellError> {
    let hold = Arc::new(hold_within(daemon, path, CLOSE_WAIT).await?);
    crate::copies::refuse_handed_over(daemon, path)?;
    if let Some(live) = hold.cell() {
        if live.is_offered() {
            return Err(Errno::EBUSY.into());
        }
        if live.is_uploaded() == Ok(true) {
            let closing = tokio::time::timeout(LAST_REQUESTS, close_held(daemon, &hold));
            // However it ended, or if it hasn't: what there is of it in memory is given up next.
            let _ = closing.await;
        }
    }
    give_up_held(daemon, path, &hold).await?;
    Ok(AloneHold { _hold: hold })
}

/// Has the cell at `path`, which `hold` holds and nobody needs any more, gone from memory, if it is
/// there: closed at once, its last commits left as they are.
pub(crate) async fn give_up_held(
    daemon: &Arc<Daemon>,
    path: &Path,
    hold: &Arc<Hold>,
) -> Result<(), Errno> {
    if let Some(live) = hold.cell() {
        live.give_up();
    }
    if let Err(errno) = close_held(daemon, hold).await {
        log::warn!("cladefsd: closing {}, given up: {errno}", path.display());
    }
    unclaimed(daemon, path).await
}

/// Closes the cell that `hold` holds, if it is in memory: in a task of `daemon`'s, which goes on with
/// the cell held should the caller give up (`ECONNABORTED`, board 14867). It fails as the close does
/// ([`LiveCell::close`]).
///
/// [`LiveCell::close`]: cladefs_core::open_cell::LiveCell::close
pub(crate) async fn close_held(daemon: &Daemon, hold: &Arc<Hold>) -> Result<(), Errno> {
    let Some(live) = hold.cell() else { return Ok(()) };
    let hold = Arc::clone(hold);
    let closing = finished(daemon, "closing a cell", async move {
        let closed = live.close().await;
        hold.closed();
        closed
    });
    closing.await.map_err(|err| err.errno)?
}

/// Runs `work`, which blocks, on one of the runtime's blocking threads, and returns what it
/// returns.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Errno> + Send + 'static,
) -> Result<T, Errno> {
    // Its work unfinished, the runtime gone: said, and failed.
    crate::run::off_the_runtime(work).await.unwrap_or_else(|err| {
        log::error!("cladefsd: a cell's blocking work: {err}");
        Err(Errno::EIO)
    })
}
