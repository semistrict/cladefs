// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Creating, importing and opening cells.

use super::*;

/// A new cell of `tenant`'s, its ID given by `daemon`'s bucket: `EIO` if the bucket fails, which
/// a VM process's errno can't say, so logged.
pub(crate) async fn new_cell(daemon: &Arc<Daemon>, tenant: u64) -> Result<CellId, Errno> {
    let bucket = daemon_bucket_on(daemon)?;
    cladefs_core::host_cell::new_cell(&*bucket, tenant).await.map_err(|err| {
        log::error!("cladefsd: allocating a new cell of tenant {tenant}: {err:#}");
        Errno::EIO
    })
}

/// cladefs: makes `cell` in a directory of its own on `disk`, as `make` does at the path it is
/// given, and cleans up what a making that failed left there. For a caller-named cell; new cells
/// whose ID nobody was told yet go through [`making_managed_cell`].
pub(crate) async fn make_in_new_dir<T, E: From<Errno>>(
    daemon: &Arc<Daemon>,
    disk: &crate::disks::ManagedDisk,
    cell: CellId,
    make: impl AsyncFnOnce(PathBuf) -> Result<T, E>,
) -> Result<T, E> {
    let pool = daemon.disk_pool().ok_or(Errno::ENOTSUP)?;
    let path = pool.new_dir(disk, cell, crate::disks::CopyState::Cell).await?;
    let made = make(path.clone()).await;
    if made.is_err() {
        clean_failed(daemon, cell, &path).await;
    }
    made
}

/// cladefs: cleans up what a making of `cell` at `path` that failed left there, if anything: best
/// effort, its failure said, the caller failing with its own error. What stays opens as no cell,
/// and is cleaned up by a later sweep (board 19734, [`crate::copies::sweep_all`]).
pub(crate) async fn clean_failed(daemon: &Arc<Daemon>, cell: CellId, path: &Path) {
    let cleaned = async {
        let _hold = hold_cell_alone(daemon, path).await?;
        clean_unmade(daemon, cell, path).await
    };
    if let Err(err) = cleaned.await {
        log::warn!("cladefsd: cleaning up {}, unmade, for later: {err}", path.display());
        if let Some(pool) = daemon.disk_pool() {
            pool.leave(cell, path, crate::disks::Leftover::Making);
        }
    }
}

/// cladefs: removes the directory at `path`, held, if a making of `cell` left it unmade, first retiring
/// the head it made ([`remove_unmade_bucket_cell`]): kept, with its error, if the bucket fails, as
/// it is the only record of that head (review 444 #2816). A cell that is whole stays.
pub(crate) async fn clean_unmade(
    daemon: &Arc<Daemon>,
    cell: CellId,
    path: &Path,
) -> Result<(), Errno> {
    cladefs_core::caller::finish_to_end(remove_unmade_bucket_cell(daemon, path)).await?;
    if !entry_exists(path).await? {
        remove_upload_interval(daemon, path);
        if let Some(pool) = daemon.disk_pool() {
            pool.forget(cell, path);
        }
    }
    Ok(())
}

/// cladefs: the directory of `cell`, a cell kept on one of `daemon`'s disks (`ENOENT` if none).
pub(crate) async fn managed_cell_dir(daemon: &Arc<Daemon>, cell: CellId) -> Result<PathBuf, Errno> {
    find_managed_cell(daemon, cell).await?.ok_or(Errno::ENOENT)
}

/// cladefs: the directory on `daemon`'s disks that is `cell`, none if the cell isn't here: its
/// head is asked if a hand-over closed or brought one of its directories. Keeps absence distinct
/// from a failed lookup, for callers with another source of cell state.
pub(crate) async fn find_managed_cell(
    daemon: &Arc<Daemon>,
    cell: CellId,
) -> Result<Option<PathBuf>, Errno> {
    match daemon.disk_pool().ok_or(Errno::ENOTSUP)?.find(cell).await? {
        crate::disks::Found::Cell(path) => Ok(Some(path)),
        crate::disks::Found::AskHead => crate::copies::settle(daemon, cell).await,
        crate::disks::Found::Nowhere => Ok(None),
    }
}

#[cfg(madsim)]
impl Daemon {
    /// The view that the simulated guest writing `cell` has of it, for exercising the memory
    /// backend's listing paths on the same extents its wire requests write. Drop before closing the
    /// guest.
    pub async fn simulated_open_cell(
        self: &Arc<Self>,
        cell: CellId,
    ) -> Result<Arc<OpenCell>, Errno> {
        let path = managed_cell_dir(self, cell).await?;
        let writer = self.table.writer(&cell_dir_key(&path)).filter(|writer| !writer.going());
        writer.and_then(|writer| writer.cell().cloned()).ok_or(Errno::ENOENT)
    }
}

/// A cell a VM process's opening makes, if there is none ([`open_cell_at`]).
#[derive(Clone, Copy)]
pub(crate) struct New {
    /// Its bytes.
    pub capacity: u64,
    /// What it holds.
    pub kind: Kind,
    /// The new cell it is (TASK-364): one of the connection's tenant's, or one whose ID was
    /// allocated before, for the directory it is made in ([`making_managed_cell`]).
    pub of: CellOf,
    /// Whether the new cell is a standalone host-local ephemeral cell (doc-25).
    pub ephemeral: bool,
}

/// The cell at `path` on `daemon` for its writer, which holds it by `hold`: in memory as it is, or
/// brought there ([`in_memory`]), made as `new` says if given and it doesn't exist; its own extents'
/// pages in `arena`, which it holds.
///
/// Its future boxed, made in a frame of its own (board 16360): an opening's future holds a cell's
/// whole take and recovery, and each place awaiting it inline held it in its poll's frame too, in
/// a debug build, `Connection::open_held` at six places, 746 KB in all, past a madsim test thread's
/// stack. Awaited, it costs its callers a pointer.
pub(crate) fn open_cell_at<'a>(
    daemon: &'a Arc<Daemon>,
    path: &'a Path,
    hold: &'a Arc<Hold>,
    new: Option<New>,
    arena: &Arc<Arena>,
) -> futures::future::BoxFuture<'a, Result<Arc<OpenCell>, Errno>> {
    Box::pin(opened_at(daemon, path, hold, new, (arena.clone(), false)))
}

/// [`open_cell_at`], for reads that go around the extent cache: an embedded cell's, whose device
/// this process mounts a filesystem on (`crate::embedded`, a FUSE disk file's), its version's
/// prediction fetched into the part cache alone (`Opening::reading_around_cache`, board 16958).
/// Under madsim, which opens no embedded cell, unused.
#[cfg_attr(madsim, allow(dead_code, reason = "used only outside madsim builds"))]
pub(crate) fn open_cell_around_cache_at<'a>(
    daemon: &'a Arc<Daemon>,
    path: &'a Path,
    hold: &'a Arc<Hold>,
    new: Option<New>,
    arena: &Arc<Arena>,
) -> futures::future::BoxFuture<'a, Result<Arc<OpenCell>, Errno>> {
    Box::pin(opened_at(daemon, path, hold, new, (arena.clone(), true)))
}

/// [`open_cell_at`]'s opening, unboxed: around the extent cache if `around_cache`.
async fn opened_at(
    daemon: &Arc<Daemon>,
    path: &Path,
    hold: &Arc<Hold>,
    new: Option<New>,
    (arena, around_cache): (Arc<Arena>, bool),
) -> Result<Arc<OpenCell>, Errno> {
    // A stat that fails is no answer: nothing made over what may be there (board 14795).
    let there = new.is_none() || exists(path).await?;
    bucket_cell::buggify::maybe_yield("cells::open_cell_at").await;
    if there {
        // For a guest, whose writes a hand-over still under way must not leave behind.
        crate::copies::reclaim(daemon, path, hold).await?;
    }
    let new = new.filter(|_| !there);
    let bring = move |opening: Opening, path: PathBuf| async move {
        match new {
            Some(New { capacity, kind, of, ephemeral: true }) => {
                opening.create_ephemeral_live(&path, capacity, of, kind).await
            }
            Some(New { capacity, kind, of, ephemeral: false }) => {
                opening.create_live(&path, capacity, of, kind).await
            }
            None => opening.open_live(&path).await,
        }
    };
    let live = in_memory(daemon, hold, path, bring).await;
    let live = live.map_err(|err| err.errno)?;
    live.expect_no_vm();
    let tenants = cladefs_core::ArenaChoice::Tenant(arena);
    let opening = Opening::keeping_on(daemon.host.clone(), keeping_for(daemon)?, tenants);
    let opening = match around_cache {
        true => opening.reading_around_cache(),
        false => opening,
    };
    view(&opening, &live, hold).await.map_err(|err| err.errno)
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
    /// True when the cause is `bucket_cell::Error::WalRestarted` (permanent backup peer
    /// incarnation restart that waiting/retrying cannot resolve).
    pub(crate) wal_restarted: bool,
}

impl From<Errno> for CellError {
    fn from(errno: Errno) -> Self {
        Self { errno, reason: None, wal_restarted: false }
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

/// How `daemon` keeps the cell at `path` in its bucket ([`keeping_for`]), at the per-cell upload
/// interval configured for it, if one is.
pub(super) fn options_for(
    daemon: &Arc<Daemon>,
    path: &Path,
) -> Result<local_cell::upload::Options, Errno> {
    // The daemon's own first, which the cells naming it share (`host_cell::bucket`).
    daemon_bucket_on(daemon)?;
    let mut keeping = keeping_for(daemon)?;
    let intervals =
        daemon.upload_intervals.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(&interval) = intervals.get(&cell_dir_key(path)) {
        keeping.interval = interval;
    }
    Ok(keeping)
}

/// How `daemon` keeps its cells in their buckets.
pub(super) fn keeping_for(daemon: &Daemon) -> Result<local_cell::upload::Options, Errno> {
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

/// Inspects a closed cell's metadata strictly read-only without taking its bucket head, mutating
/// local disk, fencing an active writer, or bringing it into memory (board 16190, review 724
/// #4453–#4461): none if its take needs recovery. In a task of the daemon's, which has the cell held
/// until it is done, whoever gave up on it.
pub(super) async fn inspect_closed(
    daemon: &Arc<Daemon>,
    path: &Path,
    hold: Arc<Hold>,
) -> Result<Option<cladefs_core::InspectedCell>, Errno> {
    let (opening, path) = (here(daemon, options_for(daemon, path)?), path.to_owned());
    let inspecting = async move {
        let _hold = hold;
        let inspected = opening.inspect_for_read(&path).await;
        inspected.map_err(|err| errno_of(format_args!("opening {}", path.display()), err))
    };
    finished(daemon, "inspecting a closed cell", inspecting).await.map_err(|err| err.errno)?
}

/// How `daemon` opens a cell to work on it itself, for no VM.
pub(super) fn here(daemon: &Daemon, keeping: local_cell::upload::Options) -> Opening {
    let around_cache = cladefs_core::ArenaChoice::BypassCache;
    Opening::keeping_on(daemon.host.clone(), keeping, around_cache).guest(false)
}

/// Like [`errno_of`], preserving the formatted error reason in [`CellError`] for control API
/// status messages (board 14314).
pub(crate) fn error_of(what: std::fmt::Arguments<'_>, err: cladefs_core::Error) -> CellError {
    let reason = format!("{err:#}");
    let wal_restarted = err.is_wal_restarted();
    let errno = errno_of(what, err);
    CellError { errno, reason: (!reason.is_empty()).then_some(reason), wal_restarted }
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

/// Makes an empty cell at `path`, which must not exist (`EEXIST`), of `capacity` bytes, and
/// returns its cell, the one `of` says: a new one, or one the daemon's bucket has, which the daemon
/// takes once it opens it (`cladefsctl take`); placed at `token` if given ([`place`]).
/// cladefs: made as [`Opening::create_placed_live`] makes it, its head taken with `token`, not the
/// daemon's, so that a kept cell placed later than the one on another host that took the cell last
/// takes it over (TASK-266: `ESTALE`, its head taken with the daemon's token before it was
/// placed). Its future boxed, made in a frame of its own, as [`open_cell_at`]'s (board 16360).
#[cfg(all(test, not(madsim)))]
pub(crate) fn create(
    daemon: &Arc<Daemon>,
    path: PathBuf,
    capacity: u64,
    of: CellOf,
    making: Making,
) -> futures::future::BoxFuture<'_, Result<CellId, CellError>> {
    create_with_wal(daemon, path, capacity, of, making, bucket_cell::layout::Fsync::Ordered, false)
}

/// Like [`create`], forwarding an explicit `fsync` level and `force_drop_wal` override (board
/// 16717).
pub(crate) fn create_with_wal(
    daemon: &Arc<Daemon>,
    path: PathBuf,
    capacity: u64,
    of: CellOf,
    making: Making,
    fsync: bucket_cell::layout::Fsync,
    force_drop_wal: bool,
) -> futures::future::BoxFuture<'_, Result<CellId, CellError>> {
    Box::pin(async move {
        // Let go of once the work is done.
        let hold = Arc::new(hold(daemon, &path).await?);
        // cladefs: what a making its host died in left, unmade, is no cell: made anew (TASK-196), the
        // child it published retired first (review 425 #2631); but nothing is retired for a cell the
        // bucket has already, whose writer may be live (review 444 #2815).
        if !matches!(of, CellOf::Taken(_)) {
            remove_unmade_bucket_cell(daemon, &path).await?;
        }
        made_cell(daemon, &hold, &path, (capacity, of), making, (fsync, force_drop_wal)).await
    })
}

/// How [`create`] makes a cell: placed at a token, of a kind, with its uploader interval,
/// ephemeral or not.
pub(super) type Making = (Option<u64>, Kind, Option<std::time::Duration>, bool);

/// Makes the cell `of` says at `path`, which `hold` holds and must not exist (`EEXIST`), of
/// `capacity` bytes: in memory, as made, for its VM to find it so (board 16873).
async fn made_cell(
    daemon: &Arc<Daemon>,
    hold: &Arc<Hold>,
    path: &Path,
    (capacity, of): (u64, CellOf),
    (token, kind, upload_interval, ephemeral): Making,
    (fsync, force_drop_wal): (bucket_cell::layout::Fsync, bool),
) -> Result<CellId, CellError> {
    if exists(path).await? {
        return Err(Errno::EEXIST.into());
    }
    if ephemeral && (token.is_some() || upload_interval.is_some()) {
        return Err(Errno::EINVAL.into());
    }
    let bring = move |mut opening: Opening, path: PathBuf| async move {
        if ephemeral {
            return opening.create_ephemeral_live(&path, capacity, of, kind).await;
        }
        // cladefs: any per-cell uploader interval override (hotbed question 534).
        opening.keeping.interval = upload_interval.unwrap_or(opening.keeping.interval);
        opening.keeping.fsync = fsync;
        opening.keeping.force_drop_wal = force_drop_wal;
        opening.create_placed_live(&path, (capacity, of, token), Some(kind)).await
    };
    let live = in_memory(daemon, hold, path, bring).await?;
    live.expect_its_vm();
    if let Some(interval) = upload_interval {
        let mut intervals =
            daemon.upload_intervals.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        intervals.insert(cell_dir_key(path), interval);
    }
    if kind == Kind::Disk && matches!(of, CellOf::Taken(_)) {
        // A bounded warm of the newest small segments (<= 64 KiB), and this cell's persistent boot
        // read-evidence prediction, while its taker sets up what reads it (board 16874).
        match view(&here(daemon, keeping_for(daemon)?), &live, hold).await {
            Ok(taken) => {
                taken.spawn_warm_small_segments();
                taken.start_disk_evidence_prediction();
                release(taken).await;
            }
            Err(err) => log::warn!("cladefsd: warming {}, taken: {err}", path.display()),
        }
    }
    Ok(live.cell())
}

/// Makes the minted cell `minted`, of `kind` and `capacity` bytes, a standalone ephemeral one, at
/// `path` on `daemon`, which must not exist (`EEXIST`).
pub(crate) async fn create_minted_ephemeral(
    daemon: &Arc<Daemon>,
    path: &Path,
    capacity: u64,
    minted: CellId,
    kind: Kind,
) -> Result<CellId, CellError> {
    let hold = Arc::new(hold(daemon, path).await?);
    let (of, making) = ((capacity, CellOf::Minted(minted)), (None, kind, None, true));
    let ordered = bucket_cell::layout::Fsync::Ordered;
    made_cell(daemon, &hold, path, of, making, (ordered, false)).await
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
        create_minted_ephemeral(daemon, &path, capacity, minted, kind).await
    };
    making_managed_cell(daemon, disk, (tenant, None), making).await
}

/// Creates the minted cell `minted` in its directory `path` on `daemon` (which must not
/// exist, `EEXIST`), synchronously creating its claimed bucket head before making the local
/// directory live and returning.
pub(crate) async fn create_minted_with_fsync(
    daemon: &Arc<Daemon>,
    path: PathBuf,
    capacity: u64,
    minted: CellId,
    (token, kind, upload_interval): (Option<u64>, Kind, Option<std::time::Duration>),
    fsync: bucket_cell::layout::Fsync,
) -> Result<CellId, CellError> {
    let hold = Arc::new(hold(daemon, &path).await?);
    let (of, making) = ((capacity, CellOf::Minted(minted)), (token, kind, upload_interval, false));
    made_cell(daemon, &hold, &path, of, making, (fsync, false)).await
}

/// Makes an `F_DISK` `block_device::BlockDevice` cell at `path` on `daemon`, which must not exist
/// (`EEXIST`), of `capacity` bytes, holding an ext4 or raw disk image built from `image`
/// (an OCI image layout, a single tar layer, a host directory, or a raw disk image file).
pub(crate) async fn import_disk(
    daemon: &Arc<Daemon>,
    path: PathBuf,
    capacity: u64,
    image: PathBuf,
    reference: Option<String>,
    of: CellOf,
    options: cladefs_fs::import::DiskImportOptions,
) -> Result<(CellId, Option<u64>), CellError> {
    if options.ephemeral && options.make_version {
        return Err(Errno::EINVAL.into());
    }
    let hold = hold_to_import(daemon, &path).await?;
    blocking(|| {
        fail::fail_point!("cladefsd::import");
        Ok(())
    })
    .await?;
    let importing = move |opening: Opening, path: PathBuf| async move {
        let (size, from) = ((capacity, of), (image.as_path(), reference.as_deref()));
        let Opening { host, keeping, .. } = opening;
        cladefs_fs::import::import_disk_live(&host, &path, size, from, options, keeping).await
    };
    imported(daemon, &hold, &path, options.make_version, importing).await
}

/// Holds the cell to be imported to `path`, which must not exist (`EEXIST`) but for what a making cut
/// short left there, which goes.
async fn hold_to_import(daemon: &Arc<Daemon>, path: &Path) -> Result<Arc<Hold>, Errno> {
    let hold = hold(daemon, path).await?;
    remove_unmade_bucket_cell(daemon, path).await?;
    match exists(path).await? {
        true => Err(Errno::EEXIST),
        false => Ok(Arc::new(hold)),
    }
}

/// The cell that `importing` makes at `path`, which `hold` holds, in memory for its VM, once all of
/// it is uploaded, with an initial version if `make_version`: its ID and the version's.
async fn imported<F>(
    daemon: &Arc<Daemon>,
    hold: &Arc<Hold>,
    path: &Path,
    make_version: bool,
    importing: impl FnOnce(Opening, PathBuf) -> F + Send + 'static,
) -> Result<(CellId, Option<u64>), CellError>
where
    F: Future<Output = Result<Arc<LiveCell>, cladefs_core::Error>> + Send + 'static,
{
    let to_end = |opening: Opening, path: PathBuf| {
        cladefs_core::caller::finish_to_end(importing(opening, path))
    };
    let live = in_memory(daemon, hold, path, to_end).await?;
    live.expect_its_vm();
    let failed = |err| error_of(format_args!("importing {}", path.display()), err);
    let version = match make_version {
        true => Some(live.make_version(None).await.map_err(failed)?),
        false => None,
    };
    if !live.is_ephemeral() {
        let uploaded = cladefs_core::caller::until_gone(uploaded(&live)).await;
        uploaded.ok_or(Errno::ECONNABORTED)??;
    }
    Ok((live.cell(), version))
}

/// Makes a memory cell at `path` on `daemon`, which must not exist (`EEXIST`), holding the
/// snapshot memory file at `file`, optionally making an initial version (board 11222).
pub(crate) async fn import_memory(
    daemon: &Arc<Daemon>,
    path: PathBuf,
    file: PathBuf,
    of: CellOf,
    make_version: bool,
    ephemeral: bool,
) -> Result<(CellId, Option<u64>), CellError> {
    if ephemeral && make_version {
        return Err(Errno::EINVAL.into());
    }
    let hold = hold_to_import(daemon, &path).await?;
    let importing = move |opening: Opening, path: PathBuf| async move {
        let Opening { host, keeping, .. } = opening;
        cladefs_fs::import::import_memory_live(&host, &path, &file, of, ephemeral, keeping).await
    };
    imported(daemon, &hold, &path, make_version, importing).await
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
