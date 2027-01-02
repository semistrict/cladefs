// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The cell. See the crate's docs.

use crate::cell_dirs::Described;
use crate::dir::{Dir, File, not_found};
use crate::extents::{Entry, Extents, Sparse};
use crate::footprint::{Footprint, Pledge};
use crate::framed::{Aligned, Framed, Located, Packed, Source, read_aligned};
use crate::framing::{self, Look, Seen};
use crate::held::{HeldParts, Hold};
use crate::kept::{self, Kept, KeptExtents};
use crate::layout::{
    Change, Data, Description, EXTENTS, Extent, Piece, Place, SEGMENTS, SegmentId, add_piece,
    cell_dir, create_cell_dirs, extent_path, open_extent_path, open_segment_path, segment_path,
};
use crate::pool::{Turn, spawn_turns};
use crate::raw::{RawEncryption, RawFile};
use crate::seals;
use crate::segments::{
    self, Behind, PreparedOpen, SECTOR, Segments, Unframed, Unsectored,
};
use crate::shared::SharedLock;
use crate::state::{
    Framing, Gate, Granted, Holding, Job, Life, Locked, OwnFiles, Packing, Readable, Reader, Space,
    Standing, State, StateSnapshot, Uncommitted, Writable,
};
use crate::sync::{AsyncMutex, AsyncMutexGuard, Event, Mutex, rules};
use crate::queue::{Queue, Queued};
use crate::timings;
use crate::uploads::Closed;
use crate::written;
use anyhow::{Context as _, Error, anyhow, bail, ensure};
use base32_id::Short;
use bucket_cell::cache::Cache;
use bucket_cell::cell::Kind;
use bucket_cell::keys::Ring;
use bucket_cell::layout;
use bucket_cell::recovery::{Places, Seal};
use bucket_cell::trace;
use bucket_cell::wal::{Rebased, Wal};
use extent_device::{ExtentId, OtherCell, SealedExtent};
use extent_frame::segment::{CellId, Chain, Contents, Footer, Location, NewVersion, epoch_of};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::sync::Arc;
use std::time::Duration;

pub(crate) mod capture;
mod commit;
pub(crate) mod ephemeral;
mod framer;
mod handoff;
pub(crate) mod index;
mod opening;
mod punch;
pub(crate) mod takeover;
mod write;

pub use ephemeral::EphemeralOpening;
use index::{Index, keep_indexed};
pub use punch::PunchPins;
use punch::{LocalPunchState, ReadPins};

/// The error of a write the cell has no room for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the extent store is full")]
pub struct NoSpace;

/// cladefs: the error of a version cut of a cell that is not quiescent: changes since its last
/// commit, extents written or freed, which a version holds not, as its guest committed them not
/// (TASK-476, board 14745).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a version of a cell holding changes since its last commit")]
pub struct NotQuiescent;

/// The error of a capacity smaller than what the cell holds: its extents' bytes, and those that
/// writes in progress may add.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the extent store holds {held} bytes, more than {capacity}")]
pub struct TooSmall {
    pub capacity: u64,
    pub held: u64,
}

/// cladefs: the error of a write, or an opening, of an extent of the cell that the cell
/// sealed and freed (TASK-79.6): an extent's ID is its cell's to write once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} was written before: an extent's ID is written once")]
pub struct SpentExtent(pub ExtentId);

/// cladefs: the error of a read of an extent the cell holds whose data is in the bucket, at
/// `location` ([`LocalCell::adopt`]): what the cell's user reads it from.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{extent:?}'s data is in the bucket, at {location:?}")]
pub struct BucketData {
    pub extent: ExtentId,
    pub location: Location,
}

/// The error of I/O at an offset, or of a length, not a multiple of the block size, or empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("unaligned I/O: {len} bytes at {offset}")]
pub struct Unaligned {
    pub offset: u64,
    pub len: u64,
}

/// The error of I/O whose end is past the most bytes an extent holds (`Options::max_extent`), or
/// past the largest offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{len} bytes at {offset}: past the most an extent holds")]
pub struct TooLong {
    pub offset: u64,
    pub len: u64,
}

/// cladefs: the error of a write of an extent of the last sequence, past which no cell's next
/// sequence is, nor a spent run's end (board 2762): refused, as no cell mints it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0:?}: the last sequence, which no extent is of")]
pub struct LastSequence(pub ExtentId);

/// How a cell lays its extents out.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// The most bytes an extent holds, doc-4's `max_extent`: no write or read ends past it. A
    /// sealed extent is read, framed and uploaded whole, so that this bounds what each takes of
    /// memory, whatever its writer asks (TASK-79.2).
    pub max_extent: u64,
    /// The size past which a segment takes no more extents: the next commit closes it, and starts
    /// another. cladefs: between commits it takes writes up to `max_extent` past it, then they go
    /// to another, so that no segment holds more than both together (TASK-79.2).
    pub segment_size: u64,
    /// The age past which a segment holding extents' data takes no more: the next commit closes it.
    pub segment_age: Duration,
    /// The size from which an extent is stored in a file of its own: one sealed at that length or
    /// more.
    pub large_extent: u64,
    /// How many segments' files the cell keeps open between reads. cladefs: and as many of its
    /// sealed extents' own files; and the most extents open in raw files of their own, each holding
    /// one open until its commit, past which an extent written large goes to segments
    /// (board 12555).
    pub open_files: usize,
}

impl Options {
    /// cladefs: the most bytes of data a segment holds: `segment_size`, and a write more, of
    /// `max_extent` at most, before writes go to another. A closed segment is read, framed and
    /// uploaded whole, so that this bounds what each takes of memory, however much is written
    /// between commits (TASK-79.2).
    pub fn segment_limit(&self) -> u64 {
        self.segment_size.saturating_add(self.max_extent)
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            max_extent: 64 << 20,
            segment_size: 32 << 20,
            segment_age: Duration::from_secs(60),
            large_extent: 4 << 20,
            open_files: 64,
        }
    }
}

/// What a cell holds, as doc-4's `INFO` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    /// The most bytes the cell's extents may hold.
    pub capacity: u64,
    /// The bytes its extents hold: each as long as its furthest write.
    pub used: u64,
    /// The bytes it can still take.
    pub available: u64,
    /// One more than the highest sequence number of the cell's extents, freed or not
    /// since it opened; and, as it opened, of those it held. cladefs: those freed before, the
    /// writer's floor is past, each opening's writer minting past its own (doc-7, The head).
    pub next_sequence: u64,
    /// cladefs: of the bytes its extents hold, those of the extents its cell wrote, rather than
    /// inherited from the cells it was forked from, which may share them still (TASK-49).
    pub own: u64,
    /// cladefs: those of the extents it inherited from the cells it was forked from.
    pub inherited: u64,
    /// cladefs: how many extents it holds that its cell wrote (TASK-454): counted as they come
    /// and go, as the bytes are, not by a walk of them.
    pub own_extents: u64,
    /// cladefs: how many it holds that it inherited from the cells it was forked from.
    pub inherited_extents: u64,
}

/// The space a cell's files take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
    /// The segments, and how many there are.
    pub segments: u64,
    pub segment_bytes: u64,
    /// The bytes of extents' data in segments.
    pub live_bytes: u64,
    /// The bytes of the extents stored on their own.
    pub own_bytes: u64,
    /// The bytes the cell's segments' files and the extents' own files take: closed segments and
    /// sealed extents compressed (`extent_frame`).
    pub disk_bytes: u64,
    /// cladefs: the bytes of extents freed whose data stays, for the uploader.
    pub kept_bytes: u64,
}

/// cladefs: a cell directory, taken and claimed for its opening, until it closes.
type Opened<D> = Option<(Claim<D>, Arc<TakenDir<D>>)>;

/// An extent store, open. See the crate's docs.
pub struct LocalCell<D: Dir> {
    /// Its directory, which its framings share.
    dir: Arc<D>,
    block_size: u32,
    cell: CellId,
    /// cladefs: its cell's kind, if it has one (TASK-364, doc-20).
    kind: Option<Kind>,
    /// cladefs: the version of its cell it is at, if it is one (TASK-476).
    version: Option<u64>,
    /// cladefs: the versions its commits cut that its cell's head may not name yet, by the
    /// numbers of the commits cutting them: those of its write-ahead log, and those cut since it
    /// opened, until it learns their commits uploaded ([`LocalCell::local_versions`], TASK-476).
    cuts: Mutex<BTreeMap<u64, NewVersion>>,
    /// cladefs: the URL of the bucket its cell is kept in, if it is kept in one.
    bucket: Option<String>,
    /// Live storage-version ratchet of this cell's owning bucket (board 15225), overriding
    /// `dir.host().bucket().ratchet()` for routed member buckets and observing runtime ratchet
    /// advances without closing or reopening the cell.
    bucket_ratchet: Option<Arc<formats::Ratchet>>,
    /// Its directory, taken for this process ([`Dir::take`]), and claimed for its opening
    /// ([`Dir::claim`]): closing it lets go of both, but of the taking what holds it still
    /// ([`LocalCell::hold_dir`]).
    opened: SharedLock<Mutex<Opened<D>>>,
    options: Options,
    /// cladefs: shared with the framings of its segments, each of which ends itself in it, on a
    /// thread of its own (TASK-153.8).
    state: Arc<SharedLock<Mutex<State<D::File>>>>,
    /// Lock-free mirror of `wal_bytes`, `granted` ceiling, and `failed` updated on every
    /// [`Locked`] drop so `/metrics` and lag checks never stall on `state` (board 7416).
    snapshot: Arc<StateSnapshot>,
    /// Held by a commit.
    committing: AsyncMutex<()>,
    /// cladefs: the host's cache of the bucket's objects, if it has one: what the bucket
    /// acknowledged of the cell's goes into it (TASK-165.8).
    cache: Option<Arc<Cache>>,
    /// cladefs: what holds the parts of its segments packed as they fill, until their framings: the
    /// process's cells', or its own ([`Opening::held`], TASK-400).
    held: Arc<HeldParts>,
    /// Notified when the open segment has no write in progress, and when it closed: what
    /// [`LocalCell::close_now`] and the writes it holds up wait for; cladefs: and as each framing
    /// of a segment ends, which the uploader, forks and the cell's closing wait for.
    idle: Arc<Event>,
    /// Optional uploader wakeup notified whenever a closed segment finishes writing its framed
    /// file, so closed segments upload immediately without waiting for the open-segment interval.
    segment_written: Arc<std::sync::OnceLock<Arc<tokio::sync::Notify>>>,
    /// cladefs: its keys, which its segments and extents stored on their own are encrypted and
    /// read under (TASK-411.3).
    keys: Arc<Ring>,
    /// Set when the cell is closing or its uploader is stopping so background framing retries
    /// terminate instead of holding up shutdown (board 15015, review 245).
    stop_retries: Arc<std::sync::atomic::AtomicBool>,
    /// cladefs: whether it is an ephemeral cell's (doc-25, TASK-698.2).
    ephemeral: bool,
    /// Per-segment active read pins for ephemeral cells and punched bucket-backed cells so
    /// hole punches defer on segments with in-flight located reads (board 15828, board 17310).
    punch_pins: Arc<PunchPins>,
    /// Whether dead parts of its closed segments are given back to the host's disk before its bucket
    /// has the segments, as a bucket-backed cell's are (board 17310).
    local_punch_enabled: bool,
    /// What of them was given back so.
    local_punch: std::sync::Mutex<LocalPunchState>,
    /// cladefs: the simulated host incarnation this cell was opened on, so dropping it as its
    /// host dies skips `close()` just as a killed process does (doc-24, board 16323).
    incarnation: node_local::Incarnation,
    /// The cell is taking the commits that a lost writer's backup peer holds ([`takeover`]): nobody
    /// has it yet, and closed meanwhile, it leaves nothing of them.
    taking_over: std::sync::atomic::AtomicBool,
    /// Held while the records of commits are made for the cell's backup peer, in their order
    /// ([`LocalCell::capture`]): the log that they go in.
    capturing: AsyncMutex<capture::Log>,
    /// Those made, and not sent to the peer yet (pruned as the bucket acknowledges commits).
    peer_wal_outbox: std::sync::Mutex<crate::peer_wal::Outbox>,
}

/// How one bucket-acknowledged upload unit maps back to local WAL segment number(s) in
/// [`LocalCell`] (board 17309).
pub(crate) enum AckSpec {
    /// Single local segment uploaded verbatim (or restamped at a shifted `(bucket_segment,
    /// bucket_epoch)` after an earlier coalesced group, or lazily re-encoded from
    /// `Encryption::Sectors` to compressed `Encryption::Encrypted` inside its upload body —
    /// `reencoded` records whether the body actually re-encoded so incompressible segments still
    /// adopt their local file into `part-cache` with zero copy).
    Single {
        number: u64,
        shifted: Option<(u64, u64)>,
        reencoded: Option<Arc<std::sync::atomic::AtomicBool>>,
    },
    /// Intermediate `Continued` bucket segment of a coalesced upload group (its local segments
    /// release atomically when the group's ending `Coalesced` spec is acknowledged).
    Continued,
    /// Ending bucket segment of a coalesced upload group: releases all `numbers` atomically and
    /// places surviving extents at their repacked bucket `overrides` / `own` locations.
    Coalesced {
        numbers: Vec<u64>,
        overrides: HashMap<ExtentId, Location>,
        own: Vec<(ExtentId, Location)>,
        elided_own: Vec<ExtentId>,
        sizes: Vec<(String, u64)>,
    },
}

impl AckSpec {
    fn numbers(&self) -> &[u64] {
        match self {
            Self::Single { number, .. } => std::slice::from_ref(number),
            Self::Continued => &[],
            Self::Coalesced { numbers, .. } => numbers,
        }
    }
}

/// Located ranges of an extent returned by [`LocalCell::locate`], holding [`ReadPins`] for every
/// referenced ephemeral segment until dropped so concurrent hole punches cannot invalidate
/// in-flight reads through the returned ranges (board 15828, review 473 #2984).
pub struct LocatedParts<F> {
    parts: Vec<Located<F>>,
    _pins: ReadPins,
}

impl<F> std::ops::Deref for LocatedParts<F> {
    type Target = [Located<F>];

    fn deref(&self) -> &Self::Target {
        &self.parts
    }
}

impl<F> AsRef<[Located<F>]> for LocatedParts<F> {
    fn as_ref(&self) -> &[Located<F>] {
        &self.parts
    }
}

/// A cell directory, taken for this process ([`Dir::take`]): let go of once dropped.
struct TakenDir<D: Dir>(Arc<D>);

impl<D: Dir> Drop for TakenDir<D> {
    fn drop(&mut self) {
        self.0.let_go();
    }
}

/// cladefs: a cell directory, claimed for its opening in this process ([`Dir::claim`]): let go of
/// once dropped.
struct Claim<D: Dir>(Arc<D>);

impl<D: Dir> Drop for Claim<D> {
    fn drop(&mut self) {
        self.0.unclaim();
    }
}

/// cladefs: a hold of a cell directory, taken for this process until it is dropped
/// ([`LocalCell::hold_dir`]).
pub struct DirHold<D: Dir> {
    _taken: Arc<TakenDir<D>>,
}

/// RAII guard for purely in-memory quota headroom staged during an in-flight disk growth
/// ([`LocalCell::stage_capacity_growth`]). Dropping the guard before a root-bearing commit clears
/// the staged headroom without touching durable cell state (board 15661, hotbed review 428
/// #2675/#2676).
pub struct CapacityGrowth<D: Dir> {
    state: Arc<SharedLock<Mutex<State<D::File>>>>,
    id: u64,
}

impl<D: Dir> Drop for CapacityGrowth<D> {
    fn drop(&mut self) {
        self.state.with(Mutex::lock).space.clear_staged_capacity(Some(self.id));
    }
}

/// cladefs: whether `err` is a transient host resource or I/O failure (`ENOSPC`, `EDQUOT`,
/// `EMFILE`, `ENFILE`, `ENOMEM`, `ENOBUFS`, `EAGAIN`, or `EIO`; board 15015, hotbed question 666)
/// that should be returned to the caller and retried on the next commit or framing rather than
/// poisoning the open cell (`Standing::Failed`).
///
/// Safe for `EIO` too because `local_cell` opens files `O_DIRECT` and keeps dirty pages in its own
/// userspace `PageCache` (`crate::pages`), which leaves pages dirty on write-back failure instead
/// of discarding them like the Linux page cache.
fn is_transient_os_error(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::StorageFull || host_fs::transient_errno(err, true)
}

/// cladefs: whether any `io::Error` in `error`'s chain is a transient host resource or I/O
/// failure ([`is_transient_os_error`]; board 15015, hotbed question 666).
pub(crate) fn is_transient_io(error: &Error) -> bool {
    error.chain().filter_map(|cause| cause.downcast_ref::<io::Error>()).any(is_transient_os_error)
}

/// Whether any `io::Error` in `error`'s chain carries raw OS `EIO`.
pub(crate) fn is_eio_io(error: &Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<io::Error>())
        .any(|err| err.raw_os_error() == Some(libc::EIO))
}

/// How often background framing tries again what the host refuses before what
/// waits for it is told (board 15015): they go on trying (`Framer::again`).
const MAX_FRAMING_RETRIES: u32 = 20;

/// A write in progress (see [`LocalCell::begin_write`]): its data goes to its file, by
/// [`Write::write`], or by a caller's own I/O of what [`Write::stored`] gives. Dropping it before
/// it is finished abandons it. cladefs: no caller writes its file otherwise: an encrypted cell's
/// raw files are encrypted, a sector at a time, as they write them (TASK-411.5).
pub struct Write<'a, D: Dir> {
    cell: &'a LocalCell<D>,
    extent: ExtentId,
    /// The extent's opening it writes to ([`Uncommitted::open`]): one its free ends drops it.
    opening: u64,
    extent_offset: u64,
    len: u64,
    file: Arc<RawFile<D::File>>,
    offset: u64,
    /// The segment written to, if it isn't the extent's own file.
    segment: Option<SegmentId>,
    /// True when this write overwrites already-written sectors of an open `Packing::Own` extent
    /// via a segment overlay so abandoning it never corrupts the raw file (board 15552).
    own_overlay: bool,
    /// Overlay waste bytes reserved in `Uncommitted::in_flight_wasted` while this write is
    /// outstanding, released on finish or abandonment (review 394 #2394).
    reserved_wasted: u64,
    /// The bytes it reserved, which it may add to the cell.
    grows: u64,
    finished: bool,
    /// cladefs: what it holds of its cell's disk, admitted, until it lands (doc-22).
    pledge: Option<Pledge>,
}

impl<D: Dir> Write<'_, D> {
    /// Writes `data`, the write's bytes from `at` in it, to its file: encrypted, if the cell is,
    /// whole sectors then, as what the cell takes is (TASK-411.8). cladefs: refused past
    /// the write's end.
    pub fn write(&self, data: &[u8], at: u64) -> Result<(), Error> {
        let len = data.len() as u64;
        ensure!(at + len <= self.len, "{len} bytes at {at} of a write of {}", self.len);
        Ok(self.file.write_at(data, self.offset + at)?)
    }

    /// Encrypts `data` in place and writes it to its file at `at` without copying through a second
    /// aligned buffer.
    pub(crate) fn write_in_place(&self, data: &mut [u8], at: u64) -> Result<(), Error> {
        let len = data.len() as u64;
        ensure!(at + len <= self.len, "{len} bytes at {at} of a write of {}", self.len);
        Ok(self.file.write_at_in_place(data, self.offset + at)?)
    }

    /// Records the write, whose data is in the file: reads see it, and the next commit includes
    /// it.
    pub fn finish(mut self) {
        self.finished = true;
        // cladefs: counted (TASK-310).
        written::wrote(written::Kind::Raw, self.len as usize);
        // cladefs: what was written to the open segment, its writing back begun once a MiB or more
        // waits, and waited for once more than WRITTEN_BEHIND_MOST is begun: holding no lock
        // (TASK-221). Failing, its pages wait in memory, to be written back again.
        if let Some(behind) = self.cell.finish_write(&mut self) {
            run_write_behind(behind);
        }
    }

    /// Records the write in memory under an already-held `state` lock without running any blocking
    /// write-behind I/O, so callers can seal and apply deferred frees in a single atomic critical
    /// section (review 1036 #5668/#5671).
    pub(crate) fn finish_in_state(mut self, state: &mut State<D::File>) -> Option<Behind<D::File>> {
        self.finished = true;
        written::wrote(written::Kind::Raw, self.len as usize);
        self.cell.finish_write_in(state, &mut self)
    }
}

fn run_write_behind<F: File>(Behind { raw, begin: (offset, len), wait }: Behind<F>) {
    if let Err(err) = raw.write_behind(offset, len) {
        log::warn!("extent store: writing back {len} bytes at {offset} of a segment: {err}");
    }
    if let Some((offset, len)) = wait
        && let Err(err) = raw.write_back(offset, len)
    {
        log::warn!("extent store: waiting for {len} bytes at {offset} of a segment: {err}");
    }
}

impl<D: Dir> Drop for Write<'_, D> {
    fn drop(&mut self) {
        if !self.finished {
            drop(self.pledge.take());
            self.cell.abandon_write(self);
        }
    }
}

/// Phase at which [`LocalCell::write_and_commit_deferred`] failed so callers can distinguish
/// write-side errors (such as [`SealedExtent`]) from commit-side errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteCommitPhase {
    Write,
    Commit,
}

/// Deferred page-cache write-behind work produced by [`LocalCell::write_and_commit_deferred`].
///
/// Running this after durability + guest wakeup (`on_durable`) keeps synchronous `raw.write_back`
/// waits off the `fsync` critical path for both `Fsync::Ordered` and `Fsync::Wal`.
pub struct WriteBehind<F: File>(Behind<F>);

impl<F: File> WriteBehind<F> {
    /// Enqueues the newly written segment stripe for background write-back and waits on any
    /// older in-flight stripe once the write-behind window fills.
    pub async fn run(self) {
        host_fs::blocking_async(|| run_write_behind(self.0)).await;
    }
}

/// Outcome of [`LocalCell::write_and_commit_deferred`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteCommitResult {
    /// Epoch of the commit just made.
    pub epoch: u64,
    /// True iff `extent` was not open before this call, was written exclusively from offset 0 with
    /// the caller's slices, and was sealed immediately in `epoch` with no concurrent writers.
    pub exact_plaintext: bool,
}

fn copy_slices_at(slices: &[&[u8]], mut at: usize, mut dst: &mut [u8]) {
    for &slice in slices {
        if dst.is_empty() {
            break;
        }
        if at >= slice.len() {
            at -= slice.len();
            continue;
        }
        let avail = &slice[at..];
        let take = avail.len().min(dst.len());
        dst[..take].copy_from_slice(&avail[..take]);
        dst = &mut dst[take..];
        at = 0;
    }
    debug_assert!(dst.is_empty(), "short slice copy into write buffer");
}

/// Where `entry`'s data is.
fn place_of(entry: Entry<'_>) -> Place {
    let entry = match entry {
        Entry::Own(entry) => entry,
        Entry::Bucket(location) => return Place::Bucket(location.clone()),
    };
    match &entry.data {
        Data::Pieces(pieces) => match pieces[..] {
            [piece] if piece.extent_offset == 0 && piece.len == entry.len => Place::Run {
                cell: piece.segment.cell,
                number: piece.segment.number,
                offset: piece.offset,
            },
            _ => Place::Pieces,
        },
        Data::Own => Place::Own,
        Data::Bucket(location) => Place::Bucket(location.clone()),
    }
}

/// cladefs: a cell's writes held back ([`Gate`]) by a waiting commit, or closing between commits,
/// released as its waiting is dropped, should it be, as a cancelled future's is (board 2944).
struct HeldWrites<'a, D: Dir>(Option<&'a LocalCell<D>>);

impl<D: Dir> HeldWrites<'_, D> {
    /// Its waiting done, the hold its waiter's to release.
    fn kept(mut self) {
        self.0 = None;
    }
}

impl<D: Dir> Drop for HeldWrites<'_, D> {
    fn drop(&mut self) {
        if let Some(cell) = self.0 {
            cell.lock().gate.release();
            cell.idle.notify(usize::MAX);
        }
    }
}

/// Deferred mutations collected during `seal_open` so a transient failure on a later extent leaves
/// no stale `own_files` entry, no `Data::Pieces -> Data::Own` mismatch with `Packing::Segment`, no
/// renamed-away raw file, no framing tail bytes inside a writable extent, no prematurely unlinked
/// abandoned raw file, no unbounded staged FDs, and no premature `segment.sealed` entry
/// (board 15015, reviews 245 & 250).
enum StagedOwn<F> {
    /// Framed copy written to `path` from an open raw file (`Packing::Own`, plus any segment
    /// overlay pieces recorded for overwrites of already-written sectors; board 15552), already
    /// fallibly written back and closed so staged sealing holds at most one extra FD at a time and
    /// `OwnFiles` LRU eviction can never lose dirty pages (review 256 #1395/#1396).
    CopyFromRaw {
        extent: ExtentId,
        size: u64,
        old_pieces: Vec<Piece>,
        raw_path: String,
        path: String,
    },
    /// Deferred in-place seal of an open raw file (`Packing::Own`): tail write and hard-link run
    /// only in the final phase after all copies succeed (review 250 #1337/#1338).
    InPlaceFromRaw {
        extent: ExtentId,
        raw: Arc<RawFile<F>>,
        parts: extent_frame::Parts,
        tail: Vec<u8>,
        end: u64,
        raw_path: String,
        path: String,
    },
    /// Framed copy written to `path` from segment pieces (`Packing::Segment` grown >= `large_extent`),
    /// already fallibly written back and closed (review 256 #1395/#1396).
    FromPieces { extent: ExtentId, size: u64, old_pieces: Vec<Piece>, path: String },
}

/// How many framings may wait, the host refusing them for now, before no commit is made to add to
/// them (review 255 #1392, review 256 #1397/#1399).
const MAX_REFUSED_FRAMINGS: usize = 4;

/// Result of `LocalCell::take_closed_or_pending`: distinguishes segments actively being framed on
/// a background thread from caller-thread framing work deferred after a transient OS error
/// (review 255 #1389).
pub(crate) struct ClosedForUpload<F> {
    pub closed: Vec<Closed<F>>,
    /// A background framer thread is running and will notify `segment_written` when done or failed.
    pub waiting_for_background_framer: bool,
    /// Caller-thread framing deferred a transient error with no background worker running, or the
    /// disk refuses the one running for long; the uploader should schedule a retry timer even if a
    /// ready prefix was returned.
    pub deferred_retry: bool,
}

/// Phase-2 result for a `StagedOwn::InPlaceFromRaw` entry: either an open handle (reusing `raw`'s
/// FD after fallible write-back on hard-link) or an already written-back closed fallback copy
/// whose size is recorded (review 255 #1386/#1387, review 256 #1395/#1396).
enum FinalizedInPlace<F> {
    Open(Arc<Framed<F>>),
    Evicted(u64),
}

impl<F> StagedOwn<F> {
    /// Path created on disk during phase 1 (to unlink on rollback), if any.
    fn created_path(&self) -> Option<&str> {
        match self {
            Self::InPlaceFromRaw { .. } => None,
            Self::CopyFromRaw { path, .. } | Self::FromPieces { path, .. } => Some(path),
        }
    }
}

struct StagedSeal<F> {
    own: Vec<StagedOwn<F>>,
    to_place: Vec<ExtentId>,
    /// Open raw files of extents whose only write was abandoned; removed only after all seals in
    /// the batch succeed (review 250 #1339).
    abandoned_raw: Vec<String>,
}

impl<F> Default for StagedSeal<F> {
    fn default() -> Self {
        Self { own: Vec::new(), to_place: Vec::new(), abandoned_raw: Vec::new() }
    }
}

/// cladefs: the error of opening a cell that its maker has yet to say is whole
/// ([`crate::MakingDir`]), as an import fills it (TASK-196).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the cell is not whole: its maker is making it still")]
pub struct Unmade;

/// cladefs: what the bucket holds of the cell it opens (doc-14, Opening a cell; TASK-165.9): its
/// state, as recovery found it once its writer took its head, what the writer found taking it
/// ([`bucket_cell::TakenCell`]), the head, which the cell's write-ahead log is put after, and its
/// writer's chain there, which stamps the cell's footers from then on; or, for a version, its state
/// alone, which nothing writes. And the host's cache of the bucket's objects, if it has one, which
/// what the bucket acknowledged of the cell's goes into. cladefs: and the cell's keys, its cell's
/// and its ancestors' DEKs, which its segments and extents stored on their own are encrypted and
/// read under (`bucket_cell::keys`, TASK-411.3): a writer's, which encrypts, but a version's. And
/// what holds the parts of its segments packed as they fill, which the process's cells share, so
/// that what governs the process's memory lets them go as it runs short (`crate::held`, TASK-400);
/// without, one of the cell's own, which nothing makes let go. An encrypted cell holds none
/// (TASK-411.5).
pub struct Opening {
    pub state: bucket_cell::State,
    /// cladefs: the decoded state `state` started from, if it did, whose map of the extents it
    /// shares ([`bucket_cell::Recovered::layer`]): held by the cell while it is open, so that
    /// the cells of its lineage opened after it find it decoded and share it too (TASK-453).
    pub layer: Option<Arc<bucket_cell::State>>,
    pub taken: Option<bucket_cell::TakenCell>,
    pub cache: Option<Arc<Cache>>,
    pub keys: Arc<Ring>,
    pub held: Option<Arc<HeldParts>>,
}

/// cladefs: the DEK cells kept in no bucket are encrypted under ([`Opening::new`], TASK-411.28):
/// the tests' (`bucket_cell::testing::dek`, of which a test's reader holds the ring), known to all,
/// so that tests, benches and simulations make and reopen them in any process. A host's cells are
/// all kept in a bucket, under DEKs their records keep; none is so.
#[cfg(any(test, feature = "unkept"))]
pub const UNKEPT_DEK: [u8; 32] = [0x7e; 32];

impl Opening {
    /// The opening of `cell`, which the bucket holds nothing of: no commit of it there, and a
    /// writer's chain from its first segment, of epoch 0. Its cell's write-ahead log
    /// follows only if it never had anything acknowledged ([`bucket_cell::Error::Diverged`]):
    /// a cell of the tests' own, of a bucket it never reaches. cladefs: encrypted under
    /// [`UNKEPT_DEK`]: every cell is encrypted (TASK-411.28), and one kept nowhere has no record to
    /// keep a DEK of its own; tests', benches' and simulations'.
    #[cfg(any(test, feature = "unkept"))]
    pub fn new(cell: CellId) -> Self {
        let chain = Chain::new(cell, 0, 0, 0);
        let state = bucket_cell::State::new(cell);
        let taken = bucket_cell::TakenCell::of(Default::default(), &state, chain);
        let keys = Ring::writing_under(cell, extent_frame::Secret::from_bytes(&UNKEPT_DEK));
        Self { state, layer: None, taken: Some(taken), cache: None, keys, held: None }
    }
}

/// cladefs: a cell directory, taken for this process and claimed for its opening
/// ([`LocalCell::recover`]), to be opened as what the bucket holds of its cell says
/// ([`Recovering::open`]): its cell's writer takes the head meanwhile, and recovers it.
pub struct Recovering<D: Dir> {
    dir: Arc<D>,
    taken: Arc<TakenDir<D>>,
    claim: Claim<D>,
    file: Described,
    /// What the directory has of the cell, if it has anything.
    index: Option<Arc<Index>>,
    /// Owning bucket's live storage ratchet, when known from `Bucket::ratchet_shared`
    /// (board 15225).
    bucket_ratchet: Option<Arc<formats::Ratchet>>,
}

/// Metadata observed by strictly read-only inspection of a closed bucket-backed cell
/// (`upload::inspect_cancellable`, board 16190, review 724 #4459): carries only cell metadata and
/// durability counters, never constructing a `LocalCell`/`OpenCell` or exposing synthetic extent
/// coordinates to readers.
#[derive(Clone, Debug)]
pub struct InspectedMetadata {
    pub cell: CellId,
    pub kind: Option<Kind>,
    pub info: Info,
    pub versions: crate::upload::Versions,
    pub root: Vec<u8>,
    pub committed: u64,
    pub durability: Option<crate::upload::InspectedDurability>,
    pub disk_bytes: u64,
    pub disk_charged: u64,
    pub granted: u64,
}

/// A closed bucket-backed cell directory claimed strictly read-only for metadata inspection: holds
/// `dir`, `taken`, `claim`, and the cell it is the directory of, without touching or parsing the
/// local WAL yet (board 16190, review 724 #4455). Local WAL recovery runs lazily during inspection.
pub struct ClaimedReadOnly<D: Dir> {
    dir: Arc<D>,
    _taken: Arc<TakenDir<D>>,
    _claim: Claim<D>,
    file: Described,
}

/// cladefs: what an opening found of a cell, from which it is put together
/// ([`LocalCell::assemble`]): a cell kept in the bucket's ([`Recovering::open`]), or an ephemeral
/// cell's (`Recovering::open_ephemeral`, TASK-698.2).
struct Assembled<D: Dir> {
    options: Options,
    extents: Extents,
    capacity: u64,
    /// Whether the cell said no capacity, its cell's then, which its next commit sets in it.
    restate: bool,
    holding: Holding,
    epoch: u64,
    root: Vec<u8>,
    next_sequence: u64,
    spent: extent_frame::spent::Spent,
    segments: Segments<D::File>,
    own_sizes: HashMap<ExtentId, u64>,
    queue: Queue,
    version: bool,
    cuts: BTreeMap<u64, NewVersion>,
    /// The files in its directory that nothing refers to, and that the host refused to remove.
    unreferenced: Vec<String>,
    cache: Option<Arc<Cache>>,
    held: Option<Arc<HeldParts>>,
    keys: Arc<Ring>,
    ephemeral: bool,
    bucket_ratchet: Option<Arc<formats::Ratchet>>,
    local_punch_enabled: bool,
    local_punch: LocalPunchState,
}

impl<D: Dir> LocalCell<D> {
    /// cladefs: the cell `assembled` says an opening found, in `dir`, taken and claimed, of `cell`
    /// described so (TASK-698.2's refactor of [`Recovering::open`]).
    fn assemble(
        (dir, taken, claim): (Arc<D>, Arc<TakenDir<D>>, Claim<D>),
        (block_size, cell, bucket, kind, version): (
            u32,
            CellId,
            Option<String>,
            Option<Kind>,
            Option<u64>,
        ),
        assembled: Assembled<D>,
    ) -> Self {
        let Assembled {
            options,
            extents,
            capacity,
            restate,
            holding,
            epoch,
            root,
            next_sequence,
            spent,
            segments,
            own_sizes,
            queue,
            version: at_version,
            cuts,
            unreferenced,
            cache,
            held,
            keys,
            ephemeral,
            bucket_ratchet,
            local_punch_enabled,
            local_punch,
        } = assembled;
        // cladefs: its footprint reserves for its own work as it frames and seals: in place, if it
        // is ephemeral (doc-22, board 14868).
        if let Some(footprint) = dir.footprint() {
            footprint.set_reserve(match ephemeral {
                true => crate::footprint::Reserve::ephemeral(),
                false => crate::footprint::Reserve::bucket(),
            });
        }
        let mut uncommitted = Uncommitted::default();
        // cladefs: a cell saying no capacity has the cell's, which its next commit sets in it
        // (TASK-165.3).
        if restate {
            uncommitted.resize(capacity);
        }
        #[cfg(any(test, feature = "audit"))]
        let replay = {
            let lengths = extents.lens().collect();
            let mut replay = crate::state::Replay::of(cell, crate::state::Lengths(lengths));
            (replay.root, replay.spent) = (Some(root.clone()), spent.clone());
            replay.capacity = (!restate).then_some(capacity);
            replay
        };
        let punch_pins = dir.punch_pins();
        let snapshot = Arc::new(StateSnapshot::new(queue.bytes() + segments.open_bytes(), epoch));
        LocalCell {
            dir,
            block_size,
            cell,
            bucket,
            bucket_ratchet,
            kind,
            version,
            cuts: Mutex::new(cuts),
            opened: SharedLock::new("store opening", Mutex::new(Some((claim, taken)))),
            options,
            state: Arc::new(SharedLock::new(
                "store state",
                Mutex::new(State {
                    extents,
                    space: Space::new(capacity, holding),
                    epoch,
                    root,
                    next_sequence,
                    spent,
                    uncommitted,
                    gate: Gate::default(),
                    segments,
                    own_files: OwnFiles::new(own_sizes, options.open_files, keys.clone()),
                    unreferenced,
                    wal: queue,
                    capture: None,
                    version: at_version,
                    kept: KeptExtents::default(),
                    standing: Standing::Open,
                    deferred: Vec::new(),
                    framing: Framing::default(),
                    granted: None,
                    snapshot: Arc::clone(&snapshot),
                    #[cfg(any(test, feature = "audit"))]
                    replay,
                }),
            )),
            snapshot,
            committing: AsyncMutex::new("store commit", ()),
            cache,
            held: held.unwrap_or_default(),
            idle: Arc::new(Event::new()),
            segment_written: Arc::new(std::sync::OnceLock::new()),
            keys,
            stop_retries: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            ephemeral,
            punch_pins,
            local_punch_enabled,
            local_punch: std::sync::Mutex::new(local_punch),
            incarnation: node_local::Incarnation::now(),
            taking_over: std::sync::atomic::AtomicBool::new(false),
            capturing: AsyncMutex::new("cell capture", None),
            peer_wal_outbox: std::sync::Mutex::default(),
        }
    }
}

/// cladefs: a cell's extents as a replay of the footers of its write-ahead log places them over
/// the bucket's ([`Recovering::open`]): sealed in one run of a segment of the log, which
/// `segments` holds by its key in the bucket, or in files of their own. By the run's key, not the
/// segment applied: a commit spanning segments seals its runs in those before (TASK-92.41).
struct Local {
    extents: Extents,
    segments: HashMap<String, SegmentId>,
}

impl Places for Local {
    fn seal(&mut self, extent: ExtentId, seal: Seal) {
        let entry = match seal {
            Seal::Run(Location { key, offset, len }) => {
                let segment = self.segments[&*key];
                let piece = Piece { segment, offset, extent_offset: 0, len };
                Extent { len, data: Data::Pieces(vec![piece]) }
            }
            Seal::Own(location) => Extent { len: location.len, data: Data::Own },
        };
        self.extents.insert(extent, entry);
    }

    fn free(&mut self, extent: ExtentId) {
        self.extents.remove(&extent);
    }
}

/// cladefs: what a relocation did ([`LocalCell::relocate`]): the bytes it relocated, and the
/// commit that names them where they went, if it relocated any: one that changes nothing the
/// guest reads, its state the commit's before it but where they are (doc-27).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Relocated {
    pub bytes: u64,
    pub commit: Option<u64>,
}

/// cladefs: a relocation that failed after it relocated what it says ([`LocalCell::relocate`]),
/// committed: the context of its error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartlyRelocated(pub Relocated);

impl std::fmt::Display for PartlyRelocated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "relocating, {} bytes relocated", self.0.bytes)
    }
}

/// cladefs: an extent of a cell's own segments in the bucket, read by its writer to relocate it
/// ([`LocalCell::relocate`], doc-27): where it was read, and its bytes, as the guest reads them.
#[derive(Clone, Debug)]
pub struct Relocating {
    pub extent: ExtentId,
    pub from: Location,
    pub data: bucket_cell::fetch::ReadChunks,
}

fn bucket_layout_format(
    host: Option<&Arc<crate::Host>>,
    ratchet: Option<&formats::Ratchet>,
) -> Result<u32, formats::gates::GateError> {
    let storage = crate::layout::storage_for(|| host, ratchet);
    bucket_cell::layout::format_for_storage(storage)
}

/// cladefs: the footer of `extent`'s own file, the object it is in the bucket: it names the extent,
/// so that one copied to another's key is refused (`bucket_cell::layout::own_extent`,
/// TASK-411.3).
fn own_footer(
    extent: ExtentId,
    host: Option<&Arc<crate::Host>>,
    ratchet: Option<&formats::Ratchet>,
) -> Result<Vec<u8>, formats::gates::GateError> {
    Ok(bucket_cell::layout::own_extent_footer_as(extent, bucket_layout_format(host, ratchet)?))
}

/// cladefs: the files at the paths of `leaving` leave a cell directory `dir`, the objects in the
/// bucket at their keys, if given: into the host's cache, `cache`, if it takes them, the file
/// renamed; or removed (TASK-165.8). What fails to leave is logged, and removed, the bucket
/// holding it. Returns the paths of those that the host refused to remove.
async fn leave_async<D: Dir>(
    dir: &D,
    cache: Option<&Cache>,
    leaving: Vec<(String, Option<String>)>,
) -> Vec<String> {
    let mut left = Vec::new();
    // Only attempt same-FS `rename(2)` adoption when a cache shard shares this directory's
    // filesystem (`has_disk`). When `part-cache` lives on separate NVMe storage (`cross_device`,
    // board 17308), uploaded segments are seeded from upload buffers and the EBS copy is unlinked.
    let same_fs_cache = cache.filter(|cache| {
        dir.disk().and_then(|disk| disk.dev()).is_none_or(|dev| cache.has_disk(dev))
    });
    for (path, key) in leaving {
        let adopted = match (same_fs_cache, key) {
            (Some(cache), Some(key)) => {
                let prepared = host_fs::blocking_async(|| dir.prepare_give(&path)).await;
                match prepared {
                    Ok(Some(from)) => match cache.adopt(&key, &from).await {
                        Ok(true) => {
                            dir.finish_give(&path);
                            true
                        }
                        Ok(false) => false,
                        Err(err) => {
                            log::warn!("extent store: {path} into the cache, as {key}: {err}");
                            false
                        }
                    },
                    Ok(None) => false,
                    Err(err) => {
                        log::warn!("extent store: {path} into the cache, as {key}: {err}");
                        false
                    }
                }
            }
            _ => false,
        };
        if !adopted
            && let Err(err) = host_fs::blocking_async(|| dir.remove(&path)).await
            && !not_found(&err)
        {
            log::warn!("extent store: failed to remove {path}: {err}");
            left.push(path);
        }
    }
    left
}

impl<D: Dir> LocalCell<D> {
    /// cladefs: the sequence numbers of the cell's own extents it freed once sealed, which it
    /// writes no more ([`SpentExtent`], TASK-79.6).
    pub fn spent(&self) -> Result<extent_frame::spent::Spent, Error> {
        Ok(self.state()?.spent.clone())
    }

    /// Where `extent`'s data is, if the cell holds it.
    pub fn place(&self, extent: ExtentId) -> Result<Option<Place>, Error> {
        Ok(self.state()?.extents.get(&extent).map(place_of))
    }

    /// Returns the unique bucket segment object keys referenced by this cell's inherited
    /// (non-own-cell) in-memory extents, paired with the sum of uncompressed extent bytes each key
    /// holds, ordered by each key's earliest [`ExtentId`] (board 15562, review 372 #2225).
    /// Excludes private extents written by this child cell itself, performs zero disk I/O, and
    /// issues zero bucket `LIST`s.
    /// Returns `(segment_key, live_extent_bytes)` for every bucket segment referenced by this
    /// cell's inherited (parent/ancestor) extents, ordered by lowest extent ID (board 15562).
    pub fn inherited_bucket_segments(&self) -> Result<Vec<(String, u64)>, Error> {
        self.bucket_segments(false)
    }

    /// Returns `(segment_key, live_extent_bytes)` for every bucket segment referenced by this
    /// cell's extents (including the cell's own extents, for read-only version snapshots warmed
    /// ahead of forks via `WarmVersion`; board 15656).
    pub fn all_bucket_segments(&self) -> Result<Vec<(String, u64)>, Error> {
        self.bucket_segments(true)
    }

    fn bucket_segments(&self, include_own: bool) -> Result<Vec<(String, u64)>, Error> {
        let own_cell_id = self.description().cell.id;
        let state = self.state()?;
        let mut by_key: HashMap<String, (ExtentId, u64)> = HashMap::new();
        for (extent, entry) in state.extents.iter() {
            if !include_own && extent.cell == own_cell_id {
                continue;
            }
            if let Place::Bucket(location) = place_of(entry) {
                let len = entry.len();
                by_key
                    .entry(location.key.to_string())
                    .and_modify(|(first, bytes)| {
                        if extent < *first {
                            *first = extent;
                        }
                        *bytes = bytes.saturating_add(len);
                    })
                    .or_insert((extent, len));
            }
        }
        let mut ordered: Vec<(ExtentId, String, u64)> =
            by_key.into_iter().map(|(key, (first, bytes))| (first, key, bytes)).collect();
        ordered.sort_by_key(|(first, _, _)| *first);
        Ok(ordered.into_iter().map(|(_, key, bytes)| (key, bytes)).collect())
    }

    /// cladefs: the URL of the bucket its cell is kept in, as every cell in a host's directory is:
    /// none, of one of memory's (TASK-165.6).
    pub fn bucket(&self) -> Option<&str> {
        self.bucket.as_deref()
    }

    /// cladefs: its cell's kind, if it has one (TASK-364, doc-20).
    pub fn kind(&self) -> Option<Kind> {
        self.kind
    }

    /// cladefs: active storage format ratchet version governing this cell's bucket (doc-28).
    pub fn storage_version(&self) -> u32 {
        if let Some(ratchet) = &self.bucket_ratchet {
            return ratchet.storage();
        }
        let opened = self.opened.with(Mutex::lock);
        match opened.as_ref() {
            Some((claim, _)) => crate::layout::storage_for(|| claim.0.host(), None),
            None => formats::gates::CURRENT_STORAGE,
        }
    }

    /// cladefs: its keys, its cell's and its ancestors' DEKs, which it encrypts and reads under
    /// (TASK-411.3): every cell's encrypted (TASK-411.28).
    pub fn keys(&self) -> &Arc<Ring> {
        &self.keys
    }

    /// cladefs: holds the cell directory taken for this process until what it returns is dropped,
    /// as the cell open does: for what outlives the cell's closing and still writes in the
    /// directory, as its uploader does as it stops (TASK-129). Fails once it is closed.
    pub fn hold_dir(&self) -> Result<DirHold<D>, Error> {
        let opened = self.opened.with(Mutex::lock);
        let (_, taken) = opened.as_ref().ok_or_else(|| anyhow!("cell {} is closed", self.cell))?;
        Ok(DirHold { _taken: taken.clone() })
    }

    /// cladefs: commits a commit whose segment's footer names the version `cut` cut at
    /// its end, a name for the cell's state as of the guest's last commit, which the
    /// acknowledgement naming the segment names in the cell's head (doc-18, TASK-476). Its segment
    /// closes at the commit, which commits nothing of the guest's: what it has open stays open,
    /// unsealed, and what it changed since its last commit (frees, a root, a capacity) stays for
    /// its next, as a relocation's commit leaves them (boards 14745, 14746). If `quiescent`, the
    /// cell must be at rest, nothing changed since its last commit ([`LocalCell::at_rest`]), so
    /// that the version holds all its guest wrote, as a VM snapshot's must: refused otherwise
    /// ([`NotQuiescent`]), as is any while the guest filled a segment since its last commit, whose
    /// runs only its own commit records. Checked under the state's lock, which frees and writes
    /// take too: none lands between the check and the commit. Returns the commit's number: the
    /// version is local until the bucket acknowledges it ([`LocalCell::local_versions`]).
    pub async fn commit_version(&self, cut: NewVersion, quiescent: bool) -> Result<u64, Error> {
        self.commit_version_inner(cut, quiescent, None).await
    }

    async fn commit_version_inner(
        &self,
        cut: NewVersion,
        quiescent: bool,
        explicit_capacity: Option<u64>,
    ) -> Result<u64, Error> {
        let committing = self.acquire_committing().await?;
        let epoch = {
            let mut state = self.between_writes(&committing).await?;
            if quiescent && !state.uncommitted.is_quiet() {
                bail!(NotQuiescent);
            }
            if state.segments.has_full() {
                return Err(anyhow::Error::new(NotQuiescent)
                    .context("its guest filled a segment since its last commit"));
            }
            let cut_in =
                crate::upload::blocking(|| self.cut_in(&mut state, cut, explicit_capacity));
            if let Err(error) = &cut_in
                && !is_transient_io(error)
            {
                state.fail(error);
            }
            cut_in.context("committing the extent store's version")?;
            state.epoch
        };
        self.cuts.lock().unwrap().insert(epoch, cut);
        failpoint!("version::committed");
        Ok(epoch)
    }

    /// cladefs: the versions its commits cut whose commits are later than `uploaded`, the number of
    /// the last commit the bucket acknowledged, each by its commit's number: local, its cell's
    /// head naming them not yet (TASK-476). Those uploaded it forgets.
    pub fn local_versions(&self, uploaded: u64) -> Vec<(u64, NewVersion)> {
        let mut cuts = self.cuts.lock().unwrap();
        cuts.retain(|&commit, _| commit > uploaded);
        cuts.iter().map(|(&commit, &cut)| (commit, cut)).collect()
    }

    /// cladefs: forgets the local versions `ids` names: their commits stay, and the bucket's head
    /// names them as they are acknowledged, which their dropping then drops (TASK-476).
    pub fn forget_versions(&self, ids: &BTreeSet<u64>) {
        self.cuts.lock().unwrap().retain(|_, cut| !ids.contains(&cut.id));
    }

    /// cladefs: the version of its cell it is at, if it is one (TASK-476).
    pub fn version(&self) -> Option<u64> {
        self.version
    }

    /// The cell directory.
    pub fn dir(&self) -> &D {
        &self.dir
    }

    /// cladefs: what holds the parts of its segments packed as they fill ([`Opening::held`],
    /// TASK-400).
    pub fn held_parts(&self) -> &Arc<HeldParts> {
        &self.held
    }

    /// The cell's immutable ID, read without acquiring `LocalCell::state` (review 494 #3103).
    pub fn cell(&self) -> CellId {
        self.cell
    }

    /// Holds `LocalCell::state` for tests verifying lock-free metrics paths (review 494 #3103).
    #[cfg(any(test, feature = "testing"))]
    pub fn hold_state_for_test(&self) -> impl Drop + '_ {
        self.lock()
    }

    /// The cell, as its user sees it.
    pub fn description(&self) -> Description {
        Description {
            block_size: self.block_size,
            capacity: self.lock().space.capacity(),
            cell: self.cell,
        }
    }

    /// The state, locked, failed or not: audited as it is let go, in the builds of the tests
    /// ([`Locked`], TASK-160.16).
    fn lock(&self) -> Locked<'_, D::File> {
        Locked::new(self.state.with(Mutex::lock))
    }

    /// The state, to read: unless the cell failed ([`Readable`], TASK-160.19).
    fn state(&self) -> Result<Readable<'_, D::File>, Error> {
        Readable::check(self.lock(), self.cell)
    }

    /// The state, to change: unless the cell failed, or the cell is closed, or a version
    /// ([`Writable`]), checked again by its waits, which let it go meanwhile (TASK-83).
    fn writable(&self) -> Result<Writable<'_, D::File>, Error> {
        Writable::check(self.lock(), self.cell)
    }

    /// cladefs: the state, locked, once `ready` says so of it: waited for holding no thread, as
    /// what it waits for, done on another thread or task, says it changed (`idle`, board 2944).
    /// It listens before it looks, so that a change after its look wakes it.
    async fn lock_when(&self, ready: impl Fn(&State<D::File>) -> bool) -> Locked<'_, D::File> {
        loop {
            let changed = self.idle.listen();
            // In a scope of its own, which ends before the await: a guard dropped there, not
            // merely dropped, is held across no await, which the future's sending needs.
            {
                let state = self.lock();
                if ready(&state) {
                    return state;
                }
            }
            changed.await;
        }
    }

    /// cladefs: the state, locked, once `busy` says nothing of it, new writes held back meanwhile
    /// ([`Gate`]) by its caller, which held them, its own state let go: as a commit, or a closing
    /// between commits, waits for the writes in progress, waiting as [`LocalCell::lock_when`] does.
    /// Its waiting dropped, as a future cancelled is, the hold goes with it. Its caller then lets
    /// the writes go on. No guard given it, so that its future is the caller's to send.
    async fn lock_holding_writes(
        &self,
        busy: impl Fn(&State<D::File>) -> bool,
    ) -> Locked<'_, D::File> {
        let held = HeldWrites(Some(self));
        let state = self.lock_when(|state| !busy(state)).await;
        held.kept();
        state
    }

    /// Stops any in-progress transient framing retries so close or uploader stop never hangs
    /// behind a persistent host error (board 15015, review 245).
    pub(crate) fn stop_framing_retries(&self) {
        self.stop_retries.store(true, std::sync::atomic::Ordering::Release);
    }

    /// cladefs: says the cell is closing, as [`LocalCell::close`] does first, or what closes it
    /// before it, its uploader's last uploads (TASK-644): an opening of the cell in this process
    /// meanwhile waits for it, rather than fail as at a second opening (TASK-648), as does what
    /// waits for its close ([`crate::closed_on`]).
    pub fn closing(&self) {
        if let Some((claim, _)) = self.opened.with(Mutex::lock).as_ref() {
            claim.0.closing();
        }
    }

    /// Closes the cell: another opening may follow, and this one reads what it holds, as caches of
    /// its extents may still, and changes nothing. What its bucket lacks of it stays in its
    /// directory, its host keeping the index that the next opening here finds it by ([`Index`]).
    ///
    /// Closed whatever happens. Fails if it can't be indexed, as a cell that failed can't, and its
    /// bucket lacks commits of it: they are lost, which its host remembers
    /// ([`crate::Host::lost_commits`], board 19668), as no one is to take what is left for the cell
    /// unawares.
    pub async fn close(&self) -> Result<(), Error> {
        self.close_having(0).await
    }

    /// [`LocalCell::close`], of a cell whose commits up to `elsewhere` its bucket has, or its backup
    /// peer: those are not lost.
    pub async fn close_having(&self, elsewhere: u64) -> Result<(), Error> {
        self.close_as(Some(elsewhere)).await
    }

    /// Closes the cell, which nobody needs any more, whatever its bucket lacks of it.
    pub async fn discard(&self) {
        // It fails of what it was to leave alone.
        let _ = self.close_as(None).await;
    }

    /// cladefs: what the cell's last opening closed without, which nobody goes on without yet
    /// ([`LocalCell::go_on_without_lost`]), if anything.
    pub fn lost_before(&self) -> Option<crate::LostCommits> {
        self.dir.host()?.lost.get(self.dir.footprint()?.path()?)
    }

    /// cladefs: its user goes on from the state it opened with, as after a crash of its host: what
    /// the cell's last opening closed without, which its host remembers no more, if anything.
    pub fn go_on_without_lost(&self) -> Option<crate::LostCommits> {
        self.dir.host()?.lost.remove(self.dir.footprint()?.path()?)
    }

    /// Closes the cell, leaving what its bucket lacks for its next opening, or saying that it is lost,
    /// if `leaving`: the last commit that is elsewhere too.
    async fn close_as(&self, leaving: Option<u64>) -> Result<(), Error> {
        if self.lock().standing.is_closed() {
            return Ok(());
        }
        self.closing();
        fail::fail_point!("cell::closing");
        let leaving = leaving.filter(|_| !self.is_taking_over());
        if leaving.is_some() && self.is_ephemeral() {
            // Who had it may have gone between a change and its commit. Failing, it can't be indexed,
            // which says so below.
            let _ = self.take_back_uncommitted().await;
        }
        // No commit, write or closing of a segment begins from here on. A commit in progress,
        // waiting for writes, goes on whole first (`close_waits_for_commits`, review 255 #1384).
        {
            let _committing = match rules().close_waits_for_commits {
                true => Some(self.committing.lock().await),
                false => None,
            };
            let mut state = self.lock();
            if state.standing.is_closed() {
                return Ok(());
            }
            state.standing.begin_closing();
        }
        let left = match leaving {
            Some(elsewhere) => self.leave(elsewhere).await,
            None => Ok(()),
        };
        // A framing its disk refuses still ends now.
        self.stop_framing_retries();
        // What it defers fails the segment's framing alone, which nothing waits for.
        let _ = self.kick_deferred_framing();
        // cladefs: once no segment is being framed, whatever closed it, and no part is looked at
        // ahead, which would go on in the directory of the cell opened next (TASK-41.1, TASK-79.99,
        // TASK-426): each framing ends itself, and the segments say which are running
        // (TASK-153.8).
        let mut quiet: fn(&State<D::File>) -> bool = |_| true;
        if rules().close_waits_for_framings {
            quiet = |state| state.segments.framings().is_empty() && !state.framing.running;
        }
        {
            let mut state = self.lock_when(quiet).await;
            state.standing.close();
            // cladefs: release any active host grant pledge before dropping the directory claim so a
            // closed cell held by a stale Arc never leaks tenant or disk quota (board 15063).
            state.granted = None;
        }
        // cladefs: clear open reserve while still holding the directory claim so a closed LocalCell
        // kept alive by a reader never wipes a reopened cell's reserve on drop (board 5442).
        let mut opened = self.opened.with(Mutex::lock);
        if opened.is_some() {
            if let Some(footprint) = self.dir.footprint() {
                footprint.set_open(0);
            }
            drop(opened.take());
        }
        left
    }

    /// Leaves what its bucket lacks of the cell, which is closing, to its next opening here; or has
    /// its host remember that the commits past `elsewhere` are lost, if it can't.
    async fn leave(&self, elsewhere: u64) -> Result<(), Error> {
        let (committed, acknowledged, lacks) = {
            let state = self.lock();
            let acknowledged = state.wal.start().map_or(0, epoch_of);
            let lacks = !state.wal.is_empty() || state.segments.has_commits(state.epoch);
            (state.epoch, acknowledged, lacks && !state.version)
        };
        if !lacks && !self.is_ephemeral() {
            return Ok(());
        }
        let on_host = self.dir.host().zip(self.dir.footprint().and_then(|of| of.path()));
        // One deleted, or moved away, lacks nothing that anyone asks for.
        let on_host = on_host.filter(|(host, path)| host.cell_at(path).is_some());
        let why = match self.indexed().await {
            Ok(index) => {
                if let Some((host, path)) = on_host {
                    host.indexes.set(path, Arc::new(index));
                }
                return Ok(());
            }
            Err(why) => why,
        };
        let kept = acknowledged.max(elsewhere);
        if committed <= kept {
            return Ok(());
        }
        let lost = crate::LostCommits { cell: self.cell, committed, kept };
        log::error!("extent store: {lost}: {why:#}");
        if let Some((host, path)) = on_host {
            host.lost.set(path, lost);
        }
        Err(why.context(lost))
    }

    /// Where the `len` bytes at `offset` in `extent` are: in files, or zeros, where nothing was
    /// written, which is anything past the extent's end. Returns [`LocatedParts`], keeping every
    /// referenced ephemeral segment pinned against hole punching until dropped (board 15828,
    /// review 473 #2984).
    pub fn locate(
        &self,
        extent: ExtentId,
        offset: u64,
        len: u64,
    ) -> Result<LocatedParts<D::File>, Error> {
        let (parts, _pins) = self.locate_entry(extent, offset, len, Reader::Own)?;
        Ok(LocatedParts { parts, _pins })
    }

    /// Where the bytes are, as [`LocalCell::locate`] says, of an extent `reader` may read, along
    /// with a [`ReadPins`] guard that pins every referenced ephemeral segment against hole
    /// punching until the caller finishes reading (board 15828).
    fn locate_entry(
        &self,
        extent: ExtentId,
        offset: u64,
        len: u64,
        reader: Reader,
    ) -> Result<(Vec<Located<D::File>>, ReadPins), Error> {
        self.check_io(offset, len)?;
        let mut state = self.state()?;
        let entry = state.entry_for(extent, reader)?;
        let mut pins = ReadPins::new(Arc::clone(&self.punch_pins));
        let parts = self.parts_locked(&mut state, extent, &entry, offset, len, &mut pins)?;
        Ok((parts, pins))
    }

    /// Where the `len` bytes at `offset` in `extent`, `entry` its entry, are, holding the state.
    fn parts_locked(
        &self,
        state: &mut State<D::File>,
        extent: ExtentId,
        entry: &Extent,
        offset: u64,
        len: u64,
        pins: &mut ReadPins,
    ) -> Result<Vec<Located<D::File>>, Error> {
        let end = offset + len;
        let held_end = end.min(entry.len).max(offset);
        let unpacked = crate::framed::unpacked_for(self.dir.host());
        let mut parts = Vec::new();
        match &entry.data {
            Data::Own => {
                if held_end > offset {
                    if let Some(Packing::Own(file)) = state.uncommitted.packing(extent).cloned() {
                        let overlays = state.uncommitted.own_overlays(extent);
                        if overlays.is_empty() {
                            for (seg_start, seg_end, is_init) in
                                state.uncommitted.own_read_ranges(extent, offset, held_end)
                            {
                                if is_init {
                                    Source::Raw(file.clone()).locate(
                                        seg_start,
                                        seg_end - seg_start,
                                        &unpacked,
                                        &mut parts,
                                    )?;
                                } else {
                                    parts.push(Located::Zeros(seg_end - seg_start));
                                }
                            }
                        } else {
                            for (start, end, source) in paint(&overlays, offset, held_end) {
                                match source {
                                    Some((number, at)) => {
                                        if self.ephemeral.is_some() || self.local_punch_enabled {
                                            pins.pin(number.number);
                                        }
                                        let source = self.segment_file(state, number)?;
                                        source.locate(at, end - start, &unpacked, &mut parts)?;
                                    }
                                    None => {
                                        for (seg_start, seg_end, is_init) in
                                            state.uncommitted.own_read_ranges(extent, start, end)
                                        {
                                            if is_init {
                                                Source::Raw(file.clone()).locate(
                                                    seg_start,
                                                    seg_end - seg_start,
                                                    &unpacked,
                                                    &mut parts,
                                                )?;
                                            } else {
                                                parts.push(Located::Zeros(seg_end - seg_start));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        let source = self.own_source(state, extent)?;
                        source.locate(offset, held_end - offset, &unpacked, &mut parts)?;
                    }
                }
            }
            Data::Bucket(location) => bail!(BucketData { extent, location: location.clone() }),
            Data::Pieces(pieces) => {
                for (start, end, source) in paint(pieces, offset, held_end) {
                    match source {
                        None => parts.push(Located::Zeros(end - start)),
                        Some((number, at)) => {
                            if self.ephemeral.is_some() || self.local_punch_enabled {
                                pins.pin(number.number);
                            }
                            let source = self.segment_file(state, number)?;
                            source.locate(at, end - start, &unpacked, &mut parts)?;
                        }
                    }
                }
            }
        }
        if end > held_end {
            parts.push(Located::Zeros(end - held_end));
        }
        Ok(parts)
    }

    /// Reads `parts` into `buf`, as long as they are.
    fn read_parts(&self, parts: &[Located<D::File>], buf: &mut [u8]) -> Result<(), Error> {
        let mut at = 0;
        for part in parts {
            let len = part.len() as usize;
            let out = &mut buf[at..at + len];
            match part {
                Located::Data { file, offset, len } => {
                    let len = *len as usize;
                    const MAX_READ_SCRATCH: usize = 256 << 10;
                    if len > MAX_READ_SCRATCH {
                        // Oversized direct read: use a scoped allocation so an `EIO` or panic
                        // never retains a multi-megabyte buffer in the scratch pool
                        // (review 1031 #5657).
                        let mut data = Aligned::new(len);
                        file.read_at(data.as_mut_slice(), *offset)?;
                        out.copy_from_slice(data.as_slice());
                    } else {
                        let mut aligned = crate::framed::take_read_scratch(len);
                        let res = file.read_at(&mut aligned.as_mut_slice()[..len], *offset);
                        if res.is_ok() {
                            out.copy_from_slice(&aligned.as_slice()[..len]);
                        }
                        crate::framed::give_read_scratch(
                            aligned,
                            MAX_READ_SCRATCH + crate::framed::ALIGNMENT,
                        );
                        res?;
                    }
                }
                Located::Packed { part, skip, .. } => {
                    let bytes = self.read_packed(part)?;
                    out.copy_from_slice(&bytes[*skip as usize..*skip as usize + len]);
                }
                Located::Unpacked { bytes, skip, .. } => {
                    out.copy_from_slice(&bytes[*skip as usize..*skip as usize + len]);
                }
                Located::Zeros(_) => out.fill(0),
            }
            at += len;
        }
        Ok(())
    }

    /// A part of a framed file, read, checked and unpacked.
    pub fn read_packed(
        &self,
        part: &Packed<D::File>,
    ) -> Result<bucket_cell::fetch::PartBytes, Error> {
        let stored = read_aligned(&*part.file, part.stored().offset, part.stored().len as usize)?;
        self.unpack(part, stored)
    }

    /// A part of a framed file, unpacked from `stored`, its stored bytes and any after them, read
    /// from its file, checked against its CRC; reads of it find it unpacked for a while.
    pub fn unpack(
        &self,
        part: &Packed<D::File>,
        stored: Aligned,
    ) -> Result<bucket_cell::fetch::PartBytes, Error> {
        let unpacked = crate::framed::unpacked_for(self.dir.host());
        part.unpack(stored, &unpacked)
    }

    /// cladefs: grants its guest `ceiling` bytes to hold (board 14982), as `INFO`'s `used` counts
    /// them, its own and inherited, with writes in progress: its footprint holds what the rest of
    /// it would charge its disk, filled with new extents ([`Reserve::admitted`]), admitted as a
    /// write is if more than it held, so that its writes within it are never refused for room
    /// after. Refused ([`DiskFull`]), the grant stays as it was. Past its capacity, its capacity;
    /// none, at 0. A cell no disk counts holds nothing for it, and refuses nothing anyway.
    ///
    /// [`Reserve::admitted`]: crate::footprint::Reserve::admitted
    /// [`DiskFull`]: crate::footprint::DiskFull
    pub fn grant(&self, ceiling: u64) -> Result<(), Error> {
        let mut state = self.writable()?;
        let state = &mut *state;
        let ceiling = ceiling.min(state.space.capacity());
        let footprint = match self.dir.footprint() {
            Some(footprint) if ceiling > 0 => footprint,
            _ => {
                state.granted = (ceiling > 0).then_some(Granted { ceiling, pledge: None });
                return Ok(());
            }
        };
        let wanted = Self::granted_rest(state, footprint, ceiling);
        let held = state.granted.as_ref().and_then(|granted| granted.pledge.as_ref());
        let more = wanted.saturating_sub(held.map_or(0, Pledge::bytes));
        // Refused, the grant stays as it was.
        let more = footprint.admit_held(more)?;
        let pledge = match state.granted.take().and_then(|granted| granted.pledge) {
            Some(mut pledge) => {
                pledge.join(more);
                pledge
            }
            None => more,
        };
        state.granted = Some(Granted { ceiling, pledge: Some(pledge) });
        Self::regrant(state);
        Ok(())
    }

    /// cladefs: what its guest was granted to hold, if anything (board 14982). Reads the lock-free
    /// snapshot updated on every state lock release so `/metrics` scrapes never block behind
    /// commits holding `LocalCell::state` (board 7416).
    pub fn granted(&self) -> Result<Option<u64>, Error> {
        let ceiling = self.snapshot.granted.load(std::sync::atomic::Ordering::Acquire);
        self.snapshot.check_whole()?;
        Ok((ceiling > 0).then_some(ceiling))
    }

    /// cladefs: what `footprint` holds for the rest of a grant of `ceiling` bytes, as `state`
    /// holds them: what that much more of new extents would charge it, on its counts as they are
    /// (board 14982).
    fn granted_rest(state: &State<D::File>, footprint: &Footprint, ceiling: u64) -> u64 {
        let rest = ceiling.saturating_sub(state.space.unavailable(state.uncommitted.wasted()));
        footprint.admitted(rest, rest)
    }

    /// cladefs: has its grant's pledge hold the rest of its grant, as `state` holds it now: shrinks
    /// unconditionally as writes consume it, and only grows back through [`Footprint::admit_held`]
    /// so freed extents still kept on disk cannot expand the pledge past doc-22 limits (board
    /// 14982, hotbed review 253).
    fn regrant(state: &mut State<D::File>) {
        let Some((ceiling, footprint, current)) = state.granted.as_ref().and_then(|granted| {
            let pledge = granted.pledge.as_ref()?;
            Some((granted.ceiling, pledge.footprint().clone(), pledge.bytes()))
        }) else {
            return;
        };
        let rest = Self::granted_rest(state, &footprint, ceiling);
        if rest <= current {
            if let Some(Granted { pledge: Some(pledge), .. }) = state.granted.as_mut() {
                pledge.shrink(rest);
            }
            return;
        }
        if let Ok(more) = footprint.admit_held(rest - current)
            && let Some(Granted { pledge: Some(pledge), .. }) = state.granted.as_mut()
        {
            pledge.join(more);
        }
    }

    /// Frees `extent`, which may be open, if the cell holds it.
    pub fn free(&self, extent: ExtentId) -> Result<(), Error> {
        let mut state = self.writable()?;
        let state = &mut *state;
        // Handle an open `Packing::Own` raw file BEFORE mutating `uncommitted`/`extents`:
        // - If no concurrent `Write` or reader holds the `Arc<RawFile>` (`strong_count == 1`),
        //   unlink its opening-specific raw file immediately and propagate non-`NotFound` errors
        //   so the caller sees the failure and state stays intact for retry (review 273 #1515).
        //   Unlinking before dropping `raw` also marks the cached file unlinked so dirty pages are
        //   discarded instead of written back on close.
        // - If another handle still pins the inode (`strong_count > 1`), keep the opening-specific
        //   path in `unreferenced` so `Footprint` keeps charging its allocated
        //   blocks until the cell is tidied, which removes it without colliding with any later
        //   reopening of `extent` (board 15270, review 273 #1514).
        let mut defer_unlink: Option<String> = None;
        if let Some((Packing::Own(raw), opening)) = state.uncommitted.opening_ref(extent) {
            let path = open_extent_path(extent, opening);
            if Arc::strong_count(raw) == 1 {
                if let Err(err) = self.dir.remove(&path)
                    && err.kind() != io::ErrorKind::NotFound
                {
                    return Err(err).with_context(|| format!("removing freed open extent {path}"));
                }
            } else {
                defer_unlink = Some(path);
            }
        }
        let removed = state.uncommitted.remove(extent);
        let was_open = removed.is_some();
        let own_overlays = removed.map(|(_, overlays)| overlays).unwrap_or_default();
        if was_open {
            self.idle.notify(usize::MAX);
        }
        if let Some(path) = defer_unlink {
            state.unreferenced.push(path);
        }
        let Some(entry) = state.extents.remove(&extent) else {
            for piece in &own_overlays {
                state.segments.let_go(piece);
                state.uncommitted.let_go(piece.len);
            }
            return Ok(());
        };
        if was_open {
            state.uncommitted.shrank(entry.len);
            if let Some(footprint) = self.dir.footprint() {
                footprint.set_open(state.uncommitted.open_bytes());
            }
        }
        // cladefs: sealed, the cell's own is written no more (TASK-79.6).
        if !was_open && extent.cell == self.cell.id {
            state.spent.insert(extent.sequence);
        }
        state.space.removed(entry.len, extent.cell == self.cell.id);
        state.uncommitted.push(Change::Free(extent));
        // A sealed one's data stays until the uploader has what it needs of it. cladefs: an open
        // one's goes at once:
        // no commit held it, so that no reader needs it, and what it took of segments is dead
        // space, counted so (TASK-79.2). Of a file of its own it has none, which its seal would
        // have made, and its raw file was removed above: nothing else of it to let go of, which
        // would take the file the extent's next opening seals at that path (TASK-79.1). What it
        // took of either its writer wasted, until the next commit (TASK-79.2).
        if !was_open {
            state.segments.displace(extent, &entry.data);
            // cladefs: for the bucket, until the commit that frees it is acknowledged there, as the
            // segment holding its seal is by then (TASK-165.9).
            let uploader = rules().keep_frees;
            state.kept.insert(extent, Kept { entry, freed: kept::PENDING, uploader });
        } else {
            match &entry.data {
                Data::Pieces(pieces) => {
                    for piece in pieces {
                        state.segments.let_go(piece);
                        state.uncommitted.let_go(piece.len);
                    }
                }
                Data::Own => {
                    for piece in &own_overlays {
                        state.segments.let_go(piece);
                        state.uncommitted.let_go(piece.len);
                    }
                    state.uncommitted.let_go(entry.len);
                }
                Data::Bucket(_) => {
                    unreachable!("an open extent's data is in segments or a raw file")
                }
            }
        }
        Self::regrant(state);
        Ok(())
    }

    /// cladefs: reads `buf.len()` bytes at `offset` in `extent`, held, or freed and kept: for
    /// the bucket, until the commit that freed it is acknowledged there (TASK-165.9).
    pub fn read_kept(&self, extent: ExtentId, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        ensure!(!self.keys.is_revoked(), "cell keys revoked");
        self.read_into_entry(extent, offset, buf, Reader::Kept)
    }

    /// cladefs: whether this local cell has entered a permanent failed state (`state.fail()`,
    /// review 288 finding 1655).
    pub fn is_failed(&self) -> bool {
        self.lock().standing.failed()
    }

    /// Reads `buf.len()` bytes at `offset` in `extent`, as `locate` finds them.
    fn read_into(&self, extent: ExtentId, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.read_into_entry(extent, offset, buf, Reader::Own)
    }

    fn read_into_entry(
        &self,
        extent: ExtentId,
        offset: u64,
        buf: &mut [u8],
        reader: Reader,
    ) -> Result<(), Error> {
        let (parts, _pins) = self.locate_entry(extent, offset, buf.len() as u64, reader)?;
        self.read_parts(&parts, buf)
    }

    /// Reads `buf.len()` bytes at `offset` in `extent`. Bytes never written read as zeros.
    pub fn read(&self, extent: ExtentId, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        ensure!(!self.keys.is_revoked(), "cell keys revoked");
        self.read_into(extent, offset, buf)
    }

    /// Stages purely in-memory quota headroom up to `capacity` for an in-flight disk growth, so
    /// copy-on-write metadata and dirty-page writes during the growth never hit `ENOSPC` under the
    /// old quota while the next root-bearing commit atomically persists both the new root and the
    /// new capacity together (board 15661, hotbed review 428 #2675/#2676). Dropping the returned
    /// guard without a root commit reverts the in-memory headroom cleanly without touching disk.
    pub fn stage_capacity_growth(&self, capacity: u64) -> Result<Option<CapacityGrowth<D>>, Error> {
        let mut state = self.writable()?;
        let block_size = self.block_size as u64;
        ensure!(capacity >= block_size, "a capacity of {capacity} is less than a block");
        state.space.check_capacity(capacity)?;
        let Some(id) = state.space.stage_capacity_growth(capacity)? else {
            return Ok(None);
        };
        Ok(Some(CapacityGrowth { state: Arc::clone(&self.state), id }))
    }

    /// Sets the most bytes the cell's extents may hold: cladefs: a commit of its own,
    /// which seals nothing, and takes none of what changed since the last commit, the next's, so
    /// that the extents a guest has open stay open (TASK-165.9); ordered with the others, as its
    /// segment's footer says (TASK-165.3). It may grow it, or shrink it no lower than what the
    /// extents hold, with what writes in progress may add ([`TooSmall`]). Its commit closes the
    /// segments filled since the last: while a write is in progress in one, it waits for the writes
    /// in progress, as every commit does ([`LocalCell::between_writes`]), as a segment framed
    /// before its write lands is read without the write's bytes (board 14725); otherwise it takes
    /// what writes are in progress as they are, closing none they write to.
    pub async fn set_capacity(&self, capacity: u64) -> Result<(), Error> {
        let committing = self.acquire_committing().await?;
        {
            let full_written_to = |state: &State<D::File>| state.segments.full_written_to();
            let mut state = self.between_writes_if(&committing, full_written_to).await?;
            let block_size = self.block_size as u64;
            ensure!(capacity >= block_size, "a capacity of {capacity} is less than a block");
            state.space.check_capacity(capacity)?;
            let committed = crate::upload::blocking(|| {
                state.failing(|state| {
                    state.space.set_capacity(capacity);
                    // cladefs: clamp any active grant ceiling to the shrunk capacity and release
                    // excess grant pledge immediately (board 14982, hotbed review 253).
                    if let Some(granted) = state.granted.as_mut() {
                        granted.ceiling = granted.ceiling.min(capacity);
                    }
                    Self::regrant(state);
                    state.uncommitted.take_capacity();
                    let epoch = state.epoch + 1;
                    state.trim_kept(epoch);
                    let (changed, next_sequence) = ((None, Some(capacity)), state.next_sequence);
                    let records = state.segments.record(
                        epoch,
                        &[],
                        changed,
                        &state.extents,
                        next_sequence,
                    )?;
                    self.committed(state, epoch, records, None)
                })
            });
            committed.context("committing the capacity")?;
        }
        Ok(())
    }

    /// cladefs: the bytes of its write-ahead log not yet acknowledged in the bucket, those the open
    /// segment's commits sealed included: what its uploads lag by (TASK-165.9). Reads the
    /// lock-free snapshot updated on every state lock release so `/metrics` scrapes and lag checks
    /// never block behind commits holding `LocalCell::state` (board 7416).
    pub fn wal_bytes(&self) -> Result<u64, Error> {
        let bytes = self.snapshot.wal_bytes.load(std::sync::atomic::Ordering::Acquire);
        self.snapshot.check_whole()?;
        Ok(bytes)
    }

    /// The root as of the last commit: empty if none set one.
    pub fn root(&self) -> Result<Vec<u8>, Error> {
        Ok(self.state()?.root.clone())
    }

    pub fn info(&self) -> Result<Info, Error> {
        Ok(self.state()?.info())
    }

    /// cladefs: the cell's own segments in the bucket that are sparse, but those `pinned` says a
    /// kept state reads, most dead bytes first: what its writer relocates out of (doc-27,
    /// Choosing what to relocate).
    /// Their live bytes counted the first time it is asked, walking every extent the cell holds.
    pub fn sparse(&self, pinned: impl Fn(&str) -> bool) -> Result<Vec<Sparse>, Error> {
        Ok(self.state()?.extents.sparse(pinned))
    }

    /// cladefs: the cell's small non-sparse own segments eligible for coalescing once more than
    /// `SMALL_SEGMENT_THRESHOLD` unpinned small segments have accumulated (board 16875).
    pub fn coalescable_small(&self, pinned: impl Fn(&str) -> bool) -> Result<Vec<Sparse>, Error> {
        Ok(self.state()?.extents.coalescable_small(pinned))
    }

    /// cladefs: how many bytes a relocation now would take ([`LocalCell::relocate`]): what the open
    /// segment has room for, none while the guest has filled a segment since its last commit or a
    /// run of an extent it has open ends where a copy would go, as a relocation then relocates
    /// nothing: what a round reads no more than (the verifying review of d33a6c360).
    pub fn relocation_room(&self) -> Result<u64, Error> {
        let state = self.state()?;
        if state.segments.has_full() || self.run_goes_on(&state) {
            return Ok(0);
        }
        let open = state.segments.len(state.segments.open_segment());
        Ok(self.options.segment_limit().saturating_sub(open))
    }

    /// cladefs: the extents the cell holds in each of its segments in the bucket `keys` names,
    /// where they are, by offset: what its writer reads to relocate out of them (doc-27).
    pub fn held_in(
        &self,
        keys: &HashSet<String>,
    ) -> Result<HashMap<String, Vec<(ExtentId, Location)>>, Error> {
        Ok(self.state()?.extents.held_in(keys))
    }

    pub fn usage(&self) -> Result<Usage, Error> {
        let state = self.state()?;
        let segments = state.segments.usage();
        Ok(Usage {
            own_bytes: (state.extents.own())
                .filter(|(_, entry)| entry.data == Data::Own)
                .map(|(_, entry)| entry.len)
                .sum(),
            disk_bytes: segments.disk_bytes + state.own_files.bytes(),
            kept_bytes: state.kept.bytes(),
            ..segments
        })
    }

    /// `extent`'s length, and whether it is open (written since the last commit), if the cell
    /// holds it.
    pub fn extent(&self, extent: ExtentId) -> Result<Option<(u64, bool)>, Error> {
        let state = self.state()?;
        let life = state.life(extent);
        let open = matches!(life, Life::Open(_));
        Ok(life.held().map(|entry| (entry.len(), open)))
    }

    /// cladefs: whether an extent is open: written since the last commit, which seals it.
    pub fn has_open(&self) -> Result<bool, Error> {
        Ok(self.state()?.uncommitted.has_open())
    }

    /// cladefs: whether it is at rest: its guest changed nothing since its last commit, no extent
    /// open, nor a free uncommitted, which a version of it at rest would leave out (board 14745).
    pub fn at_rest(&self) -> Result<bool, Error> {
        Ok(self.state()?.uncommitted.is_quiet())
    }

    /// cladefs: whether its map of the extents the bucket holds of its cell, its bucket's layer, is
    /// `other`'s, shared, one map, not two alike (TASK-453).
    #[cfg(feature = "testing")]
    pub fn shares_extents_with<E: Dir>(&self, other: &LocalCell<E>) -> Result<bool, Error> {
        Ok(self.state()?.extents.shares_bucket_with(&other.state()?.extents))
    }

    /// The extents the cell holds, with their lengths, in order.
    pub fn extents(&self) -> Result<Vec<(ExtentId, u64)>, Error> {
        let state = self.state()?;
        let mut extents: Vec<_> = state.extents.lens().collect();
        extents.sort();
        Ok(extents)
    }

    /// All live extents of this cell with sequence number `>= since` (review 541 #3504, review 550
    /// #3554).
    pub fn live_extents_since(&self, since: u64) -> Result<Vec<ExtentId>, Error> {
        Ok(self.state()?.extents.live_since(since))
    }

    /// Up to `limit` sorted sequence numbers of live extents owned by this cell with
    /// `sequence >= since` (review 550 #3555).
    pub fn live_extents_since_page(&self, since: u64, limit: usize) -> Result<Vec<u64>, Error> {
        Ok(self.state()?.extents.live_since_page(since, limit))
    }

    /// Up to `max_segments` newest live remote segment keys of this cell whose live data ends
    /// within `max_segment_bytes` (capped by `max_total_bytes`), for cold-open hydration
    /// (board 16874).
    pub fn small_remote_segments(
        &self,
        max_segment_bytes: u64,
        max_segments: usize,
        max_total_bytes: u64,
    ) -> Result<Vec<(String, bool)>, Error> {
        Ok(self.state()?.extents.small_remote_segments(
            max_segment_bytes,
            max_segments,
            max_total_bytes,
        ))
    }

    /// The number of the last commit, read from the lock-free snapshot (board 7416, review 494
    /// #3103/#3104).
    pub fn last_commit(&self) -> Result<u64, Error> {
        let epoch = self.snapshot.epoch.load(std::sync::atomic::Ordering::Acquire);
        self.snapshot.check_whole()?;
        Ok(epoch)
    }
}

/// The bytes of an extent's data framed at once in its own file ([`LocalCell::write_own`],
/// [`LocalCell::seal_own`]).
pub(crate) const OWN_CHUNK: u64 = 16 * extent_frame::PART;

// cladefs: what its bucket lacks stays for its next opening, which would otherwise lose it though
// nothing crashed.
impl<D: Dir> Drop for LocalCell<D> {
    fn drop(&mut self) {
        // cladefs: its host dying, killed, as a simulated host is, nothing closes or waits: a
        // killed process drops its cells without running `close()` (doc-24,
        // board 16323). Matches `Uploader::drop` and `OpenCell::drop`.
        if self.incarnation.is_gone() {
            return;
        }
        // cladefs: dropped unclosed, closed here: at once, as a close that waits for nothing goes,
        // as one does where the cell's work runs on its caller's thread (madsim's); or waiting on
        // the dropping thread for what it waits on, an outermost entry's (board 2944).
        let mut closing = std::pin::pin!(self.close());
        let waker = std::task::Waker::noop();
        let closed = match closing.as_mut().poll(&mut std::task::Context::from_waker(waker)) {
            std::task::Poll::Ready(closed) => closed,
            std::task::Poll::Pending => {
                crate::blocks!("a cell dropped unclosed, its close waiting");
                crate::sync::block_on(closing)
            }
        };
        if let Err(err) = closed {
            log::error!("extent store: closing {}: {err:#}", self.cell);
        }
        // cladefs: what it had open, uncommitted, no commit will seal (doc-22); clear only if
        // this cell still holds its directory claim so a closed cell dropped after reopen never
        // zeroes the reopened cell's open reserve (board 5442).
        let opened = self.opened.with(Mutex::lock);
        if opened.is_some()
            && let Some(footprint) = self.dir.footprint()
        {
            footprint.set_open(0);
        }
    }
}

/// cladefs: the bytes of `start..end` of an extent that `pieces` hold: what a write there writes
/// over, in segments (TASK-79.2, TASK-160.16).
pub(crate) fn covered(pieces: &[Piece], start: u64, end: u64) -> u64 {
    let spans = paint(pieces, start, end).into_iter();
    spans.filter(|(_, _, source)| source.is_some()).map(|(start, end, _)| end - start).sum()
}

/// A part of an extent: its start and end, and the segment and offset of its data, or `None` where
/// nothing was written.
type Span = (u64, u64, Option<(SegmentId, u64)>);

/// The parts of `start..end` of an extent that `pieces` hold, later pieces over earlier ones.
fn paint(pieces: &[Piece], start: u64, end: u64) -> Vec<Span> {
    let mut parts = if start < end { vec![(start, end, None)] } else { Vec::new() };
    for piece in pieces {
        let (from, to) =
            (piece.extent_offset.max(start), (piece.extent_offset + piece.len).min(end));
        if from >= to {
            continue;
        }
        let mut painted = Vec::with_capacity(parts.len() + 2);
        for (a, b, source) in parts {
            if b <= from || a >= to {
                painted.push((a, b, source));
                continue;
            }
            if a < from {
                painted.push((a, from, source));
            }
            let (s, e) = (a.max(from), b.min(to));
            painted.push((s, e, Some((piece.segment, piece.offset + (s - piece.extent_offset)))));
            if b > to {
                painted.push((to, b, source.map(|(number, at)| (number, at + (to - a)))));
            }
        }
        parts = painted;
    }
    // Neighbours whose data is contiguous are one part.
    let mut merged: Vec<Span> = Vec::with_capacity(parts.len());
    for (start, end, source) in parts {
        if let Some((last_start, last_end, last_source)) = merged.last_mut() {
            let contiguous = match (*last_source, source) {
                (None, None) => true,
                (Some((number, at)), Some(next)) => {
                    next == (number, at + (*last_end - *last_start))
                }
                _ => false,
            };
            if contiguous {
                *last_end = end;
                continue;
            }
        }
        merged.push((start, end, source));
    }
    merged
}

/// Writes encrypted zeros across whole-sector range `start..end` of an open `Packing::Own`
/// [`RawFile`] in bounded chunks so sparse gaps decrypt to exact zeros rather than ciphertext
/// garbage (board 15198).
fn write_encrypted_zeros<F: File>(file: &RawFile<F>, start: u64, end: u64) -> io::Result<()> {
    const ZERO_CHUNK: u64 = 256 * 1024;
    if start >= end {
        return Ok(());
    }
    let mut buf = Aligned::new((end - start).min(ZERO_CHUNK) as usize);
    let mut pos = start;
    while pos < end {
        let chunk = (end - pos).min(ZERO_CHUNK) as usize;
        let slice = &mut buf.as_mut_slice()[..chunk];
        slice.fill(0);
        file.write_at_in_place(slice, pos)?;
        pos += chunk as u64;
    }
    Ok(())
}
