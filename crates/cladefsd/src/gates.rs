// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: has a daemon follow the storage versions of the buckets its cells are kept in (doc-28,
//! `bucket_cell::gates`): each bucket's metadata is asked for its changes (`If-None-Match`) as often
//! as the `events` object is ([`crate::events::DEFAULT_POLL`]), and its handle's ratchet raised, so
//! that a bucket ratcheted (`cladefsctl ratchet`, or a newer build's boot) is written at its new
//! version with no restart. A service of its own, so that a bucket out of reach holds up neither
//! the others nor the events.

use crate::Daemon;
use bucket_cell::Bucket as _;
use bucket_cell::gates::Poller;
use bucket_cell::object_bucket::ObjectBucket;
use futures::StreamExt as _;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// How long one bucket is waited for at a time.
const POLL_TIMEOUT: Duration = Duration::from_secs(5);

/// The most buckets asked at once.
const POLLS: usize = 16;

/// Starts following the buckets of `daemon`'s host, asking each every `interval` (clamped to
/// [`crate::events::DEFAULT_POLL`] so `events_poll_ms` cannot delay observing a storage ratchet
/// past `sweep-storage`'s `--ratchet-settle` grace window; review #2017 #7818).
pub(super) fn start_on(daemon: &Arc<Daemon>, interval: Option<Duration>) -> anyhow::Result<()> {
    let interval =
        interval.map_or(crate::events::DEFAULT_POLL, |d| d.min(crate::events::DEFAULT_POLL));
    let host = Arc::clone(&daemon.host);
    crate::run::service(daemon, "cladefsd gates", move || async move {
        let mut followed = Followed::default();
        loop {
            followed.poll(&host).await;
            tokio::time::sleep(interval).await;
        }
    })?;
    Ok(())
}

/// What was last read of each bucket, by its URL, plus the highest storage version already
/// broadcast to open uploaders on this host (review #2016 #7816).
#[derive(Default)]
struct Followed(BTreeMap<String, (Poller, u32)>);

impl Followed {
    /// Asks every bucket `host` opened for its storage version, if it changed.
    async fn poll(&mut self, host: &cladefs_core::Host) {
        let buckets = cladefs_core::host_cell::buckets_on(host);
        let polls = buckets.into_iter().map(|(url, bucket)| {
            let (mut poller, mut notified) = self.0.remove(&url).unwrap_or_default();
            async move {
                follow(&url, &bucket, &mut poller, &mut notified, host).await;
                (url, (poller, notified))
            }
        });
        self.0 = futures::stream::iter(polls.collect::<Vec<_>>())
            .buffer_unordered(POLLS)
            .collect()
            .await;
    }
}

/// Raises `bucket`'s ratchet to the storage version it is at, if that changed. One that can't be
/// read, or that was ratcheted past this build, is said and written as before: a newer build reads
/// what this one writes.
async fn follow(
    url: &str,
    bucket: &ObjectBucket,
    poller: &mut Poller,
    notified: &mut u32,
    host: &cladefs_core::Host,
) {
    let polled = tokio::time::timeout(POLL_TIMEOUT, poller.poll_once(bucket)).await;
    let raised = match polled {
        Ok(Ok(Some(storage))) => bucket.ratchet().raise(storage),
        Ok(Ok(None)) => {
            // Even when `metadata.json` did not change since our last poll, another caller on
            // the same handle (e.g. `load_for_writer`) may have raised the ratchet first: wake
            // any idle pre-ratchet writers once per new storage version (review #2016 #7816).
            let current = bucket.ratchet().storage();
            if current > *notified {
                *notified = current;
                host.local().notify_ratchet(None);
            }
            return;
        }
        Ok(Err(err)) => return log::warn!("cladefsd: the storage version of {url}: {err}"),
        // Out of time: written at the version it was at until it answers a later poll.
        Err(_) => return log::warn!("cladefsd: the storage version of {url}: timed out"),
    };
    match raised {
        Ok(true) => {
            let current = bucket.ratchet().storage();
            log::info!("cladefsd: {url} is at storage {current}");
            *notified = current;
            host.local().notify_ratchet(None);
        }
        Ok(false) => {
            let current = bucket.ratchet().storage();
            if current > *notified {
                *notified = current;
                host.local().notify_ratchet(None);
            }
        }
        Err(err) => log::error!("cladefsd: {url}: {err}: upgrade this host"),
    }
}

#[cfg(all(test, not(madsim)))]
mod tests {
    use super::*;
    use bucket_cell::gates;
    use bucket_cell::testing::ratchet_at;
    use formats::gates::{CURRENT_STORAGE, OLDEST_WRITABLE_STORAGE};
    use object_store::memory::InMemory;

    /// Each bucket a host opened is followed as it is ratcheted, none out of reach or ratcheted
    /// past this build lowering one or stopping the others.
    #[tokio::test]
    async fn every_bucket_is_followed_as_it_is_ratcheted() {
        const BELOW: u32 = OLDEST_WRITABLE_STORAGE - 1;
        let host = cladefs_core::Host::new();
        let mut opened = BTreeMap::new();
        for name in ["followed", "ahead", "unreachable"] {
            let store = Arc::new(InMemory::new());
            let bucket =
                Arc::new(ObjectBucket::new(store.clone(), "").with_ratchet(ratchet_at(BELOW)));
            let url = format!("memory:///{name}");
            cladefs_core::host_cell::use_bucket_on(&host, &url, bucket.clone());
            opened.insert(name, (ObjectBucket::new(store, ""), bucket));
        }
        let (followed, ahead) = (&opened["followed"], &opened["ahead"]);
        gates::ensure_formatted(&followed.0).await.unwrap();
        let newer = bucket_cell::metadata::Metadata::at(CURRENT_STORAGE + 1).encode().unwrap();
        bucket_cell::bucket::create(&ahead.0, bucket_cell::layout::METADATA, newer).await.unwrap();

        let mut polling = Followed::default();
        for _ in 0..2 {
            polling.poll(&host).await;
            let at = |name: &str| opened[name].1.ratchet().storage();
            assert_eq!(
                [at("followed"), at("ahead"), at("unreachable")],
                [CURRENT_STORAGE, BELOW, BELOW]
            );
        }
    }
}
