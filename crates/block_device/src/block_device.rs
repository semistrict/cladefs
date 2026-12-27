// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A block device on an extent device: one array of bytes, read and written at offsets, its
//! blocks discarded, resized, and flushed, each flush one commit of the extent device. What a
//! SQLite cell holds (its database, sqlite_cladefs) and a memory cell (a VM's memory, TASK-456).
//!
//! **Flushes.** A flush ([`BlockDevice::flush`]) writes the plan's extents, then the root, naming
//! the tree as the flush leaves it, committed with the extent device's `commit_root`, a durable
//! barrier. So a crash leaves the contents as of a flush. A flush that fails before its root
//! leaves the contents as they were, the extents it wrote freed; one that fails committing the
//! root fails the block device, which may or may not hold it, until it is opened again.
//!
//! **Freeing.** What a flush leaves unreferenced is freed once a root naming it as dying is
//! durable, so that the next opening frees it if a crash came between: [`DYING_KEPT`] of them at a
//! time, a request for many rather than one a flush, the roots naming them meanwhile. A root holds
//! few (the extent daemon's is 4 KiB at most): more, as a flush that compacts, shrinks or discards
//! much leaves, are listed in an extent of their own, written with the flush, which the root
//! names, and which is freed a flush later. The root also says where minting goes on: the extents
//! past it a crash left, written for a flush whose root it lost, are freed by the next opening, as
//! Fxfs's allocator frees its orphans.
//!
//! **Relocating.** The extent device keeps extents together in larger objects, which it can drop
//! only once every extent in one is freed. So it asks for some to be emptied
//! ([`BlockDevice::relocate`]), however much of them is live: their live blocks are written again,
//! in a flush of their own, and their dead ones are not, which only the block device tells apart.
//! That flush reads nothing of the extent device, which may take its bucket, while the block
//! device's user waits for it: it says what it lacks, which is read with nothing locked
//! ([`BlockDevice::read_relocating`]), and is tried again.
//!
//! **The window.** A block device opened with a window ([`BlockDevice::open_mapped`]) maps its
//! contents into it from offset 0, as far as the window goes: what reads and fetches reach, as
//! the last flush has it (`window`), as they first reach it (TASK-440); and maps again what
//! flushes changed, a batch at a time ([`REMAP_BATCH`]), or as pages are fetched: reads of what
//! they changed go to the extent device meanwhile. Reads of the rest copy from the window, and
//! fetches ([`BlockDevice::fetch`]) read it in place, as SQLite's memory-mapped reads do. While
//! pages fetched are held, nothing is mapped again, as SQLite's own unix VFS remaps nothing while
//! pages are out. A map that fails leaves what it was for unmapped, read from the extent device
//! until the next read or fetch reaching it maps it again. The window is never
//! given up on for good (board 8549).
//!
//! **Opening** reads the root alone: the tree is read as it is used (`pages`, TASK-440).
//!
//! I/O to the extent device blocks the calling thread ([`futures::executor::block_on`]), as
//! SQLite's calls do: a block device is not to be called from a thread whose executor the extent
//! device needs.

use crate::format::{self, DYING_KEPT, JournalEntry, MAX_LISTED, MAX_ROOT_BYTES, Root, TreeRoot};
pub use crate::pages::Relocating;
use crate::pages::{Failure, MAX_CACHED_NODES, Pages, Plan, REMAP_BATCH, Unread};
use crate::window::{Extents, Run, Window};
use anyhow::{Context as _, Error, bail, ensure};
use extent_device::{Device, DeviceHolder, ExtentId, MAX_ROOT};
use futures::executor::block_on;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::ops::{Deref, DerefMut, Range};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context as TaskContext, Poll, Waker};

/// The most sequence numbers an opening frees from either end of what a crash may have left
/// (Fxfs's `MAX_ORPHANS_SOUGHT`).
const MAX_ORPHANS_SOUGHT: u64 = 1 << 16;

/// Maximum sequence-number span a single uncommitted staged batch may advance past the durable
/// root's `minted` watermark so every staged extent remains within [`orphans`]'s recovery scan
/// (review 265 finding 1460).
const MAX_STAGED_SPAN: u64 = MAX_ORPHANS_SOUGHT * 2;

/// The most extents freed in one request.
const FREES_AT_ONCE: usize = 4096;

// Every root a flush writes fits an extent device's.
const _: () = assert!(MAX_ROOT_BYTES <= MAX_ROOT);

/// The error of using a block device whose flush failed as it committed its root: whether the
/// extent device holds that flush, its next opening finds.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the block device failed: {0}")]
pub struct Failed(pub String);

/// Cooperative cancellation of an uncommitted [`BlockDevice::discard_cancellable`] or
/// [`BlockDevice::flush_cancellable`] before any root commit was written (board 18707).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("block device operation cancelled")]
pub struct Cancelled;

/// What [`BlockDevice::relocate`] did.
#[derive(Debug)]
#[must_use]
pub enum Relocated {
    /// It wrote this many bytes, and the extents hold nothing live any more.
    Emptied(u64),
    /// Nothing: there are changes not flushed, which it would commit too ([`Unflushed::Wait`]), or
    /// a flush is staged. What it was given, to try again once they are flushed.
    Busy(Relocating),
    /// Nothing, but flush what was not: it takes more than was read. What it was given, to try again
    /// once the rest is ([`BlockDevice::read_relocating`]).
    Unread(Relocating),
}

/// What [`BlockDevice::relocate`] does if there are changes not flushed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unflushed {
    /// Nothing, as only whoever is making them knows when they may be committed: a database's, in
    /// the midst of a transaction.
    Wait,
    /// It flushes them first: a disk's, of whose writes any may last before it is flushed.
    Flush,
}

/// How a block device lays out what it writes.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// The most blocks an extent holds: a flush writing more writes several.
    pub max_extent_blocks: u32,
}

impl Default for Options {
    fn default() -> Self {
        Self { max_extent_blocks: 1024 }
    }
}

/// Changes written to extents on the extent device without committing a new root yet
/// ([`BlockDevice::stage`]), published together by the next [`BlockDevice::flush`] or rolled back
/// by [`BlockDevice::abort_staged`] (board 15220).
struct Staged {
    /// The last committed, sealed tree + delta journal before the first `stage()` in this batch,
    /// restored directly on `abort_staged()` (board 16700; concurrent `runs*` readers stay pinned
    /// to `BlockDevice::committed` until `flush()` seals the staged root).
    committed: Pages,
    /// The `mint` watermark of the durable root before the first `stage()` in this batch, used to
    /// cap staged sequence advancement within `MAX_STAGED_SPAN` so crash recovery never skips
    /// staged orphans (review 265 finding 1460).
    base_minted: u64,
    /// Extents minted and written during this staged batch (never referenced by `committed`).
    extents: BTreeSet<ExtentId>,
    /// Extents from `committed` (or staged extents whose immediate free failed) left unreferenced
    /// by staged writes, freed only after the final root commit.
    dead: Vec<ExtentId>,
}

/// Cumulative phase timings of [`BlockDevice::flush`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlushStats {
    pub flushes: u64,
    pub journal_flushes: u64,
    pub sparse_chunks: u64,
    pub plan_sparse_ns: u64,
    pub plan_rest_ns: u64,
    pub write_commit_ns: u64,
    pub free_ns: u64,
    pub apply_ns: u64,
}

impl FlushStats {
    /// Returns the non-negative delta from `earlier` to `self`.
    pub fn saturating_sub(self, earlier: Self) -> Self {
        Self {
            flushes: self.flushes.saturating_sub(earlier.flushes),
            journal_flushes: self.journal_flushes.saturating_sub(earlier.journal_flushes),
            sparse_chunks: self.sparse_chunks.saturating_sub(earlier.sparse_chunks),
            plan_sparse_ns: self.plan_sparse_ns.saturating_sub(earlier.plan_sparse_ns),
            plan_rest_ns: self.plan_rest_ns.saturating_sub(earlier.plan_rest_ns),
            write_commit_ns: self.write_commit_ns.saturating_sub(earlier.write_commit_ns),
            free_ns: self.free_ns.saturating_sub(earlier.free_ns),
            apply_ns: self.apply_ns.saturating_sub(earlier.apply_ns),
        }
    }
}

/// What a block device holds, under its async mutex.
struct Inner {
    pages: Pages,
    /// The sequence number the next extent minted gets.
    mint: u64,
    /// Superseded dying-list metadata extents whose immediate free failed on a mapped device,
    /// kept separate from `dying` so subsequent commits retry freeing them independently of
    /// outstanding `fetch()` pointers (review 308 finding 1803).
    dying_lists: Vec<ExtentId>,
    /// The extent listing the dying extents the last root holds too many of to name itself, which
    /// the next opening reads: dying once a root that names it not is durable, as the next
    /// flush's (TASK-540).
    list: Option<ExtentId>,
    /// Multi-chunk changes written to extents ahead of a single atomic root commit.
    staged: Option<Staged>,
    failed: Option<String>,
    /// How many pages are held, fetched ([`BlockDevice::fetch`]).
    fetches: u32,
    /// Coalesced sorted non-overlapping chunk ranges whose logical `mapped` bits were cleared
    /// after a failed `remap()` AND whose fallback `window.unmap()` also failed, so old extents
    /// may still be physically mapped in the window and must not be freed until either a
    /// subsequent remap or unmap succeeds (review 306 finding 1786, review 308 #1801, #1802).
    stale_phys: Vec<Range<u64>>,
    flush_stats: FlushStats,
    /// Configured sparse-extent compaction denominator, restored across `abort_staged` rollbacks
    /// (review 299).
    sparse_denom: u64,
    /// Maximum cached radix-tree nodes retained in `pages`, restored across `abort_staged`.
    max_cached_nodes: usize,
    /// Optional daemon-scoped memory tracker attached to `pages` and preserved across
    /// `stage`/`abort_staged`.
    memory: Option<Arc<crate::MemoryTracker>>,
    /// Last `CommittedTree::merge_gen()` pulled into `self.pages.tree`.
    synced_merge_gen: u64,
    /// How often `pages` went back to what the last commit left ([`BlockDevice::abort_staged`]).
    rollbacks: u64,
}

/// Never-held-across-I/O committed view of the radix tree and delta journal so `runs*`,
/// `try_runs_cached*`, `warm_tree*`, and `resolve_extents_async` never block behind slow cold
/// `BlockDevice::flush`, `stage`, or `discard` I/O holding `self.inner`.
///
/// Lock ordering is strictly `inner` -> `committed` -> `reclaim` (never reverse).
struct CommittedView {
    tree: crate::pages::CommittedTree,
    failed: Option<String>,
    /// Set under `inner -> committed -> reclaim` in `close_preflight` once `active_runs == 0`,
    /// rejecting concurrent `runs*` / `read_unlocked_async` snapshot admission while `close()` is
    /// freeing extents or closing the underlying extent device.
    closing: bool,
}

/// RAII guard resetting `CommittedView::closing` if `close()` returns early or is cancelled before
/// `Device::close` is invoked.
struct ClosingGuard<'a> {
    device: &'a BlockDevice,
    armed: bool,
}

impl Drop for ClosingGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.device.committed().closing = false;
        }
    }
}

/// Dying extents and updated dying-list pointer returned by `commit_root_inner_async` so callers
/// publish the new `CommittedView` and bump `tree_epoch` BEFORE exposing retired extents to
/// concurrent reclamation.
struct PendingDying {
    /// The bytes of the extents the commit wrote.
    written: u64,
    list: Option<ExtentId>,
    dying_lists: Vec<ExtentId>,
    dying: Vec<ExtentId>,
}

/// Fast-only bookkeeping for unlocked `runs_async*` snapshots and deferred dying-extent reclamation
/// (never held across any I/O; lock ordering is always `inner` before `reclaim`, never reverse;
/// review 389 findings 2352, 2353, 2366).
#[derive(Default)]
struct ReclaimState {
    /// Number of active unlocked `runs_async*` snapshots / [`PinnedRuns`] leases currently
    /// reading committed tree nodes or extents without holding `self.inner`: defers freeing
    /// `dying`/staged extents until zero.
    active_runs: u32,
    /// Extents left unreferenced whose frees failed, or have not been made yet.
    dying: Vec<ExtentId>,
    /// Monotonic batch ID for in-flight async frees so completion and cancellation remove a batch
    /// in O(log B) instead of scanning element-by-element (review 389 finding 2366).
    next_free_batch: u64,
    /// Dying-extent batches currently being freed asynchronously by an exiting final snapshot:
    /// kept visible to `commit_root` so a concurrent `flush()` never omits them from a durable
    /// root before their free completes (review 387 finding 2328).
    freeing_batches: BTreeMap<u64, Vec<ExtentId>>,
    /// Whether the device was asked for frees since the last commit began: a crash brings back what
    /// they freed until one is made.
    frees_uncommitted: bool,
    /// Whether what a relocation left dying is not all freed, or those frees not committed: until
    /// [`BlockDevice::free_dying`] does both, however often something keeps it from it.
    relocation_owes_frees: bool,
    /// Mirrors `inner.list.is_some()` for lock-free threshold checks on snapshot exit.
    list_present: bool,
    /// Mirrors `inner.failed.is_some()` so snapshot exit never frees after an uncertain root commit.
    failed: bool,
    /// Cumulative nanoseconds spent in async dying-extent reclamation.
    async_free_ns: u64,
}

/// Inserts `range` into a sorted, non-overlapping coalesced range list (review 308 finding 1802).
fn insert_coalesced(ranges: &mut Vec<Range<u64>>, mut range: Range<u64>) {
    if range.is_empty() {
        return;
    }
    let mut out = Vec::with_capacity(ranges.len() + 1);
    let mut inserted = false;
    for existing in ranges.drain(..) {
        if existing.end < range.start {
            out.push(existing);
        } else if range.end < existing.start {
            if !inserted {
                out.push(range.clone());
                inserted = true;
            }
            out.push(existing);
        } else {
            range.start = range.start.min(existing.start);
            range.end = range.end.max(existing.end);
        }
    }
    if !inserted {
        out.push(range);
    }
    *ranges = out;
}

/// Removes `cut` from a sorted, non-overlapping coalesced range list (review 308 finding 1801).
fn remove_coalesced(ranges: &mut Vec<Range<u64>>, cut: Range<u64>) {
    if cut.is_empty() || ranges.is_empty() {
        return;
    }
    let mut out = Vec::with_capacity(ranges.len());
    for existing in ranges.drain(..) {
        if existing.end <= cut.start || existing.start >= cut.end {
            out.push(existing);
        } else {
            if existing.start < cut.start {
                out.push(existing.start..cut.start);
            }
            if existing.end > cut.end {
                out.push(cut.end..existing.end);
            }
        }
    }
    *ranges = out;
}

/// Safe hybrid sync/async mutex (zero `unsafe`, zero `futures::executor::block_on` re-entry):
/// synchronous callers (`size`, `check`, `flush`, `read`, `write`) wait via `std::sync::Condvar`
/// so they never panic inside a running `futures::executor::block_on` or `LocalPool`, while async
/// callers (`runs_async*`) register a `Waker` and yield cleanly without blocking runtime worker
/// threads and remain 100% cancel-safe on `Drop` (review 389 #2352, review 393 #2378).
struct HybridState<T> {
    value: Option<T>,
    next_waiter: u64,
    waiters: Vec<(u64, Waker)>,
}

struct HybridMutex<T> {
    state: Mutex<HybridState<T>>,
    cv: Condvar,
}

impl<T> HybridMutex<T> {
    fn new(value: T) -> Self {
        Self {
            state: Mutex::new(HybridState {
                value: Some(value),
                next_waiter: 1,
                waiters: Vec::new(),
            }),
            cv: Condvar::new(),
        }
    }

    fn try_lock(&self) -> Option<HybridGuard<'_, T>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.value.take().map(|value| HybridGuard { mutex: self, value: Some(value) })
    }

    fn lock_sync(&self) -> HybridGuard<'_, T> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(value) = state.value.take() {
                return HybridGuard { mutex: self, value: Some(value) };
            }
            state = self.cv.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn lock_async(&self) -> HybridLockFuture<'_, T> {
        HybridLockFuture { mutex: self, waiter_id: None }
    }
}

struct HybridGuard<'a, T> {
    mutex: &'a HybridMutex<T>,
    value: Option<T>,
}

impl<T> Deref for HybridGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.value.as_ref().expect("HybridGuard holds value until Drop")
    }
}

impl<T> DerefMut for HybridGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.value.as_mut().expect("HybridGuard holds value until Drop")
    }
}

impl<T> Drop for HybridGuard<'_, T> {
    fn drop(&mut self) {
        let wakers = {
            let mut state = self.mutex.state.lock().unwrap_or_else(|e| e.into_inner());
            state.value = self.value.take();
            std::mem::take(&mut state.waiters)
        };
        for (_, waker) in wakers {
            waker.wake();
        }
        self.mutex.cv.notify_all();
    }
}

struct HybridLockFuture<'a, T> {
    mutex: &'a HybridMutex<T>,
    waiter_id: Option<u64>,
}

impl<'a, T> Future for HybridLockFuture<'a, T> {
    type Output = HybridGuard<'a, T>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        let mut state = self.mutex.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(value) = state.value.take() {
            if let Some(id) = self.waiter_id.take() {
                state.waiters.retain(|(wid, _)| *wid != id);
            }
            return Poll::Ready(HybridGuard { mutex: self.mutex, value: Some(value) });
        }
        match self.waiter_id {
            Some(id) => {
                if let Some((_, waker)) = state.waiters.iter_mut().find(|(wid, _)| *wid == id) {
                    waker.clone_from(cx.waker());
                } else {
                    state.waiters.push((id, cx.waker().clone()));
                }
            }
            None => {
                let id = state.next_waiter;
                state.next_waiter = state.next_waiter.wrapping_add(1).max(1);
                state.waiters.push((id, cx.waker().clone()));
                self.waiter_id = Some(id);
            }
        }
        Poll::Pending
    }
}

impl<T> Drop for HybridLockFuture<'_, T> {
    fn drop(&mut self) {
        if let Some(id) = self.waiter_id.take() {
            let mut state = self.mutex.state.lock().unwrap_or_else(|e| e.into_inner());
            state.waiters.retain(|(wid, _)| *wid != id);
        }
    }
}

/// A block device on an extent device. See the module docs.
pub struct BlockDevice {
    /// Dropped before the window, as [`Window`] promises its windows.
    device: DeviceHolder,
    options: Options,
    /// When `true`, opened over the committed root only without running orphan recovery or
    /// permitting mutations (review 300 finding 1752).
    read_only: bool,
    /// Hybrid sync/async mutex guarding mutable writer/planning state (`write`, `discard`,
    /// `stage`, `flush`, `read`). Committed-tree readers (`runs*`, `warm_tree*`,
    /// `resolve_extents_async`) use `committed` instead so they never block behind cold flushes.
    inner: HybridMutex<Inner>,
    /// Never-held-across-I/O committed view for `runs*`, `try_runs_cached*`, `warm_tree*`, and
    /// `resolve_extents_async` (lock ordering: `inner` -> `committed` -> `reclaim`).
    committed: Mutex<CommittedView>,
    /// Never-held-across-I/O lock guarding `active_runs`, `dying`, and `freeing_batches`.
    reclaim: Mutex<ReclaimState>,
    /// Held while frees deferred are made without `inner` locked, before which it is taken: by one
    /// at a time, so that who commits them knows them made.
    reclaiming: HybridMutex<()>,
    /// Never-reused monotonic epoch incremented on every tree apply, stage, rollback, or terminal
    /// root-commit failure, readable lock-free so callers can validate snapshot freshness
    /// (review 387 #2327, review 389 #2355, review 393 #2382).
    tree_epoch: AtomicU64,
    /// Mirrors `inner.failed.is_some()` lock-free so async completions observe uncertain root
    /// commit failures before publishing prepared results (review 393 finding 2382).
    failed: AtomicBool,
    /// The window, if any, and the bytes of it the contents are mapped into: whole blocks.
    window: Option<(Box<dyn Window>, u64)>,
    /// How many times pages were fetched to read in place.
    fetched: AtomicU64,
}

/// Lease keeping `ReclaimState::active_runs > 0` while a caller opens, maps, or reads extents
/// returned by [`BlockDevice::runs_async_pinned`] or [`BlockDevice::try_runs_cached_pinned`],
/// preventing concurrent flushes from freeing those extents mid-read (review 389 #2353, review 393
/// #2373, #2377, #2381). Dropping releases the lease in O(1) without blocking demand workers on
/// reclamation; callers trigger [`BlockDevice::reclaim_deferred_dying`] off the critical path when
/// [`BlockDevice::has_deferred_dying`] is `true`.
pub struct PinnedRuns {
    _pin: ActiveRunsGuard<Arc<BlockDevice>>,
}

struct ActiveRunsGuard<T: Deref<Target = BlockDevice>>(T);

impl<T: Deref<Target = BlockDevice>> Drop for ActiveRunsGuard<T> {
    fn drop(&mut self) {
        let mut reclaim = self.0.reclaim();
        reclaim.active_runs = reclaim.active_runs.saturating_sub(1);
    }
}

#[derive(Default)]
struct Carried {
    dying: Vec<ExtentId>,
    lists: Vec<ExtentId>,
    named: Option<ExtentId>,
}

impl Carried {
    fn restore(self, device: &BlockDevice, inner: &mut Inner, failed: Vec<ExtentId>) {
        {
            let mut reclaim = device.reclaim();
            reclaim.dying.extend(self.dying);
            reclaim.dying.extend(failed);
        }
        (inner.dying_lists, inner.list) = (self.lists, self.named);
    }
}

fn mint_extent(cell: u64, next: &mut u64) -> Result<ExtentId, Error> {
    let seq = *next;
    *next =
        seq.checked_add(1).filter(|&n| n < u64::MAX).context("extent sequence space exhausted")?;
    Ok(ExtentId::new(cell, seq))
}

fn whole_blocks(offset: u64, len: u64, block_size: u64, action: &str) -> Result<(), Error> {
    if !offset.is_multiple_of(block_size) || !len.is_multiple_of(block_size) {
        bail!("{action} {len} bytes at {offset}, not whole blocks of {block_size}");
    }
    Ok(())
}

fn run_chunks(offset: u64, len: u64, block_size: u64, action: &str) -> Result<Range<u64>, Error> {
    whole_blocks(offset, len, block_size, action)?;
    let Some(end) = offset.checked_add(len) else {
        bail!("{action} {len} bytes at {offset}, past u64::MAX");
    };
    Ok(offset / block_size..end / block_size)
}

fn byte_runs<T>(runs: Vec<(Range<u64>, T)>, block_size: u64) -> Vec<(Range<u64>, T)> {
    runs.into_iter()
        .map(|(chunks, contents)| (chunks.start * block_size..chunks.end * block_size, contents))
        .collect()
}

/// Frees `extents` on `device`, a request at most per [`FREES_AT_ONCE`]: those it failed to free.
async fn free(device: &dyn Device, extents: &[ExtentId]) -> Vec<ExtentId> {
    let mut failed = Vec::new();
    for batch in extents.chunks(FREES_AT_ONCE) {
        for (extent, result) in batch.iter().zip(device.free_extents(batch).await) {
            if let Err(error) = result {
                log::warn!("block_device: freeing {extent:?}: {error:#}");
                failed.push(*extent);
            }
        }
    }
    failed
}

/// What a flush does but commit what changed ([`BlockDevice::flush_commit_async`]).
#[derive(Default)]
struct Flush<'a> {
    /// The cell's capacity, to commit with the root.
    capacity: Option<u64>,
    /// Called once the root is durable.
    on_durable: Option<extent_device::DurableCallback<'a>>,
    /// Stops it, until it commits.
    cancel: Option<&'a AtomicBool>,
    /// Extents it empties.
    relocating: Option<&'a mut Relocating>,
}

/// Payload written alongside a `Root` commit in [`BlockDevice::commit_root_inner`].
enum CommitPayload<'a> {
    Tree { plan: &'a Plan, capacity: Option<u64>, preserve_journal: bool },
    Journal { plan: &'a crate::pages::JournalPlan },
}

/// The sequence numbers between `minted` and `next` a crash may have left extents at: all of them,
/// or the first and last [`MAX_ORPHANS_SOUGHT`], as minting starts past a floor that may be far
/// past `minted`.
fn orphans(minted: u64, next: u64) -> impl Iterator<Item = u64> {
    let first = minted..minted.saturating_add(MAX_ORPHANS_SOUGHT).min(next.max(minted));
    let last = next.saturating_sub(MAX_ORPHANS_SOUGHT).max(first.end)..next;
    first.chain(last)
}

impl BlockDevice {
    /// The block device on `device`, made, of no bytes, if the device's root is empty.
    pub fn open(device: DeviceHolder, options: Options) -> Result<Arc<Self>, Error> {
        assert!(options.max_extent_blocks > 0, "extents of no blocks");
        let (inner, reclaim) = block_on(Self::recover(&**device))?;
        Ok(Self::made(device, options, false, inner, reclaim, None))
    }

    /// Async variant of [`BlockDevice::open`] that never blocks the calling thread (required for
    /// single-threaded `wasm32` / JS Promise executors; board 15939).
    pub async fn open_async(device: DeviceHolder, options: Options) -> Result<Arc<Self>, Error> {
        assert!(options.max_extent_blocks > 0, "extents of no blocks");
        let (inner, reclaim) = Self::recover(&**device).await?;
        Ok(Self::made(device, options, false, inner, reclaim, None))
    }

    /// Opens a read-only view of the last committed root on `device` without creating a root,
    /// running orphan/dying extent recovery, or flushing the underlying device. Safe to open
    /// concurrently with an active writer that has staged uncommitted extents via
    /// [`BlockDevice::stage`] (review 300 finding 1752).
    pub fn open_read_only(device: DeviceHolder, options: Options) -> Result<Arc<Self>, Error> {
        assert!(options.max_extent_blocks > 0, "extents of no blocks");
        let inner = block_on(Self::open_committed(&**device))?;
        Ok(Self::made(device, options, true, inner, ReclaimState::default(), None))
    }

    /// Async variant of [`BlockDevice::open_read_only`] (board 15939).
    pub async fn open_read_only_async(
        device: DeviceHolder,
        options: Options,
    ) -> Result<Arc<Self>, Error> {
        assert!(options.max_extent_blocks > 0, "extents of no blocks");
        let inner = Self::open_committed(&**device).await?;
        Ok(Self::made(device, options, true, inner, ReclaimState::default(), None))
    }

    fn made(
        device: DeviceHolder,
        options: Options,
        read_only: bool,
        inner: Inner,
        reclaim: ReclaimState,
        window: Option<(Box<dyn Window>, u64)>,
    ) -> Arc<Self> {
        let fetched = AtomicU64::new(0);
        let committed = Mutex::new(CommittedView {
            tree: crate::pages::CommittedTree::from_pages(&inner.pages),
            failed: None,
            closing: false,
        });
        let inner = HybridMutex::new(inner);
        let reclaim = Mutex::new(reclaim);
        let tree_epoch = AtomicU64::new(1);
        let failed = AtomicBool::new(false);
        Arc::new(Self {
            device,
            options,
            read_only,
            inner,
            committed,
            reclaim,
            reclaiming: HybridMutex::new(()),
            tree_epoch,
            failed,
            window,
            fetched,
        })
    }

    /// The block device on `device`, as [`BlockDevice::open`] opens it, its contents mapped into
    /// `window` from offset 0, as far as the window's whole blocks go. Failing, it drops `device`
    /// before `window`, as [`Window`] promises.
    pub fn open_mapped(
        device: DeviceHolder,
        window: Box<dyn Window>,
        options: Options,
    ) -> Result<Arc<Self>, Error> {
        assert!(options.max_extent_blocks > 0, "extents of no blocks");
        let block_size = device.block_size() as u64;
        let (base, size) = window.memory();
        let bytes = size / block_size * block_size;
        let recovered = match (base.as_ptr() as u64).is_multiple_of(block_size) && bytes > 0 {
            true => block_on(Self::recover(&**device)),
            false => {
                Err(anyhow::anyhow!("a window of {size} bytes at {base:?} holds no aligned block"))
            }
        };
        let (mut inner, reclaim) = match recovered {
            Ok(pair) => pair,
            Err(error) => {
                drop(device);
                drop(window);
                return Err(error);
            }
        };
        inner.pages.set_region(Some((base, bytes)));
        Ok(Self::made(device, options, false, inner, reclaim, Some((window, bytes))))
    }

    /// Opens a read-only view of the last committed root on `device` mapped into `window` from
    /// offset 0, without creating a root, running orphan/dying extent recovery, or flushing the
    /// underlying device (board 16957). Failing, it drops `device` before `window`, as [`Window`]
    /// promises.
    pub fn open_mapped_read_only(
        device: DeviceHolder,
        window: Box<dyn Window>,
        options: Options,
    ) -> Result<Arc<Self>, Error> {
        assert!(options.max_extent_blocks > 0, "extents of no blocks");
        let block_size = device.block_size() as u64;
        let (base, size) = window.memory();
        let bytes = size / block_size * block_size;
        let opened = match (base.as_ptr() as u64).is_multiple_of(block_size) && bytes > 0 {
            true => block_on(Self::open_committed(&**device)),
            false => {
                Err(anyhow::anyhow!("a window of {size} bytes at {base:?} holds no aligned block"))
            }
        };
        let mut inner = match opened {
            Ok(inner) => inner,
            Err(error) => {
                drop(device);
                drop(window);
                return Err(error);
            }
        };
        inner.pages.set_region(Some((base, bytes)));
        Ok(Self::made(device, options, true, inner, ReclaimState::default(), Some((window, bytes))))
    }

    /// Opens the last committed root on `device` for reading without mutating `device` or freeing
    /// any dying/orphan extents.
    async fn open_committed(device: &dyn Device) -> Result<Inner, Error> {
        let block_size = device.block_size() as usize;
        format::check_block_size(block_size)?;
        let root = Root::decode(&device.root().await.context("reading the root")?)?;
        let pages = match root {
            Some(root) => Pages::open(block_size, &root.tree, &root.journal, Some(device.cell()))
                .context("opening the tree")?,
            None => Pages::new(block_size),
        };
        Ok(Inner {
            pages,
            mint: 0,
            dying_lists: Vec::new(),
            list: None,
            staged: None,
            failed: None,
            fetches: 0,
            stale_phys: Vec::new(),
            flush_stats: FlushStats::default(),
            sparse_denom: 2,
            max_cached_nodes: MAX_CACHED_NODES,
            memory: None,
            synced_merge_gen: 0,
            rollbacks: 0,
        })
    }

    /// What `device` holds, its root's dying extents and what a crash left freed, and the root
    /// made if it was empty.
    async fn recover(device: &dyn Device) -> Result<(Inner, ReclaimState), Error> {
        if let Some(storage) = device.storage_version() {
            formats::gates::check_writable_storage(storage)?;
        }
        let block_size = device.block_size() as usize;
        format::check_block_size(block_size)?;
        let decoded = Root::decode(&device.root().await.context("reading the root")?)?;
        let next = device.next_sequence().await?;
        let floor = device.sequence_floor().await?;
        let mut inner = Inner {
            pages: Pages::new(block_size),
            mint: next.max(floor),
            dying_lists: Vec::new(),
            list: None,
            staged: None,
            failed: None,
            fetches: 0,
            stale_phys: Vec::new(),
            flush_stats: FlushStats::default(),
            sparse_denom: 2,
            max_cached_nodes: MAX_CACHED_NODES,
            memory: None,
            synced_merge_gen: 0,
            rollbacks: 0,
        };
        let mut reclaim = ReclaimState::default();
        let Some(root) = decoded else {
            let made = Root { minted: inner.mint, ..Root::default() };
            let encoded = made.encode_checked()?;
            device.commit_root(&encoded).await.context("making the block device")?;
            return Ok((inner, reclaim));
        };
        inner.mint = inner.mint.max(root.minted);
        ensure!(inner.mint < u64::MAX, "extent sequence space exhausted");
        let cell = device.cell();
        for entry in &root.journal {
            if entry.extent.cell == cell {
                ensure!(
                    entry.extent.sequence < root.minted,
                    "corrupt root: delta-journal extent {:?} is at or past minted {}",
                    entry.extent,
                    root.minted
                );
            }
        }
        inner.pages = Pages::open(block_size, &root.tree, &root.journal, Some(cell))
            .context("opening the tree")?;
        let orphan_extents: Vec<ExtentId> = match device.live_extents_since(root.minted).await? {
            Some(live) => {
                ensure!(
                    live.iter().all(|e| e.cell == cell && e.sequence >= root.minted),
                    "live_extents_since returned an extent outside cell {cell} or below minted {}",
                    root.minted
                );
                live
            }
            None => {
                orphans(root.minted, next).map(|sequence| ExtentId::new(cell, sequence)).collect()
            }
        };
        let mut freeing: Vec<_> = root.dying.iter().copied().chain(orphan_extents).collect();
        if let Some((list, count)) = root.dying_list {
            let len = format::list_len(count, block_size).context("the dying extents' list")?;
            let mut buffer = device.allocate_buffer(len).await;
            device
                .read(list, 0, buffer.as_mut())
                .await
                .context("reading the dying extents' list")?;
            freeing.extend(format::decode_list(buffer.as_slice(), count)?);
        }
        for entry in &root.journal {
            ensure!(
                !freeing.contains(&entry.extent),
                "corrupt root: delta-journal extent {:?} appears in dying/orphan set",
                entry.extent
            );
        }
        if !freeing.is_empty() {
            reclaim.dying = free(device, &freeing).await;
            // Sealed before anything is written past them.
            device.flush().await.context("sealing the frees of what a crash left")?;
        }
        inner.list = root.dying_list.map(|(list, _)| list);
        reclaim.list_present = inner.list.is_some();
        Ok((inner, reclaim))
    }

    /// Closes the extent device: every flush is durable already, and the extent device may keep
    /// them elsewhere too, as an image uploads them to its bucket, which closing it waits for.
    /// What was written since the last flush is lost.
    pub fn close(&self) -> Result<(), Error> {
        if self.read_only {
            return Ok(());
        }
        let mut inner = self.lock()?;
        let mut closing = self.close_preflight(&inner)?;
        block_on(self.close_free_staged_async(&mut inner))?;
        if self.window.is_some() {
            self.refresh(&mut inner);
        }
        block_on(self.close_finish_async(&mut inner, &mut closing))
    }

    /// Async variant of [`BlockDevice::close`]. Refuses mapped devices because
    /// synchronous [`Window::map`] callbacks cannot run inside an async executor (review 514 #3282).
    #[cfg(madsim)]
    pub async fn close_async(&self) -> Result<(), Error> {
        ensure!(
            self.window.is_none(),
            "async block_device operations do not support synchronous mapped windows"
        );
        if self.read_only {
            return Ok(());
        }
        let mut inner = self.lock_async().await?;
        let mut closing = self.close_preflight(&inner)?;
        self.close_free_staged_async(&mut inner).await?;
        self.close_finish_async(&mut inner, &mut closing).await
    }

    fn close_preflight(&self, inner: &Inner) -> Result<ClosingGuard<'_>, Error> {
        // Refuse closing while fetched pointers or unlocked `runs_async` snapshots remain live so
        // we never free extents or close the device behind active readers (review 306 finding 1785,
        // review 387 finding 2326). Set `committed.closing = true` while holding both `committed`
        // and `reclaim` (order `inner -> committed -> reclaim`) so no new pinned reader can be
        // admitted after preflight passes.
        ensure!(
            inner.fetches == 0,
            "closing block device while {} fetched page(s) remain held",
            inner.fetches
        );
        {
            let mut committed = self.committed();
            let reclaim = self.reclaim();
            ensure!(
                reclaim.active_runs == 0 && reclaim.freeing_batches.is_empty(),
                "closing block device while {} active runs snapshot(s) remain held",
                reclaim.active_runs
            );
            committed.closing = true;
        }
        if inner.pages.changed() || inner.staged.is_some() {
            log::warn!("block_device: closed with changes not flushed, which are lost");
        }
        Ok(ClosingGuard { device: self, armed: true })
    }

    async fn close_free_staged_async(&self, inner: &mut Inner) -> Result<(), Error> {
        if let Some(mut staged) = inner.staged.take() {
            let extents: Vec<_> = staged.extents.iter().copied().collect();
            if !extents.is_empty() {
                let failed = free(&**self.device, &extents).await;
                if !failed.is_empty() {
                    staged.extents = failed.into_iter().collect();
                    let count = staged.extents.len();
                    inner.staged = Some(staged);
                    bail!("closing block device with {count} staged extents that failed to free");
                }
            }
        }
        Ok(())
    }

    async fn close_finish_async(
        &self,
        inner: &mut Inner,
        closing: &mut ClosingGuard<'_>,
    ) -> Result<(), Error> {
        // Superseded dying-list metadata extents are never mapped in the window, so always try to
        // free any remaining ones on close.
        let dying_lists = std::mem::take(&mut inner.dying_lists);
        if !dying_lists.is_empty() {
            inner.dying_lists = free(&**self.device, &dying_lists).await;
        }
        // What waits to be freed, which the last root names, so that a crash before the extent
        // device's closing seals the frees frees them again; not the list it names, which the
        // next opening reads. If physical window unmapping still failed, leave `reclaim.dying` for
        // recovery on reopen rather than freeing extents still physically mapped (review 306 #1786).
        if self.window.is_none() || (inner.pages.stale_chunks() == 0 && inner.stale_phys.is_empty())
        {
            let dying = {
                let mut reclaim = self.reclaim();
                if reclaim.active_runs == 0 {
                    std::mem::take(&mut reclaim.dying)
                } else {
                    Vec::new()
                }
            };
            if !dying.is_empty() {
                let failed = free(&**self.device, &dying).await;
                if !failed.is_empty() {
                    self.reclaim().dying.extend(failed);
                }
            }
        }
        // Keep `committed.closing = true` once `device.close()` begins so no reader can be
        // admitted concurrently with or after the underlying extent device closing.
        closing.armed = false;
        self.device.close().await.context("closing the device")
    }

    /// The extent device.
    pub fn device(&self) -> &DeviceHolder {
        &self.device
    }

    /// The bytes of a block, which discards and runs are whole ones of.
    pub fn block_size(&self) -> u64 {
        self.device.block_size() as u64
    }

    /// Current monotonic committed-tree epoch (lock-free; incremented on every apply, stage,
    /// rollback, or terminal root-commit failure so async callers can validate snapshot freshness
    /// without blocking on `self.inner`; review 389 #2355, review 393 #2382).
    pub fn tree_epoch(&self) -> u64 {
        self.tree_epoch.load(Ordering::Acquire)
    }

    /// Returns `true` if a root commit failed with uncertain durability (lock-free; review 393
    /// finding 2382).
    pub fn is_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    fn committed(&self) -> std::sync::MutexGuard<'_, CommittedView> {
        self.committed.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_committed(&self) -> Result<std::sync::MutexGuard<'_, CommittedView>, Error> {
        let mut committed = self.committed();
        if let Some(failed) = &committed.failed {
            bail!(Failed(failed.clone()));
        }
        ensure!(!committed.closing, "block device is closing");
        if self.window.as_ref().is_some_and(|(w, _)| w.is_lost()) {
            let reason = "the window's backing daemon was lost".to_owned();
            committed.failed = Some(reason.clone());
            self.failed.store(true, Ordering::Release);
            bail!(Failed(reason));
        }
        Ok(committed)
    }

    fn try_lock_committed(
        &self,
    ) -> Result<Option<std::sync::MutexGuard<'_, CommittedView>>, Error> {
        let mut committed = match self.committed.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => return Ok(None),
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        };
        if let Some(failed) = &committed.failed {
            bail!(Failed(failed.clone()));
        }
        ensure!(!committed.closing, "block device is closing");
        if self.window.as_ref().is_some_and(|(w, _)| w.is_lost()) {
            let reason = "the window's backing daemon was lost".to_owned();
            committed.failed = Some(reason.clone());
            self.failed.store(true, Ordering::Release);
            bail!(Failed(reason));
        }
        Ok(Some(committed))
    }

    fn sync_warm_nodes(&self, inner: &mut Inner) {
        if inner.staged.is_some() {
            return;
        }
        let committed = self.committed();
        let merge_gen = committed.tree.merge_gen();
        if merge_gen != inner.synced_merge_gen {
            committed.tree.seed_into_pages(&mut inner.pages);
            inner.synced_merge_gen = merge_gen;
        }
    }

    fn install_pending_dying(&self, inner: &mut Inner, pending: PendingDying) {
        inner.list = pending.list;
        if !pending.dying_lists.is_empty() {
            inner.dying_lists.extend(pending.dying_lists);
        }
        let mut reclaim = self.reclaim();
        reclaim.list_present = inner.list.is_some();
        reclaim.dying.extend(pending.dying);
    }

    fn check_window_live(&self, inner: &mut Inner) -> Result<(), Error> {
        if self.window.as_ref().is_some_and(|(w, _)| w.is_lost()) {
            let reason = "the window's backing daemon was lost".to_owned();
            inner.failed = Some(reason.clone());
            self.committed().failed = Some(reason.clone());
            self.failed.store(true, Ordering::Release);
            bail!(Failed(reason));
        }
        Ok(())
    }

    fn lock(&self) -> Result<HybridGuard<'_, Inner>, Error> {
        let mut inner = self.inner.lock_sync();
        if let Some(failed) = &inner.failed {
            bail!(Failed(failed.clone()));
        }
        self.check_window_live(&mut inner)?;
        Ok(inner)
    }

    async fn lock_async(&self) -> Result<HybridGuard<'_, Inner>, Error> {
        let mut inner = self.inner.lock_async().await;
        if let Some(failed) = &inner.failed {
            bail!(Failed(failed.clone()));
        }
        self.check_window_live(&mut inner)?;
        Ok(inner)
    }

    /// The extents it holds, in order: those its last flush references, the tree read whole for
    /// it, and those it has yet to free.
    pub fn extents(&self) -> Result<Vec<ExtentId>, Error> {
        let inner = self.lock()?;
        let mut extents: Vec<_> = {
            let reclaim = self.reclaim();
            reclaim
                .dying
                .iter()
                .chain(reclaim.freeing_batches.values().flat_map(|batch| batch.iter()))
                .chain(&inner.dying_lists)
                .chain(&inner.list)
                .copied()
                .collect()
        };
        extents.extend(block_on(inner.pages.extents(&**self.device))?);
        extents.sort();
        Ok(extents)
    }

    /// The extents its last flush references: a test's, to tell them from those it has yet to free
    /// ([`Self::extents`]).
    #[cfg(feature = "testing")]
    pub fn live_extents(&self) -> Result<BTreeSet<ExtentId>, Error> {
        block_on(self.lock()?.pages.extents(&**self.device))
    }

    /// Maps `changed`, ranges of chunks, into the window as the last flush has them. A failure
    /// leaves them unmapped, read from the extent device until a read or fetch reaching them maps
    /// them again. The failure is logged and the window stays open for pages already fetched
    /// (TASK-553, board 8549).
    fn remap(&self, inner: &mut Inner, changed: impl IntoIterator<Item = Range<u64>>) {
        let Some((window, bytes)) = self.window.as_ref() else { return };
        let block_size = self.block_size();
        let mapped = bytes / block_size;
        let changed: Vec<_> = changed
            .into_iter()
            .map(|range| range.start.min(mapped)..range.end.min(mapped))
            .collect();
        let (mut runs, mut unmapped, mut marked) = (Vec::new(), Vec::new(), Vec::new());
        let device = &**self.device;
        let made = changed.iter().try_for_each(|range| {
            for (chunks, contents) in block_on(inner.pages.runs(device, range.clone()))? {
                let (at, len) =
                    (chunks.start * block_size, (chunks.end - chunks.start) * block_size);
                match contents {
                    Some(contents) => runs.push(Run { at, len, contents }),
                    None => unmapped.push((at, len)),
                }
                marked.push((chunks, contents.is_some()));
            }
            Ok::<_, Error>(())
        });
        let made = made
            .and_then(|()| window.map(device, &runs))
            .and_then(|()| unmapped.iter().try_for_each(|(at, len)| window.unmap(*at, *len)));
        match made {
            Ok(()) => {
                // Any range just remapped/unmapped cleanly now holds fresh physical mappings, so
                // remove it from `stale_phys` lest a later `refresh()` unmap the replacement
                // mapping (review 308 finding 1801).
                for range in &changed {
                    remove_coalesced(&mut inner.stale_phys, range.clone());
                }
                inner.pages.mark_mapped(marked);
            }
            Err(error) => {
                log::error!(
                    "block_device: mapping the window, read from the device until mapped again: \
                     {error:#}"
                );
                // What it was for, and what it mapped of it before it failed, read from the
                // device: attempt to unmap the stale ranges physically, and coalesce any range
                // whose physical unmap also fails into `inner.stale_phys` so dying extents are not
                // freed while still physically mapped and repeated failures stay bounded
                // (review 306 finding 1786, review 308 finding 1802).
                for range in &changed {
                    if range.is_empty() {
                        continue;
                    }
                    let (at, len) =
                        (range.start * block_size, (range.end - range.start) * block_size);
                    if window.unmap(at, len).is_err() {
                        insert_coalesced(&mut inner.stale_phys, range.clone());
                    } else {
                        remove_coalesced(&mut inner.stale_phys, range.clone());
                    }
                }
                inner.pages.mark_mapped(changed.into_iter().map(|range| (range, false)));
            }
        }
    }

    /// Maps the chunks flushes changed since the window last mapped them, as the last has them:
    /// unless pages are held, fetched, which read as they were until given back, as SQLite's own
    /// unix VFS remaps nothing while pages are out.
    fn refresh(&self, inner: &mut Inner) {
        let Some((window, _)) = self.window.as_ref() else { return };
        if inner.fetches > 0 {
            return;
        }
        if !inner.stale_phys.is_empty() {
            let block_size = self.block_size();
            let pending = std::mem::take(&mut inner.stale_phys);
            let mut unmapped_ok = Vec::new();
            for range in pending {
                if range.is_empty() {
                    continue;
                }
                let (at, len) = (range.start * block_size, (range.end - range.start) * block_size);
                if window.unmap(at, len).is_err() {
                    // `pending` is already sorted and non-overlapping, so appending preserves
                    // ordering and coalescing in O(N) time (review 310 finding 1811).
                    inner.stale_phys.push(range);
                } else {
                    unmapped_ok.push((range, false));
                }
            }
            if !unmapped_ok.is_empty() {
                inner.pages.mark_mapped(unmapped_ok);
            }
        }
        if inner.pages.stale_chunks() > 0 {
            let stale = inner.pages.take_stale();
            self.remap(inner, stale);
        }
    }

    /// Maps what the window doesn't yet of the chunks `len` bytes at `offset` reach, as the last
    /// flush has them.
    fn map_reached(&self, inner: &mut Inner, offset: u64, len: u64) {
        if self.window.is_none() || len == 0 {
            return;
        }
        let block_size = self.block_size();
        let unmapped =
            inner.pages.unmapped(offset / block_size..(offset + len).div_ceil(block_size));
        if !unmapped.is_empty() {
            self.remap(inner, unmapped);
        }
    }

    /// Where the `len` bytes at `offset` are in the window, if it maps them as they read: to read
    /// in place until given back ([`BlockDevice::unfetch`]).
    pub fn fetch(&self, offset: u64, len: u64) -> Result<Option<*const u8>, Error> {
        let mut inner = self.lock()?;
        let inner = &mut *inner;
        if self.window.is_none() {
            return Ok(None);
        }
        self.refresh(inner);
        self.map_reached(inner, offset, len);
        self.check_window_live(inner)?;
        let fetched = block_on(inner.pages.fetch(&**self.device, offset, len))?;
        inner.fetches += fetched.is_some() as u32;
        self.fetched.fetch_add(fetched.is_some() as u64, Ordering::Relaxed);
        Ok(fetched)
    }

    /// Whether its contents are mapped into a window ([`BlockDevice::open_mapped`]), which reads
    /// in place ([`BlockDevice::fetch`]) need.
    pub fn is_mapped(&self) -> bool {
        self.window.is_some()
    }

    /// Whether the block device was opened strictly read-only.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// How many times pages were fetched to read in place ([`BlockDevice::fetch`]).
    pub fn fetched(&self) -> u64 {
        self.fetched.load(Ordering::Relaxed)
    }

    /// Gives back a page fetched ([`BlockDevice::fetch`]).
    pub fn unfetch(&self) {
        let mut inner = self.inner.lock_sync();
        inner.fetches = inner.fetches.checked_sub(1).expect("a page fetched");
        // Once the last fetched pointer is released on a mapped device, refresh any stale window
        // chunks and free deferred dying extents that were held back while `fetches > 0`
        // (board 15081).
        let ready = {
            let reclaim = self.reclaim();
            reclaim.list_present || reclaim.dying.len() >= DYING_KEPT
        };
        if inner.fetches == 0 && self.window.is_some() && inner.failed.is_none() && ready {
            self.refresh(&mut inner);
            self.maybe_free_dying(&mut inner);
        }
    }

    /// Reads into `buf` from `offset`, as far as the contents go: how many bytes it read.
    ///
    /// For unmapped devices (`self.window.is_none()`), copies any dirty/recent/journal-cached
    /// chunks under a brief lock, pins `active_runs` so concurrent flushes cannot free referenced
    /// extents, releases `self.inner`, and runs radix loading and multi-extent device reads
    /// concurrently without holding the mutex (board 16872).
    pub fn read(&self, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
        if self.window.is_none() {
            return block_on(self.read_unlocked_async(offset, buf, false));
        }
        let mut inner = self.lock()?;
        let inner = &mut *inner;
        self.map_reached(inner, offset, buf.len() as u64);
        self.check_window_live(inner)?;
        block_on(inner.pages.read(&**self.device, offset, buf))
    }

    /// Async variant of [`BlockDevice::read`] for non-blocking executors (`wasm`, board 15939).
    /// Refuses mapped devices because synchronous [`Window::map`] callbacks cannot run inside an
    /// async executor (review 514 #3282).
    pub async fn read_async(&self, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
        ensure!(
            self.window.is_none(),
            "async block_device operations do not support synchronous mapped windows"
        );
        self.read_unlocked_async(offset, buf, false).await
    }

    /// Like [`BlockDevice::read`], reading leaf data extents via [`Device::read_no_fill`] so cold
    /// verification reads (e.g. `reclaim_disk_private`) do not allocate `ExtentCache` slabs on a
    /// miss (board 15816).
    pub fn read_no_fill(&self, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
        if self.window.is_none() {
            return block_on(self.read_unlocked_async(offset, buf, true));
        }
        let mut inner = self.lock()?;
        let inner = &mut *inner;
        self.map_reached(inner, offset, buf.len() as u64);
        self.check_window_live(inner)?;
        block_on(inner.pages.read_no_fill(&**self.device, offset, buf))
    }

    async fn read_unlocked_async(
        &self,
        offset: u64,
        buf: &mut [u8],
        no_fill: bool,
    ) -> Result<usize, Error> {
        let (total_len, unresolved, runs, _guard) = {
            let mut inner = self.lock_async().await?;
            // When no `stage()` batch is open, resolve committed runs against `self.committed`
            // (lock order `inner -> committed -> reclaim`) so repeated `read()` / `read_no_fill()`
            // calls reuse the warm committed tree cache instead of re-reading cold tree nodes.
            // While `stage()` is open, read from `inner.pages` with epoch 0 so staged tree nodes
            // are never merged into `self.committed`.
            if inner.staged.is_none() {
                let mut committed = self.lock_committed()?;
                let epoch = self.tree_epoch.load(Ordering::Acquire);
                let plan =
                    inner.pages.plan_unlocked_read(offset, buf, epoch, Some(&mut committed.tree));
                let Some(runs) = plan.runs else {
                    return Ok(plan.total_len);
                };
                (plan.total_len, plan.unresolved, runs, self.pin())
            } else {
                let plan = inner.pages.plan_unlocked_read(offset, buf, 0, None);
                let Some(runs) = plan.runs else {
                    return Ok(plan.total_len);
                };
                (plan.total_len, plan.unresolved, runs, self.pin())
            }
        };
        let span = unresolved[0].index..unresolved[unresolved.len() - 1].index + 1;
        let runs = match runs {
            Ok(runs) => runs,
            Err(snapshot) => {
                let (runs, loaded, _) = snapshot
                    .runs_checked_with(&**self.device, span, no_fill, || true)
                    .await?
                    .expect("unconditional runs_checked_with never cancels");
                self.try_merge_loaded(loaded);
                runs
            }
        };
        let pieces =
            crate::pages::build_extent_pieces_from_runs(self.block_size(), buf, &unresolved, &runs);
        crate::pages::read_extent_pieces(&**self.device, no_fill, buf, pieces).await?;
        Ok(total_len)
    }

    /// Writes `data` at `offset`, growing the contents if it ends past them.
    pub fn write(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        ensure!(!self.read_only, "block device is read-only");
        let mut inner = self.lock()?;
        block_on(inner.pages.write(&**self.device, offset, data))
    }

    /// Async variant of [`BlockDevice::write`] for non-blocking executors (`wasm32`, board 15939).
    pub async fn write_async(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        ensure!(!self.read_only, "block device is read-only");
        let mut inner = self.lock_async().await?;
        inner.pages.write(&**self.device, offset, data).await
    }

    /// The bytes of the contents one node of the tree names: what [`BlockDevice::runs`] of them
    /// reads one node for, and the blocks around it maps, once the nodes above it are read.
    pub fn node_bytes(&self) -> u64 {
        let block_size = self.device.block_size() as usize;
        (format::fanout(block_size) * block_size) as u64
    }

    /// What the contents hold of the `len` bytes at `offset`, whole blocks, as of the last flush:
    /// runs of bytes, each blocks of one extent from an offset in it, zeros (holes), or nothing
    /// (past the end), the tree read as far as they need. For what maps the contents into memory
    /// of its own, as a VM's memory window does (TASK-456.3), not through the block device's
    /// window.
    pub fn runs(&self, offset: u64, len: u64) -> Result<Extents, Error> {
        block_on(self.runs_async(offset, len))
    }

    /// Sparse committed non-hole byte ranges overlapping `byte_ranges` (sorted, disjoint).
    ///
    /// Snapshots `self.committed` via [`Self::pinned_root`] and performs a top-down DFS that skips
    /// empty subtrees and gaps between `byte_ranges` without allocating empty leaf buffers or
    /// filling `ExtentCache` slabs (`no_fill = true`). Empty images return `Ok(Vec::new())` in
    /// O(1).
    pub fn committed_non_hole_runs_in(
        &self,
        byte_ranges: &[Range<u64>],
    ) -> Result<Vec<Range<u64>>, Error> {
        if byte_ranges.is_empty() {
            return Ok(Vec::new());
        }
        let bs = self.block_size();
        let mut chunk_ranges: Vec<Range<u64>> = Vec::with_capacity(byte_ranges.len());
        for r in byte_ranges {
            if r.start >= r.end {
                continue;
            }
            let c_start = r.start / bs;
            let c_end = r.end.div_ceil(bs);
            match chunk_ranges.last_mut() {
                Some(last) if c_start <= last.end => last.end = last.end.max(c_end),
                _ => chunk_ranges.push(c_start..c_end),
            }
        }
        if chunk_ranges.is_empty() {
            return Ok(Vec::new());
        }
        let (snapshot, _pin) = self.pinned_root()?;
        let chunks = block_on(snapshot.non_hole_runs(&**self.device, &chunk_ranges))?;
        Ok(chunks
            .into_iter()
            .map(|c| c.start.saturating_mul(bs)..c.end.saturating_mul(bs))
            .collect())
    }

    /// Non-blocking fast path of [`BlockDevice::runs`]: uses `try_lock` on `self.committed` so it
    /// never blocks behind concurrent cold device I/O or flushes (review 387 finding 2329),
    /// returning `Ok(Some(extents))` only when `self.committed` is immediately available and every
    /// radix-tree node needed for `offset..offset + len` is already cached in memory, or `Ok(None)`
    /// otherwise.
    pub fn try_runs_cached(&self, offset: u64, len: u64) -> Result<Option<Extents>, Error> {
        let block_size = self.block_size();
        let chunks = run_chunks(offset, len, block_size, "the runs of")?;
        let Some(mut committed) = self.try_lock_committed()? else {
            return Ok(None);
        };
        let Some(runs) = committed.tree.try_runs_cached(chunks) else {
            return Ok(None);
        };
        Ok(Some(byte_runs(runs, block_size)))
    }

    /// Whether the last flush stored nothing in `range` of its bytes, as far as is known at once: with
    /// nothing read, nor waited for. False says only that something may be there, as of a block
    /// device that failed. It looks at whole subtrees, never at each block, so that a filesystem's
    /// trim may ask it of all its free space (board 20178).
    pub fn known_empty(&self, range: Range<u64>) -> bool {
        let block_size = self.block_size();
        let chunks = range.start / block_size..range.end.div_ceil(block_size);
        matches!(self.try_lock_committed(), Ok(Some(committed)) if committed.tree.known_empty(chunks))
    }

    /// Synchronous pinned variant of [`BlockDevice::runs`]: returns `(extents, tree_epoch, lease)`
    /// holding `active_runs += 1` so concurrent flushes cannot free any returned extent while the
    /// caller opens and places it (review 395 finding 2400).
    pub fn runs_pinned(
        self: &Arc<Self>,
        offset: u64,
        len: u64,
    ) -> Result<(Extents, u64, PinnedRuns), Error> {
        let block_size = self.block_size();
        let chunks = run_chunks(offset, len, block_size, "the runs of")?;
        let (cached_or_snapshot, epoch, lease) = {
            let mut committed = self.lock_committed()?;
            let epoch = self.tree_epoch.load(Ordering::Acquire);
            let lease = self.pin_owned();
            if let Some(runs) = committed.tree.try_runs_cached(chunks.clone()) {
                (Ok(runs), epoch, lease)
            } else {
                let snapshot = committed.tree.snapshot_tree_for(chunks.clone(), epoch);
                (Err(snapshot), epoch, lease)
            }
        };
        let runs = match cached_or_snapshot {
            Ok(runs) => runs,
            Err(snapshot) => {
                let (runs, loaded, _) =
                    block_on(snapshot.runs_checked(&**self.device, chunks, || true))?
                        .expect("unconditional runs_checked never cancels");
                self.try_merge_loaded(loaded);
                runs
            }
        };
        let extents = byte_runs(runs, block_size);
        Ok((extents, epoch, lease))
    }

    /// Non-blocking pinned variant of [`BlockDevice::try_runs_cached`]: returns `Ok(Some((extents,
    /// tree_epoch, lease)))` holding `active_runs += 1` so concurrent flushes cannot free any
    /// returned extent before the caller opens, maps, and installs it (review 393 #2381, review
    /// 395 #2399).
    pub fn try_runs_cached_pinned(
        self: &Arc<Self>,
        offset: u64,
        len: u64,
    ) -> Result<Option<(Extents, u64, PinnedRuns)>, Error> {
        let block_size = self.block_size();
        let chunks = run_chunks(offset, len, block_size, "the runs of")?;
        let Some(mut committed) = self.try_lock_committed()? else {
            return Ok(None);
        };
        let Some(runs) = committed.tree.try_runs_cached(chunks) else {
            return Ok(None);
        };
        let epoch = self.tree_epoch.load(Ordering::Acquire);
        let lease = self.pin_owned();
        let extents = byte_runs(runs, block_size);
        Ok(Some((extents, epoch, lease)))
    }

    /// Acquires a [`PinnedRuns`] lease without scanning runs, deferring reclamation of dying
    /// extents (`maybe_free_dying*`) until the lease is dropped (board 16110).
    pub fn pin_runs(self: &Arc<Self>) -> PinnedRuns {
        let _reclaim = self.acquire_run();
        PinnedRuns { _pin: ActiveRunsGuard(Arc::clone(self)) }
    }

    // Lookup callers release the reclaim lock before cloning, while pin_runs
    // keeps the lock until the owned pin is constructed.
    fn pin_owned(self: &Arc<Self>) -> PinnedRuns {
        drop(self.acquire_run());
        PinnedRuns { _pin: ActiveRunsGuard(Arc::clone(self)) }
    }

    fn acquire_run(&self) -> std::sync::MutexGuard<'_, ReclaimState> {
        let mut reclaim = self.reclaim();
        reclaim.active_runs = reclaim.active_runs.saturating_add(1);
        reclaim
    }

    fn pin(&self) -> ActiveRunsGuard<&Self> {
        drop(self.acquire_run());
        ActiveRunsGuard(self)
    }

    fn reclaim(&self) -> std::sync::MutexGuard<'_, ReclaimState> {
        self.reclaim.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns a snapshot of `reclaim.dying` when the batch has reached the reclamation threshold
    /// (ignoring `active_runs` so a caller holding a [`PinnedRuns`] lease can remap any mapped
    /// window ranges of those extents before dropping the lease and calling
    /// [`Self::reclaim_deferred_dying`]; board 16110). Returns an empty vector when below
    /// threshold, failed, or backed by an attached `Window`.
    pub fn ready_dying_extents(&self) -> Vec<ExtentId> {
        if self.window.is_some() {
            return Vec::new();
        }
        let reclaim = self.reclaim();
        if reclaim.failed
            || reclaim.dying.is_empty()
            || (!reclaim.list_present && reclaim.dying.len() < DYING_KEPT)
        {
            return Vec::new();
        }
        reclaim.dying.clone()
    }

    /// Returns a snapshot of every currently queued `reclaim.dying` extent regardless of the
    /// `DYING_KEPT` batch threshold (ignoring `active_runs` so a caller holding a [`PinnedRuns`]
    /// lease can privatize live mapped pages of every dying extent before releasing the lease,
    /// closing any race with a concurrent [`Self::reclaim_deferred_dying`] loop).
    pub fn dying_extents(&self) -> Vec<ExtentId> {
        if self.window.is_some() {
            return Vec::new();
        }
        let reclaim = self.reclaim();
        if reclaim.failed || reclaim.dying.is_empty() {
            return Vec::new();
        }
        reclaim.dying.clone()
    }

    /// Returns `true` when deferred dying extents are ready to reclaim off the demand critical
    /// path (`active_runs == 0` and dying count reached the free threshold; review 393 #2377).
    pub fn has_deferred_dying(&self) -> bool {
        if self.window.is_some() {
            return false;
        }
        let reclaim = self.reclaim();
        reclaim.active_runs == 0
            && !reclaim.failed
            && !reclaim.dying.is_empty()
            && (reclaim.list_present || reclaim.dying.len() >= DYING_KEPT)
    }

    /// Reclaims deferred dying extents in bounded 256-extent chunks while checking `cancel`
    /// between chunks, using O(log B) `freeing_batches` tracking so concurrent `commit_root`
    /// always includes in-flight batches and cancellation restores un-freed extents cleanly.
    /// Intended for background blocking threads off the latency-sensitive demand fault path
    /// (review 387 #2328, review 389 #2366, review 393 #2377).
    pub fn reclaim_deferred_dying(&self, cancel: &AtomicBool) {
        block_on(self.reclaim_deferred_dying_async(cancel));
    }

    /// Frees every dying extent, as [`Self::reclaim_deferred_dying`] does, and commits the frees
    /// to the extent device, those a flush made of its own accord among them, which the next flush
    /// would do otherwise: what the extents relocated were in is dropped so though nothing is
    /// written to the block device after ([`Self::relocate`]).
    ///
    /// Some may be left, with no error: extents pinned, or a flush staged. Then, as if it fails,
    /// [`Self::owes_frees`] says so, and it is to be tried again.
    pub fn free_dying(&self, cancel: &AtomicBool) -> Result<(), Error> {
        block_on(self.free_dying_async(cancel))
    }

    /// Async variant of [`Self::free_dying`].
    pub async fn free_dying_async(&self, cancel: &AtomicBool) -> Result<(), Error> {
        // Another's frees under way done, and none begun until these are committed.
        let turn = self.reclaiming.lock_async().await;
        self.reclaim_in_turn(&turn, cancel).await;
        // Locked, so that no flush is writing extents, which the commit would seal; nor has taken
        // what is dying for its root to name, to put it back.
        let inner = self.lock_async().await?;
        if inner.staged.is_some() {
            return Ok(()); // Its flush, soon, commits them; unless it fails.
        }
        if std::mem::take(&mut self.reclaim().frees_uncommitted) {
            let committed = self.device.flush().await;
            self.reclaim().frees_uncommitted |= committed.is_err();
            committed.context("committing the frees of what was relocated")?;
        }
        let mut reclaim = self.reclaim();
        // A block device with a window frees them as it is flushed.
        if self.window.is_some() || reclaim.dying.is_empty() {
            reclaim.relocation_owes_frees = false;
        }
        Ok(())
    }

    /// Whether extents a relocation left dying are not freed yet, or their frees not committed
    /// ([`Self::free_dying`]). Nothing else sees to that while nothing is written: the extent device
    /// is not at rest meanwhile.
    pub fn owes_frees(&self) -> bool {
        self.reclaim().relocation_owes_frees
    }

    /// Async variant of [`Self::reclaim_deferred_dying`].
    async fn reclaim_deferred_dying_async(&self, cancel: &AtomicBool) {
        let turn = self.reclaiming.lock_async().await;
        self.reclaim_in_turn(&turn, cancel).await;
    }

    /// [`Self::reclaim_deferred_dying`], `_turn` being the one of `self.reclaiming`.
    async fn reclaim_in_turn(&self, _turn: &HybridGuard<'_, ()>, cancel: &AtomicBool) {
        const CHUNK: usize = 256;
        if self.window.is_some() {
            return;
        }
        struct FreeingGuard<'a> {
            blocks: &'a BlockDevice,
            batch_id: u64,
            armed: bool,
        }
        impl Drop for FreeingGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    let mut reclaim = self.blocks.reclaim();
                    if let Some(batch) = reclaim.freeing_batches.remove(&self.batch_id) {
                        reclaim.dying.extend(batch);
                    }
                }
            }
        }
        loop {
            if cancel.load(Ordering::Acquire) {
                return;
            }
            let next_batch = {
                let mut reclaim = self.reclaim();
                if reclaim.active_runs > 0 || reclaim.failed || reclaim.dying.is_empty() {
                    return;
                }
                let take_n = reclaim.dying.len().min(CHUNK);
                let split_at = reclaim.dying.len() - take_n;
                let batch = reclaim.dying.split_off(split_at);
                let batch_id = reclaim.next_free_batch;
                reclaim.next_free_batch = reclaim.next_free_batch.wrapping_add(1);
                reclaim.freeing_batches.insert(batch_id, batch.clone());
                (batch_id, batch)
            };
            let (batch_id, batch) = next_batch;
            let mut free_guard = FreeingGuard { blocks: self, batch_id, armed: true };
            let t_free = crate::Timer::start();
            let failed = free(&**self.device, &batch).await;
            let free_ns = t_free.elapsed_ns();
            let had_failure = !failed.is_empty();
            {
                let mut reclaim = self.reclaim();
                reclaim.freeing_batches.remove(&batch_id);
                reclaim.frees_uncommitted = true;
                reclaim.dying.extend(failed);
                reclaim.async_free_ns = reclaim.async_free_ns.saturating_add(free_ns);
                free_guard.armed = false;
            }
            if had_failure {
                return;
            }
        }
    }

    /// Merges tree nodes loaded by an unlocked snapshot back into `self.committed` if
    /// `self.tree_epoch` has not changed (never touches `self.inner`, so nodes loaded during a
    /// concurrent flush are still cached immediately; review 387 #2327, review 389 #2352).
    fn try_merge_loaded(&self, loaded: crate::pages::LoadedNodes) {
        if loaded.is_empty() {
            return;
        }
        let mut committed = self.committed();
        if committed.failed.is_none()
            && !committed.closing
            && self.tree_epoch.load(Ordering::Acquire) == loaded.epoch
        {
            committed.tree.merge_loaded_nodes(loaded);
        }
    }

    /// Async, unlocked variant of [`BlockDevice::runs`]: snapshots the committed tree under
    /// `self.committed` (never blocking behind `self.inner` during cold flushes) and reads missing
    /// radix-tree nodes without holding any lock (board 15559, review 380 #2297/#2300, review 387
    /// #2326–2328, review 389 #2352, review 393 #2377).
    pub async fn runs_async(&self, offset: u64, len: u64) -> Result<Extents, Error> {
        Ok(self
            .runs_async_checked(offset, len, || true)
            .await?
            .expect("unconditional runs_async_checked never cancels")
            .0)
    }

    /// Variant of [`BlockDevice::runs_async`] that also returns the snapshot's `tree_epoch` and an
    /// owned [`PinnedRuns`] lease keeping `active_runs > 0` (even on cached-tree hits) until the
    /// caller finishes opening/reading/mapping the returned extents, so concurrent flushes cannot
    /// reclaim them mid-read (review 389 #2352/#2353/#2355, review 393 #2373/#2377).
    pub async fn runs_async_pinned(
        self: &Arc<Self>,
        offset: u64,
        len: u64,
    ) -> Result<(Extents, u64, PinnedRuns), Error> {
        let block_size = self.block_size();
        let chunks = run_chunks(offset, len, block_size, "the runs of")?;
        let (cached_or_snapshot, epoch, lease) = {
            let mut committed = self.lock_committed()?;
            let epoch = self.tree_epoch.load(Ordering::Acquire);
            let lease = self.pin_owned();
            if let Some(runs) = committed.tree.try_runs_cached(chunks.clone()) {
                (Ok(runs), epoch, lease)
            } else {
                let snapshot = committed.tree.snapshot_tree_for(chunks.clone(), epoch);
                (Err(snapshot), epoch, lease)
            }
        };
        let runs = match cached_or_snapshot {
            Ok(runs) => runs,
            Err(snapshot) => {
                let (runs, loaded, _) = snapshot
                    .runs_checked(&**self.device, chunks, || true)
                    .await?
                    .expect("unconditional runs_checked never cancels");
                self.try_merge_loaded(loaded);
                runs
            }
        };
        let extents = byte_runs(runs, block_size);
        Ok((extents, epoch, lease))
    }

    fn pinned_root(&self) -> Result<(crate::pages::TreeSnapshot, ActiveRunsGuard<&Self>), Error> {
        let committed = self.lock_committed()?;
        let epoch = self.tree_epoch.load(Ordering::Acquire);
        Ok((committed.tree.snapshot_tree_root(epoch), self.pin()))
    }

    /// A cache hit needs no pin. On a miss, pin under the same lock as the snapshot
    /// and keep it through the merge and conversion to byte ranges.
    async fn lookup_runs<T, Fut>(
        &self,
        offset: u64,
        len: u64,
        cached: T,
        load: impl FnOnce(crate::pages::TreeSnapshot, Range<u64>) -> Fut,
    ) -> Result<Option<(Extents, T)>, Error>
    where
        Fut: Future<Output = Result<Option<(Extents, crate::pages::LoadedNodes, T)>, Error>>,
    {
        let block_size = self.block_size();
        let chunks = run_chunks(offset, len, block_size, "the runs of")?;
        let (snapshot, _guard) = {
            let mut committed = self.lock_committed()?;
            if let Some(runs) = committed.tree.try_runs_cached(chunks.clone()) {
                return Ok(Some((byte_runs(runs, block_size), cached)));
            }
            let epoch = self.tree_epoch.load(Ordering::Acquire);
            (committed.tree.snapshot_tree_for(chunks.clone(), epoch), self.pin())
        };
        let Some((runs, loaded, extra)) = load(snapshot, chunks).await? else {
            return Ok(None);
        };
        self.try_merge_loaded(loaded);
        Ok(Some((byte_runs(runs, block_size), extra)))
    }

    /// Variant of [`BlockDevice::runs_async`] that checks `should_continue` before each radix-tree
    /// level read and returns `Ok(None)` if aborted early, or `Ok(Some((extents, tree_blocks_read)))`.
    pub async fn runs_async_checked(
        &self,
        offset: u64,
        len: u64,
        should_continue: impl FnMut() -> bool,
    ) -> Result<Option<(Extents, usize)>, Error> {
        self.lookup_runs(offset, len, 0, move |snapshot, chunks| {
            snapshot.runs_checked(&**self.device, chunks, should_continue)
        })
        .await
    }

    /// Variant of [`BlockDevice::runs_async`] that delegates each cold radix-tree node-block read
    /// to `read_node(extent, offset, block_size)` so speculative callers (lookahead) can enforce
    /// the exact same byte/part budget, credit guards, halt checks, and no-promotion policy on
    /// metadata as on data (review 389 finding 2357).
    pub async fn runs_async_with<F, Fut>(
        &self,
        offset: u64,
        len: u64,
        read_node: F,
    ) -> Result<Option<Extents>, Error>
    where
        F: FnMut(ExtentId, u64, usize) -> Fut,
        Fut: std::future::Future<Output = Result<Option<Box<[u8]>>, Error>>,
    {
        let result = self
            .lookup_runs(offset, len, (), |snapshot, chunks| async move {
                Ok(snapshot
                    .runs_with(chunks, read_node)
                    .await?
                    .map(|(runs, loaded)| (runs, loaded, ())))
            })
            .await?;
        Ok(result.map(|(runs, ())| runs))
    }

    /// Non-blocking radix-tree metadata pre-warmer (board 15654): snapshots the committed tree
    /// root, releases `self.inner`, and walks non-hole tree nodes up to `max_leaves` (capped at
    /// `MAX_CACHED_NODES / 2`) using `read_node(extent, offset, block_size)`. Callers return
    /// `Ok(None)` when a block is not already resident in memory so warming triggers zero I/O,
    /// and any loaded nodes are merged back only if `tree_epoch` is unchanged.
    pub async fn warm_tree_async_with<F, Fut>(
        &self,
        max_leaves: usize,
        should_continue: impl FnMut() -> bool,
        read_node: F,
    ) -> Result<usize, Error>
    where
        F: FnMut(ExtentId, u64, usize) -> Fut,
        Fut: std::future::Future<Output = Result<Option<Box<[u8]>>, Error>>,
    {
        let cap = max_leaves.min(crate::pages::MAX_CACHED_NODES / 2);
        if cap == 0 {
            return Ok(0);
        }
        let (snapshot, _guard) = self.pinned_root()?;
        let (loaded, count) = snapshot.warm_with(cap, should_continue, read_node).await?;
        self.try_merge_loaded(loaded);
        Ok(count)
    }

    /// Parallel BFS variant of [`BlockDevice::warm_tree_async_with`] that reads missing radix-tree
    /// nodes directly from `self.device` concurrently per level up to `READS_IN_FLIGHT`, bounded
    /// by `max_leaves` (capped at `MAX_CACHED_NODES / 2`), and merges loaded nodes back if the
    /// tree epoch has not changed (board 16874).
    pub async fn warm_tree_async(
        &self,
        max_leaves: usize,
        should_continue: impl Fn() -> bool,
    ) -> Result<usize, Error> {
        let cap = max_leaves.min(crate::pages::MAX_CACHED_NODES / 2);
        if cap == 0 || !should_continue() {
            return Ok(0);
        }
        let (snapshot, _guard) = self.pinned_root()?;
        let (loaded, count) = snapshot.warm_device(&**self.device, cap, should_continue).await?;
        self.try_merge_loaded(loaded);
        Ok(count)
    }

    /// Resolves logical byte ranges (`byte_ranges`, in boot order) to their current backing
    /// `(ExtentId, byte_offset, byte_len)` runs without holding `self.inner` across I/O, loading
    /// any missing radix-tree nodes along those paths in parallel per level and merging them back
    /// into the tree cache if the epoch has not changed.
    pub async fn resolve_extents_async(
        &self,
        byte_ranges: &[(u64, u64)],
        should_continue: impl Fn() -> bool,
    ) -> Result<Vec<(ExtentId, u64, u64)>, Error> {
        if byte_ranges.is_empty() || !should_continue() {
            return Ok(Vec::new());
        }
        let block_size = self.block_size();
        let chunk_ranges: Vec<Range<u64>> = byte_ranges
            .iter()
            .filter_map(|&(offset, len)| {
                if len == 0 {
                    return None;
                }
                let end = offset.saturating_add(len);
                let start_block = offset / block_size;
                let end_block = end.saturating_add(block_size - 1) / block_size;
                (start_block < end_block).then_some(start_block..end_block)
            })
            .collect();
        if chunk_ranges.is_empty() {
            return Ok(Vec::new());
        }
        let (snapshot, _guard) = self.pinned_root()?;
        let cap = crate::pages::MAX_CACHED_NODES / 2;
        let (resolved, loaded) =
            snapshot.resolve_ranges(&**self.device, &chunk_ranges, cap, should_continue).await?;
        self.try_merge_loaded(loaded);
        Ok(resolved)
    }

    /// Coarse populated/hole summary of `offset..offset + len` (whole blocks), reading at most
    /// the radix tree's single top node (zero reads for an empty image; board 15224).
    ///
    /// Every `(range, false)` entry is guaranteed to be all holes.
    pub fn populated_ranges(
        &self,
        offset: u64,
        len: u64,
    ) -> Result<Vec<(Range<u64>, bool)>, Error> {
        let block_size = self.block_size();
        let chunks = run_chunks(offset, len, block_size, "the populated ranges of")?;
        let mut inner = self.lock()?;
        let ranges = block_on(inner.pages.populated_ranges(&**self.device, chunks))?;
        Ok(byte_runs(ranges, block_size))
    }

    /// Discards the `len` bytes at `offset`, whole blocks: they read as zeros, and the next flush
    /// stores nothing for them (TASK-456.2).
    pub fn discard(&self, offset: u64, len: u64) -> Result<(), Error> {
        self.discard_inner(offset, len, None)
    }

    /// Like [`BlockDevice::discard`], returning [`Cancelled`] before mutating in-memory state if
    /// `cancel` is set while walking cold radix-tree nodes (board 18707).
    pub fn discard_cancellable(
        &self,
        offset: u64,
        len: u64,
        cancel: &AtomicBool,
    ) -> Result<(), Error> {
        self.discard_inner(offset, len, Some(cancel))
    }

    fn discard_inner(
        &self,
        offset: u64,
        len: u64,
        cancel: Option<&AtomicBool>,
    ) -> Result<(), Error> {
        ensure!(!self.read_only, "block device is read-only");
        let block_size = self.block_size();
        whole_blocks(offset, len, block_size, "discarding")?;
        let mut inner = self.lock()?;
        self.sync_warm_nodes(&mut inner);
        // Synchronous discard still computes the end after locking (board 17923).
        let chunks = offset / block_size..(offset + len) / block_size;
        block_on(inner.pages.discard_cancellable(&**self.device, chunks, cancel))
    }

    /// Zeroes whole aligned blocks at `offset..offset + len` without allocating space for blocks
    /// that are already sparse holes, while writing zero pages to already-allocated blocks so
    /// small zero overwrites stay on the v3 delta journal instead of forcing a full radix-tree
    /// checkpoint (review 1031 #5658).
    pub fn write_zeros_preserving_holes(&self, offset: u64, len: u64) -> Result<(), Error> {
        ensure!(!self.read_only, "block device is read-only");
        let block_size = self.block_size();
        whole_blocks(offset, len, block_size, "zeroing")?;
        let end = offset
            .checked_add(len)
            .ok_or_else(|| anyhow::anyhow!("zero range {offset} + {len} overflows u64"))?;
        let mut inner = self.lock()?;
        self.sync_warm_nodes(&mut inner);
        let chunks = offset / block_size..end / block_size;
        block_on(inner.pages.write_zeros_preserving_holes(&**self.device, chunks))
    }

    /// Async variant of [`BlockDevice::discard`] (board 15939).
    pub async fn discard_async(&self, offset: u64, len: u64) -> Result<(), Error> {
        ensure!(!self.read_only, "block device is read-only");
        let block_size = self.block_size();
        whole_blocks(offset, len, block_size, "discarding")?;
        let end = offset
            .checked_add(len)
            .ok_or_else(|| anyhow::anyhow!("discard range {offset} + {len} overflows u64"))?;
        let mut inner = self.lock_async().await?;
        self.sync_warm_nodes(&mut inner);
        let chunks = offset / block_size..end / block_size;
        inner.pages.discard(&**self.device, chunks).await
    }

    /// Zeroes `len` bytes at `offset` asynchronously, punching whole aligned blocks as sparse
    /// holes (storing nothing on flush) and writing zeros to any partial leading/trailing blocks,
    /// growing the contents if `offset + len` extends past `size` (board 15939).
    pub async fn write_zeroes_async(&self, offset: u64, len: u64) -> Result<(), Error> {
        ensure!(!self.read_only, "block device is read-only");
        if len == 0 {
            return Ok(());
        }
        let end = offset
            .checked_add(len)
            .ok_or_else(|| anyhow::anyhow!("write_zeroes range {offset} + {len} overflows u64"))?;
        let block_size = self.block_size();
        let mut inner = self.lock_async().await?;
        if end > inner.pages.size() {
            inner.pages.resize(&**self.device, end).await?;
        }
        let first_full = offset.next_multiple_of(block_size);
        let last_full = (end / block_size) * block_size;
        if first_full < last_full {
            if offset < first_full {
                let zeros = vec![0u8; (first_full - offset) as usize];
                inner.pages.write(&**self.device, offset, &zeros).await?;
            }
            let chunks = first_full / block_size..last_full / block_size;
            inner.pages.discard(&**self.device, chunks).await?;
            if last_full < end {
                let zeros = vec![0u8; (end - last_full) as usize];
                inner.pages.write(&**self.device, last_full, &zeros).await?;
            }
        } else {
            let zeros = vec![0u8; len as usize];
            inner.pages.write(&**self.device, offset, &zeros).await?;
        }
        Ok(())
    }

    /// Makes the contents `size` bytes: what was past it, if they were longer, is gone, and reads
    /// as zeros if they grow again.
    pub fn resize(&self, size: u64) -> Result<(), Error> {
        ensure!(!self.read_only, "block device is read-only");
        let mut inner = self.lock()?;
        block_on(inner.pages.resize(&**self.device, size))
    }

    /// Async variant of [`BlockDevice::resize`].
    #[cfg(madsim)]
    pub async fn resize_async(&self, size: u64) -> Result<(), Error> {
        ensure!(!self.read_only, "block device is read-only");
        let mut inner = self.lock_async().await?;
        inner.pages.resize(&**self.device, size).await
    }

    /// The contents' bytes, as written.
    pub fn size(&self) -> Result<u64, Error> {
        Ok(self.lock()?.pages.size())
    }

    /// Whether `self`'s committed image is a pure size growth of `source`'s committed image:
    /// `self.size() > source.size() > 0`, every byte in `0..source.size()` matches `source`, and
    /// every byte in `source.size()..self.size()` is zero (board 14805, review 421 #2619, review
    /// 423 #2629).
    pub fn is_grown_from(
        &self,
        source: &BlockDevice,
        prune_equal_refs: bool,
    ) -> Result<bool, Error> {
        if std::ptr::eq(self, source) {
            return Ok(false);
        }
        let dst = self.lock()?;
        let src = source.lock()?;
        block_on(dst.pages.is_grown_from(
            &**self.device,
            &src.pages,
            &**source.device,
            prune_equal_refs,
        ))
    }

    /// Cumulative timing breakdown of [`BlockDevice::flush`] calls.
    pub fn flush_stats(&self) -> FlushStats {
        let mut stats = self.inner.lock_sync().flush_stats;
        let async_free_ns = self.reclaim().async_free_ns;
        stats.free_ns = stats.free_ns.saturating_add(async_free_ns);
        stats
    }

    /// Non-blocking variant of [`BlockDevice::flush_stats`]: returns `None` if `self.inner` is
    /// currently held by another thread (e.g. an active flush on a shared `BlockDevice`), avoiding
    /// blocking `Drop` paths solely to log telemetry.
    pub fn try_flush_stats(&self) -> Option<FlushStats> {
        let mut stats = self.inner.try_lock()?.flush_stats;
        let async_free_ns = self.reclaim().async_free_ns;
        stats.free_ns = stats.free_ns.saturating_add(async_free_ns);
        Some(stats)
    }

    /// Sets the sparse-extent compaction denominator: an extent is scheduled for compaction on the
    /// next commit when `live * denom < blocks` (default 2 = < 50% live; F_DISK raises this to 8 =
    /// < 12.5% live to cut compaction read-back churn, board 15418).
    pub fn set_sparse_denom(&self, denom: u64) {
        let mut inner = self.inner.lock_sync();
        let denom = denom.max(2);
        inner.sparse_denom = denom;
        inner.pages.set_sparse_denom(denom);
        if let Some(staged) = &mut inner.staged {
            staged.committed.set_sparse_denom(denom);
        }
    }

    /// Bounds the number of committed radix-tree nodes cached in memory for this device.
    /// Useful for read-mostly/forked VM memory cells that fault each leaf node once into a
    /// Firecracker VMA and would otherwise duplicate megabytes of immutable base snapshot tree
    /// nodes across hundreds of sibling VMs.
    pub fn set_max_cached_nodes(&self, max_nodes: usize) {
        let mut inner = self.inner.lock_sync();
        inner.max_cached_nodes = max_nodes;
        let clear_pages = self.window.is_none();
        let retired = {
            let mut committed = self.committed();
            committed.tree.set_max_nodes(max_nodes);
            if inner.staged.is_none() {
                let retired = committed.tree.absorb_and_prune_pages(&mut inner.pages, clear_pages);
                inner.synced_merge_gen = if clear_pages {
                    committed.tree.merge_gen().wrapping_sub(1)
                } else {
                    committed.tree.merge_gen()
                };
                Some(retired)
            } else {
                None
            }
        };
        if let Some(retired) = retired {
            inner.pages.recycle_nodes(retired);
        }
        inner.pages.set_max_nodes(max_nodes);
        if let Some(staged) = &mut inner.staged {
            staged.committed.set_max_nodes(max_nodes);
        }
    }

    /// Attaches a daemon-scoped [`crate::MemoryTracker`] so this device's `dirty_buf`,
    /// `plan_data`, and `plan_owners` heap allocations are counted by the memory governor and
    /// proactively shrunk under memory pressure.
    pub fn attach_memory_tracker(self: &Arc<Self>, tracker: Arc<crate::MemoryTracker>) {
        tracker.register(self);
        let mut inner = self.inner.lock_sync();
        inner.pages.set_memory_tracker(Some(Arc::clone(&tracker)));
        if let Some(staged) = &mut inner.staged {
            staged.committed.set_memory_tracker(Some(Arc::clone(&tracker)));
        }
        inner.memory = Some(tracker);
    }

    /// Releases idle reusable heap buffers (`plan_data`, `plan_owners`, and when clean `dirty_buf`)
    /// back to the allocator without blocking behind an active I/O flush.
    pub fn shrink_idle_buffers(&self) {
        let Some(mut inner) = self.inner.try_lock() else {
            return;
        };
        inner.pages.shrink_idle_buffers();
        if let Some(staged) = &mut inner.staged {
            staged.committed.shrink_idle_buffers();
        }
    }

    /// Writes uncommitted changes to extents on the extent device without committing a new root,
    /// bounding dirty in-memory state across multi-chunk operations while keeping a single atomic
    /// commit boundary at the next [`BlockDevice::flush`] (board 15220).
    ///
    /// Call [`BlockDevice::abort_staged`] on error before [`BlockDevice::flush`] to free staged
    /// extents and restore the in-memory view to the last committed root; on a crash before
    /// `flush()`, reopening leaves the previously committed root intact and frees staged extents as
    /// orphans.
    pub fn stage(&self) -> Result<(), Error> {
        block_on(self.stage_async())
    }

    /// Async variant of [`BlockDevice::stage`] for chunked atomic commits (review 514 #3288).
    pub async fn stage_async(&self) -> Result<(), Error> {
        ensure!(!self.read_only, "block device is read-only");
        ensure!(self.window.is_none(), "cannot stage changes on a mapped block device");
        let mut inner = self.lock_async().await?;
        let inner = &mut *inner;
        if !inner.pages.changed() {
            return Ok(());
        }
        self.sync_warm_nodes(inner);
        let device = &**self.device;
        let base_minted = inner.staged.as_ref().map_or(inner.mint, |staged| staged.base_minted);
        let mut new_committed = if inner.staged.is_none() {
            let base_root = inner.pages.root();
            let base_journal = inner.pages.journal();
            let mut committed = Pages::open(
                device.block_size() as usize,
                &base_root,
                &base_journal,
                Some(device.cell()),
            )
            .context("snapshotting committed tree before staging")?;
            committed.set_sparse_denom(inner.sparse_denom);
            committed.set_max_nodes(inner.max_cached_nodes);
            committed.set_memory_tracker(inner.memory.clone());
            Some(committed)
        } else {
            None
        };
        let (cell, mut next) = (device.cell(), inner.mint);
        let mint = || mint_extent(cell, &mut next);
        let plan = inner.pages.plan(device, mint, self.options.max_extent_blocks).await?;
        if !device.supports_exact_orphan_scan() {
            ensure!(
                next.saturating_sub(base_minted) <= MAX_STAGED_SPAN,
                "staged batch exceeds orphan-recovery span of {MAX_STAGED_SPAN} extents"
            );
        }
        // What it minted is spent, whatever came of it.
        inner.mint = next;
        if let Err(error) = plan.write(device, None).await {
            let error = match error {
                Failure::Writing(err) | Failure::Committing(err) => err,
            };
            let wrote: Vec<_> = plan.extents().collect();
            let failed = free(device, &wrote).await;
            if let Some(staged) = &mut inner.staged {
                staged.extents.extend(failed.iter().copied());
            }
            if !failed.is_empty() {
                self.reclaim().dying.extend(failed);
            }
            return Err(error.context("staging the block device"));
        }
        let staged = inner.staged.get_or_insert_with(|| Staged {
            committed: new_committed.take().expect("initialized when staged was None"),
            base_minted,
            extents: BTreeSet::new(),
            dead: Vec::new(),
        });
        staged.extents.extend(plan.extents());
        // Extents minted during this staged batch were never referenced by `staged.committed`
        // and can be freed as soon as a later stage replaces them — unless an unlocked `runs_async`
        // or `read_unlocked_async` snapshot may still be traversing them, in which case defer them
        // until `flush()` or `abort_staged()` (review 387 finding 2326).
        let active_runs = self.reclaim().active_runs;
        let mut free_now = Vec::new();
        for extent in &plan.dead {
            if active_runs == 0 && staged.extents.remove(extent) {
                free_now.push(*extent);
            } else {
                staged.dead.push(*extent);
            }
        }
        if !free_now.is_empty() {
            let failed = free(device, &free_now).await;
            staged.extents.extend(failed.iter().copied());
            staged.dead.extend(failed);
        }
        inner.pages.apply(plan);
        // Do not bump `tree_epoch`: `committed_pages()` (served to `runs*`, `warm_tree*`, and
        // `resolve_extents_async`) stays pinned to `staged.committed` until `flush()` commits and
        // seals the staged extents (board 16700).
        Ok(())
    }

    /// Discards uncommitted writes and staged batches ([`BlockDevice::stage`]), freeing extents
    /// written by staged batches and restoring the in-memory view to the last committed root
    /// (board 15220). Refused if a root commit already failed with uncertain durability.
    pub fn abort_staged(&self) -> Result<(), Error> {
        block_on(self.abort_staged_async())
    }

    /// Async variant of [`BlockDevice::abort_staged`] (review 514 #3261, #3288).
    pub async fn abort_staged_async(&self) -> Result<(), Error> {
        ensure!(!self.read_only, "block device is read-only");
        ensure!(self.window.is_none(), "cannot abort staged changes on a mapped block device");
        let mut inner = self.lock_async().await?;
        let inner = &mut *inner;
        let device = &**self.device;
        let block_size = device.block_size() as usize;
        if let Some(staged) = inner.staged.take() {
            let extents: Vec<_> = staged.extents.into_iter().collect();
            if !extents.is_empty() {
                let active_runs = self.reclaim().active_runs;
                if active_runs > 0 {
                    // Defer freeing while an unlocked `runs_async` snapshot may still be reading
                    // staged tree nodes (review 387 finding 2326).
                    self.reclaim().dying.extend(extents);
                } else {
                    let failed = free(device, &extents).await;
                    if !failed.is_empty() {
                        self.reclaim().dying.extend(failed);
                    }
                    // Flushing freed staged extents is best-effort so rollback still restores the
                    // committed in-memory view during a transient disk error: any uncommitted frees
                    // either land on the next `flush()` or are reclaimed by `Self::recover`'s
                    // orphan scan on reopen (exact via `live_extents_since` on daemon cells;
                    // bounded to `MAX_STAGED_SPAN` by `stage_async` otherwise; board 18781).
                    if let Err(err) = device.flush().await {
                        log::warn!("block_device: flushing aborted staged frees: {err:#}");
                    }
                }
            }
            inner.pages = staged.committed;
            inner.pages.set_sparse_denom(inner.sparse_denom);
            inner.pages.set_max_nodes(inner.max_cached_nodes);
            inner.pages.set_memory_tracker(inner.memory.clone());
            let committed = self.committed();
            if self.window.is_some() {
                committed.tree.seed_into_pages(&mut inner.pages);
                inner.synced_merge_gen = committed.tree.merge_gen();
            } else {
                inner.synced_merge_gen = committed.tree.merge_gen().wrapping_sub(1);
            }
            self.tree_epoch.fetch_add(1, Ordering::Release);
        } else if inner.pages.changed() {
            let base_root = inner.pages.root();
            let base_journal = inner.pages.journal();
            inner.pages =
                Pages::open(block_size, &base_root, &base_journal, Some(device.cell()))
                    .context("restoring the committed tree after aborting uncommitted changes")?;
            inner.pages.set_sparse_denom(inner.sparse_denom);
            inner.pages.set_max_nodes(inner.max_cached_nodes);
            inner.pages.set_memory_tracker(inner.memory.clone());
            let committed = self.committed();
            if self.window.is_some() {
                committed.tree.seed_into_pages(&mut inner.pages);
                inner.synced_merge_gen = committed.tree.merge_gen();
            } else {
                inner.synced_merge_gen = committed.tree.merge_gen().wrapping_sub(1);
            }
            self.tree_epoch.fetch_add(1, Ordering::Release);
        }
        inner.rollbacks += 1;
        Ok(())
    }

    /// Commits what changed since the last flush (including any batches written via
    /// [`BlockDevice::stage`]), durably, under a single root commit: nothing if nothing did.
    pub fn flush(&self) -> Result<(), Error> {
        self.flush_inner_sync(Flush::default())
    }

    /// Like [`BlockDevice::flush`], returning [`Cancelled`] before committing the new root if
    /// `cancel` becomes true while planning (e.g. an unacknowledged synchronous commit whose VM
    /// process exited; board 18707). Callers should roll back uncommitted changes via
    /// [`BlockDevice::abort_staged`].
    pub fn flush_cancellable(&self, cancel: &AtomicBool) -> Result<(), Error> {
        self.flush_inner_sync(Flush { cancel: Some(cancel), ..Flush::default() })
    }

    /// Like [`BlockDevice::flush`], invoking `on_durable` as soon as the underlying extent device
    /// satisfies its configured commit barrier for the new root (WAL-durable on `Fsync::Wal`,
    /// ordered and within upload lag on `Fsync::Ordered`, while `self.inner` is still locked),
    /// before local writeback, in-memory tree/journal apply, and dying-extent reclamation finish
    /// (review 1031 #5660).
    pub fn flush_with_post_commit(
        &self,
        on_durable: impl FnOnce() + extent_device::DeviceSend,
    ) -> Result<(), Error> {
        let mut on_durable = Some(on_durable);
        let mut cb = || {
            if let Some(f) = on_durable.take() {
                f();
            }
        };
        self.flush_inner_sync(Flush { on_durable: Some(&mut cb), ..Flush::default() })
    }

    /// Async variant of [`BlockDevice::flush`] for non-blocking executors (`wasm32`, board 15939).
    pub async fn flush_async(&self) -> Result<(), Error> {
        self.flush_inner_async(Flush::default()).await
    }

    /// Like [`BlockDevice::flush`], atomically committing a new cell `capacity` alongside the new
    /// block-device root in the same extent-store commit (board 15661, hotbed review 429 #2689).
    pub fn flush_with_capacity(&self, capacity: u64) -> Result<(), Error> {
        self.flush_inner_sync(Flush { capacity: Some(capacity), ..Flush::default() })
    }

    /// Async variant of [`BlockDevice::flush_with_capacity`].
    #[cfg(madsim)]
    pub async fn flush_with_capacity_async(&self, capacity: u64) -> Result<(), Error> {
        self.flush_inner_async(Flush { capacity: Some(capacity), ..Flush::default() }).await
    }

    fn flush_inner_sync(&self, flush: Flush<'_>) -> Result<(), Error> {
        ensure!(!self.read_only, "block device is read-only");
        let mut inner = self.lock()?;
        self.flush_locked_sync(&mut inner, flush)?;
        Ok(())
    }

    /// Flushes: the bytes of the extents it wrote, or none if there was nothing to flush.
    fn flush_locked_sync(&self, inner: &mut Inner, flush: Flush<'_>) -> Result<Option<u64>, Error> {
        let Some(written) = block_on(self.flush_commit_async(inner, flush))? else {
            return Ok(None);
        };
        // Run `window.map` outside `block_on` so sync `Window` implementations that call
        // `block_on` (such as `testing::TestWindow`) never re-enter `LocalPool`.
        if self.flush_needs_refresh(inner) {
            self.refresh(inner);
        }
        self.maybe_free_dying(inner);
        Ok(Some(written))
    }

    async fn flush_inner_async(&self, flush: Flush<'_>) -> Result<(), Error> {
        ensure!(!self.read_only, "block device is read-only");
        ensure!(
            self.window.is_none(),
            "async block_device operations do not support synchronous mapped windows"
        );
        let mut inner = self.lock_async().await?;
        self.flush_commit_async(&mut inner, flush).await?;
        Ok(())
    }

    /// `extents`, extents of the device's cell and their bytes, to be emptied
    /// ([`BlockDevice::relocate`]): nothing of them read yet.
    pub fn relocating(&self, extents: Vec<(ExtentId, u64)>) -> Relocating {
        Relocating::new(extents, self.block_size() as usize)
    }

    /// Reads what [`BlockDevice::relocate`] found `relocating` to lack ([`Relocated::Unread`]).
    ///
    /// Nothing is locked meanwhile, as it may take the bucket, and it may be dropped.
    /// [`BlockDevice::close`] refuses while it runs, as it does with extents pinned.
    pub async fn read_relocating(&self, relocating: &mut Relocating) -> Result<(), Error> {
        let (tree, _pin) = self.pinned_root()?;
        relocating.read(&**self.device, tree).await
    }

    /// Empties what is `relocating`: writes the live blocks again in a flush of its own, which
    /// leaves the extents dying, whatever share of them is live. Then [`BlockDevice::free_dying`]
    /// frees them; but of a block device with a window, whose flushes free them, a batch at a time.
    ///
    /// It reads nothing of the extent device for that, but says that something is unread; unless it
    /// was tried many times over, with flushes between that each took something more.
    pub fn relocate(
        &self,
        mut relocating: Relocating,
        unflushed: Unflushed,
    ) -> Result<Relocated, Error> {
        let mut inner = self.lock()?;
        if self.is_busy(&inner, unflushed)? {
            return Ok(Relocated::Busy(relocating));
        }
        self.owe_frees();
        self.flush_locked_sync(&mut inner, Flush::default())?;
        self.plan_relocating(&inner, &mut relocating);
        let flush = Flush { relocating: Some(&mut relocating), ..Flush::default() };
        let flushed = self.flush_locked_sync(&mut inner, flush);
        Self::relocated(&mut inner, relocating, flushed)
    }

    /// Async variant of [`BlockDevice::relocate`]. Not to be dropped before it is done: a flush
    /// dropped fails the block device.
    pub async fn relocate_async(
        &self,
        mut relocating: Relocating,
        unflushed: Unflushed,
    ) -> Result<Relocated, Error> {
        ensure!(
            self.window.is_none(),
            "async block_device operations do not support synchronous mapped windows"
        );
        let mut inner = self.lock_async().await?;
        if self.is_busy(&inner, unflushed)? {
            return Ok(Relocated::Busy(relocating));
        }
        self.owe_frees();
        self.flush_commit_async(&mut inner, Flush::default()).await?;
        self.plan_relocating(&inner, &mut relocating);
        let flush = Flush { relocating: Some(&mut relocating), ..Flush::default() };
        let flushed = self.flush_commit_async(&mut inner, flush).await;
        Self::relocated(&mut inner, relocating, flushed)
    }

    /// A relocation is about to flush: whatever comes of that, as a flush that fails frees what it
    /// wrote, and of the first too, of what its user had not flushed ([`Self::owes_frees`]).
    fn owe_frees(&self) {
        self.reclaim().relocation_owes_frees = true;
    }

    /// Gets what is `relocating` ready for a flush of the contents as they are.
    fn plan_relocating(&self, inner: &Inner, relocating: &mut Relocating) {
        // Dying already, a list of them among them: freed soon, nothing live in them.
        let mut dying: BTreeSet<ExtentId> =
            inner.dying_lists.iter().copied().chain(inner.list).collect();
        {
            let reclaim = self.reclaim();
            dying.extend(reclaim.dying.iter().chain(reclaim.freeing_batches.values().flatten()));
        }
        relocating.plan_from(&dying, inner.rollbacks, inner.memory.as_ref());
    }

    /// What came of the flush that was to empty what is `relocating`.
    fn relocated(
        inner: &mut Inner,
        relocating: Relocating,
        flushed: Result<Option<u64>, Error>,
    ) -> Result<Relocated, Error> {
        // It may have applied nothing, and be tried no more: the nodes and the owners its plan read
        // are no more to it than others.
        inner.pages.trim_caches();
        match flushed {
            Ok(written) => Ok(Relocated::Emptied(written.unwrap_or(0))),
            Err(error) if error.is::<Unread>() => Ok(Relocated::Unread(relocating)),
            Err(error) => Err(error),
        }
    }

    /// Whether a flush now would commit what `unflushed` says it is not to.
    fn is_busy(&self, inner: &Inner, unflushed: Unflushed) -> Result<bool, Error> {
        // Closed since what relocates read what it does.
        drop(self.lock_committed()?);
        Ok(inner.staged.is_some() || (unflushed == Unflushed::Wait && inner.pages.changed()))
    }

    fn flush_needs_refresh(&self, inner: &Inner) -> bool {
        let dying_ready = {
            let reclaim = self.reclaim();
            reclaim.list_present || reclaim.dying.len() >= DYING_KEPT
        };
        inner.pages.stale_chunks() >= REMAP_BATCH
            || (self.window.is_some()
                && inner.fetches == 0
                && dying_ready
                && (inner.pages.stale_chunks() > 0 || !inner.stale_phys.is_empty()))
    }

    /// Commits what changed, and what `flush` asks for besides: the bytes of the extents it wrote,
    /// or none if there was nothing to commit.
    async fn flush_commit_async(
        &self,
        inner: &mut Inner,
        flush: Flush<'_>,
    ) -> Result<Option<u64>, Error> {
        let Flush { capacity, mut on_durable, cancel, relocating } = flush;
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(Cancelled.into());
        }
        // Reclaim any dying batch deferred while earlier `runs_async` snapshots were active
        // before returning early on a clean flush or checking `MAX_LISTED` (review 387 #2328).
        self.maybe_free_dying_async(inner).await;
        let changed = inner.pages.changed();
        if !changed && inner.staged.is_none() && capacity.is_none() && relocating.is_none() {
            if let Some(cb) = on_durable.take() {
                cb();
            }
            return Ok(None);
        }
        let device = &**self.device;
        let emptying = match relocating {
            Some(relocating) => {
                self.sync_warm_nodes(inner);
                let emptying = inner.pages.emptying(device, relocating).await?;
                if emptying.is_none() {
                    return Ok(None);
                }
                emptying
            }
            None => None,
        };
        let t_plan = crate::Timer::start();
        let mut applied_journal = false;
        let mut written = 0;
        if !changed && inner.staged.is_none() && emptying.is_none() {
            // Capacity-only commit on an otherwise clean device: preserve both the committed
            // radix tree and any committed delta journal without writing new extents (review 452
            // #2892).
            let empty = inner.pages.empty_plan();
            inner.flush_stats.flushes += 1;
            let pending = self
                .commit_root_inner_async(
                    inner,
                    &[],
                    CommitPayload::Tree { plan: &empty, capacity, preserve_journal: true },
                    None,
                )
                .await
                .context("flushing the block device")?;
            self.install_pending_dying(inner, pending);
            if let Some(cb) = on_durable.take() {
                cb();
            }
            applied_journal = true;
        } else if changed && inner.staged.is_none() && capacity.is_none() && emptying.is_none() {
            let (cell, mut next) = (device.cell(), inner.mint);
            let mint = || mint_extent(cell, &mut next);
            let jplan = inner.pages.plan_journal(mint, self.options.max_extent_blocks);
            inner.mint = next;
            if let Some(jplan) = jplan? {
                let plan_ns = t_plan.elapsed_ns();
                inner.flush_stats.flushes += 1;
                inner.flush_stats.journal_flushes += 1;
                inner.flush_stats.plan_rest_ns += plan_ns;
                let pending = self
                    .commit_journal_root_async(inner, &jplan, on_durable.take())
                    .await
                    .context("flushing the block device")?;
                written = pending.written;
                let t_apply = crate::Timer::start();
                inner.pages.apply_journal(jplan);
                let clear_pages = self.window.is_none();
                let retired = {
                    let mut committed = self.committed();
                    committed.tree.apply_journal_overlay(inner.pages.journal_overlay());
                    let retired =
                        committed.tree.absorb_and_prune_pages(&mut inner.pages, clear_pages);
                    inner.synced_merge_gen = if clear_pages {
                        committed.tree.merge_gen().wrapping_sub(1)
                    } else {
                        committed.tree.merge_gen()
                    };
                    self.tree_epoch.fetch_add(1, Ordering::Release);
                    retired
                };
                inner.pages.recycle_nodes(retired);
                self.install_pending_dying(inner, pending);
                inner.flush_stats.apply_ns += t_apply.elapsed_ns();
                applied_journal = true;
            }
        }
        if !applied_journal {
            self.sync_warm_nodes(inner);
            let planned =
                changed || emptying.is_some() || !inner.pages.journal_entries().is_empty();
            let mut plan = if planned {
                let (cell, mut next) = (device.cell(), inner.mint);
                let mint = || mint_extent(cell, &mut next);
                let plan = inner
                    .pages
                    .plan_cancellable(
                        emptying.as_ref().map_or(device.into(), |emptying| emptying.source),
                        mint,
                        self.options.max_extent_blocks,
                        emptying.as_ref(),
                        cancel,
                    )
                    .await;
                // What it minted is spent, whatever came of it.
                inner.mint = next;
                plan?
            } else {
                inner.pages.empty_plan()
            };
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                return Err(Cancelled.into());
            }
            let plan_ns = t_plan.elapsed_ns();
            inner.flush_stats.flushes += 1;
            inner.flush_stats.sparse_chunks += plan.sparse_chunks;
            inner.flush_stats.plan_sparse_ns += plan.plan_sparse_ns;
            inner.flush_stats.plan_rest_ns += plan_ns.saturating_sub(plan.plan_sparse_ns);
            let staged = inner.staged.take();
            if let Some(staged) = &staged {
                plan.dead.extend(staged.dead.iter().copied());
            }
            let pending = match self
                .commit_root_async(inner, &plan, capacity, on_durable.take())
                .await
                .context("flushing the block device")
            {
                Ok(pending) => pending,
                Err(err) => {
                    inner.staged = staged;
                    return Err(err);
                }
            };
            written = pending.written;
            let clear_pages = self.window.is_none();
            if planned {
                let t_apply = crate::Timer::start();
                let delta = inner.pages.apply(plan);
                let retired = {
                    let mut committed = self.committed();
                    let retired = if staged.is_some() {
                        committed.tree.replace_from_pages(&mut inner.pages, clear_pages)
                    } else {
                        committed.tree.apply_tree_delta(&mut inner.pages, &delta, clear_pages)
                    };
                    inner.synced_merge_gen = if clear_pages {
                        committed.tree.merge_gen().wrapping_sub(1)
                    } else {
                        committed.tree.merge_gen()
                    };
                    self.tree_epoch.fetch_add(1, Ordering::Release);
                    retired
                };
                inner.pages.recycle_nodes(retired);
                inner.flush_stats.apply_ns += t_apply.elapsed_ns();
            } else if staged.is_some() {
                // `committed` just transitioned from the pre-stage tree to the newly sealed
                // `inner.pages`; update `committed` and bump `tree_epoch` before exposing dying
                // extents to reclamation.
                let retired = {
                    let mut committed = self.committed();
                    let retired = committed.tree.replace_from_pages(&mut inner.pages, clear_pages);
                    inner.synced_merge_gen = if clear_pages {
                        committed.tree.merge_gen().wrapping_sub(1)
                    } else {
                        committed.tree.merge_gen()
                    };
                    self.tree_epoch.fetch_add(1, Ordering::Release);
                    retired
                };
                inner.pages.recycle_nodes(retired);
            }
            self.install_pending_dying(inner, pending);
        }
        // Reclaim superseded dying-list metadata extents (never mapped in DAX window) and dying
        // data extents AFTER the committed page tree / journal has been installed in memory so
        // cancellation during reclamation can never leave the in-memory tree behind the durable
        // root (review 306 #1787, review 522 #3348).
        if self.window.is_some() && !inner.dying_lists.is_empty() {
            let lists_to_free = std::mem::take(&mut inner.dying_lists);
            let t_free = crate::Timer::start();
            inner.dying_lists = free(&**self.device, &lists_to_free).await;
            inner.flush_stats.free_ns += t_free.elapsed_ns();
        }
        self.maybe_free_dying_async(inner).await;
        Ok(Some(written))
    }

    /// Frees `reclaim.dying` once a full batch (or dying list) has accumulated, provided no DAX
    /// window can still map those extents or hold active `fetch()` pointers or unlocked
    /// `runs_async*` snapshots into them (board 15081, review 306 #1786, review 389 #2352/#2353).
    fn maybe_free_dying(&self, inner: &mut Inner) {
        block_on(self.maybe_free_dying_async(inner));
    }

    async fn maybe_free_dying_async(&self, inner: &mut Inner) {
        if inner.failed.is_some() {
            return;
        }
        if self.window.is_some()
            && (inner.fetches > 0 || inner.pages.stale_chunks() > 0 || !inner.stale_phys.is_empty())
        {
            return;
        }
        let dying = {
            let mut reclaim = self.reclaim();
            if reclaim.failed
                || reclaim.dying.is_empty()
                || reclaim.active_runs > 0
                || (!reclaim.list_present && reclaim.dying.len() < DYING_KEPT)
            {
                return;
            }
            std::mem::take(&mut reclaim.dying)
        };
        let t_free = crate::Timer::start();
        let failed = free(&**self.device, &dying).await;
        inner.flush_stats.free_ns += t_free.elapsed_ns();
        let mut reclaim = self.reclaim();
        reclaim.frees_uncommitted = true;
        reclaim.dying.extend(failed);
    }

    /// Commits the root naming `plan`'s tree: the plan's extents written first, the last write
    /// carrying the root; and the plan's dead among the dying, freed once a batch of them waits
    /// ([`DYING_KEPT`]), their root durable. A failure before the root changes nothing, but that
    /// what it wrote is freed; one committing it fails the block device.
    async fn commit_root_async(
        &self,
        inner: &mut Inner,
        plan: &Plan,
        capacity: Option<u64>,
        on_durable: Option<extent_device::DurableCallback<'_>>,
    ) -> Result<PendingDying, Error> {
        self.commit_root_inner_async(
            inner,
            &plan.dead,
            CommitPayload::Tree { plan, capacity, preserve_journal: false },
            on_durable,
        )
        .await
    }

    /// Commits a v3 root carrying `jplan`'s delta-journal extent and updated journal list.
    async fn commit_journal_root_async(
        &self,
        inner: &mut Inner,
        jplan: &crate::pages::JournalPlan,
        on_durable: Option<extent_device::DurableCallback<'_>>,
    ) -> Result<PendingDying, Error> {
        self.commit_root_inner_async(
            inner,
            &jplan.dead,
            CommitPayload::Journal { plan: jplan },
            on_durable,
        )
        .await
    }

    async fn commit_root_inner_async(
        &self,
        inner: &mut Inner,
        plan_dead: &[ExtentId],
        payload: CommitPayload<'_>,
        on_durable: Option<extent_device::DurableCallback<'_>>,
    ) -> Result<PendingDying, Error> {
        let device = &**self.device;
        // The last root's list among them: the root this commits names it not.
        let (carried, in_flight_freeing) = {
            let mut reclaim = self.reclaim();
            let carried = std::mem::take(&mut reclaim.dying);
            let freeing: Vec<_> =
                reclaim.freeing_batches.values().flat_map(|b| b.iter().copied()).collect();
            (carried, freeing)
        };
        let carried = Carried {
            dying: carried,
            lists: std::mem::take(&mut inner.dying_lists),
            named: inner.list.take(),
        };
        let next_dying: Vec<_> = carried
            .dying
            .iter()
            .copied()
            .chain(carried.lists.iter().copied())
            .chain(carried.named)
            .chain(plan_dead.iter().copied())
            .collect();
        let root_dying: Vec<_> =
            next_dying.iter().copied().chain(in_flight_freeing.iter().copied()).collect();
        // More than a list holds, which no root read back may name (board 8549): nothing written.
        if root_dying.len() as u64 > MAX_LISTED {
            carried.restore(self, inner, Vec::new());
            bail!("{} extents dying, past the {MAX_LISTED} a list holds", root_dying.len());
        }
        // Too many dying extents for the root, listed in an extent of their own, written with it.
        let mut list = None;
        let (dying_slice, dying_list): (&[ExtentId], Option<(ExtentId, u64)>) = if root_dying.len()
            > DYING_KEPT
        {
            let Some(next_mint) = inner.mint.checked_add(1).filter(|&n| n < u64::MAX) else {
                // Restore pending reclamation state before failing on sequence exhaustion
                // (review 310 finding 1813, review 452 finding 2889).
                carried.restore(self, inner, Vec::new());
                bail!("extent sequence space exhausted");
            };
            let extent = ExtentId::new(device.cell(), inner.mint);
            inner.mint = next_mint;
            list = Some((extent, format::encode_list(&root_dying, device.block_size() as usize)));
            (&[], Some((extent, root_dying.len() as u64)))
        } else {
            (&root_dying, None)
        };
        let encoded = {
            let (tree, journal, skip_mask, extra_journal): (
                &TreeRoot,
                &[JournalEntry],
                u64,
                Option<&JournalEntry>,
            ) = match payload {
                CommitPayload::Tree { plan, preserve_journal: false, .. } => {
                    (&plan.root, &[], 0, None)
                }
                CommitPayload::Tree { preserve_journal: true, .. } => {
                    (inner.pages.committed_root(), inner.pages.journal_entries(), 0, None)
                }
                CommitPayload::Journal { plan } => (
                    inner.pages.committed_root(),
                    inner.pages.journal_entries(),
                    plan.cancelled_mask,
                    Some(&plan.entry),
                ),
            };
            match Root::encode_parts(
                inner.mint,
                dying_slice,
                dying_list,
                tree,
                journal,
                skip_mask,
                extra_journal,
            ) {
                Ok(encoded) => encoded,
                Err(error) => {
                    carried.restore(self, inner, Vec::new());
                    return Err(error);
                }
            }
        };
        // The commit takes the frees made before it; those made meanwhile may come after it.
        let frees_committed = std::mem::take(&mut self.reclaim().frees_uncommitted);
        let t_write = crate::Timer::start();
        // Cancellation guard (review 514 #3281): if an async `flush_async()` future is dropped
        // mid-commit, mark the block device failed and restore pending reclamation state so a
        // later operation never observes stale in-memory pages or leaked dying extents.
        struct CommitCancelGuard<'a> {
            device: &'a BlockDevice,
            inner: Option<&'a mut Inner>,
            carried: Carried,
            armed: bool,
        }
        impl Drop for CommitCancelGuard<'_> {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                let reason =
                    "block device flush cancelled while root commit was in flight".to_owned();
                if let Some(inner) = self.inner.as_mut() {
                    inner.failed = Some(reason.clone());
                    inner.dying_lists.extend(std::mem::take(&mut self.carried.lists));
                    if let Some(ext) = self.carried.named.take() {
                        inner.dying_lists.push(ext);
                    }
                }
                {
                    let mut committed = self.device.committed();
                    committed.failed = Some(reason);
                    self.device.tree_epoch.fetch_add(1, Ordering::Release);
                }
                self.device.failed.store(true, Ordering::Release);
                {
                    let mut reclaim = self.device.reclaim();
                    reclaim.failed = true;
                    reclaim.dying.extend(std::mem::take(&mut self.carried.dying));
                }
            }
        }
        let mut guard =
            CommitCancelGuard { device: self, inner: Some(inner), carried, armed: true };
        let written = async {
            if let Some((extent, bytes)) = &list {
                let listed = device
                    .write_slices_with_opts(
                        *extent,
                        0,
                        &[bytes.as_slice()],
                        extent_device::WriteOptions::default(),
                    )
                    .await;
                listed.context("writing the dying extents' list").map_err(Failure::Writing)?;
            }
            match payload {
                CommitPayload::Tree { plan, capacity, .. } => {
                    plan.write_with_capacity_and_cb(device, Some(&encoded), capacity, on_durable)
                        .await
                }
                CommitPayload::Journal { plan } => {
                    let dirty_buf =
                        guard.inner.as_deref().expect("commit guard inner").pages.dirty_buf();
                    plan.write(device, dirty_buf, &encoded, on_durable).await
                }
            }
        }
        .await;
        guard.armed = false;
        let carried = std::mem::take(&mut guard.carried);
        let inner = guard.inner.take().expect("commit guard inner");
        inner.flush_stats.write_commit_ns += t_write.elapsed_ns();
        match written {
            Ok(()) => {}
            Err(Failure::Writing(error)) => {
                // Nothing names what it wrote: freed, or, failing that, dying.
                let mut wrote: Vec<_> = list.iter().map(|(extent, _)| *extent).collect();
                match payload {
                    CommitPayload::Tree { plan, .. } => wrote.extend(plan.extents()),
                    CommitPayload::Journal { plan } => wrote.push(plan.extent),
                }
                let failed = free(device, &wrote).await;
                // What it freed too, not only what the commit would have taken.
                self.reclaim().frees_uncommitted |= frees_committed || failed.len() < wrote.len();
                carried.restore(self, inner, failed);
                return Err(error);
            }
            Err(Failure::Committing(error)) => {
                let error = error.context("committing the block device's root");
                let reason = format!("{error:#}");
                inner.failed = Some(reason.clone());
                {
                    let mut committed = self.committed();
                    committed.failed = Some(reason);
                    self.tree_epoch.fetch_add(1, Ordering::Release);
                }
                self.failed.store(true, Ordering::Release);
                self.reclaim().failed = true;
                return Err(error);
            }
        }
        // Return dying extents without installing them into `self.reclaim` yet: the caller first
        // updates `self.committed` and bumps `tree_epoch` synchronously (zero `.await` points),
        // then calls `install_pending_dying` so no concurrent `reclaim_deferred_dying` can free an
        // extent that a `runs*` snapshot could still observe.
        let written = match payload {
            CommitPayload::Tree { plan, .. } => plan.bytes(device.block_size() as usize),
            CommitPayload::Journal { plan } => plan.bytes(),
        };
        let written = written + list.as_ref().map_or(0, |(_, bytes)| bytes.len() as u64);
        let list = list.map(|(extent, _)| extent);
        if self.window.is_none() {
            Ok(PendingDying { written, list, dying_lists: Vec::new(), dying: next_dying })
        } else {
            let mut dying_lists = carried.lists;
            dying_lists.extend(carried.named);
            let mut dying = carried.dying;
            dying.extend(plan_dead.iter().copied());
            Ok(PendingDying { written, list, dying_lists, dying })
        }
    }

    /// Fails unless the block device is usable: what its users see as an error of their own.
    pub fn check(&self) -> Result<(), Error> {
        self.lock().map(drop)
    }
}

impl std::fmt::Debug for BlockDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut dbg = f.debug_struct("BlockDevice");
        match self.inner.try_lock() {
            Some(inner) => dbg
                .field("size", &inner.pages.size())
                .field("mint", &inner.mint)
                .field("failed", &inner.failed),
            None => dbg.field("state", &"<locked>"),
        }
        .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Contents;
    use extent_device::fake_device::{FakeDevice, Op, RoundTrips};
    use formats::gates::{CURRENT_STORAGE, GateError, OLDEST_WRITABLE_STORAGE};
    use proptest::prelude::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn writable_open_refuses_below_write_floor_without_committing_root() {
        let below = OLDEST_WRITABLE_STORAGE - 1;
        let flushes = Arc::new(AtomicUsize::new(0));
        let flushes_cb = flushes.clone();
        let mut dev = FakeDevice::new(64, 4096).calm().with_storage_version(below);
        dev.set_op_callback(move |op| {
            if matches!(op, Op::Flush | Op::Write) {
                flushes_cb.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        });
        let err = BlockDevice::open(DeviceHolder::new(dev), Options::default())
            .expect_err("writable open below write floor must refuse");
        assert!(
            matches!(
                err.downcast_ref::<GateError>(),
                Some(GateError::BelowWriteFloor { gated }) if *gated == below
            ),
            "expected BelowWriteFloor({below}), got {err:#}"
        );
        assert_eq!(
            flushes.load(Ordering::SeqCst),
            0,
            "refused open must not call commit_root or write anything"
        );

        let ro_dev = FakeDevice::new(64, 4096).calm().with_storage_version(below);
        BlockDevice::open_read_only(DeviceHolder::new(ro_dev), Options::default())
            .expect("read-only open below write floor must still succeed");

        let ahead = CURRENT_STORAGE + 1;
        let new_dev = FakeDevice::new(64, 4096).calm().with_storage_version(ahead);
        let new_err = BlockDevice::open(DeviceHolder::new(new_dev), Options::default())
            .expect_err("writable open ahead of the build must refuse");
        assert!(
            matches!(
                new_err.downcast_ref::<GateError>(),
                Some(GateError::AheadOfBuild { gated }) if *gated == ahead
            ),
            "expected AheadOfBuild({ahead}), got {new_err:#}"
        );
    }

    #[test]
    fn cold_full_extent_discard_skips_owner_reads() {
        const BS: usize = 4096;
        const EXTENTS: usize = 30;
        const BLOCKS_PER_EXTENT: usize = 16;
        let options = Options { max_extent_blocks: BLOCKS_PER_EXTENT as u32 };
        let trips = Arc::new(RoundTrips::default());
        let holder =
            DeviceHolder::new(FakeDevice::new(1 << 16, BS as u32).with_round_trips(trips.clone()));
        let bd = BlockDevice::open(holder, options).unwrap();
        let mut data = vec![0u8; BLOCKS_PER_EXTENT * BS];
        for i in 0..EXTENTS {
            data.fill((i as u8).wrapping_add(1));
            bd.write((i * BLOCKS_PER_EXTENT * BS) as u64, &data).unwrap();
            bd.flush().unwrap();
        }
        let next = bd.device().take_when_dropped();
        drop(bd);

        // Reopen fresh so `live_counts` and `owners` are empty (just like a cold VM boot).
        let bd = BlockDevice::open(block_on(next), options).unwrap();
        bd.discard(0, (EXTENTS * BLOCKS_PER_EXTENT * BS) as u64).unwrap();
        let reads_before_flush = trips.reads.count();
        bd.flush().unwrap();
        let flush_reads = trips.reads.count() - reads_before_flush;
        // 30 whole extents discarded: flush only needs to read tree nodes (<= 6), never the 30
        // owner trailers from storage.
        assert!(
            flush_reads <= 10,
            "cold full-extent discard flush issued {flush_reads} reads (expected <= 10, \
             skipping owner trailers for 100%-released extents)"
        );
        // Verify data reads back as zeros and all discarded extents were freed.
        let mut verify = vec![0xffu8; BLOCKS_PER_EXTENT * BS];
        assert_eq!(bd.read(0, &mut verify).unwrap(), verify.len());
        assert!(verify.iter().all(|&b| b == 0));
    }

    #[test]
    fn trim_keeping_preserves_non_keep_cache_during_large_rebuilt_scan() {
        const BS: usize = 4096;
        const FANOUT: usize = 170; // 4096-byte radix node fanout
        const DISCARD_LEAVES: usize = 40;
        const SURVIVE_LEAVES: usize = 12;
        const MAX_CACHED: usize = 16;
        const CHUNKS_PER_COMMIT: usize = 50; // 40 * 50 = 2000 <= 12 * 170 = 2040 distinct chunks
        let options = Options { max_extent_blocks: 64 };
        let trips = Arc::new(RoundTrips::default());
        let holder =
            DeviceHolder::new(FakeDevice::new(1 << 19, BS as u32).with_round_trips(trips.clone()));
        let bd = BlockDevice::open(holder, options).unwrap();
        let total_chunks = (DISCARD_LEAVES + SURVIVE_LEAVES) * FANOUT;
        bd.resize((total_chunks * BS) as u64).unwrap();
        // Write 40 commits, each placing 1 chunk in a distinct discarded leaf and 50 disjoint
        // chunks striped across all 12 surviving leaves. That produces 40 extents spanning both
        // discarded and surviving leaves, 2000 surviving owner checks (~4 SURVIVOR_LOOKUP_BATCH
        // flushes), and `keep` (`rebuilt`) >= 40 > MAX_CACHED (16) while all 12 surviving leaves
        // fit inside MAX_CACHED (16).
        let mut page = vec![0u8; BS];
        let mut next_surv = 0usize;
        for i in 0..DISCARD_LEAVES {
            page.fill((i as u8).wrapping_add(1));
            bd.write((i * FANOUT * BS) as u64, &page).unwrap();
            for _ in 0..CHUNKS_PER_COMMIT {
                let leaf = next_surv % SURVIVE_LEAVES;
                let slot = next_surv / SURVIVE_LEAVES;
                let surv_chunk = (DISCARD_LEAVES + leaf) * FANOUT + slot;
                bd.write((surv_chunk * BS) as u64, &page).unwrap();
                next_surv += 1;
            }
            bd.flush().unwrap();
        }
        // Force any trailing delta-journal entries into the radix tree before reopening cold.
        bd.discard(((DISCARD_LEAVES * FANOUT - 1) * BS) as u64, BS as u64).unwrap();
        bd.flush().unwrap();
        let next = bd.device().take_when_dropped();
        drop(bd);

        let bd = BlockDevice::open(block_on(next), options).unwrap();
        bd.set_max_cached_nodes(MAX_CACHED);
        bd.discard(0, (DISCARD_LEAVES * FANOUT * BS) as u64).unwrap();
        let reads_before_flush = trips.reads.count();
        bd.flush().unwrap();
        let flush_reads = trips.reads.count() - reads_before_flush;
        // Expected reads during flush:
        // - <= 40 discard leaves + top node (collect_changes)
        // - <= 40 owner trailers (1 per partially-surviving extent)
        // - <= 12 surviving leaves (loaded ONCE and kept in the 16-node non-keep cache!)
        // Total <= 94. With `trim_keeping` wiping non-keep nodes to 0 every 512 checks, those 12
        // surviving leaves are re-read ~4x (~130+ reads).
        assert!(
            flush_reads <= 98,
            "trim_keeping thrashed surviving leaf cache during scan_liveness: {flush_reads} reads"
        );
    }

    /// A commit its device refuses before it begins, of a root with what it names or alone, changes
    /// nothing, and is made again; one that fails later may have been made, and fails the block
    /// device.
    #[test]
    fn a_commit_refused_before_it_begins_is_made_again() {
        const BS: usize = 4096;
        type Change = fn(&BlockDevice) -> Result<(), Error>;
        let changes: [Change; 2] =
            [|blocks| blocks.write(0, &[7; BS]), |blocks| blocks.resize(8 * BS as u64)];
        for (change, begun) in
            changes.into_iter().flat_map(|change| [(change, false), (change, true)])
        {
            let refusing = Arc::new(AtomicBool::new(false));
            let mut fake = FakeDevice::new(1 << 12, BS as u32);
            let refuse = refusing.clone();
            fake.set_op_callback(move |op| {
                let refused = matches!(op, Op::PostBarrier | Op::Flush)
                    && refuse.swap(false, Ordering::AcqRel);
                let error = || anyhow::anyhow!("a commit made to fail");
                match (refused, begun) {
                    (false, _) => Ok(()),
                    (true, false) => Err(error().context(extent_device::BeforeCommit)),
                    (true, true) => Err(error()),
                }
            });
            let blocks = BlockDevice::open(DeviceHolder::new(fake), Options::default()).unwrap();
            blocks.write(BS as u64, &[9; BS]).unwrap();
            blocks.flush().unwrap();
            change(&blocks).unwrap();
            refusing.store(true, Ordering::Release);
            let error = blocks.flush().unwrap_err();
            assert!(!refusing.load(Ordering::Acquire), "no commit: {error:#}");
            assert_eq!(blocks.is_failed(), begun, "{error:#}");
            if begun {
                continue;
            }
            let was = (blocks.size().unwrap(), read_whole(&blocks));
            blocks.flush().unwrap();
            let device = blocks.device().snapshot().unwrap();
            let again = BlockDevice::open(device, Options::default()).unwrap();
            assert_eq!((again.size().unwrap(), read_whole(&again)), was);
            again.check().unwrap();
        }
    }

    /// Relocations given up on, their plans lacking something still, leave no more owners cached
    /// than may be.
    #[test]
    fn relocations_given_up_on_keep_no_owners() {
        const BS: usize = 4096;
        const EXTENTS: usize = 16;
        const MOST: usize = 4;
        let options = Options { max_extent_blocks: 4 };
        let fake = FakeDevice::new(1 << 12, BS as u32);
        let blocks = BlockDevice::open(DeviceHolder::new(fake), options).unwrap();
        blocks.write(0, &vec![7; EXTENTS * 4 * BS]).unwrap();
        blocks.flush().unwrap();
        let device = blocks.device().snapshot().unwrap();
        let extents: BTreeSet<_> = (0..EXTENTS)
            .flat_map(|nth| blocks.runs((nth * 4 * BS) as u64, BS as u64).unwrap())
            .map(|(_, contents)| match contents {
                Some(Contents::Extent { extent, .. }) => extent,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(extents.len(), EXTENTS);
        let blocks = BlockDevice::open(device, options).unwrap();
        block_on(blocks.lock_async()).unwrap().pages.set_max_owners(MOST);
        let mut most = 0;
        for extent in extents {
            let len = blocks.device().extent_len(extent).unwrap();
            let mut relocating = blocks.relocating(vec![(extent, len)]);
            // Its owners first; then what is live in it, or the nodes above that.
            for _ in 0..2 {
                relocating = match blocks.relocate(relocating, Unflushed::Wait).unwrap() {
                    Relocated::Unread(lacking) => lacking,
                    other => panic!("{other:?}, with nothing read"),
                };
                block_on(blocks.read_relocating(&mut relocating)).unwrap();
            }
            most = most.max(block_on(blocks.lock_async()).unwrap().pages.cached_owners());
        }
        assert!((1..=MOST).contains(&most), "the owners of {most} extents cached");
    }

    /// What a relocation left dying, a reader having it pinned, is owed still after a flush of the
    /// user's had taken it, for its root to name, as it was to be freed.
    #[test]
    fn frees_a_flush_has_in_hand_are_owed_still() {
        const BS: usize = 4096;
        type Freeing = Pin<Box<dyn Future<Output = Result<(), Error>> + Send>>;
        let freeing: Arc<Mutex<Option<Freeing>>> = Arc::default();
        let mut fake = FakeDevice::new(1 << 12, BS as u32).with_atomic_commits();
        let as_it_commits = freeing.clone();
        fake.set_op_callback(move |op| {
            if matches!(op, Op::PostBarrier)
                && let Some(freeing) = &mut *as_it_commits.lock().unwrap()
            {
                // It finds nothing dying, and waits for the flush.
                let waker = std::task::Waker::noop();
                let polled = freeing.as_mut().poll(&mut std::task::Context::from_waker(waker));
                assert!(polled.is_pending(), "{polled:?}");
            }
            Ok(())
        });
        let options = Options { max_extent_blocks: 64 };
        let blocks = BlockDevice::open(DeviceHolder::new(fake), options).unwrap();
        blocks.write(0, &vec![7; 8 * BS]).unwrap();
        blocks.flush().unwrap();
        let runs = blocks.runs(0, BS as u64).unwrap();
        let Some(Contents::Extent { extent, .. }) = runs[0].1 else { panic!("{runs:?}") };
        let len = blocks.device().extent_len(extent).unwrap();

        let pin = blocks.pin_runs();
        let mut relocating = blocks.relocating(vec![(extent, len)]);
        loop {
            relocating = match blocks.relocate(relocating, Unflushed::Wait).unwrap() {
                Relocated::Unread(mut lacking) => {
                    block_on(blocks.read_relocating(&mut lacking)).unwrap();
                    lacking
                }
                Relocated::Emptied(_) => break,
                other => panic!("{other:?}"),
            };
        }
        let free = blocks.clone();
        *freeing.lock().unwrap() =
            Some(Box::pin(async move { free.free_dying_async(&AtomicBool::new(false)).await }));
        blocks.write(16 * BS as u64, &[8; BS]).unwrap();
        blocks.flush().unwrap();
        let freeing = freeing.lock().unwrap().take().unwrap();
        block_on(freeing).unwrap();
        assert!(blocks.dying_extents().contains(&extent), "freed, pinned");
        assert!(blocks.owes_frees(), "what is left is nobody's to free");

        drop(pin);
        blocks.free_dying(&AtomicBool::new(false)).unwrap();
        assert!(!blocks.owes_frees());
        let crashed = blocks.device().snapshot().unwrap();
        crashed.discard_random_since_last_flush().unwrap();
        assert!(!crashed.extents().contains(&extent), "not freed for good");
    }

    fn read_whole(blocks: &BlockDevice) -> Vec<u8> {
        let mut read = vec![0; blocks.size().unwrap() as usize];
        blocks.read(0, &mut read).unwrap();
        read
    }

    #[test]
    fn cancelled_discard_and_flush_abort_cleanly() {
        use extent_device::fake_device::Op;

        const BS: usize = 4096;
        // 512 blocks > fanout (170) so the radix tree has height >= 2 and cold walks issue
        // multiple reads across levels.
        const BLOCKS: usize = 512;
        let options = Options { max_extent_blocks: 32 };
        let cancel = Arc::new(AtomicBool::new(false));
        let arm_on_read = Arc::new(AtomicBool::new(false));
        let reads_seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut fake = FakeDevice::new(1 << 20, BS as u32);
        {
            let cancel = cancel.clone();
            let arm_on_read = arm_on_read.clone();
            let reads_seen = reads_seen.clone();
            fake.set_op_callback(move |op| {
                if matches!(op, Op::Read) && arm_on_read.load(Ordering::Acquire) {
                    reads_seen.fetch_add(1, Ordering::AcqRel);
                    cancel.store(true, Ordering::Release);
                }
                Ok(())
            });
        }
        let holder = DeviceHolder::new(fake);
        let next = holder.take_when_dropped();
        let bd = BlockDevice::open(holder, options).unwrap();
        let data = vec![0x5au8; BLOCKS * BS];
        bd.write(0, &data).unwrap();
        bd.flush().unwrap();
        drop(bd);

        // Reopen cold so discard and flush must read radix-tree nodes and owner trailers from storage.
        let holder = block_on(next);
        let bd = BlockDevice::open(holder, options).unwrap();

        // 1. Mid-operation cancellation during small discard (<= 64 chunks -> load_chunks_cancellable).
        cancel.store(false, Ordering::Release);
        reads_seen.store(0, Ordering::Release);
        arm_on_read.store(true, Ordering::Release);
        let err = bd.discard_cancellable(0, (8 * BS) as u64, &cancel).unwrap_err();
        assert!(err.is::<Cancelled>(), "expected Cancelled on small discard, got {err:#}");
        assert!(reads_seen.load(Ordering::Acquire) > 0, "should cancel mid-read, not at entry");

        // 2. Mid-operation cancellation during large discard (> 64 chunks -> visit_cancellable).
        let next = bd.device().take_when_dropped();
        drop(bd);
        let holder = block_on(next);
        let bd = BlockDevice::open(holder, options).unwrap();
        cancel.store(false, Ordering::Release);
        reads_seen.store(0, Ordering::Release);
        arm_on_read.store(true, Ordering::Release);
        let err = bd.discard_cancellable(0, (BLOCKS * BS) as u64, &cancel).unwrap_err();
        assert!(err.is::<Cancelled>(), "expected Cancelled on large discard, got {err:#}");
        assert!(reads_seen.load(Ordering::Acquire) > 0, "should cancel mid-visit, not at entry");

        // 3. Stage a write + discard, then cancel mid-flush during cold owner/tree reads.
        arm_on_read.store(false, Ordering::Release);
        cancel.store(false, Ordering::Release);
        bd.write(0, &vec![0xa5u8; 8 * BS]).unwrap();
        bd.discard((16 * BS) as u64, (16 * BS) as u64).unwrap();
        reads_seen.store(0, Ordering::Release);
        arm_on_read.store(true, Ordering::Release);
        let err = bd.flush_cancellable(&cancel).unwrap_err();
        assert!(err.is::<Cancelled>(), "expected Cancelled on mid-flush, got {err:#}");
        assert!(reads_seen.load(Ordering::Acquire) > 0, "should cancel mid-plan, not at entry");
        arm_on_read.store(false, Ordering::Release);
        bd.abort_staged().unwrap();

        let mut got = vec![0u8; BLOCKS * BS];
        assert_eq!(bd.read(0, &mut got).unwrap(), got.len());
        assert_eq!(got, data, "cancelled flush must leave last committed root intact");
    }

    #[test]
    fn memory_tracker_counts_dirty_and_plan_buffers_and_evicts_retained_capacity() {
        const BS: usize = 4096;
        const WRITE_LEN: usize = 2 << 20;
        let tracker = Arc::new(crate::MemoryTracker::new());
        let releases = Arc::new(AtomicUsize::new(0));
        let releases_cb = Arc::clone(&releases);
        tracker.set_on_release(Arc::new(move || {
            releases_cb.fetch_add(1, Ordering::Relaxed);
        }));

        let open_dev = || {
            let dev = FakeDevice::new(4096, BS as u32).calm().with_atomic_commits();
            let bd = BlockDevice::open(DeviceHolder::new(dev), Options::default()).unwrap();
            bd.attach_memory_tracker(Arc::clone(&tracker));
            bd
        };
        let bd1 = open_dev();
        let bd2 = open_dev();

        let data = vec![0x3cu8; WRITE_LEN];
        bd1.write(0, &data).unwrap();
        bd2.write(0, &data).unwrap();
        assert!(
            tracker.held() >= (2 * WRITE_LEN) as u64,
            "expected >= {} held, got {}",
            2 * WRITE_LEN,
            tracker.held()
        );
        assert!(tracker.peak() >= tracker.held());

        // Stage + flush retains reusable scratch buffers under default retain_cap (16 MiB).
        bd1.stage().unwrap();
        bd1.flush().unwrap();
        bd2.flush().unwrap();
        assert!(
            tracker.held() > 0,
            "default retain_cap should keep reusable dirty/plan buffers before eviction"
        );

        // Governor eviction shrinks idle retained buffers across all live BlockDevices and lowers
        // retain_cap so subsequent flushes/aborts release buffers immediately.
        let before_releases = releases.load(Ordering::Relaxed);
        tracker.evict_to(0);
        assert_eq!(tracker.held(), 0, "evict_to(0) must release all idle buffers");
        assert_eq!(tracker.retain_cap(), 0);
        assert!(releases.load(Ordering::Relaxed) > before_releases);

        // With retain_cap == 0, staging + aborting releases dirty/plan buffers immediately.
        bd1.write(0, &data).unwrap();
        assert!(tracker.held() >= WRITE_LEN as u64);
        bd1.stage().unwrap();
        bd1.abort_staged().unwrap();
        assert_eq!(tracker.held(), 0, "abort_staged under retain_cap=0 must release all buffers");

        // Flushing under retain_cap == 0 must also drop reusable buffers rather than pinning 16 MiB.
        bd1.write(0, &data).unwrap();
        assert!(tracker.held() >= WRITE_LEN as u64);
        bd1.flush().unwrap();
        assert_eq!(tracker.held(), 0, "flush under retain_cap=0 must release all buffers");

        // Unflushed dirty data released on Drop must also zero out the tracker.
        bd2.write(0, &data).unwrap();
        assert!(tracker.held() >= WRITE_LEN as u64);
        drop(bd1);
        drop(bd2);
        assert_eq!(tracker.held(), 0, "dropping BlockDevices must release all tracked bytes");
    }

    #[test]
    fn cold_reopen_with_journal_does_not_scan_full_radix_tree() {
        const BS: usize = 4096;
        const FANOUT: usize = 170;
        const LEAVES: usize = 32;
        let options = Options { max_extent_blocks: 64 };
        let trips = Arc::new(RoundTrips::default());
        let holder =
            DeviceHolder::new(FakeDevice::new(1 << 18, BS as u32).with_round_trips(trips.clone()));
        let bd = BlockDevice::open(holder, options).unwrap();

        // Populate 32 distinct radix-tree leaves (height >= 2) in two separate commits so leaf 0's
        // data extent does not share owners with leaves 1..LEAVES.
        let mut page = vec![0u8; BS];
        page.fill(1);
        bd.write(0, &vec![1u8; 20 * BS]).unwrap();
        bd.flush().unwrap();
        for leaf in 1..LEAVES {
            page.fill((leaf as u8).wrapping_add(1));
            bd.write((leaf * FANOUT * BS) as u64, &page).unwrap();
        }
        bd.flush().unwrap();
        assert_eq!(bd.flush_stats().journal_flushes, 0, "checkpoint flushes must write to tree");

        // Append a 1-block delta-journal commit on chunk 0 so the persisted v3 root carries a
        // trailing journal entry (as happens on VM capture/fork or clean reopen).
        let j1 = vec![0xA1u8; BS];
        bd.write(0, &j1).unwrap();
        bd.flush().unwrap();
        assert_eq!(bd.flush_stats().journal_flushes, 1);

        let next = bd.device().take_when_dropped();
        drop(bd);

        // Reopen cold: overwriting chunk 0 cancels the reopened journal entry on the delta journal
        // without forcing a checkpoint or scanning the 32-leaf radix tree.
        let bd = BlockDevice::open(block_on(next), options).unwrap();
        let j2 = vec![0xB2u8; BS];
        bd.write(0, &j2).unwrap();
        let reads_before = trips.reads.count();
        bd.flush().unwrap();
        assert_eq!(
            trips.reads.count() - reads_before,
            0,
            "cancelling a reopened journal entry must not scan the radix tree"
        );
        assert_eq!(bd.flush_stats().journal_flushes, 1);

        // Reopen cold again with that journal entry persisted, then force a checkpoint flush
        // touching only leaf 0 (20 blocks > MAX_JOURNAL_BLOCKS_PER_ENTRY). Must read only the
        // touched branch (top + leaf 0 + owner trailer), never the 31 untouched leaves.
        let next = bd.device().take_when_dropped();
        drop(bd);
        let bd = BlockDevice::open(block_on(next), options).unwrap();
        let ckpt = vec![0xC3u8; 20 * BS];
        bd.write(0, &ckpt).unwrap();
        let reads_before = trips.reads.count();
        bd.flush().unwrap();
        let flush_reads = trips.reads.count() - reads_before;
        assert!(
            flush_reads <= 8,
            "checkpoint flush after cold reopen with journal issued {flush_reads} reads across \
             {LEAVES} leaves (must not walk 0..u64::MAX)"
        );

        // Verify both checkpointed chunks and an untouched cold leaf read back intact.
        let mut got = vec![0u8; 20 * BS];
        assert_eq!(bd.read(0, &mut got).unwrap(), got.len());
        assert_eq!(got, ckpt);
        let mut last = vec![0u8; BS];
        assert_eq!(bd.read(((LEAVES - 1) * FANOUT * BS) as u64, &mut last).unwrap(), BS);
        assert!(last.iter().all(|&b| b == LEAVES as u8));
    }

    #[test]
    fn runs_pinned_and_try_runs_cached_do_not_block_during_cold_flush() {
        const BS: usize = 4096;
        const LEAF1_CHUNK: usize = 200; // > fanout (170), so guaranteed distinct leaf from chunk 0
        let options = Options { max_extent_blocks: 64 };

        let flush_tid: Arc<Mutex<Option<std::thread::ThreadId>>> = Arc::new(Mutex::new(None));
        let stall_state = Arc::new((Mutex::new((false, false)), Condvar::new()));

        let mut fake = FakeDevice::new(1 << 16, BS as u32);
        {
            let flush_tid = Arc::clone(&flush_tid);
            let stall_state = Arc::clone(&stall_state);
            fake.set_op_callback(move |op| {
                if !matches!(op, Op::Read) {
                    return Ok(());
                }
                let target = *flush_tid.lock().unwrap();
                if target != Some(std::thread::current().id()) {
                    return Ok(());
                }
                let (lock, cv) = &*stall_state;
                let mut guard = lock.lock().unwrap();
                if !guard.0 {
                    guard.0 = true;
                    cv.notify_all();
                    while !guard.1 {
                        guard = cv.wait(guard).unwrap();
                    }
                }
                Ok(())
            });
        }

        let holder = DeviceHolder::new(fake);
        let next = holder.take_when_dropped();
        let bd = BlockDevice::open(holder, options).unwrap();
        // Write two separate radix-tree leaves in TWO separate flushes so chunk 0's 20-block
        // extent does not share blocks with leaf 1 — ensuring overwriting chunk 0 genuinely
        // retires `old_ext` into `dying_extents()`.
        bd.write(0, &vec![0x11u8; 20 * BS]).unwrap();
        bd.flush().unwrap();
        bd.write((LEAF1_CHUNK * BS) as u64, &vec![0x22u8; 20 * BS]).unwrap();
        bd.flush().unwrap();
        drop(bd);

        // Reopen cold so leaf 0 is uncached; warm leaf 1 (chunk 200) via `runs_pinned`.
        let bd = BlockDevice::open(block_on(next), options).unwrap();
        let (warm_runs, epoch_before, warm_lease) =
            bd.runs_pinned((LEAF1_CHUNK * BS) as u64, BS as u64).unwrap();
        assert_eq!(warm_runs.len(), 1);
        drop(warm_lease);

        // Queue a checkpoint write touching cold leaf 0 so `flush()` must perform a cold read of
        // leaf 0 while holding `self.inner`.
        bd.write(0, &vec![0x33u8; 20 * BS]).unwrap();

        let bd_flush = Arc::clone(&bd);
        let flush_tid_thread = Arc::clone(&flush_tid);
        let flush_handle = std::thread::spawn(move || {
            *flush_tid_thread.lock().unwrap() = Some(std::thread::current().id());
            bd_flush.flush().unwrap();
        });

        // Wait until `flush()` has entered its cold `Device::read` while holding `self.inner`.
        {
            let (lock, cv) = &*stall_state;
            let mut guard = lock.lock().unwrap();
            while !guard.0 {
                guard = cv.wait(guard).unwrap();
            }
        }

        // While `flush()` is stalled holding `self.inner`:
        // 1. Hot cached `try_runs_cached_pinned` on leaf 1 must succeed immediately.
        let (hot_runs, hot_epoch, hot_lease) = bd
            .try_runs_cached_pinned((LEAF1_CHUNK * BS) as u64, BS as u64)
            .unwrap()
            .expect("try_runs_cached_pinned must hit self.committed while flush holds self.inner");
        assert_eq!(hot_epoch, epoch_before);
        assert_eq!(hot_runs, warm_runs);

        // 2. Cold `runs_async_pinned` on uncached leaf 0 must also complete immediately without
        // blocking behind `flush()`. Run on a helper thread with a bounded timeout so any
        // regression fails cleanly instead of hanging until test timeout.
        let (tx, rx) = std::sync::mpsc::channel();
        let bd_cold = Arc::clone(&bd);
        let cold_handle = std::thread::spawn(move || {
            let res = block_on(bd_cold.runs_async_pinned(0, BS as u64));
            let _ = tx.send(res);
        });
        let cold_res = rx.recv_timeout(std::time::Duration::from_secs(5));
        let (cold_runs, cold_epoch, cold_lease) = match cold_res {
            Ok(Ok(tuple)) => tuple,
            Ok(Err(err)) => {
                let (lock, cv) = &*stall_state;
                let mut guard = lock.lock().unwrap();
                guard.1 = true;
                cv.notify_all();
                drop(guard);
                let _ = flush_handle.join();
                let _ = cold_handle.join();
                panic!("runs_async_pinned failed during cold flush: {err:#}");
            }
            Err(timeout) => {
                let (lock, cv) = &*stall_state;
                let mut guard = lock.lock().unwrap();
                guard.1 = true;
                cv.notify_all();
                drop(guard);
                let _ = flush_handle.join();
                let _ = cold_handle.join();
                panic!("runs_async_pinned blocked during cold flush: {timeout}");
            }
        };
        cold_handle.join().unwrap();
        assert_eq!(cold_epoch, epoch_before);
        assert_eq!(cold_runs.len(), 1);
        assert_eq!(bd.tree_epoch(), epoch_before);

        // Release the stalled flush and verify it completes cleanly and advances `tree_epoch`.
        {
            let (lock, cv) = &*stall_state;
            let mut guard = lock.lock().unwrap();
            guard.1 = true;
            cv.notify_all();
        }
        flush_handle.join().unwrap();
        assert!(bd.tree_epoch() > epoch_before, "flush must advance tree_epoch");

        // Old extent pinned by `cold_lease` must be queued in `dying_extents()`, stay readable
        // across `reclaim_deferred_dying` while `cold_lease` alone remains held, and disappear
        // (`NoExtent`) once `cold_lease` drops and reclamation runs again.
        let Some((_, Some(crate::window::Contents::Extent { extent: old_ext, offset: old_off }))) =
            cold_runs.first().map(|(r, c)| (r, *c))
        else {
            panic!("expected extent run for chunk 0, got {cold_runs:?}");
        };
        drop(hot_lease);
        assert!(
            bd.dying_extents().contains(&old_ext),
            "overwriting leaf 0's whole extent must queue {old_ext:?} in dying_extents"
        );
        let cancel = AtomicBool::new(false);
        bd.reclaim_deferred_dying(&cancel);
        {
            let mut pinned_buf = block_on(bd.device().allocate_buffer(BS));
            block_on(bd.device().read(old_ext, old_off, pinned_buf.as_mut()))
                .expect("old extent must stay pinned until PinnedRuns lease drops");
            assert!(pinned_buf.as_slice().iter().all(|&b| b == 0x11));
        }

        drop(cold_lease);
        bd.reclaim_deferred_dying(&cancel);
        {
            let mut probe = block_on(bd.device().allocate_buffer(BS));
            let err = block_on(bd.device().read(old_ext, old_off, probe.as_mut()))
                .expect_err("retired extent must be freed once last PinnedRuns lease drops");
            assert!(err.is::<extent_device::NoExtent>(), "expected NoExtent, got {err:#}");
        }

        // Post-flush committed data reads back with the new bytes and new extent.
        let (new_runs, new_epoch, _new_lease) =
            block_on(bd.runs_async_pinned(0, BS as u64)).unwrap();
        assert_eq!(new_epoch, bd.tree_epoch());
        assert_ne!(new_runs, cold_runs);
        let mut verify = vec![0u8; 20 * BS];
        assert_eq!(bd.read(0, &mut verify).unwrap(), verify.len());
        assert!(verify.iter().all(|&b| b == 0x33));
    }

    #[test]
    fn cross_cell_aliased_journal_extent_is_never_freed() {
        const BS: usize = 4096;
        const FANOUT: usize = 170;
        const COLD_CHUNK: u64 = FANOUT as u64; // leaf 1, distinct from chunk 0 (leaf 0)
        let options = Options { max_extent_blocks: 64 };

        // Step 1: Build a 2-level tree in cell 1 (`COLD_CHUNK` in leaf 1, chunk 0 in leaf 0).
        let dev1 = FakeDevice::new(1 << 16, BS as u32);
        let bd1 = BlockDevice::open(DeviceHolder::new(dev1), options).unwrap();
        let leaf0_orig = vec![0x11u8; 20 * BS];
        let cold_orig = vec![0x77u8; BS];
        bd1.write(0, &leaf0_orig).unwrap();
        bd1.flush().unwrap();
        bd1.write(COLD_CHUNK * BS as u64, &cold_orig).unwrap();
        bd1.flush().unwrap();
        // Force a checkpoint so `COLD_CHUNK` lives in a radix-tree leaf in cell 1.
        bd1.write(BS as u64, &vec![0x12u8; 20 * BS]).unwrap();
        bd1.flush().unwrap();

        // Find the cell-1 extent backing `COLD_CHUNK`.
        let runs = bd1.runs(COLD_CHUNK * BS as u64, BS as u64).unwrap();
        let Some((_, Some(crate::window::Contents::Extent { extent: cold_ext, .. }))) =
            runs.first()
        else {
            panic!("expected extent for cold leaf chunk, got {runs:?}");
        };
        let cold_ext = *cold_ext;

        // Step 2: Fork into cell 2 and update leaf 0 so `tree.top` lives in cell 2 while leaf 1
        // still points to ancestor `cold_ext` in cell 1.
        let dev2 = bd1.device().fork(2).unwrap();
        drop(bd1);
        let next2 = dev2.take_when_dropped();
        let bd2 = BlockDevice::open(dev2, options).unwrap();
        bd2.write(0, &vec![0x22u8; 20 * BS]).unwrap();
        bd2.flush().unwrap();
        drop(bd2);
        let dev = block_on(next2);

        // Craft a corrupt v3 root whose `tree.top` is in cell 2 while `journal` aliases `cold_ext`
        // (cell 1 != cell 2) on chunk 0. Test both journal overwrite cancellation AND checkpoint!
        let mut crafted = Root::decode(&block_on(dev.root()).unwrap()).unwrap().unwrap();
        assert_eq!(crafted.tree.top.unwrap().extent.cell, 2);
        assert_ne!(cold_ext.cell, 2);
        crafted.journal = vec![JournalEntry {
            extent: cold_ext,
            runs: vec![format::JournalRun { chunk_start: 0, blocks: 1 }],
        }];
        let crafted_bytes = crafted.encode_checked().unwrap();

        // Subtest A: Overwriting chunk 0 cancels the aliased cross-cell journal entry in
        // `plan_journal` without queuing `cold_ext` in `dying` or freeing it on `close()`.
        block_on(dev.commit_root(&crafted_bytes)).unwrap();
        let next3 = dev.take_when_dropped();
        let bd = BlockDevice::open(dev, options).unwrap();
        bd.write(0, &vec![0xAAu8; BS]).unwrap();
        bd.flush().unwrap();
        bd.close().unwrap();
        drop(bd);
        let dev = block_on(next3);
        dev.reopen(false);
        {
            let mut check_cold = block_on(dev.allocate_buffer(BS));
            block_on(dev.read(cold_ext, 0, check_cold.as_mut()))
                .expect("journal overwrite cancellation must never free aliased cross-cell extent");
        }

        // Subtest B: Checkpointing the aliased cross-cell journal entry in `Pages::plan` /
        // `classify` also must never queue `cold_ext` in `dying` or free it on `close()`, and cold
        // leaf reads after reopen must stay intact.
        block_on(dev.commit_root(&crafted_bytes)).unwrap();
        let next4 = dev.take_when_dropped();
        let bd = BlockDevice::open(dev, options).unwrap();
        bd.write(0, &vec![0xBBu8; 20 * BS]).unwrap();
        bd.flush().unwrap();
        bd.close().unwrap();
        drop(bd);
        let dev = block_on(next4);
        dev.reopen(false);
        let bd = BlockDevice::open(dev, options).unwrap();
        let mut got_cold = vec![0u8; BS];
        assert_eq!(bd.read(COLD_CHUNK * BS as u64, &mut got_cold).unwrap(), BS);
        assert_eq!(
            got_cold, cold_orig,
            "cold leaf data must survive cross-cell journal retirement"
        );
    }

    #[test]
    fn fork_own_cell_journal_extent_over_ancestor_top_is_freed_after_reopen() {
        const BS: usize = 4096;
        let options = Options { max_extent_blocks: 64 };

        // Step 1: Checkpoint a tree in ancestor cell 1 (`tree.top.cell == 1`).
        let dev1 = FakeDevice::new(1 << 16, BS as u32);
        let bd1 = BlockDevice::open(DeviceHolder::new(dev1), options).unwrap();
        bd1.write(0, &vec![0x11u8; 20 * BS]).unwrap();
        bd1.flush().unwrap();

        // Step 2: Fork into cell 2 and write a 1-block delta-journal commit over cell 1's top.
        let dev2 = bd1.device().fork(2).unwrap();
        drop(bd1);
        let next1 = dev2.take_when_dropped();
        let bd2 = BlockDevice::open(dev2, options).unwrap();
        bd2.write(0, &vec![0x22u8; BS]).unwrap();
        bd2.flush().unwrap();
        assert_eq!(bd2.flush_stats().journal_flushes, 1);
        drop(bd2);
        let dev2 = block_on(next1);

        let root_after_j1 = Root::decode(&block_on(dev2.root()).unwrap()).unwrap().unwrap();
        assert_eq!(root_after_j1.tree.top.unwrap().extent.cell, 1);
        assert_eq!(root_after_j1.journal.len(), 1);
        let j1_ext = root_after_j1.journal[0].extent;
        assert_eq!(j1_ext.cell, 2);

        // Subtest A: Reopen cold in cell 2, overwrite chunk 0 (cancelling `j1_ext` in
        // `plan_journal`), flush and close -> `j1_ext` must be freed (NoExtent), not leaked!
        let next2 = dev2.take_when_dropped();
        let bd2 = BlockDevice::open(dev2, options).unwrap();
        bd2.write(0, &vec![0x33u8; BS]).unwrap();
        bd2.flush().unwrap();
        assert_eq!(bd2.flush_stats().journal_flushes, 1);
        bd2.close().unwrap();
        drop(bd2);
        let dev2 = block_on(next2);
        dev2.reopen(false);
        {
            let mut probe = block_on(dev2.allocate_buffer(BS));
            let err = block_on(dev2.read(j1_ext, 0, probe.as_mut()))
                .expect_err("reopened own-cell journal extent must be freed on cancellation");
            assert!(err.is::<extent_device::NoExtent>(), "expected NoExtent, got {err:#}");
        }

        // Subtest B: The second own-cell journal extent (`j2_ext`, still under cell 1's top) must
        // also be freed on cold reopen + checkpoint flush (`Pages::plan` / `classify`).
        let root_after_j2 = Root::decode(&block_on(dev2.root()).unwrap()).unwrap().unwrap();
        assert_eq!(root_after_j2.tree.top.unwrap().extent.cell, 1);
        assert_eq!(root_after_j2.journal.len(), 1);
        let j2_ext = root_after_j2.journal[0].extent;
        assert_eq!(j2_ext.cell, 2);

        let next3 = dev2.take_when_dropped();
        let bd2 = BlockDevice::open(dev2, options).unwrap();
        bd2.write(0, &vec![0x44u8; 20 * BS]).unwrap();
        bd2.flush().unwrap();
        bd2.close().unwrap();
        drop(bd2);
        let dev2 = block_on(next3);
        dev2.reopen(false);
        {
            let mut probe = block_on(dev2.allocate_buffer(BS));
            let err = block_on(dev2.read(j2_ext, 0, probe.as_mut()))
                .expect_err("reopened own-cell journal extent must be freed on checkpoint");
            assert!(err.is::<extent_device::NoExtent>(), "expected NoExtent, got {err:#}");
        }
    }

    #[test]
    fn close_refuses_concurrent_pinned_readers() {
        const BS: usize = 4096;
        let options = Options { max_extent_blocks: 64 };
        let close_tid: Arc<Mutex<Option<std::thread::ThreadId>>> = Arc::new(Mutex::new(None));
        let stall = Arc::new((Mutex::new((false, false)), Condvar::new()));

        let mut fake = FakeDevice::new(1 << 16, BS as u32);
        {
            let close_tid = Arc::clone(&close_tid);
            let stall = Arc::clone(&stall);
            fake.set_op_callback(move |op| {
                if !matches!(op, Op::Free) {
                    return Ok(());
                }
                if *close_tid.lock().unwrap() != Some(std::thread::current().id()) {
                    return Ok(());
                }
                let (lock, cv) = &*stall;
                let mut guard = lock.lock().unwrap();
                if !guard.0 {
                    guard.0 = true;
                    cv.notify_all();
                    while !guard.1 {
                        guard = cv.wait(guard).unwrap();
                    }
                }
                Ok(())
            });
        }

        let bd = BlockDevice::open(DeviceHolder::new(fake), options).unwrap();
        bd.write(0, &vec![0x11u8; 20 * BS]).unwrap();
        bd.flush().unwrap();
        // Stage an uncommitted batch so `close()` enters `Op::Free` inside `close_free_staged`.
        bd.write(0, &vec![0x22u8; 20 * BS]).unwrap();
        bd.stage().unwrap();

        let bd_close = Arc::clone(&bd);
        let close_tid_thread = Arc::clone(&close_tid);
        let close_handle = std::thread::spawn(move || {
            *close_tid_thread.lock().unwrap() = Some(std::thread::current().id());
            bd_close.close().unwrap();
        });

        {
            let (lock, cv) = &*stall;
            let mut guard = lock.lock().unwrap();
            while !guard.0 {
                guard = cv.wait(guard).unwrap();
            }
        }

        // While `close()` is paused inside `Op::Free`, committed-view readers must be rejected
        // rather than admitting a new pin behind `close_preflight`.
        assert!(
            block_on(bd.runs_async_pinned(0, BS as u64)).is_err(),
            "runs_async_pinned must be refused while close() is in progress"
        );
        assert!(
            bd.try_runs_cached_pinned(0, BS as u64).is_err(),
            "try_runs_cached_pinned must be refused while close() is in progress"
        );

        {
            let (lock, cv) = &*stall;
            let mut guard = lock.lock().unwrap();
            guard.1 = true;
            cv.notify_all();
        }
        close_handle.join().unwrap();
    }

    #[test]
    fn unlocked_read_reuses_warm_committed_tree_cache() {
        const BS: usize = 4096;
        const FANOUT: usize = 170;
        let options = Options { max_extent_blocks: 64 };
        let trips = Arc::new(RoundTrips::default());
        let holder =
            DeviceHolder::new(FakeDevice::new(1 << 18, BS as u32).with_round_trips(trips.clone()));
        let next = holder.take_when_dropped();
        let bd = BlockDevice::open(holder, options).unwrap();
        // Write across 2 leaves so tree height >= 2 (top + leaf).
        bd.write(0, &vec![0x55u8; 20 * BS]).unwrap();
        bd.write((FANOUT * BS) as u64, &vec![0x66u8; 20 * BS]).unwrap();
        bd.flush().unwrap();
        drop(bd);

        // Reopen cold read-only (unmapped): first read loads top + leaf + data (3 reads);
        // second read of the same block must hit the warm committed cache and issue only 1 read.
        let bd = BlockDevice::open_read_only(block_on(next), options).unwrap();
        let mut buf = vec![0u8; BS];
        let r0 = trips.reads.count();
        assert_eq!(bd.read(0, &mut buf).unwrap(), BS);
        assert!(buf.iter().all(|&b| b == 0x55));
        let first_reads = trips.reads.count() - r0;
        assert!(
            first_reads >= 3,
            "first cold read should load top + leaf + data, got {first_reads}"
        );

        let r1 = trips.reads.count();
        assert_eq!(bd.read_no_fill(0, &mut buf).unwrap(), BS);
        assert!(buf.iter().all(|&b| b == 0x55));
        let second_reads = trips.reads.count() - r1;
        assert_eq!(
            second_reads, 1,
            "second read must reuse warm committed tree cache (1 data read), got {second_reads}"
        );
    }

    #[test]
    fn committed_non_hole_runs_in_skips_empty_subtrees_and_gaps() {
        const BS: usize = 4096;
        const HUGE_SIZE: u64 = 64 << 30;
        let options = Options { max_extent_blocks: 64 };
        let trips = Arc::new(RoundTrips::default());
        let holder =
            DeviceHolder::new(FakeDevice::new(1 << 20, BS as u32).with_round_trips(trips.clone()));
        let next = holder.take_when_dropped();
        let bd = BlockDevice::open(holder, options).unwrap();

        // 1. Fresh empty 64 GiB query must do zero device reads and return empty.
        let r0 = trips.reads.count();
        assert_eq!(
            bd.committed_non_hole_runs_in(std::slice::from_ref(&(0..HUGE_SIZE))).unwrap(),
            Vec::<Range<u64>>::new()
        );
        assert_eq!(trips.reads.count() - r0, 0);

        // 2. Write one 64 KiB island at 32 GiB and a second 16 KiB island at 0, flush, and reopen
        //    cold so no tree nodes are cached.
        let island_a = 0u64;
        let island_b = 32u64 << 30;
        bd.write(island_a, &vec![0x11u8; 4 * BS]).unwrap();
        bd.write(island_b, &vec![0x22u8; 16 * BS]).unwrap();
        bd.flush().unwrap();
        drop(bd);

        let bd = BlockDevice::open(block_on(next), options).unwrap();
        let r1 = trips.reads.count();
        // Query the entire 64 GiB span: sparse DFS must find both islands reading only the small
        // handful of present ancestor/leaf nodes (never the empty 64 GiB subtrees).
        let all = bd.committed_non_hole_runs_in(std::slice::from_ref(&(0..HUGE_SIZE))).unwrap();
        let full_reads = trips.reads.count() - r1;
        assert_eq!(
            all,
            vec![island_a..island_a + 4 * BS as u64, island_b..island_b + 16 * BS as u64]
        );
        assert!(
            full_reads <= 8,
            "sparse 64 GiB traversal read too many blocks ({full_reads}); expected <= 8"
        );

        // 3. Querying a 30 GiB gap straddling both root subtrees reads only the root + 2 internal
        //    nodes (3 reads total, zero leaves) and returns empty.
        let r2 = trips.reads.count();
        let gap = bd
            .committed_non_hole_runs_in(std::slice::from_ref(&((1u64 << 30)..(31u64 << 30))))
            .unwrap();
        let gap_reads = trips.reads.count() - r2;
        assert!(gap.is_empty());
        assert!(
            gap_reads <= 4,
            "30 GiB gap query read too many blocks ({gap_reads}); expected <= 4"
        );

        // 4. Querying two tiny disjoint ranges overlapping parts of each island returns only the
        //    overlapping blocks.
        let partial = bd
            .committed_non_hole_runs_in(&[
                island_a + BS as u64..island_a + 3 * BS as u64,
                island_b + 15 * BS as u64..island_b + 20 * BS as u64,
            ])
            .unwrap();
        assert_eq!(
            partial,
            vec![
                island_a + BS as u64..island_a + 3 * BS as u64,
                island_b + 15 * BS as u64..island_b + 16 * BS as u64,
            ]
        );

        // 5. Boundary: a write in the final partial block near `u64::MAX` must saturate the
        //    returned exclusive end at `u64::MAX` instead of overflowing `chunk_end * bs`.
        bd.write(u64::MAX - 1, &[0x77]).unwrap();
        bd.flush().unwrap();
        let last_block_start = u64::MAX - (BS as u64 - 1);
        assert_eq!(
            bd.committed_non_hole_runs_in(std::slice::from_ref(&(u64::MAX - 1..u64::MAX))).unwrap(),
            vec![last_block_start..u64::MAX]
        );
    }

    /// A block of an image of several levels of nodes, a slot's first or last of some level or next
    /// to one, near the image's start or as far as one goes: where a walk down the levels may miss.
    fn block_at_a_slots_edge() -> impl Strategy<Value = u64> {
        let fanout = crate::format::fanout(512) as u64;
        let last = u64::MAX / 512 - 2;
        (0..5u32, 0..=2 * fanout, 0..4u64, any::<bool>()).prop_map(
            move |(level, slot, next, far)| {
                let near = (slot * fanout.pow(level) + next).saturating_sub(2);
                if far { last - near } else { near }
            },
        )
    }

    proptest! {
        /// `known_empty` against the blocks written and not discarded: it says so of no range that
        /// holds one, and of every other once the image's nodes were read.
        #[test]
        fn known_empty_is_never_of_a_block_written(
            commits in prop::collection::vec(
                prop::collection::vec((block_at_a_slots_edge(), 1..4u64, 0..4u8), 1..6),
                1..6,
            ),
            asked in prop::collection::vec((block_at_a_slots_edge(), block_at_a_slots_edge()), 24),
        ) {
            const BS: u64 = 512;
            let options = Options { max_extent_blocks: 8 };
            let holder = DeviceHolder::new(FakeDevice::new(1 << 14, BS as u32));
            let mut bd = BlockDevice::open(holder, options).unwrap();
            let reopened = |bd: Arc<BlockDevice>| {
                let next = bd.device().take_when_dropped();
                drop(bd);
                BlockDevice::open(block_on(next), options).unwrap()
            };
            let mut written = std::collections::BTreeSet::new();
            let check = |bd: &BlockDevice, written: &std::collections::BTreeSet<u64>, all_read| {
                let around = written.iter().flat_map(|&at| [at..at + 1, at.saturating_sub(1)..at]);
                let asked = asked.iter().map(|&(a, b)| a.min(b)..a.max(b) + 1);
                for blocks in asked.chain(around).filter(|blocks| !blocks.is_empty()) {
                    let known = bd.known_empty(blocks.start * BS..blocks.end * BS);
                    let empty = written.range(blocks.clone()).next().is_none();
                    prop_assert!(empty || !known, "{blocks:?} said empty, of {written:?}");
                    prop_assert!(known || !empty || !all_read, "{blocks:?} is empty, of {written:?}");
                }
                Ok(())
            };
            for commit in commits {
                for (at, blocks, op) in commit {
                    let blocks = at..(at + blocks).min(u64::MAX / BS);
                    let len = blocks.end - blocks.start;
                    if op == 0 {
                        bd.discard(at * BS, len * BS).unwrap();
                        written.retain(|block| !blocks.contains(block));
                    } else {
                        bd.write(at * BS, &vec![op; (len * BS) as usize]).unwrap();
                        written.extend(blocks);
                    }
                }
                bd.flush().unwrap();
                check(&bd, &written, false)?;
                bd = reopened(bd);
                check(&bd, &written, false)?;
                // A block the journal holds is read without the nodes over it: a discard of one
                // stored, not of those `written`, folds the journal into them.
                let spare = (0..).find(|block| !written.contains(block)).unwrap() * BS;
                bd.write(spare, &[1; BS as usize]).unwrap();
                bd.flush().unwrap();
                bd.discard(spare, BS).unwrap();
                bd.flush().unwrap();
                bd = reopened(bd);
                check(&bd, &written, false)?;
                for &block in &written {
                    bd.read(block * BS, &mut [0; BS as usize]).unwrap();
                }
                check(&bd, &written, true)?;
            }
        }
    }

    #[test]
    fn warm_tree_rejects_wrong_sized_node_blocks() {
        const BS: usize = 512;
        let fanout = crate::format::fanout(BS) as u64;
        let options = Options { max_extent_blocks: 8 };
        let holder = DeviceHolder::new(FakeDevice::new(1 << 14, BS as u32).calm());
        let bd = BlockDevice::open(holder, options).unwrap();
        // Write across more than `fanout` blocks so the radix tree has height >= 2 (top + child),
        // then fold the delta journal into the radix tree via a discard so `tree.top` is populated.
        bd.write(0, &[0x11; BS]).unwrap();
        bd.write(BS as u64, &[0x33; BS]).unwrap();
        bd.write(fanout * 2 * BS as u64, &[0x22; BS]).unwrap();
        bd.flush().unwrap();
        bd.discard(BS as u64, BS as u64).unwrap();
        bd.flush().unwrap();

        let reopened = |bd: Arc<BlockDevice>| {
            let next = bd.device().take_when_dropped();
            drop(bd);
            BlockDevice::open(block_on(next), options).unwrap()
        };

        // 1. Top node callback returning a valid oversized node block must be rejected (board 17928).
        let bd = reopened(bd);
        let err = block_on(bd.warm_tree_async_with(
            16,
            || true,
            |_extent, _offset, block_size| async move {
                let mut oversized = vec![0u8; block_size * 2].into_boxed_slice();
                crate::format::init_node_block(&mut oversized, 2, 0);
                Ok(Some(oversized))
            },
        ))
        .expect_err("oversized top node block must be rejected");
        assert!(err.to_string().contains(&format!("expected {BS}")), "unexpected error: {err:#}");

        // 2. Child node callback returning a valid oversized node block must be rejected too.
        let bd = reopened(bd);
        let dev = bd.device();
        let calls = AtomicUsize::new(0);
        let err = block_on(bd.warm_tree_async_with(
            16,
            || true,
            |extent, offset, block_size| {
                let call = calls.fetch_add(1, Ordering::Relaxed);
                async move {
                    if call == 0 {
                        let mut buf = dev.allocate_buffer(block_size).await;
                        dev.read(extent, offset, buf.as_mut()).await?;
                        Ok(Some(buf.as_slice().to_vec().into_boxed_slice()))
                    } else {
                        let mut oversized = vec![0u8; block_size * 2].into_boxed_slice();
                        crate::format::init_node_block(&mut oversized, 1, 0);
                        Ok(Some(oversized))
                    }
                }
            },
        ))
        .expect_err("oversized child node block must be rejected");
        assert!(err.to_string().contains(&format!("expected {BS}")), "unexpected error: {err:#}");
        assert!(
            calls.load(Ordering::Relaxed) >= 2,
            "expected top node read before child rejection"
        );
    }

    #[test]
    fn abort_staged_tolerates_flush_error_and_exact_orphan_scan_reclaims_wide_span() {
        use extent_device::DeviceFuture;
        use extent_device::buffer::{BufferFuture, BufferRef, MutableBufferRef};

        struct ExactOrphanDevice {
            inner: Arc<FakeDevice>,
            extra_floor: Arc<AtomicU64>,
        }

        impl Device for ExactOrphanDevice {
            fn allocate_buffer(&self, size: usize) -> BufferFuture<'_> {
                self.inner.allocate_buffer(size)
            }
            fn block_size(&self) -> u32 {
                self.inner.block_size()
            }
            fn block_count(&self) -> u64 {
                self.inner.block_count()
            }
            fn read<'a>(
                &'a self,
                extent: ExtentId,
                offset: u64,
                buffer: MutableBufferRef<'a>,
            ) -> DeviceFuture<'a, Result<(), Error>> {
                self.inner.read(extent, offset, buffer)
            }
            fn write_with_opts<'a>(
                &'a self,
                extent: ExtentId,
                offset: u64,
                buffer: BufferRef<'a>,
                write_opts: extent_device::WriteOptions<'a>,
            ) -> DeviceFuture<'a, Result<(), Error>> {
                self.inner.write_with_opts(extent, offset, buffer, write_opts)
            }
            fn cell(&self) -> u64 {
                self.inner.cell()
            }
            fn next_sequence(&self) -> DeviceFuture<'_, Result<u64, Error>> {
                Box::pin(async move {
                    let base = self.inner.next_sequence().await?;
                    Ok(base.max(self.extra_floor.load(Ordering::Acquire)))
                })
            }
            fn sequence_floor(&self) -> DeviceFuture<'_, Result<u64, Error>> {
                Box::pin(async move {
                    let base = self.inner.sequence_floor().await?;
                    Ok(base.max(self.extra_floor.load(Ordering::Acquire)))
                })
            }
            fn supports_exact_orphan_scan(&self) -> bool {
                true
            }
            fn live_extents_since(
                &self,
                since: u64,
            ) -> DeviceFuture<'_, Result<Option<Vec<ExtentId>>, Error>> {
                let cell = self.inner.cell();
                let mut live = Vec::new();
                self.inner.corrupt(|extents, _| {
                    for &id in extents.keys() {
                        if id.cell == cell && id.sequence >= since {
                            live.push(id);
                        }
                    }
                });
                Box::pin(async move { Ok(Some(live)) })
            }
            fn free(&self, extent: ExtentId) -> DeviceFuture<'_, Result<(), Error>> {
                self.inner.free(extent)
            }
            fn root(&self) -> DeviceFuture<'_, Result<Vec<u8>, Error>> {
                self.inner.root()
            }
            fn commit_root<'a>(&'a self, root: &'a [u8]) -> DeviceFuture<'a, Result<(), Error>> {
                self.inner.commit_root(root)
            }
            fn close(&self) -> DeviceFuture<'_, Result<(), Error>> {
                self.inner.close()
            }
            fn flush(&self) -> DeviceFuture<'_, Result<(), Error>> {
                self.inner.flush()
            }
            fn is_read_only(&self) -> bool {
                self.inner.is_read_only()
            }
            fn atomic_commits(&self) -> bool {
                self.inner.atomic_commits()
            }
            fn storage_version(&self) -> Option<u32> {
                self.inner.storage_version()
            }
            fn extents(&self) -> Vec<ExtentId> {
                self.inner.extents()
            }
        }

        const BS: usize = 512;
        let options = Options { max_extent_blocks: 8 };
        let extra_floor = Arc::new(AtomicU64::new(0));
        let fail_flush = Arc::new(AtomicBool::new(false));
        let mut fake = FakeDevice::new(4096, BS as u32).calm().with_atomic_commits();
        fake.set_op_callback({
            let fail_flush = Arc::clone(&fail_flush);
            move |op| {
                if matches!(op, Op::Flush) && fail_flush.load(Ordering::Acquire) {
                    return Err(anyhow::anyhow!("injected flush failure"));
                }
                Ok(())
            }
        });
        let fake = Arc::new(fake);
        let probe_fake = Arc::clone(&fake);
        let holder = DeviceHolder::new(ExactOrphanDevice {
            inner: fake,
            extra_floor: Arc::clone(&extra_floor),
        });
        let bd = BlockDevice::open(holder, options).unwrap();
        bd.write(0, &[0xaa; BS]).unwrap();
        bd.flush().unwrap();
        let base_extents: BTreeSet<ExtentId> = bd.extents().unwrap().into_iter().collect();

        // 1. A failed flush during abort_staged must still restore the committed view cleanly.
        bd.write(0, &[0xbb; BS]).unwrap();
        bd.stage().unwrap();
        fail_flush.store(true, Ordering::Release);
        bd.abort_staged().unwrap();
        fail_flush.store(false, Ordering::Release);
        let mut got = [0u8; BS];
        bd.read(0, &mut got).unwrap();
        assert_eq!(got, [0xaa; BS]);

        // 2. Crash with staged extents spanning wider than MAX_STAGED_SPAN, including an orphan in
        // the middle outside bounded `orphans(minted, next)`, and verify exact scan reclaims all.
        bd.write(0, &[0xcc; BS]).unwrap();
        bd.stage().unwrap();
        let minted_after_first = bd.lock().unwrap().mint;
        let mid_seq = minted_after_first + MAX_ORPHANS_SOUGHT + 50;
        let far_seq = minted_after_first + MAX_STAGED_SPAN + 100;
        // Inject an allocated orphan right in the middle of the span (missed by bounded probes)
        // and advance the sequence floor past MAX_STAGED_SPAN before staging another batch.
        bd.lock().unwrap().mint = mid_seq;
        bd.write(BS as u64, &[0xdd; BS]).unwrap();
        bd.stage().unwrap();
        bd.lock().unwrap().mint = far_seq;
        bd.write(2 * BS as u64, &[0xee; BS]).unwrap();
        bd.stage().unwrap();
        extra_floor.store(far_seq + 10, Ordering::Release);
        let next = bd.device().take_when_dropped();
        drop(bd);

        let bd = BlockDevice::open(block_on(next), options).unwrap();
        bd.read(0, &mut got).unwrap();
        assert_eq!(got, [0xaa; BS], "crashed staged batches must leave committed data intact");
        let mut remaining = BTreeSet::new();
        probe_fake.corrupt(|extents, _| {
            remaining.extend(extents.keys().copied());
        });
        assert_eq!(
            remaining, base_extents,
            "exact orphan scan must reclaim every staged extent across a >MAX_STAGED_SPAN gap"
        );
    }
}
