// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: every commit a host holds that the bucket lacks is uploaded, whether or not a guest opens
//! its cell there (boards 20186, 19969), as of a cell a hand-over moved in. What a host has of its
//! cells goes with its daemon, so a drain that answers Ok says that every commit is in the bucket:
//! each scene here drops the host then, and reads all that was answered on another.
//!
//! The bucket is out of reach as the last commits are made, so that no host can have uploaded them
//! before the move.

use super::cold_base::wan_world;
use super::post_copy::{arm, made_cell, quiesce_at, receive_cell_at, serving, start_at};
use super::*;
use bucket_cell::faults::{Gate, Odds};
use bucket_cell::head;
use cladefs::cladefsd::control::errno;
use cladefs::cladefsd::control::proto::{
    AbortCellHandoverRequest, CellHandover, CellKind, DeleteCellRequest, FsyncLevel, HandoverCell,
    PlaceCellRequest, ReceiveCellHandoverRequest, StatCellResponse,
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

/// SIGTERM as the daemon boots, the bucket out of reach and its disk hung or not: it has no commit
/// of any cell's, whatever the daemon before it left, and ends within its bound.
#[madsim::test]
async fn a_drain_amid_a_boot_leaves_no_commit() {
    let scene = Scene::new(3).await;
    let (_cell, guest) = scene.writing(FsyncLevel::Ordered, 1).await.remove(0);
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
/// drain uploads it.
#[madsim::test]
async fn a_backup_peer_that_uploads_leaves_the_cell_to_its_host() {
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
    scene.retired(SOURCE).await;
    scene.found_by(reader, &cell).await;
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
/// isn't.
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
            return;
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

/// A move that landed, its target cut short before it noted that: its drain asks the cell's head.
async fn a_drain_uploads_what_moved_unheard(level: FsyncLevel) {
    let scene = Scene::new(3).await;
    let (cell, plan) = scene.closed(level).await;
    let offered = scene.offered(plan, SOURCE).await;
    arm(&scene.node(2), Some(TargetFault::AfterAccept)).await;
    let moved = async move { receive_cell_at(2, offered).await };
    scene.manager.spawn(moved).await.unwrap().unwrap_err();
    scene.retired(2).await;
    scene.found_by(3, &cell).await;
}
of_each_level!(a_drain_uploads_what_moved_unheard);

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

/// Placing a host's own directory at a higher token keeps its `head.copy` so its drain still uploads
/// the unuploaded commits that directory holds.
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
