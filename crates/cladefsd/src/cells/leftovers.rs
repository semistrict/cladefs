// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What the making of a new cell that failed leaves on the host's disk and in the bucket, cleared: at
//! once, or again while the daemon runs.

use super::*;

/// A cell just minted, whose ID nobody was told. As long as this is kept, no other call makes, takes
/// or finds a cell of the ID on this host, though somebody listed it in the bucket.
struct Untold {
    cell: CellId,
    path: PathBuf,
    /// The placement its making was asked for, if one.
    token: Option<u64>,
    /// The takings this host holds it by, which another host's taking of it is told from.
    taken: local_cell::MakingNew,
    _reserved: crate::disks::CellReservation,
}

/// A new cell of `tenant`'s on `disk`, placed at `token` if given, as `making` makes it, given its
/// directory path (`<TENANT>/<CELL>.<COPY>`) and ID. Whoever asked hears of the ID only by
/// `making`'s success: if it fails, the cell is nobody's, and whatever was made of it is cleared
/// ([`clear_untold`]). The one way to mint a managed cell, of either kind, so that no call can fail
/// and leave one behind.
pub(crate) async fn making_managed_cell<T, E: From<Errno> + std::fmt::Display>(
    daemon: &Arc<Daemon>,
    disk: &Arc<crate::disks::ManagedDisk>,
    (tenant, token): (u64, Option<u64>),
    making: impl AsyncFnOnce(PathBuf, CellId) -> Result<T, E>,
) -> Result<T, E> {
    let pool = daemon.disk_pool().ok_or(Errno::ENOTSUP)?;
    let cell = new_cell(daemon, tenant).await?;
    let _reserved = pool.reserve_untold(cell)?;
    let path = DiskPool::new_dir(disk, cell).await?;
    let untold = Untold {
        cell,
        path: path.clone(),
        token,
        taken: daemon.host.local().making_new(cell),
        _reserved,
    };
    let made = making(path, cell).await;
    if let Err(failed) = &made {
        clear_untold(daemon, untold, failed).await;
    }
    made
}

/// Clears `untold`, whose making failed, `failed`, before anyone was told its ID (board 16305): its
/// directory here and its head in the bucket, so that no cell is left behind that nobody can name,
/// holding disk and pinning the version it forked. What can't be cleared now, the disk or the bucket
/// failing, is tried again while the daemon runs (board 19989). Its caller holds the path no more.
async fn clear_untold(daemon: &Arc<Daemon>, untold: Untold, failed: &impl std::fmt::Display) {
    fail::fail_point!("cladefsd::clearing_untold");
    let Untold { cell, path, .. } = &untold;
    let what = format!("cell {cell} at {}, whose making failed ({failed})", path.display());
    let untold = Arc::new(untold);
    clear_now_or_later(daemon, what, move |daemon: Arc<Daemon>| {
        let untold = Arc::clone(&untold);
        async move { untold_cleared(&daemon, &untold).await }
    })
    .await;
}

/// Clears `untold`, as [`clear_untold`] says, once: it is on none of `daemon`'s disks then. Its
/// directory, whole or not, has no cell from the first try on, whenever the bucket lets its head end.
async fn untold_cleared(daemon: &Arc<Daemon>, untold: &Untold) -> Result<(), String> {
    let said = |errno: Errno| errno.to_string();
    let path = untold.path.as_path();
    {
        let _alone = hold_given_up(daemon, path, false).await.map_err(|err| err.to_string())?;
        daemon.host.local().begin_removal(path, None);
    }
    end_untold_head(daemon, untold).await?;
    finish_removal(daemon, path, CLOSE_WAIT).await.map_err(said)
}

/// Ends the head of `untold`, if its making got as far, whichever kind it is of
/// (`bucket_cell::lifecycle::delete_untold`). One another host found in the bucket and took since is
/// that host's: only the copy here goes.
async fn end_untold_head(daemon: &Arc<Daemon>, untold: &Untold) -> Result<(), String> {
    use bucket_cell::{Bucket as _, lifecycle};
    let cell = untold.cell;
    let bucket = match daemon_bucket_on(daemon) {
        Ok(bucket) => bucket,
        Err(Errno::ENOENT) => return Ok(()),
        Err(err) => return Err(err.to_string()),
    };
    let host_token = cladefs_core::bucket::host_token_on(&daemon.host)
        .map_err(|err| format!("the host's token: {err:#}"))?;
    let maker = lifecycle::Maker {
        on: cladefs_core::host_cell::on_host(&daemon.host, &untold.path),
        token: untold.token.unwrap_or(0).max(host_token),
        takings: &untold.taken.takings(),
    };
    match lifecycle::delete_untold(&*bucket, cell, bucket.random_u64(), maker).await {
        Ok(true) => Ok(()),
        Ok(false) => {
            log::warn!("cladefsd: cell {cell}, told to nobody, was taken: its head is left");
            Ok(())
        }
        Err(err) => Err(format!("ending the head of {cell}: {err:#}")),
    }
}

/// Clears `what` by `clear`, to its end whether or not the caller waits; what fails now is tried
/// again later ([`clear_later`]).
async fn clear_now_or_later<F>(
    daemon: &Arc<Daemon>,
    what: String,
    clear: impl Fn(Arc<Daemon>) -> F + Send + Sync + 'static,
) where
    F: Future<Output = Result<(), String>> + Send,
{
    if let Err(err) = cladefs_core::caller::finish_to_end(clear(Arc::clone(daemon))).await {
        clear_later(daemon, what, err, clear);
    }
}

/// Goes on trying to clear `what`, which failed with `err`, until `clear` does: a daemon let go of
/// is not kept for its leftovers.
fn clear_later<F>(
    daemon: &Arc<Daemon>,
    what: String,
    err: String,
    clear: impl Fn(Arc<Daemon>) -> F + Send + Sync + 'static,
) where
    F: Future<Output = Result<(), String>> + Send,
{
    log::warn!("cladefsd: clearing {what}, tried again later: {err}");
    let weak = Arc::downgrade(daemon);
    drop(daemon.spawn(async move {
        let mut wait = CLEARED_AGAIN_AFTER;
        loop {
            tokio::time::sleep(wait).await;
            let Some(daemon) = weak.upgrade() else { return };
            match clear(daemon).await {
                Ok(()) => return log::info!("cladefsd: cleared {what}"),
                Err(err) => log::debug!("cladefsd: clearing {what}: {err}"),
            }
            wait = (wait * 2).min(CLEARED_AGAIN_AT_MOST);
        }
    }));
}

/// How long after a leftover's failed clearing it is tried again, doubling to the most.
const CLEARED_AGAIN_AFTER: std::time::Duration = std::time::Duration::from_secs(1);
const CLEARED_AGAIN_AT_MOST: std::time::Duration = std::time::Duration::from_secs(60);
