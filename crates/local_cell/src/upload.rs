// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: a cell kept in object storage, and its uploader (backlog doc-7, Uploads;
//! doc-14; TASK-28.5, TASK-165.9), which runs on the host's runtime, its uploads within the host's
//! budget ([`Runtime`]). cladefs's `bucket` keeps the host's configuration, budgets, runtime and
//! errno mapping.
//!
//! **Opening a cell** ([`open`]) is the same whether its cell was here, elsewhere or never
//! anywhere (doc-14, Opening a cell): the cell's writer takes its head, with the epoch of
//! its cell's taking by the cell's placement, or the host's, recovers it and fences its end
//! (`bucket_cell::Writer`); the cell opens as the bucket holds the cell, its write-ahead log
//! put after the cell's end by its commits, what of it landed acknowledged and the rest stamped
//! anew on the writer's chain ([`Recovering::open`]). A log another writer's commits moved past
//! refuses to open (`bucket_cell::Error::Diverged`, `ESTALE`) until `cladefsctl take` drops it;
//! one that plainly diverged before the head is taken refuses before, fencing no writer. A cell
//! is made by its maker, a root, before its cell first opens (`bucket_cell::lifecycle::create`).
//!
//! **A cell at a version** takes no head (doc-20): it holds the version's state, recovered,
//! which nothing writes, and no log; nothing it does goes to the bucket but its forks' records
//! ([`Uploader::forked`], `bucket_cell::lifecycle::fork_version`). Any number of hosts hold one at
//! once.
//!
//! **The uploader** hands the cell's write-ahead log's segments, framed, whose commits are durable
//! ([`LocalCell::closed`]), to the writer (`Writer::add_segment`), each the object it is in the
//! bucket, or stamped anew after a takeover; uploads them, [`IN_FLIGHT`] at once at most, each read
//! only as its upload goes, within the host's budget; and acknowledges them in order once a read of
//! the head shows them the cell's ([`LocalCell::acknowledged`]): their extents are the bucket's
//! from then on, their files the host's cache's. The cell closes its open segment for the uploader
//! when a commit waits for its upload, at a fork, as its interval runs out, and as the uploader
//! stops: dropping it uploads what the cell made durable, its open segment's commits too
//! (TASK-192). Commits waiting to be durable (`COMMIT_UPLOADED`) complete once acknowledged.
//!
//! A fork the cell makes is a fork of the cell once the segment its commit ends is
//! acknowledged, which gives the child its record, and checkpointed ([`Uploader::forked`]): the
//! child's cell is made only then, opening it recovering the child from the bucket. A fork that
//! fails before is deleted in the bucket, as the fork's alone ([`Uploader::unfork`]).
//!
//! A failure of its writer's stops the uploader for good, and the commits waiting for uploads fail
//! with it from then on: its writer fenced, its swap of the cell's head refused as a later writer
//! took it, its cell deleted, or the log diverged, another writer's commits past it. Only opening
//! it anew takes the cell again then. (Until TASK-407, a writer displaced, an earlier
//! writer's segment landed late where its next went, took the cell again, TASK-204: no segment
//! lands where another's goes now, each at a key of its writer's epoch; doc-7, The head.)

use crate::cell::{is_eio_io, is_transient_io};
use crate::takings::Kept;
use crate::unuploaded::SeenTo;
use crate::{Dir, DirHold, HeldParts, LocalCell, Opening, Recovering, relocations};
use bucket_cell::cache::Cache;
use bucket_cell::fetch::Budget;
use bucket_cell::keys::{self, CellKeys, Ring, RingHold};
use bucket_cell::layout::{self, CellId, Chain, Child, Head, Origin, epoch_of};
use bucket_cell::object_bucket::ObjectBucket;
use bucket_cell::wal::TakenCell;
use bucket_cell::{Bucket as _, Recovered, Writer, head, lifecycle};
use event_listener::Event;
use futures::StreamExt as _;
use futures::future::{BoxFuture, FutureExt as _};
use futures::stream::FuturesUnordered;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::Poll;
use std::time::{Duration, SystemTime};

/// A step of the uploader's, which the failpoint of its name fails (the `fail` crate's): the
/// function it is in returns a [`Failure`] there, or whatever a test set the failpoint to do
/// happens.
macro_rules! failing {
    // `upload::bucket_runtime` is unwrapped by `wait_on_host().expect("the bucket runtime")`:
    // keep it under explicit `fail` control only so Falsim BUGGIFY never panics daemon startup.
    ("upload::bucket_runtime") => {
        fail::fail_point!("upload::bucket_runtime", |_| Err(Failure::msg(
            "failpoint upload::bucket_runtime"
        )))
    };
    ($name:literal) => {{
        fail::fail_point!($name, |_| Err(Failure::msg(concat!("failpoint ", $name))));
        #[cfg(all(falsim_cov, target_os = "linux", not(any(test, feature = "testing"))))]
        if bucket_cell::buggify::fails_named($name, 0.10) {
            return Err(Failure::msg(concat!("buggify failpoint ", $name)));
        }
    }};
}

mod ages;
#[cfg(test)]
mod encrypted;
mod open;
mod runtime;
#[cfg(all(test, feature = "shuttle"))]
mod shuttle_tests;
mod version;
mod wal_attach;

use ages::Ages;
use open::{Cancel, EphemeralKeys};
#[cfg(test)]
pub(crate) use open::{golden_keys, keys_fingerprint, keys_said};
use version::AtVersion;

pub use open::{
    First, Forked, InspectedDurability, create_standalone_ephemeral, inspect_cancellable,
    inspect_cancellable_on, inspect_for_read_on, inspect_for_read_with_head_on, open,
    open_ephemeral_cancellable, open_first_cancellable, open_with_head, open_with_head_cancellable,
};
pub(crate) use runtime::BucketRuntime;
pub use runtime::{
    MAX_DEFAULT_UPLOAD_BYTES, Runtime, UPLOAD_BYTES, block_on, block_on_host,
    bucket_http_runtime_on, bucket_runtime_on, bucket_runtime_threads, bucket_runtime_threads_for,
    bucket_runtime_threads_on, default_upload_memory_for, uploaders_on, wait_on_host,
};
#[cfg(not(madsim))]
pub use runtime::{bucket_runtime, wait_on};
pub use version::{VersionHold, VersionSource};

/// How many of a cell's segments upload at once. Compressed segments average ~7.5 MiB on build
/// workloads (~5x smaller than the 32 MiB raw `segment_size`), so 32 concurrent PUTs per cell
/// sustain full object-storage line rate across parallel HTTP/1.1 connections while the host's
/// `UPLOAD_BYTES` budget (`Writer::create`) still caps total bytes held in memory before reading
/// any body from disk (TASK-79.19).
pub const IN_FLIGHT: usize = 32;

/// Maximum segments held across active PUTs and completed-but-unacknowledged uploads per cell
/// (board 17272): bounds `InFlight::segments` / `Writer::pending` metadata when an early PUT or
/// head acknowledgement stalls while still leaving a full second `IN_FLIGHT` window for
/// coalesced acknowledgements.
pub const MAX_UNACKNOWLEDGED_SEGMENTS: usize = IN_FLIGHT * 2;

/// Most segments the bucket acknowledged that a cell's disk refuses to record so
/// ([`Shared::acknowledge_pending`]) before the uploader takes no more: what it holds of each, in
/// memory, is let go of once recorded. Many, as uploads needn't wait for the record: a cell whose
/// VM syncs small commits ten times a second gets there in minutes.
pub const MAX_UNRECORDED_SEGMENTS: usize = 1024;

/// How many segments go between checkpoints, by default ([`Options::checkpoint_every`]).
pub const CHECKPOINT_EVERY: u64 = 64;

/// Minimum uncheckpointed segments uploaded before a clean shutdown writes a checkpoint when no
/// extents were freed since the last checkpoint ([`Options::checkpoint_min_on_close`], hotbed
/// question 535).
pub const CHECKPOINT_MIN_ON_CLOSE: u64 = 8;

/// Default window for coalescing bucket acknowledgements when no waiter is blocked on
/// durability ([`Options::ack_coalesce`], hotbed question 535).
pub const ACK_COALESCE: Duration = Duration::from_millis(1500);

/// Deletes `cell` in `bucket` (`bucket_cell::lifecycle::delete`), as the placement whose fencing
/// token is `token`: its writer stops at its next acknowledgement, no writer takes it again, and
/// the collector reclaims what no other cell inherited from it, as its forks' cells live on
/// (TASK-39.4). Deleting it again does nothing. A later placement's cell, whose token is higher,
/// is not deleted (`bucket_cell::Error::Stale`, TASK-45.1).
///
pub async fn delete_cell<B: bucket_cell::Bucket>(
    bucket: &B,
    cell: CellId,
    token: u64,
) -> Result<(), Failure> {
    Ok(lifecycle::delete(bucket, cell, bucket.random_u64(), token).await?)
}

/// Why uploading stopped, or a cell could not be uploaded to, or opened: the error as it was,
/// typed, which cladefs's `bucket` maps to its errno, in the one place.
#[derive(Clone, Debug, thiserror::Error)]
pub enum Failure {
    /// What object storage's protocol found of the cell, as `bucket_cell` says it: another
    /// writer took it (`Fenced`), it was deleted, a later placement holds it
    /// (`Stale`, TASK-39.7), another writer's commits moved it on from the cell's write-ahead log
    /// (`Diverged`), another cell has a fork's child's ID (`IdTaken`, TASK-79.82), or what it
    /// needs is gone or corrupt.
    #[error(transparent)]
    Bucket(#[from] bucket_cell::Error),
    /// The version a cell is of was deleted: it forks no more, and its forks live on.
    #[error("the version was dropped")]
    VersionDropped,
    /// The caller gave up before the cell finished opening (board 14867).
    #[error("the caller gave up")]
    Cancelled,
    /// A cell configured for `Fsync::Wal` was opened on a host without a durable managed volume
    /// configured (board 16717).
    #[error("cell requires a durable managed directory for Fsync::Wal")]
    WalUnavailable,
    /// This host's own: its files, a runtime, the uploader gone, as the error says.
    #[error("{0:#}")]
    Local(Arc<anyhow::Error>),
}

impl Failure {
    /// This host's failure, saying `message`.
    pub fn msg(message: impl std::fmt::Display + std::fmt::Debug + Send + Sync + 'static) -> Self {
        Self::Local(Arc::new(anyhow::Error::msg(message)))
    }

    /// This host's failure of `what`, with `error`.
    pub fn local(
        error: impl std::error::Error + Send + Sync + 'static,
        what: impl std::fmt::Display + Send + Sync + 'static,
    ) -> Self {
        Self::Local(Arc::new(anyhow::Error::new(error).context(what)))
    }
}

/// Failures are the same as they say, this host's own as their errors' messages do.
impl PartialEq for Failure {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Bucket(error), Self::Bucket(other)) => error == other,
            (Self::VersionDropped, Self::VersionDropped) => true,
            (Self::Cancelled, Self::Cancelled) => true,
            (Self::WalUnavailable, Self::WalUnavailable) => true,
            (Self::Local(error), Self::Local(other)) => {
                format!("{error:#}") == format!("{other:#}")
            }
            (
                Self::Bucket(_)
                | Self::VersionDropped
                | Self::Cancelled
                | Self::WalUnavailable
                | Self::Local(_),
                _,
            ) => false,
        }
    }
}

impl Eq for Failure {}

/// The cell's errors are this host's, but what object storage's protocol found of the cell, as
/// a write-ahead log diverged from it.
impl From<anyhow::Error> for Failure {
    fn from(error: anyhow::Error) -> Self {
        match error.downcast::<bucket_cell::Error>() {
            Ok(error) => Self::Bucket(error),
            Err(error) => Self::Local(Arc::new(error)),
        }
    }
}

/// cladefs: a request the bucket refuses for good, as `bucket_cell` says it (board 5861).
impl From<bucket_cell::bucket::Refused> for Failure {
    fn from(refused: bucket_cell::bucket::Refused) -> Self {
        Self::Bucket(refused.into())
    }
}

/// How an uploader uploads.
#[derive(Clone, Debug)]
pub struct Options {
    /// How long local commits wait at most before they are uploaded.
    pub interval: Duration,
    /// Whether already-closed segments wake the uploader immediately without waiting for
    /// `interval` (closing no open segment). True in production; tests that pause background
    /// uploads set this to false.
    pub upload_closed: bool,
    /// The host's cache of the bucket's objects, which its cells share: what the bucket
    /// acknowledged of a cell's goes into it (TASK-165.8).
    pub cache: Option<Arc<Cache>>,
    /// cladefs: what holds the parts of segments packed as they fill, which its cells share, if
    /// the host has it ([`crate::Opening::held`], TASK-400): else each its own.
    pub held: Option<Arc<HeldParts>>,
    /// The fencing token of a cell never placed: its host's placement's.
    pub token: u64,
    /// Which copy of its cell the directory is, which its taking of the head records
    /// ([`Head::copy`]).
    pub copy: Option<u64>,
    /// cladefs: how many segments go between checkpoints, which recoveries start from: the segments
    /// a checkpoint covers are no longer read by them, and the writer's relocation rounds run at
    /// checkpoints (doc-27).
    pub checkpoint_every: u64,
    /// cladefs: minimum uncheckpointed segments uploaded before a clean shutdown writes a
    /// checkpoint when no extents were freed since the last checkpoint (hotbed question 535).
    /// Freed extents still trigger a clean-close checkpoint so `cladefs-gc` can reclaim them.
    pub checkpoint_min_on_close: u64,
    /// cladefs: how long to coalesce bucket acknowledgements after a segment upload
    /// completes when no waiter (`SyncCell`, `COMMIT_UPLOADED`, fork, lag stall, disk pressure,
    /// or clean shutdown) is blocked on durability (hotbed question 535). Zero acknowledges
    /// immediately.
    pub ack_coalesce: Duration,
    /// cladefs: how long the commits in a segment the guest is filling wait past the interval for
    /// its next commit, which seals what it writes in it in place, before the interval closes it
    /// anyway (`LocalCell::start_close_for_upload`, TASK-92.41): a commit waiting for its upload
    /// closes it at once. 30 s: eight VMs writing 768 MiB each on one disk with their bucket took
    /// 10 s and more each, the interval closing the segments they filled at 10 s, their commits
    /// copying out a segment's worth each.
    pub filling_wait: Duration,
    /// cladefs: what its relocation rounds read through, the host's fetchers' budget and memory, if
    /// it has them, with its [`Options::cache`]: so that their GETs, the tails they keep and the
    /// parts they fetch are the host's, governed and shared (Codex's reviews of fa1912379 and
    /// 10149e8e3). Else each round's own ([`relocations`]).
    pub fetching: Option<Fetching>,
    /// cladefs: whether its checkpoint rounds relocate out of the cell's sparse segments
    /// ([`relocations`], doc-27), the only way they shrink: always, but where a caller runs the
    /// rounds itself, as the simulation and tests that count a round's work do.
    pub relocate: bool,
    /// cladefs: whether this writer deletes its own cell's dead `CellData` objects inline during
    /// checkpoint rounds and clears predecessor-epoch leftovers after a take (board 18874).
    /// Defaults to `true` (`[bucket].inline_cleanup`); set `false` to defer all dead-data
    /// deletion to the collector sweep.
    pub inline_cleanup: bool,
    /// Distributed Peer WAL client (`f = 1`, `docs/design/peer-wal.md`) used to replicate
    /// `Fsync::Wal` commits to a backup peer and recover `<C>head.wal_peer` on takeover.
    pub peer_wal: Option<Arc<dyn crate::peer_wal::PeerWalClient>>,
    /// Durability level for guest `fsync` commits on this cell (`Fsync::Ordered` or `Fsync::Wal`).
    pub fsync: bucket_cell::layout::Fsync,
    /// Operator disaster-recovery override allowing takeover of a cell whose head names an
    /// unavailable backup peer incarnation, clearing `Record::wal_peer` and dropping un-uploaded
    /// commits.
    pub force_drop_wal: bool,
    /// What the cell's head has to say still for this uploader to take it.
    pub still: head::Still,
    /// Optional explicit holder ID to stamp into `<C>head.holder` on takeover (used by the Peer
    /// WAL orphan self-drainer so it can recognize its own prior attempt after a transient upload
    /// failure without ever fencing a replacement writer).
    pub holder: Option<u64>,
    /// When `true` (used by `CreateCell` when creating an empty cell that closes immediately
    /// without ever exposing an open handle to a guest), create `<C>head` with `open_host = None`
    /// so creation takes a single `<C>head` PUT instead of create + immediate clear-on-close.
    pub create_closed: bool,
}

/// cladefs: the budget of a host's fetchers' GETs and the memory they keep tails and parts in
/// ([`Options::fetching`]).
#[derive(Clone)]
pub struct Fetching {
    pub budgets: bucket_cell::fetch::Budgets,
    pub memory: Arc<bucket_cell::fetch::Memory>,
}

impl std::fmt::Debug for Fetching {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fetching").field("budgets", &self.budgets).finish_non_exhaustive()
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(1),
            upload_closed: true,
            cache: None,
            held: None,
            token: 0,
            copy: None,
            checkpoint_every: CHECKPOINT_EVERY,
            checkpoint_min_on_close: CHECKPOINT_MIN_ON_CLOSE,
            ack_coalesce: ACK_COALESCE,
            filling_wait: Duration::from_secs(30),
            relocate: true,
            inline_cleanup: true,
            fetching: None,
            peer_wal: None,
            fsync: bucket_cell::layout::Fsync::Ordered,
            force_drop_wal: false,
            still: head::Still::Anything,
            holder: None,
            create_closed: false,
        }
    }
}

/// cladefs: what says an uploader stopped (TASK-685.3): awaited by [`Uploader::close`], and by its
/// drop, polled once, then waited for on the dropping thread if it must be (board 2946). The drop
/// may come anywhere, a panic unwinding through an executor among them, so it waits parking the
/// thread ([`crate::sync::block_on`]), which nests no executor.
#[derive(Default)]
struct Stopped {
    stopped: std::sync::atomic::AtomicBool,
    said: Event,
}

impl Stopped {
    /// Says the uploader stopped.
    fn say(&self) {
        self.stopped.store(true, std::sync::atomic::Ordering::Release);
        self.said.notify(usize::MAX);
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Returns once the uploader stopped, holding no thread.
    async fn stopped(&self) {
        while !self.is_stopped() {
            let said = self.said.listen();
            if self.is_stopped() {
                return;
            }
            said.await;
        }
    }
}

/// A cell's uploader (see the module's docs). Dropping it closes the cell's open segment, if its
/// cell is open still, uploads what the cell made durable, then stops.
pub struct Uploader<D: Dir> {
    shared: Arc<Shared<D>>,
    /// The bucket the cell is kept in.
    bucket: Arc<ObjectBucket>,
    /// Says the uploader stopped, once it has: taken by [`Uploader::close`], or its drop, which
    /// wait for it.
    stopped: Option<Arc<Stopped>>,
    /// cladefs: the incarnation of the host it runs on: one gone since, killed, waits for
    /// nothing as it drops (board 14567).
    incarnation: node_local::Incarnation,
    /// The cell directory, held taken for this process until the uploader stopped, last of its
    /// fields to go (TASK-129).
    _dir: DirHold<D>,
}

pub(crate) struct Shared<D: Dir, B: bucket_cell::Bucket = ObjectBucket> {
    /// Its host context, when backed by a host directory (or process default off madsim).
    pub(super) host: Option<Arc<crate::Host>>,
    /// The cell, once opened.
    cell: std::sync::OnceLock<Arc<LocalCell<D>>>,
    /// The cell's writer, once it took the cell, and as it takes it again (TASK-204).
    writer: Mutex<Option<Arc<Writer<B>>>>,
    /// The fencing token its writers take the cell's head with, once one did.
    token: std::sync::OnceLock<u64>,
    /// cladefs: the version the cell is at, if it is one (TASK-476).
    at_version: std::sync::OnceLock<Arc<AtVersion>>,
    /// Newly acquired `ReaderPin` held across `states::trusted_waiting` in [`Shared::version`] so
    /// cancellation before `PinKeeper` starts still deletes the pin in [`Shared::wind_up`] (review
    /// 1478 #6349).
    pending_version_pin: Mutex<Option<(Arc<B>, bucket_cell::reader_pin::ReaderPin)>>,
    /// Keeper holding `at_version`'s origin alive while this uploader is open (taken and released
    /// in [`Shared::wind_up`]).
    version_hold: Mutex<Option<VersionHold>>,
    progress: Mutex<Progress>,
    /// Notified as the progress changes: what waits for uploads listens to it, blocking or not
    /// (TASK-43.6).
    changed: Arc<Event>,
    /// Wakes the uploader: a commit waits, or it is to stop.
    wake: Arc<tokio::sync::Notify>,
    /// Wakes the uploader when a closed segment finishes writing its framed file, without closing
    /// the open segment or resetting the open-segment `interval` timer.
    segment_ready: Arc<tokio::sync::Notify>,
    options: Options,
    /// The host's budget of uploads, which its writer uploads within.
    uploads: Arc<Budget>,
    /// When its interval is up ([`Clock`]).
    clock: Clock,
    /// cladefs: what it runs its keeper on ([`Spawn`]).
    spawn: Spawn,
    /// The holders of its takings after the first, and the owners of what it makes: from the
    /// first taking's holder on ([`Shared::holder`]).
    holders: Mutex<Holders>,
    /// The initial taking's holder ID (`epoch == 1` when creating/forking), immutable once set.
    initial_holder: std::sync::OnceLock<u64>,
    /// cladefs: the host's keys ([`Runtime::keys`], TASK-411.3).
    keys: keys::Host,
    /// cladefs: the cell's keys, held among the host's for as long as the uploader lives.
    held: Mutex<Option<RingHold>>,
    /// cladefs: the relocation round under way, if one is ([`Shared::relocating`]): what aborts it,
    /// and what says it went, the cell it held with it, which [`Shared::run`] waits for.
    relocation:
        Mutex<Option<(futures::future::AbortHandle, futures::channel::oneshot::Receiver<()>)>>,
    /// Shared teardown token held by the main uploader task and any independent child tasks
    /// (relocation worker) so `host.uploaders` and `Stopped` only fire once every task holding
    /// the cell has dropped (board 14867, hotbed review 266 #1456).
    stop_token: std::sync::OnceLock<std::sync::Weak<RunningUploader>>,
    /// Writer-side distributed Peer WAL replicator (`Fsync::Wal`, `docs/design/peer-wal.md`).
    peer_wal_replicator: std::sync::OnceLock<Arc<crate::peer_wal::PeerWalReplicator>>,
    /// Serializes `flush` + outbox drain + `PeerWalReplicator::replicate` so concurrent `fsync`
    /// callers ship records in strict commit order and never ACK ahead of peer durability.
    peer_wal_send_lock: tokio::sync::Mutex<()>,
    /// True once this cell has been opened in `Fsync::Wal` mode (from either `options.fsync` or
    /// the persisted `head.level == Some(Fsync::Wal)`).
    wal_active: std::sync::atomic::AtomicBool,
    /// RAII guard keeping this persistent cell registered in `host.lease_open` from before
    /// `head::take` until after clean close uploads finish (`spec_models::host_lease`).
    lease_guard: Mutex<Option<crate::host::LeaseGuard>>,
}

/// Refcounted teardown guard for an uploader and its child tasks: decrements `host.uploaders` and
/// signals `Stopped` only when the last `Arc<RunningUploader>` drops, after the main task and all
/// relocation / fast-WAL child tasks have released `LocalCell` (board 14867, review 266 #1456).
struct RunningUploader {
    host: Option<Arc<crate::Host>>,
    stop: Arc<Stopped>,
}

impl RunningUploader {
    fn new(host: Option<Arc<crate::Host>>, stop: Arc<Stopped>) -> Self {
        if let Some(host) = &host {
            host.uploaders.send_modify(|running| *running += 1);
        }
        Self { host, stop }
    }
}

impl Drop for RunningUploader {
    fn drop(&mut self) {
        if let Some(host) = &self.host {
            host.uploaders.send_modify(|running| *running -= 1);
        }
        self.stop.say();
        fail::fail_point!("upload::stopped");
    }
}

/// Upgrades `stop_token` to a strong `Arc<RunningUploader>` for the duration of an offloaded
/// `Body::read` closure so `Stopped` / `Uploader::close` / `DirHold` release cannot complete while
/// a detached `spawn_blocking` thread is still reading local cell files or seeding `part-cache`
/// (board 17253). Stored as `Weak` inside `Body` so unread queued bodies never form a reference
/// cycle with `Writer::pending`.
fn hold_running_for_body(
    stop_token: &Option<std::sync::Weak<RunningUploader>>,
) -> std::io::Result<Option<Arc<RunningUploader>>> {
    match stop_token {
        Some(weak) => match weak.upgrade() {
            Some(running) => Ok(Some(running)),
            None => Err(std::io::Error::other("the uploader stopped")),
        },
        None => Ok(None),
    }
}

/// Wraps the main uploader task so `future` drops before abnormal-exit notification (`aborted`) and
/// before `_running` drops its `Arc<RunningUploader>` (board 14867, reviews 261/264/266).
struct Guarded<D: Dir> {
    future: Option<BoxFuture<'static, ()>>,
    shared: std::sync::Weak<Shared<D, ObjectBucket>>,
    completed: bool,
    _running: Arc<RunningUploader>,
}

impl<D: Dir> std::future::Future for Guarded<D> {
    type Output = ();
    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        let ready = self.future.as_mut().expect("polled after drop").as_mut().poll(cx);
        if ready.is_ready() {
            self.completed = true;
        }
        ready
    }
}

impl<D: Dir> Drop for Guarded<D> {
    fn drop(&mut self) {
        // Drop the task future (owning `recovering`, `started`, `uploader`) first, then publish
        // terminal failure & abort child tasks if destroyed abnormally before normal exit.
        drop(self.future.take());
        if !self.completed
            && let Some(shared) = self.shared.upgrade()
        {
            shared.aborted();
        }
    }
}

/// Wraps an independent child task (such as a relocation round) so its future (holding
/// `Arc<LocalCell>`) always drops before its `Arc<RunningUploader>` token (review 266 #1456).
struct ChildGuard {
    future: BoxFuture<'static, ()>,
    _running: Option<Arc<RunningUploader>>,
}

impl std::future::Future for ChildGuard {
    type Output = ();
    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        self.future.as_mut().poll(cx)
    }
}

/// The holders an uploader's takings of its cell's head after the first take, and the owners of
/// what it makes, each to differ from every other taking's or maker's: a sequence the first
/// taking's holder, which its caller drew, seeds (SplitMix64, a bijection of its state, which steps
/// by an odd constant), as unlikely to meet another's as a draw of their own; and the same in a
/// run of a seed of the simulation as in the next, whose seed draws the first (TASK-380).
#[derive(Default)]
struct Holders(u64);

impl Holders {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

/// What an uploader's interval runs out on: a sleep of the host's runtime's, or, in the
/// simulation, of its scheduler's, which says when each runs out (TASK-88).
pub type Clock = Arc<dyn Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync>;

/// cladefs: what an uploader runs a task of its own beside it on, its keeper of a replicated cell's
/// configuration ([`Shared::keep`]): the host's runtime, or, in the simulation, its scheduler,
/// which polls it as a seed says (TASK-680).
pub(crate) type Spawn = Arc<dyn Fn(BoxFuture<'static, ()>) + Send + Sync>;

// sync host_fs: synchronous Dir and Body callers use this adapter to yield the runtime worker.
pub use host_fs::blocking;

/// cladefs: what a commit stalled behind object storage waits for, said as it stalls: the bytes and
/// the commits not uploaded, and the oldest's age, which a slow upload shows (TASK-92.52).
fn stalled(pending: u64, commits: u64, oldest: Option<Duration>) -> String {
    let oldest = oldest.map_or("none seen yet".to_owned(), |age| {
        format!("the oldest seen {} ms ago", age.as_millis())
    });
    format!(
        "cladefs: commits wait for object storage, the cell past its share of a disk under \
         pressure: {pending} bytes and {commits} commits not uploaded, {oldest}"
    )
}

/// What a wait on the uploader waits for ([`Shared::ask`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Awaited {
    /// The commits up to this epoch uploaded and acknowledged by the bucket: a commit's durability,
    /// which uploading failing later takes nothing from, the record of that acknowledgement on the
    /// cell's disk among it (board 16616: the user's decision, 2026-12-06). That record, two fsyncs
    /// on a host's disk, follows: before, a waiter waited for it too, seconds on a loaded disk.
    Uploaded(u64),
    /// The cell within its lag bound ([`Shared::within_lag`]), for a commit made since: refused
    /// once uploading failed, as no commit made since is its cell's (TASK-550).
    Lag,
}

/// cladefs: that a cell's directory and its bucket held every commit of its up to `through`, the
/// last, as its head was of `epoch` ([`crate::Host::whole_through`]).
#[derive(Clone, Copy)]
struct WholeLog {
    through: u64,
    epoch: u64,
}

/// How much work a closing uploader may leave to its successor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseRequest {
    /// The next writer can replay the local log.
    Reopen,
    /// Deletion can be cancelled. Finish uploading commits even if nobody reopens.
    Delete,
    /// The hand-over the cell is closed for takes the local log along.
    HandOver,
    /// The daemon wants the cell to itself, to place or to move it on: a guest's writer leaves as
    /// it would with nobody waiting, and what uploads for no guest steps aside.
    StepAside,
}

/// What the uploader does on its cell's disk, which may refuse it for a while.
#[derive(Clone, Copy, Debug)]
enum Step {
    /// Taking the cell's closed segments, its commits made local and its open segment closed first
    /// ([`Shared::gather`]): no commit after them is uploaded before.
    Gathering,
    /// Recording what the bucket acknowledged ([`Shared::acknowledge_pending`]), which lets the
    /// cell's write-ahead log go: uploads go on without.
    Recording,
}

/// How the cell's disk refused a step of the uploader's, each time it tried since the disk last took
/// it. Tried until the disk does, or the uploader stops: a disk works again, and an uploader ended
/// takes with it the commits its cell was answered for (boards 15015, 19855).
#[derive(Default)]
struct Refusals {
    /// How often in a row.
    times: u32,
    /// How many of them with `EIO`.
    eio: u32,
    /// Its last error, once it refused the step with `EIO` for so long that nothing says when it
    /// ends: what waits for the step fails with it meanwhile, rather than hang on a dead disk (board
    /// 5359). A full disk's waits go on, as uploads are what makes room.
    overdue: Option<Failure>,
}

/// An object to upload that the cell's disk goes on failing to read.
struct Unreadable {
    /// The last commit that can be acknowledged without it: none after is, until it is read.
    after: u64,
    /// Which of [`Progress::unread`] its last failure was, how many of them were its, and how it
    /// failed.
    last: u64,
    times: u64,
    why: Failure,
}

/// The reads of a segment for its upload, as the bucket's writer asks about those that fail
/// (board 19948): tried until the disk works, or the uploader stops, which then gives up on them as
/// soon as it has tried as often as it does on a disk that fails ([`MAX_LOCAL_EIO_RETRIES`]), so that
/// its cell closes. What waits for a commit it holds up is told of each try that fails once the disk
/// has failed for so long, as by [`Refusals::overdue`].
struct ReadsSegment<D: Dir, B: bucket_cell::Bucket> {
    shared: std::sync::Weak<Shared<D, B>>,
    /// The last commit that the segments before it end.
    after: u64,
}

impl<D: Dir, B: bucket_cell::Bucket> bucket_cell::Reading for ReadsSegment<D, B> {
    fn goes_on(&self, unread: &bucket_cell::Unread<'_>) -> bool {
        let Some(shared) = self.shared.upgrade() else { return false };
        {
            let mut progress = shared.progress();
            if (progress.stop || progress.failed.is_some()) && unread.times > MAX_LOCAL_EIO_RETRIES
            {
                return false;
            }
            // A shortage is waited out, as by all else.
            if unread.error.raw_os_error() != Some(libc::EIO)
                || unread.eio <= bucket_cell::MAX_BODY_EIO_RETRIES
            {
                return true;
            }
            let error = std::io::Error::from_raw_os_error(libc::EIO);
            let why = Failure::local(error, format!("reading {} for its upload", unread.key));
            progress.unread += 1;
            let last = progress.unread;
            let times = progress.unreadable.get(unread.key).map_or(0, |before| before.times) + 1;
            let unreadable = Unreadable { after: self.after, last, times, why };
            progress.unreadable.insert(unread.key.to_owned(), unreadable);
        }
        shared.changed.notify(usize::MAX);
        true
    }

    fn read(&self, key: &str) {
        if let Some(shared) = self.shared.upgrade() {
            shared.progress().unreadable.remove(key);
        }
    }
}

impl Progress {
    /// How the disk failed a read that `awaited` waits for, since there were `unread` such failures.
    fn unread_since(&self, unread: u64, awaited: Awaited) -> Option<Failure> {
        let holds_up = |unreadable: &&Unreadable| {
            let waits = match awaited {
                Awaited::Uploaded(epoch) => unreadable.after < epoch,
                Awaited::Lag => true,
            };
            waits && unreadable.last > unread
        };
        self.unreadable.values().find(holds_up).map(|unreadable| unreadable.why.clone())
    }

    fn refusals(&mut self, step: Step) -> &mut Refusals {
        match step {
            Step::Gathering => &mut self.gathering,
            Step::Recording => &mut self.recording,
        }
    }
}

#[derive(Default)]
struct Progress {
    /// The last epoch whose acknowledgement the cell recorded on its disk, its write-ahead log let
    /// go of up to it: what local WAL release and the lag's bytes (`pending_bytes`) go by.
    recorded: u64,
    /// The last epoch the bucket acknowledged (`>= recorded`, board 15110): what a commit's
    /// upload waits for ([`Awaited::Uploaded`], board 16616), `UploadStatus::uploaded`, and
    /// `oldest_pending` (board 16774) go by.
    head_acknowledged: u64,
    /// Why uploading stopped, if it did: set by [`Shared::end`] alone.
    failed: Option<Failure>,
    /// How the cell's disk refuses what the uploader does on it, by step ([`Shared::refused`]).
    gathering: Refusals,
    recording: Refusals,
    /// How often it refused one that no upload goes on without, each time once it was
    /// [`Refusals::overdue`].
    held_up: u64,
    /// The objects to upload that the disk has failed to read for about a minute, by their keys, until
    /// it reads them ([`ReadsSegment`]).
    unreadable: BTreeMap<String, Unreadable>,
    /// How often it failed to, for any of them.
    unread: u64,
    /// Whether uploads wait for the recording, as many as may be go unrecorded
    /// ([`MAX_UNRECORDED_SEGMENTS`]).
    uploads_wait_for_records: bool,
    /// Whether a commit waits to be uploaded: the next batch goes now.
    wanted: bool,
    /// How many commits waited for the lag to shrink.
    stalls: u64,
    /// The lowest sequence number the guest may mint: its writer's epoch's range (doc-7).
    next_sequence: u64,
    stop: bool,
    /// Whether, stopping, it stops at once: uploading nothing more, its uploads in flight given up
    /// on, no checkpoint written ([`Uploader::cut_short`]).
    cut: bool,
    /// Whether what it leaves not uploaded is a hand-over's to see to ([`CloseRequest::HandOver`]).
    handed_over: bool,
    skip_close_checkpoint: bool,
    /// The writer's taking of the cell's head, once it took it.
    taking: Option<Taking>,
    /// The epoch of the cell's last commit the bucket held as its writer took it.
    in_bucket: u64,
    /// Since when the cell's commits not uploaded wait, as the uploader saw them.
    ages: Ages,
}

/// cladefs: a cell's versions ([`Remote::versions`], TASK-476), by their commits' levels.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Versions {
    /// Those its cell's head names, uploaded, oldest first.
    pub uploaded: Vec<bucket_cell::layout::Version>,
    /// Those its commits cut that the head names not yet, local, by their commits' numbers.
    pub local: Vec<(u64, bucket_cell::layout::NewVersion)>,
}

impl Versions {
    /// Combines the versions the head names, `uploaded`, with those its commits cut that it names
    /// not yet.
    pub(crate) fn combine(
        uploaded: Vec<bucket_cell::layout::Version>,
        local: Vec<(u64, bucket_cell::layout::NewVersion)>,
    ) -> Versions {
        let local = (local.into_iter())
            .filter(|(_, cut)| uploaded.iter().all(|version| version.id != cut.id))
            .collect();
        Versions { uploaded, local }
    }
}

/// A writer's taking of its cell's head: with the fencing token it took it with, of the epoch,
/// and when.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Taking {
    /// The fencing token it was taken with: the epoch of its cell's taking by this placement
    /// (`bucket_cell::cell::Held::epoch`, TASK-364).
    pub token: u64,
    /// Its epoch: one more than the taking's before.
    pub epoch: u64,
    /// When the writer took it.
    pub taken: SystemTime,
}

/// What a cell's uploader has done, and has left to do (TASK-50.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadStatus {
    /// Its writer's taking of its cell's head, once taken.
    pub taking: Option<Taking>,
    /// The epoch of the cell's latest commit acknowledged in the bucket (`head_acknowledged`,
    /// board 16616, board 16774).
    pub uploaded: u64,
    /// The epoch of the latest commit whose acknowledgement the cell recorded, what its write-ahead
    /// log held up to it released: behind `uploaded` for as long as the cell's disk takes.
    pub released: u64,
    /// The bytes of its write-ahead log not yet recorded as acknowledged on the cell's local disk.
    pub pending_bytes: u64,
    /// When the uploader first saw the oldest commit not yet uploaded, if one is not: within its
    /// interval of when the commit was made.
    pub oldest_pending: Option<SystemTime>,
    /// How many commits waited for the lag to shrink ([`Uploader::stalls`]).
    pub stalls: u64,
    /// Effective fsync durability level for guest commits on this cell (`Fsync::Ordered` or
    /// `Fsync::Wal`).
    pub fsync: bucket_cell::layout::Fsync,
    /// Peer WAL backup boot ID (or legacy UUIDv7) currently recorded in `<C>head.wal_peer`, if any.
    pub wal: Option<bucket_cell::layout::WalId>,
}

impl Progress {
    /// The cell's latest commit, as last observed ([`Shared::observe`]).
    fn latest(&self) -> u64 {
        self.ages.latest().unwrap_or(self.head_acknowledged)
    }

    /// Notes the cell's commits through `epoch` acknowledged in the bucket head, clearing their
    /// unuploaded age entries so `upload_oldest_pending_seconds` reflects only commits not yet
    /// acknowledged in the bucket (board 16616, board 16774).
    fn head_acknowledged_through(&mut self, epoch: u64) {
        self.head_acknowledged = self.head_acknowledged.max(epoch);
        self.ages.uploaded_through(self.head_acknowledged);
    }

    /// Notes the cell's commits through `epoch` acknowledged, and the acknowledgement recorded.
    fn recorded_through(&mut self, epoch: u64) {
        self.head_acknowledged_through(epoch);
        self.recorded = self.recorded.max(epoch);
    }
}

impl<D: Dir> Uploader<D> {
    /// The cell.
    fn cell(&self) -> &Arc<LocalCell<D>> {
        self.shared.cell()
    }

    /// Returns once the commits up to `epoch` are uploaded and acknowledged by the bucket
    /// ([`Awaited::Uploaded`]): a future, which holds no thread while it waits, as for a sync that
    /// object storage keeps waiting (TASK-43.6).
    pub fn uploaded(
        &self,
        epoch: u64,
    ) -> impl std::future::Future<Output = Result<(), Failure>> + Send + use<D> {
        let uploaded = self.awaiting(self.waiting_uploaded(epoch));
        let shared = self.shared.clone();
        async move {
            // Settle any deferred local cell directory (board 7420) so a cell acknowledged synced
            // or uploaded at rest is durable locally even when `head_acknowledged >= epoch`.
            shared.cell().settle_deferred().await.map_err(|err| Failure::Local(Arc::new(err)))?;
            uploaded.await
        }
    }

    /// Synchronously clears `<C>head.wal_peer = None` and drops the backup peer after an explicit
    /// `Uploader::uploaded` / `SyncCell` barrier once cold storage has acknowledged all commits.
    pub fn detach_wal_if_caught_up(
        &self,
    ) -> impl std::future::Future<Output = Result<(), Failure>> + Send + use<D> {
        let shared = self.shared.clone();
        async move { shared.detach_wal_if_caught_up().await }
    }

    /// What waiting for the commits up to `epoch` uploaded waits for, if they aren't, their
    /// upload asked for.
    fn waiting_uploaded(&self, epoch: u64) -> Result<Option<Awaited>, Failure> {
        let awaited = Awaited::Uploaded(epoch);
        Ok((!self.shared.ask(awaited)?).then_some(awaited))
    }

    /// cladefs: returns once what `waiting` says is there, if anything, holding no thread while it
    /// waits ([`Shared::wait`], TASK-685.3).
    fn awaiting(
        &self,
        waiting: Result<Option<Awaited>, Failure>,
    ) -> impl std::future::Future<Output = Result<(), Failure>> + Send + use<D> {
        let shared = self.shared.clone();
        async move {
            match waiting? {
                Some(awaited) => shared.wait(awaited).await,
                None => Ok(()),
            }
        }
    }

    /// The epoch of the cell's latest commit uploaded and acknowledged, the acknowledgement recorded
    /// on the cell's disk, as the uploader says, whether or not it stopped: behind what
    /// [`Uploader::uploaded`] tells its waiters, the bucket's acknowledgement (board 16616).
    pub fn last_uploaded(&self) -> u64 {
        self.shared.last_uploaded()
    }

    /// cladefs: returns once the cell recorded the acknowledgement of the commits up to `epoch`
    /// ([`Uploader::last_uploaded`]), or the uploader failed: what a test reading where the cell
    /// holds their extents waits for, behind [`Uploader::uploaded`] (board 16616).
    #[cfg(test)]
    pub(crate) async fn recorded(&self, epoch: u64) -> Result<(), Failure> {
        let shared = &self.shared;
        loop {
            let changed = shared.changed.listen();
            {
                let progress = shared.progress();
                if progress.recorded >= epoch {
                    return Ok(());
                }
                if let Some(failed) = progress.failed.clone() {
                    return Err(failed);
                }
            }
            changed.await;
        }
    }

    /// What the uploader has done, and has left to do.
    pub fn status(&self) -> Result<UploadStatus, Failure> {
        let shared = &self.shared;
        shared.observe()?;
        let pending_bytes = self.cell().wal_bytes()?;
        let progress = shared.progress();
        Ok(UploadStatus {
            taking: progress.taking,
            uploaded: progress.head_acknowledged,
            released: progress.recorded,
            pending_bytes,
            oldest_pending: progress.ages.oldest(),
            stalls: progress.stalls,
            fsync: if self.waits_for_wal() {
                bucket_cell::layout::Fsync::Wal
            } else {
                bucket_cell::layout::Fsync::Ordered
            },
            wal: self.wal_peer().map(|peer| peer.incarnation),
        })
    }

    /// Non-blocking check for whether the cell is within its lag bound (returns `Err` immediately
    /// on terminal uploader or cell failure, `Ok(true)` if no wait is needed, `Ok(false)` if the
    /// caller should await [`Uploader::lag`]). Does not increment the stall counter.
    pub fn is_within_lag(&self) -> Result<bool, Failure> {
        let progress = self.shared.progress();
        match self.shared.reached(&progress, Awaited::Lag) {
            Some(Ok(())) => Ok(true),
            Some(Err(err)) => Err(err),
            None => Ok(false),
        }
    }

    /// cladefs: returns once the cell is within its lag bound: a future, which holds no thread
    /// while it waits (TASK-685.3).
    pub fn lag(&self) -> impl std::future::Future<Output = Result<(), Failure>> + Send + use<D> {
        self.awaiting(self.waiting_lag())
    }

    /// cladefs: what waiting for the cell within its lag bound waits for, if it isn't, a stall
    /// counted ([`Uploader::lag`]).
    fn waiting_lag(&self) -> Result<Option<Awaited>, Failure> {
        Ok((!self.shared.ask(Awaited::Lag)?).then_some(Awaited::Lag))
    }

    /// Makes the fork of the version the cell is at to `child` (`lifecycle::fork_version`): its
    /// head, which fails if the version was dropped ([`Failure::VersionDropped`]), and, for a child
    /// of another cell, the checkpoint at the version, sealed under the version's cell's keys
    /// (TASK-476).
    ///
    /// cladefs: the child's head made with the keys `inheriting` gives ([`Uploader::inheriting`]):
    /// a KEK from the host's pool, its DEK and those it inherits, rewrapped under that KEK
    /// (TASK-411.4). Failing, the fork fails, which its host deletes. It says what it left of the
    /// child's head to the child's cell's first opening here ([`Learned`], TASK-449).
    pub async fn forked(&self, child: Child, inheriting: keys::Inheriting) -> Result<(), Failure> {
        self.version_source()?.forked(child, inheriting).await
    }

    /// cladefs: forks the version the cell is at to `child`, an ephemeral cell kept where `on` says
    /// alone (doc-25, TASK-698.3): its reference written in the bucket
    /// before the cell's head is read, which must name the version still
    /// (`lifecycle::fork_ephemeral`); then what `inheriting` gives it, its keys, kept in its local
    /// checkpoint, which it returns, its state the version's. Fails as [`Uploader::forked`] does.
    pub async fn forked_ephemeral(
        &self,
        child: Child,
        kind: bucket_cell::cell::Kind,
        inheriting: keys::Inheriting,
        on: bucket_cell::lifecycle::OnHost,
    ) -> Result<(crate::LocalCheckpoint, Arc<Ring>), Failure> {
        self.version_source()?.forked_ephemeral(child, kind, inheriting, on).await
    }

    /// cladefs: what a fork of the cell to `child` gives its child, asked for before anything of
    /// the fork is made, its commit or its head, so that a fork refused makes nothing (TASK-411.4):
    /// the cell's keys, which it inherits, and a KEK for the child's cell from the host's pool.
    /// Refused if the host's KMS last heard a tenant of theirs revoked or destroyed, or as the KMS
    /// refuses a KEK (`keys::inheriting`). No KMS call is made with the pool not empty.
    pub async fn inheriting(&self, child: Child) -> Result<keys::Inheriting, Failure> {
        if self.shared.at_version.get().is_some() {
            return self.version_source()?.inheriting(child).await;
        }
        let source = self.cell().keys();
        Ok(keys::inheriting(&self.shared.keys.kms, source, child).await?)
    }

    /// Returns a [`VersionSource`] sharing this at-version uploader's recovered cut and required
    /// [`VersionHold`]. Fails if this uploader is not at a version or has already stopped.
    pub fn version_source(&self) -> Result<VersionSource, Failure> {
        let at = self
            .shared
            .at_version
            .get()
            .cloned()
            .ok_or_else(|| Failure::msg("a fork is of a cell at a version"))?;
        let hold = self
            .shared
            .version_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| Failure::msg("the uploader stopped"))?;
        Ok(VersionSource { at, bucket: self.bucket.clone(), keys: self.shared.keys.clone(), hold })
    }

    /// Whether an expiring reader pin held by this at-version open has expired or been reaped
    /// (`ESTALE`).
    pub fn is_pin_lost(&self) -> bool {
        self.shared
            .version_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(VersionHold::is_lost)
    }

    /// Bucket key of the expiring reader pin held by this at-version uploader, if any.
    pub fn version_pin_key(&self) -> Option<String> {
        self.shared
            .version_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(|hold| hold.pin_key().map(str::to_owned))
    }

    /// Deletes `child` in object storage, a fork of the version the cell is at that
    /// [`Uploader::forked`] failed to make: its record may land after all, a dead host's, which
    /// would keep what it inherited for ever, no cell holding it. Only a cell the fork made is
    /// deleted, its record naming the fork's owner: one of another's, which took the child's ID, is
    /// left as it is (TASK-79.82). It is deleted as the host's placement (`Options::token`).
    pub async fn unfork(&self, child: Child) -> Result<(), Failure> {
        let (holder, token) = (self.shared.holder(), self.shared.options.token);
        let deleting =
            lifecycle::delete_fork(&*self.bucket, child.cell, child.owner, (holder, token));
        if !deleting.await? {
            log::warn!(
                "cladefs: leaving cell {} in object storage, another's: a fork to its ID failed \
                 here",
                child.cell
            );
        }
        Ok(())
    }

    /// cladefs: active storage format ratchet version known to this uploader's writer for the
    /// cell's owning bucket, if this uploader holds a writer (doc-28, board 15200).
    pub fn storage(&self) -> Option<u32> {
        self.shared.writer().map(|writer| writer.storage())
    }

    /// cladefs: the cell's versions (doc-18, TASK-476): those its cell's head names, uploaded,
    /// as its writer last swapped it, oldest first; then those its commits cut that the head names
    /// not yet, local, each by its commit's number, which [`Remote::uploaded`] waits for. None of a
    /// version's or a cell at a version, which has no writer. Never waits: neither for the bucket
    /// nor for a change of the head under way (board 17463).
    pub fn versions(&self) -> Versions {
        loop {
            let before = self.shared.head_acknowledged();
            let uploaded = match self.shared.writer() {
                Some(writer) => writer.versions(),
                None => Vec::new(),
            };
            // Sample local cuts BEFORE the final watermark check so a concurrent reader cannot
            // prune `cuts` under a newer watermark between validation and sampling (review 318
            // #1839, review 319 #1850).
            let local = self.cell().local_versions(before);
            let after = self.shared.head_acknowledged();
            if before == after {
                return Versions::combine(uploaded, local);
            }
        }
    }

    /// cladefs: [`Uploader::versions`], unless its writer's head is changing this instant or its
    /// acknowledgements moved on while read: what a test reads without awaiting, its daemon's
    /// state taken at one instant (board 15001).
    #[cfg(madsim)]
    pub fn try_versions(&self) -> Option<Versions> {
        let before = self.shared.head_acknowledged();
        let uploaded = match self.shared.writer() {
            Some(writer) => writer.try_versions()?,
            None => Vec::new(),
        };
        let local = self.cell().local_versions(before);
        let after = self.shared.head_acknowledged();
        if before != after {
            return None;
        }
        Some(Versions::combine(uploaded, local))
    }

    /// cladefs: drops the versions `ids` names, uploaded or local: an epoch state is written and
    /// acknowledged naming them no more, and no acknowledgement names those local
    /// (`Writer::drop_versions`, TASK-476). Fails with no writer, of a version's or a cell at a
    /// version.
    ///
    /// A local version's drop is known to this writer alone, in memory, while its cut stays in its
    /// segment's footer on disk, which a close cut short, or a restart, leaves for the next writer
    /// to upload and name, its `keep_last` run too. So its drop returns once that segment is
    /// uploaded, acknowledged by this writer, naming it not: durable in the head, what any later
    /// opening goes by (board 14747).
    ///
    /// One the head names not, nor this cell as local, may be one a drop under way forgot, or one
    /// a drop cut short did, which waits for its upload: this drop then waits for every commit so
    /// far to upload, so that it never returns before the drop it repeats is durable (Codex's
    /// review, hotbed review 212). One never made waits as much.
    pub async fn drop_versions(&self, ids: &BTreeSet<u64>) -> Result<(), Failure> {
        failing!("upload::drop_versions");
        let writer = self
            .shared
            .writer_or_failed()?
            .ok_or_else(|| Failure::msg("no writer: no versions"))?;
        let named: BTreeSet<u64> = writer.versions().iter().map(|version| version.id).collect();
        let local = (self.cell().local_versions(self.shared.head_acknowledged()).into_iter())
            .filter(|(_, cut)| ids.contains(&cut.id))
            .map(|(commit, _)| commit)
            .max();
        let unknown = ids.iter().any(|id| !named.contains(id))
            && local.is_none()
            && self.last_uploaded() < self.cell().last_commit()?;
        let through = match local {
            Some(commit) => Some(commit),
            None if unknown => Some(self.cell().last_commit()?),
            None => None,
        };
        // Record the drop on the bucket writer and wait for any local version's segment to be
        // uploaded and acknowledged before forgetting it from local memory so a failed drop never
        // diverges from what a reopened daemon computes from disk (board 15110).
        writer.drop_versions(ids).await?;
        if let Some(commit) = through {
            self.uploaded(commit).await?;
        }
        self.cell().forget_versions(ids);
        Ok(())
    }

    /// cladefs: shares the uploaded version `id`, if `shared`, or no longer: other tenants' cells
    /// may restore it while it is (`Writer::share_version`, TASK-476).
    pub async fn share_version(&self, id: u64, shared: bool) -> Result<(), Failure> {
        let writer = self
            .shared
            .writer_or_failed()?
            .ok_or_else(|| Failure::msg("no writer: no versions"))?;
        Ok(writer.share_version(id, shared).await?)
    }

    /// Whether it is a cell at a version: nothing it does goes to object storage but its
    /// forks' records.
    pub fn at_version_origin(&self) -> Option<Origin> {
        self.shared.at_version.get().map(|at| at.origin)
    }

    /// cladefs: of the cell of a fork of a version, once its writer took the cell, the version
    /// and its keys ([`Forked`], TASK-702.2); none of another cell's, or at a version.
    pub fn forked_from(&self) -> Option<Forked> {
        let writer = self.shared.writer()?;
        let origin = writer.taken().head.origin()?;
        Some(Forked { origin, ring: writer.keys().clone() })
    }

    /// Whether its cell is at a version, which nothing writes (TASK-476).
    pub fn is_at_version(&self) -> bool {
        self.shared.at_version.get().is_some()
    }

    /// The lowest sequence number the cell's guest may mint extents' IDs from, which the writer's
    /// epoch gives: no writer of the cell before minted from there.
    pub fn next_sequence(&self) -> u64 {
        self.shared.next_sequence()
    }

    /// The bucket the cell is kept in.
    pub fn bucket(&self) -> &ObjectBucket {
        &self.bucket
    }

    /// The initial taking's holder ID (used to bind post-fork/post-create failure retirement to
    /// this opener's exact take; review 444 #2812/#2813).
    pub fn initial_holder(&self) -> Option<u64> {
        self.shared.initial_holder.get().copied()
    }

    /// What it keeps the cell as.
    pub fn options(&self) -> &Options {
        &self.shared.options
    }

    /// How many commits waited for the lag to shrink.
    pub fn stalls(&self) -> u64 {
        self.shared.progress().stalls
    }

    /// Why uploading stopped, if it did: the open cell's commits are the cell's no more.
    pub fn failed(&self) -> Option<Failure> {
        self.shared.failed()
    }

    /// Returns whether guest `fsync` commits on this cell wait for durable EBS/PVC local flush
    /// + `Record::wal` volume attachment (`Fsync::Wal`, boards 16717, 17308) instead of waiting
    /// for cold object storage upload.
    pub fn waits_for_wal(&self) -> bool {
        self.shared.waits_for_wal()
    }

    /// The writer that took the head, even after its last upload detached the WAL.
    pub fn writer_epoch(&self) -> Option<u64> {
        self.shared.writer().map(|writer| writer.epoch())
    }

    /// Returns the backup peer currently attached to this cell's bucket head, if any.
    pub fn wal_peer(&self) -> Option<bucket_cell::layout::WalPeer> {
        self.shared
            .peer_wal_replicator
            .get()
            .and_then(|r| r.attached_peer())
            .or_else(|| self.shared.writer().and_then(|w| w.wal_peer()))
    }

    /// Makes all local commits up through `through` durable via the distributed Peer WAL
    /// (or cold object storage if no backup peer is attached) before returning.
    ///
    /// Boxed so awaiting durability from `OpenCell::commit_*` keeps `cladefsd::server`'s request
    /// future under the 4 KiB TASK-707 size cap.
    pub fn make_wal_durable(&self, through: u64) -> BoxFuture<'static, Result<(), Failure>> {
        let shared = self.shared.clone();
        async move {
            let kept = shared.kept_from_upload(through);
            futures::pin_mut!(kept);
            let durable = shared.make_wal_durable_inner(through);
            futures::pin_mut!(durable);
            // Dropped so, as with its caller, it leaves a commit that no backup peer may have: those
            // after it don't join what a peer has, and wait for the bucket.
            match futures::future::select(durable, kept).await {
                futures::future::Either::Left((durable, _)) => durable,
                futures::future::Either::Right((why, _)) => Err(why),
            }
        }
        .boxed()
    }

    /// What has the uploader, once it stops, or as it is stopping, stop at once (TASK-216): as a
    /// writer opening the cell again here waits for it, which the cell's write-ahead log keeps
    /// what it hadn't uploaded for, and whose opening uploads it. Stopped so, its uploads in flight
    /// are given up on, as a crashed host's are, landing or not, and its writer writes no
    /// checkpoint. Its uploader gone, it does nothing. Stopping as dropping it does otherwise, it
    /// uploads all its cell made durable first, which takes as long as the bucket takes.
    pub fn cut_short(&self) -> impl Fn() + Send + Sync + 'static {
        let hurry = self.hurry_close();
        move || hurry(CloseRequest::Reopen)
    }

    /// Deletion needs no final checkpoint, but may still fail or lose its caller.
    /// Only a reopening writer may interrupt the upload of durable commits.
    pub fn hurry_close(&self) -> impl Fn(CloseRequest) + Send + Sync + 'static {
        let shared = Arc::downgrade(&self.shared);
        move |request| {
            let Some(shared) = shared.upgrade() else { return };
            match request {
                CloseRequest::Reopen => shared.progress().cut = true,
                CloseRequest::Delete => shared.progress().skip_close_checkpoint = true,
                CloseRequest::HandOver => {
                    let mut progress = shared.progress();
                    (progress.cut, progress.handed_over) = (true, true);
                }
                CloseRequest::StepAside => return,
            }
            shared.wake.notify_one();
        }
    }
}

impl<D: Dir> Uploader<D> {
    /// cladefs: stops it, as dropping it does, and returns once it stopped: its cell's open segment
    /// closed, if its cell is open still, what the cell made durable uploaded, and nothing of it
    /// holding the cell open, which may be opened again at once (TASK-685.3). Holds no thread
    /// while it waits, as the daemon closes its cells: dropping it, unclosed, blocks, unless its
    /// task stopped already.
    pub async fn close(mut self) {
        self.shared.stop();
        if let Some(stopped) = self.stopped.take() {
            stopped.stopped().await;
        }
    }

    /// cladefs: stops it, as [`Uploader::close`] does, and returns once it stopped, for an owner
    /// that holds it shared: dropped after, it waits for nothing (board 5614).
    pub async fn stop(&self) {
        self.shared.stop();
        if let Some(stopped) = &self.stopped {
            stopped.stopped().await;
        }
    }
}

impl<D: Dir> Drop for Uploader<D> {
    fn drop(&mut self) {
        self.shared.stop();
        // cladefs: its host dying, killed, as a simulated host is, nothing waits: its task went
        // with it (doc-24). Or killed since, its drop coming after the host started again
        // (`node_local::Incarnation`, board 14567).
        if self.incarnation.is_gone() {
            return;
        }
        let Some(stopped) = self.stopped.take() else { return };
        // cladefs: dropped unclosed, its stop waited for here: at once, if its task stopped
        // already; or blocking the dropping thread, an outermost entry's, while its task stops
        // (board 2946).
        let mut stopping = std::pin::pin!(stopped.stopped());
        let waker = std::task::Waker::noop();
        if let Poll::Pending = stopping.as_mut().poll(&mut std::task::Context::from_waker(waker)) {
            crate::blocks!(
                "an uploader dropped unclosed, waiting for it to stop (Uploader::close)"
            );
            crate::sync::block_on(stopping);
        }
    }
}

/// cladefs: its disk under pressure urges it: it closes its cell's open segment at its next
/// gather, whatever its guest is doing, and uploads it, so that what it held leaves the disk.
impl<D: Dir, B: bucket_cell::Bucket> bucket_cell::host_disk::Urge for Shared<D, B> {
    fn urge(&self) {
        self.progress().wanted = true;
        self.wake.notify_one();
    }

    fn reweighed(&self) {
        self.changed.notify(usize::MAX);
    }
}

mod gather;

// BUGGIFY hashes the source path and line to choose active sites for each seed.
// Keep the pre-split upload.rs identities (board 17558), including separate
// draws for the two events that can start a checkpoint.
fn upload_site(original_line: u32, probability: f64) -> bool {
    bucket_cell::buggify::fires(file!(), original_line, probability)
}

/// Work polled beside segment uploads. Futures are declared in cancellation order
/// (the reverse of the uploader's original local declarations).
#[derive(Default)]
struct Slots {
    acknowledged_segments: u64,
    checkpointed: u64,
    /// The commit through which the bucket's acknowledgements go at once, uncoalesced: the latest
    /// when a waiter last asked, or the window's last when it was last half full. A commit, not a
    /// flag: its segment may still be framing, neither uploading nor acknowledged, as an earlier
    /// one's acknowledgement ends (board 19944).
    ack_through: u64,
    /// Whether the bucket is yet to acknowledge `ack_through`, as of the turn's start.
    ack_urgent: bool,
    ack_wait: Option<BoxFuture<'static, ()>>,
    ack_wanted: bool,
    open_host_work: Option<BoxFuture<'static, Result<bool, bucket_cell::Error>>>,
    state_work: Option<BoxFuture<'static, Result<(), bucket_cell::Error>>>,
    checkpoint_work: Option<BoxFuture<'static, ()>>,
    ack_work: Option<BoxFuture<'static, Result<Option<u64>, bucket_cell::Error>>>,
}

impl Slots {
    fn poll(
        &mut self,
        cx: &mut std::task::Context<'_>,
        in_flight: &mut InFlight,
    ) -> Poll<Happened> {
        if let Some(work) = self.ack_work.as_mut()
            && let Poll::Ready(done) = work.poll_unpin(cx)
        {
            return Poll::Ready(Happened::Acknowledged(done));
        }
        if let Some(work) = self.checkpoint_work.as_mut()
            && let Poll::Ready(()) = work.poll_unpin(cx)
        {
            return Poll::Ready(Happened::Checkpointed);
        }
        if let Some(work) = self.state_work.as_mut()
            && let Poll::Ready(done) = work.poll_unpin(cx)
        {
            return Poll::Ready(Happened::StateWritten(done));
        }
        if let Some(work) = self.open_host_work.as_mut()
            && let Poll::Ready(done) = work.poll_unpin(cx)
        {
            return Poll::Ready(Happened::OpenHostEnsured(done));
        }
        if let Poll::Ready(Some(uploaded)) = in_flight.poll_next(cx) {
            return Poll::Ready(Happened::Uploaded(uploaded));
        }
        if let Some(wait) = self.ack_wait.as_mut()
            && let Poll::Ready(()) = wait.poll_unpin(cx)
        {
            return Poll::Ready(Happened::AckDue);
        }
        Poll::Pending
    }

    fn schedule_ack(
        &mut self,
        in_flight: &InFlight,
        clock: &Clock,
        coalesce: Duration,
        urgent: bool,
        stop: bool,
    ) {
        if in_flight.ready_to_ack() {
            self.ack_wanted = true;
            if in_flight.half_full_through().is_some() {
                self.ack_wait = None;
            } else if self.ack_wait.is_none()
                && !coalesce.is_zero()
                && !self.ack_urgent
                && !urgent
                && !stop
            {
                self.ack_wait = Some(clock(coalesce));
            }
        }
    }

    fn maybe_checkpoint(
        &mut self,
        every: u64,
        site: u32,
        stop: bool,
        start: impl FnOnce() -> BoxFuture<'static, ()>,
    ) {
        // A checkpoint every so many acknowledged segments, after the commits
        // it covers returned, running concurrently with subsequent
        // acknowledgements (board 16813). Require a positive delta so
        // `checkpoint_every == 0` never spins on an idle cell (review 947
        // #5455).
        // cladefs: BUGGIFY (doc-24, board 14567): one after any segment, as a
        // knob drawn low would have it, so that what versions alone keep, their
        // segments before the cell's checkpoint, is the collector's once they
        // are dropped (`forks_check_versions`).
        let due = self.acknowledged_segments > self.checkpointed
            && (upload_site(site, 0.3) || self.acknowledged_segments - self.checkpointed >= every);
        if due && self.checkpoint_work.is_none() && !stop {
            self.checkpointed = self.acknowledged_segments;
            self.checkpoint_work = Some(start());
        }
    }
}

/// Mutable state threaded through each turn of [`Shared::upload`]'s event loop.
struct UploadLoop {
    /// The segments uploaded, acknowledged (`slots.acknowledged_segments`), and as many
    /// acknowledged segments as were when the last checkpoint was begun (`slots.checkpointed`,
    /// board 16813).
    segments: u64,
    /// The newest segment taken that freed extents, which a clean close checkpoints unless the
    /// head's checkpoint covers it (hotbed question 535): by its number, not a flag a periodic
    /// checkpoint clears, as one begun before that segment was acknowledged covers it not
    /// (board 13938).
    freed: Option<u64>,
    in_flight: InFlight,
    /// cladefs: acknowledgements (`Writer::acknowledge`) and periodic checkpoint uploads
    /// (`Writer::checkpoint`) run in separate slots beside segment uploads: checkpoint PUTs
    /// hold no head lock while uploading and piggyback on the next state publication
    /// (`Writer::write_checkpoint`), so multi-second checkpoint uploads never stall
    /// acknowledgements or WAL release (TASK-690).
    slots: Slots,
    /// Persistent open-segment close interval timer: survives upload/ack completions so steady
    /// upload traffic never starves or resets the open-segment close cadence.
    interval_wait: Option<BoxFuture<'static, ()>>,
    /// cladefs: the relocation round under way, if one is, with what it was allowed; what the
    /// next may copy; and the keys the states the cell keeps read (doc-27, board 6214).
    relocating: Option<(u64, Round)>,
    relocate_wanted: bool,
    cleanup_wanted: bool,
    take_leftovers_wanted: bool,
    credit: relocations::Credit,
    pins: Arc<relocations::Pins>,
    /// Whether the next gather closes the cell's open segment: for a commit waiting for its
    /// upload, or a fork, or as the interval is up, or the uploader stops; and whether the cell
    /// may hold closed segments ready to upload without closing the open segment (TASK-92.15).
    /// cladefs: and whether a commit waits for it, or a fork, or the uploader stops: closing
    /// whatever it holds, not only once the guest is filling it no more (TASK-92.41).
    close: bool,
    more: bool,
    urgent: bool,
    waiting_for_framing: bool,
    waiting_for_ack_framing: bool,
    gather_retry_wait: Option<BoxFuture<'static, ()>>,
    ack_retry_wait: Option<BoxFuture<'static, ()>>,
    open_host_retry_wait: Option<BoxFuture<'static, ()>>,
}

impl UploadLoop {
    fn new<D: Dir, B: bucket_cell::Bucket>(shared: &Shared<D, B>, writer: &Writer<B>) -> Self {
        Self {
            segments: 0,
            // Seed `freed` from any uncheckpointed segment with frees replayed during takeover so
            // a clean close below `checkpoint_min_on_close` still checkpoints frees uploaded by an
            // earlier uncleanly stopped opening (board 14284).
            freed: writer.recovered_freed(),
            in_flight: InFlight::new(writer.chain().next_segment()),
            slots: Slots::default(),
            interval_wait: None,
            relocating: None,
            relocate_wanted: false,
            cleanup_wanted: false,
            take_leftovers_wanted: writer.has_take_leftovers(),
            credit: relocations::Credit::default(),
            pins: Arc::new(relocations::Pins::default()),
            close: false,
            more: shared.options.upload_closed,
            urgent: false,
            waiting_for_framing: false,
            waiting_for_ack_framing: false,
            gather_retry_wait: None,
            ack_retry_wait: None,
            open_host_retry_wait: None,
        }
    }
}

enum GatherStep {
    Proceed,
    Continue,
    WindDownClean,
    Failed(Failure),
}

impl<D: Dir, B: bucket_cell::Bucket> Shared<D, B> {
    /// An uploader that uploads as `options` say, within `uploads`, its interval running out on
    /// `clock`: started by [`Shared::run`]. cladefs: encrypting and reading under `keys`, the
    /// host's (TASK-411.3); its keeper run on `spawn`.
    pub(crate) fn new_on(
        host: Option<Arc<crate::Host>>,
        options: Options,
        uploads: Arc<Budget>,
        (clock, spawn): (Clock, Spawn),
        keys: keys::Host,
    ) -> Arc<Self> {
        Arc::new(Self {
            host,
            cell: std::sync::OnceLock::new(),
            writer: Default::default(),
            token: Default::default(),
            at_version: Default::default(),
            pending_version_pin: Mutex::default(),
            version_hold: Mutex::default(),
            progress: Mutex::new(Progress::default()),
            changed: Arc::new(Event::new()),
            wake: Arc::new(tokio::sync::Notify::new()),
            segment_ready: Arc::new(tokio::sync::Notify::new()),
            options,
            uploads,
            clock,
            spawn,
            holders: Mutex::default(),
            initial_holder: std::sync::OnceLock::new(),
            keys,
            held: Mutex::default(),
            relocation: Mutex::default(),
            stop_token: std::sync::OnceLock::new(),
            peer_wal_replicator: std::sync::OnceLock::new(),
            peer_wal_send_lock: tokio::sync::Mutex::new(()),
            wal_active: std::sync::atomic::AtomicBool::new(false),
            lease_guard: Mutex::default(),
        })
    }

    fn host_boot_id(&self) -> Option<u64> {
        self.host.as_ref().map(|host| host.boot_id())
    }

    fn register_lease(&self, cell: CellId, bucket: Option<&str>, epoch: u64) {
        if let Some(host) = &self.host {
            let guard = host.register_lease(cell, bucket, epoch, Arc::downgrade(&self.wake));
            *self.lease_guard.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(guard);
        }
    }

    fn update_lease_epoch(&self, epoch: u64) {
        if let Some(guard) =
            self.lease_guard.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref()
        {
            guard.set_epoch(epoch);
        }
    }

    /// cladefs: holds `ring`, the cell's keys, among the host's, which its fetchers read under,
    /// from now on.
    fn hold_ring(&self, ring: &Arc<Ring>) {
        *self.held.lock().unwrap() = Some(self.keys.ring.hold(ring.clone()));
    }

    /// A holder, or an owner, of the uploader's own, after its first taking's ([`Holders`]).
    fn holder(&self) -> u64 {
        self.holders.lock().unwrap().next()
    }

    /// cladefs: its progress, locked, as every user of it locks it: a panic holding it, which
    /// left it as the panic found it, half changed perhaps, fails the uploader, unless it failed
    /// already, naming that, as [`Shared::panicked`] does; and its poison is cleared, so that what
    /// takes it next, a commit's wait, a close, a drop, finds the failure, rather than panic in
    /// turn (board 9412): `Uploader::drop`, unwinding already, aborted the process so.
    fn progress(&self) -> MutexGuard<'_, Progress> {
        self.progress_or(|| {
            let failure = Failure::msg("a panic left its progress as it held it");
            log::error!("cladefs: uploading a cell: {failure}");
            failure
        })
    }

    /// cladefs: its progress, locked, as [`Shared::progress`] says, `failure` its failure if a
    /// panic holding it left it poisoned: the waiters, and the uploader, woken to find it.
    fn progress_or(&self, failure: impl FnOnce() -> Failure) -> MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(|poisoned| {
            self.progress.clear_poison();
            let mut progress = poisoned.into_inner();
            self.end(&mut progress, failure);
            progress
        })
    }

    /// Notes in `progress` that uploading stopped for good, for `failure` unless it had already,
    /// and wakes the uploader and all that waits for an upload to find it: commits, forks and the
    /// Peer WAL's. The one place that sets [`Progress::failed`], so that no way of stopping leaves
    /// one of them waiting.
    fn end(&self, progress: &mut Progress, failure: impl FnOnce() -> Failure) {
        let why = progress.failed.get_or_insert_with(failure).clone();
        self.changed.notify(usize::MAX);
        self.wake.notify_one();
        if let Some(replicator) = self.peer_wal_replicator.get() {
            replicator.uploads_ended(why);
        }
    }

    /// Whether `step`, which failed with `err`, is to be tried again, as the cell's disk refused it for
    /// now: noted, and what waits for it told once it is overdue ([`Refusals`]).
    fn refused(&self, step: Step, err: &Arc<anyhow::Error>) -> bool {
        if !is_transient_io(err) || self.cell().is_failed() {
            return false;
        }
        let mut progress = self.progress();
        let refusals = progress.refusals(step);
        refusals.times = refusals.times.saturating_add(1);
        refusals.eio = refusals.eio.saturating_add(u32::from(is_eio_io(err)));
        let first_overdue = refusals.eio > MAX_LOCAL_EIO_RETRIES && refusals.overdue.is_none();
        if first_overdue {
            refusals.overdue = Some(Failure::Local(err.clone()));
        }
        if refusals.times == 1 || first_overdue {
            let cell = self.cell().description().cell;
            log::warn!("cladefs: cell {cell}: {step:?}, for its upload: {err:#}: trying again");
        }
        let is_overdue = refusals.overdue.is_some();
        // As [`Shared::reached`] goes by it.
        let holds_up = match step {
            Step::Gathering => is_overdue,
            Step::Recording => is_overdue && progress.uploads_wait_for_records,
        };
        progress.held_up += u64::from(holds_up);
        drop(progress);
        if first_overdue || holds_up {
            self.changed.notify(usize::MAX);
        }
        true
    }

    /// The cell's disk took `step`.
    fn accepted(&self, step: Step) {
        *self.progress().refusals(step) = Refusals::default();
    }

    /// The epoch of the cell's latest commit uploaded and acknowledged, the acknowledgement
    /// recorded on the cell's disk.
    pub(crate) fn last_uploaded(&self) -> u64 {
        self.progress().recorded
    }

    /// The epoch of the cell's latest commit acknowledged in the bucket head.
    pub(crate) fn head_acknowledged(&self) -> u64 {
        self.progress().head_acknowledged
    }

    /// The lowest sequence number the cell's guest may mint extents' IDs from.
    pub(crate) fn next_sequence(&self) -> u64 {
        self.progress().next_sequence
    }

    /// Why uploading stopped, if it did.
    pub(crate) fn failed(&self) -> Option<Failure> {
        self.progress().failed.clone()
    }

    /// Whether guest `fsync` commits on this cell wait for the distributed Peer WAL
    /// (`Fsync::Wal`) instead of cold object storage upload.
    pub(crate) fn waits_for_wal(&self) -> bool {
        self.wal_active.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The cell's writer, once one took it.
    pub(crate) fn writer(&self) -> Option<Arc<Writer<B>>> {
        self.writer.lock().unwrap().clone()
    }

    /// Has the uploader stop: once it uploaded what its cell made durable, its open segment's
    /// commits too, unless cut short ([`Uploader::cut_short`]).
    pub(crate) fn stop(&self) {
        self.progress().stop = true;
        if let Some(cell) = self.cell.get() {
            cell.stop_framing_retries();
        }
        self.changed.notify(usize::MAX);
        self.wake.notify_one();
    }

    /// A sleep for the open-segment close interval, or immediate in a buggified simulation turn.
    fn interval_sleep(&self, interval: Duration) -> BoxFuture<'static, ()> {
        // cladefs: in a simulation, the interval runs out at once, uploading what it holds now,
        // of any size (doc-24).
        if upload_site(3208, 0.25) {
            return futures::future::ready(()).boxed();
        }
        (self.clock)(interval)
    }

    fn cell(&self) -> &Arc<LocalCell<D>> {
        self.cell.get().expect("the uploader opened its cell")
    }

    /// Notes the cell's latest commit, if it isn't uploaded, as seen now (board 16616, board
    /// 16774: compares against `head_acknowledged`, matching `head_acknowledged_through`).
    fn observe(&self) -> Result<(), Failure> {
        let epoch = self.cell().last_commit()?;
        let mut progress = self.progress();
        if epoch > progress.head_acknowledged {
            // madsim supplies the virtual clock through clock_gettime and gettimeofday.
            progress.ages.see(epoch, SystemTime::now());
        }
        Ok(())
    }

    /// Whether what `awaited` waits for is there ([`Shared::reached`]): if not, asks the uploader
    /// for it, counting a stall if it is the lag.
    pub(crate) fn ask(&self, awaited: Awaited) -> Result<bool, Failure> {
        self.observe()?;
        let mut progress = self.progress();
        let found = self.reached(&progress, awaited);
        if let Some(Ok(())) = found {
            return Ok(true);
        }
        // Wanted still if the disk refuses it for now, though nothing waits for it then.
        progress.wanted = true;
        if let Some(Err(err)) = found {
            return Err(err);
        }
        if awaited == Awaited::Lag {
            progress.stalls += 1;
            let pending = self.cell().wal_bytes()?;
            let commits = self.cell().last_commit()?.saturating_sub(progress.head_acknowledged);
            // A clock gone back: no age to say.
            let oldest = progress.ages.oldest().and_then(|seen| seen.elapsed().ok());
            log::warn!("{}", stalled(pending, commits, oldest));
        }
        drop(progress);
        self.wake.notify_one();
        Ok(false)
    }

    /// What waiting for `awaited` finds in `progress`: done, or failed, or, if nothing yet, `None`.
    /// The commits up to an epoch the bucket acknowledged are done, whether or not uploading failed
    /// since, its record of that acknowledgement among it (board 16616); the lag, which a commit
    /// made since waits for, is never done once it failed, that commit its cell's no more
    /// (TASK-550). What isn't done fails too while the cell's disk refuses what it waits for, for
    /// long ([`Refusals::overdue`]).
    fn reached(&self, progress: &Progress, awaited: Awaited) -> Option<Result<(), Failure>> {
        let failed = || progress.failed.clone().map(Err);
        let gathering = || progress.gathering.overdue.clone().map(Err);
        let recording = || progress.recording.overdue.clone().map(Err);
        match awaited {
            Awaited::Lag => {
                failed().or_else(|| match self.within_lag(progress.head_acknowledged) {
                    Ok(true) => Some(Ok(())),
                    Ok(false) => gathering()
                        .or_else(recording)
                        .or_else(|| progress.unread_since(0, awaited).map(Err)),
                    Err(err) => Some(Err(err)),
                })
            }
            Awaited::Uploaded(epoch) if progress.head_acknowledged >= epoch => Some(Ok(())),
            Awaited::Uploaded(_) => failed()
                .or_else(gathering)
                .or_else(|| progress.uploads_wait_for_records.then(recording).flatten()),
        }
    }

    /// Whether the cell is within its lag bound: always, but while it is past its share of a disk
    /// under pressure ([`Shared::pressed`]) with segments on that disk waiting to be uploaded. What
    /// waits is on the host's disk, so the disk is the bound (doc-7, The lag bound), `Fsync::Wal`
    /// cells' and `Fsync::Ordered` ones' alike (boards 17272, 17329). The commits up to
    /// `acknowledged`, by the bucket's acknowledgement, as their upload's waiters go by (board
    /// 16616): by the record of it on the cell's disk, a commit waited for that record behind its
    /// upload's waiter told.
    fn within_lag(&self, acknowledged: u64) -> Result<bool, Failure> {
        // Read first, pressed or not: a cell that failed says so.
        let last = self
            .cell()
            .last_commit()
            .map_err(|err| Failure::Local(Arc::new(err.context("reading local commit"))))?;
        Ok(!self.pressed() || acknowledged >= last || self.cell().wal_bytes()? == 0)
    }

    /// Whether its cell's disk is under pressure and the cell past its fair share of it
    /// ([`crate::footprint::Footprint::over_share`], board 17374): what has its commits wait for
    /// its uploads. One disk's pressure is every cell's on it, the noisy tenant's backlog that
    /// caused it and its neighbours' alike; a tenant's share is its own, so that the tenant
    /// filling the disk waits, and a tenant within its share commits on. A directory no footprint
    /// counts has no share: its cell waits on its disk's pressure alone.
    fn pressed(&self) -> bool {
        let dir = self.cell().dir();
        let Some(disk) = crate::dir::Dir::disk(dir) else { return false };
        disk.under_pressure()
            && crate::dir::Dir::footprint(dir).is_none_or(|footprint| footprint.over_share())
    }

    /// cladefs: returns once the progress has what `awaited` waits for, done or failed, holding no
    /// thread while it waits (TASK-685.3). Listener is registered before checking state so
    /// lock-free fast-WAL / replicator durability updates can never lose a wakeup. Fails if the cell's
    /// disk fails a read for the upload meanwhile, as it has for long ([`ReadsSegment`]): not for one
    /// before it waited, as the disk may work by now.
    async fn wait(&self, awaited: Awaited) -> Result<(), Failure> {
        struct LagWaitGuard<'a> {
            host: Option<&'a crate::Host>,
            started: std::time::Instant,
        }
        impl Drop for LagWaitGuard<'_> {
            fn drop(&mut self) {
                if let Some(host) = self.host {
                    host.upload_metrics.record_lag_wait(self.started.elapsed());
                }
            }
        }
        let _lag_guard = (awaited == Awaited::Lag).then(|| LagWaitGuard {
            host: self.host.as_deref(),
            started: std::time::Instant::now(),
        });
        let unread = self.progress().unread;
        loop {
            let changed = self.changed.listen();
            {
                let progress = self.progress();
                if let Some(reached) = self.reached(&progress, awaited) {
                    return reached;
                }
                if let Some(why) = progress.unread_since(unread, awaited) {
                    return Err(why);
                }
            }
            changed.await;
        }
    }

    /// Returns how the cell's disk keeps the commits up to `through` from being uploaded, once it did
    /// for seconds meanwhile: it failed one object's read twice, a pause of the bucket's writer apart,
    /// or refused a step of the uploader's [`HELD_UP`] times. Longer than a backup peer that works
    /// takes to have a commit, as a rule, which needs no upload.
    async fn kept_from_upload(&self, through: u64) -> Failure {
        let (before, held_up) = {
            let progress = self.progress();
            let before: BTreeMap<String, u64> = (progress.unreadable.iter())
                .map(|(key, unreadable)| (key.clone(), unreadable.times))
                .collect();
            (before, progress.held_up)
        };
        loop {
            let changed = self.changed.listen();
            {
                let progress = self.progress();
                let twice = progress.unreadable.iter().find(|(key, unreadable)| {
                    let before = before.get(*key).copied().unwrap_or(0);
                    unreadable.after < through && unreadable.times >= before + 2
                });
                if let Some((_, unreadable)) = twice {
                    return unreadable.why.clone();
                }
                // That it does still: what else holds them up is no error.
                let refused = progress.gathering.overdue.as_ref();
                let refused = refused.or(progress.recording.overdue.as_ref());
                if let Some(why) = refused.filter(|_| progress.held_up >= held_up + HELD_UP) {
                    return why.clone();
                }
            }
            changed.await;
        }
    }

    /// Runs the uploader of the cell `recovering` recovered, opening it first: returns once it
    /// stopped, its keeper too, if it has one, so that nothing of it holds the cell open
    /// (TASK-701).
    #[cfg(all(test, feature = "shuttle"))]
    pub(crate) async fn run(
        self: &Arc<Self>,
        recovering: Recovering<D>,
        options: crate::Options,
        bucket: Arc<B>,
        holder: u64,
        started: futures::channel::oneshot::Sender<Result<Arc<LocalCell<D>>, Failure>>,
        initial_head: Option<head::Read>,
    ) {
        let first = First::Read(initial_head);
        self.run_cancellable(
            recovering,
            options,
            bucket,
            holder,
            started,
            first,
            Cancel::none(),
            None,
        )
        .await;
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "internal helper takes explicit parameters without an extra wrapper struct"
    )]
    async fn run_cancellable(
        self: &Arc<Self>,
        recovering: Recovering<D>,
        options: crate::Options,
        bucket: Arc<B>,
        holder: u64,
        started: futures::channel::oneshot::Sender<Result<Arc<LocalCell<D>>, Failure>>,
        first: First,
        cancel: Cancel,
        probe: Option<BoxFuture<'static, Result<(), Failure>>>,
    ) {
        // Boxed, as each opening's large futures are (board 16216): a head of 39 naming a stream's
        // key, held across its awaits, overflowed the stack of what spawns it.
        let upload =
            self.upload(recovering, options, bucket, holder, started, first, cancel, probe);
        Box::pin(upload).await;
        self.wind_up().await;
    }

    /// cladefs: what an uploader waits for as it stops, however it stopped, returning or panicking
    /// (board 8507): a relocation round under way ends with it, its cell let go (TASK-685.3); and
    /// its keeper (TASK-701). Its locks taken as a panic holding one left them, poisoned or not:
    /// what it takes of them is all it changes.
    async fn wind_up(&self) {
        let writer = self.writer.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        if let Some(writer) = writer {
            writer.drain_blocking_reads().await;
        }
        let relocation = self.relocation.lock();
        let round = relocation.unwrap_or_else(std::sync::PoisonError::into_inner).take();
        if let Some((abort, gone)) = round {
            abort.abort();
            // Sent or dropped as the round's task ends: either is what is waited for.
            let _ = gone.await;
        }
        let pending_pin = self
            .pending_version_pin
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some((bucket, pin)) = pending_pin {
            pin.release_best_effort(&*bucket).await;
        }
        let hold =
            self.version_hold.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        if let Some(hold) = hold {
            hold.release().await;
        }
        // Release host-lease registration only after all uploads, checkpoints, and close CAS
        // steps have finished (`spec_models::host_lease` rule `keep_open_until_uploaded`).
        let _ = self.lease_guard.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    }

    /// cladefs: stops uploading, `what` having panicked, its task or its keeper's, with `panic`
    /// (board 8507): commits waiting for uploads, and forks, fail, naming it, as at
    /// [`Shared::fail`], unless it failed already; and the uploader stops, woken (its keeper's
    /// panic) or not (its own). Its progress taken as a panic holding it left it, poisoned or not
    /// ([`Shared::progress_or`]): its failure is all it changes of it.
    fn panicked(&self, what: &str, panic: &(dyn std::any::Any + Send)) {
        let message = (panic.downcast_ref::<&str>().copied())
            .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("of no message");
        let failure = format!("{what} panicked: {message}");
        let writer = self.writer.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        match writer {
            Some(writer) => log::error!("cladefs: uploading cell {}: {failure}", writer.cell()),
            None => log::error!("cladefs: opening a cell to upload it: {failure}"),
        }
        let failure = Failure::msg(failure);
        let mut progress = self.progress_or(|| failure.clone());
        self.end(&mut progress, || failure);
    }

    /// cladefs: the directory its cell is in on its host, whose record of the cells not uploaded
    /// it keeps ([`crate::Host::unuploaded`]): none for a cell of a directory in memory.
    fn on_host(&self) -> Option<(&crate::Host, &std::path::Path)> {
        let dir = self.cell.get()?.dir().footprint()?.path()?;
        Some((self.host.as_deref()?, dir))
    }

    /// cladefs: strikes its cell off its host's not uploaded as it stops, however it stopped, if the
    /// bucket has every commit of the cell's, or what it lacks is the cell's no more: another
    /// writer took the cell, or it was deleted. Else it is left to the hand-over it was closed for,
    /// or to nobody. Before its cell is let go, which the next opening of it waits for, and counts
    /// it anew.
    fn account(&self) {
        let Some((host, dir)) = self.on_host() else { return };
        // Note: `Error::Fenced` is intentionally excluded here because an online storage sweep's
        // synthetic freeze bumps `epoch` while preserving `copy`: leaving the directory on
        // `host.unuploaded` lets `cladefsd::unattended` re-read `<C>head` via `copies::naming`,
        // upload any un-uploaded commits if `copy` still names this directory, or strike it off
        // immediately if another host took it (review #2017 #7818).
        let gone = matches!(
            self.failed(),
            Some(Failure::Bucket(
                bucket_cell::Error::Stale
                    | bucket_cell::Error::Deleted
                    | bucket_cell::Error::NoCell
            ))
        );
        let acknowledged = self.head_acknowledged();
        let wal_attached = self.writer().is_some_and(|writer| writer.wal_peer().is_some());
        if gone
            || (!wal_attached && self.cell().last_commit().is_ok_and(|last| last <= acknowledged))
        {
            host.unuploaded.remove(dir);
            return;
        }
        let handed_over = self.progress().handed_over;
        host.unuploaded.leave(dir, if handed_over { SeenTo::HandOver } else { SeenTo::Nobody });
    }

    /// Publishes a terminal failure to progress waiters and aborts any child tasks if the uploader
    /// task is destroyed abnormally (runtime shutdown or abort) before reaching normal exit (board
    /// 14867, hotbed review 264 #1450, review 266 #1456).
    fn aborted(&self) {
        if let Some((abort, _)) =
            &*self.relocation.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            abort.abort();
        }
        let failure = Failure::msg("the uploader stopped");
        let mut progress = self.progress_or(|| failure.clone());
        self.end(&mut progress, || failure);
    }

    /// Runs the uploader, as [`Shared::run`] does, but for waiting for its keeper.
    #[allow(
        clippy::too_many_arguments,
        reason = "internal helper takes explicit parameters without an extra wrapper struct"
    )]
    async fn upload(
        self: &Arc<Self>,
        recovering: Recovering<D>,
        options: crate::Options,
        bucket: Arc<B>,
        holder: u64,
        started: futures::channel::oneshot::Sender<Result<Arc<LocalCell<D>>, Failure>>,
        first: First,
        cancel: Cancel,
        probe: Option<BoxFuture<'static, Result<(), Failure>>>,
    ) {
        let Some(writer) = self
            .start_upload(recovering, options, &bucket, holder, started, first, cancel, probe)
            .await
        else {
            return;
        };
        // A version's cell has nothing to upload.
        let Some(writer) = writer else {
            while !self.progress().stop {
                self.wake.notified().await;
            }
            return;
        };
        let mut state = UploadLoop::new(self, &writer);
        loop {
            // cladefs: a test's uploader panicking (board 8507).
            fail::fail_point!("upload::turn");
            if let Err(err) = self.retry_pending_acks(&mut state).await {
                return self.fail(&writer, err);
            }
            let (stop, cut, failed) = match self.poll_control_flags(&mut state) {
                Ok(flags) => flags,
                Err(err) => return self.fail(&writer, err),
            };
            // cladefs: failed beside it, its keeper having panicked (board 8507): it stops, as cut
            // short, what it has in flight left to the cell's log.
            if failed {
                return;
            }
            // cladefs: stopping relocates nothing more, which keeps a drain short (doc-27): what a
            // round under way committed, the write-ahead log keeps. Also stop unbounded local
            // framing retries so graceful shutdown cannot stall behind a full disk.
            if stop {
                self.abort_round();
                self.cell().stop_framing_retries();
            }
            // Cut short (TASK-216): stop immediately without waiting on object storage.
            if stop && cut {
                if (state.slots.ack_work.is_some()
                    || state.slots.state_work.is_some()
                    || state.slots.checkpoint_work.is_some()
                    || state.slots.open_host_work.is_some())
                    && let Some(host) = &self.host
                {
                    host.note_uncertain_head_write(writer.cell());
                }
                return self.fail(&writer, Failure::msg("the uploader stopped, cut short"));
            }
            match self.gather_step(&writer, &mut state, stop).await {
                GatherStep::Proceed => {}
                GatherStep::Continue => continue,
                GatherStep::WindDownClean => {
                    return self
                        .wind_down_clean(
                            &writer,
                            state.segments,
                            state.slots.acknowledged_segments,
                            state.slots.checkpointed,
                            state.freed,
                        )
                        .await;
                }
                GatherStep::Failed(err) => return self.fail(&writer, err),
            }
            // Only scan for local hole-punching (which flips `sector_in_place = true`) AFTER
            // `gather_step` has taken any ready closed segments and only when uploads cannot take
            // closed segments immediately (full `in_flight`, deferred retry, or `!upload_closed`),
            // so healthy uploads never spuriously bypass Zstd compression (board 19224).
            if !stop
                && self.cell().local_punch_enabled()
                && (state.in_flight.room() == 0
                    || state.in_flight.waits_for_records()
                    || !self.options.upload_closed
                    || state.gather_retry_wait.is_some())
            {
                self.punch_logged(&writer).await;
            }
            self.schedule_work(&writer, &bucket, &mut state, stop);
            let happened = self.poll_next_event(&mut state, stop).await;
            if let Err(err) = self.handle_event(&writer, &mut state, happened, stop).await {
                return self.fail(&writer, err);
            }
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "internal helper takes explicit parameters without an extra wrapper struct"
    )]
    async fn start_upload(
        self: &Arc<Self>,
        recovering: Recovering<D>,
        options: crate::Options,
        bucket: &Arc<B>,
        holder: u64,
        started: futures::channel::oneshot::Sender<Result<Arc<LocalCell<D>>, Failure>>,
        first: First,
        cancel: Cancel,
        probe: Option<BoxFuture<'static, Result<(), Failure>>>,
    ) -> Option<Option<Arc<Writer<B>>>> {
        let holder = self.options.holder.unwrap_or(holder);
        self.holders.lock().unwrap().0 = holder;
        // Set once: the first start's holder is the initial one; a later start's is not.
        let _ = self.initial_holder.set(holder);
        let start = self.start(recovering, options, bucket, holder, first, cancel, probe);
        match Box::pin(start).await {
            Ok(writer) => {
                // cladefs: urged by its disk as it comes under pressure (doc-22, TASK-539.9).
                if let Some(disk) = crate::dir::Dir::disk(self.cell().dir()) {
                    let urged: std::sync::Weak<dyn bucket_cell::host_disk::Urge> =
                        Arc::downgrade(self) as _;
                    disk.on_pressure(urged);
                }
                // cladefs: before its opener has the cell, and commits.
                if let (Some(_), Some((host, dir))) = (&writer, self.on_host()) {
                    host.unuploaded.set(dir, self.cell().description().cell, SeenTo::Uploader);
                }
                // cladefs: its opener gone, as an opening's future dropped, nothing waits for the
                // cell: it stops, as it would were it dropped (TASK-685.3). Stop any background
                // recovery failover task spawned during `start` so it is never stranded waiting
                // for cold progress from an uploader that will not run (review #2118 #8487).
                if started.send(Ok(self.cell().clone())).is_err() {
                    if let Some(replicator) = self.peer_wal_replicator.get() {
                        replicator.uploads_ended(Failure::msg("opener dropped before upload loop"));
                    }
                    return None;
                }
                Some(writer)
            }
            Err(err) => {
                if let Some(replicator) = self.peer_wal_replicator.get() {
                    replicator.uploads_ended(err.clone());
                }
                drop(started.send(Err(err)));
                None
            }
        }
    }

    async fn retry_pending_acks(&self, state: &mut UploadLoop) -> Result<(), Failure> {
        // cladefs: acknowledgements the cell's disk refused before, tried again once the
        // dedicated retry deadline elapses or local framing durability completes
        // (board 15015, review 245, review 255 #1391).
        if !state.in_flight.acknowledging.is_empty()
            && state.ack_retry_wait.is_none()
            && !state.waiting_for_ack_framing
        {
            match self.acknowledge_pending(&mut state.in_flight).await? {
                AckOutcome::Done => {}
                AckOutcome::WaitingForFraming => state.waiting_for_ack_framing = true,
                AckOutcome::RetryLater => {
                    state.ack_retry_wait = Some((self.clock)(LOCAL_RETRY_BACKOFF));
                }
            }
        }
        Ok(())
    }

    fn poll_control_flags(&self, state: &mut UploadLoop) -> Result<(bool, bool, bool), Failure> {
        // Taken before the cell's latest commit is observed: what is wanted is a commit made by
        // then, which not every asker names ([`bucket_cell::host_disk::Urge`], the peer WAL's).
        let wanted = std::mem::take(&mut self.progress().wanted);
        self.observe()?;
        let progress = self.progress();
        state.urgent |= wanted;
        let latest = wanted.then(|| progress.latest());
        let through = latest.max(state.in_flight.half_full_through());
        state.slots.ack_through = state.slots.ack_through.max(through.unwrap_or(0));
        state.slots.ack_urgent = progress.head_acknowledged < state.slots.ack_through;
        state.close |= state.urgent;
        Ok((progress.stop, progress.cut, progress.failed.is_some()))
    }

    async fn gather_step(
        self: &Arc<Self>,
        writer: &Arc<Writer<B>>,
        state: &mut UploadLoop,
        stop: bool,
    ) -> GatherStep {
        if !((state.close || state.more || stop)
            && !state.waiting_for_framing
            && state.in_flight.room() > 0
            && (!state.in_flight.waits_for_records() || stop)
            && (state.gather_retry_wait.is_none() || stop))
        {
            return GatherStep::Proceed;
        }
        let closing = (state.close || stop, state.urgent || stop);
        let gathered = match self.gather(writer, &mut state.in_flight, closing).await {
            Ok(gathered) => {
                self.accepted(Step::Gathering);
                state.gather_retry_wait = None;
                Some(gathered)
            }
            Err(Failure::Local(ref err)) if !stop && self.refused(Step::Gathering, err) => {
                // Arm a non-blocking backoff timer and fall through to poll in-flight
                // uploads and acknowledgements that may free disk space (review 245).
                state.gather_retry_wait = Some((self.clock)(LOCAL_RETRY_BACKOFF));
                None
            }
            Err(err) => return GatherStep::Failed(err),
        };
        let Some(gathered) = gathered else {
            return GatherStep::Proceed;
        };
        // Done with once closed; the segments the cell had closed taking the room, it
        // closes the next time.
        if gathered.closed {
            state.interval_wait = None;
        }
        // An urgent close stays wanted until done. An interval's is tried once, by this
        // gather, and the interval armed again: one that found nothing to close (no
        // commit since the segment opened) or the guest filling it waits for the next,
        // rather than leave the interval unarmed for good (board 14752).
        state.close &= state.urgent && !gathered.closed;
        state.urgent &= !gathered.closed;
        state.more = gathered.took || gathered.deferred_retry;
        state.waiting_for_framing = gathered.waiting_for_framing;
        if gathered.deferred_retry {
            state.gather_retry_wait = Some((self.clock)(LOCAL_RETRY_BACKOFF));
        }
        state.freed = state.freed.max(gathered.freed);
        state.credit.uploaded(gathered.data);
        if gathered.took && !gathered.deferred_retry {
            return GatherStep::Continue;
        }
        if stop
            && !state.waiting_for_framing
            && !state.waiting_for_ack_framing
            && !gathered.deferred_retry
            && state.in_flight.is_empty()
            && (state.in_flight.acknowledging.is_empty() || state.ack_retry_wait.is_some())
            && state.slots.ack_work.is_none()
            && state.slots.checkpoint_work.is_none()
            && state.slots.state_work.is_none()
            && state.slots.open_host_work.is_none()
            && !writer.periodic_state_due()
            && !state.slots.ack_wanted
            && state.relocating.is_none()
        {
            return GatherStep::WindDownClean;
        }
        GatherStep::Proceed
    }

    fn schedule_work(
        &self,
        writer: &Arc<Writer<B>>,
        bucket: &Arc<B>,
        state: &mut UploadLoop,
        stop: bool,
    ) {
        let ack_due = state.slots.ack_urgent
            || state.urgent
            || stop
            || self.options.ack_coalesce.is_zero()
            || state.slots.ack_wait.is_none();
        if state.slots.ack_wanted && state.slots.ack_work.is_none() && ack_due {
            state.slots.ack_wanted = false;
            state.slots.ack_wait = None;
            let writer = writer.clone();
            state.slots.ack_work = Some(async move { writer.acknowledge().await }.boxed());
        }
        // Write periodic states (every `STATE_EVERY` segments) asynchronously off
        // the commit acknowledgement reply path, serialized one at a time under `writer.held`
        // (board 16672). Runs on clean stop too (`stop && cut` already exited above) so a
        // closing cell with >= `STATE_EVERY` unstated segments still publishes its state.
        if state.slots.state_work.is_none() && writer.periodic_state_due() {
            let writer = writer.clone();
            state.slots.state_work =
                Some(async move { writer.write_periodic_state().await }.boxed());
        }
        // If this cell opened under storage 14 (`open_host == None`) and the bucket has since
        // ratcheted to storage 15+, stamp `open_host` in a multiplexed `Slots` future (never
        // awaited inline in the main loop, which would self-deadlock on `writer.held` whenever
        // `ack_work`, `checkpoint_work`, or `state_work` already holds `writer.held`).
        if !stop
            && !self.options.create_closed
            && state.slots.open_host_work.is_none()
            && state.open_host_retry_wait.is_none()
            && writer.expected_open_host().is_none()
            && let Some(boot_id) = self.host_boot_id().filter(|&id| id != 0)
            && bucket_cell::layout::format_for_storage(bucket.ratchet().storage())
                .is_ok_and(|f| f >= bucket_cell::host_lease::MIN_FORMAT)
        {
            let writer = writer.clone();
            state.slots.open_host_work =
                Some(async move { writer.ensure_open_host(boot_id).await }.boxed());
        }
        // cladefs: a relocation and/or inline cleanup round after a checkpoint (or once a take's
        // first state counts with predecessor leftovers), once any earlier round is done and
        // the uploader isn't stopping (doc-27, board 10918, board 18874).
        let take_leftovers = self.options.inline_cleanup && state.take_leftovers_wanted;
        let do_relocate = state.relocate_wanted && self.options.relocate;
        let do_cleanup = self.options.inline_cleanup && (state.cleanup_wanted || take_leftovers);
        if (do_relocate || do_cleanup) && state.relocating.is_none() && !stop {
            state.relocate_wanted = false;
            if do_cleanup {
                state.cleanup_wanted = false;
            }
            if take_leftovers {
                state.take_leftovers_wanted = false;
            }
            let pressed =
                crate::dir::Dir::disk(self.cell().dir()).is_some_and(|disk| disk.under_pressure());
            let run_relocate = do_relocate && !pressed;
            if run_relocate || do_cleanup {
                let allowance = if run_relocate { state.credit.take() } else { 0 };
                let mode = relocations::RoundMode {
                    relocate: run_relocate,
                    inline_cleanup: do_cleanup,
                    take_leftovers,
                };
                let round = self.relocating(
                    writer.clone(),
                    (bucket.clone(), state.pins.clone()),
                    allowance,
                    mode,
                );
                state.relocating = Some((allowance, round));
            }
        }
        if state.interval_wait.is_none() && !state.close && !stop {
            state.interval_wait = Some(self.interval_sleep(self.options.interval));
        }
    }

    async fn poll_next_event(&self, state: &mut UploadLoop, stop: bool) -> Happened {
        let local_punch_backlog = !stop
            && self.cell().local_punch_enabled()
            && (state.in_flight.room() == 0
                || state.in_flight.waits_for_records()
                || !self.options.upload_closed
                || state.gather_retry_wait.is_some());
        let watch_closed = state.waiting_for_ack_framing
            || local_punch_backlog
            || ((state.waiting_for_framing || (self.options.upload_closed && !state.more))
                && state.gather_retry_wait.is_none());
        let mut wake = std::pin::pin!(self.wake.notified());
        let mut segment_ready = std::pin::pin!(self.segment_ready.notified());
        futures::future::poll_fn(|cx| {
            if let Poll::Ready(event) = state.slots.poll(cx, &mut state.in_flight) {
                return Poll::Ready(event);
            }
            if let Some(wait) = state.ack_retry_wait.as_mut()
                && let Poll::Ready(()) = wait.poll_unpin(cx)
            {
                return Poll::Ready(Happened::AckRetry);
            }
            if let Some(wait) = state.gather_retry_wait.as_mut()
                && let Poll::Ready(()) = wait.poll_unpin(cx)
            {
                return Poll::Ready(Happened::GatherRetry);
            }
            if let Some(wait) = state.open_host_retry_wait.as_mut()
                && let Poll::Ready(()) = wait.poll_unpin(cx)
            {
                return Poll::Ready(Happened::OpenHostRetry);
            }
            if let Some((allowance, round)) = state.relocating.as_mut()
                && let Poll::Ready(ended) = round.poll_unpin(cx)
            {
                let ended = ended.unwrap_or_else(|_| Err(anyhow::anyhow!("its task dropped")));
                return Poll::Ready(Happened::Relocated(*allowance, ended));
            }
            if watch_closed && let Poll::Ready(()) = segment_ready.as_mut().poll(cx) {
                return Poll::Ready(Happened::SegmentReady);
            }
            if let Poll::Ready(()) = wake.as_mut().poll(cx) {
                return Poll::Ready(Happened::Woken);
            }
            if let Some(wait) = state.interval_wait.as_mut()
                && let Poll::Ready(()) = wait.poll_unpin(cx)
            {
                return Poll::Ready(Happened::Interval);
            }
            Poll::Pending
        })
        .await
    }

    async fn handle_event(
        &self,
        writer: &Arc<Writer<B>>,
        state: &mut UploadLoop,
        happened: Happened,
        stop: bool,
    ) -> Result<(), Failure> {
        match happened {
            Happened::Woken => Ok(()),
            Happened::SegmentReady => {
                let was_waiting = std::mem::replace(&mut state.waiting_for_framing, false);
                state.waiting_for_ack_framing = false;
                if (self.options.upload_closed || was_waiting) && state.gather_retry_wait.is_none()
                {
                    state.more = true;
                }
                Ok(())
            }
            Happened::Interval => {
                state.interval_wait = None;
                state.close = true;
                Ok(())
            }
            Happened::AckDue => {
                state.slots.ack_wait = None;
                Ok(())
            }
            Happened::AckRetry => {
                state.ack_retry_wait = None;
                Ok(())
            }
            Happened::GatherRetry => {
                state.gather_retry_wait = None;
                Ok(())
            }
            Happened::OpenHostRetry => {
                state.open_host_retry_wait = None;
                Ok(())
            }
            Happened::Uploaded(uploaded) => uploaded.map_err(Failure::from).map(|()| {
                state.segments += 1;
                state.slots.schedule_ack(
                    &state.in_flight,
                    &self.clock,
                    self.options.ack_coalesce,
                    state.urgent,
                    stop,
                );
            }),
            Happened::Acknowledged(done) => {
                state.slots.ack_work = None;
                match done {
                    Ok(through) => {
                        let acked = match self
                            .acknowledged(
                                through,
                                &mut state.in_flight,
                                state.ack_retry_wait.is_some() || state.waiting_for_ack_framing,
                            )
                            .await
                        {
                            Ok((count, AckOutcome::Done)) => {
                                state.slots.acknowledged_segments += count as u64;
                                Ok(())
                            }
                            Ok((count, AckOutcome::WaitingForFraming)) => {
                                state.slots.acknowledged_segments += count as u64;
                                state.waiting_for_ack_framing = true;
                                Ok(())
                            }
                            Ok((count, AckOutcome::RetryLater)) => {
                                state.slots.acknowledged_segments += count as u64;
                                state.ack_retry_wait = Some((self.clock)(LOCAL_RETRY_BACKOFF));
                                Ok(())
                            }
                            Err(err) => Err(err),
                        };
                        state.slots.maybe_checkpoint(
                            self.options.checkpoint_every,
                            4223,
                            stop,
                            || Self::checkpointing(writer.clone()),
                        );
                        state.slots.schedule_ack(
                            &state.in_flight,
                            &self.clock,
                            self.options.ack_coalesce,
                            state.urgent,
                            stop,
                        );
                        acked
                    }
                    Err(err) => Err(err.into()),
                }
            }
            Happened::Checkpointed => {
                state.slots.checkpoint_work = None;
                // cladefs: queue a relocation + inline cleanup round for after this checkpoint
                // (started at the top of the loop once any earlier round has ended, doc-27,
                // board 10918, board 18874).
                state.relocate_wanted = true;
                state.cleanup_wanted = true;
                // cladefs: if enough segments were acknowledged while this checkpoint was in
                // flight, start the next checkpoint now instead of waiting for another
                // acknowledgement (board 16813). Require `slots.acknowledged_segments > slots.checkpointed`
                // so `checkpoint_every == 0` never re-schedules with no fresh acknowledgements
                // (review 947 #5455).
                state.slots.maybe_checkpoint(self.options.checkpoint_every, 4260, stop, || {
                    Self::checkpointing(writer.clone())
                });
                Ok(())
            }
            Happened::StateWritten(done) => {
                state.slots.state_work = None;
                done.map_err(Failure::from)
            }
            Happened::OpenHostEnsured(done) => {
                state.slots.open_host_work = None;
                match done {
                    Ok(_) => Ok(()),
                    Err(err @ (bucket_cell::Error::Fenced | bucket_cell::Error::Deleted)) => {
                        Err(Failure::from(err))
                    }
                    Err(err) => {
                        log::warn!(
                            "cladefs: stamping open_host after ratchet for cell {}: {err}",
                            writer.cell()
                        );
                        state.open_host_retry_wait = Some((self.clock)(LOCAL_RETRY_BACKOFF));
                        Ok(())
                    }
                }
            }
            Happened::Relocated(allowance, ended) => {
                state.relocating = None;
                self.relocation.lock().unwrap().take();
                if let Err(err) = &ended {
                    log::warn!("cladefs: relocating cell {}: {err:#}", writer.cell());
                }
                // What it committed counts, failing after or not.
                state.credit.spent(allowance, relocations::relocated(&ended).bytes);
                Ok(())
            }
        }
    }

    async fn punch_logged(&self, writer: &Writer<B>) {
        if let Err(err) = self.cell().punch_dead_local_segments().await {
            log::warn!("cladefs: punching dead local segments for cell {}: {err:#}", writer.cell());
        }
    }

    async fn wind_down_clean(
        &self,
        writer: &Writer<B>,
        segments: u64,
        acknowledged_segments: u64,
        checkpointed: u64,
        freed: Option<u64>,
    ) {
        // Decide whether a close checkpoint will run so that when no checkpoint follows, Peer WAL
        // detach clears both `wal_peer` and `open_host` in a single `<C>head` CAS.
        let uncheckpointed = acknowledged_segments.saturating_sub(checkpointed);
        let head = writer.head();
        let checkpoint_at = head.checkpoint.map(|(at, _)| at);
        let uncovered = |segment: u64| checkpoint_at.is_none_or(|at| segment > at);
        let no_checkpoint_yet = checkpoint_at.is_none();
        let uncheckpointed_free = freed.is_some_and(uncovered);
        let uncheckpointed_version = head.versions.iter().any(|version| uncovered(version.at));
        let checkpointing = uncheckpointed >= self.options.checkpoint_min_on_close
            || (uncheckpointed > 0 && no_checkpoint_yet)
            || uncheckpointed_free
            || uncheckpointed_version;

        // Clean shutdown: all durable local commits are now cold-acknowledged, so
        // clear `Record::wal_peer = None` via CAS (and `open_host = None` if no close
        // checkpoint follows) and drop the backup peer before running the optional close
        // checkpoint. Otherwise a slow close checkpoint holds the backup peer's NVMe
        // replica and `<C>head.wal_peer` open across two unrelated bucket writes (`ckpt`
        // + `state`), and cutting the checkpoint short (`cut_short`) skips detach
        // altogether, leaking `<C>head.wal_peer` (board 19609). Race detach against
        // `progress.cut` so a bucket outage during detach cannot stall a foreground
        // reopen (review #1651 #6781).
        if self.detach_wal_unless_cut(writer, !checkpointing).await.is_err() {
            return self.fail(writer, Failure::msg("the uploader stopped, cut short"));
        }
        let checkpoint_handoff_safe = if checkpointing {
            match self.checkpoint_unless_cut(writer).await {
                Ok(completed) => completed,
                Err(()) => {
                    return self.fail(writer, Failure::msg("the uploader stopped, cut short"));
                }
            }
        } else {
            true
        };
        // Clear `Record::open_host = None` on clean close after all durable commits and any
        // close checkpoint have been uploaded (0-PUT no-op if already cleared by Peer WAL detach
        // or on storage 14). Only cache the taking in `host.takings` when `open_host` is
        // confirmed `None` so a failed clear never leaves a stale `Some(host)` taking reusable
        // (review #2006 #7766).
        let open_host_cleared = match self.clear_open_host_unless_cut(writer).await {
            Ok(cleared) => cleared,
            Err(()) => {
                return self.fail(writer, Failure::msg("the uploader stopped, cut short"));
            }
        };
        // cladefs: having uploaded nothing, nor run a periodic checkpoint (nor relocated,
        // which follows one), its taking is the next opening's here to go on from
        // (board 16305): nothing of this one's reached the bucket past what its head
        // names, which minted no sequence a writer of the same epoch would mint again.
        // A close checkpoint that completed and counted (`checkpoint_handoff_safe`)
        // summarizes only the recovered state into `held.head` without minting segments
        // or sequences, so keeping the taking avoids a redundant take + epoch bump and
        // preserves `take_leftovers` across `CreateCell(take)` -> `open_cell` after an
        // uncheckpointed free or version (board 18874).
        let reopenable = segments == 0 && checkpointed == 0 && checkpoint_handoff_safe;
        if open_host_cleared
            && let Some(host) = &self.host
            && let Some(&token) = self.token.get()
            && let Some(held) = writer.held_for_handoff().await
        {
            let of = (writer.cell(), self.cell().bucket());
            host.takings.keep(of, token, Kept::of(held, reopenable));
        }
        self.fail(writer, Failure::msg("the uploader stopped"));
    }

    /// cladefs: writes a checkpoint as of what `writer` acknowledged, concurrently with segment
    /// uploads and head acknowledgements: a checkpoint failing is logged, and fails nothing.
    fn checkpointing(writer: Arc<Writer<B>>) -> BoxFuture<'static, ()> {
        async move {
            // A test's: the checkpoint landing late, after the commits it covers returned, as on
            // a loaded host, which a collector's pass then runs beside (TASK-339).
            fail::fail_point!("upload::checkpointing");
            if let Err(err) = writer.checkpoint().await {
                log::warn!("cladefs: checkpointing cell {}: {err}", writer.cell());
            }
        }
        .boxed()
    }

    /// cladefs: a relocation round over its cell, `writer`'s, of `allowance` bytes at most
    /// ([`relocations::round`]), within the host's uploads' budget: how it ended. A task of its
    /// own, as its spawn runs its keeper, not polled by the run: it waits for the cell's commits,
    /// which may wait for what the run does meanwhile, a commit's upload for its gather (Codex's
    /// review of d33a6c360). A failure fails nothing but the round.
    fn relocating(
        &self,
        writer: Arc<Writer<B>>,
        (bucket, pins): (Arc<B>, Arc<relocations::Pins>),
        allowance: u64,
        mode: relocations::RoundMode,
    ) -> Round {
        let (cell, uploads) = (self.cell().clone(), self.uploads.clone());
        let (fetching, cache) = (self.options.fetching.clone(), self.options.cache.clone());
        let host = self.host.clone();
        let (ended, round) = futures::channel::oneshot::channel();
        let (abort, registration) = futures::future::AbortHandle::new_pair();
        let (done, gone) = futures::channel::oneshot::channel::<()>();
        *self.relocation.lock().unwrap() = Some((abort, gone));
        let ending = async move {
            fail::fail_point!("upload::relocating", |_| Err(anyhow::anyhow!("failpoint")));
            let budgets = relocations::Budgets { uploads: &uploads, fetching, cache };
            relocations::round(
                &cell,
                &writer,
                (&bucket, budgets),
                &pins,
                host.as_ref(),
                allowance,
                mode,
            )
            .await
        };
        let ending = futures::future::Abortable::new(ending, registration);
        let child_token = self.stop_token.get().and_then(std::sync::Weak::upgrade);
        (self.spawn)(
            ChildGuard {
                future: async move {
                    let stopped = |_| Err(anyhow::anyhow!("the uploader stopped"));
                    // Aborted is the uploader stopping, sent as the round's failure; the send fails
                    // only once no one waits for the round.
                    drop(ended.send(ending.await.unwrap_or_else(stopped)));
                    // Said once the round, and the cell it held, went.
                    drop(done);
                }
                .boxed(),
                _running: child_token,
            }
            .boxed(),
        );
        round
    }

    /// cladefs: aborts the relocation round under way, if one is.
    fn abort_round(&self) {
        if let Some((abort, _)) = &*self.relocation.lock().unwrap() {
            abort.abort();
        }
    }

    /// Stops uploading, for `err`: commits waiting for uploads, and forks, fail with it.
    fn fail(&self, writer: &Writer<B>, err: Failure) {
        let mut progress = self.progress();
        if !progress.stop {
            log::error!("cladefs: uploading cell {}: {err}", writer.cell());
        }
        // What its cell needs gone or corrupt: no fault but a rule of the protocol broken.
        if let Failure::Bucket(bucket_cell::Error::Lost(_) | bucket_cell::Error::Corrupt(_)) = &err
        {
            bucket_cell::buggify::violated(|| format!("uploading cell {}: {err}", writer.cell()));
        } else if matches!(&err, Failure::Bucket(bucket_cell::Error::Fenced)) {
            bucket_cell::buggify::probe("upload_fail_fenced");
        } else {
            bucket_cell::buggify::probe("upload_fail_other");
        }
        self.end(&mut progress, || err);
    }

    /// Opens the cell `recovering` recovered, as the bucket holds its cell (see the module's
    /// docs), and returns its writer, none for a version. Its log is checked to follow the cell as
    /// recovery finds it before the head is taken, so that a cell plainly stale fences no writer;
    /// then, the head taken, the writer recovers it on from there (TASK-92.6) and the cell opens
    /// as the writer found its end, which another writer may have moved on meanwhile.
    #[allow(
        clippy::too_many_arguments,
        reason = "internal helper takes explicit parameters without an extra wrapper struct"
    )]
    async fn start(
        self: &Arc<Self>,
        recovering: Recovering<D>,
        options: crate::Options,
        bucket: &Arc<B>,
        holder: u64,
        first: First,
        mut cancel: Cancel,
        mut probe: Option<BoxFuture<'static, Result<(), Failure>>>,
    ) -> Result<Option<Arc<Writer<B>>>, Failure> {
        let cell = recovering.cell();
        let (cache, parts) = (self.options.cache.clone(), self.options.held.clone());
        let placement = recovering.token().unwrap_or(self.options.token);
        let kms = &self.keys.kms;
        let initial_head = match first {
            First::Read(initial_head) => initial_head,
            First::Root { owner } => {
                if let Some(p) = probe.take() {
                    cancel.run(p).await?;
                }
                // Boxed, as each opening's large futures are (board 16216): what holds them inline
                // is copied onto the stack of what spawns or polls it.
                let root = self.start_root(recovering, options, bucket, (holder, owner), cancel);
                return Box::pin(root).await;
            }
        };
        if let Some(id) = recovering.version() {
            if let Some(p) = probe.take() {
                cancel.run(p).await?;
            }
            // cladefs: whether the cell holds the version, decided by a trusted read (doc-33,
            // "Trusting a state"; board 16480), as a fork of it decides: no take mid-way, its record
            // read again. A head read untrusted joins the record with its newest state, which
            // mid-take may be a predecessor's naming a version the live take never carries: told
            // uploaded here, then lost. The opener's own read, if trusted, is that read: a version
            // opened for a ForkCell is read once, by the call, not again here (board 16615).
            let read = match initial_head.filter(head::Read::is_trusted) {
                Some(read) => read,
                None => cancel.run(bucket_cell::states::read_trusted(&**bucket, cell)).await?,
            };
            let found = match read.head()? {
                // A fork whose restore never finished is no cell (`Made::Forking`).
                Some(found) if !found.deleted() && found.forking().is_some() => {
                    return Err(bucket_cell::Error::NoCell.into());
                }
                Some(found) => found,
                None => return Err(Failure::VersionDropped),
            };
            let (Recovered { state, layer, .. }, keys) =
                cancel.run(self.version(bucket, cell, found, id)).await?;
            cancel.check()?;
            let opening =
                Opening { state, layer, taken: None, cache, keys: keys.clone(), held: parts };
            let open_cell = host_fs::blocking_async(|| recovering.open(options, opening)).await?;
            assert!(self.cell.set(Arc::new(open_cell)).is_ok(), "an uploader opens its cell once");
            self.hold_ring(&keys);
            let mut progress = self.progress();
            progress.recorded_through(u64::MAX);
            return Ok(None);
        }
        // Run conditional-write probing concurrently with read-only head validation and
        // checkpoint/segment recovery so `defer_warm` daemons hide the probe RTTs completely
        // behind `take`'s read path while still guaranteeing `probed` completes before any
        // conditional write (`head::take`).
        let probed = probe.take().unwrap_or_else(|| futures::future::ok(()).boxed()).shared();
        let read_and_recover = async {
            let mut seen = initial_head;
            let (read, found, whole) = loop {
                let read = match seen.take() {
                    Some(read) => read,
                    None => head::read(&**bucket, cell).await?,
                };
                // A cell with no head is none: its maker makes it before its cell first opens.
                let Some(found) = read.head()? else {
                    return Err(Failure::from(bucket_cell::Error::NoCell));
                };
                // cladefs: refuse deleted, forking, shredded, ephemeral, stale (`head.token > placement`),
                // or wrong-kind cells immediately after the head read, before unwrapping keys or
                // downloading checkpoints/segments from object storage (board 14867).
                let wal_lost =
                    self.options.force_drop_wal || head::peer_lost(&**bucket, &found).await?;
                head::check_takeable(cell, &found, placement, recovering.kind())?;
                self.options.still.check(&found, self.options.copy)?;
                let whole = self.whole_log(&found, &recovering);
                // Refuse WAL-level cells BEFORE key unwrap and BEFORE `head::take` on hosts without
                // Peer WAL enabled so a non-WAL host never fences a live writer before failing.
                let is_wal_cell = self.options.fsync == bucket_cell::layout::Fsync::Wal
                    || found.level == Some(bucket_cell::layout::Fsync::Wal);
                if is_wal_cell && self.options.peer_wal.is_none() {
                    return Err(Failure::WalUnavailable);
                }
                // Rule `check_peer_before_take` (`spec_models::peer_wal`): if `<C>head.wal_peer` names
                // an active backup peer and it has NOT been declared lost / force-dropped, verify that
                // the backup peer is live with matching `incarnation` BEFORE `head::take` bumps
                // `<C>head.epoch` so a spurious takeover while `B1` is crashed never fences a live
                // writer `W`.
                //
                // Not one that has nothing this host's disk and the bucket lack (rule
                // `skip_peer_only_if_whole`): the cell opens without it, lost or not.
                if let Some(peer) = &found.wal_peer
                    && !wal_lost
                    && whole.is_none()
                {
                    let Some(client) = &self.options.peer_wal else {
                        return Err(Failure::WalUnavailable);
                    };
                    if let Err(err) =
                        crate::peer_wal::preflight_peer(client.as_ref(), cell, peer).await
                    {
                        log::warn!(
                            "cladefs: peer WAL preflight for cell {} on {} failed: {err}",
                            cell,
                            peer.addr
                        );
                        let gone = matches!(err, crate::peer_wal::PeerWalError::NoReplica);
                        let refused = Failure::from(err.refusing_take(cell, peer));
                        if !gone {
                            return Err(refused);
                        }
                        // Nothing is taken yet. If the head names that replica no more, whoever saw to
                        // that saw to what it held first. Was it the cell's writer, done with the peer,
                        // this goes on by the head there is now, as often as the writer changes it.
                        let now = head::read(&**bucket, cell).await?;
                        let Some(head) = now.head()? else {
                            return Err(Failure::from(bucket_cell::Error::NoCell));
                        };
                        if head.epoch != found.epoch {
                            // Another's by now: asked again, it goes by what that one makes of it.
                            let wal = peer.incarnation;
                            return Err(bucket_cell::Error::WalHeld { cell, wal }.into());
                        }
                        if head.wal_peer == found.wal_peer {
                            return Err(refused);
                        }
                        bucket_cell::buggify::probe("peer_wal.taker_finds_peer_let_go");
                        seen = Some(now);
                        continue;
                    }
                }
                break (read, found, whole);
            };
            // cladefs: recovered before the taking under its keys, as the taking will hold them,
            // unwrapped once for it (TASK-411.3); a head with none yet, a fork's child's or a new
            // cell's, which its taking gives them, recovered once it is taken.
            let (before, _pre_ring) = match found.deks.is_empty() {
                false => {
                    let keys = CellKeys::to_take(cell, &found, kms.clone(), holder);
                    let ring = keys::ring(&**bucket, &keys, cell, &found, true).await?;
                    // Of a record, walked past its newest state's end only for a log here to
                    // check against what the take will freeze; else its freeze walks once (doc-33, Take
                    // step 2), and the writer recovers on from the state's end.
                    let (origin, named) = (found.origin(), Some(found.clone()));
                    let recovered = match recovering.has_wal() {
                        true => {
                            bucket_cell::recovery::recover_under_from(
                                &**bucket, cell, origin, named, &ring,
                            )
                            .await?
                        }
                        false => {
                            bucket_cell::recovery::recover_under_named(
                                &**bucket, cell, origin, named, &ring,
                            )
                            .await?
                        }
                    };
                    // Where the writer's chain would go: the log's restamping, not looked at here.
                    // cladefs: refused here only on a head this host may act on (doc-33, Trusting a
                    // state): no take mid-way, its record read again after the walk unchanged. A take
                    // mid-way freezes its epoch before segments of it that land late, which the walk
                    // finds though they stay nothing ("Late writes stay nothing"), and so may a take
                    // landing during the walk: the cell's history may follow the log yet, which
                    // refusing here would have dropped (board 16567). Else left to the opening's own
                    // check, on its taking once counted ([`Recovering::open`]).
                    let chain = Chain::new(cell, 0, recovered.end(), 0);
                    let head = recovered.head.clone().unwrap_or_else(|| found.clone());
                    if !recovering.follows(&TakenCell::of(head, &recovered.state, chain))
                        && found.trusted()
                        && unchanged_since(&**bucket, cell, &read).await?
                    {
                        return Err(Failure::from(bucket_cell::Error::Diverged));
                    }
                    (Some(recovered), Some(ring))
                }
                true => (None, None),
            };
            Ok((read, before, _pre_ring, whole))
        };
        let ((read, before, _pre_ring, whole), ()) =
            cancel.run(futures::future::try_join(read_and_recover, probed)).await?;
        // cladefs: its head taken by this placement, in one conditional write that gives the cell
        // what it lacks (TASK-515): a new cell's KEK from the host's pool, wrapped by its tenant's
        // ahead (every cell is encrypted, TASK-411.28), its DEK, and the kind of the cell, unless
        // it is of another (`OtherKind`, doc-20). Not a version's, which no writer
        // takes, and any number of hosts open at once. A cell with no head is no cell: its maker
        // makes it, before its cell opens (`lifecycle::create`), and no taking does.
        let taking = self.taking(holder, placement, recovering.kind());
        // cladefs: this host's own taking of the cell, which its last opening here left, the
        // head's still, its object unwritten since: gone on from with no take, which would wait out
        // the head's last write on GCS (board 16305). Nor of another placement's token, nor when
        // upgrading an `Ordered` head to `Fsync::Wal` (which must persist `head.level = Some(Wal)`
        // via `head::take`, review 916 #5357); nor of another directory of the cell's, which the
        // head would go on naming.
        let expected_open_host =
            if bucket_cell::layout::format_for_storage(bucket.ratchet().storage())
                .is_ok_and(|f| f >= bucket_cell::host_lease::MIN_FORMAT)
            {
                self.host_boot_id()
            } else {
                None
            };
        let kept = (!matches!(self.options.still, head::Still::Peer { .. }))
            .then(|| {
                self.host.as_ref().and_then(|host| {
                    host.takings.take((cell, recovering.bucket()), placement, &read)
                })
            })
            .flatten()
            .filter(|kept| {
                kept.held.head.wal_peer.is_none()
                    && kept.held.head.copy == self.options.copy
                    && (self.options.fsync != bucket_cell::layout::Fsync::Wal
                        || kept.held.head.level == Some(bucket_cell::layout::Fsync::Wal))
            });
        let resumed: Result<head::Held, head::Read> = match kept {
            Some(Kept { held, .. }) => {
                // Register in `host.lease_open` BEFORE re-setting `open_host` via same-epoch CAS
                // (`spec_models::host_lease` rule `register_before_take`). If `<C>head` changed
                // concurrently (`Error::Fenced`), fall through to a fresh `head::take`.
                self.register_lease(cell, recovering.bucket(), held.head.epoch);
                match head::set_open_host(&**bucket, cell, &held, expected_open_host).await {
                    Ok(held) => Ok(held),
                    Err(bucket_cell::Error::Fenced) => Err(head::read(&**bucket, cell).await?),
                    Err(err) => return Err(err.into()),
                }
            }
            None => Err(read),
        };
        let (held, cell_keys) = match resumed {
            Ok(held) => {
                self.holders.lock().unwrap().0 = held.head.holder;
                let cell_keys = CellKeys::of(cell, &held.head, kms.clone());
                (held, cell_keys)
            }
            Err(read) => {
                // Keep pre-write KMS/key preparation inside `keys::taking_cancellable` cancellable
                // up to the moment `head::take`'s conditional head PUT starts; once the head
                // takeover begins, do not cancel and discard the replacement directory after
                // fencing the prior writer (board 5599, review 261 #1430, review 267 #1469).
                cancel.check()?;
                // Register in `host.lease_open` BEFORE the `<C>head` CAS goes to object storage
                // so a concurrent `LeasePong` never reports an in-flight take as closed
                // (`spec_models::host_lease` rule `register_before_take`).
                let expected_epoch =
                    read.head().ok().flatten().map_or(1, |h| h.epoch.saturating_add(1));
                self.register_lease(cell, recovering.bucket(), expected_epoch);
                if let Some(host) = &self.host {
                    host.makings.taking(cell, read.head()?.as_ref(), holder);
                }
                let taking_cancel = match self.options.still {
                    // An unattended uploader (`Still::Here`) opens an existing local directory and
                    // is cancelled only when a foreground guest/control call on this host wants the
                    // cell right now, so keep `cancel` alive across `keys::ring` and
                    // `Writer::holding_with_cleanup` instead of holding the cell across
                    // `states::create` / `ZOMBIE_HOLD` (board 20748).
                    head::Still::Here => cancel.fork(),
                    _ => cancel.take(),
                };
                let taking =
                    keys::taking_cancellable(&**bucket, kms, cell, read, taking, taking_cancel);
                let (held, cell_keys) = taking.await?.ok_or(Failure::Cancelled)?;
                self.update_lease_epoch(held.head.epoch);
                fail::fail_point!("upload::after_take");
                (held, cell_keys)
            }
        };
        // cladefs: the host serves a cell of the tenant's: its pool of new cell KEKs, which forks
        // of its cells into new cells take, filled off this path (TASK-411.4).
        kms.refill(cell);
        let post_take_cancel = matches!(self.options.still, head::Still::Here);
        let keys = if post_take_cancel {
            cancel.run(keys::ring(&**bucket, &cell_keys, cell, &held.head, true)).await?
        } else {
            keys::ring(&**bucket, &cell_keys, cell, &held.head, true).await?
        };
        let holding = Writer::holding_with_cleanup(
            bucket.clone(),
            cell,
            held,
            before,
            keys,
            self.options.inline_cleanup,
        );
        let writer = if post_take_cancel { cancel.run(holding).await? } else { holding.await? };
        let opening = self.opened(writer, bucket, recovering, options, (placement, whole));
        let opened = Box::pin(opening).await?;
        Ok(Some(opened))
    }

    /// cladefs: a taking by `holder` at the placement `token`, of the cell of `kind`.
    fn taking(
        &self,
        holder: u64,
        token: u64,
        kind: Option<bucket_cell::cell::Kind>,
    ) -> head::Taking {
        head::Taking {
            holder,
            token,
            kind,
            keys: None,
            copy: self.options.copy,
            force_drop_wal: self.options.force_drop_wal,
            peer_wal_enabled: self.options.peer_wal.is_some(),
            still: self.options.still.clone(),
            open_host: self.host_boot_id(),
            level: (self.options.fsync == bucket_cell::layout::Fsync::Wal)
                .then_some(bucket_cell::layout::Fsync::Wal),
        }
    }

    /// cladefs: synchronously creates a new root cell's claimed head in the bucket at epoch 1
    /// (`PutMode::Create` with `token`, `kind`, `keys`, and `level`), then opens the cell on that
    /// writer before returning. If bucket creation fails, the caller discards the staging
    /// directory and returns the error.
    async fn start_root(
        self: &Arc<Self>,
        recovering: Recovering<D>,
        options: crate::Options,
        bucket: &Arc<B>,
        (holder, owner): (u64, u64),
        mut cancel: Cancel,
    ) -> Result<Option<Arc<Writer<B>>>, Failure> {
        let cell = recovering.cell();
        let placement = recovering.token().unwrap_or(self.options.token);
        let is_wal = self.options.fsync == bucket_cell::layout::Fsync::Wal;
        if is_wal && self.options.peer_wal.is_none() {
            return Err(Failure::WalUnavailable);
        }
        let level = is_wal.then_some(bucket_cell::layout::Fsync::Wal);
        // cladefs: claimed in its create, its first claim's epoch opened (doc-33: `opened` = 1), so
        // that a taker going on from it walks what its maker uploaded before any state of its.
        let open_host = (!self.options.create_closed).then(|| self.host_boot_id()).flatten();
        let planned = Head {
            epoch: 1,
            holder,
            token: placement,
            kind: recovering.kind(),
            opened: Some(1),
            level,
            copy: self.options.copy,
            open_host,
            ..Head::of(bucket_cell::record::Made::Root, owner)
        };
        let kms = &self.keys.kms;
        let (head, cell_keys) = cancel.run(keys::root_taken(kms, cell, planned)).await?;
        cancel.check()?;
        // Register in `host.lease_open` BEFORE `create_taken` publishes `open_host` to S3.
        if open_host.is_some() {
            self.register_lease(cell, recovering.bucket(), 1);
        }
        if let Some(host) = &self.host {
            host.makings.taking(cell, None, holder);
        }
        let held = lifecycle::create_taken(&**bucket, cell, head).await?;
        kms.refill(cell);
        let keys = keys::ring(&**bucket, &cell_keys, cell, &held.head, true).await?;
        let (state, _) = bucket_cell::writer::newborn(cell, held.head.epoch);
        let before = Recovered {
            state,
            head: None,
            touched: BTreeSet::new(),
            layer: None,
            freed: None,
            footers: bucket_cell::recovery::Footers::new(),
        };
        let writer = Writer::holding_with_cleanup(
            bucket.clone(),
            cell,
            held,
            Some(before),
            keys,
            self.options.inline_cleanup,
        )
        .await?;
        let opening = self.opened(writer, bucket, recovering, options, (placement, None));
        let opened = Box::pin(opening).await?;
        Ok(Some(opened))
    }

    /// cladefs: what this host knows of the log of the cell `recovering` recovers, by `head`, the
    /// cell's, before it is taken: none unless it is whole ([`crate::whole`]).
    fn whole_log(&self, head: &Head, recovering: &Recovering<D>) -> Option<WholeLog> {
        let dir = recovering.dir().footprint()?.path()?;
        let through = self.host.as_deref()?.whole_of(dir, self.options.copy, head)?;
        Some(WholeLog { through, epoch: head.epoch })
    }

    /// cladefs: the cell `recovering` recovered, opened with `writer`, which holds its head, taken
    /// with the fencing token `placement`, then the cell opened as the writer found it, its log
    /// `whole` as of the head the taking was to go over, if it was. Returns the writer.
    async fn opened(
        self: &Arc<Self>,
        writer: Writer<B>,
        bucket: &Arc<B>,
        mut recovering: Recovering<D>,
        options: crate::Options,
        (placement, whole): (u64, Option<WholeLog>),
    ) -> Result<Arc<Writer<B>>, Failure> {
        let (cache, parts) = (self.options.cache.clone(), self.options.held.clone());
        let writer = Arc::new(writer.uploading_within(self.uploads.clone()));
        let keys = writer.keys().clone();
        // Propagate the target cell's owning bucket storage ratchet into `LocalCell` framing and
        // WAL recovery so routed member cells respect their member bucket's ratchet (board 15225)
        // and already-open cells adopt monotonic ratchet advances without reopening.
        recovering.with_bucket_ratchet(bucket.ratchet_shared());

        let head_now = writer.head();
        let head_level = head_now.level;
        let head_wal_peer = writer.wal_peer();
        let is_wal = self.options.fsync == bucket_cell::layout::Fsync::Wal
            || head_level == Some(bucket_cell::layout::Fsync::Wal);
        if is_wal && self.options.peer_wal.is_none() {
            return Err(Failure::WalUnavailable);
        }
        let state = writer.state();
        let cold_acked = state.last_commit.map_or(0, epoch_of);

        // Rule `fence_before_read` (`spec_models::peer_wal`): if `<C>head.wal_peer` names a
        // predecessor backup peer preserved across `head::take`, fence it at `writer.epoch()` and
        // make the cell's log of what it holds, so that `recovering.open` replays it and it is
        // uploaded before `<C>head.wal_peer` is cleared (`upload_before_clear`).
        //
        // Rule `skip_peer_only_if_whole`: a peer that has nothing the log here and the bucket lack
        // is not asked, and so may be lost. Not if another writer took the cell since the head was
        // read, which this taking then went over, nor if the log no longer reads as far as it did.
        let held = recovering.last_commit_held().map_or(0, epoch_of).max(cold_acked);
        let whole = whole.is_some_and(|whole| {
            writer.epoch().saturating_sub(whole.epoch) <= 1 && held >= whole.through
        });
        let mut recovered_peer_commit: u64 = 0;
        if let Some(peer) = &head_wal_peer
            && !whole
        {
            let client = self.options.peer_wal.as_ref().ok_or(Failure::WalUnavailable)?;
            let takeover = crate::peer_wal::Takeover {
                client: &**client,
                cell: writer.cell(),
                epoch: writer.epoch(),
                peer,
                keys: &keys,
                in_bucket: state.last_commit,
            };
            (recovering, recovered_peer_commit) = match takeover.recover(recovering).await {
                Ok(recovered) => recovered,
                Err(failure) => {
                    return Err(if_named_still(&**bucket, writer.cell(), &head_now, failure).await);
                }
            };
        } else if self.options.force_drop_wal {
            // Explicit force-drop: discard any stale local WAL files so force-dropped commits
            // never resurrect on reopen.
            recovering =
                host_fs::blocking_async(move || -> Result<Recovering<D>, anyhow::Error> {
                    recovering.drop_wal()?;
                    Ok(recovering)
                })
                .await?;
        }

        let layer = writer.layer();
        let taken = Some(TakenCell::of(head_now, &state, writer.chain()));
        let opening = Opening { state, layer, taken, cache, keys: keys.clone(), held: parts };
        let open_cell =
            Arc::new(host_fs::blocking_async(|| recovering.open(options, opening)).await?);
        let local_epoch = open_cell
            .last_commit()
            .map_err(|err| Failure::Local(Arc::new(err.context("reading local commit"))))?;

        if is_wal {
            open_cell.enable_peer_wal_capture();
            self.wal_active.store(true, std::sync::atomic::Ordering::Release);
        }

        if let Some(client) = self.options.peer_wal.clone()
            && (is_wal || head_wal_peer.is_some())
        {
            let weak = Arc::downgrade(self);
            let urge: crate::peer_wal::UrgeUpload = Arc::new(move |_target| {
                if let Some(shared) = weak.upgrade() {
                    shared.progress().wanted = true;
                    shared.wake.notify_one();
                }
            });
            let replicator = crate::peer_wal::PeerWalReplicator::new(
                writer.cell(),
                writer.epoch(),
                cold_acked,
                client.clone(),
                Arc::new(crate::peer_wal::replicator::WriterWalHead(writer.clone())),
                urge,
            );
            if let Some(host) = &self.host {
                let host = Arc::clone(host);
                let cell = writer.cell();
                replicator.set_on_uncertain_head_write(Arc::new(move || {
                    host.note_uncertain_head_write(cell);
                }));
            }
            // OnceLock: initialized once when the cell opens.
            let _ = self.peer_wal_replicator.set(replicator.clone());
            if let Some(peer) = head_wal_peer {
                let target_recovered = recovered_peer_commit.max(local_epoch);
                if target_recovered > cold_acked {
                    // Rule `upload_before_clear`: keep `<C>head.wal_peer = Some(peer)` until S3
                    // acknowledges all recovered commits, then CAS clear and drop `peer`.
                    replicator.start_recovery_cleanup(
                        peer,
                        target_recovered,
                        matches!(self.options.still, head::Still::Peer { .. }),
                    );
                } else {
                    // Nothing past `cold_acked` on `peer`: clear head and drop immediately.
                    if let Ok(swapped) = writer.swap_wal_peer(Some(&peer), None).await {
                        if swapped {
                            bucket_cell::trace_peer_wal!(
                                Some(writer.cell()),
                                bucket_cell::spec_trace::PeerWalEventKind::FinishRecovery {
                                    writer_epoch: writer.epoch(),
                                    old_peer: (&peer).into(),
                                    orphan_drain: matches!(
                                        self.options.still,
                                        head::Still::Peer { .. }
                                    ),
                                    cold: cold_acked,
                                    head_peer: writer.wal_peer().as_ref().map(Into::into),
                                }
                            );
                        }
                        // Best-effort drop on old backup peer after `<C>head.wal_peer` cleared.
                        let _ = client.drop_replica(writer.cell(), &peer).await;
                    }
                }
            } else if local_epoch > cold_acked {
                // This host's disk alone has them, and no peer's ack counts before the bucket does.
                self.progress().wanted = true;
                self.wake.notify_one();
            }
        } else if local_epoch > cold_acked {
            self.progress().wanted = true;
            self.wake.notify_one();
        }

        assert!(self.cell.set(open_cell).is_ok(), "an uploader opens its cell once");
        if is_wal && let Some((host, dir)) = self.on_host() {
            host.whole.opened(dir, writer.epoch());
        }
        // Always register segment-written/durable notifications (not only when `upload_closed` is
        // true) so `waiting_for_framing` and `waiting_for_ack_framing` wake reliably when an
        // urgent/interval/shutdown close rotates a segment (review 255 #1388/#1391).
        self.cell().wake_on_segment_written(self.segment_ready.clone());
        self.hold_ring(&keys);
        self.token.set(placement).expect("an uploader's writers take one placement's token");
        self.took(&writer, placement);
        Ok(writer)
    }

    /// The cell's writer, or the uploader's terminal failure if it stopped; none for a version
    /// cell.
    pub(crate) fn writer_or_failed(&self) -> Result<Option<Arc<Writer<B>>>, Failure> {
        if let Some(failed) = self.failed() {
            return Err(failed);
        }
        Ok(self.writer())
    }

    /// `writer` took the cell, with the fencing token `token`: the cell's commits are uploaded,
    /// its forks made, and what the cell's write-ahead log holds after them is the uploader's to
    /// upload.
    fn took(&self, writer: &Arc<Writer<B>>, token: u64) {
        *self.writer.lock().unwrap() = Some(writer.clone());
        // madsim supplies the virtual clock through clock_gettime and gettimeofday.
        let taking = Taking { token, epoch: writer.epoch(), taken: SystemTime::now() };
        let recovered = writer.state().last_commit;
        let mut progress = self.progress();
        (progress.next_sequence, progress.taking) = (writer.chain().next_sequence(), Some(taking));
        progress.in_bucket = recovered.map_or(0, epoch_of);
        if let Some(last) = recovered {
            progress.recorded_through(epoch_of(last));
        }
        drop(progress);
        if self.options.inline_cleanup && writer.has_take_leftovers() {
            self.wake.notify_one();
        }
        self.changed.notify(usize::MAX);
    }

    /// Detaches `<C>head.wal_peer = None` and drops the backup peer on clean shutdown, unless the
    /// uploader is cut short ([`Uploader::cut_short`]), so a stalled detach PUT during a bucket
    /// outage never blocks a foreground VM waiting to reopen the cell (review #1651 #6781).
    /// Unlike [`Self::checkpoint_unless_cut`], `CloseRequest::Delete` (`skip_close_checkpoint`)
    /// still finishes detaching.
    async fn detach_wal_unless_cut(
        &self,
        writer: &Writer<B>,
        clear_open_host: bool,
    ) -> Result<(), ()> {
        let Some(replicator) = self.peer_wal_replicator.get() else {
            return Ok(());
        };
        let cold_acked = self.progress().head_acknowledged;
        let mut detaching =
            std::pin::pin!(replicator.detach_and_close_with(cold_acked, clear_open_host));
        loop {
            let mut woken = std::pin::pin!(self.wake.notified());
            woken.as_mut().enable();
            if self.progress().cut {
                // Abort any background Peer WAL transition tasks immediately so a cut-short
                // close can never mutate `<C>head` after returning (board 20833).
                replicator.stop_background();
                return Err(());
            }
            match futures::future::select(detaching.as_mut(), woken).await {
                futures::future::Either::Left((done, _)) => {
                    if let Err(err) = done {
                        log::warn!(
                            "cladefs: detaching peer WAL on close for cell {}: {err}",
                            writer.cell()
                        );
                    }
                    return Ok(());
                }
                futures::future::Either::Right(_) => continue,
            }
        }
    }

    /// Clears `Record::open_host = None` on clean close after all durable commits and any close
    /// checkpoint have uploaded, unless cut short ([`Uploader::cut_short`]).
    /// Returns `Ok(true)` if `open_host` is confirmed `None`, `Ok(false)` if clearing failed or
    /// was fenced, or `Err(())` if cut short.
    async fn clear_open_host_unless_cut(&self, writer: &Writer<B>) -> Result<bool, ()> {
        let mut clearing = std::pin::pin!(writer.clear_open_host());
        loop {
            let mut woken = std::pin::pin!(self.wake.notified());
            woken.as_mut().enable();
            if self.progress().cut {
                if let Some(host) = &self.host {
                    host.note_uncertain_head_write(writer.cell());
                }
                return Err(());
            }
            match futures::future::select(clearing.as_mut(), woken).await {
                futures::future::Either::Left((done, _)) => match done {
                    Ok(cleared) => return Ok(cleared),
                    Err(err) => {
                        log::warn!(
                            "cladefs: clearing open_host on close for cell {}: {err}",
                            writer.cell()
                        );
                        return Ok(false);
                    }
                },
                futures::future::Either::Right(_) => continue,
            }
        }
    }

    /// Writes `writer`'s clean-shutdown checkpoint, unless the uploader is cut short
    /// ([`Uploader::cut_short`]), so a slow checkpoint PUT never stalls a foreground VM waiting to
    /// reopen the cell.
    async fn checkpoint_unless_cut(&self, writer: &Writer<B>) -> Result<bool, ()> {
        let mut checkpointing = std::pin::pin!(writer.checkpoint());
        loop {
            let mut woken = std::pin::pin!(self.wake.notified());
            woken.as_mut().enable();
            let (cut, skip) = {
                let progress = self.progress();
                (progress.cut, progress.skip_close_checkpoint)
            };
            if cut {
                if let Some(host) = &self.host {
                    host.note_uncertain_head_write(writer.cell());
                }
                return Err(());
            }
            if skip {
                return Ok(false);
            }
            match futures::future::select(checkpointing.as_mut(), woken).await {
                futures::future::Either::Left((done, _)) => match done {
                    Ok(_) => return Ok(true),
                    Err(err) => {
                        log::warn!("cladefs: checkpointing cell {}: {err}", writer.cell());
                        return Ok(false);
                    }
                },
                futures::future::Either::Right(_) => continue,
            }
        }
    }

    /// cladefs: opens `cell`, whose head is `head`, as a copy of its version `id`,
    /// which the head must name (TASK-476, board 18895): acquires an expiring [`ReaderPin`] under
    /// `<C>refs/<at>/`, re-verifies the trusted head (`states::trusted_waiting`) to confirm the
    /// exact version `(id, at, epoch)` is still named, starts the shared background [`PinKeeper`]
    /// to refresh it within `PIN_LIVE` and delete it on close, then recovers the version's state
    /// and keys. Fails hard if the keeper cannot be written (read-only bucket) or if the version
    /// was dropped or shredded before verification.
    async fn version(
        &self,
        bucket: &Arc<B>,
        cell: CellId,
        mut head: Head,
        id: u64,
    ) -> Result<(Recovered, Arc<Ring>), Failure> {
        const MAX_PIN_RETRIES: usize = 8;
        for attempt in 0..MAX_PIN_RETRIES {
            if attempt > 0 {
                head = match bucket_cell::states::trusted_waiting(&**bucket, cell).await? {
                    Some(after) => after,
                    None => return Err(Failure::VersionDropped),
                };
            }
            if head.deleted() {
                return Err(Failure::VersionDropped);
            }
            if head.forking().is_some() {
                return Err(bucket_cell::Error::NoCell.into());
            }
            if head.shredded {
                return Err(bucket_cell::keys::shredded(cell).into());
            }
            let Some(version) = head.version(id).copied() else {
                return Err(Failure::VersionDropped);
            };
            let origin = Origin { parent: cell, at: version.at, epoch: version.epoch };
            let acquired_at = bucket_cell::reader_pin::PinLease::now();
            let pin =
                bucket_cell::reader_pin::ReaderPin::acquire(&**bucket, cell, origin.at).await?;
            // Stash immediately on `Shared` so cancellation during `trusted_waiting` (before
            // `PinKeeper` starts) still releases the pin in `Shared::wind_up` (review 1478 #6349).
            *self.pending_version_pin.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some((bucket.clone(), pin));
            fail::fail_point!("upload::version_after_pin");
            bucket_cell::buggify::maybe_yield("upload::version_after_pin").await;
            if upload_site(5895, 0.25) {
                bucket_cell::buggify::hold(Duration::from_secs(2)).await;
            }
            let trusted = bucket_cell::states::trusted_waiting(&**bucket, cell).await;
            let lease = bucket_cell::reader_pin::PinLease::new(acquired_at);
            let verified = match trusted {
                Err(err) => Err(Failure::from(err)),
                Ok(Some(after)) if after.deleted() => Err(Failure::VersionDropped),
                Ok(Some(after)) if after.forking().is_some() => {
                    Err(bucket_cell::Error::NoCell.into())
                }
                Ok(Some(after)) if after.shredded => Err(bucket_cell::keys::shredded(cell).into()),
                Ok(Some(after)) => {
                    let still_named = after
                        .version(id)
                        .is_some_and(|named| named.at == origin.at && named.epoch == origin.epoch);
                    if !still_named {
                        Err(Failure::VersionDropped)
                    } else if lease.is_expired_at(bucket_cell::reader_pin::PinLease::now()) {
                        let pending = self
                            .pending_version_pin
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take();
                        if let Some((b, pin)) = pending {
                            pin.release_best_effort(&*b).await;
                        }
                        continue;
                    } else {
                        Ok(after)
                    }
                }
                Ok(None) => Err(Failure::VersionDropped),
            }?;
            let (_, pin) = self
                .pending_version_pin
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .expect("pending_version_pin set immediately after acquire");
            let keeper = Arc::new(bucket_cell::reader_pin::PinKeeper::start_on(
                |fut| (self.spawn)(fut),
                bucket.clone(),
                pin,
                lease,
            ));
            let hold = VersionHold::pin(keeper);
            // Store on `Shared` before `AtVersion::recover` so cancellation or error during
            // recovery releases `PinKeeper` cleanly in `Shared::wind_up`.
            *self.version_hold.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(hold.clone());
            match AtVersion::recover(bucket, cell, verified, id, &self.keys, &hold).await {
                Ok((at_version, recovered, keys)) => {
                    if hold.is_lost() {
                        drop(hold);
                        let old = self
                            .version_hold
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take();
                        if let Some(old) = old {
                            old.release().await;
                        }
                        continue;
                    }
                    assert!(
                        self.at_version.set(at_version).is_ok(),
                        "an uploader opens one version"
                    );
                    return Ok((recovered, keys));
                }
                Err(err) => {
                    let pin_lost = hold.is_lost();
                    let denied = matches!(err, Failure::Bucket(bucket_cell::Error::Kms(_)));
                    if pin_lost && !denied && attempt + 1 < MAX_PIN_RETRIES {
                        drop(hold);
                        let old = self
                            .version_hold
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take();
                        if let Some(old) = old {
                            old.release().await;
                        }
                        continue;
                    }
                    return Err(err);
                }
            }
        }
        Err(bucket_cell::Error::Stale.into())
    }

    /// Acknowledges what the writer has uploaded: the commits of the segments it acknowledges are
    /// uploaded, and the cell's segments leave it, read in the bucket, into the host's cache if
    /// it has one (TASK-165.8); then the forks they name are made, with a checkpoint at them, which
    /// their children's recovery starts from.
    async fn acknowledged(
        &self,
        through: Option<u64>,
        in_flight: &mut InFlight,
        retry_waiting: bool,
    ) -> Result<(usize, AckOutcome), Failure> {
        failing!("upload::acknowledged");
        let acked = in_flight.acknowledged(through);
        // Count the logical local WAL segments covered by these acknowledged bucket objects so
        // periodic checkpoints fire on schedule even when pre-upload coalescing collapses several
        // local segments into fewer bucket objects.
        let count: usize = acked
            .iter()
            .map(|u| match &u.spec {
                crate::cell::AckSpec::Single { .. } => 1,
                crate::cell::AckSpec::Continued => 0,
                crate::cell::AckSpec::Coalesced { numbers, .. } => numbers.len(),
            })
            .sum();
        // Record cold-head acknowledgement immediately once the cold head CAS succeeds so local
        // version reporting matches the bucket head even if local WAL acknowledgement later fails
        // (board 15110). The commits' upload waiters are told now too, not after the record on the
        // cell's disk below, which a loaded host's disk held for seconds (board 16616).
        if let Some(last_epoch) = acked.last().map(|segment| segment.epoch()) {
            let max_local_seg = acked
                .iter()
                .filter_map(|u| match &u.spec {
                    crate::cell::AckSpec::Single { number, .. } => Some(*number),
                    crate::cell::AckSpec::Coalesced { numbers, .. } => {
                        numbers.iter().copied().max()
                    }
                    crate::cell::AckSpec::Continued => None,
                })
                .max();
            self.progress().head_acknowledged_through(last_epoch);
            self.cell().peer_wal_outbox().trim(last_epoch);
            if let Some(replicator) = self.peer_wal_replicator.get() {
                replicator.note_cold_ack(last_epoch, max_local_seg);
            }
            self.changed.notify(usize::MAX);
        }
        in_flight.acknowledging.extend(acked);
        self.note_unrecorded(in_flight);
        if retry_waiting {
            return Ok((count, AckOutcome::Done));
        }
        let outcome = self.acknowledge_pending(in_flight).await?;
        Ok((count, outcome))
    }

    /// Notes whether uploads wait for what `in_flight` has yet to have recorded: what waits for one
    /// is told of the recording's refusals then, too ([`Shared::reached`]).
    fn note_unrecorded(&self, in_flight: &InFlight) {
        let wait = in_flight.waits_for_records();
        let waited = std::mem::replace(&mut self.progress().uploads_wait_for_records, wait);
        if wait && !waited {
            self.changed.notify(usize::MAX);
        }
    }

    /// cladefs: has the cell record the segments the writer acknowledged, in order, which leave it
    /// then, and counts their commits uploaded: as many as its disk lets it, the rest kept for the
    /// next pass, as a disk full, or failing for now, fails the record of an acknowledgement, which
    /// leaves the one before it whole (`wal::StartFile`), and the cell goes on
    /// ([`Shared::refused`]); any other failure is the uploader's (TASK-539.12).
    /// Non-blocking when a background framer/syncer has not yet finished local durability for the
    /// segments, so the uploader keeps polling other in-flight uploads (review 255 #1391).
    async fn acknowledge_pending(&self, in_flight: &mut InFlight) -> Result<AckOutcome, Failure> {
        if in_flight.acknowledging.is_empty() {
            return Ok(AckOutcome::Done);
        }
        let specs: Vec<&crate::cell::AckSpec> =
            in_flight.acknowledging.iter().map(|segment| &segment.spec).collect();
        let (epoch, worker_running) = match self.cell().try_acknowledged_specs(&specs).await {
            Ok((0, worker_running)) => {
                return Ok(if worker_running {
                    AckOutcome::WaitingForFraming
                } else {
                    AckOutcome::RetryLater
                });
            }
            Ok((done, worker_running)) => {
                self.accepted(Step::Recording);
                let epoch = in_flight.acknowledging.drain(..done).last().map(|seg| seg.epoch());
                self.note_unrecorded(in_flight);
                (epoch, worker_running)
            }
            Err(err) => {
                return match Failure::from(err) {
                    Failure::Local(ref err) if self.refused(Step::Recording, err) => {
                        Ok(AckOutcome::RetryLater)
                    }
                    failure => Err(failure),
                };
            }
        };
        let still_waiting = !in_flight.acknowledging.is_empty();
        if let Some(epoch) = epoch {
            failing!("upload::released");
            self.progress().recorded_through(epoch);
            self.changed.notify(usize::MAX);
        }
        Ok(if !still_waiting {
            AckOutcome::Done
        } else if worker_running {
            AckOutcome::WaitingForFraming
        } else {
            // Caller-thread framing deferred the remaining suffix with no background worker
            // running: arm `ack_retry_wait` so it retries automatically (review 257 #1408).
            AckOutcome::RetryLater
        })
    }
}

/// Outcome of attempting to record bucket-acknowledged segments locally (`acknowledge_pending`,
/// review 255 #1391).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AckOutcome {
    /// All pending acknowledgements were recorded (or none were pending).
    Done,
    /// A background framer/syncer thread is still making a segment locally durable; wake on
    /// `segment_ready`.
    WaitingForFraming,
    /// Local WAL start-file update failed with a transient OS error; retry after backoff.
    RetryLater,
}

/// `failure`, if it isn't that a backup peer no longer has the replica of `cell` that its head, `seen`,
/// named ([`bucket_cell::Error::WalGone`]), or the head names that replica still. Else whoever had
/// the head name it no more saw to what it held first, and nothing is lost: this taker was fenced.
async fn if_named_still<B: bucket_cell::Bucket>(
    bucket: &B,
    cell: CellId,
    seen: &Head,
    failure: Failure,
) -> Failure {
    if !matches!(failure, Failure::Bucket(bucket_cell::Error::WalGone { .. })) {
        return failure;
    }
    match head::get(bucket, cell).await {
        Ok(Some(head)) if (head.epoch, &head.wal_peer) == (seen.epoch, &seen.wal_peer) => failure,
        Ok(_) => bucket_cell::Error::Fenced.into(),
        Err(error) => error.into(),
    }
}

/// cladefs: whether `cell`'s record, read again by a GET now, is still the object `read` read, no
/// write of it since: a take, a deletion or a shred (doc-33, Trusting a state).
async fn unchanged_since<B: bucket_cell::Bucket>(
    bucket: &B,
    cell: CellId,
    read: &head::Read,
) -> Result<bool, bucket_cell::Error> {
    let again = bucket_cell::bucket::get(bucket, &layout::head(cell)).await?;
    Ok(again.is_some_and(|again| Some(&again.meta.version) == read.version()))
}

/// What a gather did ([`Shared::gather`]).
struct Gathered {
    /// Whether it took segments the cell closed: the cell may have closed more meanwhile.
    took: bool,
    /// cladefs: the bytes of data of the segments it took ([`relocations::Credit`]).
    data: u64,
    /// Whether it closed the cell's open segment, as asked: what was committed before is in the
    /// segments the cell closed, taken, or to be taken next.
    closed: bool,
    /// cladefs: the newest segment taken that freed extents, by its number in the cell, which
    /// `cladefs-gc` reclaims once a checkpoint covers it (hotbed question 535, board 13938).
    freed: Option<u64>,
    /// Whether an untaken durable WAL segment is still being framed in the background and will
    /// notify `segment_ready` when its framed file is ready (or fails) (review 250 #1343).
    waiting_for_framing: bool,
    /// Whether caller-thread framing deferred a transient error with no background framer running
    /// and needs a timer-driven retry even if a ready prefix was admitted (review 255 #1389).
    deferred_retry: bool,
}

/// A bucket segment uploading: its segment number in `Writer`'s chain, its [`AckSpec`] mapping
/// back to local WAL segment(s), the tag of the commit it ends with, and whether a commit
/// continues past it into the next bucket segment.
struct Uploading {
    segment: u64,
    spec: crate::cell::AckSpec,
    tag: u64,
    continues: bool,
}

impl Uploading {
    /// The cell's epoch of the commit it ends with.
    fn epoch(&self) -> u64 {
        epoch_of(self.tag)
    }
}

/// cladefs: a relocation round under way, its task's, as it ends ([`Shared::relocating`]).
type Round = futures::channel::oneshot::Receiver<anyhow::Result<crate::Relocated>>;

/// cladefs: what the uploader's run waits on that happened first.
enum Happened {
    /// An in-flight upload finished (in any order, avoiding head-of-line blocking).
    Uploaded(Result<(), bucket_cell::Error>),
    /// cladefs: the relocation round under way, given what it was allowed, is done: how it ended.
    Relocated(u64, anyhow::Result<crate::Relocated>),
    /// The head acknowledgement under way finished, through the segment it returns.
    Acknowledged(Result<Option<u64>, bucket_cell::Error>),
    /// The background checkpoint upload finished.
    Checkpointed,
    /// A background periodic state write finished (board 16672).
    StateWritten(Result<(), bucket_cell::Error>),
    /// A post-ratchet `Record::open_host` adoption attempt finished.
    OpenHostEnsured(Result<bool, bucket_cell::Error>),
    /// The head-swap coalescing window elapsed (hotbed question 535).
    AckDue,
    /// Backoff after a transient local error recording acknowledgements elapsed (board 15015,
    /// review 245).
    AckRetry,
    /// Backoff after a transient local error in `gather` elapsed (board 15015, review 245).
    GatherRetry,
    /// Backoff after a transient bucket error stamping `Record::open_host` elapsed.
    OpenHostRetry,
    /// A closed segment finished framing and is ready to upload without closing the open segment.
    SegmentReady,
    /// The uploader was explicitly woken (`ask`, `stop`, `urge`, etc.).
    Woken,
    /// The open-segment close interval elapsed.
    Interval,
}

/// The segments uploading, in order, and the unordered futures of their uploads: completions
/// refill slots immediately without head-of-line blocking, while acknowledgements still advance
/// strictly through the longest contiguous uploaded prefix ending on a complete commit.
#[derive(Default)]
struct InFlight {
    /// Next bucket segment number expected by `Writer::add_segment` (tracks `Writer`'s chain
    /// cleanly even when pre-upload coalescing collapses `m` local segments into `k < m` bucket
    /// segments; board 17309).
    next_bucket_segment: u64,
    /// True after a leading partial continuation (`continued.is_some()`) was submitted verbatim,
    /// forcing the remaining segments of that continuation + its ender onto the verbatim path so
    /// `Queue::acknowledge` never mixes `AckSpec::Single` and `AckSpec::Coalesced` (High #9).
    verbatim_continuation: bool,
    segments: VecDeque<Uploading>,
    /// The last commit that the segments submitted so far end, acknowledged or not.
    ended: u64,
    uploads: FuturesUnordered<BoxFuture<'static, Result<u64, bucket_cell::Error>>>,
    /// Segment numbers (in `Writer`'s numbering) whose PUTs finished and await acknowledgement.
    uploaded: BTreeSet<u64>,
    /// cladefs: the segments the writer acknowledged that the cell hasn't yet, its last try at
    /// recording it failing on its disk, as a full one fails it: tried again at each pass
    /// ([`Shared::acknowledge_pending`], TASK-539.12).
    acknowledging: VecDeque<Uploading>,
}

impl InFlight {
    fn new(next_bucket_segment: u64) -> Self {
        Self { next_bucket_segment, ..Self::default() }
    }
    /// Uploads `segments`, which `writer` took, after those uploading, spawning each upload on
    /// `spawn` so per-segment disk reads, repacking, and HTTP PUTs run concurrently without
    /// serializing inside the single uploader coordinator task (board 17253).
    fn upload<D: Dir, B: bucket_cell::Bucket>(
        &mut self,
        shared: &std::sync::Weak<Shared<D, B>>,
        writer: &Arc<Writer<B>>,
        spawn: &Spawn,
        stop_token: &std::sync::OnceLock<std::sync::Weak<RunningUploader>>,
        segments: Vec<Uploading>,
    ) {
        struct AbortOnDrop(futures::future::AbortHandle);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        for uploading in segments {
            let (writer, writer_drain, segment) =
                (writer.clone(), writer.clone(), uploading.segment);
            let reading = ReadsSegment { shared: shared.clone(), after: self.ended };
            if !uploading.continues {
                self.ended = uploading.epoch();
            }
            let (tx, rx) = futures::channel::oneshot::channel();
            let (abort, reg) = futures::future::AbortHandle::new_pair();
            let child_token = stop_token.get().and_then(std::sync::Weak::upgrade);
            spawn(
                ChildGuard {
                    future: async move {
                        let work = futures::future::Abortable::new(
                            async move {
                                writer.upload_reading(segment, &reading).await.map(|()| segment)
                            },
                            reg,
                        );
                        if let Ok(result) = work.await {
                            // Receiver drops only when `InFlight` is dropped on cancellation/stop.
                            let _ = tx.send(result);
                        } else {
                            // Wait for any detached `spawn_blocking` body read to finish and drop
                            // its `Body` (DiskFile/Cached/PartCache), buffer, and `fetch::Slot`
                            // before releasing `ChildGuard._running` (`RunningUploader` /
                            // `Stopped` / `DirHold`; board 17253).
                            writer_drain.drain_blocking_reads().await;
                        }
                    }
                    .boxed(),
                    _running: child_token,
                }
                .boxed(),
            );
            let abort = AbortOnDrop(abort);
            self.uploads.push(
                async move {
                    let _abort = abort;
                    rx.await.unwrap_or_else(|_| {
                        Err(bucket_cell::Error::Read("segment upload task cancelled".to_owned()))
                    })
                }
                .boxed(),
            );
            self.segments.push_back(uploading);
        }
    }

    /// Polls for any finished upload, recording its segment number on completion.
    fn poll_next(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Result<(), bucket_cell::Error>>> {
        match self.uploads.poll_next_unpin(cx) {
            Poll::Ready(Some(Ok(segment))) => {
                self.uploaded.insert(segment);
                Poll::Ready(Some(Ok(())))
            }
            Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(err))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }

    /// Whether a contiguous prefix of `segments` has finished uploading and ends on at least one
    /// complete (non-continued) commit, matching `Writer::naming`.
    fn ready_to_ack(&self) -> bool {
        self.segments
            .iter()
            .take_while(|segment| self.uploaded.contains(&segment.segment))
            .any(|segment| !segment.continues)
    }

    /// The segments the writer acknowledged, `through` the last, which upload no more.
    fn acknowledged(&mut self, through: Option<u64>) -> Vec<Uploading> {
        let taken =
            |uploading: &&Uploading| through.is_some_and(|through| uploading.segment <= through);
        let count = self.segments.iter().take_while(taken).count();
        let acked: Vec<Uploading> = self.segments.drain(..count).collect();
        for segment in &acked {
            self.uploaded.remove(&segment.segment);
        }
        acked
    }

    /// The commit the window's segments end with, if half of it or more is unacknowledged (both
    /// active PUTs and completed PUTs waiting behind an earlier segment or head acknowledgement):
    /// no time to coalesce.
    fn half_full_through(&self) -> Option<u64> {
        let last = self.segments.back().filter(|_| self.segments.len() >= IN_FLIGHT);
        last.map(Uploading::epoch)
    }

    /// Remaining upload slots respecting both active PUT concurrency ([`IN_FLIGHT`]) and total
    /// unacknowledged segment metadata ([`MAX_UNACKNOWLEDGED_SEGMENTS`], board 17272).
    ///
    /// When every tracked segment in `self.segments` is part of an unfinished continued commit
    /// (`continues == true`), `Writer::acknowledge` cannot retire any prefix until the commit's
    /// final non-continuing segment uploads; allow `put_room` so commits spanning more than
    /// `MAX_UNACKNOWLEDGED_SEGMENTS` segments never deadlock (review 1117 #5850).
    fn room(&self) -> usize {
        let put_room = IN_FLIGHT.saturating_sub(self.uploads.len());
        if put_room == 0 {
            return 0;
        }
        if !self.segments.is_empty() && self.segments.iter().all(|seg| seg.continues) {
            return put_room;
        }
        put_room.min(MAX_UNACKNOWLEDGED_SEGMENTS.saturating_sub(self.segments.len()))
    }

    /// Whether as many segments as may be are acknowledged and not recorded so by the cell: no more
    /// are taken until some are, but by an uploader that stops, which has no more after.
    fn waits_for_records(&self) -> bool {
        self.acknowledging.len() >= MAX_UNRECORDED_SEGMENTS
    }

    fn is_empty(&self) -> bool {
        self.uploads.is_empty()
    }
}

/// Backoff between uploader retries on transient local OS errors (`gather` / `acknowledge_pending`,
/// board 15015).
const LOCAL_RETRY_BACKOFF: Duration = Duration::from_millis(50);

/// How often the uploader tries again what the cell's disk refuses with `EIO` before what waits for it
/// is told ([`Refusals::overdue`]).
const MAX_LOCAL_EIO_RETRIES: u32 = 20;

/// How often a step of the uploader's that a cell's disk refuses is tried while a commit waits for a
/// backup peer or the bucket, [`LOCAL_RETRY_BACKOFF`] apart, before the commit is told
/// ([`Shared::kept_from_upload`]): about 5 s.
const HELD_UP: u64 = 100;

/// Reads `cell`'s persisted bucket head durability level (`Head::level`), returning `Ok(None)` if
/// the cell has no published head or uses the default `Ordered` level.
pub async fn read_head_level<B: bucket_cell::Bucket>(
    bucket: &B,
    cell: CellId,
) -> Result<Option<bucket_cell::layout::Fsync>, Failure> {
    let head = bucket_cell::head::get(bucket, cell).await?;
    Ok(head.and_then(|head| head.level))
}

/// Raises `cell`'s bucket head placement token to at least `token` using any locally cached taking
/// `hint` so an already-held epoch raises its token in place without entering `mid_take`, and
/// refreshes `host.takings` when this host still holds `(epoch, holder)`.
pub async fn place_cell_on<B: bucket_cell::Bucket>(
    host: &crate::Host,
    bucket: &B,
    cell: CellId,
    bucket_url: Option<&str>,
    hint: Option<(bucket_cell::head::Held, bool)>,
    copy: Option<u64>,
    token: u64,
) -> Result<bucket_cell::layout::Head, Failure> {
    let (hint_held, reopenable) = match hint {
        Some((held, reopenable)) => (Some(held), reopenable),
        None => (None, false),
    };
    let (held, same_holder) =
        bucket_cell::lifecycle::place_token(bucket, cell, hint_held, copy, token).await?;
    let head = held.head.clone();
    if same_holder {
        host.takings.keep(
            (cell, bucket_url),
            held.head.token,
            crate::takings::Kept::of(held, reopenable),
        );
    }
    Ok(head)
}

#[cfg(test)]
mod in_flight_window_tests {
    use super::*;

    #[test]
    fn in_flight_room_bounds_stalled_ack_but_allows_giant_continued_commit() {
        // Case 1: stalled non-continuing segment at head caps total unacknowledged metadata at
        // `MAX_UNACKNOWLEDGED_SEGMENTS` even when `uploads` has spare slots.
        let mut st = InFlight::default();
        for seg in 0..MAX_UNACKNOWLEDGED_SEGMENTS as u64 {
            st.segments.push_back(Uploading {
                segment: seg,
                spec: crate::cell::AckSpec::Single { number: seg, shifted: None, reencoded: None },
                tag: seg,
                continues: false,
            });
        }
        assert_eq!(st.room(), 0);
        let _ = st.acknowledged(Some(0));
        assert_eq!(st.room(), 1);

        // Case 2: a single giant commit spanning > `MAX_UNACKNOWLEDGED_SEGMENTS` continuing
        // segments must still admit the final segment so `ready_to_ack()` can become true
        // (review 1117 #5850).
        let mut giant = InFlight::default();
        for seg in 0..(MAX_UNACKNOWLEDGED_SEGMENTS as u64 + 5) {
            giant.segments.push_back(Uploading {
                segment: seg,
                spec: crate::cell::AckSpec::Single { number: seg, shifted: None, reencoded: None },
                tag: seg,
                continues: true,
            });
        }
        assert_eq!(giant.room(), IN_FLIGHT);

        // Case 3: acknowledged, but not recorded so on the cell's disk, segments take no room of
        // those uploading, only up to a bound of their own.
        let mut unrecorded = InFlight::default();
        for seg in 0..MAX_UNRECORDED_SEGMENTS as u64 {
            assert!(!unrecorded.waits_for_records());
            unrecorded.acknowledging.push_back(Uploading {
                segment: seg,
                spec: crate::cell::AckSpec::Single { number: seg, shifted: None, reencoded: None },
                tag: seg,
                continues: false,
            });
        }
        assert!(unrecorded.waits_for_records());
        assert_eq!(unrecorded.room(), IN_FLIGHT);
    }

    #[test]
    fn default_upload_memory_scales_with_the_daemons_memory() {
        assert_eq!(default_upload_memory_for(64 << 20), 64 << 20);
        assert_eq!(default_upload_memory_for(96 << 20), 96 << 20);
        assert_eq!(default_upload_memory_for(1 << 30), UPLOAD_BYTES);
        assert_eq!(default_upload_memory_for(4 << 30), UPLOAD_BYTES);
        assert_eq!(default_upload_memory_for(16 << 30), UPLOAD_BYTES);
        assert_eq!(default_upload_memory_for(32 << 30), 1 << 30);
        assert_eq!(default_upload_memory_for(64 << 30), 2 << 30);
        assert_eq!(default_upload_memory_for(128 << 30), MAX_DEFAULT_UPLOAD_BYTES);
        assert_eq!(default_upload_memory_for(768 << 30), MAX_DEFAULT_UPLOAD_BYTES);
    }

    /// Board 17253: `InFlight` spawns each segment upload on the multi-thread runtime and
    /// `Writer::read_body_for_upload` offloads blocking reads, keeping many segment PUTs in flight
    /// concurrently over real HTTP S3 connections instead of serializing behind one task. Whether
    /// they were is what the server saw in flight at once, not how long the wave took (board
    /// 17546): a clock measures the host's load as much as the uploader.
    #[cfg(all(not(madsim), not(feature = "shuttle")))]
    #[test]
    fn uploader_keeps_many_segment_puts_in_flight_concurrently() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let server = bucket_cell::s3_server::S3Server::start(None);
            let bucket = server.bucket("conc");
            let cell_id = bucket_cell::layout::test_cell(42);
            lifecycle::create(&*bucket, cell_id, 1).await.unwrap();
            let dir = crate::MemDir::new();
            let desc = crate::Description { block_size: 4096, capacity: 1 << 30, cell: cell_id };
            crate::LocalCell::make(&dir, desc, None, None).unwrap();
            let recovering = crate::LocalCell::recover_unmade(dir).unwrap();
            let cell_opts = crate::Options {
                segment_size: 64 << 10,
                max_extent: 256 << 10,
                large_extent: 128 << 10,
                ..crate::Options::default()
            };
            let runtime = Runtime {
                handle: tokio::runtime::Handle::current(),
                uploads: Budget::new(bucket_cell::fetch::Limits { requests: 32, bytes: 64 << 20 }),
                keys: keys::testing::host(),
            };
            let options = Options {
                upload_closed: false,
                interval: Duration::from_secs(3600),
                token: 1,
                ..Options::default()
            };
            let (cell, uploader) =
                open(recovering, cell_opts, bucket, (1, options), &runtime).await.unwrap();

            // Write 12 incompressible 64 KiB segments (each cut with a version so pre-upload
            // coalescing keeps them as 12 distinct segment PUTs) while background uploads are
            // paused, then flush all 12 in one concurrent wave.
            const SEGMENTS: usize = 12;
            const { assert!(SEGMENTS <= IN_FLIGHT, "all of the wave's PUTs may go at once") };
            let mut target = 0;
            for i in 1..=SEGMENTS as u64 {
                let mut data = vec![0u8; 64 << 10];
                for (j, byte) in data.iter_mut().enumerate() {
                    let v = (i.wrapping_mul(0x9e37_79b9_7f4a_7c15))
                        .wrapping_add((j as u64).wrapping_mul(0x517c_c1b7_2722_0a95));
                    *byte = (v ^ (v >> 32)) as u8;
                }
                let ext = extent_device::ExtentId::new(cell_id.id, i);
                cell.write(ext, 0, &data).await.unwrap();
                cell.commit_ordered(None).await.unwrap();
                target = cell
                    .commit_version(
                        extent_frame::segment::NewVersion { id: i, keep_last: None },
                        false,
                    )
                    .await
                    .unwrap();
            }
            cell.flush().await.unwrap();
            cell.wait_framed().await.unwrap();

            // Each segment's PUT waits for the others, so that all of them are in flight together
            // however late the host's load has the last come in, and one after another never are.
            server.gather_puts(SEGMENTS);
            uploader.uploaded(target).await.unwrap();
            drop(uploader);

            // At least: a head's PUT may come in while the last of the wave are answered.
            assert!(
                server.most_puts_in_flight() >= SEGMENTS,
                "the wave's {SEGMENTS} segment PUTs were not all in flight at once: at most {}",
                server.most_puts_in_flight()
            );
            assert!(
                server.connections() >= 6,
                "expected >= 6 concurrent HTTP connections for 12-segment wave, got {}",
                server.connections()
            );
        });
    }

    /// Regression test for the storage 14 -> 15 online-sweep self-deadlock:
    /// a cell opened under storage 14 (`open_host == None`) starts a version-cut acknowledgement
    /// (`state.slots.ack_work` holding `writer.held`), then the bucket ratchets to storage 15 and
    /// another uploader wakeup arrives while `ack_work` is suspended in `states::create`. Running
    /// `ensure_open_host` inline in `Shared::upload` deadlocks permanently on `writer.held`
    /// because the holder (`ack_work`) sits inside `state.slots` on the same task; multiplexing
    /// `open_host_work` in `Slots` lets both futures complete without stalling.
    #[cfg(all(not(madsim), not(feature = "shuttle")))]
    #[test]
    fn ratchet_to_storage_15_during_in_flight_version_ack_does_not_deadlock() {
        use bucket_cell::bucket::{
            ByteRange, Error as BucketError, Listing, Meta, Object, Page, PutMode, Version,
        };
        use std::sync::atomic::{AtomicBool, Ordering};

        struct GateStatePutBucket {
            inner: bucket_cell::testing::Direct,
            ratchet: Arc<formats::Ratchet>,
            armed: AtomicBool,
            entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
            release: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        }

        impl bucket_cell::Bucket for GateStatePutBucket {
            fn get(
                &self,
                key: &str,
            ) -> impl std::future::Future<Output = Result<Object, BucketError>> + Send {
                self.inner.get(key)
            }
            fn get_range(
                &self,
                key: &str,
                range: ByteRange,
            ) -> impl std::future::Future<Output = Result<Vec<u8>, BucketError>> + Send
            {
                self.inner.get_range(key, range)
            }
            fn head(
                &self,
                key: &str,
            ) -> impl std::future::Future<Output = Result<Meta, BucketError>> + Send {
                self.inner.head(key)
            }
            fn list(
                &self,
                prefix: &str,
            ) -> impl std::future::Future<Output = Result<Vec<Meta>, BucketError>> + Send
            {
                self.inner.list(prefix)
            }
            fn list_delimited(
                &self,
                prefix: &str,
                page: Page<'_>,
            ) -> impl std::future::Future<Output = Result<Listing, BucketError>> + Send
            {
                self.inner.list_delimited(prefix, page)
            }
            fn put(
                &self,
                key: &str,
                bytes: bucket_cell::Bytes,
                mode: PutMode,
            ) -> impl std::future::Future<Output = Result<Version, BucketError>> + Send
            {
                let gate = if key.contains("/state/") && self.armed.swap(false, Ordering::AcqRel) {
                    if let Some(tx) = self.entered.lock().unwrap().take() {
                        // Test wakeup channel; receiver stays alive until after state PUT enters.
                        let _ = tx.send(());
                    }
                    self.release.lock().unwrap().take()
                } else {
                    None
                };
                let key = key.to_owned();
                async move {
                    if let Some(rx) = gate {
                        // Released by the test once the ratchet + wakeup have fired.
                        let _ = rx.await;
                    }
                    self.inner.put(&key, bytes, mode).await
                }
            }
            fn delete(
                &self,
                key: &str,
            ) -> impl std::future::Future<Output = Result<(), BucketError>> + Send {
                self.inner.delete(key)
            }
            fn now(&self) -> u64 {
                self.inner.now()
            }
            fn stopping(&self) -> impl std::future::Future<Output = ()> + Send {
                self.inner.stopping()
            }
            fn ratchet(&self) -> &formats::Ratchet {
                &self.ratchet
            }
            fn ratchet_shared(&self) -> Arc<formats::Ratchet> {
                Arc::clone(&self.ratchet)
            }
        }

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let sim = bucket_cell::testing::SimBucket::new();
            let ratchet = Arc::new(formats::Ratchet::at(formats::gates::OLDEST_WRITABLE_STORAGE));
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            let bucket = Arc::new(GateStatePutBucket {
                inner: bucket_cell::testing::Direct(sim),
                ratchet: Arc::clone(&ratchet),
                armed: AtomicBool::new(false),
                entered: Mutex::new(Some(entered_tx)),
                release: Mutex::new(Some(release_rx)),
            });

            let cell_id = bucket_cell::layout::test_cell(99);
            lifecycle::create(&*bucket, cell_id, 1).await.unwrap();
            let dir = crate::MemDir::new();
            let desc = crate::Description { block_size: 4096, capacity: 1 << 20, cell: cell_id };
            crate::LocalCell::make(&dir, desc, None, None).unwrap();
            let recovering = crate::LocalCell::recover_unmade(dir).unwrap();

            let host = crate::Host::new();
            let handle = tokio::runtime::Handle::current();
            let sleep: Clock = Arc::new(|interval| tokio::time::sleep(interval).boxed());
            let spawn: Spawn = Arc::new(move |task| drop(handle.spawn(task)));
            let options = Options {
                upload_closed: true,
                interval: Duration::from_secs(60),
                token: 1,
                ..Options::default()
            };
            let shared = Shared::new_on(
                Some(Arc::clone(&host)),
                options,
                Budget::new(bucket_cell::fetch::Limits::UNBOUNDED),
                (sleep, spawn),
                keys::testing::host(),
            );
            let (started_tx, started_rx) = futures::channel::oneshot::channel();
            let task = {
                let shared = Arc::clone(&shared);
                let bucket = Arc::clone(&bucket);
                tokio::spawn(async move {
                    shared
                        .run_cancellable(
                            recovering,
                            crate::Options::default(),
                            bucket,
                            1,
                            started_tx,
                            open::First::Read(None),
                            open::Cancel::new(None),
                            None,
                        )
                        .await;
                })
            };
            let cell = started_rx.await.unwrap().unwrap();
            let writer = shared.writer().expect("writer opened");
            assert_eq!(
                writer.expected_open_host(),
                None,
                "storage 14 writer must start without open_host"
            );

            // Arm the gate on the version-cut state PUT (`acknowledge_by_get` holding `writer.held`).
            bucket.armed.store(true, Ordering::Release);
            let target = cell
                .commit_version(
                    extent_frame::segment::NewVersion { id: 1, keep_last: Some(6) },
                    true,
                )
                .await
                .unwrap();
            cell.flush().await.unwrap();
            assert!(!shared.ask(Awaited::Uploaded(target)).unwrap());

            // Wait until `state.slots.ack_work` is suspended inside `states::create` holding `writer.held`.
            tokio::time::timeout(Duration::from_secs(3), entered_rx)
                .await
                .expect("version-cut state PUT should start promptly")
                .unwrap();

            // Ratchet the bucket to storage 15 and wake `Shared::upload` while `ack_work` still
            // holds `writer.held`.
            ratchet.raise(formats::gates::CURRENT_STORAGE).unwrap();
            shared.wake.notify_one();
            tokio::time::sleep(Duration::from_millis(50)).await;

            // Release the state PUT: with the inline `ensure_open_host` deadlock this times out.
            release_tx.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(3), shared.wait(Awaited::Uploaded(target)))
                .await
                .expect("uploader deadlocked on writer.held after storage 14 -> 15 ratchet")
                .unwrap();

            // `ensure_open_host` should also complete and stamp `host.boot_id()`.
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if writer.expected_open_host() == Some(host.boot_id()) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("writer should adopt open_host after storage 15 ratchet");

            shared.stop();
            tokio::time::timeout(Duration::from_secs(3), task)
                .await
                .expect("uploader should stop cleanly after drain")
                .unwrap();
        });
    }
}
