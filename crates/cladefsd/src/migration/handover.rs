// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The hand-over of a closed cell to another host, persistent or ephemeral: one plan, one cell
//! (`spec_models::handover`).
//!
//! 1. The source closes the cell and offers it ([`start`]): durably marks its directory `offered`,
//!    and says what a move of the cell needs ([`bucket_cell::head::handover::Offer`]) and its files'
//!    digest. It writes nothing to the bucket. An offer is good for one move, and any write of the
//!    cell's head ends it.
//! 2. The target brings the cell into a directory of its own, `<CELL>.<COPY>` of a copy it draws,
//!    marked `staged` from before its first file ([`receive`]): checks the digest, syncs it.
//! 3. Then it moves the cell: one conditional write of its head, from the offer's to its own copy.
//!    The manager asks again until it has, or has the source keep it ([`abort`]).
//! 4. The source removes the directory it gave ([`finish`]).
//!
//! A VM's cells move at the same time, a plan each, and its manager puts right what becomes of some
//! and not of others (`spec_models::vm_move`).
//!
//! Nothing completes a move after its write, nor recovers one: the head says which directory is the
//! cell, and one sweep removes the others ([`copies`]).

use super::{COUNTS, PIECE, count, files, status, target};
use crate::{
    Daemon,
    cells::{self, AloneHold},
    control::{proto::CellHandover, saying, status as errno},
    copies,
    disks::{CellCopy, CopyState, DiskPool, ManagedDisk},
    peers::{
        self,
        proto::{CellTailChunk, MigrateFileRequest, ReadCellTailRequest},
    },
    storage::daemon_bucket_on,
};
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
    sync::Arc,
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
    if !interrupted(d) {
        copies::sweep_all(d).await;
    }
}

/// Whether `TargetFault::AfterAccept` is armed: nothing sweeps then, so that a test of a crash right
/// after a move finds what that left once the target restarts (board 19223).
fn interrupted(d: &Daemon) -> bool {
    #[cfg(madsim)]
    return d.migrations.fault.armed() == Some(super::TargetFault::AfterAccept);
    #[cfg(not(madsim))]
    {
        let _ = d;
        false
    }
}

type Digest32 = [u8; 32];
type Sender = tokio::sync::mpsc::Sender<Result<CellTailChunk, Status>>;
pub(crate) type Tail = tokio_stream::wrappers::ReceiverStream<Result<CellTailChunk, Status>>;
// Bound even an endless stream of empty entries. At 1 MiB per full
// piece this leaves 64K entries in addition to the 64 GiB byte limit.
const MAX_PIECES: usize = 128 << 10;
const LIMIT: Duration = Duration::from_secs(30);
/// How long a simulated target may be held up between staging its cell and moving it.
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

/// The hand-over of one cell.
pub(crate) struct Plan {
    /// What a live copy's reads are allowed by.
    live: [u8; 32],
    /// What the closed cell's reads are.
    pub(crate) key: [u8; 32],
    /// What the plan's markers name it by ([`HandOver::plan`]).
    id: [u8; 32],
    pub(crate) cell: CellId,
    mode: Mode,
    committed: u64,
    writer_epoch: u64,
}

/// The digest of a plan's `key`, which its markers have: the key itself is a secret.
fn plan_id(key: &[u8]) -> [u8; 32] {
    Sha256::digest(key).into()
}

impl Plan {
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn decode(req: Option<&CellHandover>) -> Result<Self, Status> {
        let req = req.ok_or_else(invalid)?;
        let c = match req.cells.as_slice() {
            [cell] => cell,
            [] => return Err(invalid()),
            [_, _, ..] => {
                let said = "a hand-over moves one cell: give each of a VM's a plan of its own, and \
                            move them at the same time";
                return Err(saying(Errno::EINVAL, said.to_owned()));
            }
        };
        if req.secret.len() != 32 || req.secret.iter().all(|&v| v == 0) || c.cell == 0 {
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
            Mode::Ephemeral { source_inc: c.source_incarnation, target_inc: c.target_incarnation }
        } else {
            if c.source_token == 0
                || c.source_token >= c.target_token
                || (c.committed != 0 && c.writer_epoch == 0)
            {
                return Err(invalid());
            }
            Mode::Persistent { source_token: c.source_token, target_token: c.target_token }
        };
        let key: [u8; 32] = Sha256::digest(req.encode_to_vec()).into();
        Ok(Self {
            live: pre_copy::key(req),
            key,
            id: plan_id(&key),
            cell: CellId { tenant: req.tenant, id: c.cell },
            mode,
            committed: c.committed,
            writer_epoch: c.writer_epoch,
        })
    }

    /// Refuses a plan that names another host than this one as the target of its ephemeral cell: its
    /// source, asked by mistake, or one at the address of a host that was lost, whose incarnation
    /// the cell's head would name (board 19633). A persistent one's tokens name no host.
    fn names_as_target(&self, d: &Daemon) -> Result<(), Status> {
        match self.mode {
            Mode::Ephemeral { target_inc, .. } if target_inc != incarnation(d) => {
                Err(saying(Errno::ESTALE, "the plan moves its cell to another host".to_owned()))
            }
            Mode::Ephemeral { .. } | Mode::Persistent { .. } => Ok(()),
        }
    }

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
                    head.ephemeral_owner == Some(source_inc) && head.end == 0
                }
            }
    }

    /// Whether `head` has a persistent cell at the plan's source's token, whoever wrote it since.
    fn at_source_token(&self, head: &Head) -> bool {
        let source = |source_token| head.ephemeral_owner.is_none() && head.token == source_token;
        matches!(self.mode, Mode::Persistent { source_token, .. } if source(source_token))
    }

    /// Whether `head` has the cell where the plan moves it to.
    fn at_target(&self, head: &Head) -> bool {
        let whole = !head.deleted() && !head.shredded;
        whole
            && match self.mode {
                Mode::Persistent { target_token, .. } => {
                    head.ephemeral_owner.is_none() && head.token == target_token
                }
                Mode::Ephemeral { target_inc, .. } => {
                    head.ephemeral_owner == Some(target_inc) && head.end == 0
                }
            }
    }

    /// A new copy for the cell to move to, which says that it was made for the plan
    /// ([`Self::is_copy`]).
    fn draw_copy(&self) -> u64 {
        loop {
            let copy = self.copy_of(cladefs_core::copies::draw());
            if copy > cladefs_core::copies::UNNAMED {
                return copy;
            }
        }
    }

    /// The copy of the plan's with the upper half of `drawn`, its lower half a digest of that and of
    /// the plan.
    fn copy_of(&self, drawn: u64) -> u64 {
        const UPPER: u64 = !(u32::MAX as u64);
        let upper = drawn & UPPER;
        let digest: Digest32 = Sha256::new()
            .chain_update(b"moved-cell-copy")
            .chain_update(self.live)
            .chain_update(upper.to_le_bytes())
            .finalize()
            .into();
        upper | (u64::from_le_bytes(*digest.first_chunk().expect("a digest's length")) & !UPPER)
    }

    /// Whether `copy` was drawn for the plan: any other is taken for it once in 2^32.
    fn is_copy(&self, copy: u64) -> bool {
        self.copy_of(copy) == copy
    }

    /// Whether the plan moved the cell to where `head` has it. A head at its target's token says no
    /// more than that something took the cell at it: a `CreateCell` there does too, without the
    /// commits that the source alone had. The copy tells them apart for as long as the cell is in
    /// it, whoever opened it since.
    fn moved(&self, head: &Head) -> bool {
        self.at_target(head) && head.copy.is_some_and(|copy| self.is_copy(copy))
    }

    /// Checks the closed log that recovering a copy came to, `committed` its last commit: a
    /// hand-over's quiesced one is a lower bound on it. Detach drains outstanding ordered commits and
    /// relocation can advance it too. The source's writer epoch fences intervening takes. The digest
    /// binds the destination to the complete closed log, byte for byte.
    fn check_log(&self, committed: u64) -> Result<(), Status> {
        if committed < self.committed {
            return Err(Status::data_loss(format!(
                "recovered through commit {committed}, need quiesced commit {}",
                self.committed
            )));
        }
        Ok(())
    }
}

/// This host's incarnation, which names it as an ephemeral cell's.
fn incarnation(d: &Daemon) -> u64 {
    cladefs_core::ephemeral_host::incarnation_on(&d.host)
}

fn pool(d: &Daemon) -> Result<&Arc<DiskPool>, Status> {
    d.disk_pool().ok_or_else(|| errno(Errno::ENOTSUP))
}
async fn held(b: &ObjectBucket, c: CellId) -> Result<head::Held, Status> {
    let read =
        head::read(b, c).await.map_err(|refused| failed(bucket_cell::Error::from(refused)))?;
    read.into_held().map_err(failed)?.ok_or_else(stale)
}

/// Checks the copy of cell `c` at `path`, and returns the last commit that recovering it comes to.
async fn validate(
    d: &Daemon,
    path: &Path,
    c: CellId,
    expected_token: Option<u64>,
    ephemeral: bool,
) -> Result<u64, Status> {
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
        Ok(r.last_commit_held().or(r.start()).map_or(0, extent_frame::segment::epoch_of))
    })
    .await
}

/// Refuses the cell directory at `path` if a build before left it half promoted: moved, no host could
/// open the cell.
async fn refuse_half_promoted(path: &Path) -> Result<(), Status> {
    match cladefs_core::open_cell::half_promoted(path).await.map_err(failed)? {
        true => Err(errno(Errno::EBUSY)),
        false => Ok(()),
    }
}

/// Closes the cell of the plan `req` and offers it to its target: returns its files' digest, and the
/// offer, both of which the target needs to [`receive`] it. Asked again, it returns the same.
pub(crate) async fn start(
    d: &Arc<Daemon>,
    req: Option<CellHandover>,
) -> Result<(Digest32, Offer), Status> {
    let p = Plan::decode(req.as_ref())?;
    pre_copy::revoke(d, &p).await;
    peers::check_on(d, &[]).map_err(errno)?;
    let b = daemon_bucket_on(d).map_err(errno)?;
    // Held by the abort too, while it looks for the cell's offer.
    let _taking = target::taking_cancelable(d, p.cell).await.map_err(errno)?;
    let path = cells::managed_cell_dir(d, p.cell).await.map_err(errno)?;
    offer(d, &b, &p, &path).await
}

/// Offers the cell of `p`, closed, its directory at `path`: it stays closed until its offer ends
/// ([`copies::reclaim`]).
async fn offer(
    d: &Arc<Daemon>,
    b: &ObjectBucket,
    p: &Plan,
    path: &Path,
) -> Result<(Digest32, Offer), Status> {
    let _hold = cells::hold_cell_alone(d, path).await.map_err(errno)?;
    refuse_half_promoted(path).await?;
    let mut current = cladefs_core::caller::until_gone(held(b, p.cell))
        .await
        .ok_or_else(|| errno(Errno::ECONNABORTED))??;
    let mut offer = Offer::of(&current.head).map_err(|_| stale())?;
    if offer.copy != copy_at(path) || !p.at_source(&current.head) {
        return Err(stale());
    }
    if d.host.local().has_uncertain_head_write(p.cell) {
        // A cut-short uploader on this host abandoned an in-flight `<C>head` PUT that may still be
        // on the wire against `current`'s generation. Fence it with a conditional generation-bumping
        // swap before issuing an offer so the delayed PUT cannot invalidate it with `ESTALE`
        // (review #2118 #8483).
        let next = current.head.clone();
        match head::swap(b, p.cell, &current, next).await {
            Ok(swapped) => {
                current = swapped;
                d.host.local().clear_uncertain_head_write(p.cell);
            }
            Err(bucket_cell::Error::Fenced) => {
                // `<C>head` already advanced past the abandoned PUT's generation; re-read it and
                // re-verify ownership below.
                current = held(b, p.cell).await?;
                d.host.local().clear_uncertain_head_write(p.cell);
            }
            Err(err) => return Err(failed(err)),
        }
        offer = Offer::of(&current.head).map_err(|_| stale())?;
        if offer.copy != copy_at(path) || !p.at_source(&current.head) {
            return Err(stale());
        }
    }
    let head = current.head;
    // Clear any lingering `STAGED` marker before offering this directory (e.g. if `copies::settle`
    // returned `path` after hitting `EBUSY` on a concurrent background sweep that then failed a
    // head read and released `path` with `STAGED` intact): `head` already names `path` on this
    // host, so `STAGED` is obsolete and must never coexist with `OFFERED` or survive into
    // `CopyState::Cell`/`CopyState::Left`.
    let pool = pool(d)?;
    if pool.state(p.cell, path) == Some(CopyState::Staged) {
        copies::unmark(d, pool, p.cell, path, STAGED).await.map_err(errno)?;
    } else if cells::exists(&path.join(STAGED)).await.map_err(errno)? {
        copies::remove_stale_staged(d, path).await.map_err(errno)?;
    }
    // Whichever commit the plan names: what the cell answered for since, or before a cold move,
    // whose plan names none, only this host knows it lost.
    cells::check_whole(d, path).await.map_err(|err| Status::data_loss(err.to_string()))?;
    offer.whole_through =
        host_fs::blocking_async(|| d.host.local().whole_through(path, offer.copy, &head)).await;
    let standing = HandOver::of(path, OFFERED).await.map_err(errno)?;
    if let Some(said) = standing.filter(|said| said.swaps == Some(offer.swaps)) {
        // One offer at a time: which move a head's write was tells no one but its target.
        if said.plan != p.id {
            return Err(saying(
                Errno::EBUSY,
                format!("cell {} is offered by another hand-over, not aborted yet", p.cell),
            ));
        }
        // Read, and not durable yet perhaps, if the call that wrote it failed as it synced it.
        let digest = said.digest;
        mark(d, path, OFFERED, said).await?;
        return Ok((digest, offer));
    }
    let token = match p.mode {
        Mode::Persistent { source_token, .. } => Some(source_token),
        Mode::Ephemeral { .. } => None,
    };
    p.check_log(validate(d, path, p.cell, token, p.is_ephemeral()).await?)?;
    let digest = walk(path, Pass::Source).await?;
    let target = p.target_incarnation();
    let said = HandOver { plan: p.id, swaps: Some(offer.swaps), target, digest };
    // Known as offered from before it is marked, so that a marker whose writing failed half-way
    // is taken out by the next opening ([`copies::reclaim`]) rather than refuse every one.
    pool.set(p.cell, path, CopyState::Offered);
    mark(d, path, OFFERED, said).await?;
    count(&COUNTS.offered, 1);
    Ok((digest, offer))
}

/// Writes `said` as the marker `name` of the directory at `path`, durably.
async fn mark(d: &Daemon, path: &Path, name: &'static str, said: HandOver) -> Result<(), Status> {
    let (local, dir) = (Arc::clone(d.host.local()), path.to_owned());
    cells::blocking(move || said.write_on(&local, &dir, name)).await.map_err(errno)
}

fn holder(key: &[u8], digest: &Digest32) -> Result<u64, Status> {
    let hash = Sha256::new().chain_update(key).chain_update(digest).finalize();
    Ok(u64::from_le_bytes(hash.first_chunk().copied().ok_or_else(invalid)?))
}

/// Removes the directory that the plan `req` moved its cell from, the source asked once the target has
/// the cell: what the bucket lacks of a persistent one's commits is the target's to upload, and would
/// here only fail a drain (board 19949). Done once it is gone for good, or if there is none.
///
/// Its marker names the plan, so that however late this is asked, it takes no other directory: not
/// that of a cell which came back since. Commits that never left it, for the bucket or a Peer WAL
/// backup, go with it, if it was no move of the plan's that took the cell, but a `CreateCell`
/// elsewhere: which it was, only the target knows.
/// Refused, nothing removed: `EBUSY` while the cell may move yet, `EAGAIN` while the directory is in
/// use, `ESTALE` if it is kept as the host that got the cell was decommissioned, or if there is none
/// of the plan's, and the cell didn't move, or is on this host, as on its target.
pub(crate) async fn finish(d: &Arc<Daemon>, req: Option<CellHandover>) -> Result<(), Status> {
    let p = Plan::decode(req.as_ref())?;
    let b = daemon_bucket_on(d).map_err(errno)?;
    if !p.may_be_from(incarnation(d)) {
        return Err(saying(Errno::ESTALE, "the plan moves its cell from another host".to_owned()));
    }
    // Under the lock that an offer and a move of the cell hold to their end.
    let _taking = target::taking_cancelable(d, p.cell).await.map_err(errno)?;
    let pool = pool(d)?;
    pool.list_rest().await;
    if bucket_cell::buggify!(0.25) {
        return Err(Status::unavailable("buggify: the hand-over isn't finished"));
    }
    copies::sweep(d, p.cell).await.map_err(errno)?;
    // After the sweep: a directory that the head names no more, it never names again.
    let head = cladefs_core::caller::until_gone(head::get(&*b, p.cell))
        .await
        .ok_or_else(|| errno(Errno::ECONNABORTED))?
        .map_err(failed)?
        .filter(|head| !head.deleted());
    let (copies, whole) = pool.look(p.cell);
    let named =
        |copy: &CellCopy| head.as_ref().is_some_and(|head| head.copy == Some(copy_at(&copy.path)));
    let mut gave = false;
    for copy in &copies {
        if !copies::given_by(copy, &p.id).await.map_err(errno)? {
            continue;
        }
        if named(copy) {
            return Err(saying(Errno::EBUSY, format!("cell {} has yet to move", p.cell)));
        }
        let in_use = || saying(Errno::EAGAIN, format!("what cell {} left is in use", p.cell));
        match copy.state {
            CopyState::Left if p.is_ephemeral() => {
                let said = format!("cell {}'s copy is kept: its host was decommissioned", p.cell);
                return Err(saying(Errno::ESTALE, said));
            }
            CopyState::Left => {}
            // The sweep found it in use.
            _ => return Err(in_use()),
        }
        let _hold = cells::hold_cell_alone(d, &copy.path).await.map_err(|err| match err {
            Errno::EBUSY => in_use(),
            err => errno(err),
        })?;
        copies::remove(d, pool, p.cell, &copy.path).await.map_err(errno)?;
        gave = true;
    }
    if !whole {
        let said = format!("cell {} may have left a copy on a disk that can't be read", p.cell);
        return Err(saying(Errno::EIO, said));
    }
    let stays = head.as_ref().is_some_and(|head| p.at_source(head) || p.at_source_token(head));
    let unmarked = copies.iter().any(|copy| copy.state == CopyState::Cell);
    if !gave && (stays || unmarked || copies.iter().any(named)) {
        return Err(saying(Errno::ESTALE, format!("cell {} is not gone by this plan", p.cell)));
    }
    // One removed before may have failed to be so for good, and this daemon have restarted since.
    pool.sync_tenant(p.cell).await.map_err(errno)
}

/// Has the plan `req` move its cell no more: `EEXIST` if the cell left its source, `ENOENT` if it was
/// deleted. The source opens the cell again, or removes what it has of one that left; the target drops
/// what it staged.
pub(crate) async fn abort(d: &Arc<Daemon>, req: Option<CellHandover>) -> Result<(), Status> {
    let p = Plan::decode(req.as_ref())?;
    let b = daemon_bucket_on(d).map_err(errno)?;
    // Under the lock that an offer and a move of the cell hold to their end.
    pre_copy::cancel_plan(d, &p).await.map_err(errno)?;
    let kept = {
        let _taking = target::taking_cancelable(d, p.cell).await.map_err(errno)?;
        match take_back(d, p.cell, &p.id).await? {
            TakenBack::Kept => Ok(()),
            // Never offered here, or moved, or its marker went since: its head alone knows.
            TakenBack::NoOffer(looked) => {
                #[cfg(madsim)]
                d.migrations.fault.hold_while(super::TargetFault::AbortLooked).await;
                if bucket_cell::buggify!(0.25) {
                    bucket_cell::buggify::hold(ABORT_HOLD).await;
                }
                let head = cladefs_core::caller::until_gone(head::get(&*b, p.cell))
                    .await
                    .ok_or_else(|| errno(Errno::ECONNABORTED))?
                    .map_err(failed)?;
                match head.filter(|head| !head.deleted()) {
                    None => Err(saying(
                        Errno::ENOENT,
                        format!("cell {} was deleted, or never made", p.cell),
                    )),
                    Some(head) => {
                        let here = incarnation(d);
                        match looked.left(&p, &head, here) {
                            Some(false) if p.at_source(&head) && !p.may_be_from(here) => {
                                // The source rebooted (fresh boot_id) or lost its disk, so
                                // `take_back` had no local `OFFERED` marker to withdraw. Fence any
                                // live offer in the bucket before acknowledging the abort so an
                                // in-flight target cannot still commit the move after we return OK.
                                if let Ok(offer) = Offer::of(&head) {
                                    match head::handover::withdraw(&*b, p.cell, &offer)
                                        .await
                                        .map_err(failed)?
                                    {
                                        head::handover::Withdrawn::Kept(_) => Ok(()),
                                        head::handover::Withdrawn::Left(Some(now))
                                            if !now.deleted() =>
                                        {
                                            match looked.left(&p, &now, here) {
                                                Some(false) => Ok(()),
                                                Some(true) => Err(errno(Errno::EEXIST)),
                                                None => Err(saying(
                                                    Errno::EIO,
                                                    format!(
                                                        "cell {} may be on a disk that can't be \
                                                         read, so not aborted",
                                                        p.cell
                                                    ),
                                                )),
                                            }
                                        }
                                        head::handover::Withdrawn::Left(_) => Err(saying(
                                            Errno::ENOENT,
                                            format!("cell {} was deleted, or never made", p.cell),
                                        )),
                                    }
                                } else {
                                    Ok(())
                                }
                            }
                            Some(false) => Ok(()),
                            Some(true) => Err(errno(Errno::EEXIST)),
                            None => Err(saying(
                                Errno::EIO,
                                format!(
                                    "cell {} may be on a disk that can't be read, so not aborted",
                                    p.cell
                                ),
                            )),
                        }
                    }
                }
            }
        }
    };
    sweep(d, p.cell).await;
    kept
}

/// What [`take_back`] found.
enum TakenBack {
    /// The cell is here, offered to no one.
    Kept,
    /// No offer of it stands, in the directories it looked at: its head says where it is.
    NoOffer(Looked),
}

/// The directories of a cell that a look for its offer went over, as they were known when it began:
/// one found since, its disk back, was not looked at.
struct Looked {
    copies: Vec<CellCopy>,
    /// Whether every disk was listed by then.
    whole: bool,
    /// Whether an offer was found whose cell had left by then.
    spent: bool,
}

impl Looked {
    /// Whether the cell of `p` left the plan's source, as its live `head` says: by the plan, or by
    /// another move before or since. `None` if a disk that was out, on this host of the incarnation
    /// `here`, may have it.
    fn left(&self, p: &Plan, head: &Head, here: u64) -> Option<bool> {
        let named = |copy: &CellCopy| head.copy == Some(copy_at(&copy.path));
        let moved_persistent = matches!(
            p.mode,
            Mode::Persistent { target_token, .. }
                if head.ephemeral_owner.is_none()
                    && (head.token == target_token
                        || (head.token > target_token
                            && head.copy.is_some_and(|copy| p.is_copy(copy))))
        );
        if p.at_target(head) || moved_persistent {
            return Some(true);
        }
        if self.copies.iter().any(named) {
            // On this host: for an ephemeral cell, `head.ephemeral_owner` alone determines
            // whether it is still at the plan's `source_inc` (even if a prior boot's directory
            // remains on this disk); for a persistent cell (not matched by `at_target` /
            // `moved_persistent` above), holding the named copy means it stayed at its source.
            return Some(match p.mode {
                Mode::Ephemeral { .. } => !p.at_source(head),
                Mode::Persistent { .. } => false,
            });
        }
        match (p.at_source(head), head.ephemeral_owner) {
            (true, _) if !p.may_be_from(here) => Some(false),
            // Its source opened it again since, which ended the offer.
            (false, _) if p.at_source_token(head) => Some(false),
            (false, Some(owner)) => {
                let still_at_source = matches!(
                    p.mode,
                    Mode::Ephemeral { source_inc, .. } if owner == source_inc
                );
                Some(!still_at_source)
            }
            // The directory that the head names was not looked at. Its move may land yet, whatever
            // another says: the cell may have come back, and the same plan been asked again.
            (true, _) => self.whole.then_some(false),
            // Persistent, at another token since: tokens never go back, so the plan's move can't land.
            (false, None) => (self.whole || self.spent).then_some(true),
        }
    }
}

/// Ends the offer of `cell` that the plan of the ID `plan` has standing here. Its [`target::taking`]
/// held.
async fn take_back(d: &Arc<Daemon>, cell: CellId, plan: &[u8; 32]) -> Result<TakenBack, Status> {
    let pool = pool(d)?;
    pool.list_rest().await;
    let (copies, whole) = pool.look(cell);
    let mut spent = false;
    for CellCopy { path, state } in &copies {
        if *state != CopyState::Offered {
            continue;
        }
        let _hold = cells::hold_cell_alone(d, path).await.map_err(errno)?;
        let said = HandOver::of(path, OFFERED).await.map_err(errno)?;
        let Some(said) = said.filter(|said| said.plan == *plan) else {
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
async fn sweep(d: &Arc<Daemon>, cell: CellId) {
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
        count(&COUNTS.sent_bytes, msg.bytes.len() as u64);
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
                    if h.ephemeral_owner != Some(source_inc)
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
        let ephemeral = h.ephemeral_owner.is_some();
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

/// Copies the files of the cell of `p` at `peer` into the directory at `into`, but for the pieces
/// `have` says it has: those of the closed cell, of the digest `expected`, or, if none is, of the
/// live one as they are now. The directory is no cell's before the hand-over moves one to it: so a
/// drain ends the copy, whatever `peer` does, and the cell stays with its source.
async fn pull(
    d: &Daemon,
    p: &Plan,
    peer: &str,
    expected: Option<&Digest32>,
    into: (&Path, Vec<u8>),
) -> Result<Counts, Status> {
    crate::drain::or_started(d, pull_all(d, p, peer, expected, into)).await
}

async fn pull_all(
    d: &Daemon,
    p: &Plan,
    peer: &str,
    expected: Option<&Digest32>,
    (into, have): (&Path, Vec<u8>),
) -> Result<Counts, Status> {
    use local_cell::{Dir as _, File as _};
    let (mut client, _channel) = super::client(d, peer).map_err(errno)?;
    let mut stream = super::within(
        LIMIT,
        client.read_cell_tail(ReadCellTailRequest {
            tenant: p.cell.tenant,
            cell: p.cell.id,
            site: peers::site_on(d).to_owned(),
            secret: if expected.is_some() { p.key } else { p.live }.to_vec(),
            live: expected.is_none(),
            have,
        }),
    )
    .await?;
    let first = stream.message().await?.ok_or_else(stale)?;
    peers::check_migration_formats(p.cell.id, first.versions)?;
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
        #[cfg(madsim)]
        let msg = super::damaged(d, msg);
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

/// Brings the cell of the plan `req` from `peer`, of the files of `digests`' one, and moves it here by
/// `offers`' one: returns the bytes sent and reused. Asked again, it moves it unless it has.
pub(crate) async fn receive(
    d: &Arc<Daemon>,
    req: Option<CellHandover>,
    peer: String,
    digests: Vec<Vec<u8>>,
    offers: Vec<Offer>,
) -> Result<(u64, u64), Status> {
    #[cfg(madsim)]
    if d.migrations.fault.armed() == Some(super::TargetFault::FileUnanswered) {
        std::future::pending::<()>().await;
    }
    let p = Plan::decode(req.as_ref())?;
    p.names_as_target(d)?;
    let [digest] = <[Vec<u8>; 1]>::try_from(digests).map_err(|_| invalid())?;
    let digest: Digest32 = digest.try_into().map_err(|_| invalid())?;
    let [offer] = <[Offer; 1]>::try_from(offers).map_err(|_| {
        let said = "a hand-over takes the offer of its cell, as its source's start returned it";
        saying(Errno::EINVAL, said.to_owned())
    })?;
    if offer.copy <= cladefs_core::copies::UNNAMED {
        return Err(invalid());
    }
    peers::check_on(d, std::slice::from_ref(&peer)).map_err(errno)?;
    let daemon = d.clone();
    let n = target::to_the_end(d, async move {
        let accepted = accept(&daemon, &p, &peer, &Coming { digest, offer }).await;
        if accepted.is_err() && !interrupted(&daemon) {
            // What an offer that ended left here goes now; what may move yet stays.
            sweep(&daemon, p.cell).await;
        }
        accepted
    })
    .await?;
    Ok((n.sent, n.reused))
}

/// A plan's cell, as its source offers it.
struct Coming {
    digest: Digest32,
    offer: Offer,
}

/// A plan's cell, staged here whole and synced: its move is all it lacks.
struct Staged {
    path: PathBuf,
    disk: Arc<ManagedDisk>,
    _hold: AloneHold,
}

async fn accept(d: &Arc<Daemon>, p: &Plan, peer: &str, coming: &Coming) -> Result<Counts, Status> {
    #[cfg(madsim)]
    if let Some(super::TargetFault::Refuses(refusal)) = d.migrations.fault.armed() {
        return Err(errno(refusal));
    }
    let b = daemon_bucket_on(d).map_err(errno)?;
    let pool = pool(d)?;
    pool.list_rest().await;
    let _taking = target::taking(d, p.cell).await;
    let _reservation = pool.reserve_cell(p.cell).map_err(errno)?;
    let mut counts = Counts::default();
    let Some(staged) = stage(d, &b, p, peer, coming, &mut counts).await? else {
        return Ok(counts);
    };
    // One that fails here leaves a whole copy that is no cell's, and no one's hold on it.
    if bucket_cell::buggify!(0.3) {
        return Err(Status::unavailable("buggify: failed before its move"));
    }
    #[cfg(madsim)]
    d.migrations.fault.hold_while(super::TargetFault::BeforeMoves).await;
    // A target held up here has all it needs, and nothing of the cell yet.
    if bucket_cell::buggify!(0.25) {
        bucket_cell::buggify::hold(MOVE_HOLD).await;
    }
    if !staged.disk.accepts_new_cells() {
        return Err(Status::resource_exhausted("hand-over disk no longer takes cells"));
    }
    // Before the move is asked for: one that lands has this host hold commits that the bucket may
    // lack, whether or not its answer gets here, or this host's own note of it is made.
    if !p.is_ephemeral() {
        host_fs::blocking_async(|| d.host.local().count_handing_over(&staged.path, p.cell)).await;
    }
    let landed = moved(&b, p, coming, &staged).await;
    #[cfg(madsim)]
    if d.migrations.fault.armed() == Some(super::TargetFault::AfterAccept) {
        return Err(Status::unavailable("interrupted after its move"));
    }
    landed?;
    copies::unmark(d, pool, p.cell, &staged.path, STAGED).await.map_err(errno)?;
    Ok(counts)
}

/// Stages the cell of `p` here for its move, `counts` what that took: none if it moved here before,
/// the answer lost.
async fn stage(
    d: &Arc<Daemon>,
    b: &ObjectBucket,
    p: &Plan,
    peer: &str,
    c: &Coming,
    counts: &mut Counts,
) -> Result<Option<Staged>, Status> {
    let pool = pool(d)?;
    let found = held(b, p.cell).await?;
    let head = &found.head;
    let copies = pool.copies(p.cell);
    if copies.iter().any(|copy| Some(copy_at(&copy.path)) == head.copy) {
        if !p.moved(head) {
            let said = format!("cell {} is here, and not by this plan's move", p.cell);
            return Err(saying(Errno::ESTALE, said));
        }
        let path = copies::settle(d, p.cell).await.map_err(errno)?.ok_or_else(stale)?;
        // This daemon may have started since it moved the cell, and know nothing of its log, be it
        // that the upload of the cell took it since: the source's word holds still.
        brings(d, &path, c.offer.whole_since(head), head).await;
        return Ok(None);
    }
    if !c.offer.is_live(head) || !p.at_source(head) {
        return Err(offer_ended(p.cell));
    }
    refuse_a_cell_here(&copies).await?;
    let offered = Some(c.offer.swaps);
    let said =
        HandOver { plan: p.id, swaps: offered, target: p.target_incarnation(), digest: c.digest };
    // One staged whole for the same offer, by a call whose move failed, or a daemon before: not
    // one whose removal ([`discard`]) was cut short, which took its description first.
    for CellCopy { path, state } in copies {
        if state != CopyState::Staged || pre_copy::has(d, p.cell, &path) {
            continue;
        }
        let hold = cells::hold_cell_alone(d, &path).await.map_err(errno)?;
        if HandOver::of(&path, STAGED).await.map_err(errno)?.as_ref() == Some(&said)
            && cells::exists(&path.join(local_cell::DESCRIPTION)).await.map_err(errno)?
        {
            let disk = pool.disk_of(&path).ok_or_else(stale)?;
            brings(d, &path, c.offer.whole_through, head).await;
            return Ok(Some(Staged { path, disk, _hold: hold }));
        }
    }
    let Scratch { path, disk, hold, have, .. } = match pre_copy::take(d, p.cell, p.live) {
        Some(scratch) => scratch,
        None => Scratch::new(d, p).await?,
    };
    let bringing = async {
        // A step of the target's failing with the errno given, as its disk's would.
        fail::fail_point!("cladefsd::staging_handover", |errno| {
            let errno = errno.expect("cladefsd::staging_handover=return(ERRNO)");
            Err(failed(Errno::from_raw(errno.parse().expect("an errno's number"))))
        });
        let pulled = pull(d, p, peer, Some(&c.digest), (&path, have));
        let pulled = tokio::time::timeout(LIMIT, pulled).await;
        counts.add(pulled.map_err(|_| Status::deadline_exceeded("staging cell tail"))??);
        settle_in(d, p, &path).await?;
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
        discard(d, p.cell, &path).await;
        return Err(err);
    }
    brings(d, &path, c.offer.whole_through, head).await;
    Ok(Some(Staged { path, disk, _hold: hold }))
}

/// Has this host know of the log in the directory at `path`, which a hand-over brought here, what
/// the source said of it, `head` the cell's: whole up to `through`, or that nobody knows. An
/// opening that finds it whole needs no backup peer of the source's writer, which may be lost by
/// then, this host's daemon before a restart among them (board 19672). The head names that peer
/// until the bucket has what the log holds (review #1540 #6492).
async fn brings(d: &Daemon, path: &Path, through: Option<u64>, head: &Head) {
    let Some(through) = through else { return };
    host_fs::blocking_async(|| d.host.local().brought_whole(path, through, head.epoch)).await;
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

/// Makes the files at `path`, just as the source's of the cell of `p`, this host's cell's: checked,
/// placed at its token, and all of them durable.
async fn settle_in(d: &Daemon, p: &Plan, path: &Path) -> Result<(), Status> {
    match p.mode {
        Mode::Persistent { source_token, target_token } => {
            p.check_log(validate(d, path, p.cell, Some(source_token), false).await?)?;
            host_fs::blocking_async(|| {
                local_cell::place_host_local_on(d.host.local(), path, target_token, false)
            })
            .await
            .map_err(failed)?;
            validate(d, path, p.cell, Some(target_token), false).await?;
        }
        Mode::Ephemeral { .. } => p.check_log(validate(d, path, p.cell, None, true).await?)?,
    }
    target::sync_tree(path).await.map_err(failed)
}

/// Moves the cell of `p` here, as `s`: the one write of its head that a hand-over makes.
async fn moved(
    b: &ObjectBucket,
    p: &Plan,
    Coming { digest, offer }: &Coming,
    s: &Staged,
) -> Result<head::Held, Status> {
    let (holder, token) = match p.mode {
        Mode::Persistent { target_token, .. } => (holder(&p.key, digest)?, target_token),
        Mode::Ephemeral { target_inc, .. } => (target_inc, 0),
    };
    let target = Target { holder, token, copy: copy_at(&s.path) };
    move_cell(b, p.cell, offer, target).await.map_err(|err| match err {
        bucket_cell::Error::Stale | bucket_cell::Error::NoCell => offer_ended(p.cell),
        bucket_cell::Error::Decommissioned(_) => {
            saying(Errno::ESTALE, format!("moving cell {}: {err}", p.cell))
        }
        err => status(format_args!("moving cell {}", p.cell), err),
    })
}

/// Keep a real peer stream open without consuming its first message.
/// The one-slot channel must unblock on revocation even if no one reads.
#[cfg(madsim)]
pub async fn stalled_pre_copy(
    d: &Arc<Daemon>,
    plan: CellHandover,
) -> Result<impl Fn() -> bool + Send + use<>, Status> {
    let p = Plan::decode(Some(&plan))?;
    let stream = read(
        d,
        ReadCellTailRequest {
            live: true,
            tenant: p.cell.tenant,
            cell: p.cell.id,
            secret: p.live.to_vec(),
            site: peers::site_on(d).to_owned(),
            have: vec![],
        },
    )
    .await?
    .into_inner();
    Ok(move || stream.is_closed())
}

/// Test hook to exercise [`offer`] directly on a directory that still carries `STAGED` (as when
/// `copies::settle` returned `Ok(Some(path))` after hitting `EBUSY` on a concurrent background
/// sweep that released the directory without unmarking `STAGED`).
#[cfg(all(test, target_os = "linux", not(madsim)))]
pub(crate) async fn offer_path(
    d: &Arc<Daemon>,
    req: &CellHandover,
    path: &Path,
) -> Result<(), Status> {
    let p = Plan::decode(Some(req))?;
    let b = daemon_bucket_on(d).map_err(errno)?;
    offer(d, &b, &p, path).await.map(drop)
}

#[cfg(test)]
mod tests;
