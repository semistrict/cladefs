// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! MadSim tests for the unified immutable `Version` model:
//! - Control-API `MakeVersion` waits for upload + `EpochState` count (`states::count`) and fails
//!   fenced when its writer has been taken over.
//! - `ForkCell` refuses live forks (`version == 0`) with `INVALID_ARGUMENT`.
//! - Cold read-only opens (`Opening::DiskVersion` / `Opening::SqliteVersion`) serve immutable
//!   versions through shared `VersionReader`s without `ReaderPin`s and survive version drops,
//!   overwrites, and GC passes until the last reader closes.

use super::{Ended, block_of, connect, guest, hosts, manager, world};
use bucket_cell::collector::Collector;
use bucket_cell::faults::Odds;
use cladefs::cladefsd::control::proto::{
    CellKind, CreateCellRequest, DropVersionsRequest, ForkCellRequest, MakeVersionRequest,
};
use cladefs::{CellId, Commit, Errno, ExtentId};
use std::time::Duration;

const CAPACITY: u64 = 16 << 20;

/// Control-API `MakeVersion` waits for upload + `states::count` fencing before returning,
/// returns a version immediately readable/forkable cold on another host without `SyncCell`,
/// fails fenced on a superseded writer, and `ForkCell` refuses `version == 0`.
#[madsim::test]
async fn make_version_waits_for_upload_and_fences_taken_over_writer() {
    let (bucket, faults) = world();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts(2, &bucket);
    let ended = Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();

    let cell = mgr
        .spawn(async {
            let made = connect(1)
                .await
                .create_cell(CreateCellRequest {
                    capacity: CAPACITY,
                    kind: CellKind::Disk as i32,
                    token: Some(10),
                    ..Default::default()
                })
                .await
                .unwrap()
                .into_inner();
            CellId { tenant: made.tenant, id: made.cell }
        })
        .await
        .unwrap();

    // Refuse live forks (`version == 0`) with INVALID_ARGUMENT.
    mgr.spawn(async move {
        let err = connect(1)
            .await
            .fork_cell(ForkCellRequest {
                tenant: cell.tenant,
                cell: cell.id,
                version: 0,
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    })
    .await
    .unwrap();

    // Open writer on host 1, upload extent 1, then black-hole the bucket and write extent 2
    // locally (`Ordered`) while keeping the writer open across `MakeVersion`.
    let ext1 = ExtentId { cell: cell.id, sequence: 1 };
    let data1 = block_of(11, 1);
    let data1_write = data1.clone();
    let ext2 = ExtentId { cell: cell.id, sequence: 2 };
    let data2 = block_of(22, 2);
    let data2_write = data2.clone();
    let writer_node_id = nodes[0].id();
    let reader_node_id = nodes[1].id();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (blackholed_tx, blackholed_rx) = tokio::sync::oneshot::channel();
    let (written_tx, written_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let writer1 = nodes[0].spawn(async move {
        let g = guest().await;
        g.open_cell(cell).await.unwrap();
        g.write(ext1, 0, &data1_write).await.unwrap();
        g.commit(Commit::Uploaded).await.unwrap();
        let _ = ready_tx.send(());
        let _ = blackholed_rx.await;
        g.write(ext2, 0, &data2_write).await.unwrap();
        g.commit(Commit::Ordered).await.unwrap();
        let _ = written_tx.send(());
        let _ = release_rx.await;
        g.close();
    });
    ready_rx.await.unwrap();
    faults.set(Odds { fail_before: 1.0, ..Odds::NONE });
    let _ = blackholed_tx.send(());
    written_rx.await.unwrap();

    // Start `MakeVersion` while the bucket is black-holed: it must wait for upload, NOT return
    // locally before the cut is durable and counted in the bucket.
    let mut make_ver = mgr.spawn(async move {
        connect(1)
            .await
            .make_version(MakeVersionRequest { tenant: cell.tenant, cell: cell.id, keep_last: 0 })
            .await
    });
    assert!(
        madsim::time::timeout(Duration::from_secs(2), &mut make_ver).await.is_err(),
        "MakeVersion must wait for bucket upload + fencing instead of returning while black-holed"
    );

    // Heal the bucket: `MakeVersion` now finishes and returns a durable version immediately
    // readable and forkable cold on host 2 without any `SyncCell`.
    faults.set(Odds::NONE);
    let v1 = make_ver.await.unwrap().unwrap().into_inner().version;
    assert_ne!(v1, 0);
    let _ = release_tx.send(());
    writer1.await.unwrap();

    let data1_check = data1.clone();
    let data2_check = data2.clone();
    nodes[1]
        .spawn(async move {
            let g = guest().await;
            g.open_disk_version(cell, v1).await.unwrap();
            assert_eq!(g.read(ext1, 0, data1_check.len() as u64).await.unwrap(), data1_check);
            assert_eq!(g.read(ext2, 0, data2_check.len() as u64).await.unwrap(), data2_check);
            assert_eq!(g.commit(Commit::Ordered).await, Err(Errno::EROFS));
            g.close();
        })
        .await
        .unwrap();

    let forked_cell = mgr
        .spawn(async move {
            let forked = connect(2)
                .await
                .fork_cell(ForkCellRequest {
                    tenant: cell.tenant,
                    cell: cell.id,
                    version: v1,
                    ..Default::default()
                })
                .await
                .unwrap()
                .into_inner();
            CellId { tenant: forked.tenant, id: forked.cell }
        })
        .await
        .unwrap();
    let data2_fork = data2.clone();
    nodes[1]
        .spawn(async move {
            let g = guest().await;
            g.open_cell(forked_cell).await.unwrap();
            assert_eq!(g.read(ext2, 0, data2_fork.len() as u64).await.unwrap(), data2_fork);
            g.close();
        })
        .await
        .unwrap();

    // Now test fencing: keep host 1's writer open, take over `cell` on host 2 at a higher token,
    // and verify host 1's `MakeVersion` fails fenced (`EROFS` / `FAILED_PRECONDITION` / error)
    // instead of returning an uncounted version ID.
    let (opened_tx, opened_rx) = tokio::sync::oneshot::channel();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let writer_handle =
        madsim::runtime::Handle::current().get_node(writer_node_id).unwrap().spawn(async move {
            let g = guest().await;
            g.open_cell(cell).await.unwrap();
            let _ = opened_tx.send(());
            let _ = done_rx.await;
            g.close();
        });
    opened_rx.await.unwrap();

    // Host 2 takes `cell` at token 20 and writes a new commit.
    mgr.spawn(async move {
        connect(2)
            .await
            .create_cell(CreateCellRequest {
                tenant: cell.tenant,
                cell: cell.id,
                capacity: CAPACITY,
                kind: CellKind::Disk as i32,
                token: Some(20),
                ..Default::default()
            })
            .await
            .unwrap();
    })
    .await
    .unwrap();
    madsim::runtime::Handle::current()
        .get_node(reader_node_id)
        .unwrap()
        .spawn(async move {
            let g = guest().await;
            g.open_cell(cell).await.unwrap();
            g.commit(Commit::Uploaded).await.unwrap();
            g.close();
        })
        .await
        .unwrap();

    // Host 1's stale writer must fail `MakeVersion` when `states::count` detects takeover.
    let fenced_err = mgr
        .spawn(async move {
            connect(1)
                .await
                .make_version(MakeVersionRequest {
                    tenant: cell.tenant,
                    cell: cell.id,
                    keep_last: 0,
                })
                .await
                .expect_err("superseded writer MakeVersion must fail fenced")
        })
        .await
        .unwrap();
    assert_eq!(
        cladefs::cladefsd::control::errno(&fenced_err),
        Some(Errno::EROFS),
        "unexpected error for fenced MakeVersion: {fenced_err}"
    );

    let _ = done_tx.send(());
    writer_handle.await.unwrap();
    drop(ended);
    let violations = bucket_cell::buggify::violations();
    assert!(violations.is_empty(), "protocol violations: {violations:?}");
}

/// An immutable SQLite version opened via `Opening::SqliteVersion` on a second host holds a
/// non-expiring `VersionReader` reference (no `ReaderPin`), survives version drop + writer
/// overwrite + GC passes byte-for-byte, refuses late opens after drop, and lets GC reclaim the
/// dropped version's objects once the last reader closes.
#[madsim::test]
async fn sqlite_version_survives_drop_overwrite_gc_and_reclaims_on_close() {
    let (bucket, faults) = world();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts(2, &bucket);
    let ended = Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();

    let cell = mgr
        .spawn(async {
            let made = connect(1)
                .await
                .create_cell(CreateCellRequest {
                    capacity: CAPACITY,
                    kind: CellKind::Sqlite as i32,
                    token: Some(10),
                    ..Default::default()
                })
                .await
                .unwrap()
                .into_inner();
            CellId { tenant: made.tenant, id: made.cell }
        })
        .await
        .unwrap();

    let ext1 = ExtentId { cell: cell.id, sequence: 1 };
    let data1 = block_of(7, 1);
    let data1_write = data1.clone();
    nodes[0]
        .spawn(async move {
            let g = guest().await;
            g.open_sqlite_cell(cell).await.unwrap();
            g.write(ext1, 0, &data1_write).await.unwrap();
            g.commit(Commit::Ordered).await.unwrap();
            g.close();
        })
        .await
        .unwrap();

    // Cut an uploaded, fenced version on host 1.
    let v1 = mgr
        .spawn(async move {
            connect(1)
                .await
                .make_version(MakeVersionRequest {
                    tenant: cell.tenant,
                    cell: cell.id,
                    keep_last: 0,
                })
                .await
                .unwrap()
                .into_inner()
                .version
        })
        .await
        .unwrap();

    // Host 2 opens `v1` cold via `Opening::SqliteVersion` (wrong kind `DiskVersion` is refused).
    let (reader_ready_tx, reader_ready_rx) = tokio::sync::oneshot::channel();
    let (reader_verify_tx, reader_verify_rx) = tokio::sync::oneshot::channel();
    let (reader_done_tx, reader_done_rx) = tokio::sync::oneshot::channel();
    let data1_expected = data1.clone();
    let reader_task = nodes[1].spawn(async move {
        let wrong = guest().await;
        assert_eq!(wrong.open_disk_version(cell, v1).await, Err(Errno::EINVAL));
        wrong.close();

        let g = guest().await;
        g.open_sqlite_version(cell, v1).await.unwrap();
        assert_eq!(g.commit(Commit::Ordered).await, Err(Errno::EROFS));
        assert_eq!(g.read(ext1, 0, data1_expected.len() as u64).await.unwrap(), data1_expected);
        let _ = reader_ready_tx.send(());

        // Wait until writer drops `v1`, overwrites `ext1`, and GC runs.
        reader_verify_rx.await.unwrap();
        assert_eq!(g.read(ext1, 0, data1_expected.len() as u64).await.unwrap(), data1_expected);
        g.close();
        let _ = reader_done_tx.send(());
    });
    reader_ready_rx.await.unwrap();

    // No `ReaderPin` objects are ever created.
    let pins: Vec<_> = bucket_cell::bucket::list(&*bucket, &cell.prefix())
        .await
        .unwrap()
        .into_iter()
        .filter(|m| {
            matches!(bucket_cell::layout::kind(&m.key), bucket_cell::layout::Kind::ReaderPin { .. })
        })
        .collect();
    assert!(pins.is_empty(), "immutable version reads must never create ReaderPins: {pins:?}");

    // Drop `v1`, free `ext1` and write new data on host 1, then run GC.
    mgr.spawn(async move {
        connect(1)
            .await
            .drop_versions(DropVersionsRequest {
                tenant: cell.tenant,
                cell: cell.id,
                versions: vec![v1],
            })
            .await
            .unwrap();
    })
    .await
    .unwrap();
    let ext2 = ExtentId { cell: cell.id, sequence: 2 };
    nodes[0]
        .spawn(async move {
            let g = guest().await;
            g.open_sqlite_cell(cell).await.unwrap();
            g.free(ext1).await.unwrap();
            g.write(ext2, 0, &block_of(99, 2)).await.unwrap();
            g.commit(Commit::Uploaded).await.unwrap();
            g.close();
        })
        .await
        .unwrap();
    // Flush a deterministic checkpoint past `v1` while host 2's reader still pins it, so `v1`'s
    // segment is superseded for the live cell (surviving GC pass 1 via the reader's ref, then
    // reclaimed on pass 2 once the reader closes).
    mgr.spawn(async move {
        connect(1)
            .await
            .sync_cell(cladefs::cladefsd::control::proto::SyncCellRequest {
                tenant: cell.tenant,
                cell: cell.id,
            })
            .await
            .unwrap();
    })
    .await
    .unwrap();

    let mut gc = Collector::new();
    gc.collect(&*bucket, 1).await.unwrap();

    // A late open of dropped `v1` fails with ENOENT, while the existing open reader still reads it.
    nodes[1]
        .spawn(async move {
            let late = guest().await;
            assert_eq!(late.open_sqlite_version(cell, v1).await, Err(Errno::ENOENT));
            late.close();
        })
        .await
        .unwrap();

    let _ = reader_verify_tx.send(());
    reader_done_rx.await.unwrap();
    reader_task.await.unwrap();

    // Wait for the version reader's host reference to retire after the last reader closes, then
    // verify GC reclaims the dropped version's objects.
    let deadline = madsim::time::Instant::now() + Duration::from_secs(10);
    while !bucket_cell::cleanup::list_refs(&*bucket, cell).await.unwrap().ats.is_empty() {
        assert!(madsim::time::Instant::now() < deadline, "host ref did not retire after close");
        madsim::time::sleep(Duration::from_millis(20)).await;
    }
    let after = gc.collect(&*bucket, 2).await.unwrap();
    assert!(after.deleted > 0, "GC must reclaim dropped version after last reader closes");

    drop(ended);
    let violations = bucket_cell::buggify::violations();
    assert!(violations.is_empty(), "protocol violations: {violations:?}");
}
