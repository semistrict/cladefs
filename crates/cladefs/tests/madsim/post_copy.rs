// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The only stand-ins for guest RAM are the VMM's address space and the
//! userfaultfd installer. Tickets, peer RPCs, retries, read scheduling,
//! completion and bucket CAS operations are the daemon's own.

use super::{sim::cluster::dirs_of, wal::opened, *};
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
        control::proto::{DeleteCellRequest, PeerEndpoint, SetScopedPeersRequest},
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
        assert!(matches!(head::check_takeable(m.cell, &h, before.token, None), Err(Error::Stale)));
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
    let moving = manager.spawn(migrating(1, 2, child)).await.unwrap().unwrap();
    write(2).await.unwrap();
    let (source, key) = nodes[0]
        .spawn(async {
            let source = paused(false);
            let key = serving().await.ram_exports().start(&source).unwrap();
            (source, key)
        })
        .await
        .unwrap();
    manager.spawn(handed_over((1, 2), moving)).await.unwrap().unwrap();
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
    CellHandover, CellKind, DropCellRequest, FsyncLevel, HandoverCell, QuiesceCellHandoverRequest,
    QuiesceCellHandoverResponse, ReceiveCellHandoverRequest, ReceiveCellHandoverResponse,
    StartCellHandoverRequest,
};

/// Host 1 closes the cell of `plan` and offers it: what host 2 is asked for, to move it.
async fn start(plan: CellHandover) -> ReceiveCellHandoverRequest {
    start_at(1, plan).await
}

/// [`start`], of a cell on `host`.
pub(super) async fn start_at(host: u8, plan: CellHandover) -> ReceiveCellHandoverRequest {
    let start = StartCellHandoverRequest { plan: Some(plan.clone()) };
    let started = connect(host).await.start_cell_handover(start).await.unwrap().into_inner();
    ReceiveCellHandoverRequest {
        plan: Some(plan),
        peer: peer(host).to_string(),
        digests: started.digests,
        offers: started.offers,
    }
}

/// [`start_at`], from `mgr`.
pub(super) async fn offering(
    mgr: &madsim::runtime::NodeHandle,
    plan: &CellHandover,
    host: u8,
) -> ReceiveCellHandoverRequest {
    mgr.spawn(start_at(host, plan.clone())).await.unwrap()
}

/// A plan, its secret of `secret`s, that moves cell `cell` of tenant 0 from `tokens.0` to `tokens.1`,
/// its writer quiesced at `barrier`.
pub(super) fn placing(
    secret: u8,
    cell: u64,
    (source_token, target_token): (u64, u64),
    barrier: &QuiesceCellHandoverResponse,
) -> CellHandover {
    let moved = HandoverCell {
        cell,
        source_token,
        target_token,
        committed: barrier.committed,
        writer_epoch: barrier.writer_epoch,
        ..Default::default()
    };
    CellHandover { tenant: 0, secret: vec![secret; 32], cells: vec![moved] }
}

/// The same, of a cell that was closed long since.
fn placing_idle(secret: u8, cell: u64, tokens: (u64, u64)) -> CellHandover {
    placing(secret, cell, tokens, &QuiesceCellHandoverResponse::default())
}

/// A plan, its secret of `secret`s, that moves ephemeral cell `cell` of tenant 0 from the host of
/// incarnation `source` to that of `target`.
pub(super) fn rehoming(secret: u8, cell: u64, (source, target): (u64, u64)) -> CellHandover {
    let moved = HandoverCell {
        cell,
        source_incarnation: source,
        target_incarnation: target,
        ..Default::default()
    };
    CellHandover { tenant: 0, secret: vec![secret; 32], cells: vec![moved] }
}

/// What a host answered of the cell it received.
#[derive(Debug)]
pub(super) struct Received {
    answer: ReceiveCellHandoverResponse,
    /// It was asked once: of more, the last found the cell staged, and counts none of its bytes.
    at_once: bool,
}

/// Has host 2 receive the cell of `offered`, asked again, as a manager does, while it fails by a
/// moment's trouble with nothing moved.
async fn receive_cell(offered: ReceiveCellHandoverRequest) -> Result<Received, tonic::Status> {
    receive_cell_at(2, offered).await
}

/// [`receive_cell`], by `host`.
pub(super) async fn receive_cell_at(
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

/// [`receive_cell_at`], from `mgr`.
pub(super) async fn received(
    mgr: &madsim::runtime::NodeHandle,
    offered: &ReceiveCellHandoverRequest,
    host: u8,
) -> Result<Received, tonic::Status> {
    mgr.spawn(receive_cell_at(host, offered.clone())).await.unwrap()
}

/// What `host` answers the abort of `plan`.
pub(super) async fn abort_of(
    mgr: &madsim::runtime::NodeHandle,
    plan: &CellHandover,
    host: u8,
) -> Result<(), Option<cladefs::Errno>> {
    use cladefs::cladefsd::control::{errno, proto::AbortCellHandoverRequest};
    let request = AbortCellHandoverRequest { plan: Some(plan.clone()) };
    let aborting = async move { connect(host).await.abort_cell_handover(request).await };
    mgr.spawn(aborting).await.unwrap().map(drop).map_err(|status| errno(&status))
}

/// What `host` answers the finishing of `plan`, asked again while a seed has it fail with nothing
/// removed, as a manager does.
async fn finish_of(
    mgr: &madsim::runtime::NodeHandle,
    plan: &CellHandover,
    host: u8,
) -> Result<(), Option<cladefs::Errno>> {
    use cladefs::cladefsd::control::{errno, proto::FinishCellHandoverRequest};
    let request = FinishCellHandoverRequest { plan: Some(plan.clone()) };
    let finishing = async move {
        loop {
            match connect(host).await.finish_cell_handover(request.clone()).await {
                Err(status) if status.message().contains("the hand-over isn't finished") => {}
                answered => return answered,
            }
        }
    };
    mgr.spawn(finishing).await.unwrap().map(drop).map_err(|status| errno(&status))
}

/// Moves the closed cell of `plan` from host `source` to host `target`, whose source is not told.
async fn moved_by(
    mgr: &madsim::runtime::NodeHandle,
    plan: &CellHandover,
    (source, target): (u8, u8),
) {
    let offered = offering(mgr, plan, source).await;
    received(mgr, &offered, target).await.unwrap();
}

pub(super) async fn made_cell(
    mgr: &madsim::runtime::NodeHandle,
    kind: CellKind,
    level: FsyncLevel,
) -> u64 {
    made_uploading_every(mgr, kind, level, None).await
}

/// [`made_cell`], whose commits wait up to `interval` before they are uploaded, if it is said.
async fn made_uploading_every(
    mgr: &madsim::runtime::NodeHandle,
    kind: CellKind,
    level: FsyncLevel,
    interval: Option<Duration>,
) -> u64 {
    mgr.spawn(async move {
        let mut client = connect(1).await;
        let made = client
            .create_cell(CreateCellRequest {
                token: Some(10),
                capacity: if kind == CellKind::Sqlite { sqlite::CAPACITY } else { 64 << 20 },
                kind: kind as i32,
                fsync: level as i32,
                upload_interval_ms: interval.map(|every| every.as_millis() as u64),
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

pub(super) async fn paused_writer(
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
        let result =
            client.start_cell_handover(StartCellHandoverRequest { plan: Some(plan) }).await;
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
            .start_cell_handover(StartCellHandoverRequest { plan: Some(short) })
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
            .start_cell_handover(StartCellHandoverRequest { plan: Some(plan) })
            .await
            .unwrap_err();
        assert!(err.message().contains("ESTALE"), "{err}");
    })
    .await
    .unwrap();
    assert_eq!(head::get(&*bucket, id).await.unwrap().unwrap().swaps, after.head.swaps);
}

/// Whether the object at `key` holds a cell's data.
fn holds_data(key: &str) -> bool {
    use bucket_cell::layout::Kind;
    let kind = bucket_cell::layout::kind(key);
    matches!(kind, Kind::Segment { .. } | Kind::Extent { .. } | Kind::Checkpoint { .. })
}

/// A move waits for no upload, from the guest's pause until its source host is let go: the bucket
/// takes no commit of the VM's disks from before the guest writes them until it has read them on the
/// other host, whose copy is the only one by then, its source gone with its disk. All a move may wait
/// for in the bucket is the cells' records.
#[madsim::test]
async fn a_move_waits_for_no_upload() {
    /// Far more than any of a move's steps takes, and any backoff of its bucket's requests.
    const STEP: Duration = Duration::from_secs(60);
    /// The VM's RAM, on either host.
    const MEMORY: u64 = u64::MAX - 1;
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    // The `Wal` disk's commits are durable on this backup peer. Without one they wait for the bucket,
    // as they must, and so would the guest, whether it is moved or not.
    mgr.spawn(answers_peers(2)).await.unwrap();
    let mut disks = Vec::new();
    for level in [FsyncLevel::Ordered, FsyncLevel::Wal] {
        disks.push((made_cell(&mgr, CellKind::Disk, level).await, 0));
    }
    gate.hold_writes(Some(holds_data));
    let mut plans = Vec::new();
    for (secret, (cell, sequence)) in (91..).zip(&mut disks) {
        let writing = paused_writer(&nodes[0], *cell, cladefs::Commit::Ordered);
        let written = madsim::time::timeout(STEP, writing).await;
        let (at, barrier) = written.expect("pausing the guest waited for an upload");
        *sequence = at;
        plans.push(placing(secret, *cell, (10, 12), &barrier));
    }
    let exported = export_ram(&nodes[0], MEMORY).await;
    let manager = &mgr;
    let moving = futures::future::join_all(plans.iter().map(|plan| async move {
        let offered = offering(manager, plan, 1).await;
        received(manager, &offered, 2).await.unwrap();
    }));
    let moving = madsim::time::timeout(STEP, moving).await;
    moving.expect("the disks' hand-over waited for an upload");
    // The guest runs on the new host from here on, before all its RAM is there, and has its disks
    // open until its old host is gone.
    let opened = async || {
        let disks = disks.clone();
        let opening = nodes[1].spawn(async move {
            let mut opened = Vec::new();
            for (cell, sequence) in disks {
                let g = guest().await;
                g.open_cell(CellId { tenant: 0, id: cell }).await.unwrap();
                opened.push((g, cladefs::ExtentId { cell, sequence }));
            }
            opened
        });
        let opened = madsim::time::timeout(STEP, opening).await;
        opened.expect("opening a moved disk waited for an upload").unwrap()
    };
    let read = async |opened: Vec<(cladefs::cladefsd::guest::Guest, cladefs::ExtentId)>| {
        let reading = nodes[1].spawn(async move {
            for (g, extent) in &opened {
                let read = g.read(*extent, 0, 4096).await.unwrap();
                assert!(read == block_of(77, extent.sequence), "{extent:?} differs");
            }
            opened
        });
        let read = madsim::time::timeout(STEP, reading).await;
        read.expect("reading a moved disk waited for an upload").unwrap()
    };
    let running = read(opened().await).await;
    let receiving = receive_ram(&nodes[1], 1, MEMORY, &exported.1);
    let received = madsim::time::timeout(STEP, receiving).await;
    received.expect("the VM's RAM waited for an upload");
    let leaving = async {
        left((&nodes[0], 1), &mgr, exported, plans.iter()).await;
        let drained = async { serving().await.drain(STEP).await };
        assert_eq!(nodes[0].spawn(drained).await.unwrap(), Ok(()));
    };
    let gone = madsim::time::timeout(STEP, leaving).await;
    gone.expect("letting go of the source host waited for an upload");
    fence_host(nodes[0].id()).await;
    for (g, _) in read(running).await {
        g.close();
    }
    // Opened anew, they are read from what the new host alone keeps.
    for (g, _) in read(opened().await).await {
        g.close();
    }
    // Neither disk's commits are in the bucket yet, and they go there, from the new host, once it
    // takes them.
    let mut uploads = Vec::new();
    for (cell, _) in disks {
        let mut upload = mgr.spawn(async move {
            connect(2).await.sync_cell(SyncCellRequest { tenant: 0, cell }).await.unwrap();
        });
        let early = madsim::time::timeout(Duration::from_secs(5), &mut upload).await;
        assert!(early.is_err(), "{cell} was uploaded, so its move had no upload to wait for");
        uploads.push(upload);
    }
    gate.hold_writes(None);
    for upload in uploads {
        madsim::time::timeout(STEP, upload).await.expect("a released upload is stuck").unwrap();
    }
}

/// Exports the RAM of a paused VM on host `source`: the VM, and the ticket of its RAM.
pub(super) async fn export_ram(
    source: &madsim::runtime::NodeHandle,
    memory: u64,
) -> (Endpoint, Vec<u8>) {
    let exporting = source.spawn(async move {
        let bytes = image();
        let read = move |addr: u64, out: &mut [u8]| {
            let from = addr as usize;
            out.copy_from_slice(&bytes[from..from + out.len()]);
            Ok(())
        };
        let vm = Endpoint::new(CellId { tenant: 0, id: memory }, regions(0), read, None);
        let ticket = serving().await.ram_exports().start(&vm).unwrap();
        (vm, ticket)
    });
    exporting.await.unwrap()
}

/// Brings to host `target` all of the RAM that host `source` exports as `ticket`.
pub(super) async fn receive_ram(
    target: &madsim::runtime::NodeHandle,
    source: u8,
    memory: u64,
    ticket: &[u8],
) {
    let key = ticket.to_vec();
    let receiving = target.spawn(async move {
        let source = (peer(source).to_string(), key.clone());
        let daemon = serving().await;
        let mut copy = Incoming::bind(&daemon, 0, regions(0), source).await.unwrap();
        let of = CellId { tenant: 0, id: memory };
        let endpoint = Endpoint::new(of, regions(0), |_, _| unreachable!(), Some(&copy));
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
        endpoint.wait(&key).await.unwrap();
    });
    receiving.await.unwrap();
}

/// Has host `from`, which is `source`, forget a VM whose cells, moved by `plans`, and whose RAM are
/// all on another host. What a disk closed a moment ago left may be in use yet, for its upload: the
/// manager asks again until it isn't.
pub(super) async fn left(
    (source, from): (&madsim::runtime::NodeHandle, u8),
    mgr: &madsim::runtime::NodeHandle,
    (vm, ticket): (Endpoint, Vec<u8>),
    plans: impl Iterator<Item = &CellHandover>,
) {
    let ending = async move { serving().await.ram_exports().end(&vm, &ticket).unwrap() };
    source.spawn(ending).await.unwrap();
    for plan in plans {
        let finishing = async {
            loop {
                match finish_of(mgr, plan, from).await {
                    Err(Some(cladefs::Errno::EAGAIN)) => {
                        madsim::time::sleep(Duration::from_millis(10)).await;
                    }
                    finished => return finished,
                }
            }
        };
        let finished = madsim::time::timeout(Duration::from_secs(30), finishing).await;
        finished.expect("what the cell left stays in use").unwrap();
    }
}

/// Stops the daemon of `host` as `SIGTERM` does, which has to leave nothing undone, and the host.
async fn drained_and_gone(host: &madsim::runtime::NodeHandle) {
    let drained = async { serving().await.drain(Duration::from_secs(60)).await };
    assert_eq!(host.spawn(drained).await.unwrap(), Ok(()));
    kill_down(host.id()).await;
}

// Three VMs leave a host, each cell by a hand-over of its own, and the host drains with nothing left
// though the bucket lacks what it had not uploaded of them. One VM is stalled while the others move.
#[madsim::test]
async fn a_host_drains_once_its_vms_have_moved() {
    use cladefs::cladefsd::migration::TargetFault;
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
    let mut disks = Vec::new();
    let mut history = None;
    let mut stalled = None;
    for n in 0..=3u8 {
        // Keep one export open without a receiver until the last turn.
        let (memory, exported) = if n == 3 {
            stalled.take().unwrap()
        } else {
            let memory = u64::MAX - u64::from(n);
            let exported = export_ram(&nodes[0], memory).await;
            if n == 0 {
                stalled = Some((memory, exported));
                continue;
            }
            (memory, exported)
        };
        let mut plans = Vec::new();
        for (kind, secret) in [(CellKind::Disk, 100 + n), (CellKind::Sqlite, 110 + n)] {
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
                // The other VM also covers an idle, already closed cell.
                QuiesceCellHandoverResponse::default()
            };
            plans.push(placing(secret, cell, (10, 12), &barrier));
        }
        // Abort an attempt that failed. A lost abort reply must be
        // retryable, and neither the original token nor the tail may be lost.
        for plan in &plans {
            let secret = plan.secret.iter().map(|byte| byte + 100).collect();
            let cancelled = CellHandover { secret, ..plan.clone() };
            let mut receiving = offering(&mgr, &cancelled, 1).await;
            receiving.digests[0][0] ^= 1;
            assert!(received(&mgr, &receiving, 2).await.is_err());
            for host in [1, 1, 2] {
                assert_eq!(abort_of(&mgr, &cancelled, host).await, Ok(()));
            }
        }
        let mut moves = Vec::new();
        for plan in &plans {
            let receiving = offering(&mgr, plan, 1).await;
            assert_eq!(receiving, offering(&mgr, plan, 1).await);
            moves.push(receiving);
        }
        if n == 1 {
            let disk = CellId { tenant: 0, id: disks[0].0 };
            let head = head::get(&*bucket, disk).await.unwrap().unwrap();
            assert!(head.wal_peer.is_some(), "the test must hand over an attached source Peer WAL");
            // Lose the destination right after its moves landed, and their
            // answers. From then on it may only use its own disk.
            arm(&nodes[1], Some(TargetFault::AfterAccept)).await;
            for receiving in &moves {
                let mut wrong = receiving.clone();
                wrong.digests[0][0] ^= 1;
                assert!(received(&mgr, &wrong, 2).await.is_err());
                let err = received(&mgr, receiving, 2).await.unwrap_err();
                assert!(err.message().contains("interrupted after its move"), "{err}");
            }
            for plan in &plans {
                let moved = &plan.cells[0];
                let id = CellId { tenant: 0, id: moved.cell };
                let head = head::get(&*bucket, id).await.unwrap().unwrap();
                assert_eq!(head.token, moved.target_token);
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
        receive_ram(&nodes[1], 1, memory, &exported.1).await;
        for (plan, receiving) in plans.iter().zip(&mut moves) {
            if n == 1 {
                // Moved already, before the restart: with no access to the source.
                receiving.peer = "10.0.0.99:7001".into();
            }
            let mut wrong = receiving.clone();
            wrong.digests[0][0] ^= 1;
            // A cell that moved is here, whatever is asked of it.
            assert_eq!(received(&mgr, &wrong, 2).await.is_ok(), n == 1);
            received(&mgr, receiving, 2).await.unwrap();
            let retry = received(&mgr, receiving, 2).await.unwrap().answer;
            assert_eq!((retry.transferred_bytes, retry.reused_bytes), (0, 0));
            assert_eq!(abort_of(&mgr, plan, 1).await, Err(Some(cladefs::Errno::EEXIST)));
        }
        left((&nodes[0], 1), &mgr, exported, plans.iter()).await;
    }
    drained_and_gone(&nodes[0]).await;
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
                let mut plans = [placing_idle(81, disk, (10, 12)), placing_idle(82, db, (10, 12))];
                let copies = plans.clone().map(|plan| PreCopyCellHandoverRequest {
                    plan: Some(plan),
                    peer: peer(1).to_string(),
                    max_rounds: 2,
                    stop_below_bytes: 0,
                });
                let mut source = connect(1).await;
                let mut target = connect(2).await;
                for req in &copies {
                    let allow = AllowCellPreCopyRequest { plan: req.plan.clone() };
                    assert!(target.pre_copy_cell_handover(req.clone()).await.is_err());
                    source.allow_cell_pre_copy(allow.clone()).await.unwrap();
                    let mut wrong = req.clone();
                    wrong.plan.as_mut().unwrap().secret = vec![55; 32];
                    assert!(target.pre_copy_cell_handover(wrong).await.is_err());
                    let once = PreCopyCellHandoverRequest { max_rounds: 1, ..req.clone() };
                    let initial = target.pre_copy_cell_handover(once).await.unwrap().into_inner();
                    assert!(initial.transferred_bytes > 0);
                    let cancel = CancelCellPreCopyRequest { plan: req.plan.clone() };
                    source.cancel_cell_pre_copy(cancel.clone()).await.unwrap();
                    target.cancel_cell_pre_copy(cancel).await.unwrap();
                    assert!(target.pre_copy_cell_handover(req.clone()).await.is_err());
                    source.allow_cell_pre_copy(allow).await.unwrap();
                }
                sqlite::migration_marker(&sqlite, db_id, true).await;
                for req in &copies {
                    let warm = target.pre_copy_cell_handover(req.clone()).await.unwrap();
                    let warm = warm.into_inner();
                    assert_eq!(warm.rounds, 2);
                    assert!(warm.transferred_bytes > 0 && warm.reused_bytes > 0, "{warm:?}");
                }
                sqlite::migration_marker(&sqlite, db_id, false).await;
                let last = g.next_sequence().await.unwrap();
                g.write(cladefs::ExtentId { cell: disk, sequence: last }, 0, &block_of(77, last))
                    .await
                    .unwrap();
                g.commit(cladefs::Commit::Ordered).await.unwrap();
                for c in plans.iter_mut().flat_map(|plan| &mut plan.cells) {
                    let barrier = quiesce(c.cell).await;
                    c.writer_epoch = barrier.writer_epoch;
                    c.committed = barrier.committed;
                }
                g.close();
                Arc::into_inner(sqlite).unwrap().close();
                for (plan, req) in plans.into_iter().zip(copies) {
                    let Received { answer: installed, at_once } =
                        receive_cell(start(plan).await).await.unwrap();
                    assert!(
                        !at_once || (installed.reused_bytes > 0 && installed.transferred_bytes > 0)
                    );
                    assert!(target.pre_copy_cell_handover(req).await.is_err());
                }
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

// Crash between live rounds, then corrupt a reused chunk of one cell, and leave a file of an earlier
// round with another. Neither may reach the cell that moves, nor one move with it.
#[madsim::test]
async fn a_restarted_receiver_rechecks_a_copy_before_accepting() {
    use cladefs::cladefsd::control::proto::{AllowCellPreCopyRequest, PreCopyCellHandoverRequest};
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (mut nodes, roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    let mut plans = Vec::new();
    for (kind, secret) in [(CellKind::Disk, 91), (CellKind::Sqlite, 92)] {
        let plan = placing_idle(secret, made_cell(&mgr, kind, FsyncLevel::Ordered).await, (10, 12));
        let grant = AllowCellPreCopyRequest { plan: Some(plan.clone()) };
        mgr.spawn(async move { connect(1).await.allow_cell_pre_copy(grant).await.unwrap() })
            .await
            .unwrap();
        plans.push(plan);
    }
    let mut cold = [None; 2];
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
        for (plan, cold) in plans.iter().zip(&mut cold) {
            let copy = PreCopyCellHandoverRequest {
                plan: Some(plan.clone()),
                peer: peer(1).to_string(),
                max_rounds: 16,
                stop_below_bytes: u64::MAX,
            };
            let copied =
                mgr.spawn(async move { connect(2).await.pre_copy_cell_handover(copy).await });
            let stats = copied.await.unwrap().unwrap().into_inner();
            assert_eq!((stats.rounds, stats.reused_bytes), (1, 0));
            assert!(stats.transferred_bytes > 0);
            assert_eq!(*cold.get_or_insert(stats.transferred_bytes), stats.transferred_bytes);
        }
    }
    let bad = plans[1].cells[0].cell;
    // Those the restart left, of the rounds before it, are swept or not yet.
    let staged = cell_dirs(&nodes[1], &roots[1]).await;
    let cells: std::collections::BTreeSet<_> = staged.iter().map(|&(cell, _)| cell).collect();
    assert_eq!(cells, plans.iter().map(|plan| plan.cells[0].cell).collect());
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
    for (plan, cold) in plans.iter().zip(cold) {
        let offered = offering(&mgr, plan, 1).await;
        let id = CellId { tenant: 0, id: plan.cells[0].cell };
        if id.id == bad {
            let err = received(&mgr, &offered, 2).await.unwrap_err();
            assert!(err.message().contains("staged cell differs from source"), "{err}");
            assert_eq!(head::get(&*bucket, id).await.unwrap().unwrap().token, 10);
            received(&mgr, &offered, 2).await.unwrap();
        } else {
            let Received { answer: installed, at_once } =
                received(&mgr, &offered, 2).await.unwrap();
            assert!(
                !at_once
                    || (installed.reused_bytes > 0 && installed.transferred_bytes < cold.unwrap())
            );
        }
        let head = head::get(&*bucket, id).await.unwrap().unwrap();
        assert_eq!(head.token, 12);
        let here = cell_dirs(&nodes[1], &roots[1]).await;
        let named = |(cell, path): &(u64, PathBuf)| {
            *cell == id.id && head.copy == Some(cladefs_core::copies::at(path))
        };
        let (_, path) = here.into_iter().find(named).expect("the cell is where its head says");
        let obsolete = path.join("obsolete");
        let left = nodes[1].spawn(async move { host_fs::aio::exists(&obsolete).await.unwrap() });
        assert!(!left.await.unwrap(), "a file of an earlier round moved with the cell");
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
            start(plan).await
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
                let err = receive_cell(req.clone()).await.unwrap_err();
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
        receive_cell(request).await.unwrap();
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
    let mut plans = Vec::new();
    for (kind, secret) in [(CellKind::Disk, 31), (CellKind::Sqlite, 32)] {
        let plan = placing_idle(secret, made_cell(&mgr, kind, FsyncLevel::Ordered).await, (10, 12));
        plans.push(plan.clone());
        mgr.spawn(async move {
            let plan = Some(plan);
            let allow = AllowCellPreCopyRequest { plan: plan.clone() };
            connect(1).await.allow_cell_pre_copy(allow).await.unwrap();
            let copy = PreCopyCellHandoverRequest {
                plan,
                peer: peer(1).to_string(),
                max_rounds: 1,
                stop_below_bytes: 0,
            };
            connect(2).await.pre_copy_cell_handover(copy).await.unwrap();
        })
        .await
        .unwrap();
    }
    let plan = plans.swap_remove(0);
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
                return Some(start(closing).await);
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
        start(plan_a_prep).await;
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
        opened(|| g.open_cell(id_a)).await;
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
        start(plan_b_prep.clone()).await;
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

pub(super) async fn host_incarnation(node: &madsim::runtime::NodeHandle) -> u64 {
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
        self.check_backed_up(host, false).await;
    }

    /// The same, its backup on another host if it is `elsewhere`, which may not be reached at once.
    async fn check_backed_up(self, host: &madsim::runtime::NodeHandle, elsewhere: bool) {
        match self {
            Self::Persistent { cell, sequence } => host
                .spawn(async move {
                    let g = guest().await;
                    let opening = || g.open_cell(CellId { tenant: 0, id: cell });
                    match elsewhere {
                        true => opened(opening).await,
                        false => opening().await.unwrap(),
                    };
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

/// Makes a cell on host 1, persistent or `ephemeral`, written and closed: a plan of it to host 2, its
/// secret one of its own. A persistent one is of `level`: not `Wal` where host 2, its backup peer,
/// restarts while the cell stays on host 1, or opens it once it moved, before the plan was asked for
/// again (board 19672).
async fn written_plan(
    nodes: &[madsim::runtime::NodeHandle],
    mgr: &madsim::runtime::NodeHandle,
    ephemeral: bool,
    level: FsyncLevel,
) -> (CellHandover, Written) {
    let (mut plan, written) = if ephemeral {
        let hosts = (host_incarnation(&nodes[0]).await, host_incarnation(&nodes[1]).await);
        let tag = 30 + madsim::rand::random::<u64>() % 40;
        let (parent, cell) = write_ephemeral_cell(&nodes[0], mgr, tag).await;
        (rehoming(0x61, cell, hosts), Written::Ephemeral { parent, cell, tag })
    } else {
        let cell = made_cell(mgr, CellKind::Disk, level).await;
        let (sequence, barrier) = paused_writer(&nodes[0], cell, cladefs::Commit::Ordered).await;
        (placing(0x61, cell, (10, 12), &barrier), Written::Persistent { cell, sequence })
    };
    plan.secret[..8].copy_from_slice(&written.id().id.to_le_bytes());
    (plan, written)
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

/// The target is cut short right after its move landed, its answer lost and the source gone with it:
/// the cell is its own, persistent or ephemeral, with nothing to finish, once it is back, or running
/// on (boards 19193, 19223). Asked again, it says so, and has no use for the source. Only the backup
/// of a cell's commits that the target had itself went as it restarted: until it is asked again, it
/// doesn't open such a cell, as nobody but the plan says that what moved was whole.
#[madsim::test]
async fn moved_cells_outlive_a_target_that_died_before_it_answered() {
    use cladefs::cladefsd::migration::TargetFault;
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (mut nodes, _roots) =
        hosts_keeping(2, &bucket, Kept { extra_rw_disks: 1, ..Kept::ephemeral(2) });
    let mgr = manager();
    let mut all = Vec::new();
    // The level of the cell, ephemeral if it has none, whether its target restarts, and whether the
    // cell is opened before the target is asked again. Ephemeral cells do not survive a target
    // crash-restart (their host boot ID changes), so `restarts = true` applies to persistent cells.
    for (level, restarts, opened_first) in [
        (Some(FsyncLevel::Ordered), true, true),
        (Some(FsyncLevel::Wal), true, false),
        (Some(FsyncLevel::Wal), false, true),
        (None, false, true),
    ] {
        let (ephemeral, of_level) = (level.is_none(), level.unwrap_or(FsyncLevel::Ordered));
        let (plan, written) = written_plan(&nodes, &mgr, ephemeral, of_level).await;
        arm(&nodes[1], Some(TargetFault::AfterAccept)).await;
        let offered = offering(&mgr, &plan, 1).await;
        let err = received(&mgr, &offered, 2).await.unwrap_err();
        assert!(err.message().contains("interrupted after its move"), "{err}");
        let again = ReceiveCellHandoverRequest { peer: "10.0.0.99:7001".into(), ..offered };
        if restarts {
            restart_host(nodes[1].id()).await;
            nodes[1] = madsim::runtime::Handle::current().get_node(nodes[1].id()).unwrap();
            if opened_first {
                written.check(&nodes[1]).await;
            } else if head::get(&*bucket, written.id()).await.unwrap().unwrap().wal_peer.is_some() {
                // Not where all it wrote was uploaded in time.
                let opening = async move { guest().await.open_cell(written.id()).await.map(drop) };
                let opened = nodes[1].spawn(opening).await.unwrap();
                assert_eq!(opened, Err(cladefs::Errno::EBUSY));
            }
        }
        all.push((again, written, opened_first));
    }
    kill_down(nodes[0].id()).await;
    let target_incarnation = host_incarnation(&nodes[1]).await;
    for (again, cell, opened_first) in all {
        if opened_first {
            cell.check(&nodes[1]).await;
        }
        let first = received(&mgr, &again, 2).await.unwrap().answer;
        let second = received(&mgr, &again, 2).await.unwrap().answer;
        for answer in [first, second] {
            assert_eq!((answer.transferred_bytes, answer.reused_bytes), (0, 0));
        }
        let head = head::get(&*bucket, cell.id()).await.unwrap().unwrap();
        match cell {
            Written::Persistent { .. } => assert_eq!(head.token, 12),
            Written::Ephemeral { .. } => {
                assert_eq!(head.ephemeral_owner, Some(target_incarnation));
            }
        }
        cell.check(&nodes[1]).await;
    }
}

/// A target cut short right after its move landed, asked to take the cell by its ID and the token it
/// has it by, doesn't take it from the bucket over what it brought: what the source had not uploaded
/// would be lost.
#[madsim::test]
async fn a_cell_that_moved_is_not_made_anew_from_the_bucket() {
    use cladefs::cladefsd::{control::errno, migration::TargetFault};
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    let (plan, written) = written_plan(&nodes, &mgr, false, FsyncLevel::Wal).await;
    arm(&nodes[1], Some(TargetFault::AfterAccept)).await;
    let offered = offering(&mgr, &plan, 1).await;
    received(&mgr, &offered, 2).await.unwrap_err();
    kill_down(nodes[0].id()).await;
    let making = CreateCellRequest {
        tenant: 0,
        cell: written.id().id,
        token: Some(12),
        capacity: 64 << 20,
        kind: CellKind::Disk as i32,
        fsync: FsyncLevel::Wal as i32,
        force_drop_wal: true,
        ..Default::default()
    };
    let made = mgr.spawn(async move { connect(2).await.create_cell(making).await });
    let refused = made.await.unwrap().unwrap_err();
    assert_eq!(errno(&refused), Some(cladefs::Errno::EEXIST), "{refused}");
    written.check(&nodes[1]).await;
}

/// The target dies with cells staged, none moved: each waits, across its restart and its sweeps, for
/// its plan to be asked for again. Once the source took one back instead, with the target down, what
/// was staged of it goes.
#[madsim::test]
async fn staged_cells_wait_for_their_offer_and_no_longer() {
    use cladefs::cladefsd::migration::TargetFault;
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (mut nodes, roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    arm(&nodes[1], Some(TargetFault::BeforeMoves)).await;
    let mut moves = Vec::new();
    for (ephemeral, waits) in [(true, true), (false, true), (true, false), (false, false)] {
        let (plan, written) = written_plan(&nodes, &mgr, ephemeral, FsyncLevel::Ordered).await;
        let offered = offering(&mgr, &plan, 1).await;
        moves.push((offered, written, ephemeral, waits));
    }
    let receiving: Vec<_> =
        moves.iter().map(|(offered, ..)| mgr.spawn(receive_cell(offered.clone()))).collect();
    held(&nodes[1], receiving.len()).await;
    let here = async |node: &madsim::runtime::NodeHandle| {
        let found = cell_dirs(node, &roots[1]).await;
        found.into_iter().map(|(cell, _)| cell).collect::<std::collections::BTreeSet<_>>()
    };
    let cells = |of: &[bool]| {
        let named = moves.iter().filter(|(.., waits)| of.contains(waits));
        named.map(|(_, written, ..)| written.id().id).collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(here(&nodes[1]).await, cells(&[true, false]));

    kill_down(nodes[1].id()).await;
    for call in receiving {
        call.abort();
    }
    for (offered, _, _, waits) in &moves {
        if !waits {
            assert_eq!(abort_of(&mgr, offered.plan.as_ref().unwrap(), 1).await, Ok(()));
        }
    }
    node_local::start(nodes[1].id());
    nodes[1] = madsim::runtime::Handle::current().get_node(nodes[1].id()).unwrap();
    nodes[1].spawn(async { drop(serving().await) }).await.unwrap();
    // Past the target's sweeps of what hand-overs left: staged ephemeral copies from the pre-crash
    // boot are swept immediately (they can never land on the new boot ID), while the persistent
    // cell whose offer is still open waits.
    madsim::time::sleep(Duration::from_secs(100)).await;
    let waiting_persistent: std::collections::BTreeSet<_> = moves
        .iter()
        .filter(|(_, _, ephemeral, waits)| !ephemeral && *waits)
        .map(|(_, written, ..)| written.id().id)
        .collect();
    assert_eq!(here(&nodes[1]).await, waiting_persistent);

    for (offered, written, ephemeral, waits) in moves {
        let answer = received(&mgr, &offered, 2).await;
        if ephemeral {
            // Restarted target minted a fresh boot ID and must refuse an ephemeral plan targeting
            // its pre-crash boot ID.
            let err = answer.unwrap_err();
            assert!(
                err.message().contains("moves its cell to another host"),
                "restarted target accepted stale ephemeral boot ID: {err}"
            );
            if waits {
                assert_eq!(abort_of(&mgr, offered.plan.as_ref().unwrap(), 1).await, Ok(()));
            }
            written.check(&nodes[0]).await;
        } else if waits {
            answer.unwrap();
            written.check(&nodes[1]).await;
        } else {
            let late = answer.unwrap_err();
            assert!(
                late.message().contains("ended before its move"),
                "an offer taken back was good still: {late}"
            );
            written.check(&nodes[0]).await;
        }
    }
}

/// What a target staged for an offer that ended is never the cell, whatever becomes of the next one:
/// it moves with the older copy still beside it on the same disk, and the target is cut short once that
/// landed. Asked to abort, it says that the cell moved (board 20351).
#[madsim::test]
async fn a_target_opens_the_copy_that_moved() {
    opens_the_copy_that_moved(false, false).await;
}

#[madsim::test]
async fn a_restarted_target_opens_the_copy_that_moved() {
    opens_the_copy_that_moved(false, true).await;
}

/// The older copy is on a disk that is out as the cell moves, and back since.
#[madsim::test]
async fn a_restarted_target_opens_the_copy_that_moved_not_one_on_a_disk_come_back() {
    opens_the_copy_that_moved(true, true).await;
}

async fn opens_the_copy_that_moved(disk_out: bool, restarts: bool) {
    use cladefs::{Errno, cladefsd::migration::TargetFault};
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let kept = Kept { extra_rw_disks: u8::from(disk_out), ..Kept::ephemeral(2) };
    let (mut nodes, roots) = hosts_keeping(2, &bucket, kept);
    let mgr = manager();
    let target = nodes[1].id();
    // Ephemeral cells do not survive a target crash-restart (the target mints a fresh boot ID and
    // sweeps staged copies from the dead prior boot on startup). When `disk_out` is true the disk
    // holding the first staged copy is offline across the restart so it stays to be told apart
    // once revived; otherwise use a persistent cell so the first staged copy stays across reboot.
    let ephemeral = disk_out && !restarts;
    let (older, written) = written_plan(&nodes, &mgr, ephemeral, FsyncLevel::Ordered).await;
    let id = written.id();
    let disks = match disk_out {
        true => vec![roots[1].join("disk0"), roots[1].join("disk1")],
        false => vec![roots[1].clone()],
    };
    let tenants: Vec<_> = disks
        .iter()
        .map(|disk| disk.join("cells").join(base32_id::Padded(0).to_string()))
        .collect();
    // The target's directories of the cell, on each disk.
    let copies = async |node: &madsim::runtime::NodeHandle| {
        let tenants = tenants.clone();
        let listing = node.spawn(async move {
            host_fs::may_block(|| {
                let count = |tenant: &PathBuf| {
                    let found = match host_fs::read_dir(tenant) {
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return 0,
                        found => found.unwrap(),
                    };
                    let names =
                        found.map(|entry| entry.unwrap().file_name().to_str().unwrap().to_owned());
                    names
                        .filter_map(|name| cladefs_core::copies::parse(&name))
                        .filter(|&(cell, _)| cell == id.id)
                        .count()
                };
                tenants.iter().map(count).collect::<Vec<_>>()
            })
        });
        listing.await.unwrap()
    };

    arm(&nodes[1], Some(TargetFault::BeforeMoves)).await;
    let offered = offering(&mgr, &older, 1).await;
    let receiving = mgr.spawn(receive_cell(offered));
    held(&nodes[1], 1).await;
    let staged = copies(&nodes[1]).await;
    assert_eq!(staged.iter().sum::<usize>(), 1, "{staged:?}");
    // The whole disk goes, which the target's boot then leaves out: one whose cells alone can't be
    // read is picked for the next copy too, and refuses it (board 20528).
    let holding = &disks[staged.iter().position(|&copies| copies == 1).unwrap()];
    kill_down(target).await;
    receiving.abort();
    if disk_out {
        host_fs::faults::kill_disk(target, holding);
    }
    node_local::start(target);
    nodes[1] = madsim::runtime::Handle::current().get_node(target).unwrap();
    nodes[1].spawn(async { drop(serving().await) }).await.unwrap();
    // Its offer ends only now that the target's boot is past its sweep.
    assert_eq!(abort_of(&mgr, &older, 1).await, Ok(()));

    let extent = cladefs::ExtentId { cell: id.id, sequence: 2 };
    let writing = nodes[0].spawn(async move {
        let g = guest().await;
        g.open_cell(id).await.unwrap();
        g.write(extent, 0, &block_of(51, 2)).await.unwrap();
        g.commit(cladefs::Commit::Ordered).await.unwrap();
        g.close();
    });
    writing.await.unwrap();
    let mut newer = older.clone();
    newer.secret[31] ^= 1;
    if ephemeral {
        // The target restarted above and now has a fresh boot ID.
        newer.cells[0].target_incarnation = host_incarnation(&nodes[1]).await;
    } else {
        // The cell was reopened, committed to, and closed above, so offer it idle at its new epoch.
        newer.cells[0].committed = 0;
        newer.cells[0].writer_epoch = 0;
    }
    arm(&nodes[1], Some(TargetFault::AfterAccept)).await;
    let offered = offering(&mgr, &newer, 1).await;
    let err = received(&mgr, &offered, 2).await.unwrap_err();
    assert!(err.message().contains("interrupted after its move"), "{err}");
    if disk_out {
        host_fs::faults::revive_disk(target, holding);
    }
    assert_eq!(copies(&nodes[1]).await.iter().sum::<usize>(), 2, "no older copy to tell apart");
    if restarts {
        restart_host(target).await;
        nodes[1] = madsim::runtime::Handle::current().get_node(target).unwrap();
        nodes[1].spawn(async { drop(serving().await) }).await.unwrap();
    }
    assert_eq!(abort_of(&mgr, &newer, 2).await, Err(Some(Errno::EEXIST)));
    assert_eq!(copies(&nodes[1]).await.iter().sum::<usize>(), 1, "the older copy stays");
    written.check(&nodes[1]).await;
    let reading = nodes[1].spawn(async move {
        let g = guest().await;
        g.open_cell(id).await.unwrap();
        assert!(g.read(extent, 0, 4096).await.unwrap() == block_of(51, 2));
        g.close();
    });
    reading.await.unwrap();
}

/// The target loses its disk with a plan's cell offered to it, and comes back at the address the plan
/// names as another host. It doesn't take the cell: its source would drop the only copy, for a host
/// that is no more (board 19633). Aborted, the plan leaves the cell on its source. Nor does it copy
/// live another's cell, which its source lets it read, for a hand-over it would refuse.
#[madsim::test]
async fn a_host_in_its_targets_place_takes_no_cell() {
    use cladefs::{
        Errno,
        cladefsd::control::{
            errno,
            proto::{AllowCellPreCopyRequest, PreCopyCellHandoverRequest},
        },
    };
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (mut nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    let (plan, planned) = written_plan(&nodes, &mgr, true, FsyncLevel::Ordered).await;
    let (live, _copied) = written_plan(&nodes, &mgr, true, FsyncLevel::Ordered).await;
    let named = host_incarnation(&nodes[1]).await;
    let offered = offering(&mgr, &plan, 1).await;

    kill_down(nodes[1].id()).await;
    host_fs::lose(nodes[1].id());
    node_local::start(nodes[1].id());
    nodes[1] = madsim::runtime::Handle::current().get_node(nodes[1].id()).unwrap();
    assert_ne!(host_incarnation(&nodes[1]).await, named);

    let copying = mgr.spawn(async move {
        let allowed = AllowCellPreCopyRequest { plan: Some(live.clone()) };
        connect(1).await.allow_cell_pre_copy(allowed).await.expect("its source lets it be copied");
        let live = PreCopyCellHandoverRequest {
            plan: Some(live),
            peer: peer(1).to_string(),
            max_rounds: 1,
            stop_below_bytes: 0,
        };
        connect(2).await.pre_copy_cell_handover(live).await.map(drop)
    });
    let copied = copying.await.unwrap();
    let took = received(&mgr, &offered, 2).await.map(drop);
    assert_eq!(abort_of(&mgr, &plan, 1).await, Ok(()), "its source doesn't take it back");
    for (did, answer) in [("copied", copied), ("took", took)] {
        let refused = answer.expect_err(&format!("it {did} a cell planned for another host"));
        assert_eq!(errno(&refused), Some(Errno::ESTALE), "it {did}: {refused:?}");
        let why = "moves its cell to another host";
        assert!(refused.message().contains(why), "it {did}: {refused:?}");
    }
    planned.check(&nodes[0]).await;
}

/// A plan of several cells, as builds before took, offers none of them.
#[madsim::test]
async fn a_plan_of_two_cells_is_refused() {
    use cladefs::cladefsd::control::errno;
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    let (mut plan, first) = written_plan(&nodes, &mgr, true, FsyncLevel::Ordered).await;
    let (other, second) = written_plan(&nodes, &mgr, false, FsyncLevel::Ordered).await;
    plan.cells.extend(other.cells);
    plan.cells.sort_by_key(|moved| moved.cell);
    let starting = StartCellHandoverRequest { plan: Some(plan) };
    let started = mgr.spawn(async move { connect(1).await.start_cell_handover(starting).await });
    let refused = started.await.unwrap().unwrap_err();
    assert_eq!(errno(&refused), Some(cladefs::Errno::EINVAL));
    assert!(refused.message().contains("a plan of its own"), "{refused}");
    for written in [first, second] {
        let before = head::get(&*bucket, written.id()).await.unwrap().unwrap().swaps;
        let (moved, _) = written_plan(&nodes, &mgr, true, FsyncLevel::Ordered).await;
        moved_by(&mgr, &moved, (1, 2)).await;
        let after = head::get(&*bucket, written.id()).await.unwrap().unwrap().swaps;
        assert_eq!(after, before);
        written.check(&nodes[0]).await;
    }
}

/// A start that the abort of its plan overtook offers the cell, whose source has it for a guest still:
/// opening it there ends the offer, and no move by it lands after.
#[madsim::test]
async fn a_start_after_its_abort_keeps_the_cell_from_no_guest() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    for ephemeral in [false, true] {
        let (plan, written) = written_plan(&nodes, &mgr, ephemeral, FsyncLevel::Ordered).await;
        assert_eq!(abort_of(&mgr, &plan, 1).await, Ok(()));
        let offered = offering(&mgr, &plan, 1).await;
        written.check(&nodes[0]).await;
        let late = received(&mgr, &offered, 2).await.unwrap_err();
        assert!(late.message().contains("ended before its move"), "{late}");
        written.check(&nodes[0]).await;
    }
}

/// A persistent cell taken on its target by its ID, at the token that its plan would move it to, as its
/// move is asked for late: the target has none of what the source alone had, so it says that the plan
/// didn't move the cell, whether a guest opened it there or not. One moved by its plan says so still.
#[madsim::test]
async fn a_cell_taken_at_its_plans_token_is_not_said_to_have_moved() {
    use cladefs::cladefsd::control::errno;
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    let level = FsyncLevel::Ordered;
    // What the target has of the block that the source wrote last.
    let read_on_target = |cell: u64, sequence: u64| {
        nodes[1].spawn(async move {
            let g = guest().await;
            g.open_cell(CellId { tenant: 0, id: cell }).await.unwrap();
            let read = g.read(cladefs::ExtentId { cell, sequence }, 0, 4096).await;
            g.close();
            read
        })
    };

    // Its last commit stays the source's alone until the target takes the cell: its upload's interval
    // is an hour, and no BUGGIFY site closes its segment, or ends that interval, before then.
    bucket_cell::buggify::disable();
    let hour = Some(Duration::from_secs(3600));
    let cell = made_uploading_every(&mgr, CellKind::Disk, level, hour).await;
    let (sequence, barrier) = paused_writer(&nodes[0], cell, cladefs::Commit::Ordered).await;
    let plan = placing(0x62, cell, (10, 12), &barrier);
    let offered = offering(&mgr, &plan, 1).await;
    bucket_cell::buggify::enable(madsim::runtime::Handle::current().seed());
    let taking = CreateCellRequest {
        tenant: 0,
        cell,
        token: Some(12),
        capacity: 64 << 20,
        kind: CellKind::Disk as i32,
        fsync: level as i32,
        ..Default::default()
    };
    mgr.spawn(async move { connect(2).await.create_cell(taking).await }).await.unwrap().unwrap();
    for opened in [false, true] {
        if opened {
            let last = read_on_target(cell, sequence).await.unwrap();
            assert_eq!(last, Err(cladefs::Errno::ENOENT), "the source alone had it");
        }
        let late = received(&mgr, &offered, 2).await.unwrap_err();
        assert_eq!(errno(&late), Some(cladefs::Errno::ESTALE), "opened: {opened}: {late}");
        assert!(late.message().contains("not by this plan's move"), "opened: {opened}: {late}");
    }
    assert_eq!(abort_of(&mgr, &plan, 1).await, Err(Some(cladefs::Errno::EEXIST)));

    let (plan, written) = written_plan(&nodes, &mgr, false, level).await;
    let Written::Persistent { cell, sequence } = written else { unreachable!("asked for one") };
    let offered = offering(&mgr, &plan, 1).await;
    received(&mgr, &offered, 2).await.unwrap();
    let last = read_on_target(cell, sequence).await.unwrap();
    assert!(last.unwrap() == block_of(77, sequence));
    let again = received(&mgr, &offered, 2).await.unwrap().answer;
    assert_eq!((again.transferred_bytes, again.reused_bytes), (0, 0));
    written.check(&nodes[1]).await;
}

/// The abort of a plan whose cell was deleted says that there is no cell, on either host, offered
/// before or not: its caller has nothing to open.
#[madsim::test]
async fn an_abort_says_that_a_cell_was_deleted() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    for (ephemeral, offers) in [(false, false), (false, true), (true, false), (true, true)] {
        let (plan, written) = written_plan(&nodes, &mgr, ephemeral, FsyncLevel::Ordered).await;
        if offers {
            offering(&mgr, &plan, 1).await;
        }
        let request = DeleteCellRequest { tenant: 0, cell: written.id().id };
        let deleting = mgr.spawn(async move { connect(1).await.delete_cell(request).await });
        deleting.await.unwrap().unwrap();
        for host in [1, 2] {
            let answer = abort_of(&mgr, &plan, host).await;
            let told = format!("host {host}, ephemeral: {ephemeral}, offered: {offers}");
            assert_eq!(answer, Err(Some(cladefs::Errno::ENOENT)), "{told}");
        }
    }
}

/// A persistent cell moved, and moved on: the abort of its first move, answered late, says still that
/// it left, however often it is asked.
#[madsim::test]
async fn an_abort_says_that_a_cell_that_moved_on_left() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (_nodes, _roots) = hosts_keeping(3, &bucket, Kept::peers(3));
    let mgr = manager();
    let cell = made_cell(&mgr, CellKind::Disk, FsyncLevel::Ordered).await;
    let first = placing_idle(0x71, cell, (10, 12));
    moved_by(&mgr, &first, (1, 2)).await;
    assert_eq!(abort_of(&mgr, &first, 1).await, Err(Some(cladefs::Errno::EEXIST)));
    moved_by(&mgr, &placing_idle(0x72, cell, (12, 14)), (2, 3)).await;
    for asked in ["first", "again"] {
        let answer = abort_of(&mgr, &first, 1).await;
        assert_eq!(answer, Err(Some(cladefs::Errno::EEXIST)), "asked {asked}");
        assert_eq!(finish_of(&mgr, &first, 1).await, Ok(()), "asked {asked}");
    }
}

/// Finishing a move removes the directory that the move left at its source, of either kind of cell,
/// and no other: not the cell itself, its move not landed yet; nor the target's; nor, asked late, the
/// one that the cell came back in.
#[madsim::test]
async fn finishing_a_move_removes_only_the_copy_it_left() {
    use cladefs::Errno;
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    let (here, there) = (host_incarnation(&nodes[0]).await, host_incarnation(&nodes[1]).await);
    for ephemeral in [false, true] {
        let (away, cell) = written_plan(&nodes, &mgr, ephemeral, FsyncLevel::Ordered).await;
        let id = cell.id();
        let there_are = |source: usize, target: usize, when: &str| {
            let found = [0, 1].map(|host| dirs_of(nodes[host].id(), id).len());
            assert_eq!(found, [source, target], "{id}, {when}");
        };
        let offered = offering(&mgr, &away, 1).await;
        assert_eq!(finish_of(&mgr, &away, 1).await, Err(Some(Errno::EBUSY)), "{id}");
        there_are(1, 0, "finished too soon");
        received(&mgr, &offered, 2).await.unwrap();
        for asked in ["first", "again"] {
            assert_eq!(finish_of(&mgr, &away, 2).await, Err(Some(Errno::ESTALE)), "{asked}: {id}");
            assert_eq!(finish_of(&mgr, &away, 1).await, Ok(()), "{asked}: {id}");
            there_are(0, 1, asked);
        }
        cell.check(&nodes[1]).await;

        let placed = |secret: u8, tokens: (u64, u64), hosts: (u64, u64)| match ephemeral {
            true => rehoming(secret, id.id, hosts),
            false => placing_idle(secret, id.id, tokens),
        };
        moved_by(&mgr, &placed(0x72, (12, 14), (there, here)), (2, 1)).await;
        assert_eq!(finish_of(&mgr, &away, 1).await, Err(Some(Errno::ESTALE)), "{id}, back");
        if ephemeral {
            // Host 1 keeps the live copy; host 2's old ephemeral copy may already be swept.
            assert_eq!(dirs_of(nodes[0].id(), id).len(), 1, "{id}, finished once it came back");
            assert!(dirs_of(nodes[1].id(), id).len() <= 1, "{id}, finished once it came back");
        } else {
            there_are(1, 1, "finished once it came back");
        }
        cell.check(&nodes[0]).await;

        // Away and back once more, neither move finished: a persistent cell's two old directories
        // wait for that, and an ephemeral one's are the daemon's to sweep.
        let again = placed(0x73, (14, 16), (here, there));
        moved_by(&mgr, &again, (1, 2)).await;
        moved_by(&mgr, &placed(0x74, (16, 18), (there, here)), (2, 1)).await;
        let expected = if ephemeral { Err(Some(Errno::ESTALE)) } else { Ok(()) };
        assert_eq!(finish_of(&mgr, &again, 1).await, expected, "{id}, back again");
        assert_eq!(dirs_of(nodes[0].id(), id).len(), 1, "{id}, back again");
        cell.check(&nodes[0]).await;
    }
}

/// A move is finished only once the source's copy is gone for good: asked again after a sync of the
/// directory it was in failed, which finds no copy, the source answers only once a power loss brings
/// none back, either kind of cell's.
#[madsim::test]
async fn a_move_is_finished_once_no_power_loss_brings_its_copy_back() {
    use cladefs::Errno;
    use host_fs::{faults, may_outlive_a_crash};
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    let source = nodes[0].id();
    for ephemeral in [false, true] {
        let (plan, cell) = written_plan(&nodes, &mgr, ephemeral, FsyncLevel::Ordered).await;
        let id = cell.id();
        moved_by(&mgr, &plan, (1, 2)).await;
        let copies = dirs_of(source, id);
        let [copy] = copies.as_slice() else { panic!("{id} left {copies:?}") };
        let tenant = copy.parent().unwrap();
        faults::fail_syncs(source, tenant);
        for asked in ["first", "again"] {
            let answer = finish_of(&mgr, &plan, 1).await;
            assert_eq!(answer, Err(Some(Errno::EIO)), "{id}, asked {asked}");
            assert!(may_outlive_a_crash(source, copy), "{id}: its removal was synced");
        }
        faults::heal_syncs(source, tenant);
        assert_eq!(finish_of(&mgr, &plan, 1).await, Ok(()), "{id}");
        assert!(!may_outlive_a_crash(source, copy), "{id}: a power loss brings the copy back");
        cell.check(&nodes[1]).await;
    }
}

/// The host that got an ephemeral cell was decommissioned, its disk taken for lost: the source keeps
/// what may be all there is of the cell, however its move is finished.
#[madsim::test]
async fn a_copy_outlives_the_decommissioned_host_that_got_its_cell() {
    use cladefs::cladefsd::control::proto::DecommissionHostRequest;
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    let target = host_incarnation(&nodes[1]).await;
    let (plan, cell) = written_plan(&nodes, &mgr, true, FsyncLevel::Ordered).await;
    moved_by(&mgr, &plan, (1, 2)).await;
    kill_down(nodes[1].id()).await;
    let request = DecommissionHostRequest { incarnation: target, none_ok: false };
    let ending = mgr.spawn(async move { connect(1).await.decommission_host(request).await });
    ending.await.unwrap().unwrap();
    for asked in ["first", "again"] {
        let answer = finish_of(&mgr, &plan, 1).await;
        assert_eq!(answer, Err(Some(cladefs::Errno::ESTALE)), "asked {asked}");
        assert_eq!(dirs_of(nodes[0].id(), cell.id()).len(), 1, "asked {asked}");
    }
}

/// A persistent cell's abort asked of a host whose copy of it an earlier move left writes nothing of
/// its head, which the cell's writer, on the plan's source, would be fenced by.
#[madsim::test]
async fn an_abort_asked_where_an_old_copy_is_fences_no_writer() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(3, &bucket, Kept::peers(3));
    let mgr = manager();
    let cell = made_cell(&mgr, CellKind::Disk, FsyncLevel::Ordered).await;
    let id = CellId { tenant: 0, id: cell };
    moved_by(&mgr, &placing_idle(0x73, cell, (10, 12)), (1, 2)).await;

    let commit = move |guest: cladefs::cladefsd::guest::Guest| async move {
        let sequence = guest.next_sequence().await.unwrap();
        let extent = cladefs::ExtentId { cell, sequence };
        guest.write(extent, 0, &block_of(31, sequence)).await.unwrap();
        guest.commit(cladefs::Commit::Uploaded).await.unwrap();
        guest
    };
    let opening = async move {
        let guest = guest().await;
        guest.open_cell(id).await.unwrap();
        commit(guest).await
    };
    let writer = nodes[1].spawn(opening).await.unwrap();
    let before = head::get(&*bucket, id).await.unwrap().unwrap().swaps;
    let next = placing_idle(0x74, cell, (12, 14));
    assert_eq!(abort_of(&mgr, &next, 1).await, Ok(()));
    let after = head::get(&*bucket, id).await.unwrap().unwrap().swaps;
    assert_eq!(after, before, "an abort asked elsewhere wrote the head of an open cell");
    nodes[1].spawn(async move { commit(writer).await.close() }).await.unwrap();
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
        let (plan, written) = written_plan(&nodes, &mgr, ephemeral, FsyncLevel::Ordered).await;
        let offered = mgr.spawn(start(plan)).await.unwrap();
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
        written.check(&nodes[1]).await;
    }
}

/// A host that made a version of a cell still opens it once the cell was handed over and what it
/// left there was dropped: it looks for nothing in the directory that is gone (board 19968).
#[madsim::test]
async fn a_version_opens_where_its_cell_was_dropped() {
    use cladefs::cladefsd::control::proto::SyncCellRequest;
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
    let plan = CellHandover { tenant: 0, secret, cells: vec![moving] };
    mgr.spawn(async move {
        receive_cell(start(plan).await).await.unwrap();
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
    let (plan, written) = written_plan(&nodes, &mgr, false, FsyncLevel::Ordered).await;
    let offered = mgr.spawn(start(plan.clone())).await.unwrap();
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
    let late = mgr.spawn(async move { receive_cell(offered).await });
    let late = late.await.unwrap().unwrap_err();
    assert!(
        late.message().contains("ended before its move"),
        "an offer taken back was good still: {late}"
    );
    written.check(&nodes[0]).await;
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
    let (other, _) = written_plan(&nodes, &mgr, false, FsyncLevel::Ordered).await;
    let (plan, written) = written_plan(&nodes, &mgr, false, FsyncLevel::Ordered).await;
    let offered = mgr.spawn(start(plan.clone())).await.unwrap();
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
    let late = mgr.spawn(async move { receive_cell(offered).await });
    let late = late.await.unwrap().unwrap_err();
    assert!(
        late.message().contains("ended before its move"),
        "an offer taken back was good still: {late}"
    );
    written.check(&nodes[0]).await;
}

/// A cell that came back to the host it left, which has the directory of its first offer still. That
/// spent offer hides nothing from an abort: the late one of its own plan says that the cell is here,
/// and one of the plan that offered it anew finds the offer that stands, and ends it.
#[madsim::test]
async fn a_spent_offer_hides_neither_the_cell_nor_its_next_offer() {
    use cladefs::cladefsd::control::proto::AbortCellHandoverRequest;
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    for offered_again in [false, true] {
        let (there, written) = written_plan(&nodes, &mgr, true, FsyncLevel::Ordered).await;
        let mut back = there.clone();
        back.secret[0] ^= 1;
        let HandoverCell { source_incarnation, target_incarnation, .. } = &mut back.cells[0];
        std::mem::swap(source_incarnation, target_incarnation);
        let mut again = there.clone();
        again.secret[0] ^= 2;
        mgr.spawn(async move {
            let offered = start(there.clone()).await;
            receive_cell(offered).await.unwrap();
            let offered = start_at(2, back).await;
            receive_cell_at(1, offered).await.unwrap();
            if offered_again {
                let offered = start(again.clone()).await;
                let request = AbortCellHandoverRequest { plan: Some(again) };
                connect(1).await.abort_cell_handover(request).await.expect("not taken back");
                let late = receive_cell(offered).await.unwrap_err();
                assert!(late.message().contains("ended before its move"), "{late}");
            } else {
                let request = AbortCellHandoverRequest { plan: Some(there) };
                let late = connect(1).await.abort_cell_handover(request).await;
                late.expect("the cell is on its source, and was said to have left");
            }
        })
        .await
        .unwrap();
        written.check(&nodes[0]).await;
    }
}

/// The cells of a VM move at the same time, a plan each: something else writes one's head with all of
/// them staged, and it stays while the others move. The abort of each says whether it moved, at every
/// asking, and each is open to a guest where it is. While its offer stands, the source drops none,
/// which may be all there is of its last commits. Its manager then has the VM whole on its source,
/// each that moved brought back by a plan of its own (`docs/operating.md`).
#[madsim::test]
async fn cells_that_moved_and_one_that_did_not_are_told_apart() {
    use cladefs::{Errno, cladefsd::migration::TargetFault};
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    let (here, there) = (host_incarnation(&nodes[0]).await, host_incarnation(&nodes[1]).await);
    for stays in 0..3 {
        let mut cells = Vec::new();
        for ephemeral in [true, false, true] {
            cells.push(written_plan(&nodes, &mgr, ephemeral, FsyncLevel::Wal).await);
        }
        arm(&nodes[1], Some(TargetFault::BeforeMoves)).await;
        let receiving = cells.iter().map(|(plan, _)| {
            let (plan, mgr) = (plan.clone(), &mgr);
            async move { received(mgr, &offering(mgr, &plan, 1).await, 2).await }
        });
        let meddling = async {
            held(&nodes[1], cells.len()).await;
            for (_, cell) in &cells {
                if matches!(cell, Written::Persistent { .. }) {
                    let request = DropCellRequest { tenant: 0, cell: cell.id().id };
                    let dropped =
                        mgr.spawn(async move { connect(1).await.drop_cell(request).await });
                    let refused = dropped.await.unwrap().unwrap_err();
                    assert!(refused.message().contains("EBUSY"), "{refused}");
                }
            }
            let kept = cells[stays].1.id();
            let found = head::read(&*bucket, kept).await.unwrap().into_held().unwrap().unwrap();
            head::swap(&*bucket, kept, &found, found.head.clone()).await.unwrap();
            arm(&nodes[1], None).await;
        };
        let (answers, ()) = futures::join!(futures::future::join_all(receiving), meddling);
        for (i, ((plan, cell), answer)) in cells.iter().zip(answers).enumerate() {
            let expected = if i == stays {
                let err = answer.unwrap_err();
                assert!(err.message().contains("ended before its move"), "{err}");
                Ok(())
            } else {
                answer.unwrap();
                Err(Some(Errno::EEXIST))
            };
            for _ in 0..2 {
                assert_eq!(abort_of(&mgr, plan, 1).await, expected, "{}", cell.id());
            }
            // Host 2 has the backup of what was written on host 1.
            cell.check_backed_up(&nodes[usize::from(i != stays)], i == stays).await;
            if i != stays {
                // Or left, the old directory is beside the one that the cell comes back in.
                if madsim::rand::random() {
                    finish_of(&mgr, plan, 1).await.unwrap();
                }
                let id = cell.id().id;
                let back = match cell {
                    Written::Persistent { .. } => placing_idle(0x67, id, (12, 14)),
                    Written::Ephemeral { .. } => rehoming(0x66, id, (there, here)),
                };
                moved_by(&mgr, &back, (2, 1)).await;
                cell.check_backed_up(&nodes[0], true).await;
            }
        }
    }
}

// A VM with a cell of each kind moves, its RAM too, and the host it left drains with nothing left:
// the persistent cell's last commits, which only that host had, are the target's to upload. So it
// does if the offer of a cell ended before its move, and the same plan offered it again.
#[madsim::test]
async fn a_host_drains_once_a_vm_with_cells_of_both_kinds_has_moved() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    let (persistent, disk) = written_plan(&nodes, &mgr, false, FsyncLevel::Ordered).await;
    let (ephemeral, fork) = written_plan(&nodes, &mgr, true, FsyncLevel::Ordered).await;
    let memory = u64::MAX - 19;
    let exported = export_ram(&nodes[0], memory).await;
    // At the same time, as a manager does.
    let (first, second) =
        futures::join!(offering(&mgr, &persistent, 1), offering(&mgr, &ephemeral, 1));

    let found = head::read(&*bucket, disk.id()).await.unwrap().into_held().unwrap().unwrap();
    head::swap(&*bucket, disk.id(), &found, found.head.clone()).await.unwrap();
    let ended = received(&mgr, &first, 2).await.unwrap_err();
    assert!(ended.message().contains("ended before its move"), "{ended}");
    let first = offering(&mgr, &persistent, 1).await;

    let (first, second, ()) = futures::join!(
        received(&mgr, &first, 2),
        received(&mgr, &second, 2),
        receive_ram(&nodes[1], 1, memory, &exported.1)
    );
    first.unwrap();
    second.unwrap();
    left((&nodes[0], 1), &mgr, exported, [&persistent, &ephemeral].into_iter()).await;
    drained_and_gone(&nodes[0]).await;
    disk.check(&nodes[1]).await;
    fork.check(&nodes[1]).await;
}

/// A persistent cell moves to its target and is shredded there, still in its directory on the
/// target: a late `AbortCellHandover` of that plan asked of the target must return `EEXIST` (the
/// cell left its source), not `Ok(())`.
#[madsim::test]
async fn a_late_abort_on_the_target_after_shred_says_the_cell_left() {
    use cladefs::cladefsd::control::proto::{AbortCellHandoverRequest, ShredCellRequest};
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    let (plan, cell) = written_plan(&nodes, &mgr, false, FsyncLevel::Ordered).await;
    let id = cell.id();
    mgr.spawn(async move {
        let offered = start(plan.clone()).await;
        receive_cell(offered).await.unwrap();
        connect(2)
            .await
            .shred_cell(ShredCellRequest { tenant: id.tenant, cell: id.id })
            .await
            .expect("shredding the moved cell on its target");
        let err = connect(2)
            .await
            .abort_cell_handover(AbortCellHandoverRequest { plan: Some(plan) })
            .await
            .expect_err("late abort on target after shred must report EEXIST");
        assert!(err.message().contains("EEXIST"), "expected EEXIST, got: {err}");
    })
    .await
    .unwrap();
}

/// A restarted source whose boot sweep dropped the prior boot's `OFFERED` directory must still
/// fence the live offer in the bucket when `AbortCellHandover` returns `Ok(())`, so a target held
/// after staging cannot commit the move afterward.
#[madsim::test]
async fn a_restarted_source_abort_fences_a_staged_ephemeral_handover() {
    use cladefs::{
        Errno,
        cladefsd::{control::errno, migration::TargetFault},
    };
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (mut nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    let (plan, cell) = written_plan(&nodes, &mgr, true, FsyncLevel::Ordered).await;
    let id = cell.id();
    let source_before = plan.cells[0].source_incarnation;

    // Hold the target after staging, right before `move_cell`.
    arm(&nodes[1], Some(TargetFault::BeforeMoves)).await;
    let offered = offering(&mgr, &plan, 1).await;
    let receiving = mgr.spawn(receive_cell(offered));
    held(&nodes[1], 1).await;

    // Restart only the source on its existing disk (without decommissioning it) and wait for its
    // boot sweep to remove the prior boot's `OFFERED` directory.
    let source = nodes[0].id();
    restart_host(source).await;
    nodes[0] = madsim::runtime::Handle::current().get_node(source).unwrap();
    nodes[0].spawn(async { drop(serving().await) }).await.unwrap();
    assert_ne!(host_incarnation(&nodes[0]).await, source_before);
    assert!(
        dirs_of(source, id).is_empty(),
        "restarted source boot sweep must remove dead prior-boot offered dir"
    );

    // Aborting on the restarted source must succeed and fence the offer in the bucket.
    assert_eq!(abort_of(&mgr, &plan, 1).await, Ok(()));

    // Releasing the target must now fail with ESTALE rather than committing the move.
    arm(&nodes[1], None).await;
    let err = receiving.await.unwrap().expect_err("aborted offer must not land on target");
    assert_eq!(errno(&err), Some(Errno::ESTALE), "expected ESTALE after fenced abort, got: {err}");
    let head = bucket_cell::head::get(&*bucket, id).await.unwrap().unwrap();
    assert_eq!(
        head.ephemeral_owner,
        Some(source_before),
        "head must stay with source_before after fenced abort"
    );
}
