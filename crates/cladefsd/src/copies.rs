// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: which of a cell's directories on this host is the cell, and what becomes of the
//! others (`spec_models::handover`).
//!
//! A hand-over leaves its source with the directory it gave, marked `offered`, and its target with
//! the one it brought, marked `staged` ([`cell_dir::HandOver`]). The cell's head names the one
//! directory that is the cell, and nothing else says so: not a marker, which only says that the
//! head is to be asked, nor what this daemon did before it restarted. So nothing here recovers a
//! hand-over that a crash cut short: a lookup asks the head ([`settle`]), and one sweep removes
//! what the head names no more ([`sweep`]), whatever left it there.

use crate::Daemon;
use crate::cells::{self, blocking};
use crate::disks::{CellCopy, CopyState, DiskPool, Leftover};
use crate::storage::daemon_bucket_on;
use bucket_cell::head::handover::{Offer, Withdrawn, withdraw};
use bucket_cell::layout::Head;
use bucket_cell::object_bucket::ObjectBucket;
use cladefs_core::cell_dir::{HandOver, OFFERED, STAGED, unmark_many_on, unmark_on};
use cladefs_core::{CellId, Errno, copies};
use futures::StreamExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// The cells swept at once: each reads a head.
const SWEPT_AT_ONCE: usize = 16;

fn pool(d: &Daemon) -> Result<&Arc<DiskPool>, Errno> {
    d.disk_pool().ok_or(Errno::ENOTSUP)
}

/// The errno of a bucket's error in `doing` something to `cell`, said.
fn failed(doing: &str, cell: CellId, err: bucket_cell::Error) -> Errno {
    log::warn!("cladefsd: {doing} {cell}: {err}");
    cladefs_core::Error::new(err).errno().unwrap_or(Errno::EIO)
}

/// Reads the cell's taking record (one GET, no state-epoch listing): `settle` and `swept` inspect
/// only taking-record ownership/swaps/deletion/origin, so avoiding `states::newest` keeps drain
/// sweeps fast even after many empty handover epochs. Cancels promptly on control-RPC caller
/// disconnect (`caller::until_gone`) while remaining uncancellable in background sweeps.
async fn head_of(bucket: &ObjectBucket, cell: CellId) -> Result<Option<Head>, Errno> {
    let head = cladefs_core::caller::until_gone(bucket_cell::head::get_record(bucket, cell))
        .await
        .ok_or(Errno::ECONNABORTED)?;
    head.map_err(|err| failed("reading the head of", cell, err))
}

async fn read_head_of(
    bucket: &Arc<ObjectBucket>,
    cell: CellId,
) -> Result<Option<(cladefs_core::host_cell::BoundHead, Head)>, Errno> {
    let read = bucket_cell::head::read(&**bucket, cell)
        .await
        .map_err(|err| failed("reading the head of", cell, err.into()))?;
    let head = read.head().map_err(|err| failed("reading the head of", cell, err))?;
    Ok(head.map(|head| {
        (cladefs_core::host_cell::BoundHead::new(Arc::clone(bucket), cell, read), head)
    }))
}

/// The head of `cell`, a live one, if the directory at `path` is the cell: the one it names,
/// alongside its [`cladefs_core::host_cell::BoundHead`] so callers can reuse it only when the
/// directory resolves to the same bucket instance and cell ID.
pub(crate) async fn naming(
    d: &Arc<Daemon>,
    cell: CellId,
    path: &Path,
) -> Result<Option<(cladefs_core::host_cell::BoundHead, Head)>, Errno> {
    let bucket = daemon_bucket_on(d)?;
    let head = cladefs_core::caller::until_gone(read_head_of(&bucket, cell)).await;
    let live = |head: &Head| !head.deleted() && !head.shredded && head.forking().is_none();
    let here_id = d.boot_id();
    let here = |head: &Head| {
        head.copy == Some(copies::at(path))
            && head.ephemeral_owner.is_none_or(|owner| owner == here_id)
    };
    Ok(head.ok_or(Errno::ECONNABORTED)??.filter(|(_, head)| live(head) && here(head)))
}

/// The directory of `cell` that its head names, if it is one of this daemon's: what a lookup asks
/// for once a hand-over closed or brought one of them ([`crate::disks::Found::AskHead`]).
pub(crate) async fn settle(d: &Arc<Daemon>, cell: CellId) -> Result<Option<PathBuf>, Errno> {
    let pool = pool(d)?;
    let head = head_of(&*daemon_bucket_on(d)?, cell).await?;
    let Some(head) = head.filter(|head| !head.deleted()) else { return Ok(None) };
    let here = cladefs_core::ephemeral_host::incarnation_on(&d.host);
    let named = |copy: &CellCopy| {
        Some(copies::at(&copy.path)) == head.copy
            && head.ephemeral_owner.is_none_or(|owner| owner == here)
    };
    let (copies, whole) = pool.look(cell);
    match copies.into_iter().find(named) {
        Some(CellCopy { path, state }) => {
            if state == CopyState::Staged {
                match cells::hold_cell_alone_within(d, &path, Duration::ZERO).await {
                    Ok(_hold) if pool.state(cell, &path) == Some(CopyState::Staged) => {
                        unmark(d, pool, cell, &path, STAGED).await?;
                    }
                    // Left to the hand-over that brings it, which still has it.
                    Ok(_) | Err(Errno::EBUSY) => {}
                    Err(err) => return Err(err),
                }
            }
            Ok(Some(path))
        }
        None => {
            // It may be on a disk of this host's that is offline.
            match whole || head.ephemeral_owner.is_some_and(|owner| owner != here) {
                true => Ok(None),
                false => Err(Errno::EIO),
            }
        }
    }
}

/// Takes `marker` out of the directory at `path`, held, which is the cell: here from now on, if a
/// hand-over brought it. When clearing `OFFERED`, removes any leftover `STAGED` marker first so
/// `CopyState::Cell` can never strand `STAGED` on disk (which blocks opens/uploads with `EBUSY`
/// and hides the directory from `pool.unsettled()`).
pub(crate) async fn unmark(
    d: &Daemon,
    pool: &DiskPool,
    cell: CellId,
    path: &Path,
    marker: &'static str,
) -> Result<(), Errno> {
    let (local, dir) = (Arc::clone(d.host.local()), path.to_owned());
    blocking(move || {
        if marker == OFFERED {
            unmark_many_on(&local, &dir, &[STAGED, OFFERED])
        } else {
            unmark_on(&local, &dir, marker)
        }
    })
    .await?;
    pool.set(cell, path, CopyState::Cell);
    let counts = &crate::migration::COUNTS;
    crate::migration::count(
        if marker == STAGED { &counts.moved_here } else { &counts.taken_back },
        1,
    );
    Ok(())
}

/// Removes an obsolete `STAGED` marker from `path`, held, without altering its `DiskPool` state
/// (for directories already proven to be the cell or `CopyState::Left` that still carry a stale
/// `STAGED` file).
pub(crate) async fn remove_stale_staged(d: &Daemon, path: &Path) -> Result<(), Errno> {
    let (local, dir) = (Arc::clone(d.host.local()), path.to_owned());
    blocking(move || unmark_on(&local, &dir, STAGED)).await
}

/// Whether the cell directory at `path` is closed for a hand-over: only an opening for a guest
/// takes it back ([`reclaim`]); whatever else would write it is refused.
pub(crate) fn is_offered(d: &Daemon, path: &Path) -> bool {
    let state = d.disk_pool().and_then(|pool| pool.state(DiskPool::cell_at(path)?, path));
    state == Some(CopyState::Offered)
}

/// `EBUSY` if the cell directory at `path` is closed for a hand-over ([`is_offered`]).
pub(crate) fn refuse_offered(d: &Daemon, path: &Path) -> Result<(), Errno> {
    match is_offered(d, path) {
        true => Err(Errno::EBUSY),
        false => Ok(()),
    }
}

/// Has the cell at `path`, held, offered to no one, for a guest to open it: a hand-over of it that
/// is still under way can't take it from here on. `ENOENT` if one took it already.
pub(crate) async fn reclaim(d: &Arc<Daemon>, path: &Path) -> Result<(), Errno> {
    let Some(cell) = DiskPool::cell_at(path).filter(|_| is_offered(d, path)) else { return Ok(()) };
    match HandOver::of(path, OFFERED).await? {
        Some(said) => take_back(d, cell, path, &said).await?.map_or(Err(Errno::ENOENT), Ok),
        None => {
            remove_stale_staged(d, path).await?;
            pool(d)?.set(cell, path, CopyState::Cell);
            Ok(())
        }
    }
}

/// Ends the offer that `said`, the marker of `cell`'s directory at `path`, held, says of: the head
/// first, so that no move lands any more, the marker only then. None if the cell left.
pub(crate) async fn take_back(
    d: &Arc<Daemon>,
    cell: CellId,
    path: &Path,
    said: &HandOver,
) -> Result<Option<()>, Errno> {
    // Never written so: an offer says of which record it was made.
    let swaps = said.swaps.ok_or(Errno::EIO)?;
    // A withdrawal asks nothing of the log.
    let offer = Offer { copy: copies::at(path), swaps, epoch: 0, whole_through: None };
    let withdrawn = withdraw(&*daemon_bucket_on(d)?, cell, &offer).await;
    match withdrawn.map_err(|err| failed("withdrawing the offer of", cell, err))? {
        Withdrawn::Kept(held) if held.head.swaps > swaps => {
            unmark(d, pool(d)?, cell, path, OFFERED).await.map(Some)
        }
        Withdrawn::Kept(held) => {
            log::warn!(
                "cladefsd: offered marker in {} for cell {cell} has swaps {swaps} ahead of \
                 head swaps {}; refusing to clear OFFERED unfenced",
                path.display(),
                held.head.swaps
            );
            Err(Errno::EIO)
        }
        Withdrawn::Left(_) => Ok(None),
    }
}

/// What the markers of a directory say.
#[derive(Clone, Debug, Default)]
struct Said {
    offered: Option<HandOver>,
    staged: Option<HandOver>,
}

/// What becomes of a directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fate {
    /// It is the cell.
    Cell,
    /// A move that names it may land yet.
    Wait,
    /// It is the cell no more, and kept.
    Left,
    /// It goes.
    Gone,
}

/// The incarnation of the host that got the cell from a directory that `said` it was offered: its
/// head's, or if the cell ended since, the offer's target.
fn winner(said: &Said, head: Option<&Head>) -> Option<u64> {
    let offered = said.offered.as_ref()?;
    match head.filter(|head| !head.deleted()) {
        Some(head) => head.ephemeral_owner,
        None => Some(offered.target).filter(|&target| target != 0),
    }
}

/// What becomes of the directory of `copy` on host boot `here`, whose markers say `said`, by its
/// cell's `head`, and whether the host of its [`winner`] was decommissioned
/// (`spec_models::handover`'s `sweepable`).
fn fate(copy: u64, here: u64, said: &Said, head: Option<&Head>, winner_dead: bool) -> Fate {
    let live = head.filter(|head| !head.deleted());
    if live.is_some_and(|head| {
        head.copy == Some(copy) && head.ephemeral_owner.is_none_or(|owner| owner == here)
    }) {
        return Fate::Cell;
    }
    // None was sent while the target still copied it — unless it was an ephemeral move targeted at
    // a prior boot ID of this host (`staged.target != 0 && staged.target != here`), which can never
    // land on this boot.
    if let (Some(staged), Some(head)) = (&said.staged, live)
        && staged.swaps.is_some_and(|swaps| head.swaps <= swaps)
        && (staged.target == 0 || staged.target == here)
    {
        return Fate::Wait;
    }
    // A persistent cell's old directory is for its hand-over's end (`FinishCellHandover`) or
    // `DropCell`, but for one that never was the cell.
    let was_the_cell = said.offered.is_some() || said.staged.is_none();
    if live.is_some_and(|head| head.ephemeral_owner.is_none()) && was_the_cell {
        return Fate::Left;
    }
    // The winner's disk is taken for lost: this may be all there is of the cell.
    if said.offered.is_some() && winner_dead {
        return Fate::Left;
    }
    Fate::Gone
}

/// Whether [`swept`] runs during live service or during final daemon drain (after `calls_work`
/// and `peers_stopped` have completed, so no handover plan can outlive this host).
#[derive(Clone, Copy, PartialEq, Eq)]
enum SweepMode {
    Live,
    Draining,
}

/// Sees to the directories of `cell` that a hand-over closed or brought: removes what its head
/// names no more, and no move will, but for what is kept. One in use is left for later.
pub(crate) async fn sweep(d: &Arc<Daemon>, cell: CellId) -> Result<(), Errno> {
    sweep_with(d, cell, SweepMode::Live).await
}

async fn sweep_with(d: &Arc<Daemon>, cell: CellId, mode: SweepMode) -> Result<(), Errno> {
    let pool = pool(d)?;
    for CellCopy { path, .. } in pool.copies(cell) {
        swept(d, pool, cell, &path, mode).await?;
    }
    Ok(())
}

async fn swept(
    d: &Arc<Daemon>,
    pool: &DiskPool,
    cell: CellId,
    path: &Path,
    mode: SweepMode,
) -> Result<(), Errno> {
    let marked = || matches!(pool.state(cell, path), Some(CopyState::Offered | CopyState::Staged));
    if !marked() {
        return Ok(());
    }
    // Claimed before the head is read, so that what it says of the directory holds until it goes.
    let _hold = match cells::hold_cell_alone_within(d, path, Duration::ZERO).await {
        Ok(hold) if marked() => hold,
        Ok(_) | Err(Errno::EBUSY) => return Ok(()),
        Err(err) => return Err(err),
    };
    // Its description goes first of all ([`remove`]): one without has nothing to lose.
    if !cells::exists(&path.join(local_cell::DESCRIPTION)).await? {
        return remove(d, pool, cell, path).await;
    }
    let said = Said {
        offered: HandOver::of(path, OFFERED).await?,
        staged: HandOver::of(path, STAGED).await?,
    };
    let bucket = daemon_bucket_on(d)?;
    let head = head_of(&bucket, cell).await?;
    let head = head.as_ref();
    // After the head: a host that got the cell later than its tombstone shows as decommissioned.
    let dead = match winner(&said, head) {
        Some(host) => {
            let origin = head.and_then(Head::origin);
            cladefs_core::caller::until_gone(bucket_cell::lifecycle::incarnation_decommissioned(
                &*bucket, host, cell, origin,
            ))
            .await
            .ok_or(Errno::ECONNABORTED)?
            .map_err(|err| failed("looking for the tombstone of the host of", cell, err))?
        }
        None => false,
    };
    match fate(copies::at(path), d.boot_id(), &said, head, dead) {
        Fate::Cell => match (&said.offered, head) {
            (None, _) => unmark(d, pool, cell, path, STAGED).await,
            // An `OFFERED` marker always records which `head.swaps` it was made of; one missing
            // `swaps` or ahead of the monotonic head is corrupt and must not clear `OFFERED`
            // without fencing.
            (Some(offered), head)
                if offered.swaps.is_none_or(|swaps| head.is_some_and(|h| h.swaps < swaps)) =>
            {
                log::warn!(
                    "cladefsd: offered marker in {} for cell {cell} has invalid swaps {:?} \
                     (head swaps {:?})",
                    path.display(),
                    offered.swaps,
                    head.map(|h| h.swaps)
                );
                Err(Errno::EIO)
            }
            // Its offer ended, and the cell is here still: open to all again.
            (Some(offered), Some(head)) if offered.swaps.is_some_and(|s| head.swaps > s) => {
                unmark(d, pool, cell, path, OFFERED).await
            }
            // During final drain (after `calls_work` and `peers_stopped`), no handover plan can
            // outlive this daemon: atomically withdraw the standing offer on `<C>head` so local
            // commits upload before exit (or, if a target already landed the swap, let the next
            // `unattended::settled` pass observe the moved head and settle this copy).
            (Some(offered), Some(_)) if mode == SweepMode::Draining => {
                if take_back(d, cell, path, offered).await?.is_none() {
                    log::info!(
                        "cladefsd: drain withdrawal of {} found cell {cell} already moved",
                        path.display()
                    );
                }
                Ok(())
            }
            _ => {
                if said.staged.is_some() {
                    remove_stale_staged(d, path).await?;
                }
                Ok(())
            }
        },
        Fate::Wait if mode == SweepMode::Draining => {
            fence_and_remove_staged(d, pool, cell, path, &bucket, &said, head).await
        }
        Fate::Wait => Ok(()),
        Fate::Left => {
            if said.staged.is_some() {
                remove_stale_staged(d, path).await?;
            }
            if dead {
                log::warn!(
                    "cladefsd: keeping {}, a copy of cell {cell} as this host handed it over: the \
                     host that got it was decommissioned",
                    path.display()
                );
            }
            pool.set(cell, path, CopyState::Left);
            Ok(())
        }
        Fate::Gone => {
            log::info!("cladefsd: removing {}, no longer cell {cell}", path.display());
            remove(d, pool, cell, path).await
        }
    }
}

/// Fences any delayed conditional `move_cell` targeting an unlanded `Fate::Wait` staged copy
/// before removing it during final drain (`spec_models::handover` `sweep_waits_for_plan`).
///
/// Waiting for `calls_work` and `peers_stopped` only stops local RPCs; a delayed conditional PUT
/// sent by a prior crashed daemon on this disk could still land against the unchanged `head.swaps`.
/// Advancing `head.swaps` via `withdraw` on the current owner's copy atomically fences any such
/// in-flight move (`Error::Stale`); if the head already moved before our fence landed, keep the
/// directory so the next `unattended::settled` pass re-reads `<C>head`, unmarks `STAGED` if this
/// copy now owns the cell, and uploads its commits.
async fn fence_and_remove_staged(
    d: &Arc<Daemon>,
    pool: &DiskPool,
    cell: CellId,
    path: &Path,
    bucket: &ObjectBucket,
    said: &Said,
    head: Option<&Head>,
) -> Result<(), Errno> {
    let (Some(staged), Some(head)) = (&said.staged, head) else {
        return Ok(());
    };
    let Some(staged_swaps) = staged.swaps else {
        return Ok(());
    };
    if head.swaps < staged_swaps {
        log::warn!(
            "cladefsd: staged copy {} has swaps {staged_swaps} ahead of head swaps {} for cell \
             {cell}; leaving staged",
            path.display(),
            head.swaps
        );
        return Err(Errno::EIO);
    }
    if let Some(source_copy) = head.copy {
        let offer = Offer { copy: source_copy, swaps: staged_swaps, epoch: 0, whole_through: None };
        match withdraw(bucket, cell, &offer)
            .await
            .map_err(|err| failed("fencing late move to staged copy of", cell, err))?
        {
            Withdrawn::Kept(held)
                if held.head.swaps > staged_swaps && held.head.copy != Some(copies::at(path)) => {}
            Withdrawn::Kept(_) | Withdrawn::Left(_) => {
                log::info!(
                    "cladefsd: drain fence of staged copy {} observed head change for cell {cell}; \
                     deferring to next sweep",
                    path.display()
                );
                return Ok(());
            }
        }
    }
    log::info!(
        "cladefsd: removing fenced unlanded staged copy {} during drain of cell {cell}",
        path.display()
    );
    remove(d, pool, cell, path).await
}

/// Whether the plan of the ID `plan` offered the cell in the directory `copy`, or something began to
/// remove it since: it says of none then, and has nothing to lose.
pub(crate) async fn given_by(copy: &CellCopy, plan: &[u8; 32]) -> Result<bool, Errno> {
    let CellCopy { path, state } = copy;
    if !matches!(state, CopyState::Offered | CopyState::Left) {
        return Ok(false);
    }
    if !cells::exists(&path.join(local_cell::DESCRIPTION)).await? {
        return Ok(true);
    }
    let said = HandOver::of(path, OFFERED).await?;
    Ok(said.is_some_and(|said| said.plan == *plan))
}

/// Removes the directories that were `cell`'s here, and are kept until told otherwise, for `DropCell`:
/// whether any was. Waits for whoever has one, unlike [`sweep`].
pub(crate) async fn remove_left(d: &Arc<Daemon>, cell: CellId) -> Result<bool, Errno> {
    let _taking = crate::migration::target::taking_cancelable(d, cell).await?;
    sweep(d, cell).await?;
    let pool = pool(d)?;
    let mut removed = false;
    for CellCopy { path, state } in pool.copies(cell) {
        if state == CopyState::Left {
            let _hold = cells::hold_cell_alone(d, &path).await?;
            remove(d, pool, cell, &path).await?;
            removed = true;
        }
    }
    Ok(removed)
}

/// Prefix for directories moved out of the cell namespace before local-only removal so an
/// interrupted cleanup (even an EIO on the final `rmdir`) can never leave an empty cell-named
/// directory that `clear_empty_held` would misclassify as an unmade creation (review #2118 #8482).
pub(crate) const REMOVING_PREFIX: &str = ".removing-";

/// Removes the directory at `path`, held, which is not `cell`: renames it out of the cell
/// namespace first, durably, so that any interruption (including EIO on the final `rmdir`) leaves
/// only a `.removing-*` directory that sweeps strictly locally without touching the bucket head.
pub(crate) async fn remove(
    d: &Daemon,
    pool: &DiskPool,
    cell: CellId,
    path: &Path,
) -> Result<(), Errno> {
    remove_local_only(d, Some(pool), cell, path).await
}

/// Shared durable local-only removal used by [`remove`] and by `clear_empty_held` for interrupted
/// handover directories (review #2133 #8580/#8582/#8583): atomically renames `<CELL>.<COPY>` to
/// `.removing-<CELL>.<COPY>`, retires path-keyed bookkeeping for the original path, syncs the
/// parent directory BEFORE deleting contents, and queues `Leftover::LocalRemoval` on any
/// post-rename failure.
pub(crate) async fn remove_local_only(
    d: &Daemon,
    pool: Option<&DiskPool>,
    cell: CellId,
    path: &Path,
) -> Result<(), Errno> {
    cells::remove_upload_interval(d, path);
    cladefs_core::host_cell::forget_directory_on(&d.host, path);
    let removing = match (path.parent(), path.file_name().and_then(|n| n.to_str())) {
        (Some(parent), Some(name)) => parent.join(format!("{REMOVING_PREFIX}{name}")),
        _ => {
            log::warn!("cladefsd: cannot form removing path for {}", path.display());
            return Err(Errno::EINVAL);
        }
    };
    let parent =
        removing.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    // Step 1: atomically rename `<TENANT>/<CELL>.<COPY>` -> `<TENANT>/.removing-<CELL>.<COPY>`.
    // If rename fails (e.g. EIO), `<CELL>.<COPY>` remains intact on disk with its markers and is
    // retried on the next sweep; once renamed, it can never become `Leftover::Empty`.
    match host_fs::aio::rename(path, &removing).await {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // Already gone (or previously renamed): check explicitly whether `.removing-*` remains,
            // preserving retry bookkeeping if the existence probe itself fails (review #2133 #8583).
            match host_fs::aio::exists(&removing).await {
                Ok(false) => {
                    local_cell::forget_removed_dir_on(d.host.local(), path);
                    if let Some(pool) = pool {
                        pool.forget(cell, path);
                        pool.cleaned(path);
                    }
                    return Ok(());
                }
                Ok(true) => {}
                Err(err) => {
                    log::warn!("cladefsd: probing {} during removal: {err:#}", removing.display());
                    return Err(Errno::EIO);
                }
            }
        }
        Err(err) => {
            log::warn!("cladefsd: renaming {} for removal: {err:#}", path.display());
            return Err(Errno::EIO);
        }
    }
    // Retire path-keyed local-cell bookkeeping (`unuploaded`, `lost`, `whole`, `deferral`) and any
    // leftover entry for the original cell path now that it has left the cell namespace (review
    // #2133 #8580, review #2137 #8618).
    local_cell::forget_removed_dir_on(d.host.local(), path);
    if let Some(pool) = pool {
        pool.forget(cell, path);
        pool.cleaned(path);
    }
    if let Err(err) = host_fs::aio::sync_dir(parent).await {
        log::warn!("cladefsd: syncing parent after renaming {}: {err:#}", path.display());
        if let Some(pool) = pool {
            pool.leave(cell, &removing, Leftover::LocalRemoval);
        }
        return Err(Errno::EIO);
    }
    let (local, removing_for_fs) = (Arc::clone(d.host.local()), removing.clone());
    let rm = host_fs::blocking_async(move || {
        match local_cell::remove_dir_all_on(&local, &removing_for_fs) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    })
    .await;
    if let Err(err) = rm {
        log::warn!("cladefsd: removing {}: {err:#}", removing.display());
        if !matches!(host_fs::aio::exists(&removing).await, Ok(false))
            && let Some(pool) = pool
        {
            pool.leave(cell, &removing, Leftover::LocalRemoval);
        }
        return Err(Errno::EIO);
    }
    if let Err(err) = host_fs::aio::sync_dir(parent).await {
        log::warn!("cladefsd: syncing parent after removing {}: {err:#}", removing.display());
        return Err(Errno::EIO);
    }
    Ok(())
}

/// Sees to every directory that anything left on this daemon's disks: what makings, this daemon's or
/// the one's before it, left unmade ([`cells::clean_unmade`]), the rest of a removal cut short
/// ([`cells::finish_removal`]), undescribed leftovers ([`cells::clear_empty`]), and what hand-overs
/// did ([`sweep`]).
/// What fails is left as it is, for the next sweep of them all: unmade, it opens as no cell.
pub(crate) async fn sweep_all(d: &Arc<Daemon>) {
    let Some(pool) = d.disk_pool() else { return };
    pool.list_rest().await;
    let mut cleaned = 0usize;
    for (cell, path, left) in pool.leftovers() {
        let cleared = match left {
            Leftover::Making => clean(d, cell, &path).await,
            Leftover::Removal => cells::finish_removal(d, cell, &path).await,
            Leftover::LocalRemoval => cells::finish_local_removal(d, cell, &path).await,
            Leftover::Empty => cells::clear_empty(d, cell, &path).await,
        };
        match cleared {
            Ok(()) => {
                pool.cleaned(&path);
                cleaned += 1;
            }
            Err(err) => {
                log::warn!("cladefsd: cleaning up {}, for later: {err}", path.display());
            }
        }
    }
    if cleaned > 0 {
        log::info!("cladefsd: cleaned up {cleaned} leftover cell directories");
    }
    sweep_unsettled(d).await;
}

/// Sees to every directory that a hand-over closed or brought ([`sweep`]).
async fn sweep_unsettled(d: &Arc<Daemon>) {
    let Some(pool) = d.disk_pool() else { return };
    sweep_each(d, pool.unsettled()).await;
}

/// [`sweep`]s each of `cells`: what fails is left for the next sweep.
pub(crate) async fn sweep_each(d: &Arc<Daemon>, cells: Vec<CellId>) {
    sweep_each_with(d, cells, SweepMode::Live).await;
}

/// Final-drain sweep used by [`crate::unattended::finish`] once `calls_work` and `peers_stopped`
/// have completed: withdraws standing offers on cells still owned here (so unuploaded commits
/// upload before exit) and fences then removes unlanded staged copies (`Fate::Wait`).
pub(crate) async fn sweep_each_draining(d: &Arc<Daemon>, cells: Vec<CellId>) {
    sweep_each_with(d, cells, SweepMode::Draining).await;
}

async fn sweep_each_with(d: &Arc<Daemon>, cells: Vec<CellId>, mode: SweepMode) {
    futures::stream::iter(cells)
        .for_each_concurrent(SWEPT_AT_ONCE, |cell| async move {
            if let Err(err) = sweep_with(d, cell, mode).await {
                log::warn!("cladefsd: sweeping the directories of cell {cell}, for later: {err}");
            }
        })
        .await;
}

/// Cleans up the directory at `path` if a making of `cell` left it: not if it is whole by now.
async fn clean(d: &Arc<Daemon>, cell: CellId, path: &Path) -> Result<(), Errno> {
    let _hold = cells::hold_cell_alone_within(d, path, Duration::ZERO).await?;
    cells::clean_unmade(d, cell, path).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const COPY: u64 = 7;
    const OTHER: u64 = 8;

    fn head(copy: u64, owner: Option<u64>, swaps: u64, deleted: bool) -> Head {
        Head {
            copy: Some(copy),
            ephemeral_owner: owner,
            swaps,
            epoch: if deleted { Head::FINAL } else { 1 },
            ..Head::default()
        }
    }

    fn said(swaps: Option<u64>, target: u64) -> HandOver {
        HandOver { plan: [1; 32], swaps, target, digest: [2; 32] }
    }

    fn edge() -> impl Strategy<Value = u64> {
        prop_oneof![Just(0), Just(1), Just(2), Just(u64::MAX - 1), Just(u64::MAX), any::<u64>()]
    }

    proptest! {
        /// A directory goes only if no head names it, nor ever will, and nobody may need it.
        #[test]
        fn a_directory_goes_only_once_nobody_needs_it(
            named: bool, ephemeral: bool, same_boot: bool, dead: bool,
            deleted in proptest::bool::weighted(0.2), gone in proptest::bool::weighted(0.2),
            swaps in edge(),
            offered in proptest::option::of(edge()),
            staged in proptest::option::of(proptest::option::of(edge())),
            unmoved: bool,
        ) {
            // The very record that the copy was offered from: its move may land yet.
            let staged = if unmoved { staged.map(|at| at.map(|_| swaps)) } else { staged };
            let copy = if named { COPY } else { OTHER };
            let here = 3u64;
            let owner = if same_boot { here } else { 5 };
            let found = head(copy, ephemeral.then_some(owner), swaps, deleted);
            let found = (!gone).then_some(&found);
            let target = if ephemeral { owner } else { 0 };
            let said = Said {
                offered: offered.map(|swaps| said(Some(swaps), 5)),
                staged: staged.map(|s| said(s, target)),
            };
            let live = !gone && !deleted;
            let live_here = live && named && (!ephemeral || same_boot);
            let fate = fate(COPY, here, &said, found, dead);
            prop_assert_eq!(fate == Fate::Cell, live_here);
            if fate == Fate::Gone {
                prop_assert!(!live_here);
                prop_assert!(!(dead && offered.is_some()));
                // A move of its plan can't land any more (either swaps advanced or its target boot
                // ID is gone).
                let dead_target = ephemeral && !same_boot;
                prop_assert!(
                    !live
                        || dead_target
                        || staged.flatten().is_none_or(|staged| swaps > staged)
                );
                prop_assert!(!live || ephemeral || (offered.is_none() && staged.is_some()));
            }
        }
    }

    #[test]
    fn the_winner_is_whom_the_head_names_or_else_the_target() {
        let offered = Said { offered: Some(said(Some(4), 5)), staged: None };
        assert_eq!(winner(&offered, Some(&head(OTHER, Some(3), 5, false))), Some(3));
        assert_eq!(winner(&offered, Some(&head(OTHER, None, 5, false))), None);
        assert_eq!(winner(&offered, Some(&head(OTHER, Some(3), 5, true))), Some(5));
        assert_eq!(winner(&offered, None), Some(5));
        assert_eq!(winner(&Said::default(), None), None);
    }
}
