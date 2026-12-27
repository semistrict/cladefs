// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Hand-overs that must not go through: of a cell another host has taken since the plan was made,
//! and of bytes that aren't the source's as they arrive.

use super::post_copy::{arm, made_cell, offering, paused_writer, placing, received};
use super::*;
use bucket_cell::{
    faults::Odds,
    head::{self, Taking},
    layout::CellId,
};
use cladefs::cladefsd::{
    control::proto::{
        AbortCellHandoverRequest, AllowCellPreCopyRequest, CellHandover, CellKind, FsyncLevel,
        PreCopyCellHandoverRequest, StartCellHandoverRequest,
    },
    migration::TargetFault,
};

fn pre_copy(plan: &CellHandover) -> PreCopyCellHandoverRequest {
    PreCopyCellHandoverRequest {
        plan: Some(plan.clone()),
        peer: peer(1).to_string(),
        max_rounds: 1,
        stop_below_bytes: 0,
    }
}

/// Fails unless `host` has no cell `id` to open, whatever a hand-over copied there.
async fn assert_not_there(host: &madsim::runtime::NodeHandle, id: CellId, when: &str) {
    let opening = async move {
        let g = guest().await;
        let opened = g.open_cell(id).await;
        g.close();
        opened
    };
    assert_eq!(host.spawn(opening).await.unwrap(), Err(cladefs::Errno::ENOENT), "{when}");
}

/// A host taken for lost has its cells taken over while a manager still moves them: nothing the
/// manager asks for then, of either host, copies the cell, starts its hand-over or touches the
/// taker's head, whichever order it is asked in.
#[madsim::test]
async fn a_move_of_a_cell_another_host_took_meanwhile_leaves_it_to_its_taker() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    // The taker's placement token is the source's or another: the first is told by its epoch.
    for (round, token) in [(1u8, 10), (2, 11)] {
        let cell = made_cell(&mgr, CellKind::Disk, FsyncLevel::Ordered).await;
        let id = CellId { tenant: 0, id: cell };
        let (_, barrier) = paused_writer(&nodes[0], cell, cladefs::Commit::Uploaded).await;
        let plan = placing(90 + round, cell, (10, 12), &barrier);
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
            let start = StartCellHandoverRequest { plan: Some(plan.clone()) };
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
                // Done, with nothing to undo, or told that the cell left: what it left of the head is
                // told below.
                if let Err(err) = connect(host).await.abort_cell_handover(abort).await {
                    let errno = cladefs::cladefsd::control::errno(&err);
                    assert_eq!(
                        errno,
                        Some(cladefs::Errno::EEXIST),
                        "round {round}, an abort: {err}"
                    );
                }
            }
        })
        .await
        .unwrap();

        let now = head::get(&*bucket, id).await.unwrap().unwrap();
        assert_eq!(
            (now.swaps, now.token, now.epoch, now.copy),
            (taken.swaps, taken.token, taken.epoch, taken.copy),
            "round {round}: the taker's head was changed"
        );
        assert_not_there(&nodes[1], id, &format!("round {round}")).await;
    }
}

/// A piece of a cell damaged between the source's disk and the target's is found by the digest the
/// source sends of what it read, whichever copy it is of, live or closing: the target moves
/// nothing, the offer stands, and asked again, it has what the source holds.
#[madsim::test]
async fn a_piece_damaged_on_its_way_never_moves() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    let cell = made_cell(&mgr, CellKind::Disk, FsyncLevel::Ordered).await;
    let id = CellId { tenant: 0, id: cell };
    let (sequence, barrier) = paused_writer(&nodes[0], cell, cladefs::Commit::Ordered).await;
    let plan = placing(93, cell, (10, 12), &barrier);
    let mismatched = |err: tonic::Status| {
        assert_eq!(err.code(), tonic::Code::DataLoss, "{err}");
        assert!(err.message().contains("digest mismatch"), "{err}");
    };

    arm(&nodes[1], Some(TargetFault::PieceDamaged)).await;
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

    let offered = offering(&mgr, &plan, 1).await;
    let before = head::get(&*bucket, id).await.unwrap().unwrap();
    arm(&nodes[1], Some(TargetFault::PieceDamaged)).await;
    mismatched(received(&mgr, &offered, 2).await.unwrap_err());
    let after = head::get(&*bucket, id).await.unwrap().unwrap();
    assert_eq!((after.swaps, after.copy), (before.swaps, before.copy), "a damaged cell moved");
    assert_not_there(&nodes[1], id, "damaged").await;

    received(&mgr, &offered, 2).await.unwrap();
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
