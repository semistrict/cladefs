// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefsd under madsim (doc-24, TASK-685.9), built with `--config=madsim`: daemons booted as
//! simulated hosts, each its own node with its own environment, sharing a bucket in memory, their
//! control and peer APIs on the simulated network, and the bucket's requests ordered and failed as
//! the seed says (`bucket_cell::faults::Seeded`). Here are the scenarios a test spells out, each
//! over many seeds; the worlds the fuzzer draws are `sim`'s, which `madsim_fuzz.rs` runs too.

#![cfg(madsim)]

#[global_allocator]
static ALLOCATOR: cladefs_core::heap::Bounded = cladefs_core::heap::Bounded;

#[path = "madsim/bench.rs"]
mod bench;
#[path = "common/budgets.rs"]
mod budgets;
#[path = "madsim/close_flush.rs"]
mod close_flush;
#[path = "madsim/cold_base.rs"]
mod cold_base;
#[path = "madsim/device.rs"]
mod device;
#[path = "madsim/gates.rs"]
mod gates;
#[path = "madsim/post_copy.rs"]
mod post_copy;
#[path = "madsim/read_only.rs"]
mod read_only;
#[path = "madsim/reopen.rs"]
mod reopen;
#[path = "sim/mod.rs"]
pub mod sim;
#[path = "madsim/sqlite.rs"]
mod sqlite;
#[path = "madsim/wal.rs"]
mod wal;

use bucket_cell::object_bucket::{GCS_REWRITE_EVERY, ObjectBucket};
use cladefs::cladefsd::control::proto::{
    CreateCellRequest, ForkCellRequest, ImportMemoryRequest, StatCellRequest, SyncCellRequest,
};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sim::cluster::*;
use sim::{Bound, within};

/// cladefs: what a world of GCS buckets is made of ([`gcs_world`]).
#[allow(dead_code)]
struct GcsWorld {
    bucket: Arc<ObjectBucket>,
    faults: Arc<bucket_cell::faults::Gate>,
    /// The simulated GCS's node.
    node: madsim::task::NodeId,
}

/// cladefs: [`world`], its bucket Cloud Storage's (doc-34, board 16533): the simulated GCS a node
/// of its own, never killed, as a cloud is no host's, serving the cold bucket `cells`, of `layout`;
/// its calls ordered and failed as the seed says by a gate of its own, as [`world`]'s bucket's are.
/// Hosts and harness alike reach it by its `gs://` URL through the production gRPC client, over
/// the simulated network: from the node each call is made on, cut off as it is.
fn gcs_world(layout: bucket_cell::gcs_server::Layout) -> GcsWorld {
    use bucket_cell::gcs_server::GcsServer;
    // Once a process: a determinism check runs the test twice in it.
    let _ = cladefs::cladefsd::logging::to_stderr();
    bucket_cell::buggify::enable(madsim::runtime::Handle::current().seed());
    drop(bucket_cell::buggify::violations());
    let server = Arc::new(GcsServer::new(&[("cells", layout)]));
    let address: SocketAddr = GCS_ADDRESS.parse().unwrap();
    server.at(address);
    let serving = server.clone();
    let node = madsim::runtime::Handle::current()
        .create_node()
        .name("gcs")
        .ip(address.ip())
        .init(move || serving.serving())
        .build();
    let faults = Arc::new(bucket_cell::faults::Gate::new(madsim::rand::random(), ODDS));
    madsim::task::spawn(faults.clone().schedule(SCHEDULED_EVERY));
    server.gate("cells", faults.clone());
    let bucket = Arc::new(server.reached("cells", ""));
    GcsWorld { bucket, faults, node: node.id() }
}

/// cladefs: cuts `host` off the simulated GCS's node, `cloud`, a while, both ways, as the seed
/// says: its buckets out of reach to it alone (doc-34), through the run's `cuts`. The heal mends it
/// if aborted first.
#[allow(dead_code)]
fn cut_from(
    host: madsim::task::NodeId,
    cloud: madsim::task::NodeId,
    cut: Arc<std::sync::atomic::AtomicBool>,
    cuts: Cuts,
) -> madsim::task::JoinHandle<()> {
    use madsim::rand::Rng as _;
    madsim::task::spawn(async move {
        let after = Duration::from_millis(madsim::rand::thread_rng().gen_range(0..2000));
        madsim::time::sleep(after).await;
        cut.store(true, std::sync::atomic::Ordering::Relaxed);
        let held = cuts.both_ways(host, cloud);
        let mended = Duration::from_millis(madsim::rand::thread_rng().gen_range(100..5000));
        madsim::time::sleep(mended).await;
        drop(held);
    })
}

/// Hosts 1 to `count`, booted, their cell directories under [`ROOTS`]' `hostN`, their cells in
/// `bucket`: their nodes, and their roots.
fn hosts(
    count: u8,
    bucket: &Arc<ObjectBucket>,
) -> (Vec<madsim::runtime::NodeHandle>, Vec<PathBuf>) {
    hosts_keeping(count, bucket, Kept::NONE)
}

/// Hosts as [`hosts`] makes them, keeping what `kept` says.
fn hosts_keeping(
    count: u8,
    bucket: &Arc<ObjectBucket>,
    kept: Kept,
) -> (Vec<madsim::runtime::NodeHandle>, Vec<PathBuf>) {
    sim::cluster::hosts_keeping(count, bucket, kept)
}

/// A guest of this host's daemon, once it serves.
async fn guest() -> cladefs::cladefsd::guest::Guest {
    let daemon = loop {
        if let Some(daemon) = current_daemon().filter(|d| d.serving()) {
            break daemon;
        }
        madsim::time::sleep(Duration::from_millis(100)).await;
    };
    cladefs::cladefsd::guest::Guest::connect(&daemon).unwrap()
}

/// The VM manager's node, which calls the hosts' control APIs.
fn manager() -> madsim::runtime::NodeHandle {
    sim::cluster::manager_node()
}

#[madsim::test]
async fn two_daemons_boot_as_hosts_and_one_takes_the_others_cell() {
    let (bucket, _) = world();
    let (_nodes, _roots) = hosts(2, &bucket);
    let client = manager();
    client
        .spawn(async move {
            let mut one = connect(1).await;
            let made = one
                .create_cell(CreateCellRequest {
                    capacity: 64 << 20,
                    kind: cladefs::cladefsd::control::proto::CellKind::Disk.into(),
                    ..CreateCellRequest::default()
                })
                .await
                .unwrap()
                .into_inner();
            one.sync_cell(SyncCellRequest { tenant: made.tenant, cell: made.cell }).await.unwrap();
            let mut two = connect(2).await;
            let taken = two
                .create_cell(CreateCellRequest {
                    capacity: 64 << 20,
                    token: Some(2),
                    tenant: made.tenant,
                    cell: made.cell,
                    kind: cladefs::cladefsd::control::proto::CellKind::Disk.into(),
                    ..CreateCellRequest::default()
                })
                .await
                .unwrap()
                .into_inner();
            assert_eq!((taken.tenant, taken.cell), (made.tenant, made.cell));
            let stat = two.stat_cell(StatCellRequest { tenant: made.tenant, cell: made.cell });
            assert_eq!(stat.await.unwrap().into_inner().capacity, 64 << 20);
        })
        .await
        .unwrap();
}

/// Board 16305 (doc-33, "Cells made off the bucket path"; the spec's `recordBeforeUpload`): a cell
/// made on its host, through its control API or by a VM's opening, opens before its head is
/// created, in its final form, in the background, which its uploads wait for. Its host killed at
/// any moment, before its head lands, as it uploads or after, the collector passing over the
/// bucket meanwhile: the bucket holds nothing of the cell, or its head with whatever else, never
/// its segments without it; and a cell whose head landed another host takes, its recovery finding
/// nothing lost. A cell whose host was killed before its head landed is made by that host's next
/// boot, its making kept on its disk (board 18522), then taken as any.
#[madsim::test]
async fn cells_made_on_their_hosts_reach_the_bucket_head_first() {
    use madsim::rand::Rng as _;
    let (bucket, _) = world();
    let (nodes, _roots) = hosts(2, &bucket);
    let handle = madsim::runtime::Handle::current();
    let collector = collector(&bucket);
    let passes = {
        let bucket = bucket.clone();
        collector.spawn(async move {
            for holder in 1..=u64::MAX {
                let after = madsim::rand::thread_rng().gen_range(50..500);
                madsim::time::sleep(Duration::from_millis(after)).await;
                collect_pass(&bucket, holder).await;
            }
        })
    };
    let manager = manager();
    for round in 0..6u64 {
        let host = handle.get_node(nodes[0].id()).unwrap();
        // Made through the control API, or by a VM's opening, as the seed says.
        let by_control = madsim::rand::thread_rng().gen_bool(0.5);
        let (made, making) = futures::channel::oneshot::channel();
        let writing = host.spawn(async move {
            let guest = guest().await;
            let cell = if by_control {
                let mut daemon = connect(1).await;
                let request = CreateCellRequest {
                    capacity: 64 << 20,
                    kind: cladefs::cladefsd::control::proto::CellKind::Disk.into(),
                    ..CreateCellRequest::default()
                };
                let Ok(made) = daemon.create_cell(request).await else { return };
                let cell = made.into_inner().cell;
                if guest.open_cell(cladefs::CellId { tenant: 0, id: cell }).await.is_err() {
                    return;
                }
                cell
            } else {
                let Ok(cell) = guest.open_new(0, 64 << 20).await else { return };
                cell
            };
            let _ = made.send(cell);
            for sequence in 1..=4 {
                let extent = cladefs::ExtentId { cell, sequence };
                if guest.write(extent, 0, &block_of(round, sequence)).await.is_err() {
                    return;
                }
                let level = match sequence % 2 {
                    0 => cladefs::Commit::Uploaded,
                    _ => cladefs::Commit::Ordered,
                };
                if guest.commit(level).await.is_err() {
                    return;
                }
            }
            std::future::pending::<()>().await;
        });
        let Ok(cell) = making.await else {
            restart_host(nodes[0].id()).await;
            continue;
        };
        // Killed before its head lands (a BUGGIFY site holds its making), as it uploads, or after.
        let after = madsim::rand::thread_rng().gen_range(0..3000);
        madsim::time::sleep(Duration::from_millis(after)).await;
        restart_host(nodes[0].id()).await;
        drop(writing);
        let id = bucket_cell::layout::CellId { tenant: 0, id: cell };
        let objects = bucket_cell::bucket::list(&*bucket, &id.prefix()).await.unwrap();
        let head = bucket_cell::layout::head(id);
        let headless: Vec<_> = objects.iter().filter(|meta| meta.key != head).collect();
        if !objects.iter().any(|meta| meta.key == head) {
            assert!(
                headless.is_empty(),
                "round {round}: cell {cell}'s objects {headless:?} are in the bucket, its head not"
            );
            // Board 18522: told made before its head landed, its making kept on its host's disk,
            // which that host's next boot resumes: its head lands, no bucket's fault lasting. No seed
            // reaches this yet, its BUGGIFY hold never outlasting the kill's wait (board 18842).
            let until = madsim::time::Instant::now() + Duration::from_secs(60);
            while bucket_cell::head::get(&*bucket, id).await.unwrap().is_none() {
                assert!(
                    madsim::time::Instant::now() < until,
                    "round {round}: cell {cell}, told made, never made by its host's next boot"
                );
                madsim::time::sleep(Duration::from_millis(100)).await;
            }
        }
        // Board 19026: its VM opens it again on its host, restarted. The daemon's own upload of
        // the commits its last run left (its making resumed, or its head made after its last
        // opening closed) is parked, which the opening adopts or displaces: never `EBUSY`, for
        // however long that upload takes. Few seeds here leave that upload under way as the VM
        // opens: the reopen workload's seed 27 does (madsim-seeds), and board 19056 makes one that
        // reaches it every time.
        let host = handle.get_node(nodes[0].id()).unwrap();
        let reopened = host.spawn(async move {
            let guest = guest().await;
            let until = madsim::time::Instant::now() + Duration::from_secs(60);
            loop {
                match guest.open_cell(cladefs::CellId { tenant: 0, id: cell }).await {
                    Ok(_) => return Ok(()),
                    Err(cladefs::Errno::EBUSY) => return Err("EBUSY".to_owned()),
                    Err(errno) if madsim::time::Instant::now() >= until => {
                        return Err(format!("{errno:?} for 60 s"));
                    }
                    Err(_) => madsim::time::sleep(Duration::from_millis(100)).await,
                }
            }
        });
        if let Err(why) = reopened.await.unwrap() {
            panic!("round {round}: cell {cell}, opened again on its host restarted: {why}");
        }
        let taken = manager.spawn(try_take(2, cell, round + 2)).await.unwrap();
        if let Err(lost) = taken {
            panic!("round {round}: cell {cell}, its head made: {lost}");
        }
    }
    passes.abort();
}

/// Board 16305 (doc-33 "Cells made off the bucket path"; the spec's `"localFork"`,
/// `recordBeforeUpload` and `forksCheck`): a fork of a version made on its host opens at once on
/// the version's state as the host holds it, its fork's protocol in the background (its head
/// created being made and claimed, its reference, the version read again, the fork made), which
/// its uploads wait for; and its closes, and its next openings, wait for nothing of it. The version
/// dropped at a random moment or not, the host killed at any, the collector passing meanwhile:
/// the bucket holds none of the child's objects but its head while its fork is not made; a child
/// whose fork was made another host takes, reading what it inherits as the version had it.
#[madsim::test]
async fn forks_made_on_their_hosts_reach_the_bucket_made_first() {
    use cladefs::cladefsd::control::proto::{
        CellKind, DropVersionsRequest, MakeVersionRequest, SyncCellRequest,
    };
    use madsim::rand::Rng as _;
    let (bucket, _) = world();
    let (nodes, _roots) = hosts(2, &bucket);
    let handle = madsim::runtime::Handle::current();
    let collector = collector(&bucket);
    let passes = {
        let bucket = bucket.clone();
        collector.spawn(async move {
            for holder in 1..=u64::MAX {
                let after = madsim::rand::thread_rng().gen_range(50..500);
                madsim::time::sleep(Duration::from_millis(after)).await;
                collect_pass(&bucket, holder).await;
            }
        })
    };
    let manager = manager();
    for round in 0..4u64 {
        let host = handle.get_node(nodes[0].id()).unwrap();
        let (made, making) = futures::channel::oneshot::channel();
        let writing = host.spawn(async move {
            let mut daemon = connect(1).await;
            let base = CreateCellRequest {
                capacity: 64 << 20,
                kind: CellKind::Disk.into(),
                ..CreateCellRequest::default()
            };
            let Ok(base) = daemon.create_cell(base).await else { return };
            let base = base.into_inner().cell;
            let writer = guest().await;
            if writer.open_cell(cladefs::CellId { tenant: 0, id: base }).await.is_err() {
                return;
            }
            let extent = cladefs::ExtentId { cell: base, sequence: 1 };
            if writer.write(extent, 0, &block_of(round, 0)).await.is_err()
                || writer.commit(cladefs::Commit::Uploaded).await.is_err()
            {
                return;
            }
            let versioning = MakeVersionRequest { tenant: 0, cell: base, keep_last: 0 };
            let Ok(version) = daemon.make_version(versioning).await else { return };
            let version = version.into_inner().version;
            if daemon.sync_cell(SyncCellRequest { tenant: 0, cell: base }).await.is_err() {
                return;
            }
            let forking = ForkCellRequest { tenant: 0, cell: base, version, ..Default::default() };
            let Ok(child) = daemon.fork_cell(forking).await else { return };
            let child = child.into_inner().cell;
            let _ = made.send((base, child));
            // The version dropped as the fork's protocol runs, before its check or after, or not.
            if madsim::rand::thread_rng().gen_bool(0.5) {
                let after = madsim::rand::thread_rng().gen_range(0..1500);
                madsim::time::sleep(Duration::from_millis(after)).await;
                let dropping =
                    DropVersionsRequest { tenant: 0, cell: base, versions: vec![version] };
                let _ = daemon.drop_versions(dropping).await;
            }
            let forked = guest().await;
            if forked.open_cell(cladefs::CellId { tenant: 0, id: child }).await.is_err() {
                return;
            }
            for sequence in 1..=3 {
                let extent = cladefs::ExtentId { cell: child, sequence };
                if forked.write(extent, 0, &block_of(round, sequence)).await.is_err() {
                    return;
                }
                let level = match sequence % 2 {
                    0 => cladefs::Commit::Uploaded,
                    _ => cladefs::Commit::Ordered,
                };
                if forked.commit(level).await.is_err() {
                    return;
                }
            }
            std::future::pending::<()>().await;
        });
        let Ok((base, child)) = making.await else {
            restart_host(nodes[0].id()).await;
            continue;
        };
        // Killed before its fork is made (BUGGIFY sites hold its protocol), as it uploads, or after.
        let after = madsim::rand::thread_rng().gen_range(0..3000);
        madsim::time::sleep(Duration::from_millis(after)).await;
        restart_host(nodes[0].id()).await;
        drop(writing);
        let id = bucket_cell::layout::CellId { tenant: 0, id: child };
        let objects = bucket_cell::bucket::list(&*bucket, &id.prefix()).await.unwrap();
        let head_key = bucket_cell::layout::head(id);
        // The cell's own objects: not the collector's lease of it, which a pass giving up on a
        // fork never made takes.
        let gc = format!("{}gc/", id.prefix());
        let others: Vec<_> = (objects.iter())
            .filter(|meta| meta.key != head_key && !meta.key.starts_with(&gc))
            .collect();
        let made = match bucket_cell::head::get(&*bucket, id).await.unwrap() {
            None => false,
            Some(head) if head.deleted() => continue,
            Some(head) => head.forking().is_none(),
        };
        if !made {
            assert!(
                others.is_empty(),
                "round {round}: cell {child}'s objects {others:?} are in the bucket, its fork not made"
            );
            continue;
        }
        // Made: another host takes it, and reads what it inherited as the version had it.
        let taken = manager.spawn(try_take(2, child, round + 2)).await.unwrap();
        if let Err(lost) = taken {
            panic!("round {round}: cell {child}, its fork made: {lost}");
        }
        let other = handle.get_node(nodes[1].id()).unwrap();
        let read = other.spawn(async move {
            let reader = guest().await;
            reader.open_cell(cladefs::CellId { tenant: 0, id: child }).await?;
            let inherited = cladefs::ExtentId { cell: base, sequence: 1 };
            reader.read(inherited, 0, 4096).await
        });
        match read.await.unwrap() {
            Ok(read) => assert_eq!(read, block_of(round, 0), "round {round}: cell {child}"),
            Err(errno) => panic!("round {round}: reading cell {child}'s inherited block: {errno}"),
        }
    }
    passes.abort();
}

/// cladefs: board 16307: the control RPCs of a VM's boot, each within its budget
/// (`common/budgets.rs`, 100 ms) in simulated time, at Ordered, on a bucket spacing its writes of
/// one key a second apart as GCS does: what `tests/latency_budget.rs` times of a daemon of the test's
/// process, here in the simulation, where every wait shows in simulated time, whatever the host.
#[madsim::test]
async fn a_boots_control_rpcs_meet_their_budgets_under_gcs_spacing_at_ordered() {
    boot_within_budgets(budgets::Level::Ordered).await;
}

/// cladefs: a boot's RPCs at `level`, on one host of a world whose buckets space their writes of a
/// key as GCS does and fail nothing, BUGGIFY off: a budget times what a boot costs, not what a
/// fault adds. A fork of a shared version, sized, placed and stated; a memory cell made at the
/// boot's token; the fork deleted. The simulation serves no VM's memory: ServeMemory is
/// `tests/latency_budget.rs`'s alone.
async fn boot_within_budgets(level: budgets::Level) {
    use bucket_cell::faults::Odds;
    use cladefs::cladefsd::control::proto::{
        CellKind, DeleteCellRequest, FsyncLevel, MakeVersionRequest, PlaceCellRequest,
        ResizeCellRequest, ShareVersionRequest,
    };
    const TOKEN: u64 = 2;
    const CAPACITY: u64 = 64 << 20;
    // Once a process: a determinism check runs the test twice in it.
    let _ = cladefs::cladefsd::logging::to_stderr();
    bucket_cell::buggify::disable();
    let objects = Arc::new(object_store::memory::InMemory::new());
    let (bucket, _seeded) = seeded_bucket(objects, Odds::NONE, Duration::ZERO);
    let (_nodes, _roots) = hosts_keeping(1, &bucket, Kept::NONE);
    let booting = async move {
        let mut daemon = connect(1).await;
        let fsync = match level {
            budgets::Level::Ordered => FsyncLevel::Ordered,
        };
        let making = |kind: CellKind, token| CreateCellRequest {
            capacity: CAPACITY,
            kind: kind.into(),
            token,
            fsync: fsync.into(),
            ..CreateCellRequest::default()
        };
        // The base, made long before the boots of its forks: versioned, uploaded, shared.
        let base = daemon.create_cell(making(CellKind::Disk, None)).await.unwrap().into_inner();
        let (tenant, cell) = (base.tenant, base.cell);
        let versioning = MakeVersionRequest { tenant, cell, keep_last: 0 };
        let version = daemon.make_version(versioning).await.unwrap().into_inner().version;
        daemon.sync_cell(SyncCellRequest { tenant, cell }).await.unwrap();
        let sharing = ShareVersionRequest { tenant, cell, version, shared: true };
        daemon.share_version(sharing).await.unwrap();
        madsim::time::sleep(GCS_REWRITE_EVERY + GCS_REWRITE_EVERY / 10).await;

        let mut timings = budgets::Timings::new(budgets::World::Madsim, level);
        macro_rules! timed {
            ($rpc:literal, $call:expr) => {{
                let began = madsim::time::Instant::now();
                let answered = $call.await.unwrap().into_inner();
                timings.took($rpc, began.elapsed());
                answered
            }};
        }
        let forking = ForkCellRequest { tenant, cell, version, ..Default::default() };
        let fork = timed!("ForkCell", daemon.fork_cell(forking));
        let (tenant, cell) = (fork.tenant, fork.cell);
        let resizing = ResizeCellRequest { tenant, cell, capacity: 2 * CAPACITY };
        timed!("ResizeCell", daemon.resize_cell(resizing));
        timed!(
            "PlaceCell",
            daemon.place_cell(PlaceCellRequest { tenant, cell, token: TOKEN, require_fsync: None })
        );
        let stat = timed!("StatCell", daemon.stat_cell(StatCellRequest { tenant, cell }));
        assert_eq!((stat.capacity, stat.placement_token), (2 * CAPACITY, TOKEN));
        timed!("CreateCell", daemon.create_cell(making(CellKind::Memory, Some(TOKEN))));
        timed!("DeleteCell", daemon.delete_cell(DeleteCellRequest { tenant, cell }));
        timings.judge(&["ServeMemory"]);
    };
    manager().spawn(booting).await.unwrap();
}

/// cladefs (board 17463): a version made of an open cell, and its versions listed, local work,
/// answer while the bucket is down, though a change of the cell's head waits it out meanwhile,
/// retried the whole while under the writer's lock of its head: a version shared just before the
/// bucket went down. A version made waited for that lock to read the versions its head named, and
/// hung for as long as the bucket was down (`wal_block_device_overwrite_coalescing_and_snapshots`,
/// behind a state's PUT, its bucket healed only once the version was made).
#[madsim::test]
async fn versions_answer_while_a_head_change_waits_out_the_bucket() {
    use bucket_cell::faults::Odds;
    use cladefs::cladefsd::control::proto::{ListVersionsRequest, ShareVersionRequest};
    // Far more than local work takes, far less than the bucket is down for.
    const LOCAL: Duration = Duration::from_secs(5);
    let (bucket, faults) = world();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts(1, &bucket);
    let _ended = Ended(vec![nodes[0].id()]);
    let mgr = manager();
    let (ready_tx, ready_rx) = futures::channel::oneshot::channel::<(u64, u64)>();
    let (go_tx, go_rx) = futures::channel::oneshot::channel::<()>();
    let (made_tx, made_rx) = futures::channel::oneshot::channel();
    // A guest holds the cell open throughout, as a VM does: a version of it made and uploaded, then,
    // the bucket down, another made.
    let _guest = nodes[0].spawn(async move {
        let guest = guest().await;
        let cell = guest.open_new(0, 64 << 20).await.unwrap();
        guest.write(cladefs::ExtentId { cell, sequence: 1 }, 0, &block_of(17463, 1)).await.unwrap();
        guest.commit(cladefs::Commit::Uploaded).await.unwrap();
        let named = guest.make_version().await.unwrap();
        guest.commit(cladefs::Commit::Uploaded).await.unwrap();
        ready_tx.send((cell, named)).unwrap();
        go_rx.await.unwrap();
        guest.write(cladefs::ExtentId { cell, sequence: 2 }, 0, &block_of(17463, 2)).await.unwrap();
        guest.commit(cladefs::Commit::Ordered).await.unwrap();
        let made = madsim::time::timeout(LOCAL, guest.make_version()).await;
        made_tx.send(made.map(Result::unwrap)).unwrap();
        std::future::pending::<()>().await;
    });
    let (cell, named) = ready_rx.await.unwrap();

    faults.set(Odds { fail_before: 1.0, ..Odds::NONE });
    // The head changed to share the version named, which waits until the bucket heals.
    let sharing = mgr.spawn(async move {
        let sharing = ShareVersionRequest { tenant: 0, cell, version: named, shared: true };
        connect(1).await.share_version(sharing).await
    });
    madsim::time::sleep(Duration::from_secs(1)).await;
    go_tx.send(()).unwrap();
    let made = made_rx.await.unwrap().expect("a version made while the bucket is down answers");
    let listed = mgr
        .spawn(async move {
            let listing = ListVersionsRequest { tenant: 0, cell };
            madsim::time::timeout(LOCAL, connect(1).await.list_versions(listing)).await
        })
        .await
        .unwrap()
        .expect("a cell's versions listed while the bucket is down answer")
        .unwrap()
        .into_inner()
        .versions;
    let ids: Vec<_> = listed.iter().map(|version| (version.id, version.uploaded)).collect();
    assert_eq!(ids, [(named, true), (made, false)], "the versions listed: {listed:?}");

    // Healed, the version shared, and the one made named.
    faults.set(Odds::NONE);
    sharing.await.unwrap().unwrap();
    mgr.spawn(async move {
        connect(1).await.sync_cell(SyncCellRequest { tenant: 0, cell }).await.unwrap();
        let listing = ListVersionsRequest { tenant: 0, cell };
        let listed = connect(1).await.list_versions(listing).await.unwrap().into_inner().versions;
        let ids: Vec<_> = listed.iter().map(|v| (v.id, v.uploaded, v.shared)).collect();
        assert_eq!(ids, [(named, true, true), (made, true, false)], "healed: {listed:?}");
    })
    .await
    .unwrap();
}

/// TASK-685.6: a simulated guest of host 1's writes a block and commits it, uploaded; once it is
/// gone and host 2 has taken its cell, a guest of host 2's reads the block as written: through the
/// daemons' own handling of a VM process's requests, its connection in memory.
#[madsim::test]
async fn a_guests_commit_uploaded_on_one_host_reads_back_on_another() {
    let (bucket, _) = world();
    let (nodes, _roots) = hosts(2, &bucket);
    let block: Vec<u8> = (0..4096u32).map(|at| (at * 7 % 251) as u8).collect();
    let written = block.clone();
    let cell = nodes[0]
        .spawn(async move {
            let guest = guest().await;
            let cell = guest.open_new(0, 64 << 20).await.unwrap();
            let extent = cladefs::ExtentId { cell, sequence: 1 };
            guest.write(extent, 0, &written).await.unwrap();
            guest.commit(cladefs::Commit::Uploaded).await.unwrap();
            guest.close();
            cell
        })
        .await
        .unwrap();
    manager()
        .spawn(async move {
            let mut two = connect(2).await;
            let taking = CreateCellRequest {
                capacity: 64 << 20,
                token: Some(2),
                cell,
                kind: cladefs::cladefsd::control::proto::CellKind::Disk.into(),
                ..CreateCellRequest::default()
            };
            // Its first host's teardown may hold the cell's head a while yet: taken once it lets
            // go.
            loop {
                match two.create_cell(taking.clone()).await {
                    Ok(_) => break,
                    Err(status) => {
                        log::info!("taking the cell: {status:?}");
                        madsim::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        })
        .await
        .unwrap();
    let read = nodes[1]
        .spawn(async move {
            let guest = guest().await;
            assert_eq!(
                guest.open_cell(cladefs::CellId { tenant: 0, id: cell }).await.unwrap(),
                cell
            );
            let extent = cladefs::ExtentId { cell, sequence: 1 };
            guest.read(extent, 0, 4096).await.unwrap()
        })
        .await
        .unwrap();
    assert!(read == block, "host 2 read another block than host 1's guest committed");
}

/// Board 5806: a host's drain waits for its own VM processes' connections and control calls
/// alone: host 2's guest, connected, its cell open, holds host 1's drain up not at all.
#[madsim::test]
async fn a_hosts_drain_waits_for_its_own_work_alone() {
    let (bucket, _) = world();
    let (nodes, _roots) = hosts(2, &bucket);
    let (opened, open) = futures::channel::oneshot::channel();
    let held = nodes[1].spawn(async move {
        let guest = guest().await;
        guest.open_new(0, 64 << 20).await.unwrap();
        opened.send(()).unwrap();
        std::future::pending::<()>().await;
        guest.close();
    });
    open.await.unwrap();
    let drained = nodes[0].spawn(async {
        let daemon = loop {
            if let Some(daemon) = current_daemon().filter(|d| d.serving()) {
                break daemon;
            }
            madsim::time::sleep(Duration::from_millis(100)).await;
        };
        daemon.drain(Duration::from_secs(5)).await
    });
    assert_eq!(drained.await.unwrap(), Ok(()), "host 1's drain waited for host 2's guest");
    held.abort();
}

/// Blocks, by their extents' sequences (used by specialized scenario tests).
type Blocks = std::collections::BTreeMap<u64, Vec<u8>>;

fn block_of(round: u64, sequence: u64) -> Vec<u8> {
    let mut block = vec![0u8; 4096];
    for (index, chunk) in block.chunks_exact_mut(8).enumerate() {
        let word = round.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            ^ sequence.wrapping_mul(0xbf58_476d_1ce4_e5b9)
            ^ (index as u64);
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    block
}

/// Clears the failpoint of this name as it drops.
struct RemoveFailpoint(&'static str);

impl Drop for RemoveFailpoint {
    fn drop(&mut self) {
        fail::remove(self.0);
    }
}

fn token_of(round: u64) -> u64 {
    100 + round
}

fn a_loss(message: &str) -> bool {
    sim::model::is_loss_error(message)
}

async fn try_take(host: u8, cell: u64, token: u64) -> Result<(), String> {
    use cladefs::cladefsd::control::proto::DropCellRequest;
    let mut daemon = connect(host).await;
    let taking = CreateCellRequest {
        capacity: 64 << 20,
        token: Some(token),
        cell,
        kind: cladefs::cladefsd::control::proto::CellKind::Disk.into(),
        ..CreateCellRequest::default()
    };
    let mut last = String::new();
    for _ in 0..200 {
        match daemon.create_cell(taking.clone()).await {
            Ok(_) => return Ok(()),
            Err(status) if status.code() == tonic::Code::AlreadyExists => {
                let _ = daemon.drop_cell(DropCellRequest { tenant: 0, cell }).await;
                last = "AlreadyExists".to_owned();
                madsim::time::sleep(Duration::from_millis(200)).await;
            }
            Err(status) if a_loss(status.message()) => {
                return Err(format!("host {host} taking cell {cell}: {}", status.message()));
            }
            Err(status) => {
                last = status.message().to_owned();
                madsim::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
    Err(format!("host {host} never took cell {cell}: {last}"))
}

async fn lost_in(
    opened_cell: u64,
    extent_cell: u64,
    told: Blocks,
    freed: Blocks,
) -> Result<Vec<u64>, String> {
    let guest = guest().await;
    if let Err(errno) = guest.open_cell(cladefs::CellId { tenant: 0, id: opened_cell }).await {
        return Err(format!("cell {opened_cell} did not open to be read: {errno:?}"));
    }
    let mut lost = Vec::new();
    for (&sequence, block) in &told {
        let extent = cladefs::ExtentId { cell: extent_cell, sequence };
        if guest.read(extent, 0, 4096).await.as_ref().ok() != Some(block) {
            lost.push(sequence);
        }
    }
    for (&sequence, block) in &freed {
        let extent = cladefs::ExtentId { cell: extent_cell, sequence };
        if guest.read(extent, 0, 4096).await.as_ref().ok() == Some(block) {
            lost.push(sequence);
        }
    }
    guest.close();
    Ok(lost)
}

fn collector(bucket: &Arc<ObjectBucket>) -> madsim::runtime::NodeHandle {
    let bucket = bucket.clone();
    node_local::build_node(
        |b| b.name("collector").ip("10.0.0.101".parse().unwrap()),
        move || {
            let bucket = bucket.clone();
            async move {
                let vars = [
                    ("CLADEFSD_BUCKET", "memory:///cells".to_owned()),
                    ("CLADEFSD_TOKEN", "1000".to_owned()),
                    ("CLADEFS_MASTER_KEY", master_key()),
                ];
                node_local::env::set_vars(vars);
                let daemon = cladefs::cladefsd::Daemon::new();
                daemon.use_bucket(bucket);
                std::future::pending::<()>().await;
            }
        },
    )
}

async fn collect_pass(bucket: &ObjectBucket, holder: u64) {
    let mut collector = bucket_cell::collector::Collector::new();
    match collector.collect(bucket, holder).await {
        Ok(report) => log::info!("collector pass {holder}: {report:?}"),
        Err(err) => log::info!("collector pass {holder}: {err:?}"),
    }
}

struct Ended(Vec<madsim::task::NodeId>);

impl Drop for Ended {
    fn drop(&mut self) {
        for &node in &self.0 {
            node_local::kill_now(node);
            forget_daemon(node);
            unfence_host(node);
        }
    }
}

fn test_path(module: &str, name: &str) -> String {
    match module.split_once("::") {
        Some((_, rest)) => format!("{rest}::{name}"),
        None => name.to_owned(),
    }
}

fn active_seed() -> u64 {
    std::env::var("MADSIM_TEST_SEED").ok().and_then(|s| s.parse().ok()).unwrap_or(1)
}

fn run_seed_profile(profile: sim::SeedProfile) {
    let seed = active_seed();
    let schedule = profile.generate(seed);
    let mut trace = fuzz_engine::StateTrace::default();
    let _ = sim::run_schedule(&schedule, &mut trace);
}

fn run_seed_profile_nvme(profile: sim::SeedProfile) {
    let seed = active_seed();
    let mut schedule = profile.generate(seed);
    schedule.config.nvme_latency = true;
    let mut trace = fuzz_engine::StateTrace::default();
    let _ = sim::run_schedule(&schedule, &mut trace);
}

// ================================================================================================
// Unified coverage-guided MadSim simulator self-checks & seeded profile tests
// ================================================================================================

/// Proves the unified simulator's programmatic corpus reaches every active durability mode
/// (`Ordered`, `Wal`), cell kind (`Disk`, `Memory`, `Sqlite`), bucket backend (`InMemory`,
/// `InMemorySpaced`, `GcsRegional`, `GcsZonal`), Peer WAL lifecycle milestone (cross-AZ attach,
/// 96 KiB multi-part under bucket BlackHole, a peer with no room left, backup drain, writer NVMe
/// loss remote recovery, double-loss `WalHeld` + `declare-wal-lost`), ephemeral migration &
/// promotion, persistent handover, pinned `VersionReader`, GC, shred, and live SanCov edges.
#[test]
fn sim_corpus_reaches_all_modes_and_buggify_sites() {
    let (report, covered_edges) = sim::replay_corpus_and_report();

    if fuzz_engine::sancov_active() {
        assert!(
            covered_edges > 2000,
            "expected substantial live SanCov edge coverage from unified corpus, got {covered_edges}"
        );
    }

    for &fsync in sim::coverage_guards::SimFsync::ALL {
        assert!(
            report.fsync_modes.contains(&fsync),
            "unified corpus did not exercise Fsync mode {fsync:?}: {:?}",
            report.fsync_modes
        );
    }
    for &kind in sim::coverage_guards::SimCellKind::ALL {
        assert!(
            report.cell_kinds.contains(&kind),
            "unified corpus did not exercise CellKind {kind:?}: {:?}",
            report.cell_kinds
        );
    }
    for &backend in sim::coverage_guards::BucketBackend::ALL {
        assert!(
            report.bucket_backends.contains(&backend),
            "unified corpus did not exercise BucketBackend {backend:?}: {:?}",
            report.bucket_backends
        );
    }

    // An op always refused reaches nothing, whatever its schedules say. A tenant's socket is outside
    // the simulation, so that TenantControl is refused there (`ExecCtx::op_tenant_control`).
    let tenant_control = sim::ops::Op::TenantControl { host: 0, tenant: 0, grant: true }.tag();
    let never_done: Vec<u8> = (0..sim::ops::Op::VARIANT_COUNT as u8)
        .filter(|tag| *tag != tenant_control && !report.ops_done.contains(tag))
        .collect();
    assert!(never_done.is_empty(), "ops the unified corpus never got done, by tag: {never_done:?}");

    for milestone in [
        "wal_cell_created",
        "wal_attached_cross_zone",
        "wal_multipart_commit",
        "wal_waited_for_room",
        "wal_backup_draining",
        "wal_remote_recovered",
        "wal_held_refused_naming_incarnation",
        "wal_declared_lost",
        "final_take_refused_beside_dead_backup",
        "bucket_ratcheted",
        "ephemeral_created",
        "ephemeral_migration_started",
        "ephemeral_migration_unsure_aborted",
        "final_hand_over_of_unsure_migration",
        "final_hand_over_of_unsure_migration_lost",
        "final_hand_over_given_up",
        "final_hand_over_unanswered",
        "final_hand_over_unanswered_lost",
        "final_hand_over_refused_by_lost_target",
        "final_promotion_finished",
        "final_promotion_beside_hand_over",
        "ephemeral_handed_over",
        "ephemeral_promoted",
        "handover_committed",
        "handover_aborted_half_dropped",
        "version_made",
        "fork_created",
        "version_reader_pinned",
        "version_reader_verified",
        "versions_listed",
        "tenant_cell_committed",
        "stale_token_fenced",
        "collector_pass",
        "cell_shredded",
        "collector_cell_pass",
        "gc_quiet_verified",
        "disk_call_failed",
        "disk_crash_cut",
        "network_lossy",
        "reopen_equivalence_checked",
        "final_cell_verified",
        "final_public_copy_dropped",
        "final_ending_over",
        "final_shredding_settled",
        "final_version_verified",
    ] {
        assert!(
            report.milestones.contains(milestone),
            "unified corpus missed required milestone `{milestone}`; hit: {:?}",
            report.milestones
        );
    }

    // Exercise compile-time exhaustiveness audits at runtime as well so dead-code elimination never
    // hides them.
    let _ = sim::coverage_guards::audit_bucket_rules(bucket_cell::Rules::ALL);
}

/// Runs a short live coverage-guided mutation loop inside `madsim_test` itself so every
/// `bazel test --config=madsim //crates/cladefs:madsim_test` exercises SanCov + CmpLog +
/// `StateTrace` mutations end-to-end.
#[test]
fn sim_coverage_guided_smoke() {
    let config = sim::fuzz_config("madsim_inline_smoke", sim::corpus::all_seeds(), 16);
    let stats = fuzz_engine::run_stateful(config, |input, trace: &mut fuzz_engine::StateTrace| {
        let _ = sim::run_tape(input, trace);
    });
    assert!(stats.executions >= 13, "expected corpus + mutations to run: {stats:?}");
    assert!(
        !fuzz_engine::sancov_active() || stats.covered_edges > 0,
        "expected live SanCov edges under --config=madsim: {stats:?}"
    );
}

#[test]
fn peer_wal_survives_faults_drains_and_crashes() {
    run_seed_profile(sim::SeedProfile::PeerWal);
}

#[test]
fn uploaded_commits_survive_attrition() {
    run_seed_profile(sim::SeedProfile::Plain);
}

#[test]
fn uploaded_commits_survive_attrition_with_disk_latency() {
    run_seed_profile_nvme(sim::SeedProfile::Plain);
}

#[test]
fn gcs_buckets_keep_what_was_told_over_the_network() {
    run_seed_profile(sim::SeedProfile::GcsGrpcRegional);
}

#[test]
fn zonal_gcs_buckets_keep_what_was_told() {
    run_seed_profile(sim::SeedProfile::GcsGrpcZonal);
}

#[madsim::test]
async fn regional_gcs_bucket_calls_answer_over_the_network() {
    gcs_bucket_calls(bucket_cell::gcs_server::Layout::Regional).await;
}

#[madsim::test]
async fn zonal_gcs_bucket_calls_answer_over_the_network() {
    gcs_bucket_calls(bucket_cell::gcs_server::Layout::Zonal).await;
}

async fn gcs_bucket_calls(layout: bucket_cell::gcs_server::Layout) {
    use bucket_cell::bucket::{Bucket as _, PutMode};
    {
        let harness = madsim::runtime::Handle::current()
            .create_node()
            .name(format!("harness {layout:?}"))
            .ip(HARNESS_IP.parse().unwrap())
            .build();
        let called = harness.spawn(async move {
            let world = gcs_world(layout);
            let bucket = world.bucket.clone();
            let keys: Vec<String> = (0..12).map(|n| format!("cells/{n:02}/object")).collect();
            let created = futures::future::join_all(keys.iter().map(|key| {
                let bucket = bucket.clone();
                async move {
                    loop {
                        match bucket.put(key, key.as_bytes().to_vec().into(), PutMode::Create).await
                        {
                            Ok(version) => break Some(version),
                            Err(bucket_cell::bucket::Error::AlreadyExists) => break None,
                            Err(_) => madsim::time::sleep(Duration::from_millis(50)).await,
                        }
                    }
                }
            }))
            .await;
            for (key, version) in keys.iter().zip(created) {
                let read = loop {
                    match bucket.get(key).await {
                        Ok(object) => break object,
                        Err(_) => madsim::time::sleep(Duration::from_millis(50)).await,
                    }
                };
                assert_eq!(read.bytes, key.as_bytes(), "{key}");
                if let Some(version) = version {
                    assert_eq!(read.meta.version, version, "{key}");
                }
            }
        });
        called.await.unwrap();
    }
}

/// cladefs: board 19236: each simulated host owns its own [`ObjectBucket`] client state (`Turns`
/// backoff window, failure counters, ratchet, decoded cache, object-ID allocator), just as real
/// hosts in separate processes do. Cutting one host off GCS so its writes fail repeatedly must not
/// poison another, unpartitioned host's `Turns` throttle or failure counters.
#[madsim::test]
async fn partitioned_host_bucket_failures_do_not_throttle_healthy_host() {
    use bucket_cell::bucket::{Bucket as _, PutMode};
    use bucket_cell::object_bucket::Request;
    let world = gcs_world(bucket_cell::gcs_server::Layout::Zonal);
    world.faults.set(bucket_cell::faults::Odds::NONE);
    // Disable BUGGIFY zombie_hold (up to 8 s per put across ~9 fresh-bucket puts) so the latency
    // bound below isolates cross-host `Turns` throttling instead of random hold rolls.
    bucket_cell::buggify::disable();
    let (nodes, _roots) = hosts(2, &world.bucket);
    let _ended = Ended(nodes.iter().map(|node| node.id()).collect());
    let handle = madsim::runtime::Handle::current();
    let mgr = manager();

    // Wait for both hosts to boot cleanly against the healthy GCS node.
    mgr.spawn(async move {
        let _ = connect(1).await;
        let _ = connect(2).await;
    })
    .await
    .unwrap();

    let h1_node = nodes[0].id();
    let h2_node = nodes[1].id();
    let h1_before = daemon_on(h1_node)
        .expect("host 1 booted")
        .home_bucket()
        .expect("host 1 home bucket")
        .stats()
        .failures(Request::Create);

    // Partition host 2 from GCS and drive 10 failing Create calls on host 2, which pushes host 2's
    // `Turns` window to `limit = 1, failed >= 8` (5 s backoff) and keeps bumping `window.last`.
    let cuts = Cuts::default();
    let _cut = cuts.both_ways(h2_node, world.node);
    let h2_hammer = handle.get_node(h2_node).unwrap().spawn(async move {
        let bucket = current_daemon().expect("host 2 daemon").home_bucket().expect("home bucket");
        for i in 0..10u32 {
            let err = bucket
                .put(&format!("probe/partitioned-{i}"), b"x".as_slice().into(), PutMode::Create)
                .await
                .unwrap_err();
            assert_eq!(err, bucket_cell::bucket::Error::Unavailable);
        }
    });
    h2_hammer.await.unwrap();

    let h1_after = daemon_on(h1_node)
        .expect("host 1 booted")
        .home_bucket()
        .expect("host 1 home bucket")
        .stats()
        .failures(Request::Create);
    assert_eq!(
        h1_after, h1_before,
        "host 2's partitioned Create failures leaked into host 1's ObjectBucket stats/Turns"
    );

    // While host 2 remains partitioned and keeps failing Create calls continuously, host 1 must
    // still create and commit a cell promptly (not wait behind host 2's 5 s `Turns` backoff).
    let h2_keep_failing = handle.get_node(h2_node).unwrap().spawn(async move {
        let bucket = current_daemon().expect("host 2 daemon").home_bucket().expect("home bucket");
        for i in 10..1000u32 {
            let _ = bucket
                .put(&format!("probe/partitioned-{i}"), b"x".as_slice().into(), PutMode::Create)
                .await;
            madsim::time::sleep(Duration::from_millis(50)).await;
        }
    });
    let h1_write = handle.get_node(h1_node).unwrap().spawn(async move {
        let g = guest().await;
        let cell = g.open_new(0, 64 << 20).await.expect("host 1 open_new");
        let seq = g.next_sequence().await.expect("host 1 next_sequence");
        g.write(cladefs::ExtentId { cell, sequence: seq }, 0, &block_of(1, seq))
            .await
            .expect("host 1 write");
        g.commit(cladefs::Commit::Uploaded).await.expect("host 1 commit");
        g.close();
    });
    // Without shared `Turns` backoff or BUGGIFY holds, fresh-bucket setup + open_new + commit
    // takes ~1.5 s (including GCS's 1 s probe rate limit). Under shared `Turns`, host 2's failures
    // stall each of host 1's ~7 Creates by 5 s (>35 s).
    madsim::time::timeout(Duration::from_secs(5), h1_write)
        .await
        .expect("healthy host 1 was stalled by partitioned host 2")
        .unwrap();
    h2_keep_failing.abort();

    // Nor do hosts share a ratchet, with each other or the harness.
    let h1_bucket = daemon_on(h1_node).unwrap().home_bucket().unwrap();
    let h2_bucket = daemon_on(h2_node).unwrap().home_bucket().unwrap();
    assert!(
        !std::ptr::eq(
            bucket_cell::Bucket::ratchet(&*h1_bucket),
            bucket_cell::Bucket::ratchet(&*h2_bucket),
        ),
        "host 1 and host 2 must not share one ObjectBucket Ratchet"
    );
}

#[test]
fn uploaded_commits_survive_gcs_write_spacing() {
    run_seed_profile(sim::SeedProfile::GcsSpaced);
}

#[test]
fn versions_made_through_attrition_hold_what_came_before() {
    run_seed_profile(sim::SeedProfile::Forks);
}

#[test]
fn frees_and_collection_through_attrition_keep_what_is_live() {
    run_seed_profile(sim::SeedProfile::Freed);
}

#[test]
fn forks_of_deleted_bases_keep_what_they_inherit() {
    run_seed_profile(sim::SeedProfile::Bases);
}

#[test]
fn uploaded_commits_survive_memory_and_disk_pressure() {
    run_seed_profile(sim::SeedProfile::Pressure);
}

#[test]
fn a_collector_beside_the_hosts_keeps_what_is_live() {
    run_seed_profile(sim::SeedProfile::Collected);
}

#[test]
fn collections_killed_midway_keep_what_is_live() {
    run_seed_profile(sim::SeedProfile::CollectorDies);
}

#[test]
fn zombie_writers_lose_nothing_told() {
    run_seed_profile(sim::SeedProfile::Zombies);
}

#[test]
fn cells_dropped_and_taken_again_keep_what_was_told() {
    run_seed_profile(sim::SeedProfile::Recreated);
}

#[test]
fn uploaded_commits_survive_disk_faults() {
    run_seed_profile(sim::SeedProfile::Cutting);
}

#[test]
fn writer_inline_cleanup_keeps_live_cells_and_versions() {
    run_seed_profile(sim::SeedProfile::InlineCleanup);
}

#[test]
fn swarms_of_faults_keep_what_was_told() {
    run_seed_profile(sim::SeedProfile::Swarm);
}

#[test]
fn ephemeral_cells_survive_crashes_and_migrations() {
    run_seed_profile(sim::SeedProfile::Ephemeral);
}

#[test]
fn ephemeral_cells_survive_crashes_and_migrations_with_disk_latency() {
    run_seed_profile_nvme(sim::SeedProfile::Ephemeral);
}

/// Positive case ported from `local_cell::sim`: with `Rules::ALL`, a restarted host holding a
/// diverged local upload WAL discards its stale WAL cleanly on rebase without losing newer commits.
#[test]
fn logs_put_after_takeovers() {
    run_seed_profile(sim::SeedProfile::WalFollows);
}

/// Negative rule search ported from `local_cell::sim`: disabling `wal_follows` allows a stale local
/// upload WAL on a restarted host to rebase past a diverged bucket head, losing or corrupting the
/// newer writer's acknowledged state.
#[test]
fn logs_need_to_follow_needs_wal_follows() {
    sim::rules::assert_rule_needed(
        "wal_follows",
        sim::SeedProfile::WalFollows,
        bucket_cell::Rules { wal_follows: false, ..bucket_cell::Rules::ALL },
        1,
        20,
    );
}

#[test]
#[ignore = "measures the search of a rule named in its environment (board 14493)"]
fn search_named_rule() {
    fn var(name: &str) -> Option<String> {
        std::env::var(name).ok().filter(|value| !value.is_empty())
    }
    let rule_name = var("CLADEFS_MADSIM_RULE").expect("CLADEFS_MADSIM_RULE names a rule");
    let mut rules = bucket_cell::Rules::ALL;
    assert!(rules.turn_off(&rule_name), "no rule {rule_name}");
    let profile = match var("CLADEFS_MADSIM_PROFILE").as_deref().unwrap_or("swarm") {
        "swarm" => sim::SeedProfile::Swarm,
        "plain" => sim::SeedProfile::Plain,
        "peer_wal" => sim::SeedProfile::PeerWal,
        "wal_follows" => sim::SeedProfile::WalFollows,
        "collected" => sim::SeedProfile::Collected,
        "bases" => sim::SeedProfile::Bases,
        "gcs" => sim::SeedProfile::GcsSpaced,
        "gcs_grpc" => sim::SeedProfile::GcsGrpcRegional,
        "gcs_grpc_zonal" => sim::SeedProfile::GcsGrpcZonal,
        "zombies" => sim::SeedProfile::Zombies,
        "recreated" => sim::SeedProfile::Recreated,
        "forks" => sim::SeedProfile::Forks,
        "freed" => sim::SeedProfile::Freed,
        "collector_dies" => sim::SeedProfile::CollectorDies,
        "cutting" => sim::SeedProfile::Cutting,
        "pressure" => sim::SeedProfile::Pressure,
        "inline_cleanup" => sim::SeedProfile::InlineCleanup,
        "ephemeral" => sim::SeedProfile::Ephemeral,
        other => panic!("no profile {other}"),
    };
    let seeds = var("CLADEFS_MADSIM_SEEDS").map_or(200, |s| s.parse().unwrap());
    sim::rules::assert_rule_needed(&rule_name, profile, rules, 1, seeds);
}

/// Storage v11: on boot, an uncommitted ephemeral `.handover-*` staging directory is dropped,
/// while one whose `<child>head` already committed ownership to this host's incarnation is
/// renamed into place; unrelated directories are untouched.
#[madsim::test]
async fn boot_recovers_abandoned_migration_staging() {
    use host_fs::aio;
    let (bucket, faults) = world();
    faults.set(bucket_cell::faults::Odds::NONE);
    let (nodes, roots) = hosts_keeping(1, &bucket, Kept::ephemeral(1));
    let node = nodes[0].id();
    let manager = manager();
    let (_parent, child) = fork_ephemeral(&nodes[0], &manager).await.unwrap();
    let child_id = cladefs::CellId { tenant: 0, id: child };
    let tenant = roots[0].join("cells").join(base32_id::Padded(0).to_string());
    let final_path = tenant.join(base32_id::Padded(child).to_string());
    let committed_stage = tenant.join(format!(".handover-{:032x}-{:016x}", 0x13u128, child));
    let uncommitted_cell = (child ^ 0x5555).max(1);
    let uncommitted_stage =
        tenant.join(format!(".handover-{:032x}-{:016x}", 0x11u128, uncommitted_cell));
    let unrelated = tenant.join("unrelated-dir");
    let (final_c, committed_c, uncommitted_c, unrelated_c) =
        (final_path.clone(), committed_stage.clone(), uncommitted_stage.clone(), unrelated.clone());
    nodes[0]
        .spawn(async move {
            guest().await.close();
            // Copy `store` into an uncommitted `.handover-*` directory for an unowned cell (id 42)
            // and move the owned cell's directory back into `.handover-*` to simulate a target
            // crash after bucket CAS commit before rename.
            aio::create_dir_all_durably(&uncommitted_c).await.unwrap();
            let store_bytes = host_fs::may_block(|| host_fs::read(final_c.join("store"))).unwrap();
            let mut file = aio::File::create(uncommitted_c.join("store")).await.unwrap();
            file.write_all(&store_bytes).await.unwrap();
            file.sync_all().await.unwrap();
            drop(file);
            aio::sync_dir(&uncommitted_c).await.unwrap();
            aio::rename(&final_c, &committed_c).await.unwrap();
            aio::sync_dir(final_c.parent().unwrap()).await.unwrap();
            aio::create_dir_all_durably(unrelated_c.join("parts")).await.unwrap();
        })
        .await
        .unwrap();
    restart_host(node).await;
    madsim::runtime::Handle::current()
        .get_node(node)
        .unwrap()
        .spawn(async move {
            let g = guest().await;
            assert!(aio::exists(unrelated.join("parts")).await.unwrap());
            assert!(
                !aio::exists(&uncommitted_stage).await.unwrap(),
                "orphaned {}",
                uncommitted_stage.display()
            );
            assert!(
                !aio::exists(&committed_stage).await.unwrap(),
                "unrenamed {}",
                committed_stage.display()
            );
            assert!(aio::exists(&final_path).await.unwrap(), "missing {}", final_path.display());
            g.open_cell(child_id).await.unwrap();
            g.close();
        })
        .await
        .unwrap();
}

/// Board 19197: failed or crash-interrupted storage-v11 ephemeral cell creation must retire its
/// bucket `<child>head` rather than leaking a live `ephemeral_owner` head until host decommission.
/// So must one whose description the crash tore, which its directory's path alone names (board
/// 19787).
#[madsim::test]
async fn unmade_ephemeral_cells_retire_heads_on_failure_and_reboot() {
    use bucket_cell::Bucket as _;

    let (bucket, faults) = world();
    faults.set(bucket_cell::faults::Odds::NONE);
    let (nodes, roots) = hosts_keeping(1, &bucket, Kept::ephemeral(1));
    let handle = madsim::runtime::Handle::current();
    let host1 = handle.get_node(nodes[0].id()).unwrap();
    let root = roots[0].clone();

    let (inc, unmade_cells, unmade_paths) = host1
        .spawn({
            let root = root.clone();
            async move {
                let daemon = loop {
                    if let Some(d) = current_daemon().filter(|d| d.serving()) {
                        break d;
                    }
                    madsim::time::sleep(Duration::from_millis(10)).await;
                };
                let inc = cladefs_core::ephemeral_host::incarnation_on(daemon.host());
                let tenant_dir = root.join("cells").join("0000000000000");
                host_fs::aio::create_dir_all(&tenant_dir).await.unwrap();
                let keeping = local_cell::upload::Options::default();

                // 1. Failing `create_cell_dir` (pre-existing path) must roll back `<child>head`
                //    without removing the pre-existing directory.
                let occupied = tenant_dir.join(".occupied-ephemeral-test");
                host_fs::aio::create_dir_all(&occupied).await.unwrap();
                let err = cladefs_core::host_cell::create_ephemeral_unmade_on(
                    daemon.host(),
                    &occupied,
                    8 << 20,
                    cladefs_core::host_cell::CellOf::New(0),
                    bucket_cell::cell::Kind::Disk,
                    &keeping,
                )
                .await
                .err()
                .expect("create_ephemeral_unmade_on must fail on an existing directory");
                assert!(
                    err.to_string().contains("creating"),
                    "unexpected error from occupied dir: {err:#}"
                );
                assert!(
                    host_fs::aio::exists(&occupied).await.unwrap(),
                    "pre-existing dir must stay intact"
                );
                host_fs::aio::remove_dir_all(&occupied).await.unwrap();

                // 2. Crash-interrupted `.staging-*` ephemeral cell (UNMADE kept on disk).
                let staging_path = tenant_dir.join(".staging-ephemeral-crash");
                let (staging_local, _, _hold1) =
                    cladefs_core::host_cell::create_ephemeral_unmade_on(
                        daemon.host(),
                        &staging_path,
                        8 << 20,
                        cladefs_core::host_cell::CellOf::New(0),
                        bucket_cell::cell::Kind::Disk,
                        &keeping,
                    )
                    .await
                    .unwrap();
                let staging_cell = staging_local.description().cell;
                assert!(staging_local.close().await.is_ok());
                drop(staging_local);

                // 3. Crash-interrupted canonical `cells/<tenant>/<cell>` ephemeral cell (UNMADE
                //    kept on disk, as in an interrupted ephemeral fork).
                let canonical_path = tenant_dir.join("00000000crash");
                let (canonical_local, _, _hold2) =
                    cladefs_core::host_cell::create_ephemeral_unmade_on(
                        daemon.host(),
                        &canonical_path,
                        8 << 20,
                        cladefs_core::host_cell::CellOf::New(0),
                        bucket_cell::cell::Kind::Disk,
                        &keeping,
                    )
                    .await
                    .unwrap();
                let canonical_cell = canonical_local.description().cell;
                assert!(canonical_local.close().await.is_ok());
                drop(canonical_local);

                // 4. Crash-interrupted cell at its own path, whose description the crash tore.
                let making_path = tenant_dir.join("0000000making");
                let (torn_local, _, _hold3) = cladefs_core::host_cell::create_ephemeral_unmade_on(
                    daemon.host(),
                    &making_path,
                    8 << 20,
                    cladefs_core::host_cell::CellOf::New(0),
                    bucket_cell::cell::Kind::Disk,
                    &keeping,
                )
                .await
                .unwrap();
                let torn_cell = torn_local.description().cell;
                assert!(torn_local.close().await.is_ok());
                drop(torn_local);
                let torn_path = tenant_dir.join(base32_id::Padded(torn_cell.id).to_string());
                host_fs::aio::rename(&making_path, &torn_path).await.unwrap();
                let torn = host_fs::aio::File::create(torn_path.join("store")).await.unwrap();
                torn.sync_all().await.unwrap();
                host_fs::aio::sync_dir(&tenant_dir).await.unwrap();

                let cells = [staging_cell, canonical_cell, torn_cell];
                (inc, cells, [staging_path, canonical_path, torn_path])
            }
        })
        .await
        .unwrap();

    // Every head in the bucket other than the deliberately unmade cells' must already be
    // deleted (in particular, the rolled-back head from step 1's `create_cell_dir` failure).
    for meta in bucket.list("tenants/").await.unwrap() {
        if let bucket_cell::layout::Kind::Head { cell } = bucket_cell::layout::kind(&meta.key) {
            let head = bucket_cell::head::get(&*bucket, cell).await.unwrap().unwrap();
            if unmade_cells.contains(&cell) {
                assert_eq!(head.ephemeral_owner, Some(inc));
                assert!(!head.deleted());
            } else {
                assert!(
                    head.deleted(),
                    "failed ephemeral create leaked live head for {cell}: {head:?}"
                );
            }
        }
    }

    // Crash and reboot host 1: boot recovery must retire every unmade ephemeral head under the
    // host's persisted incarnation and remove every unmade local directory.
    kill_down(nodes[0].id()).await;
    node_local::start(nodes[0].id());
    handle
        .get_node(nodes[0].id())
        .unwrap()
        .spawn(async move {
            loop {
                if current_daemon().is_some_and(|d| d.serving()) {
                    break;
                }
                madsim::time::sleep(Duration::from_millis(10)).await;
            }
            for path in unmade_paths {
                assert!(
                    !host_fs::aio::exists(&path).await.unwrap(),
                    "boot recovery must remove the unmade ephemeral {}",
                    path.display()
                );
            }
        })
        .await
        .unwrap();

    for cell in unmade_cells {
        let head = bucket_cell::head::get(&*bucket, cell).await.unwrap().unwrap();
        assert!(
            head.deleted(),
            "boot recovery must retire unmade ephemeral head for {cell}: {head:?}"
        );
        assert_eq!(head.ephemeral_owner, None);
    }
}

/// Two hosts with no fault of their own, for a test that crashes the first at its disk calls
/// ([`crashing_at_any_call`]).
async fn hosts_to_crash() -> Cluster {
    Cluster::boot(sim::config::ClusterConfig {
        host_count: 2,
        buggify: false,
        ..sim::config::ClusterConfig::standard_3host()
    })
    .await
}

/// A cell on host 1 of `cluster` with one block, and a version of it, both in the bucket.
async fn versioned(cluster: &Cluster) -> (u64, u64) {
    let guest = cluster.connect_guest(1).await.unwrap();
    let making = Cluster::node_handle(cluster.host_node(1)).spawn(async move {
        let cell = guest.open_new(0, 64 << 20).await.unwrap();
        let extent = cladefs::ExtentId { cell, sequence: 1 };
        guest.write(extent, 0, &block_of(99, 1)).await.unwrap();
        guest.commit(cladefs::Commit::Uploaded).await.unwrap();
        let version = guest.make_version().await.unwrap();
        guest.close();
        (cell, version)
    });
    let (cell, version) = making.await.unwrap();
    let syncing =
        || async move { connect(1).await.sync_cell(SyncCellRequest { tenant: 0, cell }).await };
    calling(1, syncing).await.unwrap();
    (cell, version)
}

/// What `call` answers as a crash may cut host 1 of `cluster` short at any of its disk calls, each
/// section of them with odds of `odds`: none if it did. The host is up again then. An answer that
/// says an errno fails the test, as nothing but the crash is in the call's way.
async fn crashing_at_any_call<T>(
    cluster: &Cluster,
    odds: f64,
    call: impl std::future::Future<Output = Result<T, tonic::Status>>,
) -> Option<T> {
    host_fs::faults::set_crash_cut(host_fs::faults::CrashCut {
        nodes: vec![cluster.host_node(1)],
        yield_odds: 0.0,
        crash_odds: odds,
        max_crashes: 1,
        cooldown: Duration::ZERO,
    });
    let answer = madsim::time::timeout(Duration::from_secs(5), call).await;
    host_fs::faults::set_crash_cut(host_fs::faults::CrashCut::NONE);
    drop(connect(1).await);
    // Unanswered, or its connection lost, if its host died.
    let refused = |status: &tonic::Status| cladefs::cladefsd::control::errno(status);
    answer.ok()?.map_err(|status| assert_eq!(refused(&status), None, "refused: {status}")).ok()
}

/// Board 19787, board 19828: a new ephemeral cell, a fork of a version or of no parent, whose making
/// a crash cuts short at any of its disk calls, leaves nothing once its host is up again: a directory
/// not whole goes, whatever of it the crash left, and with it the head that the bucket was given.
#[madsim::test]
async fn forks_cut_short_leave_nothing() {
    use bucket_cell::layout::CellId;
    const FORKS: usize = 60;

    let cluster = hosts_to_crash().await;
    let manager = cluster.manager_handle();
    let forking = manager.spawn(async move {
        let (cell, version) = versioned(&cluster).await;
        let mut told = std::collections::BTreeSet::from([CellId { tenant: 0, id: cell }]);
        for round in 0..2 * FORKS {
            let mut control = connect(1).await;
            let making = async {
                if round % 2 == 0 {
                    let forking = Asking::ForkEphemeral.forking((cell, version)).unwrap();
                    return control.fork_cell(forking).await.map(|forked| forked.into_inner().cell);
                }
                let creating = Asking::CreateEphemeral.creating().unwrap();
                control.create_cell(creating).await.map(|made| made.into_inner().cell)
            };
            if let Some(id) = crashing_at_any_call(&cluster, 0.3, making).await {
                told.insert(CellId { tenant: 0, id });
            }
        }
        let settled = sim::heal::cut_short_settled(&cluster, &told).await;
        assert_eq!(settled.kept, 0, "an ephemeral cell's directory, for nobody, is kept");
        assert!(settled.retired > 0, "no crash cut the making of a fork short");
        half_removed_cleared(&cluster).await;
        // Made whole, and its host dead before the call was answered.
        for unanswered in &sim::cluster::cells_on(cluster.host_node(1)) - &told {
            let opened = used_on(&cluster, 1, unanswered, |_| async {}).await;
            assert_eq!(opened, Ok(()), "host 1 keeps {unanswered}, which is no whole cell");
        }
    });
    forking.await.unwrap();
}

/// How a new cell is asked for whose ID the daemon mints, which a caller hears by the answer alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Asking {
    Create,
    CreatePlaced,
    CreateEphemeral,
    Fork,
    ForkPlaced,
    ForkSized,
    ForkEphemeral,
    Import,
    /// With a version of its own.
    ImportVersioned,
    ImportEphemeral,
    GuestNew,
    GuestNewEphemeral,
    GuestFork,
}

/// A memory file to import, its caller's own, on no simulated disk: gone once this is.
struct Imported(PathBuf);

impl Imported {
    fn new() -> Self {
        // Each test's own: they may run at once, each on a thread.
        let (process, test) = (std::process::id(), std::thread::current().id());
        let file = std::env::temp_dir().join(format!("cladefs-madsim-import-{process}-{test:?}"));
        std::fs::write(&file, block_of(99, 1)).unwrap();
        Self(file)
    }
}

impl Drop for Imported {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).unwrap();
    }
}

impl Asking {
    const ALL: [Self; 13] = [
        Self::Create,
        Self::CreatePlaced,
        Self::CreateEphemeral,
        Self::Fork,
        Self::ForkPlaced,
        Self::ForkSized,
        Self::ForkEphemeral,
        Self::Import,
        Self::ImportVersioned,
        Self::ImportEphemeral,
        Self::GuestNew,
        Self::GuestNewEphemeral,
        Self::GuestFork,
    ];
    const CAPACITY: u64 = 64 << 20;
    /// A placement later than any the hosts' own.
    const PLACED: u64 = 9;

    /// Asks host 1 of `cluster` so for a new cell, a fork's of `version` of `cell`, while `failing`
    /// has its calls fail: its ID, or why there is none.
    async fn ask(
        self,
        cluster: &Cluster,
        of: (u64, u64),
        failing: impl FnOnce(),
    ) -> Result<u64, cladefs::Errno> {
        let mut control = connect(1).await;
        // Connected before anything fails; and only for those it asks for, which close it.
        let guest = match self {
            Self::GuestNew | Self::GuestNewEphemeral | Self::GuestFork => {
                Some(cluster.connect_guest(1).await.unwrap())
            }
            _ => None,
        };
        failing();
        if let Some(creating) = self.creating() {
            let made = control.create_cell(creating).await;
            return made.map(|made| made.into_inner().cell).map_err(refusal);
        }
        if let Some(forking) = self.forking(of) {
            let forked = control.fork_cell(forking).await;
            return forked.map(|forked| forked.into_inner().cell).map_err(refusal);
        }
        if self.imports() {
            let file = Imported::new();
            let importing = ImportMemoryRequest {
                file: file.0.to_str().unwrap().into(),
                ephemeral: self == Self::ImportEphemeral,
                make_version: self == Self::ImportVersioned,
                ..Default::default()
            };
            let imported = control.import_memory(importing).await;
            return imported.map(|imported| imported.into_inner().cell).map_err(refusal);
        }
        let (cell, version) = of;
        let guest = guest.expect("a guest asks");
        let opening = Cluster::node_handle(cluster.host_node(1)).spawn(async move {
            let opened = match self {
                Self::GuestNew => guest.open_new(0, Self::CAPACITY).await,
                Self::GuestNewEphemeral => guest.open_new_ephemeral(0, Self::CAPACITY).await,
                _ => {
                    let from = bucket_cell::layout::CellId { tenant: 0, id: cell };
                    guest.open_forked(0, from, version, 0).await
                }
            };
            guest.close();
            opened
        });
        opening.await.unwrap()
    }

    /// The control API's request for a cell of no parent, if it is one.
    fn creating(self) -> Option<CreateCellRequest> {
        let kind = cladefs::cladefsd::control::proto::CellKind::Disk.into();
        let request = CreateCellRequest { capacity: Self::CAPACITY, kind, ..Default::default() };
        match self {
            Self::Create => Some(request),
            Self::CreatePlaced => Some(CreateCellRequest { token: Some(Self::PLACED), ..request }),
            Self::CreateEphemeral => Some(CreateCellRequest { ephemeral: true, ..request }),
            _ => None,
        }
    }

    /// The control API's request for a fork of `version` of `cell`, if it is one.
    fn forking(self, (cell, version): (u64, u64)) -> Option<ForkCellRequest> {
        let persistent = Some(self != Self::ForkEphemeral);
        let request = ForkCellRequest { version, cell, persistent, ..Default::default() };
        match self {
            Self::Fork | Self::ForkEphemeral => Some(request),
            Self::ForkPlaced => Some(ForkCellRequest { token: Some(Self::PLACED), ..request }),
            Self::ForkSized => {
                Some(ForkCellRequest { capacity: Some(2 * Self::CAPACITY), ..request })
            }
            _ => None,
        }
    }

    /// Whether the cell is a memory file's import.
    fn imports(self) -> bool {
        matches!(self, Self::Import | Self::ImportVersioned | Self::ImportEphemeral)
    }

    /// Whether the cell is a fork, which holds what its parent's version does.
    fn forks(self) -> bool {
        matches!(self, Self::GuestFork) || self.forking((0, 0)).is_some()
    }
}

/// The errno `status` says: the host answered.
fn refusal(status: tonic::Status) -> cladefs::Errno {
    cladefs::cladefsd::control::errno(&status).unwrap_or_else(|| panic!("no answer: {status}"))
}

/// What `cell` is of, as its head in `cluster`'s bucket says: a disk, if there is none.
async fn kind_of(cluster: &Cluster, cell: bucket_cell::layout::CellId) -> bucket_cell::cell::Kind {
    let head = sim::heal::head_healed(cluster, cell).await;
    head.and_then(|head| head.kind).unwrap_or(bucket_cell::cell::Kind::Disk)
}

/// `cell` taken by `host` of `cluster` from the bucket, as whoever found its ID there may.
async fn taking(
    cluster: &Cluster,
    host: u8,
    cell: bucket_cell::layout::CellId,
) -> Result<(), cladefs::Errno> {
    use bucket_cell::cell::Kind;
    use cladefs::cladefsd::control::proto::CellKind;
    let kind = match kind_of(cluster, cell).await {
        Kind::Sqlite => CellKind::Sqlite,
        Kind::Memory => CellKind::Memory,
        Kind::Disk => CellKind::Disk,
    };
    let taking = CreateCellRequest {
        cell: cell.id,
        token: Some(Asking::PLACED),
        kind: kind.into(),
        ..Asking::Create.creating().unwrap()
    };
    connect(host).await.create_cell(taking).await.map(drop).map_err(refusal)
}

/// `cell` opened by a guest of `host` of `cluster`, `used` on it, and closed.
async fn used_on<T: Send + 'static, F: std::future::Future<Output = T> + Send>(
    cluster: &Cluster,
    host: u8,
    cell: bucket_cell::layout::CellId,
    used: impl FnOnce(Arc<cladefs::cladefsd::guest::Guest>) -> F + Send + 'static,
) -> Result<T, cladefs::Errno> {
    let memory = kind_of(cluster, cell).await == bucket_cell::cell::Kind::Memory;
    let guest = Arc::new(cluster.connect_guest(host).await.unwrap());
    let using = Cluster::node_handle(cluster.host_node(host)).spawn(async move {
        let opened = match memory {
            true => guest.open_memory_cell(cell).await,
            false => guest.open_cell(cell).await,
        };
        let done = match opened {
            Ok(_) => Ok(used(Arc::clone(&guest)).await),
            Err(errno) => Err(errno),
        };
        Arc::into_inner(guest).expect("used no more").close();
        done
    });
    using.await.unwrap()
}

/// As long as this is kept, a cluster's bucket goes out as a daemon begins to clear a cell whose
/// making failed, its disk working again, until the cluster's faults are healed: the clearing waits
/// for the bucket, and with it the call that asked for the cell. And its disk calls often fail as a
/// daemon begins to publish an import, whole by then, which seldom fails so late by itself.
struct ClearedWithoutBucket {
    /// The process has one of each failpoint, and may run several of its tests at once.
    _alone: std::sync::MutexGuard<'static, ()>,
}

impl ClearedWithoutBucket {
    const CLEARING: &str = "cladefsd::clearing_untold";
    const PUBLISHING: &str = "cladefsd::publishing_import";
    /// An import failed before that, the bucket out from then on: what the importer did there itself
    /// would come after another host's taking.
    const IMPORT_FAILED: &str = "cladefs_fs::import_failed";

    fn of(cluster: &Cluster) -> Self {
        static ALONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _alone = ALONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let simulation = std::thread::current().id();
        fail::cfg_callback(Self::PUBLISHING, move || {
            if std::thread::current().id() == simulation {
                host_fs::faults::set(host_fs::faults::Odds { fail: 0.3, reads: 0.0 });
            }
        })
        .unwrap();
        for failed in [Self::CLEARING, Self::IMPORT_FAILED] {
            let faults = Arc::clone(&cluster.faults);
            fail::cfg_callback(failed, move || {
                if std::thread::current().id() == simulation {
                    host_fs::faults::set(host_fs::faults::Odds::NONE);
                    let out = bucket_cell::faults::Odds::NONE;
                    faults.set(bucket_cell::faults::Odds { fail_before: 1.0, ..out });
                }
            })
            .unwrap();
        }
        Self { _alone }
    }
}

/// What `asking` for a new cell came to by the time its clearing, had it failed, waits for the bucket
/// ([`ClearedWithoutBucket`]): its ID, if it was made.
async fn made_or_uncleared(
    asking: impl std::future::Future<Output = Result<u64, cladefs::Errno>>,
) -> Option<u64> {
    madsim::time::timeout(Duration::from_secs(5), asking).await.ok()?.ok()
}

impl Drop for ClearedWithoutBucket {
    fn drop(&mut self) {
        fail::remove(Self::CLEARING);
        fail::remove(Self::PUBLISHING);
        fail::remove(Self::IMPORT_FAILED);
    }
}

/// Board 19989: a new cell whose making failed, told to nobody, and which another host found in the
/// bucket and took before its maker, whose bucket was out, cleared it, is that host's, at the
/// placement of its making as it is: its commits stay, and its maker clears its own copy alone.
#[madsim::test]
async fn a_cell_taken_before_its_making_is_cleared_stays() {
    use bucket_cell::layout::CellId;
    const TAKEN: usize = 6;
    const ROUNDS: u64 = 2000;

    let cluster = hosts_to_crash().await;
    let _cleared = ClearedWithoutBucket::of(&cluster);
    let manager = cluster.manager_handle();
    let asking = manager.spawn(async move {
        let of = versioned(&cluster).await;
        let mut told = std::collections::BTreeSet::from([CellId { tenant: 0, id: of.0 }]);
        let mut taken = std::collections::BTreeMap::new();
        // Those of the rounds before, whatever became of them.
        let mut known = told.clone();
        let mut rounds = 1..=ROUNDS;
        let some = |taken: &std::collections::BTreeMap<_, (Asking, _)>, is: fn(Asking) -> bool| {
            taken.values().any(|(asking, _)| is(*asking))
        };
        while taken.len() < TAKEN || !some(&taken, Asking::forks) || !some(&taken, Asking::imports)
        {
            let round = rounds.next().expect("too few cells were left to take");
            // An import every other time.
            let asking = [Asking::ForkPlaced, Asking::ForkSized, Asking::CreatePlaced];
            let asking = match round % 2 {
                0 => [Asking::Import, Asking::ImportVersioned][round as usize / 2 % 2],
                _ => asking[round as usize / 2 % asking.len()],
            };
            let failing =
                || host_fs::faults::set(host_fs::faults::Odds { fail: 0.05, reads: 0.02 });
            let made = made_or_uncleared(asking.ask(&cluster, of, failing)).await;
            cluster.heal_faults();
            if let Some(id) = made {
                told.insert(CellId { tenant: 0, id });
                known.insert(CellId { tenant: 0, id });
                continue;
            }
            for left in sim::heal::untold_headed(&cluster, &known).await {
                if let Err(errno) = taking(&cluster, 2, left).await {
                    log::info!("round {round}: {left}, of {asking:?}, not taken: {errno:?}");
                    continue;
                }
                let writing = used_on(&cluster, 2, left, move |guest| async move {
                    let extent = cladefs::ExtentId { cell: left.id, sequence: 1 };
                    guest.write(extent, 0, &block_of(round, 1)).await.unwrap();
                    guest.commit(cladefs::Commit::Uploaded).await.unwrap();
                });
                writing.await.unwrap();
                taken.insert(left, (asking, round));
            }
            known.extend(sim::heal::headed(&cluster).await);
        }
        let started = madsim::time::Instant::now();
        let host = cluster.host_node(1);
        while !sim::cluster::cells_on(host).is_subset(&told)
            || !sim::heal::staged_on(host).is_empty()
        {
            assert!(started.elapsed() < STARTED_WITHIN, "host 1 keeps its copies of {taken:?}");
            madsim::time::sleep(Duration::from_millis(200)).await;
        }
        for (cell, (asking, round)) in taken {
            let reading = used_on(&cluster, 2, cell, move |guest| async move {
                let extent = cladefs::ExtentId { cell: cell.id, sequence: 1 };
                let block = guest.read(extent, 0, 4096).await;
                guest.commit(cladefs::Commit::Uploaded).await.unwrap();
                block
            });
            let block = reading.await.unwrap();
            assert_eq!(block.ok(), Some(block_of(round, 1)), "cell {cell}, of {asking:?}");
            let head = sim::heal::head_healed(&cluster, cell).await;
            assert!(head.is_some_and(|head| !head.deleted()), "cell {cell}, of {asking:?}, ended");
        }
    });
    asking.await.unwrap();
}

/// Board 19989: a new ephemeral cell, or an import still staged, whose making failed, however far it
/// got, and whose maker's daemon died before it could clear it, the bucket being out, goes at the
/// daemon's next start, with its versions: nobody was told its ID, and nobody will ask for it again.
/// (A persistent cell at its own path is kept then, for a caller that may have named it.)
#[madsim::test]
async fn makings_refused_go_at_the_next_start() {
    use bucket_cell::layout::CellId;
    const LEFT: usize = 6;
    const ROUNDS: usize = 600;
    let mut cluster = hosts_to_crash().await;
    let _cleared = ClearedWithoutBucket::of(&cluster);
    let manager = cluster.manager_handle();
    let asking = manager.spawn(async move {
        let of = versioned(&cluster).await;
        let mut told = std::collections::BTreeSet::from([CellId { tenant: 0, id: of.0 }]);
        // How many were left, by how each was asked for.
        let mut left = std::collections::BTreeMap::new();
        let mut rounds = 0..ROUNDS;
        while left.values().sum::<usize>() < LEFT || !left.contains_key(&Asking::ImportVersioned) {
            let round = rounds.next().expect("too few cells were left to clear");
            let asking = [
                Asking::CreateEphemeral,
                Asking::ForkEphemeral,
                Asking::ImportEphemeral,
                Asking::ImportVersioned,
            ];
            let asking = asking[round % asking.len()];
            // The versioned one's only once it is whole, its version uploaded.
            let failing = || {
                if asking != Asking::ImportVersioned {
                    host_fs::faults::set(host_fs::faults::Odds { fail: 0.05, reads: 0.02 });
                }
            };
            let made = made_or_uncleared(asking.ask(&cluster, of, failing)).await;
            if let Some(id) = made {
                cluster.heal_faults();
                told.insert(CellId { tenant: 0, id });
                continue;
            }
            let host = cluster.host_node(1);
            let staged = !sim::heal::staged_on(host).is_empty();
            let unmade = !sim::cluster::cells_on(host).is_subset(&told);
            if staged || unmade && asking != Asking::ImportVersioned {
                *left.entry(asking).or_insert(0) += 1;
                cluster.crash_host(1, false, true).await;
            }
            cluster.heal_faults();
            drop(connect(1).await);
            sim::heal::untold_cleared(&cluster, 1, &told).await;
        }
    });
    asking.await.unwrap();
}

/// Board 19989: a call for a new cell that fails, however it asks, and whichever of its host's disk
/// calls and the bucket's fail, those that clear up after it among them, leaves nothing once they
/// work again, with no restart and nobody asking: no caller was told the cell's ID. Nobody takes
/// what is still to be cleared, and the cells told, and what they hold, stay.
#[madsim::test]
async fn makings_refused_leave_nothing() {
    use bucket_cell::layout::CellId;
    const ROUNDS: usize = 24;
    // Often, so that clearing up fails too; and seldom, so that some are made.
    let disk =
        [(0.1, 0.05), (0.01, 0.005)].map(|(fail, reads)| host_fs::faults::Odds { fail, reads });
    let requests = bucket_cell::faults::Odds {
        fail_before: 0.1,
        fail_after: 0.1,
        ..bucket_cell::faults::Odds::NONE
    };

    let cluster = hosts_to_crash().await;
    let manager = cluster.manager_handle();
    let asking = manager.spawn(async move {
        let of = versioned(&cluster).await;
        let parent = CellId { tenant: 0, id: of.0 };
        let mut told = std::collections::BTreeSet::from([parent]);
        let mut made = std::collections::BTreeMap::new();
        let mut refused = std::collections::BTreeMap::new();
        let mut reserved = 0;
        for round in 0..ROUNDS {
            for asking in Asking::ALL {
                let failing = || {
                    host_fs::faults::set(disk[round / 2 % 2]);
                    if round % 2 == 1 {
                        cluster.faults.set(requests);
                    }
                };
                let answer = asking.ask(&cluster, of, failing).await;
                cluster.heal_faults();
                match answer {
                    Ok(id) => {
                        let cell = CellId { tenant: 0, id };
                        told.insert(cell);
                        made.insert(cell, asking);
                    }
                    Err(errno) => {
                        log::info!("round {round}: {asking:?} refused: {errno:?}");
                        *refused.entry(asking).or_insert(0) += 1;
                    }
                }
                // Its clearing failed too, for now: somebody that found the cell can't have it.
                for left in &sim::cluster::cells_on(cluster.host_node(1)) - &told {
                    let taken = taking(&cluster, 1, left).await.expect_err("taken, uncleared");
                    let opened = used_on(&cluster, 1, left, |_| async {})
                        .await
                        .expect_err("open, uncleared");
                    let busy = [taken, opened].iter().all(|err| *err == cladefs::Errno::EBUSY);
                    reserved += usize::from(busy);
                }
            }
        }
        assert_eq!(refused.len(), Asking::ALL.len(), "each fails at times: {refused:?}");
        assert!(reserved > 0, "no cell still to be cleared was refused as busy");
        assert!(made.values().any(|asking| asking.forks()), "no fork was made: {made:?}");
        sim::heal::untold_cleared(&cluster, 1, &told).await;
        for (cell, asking) in made.into_iter().filter(|(_, asking)| !asking.imports()) {
            let guest = cluster.connect_guest(1).await.unwrap();
            let reading = Cluster::node_handle(cluster.host_node(1)).spawn(async move {
                guest.open_cell(cell).await.unwrap();
                let inherited = cladefs::ExtentId { cell: parent.id, sequence: 1 };
                let block = guest.read(inherited, 0, 4096).await;
                guest.close();
                block
            });
            let block = reading.await.unwrap();
            if asking.forks() {
                assert_eq!(block.ok(), Some(block_of(99, 1)), "cell {cell}, made by {asking:?}");
            }
        }
    });
    asking.await.unwrap();
}

/// Waits for host 1 of `cluster`, started again, to finish every removal cut short.
async fn half_removed_cleared(cluster: &Cluster) {
    let started = madsim::time::Instant::now();
    loop {
        let left = sim::cluster::cells_half_removed(cluster.host_node(1));
        if left.is_empty() {
            return;
        }
        let waited = started.elapsed();
        assert!(waited < STARTED_WITHIN, "host 1, started again, keeps {left:?}");
        madsim::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Board 19989: a cell's removal cut short by a crash at any of its disk calls is finished by its
/// host's next start, or was never begun: nobody has to ask for it again.
#[madsim::test]
async fn removals_cut_short_are_finished() {
    use bucket_cell::layout::CellId;
    use cladefs::cladefsd::control::proto::{DeleteCellRequest, DropCellRequest};
    const REMOVALS: usize = 60;

    let mut cluster = hosts_to_crash().await;
    let manager = cluster.manager_handle();
    let removing = manager.spawn(async move {
        let (parent, version) = versioned(&cluster).await;
        let mut cut_short = 0;
        for round in 0..REMOVALS {
            let forking = || async move {
                let persistent = Some(round % 2 == 0);
                let request =
                    ForkCellRequest { version, cell: parent, persistent, ..Default::default() };
                connect(1).await.fork_cell(request).await
            };
            let cell = calling(1, forking).await.unwrap().into_inner().cell;
            let mut control = connect(1).await;
            let removing = async {
                match round % 4 < 2 {
                    true => control.drop_cell(DropCellRequest { tenant: 0, cell }).await.map(drop),
                    false => {
                        let request = DeleteCellRequest { tenant: 0, cell };
                        control.delete_cell(request).await.map(drop)
                    }
                }
            };
            if crashing_at_any_call(&cluster, 0.2, removing).await.is_none() {
                cut_short += 1;
            }
            half_removed_cleared(&cluster).await;
        }
        assert!(cut_short > 0, "no crash cut a removal short");

        // By hand, a removal's last two states and a making's first, too rare to draw: its tombstone
        // alone, whatever a crash left of that, an empty directory, and one of directories alone.
        let [tombstoned, emptied, begun] =
            [1, 2, 3].map(|n| CellId { tenant: 0, id: parent + n * 0x1000 });
        let leaving = move || {
            let cells = Path::new("/sim-hosts/host1/cells");
            let dir = |cell: CellId| {
                let [tenant, id] =
                    [cell.tenant, cell.id].map(|id| base32_id::Padded(id).to_string());
                cells.join(tenant).join(id)
            };
            assert!(host_fs::metadata(dir(CellId { tenant: 0, id: parent })).is_ok());
            for cell in [tombstoned, emptied] {
                host_fs::create_dir_all_durably(dir(cell)).unwrap();
            }
            host_fs::create_dir_all_durably(dir(begun).join("segments").join("1")).unwrap();
            let tombstone = dir(tombstoned).join("store.deleted");
            host_fs::write(&tombstone, b"").unwrap();
            host_fs::File::open(&tombstone).unwrap().sync_all().unwrap();
            host_fs::sync_dir(&dir(tombstoned)).unwrap();
        };
        let node = Cluster::node_handle(cluster.host_node(1));
        node.spawn(async move { host_fs::may_block(leaving) }).await.unwrap();
        let left = std::collections::BTreeSet::from([tombstoned, emptied, begun]);
        assert_eq!(sim::cluster::cells_half_removed(cluster.host_node(1)), left);
        cluster.crash_host(1, false, true).await;
        half_removed_cleared(&cluster).await;
    });
    removing.await.unwrap();
}

/// Board 19835: a promotion cut short by a crash at any of its disk calls leaves a cell that its
/// host drops, that cut short or not: once its head is swapped, the copy alone, and another host reads all that was
/// committed from the bucket; before, the ephemeral cell, its head ended.
#[madsim::test]
async fn promotions_cut_short_leave_copies_that_drop() {
    use bucket_cell::layout::CellId;
    use cladefs::cladefsd::control::proto::{
        CellKind, DropCellRequest, PromoteEphemeralCellRequest,
    };
    /// How many are to be cut short once their head was swapped, about one in 25; and the most
    /// promoted for that.
    const LEFT_MARKED: usize = 3;
    const PROMOTIONS: u64 = 500;

    let mut cluster = hosts_to_crash().await;
    let manager = cluster.manager_handle();
    let promoting = manager.spawn(async move {
        let (parent, version) = versioned(&cluster).await;
        let mut left_marked = 0;
        let mut rounds = 1..=PROMOTIONS;
        while left_marked < LEFT_MARKED {
            let round = rounds.next().expect("no crash cut promotions short, their head swapped");
            let forking = || async move {
                let persistent = Some(false);
                let request =
                    ForkCellRequest { version, cell: parent, persistent, ..Default::default() };
                connect(1).await.fork_cell(request).await
            };
            let cell = calling(1, forking).await.unwrap().into_inner().cell;
            let id = CellId { tenant: 0, id: cell };
            let written = cladefs::ExtentId { cell, sequence: 1 };
            let guest = cluster.connect_guest(1).await.unwrap();
            let writing = Cluster::node_handle(cluster.host_node(1)).spawn(async move {
                guest.open_cell(id).await.unwrap();
                guest.write(written, 0, &block_of(round, 1)).await.unwrap();
                guest.commit(cladefs::Commit::Uploaded).await.unwrap();
                guest.close();
            });
            writing.await.unwrap();

            let mut control = connect(1).await;
            let request = PromoteEphemeralCellRequest { tenant: 0, cell, token: 1 };
            let promotion = control.promote_ephemeral_cell(request);
            let promoted = crashing_at_any_call(&cluster, 0.15, promotion).await.is_some();
            let head = sim::heal::head_healed(&cluster, id).await.expect("a fork's head");
            let swapped = head.ephemeral_owner.is_none() && head.promoting.is_none();
            assert!(swapped || !promoted, "cell {id}, promoted, is ephemeral: {head:?}");

            let copy = sim::cluster::cells_marked(cluster.host_node(1), "promoting");
            left_marked += usize::from(swapped && copy.contains_key(&id));
            // Itself cut short, a drop is asked for again, and finds nothing if it was done.
            let request = DropCellRequest { tenant: 0, cell };
            let mut control = connect(1).await;
            let dropping = control.drop_cell(request.clone());
            if crashing_at_any_call(&cluster, 0.3, dropping).await.is_none() {
                let request = &request;
                let dropping = || async move { connect(1).await.drop_cell(request.clone()).await };
                let dropped = calling(1, dropping).await.map(drop);
                let gone = matches!(dropped, Ok(()) | Err(cladefs::Errno::ENOENT));
                assert!(gone, "cell {id}'s copy drops not ({dropped:?}): {head:?}");
            }
            let left = sim::cluster::cells_on(cluster.host_node(1));
            assert!(!left.contains(&id), "cell {id}'s copy, dropped, is there: {head:?}");
            if !swapped {
                let head = sim::heal::head_healed(&cluster, id).await;
                assert!(head.is_none_or(|head| head.deleted()), "cell {id}, dropped, has a head");
                continue;
            }

            let taking = || async move {
                let request = CreateCellRequest {
                    cell,
                    capacity: 64 << 20,
                    kind: CellKind::Disk.into(),
                    token: Some(2),
                    ..Default::default()
                };
                connect(2).await.create_cell(request).await
            };
            calling(2, taking).await.unwrap();
            let guest = cluster.connect_guest(2).await.unwrap();
            let reading = Cluster::node_handle(cluster.host_node(2)).spawn(async move {
                guest.open_cell(id).await.unwrap();
                let block = guest.read(written, 0, 4096).await;
                guest.close();
                block
            });
            let block = reading.await.unwrap();
            assert_eq!(block.ok(), Some(block_of(round, 1)), "cell {id}, promoted and taken");
        }

        // By hand, what a crash that kept the last of a removal's calls and not the first leaves,
        // too rare to draw: the marker alone, in the directory of a cell of the parent's tenant.
        let id = CellId { tenant: 0, id: parent + 0x1000 };
        let leaving = move || {
            let [parent, tenant] = [parent, 0].map(|id| base32_id::Padded(id).to_string());
            let cells = Path::new("/sim-hosts/host1/cells").join(tenant);
            assert!(host_fs::metadata(cells.join(parent)).is_ok(), "cells are not in {cells:?}");
            let left = cells.join(base32_id::Padded(id.id).to_string());
            host_fs::create_dir_all_durably(&left).unwrap();
            host_fs::write(left.join("promoting"), b"1").unwrap();
            host_fs::File::open(left.join("promoting")).unwrap().sync_all().unwrap();
            host_fs::sync_dir(&left).unwrap();
        };
        let node = Cluster::node_handle(cluster.host_node(1));
        node.spawn(async move { host_fs::may_block(leaving) }).await.unwrap();
        cluster.crash_host(1, false, true).await;
        assert!(sim::cluster::cells_on(cluster.host_node(1)).contains(&id));
        let dropping = || async move {
            connect(1).await.drop_cell(DropCellRequest { tenant: 0, cell: id.id }).await
        };
        let dropped = calling(1, dropping).await.map(drop);
        assert_eq!(dropped, Ok(()), "a removal cut short is not finished");
        assert!(!sim::cluster::cells_on(cluster.host_node(1)).contains(&id));
    });
    promoting.await.unwrap();
}

#[test]
fn ephemeral_cells_survive_disk_faults() {
    run_seed_profile(sim::SeedProfile::EphemeralDisk);
}

#[test]
fn ephemeral_cells_survive_aborted_migrations() {
    run_seed_profile(sim::SeedProfile::EphemeralAborts);
}

/// Board 14975: an ephemeral disk cell forked on host 1, written across crashes and bucket faults,
/// optionally pre-copied/aborted, promoted into the bucket on host 1 (surviving mid-promotion kill
/// and retry), and then taken on host 2 from the bucket alone: every block told committed on host
/// 1 and the inherited parent block read identically on host 2, and host 1's ephemeral journal
/// note is retired.
#[madsim::test]
async fn ephemeral_promotion_survives_crashes_and_takeover() {
    use cladefs::cladefsd::control::proto::{
        AbortEphemeralPromotionRequest, CellKind, CreateCellRequest,
        PrepareEphemeralPromotionRequest, PromoteEphemeralCellRequest, StatCellRequest,
    };
    use madsim::rand::Rng as _;

    let (bucket, faults) = world();
    let (nodes, roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let handle = madsim::runtime::Handle::current();
    let manager = manager();
    let node = |host: usize| handle.get_node(nodes[host].id()).unwrap();

    let (parent, child) = fork_ephemeral(&node(0), &manager).await.unwrap();
    let child_id = cladefs::CellId { tenant: 0, id: child };

    // Write 4 ephemeral blocks on host 1 and flush them locally (ephemeral cells have no uploader,
    // so Commit::Uploaded completes once flushed to host disk).
    let mut expected: std::collections::BTreeMap<u64, Vec<u8>> = std::collections::BTreeMap::new();
    for seq in 1..=4u64 {
        expected.insert(seq, block_of(1, seq));
    }
    node(0)
        .spawn({
            let expected = expected.clone();
            async move {
                let guest = guest().await;
                let opened = guest.open_cell(child_id).await.unwrap();
                assert_eq!(opened, child);
                for (seq, block) in expected {
                    let extent = cladefs::ExtentId { cell: child, sequence: seq };
                    guest.write(extent, 0, &block).await.unwrap();
                    guest.commit(cladefs::Commit::Uploaded).await.unwrap();
                }
                guest.close();
            }
        })
        .await
        .unwrap();

    // Prepare pre-copy, abort once, then write 2 more ephemeral blocks.
    manager
        .spawn(async move {
            calling(1, || async move {
                connect(1)
                    .await
                    .prepare_ephemeral_promotion(PrepareEphemeralPromotionRequest {
                        tenant: 0,
                        cell: child,
                        token: 1,
                    })
                    .await
            })
            .await
            .unwrap();
            calling(1, || async move {
                connect(1)
                    .await
                    .abort_ephemeral_promotion(AbortEphemeralPromotionRequest {
                        tenant: 0,
                        cell: child,
                    })
                    .await
            })
            .await
            .unwrap();
        })
        .await
        .unwrap();
    for seq in 5..=6u64 {
        expected.insert(seq, block_of(2, seq));
    }
    node(0)
        .spawn({
            let extra: Vec<(u64, Vec<u8>)> =
                (5..=6u64).map(|seq| (seq, block_of(2, seq))).collect();
            async move {
                let guest = guest().await;
                let opened = guest.open_cell(child_id).await.unwrap();
                assert_eq!(opened, child);
                for (seq, block) in extra {
                    let extent = cladefs::ExtentId { cell: child, sequence: seq };
                    guest.write(extent, 0, &block).await.unwrap();
                    guest.commit(cladefs::Commit::Uploaded).await.unwrap();
                }
                guest.close();
            }
        })
        .await
        .unwrap();

    // Promote into the bucket, possibly killing host 1 mid-promotion and retrying after restart.
    let kill_mid = madsim::rand::thread_rng().gen_bool(0.5);
    let promoting = manager.spawn(async move {
        let mut client = connect(1).await;
        let call = client.promote_ephemeral_cell(PromoteEphemeralCellRequest {
            tenant: 0,
            cell: child,
            token: 1,
        });
        if kill_mid {
            madsim::time::timeout(Duration::from_secs(10), call).await
        } else {
            Ok(call.await)
        }
    });
    if kill_mid {
        let after = Duration::from_millis(madsim::rand::thread_rng().gen_range(5..80));
        madsim::time::sleep(after).await;
        // Replaced immediately by `node_local::restart` next.
        let _ = node_local::kill(nodes[0].id()).await;
        node_local::restart(nodes[0].id()).await;
    }
    let first = promoting.await.unwrap();
    // Heal bucket faults and retry promotion (must succeed idempotently whether the first RPC
    // failed mid-flight or succeeded with a lost reply; review 231 #1176).
    faults.set(bucket_cell::faults::Odds::NONE);
    if !matches!(first, Ok(Ok(_))) {
        manager
            .spawn(async move {
                calling(1, || async move {
                    connect(1)
                        .await
                        .promote_ephemeral_cell(PromoteEphemeralCellRequest {
                            tenant: 0,
                            cell: child,
                            token: 1,
                        })
                        .await
                })
                .await
                .unwrap();
            })
            .await
            .unwrap();
    }
    // Second call on the already-promoted cell also succeeds idempotently (review 231 #1176).
    manager
        .spawn(async move {
            connect(1)
                .await
                .promote_ephemeral_cell(PromoteEphemeralCellRequest {
                    tenant: 0,
                    cell: child,
                    token: 1,
                })
                .await
                .unwrap();
        })
        .await
        .unwrap();

    // Host 1 reports ephemeral=false and has retired its ephemeral journal note.
    let ephemeral = manager
        .spawn(async move {
            connect(1)
                .await
                .stat_cell(StatCellRequest { tenant: 0, cell: child })
                .await
                .unwrap()
                .into_inner()
                .ephemeral
        })
        .await
        .unwrap();
    assert!(!ephemeral, "promoted cell on host 1 must report ephemeral=false");
    let cells_dir = roots[0].join("ephemeral/cells");
    let has_note = node(0)
        .spawn(async move {
            host_fs::may_block(|| {
                host_fs::read_dir(cells_dir).is_ok_and(|mut found| found.next().is_some())
            })
        })
        .await
        .unwrap();
    assert!(!has_note, "ephemeral journal note on host 1 must be retired");

    // Take the promoted cell on host 2 from the bucket (with fencing token 2) and verify all data.
    manager
        .spawn(async move {
            connect(2)
                .await
                .create_cell(CreateCellRequest {
                    tenant: 0,
                    cell: child,
                    capacity: 1 << 24,
                    kind: CellKind::Disk.into(),
                    token: Some(2),
                    ..Default::default()
                })
                .await
                .unwrap();
        })
        .await
        .unwrap();

    assert!(!expected.is_empty());
    let (inherited, read_back) = node(1)
        .spawn({
            let expected = expected.clone();
            async move {
                let guest = guest().await;
                let opened =
                    guest.open_cell(cladefs::CellId { tenant: 0, id: child }).await.unwrap();
                assert_eq!(opened, child);
                let inherited =
                    guest.read(cladefs::ExtentId { cell: parent, sequence: 1 }, 0, 4096).await;
                let mut got = Vec::new();
                for &seq in expected.keys() {
                    let ext = cladefs::ExtentId { cell: child, sequence: seq };
                    got.push((seq, guest.read(ext, 0, 4096).await));
                }
                guest.close();
                (inherited, got)
            }
        })
        .await
        .unwrap();
    assert_eq!(inherited.ok(), Some(block_of(99, 1)));
    for (seq, block) in read_back {
        assert_eq!(block.ok().as_ref(), expected.get(&seq), "mismatch at sequence {seq}");
    }
}

/// Regression test: promoting an ephemeral cell (both direct `PromoteEphemeralCell` and
/// `PrepareEphemeralPromotion` pre-copy + cutover delta) must seed the host's `PartCache` with
/// every uploaded framed segment so `MakeVersion` -> `SyncCell` -> `DropCell` ->
/// `ForkCell(ephemeral=true)` on the same host reads back all promoted extents from `PartCache`
/// with zero bucket GETs for segment tails or payloads.
#[madsim::test]
async fn ephemeral_promotion_seeds_part_cache_for_subsequent_forks() {
    use bucket_cell::object_bucket::{Request, Upload};
    use bucket_cell::trace::Source;
    use cladefs::cladefsd::control::proto::{
        DropCellRequest, ForkCellRequest, MakeVersionRequest, PrepareEphemeralPromotionRequest,
        PromoteEphemeralCellRequest, SyncCellRequest,
    };

    let (bucket, faults) = world();
    faults.set(bucket_cell::faults::Odds::NONE);
    let (nodes, _roots) =
        hosts_keeping(1, &bucket, Kept { part_cache: true, ephemeral: true, ..Kept::NONE });
    let _ended = Ended(vec![nodes[0].id()]);
    let handle = madsim::runtime::Handle::current();
    let node = || handle.get_node(nodes[0].id()).unwrap();
    let mgr = manager();

    for use_precopy in [false, true] {
        let (_parent, child) = fork_ephemeral(&node(), &mgr).await.unwrap();
        let daemon = daemon_on(nodes[0].id()).expect("daemon booted");
        let host_bucket = daemon.home_bucket().expect("host home bucket");
        let child_id = cladefs::CellId { tenant: 0, id: child };
        let expected: std::collections::BTreeMap<u64, Vec<u8>> =
            (1..=6u64).map(|seq| (seq, block_of(if use_precopy { 20 } else { 10 }, seq))).collect();

        if use_precopy {
            let (written_tx, written_rx) = tokio::sync::oneshot::channel::<()>();
            let (delta_tx, delta_rx) = tokio::sync::oneshot::channel::<()>();
            let guest_task = node().spawn({
                let expected = expected.clone();
                async move {
                    let guest = guest().await;
                    let opened = guest.open_cell(child_id).await.unwrap();
                    assert_eq!(opened, child);
                    for seq in 1..=4u64 {
                        let ext = cladefs::ExtentId { cell: child, sequence: seq };
                        guest.write(ext, 0, &expected[&seq]).await.unwrap();
                        guest.commit(cladefs::Commit::Uploaded).await.unwrap();
                    }
                    let _ = written_tx.send(());
                    delta_rx.await.unwrap();
                    for seq in 5..=6u64 {
                        let ext = cladefs::ExtentId { cell: child, sequence: seq };
                        guest.write(ext, 0, &expected[&seq]).await.unwrap();
                        guest.commit(cladefs::Commit::Uploaded).await.unwrap();
                    }
                    guest.close();
                }
            });
            written_rx.await.unwrap();

            let segs_before_precopy = host_bucket.stats().uploaded(Upload::Segments);
            mgr.spawn(async move {
                connect(1)
                    .await
                    .prepare_ephemeral_promotion(PrepareEphemeralPromotionRequest {
                        tenant: 0,
                        cell: child,
                        token: 1,
                    })
                    .await
                    .unwrap();
            })
            .await
            .unwrap();

            // Wait for background pre-copy to upload at least one `Continued` segment for 1..=4.
            let bound = Bound::new(Duration::from_secs(10));
            while host_bucket.stats().uploaded(Upload::Segments) <= segs_before_precopy {
                assert!(!bound.passed(), "pre-copy never uploaded a segment: {bound}");
                madsim::time::sleep(Duration::from_millis(50)).await;
            }

            let _ = delta_tx.send(());
            guest_task.await.unwrap();
        } else {
            node()
                .spawn({
                    let expected = expected.clone();
                    async move {
                        let guest = guest().await;
                        let opened = guest.open_cell(child_id).await.unwrap();
                        assert_eq!(opened, child);
                        for (seq, block) in expected {
                            let ext = cladefs::ExtentId { cell: child, sequence: seq };
                            guest.write(ext, 0, &block).await.unwrap();
                            guest.commit(cladefs::Commit::Uploaded).await.unwrap();
                        }
                        guest.close();
                    }
                })
                .await
                .unwrap();
        }

        // Wait briefly if `guest.close()` is still releasing the cell handle on the daemon. One that
        // fails once all is uploaded (`buggify!`) is asked for again: that uploads nothing more if
        // the cell's head was swapped, and all of the cell anew, pre-copied or not, if it wasn't.
        let promoted = mgr
            .spawn(async move {
                let mut failures = 0;
                for _ in 0..20 {
                    match connect(1)
                        .await
                        .promote_ephemeral_cell(PromoteEphemeralCellRequest {
                            tenant: 0,
                            cell: child,
                            token: 1,
                        })
                        .await
                    {
                        Ok(resp) => return (failures, resp.into_inner().segments_uploaded),
                        Err(status) => match cladefs::cladefsd::control::errno(&status) {
                            Some(cladefs::Errno::EBUSY) => {}
                            Some(cladefs::Errno::EIO) => failures += 1,
                            _ => panic!("PromoteEphemeralCell failed: {status}"),
                        },
                    }
                    madsim::time::sleep(Duration::from_millis(50)).await;
                }
                panic!("PromoteEphemeralCell stayed EBUSY or EIO");
            })
            .await
            .unwrap();

        let (failures, uploaded) = promoted;
        // Failed twice, it may have uploaded all anew in between.
        let anew = failures > 1 || failures == 1 && uploaded > 0;
        let min_segments = if use_precopy && !anew { 2 } else { 1 };
        assert!(
            uploaded >= min_segments || failures > 0 && uploaded == 0,
            "use_precopy={use_precopy}: expected >= {min_segments} uploaded segments, got {uploaded}"
        );

        let grandchild = mgr
            .spawn(async move {
                let mut client = connect(1).await;
                let version = client
                    .make_version(MakeVersionRequest { tenant: 0, cell: child, keep_last: 0 })
                    .await
                    .unwrap()
                    .into_inner()
                    .version;
                client.sync_cell(SyncCellRequest { tenant: 0, cell: child }).await.unwrap();
                client.drop_cell(DropCellRequest { tenant: 0, cell: child }).await.unwrap();
                client
                    .fork_cell(ForkCellRequest {
                        tenant: 0,
                        cell: child,
                        version,
                        persistent: Some(false),
                        ..Default::default()
                    })
                    .await
                    .unwrap()
                    .into_inner()
                    .cell
            })
            .await
            .unwrap();

        let fetches_before = cladefs::bucket::memory_on(daemon.host()).fetches();
        let stats_before = host_bucket.stats();

        let read_back = node()
            .spawn({
                let seqs: Vec<u64> = expected.keys().copied().collect();
                async move {
                    let guest = guest().await;
                    let opened = guest
                        .open_cell(cladefs::CellId { tenant: 0, id: grandchild })
                        .await
                        .unwrap();
                    assert_eq!(opened, grandchild);
                    let mut got = Vec::with_capacity(seqs.len());
                    for seq in seqs {
                        let ext = cladefs::ExtentId { cell: child, sequence: seq };
                        let bytes = guest.read(ext, 0, 4096).await.unwrap();
                        got.push((seq, bytes));
                    }
                    guest.close();
                    got
                }
            })
            .await
            .unwrap();

        for (seq, bytes) in read_back {
            assert_eq!(bytes, expected[&seq], "use_precopy={use_precopy}: mismatch at seq {seq}");
        }

        let fetches_after = cladefs::bucket::memory_on(daemon.host()).fetches();
        let stats_after = host_bucket.stats();
        let part_cache_parts = fetches_after.parts(Source::PartCache).count
            - fetches_before.parts(Source::PartCache).count;
        let part_cache_tails =
            fetches_after.tails(Source::PartCache) - fetches_before.tails(Source::PartCache);
        let bucket_parts =
            fetches_after.parts(Source::Bucket).count - fetches_before.parts(Source::Bucket).count;
        let bucket_tails =
            fetches_after.tails(Source::Bucket) - fetches_before.tails(Source::Bucket);
        let bucket_get_ranges =
            stats_after.requests(Request::GetRange) - stats_before.requests(Request::GetRange);

        assert_eq!(
            bucket_parts, 0,
            "use_precopy={use_precopy}: promoted extents must not miss PartCache to bucket \
             (bucket_parts={bucket_parts}, part_cache_parts={part_cache_parts})"
        );
        assert_eq!(
            bucket_tails, 0,
            "use_precopy={use_precopy}: promoted segment tails must not miss PartCache to bucket \
             (bucket_tails={bucket_tails}, part_cache_tails={part_cache_tails})"
        );
        assert_eq!(
            bucket_get_ranges, 0,
            "use_precopy={use_precopy}: expected 0 bucket range GETs on warm readback \
             (got {bucket_get_ranges})"
        );
        assert!(
            part_cache_parts >= min_segments,
            "use_precopy={use_precopy}: expected >= {min_segments} PartCache part hits, got {part_cache_parts}"
        );
        assert!(
            part_cache_tails >= min_segments,
            "use_precopy={use_precopy}: expected >= {min_segments} PartCache tail hits, got {part_cache_tails}"
        );
    }
}

/// The first block of `extent` of `cell`, read by a guest on `host`, as a guest started again does
/// if its host is: a host whose daemon's boot fails, its disk failing as the seed says, is started
/// again, and a guest of it ends with it (board 7050). `host` gives its node anew each try: a
/// node's handle is of the node as it was, which a start again replaces, and a task spawned
/// through the old one is cancelled at once.
#[allow(dead_code)]
async fn read_on(
    host: impl Fn() -> madsim::runtime::NodeHandle,
    cell: u64,
    extent: cladefs::ExtentId,
) -> Result<Vec<u8>, cladefs::Errno> {
    for _ in 0..100 {
        let read = host().spawn(async move {
            let guest = guest().await;
            guest.open_cell(cladefs::CellId { tenant: 0, id: cell }).await?;
            let read = guest.read(extent, 0, 4096).await;
            guest.close();
            read
        });
        match read.await {
            Ok(read) => return read,
            Err(ended) if ended.is_cancelled() => {
                log::info!("{:?}: started again, its guest's read with it", host().id());
                madsim::time::sleep(Duration::from_millis(200)).await;
            }
            Err(ended) => panic!("{:?}'s guest's read: {ended}", host().id()),
        }
    }
    panic!("{:?} never read {extent:?}", host().id())
}

/// cladefs: what `work` gives, run on `host`'s node, run again if the node is killed meanwhile and
/// started anew (board 14565): a workload family's kill may land as the run's last checks read, its
/// task cancelled with the node, which is no loss.
async fn again_on<T, F>(host: impl Fn() -> madsim::runtime::NodeHandle, work: impl Fn() -> F) -> T
where
    T: Send + 'static,
    F: std::future::Future<Output = T> + Send + 'static,
{
    for _ in 0..100 {
        match host().spawn(work()).await {
            Ok(done) => return done,
            Err(ended) if ended.is_cancelled() => {
                log::info!("{:?}: started again, its check with it", host().id());
                madsim::time::sleep(Duration::from_millis(200)).await;
            }
            Err(ended) => panic!("{:?}'s check: {ended}", host().id()),
        }
    }
    panic!("{:?} never finished its check", host().id())
}

/// A disk fault can refuse the creation of the fork's first open segment with ENOSPC
/// (board 17985). Like EIO, this fails one operation. Require the very same fork to
/// sync on retry before deleting its base and checking the inherited block.
#[allow(dead_code)]
async fn sync_fork<T, F>(
    host: u8,
    disk_faults: bool,
    sync: impl Fn() -> F,
) -> Result<T, cladefs::Errno>
where
    F: std::future::Future<Output = Result<T, tonic::Status>>,
{
    match calling(host, &sync).await {
        Err(cladefs::Errno::ENOSPC) if disk_faults => calling(host, sync).await,
        result => result,
    }
}

/// Calls `call` on host `host`'s control API until it answers otherwise than the bucket or a peer
/// being out of reach: what it answered.
async fn calling<T, F>(host: u8, call: impl Fn() -> F) -> Result<T, cladefs::Errno>
where
    F: std::future::Future<Output = Result<T, tonic::Status>>,
{
    answering(host, call).await.map_err(|status| {
        cladefs::cladefsd::control::errno(&status).expect("`answering` returns an errno's status")
    })
}

/// What [`calling`] does, its answer the whole status, message and all: one saying an errno other
/// than the bucket or a peer being out of reach (`ENOTCONN`, `EIO`). It asks again for as long as
/// the world may keep a host from answering, [`STARTED_WITHIN`] from the first such refusal: a call
/// that needs a peer, as a hand-over or a migration needs its target, answers `ENOTCONN` while
/// that peer's boots fail and madsim starts it again (board 17902: a hand-over's target whose boot
/// failed on a disk fault outlasted the 20 s a hundred tries had given it).
async fn answering<T, F>(host: u8, call: impl Fn() -> F) -> Result<T, tonic::Status>
where
    F: std::future::Future<Output = Result<T, tonic::Status>>,
{
    let mut refused_since = None;
    loop {
        match call().await {
            Ok(done) => return Ok(done),
            Err(status) => match cladefs::cladefsd::control::errno(&status) {
                Some(errno) if !matches!(errno, cladefs::Errno::ENOTCONN | cladefs::Errno::EIO) => {
                    log::info!("host {host}: answered {errno:?}: {}", status.message());
                    return Err(status);
                }
                errno => {
                    log::info!("host {host}: {errno:?} {}", status.message());
                    let since = *refused_since.get_or_insert_with(madsim::time::Instant::now);
                    if since.elapsed() >= STARTED_WITHIN {
                        panic!("host {host} never answered within {STARTED_WITHIN:?}");
                    }
                    madsim::time::sleep(Duration::from_millis(200)).await;
                }
            },
        }
    }
}

/// cladefs: migrates ephemeral cell `cell` of tenant 0 from host `source` to host `target`, as a
/// manager does: asked again while the source answers `ENOTCONN`, MigrateEphemeralCell's answer
/// for a target that answered none of its prepares (`migration::refusal`: unanswered, worth asking
/// again), as a target still booting, or started again, answers none (board 17462). The
/// migration's ID, or what the source answered else.
async fn migrating(source: u8, target: u8, cell: u64) -> Result<u64, tonic::Status> {
    use cladefs::cladefsd::control::proto::MigrateEphemeralCellRequest;
    let request = MigrateEphemeralCellRequest { tenant: 0, cell, peer: peer(target).to_string() };
    answering(source, || {
        let request = request.clone();
        async move { connect(source).await.migrate_ephemeral_cell(request).await }
    })
    .await
    .map(|migrated| migrated.into_inner().migration)
}

/// An ephemeral cell forked on host 1, `host`, of a version of a base there whose block it
/// inherits (`block_of(99, 1)`), its calls from `manager`: the base's cell, and the ephemeral
/// one's.
async fn fork_ephemeral(
    host: &madsim::runtime::NodeHandle,
    manager: &madsim::runtime::NodeHandle,
) -> Result<(u64, u64), String> {
    let (parent, version) = host
        .spawn(async move {
            let guest = guest().await;
            let cell = guest.open_new(0, 64 << 20).await.unwrap();
            let extent = cladefs::ExtentId { cell, sequence: 1 };
            guest.write(extent, 0, &block_of(99, 1)).await.unwrap();
            guest.commit(cladefs::Commit::Uploaded).await.unwrap();
            let version = guest.make_version().await.unwrap();
            guest.close();
            (cell, version)
        })
        .await
        .unwrap();
    let forked = manager.spawn(async move {
        // The version uploaded first, which a fork of it reads in the bucket. Under seeded bucket
        // faults, `guest.close()` above can still be finishing its close upload past
        // `CLOSING_WAIT` (10 s), so `sync_cell` legitimately answers `EBUSY` until the close ends
        // (board 13812).
        let syncing = || async move {
            connect(1).await.sync_cell(SyncCellRequest { tenant: 0, cell: parent }).await
        };
        let mut synced = Err(cladefs::Errno::EBUSY);
        for _ in 0..20 {
            match calling(1, syncing).await {
                Ok(_) => {
                    synced = Ok(());
                    break;
                }
                Err(cladefs::Errno::EBUSY) => {
                    madsim::time::sleep(Duration::from_millis(200)).await;
                }
                Err(err) => {
                    synced = Err(err);
                    break;
                }
            }
        }
        synced.unwrap();
        let stating = || async move {
            connect(1).await.stat_cell(StatCellRequest { tenant: 0, cell: parent }).await
        };
        let stated = calling(1, stating).await.unwrap().into_inner();
        assert_eq!(stated.cell, parent);
        calling(1, || {
            let request = ForkCellRequest {
                version,
                tenant: stated.tenant,
                cell: stated.cell,
                persistent: Some(false),
                ..ForkCellRequest::default()
            };
            async move { connect(1).await.fork_cell(request).await }
        })
        .await
    });
    let child = forked.await.unwrap().map_err(|errno| format!("forking: {errno:?}"))?;
    Ok((parent, child.into_inner().cell))
}

use cladefs::cladefsd::migration::{TargetFault, target_fault};

/// Board 17160. Lose the source before it can retry a durable acceptance. The
/// reaper and boot recovery must each save the staged head from the collector.
#[madsim::test]
async fn accepted_promotion_survives_idle_reaping() {
    recover_staged_promotion(false).await;
}

#[madsim::test]
async fn accepted_promotion_survives_target_restart() {
    recover_staged_promotion(true).await;
}

async fn recover_staged_promotion(restart: bool) {
    use cladefs::cladefsd::control::proto::{
        AbortEphemeralPromotionRequest, HandOverEphemeralCellRequest,
        PrepareEphemeralPromotionRequest, PromoteEphemeralCellRequest,
    };
    let (bucket, faults) = world();
    faults.set(bucket_cell::faults::Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let manager = manager();
    let (parent, child) = fork_ephemeral(&nodes[0], &manager).await.unwrap();
    let id = cladefs::CellId { tenant: 0, id: child };
    manager
        .spawn(async move {
            let mut client = connect(1).await;
            client
                .prepare_ephemeral_promotion(PrepareEphemeralPromotionRequest {
                    tenant: 0,
                    cell: child,
                    token: 1,
                })
                .await
                .unwrap();
            // Stop pre-copy to permit migration. The staged head survives the abort.
            client
                .abort_ephemeral_promotion(AbortEphemeralPromotionRequest {
                    tenant: 0,
                    cell: child,
                })
                .await
                .unwrap();
            // Host 2 named before anything said it serves: it may be booting still.
            migrating(1, 2, child).await.unwrap();
        })
        .await
        .unwrap();
    let head = bucket_cell::head::get(&*bucket, id).await.unwrap().unwrap();
    let source = head.promoting.unwrap();
    let target = daemon_on(nodes[1].id()).unwrap();
    target_fault(&target, Some(TargetFault::AfterAccept));
    let result = manager
        .spawn(async move {
            connect(1)
                .await
                .hand_over_ephemeral_cell(HandOverEphemeralCellRequest { tenant: 0, cell: child })
                .await
                .map_err(|s| cladefs::cladefsd::control::errno(&s))
        })
        .await
        .unwrap();
    if !restart {
        target_fault(&target, None);
    }
    drop(target);
    assert_eq!(result.unwrap_err(), Some(cladefs::Errno::ENOTCONN));
    kill_down(nodes[0].id()).await;
    if restart {
        restart_host(nodes[1].id()).await;
        // Check boot itself, before the first 75s reaper tick can repair it.
        let boot = madsim::time::Instant::now();
        while !daemon_on(nodes[1].id()).is_some_and(|d| d.serving()) {
            assert!(boot.elapsed() < Duration::from_secs(60), "target did not restart");
            madsim::time::sleep(Duration::from_millis(100)).await;
        }
    } else {
        madsim::time::sleep(Duration::from_secs(310)).await;
    }
    let parent = cladefs::CellId { tenant: 0, id: parent };
    let buckets = [bucket_cell::layout::ephemeral_bucket(parent)].into_iter().collect();
    bucket_cell::lifecycle::decommission(&*bucket, &buckets, source).await.unwrap();
    let mut gc = bucket_cell::collector::Collector::new();
    gc.collect(&*bucket, 1).await.unwrap();
    let staged = bucket_cell::head::get(&*bucket, id).await.unwrap().unwrap();
    let destination = cladefs::ephemeral_host::host_on(daemon_on(nodes[1].id()).unwrap().host())
        .unwrap()
        .incarnation();
    assert_ne!(source, destination);
    assert!(!staged.deleted());
    assert_eq!(staged.promoting, Some(destination));
    manager
        .spawn(async move {
            let promoting = || async move {
                let request = PromoteEphemeralCellRequest { tenant: 0, cell: child, token: 2 };
                connect(2).await.promote_ephemeral_cell(request).await
            };
            answering(2, promoting).await.unwrap();
        })
        .await
        .unwrap();
    madsim::runtime::Handle::current()
        .get_node(nodes[1].id())
        .unwrap()
        .spawn(async move {
            let g = guest().await;
            g.open_cell(id).await.unwrap();
            assert_eq!(
                g.read(cladefs::ExtentId { cell: parent.id, sequence: 1 }, 0, 4096).await.unwrap(),
                block_of(99, 1)
            );
            g.close();
        })
        .await
        .unwrap();
}

/// Board 8577: a target that takes a migration's files and never answers (failpoint
/// `migration::file_unanswered`: its handler wedged, as a stalled disk leaves it, its connection
/// alive) holds neither the source's rounds nor its hand-over. The rounds' request of a kept
/// segment unanswered, HandOverCell answers ENOTCONN once one piece's bound is past
/// (`migration::PIECE_BOUND`, 30 s), not the round's and then its own: the round, stopped, held
/// nothing the hand-over waited for. The cell is given up still, and held no more: the target
/// answering again, AbortMigration has it refused there and served on the source again (EAGAIN, as
/// HandOverCell answers), its blocks reading as written, nothing of it left on the target; then it
/// migrates there whole.
#[madsim::test]
async fn hand_overs_to_wedged_targets_end_within_their_bound() {
    use cladefs::Errno;
    use cladefs::cladefsd::control::errno;
    use cladefs::cladefsd::control::proto::{
        AbortEphemeralMigrationRequest, HandOverEphemeralCellRequest,
    };
    const PIECE_BOUND: Duration = Duration::from_secs(30);
    const BLOCKS: u64 = 4;
    let (bucket, faults) = world();
    faults.set(bucket_cell::faults::Odds::NONE);
    let (nodes, roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let handle = madsim::runtime::Handle::current();
    let node = |host: usize| handle.get_node(nodes[host].id()).unwrap();
    let manager = manager();
    let (_, child) = fork_ephemeral(&node(0), &manager).await.unwrap();
    let child_id = cladefs::CellId { tenant: 0, id: child };
    // Blocks committed, the last a commit after `segment_age` (60 s), which closes the segment
    // holding them; framed on a thread of its own, it is a kept segment, which the rounds send.
    let (here, files) = node(0)
        .spawn(async move {
            let guest = guest().await;
            let cell = guest.open_cell(child_id).await.unwrap();
            for sequence in 1..=BLOCKS {
                if sequence == BLOCKS {
                    madsim::time::sleep(Duration::from_secs(61)).await;
                }
                let extent = cladefs::ExtentId { cell, sequence };
                guest.write(extent, 0, &block_of(1, sequence)).await.unwrap();
                guest.commit(cladefs::Commit::Uploaded).await.unwrap();
            }
            guest.close();
            let writing =
                host_fs::may_block(|| current_daemon().unwrap().cell_path(child_id)).unwrap();
            let listed = || {
                host_fs::may_block(|| {
                    let mut files = Vec::new();
                    let mut dirs = vec![writing.clone()];
                    while let Some(dir) = dirs.pop() {
                        for entry in host_fs::read_dir(&dir).unwrap() {
                            let entry = entry.unwrap();
                            match entry.metadata().unwrap().is_dir() {
                                true => dirs.push(entry.path()),
                                false => files.push(entry.path()),
                            }
                        }
                    }
                    files
                })
            };
            let segments = writing.join("segments");
            for _ in 0..60 {
                if listed().iter().any(|path| path.starts_with(&segments)) {
                    break;
                }
                madsim::time::sleep(Duration::from_secs(1)).await;
            }
            let files = listed();
            (writing, files)
        })
        .await
        .unwrap();
    let segments = here.join("segments");
    let kept = files.iter().any(|path| path.starts_with(&segments));
    assert!(kept, "no kept segment for the rounds to send: {files:?}");

    let target = daemon_on(nodes[1].id()).unwrap();
    target_fault(&target, Some(TargetFault::FileUnanswered));
    let migrate = move || migrating(1, 2, child);
    manager.spawn(migrate()).await.unwrap().unwrap();
    // The rounds' first request of the kept segment sent, and unanswered.
    madsim::time::sleep(Duration::from_secs(2)).await;
    let hand_over = move || {
        let request = HandOverEphemeralCellRequest { tenant: 0, cell: child };
        async move { connect(1).await.hand_over_ephemeral_cell(request).await.map(drop) }
    };
    let timed = manager.spawn(async move {
        let started = madsim::time::Instant::now();
        let answered = hand_over().await.map_err(|status| errno(&status));
        (answered, started.elapsed())
    });
    let (answered, took) = timed.await.unwrap();
    target_fault(&target, None);
    assert_eq!(answered, Err(Some(Errno::ENOTCONN)));
    // Storage v11 writes the pending Transfer to `<child>head` before calling the target, so
    // `buggify::hold(ZOMBIE_HOLD)` can delay that conditional write by up to `ZOMBIE_HOLD` (8 s)
    // on top of the 30 s `PIECE_BOUND` timeout on the wedged target RPC.
    let bound = PIECE_BOUND + bucket_cell::object_bucket::ZOMBIE_HOLD + Duration::from_secs(5);
    assert!(took >= PIECE_BOUND && took < bound, "{took:?} (bound {bound:?})");
    // Given up still: it opens not.
    let opened =
        node(0).spawn(async move { guest().await.open_cell(child_id).await }).await.unwrap();
    assert_eq!(opened, Err(Errno::EBUSY));

    let aborted = manager.spawn(async move {
        let request = AbortEphemeralMigrationRequest { tenant: 0, cell: child };
        connect(1)
            .await
            .abort_ephemeral_migration(request)
            .await
            .map(drop)
            .map_err(|status| errno(&status))
    });
    assert_eq!(aborted.await.unwrap(), Err(Some(Errno::EAGAIN)), "the cell served here again");
    let read_all = |host: usize| {
        node(host).spawn(async move {
            let guest = guest().await;
            let cell = guest.open_cell(child_id).await.unwrap();
            let mut read = Vec::new();
            for sequence in 1..=BLOCKS {
                let extent = cladefs::ExtentId { cell, sequence };
                read.push(guest.read(extent, 0, 4096).await.unwrap());
            }
            guest.close();
            (cell, read)
        })
    };
    let written: Vec<Vec<u8>> = (1..=BLOCKS).map(|sequence| block_of(1, sequence)).collect();
    assert_eq!(read_all(0).await.unwrap(), (child, written.clone()));
    let target_tenant0 = roots[1].join("cells").join(base32_id::Padded(0).to_string());
    let child_name = base32_id::Padded(child).to_string();
    let left = node(1)
        .spawn(async move {
            host_fs::may_block(|| {
                let Ok(found) = host_fs::read_dir(&target_tenant0) else { return Vec::new() };
                let names =
                    found.map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned());
                names.filter(|name| name.contains(&child_name)).collect::<Vec<_>>()
            })
        })
        .await
        .unwrap();
    assert_eq!(left, Vec::<String>::new(), "the cell, or its staging, left on the target");

    manager.spawn(migrate()).await.unwrap().unwrap();
    // Asked again if the target's answer is lost (`buggify!`): it answers as it did.
    manager.spawn(async move { answering(1, hand_over).await }).await.unwrap().unwrap();
    assert_eq!(read_all(1).await.unwrap(), (child, written));
}

/// A missing origin must stop the pass before it deletes even one candidate.
/// None of these keepers has a child head that could prove its liveness.
#[madsim::test]
async fn lost_history_with_standing_references() {
    use bucket_cell::Bucket as _;
    use bucket_cell::{bucket, collector, layout, lifecycle};

    let (_, _, objects) = world_of_objects();
    let own = ObjectBucket::new(objects, "");
    let parent = cladefs::CellId { tenant: 0, id: 1 };
    lifecycle::delete(&own, parent, 1, 1).await.unwrap();
    let segment = layout::segment(parent, 0, 1);
    bucket::create(&own, &segment, vec![1]).await.unwrap();
    for key in [
        layout::reader_pin(parent, 1, 11),
        layout::hold(parent, 1, 2, 13),
        format!("{}future", layout::origin(parent, 1)),
    ] {
        bucket::create(&own, &key, vec![]).await.unwrap();
        let result = collector::collect_cell(&own, parent, 2).await;
        assert!(matches!(result, Err(bucket_cell::Error::Lost(_))), "{key}: {result:?}");
        assert!(bucket::head(&own, &segment).await.unwrap().is_some());
        own.delete(&key).await.unwrap();
    }
    collector::collect_cell(&own, parent, 3).await.unwrap();
    assert!(bucket::head(&own, &segment).await.unwrap().is_none());
}

/// When an ancestor's origin history is missing, `needing()` must still fail safe if a
/// referencing child is a deleted intermediate clone holding standing references of its own
/// (e.g. grandchildren, ephemeral forks, or pins). Once the deleted intermediate has no standing
/// references left and its own pass has retired its reference, collection may proceed.
#[madsim::test]
async fn lost_history_with_deleted_intermediate() {
    use bucket_cell::Bucket as _;
    use bucket_cell::bucket::PutMode;
    use bucket_cell::record::Made;
    use bucket_cell::{bucket, collector, identity, layout, lifecycle};

    let (_, _, objects) = world_of_objects();
    let own = ObjectBucket::new(objects, "");
    let id = identity::format(&own, &identity::Details::default()).await.unwrap();
    let parent = cladefs::CellId { tenant: 0, id: (u64::from(id.number) << 48) | 1 };
    let intermediate = cladefs::CellId { tenant: 0, id: (u64::from(id.number) << 48) | 2 };
    let grandchild = cladefs::CellId { tenant: 0, id: (u64::from(id.number) << 48) | 3 };

    lifecycle::delete(&own, parent, 1, 1).await.unwrap();
    let segment = layout::segment(parent, 0, 1);
    let checkpoint = layout::checkpoint(parent, 1, 1);
    bucket::create(&own, &segment, vec![1]).await.unwrap();
    bucket::create(&own, &checkpoint, vec![2]).await.unwrap();

    // Deleted intermediate clone whose own prefix still holds standing references.
    let origin = layout::Origin { parent, at: 1, epoch: 1 };
    let mut inter_record = layout::Record::of(&layout::Head::of(Made::Clone(origin), 1));
    inter_record.epoch = layout::Head::FINAL;
    inter_record.token = u64::MAX;
    let inter_bytes = inter_record.encode().unwrap();
    own.put(&layout::head(intermediate), inter_bytes.into(), PutMode::Create).await.unwrap();

    let parent_ref = layout::reference(parent, 1, intermediate);
    bucket::create(&own, &parent_ref, vec![]).await.unwrap();

    for child_ref in [
        layout::reference(intermediate, 2, grandchild),
        layout::reader_pin(intermediate, 2, 11),
        format!("{}future", layout::origin(intermediate, 2)),
    ] {
        bucket::create(&own, &child_ref, vec![]).await.unwrap();
        let result = collector::collect_cell(&own, parent, 2).await;
        assert!(matches!(result, Err(bucket_cell::Error::Lost(_))), "{child_ref}: {result:?}");
        assert!(bucket::head(&own, &segment).await.unwrap().is_some());
        assert!(bucket::head(&own, &checkpoint).await.unwrap().is_some());
        own.delete(&child_ref).await.unwrap();
    }

    // With no standing references left under the deleted intermediate, the origin is dead, and
    // nothing is lost: the parent's pass reports no loss (board 19163). Nor
    // does it retire the reference itself: a child whose head still names the origin has its
    // reference retired by its own pass alone (board 18894), so the parent's pass leaves its
    // cell whole, deleting nothing, until the intermediate's has run.
    let report = collector::collect_cell(&own, parent, 4).await.unwrap();
    assert_eq!((report.skipped, report.deleted, report.retired), (1, 0, 0), "{report:?}");
    assert!(bucket::head(&own, &parent_ref).await.unwrap().is_some());
    assert!(bucket::head(&own, &segment).await.unwrap().is_some());
    assert!(bucket::head(&own, &checkpoint).await.unwrap().is_some());
    collector::collect_cell(&own, intermediate, 5).await.unwrap();
    assert!(bucket::head(&own, &parent_ref).await.unwrap().is_none());
    // Then collection reclaims the unreferenced data.
    collector::collect_cell(&own, parent, 6).await.unwrap();
    assert!(bucket::head(&own, &segment).await.unwrap().is_none());
    assert!(bucket::head(&own, &checkpoint).await.unwrap().is_none());
}

/// Board 17174: torn mid-syscall local disk crashes injected directly inside `host_fs::aio`
/// (`write -> fdatasync -> rename -> sync_dir`) across WAL volume writes, segment flushes,
/// uploads, cell metadata updates, and part-cache operations recover cleanly without data loss
/// both locally on the crashed host and on cross-host bucket takeover.
#[madsim::test]
async fn mid_syscall_aio_crash_cut_recovers_cleanly() {
    struct ResetCrashCut;
    impl Drop for ResetCrashCut {
        fn drop(&mut self) {
            host_fs::faults::set_crash_cut(host_fs::faults::CrashCut::NONE);
        }
    }
    let _reset = ResetCrashCut;

    let (bucket, faults) = world();
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let _ended = Ended(nodes.iter().map(|node| node.id()).collect());
    let handle = madsim::runtime::Handle::current();
    let manager = manager();
    let node = |host: usize| handle.get_node(nodes[host].id()).unwrap();

    // Create the cell on host 1 and commit a baseline block before arming mid-syscall crashes.
    let baseline = block_of(0, 1);
    let cell = node(0)
        .spawn({
            let baseline = baseline.clone();
            async move {
                let guest = guest().await;
                let cell = guest.open_new(0, 64 << 20).await.unwrap();
                let ext = cladefs::ExtentId { cell, sequence: 1 };
                guest.write(ext, 0, &baseline).await.unwrap();
                guest.commit(cladefs::Commit::Uploaded).await.unwrap();
                guest.close();
                cell
            }
        })
        .await
        .unwrap();

    let acked: Arc<std::sync::Mutex<Blocks>> = Arc::new(std::sync::Mutex::new(Blocks::new()));
    acked.lock().unwrap().insert(1, baseline);

    // Arm deterministic mid-syscall crash cuts on host 1 only.
    host_fs::faults::set_crash_cut(host_fs::faults::CrashCut {
        nodes: vec![nodes[0].id()],
        crash_odds: 0.2,
        yield_odds: 0.25,
        max_crashes: 4,
        cooldown: Duration::from_millis(200),
    });

    // Write and commit across multiple rounds on host 1, exercising both `Commit::Local` (local
    // WAL volume durability) and `Commit::Uploaded` (segment upload + cell metadata), recovering
    // host 1 after every torn mid-syscall kill.
    for round in 1..=8u64 {
        if handle.is_exit(nodes[0].id()) {
            node_local::restart(nodes[0].id()).await;
        }
        // Wait until host 1's daemon control API is up after any crash-cut reboot.
        let _ = manager.spawn(async move { connect(1).await }).await.unwrap();
        let acked_round = Arc::clone(&acked);
        let res = node(0)
            .spawn(async move {
                let guest = guest().await;
                let opened = match guest.open_cell(cladefs::CellId { tenant: 0, id: cell }).await {
                    Ok(opened) => opened,
                    Err(_) => return,
                };
                assert_eq!(opened, cell);
                for step in 1..=6u64 {
                    let seq = (round - 1) * 6 + step + 1;
                    let block = block_of(round, seq);
                    let ext = cladefs::ExtentId { cell, sequence: seq };
                    if guest.write(ext, 0, &block).await.is_err() {
                        break;
                    }
                    // Alternate `Commit::Ordered` followed by `Commit::Uploaded` so mid-syscall
                    // crash cuts land across both in-flight local writes and durable uploads.
                    if step % 2 == 1 {
                        if guest.commit(cladefs::Commit::Ordered).await.is_err() {
                            break;
                        }
                    } else if guest.commit(cladefs::Commit::Uploaded).await.is_ok() {
                        let prev_seq = seq - 1;
                        let mut guard = acked_round.lock().unwrap();
                        guard.insert(prev_seq, block_of(round, prev_seq));
                        guard.insert(seq, block);
                    } else {
                        break;
                    }
                }
                guest.close();
            })
            .await;
        if let Err(killed) = res {
            log::info!("mid-syscall crash cut killed host 1 in round {round}: {killed}");
        }
        madsim::time::sleep(Duration::from_millis(250)).await;
    }

    let hits = host_fs::faults::crash_cut_hits();
    assert!(hits > 0, "expected at least one mid-syscall host_fs::aio crash cut to fire");

    // Disarm faults, ensure host 1 is booted, and verify every locally or bucket-acknowledged
    // block reads back intact on host 1 first.
    host_fs::faults::set_crash_cut(host_fs::faults::CrashCut::NONE);
    faults.set(bucket_cell::faults::Odds::NONE);
    if handle.is_exit(nodes[0].id()) {
        node_local::restart(nodes[0].id()).await;
    }
    let _ = manager.spawn(async move { connect(1).await }).await.unwrap();

    let expected = acked.lock().unwrap().clone();
    assert!(expected.len() >= 2, "expected committed blocks beyond baseline: {}", expected.len());
    let local_lost = again_on(|| node(0), || lost_in(cell, cell, expected.clone(), Blocks::new()))
        .await
        .unwrap();
    assert!(
        local_lost.is_empty(),
        "host 1 lost acknowledged blocks after {hits} mid-syscall crashes: {local_lost:?}"
    );

    // Sync host 1 to the bucket, then take over on host 2 from the bucket alone and verify every
    // acknowledged block matches byte-for-byte.
    manager
        .spawn(async move {
            calling(1, || async move {
                connect(1).await.sync_cell(SyncCellRequest { tenant: 0, cell }).await
            })
            .await
            .unwrap();
            try_take(2, cell, token_of(1)).await.unwrap();
        })
        .await
        .unwrap();
    let remote_lost = again_on(|| node(1), || lost_in(cell, cell, expected.clone(), Blocks::new()))
        .await
        .unwrap();
    assert!(
        remote_lost.is_empty(),
        "host 2 lost acknowledged blocks after takeover following {hits} mid-syscall crashes: \
         {remote_lost:?}"
    );

    let violations = bucket_cell::buggify::violations();
    bucket_cell::buggify::disable();
    assert!(
        violations.is_empty(),
        "mid-syscall crash cut recorded protocol violations: {violations:?}"
    );
}

/// Regression guard for `tools/bazel/patches/tokio-madsim-determinism.patch` (board 19180,
/// board 19220): `tokio::sync::watch` uses an 8-shard `BigNotify` that upstream indexes via
/// `tokio::runtime::context::thread_rng_n(8)` (Tokio's OS-seeded thread-local `FastRand`).
/// Runs the same seed twice in-process and compares the exact wakeup and completion trace so
/// plain `bazel test --config=madsim //crates/cladefs:madsim_test` fails loudly without needing
/// `MADSIM_TEST_CHECK_DETERMINISM=1` if a `tokio` upgrade ever drops the `#[cfg(madsim)]` patch.
#[test]
fn tokio_watch_multi_waiter_wakeup_is_deterministic() {
    use madsim::rand::Rng as _;
    let run_once = |seed: u64| -> Vec<(u64, u64)> {
        let rt = madsim::runtime::Runtime::with_seed_and_config(seed, Default::default());
        rt.block_on(async {
            let (tx, _rx) = tokio::sync::watch::channel(false);
            let trace = Arc::new(std::sync::Mutex::new(Vec::with_capacity(16)));
            let mut handles = Vec::with_capacity(16);
            for id in 0..16u64 {
                let mut rx = tx.subscribe();
                let trace = Arc::clone(&trace);
                handles.push(madsim::task::spawn(async move {
                    rx.wait_for(|v| *v).await.unwrap();
                    let draw = madsim::rand::thread_rng().gen_range(1..=100);
                    trace.lock().unwrap().push((id, draw));
                    madsim::time::sleep(Duration::from_micros(draw + id)).await;
                }));
            }
            // Let all 16 waiters register on `BigNotify` before broadcasting.
            madsim::time::sleep(Duration::from_millis(1)).await;
            tx.send_replace(true);
            for handle in handles {
                handle.await.unwrap();
            }
            let trace = trace.lock().unwrap().clone();
            assert_eq!(trace.len(), 16);
            trace
        })
    };
    for seed in 1..=5u64 {
        let first = run_once(seed);
        let second = run_once(seed);
        assert_eq!(
            first, second,
            "tokio::sync::watch wakeup trace diverged on seed {seed} across in-process replays"
        );
    }
}
