// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Hosts that are pods of a Kubernetes Deployment (`docs/operating.md`): each is new, its disk
//! empty and its incarnation its own, takes over all that an older one runs, and is told to stop
//! in its turn. So one VM's cells pass from host to host for as long as they live, and nothing of
//! them may be left behind on a host that goes: its drain must be clean, and its disk goes with
//! it.

use super::post_copy::{
    export_ram, final_cell_path, finish_vm, host_incarnation, receive_ram, serving,
};
use super::*;
use bucket_cell::faults::Odds;
use bucket_cell::layout::CellId;
use cladefs::cladefsd::control::proto::{
    AbortCellHandoverRequest, CellHandover, CellKind, FinishHostMigrationRequest,
    FinishVmMigrationRequest, FsyncLevel, HandoverCell, QuiesceCellHandoverRequest,
    ReceiveCellHandoverRequest, StartCellHandoverRequest,
};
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

async fn made(manager: &NodeHandle, level: FsyncLevel) -> u64 {
    let request = CreateCellRequest {
        token: Some(token(1)),
        capacity: 64 << 20,
        kind: CellKind::Disk as i32,
        fsync: level as i32,
        ..Default::default()
    };
    let create = async move { connect(1).await.create_cell(request).await.unwrap().into_inner() };
    manager.spawn(create).await.unwrap().cell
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
    /// What the plan of the move says of its last writer.
    committed: u64,
    writer_epoch: u64,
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
        let (mut committed, mut writer_epoch) = (0, 0);
        if !disk.ephemeral {
            let source_token = token(host);
            let request = QuiesceCellHandoverRequest { tenant: 0, cell, source_token };
            let quiesced = connect(host).await.quiesce_cell_handover(request).await;
            let quiesced = quiesced.unwrap().into_inner();
            (committed, writer_epoch) = (quiesced.committed, quiesced.writer_epoch);
        }
        g.close();
        Paused { disk, committed, writer_epoch }
    });
    begun.await.unwrap();
    Guest { pause, writing }
}

/// Starts the move `plan` at its source, `from`, the VM's RAM exported as `transfer`: its cells'
/// digests. A disk closed a moment ago may have its host write its record yet, clearing its backup
/// peer, on which a start fails as if another writer had taken the cell (board 19987): the manager
/// calls it off and starts it again.
async fn started(from: u8, plan: &CellHandover, transfer: &[u8]) -> Vec<Vec<u8>> {
    for _ in 0..10 {
        let request =
            StartCellHandoverRequest { plan: Some(plan.clone()), transfer: transfer.to_vec() };
        match connect(from).await.start_cell_handover(request).await {
            Ok(started) => return started.into_inner().digests,
            Err(err) => {
                assert!(err.message().contains("another writer took the cell"), "{err}");
                abort(from, plan.clone()).await;
            }
        }
    }
    panic!("the move never started");
}

async fn abort(from: u8, plan: CellHandover) {
    let request = AbortCellHandoverRequest { plan: Some(plan) };
    connect(from).await.abort_cell_handover(request).await.unwrap();
}

/// Moves the VM, its `guests` running, from host `from` to the next, a new one, where they go on.
/// The manager may call a first try off, and the target may crash as it receives: it asks again
/// until the move is done.
async fn moved(
    nodes: &mut [NodeHandle],
    manager: &NodeHandle,
    bucket: &ObjectBucket,
    from: u8,
    guests: Vec<Guest>,
) -> Vec<Guest> {
    let to = from + 1;
    let [source, target] = &mut nodes[usize::from(from) - 1..usize::from(to)] else {
        unreachable!("two hosts, one after the other")
    };
    let (source_incarnation, target_incarnation) =
        (host_incarnation(source).await, host_incarnation(target).await);
    let mut cells = Vec::new();
    let mut disks = Vec::new();
    for guest in guests {
        let Paused { disk, committed, writer_epoch } = guest.paused().await;
        cells.push(if disk.ephemeral {
            HandoverCell {
                cell: disk.cell,
                source_incarnation,
                target_incarnation,
                ..Default::default()
            }
        } else {
            HandoverCell {
                cell: disk.cell,
                source_token: token(from),
                target_token: token(to),
                committed,
                writer_epoch,
                ..Default::default()
            }
        });
        disks.push(disk);
    }
    cells.sort_by_key(|cell| cell.cell);
    // A disk whose backup peer is the target opens nowhere once that has crashed, though the hand-over
    // brings all its commits (board 19969).
    let mut target_backs = false;
    for disk in disks.iter().filter(|disk| !disk.ephemeral) {
        let head = bucket_cell::head::get(bucket, CellId { tenant: 0, id: disk.cell })
            .await
            .unwrap()
            .unwrap();
        target_backs |= head.wal_peer.is_some_and(|backup| backup.addr == peer(to).to_string());
    }
    let memory = u64::MAX - u64::from(from);
    let transfer = export_ram(source, memory).await;
    let plan =
        CellHandover { source_memory_cell: memory, tenant: 0, secret: vec![from; 32], cells };

    let called_off = madsim::rand::thread_rng().gen_bool(0.25);
    let crash_after = madsim::rand::thread_rng()
        .gen_bool(if target_backs { 0.0 } else { 0.5 })
        .then(|| Duration::from_micros(madsim::rand::thread_rng().gen_range(0..200_000)));
    if called_off {
        let mut plan = CellHandover { source_memory_cell: 0, ..plan.clone() };
        plan.secret.fill(from + 100);
        let trying = async move {
            started(from, &plan, &[]).await;
            abort(from, plan).await;
        };
        manager.spawn(trying).await.unwrap();
    }
    let (starting, ticket) = (plan.clone(), transfer.clone());
    let starting = async move { started(from, &starting, &ticket).await };
    let digests = manager.spawn(starting).await.unwrap();
    let receive = ReceiveCellHandoverRequest {
        plan: Some(plan.clone()),
        peer: peer(from).to_string(),
        digests,
    };
    if let Some(after) = crash_after {
        let receive = receive.clone();
        // Cut short, or done and its reply lost: asked again either way.
        let receiving = async move { connect(to).await.receive_cell_handover(receive).await };
        let _ = madsim::time::timeout(after, manager.spawn(receiving)).await;
        restart_host(target.id()).await;
        // Its old handle spawns on the incarnation that is gone.
        *target = madsim::runtime::Handle::current().get_node(target.id()).unwrap();
    }
    let receiving = async move {
        let received = connect(to).await.receive_cell_handover(receive).await;
        received.unwrap().into_inner().receipt
    };
    let receipt = manager.spawn(receiving).await.unwrap();
    let (_running, receiver) = receive_ram(target, from, memory, &transfer).await;
    // Every disk's guest goes on: one that stayed away would leave the disk's last backup peer its
    // replica, which may be the source (board 19969).
    let mut guests = Vec::new();
    for disk in disks {
        guests.push(resumed(target, to, disk).await);
    }
    let transfers = vec![transfer.clone()];
    let finish = FinishVmMigrationRequest {
        plan: Some(plan),
        transfer,
        receiver,
        receipt,
        peer: peer(to).to_string(),
    };
    let finishing = async move {
        finish_vm(from, finish).await;
        let sealed = FinishHostMigrationRequest { transfers };
        connect(from).await.finish_host_migration(sealed).await.unwrap();
    };
    manager.spawn(finishing).await.unwrap();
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
        let cell = made(&manager, level).await;
        persistent.push(cell);
        let disk = Disk { cell, ephemeral: false, tag, written: Vec::new() };
        guests.push(resumed(&nodes[0], 1, disk).await);
    }
    let (_, cell) = fork_ephemeral(&nodes[0], &manager).await.unwrap();
    let disk = Disk { cell, ephemeral: true, tag: 3, written: Vec::new() };
    guests.push(resumed(&nodes[0], 1, disk).await);

    for host in 1..HOSTS {
        guests = moved(&mut nodes, &manager, &bucket, host, guests).await;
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
