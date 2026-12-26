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
}

impl Scene {
    /// With an ephemeral cell.
    async fn new() -> Self {
        let mut scene = Self::without_a_cell().await;
        (_, scene.child) = fork_ephemeral(&scene.nodes[0], &scene.manager).await.unwrap();
        scene
    }

    /// With a cell kept in the bucket.
    async fn kept_in_the_bucket() -> Self {
        let mut scene = Self::without_a_cell().await;
        let making = async move {
            let guest = guest().await;
            let cell = guest.open_new(0, 64 << 20).await.unwrap();
            guest.close();
            cell
        };
        scene.child = scene.nodes[0].spawn(making).await.unwrap();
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
        Self { bucket: bucket_faults, nodes, roots, manager, child: 0 }
    }

    fn cell(&self) -> cladefs::CellId {
        cladefs::CellId { tenant: 0, id: self.child }
    }

    /// The cell's directory on host `host` (from 1).
    fn directory(&self, host: usize) -> PathBuf {
        self.roots[host - 1]
            .join("cells")
            .join(base32_id::Padded(0).to_string())
            .join(base32_id::Padded(self.child).to_string())
    }

    async fn has_directory(&self, host: usize) -> bool {
        let directory = self.directory(host);
        self.nodes[host - 1]
            .spawn(async move { host_fs::may_block(|| host_fs::exists(&directory).unwrap()) })
            .await
            .unwrap()
    }

    /// The first host's disk fails every call on `name` in the cell's directory, until
    /// [`Self::disk_recovers_at`].
    fn disk_fails_at(&self, name: &str) {
        host_fs::faults::kill_disk(self.nodes[0].id(), &self.directory(1).join(name));
    }

    fn disk_recovers_at(&self, name: &str) {
        host_fs::faults::revive_disk(self.nodes[0].id(), &self.directory(1).join(name));
    }

    /// The first host's disk fails every call on the logs of the cell, which its flushes write,
    /// until [`Self::disk_recovers`]: what else it holds reads.
    fn disk_fails(&self) {
        self.disk_fails_at("logs");
    }

    fn disk_recovers(&self) {
        self.disk_recovers_at("logs");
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
