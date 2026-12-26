// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The only stand-ins for guest RAM are the VMM's address space and the
//! userfaultfd installer. Tickets, peer RPCs, retries, read scheduling,
//! completion and bucket CAS operations are the daemon's own.

use super::*;
use bucket_cell::{
    Error,
    cell::Kind,
    faults::Odds,
    head::{
        self, Held, Taking,
        handover::{Offer, Target, Withdrawn, move_cell, withdraw},
    },
    layout::{CellId, Fsync},
};
use cladefs::{
    cladefsd::{
        Daemon,
        control::proto::{PeerEndpoint, SetScopedPeersRequest},
        post_copy::{Endpoint, Incoming, Progress},
    },
    memory_backend::GuestRegion,
};
use std::sync::atomic::{AtomicBool, Ordering};

const TENANT: u64 = 17;
const PAGE: usize = if cfg!(target_os = "macos") { 16384 } else { 4096 };
const RAM: usize = 129 * PAGE;

fn regions(base: u64) -> Vec<GuestRegion> {
    let region = |start: usize, size, pmem_id| GuestRegion {
        base_host_virt_addr: base + start as u64,
        size,
        offset: start as u64,
        page_size: PAGE,
        guest_phys_addr: Some(start as u64),
        pmem_id,
    };
    // Short final chunks in both RAM regions, then a DAX window which must
    // never be fetched, even when the guest does not fault at all.
    vec![
        region(0, 65 * PAGE, None),
        region(65 * PAGE, RAM - 65 * PAGE, None),
        region(RAM, PAGE, Some("disk".to_owned())),
    ]
}

pub(super) async fn serving() -> Arc<Daemon> {
    for _ in 0..6000 {
        if let Some(d) = current_daemon().filter(|d| d.serving()) {
            return d;
        }
        madsim::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("post-copy daemon never started")
}

fn image() -> Vec<u8> {
    (0..RAM).map(|i| if i / PAGE % 3 == 0 { 0 } else { (i ^ (i / PAGE)) as u8 }).collect()
}

fn paused(fail_once: bool) -> Endpoint {
    let bytes = image();
    let fail = AtomicBool::new(fail_once);
    Endpoint::new(
        CellId { tenant: TENANT, id: 1 },
        regions(0x200000),
        move |addr, out| {
            if fail.swap(false, Ordering::Relaxed) {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            let begin = (addr - 0x200000) as usize;
            out.copy_from_slice(&bytes[begin..begin + out.len()]);
            Ok(())
        },
        None,
    )
}

async fn receive(d: &Daemon, ticket: &[u8]) -> Result<Incoming, String> {
    Incoming::bind(d, TENANT, regions(0x500000), (peer(1).to_string(), ticket.to_vec())).await
}

fn receiver(copy: &Incoming) -> Endpoint {
    Endpoint::new(
        CellId { tenant: TENANT, id: 2 },
        regions(0x500000),
        |_, _| panic!("exported incomplete RAM"),
        Some(copy),
    )
}

fn fill(copy: &mut Incoming) {
    while let Some(read) = copy.background() {
        madsim::task::spawn(read);
    }
}

/// One write per demand fault, including one which joins an outstanding read
/// and another ahead of the sweep. Track installation separately from content
/// so skipping a zero page or installing twice also fails.
async fn drain(ticket: Vec<u8>, busy: bool) -> Vec<u8> {
    let daemon = serving().await;
    let mut wrong = regions(0x500000);
    wrong[0].guest_phys_addr = Some(123);
    let peer = peer(1).to_string();
    assert!(Incoming::bind(&daemon, TENANT, wrong, (peer.clone(), ticket.clone())).await.is_err());
    assert!(Incoming::bind(&daemon, TENANT + 1, regions(0), (peer, ticket.clone())).await.is_err());
    let mut copy = receive(&daemon, &ticket).await.unwrap();
    assert!(receive(&daemon, &ticket).await.is_err(), "ticket accepted a second receiver");
    let endpoint = receiver(&copy);
    assert_eq!(daemon.ram_exports().start(&endpoint), Err(cladefs::Errno::EBUSY));
    let waiting = endpoint.clone();
    let key = ticket.clone();
    let done = Arc::new(AtomicBool::new(false));
    let flag = done.clone();
    let wait = madsim::task::spawn(async move {
        waiting.wait(&key).await.unwrap();
        flag.store(true, Ordering::Release);
    });
    let mut dst = vec![0xcc; RAM];
    let mut installed = vec![false; RAM / PAGE];
    let regions = regions(0x500000);
    let mut store = |index: usize, start: u64, data: Vec<u8>| {
        let offset = (regions[index].offset + start) as usize;
        for page in &mut installed[offset / PAGE..(offset + data.len()) / PAGE] {
            assert!(!*page, "late install over an already writable page");
            *page = true;
        }
        dst[offset..offset + data.len()].copy_from_slice(&data);
    };
    fill(&mut copy);
    if busy {
        for (i, addr) in [(0, 0), (1, 63 * PAGE as u64)] {
            let (start, mut bytes) = copy.demand(i, addr).await.unwrap().unwrap();
            bytes[(addr - start) as usize] = 0xad;
            store(i, start, bytes);
            copy.installed(i, start);
            assert!(copy.demand(i, addr).await.unwrap().is_none());
        }
    }
    loop {
        assert!(!done.load(Ordering::Acquire), "source released before drain");
        fill(&mut copy);
        match copy.advance().unwrap() {
            Progress::Ready { index, start, bytes } => {
                store(index, start, bytes);
                copy.installed(index, start);
            }
            Progress::Pending => madsim::time::sleep(Duration::from_millis(1)).await,
            Progress::Done => break,
        }
    }
    wait.await.unwrap();
    assert!(installed.into_iter().all(|p| p));
    assert!(done.load(Ordering::Acquire));
    dst
}

#[madsim::test]
async fn untouched_ram_survives_source_removal_and_peer_churn() {
    let (bucket, gate) = world();
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let manager = manager();
    for busy in [false, true] {
        let source = madsim::runtime::Handle::current().get_node(nodes[0].id()).unwrap();
        let (endpoint, ticket) = source
            .spawn(async {
                let daemon = serving().await;
                let endpoint = paused(true);
                let ticket = daemon.ram_exports().start(&endpoint).unwrap();
                assert_eq!(daemon.ram_exports().start(&endpoint).unwrap(), ticket);
                (endpoint, ticket)
            })
            .await
            .unwrap();
        nodes[1].spawn(async { drop(serving().await) }).await.unwrap();
        // No object-store read can rescue a missing volatile page.
        if !busy {
            gate.set(Odds { fail_before: 1.0, ..Odds::NONE });
        }
        let transfer = nodes[1].spawn(drain(ticket.clone(), busy));
        // Unscoped SetPeers itself writes the bucket event log. Exercise
        // churn during the busy transfer and a full outage during the idle one.
        if busy {
            manager
                .spawn(async {
                    let mut control = connect(2).await;
                    for addresses in
                        [vec![peer(2).to_string()], vec![peer(1).to_string(), peer(2).to_string()]]
                    {
                        let peers = addresses
                            .into_iter()
                            .map(|address| PeerEndpoint {
                                address,
                                site: None,
                                zone: String::new(),
                            })
                            .collect();
                        control.set_scoped_peers(SetScopedPeersRequest { peers }).await.unwrap();
                    }
                })
                .await
                .unwrap();
        }
        let actual =
            madsim::time::timeout(Duration::from_secs(30), transfer).await.unwrap().unwrap();
        source
            .spawn(async move {
                let daemon = serving().await;
                daemon.ram_exports().end(&endpoint, &ticket).unwrap();
                daemon.ram_exports().end(&endpoint, &ticket).unwrap();
            })
            .await
            .unwrap();
        if busy {
            source
                .spawn(async {
                    serving().await.drain(Duration::from_secs(30)).await.unwrap();
                })
                .await
                .unwrap();
        }
        kill_down(nodes[0].id()).await;
        let mut expected = image();
        if busy {
            expected[0] = 0xad;
            expected[128 * PAGE] = 0xad;
        }
        assert_eq!(actual.len(), expected.len());
        assert_eq!(actual.iter().zip(&expected).position(|(a, b)| a != b), None);
        gate.set(Odds::NONE);
        if !busy {
            node_local::start(nodes[0].id());
        }
    }
}

#[madsim::test]
async fn lost_source_cannot_complete_a_partial_copy() {
    let (bucket, _) = world();
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let key = nodes[0]
        .spawn(async { serving().await.ram_exports().start(&paused(false)).unwrap() })
        .await
        .unwrap();
    let (mut copy, endpoint) = nodes[1]
        .spawn({
            let key = key.clone();
            async move {
                let d = serving().await;
                let mut copy = receive(&d, &key).await.unwrap();
                let (offset, data) = copy.demand(0, 0).await.unwrap().unwrap();
                assert_eq!(data, image()[..data.len()]);
                copy.installed(0, offset);
                let endpoint = receiver(&copy);
                (copy, endpoint)
            }
        })
        .await
        .unwrap();
    kill_down(nodes[0].id()).await;
    nodes[1]
        .spawn(async move {
            let failed =
                madsim::time::timeout(Duration::from_secs(15), copy.demand(1, 0)).await.unwrap();
            assert!(failed.is_err(), "lost RAM replaced by local data");
            drop(copy);
            assert_eq!(endpoint.wait(&key).await, Err(cladefs::Errno::EIO));
        })
        .await
        .unwrap();
}

/// A cell as its source closed and offered it, and whom it goes to.
#[derive(Clone)]
struct Member {
    cell: CellId,
    source: Held,
    offer: Offer,
    target: Target,
}

impl Member {
    fn of(cell: CellId, source: Held) -> Self {
        let offer = Offer::of(&source.head).unwrap();
        let target = Target { holder: cell.id + 1000, token: 8, copy: cell.id + 2000 };
        Self { cell, source, offer, target }
    }
}

/// A cell of each kind, from `base` on, on the simulated store: the tests of their moves alone
/// drive the bucket's protocol, with no daemon.
async fn group(bucket: &ObjectBucket, base: u64, wal: bool) -> Vec<Member> {
    let mut members = Vec::new();
    for (offset, kind) in
        [Kind::Disk, Kind::Memory, Kind::Sqlite, Kind::Disk].into_iter().enumerate()
    {
        let id = base + offset as u64;
        let cell = CellId { tenant: TENANT, id };
        let durable = wal && kind != Kind::Memory;
        assert!(bucket_cell::lifecycle::create(bucket, cell, 1).await.unwrap());
        let source = head::take(
            bucket,
            cell,
            head::read(bucket, cell).await.unwrap(),
            &Taking {
                holder: id,
                token: 7,
                copy: Some(id + 500),
                kind: Some(kind),
                level: Some(if durable { Fsync::Wal } else { Fsync::Ordered }),
                peer_wal_enabled: durable,
                ..Taking::default()
            },
        )
        .await
        .unwrap();
        members.push(Member::of(cell, source));
    }
    members
}

/// Checks that the bucket has `m`'s cell on one host, the target's if it `moved`: that one alone
/// writes it.
async fn check_placement(bucket: &ObjectBucket, m: &Member, moved: bool) {
    let before = &m.source.head;
    let h = head::get(bucket, m.cell).await.unwrap().unwrap();
    let source = bucket_cell::states::count(bucket, m.cell, (before.epoch, before.holder)).await;
    let target =
        bucket_cell::states::count(bucket, m.cell, (before.epoch + 1, m.target.holder)).await;
    let expected = if moved {
        assert!(matches!(source, Err(Error::Fenced)), "source can count {}", m.cell);
        target.unwrap();
        assert!(matches!(
            head::check_takeable(m.cell, &h, before.token, None, false),
            Err(Error::Stale)
        ));
        (before.epoch + 1, m.target.holder, m.target.token, Some(m.target.copy))
    } else {
        source.unwrap();
        assert!(matches!(target, Err(Error::Fenced)), "target can count {}", m.cell);
        (before.epoch, before.holder, before.token, before.copy)
    };
    assert_eq!((h.epoch, h.holder, h.token, h.copy), expected);
}

/// The target dies with its moves under way, some landed with their answers lost, and does them
/// again once it is back, as the source, given up on it, takes the cells back: each is on the one
/// host that both find it on, whichever was first.
#[madsim::test]
async fn a_crash_and_a_bucket_outage_leave_every_cell_on_one_host() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts(2, &bucket);
    for node in &nodes {
        node.spawn(async { drop(serving().await) }).await.unwrap();
    }
    let (mut kept, mut left) = (0, 0);
    for round in 0..4u64 {
        gate.set(Odds::NONE);
        let members = group(&bucket, 100 + round * 10, round % 2 == 1).await;
        gate.set(Odds { fail_before: 0.5, fail_after: 0.5, ..Odds::NONE });
        let target = madsim::runtime::Handle::current().get_node(nodes[1].id()).unwrap();
        let moving = target.spawn({
            let (bucket, members) = (bucket.clone(), members.clone());
            async move {
                for m in members {
                    move_cell(&*bucket, m.cell, &m.offer, m.target).await.unwrap();
                }
                std::future::pending::<()>().await;
            }
        });
        madsim::time::sleep(Duration::from_millis(200)).await;
        restart_host(nodes[1].id()).await;
        assert!(moving.await.is_err());
        gate.set(ODDS);
        for (i, m) in members.into_iter().enumerate() {
            // Those of either one first, then both at once.
            let (moves_after, withdraws_after) = [(0, 300), (300, 0), (0, 0), (0, 0)][i];
            let (moved, withdrawn) = futures::join!(
                async {
                    madsim::time::sleep(Duration::from_millis(moves_after)).await;
                    move_cell(&*bucket, m.cell, &m.offer, m.target).await
                },
                async {
                    madsim::time::sleep(Duration::from_millis(withdraws_after)).await;
                    withdraw(&*bucket, m.cell, &m.offer).await.unwrap()
                }
            );
            let moved = match moved {
                Ok(held) => {
                    assert_eq!(held.head.copy, Some(m.target.copy));
                    left += 1;
                    true
                }
                Err(Error::Stale) => {
                    kept += 1;
                    false
                }
                Err(err) => panic!("moving {}: {err}", m.cell),
            };
            assert_eq!(matches!(withdrawn, Withdrawn::Left(_)), moved, "{}", m.cell);
            check_placement(&bucket, &m, moved).await;
        }
    }
    assert!(kept > 0 && left > 0, "one side alone was ever first: {kept} kept, {left} left");
}

/// Whatever writes a cell's record ends the offers made of it: one that comes late moves nothing,
/// and a second move by the same offer moves nothing either.
#[madsim::test]
async fn any_write_of_the_record_ends_an_offer() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let members = group(&bucket, 200, true).await;
    for (i, m) in members.into_iter().enumerate() {
        let found = head::read(&*bucket, m.cell).await.unwrap();
        let held = match i {
            // Its writer's own, of what changes nothing a move needs.
            0 => head::swap(&*bucket, m.cell, &m.source, m.source.head.clone()).await.unwrap(),
            // Another writer's, even one that has the source's own directory.
            1 => {
                let taking =
                    Taking { holder: 77, token: 9, copy: m.source.head.copy, ..Taking::default() };
                head::take(&*bucket, m.cell, found, &taking).await.unwrap()
            }
            // The source's, before it opens the cell again.
            2 => match withdraw(&*bucket, m.cell, &m.offer).await.unwrap() {
                Withdrawn::Kept(held) => held,
                Withdrawn::Left(head) => panic!("{} left: {head:?}", m.cell),
            },
            // The move by it.
            _ => move_cell(&*bucket, m.cell, &m.offer, m.target).await.unwrap(),
        };
        let late = Target { copy: 9999, ..m.target };
        assert!(matches!(move_cell(&*bucket, m.cell, &m.offer, late).await, Err(Error::Stale)));
        // Ended before, it is withdrawn with no write.
        withdraw(&*bucket, m.cell, &m.offer).await.unwrap();
        let after = head::get(&*bucket, m.cell).await.unwrap().unwrap();
        assert_eq!((after.swaps, after.copy), (held.head.swaps, held.head.copy));
        // One made anew moves it.
        let again = Member::of(m.cell, held);
        let again = Member { target: Target { token: 10, copy: 8888, ..again.target }, ..again };
        move_cell(&*bucket, m.cell, &again.offer, again.target).await.unwrap();
        check_placement(&bucket, &again, true).await;
    }
}

/// A retry after losing the receiver cannot steal its binding or let a
/// delayed abort of that attempt revoke the new export.
#[madsim::test]
async fn a_restarted_destination_needs_a_fresh_ticket() {
    let (bucket, _) = world();
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let (source, key) = nodes[0]
        .spawn(async {
            let source = paused(false);
            let key = serving().await.ram_exports().start(&source).unwrap();
            (source, key)
        })
        .await
        .unwrap();
    let (bound, started) = futures::channel::oneshot::channel();
    let stopped = nodes[1].spawn({
        let key = key.clone();
        async move {
            let daemon = serving().await;
            let mut copy = receive(&daemon, &key).await.unwrap();
            fill(&mut copy);
            let (start, _) = copy.demand(0, 0).await.unwrap().unwrap();
            copy.installed(0, start);
            bound.send(()).unwrap();
            std::future::pending::<()>().await;
            drop(copy);
        }
    });
    started.await.unwrap();
    restart_host(nodes[1].id()).await;
    assert!(stopped.await.is_err());
    let restarted = madsim::runtime::Handle::current().get_node(nodes[1].id()).unwrap();
    restarted
        .spawn({
            let key = key.clone();
            async move {
                let daemon = serving().await;
                assert!(receive(&daemon, &key).await.is_err());
            }
        })
        .await
        .unwrap();
    let fresh = nodes[0]
        .spawn({
            let key = key.clone();
            async move {
                let daemon = serving().await;
                let exports = daemon.ram_exports();
                loop {
                    match exports.end(&source, &key) {
                        Ok(()) => break,
                        Err(cladefs::Errno::EBUSY) => {
                            madsim::time::sleep(Duration::from_millis(1)).await
                        }
                        Err(err) => panic!("revocation failed: {err:?}"),
                    }
                }
                let fresh = exports.start(&source).unwrap();
                assert_ne!(fresh, key);
                assert_eq!(exports.end(&source, &key), Err(cladefs::Errno::ESTALE));
                fresh
            }
        })
        .await
        .unwrap();
    let bytes = restarted
        .spawn(async move {
            let daemon = serving().await;
            assert!(receive(&daemon, &key).await.is_err());
            drain(fresh, false).await
        })
        .await
        .unwrap();
    assert!(bytes == image(), "post-abort retry corrupted RAM");
}

/// Pair the existing ephemeral disk hand-over with RAM post-copy. The disk
/// inherits one immutable extent from a bucket version, then gains local
/// writes both before and after pre-copy starts. Do not read any of them on
/// the destination until the source has disappeared.
#[madsim::test]
async fn a_fork_and_its_local_tail_outlive_the_same_source_as_ram() {
    use cladefs::cladefsd::control::proto::HandOverEphemeralCellRequest;

    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let manager = manager();
    let (parent, child) = fork_ephemeral(&nodes[0], &manager).await.unwrap();
    let cell = cladefs::CellId { tenant: 0, id: child };
    let write = |sequence| {
        nodes[0].spawn(async move {
            let g = guest().await;
            assert_eq!(g.open_cell(cell).await.unwrap(), child);
            let extent = cladefs::ExtentId { cell: child, sequence };
            g.write(extent, 0, &block_of(7, sequence)).await.unwrap();
            g.commit(cladefs::Commit::Uploaded).await.unwrap();
            g.close();
        })
    };
    write(1).await.unwrap();
    manager.spawn(async move { migrating(1, 2, child).await.unwrap() }).await.unwrap();
    write(2).await.unwrap();
    let (source, key) = nodes[0]
        .spawn(async {
            let source = paused(false);
            let key = serving().await.ram_exports().start(&source).unwrap();
            (source, key)
        })
        .await
        .unwrap();
    manager
        .spawn(async move {
            calling(1, || async move {
                connect(1)
                    .await
                    .hand_over_ephemeral_cell(HandOverEphemeralCellRequest {
                        tenant: 0,
                        cell: child,
                    })
                    .await
            })
            .await
            .unwrap();
        })
        .await
        .unwrap();
    let bytes = nodes[1].spawn(drain(key.clone(), false)).await.unwrap();
    nodes[0]
        .spawn(async move {
            serving().await.ram_exports().end(&source, &key).unwrap();
        })
        .await
        .unwrap();
    kill_down(nodes[0].id()).await;
    assert!(bytes == image(), "cold RAM changed");
    nodes[1]
        .spawn(async move {
            let g = guest().await;
            assert_eq!(g.open_cell(cell).await.unwrap(), child);
            for (id, tag, sequence) in [(parent, 99, 1), (child, 7, 1), (child, 7, 2)] {
                let extent = cladefs::ExtentId { cell: id, sequence };
                let data = g.read(extent, 0, 4096).await.unwrap();
                assert!(data == block_of(tag, sequence), "wrong extent {id}/{sequence}");
            }
            g.close();
        })
        .await
        .unwrap();
}

use cladefs::cladefsd::control::proto::{
    CellHandover, CellKind, FsyncLevel, HandoverCell, QuiesceCellHandoverRequest,
    QuiesceCellHandoverResponse, ReceiveCellHandoverRequest, ReceiveCellHandoverResponse,
    StartCellHandoverRequest,
};

/// Host 1 closes the cells of `plan` and offers them: what host 2 is asked for, to move them.
async fn start(plan: CellHandover, transfer: Vec<u8>) -> ReceiveCellHandoverRequest {
    start_at(1, plan, transfer).await
}

/// [`start`], of cells on `host`.
pub(super) async fn start_at(
    host: u8,
    plan: CellHandover,
    transfer: Vec<u8>,
) -> ReceiveCellHandoverRequest {
    let start = StartCellHandoverRequest { plan: Some(plan.clone()), transfer };
    let started = connect(host).await.start_cell_handover(start).await.unwrap().into_inner();
    ReceiveCellHandoverRequest {
        plan: Some(plan),
        peer: peer(host).to_string(),
        digests: started.digests,
        offers: started.offers,
    }
}

/// What a host answered of the cells it received.
#[derive(Debug)]
pub(super) struct Received {
    answer: ReceiveCellHandoverResponse,
    /// It was asked once: of more, the last found the cells staged, and counts none of their bytes.
    at_once: bool,
}

/// Has host 2 receive the cells of `offered`, asked again, as a manager does, while it fails by a
/// moment's trouble with nothing moved.
async fn receive_cells(offered: ReceiveCellHandoverRequest) -> Result<Received, tonic::Status> {
    receive_cells_at(2, offered).await
}

/// [`receive_cells`], by `host`.
pub(super) async fn receive_cells_at(
    host: u8,
    offered: ReceiveCellHandoverRequest,
) -> Result<Received, tonic::Status> {
    let mut at_once = true;
    loop {
        match connect(host).await.receive_cell_handover(offered.clone()).await {
            Err(status) if status.message().contains("buggify: failed") => at_once = false,
            answered => {
                return answered.map(|answer| Received { answer: answer.into_inner(), at_once });
            }
        }
    }
}

pub(super) async fn made_cell(
    mgr: &madsim::runtime::NodeHandle,
    kind: CellKind,
    level: FsyncLevel,
) -> u64 {
    mgr.spawn(async move {
        let mut client = connect(1).await;
        let made = client
            .create_cell(CreateCellRequest {
                token: Some(10),
                capacity: if kind == CellKind::Sqlite { sqlite::CAPACITY } else { 64 << 20 },
                kind: kind as i32,
                fsync: level as i32,
                ..Default::default()
            })
            .await
            .unwrap()
            .into_inner();
        client.sync_cell(SyncCellRequest { tenant: 0, cell: made.cell }).await.unwrap();
        made.cell
    })
    .await
    .unwrap()
}

async fn quiesce(cell: u64) -> QuiesceCellHandoverResponse {
    quiesce_at(1, 10, cell).await
}

/// Has `host` close `cell`, which has `source_token` there, for a hand-over.
pub(super) async fn quiesce_at(
    host: u8,
    source_token: u64,
    cell: u64,
) -> QuiesceCellHandoverResponse {
    let barrier = connect(host)
        .await
        .quiesce_cell_handover(QuiesceCellHandoverRequest { tenant: 0, cell, source_token })
        .await
        .unwrap()
        .into_inner();
    assert_ne!(barrier.committed, 0);
    assert_ne!(barrier.writer_epoch, 0);
    barrier
}

async fn paused_writer(
    source: &madsim::runtime::NodeHandle,
    cell: u64,
    durability: cladefs::Commit,
) -> (u64, QuiesceCellHandoverResponse) {
    source
        .spawn(async move {
            let g = guest().await;
            g.open_cell(CellId { tenant: 0, id: cell }).await.unwrap();
            let sequence = g.next_sequence().await.unwrap();
            g.write(cladefs::ExtentId { cell, sequence }, 0, &block_of(77, sequence))
                .await
                .unwrap();
            g.commit(durability).await.unwrap();
            let barrier = quiesce(cell).await;
            g.close();
            (sequence, barrier)
        })
        .await
        .unwrap()
}

#[madsim::test]
async fn a_force_dropped_tail_cannot_be_migrated_back_into_service() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    mgr.spawn(async {
        let _ = connect(1).await;
        let _ = connect(2).await;
    })
    .await
    .unwrap();
    let cell = made_cell(&mgr, CellKind::Disk, FsyncLevel::Wal).await;
    let (_, barrier) = paused_writer(&nodes[0], cell, cladefs::Commit::Ordered).await;
    let id = CellId { tenant: 0, id: cell };
    let before = head::read(&*bucket, id).await.unwrap();
    assert!(before.head().unwrap().unwrap().wal_peer.is_some());
    assert_eq!(before.head().unwrap().unwrap().epoch, barrier.writer_epoch);
    // Neither the placement's token nor the directory can tell of this takeover.
    let forced = Taking {
        holder: 41,
        token: 10,
        copy: before.head().unwrap().unwrap().copy,
        force_drop_wal: true,
        peer_wal_enabled: true,
        ..Taking::default()
    };
    let after = head::take(&*bucket, id, before, &forced).await.unwrap();
    assert_eq!(after.head.wal_peer, None);
    assert_ne!(after.head.epoch, barrier.writer_epoch);
    let plan = CellHandover {
        source_memory_cell: 0,
        tenant: 0,
        secret: vec![63; 32],
        cells: vec![HandoverCell {
            cell,
            source_token: 10,
            committed: barrier.committed,
            writer_epoch: barrier.writer_epoch,
            target_token: 12,
            ..Default::default()
        }],
    };
    mgr.spawn(async move {
        let mut client = connect(1).await;
        let result = client
            .start_cell_handover(StartCellHandoverRequest { plan: Some(plan), transfer: vec![] })
            .await;
        assert!(result.unwrap_err().message().contains("ESTALE"));
    })
    .await
    .unwrap();
    assert_eq!(head::get(&*bucket, id).await.unwrap().unwrap().swaps, after.head.swaps);
}

// An Ordered writer with every commit uploaded has no WAL attachment to
// fence a stale plan. Neither the token nor the commit changes on takeover.
#[madsim::test]
async fn handover_requires_the_quiesced_writer_even_after_upload() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    let cell = made_cell(&mgr, CellKind::Disk, FsyncLevel::Ordered).await;
    let (_, barrier) = paused_writer(&nodes[0], cell, cladefs::Commit::Uploaded).await;
    let id = CellId { tenant: 0, id: cell };
    let plan = CellHandover {
        source_memory_cell: 0,
        tenant: 0,
        secret: vec![58; 32],
        cells: vec![HandoverCell {
            cell,
            source_token: 10,
            committed: barrier.committed,
            writer_epoch: barrier.writer_epoch,
            target_token: 12,
            ..Default::default()
        }],
    };
    let mut short = plan.clone();
    short.cells[0].committed = u64::MAX;
    mgr.spawn(async move {
        let err = connect(1)
            .await
            .start_cell_handover(StartCellHandoverRequest { plan: Some(short), transfer: vec![] })
            .await
            .unwrap_err();
        assert!(err.message().contains("need quiesced commit"), "{err}");
    })
    .await
    .unwrap();
    let before = head::read(&*bucket, id).await.unwrap();
    assert_eq!(before.head().unwrap().unwrap().epoch, barrier.writer_epoch);
    let copy = before.head().unwrap().unwrap().copy;
    let other = Taking { holder: 42, token: 10, copy, ..Taking::default() };
    let after = head::take(&*bucket, id, before, &other).await.unwrap();
    assert_ne!(after.head.epoch, barrier.writer_epoch);
    mgr.spawn(async move {
        let err = connect(1)
            .await
            .start_cell_handover(StartCellHandoverRequest { plan: Some(plan), transfer: vec![] })
            .await
            .unwrap_err();
        assert!(err.message().contains("ESTALE"), "{err}");
    })
    .await
    .unwrap();
    assert_eq!(head::get(&*bucket, id).await.unwrap().unwrap().swaps, after.head.swaps);
}

// The manager owns the inventory. Three VMs share two migration slots.
// The first two completions reuse one slot while the other VM is stalled.
#[madsim::test]
async fn retire_only_after_every_peer_has_ram_and_installed_cells() {
    use cladefs::cladefsd::control::proto::{
        AbortCellHandoverRequest, FinishHostMigrationRequest, FinishVmMigrationRequest,
    };
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (mut nodes, _roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    mgr.spawn(async {
        let _ = connect(1).await;
        let _ = connect(2).await;
    })
    .await
    .unwrap();
    let mut roster = FinishHostMigrationRequest::default();
    let mut completed = Vec::new();
    let mut disks = Vec::new();
    let mut history = None;
    let mut stalled = None;
    for n in 0..=3u8 {
        // Keep one export open without a receiver until the last turn.
        let (memory, transfer) = if n == 3 {
            stalled.take().unwrap()
        } else {
            let memory = u64::MAX - u64::from(n);
            let transfer = nodes[0]
                .spawn(async move {
                    let bytes = image();
                    let vm = Endpoint::new(
                        CellId { tenant: 0, id: memory },
                        regions(0),
                        move |addr, out| {
                            let from = addr as usize;
                            out.copy_from_slice(&bytes[from..from + out.len()]);
                            Ok(())
                        },
                        None,
                    );
                    serving().await.ram_exports().start(&vm).unwrap()
                })
                .await
                .unwrap();
            if n == 0 {
                stalled = Some((memory, transfer));
                continue;
            }
            (memory, transfer)
        };
        let mut plan = CellHandover {
            source_memory_cell: memory,
            tenant: 0,
            secret: vec![n; 32],
            cells: Vec::new(),
        };
        for kind in [CellKind::Disk, CellKind::Sqlite] {
            let level = if n == 1 { FsyncLevel::Wal } else { FsyncLevel::Ordered };
            let cell = made_cell(&mgr, kind, level).await;
            let barrier = if kind == CellKind::Disk {
                let (seq, barrier) = paused_writer(&nodes[0], cell, cladefs::Commit::Ordered).await;
                disks.push((cell, seq));
                barrier
            } else if n == 1 {
                // Carry real SQLite pages, including rollback and truncate,
                // through the same WAL hand-over as the root disk.
                let id = CellId { tenant: 0, id: cell };
                history = Some(id);
                nodes[0]
                    .spawn(async move {
                        madsim::task::spawn_local(async move {
                            let g = sqlite::seed_database(id).await;
                            let committed = quiesce(cell).await;
                            Arc::into_inner(g).unwrap().close();
                            committed
                        })
                        .await
                        .unwrap()
                    })
                    .await
                    .unwrap()
            } else {
                // The other VM also covers an idle, already closed member.
                QuiesceCellHandoverResponse::default()
            };
            plan.cells.push(HandoverCell {
                cell,
                source_token: 10,
                committed: barrier.committed,
                writer_epoch: barrier.writer_epoch,
                target_token: 12,
                ..Default::default()
            });
        }
        plan.cells.sort_by_key(|c| c.cell);
        // Abort a partially staged attempt. A lost abort reply must be
        // retryable, and neither the original token nor the tail may be lost.
        let mut cancelled = plan.clone();
        cancelled.secret.fill(n + 10);
        cancelled.source_memory_cell = 0;
        mgr.spawn(async move {
            let mut source = connect(1).await;
            let mut target = connect(2).await;
            let mut offered = start(cancelled, Vec::new()).await;
            offered.digests.last_mut().unwrap()[0] ^= 1;
            let plan = offered.plan.clone();
            assert!(receive_cells(offered).await.is_err());
            let abort = AbortCellHandoverRequest { plan };
            source.abort_cell_handover(abort.clone()).await.unwrap();
            source.abort_cell_handover(abort.clone()).await.unwrap();
            target.abort_cell_handover(abort).await.unwrap();
        })
        .await
        .unwrap();
        let starting =
            StartCellHandoverRequest { plan: Some(plan.clone()), transfer: transfer.clone() };
        let (binding, ticket) = (plan.clone(), transfer.clone());
        let offered = mgr
            .spawn(async move {
                let mut source = connect(1).await;
                // Two simultaneous moves under one tenant must not let
                // crossed RAM tickets offer the other VM's disks.
                let mut crossed = starting.clone();
                crossed.plan.as_mut().unwrap().source_memory_cell ^= 1;
                assert!(source.start_cell_handover(crossed).await.is_err());
                let mut unbound = starting;
                unbound.transfer.clear();
                assert!(source.start_cell_handover(unbound).await.is_err());
                let offered = start(binding.clone(), ticket.clone()).await;
                assert_eq!(offered, start(binding, ticket).await);
                offered
            })
            .await
            .unwrap();
        if n == 1 {
            let disk = CellId { tenant: 0, id: disks[0].0 };
            let head = head::get(&*bucket, disk).await.unwrap().unwrap();
            assert!(head.wal_peer.is_some(), "the test must hand over an attached source Peer WAL");
            // Lose the destination right after its moves landed, and their
            // answer. From then on it may only use its own disk.
            nodes[1]
                .spawn(async {
                    use cladefs::cladefsd::migration::{TargetFault, target_fault};
                    target_fault(serving().await.as_ref(), Some(TargetFault::AfterAccept));
                })
                .await
                .unwrap();
            let req = offered.clone();
            mgr.spawn(async move {
                let mut wrong = req.clone();
                wrong.digests.last_mut().unwrap()[0] ^= 1;
                assert!(receive_cells(wrong).await.is_err());
                let err = receive_cells(req).await.unwrap_err();
                assert!(err.message().contains("interrupted after its moves"), "{err}");
            })
            .await
            .unwrap();
            for c in &plan.cells {
                let id = CellId { tenant: 0, id: c.cell };
                assert_eq!(head::get(&*bucket, id).await.unwrap().unwrap().token, c.target_token);
            }
            restart_host(nodes[1].id()).await;
            nodes[1] = madsim::runtime::Handle::current().get_node(nodes[1].id()).unwrap();
            nodes[1]
                .spawn(async {
                    serving().await;
                })
                .await
                .unwrap();
        }
        let key = transfer.clone();
        let (endpoint, receiver) = nodes[1]
            .spawn(async move {
                let d = serving().await;
                let mut copy =
                    Incoming::bind(&d, 0, regions(0), (peer(1).to_string(), key.clone()))
                        .await
                        .unwrap();
                let endpoint = Endpoint::new(
                    CellId { tenant: 0, id: memory },
                    regions(0),
                    |_, _| unreachable!(),
                    Some(&copy),
                );
                let mut data = vec![0xff; RAM];
                loop {
                    fill(&mut copy);
                    match copy.advance().unwrap() {
                        Progress::Ready { index, start, bytes } => {
                            let offset = regions(0)[index].offset as usize + start as usize;
                            data[offset..offset + bytes.len()].copy_from_slice(&bytes);
                            copy.installed(index, start);
                        }
                        Progress::Pending => madsim::time::sleep(Duration::from_millis(1)).await,
                        Progress::Done => break,
                    }
                }
                assert!(data == image());
                let receiver = endpoint.clone().wait(&key).await.unwrap();
                (endpoint, receiver)
            })
            .await
            .unwrap();
        roster.transfers.push(transfer.clone());
        let mut vm = FinishVmMigrationRequest {
            receipt: vec![],
            transfer,
            receiver,
            plan: Some(plan.clone()),
            peer: peer(2).to_string(),
        };
        let early = vm.clone();
        let receipt = mgr
            .spawn(async move {
                let mut source = connect(1).await;
                assert!(
                    source.finish_vm_migration(early.clone()).await.is_err(),
                    "RAM alone retired the source"
                );
                let mut req = offered;
                if n == 1 {
                    // Moved already, before the restart: with no access to the source.
                    req.peer = "10.0.0.99:7001".into();
                }
                req.digests[0][0] ^= 1;
                let wrong = receive_cells(req.clone()).await;
                req.digests[0][0] ^= 1;
                // Cells that moved are here, whatever is asked of them, but what is said of other
                // bytes than were offered retires nothing.
                assert_eq!(wrong.is_ok(), n == 1);
                if let Ok(wrong) = wrong {
                    let receipt = wrong.answer.receipt;
                    let wrong = FinishVmMigrationRequest { receipt, ..early };
                    let refused = source.finish_vm_migration(wrong).await;
                    assert!(refused.is_err(), "a wrong digest retired the source");
                }
                let installed = receive_cells(req.clone()).await.unwrap().answer;
                let retry = receive_cells(req).await.unwrap().answer;
                assert_eq!(installed.receipt, retry.receipt);
                assert_eq!((retry.transferred_bytes, retry.reused_bytes), (0, 0));
                assert!(
                    source
                        .abort_cell_handover(AbortCellHandoverRequest { plan: Some(plan) })
                        .await
                        .is_err()
                );
                installed.receipt
            })
            .await
            .unwrap();
        vm.receipt = receipt;
        let finish = vm.clone();
        let partial = roster.clone();
        mgr.spawn(async move {
            let mut source = connect(1).await;
            let mut wrong = finish.clone();
            wrong.receipt[0] ^= 1;
            assert!(source.finish_vm_migration(wrong).await.is_err());
            let mut wrong = finish.clone();
            wrong.plan.as_mut().unwrap().source_memory_cell ^= 1;
            assert!(source.finish_vm_migration(wrong).await.is_err());
            assert!(source.finish_host_migration(partial.clone()).await.is_err());
            source.finish_vm_migration(finish).await.unwrap();
            if n < 3 {
                assert!(source.finish_host_migration(partial).await.is_err());
            }
        })
        .await
        .unwrap();
        // Once released, that VM can move again. Retry and host sealing
        // cannot depend on its original receiver still being registered.
        drop(endpoint);
        completed.push(vm);
    }
    mgr.spawn(async move {
        let mut source = connect(1).await;
        let mut stale = completed[0].clone();
        stale.receiver = completed[1].receiver.clone();
        assert!(source.finish_vm_migration(stale).await.is_err());
        for vm in completed {
            source.finish_vm_migration(vm).await.unwrap();
        }
        let mut incomplete = roster.clone();
        incomplete.transfers.pop();
        assert!(source.finish_host_migration(incomplete).await.is_err());
        let mut duplicate = roster.clone();
        duplicate.transfers[0] = duplicate.transfers[1].clone();
        assert!(source.finish_host_migration(duplicate).await.is_err());
        let mut stale = roster.clone();
        stale.transfers[0][0] ^= 1;
        assert!(source.finish_host_migration(stale.clone()).await.is_err());
        source.finish_host_migration(roster.clone()).await.unwrap();
        roster.transfers.reverse();
        source.finish_host_migration(roster).await.unwrap();
        assert!(source.finish_host_migration(stale).await.is_err());
    })
    .await
    .unwrap();
    nodes[0]
        .spawn(async { assert!(serving().await.ram_exports().start(&paused(false)).is_err()) })
        .await
        .unwrap();
    kill_down(nodes[0].id()).await;
    nodes[1]
        .spawn(async move {
            madsim::task::spawn_local(sqlite::check_migrated_database(history.unwrap()))
                .await
                .unwrap();
            for (cell, sequence) in disks {
                let g = guest().await;
                g.open_cell(CellId { tenant: 0, id: cell }).await.unwrap();
                assert!(
                    g.read(cladefs::ExtentId { cell, sequence }, 0, 4096).await.unwrap()
                        == block_of(77, sequence)
                );
                g.close();
            }
        })
        .await
        .unwrap();
}

// Keep both writers open across the live rounds. The final disk write is
// deliberately absent from the last round. No earlier image may be installed.
#[madsim::test]
async fn live_rounds_reuse_disk_and_sqlite_without_owning_either() {
    use cladefs::cladefsd::control::proto::{
        AllowCellPreCopyRequest, CancelCellPreCopyRequest, PreCopyCellHandoverRequest,
    };
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    let disk = made_cell(&mgr, CellKind::Disk, FsyncLevel::Wal).await;
    let db = made_cell(&mgr, CellKind::Sqlite, FsyncLevel::Wal).await;
    let db_id = CellId { tenant: 0, id: db };
    let disk_id = CellId { tenant: 0, id: disk };
    let (first, last) = nodes[0]
        .spawn(async move {
            madsim::task::spawn_local(async move {
                let g = guest().await;
                g.open_cell(disk_id).await.unwrap();
                let first = g.next_sequence().await.unwrap();
                g.write(cladefs::ExtentId { cell: disk, sequence: first }, 0, &block_of(28, first))
                    .await
                    .unwrap();
                g.commit(cladefs::Commit::Ordered).await.unwrap();
                let sqlite = sqlite::seed_database(db_id).await;
                let mut plan = CellHandover {
                    source_memory_cell: 0,
                    tenant: 0,
                    secret: vec![81; 32],
                    cells: [disk, db]
                        .into_iter()
                        .map(|cell| HandoverCell {
                            cell,
                            source_token: 10,
                            target_token: 12,
                            ..Default::default()
                        })
                        .collect(),
                };
                plan.cells.sort_by_key(|c| c.cell);
                let mut source = connect(1).await;
                let mut target = connect(2).await;
                let req = PreCopyCellHandoverRequest {
                    plan: Some(plan.clone()),
                    peer: peer(1).to_string(),
                    max_rounds: 2,
                    stop_below_bytes: 0,
                };
                assert!(target.pre_copy_cell_handover(req.clone()).await.is_err());
                source
                    .allow_cell_pre_copy(AllowCellPreCopyRequest { plan: Some(plan.clone()) })
                    .await
                    .unwrap();
                let mut wrong = req.clone();
                wrong.plan.as_mut().unwrap().secret = vec![55; 32];
                assert!(target.pre_copy_cell_handover(wrong).await.is_err());
                let once = PreCopyCellHandoverRequest { max_rounds: 1, ..req.clone() };
                let initial = target.pre_copy_cell_handover(once).await.unwrap().into_inner();
                assert!(initial.transferred_bytes > 0);
                let cancel = CancelCellPreCopyRequest { plan: Some(plan.clone()) };
                source.cancel_cell_pre_copy(cancel.clone()).await.unwrap();
                target.cancel_cell_pre_copy(cancel).await.unwrap();
                assert!(target.pre_copy_cell_handover(req.clone()).await.is_err());
                sqlite::migration_marker(&sqlite, db_id, true).await;
                source
                    .allow_cell_pre_copy(AllowCellPreCopyRequest { plan: Some(plan.clone()) })
                    .await
                    .unwrap();
                let warm = target.pre_copy_cell_handover(req.clone()).await.unwrap().into_inner();
                assert_eq!(warm.rounds, 2);
                assert!(warm.transferred_bytes > 0 && warm.reused_bytes > 0, "{warm:?}");
                sqlite::migration_marker(&sqlite, db_id, false).await;
                let last = g.next_sequence().await.unwrap();
                g.write(cladefs::ExtentId { cell: disk, sequence: last }, 0, &block_of(77, last))
                    .await
                    .unwrap();
                g.commit(cladefs::Commit::Ordered).await.unwrap();
                for c in &mut plan.cells {
                    let barrier = quiesce(c.cell).await;
                    c.writer_epoch = barrier.writer_epoch;
                    c.committed = barrier.committed;
                }
                g.close();
                Arc::into_inner(sqlite).unwrap().close();
                let offered = start(plan, vec![]).await;
                let Received { answer: installed, at_once } = receive_cells(offered).await.unwrap();
                assert!(
                    !at_once || (installed.reused_bytes > 0 && installed.transferred_bytes > 0)
                );
                assert!(target.pre_copy_cell_handover(req).await.is_err());
                (first, last)
            })
            .await
            .unwrap()
        })
        .await
        .unwrap();
    kill_down(nodes[0].id()).await;
    nodes[1]
        .spawn(async move {
            madsim::task::spawn_local(sqlite::check_migration_marker(db_id)).await.unwrap();
            let g = guest().await;
            g.open_cell(disk_id).await.unwrap();
            for (sequence, tag) in [(first, 28), (last, 77)] {
                assert!(
                    g.read(cladefs::ExtentId { cell: disk, sequence }, 0, 4096).await.unwrap()
                        == block_of(tag, sequence)
                );
            }
            g.close();
        })
        .await
        .unwrap();
}

// Crash between live rounds, then corrupt a reused chunk on the second
// member. The first is staged by then, but none may move before all are.
#[madsim::test]
async fn a_restarted_receiver_rechecks_every_member_before_accepting() {
    use cladefs::cladefsd::control::proto::{AllowCellPreCopyRequest, PreCopyCellHandoverRequest};
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (mut nodes, roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    let mut plan =
        CellHandover { source_memory_cell: 0, tenant: 0, secret: vec![91; 32], cells: Vec::new() };
    for kind in [CellKind::Disk, CellKind::Sqlite] {
        let cell = made_cell(&mgr, kind, FsyncLevel::Ordered).await;
        plan.cells.push(HandoverCell {
            cell,
            source_token: 10,
            target_token: 12,
            ..Default::default()
        });
    }
    plan.cells.sort_by_key(|c| c.cell);
    let grant = AllowCellPreCopyRequest { plan: Some(plan.clone()) };
    mgr.spawn(async move {
        connect(1).await.allow_cell_pre_copy(grant).await.unwrap();
    })
    .await
    .unwrap();
    let mut cold = None;
    for attempt in 0..2 {
        if attempt == 1 {
            restart_host(nodes[1].id()).await;
            nodes[1] = madsim::runtime::Handle::current().get_node(nodes[1].id()).unwrap();
            nodes[1]
                .spawn(async {
                    serving().await;
                })
                .await
                .unwrap();
        }
        let copy = PreCopyCellHandoverRequest {
            plan: Some(plan.clone()),
            peer: peer(1).to_string(),
            max_rounds: 16,
            stop_below_bytes: u64::MAX,
        };
        let stats = mgr
            .spawn(async move {
                connect(2).await.pre_copy_cell_handover(copy).await.unwrap().into_inner()
            })
            .await
            .unwrap();
        assert_eq!((stats.rounds, stats.reused_bytes), (1, 0));
        assert!(stats.transferred_bytes > 0);
        assert_eq!(*cold.get_or_insert(stats.transferred_bytes), stats.transferred_bytes);
    }
    let bad = plan.cells[1].cell;
    // Those the restart left, of the rounds before it, are swept or not yet.
    let staged = cell_dirs(&nodes[1], &roots[1]).await;
    let cells: std::collections::BTreeSet<_> = staged.iter().map(|&(cell, _)| cell).collect();
    assert_eq!(cells, plan.cells.iter().map(|c| c.cell).collect());
    nodes[1]
        .spawn(async move {
            host_fs::may_block(|| {
                for (cell, stage) in staged {
                    if cell == bad {
                        let store = stage.join(local_cell::DESCRIPTION);
                        let mut bytes = host_fs::read(&store).unwrap();
                        bytes[0] ^= 1;
                        host_fs::write(&store, &bytes).unwrap();
                    } else {
                        // Stale files left by an earlier round must disappear.
                        host_fs::write(stage.join("obsolete"), b"old").unwrap();
                    }
                }
            });
        })
        .await
        .unwrap();
    let first = CellId { tenant: 0, id: plan.cells[0].cell };
    let request = mgr
        .spawn(async move {
            let req = start(plan, vec![]).await;
            let err = receive_cells(req.clone()).await.unwrap_err();
            assert!(err.message().contains("staged cell differs from source"), "{err}");
            req
        })
        .await
        .unwrap();
    assert_eq!(head::get(&*bucket, first).await.unwrap().unwrap().token, 10, "moved alone");
    let Received { answer: installed, at_once } =
        mgr.spawn(async move { receive_cells(request).await.unwrap() }).await.unwrap();
    assert!(!at_once || installed.transferred_bytes > 0);
    assert!(installed.transferred_bytes < cold.unwrap());
    for id in [first.id, bad] {
        let h = head::get(&*bucket, CellId { tenant: 0, id }).await.unwrap().unwrap();
        assert_eq!(h.token, 12);
    }
}

// Reusing disposable data must meet the same placement and recovery
// conditions as a fresh hand-over, even after a failed directory removal.
#[madsim::test]
async fn a_draining_disk_and_a_deletion_marker_both_prevent_installation() {
    use cladefs::cladefsd::control::proto::{
        AllowCellPreCopyRequest, DiskPlacementMode, PreCopyCellHandoverRequest,
        SetDiskGovernanceRequest,
    };
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    let cell = made_cell(&mgr, CellKind::Disk, FsyncLevel::Ordered).await;
    let plan = CellHandover {
        source_memory_cell: 0,
        tenant: 0,
        secret: vec![72; 32],
        cells: vec![HandoverCell {
            cell,
            source_token: 10,
            target_token: 12,
            ..Default::default()
        }],
    };
    let req = mgr
        .spawn(async move {
            let mut src = connect(1).await;
            src.allow_cell_pre_copy(AllowCellPreCopyRequest { plan: Some(plan.clone()) })
                .await
                .unwrap();
            connect(2)
                .await
                .pre_copy_cell_handover(PreCopyCellHandoverRequest {
                    plan: Some(plan.clone()),
                    peer: peer(1).to_string(),
                    max_rounds: 1,
                    stop_below_bytes: 0,
                })
                .await
                .unwrap();
            start(plan, vec![]).await
        })
        .await
        .unwrap();
    let staged = cell_dirs(&nodes[1], &roots[1]).await;
    let [(_, stage)] = &staged[..] else { panic!("one live copy expected: {staged:?}") };
    let stage = stage.clone();
    nodes[1]
        .spawn(async move {
            host_fs::may_block(|| {
                let bytes = host_fs::read(stage.join(local_cell::DESCRIPTION)).unwrap();
                host_fs::write(stage.join(local_cell::DELETED), &bytes).unwrap();
            });
        })
        .await
        .unwrap();
    let request = mgr
        .spawn(async move {
            let mut dst = connect(2).await;
            for placement in
                [DiskPlacementMode::DiskPlacementReadWrite, DiskPlacementMode::DiskPlacementDrain]
            {
                dst.set_disk_governance(SetDiskGovernanceRequest {
                    id: "disk-0".into(),
                    placement: Some(placement as i32),
                    ..Default::default()
                })
                .await
                .unwrap();
                let err = receive_cells(req.clone()).await.unwrap_err();
                if placement == DiskPlacementMode::DiskPlacementReadWrite {
                    assert!(err.message().contains("reserved control file"), "{err}");
                } else {
                    assert_eq!(err.code(), tonic::Code::ResourceExhausted);
                }
            }
            dst.set_disk_governance(SetDiskGovernanceRequest {
                id: "disk-0".into(),
                placement: Some(DiskPlacementMode::DiskPlacementReadWrite as i32),
                ..Default::default()
            })
            .await
            .unwrap();
            req
        })
        .await
        .unwrap();
    let h = head::get(&*bucket, CellId { tenant: 0, id: cell }).await.unwrap().unwrap();
    assert_eq!(h.token, 10, "moved with neither its disk nor its files as they must be");
    mgr.spawn(async move {
        receive_cells(request).await.unwrap();
    })
    .await
    .unwrap();
}

#[madsim::test]
async fn cancelling_an_unread_stream_releases_the_writer_and_idle_cleanup_retries() {
    use cladefs::cladefsd::{
        control::proto::{
            AllowCellPreCopyRequest, CancelCellPreCopyRequest, PreCopyCellHandoverRequest,
        },
        migration::stalled_pre_copy,
    };
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    let mut plan =
        CellHandover { source_memory_cell: 0, tenant: 0, secret: vec![31; 32], cells: vec![] };
    for kind in [CellKind::Disk, CellKind::Sqlite] {
        let cell = made_cell(&mgr, kind, FsyncLevel::Ordered).await;
        plan.cells.push(HandoverCell {
            cell,
            source_token: 10,
            target_token: 12,
            ..Default::default()
        });
    }
    plan.cells.sort_by_key(|c| c.cell);
    let live = plan.clone();
    mgr.spawn(async move {
        connect(1)
            .await
            .allow_cell_pre_copy(AllowCellPreCopyRequest { plan: Some(live.clone()) })
            .await
            .unwrap();
        connect(2)
            .await
            .pre_copy_cell_handover(PreCopyCellHandoverRequest {
                plan: Some(live),
                peer: peer(1).to_string(),
                max_rounds: 1,
                stop_below_bytes: 0,
            })
            .await
            .unwrap();
    })
    .await
    .unwrap();
    nodes[0]
        .spawn(async move {
            let d = serving().await;
            let closed = stalled_pre_copy(&d, plan.clone()).await.unwrap();
            assert!(!closed());
            let mut c = connect(1).await;
            madsim::time::timeout(
                Duration::from_secs(10),
                c.cancel_cell_pre_copy(CancelCellPreCopyRequest { plan: Some(plan.clone()) }),
            )
            .await
            .expect("cancel waited for the peer to read")
            .unwrap();
            assert!(closed(), "revoked reader still holds an idle cell");
            assert!(stalled_pre_copy(&d, plan.clone()).await.is_err());
            // An entirely new grant must be able to acquire the same cell.
            c.allow_cell_pre_copy(AllowCellPreCopyRequest { plan: Some(plan.clone()) })
                .await
                .unwrap();
            drop(stalled_pre_copy(&d, plan).await.unwrap());
        })
        .await
        .unwrap();
    let stages: Vec<_> =
        cell_dirs(&nodes[1], &roots[1]).await.into_iter().map(|(_, path)| path).collect();
    assert_eq!(stages.len(), 2);
    let failed = stages[0].clone();
    let healthy = stages[1].clone();
    host_fs::faults::kill_disk(nodes[1].id(), &failed);
    madsim::time::sleep(Duration::from_secs(400)).await;
    host_fs::faults::revive_disk(nodes[1].id(), &failed);
    nodes[1]
        .spawn(async move {
            assert!(host_fs::aio::exists(&failed).await.unwrap());
            assert!(!host_fs::aio::exists(&healthy).await.unwrap());
            madsim::time::sleep(Duration::from_secs(100)).await;
            assert!(!host_fs::aio::exists(&failed).await.unwrap());
        })
        .await
        .unwrap();
}

/// Which copy of a cell between two hosts a drain meets.
#[derive(Clone, Copy, PartialEq)]
enum Copying {
    /// Live, at the host that pulls it.
    LiveIn,
    /// Of the closed cell, at the host that pulls it, the cell not moved yet.
    ClosingIn,
    /// Live, at the host that sends it.
    LiveOut,
}

/// Drains a host in the middle of `copying`, its connection to the other host open and silent, as
/// that of one whose kernel crashed is until a ping goes unanswered: the drain waits for nothing of
/// it, and leaves the cell to its source. The source's disk stalls, or the target doesn't read.
async fn a_drain_leaves_a_copy(copying: Copying) {
    use cladefs::cladefsd::{
        control::proto::{
            AbortCellHandoverRequest, AllowCellPreCopyRequest, PreCopyCellHandoverRequest,
        },
        migration::stalled_pre_copy,
    };
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    let cell = made_cell(&mgr, CellKind::Disk, FsyncLevel::Ordered).await;
    let plan = CellHandover {
        source_memory_cell: 0,
        tenant: 0,
        secret: vec![74; 32],
        cells: vec![HandoverCell {
            cell,
            source_token: 10,
            target_token: 12,
            ..Default::default()
        }],
    };
    let allowed = AllowCellPreCopyRequest { plan: Some(plan.clone()) };
    let closing = plan.clone();
    let offered = mgr
        .spawn(async move {
            connect(2).await;
            if copying == Copying::ClosingIn {
                return Some(start(closing, vec![]).await);
            }
            connect(1).await.allow_cell_pre_copy(allowed).await.unwrap();
            None
        })
        .await
        .unwrap();
    let source_disk = roots[0].join("cells");
    if copying != Copying::LiveOut {
        host_fs::faults::stall_disk(nodes[0].id(), &source_disk);
    }
    let live = plan.clone();
    let abort = plan.clone();
    let pulling = match copying {
        Copying::LiveOut => None,
        Copying::LiveIn => Some(mgr.spawn(async move {
            let copy = PreCopyCellHandoverRequest {
                plan: Some(live),
                peer: peer(1).to_string(),
                max_rounds: 16,
                stop_below_bytes: 0,
            };
            connect(2).await.pre_copy_cell_handover(copy).await.map(drop)
        })),
        Copying::ClosingIn => Some(mgr.spawn(async move {
            connect(2).await.receive_cell_handover(offered.unwrap()).await.map(drop)
        })),
    };
    let tenant = roots[1].join("cells").join(base32_id::Padded(0).to_string());
    let copies_of = format!("{}.", base32_id::Padded(cell));
    let staged = move || {
        host_fs::may_block(|| match host_fs::read_dir(&tenant) {
            Ok(entries) => entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with(&copies_of))
                .count(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
            Err(err) => panic!("listing the target's cells: {err}"),
        })
    };
    // The drain's bound is far below the copies' limits, and a daemon with nothing to wait for
    // takes a moment.
    const PROMPT: Duration = Duration::from_secs(3);
    let draining = if copying == Copying::LiveOut { &nodes[0] } else { &nodes[1] };
    draining
        .spawn(async move {
            let d = serving().await;
            let unread = if copying == Copying::LiveOut {
                Some(stalled_pre_copy(&d, plan).await.unwrap())
            } else {
                while staged() == 0 {
                    madsim::time::sleep(Duration::from_micros(100)).await;
                }
                None
            };
            // Whatever was on the wire has arrived: the copy waits for what doesn't come.
            madsim::time::sleep(Duration::from_millis(500)).await;
            if let Some(closed) = &unread {
                assert!(!closed(), "the live copy ended before the drain");
            } else {
                assert_eq!(staged(), 1, "the copy ended before the drain");
            }
            assert_eq!(d.drain(PROMPT).await, Ok(()), "the drain waited for a silent host");
            if let Some(closed) = &unread {
                assert!(closed(), "the live copy outlived the drain");
            } else {
                assert_eq!(staged(), 0, "the copy's files outlived it");
            }
        })
        .await
        .unwrap();
    if let Some(pulling) = pulling {
        let err = pulling.await.unwrap().unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unavailable, "{err}");
    }
    if copying != Copying::LiveOut {
        host_fs::faults::unstall_disk(nodes[0].id(), &source_disk);
    }
    let id = CellId { tenant: 0, id: cell };
    if copying == Copying::ClosingIn {
        let h = head::get(&*bucket, id).await.unwrap().unwrap();
        assert_eq!(h.token, 10, "a cut-off copy moved the cell");
        mgr.spawn(async move {
            let abort = AbortCellHandoverRequest { plan: Some(abort) };
            connect(1).await.abort_cell_handover(abort).await.unwrap();
        })
        .await
        .unwrap();
    }
    let h = head::get(&*bucket, id).await.unwrap().unwrap();
    assert_eq!(h.token, 10, "the cell left its source");
}

#[madsim::test]
async fn a_drain_leaves_a_live_copy_from_a_silent_host() {
    a_drain_leaves_a_copy(Copying::LiveIn).await;
}

#[madsim::test]
async fn a_drain_leaves_a_closing_copy_from_a_silent_host() {
    a_drain_leaves_a_copy(Copying::ClosingIn).await;
}

#[madsim::test]
async fn a_drain_leaves_a_live_copy_to_a_silent_host() {
    a_drain_leaves_a_copy(Copying::LiveOut).await;
}

// Delay initial disk selection, before scratch exists. Destination-only
// cancellation must stop the whole call even while the source still grants it.
#[madsim::test]
async fn cancel_during_destination_setup_prevents_the_next_round() {
    use cladefs::cladefsd::control::proto::{
        AllowCellPreCopyRequest, CancelCellPreCopyRequest, PreCopyCellHandoverRequest,
    };
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    let cell = made_cell(&mgr, CellKind::Disk, FsyncLevel::Ordered).await;
    let plan = CellHandover {
        source_memory_cell: 0,
        tenant: 0,
        secret: vec![73; 32],
        cells: vec![HandoverCell {
            cell,
            source_token: 10,
            target_token: 12,
            ..Default::default()
        }],
    };
    let grant = AllowCellPreCopyRequest { plan: Some(plan.clone()) };
    mgr.spawn(async move {
        connect(1).await.allow_cell_pre_copy(grant).await.unwrap();
        connect(2).await;
    })
    .await
    .unwrap();
    let request = PreCopyCellHandoverRequest {
        plan: Some(plan.clone()),
        peer: peer(1).to_string(),
        max_rounds: 2,
        stop_below_bytes: 0,
    };
    let initial = request.clone();
    let cells = roots[1].join("cells");
    host_fs::faults::stall_disk(nodes[1].id(), &cells);
    let copying = mgr.spawn(async move { connect(2).await.pre_copy_cell_handover(initial).await });
    madsim::time::sleep(Duration::from_secs(2)).await;
    assert!(!copying.is_finished());
    let stopping = mgr.spawn(async move {
        connect(2)
            .await
            .cancel_cell_pre_copy(CancelCellPreCopyRequest { plan: Some(plan) })
            .await
            .unwrap();
    });
    madsim::time::sleep(Duration::from_secs(2)).await;
    host_fs::faults::unstall_disk(nodes[1].id(), &cells);
    stopping.await.unwrap();
    assert!(copying.await.unwrap().is_err(), "cancelled setup ran through cutover");
    let retry = mgr
        .spawn(async move {
            connect(2).await.pre_copy_cell_handover(request).await.unwrap().into_inner()
        })
        .await
        .unwrap();
    assert_eq!(retry.rounds, 2);
    assert!(retry.transferred_bytes > 0 && retry.reused_bytes > 0);
}

// Review #1509 finding #6406: a late, retried, or destination-side abort after
// the source has reopened must not bump the bucket head under the live writer,
// while the source's first abort ends its offer by a write, before any reopen.
#[madsim::test]
async fn late_abort_does_not_fence_a_reopened_source_writer() {
    use cladefs::cladefsd::control::proto::{
        AbortCellHandoverRequest, AllowCellPreCopyRequest, PreCopyCellHandoverRequest,
    };
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    mgr.spawn(async {
        let _ = connect(1).await;
        let _ = connect(2).await;
    })
    .await
    .unwrap();

    // 1. Quiesced WAL cell (writer_epoch != 0).
    let cell_a = made_cell(&mgr, CellKind::Disk, FsyncLevel::Wal).await;
    let id_a = CellId { tenant: 0, id: cell_a };
    let (_, barrier) = paused_writer(&nodes[0], cell_a, cladefs::Commit::Ordered).await;
    let plan_a = CellHandover {
        source_memory_cell: 0,
        tenant: 0,
        secret: vec![81; 32],
        cells: vec![HandoverCell {
            cell: cell_a,
            source_token: 10,
            target_token: 12,
            committed: barrier.committed,
            writer_epoch: barrier.writer_epoch,
            ..Default::default()
        }],
    };
    let plan_a_prep = plan_a.clone();
    mgr.spawn(async move {
        let mut src = connect(1).await;
        let mut dst = connect(2).await;
        src.allow_cell_pre_copy(AllowCellPreCopyRequest { plan: Some(plan_a_prep.clone()) })
            .await
            .unwrap();
        dst.pre_copy_cell_handover(PreCopyCellHandoverRequest {
            plan: Some(plan_a_prep.clone()),
            peer: peer(1).to_string(),
            max_rounds: 1,
            stop_below_bytes: 0,
        })
        .await
        .unwrap();
        start(plan_a_prep, vec![]).await;
    })
    .await
    .unwrap();

    // The source's abort ends the offer: any move by it, however late, finds the head written
    // since. Another abort has nothing to end, nor has the destination's at any time.
    let swaps = || async { head::get(&*bucket, id_a).await.unwrap().unwrap().swaps };
    let abort = |host| {
        let request = AbortCellHandoverRequest { plan: Some(plan_a.clone()) };
        let abort = async move { connect(host).await.abort_cell_handover(request).await.unwrap() };
        mgr.spawn(async move { drop(abort.await) })
    };
    let swaps_offered = swaps().await;
    abort(2).await.unwrap();
    assert_eq!(swaps().await, swaps_offered, "a destination's abort wrote the head");
    abort(1).await.unwrap();
    let swaps_aborted = swaps().await;
    assert!(swaps_aborted > swaps_offered, "the source's abort left its offer standing");
    for host in [1, 2] {
        abort(host).await.unwrap();
        assert_eq!(swaps().await, swaps_aborted, "host {host}'s late abort wrote the head");
    }

    // Reopen on the source and hold the writer live across late aborts from
    // both hosts.
    let (live_tx, live_rx) = tokio::sync::oneshot::channel::<()>();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let writer_a = nodes[0].spawn(async move {
        let g = guest().await;
        g.open_cell(id_a).await.unwrap();
        let s1 = g.next_sequence().await.unwrap();
        g.write(cladefs::ExtentId { cell: cell_a, sequence: s1 }, 0, &block_of(11, s1))
            .await
            .unwrap();
        g.commit(cladefs::Commit::Ordered).await.unwrap();
        connect(1).await.sync_cell(SyncCellRequest { tenant: 0, cell: cell_a }).await.unwrap();
        live_tx.send(()).unwrap();
        done_rx.await.unwrap();
        let s2 = g.next_sequence().await.unwrap();
        g.write(cladefs::ExtentId { cell: cell_a, sequence: s2 }, 0, &block_of(12, s2))
            .await
            .unwrap();
        g.commit(cladefs::Commit::Ordered).await.unwrap();
        connect(1).await.sync_cell(SyncCellRequest { tenant: 0, cell: cell_a }).await.unwrap();
        g.close();
    });
    live_rx.await.unwrap();
    // Reopening a quiesced Peer WAL cell starts asynchronous recovery cleanup
    // (`PeerWalReplicator::start_recovery_cleanup`) that clears the predecessor's
    // `wal_peer` (epoch < current writer epoch) once `sync_cell` lands cold ack.
    // Wait for that predecessor cleanup to settle before snapshotting `swaps_live_a`
    // so only `abort_cell_handover` could bump `<C>head` during the abort window.
    let settling = Bound::new(Duration::from_secs(10));
    let swaps_live_a = loop {
        let h = head::get(&*bucket, id_a).await.unwrap().unwrap();
        if h.wal_peer.as_ref().is_none_or(|p| p.epoch == h.epoch) {
            break h.swaps;
        }
        assert!(
            !settling.passed(),
            "reopened cell_a did not clear predecessor wal_peer, {settling}: {:?}",
            h.wal_peer
        );
        madsim::time::sleep(Duration::from_millis(20)).await;
    };
    let plan_a_late = plan_a.clone();
    mgr.spawn(async move {
        let req = AbortCellHandoverRequest { plan: Some(plan_a_late) };
        connect(2).await.abort_cell_handover(req.clone()).await.unwrap();
        connect(1).await.abort_cell_handover(req).await.unwrap();
    })
    .await
    .unwrap();
    assert_eq!(
        head::get(&*bucket, id_a).await.unwrap().unwrap().swaps,
        swaps_live_a,
        "late abort must not bump head swaps under a reopened writer (writer_epoch != 0)"
    );
    done_tx.send(()).unwrap();
    writer_a.await.unwrap();
    let closing_a = Bound::new(Duration::from_secs(10));
    let final_a = loop {
        mgr.spawn(async move {
            connect(1).await.sync_cell(SyncCellRequest { tenant: 0, cell: cell_a }).await.unwrap();
        })
        .await
        .unwrap();
        let h = head::get(&*bucket, id_a).await.unwrap().unwrap();
        if h.wal_peer.is_none() && h.swaps > swaps_live_a {
            break h;
        }
        assert!(!closing_a.passed(), "cell_a close did not detach wal_peer: {closing_a}");
        madsim::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(final_a.swaps > swaps_live_a);
    assert_eq!(final_a.wal_peer, None);

    // 2. Idle WAL cell (writer_epoch == 0): reopening still keeps the same
    // source token, so late aborts on either host must not fence its WAL detach.
    let cell_b = made_cell(&mgr, CellKind::Disk, FsyncLevel::Wal).await;
    let id_b = CellId { tenant: 0, id: cell_b };
    let plan_b = CellHandover {
        source_memory_cell: 0,
        tenant: 0,
        secret: vec![82; 32],
        cells: vec![HandoverCell {
            cell: cell_b,
            source_token: 10,
            target_token: 12,
            ..Default::default()
        }],
    };
    let plan_b_prep = plan_b.clone();
    mgr.spawn(async move {
        start(plan_b_prep.clone(), vec![]).await;
        let mut src = connect(1).await;
        src.abort_cell_handover(AbortCellHandoverRequest { plan: Some(plan_b_prep) })
            .await
            .unwrap();
    })
    .await
    .unwrap();

    let (live_tx, live_rx) = tokio::sync::oneshot::channel::<()>();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let writer_b = nodes[0].spawn(async move {
        let g = guest().await;
        g.open_cell(id_b).await.unwrap();
        let s1 = g.next_sequence().await.unwrap();
        g.write(cladefs::ExtentId { cell: cell_b, sequence: s1 }, 0, &block_of(21, s1))
            .await
            .unwrap();
        g.commit(cladefs::Commit::Ordered).await.unwrap();
        connect(1).await.sync_cell(SyncCellRequest { tenant: 0, cell: cell_b }).await.unwrap();
        live_tx.send(()).unwrap();
        done_rx.await.unwrap();
        let s2 = g.next_sequence().await.unwrap();
        g.write(cladefs::ExtentId { cell: cell_b, sequence: s2 }, 0, &block_of(22, s2))
            .await
            .unwrap();
        g.commit(cladefs::Commit::Ordered).await.unwrap();
        connect(1).await.sync_cell(SyncCellRequest { tenant: 0, cell: cell_b }).await.unwrap();
        g.close();
    });
    live_rx.await.unwrap();
    let swaps_live_b = head::get(&*bucket, id_b).await.unwrap().unwrap().swaps;
    mgr.spawn(async move {
        let req = AbortCellHandoverRequest { plan: Some(plan_b) };
        connect(2).await.abort_cell_handover(req.clone()).await.unwrap();
        connect(1).await.abort_cell_handover(req).await.unwrap();
    })
    .await
    .unwrap();
    assert_eq!(
        head::get(&*bucket, id_b).await.unwrap().unwrap().swaps,
        swaps_live_b,
        "late abort must not bump head swaps under a reopened writer (writer_epoch == 0)"
    );
    done_tx.send(()).unwrap();
    writer_b.await.unwrap();
    let closing_b = Bound::new(Duration::from_secs(10));
    let final_b = loop {
        mgr.spawn(async move {
            connect(1).await.sync_cell(SyncCellRequest { tenant: 0, cell: cell_b }).await.unwrap();
        })
        .await
        .unwrap();
        let h = head::get(&*bucket, id_b).await.unwrap().unwrap();
        if h.wal_peer.is_none() && h.swaps > swaps_live_b {
            break h;
        }
        assert!(!closing_b.passed(), "cell_b close did not detach wal_peer: {closing_b}");
        madsim::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(final_b.swaps > swaps_live_b);
    assert_eq!(final_b.wal_peer, None);
}

async fn write_ephemeral_cell(
    host: &madsim::runtime::NodeHandle,
    mgr: &madsim::runtime::NodeHandle,
    tag: u64,
) -> (u64, u64) {
    let (parent, child) = fork_ephemeral(host, mgr).await.unwrap();
    let id = CellId { tenant: 0, id: child };
    host.spawn(async move {
        let g = guest().await;
        assert_eq!(g.open_cell(id).await.unwrap(), child);
        g.write(cladefs::ExtentId { cell: child, sequence: 1 }, 0, &block_of(tag, 1))
            .await
            .unwrap();
        g.commit(cladefs::Commit::Uploaded).await.unwrap();
        g.close();
    })
    .await
    .unwrap();
    (parent, child)
}

async fn verify_ephemeral_cell(
    host: &madsim::runtime::NodeHandle,
    parent: u64,
    child: u64,
    tag: u64,
) {
    let id = CellId { tenant: 0, id: child };
    host.spawn(async move {
        let g = guest().await;
        assert_eq!(g.open_cell(id).await.unwrap(), child);
        for (cell_id, expected_tag) in [(parent, 99u64), (child, tag)] {
            let data =
                g.read(cladefs::ExtentId { cell: cell_id, sequence: 1 }, 0, 4096).await.unwrap();
            assert!(data == block_of(expected_tag, 1), "wrong extent {cell_id}/1");
        }
        g.close();
    })
    .await
    .unwrap();
}

async fn host_incarnation(node: &madsim::runtime::NodeHandle) -> u64 {
    node.spawn(async {
        let d = serving().await;
        cladefs::ephemeral_host::host_on(d.host()).unwrap().incarnation()
    })
    .await
    .unwrap()
}

/// A cell of a plan, as it was last written on its source, for [`check_moved`].
#[derive(Clone, Copy)]
enum Written {
    /// By [`paused_writer`]: its block's sequence.
    Persistent { cell: u64, sequence: u64 },
    /// By [`write_ephemeral_cell`], with the tag.
    Ephemeral { parent: u64, cell: u64, tag: u64 },
}

impl Written {
    fn id(self) -> CellId {
        let (Self::Persistent { cell, .. } | Self::Ephemeral { cell, .. }) = self;
        CellId { tenant: 0, id: cell }
    }

    /// Opens it at `host`, and reads what it is to have.
    async fn check(self, host: &madsim::runtime::NodeHandle) {
        match self {
            Self::Persistent { cell, sequence } => host
                .spawn(async move {
                    let g = guest().await;
                    g.open_cell(CellId { tenant: 0, id: cell }).await.unwrap();
                    let extent = cladefs::ExtentId { cell, sequence };
                    assert!(g.read(extent, 0, 4096).await.unwrap() == block_of(77, sequence));
                    g.close();
                })
                .await
                .unwrap(),
            Self::Ephemeral { parent, cell, tag } => {
                verify_ephemeral_cell(host, parent, cell, tag).await;
            }
        }
    }
}

/// Makes a cell of each of `ephemeral` on host 1, in that order, persistent where it is false,
/// written and closed: a plan of them all to host 2. The persistent ones are of `level`: not
/// `Wal` where host 2, their backup peer, restarts before they are opened (board 19672).
async fn written_plan(
    nodes: &[madsim::runtime::NodeHandle],
    mgr: &madsim::runtime::NodeHandle,
    ephemeral: &[bool],
    level: FsyncLevel,
) -> (CellHandover, Vec<Written>) {
    let source_incarnation = host_incarnation(&nodes[0]).await;
    let target_incarnation = host_incarnation(&nodes[1]).await;
    let (mut cells, mut written) = (Vec::new(), Vec::new());
    for &ephemeral in ephemeral {
        if ephemeral {
            let tag = 30 + madsim::rand::random::<u64>() % 40;
            let (parent, cell) = write_ephemeral_cell(&nodes[0], mgr, tag).await;
            cells.push(HandoverCell {
                cell,
                source_incarnation,
                target_incarnation,
                ..Default::default()
            });
            written.push(Written::Ephemeral { parent, cell, tag });
        } else {
            let cell = made_cell(mgr, CellKind::Disk, level).await;
            let (sequence, barrier) =
                paused_writer(&nodes[0], cell, cladefs::Commit::Ordered).await;
            cells.push(HandoverCell {
                cell,
                source_token: 10,
                committed: barrier.committed,
                writer_epoch: barrier.writer_epoch,
                target_token: 12,
                ..Default::default()
            });
            written.push(Written::Persistent { cell, sequence });
        }
    }
    cells.sort_by_key(|c| c.cell);
    let mut secret = vec![0x61; 24];
    secret.extend(cells[0].cell.to_le_bytes());
    (CellHandover { source_memory_cell: 0, tenant: 0, secret, cells }, written)
}

/// Arms `fault` on the host `node`, or takes off the one there.
pub(super) async fn arm(
    node: &madsim::runtime::NodeHandle,
    fault: Option<cladefs::cladefsd::migration::TargetFault>,
) {
    node.spawn(async move {
        cladefs::cladefsd::migration::target_fault(serving().await.as_ref(), fault);
    })
    .await
    .unwrap();
}

/// Waits until the fault armed on the host `node` holds `calls` calls.
async fn held(node: &madsim::runtime::NodeHandle, calls: usize) {
    let holds = node.spawn(async move {
        let daemon = serving().await;
        while cladefs::cladefsd::migration::fault_holds(&daemon) < calls {
            madsim::time::sleep(Duration::from_millis(10)).await;
        }
    });
    madsim::time::timeout(Duration::from_secs(60), holds)
        .await
        .unwrap_or_else(|_| panic!("the fault never held {calls} calls"))
        .unwrap();
}

/// The target dies right after its moves landed, their answer lost and the source gone with it:
/// the cells are its own once it is back, persistent and ephemeral alike, with nothing to finish
/// (boards 19193, 19223). Asked again, it says so, and has no use for the source.
#[madsim::test]
async fn moved_cells_outlive_a_target_that_died_before_it_answered() {
    use cladefs::cladefsd::migration::TargetFault;
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (mut nodes, _roots) =
        hosts_keeping(2, &bucket, Kept { extra_rw_disks: 1, ..Kept::ephemeral(2) });
    let mgr = manager();
    let mut all = Vec::new();
    for ephemeral in [[false, true], [true, true], [true, false]] {
        let (plan, written) = written_plan(&nodes, &mgr, &ephemeral, FsyncLevel::Ordered).await;
        arm(&nodes[1], Some(TargetFault::AfterAccept)).await;
        let offered = mgr
            .spawn(async move {
                let offered = start(plan, vec![]).await;
                let err = receive_cells(offered.clone()).await.unwrap_err();
                assert!(err.message().contains("interrupted after its moves"), "{err}");
                offered
            })
            .await
            .unwrap();
        restart_host(nodes[1].id()).await;
        nodes[1] = madsim::runtime::Handle::current().get_node(nodes[1].id()).unwrap();
        let again = ReceiveCellHandoverRequest { peer: "10.0.0.99:7001".into(), ..offered };
        all.push((again, written));
    }
    kill_down(nodes[0].id()).await;
    let target_incarnation = host_incarnation(&nodes[1]).await;
    for (i, (again, written)) in all.into_iter().enumerate() {
        // Opened before it is asked again, or after.
        let asking = async {
            mgr.spawn(async move {
                let first = receive_cells(again.clone()).await.unwrap().answer;
                let second = receive_cells(again).await.unwrap().answer;
                assert_eq!(first.receipt, second.receipt);
                assert_eq!((first.transferred_bytes, first.reused_bytes), (0, 0));
            })
            .await
            .unwrap();
        };
        let checking = async {
            for cell in written {
                let head = head::get(&*bucket, cell.id()).await.unwrap().unwrap();
                match cell {
                    Written::Persistent { .. } => assert_eq!(head.token, 12),
                    Written::Ephemeral { .. } => {
                        assert_eq!(head.ephemeral_owner, Some(target_incarnation));
                    }
                }
                cell.check(&nodes[1]).await;
            }
        };
        if i == 0 {
            checking.await;
            asking.await;
        } else {
            asking.await;
            checking.await;
        }
    }
}

/// One cell of a plan can't be staged: none moves, and those staged wait, across the target's
/// restart and its sweeps, for the plan to be asked for again. Once the source took its cells back
/// instead, with the target down, what was staged goes.
#[madsim::test]
async fn staged_cells_wait_for_their_offer_and_no_longer() {
    use cladefs::cladefsd::control::proto::AbortCellHandoverRequest;
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (mut nodes, roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    let mixed = [true, false, true];
    let (waiting, waited) = written_plan(&nodes, &mgr, &mixed, FsyncLevel::Ordered).await;
    let (ended, kept) = written_plan(&nodes, &mgr, &mixed, FsyncLevel::Ordered).await;
    let staged_of = |plan: &CellHandover| -> std::collections::BTreeSet<u64> {
        plan.cells[..2].iter().map(|c| c.cell).collect()
    };
    let (waiting_cells, ended_cells) = (staged_of(&waiting), staged_of(&ended));
    let mut offers = Vec::new();
    for plan in [waiting, ended.clone()] {
        let offered = mgr
            .spawn(async move {
                let offered = start(plan, vec![]).await;
                let mut bad = offered.clone();
                bad.digests[2][0] ^= 1;
                let err = receive_cells(bad).await.unwrap_err();
                assert!(err.message().contains("digest mismatch"), "{err}");
                offered
            })
            .await
            .unwrap();
        offers.push(offered);
    }
    let here = async |node: &madsim::runtime::NodeHandle| {
        let found = cell_dirs(node, &roots[1]).await;
        found.into_iter().map(|(cell, _)| cell).collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(here(&nodes[1]).await, &waiting_cells | &ended_cells);

    kill_down(nodes[1].id()).await;
    mgr.spawn(async move {
        let request = AbortCellHandoverRequest { plan: Some(ended) };
        connect(1).await.abort_cell_handover(request).await.unwrap();
    })
    .await
    .unwrap();
    node_local::start(nodes[1].id());
    nodes[1] = madsim::runtime::Handle::current().get_node(nodes[1].id()).unwrap();
    nodes[1].spawn(async { drop(serving().await) }).await.unwrap();
    // Past the target's sweeps of what hand-overs left.
    madsim::time::sleep(Duration::from_secs(100)).await;
    assert_eq!(here(&nodes[1]).await, waiting_cells);
    for cell in kept {
        cell.check(&nodes[0]).await;
    }

    let [waiting, ended] = <[_; 2]>::try_from(offers).unwrap();
    mgr.spawn(async move {
        let late = receive_cells(ended).await.unwrap_err();
        assert!(
            late.message().contains("ended before its move"),
            "an offer taken back was good still: {late}"
        );
        receive_cells(waiting).await.unwrap();
    })
    .await
    .unwrap();
    for cell in waited {
        cell.check(&nodes[1]).await;
    }
}

/// A target whose disk fails as it gives up a copy it had marked staged may keep all of it but its
/// description, the marker too (board 19979). Asked again for the same offer once the disk is back,
/// it moves the cell to a whole copy: that one, if it could not even take the description away.
#[madsim::test]
async fn a_staged_copy_removed_in_part_becomes_no_cell() {
    use cladefs::cladefsd::migration::TargetFault;
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    for ephemeral in [true, false, true, false] {
        let (plan, written) = written_plan(&nodes, &mgr, &[ephemeral], FsyncLevel::Ordered).await;
        let offered = mgr.spawn(start(plan, vec![])).await.unwrap();
        loop {
            arm(&nodes[1], Some(TargetFault::MarkedStaged)).await;
            let asked = offered.clone();
            let mut receiving =
                mgr.spawn(async move { connect(2).await.receive_cell_handover(asked).await });
            // It is held once it staged a copy, or moves the cell to one staged before.
            tokio::select! {
                biased;
                () = held(&nodes[1], 1) => {}
                moved = &mut receiving => match moved.unwrap() {
                    Ok(_) => break,
                    Err(failed) => {
                        assert!(failed.message().contains("buggify: failed"), "{failed}");
                        continue;
                    }
                },
            }
            host_fs::faults::set(host_fs::faults::Odds { fail: 0.5, reads: 0.0 });
            arm(&nodes[1], None).await;
            let failed = receiving.await.unwrap().unwrap_err();
            host_fs::faults::set(host_fs::faults::Odds::NONE);
            assert!(failed.message().contains("interrupted as it marked"), "{failed}");
        }
        arm(&nodes[1], None).await;
        written[0].check(&nodes[1]).await;
    }
}

/// A host that made a version of a cell still opens it once the cell was handed over and what it
/// left there was dropped: it looks for nothing in the directory that is gone (board 19968).
#[madsim::test]
async fn a_version_opens_where_its_cell_was_dropped() {
    use cladefs::cladefsd::control::proto::{DropCellRequest, SyncCellRequest};
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    let cell = made_cell(&mgr, CellKind::Disk, FsyncLevel::Ordered).await;
    let id = CellId { tenant: 0, id: cell };
    let making = nodes[0].spawn(async move {
        let g = guest().await;
        g.open_cell(id).await.unwrap();
        g.write(cladefs::ExtentId { cell, sequence: 1 }, 0, &block_of(99, 1)).await.unwrap();
        g.commit(cladefs::Commit::Uploaded).await.unwrap();
        let version = g.make_version().await.unwrap();
        g.close();
        version
    });
    let version = making.await.unwrap();
    let request = SyncCellRequest { tenant: 0, cell };
    let syncing = mgr.spawn(async move { connect(1).await.sync_cell(request).await });
    syncing.await.unwrap().unwrap();
    let (sequence, barrier) = paused_writer(&nodes[0], cell, cladefs::Commit::Ordered).await;
    let moving = HandoverCell {
        cell,
        source_token: 10,
        committed: barrier.committed,
        writer_epoch: barrier.writer_epoch,
        target_token: 12,
        ..Default::default()
    };
    let secret = vec![0x61; 32];
    let plan = CellHandover { source_memory_cell: 0, tenant: 0, secret, cells: vec![moving] };
    mgr.spawn(async move {
        receive_cells(start(plan, vec![]).await).await.unwrap();
        connect(1).await.drop_cell(DropCellRequest { tenant: 0, cell }).await.unwrap();
    })
    .await
    .unwrap();
    // Until the cell is opened where it is now, no host reads a version of it (board 20000).
    Written::Persistent { cell, sequence }.check(&nodes[1]).await;
    for node in &nodes {
        node.spawn(
            async move { drop(serving().await.open_version_reader(id, version).await.unwrap()) },
        )
        .await
        .unwrap();
    }
}

/// A source whose disk can't be read as its daemon starts knows of no offer it made: an abort says
/// so, rather than that the cells are its own, which a late move may take yet. Once the disk is
/// back, with no restart, the abort ends the offers, and the late move lands no more.
#[madsim::test]
async fn an_abort_waits_for_the_disk_that_has_the_offer() {
    use cladefs::cladefsd::control::proto::AbortCellHandoverRequest;
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (mut nodes, roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    let (plan, written) = written_plan(&nodes, &mgr, &[false, false], FsyncLevel::Ordered).await;
    let offered = mgr.spawn(start(plan.clone(), vec![])).await.unwrap();
    let cells = roots[0].join("cells").join(base32_id::Padded(0).to_string());
    kill_down(nodes[0].id()).await;
    host_fs::faults::kill_disk(nodes[0].id(), &cells);
    node_local::start(nodes[0].id());
    nodes[0] = madsim::runtime::Handle::current().get_node(nodes[0].id()).unwrap();
    let request = AbortCellHandoverRequest { plan: Some(plan) };
    let abort = || {
        let request = request.clone();
        let aborting = async move { connect(1).await.abort_cell_handover(request).await };
        mgr.spawn(aborting)
    };
    let blind = abort().await.unwrap().unwrap_err();
    assert_eq!(blind.code(), tonic::Code::Internal, "{blind}");
    host_fs::faults::revive_disk(nodes[0].id(), &cells);
    abort().await.unwrap().unwrap();
    let late = mgr.spawn(async move { receive_cells(offered).await });
    let late = late.await.unwrap().unwrap_err();
    assert!(
        late.message().contains("ended before its move"),
        "an offer taken back was good still: {late}"
    );
    for cell in written {
        cell.check(&nodes[0]).await;
    }
}

/// The disk with the offer comes back while an abort is under way that didn't find it, and another
/// call lists the disk: the abort says that it ended nothing, and asked again, it does.
#[madsim::test]
async fn an_abort_misses_no_offer_of_a_disk_that_comes_back_beside_it() {
    use cladefs::cladefsd::{control::proto::AbortCellHandoverRequest, migration::TargetFault};
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (mut nodes, roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    let cells = roots[0].join("cells").join(base32_id::Padded(0).to_string());
    let abort = |plan: &CellHandover| {
        let request = AbortCellHandoverRequest { plan: Some(plan.clone()) };
        mgr.spawn(async move { connect(1).await.abort_cell_handover(request).await })
    };
    let (other, _) = written_plan(&nodes, &mgr, &[false], FsyncLevel::Ordered).await;
    let (plan, written) = written_plan(&nodes, &mgr, &[false], FsyncLevel::Ordered).await;
    let offered = mgr.spawn(start(plan.clone(), vec![])).await.unwrap();
    kill_down(nodes[0].id()).await;
    host_fs::faults::kill_disk(nodes[0].id(), &cells);
    node_local::start(nodes[0].id());
    nodes[0] = madsim::runtime::Handle::current().get_node(nodes[0].id()).unwrap();
    arm(&nodes[0], Some(TargetFault::AbortLooked)).await;
    let blind = abort(&plan);
    held(&nodes[0], 1).await;
    host_fs::faults::revive_disk(nodes[0].id(), &cells);
    let lists = abort(&other);
    held(&nodes[0], 2).await;
    arm(&nodes[0], None).await;
    lists.await.unwrap().unwrap();
    let blind = blind.await.unwrap().unwrap_err();
    assert_eq!(blind.code(), tonic::Code::Internal, "{blind}");
    abort(&plan).await.unwrap().unwrap();
    let late = mgr.spawn(async move { receive_cells(offered).await });
    let late = late.await.unwrap().unwrap_err();
    assert!(
        late.message().contains("ended before its move"),
        "an offer taken back was good still: {late}"
    );
    for cell in written {
        cell.check(&nodes[0]).await;
    }
}

/// A cell that came back to the host it left, which has the directory of its first offer still. That
/// spent offer hides nothing from an abort: the late one of its own plan says that the cell is here,
/// and one of whatever is under way finds the offer that stands, and ends it.
#[madsim::test]
async fn a_spent_offer_hides_neither_the_cell_nor_its_next_offer() {
    use cladefs::cladefsd::control::proto::{
        AbortCellHandoverRequest, AbortEphemeralMigrationRequest,
    };
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    for offered_again in [false, true] {
        let (there, written) = written_plan(&nodes, &mgr, &[true], FsyncLevel::Ordered).await;
        let cell = written[0].id().id;
        let mut back = there.clone();
        back.secret[0] ^= 1;
        let HandoverCell { source_incarnation, target_incarnation, .. } = &mut back.cells[0];
        std::mem::swap(source_incarnation, target_incarnation);
        let mut again = there.clone();
        again.secret[0] ^= 2;
        mgr.spawn(async move {
            let offered = start(there.clone(), vec![]).await;
            receive_cells(offered).await.unwrap();
            let offered = start_at(2, back, vec![]).await;
            receive_cells_at(1, offered).await.unwrap();
            if offered_again {
                let offered = start(again, vec![]).await;
                let request = AbortEphemeralMigrationRequest { tenant: 0, cell };
                let ended = connect(1).await.abort_ephemeral_migration(request).await.unwrap_err();
                assert!(ended.message().contains("EAGAIN"), "not taken back: {ended}");
                let late = receive_cells(offered).await.unwrap_err();
                assert!(late.message().contains("ended before its move"), "{late}");
            } else {
                let request = AbortCellHandoverRequest { plan: Some(there) };
                let late = connect(1).await.abort_cell_handover(request).await;
                late.expect("the cell is on its source, and was said to have left");
            }
        })
        .await
        .unwrap();
        for cell in written {
            cell.check(&nodes[0]).await;
        }
    }
}

/// A call to migrate a cell is held up with the directory it found, while the cell leaves and comes
/// back in another, and migrates from there. The late call begins nothing, and that migration is
/// known still: its hand-over, refused once as a guest had the cell, moves it when asked again.
#[madsim::test]
async fn a_late_migration_of_a_cell_that_came_back_ends_no_other() {
    use cladefs::cladefsd::migration::TargetFault;
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    let (there, written) = written_plan(&nodes, &mgr, &[true], FsyncLevel::Ordered).await;
    let id = written[0].id();
    arm(&nodes[0], Some(TargetFault::MigrationAsked)).await;
    let late = mgr.spawn(migrating(1, 2, id.id));
    held(&nodes[0], 1).await;
    let mut back = there.clone();
    back.secret[0] ^= 1;
    let HandoverCell { source_incarnation, target_incarnation, .. } = &mut back.cells[0];
    std::mem::swap(source_incarnation, target_incarnation);
    mgr.spawn(async move {
        receive_cells(start(there, vec![]).await).await.unwrap();
        receive_cells_at(1, start_at(2, back, vec![]).await).await.unwrap();
        migrating(1, 2, id.id).await.unwrap();
    })
    .await
    .unwrap();
    let opened = nodes[0].spawn(async move {
        let g = guest().await;
        g.open_cell(id).await.unwrap();
        g
    });
    let g = opened.await.unwrap();
    assert_eq!(mgr.spawn(handed_over(id.id)).await.unwrap(), Err(Some(cladefs::Errno::EBUSY)));
    arm(&nodes[0], None).await;
    late.await.unwrap().expect_err("a second migration of the cell began");
    nodes[0].spawn(async move { g.close() }).await.unwrap();
    mgr.spawn(handed_over(id.id)).await.unwrap().expect("its migration was forgotten");
    written[0].check(&nodes[1]).await;
}

/// Two calls hand one migration over, and the first is held up before it offers the cell. The target
/// refuses the second, which answers `EAGAIN`: the cell is the source's, and migrates elsewhere. The
/// first moves it no more.
#[madsim::test]
async fn a_hand_over_beside_a_refused_one_moves_nothing_after_it() {
    use cladefs::{Errno, cladefsd::migration::TargetFault};
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(3, &bucket, Kept::ephemeral(3));
    let mgr = manager();
    let (_, written) = written_plan(&nodes, &mgr, &[true], FsyncLevel::Ordered).await;
    let cell = written[0].id().id;
    mgr.spawn(migrating(1, 2, cell)).await.unwrap().unwrap();
    arm(&nodes[0], Some(TargetFault::HandOverAsked)).await;
    let first = mgr.spawn(handed_over(cell));
    held(&nodes[0], 1).await;
    arm(&nodes[1], Some(TargetFault::Refuses(Errno::ESTALE))).await;
    assert_eq!(mgr.spawn(handed_over(cell)).await.unwrap(), Err(Some(Errno::EAGAIN)));
    arm(&nodes[1], None).await;
    mgr.spawn(migrating(1, 3, cell)).await.unwrap().unwrap();
    arm(&nodes[0], None).await;
    first.await.unwrap().expect_err("it moved the cell after it was said to stay");
    mgr.spawn(handed_over(cell)).await.unwrap().expect("its other migration goes on");
    written[0].check(&nodes[2]).await;
}

/// The cells of a plan move each on its own: something else writes one's head with all of them
/// staged, and it stays while the others move. The abort says which moved, at every asking, and
/// each cell is open to a guest where it is (`docs/operating.md`). While its offer stands, the
/// source drops none, which may be all there is of its last commits.
#[madsim::test]
async fn cells_that_moved_and_one_that_did_not_are_told_apart() {
    use cladefs::cladefsd::{
        control::proto::{AbortCellHandoverRequest, DropCellRequest},
        migration::TargetFault,
    };
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    for stays in 0..3 {
        let mixed = [true, false, true];
        let (plan, mut written) = written_plan(&nodes, &mgr, &mixed, FsyncLevel::Wal).await;
        arm(&nodes[1], Some(TargetFault::BeforeMoves)).await;
        let offered = mgr.spawn(start(plan.clone(), vec![])).await.unwrap();
        let receiving = mgr.spawn(async move { receive_cells(offered).await });
        held(&nodes[1], 1).await;
        for cell in written.iter().filter(|cell| matches!(cell, Written::Persistent { .. })) {
            let request = DropCellRequest { tenant: 0, cell: cell.id().id };
            let dropped = mgr.spawn(async move { connect(1).await.drop_cell(request).await });
            let refused = dropped.await.unwrap().unwrap_err();
            assert!(refused.message().contains("EBUSY"), "{refused}");
        }
        let kept = written.remove(stays);
        let found = head::read(&*bucket, kept.id()).await.unwrap().into_held().unwrap().unwrap();
        head::swap(&*bucket, kept.id(), &found, found.head.clone()).await.unwrap();
        arm(&nodes[1], None).await;
        let err = receiving.await.unwrap().unwrap_err();
        assert!(err.message().contains("ended before its move"), "{err}");
        for _ in 0..2 {
            let request = AbortCellHandoverRequest { plan: Some(plan.clone()) };
            let aborted = mgr
                .spawn(async move { connect(1).await.abort_cell_handover(request).await })
                .await
                .unwrap()
                .unwrap_err();
            assert_eq!(aborted.code(), tonic::Code::AlreadyExists, "{aborted}");
            let (_, named) = aborted.message().split_once(": ").unwrap();
            let named: std::collections::BTreeSet<_> =
                named.split(", ").map(|id| base32_id::parse(id).unwrap()).collect();
            assert_eq!(named, written.iter().map(|cell| cell.id().id).collect(), "{aborted}");
        }
        kept.check(&nodes[0]).await;
        for cell in written {
            cell.check(&nodes[1]).await;
        }
    }
}

/// Board 19194: `FinishVmMigration` (`handover::confirmed` -> `handover::check`) must accept
/// ephemeral placements (`token == 0`, `host_ephemeral == true`, `host_token == None`) alongside
/// persistent placements in a mixed VM handover plan, allowing source VM retirement and
/// `FinishHostMigration`.
#[madsim::test]
async fn finish_vm_migration_accepts_mixed_persistent_and_ephemeral_plan() {
    mixed_plan_retires_its_source(false).await;
}

/// Going on after an abort that found some of the cells moved (`docs/operating.md`, "When only some
/// cells of a VM moved"): a plan of the rest alone, of its own secret, then the first receive asked
/// again for the receipt that its RAM's export takes.
#[madsim::test]
async fn a_vm_whose_cells_moved_in_two_plans_retires_its_source() {
    mixed_plan_retires_its_source(true).await;
}

async fn mixed_plan_retires_its_source(split: bool) {
    use cladefs::cladefsd::control::proto::{
        AbortCellHandoverRequest, FinishHostMigrationRequest, FinishVmMigrationRequest,
    };
    use cladefs::cladefsd::migration::TargetFault;

    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();

    let inc1 = nodes[0]
        .spawn(async {
            let d = serving().await;
            cladefs_core::ephemeral_host::incarnation_on(d.host())
        })
        .await
        .unwrap();
    let inc2 = nodes[1]
        .spawn(async {
            let d = serving().await;
            cladefs_core::ephemeral_host::incarnation_on(d.host())
        })
        .await
        .unwrap();

    let persistent = made_cell(&mgr, CellKind::Disk, FsyncLevel::Ordered).await;
    let (pers_seq, pers_barrier) =
        paused_writer(&nodes[0], persistent, cladefs::Commit::Ordered).await;

    let (parent, ephemeral) = fork_ephemeral(&nodes[0], &mgr).await.unwrap();
    let eph_id = CellId { tenant: 0, id: ephemeral };
    nodes[0]
        .spawn(async move {
            let g = guest().await;
            assert_eq!(g.open_cell(eph_id).await.unwrap(), ephemeral);
            g.write(cladefs::ExtentId { cell: ephemeral, sequence: 1 }, 0, &block_of(19, 1))
                .await
                .unwrap();
            g.commit(cladefs::Commit::Uploaded).await.unwrap();
            g.close();
        })
        .await
        .unwrap();

    let memory = u64::MAX - 19;
    let transfer = nodes[0]
        .spawn(async move {
            let bytes = image();
            let vm = Endpoint::new(
                CellId { tenant: 0, id: memory },
                regions(0),
                move |addr, out| {
                    let from = addr as usize;
                    out.copy_from_slice(&bytes[from..from + out.len()]);
                    Ok(())
                },
                None,
            );
            serving().await.ram_exports().start(&vm).unwrap()
        })
        .await
        .unwrap();

    let mut plan = CellHandover {
        source_memory_cell: memory,
        tenant: 0,
        secret: vec![0x42; 32],
        cells: vec![
            HandoverCell {
                cell: persistent,
                source_token: 10,
                committed: pers_barrier.committed,
                writer_epoch: pers_barrier.writer_epoch,
                target_token: 12,
                ..Default::default()
            },
            HandoverCell {
                cell: ephemeral,
                source_incarnation: inc1,
                target_incarnation: inc2,
                ..Default::default()
            },
        ],
    };
    plan.cells.sort_by_key(|c| c.cell);

    let offered = mgr.spawn(start(plan.clone(), transfer.clone())).await.unwrap();

    let key = transfer.clone();
    let (_endpoint, receiver) = nodes[1]
        .spawn(async move {
            let d = serving().await;
            let mut copy = Incoming::bind(&d, 0, regions(0), (peer(1).to_string(), key.clone()))
                .await
                .unwrap();
            let endpoint = Endpoint::new(
                CellId { tenant: 0, id: memory },
                regions(0),
                |_, _| unreachable!(),
                Some(&copy),
            );
            let mut data = vec![0xff; RAM];
            loop {
                fill(&mut copy);
                match copy.advance().unwrap() {
                    Progress::Ready { index, start, bytes } => {
                        let offset = regions(0)[index].offset as usize + start as usize;
                        data[offset..offset + bytes.len()].copy_from_slice(&bytes);
                        copy.installed(index, start);
                    }
                    Progress::Pending => madsim::time::sleep(Duration::from_millis(1)).await,
                    Progress::Done => break,
                }
            }
            assert!(data == image());
            let receiver = endpoint.clone().wait(&key).await.unwrap();
            (endpoint, receiver)
        })
        .await
        .unwrap();

    if split {
        // One's head is written with all of them staged, which ends its offer alone.
        arm(&nodes[1], Some(TargetFault::BeforeMoves)).await;
        let first = offered.clone();
        let receiving = mgr.spawn(async move { receive_cells(first).await });
        held(&nodes[1], 1).await;
        let id = CellId { tenant: 0, id: persistent };
        let found = head::read(&*bucket, id).await.unwrap().into_held().unwrap().unwrap();
        head::swap(&*bucket, id, &found, found.head.clone()).await.unwrap();
        arm(&nodes[1], None).await;
        receiving.await.unwrap().unwrap_err();
        let whole = plan.clone();
        mgr.spawn(async move {
            let mut rest = whole.clone();
            let request = AbortCellHandoverRequest { plan: Some(whole) };
            let some = connect(1).await.abort_cell_handover(request).await.unwrap_err();
            assert_eq!(some.code(), tonic::Code::AlreadyExists, "{some}");
            rest.source_memory_cell = 0;
            rest.secret = vec![0x43; 32];
            rest.cells.retain(|cell| cell.cell == persistent);
            let offered = start(rest, vec![]).await;
            receive_cells(offered).await.unwrap();
        })
        .await
        .unwrap();
    }

    let receipt = mgr
        .spawn(async move { receive_cells(offered).await.unwrap().answer.receipt })
        .await
        .unwrap();

    mgr.spawn({
        let plan = plan.clone();
        let transfer = transfer.clone();
        async move {
            let mut source = connect(1).await;
            source
                .finish_vm_migration(FinishVmMigrationRequest {
                    receipt,
                    transfer: transfer.clone(),
                    receiver,
                    plan: Some(plan),
                    peer: peer(2).to_string(),
                })
                .await
                .unwrap();
            source
                .finish_host_migration(FinishHostMigrationRequest { transfers: vec![transfer] })
                .await
                .unwrap();
        }
    })
    .await
    .unwrap();

    kill_down(nodes[0].id()).await;
    nodes[1]
        .spawn(async move {
            let g = guest().await;
            g.open_cell(CellId { tenant: 0, id: persistent }).await.unwrap();
            let got = g
                .read(cladefs::ExtentId { cell: persistent, sequence: pers_seq }, 0, 4096)
                .await
                .unwrap();
            assert!(got == block_of(77, pers_seq), "persistent disk mismatch after handover");
            g.close();

            let g = guest().await;
            assert_eq!(g.open_cell(eph_id).await.unwrap(), ephemeral);
            let inherited =
                g.read(cladefs::ExtentId { cell: parent, sequence: 1 }, 0, 4096).await.unwrap();
            assert!(inherited == block_of(99, 1), "ephemeral parent block mismatch");
            let own =
                g.read(cladefs::ExtentId { cell: ephemeral, sequence: 1 }, 0, 4096).await.unwrap();
            assert!(own == block_of(19, 1), "ephemeral own block mismatch");
            g.close();
        })
        .await
        .unwrap();
}
