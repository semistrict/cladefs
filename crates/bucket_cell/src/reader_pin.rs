// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: expiring per-reader GC pins (`<C>refs/<at>/reader-pins/<run>`, board 16957).
//!
//! A read-only open of a cell's latest uploaded bucket state does not take or modify the cell's
//! head. Instead, it creates a disjoint pin object under `<C>refs/<at>/reader-pins/<run>`,
//! refreshes it periodically while the open stays alive, and deletes it on close.
//!
//! While a pin is fresh (`meta.modified + PIN_STALE >= bucket.now()`), the collector keeps the
//! cell's state at `at` (and the cell's head/state if the cell was deleted). Once a pin goes
//! unrefreshed past [`PIN_STALE`] (e.g. after a reader host crashes), the collector stops keeping
//! `at` on its behalf and deletes the stale pin.

#[cfg(any(feature = "full", feature = "wasm-client"))]
use crate::Error;
#[cfg(any(feature = "full", feature = "wasm-client"))]
use crate::bucket::{self, Created, Refused, Updated, Version};
use crate::bucket::{Bucket, Meta};
#[cfg(any(feature = "full", feature = "wasm-client"))]
use crate::layout::{self, CellId, Reference};
use std::time::Duration;

/// How long, in milliseconds by the bucket's clock, a reader pin stands unrefreshed before the
/// collector considers it stale and reaps it (10 minutes, matching `mirror::PIN_STALE`).
pub const PIN_STALE: u64 = 10 * 60 * 1000;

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

/// Whether the reader pin listed in `meta` has gone unrefreshed past [`PIN_STALE`] by `bucket`'s
/// clock.
pub fn stale(bucket: &impl Bucket, meta: &Meta) -> bool {
    meta.modified.saturating_add(PIN_STALE) < bucket.now()
}

#[cfg(any(feature = "full", feature = "wasm-client"))]
fn pin_run(bucket: &impl Bucket) -> u64 {
    #[cfg(feature = "testing")]
    fail::fail_point!("reader_pin::same_key", |_| 42);
    bucket.random_u64()
}

/// The outstanding cleanup obligation of one read-only open. The caller
/// retains this across acquisition, verification and withdrawal, so dropping
/// any of those futures cannot lose the identity of a possible keeper.
#[cfg(any(feature = "full", feature = "wasm-client"))]
#[derive(Default)]
pub struct Publication(Progress);

#[cfg(any(feature = "full", feature = "wasm-client"))]
#[derive(Default)]
enum Progress {
    #[default]
    Unsent,
    Sent {
        key: String,
        bytes: Vec<u8>,
    },
    Confirmed(ReaderPin),
}

#[cfg(any(feature = "full", feature = "wasm-client"))]
impl Publication {
    pub fn pending(&self) -> bool {
        !matches!(self.0, Progress::Unsent)
    }

    /// Try once per publication. Even an error can leave a PUT to withdraw.
    pub async fn acquire(
        &mut self,
        bucket: &impl Bucket,
        cell: CellId,
        at: u64,
    ) -> Result<(), Error> {
        assert!(!self.pending(), "reader pin already sent");
        let storage = bucket.storage_for(cell).await?;
        if storage < layout::STORAGE_READER_PINS {
            return Err(Error::FormatGated {
                family: "storage",
                needed: layout::STORAGE_READER_PINS,
                gated: storage,
            });
        }
        let format = layout::format_for_storage(storage);
        for _ in 0..4 {
            #[cfg(feature = "full")]
            crate::buggify::maybe_yield("reader_pin::acquire").await;
            let run = pin_run(bucket);
            let key = layout::reader_pin(cell, at, run);
            // The key can collide. Its owner must independently identify
            // this attempt to both create and withdrawal (board 18123).
            let owner = bucket.random_u64();
            let bytes = layout::encode(&Reference::of_format(owner, format));
            self.0 = Progress::Sent { key: key.clone(), bytes: bytes.clone() };
            #[cfg(feature = "testing")]
            failpoint!("reader_pin::before_create");
            if let Created::Created(version) = bucket::create(bucket, &key, bytes.clone()).await? {
                #[cfg(feature = "full")]
                {
                    failpoint!("reader_pin::unanswered");
                    crate::buggify::probe("reader_pin_acquired");
                }
                self.0 = Progress::Confirmed(ReaderPin { cell, at, key, bytes, version });
                return Ok(());
            }
            // A different object owns this key. Never withdraw it.
            self.0 = Progress::Unsent;
        }
        Err(Error::Read(format!("{cell}: failed to allocate unique reader pin at {at:x}")))
    }

    /// Take over refresh and release after verification succeeds.
    pub fn into_pin(self) -> ReaderPin {
        let Progress::Confirmed(pin) = self.0 else { panic!("reader pin not confirmed") };
        pin
    }

    /// An unanswered create may have landed. Use the same identity check as
    /// bucket::create before withdrawing it. GC owns a later landing (PIN_STALE).
    pub async fn withdraw(&self, bucket: &impl Bucket) -> Result<(), Refused> {
        match &self.0 {
            Progress::Unsent => Ok(()),
            Progress::Sent { key, bytes } => {
                if bucket::get(bucket, key).await?.is_some_and(|object| object.bytes == *bytes) {
                    bucket::delete(bucket, key).await?;
                }
                Ok(())
            }
            Progress::Confirmed(pin) => pin.delete(bucket).await,
        }
    }
}

/// An active expiring GC pin held by one read-only open of a cell at segment `at`.
#[cfg(any(feature = "full", feature = "wasm-client"))]
#[derive(Clone, Debug)]
pub struct ReaderPin {
    cell: CellId,
    at: u64,
    key: String,
    bytes: Vec<u8>,
    version: Version,
}

#[cfg(any(feature = "full", feature = "wasm-client"))]
impl ReaderPin {
    /// Creates a disjoint expiring GC pin keeping `cell`'s state at `at` alive in `bucket`.
    ///
    /// Fails with [`Error::FormatGated`] (`ENOTSUP`) if `cell`'s bucket has not yet ratcheted to
    /// [`layout::STORAGE_READER_PINS`], so older collectors never encounter un-reapable pins.
    pub async fn acquire(bucket: &impl Bucket, cell: CellId, at: u64) -> Result<Self, Error> {
        let mut publication = Publication::default();
        publication.acquire(bucket, cell, at).await?;
        Ok(publication.into_pin())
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
        self.delete(bucket).await
    }

    async fn delete(&self, bucket: &impl Bucket) -> Result<(), Refused> {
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
