// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: writers compact (doc-27, Writers compact; board 6214) and delete their own cell's
//! dead data inline (board 18874, `docs/design/writer-inline-cleanup.md`). At each checkpoint
//! round the uploader:
//!
//! 1. Snapshots its last counted state and in-memory candidates (`writer_counts`),
//!    lists `<C>refs/` once by delimiter (`bucket_cell::cleanup::list_refs`, `writer_lists_after`),
//!    recovers each kept origin once into [`Pins`] (both `named` and `touched`,
//!    `writer_keeps_recovery`), and deletes dead [`bucket_cell::layout::CellData`] objects when
//!    inline cleanup is enabled.
//! 2. Has the extents of its cell's sparse segments, under half live ([`LocalCell::sparse`]),
//!    relocated, and those of its small ones once it has many ([`LocalCell::coalescable_small`]),
//!    within a budget ([`Credit`]): no more bytes written than the cell uploaded of its own, and
//!    none while the cell's disk is under pressure.
//!
//! The cell copies nothing itself: an extent is all live to it, or freed, and only the block
//! device over it knows which of an extent's blocks are live. So it asks the block device to empty
//! the extents ([`Relocation`]), which writes their live blocks again, in extents of its own next
//! flush, and frees them; and the segment they were in goes as any whose extents are freed does. A
//! cell no block device takes requests of ([`LocalCell::relocations`]) relocates nothing.

use crate::extents::Sparse;
use crate::{Dir, Host, LocalCell};
use bucket_cell::cleanup::{self, OriginKeep};
use bucket_cell::fetch::{Budget, Limits, Priority, Slot};
use bucket_cell::layout::{CellId, Head};
use bucket_cell::{Bucket, Writer, recovery};
use extent_device::ExtentId;
use extent_frame::segment::Location;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

/// About how many bytes of extents one [`Relocation`] asks for: what the block device holds in
/// memory meanwhile, but for the nodes above them, and writes in one flush, which the guest's own
/// wait for.
const REQUEST: u64 = 8 << 20;

/// The most requests of a host's cells under way at once.
const AT_ONCE: usize = 8;

/// The budget of a host's relocations: of their own, not of its uploads, as one waits for its cell's
/// commits, which may wait for uploads.
pub(crate) fn budget() -> Arc<Budget> {
    Budget::new(Limits { requests: AT_ONCE, bytes: AT_ONCE as u64 * REQUEST })
}

/// A request of a cell's to the block device over it: that it empty `extents`, writing what is live
/// in them again, and free them.
pub struct Relocation {
    /// The extents, each with its bytes.
    pub extents: Vec<(ExtentId, u64)>,
    /// Room for them in the host's [`budget`], until they are relocated.
    _room: Slot,
    done: oneshot::Sender<anyhow::Result<u64>>,
}

impl Relocation {
    /// The block device emptied and freed them, writing as many bytes to, or failed at it, which
    /// says nothing of the round's others. Dropped unanswered, it takes no more now, and the round
    /// asks for no more.
    pub fn done(self, written: anyhow::Result<u64>) {
        // The round may have ended since: the uploader stopped, and counts nothing more.
        drop(self.done.send(written));
    }

    /// Whether no round waits for it any more.
    pub fn is_given_up(&self) -> bool {
        self.done.is_closed()
    }
}

/// The requests of a cell's relocation rounds, one at a time, to the block device over it
/// ([`LocalCell::relocations`]), for as long as this lives.
#[derive(Debug)]
pub struct Relocations(mpsc::Receiver<Relocation>);

impl Relocations {
    /// The next request, or none once another block device takes them, or the cell went.
    pub async fn next(&mut self) -> Option<Relocation> {
        self.0.recv().await
    }

    /// The next request, if there is one now.
    pub fn try_next(&mut self) -> Option<Relocation> {
        // Empty, or no more to come, which `next` tells apart.
        self.0.try_recv().ok()
    }
}

/// What a cell asks the block device over it through, if one takes its requests.
#[derive(Default)]
pub(crate) struct Relocator {
    requests: Mutex<Option<mpsc::Sender<Relocation>>>,
}

impl Relocator {
    /// The requests from now on, which no earlier [`Relocations`] gets any more.
    pub(crate) fn take_requests(&self) -> Relocations {
        let (requests, taken) = mpsc::channel(1);
        *self.requests.lock().unwrap() = Some(requests);
        Relocations(taken)
    }

    /// What to ask, if a block device takes requests.
    fn taker(&self) -> Option<mpsc::Sender<Relocation>> {
        self.requests.lock().unwrap().clone().filter(|requests| !requests.is_closed())
    }

    /// Has `extents`, which `room` is for, relocated: the bytes written to, or none if the block
    /// device takes no more.
    async fn relocate(
        &self,
        extents: Vec<(ExtentId, u64)>,
        room: Slot,
    ) -> Option<anyhow::Result<u64>> {
        let (done, answered) = oneshot::channel();
        // Its taker gone, the block device is: nothing is relocated, as with none.
        self.taker()?.send(Relocation { extents, _room: room, done }).await.ok()?;
        // As above, or it takes no more for now ([`Relocation::done`]).
        answered.await.ok()
    }
}

/// What asks for relocation as a cell does, and is none: for a test of what takes the requests.
#[cfg(feature = "testing")]
#[derive(Default)]
pub struct Asking(Relocator);

#[cfg(feature = "testing")]
impl Asking {
    /// As [`LocalCell::relocations`].
    pub fn relocations(&self) -> Relocations {
        self.0.take_requests()
    }

    /// Has `extents` relocated, as a round does: the bytes written to, or none if its taker takes no
    /// more.
    pub async fn relocate(&self, extents: Vec<(ExtentId, u64)>) -> Option<anyhow::Result<u64>> {
        let bytes = extents.iter().map(|(_, len)| len).sum();
        let room = budget().hold(Priority::Demand, bytes).await;
        self.0.relocate(extents, room).await
    }
}

/// Which background checkpoint-round work to execute in [`round`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct RoundMode {
    /// The most bytes to write relocating, about: none to relocate nothing.
    pub allowance: u64,
    /// Delete dead own-cell [`bucket_cell::layout::CellData`] objects inline (board 18874).
    pub inline_cleanup: bool,
    /// This round is also clearing predecessor-epoch leftovers from `states::freeze` (step 4).
    pub take_leftovers: bool,
}

/// What a cell's rounds may write: the bytes it uploaded of its own, less those its rounds wrote.
/// What a round wrote, uploaded in the segments after, counts as none of its own.
#[derive(Debug, Default)]
pub(crate) struct Credit {
    credit: u64,
    /// Bytes written relocating not yet counted off the uploads that carry them.
    owed: u64,
}

impl Credit {
    /// A segment of `len` bytes of data is uploaded.
    pub(crate) fn uploaded(&mut self, len: u64) {
        let relocated = self.owed.min(len);
        self.owed -= relocated;
        self.credit = self.credit.saturating_add(len - relocated);
    }

    /// What a round starting now may write.
    pub(crate) fn allowance(&self) -> u64 {
        self.credit
    }

    /// A round wrote `written` bytes.
    pub(crate) fn spent(&mut self, written: u64) {
        self.credit = self.credit.saturating_sub(written);
        self.owed = self.owed.saturating_add(written);
    }
}

/// Result of resolving kept origins through [`Pins`].
struct PinsLoaded {
    keeps: BTreeMap<u64, Arc<OriginKeep>>,
    /// Origins that failed recovery or were out of range. Relocation tolerates them (best effort);
    /// inline cleanup aborts all deletes for the round when non-empty.
    failed: Vec<(u64, String)>,
}

/// The own-cell keys (`named` and `touched`) the states a cell keeps read, by the segment each is
/// at, cached along with the writer's checkpoint segment when cached: an origin's logical state
/// (`named`) never changes, but its recovery path (`touched`) can change if a new checkpoint at or
/// below `at` appears later (review 1430 #6254).
#[derive(Default)]
pub(crate) struct Pins {
    at: Mutex<HashMap<u64, (Option<u64>, Arc<OriginKeep>)>>,
}

impl Pins {
    /// Loads the own-cell `named` and `touched` sets for every origin in `ats`, reading each
    /// uncached origin once (and refreshing if a newer checkpoint at or below `at` appeared since
    /// caching) and evicting origins no longer in `ats`.
    async fn of<B: Bucket>(
        &self,
        bucket: &B,
        writer: &Writer<B>,
        counted_head: Option<&Head>,
        ats: &BTreeSet<u64>,
    ) -> PinsLoaded {
        let cell = writer.cell();
        let current_cp = counted_head.and_then(|h| h.checkpoint.map(|(cp, _)| cp));
        self.at.lock().unwrap().retain(|at, _| ats.contains(at));
        let mut keeps = BTreeMap::new();
        let mut failed = Vec::new();
        for &at in ats {
            if let Some(head) = counted_head
                && at >= head.end
            {
                let msg = format!("origin {at:x} is at or past counted end {:x}", head.end);
                log::warn!("cladefs: cell {cell}'s state at {at:x}, kept: {msg}");
                failed.push((at, msg));
                continue;
            }
            let known = self.at.lock().unwrap().get(&at).and_then(|(cached_cp, keep)| {
                // Re-recover if the writer wrote a newer checkpoint after a fallback recovery
                // cached while `checkpoint < at`, since a checkpoint at or below `at` may now
                // exist and be required by forks/collectors (review 1430 #6254).
                let stale = *cached_cp != current_cp && cached_cp.is_none_or(|old| old < at);
                (!stale).then(|| keep.clone())
            });
            let keep = match known {
                Some(keep) => keep,
                None => {
                    let recovered = match counted_head {
                        Some(head) => cleanup::recover_origin(bucket, writer, head, at).await,
                        None => recovery::recover_version(bucket, cell, at, writer.keys())
                            .await
                            .map(|read| origin_keep_from_recovered(cell, &read)),
                    };
                    match recovered {
                        Ok(keep) => {
                            let keep = Arc::new(keep);
                            self.at.lock().unwrap().insert(at, (current_cp, keep.clone()));
                            keep
                        }
                        Err(error) => {
                            log::warn!("cladefs: cell {cell}'s state at {at:x}, kept: {error}");
                            failed.push((at, error.to_string()));
                            continue;
                        }
                    }
                }
            };
            keeps.insert(at, keep);
        }
        PinsLoaded { keeps, failed }
    }
}

/// Converts a [`bucket_cell::Recovered`] into [`OriginKeep`] for relocation pins.
fn origin_keep_from_recovered(cell: CellId, read: &bucket_cell::Recovered) -> OriginKeep {
    let own = |key: &str| bucket_cell::layout::cell_of(key) == Some(cell);
    let named = read
        .state
        .extents
        .values()
        .map(|at| at.key.as_ref())
        .filter(|key| own(key))
        .map(str::to_owned)
        .collect();
    let touched = read.touched.iter().filter(|key| own(key)).cloned().collect();
    OriginKeep { named, touched }
}

/// One checkpoint round over `cell`, `writer`'s, in `bucket`: inline cleanup and relocation, as
/// `mode` says, which share a single delimiter listing of `<C>refs/` and a single pass of origin
/// recoveries. Returns the bytes written relocating. A failure ends the round, failing nothing but
/// it (relocation and inline cleanup are optional and never fail commits).
pub(crate) async fn round<D: Dir, B: Bucket>(
    cell: &LocalCell<D>,
    writer: &Writer<B>,
    bucket: &Arc<B>,
    pins: &Pins,
    host: Option<&Arc<Host>>,
    mode: RoundMode,
) -> anyhow::Result<u64> {
    let may = mode.allowance > 0 && cell.relocator().taker().is_some() && !pressed(cell);
    // Every cell has a host but some of the simulation's own, of which nothing is relocated.
    let within = host.map(|host| &host.relocations).filter(|_| may);
    let relocating = within.is_some();

    // Rule `writer_lists_after`: snapshot the counted state BEFORE listing `<C>refs/`.
    // Only when the rule is explicitly turned off in simulation does listing precede the snapshot.
    let lists_after = bucket_cell::rules().writer_lists_after;
    let mut snapshot = None;
    if lists_after {
        snapshot = doomed_snapshot(writer, mode);
        if snapshot.is_none() && !relocating {
            return Ok(0);
        }
        if snapshot.is_some() {
            cleanup::before_list_refs().await;
        }
    }
    let listed_refs = match cleanup::list_refs(&**bucket, writer.cell()).await {
        Ok(listed) => listed,
        Err(err) => {
            if mode.inline_cleanup && (snapshot.is_some() || !lists_after) {
                log::warn!(
                    "cladefs: inline cleanup listing refs for cell {} failed: {err}; \
                     skipping deletes this round",
                    writer.cell()
                );
                if let Some(host) = host {
                    host.upload_metrics.record_cleanup_list_error();
                }
            }
            return Err(anyhow::Error::new(err));
        }
    };
    if !lists_after {
        cleanup::before_list_refs().await;
        snapshot = doomed_snapshot(writer, mode);
        if snapshot.is_none() && !relocating {
            return Ok(0);
        }
    }

    let counted_head = snapshot.as_ref().map(|snap| &snap.counted.head);
    let mut ats: BTreeSet<u64> = match counted_head {
        Some(head) => head.versions.iter().map(|version| version.at).collect(),
        None => writer.versions().iter().map(|version| version.at).collect(),
    };
    ats.extend(listed_refs.ats.iter().copied());
    let loaded = pins.of(&**bucket, writer, counted_head, &ats).await;

    if let Some(snap) = &snapshot {
        if let Some(bad) = &listed_refs.unrecognized {
            log::warn!(
                "cladefs: inline cleanup for cell {} saw unrecognized key under refs/: {bad}; \
                 skipping deletes this round",
                writer.cell()
            );
            if let Some(host) = host {
                host.upload_metrics.record_cleanup_unrecognized_ref();
            }
        } else if !loaded.failed.is_empty() {
            log::warn!(
                "cladefs: inline cleanup for cell {} could not recover kept origins {:?}; \
                 skipping deletes this round",
                writer.cell(),
                loaded.failed
            );
            if let Some(host) = host {
                host.upload_metrics.record_cleanup_origin_error();
            }
        } else {
            let outcome = cleanup::delete_doomed(&**bucket, writer, snap, &loaded.keeps).await;
            if let Some(host) = host {
                host.upload_metrics.record_cleanup_round(outcome.deleted, outcome.failed_batches);
            }
            if outcome.failed_batches == 0 && mode.take_leftovers {
                writer.clear_take_leftovers();
            }
        }
    }

    let Some(within) = within else { return Ok(0) };
    let pinned: HashSet<&str> = loaded
        .keeps
        .values()
        .flat_map(|keep| keep.named.iter().chain(&keep.touched))
        .map(String::as_str)
        .collect();
    relocate(cell, within, |key| pinned.contains(key), mode.allowance).await
}

/// What inline cleanup goes by, if `mode` has it and anything may be dead in it.
fn doomed_snapshot<B: Bucket>(
    writer: &Writer<B>,
    mode: RoundMode,
) -> Option<cleanup::CleanupSnapshot> {
    let snapshot = writer.cleanup_snapshot().filter(|_| mode.inline_cleanup)?;
    if snapshot.has_potential_doomed(writer.cell()) {
        return Some(snapshot);
    }
    if mode.take_leftovers {
        writer.clear_take_leftovers();
    }
    None
}

/// Whether `cell`'s disk is under pressure, when nothing is written to it relocating.
fn pressed<D: Dir>(cell: &LocalCell<D>) -> bool {
    cell.dir().disk().is_some_and(|disk| disk.under_pressure())
}

/// Has the extents of `cell`'s sparse segments relocated, those with most dead bytes first, then
/// those of its small ones, once it has many (board 16875) and may write enough ([`worthwhile`]),
/// leaving alone the segments `pinned` says a kept state reads: [`REQUEST`] bytes of extents at a
/// time, until it wrote `allowance` or the block device takes no more. Returns the bytes written.
pub(crate) async fn relocate<D: Dir>(
    cell: &LocalCell<D>,
    within: &Arc<Budget>,
    pinned: impl Fn(&str) -> bool,
    allowance: u64,
) -> anyhow::Result<u64> {
    let sparse = cell.sparse(&pinned)?;
    let small = cell.coalescable_small(&pinned)?;
    if sparse.is_empty() && small.is_empty() {
        return Ok(0);
    }
    let keys = sparse.iter().chain(&small).map(|segment| segment.key.clone()).collect();
    let mut held = cell.held_in(&keys)?;
    let mut extents_of = |key: &str| -> Vec<(ExtentId, u64)> {
        let held: Vec<(ExtentId, Location)> = held.remove(key).unwrap_or_default();
        held.into_iter().map(|(extent, at)| (extent, at.len)).collect()
    };

    let mut spent = Spent { allowance, written: 0 };
    let sparse: Vec<_> = sparse.iter().flat_map(|segment| extents_of(&segment.key)).collect();
    if !ask(cell, within, &sparse, &mut spent).await {
        return Ok(spent.written);
    }
    let small = worthwhile(&small, spent.left());
    let small: Vec<_> = small.iter().flat_map(|segment| extents_of(&segment.key)).collect();
    ask(cell, within, &small, &mut spent).await;
    Ok(spent.written)
}

/// Those of the segments `small`, smallest first, to relocate together with `left` bytes to write:
/// as many as it covers, but none unless it covers them all, or a [`REQUEST`] of them, the credit
/// kept for a later round. A few of them cost their nodes written again, several times what they hold
/// if they are of a page or so, for no space freed; and each round doing so would leave no credit for
/// the others, however dead.
fn worthwhile(small: &[Sparse], left: u64) -> &[Sparse] {
    let all: u64 = small.iter().map(|segment| segment.live).sum();
    if left < all.min(REQUEST) {
        return &[];
    }
    let mut bytes = 0;
    let covered = small.iter().take_while(|segment| {
        bytes += segment.live;
        bytes <= left
    });
    &small[..covered.count()]
}

/// What a round wrote of what it may: more, if the last it asked for took more nodes than thought.
struct Spent {
    allowance: u64,
    written: u64,
}

impl Spent {
    fn left(&self) -> u64 {
        self.allowance.saturating_sub(self.written)
    }
}

/// Has `extents` relocated, in order, as long as `spent` leaves room for the next, adding to it what
/// that wrote: whether to go on, all of them asked for.
async fn ask<D: Dir>(
    cell: &LocalCell<D>,
    within: &Arc<Budget>,
    mut extents: &[(ExtentId, u64)],
    spent: &mut Spent,
) -> bool {
    while !extents.is_empty() {
        // As many as make a request, and one at least, however long.
        let mut bytes = extents[0].1;
        let more = extents[1..].iter().take_while(|(_, len)| {
            bytes += len;
            bytes <= REQUEST.min(spent.left())
        });
        let (request, rest) = extents.split_at(1 + more.count());
        let bytes = request.iter().map(|(_, len)| len).sum();
        if bytes > spent.left() || pressed(cell) {
            return false;
        }
        // For what the block device reads of them.
        let room = within.hold(Priority::Demand, bytes).await;
        match cell.relocator().relocate(request.to_vec(), room).await {
            Some(Ok(written)) => {
                crate::written::relocated(written);
                spent.written += written;
            }
            // Those after may do, and these the next round asks for again.
            Some(Err(error)) => {
                log::warn!("cladefs: relocating {} extents: {error:#}", request.len());
            }
            None => return false,
        }
        extents = rest;
    }
    true
}

#[cfg(all(test, not(feature = "shuttle")))]
mod tests {
    use super::*;
    use crate::{Description, MemDir};
    use bucket_cell::batch::{Commit, SegmentBuilder};
    use bucket_cell::bucket::{
        self, Bucket, ByteRange, Error as BucketError, Listing, Meta, Object, Page, PutMode,
        Version,
    };
    use bucket_cell::layout::{self, CellId};
    use bucket_cell::testing::{Direct, SimBucket};
    use std::future::Future;
    use std::sync::Mutex;

    /// A bucket wrapper that intercepts the first delimited listing of `<C>refs/` and awaits an
    /// async hook (creating a reference and advancing the writer's counted state) AFTER the empty
    /// pre-ref listing completes and BEFORE returning it to the caller, deterministically
    /// exercising a holder and state update racing a premature listing.
    type AsyncHook = Box<dyn FnOnce() -> futures::future::BoxFuture<'static, ()> + Send>;

    struct RaceBucket {
        inner: Direct,
        hook: Mutex<Option<AsyncHook>>,
    }

    impl RaceBucket {
        fn new(sim: Arc<SimBucket>) -> Arc<Self> {
            Arc::new(Self { inner: Direct(sim), hook: Mutex::new(None) })
        }

        fn on_next_list_delimited<F, Fut>(&self, f: F)
        where
            F: FnOnce() -> Fut + Send + 'static,
            Fut: Future<Output = ()> + Send + 'static,
        {
            *self.hook.lock().unwrap() = Some(Box::new(move || Box::pin(f())));
        }
    }

    impl Bucket for RaceBucket {
        fn get(&self, key: &str) -> impl Future<Output = Result<Object, BucketError>> + Send {
            self.inner.get(key)
        }
        fn get_range(
            &self,
            key: &str,
            range: ByteRange,
        ) -> impl Future<Output = Result<Vec<u8>, BucketError>> + Send {
            self.inner.get_range(key, range)
        }
        fn head(&self, key: &str) -> impl Future<Output = Result<Meta, BucketError>> + Send {
            self.inner.head(key)
        }
        fn list(
            &self,
            prefix: &str,
        ) -> impl Future<Output = Result<Vec<Meta>, BucketError>> + Send {
            self.inner.list(prefix)
        }
        async fn list_delimited(
            &self,
            prefix: &str,
            page: Page<'_>,
        ) -> Result<Listing, BucketError> {
            let listing = self.inner.list_delimited(prefix, page).await?;
            let hook = self.hook.lock().unwrap().take();
            if let Some(hook) = hook {
                hook().await;
            }
            Ok(listing)
        }
        fn put(
            &self,
            key: &str,
            bytes: bucket_cell::Bytes,
            mode: PutMode,
        ) -> impl Future<Output = Result<Version, BucketError>> + Send {
            self.inner.put(key, bytes, mode)
        }
        fn delete(&self, key: &str) -> impl Future<Output = Result<(), BucketError>> + Send {
            self.inner.delete(key)
        }
        fn now(&self) -> u64 {
            self.inner.now()
        }
        fn stopping(&self) -> impl Future<Output = ()> + Send {
            self.inner.stopping()
        }
        fn ratchet(&self) -> &formats::Ratchet {
            self.inner.ratchet()
        }
        fn ratchet_shared(&self) -> std::sync::Arc<formats::Ratchet> {
            self.inner.ratchet_shared()
        }
    }

    async fn commit_seg<B: Bucket + 'static>(
        writer: &Writer<B>,
        extents: Vec<(ExtentId, Vec<u8>)>,
        frees: Vec<ExtentId>,
    ) -> u64 {
        let batch = SegmentBuilder::from(Commit { extents, frees, ..Commit::default() });
        let framed = batch.close(&mut writer.chain()).frame(writer.keys().encrypting());
        let at = writer.add_segment(framed).unwrap();
        writer.upload(at).await.unwrap();
        writer.acknowledge().await.unwrap();
        at
    }

    /// Small segments of more than a request are relocated once a round may write one, and as many
    /// as it may write then: they are many once the versions that kept them are dropped.
    #[test]
    fn many_small_segments_are_relocated_as_far_as_a_round_may_write() {
        let len = crate::extents::SMALL_SEGMENT_BYTES;
        let small = vec![Sparse { key: String::new(), live: len, len }; 100];
        assert_eq!(worthwhile(&small, REQUEST - 1).len(), 0);
        assert_eq!(worthwhile(&small, REQUEST).len() as u64, REQUEST / len);
        assert_eq!(worthwhile(&small, 3 * REQUEST + 1).len() as u64, 3 * REQUEST / len);
        assert_eq!(worthwhile(&small, u64::MAX).len(), 100);
    }

    /// Rule `writer_lists_after`: inline cleanup must snapshot the writer's counted state BEFORE
    /// listing `<C>refs/`. If a premature listing ran before the counted state was snapshotted,
    /// a reference created and a newer counted state written in between would let cleanup delete
    /// the referenced segment out from under the holder.
    #[tokio::test]
    async fn writer_lists_after_count_keeps_concurrent_ref() {
        let cell_id: CellId = layout::test_cell(71);
        let sim = SimBucket::new();
        let bucket = RaceBucket::new(sim);
        bucket_cell::lifecycle::create(&*bucket, cell_id, 1).await.unwrap();
        let writer = Arc::new(Writer::open(bucket.clone(), cell_id, 1, 1).await.unwrap());

        let e1 = ExtentId::new(cell_id.id, 1);
        let e2 = ExtentId::new(cell_id.id, 2);
        let s0 = commit_seg(&writer, vec![(e1, vec![0x55; 4096])], vec![]).await;
        writer.checkpoint().await.unwrap();
        // Write & free a dummy extent so `S0` already has a doomed candidate and `round()`
        // performs `list_refs` under `S0` while `s0` is still live.
        let e_tmp = ExtentId::new(cell_id.id, 99);
        let _s_tmp = commit_seg(&writer, vec![(e_tmp, vec![0x66; 4096])], vec![]).await;
        let _s_free_tmp = commit_seg(&writer, vec![], vec![e_tmp]).await;
        writer.checkpoint().await.unwrap();

        let s0_key = layout::segment(cell_id, s0, writer.epoch());

        // Hook `list_delimited` of `<C>refs/`: right after the empty listing completes, a fork
        // creates `<C>refs/<s0>/<child>` AND the writer advances to `S1` (freeing `e1` and
        // checkpointing so `s0` becomes unreferenced by `S1`).
        let hook_bucket = bucket.clone();
        let hook_writer = writer.clone();
        let child = layout::test_cell(72);
        bucket.on_next_list_delimited(move || async move {
            let ref_key = layout::reference(cell_id, s0, child);
            bucket::create(&*hook_bucket, &ref_key, Vec::new()).await.unwrap();
            commit_seg(&hook_writer, vec![(e2, vec![0x77; 4096])], vec![e1]).await;
            hook_writer.checkpoint().await.unwrap();
        });

        let dir = MemDir::new();
        let desc = Description { block_size: 4096, capacity: 1 << 24, cell: cell_id };
        LocalCell::make(&dir, desc, None, None).unwrap();
        let cell = LocalCell::recover_unmade(dir)
            .unwrap()
            .open(crate::Options::default(), crate::Opening::new(cell_id))
            .unwrap();
        cell.made().unwrap();
        let pins = Pins::default();
        let mode = RoundMode { allowance: 0, inline_cleanup: true, take_leftovers: false };

        let _ = round(&cell, &writer, &bucket, &pins, None, mode).await.unwrap();

        assert!(
            bucket.head(&s0_key).await.is_ok(),
            "segment {s0_key} kept by a ref written after listing must NOT be deleted"
        );
    }

    /// Review 1430 #6254: with one persistent `Pins` instance, if origin `B > A` is first cached
    /// via checkpoint `A` + segments, then the writer checkpoints `B` (which a fork relies on
    /// directly) and later checkpoints `C > B`, inline cleanup must keep checkpoint `B` instead of
    /// deleting it based on the stale cached recovery path.
    #[tokio::test]
    async fn pins_refresh_keeps_later_checkpoint_at_kept_origin() {
        let cell_id: CellId = layout::test_cell(73);
        let sim = SimBucket::new();
        let bucket = RaceBucket::new(sim);
        bucket_cell::lifecycle::create(&*bucket, cell_id, 1).await.unwrap();
        let writer = Arc::new(Writer::open(bucket.clone(), cell_id, 1, 1).await.unwrap());

        let e1 = ExtentId::new(cell_id.id, 1);
        let e2 = ExtentId::new(cell_id.id, 2);
        let e3 = ExtentId::new(cell_id.id, 3);

        // Segment A (s0) + checkpoint A.
        let _s_a = commit_seg(&writer, vec![(e1, vec![0x11; 4096])], vec![]).await;
        writer.checkpoint().await.unwrap();

        // Segment B (s1 > A), pinned by a fork ref before checkpoint B exists.
        let s_b = commit_seg(&writer, vec![(e2, vec![0x22; 4096])], vec![]).await;
        let child = layout::test_cell(74);
        let ref_b = layout::reference(cell_id, s_b, child);
        bucket::create(&*bucket, &ref_b, Vec::new()).await.unwrap();
        // Publish a state naming B (with checkpoint still at A), then run cleanup with a
        // persistent `Pins` instance so `Pins` caches `B` via fallback recovery from `A`.
        writer.state_now().await.unwrap();

        let dir = MemDir::new();
        let desc = Description { block_size: 4096, capacity: 1 << 24, cell: cell_id };
        LocalCell::make(&dir, desc, None, None).unwrap();
        let cell = LocalCell::recover_unmade(dir)
            .unwrap()
            .open(crate::Options::default(), crate::Opening::new(cell_id))
            .unwrap();
        cell.made().unwrap();
        let pins = Pins::default();
        let mode = RoundMode { allowance: 0, inline_cleanup: true, take_leftovers: false };

        let _ = round(&cell, &writer, &bucket, &pins, None, mode).await.unwrap();

        // Writer now checkpoints B (fork opens via exact checkpoint B), then frees e1/e2, writes
        // C > B, and checkpoints C.
        writer.checkpoint().await.unwrap();
        let ckpt_b = layout::checkpoint(cell_id, s_b, writer.epoch());
        assert!(bucket.head(&ckpt_b).await.is_ok(), "checkpoint B must exist");

        let _s_c = commit_seg(&writer, vec![(e3, vec![0x33; 4096])], vec![e1, e2]).await;
        writer.checkpoint().await.unwrap();

        // Run cleanup after C reusing the SAME persistent `Pins` instance: checkpoint B MUST stay!
        let _ = round(&cell, &writer, &bucket, &pins, None, mode).await.unwrap();

        assert!(
            bucket.head(&ckpt_b).await.is_ok(),
            "checkpoint B ({ckpt_b}) required by a live fork must NOT be deleted after checkpoint C"
        );
    }
}
