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
    let cleared = cladefs_core::caller::finish_to_end(clearing(Arc::clone(daemon))).await;
    if let Err(err) = cleared {
        clear_later(daemon, staged.display().to_string(), err, clearing);
    }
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

/// How long after a staging directory's failed clearing it is tried again, doubling to the most.
const CLEARED_AGAIN_AFTER: std::time::Duration = std::time::Duration::from_secs(1);
const CLEARED_AGAIN_AT_MOST: std::time::Duration = std::time::Duration::from_secs(60);

/// Clears what a prior run left on `pool`'s disks as `daemon` starts, and returns how many: its
/// staging directories, and the cells a crash cut the making of short that no caller will ask for
/// ([`made_for_nobody`]), each with the bucket's record of its cell if it has one of its own (review
/// 444 #2816, board 19197). One that can't be cleared now is tried again while the daemon runs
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
        clear_later(daemon, "a prior run's unmade cells".to_owned(), err, move |daemon| {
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

/// Clears those of the cell directories `cells` that are [`made_for_nobody`]: how many it did, and
/// those it could not, each with why.
async fn leftover_cells_cleared(
    daemon: &Arc<Daemon>,
    cells: &[PathBuf],
) -> (usize, Vec<(PathBuf, String)>) {
    let (mut cleared, mut uncleared) = (0, Vec::new());
    for path in cells {
        let removing = async {
            if !host_fs::blocking_async(|| made_for_nobody(&daemon.host, path)).await? {
                return Ok::<_, Errno>(false);
            }
            // Alone: a caller that asks for the cell meanwhile makes it anew itself.
            let _alone = hold_cell_alone(daemon, path).await?;
            remove_unmade_bucket_cell(daemon, path).await?;
            Ok(true)
        };
        match removing.await {
            Ok(removed) => cleared += usize::from(removed),
            Err(err) => uncleared.push((path.clone(), format!("{}: {err}", path.display()))),
        }
    }
    (cleared, uncleared)
}

/// Whether the cell directory at `path` is one whose making a crash cut short, and whose caller
/// won't ask for its cell again: an ephemeral one, whose call minted its ID and never answered, or
/// one whose description doesn't name its cell (board 19787), which holds nothing. Any other is its
/// caller's, whose next opening makes it anew.
fn made_for_nobody(host: &cladefs_core::Host, path: &Path) -> Result<bool, Errno> {
    use local_cell::{UnmadeDescription, UnmadeOwnership};
    let Some(described) = unmade_described(host, path)? else { return Ok(false) };
    let marked = local_cell::unmade_ownership_host(path).map_err(|err| stat_failed(path, err))?;
    Ok(match described {
        UnmadeDescription::Whole(described) => described.ephemeral && marked.is_owned(),
        // One of no marker either is not known to be a making's.
        UnmadeDescription::Absent | UnmadeDescription::Torn(_) => marked != UnmadeOwnership::Absent,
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
