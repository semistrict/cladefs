// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: every commit a host holds that the bucket lacks is uploaded, whether or not a guest has
//! its cell open there (boards 20186, 19969), as of a cell a hand-over moved in. What a host has of
//! its cells goes with its daemon, so a drain that answers Ok says that every commit is in the
//! bucket: each scene here drops the host then, and reads all that was answered on another.
//!
//! The bucket answers no write as the last commits are made, and takes no cell's data from then on
//! until the cell moved, or its host is asked to upload it: so no host can have uploaded them before.

use super::cold_base::wan_world;
use super::post_copy::{
    arm, holds_data, host_incarnation, made_cell, quiesce_at, receive_cell_at, serving, start_at,
};
use super::*;
use bucket_cell::faults::{Gate, Odds};
use bucket_cell::head;
use cladefs::cladefsd::control::errno;
use cladefs::cladefsd::control::proto::{
    AbortCellHandoverRequest, CellHandover, CellKind, DeleteCellRequest, DiskHealthMode,
    DiskPlacementMode, FsyncLevel, HandoverCell, ListDisksRequest, PlaceCellRequest,
    ReceiveCellHandoverRequest, SetDiskGovernanceRequest, StatCellResponse,
};
use cladefs::cladefsd::migration::TargetFault;
use cladefs::cladefsd::{drain::Left, guest::Guest};
use cladefs::{CellId, Commit, ExtentId};
use std::collections::BTreeMap;

/// The host that makes and writes every cell.
const SOURCE: u8 = 1;

/// The token a cell is made with, by [`made_cell`].
const MADE: u64 = 10;

/// Longer than any upload of these cells takes, the bucket within reach ([`Bound`]).
const UPLOADED_WITHIN: Duration = Duration::from_secs(60);

/// Longer than a guest waits for a cell whose upload is under way ([`Bound`]).
const OPENED_WITHIN: Duration = Duration::from_secs(5);

/// The drain's own bound, which counts what BUGGIFY holds too.
const DRAIN: Duration = Duration::from_secs(600);

/// A bucket out of reach.
const OUT: Odds = Odds { fail_before: 1.0, ..Odds::NONE };

/// A test of the scene `$name` for cells of each level.
macro_rules! of_each_level {
    ($name:ident) => {
        mod $name {
            use super::FsyncLevel;

            #[madsim::test]
            async fn ordered() {
                super::$name(FsyncLevel::Ordered).await;
            }

            #[madsim::test]
            async fn wal() {
                super::$name(FsyncLevel::Wal).await;
            }
        }
    };
}

/// Hosts 1 to `count`, and their VM manager.
struct Scene {
    bucket: Arc<ObjectBucket>,
    gate: Arc<Gate>,
    nodes: Vec<madsim::runtime::NodeHandle>,
    roots: Vec<PathBuf>,
    manager: madsim::runtime::NodeHandle,
    _ended: Ended,
}

/// A cell, and what its guests wrote and were answered.
#[derive(Clone)]
struct Written {
    cell: u64,
    level: FsyncLevel,
    blocks: BTreeMap<u64, Vec<u8>>,
    /// The address of a Wal cell's backup peer, as of its last writer here.
    backup: Option<String>,
}

impl Written {
    fn new(cell: u64, level: FsyncLevel) -> Self {
        Self { cell, level, blocks: BTreeMap::new(), backup: None }
    }

    fn id(&self) -> CellId {
        CellId { tenant: 0, id: self.cell }
    }
}

/// Commits `count` more blocks of `cell`, open.
async fn write(guest: &Guest, cell: &mut Written, count: u64) {
    for _ in 0..count {
        let sequence = guest.next_sequence().await.unwrap();
        let block = block_of(5, sequence);
        guest.write(ExtentId { cell: cell.cell, sequence }, 0, &block).await.unwrap();
        guest.commit(Commit::Ordered).await.unwrap();
        cell.blocks.insert(sequence, block);
    }
}

/// Commits blocks of `cell`, open, until the bucket has one, and a Wal cell a backup peer of this
/// opening's, not of the host it moved from, with which it goes on with the bucket out of reach.
async fn write_with_a_peer(guest: &Guest, cell: &mut Written, bucket: &ObjectBucket) {
    write(guest, cell, 1).await;
    guest.commit(Commit::Uploaded).await.unwrap();
    let bound = Bound::new(UPLOADED_WITHIN);
    while cell.level == FsyncLevel::Wal {
        let head = head::get(bucket, cell.id()).await.unwrap().unwrap();
        if let Some(peer) = head.wal_peer.filter(|peer| peer.epoch == head.epoch) {
            cell.backup = Some(peer.addr);
            break;
        }
        assert!(!bound.passed(), "no backup peer: {bound}");
        write(guest, cell, 1).await;
        madsim::time::sleep(Duration::from_millis(50)).await;
    }
}

impl Scene {
    async fn new(count: u8) -> Self {
        Self::of(count, Kept::peer_wal(count), world()).await
    }

    async fn of(count: u8, kept: Kept, (bucket, gate): (Arc<ObjectBucket>, Arc<Gate>)) -> Self {
        gate.set(Odds::NONE);
        let (nodes, roots) = hosts_keeping(count, &bucket, kept);
        let ended = Ended(nodes.iter().map(|node| node.id()).collect());
        let scene = Self { bucket, gate, nodes, roots, manager: manager(), _ended: ended };
        for host in 1..=count {
            scene.serves(host).await;
        }
        scene
    }

    fn node(&self, host: u8) -> madsim::runtime::NodeHandle {
        let id = self.nodes[usize::from(host) - 1].id();
        madsim::runtime::Handle::current().get_node(id).unwrap()
    }

    async fn serves(&self, host: u8) {
        self.node(host).spawn(async { drop(serving().await) }).await.unwrap();
    }

    async fn head(&self, cell: &Written) -> bucket_cell::layout::Head {
        head::get(&*self.bucket, cell.id()).await.unwrap().unwrap()
    }

    /// `count` cells of `level` the source made and a guest each writes: all in the bucket but their
    /// last commits, made once `out` had it take none, which it does still. A Wal cell's backup peer
    /// has those.
    async fn writing(
        &self,
        level: FsyncLevel,
        count: usize,
        out: impl FnOnce(&Gate),
    ) -> Vec<(Written, Guest)> {
        let mut writing = Vec::new();
        for _ in 0..count {
            let cell = made_cell(&self.manager, CellKind::Disk, level).await;
            let mut written = Written::new(cell, level);
            let bucket = self.bucket.clone();
            let first = async move {
                let guest = guest().await;
                guest.open_cell(written.id()).await.unwrap();
                write_with_a_peer(&guest, &mut written, &bucket).await;
                (written, guest)
            };
            writing.push(self.node(SOURCE).spawn(first).await.unwrap());
        }
        out(&self.gate);
        let last = async move {
            for (written, guest) in &mut writing {
                write(guest, written, 4).await;
            }
            writing
        };
        self.node(SOURCE).spawn(last).await.unwrap()
    }

    /// A cell of `level` whose VM went at the source, its last commits not uploaded, and the plan of
    /// its move to [`target_of`] it, as its VM manager makes it. The bucket answers again, but takes no
    /// cell's data until the cell arrived somewhere, or its host is to upload it
    /// ([`Self::may_upload`]).
    async fn closed(&self, level: FsyncLevel) -> (Written, CellHandover) {
        // Unanswered, and not refused: a host writes one object at a time once a write failed, and would
        // write no head then for as long as the bucket holds its data.
        let unanswered = |gate: &Gate| gate.hold_writes(Some(|_| true));
        let (written, guest) = self.writing(level, 1, unanswered).await.remove(0);
        let plan = self.quiesced(&written, guest).await;
        let plan = self.to(plan, target_of(&written)).await;
        let stat = self.stat(SOURCE, &written).await.expect("the source's cell");
        assert!(stat.uploaded < stat.committed, "the source uploaded all of it: {stat:?}");
        self.gate.hold_writes(Some(holds_data));
        (written, plan)
    }

    /// `plan`, which names `host` as its target.
    async fn to(&self, mut plan: CellHandover, host: u8) -> CellHandover {
        plan.cells[0].target_incarnation = host_incarnation(&self.node(host)).await;
        plan
    }

    /// The bucket takes the cells' data again.
    fn may_upload(&self) {
        self.gate.hold_writes(None);
    }

    /// Closes `cell`, which `guest` has open at the source, for a move, as its VM manager does: the
    /// move's plan.
    async fn quiesced(&self, cell: &Written, guest: Guest) -> CellHandover {
        self.quiesced_at(SOURCE, MADE, cell, guest).await
    }

    /// [`Self::quiesced`] at `host`, where `cell` has `token`.
    async fn quiesced_at(
        &self,
        host: u8,
        token: u64,
        cell: &Written,
        guest: Guest,
    ) -> CellHandover {
        let id = cell.cell;
        let quiesced = async move {
            let barrier = quiesce_at(host, token, id).await;
            guest.close();
            barrier
        };
        let barrier = self.node(host).spawn(quiesced).await.unwrap();
        plan(cell, token, barrier.committed, barrier.writer_epoch)
    }

    /// Has the source end the hand-over of `plan`.
    async fn aborted(&self, plan: CellHandover) {
        let request = AbortCellHandoverRequest { plan: Some(plan) };
        let abort = async move { connect(SOURCE).await.abort_cell_handover(request).await };
        self.manager.spawn(abort).await.unwrap().unwrap();
        self.may_upload();
    }

    /// Moves the cell of `plan` from host `from` to host `to`.
    async fn moves(&self, plan: CellHandover, from: u8, to: u8) {
        let offered = self.offered(plan, from).await;
        self.received(offered, to).await;
    }

    async fn offered(&self, plan: CellHandover, from: u8) -> ReceiveCellHandoverRequest {
        self.manager.spawn(start_at(from, plan)).await.unwrap()
    }

    async fn received(&self, offered: ReceiveCellHandoverRequest, to: u8) {
        let moved = async move { drop(receive_cell_at(to, offered).await.unwrap()) };
        self.manager.spawn(moved).await.unwrap();
        self.may_upload();
    }

    /// What `host` says of `cell`, not opened: none of one that moved in and that no writer here has
    /// taken yet (`ESTALE`).
    async fn stat(&self, host: u8, cell: &Written) -> Option<StatCellResponse> {
        let request = StatCellRequest { tenant: 0, cell: cell.cell };
        let stat = async move { connect(host).await.stat_cell(request).await };
        match self.manager.spawn(stat).await.unwrap() {
            Ok(stat) => Some(stat.into_inner()),
            Err(status) if errno(&status) == Some(cladefs::Errno::ESTALE) => None,
            Err(status) => panic!("host {host}: {status}"),
        }
    }

    /// Has the source make its new cells on `disk` of its two.
    async fn makes_on(&self, disk: usize) {
        let placed = async move {
            use DiskPlacementMode::{DiskPlacementDrain, DiskPlacementReadWrite};
            let mut client = connect(SOURCE).await;
            for (at, placement) in [(disk, DiskPlacementReadWrite), (1 - disk, DiskPlacementDrain)]
            {
                let governed = SetDiskGovernanceRequest {
                    id: format!("disk-{at}"),
                    placement: Some(placement as i32),
                    ..SetDiskGovernanceRequest::default()
                };
                client.set_disk_governance(governed).await.unwrap();
            }
        };
        self.manager.spawn(placed).await.unwrap();
    }

    /// Waits until `host` uploaded every commit of `cell` it holds.
    async fn uploaded(&self, host: u8, cell: &Written) {
        self.may_upload();
        let bound = Bound::new(UPLOADED_WITHIN);
        loop {
            let stat = self.stat(host, cell).await;
            if stat.as_ref().is_some_and(|stat| stat.uploaded >= stat.committed) {
                return;
            }
            assert!(!bound.passed(), "host {host} left commits not uploaded, {bound}: {stat:?}");
            madsim::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Drains `host`'s daemon, as SIGTERM does, within `most`: whether it exits 0, or what is left.
    async fn drained(&self, host: u8, most: Duration) -> Result<(), Left> {
        self.may_upload();
        self.node(host).spawn(async move { serving().await.drain(most).await }).await.unwrap()
    }

    /// [`Self::drained`], as soon as there is a daemon, served yet or not: `Err` if its boot failed
    /// first, which ends it there, and is no exit 0 either.
    async fn drained_whatever_its_boot(
        &self,
        host: u8,
        most: Duration,
    ) -> Result<Result<(), Left>, madsim::task::JoinError> {
        let node = self.node(host);
        let daemon = loop {
            if let Some(daemon) = daemon_on(node.id()) {
                break daemon;
            }
            madsim::time::sleep(Duration::from_millis(1)).await;
        };
        node.spawn(async move { daemon.drain(most).await }).await
    }

    /// `host` goes, and its disk with it.
    async fn gone(&self, host: u8) {
        let node = self.node(host).id();
        kill_down(node).await;
        host_fs::lose(node);
    }

    /// Drains `host`, which must exit 0, and takes it and its disk away, as a pod's end does.
    async fn retired(&self, host: u8) {
        self.drained(host, DRAIN).await.unwrap_or_else(|left| panic!("host {host}: {left}"));
        self.gone(host).await;
    }

    /// `host`, which never had `cell`, takes it from the bucket and finds all of it.
    async fn found_by(&self, host: u8, cell: &Written) {
        let request = CreateCellRequest {
            cell: cell.cell,
            token: Some(MADE + 90),
            capacity: 64 << 20,
            kind: CellKind::Disk as i32,
            fsync: cell.level as i32,
            ..CreateCellRequest::default()
        };
        let took = async move { connect(host).await.create_cell(request).await };
        self.manager.spawn(took).await.unwrap().unwrap();
        self.has(host, cell).await;
    }

    /// `host`'s guest opens `cell` as [`opened`] does, and writes more of it.
    async fn written_on_by(&self, host: u8, mut cell: Written) -> Written {
        let writing = async move {
            let guest = opened(&cell).await;
            write(&guest, &mut cell, 2).await;
            guest.close();
            cell
        };
        self.node(host).spawn(writing).await.unwrap()
    }

    /// `host`'s guest opens `cell` at its first try, soon, and finds every block answered.
    async fn has(&self, host: u8, cell: &Written) {
        let cell = cell.clone();
        self.node(host).spawn(async move { opened(&cell).await.close() }).await.unwrap();
    }
}

/// A guest of this host's that opened `cell` at its first try, soon, and found every block answered.
async fn opened(cell: &Written) -> Guest {
    let guest = guest().await;
    let opened = within(OPENED_WITHIN, guest.open_cell(cell.id())).await;
    opened.unwrap_or_else(|bound| panic!("the opening waited: {bound}")).unwrap();
    for (&sequence, block) in &cell.blocks {
        let extent = ExtentId { cell: cell.cell, sequence };
        let read = guest.read(extent, 0, block.len() as u64).await;
        assert!(read.as_ref() == Ok(block), "block {sequence} was lost: {:?}", read.map(drop));
    }
    guest
}

/// Whether `host` is `cell`'s backup peer's.
fn backs(host: u8, cell: &Written) -> bool {
    cell.backup.as_ref().is_some_and(|named| *named == peer(host).to_string())
}

/// Host 2, or host 3 if that is `cell`'s backup peer's, which the cell would move to only once the
/// bucket has all of it.
fn target_of(cell: &Written) -> u8 {
    if backs(2, cell) { 3 } else { 2 }
}

/// [`target_of`] `cell`, and the other of hosts 2 and 3.
fn target_and_other(cell: &Written) -> (u8, u8) {
    let target = target_of(cell);
    (target, 5 - target)
}

/// A plan that doesn't say which host the cell goes to.
fn plan(cell: &Written, token: u64, committed: u64, writer_epoch: u64) -> CellHandover {
    let entry = HandoverCell {
        cell: cell.cell,
        source_token: token,
        committed,
        writer_epoch,
        target_token: token + 2,
        ..Default::default()
    };
    let mut secret = vec![0x75; 16];
    secret.extend(cell.cell.to_le_bytes());
    secret.extend(token.to_le_bytes());
    CellHandover { tenant: 0, secret, cells: vec![entry] }
}

/// Up to `most`, as the seed says.
async fn a_while(most: Duration) {
    use madsim::rand::Rng as _;
    let millis = madsim::rand::thread_rng().gen_range(0..most.as_millis() as u64);
    madsim::time::sleep(Duration::from_millis(millis)).await;
}

/// Board 20186: a cell moved in, that no guest opened here, and its host drained right after.
async fn a_drain_uploads_what_a_move_brought(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    let (cell, plan) = scene.closed(level).await;
    let (target, other) = target_and_other(&cell);
    scene.moves(plan, SOURCE, target).await;
    scene.retired(target).await;
    scene.found_by(other, &cell).await;
}
of_each_level!(a_drain_uploads_what_a_move_brought);

/// The same with no drain: the upload waits for nobody to ask for it.
async fn a_moved_cell_is_uploaded_unasked(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    let (cell, plan) = scene.closed(level).await;
    let (target, other) = target_and_other(&cell);
    scene.moves(plan, SOURCE, target).await;
    scene.uploaded(target, &cell).await;
    scene.gone(target).await;
    scene.found_by(other, &cell).await;
}
of_each_level!(a_moved_cell_is_uploaded_unasked);

/// SIGTERM as the daemon boots, the bucket out of reach and its disk hung or not: it has no commit
/// of any cell's, whatever the daemon before it left, and ends within its bound.
#[madsim::test]
async fn a_drain_amid_a_boot_leaves_no_commit() {
    let scene = Scene::new(3).await;
    let (_cell, guest) =
        scene.writing(FsyncLevel::Ordered, 1, |gate| gate.set(OUT)).await.remove(0);
    let node = scene.node(SOURCE).id();
    kill_down(node).await;
    drop(guest);
    node_local::start(node);
    a_while(Duration::from_millis(300)).await;
    let hung = madsim::rand::random();
    if hung {
        host_fs::faults::stall_disk(node, &scene.roots[0]);
    }
    // Less than the boot tries for, whose failure would end the daemon, and its drain with it.
    let most = Duration::from_secs(3);
    let drained = within(most * 2, scene.drained_whatever_its_boot(SOURCE, most)).await;
    if hung {
        host_fs::faults::unstall_disk(node, &scene.roots[0]);
    }
    let drained = drained.unwrap_or_else(|bound| panic!("the drain hung with the boot: {bound}"));
    if let Err(left) = drained.expect("the boot failed first") {
        assert_eq!((left.unuploaded, left.lost), (0, 0), "{left}");
    }
}

/// The backup peer of `cell`, and the two other hosts of the four that aren't its source,
/// [`target_of`] it first.
fn around(cell: &Written) -> (u8, [u8; 2]) {
    let (backup, others): (Vec<u8>, Vec<u8>) = (2..=4).partition(|&host| backs(host, cell));
    (backup[0], others.try_into().unwrap())
}

/// Board 19969: the target has every commit of a Wal cell that moved to it closed, so that it needs
/// nothing of the source's backup peer, lost before the target could upload them.
async fn a_moved_cell_outlives_its_backup_peer(guest_opens: bool) {
    let scene = Scene::new(4).await;
    let (mut cell, plan) = scene.closed(FsyncLevel::Wal).await;
    let (backup, [target, reader]) = around(&cell);
    let offered = scene.offered(plan, SOURCE).await;
    scene.gone(backup).await;
    scene.received(offered, target).await;
    if guest_opens {
        cell = scene.written_on_by(target, cell).await;
    }
    scene.retired(target).await;
    assert_eq!(scene.head(&cell).await.wal_peer, None);
    scene.found_by(reader, &cell).await;
}

#[madsim::test]
async fn a_drain_needs_no_lost_backup_peer() {
    a_moved_cell_outlives_its_backup_peer(false).await;
}

#[madsim::test]
async fn a_guest_needs_no_lost_backup_peer() {
    a_moved_cell_outlives_its_backup_peer(true).await;
}

/// The backup peer of a Wal cell that moved is let go once its target uploaded the cell, opened or
/// not, so that its own drain ends (board 19969).
#[madsim::test]
async fn a_moved_cells_backup_peer_can_drain() {
    let scene = Scene::new(4).await;
    let (cell, plan) = scene.closed(FsyncLevel::Wal).await;
    let (backup, [target, reader]) = around(&cell);
    scene.moves(plan, SOURCE, target).await;
    scene.retired(backup).await;
    scene.retired(target).await;
    scene.found_by(reader, &cell).await;
}

/// A Wal cell moves to its backup peer's host, its plan saying so or not, and that host ends at once,
/// before it could upload anything: no commit answered is lost. They were in two daemons' memory until
/// the source had uploaded them, which it does before it offers the cell.
async fn a_cell_moves_to_its_backup_peer_uploaded(named: bool) {
    let scene = Scene::new(4).await;
    let (cell, mut plan) = scene.closed(FsyncLevel::Wal).await;
    let (backup, [_, reader]) = around(&cell);
    plan = scene.to(plan, backup).await;
    if !named {
        plan.cells[0].target_incarnation = 0;
    }
    let mut offering = scene.manager.spawn(start_at(SOURCE, plan));
    let early = within(Duration::from_secs(20), &mut offering).await;
    assert!(early.is_err(), "offered with its backup's the only other copy");
    scene.may_upload();
    let offered = within(UPLOADED_WITHIN, offering).await.expect("its upload never ended");
    let offered = offered.unwrap();
    scene.gate.hold_writes(Some(holds_data));
    let moved = async move { drop(receive_cell_at(backup, offered).await.unwrap()) };
    scene.manager.spawn(moved).await.unwrap();
    let backs = scene.head(&cell).await.wal_peer;
    assert!(backs.is_none_or(|by| by.addr != peer(backup).to_string()), "its own backup");
    scene.gone(backup).await;
    scene.may_upload();
    scene.found_by(reader, &cell).await;
}

#[madsim::test]
async fn a_cell_moves_to_its_named_backup_peer_uploaded() {
    a_cell_moves_to_its_backup_peer_uploaded(true).await;
}

#[madsim::test]
async fn a_cell_that_may_move_to_its_backup_peer_is_uploaded() {
    a_cell_moves_to_its_backup_peer_uploaded(false).await;
}

/// The backup peer of a cell in memory at its host, no VM having it, drains and goes with its disk:
/// the cell is its host's still, whose drain uploads it.
#[madsim::test]
async fn a_backup_peer_that_goes_leaves_the_cell_to_its_host() {
    let scene = Scene::new(4).await;
    let (cell, _plan) = scene.closed(FsyncLevel::Wal).await;
    let (backup, [_, reader]) = around(&cell);
    let draining = scene.node(backup).spawn(async { serving().await.drain(DRAIN).await });
    a_while(Duration::from_secs(2)).await;
    scene.gone(backup).await;
    drop(draining);
    scene.retired(SOURCE).await;
    assert_eq!(scene.head(&cell).await.wal_peer, None);
    scene.found_by(reader, &cell).await;
}

/// The same with both told to drain at once, as a deployment's end tells them.
#[madsim::test]
async fn a_moved_cell_and_its_backup_peer_can_drain_together() {
    let scene = Scene::new(4).await;
    let (cell, plan) = scene.closed(FsyncLevel::Wal).await;
    let (backup, [target, reader]) = around(&cell);
    scene.moves(plan, SOURCE, target).await;
    futures::join!(scene.retired(backup), scene.retired(target));
    scene.found_by(reader, &cell).await;
}

/// A guest that opens a cell just moved, whatever its upload is at, neither waits for that nor is
/// refused.
async fn a_guest_opens_a_moved_cell_through_its_upload(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    let (cell, plan) = scene.closed(level).await;
    let (target, other) = target_and_other(&cell);
    scene.moves(plan, SOURCE, target).await;
    a_while(Duration::from_secs(3)).await;
    let cell = scene.written_on_by(target, cell).await;
    scene.retired(target).await;
    scene.found_by(other, &cell).await;
}
of_each_level!(a_guest_opens_a_moved_cell_through_its_upload);

/// A cell moved on by the host it moved to, whatever its upload there is at, arrives whole: a Wal one
/// at its first backup peer's host.
async fn a_moved_cell_moves_on_through_its_upload(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    let (cell, first) = scene.closed(level).await;
    let (target, other) = target_and_other(&cell);
    scene.moves(first, SOURCE, target).await;
    a_while(Duration::from_secs(3)).await;
    // Never opened at that host, for all its VM manager knows.
    scene.moves(plan(&cell, MADE + 2, 0, 0), target, other).await;
    // Neither has any of the cell that is its own to upload.
    scene.retired(target).await;
    scene.retired(SOURCE).await;
    scene.has(other, &cell).await;
}
of_each_level!(a_moved_cell_moves_on_through_its_upload);

/// The bucket goes out of reach about as the upload of a moved cell starts. The daemon left running
/// uploads the cell once the bucket is back.
async fn an_outage_leaves_no_moved_cell_behind(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    let (cell, plan) = scene.closed(level).await;
    let (target, other) = target_and_other(&cell);
    scene.moves(plan, SOURCE, target).await;
    a_while(Duration::from_secs(2)).await;
    scene.gate.set(OUT);
    madsim::time::sleep(Duration::from_secs(90)).await;
    scene.gate.set(Odds::NONE);
    scene.uploaded(target, &cell).await;
    scene.gone(target).await;
    scene.found_by(other, &cell).await;
}
of_each_level!(an_outage_leaves_no_moved_cell_behind);

/// The same, and the daemon drains meanwhile: it exits 0 with the cell uploaded, or says that it
/// isn't.
async fn a_drain_in_an_outage_says_what_it_left(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    let (cell, plan) = scene.closed(level).await;
    let (target, other) = target_and_other(&cell);
    scene.moves(plan, SOURCE, target).await;
    a_while(Duration::from_secs(2)).await;
    scene.gate.set(OUT);
    if let Err(left) = scene.drained(target, Duration::from_secs(20)).await {
        assert_eq!(left.unuploaded, 1, "{left}");
        return;
    }
    scene.gate.set(Odds::NONE);
    scene.gone(target).await;
    scene.found_by(other, &cell).await;
}
of_each_level!(a_drain_in_an_outage_says_what_it_left);

/// A cell whose VM went for a move that is given up, or never begun, is the source's to upload. A
/// Wal cell's backup peer is let go with that, and drains as well.
async fn a_drain_uploads_a_cell_that_never_moved(level: FsyncLevel) {
    let scene = Scene::new(4).await;
    let (cell, plan) = scene.closed(level).await;
    match madsim::rand::random::<u8>() % 3 {
        0 => {}
        1 => scene.aborted(plan).await,
        _ => {
            drop(scene.offered(plan.clone(), SOURCE).await);
            scene.aborted(plan).await;
        }
    }
    scene.retired(SOURCE).await;
    assert_eq!(scene.head(&cell).await.wal_peer, None);
    let mut reader = 3;
    if level == FsyncLevel::Wal {
        let (backup, others) = around(&cell);
        scene.retired(backup).await;
        reader = others[0];
    }
    scene.found_by(reader, &cell).await;
}
of_each_level!(a_drain_uploads_a_cell_that_never_moved);

/// Long after a hand-over was given up, its VM paused all the while, another begins with the same
/// plan's writer: the source uploads nothing that would have it refused. A Wal cell's backup peer
/// waits less for its writer: a minute, then takes the cell to upload what it has of it.
async fn a_cell_given_up_moves_by_another_plan(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    let (cell, first) = scene.closed(level).await;
    drop(scene.offered(first.clone(), SOURCE).await);
    scene.aborted(first.clone()).await;
    a_while(Duration::from_secs(if level == FsyncLevel::Ordered { 200 } else { 40 })).await;
    let second = CellHandover { secret: vec![0x76; 32], ..first };
    let (target, other) = target_and_other(&cell);
    scene.moves(second, SOURCE, target).await;
    scene.retired(target).await;
    scene.found_by(other, &cell).await;
}
of_each_level!(a_cell_given_up_moves_by_another_plan);

/// A move that landed, its target cut short before it noted that: its drain asks the cell's head.
async fn a_drain_uploads_what_moved_unheard(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    let (cell, plan) = scene.closed(level).await;
    let (target, other) = target_and_other(&cell);
    let offered = scene.offered(plan, SOURCE).await;
    arm(&scene.node(target), Some(TargetFault::AfterAccept)).await;
    let moved = async move { receive_cell_at(target, offered).await };
    scene.manager.spawn(moved).await.unwrap().unwrap_err();
    scene.retired(target).await;
    scene.found_by(other, &cell).await;
}
of_each_level!(a_drain_uploads_what_moved_unheard);

/// A disk read-only as its daemon boots, as ext4 leaves one it found an error on, keeps its daemon
/// from serving nothing: it is offline, and nothing new goes there. What was there the bucket has, as
/// whatever a daemon leaves, so the cell opens on the other disk and a drain answers Ok. Repaired, and
/// the daemon started again, it takes cells again.
#[madsim::test]
async fn a_read_only_disk_keeps_no_other_from_serving() {
    let kept = Kept { extra_rw_disks: 1, ..Kept::peer_wal(3) };
    let scene = Scene::of(3, kept, world()).await;
    let broken = madsim::rand::random::<usize>() % 2;
    scene.makes_on(broken).await;
    let (cell, guest) = scene.writing(FsyncLevel::Ordered, 1, |gate| gate.set(OUT)).await.remove(0);
    scene.gate.set(Odds::NONE);
    scene.uploaded(SOURCE, &cell).await;
    let disk = scene.roots[0].join(format!("disk{broken}"));
    let on_it = async |id: CellId| {
        let disk = disk.clone();
        let at =
            async move { serving().await.cell_path(id).is_some_and(|at| at.starts_with(disk)) };
        scene.node(SOURCE).spawn(at).await.unwrap()
    };
    let offline = async || {
        let listing = async move { connect(SOURCE).await.list_disks(ListDisksRequest {}).await };
        let disks = scene.manager.spawn(listing).await.unwrap().unwrap().into_inner().disks;
        assert_eq!(disks.len(), 2, "{disks:?}");
        let offline = DiskHealthMode::DiskHealthOffline as i32;
        disks.iter().filter(|disk| disk.state == offline).count()
    };
    assert!(on_it(cell.id()).await, "where the cell was made");
    let node = scene.node(SOURCE).id();
    kill_down(node).await;
    drop(guest);
    host_fs::faults::make_read_only(node, &disk);
    node_local::start(node);
    scene.serves(SOURCE).await;

    assert_eq!(offline().await, 1);
    scene.found_by(SOURCE, &cell).await;
    assert!(!on_it(cell.id()).await, "the cell on the disk offline");
    for _ in 0..6 {
        let made = made_cell(&scene.manager, CellKind::Disk, FsyncLevel::Ordered).await;
        assert!(!on_it(CellId { tenant: 0, id: made }).await, "a new cell on the disk offline");
    }
    scene.drained(SOURCE, DRAIN).await.unwrap_or_else(|left| panic!("{left}"));

    host_fs::faults::revive_disk(node, &disk);
    restart_host(node).await;
    scene.serves(SOURCE).await;
    assert_eq!(offline().await, 0);
    scene.makes_on(broken).await;
    let made = made_cell(&scene.manager, CellKind::Disk, FsyncLevel::Ordered).await;
    assert!(on_it(CellId { tenant: 0, id: made }).await, "no new cell on the disk repaired");
    scene.found_by(SOURCE, &cell).await;
}

/// A cell moved as soon as it was made: its source took it and never wrote to it, so that its head
/// is as a take under way leaves it. A drain doesn't wait for that take to end, which it never does.
async fn a_cell_moved_as_it_was_made_holds_up_no_drain(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    // What it holds up may have the source write to every cell before it moves.
    bucket_cell::buggify::disable();
    let mut moved = Vec::new();
    // Its source gets to write to one now and then all the same.
    for _ in 0..20 {
        let request = CreateCellRequest {
            token: Some(MADE),
            capacity: 64 << 20,
            kind: CellKind::Disk as i32,
            fsync: level as i32,
            ..CreateCellRequest::default()
        };
        let making = async move { connect(SOURCE).await.create_cell(request).await };
        let made = scene.manager.spawn(making).await.unwrap().unwrap().into_inner();
        let cell = Written::new(made.cell, level);
        scene.moves(plan(&cell, MADE, 0, 0), SOURCE, 2).await;
        let left_so = scene.head(&cell).await.mid_take();
        moved.push(cell);
        if left_so {
            break;
        }
    }
    let last = scene.head(moved.last().unwrap()).await;
    assert!(last.mid_take(), "the source wrote to all of them");
    a_while(Duration::from_secs(3)).await;
    // Less than whoever reads such a head waits for its first state.
    let drained = within(Duration::from_secs(6), scene.drained(2, DRAIN)).await;
    drained.unwrap_or_else(|bound| panic!("the drain waited: {bound}")).unwrap();
    scene.gone(2).await;
    for cell in &moved {
        scene.found_by(3, cell).await;
    }
}
of_each_level!(a_cell_moved_as_it_was_made_holds_up_no_drain);

/// A guest opens a cell just moved as its upload is due, and goes for a move on, its last commits
/// not uploaded: the upload goes on in the epoch that guest wrote in, by which the hand-over's plan
/// goes.
async fn a_guest_closes_a_moved_cell_as_its_upload_is_due(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    let (mut cell, first) = scene.closed(level).await;
    let (target, other) = target_and_other(&cell);
    scene.moves(first, SOURCE, target).await;
    // About when the upload begins, which BUGGIFY holds up for longer than all that follows.
    madsim::time::sleep(Duration::from_millis(900)).await;
    a_while(Duration::from_millis(400)).await;
    let (gate, bucket) = (scene.gate.clone(), scene.bucket.clone());
    let writing = async move {
        let guest = opened(&cell).await;
        write_with_a_peer(&guest, &mut cell, &bucket).await;
        gate.set(OUT);
        within(UPLOADED_WITHIN, write(&guest, &mut cell, 2)).await.unwrap();
        (cell, guest)
    };
    let (cell, guest) = scene.node(target).spawn(writing).await.unwrap();
    let second = scene.quiesced_at(target, MADE + 2, &cell, guest).await;
    scene.gate.set(Odds::NONE);
    madsim::time::sleep(Duration::from_secs(20)).await;
    scene.moves(second, target, other).await;
    scene.has(other, &cell).await;
}
of_each_level!(a_guest_closes_a_moved_cell_as_its_upload_is_due);

/// Who may want a cell while what a move brought of it is uploaded.
#[derive(Clone, Copy, PartialEq)]
enum Wants {
    Deletion,
    Placement,
    Move,
    Guest,
}

/// Whoever wants a cell just moved waits for no upload of it, which over a slow link takes long.
async fn nobody_waits_for_an_upload(wants: Wants) {
    let (_, gate) = world();
    let (bucket, link) = wan_world();
    let scene = Scene::of(4, Kept::peer_wal(4), (bucket, gate)).await;
    let cell = made_cell(&scene.manager, CellKind::Disk, FsyncLevel::Ordered).await;
    let mut cell = Written::new(cell, FsyncLevel::Ordered);
    let slow = link.clone();
    let writing = async move {
        let guest = guest().await;
        guest.open_cell(cell.id()).await.unwrap();
        write(&guest, &mut cell, 1).await;
        guest.commit(Commit::Uploaded).await.unwrap();
        // A head goes in a moment, the cell's blocks in minutes. What the bucket has, a host that
        // takes the cell reads as fast as ever.
        slow.set_uplink(2 << 10);
        write(&guest, &mut cell, 100).await;
        (cell, guest)
    };
    let (cell, guest) = scene.node(SOURCE).spawn(writing).await.unwrap();
    let first = scene.quiesced(&cell, guest).await;
    scene.moves(first, SOURCE, 2).await;
    a_while(Duration::from_secs(10)).await;
    let wanted = async {
        let id = cell.cell;
        match wants {
            Wants::Deletion => {
                let request = DeleteCellRequest { tenant: 0, cell: id };
                let deleting = async move { connect(2).await.delete_cell(request).await };
                scene.manager.spawn(deleting).await.unwrap().map(drop)
            }
            Wants::Placement => {
                let request = PlaceCellRequest { cell: id, token: MADE + 3, ..Default::default() };
                let placing = async move { connect(2).await.place_cell(request).await };
                scene.manager.spawn(placing).await.unwrap().unwrap();
                // Placed as it is in memory: nothing it was told is undone, and its guest has it.
                let request = PlaceCellRequest { cell: id, token: MADE + 2, ..Default::default() };
                let placing = async move { connect(2).await.place_cell(request).await };
                let late = scene.manager.spawn(placing).await.unwrap().unwrap_err();
                assert_eq!(errno(&late), Some(cladefs::Errno::ESTALE), "{late}");
                scene.has(2, &cell).await;
                Ok(())
            }
            Wants::Move => {
                scene.moves(plan(&cell, MADE + 2, 0, 0), 2, 3).await;
                Ok(())
            }
            Wants::Guest => {
                scene.has(2, &cell).await;
                Ok(())
            }
        }
    };
    let got = within(Duration::from_secs(20), wanted).await;
    got.unwrap_or_else(|bound| panic!("the upload was waited for: {bound}")).unwrap();
    // Each left the upload to be done all the same.
    link.set_uplink(0);
    let holder = if wants == Wants::Move { 3 } else { 2 };
    scene.retired(holder).await;
    if wants != Wants::Deletion {
        scene.found_by(4, &cell).await;
    }
}

#[madsim::test]
async fn a_deletion_waits_for_no_upload() {
    nobody_waits_for_an_upload(Wants::Deletion).await;
}

#[madsim::test]
async fn a_placement_waits_for_no_upload() {
    nobody_waits_for_an_upload(Wants::Placement).await;
}

#[madsim::test]
async fn a_move_waits_for_no_upload() {
    nobody_waits_for_an_upload(Wants::Move).await;
}

#[madsim::test]
async fn a_guest_waits_for_no_upload() {
    nobody_waits_for_an_upload(Wants::Guest).await;
}

/// Board 17949 / nightly `drain_wedge`: another host calls `PlaceCell` at a higher token while
/// this host has the cell of the previous placement, no VM having it, with commits not uploaded.
/// `place_token` clears the old directory from `head.copy`, and this host lets the cell go, fenced
/// for good, rather than trying again until the drain's bound.
#[madsim::test]
async fn a_foreign_placement_holds_up_no_drain() {
    let scene = Scene::new(3).await;
    bucket_cell::buggify::disable();
    let id = made_cell(&scene.manager, CellKind::Disk, FsyncLevel::Ordered).await;
    let mut cell = Written::new(id, FsyncLevel::Ordered);
    // Give host 2 its own local directory for `cell`, then return the cell to `SOURCE` at a higher
    // token and commit there with the bucket out of reach before its guest closes it.
    let create_on_2 = CreateCellRequest {
        cell: cell.cell,
        token: Some(MADE + 1),
        capacity: 64 << 20,
        kind: CellKind::Disk as i32,
        fsync: FsyncLevel::Ordered as i32,
        ..CreateCellRequest::default()
    };
    scene
        .manager
        .spawn(async move { connect(2).await.create_cell(create_on_2).await })
        .await
        .unwrap()
        .unwrap();
    let place_on_src = PlaceCellRequest { cell: cell.cell, token: MADE + 2, ..Default::default() };
    scene
        .manager
        .spawn(async move { connect(SOURCE).await.place_cell(place_on_src).await })
        .await
        .unwrap()
        .unwrap();
    let gate = scene.gate.clone();
    let bucket = scene.bucket.clone();
    let (cell, source_copy) = scene
        .node(SOURCE)
        .spawn(async move {
            let guest = guest().await;
            guest.open_cell(cell.id()).await.unwrap();
            write(&guest, &mut cell, 1).await;
            guest.commit(Commit::Uploaded).await.unwrap();
            let source_copy = head::get(&*bucket, cell.id()).await.unwrap().unwrap().copy;
            gate.set(OUT);
            write(&guest, &mut cell, 2).await;
            guest.close();
            (cell, source_copy)
        })
        .await
        .unwrap();
    assert!(source_copy.is_some());

    // Host 2 fences `SOURCE` with `PlaceCell` at a higher token without opening the cell.
    scene.gate.set(Odds::NONE);
    let place_on_2 = PlaceCellRequest { cell: cell.cell, token: MADE + 5, ..Default::default() };
    scene
        .manager
        .spawn(async move { connect(2).await.place_cell(place_on_2).await })
        .await
        .unwrap()
        .unwrap();
    let fenced = scene.head(&cell).await;
    assert_eq!(fenced.token, MADE + 5);
    assert_ne!(fenced.copy, source_copy, "foreign PlaceCell must not keep the fenced host's copy");

    // `SOURCE` drains cleanly within 3 s without retrying `ESTALE` or touching `head`.
    scene
        .drained(SOURCE, Duration::from_secs(3))
        .await
        .unwrap_or_else(|left| panic!("fenced source wedged drain: {left}"));
    let after = scene.head(&cell).await;
    assert_eq!((after.epoch, after.copy, after.token), (fenced.epoch, fenced.copy, fenced.token));
}

/// A cell in memory placed on its host anew, at a higher token, goes on as it is: its `head.copy`
/// stays, and its host's drain uploads the commits it had.
#[madsim::test]
async fn a_same_host_placement_still_uploads_on_drain() {
    let scene = Scene::new(3).await;
    bucket_cell::buggify::disable();
    let (cell, _plan) = scene.closed(FsyncLevel::Ordered).await;
    let before_copy = scene.head(&cell).await.copy;
    let place_same = PlaceCellRequest { cell: cell.cell, token: MADE + 5, ..Default::default() };
    scene
        .manager
        .spawn(async move { connect(SOURCE).await.place_cell(place_same).await })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(scene.head(&cell).await.copy, before_copy);
    scene.retired(SOURCE).await;
    scene.found_by(2, &cell).await;
}

/// Board 20751: a cell whose disk fails as its host drains is uploaded soon after the disk is back,
/// however often its upload failed by then: no wait between two tries outlasts the drain's audit.
#[madsim::test]
async fn a_disk_back_within_a_drain_holds_it_up_no_longer() {
    let scene = Scene::new(3).await;
    bucket_cell::buggify::disable();
    let (cell, _plan) = scene.closed(FsyncLevel::Ordered).await;
    let id = cell.id();
    let path = scene
        .node(SOURCE)
        .spawn(async move {
            let daemon = serving().await;
            host_fs::may_block(|| daemon.cell_path(id)).unwrap()
        })
        .await
        .unwrap();
    // The disk fails for the first 2.6 s of the drain. Were a wait between two tries up to 1 s, the
    // try at 2.5 s would be the last before the 3 s are over; it is 200 ms at most.
    let node = scene.node(SOURCE).id();
    host_fs::faults::kill_disk(node, &path);
    let revive_path = path.clone();
    let restore = madsim::task::spawn(async move {
        madsim::time::sleep(Duration::from_millis(2_600)).await;
        host_fs::faults::revive_disk(node, &revive_path);
    });
    scene
        .drained(SOURCE, Duration::from_secs(3))
        .await
        .unwrap_or_else(|left| panic!("the drain outlasted the disk's failure: {left}"));
    scene.gone(SOURCE).await;
    restore.await.unwrap();
    scene.found_by(2, &cell).await;
}

/// Regression test for ci-d554adc1 (Cluster F): when a persistent cell's source directory is offered no
/// more (e.g. reclaimed back to `CopyState::Cell`) and another host then takes the
/// cell via `CreateCell`, `FinishCellHandover` on the source must refuse with `ESTALE` rather than
/// returning `Ok(())` while leaving the directory on disk.
#[madsim::test]
async fn finish_cell_handover_refuses_stale_when_source_copy_remains_unmarked() {
    use cladefs::cladefsd::control::proto::FinishCellHandoverRequest;
    let scene = Scene::new(3).await;
    bucket_cell::buggify::disable();
    let (cell, plan) = scene.closed(FsyncLevel::Ordered).await;
    let _offered = scene.offered(plan.clone(), SOURCE).await;
    // Reclaiming the cell on SOURCE returns the copy to `CopyState::Cell`.
    scene.has(SOURCE, &cell).await;
    // Ordered, what the bucket lacks as another host takes the cell is lost.
    scene.uploaded(SOURCE, &cell).await;
    // Host 2 takes the cell via `CreateCell(taking)`, advancing `<C>head` off SOURCE's copy.
    scene.found_by(2, &cell).await;

    let req = FinishCellHandoverRequest { plan: Some(plan) };
    let finish = async move { connect(SOURCE).await.finish_cell_handover(req).await };
    let err = scene
        .manager
        .spawn(finish)
        .await
        .unwrap()
        .expect_err("FinishCellHandover must refuse when source copy remains unmarked");
    assert_eq!(errno(&err), Some(cladefs::Errno::ESTALE), "{err}");
    let dir_present = scene
        .node(SOURCE)
        .spawn(async move {
            let daemon = serving().await;
            host_fs::may_block(|| daemon.cell_path(cell.id())).is_some()
        })
        .await
        .unwrap();
    assert!(dir_present, "source copy must remain intact after ESTALE refusal");
}
