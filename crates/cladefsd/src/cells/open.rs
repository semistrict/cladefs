// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Creating, importing and opening cells.

use super::*;

/// Returns once every commit of `open_cell` ordered so far is uploaded: its flush to local cell
/// segments, then the wait for its uploads, holding no thread.
pub(crate) async fn uploaded<S>(open_cell: &Arc<S>) -> Result<(), Errno>
where
    S: Borrow<OpenCell> + Send + Sync + 'static,
{
    let cell = (**open_cell).borrow();
    let epoch = cell.make_local().await?;
    cell.uploaded(epoch).await
}

/// A new cell of `tenant`'s, its ID given by `daemon`'s bucket: `EIO` if the bucket fails, which
/// a VM process's errno can't say, so logged.
pub(crate) async fn new_cell(daemon: &Arc<Daemon>, tenant: u64) -> Result<CellId, Errno> {
    let bucket = daemon_bucket_on(daemon)?;
    cladefs_core::host_cell::new_cell(&*bucket, tenant).await.map_err(|err| {
        log::error!("cladefsd: allocating a new cell of tenant {tenant}: {err:#}");
        Errno::EIO
    })
}

/// cladefs: a new cell of `tenant`'s, its ID given by `daemon`'s bucket up front, and its canonical
/// directory on `disk`, `<disk>/cells/<TENANT>/<CELL>`, its tenant's directory made (hotbed
/// question 547): so that its opening creates and takes it there in a single taking (epoch 1),
/// with no staging rename. [`making_managed_cell`]'s alone, which clears it if its making fails.
pub(super) async fn new_managed_cell(
    daemon: &Arc<Daemon>,
    disk: &Arc<crate::disks::ManagedDisk>,
    tenant: u64,
) -> Result<(PathBuf, CellId), Errno> {
    let cell = new_cell(daemon, tenant).await?;
    drop(crate::disks::DiskPool::ensure_tenant_dir(disk, cell.tenant).await?);
    let path = crate::disks::DiskPool::cell_path(disk, cell);
    Ok((path, cell))
}

/// cladefs: the directory of `cell`, a cell kept on one of `pool`'s disks (`ENOENT` if none).
pub(crate) async fn managed_cell_dir(
    pool: &Arc<crate::disks::DiskPool>,
    cell: CellId,
) -> Result<PathBuf, Errno> {
    find_managed_cell(pool, cell).await?.ok_or(Errno::ENOENT)
}

/// Keep absence distinct from a failed lookup for callers with another source of cell state.
pub(crate) async fn find_managed_cell(
    pool: &Arc<crate::disks::DiskPool>,
    cell: CellId,
) -> Result<Option<PathBuf>, Errno> {
    pool.find_cell(cell).await
}

#[cfg(madsim)]
impl Daemon {
    /// The simulated guest's live opening, for exercising the memory backend's listing
    /// paths on the same extents its wire requests write. Drop before closing the guest.
    pub async fn simulated_open_cell(&self, cell: CellId) -> Result<Arc<OpenCell>, Errno> {
        let path = managed_cell_dir(self.disk_pool().ok_or(Errno::ENOENT)?, cell).await?;
        open_by_connection(self, &path).ok_or(Errno::ENOENT)
    }
}

/// The live writer (if any) and cell open at `path` on `daemon`, if one is not going.
pub(super) fn writer_by_connection(
    daemon: &Daemon,
    path: &Path,
) -> Option<(Option<Arc<dyn CellWriter>>, Arc<OpenCell>)> {
    let key = cell_dir_key(path);
    match daemon.table.writer(&key) {
        Some(writer) if writer.going() => None,
        Some(writer) => {
            let cell = writer.cell().cloned()?;
            Some((Some(writer), cell))
        }
        None => daemon.table.instance(&key).map(|cell| (None, cell)),
    }
}

/// The cell a connection has open at `path` on `daemon`, if one has, whose VM process isn't gone.
pub(super) fn open_by_connection(daemon: &Daemon, path: &Path) -> Option<Arc<OpenCell>> {
    writer_by_connection(daemon, path).map(|(_, cell)| cell)
}

/// A cell a VM process's opening makes, if there is none ([`open_cell_at`]).
#[derive(Clone, Copy)]
pub(crate) struct New {
    /// Its bytes.
    pub capacity: u64,
    /// What it holds.
    pub kind: Kind,
    /// The tenant whose new cell it is the one cell of (TASK-364): the connection's.
    pub tenant: u64,
    /// Pre-allocated cell ID (for direct `DiskPool` placement without double-taking).
    pub cell: Option<CellId>,
    /// Whether the new cell is a standalone host-local ephemeral cell (doc-25).
    pub ephemeral: bool,
}

/// The cell at `path` on `daemon`, made as `new` says if given and it doesn't exist, keeping it in
/// the daemon's bucket, and its own extents' pages in `arena`, which it holds.
///
/// Its future boxed, made in a frame of its own (board 16360): an opening's future holds a cell's
/// whole take and recovery, and each place awaiting it inline held it in its poll's frame too, in
/// a debug build, `Connection::open_held` at six places, 746 KB in all, past a madsim test thread's
/// stack. Awaited, it costs its callers a pointer.
pub(crate) fn open_cell_at<'a>(
    daemon: &'a Arc<Daemon>,
    path: &'a Path,
    new: Option<New>,
    arena: &Arc<Arena>,
) -> futures::future::BoxFuture<'a, Result<OpenCell, Errno>> {
    let arena = arena.clone();
    Box::pin(opened_at(daemon, path, new, arena, false))
}

/// [`open_cell_at`], for reads that go around the extent cache: an embedded cell's, whose device
/// this process mounts a filesystem on (`crate::embedded`, a FUSE disk file's), its version's
/// prediction fetched into the part cache alone (`Opening::reading_around_cache`, board 16958).
/// Under madsim, which opens no embedded cell, unused.
#[cfg_attr(madsim, allow(dead_code))]
pub(crate) fn open_cell_around_cache_at<'a>(
    daemon: &'a Arc<Daemon>,
    path: &'a Path,
    new: Option<New>,
    arena: &Arc<Arena>,
) -> futures::future::BoxFuture<'a, Result<OpenCell, Errno>> {
    let arena = arena.clone();
    Box::pin(opened_at(daemon, path, new, arena, true))
}

/// [`open_cell_at`]'s opening, unboxed: around the extent cache if `around_cache`.
pub(super) async fn opened_at(
    daemon: &Arc<Daemon>,
    path: &Path,
    new: Option<New>,
    arena: Arc<Arena>,
    around_cache: bool,
) -> Result<OpenCell, Errno> {
    attached(daemon, path, async |keeping| {
        let opening = Opening::keeping_on(
            daemon.host.clone(),
            keeping,
            cladefs_core::ArenaChoice::Tenant(arena),
        );
        let opening = match around_cache {
            true => opening.reading_around_cache(),
            false => opening,
        };
        // A stat that fails is no answer: nothing made over what may be there (board 14795).
        let there = match new {
            Some(_) => host_fs::aio::exists(path)
                .await
                .map_err(|err| cladefs_core::Error::new(err).context("a stat of the cell"))?,
            None => true,
        };
        bucket_cell::buggify::maybe_yield("cells::open_cell_at").await;
        opening_at(path, new.filter(|_| !there), opening).await
    })
    .await
}

/// The cell at `path` opened by `opening`, made as `new` says if given: its future boxed, made in a
/// frame of its own (board 16360), so that [`attached`]'s and its closure's, which await it, hold a
/// pointer rather than a cell's whole opening each, copied into each of their polls' frames in a
/// debug build.
pub(super) fn opening_at(
    path: &Path,
    new: Option<New>,
    opening: Opening,
) -> futures::future::BoxFuture<'_, Result<OpenCell, cladefs_core::Error>> {
    match new {
        Some(New { capacity, kind, tenant, cell, ephemeral }) => {
            // cladefs: a cell named here is one its bucket's allocator just gave
            // ([`new_managed_cell`]): no head of it anywhere (board 16305).
            let of = match cell {
                Some(minted) => CellOf::Minted(minted),
                None => CellOf::New(tenant),
            };
            match ephemeral {
                true => {
                    let of = (of, kind);
                    Box::pin(OpenCell::create_ephemeral_kind_with(path, capacity, of, opening))
                }
                false => Box::pin(OpenCell::create_kind_with(path, capacity, (of, kind), opening)),
            }
        }
        None => Box::pin(OpenCell::open_with(path, opening)),
    }
}

/// Maximum per-cell uploader interval accepted by control APIs (24 hours, hotbed question 534).
pub(super) const MAX_UPLOAD_INTERVAL_MS: u64 = 24 * 60 * 60 * 1000;

/// Validates an optional `upload_interval_ms` from a control RPC at the trust boundary.
pub(crate) fn parse_upload_interval_ms(
    ms: Option<u64>,
) -> Result<Option<std::time::Duration>, Errno> {
    match ms {
        None => Ok(None),
        Some(0) => Err(Errno::EINVAL),
        Some(ms) if ms > MAX_UPLOAD_INTERVAL_MS => Err(Errno::EINVAL),
        Some(ms) => Ok(Some(std::time::Duration::from_millis(ms))),
    }
}

/// Error returned by control-facing cell operations, preserving both the POSIX [`Errno`] and the
/// human-readable reason so the gRPC control API does not drop error text into daemon logs alone
/// (board 14314).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CellError {
    pub(crate) errno: Errno,
    pub(crate) reason: Option<String>,
}

impl From<Errno> for CellError {
    fn from(errno: Errno) -> Self {
        Self { errno, reason: None }
    }
}

impl std::fmt::Display for CellError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.reason {
            Some(reason) => write!(f, "{reason} ({:?})", self.errno),
            None => write!(f, "{:?}", self.errno),
        }
    }
}

/// Like [`attached`], preserving the full error chain in [`CellError`] for control API callers
/// (board 14314).
pub(super) async fn attached_detailed<T>(
    daemon: &Arc<Daemon>,
    path: &Path,
    open: impl AsyncFnOnce(local_cell::upload::Options) -> Result<T, cladefs_core::Error>,
) -> Result<T, CellError> {
    // The daemon's own first, which the cells naming it share (`host_cell::bucket`).
    daemon_bucket_on(daemon)?;
    let mut keeping = keeping_for(daemon, path)?;
    if let Some(interval) = daemon
        .upload_intervals
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&cell_dir_key(path))
        .copied()
    {
        keeping.interval = interval;
    }
    open(keeping).await.map_err(|err| error_of(format_args!("opening {}", path.display()), err))
}

/// The cell at `path`, as `open` opens it with `daemon`'s uploader's options ([`keeping`]),
/// applying any per-cell `upload_interval` configured on `daemon` for `path`.
pub(super) async fn attached<T>(
    daemon: &Arc<Daemon>,
    path: &Path,
    open: impl AsyncFnOnce(local_cell::upload::Options) -> Result<T, cladefs_core::Error>,
) -> Result<T, Errno> {
    attached_detailed(daemon, path, open).await.map_err(|err| err.errno)
}

/// How `daemon`'s cell at `path` keeps itself in its bucket for a brand-new import/staging path.
pub(super) fn keeping_for(
    daemon: &Daemon,
    _path: &Path,
) -> Result<local_cell::upload::Options, Errno> {
    let token = daemon_token_on(daemon)?;
    let (cache, interval) = (part_cache(daemon)?, upload_interval_on(daemon));
    let held = Some(crate::memory::held_parts_on(daemon).clone());
    let peer_wal = daemon.peer_wal_client();
    Ok(local_cell::upload::Options {
        cache,
        held,
        fetching: Some(cladefs_core::bucket::fetching_on(&daemon.host)),
        token,
        interval,
        upload_closed: upload_closed(),
        inline_cleanup: daemon.inline_cleanup(),
        peer_wal,
        ..Default::default()
    })
}

/// Like [`open_here`], preserving detailed [`CellError`] reasons for control API status messages
/// (board 14314, review 487 #3072).
pub(super) async fn open_here_detailed(
    daemon: &Arc<Daemon>,
    path: &Path,
) -> Result<OpenCell, CellError> {
    check_whole(daemon, path).await?;
    attached_detailed(daemon, path, async |keeping| {
        let opening = Opening::keeping_on(
            daemon.host.clone(),
            keeping,
            cladefs_core::ArenaChoice::BypassCache,
        )
        .guest(false);
        OpenCell::open_with(path, opening).await
    })
    .await
}

/// Inspects a closed cell's metadata strictly read-only without taking its bucket head, mutating
/// local disk, fencing an active writer, or constructing an [`OpenCell`] (board 16190,
/// review 724 #4453–#4461). Runs in a daemon-owned task holding `hold` + `cleanup_work` while
/// inheriting caller cancellation so dropping the outer future never releases `hold` prematurely.
pub(super) async fn inspect_closed(
    daemon: &Arc<Daemon>,
    path: &Path,
    hold: Hold,
) -> Result<Option<cladefs_core::InspectedCell>, Errno> {
    let daemon_bg = Arc::clone(daemon);
    let path_bg = path.to_owned();
    let cleanup = daemon.cleanup_work.track();
    let parent = bucket_cell::trace::Parent::current();
    let task = daemon.spawn(parent.around(cladefs_core::caller::inherit(async move {
        let _cleanup = cleanup;
        let _hold = hold;
        attached_detailed(&daemon_bg, &path_bg, async |keeping| {
            let opening = Opening::keeping_on(
                daemon_bg.host.clone(),
                keeping,
                cladefs_core::ArenaChoice::BypassCache,
            )
            .guest(false);
            opening.inspect_for_read(&path_bg).await
        })
        .await
        .map_err(|err| err.errno)
    })));
    // Convert task failure into an error for the caller below.
    task.await.unwrap_or_else(|err| {
        log::error!("cladefsd: inspecting closed cell task: {err}");
        Err(Errno::EIO)
    })
}

/// The cell at `path` as `daemon` opens it to work on it, not a VM.
pub(crate) async fn open_here(daemon: &Arc<Daemon>, path: &Path) -> Result<OpenCell, Errno> {
    open_here_detailed(daemon, path).await.map_err(|err| err.errno)
}

/// Like [`errno_of`], preserving the formatted error reason in [`CellError`] for control API
/// status messages (board 14314).
pub(crate) fn error_of(what: std::fmt::Arguments<'_>, err: cladefs_core::Error) -> CellError {
    let reason = format!("{err:#}");
    let errno = errno_of(what, err);
    CellError { errno, reason: (!reason.is_empty()).then_some(reason) }
}

/// The errno of `err`, which doing `what` failed with: its own; `EBUSY` if it gave up waiting for
/// another process's lock of the cell; or `EIO`, logged.
pub(crate) fn errno_of(what: std::fmt::Arguments<'_>, err: cladefs_core::Error) -> Errno {
    // Another process's lock of the cell, waited for: `EBUSY`, as for a connection's.
    if err.is_busy() {
        log::debug!("cladefsd: {what}: {err:#}");
        return Errno::EBUSY;
    }
    err.errno().unwrap_or_else(|| {
        log::warn!("cladefsd: {what}: {err:#}");
        Errno::EIO
    })
}

/// Makes a cell directory at `path`, which must not exist (`EEXIST`), of `capacity` bytes, of
/// `cell`, kept in the daemon's bucket, which the daemon takes once it opens it (`cladefsctl take`),
/// at an `fsync` level, dropping its Peer WAL if `force_drop_wal` (board 16717); placed at `token`
/// if given ([`place`]).
/// cladefs: made as [`OpenCell::create_placed_on`] makes it, its head taken with `token`, not the
/// daemon's, so that a kept cell placed later than the one on another host that took the cell last
/// takes it over (TASK-266: `ESTALE`, its head taken with the daemon's token before it was
/// placed). Its future boxed, made in a frame of its own, as [`open_cell_at`]'s (board 16360).
pub(crate) fn take_with_wal(
    daemon: &Arc<Daemon>,
    path: PathBuf,
    capacity: u64,
    cell: CellId,
    making: Making,
    fsync: bucket_cell::layout::Fsync,
    force_drop_wal: bool,
) -> futures::future::BoxFuture<'_, Result<CellId, CellError>> {
    Box::pin(made_cell(daemon, path, capacity, cell, making, fsync, force_drop_wal))
}

/// How [`take_with_wal`] makes a cell's directory: placed at a token, of a kind, with its uploader
/// interval.
pub(super) type Making = (Option<u64>, Kind, Option<std::time::Duration>);

/// [`take_with_wal`]'s making, unboxed.
pub(super) async fn made_cell(
    daemon: &Arc<Daemon>,
    path: PathBuf,
    capacity: u64,
    cell: CellId,
    (token, kind, upload_interval): Making,
    fsync: bucket_cell::layout::Fsync,
    force_drop_wal: bool,
) -> Result<CellId, CellError> {
    // Let go of once the work is done.
    let _held = hold(daemon, &path).await?;
    // No caller names a new cell (TASK-364).
    if cell.id == 0 {
        return Err(Errno::EINVAL.into());
    }
    // cladefs: what a making its host died in left, unmade, is no cell: made anew (TASK-196).
    // If an existing unmade directory at `path` holds a DIFFERENT cell with an owned marker, retire
    // that old abandoned cell first; if it holds the SAME cell (attach retry) or is unmarked, clear
    // it locally WITHOUT writing `store.deleted` so a live writer is never tombstoned (review 444
    // #2815).
    {
        let checked = path.clone();
        let host = daemon.host.clone();
        let retire_other = blocking(move || -> Result<bool, Errno> {
            if !unmade_on(&host, &checked)? {
                return Ok(false);
            }
            if local_cell::deleting_host(&checked).map_err(|err| stat_failed(&checked, err))? {
                return Ok(false);
            }
            let owned = local_cell::unmade_ownership_host(&checked)
                .map_err(|err| stat_failed(&checked, err))?
                .is_owned();
            if owned {
                match local_cell::unmade_description_host(&checked) {
                    Ok(local_cell::UnmadeDescription::Whole(existing)) if existing.cell != cell => {
                        return Ok(true);
                    }
                    // One torn names no cell to retire (board 19787).
                    Ok(_) => {}
                    Err(err) => {
                        log::warn!(
                            "cladefsd: reading unmade cell id at {}: {err:#}",
                            checked.display()
                        );
                        return Err(Errno::EIO);
                    }
                }
            }
            local_cell::remove_unmade_local_only_force_on(host.local(), &checked).map_err(
                |err| {
                    log::warn!(
                        "cladefsd: removing local-only unmade cell at {}: {err:#}",
                        checked.display()
                    );
                    Errno::EIO
                },
            )?;
            Ok(false)
        })
        .await?;
        if retire_other {
            remove_unmade_bucket_cell(daemon, &path).await?;
        }
    }
    if exists(&path).await? {
        return Err(Errno::EEXIST.into());
    }
    let made = attached_detailed(daemon, &path, async |keeping| {
        let interval = upload_interval.unwrap_or(keeping.interval);
        let keeping = local_cell::upload::Options { interval, fsync, force_drop_wal, ..keeping };
        let taken = (capacity, CellOf::Taken(cell), token);
        OpenCell::create_placed_on(&daemon.host, &path, taken, kind, keeping).await
    })
    .await?;
    if let Some(interval) = upload_interval {
        daemon
            .upload_intervals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(cell_dir_key(&path), interval);
    }
    Ok(made)
}

/// cladefs: takes an existing bucket-backed `Kind::Disk` cell (`cell != 0`), staging its initial
/// `UNMADE`-marked directory at `staging` and atomically publishing it to `final_path` before
/// opening, then parks the live `OpenCell` in `daemon.table` (`Kept`) so the immediate
/// `FUSE_LOOKUP` (`logical_capacity`) and `FUSE_OPEN` (`open_embedded_image`) reuse it with zero
/// extra R2 round trips (board 16873).
#[cfg(not(madsim))]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn take_disk_cell_open(
    daemon: &Arc<Daemon>,
    hold: &Hold,
    staging: &Path,
    final_path: &Path,
    capacity: u64,
    cell: CellId,
    (token, upload_interval): (Option<u64>, Option<std::time::Duration>),
    fsync: bucket_cell::layout::Fsync,
    force_drop_wal: bool,
    arena: Arc<Arena>,
    shared_arena: Option<Arc<Arena>>,
) -> Result<CellId, CellError> {
    if exists(final_path).await? {
        return Err(Errno::EEXIST.into());
    }
    let open_cell = attached_detailed(daemon, final_path, async |keeping| {
        let interval = upload_interval.unwrap_or(keeping.interval);
        let keeping = local_cell::upload::Options { interval, fsync, force_drop_wal, ..keeping };
        let opening = Opening::keeping_on(
            daemon.host.clone(),
            keeping,
            cladefs_core::ArenaChoice::Tenant(arena),
        );
        OpenCell::create_placed_open_staged_on(
            staging,
            final_path,
            (capacity, CellOf::Taken(cell), token),
            Kind::Disk,
            opening,
        )
        .await
    })
    .await?;
    let made = open_cell.cell();
    if let Some(interval) = upload_interval {
        daemon
            .upload_intervals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(cell_dir_key(final_path), interval);
    }
    let adoptable = AdoptableFor { tenant: made.tenant, shared_arena };
    let held = keep_with(daemon, hold, open_cell, Some(adoptable));
    // Kick off a bounded background warm of newest small segments (<= 64 KiB) and start loading
    // this cell's persistent boot read-evidence prediction while `cladefsctl take` returns and the
    // caller sets up FUSE/loop/mount (board 16874). Holds only a `Weak<OpenCell>` / `HostEvidence`
    // entry, so it never blocks `Kept::try_adopt` or close.
    held.open_cell.spawn_warm_small_segments();
    held.open_cell.start_disk_evidence_prediction();
    release_held(held).await;
    Ok(made)
}

/// Makes the minted cell `minted`, of `kind` and `capacity` bytes, a standalone ephemeral one, at
/// `path` on `daemon`, which must not exist (`EEXIST`), and closes it.
pub(crate) async fn create_minted_ephemeral(
    daemon: &Arc<Daemon>,
    path: &Path,
    capacity: u64,
    minted: CellId,
    kind: Kind,
) -> Result<CellId, CellError> {
    let _held = hold(daemon, path).await?;
    if exists(path).await? {
        return Err(Errno::EEXIST.into());
    }
    attached_detailed(daemon, path, async |keeping| {
        let of = CellOf::Minted(minted);
        OpenCell::create_ephemeral_closed_on(&daemon.host, path, capacity, of, kind, &keeping).await
    })
    .await
}

/// Makes a new managed cell of `tenant`'s, a standalone ephemeral one, on one of `daemon`'s disks
/// ([`create_minted_ephemeral`], [`making_managed_cell`]).
pub(crate) async fn create_managed_ephemeral(
    daemon: &Arc<Daemon>,
    disk: &Arc<crate::disks::ManagedDisk>,
    tenant: u64,
    capacity: u64,
    kind: Kind,
) -> Result<CellId, CellError> {
    let making = async |path: PathBuf, minted| {
        let made = create_minted_ephemeral(daemon, &path, capacity, minted, kind).await?;
        Ok::<_, CellError>((made, path))
    };
    let (made, path) = making_managed_cell(daemon, disk, (tenant, None), making).await?;
    if let Some(pool) = daemon.disk_pool() {
        pool.register_cell(made, path);
    }
    Ok(made)
}

/// Makes a new ephemeral cell of the default tenant's, of `kind` and `capacity` bytes, at `path`, on
/// no managed disk.
#[cfg(test)]
pub(crate) async fn create_ephemeral_at(
    daemon: &Arc<Daemon>,
    path: &Path,
    capacity: u64,
    kind: Kind,
) -> Result<CellId, CellError> {
    let minted = new_cell(daemon, cladefs_core::host_cell::DEFAULT_TENANT).await?;
    create_minted_ephemeral(daemon, path, capacity, minted, kind).await
}

/// Creates the minted cell `minted` in its canonical directory `path` on `daemon` (which must not
/// exist, `EEXIST`), synchronously creating its claimed bucket head before making the local
/// directory live and returning. Its next opening here reuses the cached taking with no take.
pub(crate) async fn create_minted_with_fsync(
    daemon: &Arc<Daemon>,
    path: PathBuf,
    capacity: u64,
    minted: CellId,
    (token, kind, upload_interval): (Option<u64>, Kind, Option<std::time::Duration>),
    fsync: bucket_cell::layout::Fsync,
) -> Result<CellId, CellError> {
    let _held = hold(daemon, &path).await?;
    if exists(&path).await? {
        return Err(Errno::EEXIST.into());
    }
    let (made, closing) = attached_detailed(daemon, &path, async |keeping| {
        let interval = upload_interval.unwrap_or(keeping.interval);
        let keeping = local_cell::upload::Options { interval, fsync, ..keeping };
        let of = CellOf::Minted(minted);
        OpenCell::create_placed_closing_on(
            &daemon.host,
            &path,
            (capacity, of, token),
            kind,
            keeping,
        )
        .await
    })
    .await?;
    if let Some(interval) = upload_interval {
        daemon
            .upload_intervals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(cell_dir_key(&path), interval);
    }
    closing.await;
    Ok(made)
}

/// Makes an `F_DISK` `block_device::BlockDevice` cell at `path` on `daemon`, which must not exist
/// (`EEXIST`), of `capacity` bytes, holding an XFS, ext4, or raw disk image built from `image`
/// (an OCI image layout, a single tar layer, a host directory, or a raw disk image file).
pub(crate) async fn import_disk(
    daemon: &Arc<Daemon>,
    path: PathBuf,
    capacity: u64,
    image: PathBuf,
    reference: Option<String>,
    tenant: u64,
    options: cladefs_fs::import::DiskImportOptions,
) -> Result<(CellId, Option<u64>), CellError> {
    if options.ephemeral && options.make_version {
        return Err(Errno::EINVAL.into());
    }
    let _held = hold(daemon, &path).await?;
    remove_unmade_bucket_cell(daemon, &path).await?;
    if exists(&path).await? {
        return Err(Errno::EEXIST.into());
    }
    blocking(|| {
        fail::fail_point!("cladefsd::import");
        Ok(())
    })
    .await?;
    let keeping = keeping_for(daemon, &path)?;
    cladefs_core::caller::finish_to_end(cladefs_fs::import::import_disk_keeping_on(
        &daemon.host,
        &path,
        (capacity, tenant),
        (image.as_path(), reference.as_deref()),
        options,
        keeping,
    ))
    .await
    .map_err(|err| error_of(format_args!("importing disk {}", image.display()), err))
}

/// Makes a memory cell at `path` on `daemon`, which must not exist (`EEXIST`), holding the
/// snapshot memory file at `file`, optionally making an initial version (board 11222).
pub(crate) async fn import_memory(
    daemon: &Arc<Daemon>,
    path: PathBuf,
    file: PathBuf,
    tenant: u64,
    make_version: bool,
    ephemeral: bool,
) -> Result<(CellId, Option<u64>), CellError> {
    if ephemeral && make_version {
        return Err(Errno::EINVAL.into());
    }
    let _held = hold(daemon, &path).await?;
    remove_unmade_bucket_cell(daemon, &path).await?;
    if exists(&path).await? {
        return Err(Errno::EEXIST.into());
    }
    let keeping = keeping_for(daemon, &path)?;
    cladefs_core::caller::finish_to_end(cladefs_fs::import::import_memory_keeping_on(
        &daemon.host,
        &path,
        &file,
        tenant,
        make_version,
        ephemeral,
        keeping,
    ))
    .await
    .map_err(|err| error_of(format_args!("importing memory {}", file.display()), err))
}

/// Whether something is at `path` on the host's disk: a `stat` that fails, said, is `EIO`, never
/// taken for nothing there (boards 14722, 14795).
pub(crate) async fn exists(path: &Path) -> Result<bool, Errno> {
    host_fs::aio::exists(path).await.map_err(|err| stat_failed(path, err))
}

/// Whether any directory entry exists at `path` (including a dangling symlink), checked via
/// `lstat` (`symlink_metadata`) so broken symlinks at cell paths are not mistaken for absent
/// directories (board 15682, hotbed review 264 #1448).
pub(crate) async fn entry_exists(path: &Path) -> Result<bool, Errno> {
    match host_fs::aio::symlink_metadata(path).await {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(stat_failed(path, err)),
    }
}

/// The errno of a `stat` of `path` that failed with `err`, said: `EIO`, the host's disk's.
pub(crate) fn stat_failed(path: &Path, err: std::io::Error) -> Errno {
    log::warn!("cladefsd: a stat of {}: {err}", path.display());
    Errno::EIO
}

/// Whether `path` is a directory a cell's making, or a fork's, left unmade on `host`: an error
/// reading it is `EIO`, neither (board 14795).
pub(crate) fn unmade_on(host: &cladefs_core::Host, path: &Path) -> Result<bool, Errno> {
    cladefs_core::host_cell::unmade_on(host, path).map_err(|err| stat_failed(path, err))
}

/// Removes `path` on `host` only when it is explicitly marked as an unfinished creation
/// (`unmade` marker file or `left_unmade`, never `store.deleted` or an empty unmarked directory
/// left by a failed final `rmdir` during `DropCell`, review 339 #2022/#2023). Callers must hold
/// `hold_cell_alone(daemon, path)` to serialize against concurrent deletion. Always removes
/// locally without writing `store.deleted` so explicit-ID attach retries never tombstone a live
/// bucket writer (review 439 #2795, review 444 #2815).
pub(crate) fn removed_if_unmade_marked_on(
    host: &cladefs_core::Host,
    path: &Path,
) -> Result<(), Errno> {
    if !local_cell::unmade_marked_host_on(host.local(), path)
        .map_err(|err| stat_failed(path, err))?
    {
        return Ok(());
    }
    local_cell::remove_unmade_local_only_force_on(host.local(), path).map_err(|err| {
        log::warn!("cladefsd: removing {}, a cell unmade: {err:#}", path.display());
        Errno::EIO
    })
}
