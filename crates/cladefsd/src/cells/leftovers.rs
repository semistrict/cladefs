// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What a making or a deletion that failed, or that a crash cut short, leaves on the host's disk and
//! in the bucket, cleared: at once, again while the daemon runs, or by its next start.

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
    let path = pool.new_dir(disk, cell, crate::disks::CopyState::Cell).await?;
    let untold = Untold {
        cell,
        path: path.clone(),
        token,
        taken: daemon.host.local().making_new(cell),
        _reserved,
    };
    // What is there already is not this call's to clear.
    match exists(&path).await {
        Ok(false) => {}
        Ok(true) => {
            pool.forget(cell, &path);
            return Err(Errno::EEXIST.into());
        }
        Err(err) => {
            pool.forget(cell, &path);
            return Err(err.into());
        }
    }
    let made = making(path, cell).await;
    if let Err(failed) = &made {
        clear_untold(daemon, untold, failed).await;
    }
    made
}

/// Clears `untold`, whose making failed, `failed`, before anyone was told its ID (board 16305): its
/// directory here and its head in the bucket, so that no cell is left behind that nobody can name,
/// holding disk and pinning the version it forked. What can't be cleared now, the disk or the bucket
/// failing, is tried again while the daemon runs (board 19989); its next start clears what it can
/// tell is nobody's ([`crate::copies::sweep_all`]). Its caller holds the path no more.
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

/// Clears `untold`, as [`clear_untold`] says, once: it is on none of `daemon`'s disks then.
async fn untold_cleared(daemon: &Arc<Daemon>, untold: &Untold) -> Result<(), String> {
    untold_removed(daemon, untold).await?;
    remove_upload_interval(daemon, &untold.path);
    if let Some(pool) = daemon.disk_pool() {
        pool.forget(untold.cell, &untold.path);
        pool.cleaned(&untold.path);
    }
    Ok(())
}

/// Marks the directory of `untold` unmade, whole or not, ends its head and removes the directory: in
/// that order, as the directory is all that would say after a crash that there is a head, and the
/// daemon may die while the bucket is out, which ending it waits for.
async fn untold_removed(daemon: &Arc<Daemon>, untold: &Untold) -> Result<(), String> {
    let said = |errno: Errno| errno.to_string();
    let path = untold.path.as_path();
    {
        let _alone = hold_for_removal(daemon, path, true).await.map_err(said)?;
        unclaimed(daemon, path).await.map_err(said)?;
        let marking = || untold_marked(&daemon.host, untold, path);
        host_fs::blocking_async(marking).await.map_err(said)?;
        end_untold_head(daemon, untold).await?;
        if !exists(path).await.map_err(said)? {
            return Ok(());
        }
        let unmade = host_fs::blocking_async(|| unmade_described(&daemon.host, path)).await;
        if unmade.map_err(said)?.is_some() {
            return remove_unmade_bucket_cell(daemon, path).await.map_err(said);
        }
    }
    let DeleteResult { outcome, local_removed } = drop_here_untold(daemon, path.to_owned()).await;
    match outcome {
        Err(err) if !local_removed => Err(err.to_string()),
        // Its directory's removal alone not known durable: back after a crash, it is the next
        // start's to clear.
        _ => Ok(()),
    }
}

/// Marks the directory of `untold`, at `path`, unmade, for `host`'s next start to clear should that
/// come first, unless there is none, or its making began to delete it itself, which its tombstone
/// says.
fn untold_marked(host: &cladefs_core::Host, untold: &Untold, path: &Path) -> Result<(), Errno> {
    use bucket_cell::lifecycle::UnmadeHead;
    let failed = |err| stat_failed(path, err);
    // sync host_fs: run off the async workers, with the marking (`untold_removed`).
    if !host_fs::exists(path).map_err(failed)? || local_cell::deleting_host(path).map_err(failed)? {
        return Ok(());
    }
    let taken = untold.taken.takings().last().map(|taken| taken.holder);
    let head = taken.map_or(UnmadeHead::Untaken, |holder| UnmadeHead::OwnedBy { holder });
    local_cell::left_unmade_with_ownership_on(host.local(), path, Some(head));
    Ok(())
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
/// is not kept for its leftovers, which its next start clears.
pub(crate) fn clear_later<F>(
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

/// Finishes the removal cut short of the cell directory at `path` (`store.deleted`, whole or torn),
/// here alone: what a deletion does in the bucket it does before its tombstone is there
/// (`local_cell::delete_host_on`), and a drop does nothing there (board 19989).
pub(crate) async fn finish_removal(
    daemon: &Arc<Daemon>,
    cell: CellId,
    path: &Path,
) -> Result<(), Errno> {
    let _hold = hold_cell_alone_within(daemon, path, std::time::Duration::ZERO).await?;
    let host = daemon.host.local();
    let deleting = host_fs::blocking_async(|| local_cell::deleting_host(path))
        .await
        .map_err(|err| stat_failed(path, err))?;
    if !deleting {
        if !entry_exists(path).await? {
            remove_upload_interval(daemon, path);
            if let Some(pool) = daemon.disk_pool() {
                pool.forget(cell, path);
            }
            return Ok(());
        }
        return clear_empty_held(daemon, cell, path).await;
    }
    let removed = host_fs::blocking_async(|| {
        local_cell::TombstonedDir::lock_on(host, path).and_then(|dir| match dir {
            Some(dir) => dir.remove(host, local_cell::ExpectedTombstone::Any),
            None => Ok(()),
        })
    })
    .await;
    let local_removed =
        removed.is_ok() || removed.as_ref().is_err_and(local_cell::local_removed_despite_error);
    if local_removed {
        remove_upload_interval(daemon, path);
        if let Some(pool) = daemon.disk_pool() {
            pool.forget(cell, path);
        }
    }
    not_removed(path, removed)
}

/// Finishes removing a `.removing-<CELL>.<COPY>` directory that [`crate::copies::remove`] already
/// renamed out of the cell namespace: strictly local cleanup, never touching the bucket head
/// (review #2118 #8482).
pub(crate) async fn finish_local_removal(
    daemon: &Arc<Daemon>,
    cell: CellId,
    path: &Path,
) -> Result<(), Errno> {
    let _hold = hold_cell_alone_within(daemon, path, std::time::Duration::ZERO).await?;
    // Ensure the rename into `.removing-*` is durable in the parent directory BEFORE unlinking any
    // child entries (a prior `copies::remove` or process-only restart may have failed on that
    // parent sync, and a power loss could otherwise persist child unlinks while rolling back the
    // rename; review #2133 #8581).
    let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty());
    if let Some(parent) = parent {
        not_removed(path, host_fs::aio::sync_dir(parent).await.map_err(anyhow::Error::new))?;
    }
    let removed = host_fs::blocking_async(|| {
        match local_cell::remove_dir_all_on(daemon.host.local(), path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(anyhow::Error::new(err)),
        }
    })
    .await;
    let synced = match removed {
        Ok(()) => match parent {
            Some(parent) => host_fs::aio::sync_dir(parent).await.map_err(anyhow::Error::new),
            None => Ok(()),
        },
        Err(err) => Err(err),
    };
    if synced.is_ok() || matches!(entry_exists(path).await, Ok(false)) {
        remove_upload_interval(daemon, path);
        if let Some(pool) = daemon.disk_pool() {
            pool.forget(cell, path);
        }
    }
    not_removed(path, synced)
}

/// Removes the cell directory at `path` that has neither a cell description (`store`) nor a making
/// or removal marker (`unmade`, `store.deleted`): what a removal's last steps or a making's first
/// left (board 19989), retiring any ephemeral head it names first.
pub(crate) async fn clear_empty(
    daemon: &Arc<Daemon>,
    cell: CellId,
    path: &Path,
) -> Result<(), Errno> {
    let _hold = hold_cell_alone_within(daemon, path, std::time::Duration::ZERO).await?;
    clear_empty_held(daemon, cell, path).await
}

/// [`clear_empty`], with `path` already held alone.
async fn clear_empty_held(daemon: &Arc<Daemon>, cell: CellId, path: &Path) -> Result<(), Errno> {
    // If the directory is already gone (for example, a prior retry renamed it to `.removing-*`
    // before failing on a parent sync; review #2137 #8618), retire bookkeeping and return without
    // calling `retire_ephemeral_at` on the stale filename.
    if !entry_exists(path).await? {
        remove_upload_interval(daemon, path);
        if let Some(pool) = daemon.disk_pool() {
            pool.forget(cell, path);
        }
        return Ok(());
    }
    if exists(&path.join(local_cell::DESCRIPTION)).await?
        || host_fs::blocking_async(|| local_cell::deleting_host(path))
            .await
            .map_err(|err| stat_failed(path, err))?
        || host_fs::blocking_async(|| local_cell::unmade_marked_host_on(daemon.host.local(), path))
            .await
            .map_err(|err| stat_failed(path, err))?
    {
        return Ok(());
    }
    // An unmade creation never holds handover markers (`OFFERED`/`STAGED`); if one is present,
    // this directory came from a handover copy whose removal was interrupted, so route it through
    // the durable rename-out-of-namespace protocol rather than unlinking in place (review #2133
    // #8582).
    let from_handover = exists(&path.join(cladefs_core::cell_dir::OFFERED)).await?
        || exists(&path.join(cladefs_core::cell_dir::STAGED)).await?;
    if from_handover {
        return crate::copies::remove_local_only(
            daemon,
            daemon.disk_pool().map(Arc::as_ref),
            cell,
            path,
        )
        .await;
    }
    retire_ephemeral_at(daemon, path).await?;
    let removed = host_fs::blocking_async(|| {
        match local_cell::remove_dir_all_on(daemon.host.local(), path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(anyhow::Error::new(err)),
        }
    })
    .await;
    let synced = match removed {
        Ok(()) => match path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            Some(parent) => host_fs::aio::sync_dir(parent).await.map_err(anyhow::Error::new),
            None => Ok(()),
        },
        Err(err) => Err(err),
    };
    if synced.is_ok() || matches!(entry_exists(path).await, Ok(false)) {
        remove_upload_interval(daemon, path);
        if let Some(pool) = daemon.disk_pool() {
            pool.forget(cell, path);
        }
    }
    not_removed(path, synced)
}

/// The errno of `removed`, what removing the leftover at `path` came to, logged.
fn not_removed(path: &Path, removed: Result<(), anyhow::Error>) -> Result<(), Errno> {
    removed.map_err(|err| {
        log::warn!("cladefsd: removing what is left at {}: {err:#}", path.display());
        Errno::EIO
    })
}
