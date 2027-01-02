// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Hosts that are pods of a Kubernetes Deployment (`docs/operating.md`): each is new, its disk
//! empty and its incarnation its own, takes over all that an older one runs, and is told to stop
//! in its turn. So one VM's cells pass from host to host for as long as they live, and nothing of
//! them may be left behind on a host that goes: its drain must be clean, and its disk goes with
//! it.

use super::post_copy::{
    abort_of, arm, export_ram, host_incarnation, left, made_cell, offering, placing, receive_ram,
    received, rehoming, serving,
};
use super::sim::cluster::dirs_of;
use super::wal::opened;
use super::*;
use bucket_cell::faults::Odds;
use cladefs::cladefsd::control::proto::{
    CellHandover, CellKind, FsyncLevel, QuiesceCellHandoverRequest, QuiesceCellHandoverResponse,
    ReceiveCellHandoverRequest,
};
use cladefs::cladefsd::migration::TargetFault;
use futures::future::join_all;
use madsim::rand::Rng as _;
use madsim::runtime::NodeHandle;

/// The hosts, one after another, that the VM runs on.
const HOSTS: u8 = 5;

/// A disk of the VM's, and all that its guest was told is committed.
struct Disk {
    cell: u64,
    ephemeral: bool,
    /// The tag of its blocks ([`block_of`]).
    tag: u64,
    /// The sequences of its extents, written on each host its guest ran on.
    written: Vec<u64>,
    /// The hosts that its guest ran on.
    ran_on: usize,
}

/// The fencing token of the placement on `host`, the VM manager's.
fn token(host: u8) -> u64 {
    u64::from(host) * 10
}

/// The VM's guest at a disk of its own, on one host.
enum Guest {
    /// Writing until it is paused.
    Running {
        pause: futures::channel::oneshot::Sender<()>,
        writing: madsim::task::JoinHandle<Paused>,
    },
    /// It stays away: nobody opens the disk on this host.
    Away(Disk),
}

impl Guest {
    async fn paused(self) -> Paused {
        match self {
            Self::Running { pause, writing } => {
                pause.send(()).unwrap();
                writing.await.unwrap()
            }
            // Closed long since: its plan names no last commit.
            Self::Away(disk) => Paused { disk, barrier: QuiesceCellHandoverResponse::default() },
        }
    }
}

/// A disk whose guest is paused for a move, and closed.
struct Paused {
    disk: Disk,
    /// What the plan of its move says of its last writer.
    barrier: QuiesceCellHandoverResponse,
}

/// Runs the VM's guest at `disk` on `host`: it finds all that it ever committed, then commits more
/// for as long as it runs.
async fn resumed(node: &NodeHandle, host: u8, mut disk: Disk) -> Guest {
    let (pause, mut paused) = futures::channel::oneshot::channel();
    let (began, begun) = futures::channel::oneshot::channel();
    let writing = node.spawn(async move {
        let (cell, tag) = (disk.cell, disk.tag);
        disk.ran_on += 1;
        let g = guest().await;
        opened(|| g.open_cell(cladefs::CellId { tenant: 0, id: cell })).await;
        for &sequence in &disk.written {
            let read = g.read(cladefs::ExtentId { cell, sequence }, 0, 4096).await.unwrap();
            assert!(read == block_of(tag, sequence), "host {host}: {cell}/{sequence} differs");
        }
        let mut began = Some(began);
        loop {
            let sequence = g.next_sequence().await.unwrap();
            let extent = cladefs::ExtentId { cell, sequence };
            g.write(extent, 0, &block_of(tag, sequence)).await.unwrap();
            g.commit(cladefs::Commit::Ordered).await.unwrap();
            disk.written.push(sequence);
            if let Some(began) = began.take() {
                began.send(()).unwrap();
            }
            if paused.try_recv().unwrap().is_some() {
                break;
            }
            madsim::time::sleep(Duration::from_millis(100)).await;
        }
        let mut barrier = QuiesceCellHandoverResponse::default();
        if !disk.ephemeral {
            let source_token = token(host);
            let request = QuiesceCellHandoverRequest { tenant: 0, cell, source_token };
            let quiesced = connect(host).await.quiesce_cell_handover(request).await;
            barrier = quiesced.unwrap().into_inner();
        }
        g.close();
        Paused { disk, barrier }
    });
    begun.await.unwrap();
    Guest::Running { pause, writing }
}

/// Has host `to` receive the disk that `plan` moves from host `from`, by `offered`, and returns the
/// plan that moved it. The disk's source, having closed it a moment ago, may write its record yet, to
/// take its backup peer out of it, which ends the offer though nobody took the disk (board 19987):
/// the manager then aborts the plan, which finds the disk at its source, and moves it by a fresh one.
async fn arrived(
    manager: &NodeHandle,
    (from, to): (u8, u8),
    plan: &CellHandover,
    mut offered: ReceiveCellHandoverRequest,
) -> CellHandover {
    use cladefs::cladefsd::control::errno;
    let mut plan = plan.clone();
    for again in 1.. {
        let Err(err) = received(manager, &offered, to).await else { return plan };
        assert_eq!(errno(&err), Some(cladefs::Errno::ESTALE), "{err}");
        assert!(again < 10, "no offer of the disk lasted until its move");
        abort_of(manager, &plan, from).await.unwrap();
        plan.secret = vec![from + 100 + 10 * again; 32];
        offered = offering(manager, &plan, from).await;
    }
    unreachable!("the loop has no end")
}

/// Moves the VM, its `guests` running, from host `from` to the next, a new one, where they go on, but
/// for one that stays away now and then: that disk's last commits are the hosts' to upload, whose
/// drains wait for it, and its last backup peer, which may be the source, is let go of. Each disk
/// moves by a hand-over of its own, all at the same time. The manager may call a first try off, and
/// the target may crash as it receives: it asks again until the move is done.
async fn moved(
    nodes: &mut [NodeHandle],
    manager: &NodeHandle,
    from: u8,
    guests: Vec<Guest>,
) -> Vec<Guest> {
    let to = from + 1;
    let [source, target] = &mut nodes[usize::from(from) - 1..usize::from(to)] else {
        unreachable!("two hosts, one after the other")
    };
    let incarnations = (host_incarnation(source).await, host_incarnation(target).await);
    let memory = u64::MAX - u64::from(from);
    let (mut plans, mut disks) = (Vec::new(), Vec::new());
    for guest in guests {
        let Paused { disk, barrier } = guest.paused().await;
        plans.push(match disk.ephemeral {
            true => rehoming(from, disk.cell, incarnations),
            false => placing(from, disk.cell, (token(from), token(to)), &barrier),
        });
        disks.push(disk);
    }
    let exported = export_ram(source, memory).await;

    if madsim::rand::thread_rng().gen_bool(0.25) {
        join_all(plans.iter().map(|plan| async move {
            let trying = CellHandover { secret: vec![from + 100; 32], ..plan.clone() };
            offering(manager, &trying, from).await;
            abort_of(manager, &trying, from).await.unwrap();
        }))
        .await;
    }
    let starting = plans.iter().map(|plan| offering(manager, plan, from));
    let mut offered = join_all(starting).await;
    if madsim::rand::thread_rng().gen_bool(0.5) {
        // The target dies as it receives the disks, none moved yet: what it had of them is gone, and
        // they are their source's still. A plan of a persistent one is good for the target started
        // again; an ephemeral one's names the one before.
        let after = madsim::rand::thread_rng().gen_range(0..200_000);
        arm(target, Some(TargetFault::BeforeMoves)).await;
        let asking = offered.iter().map(|offered| received(manager, offered, to));
        let _ = madsim::time::timeout(Duration::from_micros(after), join_all(asking)).await;
        restart_host(target.id()).await;
        // Its old handle spawns on the incarnation that is gone.
        *target = madsim::runtime::Handle::current().get_node(target.id()).unwrap();
        let new_target_inc = host_incarnation(target).await;
        for ((disk, plan), off) in disks.iter().zip(&mut plans).zip(&mut offered) {
            if disk.ephemeral {
                abort_of(manager, plan, from).await.unwrap();
                plan.cells[0].target_incarnation = new_target_inc;
                plan.secret = vec![from + 200; 32];
                *off = offering(manager, plan, from).await;
            }
        }
    }
    let arriving = plans.iter().zip(offered);
    let arriving = arriving.map(|(plan, offered)| arrived(manager, (from, to), plan, offered));
    let plans = join_all(arriving).await;
    receive_ram(target, from, memory, &exported.1).await;
    let mut guests = Vec::new();
    for disk in disks {
        guests.push(match madsim::rand::thread_rng().gen_bool(0.3) {
            true => Guest::Away(disk),
            false => resumed(target, to, disk).await,
        });
    }
    left((&*source, from), manager, exported, plans.iter()).await;
    guests
}

/// Stops the daemon on `host`, as its pod's `SIGTERM` does, and loses its disk.
async fn stopped(node: &NodeHandle, host: u8) {
    let drained = async { serving().await.drain(Duration::from_secs(60)).await };
    let drained = node.spawn(drained).await.unwrap();
    assert!(drained.is_ok(), "host {host}'s drain left something: {drained:?}");
    fence_host(node.id()).await;
}

#[madsim::test]
async fn a_vm_outlives_every_host_of_a_rolling_deployment() {
    let (bucket, faults) = world();
    faults.set(Odds::NONE);
    let (mut nodes, _roots) = hosts_keeping(HOSTS, &bucket, Kept::ephemeral(HOSTS));
    let manager = manager();
    let mut guests = Vec::new();
    let mut cells = Vec::new();
    for (tag, level) in [(1, FsyncLevel::Ordered), (2, FsyncLevel::Wal)] {
        let cell = made_cell(&manager, CellKind::Disk, level).await;
        cells.push(cell);
        let disk = Disk { cell, ephemeral: false, tag, written: Vec::new(), ran_on: 0 };
        guests.push(resumed(&nodes[0], 1, disk).await);
    }
    let (_, cell) = fork_ephemeral(&nodes[0], &manager).await.unwrap();
    cells.push(cell);
    let disk = Disk { cell, ephemeral: true, tag: 3, written: Vec::new(), ran_on: 0 };
    guests.push(resumed(&nodes[0], 1, disk).await);

    for host in 1..HOSTS {
        guests = moved(&mut nodes, &manager, host, guests).await;
        let node = &nodes[usize::from(host) - 1];
        for &cell in &cells {
            let mut left = dirs_of(node.id(), cladefs::CellId { tenant: 0, id: cell });
            // What an earlier daemon of the host left goes with all of that one's, in the background.
            let boot =
                format!("boot-{}", base32_id::Short(daemon_on(node.id()).unwrap().boot_id()));
            left.retain(|dir| dir.iter().any(|part| *part == *boot));
            assert_eq!(left, Vec::<PathBuf>::new(), "host {host} kept its copy of {cell}");
        }
        stopped(node, host).await;
    }
    // Reopened, each disk has all that its guests were told is committed, on every host.
    let last = &nodes[usize::from(HOSTS) - 1];
    for guest in guests {
        let disk = guest.paused().await.disk;
        assert!(disk.written.len() >= disk.ran_on, "{:?}", disk.written);
        resumed(last, HOSTS, disk).await.paused().await;
    }
}
