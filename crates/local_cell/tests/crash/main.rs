// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A cell closed is opened again as of its last commit, by the index of what it had, whatever its random
//! workload was; or, its disk having failed it, says that it can't be. And one whose host crashes is, in
//! its bucket, a prefix of its commits at least as late as the last that its uploader acknowledged: of
//! what a crash leaves on the host's disk, nothing is read.
//!
//! cladefs: a closing round is a function of its seed (TASK-79.79): its cell does its I/O on the test's
//! thread alone, none on threads of its own ([`MemDir::serial`]), so that the operation its file
//! system fails from is the same each time it is run. The Shuttle tests run the same rounds
//! ([`rounds`]) with the cell's threads, which frame the segments commits close while the workload goes
//! on: on Shuttle's schedules, seeded by the rounds, so that each is still a function of its seed
//! (tests/shuttle/crash.rs).

#[path = "../common/host_runtime.rs"]
mod host_runtime;
mod kept;
mod rounds;

use kept::{CUT_ROUNDS, KEPT_ROUNDS, cut, kept};
use local_cell::MemDir;
use rounds::{Kept, closing, same, twice, versioning};

/// How many closing rounds run of each kind of cell, and how many of cells that make versions: each round
/// takes about a second on a busy host.
const CLOSING_ROUNDS: u64 = 100;
const VERSIONING_ROUNDS: u64 = 50;

/// cladefs: each round runs twice, at once, and its two runs leave the same directories: a round is a
/// function of its seed alone, so that a round that failed fails again, and a round that passed says
/// what it seems (TASK-79.79).
async fn closes_as_of_its_last_commit(kept: Kept) {
    let mut whole = 0;
    for round in 0..CLOSING_ROUNDS {
        let (first, second) = twice(async || closing(round, MemDir::serial(), kept).await).await;
        assert_eq!(first.whole, second.whole, "round {round}");
        same(round, &first.left, &second.left);
        whole += first.whole as u64;
    }
    // Every round whose disk failed nothing, and some of the others: not all.
    let some = CLOSING_ROUNDS / 3..CLOSING_ROUNDS * 9 / 10;
    assert!(some.contains(&whole), "{whole} rounds whole");
    // cladefs: and the workloads' commits spanned segments, sealing extents in those filled between
    // commits (TASK-92.41): with segments that never filled, none did.
    let spanning = local_cell::commits_spanning_segments();
    assert!(spanning > CLOSING_ROUNDS, "{spanning} spanned segments in {CLOSING_ROUNDS} rounds");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cell_closed_opens_as_of_its_last_commit() {
    closes_as_of_its_last_commit(Kept::Persistent).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ephemeral_cell_closed_opens_as_of_its_last_commit() {
    closes_as_of_its_last_commit(Kept::Ephemeral).await;
}

/// cladefs: a cell making versions has them once closed and opened again (TASK-476).
#[tokio::test(flavor = "multi_thread")]
async fn a_cell_closed_opens_with_its_versions() {
    for round in 0..VERSIONING_ROUNDS {
        versioning(round).await;
    }
}

/// cladefs: a cell keeping its cell in a bucket, its host crashing as its uploader uploads, is there
/// at least what its uploader acknowledged (TASK-165.9's AC #4); and closed instead, is all that it
/// committed once opened again; the host's collector passing over the bucket all along, cut in a pass
/// as it crashes, or before, and a full pass after (TASK-291.2); then passes alone, which leave
/// nothing they should have collected (TASK-390).
#[tokio::test(flavor = "multi_thread")]
async fn a_cell_is_in_its_bucket_and_what_it_closed_with() {
    let (mut uploaded, mut ahead, mut cut, mut closed) = (0, 0, 0, 0);
    // The rounds whose writers leave their cells' dead objects to the collector's passes
    // (`kept::inline_cleanup`), and how many of them saw a pass delete.
    let (mut left_to_passes, mut deleted_alone) = (0, 0);
    for round in 0..KEPT_ROUNDS {
        let found = kept(round).await;
        uploaded += found.acknowledged as u64;
        closed += found.closed as u64;
        ahead += found.ahead as u64;
        cut += found.cut as u64;
        if !found.inline_cleanup {
            left_to_passes += 1;
            deleted_alone += found.deleted as u64;
        }
    }
    eprintln!(
        "{KEPT_ROUNDS} kept rounds: {uploaded} uploaded, {closed} closed whole, {ahead} ahead, {cut} \
         cut, {deleted_alone} of the {left_to_passes} whose writers left it to the passes deleted"
    );
    // The crashes hit uploads under way, and cells that closed with more than the bucket had; the
    // collector's cuts, passes under way; and its passes deleted what the cells had uploaded,
    // where the cells' writers left it to them: a writer cleaning up after itself, as every other
    // round's does, leaves a pass little (board 19164).
    // cladefs: each round waits for an upload early in its workload, so that most
    // acknowledge a commit whatever the build's speed (board 1738): 82 to 88 of 100 did on the
    // Mac, debug or optimized.
    assert!(uploaded > KEPT_ROUNDS / 2, "{uploaded} rounds acknowledged a commit");
    assert!(closed > KEPT_ROUNDS / 3, "{closed} rounds closed whole");
    assert!(ahead > KEPT_ROUNDS / 10, "{ahead} rounds closed with commits the bucket lacked");
    assert!(cut > KEPT_ROUNDS / 4, "{cut} rounds cut a pass before the crash");
    assert!(
        deleted_alone > left_to_passes / 3,
        "{deleted_alone} of {left_to_passes} rounds' passes deleted"
    );
    // cladefs: and commits spanning segments uploaded, acknowledged with the segments ending them,
    // and recovered (TASK-92.41): each round's waited-for commit spans segments by construction,
    // a burst's (board 1852), and its workload makes more: 188 to 211 in 100 rounds on the Mac.
    let spanning = local_cell::commits_spanning_segments();
    assert!(spanning > KEPT_ROUNDS, "{spanning} commits spanned segments in {KEPT_ROUNDS} rounds");
}

/// cladefs: an opening that fails at each of its writes in turn leaves what opens again, all that the
/// cell closed with.
#[tokio::test(flavor = "multi_thread")]
async fn openings_that_fail_at_each_write_are_tried_again() {
    let mut writes = 0;
    for round in 0..CUT_ROUNDS {
        writes += cut(round).await;
    }
    assert!(writes > CUT_ROUNDS, "{writes} writes in {CUT_ROUNDS} openings");
}
