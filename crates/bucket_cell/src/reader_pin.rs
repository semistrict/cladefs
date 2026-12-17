// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: expiring per-reader GC pins (`<C>refs/<at>/reader-pins/<run>`, board 16957).
//!
//! A read-only open of a cell's latest uploaded bucket state does not take or modify the cell's
//! head. Instead, it creates a disjoint pin object under `<C>refs/<at>/reader-pins/<run>`,
//! refreshes it periodically while the open stays alive, and deletes it on close.
//!
//! The lifetime is in the key, defaulting to ten minutes. A fresh pin keeps the
//! cell's state at `at` (and the cell's head/state if the cell was deleted). Once a pin goes
//! unrefreshed past its lifetime, the collector deletes the stale pin. A later pass can
//! reclaim the cut once a delimiter listing confirms no other reference has taken over.

#[cfg(feature = "full")]
use crate::Error;
#[cfg(feature = "full")]
use crate::bucket::{self, Created, Refused, Updated, Version};
use crate::bucket::{Bucket, Meta};
use crate::layout::PinKey;
#[cfg(feature = "full")]
use crate::layout::{self, CellId, Reference};
use std::time::Duration;

/// Legacy and default reader timeout.
pub const DEFAULT_SECONDS: u32 = 600;

/// One timeout drives both GC and the local renewal deadline.
#[derive(Clone, Copy, Debug)]
pub struct Timeout(std::num::NonZeroU32);

impl Timeout {
    pub fn required_storage(self) -> u32 {
        if self.0.get() == DEFAULT_SECONDS {
            crate::layout::STORAGE_READER_PINS
        } else {
            crate::layout::STORAGE_PINNED_VERSIONS
        }
    }

    /// Leave at least one full second for a bucket that rounds modification
    /// timestamps down to whole seconds, within the ten percent safety margin.
    pub fn seconds(seconds: u32) -> Option<Self> {
        std::num::NonZeroU32::new(seconds).filter(|s| s.get() >= 10).map(Self)
    }

    pub fn refresh(self) -> Duration {
        Duration::from_millis(self.millis() / 3)
    }

    pub fn live_ms(self) -> u64 {
        self.millis() * 9 / 10
    }

    fn millis(self) -> u64 {
        u64::from(self.0.get()) * 1000
    }
}

impl Default for Timeout {
    fn default() -> Self {
        Self::seconds(DEFAULT_SECONDS).expect("positive default")
    }
}

/// How long, in milliseconds by the bucket's clock, a reader pin stands unrefreshed before the
/// collector considers it stale and reaps it (10 minutes, matching `mirror::PIN_STALE`).
pub const PIN_STALE: u64 = DEFAULT_SECONDS as u64 * 1000;

/// Safety margin subtracted from [`PIN_STALE`] for the reader's local monotonic lease deadline
/// (1 minute, bounding clock-rate skew and in-flight refresh RPC latency between the reader host
/// and the bucket/collector).
pub const PIN_MARGIN: Duration = Duration::from_secs(60);

/// Maximum duration, in milliseconds by the reader host's monotonic clock from the start of the
/// last confirmed pin write (`acquire` or `refresh`), during which the reader considers its pin
/// live and may refresh it (9 minutes). Once elapsed, the reader halts (`ESTALE`) and stops
/// refreshing so it can never resurrect a pin the collector has already decided to reap
/// (review 1006 #5606).
pub const PIN_LIVE_MS: u64 = PIN_STALE - 60 * 1000;

/// [`PIN_LIVE_MS`] as a [`Duration`].
pub const PIN_LIVE: Duration = Duration::from_millis(PIN_LIVE_MS);

/// How often a live read-only open refreshes its pin by the host's monotonic clock (~3m20s,
/// giving two scheduled renewal opportunities plus transient retries within [`PIN_LIVE`]).
pub const PIN_REFRESH: Duration = Duration::from_millis(PIN_STALE / 3);

/// Only a renewable reader pin can expire. Use its own timeout on the bucket clock.
pub fn stale(bucket: &impl Bucket, meta: &Meta) -> bool {
    stale_at(bucket.now(), meta)
}

/// A listing may take longer than a lease. Judge every page against the
/// time before requesting the first page, never the time of delivery.
pub(crate) fn stale_at(cutoff: u64, meta: &Meta) -> bool {
    match crate::layout::pin_key(&meta.key) {
        Some((_, _, PinKey::Reader(seconds))) => {
            meta.modified.saturating_add(u64::from(seconds) * 1000) < cutoff
        }
        _ => false,
    }
}

/// An active expiring GC pin held by one read-only open of a cell at segment `at`.
#[cfg(feature = "full")]
#[derive(Clone, Debug)]
pub struct ReaderPin {
    cell: CellId,
    at: u64,
    key: String,
    bytes: Vec<u8>,
    version: Version,
}

#[cfg(feature = "full")]
impl ReaderPin {
    /// Creates a disjoint expiring GC pin keeping `cell`'s state at `at` alive in `bucket`.
    ///
    /// Fails with [`Error::FormatGated`] (`ENOTSUP`) if `cell`'s bucket has not yet ratcheted to
    /// [`layout::STORAGE_READER_PINS`], so older collectors never encounter un-reapable pins.
    pub async fn acquire(bucket: &impl Bucket, cell: CellId, at: u64) -> Result<Self, Error> {
        Self::acquire_with_timeout(bucket, cell, at, Timeout::default()).await
    }

    pub async fn acquire_with_timeout(
        bucket: &impl Bucket,
        cell: CellId,
        at: u64,
        timeout: Timeout,
    ) -> Result<Self, Error> {
        let storage = bucket.storage_for(cell).await?;
        let seconds = timeout.0.get();
        let needed = timeout.required_storage();
        if storage < needed {
            return Err(Error::FormatGated { family: "storage", needed, gated: storage });
        }
        let format = layout::format_for_storage(storage);
        for _ in 0..4 {
            #[cfg(feature = "full")]
            crate::buggify::maybe_yield("reader_pin::acquire").await;
            let run = bucket.random_u64();
            let key = if seconds == DEFAULT_SECONDS {
                layout::reader_pin(cell, at, run)
            } else {
                layout::timed_reader_pin(cell, at, run, seconds)
            };
            let bytes = layout::encode(&Reference::of_format(run, format));
            if let Created::Created(version) = bucket::create(bucket, &key, bytes.clone()).await? {
                #[cfg(feature = "full")]
                crate::buggify::probe("reader_pin_acquired");
                return Ok(Self { cell, at, key, bytes, version });
            }
        }
        Err(Error::Read(format!("{cell}: failed to allocate unique reader pin at {at:x}")))
    }

    /// The cell this pin belongs to.
    pub fn cell(&self) -> CellId {
        self.cell
    }

    /// The segment number pinned by this pin.
    pub fn at(&self) -> u64 {
        self.at
    }

    /// The bucket key of this pin object.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Refreshes the pin's modification time via conditional `PutMode::Update`.
    ///
    /// Returns `Ok(true)` if renewed, or `Ok(false)` if the pin was already reaped (e.g. after an
    /// outage longer than [`PIN_STALE`]) or overwritten.
    pub async fn refresh(&mut self, bucket: &impl Bucket) -> Result<bool, Refused> {
        #[cfg(feature = "full")]
        crate::buggify::maybe_yield("reader_pin::refresh").await;
        match bucket::update(bucket, &self.key, self.bytes.clone(), &self.version).await? {
            Updated::Updated(version) => {
                #[cfg(feature = "full")]
                crate::buggify::probe("reader_pin_refreshed");
                self.version = version;
                Ok(true)
            }
            Updated::Changed => {
                #[cfg(feature = "full")]
                crate::buggify::probe("reader_pin_reaped");
                Ok(false)
            }
        }
    }

    /// Unconditionally deletes this open's own pin object. Safe even if it lands late because
    /// every open draws a fresh random run ID.
    pub async fn release(self, bucket: &impl Bucket) -> Result<(), Refused> {
        #[cfg(feature = "full")]
        crate::buggify::maybe_yield("reader_pin::release").await;
        let res = bucket::delete(bucket, &self.key).await;
        #[cfg(feature = "full")]
        if res.is_ok() {
            crate::buggify::probe("reader_pin_released");
        }
        res
    }
}
