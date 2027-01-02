// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The hand-over of a cell to another host, persistent or ephemeral: one plan, one cell
//! (`spec_models::handover`).
//!
//! 1. The source offers the cell ([`start`]), which no VM has open: it stays in the source's memory as
//!    it is, and nothing changes it nor its head. The offer says what a move of the cell needs
//!    ([`bucket_cell::head::handover::Offer`]), and the digest of what the target is to have: the files
//!    of the cell's directory, and, for a persistent cell, the index of what they hold that its bucket
//!    lacks ([`local_cell::CellIndex`]), as its state is in memory alone. It writes nothing to the
//!    bucket. An offer is good for one move, and any write of the cell's head ends it.
//! 2. The target brings both here, the files into a directory of its own, `<CELL>.<COPY>` of a copy it
//!    draws ([`receive`]), and checks the digest.
//! 3. Then it moves the cell: one conditional write of its head, from the offer's to its own copy. It
//!    opens the cell from the bucket and the index, as it opens any cell from the bucket.
//!    The manager asks again until it has, or has the source keep it ([`abort`]).
//! 4. The source drops the cell from memory, and removes its directory ([`finish`]).
//!
//! A VM's cells move at the same time, a plan each, and its manager puts right what becomes of some
//! and not of others (`spec_models::vm_move`).
//!
//! Nothing completes a move after its write, nor recovers one: the head says which directory is the
//! cell, and one sweep removes the others ([`copies`]). A source whose daemon ends loses what its
//! bucket lacks of the cell, as of any, unless the cell moved first; and a target's, of one that did.

use super::{COUNTS, PIECE, count, files, status, target};
use crate::{
    Daemon,
    cells::{self, AloneHold, Hold},
    control::{proto::CellHandover, saying, status as errno},
    copies,
    disks::{CellCopy, CopyState, DiskPool, HandOver, ManagedDisk},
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
    layout::{CellId, Head, WalId},
    object_bucket::ObjectBucket,
};
use cladefs_core::{
    Errno,
    copies::at as copy_at,
    open_cell::{LiveCell, OfferedCell, UntoldOffer},
};
use host_fs::aio;
use prost::Message;
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tonic::Status;

mod index;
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

/// Whether `TargetFault::AfterAccept` is armed: nothing sweeps then, so that a test of a target cut
/// short right after its move finds it so (board 19223).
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
    /// `target_inc` is its target's incarnation, if the plan names it.
    Persistent {
        source_token: u64,
        target_token: u64,
        target_inc: Option<u64>,
    },
    Ephemeral {
        source_inc: u64,
        target_inc: u64,
    },
}

/// The hand-over of one cell.
pub(crate) struct Plan {
    /// What a live copy's reads are allowed by.
    live: [u8; 32],
    /// What the closed cell's reads are.
    pub(crate) key: [u8; 32],
    /// What the daemon knows the plan by ([`HandOver::plan`]).
    id: [u8; 32],
    pub(crate) cell: CellId,
    mode: Mode,
    committed: u64,
    writer_epoch: u64,
}

/// The digest of a plan's `key`, which is kept: the key itself is a secret.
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
        let mode = if c.source_incarnation != 0 || (c.source_token, c.target_token) == (0, 0) {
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
            Mode::Persistent {
                source_token: c.source_token,
                target_token: c.target_token,
                target_inc: (c.target_incarnation != 0).then_some(c.target_incarnation),
            }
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

    /// The incarnation of the host that the plan moves its cell to, if it names it.
    fn target(&self) -> Option<u64> {
        match self.mode {
            Mode::Ephemeral { target_inc, .. } => Some(target_inc),
            Mode::Persistent { target_inc, .. } => target_inc,
        }
    }

    /// Refuses a plan that names another host than this one as its target: its source, asked by
    /// mistake, or one at the address of a host that was lost, whose incarnation an ephemeral cell's
    /// head would name (board 19633).
    fn names_as_target(&self, d: &Daemon) -> Result<(), Status> {
        match self.target() {
            Some(target) if target != incarnation(d) => {
                Err(saying(Errno::ESTALE, "the plan moves its cell to another host".to_owned()))
            }
            _ => Ok(()),
        }
    }

    /// Whether the plan may move `offered` to the one host that has, as its backup peer, what its
    /// bucket lacks of it: once it is there, one daemon's end would lose what two kept.
    fn may_be_to_backup_of(&self, offered: &OfferedCell) -> bool {
        let lacking = offered.index.as_ref().is_some_and(|index| !index.segments.is_empty());
        let backup = offered.head.as_ref().and_then(|head| head.wal_peer.as_ref());
        lacking
            && backup.is_some_and(|backup| {
                self.target().is_none_or(|target| backup.incarnation == WalId::Boot(target))
            })
    }

    fn is_ephemeral(&self) -> bool {
        matches!(self.mode, Mode::Ephemeral { .. })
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

    /// Checks that the cell to be handed over has what the plan says, `committed` its last commit that
    /// its bucket may lack, if there is one: a hand-over's quiesced one is a lower bound on it, as
    /// relocation may have committed since. The source's writer epoch fences intervening takes, and the
    /// digest has the target bring just what the source has.
    fn check_log(&self, committed: Option<u64>) -> Result<(), Status> {
        match committed.filter(|&committed| committed < self.committed) {
            None => Ok(()),
            Some(committed) => Err(Status::data_loss(format!(
                "the cell goes through commit {committed}, need quiesced commit {}",
                self.committed
            ))),
        }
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

/// Checks the copy of cell `c` at `path`, which a hand-over brought, and returns the last commit that it
/// has and the cell's bucket may lack, if there is one.
async fn validate(
    d: &Daemon,
    path: &Path,
    c: CellId,
    expected_token: Option<u64>,
    ephemeral: bool,
) -> Result<Option<u64>, Status> {
    let host = d.host.clone();
    let path = path.to_owned();
    host_fs::blocking_async(move || {
        let dir = local_cell::HostDir::new_on(host.local(), &path).map_err(failed)?;
        let r = local_cell::LocalCell::recover(dir).map_err(failed)?;
        let configured = cladefs_core::bucket::Host::from_host(&host)
            .map_err(|refused| failed(anyhow::Error::msg(refused)))?;
        let is_eph = local_cell::host_ephemeral(&path).map_err(failed)?;
        let token_ok = match expected_token {
            Some(token) => r.token().unwrap_or(configured.token) == token,
            None => true,
        };
        if r.cell() != c
            || r.version().is_some()
            || !token_ok
            || r.bucket().is_some_and(|url| url != configured.bucket)
            || !may_move(r.kind(), ephemeral)
            || is_eph != ephemeral
        {
            return Err(stale());
        }
        Ok(r.last_commit_held().or(r.start()).map(extent_frame::segment::epoch_of))
    })
    .await
}

/// Whether a cell of `kind` moves between hosts: a persistent one of a VM's memory has no writer.
fn may_move(kind: Option<bucket_cell::cell::Kind>, ephemeral: bool) -> bool {
    use bucket_cell::cell::Kind;
    match kind {
        Some(Kind::Disk | Kind::Sqlite) => true,
        Some(Kind::Memory) => ephemeral,
        _ => false,
    }
}

/// Offers the cell of the plan `req` to its target: returns the digest of what that is to bring, and the
/// offer, both of which it needs to [`receive`] the cell. Asked again, it returns the same while that
/// offer stands, and another once it ended with the cell here still.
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
    let hold = cells::hold_as_it_is(d, &path, cells::CLOSE_WAIT).await.map_err(errno)?;
    let offer = |swaps| Offer { copy: copy_at(&path), swaps };
    if let Some(CopyState::Offered(standing)) = pool(d)?.state(p.cell, &path) {
        // One offer at a time: which move a head's write was tells no one but its target.
        if standing.plan != p.id {
            return Err(saying(
                Errno::EBUSY,
                format!("cell {} is offered by another hand-over, not aborted yet", p.cell),
            ));
        }
        let head = held_cancelable(&b, p.cell).await?.head;
        if offer(standing.swaps).is_live(&head) {
            return Ok((standing.digest, offer(standing.swaps)));
        }
        // Its head was written since, as an abort asked of another host does, which ended that offer.
        // The cell is as it was, and is offered anew, unless it is another writer's now.
        let writer = hold.cell().and_then(|live| live.writer_epoch());
        if writer.is_some_and(|epoch| epoch != head.epoch) {
            return Err(stale());
        }
        let (swaps, digest) = stands(d, &p, &path, &head, standing.index.clone()).await?;
        return Ok((digest, offer(swaps)));
    }
    let (swaps, digest) = offered(d, &b, &p, &path, &hold).await?;
    count(&COUNTS.offered, 1);
    Ok((digest, offer(swaps)))
}

/// Offers the cell of `p`, which `hold` holds, its directory at `path`, until its offer ends
/// ([`copies::take_back`]): the writes of its head as of the offer, and the digest of what its target
/// is to have.
async fn offered(
    d: &Arc<Daemon>,
    b: &ObjectBucket,
    p: &Plan,
    path: &Path,
    hold: &Arc<Hold>,
) -> Result<(u64, Digest32), Status> {
    let live =
        cells::to_offer(d, path, hold, p.is_ephemeral()).await.map_err(|err| match err.errno {
            Errno::EIO => Status::data_loss(err.to_string()),
            errno => saying(errno, err.to_string()),
        })?;
    let Some(live) = live else {
        // All of it is in its bucket: the cell is what its head says.
        let head = unwritten_head(d, b, p.cell).await?;
        let index = Some(local_cell::CellIndex::default());
        return stands(d, p, path, &head, index).await;
    };
    if live.is_ephemeral() != p.is_ephemeral() || !may_move(live.kind(), p.is_ephemeral()) {
        return Err(stale());
    }
    p.check_log(Some(live.committed().map_err(errno)?))?;
    let offer = offer_for(p, &live).await?;
    let head = match &offer.cell().head {
        Some(head) => Head::clone(head),
        None => held_cancelable(b, p.cell).await?.head,
    };
    let offered = stands(d, p, path, &head, offer.cell().index.clone()).await?;
    offer.stand();
    Ok(offered)
}

/// Offers `live`, the cell of `p`: once its bucket has all of it, if the plan may move it to its
/// backup peer.
async fn offer_for<'a>(p: &Plan, live: &'a LiveCell) -> Result<UntoldOffer<'a>, Status> {
    use cladefs_core::caller::until_gone;
    let gone = || errno(Errno::ECONNABORTED);
    loop {
        let offer = until_gone(live.offer()).await.ok_or_else(gone)?;
        let offer = offer.map_err(|err| match err.errno() {
            // Another writer took it, or deleted it: this host just finds out.
            Some(Errno::EROFS) => stale(),
            _ => failed(anyhow::Error::from(err)),
        })?;
        if !p.may_be_to_backup_of(offer.cell()) {
            return Ok(offer);
        }
        drop(offer);
        bucket_cell::buggify::probe("handover.uploaded_for_its_backup");
        // The cell goes on: what it relocates meanwhile is for the next turn.
        let committed = live.make_local().await.map_err(errno)?;
        until_gone(live.uploaded(committed)).await.ok_or_else(gone)?.map_err(errno)?;
    }
}

/// Has the offer of the cell of `p`, its directory at `path` and its head `head`, which has `index` of
/// what its bucket lacks, stand from here on.
async fn stands(
    d: &Arc<Daemon>,
    p: &Plan,
    path: &Path,
    head: &Head,
    index: Option<local_cell::CellIndex>,
) -> Result<(u64, Digest32), Status> {
    let Offer { copy, swaps } = Offer::of(head).map_err(|_| stale())?;
    if copy != copy_at(path) || !p.at_source(head) {
        return Err(stale());
    }
    let digest = walk(path, Pass::Source(index.as_ref())).await?;
    let over = HandOver { plan: p.id, swaps, digest, index };
    pool(d)?.set(p.cell, path, CopyState::Offered(Arc::new(over)));
    Ok((swaps, digest))
}

/// The head of `cell`, closed here, that no write this host sent can change any more: one that an
/// uploader cut short left under way, as `<C>head` says nothing of it, is fenced by another (review #2118
/// #8483).
async fn unwritten_head(d: &Daemon, b: &ObjectBucket, cell: CellId) -> Result<Head, Status> {
    let current = held_cancelable(b, cell).await?;
    if !d.host.local().has_uncertain_head_write(cell) {
        return Ok(current.head);
    }
    let fenced = match head::swap(b, cell, &current, current.head.clone()).await {
        // It landed, or another's did.
        Err(bucket_cell::Error::Fenced) => held(b, cell).await?,
        fenced => fenced.map_err(failed)?,
    };
    d.host.local().clear_uncertain_head_write(cell);
    Ok(fenced.head)
}

/// [`held`], `ECONNABORTED` once the caller gives up.
async fn held_cancelable(b: &ObjectBucket, cell: CellId) -> Result<head::Held, Status> {
    cladefs_core::caller::until_gone(held(b, cell))
        .await
        .ok_or_else(|| errno(Errno::ECONNABORTED))?
}

fn holder(key: &[u8], digest: &Digest32) -> Result<u64, Status> {
    let hash = Sha256::new().chain_update(key).chain_update(digest).finalize();
    Ok(u64::from_le_bytes(hash.first_chunk().copied().ok_or_else(invalid)?))
}

/// Drops the cell that the plan `req` moved from this host, and removes its directory, the source asked
/// once the target has it: what the bucket lacks of a persistent one's commits is the target's to
/// upload. Done once it is gone, or if there is none.
///
/// The daemon knows the plan that offered it, so that however late this is asked, it takes no other
/// directory: not that of a cell which came back since. Commits that never left it, for the bucket or a
/// Peer WAL backup, go with it, if it was no move of the plan's that took the cell, but a `CreateCell`
/// elsewhere: which it was, only the target knows.
/// Refused, nothing removed: `EBUSY` while the cell may move yet, `EAGAIN` while the directory is in
/// use, `ESTALE` if there is none of the plan's, and the cell didn't move, or is on this host, as on its
/// target.
pub(crate) async fn finish(d: &Arc<Daemon>, req: Option<CellHandover>) -> Result<(), Status> {
    let p = Plan::decode(req.as_ref())?;
    let b = daemon_bucket_on(d).map_err(errno)?;
    if !p.may_be_from(incarnation(d)) {
        return Err(saying(Errno::ESTALE, "the plan moves its cell from another host".to_owned()));
    }
    // Under the lock that an offer and a move of the cell hold to their end.
    let _taking = target::taking_cancelable(d, p.cell).await.map_err(errno)?;
    let pool = pool(d)?;
    if bucket_cell::buggify!(0.25) {
        return Err(Status::unavailable("buggify: the hand-over isn't finished"));
    }
    let given = || pool.copies(p.cell).into_iter().find(|copy| is_offered_by(copy, &p.id));
    let gave = given();
    copies::sweep(d, p.cell).await.map_err(errno)?;
    // After the sweep: a directory that the head names no more, it never names again.
    let head = cladefs_core::caller::until_gone(head::get(&*b, p.cell))
        .await
        .ok_or_else(|| errno(Errno::ECONNABORTED))?
        .map_err(failed)?
        .filter(|head| !head.deleted());
    let named =
        |copy: &CellCopy| head.as_ref().is_some_and(|head| head.copy == Some(copy_at(&copy.path)));
    if let Some(left) = given() {
        return Err(match named(&left) {
            true => saying(Errno::EBUSY, format!("cell {} has yet to move", p.cell)),
            // The sweep found it in use.
            false => saying(Errno::EAGAIN, format!("what cell {} left is in use", p.cell)),
        });
    }
    let stays = head.as_ref().is_some_and(|head| p.at_source(head) || p.at_source_token(head));
    let copies = pool.copies(p.cell);
    let here = copies.iter().any(|copy| copy.state == CopyState::Cell || named(copy));
    // Its offer may have ended, and the cell have stayed in the directory it was offered in.
    let went = gave.is_some_and(|gave| copies.iter().all(|copy| copy.path != gave.path));
    if !went && (stays || here) {
        return Err(saying(Errno::ESTALE, format!("cell {} is not gone by this plan", p.cell)));
    }
    Ok(())
}

/// Whether the plan of the ID `plan` offered the cell in the directory `copy`.
fn is_offered_by(copy: &CellCopy, plan: &[u8; 32]) -> bool {
    matches!(&copy.state, CopyState::Offered(over) if over.plan == *plan)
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
            // Never offered here, or moved, or its offer ended since: its head alone knows.
            TakenBack::NoOffer(looked) => {
                if bucket_cell::buggify!(0.25) {
                    bucket_cell::buggify::hold(ABORT_HOLD).await;
                }
                by_its_head(&b, &p, &looked).await
            }
        }
    };
    sweep(d, p.cell).await;
    kept
}

/// What an abort of `p` answers with no offer of it standing in the directories `looked` at: what
/// the cell's head says, which has the cell moved, deleted, or at its source still.
///
/// If its source's daemon is gone, no one else ends the offer: so this writes the head as it is, and a
/// move under way is refused from here on. A source that has the cell open after all goes on with it
/// (`bucket_cell::writer::Writer::swap_head`).
async fn by_its_head(b: &ObjectBucket, p: &Plan, looked: &Looked) -> Result<(), Status> {
    let kept_at = |head: Option<Head>| match head.filter(|head| !head.deleted()) {
        None => {
            let said = format!("cell {} was deleted, or never made", p.cell);
            Err(saying(Errno::ENOENT, said))
        }
        Some(head) if looked.left(p, &head) => Err(errno(Errno::EEXIST)),
        Some(head) => Ok(head),
    };
    let head = cladefs_core::caller::until_gone(head::get(b, p.cell))
        .await
        .ok_or_else(|| errno(Errno::ECONNABORTED))?
        .map_err(failed)?;
    let head = kept_at(head)?;
    if !p.at_source(&head) || looked.has(&head) {
        return Ok(());
    }
    let Ok(offer) = Offer::of(&head) else {
        // In no directory, so offered by none.
        return Ok(());
    };
    match head::handover::withdraw(b, p.cell, &offer).await.map_err(failed)? {
        head::handover::Withdrawn::Kept(_) => Ok(()),
        head::handover::Withdrawn::Left(now) => kept_at(now).map(drop),
    }
}

/// What [`take_back`] found.
enum TakenBack {
    /// The cell is here, offered to no one.
    Kept,
    /// No offer of it stands, in the directories it looked at: its head says where it is.
    NoOffer(Looked),
}

/// The directories of a cell that a look for its offer went over.
struct Looked(Vec<CellCopy>);

impl Looked {
    /// Whether one of them is the cell, as its `head` says.
    fn has(&self, head: &Head) -> bool {
        self.0.iter().any(|copy| head.copy == Some(copy_at(&copy.path)))
    }

    /// Whether the cell of `p` left the plan's source, as its live `head` says: by the plan, or by
    /// another move before or since.
    fn left(&self, p: &Plan, head: &Head) -> bool {
        let moved_persistent = matches!(
            p.mode,
            Mode::Persistent { target_token, .. }
                if head.ephemeral_owner.is_none()
                    && (head.token == target_token
                        || (head.token > target_token
                            && head.copy.is_some_and(|copy| p.is_copy(copy))))
        );
        if p.at_target(head) || moved_persistent {
            return true;
        }
        if self.has(head) {
            // On this host: an ephemeral one is at its source if that is this host; a persistent
            // one, which didn't move as found above, stayed.
            return match p.mode {
                Mode::Ephemeral { .. } => !p.at_source(head),
                Mode::Persistent { .. } => false,
            };
        }
        if p.at_source(head) {
            return false;
        }
        match head.ephemeral_owner {
            // Its source opened it again since, which ended the offer.
            _ if p.at_source_token(head) => false,
            Some(owner) => {
                !matches!(p.mode, Mode::Ephemeral { source_inc, .. } if owner == source_inc)
            }
            // Persistent, at another token since: tokens never go back, so the plan's move can't land.
            None => true,
        }
    }
}

/// Ends the offer of `cell` that the plan of the ID `plan` has standing here. Its [`target::taking`]
/// held.
async fn take_back(d: &Arc<Daemon>, cell: CellId, plan: &[u8; 32]) -> Result<TakenBack, Status> {
    let pool = pool(d)?;
    let copies = pool.copies(cell);
    for copy in copies.iter().filter(|copy| is_offered_by(copy, plan)) {
        let path = &copy.path;
        let hold = cells::hold_as_it_is(d, path, cells::CLOSE_WAIT).await.map_err(errno)?;
        // As it is now that it is held.
        let Some(CopyState::Offered(over)) = pool.state(cell, path) else { continue };
        if over.plan == *plan
            && copies::take_back(d, cell, path, &hold, &over).await.map_err(errno)?.is_some()
        {
            return Ok(TakenBack::Kept);
        }
    }
    Ok(TakenBack::NoOffer(Looked(copies)))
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

/// What goes over a cell's directory ([`walk`]), and the index of it, if it is a persistent cell's that
/// is offered.
enum Pass<'a> {
    /// The source, for the digest of what the cell's target is to have.
    Source(Option<&'a local_cell::CellIndex>),
    /// The source, sending that.
    Send(Option<&'a local_cell::CellIndex>, &'a Sender, &'a Have),
    /// The source, sending a live copy: whatever the cell has as it goes on.
    Live(&'a Sender, &'a Have),
    /// The target, for the digest of what it has: of the index as it came, if the cell has one, and
    /// every file there is, even those that a correct source would never send.
    Staged(Option<&'a [u8]>),
}

async fn walk(root: &Path, pass: Pass<'_>) -> Result<Digest32, Status> {
    let mut hash = Sha256::new();
    let (tx, index) = match pass {
        Pass::Source(index) => (None, index),
        Pass::Send(index, tx, have) => (Some((tx, have)), index),
        Pass::Live(tx, have) => (Some((tx, have)), None),
        Pass::Staged(_) => (None, None),
    };
    if let Some(index) = index {
        let bytes = index::encoded(index);
        if bytes.len() > index::MOST {
            return Err(Status::resource_exhausted("too much of the cell is not uploaded yet"));
        }
        index::digested(&mut hash, &bytes);
        if let Some((tx, _)) = tx {
            index::send(tx, &bytes).await?;
        }
    }
    if let Pass::Staged(Some(bytes)) = pass {
        index::digested(&mut hash, bytes);
    }
    let live = matches!(pass, Pass::Live(..));
    if matches!(pass, Pass::Staged(_))
        && aio::exists(root.join(local_cell::DELETED)).await.map_err(failed)?
    {
        return Err(Status::data_loss("reserved control file in staged cell"));
    }
    let goes = |path: &str| match pass {
        Pass::Source(index) | Pass::Send(index, ..) => local_cell::handed_over(path, index),
        Pass::Live(..) => !local_cell::disposable_on_handover(path),
        Pass::Staged(_) => true,
    };
    for (path, len) in super::files(root, live).await.map_err(failed)? {
        if !goes(&path) {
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
    let have = Have::decode(&req.have)?;
    let b = daemon_bucket_on(d).map_err(errno)?;
    let (mut revoked, mut offered) = (None, None);
    let hold = if req.live {
        let (mode, epoch, mut stop) = pre_copy::authorized(d, cell, &req.secret)?;
        let acquire = async {
            let h = held(&b, cell).await?.head;
            match mode {
                Mode::Persistent { source_token, .. } => {
                    if h.token != source_token || h.epoch != epoch || h.deleted() || h.shredded {
                        return Err(stale());
                    }
                    let of = cells::PreCopied::Persistent { token: source_token, epoch };
                    let held = cells::pre_copy_hold(d, &path, cell, of).await.map_err(errno)?;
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
                    let of = cells::PreCopied::Ephemeral;
                    let held = cells::pre_copy_hold(d, &path, cell, of).await.map_err(errno)?;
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
        // Held so that the offer stands until it is read: a VM back meanwhile waits for that.
        let held_still = cells::hold_as_it_is(d, &path, cells::CLOSE_WAIT).await.map_err(errno)?;
        // Whoever has the plan's key, for as long as its offer stands.
        let over = match pool(d)?.state(cell, &path) {
            Some(CopyState::Offered(over)) if over.plan == plan_id(&req.secret) => over,
            _ => return Err(stale()),
        };
        let offer = Offer { copy: copy_at(&path), swaps: over.swaps };
        if !offer.is_live(&held(&b, cell).await?.head) {
            return Err(stale());
        }
        offered = Some(over);
        (None, Some(held_still))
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
            let pass = match &offered {
                Some(over) => Pass::Send(over.index.as_ref(), &tx, &have),
                None => Pass::Live(&tx, &have),
            };
            let digest = walk(&path, pass).await?;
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
/// `have` says it has: those of the cell as it is offered, of the digest `expected`, with its index if
/// it is a persistent one; or, if none is, of the live one as they are now. The directory is no cell's
/// before the hand-over moves one to it: so a drain ends the copy, whatever `peer` does, and the cell
/// stays with its source.
async fn pull(
    d: &Daemon,
    p: &Plan,
    peer: &str,
    expected: Option<&Digest32>,
    into: (&Path, Vec<u8>),
) -> Result<(Counts, Option<local_cell::CellIndex>), Status> {
    crate::drain::or_started(d, pull_all(d, p, peer, expected, into)).await
}

async fn pull_all(
    d: &Daemon,
    p: &Plan,
    peer: &str,
    expected: Option<&Digest32>,
    (into, have): (&Path, Vec<u8>),
) -> Result<(Counts, Option<local_cell::CellIndex>), Status> {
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
    let mut index = (expected.is_some() && !p.is_ephemeral()).then(index::Coming::default);
    let mut hash = None;
    let mut pieces = 0..MAX_PIECES;
    loop {
        let chunk = stream.message().await?.ok_or_else(stale)?;
        if !chunk.index.is_empty() {
            // All of it before the first file.
            let coming = index.as_mut().filter(|_| hash.is_none()).ok_or_else(invalid)?;
            coming.take(&chunk.index)?;
            continue;
        }
        let hash = hash.get_or_insert_with(|| {
            let mut hash = Sha256::new();
            if let Some(index) = &index {
                index::digested(&mut hash, index.bytes());
            }
            hash
        });
        let Some(msg) = chunk.piece else {
            if chunk.digest.len() != 32
                || chunk.reused != 0
                || expected.is_some_and(|digest| chunk.digest != digest.as_slice())
                || (counts.reused == 0
                    && chunk.digest != std::mem::take(hash).finalize().as_slice())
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
            || msg.path.ends_with('/')
            || msg.migration != 0
            || !msg.holes.is_empty()
        {
            return Err(invalid());
        }
        if counts.reused == 0 && chunk.reused == 0 {
            hash.update(msg.encode_length_delimited_to_vec());
        }
        seen.insert(msg.path.clone());
        pre_copy::piece_len(&msg, chunk.reused)?;
        counts.reused += u64::from(chunk.reused);
        counts.sent += msg.bytes.len() as u64;
        // A reference needs no write, except to reconcile a file's length on its first piece. Never
        // take its bytes on trust: the digest below covers the files as they are then.
        if chunk.reused == 0 || msg.offset == 0 {
            host_fs::blocking_async(|| target::write(&dir, msg)).await?;
        }
    }
    pre_copy::prune(&dir, &seen).await?;
    drop(dir);
    // What was reused, and what was written, as it is on the disk now.
    let bytes = index.as_ref().map(index::Coming::bytes);
    if let Some(expected) = expected
        && walk(into, Pass::Staged(bytes)).await? != *expected
    {
        return Err(Status::data_loss("staged cell differs from source"));
    }
    Ok((counts, bytes.map(|bytes| index::decoded(p.cell, bytes)).transpose()?))
}

/// Brings the cell of the plan `req` from `peer`, of the digest in `digests`, and moves it here by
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

/// A plan's cell, staged here whole: its move is all it lacks.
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
    {
        d.migrations.fault.hold_while(super::TargetFault::BeforeMoves).await;
        if d.migrations.fault.armed() == Some(super::TargetFault::Unmoved) {
            return Err(Status::unavailable("interrupted before its move"));
        }
    }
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
    let landed = moved(d, &b, p, coming, &staged).await;
    #[cfg(madsim)]
    if d.migrations.fault.armed() == Some(super::TargetFault::AfterAccept) {
        return Err(Status::unavailable("interrupted after its move"));
    }
    landed?;
    copies::is_here_now(d, pool, p.cell, &staged.path).await.map_err(errno)?;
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
        copies::settle(d, p.cell).await.map_err(errno)?.ok_or_else(stale)?;
        return Ok(None);
    }
    if !c.offer.is_live(head) || !p.at_source(head) {
        return Err(offer_ended(p.cell));
    }
    refuse_a_cell_here(&copies).await?;
    // One staged whole for the same offer, by a call whose move failed.
    for CellCopy { path, state } in copies {
        let CopyState::Staged(Some(over)) = &state else { continue };
        if (over.plan, over.swaps, over.digest) != (p.id, c.offer.swaps, c.digest) {
            continue;
        }
        let hold = cells::hold_cell_alone(d, &path).await.map_err(errno)?;
        // As it was before it was held.
        if pool.state(p.cell, &path) == Some(state) {
            let disk = pool.disk_of(&path).ok_or_else(stale)?;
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
        let (pulled, index) =
            pulled.map_err(|_| Status::deadline_exceeded("staging cell tail"))??;
        counts.add(pulled);
        settle_in(d, p, &path, index).await?;
        let over = HandOver { plan: p.id, swaps: c.offer.swaps, digest: c.digest, index: None };
        pool.set(p.cell, &path, CopyState::Staged(Some(Arc::new(over))));
        #[cfg(madsim)]
        if d.migrations.fault.armed() == Some(super::TargetFault::StagedWhole) {
            d.migrations.fault.hold_while(super::TargetFault::StagedWhole).await;
            return Err(Status::unavailable("interrupted as it staged the copy"));
        }
        if bucket_cell::buggify!(0.2) {
            return Err(Status::unavailable("buggify: failed as it staged the copy"));
        }
        Ok(())
    };
    if let Err(err) = bringing.await {
        discard(d, p.cell, &path).await;
        return Err(err);
    }
    Ok(Some(Staged { path, disk, _hold: hold }))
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

/// Makes the files at `path`, just as the source's of the cell of `p`, this host's cell's, which has
/// `index` of what its bucket lacks: checked, and placed at its token.
async fn settle_in(
    d: &Daemon,
    p: &Plan,
    path: &Path,
    index: Option<local_cell::CellIndex>,
) -> Result<(), Status> {
    host_fs::blocking_async(|| d.host.local().bring(path, p.cell, index)).await.map_err(failed)?;
    match p.mode {
        Mode::Persistent { source_token, target_token, .. } => {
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
    Ok(())
}

/// Moves the cell of `p` here, as `s`: the one write of its head that a hand-over makes.
async fn moved(
    d: &Daemon,
    b: &ObjectBucket,
    p: &Plan,
    Coming { digest, offer }: &Coming,
    s: &Staged,
) -> Result<head::Held, Status> {
    let (holder, token) = match p.mode {
        Mode::Persistent { target_token, .. } => (holder(&p.key, digest)?, target_token),
        Mode::Ephemeral { .. } => (0, 0),
    };
    let target = Target { host: incarnation(d), holder, token, copy: copy_at(&s.path) };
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

#[cfg(test)]
mod tests;
