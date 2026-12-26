// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Cell deletion, tombstones and recovery.

use super::*;
use bucket_cell::Bucket as _;

/// Holder-bound bucket + local deletion for a freshly forked cell whose post-fork setup (such as
/// `OPEN_FORK` capacity growth) failed while the caller already holds `path` (review 421 #2620,
/// review 423 #2630, review 425 #2631, review 446 #2817).
///
/// Never renames `store -> store.deleted` and never uses token-only `OpenCell::delete_on_outcome`
/// (which could delete a later writer's bucket head after a transient error or restart). Instead,
/// ensures `UNMADE` records `expected` (`owned-holder:<holder>`) and delegates to
/// [`remove_unmade_bucket_cell`], which retires the bucket head strictly via holder-bound
/// `delete_unmade_child` before descriptor-bound local directory removal. If the local filesystem
/// became read-only after `UNMADE` had already been settled, still attempts holder-bound
/// `delete_unmade_child` directly using `daemon.host`'s token.
///
/// Its future boxed, made in a frame of its own, as [`open_cell_at`]'s (board 16360):
/// `Connection::open_held` awaits it at several places.
pub(crate) fn delete_held_bucket_cell<'a>(
    daemon: &'a Arc<Daemon>,
    path: &'a Path,
    expected: bucket_cell::lifecycle::UnmadeHead,
) -> futures::future::BoxFuture<'a, ()> {
    Box::pin(cladefs_core::caller::finish_to_end(held_deleted(daemon, path, expected)))
}

/// [`delete_held_bucket_cell`]'s deletion, unboxed.
pub(super) async fn held_deleted(
    daemon: &Arc<Daemon>,
    path: &Path,
    expected: bucket_cell::lifecycle::UnmadeHead,
) {
    let mark_path = path.to_owned();
    let mark_res = blocking(move || {
        local_cell::mark_unmade_owned_head_on(&mark_path, expected).map_err(|io| {
            log::warn!("cladefsd: recording owned unmade head at {}: {io:#}", mark_path.display());
            Errno::EIO
        })
    })
    .await;
    if mark_res.is_ok() {
        if let Err(err) = remove_unmade_bucket_cell(daemon, path).await {
            log::warn!(
                "cladefsd: deleting failed fork at {} (preserving unmade state for retry): {err}",
                path.display()
            );
        }
        return;
    }
    // `mark_unmade_owned_head_on` failed (e.g. `EROFS`). If `UNMADE` is still on disk (the usual
    // case since `open_with_head_on` persisted `owned-holder:<holder>` before `head::take` and the
    // caller abandoned deferral), `remove_unmade_bucket_cell` still performs holder-bound bucket
    // retirement before attempting local removal. If `UNMADE` was already settled before `EROFS`,
    // retire our holder's bucket head directly while reachable.
    let check_host = daemon.host.clone();
    let check_path = path.to_owned();
    match blocking(move || unmade_on(&check_host, &check_path)).await {
        Ok(true) => {
            if let Err(err) = remove_unmade_bucket_cell(daemon, path).await {
                log::warn!(
                    "cladefsd: deleting failed fork at {} after marker failure (preserving unmade \
                     state for retry): {err}",
                    path.display()
                );
            }
            return;
        }
        Ok(false) => {}
        // A read failure authorizes no local removal. The in-memory expected head and the
        // holder token still fence bucket retirement, even if no marker remains for a retry.
        Err(err) => log::warn!(
            "cladefsd: cannot verify failed fork marker at {}: {err}. Retiring only the expected head",
            path.display()
        ),
    }
    let bucket_res = bucket_of(daemon, path).await;
    let info_path = path.to_owned();
    let cell_meta = blocking(move || {
        let cell = local_cell::host_cell(&info_path).map_err(|err| {
            log::warn!("cladefsd: reading failed fork cell id at {}: {err:#}", info_path.display());
            Errno::EIO
        })?;
        let token = local_cell::host_token(&info_path).map_err(|err| {
            log::warn!("cladefsd: reading failed fork token at {}: {err:#}", info_path.display());
            Errno::EIO
        })?;
        Ok((cell, token))
    })
    .await;
    if let (Ok(bucket), Ok((cell, placed_token))) = (&bucket_res, cell_meta) {
        let token = match placed_token {
            Some(token) => Ok(token),
            None => cladefs_core::bucket::host_token_on(&daemon.host),
        };
        match token {
            Ok(token) => {
                if let Err(del_err) = bucket_cell::lifecycle::delete_unmade_child(
                    &**bucket,
                    cell,
                    bucket.random_u64(),
                    token,
                    expected,
                )
                .await
                {
                    log::warn!(
                        "cladefsd: retiring failed fork {cell} at {} after marker failure: \
                         {del_err:#}",
                        path.display()
                    );
                }
            }
            Err(tok_err) => {
                log::warn!(
                    "cladefsd: resolving host token for failed fork {cell} at {}: {tok_err:#}",
                    path.display()
                );
            }
        }
    }
    log::warn!("cladefsd: leaving failed fork at {} intact after marker failure", path.display());
}

/// Removes an `unmade` directory at `path`, first retiring any published owned bucket child
/// described by its `store` metadata (review 425 #2631, board 15718).
///
/// If a prior failed fork could neither rename `store -> store.deleted` nor unlink `unmade` (for
/// example because the local filesystem went read-only), `store` and `unmade` (carrying
/// `UNMADE_OWNED_MARKER`) both remain on disk. Retiring any live bucket head via
/// `delete_unmade_child` (with the placement's fencing token, refusing promoting heads) before
/// removing the local directory ensures restarts and retries never orphan a published bucket child
/// or its inherited references, while unmarked `unmade` directories from interrupted `Taken`
/// attaches are removed locally without touching the existing bucket cell.
///
/// Its future boxed, made in a frame of its own, as [`open_cell_at`]'s (board 16360):
/// `Connection::open_held` awaits it at several places.
pub(crate) fn remove_unmade_bucket_cell<'a>(
    daemon: &'a Arc<Daemon>,
    path: &'a Path,
) -> futures::future::BoxFuture<'a, Result<(), Errno>> {
    Box::pin(unmade_removed(daemon, path))
}

/// [`remove_unmade_bucket_cell`]'s removal, unboxed.
pub(super) async fn unmade_removed(daemon: &Arc<Daemon>, path: &Path) -> Result<(), Errno> {
    /// What of the directory's cell the bucket may hold, to be retired first.
    enum UnmadeBucket {
        Skip,
        LocalOnly {
            dir_inode: Option<(u64, u64)>,
        },
        Retire {
            cell: CellId,
            /// Whether its description names it; else its path does alone.
            described: bool,
            bucket_url: Option<String>,
            /// Its head as a persistent cell's, if it may be one: the token of its placement, and
            /// what its marker says of it.
            persistent: Option<(Option<u64>, bucket_cell::lifecycle::UnmadeHead)>,
            /// Whether it may be an ephemeral cell's.
            ephemeral: bool,
            dir_inode: Option<(u64, u64)>,
        },
    }
    let host = daemon.host.clone();
    let inspected_path = path.to_owned();
    let named = daemon.disk_pool().and_then(|pool| pool.cell_at(path));
    let plan = blocking(move || {
        let dir_inode = local_cell::host_dir_inode(&inspected_path)
            .map_err(|err| stat_failed(&inspected_path, err))?;
        #[cfg(all(unix, not(madsim)))]
        if dir_inode.is_none() {
            return Ok(UnmadeBucket::Skip);
        }
        if local_cell::deleting_host(&inspected_path)
            .map_err(|err| stat_failed(&inspected_path, err))?
        {
            return Ok(UnmadeBucket::Skip);
        }
        if !unmade_on(&host, &inspected_path)? {
            return Ok(UnmadeBucket::Skip);
        }
        // Only retire a bucket head if `unmade` explicitly carries an owned-child marker written
        // for newly created/forked children. An interrupted `Taken`/`Named` attach (or an
        // unmarked 0-byte `unmade` file) is cleaned up strictly locally without
        // touching the existing bucket cell or creating `store.deleted`, avoiding both `ESTALE`
        // wedges and live production cell deletion; errors reading `store` are propagated so
        // transient I/O errors never silently drop reconciliation identity (board 15718, review
        // 437 #2763/#2764/#2772, review 439 #2793/#2798).
        let shown = inspected_path.display();
        let ownership = local_cell::unmade_ownership_host(&inspected_path).map_err(|err| {
            log::warn!("cladefsd: reading unmade marker at {shown}: {err}");
            Errno::EIO
        })?;
        if ownership == local_cell::UnmadeOwnership::Absent {
            return Ok(UnmadeBucket::LocalOnly { dir_inode });
        }
        let described = local_cell::unmade_description_host(&inspected_path).map_err(|err| {
            log::warn!("cladefsd: reading unmade cell description at {shown}: {err:#}");
            Errno::EIO
        })?;
        let expected = ownership.unmade_head();
        let described = match described {
            local_cell::UnmadeDescription::Whole(described) => described,
            // A crash cut the making short before its description was durable: it will never name
            // its cell, so that keeping the directory for a later try would keep it for good
            // (board 19787). A fork's head is published before its directory is made, or, its
            // durability deferred, before that is durable: at its cell's own path, the path names
            // it, of whichever kind. A marker of no bytes is an attach's, or a making's whose crash
            // kept its name alone: only an ephemeral head says itself that it is this host's, and
            // no attach is to one, so that kind alone is ended (board 19828).
            unnamed => {
                log::warn!(
                    "cladefsd: removing {shown}, whose making a crash cut short: marked \
                     {ownership:?}, described {unnamed:?}, its path naming {named:?}"
                );
                return Ok(match named {
                    Some(cell) => UnmadeBucket::Retire {
                        cell,
                        described: false,
                        bucket_url: None,
                        persistent: expected.map(|expected| (None, expected)),
                        ephemeral: true,
                        dir_inode,
                    },
                    None => UnmadeBucket::LocalOnly { dir_inode },
                });
            }
        };
        let local_cell::UnmadeCell { cell, bucket: bucket_url, version, ephemeral, token } =
            described;
        let Some(expected) = expected else {
            log::warn!(
                "cladefsd: cleaning unmarked unmade directory at {shown} locally without \
                 retiring bucket cell {cell} (interrupted Taken attach)"
            );
            return Ok(UnmadeBucket::LocalOnly { dir_inode });
        };
        if version.is_some() {
            return Ok(UnmadeBucket::LocalOnly { dir_inode });
        }
        Ok(UnmadeBucket::Retire {
            cell,
            described: true,
            bucket_url,
            persistent: (!ephemeral).then_some((token, expected)),
            ephemeral,
            dir_inode,
        })
    })
    .await?;

    let (expected_cell, dir_inode) = match plan {
        UnmadeBucket::Skip => return Ok(()),
        UnmadeBucket::LocalOnly { dir_inode } => {
            // Remove local-only unmade directories via descriptor-bound cleanup without renaming
            // `store -> store.deleted` so an interruption mid-cleanup can never leave a deletion
            // tombstone and a concurrent replacement is never touched (board 15718, review 437
            // #2763, review 446 #2818).
            let host = daemon.host.clone();
            let remove_path = path.to_owned();
            return blocking(move || {
                local_cell::remove_verified_unmade_dir_on(
                    host.local(),
                    &remove_path,
                    dir_inode,
                    None,
                )
                .map_err(|err| {
                    log::warn!(
                        "cladefsd: removing local-only unmade cell at {}: {err:#}",
                        remove_path.display()
                    );
                    Errno::EIO
                })
            })
            .await;
        }
        UnmadeBucket::Retire { cell, described, bucket_url, persistent, ephemeral, dir_inode } => {
            let bucket = match bucket_url {
                Some(_) => Some(bucket_of(daemon, path).await?),
                None => match daemon_bucket_on(daemon) {
                    Ok(bucket) => Some(bucket),
                    Err(Errno::ENOENT) => None,
                    Err(err) => return Err(err),
                },
            };
            if let Some(bucket) = bucket {
                if bucket_cell::buggify_fault!("cells::remove_unmade_retire", 0.10) {
                    return Err(Errno::EIO);
                }
                retire_unmade(daemon, path, &bucket, cell, (persistent, ephemeral)).await?;
            }
            (described.then_some(cell), dir_inode)
        }
    };

    let host = daemon.host.clone();
    let remove_path = path.to_owned();
    blocking(move || {
        // Descriptor-bound local removal after bucket await so a concurrent process replacing
        // `remove_path` while we awaited the bucket is never deleted, and `store.deleted` is never
        // written (review 444 #2815, review 446 #2818).
        local_cell::remove_verified_unmade_dir_on(
            host.local(),
            &remove_path,
            dir_inode,
            expected_cell,
        )
        .map_err(|err| {
            log::warn!(
                "cladefsd: removing retired unmade cell at {}: {err:#}",
                remove_path.display()
            );
            Errno::EIO
        })
    })
    .await
}

/// Ends the head in `bucket` of `cell`, whose unmade directory is at `path`, as each kind of cell
/// it may be of: `persistent`, with the token of its placement and the head its maker left;
/// `ephemeral`. A head another writer took, or promoted, is left untouched, and only the abandoned
/// local directory is the caller's to clear (without writing `store.deleted`; review 444
/// #2812/#2815).
async fn retire_unmade(
    daemon: &Arc<Daemon>,
    path: &Path,
    bucket: &bucket_cell::object_bucket::ObjectBucket,
    cell: CellId,
    (persistent, ephemeral): (Option<(Option<u64>, bucket_cell::lifecycle::UnmadeHead)>, bool),
) -> Result<(), Errno> {
    let retired = |ended: Result<bool, bucket_cell::Error>| match ended {
        Ok(_) => Ok(true),
        Err(bucket_cell::Error::Stale) => Ok(false),
        Err(err) => {
            log::warn!("cladefsd: retiring unmade cell {cell} at {}: {err:#}", path.display());
            Err(cladefs_core::Error::new(err).errno().unwrap_or(Errno::EIO))
        }
    };
    let holder = bucket.random_u64();
    if let Some((placed, expected)) = persistent {
        let token = match placed {
            Some(token) => token,
            None => cladefs_core::bucket::host_token_on(&daemon.host).map_err(|err| {
                log::warn!(
                    "cladefsd: resolving host token for unmade cell {cell} at {}: {err:#}",
                    path.display()
                );
                Errno::EIO
            })?,
        };
        let ending =
            bucket_cell::lifecycle::delete_unmade_child(bucket, cell, holder, token, expected);
        if retired(ending.await)? {
            return Ok(());
        }
    }
    if ephemeral {
        let incarnation = cladefs_core::ephemeral_host::incarnation_on(&daemon.host);
        let ending = bucket_cell::lifecycle::delete_ephemeral(bucket, cell, incarnation, holder);
        if retired(ending.await)? {
            return Ok(());
        }
    }
    log::warn!(
        "cladefsd: unmade cell {cell} at {} is another writer's or transfer's in the bucket; \
         removing its local directory without retiring its head",
        path.display()
    );
    Ok(())
}

/// Result of deleting or dropping a cell on the daemon, preserving whether the local cell
/// directory was already unlinked even when a subsequent parent-directory sync failed (hotbed
/// review 405 #2474, review 406 #2483).
pub(crate) struct DeleteResult {
    pub(crate) outcome: Result<cladefs_core::host_cell::DeleteOutcome, CellError>,
    pub(crate) local_removed: bool,
}

/// Deletes the cell at `path` on `daemon`, or the fork whose handle it is, and its branch in its
/// bucket ([`OpenCell::delete`], [`bucket_of`]): `EBUSY` while a connection has it open.
#[cfg(test)]
pub(crate) async fn delete(daemon: &Arc<Daemon>, path: PathBuf) -> Result<(), Errno> {
    match delete_result(daemon, path).await.outcome.map_err(|err| err.errno)? {
        cladefs_core::host_cell::DeleteOutcome::Deleted => Ok(()),
        cladefs_core::host_cell::DeleteOutcome::LocalRemovedMissingMetadata => Err(Errno::ENOENT),
    }
}

/// Deletes the cell and its branch in the bucket. Callers clear managed disk-pool indices
/// whenever the local directory was actually removed, including when a trailing parent sync
/// failed after `rmdir` (hotbed review 405 #2474, review 406 #2483). Bucket resolution runs AFTER
/// `hold_alone` / locking the cell directory so concurrent path replacement cannot target the
/// wrong bucket (review 862 finding 5056).
pub(crate) async fn delete_result(daemon: &Arc<Daemon>, path: PathBuf) -> DeleteResult {
    delete_alone(daemon, path, Removal::Cell).await
}

/// The bucket the cell at `path`, or the fork whose handle it is, keeps its branch in.
pub(crate) async fn bucket_of(
    daemon: &Arc<Daemon>,
    path: &Path,
) -> Result<Arc<bucket_cell::object_bucket::ObjectBucket>, Errno> {
    match cladefs_core::host_cell::bucket_at_async_on(&daemon.host, path).await {
        Ok(Some(bucket)) => Ok(bucket),
        Ok(None) => daemon_bucket_on(daemon),
        Err(err) => {
            log::warn!("cladefsd: the bucket of {}: {err:#}", path.display());
            Err(cladefs_core::Error::new(err).errno().unwrap_or(Errno::EIO))
        }
    }
}

/// Deletes only the local cell, leaving its branch in the bucket. Callers clear disk-pool indices
/// whenever the local directory was actually removed, including when a trailing parent sync
/// failed after `rmdir` (hotbed review 406 #2483).
pub(crate) async fn drop_here_result(daemon: &Arc<Daemon>, path: PathBuf) -> DeleteResult {
    delete_alone(daemon, path, Removal::Copy).await
}

/// What a removal of a cell's directory is to remove.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Removal {
    /// The cell, its branch in its bucket with it (`DeleteCell`).
    Cell,
    /// This host's copy (`DropCell`): all there is of an ephemeral cell, whose head ends with it.
    Copy,
    /// The copy a finished hand-over left at its source, whose placement was `token`'s
    /// ([`DeleteTarget::Left`]): `ESTALE` for any other directory, left as it is.
    Left { token: u64 },
}

impl Daemon {
    /// Drops the copy of the persistent cell `cell` that a finished hand-over left here, its
    /// source, under the fencing token `token`: its commits are the target's, which uploads them,
    /// so that here they would only ever be commits the bucket lacks, which fail a drain (board
    /// 19949). Nothing to do if it is gone, or if the cell came back since, under a later token:
    /// a retry finds either.
    pub(crate) async fn drop_left(self: &Arc<Self>, cell: CellId, token: u64) -> Result<(), Errno> {
        let Some(pool) = self.disk_pool() else { return Ok(()) };
        let Some(path) = super::find_managed_cell(pool, cell).await? else { return Ok(()) };
        let came_back = || {
            log::info!("cladefsd: cell {cell} came back since its move under token {token}");
            Ok(())
        };
        // Asked before the cell is held, which a guest of the later placement may have open
        // (`EBUSY`). What can't be read here is read again, and answered for, as it is removed.
        let placed = host_fs::blocking_async(|| local_cell::host_token(&path)).await;
        if placed.is_ok_and(|placed| placed.is_some_and(|placed| placed != token)) {
            return came_back();
        }
        let dropped = delete_alone(self, path, Removal::Left { token }).await;
        if dropped.local_removed {
            pool.forget_cell(cell);
        }
        match dropped.outcome.map_err(|err| err.errno) {
            Ok(_) | Err(Errno::ENOENT) => Ok(()),
            // No bucket is asked, whose own `ESTALE` this could be.
            Err(Errno::ESTALE) => came_back(),
            Err(errno) => Err(errno),
        }
    }
}

/// Peeks the ephemeral `CellId` of `path` (from `store`, or from `store.deleted` when resuming an
/// interrupted ephemeral deletion), returning `Ok(None)` if absent or non-ephemeral. Used to
/// acquire `migration::target::taking(child)` before `hold_alone(path)` without inverting lock
/// order (review 331 #1953/#1957, review 337 #2005/#2006).
pub(crate) async fn peek_ephemeral_child(path: &Path) -> Result<Option<CellId>, Errno> {
    let peek = path.to_owned();
    blocking(move || {
        let not_found = |err: &anyhow::Error| {
            err.chain().any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
            })
        };
        match local_cell::host_ephemeral(&peek) {
            Ok(true) => match local_cell::host_cell(&peek) {
                Ok(cell) => Ok(Some(cell)),
                Err(err) if not_found(&err) => match local_cell::host_deleted_ephemeral_cell(&peek)
                {
                    Ok(found) => Ok(found.map(|(cell, _)| cell)),
                    Err(err) => {
                        log::warn!(
                            "cladefsd: reading {} deleted description: {err:#}",
                            peek.display()
                        );
                        Err(Errno::EIO)
                    }
                },
                Err(err) => {
                    log::warn!("cladefsd: reading {} cell id: {err:#}", peek.display());
                    Err(Errno::EIO)
                }
            },
            Ok(false) => Ok(None),
            Err(err) if not_found(&err) => match local_cell::host_deleted_ephemeral_cell(&peek) {
                Ok(found) => Ok(found.map(|(cell, _)| cell)),
                Err(err) => {
                    log::warn!("cladefsd: reading {} deleted description: {err:#}", peek.display());
                    Err(Errno::EIO)
                }
            },
            Err(err) => {
                log::warn!("cladefsd: reading {} description: {err:#}", peek.display());
                Err(Errno::EIO)
            }
        }
    })
    .await
}

/// Holds the cell at `path` to remove its directory: all there is of the cell, if `whole`, a cell
/// deleted or one this host alone has, whose last commits a close needn't make local then.
async fn hold_for_removal(
    daemon: &Arc<Daemon>,
    path: &Path,
    whole: bool,
) -> Result<AloneHold, Errno> {
    if !whole {
        return hold_alone_within(daemon, path, CLOSE_WAIT).await;
    }
    let hold = daemon.table.hold_for_delete(&cell_dir_key(path), CLOSE_WAIT).await?;
    close_kept_for_caller(daemon, hold).await?.alone(CLOSE_WAIT).await
}

/// Removes the cell directory at `path` on `daemon`, and what else of the cell `removal` says.
pub(super) async fn delete_alone(
    daemon: &Arc<Daemon>,
    path: PathBuf,
    removal: Removal,
) -> DeleteResult {
    let delete_bucket = removal == Removal::Cell;
    let torn = match removal {
        // What a hand-over left was made whole.
        Removal::Left { .. } => Ok(false),
        Removal::Cell | Removal::Copy => torn_unmade_removed(daemon, &path, delete_bucket).await,
    };
    match torn {
        Ok(false) => {}
        Ok(true) => {
            use cladefs_core::host_cell::DeleteOutcome::LocalRemovedMissingMetadata;
            return DeleteResult { outcome: Ok(LocalRemovedMissingMetadata), local_removed: true };
        }
        Err(errno) => return DeleteResult { outcome: Err(errno.into()), local_removed: false },
    }
    let key = cell_dir_key(&path);
    // Acquire `taking(child)` BEFORE `hold_alone(path)` (matching `target::take_over`,
    // `target::give_up`, and `target::reap_idle`) so ephemeral deletion and retirement are
    // serialized by child ID against `target::prepare` without lock-order inversion (review 331
    // #1953/#1957).
    let (child, taking, held) = loop {
        let child = match peek_ephemeral_child(&path).await {
            Ok(child) => child,
            Err(errno) => return DeleteResult { outcome: Err(errno.into()), local_removed: false },
        };
        // An ephemeral cell is no persistent one's copy: its head is not to end with it.
        if child.is_some() && matches!(removal, Removal::Left { .. }) {
            return DeleteResult { outcome: Err(Errno::ESTALE.into()), local_removed: false };
        }
        let taking = match child {
            Some(c) => match crate::migration::target::taking_cancelable(daemon, c).await {
                Ok(taking) => Some(taking),
                Err(errno) => {
                    return DeleteResult { outcome: Err(errno.into()), local_removed: false };
                }
            },
            None => None,
        };
        let whole = delete_bucket || child.is_some();
        if crate::migration::refuses_delete(daemon, &key)
            || crate::promote::refuses_delete(daemon, &key)
        {
            return DeleteResult { outcome: Err(Errno::EBUSY.into()), local_removed: false };
        }
        let held = match hold_for_removal(daemon, &path, whole).await {
            Ok(held) => held,
            Err(errno) => return DeleteResult { outcome: Err(errno.into()), local_removed: false },
        };
        match peek_ephemeral_child(&path).await {
            Ok(now) if now == child => break (child, taking, held),
            Ok(_) => {}
            Err(errno) => return DeleteResult { outcome: Err(errno.into()), local_removed: false },
        }
    };
    // Refuse deleting a cell with an active outgoing migration (preparing, moving, or handing
    // over) or active promotion and prevent any new migration/promotion until removal completes
    // (board 5376, board 14975).
    let deleting = match crate::migration::guard_delete(daemon, &key) {
        Ok(guard) => guard,
        Err(errno) => return DeleteResult { outcome: Err(errno.into()), local_removed: false },
    };
    let deleting_promote = match crate::promote::guard_delete(daemon, &key) {
        Ok(guard) => guard,
        Err(errno) => return DeleteResult { outcome: Err(errno.into()), local_removed: false },
    };
    // Refused: a cell given up to a live migration, or an unaccepted incoming one
    // (`Migrating::Receiving`; board 11530, board 15089, review 323 #1893). One whose promotion was
    // cut short is not, whatever its marker says (board 19835): before its head is swapped,
    // `OpenCell::delete_on` ends the head; from then on the bucket holds every commit of the cell,
    // and a drop removes the copy alone ([`promoted_beside`]); once `store` says so too, it is any
    // persistent cell's; and with no `store`, it is what a removal cut short left. But a deletion
    // between the swap and `store` is, until its promotion is asked for again.
    let ephemeral_on_disk = match is_ephemeral_dir(&path).await {
        Ok(ephemeral) => ephemeral,
        Err(errno) => return DeleteResult { outcome: Err(errno.into()), local_removed: false },
    };
    let is_ephemeral = ephemeral_on_disk || taking.is_some();
    bucket_cell::buggify::maybe_yield("cells::delete_alone").await;
    let _guards = (taking, held, deleting, deleting_promote);
    // Ephemeral cells have no durable copy outside this host, so `DropCell` destroys them and must
    // end `<child>head` in the bucket just like `DeleteCell` (storage v11).
    let ending = async {
        // Refused where it is removed, if ephemeral ([`DeleteTarget::Left`]).
        if matches!(removal, Removal::Left { .. }) || (!delete_bucket && !is_ephemeral) {
            return Ok(None);
        }
        let bucket = bucket_of(daemon, &path).await?;
        let left = match child {
            Some(cell) if !delete_bucket => promoted_beside(daemon, &path, &bucket, cell).await?,
            _ => false,
        };
        Ok((!left).then_some(bucket))
    };
    let bucket = match ending.await {
        Ok(bucket) => bucket,
        Err(errno) => {
            let errno: Errno = errno;
            return DeleteResult { outcome: Err(errno.into()), local_removed: false };
        }
    };
    let target = match (removal, bucket.as_deref()) {
        (Removal::Left { token }, _) => DeleteTarget::Left { token },
        (Removal::Cell | Removal::Copy, Some(bucket)) => DeleteTarget::Bucket(Some(bucket)),
        (Removal::Cell | Removal::Copy, None) => DeleteTarget::LocalOnly,
    };
    let deleted = OpenCell::delete_on_outcome(&daemon.host, &path, target).await;
    // Clear path-local upload interval ONLY when local directory removal succeeded (including
    // `LocalRemovedMissingMetadata` or when parent-directory sync failed after `rmdir`), NEVER
    // when a bucket-side error (such as `NoBucket` -> `ENOENT`) failed before removing the local
    // cell (hotbed review 404 #2466, review 405 #2474, review 406 #2483).
    let local_removed = deleted.is_ok()
        || deleted.as_ref().is_err_and(cladefs_core::Error::local_removed_despite_error);
    if local_removed {
        daemon
            .upload_intervals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&key);
    }
    let outcome = deleted.map_err(|err| error_of(format_args!("deleting {}", path.display()), err));
    DeleteResult { outcome, local_removed }
}

/// Whether the ephemeral cell `cell`, whose directory at `path` still says it is ephemeral, was
/// promoted: a promotion, which marks the directory once all of it is uploaded and nothing may
/// commit to it any more, was cut short after it swapped the cell's head in its bucket, `bucket`.
/// The directory is a left copy then, wherever the cell went on to; as is one whose drop, having
/// found that, was itself cut short, whose bucket its tombstone names.
async fn promoted_beside(
    daemon: &Daemon,
    path: &Path,
    bucket: &bucket_cell::object_bucket::ObjectBucket,
    cell: CellId,
) -> Result<bool, Errno> {
    let deleting = path.to_owned();
    let deleted = blocking(move || {
        local_cell::host_deleted_ephemeral_cell(&deleting).map_err(|err| {
            log::warn!("cladefsd: reading {}'s tombstone: {err:#}", deleting.display());
            Errno::EIO
        })
    })
    .await?;
    let named = match deleted {
        Some((_, Some(url))) => {
            let loading = cladefs_core::host_cell::bucket_loaded_on(&daemon.host, &url);
            Some(loading.await.map_err(|err| {
                log::warn!(
                    "cladefsd: opening bucket {url}, of the cell at {}: {err:#}",
                    path.display()
                );
                Errno::EIO
            })?)
        }
        Some((_, None)) => None,
        None if exists(&path.join(local_cell::PROMOTING_MARKER)).await? => None,
        None => return Ok(false),
    };
    let bucket = named.as_deref().unwrap_or(bucket);
    let head = bucket_cell::head::get(bucket, cell).await.map_err(|err| {
        log::warn!("cladefsd: the head of {cell}, whose copy is dropped: {err:#}");
        cladefs_core::Error::new(err).errno().unwrap_or(Errno::EIO)
    })?;
    Ok(head.is_some_and(|head| {
        !head.deleted() && head.ephemeral_owner.is_none() && head.promoting.is_none()
    }))
}

/// Removes the cell directory at `path` if a crash cut its making short with its description torn,
/// and says whether it did. It names no cell for a deletion to go by, as one with no description at
/// all doesn't, and holds nothing (board 19787).
async fn torn_unmade_removed(
    daemon: &Arc<Daemon>,
    path: &Path,
    delete_bucket: bool,
) -> Result<bool, Errno> {
    let torn = || async {
        let described = host_fs::blocking_async(|| unmade_described(&daemon.host, path)).await?;
        Ok::<_, Errno>(matches!(described, Some(local_cell::UnmadeDescription::Torn(_))))
    };
    if !torn().await? {
        return Ok(false);
    }
    let _held = hold_for_removal(daemon, path, delete_bucket).await?;
    // Made anew, or cleared, before it was held.
    if !torn().await? {
        return Ok(false);
    }
    remove_unmade_bucket_cell(daemon, path).await?;
    Ok(true)
}

/// Whether `path` holds an ephemeral cell's description (`store`). Returns `Ok(false)` if `store`
/// is absent (for example an interrupted deletion or unmade directory) and propagates non-`NotFound`
/// I/O errors as `EIO`. Ownership of ephemeral cells is enforced in the bucket on `<child>head`
/// (storage v11).
pub(super) async fn is_ephemeral_dir(path: &Path) -> Result<bool, Errno> {
    let check = path.to_owned();
    host_fs::blocking_async(move || match local_cell::host_ephemeral(&check) {
        Ok(ephemeral) => Ok(ephemeral),
        Err(err)
            if err.chain().any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
            }) =>
        {
            Ok(false)
        }
        Err(err) => {
            log::warn!("cladefsd: reading {} description: {err:#}", check.display());
            Err(Errno::EIO)
        }
    })
    .await
}
