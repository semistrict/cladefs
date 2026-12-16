// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Board 18090. Interrupt a real operation at each durable boundary in turn. Use
//! a fresh world per cut so a previous cleanup cannot supply the next witness.
//! Keep the seeded request scheduler, with unrelated faults off.

#[path = "interrupt/store.rs"]
mod store;

use super::*;
use bucket_cell::bucket;
use bucket_cell::collector::collect_cell;
use bucket_cell::layout::{self, Kind};
use cladefs::cladefsd::control::proto::{
    DeleteCellRequest, DropVersionsRequest, HandOverEphemeralCellRequest,
};
use cladefs::{CellId, Commit, Errno, ExtentId};
use madsim::runtime::NodeHandle;
use madsim::time::{sleep, timeout};
use store::{Failure, Step};

fn id(id: u64) -> CellId {
    CellId { tenant: 0, id }
}

async fn restarted(node: &NodeHandle) -> NodeHandle {
    restart_host(node.id()).await;
    let live = madsim::runtime::Handle::current().get_node(node.id()).unwrap();
    ready(&live).await;
    live
}

// List both sides independently. Counting origins alone misses duplicate keepers,
// and an inventory built from the index misses an unindexed reference.
async fn keys(bucket: &RoutedBucket) -> (Vec<String>, Vec<String>) {
    let mut references = Vec::new();
    let mut indexes = Vec::new();
    for item in bucket::list(bucket, "").await.unwrap() {
        match layout::kind(&item.key) {
            Kind::Ephemeral { .. } => references.push(item.key),
            Kind::EphemeralIndex { .. } => indexes.push(item.key),
            _ => {}
        }
    }
    (references, indexes)
}

fn index(reference: &str) -> String {
    let Kind::Ephemeral { parent, at, incarnation, child } = layout::kind(reference) else {
        panic!("unexpected reference {reference}");
    };
    layout::ephemeral_index(incarnation, parent, at, child)
}

async fn one_reference(bucket: &RoutedBucket) -> String {
    let (refs, indexes) = keys(bucket).await;
    assert_eq!(refs.len(), 1, "{refs:?}");
    assert_eq!(indexes, [index(&refs[0])]);
    refs.into_iter().next().unwrap()
}

async fn released(bucket: &RoutedBucket, within: u64, include_index: bool) {
    timeout(Duration::from_secs(within), async {
        loop {
            let (refs, indexes) = keys(bucket).await;
            if refs.is_empty() && (!include_index || indexes.is_empty()) {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!("reader cleanup stalled after {within}s (include_index={include_index})")
    });
}

#[derive(Clone, Copy, Debug)]
enum ReaderCut {
    CancelIndex,
    CancelReference,
    LostReply,
    Crash,
    FailedRelease,
}

async fn ready(node: &NodeHandle) {
    timeout(STARTED_WITHIN, node.spawn(async { guest().await.close() }))
        .await
        .expect("no boot")
        .unwrap();
}

async fn base(node: &NodeHandle) -> (CellId, u64) {
    node.spawn(async {
        let g = guest().await;
        let cell = g.open_new(0, 64 << 20).await.unwrap();
        g.write(ExtentId { cell, sequence: 1 }, 0, &block_of(99, 1)).await.unwrap();
        g.commit(Commit::Uploaded).await.unwrap();
        let version = g.make_version().await.unwrap();
        g.commit(Commit::Uploaded).await.unwrap();
        g.close();
        (id(cell), version)
    })
    .await
    .unwrap()
}

async fn reader(cut: ReaderCut) {
    let (bucket, cuts) = store::world();
    let (nodes, _) = hosts_keeping(2, &bucket, Kept::part_cache());
    let mgr = manager();
    let (cell, version) = base(&nodes[0]).await;
    let on = &nodes[1];
    ready(on).await;
    let put = cuts.arm(Step::PutLanded, move |key| match cut {
        ReaderCut::CancelIndex => {
            layout::ephemeral_indexed(key).is_some_and(|(_, parent, _, _)| parent == cell)
        }
        _ => matches!(layout::kind(key), Kind::Ephemeral { parent, .. } if parent == cell),
    });
    let open =
        move || async move { current_daemon().unwrap().open_version_reader(cell, version).await };
    let opening = on.spawn(open());
    let landed = put.await;
    let first = landed.key.clone();
    if matches!(cut, ReaderCut::CancelIndex) {
        assert_eq!(keys(&bucket).await, (vec![], vec![first.clone()]));
    } else {
        assert_eq!(one_reference(&bucket).await, first);
    }
    let watch_index = || {
        let key = if matches!(cut, ReaderCut::CancelIndex) { first.clone() } else { index(&first) };
        // Allow the minute scan to observe the missing reference and fence its incarnation.
        cuts.arm_within(Step::Delete, move |k| k == key, Duration::from_secs(90))
    };
    let index_delete = match cut {
        ReaderCut::LostReply => {
            // The PUT landed. Deny the HEAD that would disambiguate it, too
            // (board 17528), so a retry must use a fresh reference.
            let key = first.clone();
            let head = cuts.arm(Step::Head, move |k| k == key);
            landed.fail(Failure::Lost);
            let check = head.await;
            let delete = watch_index();
            check.fail(Failure::Denied);
            assert!(matches!(opening.await.unwrap(), Err(Errno::EACCES)));
            Some(delete)
        }
        ReaderCut::Crash => {
            kill_down(on.id()).await;
            assert!(opening.await.is_err_and(|e| e.is_cancelled()));
            landed.cancelled().await;
            node_local::start(on.id());
            None
        }
        ReaderCut::CancelIndex | ReaderCut::CancelReference | ReaderCut::FailedRelease => {
            let cleanup = matches!(cut, ReaderCut::FailedRelease).then(|| {
                let key = first.clone();
                cuts.arm(Step::Delete, move |k| k == key)
            });
            let delete_index = cleanup.is_none().then(watch_index);
            opening.abort();
            assert!(opening.await.is_err_and(|e| e.is_cancelled()));
            landed.cancelled().await;
            if let Some(delete) = cleanup {
                delete.await.fail(Failure::Denied);
                assert_eq!(one_reference(&bucket).await, first);
            }
            delete_index
        }
    };
    // A sent reference must be withdrawn well before the minute scan. An
    // unanswered PUT's index may only be retired once the incarnation is idle.
    let live = madsim::runtime::Handle::current().get_node(on.id()).unwrap();
    ready(&live).await;
    if matches!(cut, ReaderCut::CancelReference | ReaderCut::LostReply) {
        released(&bucket, 5, false).await;
    }
    if let Some(delete) = index_delete {
        let deletion = delete.await;
        let (incarnation, parent, _, _) = layout::ephemeral_indexed(&deletion.key).unwrap();
        assert!(
            bucket_cell::lifecycle::decommissioned(&*bucket, incarnation, parent).await.unwrap(),
            "unanswered publication lost its index before retirement"
        );
        deletion.resume();
    }
    released(&bucket, 125, true).await;
    let reader = live.spawn(open()).await.unwrap().unwrap();
    let standing = one_reference(&bucket).await;
    assert_ne!(standing, first);
    assert_ne!(index(&standing), first);
    mgr.spawn(async move {
        let mut client = connect(1).await;
        client
            .drop_versions(DropVersionsRequest {
                tenant: 0,
                cell: cell.id,
                versions: vec![version],
            })
            .await
            .unwrap();
        client.delete_cell(DeleteCellRequest { tenant: 0, cell: cell.id }).await.unwrap();
    })
    .await
    .unwrap();
    collect_cell(&*bucket, cell, 1).await.unwrap();
    assert_eq!(one_reference(&bucket).await, standing);
    live.spawn(async move {
        let mut data = vec![0; 4096];
        reader.read_uncached(ExtentId { cell: cell.id, sequence: 1 }, 0, &mut data).await.unwrap();
        assert_eq!(data, block_of(99, 1));
        assert!(matches!(open().await, Err(Errno::ENOENT)));
        drop(reader);
    })
    .await
    .unwrap();
    released(&bucket, 5, true).await;
    collect_cell(&*bucket, cell, 2).await.unwrap();
    assert!(bucket::head(&*bucket, &layout::head(cell)).await.unwrap().is_none());
}

macro_rules! reader_case {
    ($name:ident, $cut:ident) => {
        #[madsim::test]
        async fn $name() {
            timeout(Duration::from_secs(240), reader(ReaderCut::$cut))
                .await
                .expect(stringify!($cut));
        }
    };
}

reader_case!(cancel_after_index, CancelIndex);
reader_case!(cancel_after_reference, CancelReference);
reader_case!(lose_publication_reply, LostReply);
reader_case!(crash_after_reference, Crash);
reader_case!(fail_cancelled_readers_cleanup, FailedRelease);

fn journal() -> Arc<cladefs::ephemeral_host::Host> {
    cladefs::ephemeral_host::host_on(current_daemon().unwrap().host()).unwrap()
}

async fn hand_over(source: u8, cell: u64) -> Result<(), Errno> {
    connect(source)
        .await
        .hand_over_ephemeral_cell(HandOverEphemeralCellRequest { tenant: 0, cell })
        .await
        .map(drop)
        .map_err(|status| cladefs::cladefsd::control::errno(&status).unwrap())
}

#[derive(Clone, Copy)]
enum Retirement {
    Reference,
    Index,
}

async fn migration(cut: Retirement) {
    let (bucket, cuts) = store::world();
    let (nodes, _) = hosts_keeping(3, &bucket, Kept::ephemeral(3));
    let mgr = manager();
    let (parent, child) = fork_ephemeral(&nodes[0], &mgr).await.unwrap();
    let cell = id(child);
    let private = nodes[0]
        .spawn(async move {
            let g = guest().await;
            g.open_cell(cell).await.unwrap();
            let extent = ExtentId { cell: child, sequence: g.next_sequence().await.unwrap() };
            g.write(extent, 0, &block_of(100, extent.sequence)).await.unwrap();
            g.commit(Commit::Uploaded).await.unwrap();
            g.close();
            extent
        })
        .await
        .unwrap();
    let source = one_reference(&bucket).await;
    let Kind::Ephemeral { parent: base, at, child: fork, .. } = layout::kind(&source) else {
        unreachable!()
    };
    assert_eq!((base, fork), (id(parent), cell));
    let migration = mgr.spawn(migrating(1, 2, child)).await.unwrap().unwrap();
    // Durable acceptance without a reply. ENOTCONN alone could also mean
    // that the target never even saw the hand-over.
    let target = daemon_on(nodes[1].id()).unwrap();
    target_fault(&target, Some(TargetFault::NotingTaken));
    drop(target);
    assert_eq!(mgr.spawn(hand_over(1, child)).await.unwrap(), Err(Errno::ENOTCONN));
    let incarnation = nodes[1]
        .spawn(async move {
            let host = journal();
            assert_eq!(host.accepted_cell(migration).await.unwrap(), Some(cell));
            assert_eq!(host.receiving(migration).await.unwrap().unwrap().child, cell);
            host.incarnation()
        })
        .await
        .unwrap();
    let destination = layout::ephemeral_reference(base, at, incarnation, cell);
    assert_ne!(source, destination);
    let live = restarted(&nodes[1]).await;
    // The target must complete acceptance on its own. A retry of the
    // hand-over can otherwise finish the work that boot missed.
    live.spawn(async move {
        let host = journal();
        assert_eq!(host.accepted_cell(migration).await.unwrap(), Some(cell));
        assert_eq!(host.entry(cell).await.unwrap().unwrap().migrating, None);
    })
    .await
    .unwrap();
    let (refs, indexes) = keys(&bucket).await;
    assert!(refs.contains(&destination) && indexes.contains(&index(&destination)));
    let key = match cut {
        Retirement::Reference => source.clone(),
        Retirement::Index => index(&source),
    };
    let deleting = cuts.arm(Step::Delete, move |k| k == key);
    let retry = mgr.spawn(hand_over(1, child));
    deleting.await.fail(Failure::Denied);
    assert_eq!(retry.await.unwrap(), Err(Errno::EIO));
    // The source lost its files and owes the bucket a delete. Its journal
    // must still record who owns the cell, including after the first DELETE.
    let source_path = nodes[0]
        .spawn(async move {
            use cladefs::ephemeral_host::Migrating;
            let entry = journal().entry(cell).await.unwrap().unwrap();
            assert!(
                matches!(entry.migrating, Some(Migrating::HandedOver { id, .. }) if id == migration)
            );
            assert!(!host_fs::aio::exists(&entry.path).await.unwrap());
            entry.path
        })
        .await
        .unwrap();
    let (refs, indexes) = keys(&bucket).await;
    assert_eq!(refs.contains(&source), matches!(cut, Retirement::Reference));
    assert!(indexes.contains(&index(&source)));
    assert!(refs.contains(&destination) && indexes.contains(&index(&destination)));
    let recovered = restarted(&nodes[0]).await;
    recovered
        .spawn(async move {
            assert!(journal().entry(cell).await.unwrap().is_none());
            assert!(!host_fs::aio::exists(&source_path).await.unwrap());
        })
        .await
        .unwrap();
    assert_eq!(one_reference(&bucket).await, destination);
    live.spawn(async move {
        assert!(!journal().accepted(migration).await.unwrap());
    })
    .await
    .unwrap();

    // Remove the base and force a second hand-over to a cold host. Neither
    // the original name nor either old host's memory should be needed.
    mgr.spawn(async move {
        connect(1).await.delete_cell(DeleteCellRequest { tenant: 0, cell: parent }).await.unwrap();
        migrating(2, 3, child).await.unwrap();
        hand_over(2, child).await.unwrap();
    })
    .await
    .unwrap();
    collect_cell(&*bucket, base, 1).await.unwrap();
    let last = nodes[2].spawn(async move { journal().incarnation() }).await.unwrap();
    assert_eq!(one_reference(&bucket).await, layout::ephemeral_reference(base, at, last, cell));
    nodes[2]
        .spawn(async move {
            let g = guest().await;
            g.open_cell(cell).await.unwrap();
            for (extent, round) in [(ExtentId { cell: parent, sequence: 1 }, 99), (private, 100)] {
                assert_eq!(
                    g.read(extent, 0, 4096).await.unwrap(),
                    block_of(round, extent.sequence)
                );
            }
            g.close();
        })
        .await
        .unwrap();
}

#[madsim::test]
async fn retry_accepted_migration_after_failed_reference_delete() {
    timeout(Duration::from_secs(240), migration(Retirement::Reference)).await.unwrap();
}

#[madsim::test]
async fn retry_accepted_migration_after_failed_index_delete() {
    timeout(Duration::from_secs(240), migration(Retirement::Index)).await.unwrap();
}

#[madsim::test]
async fn crash_during_fork_reference_handoff() {
    timeout(Duration::from_secs(180), fork_handoff()).await.unwrap();
}

async fn fork_handoff() {
    let (bucket, cuts) = store::world();
    let (nodes, _) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    let (parent, version) = base(&nodes[0]).await;
    ready(&nodes[1]).await;
    let owner = nodes[1].spawn(async { journal().incarnation() }).await.unwrap();
    let fork = move || async move {
        let request = ForkCellRequest {
            cell: parent.id,
            version,
            persistent: Some(false),
            ..Default::default()
        };
        connect(2).await.fork_cell(request).await.map(|r| id(r.into_inner().cell))
    };
    // ForkCell takes a version reader first. Stop only the child's own PUT.
    let child_put = cuts.arm(Step::PutLanded, move |key| {
        matches!(layout::kind(key), Kind::Ephemeral { parent: p, incarnation, .. }
            if p == parent && incarnation == owner)
    });
    let request = mgr.spawn(fork());
    let landed = child_put.await;
    let Kind::Ephemeral { at, child, .. } = layout::kind(&landed.key) else { unreachable!() };
    let (refs, indexes) = keys(&bucket).await;
    assert_eq!(refs.len(), 2);
    assert!(refs.contains(&landed.key));
    assert_eq!(indexes.len(), 2);
    for key in &refs {
        assert!(indexes.contains(&index(key)));
    }
    nodes[1]
        .spawn(async move {
            assert_eq!(journal().entry(child).await.unwrap().unwrap().origin.parent, parent);
        })
        .await
        .unwrap();
    let live = restarted(&nodes[1]).await;
    landed.cancelled().await;
    assert!(request.await.unwrap().is_err());
    released(&bucket, 10, true).await;
    live.spawn(async move {
        assert!(journal().entry(child).await.unwrap().is_none());
    })
    .await
    .unwrap();
    let retried = mgr.spawn(fork()).await.unwrap().unwrap();
    assert_ne!(retried, child);
    mgr.spawn(async move {
        connect(1)
            .await
            .delete_cell(DeleteCellRequest { tenant: 0, cell: parent.id })
            .await
            .unwrap();
    })
    .await
    .unwrap();
    collect_cell(&*bucket, parent, 1).await.unwrap();
    assert_eq!(
        one_reference(&bucket).await,
        layout::ephemeral_reference(parent, at, owner, retried)
    );
    live.spawn(async move {
        let g = guest().await;
        g.open_cell(retried).await.unwrap();
        assert_eq!(
            g.read(ExtentId { cell: parent.id, sequence: 1 }, 0, 4096).await.unwrap(),
            block_of(99, 1)
        );
        g.close();
    })
    .await
    .unwrap();
}
