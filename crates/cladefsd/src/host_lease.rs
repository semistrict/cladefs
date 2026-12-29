// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: background challenger-writes host lease poller (`bucket_cell::host_lease`, storage 15,
//! bucket layout 47).
//!
//! Each extent daemon runs an independent per-bucket poll task calling `HEAD hosts/<boot_id>/ping`
//! (0 body bytes, **0 PUTs** in steady state) on every bucket it has open. Isolating one task per
//! bucket guarantees a stalled or unreachable bucket can never delay lease answers on healthy
//! buckets (review #2006 #7776). Only when a challenger publishes a new `(generation, seq)` does
//! the daemon write `hosts/<boot_id>/pong` listing its open/taking/closing-dirty persistent cells
//! scoped to that exact bucket URL (review #2006 #7775).

use crate::Daemon;
use bucket_cell::host_lease::{DEFAULT_POLL, Poller};
use bucket_cell::object_bucket::ObjectBucket;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// Outer safety bound on one lease poll tick (individual `HEAD`/`GET` reads are bounded at 4 s and
/// `PUT pong` hedges at 4 s within a 9 s cap inside `Poller::poll_once` so any single wedged
/// request answers well within `MIN_LEASE_WAIT = 15 s`; review #2118 #8484, review #2133 #8585).
const POLL_TIMEOUT: Duration = Duration::from_secs(16);

/// Short backoff before retrying after a transient error or per-request timeout so a follow-up
/// poll completes inside `MIN_LEASE_WAIT` (15 s).
const RETRY_DELAY: Duration = Duration::from_millis(200);

/// Starts supervising independent per-bucket `hosts/<boot_id>/ping` poll tasks on `daemon`.
pub(super) fn start_on(daemon: &Arc<Daemon>, interval: Option<Duration>) -> anyhow::Result<()> {
    let interval = interval.map_or(DEFAULT_POLL, |d| d.min(DEFAULT_POLL));
    let host = Arc::clone(&daemon.host);
    crate::run::service(daemon, "cladefsd host-lease", move || async move {
        let boot_id = host.boot_id();
        let mut tasks: BTreeMap<String, tokio::task::JoinHandle<()>> = BTreeMap::new();
        struct AbortAll(BTreeMap<String, tokio::task::JoinHandle<()>>);
        impl Drop for AbortAll {
            fn drop(&mut self) {
                for (_, handle) in std::mem::take(&mut self.0) {
                    handle.abort();
                }
            }
        }
        let mut owned = AbortAll(BTreeMap::new());
        std::mem::swap(&mut owned.0, &mut tasks);
        loop {
            let buckets = cladefs_core::host_cell::buckets_on(&host);
            let live_urls: std::collections::BTreeSet<&str> =
                buckets.iter().map(|(url, _)| url.as_str()).collect();
            owned.0.retain(|url, handle| {
                if live_urls.contains(url.as_str()) && !handle.is_finished() {
                    true
                } else {
                    handle.abort();
                    false
                }
            });
            for (url, bucket) in buckets {
                if owned.0.contains_key(&url) {
                    continue;
                }
                let host_ref = Arc::clone(&host);
                let url_for_task = url.clone();
                let handle = tokio::spawn(async move {
                    poll_bucket_loop(url_for_task, bucket, host_ref, boot_id, interval).await;
                });
                owned.0.insert(url, handle);
            }
            tokio::time::sleep(interval).await;
        }
    })?;
    Ok(())
}

async fn poll_bucket_loop(
    url: String,
    bucket: Arc<ObjectBucket>,
    host: Arc<cladefs_core::Host>,
    boot_id: u64,
    interval: Duration,
) {
    let mut poller = Poller::new(boot_id);
    loop {
        let ok = poll_one(&url, &bucket, &host, &mut poller).await;
        // Retry promptly after a transient error or timeout instead of sleeping a full interval.
        let delay = if ok { interval } else { interval.min(RETRY_DELAY) };
        tokio::time::sleep(delay).await;
    }
}

async fn poll_one(
    url: &str,
    bucket: &ObjectBucket,
    host: &cladefs_core::Host,
    poller: &mut Poller,
) -> bool {
    let open = || host.local().open_cells_for_lease(Some(url));
    match tokio::time::timeout(POLL_TIMEOUT, poller.poll_once(bucket, open)).await {
        Ok(Ok(true)) => {
            if let Some(acked) = poller.last_acked() {
                log::debug!(
                    "cladefsd: answered host lease challenge ({}, {}) on {url}",
                    acked.generation,
                    acked.seq
                );
            }
            true
        }
        Ok(Ok(false)) => true,
        Ok(Err(err)) => {
            log::warn!("cladefsd: host lease poll on {url}: {err}");
            false
        }
        // Periodic background poll: a single timeout is logged and retried promptly.
        Err(_elapsed) => {
            log::warn!("cladefsd: host lease poll on {url}: timed out");
            false
        }
    }
}
