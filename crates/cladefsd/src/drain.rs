// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the daemon's drain, what SIGTERM has it do before it exits (TASK-141.4): its cells
//! closed, so durable, and their commits uploaded, as a host upgrading its daemon needs before it
//! starts the new one (backlog doc-11, `docs/operating.md`). Before, SIGTERM had the health
//! service say NOT_SERVING and the daemon exit, its cells as a crash leaves them: their last
//! ordered commits not durable, and none of what was durable since the last upload uploaded.
//!
//! [`drain`] does, in order:
//!
//! 0. It waits for the daemon's boot to end, if that is under way and its disks have cells
//!    ([`crate::boot::Boot`]): what of theirs is to be uploaded is known only then.
//! 1. The health service says NOT_SERVING ([`super::stop_serving`]), within [`REPORTING`]: past
//!    it, its reporter gone, the drain goes on, and fails (board 8503).
//! 2. The daemon drains: its VM sockets take no more connections,
//!    the daemon's own and every tenant's, their listeners shut down; the control API refuses
//!    calls (`UNAVAILABLE`); its buckets hear it stops, so that a wait on another host's take
//!    gives up (`bucket_cell::Bucket::stopping`, board 18482); what waits on a peer with nothing
//!    decided, as a cell's copy does, gives up likewise ([`or_started`]); its FUSE disk files' images are committed and let go of, their
//!    requests failing from then on, their mount detached, lazily if something has it open
//!    (`crate::fuse`, board 16153); and every VM process's connection is closed, its VM told its daemon went, as at any daemon's
//!    exit (`CladefsdLost`), its requests received served, its commits made durable and uploaded,
//!    the open segment's too, which a cell closed leaves for the next to open it, and its cell
//!    closed, as a connection whose VM process goes closes it.
//! 3. It waits for the connections to be gone and the control API's calls in flight to be done
//!    ([`Work`]); closes the versions it keeps open for forks; waits for every cell's uploader
//!    to have uploaded what its cell made durable, and stopped, as each does as its cell closes
//!    ([`crate::bucket::uploaders`]); and uploads what cells that nobody has open have here alone
//!    too, as those a hand-over just brought, or found on a disk at boot ([`crate::unattended`]).
//! 4. Beside that, and never before it, it waits for the Peer WAL replicas it holds of other hosts'
//!    cells to go: told as the drain began, their writers hand off to another peer, and those of
//!    writers lost are drained here (`crate::peer_wal`). Its peer service answers Peer WAL calls
//!    until the last is gone, as a writer cut off before would have its cell taken from it, and
//!    then stops. A replica that never goes fails the drain, but takes no time from this host's
//!    own cells, whose commits are nowhere else once its disk is gone (board 19950).
//! 5. It asks which cells of this host the bucket may lack commits of still, whoever opened them
//!    last, or nobody ([`local_cell::Host::unuploaded`]):
//!    with any, it fails, saying which. A host whose disk goes with it is ended once its daemon
//!    says it drained, and those commits would go with it. So it does with a disk it could not
//!    list, or, its boot failed or not ended within the bound, never opened, which may have such
//!    cells.
//!
//! All of it within a bound, `[daemon].drain_secs` seconds ([`bound`]): past it, what is left is
//! logged, and the daemon exits anyway, failing; its cells' commits that weren't durable are
//! lost, as at a crash, and those durable that weren't uploaded are uploaded by the next daemon on
//! this host's disks. cladefs: the daemon's last spans, if it exports them, are exported in what is
//! left of the bound once the drain is done, or not at all (`super::otel::shutdown`, board 8569):
//! a collector that never answers holds its exit no longer.

use crate::Daemon;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tonic::Status;

/// How far a daemon's drain has come, each phase holding what those before it did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Phase {
    /// Not draining.
    Serving,
    /// Refusing new work, and tearing down gracefully.
    Draining,
    /// Past the exports' shutdown, disconnecting established VM storage connections (board 16073,
    /// review 575 #3683).
    ClosingConnections,
    /// Holding no other host's Peer WAL replica, stopping its peer service, which until now
    /// answered Peer WAL calls alone ([`crate::peers::refused_from`]).
    StoppingPeers,
    /// Its calls and uploaders done, stopping the published control API's listener, which releases
    /// its Unix socket and flock (board 16769).
    StoppingControl,
}

impl Phase {
    fn state_label(self) -> &'static str {
        match self {
            Self::Serving => "serving",
            Self::Draining => "draining",
            Self::ClosingConnections => "closing_connections",
            Self::StoppingPeers => "stopping_peers",
            Self::StoppingControl => "stopping_control",
        }
    }
}

/// The [`Phase`] of a daemon's drain, which only goes forward.
pub(super) struct Progress(watch::Sender<Phase>);

impl Progress {
    pub fn new() -> Self {
        bucket_cell::buggify::state_tag_str(
            bucket_cell::buggify::state_slot::DAEMON,
            Phase::Serving.state_label(),
        );
        Self(watch::channel(Phase::Serving).0)
    }

    /// Goes on to `phase`, unless the drain is there or further.
    fn advance(&self, phase: Phase) {
        let advanced = self.0.send_if_modified(|now| {
            let forward = *now < phase;
            *now = phase.max(*now);
            forward
        });
        if advanced {
            bucket_cell::buggify::state_tag_str(
                bucket_cell::buggify::state_slot::DAEMON,
                phase.state_label(),
            );
        }
    }

    pub fn reached(&self, phase: Phase) -> bool {
        *self.0.borrow() >= phase
    }

    pub fn subscribe(&self) -> watch::Receiver<Phase> {
        self.0.subscribe()
    }

    /// Returns once the drain has reached `phase`: at once if it has.
    pub fn until(&self, phase: Phase) -> impl Future<Output = ()> + Send + use<> {
        let mut progress = self.0.subscribe();
        async move {
            // The sender gone, so is the daemon, past every phase.
            let _ = progress.wait_for(|now| *now >= phase).await;
        }
    }
}

/// Whether `daemon` drains.
pub(super) fn draining(daemon: &Daemon) -> bool {
    daemon.drain_phase.reached(Phase::Draining)
}

/// Returns once `daemon` drains: at once if it does.
pub(super) async fn started(daemon: &Daemon) {
    daemon.drain_phase.until(Phase::Draining).await;
}

/// `work`'s answer, or `UNAVAILABLE` once `daemon` drains, `work` dropped: for work counted among
/// what a drain waits for that itself waits on another host, and has decided nothing yet. That host
/// may have crashed, which its connection tells only as its pings go unanswered, or be slow, and
/// what it would have sent is of no use to a daemon about to exit (board 17949).
pub(super) async fn or_started<T>(
    daemon: &Daemon,
    work: impl Future<Output = Result<T, Status>>,
) -> Result<T, Status> {
    tokio::select! {
        biased;
        () = started(daemon) => {
            Err(Status::unavailable("the extent daemon drains, as it is about to exit"))
        }
        answer = work => answer,
    }
}

/// How long a drain takes at most when `[daemon].drain_secs` is unset: long enough for a few
/// cells' last uploads, short of an orchestrator's patience before it kills.
pub const DEFAULT_BOUND: Duration = Duration::from_secs(60);

/// How long a drain takes at most from TOML `[daemon].drain_secs`, or [`DEFAULT_BOUND`].
pub fn bound_from(drain_secs: Option<u64>) -> Duration {
    drain_secs.map_or(DEFAULT_BOUND, Duration::from_secs)
}

/// cladefs: how long a drain waits at most, of its bound, for the health service to report
/// NOT_SERVING ([`super::stop_serving`]): in the process, it takes a moment; past this, its
/// reporter is gone, which would report it never, and the drain goes on without, so as to close
/// the cells all the same, failing (board 8503, hotbed question 447). Before, it waited for ever,
/// outside its bound, the daemon neither drained nor exited.
pub const REPORTING: Duration = Duration::from_secs(1);

/// What a drain left, past its bound: nothing of it if it drained.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Left {
    /// cladefs: whether the health service was left saying SERVING, not having reported
    /// NOT_SERVING within [`REPORTING`] (board 8503).
    pub health: bool,
    /// VM socket, HTTP, and control listeners still shutting down.
    pub accepting: usize,
    /// VM processes' connections not yet gone, their cells open.
    pub connections: usize,
    /// cladefs: cells open in the daemon's process not yet let go of by their holders (board 13909).
    pub embedded: usize,
    /// The control API's calls in flight.
    pub calls: usize,
    /// Peer gRPC calls in flight (board 5380).
    pub peers: usize,
    /// Detached cell teardown, version-directory discard, or closed-cell sync tasks still running.
    pub cleanup: usize,
    /// cladefs: remote filesystem exports (`Serve9p`, board 16073) still active or failed to stop.
    pub exports: usize,
    /// cladefs: FUSE disk files whose images failed to commit as the drain closed them, or were
    /// still open past its bound (board 16153).
    pub fuse: usize,
    /// Cells whose uploaders have not stopped: open, or closing, uploading still.
    pub uploaders: usize,
    /// cladefs: cells whose bucket may lack commits they answered for: whose uploaders are left, or
    /// stopped without having uploaded them, as one failing does.
    pub unuploaded: usize,
    /// cladefs: cells that closed without commits they had answered for, which their directories
    /// here lack, and no VM opened since (board 19668).
    pub lost: usize,
    /// cladefs: disks not listed, as they failed, or as the daemon's boot never came to open them:
    /// what commits their cells have there is not known.
    pub disks: usize,
    /// Un-dropped Peer WAL backup replica sessions still held on this host past the drain bound.
    pub peer_wal_replicas: usize,
}

impl std::fmt::Display for Left {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            health,
            accepting,
            connections,
            embedded,
            calls,
            peers,
            cleanup,
            exports,
            fuse,
            uploaders,
            unuploaded,
            lost,
            disks,
            peer_wal_replicas,
        } = self;
        write!(
            f,
            "{connections} VM processes' connections, {embedded} embedded cells, {calls} control \
             calls and {uploaders} cells' uploaders left"
        )?;
        if *unuploaded > 0 {
            write!(f, ", and {unuploaded} cells with commits the bucket may lack")?;
        }
        if *lost > 0 {
            write!(f, ", and {lost} cells closed without their last commits")?;
        }
        if *disks > 0 {
            write!(f, ", and {disks} disks whose cells can't be listed")?;
        }
        if *peer_wal_replicas > 0 {
            write!(f, ", and {peer_wal_replicas} Peer WAL backup replicas")?;
        }
        if *peers > 0 {
            write!(f, ", and {peers} peer RPCs")?;
        }
        if *accepting > 0 {
            write!(f, ", and {accepting} listeners")?;
        }
        if *cleanup > 0 {
            write!(f, ", and {cleanup} detached cell cleanups")?;
        }
        if *exports > 0 {
            write!(f, ", and {exports} remote exports")?;
        }
        if *fuse > 0 {
            write!(f, ", and {fuse} FUSE disk files not committed")?;
        }
        match health {
            true => write!(f, "; the health service never reported NOT_SERVING"),
            false => Ok(()),
        }
    }
}

/// Drains `daemon`, as the module says, within `within`: `Err` with what is left past it, or
/// if the health service never said it stopped serving.
/// cladefs: a future, awaited where the daemon is told to drain, its signal's thread blocking on it
/// there, its outermost entry (doc-24).
pub async fn drain_daemon(daemon: &Arc<Daemon>, within: Duration) -> Result<(), Left> {
    let began = tokio::time::Instant::now();
    let never_known = crate::boot::ended(daemon, within).await;
    let reported = tokio::time::timeout(REPORTING.min(within), daemon.stop_serving()).await;
    let health = reported.is_err();
    if health {
        log::error!(
            "cladefsd: draining: the health service reported NOT_SERVING not within \
             {REPORTING:?}: draining all the same"
        );
    }
    // Zero-pause controlled backup peer shutdown (`docs/design/peer-wal.md`): notify all active
    // remote writers (`DrainRequested`) and wake the orphan self-drainer, so remote writers perform
    // a make-before-break `B1 -> B2` handoff with zero guest `fsync` pause and send `Drop` to clear
    // our NVMe replicas, which `peers_stopped` waits for.
    if let Some(store) = daemon.peer_wal_store() {
        store.start_drain();
    }
    daemon.drain_phase.advance(Phase::Draining);
    // cladefs: its buckets told it stops, so that what waits through them on another host's
    // progress, as a fork's read of a parent another host is taking (whose taker may have crashed,
    // its take never to end), gives up now with the answer its waits give once spent, rather than
    // holding the calls and connections waited for below for their length (board 18482).
    cladefs_core::host_cell::stop_buckets_on(&daemon.host);
    // cladefs: stop remote exports before disconnecting established VM storage connections so
    // `unkernel` workers flush and commit their disks cleanly over their cell-scoped VM
    // sockets (board 16073, review 575 #3683).
    let exports_failed = tokio::time::timeout(
        within.saturating_sub(began.elapsed()),
        crate::export::stop_all(daemon),
    )
    .await
    // Count outstanding work in the drain failure on timeout.
    .unwrap_or_else(|_| crate::export::count(daemon));
    // cladefs: its FUSE disk files' images committed and let go of, their cells closing, before
    // the embedded cells they are are waited for (board 16153).
    #[cfg(not(madsim))]
    let fuse_failed =
        tokio::time::timeout(within.saturating_sub(began.elapsed()), crate::fuse::stop(daemon))
            .await
            // Count outstanding work in the drain failure on timeout.
            .unwrap_or_else(|_| crate::fuse::open_count(daemon).max(1));
    #[cfg(madsim)]
    let fuse_failed = 0;
    daemon.drain_phase.advance(Phase::ClosingConnections);
    daemon.host.hydrator().forget(|_| true);
    daemon.versions.close_block_readers();
    crate::server::stop_accepting(daemon);
    let drained = async {
        tokio::time::timeout(within.saturating_sub(began.elapsed()), async {
            tokio::join!(cells_uploaded(daemon, false), peers_stopped(daemon));
            // What the last calls of peers left, and the last replica drained here: nothing begins
            // any more.
            let uploaded = cells_uploaded(daemon, true).await;
            // Stop the published control API listener and wait for its socket + flock to release
            // once all control RPCs and uploaders have drained (board 16769).
            daemon.drain_phase.advance(Phase::StoppingControl);
            daemon.control_listener_work.done().await;
            daemon.versions.clear_block_readers();
            uploaded
        })
        .await
    };
    let drained = drained.await;
    // Always signal control listener shutdown, and the peers' before it, even when the timed drain
    // expired early so a lingering control server releases its Unix socket and `.lock` flock (review
    // 928 #5387).
    daemon.drain_phase.advance(Phase::StoppingControl);
    let exports_left = exports_failed.max(crate::export::count(daemon));
    let peer_wal_replicas = daemon.peer_wal_store().map_or(0, |s| {
        let held = s.held_replicas();
        if !held.is_empty() {
            log::warn!("cladefsd: draining: the Peer WAL store still holds replicas: {held:?}");
        }
        s.active_count()
    });
    let disks = never_known.max(daemon.disk_pool().map_or(0, |pool| pool.unknown()));
    let unuploaded = daemon.host.local().unuploaded();
    if !unuploaded.is_empty() {
        log::error!(
            "cladefsd: draining: commits of cells {unuploaded:?} are on this host's disk alone: \
             a daemon started here again uploads them"
        );
    }
    let lost = daemon.host.local().all_lost_commits();
    for lost in &lost {
        log::error!("cladefsd: draining: {lost}");
    }
    if disks > 0 {
        log::error!(
            "cladefsd: draining: {disks} disks may have cells that this daemon did not list, with \
             commits that are there alone: a daemon started here again uploads them"
        );
    }
    match drained {
        Ok(true)
            if !health
                && exports_left == 0
                && fuse_failed == 0
                && unuploaded.is_empty()
                && lost.is_empty()
                && disks == 0
                && peer_wal_replicas == 0 =>
        {
            Ok(())
        }
        _ => Err(Left {
            health,
            accepting: daemon.accepting_work.count() + daemon.control_listener_work.count(),
            connections: daemon.connections_work.count(),
            embedded: daemon.embedded_work.count(),
            calls: daemon.calls_work.count(),
            // Report active in-flight peer RPC handlers when any remain, or lingering peer
            // transport / connection descriptors once all handlers have finished (review 559
            // #3598).
            peers: match daemon.peers_work.count() {
                0 => daemon.peer_transport.count(),
                active => active,
            },
            cleanup: daemon.cleanup_work.count(),
            exports: exports_left,
            fuse: fuse_failed,
            uploaders: *cladefs_core::bucket::uploaders_on(&daemon.host).borrow(),
            unuploaded: unuploaded.len(),
            lost: lost.len(),
            disks,
            peer_wal_replicas,
        }),
    }
}

/// Returns once `daemon` has let go of every cell it has open, and every cell with commits the
/// bucket lacks — open or closed, moved in or found at boot — has been uploaded and its uploader
/// stopped: whether it could tell. A peer's call still running may open another after.
async fn cells_uploaded(daemon: &Arc<Daemon>, final_pass: bool) -> bool {
    daemon.connections_work.done().await;
    daemon.embedded_work.done().await;
    daemon.calls_work.done().await;
    crate::cells::close_all_kept(daemon).await;
    daemon.cleanup_work.done().await;
    let mut uploaders = cladefs_core::bucket::uploaders_on(&daemon.host);
    // Those of the cells closed until now first, as what one leaves undone nobody sees to.
    let uploaded = uploaders.wait_for(|uploading| *uploading == 0).await.is_ok();
    if final_pass {
        crate::unattended::finish(daemon).await;
    } else {
        crate::unattended::flush(daemon).await;
    }
    uploaded && uploaders.wait_for(|left| *left == 0).await.is_ok()
}

/// Returns once `daemon` holds no Peer WAL replica, and has stopped its peer service, after that,
/// and every other listener but the control API's.
async fn peers_stopped(daemon: &Arc<Daemon>) {
    if let Some(store) = daemon.peer_wal_store() {
        store.wait_empty().await;
    }
    daemon.drain_phase.advance(Phase::StoppingPeers);
    daemon.accepting_work.done().await;
    daemon.peers_work.done().await;
    daemon.peer_transport.done().await;
}

/// Drains the process's default daemon within `within`.
#[cfg(not(madsim))]
pub async fn drain(within: Duration) -> Result<(), Left> {
    drain_daemon(Daemon::process(), within).await
}

/// cladefs: work of a kind that a drain waits for, counted as it begins and ends ([`Work::begin`]):
/// VM processes' connections, the control API's calls. Owned by [`Daemon`], so each daemon counts
/// its own (board 5806).
pub(super) struct Work(Arc<watch::Sender<usize>>);

impl Work {
    pub fn new() -> Self {
        Self(Arc::new(watch::channel(0).0))
    }

    /// Begins work of the kind on `daemon`, until what it returns is dropped; or none, `None`,
    /// once `daemon` drains: counted first, and given up if then the daemon drains, so that a
    /// drain that finds none counted finds none begun after, whatever their order.
    pub fn begin(&self, daemon: &Daemon) -> Option<Doing> {
        self.begin_with(daemon, ()).map(|(doing, ())| doing)
    }

    /// Like [`Work::begin`], taking ownership of `resource` so that if `daemon` is already
    /// draining, `resource` is dropped (e.g. closing a pre-bound `UnixListener`) before `Doing`
    /// releases its count and wakes `drain_daemon` (review 364 #2144).
    pub fn begin_with<T>(&self, daemon: &Daemon, resource: T) -> Option<(Doing, T)> {
        self.begin_before(daemon, Phase::Draining, resource)
    }

    /// Like [`Work::begin_with`], refusing once `daemon`'s drain has come to `phase`.
    pub fn begin_before<T>(
        &self,
        daemon: &Daemon,
        phase: Phase,
        resource: T,
    ) -> Option<(Doing, T)> {
        let doing = self.track();
        // Schedule shutdown between counting a request and observing the drain latch.
        #[cfg(all(test, feature = "shuttle"))]
        shuttle::thread::yield_now();
        if daemon.drain_phase.reached(phase) {
            drop(resource);
            drop(doing);
            return None;
        }
        Some((doing, resource))
    }

    /// Tracks background teardown/cleanup work that must still be awaited by drain even if
    /// initiated after draining has begun (board 14867, hotbed review 264 #1447).
    pub fn track(&self) -> Doing {
        self.0.send_modify(|count| *count += 1);
        Doing(Arc::clone(&self.0))
    }

    /// How much of it is under way.
    pub fn count(&self) -> usize {
        *self.0.borrow()
    }

    /// Returns once none of it is under way.
    pub(super) async fn done(&self) {
        let mut count = self.0.subscribe();
        // The sender lives while `Work` does.
        let _ = count.wait_for(|count| *count == 0).await;
    }
}

/// Work under way ([`Work::begin`]), until dropped: of the count it began in, wherever it is
/// dropped.
pub(super) struct Doing(Arc<watch::Sender<usize>>);

impl Drop for Doing {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

#[cfg(all(test, feature = "shuttle"))]
mod shuttle_tests {
    use super::*;
    use shuttle::thread;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn drain_waits_for_admitted_calls_and_their_cleanup() {
        // The full shutdown future needs the same stack as the cell and DAX schedules.
        let mut config = shuttle::Config::new();
        config.stack_size = 4 << 20;
        shuttle::Runner::new(shuttle::scheduler::RandomScheduler::new(100), config).run(|| {
            let daemon = Daemon::new();
            let finished = Arc::new(AtomicBool::new(false));
            let caller = {
                let daemon = daemon.clone();
                let finished = finished.clone();
                thread::spawn(move || {
                    if let Some(call) = daemon.calls_work.begin(&daemon) {
                        thread::yield_now();
                        let cleanup = daemon.cleanup_work.track();
                        drop(call);
                        thread::yield_now();
                        assert!(!finished.load(Ordering::Acquire));
                        drop(cleanup);
                    }
                })
            };
            thread::yield_now();
            // Even an unmounted daemon spawns a Tokio task to stop FUSE. Let Tokio run
            // those tasks. Once drain starts waiting for connections and calls, give the
            // scheduled caller a turn on every pending poll until it releases its work.
            let runtime =
                tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
            let mut drain = Box::pin(drain_daemon(&daemon, Duration::from_secs(30)));
            runtime
                .block_on(std::future::poll_fn(|cx| {
                    let result = drain.as_mut().poll(cx);
                    if result.is_pending()
                        && daemon.drain_phase.reached(Phase::ClosingConnections)
                        && (daemon.calls_work.count() > 0 || daemon.cleanup_work.count() > 0)
                    {
                        thread::yield_now();
                        cx.waker().wake_by_ref();
                    }
                    result
                }))
                .unwrap();
            finished.store(true, Ordering::Release);
            assert!(daemon.calls_work.begin(&daemon).is_none());
            caller.join().unwrap();
            assert_eq!(daemon.calls_work.count(), 0);
            assert_eq!(daemon.cleanup_work.count(), 0);
        });
    }
}
