// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Process-scoped NVMe Primary-Backup Peer WAL (`f = 1`, `docs/design/peer-wal.md`, formally
//! verified in `spec_models::peer_wal`).
//!
//! Each daemon process mints a fresh random RFC 9562 UUIDv7 [`PeerWalStore::incarnation`] at
//! startup and wipes `<disk>/peer-wal/` across its managed disks. Replica files are strictly
//! intra-process scratch storage:
//! - No frozen on-disk format family or persisted promise files.
//! - Every append writes a 4 KiB-aligned frame via `host_fs::Fs` + `O_DIRECT` (`bucket_cell::direct`)
//!   with **no `fdatasync`** (~50–150 µs NVMe write, zero OS page cache, ~0 host RAM held per
//!   replicated cell).
//! - Trimming unlinks acknowledged `<seg>.log` files in O(1) and releases `HostDisk::wal` charges.

mod outbox;
mod recovery;
pub mod replicator;
pub(crate) use outbox::Outbox;
pub use outbox::Placed;
pub(crate) use recovery::Takeover;
pub use recovery::preflight_peer;
pub use replicator::{PeerWalReplicator, UrgeUpload, WalPeerHead};

use anyhow::{Context as _, Error, ensure};
use bucket_cell::direct::{self, DIRECT_BLOCK};
use bucket_cell::host_disk::HostDisk;
use bucket_cell::layout::{CellId, WalId, WalPeer};
use event_listener::Event;
use futures::future::BoxFuture;
use futures::stream::{self, BoxStream, StreamExt as _, TryStreamExt as _};
// sync host_fs: O_DIRECT aligned reads/writes run inside `host_fs::blocking_async`.
use host_fs::FileExt as _;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

/// Subdirectory inside each managed disk root holding process-scoped Peer WAL replica files.
/// Wiped cleanly on every daemon startup.
pub const PEER_WAL_SUBDIR: &str = "peer-wal";

/// 4-byte frame magic for intra-process NVMe Peer WAL append files.
const FRAME_MAGIC: [u8; 4] = *b"PWAL";
/// 12-byte frame header: `[magic: 4][payload_len: 4][crc32c: 4]`.
const FRAME_HEADER_LEN: usize = 12;
/// Maximum payload bytes accepted in one [`ReplicaRecord`] (64 MiB, matching peer wire limit).
pub const MAX_RECORD_BYTES: usize = 64 << 20;
/// Maximum own extents carried by a single commit record.
pub const MAX_OWN_EXTENTS: usize = 4096;
/// The most a peer holds of a cell, in bytes of its files (1 GiB): what one cell far ahead of its
/// bucket may take of its peer's disk, and what a host taking it has to read. A taker itself reads
/// any number, a record at a time ([`ReplicaRecords`]).
pub const MAX_RECOVERY_BYTES: u64 = 1 << 30;
/// The most until every host that may take a cell reads so (256 MiB): those of the builds before
/// [`STREAMED_TAKES`] held all they read in memory, and refuse more.
pub const MAX_RECOVERY_BYTES_AT_ONCE: u64 = 256 << 20;
/// Those builds refuse more records than this too. A record takes a block at least, so what is
/// within the bytes is within the records.
const _: () = assert!(MAX_RECOVERY_BYTES_AT_ONCE / DIRECT_BLOCK <= 65_536);
/// The first storage version whose every reader reads a peer a record at a time: a host of an
/// earlier build takes no cell of a bucket at it.
const STREAMED_TAKES: u32 = 14;
/// How much a peer reads of a replica's file at once, unless a record is longer.
const READ_AT_ONCE: u64 = 1 << 20;

/// Fast `bincode`-identical byte-slice serde helper (`serialize_bytes` / `deserialize_byte_buf`)
/// so `bincode` copies byte buffers in one `memcpy` instead of calling `serialize_u8` + `limit`
/// checks per byte (which was 4M iterations per 4 MiB own extent).
mod bincode_bytes {
    use serde::{Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(bytes)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = Vec<u8>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("byte buffer")
            }
            fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Vec<u8>, E> {
                Ok(v.to_vec())
            }
            fn visit_byte_buf<E: serde::de::Error>(self, v: Vec<u8>) -> Result<Vec<u8>, E> {
                Ok(v)
            }
        }
        d.deserialize_byte_buf(Visitor)
    }
}

/// Fast `bincode`-identical serde helper for `Vec<(u64, Vec<u8>)>` using [`bincode_bytes`] for
/// each extent's payload while keeping the exact wire format (`u64` len + `(u64, u64 len, bytes)`).
mod bincode_own_extents {
    use serde::{Deserialize, Deserializer, Serialize, Serializer, ser::SerializeSeq};

    #[derive(Serialize)]
    struct EntryRef<'a>(u64, #[serde(with = "super::bincode_bytes")] &'a [u8]);

    #[derive(Deserialize)]
    struct EntryOwned(u64, #[serde(with = "super::bincode_bytes")] Vec<u8>);

    pub(super) fn serialize<S: Serializer>(
        entries: &[(u64, Vec<u8>)],
        s: S,
    ) -> Result<S::Ok, S::Error> {
        let mut seq = s.serialize_seq(Some(entries.len()))?;
        for (seq_num, bytes) in entries {
            seq.serialize_element(&EntryRef(*seq_num, bytes))?;
        }
        seq.end()
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Vec<(u64, Vec<u8>)>, D::Error> {
        let items = Vec::<EntryOwned>::deserialize(d)?;
        Ok(items.into_iter().map(|EntryOwned(seq, bytes)| (seq, bytes)).collect())
    }
}

/// One replicated flush payload shipped from writer `W` to backup peer `B1`.
///
/// All data bytes are already encrypted and MAC-authenticated under the cell's DEK; the backup
/// peer never needs KMS access or cell keys.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicaRecord {
    /// Highest commit number covered by this flush.
    pub commit_seq: u64,
    /// Open segment number this record belongs to.
    pub segment: u64,
    /// Optional 4 KiB segment log header (`wal::LOG_RECORDS`), populated on the first record of a
    /// segment so a recovering taker can reconstruct `logs/<cell>/<seg>` from scratch.
    #[serde(with = "bincode_bytes")]
    pub log_header: Vec<u8>,
    /// Exact encrypted, salted, MAC-authenticated `wal::framed(&LogRecord { runs: Runs::Held(..) })`
    /// bytes.
    #[serde(with = "bincode_bytes")]
    pub framed_record: Vec<u8>,
    /// Any own-extent `(sequence, framed_bytes)` written by commits in this flush.
    #[serde(with = "bincode_own_extents")]
    pub own_extents: Vec<(u64, Vec<u8>)>,
    /// Whether this record completes `commit_seq` (`true` for normal commits and the final fragment
    /// of a commit spanning segments; `false` for non-final `continued` fragments so
    /// `durable_through` does not advance before the final fragment is ACKed).
    pub completes_commit: bool,
}

impl ReplicaRecord {
    /// Total payload bytes carried by this record (`log_header + framed_record + own_extents`).
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn payload_bytes(&self) -> u64 {
        let mut total =
            (self.log_header.len() as u64).saturating_add(self.framed_record.len() as u64);
        for (_, bytes) in &self.own_extents {
            total = total.saturating_add(bytes.len() as u64);
        }
        total
    }

    /// The bytes it takes in a peer's file ([`encode_frame`]): what counts against the recovery
    /// limit, for its writer as for its peer.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn frame_bytes(&self) -> Result<u64, PeerWalError> {
        let payload = bincode::serialized_size(self)
            .map_err(|e| PeerWalError::Invalid(format!("encode: {e}")))?;
        let payload = usize::try_from(payload)
            .map_err(|_| PeerWalError::Invalid("payload overflow".into()))?;
        Ok(frame_len(payload)?.1 as u64)
    }

    /// Validates structural bounds at the untrusted boundary before storing or replaying.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn check_bounds(&self) -> Result<(), PeerWalError> {
        if self.commit_seq == 0 {
            return Err(PeerWalError::Invalid("commit_seq must be non-zero".into()));
        }
        if !self.log_header.is_empty() && self.log_header.len() != crate::wal::LOG_RECORDS as usize
        {
            return Err(PeerWalError::Invalid(format!(
                "invalid log_header length {}",
                self.log_header.len()
            )));
        }
        if self.framed_record.is_empty() {
            return Err(PeerWalError::Invalid("empty framed_record".into()));
        }
        if self.own_extents.len() > MAX_OWN_EXTENTS {
            return Err(PeerWalError::Invalid(format!(
                "too many own_extents ({})",
                self.own_extents.len()
            )));
        }
        let mut total = self.log_header.len().saturating_add(self.framed_record.len());
        for (_, bytes) in &self.own_extents {
            total = total.saturating_add(bytes.len());
        }
        if total > MAX_RECORD_BYTES {
            return Err(PeerWalError::Invalid(format!(
                "replica record {total} bytes exceeds limit {MAX_RECORD_BYTES}"
            )));
        }
        Ok(())
    }
}

/// Errors returned by [`PeerWalStore`] and [`PeerWalClient`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PeerWalError {
    #[error("backup peer is draining and refuses new sessions")]
    Draining,
    #[error("backup peer incarnation mismatch (peer restarted)")]
    WrongIncarnation,
    #[error("writer epoch {writer_epoch} fenced by promised epoch {promised_epoch}")]
    Fenced { writer_epoch: u64, promised_epoch: u64 },
    #[error("backup peer already holds an un-dropped replica of epoch {existing_epoch}")]
    EpochConflict { existing_epoch: u64 },
    #[error("no active replica session for {cell} epoch {writer_epoch}")]
    NotOpen { cell: CellId, writer_epoch: u64 },
    #[error("backup peer out of disk capacity")]
    ResourceExhausted,
    /// The peer holds as much of the cell as it may, less than `needed` bytes: the record
    /// has to wait for the bucket to have some of it.
    #[error(
        "backup peer holds {held} bytes the bucket lacks: {needed} more pass its limit {limit}"
    )]
    BacklogFull { held: u64, needed: u64, limit: u64 },
    #[error("invalid peer WAL input: {0}")]
    Invalid(String),
    #[error("peer WAL unavailable: {0}")]
    Unavailable(String),
    #[error("peer WAL I/O error: {0}")]
    Io(String),
}

impl PeerWalError {
    /// Why no host may take `cell`, as this is what `peer`, which its head names, answered to one
    /// that read it.
    pub(crate) fn refusing_take(self, cell: CellId, peer: &WalPeer) -> bucket_cell::Error {
        let wal = peer.incarnation;
        match self {
            // The peer isn't reachable right now, or is draining: waiting may resolve it.
            Self::Unavailable(_) | Self::Draining => bucket_cell::Error::WalHeld { cell, wal },
            // The peer restarted with a new incarnation (wiping its process-scoped NVMe WAL):
            // waiting can never recover this replica.
            Self::WrongIncarnation => bucket_cell::Error::WalRestarted { cell, wal },
            // Any other refusal (including transient peer disk `Io`): report why it failed while
            // letting unattended drain keep retrying transient errors.
            Self::Fenced { .. }
            | Self::EpochConflict { .. }
            | Self::NotOpen { .. }
            | Self::ResourceExhausted
            | Self::BacklogFull { .. }
            | Self::Invalid(_)
            | Self::Io(_) => bucket_cell::Error::WalUnreadable { cell, wal, why: self.to_string() },
        }
    }
}

/// The bytes of a frame of `payload` bytes, without and with the padding to whole blocks.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn frame_len(payload: usize) -> Result<(usize, usize), PeerWalError> {
    let raw = FRAME_HEADER_LEN
        .checked_add(payload)
        .ok_or_else(|| PeerWalError::Invalid("frame length overflow".into()))?;
    let aligned = raw
        .checked_next_multiple_of(DIRECT_BLOCK as usize)
        .ok_or_else(|| PeerWalError::Invalid("aligned length overflow".into()))?;
    Ok((raw, aligned))
}

/// Encodes `record` into a 4 KiB-aligned `O_DIRECT` buffer:
/// `[FRAME_MAGIC: 4][payload_len: u32 LE][crc32c: u32 LE][bincode(record)][zero padding]`.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn encode_frame(record: &ReplicaRecord) -> Result<direct::Buffer, PeerWalError> {
    record.check_bounds()?;
    let payload =
        bincode::serialize(record).map_err(|e| PeerWalError::Invalid(format!("encode: {e}")))?;
    if payload.len() > MAX_RECORD_BYTES {
        return Err(PeerWalError::Invalid(format!(
            "encoded record {} bytes exceeds limit {MAX_RECORD_BYTES}",
            payload.len()
        )));
    }
    let payload_len = u32::try_from(payload.len())
        .map_err(|_| PeerWalError::Invalid("payload overflow".into()))?;
    let (raw_len, aligned_len) = frame_len(payload.len())?;
    let crc = extent_frame::crc(&payload);

    let mut buf = direct::Buffer::new(aligned_len);
    let slice = buf.bytes_mut();
    slice.fill(0);
    slice
        .get_mut(0..4)
        .ok_or_else(|| PeerWalError::Invalid("short magic".into()))?
        .copy_from_slice(&FRAME_MAGIC);
    slice
        .get_mut(4..8)
        .ok_or_else(|| PeerWalError::Invalid("short len".into()))?
        .copy_from_slice(&payload_len.to_le_bytes());
    slice
        .get_mut(8..12)
        .ok_or_else(|| PeerWalError::Invalid("short crc".into()))?
        .copy_from_slice(&crc.to_le_bytes());
    slice
        .get_mut(FRAME_HEADER_LEN..raw_len)
        .ok_or_else(|| PeerWalError::Invalid("short payload".into()))?
        .copy_from_slice(&payload);
    Ok(buf)
}

/// What some bytes of a replica's file, from where a frame starts, hold of it.
#[derive(Debug, PartialEq, Eq)]
enum Frame {
    /// All of it: its record, and its bytes with their padding.
    Whole(ReplicaRecord, usize),
    /// Its start: it is this many bytes long, at least.
    Short(usize),
}

/// Decodes the `PWAL` frame ([`encode_frame`]) at the start of `bytes`.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn decode_frame(bytes: &[u8]) -> Result<Frame, PeerWalError> {
    let Some((&header, _)) = bytes.split_first_chunk::<FRAME_HEADER_LEN>() else {
        return Ok(Frame::Short(DIRECT_BLOCK as usize));
    };
    let [m0, m1, m2, m3, l0, l1, l2, l3, c0, c1, c2, c3] = header;
    if [m0, m1, m2, m3] != FRAME_MAGIC {
        return Err(PeerWalError::Invalid("corrupt peer WAL frame magic".into()));
    }
    let payload_len = u32::from_le_bytes([l0, l1, l2, l3]) as usize;
    if payload_len == 0 || payload_len > MAX_RECORD_BYTES {
        return Err(PeerWalError::Invalid(format!("invalid frame payload length {payload_len}")));
    }
    let (raw_len, aligned_len) = frame_len(payload_len)?;
    let Some(payload) = bytes.get(..aligned_len).and_then(|f| f.get(FRAME_HEADER_LEN..raw_len))
    else {
        return Ok(Frame::Short(aligned_len));
    };
    let (expected, actual) = (u32::from_le_bytes([c0, c1, c2, c3]), extent_frame::crc(payload));
    if actual != expected {
        return Err(PeerWalError::Invalid(format!(
            "peer WAL frame crc mismatch: expected {expected:#x}, got {actual:#x}"
        )));
    }
    use bincode::Options as _;
    let record: ReplicaRecord = bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(payload.len() as u64)
        .reject_trailing_bytes()
        .deserialize(payload)
        .map_err(|e| PeerWalError::Invalid(format!("decode record: {e}")))?;
    record.check_bounds()?;
    Ok(Frame::Whole(record, aligned_len))
}

/// What a backup peer holds of a cell, in the order of its log, read as it is asked for: whoever
/// reads it holds a record or two, however many there are.
pub type ReplicaRecords = BoxStream<'static, Result<ReplicaRecord, PeerWalError>>;

/// A segment's file of a fenced replica, which grows no more, read from `at` on. Trimmed or dropped
/// meanwhile, it is read all the same, as it is open, and counted until then.
struct Reading {
    file: Arc<ReplicaFile>,
    at: u64,
    len: u64,
}

impl Reading {
    /// Its next records: those whole in its next [`READ_AT_ONCE`] bytes, or one longer than that;
    /// none, at its end.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn next(&mut self) -> Result<Vec<ReplicaRecord>, PeerWalError> {
        fail::fail_point!("peer_wal::read", |_| Err(PeerWalError::Io("failpoint".into())));
        let left = self.len.saturating_sub(self.at);
        let mut wanted = READ_AT_ONCE.min(left);
        let mut records = Vec::new();
        while records.is_empty() && wanted != 0 {
            if wanted > left {
                let (path, at) = (self.file.path.display(), self.at);
                return Err(PeerWalError::Invalid(format!("{path}: its frame at {at} is torn")));
            }
            let len = usize::try_from(wanted)
                .map_err(|_| PeerWalError::Invalid("frame length overflow".into()))?;
            let mut buf = direct::Buffer::new(len);
            let ReplicaFile { file, path, .. } = &*self.file;
            let read = file.read_exact_at(buf.bytes_mut(), self.at);
            read.map_err(|e| PeerWalError::Io(format!("reading {}: {e}", path.display())))?;
            let mut bytes = buf.bytes();
            while !bytes.is_empty() {
                match decode_frame(bytes)? {
                    Frame::Whole(record, len) => {
                        records.push(record);
                        self.at = self.at.saturating_add(len as u64);
                        bytes = bytes.get(len..).unwrap_or_default();
                    }
                    Frame::Short(len) => {
                        wanted = len as u64;
                        break;
                    }
                }
            }
        }
        Ok(records)
    }
}

/// The records of `files`, in order.
fn records_of(files: VecDeque<Reading>) -> ReplicaRecords {
    let read = stream::try_unfold(files, |mut files| async move {
        while let Some(mut file) = files.pop_front() {
            let (records, file) = host_fs::blocking_async(move || (file.next(), file)).await;
            let records = records?;
            if !records.is_empty() {
                files.push_front(file);
                return Ok(Some((stream::iter(records.into_iter().map(Ok)), files)));
            }
        }
        Ok(None)
    });
    read.try_flatten().boxed()
}

/// One managed disk available to [`PeerWalStore`] for process-scoped replica files.
#[derive(Clone, Debug)]
pub struct PeerWalDisk {
    pub root: PathBuf,
    pub host_disk: Arc<HostDisk>,
}

/// Bytes of a disk counted as replicas' ([`HostDisk::wal`]), until dropped.
struct Charge {
    disk: Arc<HostDisk>,
    bytes: AtomicU64,
}

impl Charge {
    /// Of nothing yet.
    fn none(disk: &Arc<HostDisk>) -> Self {
        Self { disk: Arc::clone(disk), bytes: AtomicU64::new(0) }
    }

    /// Of `bytes`, if the disk has room for them.
    fn admitted(disk: &Arc<HostDisk>, bytes: u64) -> Option<Self> {
        let admitted = disk.admit_backup(bytes);
        admitted.then(|| Self { disk: Arc::clone(disk), bytes: AtomicU64::new(bytes) })
    }

    /// Counts what `other` does in its place.
    fn take(&self, other: Self) {
        self.bytes.fetch_add(other.bytes.swap(0, Ordering::Relaxed), Ordering::Relaxed);
    }

    /// Counts its bytes for good: until the daemon's next start, which wipes every replica.
    fn keep(&self) {
        self.bytes.store(0, Ordering::Relaxed);
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.disk.wal.sub(*self.bytes.get_mut());
    }
}

/// A segment's file of a replica, counted on its disk for as long as anything has it open: trimmed
/// or dropped, it takes its room until whoever reads it is done.
struct ReplicaFile {
    /// Open `O_DIRECT` handle.
    // sync host_fs: accessed exclusively inside `host_fs::blocking_async`.
    file: host_fs::File,
    path: PathBuf,
    charge: Charge,
}

impl ReplicaFile {
    /// Writes `bytes`, which `charge` counts, from `end` on, its end. Failing, it is as it was.
    fn append(&self, bytes: &[u8], end: u64, charge: Charge) -> io::Result<()> {
        let write = || {
            // As a disk with room for a part of them does.
            fail::fail_point!("peer_wal::append", |_| {
                let part = bytes.get(..DIRECT_BLOCK as usize).unwrap_or(bytes);
                self.file.write_all_at(part, end)?;
                Err(io::ErrorKind::StorageFull.into())
            });
            self.file.write_all_at(bytes, end)
        };
        let written = write();
        // What is there of them, if they aren't all, goes, or counts.
        let cut = if written.is_ok() { Ok(()) } else { self.file.set_len(end) };
        if let Err(err) = &cut {
            log::warn!("cladefs: cutting {} back to {end}: {err}", self.path.display());
        }
        if written.is_ok() || cut.is_err() {
            self.charge.take(charge);
        }
        written
    }

    /// Unlinks it. One that can't be counts on, as its bytes stay.
    fn remove(&self) {
        let remove = || {
            fail::fail_point!("peer_wal::remove", |_| Err(io::Error::other("failpoint")));
            // sync host_fs: within `host_fs::blocking_async`, as all of it, which ends though who
            // asked gives up: else what is left would be there and not count.
            host_fs::remove_file(&self.path)
        };
        if let Err(err) = remove()
            && err.kind() != io::ErrorKind::NotFound
        {
            log::warn!("cladefs: removing {}: {err}", self.path.display());
            self.charge.keep();
        }
    }
}

struct SegmentFile {
    file: Arc<ReplicaFile>,
    /// Current 4 KiB-aligned append offset.
    offset: u64,
}

const DRAIN_OPEN: u8 = 0;
const DRAIN_REQUESTED: u8 = 1;
const DRAIN_CLOSED: u8 = 2;

#[derive(Debug)]
struct DrainState {
    state: AtomicU8,
    notify: Notify,
}

/// Sender half of a deterministic drain signal (avoids `tokio::sync::watch`'s `BigNotify`, which
/// hashes waiters onto shards with `thread_rng_n(8)` and breaks madsim determinism).
#[derive(Debug)]
pub struct DrainSender(Arc<DrainState>);

/// Receiver half of a deterministic drain signal.
#[derive(Clone, Debug)]
pub struct DrainReceiver(Arc<DrainState>);

/// Creates a deterministic drain signal pair.
pub fn drain_channel() -> (DrainSender, DrainReceiver) {
    let inner = Arc::new(DrainState { state: AtomicU8::new(DRAIN_OPEN), notify: Notify::new() });
    (DrainSender(Arc::clone(&inner)), DrainReceiver(inner))
}

impl DrainSender {
    /// Signals that controlled drain has started and wakes all waiters.
    pub fn trigger(&self) {
        if self.0.state.swap(DRAIN_REQUESTED, Ordering::AcqRel) != DRAIN_REQUESTED {
            self.0.notify.notify_waiters();
        }
    }

    /// Creates a new receiver subscribed to this signal.
    pub fn subscribe(&self) -> DrainReceiver {
        DrainReceiver(Arc::clone(&self.0))
    }
}

impl Drop for DrainSender {
    fn drop(&mut self) {
        if self
            .0
            .state
            .compare_exchange(DRAIN_OPEN, DRAIN_CLOSED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.0.notify.notify_waiters();
        }
    }
}

impl DrainReceiver {
    /// Returns `true` if drain has already been signalled.
    pub fn is_draining(&self) -> bool {
        self.0.state.load(Ordering::Acquire) == DRAIN_REQUESTED
    }

    /// Waits until drain is signalled (`true`) or the sender is dropped without draining (`false`).
    pub async fn wait_draining(&self) -> bool {
        loop {
            let notified = self.0.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.0.state.load(Ordering::Acquire) {
                DRAIN_REQUESTED => return true,
                DRAIN_CLOSED => return false,
                _ => notified.await,
            }
        }
    }
}

/// A writer's stream as its backup peer's store knows it ([`PeerWalStore::open_replica`]). A writer
/// that gave a stream up may open another in the same epoch: what the earlier one still says by
/// then, or its end, is nothing to the later one's replica.
#[derive(Clone, Debug)]
pub struct ReplicaSession {
    cell: CellId,
    writer_epoch: u64,
    /// Of all that the store opened, which one.
    id: u64,
    drain: DrainReceiver,
}

impl ReplicaSession {
    /// The cell, and its writer's epoch.
    pub fn writer(&self) -> (CellId, u64) {
        (self.cell, self.writer_epoch)
    }

    /// Signalled once the peer drains ([`PeerWalStore::start_drain`]).
    pub fn drain(&self) -> &DrainReceiver {
        &self.drain
    }
}

/// A replica a [`PeerWalStore`] holds, as a log line says it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldReplica {
    pub cell: CellId,
    pub writer_epoch: u64,
    /// Past `writer_epoch`, a later writer of the cell fenced it, to read what it holds.
    pub promised_epoch: u64,
    /// Whether its writer's stream is connected.
    pub connected: bool,
}

struct ActiveReplica {
    writer_epoch: u64,
    /// The [`ReplicaSession`] it is of: the last one opened.
    session: u64,
    /// It was a session's before, and holds what that one left, which the writer of this one
    /// doesn't count.
    reopened: bool,
    end_commit: u64,
    disk_idx: usize,
    dir: PathBuf,
    segments: BTreeMap<u64, SegmentFile>,
    /// Stream currently connected? When `false`, `disconnected_at` records when it dropped so the
    /// orphan self-drainer can reclaim it after a grace period.
    stream_connected: bool,
    disconnected_at: Option<Instant>,
    /// Notifies the active writer stream when this backup enters controlled `SIGTERM` drain.
    drain_tx: DrainSender,
    /// Stable random holder ID minted for this host's orphan self-drain attempts on this replica,
    /// reused across retries so a retry after a transient upload/detach failure recognizes
    /// `<C>head` as its own take (bounded O(1) state per replica; exact `head.epoch` CAS protects
    /// against fencing any replacement writer).
    self_drain_holder: Option<u64>,
    /// Earliest instant the orphan self-drainer may retry this replica after a failed attempt.
    drain_retry_at: Option<Instant>,
    /// Current exponential backoff between failed orphan self-drain attempts.
    drain_backoff: Duration,
}

impl ActiveReplica {
    /// The bytes it holds.
    fn held(&self) -> u64 {
        self.segments.values().map(|segment| segment.offset).sum()
    }

    /// The session it is of, `cell`'s.
    fn session_of(&self, cell: CellId) -> ReplicaSession {
        let (writer_epoch, id) = (self.writer_epoch, self.session);
        ReplicaSession { cell, writer_epoch, id, drain: self.drain_tx.subscribe() }
    }
}

struct CellBackup {
    /// Highest epoch promised for this cell (`open_checks_epoch`, `fence_before_read`,
    /// `enforce_promise`). Strictly monotonic within this process; wiped on restart (new
    /// `incarnation`).
    promised_epoch: u64,
    active: Option<ActiveReplica>,
    /// Per-cell async I/O lock serializing `append` writes against `fence_and_read` so a fenced
    /// writer can never obtain `Ok(())` for a frame that recovery missed, nor expose unwritten
    /// zeroes on an existing segment (review #1540 #6485, #6493); and against `open_replica` and
    /// `drop_replica`, so that neither a write nor a removal of an earlier replica's directory
    /// touches the files of the next, which has the same path.
    io_lock: Arc<tokio::sync::Mutex<()>>,
}

impl Default for CellBackup {
    fn default() -> Self {
        Self { promised_epoch: 0, active: None, io_lock: Arc::new(tokio::sync::Mutex::new(())) }
    }
}

impl CellBackup {
    /// The replica, if it is `session`'s.
    fn of(&mut self, session: &ReplicaSession) -> Result<&mut ActiveReplica, PeerWalError> {
        let ReplicaSession { cell, writer_epoch, id, .. } = *session;
        if writer_epoch < self.promised_epoch {
            return Err(PeerWalError::Fenced { writer_epoch, promised_epoch: self.promised_epoch });
        }
        self.active
            .as_mut()
            .filter(|active| active.session == id)
            .ok_or(PeerWalError::NotOpen { cell, writer_epoch })
    }
}

/// The most bytes of a cell a peer holds (rule `bounded_backlog`).
#[derive(Clone, Debug)]
pub enum RecoveryLimit {
    /// What every host that may take a cell of a bucket reads, at the storage version this says it
    /// is at: more, with no restart, once the bucket is ratcheted to [`STREAMED_TAKES`].
    Of(Arc<formats::Ratchet>),
    /// The same, or `cap` if less: what the operator set as `[peers].wal_recovery_limit`.
    Capped { ratchet: Arc<formats::Ratchet>, cap: u64 },
    /// As a test or a benchmark says.
    Fixed(u64),
}

impl RecoveryLimit {
    /// The limit now. It only rises.
    pub fn bytes(&self) -> u64 {
        match self {
            Self::Capped { cap, .. } => self.every_taker_reads().min(*cap),
            Self::Of(_) | Self::Fixed(_) => self.every_taker_reads(),
        }
    }

    /// What no writer may pass, whatever its peer's operator set: a writer doesn't know a lower
    /// limit of its peer's, whose refusal is then no fault of its own.
    fn every_taker_reads(&self) -> u64 {
        match self {
            Self::Of(ratchet) | Self::Capped { ratchet, .. } => {
                if ratchet.storage() >= STREAMED_TAKES {
                    MAX_RECOVERY_BYTES
                } else {
                    MAX_RECOVERY_BYTES_AT_ONCE
                }
            }
            Self::Fixed(bytes) => *bytes,
        }
    }
}

impl From<u64> for RecoveryLimit {
    fn from(bytes: u64) -> Self {
        Self::Fixed(bytes)
    }
}

/// Process-scoped NVMe backup store owned by a `cladefsd` instance.
pub struct PeerWalStore {
    boot_id: u64,
    recovery_limit: RecoveryLimit,
    disks: Vec<PeerWalDisk>,
    draining: AtomicBool,
    cells: Mutex<BTreeMap<CellId, CellBackup>>,
    /// The last [`ReplicaSession`]'s number.
    sessions: AtomicU64,
    empty_event: Event,
    drain_event: Event,
}

impl std::fmt::Debug for PeerWalStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerWalStore")
            .field("boot_id", &base32_id::Short(self.boot_id))
            .field("disks", &self.disks.len())
            .field("draining", &self.draining.load(Ordering::Acquire))
            .finish()
    }
}

impl PeerWalStore {
    /// Initializes a process-scoped Peer WAL store across `disks`, binding to the daemon's
    /// unified per-boot `boot_id` and wiping any stale `<disk>/peer-wal/` scratch directories left
    /// by a prior process. It holds up to `recovery_limit` of a cell.
    pub async fn open(
        boot_id: u64,
        disks: Vec<PeerWalDisk>,
        recovery_limit: impl Into<RecoveryLimit>,
    ) -> Result<Arc<Self>, Error> {
        ensure!(boot_id != 0, "PeerWalStore requires a non-zero boot_id");
        ensure!(!disks.is_empty(), "PeerWalStore requires at least one managed disk");
        for disk in &disks {
            let dir = disk.root.join(PEER_WAL_SUBDIR);
            if host_fs::aio::exists(&dir)
                .await
                .with_context(|| format!("checking stale peer-wal dir {}", dir.display()))?
            {
                host_fs::aio::remove_dir_all(&dir)
                    .await
                    .with_context(|| format!("wiping stale peer-wal dir {}", dir.display()))?;
            }
            host_fs::aio::create_dir_all(&dir)
                .await
                .with_context(|| format!("creating peer-wal dir {}", dir.display()))?;
        }
        let incarnation = WalId::Boot(boot_id);
        bucket_cell::trace_peer_wal!(
            None,
            bucket_cell::spec_trace::PeerWalEventKind::RegisterHost { incarnation }
        );
        Ok(Arc::new(Self {
            boot_id,
            recovery_limit: recovery_limit.into(),
            disks,
            draining: AtomicBool::new(false),
            cells: Mutex::new(BTreeMap::new()),
            sessions: AtomicU64::new(0),
            empty_event: Event::new(),
            drain_event: Event::new(),
        }))
    }

    /// This daemon process's unified odd non-zero per-boot ID.
    pub fn boot_id(&self) -> u64 {
        self.boot_id
    }

    /// This daemon process's backup peer identity (`WalId::Boot(self.boot_id)`).
    pub fn incarnation(&self) -> WalId {
        WalId::Boot(self.boot_id)
    }

    /// The most bytes of a cell it holds now.
    pub fn recovery_limit(&self) -> u64 {
        self.recovery_limit.bytes()
    }

    /// Whether this backup peer is draining (`SIGTERM`) and rejecting new sessions.
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    /// Lightweight preflight (`PeerWalCheck`, rule `check_peer_before_take`): returns `true` iff
    /// `expected_inc` matches this process's live boot ID.
    pub fn check_incarnation(&self, expected_inc: WalId) -> bool {
        expected_inc == self.incarnation()
    }

    /// Opens a backup session for `(cell, writer_epoch)` starting after `base_commit`, which any
    /// before it of the same epoch has no say in from then on. Enforces `open_checks_epoch`.
    pub async fn open_replica(
        &self,
        cell: CellId,
        writer_epoch: u64,
        base_commit: u64,
    ) -> Result<ReplicaSession, PeerWalError> {
        if writer_epoch == 0 {
            return Err(PeerWalError::Invalid("writer_epoch must be non-zero".into()));
        }
        if self.is_draining() {
            return Err(PeerWalError::Draining);
        }
        let disk_idx = self.pick_disk()?;
        let dir = replica_dir(&self.disks[disk_idx].root, cell, writer_epoch);
        let io_lock = Arc::clone(&self.lock_cells().entry(cell).or_default().io_lock);
        let _io_guard = io_lock.lock().await;

        // Check epoch / promise rules before touching disk. `io_lock` keeps what they find so.
        let id = self.sessions.fetch_add(1, Ordering::Relaxed) + 1;
        {
            let mut cells = self.lock_cells();
            if self.is_draining() {
                return Err(PeerWalError::Draining);
            }
            let entry = cells.entry(cell).or_default();
            if writer_epoch < entry.promised_epoch {
                return Err(PeerWalError::Fenced {
                    writer_epoch,
                    promised_epoch: entry.promised_epoch,
                });
            }
            if let Some(active) = &mut entry.active {
                if active.writer_epoch != writer_epoch {
                    return Err(PeerWalError::EpochConflict {
                        existing_epoch: active.writer_epoch,
                    });
                }
                // Idempotent re-attach of the same writer epoch on reconnect.
                active.session = id;
                active.reopened = true;
                active.stream_connected = true;
                active.disconnected_at = None;
                active.drain_retry_at = None;
                active.drain_backoff = Duration::ZERO;
                return Ok(active.session_of(cell));
            }
        }
        host_fs::aio::create_dir_all(&dir)
            .await
            .map_err(|err| PeerWalError::Io(format!("creating {}: {err}", dir.display())))?;

        // Only now, with nothing left to wait for: an opening given up on before leaves no replica
        // that has no stream, which no drain would end.
        let mut cells = self.lock_cells();
        if self.is_draining() {
            return Err(PeerWalError::Draining);
        }
        let entry = cells.entry(cell).or_default();
        entry.promised_epoch = entry.promised_epoch.max(writer_epoch);
        let active = entry.active.insert(ActiveReplica {
            writer_epoch,
            session: id,
            reopened: false,
            end_commit: base_commit,
            disk_idx,
            dir,
            segments: BTreeMap::new(),
            stream_connected: true,
            disconnected_at: None,
            drain_tx: drain_channel().0,
            self_drain_holder: None,
            drain_retry_at: None,
            drain_backoff: Duration::ZERO,
        });
        Ok(active.session_of(cell))
    }

    fn lock_cells(&self) -> std::sync::MutexGuard<'_, BTreeMap<CellId, CellBackup>> {
        self.cells.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Appends one `ReplicaRecord` via 4 KiB-aligned `O_DIRECT` `pwrite` (no `fdatasync`).
    /// Enforces `enforce_promise`, serialized per cell against [`Self::fence_and_read`] via
    /// `CellBackup::io_lock` so an append never races a fence or advances `seg.offset` before the
    /// `O_DIRECT` write succeeds (review #1540 #6485, #6493).
    pub async fn append(
        &self,
        session: &ReplicaSession,
        record: &ReplicaRecord,
    ) -> Result<(), PeerWalError> {
        let ReplicaSession { cell, writer_epoch, .. } = *session;
        let not_open = PeerWalError::NotOpen { cell, writer_epoch };
        let buf = encode_frame(record)?;
        let write_len = buf.bytes().len() as u64;

        let io_lock = {
            let mut cells = self.lock_cells();
            let entry = cells.get_mut(&cell).ok_or_else(|| not_open.clone())?;
            entry.of(session)?;
            Arc::clone(&entry.io_lock)
        };
        let _io_guard = io_lock.lock().await;

        // Validate session, reserve disk budget, and snapshot the current append offset WITHOUT
        // advancing `seg.offset` until after the `O_DIRECT` write succeeds.
        let (file, offset, charge, seg_path) = {
            let mut cells = self.lock_cells();
            let active = cells.get_mut(&cell).ok_or_else(|| not_open.clone())?.of(session)?;
            // A writer waits for room itself (`PeerWalReplicator`): this holds one that doesn't, of
            // an older build, to what every taker reads (rule `bounded_backlog`).
            let (held, limit) = (active.held(), self.recovery_limit());
            if held.saturating_add(write_len) > limit {
                let refused = PeerWalError::BacklogFull { held, needed: write_len, limit };
                if !active.reopened
                    && held.saturating_add(write_len) > self.recovery_limit.every_taker_reads()
                {
                    bucket_cell::buggify::violated(|| format!("a writer of {cell}: {refused}"));
                }
                return Err(refused);
            }
            let disk = &self.disks[active.disk_idx];
            // Honour disk health and placement (`!Offline` and `!ReadOnly`): a disk made
            // `read_only` or taken offline refuses further backup records (board 20443).
            if !disk.host_disk.accepts_writes() {
                return Err(PeerWalError::ResourceExhausted);
            }
            // Its writer waits for the bucket then, where a cell of this host's would be refused its
            // guest's writes.
            let Some(charge) = Charge::admitted(&disk.host_disk, write_len) else {
                bucket_cell::buggify::probe("peer_wal.refused_for_its_own_cells");
                return Err(PeerWalError::ResourceExhausted);
            };
            let path = active.dir.join(format!("{:020}.log", record.segment));
            match active.segments.get(&record.segment) {
                Some(seg) => (Some(Arc::clone(&seg.file)), seg.offset, charge, path),
                None => (None, 0, charge, path),
            }
        };

        let write_result = host_fs::blocking_async({
            let path = seg_path.clone();
            // sync host_fs: O_DIRECT open/write inside `host_fs::blocking_async`.
            move || -> io::Result<Arc<ReplicaFile>> {
                if let Some(file) = file {
                    file.append(buf.bytes(), offset, charge)?;
                    return Ok(file);
                }
                // sync host_fs: `direct::bypass` requires a synchronous `host_fs::File`.
                let file = host_fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&path)?;
                let file = ReplicaFile { file, path, charge: Charge::none(&charge.disk) };
                let written = direct::bypass(&file.file, &file.path)
                    .and_then(|()| file.append(buf.bytes(), offset, charge));
                if written.is_err() {
                    file.remove();
                }
                written.map(|()| Arc::new(file))
            }
        })
        .await;

        // Still the session's, as `io_lock` keeps fences, opens and drops out: only a trim may have
        // run meanwhile.
        let mut cells = self.lock_cells();
        let active = cells.get_mut(&cell).ok_or(not_open)?.of(session)?;
        // Failed, `seg.offset` was never advanced, so no zero-filled gap can be left behind.
        let file = write_result
            .map_err(|err| PeerWalError::Io(format!("writing {}: {err}", seg_path.display())))?;
        if offset == 0 {
            active.segments.insert(record.segment, SegmentFile { file, offset: write_len });
        } else if let Some(seg) = active.segments.get_mut(&record.segment) {
            // Else trimmed while this append ran.
            seg.offset = seg.offset.saturating_add(write_len);
        }
        active.end_commit = active.end_commit.max(record.commit_seq);
        if record.completes_commit {
            let replica_end = active.end_commit;
            let backup_inc = self.incarnation();
            bucket_cell::trace_peer_wal!(
                Some(cell),
                bucket_cell::spec_trace::PeerWalEventKind::PeerAppend {
                    backup_host: bucket_cell::spec_trace::current_host_id(),
                    backup_inc,
                    writer_epoch,
                    seq: record.commit_seq,
                    replica_end,
                }
            );
        }
        Ok(())
    }

    /// Unlinks acknowledged segment files `<= through_segment` in O(1), which count no more once
    /// nobody reads them ([`ReplicaFile`]); nothing, for a session whose replica is dropped or another's.
    pub async fn trim(&self, session: &ReplicaSession, through_segment: u64) {
        let to_remove = {
            let mut cells = self.lock_cells();
            let Some(active) = cells.get_mut(&session.cell).and_then(|e| e.active.as_mut()) else {
                return;
            };
            if active.session != session.id {
                return;
            }
            let keys: Vec<u64> =
                active.segments.range(..=through_segment).map(|(&seg, _)| seg).collect();
            let removed = keys.iter().filter_map(|seg| active.segments.remove(seg));
            removed.map(|segment| segment.file).collect::<Vec<_>>()
        };
        host_fs::blocking_async(move || to_remove.iter().for_each(|file| file.remove())).await;
    }

    /// Atomically fences `cell` at `new_epoch` (`fence_before_read`), and gives every stored
    /// [`ReplicaRecord`] in segment/append order, read as it is asked for.
    ///
    /// Acquires the per-cell `io_lock` before raising `promised_epoch` and snapshotting segment
    /// offsets so no concurrent `append` can straddle the fence (review #1540 #6485).
    pub async fn fence_and_read(
        &self,
        cell: CellId,
        new_epoch: u64,
        expected_inc: WalId,
    ) -> Result<ReplicaRecords, PeerWalError> {
        if expected_inc != self.incarnation() {
            return Err(PeerWalError::WrongIncarnation);
        }
        let io_lock = {
            let mut cells = self.lock_cells();
            Arc::clone(&cells.entry(cell).or_default().io_lock)
        };
        let _io_guard = io_lock.lock().await;

        let mut cells = self.lock_cells();
        let entry = cells.entry(cell).or_default();
        // Rule `fence_before_read`: raise promise BEFORE reading any bytes.
        entry.promised_epoch = entry.promised_epoch.max(new_epoch);
        let promised_epoch = entry.promised_epoch;
        let replica_end = entry.active.as_ref().map_or(0, |a| a.end_commit);
        let backup_inc = self.incarnation();
        bucket_cell::trace_peer_wal!(
            Some(cell),
            bucket_cell::spec_trace::PeerWalEventKind::FenceAndRead {
                backup_host: bucket_cell::spec_trace::current_host_id(),
                backup_inc,
                writer_epoch: new_epoch,
                promised_epoch,
                replica_end,
            }
        );
        let segments = entry.active.iter().flat_map(|active| active.segments.values());
        let files: VecDeque<Reading> = segments
            .map(|segment| Reading { file: Arc::clone(&segment.file), at: 0, len: segment.offset })
            .collect();
        let (held, limit) = (files.iter().map(|file| file.len).sum::<u64>(), self.recovery_limit());
        if held > limit {
            // Every commit in it was answered, and a host of an earlier build can't take the cell.
            bucket_cell::buggify::violated(|| {
                format!("a taker of {cell}: its peer holds {held} bytes, past {limit}")
            });
        }
        Ok(records_of(files))
    }

    /// Drops the replica for `(cell, writer_epoch)`, deleting its process-scoped NVMe directory,
    /// whose files count no more once nobody reads them ([`ReplicaFile`]).
    pub async fn drop_replica(
        &self,
        cell: CellId,
        expected_inc: WalId,
        writer_epoch: u64,
    ) -> Result<(), PeerWalError> {
        self.drop_replica_with_id(cell, expected_inc, writer_epoch, 0).await
    }

    /// Drops the replica for `(cell, writer_epoch)`, recording optional non-zero trace correlation
    /// `drop_id` on the emitted `DropReplica` event.
    pub async fn drop_replica_with_id(
        &self,
        cell: CellId,
        expected_inc: WalId,
        writer_epoch: u64,
        drop_id: u64,
    ) -> Result<(), PeerWalError> {
        if expected_inc != self.incarnation() {
            return Err(PeerWalError::WrongIncarnation);
        }
        self.drop_if(cell, false, (drop_id != 0).then_some(drop_id), |active| {
            active.writer_epoch == writer_epoch
        })
        .await;
        Ok(())
    }

    /// Drops the replica of `session` ([`Self::drop_replica`]), unless it is dropped or another's.
    pub async fn drop_session(&self, session: &ReplicaSession) {
        self.drop_session_with_id(session, 0).await;
    }

    /// Drops the replica of `session`, recording optional non-zero trace correlation `drop_id` on
    /// the emitted `DropReplica` event.
    pub async fn drop_session_with_id(&self, session: &ReplicaSession, drop_id: u64) {
        self.drop_if(session.cell, false, (drop_id != 0).then_some(drop_id), |active| {
            active.session == session.id
        })
        .await;
    }

    /// Drops an orphaned replica of `session` during background sweep.
    pub async fn sweep_session(&self, session: &ReplicaSession) {
        self.drop_if(session.cell, true, None, |active| active.session == session.id).await;
    }

    async fn drop_if(
        &self,
        cell: CellId,
        is_sweep: bool,
        drop_id: Option<u64>,
        which: impl Fn(&ActiveReplica) -> bool,
    ) {
        let Some(io_lock) = self.lock_cells().get(&cell).map(|entry| Arc::clone(&entry.io_lock))
        else {
            return;
        };
        let _io_guard = io_lock.lock().await;
        let removed = {
            let mut cells = self.lock_cells();
            let active = cells.get_mut(&cell).and_then(|entry| entry.active.take_if(|a| which(a)));
            self.notify_if_empty(&cells);
            active
        };
        if let Some(ActiveReplica { dir, segments, writer_epoch, .. }) = removed {
            let backup_inc = self.incarnation();
            bucket_cell::trace_peer_wal!(
                Some(cell),
                bucket_cell::spec_trace::PeerWalEventKind::DropReplica {
                    backup_host: bucket_cell::spec_trace::current_host_id(),
                    backup_inc,
                    writer_epoch,
                    is_sweep,
                    drop_id,
                }
            );
            host_fs::blocking_async(move || {
                segments.values().for_each(|segment| segment.file.remove());
                // Empty by now, or what is left counts; wiped again on next boot.
                // sync host_fs: with the removals before it, as `ReplicaFile::remove` says.
                let _ = host_fs::remove_dir_all(&dir);
            })
            .await;
        }
    }

    /// Marks the stream of `session` disconnected without `Drop`, so the orphan self-drainer can
    /// reclaim its replica if the writer died.
    pub fn mark_stream_disconnected(&self, session: &ReplicaSession) {
        let mut cells = self.lock_cells();
        if let Some(active) = cells.get_mut(&session.cell).and_then(|entry| entry.active.as_mut())
            && active.session == session.id
        {
            active.stream_connected = false;
            active.disconnected_at = Some(Instant::now());
        }
    }

    /// Enters controlled shutdown (`SIGTERM`) drain mode: refuses new `open_replica` calls while
    /// keeping existing streams serving at full speed and notifying every connected writer to
    /// perform a zero-pause `B1 -> B2` handoff.
    pub fn start_drain(&self) {
        self.draining.store(true, Ordering::Release);
        let backup_inc = self.incarnation();
        bucket_cell::trace_peer_wal!(
            None,
            bucket_cell::spec_trace::PeerWalEventKind::StartBackupDrain {
                backup_host: bucket_cell::spec_trace::current_host_id(),
                backup_inc,
            }
        );
        let mut cells = self.lock_cells();
        for entry in cells.values_mut() {
            if let Some(active) = &mut entry.active {
                active.drain_tx.trigger();
                // Entering drain resets any serving-mode backoff so orphaned replicas retry
                // promptly at draining cadence.
                active.drain_retry_at = None;
                active.drain_backoff = Duration::ZERO;
            }
        }
        self.notify_if_empty(&cells);
        self.drain_event.notify(usize::MAX);
    }

    /// Returns an event listener notified when [`Self::start_drain`] is called.
    pub fn listen_drain(&self) -> event_listener::EventListener {
        self.drain_event.listen()
    }

    /// Number of active un-dropped replica sessions currently held on this host.
    pub fn active_count(&self) -> usize {
        let cells = self.lock_cells();
        cells.values().filter(|e| e.active.is_some()).count()
    }

    /// Every replica held on this host.
    pub fn held_replicas(&self) -> Vec<HeldReplica> {
        let cells = self.lock_cells();
        let held = |(&cell, entry): (&CellId, &CellBackup)| {
            let active = entry.active.as_ref()?;
            Some(HeldReplica {
                cell,
                writer_epoch: active.writer_epoch,
                promised_epoch: entry.promised_epoch,
                connected: active.stream_connected,
            })
        };
        cells.iter().filter_map(held).collect()
    }

    /// Waits until every active replica session has been dropped (during controlled shutdown).
    pub async fn wait_empty(&self) {
        loop {
            let listener = self.empty_event.listen();
            if self.active_count() == 0 {
                return;
            }
            listener.await;
        }
    }

    /// Returns whether `(cell, writer_epoch)` is still an active, un-fenced replica whose writer
    /// stream is disconnected (re-checked by the orphan drainer right before taking `<C>head`).
    ///
    /// Not one fenced by a higher `promised_epoch` (`fence_and_read`): a replacement writer has
    /// taken the cell, and uploads the recovered tail itself (review #1550 #6508).
    pub fn is_disconnected(&self, cell: CellId, writer_epoch: u64) -> bool {
        let cells = self.lock_cells();
        cells.get(&cell).is_some_and(|e| {
            e.promised_epoch <= writer_epoch
                && e.active
                    .as_ref()
                    .is_some_and(|a| a.writer_epoch == writer_epoch && !a.stream_connected)
        })
    }

    /// Returns this replica's stable orphan self-drain holder ID, minting and storing one via
    /// `mint` on the first attempt for `(cell, writer_epoch)`.
    pub fn get_or_set_self_drain_holder(
        &self,
        cell: CellId,
        writer_epoch: u64,
        mint: impl FnOnce() -> u64,
    ) -> Option<u64> {
        let mut cells = self.lock_cells();
        let active = cells.get_mut(&cell).and_then(|e| e.active.as_mut())?;
        if active.writer_epoch != writer_epoch {
            return None;
        }
        Some(*active.self_drain_holder.get_or_insert_with(|| mint().max(1)))
    }

    /// Returns whether `holder` matches the orphan self-drain holder ID for the active replica
    /// `(cell, writer_epoch)`.
    pub fn is_self_drain_holder(&self, cell: CellId, writer_epoch: u64, holder: u64) -> bool {
        if holder == 0 {
            return false;
        }
        let cells = self.lock_cells();
        cells
            .get(&cell)
            .and_then(|e| e.active.as_ref())
            .is_some_and(|a| a.writer_epoch == writer_epoch && a.self_drain_holder == Some(holder))
    }

    /// Schedules the next orphan self-drain check for `(cell, writer_epoch)` with bounded
    /// exponential backoff (`50ms..=500ms` while draining, `2s..=30s` while serving), whether
    /// because an attempt failed or because another writer currently holds `<C>head`. Reads
    /// `is_draining()` under `self.cells` so a concurrent `start_drain()` reset is never
    /// overwritten with serving-mode delays.
    pub fn defer_orphan_drain(&self, cell: CellId, writer_epoch: u64) {
        let mut cells = self.lock_cells();
        let (first, max) = if self.is_draining() {
            (Duration::from_millis(50), Duration::from_millis(500))
        } else {
            (Duration::from_secs(2), Duration::from_secs(30))
        };
        if let Some(active) = cells.get_mut(&cell).and_then(|e| e.active.as_mut())
            && active.writer_epoch == writer_epoch
        {
            let next = if active.drain_backoff.is_zero() {
                first
            } else {
                active.drain_backoff.saturating_mul(2).clamp(first, max)
            };
            active.drain_backoff = next;
            active.drain_retry_at = Some(Instant::now() + next);
        }
    }

    /// The sessions whose writer's stream ended at least `min_age` ago without its replica
    /// dropped, and whose retry backoff (if any) has elapsed. A writer back since has another
    /// session. The replica of one may be fenced: what fenced it drops it once done, but may die
    /// first, or its `Drop` be lost, which nothing sends again (rule `sweep_fenced`, board 20059).
    pub fn orphaned_since(&self, min_age: Duration) -> Vec<ReplicaSession> {
        let now = Instant::now();
        let cells = self.lock_cells();
        let mut out = Vec::new();
        for (&cell, entry) in &*cells {
            if let Some(active) = &entry.active
                && !active.stream_connected
                && active
                    .disconnected_at
                    .is_some_and(|at| now.saturating_duration_since(at) >= min_age)
                && active.drain_retry_at.is_none_or(|at| now >= at)
            {
                out.push(active.session_of(cell));
            }
        }
        out
    }

    fn notify_if_empty(&self, cells: &BTreeMap<CellId, CellBackup>) {
        if cells.values().all(|e| e.active.is_none()) {
            self.empty_event.notify(usize::MAX);
        }
    }

    /// The disk with the most room for a new replica among disks accepting new cells (`Online` and
    /// `ReadWrite`); none, if none qualifies (board 20443).
    fn pick_disk(&self) -> Result<usize, PeerWalError> {
        let rooms = self.disks.iter().enumerate().filter_map(|(idx, disk)| {
            if !disk.host_disk.accepts_new_cells() {
                return None;
            }
            let room = disk.host_disk.spare_for_new_backup();
            (room > 0).then_some((idx, room))
        });
        let most = rooms.max_by_key(|&(idx, room)| (room, std::cmp::Reverse(idx)));
        most.map(|(idx, _)| idx).ok_or(PeerWalError::ResourceExhausted)
    }
}

fn replica_dir(root: &Path, cell: CellId, writer_epoch: u64) -> PathBuf {
    root.join(PEER_WAL_SUBDIR)
        .join(base32_id::Padded(cell.tenant).to_string())
        .join(base32_id::Padded(cell.id).to_string())
        .join(format!("{writer_epoch:020}"))
}

/// One live bidirectional replication stream from writer `W` to a backup peer `B`.
pub trait PeerWalStream: Send + Sync {
    /// The remote peer descriptor (`epoch`, `incarnation`, `addr`) bound when the stream opened.
    fn peer(&self) -> &WalPeer;
    /// Sends one [`ReplicaRecord`] and resolves once the backup peer has written it to NVMe and
    /// ACKed.
    fn append(&self, record: Arc<ReplicaRecord>) -> BoxFuture<'static, Result<(), PeerWalError>>;
    /// Tells the peer that the bucket has the segments `<= through_segment`, which it then drops:
    /// before it takes any record appended after this. False if this can't be sent now, and the
    /// peer keeps them until a later one is.
    #[must_use]
    fn trim(&self, through_segment: u64) -> bool;
    /// Resolves `true` once the backup peer signals controlled shutdown (`DrainRequested`), or
    /// `false` once it answers nothing more without that signal: it refused a record, crashed or
    /// was disconnected, which no append may be there to hear.
    fn drain_requested(&self) -> BoxFuture<'static, bool>;
    /// Closes the stream, optionally sending `Drop` to delete the peer's replica files.
    fn close(&self, drop_replica: bool) -> BoxFuture<'static, ()>;
}

/// Transport-agnostic client interface used by `local_cell` writers and recovery to talk to
/// remote backup peers (backed by mTLS gRPC in `cladefsd::peers`, or in-memory mocks in tests).
pub trait PeerWalClient: Send + Sync {
    /// The most bytes of a cell that a backup peer may hold now ([`RecoveryLimit`]).
    fn recovery_limit(&self) -> u64;
    /// Picks a candidate backup peer address from the live peer list, excluding addresses in
    /// `exclude` and preferring a distinct `zone` / failure domain when configured.
    fn pick_peer(&self, exclude: &[String]) -> Option<String>;
    /// Preflight check (`PeerWalCheck`, rule `check_peer_before_take`): returns `Ok(true)` iff
    /// `peer.addr` is reachable and holds `peer.incarnation`.
    fn check_peer(
        &self,
        cell: CellId,
        peer: &WalPeer,
    ) -> BoxFuture<'static, Result<bool, PeerWalError>>;
    /// Fences `peer` at `new_epoch`, and gives all the [`ReplicaRecord`]s it holds.
    fn fence_and_read(
        &self,
        cell: CellId,
        new_epoch: u64,
        peer: &WalPeer,
    ) -> BoxFuture<'static, Result<ReplicaRecords, PeerWalError>>;
    /// Opens a live replication stream to `addr` for `(cell, writer_epoch)` starting after
    /// `base_commit`.
    fn open_stream(
        &self,
        cell: CellId,
        writer_epoch: u64,
        base_commit: u64,
        addr: &str,
    ) -> BoxFuture<'static, Result<Arc<dyn PeerWalStream>, PeerWalError>>;
    /// Explicitly drops the replica on `peer` after clearing/replacing `<C>head.wal_peer`.
    fn drop_replica(
        &self,
        cell: CellId,
        peer: &WalPeer,
    ) -> BoxFuture<'static, Result<(), PeerWalError>>;
}

impl std::fmt::Debug for dyn PeerWalClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PeerWalClient")
    }
}

/// In-process [`PeerWalClient`] backed directly by a [`PeerWalStore`] (for benchmarks and
/// single-process tests).
pub struct InProcessPeerWalClient {
    addr: String,
    store: Arc<PeerWalStore>,
}

impl InProcessPeerWalClient {
    pub fn new(addr: impl Into<String>, store: Arc<PeerWalStore>) -> Arc<Self> {
        Arc::new(Self { addr: addr.into(), store })
    }
}

struct InProcessStream {
    peer: WalPeer,
    store: Arc<PeerWalStore>,
    session: ReplicaSession,
    /// The last segment trimmed, which each append trims through first, as the task that trims may
    /// not have run yet.
    trimmed: Arc<Mutex<Option<u64>>>,
}

impl PeerWalStream for InProcessStream {
    fn peer(&self) -> &WalPeer {
        &self.peer
    }

    fn append(&self, record: Arc<ReplicaRecord>) -> BoxFuture<'static, Result<(), PeerWalError>> {
        let (store, session) = (Arc::clone(&self.store), self.session.clone());
        let trimmed = Arc::clone(&self.trimmed);
        Box::pin(async move {
            let through = *trimmed.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(through) = through {
                store.trim(&session, through).await;
            }
            store.append(&session, &record).await
        })
    }

    fn trim(&self, through_segment: u64) -> bool {
        {
            let mut trimmed =
                self.trimmed.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            *trimmed = (*trimmed).max(Some(through_segment));
        }
        let (store, session) = (Arc::clone(&self.store), self.session.clone());
        drop(tokio::spawn(async move { store.trim(&session, through_segment).await }));
        true
    }

    fn drain_requested(&self) -> BoxFuture<'static, bool> {
        let drain = self.session.drain.clone();
        Box::pin(async move { drain.wait_draining().await })
    }

    fn close(&self, drop_replica: bool) -> BoxFuture<'static, ()> {
        let (store, session) = (Arc::clone(&self.store), self.session.clone());
        let (backup_inc, writer_epoch) = (self.peer.incarnation, self.peer.epoch);
        Box::pin(async move {
            if drop_replica {
                let drop_id = bucket_cell::spec_trace::next_drop_id();
                if drop_id != 0 {
                    bucket_cell::trace_peer_wal!(
                        Some(session.cell),
                        bucket_cell::spec_trace::PeerWalEventKind::SendDropReplica {
                            backup_inc,
                            writer_epoch,
                            drop_id,
                        }
                    );
                }
                store.drop_session_with_id(&session, drop_id).await;
            } else {
                store.mark_stream_disconnected(&session);
            }
        })
    }
}

impl PeerWalClient for InProcessPeerWalClient {
    fn recovery_limit(&self) -> u64 {
        self.store.recovery_limit()
    }

    fn pick_peer(&self, exclude: &[String]) -> Option<String> {
        (!exclude.contains(&self.addr)).then(|| self.addr.clone())
    }

    fn check_peer(
        &self,
        _cell: CellId,
        peer: &WalPeer,
    ) -> BoxFuture<'static, Result<bool, PeerWalError>> {
        let ok = self.store.check_incarnation(peer.incarnation);
        Box::pin(async move { Ok(ok) })
    }

    fn fence_and_read(
        &self,
        cell: CellId,
        new_epoch: u64,
        peer: &WalPeer,
    ) -> BoxFuture<'static, Result<ReplicaRecords, PeerWalError>> {
        let store = Arc::clone(&self.store);
        let inc = peer.incarnation;
        Box::pin(async move { store.fence_and_read(cell, new_epoch, inc).await })
    }

    fn open_stream(
        &self,
        cell: CellId,
        writer_epoch: u64,
        base_commit: u64,
        addr: &str,
    ) -> BoxFuture<'static, Result<Arc<dyn PeerWalStream>, PeerWalError>> {
        let store = Arc::clone(&self.store);
        let addr = addr.to_owned();
        Box::pin(async move {
            let session = store.open_replica(cell, writer_epoch, base_commit).await?;
            let peer = WalPeer { epoch: writer_epoch, incarnation: store.incarnation(), addr };
            let trimmed = Arc::default();
            Ok(Arc::new(InProcessStream { peer, store, session, trimmed })
                as Arc<dyn PeerWalStream>)
        })
    }

    fn drop_replica(
        &self,
        cell: CellId,
        peer: &WalPeer,
    ) -> BoxFuture<'static, Result<(), PeerWalError>> {
        let store = Arc::clone(&self.store);
        let inc = peer.incarnation;
        let epoch = peer.epoch;
        Box::pin(async move {
            let drop_id = bucket_cell::spec_trace::next_drop_id();
            if drop_id != 0 {
                bucket_cell::trace_peer_wal!(
                    Some(cell),
                    bucket_cell::spec_trace::PeerWalEventKind::SendDropReplica {
                        backup_inc: inc,
                        writer_epoch: epoch,
                        drop_id,
                    }
                );
            }
            store.drop_replica_with_id(cell, inc, epoch, drop_id).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bucket_cell::host_disk::HostDisk;

    fn sample_record(commit_seq: u64, segment: u64) -> ReplicaRecord {
        ReplicaRecord {
            commit_seq,
            segment,
            log_header: vec![0x11; crate::wal::LOG_RECORDS as usize],
            framed_record: vec![0x22; 128],
            own_extents: vec![(7, vec![0x33; 64])],
            completes_commit: true,
        }
    }

    /// All that `store` holds of `cell`, fenced at `epoch`.
    async fn read(store: &PeerWalStore, cell: CellId, epoch: u64) -> Vec<ReplicaRecord> {
        let records = store.fence_and_read(cell, epoch, store.incarnation()).await.unwrap();
        records.try_collect().await.unwrap()
    }

    #[test]
    fn frame_encode_decode_roundtrip_and_hostile_bounds() {
        let rec = sample_record(1, 0);
        let buf = encode_frame(&rec).unwrap();
        assert_eq!(buf.bytes().len() % (DIRECT_BLOCK as usize), 0);
        let len = buf.bytes().len();
        assert_eq!(decode_frame(buf.bytes()), Ok(Frame::Whole(rec.clone(), len)));

        // One cut short says how long it is.
        assert_eq!(decode_frame(&buf.bytes()[..len - 1]), Ok(Frame::Short(len)));
        assert_eq!(decode_frame(&[]), Ok(Frame::Short(DIRECT_BLOCK as usize)));

        // Corrupt magic, CRC and lengths rejected.
        for at in [0, FRAME_HEADER_LEN] {
            let mut bad = buf.bytes().to_vec();
            bad[at] ^= 0x01;
            assert!(decode_frame(&bad).is_err());
        }
        for bad_len in [0, MAX_RECORD_BYTES as u32 + 1, u32::MAX] {
            let mut bad = buf.bytes().to_vec();
            bad[4..8].copy_from_slice(&bad_len.to_le_bytes());
            assert!(decode_frame(&bad).is_err());
        }

        // Invalid record bounds rejected.
        let mut zero_commit = rec.clone();
        zero_commit.commit_seq = 0;
        assert!(encode_frame(&zero_commit).is_err());

        let mut bad_hdr = rec.clone();
        bad_hdr.log_header = vec![1, 2, 3];
        assert!(encode_frame(&bad_hdr).is_err());

        let mut empty_rec = rec;
        empty_rec.framed_record.clear();
        assert!(encode_frame(&empty_rec).is_err());
    }

    /// A host of a build that reads storage 13 may refuse a cell whose peer holds more than 256 MiB
    /// of it, which would lose what the peer answered.
    #[test]
    fn a_peer_holds_more_only_once_no_host_that_refuses_it_may_take_a_cell() {
        let at = |storage| RecoveryLimit::Of(Arc::new(formats::Ratchet::at(storage))).bytes();
        assert_eq!([12, 13].map(at), [256 << 20; 2]);
        assert_eq!([14, 15, u32::MAX].map(at), [MAX_RECOVERY_BYTES; 3]);

        let capped = |storage, cap| {
            RecoveryLimit::Capped { ratchet: Arc::new(formats::Ratchet::at(storage)), cap }.bytes()
        };
        assert_eq!(capped(13, 6 << 20), 6 << 20);
        assert_eq!(capped(13, MAX_RECOVERY_BYTES), MAX_RECOVERY_BYTES_AT_ONCE);
        assert_eq!(capped(14, 6 << 20), 6 << 20);
        assert_eq!(capped(14, 2 * MAX_RECOVERY_BYTES), MAX_RECOVERY_BYTES);
    }

    #[test]
    fn store_enforces_incarnation_open_epoch_fence_trim_and_wipe_on_restart() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().to_path_buf();
            let host_disk = host_fs::blocking_async(move || HostDisk::of(&path)).await.unwrap();
            let disk = PeerWalDisk { root: tmp.path().to_path_buf(), host_disk: host_disk.clone() };
            let store =
                PeerWalStore::open(0x1001, vec![disk.clone()], MAX_RECOVERY_BYTES).await.unwrap();
            let inc1 = store.incarnation();
            let cell = CellId { tenant: 1, id: 42 };

            // Open epoch 2 and append two segments.
            let session = store.open_replica(cell, 2, 0).await.unwrap();
            assert!(!session.drain().is_draining());
            let r1 = sample_record(1, 0);
            let r2 = sample_record(2, 1);
            store.append(&session, &r1).await.unwrap();
            store.append(&session, &r2).await.unwrap();
            assert!(host_disk.wal.get() >= 2 * DIRECT_BLOCK);

            // Rule `open_checks_epoch`: zombie epoch 1 refused and cannot clobber epoch 2!
            assert_eq!(
                store.open_replica(cell, 1, 0).await.unwrap_err(),
                PeerWalError::Fenced { writer_epoch: 1, promised_epoch: 2 }
            );
            // Wrong boot ID refused.
            let wrong_inc = WalId::Boot(0x1003);
            assert_eq!(
                store.drop_replica(cell, wrong_inc, 2).await.unwrap_err(),
                PeerWalError::WrongIncarnation
            );

            // Trim segment 0 frees its bytes.
            let before_trim = host_disk.wal.get();
            store.trim(&session, 0).await;
            assert!(host_disk.wal.get() < before_trim);

            // Controlled drain notifies active stream and rejects new opens.
            store.start_drain();
            assert!(session.drain().wait_draining().await);
            assert!(session.drain().is_draining());
            assert_eq!(
                store.open_replica(CellId { tenant: 1, id: 99 }, 1, 0).await.unwrap_err(),
                PeerWalError::Draining
            );

            // Fence & read at epoch 3 returns remaining segment 1 and fences zombie epoch 2!
            let recovered = read(&store, cell, 3).await;
            assert_eq!(recovered, vec![r2]);
            assert_eq!(
                store.append(&session, &sample_record(3, 1)).await.unwrap_err(),
                PeerWalError::Fenced { writer_epoch: 2, promised_epoch: 3 }
            );

            // Drop releases all disk charges, but those of what a taker still reads.
            let held = host_disk.wal.get();
            let mut reading = store.fence_and_read(cell, 3, inc1).await.unwrap();
            store.drop_replica(cell, inc1, 2).await.unwrap();
            assert_eq!(host_disk.wal.get(), held);
            assert_eq!(reading.next().await.unwrap().unwrap(), sample_record(2, 1));
            drop(reading);
            assert_eq!(host_disk.wal.get(), 0);
            assert_eq!(store.active_count(), 0);

            // Process restart wipes peer-wal and uses a new boot ID.
            drop(store);
            let store2 = PeerWalStore::open(0x1005, vec![disk], MAX_RECOVERY_BYTES).await.unwrap();
            assert_ne!(store2.incarnation(), inc1);
            assert!(!store2.check_incarnation(inc1));
        });
    }

    /// A replica takes its disk's spare bytes down to the headroom, and not one more, and begins only
    /// where it may take some past the point a pressure ends at.
    #[tokio::test]
    async fn a_replica_leaves_its_disks_headroom() {
        const HEADROOM: u64 = 64 << 10;
        const BEGINS: u64 = HEADROOM + HEADROOM / 4;
        let tmp = tempfile::tempdir().unwrap();
        let host_disk = HostDisk::in_memory(Default::default);
        let disk = PeerWalDisk { root: tmp.path().to_path_buf(), host_disk: host_disk.clone() };
        let store = PeerWalStore::open(0x2001, vec![disk], MAX_RECOVERY_BYTES).await.unwrap();
        let cell = CellId { tenant: 1, id: 42 };
        let [first, second] = [sample_record(1, 0), sample_record(2, 1)];
        let bytes = first.frame_bytes().unwrap();

        for allowance in [0, 1, HEADROOM, BEGINS] {
            host_disk.govern(allowance, HEADROOM, false);
            let refused = store.open_replica(cell, 2, 0).await.map(drop);
            assert_eq!(refused, Err(PeerWalError::ResourceExhausted), "with {allowance} spare");
        }
        host_disk.govern(BEGINS + 1, HEADROOM, false);
        let session = store.open_replica(cell, 2, 0).await.unwrap();

        for allowance in [0, HEADROOM, HEADROOM + bytes - 1] {
            host_disk.govern(allowance, HEADROOM, false);
            let refused = store.append(&session, &first).await;
            assert_eq!(refused, Err(PeerWalError::ResourceExhausted), "with {allowance} spare");
        }
        host_disk.govern(HEADROOM + bytes, HEADROOM, false);
        store.append(&session, &first).await.unwrap();
        assert_eq!(host_disk.spare(), HEADROOM);
        let refused = store.append(&session, &second).await;
        assert_eq!(refused, Err(PeerWalError::ResourceExhausted));
        store.trim(&session, 0).await;
        store.append(&session, &second).await.unwrap();
    }

    /// Backups that outrun the part cache's eviction are refused before a cell's write is.
    #[test]
    fn backups_never_have_a_cells_write_refused_for_the_part_cache() {
        let disk = HostDisk::in_memory(Default::default);
        let cell = crate::footprint::Footprint::new(None, Some(Arc::clone(&disk)));
        let headroom = 32 * cell.admitted(DIRECT_BLOCK, DIRECT_BLOCK);
        disk.govern(4 * headroom, headroom, false);
        // All the cells leave, as a warm cache takes, and never evicted.
        disk.cache.set(disk.spare());
        while disk.admit_backup(DIRECT_BLOCK) {}
        assert!(disk.wal.get() > 0);
        cell.admit(DIRECT_BLOCK, DIRECT_BLOCK).expect("room for its own cell");
    }

    /// Of a cell's write and a backup's record weighed at once, with room for either alone, one sees
    /// the other.
    #[test]
    fn a_write_and_a_backup_never_take_the_same_room() {
        const ROUNDS: u64 = 100_000;
        let disk = HostDisk::in_memory(Default::default);
        let cell = crate::footprint::Footprint::new(None, Some(Arc::clone(&disk)));
        let (write, record) = (cell.admitted(DIRECT_BLOCK, DIRECT_BLOCK), DIRECT_BLOCK);
        disk.govern(write + record - 1, 0, false);
        let (begun, ended) = (AtomicU64::new(0), AtomicU64::new(0));
        let reaches = |count: &AtomicU64, round| {
            let mut spins = 0_u32;
            while count.load(Ordering::Acquire) < round {
                spins += 1;
                if spins.is_multiple_of(1 << 12) {
                    std::thread::yield_now();
                }
                std::hint::spin_loop();
            }
        };
        let kept = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for round in 1..=ROUNDS {
                    reaches(&begun, round);
                    kept.store(disk.admit_backup(record), Ordering::Relaxed);
                    ended.store(round, Ordering::Release);
                }
            });
            let mut both = 0;
            for round in 1..=ROUNDS {
                begun.store(round, Ordering::Release);
                let wrote = cell.admit(DIRECT_BLOCK, DIRECT_BLOCK);
                reaches(&ended, round);
                let kept = kept.load(Ordering::Relaxed);
                both += u64::from(kept && wrote.is_ok());
                if kept {
                    disk.wal.sub(record);
                }
            }
            assert_eq!(both, 0, "of {ROUNDS} rounds, the disk's room was given twice");
        });
    }

    /// A writer knows its own limit alone. One whose peer's operator set a lower has records refused
    /// that it may send, as while the limit is rolled out, and only its own limit holds it to blame.
    #[tokio::test]
    async fn a_peer_with_a_lower_limit_refuses_and_blames_no_writer() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let host_disk = {
            let root = root.clone();
            host_fs::blocking_async(move || HostDisk::of(&root)).await.unwrap()
        };
        let frame = sample_record(1, 0).frame_bytes().unwrap();
        let cell = CellId { tenant: 1, id: 43 };
        let ratchet = Arc::new(formats::Ratchet::at(STREAMED_TAKES));
        for (limit, blamed) in [
            (RecoveryLimit::Capped { ratchet, cap: frame }, false),
            (RecoveryLimit::Fixed(frame), true),
        ] {
            let disks = vec![PeerWalDisk { root: root.clone(), host_disk: host_disk.clone() }];
            let store = PeerWalStore::open(0x3001, disks, limit).await.unwrap();
            let session = store.open_replica(cell, 2, 0).await.unwrap();
            store.append(&session, &sample_record(1, 0)).await.unwrap();
            assert!(bucket_cell::buggify::violations().is_empty());
            let refused = store.append(&session, &sample_record(2, 0)).await.unwrap_err();
            assert!(matches!(refused, PeerWalError::BacklogFull { .. }), "{refused}");
            assert_eq!(!bucket_cell::buggify::violations().is_empty(), blamed);
            assert_eq!(read(&store, cell, 3).await, [sample_record(1, 0)]);
        }
    }

    /// A disk fails a replica's writes and removals: what is on it counts, and nothing else does.
    #[tokio::test]
    async fn a_failing_disk_counts_what_a_replica_leaves_on_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let host_disk = {
            let root = root.clone();
            host_fs::blocking_async(move || HostDisk::of(&root)).await.unwrap()
        };
        let disks = vec![PeerWalDisk { root: root.clone(), host_disk: host_disk.clone() }];
        let store = PeerWalStore::open(0x3001, disks, MAX_RECOVERY_BYTES).await.unwrap();
        let cell = CellId { tenant: 1, id: 42 };
        let session = store.open_replica(cell, 2, 0).await.unwrap();
        let dir = replica_dir(&root, cell, 2);
        let on_disk = async || {
            let (mut files, mut bytes) = (host_fs::aio::read_dir(&dir).await.unwrap(), 0);
            while let Some(file) = files.next_entry().await.unwrap() {
                bytes += file.metadata().await.unwrap().len();
            }
            bytes
        };
        let large = |commit, segment| ReplicaRecord {
            framed_record: vec![0x22; 4 * DIRECT_BLOCK as usize],
            ..sample_record(commit, segment)
        };
        store.append(&session, &large(1, 0)).await.unwrap();
        let held = host_disk.wal.get();

        fail::cfg("peer_wal::append", "return").unwrap();
        for segment in [0, 1] {
            store.append(&session, &large(2, segment)).await.unwrap_err();
            assert_eq!((host_disk.wal.get(), on_disk().await), (held, held), "segment {segment}");
        }
        fail::remove("peer_wal::append");
        store.append(&session, &large(2, 0)).await.unwrap();
        store.append(&session, &large(3, 1)).await.unwrap();
        assert_eq!((host_disk.wal.get(), on_disk().await), (3 * held, 3 * held));

        fail::cfg("peer_wal::remove", "return").unwrap();
        store.trim(&session, 0).await;
        assert_eq!((host_disk.wal.get(), on_disk().await), (3 * held, 3 * held));
        fail::remove("peer_wal::remove");
        assert_eq!(read(&store, cell, 3).await, [large(3, 1)]);
    }

    #[test]
    fn concurrent_append_and_fence_is_linearizable() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().to_path_buf();
            let host_disk = host_fs::blocking_async(move || HostDisk::of(&path)).await.unwrap();
            let disk = PeerWalDisk { root: tmp.path().to_path_buf(), host_disk };
            let store = PeerWalStore::open(0x2001, vec![disk], MAX_RECOVERY_BYTES).await.unwrap();

            for trial in 0..16u64 {
                let cell = CellId { tenant: 2, id: 100 + trial };
                let session = store.open_replica(cell, 1, 0).await.unwrap();
                // Pre-create segment 0 on even trials to test existing-segment race; leave empty on
                // odd trials to test new-segment race (review #1540 #6485).
                if trial % 2 == 0 {
                    store.append(&session, &sample_record(1, 0)).await.unwrap();
                }
                let r_race = sample_record(2, 0);
                let (app_res, recovered) =
                    tokio::join!(store.append(&session, &r_race), read(&store, cell, 2),);
                if app_res.is_ok() {
                    assert!(
                        recovered.iter().any(|r| r.commit_seq == 2),
                        "trial {trial}: append returned Ok(()) yet fence_and_read missed commit 2"
                    );
                } else {
                    assert!(matches!(app_res, Err(PeerWalError::Fenced { .. })));
                }
            }
        });
    }

    #[test]
    fn a_fenced_replica_is_an_orphan_whose_cell_is_not_to_be_taken() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().to_path_buf();
            let host_disk = host_fs::blocking_async(move || HostDisk::of(&path)).await.unwrap();
            let disk = PeerWalDisk { root: tmp.path().to_path_buf(), host_disk };
            let store = PeerWalStore::open(0x2001, vec![disk], MAX_RECOVERY_BYTES).await.unwrap();
            let cell = CellId { tenant: 3, id: 77 };

            let session = store.open_replica(cell, 1, 0).await.unwrap();
            store.append(&session, &sample_record(1, 0)).await.unwrap();
            store.mark_stream_disconnected(&session);

            assert!(store.is_disconnected(cell, 1));
            let orphans = store.orphaned_since(Duration::ZERO);
            assert_eq!(orphans.iter().map(ReplicaSession::writer).collect::<Vec<_>>(), [(cell, 1)]);

            // Once a replacement writer fences at epoch 2, the orphan drainer must not take the
            // cell from it (review #1550 #6508), but still sees to the replica, which that writer
            // may never drop (board 20059).
            read(&store, cell, 2).await;
            assert!(!store.is_disconnected(cell, 1));
            let orphans = store.orphaned_since(Duration::ZERO);
            assert_eq!(orphans.iter().map(ReplicaSession::writer).collect::<Vec<_>>(), [(cell, 1)]);
        });
    }

    /// A writer that gave a stream up opens another in its epoch while the first one's end is
    /// still on its way, dropped by its writer or not: nothing it says reaches what the second
    /// holds, answered commits the bucket may lack.
    #[tokio::test]
    async fn an_earlier_stream_has_no_say_in_what_a_later_one_holds() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let path = root.clone();
        let host_disk = host_fs::blocking_async(move || HostDisk::of(&path)).await.unwrap();
        let disks = vec![PeerWalDisk { root, host_disk }];
        let store = PeerWalStore::open(0x3001, disks, MAX_RECOVERY_BYTES).await.unwrap();
        let inc = store.incarnation();
        for dropped in [false, true] {
            let cell = CellId { tenant: 4, id: u64::from(dropped) };
            let earlier = store.open_replica(cell, 1, 0).await.unwrap();
            store.append(&earlier, &sample_record(1, 0)).await.unwrap();
            store.mark_stream_disconnected(&earlier);
            let orphans = store.orphaned_since(Duration::ZERO);
            let orphan = orphans.iter().find(|orphan| orphan.writer() == (cell, 1)).unwrap();
            if dropped {
                store.drop_replica(cell, inc, 1).await.unwrap();
            }
            let later = store.open_replica(cell, 1, 1).await.unwrap();
            store.append(&later, &sample_record(2, 1)).await.unwrap();

            store.trim(&earlier, 1).await;
            store.mark_stream_disconnected(&earlier);
            store.drop_session(&earlier).await;
            store.drop_session(orphan).await;
            let appended = store.append(&earlier, &sample_record(3, 1)).await;
            assert_eq!(appended, Err(PeerWalError::NotOpen { cell, writer_epoch: 1 }));
            assert!(!store.is_disconnected(cell, 1), "a live writer is taken for lost");
            let held = read(&store, cell, 2).await;
            let kept = if dropped { None } else { Some(sample_record(1, 0)) };
            let expected: Vec<_> = kept.into_iter().chain([sample_record(2, 1)]).collect();
            assert_eq!(held, expected, "dropped: {dropped}");
        }
    }

    #[tokio::test]
    async fn pick_disk_and_append_honor_disk_health_and_placement() {
        use bucket_cell::host_disk::{DiskHealthState, DiskPlacement, Sample};

        let tmp0 = tempfile::tempdir().unwrap();
        let tmp1 = tempfile::tempdir().unwrap();
        // Use distinct in-memory HostDisks so disk0 and disk1 have independent health/placement
        // even when both tempdirs share the same host filesystem.
        let hd0 = HostDisk::in_memory(|| Sample { size: 4 << 30, free: 4 << 30, used: 0 });
        let hd1 = HostDisk::in_memory(|| Sample { size: 4 << 30, free: 4 << 30, used: 0 });
        // Give disk0 more room so healthy placement would prefer disk0 over disk1.
        hd0.set_cap(Some(2 << 30));
        hd1.set_cap(Some(1 << 30));
        let store = PeerWalStore::open(
            0x5001,
            vec![
                PeerWalDisk { root: tmp0.path().to_path_buf(), host_disk: Arc::clone(&hd0) },
                PeerWalDisk { root: tmp1.path().to_path_buf(), host_disk: Arc::clone(&hd1) },
            ],
            MAX_RECOVERY_BYTES,
        )
        .await
        .unwrap();

        let has_replicas = |root: &Path| {
            std::fs::read_dir(root.join(PEER_WAL_SUBDIR))
                .ok()
                .and_then(|mut entries| entries.next())
                .is_some()
        };

        // 1. Offline disk0: new replica must land on healthy disk1.
        while hd0.record_sample_error() != DiskHealthState::Offline {}
        let c1 = CellId { tenant: 9, id: 1 };
        let s1 = store.open_replica(c1, 1, 0).await.unwrap();
        store.append(&s1, &sample_record(1, 0)).await.unwrap();
        assert!(!has_replicas(tmp0.path()));
        assert!(has_replicas(tmp1.path()));

        // 2. Draining disk0: still skipped for new replicas.
        hd0.record_sample_ok();
        hd0.set_placement(DiskPlacement::Drain);
        let c2 = CellId { tenant: 9, id: 2 };
        let s2 = store.open_replica(c2, 1, 0).await.unwrap();
        store.append(&s2, &sample_record(1, 0)).await.unwrap();
        assert!(!has_replicas(tmp0.path()));

        // 3. ReadOnly disk0: skipped for new replicas; both ReadOnly refuses open_replica.
        hd0.set_placement(DiskPlacement::ReadOnly);
        hd1.set_placement(DiskPlacement::ReadOnly);
        let c3 = CellId { tenant: 9, id: 3 };
        assert_eq!(
            store.open_replica(c3, 1, 0).await.unwrap_err(),
            PeerWalError::ResourceExhausted
        );

        // 4. Existing replica on a disk turned ReadOnly refuses further appends.
        assert_eq!(
            store.append(&s1, &sample_record(2, 0)).await,
            Err(PeerWalError::ResourceExhausted)
        );

        // 5. Existing replica on a draining disk continues accepting appends while healthy,
        //    and refuses appends once the disk goes Offline.
        hd1.set_placement(DiskPlacement::Drain);
        store.append(&s1, &sample_record(2, 0)).await.unwrap();
        while hd1.record_sample_error() != DiskHealthState::Offline {}
        assert_eq!(
            store.append(&s1, &sample_record(3, 0)).await,
            Err(PeerWalError::ResourceExhausted)
        );
    }
}
