// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A writer whose write of the cell's head landed, and whose answer was lost, can't know which backup
//! peer the head names: it leaves the peer it was naming its replica, which the cell's next host
//! reads (`abort_only_before_cas`, docs/design/peer-wal.md).

use super::{
    ATTACH_WITHIN, RemoveFailpoint, WalLatencyGuard, create_wal_disk, host_index_for_addr,
    lose_writer_with_a_tail, open_cell_retrying, take_wal_cell, take_wal_request,
    wait_for_attached_peer, wait_head_wal_peer_cleared, wal_block,
};
use crate::{Bound, Kept, connect, daemon_on, guest, hosts_keeping, manager};
use bucket_cell::faults::{Odds, Seeded, SeededBackend};
use bucket_cell::layout::{CellId, Record, WalPeer};
use bucket_cell::object_bucket::ObjectBucket;
use bucket_cell::spec_trace::{PeerWalEventKind, PeerWalRecorder};
use cladefs::cladefsd::guest::Guest;
use futures::stream::BoxStream;
use madsim::runtime::NodeHandle;
use madsim::task::NodeId;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

/// The host cut off from the bucket, if one is.
type CutHost = watch::Sender<Option<NodeId>>;
/// Told of each write of the cell's head that landed, before its writer is: the writer's node, what
/// it wrote, and the cut, which it may change.
type OnHead = Box<dyn FnMut(NodeId, &Record, &CutHost) + Send>;

/// [`super::world`]'s bucket, which one host can be cut off from while the others reach it. A cut
/// host's requests wait, as on a connection that carries nothing, and go on once it is mended; one
/// already at the bucket lands, and its answer is lost.
struct Reach {
    bucket: SeededBackend,
    cut: CutHost,
    on_head: Mutex<Option<(CellId, OnHead)>>,
}

impl Reach {
    fn world() -> (Arc<ObjectBucket>, Arc<Self>) {
        let _ = cladefs::cladefsd::logging::to_stderr();
        bucket_cell::buggify::enable(madsim::runtime::Handle::current().seed());
        drop(bucket_cell::buggify::violations());
        let objects = Arc::new(object_store::memory::InMemory::new());
        let seeded = Arc::new(Seeded::new(objects, madsim::rand::random(), Odds::NONE));
        madsim::task::spawn(seeded.gate().schedule(crate::SCHEDULED_EVERY));
        let reach = Arc::new(Self {
            bucket: SeededBackend(seeded),
            cut: watch::Sender::new(None),
            on_head: Mutex::default(),
        });
        (Arc::new(ObjectBucket::new(reach.clone(), "")), reach)
    }

    fn cut_off(&self, host: Option<NodeId>) {
        self.cut.send_replace(host);
    }

    fn on_head(&self, cell: CellId, told: impl FnMut(NodeId, &Record, &CutHost) + Send + 'static) {
        *self.on_head.lock().unwrap() = Some((cell, Box::new(told)));
    }

    async fn reached(&self) {
        let node = madsim::plugin::node();
        // This has the sender, so it isn't dropped while this waits.
        let _ = self.cut.subscribe().wait_for(|cut| *cut != Some(node)).await;
    }

    fn answered<T>(&self, answer: object_store::Result<T>) -> object_store::Result<T> {
        if *self.cut.borrow() != Some(madsim::plugin::node()) {
            return answer;
        }
        Err(object_store::Error::Generic { store: "Reach", source: "the answer is lost".into() })
    }
}

impl std::fmt::Debug for Reach {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Reach")
    }
}

impl std::fmt::Display for Reach {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Reach")
    }
}

#[async_trait::async_trait]
impl ObjectStore for Reach {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.reached().await;
        let bytes: Vec<u8> = payload.iter().flat_map(|part| part.to_vec()).collect();
        let put = self.bucket.put_opts(location, payload, opts).await;
        if put.is_ok()
            && let Some((cell, told)) = &mut *self.on_head.lock().unwrap()
            && location.as_ref() == bucket_cell::layout::head(*cell)
        {
            let record = Record::decode(*cell, &bytes).expect("a head written decodes");
            told(madsim::plugin::node(), &record, &self.cut);
        }
        self.answered(put)
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.reached().await;
        self.answered(self.bucket.put_multipart_opts(location, opts).await)
    }

    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        self.reached().await;
        self.answered(self.bucket.get_opts(location, options).await)
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        self.bucket.delete_stream(locations)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.bucket.list(prefix)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.reached().await;
        self.answered(self.bucket.list_with_delimiter(prefix).await)
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.reached().await;
        self.answered(self.bucket.copy_opts(from, to, options).await)
    }
}

/// Every host's control API answers.
pub(super) async fn all_serve(mgr: &NodeHandle, count: u8) {
    mgr.spawn(async move {
        for host in 1..=count {
            let _ = connect(host).await;
        }
    })
    .await
    .unwrap();
}

/// Commits one block to `cell`, and notes it in `answered` once the guest is answered.
async fn commit_block(g: &Guest, cell: u64, tag: u64, answered: &mut BTreeMap<u64, Vec<u8>>) {
    let seq = g.next_sequence().await.unwrap();
    let bytes = wal_block(tag, seq, 4096);
    g.write(cladefs::ExtentId { cell, sequence: seq }, 0, &bytes).await.unwrap();
    g.commit(cladefs::Commit::Ordered).await.unwrap();
    answered.insert(seq, bytes);
}

/// Which of `expected` the guest `g` can't read back of `cell`, which it has open, and why.
async fn unread_by(g: &Guest, cell: u64, expected: &BTreeMap<u64, Vec<u8>>) -> Vec<(u64, String)> {
    let mut unread = Vec::new();
    for (&sequence, want) in expected {
        match g.read(cladefs::ExtentId { cell, sequence }, 0, want.len() as u64).await {
            Ok(got) if got == *want => {}
            Ok(_) => unread.push((sequence, "other bytes".to_owned())),
            Err(errno) => unread.push((sequence, format!("{errno:?}"))),
        }
    }
    unread
}

/// [`unread_by`] a guest of `node` that opens `cell` for it.
pub(super) async fn unread(
    node: &NodeHandle,
    cell: u64,
    expected: BTreeMap<u64, Vec<u8>>,
) -> Vec<(u64, String)> {
    node.spawn(async move {
        let g = guest().await;
        let bound = Bound::new(Duration::from_secs(30));
        while let Err(errno) = g.open_cell(CellId { tenant: 0, id: cell }).await {
            assert!(!bound.passed(), "the cell doesn't open to be read: {errno:?}, {bound}");
            madsim::time::sleep(Duration::from_millis(50)).await;
        }
        let unread = unread_by(&g, cell, &expected).await;
        g.close();
        unread
    })
    .await
    .unwrap()
}

/// Once `writer` has heard all it will, it never asked `peer`, which the head may name, to drop its
/// replica of `cell`: whether the request would have come too late to matter, or been lost.
async fn assert_never_asked_to_drop(
    recorder: &PeerWalRecorder,
    writer: NodeId,
    cell: CellId,
    peer: &WalPeer,
) {
    madsim::time::sleep(Duration::from_secs(10)).await;
    let asked = recorder.snapshot().into_iter().find(|event| {
        event.cell == Some(cell)
            && event.host == node_local::node_id_u64(writer)
            && matches!(event.kind, PeerWalEventKind::SendDropReplica {
                backup_inc, writer_epoch, ..
            } if peer.names(writer_epoch, backup_inc))
    });
    assert!(asked.is_none(), "the writer asked {peer:?} to drop: {asked:?}");
}

/// How a replica a taker was to read ended.
struct Fate {
    /// The taker fenced it, before it went.
    fenced: bool,
    /// How long after the taker's head landed.
    after: Duration,
}

impl std::fmt::Display for Fate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { fenced, after } = self;
        let how = if *fenced { "fenced" } else { "gone, not fenced" };
        write!(f, "{how} {after:?} after the taker's head")
    }
}

/// What comes first of the replica of `cell` on `peer`, its taker's head landing as `taken` is set.
async fn replicas_fate(peer: NodeId, cell: CellId, taken: Arc<AtomicBool>) -> Fate {
    let daemon = daemon_on(peer).unwrap();
    let mut since: Option<madsim::time::Instant> = None;
    loop {
        if taken.load(Ordering::SeqCst) {
            since.get_or_insert_with(madsim::time::Instant::now);
        }
        let after = since.map_or(Duration::ZERO, |since| since.elapsed());
        let held = daemon.peer_wal_store().unwrap().held_replicas();
        match held.iter().find(|replica| replica.cell == cell) {
            None => return Fate { fenced: false, after },
            Some(held) if held.promised_epoch > held.writer_epoch => {
                return Fate { fenced: true, after };
            }
            Some(_) => madsim::time::sleep(Duration::from_micros(50)).await,
        }
    }
}

/// When the writer, cut off from the bucket, reaches it again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mended {
    /// As the taker's head lands.
    AsTaken,
    /// As the taker's head lands, whose first reads of the peer fail (`peer_wal.fence_lost`): the
    /// taker asks again, and takes the cell anew.
    AsTakenItsFirstReadsFailing,
    /// Once the taker has the cell whole.
    OnceTakenWhole,
}

/// A backup drains, its writer hands the cell to another, and the head's write lands, its answer
/// lost as the writer is cut off from the bucket: it goes on answering commits by both peers. A
/// fourth host then takes the cell, whose head names the second peer: that has to have each commit
/// answered, whatever the writer makes of the taker's head when it reaches the bucket again.
async fn a_handoffs_answer_is_lost(mended: Mended) {
    const HOSTS: u8 = 4;
    const TAIL: u64 = 4;
    let _latency = WalLatencyGuard::nvme();
    let recorder = PeerWalRecorder::start();
    let (bucket, reach) = Reach::world();
    let (nodes, _roots) = hosts_keeping(HOSTS, &bucket, Kept::peer_wal(HOSTS));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let node = |host: u8| nodes[usize::from(host) - 1].clone();
    let mgr = manager();
    all_serve(&mgr, HOSTS).await;
    let cell = create_wal_disk(&mgr).await;
    let id = CellId { tenant: 0, id: cell };

    let landed = Arc::new(AtomicBool::new(false));
    let handed = Arc::clone(&landed);
    let (started_tx, started_rx) = futures::channel::oneshot::channel();
    let (tail_tx, tail_rx) = futures::channel::oneshot::channel();
    let _writer = nodes[0].spawn(async move {
        let g = guest().await;
        assert!(open_cell_retrying(&g, cell).await);
        let (mut before, mut across) = (BTreeMap::new(), BTreeMap::new());
        commit_block(&g, cell, 200, &mut before).await;
        started_tx.send(()).unwrap();
        while !handed.load(Ordering::SeqCst) {
            commit_block(&g, cell, 201, &mut before).await;
            madsim::time::sleep(Duration::from_millis(25)).await;
        }
        for step in 0..TAIL {
            commit_block(&g, cell, 300 + step, &mut across).await;
        }
        tail_tx.send((before, across)).unwrap();
        std::future::pending::<()>().await;
        g.close();
    });
    started_rx.await.unwrap();
    let first = wait_for_attached_peer(&bucket, cell, ATTACH_WITHIN).await;
    let b1 = host_index_for_addr(&first.addr, HOSTS);

    // The hand-off's write lands, and its writer never hears of it.
    let writer_node = nodes[0].id();
    let (told, drained) = (Arc::clone(&landed), first.clone());
    reach.on_head(id, move |by, head, cut| {
        if by == writer_node && head.wal_peer.as_ref().is_some_and(|peer| *peer != drained) {
            told.store(true, Ordering::SeqCst);
            cut.send_replace(Some(writer_node));
        }
    });
    let draining = node(b1).id();
    let drain = node(b1)
        .spawn(async move { daemon_on(draining).unwrap().drain(Duration::from_secs(600)).await });
    let (before, across) = madsim::time::timeout(Duration::from_secs(40), tail_rx)
        .await
        .expect("SETUP: no commit is answered across the hand-off")
        .unwrap();
    assert_eq!(*reach.cut.borrow(), Some(writer_node), "SETUP: the writer reaches the bucket");
    let head = bucket_cell::head::get(&*bucket, id).await.unwrap().unwrap();
    let second = head.wal_peer.clone().expect("the hand-off landed");
    let b2 = host_index_for_addr(&second.addr, HOSTS);
    let taker = (2..=HOSTS).find(|host| ![b1, b2].contains(host)).unwrap();

    // The taker's head lands.
    let taken = Arc::new(AtomicBool::new(false));
    let moved = Arc::clone(&taken);
    let (taker_node, peer_node) = (node(taker).id(), node(b2).id());
    if mended == Mended::AsTakenItsFirstReadsFailing {
        bucket_cell::buggify::force("peer_wal.fence_lost");
    }
    reach.on_head(id, move |by, _, cut| {
        if by != taker_node || moved.swap(true, Ordering::SeqCst) {
            return;
        }
        if mended != Mended::OnceTakenWhole {
            cut.send_replace(None);
        }
    });
    let fate = madsim::task::spawn(replicas_fate(peer_node, id, Arc::clone(&taken)));
    let taking = mgr.spawn(async move { take_wal_cell(taker, cell, 20, false).await });
    if mended == Mended::AsTakenItsFirstReadsFailing {
        let bound = Bound::new(Duration::from_secs(20));
        while !taken.load(Ordering::SeqCst) {
            assert!(!bound.passed(), "SETUP: the taker's head never lands, {bound}");
            madsim::time::sleep(Duration::from_millis(1)).await;
        }
        madsim::time::sleep(Duration::from_secs(2)).await;
        // No site is forced any more.
        bucket_cell::buggify::enable(madsim::runtime::Handle::current().seed());
    }
    let took = taking.await.unwrap();
    took.unwrap_or_else(|status| panic!("the cell isn't taken: {status}"));
    let fate = fate.await.unwrap();
    if mended == Mended::OnceTakenWhole {
        reach.cut_off(None);
        madsim::time::sleep(Duration::from_secs(10)).await;
    }

    let answered = across.len();
    let lost = unread(&node(taker), cell, across).await;
    let lost_before = unread(&node(taker), cell, before).await;
    eprintln!("OUTCOME {mended:?}: {} of {answered} lost, replica {fate}", lost.len());
    assert!(
        fate.fenced && lost.is_empty() && lost_before.is_empty(),
        "host {taker} took the cell without an error, and lacks {lost:?} of the {answered} commits \
         its guest was answered across the hand-off from host {b1} to {b2}, and {lost_before:?} \
         from before; the end of host {b2}'s replica: {fate}"
    );
    assert_never_asked_to_drop(&recorder, writer_node, id, &second).await;
    // The guest idles on, and its writer can take nothing off the head any more.
    let drained = madsim::time::timeout(Duration::from_secs(60), drain).await;
    let drained = drained.expect("the first peer waits for a writer that was taken from").unwrap();
    assert!(drained.is_ok(), "{drained:?}");
}

#[madsim::test]
async fn a_handoff_whose_answer_is_lost_keeps_the_peer_the_head_names() {
    a_handoffs_answer_is_lost(Mended::AsTaken).await;
}

#[madsim::test]
async fn a_handoff_whose_answer_is_lost_keeps_the_peer_a_taker_failed_to_read() {
    a_handoffs_answer_is_lost(Mended::AsTakenItsFirstReadsFailing).await;
}

/// The control of the two above.
#[madsim::test]
async fn a_handoff_whose_answer_is_lost_until_the_cell_is_taken_loses_nothing() {
    a_handoffs_answer_is_lost(Mended::OnceTakenWhole).await;
}

/// The head names a backup peer that runs on without the cell's replica, the only copy of what the
/// guest was answered (board 20613): the cell's next host is refused it, and told that waiting is no
/// use, rather than have it without those commits and hear of nothing. Told to drop them, it has it.
#[madsim::test]
async fn a_cell_whose_named_replica_is_gone_is_refused() {
    const HOSTS: u8 = 3;
    let _latency = WalLatencyGuard::nvme();
    let (bucket, faults) = crate::world();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(HOSTS, &bucket, Kept::peer_wal(HOSTS));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    all_serve(&mgr, HOSTS).await;
    let cell = create_wal_disk(&mgr).await;
    let (_, attached) = lose_writer_with_a_tail(&nodes, &bucket, &faults, cell).await;
    let peer = host_index_for_addr(&attached.addr, HOSTS);
    let taker = (2..=HOSTS).find(|host| *host != peer).unwrap();

    // No code lets go of it while the head names it: this stands for a fault that does.
    let node = nodes[usize::from(peer) - 1].clone();
    let store = daemon_on(node.id()).unwrap().peer_wal_store().unwrap().clone();
    let id = CellId { tenant: 0, id: cell };
    let gone = async move { store.drop_replica(id, attached.incarnation, attached.epoch).await };
    node.spawn(gone).await.unwrap().unwrap();

    let take =
        |token, force| mgr.spawn(async move { take_wal_cell(taker, cell, token, force).await });
    // Until it is told: a taker that doesn't reach the peer is told to wait (`peer_wal.fence_lost`).
    let bound = Bound::new(Duration::from_secs(120));
    loop {
        let refused = take(20, false).await.unwrap();
        let refused = refused.expect_err("the cell opens without its commits");
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition, "{refused}");
        if refused.message().contains("no longer has them") {
            break;
        }
        assert!(!bound.passed(), "the taker is never told that they are gone, {bound}: {refused}");
    }
    take(21, true).await.unwrap().expect("the cell is taken, its commits dropped");
}

/// As [`a_handoffs_answer_is_lost`], of the write that names a cell's first peer: no commit is
/// answered by that peer, and the cell's next host, whose head names it, finds its replica there
/// all the same.
#[madsim::test]
async fn an_attach_whose_answer_is_lost_keeps_the_peer_the_head_names() {
    const HOSTS: u8 = 3;
    let _latency = WalLatencyGuard::nvme();
    let recorder = PeerWalRecorder::start();
    let (bucket, reach) = Reach::world();
    let (nodes, _roots) = hosts_keeping(HOSTS, &bucket, Kept::peer_wal(HOSTS));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let node = |host: u8| nodes[usize::from(host) - 1].clone();
    let mgr = manager();
    all_serve(&mgr, HOSTS).await;
    let cell = create_wal_disk(&mgr).await;
    let id = CellId { tenant: 0, id: cell };

    let landed = Arc::new(AtomicBool::new(false));
    let (told, writer_node) = (Arc::clone(&landed), node(1).id());
    reach.on_head(id, move |by, head, cut| {
        if by == writer_node && head.wal_peer.is_some() {
            told.store(true, Ordering::SeqCst);
            cut.send_replace(Some(writer_node));
        }
    });
    let (heard_tx, heard_rx) = futures::channel::oneshot::channel();
    let _writer = node(1).spawn(async move {
        let g = guest().await;
        assert!(open_cell_retrying(&g, cell).await);
        let sequence = g.next_sequence().await.unwrap();
        let extent = cladefs::ExtentId { cell, sequence };
        g.write(extent, 0, &wal_block(200, sequence, 4096)).await.unwrap();
        // The peer isn't the head's as far as its writer knows, and the taker then fences it.
        let ended = g.commit(cladefs::Commit::Ordered).await;
        assert!(ended.is_err(), "a commit was answered by a peer its writer never attached");
        heard_tx.send(()).unwrap();
        std::future::pending::<()>().await;
        g.close();
    });
    let bound = Bound::new(ATTACH_WITHIN);
    while !landed.load(Ordering::SeqCst) {
        assert!(!bound.passed(), "SETUP: the writer names no peer, {bound}");
        madsim::time::sleep(Duration::from_millis(1)).await;
    }
    let head = bucket_cell::head::get(&*bucket, id).await.unwrap().unwrap();
    let named = head.wal_peer.expect("the attach landed");
    let peer = host_index_for_addr(&named.addr, HOSTS);
    let taker = (2..=HOSTS).find(|host| *host != peer).unwrap();

    let taken = Arc::new(AtomicBool::new(false));
    let (moved, taker_node) = (Arc::clone(&taken), node(taker).id());
    reach.on_head(id, move |by, _, cut| {
        if by == taker_node && !moved.swap(true, Ordering::SeqCst) {
            cut.send_replace(None);
        }
    });
    let fate = madsim::task::spawn(replicas_fate(node(peer).id(), id, taken));
    let took = mgr.spawn(async move { take_wal_cell(taker, cell, 20, false).await });
    let took = took.await.unwrap();
    let fate = fate.await.unwrap();
    eprintln!("OUTCOME attach: taken {took:?}, replica {fate}");
    assert!(
        fate.fenced && took.is_ok(),
        "host {taker} took the cell from host 1: {took:?}; its head named host {peer}, whose \
         replica ended so: {fate}"
    );
    let heard = madsim::time::timeout(Duration::from_secs(60), heard_rx).await;
    heard.expect("SETUP: the writer never hears that its attach failed").unwrap();
    assert_never_asked_to_drop(&recorder, writer_node, id, &named).await;
}

/// As [`a_cell_whose_named_replica_is_gone_is_refused`], its writer alive, and the only one left
/// with what its guest was answered: the taker is refused before it fences that writer, which then
/// uploads it all.
#[madsim::test]
async fn a_writer_whose_named_replica_is_gone_is_not_fenced() {
    const HOSTS: u8 = 3;
    let _latency = WalLatencyGuard::nvme();
    let (bucket, reach) = Reach::world();
    let (nodes, _roots) = hosts_keeping(HOSTS, &bucket, Kept::peer_wal(HOSTS));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let node = |host: u8| nodes[usize::from(host) - 1].clone();
    let mgr = manager();
    all_serve(&mgr, HOSTS).await;
    let cell = create_wal_disk(&mgr).await;
    let id = CellId { tenant: 0, id: cell };

    let (attached_tx, attached_rx) = futures::channel::oneshot::channel();
    let (tail_tx, tail_rx) = futures::channel::oneshot::channel();
    let (done_tx, done_rx) = futures::channel::oneshot::channel();
    let (close_tx, close_rx) = futures::channel::oneshot::channel::<()>();
    let writer = node(1).spawn(async move {
        let g = guest().await;
        assert!(open_cell_retrying(&g, cell).await);
        let mut answered = BTreeMap::new();
        commit_block(&g, cell, 200, &mut answered).await;
        attached_tx.send(()).unwrap();
        tail_rx.await.unwrap();
        for step in 0..3 {
            commit_block(&g, cell, 300 + step, &mut answered).await;
        }
        done_tx.send(answered).unwrap();
        close_rx.await.unwrap();
        g.close();
    });
    attached_rx.await.unwrap();
    let attached = wait_for_attached_peer(&bucket, cell, ATTACH_WITHIN).await;
    reach.cut_off(Some(node(1).id()));
    tail_tx.send(()).unwrap();
    let answered = madsim::time::timeout(Duration::from_secs(15), done_rx).await;
    let answered = answered.expect("SETUP: the peer answers no commit").unwrap();

    let peer = host_index_for_addr(&attached.addr, HOSTS);
    let taker = (2..=HOSTS).find(|host| *host != peer).unwrap();
    let store = daemon_on(node(peer).id()).unwrap().peer_wal_store().unwrap().clone();
    let (inc, epoch) = (attached.incarnation, attached.epoch);
    let gone = async move { store.drop_replica(id, inc, epoch).await };
    node(peer).spawn(gone).await.unwrap().unwrap();

    let refused = mgr.spawn(async move { take_wal_cell(taker, cell, 20, false).await });
    let refused = refused.await.unwrap().expect_err("the cell opens without its commits");
    assert!(refused.message().contains("no longer has them"), "{refused}");
    let head = bucket_cell::head::get(&*bucket, id).await.unwrap().unwrap();
    assert_eq!(head.epoch, epoch, "the refused taker fenced the writer");

    reach.cut_off(None);
    close_tx.send(()).unwrap();
    writer.await.unwrap();
    wait_head_wal_peer_cleared(&bucket, cell, Duration::from_secs(30)).await.unwrap();
    mgr.spawn(async move { take_wal_cell(taker, cell, 21, false).await }).await.unwrap().unwrap();
    let lost = unread(&node(taker), cell, answered).await;
    assert!(lost.is_empty(), "{lost:?}");
}

/// A taker takes the cell, and asks the backup its head names for its replica only once another took
/// it, had the bucket take all that the backup held, and the replica is dropped: nothing is lost, and
/// the first isn't told that it is.
#[madsim::test]
async fn a_taker_taken_from_is_not_told_of_a_loss() {
    const HOSTS: u8 = 4;
    let _latency = WalLatencyGuard::nvme();
    let (bucket, reach) = Reach::world();
    // The late taker reaches the peer, and is refused by it alone.
    bucket_cell::buggify::disable();
    let (nodes, _roots) = hosts_keeping(HOSTS, &bucket, Kept::peer_wal(HOSTS));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let node = |host: u8| nodes[usize::from(host) - 1].clone();
    let mgr = manager();
    all_serve(&mgr, HOSTS).await;
    let cell = create_wal_disk(&mgr).await;
    let faults = reach.bucket.0.gate();
    let (expected, attached) = lose_writer_with_a_tail(&nodes, &bucket, &faults, cell).await;
    let peer = host_index_for_addr(&attached.addr, HOSTS);
    let mut takers = (2..=HOSTS).filter(|host| *host != peer);
    let (late, second) = (takers.next().unwrap(), takers.next().unwrap());

    // The late one's host stops once it has the cell, as it is about to ask the peer.
    let (sim, late_node) = (madsim::runtime::Handle::current().seed(), node(late).id());
    let (took_tx, took_rx) = futures::channel::oneshot::channel();
    let took_tx = Mutex::new(Some(took_tx));
    let _fence = RemoveFailpoint("peer_wal::fence");
    fail::cfg_callback("peer_wal::fence", move || {
        let handle = madsim::runtime::Handle::current();
        if (handle.seed(), madsim::plugin::node()) == (sim, late_node)
            && let Some(took) = took_tx.lock().unwrap().take()
        {
            handle.pause(late_node);
            took.send(()).unwrap();
        }
    })
    .unwrap();
    let taking = mgr.spawn(async move {
        connect(late).await.create_cell(take_wal_request(cell, 20, false)).await.map(drop)
    });
    took_rx.await.unwrap();
    mgr.spawn(async move { take_wal_cell(second, cell, 21, false).await }).await.unwrap().unwrap();
    wait_head_wal_peer_cleared(&bucket, cell, Duration::from_secs(30)).await.unwrap();
    // Its `Drop` may be lost: the peer then sweeps the replica itself.
    let daemon = daemon_on(node(peer).id()).unwrap();
    let bound = Bound::new(Duration::from_secs(120));
    while daemon.peer_wal_store().unwrap().active_count() > 0 {
        assert!(!bound.passed(), "SETUP: the peer keeps its replica, {bound}");
        madsim::time::sleep(Duration::from_millis(50)).await;
    }
    madsim::runtime::Handle::current().resume(late_node);

    let refused = taking.await.unwrap().expect_err("a taker taken from has the cell");
    eprintln!("OUTCOME late taker: {}", refused.message());
    let errno = cladefs::cladefsd::control::errno(&refused);
    assert_eq!(errno, Some(cladefs::Errno::EROFS), "nothing is lost: {refused}");
    let lost = unread(&node(second), cell, expected).await;
    assert!(lost.is_empty(), "{lost:?}");
}
