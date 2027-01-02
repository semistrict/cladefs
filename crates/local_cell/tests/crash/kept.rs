// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the kept rounds (TASK-165.9's AC #4): a cell keeping its cell in a bucket, its
//! uploader uploading and acknowledging on a runtime's threads as the workload goes, its host crashing
//! at a random version; then the cell is taken from the bucket alone: a prefix of its commits at least
//! as late as the last its uploader acknowledged. And the same cell, closed there instead, is opened
//! again by what it closed with: all that it committed. Not a function of its seed alone, as the
//! rounds of `rounds` are: the uploader's threads interleave with the workload as they will.
//!
//! cladefs: passes of the collector run over the bucket all along the workload, compacting, each
//! after the last, on the host's runtime, as its collector would; one is cut at a random request
//! of its, as the host dies under it ([`Cut`]); and a full pass runs after the crash, before the
//! cell is taken (TASK-291.2). Once it was, passes run alone, and
//! leave nothing they should have collected (TASK-390).

use super::host_runtime::HostRuntime;
use super::rounds::{CELL, DESCRIPTION, Model, OPTIONS, Uploading, workload_uploading};
use bucket_cell::bucket::{ByteRange, Error as BucketError, Meta, Object, PutMode, Version};
use bucket_cell::collector;
use bucket_cell::fetch::{Budget, Limits};
use bucket_cell::object_bucket::ObjectBucket;
use futures::FutureExt as _;
use local_cell::upload::{self, Runtime, Uploader};
use local_cell::{BucketData, Dir as _, LocalCell, MemDir, Recovering};
use object_store::memory::InMemory;
use rand::rngs::StdRng;
use rand::{RngExt as _, SeedableRng as _};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::time::Duration;

/// How many kept rounds the test runs.
pub const KEPT_ROUNDS: u64 = 100;

/// How many rounds of cut openings the test runs.
pub const CUT_ROUNDS: u64 = 30;

/// How many segments go between checkpoints in [`Host::open`]: low enough that every burst (which
/// spans more than two segments by construction) triggers a checkpoint (board 5456, board 15492).
const CHECKPOINT_EVERY: u64 = 2;

/// A host's: its cells' uploaders' runtime, and the bucket their cells are kept in, as it
/// reaches it: since a crash, a copy of what the bucket held then ([`Host::reach`]).
struct Host {
    runtime: HostRuntime,
    bucket: RefCell<Arc<ObjectBucket>>,
    memory: RefCell<Arc<InMemory>>,
    /// Whether its writers delete their cell's dead objects themselves
    /// (`upload::Options::inline_cleanup`), as a host does unless told not to, or leave them all
    /// to the collector's passes.
    inline_cleanup: bool,
}

impl Host {
    /// A host as one is by default: its writers clean up after themselves.
    fn new() -> Self {
        Self::cleaning(upload::Options::default().inline_cleanup)
    }

    /// A host whose writers delete their cell's dead objects themselves, if `inline_cleanup`.
    fn cleaning(inline_cleanup: bool) -> Self {
        let runtime = HostRuntime::new();
        let memory = Arc::new(InMemory::new());
        let bucket = Arc::new(ObjectBucket::new(memory.clone(), ""));
        Self { runtime, bucket: RefCell::new(bucket), memory: RefCell::new(memory), inline_cleanup }
    }

    /// The bucket, as the host reaches it now.
    fn bucket(&self) -> Arc<ObjectBucket> {
        self.bucket.borrow().clone()
    }

    /// What opens on it from now on reaches a bucket holding `objects`, as it does once it crashed:
    /// what it had going before reaches that no more, as a dead host's work does not. A copy of the
    /// bucket is made at one instant ([`InMemory::fork`], under its lock): copied key by key, the
    /// uploader going on, a segment put after the listing and a state written before it was read
    /// left one whose state named a segment it lacked (TASK-432).
    fn reach(&self, objects: InMemory) {
        let copy = Arc::new(objects);
        *self.bucket.borrow_mut() = Arc::new(ObjectBucket::new(copy.clone(), ""));
        *self.memory.borrow_mut() = copy;
    }

    /// The cell `recovering` recovered, opened by an uploader uploading every `interval`, as
    /// holder `holder` of its cell's head.
    async fn open(
        &self,
        recovering: Recovering<MemDir>,
        holder: u64,
        interval: Duration,
    ) -> Result<(Arc<LocalCell<MemDir>>, Uploader<MemDir>), upload::Failure> {
        let runtime = Runtime {
            handle: self.runtime.handle().clone(),
            uploads: Budget::new(Limits::UNBOUNDED),
            keys: bucket_cell::keys::testing::host(),
        };
        // Checkpoints often, so that the collector's passes find segments recoveries no longer
        // read, which they delete. cladefs: no relocation rounds (doc-27): their commits, which
        // change nothing a guest reads, take commit numbers the workload's model, by its own
        // commits' numbers, has no place for. The simulation's relocations profile crashes hosts
        // relocating, its oracle collapsing their commits (`sim`'s `applied`).
        // Each opening is by a placement of its own. By the same one, it may go on from the taking that
        // an opening before it left this process (`takings`), its head's version the same still: but so
        // may another copy's of the bucket be ([`Host::reach`]), which count their versions alike.
        static PLACEMENTS: AtomicU64 = AtomicU64::new(1);
        let options = upload::Options {
            token: PLACEMENTS.fetch_add(1, SeqCst),
            interval,
            checkpoint_every: CHECKPOINT_EVERY,
            relocate: false,
            inline_cleanup: self.inline_cleanup,
            ..upload::Options::default()
        };
        upload::open(recovering, OPTIONS, self.bucket(), (holder, options), &runtime).await
    }

    /// What `cell` holds, its extents whose data is in the bucket read there.
    async fn contents(&self, cell: &LocalCell<MemDir>) -> Model {
        let mut extents = BTreeMap::new();
        for (extent, len) in cell.extents().unwrap() {
            let mut data = vec![0; len as usize];
            if let Err(err) = cell.read(extent, 0, &mut data) {
                let BucketData { location, .. } =
                    err.downcast_ref::<BucketData>().cloned().unwrap_or_else(|| panic!("{err:#}"));
                let bucket = self.bucket();
                let read = bucket_cell::testing::read(&bucket, extent, &location);
                data = read.await.unwrap();
            }
            extents.insert(extent, data);
        }
        Model { extents, root: cell.root().unwrap() }
    }
}

/// Progress of the background collector passes, shared with [`Cut`] so waiters stop immediately
/// if a pass is cut or fails.
#[derive(Clone, Copy, Default)]
struct PassProgress {
    started: u64,
    completed: u64,
    deleted: u64,
    cut: bool,
    stopped: bool,
}

#[derive(Default)]
struct Wake {
    seq: u64,
    stop: bool,
}

/// The host's bucket, as its collector reaches it: once armed, so many requests go, and none after,
/// which never complete, as a dead host's do not. A failing request would be no cut: a pass
/// retries what fails for ever.
struct Cut {
    bucket: Arc<ObjectBucket>,
    after_deletion: bool,
    left: AtomicU64,
    progress: tokio::sync::watch::Sender<PassProgress>,
}

impl Cut {
    /// Whether the next request goes.
    fn goes(&self) -> bool {
        (self.after_deletion && self.progress.borrow().deleted == 0)
            || self.left.try_update(SeqCst, SeqCst, |left| left.checked_sub(1)).is_ok()
    }

    /// `request`, if it goes; one never completing, if not.
    fn request<T>(
        &self,
        request: impl Future<Output = T> + Send,
    ) -> impl Future<Output = T> + Send {
        let goes = self.goes();
        if !goes {
            self.progress.send_modify(|p| {
                p.cut = true;
                p.stopped = true;
            });
        }
        async move {
            if !goes {
                std::future::pending::<()>().await;
            }
            request.await
        }
    }
}

impl bucket_cell::Bucket for Cut {
    fn get(&self, key: &str) -> impl Future<Output = Result<Object, BucketError>> + Send {
        self.request(self.bucket.get(key))
    }

    fn get_range(
        &self,
        key: &str,
        range: ByteRange,
    ) -> impl Future<Output = Result<Vec<u8>, BucketError>> + Send {
        self.request(self.bucket.get_range(key, range))
    }

    fn head(&self, key: &str) -> impl Future<Output = Result<Meta, BucketError>> + Send {
        self.request(self.bucket.head(key))
    }

    fn list(&self, prefix: &str) -> impl Future<Output = Result<Vec<Meta>, BucketError>> + Send {
        self.request(self.bucket.list(prefix))
    }

    fn list_delimited(
        &self,
        prefix: &str,
        page: bucket_cell::bucket::Page<'_>,
    ) -> impl Future<Output = Result<bucket_cell::bucket::Listing, BucketError>> + Send {
        self.request(self.bucket.list_delimited(prefix, page))
    }

    fn put(
        &self,
        key: &str,
        bytes: bucket_cell::Bytes,
        mode: PutMode,
    ) -> impl Future<Output = Result<Version, BucketError>> + Send {
        self.request(self.bucket.put(key, bytes, mode))
    }

    fn delete(&self, key: &str) -> impl Future<Output = Result<(), BucketError>> + Send {
        self.request(self.bucket.delete(key))
    }

    fn now(&self) -> u64 {
        self.bucket.now()
    }

    fn pause(&self, failures: u32) -> impl Future<Output = ()> + Send {
        self.bucket.pause(failures)
    }

    fn stopping(&self) -> impl Future<Output = ()> + Send {
        self.bucket.stopping()
    }

    fn ratchet(&self) -> &bucket_cell::gates::Ratchet {
        self.bucket.ratchet()
    }

    fn ratchet_shared(&self) -> std::sync::Arc<bucket_cell::gates::Ratchet> {
        self.bucket.ratchet_shared()
    }
}

/// Passes of the collector over `cut`, one every `interval` (or sooner when woken after an upload
/// supersedes a checkpoint, so `deleted` comes from what the rounds do rather than CPU speed
/// against wall-clock sleeps; board 5456, board 15492), on a thread of their own, as the host's
/// collector's, for as long as the host lives: until the pass going is cut, or the host crashes,
/// which aborts them ([`Passes::abort`]).
struct Passes {
    wake: Arc<(std::sync::Mutex<Wake>, std::sync::Condvar)>,
    progress: tokio::sync::watch::Receiver<PassProgress>,
    abort: futures::future::AbortHandle,
    thread: std::thread::JoinHandle<Result<Result<(), String>, futures::future::Aborted>>,
}

#[derive(Clone)]
struct PassWaiter {
    wake: Arc<(std::sync::Mutex<Wake>, std::sync::Condvar)>,
    progress: tokio::sync::watch::Receiver<PassProgress>,
}

impl PassWaiter {
    /// Wakes the collector and waits for one full pass started after this call to finish,
    /// returning immediately if `Cut` already stopped the collector or cuts that pass.
    async fn wait_pass(&self) {
        let mut rx = self.progress.clone();
        let target = rx.borrow().started + 1;
        {
            let (lock, cvar) = &*self.wake;
            lock.lock().unwrap().seq += 1;
            cvar.notify_all();
        }
        let _ = rx.wait_for(|p| p.stopped || p.completed >= target).await;
    }
}

impl Passes {
    fn start(cut: Arc<Cut>, interval: Duration) -> Self {
        let (abort, registration) = futures::future::AbortHandle::new_pair();
        let wake = Arc::new((std::sync::Mutex::new(Wake::default()), std::sync::Condvar::new()));
        let waiting = wake.clone();
        let progress_tx = cut.progress.clone();
        let progress = cut.progress.subscribe();
        // Made on its thread: the passes' future, which the thread alone polls, need not be Send.
        let thread = std::thread::spawn(move || {
            let passes = async move {
                for holder in 100.. {
                    let seen = {
                        let guard = waiting.0.lock().unwrap();
                        if guard.stop {
                            progress_tx.send_modify(|p| p.stopped = true);
                            return Ok(());
                        }
                        guard.seq
                    };
                    progress_tx.send_modify(|p| p.started += 1);
                    let pass = collector::collect(&*cut, holder).await;
                    let report = match pass {
                        Ok(report) => report,
                        Err(err) => {
                            progress_tx.send_modify(|p| p.stopped = true);
                            return Err(format!("pass {holder}: {err}"));
                        }
                    };
                    progress_tx.send_modify(|p| {
                        p.deleted += report.deleted as u64;
                        p.completed += 1;
                    });
                    let (lock, cvar) = &*waiting;
                    let guard = lock.lock().unwrap();
                    if !guard.stop && guard.seq == seen {
                        let _ = cvar.wait_timeout(guard, interval).unwrap();
                    }
                }
                unreachable!("passes for ever")
            };
            futures::executor::block_on(futures::future::Abortable::new(passes, registration))
        });
        Self { wake, progress, abort, thread }
    }

    fn waiter(&self) -> PassWaiter {
        PassWaiter { wake: self.wake.clone(), progress: self.progress.clone() }
    }

    /// The host dies with its collector: what its pass going did so far stays in the bucket.
    /// Returns the final progress, or how a pass failed.
    fn abort(self) -> Result<PassProgress, String> {
        {
            let (lock, cvar) = &*self.wake;
            let mut guard = lock.lock().unwrap();
            guard.stop = true;
            guard.seq += 1;
            cvar.notify_all();
        }
        self.abort.abort();
        if let Ok(failed) = self.thread.join().unwrap() {
            failed?;
        }
        Ok(*self.progress.borrow())
    }
}

/// What a round's cell is: what each commit began with, the last that the uploader acknowledged, and the
/// first of the workload's.
struct Crashed {
    epochs: Vec<Model>,
    acknowledged: usize,
    first: usize,
    /// Whether the host's collector was cut in a pass before the crash.
    cut: bool,
    /// How many objects its passes deleted before.
    collected: u64,
    /// What the bucket held as the host crashed.
    bucket: InMemory,
    /// The cell closed instead, if it could be.
    closed: Option<Closed>,
}

/// A cell closed: its directory, its last commit, and what the bucket held then.
struct Closed {
    dir: MemDir,
    last: usize,
    bucket: InMemory,
}

/// A cell made on `host`, kept in its bucket, its uploader uploading every `interval`, its host
/// crashing in a random workload, as `rng` says, or the cell closing there; its file system failing, if
/// `fails`, half the time, from a random operation on.
async fn crashed(
    host: &Host,
    round: u64,
    rng: &mut StdRng,
    interval: Duration,
    fails: bool,
) -> Crashed {
    let dir = MemDir::new();
    LocalCell::make(&dir, DESCRIPTION).unwrap();
    let bucket = host.bucket();
    bucket_cell::lifecycle::create(&*bucket, CELL, 1).await.unwrap();
    let (cell, uploader) = host.open(recovering(&dir), 1, interval).await.unwrap();
    let uploader = Arc::new(uploader);
    // The commits opening it made, the cell's capacity set, hold nothing.
    let first = cell.last_commit().unwrap() as usize;
    let mut epochs = vec![Model::default(); first + 1];
    // Board 17863: under load, periodic passes can spend the entire request budget
    // before the second checkpoint. Exercise both ends of the crash window. Cut one
    // third of the rounds in the opening requests and arm the rest after a pass
    // deletes something.
    let requests = rng.random_range(0..401u64);
    let after_deletion = !round.is_multiple_of(3);
    let left = if after_deletion { requests } else { requests % 4 };
    let (progress_tx, _) = tokio::sync::watch::channel(PassProgress::default());
    let cut = Arc::new(Cut {
        bucket: host.bucket(),
        after_deletion,
        left: left.into(),
        progress: progress_tx,
    });
    let passes = Passes::start(cut, interval);
    let waiter = passes.waiter();
    let failing = rng.random_range(0..600);
    dir.fail_after((fails && rng.random_bool(0.5)).then_some(failing));
    // At two random steps early in the workload: a burst whose commit spans segments, waited for
    // until uploaded and checkpointed; after the second burst supersedes the first checkpoint,
    // wait for a collector pass (unless cut) so `deleted` comes from what the rounds do rather
    // than CPU speed against wall-clock sleeps (board 1738, board 1852, board 5456, board 15492).
    let first_at = rng.random_range(0..20);
    let second_at = first_at + rng.random_range(1..=10);
    let steps = [first_at, second_at];
    let seen_checkpoint = Arc::new(std::sync::Mutex::new(None::<(u64, u64)>));
    let bucket_for_ack = host.bucket();
    {
        let acknowledge = |epoch, burst_segments: BTreeSet<u64>| {
            let uploaded = uploader.uploaded(epoch);
            let uploader = Arc::clone(&uploader);
            let waiter = waiter.clone();
            let seen_checkpoint = seen_checkpoint.clone();
            let bucket = bucket_for_ack.clone();
            async move {
                let is_injected_disk_fault =
                    |err: &upload::Failure| format!("{err:#}").contains("the file system failed");
                if let Err(err) = uploaded.await {
                    assert!(
                        is_injected_disk_fault(&err),
                        "round {round}: unexpected uploader failure awaiting burst upload: {err:#}"
                    );
                    return Err(err.into());
                }
                // Check unconditionally that this scheduled burst itself spanned at least
                // `CHECKPOINT_EVERY` segments before inspecting `head.checkpoint`, so an earlier
                // unrelated burst's checkpoint cannot mask an undersized burst (review 364 #2145).
                let burst_count = burst_segments.len() as u64;
                assert!(
                    burst_count >= CHECKPOINT_EVERY,
                    "round {round}: scheduled burst spanned only {burst_count} segments \
                     ({burst_segments:?}), below CHECKPOINT_EVERY={CHECKPOINT_EVERY}"
                );
                let prev = *seen_checkpoint.lock().unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                let latest = loop {
                    // Since board 16616, `uploader.uploaded(epoch)` wakes on bucket-head
                    // acknowledgement: an injected disk failure stops the uploader before its
                    // periodic checkpoint runs (board 16813). Match the exact injected `MemDisk` failure
                    // cause so unrelated uploader errors panic immediately (review 949 #5465).
                    if let Some(err) = uploader.failed() {
                        assert!(
                            is_injected_disk_fault(&err),
                            "round {round}: unexpected uploader failure before checkpoint: {err:#}"
                        );
                        return Err(err.into());
                    }
                    // `InMemory` bucket head reads never fail; panic directly instead of returning
                    // `Err` through `workload_uploading` which treats wait errors as injected local
                    // disk failures (review 363 #2141-#2142).
                    let head = bucket_cell::head::get(&*bucket, CELL)
                        .await
                        .unwrap_or_else(|err| panic!("round {round}: reading cell head: {err}"));
                    let current = head.as_ref().and_then(|h| h.checkpoint);
                    if current.is_some_and(|(seg, _)| prev.is_none_or(|(p, _)| seg > p)) {
                        break current;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "round {round}: expected checkpoint did not land (prev={prev:?}, \
                         burst_segments={burst_segments:?}, head={head:?})"
                    );
                    tokio::time::sleep(Duration::from_millis(1)).await;
                };
                *seen_checkpoint.lock().unwrap() = latest;
                if prev.is_some() {
                    waiter.wait_pass().await;
                }
                Ok(())
            }
            .boxed()
        };
        let uploading: Uploading<'_> = (&steps, &acknowledge);
        workload_uploading(rng, &cell, &mut epochs, Model::default(), Some(uploading)).await;
    }
    let acknowledged = uploader.last_uploaded() as usize;
    let progress = passes.abort().unwrap_or_else(|err| panic!("round {round}: {err}"));
    // As the host crashes now: what the cell goes on to upload as it closes, the bucket has not.
    let reached = host.memory.borrow().clone();
    let bucket = reached.fork();

    let failed = dir.has_failed();
    dir.fail_after(None);
    // As a host closes a cell: its uploader uploads what is left first, or gives up on its bucket.
    if rng.random_bool(0.5) {
        uploader.cut_short();
    }
    uploader.stop().await;
    let last = cell.last_commit().map_or(uploader.last_uploaded(), |last| last) as usize;
    let whole = cell.close_having(uploader.kept_through()).await;
    drop(uploader);
    drop(cell);
    assert!(whole.is_ok() || failed, "round {round}: {whole:?}, its disk failing it nothing");
    // None of a cell that its disk failed, unless its bucket has all of it.
    let closed = whole.is_ok().then(|| Closed { dir, last, bucket: reached.fork() });
    Crashed {
        epochs,
        acknowledged,
        first,
        cut: progress.cut,
        collected: progress.deleted,
        bucket,
        closed,
    }
}

/// The cell in `dir`, to be opened as it closed there.
fn recovering(dir: &MemDir) -> Recovering<MemDir> {
    LocalCell::recover(dir.clone(), DESCRIPTION).unwrap()
}

impl Closed {
    /// Checks that the cell, which `opened` is, is all that `epochs` says it committed.
    async fn check(
        &self,
        host: &Host,
        at: &str,
        epochs: &[Model],
        opened: Result<(Arc<LocalCell<MemDir>>, Uploader<MemDir>), upload::Failure>,
    ) -> Uploader<MemDir> {
        let (cell, uploader) =
            opened.unwrap_or_else(|err| panic!("{at}: the cell doesn't open: {err}"));
        assert_eq!(cell.last_commit().unwrap() as usize, self.last, "{at}");
        assert_eq!(host.contents(&cell).await, epochs[self.last], "{at}");
        uploader
    }
}

/// An uploader's interval that uploads nothing a test does not wait for.
const HOUR: Duration = Duration::from_secs(3600);

/// What a round of the kept rounds found: whether its uploader had acknowledged a commit of the
/// workload's when it crashed, whether the cell closed whole, and then with commits that the bucket
/// lacked, whether its collector was cut in a pass, and whether its passes deleted objects before
/// the crash; and whether its writer cleaned up after itself ([`inline_cleanup`]).
pub struct Found {
    pub acknowledged: bool,
    pub closed: bool,
    pub ahead: bool,
    pub cut: bool,
    pub deleted: bool,
    pub inline_cleanup: bool,
}

/// Whether round `round`'s writer deletes its cell's dead objects itself, as a host's does by
/// default, the collector's passes a backstop finding little to delete; or leaves them to the
/// passes, which then delete as the host crashes (TASK-291.2). Every other round each way, so
/// that the rounds crash both (board 19164).
pub fn inline_cleanup(round: u64) -> bool {
    round % 2 == 1
}

/// The cell as the bucket alone has it, its commits at least to `least`: which it is at.
async fn taken(host: &Host, round: u64, epochs: &[Model], least: usize) -> usize {
    let elsewhere = MemDir::new();
    LocalCell::make(&elsewhere, DESCRIPTION).unwrap();
    let (cell, _uploader) = host.open(recovering(&elsewhere), 3, HOUR).await.unwrap();
    let epoch = cell.last_commit().unwrap() as usize;
    assert!(
        (least..epochs.len()).contains(&epoch),
        "round {round}: taken at epoch {epoch}, of {least}..{}",
        epochs.len()
    );
    assert_eq!(host.contents(&cell).await, epochs[epoch], "round {round}: taken at epoch {epoch}");
    epoch
}

/// Round `round` of the kept rounds (see the module's docs).
pub async fn kept(round: u64) -> Found {
    let host = Host::cleaning(inline_cleanup(round));
    let mut rng = StdRng::seed_from_u64(round);
    let interval = Duration::from_millis(rng.random_range(1..=20));
    let Crashed { epochs, acknowledged, first, cut, collected, bucket, closed } =
        crashed(&host, round, &mut rng, interval, true).await;

    // A pass after the crash, over what it left, completes, as the next host's collector's would.
    host.reach(bucket);
    let pass = collector::collect(&*host.bucket(), 1 << 20).await;
    pass.unwrap_or_else(|err| panic!("round {round}: the pass: {err}"));
    taken(&host, round, &epochs, acknowledged).await;
    collected_alone(&host, round).await;

    // And closed instead, it opens again as it was, and uploads what it closed with.
    let ahead = closed.as_ref().is_some_and(|closed| closed.dir.index().is_some());
    if let Some(closed) = &closed {
        host.reach(closed.bucket.fork());
        let opened = host.open(recovering(&closed.dir), 2, interval).await;
        let uploader = closed.check(&host, &format!("round {round}"), &epochs, opened).await;
        uploader.uploaded(closed.last as u64).await.unwrap();
        uploader.stop().await;
        drop(uploader);
        taken(&host, round, &epochs, closed.last).await;
        collected_alone(&host, round).await;
    }
    Found {
        acknowledged: acknowledged > first,
        closed: closed.is_some(),
        ahead,
        cut,
        deleted: collected > 0,
        inline_cleanup: host.inline_cleanup,
    }
}

/// How many passes, alone, [`collected_alone`] lets run before one does nothing.
const PASSES_ALONE: u64 = 8;

/// Runs passes over `host`'s bucket, alone, every cell gone, until one does nothing, and checks
/// they left nothing they should have collected: the space the round's commits freed comes back,
/// not only what they hold stays (TASK-390).
async fn collected_alone(host: &Host, round: u64) {
    let bucket = host.bucket();
    let mut quiet = false;
    for pass in 0..PASSES_ALONE {
        let pass = collector::collect(&*bucket, (2 << 20) + pass);
        let report = pass.await.unwrap_or_else(|err| panic!("round {round}: {err}"));
        if report == collector::Report::default() {
            quiet = true;
            break;
        }
    }
    assert!(quiet, "round {round}: {PASSES_ALONE} passes alone each did something");
    let left = bucket_cell::testing::uncollected(&*bucket);
    assert_eq!(left.await, Vec::<String>::new(), "round {round}");
}

/// Round `round` of the cut openings: the cell that a kept round closed opened again, its file system
/// failing at each of the opening's writes in turn; opened once more, where that left it, it is all that
/// it closed with. Returns how many writes the opening made.
pub async fn cut(round: u64) -> u64 {
    let host = Host::new();
    let mut rng = StdRng::seed_from_u64(round);
    let interval = Duration::from_millis(rng.random_range(1..=20));
    let Crashed { epochs, closed, .. } = crashed(&host, round, &mut rng, interval, false).await;
    let closed = closed.expect("a disk that fails nothing");
    let index = closed.dir.index();
    // What its page cache holds is in its copies too.
    closed.dir.files();
    for writes in 0.. {
        host.reach(closed.bucket.fork());
        let dir = closed.dir.killed();
        dir.set_index(index.clone());
        dir.fail_after(Some(writes));
        let opened = host.open(recovering(&dir), 2, HOUR).await;
        let failed = dir.has_failed();
        dir.fail_after(None);
        if !failed {
            closed.check(&host, &format!("round {round}"), &epochs, opened).await;
            return writes;
        }
        if opened.is_err() {
            let again = host.open(recovering(&dir), 3, HOUR).await;
            let at = format!("round {round}, failed at write {writes}");
            closed.check(&host, &at, &epochs, again).await;
        }
    }
    unreachable!()
}
