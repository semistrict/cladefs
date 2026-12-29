// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `extent_device::Device` implementation backed directly by a `bucket_cell::Bucket`, pure-Rust
//! encryption (`extent_frame` v3), immutable `PartCache` (RAM + OPFS), and `head::swap` fencing
//! (board 15939).

use crate::cache::PartCache;
use anyhow::{Context as _, Error as AnyError, anyhow, bail};
use base32_id::Short;
use bucket_cell::bucket::{self, Bucket, ByteRange, Created};
use bucket_cell::checkpoint;
use bucket_cell::evidence::{self, Of, Prediction, UNIT, Unit};
use bucket_cell::head::Held;
use bucket_cell::keys::Ring;
use bucket_cell::layout::{
    self, CellId, Chain, Contents, Footer, Head, KeyArg as _, NewVersion, Origin, PART,
};
use bucket_cell::object::{self, Tail};
use bucket_cell::reader_pin::{PIN_LIVE_MS, PIN_REFRESH, ReaderPin};
use bucket_cell::recovery::State;
use bucket_cell::{EPOCH_SHIFT, Error};
use bytes::Bytes;
use extent_device::buffer::{BufferFuture, BufferRef, MutableBufferRef, TransferBudget};
use extent_device::{Device, DeviceFuture, ExtentId, WriteFlags, WriteOptions};
use extent_frame::Parts;
use extent_frame::segment::{TAG_SHIFT, epoch_of};
use futures::StreamExt as _;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Default block size of `cladefs` disk and memory cells (4 KiB).
pub const BLOCK_SIZE: u32 = 4096;

/// Extents at or above 4 MiB are stored as own-extent objects (`extents/<epoch>.<seg>.<seq>`),
/// matching `local_cell`'s `large_extent` threshold.
pub const OWN_EXTENT_THRESHOLD: usize = 4 << 20;

/// Default transfer buffer budget for `extent_device::Device::allocate_buffer` (32 MiB).
const TRANSFER_BUDGET_BYTES: usize = 32 << 20;

/// Default virtual block count advertised to `BlockDevice` (16 TiB logical ceiling).
const DEFAULT_BLOCK_COUNT: u64 = (16u64 << 40) / BLOCK_SIZE as u64;

/// Default boot-evidence recording window in milliseconds (10 seconds, matching `cladefsd`).
pub const EVIDENCE_WINDOW_MS: u64 = 10_000;

/// A single byte-range request suitable for the gateway's `POST /v1/batch` endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchRangeRequest {
    pub key: String,
    pub offset: u64,
    pub length: u64,
}

/// One part to prefetch in boot order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrefetchItem {
    pub key: String,
    pub part_index: u64,
    pub offset: u64,
    pub length: u64,
    pub first_ms: u32,
}

/// Resolved boot-order prefetch plan derived from `cladefs` read evidence.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrefetchPlan {
    pub recordings: usize,
    pub predicted_units: usize,
    pub already_cached: usize,
    pub items: Vec<PrefetchItem>,
}

/// Result of executing a boot-order prefetch pass.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrefetchStats {
    pub recordings: usize,
    pub predicted_units: usize,
    pub already_cached: usize,
    pub fetched_parts: usize,
    pub fetched_bytes: u64,
}

/// Version metadata returned by [`BucketExtentDevice::make_version`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MadeVersion {
    pub id: String,
    pub raw_id: String,
    pub at: u64,
    pub epoch: u64,
}

impl MadeVersion {
    /// Exact 64-bit version ID parsed from [`Self::id`].
    pub fn raw_id_u64(&self) -> u64 {
        // Decimal `raw_id` is canonical; fall back to base32 `id` if deserialized without `raw_id`.
        self.raw_id.parse::<u64>().unwrap_or_else(|_| base32_id::parse(&self.id).unwrap_or(0))
    }
}

struct PreparedSeal {
    batch_extents: Vec<(ExtentId, Vec<u8>)>,
    batch_free_count: usize,
    data_len: u64,
    own_uploads: Vec<(String, Bytes)>,
    seg_key: String,
    seg_bytes: Bytes,
    footer: Footer,
    next_chain: Chain,
    commit_epoch: u64,
    version_cut: Option<NewVersion>,
}

struct WriterState {
    held: Held,
    chain: Chain,
    next_commit_epoch: u64,
    next_state_n: u64,
    /// Exact framed bytes of an in-flight seal kept across pre-CAS upload retries so retries
    /// upload byte-identical ciphertext and match `Created::Exists` cleanly (review 522 #3349).
    in_flight_seal: Option<PreparedSeal>,
}

struct EvidenceRecorder {
    origin: Origin,
    tenant: u64,
    started_ms: u64,
    window_ms: u64,
    /// Map `(extent, mib) -> earliest_elapsed_ms` for reads touching the origin version.
    units: HashMap<(ExtentId, u64), u32>,
    /// Extents that existed in the origin version when opened (so local writes aren't recorded).
    origin_extents: BTreeSet<ExtentId>,
}

struct MutableState {
    state: State,
    open_extents: BTreeMap<ExtentId, Vec<u8>>,
    /// Extents sealed by `WriteFlags::PRE_BARRIER` or an in-flight seal that are no longer
    /// writable but remain readable until the segment's `head::swap` commits (review 514 #3257,
    /// #3267).
    sealed_pending: BTreeMap<ExtentId, Vec<u8>>,
    pending_frees: Vec<ExtentId>,
    evidence: Option<EvidenceRecorder>,
}

/// RAII guard that latches `failed = true` if an epoch-state publication future is dropped
/// (cancelled) or returns an ambiguous error before completing `states::create` + `states::count`
/// (hotbed review 1997 #7706).
struct PublishGuard<'a> {
    failed: &'a AtomicBool,
    armed: bool,
}

impl<'a> PublishGuard<'a> {
    fn arm(failed: &'a AtomicBool) -> Self {
        Self { failed, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PublishGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.failed.store(true, Ordering::Release);
        }
    }
}

/// Maximum time a closing or retrying reader waits on a best-effort pin DELETE before returning
/// and leaving stale-pin cleanup to the collector after `PIN_STALE` (review 2013 #7809).
pub(crate) const PIN_RELEASE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(target_family = "wasm")]
fn wasm_monotonic_ms() -> Option<u64> {
    use wasm_bindgen::JsCast as _;
    let global = js_sys::global();
    // Optional monotonic floor from `globalThis.performance.now()`; if unavailable in an
    // embedder, callers fall back to `bucket.now()` clamped monotonically by `last_bucket_ms`.
    let perf = match js_sys::Reflect::get(&global, &"performance".into()) {
        Ok(v) => v,
        Err(_) => return None, // performance global absent; caller uses bucket clock
    };
    let now_val = match js_sys::Reflect::get(&perf, &"now".into()) {
        Ok(v) => v,
        Err(_) => return None, // performance.now absent; caller uses bucket clock
    };
    let now_fn = match now_val.dyn_into::<js_sys::Function>() {
        Ok(f) => f,
        Err(_) => return None, // performance.now not callable; caller uses bucket clock
    };
    let ms_val = match now_fn.call0(&perf) {
        Ok(v) => v,
        Err(_) => return None, // performance.now threw; caller uses bucket clock
    };
    let ms = ms_val.as_f64()?;
    if ms.is_finite() && ms >= 0.0 { Some(ms as u64) } else { None }
}

/// Monotonic timestamp captured BEFORE `ReaderPin::acquire` / `ReaderPin::refresh` leaves the
/// host so clock rollbacks or stalls during open/KMS/checkpoint waits never undercount pin age
/// (review 2013 #7811).
#[derive(Clone, Copy, Debug)]
pub struct PinClock {
    #[cfg(not(target_family = "wasm"))]
    instant: std::time::Instant,
    #[cfg(target_family = "wasm")]
    mono_ms: Option<u64>,
}

impl PinClock {
    pub fn now() -> Self {
        Self {
            #[cfg(not(target_family = "wasm"))]
            instant: std::time::Instant::now(),
            #[cfg(target_family = "wasm")]
            mono_ms: wasm_monotonic_ms(),
        }
    }

    fn elapsed_ms(self) -> Option<u64> {
        #[cfg(not(target_family = "wasm"))]
        {
            Some(u64::try_from(self.instant.elapsed().as_millis()).unwrap_or(u64::MAX))
        }
        #[cfg(target_family = "wasm")]
        {
            match (self.mono_ms, wasm_monotonic_ms()) {
                (Some(start), Some(now)) => Some(now.saturating_sub(start)),
                _ => None,
            }
        }
    }
}

/// An acquired [`ReaderPin`] together with both the bucket-clock and monotonic timestamps captured
/// BEFORE the acquire PUT was sent (review 2013 #7811).
pub struct PinAcquired {
    pub pin: ReaderPin,
    pub sent_ms: u64,
    pub sent_mono: PinClock,
    pub pinned_version: Option<(u64, u64, u64)>,
}

#[cfg(target_family = "wasm")]
async fn sleep_pin_release_timeout() {
    use wasm_bindgen::{JsCast as _, JsValue};
    struct ClearTimeoutGuard(Option<JsValue>);
    impl Drop for ClearTimeoutGuard {
        fn drop(&mut self) {
            if let Some(id) = self.0.take() {
                let global = js_sys::global();
                if let Ok(clear_val) = js_sys::Reflect::get(&global, &"clearTimeout".into())
                    && let Ok(clear_fn) = clear_val.dyn_into::<js_sys::Function>()
                {
                    // Best-effort timer cancellation when DELETE completes before timeout.
                    let _ = clear_fn.call1(&global, &id);
                }
            }
        }
    }
    let mut timer_id: Option<JsValue> = None;
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        let global = js_sys::global();
        if let Ok(st_val) = js_sys::Reflect::get(&global, &"setTimeout".into())
            && let Ok(st_fn) = st_val.dyn_into::<js_sys::Function>()
            && let Ok(id) = st_fn.call2(
                &global,
                &resolve,
                &JsValue::from_f64(PIN_RELEASE_TIMEOUT.as_millis() as f64),
            )
        {
            timer_id = Some(id);
            return;
        }
        // Fallback if globalThis.setTimeout is unavailable: resolve immediately so cleanup stays bounded.
        let _ = resolve.call0(&JsValue::UNDEFINED);
    });
    let _guard = ClearTimeoutGuard(timer_id);
    // Timeout promise never rejects; ignore JsFuture result on resolution.
    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
}

#[cfg(not(target_family = "wasm"))]
async fn sleep_pin_release_timeout() {
    let (cancel_tx, cancel_rx) = std::sync::mpsc::channel::<()>();
    let (done_tx, done_rx) = futures::channel::oneshot::channel::<()>();
    struct CancelGuard(Option<std::sync::mpsc::Sender<()>>);
    impl Drop for CancelGuard {
        fn drop(&mut self) {
            drop(self.0.take());
        }
    }
    let _guard = CancelGuard(Some(cancel_tx));
    if std::thread::Builder::new()
        .name("cladefs-pin-timeout".into())
        .spawn(move || {
            // Wakes early if `_guard` is dropped when DELETE completes before timeout.
            let _ = cancel_rx.recv_timeout(PIN_RELEASE_TIMEOUT);
            // Ignore send error if DELETE already completed and dropped `done_rx`.
            let _ = done_tx.send(());
        })
        .is_err()
    {
        // Thread spawn failed under resource pressure; return promptly so cleanup stays bounded.
        return;
    }
    // Ignore Canceled if timer thread exited unexpectedly.
    let _ = done_rx.await;
}

/// Best-effort single-attempt pin deletion bounded by [`PIN_RELEASE_TIMEOUT`] so a hung bridge
/// promise or offline bucket never stalls close, retry, or pin replacement indefinitely (review
/// 2010 #7808, review 2013 #7809); the collector reaps any pin left behind after `PIN_STALE`.
pub(crate) async fn delete_pin_bounded(bucket: &impl Bucket, key: &str) {
    let del = bucket.delete(key);
    let timeout = sleep_pin_release_timeout();
    futures::pin_mut!(del, timeout);
    // Best-effort bounded cleanup: collector reaps any pin left behind after PIN_STALE.
    let _ = futures::future::select(del, timeout).await;
}

struct ActiveReaderPin {
    pin: Option<ReaderPin>,
    confirmed_ms: u64,
    last_bucket_ms: u64,
    confirmed_mono: PinClock,
    /// If opened at a named version `(version_id, at, epoch)`, an expired idle pin can be
    /// re-acquired after re-verifying that the exact version still stands on a trusted read
    /// (review 2000 #7756).
    pinned_version: Option<(u64, u64, u64)>,
    expired: bool,
}

impl ActiveReaderPin {
    fn new(acquired: PinAcquired) -> Self {
        Self {
            pin: Some(acquired.pin),
            confirmed_ms: acquired.sent_ms,
            last_bucket_ms: acquired.sent_ms,
            confirmed_mono: acquired.sent_mono,
            pinned_version: acquired.pinned_version,
            expired: false,
        }
    }

    fn elapsed_since_confirmed_ms(&mut self, raw_bucket_ms: u64) -> (u64, u64) {
        let now_ms = raw_bucket_ms.max(self.last_bucket_ms);
        self.last_bucket_ms = now_ms;
        let bucket_elapsed = now_ms.saturating_sub(self.confirmed_ms);
        let elapsed = match self.confirmed_mono.elapsed_ms() {
            Some(mono_elapsed) => bucket_elapsed.max(mono_elapsed),
            None => bucket_elapsed,
        };
        (now_ms, elapsed)
    }
}

/// `extent_device::Device` backed directly by `bucket_cell::Bucket` + `PartCache`.
pub struct BucketExtentDevice<B: Bucket, C: PartCache> {
    bucket: Arc<B>,
    cache: Arc<C>,
    cell: CellId,
    ring: Arc<Ring>,
    read_only: bool,
    storage_version: u32,
    budget: TransferBudget,
    closed: AtomicBool,
    fenced: AtomicBool,
    /// Latched after an ambiguous `states::create`/`count` failure or cancellation so retries
    /// cannot silently roll back to a stale `held.head` (review 514 #3257, review 1997 #7706).
    failed: AtomicBool,
    mutable: Mutex<MutableState>,
    writer: futures::lock::Mutex<Option<WriterState>>,
    reader_pin: futures::lock::Mutex<Option<ActiveReaderPin>>,
}

impl<B: Bucket, C: PartCache> BucketExtentDevice<B, C> {
    /// Creates a read-only device over recovered `state` (for a version or head snapshot).
    #[allow(
        clippy::too_many_arguments,
        reason = "internal helper takes explicit parameters without an extra wrapper struct"
    )]
    pub fn new_read_only(
        bucket: Arc<B>,
        cache: Arc<C>,
        cell: CellId,
        state: State,
        ring: Arc<Ring>,
        storage_version: u32,
        evidence_origin: Option<(Origin, u64)>,
        reader_pin: Option<PinAcquired>,
    ) -> Self {
        let evidence = evidence_origin.map(|(origin, tenant)| {
            let origin_extents: BTreeSet<ExtentId> = state.extents.keys().copied().collect();
            EvidenceRecorder {
                origin,
                tenant,
                started_ms: bucket.now(),
                window_ms: EVIDENCE_WINDOW_MS,
                units: HashMap::new(),
                origin_extents,
            }
        });
        Self {
            bucket,
            cache,
            cell,
            ring,
            read_only: true,
            storage_version,
            budget: TransferBudget::new(BLOCK_SIZE as usize, TRANSFER_BUDGET_BYTES),
            closed: AtomicBool::new(false),
            fenced: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            mutable: Mutex::new(MutableState {
                state,
                open_extents: BTreeMap::new(),
                sealed_pending: BTreeMap::new(),
                pending_frees: Vec::new(),
                evidence,
            }),
            writer: futures::lock::Mutex::new(None),
            reader_pin: futures::lock::Mutex::new(reader_pin.map(ActiveReaderPin::new)),
        }
    }

    /// Ensures any active read-only GC pin is still within [`PIN_LIVE_MS`], refreshing it once
    /// [`PIN_REFRESH`] has elapsed (or unconditionally when `force_refresh` is true). Refuses a
    /// refresh that finishes after the previous lease already expired (matching native
    /// `PinLease::confirm_refresh`; review 2000 #7756, #7762). For a named-version handle whose
    /// pin expired while idle, re-acquires a fresh pin and re-verifies the exact version on a
    /// trusted read so idle handles recover cleanly instead of staying permanently stale.
    async fn refresh_reader_pin_inner(&self, force_refresh: bool) -> Result<(), Error> {
        let mut guard = self.reader_pin.lock().await;
        let Some(active) = guard.as_mut() else {
            return Ok(());
        };
        let (now_ms, elapsed) = active.elapsed_since_confirmed_ms(self.bucket.now());
        if active.expired || elapsed >= PIN_LIVE_MS {
            active.expired = true;
            // Named-version handles can recover cleanly from an idle timeout by acquiring a fresh
            // pin and re-verifying the exact version on a trusted read, checking that the
            // replacement pin is still within `PIN_LIVE_MS` at completion (review 2010 #7807)
            // and using single-attempt best-effort deletion for stale pins (#7808).
            if let Some((vid, at, epoch)) = active.pinned_version {
                let sent_ms = self.bucket.now().max(active.last_bucket_ms);
                let sent_mono = PinClock::now();
                let new_pin = ReaderPin::acquire(&*self.bucket, self.cell, at).await?;
                let check = async {
                    let Some(rechecked) =
                        bucket_cell::states::trusted_waiting(&*self.bucket, self.cell).await?
                    else {
                        return Err(Error::NoCell);
                    };
                    if rechecked.deleted()
                        || rechecked.shredded
                        || rechecked.forking().is_some()
                        || rechecked.ephemeral_owner.is_some()
                    {
                        return Err(Error::Stale);
                    }
                    let Some(ver) = rechecked.version(vid).copied() else {
                        return Err(Error::Stale);
                    };
                    if ver.at != at || ver.epoch != epoch {
                        return Err(Error::Stale);
                    }
                    Ok(())
                }
                .await;
                if let Err(err) = check {
                    delete_pin_bounded(&*self.bucket, new_pin.key()).await;
                    return Err(err);
                }
                // Verify the replacement pin itself did not expire while acquiring/verifying
                // before admitting reads (review 2010 #7807).
                let done_bucket_ms = self.bucket.now().max(sent_ms);
                let new_bucket_elapsed = done_bucket_ms.saturating_sub(sent_ms);
                let new_elapsed = match sent_mono.elapsed_ms() {
                    Some(mono_elapsed) => new_bucket_elapsed.max(mono_elapsed),
                    None => new_bucket_elapsed,
                };
                if new_elapsed >= PIN_LIVE_MS {
                    active.last_bucket_ms = done_bucket_ms;
                    delete_pin_bounded(&*self.bucket, new_pin.key()).await;
                    return Err(Error::Stale);
                }
                if let Some(old) = active.pin.replace(new_pin) {
                    delete_pin_bounded(&*self.bucket, old.key()).await;
                }
                // Re-check after old pin cleanup in case deletion stalled past the replacement
                // pin's lease (review 2010 #7807).
                let post_bucket_ms = self.bucket.now().max(done_bucket_ms);
                active.last_bucket_ms = post_bucket_ms;
                let post_bucket_elapsed = post_bucket_ms.saturating_sub(sent_ms);
                let post_elapsed = match sent_mono.elapsed_ms() {
                    Some(mono_elapsed) => post_bucket_elapsed.max(mono_elapsed),
                    None => post_bucket_elapsed,
                };
                if post_elapsed >= PIN_LIVE_MS {
                    active.expired = true;
                    return Err(Error::Stale);
                }
                active.confirmed_ms = sent_ms;
                active.confirmed_mono = sent_mono;
                active.expired = false;
                return Ok(());
            }
            return Err(Error::Stale);
        }
        if force_refresh || elapsed >= PIN_REFRESH.as_millis() as u64 {
            let sent_ms = now_ms;
            let sent_mono = PinClock::now();
            if let Some(pin) = active.pin.as_mut() {
                match pin.refresh(&*self.bucket).await {
                    Ok(true) => {
                        // Confirm the refresh completed within the PREVIOUS lease window so a
                        // stalled refresh can never resurrect a pin the collector decided to reap
                        // (review 2000 #7762).
                        let (_, finish_elapsed) =
                            active.elapsed_since_confirmed_ms(self.bucket.now());
                        if finish_elapsed >= PIN_LIVE_MS {
                            active.expired = true;
                            return Err(Error::Stale);
                        }
                        active.confirmed_ms = sent_ms;
                        active.confirmed_mono = sent_mono;
                    }
                    Ok(false) => {
                        active.expired = true;
                        active.pin = None;
                        return Err(Error::Stale);
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn ensure_reader_pin_fresh(&self) -> Result<(), Error> {
        self.refresh_reader_pin_inner(false).await
    }

    /// Explicitly refreshes this read-only device's GC pin keepalive (no-op on writable devices;
    /// review 2000 #7756).
    pub async fn refresh_reader_pin(&self) -> Result<(), Error> {
        if self.closed.load(Ordering::Acquire) {
            return Err(Error::Read("cell is closed".into()));
        }
        self.refresh_reader_pin_inner(true).await
    }

    /// Creates a writable device holding `held` (after `head::take`) over recovered `state`.
    pub fn new_writable(
        bucket: Arc<B>,
        cache: Arc<C>,
        cell: CellId,
        held: Held,
        state: State,
        ring: Arc<Ring>,
        storage_version: u32,
        next_state_n: u64,
    ) -> Self {
        let epoch = held.head.epoch;
        let floor = epoch << EPOCH_SHIFT;
        let chain = Chain::new(cell, epoch, held.head.end, state.next_sequence.max(floor));
        let evidence = held.head.origin().map(|origin| {
            let origin_extents: BTreeSet<ExtentId> = state.extents.keys().copied().collect();
            EvidenceRecorder {
                origin,
                tenant: cell.tenant,
                started_ms: bucket.now(),
                window_ms: EVIDENCE_WINDOW_MS,
                units: HashMap::new(),
                origin_extents,
            }
        });
        // Mint commit tags using THIS writer's epoch in the high bits (`chain.tag(commit_epoch)`)
        // while advancing the local commit epoch separately (review 514 #3275).
        const MAX_LOCAL_COMMIT_EPOCH: u64 = (1u64 << TAG_SHIFT) - 1;
        let next_commit_epoch = state
            .last_commit
            .map_or(1, |last| epoch_of(last).saturating_add(1).clamp(1, MAX_LOCAL_COMMIT_EPOCH));
        Self {
            bucket,
            cache,
            cell,
            ring,
            read_only: false,
            storage_version,
            budget: TransferBudget::new(BLOCK_SIZE as usize, TRANSFER_BUDGET_BYTES),
            closed: AtomicBool::new(false),
            fenced: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            mutable: Mutex::new(MutableState {
                state,
                open_extents: BTreeMap::new(),
                sealed_pending: BTreeMap::new(),
                pending_frees: Vec::new(),
                evidence,
            }),
            writer: futures::lock::Mutex::new(Some(WriterState {
                held,
                chain,
                next_commit_epoch,
                next_state_n,
                in_flight_seal: None,
            })),
            reader_pin: futures::lock::Mutex::new(None),
        }
    }

    pub fn cell_id(&self) -> CellId {
        self.cell
    }

    pub fn ring(&self) -> &Arc<Ring> {
        &self.ring
    }

    pub fn bucket(&self) -> &Arc<B> {
        &self.bucket
    }

    pub fn cache(&self) -> &Arc<C> {
        &self.cache
    }

    pub fn is_fenced(&self) -> bool {
        self.fenced.load(Ordering::Acquire)
    }

    pub fn is_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    pub async fn current_head(&self) -> Option<Head> {
        self.writer.lock().await.as_ref().map(|w| w.held.head.clone())
    }

    pub fn state_snapshot(&self) -> State {
        self.mutable.lock().unwrap_or_else(|e| e.into_inner()).state.clone()
    }

    /// Verifies that an authenticated `Tail`'s footer identity matches the storage `key` so a
    /// swapped cache entry from another segment/extent under the same cell DEK is rejected
    /// (review 522 #3344).
    fn verify_tail_identity(key: &str, tail: &Tail) -> Result<(), Error> {
        match layout::kind(key) {
            layout::Kind::Segment { segment, epoch, .. } => {
                let footer = layout::decode_segment_footer(tail.footer())?;
                if footer.segment != segment || footer.epoch != epoch {
                    return Err(Error::Corrupt(format!(
                        "{key}: authenticated segment footer (seg {}, epoch {}) does not match key",
                        footer.segment, footer.epoch
                    )));
                }
                Ok(())
            }
            layout::Kind::Extent { cell, sequence, .. } => {
                let ext = layout::decode_own_extent_footer(tail.footer())?;
                if ext != ExtentId::new(cell.id, sequence) {
                    return Err(Error::Corrupt(format!(
                        "{key}: authenticated own-extent footer {ext:?} does not match key"
                    )));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Opens `Parts` for `key` under the owning cell's DEK ring, verifying table & footer MACs AND
    /// matching the authenticated footer identity against `key` on both cache hits and misses
    /// (review 522 #3344).
    async fn open_parts(&self, key: &str) -> Result<Parts, Error> {
        let owner = layout::owner(key)
            .ok_or_else(|| Error::Corrupt(format!("{key}: key has no owning cell")))?;
        let view = self.ring.of(owner.id);
        if let Some(cached) = self.cache.get_tail(key).await
            && let Ok(tail) = Tail::of(key, cached)
            && let Ok(parts) = tail.open(&view)
            && Self::verify_tail_identity(key, &tail).is_ok()
        {
            return Ok(parts);
        }
        let Some(tail) = object::tail(&*self.bucket, key).await? else {
            return Err(Error::Lost(key.to_owned()));
        };
        let parts = tail.open(&view)?;
        Self::verify_tail_identity(key, &tail)?;
        self.cache.put_tail(key, tail.bytes).await;
        Ok(parts)
    }

    /// Reads an unpacked 1 MiB part `(key, part_index)`.
    ///
    /// `self.cache` always stores the **sealed** stored bytes (ciphertext + frame tags as written
    /// to the bucket) and every cache hit is verified and decrypted via `part.unpack(&cached)`
    /// against the authenticated `Parts` table and current key ring (review 514 #3258).
    async fn load_part(&self, key: &str, parts: &Parts, part_index: u64) -> Result<Vec<u8>, Error> {
        let part = parts.part(part_index)?;
        if let Some(cached_sealed) = self.cache.get_part(key, part_index).await
            && let Ok(unpacked) = part.unpack(&cached_sealed)
        {
            return Ok(unpacked);
        }
        let Some(stored) =
            bucket::get_range(&*self.bucket, key, ByteRange::Bounded(part.stored.range())).await?
        else {
            return Err(Error::Lost(key.to_owned()));
        };
        let unpacked = part.unpack(&stored)?;
        self.cache.put_part(key, part_index, stored).await;
        Ok(unpacked)
    }

    fn record_read_evidence(&self, extent: ExtentId, offset: u64, len: u64) {
        if len == 0 {
            return;
        }
        let now_ms = self.bucket.now();
        let mut st = self.mutable.lock().unwrap_or_else(|e| e.into_inner());
        let Some(rec) = st.evidence.as_mut() else { return };
        if !rec.origin_extents.contains(&extent) {
            return;
        }
        let elapsed = now_ms.saturating_sub(rec.started_ms);
        if elapsed > rec.window_ms {
            return;
        }
        let first = u32::try_from(elapsed).unwrap_or(u32::MAX);
        let start_mib = offset / UNIT;
        let end_mib = offset.saturating_add(len).saturating_sub(1) / UNIT;
        for mib in start_mib..=end_mib {
            if rec.units.len() >= evidence::MOST_UNITS {
                break;
            }
            rec.units
                .entry((extent, mib))
                .and_modify(|prev| *prev = (*prev).min(first))
                .or_insert(first);
        }
    }

    /// Plans a boot-order prefetch pass using `cladefs` read evidence (`bucket_cell::evidence`)
    /// for `origin` (or the cell's own origin when `origin_override` is `None`).
    ///
    /// Resolves every predicted `(extent, mib)` through the recovered `State.extents` to exact
    /// `(key, part_index, stored_offset, stored_length)` byte ranges, skipping parts already cached
    /// locally in `self.cache`.
    pub async fn plan_boot_prefetch(
        &self,
        origin_override: Option<(Origin, u64)>,
        extra_units: &[Unit],
    ) -> Result<PrefetchPlan, Error> {
        let target = if let Some(explicit) = origin_override {
            Some(explicit)
        } else {
            let st = self.mutable.lock().unwrap_or_else(|e| e.into_inner());
            st.evidence.as_ref().map(|r| (r.origin, r.tenant))
        };

        let mut recordings = 0usize;
        let mut units: Vec<Unit> = Vec::new();
        if let Some((origin, tenant)) = target {
            let of = Of { origin, tenant };
            let view = self.ring.of(origin.parent.id);
            if let Some(read) = evidence::read(&*self.bucket, of, &view).await {
                let pred = Prediction::of(&read.recordings);
                recordings = pred.recordings;
                units = pred.units;
            }
        }
        if !extra_units.is_empty() {
            let mut merged = Vec::new();
            if !units.is_empty() {
                merged.push(units);
            }
            merged.push(extra_units.to_vec());
            let pred = Prediction::of(&merged);
            units = pred.units;
        }
        let predicted_units = units.len();
        if units.is_empty() {
            return Ok(PrefetchPlan {
                recordings,
                predicted_units: 0,
                already_cached: 0,
                items: Vec::new(),
            });
        }

        // Map predicted `(extent, mib)` units to unique `(object_key, part_index)` pairs in boot order.
        let extents_map = {
            let st = self.mutable.lock().unwrap_or_else(|e| e.into_inner());
            st.state.extents.clone()
        };
        let mut wanted: Vec<(String, u64, u32)> = Vec::new();
        let mut seen: BTreeSet<(String, u64)> = BTreeSet::new();
        let mut unique_keys: BTreeSet<String> = BTreeSet::new();

        for unit in &units {
            let Some(loc) = extents_map.get(&unit.extent) else { continue };
            let Some(unit_off) = unit.byte_offset() else { continue };
            if unit_off >= loc.len {
                continue;
            }
            let start = loc.offset.saturating_add(unit_off);
            let end = loc.offset.saturating_add((unit_off.saturating_add(UNIT)).min(loc.len));
            if start >= end {
                continue;
            }
            let first_part = start / PART;
            let last_part = (end - 1) / PART;
            for part_index in first_part..=last_part {
                let key_str = loc.key.to_string();
                if seen.insert((key_str.clone(), part_index)) {
                    unique_keys.insert(key_str.clone());
                    wanted.push((key_str, part_index, unit.first));
                }
            }
        }

        // Filter out parts already in local RAM/OPFS cache before fetching tails.
        let mut missing: Vec<(String, u64, u32)> = Vec::new();
        let mut already_cached = 0usize;
        let mut needed_keys: BTreeSet<String> = BTreeSet::new();
        for (key, part_index, first_ms) in wanted {
            if self.cache.has_part(&key, part_index).await {
                already_cached += 1;
            } else {
                needed_keys.insert(key.clone());
                missing.push((key, part_index, first_ms));
            }
        }
        if missing.is_empty() {
            return Ok(PrefetchPlan {
                recordings,
                predicted_units,
                already_cached,
                items: Vec::new(),
            });
        }

        // Load needed object tails concurrently (bounded to 16 in flight).
        let tail_results: Vec<(String, Result<Parts, Error>)> = futures::stream::iter(needed_keys)
            .map(|key| async move {
                let opened = self.open_parts(&key).await;
                (key, opened)
            })
            .buffer_unordered(16)
            .collect()
            .await;
        let mut parts_by_key: HashMap<String, Parts> = HashMap::with_capacity(tail_results.len());
        for (key, res) in tail_results {
            if let Ok(parts) = res {
                parts_by_key.insert(key, parts);
            }
        }

        let mut items = Vec::with_capacity(missing.len());
        for (key, part_index, first_ms) in missing {
            let Some(parts) = parts_by_key.get(&key) else { continue };
            let Ok(part) = parts.part(part_index) else { continue };
            items.push(PrefetchItem {
                key,
                part_index,
                offset: part.stored.offset,
                length: part.stored.len,
                first_ms,
            });
        }

        Ok(PrefetchPlan { recordings, predicted_units, already_cached, items })
    }

    /// Verifies (CRC32C + MAC + AES-256-GCM/XTS) a batch-fetched raw stored part against its
    /// authenticated `Parts` table and inserts the sealed stored bytes into `self.cache` (review
    /// 514 #3258).
    pub async fn ingest_prefetched_part(
        &self,
        key: &str,
        part_index: u64,
        stored_bytes: &[u8],
    ) -> Result<(), Error> {
        let parts = self.open_parts(key).await?;
        let part = parts.part(part_index)?;
        let _unpacked = part.unpack(stored_bytes)?;
        self.cache.put_part(key, part_index, stored_bytes.to_vec()).await;
        Ok(())
    }

    /// Executes a complete boot-order prefetch pass using `self.bucket` (fetching parts in
    /// parallel up to `concurrency`). Browser SDK callers with a `POST /v1/batch` gateway can
    /// alternatively call [`Self::plan_boot_prefetch`], issue one/few batch HTTP calls, and pass
    /// the responses to [`Self::ingest_prefetched_part`].
    pub async fn prefetch_boot_order(
        &self,
        origin_override: Option<(Origin, u64)>,
        extra_units: &[Unit],
        concurrency: usize,
    ) -> Result<PrefetchStats, Error> {
        let plan = self.plan_boot_prefetch(origin_override, extra_units).await?;
        let mut stats = PrefetchStats {
            recordings: plan.recordings,
            predicted_units: plan.predicted_units,
            already_cached: plan.already_cached,
            fetched_parts: 0,
            fetched_bytes: 0,
        };
        if plan.items.is_empty() {
            return Ok(stats);
        }
        let limit = concurrency.clamp(1, 32);
        let results: Vec<Result<u64, Error>> = futures::stream::iter(plan.items)
            .map(|item| async move {
                let end = item.offset.saturating_add(item.length);
                let Some(stored) = bucket::get_range(
                    &*self.bucket,
                    &item.key,
                    ByteRange::Bounded(item.offset..end),
                )
                .await?
                else {
                    return Err(Error::Lost(item.key));
                };
                let len = stored.len() as u64;
                self.ingest_prefetched_part(&item.key, item.part_index, &stored).await?;
                Ok(len)
            })
            .buffer_unordered(limit)
            .collect()
            .await;

        for bytes in results.into_iter().flatten() {
            stats.fetched_parts += 1;
            stats.fetched_bytes += bytes;
        }
        Ok(stats)
    }

    /// Writes the boot-window read evidence recorded by this cell to the bucket as a real
    /// encrypted `cladefs` read evidence object (`tenants/<P>/cells/<C>/reads/<at>/<T>/<id>`).
    /// Returns the written object key, or `None` if no reads were recorded.
    pub async fn flush_read_evidence(
        &self,
        origin_override: Option<(Origin, u64)>,
    ) -> Result<Option<String>, Error> {
        let (of, mut units) = {
            let mut st = self.mutable.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rec) = st.evidence.as_mut() else { return Ok(None) };
            let (origin, tenant) = origin_override.unwrap_or((rec.origin, rec.tenant));
            let units: Vec<Unit> = rec
                .units
                .drain()
                .map(|((extent, mib), first)| Unit { extent, mib, first })
                .collect();
            (Of { origin, tenant }, units)
        };
        if units.is_empty() {
            return Ok(None);
        }
        units.sort_by_key(|u| (u.first, u.extent, u.mib));
        let Some(encrypting) = self.ring.encrypting_as(of.origin.parent.id) else {
            return Err(Error::Kms(format!(
                "missing encrypting DEK for origin cell {} to write read evidence",
                of.origin.parent
            )));
        };
        let key = evidence::write(&*self.bucket, of, &units, &encrypting).await?;
        Ok(Some(key))
    }

    /// Writes an explicit boot-order read evidence recording for a version (useful for seeding
    /// boot-order prefetch lists right after importing an OCI base image or pre-warming a VM).
    pub async fn write_read_evidence_units(
        &self,
        origin: Origin,
        tenant: u64,
        units: &[Unit],
    ) -> Result<String, Error> {
        let Some(encrypting) = self.ring.encrypting_as(origin.parent.id) else {
            return Err(Error::Kms(format!(
                "missing encrypting DEK for origin cell {} to write read evidence",
                origin.parent
            )));
        };
        evidence::write(&*self.bucket, Of { origin, tenant }, units, &encrypting).await
    }

    /// Seals all buffered `open_extents`, `sealed_pending`, and `pending_frees` into a real
    /// `cladefs` segment (plus own-extent objects for large extents), uploads them to
    /// `self.bucket`, and conditionally swaps `head` (`head::swap`).
    ///
    /// - Pending extents and frees stay visible in `MutableState` until `head::swap` succeeds
    ///   (review 514 #3257): pre-swap upload/validation errors keep the pending batch intact so a
    ///   retry cannot falsely succeed with an empty batch, and concurrent reads never lose sight of
    ///   staged bytes.
    /// - On `Error::Fenced`, latches `fenced = true`; on any ambiguous `head::swap` error, latches
    ///   `failed = true` so the device refuses further mutations.
    /// - Returns `(footer, committed_state_snapshot)` captured under the same `writer` lock so
    ///   `make_version` checkpoints capture the exact segment state (review 514 #3276).
    /// Uploads and publishes `writer.in_flight_seal` while keeping it stored in
    /// `writer.in_flight_seal` across every awaited own-extent and segment upload so future
    /// cancellation or upload refusal never loses the exact prepared ciphertext (review 522 #3349,
    /// review 2000 #7761).
    async fn upload_and_publish_in_flight(
        &self,
        writer: &mut WriterState,
    ) -> Result<(Footer, State), Error> {
        let epoch = writer.held.head.epoch;

        // Upload own extents first (required by cladefs recovery invariant: segment footer may
        // only reference own-extent objects that already exist in the bucket). Refuse any
        // immutable key collision whose bytes differ (review 514 #3256). Keeping `in_flight_seal`
        // stored in `writer` across all upload awaits preserves cancellation safety (#7761).
        let (own_count, seg_key, seg_bytes) = {
            let prepared = writer
                .in_flight_seal
                .as_ref()
                .expect("in_flight_seal must be populated before upload");
            (prepared.own_uploads.len(), prepared.seg_key.clone(), prepared.seg_bytes.clone())
        };
        for idx in 0..own_count {
            let (own_key, own_bytes) = {
                let prepared = writer.in_flight_seal.as_ref().unwrap();
                prepared.own_uploads[idx].clone()
            };
            match bucket::create(&*self.bucket, &own_key, own_bytes.to_vec()).await? {
                Created::Created(_) => {}
                Created::Exists(existing) if existing.bytes == own_bytes.as_ref() => {}
                Created::Exists(_) => {
                    return Err(Error::Corrupt(format!(
                        "immutable own-extent collision at {own_key}"
                    )));
                }
            }
        }
        match bucket::create(&*self.bucket, &seg_key, seg_bytes.to_vec()).await? {
            Created::Created(_) => {}
            Created::Exists(existing) if existing.bytes == seg_bytes.as_ref() => {}
            Created::Exists(_) => {
                return Err(Error::Corrupt(format!("immutable segment collision at {seg_key}")));
            }
        }

        // All immutable segment/extent objects have landed; take `prepared` right as
        // `PublishGuard` arms so cancellation during publication latches `failed = true`.
        let mut publish_guard = PublishGuard::arm(&self.failed);
        let prepared = writer.in_flight_seal.take().unwrap();

        let mut next_head = writer.held.head.clone().holding(epoch, prepared.footer.segment + 1);
        if let Some(cut) = prepared.version_cut.as_ref() {
            next_head = next_head.naming([(prepared.footer.segment, cut)]);
        }

        let state_n = writer.next_state_n;
        writer.next_state_n = state_n.saturating_add(1);
        let epoch_state = layout::EpochState::of(&next_head, epoch, state_n);
        let holder = writer.held.head.holder;
        let published = async {
            bucket_cell::states::create(&*self.bucket, self.cell, &epoch_state).await?;
            bucket_cell::states::count(&*self.bucket, self.cell, (epoch, holder)).await
        }
        .await;
        match published {
            Ok(()) => {
                publish_guard.disarm();
                next_head.state = Some((epoch, state_n));
                writer.held.head = next_head;
                writer.chain = prepared.next_chain;
                const MAX_LOCAL_COMMIT_EPOCH: u64 = (1u64 << TAG_SHIFT) - 1;
                writer.next_commit_epoch = prepared
                    .commit_epoch
                    .checked_add(1)
                    .filter(|&e| e <= MAX_LOCAL_COMMIT_EPOCH)
                    .unwrap_or(1);
                let state_snapshot = {
                    let mut st = self.mutable.lock().unwrap_or_else(|e| e.into_inner());
                    for (id, _) in &prepared.batch_extents {
                        st.sealed_pending.remove(id);
                    }
                    let drain = prepared.batch_free_count.min(st.pending_frees.len());
                    st.pending_frees.drain(..drain);
                    st.state.apply(&prepared.footer, prepared.data_len);
                    st.state.clone()
                };
                // Warm local cache with the newly uploaded segment's authenticated tail and sealed
                // stored parts so immediate read-after-write hits L1 while still authenticating
                // every part via `part.unpack` (review 514 #3258).
                if let Ok(frame) = extent_frame::Frame::of(&prepared.seg_bytes) {
                    let tail_range = frame.tail();
                    if let Some(tail_slice) =
                        prepared.seg_bytes.get(tail_range.start as usize..tail_range.end as usize)
                    {
                        let tail_vec = tail_slice.to_vec();
                        self.cache.put_tail(&prepared.seg_key, tail_vec.clone()).await;
                        if let Ok(tail) = Tail::of(&prepared.seg_key, tail_vec)
                            && let Ok(parts) = tail.open(&self.ring.of(self.cell.id))
                        {
                            for idx in 0..parts.frame.parts() {
                                if let Ok(part) = parts.part(idx) {
                                    let r = part.stored.range();
                                    if let Some(stored_slice) =
                                        prepared.seg_bytes.get(r.start as usize..r.end as usize)
                                    {
                                        self.cache
                                            .put_part(&prepared.seg_key, idx, stored_slice.to_vec())
                                            .await;
                                    }
                                }
                            }
                        }
                    }
                }
                Ok((prepared.footer, state_snapshot))
            }
            Err(Error::Fenced) => {
                publish_guard.disarm();
                self.fenced.store(true, Ordering::Release);
                Err(Error::Fenced)
            }
            Err(err) => {
                // `publish_guard` stays armed and latches `self.failed = true` on drop so callers
                // cannot proceed with a divergent local view or report an empty retry as durable
                // (review 514 #3257, review 1997 #7706).
                Err(err)
            }
        }
    }

    async fn seal_and_upload(
        &self,
        root: Option<&[u8]>,
        capacity: Option<u64>,
        version_cut: Option<NewVersion>,
    ) -> Result<Option<(Footer, State)>, Error> {
        if self.read_only {
            return Err(Error::Read("cell is read-only".into()));
        }
        if self.closed.load(Ordering::Acquire) {
            return Err(Error::Read("cell is closed".into()));
        }
        if self.is_fenced() {
            return Err(Error::Fenced);
        }
        if self.is_failed() {
            return Err(Error::Read("device failed after ambiguous commit".into()));
        }
        let mut writer_guard = self.writer.lock().await;
        if self.closed.load(Ordering::Acquire) {
            return Err(Error::Read("cell is closed".into()));
        }
        if self.is_fenced() {
            return Err(Error::Fenced);
        }
        if self.is_failed() {
            return Err(Error::Read("device failed after ambiguous commit".into()));
        }
        let writer =
            writer_guard.as_mut().ok_or_else(|| Error::Read("cell has no active writer".into()))?;

        // Enforce native `MAX_VERSIONS` bound under the writer lock BEFORE uploading any segment so
        // recovery cannot rediscover a refused version cut (review 1997 #7713).
        if let Some(cut) = version_cut {
            let most = layout::MAX_VERSIONS;
            if !cut.keep_last.is_some_and(|keep| (keep as usize) <= most)
                && writer.held.head.versions.len() >= most
            {
                return Err(Error::Read(format!(
                    "cell {} already has {} versions (max {most})",
                    self.cell,
                    writer.held.head.versions.len()
                )));
            }
        }

        let mut remaining_root = root;
        let mut remaining_capacity = capacity;
        let mut remaining_version_cut = version_cut;
        let mut last_committed: Option<(Footer, State)> = None;
        let mut version_cut_result: Option<(Footer, State)> = None;

        // If a previous seal attempt failed before state publication, ALWAYS finish uploading that
        // exact prepared ciphertext first (even if it carried a version cut) so a refused upload
        // never wedges the writer and retries never collide on fresh salts (review 522 #3349,
        // review 1997 #7710, review 2000 #7757). Then continue below to seal any newly accepted
        // writes/frees or remaining barrier metadata.
        if let Some(prep) = writer.in_flight_seal.as_ref() {
            let matched_version =
                version_cut.is_some() && prep.version_cut == remaining_version_cut;
            let matched = prep.footer.contents.root.as_deref() == remaining_root
                && prep.footer.contents.capacity == remaining_capacity
                && prep.version_cut == remaining_version_cut;
            let res = self.upload_and_publish_in_flight(writer).await?;
            if matched_version {
                version_cut_result = Some(res.clone());
                remaining_version_cut = None;
            }
            last_committed = Some(res);
            if matched {
                remaining_root = None;
                remaining_capacity = None;
                remaining_version_cut = None;
            }
        }

        // Promote open_extents into sealed_pending so they become write-once immediately while
        // remaining readable and recoverable until publication succeeds (review 514 #3257, #3267).
        let (batch_extents, frees, batch_free_count) = {
            let mut st = self.mutable.lock().unwrap_or_else(|e| e.into_inner());
            let open = std::mem::take(&mut st.open_extents);
            for (id, bytes) in open {
                st.sealed_pending.insert(id, bytes);
            }
            let extents: Vec<(ExtentId, Vec<u8>)> =
                st.sealed_pending.iter().map(|(&id, b)| (id, b.clone())).collect();
            let frees = st.pending_frees.clone();
            let free_count = frees.len();
            (extents, frees, free_count)
        };

        if batch_extents.is_empty()
            && frees.is_empty()
            && remaining_root.is_none()
            && remaining_capacity.is_none()
            && remaining_version_cut.is_none()
        {
            return Ok(last_committed);
        }

        // Re-check MAX_VERSIONS if an in-flight version cut just landed and another cut is still
        // requested.
        if let Some(cut) = remaining_version_cut {
            let most = layout::MAX_VERSIONS;
            if !cut.keep_last.is_some_and(|keep| (keep as usize) <= most)
                && writer.held.head.versions.len() >= most
            {
                return Err(Error::Read(format!(
                    "cell {} already has {} versions (max {most})",
                    self.cell,
                    writer.held.head.versions.len()
                )));
            }
        }

        let encrypting = self.ring.try_encrypting()?;
        let format = layout::format_for_storage(self.storage_version)?;
        let epoch = writer.held.head.epoch;
        let seg_num = writer.chain.next_segment();

        let mut data = Vec::new();
        let mut packed_extents: Vec<(ExtentId, u64, u64)> = Vec::new();
        let mut own_meta: Vec<(u64, u64)> = Vec::new();
        let mut own_uploads: Vec<(String, Bytes)> = Vec::new();
        let mut max_seq = writer.chain.next_sequence();

        for (extent, bytes) in &batch_extents {
            if extent.cell == self.cell.id {
                max_seq = max_seq.max(extent.sequence.saturating_add(1));
            }
            if extent.cell == self.cell.id && bytes.len() >= OWN_EXTENT_THRESHOLD {
                let own_key = layout::extent_key(self.cell, epoch, seg_num, *extent);
                let framed = layout::own_extent_as(*extent, bytes, &encrypting, format);
                own_meta.push((extent.sequence, bytes.len() as u64));
                own_uploads.push((own_key, Bytes::from(framed)));
            } else {
                let offset = data.len() as u64;
                let len = bytes.len() as u64;
                data.extend_from_slice(bytes);
                packed_extents.push((*extent, offset, len));
            }
        }

        let commit_epoch = writer.next_commit_epoch;
        let commit_tag = writer.chain.tag(commit_epoch);
        let contents = Contents {
            commits: vec![commit_tag],
            extents: packed_extents,
            own: own_meta,
            frees,
            root: remaining_root.map(|r| r.to_vec()),
            next_sequence: max_seq,
            capacity: remaining_capacity,
            continued: None,
            versions: remaining_version_cut.into_iter().collect(),
        };

        let mut next_chain = writer.chain;
        let footer = next_chain.try_close(contents)?;
        let footer_bytes = layout::encode_segment_footer_as(&footer, format);
        let seg_bytes =
            Bytes::from(extent_frame::framed(&data, &footer_bytes, encrypting.as_key()));
        let seg_key = layout::segment(self.cell, footer.segment, epoch);
        let data_len = data.len() as u64;

        writer.in_flight_seal = Some(PreparedSeal {
            batch_extents,
            batch_free_count,
            data_len,
            own_uploads,
            seg_key,
            seg_bytes,
            footer,
            next_chain,
            commit_epoch,
            version_cut: remaining_version_cut,
        });
        let res = self.upload_and_publish_in_flight(writer).await?;
        // When `version_cut` was already published by the resumed `in_flight_seal` segment N and
        // subsequent pending writes sealed into segment N+1, return the exact `(footer, state)` of
        // segment N carrying the requested version cut (review 2010 #7806).
        Ok(version_cut_result.or(Some(res)))
    }

    /// Cuts a named read-only version of this cell at its current committed state, publishes it
    /// in `head.versions`, and writes a checkpoint at that segment so forks (on browser tabs OR
    /// Linux `cladefsd` hosts) open in O(1) without replaying every prior segment.
    pub async fn make_version(&self, keep_last: Option<u32>) -> Result<MadeVersion, Error> {
        // Reuse the pending cut's ID if retrying a previously refused version upload with the same
        // `keep_last` window so retries complete that exact version (review 2000 #7757).
        let pending_id = {
            let guard = self.writer.lock().await;
            guard
                .as_ref()
                .and_then(|w| w.in_flight_seal.as_ref())
                .and_then(|prep| prep.version_cut)
                .filter(|cut| cut.keep_last == keep_last)
                .map(|cut| cut.id)
        };
        let id = pending_id.unwrap_or_else(|| self.bucket.random_u64().max(1));
        let cut = NewVersion { id, keep_last };
        let Some((footer, state)) = self.seal_and_upload(None, None, Some(cut)).await? else {
            return Err(Error::Read("version cut produced no segment".into()));
        };

        // Write checkpoint at the version's segment using the exact state captured under the
        // writer lock for `footer.segment` (review 514 #3276), verifying any existing object
        // before naming it on head (review 514 #3256).
        let encrypting = self.ring.try_encrypting()?;
        let format = layout::format_for_storage(self.storage_version)?;
        let (ckpt_bytes, _) = checkpoint::encode_kept_as(&state, &encrypting, format);
        let ckpt_key = layout::checkpoint(self.cell, footer.segment, footer.epoch);
        match bucket::create(&*self.bucket, &ckpt_key, ckpt_bytes).await? {
            Created::Created(_) => {}
            Created::Exists(existing) => {
                let decoded =
                    checkpoint::decode_under(&existing.bytes, &self.ring.of(self.cell.id))?;
                if decoded.cell != self.cell {
                    return Err(Error::Corrupt(format!(
                        "existing checkpoint {ckpt_key} belongs to {}, not {}",
                        decoded.cell, self.cell
                    )));
                }
                if decoded.through != Some(footer.segment) {
                    return Err(Error::Corrupt(format!(
                        "existing checkpoint {ckpt_key} has mismatched through {:?} (expected {})",
                        decoded.through, footer.segment
                    )));
                }
            }
        }

        let mut writer_guard = self.writer.lock().await;
        if self.closed.load(Ordering::Acquire) {
            return Err(Error::Read("cell is closed".into()));
        }
        if self.is_fenced() {
            return Err(Error::Fenced);
        }
        if self.is_failed() {
            return Err(Error::Read("device failed after ambiguous commit".into()));
        }
        if let Some(writer) = writer_guard.as_mut()
            && writer.held.head.checkpoint.is_none_or(|(prev_seg, _)| prev_seg < footer.segment)
        {
            let mut next_head = writer.held.head.clone();
            next_head.checkpoint = Some((footer.segment, footer.epoch));
            let epoch = writer.held.head.epoch;
            let holder = writer.held.head.holder;
            let state_n = writer.next_state_n;
            writer.next_state_n = state_n.saturating_add(1);
            let epoch_state = layout::EpochState::of(&next_head, epoch, state_n);
            let mut publish_guard = PublishGuard::arm(&self.failed);
            let published = async {
                bucket_cell::states::create(&*self.bucket, self.cell, &epoch_state).await?;
                bucket_cell::states::count(&*self.bucket, self.cell, (epoch, holder)).await
            }
            .await;
            match published {
                Ok(()) => {
                    publish_guard.disarm();
                    next_head.state = Some((epoch, state_n));
                    writer.held.head = next_head;
                }
                Err(Error::Fenced) => {
                    publish_guard.disarm();
                    self.fenced.store(true, Ordering::Release);
                    return Err(Error::Fenced);
                }
                Err(err) => {
                    return Err(err);
                }
            }
        }

        Ok(MadeVersion {
            id: Short(id).to_string(),
            raw_id: id.to_string(),
            at: footer.segment,
            epoch: footer.epoch,
        })
    }

    /// Marks an existing version `version_id` as shared (`shared = true/false`) so other tenants
    /// can fork it (e.g., public OCI base images or pre-warmed `unkernel` snapshots).
    pub async fn share_version(&self, version_id: u64, shared: bool) -> Result<(), Error> {
        if self.read_only {
            return Err(Error::Read("cell is read-only".into()));
        }
        if self.closed.load(Ordering::Acquire) {
            return Err(Error::Read("cell is closed".into()));
        }
        if self.is_fenced() {
            return Err(Error::Fenced);
        }
        if self.is_failed() {
            return Err(Error::Read("device failed after ambiguous commit".into()));
        }
        let mut writer_guard = self.writer.lock().await;
        if self.closed.load(Ordering::Acquire) {
            return Err(Error::Read("cell is closed".into()));
        }
        if self.is_fenced() {
            return Err(Error::Fenced);
        }
        if self.is_failed() {
            return Err(Error::Read("device failed after ambiguous commit".into()));
        }
        let writer =
            writer_guard.as_mut().ok_or_else(|| Error::Read("cell has no active writer".into()))?;
        if writer.held.head.version(version_id).is_none() {
            return Err(Error::Lost(format!("version {} not found", Short(version_id))));
        }
        let mut next_head = writer.held.head.clone().sharing(version_id, shared);
        let epoch = writer.held.head.epoch;
        let holder = writer.held.head.holder;
        let state_n = writer.next_state_n;
        writer.next_state_n = state_n.saturating_add(1);
        let epoch_state = layout::EpochState::of(&next_head, epoch, state_n);
        let mut publish_guard = PublishGuard::arm(&self.failed);
        let published = async {
            bucket_cell::states::create(&*self.bucket, self.cell, &epoch_state).await?;
            bucket_cell::states::count(&*self.bucket, self.cell, (epoch, holder)).await
        }
        .await;
        match published {
            Ok(()) => {
                publish_guard.disarm();
                next_head.state = Some((epoch, state_n));
                writer.held.head = next_head;
                Ok(())
            }
            Err(Error::Fenced) => {
                publish_guard.disarm();
                self.fenced.store(true, Ordering::Release);
                Err(Error::Fenced)
            }
            Err(err) => Err(err),
        }
    }
}

impl<B: Bucket + 'static, C: PartCache + 'static> Device for BucketExtentDevice<B, C> {
    fn allocate_buffer(&self, size: usize) -> BufferFuture<'_> {
        self.budget.allocate_buffer(size)
    }

    fn block_size(&self) -> u32 {
        BLOCK_SIZE
    }

    fn block_count(&self) -> u64 {
        DEFAULT_BLOCK_COUNT
    }

    fn storage_version(&self) -> Option<u32> {
        Some(self.storage_version)
    }

    fn read<'a>(
        &'a self,
        extent: ExtentId,
        offset: u64,
        mut buffer: MutableBufferRef<'a>,
    ) -> DeviceFuture<'a, Result<(), AnyError>> {
        Box::pin(async move {
            let dst = buffer.as_mut_slice();
            if dst.is_empty() {
                return Ok(());
            }
            // Check uncommitted open and sealed-pending extents first (review 514 #3257, #3267).
            let open_hit = {
                let st = self.mutable.lock().unwrap_or_else(|e| e.into_inner());
                st.open_extents.get(&extent).or_else(|| st.sealed_pending.get(&extent)).cloned()
            };
            if let Some(bytes) = open_hit {
                let start = usize::try_from(offset).context("extent read offset overflow")?;
                let end = start.checked_add(dst.len()).context("extent read end overflow")?;
                if end > bytes.len() {
                    bail!("open extent {extent:?} short read {start}..{end} > {}", bytes.len());
                }
                dst.copy_from_slice(&bytes[start..end]);
                return Ok(());
            }

            if self.read_only {
                self.ensure_reader_pin_fresh().await.map_err(|e| anyhow!("{e}"))?;
            }

            let loc = {
                let st = self.mutable.lock().unwrap_or_else(|e| e.into_inner());
                st.state.extents.get(&extent).cloned()
            }
            .ok_or_else(|| anyhow!(extent_device::NoExtent(extent)))?;

            let read_end = offset
                .checked_add(dst.len() as u64)
                .ok_or_else(|| anyhow!("extent read overflow"))?;
            if read_end > loc.len {
                bail!("extent {extent:?} read {offset}..{read_end} past length {}", loc.len);
            }

            self.record_read_evidence(extent, offset, dst.len() as u64);

            let parts = self.open_parts(&loc.key).await.map_err(|e| anyhow!("{e}"))?;
            let abs_start = loc.offset.checked_add(offset).context("object offset overflow")?;
            let abs_end = abs_start.checked_add(dst.len() as u64).context("object end overflow")?;
            if abs_end > parts.frame.data_len {
                bail!(
                    "extent {extent:?} range {abs_start}..{abs_end} exceeds authenticated object data_len {}",
                    parts.frame.data_len
                );
            }
            let part_range = parts.frame.parts_of(abs_start..abs_end);

            let mut dst_pos = 0usize;
            for part_index in part_range {
                let part_bytes = self
                    .load_part(&loc.key, &parts, part_index)
                    .await
                    .map_err(|e| anyhow!("{e}"))?;
                let part_start = part_index * PART;
                let copy_start = abs_start.max(part_start) - part_start;
                let copy_end = abs_end.min(part_start + part_bytes.len() as u64) - part_start;
                let copy_len = (copy_end - copy_start) as usize;
                dst[dst_pos..dst_pos + copy_len]
                    .copy_from_slice(&part_bytes[copy_start as usize..copy_end as usize]);
                dst_pos += copy_len;
            }
            Ok(())
        })
    }

    fn write_with_opts<'a>(
        &'a self,
        extent: ExtentId,
        offset: u64,
        buffer: BufferRef<'a>,
        write_opts: WriteOptions<'a>,
    ) -> DeviceFuture<'a, Result<(), AnyError>> {
        Box::pin(async move {
            self.write_slices_with_opts(extent, offset, &[buffer.as_slice()], write_opts).await
        })
    }

    fn write_slices_with_opts<'a>(
        &'a self,
        extent: ExtentId,
        offset: u64,
        slices: &'a [&'a [u8]],
        write_opts: WriteOptions<'a>,
    ) -> DeviceFuture<'a, Result<(), AnyError>> {
        Box::pin(async move {
            if self.read_only {
                bail!("cell {} is read-only", self.cell);
            }
            if self.closed.load(Ordering::Acquire) {
                bail!("cell {} is closed", self.cell);
            }
            if self.is_fenced() {
                return Err(anyhow!(Error::Fenced));
            }
            if self.is_failed() {
                bail!("cell {} failed after ambiguous commit", self.cell);
            }
            if extent.cell != self.cell.id {
                return Err(anyhow!(extent_device::OtherCell(extent)));
            }
            let total: usize = slices.iter().map(|s| s.len()).sum();
            let start = usize::try_from(offset).context("write offset overflow")?;
            let end = start.checked_add(total).context("write end overflow")?;
            {
                let mut st = self.mutable.lock().unwrap_or_else(|e| e.into_inner());
                if write_opts.flags.contains(WriteFlags::PRE_BARRIER) {
                    let prior = std::mem::take(&mut st.open_extents);
                    for (id, bytes) in prior {
                        st.sealed_pending.insert(id, bytes);
                    }
                }
                if st.sealed_pending.contains_key(&extent) || st.state.extents.contains_key(&extent)
                {
                    bail!("extent {extent:?} is already sealed and cannot be rewritten");
                }
                let entry = st.open_extents.entry(extent).or_default();
                if entry.len() < end {
                    entry.resize(end, 0);
                }
                let mut at = start;
                for slice in slices {
                    entry[at..at + slice.len()].copy_from_slice(slice);
                    at += slice.len();
                }
            }
            if write_opts.flags.contains(WriteFlags::POST_BARRIER) {
                self.seal_and_upload(write_opts.root, write_opts.capacity, None)
                    .await
                    .map_err(|e| anyhow!("{e}"))?;
            }
            Ok(())
        })
    }

    fn cell(&self) -> u64 {
        self.cell.id
    }

    fn next_sequence(&self) -> DeviceFuture<'_, Result<u64, AnyError>> {
        Box::pin(async move {
            let st = self.mutable.lock().unwrap_or_else(|e| e.into_inner());
            Ok(st.state.next_sequence)
        })
    }

    fn sequence_floor(&self) -> DeviceFuture<'_, Result<u64, AnyError>> {
        Box::pin(async move {
            if let Some(writer) = self.writer.lock().await.as_ref() {
                Ok(writer.held.head.epoch << EPOCH_SHIFT)
            } else {
                Ok(0)
            }
        })
    }

    fn free(&self, extent: ExtentId) -> DeviceFuture<'_, Result<(), AnyError>> {
        Box::pin(async move {
            if self.read_only {
                bail!("cell {} is read-only", self.cell);
            }
            if self.closed.load(Ordering::Acquire) {
                bail!("cell {} is closed", self.cell);
            }
            if self.is_fenced() {
                return Err(anyhow!(Error::Fenced));
            }
            if self.is_failed() {
                bail!("cell {} failed after ambiguous commit", self.cell);
            }
            let mut st = self.mutable.lock().unwrap_or_else(|e| e.into_inner());
            st.open_extents.remove(&extent);
            st.pending_frees.push(extent);
            Ok(())
        })
    }

    fn root(&self) -> DeviceFuture<'_, Result<Vec<u8>, AnyError>> {
        Box::pin(async move {
            let st = self.mutable.lock().unwrap_or_else(|e| e.into_inner());
            Ok(st.state.root.clone().unwrap_or_default())
        })
    }

    fn commit_root<'a>(&'a self, root: &'a [u8]) -> DeviceFuture<'a, Result<(), AnyError>> {
        Box::pin(async move {
            self.seal_and_upload(Some(root), None, None).await.map_err(|e| anyhow!("{e}"))?;
            Ok(())
        })
    }

    fn commit_root_with_capacity<'a>(
        &'a self,
        root: &'a [u8],
        capacity: u64,
    ) -> DeviceFuture<'a, Result<(), AnyError>> {
        Box::pin(async move {
            self.seal_and_upload(Some(root), Some(capacity), None)
                .await
                .map_err(|e| anyhow!("{e}"))?;
            Ok(())
        })
    }

    fn close(&self) -> DeviceFuture<'_, Result<(), AnyError>> {
        Box::pin(async move {
            let mut flush_result = Ok(());
            if !self.closed.load(Ordering::Acquire) {
                if !self.read_only && !self.is_fenced() && !self.is_failed() {
                    flush_result = self
                        .seal_and_upload(None, None, None)
                        .await
                        .map(|_| ())
                        .map_err(|e| anyhow!("{e}"));
                }
                self.closed.store(true, Ordering::Release);
                // Invalidate writer state on close so post-close mutators (e.g. `share_version`)
                // can never publish another epoch state (review 1997 #7714).
                let mut writer_guard = self.writer.lock().await;
                writer_guard.take();
                drop(writer_guard);
                let mut pin_guard = self.reader_pin.lock().await;
                if let Some(pin) = pin_guard.as_mut().and_then(|active| active.pin.take()) {
                    delete_pin_bounded(&*self.bucket, pin.key()).await;
                }
            }
            flush_result
        })
    }

    fn flush(&self) -> DeviceFuture<'_, Result<(), AnyError>> {
        Box::pin(async move {
            if !self.read_only {
                self.seal_and_upload(None, None, None).await.map_err(|e| anyhow!("{e}"))?;
            }
            Ok(())
        })
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn atomic_commits(&self) -> bool {
        true
    }
}
