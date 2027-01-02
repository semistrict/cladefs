// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A host ([`Host`]): what one process, as a daemon, keeps of all the cells it has in its
//! directories. What each directory is, it keeps too ([`crate::cell_dirs`]).

use extent_frame::segment::CellId;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Upper bounds for host-wide segment framing duration histograms, in seconds (board 17254).
pub const SEGMENT_FRAMING_DURATION_BOUNDS_SECS: [f64; 13] =
    [0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0];

/// Host-wide upload-lag wait, segment framing, and commit-seal copy vs. new counters/histograms
/// owned per [`Host`] (board 17254).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UploadHostStats {
    /// Cumulative nanoseconds commits spent waiting at the upload lag bound (`Awaited::Lag`).
    pub lag_wait_ns: u64,
    /// Per-bucket non-cumulative counts matching [`SEGMENT_FRAMING_DURATION_BOUNDS_SECS`].
    pub framing_duration_buckets: [u64; SEGMENT_FRAMING_DURATION_BOUNDS_SECS.len()],
    /// Total segment framings across all buckets (including `> 10 s`, matching `+Inf`).
    pub framing_duration_count: u64,
    /// Cumulative nanoseconds spent framing segments.
    pub framing_duration_ns: u64,
    /// Segments framed in place (no data copy).
    pub framings_in_place: u64,
    /// Segments framed in a copy (compressed/rewritten).
    pub framings_copy: u64,
    /// Logical segment bytes framed in place.
    pub framing_bytes_in_place: u64,
    /// Logical segment bytes framed in a copy.
    pub framing_bytes_copy: u64,
    /// Open extents sealed in place without copying during commits.
    pub sealed_extents_new: u64,
    /// Open extents copied while sealing during commits.
    pub sealed_extents_copied: u64,
    /// Bytes of open extents sealed in place without copying during commits.
    pub sealed_bytes_new: u64,
    /// Bytes of open extents copied while sealing during commits.
    pub sealed_bytes_copied: u64,
    /// Inline writer cleanup rounds that ran a deletion decision (board 18874).
    pub cleanup_rounds: u64,
    /// Dead bucket objects deleted inline by writers (board 18874).
    pub cleanup_deleted_objects: u64,
    /// Inline writer cleanup rounds aborted because listing `<C>refs/` failed (board 18874).
    pub cleanup_list_errors: u64,
    /// Inline writer cleanup rounds aborted because `<C>refs/` held an unrecognized key or prefix (board 18874).
    pub cleanup_unrecognized_refs: u64,
    /// Inline writer cleanup rounds aborted because a kept origin was out of range or failed recovery (board 18874).
    pub cleanup_origin_errors: u64,
    /// Inline writer cleanup delete batches that failed and remained queued for retry (board 18874).
    pub cleanup_delete_errors: u64,
}

pub(crate) struct UploadHostMetrics {
    lag_wait_ns: AtomicU64,
    framing_duration_buckets: [AtomicU64; SEGMENT_FRAMING_DURATION_BOUNDS_SECS.len() + 1],
    framing_duration_ns: AtomicU64,
    framings_in_place: AtomicU64,
    framings_copy: AtomicU64,
    framing_bytes_in_place: AtomicU64,
    framing_bytes_copy: AtomicU64,
    sealed_extents_new: AtomicU64,
    sealed_extents_copied: AtomicU64,
    sealed_bytes_new: AtomicU64,
    sealed_bytes_copied: AtomicU64,
    cleanup_rounds: AtomicU64,
    cleanup_deleted_objects: AtomicU64,
    cleanup_list_errors: AtomicU64,
    cleanup_unrecognized_refs: AtomicU64,
    cleanup_origin_errors: AtomicU64,
    cleanup_delete_errors: AtomicU64,
}

impl Default for UploadHostMetrics {
    fn default() -> Self {
        Self {
            lag_wait_ns: AtomicU64::new(0),
            framing_duration_buckets: [const { AtomicU64::new(0) };
                SEGMENT_FRAMING_DURATION_BOUNDS_SECS.len() + 1],
            framing_duration_ns: AtomicU64::new(0),
            framings_in_place: AtomicU64::new(0),
            framings_copy: AtomicU64::new(0),
            framing_bytes_in_place: AtomicU64::new(0),
            framing_bytes_copy: AtomicU64::new(0),
            sealed_extents_new: AtomicU64::new(0),
            sealed_extents_copied: AtomicU64::new(0),
            sealed_bytes_new: AtomicU64::new(0),
            sealed_bytes_copied: AtomicU64::new(0),
            cleanup_rounds: AtomicU64::new(0),
            cleanup_deleted_objects: AtomicU64::new(0),
            cleanup_list_errors: AtomicU64::new(0),
            cleanup_unrecognized_refs: AtomicU64::new(0),
            cleanup_origin_errors: AtomicU64::new(0),
            cleanup_delete_errors: AtomicU64::new(0),
        }
    }
}

impl UploadHostMetrics {
    pub(crate) fn record_lag_wait(&self, took: Duration) {
        self.lag_wait_ns.fetch_add(took.as_nanos() as u64, Ordering::Relaxed);
    }

    pub(crate) fn record_segment_framing(&self, took: Duration, in_place: bool, len: u64) {
        let secs = took.as_secs_f64();
        let idx = SEGMENT_FRAMING_DURATION_BOUNDS_SECS
            .iter()
            .position(|bound| secs <= *bound)
            .unwrap_or(SEGMENT_FRAMING_DURATION_BOUNDS_SECS.len());
        self.framing_duration_buckets[idx].fetch_add(1, Ordering::Relaxed);
        self.framing_duration_ns.fetch_add(took.as_nanos() as u64, Ordering::Relaxed);
        if in_place {
            self.framings_in_place.fetch_add(1, Ordering::Relaxed);
            self.framing_bytes_in_place.fetch_add(len, Ordering::Relaxed);
        } else {
            self.framings_copy.fetch_add(1, Ordering::Relaxed);
            self.framing_bytes_copy.fetch_add(len, Ordering::Relaxed);
        }
    }

    pub(crate) fn record_commit_sealed(
        &self,
        new_extents: u64,
        new_bytes: u64,
        copied_extents: u64,
        copied_bytes: u64,
    ) {
        if new_extents > 0 {
            self.sealed_extents_new.fetch_add(new_extents, Ordering::Relaxed);
        }
        if new_bytes > 0 {
            self.sealed_bytes_new.fetch_add(new_bytes, Ordering::Relaxed);
        }
        if copied_extents > 0 {
            self.sealed_extents_copied.fetch_add(copied_extents, Ordering::Relaxed);
        }
        if copied_bytes > 0 {
            self.sealed_bytes_copied.fetch_add(copied_bytes, Ordering::Relaxed);
        }
    }

    pub(crate) fn record_cleanup_round(&self, deleted: usize, failed_batches: usize) {
        self.cleanup_rounds.fetch_add(1, Ordering::Relaxed);
        if deleted > 0 {
            self.cleanup_deleted_objects.fetch_add(deleted as u64, Ordering::Relaxed);
        }
        if failed_batches > 0 {
            self.cleanup_delete_errors.fetch_add(failed_batches as u64, Ordering::Relaxed);
        }
    }

    pub(crate) fn record_cleanup_list_error(&self) {
        self.cleanup_list_errors.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_cleanup_unrecognized_ref(&self) {
        self.cleanup_unrecognized_refs.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_cleanup_origin_error(&self) {
        self.cleanup_origin_errors.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> UploadHostStats {
        let mut framing_duration_buckets = [0u64; SEGMENT_FRAMING_DURATION_BOUNDS_SECS.len()];
        let mut framing_duration_count = 0u64;
        for (i, slot) in self.framing_duration_buckets.iter().enumerate() {
            let v = slot.load(Ordering::Relaxed);
            if i < framing_duration_buckets.len() {
                framing_duration_buckets[i] = v;
            }
            framing_duration_count = framing_duration_count.saturating_add(v);
        }
        UploadHostStats {
            lag_wait_ns: self.lag_wait_ns.load(Ordering::Relaxed),
            framing_duration_buckets,
            framing_duration_count,
            framing_duration_ns: self.framing_duration_ns.load(Ordering::Relaxed),
            framings_in_place: self.framings_in_place.load(Ordering::Relaxed),
            framings_copy: self.framings_copy.load(Ordering::Relaxed),
            framing_bytes_in_place: self.framing_bytes_in_place.load(Ordering::Relaxed),
            framing_bytes_copy: self.framing_bytes_copy.load(Ordering::Relaxed),
            sealed_extents_new: self.sealed_extents_new.load(Ordering::Relaxed),
            sealed_extents_copied: self.sealed_extents_copied.load(Ordering::Relaxed),
            sealed_bytes_new: self.sealed_bytes_new.load(Ordering::Relaxed),
            sealed_bytes_copied: self.sealed_bytes_copied.load(Ordering::Relaxed),
            cleanup_rounds: self.cleanup_rounds.load(Ordering::Relaxed),
            cleanup_deleted_objects: self.cleanup_deleted_objects.load(Ordering::Relaxed),
            cleanup_list_errors: self.cleanup_list_errors.load(Ordering::Relaxed),
            cleanup_unrecognized_refs: self.cleanup_unrecognized_refs.load(Ordering::Relaxed),
            cleanup_origin_errors: self.cleanup_origin_errors.load(Ordering::Relaxed),
            cleanup_delete_errors: self.cleanup_delete_errors.load(Ordering::Relaxed),
        }
    }
}

/// Most concurrent `LocalCell::flush` disk syncs per host: bounds blocking threads spawned on the
/// bucket and daemon runtimes when hundreds of cells' uploaders or background flushers flush at
/// once (board 744, board 2944, sqlite density).
pub(crate) const FLUSH_TURNS: usize = 32;

/// Explicit per-host state for `local_cell` (board 10962): owns the `bucket_cell::Host`, page
/// cache, what its cell directories are, their locks/claims, disk footprints, uploader count, bucket
/// Tokio runtime, durability lag histogram, staged commit buffer budget, unpacked part cache, and
/// host-wide flush concurrency semaphore.
pub struct Host {
    bucket: Arc<bucket_cell::Host>,
    pages: OnceLock<Arc<crate::pages::PageCache>>,
    /// cladefs: what its cell directories are, which nothing else says.
    pub(crate) cell_dirs: crate::cell_dirs::CellDirs,
    pub(crate) dirs: crate::dir::Locks,
    pub(crate) footprints: crate::footprint::State,
    pub(crate) uploaders: tokio::sync::watch::Sender<usize>,
    pub(crate) bucket_runtime: crate::upload::BucketRuntime,
    pub(crate) bucket_threads: std::sync::atomic::AtomicUsize,
    pub(crate) durability_lags: Mutex<crate::durability::Lags>,
    unpacked: Arc<crate::framed::Unpacked>,
    pub(crate) flush_turns: tokio::sync::Semaphore,
    /// cladefs: what its cells' closed openings left, their takings, which their next openings
    /// here go on from.
    pub(crate) takings: crate::takings::Takings,
    /// cladefs: what it took the new cells being made on it as.
    pub(crate) makings: crate::takings::Makings,
    /// cladefs: its cells whose bucket may lack commits they answered for.
    pub(crate) unuploaded: crate::unuploaded::Unuploaded,
    /// cladefs: its cells that closed without commits they answered for.
    pub(crate) lost: crate::lost::Lost,
    /// cladefs: what hand-overs brought of cells, which no opening here had yet ([`Host::bring`]).
    pub(crate) brought: crate::by_dir::ByDir<Arc<crate::CellIndex>>,
    /// Host-wide upload lag-wait, segment framing, and commit-seal copy vs. new metrics (board 17254).
    pub(crate) upload_metrics: UploadHostMetrics,
    /// Host-wide active framing concurrency and zstd packer fan-out budget.
    pub(crate) framing: crate::framing::FramingBudget,
    /// Currently open, taking, or closing-dirty persistent cells on this host, reported in
    /// `LeasePong` when challenged (`spec_models::host_lease`).
    lease_open: Mutex<LeaseOpen>,
    /// Cells for which a cut-short uploader on this host abandoned an in-flight `<C>head` PUT
    /// whose HTTP request may still be on the wire. `handover::offer` fences any such cell with a
    /// conditional generation-bumping `head::swap` before issuing an offer so the delayed PUT
    /// cannot invalidate it with `ESTALE` (review #2118 #8483).
    uncertain_head_writes: Mutex<std::collections::HashSet<CellId>>,
}

#[derive(Default)]
struct LeaseOpen {
    next_id: u64,
    /// `(bucket_url, OpenCellEntry, wake)` scoped to the bucket URL (matching `Takings`'s
    /// `Option<String>` key so a `LeasePong` on bucket A never exposes or matches cells open on
    /// bucket B; review #2006 #7775), with a weak uploader waker so ratchet raises wake idle
    /// pre-ratchet writers immediately (review #2006 #7768).
    entries: HashMap<
        u64,
        (
            Option<String>,
            bucket_cell::host_lease::OpenCellEntry,
            std::sync::Weak<tokio::sync::Notify>,
        ),
    >,
}

/// RAII guard keeping a taking/open/closing persistent cell registered in [`Host::lease_open`]
/// from before `head::take` until after all durable commits upload and clean close finishes
/// (`spec_models::host_lease` rules `register_before_take` and `keep_open_until_uploaded`).
pub(crate) struct LeaseGuard {
    host: Arc<Host>,
    id: u64,
}

impl LeaseGuard {
    pub(crate) fn set_epoch(&self, epoch: u64) {
        if epoch == 0 {
            return;
        }
        let mut state =
            self.host.lease_open.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, entry, _)) = state.entries.get_mut(&self.id) {
            entry.epoch = epoch;
        }
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        let mut state =
            self.host.lease_open.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.entries.remove(&self.id);
    }
}

impl Host {
    /// Creates a fresh, isolated `local_cell` host context with its own `bucket_cell::Host`.
    pub fn new() -> Arc<Self> {
        Self::with_bucket(bucket_cell::Host::new())
    }

    /// Creates a fresh `local_cell` host context backed by `bucket`.
    pub fn with_bucket(bucket: Arc<bucket_cell::Host>) -> Arc<Self> {
        let unpacked = crate::framed::Unpacked::new(Arc::clone(bucket.parts()));
        Arc::new(Self {
            bucket,
            pages: OnceLock::new(),
            cell_dirs: crate::cell_dirs::CellDirs::new(),
            dirs: crate::dir::Locks::new(),
            footprints: crate::footprint::State::new(),
            uploaders: tokio::sync::watch::channel(0).0,
            bucket_runtime: crate::upload::BucketRuntime::new(),
            bucket_threads: std::sync::atomic::AtomicUsize::new(0),
            durability_lags: Mutex::new(crate::durability::Lags::new()),
            unpacked,
            flush_turns: tokio::sync::Semaphore::new(FLUSH_TURNS),
            takings: crate::takings::Takings::default(),
            makings: crate::takings::Makings::default(),
            unuploaded: crate::unuploaded::Unuploaded::default(),
            lost: crate::lost::Lost::default(),
            brought: crate::by_dir::ByDir::default(),
            upload_metrics: UploadHostMetrics::default(),
            framing: crate::framing::FramingBudget::new(),
            lease_open: Mutex::new(LeaseOpen::default()),
            uncertain_head_writes: Mutex::new(std::collections::HashSet::new()),
        })
    }

    /// Notes that a cut-short uploader on this host abandoned an in-flight `<C>head` PUT for
    /// `cell` that may still be in flight on the wire (review #2118 #8483).
    pub fn note_uncertain_head_write(&self, cell: CellId) {
        self.uncertain_head_writes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(cell);
    }

    /// Whether a cut-short uploader on this host abandoned an in-flight `<C>head` PUT for `cell`.
    pub fn has_uncertain_head_write(&self, cell: CellId) -> bool {
        self.uncertain_head_writes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&cell)
    }

    /// Clears the uncertain `<C>head` write flag for `cell` once `<C>head` has moved past the
    /// abandoned PUT's generation (via fencing swap or observed advance).
    pub fn clear_uncertain_head_write(&self, cell: CellId) {
        self.uncertain_head_writes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&cell);
    }

    /// This host process's unified odd non-zero per-boot ID (`bucket_cell::Host::boot_id`).
    pub fn boot_id(&self) -> u64 {
        self.bucket.boot_id()
    }

    /// Registers `cell` in `bucket` at `epoch` as active on this host before `head::take` /
    /// `create_taken`.
    pub(crate) fn register_lease(
        self: &Arc<Self>,
        cell: CellId,
        bucket: Option<&str>,
        epoch: u64,
        wake: std::sync::Weak<tokio::sync::Notify>,
    ) -> LeaseGuard {
        let mut state = self.lease_open.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.next_id = state.next_id.wrapping_add(1);
        let id = state.next_id;
        state.entries.insert(
            id,
            (
                bucket.map(str::to_owned),
                bucket_cell::host_lease::OpenCellEntry { cell, epoch: epoch.max(1) },
                wake,
            ),
        );
        LeaseGuard { host: Arc::clone(self), id }
    }

    /// Wakes every live uploader registered on `bucket` (or all buckets if `bucket.is_none()`) so
    /// idle pre-ratchet writers observe a storage ratchet raise and stamp `open_host` promptly
    /// (review #2006 #7768).
    pub fn notify_ratchet(&self, bucket: Option<&str>) {
        let wakers: Vec<Arc<tokio::sync::Notify>> = {
            let state = self.lease_open.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            state
                .entries
                .values()
                .filter(|(entry_bucket, _, _)| {
                    bucket.is_none() || entry_bucket.as_deref() == bucket
                })
                .filter_map(|(_, _, wake)| wake.upgrade())
                .collect()
        };
        for wake in wakers {
            wake.notify_one();
        }
    }

    /// Snapshot of every persistent cell currently taking, open, closing-dirty, or still holding
    /// un-uploaded local commits (including handover-closed and unattended cells) on this host in
    /// `bucket`, returned in `LeasePong` when challenged on that bucket (review #2016 #7812).
    pub fn open_cells_for_lease(
        &self,
        bucket: Option<&str>,
    ) -> Vec<bucket_cell::host_lease::OpenCellEntry> {
        let mut entries: Vec<bucket_cell::host_lease::OpenCellEntry> = {
            let state = self.lease_open.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            state
                .entries
                .values()
                .filter(|(entry_bucket, _, _)| entry_bucket.as_deref() == bucket)
                .map(|(_, entry, _)| *entry)
                .collect()
        };
        // Also report every cell still on `self.unuploaded` (handover-closed, cut-short, or
        // boot-time unattended directories with acknowledged local commits not yet in the bucket;
        // `spec_models::host_lease` rule `keep_open_until_uploaded`, review #2016 #7812).
        for cell in self.unuploaded.all() {
            if !entries.iter().any(|e| e.cell == cell) {
                entries.push(bucket_cell::host_lease::OpenCellEntry { cell, epoch: 1 });
            }
        }
        entries
    }

    /// The process's default `local_cell` host context outside `madsim`.
    #[cfg(not(madsim))]
    pub fn process() -> &'static Arc<Self> {
        // Outside the simulation: single default host context for standalone CLIs and tests.
        static PROCESS: OnceLock<Arc<Host>> = OnceLock::new();
        PROCESS.get_or_init(|| Self::with_bucket(Arc::clone(bucket_cell::Host::process())))
    }

    /// The underlying `bucket_cell::Host`.
    pub fn bucket(&self) -> &Arc<bucket_cell::Host> {
        &self.bucket
    }

    /// Snapshot of host-wide upload lag-wait, segment framing, and commit-seal copy vs. new
    /// metrics (board 17254).
    pub fn upload_metrics(&self) -> UploadHostStats {
        self.upload_metrics.snapshot()
    }

    /// Updates this host's governed active segment-framing memory limit (bounding concurrent
    /// `frame_segment` buffers, zstd packer fan-out, and speculative `pack_ahead`).
    pub fn govern_framing(&self, active_limit: u64) {
        self.framing.govern(active_limit);
    }

    /// Configures the worker thread count for this host's `cladefs bucket` runtime (from TOML
    /// `[bucket].threads`, clamped to `1..=64`). Must be called before the bucket runtime starts.
    pub fn set_bucket_threads(&self, threads: usize) {
        self.bucket_threads.store(threads.clamp(1, 64), std::sync::atomic::Ordering::Relaxed);
    }

    /// Bounds this host's page cache as `options` say (a daemon scaling it to its memory, board 17698):
    /// made with them if it isn't yet, bounded anew if it is, as a host a daemon boots on again
    /// has it ([`crate::pages::PageCache::bound`]).
    pub fn configure_pages(&self, options: crate::pages::Options) {
        let mut made = false;
        let pages = self.pages.get_or_init(|| {
            made = true;
            crate::pages::PageCache::new(options)
        });
        if !made {
            pages.bound(options);
        }
    }

    /// This host's shared cell page cache, created on first use.
    pub fn pages(&self) -> &Arc<crate::pages::PageCache> {
        self.pages.get_or_init(|| crate::pages::PageCache::new(crate::pages::Options::default()))
    }

    /// This host's unpacked-part cache (sharing `bucket().parts()`).
    pub fn unpacked(&self) -> &Arc<crate::framed::Unpacked> {
        &self.unpacked
    }

    /// How many cells' uploaders run on this host.
    pub fn uploaders(&self) -> tokio::sync::watch::Receiver<usize> {
        crate::upload::uploaders_on(self)
    }

    /// cladefs: this host's cells whose bucket may lack commits they answered for: those whose
    /// uploaders run, and, once none does ([`Host::uploaders`]), those whose uploaders stopped
    /// without having uploaded all their cells committed, not opened and uploaded since, their
    /// directories here still. It asks the disk nothing, which may be what failed them.
    pub fn unuploaded(&self) -> Vec<CellId> {
        self.unuploaded.all()
    }

    /// cladefs: counts `cell`, in the directory at `cell_dir`, which a hand-over has, among
    /// [`Host::unuploaded`]: one it was closed for, or one whose move here may land from now on,
    /// whether or not this host hears that it did.
    pub fn count_handing_over(&self, cell_dir: &Path, cell: CellId) {
        self.unuploaded.set(&crate::by_dir::key(cell_dir), cell, false);
    }

    /// cladefs: the cell in the directory at `cell_dir`, looked at while nobody had it open, has no
    /// commits here that its bucket lacks, or is this host's no more.
    pub fn strike_closed(&self, cell_dir: &Path) {
        self.unuploaded.remove_closed(&crate::by_dir::key(cell_dir));
    }

    /// cladefs: the cell in the directory at `cell_dir`, if it is one of [`Host::unuploaded`] whose
    /// uploader doesn't run.
    pub fn unattended_at(&self, cell_dir: &Path) -> Option<CellId> {
        self.unuploaded.unattended_at(&crate::by_dir::key(cell_dir))
    }

    /// cladefs: the commits the cell in the directory at `cell_dir` had answered for and closed
    /// without, if any: its directory holds an older state than its user was told of, which is not
    /// to be taken for the cell's, as a hand-over of it to another host would (board 19668). It asks
    /// the disk where `cell_dir` is.
    pub fn lost_commits(&self, cell_dir: &Path) -> Option<crate::LostCommits> {
        self.lost.get(&crate::by_dir::key(cell_dir))
    }

    /// cladefs: what this host's cells closed without, of the commits they had answered for, their
    /// directories here still, and not gone on from since.
    pub fn all_lost_commits(&self) -> Vec<crate::LostCommits> {
        self.lost.all().into_iter().map(|(_, lost)| lost).collect()
    }

    /// How long this host's cells' commits waited to be made durable.
    pub fn durability_lags(&self) -> crate::durability::Lags {
        crate::durability::durability_lags_on(self)
    }

    /// This host's bucket Tokio runtime.
    pub fn bucket_runtime(&self) -> Result<&tokio::runtime::Runtime, crate::upload::Failure> {
        crate::upload::bucket_runtime_on(self)
    }

    /// Runs `future` on this host's bucket runtime.
    pub fn block_on<F: std::future::Future>(
        &self,
        future: F,
    ) -> Result<F::Output, crate::upload::Failure> {
        crate::upload::block_on_host(self, future)
    }

    /// Runs `future` on this host's bucket runtime, panicking if the runtime cannot be made.
    pub fn wait_on<F: std::future::Future>(&self, future: F) -> F::Output {
        crate::upload::wait_on_host(self, future)
    }
}
