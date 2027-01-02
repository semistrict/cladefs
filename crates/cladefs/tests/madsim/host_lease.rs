// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! MadSim integration tests for storage 15 host leases (`hosts/<id>/{ping,pong}`), `open_host`
//! visibility on open/clean-close/crash, online `bucket_cell::upgrade::convert`, GC stale-lease
//! reaping, and in-flight crash recovery across a storage 14 -> 15 ratchet.

use super::wal::opened;
use super::*;
use bucket_cell::Bucket;
use bucket_cell::faults::{Odds, Seeded, SeededBackend};
use bucket_cell::identity::{self, Details};
use bucket_cell::layout::{self, CellId, Record};
use bucket_cell::metadata::Metadata;
use bucket_cell::object_bucket::ObjectBucket;
use cladefs::cladefsd::control::proto::{
    CellKind, CreateCellRequest, ForkCellRequest, FsyncLevel, MakeVersionRequest, SyncCellRequest,
};
use cladefs_core::config::RatchetPolicy;
use formats::gates::{CURRENT_STORAGE, OLDEST_WRITABLE_STORAGE};
use madsim::runtime::NodeHandle;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

const URL: &str = "memory:///lease-home";

struct LeaseWorld {
    objects: Arc<object_store::memory::InMemory>,
    seen: Arc<ObjectBucket>,
    kms: Arc<bucket_cell::keys::CachingKms>,
    nodes: Vec<NodeHandle>,
    _kms_dir: super::gates::KmsDirs,
}

impl LeaseWorld {
    async fn boot(initial_storage: u32, odds: Odds, count: u8) -> Self {
        let _ = cladefs::cladefsd::logging::to_stderr();
        bucket_cell::buggify::enable(madsim::runtime::Handle::current().seed());
        let kms_dir = super::gates::KmsDirs::create();
        let dir1 = kms_dir.path().join("kms");
        extent_keys::kms::LocalKms::open(&dir1).unwrap().create(0).unwrap();
        let kms_url = format!("local://{}", dir1.display());
        let kms = bucket_cell::keys::CachingKms::new(Arc::new(
            extent_keys::kms::LocalKms::open(&dir1).unwrap(),
        ));

        let objects = Arc::new(object_store::memory::InMemory::new());
        let seen = Arc::new(
            ObjectBucket::new(objects.clone(), "lease-home")
                .with_ratchet(Arc::new(formats::Ratchet::at(initial_storage))),
        );
        let faults = Arc::new(Seeded::new(objects.clone(), madsim::rand::random(), Odds::NONE));
        madsim::task::spawn(faults.clone().schedule(SCHEDULED_EVERY));
        bucket_cell::clouds::serve(URL, Arc::new(SeededBackend(faults.clone())));

        let details = Details {
            provider: Some("memory".to_owned()),
            region: Some("region-1".to_owned()),
            url: Some(URL.to_owned()),
            kms: Some(kms_url.clone()),
            ..Details::default()
        };
        let opened_bucket = ObjectBucket::from_url(URL).unwrap();
        identity::format(&opened_bucket, &details).await.unwrap();
        if initial_storage != CURRENT_STORAGE {
            bucket_cell::Bucket::delete(&opened_bucket, layout::METADATA).await.unwrap();
            let meta = Metadata::at(initial_storage).encode().unwrap();
            assert!(matches!(
                bucket_cell::bucket::create(&opened_bucket, layout::METADATA, meta).await.unwrap(),
                bucket_cell::bucket::Created::Created(_)
            ));
        }

        faults.set(odds);
        let peers: Vec<String> = (1..=count).map(|h| peer(h).to_string()).collect();
        let nodes = (1..=count)
            .map(|host| {
                let root = Path::new(ROOTS).join(format!("lease-host{host}"));
                let home = Home::At {
                    url: URL.to_owned(),
                    kms_url: Some(kms_url.clone()),
                    allow_local: true,
                    peer_address: Some(peer(host).to_string()),
                    peers: peers.clone(),
                    part_cache: true,
                };
                let kept = Kept::NONE.with_ratchet(RatchetPolicy::Manual);
                node_local::build_node(
                    |b| b.name(format!("host{host}")).ip(control(host).ip()),
                    move || {
                        let (root, home) = (root.clone(), home.clone());
                        async move { boot(host, &root, home, kept).await }
                    },
                )
            })
            .collect();
        let world = Self { objects, seen, kms, nodes, _kms_dir: kms_dir };
        world.wait_storage(initial_storage).await;
        world
    }

    fn node(&self, host: u8) -> NodeHandle {
        let id = self.nodes[usize::from(host) - 1].id();
        madsim::runtime::Handle::current().get_node(id).unwrap()
    }

    async fn wait_storage(&self, storage: u32) {
        madsim::time::timeout(Duration::from_secs(120), async {
            for host in 1..=(self.nodes.len() as u8) {
                loop {
                    let writes = daemon_on(self.node(host).id())
                        .filter(|d| d.serving())
                        .map(|d| d.host().bucket_host().ratchet().storage());
                    if writes == Some(storage) {
                        break;
                    }
                    madsim::time::sleep(Duration::from_millis(100)).await;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("hosts never observed storage {storage}"));
    }

    async fn decode_head(&self, cell: CellId) -> Option<Record> {
        bucket_cell::bucket::get(&*self.seen, &layout::head(cell))
            .await
            .unwrap()
            .map(|obj| Record::decode(cell, &obj.bytes).unwrap())
    }
}

/// Online storage 14 -> 15 sweep with a real daemon holding a forked cell open:
/// - `closed_cell` and `parent_cell` start in layout 46 (storage 14),
/// - after ratcheting to 15, `open_child` opens with `open_host = Some(daemon_boot_id)`,
/// - online `upgrade::convert` pings the live daemon, skips `open_child` and `parent_cell`,
///   converts `closed_cell`, and leaves `open_child` unfenced so its commits succeed,
/// - clean close clears `open_host = None` on `open_child`, and the follow-up sweep completes.
#[madsim::test]
async fn online_sweep_skips_live_open_cell_and_ancestor_then_completes_on_clean_close() {
    let world = LeaseWorld::boot(OLDEST_WRITABLE_STORAGE, Odds::NONE, 1).await;
    let host = world.node(1);
    let mgr = manager();

    // 1. Create `closed_cell` and `parent_cell` at storage 14 (layout 46).
    let (closed, parent) = mgr
        .spawn(async move {
            let mut ctl = connect(1).await;
            let make_req = || CreateCellRequest {
                capacity: 4 << 20,
                kind: CellKind::Disk as i32,
                fsync: FsyncLevel::Ordered as i32,
                ..Default::default()
            };
            let closed_resp = ctl.create_cell(make_req()).await.unwrap().into_inner();
            let closed = CellId { tenant: closed_resp.tenant, id: closed_resp.cell };
            let parent_resp = ctl.create_cell(make_req()).await.unwrap().into_inner();
            let parent = CellId { tenant: parent_resp.tenant, id: parent_resp.cell };
            (closed, parent)
        })
        .await
        .unwrap();

    // Write & sync both cells so their heads & segments exist in layout 46.
    host.spawn(async move {
        for (cell, tag) in [(closed, 11u64), (parent, 22u64)] {
            let g = guest().await;
            opened(|| g.open_cell(cell)).await;
            let seq = g.next_sequence().await.unwrap();
            g.write(cladefs::ExtentId { cell: cell.id, sequence: seq }, 0, &block_of(tag, seq))
                .await
                .unwrap();
            g.commit(cladefs::Commit::Ordered).await.unwrap();
            g.close();
        }
    })
    .await
    .unwrap();
    let ver = mgr
        .spawn(async move {
            let mut ctl = connect(1).await;
            ctl.sync_cell(SyncCellRequest { tenant: closed.tenant, cell: closed.id })
                .await
                .unwrap();
            ctl.sync_cell(SyncCellRequest { tenant: parent.tenant, cell: parent.id })
                .await
                .unwrap();
            let ver = ctl
                .make_version(MakeVersionRequest {
                    tenant: parent.tenant,
                    cell: parent.id,
                    keep_last: 0,
                })
                .await
                .unwrap()
                .into_inner()
                .version;
            ctl.sync_cell(SyncCellRequest { tenant: parent.tenant, cell: parent.id })
                .await
                .unwrap();
            ver
        })
        .await
        .unwrap();

    // Closed by its daemon, not merely uploaded: a cell in memory writes its head as it goes, in the
    // format of that moment.
    madsim::time::timeout(Duration::from_secs(30), async {
        let in_memory = || daemon_on(host.id()).unwrap().held().cells;
        while in_memory().keys().any(|cell| [closed, parent].contains(cell)) {
            madsim::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("cells uploaded, which nobody has, never closed");
    assert_eq!(world.decode_head(closed).await.unwrap().format, 46);
    assert_eq!(world.decode_head(parent).await.unwrap().format, 46);

    // 2. Ratchet bucket to storage 15 and wait for the online daemon to observe it.
    bucket_cell::gates::ratchet(&*world.seen, CURRENT_STORAGE).await.unwrap();
    world.seen.ratchet().raise(CURRENT_STORAGE).unwrap();
    world.wait_storage(CURRENT_STORAGE).await;

    // 3. Fork `open_child` from `parent` and keep a guest open on it.
    let open_child = mgr
        .spawn(async move {
            let mut ctl = connect(1).await;
            let child_resp = ctl
                .fork_cell(ForkCellRequest {
                    tenant: parent.tenant,
                    cell: parent.id,
                    version: ver,
                    ..Default::default()
                })
                .await
                .unwrap()
                .into_inner();
            CellId { tenant: child_resp.tenant, id: child_resp.cell }
        })
        .await
        .unwrap();
    let (ready_tx, ready_rx) = futures::channel::oneshot::channel();
    let (close_tx, close_rx) = futures::channel::oneshot::channel::<()>();
    let guest_task = host.spawn(async move {
        let g = guest().await;
        opened(|| g.open_cell(open_child)).await;
        let seq1 = g.next_sequence().await.unwrap();
        g.write(cladefs::ExtentId { cell: open_child.id, sequence: seq1 }, 0, &block_of(33, seq1))
            .await
            .unwrap();
        g.commit(cladefs::Commit::Ordered).await.unwrap();
        ready_tx.send(seq1).unwrap();
        close_rx.await.unwrap();
        let seq2 = g.next_sequence().await.unwrap();
        g.write(cladefs::ExtentId { cell: open_child.id, sequence: seq2 }, 0, &block_of(44, seq2))
            .await
            .unwrap();
        g.commit(cladefs::Commit::Ordered).await.unwrap();
        g.close();
        seq2
    });
    let seq1 = ready_rx.await.unwrap();

    // Wait until `open_child`'s head has layout 47 and `open_host.is_some()`.
    madsim::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(rec) = world.decode_head(open_child).await
                && rec.format == 47
                && rec.open_host.is_some()
            {
                break;
            }
            madsim::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("open_child head never set open_host");

    // 4. Run online sweep while `open_child` is live: must skip `open_child` & `parent`, convert `closed`.
    let kms = world.kms.clone();
    let opts = bucket_cell::upgrade::Options {
        lease_wait: Duration::from_secs(20),
        ratchet_settle: Duration::ZERO,
        ..Default::default()
    };
    let report1 =
        bucket_cell::upgrade::convert(&*world.seen, async |_| Ok(kms.clone()), opts).await.unwrap();
    assert!(!report1.done, "{report1:?}");
    let skipped: BTreeSet<&str> = report1.skipped.iter().map(|l| l.key.as_str()).collect();
    assert!(skipped.contains(layout::head(open_child).as_str()), "{report1:?}");
    assert!(skipped.contains(layout::head(parent).as_str()), "{report1:?}");
    assert_eq!(world.decode_head(closed).await.unwrap().format, 47);
    assert_eq!(world.decode_head(parent).await.unwrap().format, 46);

    // 5. Commit again on `open_child` and close cleanly; verify `open_host` clears to `None`.
    close_tx.send(()).unwrap();
    let seq2 = guest_task.await.unwrap();
    mgr.spawn(async move {
        let mut ctl = connect(1).await;
        ctl.sync_cell(SyncCellRequest { tenant: open_child.tenant, cell: open_child.id })
            .await
            .unwrap();
    })
    .await
    .unwrap();
    madsim::time::timeout(Duration::from_secs(30), async {
        loop {
            if world.decode_head(open_child).await.is_some_and(|r| r.open_host.is_none()) {
                break;
            }
            madsim::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("clean close never cleared open_host");

    // 6. Second sweep completes with `done: true` and shrinks `storage_versions` to `{15}`.
    let kms2 = world.kms.clone();
    let report2 = bucket_cell::upgrade::convert(&*world.seen, async |_| Ok(kms2.clone()), opts)
        .await
        .unwrap();
    assert!(report2.done, "{report2:?}");
    assert!(report2.skipped.is_empty(), "{report2:?}");
    let meta = bucket_cell::gates::metadata(&*world.seen).await.unwrap().unwrap();
    assert_eq!(meta.storage_versions, BTreeSet::from([CURRENT_STORAGE]));

    // 7. Reopen `open_child` and verify both commits are intact.
    host.spawn(async move {
        let g = guest().await;
        opened(|| g.open_cell(open_child)).await;
        let b1 = g
            .read(cladefs::ExtentId { cell: open_child.id, sequence: seq1 }, 0, 4096)
            .await
            .unwrap();
        let b2 = g
            .read(cladefs::ExtentId { cell: open_child.id, sequence: seq2 }, 0, 4096)
            .await
            .unwrap();
        assert_eq!(b1, block_of(33, seq1));
        assert_eq!(b2, block_of(44, seq2));
        g.close();
    })
    .await
    .unwrap();
}

/// Crashed host leaves `open_host = Some(dead_host)` in `<C>head`: online `upgrade::convert`
/// challenges `dead_host`, times out, bumps epoch + freezes the crashed epoch + clears `open_host`,
/// and completes; GC `Sweep` reaps stale `hosts/<id>/{ping,pong}` objects once past 24h.
#[madsim::test]
async fn online_sweep_reclaims_crashed_host_and_gc_reaps_stale_leases() {
    let world = LeaseWorld::boot(OLDEST_WRITABLE_STORAGE, Odds::NONE, 1).await;
    let host = world.node(1);
    let mgr = manager();

    // Ratchet to 15 while `storage_versions = {14, 15}` so online sweep runs.
    bucket_cell::gates::ratchet(&*world.seen, CURRENT_STORAGE).await.unwrap();
    world.seen.ratchet().raise(CURRENT_STORAGE).unwrap();
    world.wait_storage(CURRENT_STORAGE).await;

    let cell = mgr
        .spawn(async move {
            let mut ctl = connect(1).await;
            let created = ctl
                .create_cell(CreateCellRequest {
                    capacity: 4 << 20,
                    kind: CellKind::Disk as i32,
                    fsync: FsyncLevel::Ordered as i32,
                    ..Default::default()
                })
                .await
                .unwrap()
                .into_inner();
            CellId { tenant: created.tenant, id: created.cell }
        })
        .await
        .unwrap();

    // Keep cell open on host 1, commit once, wait for `open_host` in bucket, then kill host 1!
    let (ready_tx, ready_rx) = futures::channel::oneshot::channel();
    let _leaked = host.spawn(async move {
        let g = guest().await;
        opened(|| g.open_cell(cell)).await;
        let seq = g.next_sequence().await.unwrap();
        g.write(cladefs::ExtentId { cell: cell.id, sequence: seq }, 0, &block_of(77, seq))
            .await
            .unwrap();
        g.commit(cladefs::Commit::Ordered).await.unwrap();
        ready_tx.send(()).unwrap();
        futures::future::pending::<()>().await;
    });
    ready_rx.await.unwrap();
    let (dead_host, epoch_before) = madsim::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(rec) = world.decode_head(cell).await
                && let Some(h) = rec.open_host
            {
                break (h, rec.epoch);
            }
            madsim::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("open_host never persisted");

    // Crash host 1 abruptly (without clean close).
    madsim::runtime::Handle::current().kill(host.id());

    // Online sweep pings `dead_host`, times out, bumps epoch + freezes + clears `open_host`.
    let kms = world.kms.clone();
    let opts = bucket_cell::upgrade::Options {
        lease_wait: Duration::from_secs(10),
        ratchet_settle: Duration::ZERO,
        ..Default::default()
    };
    let report =
        bucket_cell::upgrade::convert(&*world.seen, async |_| Ok(kms.clone()), opts).await.unwrap();
    assert!(report.done, "{report:?}");
    let rec_after = world.decode_head(cell).await.unwrap();
    assert_eq!(rec_after.open_host, None);
    assert!(rec_after.epoch > epoch_before, "crashed epoch must be bumped and frozen");
    assert!(
        bucket_cell::bucket::get(&*world.seen, &layout::state(cell, rec_after.epoch, 0))
            .await
            .unwrap()
            .is_some(),
        "freeze must publish EpochState(new_epoch, 0)"
    );

    // Ping object exists now and is NOT reaped before STALE_OBJECT_AGE_MS, then IS reaped after.
    let ping_key = layout::host_lease_ping(dead_host);
    assert!(bucket_cell::bucket::get(&*world.seen, &ping_key).await.unwrap().is_some());
    assert_eq!(
        bucket_cell::host_lease::reap_stale(&*world.seen, &BTreeSet::new()).await.unwrap(),
        0
    );
    madsim::time::sleep(Duration::from_millis(
        bucket_cell::host_lease::STALE_OBJECT_AGE_MS + 10_000,
    ))
    .await;
    let reaped = bucket_cell::host_lease::reap_stale(&*world.seen, &BTreeSet::new()).await.unwrap();
    assert!(reaped >= 1, "expected stale ping object to be reaped");
    assert!(bucket_cell::bucket::get(&*world.seen, &ping_key).await.unwrap().is_none());
}

/// In-flight crash recovery across storage 14 -> 15 ratchet:
/// host 1 opens and commits a cell at storage 14 (layout 46), bucket ratchets to 15, host 1
/// crashes, host 2 opens and recovers all uploaded commits onto layout 47 (`open_host = Some`),
/// then closes cleanly (`open_host = None`).
#[madsim::test]
async fn crash_recovery_across_storage_14_to_15_ratchet() {
    let world = LeaseWorld::boot(OLDEST_WRITABLE_STORAGE, Odds::NONE, 2).await;
    let host1 = world.node(1);
    let host2 = world.node(2);
    let mgr = manager();

    let cell = mgr
        .spawn(async move {
            let mut ctl1 = connect(1).await;
            let created = ctl1
                .create_cell(CreateCellRequest {
                    capacity: 4 << 20,
                    kind: CellKind::Disk as i32,
                    fsync: FsyncLevel::Ordered as i32,
                    ..Default::default()
                })
                .await
                .unwrap()
                .into_inner();
            CellId { tenant: created.tenant, id: created.cell }
        })
        .await
        .unwrap();

    // Host 1 opens at storage 14, commits, syncs to bucket (layout 46), and stays open.
    let (ready_tx, ready_rx) = futures::channel::oneshot::channel();
    let _leaked = host1.spawn(async move {
        let g = guest().await;
        opened(|| g.open_cell(cell)).await;
        let seq = g.next_sequence().await.unwrap();
        g.write(cladefs::ExtentId { cell: cell.id, sequence: seq }, 0, &block_of(55, seq))
            .await
            .unwrap();
        g.commit(cladefs::Commit::Ordered).await.unwrap();
        ready_tx.send(seq).unwrap();
        futures::future::pending::<()>().await;
    });
    let seq1 = ready_rx.await.unwrap();
    mgr.spawn(async move {
        let mut ctl1 = connect(1).await;
        ctl1.sync_cell(SyncCellRequest { tenant: cell.tenant, cell: cell.id }).await.unwrap();
    })
    .await
    .unwrap();
    assert_eq!(world.decode_head(cell).await.unwrap().format, 46);

    // Ratchet to storage 15, wait for host 2 to observe it, then crash host 1.
    bucket_cell::gates::ratchet(&*world.seen, CURRENT_STORAGE).await.unwrap();
    world.seen.ratchet().raise(CURRENT_STORAGE).unwrap();
    madsim::time::timeout(Duration::from_secs(60), async {
        loop {
            if daemon_on(host2.id())
                .is_some_and(|d| d.host().bucket_host().ratchet().storage() == CURRENT_STORAGE)
            {
                break;
            }
            madsim::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("host 2 never observed storage 15");
    madsim::runtime::Handle::current().kill(host1.id());

    // Host 2 takes & opens the cell: recovers seq1, writes layout-47 head with `open_host = Some`,
    // commits seq2, closes cleanly (`open_host = None`).
    mgr.spawn(async move {
        let mut ctl2 = connect(2).await;
        ctl2.create_cell(CreateCellRequest {
            tenant: cell.tenant,
            cell: cell.id,
            capacity: 4 << 20,
            token: Some(2),
            kind: CellKind::Disk as i32,
            ..Default::default()
        })
        .await
        .unwrap();
    })
    .await
    .unwrap();
    let seq2 = host2
        .spawn(async move {
            let g = guest().await;
            opened(|| g.open_cell(cell)).await;
            let got =
                g.read(cladefs::ExtentId { cell: cell.id, sequence: seq1 }, 0, 4096).await.unwrap();
            assert_eq!(got, block_of(55, seq1));
            let seq2 = g.next_sequence().await.unwrap();
            g.write(cladefs::ExtentId { cell: cell.id, sequence: seq2 }, 0, &block_of(66, seq2))
                .await
                .unwrap();
            g.commit(cladefs::Commit::Ordered).await.unwrap();
            g.close();
            seq2
        })
        .await
        .unwrap();
    mgr.spawn(async move {
        let mut ctl2 = connect(2).await;
        ctl2.sync_cell(SyncCellRequest { tenant: cell.tenant, cell: cell.id }).await.unwrap();
    })
    .await
    .unwrap();
    madsim::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(rec) = world.decode_head(cell).await
                && rec.format == 47
                && rec.open_host.is_none()
            {
                break;
            }
            madsim::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("host 2 never closed cell cleanly at layout 47");

    // Reopen on host 2 to verify both pre-ratchet and post-ratchet commits survive.
    host2
        .spawn(async move {
            let g = guest().await;
            opened(|| g.open_cell(cell)).await;
            assert_eq!(
                g.read(cladefs::ExtentId { cell: cell.id, sequence: seq1 }, 0, 4096).await.unwrap(),
                block_of(55, seq1)
            );
            assert_eq!(
                g.read(cladefs::ExtentId { cell: cell.id, sequence: seq2 }, 0, 4096).await.unwrap(),
                block_of(66, seq2)
            );
            g.close();
        })
        .await
        .unwrap();
}

/// What becomes of an online sweep between its write of a cell's head, which takes an epoch, and its
/// creation of that epoch's first state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sweep {
    GoesOn,
    /// Its process dies there.
    Killed,
}

/// A world of two hosts at storage 15, in whose bucket an online sweep ran once, over a cell of
/// layout 46 with a version, whole in the bucket and closed, whose directory host 1 has.
struct SweptWorld {
    world: LeaseWorld,
    mgr: NodeHandle,
    cell: CellId,
    version: u64,
    written: u64,
}

const SWEEPING: bucket_cell::upgrade::Options = bucket_cell::upgrade::Options {
    dry_run: false,
    at_once: 16,
    lease_wait: Duration::from_secs(20),
    lease_poll: Duration::from_millis(500),
    ratchet_settle: Duration::ZERO,
    emit_falsim_probes: false,
};

impl SweptWorld {
    async fn after(sweep: Sweep) -> Self {
        let world = LeaseWorld::boot(OLDEST_WRITABLE_STORAGE, Odds::NONE, 2).await;
        let mgr = manager();
        let created = mgr.spawn(async move {
            let request = CreateCellRequest {
                capacity: 4 << 20,
                kind: CellKind::Disk as i32,
                fsync: FsyncLevel::Ordered as i32,
                ..Default::default()
            };
            connect(1).await.create_cell(request).await.unwrap().into_inner()
        });
        let created = created.await.unwrap();
        let cell = CellId { tenant: created.tenant, id: created.cell };
        let writing = world.node(1).spawn(async move {
            let g = guest().await;
            opened(|| g.open_cell(cell)).await;
            let seq = g.next_sequence().await.unwrap();
            let extent = cladefs::ExtentId { cell: cell.id, sequence: seq };
            g.write(extent, 0, &block_of(11, seq)).await.unwrap();
            g.commit(cladefs::Commit::Ordered).await.unwrap();
            g.close();
            seq
        });
        let written = writing.await.unwrap();
        let versioning = mgr.spawn(async move {
            let mut ctl = connect(1).await;
            let sync = SyncCellRequest { tenant: cell.tenant, cell: cell.id };
            ctl.sync_cell(sync.clone()).await.unwrap();
            let request = MakeVersionRequest { tenant: cell.tenant, cell: cell.id, keep_last: 0 };
            let version = ctl.make_version(request).await.unwrap().into_inner().version;
            ctl.sync_cell(sync).await.unwrap();
            version
        });
        let version = versioning.await.unwrap();

        bucket_cell::gates::ratchet(&*world.seen, CURRENT_STORAGE).await.unwrap();
        world.seen.ratchet().raise(CURRENT_STORAGE).unwrap();
        world.wait_storage(CURRENT_STORAGE).await;
        let before = world.decode_head(cell).await.unwrap();
        assert_eq!((before.format, before.open_host), (46, None), "a closed cell of layout 46");
        let swept = Self { world, mgr, cell, version, written };
        assert!(!swept.head().await.mid_take(), "its last take is over");

        swept.first_sweep(sweep).await;
        let after = swept.world.decode_head(cell).await.unwrap();
        assert_eq!((after.format, after.epoch), (47, before.epoch + 1), "the sweep took the cell");
        let state = layout::state(cell, after.epoch, 0);
        let state = bucket_cell::bucket::get(&*swept.world.seen, &state).await.unwrap();
        assert_eq!(state.is_some(), sweep == Sweep::GoesOn, "its epoch's first state");
        assert_eq!(swept.head().await.mid_take(), sweep == Sweep::Killed);
        assert_eq!(after.open_host.is_some(), sweep == Sweep::Killed, "the sweep's name");
        swept
    }

    /// The first sweep, on a bucket of its own over the hosts' objects, as its process has: no
    /// request of theirs is held. Killed, it is dropped once the cell's head has its epoch, the
    /// state's creation held until then, and so never sent.
    async fn first_sweep(&self, sweep: Sweep) {
        let seed = madsim::rand::random();
        let held = Arc::new(Seeded::new(self.world.objects.clone(), seed, Odds::NONE));
        madsim::task::spawn(held.clone().schedule(SCHEDULED_EVERY));
        let own = ObjectBucket::new(Arc::new(SeededBackend(held.clone())), "lease-home")
            .with_ratchet(Arc::new(formats::Ratchet::at(CURRENT_STORAGE)));
        let kms = self.world.kms.clone();
        let sweeping = bucket_cell::upgrade::convert(&own, async |_| Ok(kms.clone()), SWEEPING);
        if sweep == Sweep::GoesOn {
            let report = sweeping.await.unwrap();
            assert!(report.done, "{report:?}");
            return;
        }
        let epoch = self.world.decode_head(self.cell).await.unwrap().epoch;
        held.gate().hold_writes(Some(|key| key.contains("/state/")));
        let taken = async {
            while self.world.decode_head(self.cell).await.unwrap().epoch == epoch {
                madsim::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::select! {
            biased;
            ended = sweeping => panic!("the sweep ended, its state held: {ended:?}"),
            () = taken => {}
        }
    }

    async fn head(&self) -> layout::Head {
        bucket_cell::head::get(&*self.world.seen, self.cell).await.unwrap().unwrap()
    }

    /// The sweep run again, as docs/operating.md says to, a minute apart, until it is done:
    /// the last one's report.
    async fn sweep_again(&self) -> bucket_cell::upgrade::Report {
        let mut runs = 0;
        loop {
            let kms = self.world.kms.clone();
            let sweep = bucket_cell::upgrade::convert(
                &*self.world.seen,
                async |_| Ok(kms.clone()),
                SWEEPING,
            );
            let report = sweep.await.unwrap();
            runs += 1;
            if report.done || runs == 10 {
                return report;
            }
            madsim::time::sleep(Duration::from_secs(60)).await;
        }
    }

    /// A fork of the cell's version by `host`'s daemon, asked for over five minutes.
    async fn fork_on(&self, host: u8) -> Result<(), String> {
        let (cell, version) = (self.cell, self.version);
        let forking = self.mgr.spawn(async move {
            let request = ForkCellRequest {
                tenant: cell.tenant,
                cell: cell.id,
                version,
                ..Default::default()
            };
            let asked = madsim::time::Instant::now();
            loop {
                match connect(host).await.fork_cell(request.clone()).await {
                    Ok(_) => return Ok(()),
                    Err(err) if asked.elapsed() > Duration::from_secs(300) => {
                        return Err(format!("{:?}: {}", err.code(), err.message()));
                    }
                    Err(_) => madsim::time::sleep(Duration::from_secs(5)).await,
                }
            }
        });
        forking.await.unwrap()
    }

    /// Opens the cell on `host`, which has it, finds there what was written before the sweep, and
    /// commits once more; returns once it is closed and the bucket has it all.
    async fn write_on(&self, host: u8) {
        let (cell, written) = (self.cell, self.written);
        let writing = self.world.node(host).spawn(async move {
            let g = guest().await;
            opened(|| g.open_cell(cell)).await;
            let extent = |sequence| cladefs::ExtentId { cell: cell.id, sequence };
            assert_eq!(g.read(extent(written), 0, 4096).await.unwrap(), block_of(11, written));
            let seq = g.next_sequence().await.unwrap();
            g.write(extent(seq), 0, &block_of(12, seq)).await.unwrap();
            g.commit(cladefs::Commit::Ordered).await.unwrap();
            g.close();
        });
        writing.await.unwrap();
        let syncing = self.mgr.spawn(async move {
            let sync = SyncCellRequest { tenant: cell.tenant, cell: cell.id };
            connect(host).await.sync_cell(sync).await.unwrap();
        });
        syncing.await.unwrap();
    }

    /// What ten passes of the collector over the cell did, a minute apart.
    async fn collected(&self) -> bucket_cell::collector::Report {
        let mut total = bucket_cell::collector::Report::default();
        for holder in 1..=10 {
            let pass =
                bucket_cell::collector::collect_cell(&*self.world.seen, self.cell, holder).await;
            total += pass.unwrap();
            madsim::time::sleep(Duration::from_secs(60)).await;
        }
        total
    }

    /// Every outcome at once, for what should heal the cell.
    async fn assert_whole(&self) {
        let head = self.head().await;
        assert!(!head.mid_take(), "the cell is mid-take still: {head:?}");
        let report = self.sweep_again().await;
        assert!(report.done, "the sweep is not done: {report:?}");
        assert_eq!(self.fork_on(1).await, Ok(()));
        assert_eq!(self.fork_on(2).await, Ok(()));
        assert_eq!(self.collected().await.taking, 0);
    }
}

/// The control of those below: a sweep that nothing stops leaves the cell whole.
#[madsim::test]
async fn a_storage_sweep_leaves_a_closed_cell_whole() {
    SweptWorld::after(Sweep::GoesOn).await.assert_whole().await;
}

/// The control of [`a_cell_a_killed_storage_sweep_took_is_collected`]: what a sweep supersedes of a
/// closed cell goes.
#[madsim::test]
async fn a_closed_cell_a_storage_sweep_took_is_collected() {
    let collected = SweptWorld::after(Sweep::GoesOn).await.collected().await;
    assert!(collected.taking == 0 && collected.deleted > 0, "{collected:?}");
}

/// A sweep killed after it took a closed cell, before its epoch's first state, is finished by the
/// next ones: no host will, the cell being closed.
#[madsim::test]
async fn a_storage_sweep_finishes_what_a_killed_one_began() {
    let swept = SweptWorld::after(Sweep::Killed).await;
    let report = swept.sweep_again().await;
    assert!(
        report.done,
        "ten sweeps after the one killed midway, the cell it took is skipped still: {report:?}"
    );
}

/// The versions of a closed cell that a killed sweep took can be forked once the next sweep finished
/// it, and its state read. Not before: its take is as any taker's that died.
#[madsim::test]
async fn a_cell_a_killed_storage_sweep_took_is_forked() {
    let swept = SweptWorld::after(Sweep::Killed).await;
    swept.sweep_again().await;
    let read = bucket_cell::states::trusted_waiting(&*swept.world.seen, swept.cell).await;
    let read = read.map(|head| head.is_some()).map_err(|err| format!("{err:?}"));
    let forked = [swept.fork_on(1).await, swept.fork_on(2).await];
    assert_eq!(
        (read, forked),
        (Ok(true), [Ok(()), Ok(())]),
        "the trusted state of the cell a killed sweep took, and forks of its version on hosts 1, 2"
    );
}

/// A closed cell that a killed sweep took is collected once the next sweep finished it.
#[madsim::test]
async fn a_cell_a_killed_storage_sweep_took_is_collected() {
    let swept = SweptWorld::after(Sweep::Killed).await;
    swept.sweep_again().await;
    let collected = swept.collected().await;
    assert!(
        collected.taking == 0 && collected.deleted > 0,
        "ten passes of the collector left the cell a killed sweep took as one mid-take: \
         {collected:?}"
    );
}

/// What a killed sweep left of a closed cell, its next writable opening puts right, on the host
/// that has its directory.
#[madsim::test]
async fn opening_a_cell_a_killed_storage_sweep_took_heals_it() {
    let swept = SweptWorld::after(Sweep::Killed).await;
    swept.write_on(1).await;
    swept.assert_whole().await;
}

/// As [`opening_a_cell_a_killed_storage_sweep_took_heals_it`], on a host that takes the cell from
/// the bucket.
#[madsim::test]
async fn taking_a_cell_a_killed_storage_sweep_took_heals_it() {
    let swept = SweptWorld::after(Sweep::Killed).await;
    let cell = swept.cell;
    let taking = swept.mgr.spawn(async move {
        let request = CreateCellRequest {
            tenant: cell.tenant,
            cell: cell.id,
            capacity: 4 << 20,
            token: Some(2),
            kind: CellKind::Disk as i32,
            ..Default::default()
        };
        connect(2).await.create_cell(request).await.unwrap();
    });
    taking.await.unwrap();
    swept.write_on(2).await;
    swept.assert_whole().await;
}
