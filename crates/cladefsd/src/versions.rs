// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host-wide single flight and bucket retention for named versions.
//!
//! Each live [`VersionReader`] holds an expiring storage-v8 [`ReaderPin`] managed by
//! [`PinKeeper`] (matching [`cladefs_core::read_only::ReadOnlyCell`]). An upgraded weak pointer
//! shares that reader across concurrent callers after re-authorizing against the trusted head;
//! once the last `Arc<VersionReader>` (and any provisional local fork holding its
//! [`local_cell::upload::VersionHold`]) drops, [`PinKeeper`] releases the pin with a bounded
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
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;

type Key = (CellId, u64);

#[derive(Default)]
struct SlotState {
    reader: Weak<VersionReader>,
    /// Completion signal of `reader`'s [`PinKeeper`]; awaited once `reader` has dropped
    /// (`strong_count == 0`) before acquiring a fresh [`ReaderPin`].
    reader_pin_done: Option<tokio::sync::watch::Receiver<bool>>,
    /// Completion signal of a cancelled open attempt's [`PinGuard`] or [`PinKeeper`] cleanup,
    /// which has already been signalled to stop and is always safe to await before acquiring a
    /// fresh [`ReaderPin`].
    cancelled_pin_done: Option<tokio::sync::watch::Receiver<bool>>,
}

type Slot = Arc<AsyncMutex<SlotState>>;

fn pin_in_flight(done: &Option<tokio::sync::watch::Receiver<bool>>) -> bool {
    done.as_ref().is_some_and(|rx| !*rx.borrow() && rx.has_changed().is_ok())
}

/// Maximum open/retry attempts when a [`ReaderPin`] lease expires mid-open or a shared cached
/// [`VersionReader`] halts before a one-shot operation runs (matching `ReadOnlyCell::open`,
/// board 19209).
pub(super) const MAX_OPEN_RETRIES: usize = 8;

/// Maximum simulated hold injected under BUGGIFY to widen the pin -> post-pin trusted-head check
/// window.
const BUGGIFY_HOLD: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) struct Versions {
    slots: Mutex<BTreeMap<Key, Slot>>,
}

impl Versions {
    pub(super) fn bytes(&self, daemon: &Daemon) -> u64 {
        let slots = self.slots.lock().unwrap().len() as u64;
        let layers = daemon
            .bucket
            .get()
            .and_then(|bucket| bucket_cell::Bucket::decoded(&**bucket))
            .map_or(0, bucket_cell::recovery::Decoded::reader_bytes);
        layers.saturating_add(
            slots.saturating_mul(std::mem::size_of::<(Key, VersionReader)>() as u64),
        )
    }

    pub(super) fn stats(&self) -> String {
        format!("version_readers={}", self.slots.lock().unwrap().len())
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
                || slot.try_lock().map_or(true, |state| {
                    state.reader.strong_count() != 0
                        || pin_in_flight(&state.reader_pin_done)
                        || pin_in_flight(&state.cancelled_pin_done)
                })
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
        let mut state = slot.lock().await;
        for attempt in 0..MAX_OPEN_RETRIES {
            // A halted reader (revoked KMS ring, expired/reaped pin, or retired) cannot be revived:
            // fall through to acquire a fresh ReaderPin and recover cleanly.
            let existing = state.reader.upgrade().filter(|reader| !reader.is_halted());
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
            // Wait for any retiring pin for this slot (a cancelled open attempt, or a dropped
            // previous VersionReader whose PinKeeper::drop already signalled stop) to finish its
            // bounded DELETE before acquiring a fresh ReaderPin (board 19244).
            if let Some(done) = state.cancelled_pin_done.as_mut() {
                // Sender closing (host killed or cleanup task exited) also ends the wait.
                let _ = done.wait_for(|&finished| finished).await;
                state.cancelled_pin_done = None;
            }
            if state.reader.strong_count() == 0
                && let Some(done) = state.reader_pin_done.as_mut()
            {
                // Last Arc<VersionReader> already dropped, so PinKeeper::drop already signalled stop.
                let _ = done.wait_for(|&finished| finished).await;
                state.reader_pin_done = None;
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
            let (pin_guard, pin_done) = PinGuard::new(runtime.handle.clone(), bucket.clone(), pin);
            state.cancelled_pin_done = Some(pin_done);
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
                    state.cancelled_pin_done = None;
                    return Err(err);
                }
            };
            let lease = PinLease::new(acquired_at);
            if origin != current
                || checked.kind != Some(kind)
                || lease.is_expired_at(PinLease::now())
            {
                pin_guard.release().await;
                state.cancelled_pin_done = None;
                continue;
            }
            let pin = pin_guard.take();
            let keeper = Arc::new(PinKeeper::start(&runtime.handle, bucket.clone(), pin, lease));
            let keeper_done = keeper.done();
            state.cancelled_pin_done = Some(keeper_done.clone());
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
                    state.cancelled_pin_done = None;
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
            state.reader = Arc::downgrade(&reader);
            state.reader_pin_done = Some(keeper_done);
            state.cancelled_pin_done = None;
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
    done: Option<tokio::sync::watch::Sender<bool>>,
    incarnation: node_local::Incarnation,
}

impl PinGuard {
    fn new(
        runtime: tokio::runtime::Handle,
        bucket: Arc<ObjectBucket>,
        pin: ReaderPin,
    ) -> (Self, tokio::sync::watch::Receiver<bool>) {
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        (
            Self {
                runtime,
                bucket,
                pin: Some(pin),
                done: Some(done_tx),
                incarnation: node_local::Incarnation::now(),
            },
            done_rx,
        )
    }

    fn take(mut self) -> ReaderPin {
        let pin = self.pin.take().expect("pin guard taken once");
        if let Some(done) = self.done.take() {
            // Receiver is immediately replaced by PinKeeper's done handle.
            let _ = done.send(true);
        }
        pin
    }

    async fn release(mut self) {
        if let Some(pin) = self.pin.take() {
            pin.release_best_effort(&*self.bucket).await;
        }
        if let Some(done) = self.done.take() {
            // Receiver may already be dropped if no caller awaits it.
            let _ = done.send(true);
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
            let done = self.done.take();
            drop(self.runtime.spawn(async move {
                pin.release_best_effort(&*bucket).await;
                if let Some(done) = done {
                    // Receiver may already be dropped if no caller awaits it.
                    let _ = done.send(true);
                }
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
    if cladefs_core::bucket::is_forgotten_on(&daemon.host, cell)
        || tenant.is_some_and(|tenant| {
            cladefs_core::bucket::is_forgotten_on(&daemon.host, CellId { tenant, id: 0 })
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
