// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host-wide single flight and bucket retention for named versions.
//!
//! Each live [`VersionReader`] holds an expiring storage-v8 [`ReaderPin`] managed by
//! [`PinKeeper`] (matching [`cladefs_core::read_only::ReadOnlyCell`]). An upgraded weak pointer
//! shares that reader across concurrent callers after re-authorizing against the trusted head;
//! once the last `Arc<VersionReader>` drops, [`PinKeeper`] releases the pin with a bounded
//! best-effort `DELETE`, and the collector reaps any pin orphaned by a crash or outage after
//! `PIN_STALE` (10 min).

use crate::Daemon;
use crate::cells::{CellError, error_of};
use crate::storage::{daemon_bucket_on, part_cache};
use bucket_cell::cell::Kind;
use bucket_cell::layout::{self, Head, Origin};
use bucket_cell::object_bucket::ObjectBucket;
use bucket_cell::reader_pin::{PinKeeper, PinLease, ReaderPin};
use cladefs_core::read_only::VersionReader;
use cladefs_core::{CellId, Errno};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedSemaphorePermit, Semaphore};

type Key = (CellId, u64);
type Slot = Arc<AsyncMutex<Weak<VersionReader>>>;

/// Maximum open/retry attempts when a [`ReaderPin`] lease expires mid-open or a shared cached
/// [`VersionReader`] halts before a one-shot operation runs (matching `ReadOnlyCell::open`,
/// board 19209).
pub(super) const MAX_OPEN_RETRIES: usize = 8;

/// Maximum simulated hold injected under BUGGIFY to widen the pin -> post-pin trusted-head check
/// window.
const BUGGIFY_HOLD: Duration = Duration::from_secs(2);

/// Maximum open read-only disk block readers cached for `Cladefsd.ReadVersion` so repeated chunk
/// reads reuse a single [`VersionReader`] (`ReaderPin` + radix cache) without R2 pin/checkpoint
/// recovery per RPC.
const MAX_CACHED_BLOCK_READERS: usize = 16;

/// Default idle eviction TTL for cached read-only block readers.
const BLOCK_READER_IDLE_TTL: Duration = Duration::from_secs(60);

/// Maximum time a cached read-only block reader may serve warm `len > 0` reads without
/// re-verifying version liveness against the bucket's trusted head. Bounds staleness for remote
/// `DropVersions` / `DeleteCell` even under continuous reads while avoiding per-chunk bucket I/O.
const BLOCK_READER_REVERIFY_TTL: Duration = Duration::from_secs(15);

/// Maximum cached radix-tree nodes per cached read-only block reader (~512 KiB max per reader).
const MAX_READ_VERSION_CACHED_NODES: usize = 128;

/// Maximum blocks per extent when opening a read-only `BlockDevice` (matching `disk_image`).
const READ_VERSION_MAX_EXTENT_BLOCKS: u32 = 512;
#[cfg(not(madsim))]
const _: () = assert!(READ_VERSION_MAX_EXTENT_BLOCKS == crate::disk_image::MAX_EXTENT_BLOCKS);

/// Maximum combined payload bytes allocated across concurrent `Cladefsd.ReadVersion` RPCs.
const MAX_READ_VERSION_IN_FLIGHT_BYTES: usize = 16 << 20;

/// Granularity (4 KiB) of permits in `Versions::read_budget`.
const READ_BUDGET_UNIT: usize = 4096;

struct CachedBlockReader {
    reader: Arc<VersionReader>,
    blocks: Arc<block_device::BlockDevice>,
    capacity: u64,
    last_used: tokio::time::Instant,
    verified_at: tokio::time::Instant,
    seq: u64,
}

struct BlockReaderCache {
    entries: BTreeMap<Key, CachedBlockReader>,
    seq: u64,
    generation: u64,
    closed: bool,
    reaper_running: bool,
    idle_ttl: Duration,
    reverify_ttl: Duration,
    /// The cells whose head may drop versions yet, and say nothing here as it does: each read of one
    /// of theirs asks the head first ([`Versions::unsettled`]). By the last commit that may have it do
    /// so.
    unsettled: BTreeMap<CellId, u64>,
}

impl Default for BlockReaderCache {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            seq: 0,
            generation: 0,
            closed: false,
            reaper_running: false,
            idle_ttl: BLOCK_READER_IDLE_TTL,
            reverify_ttl: BLOCK_READER_REVERIFY_TTL,
            unsettled: BTreeMap::new(),
        }
    }
}

impl BlockReaderCache {
    fn purge_stale(&mut self, now: tokio::time::Instant) {
        let ttl = self.idle_ttl;
        self.entries.retain(|_, entry| {
            !entry.reader.is_halted() && now.saturating_duration_since(entry.last_used) < ttl
        });
    }

    fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }
}

/// RAII byte reservation for an in-flight `ReadVersion` payload buffer. Shared via `Arc` between
/// the RPC response body (`grpc::Watched`) and any `spawn_blocking` task so both live unpolled
/// responses and cancelled blocking reads stay accounted under the daemon's read budget.
pub(crate) struct ReadBudgetGuard {
    _permit: OwnedSemaphorePermit,
    bytes: u64,
    held: Arc<AtomicU64>,
}

impl Drop for ReadBudgetGuard {
    fn drop(&mut self) {
        self.held.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

pub(super) struct Versions {
    slots: Mutex<BTreeMap<Key, Slot>>,
    block_readers: Mutex<BlockReaderCache>,
    reaper_wake: Arc<Notify>,
    read_budget: Arc<Semaphore>,
    read_in_flight_bytes: Arc<AtomicU64>,
}

impl Default for Versions {
    fn default() -> Self {
        Self {
            slots: Mutex::new(BTreeMap::new()),
            block_readers: Mutex::new(BlockReaderCache::default()),
            reaper_wake: Arc::new(Notify::new()),
            read_budget: Arc::new(Semaphore::new(
                MAX_READ_VERSION_IN_FLIGHT_BYTES / READ_BUDGET_UNIT,
            )),
            read_in_flight_bytes: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl Versions {
    pub(super) fn bytes(&self, daemon: &Daemon) -> u64 {
        let slots = self.slots.lock().unwrap().len() as u64;
        let layers = daemon
            .bucket
            .get()
            .and_then(|bucket| bucket_cell::Bucket::decoded(&**bucket))
            .map_or(0, bucket_cell::recovery::Decoded::reader_bytes);
        layers
            .saturating_add(
                slots.saturating_mul(std::mem::size_of::<(Key, VersionReader)>() as u64),
            )
            .saturating_add(self.block_reader_bytes())
            .saturating_add(self.read_in_flight_bytes.load(Ordering::Relaxed))
    }

    /// Approximate heap bytes currently retained in cached `ReadVersion` radix trees.
    pub(super) fn block_reader_bytes(&self) -> u64 {
        let cache = self.block_readers.lock().unwrap();
        cache
            .entries
            .values()
            .fold(0u64, |acc, entry| acc.saturating_add(entry.blocks.cached_node_memory_bytes()))
    }

    /// Evicts oldest cached `ReadVersion` block readers until total version memory (including
    /// retained `Decoded::reader_bytes()` extent maps and radix nodes) is at or below
    /// `target_bytes`, or until no cached block readers remain.
    pub(super) fn evict_block_readers_to(&self, daemon: &Daemon, target_bytes: u64) {
        loop {
            if self.bytes(daemon) <= target_bytes {
                return;
            }
            let evicted = {
                let mut cache = self.block_readers.lock().unwrap();
                let Some(oldest_key) =
                    cache.entries.iter().min_by_key(|(_, entry)| entry.seq).map(|(&k, _)| k)
                else {
                    return;
                };
                let entry = cache.entries.remove(&oldest_key);
                cache.bump_generation();
                if cache.entries.is_empty() {
                    self.reaper_wake.notify_one();
                }
                entry
            };
            // Drop outside `block_readers` so `VersionReader` / `PinKeeper` cleanup and
            // `Decoded::reader_bytes()` update before the next check.
            drop(evicted);
        }
    }

    pub(super) fn stats(&self) -> String {
        format!(
            "version_readers={} block_version_readers={}",
            self.slots.lock().unwrap().len(),
            self.block_readers.lock().unwrap().entries.len(),
        )
    }

    /// Evicts a single `(cell, version)` entry from the `ReadVersion` block reader cache and
    /// fences any concurrent in-flight open from repopulating it.
    pub(super) fn invalidate_block_reader(&self, key: Key) {
        let mut cache = self.block_readers.lock().unwrap();
        cache.entries.remove(&key);
        cache.bump_generation();
        if cache.entries.is_empty() {
            self.reaper_wake.notify_one();
        }
    }

    /// Evicts all cached `ReadVersion` block readers for `cell` and fences in-flight opens.
    pub(super) fn invalidate_cell_block_readers(&self, cell: CellId) {
        let mut cache = self.block_readers.lock().unwrap();
        cache.entries.retain(|&(c, _), _| c != cell);
        cache.bump_generation();
        if cache.entries.is_empty() {
            self.reaper_wake.notify_one();
        }
    }

    /// A version of `cell` that drops older ones (`MakeVersion(keep_last)`) is made by its commit
    /// `epoch`, and may be uploaded long after its call failed, which drops them then: until it, or one
    /// after it, is known to be, no cached reader of the cell's is taken for good unasked.
    pub(super) fn unsettled(&self, cell: CellId, epoch: u64) {
        {
            let mut cache = self.block_readers.lock().unwrap();
            let last = cache.unsettled.entry(cell).or_default();
            *last = (*last).max(epoch);
        }
        self.invalidate_cell_block_readers(cell);
    }

    /// A version of `cell` that drops older ones is uploaded, made by its commit `epoch`, and all made
    /// before it with it: not one after it that failed first.
    pub(super) fn settled(&self, cell: CellId, epoch: u64) {
        {
            let mut cache = self.block_readers.lock().unwrap();
            if cache.unsettled.get(&cell).is_some_and(|last| *last <= epoch) {
                cache.unsettled.remove(&cell);
            }
        }
        self.invalidate_cell_block_readers(cell);
    }

    /// Evicts all cached `ReadVersion` block readers belonging to `tenant` and fences in-flight
    /// opens.
    pub(super) fn invalidate_tenant_block_readers(&self, tenant: u64) {
        let mut cache = self.block_readers.lock().unwrap();
        cache.entries.retain(|&(c, _), _| c.tenant != tenant);
        cache.bump_generation();
        if cache.entries.is_empty() {
            self.reaper_wake.notify_one();
        }
    }

    /// Drops all cached `ReadVersion` block readers so their [`ReaderPin`]s release promptly.
    pub(super) fn clear_block_readers(&self) {
        let mut cache = self.block_readers.lock().unwrap();
        cache.entries.clear();
        cache.bump_generation();
        self.reaper_wake.notify_one();
    }

    /// Permanently closes the `ReadVersion` cache and read queue during daemon drain so no
    /// concurrent open can repopulate it and queued reads fail promptly instead of holding pins.
    pub(super) fn close_block_readers(&self) {
        {
            let mut cache = self.block_readers.lock().unwrap();
            cache.closed = true;
            cache.entries.clear();
            cache.bump_generation();
        }
        self.read_budget.close();
        self.reaper_wake.notify_one();
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn set_block_reader_idle_ttl(&self, ttl: Duration) {
        self.block_readers.lock().unwrap().idle_ttl = ttl;
        self.reaper_wake.notify_one();
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn set_block_reader_reverify_ttl(&self, ttl: Duration) {
        self.block_readers.lock().unwrap().reverify_ttl = ttl;
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn cached_block_readers(&self) -> usize {
        self.block_readers.lock().unwrap().entries.len()
    }

    async fn acquire_read_budget(
        &self,
        daemon: &Daemon,
        len: usize,
    ) -> Result<Arc<ReadBudgetGuard>, CellError> {
        if crate::drain::draining(daemon) {
            return Err(Errno::EBUSY.into());
        }
        let units = len.div_ceil(READ_BUDGET_UNIT).max(1);
        let units_u32 = u32::try_from(units).map_err(|_| CellError::from(Errno::EINVAL))?;
        let permit = cladefs_core::caller::until_gone(
            Arc::clone(&self.read_budget).acquire_many_owned(units_u32),
        )
        .await
        .ok_or_else(|| CellError::from(Errno::ECONNABORTED))?
        .map_err(|_| CellError::from(Errno::EBUSY))?;
        let bytes = len as u64;
        self.read_in_flight_bytes.fetch_add(bytes, Ordering::Relaxed);
        Ok(Arc::new(ReadBudgetGuard {
            _permit: permit,
            bytes,
            held: Arc::clone(&self.read_in_flight_bytes),
        }))
    }

    async fn open_read_only_block(
        &self,
        daemon: &Arc<Daemon>,
        key: Key,
        reverify: bool,
    ) -> Result<(Arc<VersionReader>, Arc<block_device::BlockDevice>, u64), CellError> {
        // Fast path for warm chunk reads (`len > 0`): reuse the cached `VersionReader` (backed by
        // its live `ReaderPin`) and `BlockDevice` directly in memory while `verified_at` is within
        // `reverify_ttl`, avoiding per-chunk bucket `ListObjects` + `GetObject` round-trips and
        // `slot.lock()` serialization.
        //
        // Local `DropVersions` / `MakeVersion(keep_last)` / `DeleteCell` / `ShredCell` /
        // `ShrinkMemory` / drain evict `block_readers` immediately; KMS ring revocation and pin
        // expiry are caught in memory via `reader.is_halted()` / `reader.info()`; remote version
        // or cell removals are observed immediately on `len == 0` probes (`reverify == true`) and
        // within `reverify_ttl` even under continuous warm reads.
        let reverify =
            reverify || self.block_readers.lock().unwrap().unsettled.contains_key(&key.0);
        if !reverify {
            let now = tokio::time::Instant::now();
            let cached = {
                let cache = &mut *self.block_readers.lock().unwrap();
                cache.purge_stale(now);
                let reverify_ttl = cache.reverify_ttl;
                if let Some(entry) = cache.entries.get_mut(&key) {
                    if !entry.reader.is_halted()
                        && now.saturating_duration_since(entry.verified_at) < reverify_ttl
                        && entry.reader.info().is_ok()
                    {
                        if !cache.closed {
                            cache.seq = cache.seq.wrapping_add(1);
                            entry.last_used = now;
                            entry.seq = cache.seq;
                        }
                        Some((Arc::clone(&entry.reader), Arc::clone(&entry.blocks), entry.capacity))
                    } else if entry.reader.is_halted() || entry.reader.info().is_err() {
                        cache.entries.remove(&key);
                        None
                    } else {
                        // `reverify_ttl` elapsed: keep the entry so `open_uploaded` below can
                        // reuse its `BlockDevice` radix cache once re-verified, or evict on error.
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(hit) = cached {
                return Ok(hit);
            }
        }

        // Snapshot the invalidation generation and verification start time BEFORE any await
        // (`open_uploaded` / `recover`) so any concurrent DropVersions / MakeVersion(keep_last) /
        // DeleteCell / ShredCell / ShrinkMemory / drain fences this call from populating or
        // refreshing the cache, and `verified_at` conservatively bounds staleness.
        let cache_gen = self.block_readers.lock().unwrap().generation;
        let verified_at = tokio::time::Instant::now();

        let reader = match self.open_uploaded(daemon, key, Kind::Disk).await {
            Ok(reader) => reader,
            Err(err) => {
                self.invalidate_block_reader(key);
                return Err(err);
            }
        };

        {
            let now = tokio::time::Instant::now();
            let cache = &mut *self.block_readers.lock().unwrap();
            cache.purge_stale(now);
            let next_seq = cache.seq.wrapping_add(1);
            if let Some(entry) = cache.entries.get_mut(&key) {
                if Arc::ptr_eq(&entry.reader, &reader) {
                    if !cache.closed && cache.generation == cache_gen {
                        entry.last_used = now;
                        entry.verified_at = verified_at;
                        entry.seq = next_seq;
                        cache.seq = next_seq;
                    }
                    return Ok((
                        Arc::clone(&entry.reader),
                        Arc::clone(&entry.blocks),
                        entry.capacity,
                    ));
                }
                cache.entries.remove(&key);
            }
        }

        let (blocks, capacity) =
            open_version_blocks(Arc::clone(&reader), Arc::clone(&daemon.memory.block_buffers))
                .await?;

        let (spawn_reaper, wake_reaper) = {
            let now = tokio::time::Instant::now();
            let cache = &mut *self.block_readers.lock().unwrap();
            cache.purge_stale(now);
            if cache.closed || cache.generation != cache_gen || crate::drain::draining(daemon) {
                (false, false)
            } else {
                cache.seq = cache.seq.wrapping_add(1);
                let seq = cache.seq;
                if let Some(existing) = cache.entries.get_mut(&key) {
                    if Arc::ptr_eq(&existing.reader, &reader) {
                        existing.last_used = now;
                        existing.verified_at = verified_at;
                        existing.seq = seq;
                        return Ok((
                            Arc::clone(&existing.reader),
                            Arc::clone(&existing.blocks),
                            existing.capacity,
                        ));
                    }
                    cache.entries.remove(&key);
                }
                while cache.entries.len() >= MAX_CACHED_BLOCK_READERS {
                    let oldest =
                        cache.entries.iter().min_by_key(|(_, entry)| entry.seq).map(|(&k, _)| k);
                    let Some(oldest) = oldest else { break };
                    cache.entries.remove(&oldest);
                }
                cache.entries.insert(
                    key,
                    CachedBlockReader {
                        reader: Arc::clone(&reader),
                        blocks: Arc::clone(&blocks),
                        capacity,
                        last_used: now,
                        verified_at,
                        seq,
                    },
                );
                if !cache.reaper_running {
                    cache.reaper_running = true;
                    (true, false)
                } else {
                    (false, true)
                }
            }
        };
        if spawn_reaper {
            let d = Arc::clone(daemon);
            drop(daemon.spawn(reap_idle_block_readers(d)));
        } else if wake_reaper {
            self.reaper_wake.notify_one();
        }
        Ok((reader, blocks, capacity))
    }

    /// Reads up to `len` bytes starting at `offset` from an uploaded, immutable disk version
    /// (`Kind::Disk`, `CLADEBLK`), returning `(data, capacity, budget_guard)`. `len == 0` probes
    /// `capacity` without reading data.
    pub(super) async fn read_version_bytes(
        &self,
        daemon: &Arc<Daemon>,
        key: Key,
        offset: u64,
        len: u32,
    ) -> Result<(Vec<u8>, u64, Option<Arc<ReadBudgetGuard>>), CellError> {
        // Reserve bounded read budget BEFORE opening any version reader/pin, cancellation- and
        // drain-aware, so queued callers never retain ReaderPins or bypass the cache cap.
        let budget = if len > 0 {
            Some(self.acquire_read_budget(daemon, len as usize).await?)
        } else {
            None
        };
        for attempt in 0..MAX_OPEN_RETRIES {
            let reverify = len == 0 || attempt > 0;
            let (reader, blocks, capacity) =
                match self.open_read_only_block(daemon, key, reverify).await {
                    Ok(opened) => opened,
                    Err(err) if err.errno == Errno::ESTALE && attempt + 1 < MAX_OPEN_RETRIES => {
                        self.invalidate_block_reader(key);
                        continue;
                    }
                    Err(err) => return Err(err),
                };
            if offset > capacity {
                return Err(Errno::EINVAL.into());
            }
            if len == 0 || offset == capacity {
                return Ok((Vec::new(), capacity, None));
            }
            let remaining = capacity.saturating_sub(offset);
            let to_read = usize::try_from(u64::from(len).min(remaining))
                .map_err(|_| CellError::from(Errno::EINVAL))?;
            let task_budget = Arc::clone(budget.as_ref().expect("len > 0 reserved read budget"));
            match read_version_blocks(blocks, offset, to_read, task_budget).await {
                Ok(data) => return Ok((data, capacity, budget)),
                Err(err)
                    if attempt + 1 < MAX_OPEN_RETRIES
                        && (err.errno == Errno::ESTALE || reader.is_halted()) =>
                {
                    self.invalidate_block_reader(key);
                }
                Err(err) => return Err(err),
            }
        }
        Err(Errno::ESTALE.into())
    }

    fn slot(&self, key: Key) -> Result<Slot, CellError> {
        let mut slots = self.slots.lock().unwrap();
        if let Some(slot) = slots.get(&key) {
            if Arc::strong_count(slot) > 1024 {
                return Err(Errno::EBUSY.into());
            }
            return Ok(slot.clone());
        }
        slots.retain(|_, slot| {
            Arc::strong_count(slot) > 1
                || slot.try_lock().map_or(true, |reader| reader.strong_count() != 0)
        });
        if slots.len() >= 4096 {
            return Err(Errno::EBUSY.into());
        }
        Ok(slots.entry(key).or_default().clone())
    }

    pub(super) async fn open(
        &self,
        daemon: &Arc<Daemon>,
        key: Key,
        tenant: Option<u64>,
    ) -> Result<Arc<VersionReader>, CellError> {
        self.open_inner(daemon, key, tenant, true, None).await
    }

    /// Opens a named version after validating its cell kind against `expected_kind` before
    /// acquiring any [`ReaderPin`] (board 19244).
    pub(super) async fn open_kind(
        &self,
        daemon: &Arc<Daemon>,
        key: Key,
        tenant: Option<u64>,
        expected_kind: Kind,
    ) -> Result<Arc<VersionReader>, CellError> {
        self.open_inner(daemon, key, tenant, true, Some(expected_kind)).await
    }

    /// Runs a one-shot operation against a live [`VersionReader`], transparently reopening with a
    /// fresh [`ReaderPin`] if a shared/cached reader halts (`ESTALE`) before mutating state
    /// (board 19209). Retries only on `ESTALE` (never `EIO`) so fork operations that fail after
    /// writing to the bucket are not re-executed with side effects.
    pub(super) async fn with_live<T, F, Fut>(
        &self,
        daemon: &Arc<Daemon>,
        key: Key,
        tenant: Option<u64>,
        mut op: F,
    ) -> Result<T, CellError>
    where
        F: FnMut(Arc<VersionReader>) -> Fut,
        Fut: std::future::Future<Output = Result<T, CellError>>,
    {
        for attempt in 0..MAX_OPEN_RETRIES {
            let reader = self.open(daemon, key, tenant).await?;
            let check = Arc::clone(&reader);
            match op(reader).await {
                Ok(val) => return Ok(val),
                Err(err)
                    if err.errno == Errno::ESTALE
                        && check.halted() == Some(Errno::ESTALE)
                        && attempt + 1 < MAX_OPEN_RETRIES =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
        unreachable!()
    }

    /// VM requests name uploaded versions only and specify their expected cell kind. A miss cannot
    /// force a writer to sync, and a wrong kind is refused before acquiring any [`ReaderPin`].
    pub(super) async fn open_uploaded(
        &self,
        daemon: &Arc<Daemon>,
        key: Key,
        expected_kind: Kind,
    ) -> Result<Arc<VersionReader>, CellError> {
        self.open_inner(daemon, key, None, false, Some(expected_kind)).await
    }

    async fn open_inner(
        &self,
        daemon: &Arc<Daemon>,
        key: Key,
        tenant: Option<u64>,
        sync_local: bool,
        expected_kind: Option<Kind>,
    ) -> Result<Arc<VersionReader>, CellError> {
        let (cell, version) = key;
        let slot = self.slot(key)?;
        let mut weak = slot.lock().await;
        for attempt in 0..MAX_OPEN_RETRIES {
            // A halted reader (revoked KMS ring, expired/reaped pin, or retired) cannot be revived:
            // fall through to acquire a fresh ReaderPin and recover cleanly.
            let existing = weak.upgrade().filter(|reader| !reader.is_halted());
            let (head, origin) =
                admitted(daemon, key, tenant, attempt == 0 && sync_local && existing.is_none())
                    .await?;
            let kind = head.kind.ok_or(Errno::ENOENT)?;
            if let Some(expected) = expected_kind
                && kind != expected
            {
                return Err(Errno::EINVAL.into());
            }
            if let Some(reader) = existing {
                if reader.origin() != origin || reader.kind() != kind {
                    return Err(Errno::ESTALE.into());
                }
                match reader.info() {
                    Ok(_) => return Ok(reader),
                    // The cached reader halted while `admitted()` was in flight: acquire a fresh
                    // ReaderPin and recover below rather than surfacing a spurious `ESTALE`.
                    Err(Errno::ESTALE) => {}
                    Err(errno) => return Err(errno.into()),
                }
            }
            let bucket = daemon_bucket_on(daemon)?;
            let cache = part_cache(daemon)?;
            let runtime = cladefs_core::bucket::runtime_on(&daemon.host).map_err(|failure| {
                error_of(
                    format_args!("opening bucket runtime for version {version:x} of {cell}"),
                    cladefs_core::Error::from(failure),
                )
            })?;
            let acquired_at = PinLease::now();
            let pin =
                ReaderPin::acquire(&*bucket, origin.parent, origin.at).await.map_err(|err| {
                    error_of(
                        format_args!("acquiring reader pin for version {version:x} of {cell}"),
                        cladefs_core::Error::new(err),
                    )
                })?;
            let pin_guard = PinGuard::new(runtime.handle.clone(), bucket.clone(), pin);
            // BUGGIFY: widen the pin -> post-pin trusted-head check window so concurrent version
            // drops and collector passes exercise post-pin verification and cleanup.
            bucket_cell::buggify::maybe_yield("versions::after_pin").await;
            if bucket_cell::buggify!(0.1) {
                bucket_cell::buggify::hold(BUGGIFY_HOLD).await;
            }
            // Survey reads the trusted head before listing `refs/`. If this check still sees the
            // name, every survey missing it must see our pin.
            let (checked, current) = match admitted(daemon, key, tenant, false).await {
                Ok(admitted) => admitted,
                Err(err) => {
                    pin_guard.release().await;
                    return Err(err);
                }
            };
            let lease = PinLease::new(acquired_at);
            if origin != current
                || checked.kind != Some(kind)
                || lease.is_expired_at(PinLease::now())
            {
                pin_guard.release().await;
                continue;
            }
            let pin = pin_guard.take();
            let keeper = Arc::new(PinKeeper::start(&runtime.handle, bucket.clone(), pin, lease));
            let status = Arc::clone(keeper.status());
            let hold = local_cell::upload::VersionHold::pin(Arc::clone(&keeper));
            let reader = match VersionReader::recover(
                daemon.host.clone(),
                bucket,
                cell,
                version,
                checked,
                cache,
                hold,
            )
            .await
            {
                Ok(reader) => reader,
                Err(err) => {
                    let pin_lost = !status.is_live();
                    PinKeeper::release_arc(keeper).await;
                    // If our ReaderPin expired/halted during recovery (e.g. a host pause past
                    // `PIN_LIVE`), re-verify `admitted()` on the next attempt: a deleted/dropped
                    // version surfaces `ENOENT`/`EACCES`, while a live version acquires a fresh
                    // pin and succeeds (board 19209).
                    if err.errno() != Some(Errno::EACCES)
                        && (err.errno() == Some(Errno::ESTALE) || pin_lost)
                        && attempt + 1 < MAX_OPEN_RETRIES
                    {
                        continue;
                    }
                    return Err(error_of(
                        format_args!("reading version {version:x} of {cell}"),
                        err,
                    ));
                }
            };
            drop(keeper);
            if let Some(arena) = reader.arena() {
                crate::memory::register_version(daemon, cell.tenant, arena);
            }
            let reader = Arc::new(reader);
            *weak = Arc::downgrade(&reader);
            return Ok(reader);
        }
        Err(Errno::ESTALE.into())
    }
}

/// Releases an unverified [`ReaderPin`] asynchronously if an open future is dropped mid-check.
struct PinGuard {
    runtime: tokio::runtime::Handle,
    bucket: Arc<ObjectBucket>,
    pin: Option<ReaderPin>,
    incarnation: node_local::Incarnation,
}

impl PinGuard {
    fn new(runtime: tokio::runtime::Handle, bucket: Arc<ObjectBucket>, pin: ReaderPin) -> Self {
        Self { runtime, bucket, pin: Some(pin), incarnation: node_local::Incarnation::now() }
    }

    fn take(mut self) -> ReaderPin {
        self.pin.take().expect("pin guard taken once")
    }

    async fn release(mut self) {
        if let Some(pin) = self.pin.take() {
            pin.release_best_effort(&*self.bucket).await;
        }
    }
}

impl Drop for PinGuard {
    fn drop(&mut self) {
        if cfg!(madsim) && self.incarnation.is_gone() {
            return;
        }
        if let Some(pin) = self.pin.take() {
            let bucket = self.bucket.clone();
            drop(self.runtime.spawn(async move {
                pin.release_best_effort(&*bucket).await;
            }));
        }
    }
}

async fn admitted(
    daemon: &Arc<Daemon>,
    (cell, version): Key,
    tenant: Option<u64>,
    sync_local: bool,
) -> Result<(Head, Origin), CellError> {
    let foreign = tenant.is_some_and(|t| t != cell.tenant);
    let absent = if foreign { Errno::EACCES } else { Errno::ENOENT };
    // Short-circuit on permanent cell shredding (`is_shredded_on`), and on soft revocation of a
    // foreign requester tenant (`t != cell.tenant`) because `VersionReader::recover` only unwraps
    // `cell.tenant`'s KEKs and never consults the foreign requester's KMS state. Soft revocations
    // of `cell.tenant` itself (`ForgetTenantKeys`) must reach `VersionReader::recover` -> KMS
    // unwrap so the KMS can answer for `cell.tenant` again (cladefsd.proto `ForgetTenantKeys`);
    // any cached reader for `cell.tenant` was already halted when `ForgetTenantKeys` revoked its
    // ring.
    if cladefs_core::bucket::is_shredded_on(&daemon.host, cell)
        || tenant.is_some_and(|t| {
            t != cell.tenant
                && cladefs_core::bucket::is_forgotten_on(&daemon.host, CellId { tenant: t, id: 0 })
        })
    {
        return Err(Errno::EACCES.into());
    }
    let mut head = crate::cells::read_head(&crate::cells::read_trusted(daemon, cell).await?)?;
    if sync_local && !foreign && head.as_ref().and_then(|h| h.version(version)).is_none() {
        crate::cells::upload_pending(daemon, cell, version).await?;
        head = crate::cells::read_head(&crate::cells::read_trusted(daemon, cell).await?)?;
    }
    let head = head.filter(|h| !h.deleted()).ok_or(absent)?;
    if head.shredded {
        return Err(Errno::EACCES.into());
    }
    let named = head.version(version).ok_or(absent)?;
    if layout::crosses(cell, tenant.unwrap_or(cell.tenant)) && !named.shared {
        return Err(Errno::EACCES.into());
    }
    let origin = Origin { parent: cell, at: named.at, epoch: named.epoch };
    Ok((head, origin))
}

async fn reap_idle_block_readers(daemon: Arc<Daemon>) {
    let wake = Arc::clone(&daemon.versions.reaper_wake);
    loop {
        let notified = wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let next_deadline = {
            let now = tokio::time::Instant::now();
            let mut cache = daemon.versions.block_readers.lock().unwrap();
            if cache.closed || crate::drain::draining(&daemon) {
                cache.entries.clear();
                cache.reaper_running = false;
                return;
            }
            cache.purge_stale(now);
            let ttl = cache.idle_ttl;
            let earliest = cache.entries.values().map(|e| e.last_used + ttl).min();
            match earliest {
                Some(deadline) => deadline,
                None => {
                    cache.reaper_running = false;
                    return;
                }
            }
        };
        tokio::select! {
            biased;
            _ = &mut notified => {}
            _ = tokio::time::sleep_until(next_deadline) => {}
        }
    }
}

#[cfg(not(madsim))]
async fn open_version_blocks(
    reader: Arc<VersionReader>,
    memory: Arc<block_device::MemoryTracker>,
) -> Result<(Arc<block_device::BlockDevice>, u64), CellError> {
    // outside the simulation: `#[cfg(not(madsim))]` runs blocking `BlockDevice` I/O on Tokio's blocking pool.
    tokio::task::spawn_blocking(move || {
        let (blocks, size) =
            crate::disk_image::open_version(reader, Some(MAX_READ_VERSION_CACHED_NODES))?;
        blocks.attach_memory_tracker(memory);
        Ok::<_, anyhow::Error>((blocks, size))
    })
    .await
    .map_err(|_| CellError::from(Errno::EIO))?
    .map_err(|err| CellError::from(crate::refused::commit_errno(&err)))
}

#[cfg(madsim)]
async fn open_version_blocks(
    reader: Arc<VersionReader>,
    memory: Arc<block_device::MemoryTracker>,
) -> Result<(Arc<block_device::BlockDevice>, u64), CellError> {
    if reader.kind() != Kind::Disk
        || !reader.root().map_err(CellError::from)?.starts_with(b"CLADEBLK")
    {
        return Err(Errno::EINVAL.into());
    }
    let device = cladefs_fs::VersionDevice::new(reader, true)
        .map_err(|err| CellError::from(crate::refused::commit_errno(&err)))?;
    let blocks = block_device::BlockDevice::open_read_only_async(
        extent_device::DeviceHolder::new(device),
        block_device::Options { max_extent_blocks: READ_VERSION_MAX_EXTENT_BLOCKS },
    )
    .await
    .map_err(|err| CellError::from(crate::refused::commit_errno(&err)))?;
    blocks.set_max_cached_nodes(MAX_READ_VERSION_CACHED_NODES);
    blocks.attach_memory_tracker(memory);
    let size = blocks.size().map_err(|err| CellError::from(crate::refused::commit_errno(&err)))?;
    if size == 0 {
        return Err(Errno::EINVAL.into());
    }
    Ok((blocks, size))
}

#[cfg(not(madsim))]
async fn read_version_blocks(
    blocks: Arc<block_device::BlockDevice>,
    offset: u64,
    len: usize,
    budget: Arc<ReadBudgetGuard>,
) -> Result<Vec<u8>, CellError> {
    // outside the simulation: `#[cfg(not(madsim))]` runs blocking `BlockDevice` I/O on Tokio's blocking pool.
    tokio::task::spawn_blocking(move || {
        let _budget = budget;
        let mut buf = vec![0u8; len];
        let n = blocks.read(offset, &mut buf)?;
        buf.truncate(n);
        Ok::<_, anyhow::Error>(buf)
    })
    .await
    .map_err(|_| CellError::from(Errno::EIO))?
    .map_err(|err| CellError::from(crate::refused::commit_errno(&err)))
}

#[cfg(madsim)]
async fn read_version_blocks(
    blocks: Arc<block_device::BlockDevice>,
    offset: u64,
    len: usize,
    budget: Arc<ReadBudgetGuard>,
) -> Result<Vec<u8>, CellError> {
    let _budget = budget;
    let mut buf = vec![0u8; len];
    let n = blocks
        .read_async(offset, &mut buf)
        .await
        .map_err(|err| CellError::from(crate::refused::commit_errno(&err)))?;
    buf.truncate(n);
    Ok(buf)
}
