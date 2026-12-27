// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What relocates for a cell (doc-27): the cell's writer asks the block device over it to empty the
//! extents of its sparse segments (`local_cell::Relocation`), as only the block device knows which
//! of their blocks are live, and a [`Relocator`] of whoever opened the block device has it do so
//! ([`BlockDevice`]'s module docs, Relocating): it reads what that takes beside whatever its user
//! does with the block device, and has what is live written again between its flushes.
//!
//! What was relocated is freed at once, and the frees committed, unless something keeps it from that:
//! a reader has extents pinned, or the cell refuses the commit, behind in framing. Its cell is not at
//! rest until they are, and nothing else would see to it if the block device's user writes no more.
//! So the relocator tries again for as long as any are owed ([`BlockDevice::owes_frees`]).
//!
//! A block device whose extents a guest's window maps may not free them until the window maps what
//! replaced them. Its user does that ([`Relocator::start_with`], [`relocate`], [`free_dying`]):
//! `cladefsd`'s `BLOCK_ATTACH` images and DAX disks.

use anyhow::{Context as _, Error};
use block_device::{BlockDevice, Relocated, Relocating, Unflushed};
use cladefs_core::OpenCell;
use local_cell::Relocations;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::{oneshot, watch};

/// How long it waits for a block device's user to flush what changed before it tries again, and how
/// often it does before it leaves the rest for the cell's next round.
const BUSY: (Duration, u32) = (Duration::from_millis(20), 50);

/// The longest a relocation's writes, or its frees, are held up for as BUGGIFY says: as long as a disk
/// may take to begin refusing them, or to stop.
const HOLD: Duration = Duration::from_secs(2);

/// The longest it leaves the frees an earlier relocation owes before it tries them again, doubling
/// from [`BUSY`]'s.
const OWED_AGAIN: Duration = Duration::from_secs(1);

/// What a [`Relocator`] has done between the commits of its block device's user.
pub enum Job {
    /// Has the block device empty this, and frees what is dying.
    Relocate(Relocating),
    /// Frees what is dying, which the last relocation could not.
    Free,
}

/// A task that relocates for a cell over a block device, until stopped or dropped: declared before
/// the block device in what holds both.
pub struct Relocator {
    stop: watch::Sender<bool>,
    /// Done once the task holds nothing of the block device any more.
    ended: Mutex<Option<oneshot::Receiver<()>>>,
}

/// Whether a [`Relocator`] is to stop.
#[derive(Clone)]
pub struct Stopping(watch::Receiver<bool>);

impl Stopping {
    /// Resolves once it is. May be dropped, and awaited again.
    pub async fn stopped(&mut self) {
        // An error is its sender dropped: the relocator.
        let _ = self.0.wait_for(|stop| *stop).await;
    }
}

impl Relocator {
    /// Relocates for `cell` over `blocks`, the block device it is written through, whose dying
    /// extents may be freed whenever nothing pins them, doing with what its user has not flushed as
    /// `unflushed` says.
    pub fn start(
        cell: &OpenCell,
        blocks: &Arc<BlockDevice>,
        unflushed: Unflushed,
    ) -> Result<Self, Error> {
        Self::start_with(cell, blocks, move |blocks, job, _| async move {
            let free = free_dying(&blocks);
            relocate(&blocks, job, unflushed, free).await
        })
    }

    /// As [`Relocator::start`], but that `run` does the jobs it is given ([`relocate`]); or answers
    /// none, which leaves what was to be relocated for the cell's next round. The relocator stops
    /// only once it returns, soon after it is told to.
    ///
    /// No commit but the block device's own falls in with what `run` does
    /// ([`OpenCell::hold_relocations`]).
    pub fn start_with<F, E>(
        cell: &OpenCell,
        blocks: &Arc<BlockDevice>,
        run: F,
    ) -> Result<Self, Error>
    where
        F: Fn(Arc<BlockDevice>, Job, Stopping) -> E + Send + Sync + 'static,
        E: Future<Output = Result<Option<Relocated>, Error>> + Send,
    {
        let runtime = cladefs_core::bucket::bucket_runtime_on(&cell.host)
            .context("the runtime to relocate on")?;
        let (stop, stopping) = watch::channel(false);
        let (ending, ended) = oneshot::channel();
        let (requests, blocks) = (cell.relocations(), Arc::downgrade(blocks));
        let run = Run { turn: cell.relocating(), run, stopping: Stopping(stopping) };
        runtime.spawn(async move {
            run.serve(requests, &blocks).await;
            drop(ending);
        });
        Ok(Self { stop, ended: Mutex::new(Some(ended)) })
    }

    /// Stops it, and waits until it holds nothing of the block device any more, which may be closed
    /// then: for a relocation's commit under way, but for no read of one, which may wait for the
    /// bucket.
    pub async fn stop(&self) {
        if let Some(ended) = self.stopping() {
            // Dropped, never sent: it ended.
            let _ = ended.await;
        }
    }

    /// [`Relocator::stop`], blocking the thread.
    #[cfg(not(madsim))]
    pub fn stop_blocking(&self) {
        futures::executor::block_on(self.stop());
    }

    /// Tells it to stop: what to wait for, unless waited for already.
    fn stopping(&self) -> Option<oneshot::Receiver<()>> {
        self.stop.send_replace(true);
        self.ended.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl Drop for Relocator {
    /// Stops it, so that whoever drops the block device next is the last to hold it, and closes its
    /// cell, not a task of the bucket's runtime.
    fn drop(&mut self) {
        #[cfg(not(madsim))]
        self.stop_blocking();
        // A simulated host's is a task's to stop first (`Relocator::stop`).
        #[cfg(madsim)]
        drop(self.stopping());
    }
}

/// A [`Relocator`]'s task.
struct Run<F> {
    /// The cell's, held while anything is relocated.
    turn: Arc<tokio::sync::Mutex<()>>,
    run: F,
    stopping: Stopping,
}

impl<F, E> Run<F>
where
    F: Fn(Arc<BlockDevice>, Job, Stopping) -> E,
    E: Future<Output = Result<Option<Relocated>, Error>>,
{
    async fn serve(mut self, mut requests: Relocations, blocks: &Weak<BlockDevice>) {
        // How long it leaves the frees owed, if any are.
        let mut owed: Option<Duration> = None;
        loop {
            let request = tokio::select! {
                biased;
                () = self.stopping.stopped() => return,
                request = requests.next() => match request {
                    Some(request) => Some(request),
                    None => return,
                },
                () = tokio::time::sleep(owed.unwrap_or_default()), if owed.is_some() => None,
            };
            let Some(blocks) = blocks.upgrade() else { return };
            let again = match request {
                Some(request) => {
                    let relocating = blocks.relocating(request.extents.clone());
                    match self.relocate(&blocks, relocating).await {
                        Ok(Some(written)) => request.done(Ok(written)),
                        // Not done, and the request dropped: its round asks for no more.
                        Ok(None) => {}
                        Err(error) => request.done(Err(error)),
                    }
                    BUSY.0
                }
                None => {
                    bucket_cell::buggify::probe("relocation_frees_what_it_owes");
                    if let Err(error) = self.turn(&blocks, Job::Free).await {
                        // Said when they were put off, and tried again below.
                        log::debug!("cladefs: freeing what was relocated: {error:#}");
                    }
                    owed.map_or(BUSY.0, |waited| OWED_AGAIN.min(waited * 2))
                }
            };
            if blocks.is_failed() {
                return;
            }
            owed = blocks.owes_frees().then_some(again);
        }
    }

    /// Has `job` done, in a turn of the cell's: none if it is not, or it is told to stop.
    async fn turn(
        &mut self,
        blocks: &Arc<BlockDevice>,
        job: Job,
    ) -> Result<Option<Relocated>, Error> {
        let _turn = tokio::select! {
            biased;
            () = self.stopping.stopped() => return Ok(None),
            turn = self.turn.lock() => turn,
        };
        (self.run)(Arc::clone(blocks), job, self.stopping.clone()).await
    }

    /// Has `blocks` empty what is `relocating`, reading what that takes as it says, and waiting for
    /// its user to flush its changes if it is to: the bytes written, or none if it did not in time,
    /// or takes no more.
    async fn relocate(
        &mut self,
        blocks: &Arc<BlockDevice>,
        mut relocating: Relocating,
    ) -> Result<Option<u64>, Error> {
        let (wait, most) = BUSY;
        let mut waited = 0;
        loop {
            // Its turn is over after each, for others meanwhile.
            relocating = match self.turn(blocks, Job::Relocate(relocating)).await? {
                Some(Relocated::Emptied(written)) => return Ok(Some(written)),
                Some(Relocated::Unread(mut lacking)) => tokio::select! {
                    biased;
                    () = self.stopping.stopped() => return Ok(None),
                    read = blocks.read_relocating(&mut lacking) => {
                        read.context("reading what is live")?;
                        lacking
                    }
                },
                Some(Relocated::Busy(again)) if waited < most => {
                    bucket_cell::buggify::probe("relocation_waits_for_a_flush");
                    waited += 1;
                    tokio::select! {
                        biased;
                        () = self.stopping.stopped() => return Ok(None),
                        () = tokio::time::sleep(wait) => again,
                    }
                }
                Some(Relocated::Busy(_)) | None => return Ok(None),
            };
        }
    }
}

/// Does `job`: has `blocks` empty what it is to relocate ([`BlockDevice::relocate`]), and, unless
/// that is to be tried again, runs `free`, which frees what is dying then ([`free_dying`]), and
/// commits that: if it failed too, unless the block device did, as it freed what it wrote before.
/// `free` failing after it is logged alone: what was written is, and the block device owes the
/// frees, which the relocator has tried again ([`Job::Free`]).
pub async fn relocate(
    blocks: &Arc<BlockDevice>,
    job: Job,
    unflushed: Unflushed,
    free: impl Future<Output = Result<(), Error>>,
) -> Result<Option<Relocated>, Error> {
    if bucket_cell::buggify!() {
        // Its block device's user waits, whose changes come after.
        bucket_cell::buggify::probe("relocation_held_up");
        bucket_cell::buggify::hold(HOLD).await;
    }
    let Job::Relocate(relocating) = job else {
        free.await?;
        return Ok(None);
    };
    let relocated = write_again(blocks, relocating, unflushed).await;
    let again = matches!(relocated, Ok(Relocated::Busy(_) | Relocated::Unread(_)));
    if !again && !blocks.is_failed() {
        if bucket_cell::buggify!() {
            // A crash finds them dying, named by the root alone.
            bucket_cell::buggify::probe("relocated_not_freed_yet");
            bucket_cell::buggify::hold(HOLD).await;
        }
        // As a reader's may be just then: nothing is freed.
        let _pinned = bucket_cell::buggify!().then(|| {
            bucket_cell::buggify::probe("relocated_pinned");
            blocks.pin_runs()
        });
        if let Err(error) = free.await {
            log::warn!("cladefs: freeing what was relocated, to be tried again: {error:#}");
        }
    }
    relocated.map(Some)
}

/// [`BlockDevice::relocate`], from a task.
async fn write_again(
    blocks: &Arc<BlockDevice>,
    relocating: Relocating,
    unflushed: Unflushed,
) -> Result<Relocated, Error> {
    #[cfg(not(madsim))]
    let relocated = {
        let blocks = Arc::clone(blocks);
        // cladefs: outside the simulation: the block device's own, blocking.
        tokio::task::spawn_blocking(move || blocks.relocate(relocating, unflushed)).await?
    };
    #[cfg(madsim)]
    let relocated = blocks.relocate_async(relocating, unflushed).await;
    relocated.context("writing what is live again")
}

/// [`BlockDevice::free_dying`], from a task.
pub async fn free_dying(blocks: &Arc<BlockDevice>) -> Result<(), Error> {
    let cancel = std::sync::atomic::AtomicBool::new(false);
    #[cfg(not(madsim))]
    let freed = {
        let blocks = Arc::clone(blocks);
        // cladefs: outside the simulation: the block device's own, blocking.
        tokio::task::spawn_blocking(move || blocks.free_dying(&cancel)).await?
    };
    #[cfg(madsim)]
    let freed = blocks.free_dying_async(&cancel).await;
    freed.context("freeing what is dying")
}

#[cfg(all(test, not(madsim)))]
mod tests {
    use super::*;
    use block_device::{Contents, Options};
    use extent_device::fake_device::{FakeDevice, Op};
    use extent_device::{BeforeCommit, DeviceHolder, ExtentId};
    use local_cell::Asking;

    const PAGE: usize = 4096;

    /// Which commits its device refuses before they begin, as a cell behind in framing does.
    #[derive(Clone, Copy, PartialEq)]
    enum Refused {
        None,
        OfFrees,
        All,
    }

    /// What a device was asked for.
    struct Asked {
        refused: Refused,
        /// A free since its last commit: its cell is not at rest, and no version of it can be made.
        uncommitted: bool,
    }

    /// A block device, and its one extent of data, with its bytes.
    fn one_extent() -> (Arc<BlockDevice>, (ExtentId, u64), Arc<Mutex<Asked>>) {
        let asked = Arc::new(Mutex::new(Asked { refused: Refused::None, uncommitted: false }));
        let of_device = asked.clone();
        let mut device = FakeDevice::new(1 << 12, PAGE as u32).with_atomic_commits();
        device.set_op_callback(move |op| {
            let mut asked = of_device.lock().unwrap();
            match op {
                Op::Free => asked.uncommitted = true,
                Op::PostBarrier | Op::Flush => {
                    let refused = match asked.refused {
                        Refused::None => false,
                        Refused::OfFrees => asked.uncommitted,
                        Refused::All => true,
                    };
                    anyhow::ensure!(!refused, BeforeCommit);
                    asked.uncommitted = false;
                }
                Op::Read | Op::Write => {}
            }
            Ok(())
        });
        let blocks = BlockDevice::open(DeviceHolder::new(device), Options::default()).unwrap();
        blocks.write(0, &[7; 8 * PAGE]).unwrap();
        blocks.flush().unwrap();
        let runs = blocks.runs(0, PAGE as u64).unwrap();
        let Some(Contents::Extent { extent, .. }) = runs[0].1 else { panic!("{runs:?}") };
        let len = blocks.device().extent_len(extent).unwrap();
        (blocks, (extent, len), asked)
    }

    /// Whether a crash now leaves `extent`.
    fn left(blocks: &BlockDevice, extent: ExtentId) -> bool {
        let crashed = blocks.device().snapshot().unwrap();
        crashed.discard_random_since_last_flush().unwrap();
        crashed.extents().contains(&extent)
    }

    /// What keeps a relocation from freeing for good.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Kept {
        /// A reader has what it emptied pinned.
        Pinned,
        /// The cell refuses to commit the frees.
        Refused,
        /// The cell refuses the relocation's first flush, of what the user had not flushed: what
        /// that wrote is freed, and that not committed.
        RefusedFirst,
    }

    /// What a relocation could not free, or not commit as freed, is freed for good once it can be:
    /// though the block device's user writes no more, nor its cell asks for more.
    #[tokio::test]
    async fn what_a_relocation_owes_is_freed_though_nothing_more_happens() {
        for kept in [Kept::Pinned, Kept::Refused, Kept::RefusedFirst] {
            let (blocks, (extent, len), asked) = one_extent();
            let asking = Asking::default();
            let (stop, stopping) = watch::channel(false);
            let run = Run {
                turn: Arc::default(),
                run: |blocks: Arc<BlockDevice>, job, _| async move {
                    relocate(&blocks, job, Unflushed::Flush, free_dying(&blocks)).await
                },
                stopping: Stopping(stopping),
            };
            let (requests, serving) = (asking.relocations(), Arc::downgrade(&blocks));
            let served = tokio::spawn(async move { run.serve(requests, &serving).await });

            let pin = (kept == Kept::Pinned).then(|| blocks.pin_runs());
            asked.lock().unwrap().refused = match kept {
                Kept::Pinned => Refused::None,
                Kept::Refused => Refused::OfFrees,
                Kept::RefusedFirst => Refused::All,
            };
            let first_fails = kept == Kept::RefusedFirst;
            if first_fails {
                blocks.write(16 * PAGE as u64, &[8; PAGE]).unwrap();
            }
            let relocated = asking.relocate(vec![(extent, len)]).await.expect("taken");
            match relocated {
                Ok(written) => assert!(!first_fails && written >= 8 * PAGE as u64, "{written}"),
                Err(error) => assert!(first_fails, "{kept:?}: {error:#}"),
            }
            // Tried more than once, to no avail.
            tokio::time::sleep(BUSY.0 * 5).await;
            let done = || {
                let uncommitted = asked.lock().unwrap().uncommitted;
                !uncommitted && (first_fails || !left(&blocks, extent))
            };
            assert!(!done(), "freed for good, though {kept:?}");
            drop(pin);
            asked.lock().unwrap().refused = Refused::None;
            let freed = async {
                while !done() {
                    tokio::time::sleep(BUSY.0).await;
                }
            };
            let freed = tokio::time::timeout(10 * OWED_AGAIN, freed).await;
            assert!(freed.is_ok(), "never freed for good: {kept:?}");
            assert!(!blocks.is_failed());
            stop.send_replace(true);
            served.await.unwrap();
        }
    }
}
