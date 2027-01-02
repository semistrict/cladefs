// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: which of a cell's directories on this host is the cell, and what becomes of the
//! others (`spec_models::handover`).
//!
//! A hand-over leaves its source with the directory it offered, and its target with the one it brought,
//! each known as such by its daemon ([`CopyState`]), whose cells none after it has. The cell's head
//! names the one directory that is the cell, and nothing else says so: what the daemon knows says only
//! that the head is to be asked. So nothing here finishes a hand-over that was cut short: a lookup asks
//! the head ([`settle`]), and one sweep removes what the head names no more ([`sweep`]), whatever left
//! it there.
//!
//! An offered cell stays in memory as it is, and is this host's until its head names another
//! directory: its VM, back before that, has the offer withdrawn, and goes on ([`reclaim`]).

use crate::Daemon;
use crate::cells::{self, Hold};
use crate::disks::{CellCopy, CopyState, DiskPool, HandOver, Leftover};
use crate::storage::daemon_bucket_on;
use bucket_cell::head::handover::{Offer, Withdrawn, withdraw};
use bucket_cell::layout::Head;
use bucket_cell::object_bucket::ObjectBucket;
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

/// Whether the directory at `path`, on one of `d`'s disks, is `cell`, a live one, as its head says.
pub(crate) async fn is_named(d: &Arc<Daemon>, cell: CellId, path: &Path) -> Result<bool, Errno> {
    let head = head_of(&*daemon_bucket_on(d)?, cell).await?;
    let live = head.filter(|head| !head.deleted() && !head.shredded);
    Ok(live.is_some_and(|head| head.copy == Some(copies::at(path))))
}

/// The directory of `cell` that its head names, if it is one of this daemon's: what a lookup asks
/// for once a hand-over offered or brought one of them ([`crate::disks::Found::AskHead`]).
pub(crate) async fn settle(d: &Arc<Daemon>, cell: CellId) -> Result<Option<PathBuf>, Errno> {
    let pool = pool(d)?;
    let head = head_of(&*daemon_bucket_on(d)?, cell).await?;
    let Some(head) = head.filter(|head| !head.deleted()) else { return Ok(None) };
    let here = cladefs_core::ephemeral_host::incarnation_on(&d.host);
    let named = |copy: &CellCopy| names(&head, copies::at(&copy.path), here);
    let Some(CellCopy { path, state }) = pool.copies(cell).into_iter().find(named) else {
        return Ok(None);
    };
    if matches!(state, CopyState::Staged(_)) {
        match cells::hold_cell_alone_within(d, &path, Duration::ZERO).await {
            Ok(_hold) if pool.state(cell, &path) == Some(state) => {
                is_here_now(d, pool, cell, &path).await?;
            }
            // Left to the hand-over that brings it, which still has it.
            Ok(_) | Err(Errno::EBUSY) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(Some(path))
}

/// Whether `head`, a live one, names the directory of `copy` on host boot `here` as its cell.
fn names(head: &Head, copy: u64, here: u64) -> bool {
    head.copy == Some(copy) && head.ephemeral_owner.is_none_or(|owner| owner == here)
}

/// The directory at `path`, held, which a hand-over brought, is `cell` from now on: what it has that
/// its bucket may lack goes there, if no VM opens the cell first ([`cells::go_on_uploading`]).
pub(crate) async fn is_here_now(
    d: &Arc<Daemon>,
    pool: &DiskPool,
    cell: CellId,
    path: &Path,
) -> Result<(), Errno> {
    pool.set(cell, path, CopyState::Cell);
    match cells::never_uploads(path).await? {
        true => host_fs::blocking_async(|| d.host.local().strike_closed(path)).await,
        false => cells::go_on_uploading(d, path, cells::GUEST_FIRST),
    }
    crate::migration::count(&crate::migration::COUNTS.moved_here, 1);
    Ok(())
}

/// Whether the directory at `path` is `cell` here, as far as is known without a read of its head: no
/// hand-over offered or brought it.
pub(crate) fn is_the_cell(d: &Daemon, cell: CellId, path: &Path) -> bool {
    d.disk_pool().is_none_or(|pool| pool.state(cell, path) == Some(CopyState::Cell))
}

/// The cell of the directory at `path`, and what a hand-over made of it, if one offered or brought it.
fn handed_over(d: &Daemon, path: &Path) -> Option<(CellId, CopyState)> {
    let cell = DiskPool::cell_at(path)?;
    let state = d.disk_pool()?.state(cell, path)?;
    (state != CopyState::Cell).then_some((cell, state))
}

/// `EBUSY` if the cell whose directory is at `path` is offered to another host, whose VM's opening alone
/// takes it back ([`reclaim`]), or if a hand-over that isn't done brought the directory.
pub(crate) fn refuse_handed_over(d: &Daemon, path: &Path) -> Result<(), Errno> {
    handed_over(d, path).map_or(Ok(()), |_| Err(Errno::EBUSY))
}

/// Has the cell at `path`, which `hold` holds, offered to no one, for a guest to open it: a hand-over
/// of it that is still under way can't take it from here on. `ENOENT` if one took it already; `EBUSY`
/// if one that isn't done brought the directory.
pub(crate) async fn reclaim(d: &Arc<Daemon>, path: &Path, hold: &Arc<Hold>) -> Result<(), Errno> {
    let Some((cell, state)) = handed_over(d, path) else { return Ok(()) };
    let CopyState::Offered(over) = state else { return Err(Errno::EBUSY) };
    take_back(d, cell, path, hold, &over).await?.ok_or(Errno::ENOENT)
}

/// Ends the offer `over` of `cell`, whose directory is at `path` and which `hold` holds, so that no move
/// by it lands any more: the cell goes on as it is in memory, if it is there. None if it left.
pub(crate) async fn take_back(
    d: &Arc<Daemon>,
    cell: CellId,
    path: &Path,
    hold: &Arc<Hold>,
    over: &HandOver,
) -> Result<Option<()>, Errno> {
    let pool = pool(d)?;
    let in_memory = hold.cell().filter(|live| live.is_usable());
    let goes_on = match &in_memory {
        // Its writer, which alone writes the head, ends the offer, and writes on.
        Some(live) if !live.is_ephemeral() => cells::offered_no_more(d, hold, live).await.is_ok(),
        _ => false,
    };
    if !goes_on {
        let offer = Offer { copy: copies::at(path), swaps: over.swaps };
        let withdrawn = withdraw(&*daemon_bucket_on(d)?, cell, &offer).await;
        match withdrawn.map_err(|err| failed("withdrawing the offer of", cell, err))? {
            Withdrawn::Kept(_) => {}
            Withdrawn::Left(_) => return Ok(None),
        }
        match &in_memory {
            Some(live) if live.is_ephemeral() => cells::offered_no_more(d, hold, live).await?,
            // Its writer is done with, the cell this host's still: its next opening takes it anew.
            _ => cells::reopens(d, path, hold).await?,
        }
    }
    pool.set(cell, path, CopyState::Cell);
    crate::migration::count(&crate::migration::COUNTS.taken_back, 1);
    Ok(Some(()))
}

/// What becomes of a directory that a hand-over offered or brought.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fate {
    /// It is the cell, and no move by the hand-over lands any more.
    Cell,
    /// A move by the hand-over may land yet, to it or from it.
    Moving,
    /// It is not the cell, and never will be.
    Gone,
}

/// What becomes of the directory of `copy` on host boot `here`, which is `state`, by its cell's `head`
/// (`spec_models::handover`'s `sweepable`).
fn fate(copy: u64, here: u64, state: &CopyState, head: Option<&Head>) -> Fate {
    let Some(head) = head.filter(|head| !head.deleted()) else { return Fate::Gone };
    let named = names(head, copy, here);
    // An offer is good for a move of the very record it was made of.
    let stands = |over: &HandOver| head.swaps <= over.swaps;
    match state {
        CopyState::Cell => Fate::Cell,
        CopyState::Offered(over) if named && stands(over) => Fate::Moving,
        CopyState::Offered(_) | CopyState::Staged(_) if named => Fate::Cell,
        CopyState::Staged(Some(over)) if stands(over) => Fate::Moving,
        CopyState::Offered(_) | CopyState::Staged(_) => Fate::Gone,
    }
}

/// Who has [`swept`] look at a cell's directories.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sweeping {
    /// The daemon as it serves: what is in use is left for later.
    Serving,
    /// A `DropCell`, which waits for what is in use.
    Dropping,
    /// The daemon's drain, once neither calls nor peers run, so that no hand-over outlives it.
    Draining,
}

/// Sees to the directories of `cell` that a hand-over offered or brought: removes what its head
/// names no more, and no move will. One in use is left for later.
pub(crate) async fn sweep(d: &Arc<Daemon>, cell: CellId) -> Result<(), Errno> {
    sweep_for(d, cell, Sweeping::Serving).await
}

async fn sweep_for(d: &Arc<Daemon>, cell: CellId, whom: Sweeping) -> Result<(), Errno> {
    let pool = pool(d)?;
    for CellCopy { path, state } in pool.copies(cell) {
        if state != CopyState::Cell {
            swept(d, pool, cell, &path, whom).await?;
        }
    }
    Ok(())
}

async fn swept(
    d: &Arc<Daemon>,
    pool: &DiskPool,
    cell: CellId,
    path: &Path,
    whom: Sweeping,
) -> Result<(), Errno> {
    // Claimed before the head is read, so that what it says of the directory holds until it goes.
    let hold = match whom {
        Sweeping::Dropping => cells::hold_as_it_is(d, path, cells::CLOSE_WAIT).await?,
        Sweeping::Serving | Sweeping::Draining => {
            match cells::hold_as_it_is(d, path, Duration::ZERO).await {
                Err(Errno::EBUSY) => return Ok(()),
                held => held?,
            }
        }
    };
    let state = match pool.state(cell, path) {
        None | Some(CopyState::Cell) => return Ok(()),
        Some(state) => state,
    };
    let bucket = daemon_bucket_on(d)?;
    let head = head_of(&bucket, cell).await?;
    match (fate(copies::at(path), d.boot_id(), &state, head.as_ref()), &state) {
        (_, CopyState::Cell) => Ok(()),
        (Fate::Cell, CopyState::Offered(over)) => {
            take_back(d, cell, path, &hold, over).await.map(drop)
        }
        (Fate::Cell, CopyState::Staged(_)) => is_here_now(d, pool, cell, path).await,
        (Fate::Moving, _) if whom != Sweeping::Draining => Ok(()),
        // What of the cell its bucket lacks goes there before this daemon ends: if it moved first, the
        // next pass of [`settle_all`] finds it so.
        (Fate::Moving, CopyState::Offered(over)) => {
            take_back(d, cell, path, &hold, over).await.map(drop)
        }
        (Fate::Moving, CopyState::Staged(over)) => {
            match fenced(cell, &bucket, over.as_deref(), head.as_ref(), path).await? {
                true => gone(d, pool, cell, path, &hold).await,
                false => Ok(()),
            }
        }
        (Fate::Gone, _) => gone(d, pool, cell, path, &hold).await,
    }
}

/// Has the directory at `path`, which `hold` holds and which is not `cell`, nor ever will be, gone, and
/// what there is of it in memory.
async fn gone(
    d: &Arc<Daemon>,
    pool: &DiskPool,
    cell: CellId,
    path: &Path,
    hold: &Arc<Hold>,
) -> Result<(), Errno> {
    log::info!("cladefsd: removing {}, no longer cell {cell}", path.display());
    cells::give_up_held(d, path, hold).await?;
    remove(d, pool, cell, path).await
}

/// Has no move of `cell` land any more to the directory at `path`, which the hand-over `over` brought
/// here, as the daemon drains: whether it has. Not if the head changed meanwhile, which may name the
/// directory by now: the next pass of [`settle_all`] asks it again.
///
/// Its own calls are done, and its peers' ([`Sweeping::Draining`]), but a write of the head that one of
/// them sent may be under way still, and would leave the cell with a host that is gone. Writing the
/// head for the source, whose cell it is, ends the offer that it goes by.
async fn fenced(
    cell: CellId,
    bucket: &ObjectBucket,
    over: Option<&HandOver>,
    head: Option<&Head>,
    path: &Path,
) -> Result<bool, Errno> {
    let (Some(over), Some(source)) = (over, head.and_then(|head| head.copy)) else {
        return Ok(true);
    };
    let offer = Offer { copy: source, swaps: over.swaps };
    let withdrawn = withdraw(bucket, cell, &offer).await;
    match withdrawn.map_err(|err| failed("fencing a late move of", cell, err))? {
        Withdrawn::Kept(held) => Ok(held.head.copy != Some(copies::at(path))),
        Withdrawn::Left(_) => Ok(false),
    }
}

/// Removes the directories that were `cell`'s here, or might have become so, for `DropCell`: whether
/// any was. Waits for whoever has one, unlike [`sweep`].
pub(crate) async fn remove_left(d: &Arc<Daemon>, cell: CellId) -> Result<bool, Errno> {
    let _taking = crate::migration::target::taking_cancelable(d, cell).await?;
    let pool = pool(d)?;
    let before = pool.copies(cell).len();
    sweep_for(d, cell, Sweeping::Dropping).await?;
    Ok(pool.copies(cell).len() < before)
}

/// Prefix for directories moved out of the cell namespace before local-only removal so an
/// interrupted cleanup (even an EIO on the final `rmdir`) can never leave an empty cell-named
/// directory that would be taken for an unmade creation (review #2118 #8482).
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

/// Shared durable local-only removal used by [`remove`] and by [`cells::finish_removal`] for
/// interrupted handover directories (review #2133 #8580/#8582/#8583): atomically renames `<CELL>.<COPY>` to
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
    // retried on the next sweep.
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
    // Retire path-keyed local-cell bookkeeping (`unuploaded`, `lost`, `brought`, `deferral`) and any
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

/// Sees to every directory that anything of this daemon's left on its disks: what makings left
/// unmade ([`cells::clean_unmade`]), the rest of a removal that failed ([`cells::finish_removal`]),
/// and what hand-overs did ([`sweep`]).
/// What fails is left as it is, for the next sweep of them all: unmade, it opens as no cell.
pub(crate) async fn sweep_all(d: &Arc<Daemon>) {
    let Some(pool) = d.disk_pool() else { return };
    let mut cleaned = 0usize;
    for (cell, path, left) in pool.leftovers() {
        let cleared = match left {
            Leftover::Making => clean(d, cell, &path).await,
            Leftover::Removal => cells::finish_removal(d, cell, &path).await,
            Leftover::LocalRemoval => cells::finish_local_removal(d, cell, &path).await,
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

/// Sees to every directory that a hand-over offered or brought ([`sweep`]).
async fn sweep_unsettled(d: &Arc<Daemon>) {
    let Some(pool) = d.disk_pool() else { return };
    sweep_each(d, pool.unsettled(), Sweeping::Serving).await;
}

/// Sweeps, for a drain, the directories that a hand-over offered or brought. Once, while peers' calls
/// may still end one; or, in the `last` pass, once nothing does, as no hand-over outlives this daemon,
/// until each is settled that commits may go with: the offer of a cell in memory that is this host's
/// still is withdrawn, so that the cell uploads what it has, and a copy brought here that never became
/// the cell is fenced, and removed.
pub(crate) async fn settle_all(d: &Arc<Daemon>, last: bool) {
    /// How long after a look at what is left unsettled the last pass looks again.
    const AGAIN: Duration = Duration::from_millis(50);
    let Some(pool) = d.disk_pool() else { return };
    if !last {
        return sweep_unsettled(d).await;
    }
    let at_stake = |copy: &CellCopy| match copy.state {
        // An ephemeral cell ends with this daemon, unless it moves yet.
        CopyState::Offered(_) => {
            cells::in_memory_at(d, &copy.path).is_some_and(|live| !live.is_ephemeral())
        }
        CopyState::Staged(Some(_)) => true,
        CopyState::Staged(None) | CopyState::Cell => false,
    };
    loop {
        let mut cells = pool.unsettled();
        cells.retain(|&cell| pool.copies(cell).iter().any(at_stake));
        if cells.is_empty() {
            return;
        }
        sweep_each(d, cells, Sweeping::Draining).await;
        tokio::time::sleep(AGAIN).await;
    }
}

/// [`sweep`]s each of `cells`: what fails is left for the next sweep.
async fn sweep_each(d: &Arc<Daemon>, cells: Vec<CellId>, whom: Sweeping) {
    futures::stream::iter(cells)
        .for_each_concurrent(SWEPT_AT_ONCE, |cell| async move {
            if let Err(err) = sweep_for(d, cell, whom).await {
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
    const HERE: u64 = 3;

    fn edge() -> impl Strategy<Value = u64> {
        prop_oneof![Just(0), Just(1), Just(2), Just(u64::MAX - 1), Just(u64::MAX), any::<u64>()]
    }

    fn over(swaps: u64) -> Arc<HandOver> {
        Arc::new(HandOver { plan: [1; 32], swaps, digest: [2; 32], index: None })
    }

    fn state() -> impl Strategy<Value = CopyState> {
        prop_oneof![
            edge().prop_map(|swaps| CopyState::Offered(over(swaps))),
            edge().prop_map(|swaps| CopyState::Staged(Some(over(swaps)))),
            Just(CopyState::Staged(None)),
        ]
    }

    proptest! {
        /// A directory goes only if the cell's head doesn't name it, nor ever will; and the source of
        /// an offer that stands does nothing to it.
        #[test]
        fn a_directory_goes_only_once_it_is_not_the_cell(
            named: bool, ephemeral: bool, same_boot: bool,
            deleted in proptest::bool::weighted(0.2), gone in proptest::bool::weighted(0.2),
            swaps in edge(), state in state(),
            unmoved: bool,
        ) {
            // The very record that the offer was made of: its move may land yet.
            let state = match state {
                CopyState::Offered(_) if unmoved => CopyState::Offered(over(swaps)),
                CopyState::Staged(Some(_)) if unmoved => CopyState::Staged(Some(over(swaps))),
                state => state,
            };
            let head = Head {
                copy: Some(if named { COPY } else { OTHER }),
                ephemeral_owner: ephemeral.then_some(if same_boot { HERE } else { 5 }),
                swaps,
                epoch: if deleted { Head::FINAL } else { 1 },
                ..Head::default()
            };
            let live = !gone && !deleted;
            let is_the_cell = live && named && (!ephemeral || same_boot);
            let may_land = live && match &state {
                CopyState::Offered(over) => is_the_cell && swaps <= over.swaps,
                CopyState::Staged(Some(over)) => !is_the_cell && swaps <= over.swaps,
                CopyState::Staged(None) | CopyState::Cell => false,
            };
            let fate = fate(COPY, HERE, &state, (!gone).then_some(&head));
            prop_assert_eq!(fate == Fate::Moving, may_land);
            prop_assert_eq!(fate == Fate::Gone, !is_the_cell && !may_land);
        }
    }
}
