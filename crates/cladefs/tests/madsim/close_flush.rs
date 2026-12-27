// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: a VM's last commits, answered from memory and not yet local as it goes, on a host whose
//! disk is in trouble just then (board 19668): once the disk works again, the cell has them all,
//! wherever it was moved; and nothing takes an older state of it for the cell meanwhile, nor after,
//! where they were lost. Found by a model of the hand-over (Specular's CR-D-42): the last flush was
//! tried once, its error logged, and the cell moved without the commits, every call answered OK.
//!
//! Two hosts on a bucket without faults, without BUGGIFY, which has a segment close early and so
//! makes its commits local: the disk of the first is the only trouble. Its VM and its VM manager do
//! as real ones do, by its connection and by the control API.

use super::*;
use bucket_cell::faults::{Gate, Odds};
use cladefs::cladefsd::control::proto::{DropCellRequest, SyncCellRequest};
use cladefs::{Commit, Errno, ExtentId};
use std::collections::BTreeMap;

/// How often the daemon flushes a cell that has commits to make local (`server`'s `FLUSH_EVERY`).
const FLUSH_EVERY: Duration = Duration::from_millis(50);

/// Long enough for the daemon to have made every commit local that it can, and for a close that
/// can't to say so.
const SETTLED: Duration = Duration::from_secs(2);

/// How soon a call is answered that waits for nothing.
const PROMPT: Duration = Duration::from_secs(5);

/// What the description of a cell being removed is renamed to in its directory.
const TOMBSTONE: &str = "store.deleted";

/// Two hosts, a cell on the first, and its VM manager.
struct Scene {
    bucket: Arc<Gate>,
    nodes: Vec<madsim::runtime::NodeHandle>,
    roots: Vec<PathBuf>,
    manager: madsim::runtime::NodeHandle,
    child: u64,
    /// The cell's directory on the first host.
    directory: PathBuf,
}

impl Scene {
    /// With an ephemeral cell.
    async fn new() -> Self {
        let mut scene = Self::without_a_cell().await;
        (_, scene.child) = fork_ephemeral(&scene.nodes[0], &scene.manager).await.unwrap();
        scene.directory = scene.directories(1).await.remove(0);
        scene
    }

    /// With a cell kept in the bucket.
    async fn kept_in_the_bucket() -> Self {
        Self::kept_in_the_bucket_of(64 << 20).await
    }

    /// The same, of `capacity` bytes.
    async fn kept_in_the_bucket_of(capacity: u64) -> Self {
        let mut scene = Self::without_a_cell().await;
        let making = async move {
            let guest = guest().await;
            let cell = guest.open_new(0, capacity).await.unwrap();
            guest.close();
            cell
        };
        scene.child = scene.nodes[0].spawn(making).await.unwrap();
        scene.directory = scene.directories(1).await.remove(0);
        scene.sync().await.unwrap();
        scene
    }

    async fn without_a_cell() -> Self {
        let (bucket, bucket_faults) = world();
        bucket_faults.set(Odds::NONE);
        bucket_cell::buggify::disable();
        let (nodes, roots) = hosts_keeping(2, &bucket, Kept::ephemeral(2));
        for node in &nodes {
            let boot = madsim::time::Instant::now();
            while !daemon_on(node.id()).is_some_and(|daemon| daemon.serving()) {
                assert!(boot.elapsed() < Duration::from_secs(60), "a host did not start");
                madsim::time::sleep(Duration::from_millis(10)).await;
            }
        }
        let manager = manager();
        let directory = PathBuf::new();
        Self { bucket: bucket_faults, nodes, roots, manager, child: 0, directory }
    }

    fn cell(&self) -> cladefs::CellId {
        cladefs::CellId { tenant: 0, id: self.child }
    }

    /// The cell's directories on host `host` (from 1).
    async fn directories(&self, host: usize) -> Vec<PathBuf> {
        let dirs = cell_dirs(&self.nodes[host - 1], &self.roots[host - 1]).await;
        dirs.into_iter().filter_map(|(cell, dir)| (cell == self.child).then_some(dir)).collect()
    }

    /// Whether host `host` has a directory of the cell, one staged for a hand-over aside.
    async fn has_directory(&self, host: usize) -> bool {
        let directories = self.directories(host).await;
        let looking = async move {
            let staged =
                |dir: &PathBuf| host_fs::exists(&dir.join(cladefs_core::cell_dir::STAGED)).unwrap();
            host_fs::may_block(|| !directories.iter().all(staged))
        };
        self.nodes[host - 1].spawn(looking).await.unwrap()
    }

    /// The first host's disk fails every call on `name` in the cell's directory, until
    /// [`Self::disk_recovers_at`].
    fn disk_fails_at(&self, name: &str) {
        host_fs::faults::kill_disk(self.nodes[0].id(), &self.directory.join(name));
    }

    fn disk_recovers_at(&self, name: &str) {
        host_fs::faults::revive_disk(self.nodes[0].id(), &self.directory.join(name));
    }

    /// The first host's disk fails every call on the logs of the cell, which its flushes write,
    /// until [`Self::disk_recovers`]: what else it holds reads.
    fn disk_fails(&self) {
        self.disk_fails_at("logs");
    }

    /// [`Self::disk_fails`], full.
    fn disk_fills(&self) {
        let logs = self.directory.join("logs");
        host_fs::faults::fail_disk(self.nodes[0].id(), &logs, libc::ENOSPC);
    }

    fn disk_recovers(&self) {
        self.disk_recovers_at("logs");
    }

    /// Has cells take at most `bytes` of the first host's disk (`[disk].cap`).
    async fn cap_disk(&self, bytes: Option<u64>) {
        let open = self.opening().await;
        open.disk_footprint().upgrade().unwrap().disk().unwrap().set_cap(bytes);
    }

    /// `vm` goes, the disk in trouble for the 20 ms around that alone.
    async fn goes_in_trouble(&self, vm: Vm) -> Memory {
        self.disk_fails();
        let memory = vm.goes();
        madsim::time::sleep(Duration::from_millis(20)).await;
        self.disk_recovers();
        memory
    }

    /// The cell, on host 1, closes without the second of its VM's two commits, answered both, and
    /// its directory stays: a drop has it close, its disk failing, and then fails itself, by a look
    /// at the same disk ([`TOMBSTONE`], which nothing before it asks for).
    async fn loses_commits(&self) -> Memory {
        let mut vm = self.vm(1).await;
        vm.write().await;
        madsim::time::sleep(SETTLED).await;
        self.disk_fails();
        vm.write().await;
        let memory = vm.goes();
        madsim::time::sleep(SETTLED).await;
        self.disk_fails_at(TOMBSTONE);
        let request = DropCellRequest { tenant: 0, cell: self.child };
        let dropping = async move { connect(1).await.drop_cell(request).await };
        let dropped = promptly(self.manager.spawn(dropping)).await.unwrap().unwrap_err();
        assert_eq!(cladefs::cladefsd::control::errno(&dropped), Some(Errno::EIO), "{dropped:?}");
        self.disk_recovers_at(TOMBSTONE);
        self.disk_recovers();
        madsim::time::sleep(SETTLED).await;
        memory
    }

    /// A VM on host `host` with the cell open, or why it couldn't open it.
    async fn try_vm(&self, host: usize) -> Result<Vm, Errno> {
        let cell = self.cell();
        let guest = self.nodes[host - 1].spawn(async move {
            let guest = guest().await;
            guest.open_cell(cell).await.map(|_| guest)
        });
        let guest = guest.await.unwrap()?;
        Ok(Vm { guest, cell: self.child, memory: Memory::default() })
    }

    async fn vm(&self, host: usize) -> Vm {
        self.try_vm(host).await.unwrap()
    }

    /// The first host's opening of the cell, let go of before its VM goes.
    async fn opening(&self) -> Arc<cladefs::OpenCell> {
        let cell = self.cell();
        self.nodes[0]
            .spawn(async move { current_daemon().unwrap().simulated_open_cell(cell).await })
            .await
            .unwrap()
            .unwrap()
    }

    /// Begins a migration from host 1 to host 2: its rounds of live copies, its VM running.
    async fn migrate(&self) -> CellMove {
        self.manager.spawn(migrating(1, 2, self.child)).await.unwrap().unwrap()
    }

    /// `SyncCell` on host 1, asked now.
    fn sync(&self) -> impl std::future::Future<Output = Result<(), tonic::Status>> + use<> {
        let request = SyncCellRequest { tenant: 0, cell: self.child };
        let call = async move { connect(1).await.sync_cell(request).await };
        let answer = self.manager.spawn(call);
        async move { answer.await.unwrap().map(drop) }
    }

    /// Has host 1 offer the cell of `moving`, asked once.
    async fn offer(&self, moving: &CellMove) -> Result<(), tonic::Status> {
        let mut moving = moving.clone();
        let call = async move { moving.start(&mut connect(1).await).await.map(drop) };
        self.manager.spawn(call).await.unwrap()
    }

    /// Hands the cell over by `moving`, and checks that host 2 has it, with all that `memory` has,
    /// and host 1 nothing of it.
    async fn arrives_with(&self, moving: CellMove, memory: &Memory) {
        self.manager.spawn(handed_over((1, 2), moving)).await.unwrap().unwrap();
        assert_eq!((self.has_directory(1).await, self.has_directory(2).await), (false, true));
        assert_eq!(self.vm(2).await.missing(memory).await, [0; 0]);
    }
}

/// What a VM was told of its disk, as its memory holds it: each block written whose commit was
/// answered. A live migration takes it to the target.
#[derive(Default)]
struct Memory(BTreeMap<u64, Vec<u8>>);

/// A VM process with the cell open, and what its memory holds.
struct Vm {
    guest: cladefs::cladefsd::guest::Guest,
    cell: u64,
    memory: Memory,
}

impl Vm {
    /// Writes the next block and commits, as a guest's fsync does.
    async fn write(&mut self) {
        let sequence = self.memory.0.len() as u64 + 1;
        let block = block_of(1, sequence);
        self.guest.write(ExtentId { cell: self.cell, sequence }, 0, &block).await.unwrap();
        self.guest.commit(Commit::Ordered).await.unwrap();
        self.memory.0.insert(sequence, block);
    }

    /// Writes its last blocks, the last two of them answered and not local yet, the disk being
    /// well: an idle cell's next commit is flushed at once, and those after it no sooner than
    /// [`FLUSH_EVERY`] later, within which they are made. Again, if they took longer.
    async fn write_last(&mut self, open: &cladefs::OpenCell) {
        loop {
            madsim::time::sleep(SETTLED).await;
            let first = madsim::time::Instant::now();
            self.write().await;
            while open.flush_pending() {
                madsim::time::sleep(Duration::from_millis(1)).await;
            }
            self.write().await;
            self.write().await;
            if first.elapsed() < FLUSH_EVERY {
                assert!(open.flush_pending(), "the last commits are local already");
                return;
            }
        }
    }

    /// The blocks in `memory` that the disk doesn't have, as this VM reads it.
    async fn missing(&self, memory: &Memory) -> Vec<u64> {
        let mut missing = Vec::new();
        for (&sequence, block) in &memory.0 {
            let read = self.guest.read(ExtentId { cell: self.cell, sequence }, 0, 4096).await;
            if read.as_ref() != Ok(block) {
                missing.push(sequence);
            }
        }
        missing
    }

    /// Its connection to the daemon ends, as its process exits or it releases the cell.
    fn goes(self) -> Memory {
        self.guest.close();
        self.memory
    }
}

/// `call`, answered promptly.
async fn promptly<T>(call: impl std::future::Future<Output = T>) -> T {
    madsim::time::timeout(PROMPT, call).await.expect("a call waits for the disk to recover")
}

/// The disk fails for a moment as a VM goes, then its cell is moved, in a cold move.
#[madsim::test]
async fn a_cold_move_after_a_blip_at_the_close_loses_nothing() {
    let scene = Scene::new().await;
    let mut vm = scene.vm(1).await;
    vm.write_last(&*scene.opening().await).await;
    let memory = scene.goes_in_trouble(vm).await;
    let moving = scene.migrate().await;
    scene.arrives_with(moving, &memory).await;
}

/// The same in a live migration, its rounds run before its VM pauses: handed over at once, the
/// close still trying again.
#[madsim::test]
async fn a_live_migration_through_a_blip_at_the_close_loses_nothing() {
    let scene = Scene::new().await;
    let mut vm = scene.vm(1).await;
    vm.write().await;
    let moving = scene.migrate().await;
    vm.write_last(&*scene.opening().await).await;
    let memory = scene.goes_in_trouble(vm).await;
    scene.arrives_with(moving, &memory).await;
}

/// The same as the cell's framing of a segment fails too, more often than the disk is given for one:
/// giving up on it, then or as the cell closes, would fail the cell for good, and its last flush with
/// it, which the disk takes a moment later.
#[madsim::test]
async fn a_framing_that_fails_at_the_close_loses_nothing() {
    let scene = Scene::new().await;
    let mut vm = scene.vm(1).await;
    let open = scene.opening().await;
    vm.write_last(&open).await;
    scene.disk_fails();
    scene.disk_fails_at("segments");
    let closing = {
        let open = Arc::clone(&open);
        scene.nodes[0].spawn(async move { open.local().close_now().await })
    };
    let refused = closing.await.unwrap().expect_err("the segment is framed already");
    assert!(format!("{refused:#}").contains("framing it"), "{refused:#}");
    assert!(open.flush_pending(), "the last commits are local already");
    drop(open);
    let memory = vm.goes();
    // Past the framing's next try, 50 ms after its last.
    madsim::time::sleep(Duration::from_millis(100)).await;
    scene.disk_recovers_at("segments");
    scene.disk_recovers();
    let moving = scene.migrate().await;
    scene.arrives_with(moving, &memory).await;
}

/// A call that has the cell as its VM goes, and so lets it go last, is answered though the disk
/// keeps the cell from closing, which goes on behind it: a `SyncCell` waiting for the bucket here.
#[madsim::test]
async fn a_call_left_with_the_cell_does_not_wait_for_its_disk() {
    let scene = Scene::kept_in_the_bucket().await;
    let mut vm = scene.vm(1).await;
    vm.write().await;
    madsim::time::sleep(SETTLED).await;
    scene.bucket.set(Odds { fail_before: 1.0, ..Odds::NONE });
    vm.write().await;
    madsim::time::sleep(SETTLED).await;
    let synced = scene.sync();
    madsim::time::sleep(FLUSH_EVERY).await;
    scene.disk_fails();
    vm.write().await;
    let memory = vm.goes();
    madsim::time::sleep(SETTLED).await;
    scene.bucket.set(Odds::NONE);
    let refused = promptly(synced).await.unwrap_err();
    assert_eq!(cladefs::cladefsd::control::errno(&refused), Some(Errno::EIO), "{refused:?}");
    scene.disk_recovers();
    madsim::time::sleep(SETTLED).await;
    assert_eq!(scene.vm(1).await.missing(&memory).await, [0; 0]);
}

/// The disk fails from before a VM's last commit until long after it went. Meanwhile nothing has
/// the cell, neither the migration's target nor another VM, each told why at once; and once the
/// disk works, all of it is there.
#[madsim::test]
async fn a_cell_waits_for_its_disk_and_says_so_meanwhile() {
    let scene = Scene::new().await;
    let mut vm = scene.vm(1).await;
    vm.write().await;
    let moving = scene.migrate().await;
    madsim::time::sleep(SETTLED).await;
    scene.disk_fails();
    vm.write().await;
    madsim::time::sleep(SETTLED).await;
    let memory = vm.goes();
    madsim::time::sleep(SETTLED).await;
    let refused = promptly(scene.offer(&moving)).await.unwrap_err();
    assert_eq!(cladefs::cladefsd::control::errno(&refused), Some(Errno::EIO), "{refused:?}");
    assert_eq!(promptly(scene.try_vm(1)).await.err(), Some(Errno::EIO));
    assert!(scene.has_directory(1).await && !scene.has_directory(2).await);
    scene.disk_recovers();
    madsim::time::sleep(SETTLED).await;
    scene.arrives_with(moving, &memory).await;
}

/// A VM paused to be migrated is told that its last commits can't be made local, while it is there,
/// its memory whole, to go on. Told they are, no trouble of the disk's after loses them.
#[madsim::test]
async fn a_paused_vm_is_told_its_commits_are_not_local() {
    let scene = Scene::new().await;
    let mut vm = scene.vm(1).await;
    vm.write().await;
    let moving = scene.migrate().await;
    madsim::time::sleep(SETTLED).await;
    scene.disk_fails();
    vm.write().await;
    assert_eq!(promptly(vm.guest.quiesce()).await, Err(Errno::EIO));
    // It goes on here, with all it had, and commits again once the disk does: until then a commit
    // is refused, as one before it isn't local (`LocalCell::acquire_committing`).
    assert_eq!(vm.missing(&vm.memory).await, [0; 0]);
    scene.disk_recovers();
    vm.write_last(&*scene.opening().await).await;
    assert_eq!(vm.guest.quiesce().await, Ok(()));
    assert!(!scene.opening().await.flush_pending(), "quiesced, a commit is not local");
    let memory = scene.goes_in_trouble(vm).await;
    scene.arrives_with(moving, &memory).await;
}

/// What is left of a cell that closed without commits it had answered for is not the cell: its host
/// refuses to move it, saying so, and keeps it. A VM opens it again as after a crash of its host, and
/// then it moves.
#[madsim::test]
async fn a_cell_that_lost_commits_is_not_moved_until_a_vm_goes_on_from_it() {
    let scene = Scene::new().await;
    let memory = scene.loses_commits().await;

    // Neither its live copy nor the cell itself.
    let moving = scene.manager.spawn(allowed_to_move(1, 2, scene.child)).await.unwrap().unwrap();
    let copying = moving.clone();
    let copied = async move { copying.pre_copy(&mut connect(2).await, 4).await };
    let copied = scene.manager.spawn(copied).await.unwrap().unwrap_err();
    assert_eq!(cladefs::cladefsd::control::errno(&copied), Some(Errno::EIO), "{copied:?}");
    let refused = scene.offer(&moving).await.unwrap_err();
    assert_eq!(refused.code(), tonic::Code::DataLoss, "{refused:?}");
    assert!(scene.has_directory(1).await && !scene.has_directory(2).await);

    let vm = scene.vm(1).await;
    assert_eq!(vm.missing(&memory).await, [2]);
    let mut left = vm.goes();
    left.0.extend(memory.0.into_iter().filter(|&(sequence, _)| sequence == 1));
    scene.arrives_with(moving, &left).await;
}

/// Nor is a host done whose cell closed so: its drain ends at once, nothing left to wait for, and
/// fails for that cell alone. An ephemeral cell has no uploader whose commits left would say it.
#[madsim::test]
async fn a_drain_fails_for_a_cell_that_lost_commits() {
    use cladefs::cladefsd::drain::Left;
    let scene = Scene::new().await;
    scene.loses_commits().await;
    let draining = async { current_daemon().unwrap().drain(Duration::from_secs(60)).await };
    let drained = promptly(scene.nodes[0].spawn(draining)).await.unwrap();
    assert_eq!(drained, Err(Left { lost: 1, ..Left::default() }));
}

/// A VM process with the cell's block image attached, whose commits the daemon answers from a queue
/// of its own, before they are the cell's (`cladefsd`'s `block_image`; board 19753).
struct BlockVm {
    guest: cladefs::cladefsd::guest::Guest,
    memory: Memory,
}

impl BlockVm {
    /// How many blocks its image has: every commit says the same size.
    const BLOCKS: u64 = 64;

    async fn on(scene: &Scene, host: usize) -> Self {
        let Vm { guest, memory, .. } = scene.vm(host).await;
        guest.attach_block_image().await.unwrap();
        Self { guest, memory }
    }

    async fn commit(&mut self, sync: bool) -> Result<(), Errno> {
        let sequence = self.memory.0.len() as u64 + 1;
        let block = block_of(1, sequence);
        let size = Self::BLOCKS * 4096;
        self.guest.commit_blocks(sequence * 4096, &block, size, sync).await?;
        self.memory.0.insert(sequence, block);
        Ok(())
    }

    /// Writes the next block and commits it, answered from the daemon's queue.
    async fn write(&mut self) {
        self.commit(false).await.unwrap();
    }

    /// Whether the block at `offset` was never written, or else has `block`: nothing else is right.
    async fn lacks(&self, offset: u64, block: &[u8]) -> bool {
        let read = promptly(self.guest.read_blocks(offset, 4096)).await.unwrap();
        assert!(read == block || read == [0; 4096], "what no commit wrote at {offset}");
        read != block
    }

    async fn missing(&self, memory: &Memory) -> Vec<u64> {
        let mut missing = Vec::new();
        for (&sequence, block) in &memory.0 {
            if self.lacks(sequence * 4096, block).await {
                missing.push(sequence);
            }
        }
        missing
    }

    fn goes(self) -> Memory {
        self.guest.close();
        self.memory
    }
}

impl Scene {
    /// [`Self::arrives_with`], of a cell with a block image: its VM on host 2.
    async fn image_arrives_with(&self, moving: CellMove, memory: &Memory) -> BlockVm {
        self.manager.spawn(handed_over((1, 2), moving)).await.unwrap().unwrap();
        assert_eq!((self.has_directory(1).await, self.has_directory(2).await), (false, true));
        let vm = BlockVm::on(self, 2).await;
        assert_eq!(vm.missing(memory).await, [0; 0]);
        vm
    }
}

/// A VM goes while the disk refuses its block image's commits: the cell lets go of those on the
/// daemon's queue, answered, without waiting for the disk, as a crash of its host would. It has all
/// before them, and moves with that.
#[madsim::test]
async fn a_block_image_drops_what_its_disk_refuses_as_its_vm_goes() {
    let scene = Scene::new().await;
    let mut vm = BlockVm::on(&scene, 1).await;
    vm.write().await;
    madsim::time::sleep(SETTLED).await;
    scene.disk_fails();
    // The cell takes the first, whose flush the disk refuses, and none after it.
    vm.write().await;
    madsim::time::sleep(FLUSH_EVERY * 2).await;
    vm.write().await;
    vm.write().await;
    let mut memory = vm.goes();
    madsim::time::sleep(SETTLED).await;
    scene.disk_recovers();
    madsim::time::sleep(SETTLED).await;
    let vm = BlockVm::on(&scene, 1).await;
    assert_eq!(vm.missing(&memory).await, [3, 4]);
    vm.goes();
    madsim::time::sleep(SETTLED).await;
    memory.0.retain(|&sequence, _| sequence < 3);
    let moving = scene.migrate().await;
    scene.image_arrives_with(moving, &memory).await;
}

/// The disk fails for a while as a VM runs, its block image's commits on the daemon's queue: they
/// are kept, and those after them refused, not queued behind them, until the disk works again.
#[madsim::test]
async fn a_block_image_goes_on_once_its_disk_does() {
    let scene = Scene::new().await;
    let mut vm = BlockVm::on(&scene, 1).await;
    vm.write().await;
    madsim::time::sleep(SETTLED).await;
    scene.disk_fails();
    vm.write().await;
    madsim::time::sleep(FLUSH_EVERY * 2).await;
    vm.write().await;
    madsim::time::sleep(SETTLED).await;
    for sync in [false, true] {
        assert_eq!(promptly(vm.commit(sync)).await, Err(Errno::EIO));
    }
    assert_eq!(promptly(vm.guest.read_blocks(4096, 4096)).await, Err(Errno::EIO));
    scene.disk_recovers();
    madsim::time::sleep(SETTLED).await;
    assert_eq!(vm.missing(&vm.memory).await, [0; 0]);
    assert!(vm.lacks(4 * 4096, &block_of(1, 4)).await, "a commit refused was made");
    vm.commit(true).await.unwrap();
    vm.write().await;
    let memory = vm.goes();
    let moving = scene.migrate().await;
    scene.image_arrives_with(moving, &memory).await;
}

/// A commit in two parts, whose end was answered, is kept whole while the disk is in trouble. One
/// whose end is refused leaves nothing, not its first part with the next commit either.
#[madsim::test]
async fn a_block_images_commit_in_parts_is_made_whole_or_not_at_all() {
    const PART: u64 = 40 * 4096;
    let scene = Scene::new().await;
    let mut vm = BlockVm::on(&scene, 1).await;
    vm.write().await;
    for end_is_answered in [true, false] {
        madsim::time::sleep(SETTLED).await;
        scene.disk_fails();
        // The cell takes the first, whose flush the disk refuses, and none after it.
        vm.write().await;
        madsim::time::sleep(FLUSH_EVERY * 2).await;
        if !end_is_answered {
            vm.write().await;
        }
        let part = block_of(2, u64::from(end_is_answered));
        vm.guest.send_part(PART, &part).await.unwrap();
        if end_is_answered {
            vm.write().await;
            madsim::time::sleep(SETTLED).await;
        } else {
            // Made with the commit, or not at all either.
            vm.guest.discard_blocks(4096, 4096).await.unwrap();
            madsim::time::sleep(SETTLED).await;
            assert_eq!(promptly(vm.commit(false)).await, Err(Errno::EIO));
        }
        scene.disk_recovers();
        // Read all the while, so that a part no commit has is not seen for a moment either.
        let kept = block_of(2, 1);
        let recovered = madsim::time::Instant::now();
        while recovered.elapsed() < SETTLED {
            match promptly(vm.guest.read_blocks(PART, 4096)).await {
                Ok(read) => assert!(read == kept, "{end_is_answered}"),
                Err(errno) => assert_eq!(errno, Errno::EIO),
            }
            madsim::time::sleep(Duration::from_millis(1)).await;
        }
        vm.write().await;
        assert_eq!(vm.guest.read_blocks(PART, 4096).await, Ok(kept), "{end_is_answered}");
    }
    let memory = vm.goes();
    let moving = scene.migrate().await;
    scene.image_arrives_with(moving, &memory).await;
}

/// A discard, and a read that waits for it, between the parts of a commit don't end it: gone
/// without having sent its end, a VM committed none of it.
#[madsim::test]
async fn a_block_images_discard_does_not_end_a_commit_in_parts() {
    const PART: u64 = 40 * 4096;
    let scene = Scene::new().await;
    let mut vm = BlockVm::on(&scene, 1).await;
    vm.write().await;
    vm.write().await;
    vm.guest.send_part(PART, &block_of(2, 1)).await.unwrap();
    vm.guest.discard_blocks(4096, 4096).await.unwrap();
    assert!(vm.lacks(4096, &block_of(1, 1)).await, "discarded");
    let memory = vm.goes();
    let moving = scene.migrate().await;
    let vm = scene.image_arrives_with(moving, &memory).await;
    assert!(vm.lacks(PART, &block_of(2, 1)).await, "a commit without its end was made");
}

/// Uploads are to make room on a full disk, but the bucket is out of reach: what waits behind the
/// commits the disk has no room for is told so, not left waiting for the bucket.
#[madsim::test]
async fn a_block_image_says_its_disk_is_full_though_uploads_are_to_make_room() {
    let scene = Scene::kept_in_the_bucket().await;
    let mut vm = BlockVm::on(&scene, 1).await;
    vm.write().await;
    madsim::time::sleep(SETTLED).await;
    scene.bucket.set(Odds { fail_before: 1.0, ..Odds::NONE });
    vm.write().await;
    madsim::time::sleep(SETTLED).await;
    scene.disk_fills();
    // The cell takes the first, whose flush the disk refuses, and none after it.
    vm.write().await;
    madsim::time::sleep(FLUSH_EVERY * 2).await;
    vm.write().await;
    madsim::time::sleep(SETTLED * 4).await;
    assert_eq!(promptly(vm.commit(true)).await, Err(Errno::ENOSPC));
    scene.bucket.set(Odds::NONE);
    scene.disk_recovers();
    madsim::time::sleep(SETTLED).await;
    assert_eq!(vm.missing(&vm.memory).await, [0; 0]);
}

/// The disk fails for long, as a batch of a block image's commits is on the daemon's queue that takes
/// the cell a good part of its room: each try to make it writes it anew, and what that wastes doesn't
/// take the room of the next, so that the cell has the batch once the disk works again.
#[madsim::test]
async fn a_block_images_batch_keeps_its_room_however_often_it_is_tried() {
    a_batch_keeps_its_room(&Scene::kept_in_the_bucket().await, 0, false).await;
}

/// The same with little room left in the cell, which no uploads are to make any of: the batch, which
/// fits, isn't given up once the disk works for the room its tries had taken until then.
#[madsim::test]
async fn a_block_images_batch_keeps_its_room_in_a_cell_almost_full() {
    a_batch_keeps_its_room(&Scene::new().await, 28, false).await;
}

/// The same, and once the disk works its host allows cells no more of it for longer than a cell that
/// is full is waited for: this one has room, though not much, and has the batch once its host does.
#[madsim::test]
async fn a_block_images_batch_waits_for_its_hosts_disk_in_a_cell_almost_full() {
    a_batch_keeps_its_room(&Scene::new().await, 28, true).await;
}

/// A batch that the cell has no room for, whose every try wastes more than is left standing, is given
/// up all the same: a cell can close that nothing makes room in, without it.
#[madsim::test]
async fn a_block_images_batch_without_room_is_given_up_however_much_its_tries_waste() {
    let scene = Scene::kept_in_the_bucket_of(8 << 20).await;
    let vm = BlockVm::on(&scene, 1).await;
    for (block, len) in [(1, 2 << 20), (2, 7 << 20)] {
        vm.guest.commit_blocks(0, &vec![block; len], 8 << 20, false).await.unwrap();
        madsim::time::sleep(SETTLED).await;
    }
    madsim::time::sleep(SETTLED * 10).await;
    // Given up, not said to be stuck (`ENOSPC`).
    assert_eq!(promptly(vm.guest.read_blocks(0, 4096)).await, Err(Errno::EIO));
    vm.goes();
    madsim::time::sleep(SETTLED).await;
    let vm = BlockVm::on(&scene, 1).await;
    assert!(vm.guest.read_blocks(0, 1 << 20).await.unwrap() == [1; 1 << 20], "half a commit");
}

/// The image has `full` more blocks of 2 MiB, of the 32 the cell has room for. If `capped`, its
/// host's cap of the disk refuses the batch for a while after the disk works again.
async fn a_batch_keeps_its_room(scene: &Scene, full: usize, capped: bool) {
    const LEN: usize = 2 << 20;
    let vm = BlockVm::on(scene, 1).await;
    let write = async |block: u8, at: usize, len: usize| {
        let blocks: Vec<u8> = (0..len).map(|at| block ^ (at / 4096) as u8 ^ at as u8).collect();
        let size = ((1 + full) * LEN) as u64;
        vm.guest.commit_blocks(at as u64, &blocks, size, false).await.unwrap();
        blocks
    };
    write(1, 0, 4096).await;
    for at in 1..=full {
        write(4, at * LEN, LEN).await;
        madsim::time::sleep(FLUSH_EVERY).await;
    }
    madsim::time::sleep(SETTLED).await;
    scene.disk_fails();
    // The cell takes the first, whose flush the disk refuses, and none after it.
    write(2, 0, 4096).await;
    madsim::time::sleep(FLUSH_EVERY * 2).await;
    let last = write(3, 0, LEN).await;
    madsim::time::sleep(Duration::from_secs(60)).await;
    if capped {
        scene.cap_disk(Some(1)).await;
        scene.disk_recovers();
        madsim::time::sleep(SETTLED * 10).await;
        scene.cap_disk(None).await;
    }
    scene.disk_recovers();
    madsim::time::sleep(SETTLED).await;
    for at in (0..LEN).step_by(1 << 20) {
        let read = promptly(vm.guest.read_blocks(at as u64, 1 << 20)).await.unwrap();
        assert!(read == last[at..at + (1 << 20)], "not the last commit at {at}");
    }
    promptly(vm.guest.commit_blocks(0, &last, ((1 + full) * LEN) as u64, true)).await.unwrap();
}

/// The disk refuses a cell's uploader for longer than what waits for an upload is patient, the
/// commits' records or the framed segments they go in: that is told so, rather than hang on a disk
/// that may be dead (board 5359), and the uploader goes on. Once the disk works, what the cell was
/// answered for is uploaded, and its next commit too: before, the uploader ended, or the cell failed,
/// and every commit after it, until the cell was opened again.
#[madsim::test]
async fn an_uploader_outlasts_its_disk_and_says_so_meanwhile() {
    let scene = Scene::kept_in_the_bucket().await;
    let (mut vm, open) = (scene.vm(1).await, scene.opening().await);
    for refused in ["logs", "segments"] {
        vm.write_last(&open).await;
        scene.disk_fails_at(refused);
        let last = open.committed().unwrap();
        assert_eq!(promptly(open.uploaded(last)).await, Err(Errno::EIO), "{refused}");
        // And at once, now that it is known.
        let asked = madsim::time::Instant::now();
        assert_eq!(promptly(open.uploaded(last)).await, Err(Errno::EIO), "{refused}");
        assert!(asked.elapsed() < FLUSH_EVERY, "{refused}: {:?}", asked.elapsed());
        madsim::time::sleep(SETTLED).await;
        scene.disk_recovers_at(refused);
        madsim::time::sleep(SETTLED).await;
        promptly(open.uploaded(last)).await.unwrap();
        vm.write().await;
        promptly(scene.sync()).await.unwrap();
        assert_eq!(vm.missing(&vm.memory).await, [0; 0], "{refused}");
    }
}

/// The disk refuses the record of what the bucket acknowledged alone: uploads go on without it, and
/// nothing that waits for one is told of the disk.
#[madsim::test]
async fn a_cell_uploads_on_a_disk_that_records_no_acknowledgement() {
    let scene = Scene::kept_in_the_bucket().await;
    let mut vm = scene.vm(1).await;
    scene.disk_fails_at("wal");
    for _ in 0..3 {
        vm.write().await;
        promptly(scene.sync()).await.unwrap();
        madsim::time::sleep(SETTLED).await;
    }
    scene.disk_recovers_at("wal");
    vm.write().await;
    promptly(scene.sync()).await.unwrap();
    madsim::time::sleep(SETTLED).await;
    let open = scene.opening().await;
    let status = open.upload_status().unwrap().unwrap();
    assert_eq!(status.released, open.committed().unwrap(), "{status:?}");
    assert_eq!(vm.missing(&vm.memory).await, [0; 0]);
}

/// The same for so long that the uploader holds as many acknowledgements unrecorded as it may: what
/// waits for an upload is told of the disk from then on, and all goes on once that works.
#[madsim::test]
async fn acknowledgements_a_disk_does_not_record_are_bounded() {
    let scene = Scene::kept_in_the_bucket().await;
    let mut vm = scene.vm(1).await;
    scene.disk_fails_at("wal");
    let most = local_cell::upload::MAX_UNRECORDED_SEGMENTS;
    let mut uploads = 0;
    let refused = loop {
        vm.write().await;
        match promptly(scene.sync()).await {
            Ok(_) => uploads += 1,
            Err(refused) => break refused,
        }
        assert!(uploads < 2 * most, "acknowledgements held without bound");
    };
    assert_eq!(cladefs::cladefsd::control::errno(&refused), Some(Errno::EIO), "{refused:?}");
    assert!(uploads >= most, "told of the disk after {uploads} uploads");
    scene.disk_recovers_at("wal");
    madsim::time::sleep(SETTLED).await;
    promptly(scene.sync()).await.unwrap();
    assert_eq!(vm.missing(&vm.memory).await, [0; 0]);
}

/// A cell's uploader panicked while its disk refused its block image's commits: the cell takes none
/// from then on, so they are given up once the disk works again. No read shows the image as it was
/// before them, and the cell is let go of as its VM goes.
#[madsim::test]
async fn a_block_image_gives_up_once_its_cells_uploader_stopped_for_good() {
    let scene = Scene::kept_in_the_bucket().await;
    let mut vm = BlockVm::on(&scene, 1).await;
    vm.write().await;
    madsim::time::sleep(SETTLED).await;
    scene.disk_fails();
    // The cell takes the first, whose flush the disk refuses, and none after it.
    vm.write().await;
    madsim::time::sleep(FLUSH_EVERY * 2).await;
    vm.write().await;
    let panics = PanicsAt::on(&scene, "upload::turn");
    let synced = promptly(scene.sync()).await;
    synced.unwrap_err();
    drop(panics);
    scene.disk_recovers();
    madsim::time::sleep(SETTLED).await;
    let read = promptly(vm.guest.read_blocks(3 * 4096, 4096)).await;
    assert_eq!(read, Err(Errno::EIO), "the image without a commit it answered for");
    let memory = vm.goes();
    madsim::time::sleep(SETTLED).await;
    assert_eq!(BlockVm::on(&scene, 1).await.missing(&memory).await, [3]);
}

/// The first host's tasks panic at a failpoint, until it is dropped: no other test's do.
struct PanicsAt(&'static str);

impl PanicsAt {
    fn on(scene: &Scene, name: &'static str) -> Self {
        let (simulation, host) = (std::thread::current().id(), scene.nodes[0].id());
        fail::cfg_callback(name, move || {
            if std::thread::current().id() == simulation && madsim::plugin::node() == host {
                panic!("{name}");
            }
        })
        .unwrap();
        Self(name)
    }
}

impl Drop for PanicsAt {
    fn drop(&mut self) {
        fail::remove(self.0);
    }
}
