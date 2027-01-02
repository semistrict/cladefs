// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Deterministic MadSim simulation tests for the distributed Peer WAL (`Fsync::Wal`,
//! `docs/design/peer-wal.md`):
//! - Steady-state fast `fsync` commits replicated to a backup peer without blocking on bucket
//!   object writes.
//! - Zero-pause controlled backup `SIGTERM` drain via make-before-break `B1 -> B2` handoff.
//! - Uncontrolled writer crash + local NVMe loss recovery by a replacement host via remote
//!   `PeerWalCheck` + `PeerWalFenceAndRead` + `PeerWalDrop`.
//! - Uncontrolled backup crash fallback to object storage + swap to a surviving peer, plus
//!   spurious takeover refusal while backup is unreachable.
//! - Orphaned replica self-drain on backup controlled shutdown after writer loss.
//! - Double-node loss refusal (`WalHeld`) until operator `declare-wal-lost`.
//! - A backup's disk nearly full: the writer waits for the bucket, and the backup's own cells write.
//! - Cross-AZ failure-domain preference (`[peers].zone`).

use super::device::MadsimGuestDevice;
use super::{
    Bound, Cuts, Kept, RemoveFailpoint, block_of, connect, daemon_on, guest, host_at,
    hosts_keeping, kill_down, manager, peer, within, world, world_of_objects,
};
use bucket_cell::faults::Odds;
use bucket_cell::object_bucket::ObjectBucket;
use cladefs::cladefsd::control::proto::{
    CellKind, CreateCellRequest, DropCellRequest, FsyncLevel, GetStatsRequest, ListDisksRequest,
    ListVersionsRequest, ResizeCellRequest, SetDiskGovernanceRequest, StatCellRequest,
    SyncCellRequest,
};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

#[path = "wal_disks.rs"]
mod disks;
#[path = "wal_lost.rs"]
mod lost;
#[path = "staging.rs"]
mod staging;

/// Enables `host_fs::faults::Latency::NVME` for the duration of a WAL simulation test so every
/// `host_fs::aio` syscall yields independently on the MadSim virtual clock, resetting to
/// `Latency::NONE` on drop.
struct WalLatencyGuard;

impl WalLatencyGuard {
    fn nvme() -> Self {
        host_fs::faults::set_latency(host_fs::faults::Latency::NVME);
        Self
    }
}

impl Drop for WalLatencyGuard {
    fn drop(&mut self) {
        host_fs::faults::set_latency(host_fs::faults::Latency::NONE);
    }
}

fn wal_block(tag: u64, seq: u64, len: usize) -> Vec<u8> {
    let base = block_of(tag, seq);
    let mut out = vec![0u8; len];
    for (i, chunk) in out.chunks_mut(base.len()).enumerate() {
        let xor = (i as u8).wrapping_mul(17);
        for (dst, &src) in chunk.iter_mut().zip(&base) {
            *dst = src ^ xor;
        }
    }
    out
}

/// The most a Peer WAL writer takes to attach a backup peer ([`Bound`]).
const ATTACH_WITHIN: Duration = Duration::from_secs(5);

/// The most a closing Peer WAL writer takes to upload its last segment and clear
/// `<C>head.wal_peer` ([`Bound`]).
const CLEAN_DETACH_WITHIN: Duration = Duration::from_secs(10);

/// Drains the daemon on `node`, which takes `most` at the longest ([`Bound`]): the daemon's own
/// deadline counts what BUGGIFY holds too, so it is given a long one, and says what is left past it.
async fn drain_within(node: &madsim::runtime::NodeHandle, most: Duration) {
    let id = node.id();
    let bound = Bound::new(most);
    let drained = node
        .spawn(async move { daemon_on(id).unwrap().drain(Duration::from_secs(600)).await })
        .await
        .unwrap();
    assert!(drained.is_ok(), "the backup's drain must succeed: {drained:?}, {bound}");
    assert!(!bound.passed(), "the backup's drain was slow: {bound}");
}

async fn wait_head_wal_peer_cleared(
    bucket: &Arc<ObjectBucket>,
    cell: u64,
    most: Duration,
) -> Result<(), String> {
    let cell_id = bucket_cell::layout::CellId { tenant: 0, id: cell };
    let bound = Bound::new(most);
    loop {
        let head = bucket_cell::head::get(&**bucket, cell_id).await;
        if let Ok(Some(ref h)) = head
            && h.wal_peer.is_none()
        {
            return Ok(());
        }
        if bound.passed() {
            let wal_peer = head.ok().flatten().and_then(|h| h.wal_peer);
            return Err(format!("cell {cell} head.wal_peer did not clear, {bound}: {wal_peer:?}"));
        }
        madsim::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_attached_peer(
    bucket: &Arc<ObjectBucket>,
    cell: u64,
    most: Duration,
) -> bucket_cell::layout::WalPeer {
    let cell_id = bucket_cell::layout::CellId { tenant: 0, id: cell };
    let bound = Bound::new(most);
    loop {
        if let Ok(Some(head)) = bucket_cell::head::get(&**bucket, cell_id).await
            && let Some(peer) = head.wal_peer
        {
            return peer;
        }
        assert!(!bound.passed(), "cell {cell} never attached a Peer WAL backup: {bound}");
        madsim::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Opens a cell with `open`, asking again while the backup peer of the host that had it can't be
/// reached (`EBUSY`), as a VMM does. Any other refusal fails the test.
/// For an opening that may have to read a replica another host keeps: elsewhere `EBUSY` is a bug,
/// which asking again would hide.
pub(super) async fn opened<T, F>(open: impl Fn() -> F) -> T
where
    F: Future<Output = Result<T, cladefs::Errno>>,
{
    for _ in 0..40 {
        match open().await {
            Err(cladefs::Errno::EBUSY) => madsim::time::sleep(Duration::from_millis(25)).await,
            answer => return answer.unwrap(),
        }
    }
    panic!("the cell's backup peer is never reached");
}

pub(super) async fn open_cell_retrying(g: &cladefs::cladefsd::guest::Guest, cell: u64) -> bool {
    for _ in 0..40 {
        if g.open_cell(cladefs::CellId { tenant: 0, id: cell }).await.is_ok() {
            return true;
        }
        madsim::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

fn take_wal_request(cell: u64, token: u64, force_drop_wal: bool) -> CreateCellRequest {
    CreateCellRequest {
        tenant: 0,
        cell,
        capacity: 64 << 20,
        kind: CellKind::Disk as i32,
        token: Some(token),
        fsync: FsyncLevel::Wal as i32,
        force_drop_wal,
        ..CreateCellRequest::default()
    }
}

async fn take_wal_cell(
    host: u8,
    cell: u64,
    token: u64,
    force_drop_wal: bool,
) -> Result<(), tonic::Status> {
    let mut client = connect(host).await;
    let req = take_wal_request(cell, token, force_drop_wal);
    let mut last_err = None;
    for _ in 0..80 {
        match client.create_cell(req.clone()).await {
            Ok(_) => return Ok(()),
            Err(status) if status.code() == tonic::Code::AlreadyExists => {
                let _ = client.drop_cell(DropCellRequest { tenant: 0, cell }).await;
                madsim::time::sleep(Duration::from_millis(100)).await;
            }
            Err(status)
                if status.code() == tonic::Code::FailedPrecondition
                    && cladefs::cladefsd::control::errno(&status)
                        != Some(cladefs::Errno::EBUSY) =>
            {
                return Err(status);
            }
            Err(status) => {
                last_err = Some(status);
                madsim::time::sleep(Duration::from_millis(150)).await;
            }
        }
    }
    Err(last_err.unwrap_or_else(|| tonic::Status::deadline_exceeded("take timed out")))
}

async fn create_wal_disk(mgr: &madsim::runtime::NodeHandle) -> u64 {
    mgr.spawn(async move {
        let mut c = connect(1).await;
        let cell = c
            .create_cell(CreateCellRequest {
                tenant: 0,
                cell: 0,
                capacity: 64 << 20,
                kind: CellKind::Disk as i32,
                token: Some(1),
                fsync: FsyncLevel::Wal as i32,
                ..Default::default()
            })
            .await
            .unwrap()
            .into_inner()
            .cell;
        c.sync_cell(SyncCellRequest { tenant: 0, cell }).await.unwrap();
        cell
    })
    .await
    .unwrap()
}

fn check_bytes(actual: &[u8], expected: &[u8], start: usize, view: &str) {
    assert_eq!(actual.len(), expected.len());
    if let Some(i) = actual.iter().zip(expected).position(|(a, b)| a != b) {
        panic!("{view} at {:#x}: got {}, expected {}", start + i, actual[i], expected[i]);
    }
}

async fn verify_bd(
    target_node: madsim::runtime::NodeHandle,
    target_cell: u64,
    disk_bytes: u64,
    want: Vec<u8>,
    label: &'static str,
) {
    target_node
        .spawn(async move {
            let g = guest().await;
            assert!(open_cell_retrying(&g, target_cell).await, "{label}: open failed");
            let dev = MadsimGuestDevice::new(
                g,
                target_cell,
                disk_bytes,
                Arc::new(std::sync::atomic::AtomicU64::new(0)),
                true,
            );
            let bd = block_device::BlockDevice::open_read_only_async(
                extent_device::DeviceHolder::new(dev),
                block_device::Options::default(),
            )
            .await
            .unwrap();
            let mut got = vec![0u8; disk_bytes as usize];
            let n = bd.read_async(0, &mut got).await.unwrap();
            assert_eq!(n, want.len(), "{label}: short read");
            check_bytes(&got, &want, 0, label);
        })
        .await
        .unwrap();
}

async fn verify_blocks(
    node: madsim::runtime::NodeHandle,
    cell: u64,
    expected: BTreeMap<u64, Vec<u8>>,
) {
    node.spawn(async move {
        let g = guest().await;
        assert!(open_cell_retrying(&g, cell).await, "open cell {cell} for verification failed");
        for (seq, want) in &expected {
            let ext = cladefs::ExtentId { cell, sequence: *seq };
            let got = g.read(ext, 0, want.len() as u64).await.unwrap_or_else(|e| {
                panic!("cell {cell} read extent {seq} failed: {e:?}");
            });
            check_bytes(&got, want, 0, "verified block");
        }
        g.close();
    })
    .await
    .unwrap();
}

fn host_index_for_addr(addr: &str, count: u8) -> u8 {
    host_at(addr, count).unwrap_or_else(|| panic!("unknown peer addr {addr}"))
}

#[madsim::test]
async fn peer_wal_steady_state_commits_without_bucket_writes() {
    let _latency = WalLatencyGuard::nvme();
    let (bucket, faults) = world();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peer_wal(2));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();

    let (boot2, inc2) = mgr
        .spawn(async {
            let _ = connect(1).await;
            let resp =
                connect(2).await.get_stats(GetStatsRequest::default()).await.unwrap().into_inner();
            assert_ne!(resp.boot_id, 0, "daemon must report a non-zero boot_id");
            let expected_uuid = bucket_cell::layout::format_wal_uuid(
                bucket_cell::layout::wal_uuid_of_boot_id(resp.boot_id),
            );
            assert_eq!(
                resp.wal_id, expected_uuid,
                "legacy wal_id must preserve hyphenated UUIDv7 wire contract"
            );
            assert_eq!(
                bucket_cell::layout::WalId::parse(&resp.wal_id),
                Some(bucket_cell::layout::WalId::Boot(resp.boot_id)),
                "wal_id UUID must parse back to WalId::Boot(boot_id)"
            );
            (resp.boot_id, resp.wal_id)
        })
        .await
        .unwrap();

    let cell = create_wal_disk(&mgr).await;
    let mut expected = BTreeMap::new();

    // Open on Host 1, commit one block to establish `<C>head.wal_peer = Some(Host 2)`, then block
    // object-store writes completely and prove subsequent commits still succeed via Peer WAL.
    let (attached_tx, attached_rx) = futures::channel::oneshot::channel();
    let (unblock_tx, unblock_rx) = futures::channel::oneshot::channel();
    let writer = nodes[0].spawn(async move {
        let g = guest().await;
        assert!(open_cell_retrying(&g, cell).await);
        let s1 = g.next_sequence().await.unwrap();
        let b1 = wal_block(1, s1, 4096);
        g.write(cladefs::ExtentId { cell, sequence: s1 }, 0, &b1).await.unwrap();
        g.commit(cladefs::Commit::Ordered).await.unwrap();
        attached_tx.send((s1, b1)).unwrap();

        let mut more = Vec::new();
        unblock_rx.await.unwrap();
        for step in 0..5u64 {
            let seq = g.next_sequence().await.unwrap();
            let bytes = wal_block(10 + step, seq, 8192);
            g.write(cladefs::ExtentId { cell, sequence: seq }, 0, &bytes).await.unwrap();
            g.commit(cladefs::Commit::Ordered).await.unwrap();
            more.push((seq, bytes));
        }
        g.close();
        more
    });

    let (s1, b1) = attached_rx.await.unwrap();
    expected.insert(s1, b1);
    let attached = wait_for_attached_peer(&bucket, cell, ATTACH_WITHIN).await;
    assert_eq!(attached.addr, peer(2).to_string());
    assert_eq!(attached.incarnation, bucket_cell::layout::WalId::Boot(boot2));
    assert_eq!(bucket_cell::layout::format_wal_uuid(attached.incarnation.to_wire_uuid()), inc2);

    // StatCell reports Fsync::Wal and the backup peer's incarnation UUID.
    let stat_inc = mgr
        .spawn(async move {
            let resp = connect(1)
                .await
                .stat_cell(StatCellRequest { tenant: 0, cell })
                .await
                .unwrap()
                .into_inner();
            assert_eq!(resp.fsync, FsyncLevel::Wal as i32);
            resp.wal_id
        })
        .await
        .unwrap();
    assert_eq!(stat_inc, inc2);

    // Block all bucket creates while Host 1 writes 5 more commits; Peer WAL must ack all of them.
    faults.set(Odds { fail_before: 1.0, ..Odds::NONE });
    unblock_tx.send(()).unwrap();
    let more = madsim::time::timeout(Duration::from_secs(15), writer)
        .await
        .expect("Peer WAL commits must not block on bucket writes")
        .unwrap();
    for (seq, bytes) in more {
        expected.insert(seq, bytes);
    }

    // Restore bucket and verify clean close drains the tail and clears `head.wal_peer`.
    faults.set(Odds::NONE);
    wait_head_wal_peer_cleared(&bucket, cell, CLEAN_DETACH_WITHIN).await.unwrap();
    mgr.spawn(async move { take_wal_cell(2, cell, 10, false).await.unwrap() }).await.unwrap();
    verify_blocks(nodes[1].clone(), cell, expected).await;
}

/// Makes the image of `cell`, a disk, of `size` bytes, on this host, as its first guest does, and
/// lets it go.
async fn make_disk_image(cell: u64, size: u64) {
    let g = guest().await;
    assert!(open_cell_retrying(&g, cell).await);
    let device = MadsimGuestDevice::new(g, cell, size, Arc::default(), false);
    let guest = device.guest.clone();
    let image = block_device::BlockDevice::open_async(
        extent_device::DeviceHolder::new(device),
        block_device::Options::default(),
    )
    .await
    .unwrap();
    image.resize_async(size).await.unwrap();
    image.write_async(0, &[1; 4096]).await.unwrap();
    image.flush_async().await.unwrap();
    drop(image);
    Arc::into_inner(guest).expect("the image let its guest go").close();
    // Its connection gone, and its hold of the cell.
    madsim::time::sleep(Duration::from_secs(1)).await;
}

/// A change of an `Fsync::Wal` cell a guest has open, other than a commit of the guest's.
#[derive(Clone, Copy, Debug)]
enum Change {
    /// The control API's `ResizeCell`.
    Resize,
    /// The guest's VM process's version, as a VM snapshot makes one.
    Version,
    /// `ResizeCell` of a disk whose guest let it go, its image made, asked again after one that was
    /// not answered, waiting for its peer: what that one committed, this one finds set.
    DiskAgain,
}

/// Whether the bucket takes writes as a [`Change`] is made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Writes {
    Up,
    Out,
}

/// Board 17394: a change of an `Fsync::Wal` cell that was answered outlives its host, as the cell's
/// commits do: made of a cell with no backup peer attached, as one is from its opening to its
/// guest's first commit, it is on a peer, or in the bucket, or it is not answered. Else the host
/// lost with its disk takes the capacity its guest was told it has, or the version a VM snapshot
/// names.
async fn answered_change_outlives_its_host(change: Change, bucket_writes: Writes) {
    const UPLOADED: u64 = 96 << 20;
    const ANSWERED: u64 = 128 << 20;
    let _latency = WalLatencyGuard::nvme();
    let (bucket, faults) = world();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peer_wal(2));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    mgr.spawn(async {
        let _ = connect(1).await;
        let _ = connect(2).await;
    })
    .await
    .unwrap();
    let cell = create_wal_disk(&mgr).await;
    // Asked again while the cell closes, let go of by its guest just before.
    let resize = |capacity| {
        mgr.spawn(async move {
            let mut client = connect(1).await;
            loop {
                let request = ResizeCellRequest { capacity, tenant: 0, cell };
                match client.resize_cell(request).await {
                    Err(status)
                        if cladefs::cladefsd::control::errno(&status)
                            == Some(cladefs::Errno::EBUSY) =>
                    {
                        madsim::time::sleep(Duration::from_millis(100)).await;
                    }
                    answered => return answered,
                }
            }
        })
    };
    if matches!(change, Change::DiskAgain) {
        nodes[0].spawn(async move { make_disk_image(cell, UPLOADED).await }).await.unwrap();
    }
    // One the bucket has, which the take below finds, whatever capacity it asks for; and the peer
    // it was on let go, as the cell closes.
    let uploaded = within(Duration::from_secs(30), resize(UPLOADED)).await;
    uploaded.expect("the cell never closed").unwrap().unwrap();
    wait_head_wal_peer_cleared(&bucket, cell, Duration::from_secs(10)).await.unwrap();

    let (opened_tx, opened_rx) = futures::channel::oneshot::channel();
    let (make_tx, make_rx) = futures::channel::oneshot::channel::<()>();
    let (made_tx, made_rx) = futures::channel::oneshot::channel();
    nodes[0].spawn(async move {
        let g = guest().await;
        assert!(open_cell_retrying(&g, cell).await);
        let id = cladefs::CellId { tenant: 0, id: cell };
        let held = crate::current_daemon().unwrap().simulated_open_cell(id).await.unwrap();
        assert!(held.waits_for_wal() && held.wal_peer().is_none());
        if matches!(change, Change::DiskAgain) {
            // Held once its guest is gone, as a fork or a sync of it holds it: what the resizes
            // below go through, rather than each open the cell anew, and upload it closing it.
            g.close();
            madsim::time::sleep(Duration::from_secs(1)).await;
            // The first resize is made here, as the daemon makes it: its own blocks the thread it
            // runs on, the simulation's only one (board 19586).
            let image = block_device::BlockDevice::open_async(
                extent_device::DeviceHolder::new(
                    cladefs::OpenCellDevice::new(held.clone(), None).unwrap(),
                ),
                block_device::Options::default(),
            )
            .await
            .unwrap();
            assert!(held.wal_peer().is_none());
            opened_tx.send(()).unwrap();
            make_rx.await.unwrap();
            image.resize_async(ANSWERED).await.unwrap();
            let room = cladefs_core::memory::disk_cell_capacity(ANSWERED);
            // Its caller waits no longer than this for the bucket, and asks again.
            let waited = Duration::from_secs(3);
            let asked = madsim::time::timeout(waited, image.flush_with_capacity_async(room)).await;
            assert_eq!(held.info().unwrap().capacity, room, "the first resize committed nothing");
            let answered = matches!(asked, Ok(Ok(())));
            let _ = made_tx.send(if answered { Ok(0) } else { Err(cladefs::Errno::ETIMEDOUT) });
            return std::future::pending::<()>().await;
        }
        drop(held);
        opened_tx.send(()).unwrap();
        if make_rx.await.is_ok() {
            // Nobody waits for it once the wait below runs out.
            let _ = made_tx.send(g.make_version().await);
        }
        // Open until its host is lost.
        std::future::pending::<()>().await;
        g.close();
    });
    opened_rx.await.unwrap();

    if bucket_writes == Writes::Out {
        faults.set(Odds { fail_before: 1.0, ..Odds::NONE });
    }
    let asked = std::cell::Cell::new(false);
    // Answered with the version made, if it is one.
    let changing = async {
        match change {
            Change::Resize | Change::DiskAgain => {
                if matches!(change, Change::DiskAgain) {
                    make_tx.send(()).unwrap();
                    let first = made_rx.await.unwrap();
                    first.expect_err("a resize was answered with no peer, the bucket out");
                }
                asked.set(true);
                resize(ANSWERED).await.unwrap().map(|_| None).map_err(|status| {
                    (cladefs::cladefsd::control::errno(&status), status.to_string())
                })
            }
            Change::Version => {
                asked.set(true);
                make_tx.send(()).unwrap();
                made_rx.await.unwrap().map(Some).map_err(|errno| (Some(errno), errno.to_string()))
            }
        }
    };
    let answered = match bucket_writes {
        Writes::Up => {
            within(Duration::from_secs(10), changing).await.map_err(|bound| format!("{bound}"))
        }
        Writes::Out => madsim::time::timeout(Duration::from_secs(10), changing)
            .await
            .map_err(|elapsed| format!("{elapsed}")),
    };
    assert!(asked.get(), "{change:?} was never asked for");
    kill_down(nodes[0].id()).await;
    host_fs::lose(nodes[0].id());
    faults.set(Odds::NONE);
    let versions = mgr
        .spawn(async move {
            take_wal_cell(2, cell, 10, false).await.unwrap();
            let mut client = connect(2).await;
            let listed = client.list_versions(ListVersionsRequest { tenant: 0, cell }).await;
            let versions = listed.unwrap().into_inner().versions;
            versions.into_iter().map(|version| version.id).collect::<Vec<u64>>()
        })
        .await
        .unwrap();
    // A disk's own size, its image's once it has one: its cell holds more, for what the image keeps.
    let capacity = nodes[1].spawn(async move {
        let id = cladefs::CellId { tenant: 0, id: cell };
        crate::current_daemon().unwrap().cell_capacity(id).await.unwrap()
    });
    let capacity = capacity.await.unwrap();
    match answered {
        Ok(Ok(Some(version))) => {
            assert!(versions.contains(&version), "the version answered went with its host");
        }
        Ok(Ok(None)) => assert_eq!(capacity, ANSWERED, "the resize answered went with its host"),
        // Waiting for the bucket still, or refused as it is out: nothing was promised but the
        // resize before.
        Err(_) | Ok(Err(_)) if bucket_writes == Writes::Up => {
            panic!("{change:?} not made, the bucket and a peer up: {answered:?}")
        }
        Err(_) => {}
        Ok(Err((errno, why))) => {
            use cladefs::Errno;
            assert!(
                matches!(errno, Some(Errno::EAGAIN | Errno::EIO | Errno::ETIMEDOUT)),
                "refused for another reason than the bucket's outage: {errno:?}, {why}"
            );
        }
    }
    assert!([UPLOADED, ANSWERED].contains(&capacity), "{capacity}");
}

#[madsim::test]
async fn peer_wal_resize_answered_survives_losing_its_host() {
    answered_change_outlives_its_host(Change::Resize, Writes::Out).await;
}

#[madsim::test]
async fn peer_wal_resize_reaches_its_peer_before_its_answer() {
    answered_change_outlives_its_host(Change::Resize, Writes::Up).await;
}

#[madsim::test]
async fn peer_wal_disk_resize_asked_again_survives_losing_its_host() {
    answered_change_outlives_its_host(Change::DiskAgain, Writes::Out).await;
}

#[madsim::test]
async fn peer_wal_version_answered_survives_losing_its_host() {
    answered_change_outlives_its_host(Change::Version, Writes::Out).await;
}

#[madsim::test]
async fn peer_wal_version_reaches_its_peer_before_its_answer() {
    answered_change_outlives_its_host(Change::Version, Writes::Up).await;
}

#[madsim::test]
async fn peer_wal_controlled_backup_drain_zero_pause_handoff() {
    let _latency = WalLatencyGuard::nvme();
    let (bucket, faults) = world();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(3, &bucket, Kept::peer_wal(3));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    mgr.spawn(async {
        for h in 1..=3 {
            let _ = connect(h).await;
        }
    })
    .await
    .unwrap();

    let cell = create_wal_disk(&mgr).await;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_writer = stop.clone();
    let (started_tx, started_rx) = futures::channel::oneshot::channel();

    let writer = nodes[0].spawn(async move {
        let g = guest().await;
        assert!(open_cell_retrying(&g, cell).await);
        let mut expected = BTreeMap::new();
        let mut started = Some(started_tx);
        for step in 0..400u64 {
            let seq = g.next_sequence().await.unwrap();
            let bytes = wal_block(200 + step, seq, 4096);
            g.write(cladefs::ExtentId { cell, sequence: seq }, 0, &bytes).await.unwrap();
            g.commit(cladefs::Commit::Ordered).await.unwrap();
            expected.insert(seq, bytes);
            if let Some(tx) = started.take() {
                let _ = tx.send(());
            }
            if stop_writer.load(std::sync::atomic::Ordering::Acquire) && step >= 12 {
                break;
            }
            madsim::time::sleep(Duration::from_millis(25)).await;
        }
        g.close();
        expected
    });

    started_rx.await.unwrap();
    let first_peer = wait_for_attached_peer(&bucket, cell, ATTACH_WITHIN).await;
    let b1 = host_index_for_addr(&first_peer.addr, 3);
    assert!(b1 == 2 || b1 == 3);
    let b2 = if b1 == 2 { 3 } else { 2 };

    // Controlled shutdown (`drain`) of backup B1 while Host 1 commits continuously.
    drain_within(&nodes[(b1 - 1) as usize], Duration::from_secs(20)).await;

    // Verify Host 1 performed make-before-break handoff to B2 without pausing or failing commits.
    let bound = Bound::new(Duration::from_secs(10));
    loop {
        let head =
            bucket_cell::head::get(&*bucket, bucket_cell::layout::CellId { tenant: 0, id: cell })
                .await
                .unwrap()
                .unwrap();
        if head.wal_peer.as_ref().is_some_and(|p| p.addr == peer(b2).to_string()) {
            break;
        }
        assert!(
            !bound.passed(),
            "writer did not hand off Peer WAL from {b1} to {b2}, {bound}; head={:?}",
            head.wal_peer
        );
        madsim::time::sleep(Duration::from_millis(50)).await;
    }

    stop.store(true, std::sync::atomic::Ordering::Release);
    let expected = writer.await.unwrap();
    wait_head_wal_peer_cleared(&bucket, cell, CLEAN_DETACH_WITHIN).await.unwrap();
    mgr.spawn(async move { take_wal_cell(b2, cell, 20, false).await.unwrap() }).await.unwrap();
    verify_blocks(nodes[(b2 - 1) as usize].clone(), cell, expected).await;
}

#[madsim::test]
async fn peer_wal_handoff_mid_segment_crash_recovers_from_replacement_peer() {
    let _latency = WalLatencyGuard::nvme();
    let (bucket, faults) = world();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(3, &bucket, Kept::peer_wal(3));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    mgr.spawn(async {
        for h in 1..=3 {
            let _ = connect(h).await;
        }
    })
    .await
    .unwrap();

    let cell = create_wal_disk(&mgr).await;
    let handoff_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let handoff_done_writer = handoff_done.clone();
    let (started_tx, started_rx) = futures::channel::oneshot::channel();
    let (loop_done_tx, loop_done_rx) = futures::channel::oneshot::channel();
    let (tail_go_tx, tail_go_rx) = futures::channel::oneshot::channel();
    let (tail_done_tx, tail_done_rx) = futures::channel::oneshot::channel();

    let writer = nodes[0].spawn(async move {
        let g = guest().await;
        assert!(open_cell_retrying(&g, cell).await);
        let mut expected = BTreeMap::new();
        let mut started = Some(started_tx);
        // Commit continuously across the B1 -> B2 handoff so mid-segment continuations race the
        // drain and transition cleanly onto a fresh segment on B2 (review #1552 #6510).
        for step in 0..400u64 {
            let seq = g.next_sequence().await.unwrap();
            let bytes = wal_block(250 + step, seq, 4096);
            g.write(cladefs::ExtentId { cell, sequence: seq }, 0, &bytes).await.unwrap();
            g.commit(cladefs::Commit::Ordered).await.unwrap();
            expected.insert(seq, bytes);
            if let Some(tx) = started.take() {
                let _ = tx.send(());
            }
            if handoff_done_writer.load(std::sync::atomic::Ordering::Acquire) && step >= 6 {
                break;
            }
            madsim::time::sleep(Duration::from_millis(25)).await;
        }
        let _ = loop_done_tx.send(());
        tail_go_rx.await.unwrap();
        // Write post-handoff commits while bucket creates are blocked so ONLY B2 holds the tail.
        for idx in 0..4u64 {
            let seq = g.next_sequence().await.unwrap();
            let bytes = wal_block(290 + idx, seq, 4096);
            g.write(cladefs::ExtentId { cell, sequence: seq }, 0, &bytes).await.unwrap();
            g.commit(cladefs::Commit::Ordered).await.unwrap();
            expected.insert(seq, bytes);
        }
        tail_done_tx.send(expected).unwrap();
        std::future::pending::<()>().await;
    });

    started_rx.await.unwrap();
    let first_peer = wait_for_attached_peer(&bucket, cell, ATTACH_WITHIN).await;
    let b1 = host_index_for_addr(&first_peer.addr, 3);
    assert!(b1 == 2 || b1 == 3);
    let b2 = if b1 == 2 { 3 } else { 2 };

    drain_within(&nodes[(b1 - 1) as usize], Duration::from_secs(20)).await;

    let bound = Bound::new(Duration::from_secs(10));
    loop {
        let head =
            bucket_cell::head::get(&*bucket, bucket_cell::layout::CellId { tenant: 0, id: cell })
                .await
                .unwrap()
                .unwrap();
        if head.wal_peer.as_ref().is_some_and(|p| p.addr == peer(b2).to_string()) {
            break;
        }
        assert!(
            !bound.passed(),
            "writer did not hand off Peer WAL from {b1} to {b2}, {bound}; head={:?}",
            head.wal_peer
        );
        madsim::time::sleep(Duration::from_millis(50)).await;
    }

    handoff_done.store(true, std::sync::atomic::Ordering::Release);
    loop_done_rx.await.unwrap();
    faults.set(Odds { fail_before: 1.0, ..Odds::NONE });
    tail_go_tx.send(()).unwrap();
    let expected = madsim::time::timeout(Duration::from_secs(15), tail_done_rx)
        .await
        .expect("post-handoff commits on B2 stalled")
        .unwrap();

    // Crash Host 1 + wipe its ephemeral local NVMe while B2 holds the only copy of the tail.
    writer.abort();
    kill_down(nodes[0].id()).await;
    host_fs::lose(nodes[0].id());
    faults.set(Odds::NONE);

    // Take on B2: `Takeover` must verify every segment header
    // and MAC and recover every acknowledged commit byte-for-byte.
    mgr.spawn(async move { take_wal_cell(b2, cell, 20, false).await.unwrap() }).await.unwrap();
    verify_blocks(nodes[(b2 - 1) as usize].clone(), cell, expected).await;
}

/// A cell whose writer's host is lost for good, some of its commits its backup peer's alone.
struct LostWriter {
    bucket: Arc<ObjectBucket>,
    nodes: Vec<madsim::runtime::NodeHandle>,
    _roots: Vec<std::path::PathBuf>,
    _ended: crate::Ended,
    mgr: madsim::runtime::NodeHandle,
    cell: u64,
    /// The host of the backup peer, and the one that has nothing of the cell.
    backup: u8,
    replacement: u8,
    /// What each extent of the commits answered holds.
    expected: BTreeMap<u64, Vec<u8>>,
}

impl LostWriter {
    /// The bucket has the cell's first commit, and the peer one more of each of `lens` bytes, which
    /// no compression makes fewer.
    async fn after(lens: Vec<usize>) -> Self {
        let (bucket, faults) = world();
        faults.set(Odds::NONE);
        let (nodes, _roots) = hosts_keeping(3, &bucket, Kept::peer_wal(3));
        let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
        let mgr = manager();
        mgr.spawn(async {
            for h in 1..=3 {
                let _ = connect(h).await;
            }
        })
        .await
        .unwrap();

        let cell = create_wal_disk(&mgr).await;
        let (attached_tx, attached_rx) = futures::channel::oneshot::channel();
        let (write_tail_tx, write_tail_rx) = futures::channel::oneshot::channel();
        let (ready_tx, ready_rx) = futures::channel::oneshot::channel();

        let writer = nodes[0].spawn(async move {
            let g = guest().await;
            assert!(open_cell_retrying(&g, cell).await);
            let mut expected = BTreeMap::new();
            let s1 = g.next_sequence().await.unwrap();
            let b1 = wal_block(301, s1, 4096);
            g.write(cladefs::ExtentId { cell, sequence: s1 }, 0, &b1).await.unwrap();
            g.commit(cladefs::Commit::Ordered).await.unwrap();
            expected.insert(s1, b1);
            attached_tx.send(()).unwrap();

            write_tail_rx.await.unwrap();
            for len in lens {
                let seq = g.next_sequence().await.unwrap();
                let mut bytes = vec![0; len];
                madsim::rand::RngCore::fill_bytes(&mut madsim::rand::thread_rng(), &mut bytes);
                g.write(cladefs::ExtentId { cell, sequence: seq }, 0, &bytes).await.unwrap();
                g.commit(cladefs::Commit::Ordered).await.unwrap();
                expected.insert(seq, bytes);
            }
            ready_tx.send(expected).unwrap();
            std::future::pending::<()>().await;
        });

        attached_rx.await.unwrap();
        let peer = wait_for_attached_peer(&bucket, cell, ATTACH_WITHIN).await;
        let backup = host_index_for_addr(&peer.addr, 3);
        // The OTHER surviving host, so that recovery exercises remote gRPC `PeerWalCheck` +
        // `PeerWalFenceAndRead` + `PeerWalDrop`.
        let replacement = if backup == 2 { 3 } else { 2 };

        faults.set(Odds { fail_before: 1.0, ..Odds::NONE });
        write_tail_tx.send(()).unwrap();
        let expected = madsim::time::timeout(Duration::from_secs(15), ready_rx)
            .await
            .expect("tail commits stalled")
            .unwrap();

        // Sudden power-loss of Host 1 + complete loss of Host 1's ephemeral local NVMe.
        writer.abort();
        kill_down(nodes[0].id()).await;
        host_fs::lose(nodes[0].id());
        faults.set(Odds::NONE);
        Self { bucket, nodes, _roots, _ended, mgr, cell, backup, replacement, expected }
    }

    /// The replacement host takes the cell, fences + reads the backup peer, uploads what it held
    /// to cold storage, and serves every acknowledged block byte-for-byte.
    async fn is_taken_whole(&self) {
        let Self { cell, replacement, .. } = *self;
        let take = async move { take_wal_cell(replacement, cell, 20, false).await.unwrap() };
        self.mgr.spawn(take).await.unwrap();
        let node = self.nodes[(replacement - 1) as usize].clone();
        verify_blocks(node, cell, self.expected.clone()).await;
    }
}

#[madsim::test]
async fn peer_wal_writer_crash_recovers_acked_tail_from_backup_peer() {
    let _latency = WalLatencyGuard::nvme();
    // Both small and multi-part (96 KiB) commits.
    LostWriter::after(vec![4096, 16 * 1024, 96 * 1024, 8192]).await.is_taken_whole().await;
}

/// A taker's `Drop` is sent once: lost, the backup host is rid of the replica all the same, fenced
/// as it is, and drains (board 20059).
#[madsim::test]
async fn peer_wal_replica_whose_drop_is_lost_goes_without_it() {
    let _latency = WalLatencyGuard::nvme();
    let lost = LostWriter::after(vec![4096]).await;
    let backup = lost.nodes[usize::from(lost.backup) - 1].clone();
    let held = || daemon_on(backup.id()).unwrap().peer_wal_store().unwrap().held_replicas();
    let losing = RemoveFailpoint("peer_wal::drop");
    fail::cfg("peer_wal::drop", "return").unwrap();
    let (bucket, cell) = (lost.bucket.clone(), lost.cell);
    lost.is_taken_whole().await;
    wait_head_wal_peer_cleared(&bucket, cell, CLEAN_DETACH_WITHIN).await.unwrap();
    // Past the `Drop`, sent as the head is cleared.
    madsim::time::sleep(Duration::from_secs(1)).await;
    let left = held();
    assert!(
        matches!(&left[..], [one] if one.promised_epoch > one.writer_epoch && !one.connected),
        "the replica was dropped, or not fenced: {left:?}"
    );
    drop(losing);
    // The grace period, and some polls.
    madsim::time::sleep(Duration::from_secs(70)).await;
    let left = held();
    assert!(left.is_empty(), "a replica that no head names is kept: {left:?}");
    drain_within(&backup, Duration::from_secs(30)).await;
}

/// The peer answers no more once it has sent some of what it holds, or none: the takeover ends all
/// the same, and once the peer is back the cell is taken whole.
#[madsim::test]
async fn peer_wal_takeover_cut_off_from_its_peer_midway_ends_and_is_made_again() {
    let _latency = WalLatencyGuard::nvme();
    // Several times what the peer reads at once. What it read is on its way at once, and a cut
    // holds back only what is sent after it.
    let lost = LostWriter::after(vec![96 * 1024; 48]).await;
    let LostWriter { cell, backup, replacement, .. } = lost;
    let [peer, taker] = [backup, replacement].map(|h| lost.nodes[(h - 1) as usize].id());
    let before = madsim::rand::Rng::gen_range(&mut madsim::rand::thread_rng(), 0..4);
    let reads = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let read = Arc::clone(&reads);
    let cut = Arc::new(std::sync::Mutex::new(None));
    let cut_off = Arc::clone(&cut);
    let simulation = std::thread::current().id();
    let reading = RemoveFailpoint("peer_wal::read");
    fail::cfg_callback("peer_wal::read", move || {
        if std::thread::current().id() != simulation || madsim::plugin::node() != peer {
            return;
        }
        if reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= before {
            cut_off.lock().unwrap().get_or_insert_with(|| Cuts::default().both_ways(peer, taker));
        }
    })
    .unwrap();
    let taking = lost.mgr.spawn(async move {
        loop {
            let take = take_wal_request(cell, 15, false);
            let taken = connect(replacement).await.create_cell(take).await.map(drop);
            // Its fence never came to the peer (`peer_wal.fence_lost`): nothing began to be cut off.
            let refused =
                taken.as_ref().is_err_and(|err| err.code() == tonic::Code::FailedPrecondition);
            if !refused || read.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                return taken;
            }
            madsim::time::sleep(Duration::from_millis(100)).await;
        }
    });
    let taken = within(Duration::from_secs(45), taking)
        .await
        .expect("the takeover waits for good")
        .unwrap();
    drop(reading);
    let cut = cut.lock().unwrap().take();
    assert!(cut.is_some(), "the peer was not cut off: {taken:?}");
    assert!(taken.is_err(), "the cell was taken without what its peer had yet to send");
    drop(cut);
    lost.is_taken_whole().await;
}

#[madsim::test]
async fn peer_wal_backup_crash_falls_back_to_bucket_and_swaps_to_new_peer() {
    let _latency = WalLatencyGuard::nvme();
    let (bucket, faults) = world();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(3, &bucket, Kept::peer_wal(3));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    mgr.spawn(async {
        for h in 1..=3 {
            let _ = connect(h).await;
        }
    })
    .await
    .unwrap();

    let cell = create_wal_disk(&mgr).await;
    let (attached_tx, attached_rx) = futures::channel::oneshot::channel();
    let (continue_tx, continue_rx) = futures::channel::oneshot::channel();

    let writer = nodes[0].spawn(async move {
        let g = guest().await;
        assert!(open_cell_retrying(&g, cell).await);
        let mut expected = BTreeMap::new();
        let s1 = g.next_sequence().await.unwrap();
        let b1 = wal_block(401, s1, 4096);
        g.write(cladefs::ExtentId { cell, sequence: s1 }, 0, &b1).await.unwrap();
        g.commit(cladefs::Commit::Ordered).await.unwrap();
        expected.insert(s1, b1);
        attached_tx.send(()).unwrap();

        continue_rx.await.unwrap();
        for step in 0..8u64 {
            let seq = g.next_sequence().await.unwrap();
            let bytes = wal_block(410 + step, seq, 4096);
            g.write(cladefs::ExtentId { cell, sequence: seq }, 0, &bytes).await.unwrap();
            g.commit(cladefs::Commit::Ordered).await.unwrap();
            expected.insert(seq, bytes);
            madsim::time::sleep(Duration::from_millis(50)).await;
        }
        g.close();
        expected
    });

    attached_rx.await.unwrap();
    let first_peer = wait_for_attached_peer(&bucket, cell, ATTACH_WITHIN).await;
    let b1 = host_index_for_addr(&first_peer.addr, 3);
    let b2 = if b1 == 2 { 3 } else { 2 };

    // A spurious takeover by a host that can't reach B1, which holds the cell for its live writer,
    // must be refused (FAILED_PRECONDITION) before fencing that writer on Host 1. B1 is cut off
    // from the taker alone: once it is dead, the writer has the bucket take what it held and its
    // head name another, and nothing refuses a takeover.
    let cuts = Cuts::default();
    let cut = cuts.both_ways(nodes[(b1 - 1) as usize].id(), nodes[(b2 - 1) as usize].id());
    let err = mgr
        .spawn(async move {
            let take = take_wal_request(cell, 15, false);
            connect(b2).await.create_cell(take).await.map(drop).unwrap_err()
        })
        .await
        .unwrap();
    assert_eq!(err.code(), tonic::Code::FailedPrecondition, "expected WalHeld refusal, got {err}");
    drop(cut);

    // Kill backup peer B1 while Host 1 is still alive.
    kill_down(nodes[(b1 - 1) as usize].id()).await;

    // Host 1 keeps committing: detects B1 crash, falls back to S3, swaps to B2, and finishes cleanly.
    continue_tx.send(()).unwrap();
    let expected = within(Duration::from_secs(30), writer)
        .await
        .expect("writer stalled after backup crash")
        .unwrap();
    wait_head_wal_peer_cleared(&bucket, cell, CLEAN_DETACH_WITHIN).await.unwrap();
    mgr.spawn(async move { take_wal_cell(b2, cell, 20, false).await.unwrap() }).await.unwrap();
    verify_blocks(nodes[(b2 - 1) as usize].clone(), cell, expected).await;
}

/// What becomes of a writer that waits for the bucket, its backup's disk having no room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Waiting {
    /// The bucket is back.
    GoesOn,
    /// Its host is lost, disk and all, and then the bucket is back.
    IsLost,
}

/// The bucket takes nothing, and a writer commits more than its backup's disk has room for: the
/// backup's own cell writes on all the while in what headroom its disk leaves, and no commit the
/// writer was answered is lost, nor does any fail.
async fn backup_disk_nearly_full(ending: Waiting) {
    const CAP: u64 = 8 << 20;
    const HEADROOM: u64 = 2 << 20;
    const LEN: usize = 96 << 10;
    const COMMITS: usize = 2 * CAP as usize / LEN;
    let _latency = WalLatencyGuard::nvme();
    let (bucket, faults) = world();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(3, &bucket, Kept::peer_wal(3));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    mgr.spawn(async {
        for h in 1..=3 {
            let _ = connect(h).await;
        }
    })
    .await
    .unwrap();

    let cell = create_wal_disk(&mgr).await;
    let answered = Arc::new(std::sync::Mutex::new(BTreeMap::new()));
    let (attached_tx, attached_rx) = futures::channel::oneshot::channel();
    let (go_on_tx, go_on_rx) = futures::channel::oneshot::channel();
    let told = Arc::clone(&answered);
    let writer = nodes[0].spawn(async move {
        let g = guest().await;
        assert!(open_cell_retrying(&g, cell).await);
        let (mut attached, mut go_on) = (Some(attached_tx), Some(go_on_rx));
        for _ in 0..COMMITS {
            let seq = g.next_sequence().await.unwrap();
            let mut bytes = vec![0; LEN];
            madsim::rand::RngCore::fill_bytes(&mut madsim::rand::thread_rng(), &mut bytes);
            g.write(cladefs::ExtentId { cell, sequence: seq }, 0, &bytes).await.unwrap();
            g.commit(cladefs::Commit::Ordered).await.unwrap();
            told.lock().unwrap().insert(seq, bytes);
            if let (Some(attached), Some(go_on)) = (attached.take(), go_on.take()) {
                attached.send(()).unwrap();
                go_on.await.unwrap();
            }
        }
        g.close();
    });
    attached_rx.await.unwrap();
    let attached = wait_for_attached_peer(&bucket, cell, ATTACH_WITHIN).await;
    let backup = host_index_for_addr(&attached.addr, 3);
    let replacement = if backup == 2 { 3 } else { 2 };
    let backup_node = &nodes[(backup - 1) as usize];

    // The backup's own cell, open, on a disk of little room.
    let own = mgr
        .spawn(async move {
            let mut client = connect(backup).await;
            let made = client.create_cell(CreateCellRequest {
                fsync: FsyncLevel::Ordered as i32,
                ..take_wal_request(0, 1, false)
            });
            let own = made.await.unwrap().into_inner().cell;
            let governed = SetDiskGovernanceRequest {
                id: "disk-0".to_owned(),
                cap_bytes: Some(CAP),
                headroom_bytes: Some(HEADROOM),
                ..Default::default()
            };
            client.set_disk_governance(governed).await.unwrap();
            let bound = Bound::new(Duration::from_secs(5));
            loop {
                let disks = client.list_disks(ListDisksRequest {}).await.unwrap().into_inner();
                let disk = disks.disks.iter().find(|disk| disk.id == "disk-0").unwrap();
                if disk.headroom_bytes == HEADROOM && disk.allowance_bytes <= CAP {
                    break own;
                }
                assert!(!bound.passed(), "the disk isn't governed as asked, {bound}: {disk:?}");
                madsim::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
    let opened = backup_node.spawn(async move {
        let g = guest().await;
        assert!(open_cell_retrying(&g, own).await);
        g
    });
    let own_guest = opened.await.unwrap();

    // The writer goes on until it is answered no more.
    faults.set(Odds { fail_before: 1.0, ..Odds::NONE });
    go_on_tx.send(()).unwrap();
    let count = || answered.lock().unwrap().len();
    let bound = Bound::new(Duration::from_secs(120));
    loop {
        let before = count();
        madsim::time::sleep(Duration::from_secs(5)).await;
        if count() == before {
            break;
        }
        assert!(!bound.passed(), "the writer is answered on and on, {bound}");
    }
    let by_backup = count() - 1;
    assert!(by_backup > 0 && by_backup < COMMITS - 1, "{by_backup} commits answered of {COMMITS}");
    assert!(!writer.is_finished(), "a commit failed with the bucket and the backup's disk");

    // It wouldn't be let write a block, had the backup taken what it had room for.
    let wrote = backup_node.spawn(async move {
        let sequence = own_guest.next_sequence().await.unwrap();
        let extent = cladefs::ExtentId { cell: own, sequence };
        let bytes = wal_block(900, sequence, LEN);
        let wrote = own_guest.write(extent, 0, &bytes).await;
        (own_guest, extent, bytes, wrote)
    });
    let (own_guest, extent, bytes, wrote) = wrote.await.unwrap();
    assert_eq!(wrote, Ok(()), "the backup's own cell, with {by_backup} commits of another's kept");

    match ending {
        Waiting::GoesOn => {
            faults.set(Odds::NONE);
            let ended = within(Duration::from_secs(60), writer).await;
            ended.expect("the writer waits for good").unwrap();
            assert_eq!(count(), COMMITS);
            wait_head_wal_peer_cleared(&bucket, cell, CLEAN_DETACH_WITHIN).await.unwrap();
        }
        Waiting::IsLost => {
            writer.abort();
            kill_down(nodes[0].id()).await;
            host_fs::lose(nodes[0].id());
            faults.set(Odds::NONE);
        }
    }
    mgr.spawn(async move { take_wal_cell(replacement, cell, 20, false).await.unwrap() })
        .await
        .unwrap();
    let expected = answered.lock().unwrap().clone();
    verify_blocks(nodes[(replacement - 1) as usize].clone(), cell, expected).await;

    let kept = backup_node.spawn(async move {
        own_guest.commit(cladefs::Commit::Uploaded).await.unwrap();
        let got = own_guest.read(extent, 0, LEN as u64).await.unwrap();
        check_bytes(&got, &bytes, 0, "the backup's own cell");
        own_guest.close();
    });
    kept.await.unwrap();
}

#[madsim::test]
async fn peer_wal_writer_waits_as_its_backups_disk_fills_and_goes_on() {
    backup_disk_nearly_full(Waiting::GoesOn).await;
}

#[madsim::test]
async fn peer_wal_writer_lost_as_its_backups_disk_is_full_loses_no_answered_commit() {
    backup_disk_nearly_full(Waiting::IsLost).await;
}

/// Has a guest of host 1 commit to `cell` what its backup peer alone gets, the bucket out, and
/// loses the host with its disk: what the guest committed, and the peer the head names. The bucket
/// is back.
async fn lose_writer_with_a_tail(
    nodes: &[madsim::runtime::NodeHandle],
    bucket: &Arc<ObjectBucket>,
    faults: &bucket_cell::faults::Gate,
    cell: u64,
) -> (BTreeMap<u64, Vec<u8>>, bucket_cell::layout::WalPeer) {
    let (attached_tx, attached_rx) = futures::channel::oneshot::channel();
    let (tail_tx, tail_rx) = futures::channel::oneshot::channel();
    let (done_tx, done_rx) = futures::channel::oneshot::channel();
    let writer = nodes[0].spawn(async move {
        let g = guest().await;
        assert!(open_cell_retrying(&g, cell).await);
        let mut expected = BTreeMap::new();
        let s1 = g.next_sequence().await.unwrap();
        let b1 = wal_block(501, s1, 4096);
        g.write(cladefs::ExtentId { cell, sequence: s1 }, 0, &b1).await.unwrap();
        g.commit(cladefs::Commit::Ordered).await.unwrap();
        expected.insert(s1, b1);
        attached_tx.send(()).unwrap();

        tail_rx.await.unwrap();
        for step in 0..3u64 {
            let seq = g.next_sequence().await.unwrap();
            let bytes = wal_block(510 + step, seq, 8192);
            g.write(cladefs::ExtentId { cell, sequence: seq }, 0, &bytes).await.unwrap();
            g.commit(cladefs::Commit::Ordered).await.unwrap();
            expected.insert(seq, bytes);
        }
        done_tx.send(expected).unwrap();
        std::future::pending::<()>().await;
    });

    attached_rx.await.unwrap();
    let attached = wait_for_attached_peer(bucket, cell, ATTACH_WITHIN).await;
    faults.set(Odds { fail_before: 1.0, ..Odds::NONE });
    tail_tx.send(()).unwrap();
    let expected = done_rx.await.unwrap();

    writer.abort();
    kill_down(nodes[0].id()).await;
    host_fs::lose(nodes[0].id());
    faults.set(Odds::NONE);
    (expected, attached)
}

#[madsim::test]
async fn peer_wal_orphan_self_drain_on_backup_shutdown() {
    orphan_self_drains(Kept::peer_wal(2)).await;
}

/// The head names the backup peer as its writer dialled it, by another address than the backup's
/// own: the replica is no less the only copy of the commits answered, and is not dropped as
/// another's.
#[madsim::test]
async fn peer_wal_orphan_self_drain_of_a_backup_known_by_another_address() {
    orphan_self_drains(Kept::peer_wal(2).with_peers_by_name()).await;
}

async fn orphan_self_drains(kept: Kept) {
    let _latency = WalLatencyGuard::nvme();
    let (bucket, faults) = world();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, kept);
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    mgr.spawn(async {
        let _ = connect(1).await;
        let _ = connect(2).await;
    })
    .await
    .unwrap();

    let cell = create_wal_disk(&mgr).await;
    let (expected, attached) = lose_writer_with_a_tail(&nodes, &bucket, &faults, cell).await;
    assert_eq!(attached.addr == peer(2).to_string(), !kept.peers_by_name, "{attached:?}");

    // Trigger controlled shutdown on Host 2 (the backup peer): it must orphan-drain the
    // un-uploaded tail to cold storage, clear `<C>head.wal_peer`, and exit cleanly.
    drain_within(&nodes[1], Duration::from_secs(30)).await;
    wait_head_wal_peer_cleared(&bucket, cell, Duration::from_secs(5)).await.unwrap();

    // Restart Host 1 with empty NVMe and verify every block was saved to cold storage.
    node_local::start(nodes[0].id());
    let restarted0 = madsim::runtime::Handle::current().get_node(nodes[0].id()).unwrap();
    mgr.spawn(async move { take_wal_cell(1, cell, 30, false).await.unwrap() }).await.unwrap();
    verify_blocks(restarted0, cell, expected).await;
}

/// Board 19950: a replica that nothing releases, as its cell's taker was lost midway, fails the
/// drain of the host that holds it, but takes nothing from the host's own cells: every commit a
/// guest there was answered is in the bucket by the drain's end, the host then gone with its disk.
#[madsim::test]
async fn a_replica_that_stays_leaves_the_hosts_own_cells_their_drain() {
    const BOUND: Duration = Duration::from_secs(60);
    let _latency = WalLatencyGuard::nvme();
    let (bucket, faults) = world();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(3, &bucket, Kept::peer_wal(3));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    mgr.spawn(async {
        for h in 1..=3 {
            let _ = connect(h).await;
        }
    })
    .await
    .unwrap();

    let cell = create_wal_disk(&mgr).await;
    let (_, attached) = lose_writer_with_a_tail(&nodes, &bucket, &faults, cell).await;
    let backup = host_index_for_addr(&attached.addr, 3);
    let taker = 5 - backup;
    let holder = nodes[usize::from(backup - 1)].clone();

    // The taker gone once the cell is its own, before it has read its peer's replica out.
    bucket_cell::buggify::force("peer_wal.fence_lost");
    let taking = mgr.spawn(async move { take_wal_cell(taker, cell, 20, false).await });
    let id = bucket_cell::layout::CellId { tenant: 0, id: cell };
    loop {
        let head = bucket_cell::head::get(&*bucket, id).await.unwrap().unwrap();
        if head.epoch > attached.epoch {
            assert_eq!(head.token, 20, "another than the taker took the cell");
            assert_eq!(head.wal_peer.as_ref(), Some(&attached), "the taker was done too soon");
            break;
        }
        madsim::time::sleep(Duration::from_micros(200)).await;
    }
    kill_down(nodes[usize::from(taker - 1)].id()).await;
    taking.abort();

    // A guest on the peer's host, writing until the drain ends its connection.
    let own = mgr
        .spawn(async move {
            let creating = CreateCellRequest {
                capacity: 64 << 20,
                kind: CellKind::Disk as i32,
                token: Some(1),
                ..Default::default()
            };
            connect(backup).await.create_cell(creating).await.unwrap().into_inner().cell
        })
        .await
        .unwrap();
    let (writing_tx, writing_rx) = futures::channel::oneshot::channel();
    let writer = holder.spawn(async move {
        let g = guest().await;
        assert!(open_cell_retrying(&g, own).await);
        let mut answered = BTreeMap::new();
        let mut writing = Some(writing_tx);
        loop {
            let Ok(seq) = g.next_sequence().await else { break };
            let bytes = wal_block(700, seq, 4096);
            let extent = cladefs::ExtentId { cell: own, sequence: seq };
            if g.write(extent, 0, &bytes).await.is_err()
                || g.commit(cladefs::Commit::Ordered).await.is_err()
            {
                break;
            }
            answered.insert(seq, bytes);
            if let Some(writing) = writing.take() {
                writing.send(()).unwrap();
            }
            madsim::time::sleep(Duration::from_millis(20)).await;
        }
        answered
    });
    writing_rx.await.unwrap();

    let node = holder.id();
    let drained =
        holder.spawn(async move { daemon_on(node).unwrap().drain(BOUND).await }).await.unwrap();
    let left = drained.expect_err("the peer let go of a replica its cell's head names");
    assert_eq!(
        (left.connections, left.embedded, left.uploaders, left.unuploaded, left.lost),
        (0, 0, 0, 0, 0),
        "the host's own cells weren't drained: {left:?}"
    );
    assert_eq!(left.peer_wal_replicas, 1, "{left:?}");
    let answered = writer.await.unwrap();

    kill_down(node).await;
    host_fs::lose(node);
    node_local::start(nodes[0].id());
    let restarted = madsim::runtime::Handle::current().get_node(nodes[0].id()).unwrap();
    mgr.spawn(async move { super::try_take(1, own, 20).await.unwrap() }).await.unwrap();
    verify_blocks(restarted, own, answered).await;
}

/// A peer whose Peer WAL stream never says which replica it is for holds up no drain.
#[madsim::test]
async fn a_stream_that_never_opens_a_replica_holds_up_no_drain() {
    use cladefs::cladefsd::peers::proto::{PeerWalClientMsg, peer_client::PeerClient};

    let (bucket, faults) = world();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(1, &bucket, Kept::peer_wal(1));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    let (connected, connecting) = futures::channel::oneshot::channel();
    let silent = mgr.spawn(async move {
        let _ = connect(1).await;
        // Its peers' listener may come up after its control API.
        let mut client = loop {
            match PeerClient::connect(format!("http://{}", peer(1))).await {
                Ok(client) => break client,
                Err(_) => madsim::time::sleep(Duration::from_millis(20)).await,
            }
        };
        connected.send(()).unwrap();
        client.peer_wal_stream(futures::stream::pending::<PeerWalClientMsg>()).await.map(drop)
    });
    connecting.await.unwrap();
    madsim::time::sleep(Duration::from_secs(1)).await;
    assert!(!silent.is_finished(), "the peer answered a stream that said nothing");
    drain_within(&nodes[0], Duration::from_secs(20)).await;
    assert_eq!(silent.await.unwrap().unwrap_err().code(), tonic::Code::Unavailable);
}

#[madsim::test]
async fn peer_wal_double_node_loss_requires_declare_wal_lost() {
    let _latency = WalLatencyGuard::nvme();
    let (bucket, faults) = world();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(3, &bucket, Kept::peer_wal(3));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    mgr.spawn(async {
        for h in 1..=3 {
            let _ = connect(h).await;
        }
    })
    .await
    .unwrap();

    let cell = create_wal_disk(&mgr).await;
    let (baseline_tx, baseline_rx) = futures::channel::oneshot::channel();
    let (tail_tx, tail_rx) = futures::channel::oneshot::channel();
    let (ready_tx, ready_rx) = futures::channel::oneshot::channel();

    let writer = nodes[0].spawn(async move {
        let g = guest().await;
        assert!(open_cell_retrying(&g, cell).await);
        let s1 = g.next_sequence().await.unwrap();
        let b1 = wal_block(601, s1, 4096);
        g.write(cladefs::ExtentId { cell, sequence: s1 }, 0, &b1).await.unwrap();
        g.commit(cladefs::Commit::Uploaded).await.unwrap();
        // Attach Peer WAL with one commit before blocking cold uploads.
        let s2 = g.next_sequence().await.unwrap();
        let b2 = wal_block(602, s2, 4096);
        g.write(cladefs::ExtentId { cell, sequence: s2 }, 0, &b2).await.unwrap();
        g.commit(cladefs::Commit::Ordered).await.unwrap();
        baseline_tx.send((s1, b1)).unwrap();

        tail_rx.await.unwrap();
        let s3 = g.next_sequence().await.unwrap();
        let b3 = wal_block(603, s3, 4096);
        g.write(cladefs::ExtentId { cell, sequence: s3 }, 0, &b3).await.unwrap();
        g.commit(cladefs::Commit::Ordered).await.unwrap();
        ready_tx.send(()).unwrap();
        std::future::pending::<()>().await;
    });

    let (s1, b1) = baseline_rx.await.unwrap();
    let backup = wait_for_attached_peer(&bucket, cell, ATTACH_WITHIN).await;
    let b1_host = host_index_for_addr(&backup.addr, 3);
    let survivor = if b1_host == 2 { 3 } else { 2 };

    faults.set(Odds { fail_before: 1.0, ..Odds::NONE });
    tail_tx.send(()).unwrap();
    ready_rx.await.unwrap();

    // Simultaneous double-node loss: kill BOTH Host 1 and its backup peer B1.
    writer.abort();
    kill_down(nodes[0].id()).await;
    kill_down(nodes[(b1_host - 1) as usize].id()).await;
    faults.set(Odds::NONE);

    // Surviving host refuses takeover with FAILED_PRECONDITION naming B1's incarnation UUID.
    let err = mgr
        .spawn(async move { take_wal_cell(survivor, cell, 20, false).await.unwrap_err() })
        .await
        .unwrap();
    assert_eq!(err.code(), tonic::Code::FailedPrecondition, "{err}");
    let inc_str = backup.incarnation.to_string();
    assert!(
        err.message().contains(&inc_str),
        "refusal must name lost incarnation {inc_str}: {err}"
    );

    // Operator writes `lost-wal-volumes/<incarnation>` via `declare-wal-lost`.
    bucket_cell::wal_loss::declare(&*bucket, backup.incarnation, "simulated double node loss")
        .await
        .unwrap();

    // Now survivor takes cleanly from the last cold commit and reads the baseline intact.
    mgr.spawn(async move { take_wal_cell(survivor, cell, 20, false).await.unwrap() })
        .await
        .unwrap();
    let mut expected = BTreeMap::new();
    expected.insert(s1, b1);
    verify_blocks(nodes[(survivor - 1) as usize].clone(), cell, expected).await;
}

#[madsim::test]
async fn peer_wal_prefers_cross_zone_backup_peer() {
    let _latency = WalLatencyGuard::nvme();
    let (bucket, faults) = world();
    faults.set(Odds::NONE);
    // Alternating zones: Host 1 = zone-1, Host 2 = zone-0, Host 3 = zone-1.
    let (nodes, _roots) = hosts_keeping(3, &bucket, Kept::peer_wal(3).with_alternating_zones());
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    mgr.spawn(async {
        for h in 1..=3 {
            let _ = connect(h).await;
        }
    })
    .await
    .unwrap();

    let cell = create_wal_disk(&mgr).await;
    let (done_tx, done_rx) = futures::channel::oneshot::channel();
    let (close_tx, close_rx) = futures::channel::oneshot::channel();
    let writer = nodes[0].spawn(async move {
        let g = guest().await;
        assert!(open_cell_retrying(&g, cell).await);
        let s1 = g.next_sequence().await.unwrap();
        let b1 = wal_block(701, s1, 4096);
        g.write(cladefs::ExtentId { cell, sequence: s1 }, 0, &b1).await.unwrap();
        g.commit(cladefs::Commit::Ordered).await.unwrap();
        done_tx.send(()).unwrap();
        close_rx.await.unwrap();
        g.close();
    });

    done_rx.await.unwrap();
    let attached = wait_for_attached_peer(&bucket, cell, ATTACH_WITHIN).await;
    assert_eq!(
        attached.addr,
        peer(2).to_string(),
        "Host 1 (zone-1) must pick Host 2 (zone-0) over Host 3 (zone-1)"
    );
    close_tx.send(()).unwrap();
    writer.await.unwrap();
}

/// Regression test for board 19609: clean close (`Shared::wind_down_clean`) must clear
/// `<C>head.wal_peer = None` and drop the backup peer BEFORE running the optional close
/// checkpoint (`checkpoint_unless_cut`), so a slow or failed/cut-short checkpoint never holds
/// the backup peer open or leaks `<C>head.wal_peer`.
#[madsim::test]
async fn peer_wal_clean_close_detaches_before_checkpoint() {
    let _latency = WalLatencyGuard::nvme();
    let (bucket, faults, objects) = world_of_objects();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peer_wal(2));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    mgr.spawn(async {
        let _ = connect(1).await;
        let _ = connect(2).await;
    })
    .await
    .unwrap();

    let cell = create_wal_disk(&mgr).await;
    let cell_id = bucket_cell::layout::CellId { tenant: 0, id: cell };
    let (attached_tx, attached_rx) = futures::channel::oneshot::channel();
    let (close_tx, close_rx) = futures::channel::oneshot::channel();

    let writer = nodes[0].spawn(async move {
        let g = guest().await;
        assert!(open_cell_retrying(&g, cell).await);
        let s1 = g.next_sequence().await.unwrap();
        let b1 = wal_block(801, s1, 4096);
        g.write(cladefs::ExtentId { cell, sequence: s1 }, 0, &b1).await.unwrap();
        let s_free = g.next_sequence().await.unwrap();
        let b_free = wal_block(802, s_free, 4096);
        g.write(cladefs::ExtentId { cell, sequence: s_free }, 0, &b_free).await.unwrap();
        g.commit(cladefs::Commit::Ordered).await.unwrap();
        attached_tx.send((s1, b1, s_free)).unwrap();
        close_rx.await.unwrap();
        // Free `s_free` while bucket writes are blocked (Peer WAL still acknowledges
        // `Commit::Ordered`) and close immediately. That guarantees `wind_down_clean` has an
        // uncovered `state.freed` segment and therefore MUST enter `checkpoint_unless_cut` ->
        // `writer::checkpoint` on every seed, even if a `BUGGIFY` periodic checkpoint already
        // covered the initial attach commit while `set_wal_peer(Some)` sat in `ZOMBIE_HOLD`
        // (board 19671).
        g.free(cladefs::ExtentId { cell, sequence: s_free }).await.unwrap();
        g.commit(cladefs::Commit::Ordered).await.unwrap();
        g.close();
    });

    let (s1, b1, s_free) = attached_rx.await.unwrap();
    let mut expected = BTreeMap::new();
    expected.insert(s1, b1);
    let _ = wait_for_attached_peer(&bucket, cell, ATTACH_WITHIN).await;

    // Block bucket writes before freeing `s_free` and closing so the free segment cannot be
    // uploaded, acknowledged, and periodically checkpointed before `g.close()` sets `stop = true`.
    faults.set(Odds { fail_before: 1.0, ..Odds::NONE });
    close_tx.send(()).unwrap();
    madsim::time::timeout(Duration::from_secs(15), writer)
        .await
        .expect("Peer WAL ordered free commit must not block on bucket writes")
        .unwrap();
    // Let the daemon's connection task observe EOF and set `progress.stop = true` while bucket
    // writes remain blocked, so `Slots::maybe_checkpoint` cannot start a new periodic checkpoint
    // after we arm the `writer::checkpoint` failpoint and restore the bucket.
    madsim::time::sleep(Duration::from_millis(50)).await;

    let (cp_tx, mut cp_rx) = tokio::sync::mpsc::unbounded_channel::<bool>();
    let objects_cb = Arc::clone(&objects);
    let head_path = object_store::path::Path::from(bucket_cell::layout::head(cell_id));
    let simulation = std::thread::current().id();
    let n0 = nodes[0].id();
    let _clear_cp = RemoveFailpoint("writer::checkpoint");
    fail::cfg_callback("writer::checkpoint", move || {
        use futures::FutureExt as _;
        use object_store::ObjectStore as _;
        if std::thread::current().id() == simulation && madsim::plugin::node() == n0 {
            let bytes = objects_cb
                .get_opts(&head_path, object_store::GetOptions::default())
                .now_or_never()
                .expect("InMemory::get_opts is immediately ready")
                .expect("head object must exist")
                .bytes()
                .now_or_never()
                .expect("InMemory bytes is immediately ready")
                .expect("head bytes must read");
            let record = bucket_cell::layout::Record::decode(cell_id, &bytes)
                .expect("head record must decode");
            // Receiver may already be dropped once the test has checked the close checkpoint.
            let _ = cp_tx.send(record.wal_peer.is_none());
        }
    })
    .unwrap();

    // Restore bucket writes and wait directly for `wind_down_clean`'s close checkpoint to reach
    // `writer::checkpoint`.
    faults.set(Odds::NONE);
    let wal_cleared_before_cp = within(CLEAN_DETACH_WITHIN, cp_rx.recv())
        .await
        .expect("close checkpoint never reached writer::checkpoint within CLEAN_DETACH_WITHIN")
        .expect("writer::checkpoint callback sender dropped unexpectedly");
    drop(_clear_cp);

    assert!(
        wal_cleared_before_cp,
        "head.wal_peer was still set when wind_down_clean entered writer::checkpoint"
    );
    wait_head_wal_peer_cleared(&bucket, cell, CLEAN_DETACH_WITHIN).await.unwrap();
    let head = bucket_cell::head::get(&*bucket, cell_id).await.unwrap().unwrap();
    assert!(head.wal_peer.is_none(), "head.wal_peer must stay cleared: {:?}", head.wal_peer);

    mgr.spawn(async move { take_wal_cell(2, cell, 10, false).await.unwrap() }).await.unwrap();
    verify_blocks(nodes[1].clone(), cell, expected).await;
    nodes[1]
        .spawn(async move {
            let g = guest().await;
            assert!(open_cell_retrying(&g, cell).await, "open cell {cell} to check freed extent");
            let err = g
                .read(cladefs::ExtentId { cell, sequence: s_free }, 0, 4096)
                .await
                .expect_err("freed extent must not be readable after clean close");
            assert_eq!(err, cladefs::Errno::ENOENT);
            g.close();
        })
        .await
        .unwrap();
}

/// Regression test for review #1651 #6781: if the bucket suffers an outage while
/// `Shared::wind_down_clean` is detaching `<C>head.wal_peer = None`, a local reopen (`cut_short`)
/// must interrupt the stalled detach and release the closing hold BEFORE the bucket recovers.
#[madsim::test]
async fn peer_wal_cut_short_interrupts_stalled_detach() {
    let _latency = WalLatencyGuard::nvme();
    let (bucket, faults) = world();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(2, &bucket, Kept::peer_wal(2));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    mgr.spawn(async {
        let _ = connect(1).await;
        let _ = connect(2).await;
    })
    .await
    .unwrap();

    let cell = create_wal_disk(&mgr).await;
    let cell_id = bucket_cell::layout::CellId { tenant: 0, id: cell };
    let (attached_tx, attached_rx) = futures::channel::oneshot::channel();
    let (close_tx, close_rx) = futures::channel::oneshot::channel();

    let writer = nodes[0].spawn(async move {
        let g = guest().await;
        assert!(open_cell_retrying(&g, cell).await);
        let s1 = g.next_sequence().await.unwrap();
        let b1 = wal_block(851, s1, 4096);
        g.write(cladefs::ExtentId { cell, sequence: s1 }, 0, &b1).await.unwrap();
        g.commit(cladefs::Commit::Ordered).await.unwrap();
        attached_tx.send((s1, b1)).unwrap();
        close_rx.await.unwrap();
        g.close();
    });

    let (s1, b1) = attached_rx.await.unwrap();
    let mut expected = BTreeMap::new();
    expected.insert(s1, b1);
    let attached = wait_for_attached_peer(&bucket, cell, ATTACH_WITHIN).await;

    let detach_stalled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stalled_cb = Arc::clone(&detach_stalled);
    let faults_cb = Arc::clone(&faults);
    let simulation = std::thread::current().id();
    let n0 = nodes[0].id();
    let _clear_fp = RemoveFailpoint("writer::set_wal_peer");
    fail::cfg_callback("writer::set_wal_peer", move || {
        if std::thread::current().id() == simulation
            && madsim::plugin::node() == n0
            && !stalled_cb.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            faults_cb.set(Odds { fail_before: 1.0, ..Odds::NONE });
        }
    })
    .unwrap();

    close_tx.send(()).unwrap();
    writer.await.unwrap();

    let entering = Bound::new(CLEAN_DETACH_WITHIN);
    while !detach_stalled.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(!entering.passed(), "close path never entered writer::set_wal_peer: {entering}");
        madsim::time::sleep(Duration::from_millis(20)).await;
    }
    drop(_clear_fp);

    // Confirm the closing uploader is stalled in `set_wal_peer(None)` while holding its backup
    // stream open on Host 2.
    let b1_node = nodes[1].id();
    let b1_store = nodes[1]
        .spawn(async move { daemon_on(b1_node).unwrap().peer_wal_store().unwrap().clone() })
        .await
        .unwrap();
    madsim::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !b1_store.is_disconnected(cell_id, attached.epoch),
        "closing uploader must still be stalled in detach before reopen triggers cut_short"
    );

    // Request a local reopen on Host 1 while the bucket is still 100% returning 503.
    let reopener = nodes[0].spawn(async move {
        let g = guest().await;
        assert!(open_cell_retrying(&g, cell).await, "reopen after bucket recovery failed");
        for (seq, want) in &expected {
            let ext = cladefs::ExtentId { cell, sequence: *seq };
            let got = g.read(ext, 0, want.len() as u64).await.unwrap();
            check_bytes(&got, want, 0, "reopened after cut_short detach");
        }
        g.close();
    });

    // The old uploader must be interrupted by `cut_short` and drop its backup stream BEFORE we
    // restore the bucket.
    let cut_deadline = madsim::time::Instant::now() + Duration::from_secs(5);
    while !b1_store.is_disconnected(cell_id, attached.epoch) {
        assert!(
            madsim::time::Instant::now() < cut_deadline,
            "reopen cut_short did not interrupt stalled detach before bucket recovered"
        );
        madsim::time::sleep(Duration::from_millis(20)).await;
    }

    // Now restore the bucket: the reopener finishes opening, verifies data, closes, and clears
    // `<C>head.wal_peer`.
    faults.set(Odds::NONE);
    within(CLEAN_DETACH_WITHIN, reopener)
        .await
        .expect("reopener did not finish after bucket recovered")
        .unwrap();
    wait_head_wal_peer_cleared(&bucket, cell, CLEAN_DETACH_WITHIN).await.unwrap();
}

/// Regression test for the orphan self-drainer wedge found by Falsim `k8s_rolling_churn`:
/// when `drain_one_orphan` takes `<C>head` (`E1 -> E2`, keeping `<C>head.wal_peer` at `E1`) and
/// its upload then hits a transient failure (`upload::gather` -> `EIO`), the next drain iteration
/// must recognize `<C>head.holder` as its own prior self-drain take and retry `E2 -> E3` instead
/// of mistaking `E2` for a replacement writer and wedging `SIGTERM` drain forever.
#[madsim::test]
async fn peer_wal_orphan_drain_retries_after_transient_upload_failure() {
    let _latency = WalLatencyGuard::nvme();
    let (bucket, faults) = world();
    faults.set(Odds::NONE);
    let (nodes, _roots) = hosts_keeping(3, &bucket, Kept::peer_wal(3));
    let _ended = crate::Ended(nodes.iter().map(|n| n.id()).collect());
    let mgr = manager();
    mgr.spawn(async {
        for h in 1..=3 {
            let _ = connect(h).await;
        }
    })
    .await
    .unwrap();

    let cell = create_wal_disk(&mgr).await;
    let (baseline_tx, baseline_rx) = futures::channel::oneshot::channel();
    let (tail_tx, tail_rx) = futures::channel::oneshot::channel();
    let (ready_tx, ready_rx) = futures::channel::oneshot::channel();

    let writer = nodes[0].spawn(async move {
        let g = guest().await;
        assert!(open_cell_retrying(&g, cell).await);
        let s1 = g.next_sequence().await.unwrap();
        let b1 = wal_block(801, s1, 4096);
        g.write(cladefs::ExtentId { cell, sequence: s1 }, 0, &b1).await.unwrap();
        g.commit(cladefs::Commit::Uploaded).await.unwrap();
        let s2 = g.next_sequence().await.unwrap();
        let b2 = wal_block(802, s2, 4096);
        g.write(cladefs::ExtentId { cell, sequence: s2 }, 0, &b2).await.unwrap();
        g.commit(cladefs::Commit::Ordered).await.unwrap();
        baseline_tx.send((s1, b1, s2, b2)).unwrap();

        tail_rx.await.unwrap();
        let s3 = g.next_sequence().await.unwrap();
        let b3 = wal_block(803, s3, 4096);
        g.write(cladefs::ExtentId { cell, sequence: s3 }, 0, &b3).await.unwrap();
        g.commit(cladefs::Commit::Ordered).await.unwrap();
        ready_tx.send((s3, b3)).unwrap();
        std::future::pending::<()>().await;
    });

    let (s1, b1, s2, b2) = baseline_rx.await.unwrap();
    let backup = wait_for_attached_peer(&bucket, cell, ATTACH_WITHIN).await;
    let b1_host = host_index_for_addr(&backup.addr, 3);
    let survivor = if b1_host == 2 { 3 } else { 2 };

    // Hold cold uploads so `s3` lives ONLY on the backup peer when Host 1 crashes.
    faults.set(Odds { fail_before: 1.0, ..Odds::NONE });
    tail_tx.send(()).unwrap();
    let (s3, b3) = ready_rx.await.unwrap();

    // Crash Host 1 without dropping its backup replica on `b1_host`.
    writer.abort();
    kill_down(nodes[0].id()).await;
    faults.set(Odds::NONE);

    // Fail the FIRST `upload::gather` call after `drain_one_orphan` takes `<C>head` (`E1 -> E2`),
    // forcing `open_cell.wait_uploaded()` to return `Errno(EIO)` while `wal_peer` is still set.
    let _clear_gather = RemoveFailpoint("upload::gather");
    fail::cfg("upload::gather", "1*return").unwrap();

    // Controlled drain on the backup peer must retry orphan self-drain (`E2 -> E3`), upload `s3`,
    // clear `<C>head.wal_peer`, drop its replica, and finish cleanly instead of wedging.
    let b1_handle = nodes[(b1_host - 1) as usize].clone();
    let b1_node = b1_handle.id();
    let drained = b1_handle
        .spawn(async move { daemon_on(b1_node).unwrap().drain(Duration::from_secs(15)).await })
        .await
        .unwrap();
    assert!(
        drained.is_ok(),
        "backup peer wedged during SIGTERM drain after transient upload::gather failure: {drained:?}"
    );
    drop(_clear_gather);

    wait_head_wal_peer_cleared(&bucket, cell, CLEAN_DETACH_WITHIN).await.unwrap();

    // Confirm the survivor reads all three commits (including Peer-WAL-only `s3`) from the bucket
    // after `b1_host` has drained and shut down.
    mgr.spawn(async move { take_wal_cell(survivor, cell, 20, false).await.unwrap() })
        .await
        .unwrap();
    let mut expected = BTreeMap::new();
    expected.insert(s1, b1);
    expected.insert(s2, b2);
    expected.insert(s3, b3);
    verify_blocks(nodes[(survivor - 1) as usize].clone(), cell, expected).await;
}
