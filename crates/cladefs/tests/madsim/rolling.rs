// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Hosts that are pods of a Kubernetes Deployment (`docs/operating.md`): each is new, its disk
//! empty and its incarnation its own, takes over all that an older one runs, and is told to stop
//! in its turn. So one VM's cells pass from host to host for as long as they live, and nothing of
//! them may be left behind on a host that goes: its drain must be clean, and its disk goes with
//! it.

use super::post_copy::{
    abort_of, export_ram, final_cell_path, host_incarnation, left, made_cell, placing_quiesced,
    receive_ram, received, rehoming, serving,
};
use super::*;
use bucket_cell::faults::Odds;
use cladefs::cladefsd::control::proto::{
    CellHandover, CellKind, FsyncLevel, QuiesceCellHandoverRequest, QuiesceCellHandoverResponse,
    ReceiveCellHandoverRequest, StartCellHandoverRequest,
};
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
    /// The sequences of its extents, written on each host it was on.
    written: Vec<u64>,
}

/// The fencing token of the placement on `host`, the VM manager's.
fn token(host: u8) -> u64 {
    u64::from(host) * 10
}

/// The VM's guest at a disk of its own, on one host: writing until it is paused.
struct Guest {
    pause: futures::channel::oneshot::Sender<()>,
    writing: madsim::task::JoinHandle<Paused>,
}

impl Guest {
    async fn paused(self) -> Paused {
        self.pause.send(()).unwrap();
        self.writing.await.unwrap()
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
        let g = guest().await;
        // Refused, to be asked again, while the disk's backup peer can't be reached.
        assert!(super::wal::open_cell_retrying(&g, cell).await, "host {host}: {cell} never opens");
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
    Guest { pause, writing }
}

/// Starts the move of a disk by `plan` at its source, `from`: what to have the target receive. A
/// disk closed a moment ago may have its host write its record yet, clearing its backup peer, on
/// which a start fails as if another writer had taken the cell (board 19987): nothing is reserved,
/// and the manager asks again.
async fn started(
    manager: &NodeHandle,
    from: u8,
    plan: &CellHandover,
) -> ReceiveCellHandoverRequest {
    for _ in 0..10 {
        let request = StartCellHandoverRequest { plan: Some(plan.clone()) };
        let starting = async move { connect(from).await.start_cell_handover(request).await };
        match manager.spawn(starting).await.unwrap() {
            Ok(started) => {
                let digests = started.into_inner().digests;
                let (plan, peer) = (Some(plan.clone()), peer(from).to_string());
                return ReceiveCellHandoverRequest { plan, peer, digests };
            }
            Err(err) => {
                assert!(err.message().contains("another writer took the cell"), "{err}");
            }
        }
    }
    panic!("the move never started");
}

/// Moves the VM, its `guests` running, from host `from` to the next, a new one, where they go on:
/// each disk by a hand-over of its own, all at the same time. The manager may call a first try off,
/// and the target may crash as it receives: it asks again until the move is done.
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
            false => placing_quiesced(from, disk.cell, (token(from), token(to)), &barrier),
        });
        disks.push(disk);
    }
    let exported = export_ram(source, memory).await;

    if madsim::rand::thread_rng().gen_bool(0.25) {
        join_all(plans.iter().map(|plan| async move {
            let trying = CellHandover { secret: vec![from + 100; 32], ..plan.clone() };
            started(manager, from, &trying).await;
            abort_of(manager, &trying, from).await.unwrap();
        }))
        .await;
    }
    let starting = plans.iter().map(|plan| started(manager, from, plan));
    let receiving = join_all(starting).await;
    if madsim::rand::thread_rng().gen_bool(0.5) {
        // Cut short, each, or done and its reply lost: asked again either way.
        let after = madsim::rand::thread_rng().gen_range(0..200_000);
        let asking = receiving.iter().map(|receive| received(manager, receive, to));
        let _ = madsim::time::timeout(Duration::from_micros(after), join_all(asking)).await;
        restart_host(target.id()).await;
        // Its old handle spawns on the incarnation that is gone.
        *target = madsim::runtime::Handle::current().get_node(target.id()).unwrap();
    }
    for installed in join_all(receiving.iter().map(|receive| received(manager, receive, to))).await
    {
        installed.unwrap();
    }
    receive_ram(target, from, memory, &exported.1).await;
    // Every disk's guest goes on: one that stayed away would leave the disk's last backup peer its
    // replica, which may be the source (board 19969).
    let mut guests = Vec::new();
    for disk in disks {
        guests.push(resumed(target, to, disk).await);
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
    let (mut nodes, roots) = hosts_keeping(HOSTS, &bucket, Kept::ephemeral(HOSTS));
    let manager = manager();
    let mut guests = Vec::new();
    let mut persistent = Vec::new();
    for (tag, level) in [(1, FsyncLevel::Ordered), (2, FsyncLevel::Wal)] {
        let cell = made_cell(&manager, CellKind::Disk, level).await;
        persistent.push(cell);
        let disk = Disk { cell, ephemeral: false, tag, written: Vec::new() };
        guests.push(resumed(&nodes[0], 1, disk).await);
    }
    let (_, cell) = fork_ephemeral(&nodes[0], &manager).await.unwrap();
    let disk = Disk { cell, ephemeral: true, tag: 3, written: Vec::new() };
    guests.push(resumed(&nodes[0], 1, disk).await);

    for host in 1..HOSTS {
        guests = moved(&mut nodes, &manager, host, guests).await;
        let node = &nodes[usize::from(host) - 1];
        for &cell in &persistent {
            let left = final_cell_path(&roots[usize::from(host) - 1], cell);
            let left = node.spawn(async move { host_fs::aio::exists(&left).await.unwrap() });
            assert!(!left.await.unwrap(), "host {host} kept its copy of {cell}");
        }
        stopped(node, host).await;
    }
    // Reopened, each disk has all that its guests were told is committed, on every host.
    let last = &nodes[usize::from(HOSTS) - 1];
    for guest in guests {
        let disk = guest.paused().await.disk;
        assert!(disk.written.len() >= usize::from(HOSTS), "{:?}", disk.written);
        resumed(last, HOSTS, disk).await.paused().await;
    }
}
