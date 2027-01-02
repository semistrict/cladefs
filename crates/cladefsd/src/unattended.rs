// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the upload of what cells that nobody has open have on this host's disks alone
//! ([`local_cell::Host::unattended`]): a cell a hand-over brought, whose source hadn't uploaded its
//! last commits; one found on a disk at boot, as a crash or a drain cut short left it; one whose
//! uploader stopped before it was done. An open cell's uploader sees to its commits; these no guest
//! may ever open here again, and the disk may go with the host's next drain.
//!
//! One task of the daemon's ([`run`]) sees to them all, a few at a time, the one due longest first,
//! until each is off the host's record. What is on the record is what is left to do, so that a cell
//! can't be counted and not be seen to, nor be forgotten as an attempt fails: the task keeps only
//! when it sees to each next ([`Turns`]).
//!
//! For each it looks at the cell's head, and at what the bucket has ([`upload`]): most closed cells
//! lack nothing, and are struck off with no take. The others it opens as a connection does whose VM
//! process is gone: whoever wants the cell gets it at once, the opening given up or the upload cut
//! short, and goes on from the cell's log. It never takes a cell back from another host: only a
//! head that still names the directory is taken (`bucket_cell::head::Still::Here`).
//!
//! A cell closed for a hand-over is left to it for long ([`HAND_OVER_FIRST`]): taking the cell would
//! end its writer's epoch, which the plan names, and have every plan of it refused. Its commits are
//! as safe as its paused VM's memory meanwhile; and a drain, which no plan outlives, takes it at once.

use crate::{
    Daemon,
    cells::{self, CellError, CellWriter},
    copies,
    disks::CopyState,
    drain::{Phase, Work},
};
use bucket_cell::layout::CellId;
use cladefs_core::Errno;
use cladefs_core::cell_table::{CloseRequest, HurryClose};
use futures::channel::oneshot;
use futures::stream::{FuturesUnordered, StreamExt as _};
use local_cell::Unattended;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

/// How long a cell is left to whoever may be about to open it, as a VM that moved here with it is,
/// or one reconnecting to a daemon that restarted: a take of the cell before that guest's costs the
/// guest another write of the head, which a bucket may allow one of a second.
const GUEST_FIRST: Duration = Duration::from_secs(1);

/// How long a cell closed for a hand-over is left to it: longer than whoever moves its VM takes to
/// begin the hand-over, and once one is given up, to begin another, or have the VM go on here.
const HAND_OVER_FIRST: Duration = Duration::from_secs(300);

/// How many cells are looked at, or uploaded, at once: each open costs descriptors and memory as any
/// other open cell does.
const AT_ONCE: usize = 16;

/// How long after a failure a cell is tried again: twice as long after each, up to
/// [`RETRY_MOST`].
const RETRY: Duration = Duration::from_secs(1);
const RETRY_MOST: Duration = Duration::from_secs(30);
/// Retry floor and ceiling while the daemon drains, which has not long: a transient bucket glitch
/// retries promptly rather than spending seconds sleeping past the drain window (boards 17949,
/// 20751).
const RETRY_DRAINING_FIRST: Duration = Duration::from_millis(25);
const RETRY_DRAINING: Duration = Duration::from_millis(200);

/// How long a simulated upload may be held up before it claims its cell.
const CLAIM_HOLD: Duration = Duration::from_secs(3);

/// How long after a look at what hand-overs left unsettled a drain looks again.
const SETTLED_AGAIN: Duration = Duration::from_millis(50);

/// What a daemon keeps of its task.
pub(crate) struct State {
    /// The task, for as long as it runs.
    running: Work,
    ending: watch::Sender<Ending>,
}

/// How far the daemon is with its drain, as its cells go.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Ending {
    /// Guests may open them, and hand-overs move them.
    Not,
    /// Nothing opens them any more, nor begins a hand-over: none is left to either.
    NoneOpens,
    /// Nothing brings a cell any more, either: the task ends once none is left to do.
    NoneComes,
}

impl State {
    pub(crate) fn new() -> Self {
        Self { running: Work::new(), ending: watch::channel(Ending::Not).0 }
    }

    fn advance(&self, next: Ending) {
        self.ending.send_if_modified(|now| {
            let forward = *now < next;
            *now = next.max(*now);
            forward
        });
    }
}

/// Starts seeing to `d`'s cells that nobody has open, for as long as it runs.
pub(crate) fn start(d: &Arc<Daemon>) -> std::io::Result<()> {
    let running = d.unattended.running.track();
    let told = Told {
        host: d.host.local().clone(),
        phase: d.drain_phase.subscribe(),
        ending: d.unattended.ending.subscribe(),
    };
    let seeing_to = run(Arc::downgrade(d), told);
    crate::run::service(d, "cladefsd unattended uploads", move || async move {
        let _running = running;
        seeing_to.await;
    })
}

/// Advances the unattended uploader past guest/handover delays and sweeps unsettled handover
/// copies once, without terminating the task: used by the first drain pass while `peers_stopped`
/// may still land a `ReceiveCellHandover` that the final [`finish`] pass must upload.
pub(crate) async fn flush(d: &Arc<Daemon>) {
    d.unattended.advance(Ending::NoneOpens);
    // Best-effort first sweep while `peers_stopped` runs; `finish` loops until `settled` is true.
    let _ = settled(d, false).await;
}

/// Returns once no cell of `d`'s is left with commits that only this host has, but those whose
/// uploaders run: for a drain, once nothing opens `d`'s cells, nor hands them over, nor receives
/// new cells from peers, any more.
pub(crate) async fn finish(d: &Arc<Daemon>) {
    d.unattended.advance(Ending::NoneOpens);
    while !settled(d, true).await {
        tokio::time::sleep(SETTLED_AGAIN).await;
    }
    d.unattended.advance(Ending::NoneComes);
    d.unattended.running.done().await;
}

/// Whether every cell of `d`'s that a hand-over closed or brought is known to be here or not, as its
/// head says by now, and every disk that can be is listed. A cell offered is its target's to upload
/// once it moved, and one staged is this host's.
async fn settled(d: &Arc<Daemon>, final_pass: bool) -> bool {
    let Some(pool) = d.disk_pool() else { return true };
    pool.list_rest().await;
    let unsettled = || -> Vec<CellId> {
        let unattended = d.host.local().unattended().into_iter();
        let handed = |state| matches!(state, Some(CopyState::Offered | CopyState::Staged));
        let unsettled = unattended.filter(|(path, left)| handed(pool.state(left.cell, path)));
        unsettled.map(|(_, left)| left.cell).collect()
    };
    if final_pass {
        copies::sweep_each_draining(d, unsettled()).await;
    } else {
        copies::sweep_each(d, unsettled()).await;
    }
    unsettled().is_empty() && !pool.unlisted()
}

/// What the task hears of.
struct Told {
    /// Of the cells it is to see to.
    host: Arc<local_cell::Host>,
    phase: watch::Receiver<Phase>,
    ending: watch::Receiver<Ending>,
}

/// The cell in the directory at `path` that the task is to see to, if it is one still: not one
/// offered or staged, whose hand-over has it until it is given up or its move landed.
fn left_at(d: &Daemon, path: &Path) -> Option<Unattended> {
    let left = d.host.local().unattended_at(path)?;
    let state = d.disk_pool()?.state(left.cell, path);
    (state == Some(CopyState::Cell)).then_some(left)
}

/// When a cell is seen to next.
struct Turn {
    /// What was left of it, as this was decided.
    left: Unattended,
    /// None while it is seen to.
    at: Option<Instant>,
    /// How long the turn after it waits, should this one leave the cell on the record.
    retry: Duration,
}

/// The cells to see to, by their directories, and by when.
struct Turns {
    of: BTreeMap<PathBuf, Turn>,
    due: BTreeSet<(Instant, PathBuf)>,
    /// Cells whose `open_to_upload` failed permanently with `WalRestarted` (backup peer restarted
    /// with a new incarnation) or `WalGone` (it has no replica of the cell any more) during the final drain pass (`Ending::NoneComes`): waiting cannot
    /// recover them, so drain stops retrying them rather than wedging until the shutdown deadline.
    /// Transient `WalHeld` (`Unavailable` / `Draining`) and `WalUnreadable` (e.g. peer disk `Io`)
    /// refusals continue retrying normally.
    wal_blocked: BTreeSet<PathBuf>,
    draining: bool,
    ending: Ending,
}

impl Turns {
    fn new() -> Self {
        Self {
            of: BTreeMap::new(),
            due: BTreeSet::new(),
            wal_blocked: BTreeSet::new(),
            draining: false,
            ending: Ending::Not,
        }
    }

    /// When a cell that was `left` just now is seen to first.
    fn first(&self, left: Unattended) -> Instant {
        let to_wait = match left.handing_over {
            true if self.ending < Ending::NoneOpens => HAND_OVER_FIRST,
            false if !self.draining => GUEST_FIRST,
            _ => Duration::ZERO,
        };
        Instant::now() + to_wait
    }

    fn set(&mut self, path: PathBuf, turn: Turn) {
        self.forget(&path);
        if let Some(at) = turn.at {
            self.due.insert((at, path.clone()));
        }
        self.of.insert(path, turn);
    }

    fn forget(&mut self, path: &Path) {
        if let Some((path, Turn { at: Some(at), .. })) = self.of.remove_entry(path) {
            self.due.remove(&(at, path));
        }
    }

    /// The cell in the directory at `path` is `left` so now, or none's to see to.
    fn hear(&mut self, path: PathBuf, left: Option<Unattended>) {
        if self.ending == Ending::NoneComes && self.wal_blocked.contains(&path) {
            return;
        }
        let known = self.of.get(&path);
        match left {
            // Looked at again as it ends.
            _ if known.is_some_and(|turn| turn.at.is_none()) => {}
            None => self.forget(&path),
            Some(left) if known.is_some_and(|turn| turn.left == left) => {}
            Some(left) => {
                let retry = if self.draining { RETRY_DRAINING_FIRST } else { RETRY };
                let turn = Turn { left, at: Some(self.first(left)), retry };
                self.set(path, turn);
            }
        }
    }

    /// The daemon drains, or is further with it: what waits for a guest, a hand-over or its next try
    /// waits as long as it does now.
    fn drains(&mut self, draining: bool, ending: Ending) {
        let began = draining && !self.draining;
        (self.draining, self.ending) = (draining, ending);
        for (at, path) in std::mem::take(&mut self.due) {
            if let Some(turn) = self.of.remove(&path) {
                let at = at.min(self.first(turn.left));
                let retry = if began { RETRY_DRAINING_FIRST } else { turn.retry };
                self.set(path, Turn { at: Some(at), retry, ..turn });
            }
        }
        if began {
            // Reset any in-flight turn's backoff too so a failure right after SIGTERM retries at
            // `RETRY_DRAINING_FIRST` instead of inheriting a multi-second pre-drain backoff.
            for turn in self.of.values_mut() {
                turn.retry = RETRY_DRAINING_FIRST;
            }
        }
    }

    /// The first that is due by now, seen to from here on until [`Self::ended`].
    fn begin(&mut self) -> Option<PathBuf> {
        if self.due.first()?.0 > Instant::now() {
            return None;
        }
        let (_, path) = self.due.pop_first()?;
        if let Some(turn) = self.of.get_mut(&path) {
            turn.at = None;
        }
        Some(path)
    }

    /// Whether the turn of the directory at `path` was decided of a cell `left` so.
    fn is_of(&self, path: &Path, left: &Unattended) -> bool {
        self.of.get(path).is_some_and(|turn| turn.left == *left)
    }

    /// The cell in the directory at `path`, seen to, is `left` still, or is done.
    fn ended(&mut self, path: PathBuf, left: Option<Unattended>) {
        let Some(turn) = self.of.remove(&path) else { return };
        let Some(left) = left else { return };
        if left.handing_over && left != turn.left {
            // Opened and closed for a hand-over meanwhile, which it is left to anew.
            return self.hear(path, Some(left));
        }
        let retry = turn.retry.min(if self.draining { RETRY_DRAINING } else { RETRY_MOST });
        let at = Some(Instant::now() + retry);
        self.set(path, Turn { left, at, retry: retry * 2 });
    }

    /// Stops retrying `path` during the final drain pass because what its Peer WAL backup held
    /// is gone for good (`WalRestarted`, `WalGone`).
    fn give_up_wal(&mut self, path: PathBuf) {
        self.forget(&path);
        self.wal_blocked.insert(path);
    }

    /// Returns once the next is due.
    async fn due(&self) {
        match self.due.first() {
            Some((at, _)) => tokio::time::sleep_until(*at).await,
            None => std::future::pending().await,
        }
    }
}

async fn run(d: Weak<Daemon>, mut told: Told) {
    let mut turns = Turns::new();
    let mut under_way = FuturesUnordered::new();
    loop {
        let (draining, ending) =
            (*told.phase.borrow_and_update() >= Phase::Draining, *told.ending.borrow_and_update());
        {
            // Weak, as the daemon's end is this task's.
            let Some(d) = d.upgrade() else { return };
            if (draining, ending) != (turns.draining, turns.ending) {
                turns.drains(draining, ending);
            }
            while under_way.len() < AT_ONCE
                && let Some(path) = turns.begin()
            {
                let left = left_at(&d, &path);
                let Some(left) = left.filter(|left| turns.is_of(&path, left)) else {
                    // Changed since, which is as good as another cell.
                    turns.forget(&path);
                    turns.hear(path, left);
                    continue;
                };
                // A task each: its opening's deep stack is its own.
                let task = d.spawn({
                    let (d, path) = (Arc::clone(&d), path.clone());
                    async move { upload(&d, left, &path).await }
                });
                under_way.push(async move { (left.cell, path, task.await) });
            }
            if ending == Ending::NoneComes && turns.of.is_empty() {
                // By the record, which says what is left.
                let unattended = d.host.local().unattended().into_iter();
                for (path, _) in unattended {
                    let left = left_at(&d, &path);
                    turns.hear(path, left);
                }
                if turns.of.is_empty() {
                    return;
                }
                continue;
            }
        }
        tokio::select! {
            biased;
            Some((cell, path, ended)) = under_way.next() => {
                let ended = ended.unwrap_or_else(|err| {
                    Err(CellError {
                        errno: Errno::EIO,
                        reason: Some(err.to_string()),
                        wal_lost: false,
                    })
                });
                let ending_now = *told.ending.borrow_and_update();
                let wal_blocked = matches!(&ended, Err(CellError { wal_lost: true, .. }))
                    && ending_now == Ending::NoneComes;
                if let Err(why) = ended {
                    if wal_blocked {
                        bucket_cell::buggify::probe("unattended_drain_wal_restarted");
                        log::error!(
                            "cladefsd: drain giving up on cell {cell} at {}: what its \
                             backup peer held is gone, as docs/operating.md says under \
                             \"Permanent double-node loss\": {why}",
                            path.display()
                        );
                    } else {
                        log::warn!(
                            "cladefsd: uploading what {} alone has of cell {cell}, for later: {why}",
                            path.display()
                        );
                    }
                }
                let Some(d) = d.upgrade() else { return };
                if wal_blocked {
                    turns.give_up_wal(path);
                } else {
                    let left = left_at(&d, &path);
                    turns.ended(path, left);
                }
            }
            changed = told.phase.changed() => {
                // The daemon went, and its cells' uploaders with it.
                if changed.is_err() {
                    return;
                }
            }
            changed = told.ending.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            left = told.host.left_unattended() => {
                let Some(d) = d.upgrade() else { return };
                for path in left {
                    let left = left_at(&d, &path);
                    turns.hear(path, left);
                }
            }
            () = turns.due(), if under_way.len() < AT_ONCE => {}
        }
    }
}

/// Has the bucket get what the directory at `path` has of the cell `left` there that it lacks, if
/// anything, or strikes it off the host's record. `Ok` too if somebody else has the cell by now, or
/// wants it: it is theirs to upload, and if they leave it undone, on the record still.
async fn upload(d: &Arc<Daemon>, left: Unattended, path: &Path) -> Result<(), CellError> {
    // Only inject the 3 s pre-claim hold while serving guests; if drain starts mid-hold, wake
    // immediately so shutdown does not stall past `--check-drain-ms`.
    if !d.drain_phase.reached(Phase::Draining) && bucket_cell::buggify!() {
        let mut phase = d.drain_phase.subscribe();
        tokio::select! {
            biased;
            _ = phase.wait_for(|p| *p >= Phase::Draining) => {}
            () = bucket_cell::buggify::hold(CLAIM_HOLD) => {}
        }
    }
    let cell = left.cell;
    // As a connection whose VM process is gone, which lets the cell go to whoever asks.
    // Uses `hold_to_upload_taking_kept` (`CloseRequest::StepAside`) so an unattended background
    // pass waits behind brief daemon holds (like `StatCell`) and closing foreground guests without
    // firing `CloseRequest::Reopen` (`cut_short`) and aborting clean Peer WAL detach.
    let gone: Weak<dyn CellWriter> = Weak::<crate::server::Connection>::new();
    let held = cells::hold_to_upload_taking_kept(d, &cells::cell_dir_key(path), gone).await;
    let (hold, kept) = match held {
        Err(Errno::EBUSY) => return Ok(()),
        held => held?,
    };
    let _state = bucket_cell::buggify::StateScope::enter(
        bucket_cell::buggify::state_slot::UNATTENDED_UPLOAD,
        if d.drain_phase.reached(Phase::Draining) {
            "unattended_uploading_draining"
        } else {
            "unattended_uploading"
        },
    );
    let (wanted, given_up) = once_wanted(None);
    hold.when_wanted(wanted);
    cells::close_kept(d, kept).await;
    let opening = async {
        // It may have had a guest since its turn was decided, which left it to a hand-over.
        if left_at(d, path) != Some(left) {
            return Ok(None);
        }
        let initial_head = if cells::never_uploads(path).await? {
            None
        } else {
            match copies::naming(d, cell, path).await? {
                None => None,
                // A later placement already holds the cell: this directory can never upload to it.
                Some((_, head))
                    if bucket_cell::rules().tokens
                        && head.token > cells::placement_token(d, path).await? =>
                {
                    None
                }
                // A take that never ended, as of a cell moved as soon as it was made: what the
                // bucket has can't be told, however long that is waited for, until another take.
                // A head still naming a Peer WAL backup peer also needs an open + clean close to
                // clear `<C>head.wal_peer` and drop the backup replica even when every commit is
                // already in the bucket (for example after a cut-short close aborted detach).
                Some((read, head)) if head.mid_take() || head.wal_peer.is_some() => {
                    Some(Some(read))
                }
                Some((read, _)) => match cells::lacks_uploads(d, path, Some(read.clone())).await {
                    Ok(true) => Some(Some(read)),
                    Ok(false) | Err(CellError { errno: Errno::ENOENT, .. }) => None,
                    // `ESTALE` from read-only inspection is either a permanently diverged/fenced
                    // WAL (e.g. another writer moved the cell on before a later placement reused
                    // this directory) or a concurrent head-move race (`MAX_INSPECT_RETRIES`, e.g.
                    // `DropVersion`). Hand off to `open_to_upload` with a fresh head read so
                    // permanently diverged/fenced copies are struck cleanly instead of retrying
                    // `ESTALE` forever during drain, while still uploading live cells after a
                    // transient head-move race (board 20782).
                    Err(CellError { errno: Errno::ESTALE, .. }) => Some(None),
                    Err(err) => return Err(err),
                },
            }
        };
        let Some(initial_head) = initial_head else {
            d.host.local().strike_closed(path);
            return Ok(None);
        };
        match cells::open_to_upload(d, path, initial_head).await {
            Ok(open) => Ok(Some(Arc::new(open))),
            // Fenced by a later placement or another directory (`Still::Here`), diverged from
            // another writer's commits, or deleted since `copies::naming`: this directory can
            // never upload the cell again.
            Err(CellError { errno: Errno::ESTALE | Errno::ENOENT, .. }) => {
                d.host.local().strike_closed(path);
                Ok(None)
            }
            Err(err) => Err(err),
        }
    };
    let opened = Box::pin(cladefs_core::caller::with_cancel(given_up, opening)).await;
    let open = match opened {
        Ok(Some(open)) => open,
        Ok(None) | Err(CellError { errno: Errno::ECONNABORTED, .. }) => return Ok(()),
        Err(err) => return Err(err),
    };
    if let Err(err) = hold.open(&open) {
        cladefs_core::open_cell::release(open).await;
        return Err(err.into());
    }
    let hurry = open.hurry_close();
    let cut = move |request| {
        hurry(request);
        // Whatever it is that waits: a guest's uploader may finish first, as nobody may open its
        // cell again, but this one's cell is on the record still, and is seen to again.
        hurry(CloseRequest::Reopen);
    };
    let (wanted, asked_for) = once_wanted(Some(Arc::new(cut)));
    hold.when_wanted(wanted);
    // Closing from here on, to all others: a fork or a stat goes through it, and an opening has it
    // close.
    drop(hold);
    let uploaded = match open.wait_uploaded_future() {
        Ok(uploading) => match futures::future::select(uploading, asked_for).await {
            futures::future::Either::Left((uploaded, _)) => uploaded,
            futures::future::Either::Right(_) => Ok(()),
        },
        Err(err) => Err(err),
    };
    // Its uploader says as it stops whether the bucket has it all, or leaves it on the record.
    cladefs_core::open_cell::release(open).await;
    uploaded.map_err(CellError::from)
}

/// What is called as somebody waits for a cell held here, `then` with it, and what hears of it, or
/// that nobody will.
fn once_wanted(then: Option<HurryClose>) -> (HurryClose, oneshot::Receiver<()>) {
    let (tell, told) = oneshot::channel();
    let tell = Mutex::new(Some(tell));
    let wanted = move |request: CloseRequest| {
        if let Some(then) = &then {
            then(request);
        }
        // Heard once is enough, and nobody listens once the cell is closed.
        drop(tell.lock().unwrap().take());
    };
    (Arc::new(wanted), told)
}
