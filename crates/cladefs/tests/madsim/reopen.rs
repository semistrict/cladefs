// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: reopening anywhere (board 15001, doc-24's "Reopening anywhere"): after any step of a
//! random workload, right after an error or an injected fault too, a daemon started afresh on a
//! copy of what its end leaves (its disk as a kill of its process leaves it, the bucket's objects as
//! they landed) computes the state the live daemon holds of what it told uploaded, and of its part
//! cache. A difference is a bug: an
//! error, retry, resume or restart path left memory differing from what is stored, which a restart,
//! or the daemon's own next read of it, turns into another state (boards 14755, 14767, 14773: each
//! such a bug, found by reading the code).
//!
//! The world: one host, its part cache on two disks of a JBOD (`cache`, `cache1`, 24 KiB total so
//! incompressible 4 KiB blocks force real evictions), the bucket's requests failing and stalling as
//! every world's do, BUGGIFY on as the seed says. A guest-driven workload ([`Step`]) across
//! multiple tenants writes and commits at every level, frees, makes versions, opens and closes
//! cells, restores versions (some never made), forks, drops versions, deletes cells, forgets tenant
//! keys (`ForgetTenantKeys`), reads (through the part cache, for what restores inherit), and turns
//! faults on and off: the host's disk failing calls, a cache disk dying and coming back, the bucket
//! out of reach, and host crashes.
//!
//! A check ([`check`]), after a step as the seed says, more often after one that failed: at one
//! instant, what the live daemon holds ([`cladefs::cladefsd::held`]), a copy of its disk
//! ([`host_fs::copy_disk`]) and of the bucket's objects; a shadow daemon booted on them, at an
//! address of its own, its own bucket fault-free, sharing nothing with the live world; fresh
//! simulated guests open the same cells on the shadow. The check compares:
//!
//! - **The cells open**: each that the bucket has opens again, from the bucket alone; its kind is the
//!   live one's; and, if the live cell's last commit was told uploaded with nothing written or made a
//!   version since ([`Opened::decided`]), its extents and their lengths, its own and inherited bytes,
//!   its last commit's number and its versions' IDs. Not its capacity, which the control plane gives
//!   its taker, nor its head's epoch: a fresh daemon takes the head anew.
//! - **The part cache**: each disk's objects, by key, and the parts of each, and their bytes, as the
//!   shadow's cache finds them as it opens, before it reads or keeps anything: not as its boot
//!   leaves them, as an upload the boot goes on with, acknowledging segments the bucket already
//!   holds, adopts them into the small cache, evicting others' parts the live one keeps (board
//!   19027). Not their order of use, which
//!   a cache opening has from its files' times. Parts being written or punched, and objects being
//!   removed, are left out on both sides. An unwritten part whose 4 KiB filesystem blocks are all
//!   already allocated by a kept part of the same object (e.g. a small segment's tail) is
//!   indistinguishable from data to `SEEK_DATA` on reopen (`bucket_cell::cache::Shard::part`), so
//!   only parts covering an unshared 4 KiB block (or whole objects) count as discrepancies.
//! - **The KEKs**: each the live KMS keeps of a cell (made here, or unwrapped and held) is the
//!   cell's head's, unwrapped afresh by the shadow from the bucket's copy.
//! - **What a fresh start throws away**: every file or directory the shadow's boot and openings
//!   removed from the disk, but the live daemon's boot directories, which end with it, and the files
//!   of objects the shadow's part cache opened with, which its work evicted after (compared above, as
//!   it opened): what the live daemon left in its part cache that no state of its accounts for, and a
//!   restart drops.
//!
//! Left out, as what legitimately differs: what a fresh daemon starts empty and fills as it works
//! (the extent cache and its placements, kept cells, footprints of closed cells, connections,
//! quotas, weights, upload intervals and other settings the control API gives, which their callers
//! give again after a restart), its runtime state (disk health, governors, timers), and anything
//! of a cell not decided.
//!
//! Once the workload ends, the faults heal, every open cell commits uploaded, and a last check
//! runs.

use crate::sim::cluster;
use crate::sim::coverage_guards::SimCellKind;
use crate::sim::reopening::{self, Decided, Disks, Shadow};
use crate::{Home, Kept, Seat, connect, guest};
use bucket_cell::object_bucket::ObjectBucket;
use cladefs::cladefsd::Daemon;
use cladefs::cladefsd::control::proto::{
    DeleteCellRequest, DropVersionsRequest, ForgetTenantKeysRequest, ForkCellRequest,
    SyncCellRequest,
};
use cladefs::cladefsd::guest::Guest;
use cladefs::{CellId, Commit, Errno, ExtentId};
use madsim::rand::Rng as _;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// The host's part cache on two disks of a JBOD, each dying alone ([`Step::ShardDies`]), and
/// small (24 KiB across two shards), so that incompressible blocks trigger real evictions.
const KEPT: Kept = Kept { more_shards: 1, cache_bytes: Some(24 << 10), ..Kept::peers(1) };

/// The tenants the workload spreads cells across, so `ForgetTenantKeys` and per-tenant KEKs run.
const TENANTS: u64 = 3;

/// The host's placement token, which its shadows boot with too: theirs is its.
const HOST: u8 = 1;

/// How many steps a run takes.
const STEPS: usize = 80;

/// How often a step is checked after: and one that failed, more often, as what an error path left
/// is what the checks are for.
const CHECKED: f64 = 0.25;
const CHECKED_AFTER_FAILING: f64 = 0.6;

/// The most cells the workload has open at once.
const MOST_OPEN: usize = 4;

/// How long a run may take in the simulation's time: one takes a few minutes; past it, it is
/// hung, a finding as any other (a fifth of FoundationDB's simulation's finds were hangs).
const RUN_WITHIN: Duration = Duration::from_secs(3600);

/// How long the VM manager waits for a control call's answer before giving up on it, as its
/// deadline: a call to a host that died as it was answering is answered never.
const CALLED_WITHIN: Duration = Duration::from_secs(30);

/// The capacity of the cells the workload makes.
const CAPACITY: u64 = 64 << 20;

/// cladefs: board 15001: a daemon started afresh on what the live one left, at any step of a random
/// workload, computes the state the live one holds (the module's docs).
#[madsim::test]
async fn reopened_daemons_compute_what_live_ones_hold() {
    if let Err(found) = reopening().await {
        panic!("{found}");
    }
}

/// Board 16816 + review 947 #5456: a cell deleted or local fork given up before its head ever
/// landed leaves a `Head::FINAL` tombstone with empty `keks`. `Daemon::head_kek` must treat that
/// tombstone like a missing head (`Ok(None)`), while still rejecting a live head lacking
/// generation 1.
#[madsim::test]
async fn head_kek_treats_never_born_tombstone_as_absent_but_rejects_corrupt_live_head() {
    let (bucket, _) = crate::world();
    let (nodes, _) = crate::hosts_keeping(1, &bucket, KEPT);
    let _ended = crate::Ended(nodes.iter().map(|node| node.id()).collect());
    let host = nodes[0].id();
    let daemon = served(host, crate::STARTED_WITHIN).await.unwrap();
    let handle = madsim::runtime::Handle::current();
    let node = handle.get_node(host).unwrap();
    let check_bucket = bucket.clone();
    node.spawn(async move {
        use cladefs::cladefsd::held::HeadKek;
        let unborn = CellId { tenant: 1, id: 100 };
        assert!(
            bucket_cell::lifecycle::delete_fork(&*check_bucket, unborn, 0x42, (1, 0))
                .await
                .unwrap(),
            "delete_fork on absent head writes a never-born tombstone"
        );
        assert!(
            matches!(daemon.head_kek(unborn, 1).await.unwrap(), HeadKek::Absent),
            "never-born tombstone must be treated as absent"
        );

        let deleted_unborn = CellId { tenant: 1, id: 101 };
        bucket_cell::lifecycle::delete(&*check_bucket, deleted_unborn, 1, 0).await.unwrap();
        assert!(
            matches!(daemon.head_kek(deleted_unborn, 1).await.unwrap(), HeadKek::Absent),
            "deleted never-born tombstone must be treated as absent"
        );

        let shredded = CellId { tenant: 1, id: 103 };
        bucket_cell::lifecycle::create(&*check_bucket, shredded, 1).await.unwrap();
        bucket_cell::keys::shred(&*check_bucket, shredded).await.unwrap();
        assert!(
            matches!(daemon.head_kek(shredded, 1).await.unwrap(), HeadKek::Shredded),
            "shredded head must be reported as HeadKek::Shredded"
        );

        let live_without_kek = CellId { tenant: 1, id: 102 };
        bucket_cell::lifecycle::create(&*check_bucket, live_without_kek, 1).await.unwrap();
        let err = match daemon.head_kek(live_without_kek, 1).await {
            Err(err) => err,
            Ok(_) => panic!("live head missing KEK generation 1 must still error"),
        };
        assert!(err.contains("has no KEK of generation 1"), "unexpected error: {err}");
    })
    .await
    .unwrap();
}

/// Board 15027: a host whose part cache disk died serves on, that shard offline, and boots again,
/// the shard offline from the start: one disk of a JBOD dying, and a restart, take no host down;
/// once the disk returns, probes initialize the shard and bring it back online.
#[madsim::test]
async fn hosts_whose_cache_disk_died_boot_again() {
    let (bucket, _) = crate::world();
    let (nodes, roots) = crate::hosts_keeping(1, &bucket, KEPT);
    let _ended = crate::Ended(nodes.iter().map(|node| node.id()).collect());
    let host = nodes[0].id();
    served(host, crate::STARTED_WITHIN).await.unwrap();
    host_fs::faults::kill_disk(host, &roots[0].join("cache1"));
    crate::restart_host(host).await;
    let daemon =
        served(host, crate::STARTED_WITHIN).await.expect("a host with one cache disk dead boots");
    let held = daemon.held();
    let cache = held.part_cache.expect("part cache open in degraded mode");
    assert!(cache.shards[0].is_some(), "healthy shard 0 initialized");
    assert!(cache.shards[1].is_none(), "dead shard 1 starts offline/uninitialized");

    host_fs::faults::revive_disk(host, &roots[0].join("cache1"));
    let deadline = madsim::time::Instant::now() + Duration::from_secs(30);
    loop {
        let cache = daemon.held().part_cache.expect("part cache");
        if cache.shards.iter().all(Option::is_some) && cache.bytes.is_some() {
            break;
        }
        assert!(
            madsim::time::Instant::now() < deadline,
            "revived shard 1 did not initialize within 30s: {cache:?}"
        );
        madsim::time::sleep(Duration::from_millis(250)).await;
    }
}

/// A stalled or slow part-cache shard (`stall_disk` / `slow_disk`) blocks or slows only async
/// disk scopes touching that mount; operations on healthy shards and daemon control calls continue
/// serving until the stalled disk is released.
#[madsim::test]
async fn stalled_cache_disk_does_not_stall_healthy_host_or_shard() {
    let (bucket, _) = crate::world();
    let (nodes, roots) = crate::hosts_keeping(1, &bucket, KEPT);
    let _ended = crate::Ended(nodes.iter().map(|node| node.id()).collect());
    let host = nodes[0].id();
    let _daemon = served(host, crate::STARTED_WITHIN).await.unwrap();
    let handle = madsim::runtime::Handle::current();
    let node = handle.get_node(host).unwrap();

    let cache0 = roots[0].join("part-cache");
    let cache1_mount = roots[0].join("cache1");
    let cache1 = cache1_mount.join("part-cache");
    host_fs::faults::stall_disk(host, &cache1_mount);

    let stalled_path = cache1.join("stall-probe");
    let stalled_task = node.spawn(async move {
        host_fs::blocking_async(move || host_fs::write(&stalled_path, b"probe")).await.unwrap();
    });

    // Give the stalled task a chance to hit the stalled mount.
    madsim::time::sleep(Duration::from_millis(20)).await;
    assert!(!stalled_task.is_finished(), "task touching stalled cache1 must remain blocked");

    // Healthy shard cache0 completes promptly while cache1 is stalled.
    let healthy_path = cache0.join("healthy-probe");
    node.spawn(async move {
        host_fs::blocking_async(move || host_fs::write(&healthy_path, b"ok")).await.unwrap();
    })
    .await
    .unwrap();
    assert!(!stalled_task.is_finished(), "stalled cache1 task stays blocked until unstalled");

    // Releasing the stall unblocks the waiting task promptly.
    host_fs::faults::unstall_disk(host, &cache1_mount);
    stalled_task.await.unwrap();

    // Slowing cache1 adds virtual latency only to scopes touching cache1, not cache0.
    let extra = Duration::from_millis(40);
    host_fs::faults::slow_disk(host, &cache1_mount, extra);
    let slow_path = cache1.join("slow-probe");
    let fast_path = cache0.join("fast-probe");
    let (slow_elapsed, fast_elapsed) = node
        .spawn(async move {
            let t0 = madsim::time::Instant::now();
            host_fs::blocking_async(move || host_fs::write(&slow_path, b"slow")).await.unwrap();
            let slow_elapsed = t0.elapsed();

            let t1 = madsim::time::Instant::now();
            host_fs::blocking_async(move || host_fs::write(&fast_path, b"fast")).await.unwrap();
            let fast_elapsed = t1.elapsed();
            (slow_elapsed, fast_elapsed)
        })
        .await
        .unwrap();
    host_fs::faults::heal_slow_disk(host, &cache1_mount);
    assert!(
        slow_elapsed >= extra,
        "slow cache1 op took only {slow_elapsed:?}, expected >= {extra:?}"
    );
    assert!(
        fast_elapsed < extra,
        "healthy cache0 op should not inherit cache1 delay: {fast_elapsed:?}"
    );
}

/// Board 19242: a JBOD shard that booted offline and ran `Shard::initialize()` before its
/// superseding reconciliation failed with `EIO` is still `Offline` and not ready; `held().part_cache`
/// must report that shard as `None` (not expose its raw pre-reconciliation walk), so `shadowed()`
/// does not compare an unreconciled live shard against a fault-free shadow's reconciled opening.
#[madsim::test]
async fn part_cache_reopen_check_waits_for_shard_cold_recovery() {
    let (bucket, faults, objects) = crate::world_of_objects();
    faults.set(bucket_cell::faults::Odds::NONE);
    let (nodes, roots) = crate::hosts_keeping(1, &bucket, KEPT);
    let _ended = crate::Ended(nodes.iter().map(|node| node.id()).collect());
    let host = nodes[0].id();
    let world = World { host, root: roots[0].clone(), objects, faults };
    let daemon = served(host, crate::STARTED_WITHIN).await.unwrap();

    // Upload segments until shard 1 (`cache1`) caches at least one object.
    let guest = world.guest().await.unwrap();
    let cell_id = guest.open_new(1, CAPACITY).await.unwrap();
    let cell = CellId { tenant: 1, id: cell_id };
    let mut seq = 0u64;
    let key_on_shard1 = loop {
        let extent = ExtentId { cell: cell.id, sequence: seq };
        seq += 1;
        guest.write(extent, 0, &block_for(cell, seq)).await.unwrap();
        guest.commit(Commit::Uploaded).await.unwrap();
        let cache = daemon.held().part_cache.expect("part cache");
        if let Some(key) = cache.shards[1].as_ref().and_then(|m| m.keys().next()).cloned() {
            break key;
        }
        assert!(seq < 32, "expected at least one uploaded segment to land on shard 1");
    };
    guest.close();

    // Sync `key_on_shard1` and its ancestor dirs on `cache1` so it survives the simulated power
    // loss in `restart_host` and is actually walked by `Shard::initialize()` during recovery.
    let cache1_parts = roots[0].join("cache1/part-cache/cladefs-parts");
    let key_file = cache1_parts.join(&key_on_shard1);
    let handle = madsim::runtime::Handle::current();
    let node = handle.get_node(host).unwrap();
    node.spawn(async move {
        host_fs::blocking_async(move || {
            host_fs::File::open(&key_file).unwrap().sync_all().unwrap();
            let mut dir = key_file.parent();
            while let Some(parent) = dir {
                host_fs::sync_dir(parent).unwrap();
                if parent == cache1_parts {
                    break;
                }
                dir = parent.parent();
            }
        })
        .await;
    })
    .await
    .unwrap();

    // Kill shard 1 and restart the host so shard 1 boots offline (`Uninitialized`).
    let cache1 = roots[0].join("cache1");
    host_fs::faults::kill_disk(host, &cache1);
    crate::restart_host(host).await;
    let daemon = served(host, crate::STARTED_WITHIN).await.unwrap();
    let booted = daemon.held().part_cache.expect("part cache");
    assert!(!booted.initialized[1], "dead shard 1 must start Uninitialized");
    assert!(booted.shards[1].is_none());

    // Place a superseding marker for `key_on_shard1` on shard 0 (as an adoption on shard 0 would
    // while shard 1 was offline), then fault shard 0's `cladefs-superseding/` directory so shard 1's
    // recovery probe initializes shard 1 from disk and fails reconciliation with EIO.
    let sup0 = roots[0].join("part-cache/cladefs-superseding");
    let marker_hex: String = key_on_shard1.bytes().map(|b| format!("{b:02x}")).collect();
    let marker_path = sup0.join(&marker_hex);
    let node = handle.get_node(host).unwrap();
    node.spawn(async move {
        host_fs::blocking_async(move || {
            host_fs::create_dir_all(marker_path.parent().unwrap()).unwrap();
            host_fs::write(&marker_path, b"").unwrap();
        })
        .await;
    })
    .await
    .unwrap();
    host_fs::faults::kill_disk(host, &sup0);
    host_fs::faults::revive_disk(host, &cache1);

    // Wait past one probe interval (5s) so shard 1 initializes from disk and fails reconciliation.
    madsim::time::sleep(Duration::from_secs(6)).await;

    // Heal shard 0's `cladefs-superseding/` so the shadow boots fault-free, then immediately run
    // `shadowed()` before the next 5s probe interval completes shard 1's recovery.
    host_fs::faults::revive_disk(host, &sup0);
    let mid = daemon.held().part_cache.expect("part cache");
    assert!(
        mid.initialized[1],
        "shard 1 must have completed Shard::initialize() and entered Reconciling: {mid:?}"
    );
    assert!(
        mid.shards[1].is_none(),
        "unreconciled shard 1 must stay None in held().part_cache: {mid:?}"
    );
    assert!(mid.bytes.is_none(), "part cache bytes must be None while shard 1 is recovering");
    let found = shadowed(&world, 0, &BTreeMap::new()).await.unwrap();
    assert!(found.is_empty(), "reopen check failed during shard 1 cold recovery: {found:#?}");

    // Wait for the next probe to finish reconciliation and budget enforcement.
    let deadline = madsim::time::Instant::now() + Duration::from_secs(30);
    loop {
        let cache = daemon.held().part_cache.expect("part cache");
        if cache.shards.iter().all(Option::is_some) && cache.bytes.is_some() {
            assert!(
                !cache.shards[1].as_ref().unwrap().contains_key(&key_on_shard1),
                "reconciled shard 1 must have dropped superseded key {key_on_shard1}"
            );
            break;
        }
        assert!(
            madsim::time::Instant::now() < deadline,
            "shard 1 did not finish recovery within 30s: {cache:?}"
        );
        madsim::time::sleep(Duration::from_millis(250)).await;
    }
    let found = shadowed(&world, 1, &BTreeMap::new()).await.unwrap();
    assert!(found.is_empty(), "reopen check failed after shard 1 recovered: {found:#?}");
}

/// Board 15049: a failed part-cache eviction (`Evicted::Punch` / `Evicted::Remove` EIO) restores
/// parts or objects to memory (or queues pending removal) so nothing is left unaccounted on disk.
#[test]
fn part_cache_failed_evictions_leave_nothing_unaccounted_on_disk() {
    replays(18, "the part cache holds ");
}

/// Board 15050 used to require a retry queue. Any version directory
/// left by this workload is now unaccounted, even before the next retry.
#[test]
fn version_reads_leave_no_directories_for_a_fresh_daemon() {
    replays(123, "/cladefs-versions/");
}

/// Board 15051: empty parent directories under `cladefs-parts/` left by evictions (`Files::remove`)
/// or failed `create`/`rename` are pruned immediately rather than leaking until restart.
#[test]
fn part_cache_empty_directories_do_not_leak_until_restart() {
    replays(1, "/cladefs-parts/tenants/");
}

/// Board 15110: `local_cell::upload::Uploader::drop_versions` calls `cell.forget_versions(ids)`
/// before `writer.drop_versions` and `self.uploaded(commit)` succeed; when upload fails (e.g. EIO
/// recording WAL ack), the live daemon forgets the local version in memory while its cut remains
/// in the unacknowledged local segment footer on disk, so a fresh daemon resurrects it.
#[test]
fn failed_local_version_drops_do_not_forget_versions_in_memory() {
    replays(139, "'s versions: ");
}

/// What a run says on its standard output before each finding, on a line: what a sweep reads.
const FOUND: &str = "cladefs-madsim-reopen found: ";

/// How long a sweep lets a seed's run take, in real time, before it kills it: a run takes a
/// second or so.
const SEED_TIME: Duration = Duration::from_secs(120);

/// cladefs: the reopening over `CLADEFS_MADSIM_SEEDS` seeds (200 unless said) from
/// `MADSIM_TEST_SEED`'s (1 unless said), each a run of
/// [`reopened_daemons_compute_what_live_ones_hold`] in a process of its own, as that seed's
/// `MADSIM_TEST_SEED=N` replays it, as many at once as the host has CPUs (board 15001): each kind
/// of finding said, with how many seeds found it and the first, and the seeds whose run ended
/// otherwise (a crash, past its time). What measures what the check finds, as the rule searches
/// measure what the attrition does.
#[test]
#[ignore = "measures the reopening over many seeds (board 15001)"]
fn reopen_sweep() {
    let test = crate::test_path(module_path!(), "reopened_daemons_compute_what_live_ones_hold");
    let var = |name: &str, or: u64| std::env::var(name).map_or(or, |value| value.parse().unwrap());
    let first = var("MADSIM_TEST_SEED", 1);
    let seeds = first..first + var("CLADEFS_MADSIM_SEEDS", 200);
    let binary = std::env::current_exe().unwrap();
    let next = std::sync::Mutex::new(seeds.clone());
    let ran = std::sync::Mutex::new(BTreeMap::new());
    let at_once = std::thread::available_parallelism().map_or(4, |cpus| cpus.get());
    std::thread::scope(|scope| {
        for _ in 0..at_once {
            scope.spawn(|| {
                while let Some(seed) = next.lock().unwrap().next() {
                    let output = seed_run(&binary, &test, seed);
                    ran.lock().unwrap().insert(seed, output);
                }
            });
        }
    });
    // Each kind of finding: its words, IDs and numbers left out, with the seeds that found it.
    let mut kinds: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut ended_otherwise = Vec::new();
    for (seed, output) in ran.into_inner().unwrap() {
        let Some(output) = output else {
            ended_otherwise.push(seed);
            continue;
        };
        let found = output.lines().filter_map(|line| Some(line.split_once(FOUND)?.1));
        for kind in found.map(kind).collect::<BTreeSet<String>>() {
            kinds.entry(kind).or_default().push(seed);
        }
    }
    eprintln!("{} seeds from {first}", seeds.end - first);
    for (kind, seeds) in &kinds {
        eprintln!("{:5} seeds, first {}: {kind}", seeds.len(), seeds[0]);
    }
    eprintln!("crashed or ran past their time: {ended_otherwise:?}");
}

/// Runs `test` of `binary` at `seed`, in a process of its own: what it said on its standard
/// output, if it passed or failed, none if it crashed otherwise or ran past [`SEED_TIME`].
fn seed_run(binary: &Path, test: &str, seed: u64) -> Option<String> {
    use std::io::Read as _;
    let mut child = std::process::Command::new(binary)
        .args(["--exact", test, "--nocapture", "--test-threads", "1"])
        .env("MADSIM_TEST_SEED", seed.to_string())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let reading = std::thread::spawn(move || {
        let mut said = String::new();
        // What it said before it went, whatever ended it.
        let _ = stdout.read_to_string(&mut said);
        said
    });
    let deadline = std::time::Instant::now() + SEED_TIME;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() > deadline {
            eprintln!("seed {seed} of {test} ran past {SEED_TIME:?}: killed");
            child.kill().unwrap();
            child.wait().unwrap();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let said = reading.join().unwrap();
    // libtest's: 0 passed, 101 failed (its findings); any other, a crash.
    matches!(status.code(), Some(0 | 101)).then_some(said)
}

/// Runs the reopening at `seed` in a process of its own, as [`reopen_sweep`] runs each, and fails
/// if any of its findings says `said`: the reproducer of an open bug the reopening found, a seed
/// that replays it, ignored until the bug's fix. A change anywhere may move what a seed does: one
/// that no longer finds its bug before the fix is replaced by one a sweep shows does.
fn replays(seed: u64, said: &str) {
    let test = crate::test_path(module_path!(), "reopened_daemons_compute_what_live_ones_hold");
    let output = seed_run(&std::env::current_exe().unwrap(), &test, seed);
    let output = output.unwrap_or_else(|| panic!("seed {seed}'s run crashed or ran past its time"));
    let found = output.lines().filter_map(|line| Some(line.split_once(FOUND)?.1));
    let found: Vec<&str> = found.filter(|finding| finding.contains(said)).collect();
    assert!(found.is_empty(), "seed {seed} found {said:?}: {found:#?}");
}

/// The kind of `finding`: what it says past which check found it after which step, each word
/// holding a digit (a number, an ID, a key) left out.
fn kind(finding: &str) -> String {
    let said = finding.split_once("): ").map_or(finding, |(_, said)| said);
    let mut kind = String::new();
    let mut word = String::new();
    let end = |word: &mut String, kind: &mut String| {
        match word.chars().any(|c| c.is_ascii_digit()) {
            true => kind.push('#'),
            false => kind.push_str(word),
        }
        word.clear();
    };
    for c in said.chars() {
        match c.is_ascii_alphanumeric() {
            true => word.push(c),
            false => {
                end(&mut word, &mut kind);
                kind.push(c);
            }
        }
    }
    end(&mut word, &mut kind);
    kind
}

/// The run (the module's docs): what its checks found, if anything.
pub(crate) async fn reopening() -> Result<(), String> {
    let (bucket, faults, objects) = crate::world_of_objects();
    let (nodes, roots) = crate::hosts_keeping(1, &bucket, KEPT);
    let _ended = crate::Ended(nodes.iter().map(|node| node.id()).collect());
    let world = Arc::new(World { host: nodes[0].id(), root: roots[0].clone(), objects, faults });
    // The workload drives the host from the VM manager's node, which outlives the host's crashes.
    let manager = crate::manager();
    let at = Arc::new(std::sync::Mutex::new(String::from("its start")));
    let running = manager.spawn(run(world, at.clone()));
    let found = match madsim::time::timeout(RUN_WITHIN, running).await {
        Ok(found) => found.map_err(|err| format!("the workload: {err}"))?,
        Err(_) => {
            let hung = format!("the workload ran past {RUN_WITHIN:?}, at {}", at.lock().unwrap());
            println!("{FOUND}{hung}");
            vec![hung]
        }
    };
    match found.is_empty() {
        true => Ok(()),
        false => Err(found.join("\n")),
    }
}

/// What the workload and its checks work on.
struct World {
    /// The host's node.
    host: madsim::task::NodeId,
    /// Its root, on its disk.
    root: PathBuf,
    /// The bucket's objects, as they landed, behind its faults.
    objects: Arc<object_store::memory::InMemory>,
    faults: Arc<bucket_cell::faults::Gate>,
}

impl World {
    /// A guest of the host's daemon, once it serves: its connection the host's, gone with it.
    async fn guest(&self) -> Result<Guest, String> {
        let host = madsim::runtime::Handle::current().get_node(self.host).unwrap();
        host.spawn(guest()).await.map_err(|err| format!("the host went: {err}"))
    }

    /// Has the host take `cell` from the bucket, as the control plane does once its daemon started
    /// anew, without it.
    async fn take(&self, cell: CellId) -> Result<(), Errno> {
        let of = (SimCellKind::Disk, CAPACITY);
        reopening::taken_from_the_bucket(cluster::host_ip(HOST), HOST.into(), cell, of).await
    }

    /// A guest with `cell` open, which the host takes from the bucket if it has it no more.
    async fn opening(&self, cell: CellId) -> Result<Result<Guest, Errno>, String> {
        let guest = self.guest().await?;
        let mut opened = guest.open_cell(cell).await;
        if opened == Err(Errno::ENOENT) {
            opened = match self.take(cell).await {
                Ok(()) => guest.open_cell(cell).await,
                Err(errno) => Err(errno),
            };
        }
        Ok(opened.map(|_| guest))
    }
}

/// A cell the workload has open, through a guest of its own.
struct Opened {
    guest: Guest,
    cell: CellId,
    /// The blocks written and told uploaded, not freed since, by their extents: of its own, and
    /// those it inherits.
    blocks: BTreeMap<ExtentId, Vec<u8>>,
    /// The blocks written and committed ordered since: uploaded with the next commit told so, and
    /// what a crash before it may lose.
    ordered: BTreeMap<ExtentId, Vec<u8>>,
    /// Whether its last commit was told uploaded, and nothing was written, freed or made a version
    /// since, nor failed: what a fresh daemon finds in the bucket as the live cell has it.
    decided: bool,
    /// Whether the bucket is known to have the cell: one made on its host (a new one, a fork) is
    /// there from its head's making on, which a commit told uploaded or a sync waits for. Its
    /// daemon ending before loses the cell, as the Ordered level allows (doc-33 "Cells made off the
    /// bucket path", board 16370).
    durable: bool,
}

impl Opened {
    /// Its last commit told uploaded, nothing since: what it committed ordered uploaded with it, its
    /// state decided, the cell in the bucket.
    fn at_rest(&mut self) {
        self.blocks.append(&mut self.ordered);
        self.decided = true;
        self.durable = true;
    }

    /// A cell `guest` opened, holding `blocks` the workload knows of, `durable` or not yet. What of
    /// it is uploaded, only a commit from here on tells.
    fn opened(
        guest: Guest,
        cell: CellId,
        blocks: BTreeMap<ExtentId, Vec<u8>>,
        durable: bool,
    ) -> Self {
        Self { guest, cell, blocks, ordered: BTreeMap::new(), decided: false, durable }
    }
}

/// A cell the workload made and closed, or forked, not deleted.
#[derive(Clone, Copy, Debug)]
struct Closed {
    cell: CellId,
    /// Whether the bucket has it ([`Opened::durable`]) as far as the workload knows: one made on its
    /// host closed before a commit told uploaded may go with its daemon yet, as may a ForkCell's
    /// child (a local fork, its protocol in the background).
    durable: bool,
}

/// What the workload has made and holds.
#[derive(Default)]
struct Run {
    open: Vec<Opened>,
    /// The cells made and closed, or forked, not deleted.
    closed: Vec<Closed>,
    /// The versions made, of which cell, with the blocks they hold.
    versions: Vec<(CellId, u64, BTreeMap<ExtentId, Vec<u8>>)>,
    /// What the host's disk's calls fail at now.
    disk: Option<host_fs::faults::Odds>,
    /// Whether the second cache disk is dead.
    shard_dead: bool,
    /// How many checks ran.
    checks: usize,
    found: Vec<String>,
}

/// A step of the workload.
#[derive(Clone, Copy, Debug)]
enum Step {
    Write,
    Free,
    Version,
    OpenNew,
    Restore,
    Fork,
    Close,
    Reopen,
    DropVersion,
    Delete,
    Read,
    Sync,
    ForgetTenant,
    DiskFaults,
    ShardDies,
    BucketOut,
    Crash,
}

impl Step {
    /// The steps, each with its weight.
    const ALL: [(Step, u32); 17] = [
        (Step::Write, 28),
        (Step::Free, 6),
        (Step::Version, 8),
        (Step::OpenNew, 4),
        (Step::Restore, 7),
        (Step::Fork, 4),
        (Step::Close, 5),
        (Step::Reopen, 4),
        (Step::DropVersion, 4),
        (Step::Delete, 3),
        (Step::Read, 10),
        (Step::Sync, 4),
        (Step::ForgetTenant, 3),
        (Step::DiskFaults, 3),
        (Step::ShardDies, 3),
        (Step::BucketOut, 2),
        (Step::Crash, 3),
    ];

    /// One, as the seed draws it.
    fn drawn() -> Step {
        let total: u32 = Self::ALL.iter().map(|(_, weight)| weight).sum();
        let mut at = madsim::rand::thread_rng().gen_range(0..total);
        for (step, weight) in Self::ALL {
            if at < weight {
                return step;
            }
            at -= weight;
        }
        unreachable!("a draw below the weights' total")
    }
}

/// The workload, from the VM manager's node: its steps, each checked after as the seed says, then the
/// heal and a last check. What the checks found.
async fn run(world: Arc<World>, at: Arc<std::sync::Mutex<String>>) -> Vec<String> {
    let mut run = Run::default();
    if let Err(failed) = served(world.host, crate::STARTED_WITHIN).await {
        let finding = format!("check 0, at its start: {failed}");
        println!("{FOUND}{finding}");
        return vec![finding];
    }
    // A cell to begin with.
    if let Err(failed) = step(&world, &mut run, Step::OpenNew).await {
        log::info!("reopen: the first cell: {failed}");
    }
    for number in 0..STEPS {
        let drawn = Step::drawn();
        *at.lock().unwrap() = format!("step {number} ({drawn:?})");
        let failed = match step(&world, &mut run, drawn).await {
            Ok(()) => false,
            Err(failed) => {
                log::info!("reopen: step {number} ({drawn:?}) failed: {failed}");
                true
            }
        };
        let odds = if failed { CHECKED_AFTER_FAILING } else { CHECKED };
        if madsim::rand::thread_rng().gen_bool(odds) {
            let after =
                format!("step {number} ({drawn:?}{})", if failed { ", failed" } else { "" });
            *at.lock().unwrap() = format!("a check after {after}");
            check(&world, &mut run, &after).await;
        }
    }
    *at.lock().unwrap() = String::from("the heal");
    heal(&world, &mut run).await;
    *at.lock().unwrap() = String::from("the check after the heal");
    check(&world, &mut run, "the heal").await;
    run.found
}

/// Takes `step`: `Err` if it failed, as the daemon or the bucket refused it.
async fn step(world: &World, run: &mut Run, step: Step) -> Result<(), String> {
    let mut rng = madsim::rand::thread_rng();
    match step {
        Step::Write => {
            let Some(opened) = pick_mut(&mut run.open) else { return Ok(()) };
            write(opened, rng.gen_range(1..=3)).await
        }
        Step::Free => {
            let Some(opened) = pick_mut(&mut run.open) else { return Ok(()) };
            free(opened).await
        }
        Step::Version => {
            let Some(opened) = pick_mut(&mut run.open) else { return Ok(()) };
            // Made or not, the bucket has it with the next commit told uploaded.
            opened.decided = false;
            let made = opened.guest.make_version().await;
            let version =
                made.map_err(|errno| format!("a version of cell {}: {errno:?}", opened.cell))?;
            // What the cell held so far, its ordered commits too.
            let mut held = opened.blocks.clone();
            held.extend(opened.ordered.clone());
            let made = (opened.cell, version, held);
            run.versions.push(made);
            Ok(())
        }
        Step::OpenNew if run.open.len() < MOST_OPEN => {
            let tenant = rng.gen_range(0..TENANTS);
            let guest = world.guest().await?;
            let id =
                guest.open_new(tenant, CAPACITY).await.map_err(|errno| format!("{errno:?}"))?;
            let cell = CellId { tenant, id };
            // Made on the host, its head made in the background: durable once that is done.
            run.open.push(Opened::opened(guest, cell, BTreeMap::new(), false));
            Ok(())
        }
        Step::Restore if run.open.len() < MOST_OPEN => {
            let Some((from, version, blocks)) = pick(&run.versions).cloned() else {
                return Ok(());
            };
            // A version never made, now and then: refused, and leaving nothing behind (board
            // 14767).
            let (version, blocks) = match rng.gen_range(0..10) {
                0 => (version + 1_000_000, BTreeMap::new()),
                1 => (u64::MAX, BTreeMap::new()),
                _ => (version, blocks),
            };
            let guest = world.guest().await?;
            let restored = guest.open_forked(from.tenant, from, version, CAPACITY).await;
            let id = restored.map_err(|errno| format!("restoring {from}v{version}: {errno:?}"))?;
            let child = CellId { tenant: from.tenant, id };
            run.open.push(Opened::opened(guest, child, blocks, false));
            Ok(())
        }
        Step::Fork => {
            let Some(&(from, version, _)) = pick(&run.versions) else { return Ok(()) };
            let mut daemon = connect(HOST).await;
            let forking = ForkCellRequest {
                tenant: from.tenant,
                cell: from.id,
                version,
                ..ForkCellRequest::default()
            };
            let forked = daemon.fork_cell(forking).await;
            let child = forked.map_err(|status| format!("forking {from}v{version}: {status}"))?;
            // A local fork: its protocol in the background, the child gone with its daemon until the
            // child's head is made.
            let cell = CellId { tenant: from.tenant, id: child.into_inner().cell };
            run.closed.push(Closed { cell, durable: false });
            Ok(())
        }
        Step::Close => {
            if run.open.is_empty() {
                return Ok(());
            }
            let opened = run.open.swap_remove(rng.gen_range(0..run.open.len()));
            run.closed.push(Closed { cell: opened.cell, durable: opened.durable });
            opened.guest.close();
            Ok(())
        }
        Step::Reopen if run.open.len() < MOST_OPEN => {
            if run.closed.is_empty() {
                return Ok(());
            }
            let closed = run.closed.swap_remove(rng.gen_range(0..run.closed.len()));
            let Closed { cell, durable } = closed;
            match world.opening(cell).await? {
                Ok(guest) => {
                    // What it holds the workload knows not, written before it closed: none read.
                    run.open.push(Opened::opened(guest, cell, BTreeMap::new(), durable));
                    Ok(())
                }
                Err(errno) => {
                    run.closed.push(closed);
                    Err(format!("reopening {cell}: {errno:?}"))
                }
            }
        }
        Step::DropVersion => {
            if run.versions.is_empty() {
                return Ok(());
            }
            let (cell, version, _) = run.versions.swap_remove(rng.gen_range(0..run.versions.len()));
            let mut daemon = connect(HOST).await;
            let dropping =
                DropVersionsRequest { tenant: cell.tenant, cell: cell.id, versions: vec![version] };
            match daemon.drop_versions(dropping).await {
                Ok(_) => Ok(()),
                Err(status) => Err(format!("dropping {cell}v{version}: {status}")),
            }
        }
        Step::Delete => {
            if run.closed.is_empty() {
                return Ok(());
            }
            let closed = run.closed.swap_remove(rng.gen_range(0..run.closed.len()));
            let cell = closed.cell;
            let mut daemon = connect(HOST).await;
            match daemon.delete_cell(DeleteCellRequest { tenant: cell.tenant, cell: cell.id }).await
            {
                Ok(_) => Ok(()),
                Err(status) => {
                    run.closed.push(closed);
                    // Its to delete once it has it: the next time.
                    if cladefs::cladefsd::control::errno(&status) == Some(Errno::ENOENT) {
                        let taken = world.take(cell).await;
                        taken.map_err(|errno| format!("taking {cell} to delete it: {errno:?}"))?;
                    }
                    Err(format!("deleting {cell}: {status}"))
                }
            }
        }
        Step::Read => {
            let Some(opened) = pick_mut(&mut run.open) else { return Ok(()) };
            let Some((&extent, block)) = pick_entry(&opened.blocks) else { return Ok(()) };
            let read = opened.guest.read(extent, 0, block.len() as u64).await;
            let read = read.map_err(|errno| format!("reading {extent:?}: {errno:?}"))?;
            if read != *block {
                let cell = opened.cell;
                run.found.push(format!("cell {cell} read {extent:?} otherwise than committed"));
            }
            Ok(())
        }
        Step::Sync => {
            let Some(opened) = pick_mut(&mut run.open) else { return Ok(()) };
            let cell = opened.cell;
            let mut daemon = connect(HOST).await;
            match daemon.sync_cell(SyncCellRequest { tenant: cell.tenant, cell: cell.id }).await {
                // A cell told synced is in the bucket, its head made.
                Ok(_) => {
                    opened.durable = true;
                    Ok(())
                }
                Err(status) => Err(format!("syncing {cell}: {status}")),
            }
        }
        Step::ForgetTenant => {
            let tenant = rng.gen_range(0..TENANTS);
            let mut daemon = connect(HOST).await;
            let request = ForgetTenantKeysRequest { tenant, why: String::from("reopen workload") };
            daemon
                .forget_tenant_keys(request)
                .await
                .map_err(|status| format!("forgetting tenant {tenant}: {status}"))?;
            // Open cells of `tenant` were halted; their state is undecided until reopened.
            for opened in &mut run.open {
                if opened.cell.tenant == tenant {
                    opened.decided = false;
                }
            }
            Ok(())
        }
        Step::DiskFaults => {
            run.disk = match run.disk {
                None => Some(crate::DISK_FAULTS),
                Some(_) => None,
            };
            host_fs::faults::set(run.disk.unwrap_or(host_fs::faults::Odds::NONE));
            Ok(())
        }
        Step::ShardDies => {
            let shard = world.root.join("cache1");
            match run.shard_dead {
                false => host_fs::faults::kill_disk(world.host, &shard),
                true => host_fs::faults::revive_disk(world.host, &shard),
            }
            run.shard_dead = !run.shard_dead;
            Ok(())
        }
        Step::BucketOut => {
            let out = bucket_cell::faults::Odds { out_of_reach: 0.2, ..crate::ODDS };
            world.faults.set(out);
            madsim::time::sleep(Duration::from_millis(rng.gen_range(100..2000))).await;
            world.faults.set(crate::ODDS);
            Ok(())
        }
        Step::Crash => crash(world, run).await,
        // Too many open to open more.
        Step::OpenNew | Step::Restore | Step::Reopen => Ok(()),
    }
}

/// Kills the host's process at a moment the seed draws, a fork or a restore under way as it dies
/// now and then, and starts it again with its disk as the crash left it. Fresh simulated guests
/// reopen the cells, from the bucket.
async fn crash(world: &World, run: &mut Run) -> Result<(), String> {
    let mut rng = madsim::rand::thread_rng();
    let version = pick(&run.versions).map(|&(cell, version, _)| (cell, version));
    let under_way = match (rng.gen_range(0..3), version) {
        (0, Some((from, version))) => Some(madsim::task::spawn(async move {
            let forking = ForkCellRequest {
                tenant: from.tenant,
                cell: from.id,
                version,
                ..ForkCellRequest::default()
            };
            let forked = connect(HOST).await.fork_cell(forking).await;
            forked.map(|forked| CellId { tenant: from.tenant, id: forked.into_inner().cell }).ok()
        })),
        (1, Some((from, version))) => {
            let guest = world.guest().await?;
            Some(madsim::task::spawn(async move {
                guest
                    .open_forked(from.tenant, from, version, CAPACITY)
                    .await
                    .ok()
                    .map(|id| CellId { tenant: from.tenant, id })
            }))
        }
        _ => None,
    };
    madsim::time::sleep(Duration::from_micros(rng.gen_range(0..30_000))).await;
    crate::restart_host(world.host).await;
    // What it was doing told done or not: a child told made is the workload's to delete, lost
    // with the host if its making was not done.
    if let Some(task) = under_way
        && let Ok(Ok(Some(child))) = madsim::time::timeout(CALLED_WITHIN, task).await
    {
        run.closed.push(Closed { cell: child, durable: false });
    }
    for opened in std::mem::take(&mut run.open) {
        let cell = opened.cell;
        match world.opening(cell).await? {
            // What its last commits told uploaded left, which nothing since decides.
            Ok(guest) => {
                run.open.push(Opened { guest, decided: false, ordered: BTreeMap::new(), ..opened })
            }
            // One made here whose head had yet to be, gone with the daemon (doc-33).
            Err(errno) if !opened.durable => {
                log::info!(
                    "reopen: cell {cell}, not in the bucket yet, after the crash: {errno:?}"
                );
            }
            Err(errno) => {
                log::info!("reopen: cell {cell} after the crash: {errno:?}");
                run.closed.push(Closed { cell, durable: true });
            }
        }
    }
    Ok(())
}

/// Deterministic, incompressible 4 KiB block for `(cell, sequence)` so uploaded segments are at
/// least one filesystem block and fill the part cache enough to evict.
fn block_for(cell: CellId, sequence: u64) -> Vec<u8> {
    let mut state = cell
        .id
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(cell.tenant.wrapping_mul(0xbf58_476d_1ce4_e5b9))
        ^ sequence.wrapping_mul(0x94d0_49bb_1331_11eb)
        ^ 0xa076_1d64_78bd_642f;
    let mut block = Vec::with_capacity(4096);
    for _ in 0..4096 / 8 {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        block.extend_from_slice(&z.to_le_bytes());
    }
    block
}

/// Writes `count` blocks to `opened`'s cell from its next sequence on, then commits them at a
/// level the seed draws.
async fn write(opened: &mut Opened, count: u64) -> Result<(), String> {
    let cell = opened.cell;
    // Whatever goes wrong from here, the cell is decided again only by a commit told done.
    opened.decided = false;
    let first = opened.guest.next_sequence().await.map_err(|errno| format!("{errno:?}"))?;
    let mut written = Vec::new();
    for sequence in first..first + count {
        let extent = ExtentId { cell: cell.id, sequence };
        let block = block_for(cell, sequence);
        let wrote = opened.guest.write(extent, 0, &block).await;
        wrote.map_err(|errno| format!("writing {extent:?}: {errno:?}"))?;
        written.push((extent, block));
    }
    let level = match madsim::rand::thread_rng().gen_range(0..10) {
        0..5 => Commit::Ordered,
        _ => Commit::Uploaded,
    };
    let committed = opened.guest.commit(level).await;
    committed.map_err(|errno| format!("committing {level:?}: {errno:?}"))?;
    opened.ordered.extend(written);
    if level != Commit::Ordered {
        opened.at_rest();
    }
    Ok(())
}

/// Frees one of `opened`'s cell's own blocks, as the seed picks, and commits it uploaded.
async fn free(opened: &mut Opened) -> Result<(), String> {
    let cell = opened.cell.id;
    let own: Vec<ExtentId> =
        opened.blocks.keys().filter(|extent| extent.cell == cell).copied().collect();
    let Some(&extent) = pick(&own) else { return Ok(()) };
    opened.decided = false;
    opened.blocks.remove(&extent);
    opened.ordered.remove(&extent);
    opened.guest.free(extent).await.map_err(|errno| format!("freeing {extent:?}: {errno:?}"))?;
    opened
        .guest
        .commit(Commit::Uploaded)
        .await
        .map_err(|errno| format!("committing: {errno:?}"))?;
    opened.at_rest();
    Ok(())
}

/// Heals the faults, and has every open cell commit uploaded, trying again a while.
async fn heal(world: &World, run: &mut Run) {
    run.disk = None;
    host_fs::faults::set(host_fs::faults::Odds::NONE);
    if run.shard_dead {
        host_fs::faults::revive_disk(world.host, &world.root.join("cache1"));
        run.shard_dead = false;
    }
    world.faults.set(bucket_cell::faults::Odds::NONE);
    for opened in &mut run.open {
        for _ in 0..20 {
            // Decided as before once it is told done: a commit of nothing new decides nothing a
            // failure left undecided, whose outcome only a read would tell.
            match opened.guest.commit(Commit::Uploaded).await {
                Ok(()) => {
                    // Decided as before: but what it committed ordered is uploaded now.
                    let decided = opened.decided;
                    opened.at_rest();
                    opened.decided = decided;
                    break;
                }
                Err(errno) => {
                    log::info!("reopen: healing, cell {}'s commit: {errno:?}", opened.cell);
                    madsim::time::sleep(Duration::from_millis(500)).await;
                    // As its VM process does once its cell failed: opened again, its state as
                    // the cell has it, which nothing decided yet.
                    if let Err(errno) = reopened(world, opened).await {
                        log::info!("reopen: healing, cell {} again: {errno:?}", opened.cell);
                    }
                }
            }
        }
    }
    // Wait for background recovery (probing revived JBOD shards, draining pending part-cache
    // forgets, and verifying the cache is ready) before the post-heal check.
    if let Ok(live) = served(world.host, crate::STARTED_WITHIN).await {
        let deadline = madsim::time::Instant::now() + Duration::from_secs(30);
        loop {
            let held = live.held();
            let cache_ready = held
                .part_cache
                .as_ref()
                .is_none_or(|c| c.bytes.is_some() && c.shards.iter().all(Option::is_some));
            if cache_ready {
                break;
            }
            if madsim::time::Instant::now() >= deadline {
                if !cache_ready {
                    let finding = format!(
                        "after the heal: part cache did not finish recovering: {:?}",
                        held.part_cache
                    );
                    println!("{FOUND}{finding}");
                    run.found.push(finding);
                }
                break;
            }
            madsim::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

/// Opens `opened`'s cell again through a guest of its own, as its VM process does once its cell
/// failed, the one before closed: undecided, what the failure left unknown.
async fn reopened(world: &World, opened: &mut Opened) -> Result<(), String> {
    let guest = world.guest().await?;
    std::mem::replace(&mut opened.guest, guest).close();
    opened.decided = false;
    let open = opened.guest.open_cell(opened.cell).await;
    open.map(drop).map_err(|errno| format!("{errno:?}"))
}

/// One of `items`, as the seed picks.
fn pick<T>(items: &[T]) -> Option<&T> {
    (!items.is_empty()).then(|| &items[madsim::rand::thread_rng().gen_range(0..items.len())])
}

/// One of `items`, as the seed picks, to change.
fn pick_mut<T>(items: &mut [T]) -> Option<&mut T> {
    match items.len() {
        0 => None,
        len => Some(&mut items[madsim::rand::thread_rng().gen_range(0..len)]),
    }
}

/// One of `map`'s entries, as the seed picks.
fn pick_entry<K, V>(map: &BTreeMap<K, V>) -> Option<(&K, &V)> {
    match map.len() {
        0 => None,
        len => map.iter().nth(madsim::rand::thread_rng().gen_range(0..len)),
    }
}

/// A check (the module's docs), after `after`: what it found goes in `run.found`.
async fn check(world: &World, run: &mut Run, after: &str) {
    let number = run.checks;
    run.checks += 1;
    let decided: BTreeMap<CellId, Decided> = (run.open.iter())
        .map(|opened| (opened.cell, Decided { state: opened.decided, cell: opened.durable }))
        .collect();
    // The shadow's disk calls fail never: what a fresh daemon finds is the live one's state, not
    // the faults'.
    host_fs::faults::set(host_fs::faults::Odds::NONE);
    let found = match shadowed(world, number, &decided).await {
        Ok(found) => found,
        Err(failed) => vec![failed],
    };
    host_fs::faults::set(run.disk.unwrap_or(host_fs::faults::Odds::NONE));
    for finding in found {
        let finding = format!("check {number}, after {after}: {finding}");
        println!("{FOUND}{finding}");
        run.found.push(finding);
    }
}

/// The shadow of check `number`, booted on a copy of the host's disk and bucket taken at one
/// instant with what its daemon holds, and compared with it: what differs. `decided` says of each
/// cell the workload has open whether it is decided ([`Opened::decided`]).
async fn shadowed(
    world: &World,
    number: usize,
    decided: &BTreeMap<CellId, Decided>,
) -> Result<Vec<String>, String> {
    // Not between a crashed boot and the next, whose daemon holds nothing yet.
    let live = served(world.host, crate::STARTED_WITHIN).await?;
    // One instant, nothing awaited: what the live daemon holds, its disk, the bucket's objects.
    let held = live.held();
    let objects: Arc<dyn object_store::ObjectStore> = Arc::new(world.objects.fork());
    let bucket = Arc::new(ObjectBucket::new(objects, ""));
    let ip = reopening::shadow_ip(number);
    let seat = Seat { ip, token: u64::from(HOST), peers: Some(vec![ip]) };
    let root = world.root.clone();
    let shadow = node_local::build_node(
        |b| b.name(format!("shadow {number}")).ip(ip),
        move || {
            let (seat, root, home) = (seat.clone(), root.clone(), Home::Shared(bucket.clone()));
            async move { crate::boot_at(seat, &root, home, KEPT).await }
        },
    );
    host_fs::copy_disk(world.host, shadow.id());
    let before = host_fs::walk_disk(shadow.id());
    let disks = Disks {
        roots: vec![world.root.clone(), world.root.join("cache1")],
        part_cache: KEPT.shards(&world.root),
    };
    let compared = match served(shadow.id(), reopening::SHADOW_WITHIN).await {
        Ok(fresh) => {
            let shadow = Shadow { node: shadow.clone(), ip, daemon: fresh, before };
            shadow.compared(&held, decided, &disks, &BTreeSet::new()).await
        }
        Err(err) => Err(format!("the shadow: {err}")),
    };
    // Nothing else starts the shadow again: down, as its kill leaves it.
    assert!(node_local::kill(shadow.id()).await, "the shadow host started again as it was killed");
    host_fs::lose(shadow.id());
    crate::forget_daemon(shadow.id());
    compared
}

/// The daemon on `node`, once it serves, within `within`.
async fn served(node: madsim::task::NodeId, within: Duration) -> Result<Arc<Daemon>, String> {
    reopening::served(|| crate::daemon_on(node), within).await
}
