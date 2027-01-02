// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Writer-side Peer WAL replication controller (`f = 1`), implementing the Stateright-verified
//! state machine from `spec_models::peer_wal` (`docs/design/peer-wal.md`):
//! - Steady-state replication (`Attached(B1)`): `O_DIRECT` peer append + S3 `Uploaded` disjunction.
//! - A record goes to a peer only joined to the log before it, on that peer or in S3
//!   (`ack_only_joined`, [`Placed`]); else it waits for S3 alone.
//! - Zero-pause controlled backup shutdown handoff (`B1 -> B2`): tee commits `>= watermark` to
//!   both peers, urge background S3 upload of `< watermark`, CAS `B1 -> B2` while dual-acking,
//!   then `Drop(B1)`.
//! - Uncontrolled backup failure (`Failover`): fall back to S3 `Uploaded` until
//!   `cold >= max_peer_acked`, clear `B1`, and attach a fresh peer `B2`.
//! - Clean writer shutdown (`Detach`): wait for `cold >= committed`, clear `wal_peer = None`,
//!   and `Drop(B1)`.
//! - A peer holds no more of the cell than every taker reads (`bounded_backlog`): a record past that
//!   waits for the bucket to have some of what the peer holds, or the record itself ([`Backlog`]).
//! - The cell's uploader stopped for good ([`PeerWalReplicator::uploads_ended`]): every wait for S3
//!   fails with why.

use super::{PeerWalClient, PeerWalError, PeerWalStream, Placed};
use crate::upload::Failure;
use bucket_cell::layout::{CellId, WalPeer};
use futures::future::BoxFuture;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::Notify;

/// Bucket `<C>head.wal_peer` conditional-write seam (implemented by `bucket_cell::Writer` in
/// production and by deterministic mocks in Shuttle/unit tests).
pub trait WalPeerHead: Send + Sync {
    /// Current `wal_peer` cached from `<C>head`.
    fn current_wal_peer(&self) -> Option<WalPeer>;
    /// Conditionally sets `<C>head.wal_peer = next`.
    fn set_wal_peer(
        &self,
        next: Option<WalPeer>,
    ) -> BoxFuture<'static, Result<bool, bucket_cell::Error>>;
    /// Conditionally swaps `<C>head.wal_peer` from `expected` to `next`.
    fn swap_wal_peer(
        &self,
        expected: Option<WalPeer>,
        next: Option<WalPeer>,
    ) -> BoxFuture<'static, Result<bool, bucket_cell::Error>>;
    /// Clean shutdown helper: clears both `wal_peer` and `open_host` in a single conditional CAS.
    fn detach_wal_and_clear_open_host(
        &self,
    ) -> BoxFuture<'static, Result<bool, bucket_cell::Error>> {
        self.set_wal_peer(None)
    }
}

/// Adapter exposing `Arc<bucket_cell::Writer<B>>` as [`WalPeerHead`].
pub struct WriterWalHead<B: bucket_cell::Bucket>(pub Arc<bucket_cell::Writer<B>>);

impl<B: bucket_cell::Bucket + 'static> WalPeerHead for WriterWalHead<B> {
    fn current_wal_peer(&self) -> Option<WalPeer> {
        self.0.wal_peer()
    }

    fn set_wal_peer(
        &self,
        next: Option<WalPeer>,
    ) -> BoxFuture<'static, Result<bool, bucket_cell::Error>> {
        let writer = Arc::clone(&self.0);
        Box::pin(async move { writer.set_wal_peer(next).await })
    }

    fn swap_wal_peer(
        &self,
        expected: Option<WalPeer>,
        next: Option<WalPeer>,
    ) -> BoxFuture<'static, Result<bool, bucket_cell::Error>> {
        let writer = Arc::clone(&self.0);
        Box::pin(async move { writer.swap_wal_peer(expected.as_ref(), next).await })
    }

    fn detach_wal_and_clear_open_host(
        &self,
    ) -> BoxFuture<'static, Result<bool, bucket_cell::Error>> {
        let writer = Arc::clone(&self.0);
        Box::pin(async move { writer.detach_wal_and_clear_open_host().await })
    }
}

/// Callback telling the cell's background uploader to eagerly close and upload commits up to
/// `wanted_commit` (used during handoff, failover, and clean detach).
pub type UrgeUpload = Arc<dyn Fn(u64) + Send + Sync>;

/// The most that a peer may hold of the cell, in bytes of its files, by segment: each record from
/// before it is sent until the peer is told, on the same stream, that the bucket has its segment.
/// The peer does what the stream says in order, so it never holds more than this.
#[derive(Default)]
struct Backlog {
    segments: BTreeMap<u64, u64>,
    /// The records being sent, each its segment and bytes: a trim may go before one of them.
    sending: Vec<(u64, u64)>,
    /// The last segment the bucket has, if the peer couldn't be told so yet.
    owed: Option<u64>,
}

impl Backlog {
    fn held(&self) -> u64 {
        let sending = self.sending.iter().map(|(_, bytes)| bytes);
        self.segments.values().chain(sending).sum()
    }
}

/// A record being sent to a peer, until its append is answered or given up on: what the peer has of
/// it isn't known then, and it stays in the [`Backlog`] as sent.
struct Sending {
    to: Arc<TrackedStream>,
    record: (u64, u64),
    /// Whether the record waited for room on the peer first.
    waited: bool,
}

impl Sending {
    /// Sends `record`, which this counts.
    async fn append(self, record: &Placed) -> Result<(), PeerWalError> {
        self.to.stream.append(Arc::clone(&record.record)).await?;
        bucket_cell::buggify::sometimes("peer_wal.sent_after_waiting_for_room", self.waited);
        Ok(())
    }
}

impl Drop for Sending {
    fn drop(&mut self) {
        let mut backlog = self.to.backlog();
        if let Some(at) = backlog.sending.iter().position(|sending| *sending == self.record) {
            let (segment, bytes) = backlog.sending.swap_remove(at);
            *backlog.segments.entry(segment).or_default() += bytes;
        }
    }
}

/// Active backup peer stream, and how far it has the writer's log without a gap.
///
/// What a peer has is worth its ack only joined to the bucket: a taker reads the log on from where
/// the bucket's ends, and refuses a gap ([`super::Takeover`]). It also needs each segment
/// from its start, its 4 KiB `LogHeader` first (review #1552 #6510). So a peer takes a record that
/// follows the last it has, or one that starts a segment, once the bucket has the log before it
/// (rule `ack_only_joined`).
struct TrackedStream {
    stream: Arc<dyn PeerWalStream>,
    /// The place ([`Placed`]) of the last record it has of those it has without a gap; none if it
    /// has none, or an append failed.
    last: Mutex<Option<u64>>,
    backlog: Mutex<Backlog>,
}

impl TrackedStream {
    fn new(stream: Arc<dyn PeerWalStream>) -> Arc<Self> {
        Arc::new(Self { stream, last: Mutex::new(None), backlog: Mutex::default() })
    }

    fn backlog(&self) -> std::sync::MutexGuard<'_, Backlog> {
        self.backlog.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The bucket has the segments up to `through`: tells the peer, now or, if it can't be told
    /// now, the next time this is called or a record asks for room.
    fn trim(&self, through: Option<u64>) {
        let mut backlog = self.backlog();
        backlog.owed = backlog.owed.max(through);
        if let Some(through) = backlog.owed
            && self.stream.trim(through)
        {
            backlog.owed = None;
            backlog.segments.retain(|segment, _| *segment > through);
        }
    }

    /// Whether the peer, holding `bytes` more, holds no more than `limit`.
    fn has_room(&self, bytes: u64, limit: u64) -> bool {
        self.trim(None);
        self.backlog().held().saturating_add(bytes) <= limit
    }

    /// Counts `bytes` of `record` as the peer's, about to be sent to it.
    fn sending(self: &Arc<Self>, record: &Placed, bytes: u64) -> Sending {
        let record = (record.record.segment, bytes);
        self.backlog().sending.push(record);
        Sending { to: Arc::clone(self), record, waited: false }
    }

    fn peer(&self) -> &WalPeer {
        self.stream.peer()
    }

    /// Whether this peer, sent `record`, and the bucket, with the commits up to `in_bucket`, have
    /// all of the log up to the record between them.
    fn joins(&self, record: &Placed, in_bucket: u64) -> bool {
        let last = *self.last.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let follows = last.is_some_and(|last| last + 1 == record.place);
        follows || (!record.record.log_header.is_empty() && record.after <= in_bucket)
    }

    fn note_appended(&self, record: &Placed) {
        *self.last.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(record.place);
    }

    /// An append failed: what this peer has of it is not known.
    fn note_failed(&self) {
        *self.last.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    fn drain_requested(&self) -> BoxFuture<'static, bool> {
        self.stream.drain_requested()
    }

    fn close(&self, drop_replica: bool) -> BoxFuture<'static, ()> {
        self.stream.close(drop_replica)
    }
}

/// Active control state of a writer's backup peer attachment (`spec_models::peer_wal::PeerCtrl`).
#[derive(Clone)]
enum Ctrl {
    /// No backup attached (commits wait on S3 `Uploaded`).
    Detached,
    /// Steady state: `<C>head.wal_peer == Some(stream.peer())`.
    Attached { stream: Arc<TrackedStream> },
    /// Controlled backup drain handoff `old -> new_stream`:
    /// - commits `>= watermark` whose segment `new_stream` can decode from its 4 KiB header tee to
    ///   both `old` and `new_stream` (dual-acked until CAS lands),
    /// - mid-segment continuations of a segment started before `new_stream` attached go to `old`
    ///   alone (zero pause!) and extend `need_cold` so S3 holds that entire segment before CAS
    ///   (review #1552 #6510),
    /// - background S3 upload drains `<= need_cold`,
    /// - once `cold >= need_cold`, CAS swaps `old -> new_stream` while dual-acking continues,
    /// - after CAS lands, `old` is dropped (`drop_after_cas`).
    Handoff {
        old: Arc<TrackedStream>,
        new_stream: Arc<TrackedStream>,
        watermark: u64,
        need_cold: u64,
        cas_issued: bool,
    },
    /// Uncontrolled failure or drain fallback of `old`, or predecessor-peer recovery cleanup:
    /// waiting for S3 `cold >= max_peer_acked` before clearing `old` from `<C>head` and dropping
    /// it. Keeps `old_stream` open while S3 catches up so a draining backup peer does not see an
    /// early disconnect and self-drain (fencing the live writer) before `Drop` arrives (review
    /// #1550 #6509). `recovery_orphan_drain` is `Some(orphan_drain)` for recovery cleanup from
    /// `start_recovery_cleanup` and `None` for live failover.
    Failover {
        old: WalPeer,
        old_stream: Option<Arc<TrackedStream>>,
        recovery_orphan_drain: Option<bool>,
    },
}

enum ReplicatePlan {
    NeedAttach,
    Attached(Sending),
    HandoffDual {
        old: Sending,
        new_stream: Sending,
    },
    HandoffOldOnly {
        old: Sending,
        urge: bool,
    },
    ColdOnly,
    /// A peer the record goes to has no room for it yet.
    Full,
}

impl ReplicatePlan {
    /// Notes whether the record waited for room before it goes to the plan's peers, if any.
    fn note_waited(&mut self, waited: bool) {
        match self {
            Self::Attached(sending) | Self::HandoffOldOnly { old: sending, .. } => {
                sending.waited = waited;
            }
            Self::HandoffDual { old, new_stream } => {
                old.waited = waited;
                new_stream.waited = waited;
            }
            Self::NeedAttach | Self::ColdOnly | Self::Full => {}
        }
    }
}

struct Shared {
    ctrl: Ctrl,
    /// Highest commit number acknowledged to a guest via a backup peer.
    max_peer_acked: u64,
    /// Highest commit number submitted to `replicate`.
    last_submitted: u64,
    /// Highest commit number already emitted as `LocalCommit` to the test trace recorder.
    #[cfg(any(test, feature = "testing", all(falsim_cov, target_os = "linux")))]
    last_traced_commit: u64,
    /// `(commit_seq, mid_segment)` captured from the first fragment of a split commit.
    #[cfg(any(test, feature = "testing", all(falsim_cov, target_os = "linux")))]
    pending_commit_mid_segment: Option<(u64, bool)>,
    /// The last segment that the bucket has all of, and all before it: what a peer has of them, one
    /// attached from now on too, which may hold what an earlier stream of this writer's left on it.
    segments_in_bucket: Option<u64>,
    /// True once `detach_and_close` or `stop_background` has begun.
    closing: bool,
    /// Number of `<C>head` writes (`swap_wal_peer` / `set_wal_peer` / detach) currently in flight.
    /// Synchronized under `self.state` with `closing` so `stop_background` deterministically knows
    /// whether a cut-short abort interrupted an in-flight HTTP PUT (review #2118 #8483).
    in_flight_head_writes: usize,
    /// The peers a write was to have the head name, and whose answer never came: its caller gave up
    /// on it, or it failed. The head may name one until a later write of it is answered.
    maybe_named: Vec<WalPeer>,
    /// Handles for background transition/watcher tasks (`run_failover`, `handle_drain_requested`,
    /// drain watcher) aborted when the cell closes or its uploader stops so a closed cell can
    /// never mutate `<C>head` afterwards (board 20833).
    bg_tasks: Vec<tokio::task::AbortHandle>,
}

/// Monotonic `u64` watermark with deterministic waiter wakeup (avoids `tokio::sync::watch`'s
/// `BigNotify`, which hashes waiters onto shards with `thread_rng_n(8)` and breaks madsim
/// determinism when multiple tasks wait on the same watermark). It ends when what advances it
/// does, and a wait for what it never reached with it.
struct Watermark {
    value: AtomicU64,
    ended: OnceLock<Failure>,
    changed: Notify,
}

impl Watermark {
    fn new(initial: u64) -> Self {
        Self { value: AtomicU64::new(initial), ended: OnceLock::new(), changed: Notify::new() }
    }

    fn current(&self) -> u64 {
        self.value.load(Ordering::Acquire)
    }

    fn advance(&self, next: u64) {
        if self.value.fetch_max(next, Ordering::AcqRel) < next {
            self.changed.notify_waiters();
        }
    }

    /// Nothing advances it from now on, for `why`.
    fn end(&self, why: Failure) {
        // Ended already: it says why it first did.
        let _ = self.ended.set(why);
        self.changed.notify_waiters();
    }

    /// Whether it reached `target`, or never will; none if it may yet.
    fn reached(&self, target: u64) -> Option<Result<(), Failure>> {
        if self.current() >= target {
            return Some(Ok(()));
        }
        self.ended.get().map(|why| Err(why.clone()))
    }

    async fn wait_for(&self, target: u64) -> Result<(), Failure> {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(reached) = self.reached(target) {
                return reached;
            }
            notified.await;
        }
    }
}

/// The BUGGIFY site at which a write naming a peer was made, and its writer has yet to hear of it.
const NAMED_UNHEARD: &str = "peer_wal.named_unheard";

/// A `<C>head` write admitted, counted in [`Shared::in_flight_head_writes`] until it is answered.
/// Dropped before, whether it lands isn't known: the host is told, so that a later hand-over's offer
/// fences the abandoned HTTP PUT (review #2118 #8483).
struct HeadWrite<'a> {
    replicator: &'a PeerWalReplicator,
    answered: bool,
}

/// What came of asking `<C>head` to name a peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Named {
    /// A conditional write named it, after which none asked for before can land.
    Written,
    /// It was named already, as the writer's last reading of the head says: one asked for before, of
    /// another peer, may land still.
    Already,
    /// The head names another.
    Other,
}

impl HeadWrite<'_> {
    async fn run<T>(mut self, write: impl Future<Output = T>) -> T {
        let answer = write.await;
        self.answered = true;
        answer
    }
}

impl Drop for HeadWrite<'_> {
    fn drop(&mut self) {
        {
            let state = &self.replicator.state;
            let mut g = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            g.in_flight_head_writes = g.in_flight_head_writes.saturating_sub(1);
        }
        if !self.answered {
            self.replicator.note_uncertain_head_write();
        }
    }
}

/// Writer-side Peer WAL replicator owned by an open `Fsync::Wal` cell.
pub struct PeerWalReplicator {
    cell: CellId,
    writer_epoch: u64,
    client: Arc<dyn PeerWalClient>,
    head: Arc<dyn WalPeerHead>,
    urge_upload: UrgeUpload,
    /// The commit through which the bucket has the log: ended with the cell's uploader.
    cold: Watermark,
    /// The highest commit on a backup peer or in the bucket, all before it with it.
    durable: AtomicU64,
    state: Mutex<Shared>,
    /// Serializes `<C>head.wal_peer` transitions (attach, handoff CAS, failover clear, detach).
    transition_lock: tokio::sync::Mutex<()>,
    state_changed: Notify,
    /// Invoked whenever a `<C>head` PUT is cancelled or aborted mid-flight so the host knows to
    /// fence any delayed HTTP PUT before issuing a handover offer (review #2118 #8483).
    on_uncertain_head_write: OnceLock<Arc<dyn Fn() + Send + Sync>>,
}

impl PeerWalReplicator {
    /// Creates a new replicator for `(cell, writer_epoch)` starting at S3 acknowledged commit
    /// `initial_cold`.
    pub fn new(
        cell: CellId,
        writer_epoch: u64,
        initial_cold: u64,
        client: Arc<dyn PeerWalClient>,
        head: Arc<dyn WalPeerHead>,
        urge_upload: UrgeUpload,
    ) -> Arc<Self> {
        Arc::new(Self {
            cell,
            writer_epoch,
            client,
            head,
            urge_upload,
            cold: Watermark::new(initial_cold),
            durable: AtomicU64::new(initial_cold),
            state: Mutex::new(Shared {
                ctrl: Ctrl::Detached,
                max_peer_acked: initial_cold,
                last_submitted: initial_cold,
                #[cfg(any(test, feature = "testing", all(falsim_cov, target_os = "linux")))]
                last_traced_commit: initial_cold,
                #[cfg(any(test, feature = "testing", all(falsim_cov, target_os = "linux")))]
                pending_commit_mid_segment: None,
                segments_in_bucket: None,
                closing: false,
                in_flight_head_writes: 0,
                maybe_named: Vec::new(),
                bg_tasks: Vec::new(),
            }),
            transition_lock: tokio::sync::Mutex::new(()),
            state_changed: Notify::new(),
            on_uncertain_head_write: OnceLock::new(),
        })
    }

    /// Registers a callback invoked if any `<C>head` write is interrupted or aborted mid-flight.
    pub fn set_on_uncertain_head_write(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        // OnceLock: configured once right after construction.
        let _ = self.on_uncertain_head_write.set(cb);
    }

    fn note_uncertain_head_write(&self) {
        if let Some(cb) = self.on_uncertain_head_write.get() {
            cb();
        }
    }

    /// Counts a `<C>head` write about to be made, of whose admission `g` is the lock: none once
    /// closing.
    fn admit_head_write<'a>(&'a self, g: &mut Shared) -> Option<HeadWrite<'a>> {
        if g.closing {
            return None;
        }
        Some(self.count_head_write(g))
    }

    fn count_head_write<'a>(&'a self, g: &mut Shared) -> HeadWrite<'a> {
        g.in_flight_head_writes = g.in_flight_head_writes.saturating_add(1);
        HeadWrite { replicator: self, answered: false }
    }

    /// Runs `write`, which takes `wal_peer` off `<C>head`, unless the replicator closes: none then,
    /// the write not made.
    async fn clear_on_head<F>(&self, write: F) -> Option<Result<bool, bucket_cell::Error>>
    where
        F: Future<Output = Result<bool, bucket_cell::Error>>,
    {
        let admitted = {
            let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            self.admit_head_write(&mut g)?
        };
        Some(self.cleared(admitted.run(write).await))
    }

    /// The `answer` to a write that takes `wal_peer` off the head, which then names none.
    fn cleared(
        &self,
        answer: Result<bool, bucket_cell::Error>,
    ) -> Result<bool, bucket_cell::Error> {
        // Else nothing was written, and a write asked for before may land still.
        if matches!(answer, Ok(true)) {
            self.lock_state().maybe_named.clear();
        }
        answer
    }

    /// Gives up `stream`, whose peer no write was to name since it opened. Its replica goes with it,
    /// unless the head names it, as far as this writer knows, or an earlier stream's write to the
    /// same peer may have: the peer went on from the replica of that one, as it does for a writer's
    /// epoch.
    async fn give_up(&self, stream: &TrackedStream) {
        let peer = stream.peer();
        let known = self.head.current_wal_peer();
        let maybe_named = (self.lock_state().maybe_named.iter().chain(&known))
            .any(|named| named.names(peer.epoch, peer.incarnation));
        stream.close(!maybe_named).await;
    }

    /// Lets go of every stream, each peer's replica left to it, if `why` says that another took the
    /// cell, which this writer can do nothing for any more: a peer that hears nothing of that takes
    /// the writer for one that will, and never ends its own drain. And it attaches none from then on:
    /// the peer it left may be the one the taker reads, and would go on from the same replica.
    ///
    /// Not for another reason. A write of this writer's that names a peer may land still, as none
    /// can once another wrote the head, and that peer, its stream ended, would sweep the replica as
    /// one the head doesn't name.
    fn leave_if_taken(&self, why: &bucket_cell::Error) {
        if !matches!(why, bucket_cell::Error::Fenced | bucket_cell::Error::Deleted) {
            return;
        }
        let left = {
            let mut g = self.lock_state();
            g.closing = true;
            std::mem::replace(&mut g.ctrl, Ctrl::Detached)
        };
        // The streams' end is what the peers hear.
        drop(left);
        // A record may wait for room on one.
        self.state_changed.notify_waiters();
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Runs `write`, `admitted`, which has `<C>head` name `stream`'s peer, and lets go of `stream`
    /// unless the head names it: whether it does, or why that isn't known.
    ///
    /// The one place that decides what becomes of a peer whose naming was asked for. Its replica is
    /// dropped only if the head is known not to name it (rule `abort_only_before_cas`): a write that
    /// failed may have landed, its answer lost before another host took the cell, and that host then
    /// reads this replica, which may hold commits answered for. Kept for nothing, the peer finds it
    /// an orphan, and sweeps it.
    async fn name_on_head<F>(
        &self,
        admitted: HeadWrite<'_>,
        stream: &TrackedStream,
        write: F,
    ) -> Result<bool, bucket_cell::Error>
    where
        F: Future<Output = Result<Named, bucket_cell::Error>>,
    {
        // Until it is answered, which a caller that gives up on this never hears.
        {
            let maybe_named = &mut self.lock_state().maybe_named;
            if !maybe_named.contains(stream.peer()) {
                maybe_named.push(stream.peer().clone());
            }
        }
        let named = admitted
            .run(async {
                let named = write.await;
                // The answer comes late, commits going on.
                if bucket_cell::buggify!(0.25, NAMED_UNHEARD) {
                    bucket_cell::buggify::hold(std::time::Duration::from_millis(500)).await;
                }
                named
            })
            .await;
        match &named {
            Ok(Named::Written) => self.lock_state().maybe_named.clear(),
            Ok(Named::Already) => {}
            Ok(Named::Other) => stream.close(true).await,
            // Returned below.
            Err(_) => {
                bucket_cell::buggify::probe("peer_wal.kept_as_maybe_named");
                stream.close(false).await;
            }
        }
        Ok(named? != Named::Other)
    }

    /// Sleeps for `bucket_cell::buggify::hold(dur)` unless `closing` becomes true first.
    /// Returns `true` if the hold finished normally, or `false` if closing intervened.
    async fn hold_or_closing(&self, dur: std::time::Duration) -> bool {
        let mut hold = std::pin::pin!(bucket_cell::buggify::hold(dur));
        loop {
            let notified = self.state_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_closing() {
                return false;
            }
            tokio::select! {
                biased;
                () = notified => {}
                () = hold.as_mut() => return !self.is_closing(),
            }
        }
    }

    /// Spawns a background transition/watcher task tracked on this replicator so closing or
    /// cutting the uploader short aborts it cleanly. Returns without spawning if already closing.
    fn spawn_bg<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if g.closing {
            return;
        }
        g.bg_tasks.retain(|h| !h.is_finished());
        let handle = tokio::spawn(fut);
        g.bg_tasks.push(handle.abort_handle());
    }

    /// Marks the replicator closing, wakes any waiters, and aborts all spawned background
    /// transition/watcher tasks so none can mutate `<C>head` after the cell closes or its
    /// uploader is cut short. If a `<C>head` write was already in flight, notifies the host so a
    /// subsequent handover offer fences the abandoned HTTP PUT (review #2118 #8483).
    pub fn stop_background(&self) {
        let (handles, had_in_flight) = {
            let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            g.closing = true;
            (std::mem::take(&mut g.bg_tasks), g.in_flight_head_writes > 0)
        };
        if had_in_flight {
            self.note_uncertain_head_write();
        }
        self.state_changed.notify_waiters();
        for handle in handles {
            handle.abort();
        }
    }

    fn is_closing(&self) -> bool {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).closing
    }

    /// Advances the S3 acknowledged commit watermark (`cold`) and trims active backup peer(s)
    /// through `through_segment`.
    ///
    /// Trims are queued BEFORE waking `cold` waiters so a `B1 -> B2` handoff never issues its
    /// head CAS while an already-uploaded segment's trim is still unqueued.
    pub fn note_cold_ack(&self, cold_commit: u64, through_segment: Option<u64>) {
        if through_segment.is_some() {
            let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            g.segments_in_bucket = g.segments_in_bucket.max(through_segment);
            let through = g.segments_in_bucket;
            match &g.ctrl {
                Ctrl::Attached { stream } => stream.trim(through),
                Ctrl::Handoff { old, new_stream, .. } => {
                    old.trim(through);
                    new_stream.trim(through);
                }
                Ctrl::Detached | Ctrl::Failover { .. } => {}
            }
            drop(g);
            // A record may wait for the room.
            self.state_changed.notify_waiters();
        }
        bucket_cell::trace_peer_wal!(
            Some(self.cell),
            bucket_cell::spec_trace::PeerWalEventKind::UploadToS3 {
                writer_epoch: self.writer_epoch,
                cold: self.cold.current().max(cold_commit),
            }
        );
        self.note_durable(cold_commit);
        self.cold.advance(cold_commit);
    }

    /// The cell's uploader stopped, for `why`: the bucket gets no more of its commits, what
    /// waits for one of them fails, and any background Peer WAL transition tasks stop so they can
    /// never mutate `<C>head` after close.
    pub fn uploads_ended(&self, why: Failure) {
        self.stop_background();
        if let Failure::Bucket(why) = &why {
            self.leave_if_taken(why);
        }
        self.cold.end(why);
    }

    fn note_durable(&self, seq: u64) {
        self.durable.fetch_max(seq, Ordering::AcqRel);
    }

    /// Highest commit number known durable on either a backup peer or object storage.
    pub fn durable_through(&self) -> u64 {
        self.durable.load(Ordering::Acquire)
    }

    /// Registers a predecessor backup peer `old` preserved across takeover (`preserve_peer_on_take`)
    /// whose recovered commits up through `recovered_commit` must be uploaded to object storage
    /// before clearing `<C>head.wal_peer` and sending `Drop(old)` (`upload_before_clear`).
    pub fn start_recovery_cleanup(
        self: &Arc<Self>,
        old: WalPeer,
        recovered_commit: u64,
        orphan_drain: bool,
    ) {
        {
            let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            g.max_peer_acked = g.max_peer_acked.max(recovered_commit);
            g.last_submitted = g.last_submitted.max(recovered_commit);
            #[cfg(any(test, feature = "testing", all(falsim_cov, target_os = "linux")))]
            {
                g.last_traced_commit = g.last_traced_commit.max(recovered_commit);
            }
            g.ctrl = Ctrl::Failover {
                old: old.clone(),
                old_stream: None,
                recovery_orphan_drain: Some(orphan_drain),
            };
        }
        (self.urge_upload)(recovered_commit);
        let this = Arc::clone(self);
        self.spawn_bg(async move {
            this.run_failover(old, false, orphan_drain).await;
        });
    }

    /// Current attached backup peer (if steady-state `Attached`).
    pub fn attached_peer(&self) -> Option<WalPeer> {
        let g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        match &g.ctrl {
            Ctrl::Attached { stream } => Some(stream.peer().clone()),
            Ctrl::Handoff { old, .. } => Some(old.peer().clone()),
            Ctrl::Failover { old, .. } => Some(old.clone()),
            Ctrl::Detached => None,
        }
    }

    /// Attaches an initial backup peer (if currently `Detached`), enforcing `cas_before_ack`:
    /// `<C>head.wal_peer = Some(peer)` MUST land before any commit ACKs via that peer.
    ///
    /// Returns `Ok(true)` if attached, `Ok(false)` if no peer is currently available (commits will
    /// complete via S3 `Uploaded`), or `Err` on fatal bucket fencing.
    pub async fn ensure_attached(self: &Arc<Self>) -> Result<bool, bucket_cell::Error> {
        let _guard = self.transition_lock.lock().await;
        {
            let g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if g.closing {
                return Ok(false);
            }
            if matches!(g.ctrl, Ctrl::Attached { .. } | Ctrl::Handoff { .. }) {
                return Ok(true);
            }
        }
        self.attach_locked(&[]).await
    }

    async fn attach_locked(
        self: &Arc<Self>,
        exclude: &[String],
    ) -> Result<bool, bucket_cell::Error> {
        let mut tried: Vec<String> = exclude.to_vec();
        let base_commit = self.cold.current();
        loop {
            let Some(addr) = self.client.pick_peer(&tried) else {
                return Ok(false);
            };
            tried.push(addr.clone());
            let stream = match self
                .client
                .open_stream(self.cell, self.writer_epoch, base_commit, &addr)
                .await
            {
                Ok(s) => TrackedStream::new(s),
                Err(
                    PeerWalError::Draining
                    | PeerWalError::ResourceExhausted
                    | PeerWalError::Unavailable(_),
                ) => {
                    continue;
                }
                Err(PeerWalError::Fenced { .. }) => return Err(bucket_cell::Error::Fenced),
                // Any other candidate-specific error (e.g. WrongIncarnation / Io) skips this peer
                // and tries the next peer; if none succeed we fall back cleanly to S3 upload.
                Err(err) => {
                    log::warn!("peer WAL: skipping candidate peer {addr}: {err}");
                    continue;
                }
            };
            let peer = stream.peer().clone();
            bucket_cell::trace_peer_wal!(
                Some(self.cell),
                bucket_cell::spec_trace::PeerWalEventKind::StartAttach {
                    writer_epoch: self.writer_epoch,
                    target: (&peer).into(),
                    base_commit,
                }
            );
            if bucket_cell::buggify!(0.25)
                && !self.hold_or_closing(std::time::Duration::from_millis(500)).await
            {
                self.give_up(&stream).await;
                return Ok(false);
            }
            let admitted = {
                let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let admitted = self.admit_head_write(&mut g);
                if admitted.is_some() {
                    bucket_cell::trace_peer_wal!(
                        Some(self.cell),
                        bucket_cell::spec_trace::PeerWalEventKind::IssueAttachCas {
                            writer_epoch: self.writer_epoch,
                            target: (&peer).into(),
                        }
                    );
                }
                admitted
            };
            let Some(admitted) = admitted else {
                self.give_up(&stream).await;
                return Ok(false);
            };
            // Rule `cas_before_ack`: publish `wal_peer` in `<C>head` BEFORE using `stream` to ACK.
            // Written or not, the head then names the peer: false says that it did already.
            let named = self.head.set_wal_peer(Some(peer));
            let named = async {
                let written = named.await?;
                Ok(if written { Named::Written } else { Named::Already })
            };
            self.name_on_head(admitted, &stream, named).await?;
            let closing = {
                let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if g.closing {
                    true
                } else {
                    stream.trim(g.segments_in_bucket);
                    g.ctrl = Ctrl::Attached { stream: Arc::clone(&stream) };
                    bucket_cell::trace_peer_wal!(
                        Some(self.cell),
                        bucket_cell::spec_trace::PeerWalEventKind::LandAttachCas {
                            writer_epoch: self.writer_epoch,
                            peer: stream.peer().into(),
                        }
                    );
                    false
                }
            };
            if closing {
                // Closing concurrently with attach: never start a fresh `<C>head` write after
                // `closing` is set (which could race `stop_background` + handover offer; review
                // #2133 #8584). Clean shutdown (`detach_and_close_with`) acquires `transition_lock`
                // next and clears `<C>head.wal_peer = None` itself; disconnect without sending
                // `Drop` so `drop_after_cas` is preserved.
                stream.close(false).await;
                return Ok(false);
            }
            bucket_cell::buggify::probe("peer_wal.peer_attached");
            self.state_changed.notify_waiters();
            self.spawn_drain_watcher(&stream);
            return Ok(true);
        }
    }

    /// Hands the cell off once `stream`'s peer asks it to, or fails it over once the peer answers
    /// nothing more: no append may wait to hear of that, and the peer can't drain while the cell's
    /// head names it.
    fn spawn_drain_watcher(self: &Arc<Self>, stream: &Arc<TrackedStream>) {
        let weak = Arc::downgrade(self);
        let watched = Arc::downgrade(stream);
        let watched_peer = stream.peer().clone();
        // Obtain the `'static` drain-wait future before spawning so this task never retains
        // `Arc<TrackedStream>` (whose sender keeps the gRPC stream open on the backup peer) or a
        // strong `Arc<PeerWalReplicator>` after an aborted/fenced close.
        let drain_fut = stream.drain_requested();
        self.spawn_bg(async move {
            let draining = drain_fut.await;
            let Some(this) = weak.upgrade() else { return };
            if this.is_closing() {
                return;
            }
            if draining {
                this.handle_drain_requested(watched_peer).await;
            } else if let Some(ended) = watched.upgrade() {
                this.enter_failover(&ended, 0);
            }
        });
    }

    /// Where `record`, of `bytes` in a peer's file, goes now.
    fn plan_replicate(&self, record: &Placed, bytes: u64, allow_attach: bool) -> ReplicatePlan {
        let limit = self.client.recovery_limit();
        let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let seq = record.record.commit_seq;
        g.last_submitted = g.last_submitted.max(seq);
        #[cfg(any(test, feature = "testing", all(falsim_cov, target_os = "linux")))]
        if seq > g.last_traced_commit {
            let mid_segment = match g.pending_commit_mid_segment {
                Some((pending_seq, first_mid)) if pending_seq == seq => first_mid,
                _ => {
                    let first_mid = record.record.log_header.is_empty();
                    if !record.record.completes_commit {
                        g.pending_commit_mid_segment = Some((seq, first_mid));
                    }
                    first_mid
                }
            };
            if record.record.completes_commit {
                g.last_traced_commit = seq;
                g.pending_commit_mid_segment = None;
                bucket_cell::trace_peer_wal!(
                    Some(self.cell),
                    bucket_cell::spec_trace::PeerWalEventKind::LocalCommit {
                        writer_epoch: self.writer_epoch,
                        seq,
                        mid_segment,
                    }
                );
            }
        }
        let in_bucket = self.cold.current();
        match &mut g.ctrl {
            Ctrl::Detached => {
                if allow_attach {
                    ReplicatePlan::NeedAttach
                } else {
                    ReplicatePlan::ColdOnly
                }
            }
            Ctrl::Failover { .. } => ReplicatePlan::ColdOnly,
            Ctrl::Attached { stream } => {
                if !stream.joins(record, in_bucket) {
                    ReplicatePlan::ColdOnly
                } else if stream.has_room(bytes, limit) {
                    ReplicatePlan::Attached(stream.sending(record, bytes))
                } else {
                    ReplicatePlan::Full
                }
            }
            Ctrl::Handoff { old, new_stream, watermark, need_cold, cas_issued } => {
                let old_joins = old.joins(record, in_bucket);
                // The bucket has `need_cold` by the time a taker reads `new_stream`'s peer, which
                // the CAS makes it do.
                let by_cas = if *cas_issued { in_bucket } else { in_bucket.max(*need_cold) };
                if seq >= *watermark && new_stream.joins(record, by_cas) {
                    if !old_joins {
                        ReplicatePlan::ColdOnly
                    } else if old.has_room(bytes, limit) && new_stream.has_room(bytes, limit) {
                        ReplicatePlan::HandoffDual {
                            old: old.sending(record, bytes),
                            new_stream: new_stream.sending(record, bytes),
                        }
                    } else {
                        ReplicatePlan::Full
                    }
                } else if old_joins && !*cas_issued && !old.has_room(bytes, limit) {
                    ReplicatePlan::Full
                } else if old_joins && !*cas_issued {
                    // Mid-segment continuation of a segment started before `new_stream` attached
                    // (or `seq < watermark`): replicate to `old` alone (zero pause!) and extend
                    // `need_cold` atomically so S3 holds this entire segment before CAS swaps to
                    // `new_stream` and drops `old` (review #1552 #6510).
                    *need_cold = (*need_cold).max(seq);
                    let urge = seq >= *watermark;
                    ReplicatePlan::HandoffOldOnly { old: old.sending(record, bytes), urge }
                } else {
                    ReplicatePlan::ColdOnly
                }
            }
        }
    }

    /// Where `record` goes, once each peer it goes to has room for it (rule `bounded_backlog`); none
    /// if the bucket has it first, which it is asked for meanwhile, with all that the peers hold.
    async fn plan_with_room(
        self: &Arc<Self>,
        record: &Placed,
        bytes: u64,
    ) -> Result<Option<ReplicatePlan>, Failure> {
        let seq = record.record.commit_seq;
        let mut waited = false;
        loop {
            let changed = self.state_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let mut plan = match self.plan_replicate(record, bytes, true) {
                ReplicatePlan::NeedAttach => {
                    if self.ensure_attached().await? {
                        self.plan_replicate(record, bytes, false)
                    } else {
                        ReplicatePlan::ColdOnly
                    }
                }
                other => other,
            };
            if !matches!(plan, ReplicatePlan::Full) {
                plan.note_waited(waited);
                return Ok(Some(plan));
            }
            if !waited {
                waited = true;
                bucket_cell::buggify::probe("peer_wal.waited_for_room");
                (self.urge_upload)(seq);
            }
            tokio::select! {
                biased;
                uploaded = self.cold.wait_for(seq) => return uploaded.map(|()| None),
                () = changed => {}
            }
        }
    }

    /// Replicates one `Fsync::Wal` commit record and waits until it is durable—either via the
    /// active backup peer(s) (`Attached` / `Handoff` dual-ack) **or** via S3 `Uploaded`
    /// (`cold >= record.commit_seq`). Fails if neither can be: the writer is fenced, or its
    /// uploader stopped.
    pub async fn replicate(self: &Arc<Self>, record: Placed) -> Result<(), Failure> {
        let seq = record.record.commit_seq;
        let completes_commit = record.record.completes_commit;
        if self.cold.current() >= seq {
            return Ok(());
        }

        // Too large for a peer to hold in any case, it waits for the bucket as any without room.
        let bytes = record.record.frame_bytes().map_err(|err| Failure::msg(err.to_string()))?;
        let Some(plan) = self.plan_with_room(&record, bytes).await? else {
            if completes_commit {
                self.note_durable(seq);
                bucket_cell::trace_peer_wal!(
                    Some(self.cell),
                    bucket_cell::spec_trace::PeerWalEventKind::AckViaS3 {
                        writer_epoch: self.writer_epoch,
                        seq,
                        cold: self.cold.current(),
                        acked: self.durable_through(),
                    }
                );
            }
            return Ok(());
        };

        match plan {
            ReplicatePlan::Attached(sending) => {
                let stream = Arc::clone(&sending.to);
                if bucket_cell::buggify!(0.15) {
                    bucket_cell::buggify::hold(std::time::Duration::from_millis(200)).await;
                }
                let peer_fut = sending.append(&record);
                let cold_fut = self.cold.wait_for(seq);
                tokio::select! {
                    biased;
                    uploaded = cold_fut => {
                        if uploaded.is_ok() && completes_commit {
                            bucket_cell::trace_peer_wal!(
                                Some(self.cell),
                                bucket_cell::spec_trace::PeerWalEventKind::AckViaS3 {
                                    writer_epoch: self.writer_epoch,
                                    seq,
                                    cold: self.cold.current(),
                                    acked: self.durable_through(),
                                }
                            );
                        }
                        uploaded
                    }
                    res = peer_fut => match res {
                        Ok(()) => {
                            stream.note_appended(&record);
                            let mut g = self
                                .state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            g.max_peer_acked = g.max_peer_acked.max(seq);
                            let max_peer_acked = g.max_peer_acked;
                            if completes_commit {
                                self.note_durable(seq);
                                bucket_cell::buggify::probe("peer_wal.ack_via_peer");
                                bucket_cell::trace_peer_wal!(
                                    Some(self.cell),
                                    bucket_cell::spec_trace::PeerWalEventKind::AckViaPeer {
                                        writer_epoch: self.writer_epoch,
                                        seq,
                                        max_peer_acked,
                                        acked: self.durable_through(),
                                    }
                                );
                            }
                            drop(g);
                            Ok(())
                        }
                        Err(PeerWalError::Fenced { .. }) => Err(bucket_cell::Error::Fenced.into()),
                        Err(err) => {
                            stream.note_failed();
                            log::warn!(
                                "cladefs: peer WAL backup {} failed on cell {}: {err}; falling back to bucket upload",
                                stream.peer().addr,
                                self.cell
                            );
                            self.enter_failover(&stream, seq);
                            self.cold.wait_for(seq).await?;
                            if completes_commit {
                                bucket_cell::trace_peer_wal!(
                                    Some(self.cell),
                                    bucket_cell::spec_trace::PeerWalEventKind::AckViaS3 {
                                        writer_epoch: self.writer_epoch,
                                        seq,
                                        cold: self.cold.current(),
                                        acked: self.durable_through(),
                                    }
                                );
                            }
                            Ok(())
                        }
                    }
                }
            }
            ReplicatePlan::HandoffDual { old: to_old, new_stream: to_new } => {
                let (old, new_stream) = (Arc::clone(&to_old.to), Arc::clone(&to_new.to));
                // Rule `dual_ack_until_cas_done`: tee commits `>= watermark` whose segment
                // `new_stream` holds from its 4 KiB header to BOTH `old` and `new_stream` and wait
                // for BOTH ACKs (still 1 peer RTT — zero pause!).
                let dual_fut =
                    futures::future::join(to_old.append(&record), to_new.append(&record));
                let cold_fut = self.cold.wait_for(seq);
                tokio::select! {
                    biased;
                    uploaded = cold_fut => {
                        if uploaded.is_ok() && completes_commit {
                            bucket_cell::trace_peer_wal!(
                                Some(self.cell),
                                bucket_cell::spec_trace::PeerWalEventKind::AckViaS3 {
                                    writer_epoch: self.writer_epoch,
                                    seq,
                                    cold: self.cold.current(),
                                    acked: self.durable_through(),
                                }
                            );
                        }
                        uploaded
                    }
                    (r1, r2) = dual_fut => match (r1, r2) {
                        (Ok(()), Ok(())) => {
                            old.note_appended(&record);
                            new_stream.note_appended(&record);
                            let mut g = self
                                .state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            g.max_peer_acked = g.max_peer_acked.max(seq);
                            let max_peer_acked = g.max_peer_acked;
                            if completes_commit {
                                self.note_durable(seq);
                                bucket_cell::buggify::probe("peer_wal.ack_via_peer");
                                bucket_cell::trace_peer_wal!(
                                    Some(self.cell),
                                    bucket_cell::spec_trace::PeerWalEventKind::AckViaPeer {
                                        writer_epoch: self.writer_epoch,
                                        seq,
                                        max_peer_acked,
                                        acked: self.durable_through(),
                                    }
                                );
                            }
                            drop(g);
                            Ok(())
                        }
                        (Err(PeerWalError::Fenced { .. }), _)
                        | (_, Err(PeerWalError::Fenced { .. })) => {
                            Err(bucket_cell::Error::Fenced.into())
                        }
                        (r1, r2) => {
                            if r1.is_err() {
                                old.note_failed();
                            } else {
                                old.note_appended(&record);
                            }
                            if r2.is_err() {
                                new_stream.note_failed();
                                let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                if let Ctrl::Handoff { need_cold, cas_issued, .. } = &mut g.ctrl
                                    && !*cas_issued
                                {
                                    *need_cold = (*need_cold).max(seq);
                                    let nc = *need_cold;
                                    bucket_cell::trace_peer_wal!(
                                        Some(self.cell),
                                        bucket_cell::spec_trace::PeerWalEventKind::FailHandoffNewAppend {
                                            writer_epoch: self.writer_epoch,
                                            seq,
                                            need_cold: nc,
                                        }
                                    );
                                }
                            } else {
                                new_stream.note_appended(&record);
                            }
                            let err = r1.and(r2).unwrap_err();
                            log::warn!(
                                "cladefs: peer WAL handoff append error on cell {}: {err}; waiting for bucket upload",
                                self.cell
                            );
                            (self.urge_upload)(seq);
                            self.cold.wait_for(seq).await?;
                            if completes_commit {
                                bucket_cell::trace_peer_wal!(
                                    Some(self.cell),
                                    bucket_cell::spec_trace::PeerWalEventKind::AckViaS3 {
                                        writer_epoch: self.writer_epoch,
                                        seq,
                                        cold: self.cold.current(),
                                        acked: self.durable_through(),
                                    }
                                );
                            }
                            Ok(())
                        }
                    }
                }
            }
            ReplicatePlan::HandoffOldOnly { old: sending, urge } => {
                let old = Arc::clone(&sending.to);
                if urge {
                    (self.urge_upload)(seq);
                }
                let peer_fut = sending.append(&record);
                let cold_fut = self.cold.wait_for(seq);
                tokio::select! {
                    biased;
                    uploaded = cold_fut => {
                        if uploaded.is_ok() && completes_commit {
                            bucket_cell::trace_peer_wal!(
                                Some(self.cell),
                                bucket_cell::spec_trace::PeerWalEventKind::AckViaS3 {
                                    writer_epoch: self.writer_epoch,
                                    seq,
                                    cold: self.cold.current(),
                                    acked: self.durable_through(),
                                }
                            );
                        }
                        uploaded
                    }
                    res = peer_fut => match res {
                        Ok(()) => {
                            old.note_appended(&record);
                            let mut g = self
                                .state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            g.max_peer_acked = g.max_peer_acked.max(seq);
                            let max_peer_acked = g.max_peer_acked;
                            if completes_commit {
                                self.note_durable(seq);
                                bucket_cell::buggify::probe("peer_wal.ack_via_peer");
                                bucket_cell::trace_peer_wal!(
                                    Some(self.cell),
                                    bucket_cell::spec_trace::PeerWalEventKind::AckViaPeer {
                                        writer_epoch: self.writer_epoch,
                                        seq,
                                        max_peer_acked,
                                        acked: self.durable_through(),
                                    }
                                );
                            }
                            drop(g);
                            Ok(())
                        }
                        Err(PeerWalError::Fenced { .. }) => Err(bucket_cell::Error::Fenced.into()),
                        Err(err) => {
                            old.note_failed();
                            log::warn!(
                                "cladefs: peer WAL handoff old-peer append error on cell {}: {err}; waiting for bucket upload",
                                self.cell
                            );
                            (self.urge_upload)(seq);
                            self.cold.wait_for(seq).await?;
                            if completes_commit {
                                bucket_cell::trace_peer_wal!(
                                    Some(self.cell),
                                    bucket_cell::spec_trace::PeerWalEventKind::AckViaS3 {
                                        writer_epoch: self.writer_epoch,
                                        seq,
                                        cold: self.cold.current(),
                                        acked: self.durable_through(),
                                    }
                                );
                            }
                            Ok(())
                        }
                    }
                }
            }
            ReplicatePlan::NeedAttach | ReplicatePlan::ColdOnly | ReplicatePlan::Full => {
                (self.urge_upload)(seq);
                self.cold.wait_for(seq).await?;
                if completes_commit {
                    self.note_durable(seq);
                    bucket_cell::trace_peer_wal!(
                        Some(self.cell),
                        bucket_cell::spec_trace::PeerWalEventKind::AckViaS3 {
                            writer_epoch: self.writer_epoch,
                            seq,
                            cold: self.cold.current(),
                            acked: self.durable_through(),
                        }
                    );
                }
                Ok(())
            }
        }
    }

    /// Triggered when the active backup peer pushes `DrainRequested` (`SIGTERM` controlled
    /// shutdown): performs a zero-pause make-before-break handoff `B1 -> B2`.
    async fn handle_drain_requested(self: &Arc<Self>, draining_peer: WalPeer) {
        let _guard = self.transition_lock.lock().await;
        let old = {
            let g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if g.closing {
                return;
            }
            match &g.ctrl {
                Ctrl::Attached { stream } if stream.peer() == &draining_peer => Arc::clone(stream),
                _ => return,
            }
        };

        // Pick a fresh non-draining replacement peer `B2` (excluding `B1`) while commits continue
        // at full speed on `B1`. Pass the current cold floor as `base_commit`; the exact handoff
        // `watermark` is computed atomically under `self.state` AFTER `open_stream` returns so
        // commits ACKed on `B1` during `open_stream` are covered by S3 before CAS (review #1550
        // #6507).
        let mut tried = vec![draining_peer.addr.clone()];
        let mut opened_new: Option<Arc<TrackedStream>> = None;
        let base_commit = self.cold.current();
        while let Some(addr) = self.client.pick_peer(&tried) {
            tried.push(addr.clone());
            match self.client.open_stream(self.cell, self.writer_epoch, base_commit, &addr).await {
                Ok(stream) => {
                    opened_new = Some(TrackedStream::new(stream));
                    break;
                }
                // Try the next peer; if none is available we fall through to clean S3 detach.
                Err(err) => {
                    log::warn!("peer WAL: handoff candidate {addr} failed: {err}");
                    continue;
                }
            }
        }

        let Some(new_stream) = opened_new else {
            // No healthy replacement peer available: stop routing new commits to `old` BEFORE
            // snapshotting `target` so no concurrent `replicate()` can ACK a commit > `target` on
            // `old` while we wait for S3 to catch up and drop `old` (review #1540 #6486). Keep
            // `old` stream open in `Ctrl::Failover` until `swap_wal_peer` clears the head so `B1`
            // does not see an early disconnect (review #1550 #6509).
            let (target, max_peer_acked) = {
                let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if g.closing {
                    return;
                }
                if !matches!(&g.ctrl, Ctrl::Attached { stream } if stream.peer() == &draining_peer)
                {
                    return;
                }
                g.ctrl = Ctrl::Failover {
                    old: draining_peer.clone(),
                    old_stream: Some(Arc::clone(&old)),
                    recovery_orphan_drain: None,
                };
                (g.last_submitted.max(g.max_peer_acked), g.max_peer_acked)
            };
            bucket_cell::trace_peer_wal!(
                Some(self.cell),
                bucket_cell::spec_trace::PeerWalEventKind::DetectBackupFailed {
                    writer_epoch: self.writer_epoch,
                    old_peer: (&draining_peer).into(),
                    max_peer_acked,
                }
            );
            (self.urge_upload)(target);
            if !self.wait_cold_or_closing(target).await {
                return;
            }
            let cleared =
                self.clear_on_head(self.head.swap_wal_peer(Some(draining_peer), None)).await;
            if let Some(Err(why)) = &cleared {
                self.leave_if_taken(why);
            }
            if let Some(Ok(swapped)) = cleared {
                {
                    let mut g =
                        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if matches!(g.ctrl, Ctrl::Failover { .. }) {
                        g.ctrl = Ctrl::Detached;
                    }
                }
                if swapped {
                    bucket_cell::trace_peer_wal!(
                        Some(self.cell),
                        bucket_cell::spec_trace::PeerWalEventKind::FinishFailover {
                            writer_epoch: self.writer_epoch,
                            old_peer: old.peer().into(),
                            cold: self.cold.current(),
                            head_peer: self.head.current_wal_peer().as_ref().map(Into::into),
                        }
                    );
                }
                old.close(true).await;
            }
            return;
        };

        let new_peer = new_stream.peer().clone();
        if bucket_cell::buggify!(0.25) {
            bucket_cell::buggify::hold(std::time::Duration::from_millis(500)).await;
        }
        // Enter `Handoff` and compute `watermark` / initial `need_cold` in the SAME lock section
        // so every commit that snapshotted `Ctrl::Attached { old }` during `open_stream` has
        // `seq < watermark` and is guaranteed uploaded to S3 (`need_cold >= watermark - 1`) before
        // CAS swaps `B1 -> B2`, while commits `>= watermark` on segments `new_stream` holds from
        // their 4 KiB header dual-ack on both `old` and `new_stream` (review #1550 #6507, review
        // #1552 #6510).
        let entered = {
            let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if g.closing
                || !matches!(&g.ctrl, Ctrl::Attached { stream } if stream.peer() == &draining_peer)
            {
                None
            } else {
                let watermark = g.last_submitted.max(g.max_peer_acked).saturating_add(1);
                let need_cold = watermark.saturating_sub(1);
                new_stream.trim(g.segments_in_bucket);
                g.ctrl = Ctrl::Handoff {
                    old: Arc::clone(&old),
                    new_stream: Arc::clone(&new_stream),
                    watermark,
                    need_cold,
                    cas_issued: false,
                };
                bucket_cell::trace_peer_wal!(
                    Some(self.cell),
                    bucket_cell::spec_trace::PeerWalEventKind::StartHandoff {
                        writer_epoch: self.writer_epoch,
                        old_peer: (&draining_peer).into(),
                        new_peer: (&new_peer).into(),
                        watermark,
                        need_cold,
                    }
                );
                Some((watermark, need_cold))
            }
        };
        let Some((_watermark, _need_cold)) = entered else {
            self.give_up(&new_stream).await;
            return;
        };

        // Rule `handoff_waits_cold_watermark`: urge background S3 upload of `<= need_cold` while
        // commits keep flying at peer-RTT speed! Loop because mid-segment continuations routed to
        // `old` only (review #1552 #6510) may advance `need_cold` before `cas_issued` becomes true.
        // Check `self.cold.current() >= *need_cold`, set `*cas_issued = true` and admit the CAS
        // atomically under `self.state`, and make it with nothing waited for between: a hand-off is
        // given up before that, or not at all (rule `abort_only_before_cas`).
        let admitted = loop {
            enum WaitStep<'a> {
                Ready(HeadWrite<'a>),
                Wait(u64),
                Closing,
                Aborted,
            }
            let step = {
                let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let g = &mut *g;
                if g.closing {
                    WaitStep::Closing
                } else {
                    match &mut g.ctrl {
                        Ctrl::Handoff { need_cold, cas_issued, .. } => {
                            let cold = self.cold.current();
                            let lag = need_cold.saturating_sub(cold);
                            record_handoff_wait_check(lag);
                            bucket_cell::buggify::probe_max("peer_wal.handoff_cold_lag", lag);
                            bucket_cell::buggify::sometimes("peer_wal.handoff_under_lag", lag > 0);
                            if cold >= *need_cold {
                                *cas_issued = true;
                                bucket_cell::trace_peer_wal!(
                                    Some(self.cell),
                                    bucket_cell::spec_trace::PeerWalEventKind::IssueHandoffCas {
                                        writer_epoch: self.writer_epoch,
                                        old_peer: (&draining_peer).into(),
                                        new_peer: (&new_peer).into(),
                                        cold,
                                        need_cold: *need_cold,
                                    }
                                );
                                WaitStep::Ready(self.count_head_write(g))
                            } else {
                                WaitStep::Wait(*need_cold)
                            }
                        }
                        _ => WaitStep::Aborted,
                    }
                }
            };
            match step {
                WaitStep::Ready(admitted) => break admitted,
                WaitStep::Closing => return,
                WaitStep::Aborted => {
                    self.give_up(&new_stream).await;
                    return;
                }
                WaitStep::Wait(wait_target) => {
                    (self.urge_upload)(wait_target);
                    if !self.wait_cold_or_closing(wait_target).await {
                        return;
                    }
                }
            }
        };

        // Swap `<C>head.wal_peer: old -> new_peer` while dual-acking continues (`zero pause`).
        let swap = self.head.swap_wal_peer(Some(draining_peer.clone()), Some(new_peer));
        let named = async {
            let swapped = swap.await?;
            Ok(if swapped { Named::Written } else { Named::Other })
        };
        let swapped = self.name_on_head(admitted, &new_stream, named).await;
        match swapped {
            Ok(true) => {
                {
                    let mut g =
                        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.ctrl = Ctrl::Attached { stream: Arc::clone(&new_stream) };
                    bucket_cell::trace_peer_wal!(
                        Some(self.cell),
                        bucket_cell::spec_trace::PeerWalEventKind::LandHandoffCas {
                            writer_epoch: self.writer_epoch,
                            old_peer: (&draining_peer).into(),
                            new_peer: new_stream.peer().into(),
                        }
                    );
                }
                self.state_changed.notify_waiters();
                if bucket_cell::buggify!(0.25) {
                    bucket_cell::buggify::hold(std::time::Duration::from_millis(500)).await;
                }
                // Rule `drop_after_cas`: only drop `old` AFTER the CAS succeeded!
                old.close(true).await;
                self.spawn_drain_watcher(&new_stream);
            }
            // `new_stream` is let go of. Transition out of `Handoff` into `Failover`, so that commits
            // don't stay stuck dual-acking while `old` stays open until S3 catches up and the head
            // no longer names it (review #1540 #6490, review #1550 #6509).
            Ok(false) => self.abort_handoff_to_failover(draining_peer, old),
            Err(err) => {
                log::warn!("peer WAL: handoff swap_wal_peer failed: {err}");
                self.leave_if_taken(&err);
                self.abort_handoff_to_failover(draining_peer, old);
            }
        }
    }

    fn abort_handoff_to_failover(
        self: &Arc<Self>,
        draining_peer: WalPeer,
        old_stream: Arc<TrackedStream>,
    ) {
        let should_spawn = {
            let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if g.closing {
                false
            } else if matches!(g.ctrl, Ctrl::Handoff { .. }) {
                g.ctrl = Ctrl::Failover {
                    old: draining_peer.clone(),
                    old_stream: Some(old_stream),
                    recovery_orphan_drain: None,
                };
                true
            } else {
                false
            }
        };
        if should_spawn {
            let this = Arc::clone(self);
            self.spawn_bg(async move {
                this.run_failover(draining_peer, true, false).await;
            });
        }
    }

    /// Transitions to `Failover` after uncontrolled failure of `failed`, if commits still go to it,
    /// spawns background S3 drain + re-attach (`failover_waits_cold_ack`). Keeps `failed` open in
    /// `Failover` until `<C>head.wal_peer` is cleared so a draining `B1` does not observe an early
    /// disconnect and fence the live writer (review #1550 #6509).
    fn enter_failover(self: &Arc<Self>, failed: &Arc<TrackedStream>, urge_seq: u64) {
        let failed_peer = failed.peer().clone();
        let entered_max = {
            let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            match &g.ctrl {
                Ctrl::Attached { stream } if Arc::ptr_eq(stream, failed) => {
                    let old_stream = Some(Arc::clone(stream));
                    let max_peer_acked = g.max_peer_acked;
                    g.ctrl = Ctrl::Failover {
                        old: failed_peer.clone(),
                        old_stream,
                        recovery_orphan_drain: None,
                    };
                    bucket_cell::trace_peer_wal!(
                        Some(self.cell),
                        bucket_cell::spec_trace::PeerWalEventKind::DetectBackupFailed {
                            writer_epoch: self.writer_epoch,
                            old_peer: (&failed_peer).into(),
                            max_peer_acked,
                        }
                    );
                    Some(max_peer_acked)
                }
                _ => None,
            }
        };
        if urge_seq != 0 {
            (self.urge_upload)(urge_seq);
        }
        if entered_max.is_some() {
            // A record may wait for room on it.
            self.state_changed.notify_waiters();
            let this = Arc::clone(self);
            self.spawn_bg(async move {
                this.run_failover(failed_peer, true, false).await;
            });
        }
    }

    async fn run_failover(
        self: &Arc<Self>,
        failed_peer: WalPeer,
        exclude_peer: bool,
        orphan_drain: bool,
    ) {
        let _guard = self.transition_lock.lock().await;
        let target_cold = {
            let g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if g.closing {
                return;
            }
            g.max_peer_acked.max(g.last_submitted)
        };
        // Rule `failover_waits_cold_ack` / `upload_before_clear`: wait until S3 holds everything
        // ever ACKed on `failed_peer` (aborting early if `detach_and_close` takes over shutdown).
        let lag = target_cold.saturating_sub(self.cold.current());
        bucket_cell::buggify::probe("peer_wal.failover_entered");
        bucket_cell::buggify::probe_max("peer_wal.failover_cold_lag", lag);
        bucket_cell::buggify::sometimes("peer_wal.failover_under_lag", lag > 0);
        (self.urge_upload)(target_cold);
        if !self.wait_cold_or_closing(target_cold).await {
            return;
        }
        if bucket_cell::buggify!(0.25)
            && !self.hold_or_closing(std::time::Duration::from_millis(500)).await
        {
            return;
        }

        let swapped = match self
            .clear_on_head(self.head.swap_wal_peer(Some(failed_peer.clone()), None))
            .await
        {
            Some(Ok(swapped)) => swapped,
            Some(Err(why)) => return self.leave_if_taken(&why),
            // Closing, which clears the head itself.
            None => return,
        };
        let old_stream = {
            let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let s = match &mut g.ctrl {
                Ctrl::Failover { old_stream, .. } => {
                    let s = old_stream.take();
                    g.ctrl = Ctrl::Detached;
                    s
                }
                _ => None,
            };
            if swapped {
                if exclude_peer {
                    bucket_cell::trace_peer_wal!(
                        Some(self.cell),
                        bucket_cell::spec_trace::PeerWalEventKind::FinishFailover {
                            writer_epoch: self.writer_epoch,
                            old_peer: (&failed_peer).into(),
                            cold: self.cold.current(),
                            head_peer: self.head.current_wal_peer().as_ref().map(Into::into),
                        }
                    );
                } else {
                    bucket_cell::trace_peer_wal!(
                        Some(self.cell),
                        bucket_cell::spec_trace::PeerWalEventKind::FinishRecovery {
                            writer_epoch: self.writer_epoch,
                            old_peer: (&failed_peer).into(),
                            orphan_drain,
                            cold: self.cold.current(),
                            head_peer: self.head.current_wal_peer().as_ref().map(Into::into),
                        }
                    );
                }
            }
            s
        };
        // Drop on `failed_peer` AFTER CAS clears it (`drop_after_cas`): on the stream, if this
        // writer has one, and never by its epoch, as that drop may come late, once another stream
        // of the epoch is open and has answered commits. A peer the stream can't tell drops the
        // replica itself, whose stream ended and which the head doesn't name.
        match old_stream {
            Some(stream) => stream.close(true).await,
            None => {
                // An earlier epoch's, which no stream opens again. Best-effort: the peer may be
                // down.
                let _ = self.client.drop_replica(self.cell, &failed_peer).await;
            }
        }
        // When recovering a predecessor's peer on open (`!reattach`), stay `Detached` until the
        // next commit instead of eagerly bumping `<C>head` on an idle or drain-only open; after
        // a live backup crash/handoff failure (`reattach`), eagerly attach a healthy replacement
        // peer excluding `failed_peer`.
        if exclude_peer && !self.is_closing() {
            let exclude = vec![failed_peer.addr];
            if let Err(err) = self.attach_locked(&exclude).await {
                log::warn!("peer WAL: re-attach after failover failed: {err}");
            }
        }
    }

    /// Clean writer shutdown (`Detach`): waits for S3 `cold >= committed` (`detach_waits_cold_ack`),
    /// clears `<C>head.wal_peer = None`, and drops the backup peer (`drop_after_cas`).
    pub async fn detach_and_close(self: &Arc<Self>, committed: u64) -> Result<(), Failure> {
        self.detach_and_close_with(committed, false).await
    }

    /// [`Self::detach_and_close`], optionally clearing `Record::open_host = None` in the same
    /// `<C>head` CAS when no close checkpoint follows (0 extra PUTs on clean close).
    pub async fn detach_and_close_with(
        self: &Arc<Self>,
        committed: u64,
        clear_open_host: bool,
    ) -> Result<(), Failure> {
        let target = {
            let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            g.closing = true;
            committed.max(g.max_peer_acked)
        };
        self.state_changed.notify_waiters();
        // Wait for any in-flight failover/handoff `<C>head` CAS to finish cleanly under
        // `transition_lock` before aborting remaining idle watchers (review #2118 #8483).
        let _guard = self.transition_lock.lock().await;
        let bg_handles = {
            let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut g.bg_tasks)
        };
        for handle in bg_handles {
            handle.abort();
        }
        if self.cold.current() < target {
            (self.urge_upload)(target);
            self.cold.wait_for(target).await?;
        }
        // Traced from what is held now, not as the close began: a hand-off or failover may have
        // ended since.
        let (streams, failover_old) = {
            let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if matches!(g.ctrl, Ctrl::Attached { .. } | Ctrl::Handoff { .. }) {
                bucket_cell::trace_peer_wal!(
                    Some(self.cell),
                    bucket_cell::spec_trace::PeerWalEventKind::StartDetach {
                        writer_epoch: self.writer_epoch,
                        committed: committed.max(g.last_submitted),
                        max_peer_acked: g.max_peer_acked,
                    }
                );
            }
            match std::mem::replace(&mut g.ctrl, Ctrl::Detached) {
                Ctrl::Attached { stream } => (vec![stream], None),
                Ctrl::Handoff { old, new_stream, .. } => (vec![old, new_stream], None),
                Ctrl::Failover { old, old_stream, recovery_orphan_drain } => {
                    (old_stream.into_iter().collect(), Some((old, recovery_orphan_drain)))
                }
                Ctrl::Detached => (Vec::new(), None),
            }
        };
        if bucket_cell::buggify!(0.25) {
            bucket_cell::buggify::hold(std::time::Duration::from_millis(500)).await;
        }
        // Its own close: admitted, closing or not.
        let admitted = {
            let mut g = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            self.count_head_write(&mut g)
        };
        let res = admitted
            .run(async {
                match clear_open_host {
                    true => self.head.detach_wal_and_clear_open_host().await,
                    false => self.head.set_wal_peer(None).await,
                }
            })
            .await;
        let res = self.cleared(res);
        if let Ok(swapped) = res {
            if swapped {
                if failover_old.is_none() && !streams.is_empty() {
                    bucket_cell::trace_peer_wal!(
                        Some(self.cell),
                        bucket_cell::spec_trace::PeerWalEventKind::FinishDetach {
                            writer_epoch: self.writer_epoch,
                            cold: self.cold.current(),
                            head_peer: self.head.current_wal_peer().as_ref().map(Into::into),
                        }
                    );
                } else if let Some((old, recovery_orphan_drain)) = &failover_old {
                    match recovery_orphan_drain {
                        Some(orphan_drain) => {
                            bucket_cell::trace_peer_wal!(
                                Some(self.cell),
                                bucket_cell::spec_trace::PeerWalEventKind::FinishRecovery {
                                    writer_epoch: self.writer_epoch,
                                    old_peer: old.into(),
                                    orphan_drain: *orphan_drain,
                                    cold: self.cold.current(),
                                    head_peer: self
                                        .head
                                        .current_wal_peer()
                                        .as_ref()
                                        .map(Into::into),
                                }
                            );
                        }
                        None => {
                            bucket_cell::trace_peer_wal!(
                                Some(self.cell),
                                bucket_cell::spec_trace::PeerWalEventKind::FinishFailover {
                                    writer_epoch: self.writer_epoch,
                                    old_peer: old.into(),
                                    cold: self.cold.current(),
                                    head_peer: self
                                        .head
                                        .current_wal_peer()
                                        .as_ref()
                                        .map(Into::into),
                                }
                            );
                        }
                    }
                }
            }
            for stream in streams {
                stream.close(true).await;
            }
            if let Some((old, _)) = failover_old {
                // Best-effort drop on recovered/failed peer after head clear (`drop_after_cas`).
                let _ = self.client.drop_replica(self.cell, &old).await;
            }
        }
        Ok(res.map(drop)?)
    }

    /// Waits for the bucket to have the commits up to `target`: false if the replicator closes
    /// first, or the bucket never will have them.
    async fn wait_cold_or_closing(&self, target: u64) -> bool {
        loop {
            let cold_notified = self.cold.changed.notified();
            let state_notified = self.state_changed.notified();
            tokio::pin!(cold_notified);
            tokio::pin!(state_notified);
            cold_notified.as_mut().enable();
            state_notified.as_mut().enable();
            if let Some(reached) = self.cold.reached(target) {
                return reached.is_ok();
            }
            if self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).closing {
                return false;
            }
            tokio::select! {
                biased;
                () = cold_notified => {}
                () = state_notified => {}
            }
        }
    }
}

fn record_handoff_wait_check(lag: u64) {
    bucket_cell::buggify::state_tag_str(
        bucket_cell::buggify::state_slot::PEER_WAL,
        if lag > 0 { "handoff_lag" } else { "handoff_ready" },
    );
    bucket_cell::buggify::probe("peer_wal.handoff_wait_check");
}

impl Drop for PeerWalReplicator {
    fn drop(&mut self) {
        for handle in
            std::mem::take(&mut self.state.get_mut().unwrap_or_else(|e| e.into_inner()).bg_tasks)
        {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer_wal::{ReplicaRecord, ReplicaRecords};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    struct MockHead {
        peer: Mutex<Option<WalPeer>>,
        swaps: Mutex<Vec<Option<WalPeer>>>,
        fail_next_swap: AtomicBool,
        /// The next swap finds that another took the cell.
        taken: AtomicBool,
        /// The next write that names a first peer lands at once, and is never answered.
        lose_next_set: AtomicBool,
        /// The next swap lands at once, and is answered only once this is sent.
        hold_next_swap: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    impl WalPeerHead for MockHead {
        fn current_wal_peer(&self) -> Option<WalPeer> {
            self.peer.lock().unwrap().clone()
        }
        fn set_wal_peer(
            &self,
            next: Option<WalPeer>,
        ) -> BoxFuture<'static, Result<bool, bucket_cell::Error>> {
            let mut p = self.peer.lock().unwrap();
            let changed = *p != next;
            *p = next.clone();
            self.swaps.lock().unwrap().push(next);
            if self.lose_next_set.swap(false, Ordering::AcqRel) {
                return Box::pin(std::future::pending());
            }
            Box::pin(async move { Ok(changed) })
        }
        fn swap_wal_peer(
            &self,
            expected: Option<WalPeer>,
            next: Option<WalPeer>,
        ) -> BoxFuture<'static, Result<bool, bucket_cell::Error>> {
            if self.taken.load(Ordering::Acquire) {
                return Box::pin(async { Err(bucket_cell::Error::Fenced) });
            }
            if self.fail_next_swap.swap(false, Ordering::AcqRel) {
                return Box::pin(async { Ok(false) });
            }
            let mut p = self.peer.lock().unwrap();
            if *p != expected {
                return Box::pin(async { Ok(false) });
            }
            *p = next.clone();
            self.swaps.lock().unwrap().push(next);
            let held = self.hold_next_swap.lock().unwrap().take();
            Box::pin(async move {
                if let Some(held) = held {
                    held.await.unwrap();
                }
                Ok(true)
            })
        }
    }

    struct MockStream {
        peer: WalPeer,
        appended: Mutex<Vec<u64>>,
        dropped: AtomicBool,
        /// By its epoch, not on the stream.
        dropped_by_epoch: AtomicBool,
        fail_next: AtomicBool,
        /// What is appended is never answered.
        hangs: AtomicBool,
        trims: Mutex<Vec<u64>>,
        /// Its queue takes no trim.
        no_trims: AtomicBool,
        /// None once the peer answers nothing more.
        drain_tx: Mutex<Option<crate::peer_wal::DrainSender>>,
        drain_rx: crate::peer_wal::DrainReceiver,
    }

    impl PeerWalStream for MockStream {
        fn peer(&self) -> &WalPeer {
            &self.peer
        }
        fn append(
            &self,
            record: Arc<ReplicaRecord>,
        ) -> BoxFuture<'static, Result<(), PeerWalError>> {
            if self.fail_next.load(Ordering::Acquire) {
                return Box::pin(async { Err(PeerWalError::Unavailable("peer died".into())) });
            }
            self.appended.lock().unwrap().push(record.commit_seq);
            if self.hangs.load(Ordering::Acquire) {
                return Box::pin(std::future::pending());
            }
            Box::pin(async { Ok(()) })
        }
        fn trim(&self, through_segment: u64) -> bool {
            let takes = !self.no_trims.load(Ordering::Acquire);
            if takes {
                self.trims.lock().unwrap().push(through_segment);
            }
            takes
        }
        fn drain_requested(&self) -> BoxFuture<'static, bool> {
            let rx = self.drain_rx.clone();
            Box::pin(async move { rx.wait_draining().await })
        }
        fn close(&self, drop_replica: bool) -> BoxFuture<'static, ()> {
            if drop_replica {
                self.dropped.store(true, Ordering::Release);
            }
            Box::pin(async {})
        }
    }

    struct MockClient {
        peers: Vec<String>,
        streams: Mutex<HashMap<String, Arc<MockStream>>>,
        /// Done as the next stream opens.
        on_open: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        recovery_limit: u64,
    }

    impl PeerWalClient for MockClient {
        fn recovery_limit(&self) -> u64 {
            self.recovery_limit
        }
        fn pick_peer(&self, exclude: &[String]) -> Option<String> {
            self.peers.iter().find(|p| !exclude.contains(p)).cloned()
        }
        fn check_peer(
            &self,
            _cell: CellId,
            _peer: &WalPeer,
        ) -> BoxFuture<'static, Result<bool, PeerWalError>> {
            Box::pin(async { Ok(true) })
        }
        fn fence_and_read(
            &self,
            _cell: CellId,
            _new_epoch: u64,
            _peer: &WalPeer,
        ) -> BoxFuture<'static, Result<ReplicaRecords, PeerWalError>> {
            Box::pin(async { Ok(futures::StreamExt::boxed(futures::stream::empty())) })
        }
        fn open_stream(
            &self,
            _cell: CellId,
            writer_epoch: u64,
            _base_commit: u64,
            addr: &str,
        ) -> BoxFuture<'static, Result<Arc<dyn PeerWalStream>, PeerWalError>> {
            if let Some(on_open) = self.on_open.lock().unwrap().take() {
                on_open();
            }
            let (drain_tx, drain_rx) = crate::peer_wal::drain_channel();
            let stream = Arc::new(MockStream {
                peer: WalPeer {
                    epoch: writer_epoch,
                    // The same each time a stream opens, as that of a peer that runs on.
                    incarnation: bucket_cell::layout::WalId::Boot(
                        addr.bytes().fold(1, |id: u64, byte| id * 31 + u64::from(byte)) | 1,
                    ),
                    addr: addr.to_owned(),
                },
                appended: Mutex::new(Vec::new()),
                dropped: AtomicBool::new(false),
                dropped_by_epoch: AtomicBool::new(false),
                fail_next: AtomicBool::new(false),
                hangs: AtomicBool::new(false),
                trims: Mutex::new(Vec::new()),
                no_trims: AtomicBool::new(false),
                drain_tx: Mutex::new(Some(drain_tx)),
                drain_rx,
            });
            self.streams.lock().unwrap().insert(addr.to_owned(), Arc::clone(&stream));
            Box::pin(async move { Ok(stream as Arc<dyn PeerWalStream>) })
        }
        fn drop_replica(
            &self,
            _cell: CellId,
            peer: &WalPeer,
        ) -> BoxFuture<'static, Result<(), PeerWalError>> {
            if let Some(s) = self.streams.lock().unwrap().get(&peer.addr) {
                s.dropped.store(true, Ordering::Release);
                s.dropped_by_epoch.store(true, Ordering::Release);
            }
            Box::pin(async { Ok(()) })
        }
    }

    fn rec_in_seg(seq: u64, segment: u64, has_header: bool) -> Placed {
        let record = Arc::new(ReplicaRecord {
            commit_seq: seq,
            segment,
            log_header: if has_header { vec![0x42; 16] } else { Vec::new() },
            framed_record: vec![0xaa; 32],
            own_extents: Vec::new(),
            completes_commit: true,
        });
        Placed { record, place: seq, after: seq - 1 }
    }

    fn rec(seq: u64) -> Placed {
        rec_in_seg(seq, seq, true)
    }

    #[test]
    fn zero_pause_handoff_tees_commits_and_drops_old_peer_after_cas() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let head = Arc::new(MockHead::default());
            let client = Arc::new(MockClient {
                peers: vec!["peer1:9100".into(), "peer2:9100".into()],
                streams: Mutex::new(HashMap::new()),
                on_open: Mutex::default(),
                recovery_limit: crate::peer_wal::MAX_RECOVERY_BYTES,
            });
            let urged = Arc::new(Mutex::new(Vec::new()));
            let urge_clone = Arc::clone(&urged);
            let rep = PeerWalReplicator::new(
                CellId { tenant: 1, id: 7 },
                1,
                0,
                client.clone(),
                head.clone(),
                Arc::new(move |c| urge_clone.lock().unwrap().push(c)),
            );

            // Steady state: commit 1 replicates to peer1 with zero S3 upload!
            rep.replicate(rec(1)).await.unwrap();
            assert_eq!(head.current_wal_peer().unwrap().addr, "peer1:9100");
            let s1 = client.streams.lock().unwrap().get("peer1:9100").unwrap().clone();
            assert_eq!(*s1.appended.lock().unwrap(), vec![1]);

            // Trigger controlled shutdown drain on peer1!
            s1.drain_tx.lock().unwrap().as_ref().unwrap().trigger();
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;

            // Commit 2 arrives BEFORE S3 uploads commit 1: must complete immediately (zero pause!)
            // by teeing to BOTH peer1 and peer2!
            rep.replicate(rec(2)).await.unwrap();
            let s2 = client.streams.lock().unwrap().get("peer2:9100").unwrap().clone();
            assert_eq!(*s1.appended.lock().unwrap(), vec![1, 2]);
            assert_eq!(*s2.appended.lock().unwrap(), vec![2]);
            // Head STILL points to peer1 because cold < 1!
            assert_eq!(head.current_wal_peer().unwrap().addr, "peer1:9100");
            assert!(!s1.dropped.load(Ordering::Acquire));

            // Background S3 upload acknowledges commit 1 -> handoff CAS lands -> peer1 dropped!
            rep.note_cold_ack(1, Some(0));
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert_eq!(head.current_wal_peer().unwrap().addr, "peer2:9100");
            assert!(s1.dropped.load(Ordering::Acquire));

            // Commit 3 goes solely to peer2!
            rep.replicate(rec(3)).await.unwrap();
            assert_eq!(*s2.appended.lock().unwrap(), vec![2, 3]);
        });
    }

    #[test]
    fn no_replacement_drain_routes_new_commits_to_cold_before_dropping_b1() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let head = Arc::new(MockHead::default());
            let client = Arc::new(MockClient {
                peers: vec!["peer1:9100".into()],
                streams: Mutex::new(HashMap::new()),
                on_open: Mutex::default(),
                recovery_limit: crate::peer_wal::MAX_RECOVERY_BYTES,
            });
            let rep = PeerWalReplicator::new(
                CellId { tenant: 1, id: 8 },
                1,
                0,
                client.clone(),
                head.clone(),
                Arc::new(|_| {}),
            );
            rep.replicate(rec(1)).await.unwrap();
            let s1 = client.streams.lock().unwrap().get("peer1:9100").unwrap().clone();

            // Trigger drain with no replacement peer (review #1540 #6486).
            s1.drain_tx.lock().unwrap().as_ref().unwrap().trigger();
            for _ in 0..5 {
                tokio::task::yield_now().await;
            }

            // A new commit 2 arriving during drain must wait for cold upload and MUST NOT be
            // sent to or ACKed by draining peer1.
            let rep2 = Arc::clone(&rep);
            let commit2 = tokio::spawn(async move { rep2.replicate(rec(2)).await });
            for _ in 0..5 {
                tokio::task::yield_now().await;
            }
            assert!(!commit2.is_finished(), "commit 2 must wait for S3, not ack on draining B1");
            assert_eq!(*s1.appended.lock().unwrap(), vec![1]);

            // Cold catches up to 1 -> peer1 cleared and dropped, while commit 2 still waits for 2.
            rep.note_cold_ack(1, Some(0));
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert!(head.current_wal_peer().is_none());
            assert!(s1.dropped.load(Ordering::Acquire));
            assert!(!commit2.is_finished());

            rep.note_cold_ack(2, Some(0));
            commit2.await.unwrap().unwrap();
        });
    }

    #[test]
    fn split_commit_advances_durable_through_only_on_final_fragment() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let recorder = bucket_cell::spec_trace::PeerWalRecorder::start();
            let cell = CellId { tenant: 1, id: 9 };
            let head = Arc::new(MockHead::default());
            let client = Arc::new(MockClient {
                peers: vec!["peer1:9100".into()],
                streams: Mutex::new(HashMap::new()),
                on_open: Mutex::default(),
                recovery_limit: crate::peer_wal::MAX_RECOVERY_BYTES,
            });
            let rep = PeerWalReplicator::new(cell, 1, 4, client, head, Arc::new(|_| {}));
            let part1 = Arc::new(ReplicaRecord {
                commit_seq: 5,
                segment: 0,
                log_header: vec![0x42; 16],
                framed_record: vec![0xaa; 32],
                own_extents: Vec::new(),
                completes_commit: false,
            });
            let part2 = Arc::new(ReplicaRecord {
                commit_seq: 5,
                segment: 1,
                log_header: vec![0x42; 16],
                framed_record: vec![0xbb; 32],
                own_extents: Vec::new(),
                completes_commit: true,
            });
            rep.replicate(Placed { record: part1, place: 1, after: 4 }).await.unwrap();
            assert_eq!(
                rep.durable_through(),
                4,
                "non-final fragment must not advance durable_through (review #1540 #6488)"
            );
            assert!(
                !recorder.snapshot().iter().any(|ev| {
                    ev.cell == Some(cell)
                        && matches!(
                            ev.kind,
                            bucket_cell::spec_trace::PeerWalEventKind::LocalCommit { seq: 5, .. }
                        )
                }),
                "non-final fragment must not emit LocalCommit"
            );
            rep.replicate(Placed { record: part2, place: 2, after: 5 }).await.unwrap();
            assert_eq!(rep.durable_through(), 5);
            let commits: Vec<_> = recorder
                .snapshot()
                .into_iter()
                .filter(|ev| {
                    ev.cell == Some(cell)
                        && matches!(
                            ev.kind,
                            bucket_cell::spec_trace::PeerWalEventKind::LocalCommit {
                                seq: 5,
                                mid_segment: false,
                                ..
                            }
                        )
                })
                .collect();
            assert_eq!(commits.len(), 1, "split commit must emit LocalCommit exactly once");
        });
    }

    /// Closes as a hand-off's swap is in flight (`swap_in_flight`), or as it still waits for S3.
    /// Either way the trace must show the detach that lets the writer drop its peers.
    fn closing_in_a_handoff_traces_its_detach(swap_in_flight: bool) {
        use bucket_cell::spec_trace::PeerWalEventKind as Kind;
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let recorder = bucket_cell::spec_trace::PeerWalRecorder::start();
            let cell = CellId { tenant: 1, id: 70 + u64::from(swap_in_flight) };
            let head = Arc::new(MockHead::default());
            let client = Arc::new(MockClient {
                peers: vec!["peer1:9100".into(), "peer2:9100".into()],
                streams: Mutex::new(HashMap::new()),
                on_open: Mutex::default(),
                recovery_limit: crate::peer_wal::MAX_RECOVERY_BYTES,
            });
            let rep =
                PeerWalReplicator::new(cell, 1, 0, client.clone(), head.clone(), Arc::new(|_| {}));
            rep.replicate(rec(1)).await.unwrap();
            let (answer, held) = tokio::sync::oneshot::channel();
            *head.hold_next_swap.lock().unwrap() = Some(held);
            let s1 = client.streams.lock().unwrap().get("peer1:9100").unwrap().clone();
            s1.drain_tx.lock().unwrap().as_ref().unwrap().trigger();
            let settle = || async {
                for _ in 0..10 {
                    tokio::task::yield_now().await;
                }
            };
            settle().await;
            if swap_in_flight {
                rep.note_cold_ack(1, Some(0));
                settle().await;
                assert_eq!(head.current_wal_peer().unwrap().addr, "peer2:9100");
            } else {
                head.hold_next_swap.lock().unwrap().take();
            }

            let closing = tokio::spawn({
                let rep = Arc::clone(&rep);
                async move { rep.detach_and_close(1).await }
            });
            settle().await;
            if swap_in_flight {
                answer.send(()).unwrap();
            } else {
                rep.note_cold_ack(1, Some(0));
            }
            closing.await.unwrap().unwrap();

            assert!(head.current_wal_peer().is_none());
            let detach: Vec<_> = recorder
                .snapshot()
                .into_iter()
                .filter(|ev| ev.cell == Some(cell))
                .filter_map(|ev| match ev.kind {
                    Kind::StartHandoff { .. } => Some("StartHandoff"),
                    Kind::LandHandoffCas { .. } => Some("LandHandoffCas"),
                    Kind::StartDetach { .. } => Some("StartDetach"),
                    Kind::FinishDetach { .. } => Some("FinishDetach"),
                    _ => None,
                })
                .collect();
            let expected: &[_] = if swap_in_flight {
                &["StartHandoff", "LandHandoffCas", "StartDetach", "FinishDetach"]
            } else {
                &["StartHandoff", "StartDetach", "FinishDetach"]
            };
            assert_eq!(detach, expected);
        });
    }

    #[test]
    fn closing_as_a_handoff_lands_traces_its_detach() {
        closing_in_a_handoff_traces_its_detach(true);
    }

    #[test]
    fn closing_as_a_handoff_waits_for_s3_traces_its_detach() {
        closing_in_a_handoff_traces_its_detach(false);
    }

    /// An attach whose caller gave up on it once its head write landed is tried again, and given up
    /// before it writes: the peer, which goes on from the replica the head names, isn't to drop it.
    #[tokio::test]
    async fn an_attach_given_up_leaves_what_one_before_it_may_have_named() {
        let head = Arc::new(MockHead::default());
        let client = Arc::new(MockClient {
            peers: vec!["peer1:9100".into()],
            streams: Mutex::new(HashMap::new()),
            on_open: Mutex::default(),
            recovery_limit: crate::peer_wal::MAX_RECOVERY_BYTES,
        });
        let cell = CellId { tenant: 1, id: 80 };
        let rep =
            PeerWalReplicator::new(cell, 1, 0, client.clone(), head.clone(), Arc::new(|_| {}));
        head.lose_next_set.store(true, Ordering::Release);
        let given_up = tokio::spawn({
            let rep = Arc::clone(&rep);
            async move { rep.ensure_attached().await }
        });
        settle().await;
        given_up.abort();
        assert!(given_up.await.unwrap_err().is_cancelled());
        assert_eq!(head.current_wal_peer().unwrap().addr, "peer1:9100");

        let closing = Arc::clone(&rep);
        *client.on_open.lock().unwrap() = Some(Box::new(move || closing.stop_background()));
        assert!(!rep.ensure_attached().await.unwrap());
        let again = client.streams.lock().unwrap().get("peer1:9100").unwrap().clone();
        assert!(!again.dropped.load(Ordering::Acquire), "the head names it");
    }

    /// An attach finds its peer on the head already, where one before it, never heard of, put it:
    /// nothing was written, so a write of another peer's, asked for before too, may land still, and
    /// that peer isn't to drop its replica. Once a write lands, it may.
    #[tokio::test]
    async fn a_peer_named_already_settles_no_earlier_write() {
        let head = Arc::new(MockHead::default());
        let client = Arc::new(MockClient {
            peers: vec!["peer1:9100".into()],
            streams: Mutex::new(HashMap::new()),
            on_open: Mutex::default(),
            recovery_limit: crate::peer_wal::MAX_RECOVERY_BYTES,
        });
        let cell = CellId { tenant: 1, id: 84 };
        let rep =
            PeerWalReplicator::new(cell, 1, 0, client.clone(), head.clone(), Arc::new(|_| {}));
        head.lose_next_set.store(true, Ordering::Release);
        let given_up = tokio::spawn({
            let rep = Arc::clone(&rep);
            async move { rep.ensure_attached().await }
        });
        settle().await;
        given_up.abort();
        let other = TrackedStream::new(client.open_stream(cell, 1, 0, "peer2:9100").await.unwrap());
        rep.lock_state().maybe_named.push(other.peer().clone());

        assert!(rep.ensure_attached().await.unwrap());
        rep.give_up(&other).await;
        let stream = client.streams.lock().unwrap().get("peer2:9100").unwrap().clone();
        assert!(!stream.dropped.load(Ordering::Acquire), "its write may land still");

        rep.detach_and_close(0).await.unwrap();
        rep.give_up(&other).await;
        assert!(stream.dropped.load(Ordering::Acquire), "no write before the last can land");
    }

    /// A writer that fails over hears that another took the cell, whose head names the peer still: a
    /// later commit doesn't have it attach that peer again, nor then drop what the taker reads.
    #[tokio::test]
    async fn a_writer_taken_from_attaches_no_peer() {
        let head = Arc::new(MockHead::default());
        let client = Arc::new(MockClient {
            peers: vec!["peer1:9100".into(), "peer2:9100".into()],
            streams: Mutex::new(HashMap::new()),
            on_open: Mutex::default(),
            recovery_limit: crate::peer_wal::MAX_RECOVERY_BYTES,
        });
        let cell = CellId { tenant: 1, id: 83 };
        let rep =
            PeerWalReplicator::new(cell, 1, 0, client.clone(), head.clone(), Arc::new(|_| {}));
        rep.replicate(rec(1)).await.unwrap();
        let stream = client.streams.lock().unwrap().get("peer1:9100").unwrap().clone();
        head.taken.store(true, Ordering::Release);
        // The peer answers nothing more.
        drop(stream.drain_tx.lock().unwrap().take());
        rep.note_cold_ack(1, Some(0));
        settle().await;

        let opened = Arc::new(AtomicBool::new(false));
        let opening = Arc::clone(&opened);
        *client.on_open.lock().unwrap() =
            Some(Box::new(move || opening.store(true, Ordering::Release)));
        let commit = replicating(&rep, 2).await;
        assert!(!opened.load(Ordering::Acquire), "a writer taken from opens a stream");
        rep.uploads_ended(bucket_cell::Error::Fenced.into());
        commit.await.unwrap().unwrap_err();
        assert!(!stream.dropped.load(Ordering::Acquire), "the taker's head names it");
    }

    /// The uploader ends as a hand-off's head write is out: the peers, which sweep what the head
    /// doesn't name once their streams end, keep them unless another took the cell, as the write may
    /// land.
    #[tokio::test]
    async fn an_uploader_that_ends_leaves_a_handoffs_peers_only_once_taken_from() {
        for taken in [false, true] {
            let head = Arc::new(MockHead::default());
            let client = Arc::new(MockClient {
                peers: vec!["peer1:9100".into(), "peer2:9100".into()],
                streams: Mutex::new(HashMap::new()),
                on_open: Mutex::default(),
                recovery_limit: crate::peer_wal::MAX_RECOVERY_BYTES,
            });
            let cell = CellId { tenant: 1, id: 81 + u64::from(taken) };
            let rep =
                PeerWalReplicator::new(cell, 1, 0, client.clone(), head.clone(), Arc::new(|_| {}));
            rep.replicate(rec(1)).await.unwrap();
            let (_answer, held) = tokio::sync::oneshot::channel();
            *head.hold_next_swap.lock().unwrap() = Some(held);
            let stream = |peer| client.streams.lock().unwrap().get(peer).unwrap().clone();
            stream("peer1:9100").drain_tx.lock().unwrap().as_ref().unwrap().trigger();
            settle().await;
            rep.note_cold_ack(1, Some(0));
            settle().await;
            assert_eq!(head.current_wal_peer().unwrap().addr, "peer2:9100", "the write is out");

            rep.uploads_ended(match taken {
                true => bucket_cell::Error::Fenced.into(),
                false => Failure::msg("its disk failed"),
            });
            settle().await;
            for peer in ["peer1:9100", "peer2:9100"] {
                // The client's own, and this one: the writer's would be a third.
                let ended = Arc::strong_count(&stream(peer)) == 2;
                assert_eq!(ended, taken, "{peer}, taken from: {taken}");
                assert!(!stream(peer).dropped.load(Ordering::Acquire), "{peer}");
            }
        }
    }

    #[test]
    fn failed_handoff_swap_recovers_via_failover_and_drops_b1() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let head = Arc::new(MockHead::default());
            let client = Arc::new(MockClient {
                peers: vec!["peer1:9100".into(), "peer2:9100".into()],
                streams: Mutex::new(HashMap::new()),
                on_open: Mutex::default(),
                recovery_limit: crate::peer_wal::MAX_RECOVERY_BYTES,
            });
            let rep = PeerWalReplicator::new(
                CellId { tenant: 1, id: 10 },
                1,
                0,
                client.clone(),
                head.clone(),
                Arc::new(|_| {}),
            );
            rep.replicate(rec(1)).await.unwrap();
            let s1 = client.streams.lock().unwrap().get("peer1:9100").unwrap().clone();

            // Inject swap_wal_peer returning Ok(false) during handoff (review #1540 #6490).
            head.fail_next_swap.store(true, Ordering::Release);
            s1.drain_tx.lock().unwrap().as_ref().unwrap().trigger();
            for _ in 0..5 {
                tokio::task::yield_now().await;
            }
            // Cold catches up to watermark - 1 (1) -> handoff issues swap -> Ok(false) -> Failover!
            rep.note_cold_ack(1, Some(0));
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
            // Failover must clear/drop peer1 and re-attach peer2 instead of getting stuck in Handoff!
            assert!(s1.dropped.load(Ordering::Acquire), "B1 must be dropped after failed handoff");
            assert_eq!(head.current_wal_peer().unwrap().addr, "peer2:9100");
        });
    }

    #[test]
    fn handoff_watermark_covers_commits_acked_during_open_stream() {
        struct GatedOpenClient {
            inner: MockClient,
            gate_addr: String,
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        }
        impl PeerWalClient for GatedOpenClient {
            fn recovery_limit(&self) -> u64 {
                self.inner.recovery_limit()
            }
            fn pick_peer(&self, exclude: &[String]) -> Option<String> {
                self.inner.pick_peer(exclude)
            }
            fn check_peer(
                &self,
                cell: CellId,
                peer: &WalPeer,
            ) -> BoxFuture<'static, Result<bool, PeerWalError>> {
                self.inner.check_peer(cell, peer)
            }
            fn fence_and_read(
                &self,
                cell: CellId,
                new_epoch: u64,
                peer: &WalPeer,
            ) -> BoxFuture<'static, Result<ReplicaRecords, PeerWalError>> {
                self.inner.fence_and_read(cell, new_epoch, peer)
            }
            fn open_stream(
                &self,
                cell: CellId,
                writer_epoch: u64,
                base_commit: u64,
                addr: &str,
            ) -> BoxFuture<'static, Result<Arc<dyn PeerWalStream>, PeerWalError>> {
                let fut = self.inner.open_stream(cell, writer_epoch, base_commit, addr);
                if addr == self.gate_addr {
                    let entered = Arc::clone(&self.entered);
                    let release = Arc::clone(&self.release);
                    Box::pin(async move {
                        entered.notify_one();
                        release.notified().await;
                        fut.await
                    })
                } else {
                    fut
                }
            }
            fn drop_replica(
                &self,
                cell: CellId,
                peer: &WalPeer,
            ) -> BoxFuture<'static, Result<(), PeerWalError>> {
                self.inner.drop_replica(cell, peer)
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let head = Arc::new(MockHead::default());
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let client = Arc::new(GatedOpenClient {
                inner: MockClient {
                    peers: vec!["peer1:9100".into(), "peer2:9100".into()],
                    streams: Mutex::new(HashMap::new()),
                    on_open: Mutex::default(),
                    recovery_limit: crate::peer_wal::MAX_RECOVERY_BYTES,
                },
                gate_addr: "peer2:9100".into(),
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            });
            let rep = PeerWalReplicator::new(
                CellId { tenant: 1, id: 11 },
                1,
                0,
                client.clone(),
                head.clone(),
                Arc::new(|_| {}),
            );
            rep.replicate(rec(1)).await.unwrap();
            let s1 = client.inner.streams.lock().unwrap().get("peer1:9100").unwrap().clone();

            // Trigger drain on B1 and pause B2's `open_stream` in flight (review #1550 #6507).
            s1.drain_tx.lock().unwrap().as_ref().unwrap().trigger();
            entered.notified().await;

            // Commits 2 and 3 ACK on B1 alone while B2's `open_stream` is still in flight.
            rep.replicate(rec(2)).await.unwrap();
            rep.replicate(rec(3)).await.unwrap();
            assert_eq!(*s1.appended.lock().unwrap(), vec![1, 2, 3]);

            // Now let B2's `open_stream` finish. Watermark must be 4 (not 2!), so cold = 1 or 2
            // MUST NOT trigger CAS swap or drop B1!
            release.notify_one();
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            let s2 = client.inner.streams.lock().unwrap().get("peer2:9100").unwrap().clone();

            // Commit 4 dual-acks on both B1 and B2.
            rep.replicate(rec(4)).await.unwrap();
            assert_eq!(*s1.appended.lock().unwrap(), vec![1, 2, 3, 4]);
            assert_eq!(*s2.appended.lock().unwrap(), vec![4]);

            rep.note_cold_ack(2, Some(0));
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert_eq!(
                head.current_wal_peer().unwrap().addr,
                "peer1:9100",
                "CAS must not swap B1->B2 while commit 3 (acked only on B1) is not yet in S3"
            );
            assert!(!s1.dropped.load(Ordering::Acquire));

            // Once S3 acknowledges commit 3 (`watermark - 1`), CAS swaps cleanly to B2 and drops B1.
            rep.note_cold_ack(3, Some(0));
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert_eq!(head.current_wal_peer().unwrap().addr, "peer2:9100");
            assert!(s1.dropped.load(Ordering::Acquire));
        });
    }

    #[test]
    fn handoff_mid_segment_routes_to_old_and_extends_need_cold_before_swap() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let head = Arc::new(MockHead::default());
            let client = Arc::new(MockClient {
                peers: vec!["peer1:9100".into(), "peer2:9100".into()],
                streams: Mutex::new(HashMap::new()),
                on_open: Mutex::default(),
                recovery_limit: crate::peer_wal::MAX_RECOVERY_BYTES,
            });
            let rep = PeerWalReplicator::new(
                CellId { tenant: 1, id: 12 },
                1,
                0,
                client.clone(),
                head.clone(),
                Arc::new(|_| {}),
            );

            // Commit 1 opens segment 1 (with 4 KiB header) on B1.
            rep.replicate(rec_in_seg(1, 1, true)).await.unwrap();
            let s1 = client.streams.lock().unwrap().get("peer1:9100").unwrap().clone();

            // B1 triggers drain -> enters Handoff with B2 (initial watermark = 2, need_cold = 1).
            s1.drain_tx.lock().unwrap().as_ref().unwrap().trigger();
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            let s2 = client.streams.lock().unwrap().get("peer2:9100").unwrap().clone();

            // Commit 2 continues segment 1 (NO header!) during Handoff (review #1552 #6510):
            // - MUST ACK on B1 alone (zero pause),
            // - MUST NOT be sent to B2 (which lacks segment 1's header),
            // - MUST extend `need_cold` to 2 so `note_cold_ack(1)` does NOT swap to B2!
            rep.replicate(rec_in_seg(2, 1, false)).await.unwrap();
            assert_eq!(*s1.appended.lock().unwrap(), vec![1, 2]);
            assert!(s2.appended.lock().unwrap().is_empty());

            // Commit 3 opens segment 2 (with header) and commit 4 continues segment 2:
            // BOTH dual-ack on B1 and B2 because B2 received segment 2's header on commit 3!
            rep.replicate(rec_in_seg(3, 2, true)).await.unwrap();
            rep.replicate(rec_in_seg(4, 2, false)).await.unwrap();
            assert_eq!(*s1.appended.lock().unwrap(), vec![1, 2, 3, 4]);
            assert_eq!(*s2.appended.lock().unwrap(), vec![3, 4]);

            // S3 acknowledging commit 1 alone MUST NOT swap because commit 2 (mid-segment on B1
            // only) extended `need_cold` to 2.
            rep.note_cold_ack(1, Some(0));
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert_eq!(head.current_wal_peer().unwrap().addr, "peer1:9100");
            assert!(!s1.dropped.load(Ordering::Acquire));

            // Once S3 uploads segment 1 (cold >= 2), CAS swaps cleanly to B2 and drops B1.
            rep.note_cold_ack(2, Some(1));
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert_eq!(head.current_wal_peer().unwrap().addr, "peer2:9100");
            assert!(s1.dropped.load(Ordering::Acquire));

            // Commit 5 continues segment 2 on B2 directly (what it has of it survived promotion).
            rep.replicate(rec_in_seg(5, 2, false)).await.unwrap();
            assert_eq!(*s2.appended.lock().unwrap(), vec![3, 4, 5]);
        });
    }

    #[test]
    fn attached_peer_skips_headerless_mid_segment_and_waits_cold() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let head = Arc::new(MockHead::default());
            let client = Arc::new(MockClient {
                peers: vec!["peer1:9100".into()],
                streams: Mutex::new(HashMap::new()),
                on_open: Mutex::default(),
                recovery_limit: crate::peer_wal::MAX_RECOVERY_BYTES,
            });
            let rep = PeerWalReplicator::new(
                CellId { tenant: 1, id: 13 },
                1,
                0,
                client.clone(),
                head.clone(),
                Arc::new(|_| {}),
            );
            assert!(rep.ensure_attached().await.unwrap());
            let s1 = client.streams.lock().unwrap().get("peer1:9100").unwrap().clone();

            // A headerless mid-segment continuation for segment 1 (never seen from offset 4096 on
            // this stream) MUST NOT be sent to `s1` and MUST wait for S3 cold ack.
            let rep2 = Arc::clone(&rep);
            let pending =
                tokio::spawn(async move { rep2.replicate(rec_in_seg(2, 1, false)).await });
            for _ in 0..5 {
                tokio::task::yield_now().await;
            }
            assert!(!pending.is_finished());
            assert!(s1.appended.lock().unwrap().is_empty());

            rep.note_cold_ack(2, Some(1));
            pending.await.unwrap().unwrap();

            // Subsequent fresh segment 2 (with header) replicates to `s1` at peer speed.
            rep.replicate(rec_in_seg(3, 2, true)).await.unwrap();
            rep.replicate(rec_in_seg(4, 2, false)).await.unwrap();
            assert_eq!(*s1.appended.lock().unwrap(), vec![3, 4]);
        });
    }

    /// A replicator whose peer has room for two of [`rec`]'s records, attached to it, and what it
    /// urged uploaded.
    async fn with_room_for_two() -> (Arc<PeerWalReplicator>, Arc<MockStream>, Arc<Mutex<Vec<u64>>>)
    {
        let client = Arc::new(MockClient {
            peers: vec!["peer1:9100".into()],
            streams: Mutex::new(HashMap::new()),
            on_open: Mutex::default(),
            recovery_limit: 2 * rec(1).record.frame_bytes().unwrap(),
        });
        let urged = Arc::new(Mutex::new(Vec::new()));
        let urges = Arc::clone(&urged);
        let rep = PeerWalReplicator::new(
            CellId { tenant: 1, id: 14 },
            1,
            0,
            client.clone(),
            Arc::new(MockHead::default()),
            Arc::new(move |through| urges.lock().unwrap().push(through)),
        );
        assert!(rep.ensure_attached().await.unwrap());
        let stream = client.streams.lock().unwrap().get("peer1:9100").unwrap().clone();
        (rep, stream, urged)
    }

    /// Commit `seq` as it is replicated, given the time to be if it can be yet.
    async fn replicating(
        rep: &Arc<PeerWalReplicator>,
        seq: u64,
    ) -> tokio::task::JoinHandle<Result<(), Failure>> {
        let rep = Arc::clone(rep);
        let replicating = tokio::spawn(async move { rep.replicate(rec(seq)).await });
        settle().await;
        replicating
    }

    async fn settle() {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    /// Room on a peer is what the peer was told to drop, not what the bucket has: the trim must be
    /// on its way before the record is. The peer refuses nothing meanwhile, and stays attached.
    #[tokio::test]
    async fn a_record_without_room_is_sent_only_after_the_trim_that_makes_it() {
        let (rep, stream, urged) = with_room_for_two().await;
        rep.replicate(rec(1)).await.unwrap();
        rep.replicate(rec(2)).await.unwrap();
        assert!(urged.lock().unwrap().is_empty());
        let third = replicating(&rep, 3).await;
        assert!(!third.is_finished() && *stream.appended.lock().unwrap() == [1, 2]);
        assert_eq!(*urged.lock().unwrap(), [3], "the bucket has to be asked for the room");

        stream.no_trims.store(true, Ordering::Release);
        rep.note_cold_ack(1, Some(1));
        settle().await;
        assert!(!third.is_finished() && *stream.appended.lock().unwrap() == [1, 2]);
        // The trim is sent once it can be, by whatever looks for room next.
        stream.no_trims.store(false, Ordering::Release);
        rep.state_changed.notify_waiters();
        third.await.unwrap().unwrap();
        assert_eq!(*stream.trims.lock().unwrap(), [1]);
        assert_eq!(*stream.appended.lock().unwrap(), [1, 2, 3]);

        // The bucket has the record itself before there is room: it goes to no peer.
        let fourth = replicating(&rep, 4).await;
        assert!(!fourth.is_finished());
        rep.note_cold_ack(4, None);
        fourth.await.unwrap().unwrap();
        assert_eq!(rep.durable_through(), 4);
        assert_eq!(*stream.appended.lock().unwrap(), [1, 2, 3]);
        assert!(!stream.dropped.load(Ordering::Acquire), "the peer was given up on");
    }

    /// A record whose answer nobody waits for any more may reach the peer after the trim of its
    /// own segment, and be held until the next.
    #[tokio::test]
    async fn a_trim_makes_no_room_of_a_record_still_being_sent() {
        let (rep, stream, _) = with_room_for_two().await;
        stream.hangs.store(true, Ordering::Release);
        let first = replicating(&rep, 1).await;
        rep.note_cold_ack(1, Some(1));
        first.await.unwrap().unwrap();
        stream.hangs.store(false, Ordering::Release);
        rep.replicate(rec(2)).await.unwrap();
        let third = replicating(&rep, 3).await;
        assert!(!third.is_finished(), "the peer may hold commits 1 and 2");
        rep.note_cold_ack(2, Some(2));
        third.await.unwrap().unwrap();
        assert_eq!(*stream.appended.lock().unwrap(), [1, 2, 3]);
    }

    /// A peer an earlier stream of the writer's left records on holds them still, attached again.
    #[tokio::test]
    async fn a_peer_attached_is_told_what_the_bucket_has() {
        let client = Arc::new(MockClient {
            peers: vec!["peer1:9100".into()],
            streams: Mutex::new(HashMap::new()),
            on_open: Mutex::default(),
            recovery_limit: crate::peer_wal::MAX_RECOVERY_BYTES,
        });
        let head = Arc::new(MockHead::default());
        let id = CellId { tenant: 1, id: 15 };
        let rep = PeerWalReplicator::new(id, 1, 0, client.clone(), head, Arc::new(|_| {}));
        rep.note_cold_ack(5, Some(4));
        assert!(rep.ensure_attached().await.unwrap());
        let stream = client.streams.lock().unwrap().get("peer1:9100").unwrap().clone();
        assert_eq!(*stream.trims.lock().unwrap(), [4]);
    }

    /// A peer may refuse a record the bucket had first, which no commit then waits to hear of, and
    /// the writer be idle after: the head must not go on naming it, or it can't drain.
    #[tokio::test]
    async fn a_peer_that_answers_no_more_is_failed_over_with_no_commit_waiting() {
        let client = Arc::new(MockClient {
            peers: vec!["peer1:9100".into(), "peer2:9100".into()],
            streams: Mutex::new(HashMap::new()),
            on_open: Mutex::default(),
            recovery_limit: crate::peer_wal::MAX_RECOVERY_BYTES,
        });
        let head = Arc::new(MockHead::default());
        let id = CellId { tenant: 1, id: 16 };
        let rep = PeerWalReplicator::new(id, 1, 0, client.clone(), head.clone(), Arc::new(|_| {}));
        rep.replicate(rec(1)).await.unwrap();
        let stream = client.streams.lock().unwrap().get("peer1:9100").unwrap().clone();
        drop(stream.drain_tx.lock().unwrap().take());
        settle().await;
        let named = || head.current_wal_peer().map(|peer| peer.addr);
        assert_eq!(named().as_deref(), Some("peer1:9100"), "it alone has commit 1");
        assert!(!stream.dropped.load(Ordering::Acquire));
        rep.note_cold_ack(1, Some(1));
        settle().await;
        assert_eq!(named().as_deref(), Some("peer2:9100"));
        assert!(stream.dropped.load(Ordering::Acquire));
        let late = stream.dropped_by_epoch.load(Ordering::Acquire);
        assert!(!late, "a drop that may reach a later stream's replica");
    }
}
