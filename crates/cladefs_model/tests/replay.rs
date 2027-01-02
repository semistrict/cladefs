// Copyright 2027 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Exercise the workload and its oracle with no daemon or simulator linked.

use cladefs_model::coverage_guards::{SimCellKind, SimCommit, SimFsync};
use cladefs_model::model::BlockSpec;
use cladefs_model::{CellModel, ClusterModel, Schedule, SeedProfile, corpus, tape};
use extent_device::ExtentId;

/// The fixed-width fuzz tape truncates seeds and normalizes arguments. A structured reproducer
/// must retain the actual inputs, including the cluster setup and the full operation sequence.
#[test]
fn structured_replay_keeps_the_complete_workload() {
    let corpus = corpus::all_seeds().into_iter().chain(corpus::rare_seeds());
    let schedules = corpus.map(|tape| tape::decode_schedule(&tape));
    for schedule in schedules.chain([SeedProfile::Swarm.generate(u64::MAX)]) {
        let input = serde_json::to_vec(&schedule).unwrap();
        assert_eq!(serde_json::from_slice::<Schedule>(&input).unwrap(), schedule);
    }
}

/// What became of an earlier owner's last commit, which the bucket lacked, is as a later owner reads
/// it once that one synced, whether it had anything of its own to upload or not: the earlier owner,
/// given the cell back, goes on from the bucket (board 20040).
#[test]
fn an_earlier_owner_brings_back_nothing_once_a_later_one_synced() {
    let mut cluster = ClusterModel::<u64>::new(2);
    let mut cell = CellModel::new(1, 0, SimCellKind::Disk, SimFsync::Ordered, 1 << 20, 1, 1, None);
    let extent = ExtentId::new(1, 1);
    let spec = BlockSpec { cell: 1, sequence: 1, len: 4096, salt: 7 };
    cell.write_acknowledged(extent, spec, SimCommit::Uploaded);
    cell.commit_acknowledged(SimCommit::Uploaded);
    cell.free_acknowledged(extent, SimCommit::Ordered);
    cluster.cells.push(cell);
    for changed in [false, true] {
        let mut taken = cluster.cells[0].clone();
        taken.taken(2, 2, false);
        taken.settle(vec![(extent, spec)], vec![]);
        if changed {
            let next = BlockSpec { sequence: 2, ..spec };
            taken.write_acknowledged(ExtentId::new(1, 2), next, SimCommit::Uploaded);
        }
        taken.commit_acknowledged(SimCommit::Uploaded);
        taken.taken(1, 3, false);
        assert_eq!(taken.must_read_extents(true).get(&extent), Some(&spec));
        assert!(!taken.unsure.contains_key(&extent));
    }
}
