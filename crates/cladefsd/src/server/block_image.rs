// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Daemon-managed [`BlockDevice`] attached to a VM-socket [`Connection`] (`BLOCK_ATTACH`,
//! `BLOCK_FAULT`, `BLOCK_COMMIT`, `BLOCK_DISCARD`).
//!
//! Moves `BlockDevice` (radix tree, v3 delta journal, sparse compaction, dying-extent reclamation)
//! and coalesced asynchronous `Ordered` commits into `cladefsd`, matching Firecracker's `F_DISK`
//! pipeline for direct SQLite (`sqlite_cladefs`) and unkernel DAX (`cladefs_gofer`) clients.
//!
//! An `Ordered` commit is answered once it is on the queue ([`BlockQueue`]), before the cell has it.
//! Refused by the host's disk, it is tried again for as long as its client is there, whose image
//! would be of no use to it without (board 19753). Meanwhile, past a blip, other commits are refused
//! with the disk's error, none queued behind it. Its client gone, a batch refused is dropped, with
//! what is behind it, as a crash would have it: `Ordered` promises no more. So it is on an error that
//! doesn't pass, and the image fails for its client.

use super::*;
use block_device::ranges::{BoundedRanges, Full};
use block_device::{BlockDevice, Contents, Relocated, Unflushed};
use cladefs_core::open_cell::{FLUSH_RETRY_FIRST, FLUSH_RETRY_MOST};
use cladefs_fs::{Job, Relocator, Stopping};
use cladefs_wire::codec::{BlockAttached, BlockRun};
use std::collections::VecDeque;
use std::ops::Range;
#[cfg(not(madsim))]
use std::sync::atomic::AtomicBool;
use std::time::Duration;

/// Maximum blocks per extent (512 × 4 KiB = 2 MiB), matching `F_DISK` so bulk writes stay inside
/// segments rather than creating standalone own-extent files.
const MAX_EXTENT_BLOCKS: u32 = 512;
#[cfg(not(madsim))]
const _: () = assert!(MAX_EXTENT_BLOCKS == crate::disk_image::MAX_EXTENT_BLOCKS);

/// Sparse-extent compaction denominator (8 = < 12.5% live), matching `F_DISK` (board 15418).
const SPARSE_DENOM: u64 = 8;

/// Cap on cached radix-tree nodes per attached block image (matching `F_DISK`).
const MAX_CACHED_NODES: usize = 512;

/// Maximum buffered + in-flight bytes queued for asynchronous coalesced `Ordered` commits.
const MAX_QUEUED_BYTES: usize = 64 << 20;

/// Maximum queued asynchronous `Ordered` commits before backpressure.
const MAX_QUEUED_COMMITS: usize = 256;

/// Local disk / allotment headroom safety margin required before acknowledging an `Ordered` commit
/// asynchronously; below this margin, commits flush synchronously so `ENOSPC` returns directly.
const HEADROOM_MARGIN: u64 = 64 << 20;

/// Maximum linger from the oldest queued `Ordered` commit to coalesce consecutive commits into a
/// single `BlockDevice::flush()`.
const COALESCE_WINDOW: Duration = Duration::from_millis(5);

/// Queued commit count that triggers an immediate coalesced flush without lingering.
const COALESCE_COMMITS: usize = 64;

/// Queued dirty bytes that trigger an immediate coalesced flush without lingering.
const COALESCE_BYTES: usize = 8 << 20;

/// How long a batch is tried again that the cell itself may have no room for, once no uploads are
/// under way to make some: nothing else of the image's can, as all of it waits behind the batch, and the
/// cell could never close. A disk that is full is waited for.
const FULL_CELL_TRIES: Duration = Duration::from_secs(5);

/// How long no upload ends before those that are to make room for a batch are taken to be stalled, as
/// the bucket is out of reach, and what waits behind the batch is told that there is no room.
const UPLOADS_STALLED_AFTER: Duration = Duration::from_secs(5);

/// How long a disk refuses a batch before that is no blip, and what waits behind it is told: as long
/// as a cell's close is patient with its last commits.
const STUCK_AFTER: Duration = Duration::from_secs(1);

/// Maximum coalesced disjoint discard ranges queued between `BLOCK_DISCARD` and `BLOCK_COMMIT`:
/// one more is refused with `EAGAIN`.
const MAX_PENDING_DISCARDS: usize = 4096;

/// Maximum retries in `fault_map` if a concurrent flush advances `BlockDevice::tree_epoch()`.
const MAX_FAULT_RETRIES: usize = 16;

/// Buffer pool caps (sized up to 4 MiB so multi-MiB batch commits avoid per-txn `mmap`/`munmap`
/// page faults, and shrunk to zero after [`IDLE_SHRINK_DELAY`] of inactivity). Every pooled and
/// queued byte is also charged against the tenant's governed [`crate::in_flight::InFlight`] budget.
const MAX_POOLED_BUF_BYTES: usize = 4 << 20;
const MAX_POOLED_BUF_TOTAL: usize = 16 << 20;
const MAX_POOLED_BUFS: usize = 64;
const IDLE_SHRINK_DELAY: Duration = Duration::from_secs(2);

/// Extracts the most specific POSIX errno from a `BlockDevice` error chain so `ENOSPC` stays
/// `ENOSPC` rather than collapsing to `EIO`.
fn block_commit_errno(err: &anyhow::Error) -> Errno {
    cell_errno(err).unwrap_or(Errno::EIO)
}

/// The errno the cell failed the `BlockDevice` with, if it is the cell's that `err` says, not the
/// block device's own, as of an image it can't make out.
fn cell_errno(err: &anyhow::Error) -> Option<Errno> {
    for cause in err.chain() {
        if let Some(&errno) = cause.downcast_ref::<Errno>() {
            return Some(errno);
        }
        if cause.downcast_ref::<local_cell::footprint::DiskFull>().is_some() {
            return Some(Errno::ENOSPC);
        }
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>()
            && let Some(raw) = io_err.raw_os_error()
        {
            if raw == libc::ENOSPC {
                return Some(Errno::ENOSPC);
            }
            if raw == libc::EIO {
                return Some(Errno::EIO);
            }
        }
    }
    None
}

/// Why `open_cell` refused `blocks` a batch, `err`, if it may take it yet: neither failed, nor
/// halted, nor its uploader stopped for good, its errno one a disk or a bucket in trouble gives,
/// which passes.
fn refused_for_now(
    err: &anyhow::Error,
    blocks: &BlockDevice,
    open_cell: &OpenCell,
) -> Option<Errno> {
    if blocks.is_failed()
        || open_cell.halted().is_some()
        || open_cell.committed().is_err()
        || open_cell.uploading().is_err()
    {
        return None;
    }
    cell_errno(err).filter(|&errno| {
        [Errno::EIO, Errno::ENOSPC, Errno::ENOMEM, Errno::EAGAIN, Errno::ETIMEDOUT].contains(&errno)
    })
}

/// Whether `open_cell`, and not its host's disk, may be what has no room for a batch of `bytes`: if
/// it has less left than the batch takes at most, a node of the tree for each block of it, and the
/// nodes above.
fn may_be_full(open_cell: &OpenCell, bytes: u64) -> bool {
    let most = bytes.saturating_mul(4).saturating_add(1 << 20);
    open_cell.info().is_ok_and(|info| info.available < most)
}

fn disk_headroom_tight(open_cell: &OpenCell, total_bytes: u64) -> bool {
    open_cell.disk_headroom_tight(total_bytes, HEADROOM_MARGIN)
}

/// How far the uploads got that are to make room for a batch, on the disk and in the cell: the last
/// commit uploaded, and the last whose room was released, which is later.
type UploadsAt = (u64, u64);

/// How far `open_cell`'s uploads got, if any are left to make room.
fn uploads_pending(open_cell: &OpenCell) -> Option<UploadsAt> {
    match (open_cell.committed(), open_cell.upload_status()) {
        (Ok(last), Ok(Some(status))) if status.pending_bytes > 0 && status.released < last => {
            Some((status.uploaded, status.released))
        }
        _ => None,
    }
}

/// The uploads that are to make room for a batch, as it waits for it.
struct Uploads {
    /// How far they got, if any are pending, and since when that is so.
    at: Option<UploadsAt>,
    since: tokio::time::Instant,
}

impl Uploads {
    /// None pending, from now on.
    fn new() -> Self {
        Self { at: None, since: tokio::time::Instant::now() }
    }

    fn are_at(&mut self, at: Option<UploadsAt>) {
        if self.at != at {
            *self = Self { at, since: tokio::time::Instant::now() };
        }
    }

    /// Whether those pending got somewhere of late, so that what waits for room may wait for them.
    fn get_on(&self) -> bool {
        self.at.is_some() && self.since.elapsed() < UPLOADS_STALLED_AFTER
    }

    /// Whether none are to make room any more, and the batch was tried long enough with what they
    /// made.
    fn are_no_help(&self) -> bool {
        self.at.is_none() && self.since.elapsed() >= FULL_CELL_TRIES
    }
}

/// The tries of a batch its cell refuses, from the first refused.
struct Tries {
    began: tokio::time::Instant,
    wait: Duration,
}

impl Tries {
    /// Refused just now, once.
    fn new() -> Self {
        Self { began: tokio::time::Instant::now(), wait: FLUSH_RETRY_FIRST }
    }

    /// Whether that is past a blip of the disk's, and what waits for the batch is to be told.
    fn are_stuck(&self) -> bool {
        self.began.elapsed() >= STUCK_AFTER
    }

    /// How long to wait before the next.
    fn wait(&mut self) -> Duration {
        let wait = self.wait;
        self.wait = (wait * 2).min(FLUSH_RETRY_MOST);
        wait
    }
}

fn urge_upload(open_cell: &OpenCell) {
    if let Some(disk) = open_cell.disk_footprint().upgrade().and_then(|fp| fp.disk().cloned()) {
        disk.urge();
    }
}

/// A `Vec<u8>` whose allocated capacity is charged against the tenant's governed
/// [`crate::in_flight::InFlight`] budget until dropped (unless `charged == 0`, in which case it
/// is an unpoolable buffer for a synchronous inline commit already covered by the receive path's
/// `in_flight` charge for the full duration of the call).
struct BudgetedBuf {
    buf: Vec<u8>,
    charged: u64,
    in_flight: Arc<crate::in_flight::InFlight>,
}

impl BudgetedBuf {
    fn empty(in_flight: Arc<crate::in_flight::InFlight>) -> Self {
        Self { buf: Vec::new(), charged: 0, in_flight }
    }

    /// Allocates an unpoolable buffer for a synchronous inline `BLOCK_COMMIT` whose bytes are
    /// already charged to `in_flight` by the connection's receive path until `commit()` returns.
    /// Dropped by `run_flusher` before signaling `sync_reply`, so it never outlives the caller's
    /// charge and never waits on budget it holds itself.
    fn covered_by_caller(min_cap: usize, in_flight: Arc<crate::in_flight::InFlight>) -> Self {
        let mut buf = Vec::new();
        buf.reserve_exact(min_cap);
        Self { buf, charged: 0, in_flight }
    }

    /// Charges a buffer its caller covered, which goes on without it, room or not.
    fn charge(&mut self) {
        let actual = self.buf.capacity() as u64;
        self.in_flight.add(actual.saturating_sub(self.charged));
        self.charged = self.charged.max(actual);
    }

    fn try_alloc(in_flight: &Arc<crate::in_flight::InFlight>, min_cap: usize) -> Option<Self> {
        let want = min_cap as u64;
        if !in_flight.try_take(want) {
            return None;
        }
        let mut buf = Vec::new();
        buf.reserve_exact(min_cap);
        let actual = buf.capacity() as u64;
        if actual > want {
            in_flight.add(actual - want);
        }
        Some(Self { buf, charged: actual, in_flight: Arc::clone(in_flight) })
    }

    /// Waits for governed `in_flight` budget without deadlocking on `own_charge` already held by
    /// the current request on the connection's receive path.
    async fn alloc_waiting(
        in_flight: &Arc<crate::in_flight::InFlight>,
        min_cap: usize,
        own_charge: u64,
    ) -> Self {
        let want = min_cap as u64;
        let wait_bytes = want.min(in_flight.budget().saturating_sub(own_charge));
        if wait_bytes > 0 {
            in_flight.take(wait_bytes).await;
        }
        let mut buf = Vec::new();
        buf.reserve_exact(min_cap);
        let actual = buf.capacity() as u64;
        if actual > wait_bytes {
            in_flight.add(actual - wait_bytes);
        } else if wait_bytes > actual {
            in_flight.sub(wait_bytes - actual);
        }
        Self { buf, charged: actual, in_flight: Arc::clone(in_flight) }
    }

    fn try_grow_to(&mut self, min_cap: usize) -> bool {
        if self.buf.capacity() >= min_cap {
            return true;
        }
        let need = (min_cap as u64).saturating_sub(self.charged);
        if !self.in_flight.try_take(need) {
            return false;
        }
        self.buf.reserve_exact(min_cap - self.buf.len());
        let actual = self.buf.capacity() as u64;
        let accounted = self.charged.saturating_add(need);
        if actual > accounted {
            self.in_flight.add(actual - accounted);
        } else if accounted > actual {
            self.in_flight.sub(accounted - actual);
        }
        self.charged = actual;
        true
    }
}

impl Drop for BudgetedBuf {
    fn drop(&mut self) {
        self.in_flight.sub(self.charged);
    }
}

/// What a commit asked for changes, but its bytes.
struct Asked<'a> {
    runs: &'a [BlockRun],
    size: Option<u64>,
    /// Whether it ends the commit: not a part with more to come (`BLOCK_COMMIT_MORE`).
    flush: bool,
}

/// One change a commit makes to the image.
enum Change<'a> {
    Discard(&'a Range<u64>),
    Write(u64, &'a [u8]),
    Resize(u64),
}

struct QueuedCommit {
    seq: u64,
    enqueued_at: tokio::time::Instant,
    discards: Vec<Range<u64>>,
    runs: Vec<BlockRun>,
    bytes: BudgetedBuf,
    size: Option<u64>,
    flush: bool,
    sync_reply: Option<Replying>,
}

type Replying = tokio::sync::oneshot::Sender<Result<(), Errno>>;

impl QueuedCommit {
    /// Its changes, in their order.
    fn changes(&self) -> impl Iterator<Item = Change<'_>> {
        let writes = self.runs.iter().scan(0usize, move |at, run| {
            let from = *at;
            *at += run.len as usize;
            Some(Change::Write(run.offset, &self.bytes.buf[from..*at]))
        });
        self.discards.iter().map(Change::Discard).chain(writes).chain(self.size.map(Change::Resize))
    }
}

/// What the flusher has in hand, taken off the queue.
#[derive(Clone, Copy, PartialEq, Eq)]
enum InHand {
    /// Whole commits.
    Commits,
    /// A part of a commit, whose end is yet to come.
    Part,
}

struct QueueState {
    queue: VecDeque<QueuedCommit>,
    queued_bytes: usize,
    in_hand: Option<InHand>,
    in_hand_bytes: usize,
    next_seq: u64,
    enqueued_seq: u64,
    flushed_seq: u64,
    urgent: usize,
    closing: bool,
    failed: Option<Errno>,
    /// Why the disk refuses the batch in hand, past a blip: commits are refused with it.
    stuck: Option<Errno>,
    /// Whether the flusher gave up, and takes nothing more.
    given_up: bool,
    has_staged: bool,
    /// Whether the parts of a commit the flusher took are to go, as one after them was refused.
    drop_parts: bool,
    pending_discards: BoundedRanges,
    buf_pool: Vec<BudgetedBuf>,
    buf_pool_cap: usize,
}

impl Default for QueueState {
    fn default() -> Self {
        Self {
            queue: VecDeque::new(),
            queued_bytes: 0,
            in_hand: None,
            in_hand_bytes: 0,
            next_seq: 1,
            enqueued_seq: 0,
            flushed_seq: 0,
            urgent: 0,
            closing: false,
            failed: None,
            stuck: None,
            given_up: false,
            has_staged: false,
            drop_parts: false,
            pending_discards: BoundedRanges::new(MAX_PENDING_DISCARDS),
            buf_pool: Vec::new(),
            buf_pool_cap: 0,
        }
    }
}

impl QueueState {
    fn try_take_buf(
        &mut self,
        in_flight: &Arc<crate::in_flight::InFlight>,
        min_cap: usize,
    ) -> Option<BudgetedBuf> {
        if let Some(mut bbuf) = self.buf_pool.pop() {
            let old_cap = bbuf.buf.capacity();
            self.buf_pool_cap = self.buf_pool_cap.saturating_sub(old_cap);
            bbuf.buf.clear();
            if bbuf.try_grow_to(min_cap) {
                return Some(bbuf);
            }
            // Budget exhausted before growing: drop this buffer and the rest of the idle pool
            // immediately so their governed budget is freed without waiting for `IDLE_SHRINK_DELAY`,
            // then retry once.
            drop(bbuf);
            self.buf_pool.clear();
            self.buf_pool_cap = 0;
            return BudgetedBuf::try_alloc(in_flight, min_cap);
        }
        BudgetedBuf::try_alloc(in_flight, min_cap)
    }

    fn recycle_buf(&mut self, mut bbuf: BudgetedBuf) {
        let cap = bbuf.buf.capacity();
        if cap == 0
            || bbuf.charged == 0
            || cap > MAX_POOLED_BUF_BYTES
            || self.buf_pool.len() >= MAX_POOLED_BUFS
            || self.buf_pool_cap.saturating_add(cap) > MAX_POOLED_BUF_TOTAL
            || bbuf.in_flight.held() >= bbuf.in_flight.budget()
        {
            return;
        }
        bbuf.buf.clear();
        self.buf_pool_cap = self.buf_pool_cap.saturating_add(cap);
        self.buf_pool.push(bbuf);
    }

    fn has_room(&self, len: usize) -> bool {
        (self.queued_bytes.saturating_add(self.in_hand_bytes).saturating_add(len)
            <= MAX_QUEUED_BYTES
            && self.queue.len() < MAX_QUEUED_COMMITS)
            || (self.queue.is_empty() && self.in_hand.is_none())
    }

    /// Why a request is refused now, if it is.
    fn refusal(&self) -> Option<Errno> {
        self.failed.or(self.closing.then_some(Errno::EIO)).or(self.stuck)
    }

    /// Why a commit asked for now is refused, if it is. If it is a part of one, or its end, the
    /// parts before it are dropped, lest the next commit make them.
    fn refuse_commit(&mut self) -> Option<Errno> {
        let refusal = self.refusal()?;
        self.drop_open_commit();
        Some(refusal)
    }

    /// Drops the parts taken of a commit whose end is not to come, and the discards asked for since
    /// the last of them, which were to be made with it.
    fn drop_open_commit(&mut self) {
        if !self.has_open_commit() {
            return;
        }
        self.pending_discards.clear();
        while let Some(part) = self.queue.pop_back_if(|last| !last.flush) {
            self.queued_bytes = self.queued_bytes.saturating_sub(part.bytes.buf.len());
        }
        // Those the flusher took, if it took any.
        self.drop_parts |= self.has_open_commit();
    }

    /// Whether the last commit asked for has parts and no end yet.
    fn has_open_commit(&self) -> bool {
        match self.queue.back() {
            Some(last) => !last.flush,
            None if self.drop_parts => false,
            None => match self.in_hand {
                Some(in_hand) => in_hand == InHand::Part,
                None => self.has_staged,
            },
        }
    }

    /// Whether the flusher has nothing in hand: the image is as the commits it took left it, with
    /// no part of one refused.
    fn is_settled(&self) -> bool {
        self.in_hand.is_none() && !self.drop_parts
    }

    /// The parts the flusher took are out of the image.
    fn parts_dropped(&mut self) {
        self.has_staged = false;
        self.drop_parts = false;
    }

    /// Whether the part of a commit in hand has no end to come: one after it was refused, or its
    /// client went.
    fn drops_part_in_hand(&self) -> bool {
        self.in_hand == Some(InHand::Part)
            && (self.drop_parts || (self.closing && !self.queue.iter().any(|next| next.flush)))
    }

    /// Puts what was `asked` for on the queue, its bytes in `bytes`, after the discards pending.
    fn enqueue(&mut self, asked: &Asked<'_>, bytes: BudgetedBuf, sync_reply: Option<Replying>) {
        let seq = self.next_seq;
        self.next_seq = seq.wrapping_add(1).max(1);
        self.enqueued_seq = seq;
        self.queued_bytes = self.queued_bytes.saturating_add(bytes.buf.len());
        self.queue.push_back(QueuedCommit {
            seq,
            enqueued_at: tokio::time::Instant::now(),
            discards: self.pending_discards.take(),
            runs: asked.runs.to_vec(),
            bytes,
            size: asked.size,
            flush: asked.flush,
            sync_reply,
        });
    }

    fn should_flush_now(&self) -> bool {
        self.closing
            || self.urgent > 0
            || self.queue.len() >= COALESCE_COMMITS
            || self.queued_bytes >= COALESCE_BYTES
            || self.queue.iter().any(|e| e.sync_reply.is_some() || !e.flush)
    }
}

struct BlockQueue {
    state: Mutex<QueueState>,
    in_flight: Arc<crate::in_flight::InFlight>,
    wake: tokio::sync::Notify,
    flushed: event_listener::Event,
}

impl BlockQueue {
    fn new(in_flight: Arc<crate::in_flight::InFlight>) -> Self {
        Self {
            state: Mutex::new(QueueState::default()),
            in_flight,
            wake: tokio::sync::Notify::new(),
            flushed: event_listener::Event::new(),
        }
    }

    /// Whether the image isn't what its client is to read, before [`BlockImage::drain`] makes it
    /// so, or says why it can't: ever, once the queue failed, whose commits it may lack.
    fn is_behind(&self) -> bool {
        let s = self.lock();
        s.failed.is_some()
            || !s.queue.is_empty()
            || !s.is_settled()
            || !s.pending_discards.is_empty()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Room for `len` bytes, waited for ([`BudgetedBuf::alloc_waiting`]) unless the commit they are
    /// for is refused meanwhile, as what holds the room may be stuck.
    async fn alloc_waiting(&self, len: usize, own_charge: u64) -> Result<BudgetedBuf, Errno> {
        tokio::select! {
            biased;
            errno = self.refused() => Err(errno),
            buf = BudgetedBuf::alloc_waiting(&self.in_flight, len, own_charge) => Ok(buf),
        }
    }

    /// Returns why a commit is refused, which waits for room or memory, once it is.
    async fn refused(&self) -> Errno {
        loop {
            // Listened for before the look, so that none is missed.
            let flushed = self.flushed.listen();
            let refusal = self.lock().refuse_commit();
            if let Some(errno) = refusal {
                return errno;
            }
            flushed.await;
        }
    }

    /// The disk refuses the batch in hand, for `errno`, past a blip: tells those that wait. Their
    /// commits stay where they are, behind it, made once it is, as a write that failed may be.
    fn say_stuck(&self, errno: Errno) {
        let mut told = Vec::new();
        {
            let mut s = self.lock();
            s.stuck = Some(errno);
            let mut of_a_part = false;
            for waiting in &mut s.queue {
                if let Some(reply) = waiting.sync_reply.take() {
                    waiting.bytes.charge();
                    of_a_part = !waiting.flush;
                    told.push(reply);
                }
            }
            if of_a_part {
                s.drop_open_commit();
            }
        }
        for reply in told {
            // Its caller gone, there is nobody to tell.
            let _ = reply.send(Err(errno));
        }
        self.flushed.notify(usize::MAX);
    }
}

/// Target cell for DAX mapping operations during `BLOCK_FAULT` and dying-extent reclamation.
pub(super) enum BlockTarget<'a> {
    Live(&'a Arc<OpenCell>, &'a Arc<Peer>),
    ReadOnly(&'a Arc<cladefs_core::ReadOnlyCell>),
}

/// Daemon-managed [`BlockDevice`] attached to a [`Connection`].
pub(super) struct BlockImage {
    blocks: Arc<BlockDevice>,
    read_only: bool,
    queue: Option<Arc<BlockQueue>>,
    /// Has the flusher empty the extents its cell wants gone.
    relocator: Option<Relocator>,
    flusher: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// Source bytes for a `BLOCK_COMMIT` payload (either inline socket bytes or a shared transfer
/// slice).
pub(super) enum CommitBytes<'a> {
    Inline(&'a [u8]),
    Transfer(VolatileSlice<'a>),
}

impl CommitBytes<'_> {
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Inline(s) => s.len(),
            Self::Transfer(v) => v.len(),
        }
    }

    #[inline]
    fn copy_into(&self, buf: &mut Vec<u8>) {
        match self {
            Self::Inline(s) => {
                buf.clear();
                buf.extend_from_slice(s);
            }
            Self::Transfer(v) => {
                buf.resize(v.len(), 0);
                v.copy_to(buf);
            }
        }
    }
}

impl BlockImage {
    /// Opens `BlockDevice` for a live `OpenCell`, spawning the background coalescing flusher when
    /// writable.
    pub(super) async fn attach_live(
        daemon: &Daemon,
        open_cell: Arc<OpenCell>,
        peer: Arc<Peer>,
        in_flight: Arc<crate::in_flight::InFlight>,
        read_only: bool,
    ) -> Result<(Arc<Self>, BlockAttached), Errno> {
        if let Some(kind) = open_cell.kind()
            && !matches!(kind, bucket_cell::cell::Kind::Disk | bucket_cell::cell::Kind::Sqlite)
        {
            log::warn!(
                "cladefsd: refusing BLOCK_ATTACH on cell {} of kind {}",
                open_cell.cell(),
                kind.name()
            );
            return Err(Errno::EINVAL);
        }
        let open_cell_for_dev = open_cell.clone();
        let opened =
            open_block_device(open_cell_for_dev, read_only, daemon.memory.block_buffers.clone())
                .await?;
        let (blocks, size, block_size) = opened;
        let (queue, relocator, flusher) = if read_only {
            (None, None, None)
        } else {
            let queue = Arc::new(BlockQueue::new(in_flight));
            let (relocate, relocations) = tokio::sync::mpsc::channel(1);
            let relocator = Relocator::start_with(&open_cell, &blocks, move |_, job, stopping| {
                relocate_by_flusher(relocate.clone(), job, stopping)
            })
            .map_err(|err| {
                log::error!("cladefsd: relocating for cell {}: {err:#}", open_cell.cell());
                Errno::EIO
            })?;
            let flushing = Flushing::of(&queue);
            let b = Arc::clone(&blocks);
            let c = open_cell.clone();
            let handle = daemon.spawn(run_flusher(flushing, relocations, b, c, peer));
            (Some(queue), Some(relocator), Some(handle))
        };
        let flusher = Mutex::new(flusher);
        let image = Arc::new(Self { blocks, read_only, queue, relocator, flusher });
        Ok((image, BlockAttached { size, block_size }))
    }

    /// Opens a read-only `BlockDevice` for a `ReadOnlyCell` snapshot (`Opening::ReadOnlySqlite` or
    /// pinned read-only open).
    pub(super) async fn attach_read_only(
        ro: Arc<cladefs_core::ReadOnlyCell>,
    ) -> Result<(Arc<Self>, BlockAttached), Errno> {
        let device = cladefs_fs::VersionDevice::from_read_only(ro, true).map_err(|err| {
            log::error!("cladefsd: creating VersionDevice for BLOCK_ATTACH: {err:#}");
            Errno::EIO
        })?;
        let opts = block_device::Options { max_extent_blocks: MAX_EXTENT_BLOCKS };
        let blocks = open_ro_block_device(extent_device::DeviceHolder::new(device), opts).await?;
        blocks.set_max_cached_nodes(MAX_CACHED_NODES);
        let size = blocks.size().map_err(|err| {
            log::error!("cladefsd: querying read-only BlockDevice size: {err:#}");
            Errno::EIO
        })?;
        let block_size = blocks.block_size() as u32;
        let image = Arc::new(Self {
            blocks,
            read_only: true,
            queue: None,
            relocator: None,
            flusher: Mutex::new(None),
        });
        Ok((image, BlockAttached { size, block_size }))
    }

    /// Records a discard range (`BLOCK_DISCARD`) to be applied in order before subsequent commits.
    pub(super) fn discard(&self, offset: u64, len: u64) -> Result<(), Errno> {
        if self.read_only {
            return Err(Errno::EROFS);
        }
        let Some(queue) = &self.queue else {
            return Err(Errno::EROFS);
        };
        let mut s = queue.lock();
        if let Some(err) = s.failed {
            return Err(err);
        }
        if s.closing {
            return Err(Errno::EIO);
        }
        match s.pending_discards.add(offset..offset + len) {
            Ok(_) => Ok(()),
            Err(Full) => Err(Errno::EAGAIN),
        }
    }

    /// Pure synchronous fast path for non-blocking `Ordered` commits (`!sync && !uploaded && !more`)
    /// called inline on the connection's receiver task without spawning a blocking-pool task.
    /// Returns `None` if the commit must fall through to the full async path (backpressure, tight
    /// headroom, governor budget exhaustion, upload lag, or `Fsync::Wal` cell).
    pub(super) fn try_commit_fast(
        &self,
        open_cell: &Arc<OpenCell>,
        runs: &[BlockRun],
        bytes: CommitBytes<'_>,
        size: Option<u64>,
    ) -> Option<Result<(), Errno>> {
        if self.read_only {
            return Some(Err(Errno::EROFS));
        }
        let queue = self.queue.as_ref()?;
        let total_bytes = bytes.len() as u64;
        if open_cell.waits_for_wal()
            || open_cell.is_within_lag().is_err()
            || disk_headroom_tight(open_cell, total_bytes)
        {
            return None;
        }
        {
            let mut s = queue.lock();
            if let Some(err) = s.refuse_commit() {
                return Some(Err(err));
            }
            if !s.has_room(bytes.len()) {
                return None;
            }
            let mut bbuf = s.try_take_buf(&queue.in_flight, bytes.len())?;
            bytes.copy_into(&mut bbuf.buf);
            s.enqueue(&Asked { runs, size, flush: true }, bbuf, None);
        }
        queue.wake.notify_one();
        Some(Ok(()))
    }

    /// Commits dirty byte runs (`BLOCK_COMMIT`).
    ///
    /// Fast path: for eligible asynchronous `Ordered` commits (`!sync`, `!waits_for_wal`, within
    /// upload lag, ample local headroom, queue and governed `in_flight` budget have room), copies
    /// `bytes` into a pooled budgeted buffer, enqueues it under a brief lock, wakes the flusher,
    /// and returns `Ok(())` with zero `.await` points.
    pub(super) async fn commit(
        &self,
        open_cell: &Arc<OpenCell>,
        runs: &[BlockRun],
        bytes: VolatileSlice<'_>,
        size: Option<u64>,
        sync: bool,
        uploaded: bool,
        more: bool,
        already_charged: bool,
        own_charge: u64,
    ) -> Result<(), Errno> {
        if self.read_only {
            return Err(Errno::EROFS);
        }
        let Some(queue) = &self.queue else {
            return Err(Errno::EROFS);
        };
        let total_bytes = bytes.len() as u64;
        let waits_for_wal = open_cell.waits_for_wal();
        let within_lag = open_cell.is_within_lag().is_ok();
        let headroom_tight = disk_headroom_tight(open_cell, total_bytes);
        let can_async = !sync && !waits_for_wal && within_lag && !headroom_tight;

        let asked = Asked { runs, size, flush: !more };
        let bytes = CommitBytes::Transfer(bytes);

        if can_async {
            let enqueued = {
                let mut s = queue.lock();
                if let Some(err) = s.refuse_commit() {
                    return Err(err);
                }
                if s.has_room(bytes.len())
                    && let Some(mut bbuf) = s.try_take_buf(&queue.in_flight, bytes.len())
                {
                    bytes.copy_into(&mut bbuf.buf);
                    s.enqueue(&asked, bbuf, None);
                    true
                } else {
                    false
                }
            };
            if enqueued {
                queue.wake.notify_one();
                return Ok(());
            }
        }

        // Backpressure or synchronous barrier path: if `!can_async` (e.g. `sync`, `waits_for_wal`,
        // `headroom_tight`, or `!within_lag`), wait for the commit to flush synchronously so exact
        // errors (`ENOSPC`) are returned directly without poisoning the image; if `can_async` hit
        // queue-full or governed-memory backpressure, wait for room while marking urgent so the
        // flusher drains ASAP.
        struct UrgentGuard<'a>(&'a BlockQueue);
        impl Drop for UrgentGuard<'_> {
            fn drop(&mut self) {
                let mut s = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
                s.urgent = s.urgent.saturating_sub(1);
            }
        }
        {
            let mut s = queue.lock();
            s.urgent += 1;
        }
        let _urgent = UrgentGuard(queue);
        queue.wake.notify_one();

        if can_async {
            let mut held_buf: Option<BudgetedBuf> = None;
            loop {
                let listener = queue.flushed.listen();
                let (enqueued, need_budget) = {
                    let mut s = queue.lock();
                    if let Some(err) = s.refuse_commit() {
                        return Err(err);
                    }
                    if s.has_room(bytes.len()) {
                        let bbuf = held_buf
                            .take()
                            .or_else(|| s.try_take_buf(&queue.in_flight, bytes.len()));
                        if let Some(mut bbuf) = bbuf {
                            bytes.copy_into(&mut bbuf.buf);
                            s.enqueue(&asked, bbuf, None);
                            (true, false)
                        } else {
                            (false, true)
                        }
                    } else {
                        (false, false)
                    }
                };
                if enqueued {
                    queue.wake.notify_one();
                    return Ok(());
                }
                queue.wake.notify_one();
                if need_budget {
                    if already_charged {
                        // Inline payload bytes are already charged on the receive path until this
                        // call returns: waiting on `in_flight.take(bytes.len())` could deadlock on
                        // our own charge when `2 * bytes.len() > budget`, so fall through to the
                        // synchronous path where the receive charge covers the buffer directly.
                        break;
                    }
                    held_buf = Some(queue.alloc_waiting(bytes.len(), own_charge).await?);
                } else {
                    listener.await;
                }
            }
        }

        // Synchronous path: inline payloads are already charged on the receive path until `rx`
        // resolves (and `run_flusher` drops unpoolable `charged == 0` buffers before signaling
        // `sync_reply`), so use `covered_by_caller` rather than double-charging or waiting on our
        // own charge; transfer payloads reserve governed memory outside the queue lock if no
        // pooled buffer is immediately available.
        let mut prealloc: Option<BudgetedBuf> = None;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut tx = Some(tx);
        loop {
            let enqueued = {
                let mut s = queue.lock();
                if let Some(err) = s.refuse_commit() {
                    return Err(err);
                }
                let bbuf = if already_charged {
                    Some(BudgetedBuf::covered_by_caller(bytes.len(), Arc::clone(&queue.in_flight)))
                } else {
                    prealloc.take().or_else(|| s.try_take_buf(&queue.in_flight, bytes.len()))
                };
                if let Some(mut bbuf) = bbuf {
                    bytes.copy_into(&mut bbuf.buf);
                    s.enqueue(&asked, bbuf, tx.take());
                    true
                } else {
                    false
                }
            };
            if enqueued {
                break;
            }
            queue.wake.notify_one();
            prealloc = Some(queue.alloc_waiting(bytes.len(), own_charge).await?);
        }
        queue.wake.notify_one();
        rx.await.map_err(|_| Errno::EIO)??;
        if uploaded {
            open_cell.make_uploaded().await?;
        }
        Ok(())
    }

    /// Drains every queued commit (and any pending discard) into `BlockDevice` before returning.
    pub(super) async fn drain(&self) -> Result<(), Errno> {
        let Some(queue) = &self.queue else {
            return Ok(());
        };
        struct UrgentGuard<'a>(&'a BlockQueue);
        impl Drop for UrgentGuard<'_> {
            fn drop(&mut self) {
                let mut s = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
                s.urgent = s.urgent.saturating_sub(1);
            }
        }
        let target = {
            let mut s = queue.lock();
            if let Some(err) = s.failed.or(s.stuck) {
                return Err(err);
            }
            if !s.closing && !s.pending_discards.is_empty() {
                let bytes = BudgetedBuf::empty(Arc::clone(&queue.in_flight));
                // A part of the commit under way, if one is, whose end is its client's to send.
                let flush = !s.has_open_commit();
                s.enqueue(&Asked { runs: &[], size: None, flush }, bytes, None);
            }
            s.urgent += 1;
            s.enqueued_seq
        };
        let _urgent = UrgentGuard(queue);
        queue.wake.notify_one();
        loop {
            let listener = queue.flushed.listen();
            {
                let s = queue.lock();
                if let Some(err) = s.failed.or(s.stuck) {
                    return Err(err);
                }
                if s.is_settled() && (s.flushed_seq >= target || s.queue.is_empty()) {
                    return Ok(());
                }
            }
            listener.await;
        }
    }

    /// Returns the latched terminal error of the background flusher, if any.
    pub(super) fn failed(&self) -> Option<Errno> {
        self.queue.as_ref()?.state.lock().unwrap_or_else(|e| e.into_inner()).failed
    }

    /// Stops the background flusher after draining all acknowledged commits, but those the cell
    /// refuses (and aborting any incomplete `BLOCK_COMMIT_MORE` staged batch) so no `OpenCell` reference lingers on teardown.
    pub(super) async fn close(&self) {
        if let Some(queue) = &self.queue {
            {
                let mut s = queue.lock();
                s.closing = true;
                // Uncommitted discards without a trailing BLOCK_COMMIT are dropped on teardown,
                // never queued after the flusher begins exiting.
                s.pending_discards.clear();
            }
            queue.wake.notify_one();
        }
        if let Some(relocator) = &self.relocator {
            relocator.stop().await;
        }
        let handle = self.flusher.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(handle) = handle
            && let Err(err) = handle.await
        {
            // What it left is given up ([`Flushing`]).
            log::error!("cladefsd: block image flusher exited abnormally: {err}");
        }
        if let Some(queue) = &self.queue {
            queue.flushed.notify(usize::MAX);
        }
    }

    /// Reads `len` bytes at `offset` directly from `BlockDevice` (`BLOCK_FAULT` with
    /// `BLOCK_FAULT_READ`), draining pending commits first if any are queued.
    pub(super) async fn fault_read(&self, offset: u64, len: u64) -> Result<Vec<u8>, Errno> {
        if let Some(queue) = &self.queue
            && queue.is_behind()
        {
            self.drain().await?;
        }
        let blocks = Arc::clone(&self.blocks);
        let len_usize = usize::try_from(len).map_err(|_| Errno::EINVAL)?;
        read_block_device(blocks, offset, len_usize).await
    }

    /// Maps and warms `offset..offset + len` into the connection's `DaxWindow` (`BLOCK_FAULT`),
    /// returning a per-`map_unit` zero-page bitmask payload (`1` = hole/zeros, `0` = data).
    ///
    /// Verifies `BlockDevice::tree_epoch()` after mapping while still holding its `PinnedRuns`
    /// lease; if a concurrent flush raced the lookup/map, keeps the prior pin alive across a retry
    /// (replacing any newly-zeroed ranges as `MappingContents::Zeros` and waiting for client ack)
    /// so `reclaim_deferred_dying` can never free an extent that is still mapped in `DaxWindow`.
    pub(super) async fn fault_map(
        &self,
        offset: u64,
        len: u64,
        target: BlockTarget<'_>,
    ) -> Result<Vec<u8>, Errno> {
        let unit = cladefs_core::dax::map_unit();
        let num_units = (len / unit) as usize;
        let mut prev_pin: Option<block_device::PinnedRuns> = None;
        for attempt in 0..MAX_FAULT_RETRIES {
            let step: Result<Option<Vec<u8>>, Errno> = async {
                if let Some(queue) = &self.queue
                    && queue.is_behind()
                {
                    self.drain().await?;
                }
                let mut zero_mask = vec![0u8; num_units.div_ceil(8)];
                let (runs, epoch, pin) =
                    self.blocks.runs_async_pinned(offset, len).await.map_err(|err| {
                        log::error!("cladefsd: BLOCK_FAULT runs({offset:#x}, {len}): {err:#}");
                        block_commit_errno(&err)
                    })?;
                let mut ext_mappings = Vec::new();
                for (range, contents) in runs {
                    let run_len = range.end.saturating_sub(range.start);
                    if run_len == 0 {
                        continue;
                    }
                    match contents {
                        Some(Contents::Extent { extent, offset: ext_off }) => {
                            ext_mappings.push(WindowMapping {
                                window_offset: range.start,
                                len: run_len,
                                contents: MappingContents::Extent { extent, offset: ext_off },
                            });
                        }
                        None | Some(Contents::Zeros) => {
                            let first = ((range.start - offset) / unit) as usize;
                            let count = (run_len / unit) as usize;
                            for idx in first..first + count {
                                zero_mask[idx / 8] |= 1u8 << (idx % 8);
                            }
                            // On a retry after a concurrent flush, explicitly replace any stale
                            // extent mapped by an earlier attempt with `Zeros` before releasing
                            // `prev_pin`.
                            if attempt > 0 {
                                ext_mappings.push(WindowMapping {
                                    window_offset: range.start,
                                    len: run_len,
                                    contents: MappingContents::Zeros,
                                });
                            }
                        }
                    }
                }
                match target {
                    BlockTarget::Live(open_cell, peer) => {
                        if !ext_mappings.is_empty() {
                            open_cell.map_many_warm_keeping_private(&ext_mappings).await?;
                        }
                        if prev_pin.is_some() {
                            peer.acks.made_taking().await;
                            prev_pin = None;
                        }
                        if self.blocks.tree_epoch() == epoch {
                            drop(pin);
                            return Ok(Some(zero_mask));
                        }
                        prev_pin = Some(pin);
                        Ok(None)
                    }
                    BlockTarget::ReadOnly(ro) => {
                        if !ext_mappings.is_empty() {
                            ro.map_many_warm(&ext_mappings).await?;
                        }
                        drop(pin);
                        Ok(Some(zero_mask))
                    }
                }
            }
            .await;
            match step {
                Ok(Some(zero_mask)) => return Ok(zero_mask),
                Ok(None) => continue,
                Err(errno) => {
                    if prev_pin.is_some()
                        && let BlockTarget::Live(open_cell, peer) = target
                    {
                        // Retry failed while holding a prior pin for potentially stale mappings:
                        // best-effort revoke of our range before dropping `prev_pin`. Ignoring an
                        // `unmap` error is safe because `unmap` only fails if the window/cell is
                        // already torn down, and `remap_dying` still checks
                        // `mapped_ranges_of_extents` and remaps any live mappings before freeing.
                        let _ = open_cell.unmap(offset, len);
                        peer.acks.made_taking().await;
                    }
                    drop(prev_pin);
                    return Err(errno);
                }
            }
        }
        if let BlockTarget::Live(open_cell, peer) = target {
            // Exhausted retries under continuous concurrent flushes: best-effort revoke of our
            // range before releasing `prev_pin`. Ignoring an `unmap` error is safe because `unmap`
            // only fails if the window/cell is already torn down, and `remap_dying` still
            // remaps any surviving mapped dying extents before freeing them.
            let _ = open_cell.unmap(offset, len);
            peer.acks.made_taking().await;
        }
        drop(prev_pin);
        Err(Errno::EAGAIN)
    }
}

async fn open_block_device(
    open_cell: Arc<OpenCell>,
    read_only: bool,
    memory: Arc<block_device::MemoryTracker>,
) -> Result<(Arc<BlockDevice>, u64, u32), Errno> {
    let device = cladefs_fs::OpenCellDevice::for_guest_disk(open_cell).map_err(|err| {
        log::error!("cladefsd: creating OpenCellDevice for BLOCK_ATTACH: {err:#}");
        Errno::EIO
    })?;
    let opts = block_device::Options { max_extent_blocks: MAX_EXTENT_BLOCKS };
    let holder = extent_device::DeviceHolder::new(device);
    let blocks = if read_only {
        open_ro_block_device(holder, opts).await?
    } else {
        open_rw_block_device(holder, opts).await?
    };
    if !read_only {
        blocks.set_sparse_denom(SPARSE_DENOM);
    }
    blocks.set_max_cached_nodes(MAX_CACHED_NODES);
    blocks.attach_memory_tracker(memory);
    let size = blocks.size().map_err(|err| {
        log::error!("cladefsd: querying BlockDevice size on BLOCK_ATTACH: {err:#}");
        Errno::EIO
    })?;
    let block_size = blocks.block_size() as u32;
    Ok((blocks, size, block_size))
}

#[cfg(not(madsim))]
async fn open_rw_block_device(
    device: extent_device::DeviceHolder,
    opts: block_device::Options,
) -> Result<Arc<BlockDevice>, Errno> {
    // outside the simulation: `#[cfg(not(madsim))]` runs blocking `BlockDevice` I/O on Tokio's blocking pool.
    tokio::task::spawn_blocking(move || BlockDevice::open(device, opts))
        .await
        .map_err(|_| Errno::EIO)?
        .map_err(|err| {
            log::error!("cladefsd: BlockDevice::open on BLOCK_ATTACH: {err:#}");
            block_commit_errno(&err)
        })
}

#[cfg(madsim)]
async fn open_rw_block_device(
    device: extent_device::DeviceHolder,
    opts: block_device::Options,
) -> Result<Arc<BlockDevice>, Errno> {
    BlockDevice::open_async(device, opts).await.map_err(|err| {
        log::error!("cladefsd: BlockDevice::open_async on BLOCK_ATTACH: {err:#}");
        block_commit_errno(&err)
    })
}

#[cfg(not(madsim))]
async fn open_ro_block_device(
    device: extent_device::DeviceHolder,
    opts: block_device::Options,
) -> Result<Arc<BlockDevice>, Errno> {
    // outside the simulation: `#[cfg(not(madsim))]` runs blocking `BlockDevice` I/O on Tokio's blocking pool.
    tokio::task::spawn_blocking(move || BlockDevice::open_read_only(device, opts))
        .await
        .map_err(|_| Errno::EIO)?
        .map_err(|err| {
            log::error!("cladefsd: BlockDevice::open_read_only on BLOCK_ATTACH: {err:#}");
            block_commit_errno(&err)
        })
}

#[cfg(madsim)]
async fn open_ro_block_device(
    device: extent_device::DeviceHolder,
    opts: block_device::Options,
) -> Result<Arc<BlockDevice>, Errno> {
    BlockDevice::open_read_only_async(device, opts).await.map_err(|err| {
        log::error!("cladefsd: BlockDevice::open_read_only_async on BLOCK_ATTACH: {err:#}");
        block_commit_errno(&err)
    })
}

#[cfg(not(madsim))]
async fn read_block_device(
    blocks: Arc<BlockDevice>,
    offset: u64,
    len: usize,
) -> Result<Vec<u8>, Errno> {
    // outside the simulation: `#[cfg(not(madsim))]` runs blocking `BlockDevice` I/O on Tokio's blocking pool.
    tokio::task::spawn_blocking(move || {
        let mut buf = vec![0u8; len];
        let n = blocks.read(offset, &mut buf)?;
        buf.truncate(n);
        Ok::<_, anyhow::Error>(buf)
    })
    .await
    .map_err(|_| Errno::EIO)?
    .map_err(|err| {
        log::error!("cladefsd: BLOCK_FAULT read({offset:#x}, {len}): {err:#}");
        block_commit_errno(&err)
    })
}

#[cfg(madsim)]
async fn read_block_device(
    blocks: Arc<BlockDevice>,
    offset: u64,
    len: usize,
) -> Result<Vec<u8>, Errno> {
    let mut buf = vec![0u8; len];
    let n = blocks.read_async(offset, &mut buf).await.map_err(|err| {
        log::error!("cladefsd: BLOCK_FAULT read_async({offset:#x}, {len}): {err:#}");
        block_commit_errno(&err)
    })?;
    buf.truncate(n);
    Ok(buf)
}

/// A batch of the queue's entries, and how many of its changes the image has.
struct Batch {
    entries: Vec<QueuedCommit>,
    /// Those made, which a try that failed after them leaves in the image, and the next goes on
    /// from: made again, a write might be past an end the batch's resize set since.
    made: usize,
    /// Whether it ends a commit, or else is a part of one.
    flush: bool,
}

/// Makes the changes of `batch` left in `blocks`, and either flushes or stages them, as it ends a
/// commit or not, holding a `PinnedRuns` lease so dying extents cannot be freed while mapped in
/// `DaxWindow`. Returned with the batch, to be tried again.
#[cfg(not(madsim))]
async fn apply_and_flush_batch(
    blocks: Arc<BlockDevice>,
    batch: Batch,
) -> (Result<Option<block_device::PinnedRuns>, anyhow::Error>, Batch) {
    let flush = batch.flush;
    // outside the simulation: `#[cfg(not(madsim))]` runs blocking `BlockDevice` I/O on Tokio's blocking pool.
    let applied = tokio::task::spawn_blocking(move || {
        let Batch { entries, mut made, flush } = batch;
        let mut apply = || -> anyhow::Result<Option<block_device::PinnedRuns>> {
            for change in entries.iter().flat_map(QueuedCommit::changes).skip(made) {
                match change {
                    Change::Discard(range) => {
                        blocks.discard(range.start, range.end - range.start)?;
                    }
                    Change::Write(offset, bytes) => blocks.write(offset, bytes)?,
                    Change::Resize(size) => blocks.resize(size)?,
                }
                made += 1;
            }
            if !flush {
                blocks.stage()?;
                return Ok(None);
            }
            let pin = blocks.pin_runs();
            blocks.flush()?;
            Ok(Some(pin))
        };
        let applied = apply();
        (applied, Batch { entries, made, flush })
    })
    .await;
    applied.unwrap_or_else(|panicked| {
        let error = anyhow::anyhow!("block image flush panicked: {panicked}");
        (Err(error), Batch { entries: Vec::new(), made: 0, flush })
    })
}

#[cfg(madsim)]
async fn apply_and_flush_batch(
    blocks: Arc<BlockDevice>,
    batch: Batch,
) -> (Result<Option<block_device::PinnedRuns>, anyhow::Error>, Batch) {
    let Batch { entries, mut made, flush } = batch;
    let applied = async {
        for change in entries.iter().flat_map(QueuedCommit::changes).skip(made) {
            match change {
                Change::Discard(range) => {
                    blocks.discard_async(range.start, range.end - range.start).await?;
                }
                Change::Write(offset, bytes) => blocks.write_async(offset, bytes).await?,
                Change::Resize(size) => blocks.resize_async(size).await?,
            }
            made += 1;
        }
        if !flush {
            blocks.stage_async().await?;
            return Ok(None);
        }
        let pin = blocks.pin_runs();
        blocks.flush_async().await?;
        Ok(Some(pin))
    }
    .await;
    (applied, Batch { entries, made, flush })
}

#[cfg(not(madsim))]
async fn abort_staged_blocks(blocks: Arc<BlockDevice>) -> bool {
    // outside the simulation: `#[cfg(not(madsim))]` runs blocking `BlockDevice` rollback on
    // Tokio's blocking pool; a failed or panicked rollback is treated as unrecoverable (`false`).
    tokio::task::spawn_blocking(move || blocks.abort_staged().is_ok()).await.unwrap_or(false)
}

#[cfg(madsim)]
async fn abort_staged_blocks(blocks: Arc<BlockDevice>) -> bool {
    blocks.abort_staged_async().await.is_ok()
}

/// What the flusher is to relocate or free between its commits, which no other's then fall in with,
/// and what it answers.
struct Emptying {
    job: Job,
    done: tokio::sync::oneshot::Sender<anyhow::Result<Option<Relocated>>>,
}

/// Has the flusher at the other end of `flusher` do `job`, unless it ended.
async fn relocate_by_flusher(
    flusher: tokio::sync::mpsc::Sender<Emptying>,
    job: Job,
    mut stopping: Stopping,
) -> anyhow::Result<Option<Relocated>> {
    let (done, answer) = tokio::sync::oneshot::channel();
    let answered = async {
        // The flusher gone, its image is closed or failed: nothing is relocated any more.
        flusher.send(Emptying { job, done }).await.ok()?;
        // As above.
        answer.await.ok()
    };
    tokio::select! {
        biased;
        () = stopping.stopped() => Ok(None),
        answer = answered => answer.unwrap_or(Ok(None)),
    }
}

/// Does the job `emptying` has: relocates, has the window map what replaced the extents dying, and
/// frees them; unless a batch of commits is staged, which its last flushes. The flusher's.
async fn relocate(
    blocks: &Arc<BlockDevice>,
    open_cell: &Arc<OpenCell>,
    peer: &Arc<Peer>,
    emptying: Emptying,
) {
    let Emptying { job, done } = emptying;
    // Nothing is freed while the window may still map it.
    let pin = blocks.pin_runs();
    let free = async move {
        remap_dying(blocks, open_cell, peer, &blocks.dying_extents()).await?;
        drop(pin);
        cladefs_fs::free_dying(blocks).await
    };
    let relocated = cladefs_fs::relocate(blocks, job, Unflushed::Wait, free).await;
    // The relocator may have stopped since.
    drop(done.send(relocated));
}

/// Maps what the last flush has where the window still maps extents of `dying`, whose pin the caller
/// holds, so that they may be freed once it lets go of it (matching `disk_macos.rs`'s board 16110
/// sequence).
async fn remap_dying(
    blocks: &Arc<BlockDevice>,
    open_cell: &Arc<OpenCell>,
    peer: &Arc<Peer>,
    dying: &[extent_device::ExtentId],
) -> Result<(), Errno> {
    if dying.is_empty() {
        return Ok(());
    }
    let ranges = open_cell.mapped_ranges_of_extents(dying)?;
    if !ranges.is_empty() {
        let mut mappings = Vec::new();
        for range in &ranges {
            let len = range.end.saturating_sub(range.start);
            if len == 0 {
                continue;
            }
            let runs = blocks.runs_async(range.start, len).await.map_err(|err| {
                log::error!("cladefsd: listing block image runs during reclaim: {err:#}");
                Errno::EIO
            })?;
            for (run, contents) in runs {
                let run_len = run.end.saturating_sub(run.start);
                if run_len == 0 {
                    continue;
                }
                let mapped = match contents {
                    None | Some(Contents::Zeros) => MappingContents::Zeros,
                    Some(Contents::Extent { extent, offset }) => {
                        MappingContents::Extent { extent, offset }
                    }
                };
                mappings.push(WindowMapping {
                    window_offset: run.start,
                    len: run_len,
                    contents: mapped,
                });
            }
        }
        if !mappings.is_empty() {
            open_cell.map_many_keeping_private(&mappings).await?;
            peer.acks.made_taking().await;
        }
    }
    Ok(())
}

/// Reclaims the dying extents nothing pins, which no window maps any more ([`remap_dying`]).
#[cfg(not(madsim))]
async fn reclaim_dying(blocks: &Arc<BlockDevice>) {
    let blocks = Arc::clone(blocks);
    // outside the simulation: best-effort deferred reclamation on Tokio's blocking pool; any
    // unfreed extents stay listed in the durable root for later reclamation.
    let _ = tokio::task::spawn_blocking(move || {
        let cancel = AtomicBool::new(false);
        blocks.reclaim_deferred_dying(&cancel);
    })
    .await;
}

/// Left to the block device's later flushes.
#[cfg(madsim)]
async fn reclaim_dying(_: &Arc<BlockDevice>) {}

/// Waits for `wait` before a refused batch is tried again, turning away what is to be relocated
/// meanwhile: the cell takes no more of that, and a relocation that waited would keep others of the
/// host from the memory it has, and its cell from having a version made. Its round asks for no more.
async fn turn_away_for(wait: Duration, relocations: &mut tokio::sync::mpsc::Receiver<Emptying>) {
    let turning_away = async {
        while relocations.recv().await.is_some() {}
        // Its relocator stopped.
        std::future::pending::<()>().await;
    };
    // It always times out.
    let _ = tokio::time::timeout(wait, turning_away).await;
}

/// What came of a batch.
#[derive(Clone, Copy)]
enum Outcome {
    /// The cell has it, or, a part of a commit, the image; its window couldn't be mapped anew, for
    /// an errno, if one is given.
    Made(Option<Errno>),
    /// A part of a commit whose end is not to come, dropped.
    Dropped,
    /// Refused, for good or by an answer to who waits for it.
    Failed(Errno),
}

/// Makes `batch` in the image, and the cell: if someone was answered for it, trying again until its
/// cell has it, its client goes, or the cell won't ever take it (see the module's docs).
async fn make_batch(
    queue: &BlockQueue,
    blocks: &Arc<BlockDevice>,
    open_cell: &Arc<OpenCell>,
    peer: &Arc<Peer>,
    mut batch: Batch,
    unmapped: &mut Option<block_device::PinnedRuns>,
    relocations: &mut tokio::sync::mpsc::Receiver<Emptying>,
) -> (Outcome, Vec<QueuedCommit>) {
    let is_answered = batch.entries.iter().all(|entry| entry.sync_reply.is_none());
    let bytes: u64 = batch.entries.iter().map(|entry| entry.bytes.buf.len() as u64).sum();
    let mut tries = None;
    let mut uploads = Uploads::new();
    let outcome = loop {
        let (applied, tried) = apply_and_flush_batch(Arc::clone(blocks), batch).await;
        batch = tried;
        let err = match applied {
            Ok(None) => break Outcome::Made(None),
            // The window maps what it couldn't be made to let go of: nothing is reclaimed any more.
            Ok(Some(_pin)) if unmapped.is_some() => break Outcome::Made(None),
            Ok(Some(pin)) => {
                let dying = blocks.ready_dying_extents();
                if let Err(errno) = remap_dying(blocks, open_cell, peer, &dying).await {
                    *unmapped = Some(pin);
                    break Outcome::Made(Some(errno));
                }
                drop(pin);
                if !dying.is_empty() {
                    reclaim_dying(blocks).await;
                }
                break Outcome::Made(None);
            }
            Err(err) => err,
        };
        let refused = refused_for_now(&err, blocks, open_cell).filter(|_| is_answered);
        let Some(errno) = refused else {
            log::error!("cladefsd: block image flush failed: {err:#}");
            break Outcome::Failed(block_commit_errno(&err));
        };
        let tries = tries.get_or_insert_with(|| {
            log::warn!("cladefsd: block image flush refused, to be tried again: {err:#}");
            Tries::new()
        });
        let (closing, dropped) = {
            let s = queue.lock();
            (s.closing, s.drops_part_in_hand())
        };
        if dropped {
            break Outcome::Dropped;
        }
        if closing {
            log::error!("cladefsd: block image flush dropped, its client gone: {err:#}");
            break Outcome::Failed(errno);
        }
        let mut waits_for_uploads = false;
        if errno == Errno::ENOSPC {
            urge_upload(open_cell);
            uploads.are_at(uploads_pending(open_cell));
            waits_for_uploads = uploads.get_on();
            if uploads.are_no_help() && may_be_full(open_cell, bytes) {
                log::error!("cladefsd: a block image's cell has no room for it: {err:#}");
                break Outcome::Failed(errno);
            }
        }
        if tries.are_stuck() && !waits_for_uploads {
            queue.say_stuck(errno);
        }
        turn_away_for(tries.wait(), relocations).await;
    };
    (outcome, batch.entries)
}

/// Gives up on what is on the queue and in hand, the image failed for `errno`.
fn give_up(queue: &BlockQueue, errno: Errno) {
    let mut waiting = Vec::new();
    // Never permanently poison `failed` with `ENOSPC`: clients treat `ENOSPC` as transient and keep
    // retrying, whereas a dead flusher cannot recover without reconnecting, so report `EIO` once
    // unrecoverable.
    let fatal = if errno == Errno::ENOSPC { Errno::EIO } else { errno };
    {
        let mut s = queue.lock();
        s.in_hand = None;
        s.in_hand_bytes = 0;
        s.given_up = true;
        s.failed.get_or_insert(fatal);
        waiting.extend(s.queue.drain(..).filter_map(|mut entry| entry.sync_reply.take()));
        s.queued_bytes = 0;
        s.buf_pool.clear();
        s.buf_pool_cap = 0;
    }
    for reply in waiting {
        // Waiters may have dropped if connection disconnected.
        let _ = reply.send(Err(fatal));
    }
    queue.flushed.notify(usize::MAX);
}

/// The flusher's hold of its queue. Dropped before the flusher is done, which panicked or was cut
/// short, it gives up what is on the queue: nothing else would answer who waits for it, before whom
/// the connection doesn't close its image.
struct Flushing {
    queue: Arc<BlockQueue>,
    is_done: bool,
}

impl Flushing {
    fn of(queue: &Arc<BlockQueue>) -> Self {
        Self { queue: Arc::clone(queue), is_done: false }
    }
}

impl Drop for Flushing {
    fn drop(&mut self) {
        if !self.is_done {
            give_up(&self.queue, Errno::EIO);
        }
    }
}

/// Background coalescing flusher for one attached writable [`BlockImage`], which relocates between
/// its commits.
async fn run_flusher(
    mut flushing: Flushing,
    mut relocations: tokio::sync::mpsc::Receiver<Emptying>,
    blocks: Arc<BlockDevice>,
    open_cell: Arc<OpenCell>,
    peer: Arc<Peer>,
) {
    let queue = Arc::clone(&flushing.queue);
    // The extents dying that a window still maps, as it couldn't be mapped anew: none is freed.
    let mut unmapped: Option<block_device::PinnedRuns> = None;
    let mut emptying = None;
    loop {
        // The parts taken of a commit whose end was refused go first.
        let drop_parts = queue.lock().drop_parts;
        if drop_parts {
            if !abort_staged_blocks(Arc::clone(&blocks)).await {
                give_up(&queue, Errno::EIO);
                break;
            }
            queue.lock().parts_dropped();
            queue.flushed.notify(usize::MAX);
        }
        // Empty, or its relocator stopped.
        emptying = emptying.or_else(|| relocations.try_recv().ok());
        // Nothing could be freed of what the window can't be made to let go of: turned away then.
        if let Some(emptying) = emptying.take()
            && unmapped.is_none()
        {
            relocate(&blocks, &open_cell, &peer, emptying).await;
            if blocks.is_failed() {
                log::error!("cladefsd: block image failed relocating");
                give_up(&queue, Errno::EIO);
                break;
            }
        }
        // Wait for work or shutdown.
        let linger_deadline = {
            let s = queue.lock();
            if s.queue.is_empty() {
                if s.closing {
                    break;
                }
                None
            } else if s.should_flush_now() {
                Some(None)
            } else {
                let oldest = s.queue.front().expect("checked non-empty").enqueued_at;
                Some(Some(oldest + COALESCE_WINDOW))
            }
        };
        match linger_deadline {
            None => {
                let has_pool = {
                    let s = queue.lock();
                    !s.buf_pool.is_empty()
                };
                let work = async {
                    tokio::select! {
                        biased;
                        () = queue.wake.notified() => {}
                        Some(asked) = relocations.recv() => emptying = Some(asked),
                    }
                };
                if has_pool {
                    if tokio::time::timeout(IDLE_SHRINK_DELAY, work).await.is_err() {
                        let mut s = queue.lock();
                        if s.queue.is_empty() {
                            s.buf_pool.clear();
                            s.buf_pool_cap = 0;
                        }
                    }
                } else {
                    work.await;
                }
                continue;
            }
            Some(Some(deadline)) => {
                let now = tokio::time::Instant::now();
                if deadline > now {
                    tokio::select! {
                        biased;
                        () = queue.wake.notified() => continue,
                        () = tokio::time::sleep_until(deadline) => {}
                    }
                }
            }
            Some(None) => {}
        }

        // Pop the next batch: coalesce consecutive async-acked `flush: true` entries, but keep
        // `sync_reply` entries and `flush: false` staged chunks isolated on their own boundaries.
        let (batch, max_seq) = {
            let mut s = queue.lock();
            if s.queue.is_empty() {
                if s.closing {
                    break;
                }
                continue;
            }
            let mut batch = Vec::new();
            let mut batch_bytes = 0usize;
            let first = s.queue.pop_front().expect("checked non-empty");
            let first_sync = first.sync_reply.is_some();
            let first_flush = first.flush;
            let mut max_seq = first.seq;
            batch_bytes = batch_bytes.saturating_add(first.bytes.buf.len());
            batch.push(first);
            if !first_sync && first_flush {
                while let Some(front) = s.queue.front() {
                    if front.sync_reply.is_some()
                        || !front.flush
                        || batch.len() >= COALESCE_COMMITS
                        || batch_bytes.saturating_add(front.bytes.buf.len()) > COALESCE_BYTES
                    {
                        break;
                    }
                    let next = s.queue.pop_front().expect("front existed");
                    max_seq = next.seq;
                    batch_bytes = batch_bytes.saturating_add(next.bytes.buf.len());
                    batch.push(next);
                }
            }
            s.queued_bytes = s.queued_bytes.saturating_sub(batch_bytes);
            s.in_hand = Some(if first_flush { InHand::Commits } else { InHand::Part });
            s.in_hand_bytes = batch_bytes;
            (Batch { entries: batch, made: 0, flush: first_flush }, max_seq)
        };

        let is_part = !batch.flush;
        let (outcome, mut entries) =
            make_batch(&queue, &blocks, &open_cell, &peer, batch, &mut unmapped, &mut relocations)
                .await;
        let sync_reply = entries.last_mut().and_then(|entry| entry.sync_reply.take());
        // A synchronous commit's failure is its caller's to hear of, and no other's, if the image is
        // as good as it was, its changes undone (board 17396); as is a dropped part's.
        let undone = match &outcome {
            Outcome::Made(_) => false,
            Outcome::Failed(_) if sync_reply.is_none() || open_cell.halted().is_some() => false,
            Outcome::Failed(_) | Outcome::Dropped => {
                !blocks.is_failed() && abort_staged_blocks(Arc::clone(&blocks)).await
            }
        };
        let answer = match outcome {
            Outcome::Made(None) => Ok(()),
            Outcome::Made(Some(unmapped)) => Err(unmapped),
            Outcome::Dropped => Err(Errno::EIO),
            Outcome::Failed(errno) => Err(errno),
        };
        if undone || matches!(outcome, Outcome::Made(_)) {
            let mut s = queue.lock();
            s.in_hand = None;
            s.in_hand_bytes = 0;
            s.flushed_seq = max_seq;
            s.stuck = None;
            s.has_staged = is_part && !undone;
            s.drop_parts &= !undone;
            if let (Outcome::Made(Some(errno)), false) = (&outcome, s.closing) {
                // The window shows what is no more there: it is of no use to its client, but what
                // it was answered for is made.
                s.failed.get_or_insert(*errno);
            }
            for entry in entries {
                s.recycle_buf(entry.bytes);
            }
        } else {
            // Before its caller is answered, whose charge may cover them.
            drop(entries);
            give_up(&queue, answer.err().unwrap_or(Errno::EIO));
        }
        if let Some(reply) = sync_reply {
            let answer = queue.lock().failed.map_or(answer, Err);
            // Caller may have dropped if connection disconnected.
            let _ = reply.send(answer);
        }
        queue.flushed.notify(usize::MAX);
        if queue.lock().given_up {
            break;
        }
    }

    // Roll back any incomplete `BLOCK_COMMIT_MORE` staged batch left on disconnect.
    let needs_abort = queue.lock().has_staged;
    if needs_abort && !blocks.is_failed() {
        // Best-effort rollback on disconnect: reopen orphan recovery also cleans staged extents.
        let _ = abort_staged_blocks(blocks).await;
    }
    queue.lock().parts_dropped();
    flushing.is_done = true;
}

#[cfg(all(test, not(madsim)))]
mod tests {
    use super::*;

    fn a_queue() -> Arc<BlockQueue> {
        let budget = crate::in_flight::DefaultBudget::Fixed(1 << 20);
        Arc::new(BlockQueue::new(Arc::new(crate::in_flight::InFlight::made(budget))))
    }

    /// A part of a commit in the flusher's hands as its end is refused, which the image takes after
    /// all, is read by nobody until it is out again. No scenario of the simulation gets there: what
    /// it fails refuses a cell's commits, not the writes a part is.
    #[test]
    fn a_refused_commits_part_is_not_read_before_it_is_dropped() {
        let queue = a_queue();
        {
            let mut s = queue.lock();
            (s.in_hand, s.stuck) = (Some(InHand::Part), Some(Errno::EIO));
            assert_eq!(s.refuse_commit(), Some(Errno::EIO));
            (s.in_hand, s.has_staged, s.stuck) = (None, true, None);
        }
        assert!(queue.is_behind() && !queue.lock().is_settled());
        queue.lock().parts_dropped();
        assert!(!queue.is_behind() && queue.lock().is_settled());
    }

    /// A flusher that panics, or whose task is cut short, answers who waits behind it, which nothing
    /// else would.
    #[tokio::test]
    async fn a_flusher_cut_short_gives_up_its_queue() {
        let queue = a_queue();
        let (reply, answer) = tokio::sync::oneshot::channel();
        for reply in [None, Some(reply)] {
            let bytes = BudgetedBuf::empty(Arc::clone(&queue.in_flight));
            queue.lock().enqueue(&Asked { runs: &[], size: None, flush: true }, bytes, reply);
        }
        let flushing = Flushing::of(&queue);
        // Never polled, which is cut short sooner than any other.
        drop(async move { drop(flushing) });
        assert_eq!(answer.await, Ok(Err(Errno::EIO)));
        assert_eq!(queue.lock().failed, Some(Errno::EIO));
    }

    /// A relocation asked for as a refused batch waits to be tried again is turned away at once, and
    /// the batch waits no less for it.
    #[tokio::test(start_paused = true)]
    async fn relocations_are_turned_away_as_a_refused_batch_waits() {
        let (relocate, mut relocations) = tokio::sync::mpsc::channel(1);
        let began = tokio::time::Instant::now();
        let asking = async {
            for _ in 0..3 {
                let (done, answer) = tokio::sync::oneshot::channel();
                assert!(relocate.send(Emptying { job: Job::Free, done }).await.is_ok());
                assert!(answer.await.is_err());
            }
            drop(relocate);
            began.elapsed()
        };
        let wait = Duration::from_secs(1);
        let (asked, ()) = tokio::join!(asking, turn_away_for(wait, &mut relocations));
        assert_eq!((asked, began.elapsed()), (Duration::ZERO, wait));
    }

    /// A batch without room is tried as long after the last upload released some as one no upload
    /// was to help, however long they took.
    #[tokio::test(start_paused = true)]
    async fn uploads_that_took_long_leave_a_batch_its_tries() {
        let mut uploads = Uploads::new();
        for at in [Some((1, 0)), Some((2, 0)), Some((2, 1)), None] {
            uploads.are_at(at);
            assert!(!uploads.are_no_help());
            tokio::time::advance(FULL_CELL_TRIES).await;
            assert!(!uploads.get_on());
        }
        assert!(uploads.are_no_help());
    }
}
