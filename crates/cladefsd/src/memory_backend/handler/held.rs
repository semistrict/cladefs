// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The batch of an `F_DISK`'s commits its cell refused, which the commit worker holds on to, and
//! what is lost once it can't (board 19855).
//!
//! A guest is answered for an `Ordered` commit once its pages are copied and queued, before the
//! cell has them. From then on nothing but the cell's end may lose it: refused by a disk in trouble,
//! its batch stays in flight ([`Held`]) and is tried again, by the pool's threads but on none of
//! their time in between, until the disk takes it, the VM there or gone. It goes on from the change
//! that failed ([`Made`]), so that the parts staged before it stay as they are. Past a blip nothing
//! more is queued behind it ([`FlushState::has_room`]): what a guest asks for waits.
//!
//! Given up, as the cell is deleted or failed for good, the commits are lost, which the cell's host
//! is told ([`FlushTarget::lose_commits`]), so that nobody takes the state left for the cell's.

use super::*;
use crate::refused::{Refusals, commit_errno};

/// What a queue's commits go to.
pub(super) trait FlushTarget: Clone + Send + Sync + 'static {
    /// It refused a batch of `bytes` for `err`, `refusals` being the batch's: when to try it again.
    /// With its cell `closing`, as the VM is gone or hung up its disk, what waits for the cell is
    /// told once it is stuck. Fails if the batch is to be given up.
    fn refused(
        &self,
        _refusals: &mut Refusals,
        err: &anyhow::Error,
        _bytes: u64,
        _closing: bool,
    ) -> Result<Again, Errno> {
        Err(commit_errno(err))
    }

    /// Its cell is closing, and its commits queued behind another disk's batch, whose cell refuses
    /// it for `errno`: what waits for the cell is told.
    fn waits_behind(&self, _errno: Errno) {}

    /// Takes what no commit holds yet out of the image.
    fn roll_back(&self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Commits the guest was answered for never reach it.
    fn lose_commits(&self) {}
}

impl FlushTarget for () {}

impl FlushTarget for CellBlocks {
    fn refused(
        &self,
        refusals: &mut Refusals,
        err: &anyhow::Error,
        bytes: u64,
        closing: bool,
    ) -> Result<Again, Errno> {
        // A version takes no commits.
        let cell = self.cell().live_cell().ok_or_else(|| commit_errno(err))?;
        // cladefs: outside the simulation: a thread of the flush pool's blocks, as the flush did that
        // was refused.
        let refused = futures::executor::block_on(refusals.refused(err, self, cell, bytes))?;
        let after = cell
            .tries_again_after(refusals.tries(), refused.errno, closing)
            .ok_or(refused.errno)?;
        // Whether or not uploads are to make room: a guest's commit waits, and is told of nothing.
        Ok(Again { after, errno: refused.errno, is_stuck: refusals.tries().are_stuck() })
    }

    fn waits_behind(&self, errno: Errno) {
        if let Some(cell) = self.cell().live_cell() {
            cell.close_waits_for(errno);
        }
    }

    fn roll_back(&self) -> anyhow::Result<()> {
        self.abort_staged()
    }

    fn lose_commits(&self) {
        if let Some(cell) = self.cell().live_cell() {
            cell.lose_unmade_commits();
        }
    }
}

/// When to try a batch again that was refused.
pub(super) struct Again {
    pub(super) after: Duration,
    /// Why it was refused.
    pub(super) errno: Errno,
    /// Whether nothing is to be queued behind it meanwhile.
    pub(super) is_stuck: bool,
}

/// How much of a batch its image has, which a try that failed leaves there, and the next goes on
/// from.
#[derive(Default)]
pub(super) struct Made {
    /// Its changes made, in their order, which is the batch's alone to say.
    changes: usize,
    /// Whether they are all of them.
    all: bool,
}

impl Made {
    /// Makes the changes left of those `make` goes through.
    pub(super) fn rest(
        &mut self,
        make: impl FnOnce(&mut Changes<'_>) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if !self.all {
            make(&mut Changes { made: &mut self.changes, at: 0 })?;
            self.all = true;
        }
        Ok(())
    }
}

/// A batch's changes, as a try goes through them.
pub(super) struct Changes<'a> {
    made: &'a mut usize,
    at: usize,
}

impl Changes<'_> {
    /// The next one, which `make` makes, unless a try before did.
    pub(super) fn next(&mut self, make: impl FnOnce() -> anyhow::Result<()>) -> anyhow::Result<()> {
        if self.at == *self.made {
            make()?;
            *self.made += 1;
        }
        self.at += 1;
        Ok(())
    }
}

/// A batch its cell refused, in flight until it is tried again.
pub(super) struct Held<B> {
    pub(super) batch: Vec<QueuedCommit<B>>,
    /// Of each of its commits, when it was queued, its sequence, and whether its guest waits for it.
    pub(super) meta: Vec<(Instant, u64, bool)>,
    pub(super) made: Made,
    pub(super) refusals: Refusals,
    pub(super) again_at: Instant,
}

impl<B> QueuedCommit<B> {
    /// Whether the guest was answered for it, and it is all of a commit: lost, if it is dropped.
    /// An `urgent` one's guest waits.
    fn is_answered(&self, urgent: bool) -> bool {
        self.flush && !urgent
    }

    /// Whether it is a part of a commit, whose end is yet to come.
    fn is_part(&self) -> bool {
        !self.flush && !self.abort_staged
    }

    /// Makes it the rollback of the parts staged before it.
    pub(super) fn abort(&mut self) {
        self.discards.clear();
        self.slices.clear();
        self.abort_staged = true;
    }
}

impl<B> FlushState<B> {
    /// Whether a commit of `len` bytes may be queued, or is to wait.
    pub(super) fn has_room(&self, len: usize) -> bool {
        (self.stuck.is_none()
            && self.queued_bytes.saturating_add(self.in_flight_bytes).saturating_add(len)
                <= MAX_QUEUED_DISK_COMMIT_BYTES
            && self.queue.len() < MAX_QUEUED_DISK_COMMITS)
            || self.is_idle()
    }

    /// Whether nothing is queued, nor in flight.
    pub(super) fn is_idle(&self) -> bool {
        self.queue.is_empty() && self.in_flight.is_none()
    }

    /// Whether the VM is gone, and nothing more is queued.
    pub(super) fn is_closing(&self) -> bool {
        self.closed || self.gone
    }

    /// Whether the cell of `disk` closes once its commits are made: the VM gone, or hanging it up.
    pub(super) fn closes(&self, disk: u64) -> bool {
        self.is_closing() || self.hung_up.contains(&disk)
    }

    /// Whether `batch`, `disk`'s, is the parts of a commit whose end is not to come: rolled back
    /// already, but for what is in hand, or its VM gone.
    pub(super) fn has_no_end(&self, disk: u64, batch: &[QueuedCommit<B>]) -> bool {
        batch.last().is_some_and(QueuedCommit::is_part)
            && match self.queue.iter().find(|(next, ..)| next.disk_id == disk) {
                Some((next, ..)) => next.abort_staged,
                None => self.is_closing(),
            }
    }

    /// The batch in flight was refused: it is tried again at `held.again_at`, nothing being queued
    /// behind it meanwhile if that `is_stuck`.
    pub(super) fn hold(&mut self, memory: &Arc<DiskCommitMemory>, held: Held<B>, is_stuck: bool) {
        self.held = Some(held);
        match is_stuck {
            true => _ = self.stuck.get_or_insert_with(|| StuckQueue::on(memory)),
            false => self.stuck = None,
        }
        self.worker_active = false;
    }

    /// Nothing is in flight any more.
    pub(super) fn clear_in_flight(&mut self) {
        self.stuck = None;
        self.in_flight = None;
        self.in_flight_flushes = false;
        self.in_flight_bytes = 0;
        self.in_flight_ranges.clear();
        self.in_flight_discard_ops.clear();
    }

    pub(super) fn recycle(&mut self, memory: &DiskCommitMemory, bytes: CommitBuf) {
        recycle_buf_locked(&mut self.buf_pool, &mut self.buf_pool_cap, memory, bytes);
    }
}

impl<B: FlushTarget> FlushState<B> {
    /// The disks but `refused`, whose batch is stuck, that have commits queued behind it and are to
    /// close: to be told so, the state let go of ([`FlushTarget::waits_behind`]).
    pub(super) fn closing_behind(&self, refused: u64) -> Vec<B> {
        let mut seen = BTreeSet::from([refused]);
        (self.queue.iter().map(|(commit, ..)| commit))
            .filter(|commit| self.closes(commit.disk_id) && seen.insert(commit.disk_id))
            .map(|commit| commit.blocks.clone())
            .collect()
    }

    /// Fails `disk` for good, for `error`, with `batch` of its commits in flight, each with whether
    /// its guest waits for it. They and those queued are dropped, and lost, if the guest was
    /// answered for any.
    pub(super) fn fail_disk(
        &mut self,
        memory: &DiskCommitMemory,
        disk: u64,
        batch: impl IntoIterator<Item = (QueuedCommit<B>, bool)>,
        error: String,
    ) {
        self.clear_in_flight();
        self.failed_disks.insert(disk);
        self.reject_new_enqueues.insert(disk);
        self.unflushed_group.remove(&disk);
        self.cached_pending_discards.remove(&disk);
        self.outcomes.entry(disk).or_default().error.get_or_insert(error);
        let mut dropped: Vec<_> = batch.into_iter().collect();
        for (item, queued_at, seq, urgent) in std::mem::take(&mut self.queue) {
            if item.disk_id == disk {
                self.queued_bytes = self.queued_bytes.saturating_sub(item.bytes.len());
                self.urgent_queued = self.urgent_queued.saturating_sub(usize::from(urgent));
                dropped.push((item, urgent));
            } else {
                self.queue.push_back((item, queued_at, seq, urgent));
            }
        }
        lose_answered(&dropped);
        for (item, _) in dropped {
            self.recycle(memory, item.bytes);
        }
    }

    /// The flush of `batch`, its commits each with whether its guest waits for it, panicked:
    /// whether the cell has them is not known, nor is anything flushed any more.
    pub(super) fn panicked(&mut self, batch: impl IntoIterator<Item = (QueuedCommit<B>, bool)>) {
        self.panicked = true;
        self.worker_active = false;
        self.clear_in_flight();
        let mut dropped: Vec<_> = batch.into_iter().collect();
        dropped.extend(self.queue.drain(..).map(|(item, _, _, urgent)| (item, urgent)));
        self.queued_bytes = 0;
        self.urgent_queued = 0;
        self.unflushed_group.clear();
        self.cached_pending_discards.clear();
        lose_answered(&dropped);
    }
}

/// Has the cells of the commits `dropped`, each with whether its guest waits for it, lose those
/// their guest was answered for.
fn lose_answered<B: FlushTarget>(dropped: &[(QueuedCommit<B>, bool)]) {
    let mut lost = BTreeSet::new();
    for (item, urgent) in dropped {
        if item.is_answered(*urgent) && lost.insert(item.disk_id) {
            item.blocks.lose_commits();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a cell in trouble does with a batch it refused.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Cell {
        /// Has it tried again, for ever.
        Stuck,
        Takes,
        /// Never takes it.
        Failed,
        /// The flush panics.
        Panics,
    }

    #[derive(Clone)]
    struct Target {
        cell: Arc<Mutex<Cell>>,
        lost: Arc<AtomicBool>,
        behind: Arc<Mutex<Option<Errno>>>,
    }

    impl FlushTarget for Target {
        fn refused(
            &self,
            _: &mut Refusals,
            err: &anyhow::Error,
            _: u64,
            _: bool,
        ) -> Result<Again, Errno> {
            match *self.cell.lock().unwrap() {
                Cell::Failed => Err(commit_errno(err)),
                _ => {
                    Ok(Again { after: Duration::from_millis(1), errno: Errno::EIO, is_stuck: true })
                }
            }
        }

        fn waits_behind(&self, errno: Errno) {
            *self.behind.lock().unwrap() = Some(errno);
        }

        fn lose_commits(&self) {
            self.lost.store(true, Ordering::Release);
        }
    }

    impl Target {
        fn commit(&self, flush: bool) -> QueuedCommit<Self> {
            QueuedCommit {
                disk_id: 1,
                blocks: self.clone(),
                discards: Vec::new(),
                slices: vec![(0, 4096)],
                bytes: vec![1; 4096].into(),
                flush,
                abort_staged: false,
            }
        }
    }

    type Worker = CommitWorker<(), (), Target>;

    /// A worker whose flushes go as `cell` says, but a rollback, which always does. How many of
    /// each it made are counted.
    fn worker(cell: Cell) -> (Worker, Target, Arc<[AtomicU64; 2]>) {
        let cell = Arc::new(Mutex::new(cell));
        let target = Target { cell, lost: Arc::default(), behind: Arc::default() };
        let made = Arc::new([AtomicU64::new(0), AtomicU64::new(0)]);
        let (cell, count) = (target.cell.clone(), made.clone());
        let flush = move |_: &mut Vec<u8>, batch: &[QueuedCommit<Target>], _: &mut Made| {
            let aborts = batch[0].abort_staged;
            let cell = *cell.lock().unwrap();
            assert_ne!(cell, Cell::Panics, "as asked");
            if cell != Cell::Takes && !aborts {
                return Err(Errno::EIO.into());
            }
            count[usize::from(aborts)].fetch_add(batch.len() as u64, Ordering::Relaxed);
            Ok(DiskStats::default())
        };
        let worker =
            CommitWorker::spawn_with_handlers_window(|_, ()| ((), vec![]), flush, Duration::ZERO);
        (worker.unwrap(), target, made)
    }

    fn until(worker: &Worker, holds: impl Fn(&FlushState<Target>) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !holds(&worker.flush.state.lock().unwrap()) {
            assert!(Instant::now() < deadline, "the worker never got there");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Past a blip nothing is queued behind a batch refused, not as it is being tried again either;
    /// a worker let go meanwhile makes it before it is gone.
    #[test]
    fn a_batch_refused_holds_back_others_and_outlives_its_vm() {
        let (worker, target, made) = worker(Cell::Stuck);
        assert!(worker.enqueue(target.commit(true)).unwrap());
        until(&worker, |s| s.stuck.is_some());
        for _ in 0..200 {
            let queued = worker.flush.try_enqueue_bounded(target.commit(true), false).unwrap();
            assert!(matches!(queued, TryEnqueue::QueueFull(_)));
            std::thread::sleep(Duration::from_micros(100));
        }
        let shared = worker.flush_shared();
        let gone = std::thread::spawn(move || drop(worker));
        while !shared.state.lock().unwrap().closed {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(50));
        assert!(!gone.is_finished(), "let go of a commit answered for");
        *target.cell.lock().unwrap() = Cell::Takes;
        gone.join().unwrap();
        assert_eq!(made[0].load(Ordering::Relaxed), 1);
        assert!(!target.lost.load(Ordering::Acquire));
    }

    /// A disk hung up whose commits are behind another's batch, refused, is told so, as its cell
    /// can't close; one its VM goes on with isn't.
    #[test]
    fn a_disk_hung_up_behind_one_in_trouble_is_told_so() {
        let (worker, target, _) = worker(Cell::Stuck);
        assert!(worker.enqueue(target.commit(true)).unwrap());
        let others = [2, 3].map(|disk_id| {
            let other = Target { behind: Arc::default(), ..target.clone() };
            assert!(worker.enqueue(QueuedCommit { disk_id, ..other.commit(true) }).unwrap());
            other
        });
        let hanging_up = worker.flush_shared().hangs_up(2);
        let deadline = Instant::now() + Duration::from_secs(20);
        while others[0].behind.lock().unwrap().is_none() {
            assert!(Instant::now() < deadline, "never told");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(*others[0].behind.lock().unwrap(), Some(Errno::EIO));
        assert_eq!(*others[1].behind.lock().unwrap(), None);
        *target.cell.lock().unwrap() = Cell::Takes;
        until(&worker, FlushState::is_idle);
        drop(hanging_up);
    }

    /// The commits stuck behind a disk in trouble may take up the daemon's budget of them: another
    /// VM's are made all the same, one at a time.
    #[test]
    fn a_disk_in_trouble_keeps_no_other_vm_from_committing() {
        const LEN: usize = 1 << 20;
        let memory = DiskCommitMemory::new(Arc::new(block_device::MemoryTracker::new()));
        memory.govern(LEN as u64, LEN as u64, 0);
        let vm = |memory: &Arc<DiskCommitMemory>| {
            FlushShared::<()>::new(memory.clone(), Arc::new(Bell::new().unwrap()))
        };
        let (in_trouble, other) = (vm(&memory), vm(&memory));
        let held = in_trouble.try_take_buf(LEN).unwrap();
        assert!(other.try_take_buf(LEN).is_none(), "past the budget, and no disk in trouble");
        in_trouble.state.lock().unwrap().stuck = Some(StuckQueue::on(&memory));
        // Of its threads', copying at the same time, one.
        for recycled in [true, false] {
            let its = other.try_take_buf(LEN).expect("another VM's disk holds it up");
            assert!(other.try_take_buf(LEN).is_none(), "one at a time");
            assert!(other.try_reserve(LEN).is_none(), "one at a time");
            match recycled {
                true => other.recycle_buf(its),
                false => drop(its),
            }
        }
        drop(other.try_reserve(LEN).expect("let go of"));
        in_trouble.state.lock().unwrap().clear_in_flight();
        assert!(other.try_take_buf(LEN).is_none(), "no disk in trouble any more");
        drop(held);
    }

    /// Given up, or its flush panicking, a commit is lost if its guest was answered for it, in
    /// flight or queued behind one whose guest waits; no part of one whose end never came is.
    #[test]
    fn only_commits_answered_for_are_lost() {
        for ends in [Cell::Failed, Cell::Panics] {
            for (urgent, flush, behind, is_lost) in [
                (false, true, false, true),
                (true, true, false, false),
                (true, true, true, true),
                (false, false, false, false),
            ] {
                let (worker, target, _) = worker(ends);
                {
                    // Held back until all is queued.
                    let mut s = worker.flush.state.lock().unwrap();
                    s.worker_active = true;
                }
                let queue = |urgent, flush| {
                    let queued = worker.flush.try_enqueue_bounded(target.commit(flush), urgent);
                    assert!(matches!(queued, Ok(TryEnqueue::Enqueued(_))));
                };
                queue(urgent, flush);
                if behind {
                    queue(false, true);
                }
                worker.flush.state.lock().unwrap().worker_active = false;
                worker.flush.notify_pool();
                until(&worker, |s| s.panicked || s.failed_disks.contains(&1));
                assert_eq!(
                    target.lost.load(Ordering::Acquire),
                    is_lost,
                    "{ends:?}, its guest waiting: {urgent}, whole: {flush}, one behind: {behind}"
                );
            }
        }
    }

    /// Parts of a commit whose VM went before its end needn't wait for the disk: they are rolled
    /// back.
    #[test]
    fn parts_without_an_end_do_not_wait_for_the_disk() {
        let (worker, target, made) = worker(Cell::Stuck);
        assert!(worker.enqueue(target.commit(false)).unwrap());
        until(&worker, |s| s.stuck.is_some());
        drop(worker);
        assert_eq!(made[0].load(Ordering::Relaxed), 0);
        assert_eq!(made[1].load(Ordering::Relaxed), 1);
        assert!(!target.lost.load(Ordering::Acquire));
    }
}
