// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What a round asks of the block device over a cell whose segments an uploader uploaded
//! ([`crate::relocations`]).

use super::encrypted::{World, made, noise, open_with, written};
use super::*;
use crate::relocations::{budget, relocate};
use bucket_cell::layout::test_cell;
use extent_device::ExtentId;

/// A cell's small segments are relocated together once a round may write as much, and none of them
/// before (board 20034). As many as it covers, the smallest first, are a page each when a guest
/// writes lightly: relocating those frees nothing, costs several times their bytes in nodes, and
/// leaves no credit for the larger ones behind them, however few of their blocks are live.
#[tokio::test(flavor = "multi_thread")]
async fn small_segments_are_relocated_together_or_not_at_all() {
    let world = World::new();
    let cell = test_cell(7);
    // No checkpoint, so no round but the test's.
    let options = Options { checkpoint_every: u64::MAX, ..Options::default() };
    let (local, uploader) = open_with(&world, &world.host(5), &made(cell), options).await.unwrap();
    for n in 1..=12 {
        let len = if n <= 4 { 64 << 10 } else { 4 << 10 };
        written(&local, &uploader, ExtentId::new(cell.id, n), &noise(n, len)).await;
    }
    let small = local.coalescable_small(|_| false).unwrap();
    assert_eq!(small.len(), 12, "a segment a commit: {small:?}");
    let live: u64 = small.iter().map(|segment| segment.live).sum();

    let (asked, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let mut relocations = local.relocations();
    let block_device = tokio::spawn(async move {
        while let Some(request) = relocations.next().await {
            asked.send(request.extents.len()).unwrap();
            let written = request.extents.iter().map(|(_, len)| len).sum();
            request.done(Ok(written));
        }
    });
    let budget = budget();
    let round = async |allowance| relocate(&local, &budget, |_| false, allowance).await.unwrap();
    assert_eq!(round(live - 1).await, 0);
    assert!(requests.try_recv().is_err(), "a few of them were relocated");
    assert_eq!(round(live).await, live);
    assert_eq!(requests.try_recv(), Ok(12));
    assert!(requests.try_recv().is_err(), "they were not relocated together");
    block_device.abort();
    uploader.close().await;
}
