// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! An ephemeral cell's promotion, its host lost or its disk failing half-way, and beside a
//! hand-over of the cell.

use super::post_copy::{
    host_incarnation, serving, start, verify_ephemeral_cell, write_ephemeral_cell,
};
use super::*;
use bucket_cell::faults::Odds;
use bucket_cell::layout::{CellId, Head};
use bucket_cell::testing::collect_until_quiet;
use cladefs::Errno;
use cladefs::cladefsd::control::errno;
use cladefs::cladefsd::control::proto::{
    AbortEphemeralPromotionRequest, CellHandover, CellKind, DecommissionHostRequest,
    DeleteCellRequest, DropCellRequest, HandoverCell, ListEphemeralHostsRequest,
    PrepareEphemeralPromotionRequest, PromoteEphemeralCellRequest, ReceiveCellHandoverRequest,
    StartCellHandoverRequest,
};
use futures::stream::BoxStream;
use madsim::rand::Rng as _;
use object_store::memory::InMemory;
use object_store::path::Path as Location;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult,
};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

/// A token that no host's daemon has.
const PREPARED_AT: u64 = 777;

fn id(cell: u64) -> CellId {
    CellId { tenant: 0, id: cell }
}

async fn prepare(host: u8, cell: u64, token: u64) -> Result<(), tonic::Status> {
    let request = PrepareEphemeralPromotionRequest { tenant: 0, cell, token };
    connect(host).await.prepare_ephemeral_promotion(request).await.map(drop)
}

async fn promote(host: u8, cell: u64, token: u64) -> Result<(), tonic::Status> {
    let request = PromoteEphemeralCellRequest { tenant: 0, cell, token };
    connect(host).await.promote_ephemeral_cell(request).await.map(drop)
}

async fn abort(host: u8, cell: u64) -> Result<(), tonic::Status> {
    let request = AbortEphemeralPromotionRequest { tenant: 0, cell };
    connect(host).await.abort_ephemeral_promotion(request).await.map(drop)
}

/// Takes `cell` from the bucket to `host`, at the placement of `token`.
async fn take(host: u8, cell: u64, token: u64) -> Result<(), Errno> {
    calling(host, || async move {
        let request = CreateCellRequest {
            tenant: 0,
            cell,
            capacity: 1 << 24,
            kind: CellKind::Disk.into(),
            token: Some(token),
            ..Default::default()
        };
        connect(host).await.create_cell(request).await
    })
    .await
    .map(drop)
}

/// A bucket's objects that stop a promotion between the two writes of its cut-over: the first, of the
/// cell's state, landed, and the second, of its record, held as it comes.
#[derive(Debug, Default)]
struct MidCutOver {
    objects: Arc<InMemory>,
    /// The cell whose cut-over is stopped, once.
    cell: Mutex<Option<CellId>>,
    held: Notify,
    released: Notify,
}

impl MidCutOver {
    /// The bucket itself, which no fault or hold is on.
    fn raw(&self) -> ObjectBucket {
        ObjectBucket::new(self.objects.clone(), "")
    }

    async fn head(&self, cell: u64) -> Head {
        bucket_cell::head::get(&self.raw(), id(cell)).await.unwrap().unwrap()
    }

    fn stop(&self, cell: u64) {
        *self.cell.lock().unwrap() = Some(id(cell));
    }

    /// Holds the write of `key`, if it is the one to be held.
    async fn hold(&self, key: &str) {
        let Some(cell) = *self.cell.lock().unwrap() else { return };
        if key != bucket_cell::layout::head(cell) {
            return;
        }
        let head = bucket_cell::head::get(&self.raw(), cell).await.unwrap().unwrap();
        if head.end > 0 && head.promoting.is_some() {
            *self.cell.lock().unwrap() = None;
            self.held.notify_one();
            self.released.notified().await;
        }
    }
}

impl std::fmt::Display for MidCutOver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MidCutOver({})", self.objects)
    }
}

#[async_trait::async_trait]
impl ObjectStore for MidCutOver {
    async fn put_opts(
        &self,
        location: &Location,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.hold(location.as_ref()).await;
        self.objects.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Location,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.objects.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &Location,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        self.objects.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Location>>,
    ) -> BoxStream<'static, object_store::Result<Location>> {
        self.objects.delete_stream(locations)
    }

    fn list(
        &self,
        prefix: Option<&Location>,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.objects.list(prefix)
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&Location>,
    ) -> object_store::Result<ListResult> {
        self.objects.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &Location,
        to: &Location,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.objects.copy_opts(from, to, options).await
    }
}

/// Board 19664: a host lost between the two writes of a promotion's cut-over, the cell's state and
/// its record, takes no cell with it: its data is all in the bucket. Its host decommissioned, the
/// collector finishes the promotion, and any host opens the cell.
#[madsim::test]
async fn a_cell_outlives_its_host_lost_mid_cut_over() {
    let objects = Arc::new(MidCutOver::default());
    let (bucket, gate) = world_over(objects.clone(), Duration::ZERO);
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    let (parent, cell) = write_ephemeral_cell(&nodes[0], &mgr, 7).await;
    let lost = host_incarnation(&nodes[0]).await;
    drop(nodes[1].spawn(serving()).await.unwrap());

    objects.stop(cell);
    let promoting = mgr.spawn(promote(1, cell, 5));
    objects.held.notified().await;
    kill_down(nodes[0].id()).await;
    host_fs::lose(nodes[0].id());
    promoting.abort();

    // Its host may be back yet, for all the bucket knows.
    collect_until_quiet(&*bucket).await.unwrap();
    assert_eq!(mgr.spawn(take(2, cell, 9)).await.unwrap(), Err(Errno::ESTALE));
    let named = mgr.spawn(async move {
        let mut client = connect(2).await;
        let listed = client.list_ephemeral_hosts(ListEphemeralHostsRequest {}).await;
        let named = listed.unwrap().into_inner().hosts.into_iter();
        let request = DecommissionHostRequest { incarnation: lost, none_ok: false };
        client.decommission_host(request).await.unwrap();
        named.filter(|host| host.incarnation == lost).map(|host| host.cells).collect::<Vec<_>>()
    });
    assert_eq!(named.await.unwrap(), [1], "an operator can't find the lost host");

    for _ in 0..2 {
        collect_until_quiet(&*bucket).await.unwrap();
    }
    let head = objects.head(cell).await;
    assert!(!head.deleted() && head.promoting.is_none() && head.copy.is_none(), "{head:?}");
    mgr.spawn(take(2, cell, 1)).await.unwrap().unwrap();
    verify_ephemeral_cell(&nodes[1], parent, cell, 7).await;
    collect_until_quiet(&*bucket).await.unwrap();
    verify_ephemeral_cell(&nodes[1], parent, cell, 7).await;
    let deleting = mgr.spawn(calling(2, move || async move {
        connect(2).await.delete_cell(DeleteCellRequest { tenant: 0, cell }).await
    }));
    deleting.await.unwrap().unwrap();
    assert!(objects.head(cell).await.deleted());
}

/// A host whose disk failed after its cell's cut-over, and before its directory was flipped, flips
/// it once it is asked again, when another host may have taken the cell: at its own token, not at
/// the one it finds the cell placed at, by which it would take the cell back.
#[madsim::test]
async fn a_promotion_finished_late_takes_no_cell_back() {
    let objects = Arc::new(MidCutOver::default());
    let (bucket, gate) = world_over(objects.clone(), Duration::ZERO);
    gate.set(Odds::NONE);
    let (nodes, roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    let (parent, cell) = write_ephemeral_cell(&nodes[0], &mgr, 7).await;
    let cells = roots[0].join("cells").join(base32_id::Padded(0).to_string());

    objects.stop(cell);
    let promoting = mgr.spawn(promote(1, cell, 5));
    objects.held.notified().await;
    host_fs::faults::kill_disk(nodes[0].id(), &cells);
    objects.released.notify_one();
    promoting.await.unwrap().unwrap_err();
    assert_eq!(objects.head(cell).await.promoting, None, "its record never landed");
    mgr.spawn(take(2, cell, 9)).await.unwrap().unwrap();
    verify_ephemeral_cell(&nodes[1], parent, cell, 7).await;
    let placed = objects.head(cell).await;
    assert_eq!(placed.token, 9);

    host_fs::faults::revive_disk(nodes[0].id(), &cells);
    mgr.spawn(calling(1, move || promote(1, cell, 5))).await.unwrap().unwrap();
    let opened = nodes[0].spawn(async move {
        let guest = guest().await;
        let opened = guest.open_cell(id(cell)).await;
        guest.close();
        opened
    });
    opened.await.unwrap().expect_err("the earlier placement took the cell back");
    let after = objects.head(cell).await;
    assert_eq!((after.token, after.copy), (9, placed.copy), "{after:?}");
    verify_ephemeral_cell(&nodes[1], parent, cell, 7).await;
    let dropping = mgr.spawn(calling(1, move || async move {
        connect(1).await.drop_cell(DropCellRequest { tenant: 0, cell }).await
    }));
    dropping.await.unwrap().unwrap();
}

/// A plan that moves the ephemeral `cells` from host 1 to host 2.
async fn plan(nodes: &[madsim::runtime::NodeHandle], cells: &[u64]) -> CellHandover {
    let source_incarnation = host_incarnation(&nodes[0]).await;
    let target_incarnation = host_incarnation(&nodes[1]).await;
    let mut cells: Vec<_> = (cells.iter())
        .map(|&cell| HandoverCell {
            cell,
            source_incarnation,
            target_incarnation,
            ..Default::default()
        })
        .collect();
    cells.sort_by_key(|cell| cell.cell);
    let mut secret = vec![0x62; 24];
    secret.extend(cells[0].cell.to_le_bytes());
    CellHandover { source_memory_cell: 0, tenant: 0, secret, cells }
}

/// Two hosts, and `N` ephemeral cells on the first, each one's promotion prepared at
/// [`PREPARED_AT`], with their parents.
async fn prepared<const N: usize>() -> (
    Arc<ObjectBucket>,
    Vec<madsim::runtime::NodeHandle>,
    madsim::runtime::NodeHandle,
    [(u64, u64); N],
) {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    let mut cells = [(0, 0); N];
    for (tag, made) in (7..).zip(&mut cells) {
        *made = write_ephemeral_cell(&nodes[0], &mgr, tag).await;
        mgr.spawn(prepare(1, made.1, PREPARED_AT)).await.unwrap().unwrap();
    }
    (bucket, nodes, mgr, cells)
}

/// Starts host 1's daemon again: it promotes nothing, and what its cells were prepared with is on its
/// disk.
async fn restart_source(nodes: &mut [madsim::runtime::NodeHandle]) {
    restart_host(nodes[0].id()).await;
    nodes[0] = madsim::runtime::Handle::current().get_node(nodes[0].id()).unwrap();
    drop(nodes[0].spawn(serving()).await.unwrap());
}

/// Board 19656: no hand-over takes a cell whose promotion is under way, until it is aborted.
#[madsim::test]
async fn no_hand_over_takes_a_cell_being_promoted() {
    let (_bucket, nodes, mgr, [(parent, cell)]) = prepared().await;
    let plan = plan(&nodes, &[cell]).await;
    mgr.spawn(async move {
        let request = StartCellHandoverRequest { plan: Some(plan.clone()), transfer: Vec::new() };
        let refused = connect(1).await.start_cell_handover(request).await.unwrap_err();
        assert_eq!(errno(&refused), Some(Errno::EBUSY), "{refused}");
        abort(1, cell).await.unwrap();
        let offered = start(plan, Vec::new()).await;
        connect(2).await.receive_cell_handover(offered).await.unwrap();
    })
    .await
    .unwrap();
    verify_ephemeral_cell(&nodes[1], parent, cell, 7).await;
}

/// Board 19663: no promotion call changes a cell that is offered, by a daemon started since either,
/// so that the offer is good for its move.
#[madsim::test]
async fn an_offered_cell_is_not_promoted() {
    let (_bucket, mut nodes, mgr, [(parent, cell)]) = prepared().await;
    let plan = plan(&nodes, &[cell]).await;
    restart_source(&mut nodes).await;
    let offered = mgr.spawn(start(plan, Vec::new())).await.unwrap();
    for restarted in [false, true] {
        if restarted {
            restart_source(&mut nodes).await;
        }
        mgr.spawn(async move {
            for (call, answer) in [
                ("abort", abort(1, cell).await),
                ("prepare", prepare(1, cell, 3).await),
                ("promote", promote(1, cell, 3).await),
            ] {
                let refused = answer.expect_err(call);
                assert_eq!(errno(&refused), Some(Errno::EBUSY), "{call}: {refused}");
            }
        })
        .await
        .unwrap();
    }
    let received = mgr.spawn(async { connect(2).await.receive_cell_handover(offered).await });
    received.await.unwrap().unwrap();
    verify_ephemeral_cell(&nodes[1], parent, cell, 7).await;
}

/// Board 19656: the token that a promotion was prepared with stays on its source. The host the cell
/// moved to promotes it at its own, and deletes one with the head that its promotion made.
#[madsim::test]
async fn a_moved_cell_is_promoted_at_its_new_hosts_token() {
    let (bucket, mut nodes, mgr, [(parent, cell), (_, other)]) = prepared().await;
    let plan = plan(&nodes, &[cell, other]).await;
    restart_source(&mut nodes).await;
    mgr.spawn(async move {
        let offered = start(plan, Vec::new()).await;
        connect(2).await.receive_cell_handover(offered).await.unwrap();
        promote(2, cell, 0).await.unwrap();
        let request = DeleteCellRequest { tenant: 0, cell: other };
        connect(2).await.delete_cell(request).await.unwrap();
    })
    .await
    .unwrap();
    let head = async |cell| bucket_cell::head::get(&*bucket, id(cell)).await.unwrap().unwrap();
    assert_eq!(head(cell).await.token, 2, "promoted at another token than its host's");
    assert!(head(other).await.deleted());
    verify_ephemeral_cell(&nodes[1], parent, cell, 7).await;
}

/// Boards 19656 and 19663, their calls beside one another: whichever comes first, an offer made is
/// of the files as they stay, and what ends it is a write of the cell's head, never what a promotion
/// call wrote into the closed directory.
#[madsim::test]
async fn offers_and_promotion_calls_exclude_each_other() {
    let (bucket, gate) = world();
    gate.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
    let mgr = manager();
    for tag in 1..=6 {
        let (parent, cell) = write_ephemeral_cell(&nodes[0], &mgr, tag).await;
        let plan = plan(&nodes, &[cell]).await;
        let moved = Arc::new(AtomicBool::new(false));
        let still = moved.clone();
        let promoting = mgr.spawn(async move {
            while !still.load(Ordering::Relaxed) {
                let pause = madsim::rand::thread_rng().gen_range(0..3000);
                madsim::time::sleep(Duration::from_micros(pause)).await;
                // Its answers are judged by what becomes of the hand-over.
                let _ = prepare(1, cell, PREPARED_AT).await;
                let pause = madsim::rand::thread_rng().gen_range(0..3000);
                madsim::time::sleep(Duration::from_micros(pause)).await;
                let _ = abort(1, cell).await;
            }
        });
        let moving = mgr.spawn(async move {
            let since = madsim::time::Instant::now();
            loop {
                assert!(since.elapsed() < Duration::from_secs(60), "never moved");
                let pause = madsim::rand::thread_rng().gen_range(0..5000);
                madsim::time::sleep(Duration::from_micros(pause)).await;
                let plan = Some(plan.clone());
                let request = StartCellHandoverRequest { plan: plan.clone(), transfer: Vec::new() };
                let started = match connect(1).await.start_cell_handover(request).await {
                    Ok(started) => started.into_inner(),
                    Err(refused) => {
                        assert_eq!(errno(&refused), Some(Errno::EBUSY), "{refused}");
                        continue;
                    }
                };
                let request = ReceiveCellHandoverRequest {
                    plan,
                    peer: peer(1).to_string(),
                    digests: started.digests,
                    offers: started.offers,
                };
                let pause = madsim::rand::thread_rng().gen_range(0..5000);
                madsim::time::sleep(Duration::from_micros(pause)).await;
                match connect(2).await.receive_cell_handover(request).await {
                    Ok(_) => break,
                    Err(refused) => assert!(
                        refused.message().contains("ended before its move"),
                        "a promotion call spoiled the offer: {refused}"
                    ),
                }
            }
        });
        moving.await.unwrap();
        moved.store(true, Ordering::Relaxed);
        promoting.await.unwrap();
        verify_ephemeral_cell(&nodes[1], parent, cell, tag).await;
    }
}
