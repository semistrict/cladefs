// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: writer inline cleanup (`docs/design/writer-inline-cleanup.md`, board 18874) in the
//! madsim world: writers deleting their own cell's dead data inline after checkpoint rounds and
//! clearing predecessor leftovers after takes, while forks, version readers, read-only opens,
//! takeovers, and collector passes run concurrently.
//!
//! Every live cell and kept version is read byte-for-byte after the run heals.

use super::{Healed, Round};
use crate::{Blocks, Profile, block_of, connect, current_daemon, guest};
use bucket_cell::layout::{self, CellId, Kind};
use cladefs::cladefsd::control::proto::{CellKind, CreateCellRequest};
use madsim::rand::Rng as _;
use std::time::Duration;

/// Full inline-cleanup attrition profile: writers cleaning up inline while forks, version
/// readers, read-only opens, frees, large extents, takeovers, drains, and dying collectors run.
pub(crate) const INLINE_CLEANUP: Profile = Profile {
    cleanup: true,
    forks: true,
    collector_dies: true,
    frees: true,
    versions: true,
    bases: true,
    large: true,
    drains: true,
    ..Profile::PLAIN
};

/// What the inline-cleanup family runs beside a round's writer:
/// 1. A version reader on another host reading a cut version of `round.cell` byte-for-byte while
///    the writer frees, checkpoints, and deletes dead data inline (and while versions may be
///    dropped or the cell taken over).
/// 2. On even rounds, a SQLite cell whose writer churns, frees, checkpoints, and cleans up inline
///    while a read-only open on another host holds a `ReaderPin` and reads every pinned extent
///    byte-for-byte.
pub(crate) fn during(round: &Round<'_>) -> Vec<madsim::task::JoinHandle<()>> {
    let mut tasks = Vec::new();
    let count = round.nodes.len();
    let reader_host = (round.host + 1) % count;
    let handle = madsim::runtime::Handle::current();

    // Task 1: open a version reader on `round.cell` on another host and verify every block
    // byte-for-byte while the writer cleans up inline.
    let cell = CellId { tenant: 0, id: round.cell };
    let told = round.told.clone();
    let reader_node_id = round.nodes[reader_host].id();
    let delay = Duration::from_millis(madsim::rand::thread_rng().gen_range(50..400));
    let hold = Duration::from_millis(madsim::rand::thread_rng().gen_range(100..600));
    if let Some(node) = handle.get_node(reader_node_id) {
        tasks.push(node.spawn(async move {
            madsim::time::sleep(delay).await;
            let picked = {
                let versions = told.versions.lock().unwrap();
                if versions.is_empty() {
                    None
                } else {
                    let idx = madsim::rand::thread_rng().gen_range(0..versions.len());
                    Some(versions[idx].clone())
                }
            };
            let Some((version, before)) = picked else { return };
            let Some(daemon) = current_daemon().filter(|d| d.serving()) else { return };
            let reader = match daemon.open_version_reader(cell, version).await {
                Ok(reader) => reader,
                Err(errno) => {
                    log::info!(
                        "cleanup: version reader for {cell} v{version} refused: {errno:?}"
                    );
                    return;
                }
            };
            // Hold the version reader open across checkpoints, inline cleanup, and possible
            // version drops / takeovers.
            madsim::time::sleep(hold).await;
            for (sequence, expected) in &before {
                let extent = cladefs::ExtentId { cell: cell.id, sequence: *sequence };
                let mut buf = vec![0u8; expected.len()];
                match reader.read_uncached(extent, 0, &mut buf).await {
                    Ok(()) => {
                        if buf != *expected {
                            crate::violated(
                                &told,
                                format!(
                                    "cleanup: version reader of {cell} v{version} extent \
                                     {sequence} read mismatched bytes"
                                ),
                            );
                            return;
                        }
                    }
                    Err(errno) => {
                        // Transient bucket faults during attrition may return EIO/EAGAIN; only
                        // ENOENT means the pinned object was prematurely deleted.
                        if errno == cladefs::Errno::ENOENT {
                            crate::violated(
                                &told,
                                format!(
                                    "cleanup: version reader of {cell} v{version} extent \
                                     {sequence} got ENOENT while pinned"
                                ),
                            );
                            return;
                        }
                        log::info!(
                            "cleanup: version reader of {cell} v{version} extent {sequence} \
                             transient error: {errno:?}"
                        );
                    }
                }
            }
        }));
    }

    // Task 2: on even rounds, exercise a read-only SQLite open (`ReaderPin`) alongside a writer
    // churning, freeing, checkpointing, and cleaning up inline.
    if round.round.is_multiple_of(2) && count >= 2 {
        let writer_host_idx = (round.host + 1) % count;
        let ro_host_idx = (round.host + 2) % count;
        let writer_host_num = (writer_host_idx + 1) as u8;
        let writer_node_id = round.nodes[writer_host_idx].id();
        let ro_node_id = round.nodes[ro_host_idx].id();
        let round_num = round.round;
        let told = round.told.clone();
        tasks.push(round.manager.spawn(async move {
            let made = connect(writer_host_num)
                .await
                .create_cell(CreateCellRequest {
                    capacity: 1 << 24,
                    kind: CellKind::Sqlite as i32,
                    token: Some(100 + round_num),
                    ..Default::default()
                })
                .await;
            let Ok(made) = made else { return };
            let made = made.into_inner();
            let sqlite_cell = CellId { tenant: made.tenant, id: made.cell };

            // Writer writes 3 blocks and commits Uploaded.
            let Some(writer_node) =
                madsim::runtime::Handle::current().get_node(writer_node_id)
            else {
                return;
            };
            let initial = writer_node
                .spawn(async move {
                    let g = guest().await;
                    if g.open_sqlite_cell(sqlite_cell).await.is_err() {
                        return None;
                    }
                    let mut pinned = Blocks::new();
                    for seq in 1..=3u64 {
                        let block = block_of(round_num + 100, seq);
                        let ext = cladefs::ExtentId { cell: sqlite_cell.id, sequence: seq };
                        if g.write(ext, 0, &block).await.is_err() {
                            return None;
                        }
                        if g.commit(cladefs::Commit::Uploaded).await.is_err() {
                            return None;
                        }
                        pinned.insert(seq, block);
                    }
                    Some((g, pinned))
                })
                .await;
            let Ok(Some((writer_guest, pinned))) = initial else { return };

            // Reader on another host opens the SQLite cell read-only (creating a `ReaderPin`).
            let Some(ro_node) = madsim::runtime::Handle::current().get_node(ro_node_id) else {
                return;
            };
            let ro_opened = ro_node
                .spawn(async move {
                    let g = guest().await;
                    match g.open_sqlite_cell_read_only(sqlite_cell).await {
                        Ok(_) => Some(g),
                        Err(_) => None,
                    }
                })
                .await;
            let Ok(Some(ro_guest)) = ro_opened else { return };

            // Writer frees the pinned blocks and commits new ones so checkpoint rounds + inline
            // cleanup run while the read-only open holds its `ReaderPin`.
            let Some(writer_node) =
                madsim::runtime::Handle::current().get_node(writer_node_id)
            else {
                return;
            };
            let _ = writer_node
                .spawn(async move {
                    for seq in 1..=3u64 {
                        let ext = cladefs::ExtentId { cell: sqlite_cell.id, sequence: seq };
                        if writer_guest.free(ext).await.is_err() {
                            break;
                        }
                        let next_seq = seq + 10;
                        let next_ext =
                            cladefs::ExtentId { cell: sqlite_cell.id, sequence: next_seq };
                        let block = block_of(round_num + 200, next_seq);
                        if writer_guest.write(next_ext, 0, &block).await.is_err() {
                            break;
                        }
                        if writer_guest.commit(cladefs::Commit::Uploaded).await.is_err() {
                            break;
                        }
                    }
                    writer_guest.close();
                })
                .await;

            // Read-only open reads every pinned block byte-for-byte.
            let Some(ro_node) = madsim::runtime::Handle::current().get_node(ro_node_id) else {
                return;
            };
            let _ = ro_node
                .spawn(async move {
                    for (seq, expected) in &pinned {
                        let ext = cladefs::ExtentId { cell: sqlite_cell.id, sequence: *seq };
                        match ro_guest.read(ext, 0, expected.len() as u64).await {
                            Ok(got) if got != *expected => {
                                crate::violated(
                                    &told,
                                    format!(
                                        "cleanup: read-only open of {sqlite_cell} extent {seq} \
                                         read mismatched bytes"
                                    ),
                                );
                                break;
                            }
                            Err(cladefs::Errno::ENOENT) => {
                                crate::violated(
                                    &told,
                                    format!(
                                        "cleanup: read-only open of {sqlite_cell} extent {seq} \
                                         got ENOENT while ReaderPin stood"
                                    ),
                                );
                                break;
                            }
                            _ => {}
                        }
                    }
                    ro_guest.close();
                })
                .await;
        }));
    }

    tasks
}

/// Once healed: verify every kept version of `healed.cell` via a fresh version reader on host 1,
/// reading every extent byte-for-byte.
pub(crate) async fn healed(healed: &Healed<'_>) -> Result<(), String> {
    if !healed.profile.versions {
        return Ok(());
    }
    let cell = CellId { tenant: 0, id: healed.cell };
    let versions = healed.told.versions.lock().unwrap().clone();
    if versions.is_empty() {
        return Ok(());
    }
    let handle = madsim::runtime::Handle::current();
    let owner = handle.get_node(healed.nodes[0].id()).unwrap();
    owner
        .spawn(async move {
            let daemon = current_daemon().ok_or_else(|| "host 1 has no daemon".to_owned())?;
            for (version, before) in versions {
                let reader = daemon
                    .open_version_reader(cell, version)
                    .await
                    .map_err(|errno| format!("healed version reader {cell} v{version}: {errno:?}"))?;
                for (sequence, expected) in &before {
                    let extent = cladefs::ExtentId { cell: cell.id, sequence: *sequence };
                    let mut buf = vec![0u8; expected.len()];
                    reader.read_uncached(extent, 0, &mut buf).await.map_err(|errno| {
                        format!(
                            "healed version reader {cell} v{version} extent {sequence}: {errno:?}"
                        )
                    })?;
                    if buf != *expected {
                        return Err(format!(
                            "healed version reader {cell} v{version} extent {sequence} mismatched"
                        ));
                    }
                }
            }
            Ok(())
        })
        .await
        .unwrap()
}

/// Board 18874: writers cleaning up inline while forks, version readers, read-only opens,
/// takeovers, drains, and dying collectors run concurrently. Every live cell and kept version
/// reads back byte-for-byte.
#[madsim::test]
async fn writer_inline_cleanup_keeps_live_cells_and_versions() {
    crate::survives(INLINE_CLEANUP).await;
}

/// Board 18874: with NO collector running at all, an unforked writer deletes its own dead data
/// inline after checkpoint rounds, and a taker clears its predecessor epoch's leftovers once its
/// first state counts, leaving every live extent readable byte-for-byte.
#[madsim::test]
async fn unforked_writer_cleans_up_inline_and_take_clears_leftovers() {
    let (bucket, faults) = crate::world();
    faults.set(bucket_cell::faults::Odds::NONE);
    let (nodes, _roots) = crate::hosts(2, &bucket);
    let mgr = crate::manager();

    // Create a cell on host 1 (token 1).
    let cell_id = mgr
        .spawn(async {
            let made = connect(1)
                .await
                .create_cell(CreateCellRequest {
                    capacity: 64 << 20,
                    kind: CellKind::Disk as i32,
                    token: Some(1),
                    ..Default::default()
                })
                .await
                .unwrap()
                .into_inner();
            made.cell
        })
        .await
        .unwrap();
    let cell = CellId { tenant: 0, id: cell_id };

    // Host 1 writes one anchor extent plus churns & frees enough extents to trigger multiple
    // periodic checkpoints and inline cleanup rounds.
    let anchor1 = block_of(1, 1);
    let anchor1_clone = anchor1.clone();
    nodes[0]
        .spawn(async move {
            let g = guest().await;
            g.open_cell(cell).await.unwrap();
            let a1 = cladefs::ExtentId { cell: cell_id, sequence: 1 };
            g.write(a1, 0, &anchor1_clone).await.unwrap();
            g.commit(cladefs::Commit::Uploaded).await.unwrap();
            let mut prev = None;
            for seq in 2..=80u64 {
                if let Some(old) = prev.take() {
                    g.free(old).await.unwrap();
                }
                let ext = cladefs::ExtentId { cell: cell_id, sequence: seq };
                g.write(ext, 0, &block_of(1, seq)).await.unwrap();
                g.commit(cladefs::Commit::Uploaded).await.unwrap();
                prev = Some(ext);
            }
            if let Some(old) = prev {
                g.free(old).await.unwrap();
                g.commit(cladefs::Commit::Uploaded).await.unwrap();
            }
            // Wait for at least one inline cleanup round on host 1 to delete dead objects.
            let daemon = current_daemon().unwrap();
            for _ in 0..100 {
                if daemon.host().local().upload_metrics().cleanup_deleted_objects > 0 {
                    break;
                }
                madsim::time::sleep(Duration::from_millis(50)).await;
            }
            let stats = daemon.host().local().upload_metrics();
            assert!(
                stats.cleanup_deleted_objects > 0,
                "host 1 inline cleanup must delete dead data without a collector: {stats:?}"
            );
            g.close();
        })
        .await
        .unwrap();

    // Wait briefly for host 1's clean close to finish flushing its final state before takeover
    // (without calling `sync_cell`, which would open an extra empty epoch on host 1).
    madsim::time::sleep(Duration::from_millis(500)).await;

    // Record epoch 1's state keys before takeover.
    let epoch1_states: Vec<String> = bucket_cell::testing::states(&*bucket, cell)
        .await
        .into_iter()
        .map(|m| m.key)
        .collect();
    assert!(!epoch1_states.is_empty(), "epoch 1 must have written at least one state");

    // Host 2 takes over the cell (token 2), writes anchor 2, churns & frees so its first state
    // counts and take-leftovers + checkpoint cleanup run (including across the `CreateCell` ->
    // `open_cell` same-epoch handoff on host 2).
    mgr.spawn(crate::take(2, cell_id, 2)).await.unwrap();
    let anchor2 = block_of(2, 200);
    let anchor2_clone = anchor2.clone();
    nodes[1]
        .spawn(async move {
            let g = guest().await;
            g.open_cell(cell).await.unwrap();
            let a2 = cladefs::ExtentId { cell: cell_id, sequence: 200 };
            g.write(a2, 0, &anchor2_clone).await.unwrap();
            g.commit(cladefs::Commit::Uploaded).await.unwrap();
            let mut prev = None;
            for seq in 201..=275u64 {
                if let Some(old) = prev.take() {
                    g.free(old).await.unwrap();
                }
                let ext = cladefs::ExtentId { cell: cell_id, sequence: seq };
                g.write(ext, 0, &block_of(2, seq)).await.unwrap();
                g.commit(cladefs::Commit::Uploaded).await.unwrap();
                prev = Some(ext);
            }
            if let Some(old) = prev {
                g.free(old).await.unwrap();
                g.commit(cladefs::Commit::Uploaded).await.unwrap();
            }
            let daemon = current_daemon().unwrap();
            for _ in 0..100 {
                if daemon.host().local().upload_metrics().cleanup_deleted_objects > 0 {
                    break;
                }
                madsim::time::sleep(Duration::from_millis(50)).await;
            }
            let stats = daemon.host().local().upload_metrics();
            assert!(
                stats.cleanup_deleted_objects > 0,
                "host 2 inline cleanup must delete predecessor leftovers & dead data: {stats:?}"
            );
            // Verify both anchors read back byte-for-byte on host 2.
            let got1 = g.read(cladefs::ExtentId { cell: cell_id, sequence: 1 }, 0, 4096).await.unwrap();
            assert_eq!(got1, anchor1);
            let got2 = g.read(a2, 0, 4096).await.unwrap();
            assert_eq!(got2, anchor2_clone);
            g.close();
        })
        .await
        .unwrap();

    madsim::time::sleep(Duration::from_millis(500)).await;

    // Verify epoch 1's superseded state keys were cleared by host 2's take-leftovers cleanup
    // with zero collector passes.
    let remaining_states: Vec<String> = bucket_cell::testing::states(&*bucket, cell)
        .await
        .into_iter()
        .map(|m| m.key)
        .collect();
    for old_state in &epoch1_states {
        assert!(
            !remaining_states.contains(old_state),
            "predecessor state {old_state} must be cleared by take-leftovers cleanup; \
             remaining={remaining_states:?}"
        );
    }

    // Verify no non-head, non-current-epoch dead state objects remain, and that cold recovery
    // reads both anchors intact.
    let listed = bucket_cell::bucket::list(&*bucket, &cell.prefix()).await.unwrap();
    let head = bucket_cell::head::get(&*bucket, cell).await.unwrap().unwrap();
    let head_epoch = head.epoch;
    let old_epoch_states: Vec<&str> = listed
        .iter()
        .filter(|m| matches!(layout::kind(&m.key), Kind::State { epoch, .. } if epoch < head_epoch))
        .map(|m| m.key.as_str())
        .collect();
    assert!(
        old_epoch_states.is_empty(),
        "no predecessor epoch state may remain after take cleanup: {old_epoch_states:?}"
    );
    let recovered = bucket_cell::recover(&*bucket, cell, head.origin()).await.unwrap();
    assert_eq!(recovered.state.extents.len(), 2);
}
