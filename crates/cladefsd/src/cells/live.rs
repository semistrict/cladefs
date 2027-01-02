// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The daemon's cells in memory ([`LiveCell`], `daemon.table`): how one comes there
//! ([`in_memory`]), and how it goes once nobody has it ([`close_once_uploaded`]).
//!
//! A cell stays in memory from the first use of it here until all it committed is in its bucket and
//! nobody has it, not its VM nor the daemon: whoever comes meanwhile, as a VM that comes back, gets
//! it as it is. So a cell closed is one uploaded, and nobody waits for a close but what needs the
//! cell gone: a deletion ([`close_held`]). An ephemeral cell, which no bucket keeps, stays for as long
//! as it is. And a cell offered to another host stays until it has left, or is offered no more
//! ([`offered_no_more`]).

use super::*;
use crate::drain::Phase;
use bucket_cell::buggify::{StateScope, state_slot};
use cladefs_core::open_cell::LiveCell;
use std::time::Duration;

/// How long a cell made or placed waits in memory for its VM ([`LiveCell::expect_its_vm`]): a VM
/// starts within seconds of that, and finds its cells as they are, rather than each taken from its
/// bucket again.
const ITS_VM_WITHIN: Duration = Duration::from_secs(60);

/// How long after an upload that failed it is tried again, at first and at most: twice as long after
/// each.
const AGAIN_FIRST: Duration = Duration::from_secs(1);
const AGAIN_MOST: Duration = Duration::from_secs(30);

/// The same while the daemon drains, which has not long.
const AGAIN_DRAINING: Duration = Duration::from_millis(200);

/// How much longer than it needs BUGGIFY has a cell stay in memory: whoever comes back meanwhile
/// finds it there, all uploaded.
const STAYS_MOST: Duration = Duration::from_secs(3);

/// The cell at `path`, which `hold` holds, in memory: as it is there, or brought there by `bring`,
/// given how the daemon opens a cell for itself, in a task of the daemon's, which goes on to its end
/// should the caller give up. One there is given as of its last commit, as who had it may have gone
/// between a change and its commit, as a VM does that crashes. One there that is of no use any more,
/// as another host took the cell from it, is closed first.
pub(super) async fn in_memory<F>(
    daemon: &Arc<Daemon>,
    hold: &Arc<Hold>,
    path: &Path,
    bring: impl FnOnce(Opening, PathBuf) -> F + Send + 'static,
) -> Result<Arc<LiveCell>, CellError>
where
    F: Future<Output = Result<Arc<LiveCell>, cladefs_core::Error>> + Send + 'static,
{
    if let Some(live) = hold.cell().filter(|live| live.is_usable()) {
        live.take_back_uncommitted().await?;
        return Ok(live);
    }
    let opening = here(daemon, options_for(daemon, path)?);
    let (on, hold, path) = (Arc::clone(daemon), Arc::clone(hold), path.to_owned());
    let bringing = async move {
        if let Some(stale) = hold.cell() {
            // Logged by the close itself: what it had that its bucket lacks is lost.
            let _ = stale.close().await;
            hold.closed();
        }
        let brought = bring(opening, path.clone()).await;
        let live =
            brought.map_err(|err| error_of(format_args!("opening {}", path.display()), err))?;
        if let Err(errno) = hold.opened(Arc::clone(&live)) {
            log::error!("cladefsd: {} came into memory twice", path.display());
            // Logged by the close itself; why it closes is said.
            let _ = live.close().await;
            return Err(errno.into());
        }
        close_once_uploaded(&on, hold.key(), &live);
        Ok(live)
    };
    finished(daemon, "opening a cell", bringing).await?
}

/// `work`'s answer, done by a task of `daemon`'s, which a drain waits for and goes on to its end
/// whoever awaits it here: `ECONNABORTED` once the caller gives up, and `EIO`, said, if it panics in
/// `doing` so.
pub(super) async fn finished<T: Send + 'static>(
    daemon: &Daemon,
    doing: &str,
    work: impl Future<Output = T> + Send + 'static,
) -> Result<T, CellError> {
    let cleanup = daemon.cleanup_work.track();
    let inherited = cladefs_core::caller::inherit(async move {
        let _cleanup = cleanup;
        work.await
    });
    let task = daemon.spawn(bucket_cell::trace::Parent::current().around(inherited));
    let ended = cladefs_core::caller::until_gone(task).await.ok_or(Errno::ECONNABORTED)?;
    ended.map_err(|err| {
        log::error!("cladefsd: {doing}: {err}");
        CellError { errno: Errno::EIO, reason: Some(err.to_string()), wal_restarted: false }
    })
}

/// A user's view of `live`, the cell that `hold` holds, which goes once the view does: as `opening`
/// says ([`Opening::attach`]).
pub(super) async fn view(
    opening: &Opening,
    live: &Arc<LiveCell>,
    hold: &Arc<Hold>,
) -> Result<Arc<OpenCell>, CellError> {
    let held = Arc::clone(hold) as cladefs_core::open_cell::Held;
    let viewed = opening.attach_holding(live, held).await;
    let refused = |err| error_of(format_args!("opening {}", live.path().display()), err);
    viewed.map(Arc::new).map_err(refused)
}

/// The cell at `path`, which `hold` holds, for the daemon's own work: brought into memory if it isn't
/// there. Not one that lost commits, if no VM went on from what is left of it ([`check_whole`]):
/// closed so before, or just now, having failed in memory, or brought back to upload the rest.
pub(super) async fn work_on(
    daemon: &Arc<Daemon>,
    path: &Path,
    hold: &Arc<Hold>,
) -> Result<Arc<OpenCell>, CellError> {
    if hold.cell().is_none() {
        check_whole(daemon, path).await?;
    }
    let bring = |opening: Opening, path: PathBuf| async move { opening.open_live(&path).await };
    let live = in_memory(daemon, hold, path, bring).await?;
    live.check_gone_on()?;
    view(&here(daemon, keeping_for(daemon)?), &live, hold).await
}

/// The cell at `path`, which `hold` holds, in memory, for an offer of it to another host: brought there
/// if its bucket may lack commits it has here, as it does any of an `ephemeral` cell's. None if all it
/// has is in its bucket, and it isn't in memory. Not one that lost commits, as [`work_on`] says.
pub(crate) async fn to_offer(
    daemon: &Arc<Daemon>,
    path: &Path,
    hold: &Arc<Hold>,
    ephemeral: bool,
) -> Result<Option<Arc<LiveCell>>, CellError> {
    if hold.cell().is_none() {
        check_whole(daemon, path).await?;
        if !ephemeral && left_to_upload(daemon, path).await.is_none() {
            return Ok(None);
        }
    }
    let bring = |opening: Opening, path: PathBuf| async move { opening.open_live(&path).await };
    let live = in_memory(daemon, hold, path, bring).await?;
    live.check_gone_on()?;
    Ok(Some(live))
}

/// Has `live`, the cell that `hold` holds, which was offered to another host, go on as it is, offered no
/// more ([`LiveCell::withdraw`]).
pub(crate) async fn offered_no_more(
    daemon: &Arc<Daemon>,
    hold: &Hold,
    live: &Arc<LiveCell>,
) -> Result<(), Errno> {
    let what = || live.path().display();
    let withdrawn = live.withdraw().await;
    withdrawn.map_err(|err| errno_of(format_args!("withdrawing the offer of {}", what()), err))?;
    close_once_uploaded(daemon, hold.key(), live);
    Ok(())
}

/// Closes the cell at `path`, which `hold` holds, if it is in memory, its writer done with, and has it
/// opened anew for what its bucket lacks of it.
pub(crate) async fn reopens(
    daemon: &Arc<Daemon>,
    path: &Path,
    hold: &Arc<Hold>,
) -> Result<(), Errno> {
    if hold.cell().is_some() {
        // Logged by the close itself: what it leaves here goes on as it opens again.
        let _ = close_held(daemon, hold).await;
        if left_to_upload(daemon, path).await.is_some() {
            go_on_uploading(daemon, path, AGAIN_FIRST);
        }
    }
    Ok(())
}

/// The cell at `path` in memory on `daemon`, whoever holds it, if it is there.
pub(crate) fn in_memory_at(daemon: &Daemon, path: &Path) -> Option<Arc<LiveCell>> {
    daemon.table.cell(&cell_dir_key(path))
}

/// Closes `live`, just brought into memory at `key`, or offered no more, once all it committed is
/// uploaded and nobody has it: in a task of `daemon`'s, which its drain waits for, and which ends should
/// the cell be offered to another host. Never, if it is an ephemeral one.
fn close_once_uploaded(daemon: &Arc<Daemon>, key: &Path, live: &Arc<LiveCell>) {
    if live.is_ephemeral() {
        return;
    }
    let closing = daemon.closing_work.track();
    let (table, key, cell) = (daemon.table.clone(), key.to_owned(), Arc::downgrade(live));
    let offered = live.until_offered();
    // Not the daemon itself, whose cells the task would keep.
    let (weak, phase) = (Arc::downgrade(daemon), daemon.drain_phase.subscribe());
    drop(daemon.spawn(async move {
        let _closing = closing;
        let uploaded = |live: Arc<LiveCell>| {
            let mut draining = phase.clone();
            async move {
                tokio::select! {
                    biased;
                    () = live.vm_not_expected() => {}
                    () = unless_draining(&mut draining, tokio::time::sleep(ITS_VM_WITHIN)) => {
                        live.expect_no_vm();
                    }
                }
                let _state = StateScope::enter(state_slot::UNATTENDED_UPLOAD, "uploading");
                all_uploaded(&live, Tries::new(draining.clone())).await;
                // Whoever comes back during the close waits for it: so what takes long goes before.
                // Nobody does while the daemon drains, which a checkpoint is not to hold up.
                unless_draining(&mut draining, live.checkpointed_to_close()).await;
                if bucket_cell::buggify!() {
                    unless_draining(&mut draining, bucket_cell::buggify::hold(STAYS_MOST)).await;
                }
            }
        };
        let close = |hold: Hold, live: Arc<LiveCell>| async move {
            // Logged by the close itself, with nobody here to tell.
            let _ = live.close().await;
            hold.closed();
            let path = live.path().to_owned();
            drop(hold);
            // Its uploader gave up on it, its bucket refusing it for now.
            if let Some(daemon) = weak.upgrade()
                && left_to_upload(&daemon, &path).await.is_some()
            {
                go_on_uploading(&daemon, &path, AGAIN_FIRST);
            }
        };
        tokio::select! {
            biased;
            () = offered => {}
            () = table.close_once_unheld(&key, cell, uploaded, close) => {}
        }
    }));
}

/// Returns once `wait` does, or the daemon drains, as `phase` says.
async fn unless_draining(
    phase: &mut tokio::sync::watch::Receiver<Phase>,
    wait: impl Future<Output = ()>,
) {
    tokio::select! {
        biased;
        // The sender gone, so is the daemon.
        _ = phase.wait_for(|phase| *phase >= Phase::Draining) => {}
        () = wait => {}
    }
}

/// The waits between the tries of an upload that fails.
struct Tries {
    phase: tokio::sync::watch::Receiver<Phase>,
    wait: Duration,
}

impl Tries {
    fn new(phase: tokio::sync::watch::Receiver<Phase>) -> Self {
        Self { phase, wait: AGAIN_FIRST }
    }

    fn draining(&self) -> bool {
        *self.phase.borrow() >= Phase::Draining
    }

    /// Returns once it is time to try again, after one more failed.
    async fn again(&mut self) {
        if self.draining() {
            return tokio::time::sleep(AGAIN_DRAINING).await;
        }
        unless_draining(&mut self.phase, tokio::time::sleep(self.wait)).await;
        self.wait = (self.wait * 2).min(AGAIN_MOST);
    }
}

/// Returns once all that `live` committed is uploaded, however often that fails first, or once it
/// never will be, the cell of no use any more ([`LiveCell::is_usable`]).
async fn all_uploaded(live: &LiveCell, mut tries: Tries) {
    let mut said = None;
    while let Err(errno) = uploaded(live).await {
        if !live.is_usable() {
            return;
        }
        if said.replace(errno) != Some(errno) {
            log::warn!("cladefsd: uploading cell {}, to be tried again: {errno}", live.cell());
        }
        tries.again().await;
    }
}

/// Returns once every commit of `live` so far is uploaded, holding no thread.
pub(crate) async fn uploaded(live: &LiveCell) -> Result<(), Errno> {
    let epoch = live.make_local().await?;
    live.uploaded(epoch).await
}

/// How long a cell that a hand-over brought is left to its VM, whose opening takes it.
pub(crate) const GUEST_FIRST: Duration = Duration::from_secs(1);

/// Has the cell at `path`, closed with commits its bucket may lack, as a hand-over brings it to its
/// target, come into memory, and so go on uploading, unless somebody had
/// it do so within `wait`: in a task of `daemon`'s, which its drain waits for.
pub(crate) fn go_on_uploading(daemon: &Arc<Daemon>, path: &Path, wait: Duration) {
    let closing = daemon.closing_work.track();
    let (weak, path) = (Arc::downgrade(daemon), path.to_owned());
    let mut phase = daemon.drain_phase.subscribe();
    drop(daemon.spawn(async move {
        let _closing = closing;
        unless_draining(&mut phase, tokio::time::sleep(wait)).await;
        let mut tries = Tries::new(phase);
        loop {
            let Some(daemon) = weak.upgrade() else { return };
            let why = match brought_to_upload(&daemon, &path).await {
                Ok(()) => return,
                Err(why) => why,
            };
            if why.wal_restarted && tries.draining() {
                bucket_cell::buggify::probe("unattended_drain_wal_restarted");
                log::error!(
                    "cladefsd: drain giving up on {}: its backup peer restarted with a new \
                     incarnation ({why}); recover via declare-wal-lost or --force-drop-wal",
                    path.display()
                );
                return;
            }
            log::warn!("cladefsd: uploading what {} alone has, for later: {why}", path.display());
            drop(daemon);
            tries.again().await;
        }
    }));
}

/// Closes the cells of `daemon` left in memory once it drained, which nobody has any more: ephemeral
/// ones, which go with it.
pub(crate) async fn close_all(daemon: &Arc<Daemon>) {
    for (key, _) in daemon.table.cells() {
        let closed = async {
            let hold = Arc::new(daemon.table.hold_async(&key, CLOSING_WAIT).await?);
            close_held(daemon, &hold).await
        };
        if let Err(errno) = closed.await {
            log::error!("cladefsd: closing {} as the daemon drains: {errno}", key.display());
        }
    }
}

/// The cell closed in the directory at `path` whose bucket may lack commits it has here, if it is
/// one.
async fn left_to_upload(daemon: &Daemon, path: &Path) -> Option<CellId> {
    host_fs::blocking_async(|| daemon.host.local().unattended_at(path)).await
}

/// Brings the cell at `path` into memory, if its bucket may lack commits it has here: only if the
/// cell's head names this directory still, as nobody asked for the cell here, which it never does
/// of one outside the daemon's disks. `Ok` too if somebody has it, or its directory is the cell no
/// more.
async fn brought_to_upload(daemon: &Arc<Daemon>, path: &Path) -> Result<(), CellError> {
    let hold = match hold(daemon, path).await {
        Err(Errno::EBUSY) => return Ok(()),
        held => Arc::new(held?),
    };
    let Some(cell) = left_to_upload(daemon, path).await else { return Ok(()) };
    let managed = daemon.disk_pool().is_some();
    if hold.cell().is_some() || !managed || !crate::copies::is_the_cell(daemon, cell, path) {
        return Ok(());
    }
    let strike = || host_fs::blocking_async(|| daemon.host.local().strike_closed(path));
    if !crate::copies::is_named(daemon, cell, path).await? {
        strike().await;
        return Ok(());
    }
    let bring = |mut opening: Opening, path: PathBuf| async move {
        opening.keeping.still = bucket_cell::head::Still::Here;
        opening.open_live(&path).await
    };
    match in_memory(daemon, &hold, path, bring).await {
        Ok(_) => Ok(()),
        // A later placement's, or another directory's, or deleted: no commit of it lands from here.
        Err(CellError { errno: Errno::ESTALE | Errno::ENOENT, .. }) => {
            strike().await;
            Ok(())
        }
        Err(err) => Err(err),
    }
}
