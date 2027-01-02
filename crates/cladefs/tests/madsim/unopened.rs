// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: every commit a host holds that the bucket lacks is uploaded, whether or not a guest opens
//! its cell there (boards 20186, 19969): of a cell a hand-over moved in, and of one the daemon
//! found on its disks as it booted. A host's disk goes with its pod, so a drain that answers Ok
//! says that every commit is in the bucket: each scene here drops the disk then, and reads all that
//! was answered on another host.
//!
//! The bucket is out of reach as the last commits are made, so that no host can have uploaded them
//! before the move or the crash.

use super::cold_base::wan_world;
use super::post_copy::{arm, made_cell, quiesce_at, receive_cell_at, serving, start_at};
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
}

impl Written {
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
        if head.wal_peer.is_some_and(|peer| peer.epoch == head.epoch) {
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
    /// last commits, made with the bucket out of reach, which it is still. A Wal cell's backup peer
    /// has those.
    async fn writing(&self, level: FsyncLevel, count: usize) -> Vec<(Written, Guest)> {
        let mut writing = Vec::new();
        for _ in 0..count {
            let cell = made_cell(&self.manager, CellKind::Disk, level).await;
            let mut written = Written { cell, level, blocks: BTreeMap::new() };
            let bucket = self.bucket.clone();
            let first = async move {
                let guest = guest().await;
                guest.open_cell(written.id()).await.unwrap();
                write_with_a_peer(&guest, &mut written, &bucket).await;
                (written, guest)
            };
            writing.push(self.node(SOURCE).spawn(first).await.unwrap());
        }
        self.gate.set(OUT);
        let last = async move {
            for (written, guest) in &mut writing {
                write(guest, written, 4).await;
            }
            writing
        };
        self.node(SOURCE).spawn(last).await.unwrap()
    }

    /// A cell of `level` closed at the source with its last commits not uploaded, and the plan of its
    /// move, as its VM manager makes it; the bucket within reach again.
    async fn closed(&self, level: FsyncLevel) -> (Written, CellHandover) {
        let (written, guest) = self.writing(level, 1).await.remove(0);
        let plan = self.quiesced(&written, guest).await;
        self.gate.set(Odds::NONE);
        let stat = self.stat(SOURCE, &written).await.expect("the source's cell");
        assert!(stat.uploaded < stat.committed, "the source uploaded all of it: {stat:?}");
        (written, plan)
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

    /// `host`'s daemon alone is killed, its kernel and so what it wrote staying, and another starts:
    /// a Wal cell's log is never synced there, and a loss of power beside its backup peer's is two.
    async fn restarts_its_daemon(&self, host: u8) {
        let node = self.node(host).id();
        node_local::kill_now(node);
        host_fs::copy_disk(node, node);
        restart_host(node).await;
        self.serves(host).await;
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
    scene.moves(plan, SOURCE, 2).await;
    scene.retired(2).await;
    scene.found_by(3, &cell).await;
}
of_each_level!(a_drain_uploads_what_a_move_brought);

/// The same with no drain: the upload waits for nobody to ask for it.
async fn a_moved_cell_is_uploaded_unasked(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    let (cell, plan) = scene.closed(level).await;
    scene.moves(plan, SOURCE, 2).await;
    scene.uploaded(2, &cell).await;
    scene.gone(2).await;
    scene.found_by(3, &cell).await;
}
of_each_level!(a_moved_cell_is_uploaded_unasked);

/// Cells whose host lost its power with commits not uploaded, and that nothing opens once it is
/// back: uploaded by themselves, or by its next drain. One the bucket has whole is not taken again.
async fn a_drain_uploads_what_a_boot_found(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    let whole = made_cell(&scene.manager, CellKind::Disk, level).await;
    let mut whole = Written { cell: whole, level, blocks: BTreeMap::new() };
    let writing = async move {
        let guest = guest().await;
        guest.open_cell(whole.id()).await.unwrap();
        write(&guest, &mut whole, 3).await;
        guest.close();
        whole
    };
    let whole = scene.node(SOURCE).spawn(writing).await.unwrap();
    scene.uploaded(SOURCE, &whole).await;
    let (cells, guests): (Vec<_>, Vec<_>) = scene.writing(level, 3).await.into_iter().unzip();
    // Past the flush of the last commits, which a loss of power takes else.
    madsim::time::sleep(Duration::from_secs(2)).await;
    kill_down(scene.node(SOURCE).id()).await;
    drop(guests);
    scene.gate.set(Odds::NONE);
    let before = scene.head(&whole).await;
    node_local::start(scene.node(SOURCE).id());
    scene.serves(SOURCE).await;
    if madsim::rand::random() {
        for cell in &cells {
            scene.uploaded(SOURCE, cell).await;
        }
    }
    scene.drained(SOURCE, DRAIN).await.unwrap();
    assert_eq!(scene.head(&whole).await, before, "taken again with nothing to upload");
    scene.gone(SOURCE).await;
    for cell in cells.iter().chain([&whole]) {
        scene.found_by(3, cell).await;
    }
}
of_each_level!(a_drain_uploads_what_a_boot_found);

/// Cells of `level` that the source's guest wrote, and its power went with their last commits not
/// uploaded: down, with the bucket out of reach.
async fn lost_its_power(scene: &Scene, level: FsyncLevel) -> Written {
    let (cell, guest) = scene.writing(level, 1).await.remove(0);
    // Past the flush of the last commits, which a loss of power takes else.
    madsim::time::sleep(Duration::from_secs(2)).await;
    kill_down(scene.node(SOURCE).id()).await;
    drop(guest);
    cell
}

/// SIGTERM as the daemon boots, its disks not open yet, or its uploads not begun: it exits 0 only
/// with every commit that the boot finds uploaded.
async fn a_drain_waits_for_the_boot_under_way(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    let cell = lost_its_power(&scene, level).await;
    scene.gate.set(Odds::NONE);
    node_local::start(scene.node(SOURCE).id());
    a_while(Duration::from_millis(300)).await;
    scene.drained_whatever_its_boot(SOURCE, DRAIN).await.unwrap().unwrap();
    scene.gone(SOURCE).await;
    scene.found_by(3, &cell).await;
}
of_each_level!(a_drain_waits_for_the_boot_under_way);

/// The same with the bucket out of reach, so that the boot never comes to open the disks: the drain
/// says so, and the next daemon on them uploads what is there.
async fn a_drain_vouches_for_no_disk_its_boot_never_opened(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    let cell = lost_its_power(&scene, level).await;
    node_local::start(scene.node(SOURCE).id());
    a_while(Duration::from_millis(300)).await;
    let drained = scene.drained_whatever_its_boot(SOURCE, Duration::from_secs(20)).await;
    assert!(!matches!(drained, Ok(Ok(()))), "a drain that vouched for a disk not open");
    scene.gate.set(Odds::NONE);
    restart_host(scene.node(SOURCE).id()).await;
    scene.serves(SOURCE).await;
    scene.retired(SOURCE).await;
    scene.found_by(3, &cell).await;
}
of_each_level!(a_drain_vouches_for_no_disk_its_boot_never_opened);

/// SIGTERM as the daemon boots, its bucket out of reach and its disk hung: the drain ends within its
/// bound all the same, and says that it doesn't know what is there.
#[madsim::test]
async fn a_hung_disk_holds_no_drain_past_its_bound() {
    let scene = Scene::new(3).await;
    let _cell = lost_its_power(&scene, FsyncLevel::Ordered).await;
    let node = scene.node(SOURCE).id();
    node_local::start(node);
    a_while(Duration::from_millis(300)).await;
    host_fs::faults::stall_disk(node, &scene.roots[0]);
    // Less than the boot tries for, whose failure would end the daemon, and its drain with it.
    let most = Duration::from_secs(3);
    let drained = within(most * 2, scene.drained_whatever_its_boot(SOURCE, most)).await;
    host_fs::faults::unstall_disk(node, &scene.roots[0]);
    let drained = drained.unwrap_or_else(|bound| panic!("the drain hung with the disk: {bound}"));
    let left = drained.expect("the boot failed first").unwrap_err();
    assert_eq!(left.disks, 1, "{left}");
}

/// A cell that another host took while its own was down is that host's: what the first finds on its
/// disk of it isn't uploaded over it, nor holds up its drain.
#[madsim::test]
async fn a_boot_takes_no_cell_back() {
    let scene = Scene::new(3).await;
    let (mut cell, guest) = scene.writing(FsyncLevel::Ordered, 1).await.remove(0);
    madsim::time::sleep(Duration::from_secs(2)).await;
    kill_down(scene.node(SOURCE).id()).await;
    drop(guest);
    scene.gate.set(Odds::NONE);
    // All that is sure to have reached the bucket: its first block.
    cell.blocks = cell.blocks.into_iter().take(1).collect();
    scene.found_by(2, &cell).await;
    let taken = scene.head(&cell).await;
    node_local::start(scene.node(SOURCE).id());
    scene.serves(SOURCE).await;
    a_while(Duration::from_secs(5)).await;
    scene.drained(SOURCE, DRAIN).await.unwrap();
    let after = scene.head(&cell).await;
    assert_eq!((after.epoch, after.copy, after.token), (taken.epoch, taken.copy, taken.token));
    scene.has(2, &cell).await;
}

/// The backup peer of `cell`, and the two other hosts of the four that aren't its source.
async fn around(scene: &Scene, cell: &Written) -> (u8, [u8; 2]) {
    let named = scene.head(cell).await.wal_peer.expect("a backup peer");
    let is_backup = |&host: &u8| peer(host).to_string() == named.addr;
    let (backup, others): (Vec<u8>, Vec<u8>) = (2..=4).partition(is_backup);
    (backup[0], others.try_into().unwrap())
}

/// Board 19969: the target has every commit of a Wal cell that moved to it closed, so that it needs
/// nothing of the source's backup peer, lost before the target could upload them.
async fn a_moved_cell_outlives_its_backup_peer(guest_opens: bool) {
    let scene = Scene::new(4).await;
    let (mut cell, plan) = scene.closed(FsyncLevel::Wal).await;
    let (backup, [target, reader]) = around(&scene, &cell).await;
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
    let (backup, [target, reader]) = around(&scene, &cell).await;
    scene.moves(plan, SOURCE, target).await;
    scene.retired(backup).await;
    scene.retired(target).await;
    scene.found_by(reader, &cell).await;
}

/// A backup peer that drains takes the cell of a writer that closed it, to upload what it has, and
/// goes with its disk amid that, or once it is done: the cell is the writer's host's still, whose
/// drain uploads it. A daemon that restarted there doesn't know that its log is whole (board 20242),
/// and says that it left the cell, until its operator says that the peer is lost.
async fn a_backup_peer_that_uploads_takes_no_cell_away(restarted: bool) {
    let scene = Scene::new(4).await;
    let (cell, plan) = scene.closed(FsyncLevel::Wal).await;
    let (backup, [_, reader]) = around(&scene, &cell).await;
    let epoch = plan.cells[0].writer_epoch;
    let draining = scene.node(backup).spawn(async { serving().await.drain(DRAIN).await });
    let bound = Bound::new(UPLOADED_WITHIN);
    while scene.head(&cell).await.epoch == epoch {
        assert!(!bound.passed(), "the backup peer took no cell: {bound}");
        madsim::time::sleep(Duration::from_millis(1)).await;
    }
    a_while(Duration::from_millis(20)).await;
    scene.gone(backup).await;
    drop(draining);
    if restarted {
        scene.restarts_its_daemon(SOURCE).await;
        if let Some(lost) = scene.head(&cell).await.wal_peer {
            let left = scene.drained(SOURCE, Duration::from_secs(20)).await.unwrap_err();
            assert_eq!(left.unuploaded, 1, "{left}");
            bucket_cell::wal_loss::declare(&*scene.bucket, lost.incarnation, "").await.unwrap();
            scene.restarts_its_daemon(SOURCE).await;
        }
    }
    scene.retired(SOURCE).await;
    scene.found_by(reader, &cell).await;
}

#[madsim::test]
async fn a_backup_peer_that_uploads_leaves_the_cell_to_its_host() {
    a_backup_peer_that_uploads_takes_no_cell_away(false).await;
}

#[madsim::test]
async fn a_backup_peer_that_uploads_leaves_the_cell_to_a_restarted_host() {
    a_backup_peer_that_uploads_takes_no_cell_away(true).await;
}

/// Regression test for review rev_Hd1h0vIN4DzcIBd- (#1/#4): if a backup peer's orphan self-drain
/// retries after a transient upload failure (bumping `<C>head.epoch` to `E + 2` or higher while
/// keeping `head.copy` on `SOURCE` and `head.wal_peer.epoch == E`), and the backup peer then dies
/// permanently before uploading, `SOURCE` must still recognize its own closed log as whole and
/// upload every commit without requiring `declare-wal-lost`.
#[madsim::test]
async fn a_backup_peer_that_retries_orphan_drain_leaves_the_cell_to_its_host() {
    struct ClearFailpoint(&'static str);
    impl Drop for ClearFailpoint {
        fn drop(&mut self) {
            fail::remove(self.0);
        }
    }

    let scene = Scene::new(4).await;
    bucket_cell::buggify::disable();
    let (cell, plan) = scene.closed(FsyncLevel::Wal).await;
    let (backup, [_, reader]) = around(&scene, &cell).await;
    let epoch = plan.cells[0].writer_epoch;

    // Force orphan self-drain uploads to fail so `backup` takes the head at least twice
    // (`E -> E + 1 -> E + 2`) before dying.
    let _clear = ClearFailpoint("upload::gather");
    fail::cfg("upload::gather", "return").unwrap();
    let draining = scene.node(backup).spawn(async { serving().await.drain(DRAIN).await });
    let bound = Bound::new(UPLOADED_WITHIN);
    while scene.head(&cell).await.epoch < epoch + 2 {
        assert!(!bound.passed(), "backup peer did not retry orphan drain to epoch >= E+2: {bound}");
        madsim::time::sleep(Duration::from_millis(10)).await;
    }
    let mid = scene.head(&cell).await;
    assert_eq!(
        mid.wal_peer.as_ref().map(|p| p.epoch),
        Some(epoch),
        "repeated orphan self-drain must preserve wal_peer.epoch"
    );
    drop(_clear);

    // Permanently lose the backup peer after >= 2 unseen orphan takes: `SOURCE` still holds the
    // whole closed log and must drain cleanly without operator loss declaration.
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
    let (backup, [target, reader]) = around(&scene, &cell).await;
    scene.moves(plan, SOURCE, target).await;
    futures::join!(scene.retired(backup), scene.retired(target));
    scene.found_by(reader, &cell).await;
}

/// A cell that moved to its own backup peer, whose daemon restarts amid its upload, which took the
/// cell: nobody has that peer's part of the log any more, nor does the next daemon know that it needs
/// none, until the hand-over is asked for again and the source's word comes with it.
#[madsim::test]
async fn a_move_asked_again_says_that_the_log_is_whole() {
    // A request at a time, so that the upload is caught between its take and its end.
    let (bucket, gate, _) = world_spaced(Duration::from_millis(10));
    let scene = Scene::of(4, Kept::peer_wal(4), (bucket, gate)).await;
    let (cell, plan) = scene.closed(FsyncLevel::Wal).await;
    let (target, [reader, _]) = around(&scene, &cell).await;
    let offered = scene.offered(plan, SOURCE).await;
    // The move writes the head once, and the upload's take once more.
    let taken = offered.offers[0].swaps + 2;
    scene.received(offered.clone(), target).await;
    let bound = Bound::new(UPLOADED_WITHIN);
    while scene.head(&cell).await.swaps < taken {
        assert!(!bound.passed(), "the target took no cell: {bound}");
        madsim::time::sleep(Duration::from_millis(1)).await;
    }
    scene.gate.set(OUT);
    restart_host(scene.node(target).id()).await;
    scene.gate.set(Odds::NONE);
    scene.serves(target).await;
    scene.received(offered, target).await;
    scene.retired(target).await;
    scene.found_by(reader, &cell).await;
}

/// A guest that opens a cell just moved, whatever its upload is at, neither waits for that nor is
/// refused.
async fn a_guest_opens_a_moved_cell_through_its_upload(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    let (cell, plan) = scene.closed(level).await;
    scene.moves(plan, SOURCE, 2).await;
    a_while(Duration::from_secs(3)).await;
    let cell = scene.written_on_by(2, cell).await;
    scene.retired(2).await;
    scene.found_by(3, &cell).await;
}
of_each_level!(a_guest_opens_a_moved_cell_through_its_upload);

/// A cell moved on by the host it moved to, whatever its upload there is at, arrives whole.
async fn a_moved_cell_moves_on_through_its_upload(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    let (cell, first) = scene.closed(level).await;
    scene.moves(first, SOURCE, 2).await;
    a_while(Duration::from_secs(3)).await;
    // Never opened at host 2, for all its VM manager knows.
    scene.moves(plan(&cell, MADE + 2, 0, 0), 2, 3).await;
    // Neither has any of the cell that is its own to upload.
    scene.retired(2).await;
    scene.retired(SOURCE).await;
    scene.has(3, &cell).await;
}
of_each_level!(a_moved_cell_moves_on_through_its_upload);

/// The bucket goes out of reach about as the upload of a moved cell starts. The daemon left running
/// uploads the cell once the bucket is back.
async fn an_outage_leaves_no_moved_cell_behind(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    let (cell, plan) = scene.closed(level).await;
    scene.moves(plan, SOURCE, 2).await;
    a_while(Duration::from_secs(2)).await;
    scene.gate.set(OUT);
    madsim::time::sleep(Duration::from_secs(90)).await;
    scene.gate.set(Odds::NONE);
    scene.uploaded(2, &cell).await;
    scene.gone(2).await;
    scene.found_by(3, &cell).await;
}
of_each_level!(an_outage_leaves_no_moved_cell_behind);

/// The same, and the daemon drains meanwhile: it exits 0 with the cell uploaded, or says that it
/// isn't, and the next daemon on that disk uploads it.
async fn a_drain_in_an_outage_says_what_it_left(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    let (cell, plan) = scene.closed(level).await;
    scene.moves(plan, SOURCE, 2).await;
    a_while(Duration::from_secs(2)).await;
    scene.gate.set(OUT);
    if let Err(left) = scene.drained(2, Duration::from_secs(20)).await {
        if left.unuploaded == 0 {
            // The cell finished uploading before the outage, and only a backup replica whose `Drop`
            // was lost stayed because the outage kept the orphan drainer from checking the head:
            // dropping host 2's disk below proves the bucket already has every commit.
            assert_eq!(left.peer_wal_replicas, 1, "{left}");
        } else {
            assert_eq!(left.unuploaded, 1, "{left}");
            restart_host(scene.node(2).id()).await;
            scene.gate.set(Odds::NONE);
            scene.serves(2).await;
            // Board 20242: a target that was the cell's backup peer too forgot both with its restart, that
            // its log is whole and what it kept as the peer. The way out until then: its operator's word
            // that the peer is lost, and nothing of the cell is, as the log goes on from there.
            if let Some(backup) = scene.head(&cell).await.wal_peer
                && backup.addr == peer(2).to_string()
            {
                bucket_cell::wal_loss::declare(&*scene.bucket, backup.incarnation, "")
                    .await
                    .unwrap();
            }
            scene.uploaded(2, &cell).await;
        }
    }
    scene.gate.set(Odds::NONE);
    scene.gone(2).await;
    scene.found_by(3, &cell).await;
}
of_each_level!(a_drain_in_an_outage_says_what_it_left);

/// A cell closed for a move that is given up, or never begun, is the source's to upload.
async fn a_drain_uploads_a_cell_that_never_moved(level: FsyncLevel) {
    let scene = Scene::new(3).await;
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
    scene.found_by(3, &cell).await;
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
    scene.moves(second, SOURCE, 2).await;
    scene.retired(2).await;
    scene.found_by(3, &cell).await;
}
of_each_level!(a_cell_given_up_moves_by_another_plan);

/// A move that landed, its target stopped before it noted that: its drain asks the cell's head, as
/// the drain of the next daemon there does.
async fn a_drain_uploads_what_moved_unheard(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    let (cell, plan) = scene.closed(level).await;
    let offered = scene.offered(plan, SOURCE).await;
    arm(&scene.node(2), Some(TargetFault::AfterAccept)).await;
    let moved = async move { receive_cell_at(2, offered).await };
    scene.manager.spawn(moved).await.unwrap().unwrap_err();
    // Board 20242: a daemon that restarted needs the backup peer of a Wal cell, which it may be.
    if level == FsyncLevel::Ordered && madsim::rand::random() {
        restart_host(scene.node(2).id()).await;
        scene.serves(2).await;
    }
    scene.retired(2).await;
    scene.found_by(3, &cell).await;
}
of_each_level!(a_drain_uploads_what_moved_unheard);

/// A daemon that booted without one of its disks can't say what is there, whether or not that is the
/// one with commits of its cell's: its drain says so, and the next daemon with the disk uploads them.
#[madsim::test]
async fn a_drain_vouches_for_no_disk_it_never_saw() {
    let kept = Kept { extra_rw_disks: 1, ..Kept::peer_wal(3) };
    let scene = Scene::of(3, kept, world()).await;
    let (cell, guest) = scene.writing(FsyncLevel::Ordered, 1).await.remove(0);
    // Past the flush of the last commits, which a loss of power takes else.
    madsim::time::sleep(Duration::from_secs(2)).await;
    let node = scene.node(SOURCE).id();
    kill_down(node).await;
    drop(guest);
    scene.gate.set(Odds::NONE);
    let disk = if madsim::rand::random() { "disk0" } else { "disk1" };
    let disk = scene.roots[0].join(disk);
    host_fs::faults::kill_disk(node, &disk);
    node_local::start(node);
    scene.serves(SOURCE).await;
    let left = scene.drained(SOURCE, Duration::from_secs(20)).await.unwrap_err();
    assert_eq!(left.disks, 1, "{left}");
    host_fs::faults::revive_disk(node, &disk);
    restart_host(node).await;
    scene.serves(SOURCE).await;
    scene.retired(SOURCE).await;
    scene.found_by(3, &cell).await;
}

/// A disk read-only as its daemon boots, as ext4 leaves one it found an error on, keeps none of what
/// is on the other from being served: it is offline, nothing new goes there, and a cell there is
/// neither served nor taken for gone. Repaired, and the daemon started again, it has all it had.
#[madsim::test]
async fn a_read_only_disk_keeps_no_other_from_serving() {
    let kept = Kept { extra_rw_disks: 1, ..Kept::peer_wal(3) };
    let scene = Scene::of(3, kept, world()).await;
    let broken = madsim::rand::random::<usize>() % 2;
    // Two cells on each disk, the other taking no new ones meanwhile: last those on the one that
    // breaks, which alone has their last commits.
    let (mut cells, mut guests) = (Vec::new(), Vec::new());
    for disk in [1 - broken, broken] {
        scene.gate.set(Odds::NONE);
        scene.makes_on(disk).await;
        let (on_it, its): (Vec<_>, Vec<_>) =
            scene.writing(FsyncLevel::Ordered, 2).await.into_iter().unzip();
        cells.push(on_it);
        guests.push(its);
    }
    let there = cells.pop().unwrap();
    let elsewhere = cells.pop().unwrap();
    // Past the flush of the last commits, which a loss of power takes else.
    madsim::time::sleep(Duration::from_secs(2)).await;
    let disk = scene.roots[0].join(format!("disk{broken}"));
    let on_it = |id: CellId| {
        let (node, disk) = (scene.node(SOURCE), disk.clone());
        async move {
            let at = async move {
                let daemon = serving().await;
                host_fs::may_block(|| daemon.cell_path(id)).is_some_and(|at| at.starts_with(disk))
            };
            node.spawn(at).await.unwrap()
        }
    };
    for (cells, there) in [(&there, true), (&elsewhere, false)] {
        for cell in cells {
            assert_eq!(on_it(cell.id()).await, there, "where a cell was made");
        }
    }
    let node = scene.node(SOURCE).id();
    kill_down(node).await;
    drop(guests);
    scene.gate.set(Odds::NONE);
    host_fs::faults::make_read_only(node, &disk);
    node_local::start(node);
    scene.serves(SOURCE).await;

    let listing = async move { connect(SOURCE).await.list_disks(ListDisksRequest {}).await };
    let disks = scene.manager.spawn(listing).await.unwrap().unwrap().into_inner().disks;
    let offline: Vec<_> = (disks.iter())
        .filter(|disk| disk.state == DiskHealthMode::DiskHealthOffline as i32)
        .collect();
    assert!(offline.len() == 1 && disks.len() == 2, "{disks:?}");
    for cell in &elsewhere {
        scene.has(SOURCE, cell).await;
    }
    for cell in &there {
        let id = cell.id();
        let opening = async move { guest().await.open_cell(id).await.map(drop) };
        let refused = scene.node(SOURCE).spawn(opening).await.unwrap();
        assert_eq!(refused, Err(cladefs::Errno::EIO), "{id}");
    }
    for _ in 0..6 {
        let made = made_cell(&scene.manager, CellKind::Disk, FsyncLevel::Ordered).await;
        assert!(!on_it(CellId { tenant: 0, id: made }).await, "a new cell on the disk offline");
    }
    let left = scene.drained(SOURCE, Duration::from_secs(60)).await.unwrap_err();
    assert_eq!(left.disks, 1, "{left}");

    host_fs::faults::revive_disk(node, &disk);
    restart_host(node).await;
    scene.serves(SOURCE).await;
    for cell in there.iter().chain(&elsewhere) {
        scene.has(SOURCE, cell).await;
    }
}

/// A cell leaves a host whose disk with it is read-only, and comes back to the host's other disk. The
/// first repaired, the host has two directories of the cell, neither marked by a hand-over: it opens
/// the one that came back, though it lists the other first.
#[madsim::test]
async fn a_disk_come_back_hides_no_cell_that_came_back_first() {
    let kept = Kept { extra_rw_disks: 1, ..Kept::peer_wal(2) };
    let scene = Scene::of(2, kept, world()).await;
    scene.makes_on(0).await;
    let (cell, guest) = scene.writing(FsyncLevel::Ordered, 1).await.remove(0);
    scene.gate.set(Odds::NONE);
    scene.uploaded(SOURCE, &cell).await;
    guest.close();
    let node = scene.node(SOURCE).id();
    let disk = scene.roots[0].join("disk0");
    kill_down(node).await;
    host_fs::faults::make_read_only(node, &disk);
    node_local::start(node);
    scene.serves(SOURCE).await;

    scene.found_by(2, &cell).await;
    let cell = scene.written_on_by(2, cell).await;
    let opening = cell.clone();
    let guest = scene.node(2).spawn(async move { opened(&opening).await }).await.unwrap();
    let plan = scene.quiesced_at(2, MADE + 90, &cell, guest).await;
    scene.moves(plan, 2, SOURCE).await;
    scene.has(SOURCE, &cell).await;

    host_fs::faults::revive_disk(node, &disk);
    restart_host(node).await;
    scene.serves(SOURCE).await;
    scene.has(SOURCE, &cell).await;

    // Offered to a host that never takes it, and its own cut short: the one marked is the cell still.
    let opening = cell.clone();
    let guest = scene.node(SOURCE).spawn(async move { opened(&opening).await }).await.unwrap();
    let plan = scene.quiesced_at(SOURCE, MADE + 92, &cell, guest).await;
    drop(scene.offered(plan, SOURCE).await);
    restart_host(node).await;
    scene.serves(SOURCE).await;
    scene.has(SOURCE, &cell).await;
    scene.drained(SOURCE, DRAIN).await.unwrap_or_else(|left| panic!("{left}"));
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
        let cell = Written { cell: made.cell, level, blocks: BTreeMap::new() };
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

/// A guest opens a cell just moved as its upload is due, and closes it for a move on, its last
/// commits not uploaded: the upload leaves it to the hand-over, whose plan goes by the epoch that
/// guest wrote in.
async fn a_guest_closes_a_moved_cell_as_its_upload_is_due(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    let (mut cell, first) = scene.closed(level).await;
    scene.moves(first, SOURCE, 2).await;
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
    let (cell, guest) = scene.node(2).spawn(writing).await.unwrap();
    let second = scene.quiesced_at(2, MADE + 2, &cell, guest).await;
    scene.gate.set(Odds::NONE);
    madsim::time::sleep(Duration::from_secs(20)).await;
    scene.moves(second, 2, 3).await;
    scene.has(3, &cell).await;
}
of_each_level!(a_guest_closes_a_moved_cell_as_its_upload_is_due);

/// The disks under many cells found at boot are full, more of them than are uploaded at once: none
/// opens for its upload, and they keep no other cell from being uploaded.
#[madsim::test]
async fn full_disks_hold_up_no_other_cell() {
    let scene = Scene::new(2).await;
    let (cells, guests): (Vec<_>, Vec<_>) =
        scene.writing(FsyncLevel::Ordered, 40).await.into_iter().unzip();
    let ids: Vec<_> = cells.iter().map(Written::id).collect();
    let at = async move {
        let daemon = serving().await;
        ids.into_iter().map(|id| host_fs::may_block(|| daemon.cell_path(id)).unwrap()).collect()
    };
    let mut full: Vec<PathBuf> = scene.node(SOURCE).spawn(at).await.unwrap();
    // Past the flush of the last commits, which a loss of power takes else.
    madsim::time::sleep(Duration::from_secs(2)).await;
    let node = scene.node(SOURCE).id();
    kill_down(node).await;
    drop(guests);
    scene.gate.set(Odds::NONE);
    let spared = madsim::rand::random::<usize>() % cells.len();
    full.swap_remove(spared);
    for path in &full {
        host_fs::faults::fill_disk(node, path);
    }
    node_local::start(node);
    scene.serves(SOURCE).await;
    madsim::time::sleep(UPLOADED_WITHIN).await;
    scene.gone(SOURCE).await;
    scene.found_by(2, &cells[spared]).await;
}

/// A disk that could not be listed as the daemon booted, with no peers to serve, nor anybody to ask
/// for its cells: listed once it can be, its cells are uploaded, by themselves or by a drain.
#[madsim::test]
async fn a_disk_listed_late_is_uploaded() {
    let scene = Scene::of(2, Kept::NONE, world()).await;
    let (cell, guest) = scene.writing(FsyncLevel::Ordered, 1).await.remove(0);
    let id = cell.id();
    let at = async move {
        let daemon = serving().await;
        host_fs::may_block(|| daemon.cell_path(id)).unwrap()
    };
    let path = scene.node(SOURCE).spawn(at).await.unwrap();
    // Past the flush of the last commits, which a loss of power takes else.
    madsim::time::sleep(Duration::from_secs(2)).await;
    let node = scene.node(SOURCE).id();
    kill_down(node).await;
    drop(guest);
    scene.gate.set(Odds::NONE);
    let tenant = path.parent().unwrap();
    host_fs::faults::kill_disk(node, tenant);
    node_local::start(node);
    scene.serves(SOURCE).await;
    host_fs::faults::revive_disk(node, tenant);
    if madsim::rand::random() {
        // Longer than a quarter of the time a migration may idle, which is how often it is tried.
        madsim::time::sleep(Duration::from_secs(120)).await;
        scene.gone(SOURCE).await;
    } else {
        // About as the daemon lists it itself.
        madsim::time::sleep(Duration::from_secs(74)).await;
        a_while(Duration::from_secs(2)).await;
        scene.retired(SOURCE).await;
    }
    scene.found_by(2, &cell).await;
}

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
    let mut cell = Written { cell, level: FsyncLevel::Ordered, blocks: BTreeMap::new() };
    let slow = link.clone();
    let writing = async move {
        let guest = guest().await;
        guest.open_cell(cell.id()).await.unwrap();
        write(&guest, &mut cell, 1).await;
        guest.commit(Commit::Uploaded).await.unwrap();
        // A head goes in a moment, the cell's blocks in minutes.
        slow.set_wan(Duration::ZERO, 2 << 10);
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
                scene.manager.spawn(placing).await.unwrap().map(drop)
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
    link.set_wan(Duration::ZERO, 0);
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
/// this host holds the previous placement's closed directory with unuploaded commits. `place_token`
/// clears the old directory from `head.copy`, and unattended upload strikes any permanently fenced
/// directory instead of looping on `ESTALE` until the drain bound expires.
#[madsim::test]
async fn a_foreign_placement_holds_up_no_drain() {
    let scene = Scene::new(3).await;
    bucket_cell::buggify::disable();
    let id = made_cell(&scene.manager, CellKind::Disk, FsyncLevel::Ordered).await;
    let mut cell = Written { cell: id, level: FsyncLevel::Ordered, blocks: BTreeMap::new() };
    // Give host 2 its own local directory for `cell`, then return the cell to `SOURCE` at a higher
    // token and commit locally with the bucket out of reach before crashing `SOURCE`.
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
    let (cell, guest, source_copy) = scene
        .node(SOURCE)
        .spawn(async move {
            let guest = guest().await;
            guest.open_cell(cell.id()).await.unwrap();
            write(&guest, &mut cell, 1).await;
            guest.commit(Commit::Uploaded).await.unwrap();
            let source_copy = head::get(&*bucket, cell.id()).await.unwrap().unwrap().copy;
            gate.set(OUT);
            write(&guest, &mut cell, 2).await;
            (cell, guest, source_copy)
        })
        .await
        .unwrap();
    assert!(source_copy.is_some());
    kill_down(scene.node(SOURCE).id()).await;
    drop(guest);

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

    // `SOURCE` restarts and drains cleanly within 3 s without retrying `ESTALE` or touching `head`.
    node_local::start(scene.node(SOURCE).id());
    scene.serves(SOURCE).await;
    scene
        .drained(SOURCE, Duration::from_secs(3))
        .await
        .unwrap_or_else(|left| panic!("fenced source wedged drain: {left}"));
    let after = scene.head(&cell).await;
    assert_eq!((after.epoch, after.copy, after.token), (fenced.epoch, fenced.copy, fenced.token));
}

/// Placing the same restarted host's directory at a higher token keeps its `head.copy` so its
/// drain still uploads the unuploaded commits that directory holds.
#[madsim::test]
async fn a_same_host_placement_still_uploads_on_drain() {
    let scene = Scene::new(3).await;
    bucket_cell::buggify::disable();
    let cell = lost_its_power(&scene, FsyncLevel::Ordered).await;
    scene.gate.set(Odds::NONE);
    let before_copy = scene.head(&cell).await.copy;
    node_local::start(scene.node(SOURCE).id());
    scene.serves(SOURCE).await;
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

/// Board 20751: repeated transient errors during SIGTERM drain must not back off into a
/// multi-second sleep that overshoots the 3 s drain audit window once errors clear.
#[madsim::test]
async fn transient_unattended_glitches_finish_within_drain_audit() {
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
    // Inject transient EIOs on the unattended directory for the first 2.6 s of drain (six retries
    // under 100 ms..1 s), then revive it. With a 1 s draining backoff cap, the retry at t=2.5 s
    // fails and sleeps until t=3.5 s (past the 3 s audit bound); with a 200 ms cap, unattended
    // retries promptly once errors clear and finishes within 3 s.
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
        .unwrap_or_else(|left| panic!("transient glitches wedged drain past 3 s: {left}"));
    scene.gone(SOURCE).await;
    restore.await.unwrap();
    scene.found_by(2, &cell).await;
}

/// Board 20782: a local copy whose unuploaded WAL diverged from a trusted bucket head that still
/// names this directory (`head.copy == Some(copies::at(path))` and `!head.mid_take()`) must be
/// struck instead of retrying `ESTALE` forever during SIGTERM drain.
#[madsim::test]
async fn a_diverged_wal_under_named_head_drains_cleanly() {
    let scene = Scene::new(3).await;
    bucket_cell::buggify::disable();
    let source_id = scene.node(SOURCE).id();
    let saved_clean =
        madsim::runtime::Handle::current().create_node().name("saved-clean").build().id();
    let saved_diverged =
        madsim::runtime::Handle::current().create_node().name("saved-diverged").build().id();

    let cell = made_cell(&scene.manager, CellKind::Disk, FsyncLevel::Ordered).await;
    let mut base = Written { cell, level: FsyncLevel::Ordered, blocks: BTreeMap::new() };
    let (base, source_path) = scene
        .node(SOURCE)
        .spawn(async move {
            let daemon = serving().await;
            let guest = guest().await;
            guest.open_cell(base.id()).await.unwrap();
            write(&guest, &mut base, 1).await;
            guest.commit(Commit::Uploaded).await.unwrap();
            guest.close();
            let path = host_fs::may_block(|| daemon.cell_path(base.id())).unwrap();
            (base, path)
        })
        .await
        .unwrap();
    let source_copy = cladefs_core::copies::at(&source_path);
    let initial = scene.head(&base).await;
    assert_eq!(initial.copy, Some(source_copy));
    assert!(!initial.mid_take());

    // Snapshot SOURCE's synced disk at the uploaded prefix before diverging.
    kill_down(source_id).await;
    host_fs::copy_disk(source_id, saved_clean);

    // Branch A (local WAL only, never uploaded): open with bucket reachable, then cut the bucket
    // before writing payload seed 1 and flushing to SOURCE's disk.
    scene.gate.set(Odds::NONE);
    node_local::start(source_id);
    scene.serves(SOURCE).await;
    let cell_a_id = base.id();
    let gate_a = scene.gate.clone();
    let guest_a = scene
        .node(SOURCE)
        .spawn(async move {
            let guest = guest().await;
            guest.open_cell(cell_a_id).await.unwrap();
            gate_a.set(OUT);
            let seq = guest.next_sequence().await.unwrap();
            let block = block_of(1, seq);
            guest.write(ExtentId { cell: cell_a_id.id, sequence: seq }, 0, &block).await.unwrap();
            guest.commit(Commit::Ordered).await.unwrap();
            guest
        })
        .await
        .unwrap();
    madsim::time::sleep(Duration::from_secs(2)).await;
    kill_down(source_id).await;
    drop(guest_a);
    host_fs::copy_disk(source_id, saved_diverged);

    // Branch B (uploaded under the SAME directory copy): restore clean disk, write distinct
    // payload seed 9 at the same sequence, and upload it so the trusted head still names
    // `source_copy` with `!mid_take()` while advancing past Branch A's local WAL.
    host_fs::copy_disk(saved_clean, source_id);
    scene.gate.set(Odds::NONE);
    node_local::start(source_id);
    scene.serves(SOURCE).await;
    let mut cell_b = base.clone();
    let cell_b = scene
        .node(SOURCE)
        .spawn(async move {
            let guest = opened(&cell_b).await;
            let seq = guest.next_sequence().await.unwrap();
            let block = block_of(9, seq);
            guest.write(ExtentId { cell: cell_b.cell, sequence: seq }, 0, &block).await.unwrap();
            guest.commit(Commit::Uploaded).await.unwrap();
            cell_b.blocks.insert(seq, block);
            guest.close();
            cell_b
        })
        .await
        .unwrap();
    let before_drain = scene.head(&cell_b).await;
    assert_eq!(before_drain.copy, Some(source_copy));
    assert!(!before_drain.mid_take());

    // Reboot SOURCE with the diverged local WAL disk while the trusted bucket head still names
    // `source_copy`. Drain must hit `lacks_uploads` -> `ESTALE`, hand off to `open_to_upload`,
    // strike the diverged copy, and exit cleanly within 3 s without touching `head`.
    kill_down(source_id).await;
    host_fs::copy_disk(saved_diverged, source_id);
    node_local::start(source_id);
    scene.serves(SOURCE).await;
    let at_drain = scene.head(&cell_b).await;
    assert_eq!(at_drain.copy, Some(source_copy));
    assert!(!at_drain.mid_take());

    scene
        .drained(SOURCE, Duration::from_secs(3))
        .await
        .unwrap_or_else(|left| panic!("diverged WAL wedged drain past 3 s: {left}"));
    let after = scene.head(&cell_b).await;
    assert_eq!(
        (after.epoch, after.copy, after.token),
        (before_drain.epoch, before_drain.copy, before_drain.token)
    );
    scene.gone(SOURCE).await;
    // Host 2 reads Branch B's distinct payload intact (Branch A's diverged WAL was never uploaded).
    scene.found_by(2, &cell_b).await;
}

/// Regression test for ci-d554adc1 (Cluster A): if a `Fsync::Wal` cell's close is cut short before
/// `detach_wal_unless_cut` clears `<C>head.wal_peer`, even when every commit is already in the
/// bucket (`last_commit <= head_acknowledged`), `Shared::account` must keep it on `unuploaded` and
/// `unattended::upload` must reopen and detach `wal_peer` so both the owner and backup peer drain
/// cleanly.
#[madsim::test]
async fn cut_short_wal_close_with_uploaded_commits_still_detaches_on_drain() {
    let scene = Scene::new(3).await;
    bucket_cell::buggify::disable();
    let cell = made_cell(&scene.manager, CellKind::Disk, FsyncLevel::Wal).await;
    let mut written = Written { cell, level: FsyncLevel::Wal, blocks: BTreeMap::new() };
    let bucket = scene.bucket.clone();
    let written = scene
        .node(SOURCE)
        .spawn(async move {
            let guest = guest().await;
            guest.open_cell(written.id()).await.unwrap();
            write_with_a_peer(&guest, &mut written, &bucket).await;
            // Ensure every commit is already cold-acknowledged in the bucket before cutting close.
            guest.commit(Commit::Uploaded).await.unwrap();
            let held = serving().await.simulated_open_cell(written.id()).await.unwrap();
            let cut = held.cut_short().expect("wal cell has an uploader");
            drop(held);
            cut();
            guest.close();
            written
        })
        .await
        .unwrap();
    // Wait for the cut-short close uploader to exit; `<C>head.wal_peer` is still set.
    let bound = Bound::new(UPLOADED_WITHIN);
    loop {
        let uploaders = scene
            .node(SOURCE)
            .spawn(async { *cladefs_core::bucket::uploaders_on(serving().await.host()).borrow() })
            .await
            .unwrap();
        if uploaders == 0 {
            break;
        }
        assert!(!bound.passed(), "cut-short uploader never stopped: {bound}");
        madsim::time::sleep(Duration::from_millis(10)).await;
    }
    let backup =
        scene.head(&written).await.wal_peer.expect("cut-short close left wal_peer attached");
    let backup_host = (2..=3)
        .find(|&h| peer(h).to_string() == backup.addr)
        .expect("backup peer matches a cluster host");
    let reader = if backup_host == 2 { 3 } else { 2 };

    scene.retired(SOURCE).await;
    assert_eq!(scene.head(&written).await.wal_peer, None);
    scene.retired(backup_host).await;
    scene.found_by(reader, &written).await;
}

/// Regression test for the Falsim `concurrent_control` Peer WAL drain wedge: if a `Fsync::Wal`
/// cell has un-uploaded Peer WAL commits, its backup peer restarts (new incarnation, wiping its
/// `<disk>/peer-wal/` scratch), and the writer host also restarts with un-uploaded local commits
/// (losing `WholeLogs` in memory), `unattended::upload` receives `WalRestarted` (`WrongIncarnation`)
/// on preflight. A subsequent `SIGTERM` drain must finish promptly without spinning in
/// `unattended::finish` until the shutdown deadline, while still reporting the un-uploaded cell in
/// `Left`.
#[madsim::test]
async fn unattended_drain_does_not_wedge_when_backup_peer_restarted() {
    let scene = Scene::new(3).await;
    bucket_cell::buggify::disable();
    let (written, guest) = scene.writing(FsyncLevel::Wal, 1).await.remove(0);
    let stat = scene.stat(SOURCE, &written).await.expect("the source's cell");
    assert!(stat.uploaded < stat.committed, "expected un-uploaded Peer WAL commits: {stat:?}");

    // Kill SOURCE while the bucket is still gated so its live uploader cannot upload the tail or
    // clear `wal_peer`, then restore the bucket, read which backup peer holds the tail, restart
    // `backup_host` (minting a fresh incarnation and wiping its `peer-wal/` scratch), and restart
    // SOURCE on its preserved disk (losing in-memory `WholeLogs`).
    let source_node = scene.node(SOURCE).id();
    node_local::kill_now(source_node);
    std::mem::forget(guest);
    host_fs::copy_disk(source_node, source_node);
    scene.gate.set(Odds::NONE);
    let backup = scene.head(&written).await.wal_peer.expect("wal commit attached a backup peer");
    let backup_host = (2..=3)
        .find(|&h| peer(h).to_string() == backup.addr)
        .expect("backup peer matches a cluster host");
    scene.restarts_its_daemon(backup_host).await;
    restart_host(source_node).await;
    scene.serves(SOURCE).await;
    assert_eq!(
        scene.head(&written).await.wal_peer.as_ref().map(|p| p.incarnation),
        Some(backup.incarnation),
        "head still names the restarted backup peer's old incarnation"
    );

    let started = madsim::time::Instant::now();
    let drain_budget = Duration::from_secs(10);
    let left = scene
        .drained(SOURCE, drain_budget)
        .await
        .expect_err("WalRestarted cell remains unuploaded on SOURCE");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "drain wedged on restarted backup peer (took {elapsed:?}, budget {drain_budget:?}): {left}"
    );
    assert!(left.unuploaded > 0, "WalRestarted cell must still be reported as unuploaded: {left}");
}

/// Regression test for review rev_Hd1h0vIN4DzcIBd- (#2/#5): a transient backup-peer disk read
/// error (`PeerWalError::Io` -> `WalUnreadable`) during the final drain pass (`Ending::NoneComes`)
/// must be retried rather than giving up permanently like `WalRestarted` (`WrongIncarnation`).
#[madsim::test]
async fn unattended_drain_retries_transient_peer_wal_read_error() {
    struct ClearFailpoint(&'static str);
    impl Drop for ClearFailpoint {
        fn drop(&mut self) {
            fail::remove(self.0);
        }
    }

    let scene = Scene::new(3).await;
    bucket_cell::buggify::disable();
    let (written, guest) = scene.writing(FsyncLevel::Wal, 1).await.remove(0);
    let stat = scene.stat(SOURCE, &written).await.expect("the source's cell");
    assert!(stat.uploaded < stat.committed, "expected un-uploaded Peer WAL commits: {stat:?}");

    // Crash and restart SOURCE (preserving its disk but losing in-memory `WholeLogs`) while
    // keeping `backup_host` alive so SOURCE must stream the tail from `backup_host` on drain.
    let source_node = scene.node(SOURCE).id();
    node_local::kill_now(source_node);
    std::mem::forget(guest);
    host_fs::copy_disk(source_node, source_node);
    scene.gate.set(Odds::NONE);
    let backup = scene.head(&written).await.wal_peer.expect("wal commit attached a backup peer");
    let backup_host = (2..=3)
        .find(|&h| peer(h).to_string() == backup.addr)
        .expect("backup peer matches a cluster host");
    let reader = if backup_host == 2 { 3 } else { 2 };
    restart_host(source_node).await;
    scene.serves(SOURCE).await;

    // Inject two transient `PeerWalError::Io` failures on `backup_host`'s replica reads: SOURCE's
    // final drain must retry past them and upload every acknowledged commit cleanly.
    let _clear = ClearFailpoint("peer_wal::read");
    fail::cfg("peer_wal::read", "2*return->off").unwrap();
    scene.retired(SOURCE).await;
    drop(_clear);
    assert_eq!(scene.head(&written).await.wal_peer, None);
    scene.found_by(reader, &written).await;
}

/// Regression test for ci-d554adc1 (Cluster F): when a persistent cell's source directory has lost
/// its `OFFERED` marker (e.g. reclaimed back to `CopyState::Cell`) and another host then takes the
/// cell via `CreateCell`, `FinishCellHandover` on the source must refuse with `ESTALE` rather than
/// returning `Ok(())` while leaving the directory on disk.
#[madsim::test]
async fn finish_cell_handover_refuses_stale_when_source_copy_remains_unmarked() {
    use cladefs::cladefsd::control::proto::FinishCellHandoverRequest;
    let scene = Scene::new(3).await;
    bucket_cell::buggify::disable();
    let (cell, plan) = scene.closed(FsyncLevel::Ordered).await;
    let _offered = scene.offered(plan.clone(), SOURCE).await;
    // Reclaiming the cell on SOURCE unmarks `OFFERED` and returns the copy to `CopyState::Cell`.
    scene.has(SOURCE, &cell).await;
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
