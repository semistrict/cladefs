// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Checks for conditional writes and reads when opening a bucket.

use super::*;

/// Checks that `bucket` honours the conditional writes cells rely on, with an object of its
/// own at `probe/<nonce>`, which it removes: a create where an object is fails, so does an update
/// of a version that is not the object's, and one of the object's version succeeds. cladefs: and
/// that its clock is its backend's ([`Bucket::now`], board 8467): within [`crate::clock::SKEW`] of
/// the date the backend gave the object as it was updated, as a read of it says, so that no window
/// measured against the backend's dates closes early by more ([`crate::clock::checked`]). A step
/// failing as a bucket out of reach does, `Unavailable`, says nothing of what the backend honours:
/// the probe begins again, with an object of its own anew, as a conditional write that failed so
/// may or may not have landed, backing off as the bucket's requests do (TASK-699). A refusal fails it
/// at once, so that a bucket's opening and a tool's do, rather than hanging; credentials expired,
/// it goes again once a cheap request refreshed them, and fails if that one finds them expired
/// still (board 5736).
pub async fn probe(bucket: &impl Bucket, nonce: u64) -> Result<(), String> {
    probe_inner(bucket, nonce, false).await.map(|_| ())
}

/// Like [`probe`], verifying conditional writes and host clock skew in 3 serial RTTs (running the
/// clock-skew `HEAD` concurrently with the two negative CAS checks) and returning the probe object
/// key so daemon boot can delete it asynchronously off the startup critical path (board 16876).
pub async fn probe_defer_delete(bucket: &impl Bucket, nonce: u64) -> Result<String, String> {
    probe_inner(bucket, nonce, true).await
}

/// Single retry loop shared by [`probe`] and [`probe_defer_delete`]: a monotonic `attempt`
/// counter ensures retries never collide on an earlier attempt's probe key, while `failures`
/// tracks consecutive unreachable attempts and resets whenever a probe reaches the store (Wave 1
/// `Create` succeeds or credentials refresh), so transient faults after an outage retry in 50 ms
/// instead of staying pinned at the 5 s backoff ceiling.
pub(super) async fn probe_inner(
    bucket: &impl Bucket,
    nonce: u64,
    defer_delete: bool,
) -> Result<String, String> {
    let mut attempt = 0u64;
    let mut failures = 0u32;
    loop {
        match probe_once(bucket, nonce.wrapping_add(attempt), defer_delete).await {
            Probed::Answered(answer) => return answer,
            Probed::Expired(key) => {
                attempt = attempt.wrapping_add(1);
                match bucket.head(&key).await {
                    Err(error @ (Error::Expired | Error::Refused(_))) => {
                        return Err(format!("probing conditional writes at {key}: {error}"));
                    }
                    Ok(_) | Err(Error::NotFound) => {
                        failures = 0;
                        log::info!("object storage: probing: credentials expired, again");
                    }
                    // Transient error (e.g. `Unavailable`) during credential refresh HEAD: keep
                    // current backoff and retry the probe with a fresh key.
                    Err(_) => log::info!("object storage: probing: credentials expired, again"),
                }
            }
            Probed::Unavailable { key, progressed } => {
                attempt = attempt.wrapping_add(1);
                failures = if progressed { 1 } else { failures.saturating_add(1) };
                log::info!("object storage: probing conditional writes: out of reach, again");
                // Best effort: what is left of a probe is its own object, which no cell names, and
                // `cladefs-gc` deletes (`bucket::reap_probes`, board 14544).
                let _ = bucket.delete(&key).await;
                bucket.pause(failures).await;
            }
        }
    }
}

/// What a probe of conditional writes found ([`probe_inner`]): a conclusive answer (probe
/// key on success, or permanent error), or the bucket out of reach at a step (`progressed` is
/// `true` once Wave 1 `Create` succeeded, proving the store is reachable again), or its
/// credentials expired, its object's key.
pub(super) enum Probed {
    Answered(Result<String, String>),
    Unavailable { key: String, progressed: bool },
    Expired(String),
}

/// A probe of conditional writes, once, as [`probe_inner`] makes it:
/// - Wave 1: `PUT probe Create`
/// - Wave 2: `PUT again Create` || `PUT stale Update(other)` || `HEAD probe` || `PUT updated Update(version)`
/// - Wave 3 (when `!defer_delete`): `DELETE probe`
pub(super) async fn probe_once(bucket: &impl Bucket, nonce: u64, defer_delete: bool) -> Probed {
    let key = format!("{}{}", crate::bucket::PROBES, base32_id::Padded(nonce));
    let refused = |what: &str, result: &dyn std::fmt::Debug| {
        Probed::Answered(Err(format!(
            "the store does not honour conditional writes: {what} gave {result:?}"
        )))
    };
    // A step failing, as the store answered nothing of what it honours.
    let failed = |result: &Result<Version, Error>| match result {
        Err(Error::Unavailable) => {
            Some(Probed::Unavailable { key: key.clone(), progressed: false })
        }
        Err(Error::Expired) => Some(Probed::Expired(key.clone())),
        Err(error @ Error::Refused(_)) => {
            let refused = format!("probing conditional writes at {key}: {error}");
            Some(Probed::Answered(Err(refused)))
        }
        _ => None,
    };
    let started = std::time::Instant::now();
    let created = bucket.put(&key, bytes::Bytes::from_static(b"probe"), PutMode::Create).await;
    if let Some(failed) = failed(&created) {
        return failed;
    }
    let version = match created {
        Ok(version) => version,
        Err(error) => return Probed::Answered(Err(format!("creating {key}: {error}"))),
    };
    // No backend makes this ETag; GCS's generation 0 is no object's.
    let other =
        Version { e_tag: Some("\"cladefs-probe\"".to_owned()), version: Some("0".to_owned()) };
    // Run all three conditional-write checks and the host-clock `HEAD` concurrently in Wave 2
    // (2 serial RTTs total with `defer_delete`). Classify each result immediately inside
    // `try_join4` so a conclusive violation, clock skew, or refusal short-circuits even if a
    // sibling stalls or returns `Unavailable` (review 840 #4933).
    let check_again = async {
        let res = bucket.put(&key, bytes::Bytes::from_static(b"again"), PutMode::Create).await;
        match res {
            Err(Error::AlreadyExists) => Ok(None),
            Err(Error::Unavailable) => {
                Ok(Some(Probed::Unavailable { key: key.clone(), progressed: true }))
            }
            Err(Error::Expired) => Ok(Some(Probed::Expired(key.clone()))),
            Err(error @ Error::Refused(_)) => {
                Err(Probed::Answered(Err(format!("probing conditional writes at {key}: {error}"))))
            }
            other => Err(refused("a create where an object is", &other)),
        }
    };
    let check_stale = async {
        let res =
            bucket.put(&key, bytes::Bytes::from_static(b"stale"), PutMode::Update(other)).await;
        match res {
            Err(Error::Precondition) => Ok(None),
            Err(Error::Unavailable) => {
                Ok(Some(Probed::Unavailable { key: key.clone(), progressed: true }))
            }
            Err(Error::Expired) => Ok(Some(Probed::Expired(key.clone()))),
            Err(error @ Error::Refused(_)) => {
                Err(Probed::Answered(Err(format!("probing conditional writes at {key}: {error}"))))
            }
            other => Err(refused("an update of another version", &other)),
        }
    };
    let check_clock = async {
        // cladefs: its clock, against the date its backend gave what it just wrote (board 8467).
        match bucket.head(&key).await {
            Ok(meta) => match crate::clock::checked(meta.modified, bucket.now(), started.elapsed())
            {
                Ok(()) => Ok(None),
                Err(off) => Err(Probed::Answered(Err(format!("{key}: {off}")))),
            },
            Err(Error::Unavailable) => {
                Ok(Some(Probed::Unavailable { key: key.clone(), progressed: true }))
            }
            Err(Error::Expired) => Ok(Some(Probed::Expired(key.clone()))),
            Err(error) => Err(Probed::Answered(Err(format!("reading {key}: {error}")))),
        }
    };
    let check_updated = async {
        let res =
            bucket.put(&key, bytes::Bytes::from_static(b"updated"), PutMode::Update(version)).await;
        match res {
            Ok(_) => Ok(None),
            Err(Error::Unavailable) => {
                Ok(Some(Probed::Unavailable { key: key.clone(), progressed: true }))
            }
            Err(Error::Expired) => Ok(Some(Probed::Expired(key.clone()))),
            Err(error @ Error::Refused(_)) => {
                Err(Probed::Answered(Err(format!("probing conditional writes at {key}: {error}"))))
            }
            other => Err(refused("an update of the object's version", &other)),
        }
    };
    match futures::future::try_join4(check_again, check_stale, check_clock, check_updated).await {
        Err(conclusive) => return conclusive,
        Ok((Some(retry), _, _, _))
        | Ok((_, Some(retry), _, _))
        | Ok((_, _, Some(retry), _))
        | Ok((_, _, _, Some(retry))) => {
            return retry;
        }
        Ok((None, None, None, None)) => {}
    }
    if defer_delete {
        return Probed::Answered(Ok(key));
    }
    match bucket.delete(&key).await {
        Ok(()) => Probed::Answered(Ok(key)),
        Err(Error::Unavailable) => {
            // Conditional writes and clock skew are already proven; probe objects are
            // self-contained and reaped by `cladefs-gc` (`bucket::reap_probes`, board 14544),
            // matching `probe_defer_delete` and `probe_inner`'s best-effort cleanup on retry.
            log::info!(
                "object storage: probing conditional writes: leaving {key} to gc after transient \
                 delete failure"
            );
            Probed::Answered(Ok(key))
        }
        Err(Error::Expired) => Probed::Expired(key),
        Err(error) => Probed::Answered(Err(format!("removing {key}: {error}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bucket::{ByteRange, Listing, Object, Page, Refusal};
    use std::collections::VecDeque;
    use std::sync::Mutex;

    struct ScriptedProbeBucket {
        inner: ObjectBucket,
        put_faults: Mutex<VecDeque<Option<Error>>>,
        delete_faults: Mutex<VecDeque<Option<Error>>>,
        pauses: Mutex<Vec<u32>>,
        creates: Mutex<Vec<String>>,
    }

    impl ScriptedProbeBucket {
        fn new(put_faults: Vec<Option<Error>>, delete_faults: Vec<Option<Error>>) -> Self {
            Self {
                inner: ObjectBucket::new(Arc::new(object_store::memory::InMemory::new()), ""),
                put_faults: Mutex::new(put_faults.into()),
                delete_faults: Mutex::new(delete_faults.into()),
                pauses: Mutex::new(Vec::new()),
                creates: Mutex::new(Vec::new()),
            }
        }
    }

    impl Bucket for ScriptedProbeBucket {
        fn get(&self, key: &str) -> impl Future<Output = Result<Object, Error>> + Send {
            self.inner.get(key)
        }

        fn get_range(
            &self,
            key: &str,
            range: ByteRange,
        ) -> impl Future<Output = Result<Vec<u8>, Error>> + Send {
            self.inner.get_range(key, range)
        }

        fn head(&self, key: &str) -> impl Future<Output = Result<Meta, Error>> + Send {
            self.inner.head(key)
        }

        fn list(&self, prefix: &str) -> impl Future<Output = Result<Vec<Meta>, Error>> + Send {
            self.inner.list(prefix)
        }

        fn list_delimited(
            &self,
            prefix: &str,
            page: Page<'_>,
        ) -> impl Future<Output = Result<Listing, Error>> + Send {
            self.inner.list_delimited(prefix, page)
        }

        fn put(
            &self,
            key: &str,
            bytes: crate::Bytes,
            mode: PutMode,
        ) -> impl Future<Output = Result<Version, Error>> + Send {
            let fault = self.put_faults.lock().unwrap().pop_front().flatten();
            if matches!(mode, PutMode::Create) && bytes.as_ref() == b"probe" {
                self.creates.lock().unwrap().push(key.to_owned());
            }
            let key = key.to_owned();
            async move {
                if let Some(err) = fault {
                    return Err(err);
                }
                self.inner.put(&key, bytes, mode).await
            }
        }

        fn delete(&self, key: &str) -> impl Future<Output = Result<(), Error>> + Send {
            let fault = self.delete_faults.lock().unwrap().pop_front().flatten();
            let key = key.to_owned();
            async move {
                if let Some(err) = fault {
                    return Err(err);
                }
                self.inner.delete(&key).await
            }
        }

        fn now(&self) -> u64 {
            self.inner.now()
        }

        fn pause(&self, failures: u32) -> impl Future<Output = ()> + Send {
            self.pauses.lock().unwrap().push(failures);
            std::future::ready(())
        }

        fn stopping(&self) -> impl Future<Output = ()> + Send {
            self.inner.stopping()
        }

        fn ratchet(&self) -> &formats::Ratchet {
            self.inner.ratchet()
        }
    }

    #[tokio::test]
    async fn probe_does_not_restart_on_transient_delete_unavailable() {
        let bucket = ScriptedProbeBucket::new(vec![], vec![Some(Error::Unavailable)]);
        probe(&bucket, 42).await.expect("transient delete failure must not discard proven probe");
        assert_eq!(bucket.creates.lock().unwrap().len(), 1, "must not re-run probe after Wave 2");
        assert!(bucket.pauses.lock().unwrap().is_empty(), "must not back off after proven probe");

        // Permanent refusal on delete (e.g. missing DeleteObject permission) still fails fast.
        let refused = ScriptedProbeBucket::new(vec![], vec![Some(Error::Refused(Refusal::Denied))]);
        let err = probe(&refused, 42).await.unwrap_err();
        assert!(err.contains("removing "), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn probe_resets_backoff_after_wave1_progress() {
        // 8 consecutive Wave-1 Create outages ramp backoff to the 5 s ceiling (1..=8).
        // Attempt 9 reaches the store (Wave-1 Create succeeds), then Wave-2 check_again hits a
        // transient Unavailable -> backoff must reset to 1 (50 ms) instead of staying at 9 (5 s).
        // Attempt 10 fails Wave-1 Create -> backoff ramps cleanly to 2 (100 ms), then attempt 11
        // succeeds.
        let mut put_faults: Vec<Option<Error>> = vec![Some(Error::Unavailable); 8];
        put_faults.push(None); // Attempt 9 Wave-1 Create succeeds
        put_faults.push(Some(Error::Unavailable)); // Attempt 9 Wave-2 check_again fails
        put_faults.push(None); // Attempt 9 Wave-2 check_stale
        put_faults.push(None); // Attempt 9 Wave-2 check_updated
        put_faults.push(Some(Error::Unavailable)); // Attempt 10 Wave-1 Create fails

        let bucket = ScriptedProbeBucket::new(put_faults, vec![]);
        probe(&bucket, 100).await.expect("probe succeeds on attempt 11");

        let pauses = bucket.pauses.lock().unwrap().clone();
        assert_eq!(
            pauses,
            vec![1, 2, 3, 4, 5, 6, 7, 8, 1, 2],
            "backoff must reset after Wave-1 progress and ramp cleanly after"
        );
        // Every retry must use a distinct probe key.
        let creates = bucket.creates.lock().unwrap().clone();
        let unique: std::collections::BTreeSet<&String> = creates.iter().collect();
        assert_eq!(creates.len(), 11);
        assert_eq!(unique.len(), 11);
    }
}
