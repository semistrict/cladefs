// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: a VM's last commits, answered from memory as it goes, on a host whose disk is in trouble just
//! then (board 19668): once the disk works again, the cell has them all, wherever it was moved; and
//! nothing takes an older state of it for the cell meanwhile, nor after, where they were lost. Found by a
//! model of the hand-over (Specular's CR-D-42): the cell's close was tried once, its error logged, and
//! the cell moved without the commits, every call answered OK.
//!
//! Two hosts on a bucket without faults, without BUGGIFY: the disk of the first is the only trouble. Its
//! VM and its VM manager do as real ones do, by its connection and by the control API.

use super::*;
use bucket_cell::faults::{Gate, Odds};
use cladefs::cladefsd::control::proto::{DropCellRequest, MakePublicRequest, SyncCellRequest};
use cladefs::{Commit, Errno, ExtentId};
use std::collections::BTreeMap;

/// Longer than a cell takes to have a commit of its block image's queue, or to refuse it, and shorter than
/// it is refused before those after it are.
const TAKEN_WITHIN: Duration = Duration::from_millis(100);

/// Long enough for a cell to close that can, and for one that can't to say so.
const SETTLED: Duration = Duration::from_secs(2);

/// How soon a call is answered that waits for nothing.
const PROMPT: Duration = Duration::from_secs(5);

/// Two hosts, a cell on the first, and its VM manager.
struct Scene {
    bucket: Arc<Gate>,
    nodes: Vec<madsim::runtime::NodeHandle>,
    roots: Vec<PathBuf>,
    manager: madsim::runtime::NodeHandle,
    child: u64,
    /// The host the cell is on, from 1: the first, unless the test moves it and goes on there.
    at: usize,
    /// The cell's directory on that host.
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
        Self { bucket: bucket_faults, nodes, roots, manager, child: 0, at: 1, directory }
    }

    fn cell(&self) -> cladefs::CellId {
        cladefs::CellId { tenant: 0, id: self.child }
    }

    /// The host the cell is on.
    fn host(&self) -> &madsim::runtime::NodeHandle {
        &self.nodes[self.at - 1]
    }

    /// The cell's directories on host `host` (from 1).
    async fn directories(&self, host: usize) -> Vec<PathBuf> {
        let dirs = cell_dirs(&self.nodes[host - 1], &self.roots[host - 1]).await;
        dirs.into_iter().filter_map(|(cell, dir)| (cell == self.child).then_some(dir)).collect()
    }

    /// Whether host `host` has a directory of the cell, one staged for a hand-over aside.
    async fn has_directory(&self, host: usize) -> bool {
        let staged = daemon_on(self.nodes[host - 1].id()).unwrap().staged();
        let is_staged = |dir: &PathBuf| staged.iter().any(|(_, path, _)| path == dir);
        !self.directories(host).await.iter().all(is_staged)
    }

    /// The disk of the cell's host fails every call on `name` in the cell's directory, until
    /// [`Self::disk_recovers_at`].
    fn disk_fails_at(&self, name: &str) {
        host_fs::faults::kill_disk(self.host().id(), &self.directory.join(name));
    }

    fn disk_recovers_at(&self, name: &str) {
        host_fs::faults::revive_disk(self.host().id(), &self.directory.join(name));
    }

    /// The disk of the cell's host refuses its closed segments, until [`Self::disk_recovers`], without
    /// which it can't leave memory: what else it holds reads, and takes writes.
    fn disk_fails(&self) {
        self.disk_fails_at("segments");
    }

    fn disk_recovers(&self) {
        self.disk_recovers_at("segments");
    }

    /// The disk of the cell's host refuses its closed segments with `errno`, and the cell its commits, as
    /// many wait for the disk as may: each made by `write`, the last of them refused.
    async fn refuses_commits(&self, errno: i32, mut write: impl AsyncFnMut()) {
        host_fs::faults::fail_disk(self.host().id(), &self.directory.join("segments"), errno);
        let open = self.opening().await;
        for _ in 0..16 {
            open.local().close_segment().unwrap();
            let before = open.committed().unwrap();
            write().await;
            madsim::time::sleep(TAKEN_WITHIN).await;
            if open.committed().unwrap() == before {
                return;
            }
        }
        panic!("the cell takes commits without end that its disk refuses");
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

    /// The cell, on host 1, loses the last of its VM's commits, answered: its disk refuses them for
    /// good, read-only as its file system makes itself after an error, and works again once the cell
    /// failed. Its bucket has those before, if it is kept in one, and is out of reach from then on.
    async fn loses_commits(&self) -> Memory {
        let mut vm = self.vm(1).await;
        vm.write().await;
        if self.opening().await.upload_status().unwrap().is_some() {
            promptly(self.sync()).await.unwrap();
            self.bucket.hold_writes(Some(post_copy::holds_data));
        }
        let segments = self.directory.join("segments");
        host_fs::faults::fail_disk(self.nodes[0].id(), &segments, libc::EROFS);
        // With this commit: an ephemeral cell, which has no uploader, closes one only once it is full.
        self.opening().await.local().close_segment().unwrap();
        vm.write().await;
        madsim::time::sleep(SETTLED).await;
        let memory = vm.goes();
        madsim::time::sleep(SETTLED).await;
        self.disk_recovers();
        memory
    }

    /// `DropCell` on host 1.
    async fn drop_cell(&self) -> Result<(), tonic::Status> {
        let request = DropCellRequest { tenant: 0, cell: self.child };
        let call = async move { connect(1).await.drop_cell(request).await.map(drop) };
        promptly(self.manager.spawn(call)).await.unwrap()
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

    /// A VM on host 2 with the cell, which that host takes from the bucket.
    async fn vm_elsewhere(&self) -> Vm {
        use crate::sim::coverage_guards::SimCellKind;
        use crate::sim::{cluster::host_ip, reopening::taken_from_the_bucket};
        let of = (SimCellKind::Disk, 64 << 20);
        let taking = taken_from_the_bucket(host_ip(2), 2, self.cell(), of);
        self.manager.spawn(taking).await.unwrap().unwrap();
        self.vm(2).await
    }

    /// The opening of the cell on its host, let go of before its VM goes.
    async fn opening(&self) -> Arc<cladefs::OpenCell> {
        let cell = self.cell();
        self.host()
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

    /// Writes its last blocks, which are in its host's memory alone as it goes.
    async fn write_last(&mut self) {
        madsim::time::sleep(SETTLED).await;
        for _ in 0..3 {
            self.write().await;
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
    vm.write_last().await;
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
    vm.write_last().await;
    let memory = scene.goes_in_trouble(vm).await;
    scene.arrives_with(moving, &memory).await;
}

/// The same as a segment's framing has failed already, more often than what waits for one is patient:
/// giving up on it, then or as the cell closes, would fail the cell for good, which the disk takes a
/// moment later.
#[madsim::test]
async fn a_framing_that_fails_at_the_close_loses_nothing() {
    let scene = Scene::new().await;
    let mut vm = scene.vm(1).await;
    vm.write_last().await;
    scene.disk_fails();
    let open = scene.opening().await;
    let closing = scene.nodes[0].spawn(async move { open.local().close_now().await });
    let refused = closing.await.unwrap().expect_err("the segment is framed already");
    assert!(format!("{refused:#}").contains("closing the open segment"), "{refused:#}");
    let memory = vm.goes();
    // Past the framing's next try, 50 ms after its last.
    madsim::time::sleep(Duration::from_millis(100)).await;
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
    madsim::time::sleep(TAKEN_WITHIN).await;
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

/// The disk fails from before a VM's last commit until long after it went. Meanwhile the migration's
/// target can't have the cell, and is told why at once; a VM back on its host has all of it, as it is
/// in memory still; and once the disk works, it moves with all of it.
#[madsim::test]
async fn a_cell_waits_for_its_disk_to_move_and_has_all_meanwhile() {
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
    let back = promptly(scene.vm(1)).await;
    assert_eq!(back.missing(&memory).await, [0; 0]);
    back.goes();
    assert!(scene.has_directory(1).await && !scene.has_directory(2).await);
    scene.disk_recovers();
    madsim::time::sleep(SETTLED).await;
    scene.arrives_with(moving, &memory).await;
}

/// A VM paused to be migrated is told nothing of a disk in trouble alone, as its cell has all in
/// memory, to go once the disk works.
#[madsim::test]
async fn a_paused_vm_moves_from_a_disk_in_trouble() {
    let scene = Scene::new().await;
    let mut vm = scene.vm(1).await;
    vm.write().await;
    let moving = scene.migrate().await;
    scene.disk_fails();
    vm.write().await;
    assert_eq!(promptly(vm.guest.quiesce()).await, Ok(()));
    scene.disk_recovers();
    vm.write_last().await;
    assert_eq!(vm.guest.quiesce().await, Ok(()));
    let memory = scene.goes_in_trouble(vm).await;
    scene.arrives_with(moving, &memory).await;
}

/// It is told that its cell failed, while it is there, its memory whole: what it was answered for since
/// its bucket last had all is lost.
#[madsim::test]
async fn a_paused_vm_is_told_that_its_cell_failed() {
    let scene = Scene::new().await;
    let mut vm = scene.vm(1).await;
    vm.write().await;
    let segments = scene.directory.join("segments");
    host_fs::faults::fail_disk(scene.nodes[0].id(), &segments, libc::EROFS);
    scene.opening().await.local().close_now().await.unwrap_err();
    assert_eq!(promptly(vm.guest.quiesce()).await, Err(Errno::EIO));
}

/// A VM that goes between its changes and their commit leaves its cell as of its last commit to the
/// next, which finds it in memory: what that commit's root names is there, though the VM freed it
/// since, and what it wrote since is not; and the next may free it, and commit that.
#[madsim::test]
async fn a_vm_finds_its_cell_as_of_the_last_commit_of_the_one_before() {
    let scene = Scene::placed().await;
    scene.bucket.hold_writes(Some(post_copy::holds_data));
    let (cell, id) = (scene.cell(), scene.child);
    let extent = move |sequence| ExtentId { cell: id, sequence };
    let host = scene.host();
    let crashed = host.spawn(async move {
        let guest = guest().await;
        guest.open_cell(cell).await.unwrap();
        for sequence in [1, 2] {
            guest.write(extent(sequence), 0, &block_of(1, sequence)).await.unwrap();
        }
        guest.commit(Commit::Ordered).await.unwrap();
        guest.free(extent(1)).await.unwrap();
        guest.write(extent(3), 0, &block_of(1, 3)).await.unwrap();
        guest.write(extent(4), 0, &block_of(1, 4)).await.unwrap();
        guest.free(extent(4)).await.unwrap();
        guest.close();
    });
    crashed.await.unwrap();
    let next = host.spawn(async move {
        let guest = guest().await;
        super::wal::opened(|| guest.open_cell(cell)).await;
        let read = async |sequence| guest.read(extent(sequence), 0, 4096).await;
        for sequence in [1, 2] {
            assert!(read(sequence).await == Ok(block_of(1, sequence)), "extent {sequence}");
        }
        for sequence in [3, 4] {
            assert!(read(sequence).await.is_err(), "extent {sequence} was never committed");
        }
        guest.free(extent(1)).await.unwrap();
        guest.commit(Commit::Ordered).await.unwrap();
        assert!(read(1).await.is_err(), "extent 1 was freed");
        assert!(read(2).await == Ok(block_of(1, 2)), "extent 2");
    });
    next.await.unwrap();
    scene.bucket.hold_writes(None);
    promptly(scene.sync()).await.unwrap();
}

/// What is left of a cell that lost commits it had answered for is not the cell: its host refuses to
/// work on it or to move it, saying so, and keeps it until it is dropped.
#[madsim::test]
async fn a_cell_that_lost_commits_is_not_moved() {
    use cladefs::cladefsd::control::proto::{
        AllowCellPreCopyRequest, PreCopyCellHandoverRequest, StartCellHandoverRequest,
    };
    let scene = Scene::placed().await;
    scene.loses_commits().await;

    let request = MakePublicRequest { tenant: 0, cell: scene.child };
    let publishing = async move { connect(1).await.make_public(request).await };
    let published = promptly(scene.manager.spawn(publishing)).await.unwrap().unwrap_err();
    assert_eq!(cladefs::cladefsd::control::errno(&published), Some(Errno::EIO), "{published:?}");
    // Neither its live copy nor the cell itself.
    let plan = Some(scene.moving());
    let allowing = AllowCellPreCopyRequest { plan: plan.clone() };
    let allowed = async move { connect(1).await.allow_cell_pre_copy(allowing).await };
    scene.manager.spawn(allowed).await.unwrap().unwrap();
    let copying = PreCopyCellHandoverRequest {
        plan: plan.clone(),
        peer: peer(1).to_string(),
        max_rounds: 4,
        stop_below_bytes: 0,
    };
    let copied = async move { connect(2).await.pre_copy_cell_handover(copying).await };
    let copied = scene.manager.spawn(copied).await.unwrap().unwrap_err();
    assert_eq!(cladefs::cladefsd::control::errno(&copied), Some(Errno::EIO), "{copied:?}");
    let offering = StartCellHandoverRequest { plan };
    let offered = async move { connect(1).await.start_cell_handover(offering).await };
    let refused = scene.manager.spawn(offered).await.unwrap().unwrap_err();
    assert_eq!(refused.code(), tonic::Code::DataLoss, "{refused:?}");
    assert!(scene.has_directory(1).await && !scene.has_directory(2).await);

    // Dropped, it goes, its bucket out of reach still.
    scene.drop_cell().await.unwrap();
    assert!(!scene.has_directory(1).await);
}

/// A host drops its copy of a cell at once, its bucket out of reach: with the commits that the bucket
/// lacks, if the cell is in memory to upload them, or with none such.
#[madsim::test]
async fn a_cell_is_dropped_though_its_bucket_is_out_of_reach() {
    let scene = Scene::kept_in_the_bucket().await;
    let mut vm = scene.vm(1).await;
    vm.write().await;
    promptly(scene.sync()).await.unwrap();
    scene.bucket.hold_writes(Some(post_copy::holds_data));
    vm.write().await;
    let memory = vm.goes();
    madsim::time::sleep(SETTLED).await;
    scene.drop_cell().await.unwrap();
    assert!(!scene.has_directory(1).await);
    scene.bucket.hold_writes(None);
    assert_eq!(scene.vm_elsewhere().await.missing(&memory).await, [2]);
}

/// Nor does one wait for it whose commits it has all: nothing of the cell is lost.
#[madsim::test]
async fn an_uploaded_cell_is_dropped_though_its_bucket_is_out_of_reach() {
    let scene = Scene::kept_in_the_bucket().await;
    let mut vm = scene.vm(1).await;
    vm.write().await;
    promptly(scene.sync()).await.unwrap();
    scene.bucket.hold_writes(Some(|_| true));
    let memory = vm.goes();
    scene.drop_cell().await.unwrap();
    assert!(!scene.has_directory(1).await);
    scene.bucket.hold_writes(None);
    assert_eq!(scene.vm_elsewhere().await.missing(&memory).await, [0; 0]);
}

/// Nor is such a cell said to be in its bucket, once what is left of it is: not until a VM opens it,
/// and so goes on from that, as after a crash of its host.
#[madsim::test]
async fn a_cell_that_lost_commits_is_not_synced_until_a_vm_goes_on_from_it() {
    let scene = Scene::kept_in_the_bucket().await;
    let memory = scene.loses_commits().await;
    let synced = scene.sync();
    madsim::time::sleep(SETTLED).await;
    scene.bucket.hold_writes(None);
    let refused = promptly(synced).await.unwrap_err();
    assert_eq!(cladefs::cladefsd::control::errno(&refused), Some(Errno::EIO), "{refused:?}");
    let vm = scene.vm(1).await;
    assert_eq!(vm.missing(&memory).await, [2]);
    vm.goes();
    promptly(scene.sync()).await.unwrap();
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
    scene.refuses_commits(libc::EIO, async || vm.write().await).await;
    vm.write().await;
    vm.write().await;
    let mut memory = vm.goes();
    let refused = memory.0.len() as u64 - 2;
    madsim::time::sleep(SETTLED).await;
    scene.disk_recovers();
    madsim::time::sleep(SETTLED).await;
    let vm = BlockVm::on(&scene, 1).await;
    assert_eq!(vm.missing(&memory).await, [refused, refused + 1, refused + 2]);
    vm.goes();
    madsim::time::sleep(SETTLED).await;
    memory.0.retain(|&sequence, _| sequence < refused);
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
    scene.refuses_commits(libc::EIO, async || vm.write().await).await;
    vm.write().await;
    madsim::time::sleep(SETTLED).await;
    let next = vm.memory.0.len() as u64 + 1;
    for sync in [false, true] {
        assert_eq!(promptly(vm.commit(sync)).await, Err(Errno::EIO));
    }
    assert_eq!(promptly(vm.guest.read_blocks(4096, 4096)).await, Err(Errno::EIO));
    scene.disk_recovers();
    madsim::time::sleep(SETTLED).await;
    assert_eq!(vm.missing(&vm.memory).await, [0; 0]);
    assert!(vm.lacks(next * 4096, &block_of(1, next)).await, "a commit refused was made");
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
        scene.refuses_commits(libc::EIO, async || vm.write().await).await;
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
    scene.refuses_commits(libc::ENOSPC, async || vm.write().await).await;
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
        madsim::time::sleep(TAKEN_WITHIN).await;
    }
    madsim::time::sleep(SETTLED).await;
    scene.refuses_commits(libc::EIO, async || drop(write(2, 0, 4096).await)).await;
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

/// The disk refuses a cell's uploader for longer than what waits for an upload is patient: that is told
/// so, rather than hang on a disk that may be dead (board 5359), and the uploader goes on. Once the disk
/// works, what the cell was answered for is uploaded, and its next commit too: before, the uploader
/// ended, or the cell failed, and every commit after it, until the cell was opened again.
#[madsim::test]
async fn an_uploader_outlasts_its_disk_and_says_so_meanwhile() {
    let scene = Scene::kept_in_the_bucket().await;
    let (mut vm, open) = (scene.vm(1).await, scene.opening().await);
    vm.write().await;
    promptly(scene.sync()).await.unwrap();
    scene.disk_fails();
    vm.write().await;
    let last = open.committed().unwrap();
    assert_eq!(promptly(open.uploaded(last)).await, Err(Errno::EIO));
    // And at once, now that it is known.
    let asked = madsim::time::Instant::now();
    assert_eq!(promptly(open.uploaded(last)).await, Err(Errno::EIO));
    assert!(asked.elapsed() < TAKEN_WITHIN, "{:?}", asked.elapsed());
    madsim::time::sleep(SETTLED).await;
    scene.disk_recovers();
    madsim::time::sleep(SETTLED).await;
    promptly(open.uploaded(last)).await.unwrap();
    vm.write().await;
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
    scene.refuses_commits(libc::EIO, async || vm.write().await).await;
    let last = vm.memory.0.len() as u64;
    let panics = PanicsAt::on(&scene, "upload::turn");
    let synced = promptly(scene.sync()).await;
    synced.unwrap_err();
    drop(panics);
    scene.disk_recovers();
    madsim::time::sleep(SETTLED).await;
    let read = promptly(vm.guest.read_blocks(last * 4096, 4096)).await;
    assert_eq!(read, Err(Errno::EIO), "the image without a commit it answered for");
    let memory = vm.goes();
    madsim::time::sleep(SETTLED).await;
    assert_eq!(BlockVm::on(&scene, 1).await.missing(&memory).await, [last]);
}

/// The first host's tasks panic at a failpoint, until it is dropped: no other test's do.
struct PanicsAt(&'static str);

impl PanicsAt {
    fn on(scene: &Scene, name: &'static str) -> Self {
        let (simulation, host) = (std::thread::current().id(), scene.host().id());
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

// A disk error that passes doesn't end a cell's uploads, as its framed segments are read for them,
// repacked (the uploader's `gather`) or as they are (board 19948).

/// How long the first try of a read lasts, and not the second, 50 ms after it (the bucket's
/// backoff).
const ONE_TRY: Duration = Duration::from_millis(20);

/// How long an upload may take once the disk works: the longest pause between two tries is 5 s.
const UPLOADED_WITHIN: Duration = Duration::from_secs(60);

/// The next segment that the cell's host uploads is read from its disk, its pages in memory evicted;
/// and, given an `errno`, each call on the cell's segments fails with it from then on, until
/// [`NextUpload::read_at_last`]. Both as the bucket's writer is about to read it, once the uploader
/// gathered what it is made of.
struct NextUpload {
    /// The bytes of pages its host had left in memory, once it came.
    met: Arc<std::sync::Mutex<Option<u64>>>,
    errno: Option<i32>,
    /// One test at a time has the failpoint, which is the process's.
    _alone: std::sync::MutexGuard<'static, ()>,
}

impl NextUpload {
    const AT: &'static str = "writer::upload";
    /// Where the files of its closed segments were when opened, by which a simulated disk fails them:
    /// a segment framed in place is still the file it was while open.
    const FILES: [&'static str; 2] = ["segments", "open-segments"];

    fn of(scene: &Scene, errno: Option<i32>) -> Self {
        static ALONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let alone = ALONE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (simulation, host) = (std::thread::current().id(), scene.host().id());
        let files = Self::FILES.map(|files| scene.directory.join(files));
        let met = Arc::new(std::sync::Mutex::new(None));
        let meets = Arc::clone(&met);
        fail::cfg_callback(Self::AT, move || {
            if std::thread::current().id() != simulation || madsim::plugin::node() != host {
                return;
            }
            let mut met = meets.lock().unwrap();
            if met.is_some() {
                return;
            }
            let daemon = current_daemon().unwrap();
            let pages = daemon.host().local().pages();
            host_fs::may_block(|| pages.write_back_all()).unwrap();
            *met = Some(pages.evict_to(0));
            for files in errno.iter().flat_map(|_| &files) {
                host_fs::faults::fail_disk(host, files, errno.unwrap());
            }
        })
        .unwrap();
        Self { met, errno, _alone: alone }
    }

    /// Returns once it came.
    async fn met(&self) {
        let waiting = madsim::time::Instant::now();
        while self.met.lock().unwrap().is_none() {
            assert!(waiting.elapsed() < UPLOADED_WITHIN, "no segment is uploaded");
            madsim::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(*self.met.lock().unwrap(), Some(0), "pages left in memory");
    }

    /// Has the disk work again `lasts` after the upload came. Until then the bucket, which had
    /// `before` segments, got none if the reads failed, and did if not: so they did fail.
    async fn read_at_last(
        &self,
        scene: &Scene,
        open: &Arc<cladefs::OpenCell>,
        (lasts, before): (Duration, usize),
    ) {
        self.met().await;
        madsim::time::sleep(lasts).await;
        let got = scene.uploaded_segments(open).await.len() - before;
        for files in Self::FILES {
            scene.disk_recovers_at(files);
        }
        assert_eq!(got, usize::from(self.errno.is_none()), "{:?}: segments uploaded", self.errno);
    }
}

impl Drop for NextUpload {
    fn drop(&mut self) {
        fail::remove(Self::AT);
    }
}

impl Vm {
    /// Writes an extent of `len` bytes and commits it: its sequence, or why not.
    async fn try_write(&mut self, len: usize, commit: Commit) -> Result<u64, Errno> {
        let sequence = self.guest.next_sequence().await?;
        let data = cladefs_core::test_data::noise(sequence, len);
        self.guest.write(ExtentId { cell: self.cell, sequence }, 0, &data).await?;
        self.guest.commit(commit).await?;
        self.memory.0.insert(sequence, data[..4096].to_vec());
        Ok(sequence)
    }
}

impl Scene {
    /// A cell of a bucket's, which its manager placed on host 1.
    async fn placed() -> Self {
        use cladefs::cladefsd::control::proto::{CellKind, FsyncLevel};
        let mut scene = Self::without_a_cell().await;
        let making = post_copy::made_cell(&scene.manager, CellKind::Disk, FsyncLevel::Ordered);
        scene.child = making.await;
        scene.directory = scene.directories(1).await.remove(0);
        scene
    }

    /// The plan that moves the cell of [`Self::placed`], which nobody has open, to host 2.
    fn moving(&self) -> cladefs::cladefsd::control::proto::CellHandover {
        post_copy::placing_idle(0x5b, self.child, (10, 12))
    }

    /// A cell with `closed` closed segments that its bucket has none of, moved so to host 2, where
    /// nothing has it open; and what its VM's memory held. The bucket takes no segment until told
    /// to ([`Gate::hold_writes`]), and none of host 1's ever, which is gone.
    async fn moved_with_a_backlog(closed: usize) -> (Self, Memory) {
        let mut scene = Self::placed().await;
        let (mut vm, open) = (scene.vm(1).await, scene.opening().await);
        scene.bucket.hold_writes(Some(post_copy::holds_data));
        for _ in 0..closed {
            vm.write().await;
            assert!(scene.closes_a_segment(&open).await.unwrap());
        }
        drop(open);
        let memory = vm.goes();
        post_copy::moved_by(&scene.manager, &scene.moving(), (1, 2)).await;
        // With its uploads that the bucket holds, which would land once it takes some.
        kill_down(scene.nodes[0].id()).await;
        scene.at = 2;
        scene.directory = scene.directories(2).await.remove(0);
        (scene, memory)
    }

    async fn closes_a_segment(&self, open: &Arc<cladefs::OpenCell>) -> Result<bool, String> {
        let open = Arc::clone(open);
        let closing = async move { open.local().close_now().await };
        self.host().spawn(closing).await.unwrap().map_err(|err| format!("{err:#}"))
    }

    /// The sizes of the segments that the bucket has: the cell's, the only one kept in it.
    async fn uploaded_segments(&self, open: &Arc<cladefs::OpenCell>) -> Vec<u64> {
        let bucket = Arc::clone(open.bucket());
        let listing = async move { bucket_cell::bucket::list(&*bucket, "").await.unwrap() };
        let listed = self.host().spawn(listing).await.unwrap();
        let segments =
            listed.into_iter().filter(|meta| meta.key.contains(bucket_cell::layout::SEGMENTS));
        segments.map(|meta| meta.size).collect()
    }

    /// Once its disk works, the cell's opening `open`, `vm`'s since before the disk failed, uploads
    /// what the VM was answered for, and its next commit.
    async fn goes_on_uploading(&self, mut vm: Vm, open: Arc<cladefs::OpenCell>, met: &str) {
        let last = open.committed().unwrap();
        let waiting = madsim::time::timeout(UPLOADED_WITHIN, open.uploaded(last));
        let uploaded = waiting.await.map_err(|_| "no answer");
        let committing = vm.try_write(4096, Commit::Uploaded);
        let committed = madsim::time::timeout(UPLOADED_WITHIN, committing).await;
        let committed = committed.map_err(|_| "no answer");
        let went_on = uploaded == Ok(Ok(())) && matches!(committed, Ok(Ok(_)));
        if !went_on {
            let again = self.lacks_opened_again(vm, open).await;
            panic!(
                "{met}: the disk works again, but the open cell's uploads ended for good: what it \
                 had: {uploaded:?}; its next commit: {committed:?}; opened again, it lacks {again:?}"
            );
        }
        assert!(Arc::ptr_eq(&open, &self.opening().await), "{met}: the cell was opened again");
        assert_eq!(vm.missing(&vm.memory).await, [0; 0], "{met}");
    }

    /// What the cell lacks of what `vm` was answered for, once it and its opening go and another VM
    /// opens the cell.
    async fn lacks_opened_again(&self, vm: Vm, open: Arc<cladefs::OpenCell>) -> Vec<u64> {
        drop(open);
        let memory = vm.goes();
        madsim::time::sleep(SETTLED).await;
        self.vm(self.at).await.missing(&memory).await
    }

    /// The cell with a backlog of `closed` segments is opened where it moved, and the first read for
    /// its upload fails with `errno`, if given, once. Returns how many objects the backlog went in.
    async fn backlog_read(closed: usize, errno: Option<i32>) -> usize {
        let (scene, memory) = Self::moved_with_a_backlog(closed).await;
        let next = NextUpload::of(&scene, errno);
        scene.bucket.hold_writes(None);
        let mut vm = scene.vm(scene.at).await;
        vm.memory = memory;
        let open = scene.opening().await;
        next.read_at_last(&scene, &open, (ONE_TRY, 0)).await;
        let last = open.committed().unwrap();
        let met = format!("{closed} closed segments, a read failing once with {errno:?}");
        // Counted before the next commit, which goes in an object of its own.
        let counted = match madsim::time::timeout(UPLOADED_WITHIN, open.uploaded(last)).await {
            Ok(Ok(())) => scene.uploaded_segments(&open).await.len(),
            _ => 0,
        };
        scene.goes_on_uploading(vm, open, &met).await;
        counted
    }

    /// Two commits of 128 KiB in one segment, the second freeing what the first wrote if
    /// `overwrites`, as a disk's guest writing a block again does; the first read for its upload
    /// fails with `errno`, if given, once. Returns the size of the object it went in.
    async fn overwritten_read(overwrites: bool, errno: Option<i32>) -> u64 {
        const LEN: usize = 128 << 10;
        let scene = Self::kept_in_the_bucket().await;
        let (mut vm, open) = (scene.vm(1).await, scene.opening().await);
        madsim::time::sleep(SETTLED).await;
        let before = scene.uploaded_segments(&open).await.len();
        let next = NextUpload::of(&scene, errno);
        let first = vm.try_write(LEN, Commit::Ordered).await.unwrap();
        if overwrites {
            vm.guest.free(ExtentId { cell: vm.cell, sequence: first }).await.unwrap();
            vm.memory.0.remove(&first);
        }
        vm.try_write(LEN, Commit::Ordered).await.unwrap();
        next.read_at_last(&scene, &open, (ONE_TRY, before)).await;
        let last = open.committed().unwrap();
        let met = format!("overwritten: {overwrites}, a read failing once with {errno:?}");
        let size = match madsim::time::timeout(UPLOADED_WITHIN, open.uploaded(last)).await {
            Ok(Ok(())) => {
                let sizes = scene.uploaded_segments(&open).await;
                assert_eq!(sizes.len(), before + 1, "{met}: {sizes:?}");
                *sizes.last().unwrap()
            }
            _ => 0,
        };
        scene.goes_on_uploading(vm, open, &met).await;
        size
    }

    /// A segment's first read for its upload, and each after it, fails with `EIO` for `lasts`.
    async fn unreadable_for(lasts: Duration) {
        let scene = Self::kept_in_the_bucket().await;
        let (mut vm, open) = (scene.vm(1).await, scene.opening().await);
        madsim::time::sleep(SETTLED).await;
        let before = scene.uploaded_segments(&open).await.len();
        let next = NextUpload::of(&scene, Some(libc::EIO));
        vm.write().await;
        next.read_at_last(&scene, &open, (lasts, before)).await;
        let met = format!("a segment unreadable for {lasts:?}");
        scene.goes_on_uploading(vm, open, &met).await;
    }
}

/// A host that a cell moves to with three closed segments to upload puts them in one object, repacked.
/// One read of them that fails as it does is tried again, as any other is.
#[madsim::test]
async fn a_backlogs_repacking_outlasts_a_read_that_fails_once() {
    assert_eq!(Scene::backlog_read(3, Some(libc::EIO)).await, 1);
}

/// Its controls: no read fails, and the three go in one object; or the one that fails is of a
/// segment alone, which goes as it is.
#[madsim::test]
async fn a_backlog_is_repacked_from_the_disk() {
    assert_eq!(Scene::backlog_read(3, None).await, 1);
}

#[madsim::test]
async fn a_backlog_of_one_outlasts_a_read_that_fails_once() {
    assert_eq!(Scene::backlog_read(1, Some(libc::EIO)).await, 1);
}

/// A segment that holds mostly what its guest wrote over since is repacked too, on a host that
/// nothing else is wrong with.
#[madsim::test]
async fn an_overwritten_segments_repacking_outlasts_a_read_that_fails_once() {
    Scene::overwritten_read(true, Some(libc::EIO)).await;
}

#[madsim::test]
async fn an_overwritten_segments_repacking_outlasts_a_read_short_of_memory() {
    Scene::overwritten_read(true, Some(libc::ENOMEM)).await;
}

#[madsim::test]
async fn an_overwritten_segments_repacking_outlasts_a_read_short_of_descriptors() {
    Scene::overwritten_read(true, Some(libc::EMFILE)).await;
}

/// Its controls: no read fails, and what was written over is not in the object; or nothing was
/// written over, and the segment goes as it is.
#[madsim::test]
async fn an_overwritten_segment_is_repacked_from_the_disk() {
    let size = Scene::overwritten_read(true, None).await;
    assert!((128 << 10..192 << 10).contains(&size), "{size}");
}

#[madsim::test]
async fn a_whole_segment_is_uploaded_as_it_is() {
    assert!(Scene::overwritten_read(false, None).await >= 256 << 10);
}

#[madsim::test]
async fn a_whole_segment_outlasts_a_read_that_fails_once() {
    assert!(Scene::overwritten_read(false, Some(libc::EIO)).await >= 256 << 10);
}

#[madsim::test]
async fn a_whole_segment_outlasts_a_read_short_of_memory() {
    assert!(Scene::overwritten_read(false, Some(libc::ENOMEM)).await >= 256 << 10);
}

#[madsim::test]
async fn a_whole_segment_outlasts_a_read_short_of_descriptors() {
    assert!(Scene::overwritten_read(false, Some(libc::EMFILE)).await >= 256 << 10);
}

/// Board 19948: a segment can't be read for longer than the bucket's writer tries a read that fails
/// with `EIO`: 20 times more, the last 71.35 s after the first.
#[madsim::test]
async fn an_uploader_outlasts_a_segment_unreadable_for_long() {
    Scene::unreadable_for(Duration::from_secs(75)).await;
}

/// Its controls: for less long, the last with its last try the one that reads it.
#[madsim::test]
async fn an_uploader_outlasts_a_segment_unreadable_for_less_long() {
    Scene::unreadable_for(Duration::from_secs(30)).await;
}

#[madsim::test]
async fn an_uploader_outlasts_a_segment_unreadable_until_its_last_try() {
    Scene::unreadable_for(Duration::from_secs(70)).await;
}

/// A segment that can't be read has what waits for its upload told, once the disk has had its time and
/// not before, and each that asks then; the first once it can be read isn't told of the tries before.
#[madsim::test]
async fn what_waits_for_a_segment_unreadable_for_long_is_told() {
    let scene = Scene::kept_in_the_bucket().await;
    let (mut vm, open) = (scene.vm(1).await, scene.opening().await);
    madsim::time::sleep(SETTLED).await;
    let next = NextUpload::of(&scene, Some(libc::EIO));
    vm.write().await;
    next.met().await;
    let last = open.committed().unwrap();
    let began = madsim::time::Instant::now();
    let told = madsim::time::timeout(Duration::from_secs(120), open.uploaded(last)).await;
    assert_eq!(told.expect("never told"), Err(Errno::EIO));
    assert!(began.elapsed() > Duration::from_secs(60), "told after {:?}", began.elapsed());
    // The longest pause between two tries is 5 s.
    let again = madsim::time::timeout(Duration::from_secs(10), open.uploaded(last)).await;
    assert_eq!(again.expect("not told again"), Err(Errno::EIO));
    for files in NextUpload::FILES {
        scene.disk_recovers_at(files);
    }
    scene.goes_on_uploading(vm, open, "a segment unreadable for long").await;
}

/// A cell's VM goes all the same while a segment of its can't be read, repacked for its upload if it
/// is `overwritten`, for `errno`: and the cell stays in memory with what it was answered for, for the
/// next that opens it, before the disk works again.
async fn a_cell_closes_unread(overwritten: bool, errno: i32) {
    const LEN: usize = 128 << 10;
    let scene = Scene::kept_in_the_bucket().await;
    let (mut vm, open) = (scene.vm(1).await, scene.opening().await);
    madsim::time::sleep(SETTLED).await;
    let next = NextUpload::of(&scene, Some(errno));
    let first = vm.try_write(LEN, Commit::Ordered).await.unwrap();
    if overwritten {
        vm.guest.free(ExtentId { cell: vm.cell, sequence: first }).await.unwrap();
        vm.memory.0.remove(&first);
    }
    vm.try_write(LEN, Commit::Ordered).await.unwrap();
    next.met().await;
    madsim::time::sleep(Duration::from_secs(90)).await;
    let closing = Arc::downgrade(&open);
    drop(open);
    let memory = vm.goes();
    let began = madsim::time::Instant::now();
    while closing.strong_count() > 0 {
        assert!(began.elapsed() < Duration::from_secs(120), "the cell never closes");
        madsim::time::sleep(Duration::from_millis(100)).await;
    }
    madsim::time::sleep(Duration::from_secs(90)).await;
    let next = scene.vm(1).await;
    for files in NextUpload::FILES {
        scene.disk_recovers_at(files);
    }
    assert_eq!(next.missing(&memory).await, [0; 0]);
}

#[madsim::test]
async fn a_cell_closes_with_a_segment_unreadable_for_good() {
    a_cell_closes_unread(false, libc::EIO).await;
}

#[madsim::test]
async fn a_cell_closes_with_a_segment_it_repacks_unreadable_for_good() {
    a_cell_closes_unread(true, libc::EIO).await;
}

#[madsim::test]
async fn a_cell_closes_with_its_host_short_of_memory_for_good() {
    a_cell_closes_unread(true, libc::ENOMEM).await;
}

/// A segment that can't be read fails the waits for what it holds up alone: an earlier one's commit,
/// which the bucket is slow to take, is waited for on.
#[madsim::test]
async fn an_earlier_commit_waits_on_past_an_unreadable_segment() {
    let scene = Scene::kept_in_the_bucket().await;
    let (mut vm, open) = (scene.vm(1).await, scene.opening().await);
    madsim::time::sleep(SETTLED).await;
    // The first is read, and its `PUT` tried until the bucket is back.
    scene.bucket.set(Odds { fail_before: 1.0, ..Odds::NONE });
    vm.write().await;
    let first = open.committed().unwrap();
    assert!(scene.closes_a_segment(&open).await.unwrap());
    madsim::time::sleep(SETTLED).await;
    let next = NextUpload::of(&scene, Some(libc::EIO));
    vm.write().await;
    let second = open.committed().unwrap();
    next.met().await;
    let earlier = madsim::time::timeout(Duration::from_secs(150), open.uploaded(first));
    let later = madsim::time::timeout(Duration::from_secs(150), open.uploaded(second));
    let (earlier, later) = futures::future::join(earlier, later).await;
    assert_eq!(later.expect("never told"), Err(Errno::EIO));
    assert!(earlier.is_err(), "told of another's segment: {earlier:?}");
    scene.bucket.set(Odds::NONE);
    let earlier = madsim::time::timeout(UPLOADED_WITHIN, open.uploaded(first)).await;
    assert_eq!(earlier.expect("held up by a later one"), Ok(()));
    for files in NextUpload::FILES {
        scene.disk_recovers_at(files);
    }
    scene.goes_on_uploading(vm, open, "an unreadable segment after one in flight").await;
}

/// A `Wal` cell's commit while its disk can't read what it is to upload, its backup peer gone unless
/// `has_peer`.
async fn a_wal_commit_with_a_segment_unreadable(has_peer: bool) -> Result<(), Errno> {
    let mut scene = Scene::without_a_cell().await;
    let level = cladefs::cladefsd::control::proto::FsyncLevel::Wal;
    let kind = cladefs::cladefsd::control::proto::CellKind::Disk;
    scene.child = super::post_copy::made_cell(&scene.manager, kind, level).await;
    scene.directory = scene.directories(1).await.remove(0);
    let (mut vm, open) = (scene.vm(1).await, scene.opening().await);
    vm.try_write(4096, Commit::Ordered).await.unwrap();
    if !has_peer {
        kill_down(scene.nodes[1].id()).await;
        // By the bucket alone from here on.
        let without = madsim::time::timeout(UPLOADED_WITHIN, vm.try_write(4096, Commit::Ordered));
        without.await.expect("a commit waits for a peer that is gone").unwrap();
    }
    madsim::time::sleep(SETTLED).await;
    assert!(open.waits_for_wal());
    let next = NextUpload::of(&scene, Some(libc::EIO));
    // Something to upload, whether or not the next commit asks for it.
    let first = vm.try_write(4096, Commit::Ordered);
    let first = madsim::time::timeout(Duration::from_secs(150), first).await.expect("never told");
    let committed = match first {
        Ok(_) => {
            // Refused if the uploader, closing one by itself meanwhile, met the disk first.
            let _ = scene.closes_a_segment(&open).await;
            next.met().await;
            madsim::time::sleep(Duration::from_secs(90)).await;
            let again = vm.try_write(4096, Commit::Ordered);
            madsim::time::timeout(Duration::from_secs(150), again).await.expect("never told")
        }
        refused => refused,
    };
    next.met().await;
    for files in NextUpload::FILES {
        scene.disk_recovers_at(files);
    }
    scene.goes_on_uploading(vm, open, "a Wal cell's segment unreadable for long").await;
    committed.map(drop)
}

/// With no backup peer it waits for the bucket, and is told.
#[madsim::test]
async fn a_wal_commit_with_no_peer_is_told_of_an_unreadable_segment() {
    assert_eq!(a_wal_commit_with_a_segment_unreadable(false).await, Err(Errno::EIO));
}

/// Its control: a backup peer has it, whatever the disk reads.
#[madsim::test]
async fn a_wal_commit_with_a_peer_needs_no_segment_read() {
    assert_eq!(a_wal_commit_with_a_segment_unreadable(true).await, Ok(()));
}

/// Nor does it wait without end for a segment that the disk fails to frame, which no upload is tried
/// of.
#[madsim::test]
async fn a_wal_commit_with_no_peer_is_told_of_a_segment_that_cannot_be_framed() {
    let mut scene = Scene::without_a_cell().await;
    let level = cladefs::cladefsd::control::proto::FsyncLevel::Wal;
    let kind = cladefs::cladefsd::control::proto::CellKind::Disk;
    scene.child = super::post_copy::made_cell(&scene.manager, kind, level).await;
    scene.directory = scene.directories(1).await.remove(0);
    let (mut vm, open) = (scene.vm(1).await, scene.opening().await);
    vm.try_write(4096, Commit::Ordered).await.unwrap();
    kill_down(scene.nodes[1].id()).await;
    // By the bucket alone from here on.
    let without = madsim::time::timeout(UPLOADED_WITHIN, vm.try_write(4096, Commit::Ordered));
    without.await.expect("a commit waits for a peer that is gone").unwrap();
    madsim::time::sleep(SETTLED).await;
    scene.disk_fails_at("segments");
    let told = vm.try_write(4096, Commit::Ordered);
    let told = madsim::time::timeout(Duration::from_secs(150), told).await;
    assert_eq!(told.expect("never told"), Err(Errno::EIO));
    scene.disk_recovers_at("segments");
    // What waits is told of the disk until the uploader's next try finds it working.
    madsim::time::sleep(SETTLED).await;
    scene.goes_on_uploading(vm, open, "a Wal cell's segment not framed for long").await;
}

/// A commit past its lag, its disk under pressure, waits for uploads: told of a segment that can't be
/// read for long both as it asks whether it is, as a guest's on the commit virtqueue does first, and
/// as it waits.
#[madsim::test]
async fn a_commit_past_its_lag_is_told_of_an_unreadable_segment() {
    let scene = Scene::kept_in_the_bucket().await;
    let (mut vm, open) = (scene.vm(1).await, scene.opening().await);
    madsim::time::sleep(SETTLED).await;
    let next = NextUpload::of(&scene, Some(libc::EIO));
    vm.write().await;
    next.met().await;
    // Less than the cell holds, and enough for some headroom, which pressure is being short of.
    scene.cap_disk(Some(8 << 10)).await;
    let pressed = madsim::time::Instant::now();
    while open.is_within_lag() == Ok(true) {
        assert!(pressed.elapsed() < PROMPT, "no pressure on the disk");
        madsim::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(open.is_within_lag(), Ok(false), "told before the disk had its time");
    madsim::time::sleep(Duration::from_secs(90)).await;
    assert_eq!(open.is_within_lag(), Err(Errno::EIO));
    assert_eq!(promptly(open.within_lag()).await, Err(Errno::EIO));
    scene.cap_disk(None).await;
    for files in NextUpload::FILES {
        scene.disk_recovers_at(files);
    }
    scene.goes_on_uploading(vm, open, "a commit past its lag").await;
}

/// A version made to keep it alone (`keep_last`) whose upload can't be read for long fails, and is
/// uploaded once the disk works: the one before it is gone then, for who read it here meanwhile too.
#[madsim::test]
async fn a_version_dropped_by_one_that_failed_is_not_read_from_memory() {
    use cladefs::cladefsd::control::proto::{MakeVersionRequest, ReadVersionRequest};
    let scene = Scene::kept_in_the_bucket().await;
    let (mut vm, cell) = (BlockVm::on(&scene, 1).await, scene.child);
    let open = scene.opening().await;
    let version = |keep_last| {
        let request = MakeVersionRequest { tenant: 0, cell, keep_last };
        let making = async move { connect(1).await.make_version(request).await };
        let made = scene.manager.spawn(making);
        async move { made.await.unwrap().map(|made| made.into_inner().version) }
    };
    let read = |version| {
        let request = ReadVersionRequest { tenant: 0, cell, version, offset: 4096, len: 4096 };
        let reading = async move { connect(1).await.read_version(request).await.map(drop) };
        let read = scene.manager.spawn(reading);
        async move { read.await.unwrap() }
    };
    vm.write().await;
    let first = version(0).await.unwrap();
    read(first).await.unwrap();

    let next = NextUpload::of(&scene, Some(libc::EIO));
    vm.write().await;
    let failed = version(1).await.unwrap_err();
    assert_eq!(cladefs::cladefsd::control::errno(&failed), Some(Errno::EIO), "{failed:?}");
    next.met().await;
    read(first).await.unwrap();
    for files in NextUpload::FILES {
        scene.disk_recovers_at(files);
    }
    let last = open.committed().unwrap();
    let uploaded = madsim::time::timeout(UPLOADED_WITHIN, open.uploaded(last)).await;
    assert_eq!(uploaded.expect("never uploaded"), Ok(()));
    let gone = read(first).await;
    assert!(gone.is_err(), "a version that the cell's head dropped is read");
}
