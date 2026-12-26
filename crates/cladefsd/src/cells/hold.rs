// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Writer holds, exclusive operations and kept cells.

use super::*;

/// A registry's proof that it reserved a cell path for deletion.
pub(crate) trait DeleteReservation {
    /// Remove only the deletion marker, leaving any successor in place.
    fn release_delete(&self, daemon: &Daemon, path: &Path);
}

/// Owns one registry's reservation across awaits and transfers to blocking work.
/// The registry type selects the cleanup without keeping its mutex locked.
pub(crate) struct PathSlot<R: DeleteReservation> {
    daemon: Arc<Daemon>,
    path: PathBuf,
    reservation: R,
}

impl<R: DeleteReservation> PathSlot<R> {
    /// Call under the registry lock immediately after inserting its deletion marker.
    pub(crate) fn new(daemon: &Arc<Daemon>, path: &Path, reservation: R) -> Self {
        Self { daemon: Arc::clone(daemon), path: path.to_owned(), reservation }
    }
}

impl<R: DeleteReservation> Drop for PathSlot<R> {
    fn drop(&mut self) {
        self.reservation.release_delete(&self.daemon, &self.path);
    }
}

/// Holds the cell at `path` for `daemon`, which no connection opens meanwhile.
pub(crate) async fn hold(daemon: &Arc<Daemon>, path: &Path) -> Result<Hold, Errno> {
    hold_within(daemon, path, CLOSING_WAIT).await
}

/// cladefs: holds the cell at `path` for `daemon`, as [`hold`] does, waiting at most `wait`.
pub(super) async fn hold_within(
    daemon: &Arc<Daemon>,
    path: &Path,
    wait: std::time::Duration,
) -> Result<Hold, Errno> {
    let hold = daemon.table.hold_async(&cell_dir_key(path), wait).await?;
    close_kept_for_caller(daemon, hold).await
}

/// cladefs: holds the cell at `path` for `daemon`, as [`hold`] does, but for the cell kept open
/// of it, which it leaves open: for another fork or open.
pub(crate) async fn hold_to_fork(daemon: &Daemon, path: &Path) -> Result<Hold, Errno> {
    hold_to_fork_within(daemon, path, CLOSING_WAIT).await
}

/// cladefs: holds the cell at `path` for `daemon` for at most `wait`, leaving any cell kept open
/// of it open (TASK-549, board 2494).
pub(super) async fn hold_to_fork_within(
    daemon: &Daemon,
    path: &Path,
    wait: std::time::Duration,
) -> Result<Hold, Errno> {
    daemon.table.hold_async(&cell_dir_key(path), wait).await
}

/// cladefs: holds the cell at `path` on `daemon`, which nothing has open (`EBUSY` otherwise), and
/// waits for any in-flight async close/write-back to release its directory claim before scanning
/// files on disk (TASK-698.4, board 11530).
pub(crate) async fn hold_cell_alone(daemon: &Arc<Daemon>, path: &Path) -> Result<AloneHold, Errno> {
    hold_cell_alone_within(daemon, path, CLOSE_WAIT).await
}

/// A background sweep or a paused memory swap has no caller to cancel a
/// blocked table claim. Give those operations their own waiting budget.
pub(crate) async fn hold_cell_alone_within(
    daemon: &Arc<Daemon>,
    path: &Path,
    wait: std::time::Duration,
) -> Result<AloneHold, Errno> {
    let hold = hold_alone_within(daemon, path, wait).await?;
    unclaimed(daemon, path).await?;
    Ok(hold)
}

/// cladefs: returns once nothing of `daemon`'s process has the directory at `path` claimed, waiting
/// for a close in flight (`EBUSY` if it lasts, `ECONNABORTED` if the caller goes).
pub(super) async fn unclaimed(daemon: &Daemon, path: &Path) -> Result<(), Errno> {
    cladefs_core::caller::until_gone(local_cell::unclaimed_on(daemon.host.local(), path))
        .await
        .ok_or(Errno::ECONNABORTED)?
        .map_err(|err| match err.kind() {
            std::io::ErrorKind::WouldBlock => Errno::EBUSY,
            _ => {
                log::warn!("cladefsd: waiting for {} to close: {err}", path.display());
                Errno::EIO
            }
        })
}

/// cladefs: holds the cell at `path` as [`hold_cell_alone`] does, to take what its directory holds
/// for the cell: refused (`EIO`) unless that is all of it ([`check_whole`]).
pub(crate) async fn hold_whole_cell(daemon: &Arc<Daemon>, path: &Path) -> Result<AloneHold, Errno> {
    let hold = hold_cell_alone(daemon, path).await?;
    check_whole(daemon, path).await.map_err(|err| {
        log::error!("cladefsd: {}: {err}", path.display());
        err.errno
    })?;
    Ok(hold)
}

/// cladefs: fails (`EIO`, saying what is lost) if the cell in the directory at `path` closed without
/// commits it had answered for ([`local_cell::Host::lost_commits`], board 19668): what the directory
/// holds is an older state of it, which nothing is to copy, move or work on as if it were the
/// cell's. Only a VM opening the cell goes on from it, as from a crash of its host. Asked once a
/// close in flight has ended, which may yet lose some.
pub(crate) async fn check_whole(daemon: &Daemon, path: &Path) -> Result<(), CellError> {
    unclaimed(daemon, path).await?;
    match host_fs::blocking_async(|| daemon.host.local().lost_commits(path)).await {
        None => Ok(()),
        Some(lost) => Err(CellError { errno: Errno::EIO, reason: Some(lost.to_string()) }),
    }
}

/// Holds `path` exclusively for a control operation (`DeleteCell`, `DropCell`, `PlaceCell`,
/// `MakePublic`), waiting up to `wait` for a going connection's close or another daemon operation
/// to finish (and for any lingering `Open::Closing` directory claim to release) while still
/// failing `EBUSY` immediately when a live non-going writer holds the cell and aborting promptly
/// on caller disconnect via `until_gone` (board 16427).
pub(super) async fn hold_alone_within(
    daemon: &Arc<Daemon>,
    path: &Path,
    wait: std::time::Duration,
) -> Result<AloneHold, Errno> {
    let hold = hold_within(daemon, path, wait).await?;
    hold.alone(wait).await
}

/// Runs `work`, which blocks, on one of the runtime's blocking threads, and returns what it
/// returns.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Errno> + Send + 'static,
) -> Result<T, Errno> {
    // Its work unfinished, the runtime gone: said, and failed.
    crate::run::off_the_runtime(work).await.unwrap_or_else(|err| {
        log::error!("cladefsd: a cell's blocking work: {err}");
        Err(Errno::EIO)
    })
}

/// A cell the daemon works on, and what it lets go of once the cell is closed, if anything,
/// dropped in that order (TASK-79.34): the daemon's hold of its path is let go only once the
/// cell, one the daemon opened, is closed, whoever drops it last, a call or a blocking thread
/// whose work a cancelled call left going.
pub(crate) struct HeldCell {
    pub(super) open_cell: Arc<OpenCell>,
    pub(super) _then: Option<Then>,
}

/// What a cell the daemon works on lets go of once it is closed ([`HeldCell`]).
pub(super) enum Then {
    /// The daemon's hold of its path.
    LetGo { _hold: Hold },
    /// cladefs: what says a cell kept open is closed, to what closes it ([`Kept`]).
    #[cfg(not(madsim))]
    SayClosed { _closing: futures::channel::oneshot::Sender<std::convert::Infallible> },
}

impl Borrow<OpenCell> for HeldCell {
    fn borrow(&self) -> &OpenCell {
        &self.open_cell
    }
}

/// A cell the daemon works on ([`HeldCell`]): one it opened, or one open for connections, which
/// it lets go of in a task of its own ([`release_held`]), so that a call cancelled as it lets it go
/// leaves it to close all the same.
pub(super) struct Here {
    pub(super) daemon: Arc<Daemon>,
    pub(super) held: Option<Arc<HeldCell>>,
}

impl Here {
    /// The cell at `path`, opened on a blocking thread ([`open_here`]), which `hold` holds.
    ///
    /// Runs `open_here` in a daemon-owned task holding `hold` (while preserving the caller's
    /// cancellation scope via [`cladefs_core::caller::inherit`] and parent trace via
    /// [`bucket_cell::trace::Parent`]) so dropping this future mid-open never releases `hold`
    /// while `open_here` still claims the directory on a blocking thread, and closes any
    /// `OpenCell` asynchronously if the open completes after drop (board 15620, review 404 #2470).
    /// Like [`Here::open`], preserving the detailed [`CellError`] reason when opening fails
    /// (board 14314, review 487 #3072).
    pub(super) async fn open_detailed(
        daemon: &Arc<Daemon>,
        path: &Path,
        hold: Hold,
    ) -> Result<Self, CellError> {
        let daemon_bg = Arc::clone(daemon);
        let path_bg = path.to_owned();
        let cleanup = daemon.cleanup_work.track();
        let parent = bucket_cell::trace::Parent::current();
        let opened = daemon.spawn(parent.around(cladefs_core::caller::inherit(async move {
            let _cleanup = cleanup;
            match open_here_detailed(&daemon_bg, &path_bg).await {
                Ok(open_cell) => Ok(Arc::new(HeldCell::new(Arc::new(open_cell), Some(hold)))),
                Err(err) => {
                    drop(hold);
                    Err(err)
                }
            }
        })));
        struct CloseIfDropped {
            daemon: Arc<Daemon>,
            task: Option<tokio::task::JoinHandle<Result<Arc<HeldCell>, CellError>>>,
        }
        impl Drop for CloseIfDropped {
            fn drop(&mut self) {
                if let Some(task) = self.task.take() {
                    let cleanup = self.daemon.cleanup_work.track();
                    drop(self.daemon.spawn(async move {
                        let _cleanup = cleanup;
                        if let Ok(Ok(held)) = task.await {
                            release_held(held).await;
                        }
                    }));
                }
            }
        }
        let mut guard = CloseIfDropped { daemon: Arc::clone(daemon), task: Some(opened) };
        // Convert task failure into an error for the caller below.
        let res = guard.task.as_mut().expect("open task present").await.unwrap_or_else(|err| {
            log::error!("cladefsd: opening cell task: {err}");
            Err(CellError { errno: Errno::EIO, reason: Some(err.to_string()) })
        });
        guard.task = None;
        Ok(Self { daemon: Arc::clone(daemon), held: Some(res?) })
    }

    pub(super) async fn open(daemon: &Arc<Daemon>, path: &Path, hold: Hold) -> Result<Self, Errno> {
        Self::open_detailed(daemon, path, hold).await.map_err(|err| err.errno)
    }

    /// `open_cell`, which `hold` holds, if anything does: one open for connections, or opened here.
    pub(super) fn of(daemon: &Arc<Daemon>, open_cell: Arc<OpenCell>, hold: Option<Hold>) -> Self {
        Self { daemon: Arc::clone(daemon), held: Some(Arc::new(HeldCell::new(open_cell, hold))) }
    }

    pub(super) fn held(&self) -> &Arc<HeldCell> {
        self.held.as_ref().expect("an open cell")
    }
}

impl HeldCell {
    /// `open_cell`, which `hold` holds, if anything does.
    pub(super) fn new(open_cell: Arc<OpenCell>, hold: Option<Hold>) -> Self {
        Self { open_cell, _then: hold.map(|_hold| Then::LetGo { _hold }) }
    }

    /// cladefs: lets it go: its cell, closed if this was its last reference ([`release_checked`]),
    /// failing as its close does, and then what it lets go of once that is closed, in the order its
    /// drop would (TASK-79.34), holding no thread (doc-24).
    pub(super) async fn close(self) -> Result<(), Errno> {
        let HeldCell { open_cell, _then } = self;
        let closed = release_checked(open_cell).await;
        drop(_then);
        closed
    }
}

/// cladefs: lets `held` go, and closes it ([`HeldCell::close`]) if this was its last reference: as
/// every holder of one lets it go, so that whichever is last closes it, awaited.
pub(super) async fn release_held(held: Arc<HeldCell>) {
    if let Some(held) = Arc::into_inner(held) {
        // Logged by the close itself, with nobody here to tell.
        let _ = held.close().await;
    }
}

/// cladefs: a cell's close, in a task of its own on its daemon's runtime, which goes on whether or
/// not anything awaits it.
pub(super) struct Closing(
    Option<(
        tokio::task::JoinHandle<Result<(), Errno>>,
        futures::future::BoxFuture<'static, Errno>,
    )>,
);

impl Closing {
    /// Closes `cell`, marked closing at once, so that concurrent openers wait instead of failing
    /// with `EBUSY` before the task starts (board 11340); then drops `then`.
    fn begin(daemon: &Daemon, cell: OpenCell, then: impl Send + 'static) -> Self {
        cell.mark_closing();
        let stuck = Box::pin(cell.close_stuck());
        let cleanup = daemon.cleanup_work.track();
        let task = daemon.spawn(async move {
            let _cleanup = cleanup;
            let closed = cell.close().await;
            drop(then);
            closed
        });
        Self(Some((task, stuck)))
    }

    /// Returns once the cell is closed, failing as its close does, or with `EIO` if that panicked
    /// (board 14867, hotbed review 267 #1468); or, with why, once its last commits can't be made
    /// local for now, its close trying on behind (board 19668). At once, if another holder of the
    /// cell is to close it.
    pub(super) async fn ended(self) -> Result<(), Errno> {
        let Some((task, stuck)) = self.0 else { return Ok(()) };
        match futures::future::select(task, stuck).await {
            futures::future::Either::Left((Ok(closed), _)) => closed,
            futures::future::Either::Left((Err(err), _)) => {
                log::error!("cladefsd: closing a cell: {err}");
                Err(Errno::EIO)
            }
            futures::future::Either::Right((errno, _)) => Err(errno),
        }
    }
}

/// cladefs: lets `held` go in a task of its own, on `daemon`'s runtime, closing its cell if this was
/// its last reference: what lets one go where it can't await its close, as a drop, or a call that
/// may be cancelled.
pub(super) fn release_held_behind(daemon: &Daemon, held: Arc<HeldCell>) -> Closing {
    let Some(HeldCell { open_cell, _then }) = Arc::into_inner(held) else { return Closing(None) };
    match Arc::into_inner(open_cell) {
        Some(cell) => Closing::begin(daemon, cell, _then),
        None => {
            drop(_then);
            Closing(None)
        }
    }
}

impl Drop for Here {
    fn drop(&mut self) {
        if let Some(open_cell) = self.held.take() {
            drop(release_held_behind(&self.daemon, open_cell));
        }
    }
}

impl Here {
    /// Closes this handle's cell on `daemon`'s runtime and awaits that ([`Closing::ended`]).
    pub(super) async fn close(mut self) -> Result<(), Errno> {
        let Some(open_cell) = self.held.take() else { return Ok(()) };
        release_held_behind(&self.daemon, open_cell).ended().await
    }
}

/// cladefs: how long a kept cell the daemon opened to fork stays open with no fork of it
/// (TASK-92.5): a zygote's restores, which fork its snapshot's kept cell, come together, and the
/// kept cell's opening, attaching and closing, a second or more with object storage a region away,
/// is paid once for them, rather than by each in turn, the last of them waiting for all those
/// before it.
#[cfg(not(madsim))]
pub(super) const LINGER: std::time::Duration = std::time::Duration::from_secs(60);

/// Identifies when a parked [`Kept`] `OpenCell` (freshly taken by `CreateCell(cell != 0)` or
/// opened by the startup Peer WAL drainer) can be adopted in-place by an embedded or VM opener
/// without closing and reopening from the bucket (boards 16873, 17273).
pub(crate) struct AdoptableFor {
    pub(super) tenant: u64,
    pub(super) shared_arena: Option<Arc<Arena>>,
}

/// cladefs: a kept cell the daemon opened to fork, kept open for the forks after it ([`keep`]): its
/// cell, which they fork at once, as it is; what says it is closed, to what closes it, once the
/// forks forking it are done; and when it was last forked. Kept in the daemon's [`table`], at the
/// key of the cell it is, of which no connection has anything open: what holds the cell's path
/// to work on it, but to fork it, closes the kept cell first ([`hold`], [`hold_to_write`]).
pub(crate) struct Kept {
    pub(crate) held: Arc<HeldCell>,
    pub(crate) closed: futures::channel::oneshot::Receiver<std::convert::Infallible>,
    pub(super) forked: std::time::Instant,
    /// Present when this kept cell may be adopted in-place by a foreground opener with a matching
    /// tenant and arena (boards 16873, 17273).
    pub(super) adoptable: Option<AdoptableFor>,
    /// True when parked by `drain_recovered_wal_cells`: displacing this cell for a foreground
    /// opener or `DrainMode::Wal` shutdown cuts its background uploader short immediately instead
    /// of waiting for cold object storage (board 17273).
    pub(super) cut_on_displace: bool,
    /// Told when this `Kept` is removed from `daemon.table`, so that a background upload parked so
    /// ([`super::wal::upload_parked`]) wakes at once: sent `()` when a foreground opening adopts it
    /// in place, its uploads going on in the adopter's; dropped unsent when it is displaced or
    /// closed, its uploads perhaps cut short, which its uploader must then see to again
    /// (board 19026).
    pub(super) displaced: Option<futures::channel::oneshot::Sender<()>>,
}

impl Kept {
    /// Adopts this parked `OpenCell` in-place when it was taken for `tenant` with a matching
    /// shared arena (or private arena when `shared_arena` is `None`), is writable, and has no other active `HeldCell` clones (boards 16873, 17273).
    /// Otherwise returns `Err(self)` so the caller closes it and opens normally.
    pub(crate) fn try_adopt(
        self,
        tenant: u64,
        shared_arena: Option<&Arc<Arena>>,
    ) -> Result<Arc<OpenCell>, Self> {
        let matches = self.adoptable.as_ref().is_some_and(|a| {
            a.tenant == tenant
                && match (&a.shared_arena, shared_arena) {
                    (Some(a1), Some(a2)) => Arc::ptr_eq(a1, a2),
                    (None, None) => true,
                    _ => false,
                }
        }) && self.held.open_cell.access().may_write().is_ok();
        if !matches {
            return Err(self);
        }
        match Arc::try_unwrap(self.held) {
            Ok(HeldCell { open_cell, _then }) => {
                // Nobody awaits `self.closed`: this `Kept` was already removed from `daemon.table`
                // and handed exclusively to us. Telling `self.displaced` it is adopted wakes any
                // waiting background upload at once.
                if let Some(adopted) = self.displaced {
                    // An upload no longer waiting for it is told nothing, as it needs nothing.
                    let _ = adopted.send(());
                }
                drop(_then);
                drop(self.closed);
                Ok(open_cell)
            }
            Err(held) => Err(Self { held, ..self }),
        }
    }
}

/// cladefs: the cell kept open at `key` on `daemon`, if one is, forked now.
pub(super) fn kept(daemon: &Daemon, key: &Path) -> Option<Arc<HeldCell>> {
    daemon.table.kept(key, |kept| {
        kept.forked = std::time::Instant::now();
        kept.held.clone()
    })
}

/// Last use of this particular open cell at the path.
#[cfg(not(madsim))]
pub(super) fn forked(
    daemon: &Daemon,
    key: &Path,
    open: &Weak<HeldCell>,
) -> Option<std::time::Instant> {
    let is_open = |kept: &mut Kept| std::ptr::eq(Arc::as_ptr(&kept.held), open.as_ptr());
    daemon.table.kept(key, |kept| is_open(kept).then_some(kept.forked)).flatten()
}

#[cfg(not(madsim))]
pub(super) fn keep_with(
    daemon: &Arc<Daemon>,
    hold: &Hold,
    open_cell: OpenCell,
    adoptable: Option<AdoptableFor>,
) -> Arc<HeldCell> {
    keep_inner(daemon, hold, open_cell, adoptable, false, None)
}

#[cfg(not(madsim))]
pub(super) fn keep_inner(
    daemon: &Arc<Daemon>,
    hold: &Hold,
    open_cell: OpenCell,
    adoptable: Option<AdoptableFor>,
    cut_on_displace: bool,
    displaced: Option<futures::channel::oneshot::Sender<()>>,
) -> Arc<HeldCell> {
    let (closing, closed) = futures::channel::oneshot::channel();
    // What says it is closed goes after the cell.
    let held = Arc::new(HeldCell {
        open_cell: Arc::new(open_cell),
        _then: Some(Then::SayClosed { _closing: closing }),
    });
    let kept = Kept {
        held: held.clone(),
        closed,
        forked: std::time::Instant::now(),
        adoptable,
        cut_on_displace,
        displaced,
    };
    match hold.keep(kept) {
        Ok(()) => {
            #[cfg(not(madsim))]
            if !cut_on_displace {
                let idle = let_go_when_idle(
                    Arc::downgrade(daemon),
                    hold.key().to_owned(),
                    Arc::downgrade(&held),
                );
                // On the runtime that lives as long as the daemon, whatever its caller's.
                drop(daemon.spawn(idle));
            }
        }
        // Something open there already: this one closes after its fork, said here.
        Err(_) => log::error!(
            "cladefsd: {} has something open already: the kept opened isn't kept",
            hold.key().display()
        ),
    }
    held
}

/// Whether displacing `held`, kept open, should immediately cut its uploader short: true for cells
/// parked by `drain_recovered_wal_cells`, except during a daemon drain, which finishes uploading
/// before exit (`DrainMode::Bucket`), but for an `Fsync::Wal` cell in a `DrainMode::Wal` drain,
/// whose head's `Record::wal` fences what it leaves not uploaded (boards 17273, 17370).
pub(super) fn should_cut_kept(daemon: &Daemon, _held: &HeldCell, cut_on_displace: bool) -> bool {
    cut_on_displace && !crate::drain::draining(daemon)
}

/// cladefs: closes `kept`, if given, a cell kept open its holder took, and returns once it is
/// closed, once the forks forking it are done, holding
/// no thread while it waits.
pub(crate) async fn close_kept(daemon: &Daemon, kept: Option<Kept>) {
    let Some(Kept { held, closed, cut_on_displace, displaced, .. }) = kept else { return };
    drop(displaced);
    if should_cut_kept(daemon, &held, cut_on_displace)
        && let Some(cut) = held.open_cell.cut_short()
    {
        cut();
    }
    drop(release_held_behind(daemon, held));
    // Its sender dropped: closed, as said.
    let _ = closed.await;
}

/// cladefs: closes any kept cell held by `hold` on behalf of a control RPC: awaits teardown while
/// the caller is connected, or hands teardown (preserving `hold` until `closed` resolves) to a background daemon task and returns `ECONNABORTED` if the
/// caller disconnected (board 14867, hotbed review 261).
pub(super) async fn close_kept_for_caller(daemon: &Arc<Daemon>, hold: Hold) -> Result<Hold, Errno> {
    let Some(Kept { held, mut closed, cut_on_displace, displaced, .. }) = hold.take_kept() else {
        return Ok(hold);
    };
    drop(displaced);
    if should_cut_kept(daemon, &held, cut_on_displace)
        && let Some(cut) = held.open_cell.cut_short()
    {
        cut();
    }
    drop(release_held_behind(daemon, held));
    match cladefs_core::caller::until_gone(&mut closed).await {
        Some(_) => Ok(hold),
        None => {
            let cleanup = daemon.cleanup_work.track();
            drop(daemon.spawn(async move {
                let _cleanup = cleanup;
                // Its sender dropped: closed, as said. Keep `hold` alive until teardown finishes so no concurrent opener races with the closing cell.
                let _ = closed.await;
                drop(hold);
            }));
            Err(Errno::ECONNABORTED)
        }
    }
}

/// Lets `open_cell` go: if this was the last reference, closes it gracefully (including uploading
/// durable local commits), awaited while the RPC caller is connected ([`Closing::ended`]), or
/// detached if it disconnected, without holding `calls_work` (board 14867, hotbed review 261).
pub(super) async fn release_or_behind(
    daemon: &Daemon,
    open_cell: Arc<OpenCell>,
) -> Result<(), Errno> {
    let Some(cell) = Arc::into_inner(open_cell) else { return Ok(()) };
    let closing = Closing::begin(daemon, cell, ());
    cladefs_core::caller::until_gone(closing.ended()).await.unwrap_or(Err(Errno::ECONNABORTED))
}

/// Finishes `here` after an operation: awaits close while the caller is connected, or hands
/// graceful close (and its path `Hold`, preserving remote durability per `cladefsd.proto`) to
/// `Here::drop`'s background task if the caller disconnected (board 14867, hotbed review 261).
pub(super) async fn finish_here_detailed<T>(
    here: Here,
    done: Result<T, CellError>,
) -> Result<T, CellError> {
    if done.as_ref().is_err_and(|err| err.errno == Errno::ECONNABORTED) {
        drop(here);
        return done;
    }
    match cladefs_core::caller::until_gone(here.close()).await {
        Some(Ok(())) => done,
        Some(Err(close_err)) => match done {
            Ok(_) => Err(close_err.into()),
            Err(err) => Err(err),
        },
        None => Err(Errno::ECONNABORTED.into()),
    }
}

pub(super) async fn finish_here<T>(here: Here, done: Result<T, Errno>) -> Result<T, Errno> {
    finish_here_detailed(here, done.map_err(CellError::from)).await.map_err(|err| err.errno)
}

/// cladefs: closes every cell kept open for forks on `daemon`, as the daemon drains (TASK-141.4).
pub(crate) async fn close_all_kept(daemon: &Arc<Daemon>) {
    for key in daemon.table.kept_keys() {
        if let Err(errno) = hold(daemon, &key).await {
            log::warn!("cladefsd: closing the kept at {}: {errno}", key.display());
        }
    }
}

/// cladefs: closes `kept`, kept open at `key`, once none has forked it for [`LINGER`], under the
/// daemon's hold of its path, so that no fork opens it anew as it closes; unless something closed
/// it before, as a connection's opening it does, which this then leaves to it.
#[cfg(not(madsim))]
pub(super) async fn let_go_when_idle(daemon: Weak<Daemon>, key: PathBuf, kept: Weak<HeldCell>) {
    loop {
        let Some(daemon) = daemon.upgrade() else { return };
        let Some(last) = forked(&daemon, &key, &kept) else { return };
        match LINGER.checked_sub(last.elapsed()).filter(|left| !left.is_zero()) {
            Some(left) => tokio::time::sleep(left).await,
            None => {
                let Ok(hold) = hold_to_fork(&daemon, &key).await else { return };
                // Register cleanup before removing the entry so the drain waits for close.
                let cleanup = daemon.cleanup_work.track();
                let idle = take_matching(&hold, &kept, |kept| kept.forked.elapsed() >= LINGER);
                if idle.is_some() {
                    let _cleanup = cleanup;
                    return close_kept(&daemon, idle).await;
                }
            }
        }
    }
}

/// Match the handle and test idleness under the table lock.
#[cfg(not(madsim))]
pub(super) fn take_matching(
    hold: &Hold,
    open: &Weak<HeldCell>,
    idle: impl FnOnce(&Kept) -> bool,
) -> Option<Kept> {
    hold.take_kept_if(|kept| std::ptr::eq(Arc::as_ptr(&kept.held), open.as_ptr()) && idle(kept))
}
