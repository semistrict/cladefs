// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A cell's writer: its commits, in segments, uploaded in parallel and acknowledged in order.
//!
//! A writer takes the cell ([`head`], doc-7, The head; TASK-407), swapping its record to the epoch
//! after its last, and recovers the state it names, anew or on from what it found before
//! ([`Writer::open_recovered`]). Its segments are uploaded at keys naming its epoch, numbered on
//! from the head's end, each written once; it acknowledges them, once they and every one before
//! them are uploaded, by a GET of the record, which must be its taking still (below). A writer
//! taken over fails at that GET, and stops for good ([`Writer::stopped`], [`Error::Fenced`]): what
//! it uploaded since, no head names, nor ever will. Only a writer taking the cell anew goes on with
//! it.
//!
//! Its segments' footers are stamped by its chain ([`Writer::chain`]): those a local cell closed,
//! framed, which it uploads as they are (a cell's closed segment is the object, doc-7, decision
//! 1), and those of batches of commits it is given ([`SegmentBuilder`](crate::SegmentBuilder))
//! alike. It takes each one way ([`Writer::add_segment`]), admitting it only if its chain would
//! have stamped it so.
//!
//! The bytes of the objects it uploads are read only as their uploads go ([`Body`]), within a
//! budget it may share with other writers, a host's ([`Writer::uploading_within`]), and held only
//! while they go: what a host's writers hold at once is bounded, however far behind they are.
//!
//! cladefs: a writer holds its cell's ring ([`crate::keys::Ring`], TASK-411.3): it recovers the
//! cell reading under it, and encrypts its checkpoints under its cell's newest DEK; the segments it
//! is given come encrypted by their cell.
//!
//! cladefs: a taking is a record, and what it holds since is in states beside it (doc-33, board
//! 16319; [`crate::states`]): acknowledging swaps nothing. A writer opens its taking itself
//! ([`Writer::holding`]): it freezes where the epoch it goes on from ends, recovers to there,
//! writes its first state and reads the record. It acknowledges its segments, once they and every
//! one before them are uploaded, by a GET of the record sent after the last of them returned: the
//! prefix fixed before the GET is sent (rule `prefix_before_get`), counted only if the record is
//! still its taking, whole. What it acknowledged, the versions cut, dropped and shared, and its
//! checkpoints, it names in its states, written lazily, one at a time, each built on the one
//! before, each counted by a GET.

use crate::bucket::{self, Bucket, Created};
use crate::fetch::{Budget, Limits, Priority};
use crate::head::{self, Held};
use crate::keys::Ring;
use crate::layout::{self, CellId, Chain, Footer, Location};
use crate::recovery::{self, Recovered, State};
use crate::states;
use crate::wal::TakenCell;
use crate::{EPOCH_SHIFT, Error, rules, trace};
use extent_device::ExtentId;
use futures::{StreamExt as _, TryStreamExt as _};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};

/// How many of a segment's extents of their own upload at once, within the writer's budget, which
/// bounds what they hold: a guest's sparse extents make thousands of little objects a commit, and
/// four at once, 60 a second at 15 ms a PUT, held commits up for minutes as they reached the bound
/// on their lag (GCE r353, pgbench's checkpoint at shutdown: TASK-142).
const OWN_AT_ONCE: usize = 32;

/// cladefs: how many segments a writer acknowledges before it writes a state naming
/// them, with nothing else to name (doc-33): so that a take's walk past the newest state's end
/// stays short.
const STATE_EVERY: u64 = 256;

/// cladefs: a state of a writer's, as [`Writer::write_state`] builds it: the head it names and
/// the versions it names that its writer cut; numbered once it is to be written
/// ([`Writer::numbered`]).
struct Prepared {
    next: layout::Head,
    named: BTreeSet<u64>,
    removed_named: BTreeSet<u64>,
    retire_through: Option<u64>,
    /// Exact extent map at `next.end` captured in O(1) when `retire_through` is `None`.
    extents: Option<(u64, crate::recovery::Extents)>,
}

/// Monotonic floor of a state whose `states::create` was initiated but not yet counted
/// by `states::count` (review 850 #4978): if the caller's future is cancelled between `PUT state`
/// and `GET head`, any subsequent state publication builds on `head` instead of rolling back to
/// `held.head`.
struct UncountedPub {
    head: layout::Head,
    through: Option<u64>,
    named: BTreeSet<u64>,
    removed_named: BTreeSet<u64>,
}

/// cladefs: the head as the writer last swapped it, or took it ([`Held`]): changed one change at a
/// time, under its lock, which a change holds across its requests to the bucket (a swap, a state's
/// PUT and GET), retried until they answer; and read, as it was when the last change let go of it,
/// without waiting for one under way (board 17463).
///
/// What reads the head without changing it — the versions it names, for a version made here, a
/// fork, a relocation — is local work: it must not wait out a bucket outage behind a change
/// retrying the whole while (board 17463: `MakeVersion` hung for as long as the bucket was down,
/// behind a state's PUT). A read of [`HeldLock::last`] is as if made just before the change under
/// way began, which it is concurrent with: what a read under the lock, then the change, would have
/// found.
struct HeldLock {
    held: futures::lock::Mutex<Held>,
    /// What `held` was when its lock was last let go of, having been changed.
    last: Mutex<Arc<Held>>,
}

impl HeldLock {
    fn new(held: Held) -> Self {
        let last = Mutex::new(Arc::new(held.clone()));
        Self { held: futures::lock::Mutex::new(held), last }
    }

    /// The head, to change it: one change at a time.
    async fn lock(&self) -> HeldGuard<'_> {
        HeldGuard { held: self.held.lock().await, last: &self.last, changed: false }
    }

    /// The head as it was when the last change let go of it, without waiting for one under way.
    fn last(&self) -> Arc<Held> {
        Arc::clone(&self.last.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    /// [`HeldLock::last`], unless a change is under way this instant: what a simulation's
    /// snapshot of a daemon takes, which compares the head with the bucket's copy, which such a
    /// change may already have written (review 1172 #1).
    #[cfg(madsim)]
    fn settled(&self) -> Option<Arc<Held>> {
        let _unchanging = self.held.try_lock()?;
        Some(self.last())
    }
}

/// [`HeldLock::lock`]'s: the head, held, which, if changed, is what [`HeldLock::last`] says once
/// let go of, cancelled or not.
struct HeldGuard<'a> {
    held: futures::lock::MutexGuard<'a, Held>,
    last: &'a Mutex<Arc<Held>>,
    changed: bool,
}

impl std::ops::Deref for HeldGuard<'_> {
    type Target = Held;

    fn deref(&self) -> &Held {
        &self.held
    }
}

impl std::ops::DerefMut for HeldGuard<'_> {
    fn deref_mut(&mut self) -> &mut Held {
        self.changed = true;
        &mut self.held
    }
}

impl Drop for HeldGuard<'_> {
    fn drop(&mut self) {
        if self.changed {
            let held = Arc::new(self.held.clone());
            *self.last.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = held;
        }
    }
}

/// A writer's cell offered to another host ([`Writer::offer`]), the writer paused: it writes nothing of
/// the head, nor counts anything uploaded by it, until the offer is withdrawn or this is dropped. Its
/// uploads go on.
///
/// Dropped as it is, a move by the offer may land yet: only what ends the writer for good drops it so.
#[must_use]
pub struct Offered<'a, B: Bucket> {
    writer: &'a Writer<B>,
    held: HeldGuard<'a>,
}

impl<B: Bucket> Offered<'_, B> {
    /// The head, as the cell moves from it ([`crate::head::handover::Offer::of`]).
    pub fn head(&self) -> &crate::layout::Head {
        &self.held.head
    }

    /// Ends the offer, by one write of the head as it is, so that no move by the offer lands any more:
    /// the writer writes on. So it does if another ended the offer first, as a target does that gives
    /// the cell up. It stops if this fails: [`Error::Fenced`] if the cell moved, or another took it, or
    /// it was deleted.
    pub async fn withdraw(mut self) -> Result<(), Error> {
        failpoint!("handover::withdraw");
        let withdrawn = self.writer.swap_head(&mut self.held, |_as_it_is| {}).await;
        withdrawn.map_err(|error| self.writer.stop(error))
    }
}

/// RAII guard tracking an active state publication under `Writer::held` (board 16672).
struct InFlightStateGuard<'a, B: Bucket>(&'a Writer<B>);

impl<B: Bucket> Drop for InFlightStateGuard<'_, B> {
    fn drop(&mut self) {
        self.0.inner().in_flight_state = false;
    }
}

/// The bytes of an object a writer uploads, read only as its upload goes, within the writer's
/// budget, and held only while it does.
#[derive(Clone)]
pub struct Body {
    /// About how many bytes it holds once read: what the budget counts.
    len: u64,
    read: Arc<
        dyn Fn() -> futures::future::BoxFuture<'static, std::io::Result<Vec<u8>>> + Send + Sync,
    >,
}

impl Body {
    /// The bytes `read` reads, about `len` of them.
    pub fn new(
        len: u64,
        read: impl Fn() -> std::io::Result<Vec<u8>> + Send + Sync + 'static,
    ) -> Self {
        let read = Arc::new(read);
        Self {
            len,
            read: Arc::new(move || {
                let read = Arc::clone(&read);
                Box::pin(async move { read() })
            }),
        }
    }

    /// The bytes `read` reads asynchronously, about `len` of them.
    pub fn new_async<F>(len: u64, read: impl Fn() -> F + Send + Sync + 'static) -> Self
    where
        F: std::future::Future<Output = std::io::Result<Vec<u8>>> + Send + 'static,
    {
        Self { len, read: Arc::new(move || Box::pin(read())) }
    }

    /// Its bytes.
    pub async fn read(&self) -> std::io::Result<Vec<u8>> {
        (self.read)().await
    }

    /// Approximate byte length used for upload budget accounting.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the approximate byte length is zero.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl From<Vec<u8>> for Body {
    /// `bytes`, held: each read copies them.
    fn from(bytes: Vec<u8>) -> Self {
        let bytes: Arc<[u8]> = bytes.into();
        Self::new(bytes.len() as u64, move || Ok(bytes.to_vec()))
    }
}

/// A segment's objects, as a writer uploads them ([`Writer::add_segment`]): its footer, which its
/// bytes end with; the segment's; and those of the extents its footer says are stored on their
/// own, by their keys, which go first. cladefs: and the length of the segment's data, framed
/// (`extent_frame::Frame::data_len`), which its checkpoints keep ([`State::lengths`]).
pub struct Objects {
    pub footer: Footer,
    pub segment: Body,
    pub own: Vec<(String, Body)>,
    pub data_len: u64,
}

/// How often a read of an upload [`Body`] refused with local `EIO` is tried again before whoever
/// runs the writer is asked whether the disk is to be given up on (boards 15186, 19948).
pub const MAX_BODY_EIO_RETRIES: u32 = 20;

/// How a host's disk failed the reads of an object for its upload, in a row.
pub struct Unread<'a> {
    pub key: &'a str,
    pub error: &'a std::io::Error,
    /// How often in a row, and how many of them with `EIO`.
    pub times: u32,
    pub eio: u32,
}

/// What whoever runs a writer makes of the reads for an upload that its host's disk fails
/// ([`Writer::upload_reading`]).
pub trait Reading: Send + Sync {
    /// Whether to read it again, after a pause. Given up on, the writer stops. Asked only of errors
    /// that may pass.
    fn goes_on(&self, unread: &Unread<'_>) -> bool;
    /// The object at `key` was read, after it was [`Unread`].
    fn read(&self, key: &str);
}

/// Who waits for a shortage for as long as it lasts, and for a disk [`MAX_BODY_EIO_RETRIES`] tries.
struct GivesUp;

impl Reading for GivesUp {
    fn goes_on(&self, unread: &Unread<'_>) -> bool {
        !is_local_eio(unread.error) || unread.eio <= MAX_BODY_EIO_RETRIES
    }

    fn read(&self, _: &str) {}
}

pub struct Writer<B: Bucket> {
    bucket: Arc<B>,
    cell: CellId,
    epoch: u64,
    /// What its uploads may hold at once, with those of the writers it shares it with.
    budget: Arc<Budget>,
    /// What it found taking the cell over: the head as it took it.
    taken: TakenCell,
    /// The head as it last swapped it, which its next swap is conditional on: one at a time.
    held: HeldLock,
    inner: Mutex<Inner>,
    /// cladefs: the keys it reads and encrypts under (TASK-411.3).
    keys: Arc<Ring>,
    /// cladefs: the decoded state its recovery started from, if any ([`Recovered::layer`]), which
    /// its state's map shares, as the cell opened with its state does (TASK-453).
    layer: Option<Arc<State>>,
    /// Highest segment past the starting checkpoint that freed extents during recovery
    /// (board 14284).
    recovered_freed: Option<u64>,
    /// The storage version its bucket was at as it opened, which this build writes.
    opened_at: u32,
    /// cladefs: its taking's holder, which a GET counting its writes must find the record's.
    holder: u64,
    /// Per-process boot ID recorded in `Record::open_host` when this taking wrote layout >= 47
    /// (`spec_models::host_lease`). `0` encodes `None`; may transition `0 -> boot_id` once if a
    /// live storage-14 writer adopts `open_host` after observing the storage-15 ratchet.
    open_host: std::sync::atomic::AtomicU64,
    /// Count of in-flight offloaded `spawn_blocking` [`Body::read`] closures (incremented before
    /// submission and decremented only after `body`, `res`, and `grant` have all dropped), so
    /// uploader teardown can wait for detached blocking reads to drain before releasing
    /// `RunningUploader` / `DirHold` (board 17253).
    blocking_reads: Arc<tokio::sync::watch::Sender<usize>>,
}

#[cfg(all(feature = "full", not(madsim)))]
struct BlockingReadGuard(Arc<tokio::sync::watch::Sender<usize>>);

#[cfg(all(feature = "full", not(madsim)))]
impl BlockingReadGuard {
    fn enter(counter: &Arc<tokio::sync::watch::Sender<usize>>) -> Self {
        counter.send_modify(|n| *n += 1);
        Self(Arc::clone(counter))
    }
}

#[cfg(all(feature = "full", not(madsim)))]
impl Drop for BlockingReadGuard {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n = n.saturating_sub(1));
    }
}

struct Inner {
    /// As of the last segment acknowledged.
    state: State,
    /// Where its next segment goes: its number, the segment it follows, the last it took, and the
    /// cell's next sequence number as of that.
    chain: Chain,
    /// The segments taken and not yet acknowledged.
    pending: BTreeMap<u64, Pending>,
    /// The newest checkpoint, its own or the one the head named as it took it.
    checkpoint: Option<u64>,
    /// Why it stopped, if it did.
    stopped: Option<Error>,
    /// cladefs: the versions dropped, which no acknowledgement names, local ones among them, cut
    /// by segments not yet acknowledged (TASK-476).
    dropped: BTreeSet<u64>,
    /// cladefs: dropped IDs inherited from `held.head.dropped` across takes or
    /// same-epoch continuations so cuts not yet uploaded to the bucket stay suppressed when local
    /// WAL replays on a new epoch, while fresh retries of already-gone IDs are omitted (review 853
    /// #5000, review 855 #5003).
    inherited_dropped: BTreeSet<u64>,
    /// cladefs: what its next state is numbered: past every number it handed out
    /// ([`Writer::numbered`]), whether or not that state landed or counted.
    next_state: u64,
    /// cladefs: the versions cut by segments acknowledged, each with its segment,
    /// that no state counted names yet.
    cuts: Vec<(u64, layout::NewVersion)>,
    /// cladefs: the segments acknowledged since the newest state counted.
    since_state: u64,
    /// cladefs: the segment cutting each version, as its writer took it: which of
    /// those dropped a state's `end` covers, so that it names them dropped no more.
    cut_at: BTreeMap<u64, u64>,
    /// cladefs: any state whose `PUT` was initiated but not yet counted (review 850
    /// #4978), preventing a cancelled `acknowledge` or `write_state` from rolling back published
    /// bucket state.
    uncounted_pub: Option<UncountedPub>,
    /// Whether a state publication (`write_state` or fused `acknowledge_by_get`) is
    /// currently executing under `self.held`, so concurrent non-version-cutting `acknowledge_by_get`
    /// calls do not mistake its in-flight `uncounted_pub` for a cancelled publication and stall on
    /// `self.held` (board 16672).
    in_flight_state: bool,
    /// Mirror of `held.head.wal_peer` for lock-free/sync reads (`Writer::wal_peer`).
    wal_peer: Option<layout::WalPeer>,
    /// True after a [`Writer::swap_head`] future was dropped while its `head::swap` was in flight
    /// (review 899 #5288): the next one must reconcile against `head::read` before
    /// short-circuiting or swapping, and `held_for_handoff` returns `None`.
    head_uncertain: bool,
    /// Whether this writer tracks in-memory inline cleanup candidates and counted state
    /// (review 1430 #6255). Disabled when `[bucket].inline_cleanup` is false so production writers
    /// do not retain uploaded keys unboundedly.
    track_cleanup: bool,
    /// Exact snapshot of the last state both written and counted by `states::count`
    /// (board 18874, rule `writer_counts`).
    counted_state: Option<crate::cleanup::CountedState>,
    /// Own-cell [`layout::CellData`] keys known in memory to this writer (from initial
    /// recovery, `states::freeze` predecessor leftovers, and this epoch's writes) not yet deleted
    /// by inline cleanup (board 18874). Bounded by [`MAX_TRACKED_DATA`] during sustained outages.
    known_data: BTreeSet<String>,
    /// Whether `states::freeze` found predecessor-epoch leftovers awaiting an initial cleanup
    /// pass once this writer's first state counts (board 18874, step 4).
    take_leftovers_pending: bool,
}

/// Hard upper bound on in-memory inline-cleanup candidate keys per writer (review 1430 #6255,
/// review 1443 #6276). Bounds RAM during recovery, handoff, and sustained bucket outages; any
/// excess objects beyond the cap are reclaimed by the backstop collector.
const MAX_TRACKED_DATA: usize = states::MAX_CLEANUP_CANDIDATES;

fn insert_bounded(set: &mut BTreeSet<String>, key: String) {
    if set.len() < MAX_TRACKED_DATA {
        set.insert(key);
    }
}

impl Inner {
    /// Records one own-cell data key for inline cleanup when tracking is enabled and below
    /// [`MAX_TRACKED_DATA`].
    fn track_data(&mut self, key: String) {
        if self.track_cleanup {
            insert_bounded(&mut self.known_data, key);
        }
    }
}

/// What an acknowledgement names ([`Writer::naming`]): the last segment and the versions cut at
/// the ends of those it names, each with its segment.
struct Naming {
    through: u64,
    cuts: Vec<(u64, layout::NewVersion)>,
}

struct Pending {
    footer: Footer,
    /// The length of its data ([`Objects::data_len`]).
    data_len: u64,
    /// Its object, and those of its extents stored on their own, uploaded first, until they are
    /// uploaded.
    objects: Option<(Body, Vec<(String, Body)>)>,
}

impl<B: Bucket> Writer<B> {
    /// Takes `cell` over: its head, as `holder`, which must differ from every other taking's, of
    /// the placement whose fencing token is `token`, given the keys it lacks
    /// ([`crate::keys::taking`]): its KEK unwrapped by `kms`, the host's; then its state, recovered
    /// from it once it holds it. What takes a cell outside the daemon: tools, tests.
    pub async fn open_under(
        bucket: Arc<B>,
        cell: CellId,
        (holder, token): (u64, u64),
        kms: &Arc<crate::keys::CachingKms>,
    ) -> Result<Self, Error> {
        let read = head::read(&*bucket, cell).await?;
        let taking = head::Taking { holder, token, ..head::Taking::default() };
        let (held, keys) = crate::keys::taking(&*bucket, kms, cell, read, taking).await?;
        let ring = crate::keys::ring(&*bucket, &keys, cell, &held.head, true).await?;
        Self::holding(bucket, cell, held, None, ring).await
    }

    /// [`Writer::open_under`] the tests' KMS (`keys::testing`): every test's writer encrypts
    /// (TASK-411.28).
    #[cfg(any(test, feature = "testing"))]
    pub async fn open(
        bucket: Arc<B>,
        cell: CellId,
        holder: u64,
        token: u64,
    ) -> Result<Self, Error> {
        let kms = crate::keys::testing::host_kms();
        Self::open_under(bucket, cell, (holder, token), &kms).await
    }

    /// The writer of `cell`, whose head its taking took, `held`, holding `keys`, its cell's ring
    /// (TASK-411.3): its state recovered from the head it took, anew, or on from `before`, a
    /// recovery of it made before the taking ([`recovery::recover_on`]), which reads only what came
    /// since (TASK-165.11).
    ///
    /// cladefs: of a claim of a record (doc-33, Take steps 2-5), it opens the taking
    /// first: freezes where the epoch it goes on from ends ([`states::freeze`]), recovers to there,
    /// writes its first state, carrying what it froze, and reads the record, which must be its
    /// claim still; it acknowledges nothing before. A first claim, which opened the cell at once,
    /// has nothing to freeze.
    pub async fn holding(
        bucket: Arc<B>,
        cell: CellId,
        held: Held,
        before: Option<Recovered>,
        keys: Arc<Ring>,
    ) -> Result<Self, Error> {
        Self::holding_with_cleanup(bucket, cell, held, before, keys, true).await
    }

    /// Like [`Writer::holding`], specifying up front whether this writer will run inline cleanup
    /// (`track_cleanup`) so disabled writers skip collecting freeze, handoff, and recovery keys
    /// altogether, and enabled writers enforce [`MAX_TRACKED_DATA`] across all initial sources
    /// (review 1443 #6276).
    pub async fn holding_with_cleanup(
        bucket: Arc<B>,
        cell: CellId,
        mut held: Held,
        before: Option<Recovered>,
        keys: Arc<Ring>,
        track_cleanup: bool,
    ) -> Result<Self, Error> {
        // Its take's steps boxed, the freeze, the recovery and the first state (board 16360): each
        // holds a walk or a recovery of the cell's objects, which inline would make this future,
        // and every future up an opening's chain holding it, as large, each copied two or three
        // times into its poll's frame in a debug build: past a madsim test thread's stack.
        let opens_later = std::mem::take(&mut held.opens_later);
        // The footers its freeze's walk read, which its recovery reads no more, and any
        // predecessor-epoch leftovers its freeze already listed (board 18874, step 4).
        let mut walked = recovery::Footers::new();
        let mut freeze_leftovers = BTreeSet::new();
        if opens_later {
            let empty = recovery::Footers::new();
            let known = before.as_ref().map_or(&empty, |b| &b.footers);
            let states::Frozen { head: mut frozen, footers, leftovers } = Box::pin(
                states::freeze_with_footers(&*bucket, cell, &held, &keys, track_cleanup, known),
            )
            .await?;
            // cladefs: naming what it named, its versions among them (rule `versions_carried`).
            if !rules().versions_carried {
                frozen.versions.clear();
            }
            held.head = frozen;
            walked = footers;
            freeze_leftovers = leftovers;
        }
        let epoch = held.head.epoch;
        let (origin, named) = (held.head.origin(), Some(held.head.clone()));
        let recovered = match before {
            None => {
                let recovering =
                    recovery::recover_from_with(&*bucket, cell, origin, named, &keys, &walked);
                Box::pin(recovering).await
            }
            Some(before) => {
                let recovering =
                    recovery::recover_on_with(&*bucket, origin, before, named, &keys, &walked);
                Box::pin(recovering).await
            }
        };
        let Recovered { state, layer, freed: recovered_freed, touched, .. } = recovered?;
        let chain = chain_of(cell, epoch, held.head.end, &state);
        let taken = TakenCell::of(held.head.clone(), &state, chain);
        let opened_at = bucket.ratchet().check_writable()?;
        let checkpoint = held.head.checkpoint.map(|(segment, _)| segment);
        let holder = held.head.holder;
        let open_host = std::sync::atomic::AtomicU64::new(held.head.open_host.unwrap_or(0));
        let next_state = held.head.state.filter(|&(of, _)| of == epoch).map_or(0, |(_, n)| n + 1);
        let inherited_dropped: BTreeSet<u64> = held.head.dropped.iter().copied().collect();
        let dropped = inherited_dropped.clone();
        let initial_wal_peer = held.head.wal_peer.clone();
        let mut known_data = BTreeSet::new();
        let mut take_leftovers_pending = false;
        let mut initial_counted = None;
        let handed_leftovers = std::mem::take(&mut held.take_leftovers);
        if track_cleanup {
            let own_data = |key: &str| {
                layout::cell_of(key) == Some(cell)
                    && matches!(layout::kind(key).role(), layout::Role::CellData(_))
            };
            if !freeze_leftovers.is_empty() {
                for key in freeze_leftovers {
                    if own_data(&key) {
                        insert_bounded(&mut known_data, key);
                    }
                }
                take_leftovers_pending = !known_data.is_empty();
            }
            if !handed_leftovers.is_empty() {
                for key in handed_leftovers {
                    if own_data(&key) {
                        insert_bounded(&mut known_data, key);
                    }
                }
                take_leftovers_pending = !known_data.is_empty();
            }
            for loc in state.extents.values() {
                if known_data.len() >= MAX_TRACKED_DATA {
                    break;
                }
                if own_data(&loc.key) {
                    insert_bounded(&mut known_data, loc.key.to_string());
                }
            }
            for key in touched {
                if known_data.len() >= MAX_TRACKED_DATA {
                    break;
                }
                if own_data(&key) {
                    insert_bounded(&mut known_data, key);
                }
            }
            // Same-epoch clean-close handoff (`!opens_later`): `held.head` was already counted
            // by the previous writer of `epoch` and `state` matches `held.head.end`.
            if !opens_later
                && let Some((of, n)) = held.head.state
                && of == epoch
            {
                insert_bounded(&mut known_data, layout::state(cell, of, n));
                initial_counted = Some(crate::cleanup::CountedState {
                    head: held.head.clone(),
                    extents: state.extents.clone(),
                });
            }
        }
        let writer = Self {
            bucket,
            cell,
            epoch,
            budget: Budget::new(Limits::UNBOUNDED),
            taken,
            held: HeldLock::new(held),
            inner: Mutex::new(Inner {
                state,
                chain,
                pending: BTreeMap::new(),
                checkpoint,
                stopped: None,
                dropped,
                inherited_dropped,
                next_state,
                cuts: Vec::new(),
                since_state: 0,
                cut_at: BTreeMap::new(),
                uncounted_pub: None,
                in_flight_state: false,
                wal_peer: initial_wal_peer,
                head_uncertain: false,
                track_cleanup,
                counted_state: initial_counted,
                known_data,
                take_leftovers_pending,
            }),
            keys,
            layer,
            recovered_freed,
            opened_at,
            holder,
            open_host,
            blocking_reads: Arc::new(tokio::sync::watch::channel(0usize).0),
        };
        if opens_later {
            // Its first state, then the GET: open, or taken over since, opened nothing.
            Box::pin(writer.write_state(true, |head| head)).await?;
        }
        Ok(writer)
    }

    /// Uploads within `budget`, which it shares with other writers, a host's: each object read only
    /// once the budget has room for it, and held only while it goes. Alone, a writer's uploads are
    /// bounded only by how many at once it is asked for.
    pub fn uploading_within(self, budget: Arc<Budget>) -> Self {
        Self { budget, ..self }
    }

    /// The memory budget its uploads share.
    pub fn budget(&self) -> &Arc<Budget> {
        &self.budget
    }

    /// The storage version it writes its cell at (doc-28): its bucket's, as that is ratcheted.
    pub fn storage(&self) -> u32 {
        // Checked as it opened, and only risen since, to one this build writes: but for a handle
        // read for the first time after.
        self.bucket.ratchet().check_writable().unwrap_or(self.opened_at)
    }

    /// How it frames its segments' objects ([`layout::Framing`]), at [`Writer::storage`].
    pub fn framing(&self) -> layout::Framing {
        layout::Framing::for_storage(self.storage()).expect("a version this build writes")
    }

    /// Highest segment replayed past the starting checkpoint during takeover that freed extents
    /// (board 14284).
    pub fn recovered_freed(&self) -> Option<u64> {
        self.recovered_freed
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap()
    }

    pub fn cell(&self) -> CellId {
        self.cell
    }

    /// cladefs: the keys it reads and encrypts under (TASK-411.3).
    pub fn keys(&self) -> &Arc<Ring> {
        &self.keys
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// What it found taking the cell over, the head as it took it: what a host's write-ahead
    /// log is put after ([`Wal::rebase`](crate::Wal::rebase)), before the writer takes a segment.
    pub fn taken(&self) -> &TakenCell {
        &self.taken
    }

    /// cladefs: the decoded state its recovery started from, if it started from one, whose map of
    /// the extents its state shares ([`Recovered::layer`], TASK-453).
    pub fn layer(&self) -> Option<Arc<State>> {
        self.layer.clone()
    }

    /// The cell's state as of the last segment acknowledged.
    pub fn state(&self) -> State {
        self.inner().state.clone()
    }

    /// The tag of the cell's last commit, as of the last segment acknowledged.
    pub fn last_commit(&self) -> Option<u64> {
        self.inner().state.last_commit
    }

    /// Where `extent` is, as of the last segment acknowledged, if the cell holds it.
    pub fn location(&self, extent: ExtentId) -> Option<Location> {
        self.inner().state.extents.get(&extent).cloned()
    }

    /// Where the writer's next segment goes: its chain, as of the last segment it took, which
    /// stamps the footer of the next, a cell's or a batch's ([`Writer::add_segment`]). The
    /// cell's next sequence number it names is what the guest mints from.
    pub fn chain(&self) -> Chain {
        self.inner().chain
    }

    /// Why the writer stopped, if it did.
    pub fn stopped(&self) -> Option<Error> {
        self.inner().stopped.clone()
    }

    /// Reconciles `held` ETag and `Record::wal_peer` against object storage after an earlier
    /// cancelled [`Writer::swap_head`] whose remote outcome was unknown (review 899 #5288).
    async fn reconcile_if_uncertain(&self, held: &mut head::Held) -> Result<(), Error> {
        if !self.inner().head_uncertain {
            return Ok(());
        }
        self.reread(held).await.map_err(|error| self.stop(error))?;
        self.inner().head_uncertain = false;
        Ok(())
    }

    /// Reads the head, written since `held` was: [`Error::Fenced`] if it isn't of the writer's taking
    /// any more, or the cell is no more.
    async fn reread(&self, held: &mut head::Held) -> Result<(), Error> {
        let read = head::read(&*self.bucket, self.cell).await?;
        let ours = |found: &head::Held| {
            (found.head.epoch, found.head.holder) == (self.epoch, self.holder)
                && !found.head.deleted()
                && !found.head.shredded
        };
        let refreshed = read.into_held()?.filter(ours).ok_or(Error::Fenced)?;
        let opens_later = held.opens_later;
        self.inner().wal_peer = refreshed.head.wal_peer.clone();
        *held = refreshed;
        held.opens_later = opens_later;
        Ok(())
    }

    /// Makes `change` to the head, which the writer last left as `held` says, held so from then on.
    ///
    /// A write of another's that left the cell with this taking is taken over, and the change made to
    /// what it left: whoever ends an offer of the cell writes the head as it is, which fences nobody
    /// ([`crate::head::handover::withdraw`]). [`Error::Fenced`] once the head is another taking's.
    ///
    /// Dropped amid its write, nobody knows whether it landed: the next swap asks the head first
    /// ([`Writer::reconcile_if_uncertain`]).
    async fn swap_head(
        &self,
        held: &mut head::Held,
        change: impl Fn(&mut layout::Head) + Send + Sync,
    ) -> Result<(), Error> {
        struct Uncertain<'a, B: Bucket>(Option<&'a Writer<B>>);
        impl<B: Bucket> Drop for Uncertain<'_, B> {
            fn drop(&mut self) {
                if let Some(writer) = self.0 {
                    writer.inner().head_uncertain = true;
                }
            }
        }
        let mut uncertain = Uncertain(Some(self));
        let swapped = loop {
            let mut next = held.head.clone();
            change(&mut next);
            match head::swap(&*self.bucket, self.cell, held, next).await {
                Err(Error::Fenced) => {
                    if let Err(error) = self.reread(held).await {
                        break Err(error);
                    }
                    crate::buggify::probe("bucket_head_written_as_it_is");
                }
                swapped => break swapped,
            }
        };
        uncertain.0 = None;
        *held = swapped?;
        Ok(())
    }

    /// Raises the placement token of its taking to `token`, if it is lower: the cell is placed on
    /// its host anew, and its writer writes on, with no taking by an earlier placement after this
    /// (doc-33).
    pub async fn raise_token(&self, token: u64) -> Result<(), Error> {
        let mut held = self.held.lock().await;
        if let Some(error) = self.stopped() {
            return Err(error);
        }
        self.reconcile_if_uncertain(&mut held).await?;
        if held.head.token >= token {
            return Ok(());
        }
        self.swap_head(&mut held, |head| head.token = token).await.map_err(|error| self.stop(error))
    }

    /// Offers the cell to another host as its head is now, asking the bucket for nothing unless a write
    /// of the head was cut short before. What changes the head waits until the offer ends.
    pub async fn offer(&self) -> Result<Offered<'_, B>, Error> {
        let mut held = self.held.lock().await;
        if let Some(error) = self.stopped() {
            return Err(error);
        }
        self.reconcile_if_uncertain(&mut held).await?;
        Ok(Offered { writer: self, held })
    }

    /// The `Record::wal_peer` currently recorded on `<C>head` for this writer's taking.
    pub fn wal_peer(&self) -> Option<layout::WalPeer> {
        self.inner().wal_peer.clone()
    }

    /// Conditionally updates `Record::wal_peer` on `<C>head` to `wal_peer`
    /// (`docs/design/peer-wal.md`).
    pub async fn set_wal_peer(&self, wal_peer: Option<layout::WalPeer>) -> Result<bool, Error> {
        self.swap_wal_peer_inner(None, wal_peer, false).await
    }

    /// Clean close helper for `Fsync::Wal`: clears both `Record::wal_peer` and `Record::open_host`
    /// in a single conditional CAS on `<C>head` (zero extra PUTs beyond Peer WAL detach).
    pub async fn detach_wal_and_clear_open_host(&self) -> Result<bool, Error> {
        self.swap_wal_peer_inner(None, None, true).await
    }

    /// Expected `Record::open_host` value for `states::count_by` checks on this writer.
    pub fn expected_open_host(&self) -> Option<u64> {
        let v = self.open_host.load(std::sync::atomic::Ordering::Acquire);
        (v != 0).then_some(v)
    }

    /// Stamps `Record::open_host = Some(boot_id)` onto a live persistent cell opened under
    /// storage 14 once this host observes the bucket ratcheted to storage 15+ (review #2006 #7768).
    /// Returns `Ok(true)` if upgraded, `Ok(false)` if already set, still < storage 15, or fenced.
    pub async fn ensure_open_host(&self, boot_id: u64) -> Result<bool, Error> {
        if boot_id == 0 || self.expected_open_host().is_some() {
            return Ok(false);
        }
        let storage = self.bucket.ratchet().storage();
        if layout::format_for_storage(storage).is_ok_and(|f| f < crate::host_lease::MIN_FORMAT) {
            return Ok(false);
        }
        let mut held = self.held.lock().await;
        if held.head.open_host.is_some() {
            self.open_host
                .store(held.head.open_host.unwrap_or(0), std::sync::atomic::Ordering::Release);
            return Ok(false);
        }
        if self.inner().head_uncertain {
            self.reconcile_if_uncertain(&mut held).await?;
            if held.head.open_host.is_some() {
                self.open_host
                    .store(held.head.open_host.unwrap_or(0), std::sync::atomic::Ordering::Release);
                return Ok(false);
            }
        }
        match self.swap_head(&mut held, |head| head.open_host = Some(boot_id)).await {
            Ok(()) => {
                let actual = held.head.open_host.unwrap_or(0);
                self.open_host.store(actual, std::sync::atomic::Ordering::Release);
                Ok(actual != 0)
            }
            Err(error @ (Error::Fenced | Error::Deleted)) => Err(self.stop(error)),
            Err(error) => Err(error),
        }
    }

    /// Clean close helper for persistent cells: clears `Record::open_host = None` via conditional
    /// CAS on `<C>head` (checking `held.version`, i.e., still owned by `(epoch, holder)`).
    /// Returns `Ok(true)` if `open_host` is now confirmed `None` (already `None` or cleared by
    /// this CAS), `Ok(false)` if fenced/deleted by another writer.
    pub async fn clear_open_host(&self) -> Result<bool, Error> {
        if self.expected_open_host().is_none() {
            return Ok(true);
        }
        let mut held = self.held.lock().await;
        if held.head.open_host.is_none() {
            self.open_host.store(0, std::sync::atomic::Ordering::Release);
            return Ok(true);
        }
        if self.inner().head_uncertain {
            self.reconcile_if_uncertain(&mut held).await?;
            if held.head.open_host.is_none() {
                self.open_host.store(0, std::sync::atomic::Ordering::Release);
                return Ok(true);
            }
        }
        match self.swap_head(&mut held, |head| head.open_host = None).await {
            Ok(()) => {
                self.open_host.store(0, std::sync::atomic::Ordering::Release);
                Ok(true)
            }
            // Already fenced by a newer opener or deleted: our open_host is no longer in `<C>head`.
            Err(Error::Fenced | Error::Deleted) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Conditionally swaps `Record::wal_peer` from `expected` to `wal_peer` (used for zero-pause
    /// controlled backup handoff `B1 -> B2`). Returns `Ok(false)` if the current head's `wal_peer`
    /// does not match `expected`.
    pub async fn swap_wal_peer(
        &self,
        expected: Option<&layout::WalPeer>,
        wal_peer: Option<layout::WalPeer>,
    ) -> Result<bool, Error> {
        self.swap_wal_peer_inner(Some(expected.cloned()), wal_peer, false).await
    }

    async fn swap_wal_peer_inner(
        &self,
        expected: Option<Option<layout::WalPeer>>,
        wal_peer: Option<layout::WalPeer>,
        clear_open_host: bool,
    ) -> Result<bool, Error> {
        if let Some(error) = &self.inner().stopped {
            return Err(error.clone());
        }
        if let Some(peer) = &wal_peer {
            peer.check(self.epoch).map_err(Error::Corrupt)?;
        }
        if expected.is_none() && !clear_open_host {
            let inner = self.inner();
            if !inner.head_uncertain && inner.wal_peer == wal_peer {
                return Ok(false);
            }
        }
        failpoint!("writer::set_wal_peer");
        let mut held = self.held.lock().await;
        if let Some(error) = &self.inner().stopped {
            return Err(error.clone());
        }
        let was_uncertain = self.inner().head_uncertain;
        self.reconcile_if_uncertain(&mut held).await?;
        if let Some(ref exp) = expected
            && held.head.wal_peer != *exp
        {
            return Ok(false);
        }
        let needs_open_clear = clear_open_host && held.head.open_host.is_some();
        if !was_uncertain && held.head.wal_peer == wal_peer && !needs_open_clear {
            self.inner().wal_peer = wal_peer;
            return Ok(false);
        }
        let change = |head: &mut layout::Head| {
            head.wal_peer = wal_peer.clone();
            if clear_open_host {
                head.open_host = None;
            }
        };
        match self.swap_head(&mut held, change).await {
            Ok(()) => {
                if clear_open_host {
                    self.open_host.store(0, std::sync::atomic::Ordering::Release);
                }
                self.inner().wal_peer = wal_peer;
                Ok(true)
            }
            Err(error) => Err(self.stop(error)),
        }
    }

    fn stop(&self, error: Error) -> Error {
        let mut inner = self.inner();
        // Release any retained framed segment bodies immediately so a failed writer never holds
        // uncharged upload payloads in memory after its budget slot is dropped (board 15048,
        // review 241 finding 1253).
        for pending in inner.pending.values_mut() {
            pending.objects = None;
        }
        inner.stopped.get_or_insert(error).clone()
    }

    /// Takes a segment, `objects`, as the next to upload ([`Writer::upload`]): one a cell closed,
    /// or a segment builder's ([`SegmentBuilder`](crate::SegmentBuilder)), closed on the writer's
    /// chain. Its footer must be the next the chain would have stamped ([`Chain::admit`]), and the
    /// objects of the extents it says are stored on their own must come with it, by their keys.
    /// Returns its number.
    pub fn add_segment(&self, objects: Objects) -> Result<u64, Error> {
        let Objects { footer, segment: framed, own, data_len } = objects;
        let mut inner = self.inner();
        if let Some(error) = &inner.stopped {
            return Err(error.clone());
        }
        let chain = inner.chain.admit(&footer)?;
        let keys: BTreeSet<&str> = own.iter().map(|(key, _)| key.as_str()).collect();
        for (extent, location) in footer.own() {
            if !keys.contains(&*location.key) {
                return Err(Error::Corrupt(format!("{extent:?} is stored at {}", location.key)));
            }
        }
        inner.chain = chain;
        let segment = footer.segment;
        for cut in &footer.contents.versions {
            inner.cut_at.insert(cut.id, segment);
        }
        let pending = Pending { footer, data_len, objects: Some((framed, own)) };
        inner.pending.insert(segment, pending);
        Ok(segment)
    }

    /// Uploads segment `segment`: its extents stored on their own, a few at once, then it, its
    /// bytes ending with the footer it was taken with, each at a key naming the writer's epoch,
    /// which no other writer writes. cladefs: in a span of its own, `upload.segment`, its bucket's
    /// requests children of it (`crate::trace`, TASK-258).
    pub async fn upload(&self, segment: u64) -> Result<(), Error> {
        self.upload_reading(segment, &GivesUp).await
    }

    /// Uploads segment `segment`, as [`Writer::upload`] does, going on reading it for as long as
    /// `reading` says.
    pub async fn upload_reading(&self, segment: u64, reading: &dyn Reading) -> Result<(), Error> {
        let span = trace::Span::start("upload.segment");
        span.set_cell(self.cell);
        span.set_count(trace::SEGMENT, segment);
        let uploaded = span.around(self.upload_segment(segment, &span, reading)).await;
        span.result(&uploaded);
        uploaded
    }

    /// Uploads segment `segment`, as [`Writer::upload`] says, saying its extents and bytes on
    /// `span`.
    async fn upload_segment(
        &self,
        segment: u64,
        span: &trace::Span,
        reading: &dyn Reading,
    ) -> Result<(), Error> {
        let (footer, framed, own) = {
            let inner = self.inner();
            // Always surface a stored permanent error instead of reporting `Ok(())` for pending
            // segments whose bodies `Writer::stop` discarded (board 15127, review 243 #1278).
            if let Some(error) = &inner.stopped {
                return Err(error.clone());
            }
            let Some((footer, framed, own)) = inner.pending.get(&segment).and_then(|pending| {
                let (framed, own) = pending.objects.clone()?;
                Some((pending.footer.clone(), framed, own))
            }) else {
                return Ok(());
            };
            (footer, framed, own)
        };
        // Upload own-extents, validating each framed own-extent's part CRCs and structure before
        // publishing (board 12295).
        span.set_count(trace::EXTENTS, own.len() as u64);
        let bytes = framed.len + own.iter().map(|(_, body)| body.len).sum::<u64>();
        span.set_count(trace::BYTES, bytes);
        let own_keys: Vec<String> = own.iter().map(|(key, _)| key.clone()).collect();
        let creates = futures::stream::iter(own).map(|(key, body)| async move {
            let check = |bytes: &[u8]| {
                extent_frame::check(bytes).map_err(|err| Error::Corrupt(format!("{key}: {err}")))
            };
            match self.create(&key, &body, check, reading).await? {
                Created::Created(_) => Ok(()),
                Created::Exists(_) => Err(Error::Corrupt(format!("{key} holds another extent"))),
            }
        });
        // cladefs: in a simulation, one at a time, as a host short of connections would (doc-24).
        // By this site's original line, so that existing seeds still select it (board 17903).
        let at_once = if crate::buggify::fires(file!(), 982, 0.5) { 1 } else { OWN_AT_ONCE };
        if let Err(error) = creates.buffer_unordered(at_once).try_collect::<()>().await {
            return Err(self.stop(error));
        }
        let key = layout::segment(self.cell, segment, self.epoch);
        let taken = |bytes: &[u8]| {
            let keys = self.keys.of(self.cell.id);
            match layout::Segment::footer_under(bytes, &keys)? == footer {
                true => Ok(()),
                false => Err(Error::Corrupt(format!("{key} ends with another footer than taken"))),
            }
        };
        failpoint!("writer::upload");
        match self.create(&key, &framed, taken, reading).await {
            Err(error) => Err(self.stop(error)),
            Ok(Created::Created(_)) => {
                failpoint!("writer::uploaded");
                let mut inner = self.inner();
                for own_key in own_keys {
                    inner.track_data(own_key);
                }
                inner.track_data(key);
                if let Some(pending) = inner.pending.get_mut(&segment) {
                    pending.objects = None;
                }
                Ok(())
            }
            // Another object at its key, which only this writer writes: a key written twice.
            Ok(Created::Exists(_)) => {
                Err(self.stop(Error::Corrupt(format!("{key} holds another segment"))))
            }
        }
    }

    /// Waits until every offloaded `spawn_blocking` [`Body::read`] task started by this writer has
    /// finished executing and dropped its captured `Body`, read buffer, and [`fetch::Slot`]
    /// (board 17253).
    pub async fn drain_blocking_reads(&self) {
        let mut rx = self.blocking_reads.subscribe();
        // `self` holds the `Sender`, so `wait_for` only returns `Ok` once active count reaches 0.
        let _ = rx.wait_for(|&n| n == 0).await;
    }

    /// Reads `body` for upload, retrying transient local resource shortages (`EMFILE`, `ENFILE`,
    /// `ENOMEM`, `ENOSPC`, `EDQUOT`, `ENOBUFS`, `EAGAIN`, `Interrupted`, `WouldBlock`) and local
    /// `EIO`, for as long as `reading` says, without permanently stopping the writer (boards 15186,
    /// 19948): a disk works again, and a writer stopped takes no more of what its cell was answered
    /// for. Acquires the memory budget slot per attempt and drops it across retry pauses so other
    /// uploads can make progress and free descriptors/memory.
    async fn read_body_for_upload(
        &self,
        key: &str,
        body: &Body,
        reading: &dyn Reading,
    ) -> Result<(Vec<u8>, crate::fetch::Slot), Error> {
        let (mut times, mut eio) = (0u32, 0u32);
        loop {
            if let Some(error) = &self.inner().stopped {
                return Err(error.clone());
            }
            let grant = self.budget.hold(Priority::Demand, body.len).await;
            // Offload disk reads, CRC verification, and coalesced repacking onto Tokio's blocking
            // pool so async bucket workers stay responsive for HTTP/TLS I/O and multiple segments /
            // own-extents read in parallel (board 17253). Wrap in `without_block_in_place` because
            // `Body::read` futures may run `host_fs::blocking_async`. Move `grant` and a
            // `BlockingReadGuard` into the blocking closure and return `(res, grant, guard)` after
            // explicitly dropping `body` inside the closure so if this future is aborted mid-read
            // (or while queued), `body` drops first, then tuple drop order frees `res` (Vec), then
            // `grant` (Slot), and finally `guard` (unblocking `drain_blocking_reads`). Under
            // MadSim (`not(all(feature = "full", not(madsim)))`), poll `body.read().await`
            // directly so per-syscall `host_fs::aio` yield and crash-cut points fire.
            #[cfg(all(feature = "full", not(madsim)))]
            let read = match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    let body = body.clone();
                    let guard = BlockingReadGuard::enter(&self.blocking_reads);
                    match handle
                        .spawn_blocking(move || {
                            // sync host_fs: non-madsim blocking-pool offload of `body.read()` (board 17253).
                            let res = host_fs::without_block_in_place(|| {
                                host_fs::may_block(|| futures::executor::block_on(body.read()))
                            });
                            drop(body);
                            (res, grant, guard)
                        })
                        .await
                    {
                        Ok((res, grant, guard)) => {
                            drop(guard);
                            res.map(|bytes| (bytes, grant))
                        }
                        Err(err) => Err(std::io::Error::other(err)),
                    }
                }
                // Outside a Tokio runtime (e.g. Shuttle or synchronous caller): read inline.
                Err(_) => body.read().await.map(|bytes| (bytes, grant)),
            };
            #[cfg(not(all(feature = "full", not(madsim))))]
            let read = body.read().await.map(|bytes| (bytes, grant));
            // One that failed holds no budget while it waits.
            match read {
                Ok((mut bytes, mut grant)) => {
                    if times > 0 {
                        reading.read(key);
                    }
                    if eio > MAX_BODY_EIO_RETRIES {
                        log::info!("cladefs: {key} read for its upload after {eio} EIO");
                    }
                    // Release oversized Vec-doubling slack from repacked/encoded payloads before
                    // shrinking the budget slot so the slot reflects actual heap bytes held across
                    // the network PUT (board 17253).
                    if bytes.capacity().saturating_sub(bytes.len()) > (1 << 20) {
                        bytes.shrink_to_fit();
                    }
                    grant.shrink(bytes.capacity() as u64);
                    return Ok((bytes, grant));
                }
                Err(err) => {
                    let is_eio = is_local_eio(&err);
                    if !is_eio && !transient_local_resource(&err) {
                        return Err(Error::Read(format!("{key}: {err}")));
                    }
                    times = times.saturating_add(1);
                    eio = eio.saturating_add(u32::from(is_eio));
                    if !reading.goes_on(&Unread { key, error: &err, times, eio }) {
                        return Err(Error::Read(format!("{key}: {err}, {times} times in a row")));
                    }
                    // Not each, as it may be until the disk is replaced.
                    if times == 1 || (is_eio && eio == MAX_BODY_EIO_RETRIES + 1) {
                        log::warn!(
                            "cladefs: reading upload body for {key} failed {times} times in a row: \
                             {err}; retrying"
                        );
                    }
                    self.bucket.pause(times).await;
                    // A bucket in memory doesn't pause: whoever ends this gets to run.
                    yield_once().await;
                }
            }
        }
    }

    /// Executes one object-storage create PUT while tracking active PUT concurrency and recording
    /// per-PUT duration and payload size on [`Self::budget`] (board 17254).
    async fn put_object(&self, key: &str, bytes: Vec<u8>) -> Result<Created, Error> {
        let len = bytes.len() as u64;
        let _in_flight = self.budget.start_put();
        let started = std::time::Instant::now();
        let created = bucket::create(&*self.bucket, key, bytes).await?;
        self.budget.record_put(started.elapsed(), len);
        Ok(created)
    }

    /// Creates the object at `key` of `body`'s bytes, unless an object is there
    /// ([`bucket::create`]), once `check` passes them: read once the writer's budget has room for
    /// them, and held only until the create is done.
    async fn create(
        &self,
        key: &str,
        body: &Body,
        check: impl FnOnce(&[u8]) -> Result<(), Error>,
        reading: &dyn Reading,
    ) -> Result<Created, Error> {
        let (bytes, _grant) = self.read_body_for_upload(key, body, reading).await?;
        check(&bytes)?;
        self.put_object(key, bytes).await
    }

    /// cladefs: the head as its newest counted state names it, with the segments acknowledged
    /// since. Never waits for a change of it under way ([`HeldLock::last`]).
    pub fn head(&self) -> layout::Head {
        let head = self.held.last().head.clone();
        match self.inner().state.through {
            Some(through) => head.holding(self.epoch, through.saturating_add(1)),
            None => head,
        }
    }

    /// cladefs: the head as it last swapped it, or took it, with its object's version: what a
    /// later opening of the cell on this host goes on from without taking it again, if the head is
    /// still that ([`head::Read::left_by`], board 16305).
    pub async fn held(&self) -> Held {
        self.held.lock().await.clone()
    }

    /// Returns `held` for a same-epoch clean-close handoff on this host (`board 16305`) only when
    /// no epoch state has been minted or published past `held.head.state` (review 853 #4994).
    pub async fn held_for_handoff(&self) -> Option<Held> {
        let held = self.held.lock().await;
        let inner = self.inner();
        if inner.stopped.is_some() || inner.uncounted_pub.is_some() || inner.head_uncertain {
            return None;
        }
        let expected_next =
            held.head.state.filter(|&(of, _)| of == self.epoch).map_or(0, |(_, n)| n + 1);
        if inner.next_state != expected_next {
            return None;
        }
        let mut out = held.clone();
        if inner.track_cleanup && inner.take_leftovers_pending {
            out.take_leftovers = inner.known_data.clone();
        }
        Some(out)
    }

    /// Acknowledges the segments uploaded with every one before them by verifying with a GET of
    /// the taking record that this writer still holds the cell ([`states::count`], doc-33): a
    /// writer taken over, or a deleted cell's, fails and stops. Returns the last segment
    /// acknowledged, cut back to the last ending a commit (`extent_frame::segment::Continued`,
    /// TASK-92.41). Versions cut at the ends of acknowledged segments are published in a new
    /// [`layout::EpochState`] counted by a GET.
    pub async fn acknowledge(&self) -> Result<Option<u64>, Error> {
        self.acknowledge_by_get().await
    }

    /// cladefs: lets go of the segments to `through`, acknowledged, applying them to its state;
    /// none once it stopped, its error then: an acknowledgement's GET answered after another of
    /// its GETs found it taken over applies nothing (`spec_models::bucket`'s `ack_apply_with`;
    /// review 738).
    fn retire_locked(&self, inner: &mut Inner, through: u64) -> Result<(), Error> {
        if let Some(error) = &inner.stopped {
            return Err(error.clone());
        }
        while let Some(entry) = inner.pending.first_entry() {
            if *entry.key() > through {
                break;
            }
            let Pending { footer, data_len, .. } = entry.remove();
            inner.state.apply(&footer, data_len);
            inner.since_state = inner.since_state.saturating_add(1);
        }
        Ok(())
    }

    /// cladefs: [`Writer::acknowledge`] of a writer (doc-33, Acknowledge): the
    /// segments uploaded with every one before them, to the last ending a commit, fixed before
    /// (rule `prefix_before_get`), then one GET of the record, which must find it this writer's
    /// taking still ([`states::count`]), with no lock nor spacing: a GET may be in flight while
    /// segments upload, and one covers every segment that returned before it was sent. A state
    /// follows inline only if what it acknowledged cuts a version (or an abandoned uncounted
    /// publication must be counted); the periodic [`STATE_EVERY`] state runs off the
    /// acknowledgement reply path via [`Writer::periodic_state_due`] and
    /// [`Writer::write_periodic_state`] (board 16672).
    ///
    /// Board 16543: when `prefix_before_get` holds and a state write is already due for
    /// `(through, cuts)` (such as a live fork's scratch version cut), fuse `PUT state` +
    /// `GET head` so a single confirmation `GET head` counts BOTH the uploaded segment prefix
    /// `..=through` AND the state naming it (3 sequential bucket requests `PUT seg -> PUT state ->
    /// GET head` instead of 4). The remaining 3 steps are each strictly required by
    /// `crates/spec_models/src/bucket.rs` (`WriteState`, `prefix_before_get`, `states_trusted`): segments
    /// must land before a state names their `end`, and the confirmation `GET head` must follow
    /// `PUT state` to prove the writer was not taken over before either landed.
    async fn acknowledge_by_get(&self) -> Result<Option<u64>, Error> {
        let Some(Naming { through, cuts, .. }) = self.naming()? else {
            // Nothing new: any retired version cuts or previously abandoned uncounted state
            // publication must be counted before returning (review 850 #4978, review 914 #5339).
            // Capture `acked` under the SAME `inner` lock as the barrier check so returning cannot
            // race ahead to a newer segment whose version cut is still unpublished (review 918
            // #5367).
            let (acked, due) = self.inline_barrier_snapshot();
            if due {
                self.write_state(false, |head| head).await?;
            }
            return Ok(acked);
        };
        failpoint!("writer::acknowledge");
        if rules().prefix_before_get && self.state_due_for(through, &cuts)? {
            let mut held = self.held.lock().await;
            let _in_flight = self.enter_in_flight_state();
            let prepared = self.prepare_state_with(&held, Some((through, &cuts)), |head| head)?;
            let needs_write = prepared.next != held.head || self.inner().uncounted_pub.is_some();
            if needs_write {
                let n = self.numbered();
                let state = layout::EpochState::of(&prepared.next, self.epoch, n);
                failpoint!("writer::state");
                // Record the monotonic publication floor BEFORE `states::create` so a future
                // cancelled after `PUT state` and before `GET head` can never roll back published
                // state on a subsequent `share_version` / `drop_versions` / `checkpoint` (review
                // 850 #4978).
                self.record_uncounted_pub(&prepared);
                let written = async {
                    states::create(&*self.bucket, self.cell, &state).await?;
                    states::count_by(
                        &*self.bucket,
                        self.cell,
                        (self.epoch, self.holder),
                        self.expected_open_host(),
                    )
                    .await
                };
                if let Err(error) = written.await {
                    return Err(self.stop(error));
                }
                failpoint!("writer::counted");
                let acked = {
                    let mut inner = self.inner();
                    if let Some(error) = &inner.stopped {
                        return Err(error.clone());
                    }
                    self.landed_state_locked(&mut inner, &mut held, prepared, n)?;
                    Self::published_through_locked(&inner, &held)
                };
                drop(_in_flight);
                drop(held);
                failpoint!("writer::acknowledged");
                return Ok(acked);
            }
            let done = {
                let inner = self.inner();
                Self::published_through_locked(&inner, &held)
            };
            if let Some(done) = done
                && done >= through
            {
                drop(_in_flight);
                drop(held);
                failpoint!("writer::acknowledged");
                return Ok(Some(done));
            }
            drop(_in_flight);
            drop(held);
        }
        if let Err(error) = states::count_by(
            &*self.bucket,
            self.cell,
            (self.epoch, self.holder),
            self.expected_open_host(),
        )
        .await
        {
            return Err(self.stop(error));
        }
        failpoint!("writer::counted");
        // Without the rule, as `spec_models::bucket`'s mutations show it needed: what was uploaded
        // by the GET's answer, segments that returned after it was sent among it.
        let (through, cuts) = match rules().prefix_before_get {
            true => (through, cuts),
            false => match self.naming()? {
                Some(now) if now.through > through => (now.through, now.cuts),
                _ => (through, cuts),
            },
        };
        let (acked, due) = {
            // Retire segments and publish their cuts under the same `inner` lock so a concurrent
            // `landed_state` cannot observe the snapshot before its cut is in `inner.cuts`
            // (review 834 #4916), and capture `acked` under that same lock so returning cannot
            // race ahead to a newer segment whose version cut is still unpublished (review 918
            // #5367).
            let mut inner = self.inner();
            let before = inner.state.through;
            self.retire_locked(&mut inner, through)?;
            let enforce = rules().versions_acked;
            let fresh = cuts.into_iter().filter(|(at, _)| before.is_none_or(|done| *at > done));
            // Without `versions_acked` (board 17030), retain cuts past `through` so state writes
            // exercise the premature-version bug class.
            let fresh: Vec<_> = fresh.filter(|(at, _)| !enforce || *at <= through).collect();
            inner.cuts.extend(fresh);
            // Periodic `STATE_EVERY` state writes run asynchronously off the acknowledgement
            // reply path (`Writer::periodic_state_due` / `Writer::write_periodic_state`, board
            // 16672); only version cuts and abandoned uncounted publications stay inline.
            let due =
                !inner.cuts.is_empty() || (!inner.in_flight_state && inner.uncounted_pub.is_some());
            (inner.state.through, due)
        };
        if due {
            self.write_state(false, |head| head).await?;
        }
        failpoint!("writer::acknowledged");
        Ok(acked)
    }

    /// Snapshots `inner.state.through` together with whether an inline state barrier is required
    /// before returning (either a retired version cut is still awaiting publication in
    /// `inner.cuts`, or a previous state write was cancelled after `states::create` and before
    /// `states::count`; review 850 #4978, review 914 #5339, review 918 #5367).
    fn inline_barrier_snapshot(&self) -> (Option<u64>, bool) {
        let inner = self.inner();
        let due =
            !inner.cuts.is_empty() || (!inner.in_flight_state && inner.uncounted_pub.is_some());
        (inner.state.through, due)
    }

    /// Returns the highest segment through which every version cut is published in `held.head`
    /// (falling back to `inner.state.through` when no unpublished cuts are pending in
    /// `inner.cuts`; review 918 #5367).
    fn published_through_locked(inner: &Inner, held: &Held) -> Option<u64> {
        inner.state.through.map(|through| {
            if inner.cuts.is_empty() {
                through
            } else {
                through.min(held.head.end.saturating_sub(1))
            }
        })
    }

    /// Marks a state write in flight under `self.held` and clears the flag on drop.
    fn enter_in_flight_state(&self) -> InFlightStateGuard<'_, B> {
        self.inner().in_flight_state = true;
        InFlightStateGuard(self)
    }

    /// Records `prepared` as the monotonic uncounted publication floor before `states::create`
    /// begins (review 850 #4978).
    fn record_uncounted_pub(&self, prepared: &Prepared) {
        let mut inner = self.inner();
        inner.uncounted_pub = Some(UncountedPub {
            head: prepared.next.clone(),
            through: prepared.retire_through,
            named: prepared.named.clone(),
            removed_named: prepared.removed_named.clone(),
        });
    }

    /// Whether acknowledging segments through `through` (with version cuts `cuts`) requires an
    /// inline epoch state write (version cut or abandoned uncounted publication), so
    /// [`Writer::acknowledge_by_get`] can fuse `PUT state` + `GET head` (board 16543, board
    /// 16672). Periodic `STATE_EVERY` states are written off the reply path via
    /// [`Writer::write_periodic_state`].
    fn state_due_for(
        &self,
        through: u64,
        cuts: &[(u64, layout::NewVersion)],
    ) -> Result<bool, Error> {
        let inner = self.inner();
        if let Some(error) = &inner.stopped {
            return Err(error.clone());
        }
        let before = inner.state.through;
        let enforce = rules().versions_acked;
        let fresh_cuts = cuts
            .iter()
            .any(|(at, _)| (!enforce || *at <= through) && before.is_none_or(|done| *at > done));
        Ok(!inner.cuts.is_empty()
            || fresh_cuts
            || (!inner.in_flight_state && inner.uncounted_pub.is_some()))
    }

    /// Whether at least [`STATE_EVERY`] segments have been acknowledged by GET since the last
    /// counted state (board 16672), so the caller can publish a periodic state off the commit
    /// acknowledgement reply path via [`Writer::write_periodic_state`].
    pub fn periodic_state_due(&self) -> bool {
        self.inner().since_state >= STATE_EVERY
    }

    /// Writes a periodic state naming all segments acknowledged so far (board 16672), serialized
    /// one at a time under `self.held` just like any other [`Writer::write_state`] call. Rechecks
    /// `since_state >= STATE_EVERY` under `self.held` so a concurrent checkpoint or version state
    /// that already reset `since_state` skips a redundant PUT + GET (review 918 #5368).
    pub async fn write_periodic_state(&self) -> Result<(), Error> {
        self.write_state_if(false, true, |head| head).await
    }

    /// cladefs: writes the writer's next state (doc-33): what `change` makes of its
    /// head as its newest state counted names it, with the segments acknowledged since, the
    /// versions they cut but those dropped, its newest checkpoint landed, and its Peer WAL switch
    /// if acknowledged past, unless it changes nothing (or `force`, its taking's first): one at a
    /// time, under the head, each built on the one before, so that a drop, a checkpoint and a
    /// switch written at once lose no change counted. Created, then counted by a GET of the record
    /// ([`states::count`]); a writer taken over stops.
    async fn write_state(
        &self,
        force: bool,
        change: impl FnOnce(layout::Head) -> layout::Head,
    ) -> Result<(), Error> {
        self.write_state_if(force, false, change).await
    }

    async fn write_state_if(
        &self,
        force: bool,
        only_if_periodic_due: bool,
        change: impl FnOnce(layout::Head) -> layout::Head,
    ) -> Result<(), Error> {
        let mut held = self.held.lock().await;
        if only_if_periodic_due && self.inner().since_state < STATE_EVERY {
            return Ok(());
        }
        let _in_flight = self.enter_in_flight_state();
        let prepared = self.prepare_state(&held, change)?;
        let has_uncounted = self.inner().uncounted_pub.is_some();
        if !force && prepared.next == held.head && !has_uncounted {
            return Ok(());
        }
        let n = self.numbered();
        let state = layout::EpochState::of(&prepared.next, self.epoch, n);
        failpoint!("writer::state");
        self.record_uncounted_pub(&prepared);
        let written = async {
            states::create(&*self.bucket, self.cell, &state).await?;
            states::count_by(
                &*self.bucket,
                self.cell,
                (self.epoch, self.holder),
                self.expected_open_host(),
            )
            .await
        };
        if let Err(error) = written.await {
            return Err(self.stop(error));
        }
        self.landed_state(&mut held, prepared, n)
    }

    /// cladefs: the writer's next state ([`Writer::write_state`]), what `change` makes of `held`'s
    /// head: with the segments acknowledged since, the versions they cut but those dropped, its
    /// newest checkpoint landed, its Peer WAL switch if acknowledged past, and the drops its `end`
    /// covers not; its `state` still the one counted, so that one changing nothing is `held`'s.
    fn prepare_state(
        &self,
        held: &Held,
        change: impl FnOnce(layout::Head) -> layout::Head,
    ) -> Result<Prepared, Error> {
        self.prepare_state_with(held, None, change)
    }

    /// Shared state-preparation helper for both [`Writer::write_state`] and the fused
    /// `PUT state -> GET head` path in [`Writer::acknowledge_by_get`] (board 16543, review 850
    /// #4978/#4988). When `acknowledging` is `Some((through, cuts))`, the pending prefix through
    /// `through` and its unretired `cuts` are folded into `Prepared` without mutating `inner`
    /// before `states::count` succeeds.
    fn prepare_state_with(
        &self,
        held: &Held,
        acknowledging: Option<(u64, &[(u64, layout::NewVersion)])>,
        change: impl FnOnce(layout::Head) -> layout::Head,
    ) -> Result<Prepared, Error> {
        let (mut next, prev_named, named, prior_removed, retire_through, extents) = {
            let inner = self.inner();
            if let Some(error) = &inner.stopped {
                return Err(error.clone());
            }
            let base_head = inner.uncounted_pub.as_ref().map_or(&held.head, |p| &p.head);
            let mut next = base_head.clone();
            // `Record::wal_peer` and `Record::open_host` are owned by the head record
            // (`held.head`), never by `EpochState`; always carry them so a concurrent head swap is
            // never reverted by an uncounted state publication retry.
            next.wal_peer = held.head.wal_peer.clone();
            next.open_host = held.head.open_host;
            let prev_named: BTreeSet<u64> = base_head.versions.iter().map(|v| v.id).collect();
            let prior_named: BTreeSet<u64> =
                inner.uncounted_pub.as_ref().map(|p| p.named.clone()).unwrap_or_default();
            let before = inner.state.through;
            let mut retire_through = inner.uncounted_pub.as_ref().and_then(|p| p.through);
            if let Some((through, _)) = acknowledging {
                retire_through = Some(retire_through.map_or(through, |done| done.max(through)));
            }
            let effective_through = before.into_iter().chain(retire_through).max();
            if let Some(through) = effective_through {
                next = next.holding(self.epoch, through.saturating_add(1));
            }
            let end = next.end;
            let extents = (retire_through.is_none()
                && before.map_or(0, |done| done.saturating_add(1)) == end)
                .then(|| (end, inner.state.extents.clone()));
            let enforce = rules().versions_acked;
            // Exclude cuts already applied to `uncounted_pub.head` so a retry after a cancelled
            // batched acknowledgement never re-applies (and resurrects) a version that was pruned
            // by a later `keep_last` cut in the same batch (review 853 #4993).
            let mut ready: Vec<(u64, layout::NewVersion)> = (inner.cuts.iter())
                .filter(|(at, cut)| (!enforce || *at < end) && !prior_named.contains(&cut.id))
                .cloned()
                .collect();
            if let Some((through, cuts)) = acknowledging {
                for (at, cut) in cuts {
                    if (!enforce || (*at <= through && *at < end))
                        && before.is_none_or(|done| *at > done)
                        && !prior_named.contains(&cut.id)
                        && !ready.iter().any(|(_, existing)| existing.id == cut.id)
                    {
                        ready.push((*at, *cut));
                    }
                }
            }
            let mut named: BTreeSet<u64> = prior_named;
            named.extend(ready.iter().map(|(_, cut)| cut.id));
            let kept = ready.iter().filter(|(_, cut)| !inner.dropped.contains(&cut.id));
            next = next.naming(kept.map(|(at, cut)| (*at, cut)));
            if let Some(landed) =
                inner.checkpoint.filter(|&at| next.checkpoint.is_none_or(|(had, _)| had < at))
            {
                next.checkpoint = Some((landed, self.epoch));
            }
            let prior_removed =
                inner.uncounted_pub.as_ref().map(|p| p.removed_named.clone()).unwrap_or_default();
            (next, prev_named, named, prior_removed, retire_through, extents)
        };
        next = change(next);
        let end = next.end;
        // Any version that was already named in `base_head.versions` (cutting segment `< end`) and
        // is now removed from `next.versions` needs no `dropped` tombstone: no future taker can
        // re-walk its segment past `end` (review 850 #4988).
        let mut removed_named = prior_removed;
        for id in prev_named {
            if next.version(id).is_none() {
                removed_named.insert(id);
            }
        }
        next.dropped = match rules().dropped_named {
            true => {
                // Only emit `EpochState::dropped` tombstones for versions that may still appear
                // in an un-acknowledged segment at or past `end` (or were inherited across a take
                // before local WAL replay uploaded their cutting segment): retried drops of
                // already-gone versions and drops of already-named versions (`at < end`) need no
                // persistent tombstone (review 850 #4988, review 853 #5000, review 855 #5003).
                let inner = self.inner();
                inner
                    .dropped
                    .iter()
                    .copied()
                    .filter(|id| {
                        !removed_named.contains(id)
                            && match inner.cut_at.get(id) {
                                Some(&at) => at >= end,
                                None => inner.inherited_dropped.contains(id),
                            }
                    })
                    .collect()
            }
            // Without the rule, as `spec_models::bucket`'s mutation of `dropped_named` shows it
            // needed: none.
            false => Vec::new(),
        };
        next.state = held.head.state;
        Ok(Prepared { next, named, removed_named, retire_through, extents })
    }

    /// cladefs: the number of the state about to be written, `next_state`'s, never handed out
    /// again, whatever comes of its writing: its create, once begun, may land though the call
    /// writing it is dropped mid-way (its caller's future dropped, as a VM's stop or a host's
    /// crash drops it) before its state is taken as landed ([`Writer::landed_state`]), and a later
    /// state numbered the same would find it at its key, other bytes, corrupt
    /// ([`states::create`]): the writer stopped for good (found by the simulation, board 16567).
    /// A number whose state never landed is a gap no reader minds: the newest state of an epoch is
    /// its highest numbered ([`states::newest`]). Under `held`, as states are written one at a
    /// time.
    fn numbered(&self) -> u64 {
        let mut inner = self.inner();
        let n = inner.next_state;
        inner.next_state = n.saturating_add(1);
        inner.track_data(layout::state(self.cell, self.epoch, n));
        n
    }

    /// cladefs: `prepared`, written as its `n`-th state, the writer's newest: `held`'s head, what
    /// it named let go of. None once the writer stopped, its error then:
    /// a state counted by a GET answered after another GET found it taken over names nothing
    /// done (review 740; `spec_models::bucket`'s `ack_apply_with`).
    fn landed_state(&self, held: &mut Held, prepared: Prepared, n: u64) -> Result<(), Error> {
        let mut inner = self.inner();
        self.landed_state_locked(&mut inner, held, prepared, n)
    }

    fn landed_state_locked(
        &self,
        inner: &mut Inner,
        held: &mut Held,
        prepared: Prepared,
        n: u64,
    ) -> Result<(), Error> {
        if let Some(error) = &inner.stopped {
            return Err(error.clone());
        }
        let Prepared { mut next, named, removed_named, retire_through, extents } = prepared;
        if let Some(through) = retire_through {
            self.retire_locked(inner, through)?;
        }
        inner.uncounted_pub = None;
        let end = next.end;
        next.state = Some((self.epoch, n));
        held.head = next;
        if inner.track_cleanup {
            let exact = match extents {
                Some((captured_end, map)) if captured_end == end => Some(map),
                _ if inner.state.through.map_or(0, |t| t.saturating_add(1)) == end => {
                    Some(inner.state.extents.clone())
                }
                _ => None,
            };
            if let Some(extents) = exact {
                inner.counted_state =
                    Some(crate::cleanup::CountedState { head: held.head.clone(), extents });
            }
        }
        inner.cuts.retain(|(_, cut)| !named.contains(&cut.id));
        inner.since_state =
            inner.state.through.map_or(0, |through| through.saturating_add(1).saturating_sub(end));
        let covered: Vec<u64> =
            (inner.cut_at.iter()).filter(|&(_, &at)| at < end).map(|(&id, _)| id).collect();
        for id in covered {
            inner.cut_at.remove(&id);
            inner.dropped.remove(&id);
            inner.inherited_dropped.remove(&id);
        }
        for id in removed_named {
            inner.dropped.remove(&id);
            inner.inherited_dropped.remove(&id);
        }
        Ok(())
    }

    /// What an acknowledgement now would name ([`Writer::acknowledge`]): none if no segment is
    /// uploaded to name; the writer's failure if it stopped.
    fn naming(&self) -> Result<Option<Naming>, Error> {
        let inner = self.inner();
        if let Some(error) = &inner.stopped {
            return Err(error.clone());
        }
        let created: Vec<_> =
            (inner.pending.iter()).take_while(|(_, pending)| pending.objects.is_none()).collect();
        let Some(end) =
            created.iter().rposition(|(_, pending)| pending.footer.contents.continued.is_none())
        else {
            return Ok(None);
        };
        let through = *created[end].0;
        // Without the rule, as a test shows it needed: every version taken, those of segments
        // this acknowledgement doesn't name among them.
        let cut = |(&seq, pending): (&u64, &Pending)| {
            let cuts = pending.footer.contents.versions.iter();
            cuts.map(move |cut| (seq, *cut)).collect::<Vec<_>>()
        };
        let cuts: Vec<_> = match rules().versions_acked {
            true => inner.pending.range(..=through).flat_map(cut).collect(),
            false => inner.pending.iter().flat_map(cut).collect(),
        };
        Ok(Some(Naming { through, cuts }))
    }

    /// cladefs: the cell's versions, as its head names them, as this writer last swapped it
    /// (doc-18, TASK-476): those its acknowledgements named, and those named before it took the
    /// cell, but those dropped. Never waits for a change of the head under way, which may be
    /// waiting out the bucket ([`HeldLock::last`], board 17463).
    pub fn versions(&self) -> Vec<layout::Version> {
        self.held.last().head.versions.clone()
    }

    /// cladefs: [`Writer::versions`], unless a change of its head is under way this instant, or one
    /// cancelled left a state written but uncounted ([`UncountedPub`]): what a test reads of it
    /// without awaiting, its daemon's state taken at one instant (board 15001), which the change
    /// may already have written to the bucket.
    #[cfg(madsim)]
    pub fn try_versions(&self) -> Option<Vec<layout::Version>> {
        let versions = self.held.settled()?.head.versions.clone();
        if self.inner().uncounted_pub.is_some() {
            return None;
        }
        Some(versions)
    }

    /// cladefs: drops the versions `ids` names, those the cell's head names of them, and those of
    /// segments it is yet to acknowledge, which its acknowledgements name not: the head
    /// swapped to name them no more, with the condition every swap has (rule `head_swap`), a writer
    /// taken over failing and stopping ([`Error::Fenced`]). The collector's next pass over the
    /// cell keeps their states no more (doc-18, TASK-476). Failing so, they may be dropped
    /// all the same: a swap that took effect, its answer lost, and the head taken over before its
    /// retry found it its own, fails as one that didn't (TASK-499); the head says which.
    pub async fn drop_versions(&self, ids: &BTreeSet<u64>) -> Result<(), Error> {
        self.inner().dropped.extend(ids);
        self.change_versions(|head| head.without(ids)).await
    }

    /// cladefs: shares the version `id`, if `shared`, or no longer, if the cell's head names it:
    /// forks of it may be of other tenants' cells while it is (doc-7, Shared versions). Fails with
    /// [`Error::NoCell`] if the head names no such version.
    pub async fn share_version(&self, id: u64, shared: bool) -> Result<(), Error> {
        let held = self.held.lock().await;
        let present = {
            let inner = self.inner();
            let base = inner.uncounted_pub.as_ref().map_or(&held.head, |p| &p.head);
            base.version(id).is_some()
        };
        drop(held);
        if !present {
            return Err(Error::NoCell);
        }
        self.change_versions(|head| head.sharing(id, shared)).await
    }

    /// cladefs: writes a new [`layout::EpochState`] with what `change` makes of the cell's
    /// versions, counted by a GET of the taking record (doc-33), unless it changes nothing.
    async fn change_versions(
        &self,
        change: impl FnOnce(layout::Head) -> layout::Head,
    ) -> Result<(), Error> {
        if let Some(error) = &self.inner().stopped {
            return Err(error.clone());
        }
        self.write_state(false, change).await
    }

    /// cladefs: writes the writer's next state now, naming all it acknowledged (doc-33), as it
    /// does lazily every [`STATE_EVERY`] segments, unless it would name nothing new: so that a
    /// test's collector, which goes by a cell's newest state alone, finds them named.
    #[cfg(any(test, feature = "testing"))]
    pub async fn state_now(&self) -> Result<(), Error> {
        self.write_state(false, |head| head).await
    }

    /// Writes a checkpoint as of the last segment acknowledged, the cell's newest, and names it in
    /// a new [`layout::EpochState`] counted by a GET of the taking record (doc-33). The collector
    /// keeps a checkpoint of the head's epoch it may yet name ([`crate::Rules::collector_epochs`]),
    /// so that naming it late loses nothing. Runs in a span of its own, `upload.checkpoint`
    /// (`crate::trace`, TASK-258).
    pub async fn checkpoint(&self) -> Result<Option<u64>, Error> {
        let span = trace::Span::start("upload.checkpoint");
        span.set_cell(self.cell);
        let checkpointed = span.around(self.write_checkpoint(&span)).await;
        span.result(&checkpointed);
        checkpointed
    }

    /// Writes a checkpoint, as [`Writer::checkpoint`] says, saying what it is of on `span`.
    async fn write_checkpoint(&self, span: &trace::Span) -> Result<Option<u64>, Error> {
        let state = {
            let inner = self.inner();
            // A writer stopped names nothing more: its failure, each time.
            if let Some(error) = &inner.stopped {
                return Err(error.clone());
            }
            if inner.state.through.is_none() || inner.state.through <= inner.checkpoint {
                return Ok(inner.checkpoint);
            }
            // cladefs: acknowledged, its last segment ends its commits (TASK-92.41).
            debug_assert!(inner.state.begun.is_none(), "a checkpoint of a commit begun");
            inner.state.clone()
        };
        let segment = state.through.unwrap();
        span.set_count(trace::SEGMENT, segment);
        span.set_count(trace::EXTENTS, state.extents.len() as u64);
        failpoint!("writer::checkpoint");
        let key = layout::checkpoint(self.cell, segment, self.epoch);
        // One this writer wrote before, of the same segment, holds the same extents, perhaps
        // elsewhere: it stands, at its key, written once.
        let (keys, format) = (self.keys.try_encrypting()?, self.framing().format);
        let (checkpoint, kept) = crate::checkpoint::encode_kept_as(&state, keys, format);
        self.put_object(&key, checkpoint).await?;
        {
            let mut inner = self.inner();
            inner.checkpoint = inner.checkpoint.max(Some(segment));
            inner.track_data(key);
        }
        self.write_state(false, |head| head).await?;
        failpoint!("writer::checkpointed");
        let mut inner = self.inner();
        // cladefs: and lets go of those of segments it named none in as of it, which it names
        // none in again: what it applied since, it keeps (doc-27).
        for key in state.lengths.keys().filter(|key| !kept.contains_key(*key)) {
            inner.state.lengths.remove(key);
        }
        Ok(inner.checkpoint)
    }

    /// Enables or disables in-memory candidate and counted-state tracking for writer inline
    /// cleanup (review 1430 #6255). Disabling immediately drops all tracked keys so writers with
    /// inline cleanup off retain zero per-upload memory.
    pub fn set_inline_cleanup(&self, enabled: bool) {
        let mut inner = self.inner();
        inner.track_cleanup = enabled;
        if !inner.track_cleanup {
            inner.known_data.clear();
            inner.take_leftovers_pending = false;
            inner.counted_state = None;
        }
    }

    /// Number of own-cell data keys currently retained in memory for inline cleanup (testing).
    #[cfg(any(test, feature = "testing"))]
    pub fn tracked_cleanup_keys(&self) -> usize {
        self.inner().known_data.len()
    }

    /// Whether this take's [`states::freeze`] observed predecessor-epoch leftovers awaiting an
    /// initial inline cleanup pass once this writer's first state counts (board 18874, step 4).
    pub fn has_take_leftovers(&self) -> bool {
        self.inner().take_leftovers_pending
    }

    /// Marks predecessor-epoch take leftovers as processed (board 18874, step 4). Any key whose
    /// delete batch failed remains in `known_data` for the next checkpoint round.
    pub fn clear_take_leftovers(&self) {
        self.inner().take_leftovers_pending = false;
    }

    /// Snapshots this writer's last counted state together with the in-memory candidate
    /// [`layout::CellData`] keys already covered by that state (board 18874).
    ///
    /// Returns `None` while stopped, before a state of this epoch has been written and counted
    /// (`writer_counts`), or if no counted snapshot is available.
    pub fn cleanup_snapshot(&self) -> Option<crate::cleanup::CleanupSnapshot> {
        let inner = self.inner();
        if inner.stopped.is_some() {
            return None;
        }
        let counted = if rules().writer_counts {
            inner.counted_state.clone()?
        } else {
            inner.counted_state.clone().unwrap_or_else(|| crate::cleanup::CountedState {
                head: self.held.last().head.clone(),
                extents: inner.state.extents.clone(),
            })
        };
        let candidates = inner
            .known_data
            .iter()
            .filter(|key| is_covered_candidate(self.cell, self.epoch, &counted.head, key))
            .cloned()
            .collect();
        Some(crate::cleanup::CleanupSnapshot { counted, candidates })
    }

    /// Removes keys whose bucket deletion succeeded from this writer's in-memory candidate set
    /// (board 18874). Failed batches are never passed here and retry on the next round.
    pub fn forget_deleted(&self, keys: &[&str]) {
        let mut inner = self.inner();
        for key in keys {
            inner.known_data.remove(*key);
        }
    }
}

/// Whether `key` is an own-cell [`layout::CellData`] key already covered by `counted_head`
/// (nothing uploaded for a state not yet written and counted is ever a candidate; board 18874).
#[deny(clippy::wildcard_enum_match_arm)]
fn is_covered_candidate(
    cell: CellId,
    writer_epoch: u64,
    counted_head: &layout::Head,
    key: &str,
) -> bool {
    match layout::kind(key).role() {
        layout::Role::CellData(
            layout::CellData::Segment { cell: of, segment, epoch }
            | layout::CellData::Extent { cell: of, segment, epoch, .. },
        ) => {
            of == cell
                && (epoch < writer_epoch || (epoch == writer_epoch && segment < counted_head.end))
        }
        layout::Role::CellData(layout::CellData::Checkpoint { cell: of, segment, epoch }) => {
            of == cell
                && (epoch < writer_epoch
                    || (epoch == writer_epoch
                        && counted_head.checkpoint.is_some_and(|at| (segment, epoch) <= at)))
        }
        layout::Role::CellData(layout::CellData::State { cell: of, epoch, n }) => {
            of == cell && counted_head.state.is_some_and(|newest| (epoch, n) < newest)
        }
        layout::Role::Keeper(_)
        | layout::Role::Head { .. }
        | layout::Role::Evidence { .. }
        | layout::Role::Retired { .. }
        | layout::Role::Mirror { .. }
        | layout::Role::CollectorLease { .. }
        | layout::Role::External
        | layout::Role::Unknown => false,
    }
}

/// Whether `err` is a transient local host resource shortage (`EMFILE`, `ENFILE`, `ENOMEM`,
/// `ENOSPC`, `EDQUOT`, `ENOBUFS`, `EAGAIN`, `Interrupted`, `WouldBlock`) that should be retried
/// when reading an admitted upload [`Body`] (board 15186).
/// The chain of the writer of epoch `epoch` of `cell`, whose head names `end` segments and whose
/// recovered state is `state`: its sequences minted from its epoch's range, past every earlier
/// writer's, as what it recovered is what the head it took names, no later writer's segment among
/// it.
fn chain_of(cell: CellId, epoch: u64, end: u64, state: &State) -> Chain {
    let floor = if rules().epoch_sequences { epoch << EPOCH_SHIFT } else { 0 };
    Chain::new(cell, epoch, end, state.next_sequence.max(floor))
}

/// cladefs: the chain of the writer of `cell` at `epoch`, its first, holding no segment yet, its
/// state `state`, as recovered before its taking (board 16305: a local fork's child, its state its
/// origin's).
pub fn newborn_of(cell: CellId, epoch: u64, state: &State) -> Chain {
    chain_of(cell, epoch, 0, state)
}

/// cladefs: the state and chain the writer of a new root cell's first taking, of epoch `epoch`,
/// opens on: what [`Writer::holding`] recovers of a head naming nothing, with no request, so that a
/// cell made on its host opens before its head is created (board 16305, doc-33 "Cells made off the
/// bucket path").
pub fn newborn(cell: CellId, epoch: u64) -> (State, Chain) {
    let state = State::new(cell);
    let chain = chain_of(cell, epoch, 0, &state);
    (state, chain)
}

/// Lets what else the current thread polls run first.
async fn yield_once() {
    let mut yielded = false;
    std::future::poll_fn(|cx| match std::mem::replace(&mut yielded, true) {
        true => std::task::Poll::Ready(()),
        false => {
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        }
    })
    .await;
}

fn transient_local_resource(err: &std::io::Error) -> bool {
    use std::io::ErrorKind::{Interrupted, OutOfMemory, QuotaExceeded, StorageFull, WouldBlock};
    matches!(err.kind(), StorageFull | QuotaExceeded | Interrupted | WouldBlock | OutOfMemory)
        || host_fs::transient_errno(err, false)
}

/// Whether `err` is a local host `EIO` ([`MAX_BODY_EIO_RETRIES`], board 15186).
fn is_local_eio(err: &std::io::Error) -> bool {
    err.raw_os_error() == Some(libc::EIO)
}

#[cfg(all(test, feature = "full", not(madsim)))]
mod read_body_tests {
    use super::*;
    use crate::fetch::Limits;
    use crate::object_bucket::ObjectBucket;
    use object_store::memory::InMemory;

    /// Board 17253: aborting `Writer::read_body_for_upload` while `body.read()` is executing on
    /// Tokio's blocking pool keeps the `Budget` slot held until the blocking thread finishes and
    /// drops its allocated buffer (preventing unbudgeted heap leaks on upload abort).
    #[test]
    fn read_body_for_upload_holds_budget_until_aborted_blocking_read_exits() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let cell = layout::test_cell(99);
            let bucket = Arc::new(ObjectBucket::new(Arc::new(InMemory::new()), ""));
            crate::lifecycle::create(&*bucket, cell, 1).await.unwrap();
            let budget = Budget::new(Limits { requests: 1, bytes: 100 });
            let writer = Arc::new(
                Writer::open(bucket, cell, 1, 1).await.unwrap().uploading_within(budget.clone()),
            );

            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
            let body_alive = Arc::new(());
            let body_weak = Arc::downgrade(&body_alive);
            let body = Body::new(80, move || {
                let _keep = &body_alive;
                let _ = entered_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
                Ok(vec![0x55u8; 80])
            });

            let (abort, reg) = futures::future::AbortHandle::new_pair();
            let writer_task = Arc::clone(&writer);
            let task = tokio::spawn(async move {
                futures::future::Abortable::new(
                    async move {
                        writer_task.read_body_for_upload("segments/test", &body, &GivesUp).await
                    },
                    reg,
                )
                .await
            });

            // Wait until `body.read()` is actively running on the blocking pool.
            entered_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            assert_eq!(budget.held().0, 80);

            // Abort the async future while the blocking thread is still inside `body.read()`.
            abort.abort();
            assert!(task.await.unwrap().is_err());

            // Budget slot, body captures, and `drain_blocking_reads` must all remain held until
            // the blocking thread exits and drops `body`, `res`, and `grant`.
            assert_eq!(
                budget.held().0,
                80,
                "budget slot dropped before aborted spawn_blocking body.read() exited"
            );
            assert!(body_weak.upgrade().is_some());
            let mut drain = std::pin::pin!(writer.drain_blocking_reads());
            assert!(futures::poll!(drain.as_mut()).is_pending());

            release_tx.send(()).unwrap();
            drain.await;
            assert!(body_weak.upgrade().is_none(), "body captures must be dropped before drain");
            assert_eq!(budget.held().0, 0, "budget slot must be released before drain");
        });
    }
}
