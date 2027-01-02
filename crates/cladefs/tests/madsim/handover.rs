// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Hand-overs that must not go through: of a cell taken since the plan was made, and of bytes that
//! aren't the source's as they arrive.

use super::post_copy::{arm, holds_data, made_cell, offering, paused_writer, placing, received};
use super::*;
use bucket_cell::{
    faults::Odds,
    head::{self, Taking},
    layout::CellId,
};
use cladefs::cladefsd::{
    control::proto::{
        AbortCellHandoverRequest, AllowCellPreCopyRequest, CellHandover, CellKind, FsyncLevel,
        PreCopyCellHandoverRequest, ReceiveCellHandoverRequest, StartCellHandoverRequest,
        StartCellHandoverResponse,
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

/// A cell is taken while a manager still moves it: by another host, its source taken for lost, or
/// by the source itself, opened again. Nothing the manager asks for then, of either host, grants or
/// makes a copy of the cell, moves it or touches the taker's head, and an abort says whether the cell
/// left the plan's placement. A source that had nothing to ask the bucket since offers what it has in
/// memory, as it knows of no taker: no target gets the cell by that.
#[madsim::test]
async fn a_move_of_a_cell_taken_meanwhile_leaves_it_to_its_taker() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    // The taker's placement token is the plan's source's or a later one: the first is told by its
    // epoch alone. The source's own directory stays the head's when it takes the cell again: only
    // what the head says of its writer then tells a start that the plan is stale.
    // A source with commits to upload still finds out as it makes its offer, by a write of the head,
    // that another has the cell.
    use cladefs::Commit::{Ordered, Uploaded};
    for (round, by_source, token, commit) in [
        (1u8, false, 10, Uploaded),
        (2, false, 11, Uploaded),
        (3, true, 10, Uploaded),
        (4, true, 11, Uploaded),
        (5, false, 10, Ordered),
        (6, false, 11, Ordered),
    ] {
        let cell = made_cell(&mgr, CellKind::Disk, FsyncLevel::Ordered).await;
        let id = CellId { tenant: 0, id: cell };
        let (_, barrier) = paused_writer(&nodes[0], cell, commit).await;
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
        let source_copy = found.head().unwrap().unwrap().copy;
        assert!(source_copy.is_some());
        let copy = if by_source { source_copy } else { Some(4141) };
        let taking = Taking { holder: 41, token, copy, ..Taking::default() };
        let taken = head::take(&*bucket, id, found, &taking).await.unwrap().head;
        assert_ne!(taken.epoch, barrier.writer_epoch);

        mgr.spawn(async move {
            let refused = |what: &str, err: tonic::Status| {
                let errno = cladefs::cladefsd::control::errno(&err);
                assert_eq!(errno, Some(cladefs::Errno::ESTALE), "round {round}, {what}: {err}");
            };
            let copy = connect(2).await.pre_copy_cell_handover(pre_copy(&plan)).await;
            refused("a live copy", copy.unwrap_err());
            let start = StartCellHandoverRequest { plan: Some(plan.clone()) };
            match connect(1).await.start_cell_handover(start).await {
                Err(err) => refused("a start", err),
                Ok(offered) => {
                    let StartCellHandoverResponse { digests, offers } = offered.into_inner();
                    let receiving = ReceiveCellHandoverRequest {
                        plan: Some(plan.clone()),
                        peer: peer(1).to_string(),
                        digests,
                        offers,
                    };
                    let received = connect(2).await.receive_cell_handover(receiving).await;
                    refused("a move", received.unwrap_err());
                }
            }
            let grant = AllowCellPreCopyRequest { plan: Some(plan.clone()) };
            refused("a grant", connect(1).await.allow_cell_pre_copy(grant).await.unwrap_err());
            for host in [1, 2] {
                let abort = AbortCellHandoverRequest { plan: Some(plan.clone()) };
                let aborted = connect(host).await.abort_cell_handover(abort).await;
                let said = aborted.map(drop).map_err(|err| cladefs::cladefsd::control::errno(&err));
                // At a later token it left the plan's source, unless it is on the host asked.
                let left = token != 10 && !(by_source && host == 1);
                let expected = if left { Err(Some(cladefs::Errno::EEXIST)) } else { Ok(()) };
                assert_eq!(said, expected, "round {round}, an abort at host {host}");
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
/// nothing, the offer stands, and asked again, it has what the source holds. The bucket takes none of
/// it, so that all of it goes by the hand-over.
#[madsim::test]
async fn a_piece_damaged_on_its_way_never_moves() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    let cell = made_cell(&mgr, CellKind::Disk, FsyncLevel::Ordered).await;
    let id = CellId { tenant: 0, id: cell };
    gate.hold_writes(Some(holds_data));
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
