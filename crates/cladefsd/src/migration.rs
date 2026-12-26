// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The live migration of an ephemeral cell to another host, end to end between the two daemons, over
//! the hand-over of closed cells that persistent ones share ([`handover`]):
//! 1. Rounds copy the cell's files to the target while its guest writes it
//!    (`PreCopyEphemeralHandover`), which reads them from this host (`ReadCellTail`).
//! 2. Closed, the cell is offered ([`handover::start`]), and the target asked to bring the rest and
//!    move it to itself, by one write of its head ([`handover::receive`]).
//! 3. Its head says how that went, whatever became of the answer: the target has the cell, and what
//!    is left of it here goes, or this host has it, once the offer ends ([`abort_on`]).

use crate::Daemon;
use crate::control::proto::{CellHandover, HandoverCell};
use crate::control::status as control_errno;
use crate::disks::DiskPool;
use crate::peers::proto::{
    CancelEphemeralPreCopyRequest, CellOffer, MigrateFileRequest, PeerIncarnationRequest,
    PreCopyEphemeralHandoverRequest, Range, ReceiveEphemeralHandoverRequest,
};
use bucket_cell::head::handover::Offer;
use cladefs_core::cell_dir::{OFFERED, STAGED};
use cladefs_core::{CellId, Errno, ephemeral_host};
use prost::Message as _;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
#[cfg(madsim)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;
use tonic::Status;

#[doc(hidden)]
pub mod fuzz_hooks {
    use super::target;
    use crate::peers;
    use crate::peers::proto::{Formats, MigrateFileRequest, Range};
    use std::path::{Path, PathBuf};

    pub fn within(staged: &Path, path: &str) -> Option<PathBuf> {
        target::within(staged, path)
    }

    pub fn max_file_len(path: &str) -> u64 {
        target::max_file_len(path)
    }

    pub fn is_segment(relative: &str) -> bool {
        super::is_segment(relative)
    }

    pub fn gaps(data: &[(u64, u64)], len: u64) -> Vec<Range> {
        super::gaps(data, len)
    }

    pub fn validate_file_request(staged: &Path, request: &MigrateFileRequest) -> Result<bool, ()> {
        target::validate_file_request(staged, request).map(|dir| dir.is_some()).map_err(|_| ())
    }

    pub fn check_site(site: &str) -> Result<(), String> {
        peers::check_site(site)
    }

    pub fn check_migration_formats(migration: u64, theirs: Option<Formats>) -> Result<(), ()> {
        peers::check_migration_formats(migration, theirs).map_err(|_| ())
    }
}

/// Chunk size for peer cell tail transfers (1 MiB).
pub(super) const PIECE: usize = 1 << 20;

/// The files at the root of a cell's directory that say what the directory is, no part of the cell:
/// none is sent, nor taken from a peer. A cell whose making its source has not synced yet, still
/// `unmade` there, is made here once its hand-over has synced it.
const CONTROL: [&str; 4] = [local_cell::DELETED, local_cell::UNMADE, OFFERED, STAGED];

/// Bounds the number of hole punches a peer can request in one piece.
const HOLES_MOST: usize = 4096;

/// Default idle timeout for pre-copy scratch and grants.
pub const IDLE: Duration = Duration::from_secs(300);

/// Interval between background ephemeral pre-copy rounds while a guest runs.
const ROUND: Duration = Duration::from_millis(500);

/// Timeout for peer incarnation lookup and pre-copy cancellation.
const PREPARE_BOUND: Duration = Duration::from_secs(45);

/// Timeout for a target handover receive RPC (also bounds wedged-target handover wait).
const PIECE_BOUND: Duration = Duration::from_secs(30);

/// How long a simulated hand-over may be held up before it offers its cell.
const OFFER_HOLD: Duration = Duration::from_secs(3);

/// How often [`wait_hand_over_on`] reads the head again of a cell not here yet: it may end elsewhere.
const WAIT_READ: Duration = Duration::from_secs(2);

/// Result of an incoming ephemeral handover returned by [`wait_hand_over_on`].
pub(super) struct HandedOver {
    pub(super) migration: u64,
    pub(super) cell: CellId,
}

/// Per-daemon fault injection, all but one of a target's, for deterministic madsim handover crash/timeout tests.
#[cfg(madsim)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TargetFault {
    /// Interrupts the target right after its moves landed, their directories marked `staged` still,
    /// and holds off `handover::reap`'s sweep while armed, so that restart tests cannot race it
    /// before `restart_host` (board 19223).
    AfterAccept,
    /// Holds the target's moves, every cell of its plan staged, for as long as it is armed.
    BeforeMoves,
    /// Holds a target that has just marked a copy staged, for as long as it is armed: it fails then,
    /// as one whose disk failed the marker's sync.
    MarkedStaged,
    FileUnanswered,
    /// Has the target refuse the cells it is asked to move.
    Refuses(Errno),
    /// Holds a source's aborts that found no offer, before they read the cell's head, for as long as
    /// it is armed.
    AbortLooked,
    /// Holds a source's first call to migrate a cell, its directory found and nothing begun.
    MigrationAsked,
    /// Holds a source's first call to hand a cell over, its migration found and nothing offered.
    HandOverAsked,
}

#[cfg(madsim)]
pub fn target_fault(daemon: &Daemon, fault: Option<TargetFault>) {
    *daemon.migrations.fault.armed.lock().unwrap() = fault;
}

/// How many calls the fault armed on `daemon` holds now: a test waits for them by this, as how long
/// a call takes to get there is the seed's.
#[cfg(madsim)]
pub fn fault_holds(daemon: &Daemon) -> usize {
    daemon.migrations.fault.held.load(Ordering::SeqCst)
}

/// The fault armed on a daemon ([`target_fault`]).
#[cfg(madsim)]
#[derive(Default)]
pub(super) struct Fault {
    armed: Mutex<Option<TargetFault>>,
    held: AtomicUsize,
}

#[cfg(madsim)]
impl Fault {
    pub(super) fn armed(&self) -> Option<TargetFault> {
        *self.armed.lock().unwrap()
    }

    /// Returns once `fault` is not armed.
    pub(super) async fn hold_while(&self, fault: TargetFault) {
        if self.armed() != Some(fault) {
            return;
        }
        let _held = Held::new(&self.held);
        while self.armed() == Some(fault) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

#[cfg(madsim)]
impl Fault {
    /// [`hold_while`](Self::hold_while), of one call alone: those after it go on.
    async fn hold_first(&self, fault: TargetFault) {
        if self.held.load(Ordering::SeqCst) == 0 {
            self.hold_while(fault).await;
        }
    }
}

/// A call that a [`Fault`] holds, until it goes on or is dropped.
#[cfg(madsim)]
struct Held<'a>(&'a AtomicUsize);

#[cfg(madsim)]
impl<'a> Held<'a> {
    fn new(held: &'a AtomicUsize) -> Self {
        held.fetch_add(1, Ordering::SeqCst);
        Self(held)
    }
}

#[cfg(madsim)]
impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What a cell's entry in [`State::outgoing`] says of it: one at a time.
enum Underway {
    /// It is about to migrate.
    Preparing,
    Moving(Arc<Outgoing>),
    /// Nothing else may begin: it is being deleted, promoted, or offered by a plan's hand-over.
    Kept,
}

pub(super) struct Outgoing {
    peer: String,
    /// The directory of the cell that migrates ([`copies::at`](cladefs_core::copies::at)).
    copy: u64,
    plan: CellHandover,
    stop: watch::Sender<bool>,
    rounds: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Whether it is over: a hand-over beside the call that ended it offers the cell no more.
    aborted: AtomicBool,
}

/// Per-daemon handover and ephemeral migration state (no process-wide statics).
pub(super) struct State {
    pub(super) pre_copy: handover::PreCopy,
    #[cfg(madsim)]
    pub(super) fault: Fault,
    /// By cell, not by its directory, which is another each time the cell comes back: whichever
    /// migration of a cell were found first would be handed over, to a host nobody meant.
    outgoing: Mutex<HashMap<CellId, Underway>>,
    pub(super) taking: Mutex<HashMap<CellId, Arc<tokio::sync::Mutex<()>>>>,
    /// Counts the cells hand-overs brought here, for those who wait for one.
    arrived: watch::Sender<u64>,
}

impl State {
    pub(super) fn new() -> Self {
        Self {
            pre_copy: handover::PreCopy::default(),
            #[cfg(madsim)]
            fault: Fault::default(),
            outgoing: Mutex::new(HashMap::new()),
            taking: Mutex::new(HashMap::new()),
            arrived: watch::channel(0u64).0,
        }
    }

    /// A cell a hand-over brought is here.
    pub(super) fn note_arrived(&self) {
        self.arrived.send_modify(|arrived| *arrived = arrived.wrapping_add(1));
    }
}

/// The migration of `cell` away from `daemon` under way: none if none is, `EBUSY` if one is only
/// starting, or something else keeps the cell from it ([`Underway::Kept`]).
fn underway(daemon: &Daemon, cell: CellId) -> Result<Option<Arc<Outgoing>>, Errno> {
    match daemon.migrations.outgoing.lock().unwrap().get(&cell) {
        Some(Underway::Moving(out)) => Ok(Some(Arc::clone(out))),
        Some(Underway::Preparing | Underway::Kept) => Err(Errno::EBUSY),
        None => Ok(None),
    }
}

/// Forgets the migration `ended` of `cell`: one begun since is another.
fn forget(daemon: &Daemon, cell: CellId, ended: &Arc<Outgoing>) {
    let mut outgoing = daemon.migrations.outgoing.lock().unwrap();
    if matches!(outgoing.get(&cell), Some(Underway::Moving(out)) if Arc::ptr_eq(out, ended)) {
        outgoing.remove(&cell);
    }
}

/// Process-wide migration counters exported on `/metrics`.
#[derive(Default)]
pub(super) struct Counts {
    pub prepared: AtomicU64,
    pub aborted: AtomicU64,
    pub rounds: AtomicU64,
    pub sent_bytes: AtomicU64,
    pub accepted: AtomicU64,
    pub refused: AtomicU64,
    pub given_up: AtomicU64,
    pub taken_bytes: AtomicU64,
    pub taken_given_up: AtomicU64,
}

// The process's counts, every simulated host's together, as a process's metrics are.
pub(super) static COUNTS: Counts = Counts {
    prepared: AtomicU64::new(0),
    aborted: AtomicU64::new(0),
    rounds: AtomicU64::new(0),
    sent_bytes: AtomicU64::new(0),
    accepted: AtomicU64::new(0),
    refused: AtomicU64::new(0),
    given_up: AtomicU64::new(0),
    taken_bytes: AtomicU64::new(0),
    taken_given_up: AtomicU64::new(0),
};

fn count(counter: &AtomicU64, n: u64) {
    counter.fetch_add(n, Ordering::Relaxed);
}

pub(super) fn under_way_on(daemon: &Daemon) -> (usize, usize, usize) {
    let outgoing = daemon.migrations.outgoing.lock().unwrap();
    let preparing = outgoing.values().filter(|u| matches!(u, Underway::Preparing)).count();
    let moving = outgoing.values().filter(|u| matches!(u, Underway::Moving(_))).count();
    (preparing, moving, target::being_taken(daemon))
}

/// A cell's entry in [`State::outgoing`], held while something of it begins, and gone once this is.
pub(super) struct Reserved {
    daemon: Arc<Daemon>,
    /// None once a migration took the entry's place ([`begin`](Self::begin)).
    cell: Option<CellId>,
}

impl Reserved {
    /// Keeps the cell at `path` from any other migration: `EBUSY` if one is under way, none if the
    /// directory is none of the disks', whose cells alone migrate.
    async fn new(daemon: &Arc<Daemon>, path: &Path, to: Underway) -> Result<Option<Self>, Errno> {
        let Some(cell) = DiskPool::cell_at(path) else { return Ok(None) };
        let copy = cladefs_core::copies::at(path);
        loop {
            let other = {
                let mut outgoing = daemon.migrations.outgoing.lock().unwrap();
                match outgoing.get(&cell) {
                    None => {
                        outgoing.insert(cell, to);
                        return Ok(Some(Self { daemon: Arc::clone(daemon), cell: Some(cell) }));
                    }
                    Some(Underway::Moving(out)) if out.copy != copy => Arc::clone(out),
                    Some(_) => return Err(Errno::EBUSY),
                }
            };
            // Of the two directories one is the cell's no more. The migration's, if it moved the cell,
            // which is back since: whoever asked for it learned so elsewhere. Or the caller's, which
            // looked the cell up before all that.
            let now = crate::cells::find_managed_cell(daemon, cell).await?;
            if now.is_none_or(|now| cladefs_core::copies::at(&now) != copy) {
                return Err(Errno::EBUSY);
            }
            other.aborted.store(true, Ordering::SeqCst);
            // Its rounds may have ended already: nobody listens then.
            let _ = other.stop.send(true);
            forget(daemon, cell, &other);
        }
    }

    fn begin(mut self, migration: Arc<Outgoing>) {
        let Some(cell) = self.cell.take() else { return };
        let mut outgoing = self.daemon.migrations.outgoing.lock().unwrap();
        outgoing.insert(cell, Underway::Moving(migration));
    }
}

impl Drop for Reserved {
    fn drop(&mut self) {
        if let Some(cell) = self.cell {
            self.daemon.migrations.outgoing.lock().unwrap().remove(&cell);
        }
    }
}

/// Keeps the cell at `path` from migrating until the guard is dropped: `EBUSY` if it migrates.
pub(super) async fn keep(daemon: &Arc<Daemon>, path: &Path) -> Result<Option<Reserved>, Errno> {
    Reserved::new(daemon, path, Underway::Kept).await
}

/// Whether the migration under way of the cell at `path` refuses a deletion of it ([`keep`]): asked
/// before the deletion has a closing cell give up its last commits, which it then has no use for.
pub(super) fn refuses_delete(daemon: &Daemon, path: &Path) -> bool {
    let Some(cell) = DiskPool::cell_at(path) else { return false };
    match daemon.migrations.outgoing.lock().unwrap().get(&cell) {
        None | Some(Underway::Kept) => false,
        Some(Underway::Preparing) => true,
        // One of another directory may have ended: `keep` asks the cell's head.
        Some(Underway::Moving(out)) => out.copy == cladefs_core::copies::at(path),
    }
}

/// The status of a step that failed with `err`, `what` it was doing: with the errno of its cause,
/// so that the caller can tell a moment's trouble from a refusal (board 19531). Never `EEXIST`,
/// `EAGAIN` nor `EBUSY`, which are a migration's answers of who holds the cell, given by those that
/// know ([`control_errno`]): a file found where none was meant to be would say the target took it.
/// Its code is `Internal`, whatever the errno: by `FailedPrecondition` a target refuses a hand-over,
/// which its source then ends ([`hand_over_on`]), and a disk read-only for a moment refuses nothing.
fn status(what: impl std::fmt::Display, err: impl Into<anyhow::Error>) -> Status {
    let err = cladefs_core::Error::new(err);
    let reason = format!("{what}: {err:#}");
    let errno = match crate::cells::errno_of(format_args!("{what}"), err) {
        Errno::EEXIST | Errno::EAGAIN | Errno::EBUSY => Errno::EIO,
        errno => errno,
    };
    let said = crate::control::saying(errno, reason);
    Status::with_metadata(tonic::Code::Internal, said.message(), said.metadata().clone())
}

async fn within<T>(
    bound: Duration,
    call: impl std::future::Future<Output = Result<tonic::Response<T>, Status>>,
) -> Result<T, Status> {
    match tokio::time::timeout(bound, call).await {
        Ok(answered) => answered.map(tonic::Response::into_inner),
        Err(_) => Err(Status::deadline_exceeded(format!("no answer within {bound:?}"))),
    }
}

fn client(
    daemon: &Daemon,
    address: &str,
) -> Result<(crate::peers::Client, crate::peers::PeerChannel), Errno> {
    crate::peers::client_on(daemon, address).map_err(|err| {
        log::warn!("cladefsd: migrating to {address}: {err}");
        Errno::EINVAL
    })
}

pub(super) fn idle_on(daemon: &Daemon) -> Duration {
    daemon.migration_idle.get().copied().unwrap_or(IDLE)
}

fn bucket_backed_refusal(rpc: &str) -> Status {
    crate::control::saying(
        Errno::ENOTSUP,
        format!(
            "{rpc} serves ephemeral cells only; move bucket-backed cells via persistent \
             CellHandover or through the bucket"
        ),
    )
}

async fn bucket_backed(path: PathBuf) -> Result<bool, Errno> {
    host_fs::blocking_async(move || match local_cell::host_ephemeral(&path) {
        Ok(ephemeral) => Ok(!ephemeral),
        Err(err)
            if err.chain().any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            }) =>
        {
            Ok(false)
        }
        Err(err) => {
            log::warn!("cladefsd: reading {} description: {err:#}", path.display());
            Err(Errno::EIO)
        }
    })
    .await
}

fn map_peer_transport(err: Status) -> Status {
    match err.code() {
        tonic::Code::Unavailable
        | tonic::Code::DeadlineExceeded
        | tonic::Code::Cancelled
        | tonic::Code::Unknown => crate::control::saying(Errno::ENOTCONN, err.message().to_owned()),
        _ => err,
    }
}

fn random_secret() -> [u8; 32] {
    let mut secret = [0u8; 32];
    for chunk in secret.chunks_exact_mut(8) {
        let word = node_local::sim_random_u64().unwrap_or_else(rand::random);
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    if secret.iter().all(|&b| b == 0) {
        secret[0] = 1;
    }
    secret
}

/// Begins the live migration of the ephemeral cell at `path` to `peer`: its rounds of copies, in the
/// background.
pub(super) async fn migrate_on(
    daemon: &Arc<Daemon>,
    path: PathBuf,
    peer: String,
) -> Result<u64, Status> {
    if bucket_backed(path.clone()).await.map_err(control_errno)? {
        return Err(bucket_backed_refusal("MigrateEphemeralCell"));
    }
    crate::peers::check_on(daemon, std::slice::from_ref(&peer)).map_err(control_errno)?;
    let own_address = crate::peers::address_on(daemon)
        .filter(|addr| !addr.is_empty())
        .ok_or_else(|| control_errno(Errno::ENOTSUP))?
        .to_owned();
    let source_inc = ephemeral_host::host_on(&daemon.host).map_err(control_errno)?.incarnation();
    let cell = host_fs::blocking_async({
        let p = path.clone();
        move || local_cell::host_cell(&p).map_err(|_| Errno::ENOENT)
    })
    .await
    .map_err(control_errno)?;
    #[cfg(madsim)]
    daemon.migrations.fault.hold_first(TargetFault::MigrationAsked).await;
    let reserved =
        Reserved::new(daemon, &path, Underway::Preparing).await.map_err(control_errno)?;
    let reserved = reserved.ok_or_else(|| control_errno(Errno::EINVAL))?;
    // Not before: a hand-over may have closed the cell since, or moved it, and can't any more.
    if crate::cells::managed_cell_dir(daemon, cell).await.map_err(control_errno)? != path {
        return Err(control_errno(Errno::EBUSY));
    }
    // What a hand-over closed and left so, as a daemon that died, ends first ([`abort_on`]).
    crate::copies::refuse_offered(daemon, &path).map_err(control_errno)?;
    let key = crate::cells::cell_dir_key(&path);
    let _promote_guard = crate::promote::guard_delete(daemon, &key).map_err(control_errno)?;

    let (mut peer_client, _channel) = client(daemon, &peer).map_err(control_errno)?;
    let inc_reply = within(
        PREPARE_BOUND,
        peer_client.peer_incarnation(PeerIncarnationRequest {
            site: crate::peers::site_on(daemon).to_owned(),
        }),
    )
    .await
    .map_err(map_peer_transport)?;
    if inc_reply.site != crate::peers::site_on(daemon) {
        return Err(Status::failed_precondition("different peer sites"));
    }
    let target_inc = inc_reply.incarnation;
    if target_inc == 0 || target_inc == source_inc {
        return Err(control_errno(Errno::EINVAL));
    }

    let secret = random_secret();
    let migration = u64::from_le_bytes(*secret.first_chunk::<8>().expect("32 bytes")) | 1;
    let plan = CellHandover {
        secret: secret.to_vec(),
        tenant: cell.tenant,
        cells: vec![HandoverCell {
            cell: cell.id,
            source_token: 0,
            target_token: 0,
            committed: 0,
            writer_epoch: 0,
            source_incarnation: source_inc,
            target_incarnation: target_inc,
        }],
        source_memory_cell: 0,
    };
    handover::allow(daemon, Some(plan.clone())).await?;
    count(&COUNTS.prepared, 1);

    let (stop, mut stop_rx) = watch::channel(false);
    let bg_daemon = Arc::clone(daemon);
    let bg_peer = peer.clone();
    let bg_plan_bytes = plan.encode_to_vec();
    let bg_own = own_address;
    let handle = daemon.spawn(async move {
        loop {
            if *stop_rx.borrow() {
                break;
            }
            if let Ok((mut pc, _ch)) = client(&bg_daemon, &bg_peer) {
                let req = PreCopyEphemeralHandoverRequest {
                    site: crate::peers::site_on(&bg_daemon).to_owned(),
                    plan: bg_plan_bytes.clone(),
                    peer: bg_own.clone(),
                    max_rounds: 1,
                    stop_below_bytes: 0,
                };
                match tokio::select! {
                    biased;
                    _ = stop_rx.changed() => break,
                    res = within(PREPARE_BOUND, pc.pre_copy_ephemeral_handover(req)) => res,
                } {
                    Ok(resp) => {
                        count(&COUNTS.rounds, u64::from(resp.rounds));
                        count(&COUNTS.sent_bytes, resp.transferred_bytes);
                    }
                    Err(err) => {
                        log::debug!("cladefsd: ephemeral pre-copy round to {bg_peer}: {err}");
                    }
                }
            }
            tokio::select! {
                biased;
                _ = stop_rx.changed() => break,
                () = tokio::time::sleep(ROUND) => {}
            }
        }
    });

    let rounds = tokio::sync::Mutex::new(Some(handle));
    let aborted = AtomicBool::new(false);
    let copy = cladefs_core::copies::at(&path);
    let outgoing = Arc::new(Outgoing { peer, copy, plan, stop, rounds, aborted });
    reserved.begin(outgoing);
    Ok(migration)
}

async fn stop_rounds(outgoing: &Outgoing) {
    // Background round task may have exited already; ignore disconnected watch channel.
    let _ = outgoing.stop.send(true);
    if let Some(handle) = outgoing.rounds.lock().await.take() {
        // Best-effort join of stopped pre-copy task; panic/cancellation is non-fatal here.
        let _ = handle.await;
    }
}

/// Hands `cell`, whose migration is under way, over to its target: closed here, offered, and moved
/// by the target. `EBUSY` if it is open, its migration going on; `EAGAIN` if the target wouldn't
/// have it, the cell this host's still.
pub(super) async fn hand_over_on(daemon: &Arc<Daemon>, cell: CellId) -> Result<(), Status> {
    let Some(outgoing) = underway(daemon, cell).map_err(control_errno)? else {
        let path = crate::cells::managed_cell_dir(daemon, cell).await.map_err(control_errno)?;
        return Err(match bucket_backed(path).await.map_err(control_errno)? {
            true => bucket_backed_refusal("HandOverEphemeralCell"),
            false => control_errno(Errno::ENOENT),
        });
    };
    stop_rounds(&outgoing).await;
    // A call before this one may have moved it, its answer lost.
    let bucket = crate::storage::daemon_bucket_on(daemon).map_err(control_errno)?;
    let head = bucket_cell::head::get(&*bucket, cell).await;
    let head = head.map_err(|err| status(format_args!("reading the head of {cell}"), err))?;
    let target = outgoing.plan.cells.first().map(|cell| cell.target_incarnation);
    let stays = head.is_none_or(|head| head.deleted() || crate::copies::owner(&head) != target);
    let moved = match stays {
        true => match offered(daemon, &outgoing).await {
            // Open, not offered: asked again once it is closed. The target's says no such thing.
            Err(err) if crate::control::errno(&err) == Some(Errno::EBUSY) => return Err(err),
            Ok(offered) => moved_by_target(daemon, &outgoing, offered).await,
            Err(err) => Err(err),
        },
        false => Ok(()),
    };
    if let Err(err) = moved {
        count(&COUNTS.refused, 1);
        if err.code() != tonic::Code::FailedPrecondition {
            // It may have moved all the same: the caller asks again, or aborts.
            return Err(map_peer_transport(err));
        }
        // Another call for the same may be under way, and must not offer the cell after this.
        outgoing.aborted.store(true, Ordering::SeqCst);
        let aborted = handover::abort_plan(daemon, Some(&outgoing.plan)).await?;
        if aborted.moved.is_empty() {
            forget(daemon, cell, &outgoing);
            log::warn!("cladefsd: handing {cell} over to {}: {err}", outgoing.peer);
            return Err(crate::control::saying(Errno::EAGAIN, err.message().to_owned()));
        }
        // Gone, but not by this hand-over perhaps: another plan's may have come first.
        let head = bucket_cell::head::get(&*bucket, cell).await;
        let head = head.map_err(|err| status(format_args!("reading the head of {cell}"), err))?;
        if head.is_none_or(|head| crate::copies::owner(&head) != target) {
            forget(daemon, cell, &outgoing);
            return Err(control_errno(Errno::EEXIST));
        }
    }
    forget(daemon, cell, &outgoing);
    count(&COUNTS.accepted, 1);
    handover::sweep(daemon, cell).await;
    Ok(())
}

/// Closes and offers the cell of `outgoing`: its digest, and the offer.
async fn offered(
    daemon: &Arc<Daemon>,
    outgoing: &Outgoing,
) -> Result<Vec<(handover::Digest32, Offer)>, Status> {
    #[cfg(madsim)]
    daemon.migrations.fault.hold_first(TargetFault::HandOverAsked).await;
    if bucket_cell::buggify!(0.25) {
        bucket_cell::buggify::hold(OFFER_HOLD).await;
    }
    handover::start(daemon, Some(outgoing.plan.clone()), Vec::new(), Some(outgoing)).await
}

/// Has the target of `outgoing` move its cell, `offered`.
async fn moved_by_target(
    daemon: &Arc<Daemon>,
    outgoing: &Outgoing,
    offered: Vec<(handover::Digest32, Offer)>,
) -> Result<(), Status> {
    let own_address = crate::peers::address_on(daemon)
        .filter(|addr| !addr.is_empty())
        .ok_or_else(|| control_errno(Errno::ENOTSUP))?
        .to_owned();
    let (digests, offers) = offered
        .into_iter()
        .map(|(digest, Offer { copy, swaps })| (digest.to_vec(), CellOffer { copy, swaps }))
        .unzip();
    let (mut peer_client, _channel) = client(daemon, &outgoing.peer).map_err(control_errno)?;
    let receive = ReceiveEphemeralHandoverRequest {
        site: crate::peers::site_on(daemon).to_owned(),
        plan: outgoing.plan.encode_to_vec(),
        peer: own_address,
        digests,
        offers,
    };
    let received = within(PIECE_BOUND, peer_client.receive_ephemeral_handover(receive)).await?;
    count(&COUNTS.sent_bytes, received.transferred_bytes);
    if bucket_cell::buggify!(0.20) {
        return Err(Status::unavailable("buggify: the target has the cell, its answer lost"));
    }
    Ok(())
}

/// Ends the migration of `cell` away from here, the cell this host's still: `EAGAIN` if it was
/// closed for its hand-over, and may be opened again; `EEXIST` if its target has it.
pub(super) async fn abort_on(daemon: &Arc<Daemon>, cell: CellId) -> Result<(), Status> {
    let Some(outgoing) = underway(daemon, cell).map_err(control_errno)? else {
        return abort_forgotten(daemon, cell).await;
    };
    outgoing.aborted.store(true, Ordering::SeqCst);
    stop_rounds(&outgoing).await;
    if let Ok((mut pc, _ch)) = client(daemon, &outgoing.peer) {
        let cancel_req = CancelEphemeralPreCopyRequest {
            site: crate::peers::site_on(daemon).to_owned(),
            plan: outgoing.plan.encode_to_vec(),
        };
        // Best-effort cleanup of the target's live copy; ending the offer below is what counts.
        if let Err(err) = within(PREPARE_BOUND, pc.cancel_ephemeral_pre_copy(cancel_req)).await {
            log::debug!("cladefsd: canceling ephemeral pre-copy on {}: {err}", outgoing.peer);
        }
    }
    // Known still if that fails, so that another call has the same to end.
    let handover::Aborted { moved, kept } =
        handover::abort_plan(daemon, Some(&outgoing.plan)).await?;
    forget(daemon, cell, &outgoing);
    if !moved.is_empty() {
        return Err(control_errno(Errno::EEXIST));
    }
    count(&COUNTS.aborted, 1);
    if kept { Err(control_errno(Errno::EAGAIN)) } else { Ok(()) }
}

/// [`abort_on`], of a migration this daemon knows only by what it left on the disk, and in the
/// cell's head: a daemon before began it. `ENOENT` if none did.
async fn abort_forgotten(daemon: &Arc<Daemon>, cell: CellId) -> Result<(), Status> {
    let found = crate::cells::find_managed_cell(daemon, cell).await.map_err(control_errno)?;
    if let Some(path) = found
        && bucket_backed(path).await.map_err(control_errno)?
    {
        return Err(bucket_backed_refusal("AbortEphemeralMigration"));
    }
    let taken = {
        let _taking = target::taking(daemon, cell).await;
        handover::take_back(daemon, cell, None).await?
    };
    let looked = match taken {
        handover::TakenBack::Kept => {
            count(&COUNTS.aborted, 1);
            return Err(control_errno(Errno::EAGAIN));
        }
        handover::TakenBack::NoOffer(looked) => looked,
    };
    handover::sweep(daemon, cell).await;
    let bucket = crate::storage::daemon_bucket_on(daemon).map_err(control_errno)?;
    let head = bucket_cell::head::get(&*bucket, cell).await;
    let head = head.map_err(|err| status(format_args!("reading the head of {cell}"), err))?;
    let here = ephemeral_host::incarnation_on(&daemon.host);
    let head = head.filter(|head| !head.deleted());
    let owner = head.as_ref().and_then(crate::copies::owner);
    Err(control_errno(match (owner, &head) {
        (Some(owner), _) if owner != here => Errno::EEXIST,
        (Some(_), Some(head)) if looked.missed(head) => Errno::EIO,
        _ => Errno::ENOENT,
    }))
}

/// Waits until a hand-over has moved `cell` to `daemon`, as its head says: `ENOENT` if it ended.
/// `requested`, the migration the caller has in mind, is only said back: the cell being here is
/// what it waits for.
pub(super) async fn wait_hand_over_on(
    daemon: &Arc<Daemon>,
    cell: CellId,
    requested: u64,
) -> Result<HandedOver, Status> {
    let mut arrived = daemon.migrations.arrived.subscribe();
    let bucket = crate::storage::daemon_bucket_on(daemon).map_err(control_errno)?;
    let here = ephemeral_host::incarnation_on(&daemon.host);
    loop {
        arrived.mark_unchanged();
        let head = bucket_cell::head::get(&*bucket, cell).await;
        let head = head.map_err(|err| status(format_args!("reading the head of {cell}"), err))?;
        let head =
            head.filter(|head| !head.deleted()).ok_or_else(|| control_errno(Errno::ENOENT))?;
        if crate::copies::owner(&head) == Some(here)
            && crate::copies::settle(daemon, cell).await.map_err(control_errno)?.is_some()
        {
            return Ok(HandedOver { migration: requested, cell });
        }
        tokio::select! {
            biased;
            () = crate::drain::started(daemon) => {
                return Err(Status::unavailable("daemon is draining"));
            }
            // Its sender is the daemon's, which this holds.
            _ = arrived.changed() => {}
            () = tokio::time::sleep(WAIT_READ) => {}
        }
    }
}

fn is_segment(relative: &str) -> bool {
    relative.starts_with("segments/")
        && !relative.rsplit('/').next().unwrap_or_default().starts_with("framing-")
}

async fn files(path: &Path) -> std::io::Result<Vec<(String, u64)>> {
    Ok(list_cell(path, false).await?.1)
}

async fn list_cell(path: &Path, live: bool) -> std::io::Result<(Vec<String>, Vec<(String, u64)>)> {
    use std::io::ErrorKind::NotFound;
    let mut directories = Vec::new();
    let mut found = Vec::new();
    let mut pending = vec![String::new()];
    while let Some(dir) = pending.pop() {
        let mut entries = match host_fs::aio::read_dir(path.join(&dir)).await {
            Err(e) if live && !dir.is_empty() && e.kind() == NotFound => continue,
            result => result?,
        };
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name().to_string_lossy().into_owned();
            let relative = if dir.is_empty() { name } else { format!("{dir}/{name}") };
            if CONTROL.contains(&relative.as_str()) {
                continue;
            }
            let metadata = match entry.metadata().await {
                Err(e) if live && e.kind() == NotFound => continue,
                result => result?,
            };
            if metadata.is_dir() {
                directories.push(relative.clone());
                pending.push(relative);
            } else {
                found.push((relative, metadata.len()));
            }
        }
    }
    directories.sort();
    found.sort();
    Ok((directories, found))
}

fn gaps(data: &[(u64, u64)], len: u64) -> Vec<Range> {
    let mut holes = Vec::new();
    let mut at = 0u64;
    for &(start, end) in data {
        let start = start.min(len);
        let end = end.min(len);
        if start > at {
            holes.push(Range { offset: at, len: start - at });
        }
        at = at.max(end);
    }
    if at < len {
        holes.push(Range { offset: at, len: len - at });
    }
    holes
}

pub(crate) mod handover;
#[cfg(madsim)]
pub use handover::stalled_pre_copy;
pub(super) mod target;

#[cfg(all(test, not(madsim)))]
mod description_tests {
    use super::*;

    #[tokio::test]
    async fn an_unreadable_or_corrupt_kind_is_no_answer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_owned();
        let store = path.join("store");
        assert_eq!(bucket_backed(path.clone()).await, Ok(false));
        for corrupt in [true, false] {
            if corrupt {
                std::fs::write(&store, b"broken description").unwrap();
            } else {
                std::fs::remove_file(&store).unwrap();
                std::fs::create_dir(&store).unwrap();
            }
            assert_eq!(bucket_backed(path.clone()).await, Err(Errno::EIO));
        }
    }
}
