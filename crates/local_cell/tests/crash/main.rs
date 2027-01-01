// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A cell crashes at random versions of random workloads, and recovers to a prefix of its commits:
//! exactly the extents and root of an epoch at least as late as the last commit made durable, by
//! a durable commit or a flush of commits only ordered; cladefs: as its open segment closes between
//! commits too, as an uploader has it close.
//!
//! cladefs: a round is a function of its seed (TASK-79.79): its cell does its I/O on the test's
//! thread alone, none on threads of its own ([`MemDir::serial`]), so that the operation its file
//! system fails from, and what the crash keeps, are the same each time it is run. The Shuttle tests
//! run the same rounds ([`rounds`]) with the cell's threads, which frame the segments commits
//! close, and sync a flush's files at once, while the workload goes on: on Shuttle's schedules,
//! seeded by the rounds, so that each is still a function of its seed (tests/shuttle/crash.rs).

#[path = "../common/host_runtime.rs"]
mod host_runtime;
mod kept;
mod peer;
mod rounds;

use kept::{
    CUT_ROUNDS, KEPT_ROUNDS, an_unsynced_start_survives_a_cut_reopening, cut, kept, kept_crashing,
    reused_segment_number_after_unsynced_unlink_survives_power_loss,
    stale_acknowledged_framed_segment_does_not_shadow_newer_log,
};
use local_cell::MemDir;
use peer::{
    Holding, Refused, a_commit_made_again_leaves_a_prefix,
    a_longer_commit_made_again_leaves_a_prefix, a_power_loss_leaves_a_prefix,
    an_opening_cut_short_leaves_a_prefix,
};
use rounds::{
    FAILING, First, Kept, OPTIONS, ROUNDS, recovering, recovering_after, same, twice, versioning,
};

/// cladefs: each round runs twice, at once, and its two runs' crashes leave the same directories,
/// and they end with the same: a round is a function of its seed alone, so that a round that failed
/// fails again, and a round that passed says what it seems (TASK-79.79).
#[tokio::test(flavor = "multi_thread")]
async fn recovers_a_prefix_of_its_commits() {
    let mut crashes_mid_commit = 0;
    for round in 0..ROUNDS {
        let ((first, mid_commit), (second, _)) =
            twice(async || recovering(round, MemDir::serial()).await).await;
        same(round, &first, &second);
        crashes_mid_commit += mid_commit as u64;
    }
    // The crashes hit commits as well as what came between them.
    assert!(crashes_mid_commit > ROUNDS / 10, "{crashes_mid_commit} crashes in commits");
    // cladefs: and the workloads' commits spanned segments, sealing extents in those filled between
    // commits (TASK-92.41): with segments that never filled, none did.
    let spanning = local_cell::commits_spanning_segments();
    assert!(spanning > ROUNDS, "{spanning} commits spanned segments in {ROUNDS} rounds");
}

/// Board 5744: a cell killed in a random workload, its host up, recovers what its writes left,
/// durable or not, and keeps it through a power loss after it carried on and flushed.
#[tokio::test(flavor = "multi_thread")]
async fn keeps_what_it_recovered_after_a_kill_through_a_power_loss() {
    for round in 0..ROUNDS {
        recovering_after(round, MemDir::serial(), First::Kill, Kept::Persistent).await;
    }
}

/// A cell whose commits a backup peer answers for opens however it stopped, to a prefix of its
/// commits: its flushes sync nothing (`docs/design/peer-wal.md`), so that a power loss keeps any of
/// what they wrote, a commit's record without the extents it names among it. What an opening
/// recovered, it keeps: the peer may let go of what it has from then on. In fewer rounds than an
/// ordinary cell's, as the states that matter most are gone through one by one besides (`peer`).
async fn answered_for_by_a_peer(first: First) {
    for round in 0..ROUNDS / 3 {
        recovering_after(round, MemDir::serial(), first, Kept::PeerWal).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cell_a_peer_answers_for_recovers_after_a_kill() {
    answered_for_by_a_peer(First::Kill).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cell_a_peer_answers_for_recovers_after_a_power_loss() {
    answered_for_by_a_peer(First::PowerLoss).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cell_a_peer_answers_for_recovers_after_a_torn_power_loss() {
    answered_for_by_a_peer(First::TornPowerLoss).await;
}

/// A cell whose commits a backup peer answers for, and one whose own disk does, each behind on
/// framing its segments, recover a prefix of their commits after a power loss: a later segment's
/// framed file is never read without an earlier one's, nor a commit without the extents it names.
#[tokio::test(flavor = "multi_thread")]
async fn a_power_loss_behind_on_framing_leaves_a_prefix() {
    for refused in [Refused::Nothing, Refused::Framed, Refused::Raw] {
        a_power_loss_leaves_a_prefix(Kept::PeerWal, refused).await;
    }
    a_power_loss_leaves_a_prefix(Kept::Persistent, Refused::Framed).await;
}

/// And so does an opening of each cut short, which frames several segments.
#[tokio::test(flavor = "multi_thread")]
async fn an_opening_cut_short_behind_on_framing_leaves_a_prefix() {
    for refused in [Refused::Nothing, Refused::Framed, Refused::Raw] {
        an_opening_cut_short_leaves_a_prefix(Kept::PeerWal, refused).await;
    }
    an_opening_cut_short_leaves_a_prefix(Kept::Persistent, Refused::Framed).await;
}

/// And so does a cell whose commit a full disk refused, made again: the files of extents stored on
/// their own that the first made, gone since, aren't taken for the second's, of the same numbers.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_made_again_on_a_full_disk_leaves_a_prefix() {
    // Over its start, and past its end, as long as it was and longer.
    for at in [0, OPTIONS.large_extent as usize] {
        a_commit_made_again_leaves_a_prefix(Kept::PeerWal, Holding::Compresses, at).await;
    }
    for holding in [Holding::Compresses, Holding::Random] {
        a_commit_made_again_leaves_a_prefix(Kept::Persistent, holding, 0).await;
    }
    a_commit_made_again_leaves_a_prefix(Kept::PeerWal, Holding::Random, 0).await;
    for kept in [Kept::PeerWal, Kept::Persistent] {
        a_longer_commit_made_again_leaves_a_prefix(kept).await;
    }
}

/// cladefs: an ephemeral cell, which no bucket has a copy of, recovers as a persistent one does,
/// however it stopped: from its local checkpoint and the segments after it, a crash between a
/// checkpoint and what it removes, or between its being put in place and synced, among them.
#[tokio::test(flavor = "multi_thread")]
async fn an_ephemeral_cell_recovers_a_prefix_of_its_commits() {
    let mut unsynced = 0;
    for round in 0..FAILING {
        let killed = recovering_after(round, MemDir::serial(), First::Kill, Kept::Ephemeral).await;
        unsynced += killed.unsynced_checkpoint as u64;
    }
    // Killed between putting a checkpoint in place and its sync, it recovers from one that a power
    // loss could undo.
    assert!(unsynced > 2, "{unsynced} rounds recovered from a checkpoint not synced");
    // And random workloads, failing anywhere.
    for round in FAILING..FAILING + ROUNDS / 8 {
        for first in [First::Kill, First::PowerLoss, First::TornPowerLoss] {
            recovering_after(round, MemDir::serial(), first, Kept::Ephemeral).await;
        }
    }
}

/// cladefs: a cell keeping its cell in a bucket, crashing as its uploader uploads, recovers from
/// the bucket alone at least what its uploader acknowledged, and from its disk at least what it
/// made durable (TASK-165.9's AC #4); the host's collector passing over the bucket all along, cut
/// in a pass as it crashes, or before, and a full pass after (TASK-291.2); then passes alone,
/// which leave nothing they should have collected (TASK-390).
#[tokio::test(flavor = "multi_thread")]
async fn recovers_from_its_bucket_with_and_without_its_disk() {
    let (mut uploaded, mut ahead, mut cut, mut deleted) = (0, 0, 0, 0);
    // The rounds whose writers leave their cells' dead objects to the collector's passes
    // (`kept::inline_cleanup`), and how many of them saw a pass delete.
    let (mut left_to_passes, mut deleted_alone) = (0, 0);
    for round in 0..KEPT_ROUNDS {
        let found = kept(round).await;
        uploaded += found.acknowledged as u64;
        ahead += found.ahead as u64;
        cut += found.cut as u64;
        deleted += found.deleted as u64;
        if !found.inline_cleanup {
            left_to_passes += 1;
            deleted_alone += found.deleted as u64;
        }
    }
    eprintln!(
        "{KEPT_ROUNDS} kept rounds: {uploaded} uploaded, {ahead} ahead, {cut} cut, {deleted} \
         deleted, {deleted_alone} of the {left_to_passes} whose writers left it to the passes"
    );
    // The crashes hit uploads under way, and cells whose disks held more than the bucket; the
    // collector's cuts, passes under way; and its passes deleted what the cells had uploaded,
    // where the cells' writers left it to them: a writer cleaning up after itself, as every other
    // round's does, leaves a pass little (board 19164).
    // cladefs: each round waits for an upload early in its workload, so that most
    // acknowledge a commit whatever the build's speed (board 1738): 82 to 88 of 100 did on the
    // Mac, debug or optimized.
    assert!(uploaded > KEPT_ROUNDS / 2, "{uploaded} rounds acknowledged a commit");
    assert!(ahead > KEPT_ROUNDS / 10, "{ahead} rounds held commits the bucket lacked");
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

/// cladefs: a cell's opening cut by a crash at each of its writes in turn leaves what opens again
/// to at least what the cell made durable (TASK-165.9).
#[tokio::test(flavor = "multi_thread")]
async fn openings_cut_at_each_write_open_again() {
    let mut writes = 0;
    for round in 0..CUT_ROUNDS {
        writes += cut(round).await;
    }
    // The openings write: a segment closed again, the WAL's start, a restated capacity.
    assert!(writes > CUT_ROUNDS, "{writes} writes in {CUT_ROUNDS} openings");
}

/// cladefs: as [`recovers_a_prefix_of_its_commits`], what its crashes keep of its unsynced writes
/// garbage or torn at times (TASK-680), as a power loss may leave them: what replay trusts of a
/// log or a segment written past its last sync is checked, never applied torn.
#[tokio::test(flavor = "multi_thread")]
async fn recovers_a_prefix_of_its_commits_through_torn_writes() {
    for round in 0..ROUNDS {
        recovering_after(round, MemDir::serial(), First::TornPowerLoss, Kept::Persistent).await;
    }
}

/// cladefs: a cell making versions, crashing in a random workload, holds the versions of the
/// commits it recovered: each made local, none of a commit lost (TASK-476).
#[tokio::test(flavor = "multi_thread")]
async fn recovers_the_versions_of_its_commits() {
    // A third of the rounds, each run plain and torn: ~10 min on hotbed for all of them.
    for round in 0..ROUNDS / 3 {
        versioning(round, First::PowerLoss).await;
        versioning(round, First::TornPowerLoss).await;
    }
}

/// cladefs: as [`recovers_from_its_bucket_with_and_without_its_disk`], what the crash keeps of
/// its disk's unsynced writes garbage or torn at times (TASK-680).
#[tokio::test(flavor = "multi_thread")]
async fn recovers_from_its_bucket_with_and_without_its_torn_disk() {
    for round in 0..KEPT_ROUNDS {
        kept_crashing(round, true).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn reused_segment_number_survives_power_loss() {
    reused_segment_number_after_unsynced_unlink_survives_power_loss().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stale_acknowledged_framed_segment_does_not_shadow_log() {
    stale_acknowledged_framed_segment_does_not_shadow_newer_log().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn unsynced_start_survives_a_cut_reopening() {
    an_unsynced_start_survives_a_cut_reopening().await;
}
