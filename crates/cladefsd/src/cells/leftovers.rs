// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What a making or a deletion that failed, or that a crash cut short, leaves on the host's disk and
//! in the bucket, cleared: at once, again while the daemon runs, or by its next start.

use super::*;

/// Clears `staged`, the staging directory of a making that failed, with the bucket's record of its
/// cell if it has one of its own (review 444 #2816). Its caller fails with its own error; what
/// can't be cleared now, the disk or the bucket failing, is tried again while the daemon runs
/// (board 19734), and by its next start.
pub(crate) async fn cleanup_staged_cell(daemon: &Arc<Daemon>, staged: &Path) {
    let path = staged.to_owned();
    let clearing = move |daemon: Arc<Daemon>| {
        let path = path.clone();
        async move { staged_cell_cleared(&daemon, &path).await }
    };
    clear_now_or_later(daemon, staged.display().to_string(), clearing).await;
}

/// Clears `staged`, as [`cleanup_staged_cell`] says, once.
async fn staged_cell_cleared(daemon: &Arc<Daemon>, staged: &Path) -> Result<(), String> {
    remove_unmade_bucket_cell(daemon, staged).await.map_err(|err| err.to_string())?;
    if !exists(staged).await.map_err(|err| err.to_string())? {
        return Ok(());
    }
    let local = daemon.host.local();
    let removing = || local_cell::remove_unmade_local_only_on(local, staged);
    host_fs::blocking_async(removing).await.map_err(|err| format!("{err:#}"))
}

/// A new cell of `tenant`'s on `disk` ([`new_managed_cell`]), as `making` makes it, given its path
/// and ID. Whoever asked hears of the ID only by `making`'s success: if it fails, the cell is
/// nobody's, and whatever was made of it is cleared ([`clear_untold`]). The one way to mint a
/// managed cell, so that no call can fail and leave one behind.
pub(crate) async fn making_managed_cell<T, E: From<Errno> + std::fmt::Display>(
    daemon: &Arc<Daemon>,
    disk: &Arc<crate::disks::ManagedDisk>,
    tenant: u64,
    making: impl AsyncFnOnce(PathBuf, CellId) -> Result<T, E>,
) -> Result<T, E> {
    let (path, cell) = new_managed_cell(daemon, disk, tenant).await?;
    // What is there already is not this call's to clear.
    let fresh = !exists(&path).await?;
    let made = making(path.clone(), cell).await;
    if let Err(failed) = &made
        && fresh
    {
        clear_untold(daemon, cell, path, failed).await;
    }
    made
}

/// Clears `cell`, whose directory is at `path`, minted by a call that failed, `failed`, before it
/// told anyone the ID (board 16305): its directory here and its head in the bucket, as DeleteCell
/// would, so that no cell is left behind that nobody can name, holding disk and pinning the version
/// it forked. What can't be cleared now, the disk or the bucket failing, is tried again while the
/// daemon runs (board 19989); its next start clears what it can tell is nobody's ([`leftover`]). Its
/// caller holds the path no more.
pub(crate) async fn clear_untold(
    daemon: &Arc<Daemon>,
    cell: CellId,
    path: PathBuf,
    failed: &impl std::fmt::Display,
) {
    fail::fail_point!("cladefsd::clearing_untold");
    let what = format!("cell {cell} at {}, whose making failed ({failed})", path.display());
    clear_now_or_later(daemon, what, move |daemon: Arc<Daemon>| {
        let path = path.clone();
        async move { untold_cleared(&daemon, cell, &path).await }
    })
    .await;
}

/// Clears `cell`, as [`clear_untold`] says, once.
async fn untold_cleared(daemon: &Arc<Daemon>, cell: CellId, path: &Path) -> Result<(), String> {
    let nameless = async || -> Result<bool, Errno> {
        use local_cell::UnmadeDescription::{Absent, Torn};
        let described = host_fs::blocking_async(|| unmade_described(&daemon.host, path)).await?;
        Ok(matches!(described, Some(Absent | Torn(_))))
    };
    let said = |errno: Errno| errno.to_string();
    if exists(path).await.map_err(said)? && !nameless().await.map_err(said)? {
        let DeleteResult { outcome, local_removed } = delete_result(daemon, path.to_owned()).await;
        return match outcome {
            Ok(_) => Ok(()),
            // Its directory's removal alone not known durable: back after a crash, it is the next
            // start's to clear.
            Err(_) if local_removed => Ok(()),
            Err(err) => Err(err.to_string()),
        };
    }
    // No description to delete it by: its ID, known here, ends its head, first, as the directory
    // is all that would say after a crash that there is one.
    let _alone = hold_cell_alone(daemon, path).await.map_err(said)?;
    end_untold_head(daemon, cell).await?;
    remove_unmade_bucket_cell(daemon, path).await.map_err(said)
}

/// Ends the head of `cell`, whose ID nobody was told, if its making got as far, whichever kind it
/// is of (`bucket_cell::lifecycle::delete_untold`).
async fn end_untold_head(daemon: &Arc<Daemon>, cell: CellId) -> Result<(), String> {
    use bucket_cell::{Bucket as _, lifecycle};
    let bucket = match daemon_bucket_on(daemon) {
        Ok(bucket) => bucket,
        Err(Errno::ENOENT) => return Ok(()),
        Err(err) => return Err(err.to_string()),
    };
    let failed = |err: bucket_cell::Error| format!("ending the head of {cell}: {err:#}");
    let token = cladefs_core::bucket::host_token_on(&daemon.host)
        .map_err(|err| format!("the host's token: {err:#}"))?;
    match lifecycle::delete_untold(&*bucket, cell, (bucket.random_u64(), token)).await {
        Ok(true) => return Ok(()),
        Ok(false) => {
            log::error!("cladefsd: cell {cell}, told to nobody, holds commits: its head is left");
            return Ok(());
        }
        Err(bucket_cell::Error::Stale) => {}
        Err(err) => return Err(failed(err)),
    }
    // An ephemeral one, which its host's incarnation alone ends.
    let incarnation = cladefs_core::ephemeral_host::incarnation_on(&daemon.host);
    lifecycle::delete_ephemeral(&*bucket, cell, incarnation, bucket.random_u64())
        .await
        .map(drop)
        .map_err(failed)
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

/// Clears what a prior run left on `pool`'s disks as `daemon` starts, and returns how many: its
/// staging directories, the cells a crash cut the making of short that no caller will ask for
/// ([`Leftover::Making`]), each with the bucket's record of its cell if it has one of its own
/// (review 444 #2816, board 19197), and what is left of the cells it was removing
/// ([`Leftover::Removal`]). One that can't be cleared now is tried again while the daemon runs
/// (boards 19734, 19750), as are the staging directories a directory unread may hold; the cells such
/// a one may, by the next start.
pub(crate) async fn clear_leftovers(daemon: &Arc<Daemon>, pool: &DiskPool) -> usize {
    let mut left = pool.leftovers().await;
    let cells = std::mem::take(&mut left.cells);
    let (mut cleared, uncleared) = leftover_cells_cleared(daemon, &cells).await;
    // Those found now alone: a cell directory unmade later is one being made.
    if let Some((_, err)) = uncleared.last() {
        let err = err.clone();
        let paths: Arc<[PathBuf]> = uncleared.into_iter().map(|(path, _)| path).collect();
        clear_later(daemon, "a prior run's leftover cells".to_owned(), err, move |daemon| {
            let paths = paths.clone();
            async move {
                let (_, uncleared) = leftover_cells_cleared(&daemon, &paths).await;
                uncleared.into_iter().next_back().map_or(Ok(()), |(_, err)| Err(err))
            }
        });
    }
    let (staging, failed) = leftover_staging_cleared(daemon, left).await;
    cleared += staging;
    if let Some(err) = failed {
        clear_later(daemon, "a prior run's leftovers".to_owned(), err, |daemon| async move {
            let Some(pool) = daemon.disk_pool() else { return Ok(()) };
            let (_, failed) = leftover_staging_cleared(&daemon, pool.leftovers().await).await;
            failed.map_or(Ok(()), Err)
        });
    }
    cleared
}

/// Clears those of the cell directories `cells` that are a [`Leftover`]: how many it did, and those
/// it could not, each with why.
async fn leftover_cells_cleared(
    daemon: &Arc<Daemon>,
    cells: &[PathBuf],
) -> (usize, Vec<(PathBuf, String)>) {
    let (mut cleared, mut uncleared) = (0, Vec::new());
    for path in cells {
        let removing = async {
            let looked = async || host_fs::blocking_async(|| leftover(&daemon.host, path)).await;
            if looked().await?.is_none() {
                return Ok::<_, Errno>(false);
            }
            // Alone: a caller that asks for the cell meanwhile makes it anew, or removes it, itself.
            let _alone = hold_cell_alone(daemon, path).await?;
            match looked().await? {
                None => return Ok(false),
                Some(Leftover::Making) => remove_unmade_bucket_cell(daemon, path).await?,
                Some(Leftover::Removal) => {
                    host_fs::blocking_async(|| removal_finished(daemon, path)).await?;
                }
            }
            Ok(true)
        };
        match removing.await {
            Ok(removed) => cleared += usize::from(removed),
            Err(err) => uncleared.push((path.clone(), format!("{}: {err}", path.display()))),
        }
    }
    (cleared, uncleared)
}

/// What a prior run left of a cell at its own path, that nobody will ask for.
enum Leftover {
    /// A crash cut its making short, and its caller won't ask for the cell again: an ephemeral one,
    /// whose call minted its ID and never answered, or one whose description doesn't name its cell
    /// (board 19787), which holds nothing.
    Making,
    /// A failure or a crash cut its removal short, past the point of no return: its description
    /// renamed to its tombstone, or all of it gone but the directory. Whoever asked for it may
    /// never ask again, or, a call having failed that told nobody the ID, can't (board 19989).
    Removal,
}

/// What the cell directory at `path` is a [`Leftover`] of, if it is one. Any other is a cell, or its
/// caller's, whose next opening makes it anew.
fn leftover(host: &cladefs_core::Host, path: &Path) -> Result<Option<Leftover>, Errno> {
    use local_cell::{UnmadeDescription, UnmadeOwnership};
    let failed = |err| stat_failed(path, err);
    if local_cell::deleting_host(path).map_err(failed)? {
        return Ok(Some(Leftover::Removal));
    }
    let Some(described) = unmade_described(host, path)? else {
        // Empty, it holds nothing and says nothing, yet a cell of its ID is refused for it.
        // sync host_fs: run off the async workers, with the looks above (`leftover_cells_cleared`).
        let empty = match host_fs::read_dir(path) {
            Ok(mut entries) => entries.next().transpose().map_err(failed)?.is_none(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) if err.kind() == std::io::ErrorKind::NotADirectory => false,
            Err(err) => return Err(failed(err)),
        };
        return Ok(empty.then_some(Leftover::Removal));
    };
    let marked = local_cell::unmade_ownership_host(path).map_err(failed)?;
    let for_nobody = match described {
        UnmadeDescription::Whole(described) => described.ephemeral && marked.is_owned(),
        // One of no marker either is not known to be a making's.
        UnmadeDescription::Absent | UnmadeDescription::Torn(_) => marked != UnmadeOwnership::Absent,
    };
    Ok(for_nobody.then_some(Leftover::Making))
}

/// Finishes the removal cut short of the cell directory at `path`, here alone: what a deletion does
/// in the bucket it does before its tombstone is there (`local_cell::delete_host_on`), and a drop
/// does nothing there.
fn removal_finished(daemon: &Daemon, path: &Path) -> Result<(), Errno> {
    let host = daemon.host.local();
    let removed = local_cell::TombstonedDir::lock_on(host, path).and_then(|dir| match dir {
        Some(dir) => dir.remove(host, local_cell::ExpectedTombstone::Any),
        None => Ok(()),
    });
    removed.map_err(|err| {
        log::warn!("cladefsd: finishing the removal of {}: {err:#}", path.display());
        Errno::EIO
    })
}

/// What the description of the cell directory at `path` says, if it is unmade, and not one a
/// deletion is under way of.
pub(super) fn unmade_described(
    host: &cladefs_core::Host,
    path: &Path,
) -> Result<Option<local_cell::UnmadeDescription>, Errno> {
    if !unmade_on(host, path)?
        || local_cell::deleting_host(path).map_err(|err| stat_failed(path, err))?
    {
        return Ok(None);
    }
    local_cell::unmade_description_host(path).map(Some).map_err(|err| {
        log::warn!("cladefsd: reading unmade cell description at {}: {err:#}", path.display());
        Errno::EIO
    })
}

/// Clears the staging directories `left`: how many it did, and the last failure, one to read a
/// directory that may hold more among them.
async fn leftover_staging_cleared(
    daemon: &Arc<Daemon>,
    left: Leftovers,
) -> (usize, Option<String>) {
    let (mut cleared, mut failed) = (0, left.unread);
    for path in &left.staging {
        // One that may own its cell's record in the bucket retires it first: any with a `store`,
        // but where its marker says otherwise.
        let owned = !matches!(exists(&path.join(local_cell::DESCRIPTION)).await, Ok(false))
            && !matches!(
                host_fs::blocking_async(|| local_cell::unmade_ownership_host(path)).await,
                Ok(local_cell::UnmadeOwnership::Absent | local_cell::UnmadeOwnership::Unmarked)
            );
        let removed = if owned {
            staged_cell_cleared(daemon, path).await
        } else {
            let removing = || local_cell::remove_dir_all_on(daemon.host.local(), path);
            host_fs::blocking_async(removing).await.map_err(|err| err.to_string())
        };
        match removed {
            Ok(()) => cleared += 1,
            Err(err) => failed = Some(format!("{}: {err}", path.display())),
        }
    }
    (cleared, failed)
}
