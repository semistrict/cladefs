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
/// `delete_unmade_child` (with the placement's fencing token, refusing ephemeral heads) before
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
    let managed = daemon.disk_pool().is_some_and(|pool| pool.disk_of(path).is_some());
    let named = managed.then(|| DiskPool::cell_at(path)).flatten();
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
/// `ephemeral`. A head another writer took is left untouched, and only the abandoned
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
        let copy = cladefs_core::copies::at(path);
        let ending = bucket_cell::lifecycle::delete_unmade_ephemeral(bucket, cell, copy, holder);
        if retired(ending.await)? {
            return Ok(());
        }
    }
    log::warn!(
        "cladefsd: unmade cell {cell} at {} is another writer's in the bucket, or handed over; \
         removing its local directory without retiring its head",
        path.display()
    );
    Ok(())
}

/// Ends the head of the cell whose own path `path` is, if it is an ephemeral one of this host's: all
/// that an empty directory there, a fork's or a cell's whose making a crash cut short, may have
/// left in the bucket and be known to have.
pub(super) async fn retire_ephemeral_at(daemon: &Arc<Daemon>, path: &Path) -> Result<(), Errno> {
    let managed = daemon.disk_pool().is_some_and(|pool| pool.disk_of(path).is_some());
    let Some(cell) = managed.then(|| DiskPool::cell_at(path)).flatten() else { return Ok(()) };
    let bucket = match daemon_bucket_on(daemon) {
        Ok(bucket) => bucket,
        Err(Errno::ENOENT) => return Ok(()),
        Err(err) => return Err(err),
    };
    retire_unmade(daemon, path, &bucket, cell, (None, true)).await
}

/// How [`delete_result`] and [`drop_here_result`] went.
type Deleted = Result<cladefs_core::host_cell::DeleteOutcome, CellError>;

/// Result of deleting or dropping a cell on the daemon, preserving whether the local cell
/// directory was already unlinked even when a subsequent parent-directory sync failed (hotbed
/// review 405 #2474, review 406 #2483).
pub(super) struct DeleteResult {
    pub(super) outcome: Deleted,
    pub(super) local_removed: bool,
}

/// Deletes the cell at `path` on `daemon`, or the fork whose handle it is, and its branch in its
/// bucket ([`OpenCell::delete`], [`bucket_of`]): `EBUSY` while a connection has it open.
#[cfg(test)]
pub(crate) async fn delete(daemon: &Arc<Daemon>, path: PathBuf) -> Result<(), Errno> {
    match delete_result(daemon, path).await.map_err(|err| err.errno)? {
        cladefs_core::host_cell::DeleteOutcome::Deleted => Ok(()),
        cladefs_core::host_cell::DeleteOutcome::LocalRemovedMissingMetadata => Err(Errno::ENOENT),
    }
}

/// Deletes the cell and its branch in the bucket. The disk pool forgets
/// the directory whenever it was actually removed, including when a trailing parent sync failed
/// after `rmdir` (hotbed review 405 #2474, review 406 #2483). Bucket resolution runs AFTER
/// `hold_alone` / locking the cell directory so concurrent path replacement cannot target the
/// wrong bucket (review 862 finding 5056).
pub(crate) async fn delete_result(daemon: &Arc<Daemon>, path: PathBuf) -> Deleted {
    delete_alone(daemon, path, true).await.outcome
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

/// Deletes only the local cell, leaving its branch in the bucket. The disk pool forgets
/// the directory as [`delete_result`]'s does.
pub(crate) async fn drop_here_result(daemon: &Arc<Daemon>, path: PathBuf) -> Deleted {
    delete_alone(daemon, path, false).await.outcome
}

/// Drops the local copy of an untold cell whose making failed, returning whether the directory
/// itself was already unlinked even if a trailing parent sync failed.
pub(super) async fn drop_here_untold(daemon: &Arc<Daemon>, path: PathBuf) -> DeleteResult {
    delete_alone(daemon, path, false).await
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

/// Holds the cell at `path` to remove its directory: with the cell itself, if `whole`, a cell
/// deleted or one this host alone has, which is ended in its bucket first if it is in memory, and
/// whose commits need go nowhere then; or, all it has uploaded, its copy here alone.
pub(super) async fn hold_for_removal(
    daemon: &Arc<Daemon>,
    path: &Path,
    whole: bool,
) -> Result<AloneHold, CellError> {
    match whole {
        true => hold_given_up(daemon, path, true).await,
        false => Ok(hold_alone_within(daemon, path, CLOSE_WAIT).await?),
    }
}

/// Deletes the cell at `path` on `daemon`, and its branch in its bucket when `delete_bucket` is
/// `true`.
pub(super) async fn delete_alone(
    daemon: &Arc<Daemon>,
    path: PathBuf,
    delete_bucket: bool,
) -> DeleteResult {
    let failed = |err: CellError| DeleteResult { outcome: Err(err), local_removed: false };
    match torn_unmade_removed(daemon, &path, delete_bucket).await {
        Ok(true) => {
            return DeleteResult {
                outcome: Ok(cladefs_core::host_cell::DeleteOutcome::LocalRemovedMissingMetadata),
                local_removed: true,
            };
        }
        Ok(false) => {}
        Err(errno) => return failed(errno.into()),
    }
    let key = cell_dir_key(&path);
    // Acquire `taking(child)` BEFORE `hold_alone(path)` (matching `target::take_over`,
    // `target::give_up`, and `target::reap_idle`) so ephemeral deletion and retirement are
    // serialized by child ID against `target::prepare` without lock-order inversion (review 331
    // #1953/#1957).
    let (child, taking, held) = loop {
        let child = match peek_ephemeral_child(&path).await {
            Ok(child) => child,
            Err(errno) => return failed(errno.into()),
        };
        let taking = match child {
            Some(c) => match crate::migration::target::taking_cancelable(daemon, c).await {
                Ok(taking) => Some(taking),
                Err(errno) => return failed(errno.into()),
            },
            None => None,
        };
        let whole = delete_bucket || child.is_some();
        let held = match hold_for_removal(daemon, &path, whole).await {
            Ok(held) => held,
            Err(err) => return failed(err),
        };
        match peek_ephemeral_child(&path).await {
            Ok(again) if again == child => break (child, taking, held),
            Ok(_) => {}
            Err(errno) => return failed(errno.into()),
        }
    };
    // One that a build before left half promoted is not refused, whatever its marker says (board
    // 19835; `local_cell::PROMOTING_MARKER`): while its head says it is ephemeral,
    // `OpenCell::delete_on` ends the head; once it is persistent, the bucket holds every commit of
    // the cell, and a drop removes the copy alone ([`persistent_beside`]); and with no `store`, it
    // is what a removal cut short left. But a deletion is, of one whose head is persistent and whose
    // `store` isn't: dropped here first, it is deleted wherever it is taken.
    let ephemeral_on_disk = match is_ephemeral_dir(&path).await {
        Ok(ephemeral) => ephemeral,
        Err(errno) => return failed(errno.into()),
    };
    let is_ephemeral = ephemeral_on_disk || taking.is_some();
    bucket_cell::buggify::maybe_yield("cells::delete_alone").await;
    let _guards = (taking, held);
    // Offered to another host, whose move may land yet, or never: this may be all there is of its
    // last commits. What ends its branch too ends the offer with it.
    if !delete_bucket
        && !is_ephemeral
        && let Err(errno) = crate::copies::refuse_offered(daemon, &path)
    {
        return failed(errno.into());
    }
    // Ephemeral cells have no durable copy outside this host, so `DropCell` destroys them and must
    // end `<child>head` in the bucket just like `DeleteCell` (storage v11).
    let bucket = match delete_bucket || is_ephemeral {
        true => {
            let bucket = match cladefs_core::caller::until_gone(bucket_of(daemon, &path)).await {
                Some(Ok(bucket)) => bucket,
                Some(Err(errno)) => return failed(errno.into()),
                None => return failed(Errno::ECONNABORTED.into()),
            };
            let left = match child {
                Some(cell) if !delete_bucket => {
                    match persistent_beside(daemon, &path, &bucket, cell).await {
                        Ok(left) => left,
                        Err(errno) => return failed(errno.into()),
                    }
                }
                _ => false,
            };
            (!left).then_some(bucket)
        }
        false => None,
    };
    let deleted = OpenCell::delete_on_outcome(&daemon.host, &path, bucket.as_deref()).await;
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
        if let Some(pool) = daemon.disk_pool()
            && let Some(cell) = DiskPool::cell_at(&path)
        {
            pool.forget(cell, &path);
        }
    } else if let Some(pool) = daemon.disk_pool()
        && let Some(cell) = DiskPool::cell_at(&path)
    {
        // If `delete_on_outcome` failed after tombstoning or unlinking `store`, finish the local
        // removal on the next sweep once the disk recovers; if `store` is still intact,
        // `finish_removal` leaves it alone.
        pool.leave(cell, &path, crate::disks::Leftover::Removal);
    }
    let outcome = deleted.map_err(|err| error_of(format_args!("deleting {}", path.display()), err));
    DeleteResult { outcome, local_removed }
}

/// Whether the cell `cell`, whose directory at `path` still says it is ephemeral, is persistent: a
/// promotion of a build before, which marked the directory once all of it was uploaded and nothing
/// might commit to it any more, was cut short after the cell's state in its bucket, `bucket`, held
/// it all. The directory is a left copy then, wherever the cell went on to; as is one whose drop, having
/// found that, was itself cut short, whose bucket its tombstone names.
async fn persistent_beside(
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
            Some(
                cladefs_core::caller::until_gone(loading)
                    .await
                    .ok_or(Errno::ECONNABORTED)?
                    .map_err(|err| {
                        log::warn!(
                            "cladefsd: opening bucket {url}, of the cell at {}: {err:#}",
                            path.display()
                        );
                        Errno::EIO
                    })?,
            )
        }
        Some((_, None)) => None,
        None if exists(&path.join(local_cell::PROMOTING_MARKER)).await? => None,
        None => return Ok(false),
    };
    let bucket = named.as_deref().unwrap_or(bucket);
    let head = cladefs_core::caller::until_gone(bucket_cell::head::get(bucket, cell))
        .await
        .ok_or(Errno::ECONNABORTED)?
        .map_err(|err| {
            log::warn!("cladefsd: the head of {cell}, whose copy is dropped: {err:#}");
            cladefs_core::Error::new(err).errno().unwrap_or(Errno::EIO)
        })?;
    Ok(head.is_some_and(|head| !head.deleted() && head.ephemeral_owner.is_none()))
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
    let _held = hold_for_removal(daemon, path, delete_bucket).await.map_err(|err| err.errno)?;
    // Made anew, or cleared, before it was held.
    if !torn().await? {
        return Ok(false);
    }
    remove_unmade_bucket_cell(daemon, path).await?;
    if let (Some(pool), Some(cell)) = (daemon.disk_pool(), DiskPool::cell_at(path)) {
        pool.forget(cell, path);
    }
    Ok(true)
}

/// Whether `path` holds an ephemeral cell's description (`store`). Returns `Ok(false)` if `store`
/// is absent (for example an interrupted deletion or unmade directory) and propagates non-`NotFound`
/// I/O errors as `EIO`. Ownership of ephemeral cells is enforced in the bucket on `<child>head`
/// (storage v11).
pub(super) async fn is_ephemeral_dir(path: &Path) -> Result<bool, Errno> {
    described(path, |path| local_cell::host_ephemeral(path)).await
}

/// cladefs: whether nothing of what is at `path` is ever its bucket's to get, as its description
/// says: an ephemeral cell's directory, until it is promoted, or a version's.
pub(crate) async fn never_uploads(path: &Path) -> Result<bool, Errno> {
    described(path, |path| {
        Ok(local_cell::host_ephemeral(path)? || local_cell::host_version(path)?.is_some())
    })
    .await
}

/// Whether the description of the cell directory at `path` says so, as `says` reads it: `false`
/// if there is none.
async fn described(
    path: &Path,
    says: impl Fn(&Path) -> Result<bool, anyhow::Error> + Send + 'static,
) -> Result<bool, Errno> {
    let check = path.to_owned();
    host_fs::blocking_async(move || match says(&check) {
        Ok(said) => Ok(said),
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
