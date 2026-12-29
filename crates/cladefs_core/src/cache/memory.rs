// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Pager sizing, slab allocation and retries under memory pressure.

use super::*;

/// Minimum / small-host thread count for the extent cache's pager runtime (<= 12 cores).
/// Larger hosts scale up to 24 workers via [`pager_threads`] (board 15560).
pub const PAGER_THREADS: usize = 6;

/// Maximum automatic worker thread count for [`pager_threads`] (board 15560).
pub(super) const PAGER_THREADS_MAX: usize = 24;

/// Computes the pager runtime worker count from host CPU count and an optional override (board
/// 15560).
///
/// Preserves [`PAGER_THREADS`] (`6`) on small hosts (<= 12 cores) so small-host RSS and buffer
/// budgets stay unchanged, and scales as `cpus / 2` up to 24 workers on larger multi-core hosts.
pub fn pager_threads_for(cpus: usize, env_override: Option<&str>) -> usize {
    if let Some(raw) = env_override {
        match raw.trim().parse::<usize>() {
            Ok(n) if n >= 1 => return n.clamp(1, 32),
            _ => {
                log::warn!(
                    "cladefs: ignoring invalid CLADEFSD_PAGER_THREADS={raw:?} (expected integer 1..=32)"
                );
            }
        }
    }
    (cpus / 2).clamp(PAGER_THREADS, PAGER_THREADS_MAX)
}

/// Default worker thread count chosen for the `cladefs pager` Tokio runtime on this host
/// (board 15560, board 15645). Override via TOML `[daemon].pager_threads` (`ExtentCache::set_pager_threads`).
pub fn pager_threads() -> usize {
    let cpus =
        std::thread::available_parallelism().map_or(PAGER_THREADS, std::num::NonZeroUsize::get);
    pager_threads_for(cpus, None)
}

/// cladefs: how long a page-in that found no page, the host's memory full, waits before it tries
/// again, at first, then twice as long each time, [`RETRY_MOST`] at most: the memory governor's
/// look, after which its cap may have changed (board 5662).
pub(super) const RETRY_FIRST: std::time::Duration = std::time::Duration::from_millis(1);
pub(super) const RETRY_MOST: std::time::Duration = std::time::Duration::from_millis(100);

/// cladefs: allocates a run of `pages` pages of `arena` on `slabs`, waiting for relief off async
/// workers when in Tokio and retrying with bounded backoff while the host's governed total cap is
/// full and room may still return (board 5662, board 11703).
pub(super) async fn alloc_with_retry(
    slabs: &Arc<slabs::HostSlabs>,
    arena: ArenaId,
    pages: u64,
) -> Result<PartSlab, slabs::NoMemory> {
    let asked = (slabs.clone(), arena, pages);
    let alloc = |(slabs, arena, pages): &(Arc<slabs::HostSlabs>, ArenaId, u64), wait| {
        slabs.alloc(*arena, *pages, wait)
    };
    with_memory(slabs, arena, asked, alloc).await.0
}

/// cladefs: populates `slab`, placed, of `arena` (board 14629), as [`alloc_with_retry`]
/// allocates: what it came to, and the slab.
pub(super) async fn populate_with_retry(
    slabs: &Arc<slabs::HostSlabs>,
    arena: ArenaId,
    slab: PartSlab,
) -> (Result<(), slabs::NoMemory>, PartSlab) {
    with_memory(slabs, arena, slab, |slab, wait| slab.populate(wait)).await
}

/// cladefs: what an allocation of `arena`'s memory goes through: `attempt` on `held`, without
/// waiting; then waiting for relief, off async workers when in Tokio; and again with bounded
/// backoff while the host's governed total cap is full and room may still return (board 5662,
/// board 11703). What it came to, and `held` back.
pub(super) async fn with_memory<H: Send + 'static, T: Send + 'static>(
    slabs: &Arc<slabs::HostSlabs>,
    arena: ArenaId,
    // Moved into a blocking task and back, but where it waits on the thread it is on.
    #[cfg_attr(
        any(madsim, feature = "shuttle"),
        allow(unused_mut, reason = "mutated only outside madsim and shuttle builds")
    )]
    mut held: H,
    attempt: fn(&H, slabs::Wait) -> Result<T, slabs::NoMemory>,
) -> (Result<T, slabs::NoMemory>, H) {
    let mut pause = RETRY_FIRST;
    loop {
        // Before it tries: a cap raised since then may have room, though it grows no more.
        let raises = slabs.total_cap_raises();
        let tried = match attempt(&held, slabs::Wait::No) {
            Ok(done) => Ok(done),
            Err(slabs::NoMemory) => {
                #[cfg(all(not(madsim), not(feature = "shuttle")))]
                {
                    if tokio::runtime::Handle::try_current().is_ok() {
                        let (tried, back) = tokio::task::spawn_blocking(move || {
                            (attempt(&held, slabs::Wait::Yes), held)
                        })
                        .await
                        .expect("a slab allocation panicked");
                        held = back;
                        tried
                    } else {
                        attempt(&held, slabs::Wait::Yes)
                    }
                }
                #[cfg(any(madsim, feature = "shuttle"))]
                {
                    attempt(&held, slabs::Wait::Yes)
                }
            }
        };
        match tried {
            Ok(done) => return (Ok(done), held),
            Err(slabs::NoMemory) if slabs.room_may_come(arena, raises) => {
                waiting_for_memory();
                #[cfg(not(feature = "shuttle"))]
                {
                    if tokio::runtime::Handle::try_current().is_ok() {
                        tokio::time::sleep(pause).await;
                    } else {
                        std::thread::sleep(pause);
                    }
                }
                #[cfg(feature = "shuttle")]
                {
                    let _ = pause;
                    shuttle::thread::yield_now();
                }
                pause = (pause * 2).min(RETRY_MOST);
            }
            Err(slabs::NoMemory) => return (Err(slabs::NoMemory), held),
        }
    }
}

/// cladefs: how many times page-ins waited for memory ([`waiting_for_memory`]).
// The process's count, every simulated host's together, as a process's metrics are.
pub(super) static WAITS_FOR_MEMORY: AtomicU64 = AtomicU64::new(0);

/// cladefs: says a page-in waits for memory, the host's full and relief having found nothing to
/// free: at most once every 10 s, with how many waits since, as a full host makes many (board 5662).
pub(super) fn waiting_for_memory() {
    // When the process last said its page-ins wait: one warning for every host, at most every 10 s.
    static SAID_AT: AtomicU64 = AtomicU64::new(0);
    let waited = WAITS_FOR_MEMORY.fetch_add(1, Ordering::Relaxed) + 1;
    // madsim supplies the virtual clock through clock_gettime and gettimeofday.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let said = SAID_AT.load(Ordering::Relaxed);
    if now >= said + 10
        && SAID_AT.compare_exchange(said, now, Ordering::Relaxed, Ordering::Relaxed).is_ok()
    {
        log::warn!("cladefs: page-ins wait for memory, the host's full: {waited} waits so far");
    }
}

/// A page-in found no memory of its arena to read into.
#[derive(Debug, thiserror::Error)]
#[error("no memory to read into")]
pub(super) struct NoPages;

/// The errno a page-in that failed with `error` fails its readers with: `ENOENT` for an extent
/// the cell doesn't hold, `ENOMEM` for want of memory, `EACCES` for revoked keys, `EIO` for the
/// rest.
pub(super) fn read_errno(error: &anyhow::Error) -> Errno {
    if error.downcast_ref::<NoExtent>().is_some() {
        Errno::ENOENT
    } else if error.downcast_ref::<NoPages>().is_some() {
        Errno::ENOMEM
    } else if let Some(&errno) = error.downcast_ref::<Errno>() {
        errno
    } else {
        Errno::EIO
    }
}

/// Runs `page_in` on `cache`'s pager threads: under Shuttle, as a task of the test's run, which
/// its scheduler interleaves with the test's threads.
pub(super) fn spawn_page_in(
    cache: &Weak<ExtentCache>,
    page_in: impl std::future::Future<Output = ()> + Send + 'static,
) {
    #[cfg(feature = "shuttle")]
    {
        let _ = cache;
        drop(shuttle::future::spawn(page_in));
    }
    #[cfg(not(feature = "shuttle"))]
    if let Some(cache) = cache.upgrade() {
        drop(cache.pager().spawn(page_in));
    }
}

/// A cap raised to the most it comes to as an allocation fails under it: the page-in, hearing of the
/// failure only once the cap grows no more, tries again, as there is room now, whether it began
/// under the lower cap or the cap fell and rose again as it tried; and at that cap, full, it fails
/// rather than wait for good (reviews 1844 and 1846).
#[cfg(all(test, not(madsim), not(feature = "shuttle")))]
#[tokio::test]
async fn an_allocation_failing_as_the_cap_is_raised_is_tried_again() {
    use std::sync::atomic::AtomicBool;

    const LOW: u64 = slabs::SLAB;
    const MOST: u64 = 2 * slabs::SLAB;

    /// An allocation of a slab, as the governor looks at the host's memory around it.
    struct Governed {
        slabs: Arc<slabs::HostSlabs>,
        arena: ArenaId,
        /// Whether a look lowers the cap as the first try begins.
        dips: AtomicBool,
    }
    fn a_slab(governed: &Governed, wait: slabs::Wait) -> Result<PartSlab, slabs::NoMemory> {
        let Governed { slabs, arena, dips } = governed;
        if dips.swap(false, Ordering::Relaxed) {
            slabs.set_total_cap(Some(LOW), true);
        }
        let got = slabs.alloc(*arena, slabs::SLAB / slabs::page_size(), slabs::Wait::No);
        if got.is_err() && wait == slabs::Wait::Yes {
            // A look between the failure and the page-in's hearing of it.
            slabs.set_total_cap(Some(MOST), false);
        }
        got
    }
    for dips in [false, true] {
        let host = crate::Host::new();
        let slabs = host.slabs();
        let arena = slabs.create_arena().unwrap();
        match dips {
            false => slabs.set_total_cap(Some(LOW), true),
            true => slabs.set_total_cap(Some(MOST), false),
        }
        let governed =
            |dips: bool| Governed { slabs: slabs.clone(), arena, dips: AtomicBool::new(dips) };
        let _first = a_slab(&governed(false), slabs::Wait::No).unwrap();
        let second = with_memory(slabs, arena, governed(dips), a_slab).await.0;
        let _second = second.unwrap_or_else(|_| panic!("the raised cap has room (dips: {dips})"));
        assert!(with_memory(slabs, arena, governed(false), a_slab).await.0.is_err(), "full");
    }
}
