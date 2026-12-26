// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Hand-overs that must not go through: of a cell another host has taken since the plan was made,
//! and of bytes that aren't the source's as they arrive.

use super::post_copy::{final_cell_path, made_cell, paused_writer, serving};
use super::*;
use bucket_cell::{
    faults::Odds,
    head::{self, Taking},
    layout::CellId,
};
use cladefs::cladefsd::{
    control::proto::{
        AbortCellHandoverRequest, AllowCellPreCopyRequest, CellHandover, CellKind, FsyncLevel,
        HandoverCell, PreCopyCellHandoverRequest, ReceiveCellHandoverRequest,
        StartCellHandoverRequest,
    },
    migration::{TargetFault, target_fault},
};

fn one_cell(secret: u8, cell: HandoverCell) -> CellHandover {
    CellHandover { source_memory_cell: 0, tenant: 0, secret: vec![secret; 32], cells: vec![cell] }
}

fn pre_copy(plan: &CellHandover) -> PreCopyCellHandoverRequest {
    PreCopyCellHandoverRequest {
        plan: Some(plan.clone()),
        peer: peer(1).to_string(),
        max_rounds: 1,
        stop_below_bytes: 0,
    }
}

/// Whether `cell` is installed on `host`, its disk at `root`, which only what runs there sees.
async fn is_installed(
    host: &madsim::runtime::NodeHandle,
    root: &std::path::Path,
    cell: u64,
) -> bool {
    let path = final_cell_path(root, cell);
    host.spawn(async move { host_fs::may_block(|| host_fs::exists(&path)).unwrap() }).await.unwrap()
}

/// A host taken for lost has its cells taken over while a manager still moves them: nothing the
/// manager asks for then, of either host, copies the cell, starts its hand-over or touches the
/// taker's head, whichever order it is asked in.
#[madsim::test]
async fn a_move_of_a_cell_another_host_took_meanwhile_leaves_it_to_its_taker() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    // The taker's placement token is the source's or another: the first is told by its epoch.
    for (round, token) in [(1u8, 10), (2, 11)] {
        let cell = made_cell(&mgr, CellKind::Disk, FsyncLevel::Ordered).await;
        let id = CellId { tenant: 0, id: cell };
        let (_, barrier) = paused_writer(&nodes[0], cell, cladefs::Commit::Uploaded).await;
        let plan = one_cell(
            90 + round,
            HandoverCell {
                cell,
                source_token: 10,
                target_token: 12,
                committed: barrier.committed,
                writer_epoch: barrier.writer_epoch,
                ..Default::default()
            },
        );
        let moving = plan.clone();
        mgr.spawn(async move {
            let grant = AllowCellPreCopyRequest { plan: Some(moving.clone()) };
            connect(1).await.allow_cell_pre_copy(grant).await.unwrap();
            connect(2).await.pre_copy_cell_handover(pre_copy(&moving)).await.unwrap();
        })
        .await
        .unwrap();

        let found = head::read(&*bucket, id).await.unwrap();
        let taking = Taking { holder: 41, token, ..Taking::default() };
        let taken = head::take(&*bucket, id, found, &taking).await.unwrap().head;
        assert_ne!(taken.epoch, barrier.writer_epoch);

        mgr.spawn(async move {
            let refused = |what: &str, err: tonic::Status| {
                assert!(err.message().contains("ESTALE"), "round {round}, {what}: {err}");
            };
            let copy = connect(2).await.pre_copy_cell_handover(pre_copy(&plan)).await;
            refused("a live copy", copy.unwrap_err());
            let start = StartCellHandoverRequest { plan: Some(plan.clone()), transfer: vec![] };
            refused("a start", connect(1).await.start_cell_handover(start).await.unwrap_err());
            let grant = AllowCellPreCopyRequest { plan: Some(plan.clone()) };
            let granted = connect(1).await.allow_cell_pre_copy(grant).await;
            // A grant is by placement alone, and gives a copy that nothing installs.
            match token {
                10 => drop(granted.unwrap()),
                _ => refused("a grant", granted.unwrap_err()),
            }
            for host in [1, 2] {
                let abort = AbortCellHandoverRequest { plan: Some(plan.clone()) };
                // Refused, or done with nothing to undo: what it left of the head is told below.
                if let Err(err) = connect(host).await.abort_cell_handover(abort).await {
                    refused("an abort", err);
                }
            }
        })
        .await
        .unwrap();

        let now = head::get(&*bucket, id).await.unwrap().unwrap();
        assert_eq!(
            (now.swaps, now.token, now.epoch, now.transfer.is_none()),
            (taken.swaps, taken.token, taken.epoch, true),
            "round {round}: the taker's head was changed"
        );
        assert!(!is_installed(&nodes[1], &roots[1], cell).await, "round {round}: installed");
    }
}

/// A piece of a cell damaged between the source's disk and the target's is found by the digest the
/// source sends of what it read, whichever copy it is of, live or closing: the target installs
/// nothing, the hand-over stays undecided, and asked again, installs what the source holds.
#[madsim::test]
async fn a_piece_damaged_on_its_way_is_never_installed() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    let cell = made_cell(&mgr, CellKind::Disk, FsyncLevel::Ordered).await;
    let id = CellId { tenant: 0, id: cell };
    let (sequence, barrier) = paused_writer(&nodes[0], cell, cladefs::Commit::Ordered).await;
    let plan = one_cell(
        93,
        HandoverCell {
            cell,
            source_token: 10,
            target_token: 12,
            committed: barrier.committed,
            writer_epoch: barrier.writer_epoch,
            ..Default::default()
        },
    );
    let damage = || async {
        let armed = nodes[1].spawn(async {
            target_fault(serving().await.as_ref(), Some(TargetFault::PieceDamaged));
        });
        armed.await.unwrap();
    };
    let mismatched = |err: tonic::Status| {
        assert_eq!(err.code(), tonic::Code::DataLoss, "{err}");
        assert!(err.message().contains("digest mismatch"), "{err}");
    };

    damage().await;
    let live = plan.clone();
    let copied = mgr
        .spawn(async move {
            let grant = AllowCellPreCopyRequest { plan: Some(live.clone()) };
            connect(1).await.allow_cell_pre_copy(grant).await.unwrap();
            connect(2).await.pre_copy_cell_handover(pre_copy(&live)).await.map(drop)
        })
        .await
        .unwrap();
    mismatched(copied.unwrap_err());

    let closing = plan.clone();
    let digests = mgr
        .spawn(async move {
            let start = StartCellHandoverRequest { plan: Some(closing), transfer: vec![] };
            connect(1).await.start_cell_handover(start).await.unwrap().into_inner().digests
        })
        .await
        .unwrap();
    let receive =
        ReceiveCellHandoverRequest { plan: Some(plan), digests, peer: peer(1).to_string() };

    damage().await;
    let again = receive.clone();
    let received = mgr
        .spawn(async move { connect(2).await.receive_cell_handover(receive).await.map(drop) })
        .await
        .unwrap();
    mismatched(received.unwrap_err());
    assert!(!is_installed(&nodes[1], &roots[1], cell).await, "a damaged cell was installed");
    let undecided = head::get(&*bucket, id).await.unwrap().unwrap().transfer;
    assert_eq!(undecided.unwrap().decision(), None);

    mgr.spawn(async move { connect(2).await.receive_cell_handover(again).await.unwrap() })
        .await
        .unwrap();
    assert!(is_installed(&nodes[1], &roots[1], cell).await);
    nodes[1]
        .spawn(async move {
            let g = guest().await;
            assert_eq!(g.open_cell(id).await.unwrap(), cell);
            let read = g.read(cladefs::ExtentId { cell, sequence }, 0, 4096).await.unwrap();
            assert!(read == block_of(77, sequence), "the moved cell reads back otherwise");
            g.close();
        })
        .await
        .unwrap();
}
