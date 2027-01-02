// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A backup host of several disks uploads the replicas it alone holds before it goes, whichever of
//! its disks they are on, and whichever other fails.

use super::{
    WalLatencyGuard, create_wal_disk, host_index_for_addr, lose_writer_with_a_tail, take_wal_cell,
};
use crate::{Bound, Kept, connect, daemon_on, hosts_keeping, kill_down, manager};
use bucket_cell::faults::Odds;
use bucket_cell::layout::CellId;
use cladefs::cladefsd::control::proto::{
    DiskPlacementMode, ListDisksRequest, SetDiskGovernanceRequest,
};
use std::collections::BTreeMap;
use std::time::Duration;

/// What becomes of one of a backup's two disks, by its number, once the writer is lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Out {
    Neither,
    /// It fails every call.
    Dead(usize),
    /// Its operator has it take no more writes: what it holds is there to be read.
    ReadOnly(usize),
    /// It has no room for more than it holds, though it takes writes.
    Full(usize),
}

/// A backup host of two disks holds on disk `replica_on` the only copy of what a guest was
/// answered, its writer lost for good, and one of its disks is `out`: it drains, and another host
/// then has each commit, the backup gone with its disks.
async fn a_backup_drains_with_a_disk_out(replica_on: usize, out: Out) {
    const HOSTS: u8 = 3;
    let _latency = WalLatencyGuard::nvme();
    let (bucket, faults) = crate::world();
    faults.set(Odds::NONE);
    let kept = Kept { extra_rw_disks: 1, ..Kept::peer_wal(HOSTS) };
    let (nodes, roots) = hosts_keeping(HOSTS, &bucket, kept);
    for (node, root) in nodes.iter().zip(&roots) {
        for disk in ["disk0", "disk1"] {
            host_fs::mount(node.id(), &root.join(disk));
        }
    }
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    super::lost::all_serve(&mgr, HOSTS).await;

    // Less room on the other disk, so that a replica goes to this one.
    const CAP: u64 = 64 << 20;
    let other = format!("disk-{}", 1 - replica_on);
    mgr.spawn(async move {
        for host in 2..=HOSTS {
            let mut client = connect(host).await;
            let governed = SetDiskGovernanceRequest {
                id: other.clone(),
                cap_bytes: Some(CAP),
                ..Default::default()
            };
            client.set_disk_governance(governed).await.unwrap();
            let bound = Bound::new(Duration::from_secs(10));
            loop {
                let disks = client.list_disks(ListDisksRequest {}).await.unwrap().into_inner();
                let disk = disks.disks.iter().find(|disk| disk.id == other).unwrap();
                if disk.allowance_bytes <= CAP {
                    break;
                }
                assert!(!bound.passed(), "SETUP: the disk isn't governed, {bound}: {disk:?}");
                madsim::time::sleep(Duration::from_millis(50)).await;
            }
        }
    })
    .await
    .unwrap();

    let cell = create_wal_disk(&mgr).await;
    let (expected, attached) = lose_writer_with_a_tail(&nodes, &bucket, &faults, cell).await;
    let backup = host_index_for_addr(&attached.addr, HOSTS);
    let third = 5 - backup;
    let (node, root) = (&nodes[usize::from(backup) - 1], &roots[usize::from(backup) - 1]);
    let held = |disk: usize| {
        let replicas = root.join(format!("disk{disk}/peer-wal"));
        let replicas = replicas.strip_prefix("/").unwrap().to_owned();
        host_fs::walk_disk(node.id()).keys().filter(|path| path.starts_with(&replicas)).count() > 1
    };
    assert!(held(replica_on) && !held(1 - replica_on), "SETUP: the replica is on the other disk");

    match out {
        Out::Neither => {}
        Out::Dead(disk) => {
            host_fs::faults::kill_disk(node.id(), &root.join(format!("disk{disk}")));
        }
        Out::ReadOnly(disk) | Out::Full(disk) => {
            let read_only = matches!(out, Out::ReadOnly(_));
            let governed = SetDiskGovernanceRequest {
                id: format!("disk-{disk}"),
                placement: read_only.then_some(DiskPlacementMode::DiskPlacementReadOnly.into()),
                cap_bytes: (!read_only).then_some(4 << 10),
                ..Default::default()
            };
            let governing =
                async move { connect(backup).await.set_disk_governance(governed).await.map(drop) };
            mgr.spawn(governing).await.unwrap().unwrap();
        }
    }
    // Time for the daemon to find its disk out.
    madsim::time::sleep(Duration::from_secs(10)).await;
    let id = node.id();
    // The daemon's own deadline counts what BUGGIFY holds too, so it is a long one.
    let drain = async move { daemon_on(id).unwrap().drain(Duration::from_secs(600)).await };
    let bound = Bound::new(Duration::from_secs(30));
    let drained = node.spawn(drain).await.unwrap().map_err(|left| left.to_string());
    let slow = bound.passed().then(|| bound.to_string());

    // The pod ends, whether it drained or not, and its disks with it.
    kill_down(id).await;
    host_fs::lose(id);
    let taken = mgr.spawn(async move { take_wal_cell(third, cell, 20, false).await }).await;
    let count = expected.len();
    let lacks = match taken.unwrap() {
        Ok(()) => super::lost::unread(&nodes[usize::from(third) - 1], cell, expected).await,
        Err(status) => vec![(0, format!("not taken: {}", status.message()))],
    };
    eprintln!("OUTCOME replica on {replica_on}, {out:?}: drained {drained:?}, lacks {lacks:?}");
    assert!(
        drained.is_ok() && slow.is_none() && lacks.is_empty(),
        "host {backup}, its disks {out:?} and the replica on disk {replica_on}, drained \
         {drained:?}, slow: {slow:?}; of the {count} commits answered, host {third} then lacks {lacks:?}"
    );
}

#[madsim::test]
async fn a_backup_drains_a_replica_on_its_second_disk_with_its_first_dead() {
    a_backup_drains_with_a_disk_out(1, Out::Dead(0)).await;
}

/// A control of the one above: the dead disk is the one that has nothing to do with the drain.
#[madsim::test]
async fn a_backup_drains_a_replica_on_its_first_disk_with_its_second_dead() {
    a_backup_drains_with_a_disk_out(0, Out::Dead(1)).await;
}

/// A control of the one above it: no disk is dead.
#[madsim::test]
async fn a_backup_drains_a_replica_on_its_second_disk() {
    a_backup_drains_with_a_disk_out(1, Out::Neither).await;
}

/// The disk that holds the replica is read, and takes nothing that the drain would write.
#[madsim::test]
async fn a_backup_drains_a_replica_on_a_disk_made_read_only() {
    a_backup_drains_with_a_disk_out(1, Out::ReadOnly(1)).await;
}

/// The disk that holds the replica has room for nothing else.
#[madsim::test]
async fn a_backup_drains_a_replica_on_a_full_disk() {
    a_backup_drains_with_a_disk_out(1, Out::Full(1)).await;
}
