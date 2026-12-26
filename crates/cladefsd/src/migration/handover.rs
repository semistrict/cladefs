// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The hand-over of closed cells to another host, persistent and ephemeral ones alike
//! (`spec_models::handover`, `spec_models::vm_move` for a plan's cells together).
//!
//! 1. The source closes each cell of the plan and offers it ([`start`]): durably marks its
//!    directory `offered`, and says what a move of the cell needs
//!    ([`bucket_cell::head::handover::Offer`]) and its files' digest. It writes nothing to the
//!    bucket. An offer is good for one move, and any write of the cell's head ends it.
//! 2. The target brings every cell into a directory of its own, `<CELL>.<COPY>` of a copy it draws,
//!    marked `staged` from before its first file ([`receive`]): checks the digests, syncs them.
//! 3. Then it moves the cells: one conditional write of each one's head, from the offer's to its
//!    own copy. Each lands or not alone. Those that landed are the target's, whatever becomes of
//!    the others: the manager asks again for those left, or has the source keep them ([`abort`]).
//!
//! Nothing finishes a move after its write, nor recovers one: the head says which directory is the
//! cell, and one sweep removes the others ([`copies`]).

use super::{PIECE, files, status, target};
use crate::{
    Daemon,
    cells::{self, AloneHold},
    control::{MAX_GRPC_REASON_BYTES, proto::CellHandover, saying, status as errno},
    copies,
    disks::{CellCopy, CopyState, DiskPool, ManagedDisk},
    peers::{
        self,
        proto::{CellTailChunk, CheckCellHandoverRequest, MigrateFileRequest, ReadCellTailRequest},
    },
    promote,
    storage::daemon_bucket_on,
};
use base32_id::Short;
use bucket_cell::{
    head::{
        self,
        handover::{Offer, Target, move_cell},
    },
    layout::{CellId, Head},
    object_bucket::ObjectBucket,
};
use cladefs_core::cell_dir::{HandOver, OFFERED, STAGED};
use cladefs_core::{Errno, copies::at as copy_at};
use host_fs::aio;
use prost::Message;
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tonic::Status;

mod pre_copy;
use pre_copy::{Counts, Have, Scratch};
pub(crate) use pre_copy::{PreCopy, allow, cancel, pre_copy};

/// Ends expired live copies, and sweeps what hand-overs left in the daemon's directories
/// ([`copies::sweep_all`]).
pub(crate) async fn reap(d: &Arc<Daemon>, idle: Duration) {
    pre_copy::reap(d, idle).await;
    // While `TargetFault::AfterAccept` is armed, the sweep holds off, so that a test of a crash
    // right after a move cannot race it before the target restarts (board 19223).
    #[cfg(madsim)]
    if d.migrations.fault.armed() == Some(super::TargetFault::AfterAccept) {
        return;
    }
    copies::sweep_all(d).await;
}

pub(super) type Digest32 = [u8; 32];
type Sender = tokio::sync::mpsc::Sender<Result<CellTailChunk, Status>>;
pub(crate) type Tail = tokio_stream::wrappers::ReceiverStream<Result<CellTailChunk, Status>>;
// Bound even an endless stream of empty entries. At 1 MiB per full
// piece this leaves 64K entries in addition to the 64 GiB byte limit.
const MAX_PIECES: usize = 128 << 10;
const LIMIT: Duration = Duration::from_secs(30);
/// The most cells of a plan.
const CELLS_MOST: usize = 64;
/// What an abort says before the cells it names, each by its ID alone: its tenant is the plan's.
const MOVED: &str = "handed over before the abort: ";
const _: () = assert!(
    MOVED.len() + CELLS_MOST * (base32_id::WIDTH + ", ".len()) <= MAX_GRPC_REASON_BYTES,
    "an abort's answer names every cell of its plan that moved"
);
/// How long a simulated target may be held up between staging its cells and moving them.
const MOVE_HOLD: Duration = Duration::from_secs(3);
/// How long a simulated abort may be held up between looking for an offer and reading its cell's head.
const ABORT_HOLD: Duration = Duration::from_secs(3);
fn stale() -> Status {
    errno(Errno::ESTALE)
}
/// The offer of `cell` ended, by a write of its head, before the cell moved.
fn offer_ended(cell: CellId) -> Status {
    saying(Errno::ESTALE, format!("the offer of cell {cell} ended before its move"))
}
fn invalid() -> Status {
    errno(Errno::EINVAL)
}
fn failed(e: impl Into<anyhow::Error>) -> Status {
    status("hand-over", e)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Persistent { source_token: u64, target_token: u64 },
    Ephemeral { source_inc: u64, target_inc: u64 },
}

#[derive(Clone, Copy)]
struct Placement {
    cell: CellId,
    committed: u64,
    writer_epoch: u64,
    mode: Mode,
}

impl Placement {
    fn is_ephemeral(&self) -> bool {
        matches!(self.mode, Mode::Ephemeral { .. })
    }

    /// The incarnation of the target's host: 0 for a persistent cell's, which has none.
    fn target_incarnation(&self) -> u64 {
        match self.mode {
            Mode::Persistent { .. } => 0,
            Mode::Ephemeral { target_inc, .. } => target_inc,
        }
    }

    /// Whether the host of the incarnation `here` may be the plan's source: a persistent cell's is
    /// not named.
    fn may_be_from(&self, here: u64) -> bool {
        match self.mode {
            Mode::Persistent { .. } => true,
            Mode::Ephemeral { source_inc, .. } => source_inc == here,
        }
    }

    /// Whether `head` has the cell where the plan moves it from. An intervening take may have the
    /// same token, even after force-drop: the writer's epoch tells it.
    fn at_source(&self, head: &Head) -> bool {
        let whole = !head.deleted() && !head.shredded;
        whole
            && match self.mode {
                Mode::Persistent { .. } => {
                    self.at_source_token(head)
                        && (self.writer_epoch == 0 || head.epoch == self.writer_epoch)
                }
                Mode::Ephemeral { source_inc, .. } => {
                    copies::owner(head) == Some(source_inc) && head.end == 0
                }
            }
    }

    /// Whether `head` has a persistent cell at the plan's source's token, whoever wrote it since.
    fn at_source_token(&self, head: &Head) -> bool {
        let source = |source_token| copies::owner(head).is_none() && head.token == source_token;
        matches!(self.mode, Mode::Persistent { source_token, .. } if source(source_token))
    }

    /// Whether `head` has the cell where the plan moves it to.
    fn at_target(&self, head: &Head) -> bool {
        let whole = !head.deleted() && !head.shredded;
        whole
            && match self.mode {
                Mode::Persistent { target_token, .. } => {
                    copies::owner(head).is_none() && head.token == target_token
                }
                Mode::Ephemeral { target_inc, .. } => {
                    copies::owner(head) == Some(target_inc) && head.end == 0
                }
            }
    }
}

struct Plan {
    /// What a live copy's reads are allowed by.
    live: [u8; 32],
    /// What the closed cells' reads are.
    key: [u8; 32],
    /// What the plan's markers name it by ([`HandOver::plan`]).
    id: [u8; 32],
    memory: Option<CellId>,
    cells: Vec<Placement>,
}

/// The digest of a plan's `key`, which its markers have: the key itself is a secret.
fn plan_id(key: &[u8]) -> [u8; 32] {
    Sha256::digest(key).into()
}

impl Plan {
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn decode(req: Option<&CellHandover>) -> Result<Self, Status> {
        let req = req.ok_or_else(invalid)?;
        if req.secret.len() != 32
            || req.secret.iter().all(|&v| v == 0)
            || req.cells.len() > CELLS_MOST
            || !req.cells.is_sorted_by(|a, b| a.cell < b.cell)
        {
            return Err(invalid());
        }
        let key: [u8; 32] = Sha256::digest(req.encode_to_vec()).into();
        let mut cells = Vec::new();
        for c in &req.cells {
            if c.cell == 0 || c.cell == req.source_memory_cell {
                return Err(invalid());
            }
            let mode = if c.source_incarnation != 0 || c.target_incarnation != 0 {
                if c.source_incarnation == 0
                    || c.target_incarnation == 0
                    || c.source_incarnation == c.target_incarnation
                    || c.source_token != 0
                    || c.target_token != 0
                {
                    return Err(invalid());
                }
                Mode::Ephemeral {
                    source_inc: c.source_incarnation,
                    target_inc: c.target_incarnation,
                }
            } else {
                if c.source_token == 0
                    || c.source_token >= c.target_token
                    || (c.committed != 0 && c.writer_epoch == 0)
                {
                    return Err(invalid());
                }
                Mode::Persistent { source_token: c.source_token, target_token: c.target_token }
            };
            cells.push(Placement {
                cell: CellId { tenant: req.tenant, id: c.cell },
                committed: c.committed,
                writer_epoch: c.writer_epoch,
                mode,
            });
        }
        if cells.is_empty() {
            return Err(invalid());
        }
        let memory = (req.source_memory_cell != 0)
            .then_some(CellId { tenant: req.tenant, id: req.source_memory_cell });
        Ok(Self { live: pre_copy::key(req), key, id: plan_id(&key), memory, cells })
    }
}

fn pool(d: &Daemon) -> Result<&Arc<DiskPool>, Status> {
    d.disk_pool().ok_or_else(|| errno(Errno::ENOTSUP))
}
async fn held(b: &ObjectBucket, c: CellId) -> Result<head::Held, Status> {
    let read =
        head::read(b, c).await.map_err(|refused| failed(bucket_cell::Error::from(refused)))?;
    read.into_held().map_err(failed)?.ok_or_else(stale)
}

struct LocalLog {
    committed: u64,
}

impl LocalLog {
    fn check(&self, m: &Placement) -> Result<(), Status> {
        // Quiesce is a lower bound on the closed log. Detach drains
        // outstanding ordered commits and relocation can advance it too.
        // The source's writer epoch fences intervening takes. The digest
        // binds the destination to the complete closed log, byte for byte.
        if self.committed < m.committed {
            return Err(Status::data_loss(format!(
                "recovered through commit {}, need quiesced commit {}",
                self.committed, m.committed
            )));
        }
        Ok(())
    }
}

async fn validate(
    d: &Daemon,
    path: &Path,
    c: CellId,
    expected_token: Option<u64>,
    ephemeral: bool,
) -> Result<LocalLog, Status> {
    let host = d.host.clone();
    let path = path.to_owned();
    host_fs::blocking_async(move || {
        let dir = local_cell::HostDir::new_on(host.local(), &path).map_err(failed)?;
        let r = local_cell::LocalCell::recover(dir).map_err(failed)?;
        let configured = cladefs_core::bucket::Host::from_host(&host)
            .map_err(|refused| failed(anyhow::Error::msg(refused)))?;
        let is_eph = local_cell::host_ephemeral(&path).map_err(failed)?;
        let kind_ok = if ephemeral {
            matches!(
                r.kind(),
                Some(
                    bucket_cell::cell::Kind::Disk
                        | bucket_cell::cell::Kind::Memory
                        | bucket_cell::cell::Kind::Sqlite
                )
            )
        } else {
            matches!(
                r.kind(),
                Some(bucket_cell::cell::Kind::Disk | bucket_cell::cell::Kind::Sqlite)
            )
        };
        let token_ok = match expected_token {
            Some(token) => r.token().unwrap_or(configured.token) == token,
            None => true,
        };
        if r.cell() != c
            || r.version().is_some()
            || !token_ok
            || r.bucket().is_some_and(|url| url != configured.bucket)
            || !kind_ok
            || is_eph != ephemeral
        {
            return Err(stale());
        }
        Ok(LocalLog {
            committed: r
                .last_commit_held()
                .or(r.start())
                .map_or(0, extent_frame::segment::epoch_of),
        })
    })
    .await
}

/// Closes the cells of the plan `req` and offers each to its target, `transfer` the ticket of the
/// memory that goes with them: returns their files' digests, and the offers, which the target needs
/// to [`receive`] them. Asked again, it returns the same. For the ephemeral `migration` whose
/// hand-over this is, if it is one's, it offers none once that is aborted: whoever sets that ends the
/// offers standing after it ([`abort_plan`]). For any other plan, a cell that migrates is `EBUSY`.
pub(crate) async fn start(
    d: &Arc<Daemon>,
    req: Option<CellHandover>,
    transfer: Vec<u8>,
    migration: Option<&super::Outgoing>,
) -> Result<Vec<(Digest32, Offer)>, Status> {
    let p = Plan::decode(req.as_ref())?;
    match (p.memory, transfer.as_slice()) {
        (None, []) => {}
        (None, _) | (Some(_), []) => return Err(invalid()),
        #[cfg(any(target_os = "linux", madsim))]
        (Some(memory), ticket) => {
            d.ram_exports().bind_plan(ticket, memory, p.key).map_err(errno)?
        }
        #[cfg(not(any(target_os = "linux", madsim)))]
        (Some(_), _) => return Err(errno(Errno::ENOTSUP)),
    }
    pre_copy::revoke(d, &p).await;
    peers::check_on(d, &[]).map_err(errno)?;
    let b = daemon_bucket_on(d).map_err(errno)?;
    let mut offered = Vec::new();
    for m in &p.cells {
        // Held by the abort too, while it looks for the cell's offer.
        let _taking = target::taking(d, m.cell).await;
        if migration.is_some_and(|out| out.aborted.load(Ordering::SeqCst)) {
            return Err(saying(Errno::ESTALE, "aborted before its move".to_owned()));
        }
        let path = cells::managed_cell_dir(d, m.cell).await.map_err(errno)?;
        // Moved by an earlier call, and back since, it is not that migration's to hand over.
        if migration.is_some_and(|out| out.copy != copy_at(&path)) {
            return Err(stale());
        }
        // Until it is marked as offered, which keeps it from migrating. A migration left behind would
        // go on once the cell is back.
        let _kept = match migration.is_none() && m.is_ephemeral() {
            true => super::keep(d, &path).await.map_err(|err| not_yet(err, m.cell, "migrates"))?,
            false => None,
        };
        offered.push(offer(d, &b, &p, m, &path).await?);
    }
    #[cfg(any(target_os = "linux", madsim))]
    if !transfer.is_empty() {
        let digests: Vec<_> = offered.iter().map(|&(digest, _)| digest).collect();
        d.ram_exports().prepared(&transfer, receipt(&p, &digests)).map_err(errno)?;
    }
    Ok(offered)
}

/// The refusal `err` of a cell that does what must end first.
fn not_yet(err: Errno, cell: CellId, doing: &str) -> Status {
    saying(err, format!("cell {cell} {doing}, not aborted yet"))
}

/// Offers the cell of `m`, closed, its directory at `path`: it stays closed until its offer ends
/// ([`copies::reclaim`]).
///
/// `EBUSY` while a promotion of it is under way, prepared alone or not (board 19656). The offer
/// keeps the promotion's registry entry until the cell is known as offered, from when on every
/// promotion call is refused ([`copies::refuse_offered`]), before it writes anything: its markers
/// are among the files that the offer's digest is of (board 19663). So does a migration's own:
/// `AbortEphemeralPromotion` asks nothing of the migrations.
async fn offer(
    d: &Arc<Daemon>,
    b: &ObjectBucket,
    p: &Plan,
    m: &Placement,
    path: &Path,
) -> Result<(Digest32, Offer), Status> {
    let _hold = cells::hold_cell_alone(d, path).await.map_err(errno)?;
    // Before the head is read, which a promotion writes: an offer of it as it was is good for no
    // move. One offered already is promoted by no call.
    let _not_promoted = match copies::is_offered(d, path) {
        true => None,
        false => {
            let promotion = promote::guard_delete(d, &cells::cell_dir_key(path));
            Some(promotion.map_err(|err| not_yet(err, m.cell, "is being promoted"))?)
        }
    };
    let head = held(b, m.cell).await?.head;
    let offer = Offer::of(&head).map_err(|_| stale())?;
    if offer.copy != copy_at(path) || !m.at_source(&head) {
        return Err(stale());
    }
    // Whichever commit the plan names: what the cell answered for since, or before a cold move,
    // whose plan names none, only this host knows it lost.
    cells::check_whole(d, path).await.map_err(|err| Status::data_loss(err.to_string()))?;
    let standing = HandOver::of(path, OFFERED).await.map_err(errno)?;
    if let Some(said) = standing.filter(|said| said.swaps == Some(offer.swaps)) {
        // One offer at a time: which move a head's write was tells no one but its target.
        if said.plan != p.id {
            return Err(saying(
                Errno::EBUSY,
                format!("cell {} is offered by another hand-over, not aborted yet", m.cell),
            ));
        }
        // Read, and not durable yet perhaps, if the call that wrote it failed as it synced it.
        let digest = said.digest;
        mark(d, path, OFFERED, said).await?;
        return Ok((digest, offer));
    }
    let token = match m.mode {
        Mode::Persistent { source_token, .. } => Some(source_token),
        Mode::Ephemeral { .. } => None,
    };
    validate(d, path, m.cell, token, m.is_ephemeral()).await?.check(m)?;
    let digest = walk(path, Pass::Source).await?;
    let target = m.target_incarnation();
    let said = HandOver { plan: p.id, swaps: Some(offer.swaps), target, digest };
    // Known as offered from before it is marked, so that a marker whose writing failed half-way
    // is taken out by the next opening ([`copies::reclaim`]) rather than refuse every one.
    pool(d)?.set(m.cell, path, CopyState::Offered);
    mark(d, path, OFFERED, said).await?;
    Ok((digest, offer))
}

/// Writes `said` as the marker `name` of the directory at `path`, durably.
async fn mark(d: &Daemon, path: &Path, name: &'static str, said: HandOver) -> Result<(), Status> {
    let (local, dir) = (Arc::clone(d.host.local()), path.to_owned());
    cells::blocking(move || said.write_on(&local, &dir, name)).await.map_err(errno)
}

fn receipt(p: &Plan, digests: &[Digest32]) -> [u8; 32] {
    let mut hash = Sha256::new().chain_update(b"installed").chain_update(p.key);
    for digest in digests {
        hash.update(digest);
    }
    hash.finalize().into()
}

fn holder(key: &[u8], digest: &Digest32) -> Result<u64, Status> {
    let hash = Sha256::new().chain_update(key).chain_update(digest).finalize();
    Ok(u64::from_le_bytes(hash.first_chunk().copied().ok_or_else(invalid)?))
}

/// What became of a plan's cells that [`abort_plan`] ended the offers of.
#[derive(Default)]
pub(super) struct Aborted {
    /// Those no longer here: their moves landed first, or another hand-over's did.
    pub moved: Vec<CellId>,
    /// Whether any was closed for the hand-over, and may be opened here again.
    pub kept: bool,
}

/// Has the plan `req` move no cell that it hasn't yet: `EEXIST`, naming them by their IDs, if it
/// moved any. The source opens the others again; the target drops what it staged of them.
pub(crate) async fn abort(d: &Arc<Daemon>, req: Option<CellHandover>) -> Result<(), Status> {
    let Aborted { moved, .. } = abort_plan(d, req.as_ref()).await?;
    if moved.is_empty() {
        return Ok(());
    }
    let named: Vec<_> = moved.iter().map(|cell| Short(cell.id).to_string()).collect();
    Err(saying(Errno::EEXIST, format!("{MOVED}{}", named.join(", "))))
}

pub(super) async fn abort_plan(
    d: &Arc<Daemon>,
    req: Option<&CellHandover>,
) -> Result<Aborted, Status> {
    let p = Plan::decode(req)?;
    let b = daemon_bucket_on(d).map_err(errno)?;
    // Each cell under the lock that an offer and a move of it hold to their end.
    pre_copy::cancel_plan(d, &p).await;
    let here = cladefs_core::ephemeral_host::incarnation_on(&d.host);
    let (mut aborted, mut unseen) = (Aborted::default(), Vec::new());
    for m in &p.cells {
        let _taking = target::taking(d, m.cell).await;
        let moved = match take_back(d, m.cell, Some(&p.id)).await? {
            TakenBack::Kept => {
                aborted.kept = true;
                false
            }
            // Never offered here, or moved, or its marker went since: its head alone knows.
            TakenBack::NoOffer(looked) => {
                #[cfg(madsim)]
                d.migrations.fault.hold_while(super::TargetFault::AbortLooked).await;
                if bucket_cell::buggify!(0.25) {
                    bucket_cell::buggify::hold(ABORT_HOLD).await;
                }
                let head = head::get(&*b, m.cell).await.map_err(failed)?;
                match head.filter(|head| !head.deleted()) {
                    None => looked.spent,
                    Some(head) => looked.left(m, &head, here).unwrap_or_else(|| {
                        unseen.push(Short(m.cell.id).to_string());
                        false
                    }),
                }
            }
        };
        if moved {
            aborted.moved.push(m.cell);
        }
    }
    for m in &p.cells {
        sweep(d, m.cell).await;
    }
    if !unseen.is_empty() {
        return Err(saying(
            Errno::EIO,
            format!("on a disk that can't be read, so not aborted: {}", unseen.join(", ")),
        ));
    }
    Ok(aborted)
}

/// What [`take_back`] found.
pub(super) enum TakenBack {
    /// The cell is here, offered to no one.
    Kept,
    /// No offer of it stands, in the directories it looked at: its head says where it is.
    NoOffer(Looked),
}

/// The directories of a cell that a look for its offer went over, as they were known when it began:
/// one found since, its disk back, was not looked at.
pub(super) struct Looked {
    copies: Vec<CellCopy>,
    /// Whether every disk was listed by then.
    whole: bool,
    /// Whether an offer was found whose cell had left by then.
    spent: bool,
}

impl Looked {
    /// Whether the directory that `head` names may be on a disk that was out, and an offer in it: its
    /// move may land yet.
    pub(super) fn missed(&self, head: &Head) -> bool {
        let named = |copy: &CellCopy| head.copy == Some(copy_at(&copy.path));
        !self.whole && !self.copies.iter().any(named)
    }

    /// Whether the cell of `m` left the plan's source, as its live `head` says: by the plan, or by
    /// another move before or since. `None` if a disk that was out, on this host of the incarnation
    /// `here`, may have it.
    fn left(&self, m: &Placement, head: &Head, here: u64) -> Option<bool> {
        let named = |copy: &CellCopy| head.copy == Some(copy_at(&copy.path));
        if m.at_target(head) {
            return Some(true);
        }
        if self.copies.iter().any(named) {
            // On this host: its source's, or one it was moved to otherwise, as the plan's target
            // may be, its host another incarnation than the plan names.
            return Some(!m.may_be_from(here));
        }
        match (m.at_source(head), copies::owner(head)) {
            (true, _) if !m.may_be_from(here) => Some(false),
            // Its source opened it again since, which ended the offer.
            (false, _) if m.at_source_token(head) => Some(false),
            (false, Some(_)) => Some(true),
            // The directory that the head names was not looked at. Its move may land yet, whatever
            // another says: the cell may have come back, and the same plan been asked again.
            (true, _) => self.whole.then_some(false),
            // Persistent, at another token since: tokens never go back, so the plan's move can't land.
            (false, None) => (self.whole || self.spent).then_some(true),
        }
    }
}

/// Ends the offer of `cell` that the plan of `plan`, or any if none is said, has standing here. Its
/// [`target::taking`] held.
pub(super) async fn take_back(
    d: &Arc<Daemon>,
    cell: CellId,
    plan: Option<&[u8; 32]>,
) -> Result<TakenBack, Status> {
    let pool = pool(d)?;
    pool.list_rest().await;
    // In this order: what a disk has is known before the disk counts as listed.
    let whole = !pool.partial();
    let copies = pool.copies(cell);
    let mut spent = false;
    for CellCopy { path, state } in &copies {
        if *state != CopyState::Offered {
            continue;
        }
        let _hold = cells::hold_cell_alone(d, path).await.map_err(errno)?;
        let said = HandOver::of(path, OFFERED).await.map_err(errno)?;
        let Some(said) = said.filter(|said| plan.is_none_or(|plan| *plan == said.plan)) else {
            continue;
        };
        if copies::take_back(d, cell, path, &said).await.map_err(errno)?.is_some() {
            return Ok(TakenBack::Kept);
        }
        // The cell left this directory, and may be in another here since, offered again.
        spent = true;
    }
    Ok(TakenBack::NoOffer(Looked { copies, whole, spent }))
}

/// Sweeps `cell`'s directories here ([`copies::sweep`]): what fails is left for the next sweep of
/// them all ([`reap`]).
pub(super) async fn sweep(d: &Arc<Daemon>, cell: CellId) {
    if let Err(err) = copies::sweep(d, cell).await {
        log::warn!("cladefsd: sweeping the directories of cell {cell}, for later: {err}");
    }
}

// Hash the same canonical sequence at source, in transit and on disk. The
// trusted control channel conveys the expected digest separately from data.
async fn piece(
    tx: Option<(&Sender, &Have)>,
    hash: &mut Sha256,
    mut msg: MigrateFileRequest,
) -> Result<(), Status> {
    hash.update(msg.encode_length_delimited_to_vec());
    if let Some((tx, have)) = tx {
        let reused = if have.matches(&msg) {
            let n = msg.bytes.len() as u32;
            msg.bytes = Vec::new();
            n
        } else {
            0
        };
        tx.send(Ok(CellTailChunk { piece: Some(msg), reused, ..Default::default() }))
            .await
            .map_err(|_| stale())?;
    }
    Ok(())
}

enum Pass<'a> {
    Source,
    Send(&'a Sender, &'a Have),
    Staged,
}

async fn walk(root: &Path, pass: Pass<'_>) -> Result<Digest32, Status> {
    let tx = match pass {
        Pass::Send(tx, have) => Some((tx, have)),
        _ => None,
    };
    let mut hash = Sha256::new();
    let live = tx.is_some_and(|(_, have)| have.live);
    if matches!(pass, Pass::Staged)
        && aio::exists(root.join(local_cell::DELETED)).await.map_err(failed)?
    {
        return Err(Status::data_loss("reserved control file in staged cell"));
    }
    let (directories, documents) = super::list_cell(root, live).await.map_err(failed)?;
    for dir in directories {
        piece(tx, &mut hash, MigrateFileRequest { path: format!("{dir}/"), ..Default::default() })
            .await?;
    }
    for (path, len) in documents {
        // Include all staged files in the final check, even ones a correct
        // sender would never send.
        if !matches!(pass, Pass::Staged) && local_cell::disposable_on_handover(&path) {
            continue;
        }
        let full = root.join(&path);
        let f = match aio::File::open(&full).await {
            Err(e) if live && e.kind() == std::io::ErrorKind::NotFound => continue,
            result => result.map_err(failed)?,
        };
        bucket_cell::direct::aio::bypass(&f, &full).await.map_err(failed)?;
        let mut offset = 0;
        loop {
            let n = (len - offset).min(PIECE as u64);
            let mut bytes = vec![0; n as usize];
            if n != 0 {
                bucket_cell::direct::aio::read_at(&f, &mut bytes, offset).await.map_err(failed)?;
            }
            piece(
                tx,
                &mut hash,
                MigrateFileRequest { path: path.clone(), len, offset, bytes, ..Default::default() },
            )
            .await?;
            offset += n;
            if offset == len {
                break;
            }
        }
    }
    Ok(hash.finalize().into())
}

pub(crate) async fn read(d: &Arc<Daemon>, req: ReadCellTailRequest) -> Result<Tail, Status> {
    if req.secret.len() != 32 || req.cell == 0 {
        return Err(invalid());
    }
    let cell = CellId { tenant: req.tenant, id: req.cell };
    let path = cells::managed_cell_dir(d, cell).await.map_err(errno)?;
    let have = Have::decode(&req.have, req.live)?;
    let b = daemon_bucket_on(d).map_err(errno)?;
    let mut revoked = None;
    let hold = if req.live {
        let (mode, epoch, mut stop) = pre_copy::authorized(d, cell, &req.secret)?;
        let acquire = async {
            let h = held(&b, cell).await?.head;
            match mode {
                Mode::Persistent { source_token, .. } => {
                    if h.token != source_token || h.epoch != epoch || h.deleted() || h.shredded {
                        return Err(stale());
                    }
                    let held = cells::pre_copy_hold(d, &path, cell, source_token, epoch)
                        .await
                        .map_err(errno)?;
                    Ok((Some(Box::new(held) as Box<dyn Send>), None))
                }
                Mode::Ephemeral { source_inc, .. } => {
                    if (h.ephemeral_owner != Some(source_inc) && h.promoting != Some(source_inc))
                        || h.end != 0
                        || h.deleted()
                        || h.shredded
                    {
                        return Err(stale());
                    }
                    let held =
                        cells::pre_copy_ephemeral_hold(d, &path, cell).await.map_err(errno)?;
                    Ok((Some(Box::new(held) as Box<dyn Send>), None))
                }
            }
        };
        let live = tokio::select! {
            biased;
            _ = stop.changed() => return Err(stale()),
            result = acquire => result?,
        };
        revoked = Some(stop);
        live
    } else {
        let closed = cells::hold_cell_alone(d, &path).await.map_err(errno)?;
        // Whoever has the plan's key, for as long as its offer stands.
        let id = plan_id(&req.secret);
        let said = HandOver::of(&path, OFFERED).await.map_err(errno)?;
        let said = said.filter(|said| said.plan == id).ok_or_else(stale)?;
        let h = held(&b, cell).await?.head;
        if said.swaps != Some(h.swaps) || h.copy != Some(copy_at(&path)) {
            return Err(stale());
        }
        let ephemeral = copies::owner(&h).is_some();
        let expected_token = (!ephemeral).then_some(h.token);
        validate(d, &path, cell, expected_token, ephemeral).await?;
        (None, Some(closed))
    };
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let versions = peers::formats_on(&d.host)
        .map_err(|err| Status::failed_precondition(format!("handing over cell {cell}: {err}")))?;
    let tracked = d.peers_work.track();
    let daemon = Arc::clone(d);
    drop(d.spawn(async move {
        // Drop the cell hold before notifying revoke that the reader is gone.
        let mut revoked = revoked;
        let (_hold, _tracked) = (hold, tracked);
        let send = async {
            tx.send(Ok(CellTailChunk { versions: Some(versions), ..Default::default() }))
                .await
                .map_err(|_| stale())?;
            let digest = walk(&path, Pass::Send(&tx, &have)).await?;
            let digest = digest.to_vec();
            tx.send(Ok(CellTailChunk { digest, ..Default::default() })).await.map_err(|_| stale())
        };
        // A live copy ends as this host drains, whether or not its reader reads. A closing one goes
        // on, within its limit: its VM is paused, and the target is where it can run again.
        let send = async {
            if req.live {
                let sent = crate::drain::or_started(&daemon, send);
                tokio::time::timeout(Duration::from_secs(300), sent).await
            } else {
                tokio::time::timeout(LIMIT, send).await
            }
        };
        let result = tokio::select! {
            biased;
            _ = async { if let Some(stop) = &mut revoked { stop.changed().await } else { std::future::pending().await } } => return,
            result = send => result,
        };
        if let Ok(Err(err)) = result {
            // A cancelled receiver has no one left to notify.
            let _ = tx.try_send(Err(err));
        }
    }));
    Ok(tokio_stream::wrappers::ReceiverStream::new(rx))
}

/// Copies the files of the cell of `m` at `peer` into the directory at `into`, but for the pieces
/// `have` says it has: those of the closed cell, of the digest `expected`, or, if none is, of the
/// live one as they are now. The directory is no cell's before the hand-over moves one to it: so a
/// drain ends the copy, whatever `peer` does, and the cell stays with its source.
async fn pull(
    d: &Daemon,
    placed: (&Plan, &Placement),
    peer: &str,
    expected: Option<&Digest32>,
    into: (&Path, Vec<u8>),
) -> Result<Counts, Status> {
    crate::drain::or_started(d, pull_all(d, placed, peer, expected, into)).await
}

async fn pull_all(
    d: &Daemon,
    (p, m): (&Plan, &Placement),
    peer: &str,
    expected: Option<&Digest32>,
    (into, have): (&Path, Vec<u8>),
) -> Result<Counts, Status> {
    use local_cell::{Dir as _, File as _};
    let (mut client, _channel) = super::client(d, peer).map_err(errno)?;
    let mut stream = super::within(
        LIMIT,
        client.read_cell_tail(ReadCellTailRequest {
            tenant: m.cell.tenant,
            cell: m.cell.id,
            site: peers::site_on(d).to_owned(),
            secret: if expected.is_some() { p.key } else { p.live }.to_vec(),
            live: expected.is_none(),
            have,
        }),
    )
    .await?;
    let first = stream.message().await?.ok_or_else(stale)?;
    peers::check_migration_formats(m.cell.id, first.versions)?;
    let dir = host_fs::blocking_async(|| local_cell::HostDir::new_on(d.host.local(), into))
        .await
        .map_err(failed)?;
    let mut seen = std::collections::BTreeSet::new();
    let mut counts = Counts::default();
    let mut hash = Sha256::new();
    let mut pieces = 0..MAX_PIECES;
    loop {
        let chunk = stream.message().await?.ok_or_else(stale)?;
        let Some(msg) = chunk.piece else {
            if chunk.digest.len() != 32
                || chunk.reused != 0
                || expected.is_some_and(|digest| chunk.digest != digest.as_slice())
                || (counts.reused == 0 && chunk.digest != hash.finalize().as_slice())
                || stream.message().await?.is_some()
            {
                return Err(Status::data_loss("cell tail digest mismatch"));
            }
            break;
        };
        if pieces.next().is_none()
            || msg.path.len() > 512
            || msg.path.split('/').count() > 8
            || msg.migration != 0
            || !msg.holes.is_empty()
        {
            return Err(invalid());
        }
        if counts.reused == 0 && chunk.reused == 0 {
            hash.update(msg.encode_length_delimited_to_vec());
        }
        seen.insert(msg.path.clone());
        let n = pre_copy::piece_len(&msg, chunk.reused)?;
        counts.reused += u64::from(chunk.reused);
        counts.sent += msg.bytes.len() as u64;
        host_fs::blocking_async(|| {
            let last = !msg.path.ends_with('/') && msg.offset.checked_add(n) == Some(msg.len);
            let name = msg.path.clone();
            // A reference needs no write, except to reconcile a file's length
            // on its first piece. Never take its bytes on trust: the closed
            // manifest below covers the actual reconstructed files.
            if chunk.reused == 0 || msg.offset == 0 {
                target::write(&dir, msg)?;
            }
            if last {
                dir.open(&name, false).map_err(failed)?.sync().map_err(failed)?;
            }
            Ok::<_, Status>(())
        })
        .await?;
    }
    pre_copy::prune(&dir, &seen).await?;
    drop(dir);
    // What was reused, and what was written, as it is on the disk now.
    if let Some(expected) = expected
        && walk(into, Pass::Staged).await? != *expected
    {
        return Err(Status::data_loss("staged cell differs from source"));
    }
    Ok(counts)
}

/// Brings the cells of the plan `req` from `peer`, of the files of `digests`, and moves each here
/// by its offer: returns the receipt that ends the hand-over of the memory that goes with them, and
/// the bytes sent and reused. Asked again, it moves those it hasn't yet.
pub(crate) async fn receive(
    d: &Arc<Daemon>,
    req: Option<CellHandover>,
    peer: String,
    digests: Vec<Vec<u8>>,
    offers: Vec<Offer>,
) -> Result<(Vec<u8>, u64, u64), Status> {
    #[cfg(madsim)]
    if d.migrations.fault.armed() == Some(super::TargetFault::FileUnanswered) {
        std::future::pending::<()>().await;
    }
    let p = Plan::decode(req.as_ref())?;
    let digests: Result<Vec<Digest32>, _> = digests.into_iter().map(TryInto::try_into).collect();
    let digests = digests.map_err(|_| invalid())?;
    if digests.len() != p.cells.len() {
        return Err(invalid());
    }
    if offers.len() != p.cells.len() {
        return Err(saying(
            Errno::EINVAL,
            "a hand-over takes the offer of each of its cells, as its source's start returned them"
                .to_owned(),
        ));
    }
    if offers.iter().any(|offer| offer.copy <= cladefs_core::copies::UNNAMED) {
        return Err(invalid());
    }
    peers::check_on(d, std::slice::from_ref(&peer)).map_err(errno)?;
    let daemon = d.clone();
    let installed = receipt(&p, &digests);
    let coming: Vec<_> = (p.cells.iter().zip(digests).zip(offers))
        .map(|((&placement, digest), offer)| Coming { placement, digest, offer })
        .collect();
    let n = target::to_the_end(d, async move {
        let accepted = accept(&daemon, &p, &peer, &coming).await;
        if accepted.is_err() {
            // What an offer that ended left here goes now; what may move yet stays.
            for m in &p.cells {
                sweep(&daemon, m.cell).await;
            }
        }
        accepted
    })
    .await?;
    Ok((installed.to_vec(), n.sent, n.reused))
}

/// A cell of a plan, as its source offers it.
struct Coming {
    placement: Placement,
    digest: Digest32,
    offer: Offer,
}

/// A cell of a plan, staged here whole and synced: its move is all it lacks.
struct Staged<'a> {
    coming: &'a Coming,
    path: PathBuf,
    disk: Arc<ManagedDisk>,
    _hold: AloneHold,
}

async fn accept(
    d: &Arc<Daemon>,
    p: &Plan,
    peer: &str,
    coming: &[Coming],
) -> Result<Counts, Status> {
    // The directory staged here is this host's, whose incarnation the cell's head is to name.
    let here = cladefs_core::ephemeral_host::incarnation_on(&d.host);
    if p.cells.iter().any(|m| m.is_ephemeral() && m.target_incarnation() != here) {
        return Err(saying(Errno::EINVAL, "the plan moves its cells to another host".to_owned()));
    }
    #[cfg(madsim)]
    if let Some(super::TargetFault::Refuses(refusal)) = d.migrations.fault.armed() {
        return Err(errno(refusal));
    }
    let b = daemon_bucket_on(d).map_err(errno)?;
    pool(d)?.list_rest().await;
    let mut guards = Vec::new();
    for m in &p.cells {
        let taking = target::taking(d, m.cell).await;
        guards.push((taking, pool(d)?.reserve_cell(m.cell).map_err(errno)?));
    }
    // Every one before the first moves, so that what a copy fails by moves none.
    let (mut counts, mut staged) = (Counts::default(), Vec::new());
    for c in coming {
        staged.extend(stage(d, &b, p, peer, c, &mut counts).await?);
    }
    // One that fails here leaves whole copies that are no cell's, and no one's hold on them.
    if bucket_cell::buggify!(0.3) {
        return Err(Status::unavailable("buggify: failed before its moves"));
    }
    #[cfg(madsim)]
    d.migrations.fault.hold_while(super::TargetFault::BeforeMoves).await;
    // A target held up here has all it needs, and nothing of the cells yet.
    if bucket_cell::buggify!(0.25) {
        bucket_cell::buggify::hold(MOVE_HOLD).await;
    }
    if staged.iter().any(|s| !s.disk.accepts_new_cells()) {
        return Err(Status::resource_exhausted("hand-over disk no longer takes cells"));
    }
    let moves = staged.iter().map(|s| moved(&b, p, s));
    let moves = futures::future::join_all(moves).await;
    #[cfg(madsim)]
    if d.migrations.fault.armed() == Some(super::TargetFault::AfterAccept) {
        return Err(Status::unavailable("interrupted after its moves"));
    }
    // Those that landed are the cells, whatever the others came to.
    let mut done = Ok(());
    for (s, landed) in staged.iter().zip(moves) {
        let adopted = match landed {
            Ok(held) => adopted(d, &b, s, held).await,
            Err(err) => Err(err),
        };
        done = done.and(adopted);
    }
    done.map(|()| counts)
}

/// Stages the cell `c` here for its move, `counts` what that took: none if it moved here before,
/// the answer lost.
async fn stage<'a>(
    d: &Arc<Daemon>,
    b: &ObjectBucket,
    p: &Plan,
    peer: &str,
    c: &'a Coming,
    counts: &mut Counts,
) -> Result<Option<Staged<'a>>, Status> {
    let (pool, m) = (pool(d)?, &c.placement);
    let found = held(b, m.cell).await?;
    let head = &found.head;
    let copies = pool.copies(m.cell);
    if copies.iter().any(|copy| Some(copy_at(&copy.path)) == head.copy) {
        if !m.at_target(head) {
            return Err(stale());
        }
        copies::settle(d, m.cell).await.map_err(errno)?.ok_or_else(stale)?;
        forget_own_peer(d, b, m, &found).await;
        return Ok(None);
    }
    if !c.offer.is_live(head) || !m.at_source(head) {
        return Err(offer_ended(m.cell));
    }
    refuse_a_cell_here(&copies).await?;
    let offered = Some(c.offer.swaps);
    let said =
        HandOver { plan: p.id, swaps: offered, target: m.target_incarnation(), digest: c.digest };
    // One staged whole for the same offer, by a call whose move failed, or a daemon before: not
    // one whose removal ([`discard`]) was cut short, which took its description first.
    for CellCopy { path, state } in copies {
        if state != CopyState::Staged || pre_copy::has(d, m.cell, &path) {
            continue;
        }
        let hold = cells::hold_cell_alone(d, &path).await.map_err(errno)?;
        if HandOver::of(&path, STAGED).await.map_err(errno)?.as_ref() == Some(&said)
            && cells::exists(&path.join(local_cell::DESCRIPTION)).await.map_err(errno)?
        {
            let disk = pool.disk_of(&path).ok_or_else(stale)?;
            return Ok(Some(Staged { coming: c, path, disk, _hold: hold }));
        }
    }
    let Scratch { path, disk, hold, have, .. } = match pre_copy::take(d, m.cell, p.live) {
        Some(scratch) => scratch,
        None => Scratch::new(d, p, m).await?,
    };
    let bringing = async {
        // A step of the target's failing with the errno given, as its disk's would.
        fail::fail_point!("cladefsd::staging_handover", |errno| {
            let errno = errno.expect("cladefsd::staging_handover=return(ERRNO)");
            Err(failed(Errno::from_raw(errno.parse().expect("an errno's number"))))
        });
        let pulled = pull(d, (p, m), peer, Some(&c.digest), (&path, have));
        let pulled = tokio::time::timeout(LIMIT, pulled).await;
        counts.add(pulled.map_err(|_| Status::deadline_exceeded("staging cell tail"))??);
        settle_in(d, m, &path).await?;
        mark(d, &path, STAGED, said).await?;
        #[cfg(madsim)]
        if d.migrations.fault.armed() == Some(super::TargetFault::MarkedStaged) {
            d.migrations.fault.hold_while(super::TargetFault::MarkedStaged).await;
            return Err(Status::unavailable("interrupted as it marked the copy staged"));
        }
        // Its marker there, and its directory's sync failed.
        if bucket_cell::buggify!(0.2) {
            return Err(Status::unavailable("buggify: failed as it marked the copy staged"));
        }
        Ok(())
    };
    if let Err(err) = bringing.await {
        discard(d, m.cell, &path).await;
        return Err(err);
    }
    Ok(Some(Staged { coming: c, path, disk, _hold: hold }))
}

/// `EEXIST` if one of `copies` is a cell's directory that no hand-over left: it would be found
/// where the moved cell is meant.
async fn refuse_a_cell_here(copies: &[CellCopy]) -> Result<(), Status> {
    for CellCopy { path, state } in copies {
        if *state == CopyState::Cell && cells::exists(path).await.map_err(errno)? {
            return Err(errno(Errno::EEXIST));
        }
    }
    Ok(())
}

/// Removes the directory at `path`, held, that a hand-over of `cell` made here and gave up: what
/// fails is left for the sweep, which its hold keeps off until then.
async fn discard(d: &Daemon, cell: CellId, path: &Path) {
    let removed = match d.disk_pool() {
        Some(pool) => copies::remove(d, pool, cell, path).await,
        None => Err(Errno::ENOTSUP),
    };
    if let Err(err) = removed {
        log::warn!("cladefsd: dropping {}, for later: {err}", path.display());
    }
}

/// Makes the files at `path`, just as the source's of the cell of `m`, this host's cell's: checked,
/// placed at its token, or for an ephemeral cell, at none, and all of them durable.
async fn settle_in(d: &Daemon, m: &Placement, path: &Path) -> Result<(), Status> {
    match m.mode {
        Mode::Persistent { source_token, target_token } => {
            validate(d, path, m.cell, Some(source_token), false).await?.check(m)?;
            host_fs::blocking_async(|| {
                local_cell::place_host_local_on(d.host.local(), path, target_token, false)
            })
            .await
            .map_err(failed)?;
            validate(d, path, m.cell, Some(target_token), false).await?;
        }
        Mode::Ephemeral { .. } => {
            validate(d, path, m.cell, None, true).await?.check(m)?;
            host_fs::blocking_async(|| {
                local_cell::forget_promote_prepared_token_on(d.host.local(), path)
            })
            .await
            .map_err(failed)?;
        }
    }
    target::sync_tree(path).await.map_err(failed)
}

/// Moves the cell `s` here: the one write of its head that a hand-over makes.
async fn moved(b: &ObjectBucket, p: &Plan, s: &Staged<'_>) -> Result<head::Held, Status> {
    let Coming { placement: m, digest, offer } = s.coming;
    let (holder, token) = match m.mode {
        Mode::Persistent { target_token, .. } => (holder(&p.key, digest)?, target_token),
        Mode::Ephemeral { target_inc, .. } => (target_inc, 0),
    };
    let target = Target { holder, token, copy: copy_at(&s.path) };
    move_cell(b, m.cell, offer, target).await.map_err(|err| match err {
        bucket_cell::Error::Stale | bucket_cell::Error::NoCell => offer_ended(m.cell),
        bucket_cell::Error::Decommissioned(_) => {
            saying(Errno::ESTALE, format!("moving cell {}: {err}", m.cell))
        }
        err => status(format_args!("moving cell {}", m.cell), err),
    })
}

/// Has the directory of `s`, which `landed`, its head, names, be the cell's here.
async fn adopted(
    d: &Arc<Daemon>,
    b: &ObjectBucket,
    s: &Staged<'_>,
    landed: head::Held,
) -> Result<(), Status> {
    let m = &s.coming.placement;
    copies::unmark(d, pool(d)?, m.cell, &s.path, STAGED).await.map_err(errno)?;
    forget_own_peer(d, b, m, &landed).await;
    Ok(())
}

/// Takes this host out of `found`, the head of the cell of `m`, moved here, as the backup peer of
/// its writer before, if it restarted since: a cluster of two, whose target is its source's peer.
/// What that daemon kept went with it, and the cell's whole log is on this host's disk, checked
/// against the source's digest. Another host's stays until the log is uploaded (review #1540 #6492).
/// Done as the cell moves, or as its move is asked for again; an opening before that is refused
/// (board 19672).
async fn forget_own_peer(d: &Daemon, b: &ObjectBucket, m: &Placement, found: &head::Held) {
    let (Some(address), Some(store)) = (peers::address_on(d), d.peer_wal_store()) else { return };
    let peer = found.head.wal_peer.as_ref().filter(|_| !m.is_ephemeral());
    if peer.is_some_and(|peer| peer.addr == address && peer.incarnation != store.incarnation()) {
        let next = Head { wal_peer: None, ..found.head.clone() };
        // Best-effort CAS clear: if another holder already took the cell, leave it alone.
        let _ = head::swap(b, m.cell, found, next).await;
    }
}

pub(crate) async fn check(d: &Arc<Daemon>, req: CheckCellHandoverRequest) -> Result<(), Status> {
    let cell = CellId { tenant: req.tenant, id: req.cell };
    let path = cells::managed_cell_dir(d, cell).await.map_err(errno)?;
    #[cfg(any(target_os = "linux", madsim))]
    if !d.ram_exports().received(&req.receiver, cell.tenant) {
        return Err(Status::failed_precondition("receiver is no longer live"));
    }
    #[cfg(not(any(target_os = "linux", madsim)))]
    if !req.receiver.is_empty() {
        return Err(stale());
    }
    // The cell's move landed before the first open. StatCell
    // needs that opening's first state, even for an idle SQLite cell.
    // Check the installed placement directly, also when a VM has it open.
    host_fs::blocking_async(|| {
        let ephemeral = local_cell::host_ephemeral(&path).map_err(failed)?;
        let token = local_cell::host_token(&path).map_err(failed)?;
        // `Plan::decode` enforces `target_token > 0` for persistent placements and `0` for
        // ephemeral placements (`confirmed()` passes `token = 0` for `Mode::Ephemeral`; board
        // 19194).
        let placement_ok = if req.token == 0 {
            ephemeral && token.is_none()
        } else {
            !ephemeral && token == Some(req.token)
        };
        if local_cell::host_cell(&path).map_err(failed)? != cell
            || !placement_ok
            || local_cell::deleting_host(&path).map_err(failed)?
        {
            return Err(stale());
        }
        Ok(())
    })
    .await
}

#[cfg(any(target_os = "linux", madsim))]
pub(crate) async fn confirmed(
    d: &Arc<Daemon>,
    req: &CellHandover,
    peer: &str,
    receiver: &[u8],
) -> Result<(), Status> {
    let p = Plan::decode(Some(req))?;
    let b = daemon_bucket_on(d).map_err(errno)?;
    let (mut client, _channel) = super::client(d, peer).map_err(errno)?;
    for m in p.cells {
        if !m.at_target(&held(&b, m.cell).await?.head) {
            return Err(stale());
        }
        let token = match m.mode {
            Mode::Persistent { target_token, .. } => target_token,
            Mode::Ephemeral { .. } => 0,
        };
        super::within(
            LIMIT,
            client.check_cell_handover(CheckCellHandoverRequest {
                site: peers::site_on(d).to_owned(),
                tenant: m.cell.tenant,
                cell: m.cell.id,
                token,
                receiver: receiver.to_vec(),
            }),
        )
        .await?;
    }
    Ok(())
}

/// Keep a real peer stream open without consuming its first message.
/// The one-slot channel must unblock on revocation even if no one reads.
#[cfg(madsim)]
pub async fn stalled_pre_copy(
    d: &Arc<Daemon>,
    plan: CellHandover,
) -> Result<impl Fn() -> bool + Send + use<>, Status> {
    let p = Plan::decode(Some(&plan))?;
    let first = p.cells.first().ok_or_else(invalid)?.cell;
    let stream = read(
        d,
        ReadCellTailRequest {
            live: true,
            tenant: first.tenant,
            cell: first.id,
            secret: p.live.to_vec(),
            site: peers::site_on(d).to_owned(),
            have: vec![],
        },
    )
    .await?
    .into_inner();
    Ok(move || stream.is_closed())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The directory that the head names is on a disk that couldn't be read, or was looked at: an
    /// abort says that the cell stays only in the second case, whatever a spent offer in another of
    /// its directories says. The move of an offer it didn't see may land yet.
    #[test]
    fn an_abort_says_nothing_of_a_directory_it_did_not_see() {
        const HERE: u64 = 5;
        let cell = CellId { tenant: 0, id: 9 };
        let copy = |copy, state| CellCopy {
            path: cladefs_core::copies::path(Path::new("/cells"), cell, copy),
            state,
        };
        let ephemeral = Mode::Ephemeral { source_inc: HERE, target_inc: 6 };
        let persistent = Mode::Persistent { source_token: 10, target_token: 12 };
        for (mode, owner) in [(ephemeral, Some(HERE)), (persistent, None)] {
            let m = Placement { cell, committed: 0, writer_epoch: 0, mode };
            let head =
                Head { copy: Some(70), ephemeral_owner: owner, token: 10, ..Head::default() };
            for spent in [false, true] {
                let left = copy(80, CopyState::Offered);
                let blind = Looked { copies: vec![left.clone()], whole: false, spent };
                assert_eq!(blind.left(&m, &head, HERE), None, "spent: {spent}");
                let copies = vec![left, copy(70, CopyState::Cell)];
                let seen = Looked { copies, whole: false, spent };
                assert_eq!(seen.left(&m, &head, HERE), Some(false), "spent: {spent}");
            }
        }
    }

    /// The plan's target was given up, and another hand-over moved the cell to the same machine, by
    /// then another incarnation's host, which has its directory: an abort of the plan asked there
    /// says that the cell left its source.
    #[test]
    fn an_abort_where_another_move_took_the_cell_says_that_it_left() {
        const HERE: u64 = 8;
        let cell = CellId { tenant: 0, id: 9 };
        let mode = Mode::Ephemeral { source_inc: 5, target_inc: 6 };
        let m = Placement { cell, committed: 0, writer_epoch: 0, mode };
        let head = Head { copy: Some(70), ephemeral_owner: Some(HERE), ..Head::default() };
        let path = cladefs_core::copies::path(Path::new("/cells"), cell, 70);
        let copies = vec![CellCopy { path, state: CopyState::Cell }];
        let looked = Looked { copies, whole: true, spent: false };
        assert_eq!(looked.left(&m, &head, HERE), Some(true));
    }
}
