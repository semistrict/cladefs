// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the upload of what cells that nobody has open have on this host's disks alone
//! ([`local_cell::Host::unattended`]): a cell a hand-over brought, whose source hadn't uploaded its
//! last commits; one found on a disk at boot, as a crash or a drain cut short left it; one whose
//! uploader stopped before it was done. An open cell's uploader sees to its commits; these no guest
//! may ever open here again, and the disk may go with the host's next drain.
//!
//! One task of the daemon's ([`run`]) sees to them all, a few at a time, until each is off the
//! host's record. It keeps no list of its own: what is on the record is what is left to do, so that
//! a cell can't be counted and not be seen to, nor be forgotten as an attempt fails.
//!
//! For each it looks at the cell's head, and at what the bucket has ([`upload`]): most closed cells
//! lack nothing, and are struck off with no take. The others it opens as a connection does whose VM
//! process is gone: whoever wants the cell gets it at once, the opening given up or the upload cut
//! short, and goes on from the cell's log. It never takes a cell back from another host: only a
//! head that still names the directory is taken (`bucket_cell::head::Still::Here`).

use crate::{
    Daemon,
    cells::{self, CellError, CellWriter},
    copies,
    disks::CopyState,
    drain::Work,
};
use bucket_cell::layout::CellId;
use cladefs_core::Errno;
use cladefs_core::cell_table::{CloseRequest, HurryClose};
use futures::channel::oneshot;
use futures::stream::{FuturesUnordered, StreamExt as _};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

/// How long a cell is left to whoever may be about to open it, as a VM that moved here with it is,
/// or one reconnecting to a daemon that restarted: a take of the cell before that guest's costs the
/// guest another write of the head, which a bucket may allow one of a second.
const GUEST_FIRST: Duration = Duration::from_secs(1);

/// How many cells are looked at, or uploaded, at once: each open costs descriptors and memory as any
/// other open cell does.
const AT_ONCE: usize = 16;

/// How long after a failure a cell is tried again: twice as long after each, up to
/// [`RETRY_MOST`].
const RETRY: Duration = Duration::from_secs(1);
const RETRY_MOST: Duration = Duration::from_secs(30);
/// [`RETRY_MOST`] while the daemon drains, which has not long.
const RETRY_DRAINING: Duration = Duration::from_secs(5);

/// What a daemon keeps of its task.
pub(crate) struct State {
    /// The task, for as long as it runs.
    running: Work,
    /// Whether nothing brings the daemon cells any more: the task ends once none is left to do.
    last: watch::Sender<bool>,
}

impl State {
    pub(crate) fn new() -> Self {
        Self { running: Work::new(), last: watch::channel(false).0 }
    }
}

/// When a cell is seen to next.
struct Turn {
    at: Instant,
    /// How long the one after it waits, should this one leave the cell on the record.
    retry: Duration,
    running: bool,
}

/// Starts seeing to `d`'s cells that nobody has open, for as long as it runs.
pub(crate) fn start(d: &Arc<Daemon>) -> std::io::Result<()> {
    let running = d.unattended.running.track();
    let seeing_to = run(Arc::downgrade(d), d.host.local().clone(), watched(d));
    crate::run::service(d, "cladefsd unattended uploads", move || async move {
        let _running = running;
        seeing_to.await;
    })
}

/// Returns once no cell of `d`'s is left with commits that only this host has, but those whose
/// uploaders run: for a drain, once nothing brings `d` cells, nor opens them, any more. One handed
/// over is its target's to upload once its head says so, which a sweep of late may not have seen.
pub(crate) async fn finish(d: &Arc<Daemon>) {
    copies::sweep_unsettled(d).await;
    d.unattended.last.send_replace(true);
    d.unattended.running.done().await;
}

/// What a drain tells the task: that it began, and that nothing more comes.
struct Watched {
    draining: watch::Receiver<bool>,
    last: watch::Receiver<bool>,
}

fn watched(d: &Daemon) -> Watched {
    Watched { draining: d.draining.subscribe(), last: d.unattended.last.subscribe() }
}

async fn run(d: Weak<Daemon>, host: Arc<local_cell::Host>, mut told: Watched) {
    let mut turns: BTreeMap<PathBuf, Turn> = BTreeMap::new();
    let mut under_way = FuturesUnordered::new();
    loop {
        let draining = *told.draining.borrow_and_update();
        let last = *told.last.borrow_and_update();
        {
            // Weak, as the daemon's end is this task's.
            let Some(d) = d.upgrade() else { return };
            let left = left_to_do(&d);
            turns.retain(|path, turn| turn.running || left.contains_key(path));
            let now = Instant::now();
            for (path, &cell) in &left {
                let turn = turns.entry(path.clone()).or_insert_with(|| Turn {
                    at: if draining { now } else { now + GUEST_FIRST },
                    retry: RETRY,
                    running: false,
                });
                if turn.running || turn.at > now || under_way.len() >= AT_ONCE {
                    continue;
                }
                turn.running = true;
                let (d_of, path) = (Arc::clone(&d), path.clone());
                // A task each: its opening's deep stack is its own.
                let task = d.spawn({
                    let path = path.clone();
                    async move { upload(&d_of, cell, &path).await }
                });
                under_way.push(async move { (cell, path, task.await) });
            }
            if last && left.is_empty() && under_way.is_empty() {
                return;
            }
        }
        let next = match under_way.len() < AT_ONCE {
            true => turns.values().filter(|turn| !turn.running).map(|turn| turn.at).min(),
            false => None,
        };
        let due = async {
            match next {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            Some((cell, path, ended)) = under_way.next() => {
                let ended = ended.unwrap_or_else(|err| {
                    Err(CellError { errno: Errno::EIO, reason: Some(err.to_string()) })
                });
                if let Err(why) = ended {
                    log::warn!(
                        "cladefsd: uploading what {} alone has of cell {cell}, for later: {why}",
                        path.display()
                    );
                }
                // Its next, should it be on the record still.
                if let Some(turn) = turns.get_mut(&path) {
                    let most = if draining { RETRY_DRAINING } else { RETRY_MOST };
                    let retry = turn.retry.min(most);
                    *turn = Turn { at: Instant::now() + retry, retry: retry * 2, running: false };
                }
            }
            changed = told.draining.changed() => {
                // The daemon went, and its cells' uploaders with it.
                if changed.is_err() {
                    return;
                }
                // What waits for a guest, or for its next try, waits no longer.
                turns.retain(|_, turn| turn.running);
            }
            changed = told.last.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            () = host.left_unattended() => {}
            () = due => {}
        }
    }
}

/// The cells of `d`'s disks that nobody sees to, by their directories: but those closed for a
/// hand-over, which are its, until it gives them up.
fn left_to_do(d: &Daemon) -> BTreeMap<PathBuf, CellId> {
    let Some(pool) = d.disk_pool() else { return BTreeMap::new() };
    let unattended = d.host.local().unattended().into_iter();
    unattended.filter(|(path, cell)| pool.state(*cell, path) == Some(CopyState::Cell)).collect()
}

/// Has the bucket get what the directory at `path` has of `cell` that it lacks, if anything, or
/// strikes it off the host's record. `Ok` too if somebody else has the cell by now, or wants it: it
/// is theirs to upload, and if they leave it undone, on the record still.
async fn upload(d: &Arc<Daemon>, cell: CellId, path: &Path) -> Result<(), CellError> {
    // As a connection whose VM process is gone, which lets the cell go to whoever asks.
    let gone: Weak<dyn CellWriter> = Weak::<crate::server::Connection>::new();
    let held = cells::hold_to_write_taking_kept(d, &cells::cell_dir_key(path), gone).await;
    let (hold, kept) = match held {
        Err(Errno::EBUSY) => return Ok(()),
        held => held?,
    };
    let (wanted, given_up) = once_wanted(None);
    hold.when_wanted(wanted);
    cells::close_kept(d, kept).await;
    let opening = async {
        let state = d.disk_pool().and_then(|pool| pool.state(cell, path));
        if state != Some(CopyState::Cell) {
            return Ok(None);
        }
        let to_upload = !cells::never_uploads(path).await?
            && copies::is_named(d, cell, path).await?
            && cells::lacks_uploads(d, path).await?;
        if !to_upload {
            d.host.local().strike_closed(path);
            return Ok(None);
        }
        cells::open_to_upload(d, path).await.map(|open| Some(Arc::new(open)))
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
    let (wanted, asked_for) = once_wanted(Some(open.hurry_close()));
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
