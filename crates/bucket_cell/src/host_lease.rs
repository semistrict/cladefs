// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Challenger-writes per-host leases in object storage (`hosts/<id>/{ping,pong}`, storage 15,
//! bucket layout 47; model-checked by `spec_models::host_lease`).
//!
//! Persistent cells record the per-process lease ID of the extent daemon holding them open in
//! [`layout::Record::open_host`], and clear it to `None` on clean close after all durable commits
//! are uploaded. For cleanly closed cells, callers see `open_host == None` immediately with zero
//! lease traffic.
//!
//! When a cell's `<C>head` still names `open_host = Some(host)` (either actively open or left
//! behind by a crashed daemon), a challenger checks liveness without requiring hosts to emit
//! steady-state heartbeat PUTs:
//! - In steady state, each daemon polls `HEAD hosts/<id>/ping` (0 body bytes, **0 PUTs**) on each
//!   bucket it has open (~every [`DEFAULT_POLL`]). When nobody is checking, it sees 404 or an
//!   unchanged ETag.
//! - To check `host`, a challenger atomically creates or increments `hosts/<host>/ping`'s
//!   `(generation, seq)` via CAS (`checked_add(1)` on `seq`, fresh random non-zero `generation`
//!   when created from absent so GC reaping never confuses a recreated `seq = 1` with an older
//!   challenge or stale `pong`), then polls `hosts/<host>/pong` with bounded reads until either
//!   `pong.generation == generation && pong.seq >= seq` ([`HostStatus::Alive`], carrying the
//!   host's currently open `(cell, epoch)` set in that bucket) or the bounded wait deadline
//!   elapses ([`HostStatus::TimedOut`], or an error if the challenger could not read the bucket).
//!
//! An online `sweep-storage` names itself in `open_host` too while it takes a cell, by an ID it
//! polls no `ping` of: a later sweep that finds it there waits it out as it does a crashed host's.

use crate::Error;
use crate::bucket::{self, Bucket, Meta};
#[cfg(feature = "full")]
use crate::bucket::{ByteRange, Created, Updated, Version};
use crate::layout::{self, CellId, Head};
use formats::TypeFingerprint;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

/// First bucket layout version carrying host lease objects (`storage` 15).
pub const MIN_FORMAT: u32 = 47;

/// Maximum serialized byte length of a `LeasePing` or `LeasePong` object read from an untrusted
/// bucket before bincode decoding. Enforced BEFORE downloading the body via `HEAD` + bounded
/// `get_range`.
pub const MAX_LEASE_BYTES: usize = 512 << 10;

/// Maximum number of open cell entries a single `LeasePong` may carry; hosts holding more set
/// [`LeasePong::truncated`] so challengers conservatively treat all of that host's cells as open.
pub const MAX_PONG_OPEN_CELLS: usize = 16_384;

/// Default interval between host-side `HEAD hosts/<id>/ping` polls.
pub const DEFAULT_POLL: Duration = Duration::from_secs(5);

/// Minimum safe CLI `--lease-wait` duration (3 × [`DEFAULT_POLL`]) so an unpartitioned daemon
/// polling every [`DEFAULT_POLL`] always has multiple opportunities to answer before timeout.
pub const MIN_LEASE_WAIT: Duration = Duration::from_secs(15);

/// Default challenger wait duration for a host's `pong` before concluding the host is dead or
/// partitioned (well above [`DEFAULT_POLL`] to ride out transient bucket hiccups).
pub const DEFAULT_WAIT: Duration = Duration::from_secs(45);

/// Default interval between challenger `hosts/<id>/pong` polls while waiting.
pub const DEFAULT_CHECK_POLL: Duration = Duration::from_millis(500);

/// Age (in milliseconds by the bucket's clock) after which unmodified `hosts/<id>/{ping,pong}`
/// objects (for hosts with no active `open_host` reference) are reaped by the collector.
pub const STALE_OBJECT_AGE_MS: u64 = 24 * 60 * 60 * 1000;

/// Challenge token `(generation, seq)` uniquely identifying a challenge across GC reaps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Challenge {
    /// Non-zero random generation minted when `hosts/<host>/ping` is created from absent and
    /// preserved across `seq` increments, preventing GC-reaped pings from colliding with older
    /// `Poller` state or stale `pong` objects.
    pub generation: u64,
    /// Strictly positive monotonically increasing challenge sequence number within `generation`.
    pub seq: u64,
}

/// Challenge object stored at `hosts/<host>/ping`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub struct LeasePing {
    /// Bucket layout version (`>= 47`).
    pub format: u32,
    /// Non-zero random generation minted on creation of `hosts/<host>/ping`.
    pub generation: u64,
    /// Strictly positive monotonically increasing challenge sequence number.
    pub seq: u64,
}

impl LeasePing {
    /// Encodes this ping at the bucket layout for `storage`, failing hard (`GateError` / `ENOTSUP`)
    /// if `storage` predates host leases (storage 15 / layout 47).
    pub fn encode_for_storage(&self, storage: u32) -> Result<Vec<u8>, Error> {
        let format = lease_format_for_storage(storage)?;
        self.check()?;
        Ok(layout::encode(&Self { format, generation: self.generation, seq: self.seq }))
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        self.encode_for_storage(formats::gates::CURRENT_STORAGE)
    }

    /// Decodes an untrusted `hosts/<host>/ping` object, validating format version and bounds.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > MAX_LEASE_BYTES {
            return Err(Error::Corrupt(format!(
                "host lease ping too large ({} > {MAX_LEASE_BYTES})",
                bytes.len()
            )));
        }
        let format: u32 = layout::decode(bytes.get(..4).unwrap_or(bytes))?;
        check_lease_format(format)?;
        let ping: Self = layout::decode(bytes)?;
        ping.check()?;
        Ok(ping)
    }

    fn check(&self) -> Result<(), Error> {
        if self.generation == 0 {
            return Err(Error::Corrupt("host lease ping generation must be non-zero".into()));
        }
        if self.seq == 0 {
            return Err(Error::Corrupt("host lease ping seq must be non-zero".into()));
        }
        Ok(())
    }
}

/// One cell currently held open (or in-flight taking / closing-dirty) on a host process.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, TypeFingerprint,
)]
pub struct OpenCellEntry {
    pub cell: CellId,
    pub epoch: u64,
}

/// Response object stored at `hosts/<host>/pong`, written exclusively by host process `host`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub struct LeasePong {
    /// Bucket layout version (`>= 47`).
    pub format: u32,
    /// `LeasePing::generation` observed and answered by this host.
    pub generation: u64,
    /// Highest `LeasePing::seq` within `generation` observed and answered by this host.
    pub seq: u64,
    /// Sorted, deduplicated `(cell, epoch)` pairs currently held open (including in-flight takes
    /// and closing cells with un-uploaded commits) by this host in this bucket.
    pub open: Vec<OpenCellEntry>,
    /// True if the host held more than [`MAX_PONG_OPEN_CELLS`] open cells in this bucket;
    /// challengers must treat every cell of this host as open.
    pub truncated: bool,
}

impl LeasePong {
    /// Constructs a canonical (sorted, deduplicated, bounded) response for `(generation, seq)`.
    pub fn of(generation: u64, seq: u64, mut open: Vec<OpenCellEntry>) -> Self {
        open.sort_unstable();
        open.dedup();
        let truncated = open.len() > MAX_PONG_OPEN_CELLS;
        if truncated {
            open.clear();
        }
        Self { format: layout::FORMAT.current, generation, seq, open, truncated }
    }

    /// Whether this response explicitly lists `cell` as open (at any epoch). Note that
    /// `self.truncated` applies only to cells owned by the responding host, so callers matching
    /// against a host's cells should check `self.truncated || self.contains(cell)`.
    pub fn contains(&self, cell: CellId) -> bool {
        self.open.iter().any(|entry| entry.cell == cell)
    }

    /// Whether this response says a cell owned by the responding host is open (`truncated` or
    /// explicitly listed in `open`).
    pub fn is_open(&self, cell: CellId) -> bool {
        self.truncated || self.contains(cell)
    }

    /// Encodes this pong at the bucket layout for `storage`, failing hard if `storage` predates
    /// host leases (storage 15 / layout 47).
    pub fn encode_for_storage(&self, storage: u32) -> Result<Vec<u8>, Error> {
        let format = lease_format_for_storage(storage)?;
        self.check()?;
        Ok(layout::encode(&Self {
            format,
            generation: self.generation,
            seq: self.seq,
            open: self.open.clone(),
            truncated: self.truncated,
        }))
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        self.encode_for_storage(formats::gates::CURRENT_STORAGE)
    }

    /// Decodes an untrusted `hosts/<host>/pong` object, validating format version, size, sorting,
    /// uniqueness, and epoch bounds.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > MAX_LEASE_BYTES {
            return Err(Error::Corrupt(format!(
                "host lease pong too large ({} > {MAX_LEASE_BYTES})",
                bytes.len()
            )));
        }
        let format: u32 = layout::decode(bytes.get(..4).unwrap_or(bytes))?;
        check_lease_format(format)?;
        let pong: Self = layout::decode(bytes)?;
        pong.check()?;
        Ok(pong)
    }

    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn check(&self) -> Result<(), Error> {
        if self.generation == 0 {
            return Err(Error::Corrupt("host lease pong generation must be non-zero".into()));
        }
        if self.seq == 0 {
            return Err(Error::Corrupt("host lease pong seq must be non-zero".into()));
        }
        if self.open.len() > MAX_PONG_OPEN_CELLS {
            return Err(Error::Corrupt(format!(
                "host lease pong carries {} open cells (max {MAX_PONG_OPEN_CELLS})",
                self.open.len()
            )));
        }
        if self.truncated && !self.open.is_empty() {
            return Err(Error::Corrupt(
                "truncated host lease pong must carry empty open list".into(),
            ));
        }
        for entry in &self.open {
            if entry.epoch == 0 || entry.epoch == Head::FINAL {
                return Err(Error::Corrupt(format!(
                    "host lease pong has invalid epoch {} for cell {}",
                    entry.epoch, entry.cell
                )));
            }
        }
        for pair in self.open.windows(2) {
            if let [a, b] = pair
                && a >= b
            {
                return Err(Error::Corrupt("host lease pong open list not strictly sorted".into()));
            }
        }
        Ok(())
    }
}

fn check_lease_format(format: u32) -> Result<(), Error> {
    if format < MIN_FORMAT {
        return Err(Error::BucketFormat(format));
    }
    layout::FORMAT.check(format).map(drop).map_err(|_| Error::BucketFormat(format))
}

fn lease_format_for_storage(storage: u32) -> Result<u32, Error> {
    let format = layout::format_for_storage(storage)?;
    if format < MIN_FORMAT {
        return Err(Error::Gates(formats::GateError::BelowWriteFloor { gated: storage }));
    }
    Ok(format)
}

/// Outcome of a single bounded non-retrying conditional read of a lease object.
#[cfg(feature = "full")]
enum BoundedRead {
    Missing,
    Unchanged,
    Changed(Meta, Vec<u8>),
}

/// Reads `key` via `HEAD` + bounded `get_range(0..=MAX_LEASE_BYTES)` so an oversized untrusted
/// lease object is rejected BEFORE materializing more than `MAX_LEASE_BYTES + 1` bytes in memory.
/// Single non-retrying attempt (callers apply their own deadline or retry policy).
#[cfg(feature = "full")]
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
async fn read_bounded_once(
    bucket: &impl Bucket,
    key: &str,
    seen_version: Option<&Version>,
) -> Result<BoundedRead, bucket::Error> {
    let meta = match bucket.head(key).await {
        Ok(meta) => meta,
        Err(bucket::Error::NotFound) => return Ok(BoundedRead::Missing),
        Err(err) => return Err(err),
    };
    if seen_version.is_some_and(|v| *v == meta.version) {
        return Ok(BoundedRead::Unchanged);
    }
    let limit = MAX_LEASE_BYTES as u64;
    if meta.size > limit {
        return Err(bucket::Error::Refused(bucket::Refusal::Unreadable));
    }
    let end = limit.saturating_add(1);
    let bytes = match bucket.get_range(key, ByteRange::Bounded(0..end)).await {
        Ok(bytes) => bytes,
        Err(bucket::Error::NotFound) => return Ok(BoundedRead::Missing),
        Err(err) => return Err(err),
    };
    if bytes.len() > MAX_LEASE_BYTES {
        return Err(bucket::Error::Refused(bucket::Refusal::Unreadable));
    }
    Ok(BoundedRead::Changed(meta, bytes))
}

/// Retrying bounded read used by `ping` CAS loop: retries transient `Unavailable` / `Expired`
/// errors while rejecting oversized objects before downloading them.
#[cfg(feature = "full")]
async fn read_bounded_retrying(
    bucket: &impl Bucket,
    key: &str,
) -> Result<Option<(Meta, Vec<u8>)>, Error> {
    let mut attempt = 0u32;
    loop {
        match read_bounded_once(bucket, key, None).await {
            Ok(BoundedRead::Missing) => return Ok(None),
            Ok(BoundedRead::Changed(meta, bytes)) => return Ok(Some((meta, bytes))),
            Ok(BoundedRead::Unchanged) => unreachable!("seen_version is None"),
            Err(bucket::Error::Refused(bucket::Refusal::Unreadable)) => {
                return Err(Error::Corrupt(format!(
                    "{key}: host lease object exceeds {MAX_LEASE_BYTES} bytes"
                )));
            }
            Err(bucket::Error::Refused(refusal)) => {
                return Err(bucket::Refused::of(key, refusal).into());
            }
            Err(bucket::Error::Unavailable | bucket::Error::Expired) => {
                attempt = attempt.saturating_add(1);
                bucket.pause(attempt).await;
            }
            Err(err) => return Err(Error::Read(format!("{key}: {err}"))),
        }
    }
}

/// Returns `true` if `bucket` contains at least one host whose existing `hosts/<id>/{ping,pong}`
/// objects are ALL older than [`STALE_OBJECT_AGE_MS`] (so GC should collect `active_open_hosts`
/// and call [`reap_stale`]). In the common case where no stale lease objects exist, this costs
/// only one `LIST hosts/` and avoids scanning cell heads (review #2016 #7815).
pub async fn has_stale_candidates(bucket: &impl Bucket) -> Result<bool, Error> {
    let listed = bucket::list(bucket, layout::host_leases()).await?;
    let now = bucket.now();
    let mut by_host: BTreeMap<u64, (Option<Meta>, Option<Meta>)> = BTreeMap::new();
    for meta in listed {
        match layout::kind(&meta.key) {
            layout::Kind::HostLeasePing { host } => {
                by_host.entry(host).or_default().0 = Some(meta);
            }
            layout::Kind::HostLeasePong { host } => {
                by_host.entry(host).or_default().1 = Some(meta);
            }
            _ => {}
        }
    }
    let is_stale = |meta: &Meta| meta.modified.saturating_add(STALE_OBJECT_AGE_MS) < now;
    Ok(by_host.into_values().any(|(ping_meta, pong_meta)| {
        (ping_meta.is_some() || pong_meta.is_some())
            && ping_meta.as_ref().is_none_or(is_stale)
            && pong_meta.as_ref().is_none_or(is_stale)
    }))
}

/// Deletes unmodified `hosts/<id>/{ping,pong}` objects in `bucket` older than
/// [`STALE_OBJECT_AGE_MS`] by `bucket`'s clock, skipping any host still referenced by
/// `active_open_hosts` and only reaping a host's lease pair when ALL of its existing lease objects
/// are stale (re-checked via `HEAD` before deleting so stale listing metadata never removes a
/// concurrently refreshed lease). Returns how many stale objects were deleted.
pub async fn reap_stale(
    bucket: &impl Bucket,
    active_open_hosts: &BTreeSet<u64>,
) -> Result<u64, Error> {
    let listed = bucket::list(bucket, layout::host_leases()).await?;
    let now = bucket.now();
    // Group (ping, pong) by host ID so we never partially reap only `ping` while `pong` is fresh.
    let mut by_host: BTreeMap<u64, (Option<Meta>, Option<Meta>)> = BTreeMap::new();
    for meta in listed {
        match layout::kind(&meta.key) {
            layout::Kind::HostLeasePing { host } => {
                by_host.entry(host).or_default().0 = Some(meta);
            }
            layout::Kind::HostLeasePong { host } => {
                by_host.entry(host).or_default().1 = Some(meta);
            }
            _ => {}
        }
    }
    let is_stale =
        |meta: &Meta, now_ms: u64| meta.modified.saturating_add(STALE_OBJECT_AGE_MS) < now_ms;
    let mut reaped = 0u64;
    for (host, (ping_meta, pong_meta)) in by_host {
        if active_open_hosts.contains(&host) {
            #[cfg(feature = "full")]
            crate::buggify::probe("host_lease_reap_skipped_active");
            continue;
        }
        // Only reap when every existing object for this host is stale in the listing.
        if ping_meta.as_ref().is_some_and(|m| !is_stale(m, now))
            || pong_meta.as_ref().is_some_and(|m| !is_stale(m, now))
        {
            continue;
        }
        // Re-verify via `HEAD` before deleting so a concurrent refresh since listing is not
        // deleted; delete `pong` first, then `ping`.
        let mut fresh_now = bucket.now();
        let mut verified_keys: Vec<String> = Vec::new();
        let mut refreshed = false;
        for meta in [pong_meta, ping_meta].into_iter().flatten() {
            match bucket.head(&meta.key).await {
                Ok(live) => {
                    fresh_now = bucket.now().max(fresh_now);
                    if !is_stale(&live, fresh_now) {
                        refreshed = true;
                        break;
                    }
                    verified_keys.push(meta.key);
                }
                Err(bucket::Error::NotFound) => {}
                Err(bucket::Error::Refused(refusal)) => {
                    return Err(bucket::Refused::of(&meta.key, refusal).into());
                }
                Err(err) => return Err(Error::Read(format!("{}: {err}", meta.key))),
            }
        }
        if refreshed {
            continue;
        }
        for key in verified_keys {
            match bucket.delete(&key).await {
                Ok(()) | Err(bucket::Error::NotFound) => {
                    #[cfg(feature = "full")]
                    crate::buggify::probe("host_lease_reaped");
                    reaped += 1;
                }
                Err(bucket::Error::Refused(refusal)) => {
                    return Err(bucket::Refused::of(&key, refusal).into());
                }
                Err(err) => return Err(Error::Read(format!("{key}: {err}"))),
            }
        }
    }
    Ok(reaped)
}

/// Result of a challenger's liveness check against `host` ([`check`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostStatus {
    /// Host responded with `pong.generation == challenge.generation && pong.seq >= challenge.seq`.
    Alive(LeasePong),
    /// Host did not respond before the wait deadline elapsed (crashed or partitioned) while the
    /// challenger was able to observe the bucket cleanly.
    TimedOut,
}

impl HostStatus {
    /// Whether a cell owned by this host is reported open by a live host.
    pub fn is_open(&self, cell: CellId) -> bool {
        matches!(self, Self::Alive(pong) if pong.is_open(cell))
    }
}

/// Atomically bumps `hosts/<host>/ping`'s sequence number by 1 (creating it with a fresh random
/// non-zero `generation` and `seq = 1` if absent) and returns the [`Challenge`] `(generation, seq)`
/// that `hosts/<host>/pong` must reach.
#[cfg(feature = "full")]
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub async fn ping(bucket: &impl Bucket, host: u64) -> Result<Challenge, Error> {
    if host == 0 {
        return Err(Error::Corrupt("host lease ID must be non-zero".into()));
    }
    let key = layout::host_lease_ping(host);
    let storage = bucket.ratchet().storage();
    let format = lease_format_for_storage(storage)?;
    loop {
        match read_bounded_retrying(bucket, &key).await? {
            None => {
                let generation = bucket.random_u64() | 1;
                let bytes = LeasePing { format, generation, seq: 1 }.encode_for_storage(storage)?;
                match bucket::create(bucket, &key, bytes).await? {
                    Created::Created(_) => return Ok(Challenge { generation, seq: 1 }),
                    Created::Exists(_) => {}
                }
            }
            Some((meta, raw)) => {
                let current = LeasePing::decode(&raw)?;
                let next_seq = current.seq.checked_add(1).ok_or_else(|| {
                    Error::Corrupt(format!("{key}: host lease ping seq exhausted"))
                })?;
                let bytes = LeasePing { format, generation: current.generation, seq: next_seq }
                    .encode_for_storage(storage)?;
                match bucket::update(bucket, &key, bytes, &meta.version).await? {
                    Updated::Updated(_) => {
                        return Ok(Challenge { generation: current.generation, seq: next_seq });
                    }
                    Updated::Changed => {}
                }
            }
        }
    }
}

/// Sends a fresh challenge to `host` in `bucket` and waits up to `wait` (polling `pong` every
/// `poll_interval`) for `host` to answer with `pong.generation == challenge.generation &&
/// pong.seq >= challenge.seq`.
#[cfg(feature = "full")]
pub async fn check(
    bucket: &impl Bucket,
    host: u64,
    wait: Duration,
    poll_interval: Duration,
) -> Result<HostStatus, Error> {
    let challenge = ping(bucket, host).await?;
    wait_for_pong(bucket, host, challenge, wait, poll_interval).await
}

/// Per-request upper bound on a single challenger read inside [`wait_for_pong`]. Giving each read
/// its own bounded timeout avoids spuriously aborting a sweep whenever a normal ~30 ms `HEAD`
/// happens to span the overall `wait` deadline (review #2016 #7814).
#[cfg(feature = "full")]
const CHECK_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Waits up to `wait` for `hosts/<host>/pong` to reach `challenge` (`generation == challenge.generation`
/// and `seq >= challenge.seq`).
///
/// Every read is bounded by [`CHECK_READ_TIMEOUT`] (clamped to `wait`) and by [`MAX_LEASE_BYTES`]
/// (`HEAD` + bounded `get_range`). Before returning [`HostStatus::TimedOut`], verifies that
/// `hosts/<host>/ping` still exists with `challenge.generation` so a concurrent GC reap of `ping`
/// mid-challenge is reported as inconclusive rather than fencing a live host (review #2016 #7815).
/// Returns `Err(Error::Read(_))` if the challenger could not cleanly observe the lease.
#[cfg(feature = "full")]
pub async fn wait_for_pong(
    bucket: &impl Bucket,
    host: u64,
    challenge: Challenge,
    wait: Duration,
    poll_interval: Duration,
) -> Result<HostStatus, Error> {
    let pong_key = layout::host_lease_pong(host);
    let ping_key = layout::host_lease_ping(host);
    let deadline = tokio::time::Instant::now() + wait;
    let read_budget = wait.clamp(Duration::from_millis(50), CHECK_READ_TIMEOUT);
    let mut seen_version: Option<Version> = None;

    let final_ok = loop {
        let before = tokio::time::Instant::now();
        let is_final = before >= deadline;
        let read_result: Result<(), String> = match tokio::time::timeout(
            read_budget,
            read_bounded_once(bucket, &pong_key, seen_version.as_ref()),
        )
        .await
        {
            Ok(Ok(BoundedRead::Changed(meta, bytes))) => {
                let pong = LeasePong::decode(&bytes)?;
                seen_version = Some(meta.version);
                if pong.generation == challenge.generation && pong.seq >= challenge.seq {
                    crate::buggify::probe("host_lease_check_alive");
                    return Ok(HostStatus::Alive(pong));
                }
                Ok(())
            }
            Ok(Ok(BoundedRead::Unchanged | BoundedRead::Missing)) => Ok(()),
            Ok(Err(bucket::Error::Refused(bucket::Refusal::Unreadable))) => {
                return Err(Error::Corrupt(format!(
                    "{pong_key}: host lease pong exceeds {MAX_LEASE_BYTES} bytes"
                )));
            }
            Ok(Err(bucket::Error::Refused(refusal))) => {
                return Err(bucket::Refused::of(&pong_key, refusal).into());
            }
            Ok(Err(err)) => Err(err.to_string()),
            Err(_elapsed) => Err("read timed out".to_owned()),
        };
        let after = tokio::time::Instant::now();
        if is_final || (after >= deadline && read_result.is_ok()) {
            break read_result;
        }
        if after >= deadline {
            continue;
        }
        let sleep_for = poll_interval.min(deadline.saturating_duration_since(after));
        tokio::time::sleep(sleep_for).await;
    };

    if let Err(err) = final_ok {
        return Err(Error::Read(format!(
            "{pong_key}: could not observe host lease before deadline ({err})"
        )));
    }

    // Verify `hosts/<host>/ping` still exists with `challenge.generation` before concluding
    // `TimedOut`: if GC reaped `ping` mid-challenge, the host never saw it (review #2016 #7815).
    match tokio::time::timeout(read_budget, read_bounded_once(bucket, &ping_key, None)).await {
        Ok(Ok(BoundedRead::Changed(_, bytes))) => {
            let ping = LeasePing::decode(&bytes)?;
            if ping.generation != challenge.generation {
                return Err(Error::Read(format!(
                    "{ping_key}: host lease ping generation changed during check"
                )));
            }
            crate::buggify::probe("host_lease_check_timed_out");
            Ok(HostStatus::TimedOut)
        }
        Ok(Ok(BoundedRead::Missing)) => Err(Error::Read(format!(
            "{ping_key}: host lease ping disappeared during check (reaped concurrently)"
        ))),
        Ok(Ok(BoundedRead::Unchanged)) => unreachable!("seen_version is None"),
        Ok(Err(bucket::Error::Refused(bucket::Refusal::Unreadable))) => Err(Error::Corrupt(
            format!("{ping_key}: host lease ping exceeds {MAX_LEASE_BYTES} bytes"),
        )),
        Ok(Err(bucket::Error::Refused(refusal))) => {
            Err(bucket::Refused::of(&ping_key, refusal).into())
        }
        Ok(Err(err)) => Err(Error::Read(format!(
            "{ping_key}: could not verify host lease ping before timeout: {err}"
        ))),
        Err(_elapsed) => Err(Error::Read(format!(
            "{ping_key}: timed out verifying host lease ping before timeout"
        ))),
    }
}

/// Host-side conditional poller for `hosts/<host>/ping`.
///
/// In steady state performs a single `HEAD hosts/<host>/ping` per poll tick (0 body bytes, 0 PUTs).
/// Writes `hosts/<host>/pong` only when a challenger publishes a new `(generation, seq)`.
#[cfg(feature = "full")]
#[derive(Clone, Debug)]
pub struct Poller {
    host: u64,
    ping_version: Option<Version>,
    /// Last known version of `hosts/<host>/pong` (`None`: not probed yet, `Some(None)`: absent,
    /// `Some(Some(v))`: exists at `v`) so pong writes use conditional `Create`/`Update(v)` and a
    /// delayed hedged PUT can never overwrite a newer pong (review #2137 #8619).
    pong_version: Option<Option<Version>>,
    last_acked: Option<Challenge>,
}

/// Per-request upper bound on `HEAD`+`GET hosts/<host>/ping` inside [`Poller::poll_once`] so a
/// hung read cancels and retries well inside [`MIN_LEASE_WAIT`] (15 s) even from the worst-case
/// [`DEFAULT_POLL`] (5 s) phase (`5 + 4 + 0.2 + 1 = 10.2 s < 15 s`; review #2133 #8585).
#[cfg(feature = "full")]
const POLL_READ_TIMEOUT: Duration = Duration::from_secs(4);

/// Delay before firing a hedged parallel `PUT hosts/<host>/pong` if the first attempt has not
/// returned yet: normal S3/R2 PUTs finish in tens of milliseconds (zero hedging), while a single
/// hung `PUT` gets a fresh parallel attempt at `+4 s` and answers well within [`MIN_LEASE_WAIT`]
/// (15 s) without prematurely cancelling an in-flight `ZOMBIE_HOLD` (8 s) write (review #2133
/// #8585).
#[cfg(feature = "full")]
const POLL_WRITE_HEDGE: Duration = Duration::from_secs(4);

/// Total upper bound on `PUT hosts/<host>/pong` (including any hedged retry) inside
/// [`Poller::poll_once`]. Exceeds `ZOMBIE_HOLD` (8 s) so a simulated pre-write hold completes.
#[cfg(feature = "full")]
const POLL_WRITE_TIMEOUT: Duration = Duration::from_secs(9);

#[cfg(feature = "full")]
impl Poller {
    pub fn new(host: u64) -> Self {
        debug_assert_ne!(host, 0, "host lease ID must be non-zero");
        Self { host, ping_version: None, pong_version: None, last_acked: None }
    }

    pub fn host(&self) -> u64 {
        self.host
    }

    pub fn last_acked(&self) -> Option<Challenge> {
        self.last_acked
    }

    /// Performs one bounded poll of `hosts/<host>/ping` in `bucket`.
    ///
    /// Bounds `HEAD`+`GET` by [`POLL_READ_TIMEOUT`] (4 s) and hedges `PUT pong` at
    /// [`POLL_WRITE_HEDGE`] (4 s) within [`POLL_WRITE_TIMEOUT`] (9 s) so any single hung read or
    /// write still answers within [`MIN_LEASE_WAIT`] (15 s) while surviving `ZOMBIE_HOLD` (8 s).
    ///
    /// Returns `Ok(true)` if a new challenge was answered with a `pong` write, `Ok(false)` if no
    /// new challenge was present (404 / unchanged ETag / already acked, or bucket is below storage
    /// 15).
    pub async fn poll_once<B: Bucket>(
        &mut self,
        bucket: &B,
        open_cells: impl FnOnce() -> Vec<OpenCellEntry>,
    ) -> Result<bool, Error> {
        let storage = bucket.ratchet().storage();
        if layout::format_for_storage(storage).is_ok_and(|f| f < MIN_FORMAT) {
            return Ok(false);
        }
        let ping_key = layout::host_lease_ping(self.host);
        let (meta, raw) = match tokio::time::timeout(
            POLL_READ_TIMEOUT,
            read_bounded_once(bucket, &ping_key, self.ping_version.as_ref()),
        )
        .await
        {
            Ok(Ok(BoundedRead::Changed(meta, bytes))) => (meta, bytes),
            Ok(Ok(BoundedRead::Unchanged)) => return Ok(false),
            Ok(Ok(BoundedRead::Missing)) => {
                self.ping_version = None;
                return Ok(false);
            }
            Ok(Err(bucket::Error::Refused(bucket::Refusal::Unreadable))) => {
                return Err(Error::Corrupt(format!(
                    "{ping_key}: host lease ping exceeds {MAX_LEASE_BYTES} bytes"
                )));
            }
            Ok(Err(bucket::Error::Refused(refusal))) => {
                return Err(bucket::Refused::of(&ping_key, refusal).into());
            }
            Ok(Err(err)) => return Err(Error::Read(format!("{ping_key}: {err}"))),
            Err(_elapsed) => {
                return Err(Error::Read(format!("{ping_key}: host lease ping read timed out")));
            }
        };
        let ping = LeasePing::decode(&raw)?;
        let already_acked = self
            .last_acked
            .is_some_and(|acked| acked.generation == ping.generation && ping.seq <= acked.seq);
        if already_acked {
            self.ping_version = Some(meta.version);
            return Ok(false);
        }
        let pong = LeasePong::of(ping.generation, ping.seq, open_cells());
        let bytes: bytes::Bytes = pong.encode_for_storage(storage)?.into();
        let pong_key = layout::host_lease_pong(self.host);
        // Publish `pong` conditionally (`Create` or `Update(prior_version)`) so a delayed hedged
        // PUT can never overwrite a newer pong written for a later challenge (review #2137 #8619).
        let write_deadline = tokio::time::Instant::now() + POLL_WRITE_TIMEOUT;
        for _attempt in 0..3 {
            let now = tokio::time::Instant::now();
            let remaining = write_deadline.saturating_duration_since(now);
            if remaining.is_zero() {
                return Err(Error::Read(format!("{pong_key}: host lease pong write timed out")));
            }
            if self.pong_version.is_none() {
                match tokio::time::timeout(remaining.min(POLL_READ_TIMEOUT), bucket.head(&pong_key))
                    .await
                {
                    Ok(Ok(pong_meta)) => self.pong_version = Some(Some(pong_meta.version)),
                    Ok(Err(bucket::Error::NotFound)) => self.pong_version = Some(None),
                    Ok(Err(bucket::Error::Refused(refusal))) => {
                        return Err(bucket::Refused::of(&pong_key, refusal).into());
                    }
                    Ok(Err(err)) => return Err(Error::Read(format!("{pong_key}: {err}"))),
                    Err(_elapsed) => {
                        return Err(Error::Read(format!(
                            "{pong_key}: host lease pong head timed out"
                        )));
                    }
                }
            }
            let mode = match &self.pong_version {
                Some(Some(version)) => bucket::PutMode::Update(version.clone()),
                _ => bucket::PutMode::Create,
            };
            let now = tokio::time::Instant::now();
            let remaining = write_deadline.saturating_duration_since(now);
            if remaining.is_zero() {
                return Err(Error::Read(format!("{pong_key}: host lease pong write timed out")));
            }
            let mut first = std::pin::pin!(bucket.put(&pong_key, bytes.clone(), mode.clone()));
            let hedge_wait = POLL_WRITE_HEDGE.min(remaining);
            let put_result = match tokio::time::timeout(hedge_wait, first.as_mut()).await {
                Ok(res) => Ok(res),
                Err(_hedge_elapsed) => {
                    let left =
                        write_deadline.saturating_duration_since(tokio::time::Instant::now());
                    if left.is_zero() {
                        Err(())
                    } else {
                        let mut second = std::pin::pin!(bucket.put(&pong_key, bytes.clone(), mode));
                        tokio::time::timeout(left, async {
                            tokio::select! {
                                biased;
                                res = first.as_mut() => match res {
                                    Ok(v) => Ok(v),
                                    Err(err @ bucket::Error::Refused(_)) => Err(err),
                                    // Transient or precondition on first attempt: let the hedged
                                    // attempt (sharing the same precondition) finish in case it won.
                                    Err(_err) => second.as_mut().await,
                                },
                                res = second.as_mut() => match res {
                                    Ok(v) => Ok(v),
                                    Err(err @ bucket::Error::Refused(_)) => Err(err),
                                    // Transient or precondition on hedged attempt: let the first
                                    // attempt finish in case it won.
                                    Err(_err) => first.as_mut().await,
                                },
                            }
                        })
                        .await
                        .map_err(|_| ())
                    }
                }
            };
            match put_result {
                Ok(Ok(new_version)) => {
                    crate::buggify::probe("host_lease_pong_sent");
                    crate::buggify::state_tag_str(
                        crate::buggify::state_slot::SWEEP_GC,
                        "lease_pong",
                    );
                    self.pong_version = Some(Some(new_version));
                    self.last_acked =
                        Some(Challenge { generation: ping.generation, seq: ping.seq });
                    self.ping_version = Some(meta.version);
                    return Ok(true);
                }
                Ok(Err(
                    bucket::Error::AlreadyExists
                    | bucket::Error::Precondition
                    | bucket::Error::NotFound,
                )) => {
                    // Reconcile the current pong version within the remaining deadline: if our
                    // own delayed attempt already satisfied this challenge, we are done; otherwise
                    // retry with the updated precondition.
                    self.pong_version = None;
                    let left =
                        write_deadline.saturating_duration_since(tokio::time::Instant::now());
                    if left.is_zero() {
                        return Err(Error::Read(format!(
                            "{pong_key}: host lease pong write timed out"
                        )));
                    }
                    match tokio::time::timeout(
                        left.min(POLL_READ_TIMEOUT),
                        read_bounded_once(bucket, &pong_key, None),
                    )
                    .await
                    {
                        Ok(Ok(BoundedRead::Changed(cur_meta, cur_bytes))) => {
                            self.pong_version = Some(Some(cur_meta.version));
                            // Ignore decode errors on a stale/corrupt prior pong and overwrite it
                            // via the next conditional `Update(cur_meta.version)` iteration.
                            if let Ok(cur) = LeasePong::decode(&cur_bytes)
                                && cur.generation == ping.generation
                                && cur.seq >= ping.seq
                            {
                                crate::buggify::probe("host_lease_pong_sent");
                                crate::buggify::state_tag_str(
                                    crate::buggify::state_slot::SWEEP_GC,
                                    "lease_pong",
                                );
                                self.last_acked =
                                    Some(Challenge { generation: ping.generation, seq: cur.seq });
                                self.ping_version = Some(meta.version);
                                return Ok(true);
                            }
                        }
                        Ok(Ok(BoundedRead::Missing)) => {
                            self.pong_version = Some(None);
                        }
                        Ok(Ok(BoundedRead::Unchanged)) => unreachable!("seen_version is None"),
                        Ok(Err(bucket::Error::Refused(bucket::Refusal::Unreadable))) => {
                            return Err(Error::Corrupt(format!(
                                "{pong_key}: host lease pong exceeds {MAX_LEASE_BYTES} bytes"
                            )));
                        }
                        Ok(Err(bucket::Error::Refused(refusal))) => {
                            return Err(bucket::Refused::of(&pong_key, refusal).into());
                        }
                        Ok(Err(err)) => return Err(Error::Read(format!("{pong_key}: {err}"))),
                        Err(_elapsed) => {
                            return Err(Error::Read(format!(
                                "{pong_key}: host lease pong reconcile timed out"
                            )));
                        }
                    }
                }
                Ok(Err(bucket::Error::Refused(refusal))) => {
                    return Err(bucket::Refused::of(&pong_key, refusal).into());
                }
                Ok(Err(err)) => return Err(Error::Read(format!("{pong_key}: {err}"))),
                Err(()) => {
                    return Err(Error::Read(format!(
                        "{pong_key}: host lease pong write timed out"
                    )));
                }
            }
        }
        Err(Error::Read(format!("{pong_key}: host lease pong conditional update conflicted")))
    }
}

#[cfg(all(test, feature = "full"))]
mod tests {
    use super::*;
    use crate::object_bucket::ObjectBucket;
    use crate::testing::ratchet_at;
    use object_store::memory::InMemory;
    use std::sync::Arc;

    fn memory_at(storage: u32) -> ObjectBucket {
        ObjectBucket::new(Arc::new(InMemory::new()), "").with_ratchet(ratchet_at(storage))
    }

    #[test]
    fn ping_and_pong_reject_malformed_and_pre_v47_inputs() {
        let cell = CellId { tenant: 1, id: 7 };
        assert!(LeasePing { format: 47, generation: 0, seq: 1 }.encode().is_err());
        assert!(LeasePing { format: 47, generation: 1, seq: 0 }.encode().is_err());
        assert!(LeasePing { format: 47, generation: 1, seq: 1 }.encode_for_storage(14).is_err());
        assert!(LeasePong::of(0, 1, vec![]).encode().is_err());
        assert!(LeasePong::of(1, 0, vec![]).encode().is_err());
        assert!(LeasePong::of(1, 1, vec![]).encode_for_storage(14).is_err());

        // Layout 46 ping/pong are refused even though layout 46 is in `FORMAT.oldest..=current`.
        let v46_ping = layout::encode(&LeasePing { format: 46, generation: 1, seq: 1 });
        assert_eq!(LeasePing::decode(&v46_ping), Err(Error::BucketFormat(46)));
        let v46_pong = layout::encode(&LeasePong {
            format: 46,
            generation: 1,
            seq: 1,
            open: vec![],
            truncated: false,
        });
        assert_eq!(LeasePong::decode(&v46_pong), Err(Error::BucketFormat(46)));

        // Unsorted, duplicate, zero-epoch, FINAL-epoch, and truncated-with-entries pongs are refused.
        let bad_pongs = [
            LeasePong {
                format: 47,
                generation: 1,
                seq: 1,
                open: vec![OpenCellEntry { cell, epoch: 0 }],
                truncated: false,
            },
            LeasePong {
                format: 47,
                generation: 1,
                seq: 1,
                open: vec![OpenCellEntry { cell, epoch: Head::FINAL }],
                truncated: false,
            },
            LeasePong {
                format: 47,
                generation: 1,
                seq: 1,
                open: vec![OpenCellEntry { cell, epoch: 1 }, OpenCellEntry { cell, epoch: 1 }],
                truncated: false,
            },
            LeasePong {
                format: 47,
                generation: 1,
                seq: 1,
                open: vec![
                    OpenCellEntry { cell: CellId { tenant: 2, id: 1 }, epoch: 1 },
                    OpenCellEntry { cell: CellId { tenant: 1, id: 1 }, epoch: 1 },
                ],
                truncated: false,
            },
            LeasePong {
                format: 47,
                generation: 1,
                seq: 1,
                open: vec![OpenCellEntry { cell, epoch: 1 }],
                truncated: true,
            },
        ];
        for bad in bad_pongs {
            assert!(bad.encode().is_err(), "encoded invalid pong {bad:?}");
            let raw = layout::encode(&bad);
            assert!(LeasePong::decode(&raw).is_err(), "decoded invalid pong {bad:?}");
        }
    }

    #[tokio::test]
    async fn challenger_writes_lease_zero_puts_steady_state_and_reap_across_gc() {
        let bucket = memory_at(formats::gates::CURRENT_STORAGE);
        let host = 0xfeed_beef_u64;
        let cell = CellId { tenant: 2, id: 11 };
        let mut poller = Poller::new(host);

        // Steady state: no ping exists -> poll_once returns false and writes nothing.
        assert!(!poller.poll_once(&bucket, Vec::new).await.unwrap());
        assert!(bucket::list(&bucket, layout::host_leases()).await.unwrap().is_empty());

        // Challenger bumps ping; host answers pong with open cell; next poll is a no-op.
        let c1 = ping(&bucket, host).await.unwrap();
        assert_eq!(c1.seq, 1);
        assert!(
            poller.poll_once(&bucket, || vec![OpenCellEntry { cell, epoch: 3 }]).await.unwrap()
        );
        assert!(!poller.poll_once(&bucket, Vec::new).await.unwrap());

        let status =
            wait_for_pong(&bucket, host, c1, Duration::from_millis(50), Duration::from_millis(10))
                .await
                .unwrap();
        assert!(status.is_open(cell));

        // Second challenge after cell closes -> host answers empty open set with same generation.
        let c2 = ping(&bucket, host).await.unwrap();
        assert_eq!(c2.generation, c1.generation);
        assert_eq!(c2.seq, 2);
        assert!(poller.poll_once(&bucket, Vec::new).await.unwrap());
        let status =
            wait_for_pong(&bucket, host, c2, Duration::from_millis(50), Duration::from_millis(10))
                .await
                .unwrap();
        assert!(
            matches!(status, HostStatus::Alive(ref p) if p.generation == c2.generation && p.seq == 2 && !p.is_open(cell))
        );

        // Review #2006 #7767: Simulate GC reaping ONLY `ping` (leaving older `pong`), then a fresh
        // challenge arrives:
        // 1. New ping gets a fresh generation (seq = 1).
        // 2. Old pong (generation c1 != c3) is NOT accepted by `wait_for_pong`.
        // 3. The SAME live `Poller` (whose last_acked was (c1.generation, 2)) MUST answer the new
        //    generation's seq = 1 instead of ignoring it!
        bucket.delete(&layout::host_lease_ping(host)).await.unwrap();
        let c3 = ping(&bucket, host).await.unwrap();
        assert_eq!(c3.seq, 1);
        assert_ne!(c3.generation, c1.generation);
        // Old pong with c1.generation must NOT satisfy c3.
        let stale =
            wait_for_pong(&bucket, host, c3, Duration::from_millis(25), Duration::from_millis(10))
                .await
                .unwrap();
        assert_eq!(stale, HostStatus::TimedOut);
        // Live poller answers the recreated ping even though seq == 1 <= old seq 2!
        assert!(
            poller.poll_once(&bucket, || vec![OpenCellEntry { cell, epoch: 4 }]).await.unwrap()
        );
        let status =
            wait_for_pong(&bucket, host, c3, Duration::from_millis(50), Duration::from_millis(10))
                .await
                .unwrap();
        assert!(status.is_open(cell));

        // Fresh objects are not reaped by reap_stale (even when active_open_hosts is empty).
        assert_eq!(reap_stale(&bucket, &BTreeSet::new()).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn hostile_lease_decoders_and_bounded_reads_reject_edge_and_oversized_inputs() {
        let bucket = memory_at(formats::gates::CURRENT_STORAGE);
        let cell = CellId { tenant: 0, id: 1 };

        // 1. Storage 14 (pre-ratchet) refuses all lease writes hard.
        assert!(matches!(
            LeasePing { format: 47, generation: 1, seq: 1 }.encode_for_storage(14),
            Err(Error::Gates(formats::GateError::BelowWriteFloor { gated: 14 }))
        ));
        assert!(matches!(
            LeasePong::of(1, 1, vec![]).encode_for_storage(14),
            Err(Error::Gates(formats::GateError::BelowWriteFloor { gated: 14 }))
        ));
        let bucket14 = memory_at(14);
        assert!(matches!(
            ping(&bucket14, 1).await,
            Err(Error::Gates(formats::GateError::BelowWriteFloor { gated: 14 }))
        ));

        // 2. Host ID 0 is rejected by `ping`.
        assert!(matches!(ping(&bucket, 0).await, Err(Error::Corrupt(_))));

        // 3. `ping` refuses to wrap `u64::MAX` (`checked_add(1)`).
        let max_host = 0x9999_u64;
        let max_bytes = LeasePing { format: 47, generation: 1, seq: u64::MAX }.encode().unwrap();
        bucket::create(&bucket, &layout::host_lease_ping(max_host), max_bytes).await.unwrap();
        assert!(matches!(ping(&bucket, max_host).await, Err(Error::Corrupt(_))));

        // 4. Oversized (> MAX_LEASE_BYTES) object in bucket is rejected at HEAD before downloading
        //    the body in both `Poller::poll_once` and `wait_for_pong` (review #2006 #7777).
        let huge_host = 0x8888_u64;
        let huge = vec![0u8; MAX_LEASE_BYTES + 1];
        bucket::create(&bucket, &layout::host_lease_ping(huge_host), huge.clone()).await.unwrap();
        bucket::create(&bucket, &layout::host_lease_pong(huge_host), huge.clone()).await.unwrap();
        let mut poller = Poller::new(huge_host);
        assert!(matches!(poller.poll_once(&bucket, Vec::new).await, Err(Error::Corrupt(_))));
        assert!(matches!(
            wait_for_pong(
                &bucket,
                huge_host,
                Challenge { generation: 1, seq: 1 },
                Duration::from_millis(50),
                Duration::from_millis(10),
            )
            .await,
            Err(Error::Corrupt(_))
        ));
        assert!(matches!(LeasePing::decode(&huge), Err(Error::Corrupt(_))));
        assert!(matches!(LeasePong::decode(&huge), Err(Error::Corrupt(_))));
        for bad in [&[][..], &[47, 0, 0], &[47, 0, 0, 0], &[46, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]] {
            assert!(LeasePing::decode(bad).is_err(), "ping decoded {bad:?}");
            assert!(LeasePong::decode(bad).is_err(), "pong decoded {bad:?}");
        }

        // 5. Boundary open-cell counts: MAX_PONG_OPEN_CELLS fits; MAX_PONG_OPEN_CELLS + 1 truncates
        //    conservatively in `LeasePong::of`, and raw > MAX_PONG_OPEN_CELLS is rejected on decode.
        let at_limit: Vec<OpenCellEntry> = (1..=(MAX_PONG_OPEN_CELLS as u64))
            .map(|id| OpenCellEntry { cell: CellId { tenant: 0, id }, epoch: 1 })
            .collect();
        let pong_at_limit = LeasePong::of(1, 1, at_limit.clone());
        assert!(!pong_at_limit.truncated);
        assert_eq!(pong_at_limit.open.len(), MAX_PONG_OPEN_CELLS);
        let enc_at_limit = pong_at_limit.encode().unwrap();
        assert_eq!(LeasePong::decode(&enc_at_limit).unwrap(), pong_at_limit);

        let mut over_limit = at_limit;
        over_limit.push(OpenCellEntry {
            cell: CellId { tenant: 0, id: (MAX_PONG_OPEN_CELLS as u64) + 1 },
            epoch: 1,
        });
        let pong_over = LeasePong::of(1, 2, over_limit.clone());
        assert!(pong_over.truncated);
        assert!(pong_over.open.is_empty());
        assert!(pong_over.is_open(CellId { tenant: 99, id: 9999 }));
        let raw_over = layout::encode(&LeasePong {
            format: 47,
            generation: 1,
            seq: 2,
            open: over_limit,
            truncated: false,
        });
        assert!(LeasePong::decode(&raw_over).is_err(), "decoded > MAX_PONG_OPEN_CELLS");

        // 6. Edge epochs: 0, FINAL - 1 (valid), FINAL (invalid), u64::MAX (invalid).
        let ok_edge = LeasePong::of(1, 1, vec![OpenCellEntry { cell, epoch: Head::FINAL - 1 }]);
        assert_eq!(LeasePong::decode(&ok_edge.encode().unwrap()).unwrap(), ok_edge);
        for bad_epoch in [0, Head::FINAL, u64::MAX] {
            let raw = layout::encode(&LeasePong {
                format: 47,
                generation: 1,
                seq: 1,
                open: vec![OpenCellEntry { cell, epoch: bad_epoch }],
                truncated: false,
            });
            assert!(LeasePong::decode(&raw).is_err(), "decoded bad epoch {bad_epoch}");
        }

        // 7. If `hosts/<host>/ping` disappears mid-`wait_for_pong` (e.g. concurrent GC reap),
        //    `wait_for_pong` returns `Err(Error::Read(_))` (inconclusive) instead of `TimedOut`
        //    so a live host is never fenced (review #2016 #7815).
        let reaped_host = 0x7777_u64;
        let challenge = ping(&bucket, reaped_host).await.unwrap();
        bucket.delete(&layout::host_lease_ping(reaped_host)).await.unwrap();
        assert!(matches!(
            wait_for_pong(
                &bucket,
                reaped_host,
                challenge,
                Duration::from_millis(60),
                Duration::from_millis(10),
            )
            .await,
            Err(Error::Read(_))
        ));
    }
}
