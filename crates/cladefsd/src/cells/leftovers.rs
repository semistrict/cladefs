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

/// A cell just minted, whose ID nobody was told. As long as this is kept, no other call makes, takes
/// or finds a cell of the ID on this host, though somebody listed it in the bucket.
struct Untold {
    cell: CellId,
    path: PathBuf,
    /// The directory it is made in, to be moved to `path` once whole, if not made there.
    staging: Option<PathBuf>,
    /// The placement its making was asked for, if one.
    token: Option<u64>,
    /// The takings this host holds it by, which another host's taking of it is told from.
    taken: local_cell::MakingNew,
    _reserved: crate::disks::CellReservation,
}

/// A new cell of `tenant`'s on `disk` ([`new_managed_cell`]), placed at `token` if given, as
/// `making` makes it, given its path and ID. Whoever asked hears of the ID only by `making`'s
/// success: if it fails, the cell is nobody's, and whatever was made of it is cleared
/// ([`clear_untold`]). The one way to mint a managed cell, of either kind, so that no call can fail
/// and leave one behind.
pub(crate) async fn making_managed_cell<T, E: From<Errno> + std::fmt::Display>(
    daemon: &Arc<Daemon>,
    disk: &Arc<crate::disks::ManagedDisk>,
    of: (u64, Option<u64>),
    making: impl AsyncFnOnce(PathBuf, CellId) -> Result<T, E>,
) -> Result<T, E> {
    making_untold(daemon, disk, of, None, making).await
}

/// A new cell of `tenant`'s on `disk`, as [`making_managed_cell`] makes one, but in a staging
/// directory of its own, whose path `making` is given, and which it moves to the cell's once whole:
/// for a making that takes long, which a daemon's next start clears as far as it got.
pub(crate) async fn making_staged_cell<T, E: From<Errno> + std::fmt::Display>(
    daemon: &Arc<Daemon>,
    disk: &Arc<crate::disks::ManagedDisk>,
    tenant: u64,
    making: impl AsyncFnOnce(PathBuf, CellId) -> Result<T, E>,
) -> Result<T, E> {
    let staging = crate::disks::DiskPool::staging_path(disk, tenant).await?;
    let made_there = async |_: PathBuf, cell| making(staging.clone(), cell).await;
    making_untold(daemon, disk, (tenant, None), Some(staging.clone()), made_there).await
}

/// The making of [`making_managed_cell`] and, in `staging`, of [`making_staged_cell`].
async fn making_untold<T, E: From<Errno> + std::fmt::Display>(
    daemon: &Arc<Daemon>,
    disk: &Arc<crate::disks::ManagedDisk>,
    (tenant, token): (u64, Option<u64>),
    staging: Option<PathBuf>,
    making: impl AsyncFnOnce(PathBuf, CellId) -> Result<T, E>,
) -> Result<T, E> {
    let pool = daemon.disk_pool().ok_or(Errno::EINVAL)?;
    let (path, cell) = new_managed_cell(daemon, disk, tenant).await?;
    let untold = Untold {
        cell,
        path: path.clone(),
        staging,
        token,
        taken: daemon.host.local().making_new(cell),
        _reserved: pool.reserve_untold(cell)?,
    };
    // What is there already is not this call's to clear.
    if exists(&path).await? {
        return Err(Errno::EEXIST.into());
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
/// tell is nobody's ([`leftover`]). Its caller holds the path no more.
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
    if let Some(pool) = daemon.disk_pool() {
        pool.forget_cell(untold.cell);
    }
    Ok(())
}

/// Marks the directory of `untold` unmade, whole or not, ends its head and removes the directory: in
/// that order, as the directory is all that would say after a crash that there is a head, and the
/// daemon may die while the bucket is out, which ending it waits for.
async fn untold_removed(daemon: &Arc<Daemon>, untold: &Untold) -> Result<(), String> {
    let said = |errno: Errno| errno.to_string();
    // Where it is: in one place, moved to its own path or not.
    let path = match &untold.staging {
        Some(staging) if exists(staging).await.map_err(said)? => staging.as_path(),
        Some(_) | None => untold.path.as_path(),
    };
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
    let DeleteResult { outcome, local_removed } = drop_here_result(daemon, path.to_owned()).await;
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
        incarnation: cladefs_core::ephemeral_host::incarnation_on(&daemon.host),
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
            let looked = async || host_fs::blocking_async(|| leftover(daemon, path)).await;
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
                Some(Leftover::Empty) => {
                    retire_ephemeral_at(daemon, path).await?;
                    host_fs::blocking_async(|| emptied_removed(daemon, path)).await?;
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
    /// renamed to its tombstone. Whoever asked for it may never ask again, or, a call having failed
    /// that told nobody the ID, can't (board 19989).
    Removal,
    /// Its directory, at its own path, and no file in it at any depth: a removal's last state, or a making's first.
    Empty,
}

/// What the cell directory at `path` is a [`Leftover`] of, if it is one. Any other is a cell, or its
/// caller's, whose next opening makes it anew.
fn leftover(daemon: &Daemon, path: &Path) -> Result<Option<Leftover>, Errno> {
    use local_cell::{UnmadeDescription, UnmadeOwnership};
    let failed = |err| stat_failed(path, err);
    if local_cell::deleting_host(path).map_err(failed)? {
        return Ok(Some(Leftover::Removal));
    }
    let Some(described) = unmade_described(&daemon.host, path)? else { return Ok(None) };
    let marked = local_cell::unmade_ownership_host(path).map_err(failed)?;
    let for_nobody = match described {
        UnmadeDescription::Whole(described) => described.ephemeral && marked.is_owned(),
        UnmadeDescription::Absent if marked == UnmadeOwnership::Absent => {
            // Nothing says what it is of, unless it holds nothing, at a cell's own path: another's,
            // or an operator's, is not the daemon's to remove.
            let own = daemon.disk_pool().is_some_and(|pool| pool.cell_at(path).is_some());
            let empty = own && holds_no_file(path).map_err(failed)?;
            return Ok(empty.then_some(Leftover::Empty));
        }
        UnmadeDescription::Absent | UnmadeDescription::Torn(_) => marked != UnmadeOwnership::Absent,
    };
    Ok(for_nobody.then_some(Leftover::Making))
}

/// Whether `dir` has no file in it, at any depth: directories alone, or nothing.
fn holds_no_file(dir: &Path) -> std::io::Result<bool> {
    // sync host_fs: run off the async workers, with `leftover`'s other looks (`leftover_cells_cleared`).
    for entry in host_fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() || !holds_no_file(&entry.path())? {
            return Ok(false);
        }
    }
    Ok(true)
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
    not_removed(path, removed)
}

/// Removes the cell directory at `path`, here alone, which holds no file.
fn emptied_removed(daemon: &Daemon, path: &Path) -> Result<(), Errno> {
    let removed = local_cell::remove_dir_all_on(daemon.host.local(), path);
    not_removed(path, removed.map_err(anyhow::Error::new))
}

/// The errno of `removed`, what removing the leftover at `path` came to, logged.
fn not_removed(path: &Path, removed: Result<(), anyhow::Error>) -> Result<(), Errno> {
    removed.map_err(|err| {
        log::warn!("cladefsd: removing what is left at {}: {err:#}", path.display());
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
