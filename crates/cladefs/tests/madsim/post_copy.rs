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
        self, Taking,
        handover::{self, Offer},
    },
    layout::{CellId, Decision, Fsync},
};
use cladefs::{
    cladefsd::{
        Daemon,
        control::proto::{PeerEndpoint, SetScopedPeersRequest, cladefsd_client::CladefsdClient},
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

async fn serving() -> Arc<Daemon> {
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

/// Exports the RAM of a paused VM, whose memory cell is `memory`, on `source`: its ticket.
pub(super) async fn export_ram(source: &madsim::runtime::NodeHandle, memory: u64) -> Vec<u8> {
    source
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
        .unwrap()
}

/// Brings the whole RAM that host `from` exports as `ticket` to `target`: the running VM there,
/// and its receiver ID.
pub(super) async fn receive_ram(
    target: &madsim::runtime::NodeHandle,
    from: u8,
    memory: u64,
    ticket: &[u8],
) -> (Endpoint, Vec<u8>) {
    let key = ticket.to_vec();
    target
        .spawn(async move {
            let d = serving().await;
            let mut copy = Incoming::bind(&d, 0, regions(0), (peer(from).to_string(), key.clone()))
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
        .unwrap()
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

/// A cell of `kind`, taken by a writer of its own, offered to a placement by the next token.
async fn offered(bucket: &ObjectBucket, id: u64, kind: Kind, wal: bool) -> Offer {
    let cell = CellId { tenant: TENANT, id };
    assert!(bucket_cell::lifecycle::create(bucket, cell, 1).await.unwrap());
    let taking = Taking {
        holder: id,
        token: 7,
        kind: Some(kind),
        level: Some(if wal { Fsync::Wal } else { Fsync::Ordered }),
        peer_wal_enabled: wal,
        ..Taking::default()
    };
    let found = head::read(bucket, cell).await.unwrap();
    let source = head::take(bucket, cell, found, &taking).await.unwrap();
    Offer { cell, source, holder: id + 1000, token: 8 }
}

/// Checks whose the cell of `offer` is: the source's while its hand-over is undecided (none), or as
/// it was decided.
async fn check_placement(bucket: &ObjectBucket, offer: &Offer, decided: Option<Decision>) {
    let (cell, before) = (offer.cell, &offer.source.head);
    let head = head::get(bucket, cell).await.unwrap().unwrap();
    let source = bucket_cell::states::count(bucket, cell, (before.epoch, before.holder)).await;
    let target = bucket_cell::states::count(bucket, cell, (before.epoch + 1, offer.holder)).await;
    let expected = if decided == Some(Decision::Accept) {
        assert!(matches!(source, Err(Error::Fenced)), "the source can count {cell}");
        target.unwrap();
        let taken = head::check_takeable(cell, &head, before.token, None);
        assert!(matches!(taken, Err(Error::Stale)));
        (before.epoch + 1, offer.holder, offer.token)
    } else {
        source.unwrap();
        assert!(matches!(target, Err(Error::Fenced)), "the target can count {cell}");
        (before.epoch, before.holder, before.token)
    };
    assert_eq!((head.epoch, head.holder, head.token), expected);
    assert_eq!(head.transfer.is_none(), decided.is_some());
    if decided.is_none() {
        // Even a forced WAL take at a newer token must respect the reservation.
        let forced = Taking {
            holder: offer.holder + 1,
            token: 99,
            force_drop_wal: true,
            ..Taking::default()
        };
        let found = head::read(bucket, cell).await.unwrap();
        let taken = head::take(bucket, cell, found, &forced).await;
        assert!(matches!(taken, Err(Error::Stale)));
    }
}

/// Whoever decides a hand-over crashes, the bucket failing meanwhile: what the other host is told is
/// how it ended, for good, whichever way either asks from then on. A reservation of an aborted one
/// that comes late is refused, and the cell can be handed over anew.
#[madsim::test]
async fn a_crash_and_a_bucket_outage_cannot_change_a_hand_overs_decision() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    for node in &nodes {
        node.spawn(async { drop(serving().await) }).await.unwrap();
    }
    let cases = [
        (Kind::Disk, false, Decision::Accept),
        (Kind::Disk, true, Decision::Abort),
        (Kind::Sqlite, true, Decision::Accept),
        (Kind::Memory, false, Decision::Abort),
    ];
    for (i, (kind, wal, decision)) in (1..).zip(cases) {
        let source = madsim::runtime::Handle::current().get_node(nodes[0].id()).unwrap();
        let offer = offered(&bucket, 100 + u64::from(i), kind, wal).await;
        let (cell, id) = (offer.cell, [i; 16]);
        handover::reserve(&*bucket, id, &offer).await.unwrap();
        check_placement(&bucket, &offer, None).await;
        gate.set(Odds { fail_before: 0.5, fail_after: 0.5, ..Odds::NONE });
        let store = bucket.clone();
        let deciding =
            source.spawn(async move { handover::resolve(&*store, cell, id, decision).await });
        madsim::time::sleep(Duration::from_millis(20)).await;
        kill_down(nodes[0].id()).await;
        let answered = matches!(deciding.await, Ok(Ok(_)));
        gate.set(ODDS);
        let store = bucket.clone();
        let decided = nodes[1]
            .spawn(async move {
                let (made, head) = handover::resolve(&*store, cell, id, decision).await.unwrap();
                assert!(made.is_none_or(|made| made == decision && !answered));
                for asked in [Decision::Accept, Decision::Abort] {
                    let (made, now) = handover::resolve(&*store, cell, id, asked).await.unwrap();
                    assert_eq!((made, now.swaps), (None, head.swaps));
                }
                decision
            })
            .await
            .unwrap();
        gate.set(Odds::NONE);
        check_placement(&bucket, &offer, Some(decided)).await;
        let late = handover::reserve(&*bucket, id, &offer).await;
        assert!(matches!(late, Err(Error::Fenced)), "it landed: {:?}", late.is_ok());
        if decision == Decision::Abort {
            let source = head::read(&*bucket, cell).await.unwrap().into_held().unwrap().unwrap();
            let next = [i + 10; 16];
            let again = Offer { source, ..offer };
            handover::reserve(&*bucket, next, &again).await.unwrap();
            let stale = handover::resolve(&*bucket, cell, id, Decision::Abort).await;
            assert!(matches!(stale, Err(Error::Stale)));
            handover::resolve(&*bucket, cell, next, Decision::Accept).await.unwrap();
            check_placement(&bucket, &again, Some(Decision::Accept)).await;
        }
        node_local::start(nodes[0].id());
        let source = madsim::runtime::Handle::current().get_node(nodes[0].id()).unwrap();
        source.spawn(async { drop(serving().await) }).await.unwrap();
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

use cladefs::cladefsd::{
    control::proto::{
        CellHandover, CellKind, DropCellRequest, FsyncLevel, HandoverCell,
        QuiesceCellHandoverRequest, QuiesceCellHandoverResponse, ReceiveCellHandoverRequest,
        ReceiveCellHandoverResponse, StartCellHandoverRequest,
    },
    migration::{TargetFault, target_fault},
};

/// A plan, its secret of `secret`s, that moves cell `cell` of tenant 0 from `tokens.0` to `tokens.1`.
fn placing(secret: u8, cell: u64, tokens: (u64, u64)) -> CellHandover {
    placing_quiesced(secret, cell, tokens, &QuiesceCellHandoverResponse::default())
}

/// The same, its writer quiesced at `barrier`.
fn placing_quiesced(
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
    CellHandover { source_memory_cell: 0, tenant: 0, secret: vec![secret; 32], cells: vec![moved] }
}

/// A plan, its secret of `secret`s, that moves ephemeral cell `cell` of tenant 0 from the host of
/// incarnation `source` to that of `target`.
fn rehoming(secret: u8, cell: u64, (source, target): (u64, u64)) -> CellHandover {
    let moved = HandoverCell {
        cell,
        source_incarnation: source,
        target_incarnation: target,
        ..Default::default()
    };
    CellHandover { source_memory_cell: 0, tenant: 0, secret: vec![secret; 32], cells: vec![moved] }
}

/// Has host `source` reserve the cell of `plan` for its target, a VM's whose RAM's ticket is
/// `transfer` unless that is empty: what to have the target receive.
async fn reserved(
    mgr: &madsim::runtime::NodeHandle,
    plan: &CellHandover,
    source: u8,
    transfer: &[u8],
) -> ReceiveCellHandoverRequest {
    let plan = Some(plan.clone());
    let starting = StartCellHandoverRequest { plan: plan.clone(), transfer: transfer.to_vec() };
    let started =
        mgr.spawn(async move { connect(source).await.start_cell_handover(starting).await }).await;
    let digests = started.unwrap().unwrap().into_inner().digests;
    ReceiveCellHandoverRequest { plan, digests, peer: peer(source).to_string() }
}

/// What `target` answers `receiving`, asked again while a seed loses the answer that it took the
/// cell, as a manager does: and whether one was, as the next counts no bytes.
async fn answered(
    target: &mut CladefsdClient<tonic::transport::Channel>,
    receiving: ReceiveCellHandoverRequest,
) -> Result<(ReceiveCellHandoverResponse, bool), tonic::Status> {
    let mut lost = false;
    loop {
        match target.receive_cell_handover(receiving.clone()).await {
            Err(status) if status.message().contains("its answer lost") => lost = true,
            answer => return answer.map(|installed| (installed.into_inner(), lost)),
        }
    }
}

/// What host `target` answers `receiving`.
async fn received(
    mgr: &madsim::runtime::NodeHandle,
    receiving: &ReceiveCellHandoverRequest,
    target: u8,
) -> Result<ReceiveCellHandoverResponse, tonic::Status> {
    received_counted(mgr, receiving, target).await.map(|(installed, _)| installed)
}

/// The same, and whether an answer was lost ([`answered`]).
async fn received_counted(
    mgr: &madsim::runtime::NodeHandle,
    receiving: &ReceiveCellHandoverRequest,
    target: u8,
) -> Result<(ReceiveCellHandoverResponse, bool), tonic::Status> {
    let receiving = receiving.clone();
    let answer = mgr.spawn(async move { answered(&mut connect(target).await, receiving).await });
    answer.await.unwrap()
}

/// Has the daemon of `node` stop a hand-over to it at `fault`.
async fn stopping_at(node: &madsim::runtime::NodeHandle, fault: TargetFault) {
    node.spawn(async move { target_fault(serving().await.as_ref(), Some(fault)) }).await.unwrap();
}

async fn made_cell(mgr: &madsim::runtime::NodeHandle, kind: CellKind, level: FsyncLevel) -> u64 {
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
    let barrier = connect(1)
        .await
        .quiesce_cell_handover(QuiesceCellHandoverRequest { tenant: 0, cell, source_token: 10 })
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
    // The placement token alone cannot detect this takeover.
    let forced = Taking {
        holder: 41,
        token: 10,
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
    let now = head::get(&*bucket, id).await.unwrap().unwrap();
    assert_eq!(now.swaps, after.head.swaps);
    assert!(now.transfer.is_none());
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
    let other = Taking { holder: 42, token: 10, ..Taking::default() };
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
    use cladefs::cladefsd::control::proto::{FinishHostMigrationRequest, FinishVmMigrationRequest};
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
        let plan = placing_quiesced(secret, *cell, (10, 12), &barrier);
        plans.push(CellHandover { source_memory_cell: MEMORY, ..plan });
    }
    let transfer = export_ram(&nodes[0], MEMORY).await;
    let (manager, ticket) = (&mgr, &transfer);
    let moving = futures::future::join_all(plans.iter().map(|plan| async move {
        let receiving = reserved(manager, plan, 1, ticket).await;
        received(manager, &receiving, 2).await.unwrap().receipt
    }));
    let moving = madsim::time::timeout(STEP, moving).await;
    let receipts = moving.expect("the disks' hand-over waited for an upload");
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
    let receiving = receive_ram(&nodes[1], 1, MEMORY, &transfer);
    let received = madsim::time::timeout(STEP, receiving).await;
    let (_vm, receiver) = received.expect("the VM's RAM waited for an upload");
    let finishing = mgr.spawn(async move {
        let transfers = vec![transfer.clone()];
        for (plan, receipt) in plans.into_iter().zip(receipts) {
            let vm = FinishVmMigrationRequest {
                plan: Some(plan),
                transfer: transfer.clone(),
                receiver: receiver.clone(),
                receipt,
                peer: peer(2).to_string(),
            };
            // Asked again if it fails, as its manager does.
            let finish = || async { connect(1).await.finish_vm_migration(vm.clone()).await };
            answering(1, finish).await.unwrap();
        }
        connect(1)
            .await
            .finish_host_migration(FinishHostMigrationRequest { transfers })
            .await
            .unwrap();
    });
    let finished = madsim::time::timeout(STEP, finishing).await;
    finished.expect("letting go of the source host waited for an upload").unwrap();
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

/// What host 1 answers that a cell of a VM's has moved.
async fn finished(
    mgr: &madsim::runtime::NodeHandle,
    vm: &cladefs::cladefsd::control::proto::FinishVmMigrationRequest,
) -> Result<(), tonic::Status> {
    let vm = vm.clone();
    let answer = mgr.spawn(async move { connect(1).await.finish_vm_migration(vm).await }).await;
    answer.unwrap().map(drop)
}

// The manager owns the inventory. Three VMs share two migration slots.
// The first two completions reuse one slot while the other VM is stalled.
#[madsim::test]
async fn retire_only_after_every_peer_has_ram_and_installed_cells() {
    use cladefs::cladefsd::control::proto::{FinishHostMigrationRequest, FinishVmMigrationRequest};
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
            let transfer = export_ram(&nodes[0], memory).await;
            if n == 0 {
                stalled = Some((memory, transfer));
                continue;
            }
            (memory, transfer)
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
            let plan = placing_quiesced(secret, cell, (10, 12), &barrier);
            plans.push(CellHandover { source_memory_cell: memory, ..plan });
        }
        // Abort an attempt that failed. A lost abort reply must be
        // retryable, and neither the original token nor the tail may be lost.
        for plan in &plans {
            let secret = plan.secret.iter().map(|byte| byte + 100).collect();
            let cancelled = CellHandover { secret, source_memory_cell: 0, ..plan.clone() };
            let mut receiving = reserved(&mgr, &cancelled, 1, &[]).await;
            receiving.digests[0][0] ^= 1;
            assert!(received(&mgr, &receiving, 2).await.is_err());
            for host in [1, 1, 2] {
                assert_eq!(abort_of(&mgr, &cancelled, host).await, Ok(()));
            }
        }
        // Two simultaneous moves under one tenant must not let
        // crossed RAM tickets reserve the other VM's disks.
        let start =
            StartCellHandoverRequest { plan: Some(plans[0].clone()), transfer: transfer.clone() };
        mgr.spawn(async move {
            let mut source = connect(1).await;
            let mut crossed = start.clone();
            crossed.plan.as_mut().unwrap().source_memory_cell ^= 1;
            assert!(source.start_cell_handover(crossed).await.is_err());
            let unbound = StartCellHandoverRequest { transfer: vec![], ..start };
            assert!(source.start_cell_handover(unbound).await.is_err());
        })
        .await
        .unwrap();
        let mut moves = Vec::new();
        for plan in &plans {
            let receiving = reserved(&mgr, plan, 1, &transfer).await;
            assert_eq!(receiving, reserved(&mgr, plan, 1, &transfer).await);
            moves.push(receiving);
        }
        if n == 1 {
            let disk = CellId { tenant: 0, id: disks[0].0 };
            let head = head::get(&*bucket, disk).await.unwrap().unwrap();
            assert!(head.wal_peer.is_some(), "the test must hand over an attached source Peer WAL");
            // Lose the destination after the durable decision but before
            // the install. Recovery may only use its own disk.
            stopping_at(&nodes[1], TargetFault::AfterAccept).await;
            for receiving in &moves {
                let mut wrong = receiving.clone();
                wrong.digests[0][0] ^= 1;
                assert!(received(&mgr, &wrong, 2).await.is_err());
                let err = received(&mgr, receiving, 2).await.unwrap_err();
                assert!(err.message().contains("interrupted after acceptance"), "{err}");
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
        let (endpoint, receiver) = receive_ram(&nodes[1], 1, memory, &transfer).await;
        roster.transfers.push(transfer.clone());
        let mut finishing = Vec::new();
        for (plan, receiving) in plans.iter().zip(&mut moves) {
            let mut vm = FinishVmMigrationRequest {
                receipt: vec![],
                transfer: transfer.clone(),
                receiver: receiver.clone(),
                plan: Some(plan.clone()),
                peer: peer(2).to_string(),
            };
            assert!(finished(&mgr, &vm).await.is_err(), "RAM alone retired the source");
            if n == 1 {
                // A cell taken must install without any access to the source,
                // including after restart.
                receiving.peer = "10.0.0.99:7001".into();
            }
            let mut wrong = receiving.clone();
            wrong.digests[0][0] ^= 1;
            assert!(received(&mgr, &wrong, 2).await.is_err());
            let installed = received(&mgr, receiving, 2).await.unwrap();
            let retry = received(&mgr, receiving, 2).await.unwrap();
            assert_eq!(installed.receipt, retry.receipt);
            assert_eq!((retry.transferred_bytes, retry.reused_bytes), (0, 0));
            assert_eq!(abort_of(&mgr, plan, 1).await, Err(Some(cladefs::Errno::EEXIST)));
            vm.receipt = installed.receipt;
            finishing.push(vm);
        }
        // The VM has moved once the last of its cells has, whichever that is.
        if n == 2 {
            finishing.reverse();
        }
        let sealing = || {
            let request = roster.clone();
            mgr.spawn(async move { connect(1).await.finish_host_migration(request).await })
        };
        for (i, vm) in finishing.iter().enumerate() {
            let mut wrong = vm.clone();
            wrong.receipt[0] ^= 1;
            assert!(finished(&mgr, &wrong).await.is_err());
            let mut wrong = vm.clone();
            wrong.plan.as_mut().unwrap().source_memory_cell ^= 1;
            assert!(finished(&mgr, &wrong).await.is_err());
            assert!(sealing().await.unwrap().is_err(), "sealed with cell {i} of the VM's left");
            finished(&mgr, vm).await.unwrap();
            finished(&mgr, vm).await.unwrap();
        }
        if n < 3 {
            assert!(sealing().await.unwrap().is_err(), "sealed with a VM left");
        }
        // Once released, that VM can move again. Retry and host sealing
        // cannot depend on its original receiver still being registered.
        drop(endpoint);
        completed.push(finishing);
    }
    mgr.spawn(async move {
        let mut source = connect(1).await;
        let mut stale = completed[0][0].clone();
        stale.receiver = completed[1][0].receiver.clone();
        assert!(source.finish_vm_migration(stale).await.is_err());
        for vm in completed.into_iter().flatten() {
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
                let mut plans = [placing(81, disk, (10, 12)), placing(82, db, (10, 12))];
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
                    let plan = Some(plan);
                    let starting =
                        StartCellHandoverRequest { plan: plan.clone(), transfer: vec![] };
                    let started = source.start_cell_handover(starting).await.unwrap();
                    let digests = started.into_inner().digests;
                    let receiving =
                        ReceiveCellHandoverRequest { plan, peer: peer(1).to_string(), digests };
                    let (installed, lost) = answered(&mut target, receiving).await.unwrap();
                    assert!(lost || installed.reused_bytes > 0 && installed.transferred_bytes > 0);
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
// round with another. Neither may reach what is installed, nor a cell be taken with it.
#[madsim::test]
async fn a_restarted_receiver_rechecks_a_copy_before_accepting() {
    use cladefs::cladefsd::control::proto::{AllowCellPreCopyRequest, PreCopyCellHandoverRequest};
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (mut nodes, roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    let mut plans = Vec::new();
    for (kind, secret) in [(CellKind::Disk, 91), (CellKind::Sqlite, 92)] {
        let plan = placing(secret, made_cell(&mgr, kind, FsyncLevel::Ordered).await, (10, 12));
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
    let tenant = roots[1].join("cells").join(base32_id::Padded(0).to_string());
    let bad = plans[1].cells[0].cell;
    nodes[1]
        .spawn(async move {
            host_fs::may_block(|| {
                let stages: Vec<_> = host_fs::read_dir(&tenant)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with(".staging-"))
                    .collect();
                assert_eq!(stages.len(), 2, "live files from before restart survived");
                for stage in stages {
                    if local_cell::host_cell(&stage).unwrap().id == bad {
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
        let receiving = reserved(&mgr, plan, 1, &[]).await;
        let id = CellId { tenant: 0, id: plan.cells[0].cell };
        if id.id == bad {
            let err = received(&mgr, &receiving, 2).await.unwrap_err();
            assert!(err.message().contains("staged cell differs from source"), "{err}");
            let head = head::get(&*bucket, id).await.unwrap().unwrap();
            assert_eq!((head.token, head.transfer.unwrap().decision()), (10, None));
            received(&mgr, &receiving, 2).await.unwrap();
        } else {
            let (installed, lost) = received_counted(&mgr, &receiving, 2).await.unwrap();
            assert!(
                lost || installed.reused_bytes > 0 && installed.transferred_bytes < cold.unwrap()
            );
            let obsolete = final_cell_path(&roots[1], id.id).join("obsolete");
            let left =
                nodes[1].spawn(async move { host_fs::aio::exists(&obsolete).await.unwrap() });
            assert!(!left.await.unwrap(), "a file of an earlier round was installed");
        }
        let head = head::get(&*bucket, id).await.unwrap().unwrap();
        assert_eq!((head.token, head.transfer), (12, None));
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
            let digests = src
                .start_cell_handover(StartCellHandoverRequest {
                    plan: Some(plan.clone()),
                    transfer: vec![],
                })
                .await
                .unwrap()
                .into_inner()
                .digests;
            ReceiveCellHandoverRequest { plan: Some(plan), digests, peer: peer(1).to_string() }
        })
        .await
        .unwrap();
    let tenant = roots[1].join("cells").join(base32_id::Padded(0).to_string());
    nodes[1]
        .spawn(async move {
            host_fs::may_block(|| {
                let stage = host_fs::read_dir(&tenant)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .find(|p| p.file_name().unwrap().to_string_lossy().starts_with(".staging-"))
                    .unwrap();
                let bytes = host_fs::read(stage.join(local_cell::DESCRIPTION)).unwrap();
                host_fs::write(stage.join("store.deleted"), &bytes).unwrap();
            });
        })
        .await
        .unwrap();
    let request = mgr
        .spawn(async move {
            let mut dst = connect(2).await;
            for placement in
                [DiskPlacementMode::DiskPlacementDrain, DiskPlacementMode::DiskPlacementReadWrite]
            {
                dst.set_disk_governance(SetDiskGovernanceRequest {
                    id: "disk-0".into(),
                    placement: Some(placement as i32),
                    ..Default::default()
                })
                .await
                .unwrap();
                let err = dst.receive_cell_handover(req.clone()).await.unwrap_err();
                if placement == DiskPlacementMode::DiskPlacementReadWrite {
                    assert!(err.message().contains("reserved control file"), "{err}");
                } else {
                    assert_eq!(err.code(), tonic::Code::ResourceExhausted);
                }
            }
            req
        })
        .await
        .unwrap();
    let h = head::get(&*bucket, CellId { tenant: 0, id: cell }).await.unwrap().unwrap();
    assert_eq!(h.transfer.unwrap().decision(), None);
    mgr.spawn(async move {
        answered(&mut connect(2).await, request).await.unwrap();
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
        let plan = placing(secret, made_cell(&mgr, kind, FsyncLevel::Ordered).await, (10, 12));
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
    let tenant = roots[1].join("cells").join(base32_id::Padded(0).to_string());
    let stages = nodes[1]
        .spawn(async move {
            host_fs::may_block(|| {
                host_fs::read_dir(&tenant)
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with(".staging-"))
                    .collect::<Vec<_>>()
            })
        })
        .await
        .unwrap();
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
    /// Of the closed cell, at the host that pulls it, the hand-over undecided.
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
            ReceiveCellHandoverRequest,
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
    let closing = StartCellHandoverRequest { plan: Some(plan.clone()), transfer: vec![] };
    let digests = mgr
        .spawn(async move {
            connect(2).await;
            let mut source = connect(1).await;
            if copying == Copying::ClosingIn {
                source.start_cell_handover(closing).await.unwrap().into_inner().digests
            } else {
                source.allow_cell_pre_copy(allowed).await.unwrap();
                vec![]
            }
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
            let receive =
                ReceiveCellHandoverRequest { plan: Some(live), digests, peer: peer(1).to_string() };
            connect(2).await.receive_cell_handover(receive).await.map(drop)
        })),
    };
    let tenant = roots[1].join("cells").join(base32_id::Padded(0).to_string());
    let staged = move || {
        host_fs::may_block(|| match host_fs::read_dir(&tenant) {
            Ok(entries) => entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with(".staging-"))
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
        assert_eq!(h.transfer.unwrap().decision(), None, "a cut-off copy decided the hand-over");
        mgr.spawn(async move {
            let abort = AbortCellHandoverRequest { plan: Some(abort) };
            connect(1).await.abort_cell_handover(abort).await.unwrap();
        })
        .await
        .unwrap();
    }
    let h = head::get(&*bucket, id).await.unwrap().unwrap();
    assert!(h.transfer.is_none());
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
// while a source abort before reopen still fences any in-flight prepare.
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
        src.start_cell_handover(StartCellHandoverRequest {
            plan: Some(plan_a_prep.clone()),
            transfer: vec![],
        })
        .await
        .unwrap();
        src.abort_cell_handover(AbortCellHandoverRequest { plan: Some(plan_a_prep) })
            .await
            .unwrap();
    })
    .await
    .unwrap();

    // Before reopen, a source abort on an unreserved head still fences an
    // in-flight prepare by advancing swaps; a destination abort does not.
    let swaps_closed = head::get(&*bucket, id_a).await.unwrap().unwrap().swaps;
    let plan_a_fence = plan_a.clone();
    mgr.spawn(async move {
        connect(1)
            .await
            .abort_cell_handover(AbortCellHandoverRequest { plan: Some(plan_a_fence) })
            .await
            .unwrap();
    })
    .await
    .unwrap();
    let swaps_fenced = head::get(&*bucket, id_a).await.unwrap().unwrap().swaps;
    assert!(swaps_fenced > swaps_closed, "pre-reopen source abort must fence in-flight prepare");
    let plan_a_dst = plan_a.clone();
    mgr.spawn(async move {
        connect(2)
            .await
            .abort_cell_handover(AbortCellHandoverRequest { plan: Some(plan_a_dst) })
            .await
            .unwrap();
    })
    .await
    .unwrap();
    assert_eq!(
        head::get(&*bucket, id_a).await.unwrap().unwrap().swaps,
        swaps_fenced,
        "destination abort must not swap an unreserved head"
    );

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
        let mut src = connect(1).await;
        src.start_cell_handover(StartCellHandoverRequest {
            plan: Some(plan_b_prep.clone()),
            transfer: vec![],
        })
        .await
        .unwrap();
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

/// Moves the closed cell of `plan` from host `source` to host `target`, whose source is not told.
async fn moved_by(
    mgr: &madsim::runtime::NodeHandle,
    plan: &CellHandover,
    (source, target): (u8, u8),
) {
    let receiving = reserved(mgr, plan, source, &[]).await;
    received(mgr, &receiving, target).await.unwrap();
}

/// What host `host` answers the abort of `plan`.
async fn abort_of(
    mgr: &madsim::runtime::NodeHandle,
    plan: &CellHandover,
    host: u8,
) -> Result<(), Option<cladefs::Errno>> {
    use cladefs::cladefsd::control::{errno, proto::AbortCellHandoverRequest};
    let aborting = AbortCellHandoverRequest { plan: Some(plan.clone()) };
    let answer =
        mgr.spawn(async move { connect(host).await.abort_cell_handover(aborting).await }).await;
    answer.unwrap().map(drop).map_err(|status| errno(&status))
}

// A persistent cell moved, and moved on: the abort of its first move, answered late, says that it
// knows no longer where the cell is, not that its target has it.
#[madsim::test]
async fn an_abort_says_that_a_persistent_cell_moved_on() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (_nodes, _roots) = hosts_keeping(3, &bucket, Kept::peers(3));
    let mgr = manager();
    let cell = made_cell(&mgr, CellKind::Disk, FsyncLevel::Ordered).await;
    let first = placing(0x71, cell, (10, 12));
    moved_by(&mgr, &first, (1, 2)).await;
    assert_eq!(abort_of(&mgr, &first, 1).await, Err(Some(cladefs::Errno::EEXIST)));
    moved_by(&mgr, &placing(0x72, cell, (12, 14)), (2, 3)).await;
    for asked in ["first", "again"] {
        let answer = abort_of(&mgr, &first, 1).await;
        assert_eq!(answer, Err(Some(cladefs::Errno::ESTALE)), "asked {asked}");
    }
}

// A plan of several cells, as builds before took, reserves none of them.
#[madsim::test]
async fn a_plan_of_two_cells_is_refused() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (_nodes, _roots) = hosts_keeping(1, &bucket, Kept::peers(1));
    let mgr = manager();
    let mut plan = placing(0x75, 0, (10, 12));
    plan.cells.clear();
    for _ in 0..2 {
        let cell = made_cell(&mgr, CellKind::Disk, FsyncLevel::Ordered).await;
        plan.cells.extend(placing(0x75, cell, (10, 12)).cells);
    }
    plan.cells.sort_by_key(|moved| moved.cell);
    let starting = StartCellHandoverRequest { plan: Some(plan.clone()), transfer: vec![] };
    let started = mgr.spawn(async move { connect(1).await.start_cell_handover(starting).await });
    let refused = started.await.unwrap().unwrap_err();
    assert_eq!(cladefs::cladefsd::control::errno(&refused), Some(cladefs::Errno::EINVAL));
    assert!(refused.message().contains("a plan of its own"), "{refused}");
    for moved in &plan.cells {
        let id = CellId { tenant: 0, id: moved.cell };
        assert!(head::get(&*bucket, id).await.unwrap().unwrap().transfer.is_none());
    }
}

// A persistent cell's abort asked of a host whose copy of it an earlier move left writes nothing of
// its head, which the cell's writer, on the plan's source, would be fenced by.
#[madsim::test]
async fn an_abort_asked_where_an_old_copy_is_fences_no_writer() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(3, &bucket, Kept::peers(3));
    let mgr = manager();
    let cell = made_cell(&mgr, CellKind::Disk, FsyncLevel::Ordered).await;
    let id = CellId { tenant: 0, id: cell };
    moved_by(&mgr, &placing(0x73, cell, (10, 12)), (1, 2)).await;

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
    assert_eq!(abort_of(&mgr, &placing(0x74, cell, (12, 14)), 1).await, Ok(()));
    let after = head::get(&*bucket, id).await.unwrap().unwrap().swaps;
    assert_eq!(after, before, "an abort asked elsewhere wrote the head of an open cell");
    nodes[1].spawn(async move { commit(writer).await.close() }).await.unwrap();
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

/// What host `root` staged for hand-overs, of any cell of tenant 0.
async fn staged(node: &madsim::runtime::NodeHandle, root: &std::path::Path) -> Vec<PathBuf> {
    let tenant = root.join("cells").join(base32_id::Padded(0).to_string());
    let listing = node.spawn(async move {
        serving().await;
        host_fs::may_block(|| {
            let entries = match host_fs::read_dir(&tenant) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
                entries => entries.unwrap(),
            };
            let paths = entries.map(|entry| entry.unwrap().path());
            let named = |path: &PathBuf| {
                path.file_name().unwrap().to_string_lossy().starts_with(".handover-")
            };
            paths.filter(named).collect()
        })
    });
    listing.await.unwrap()
}

fn final_cell_path(disk_root: &std::path::Path, cell: u64) -> std::path::PathBuf {
    disk_root
        .join("cells")
        .join(base32_id::Padded(0).to_string())
        .join(base32_id::Padded(cell).to_string())
}

/// Checks on `node` what [`paused_writer`] wrote last to cell `cell`, as `sequence`.
async fn verify_persistent_cell(node: &madsim::runtime::NodeHandle, cell: u64, sequence: u64) {
    node.spawn(async move {
        let g = guest().await;
        g.open_cell(CellId { tenant: 0, id: cell }).await.unwrap();
        let read = g.read(cladefs::ExtentId { cell, sequence }, 0, 4096).await.unwrap();
        assert!(read == block_of(77, sequence), "wrong extent {cell}/{sequence}");
        g.close();
    })
    .await
    .unwrap();
}

/// A persistent and an ephemeral cell, each with commits that only their host has, being moved from
/// host 1 to host 2.
struct Moving {
    nodes: Vec<madsim::runtime::NodeHandle>,
    roots: Vec<PathBuf>,
    mgr: madsim::runtime::NodeHandle,
    bucket: Arc<ObjectBucket>,
    /// The persistent one and its last extent.
    persistent: (u64, u64),
    /// The ephemeral one's parent, and it.
    ephemeral: (u64, u64),
    /// What to have the target receive, the persistent one's first.
    moves: Vec<ReceiveCellHandoverRequest>,
}

async fn both_kinds_moving() -> Moving {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    let hosts = (host_incarnation(&nodes[0]).await, host_incarnation(&nodes[1]).await);
    let cell = made_cell(&mgr, CellKind::Disk, FsyncLevel::Wal).await;
    let (sequence, barrier) = paused_writer(&nodes[0], cell, cladefs::Commit::Ordered).await;
    let ephemeral = write_ephemeral_cell(&nodes[0], &mgr, 42).await;
    let moves = vec![
        reserved(&mgr, &placing_quiesced(0x61, cell, (10, 12), &barrier), 1, &[]).await,
        reserved(&mgr, &rehoming(0x62, ephemeral.1, hosts), 1, &[]).await,
    ];
    Moving { nodes, roots, mgr, bucket, persistent: (cell, sequence), ephemeral, moves }
}

impl Moving {
    fn cells(&self) -> [CellId; 2] {
        [self.persistent.0, self.ephemeral.1].map(|id| CellId { tenant: 0, id })
    }

    /// Has the target receive both, and stop at `fault`, which `said` names.
    async fn stopped_at(&self, fault: TargetFault, said: &str) {
        stopping_at(&self.nodes[1], fault).await;
        for receiving in &self.moves {
            let err = received(&self.mgr, receiving, 2).await.unwrap_err();
            assert!(err.message().contains(said), "{err}");
        }
        assert_eq!(staged(&self.nodes[1], &self.roots[1]).await.len(), 2);
    }

    async fn restart_target(&mut self) {
        restart_host(self.nodes[1].id()).await;
        let node = madsim::runtime::Handle::current().get_node(self.nodes[1].id()).unwrap();
        node.spawn(async { drop(serving().await) }).await.unwrap();
        self.nodes[1] = node;
    }

    /// Checks that both are the target's, with all that was written to them.
    async fn check_moved(&self) {
        for id in self.cells() {
            let head = head::get(&*self.bucket, id).await.unwrap().unwrap();
            assert!(head.transfer.is_none(), "{id} is reserved still");
        }
        verify_persistent_cell(&self.nodes[1], self.persistent.0, self.persistent.1).await;
        let (parent, child) = self.ephemeral;
        verify_ephemeral_cell(&self.nodes[1], parent, child, 42).await;
    }
}

// Board 19193: a target that crashes once a cell is its own, before it installed what it staged,
// installs it as it starts, whichever the cell's kind, without its source, lost since.
#[madsim::test]
async fn a_restarted_target_installs_what_it_took() {
    let mut moving = both_kinds_moving().await;
    moving.stopped_at(TargetFault::AfterAccept, "interrupted after acceptance").await;
    for id in moving.cells() {
        let head = head::get(&*moving.bucket, id).await.unwrap().unwrap();
        assert!(head.transfer.is_none(), "a cell is given away as its hand-over is accepted");
    }
    kill_down(moving.nodes[0].id()).await;
    moving.restart_target().await;
    assert!(staged(&moving.nodes[1], &moving.roots[1]).await.is_empty());
    for id in moving.cells() {
        let installed = final_cell_path(&moving.roots[1], id.id);
        let there =
            moving.nodes[1].spawn(async move { host_fs::aio::exists(&installed).await.unwrap() });
        assert!(there.await.unwrap(), "{id} was not installed at boot");
    }
    // Its answer lost, a receive is asked again, and needs no source.
    for receiving in &moving.moves {
        let again =
            ReceiveCellHandoverRequest { peer: "10.0.0.99:7001".into(), ..receiving.clone() };
        let first = received(&moving.mgr, &again, 2).await.unwrap();
        assert_eq!((first.transferred_bytes, first.reused_bytes), (0, 0));
        assert_eq!(first.receipt, received(&moving.mgr, &again, 2).await.unwrap().receipt);
    }
    moving.check_moved().await;
}

// The same target, running still: the cell's opening installs it first. Without, it would go on from
// the bucket, and what the source had not uploaded would be lost.
#[madsim::test]
async fn a_cell_taken_opens_with_what_was_staged() {
    let moving = both_kinds_moving().await;
    moving.stopped_at(TargetFault::AfterAccept, "interrupted after acceptance").await;
    kill_down(moving.nodes[0].id()).await;
    moving.check_moved().await;
    assert!(staged(&moving.nodes[1], &moving.roots[1]).await.is_empty());
}

// Nor does the same target, asked to take the cell by its ID, by the token it has it by, take it from
// the bucket over what it staged.
#[madsim::test]
async fn a_cell_taken_is_not_made_anew_from_the_bucket() {
    let moving = both_kinds_moving().await;
    moving.stopped_at(TargetFault::AfterAccept, "interrupted after acceptance").await;
    kill_down(moving.nodes[0].id()).await;
    let making = CreateCellRequest {
        tenant: 0,
        cell: moving.persistent.0,
        token: Some(12),
        capacity: 64 << 20,
        kind: CellKind::Disk as i32,
        fsync: FsyncLevel::Wal as i32,
        force_drop_wal: true,
        ..Default::default()
    };
    let made = moving.mgr.spawn(async move { connect(2).await.create_cell(making).await });
    let refused = made.await.unwrap().unwrap_err();
    assert_eq!(cladefs::cladefsd::control::errno(&refused), Some(cladefs::Errno::EEXIST));
    moving.check_moved().await;
}

/// Renames each of `paths`, on a disk of `node`'s, from its first to its second.
async fn renamed(node: &madsim::runtime::NodeHandle, paths: Vec<(PathBuf, PathBuf)>) {
    let renaming = async move {
        for (from, to) in paths {
            host_fs::aio::rename(&from, &to).await.unwrap();
            host_fs::aio::sync_dir(to.parent().unwrap()).await.unwrap();
        }
    };
    node.spawn(renaming).await.unwrap();
}

/// What becomes of a hand-over that a build before left accepted, before its target, upgraded, boots.
#[derive(Clone, Copy, PartialEq)]
enum Meanwhile {
    Nothing,
    /// The target is asked again, and crashes once it gave itself the cell.
    AskedAgain,
    /// The source is asked to abort it.
    Aborted,
    /// The target is asked again while what it staged is not to be found, then the source by mistake.
    AskedWithoutTheStage,
}

// A build before staged a persistent cell under a name that says no holder, and wrote that the
// hand-over was accepted before it gave the cell away. Its target, upgraded, finishes that: at boot,
// or asked again, and then crashed between the two, when only the stage's name says that it is the
// cell's. An abort leaves the reservation, without which nothing would.
async fn installs_what_the_build_before_took(meanwhile: Meanwhile) {
    let mut moving = both_kinds_moving().await;
    moving.stopped_at(TargetFault::BeforeAccept, "interrupted before acceptance").await;
    for stage in staged(&moving.nodes[1], &moving.roots[1]).await {
        let name = stage.file_name().unwrap().to_str().unwrap();
        let fields: Vec<&str> = name.split('-').take(3).collect();
        let old = stage.with_file_name(fields.join("-"));
        renamed(&moving.nodes[1], vec![(stage, old)]).await;
    }
    for id in moving.cells() {
        handover::leave_decided(&*moving.bucket, id, Decision::Accept).await.unwrap();
    }
    match meanwhile {
        Meanwhile::Nothing => {}
        Meanwhile::AskedAgain => {
            moving.stopped_at(TargetFault::AfterAccept, "interrupted after acceptance").await;
        }
        Meanwhile::Aborted => {
            for receiving in &moving.moves {
                let answer = abort_of(&moving.mgr, receiving.plan.as_ref().unwrap(), 1).await;
                assert_eq!(answer, Err(Some(cladefs::Errno::EEXIST)));
            }
        }
        Meanwhile::AskedWithoutTheStage => {
            let stages = staged(&moving.nodes[1], &moving.roots[1]).await;
            let aside = |stage: &PathBuf| {
                let name = stage.file_name().unwrap().to_str().unwrap();
                (stage.clone(), stage.with_file_name(format!("aside{name}")))
            };
            let away: Vec<_> = stages.iter().map(aside).collect();
            let back = away.iter().cloned().map(|(stage, aside)| (aside, stage)).collect();
            renamed(&moving.nodes[1], away).await;
            for (id, receiving) in moving.cells().into_iter().zip(&moving.moves) {
                for asked in [2, 1] {
                    received(&moving.mgr, receiving, asked).await.unwrap_err();
                    let head = head::get(&*moving.bucket, id).await.unwrap().unwrap();
                    assert!(head.transfer.is_some(), "{id} given away by host {asked}");
                }
            }
            renamed(&moving.nodes[1], back).await;
        }
    }
    kill_down(moving.nodes[0].id()).await;
    moving.restart_target().await;
    moving.check_moved().await;
    assert!(staged(&moving.nodes[1], &moving.roots[1]).await.is_empty());
}

#[madsim::test]
async fn an_upgraded_target_installs_what_the_build_before_took() {
    installs_what_the_build_before_took(Meanwhile::Nothing).await;
}

#[madsim::test]
async fn an_upgraded_target_asked_again_and_crashed_installs_it_too() {
    installs_what_the_build_before_took(Meanwhile::AskedAgain).await;
}

#[madsim::test]
async fn an_upgraded_target_installs_what_its_source_could_not_abort() {
    installs_what_the_build_before_took(Meanwhile::Aborted).await;
}

#[madsim::test]
async fn an_upgraded_target_without_its_copy_leaves_the_cell_reserved() {
    installs_what_the_build_before_took(Meanwhile::AskedWithoutTheStage).await;
}

// A start that its abort overtook reserves nothing: the abort answered that the cell stays.
#[madsim::test]
async fn a_start_after_its_abort_reserves_nothing() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (_nodes, _roots) = hosts_keeping(2, &bucket, Kept::peers(2));
    let mgr = manager();
    let cell = made_cell(&mgr, CellKind::Disk, FsyncLevel::Ordered).await;
    let plan = placing(0x76, cell, (10, 12));
    assert_eq!(abort_of(&mgr, &plan, 1).await, Ok(()));
    let starting = StartCellHandoverRequest { plan: Some(plan), transfer: vec![] };
    let started = mgr.spawn(async move { connect(1).await.start_cell_handover(starting).await });
    let refused = started.await.unwrap().unwrap_err();
    assert_eq!(cladefs::cladefsd::control::errno(&refused), Some(cladefs::Errno::ESTALE));
    let id = CellId { tenant: 0, id: cell };
    assert!(head::get(&*bucket, id).await.unwrap().unwrap().transfer.is_none());
    moved_by(&mgr, &placing(0x77, cell, (10, 12)), (1, 2)).await;
}

// One of a target's disks holds what an aborted hand-over staged of an ephemeral cell, and is offline
// as the next one comes: that is refused until the disk is back, or a boot would install the older
// copy as the cell.
#[madsim::test]
async fn a_target_with_a_disk_offline_takes_no_cell() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let kept = Kept { extra_rw_disks: 1, ..Kept::ephemeral(2) };
    let (nodes, roots) = hosts_keeping(2, &bucket, kept);
    let mgr = manager();
    let hosts = (host_incarnation(&nodes[0]).await, host_incarnation(&nodes[1]).await);
    let target = nodes[1].id();
    let running = || madsim::runtime::Handle::current().get_node(target).unwrap();
    let (parent, cell) = write_ephemeral_cell(&nodes[0], &mgr, 42).await;

    let aborted = rehoming(0x78, cell, hosts);
    let receiving = reserved(&mgr, &aborted, 1, &[]).await;
    stopping_at(&nodes[1], TargetFault::BeforeAccept).await;
    received(&mgr, &receiving, 2).await.unwrap_err();
    let disks = [0, 1].map(|disk| roots[1].join(format!("disk{disk}")));
    let first = staged(&nodes[1], &disks[0]).await;
    let holding = &disks[usize::from(first.is_empty())];
    assert_eq!(staged(&nodes[1], holding).await.len(), 1);
    kill_down(target).await;
    assert_eq!(abort_of(&mgr, &aborted, 1).await, Ok(()));

    host_fs::faults::kill_disk(target, holding);
    node_local::start(target);
    let receiving = reserved(&mgr, &rehoming(0x79, cell, hosts), 1, &[]).await;
    let refused = received(&mgr, &receiving, 2).await.unwrap_err();
    assert_eq!(cladefs::cladefsd::control::errno(&refused), Some(cladefs::Errno::EIO));

    host_fs::faults::revive_disk(target, holding);
    restart_host(target).await;
    received(&mgr, &receiving, 2).await.unwrap();
    for disk in &disks {
        assert!(staged(&running(), disk).await.is_empty());
    }
    verify_ephemeral_cell(&running(), parent, cell, 42).await;
}

// Board 19193: a target started again keeps what it staged for a hand-over that is undecided, as
// does its reaper, and drops what it staged for one aborted meanwhile.
#[madsim::test]
async fn a_restarted_target_keeps_what_is_undecided_and_drops_what_was_aborted() {
    let mut moving = both_kinds_moving().await;
    let hosts =
        (host_incarnation(&moving.nodes[0]).await, host_incarnation(&moving.nodes[1]).await);
    moving.stopped_at(TargetFault::BeforeAccept, "interrupted before acceptance").await;
    let undecided = staged(&moving.nodes[1], &moving.roots[1]).await;
    let (parent, cell) = write_ephemeral_cell(&moving.nodes[0], &moving.mgr, 61).await;
    let aborting = rehoming(0x65, cell, hosts);
    let receiving = reserved(&moving.mgr, &aborting, 1, &[]).await;
    assert!(received(&moving.mgr, &receiving, 2).await.is_err());
    assert_eq!(staged(&moving.nodes[1], &moving.roots[1]).await.len(), 3);
    // Crash the target before the abort, so that its live reaper cannot
    // drop the stage ahead of the boot (board 19223).
    kill_down(moving.nodes[1].id()).await;
    assert_eq!(abort_of(&moving.mgr, &aborting, 1).await, Ok(()));
    node_local::start(moving.nodes[1].id());
    moving.nodes[1] = madsim::runtime::Handle::current().get_node(moving.nodes[1].id()).unwrap();
    // As it booted, then once its reaper has run (a tick is at most 75 s).
    for wait in [0, 100] {
        madsim::time::sleep(Duration::from_secs(wait)).await;
        let mut left = staged(&moving.nodes[1], &moving.roots[1]).await;
        left.sort();
        let mut expected = undecided.clone();
        expected.sort();
        assert_eq!(left, expected, "after {wait} s");
    }
    for receiving in &moving.moves {
        received(&moving.mgr, receiving, 2).await.unwrap();
    }
    moving.check_moved().await;
    verify_ephemeral_cell(&moving.nodes[0], parent, cell, 61).await;
}

// A VM's cells move at the same time, and one can't, `stuck` of [`Moving::moves`]: the manager starts
// the VM on neither host until it has moved the other back, by a plan of its own, and nothing is lost.
async fn a_vm_goes_back_whole(stuck: usize) {
    let moving = both_kinds_moving().await;
    let mgr = &moving.mgr;
    let (here, there) =
        (host_incarnation(&moving.nodes[0]).await, host_incarnation(&moving.nodes[1]).await);
    let mut moves = moving.moves.clone();
    moves[stuck].digests[0][0] ^= 1;
    let (first, second) = futures::join!(received(mgr, &moves[0], 2), received(mgr, &moves[1], 2));
    let answers = [first, second];
    let expected = [Ok(()), Err(Some(cladefs::Errno::EEXIST))];
    for (i, receiving) in moves.iter().enumerate() {
        assert_eq!(answers[i].is_err(), i == stuck, "{:?}", answers[i]);
        let answer = abort_of(mgr, receiving.plan.as_ref().unwrap(), 1).await;
        assert_eq!(answer, expected[usize::from(i != stuck)]);
    }
    let ((persistent, sequence), (parent, ephemeral)) = (moving.persistent, moving.ephemeral);
    let back = if stuck == 0 {
        rehoming(0x66, ephemeral, (there, here))
    } else {
        // Its source has the copy it moved from still, in the way of the one to come.
        let dropping = DropCellRequest { tenant: 0, cell: persistent };
        let dropped = mgr.spawn(async move { connect(1).await.drop_cell(dropping).await });
        dropped.await.unwrap().unwrap();
        placing(0x67, persistent, (12, 14))
    };
    moved_by(mgr, &back, (2, 1)).await;
    verify_persistent_cell(&moving.nodes[0], persistent, sequence).await;
    verify_ephemeral_cell(&moving.nodes[0], parent, ephemeral, 42).await;
}

#[madsim::test]
async fn a_vm_goes_back_whole_if_its_persistent_cell_cannot_move() {
    a_vm_goes_back_whole(0).await;
}

#[madsim::test]
async fn a_vm_goes_back_whole_if_its_ephemeral_cell_cannot_move() {
    a_vm_goes_back_whole(1).await;
}

/// Board 19194: `FinishVmMigration` (`handover::confirmed` -> `handover::check`) must accept
/// ephemeral placements (`token == 0`, `host_ephemeral == true`, `host_token == None`) beside
/// persistent ones of the same VM. Its source VM retires once both have moved, not before.
#[madsim::test]
async fn a_vm_with_cells_of_both_kinds_finishes_with_its_last() {
    use cladefs::cladefsd::control::proto::{FinishHostMigrationRequest, FinishVmMigrationRequest};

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
    let transfer = export_ram(&nodes[0], memory).await;

    let plans = [
        placing_quiesced(0x42, persistent, (10, 12), &pers_barrier),
        rehoming(0x43, ephemeral, (inc1, inc2)),
    ]
    .map(|plan| CellHandover { source_memory_cell: memory, ..plan });
    // At the same time, as a manager does.
    let (first, second) = futures::join!(
        reserved(&mgr, &plans[0], 1, &transfer),
        reserved(&mgr, &plans[1], 1, &transfer)
    );

    let (_endpoint, receiver) = receive_ram(&nodes[1], 1, memory, &transfer).await;

    let sealing = || {
        let request = FinishHostMigrationRequest { transfers: vec![transfer.clone()] };
        mgr.spawn(async move { connect(1).await.finish_host_migration(request).await })
    };
    let (first, second) = futures::join!(received(&mgr, &first, 2), received(&mgr, &second, 2));
    for (plan, installed) in plans.into_iter().zip([first, second]) {
        assert!(sealing().await.unwrap().is_err(), "retired with a cell of the VM's unfinished");
        let vm = FinishVmMigrationRequest {
            receipt: installed.unwrap().receipt,
            transfer: transfer.clone(),
            receiver: receiver.clone(),
            plan: Some(plan),
            peer: peer(2).to_string(),
        };
        finished(&mgr, &vm).await.unwrap();
    }
    sealing().await.unwrap().unwrap();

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
