// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Hand-over of a cell, persistent or ephemeral: one plan, one cell, the same steps. The source
//! [`start`]s it, which reserves the cell in the bucket. The target ([`receive`]) copies it to its
//! own disk, syncs it, takes it by one write of the cell's head, and installs what it copied
//! ([`stage`]), which a boot or the cell's next opening finishes if a crash cut it short. The kinds
//! differ in what names whose the cell is ([`Mode`]), and in that a persistent one's own description
//! gets its new token as it is installed.
//!
//! A VM's cells move at the same time, a plan each, which its manager keeps until each has ended.

use super::{COUNTS, PIECE, count, files, status, target};
use crate::{
    Daemon, cells,
    control::{proto::CellHandover, saying, status as errno},
    disks::DiskPool,
    peers::{
        self,
        proto::{CellTailChunk, CheckCellHandoverRequest, MigrateFileRequest, ReadCellTailRequest},
    },
    storage::daemon_bucket_on,
};
use bucket_cell::{
    head::{
        self,
        handover::{self, Offer},
    },
    layout::{CellId, Decision, Head},
    object_bucket::ObjectBucket,
};
use cladefs_core::Errno;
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
mod stage;
use pre_copy::{Counts, Have};
pub(crate) use pre_copy::{PreCopy, allow, cancel, pre_copy};
pub(crate) use stage::{Stage, finish_pending_install, reap, recover_all_boot_staging};

/// What names a hand-over in the cell's head and on the target's disk: a hash of its plan.
pub(super) type Id = [u8; 16];
type Sender = tokio::sync::mpsc::Sender<Result<CellTailChunk, Status>>;
pub(crate) type Tail = tokio_stream::wrappers::ReceiverStream<Result<CellTailChunk, Status>>;
// Bound even an endless stream of empty entries. At 1 MiB per full
// piece this leaves 64K entries in addition to the 64 GiB byte limit.
const MAX_PIECES: usize = 128 << 10;
const LIMIT: Duration = Duration::from_secs(30);
fn stale() -> Status {
    errno(Errno::ESTALE)
}
fn invalid() -> Status {
    errno(Errno::EINVAL)
}
fn failed(e: impl Into<anyhow::Error>) -> Status {
    status("persistent hand-over", e)
}

/// Whose the plan's cell is before and after, by what names it in the cell's head: a placement, by
/// its token, or an ephemeral cell's host, by its incarnation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Persistent { source_token: u64, target_token: u64 },
    Ephemeral { source_inc: u64, target_inc: u64 },
}

pub(crate) struct Plan {
    live: [u8; 32],
    pub(crate) key: [u8; 32],
    id: Id,
    pub(crate) cell: CellId,
    pub(crate) memory: Option<CellId>,
    mode: Mode,
    committed: u64,
    writer_epoch: u64,
}

fn id(key: &[u8]) -> Id {
    *Sha256::digest(key).first_chunk().expect("fixed digest prefix")
}

impl Plan {
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub(crate) fn decode(req: Option<&CellHandover>) -> Result<Self, Status> {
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
        if req.secret.len() != 32
            || req.secret.iter().all(|&v| v == 0)
            || c.cell == 0
            || c.cell == req.source_memory_cell
        {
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
        let of = |cell| CellId { tenant: req.tenant, id: cell };
        Ok(Self {
            live: pre_copy::key(req),
            key,
            id: id(&key),
            cell: of(c.cell),
            memory: (req.source_memory_cell != 0).then(|| of(req.source_memory_cell)),
            mode,
            committed: c.committed,
            writer_epoch: c.writer_epoch,
        })
    }

    /// Refuses a plan that names another host than this one as the target of its ephemeral cell:
    /// its source, asked by mistake, would clear the one copy of the cell as a stale one of a
    /// target's, and a machine that has the address of one lost would take the cell in that one's
    /// name, which no host opens it by (board 19633). That the cell's head agrees with the plan
    /// says nothing of who is asked.
    fn names_as_target(&self, d: &Daemon) -> Result<(), Status> {
        match self.mode {
            Mode::Ephemeral { target_inc, .. } if target_inc != incarnation(d) => Err(stale()),
            // A persistent one's tokens name no host, and no copy of it is cleared for one to come
            // (`EEXIST`).
            Mode::Ephemeral { .. } | Mode::Persistent { .. } => Ok(()),
        }
    }

    fn ephemeral(&self) -> bool {
        matches!(self.mode, Mode::Ephemeral { .. })
    }

    /// The token that the source's copy says it is placed by: an ephemeral cell has none.
    fn source_token(&self) -> Option<u64> {
        match self.mode {
            Mode::Persistent { source_token, .. } => Some(source_token),
            Mode::Ephemeral { .. } => None,
        }
    }

    /// The token that the target's copy is placed by.
    fn target_token(&self) -> Option<u64> {
        match self.mode {
            Mode::Persistent { target_token, .. } => Some(target_token),
            Mode::Ephemeral { .. } => None,
        }
    }

    /// Whether `head`, the cell's, says that it is its source's still.
    fn at_source(&self, head: &Head) -> bool {
        live(head)
            && match self.mode {
                Mode::Persistent { source_token, .. } => {
                    head.ephemeral_owner.is_none()
                        && head.token == source_token
                        && (self.writer_epoch == 0 || head.epoch >= self.writer_epoch)
                }
                Mode::Ephemeral { source_inc, .. } => head.ephemeral_owner == Some(source_inc),
            }
    }

    /// Whether `head`, the cell's, says that it is its target's.
    fn at_target(&self, head: &Head) -> bool {
        live(head)
            && match self.mode {
                Mode::Persistent { target_token, .. } => {
                    head.ephemeral_owner.is_none() && head.token == target_token
                }
                Mode::Ephemeral { target_inc, .. } => head.ephemeral_owner == Some(target_inc),
            }
    }

    /// What names the cell its target's once it has the copy whose digest is `digest`: the holder and
    /// the token of the target's placement, or its incarnation and no token.
    fn target(&self, digest: &[u8]) -> Result<(u64, u64), Status> {
        match self.mode {
            Mode::Persistent { target_token, .. } => {
                let hash = Sha256::new().chain_update(self.key).chain_update(digest).finalize();
                let holder = hash.first_chunk().copied().ok_or_else(invalid)?;
                Ok((u64::from_le_bytes(holder), target_token))
            }
            Mode::Ephemeral { target_inc, .. } => Ok((target_inc, 0)),
        }
    }

    /// The same, as far as a stage's name says it ([`Stage`]).
    fn stage_holder(&self, (holder, _): (u64, u64)) -> Option<u64> {
        (!self.ephemeral()).then_some(holder)
    }

    /// Whether `head` is as this hand-over left it, accepted with the copy that `target` is for: not
    /// if the target's placement took the cell since, or by another way.
    fn accepted(&self, head: &Head, (holder, _): (u64, u64)) -> bool {
        head.transfer.is_none()
            && self.at_target(head)
            && (self.ephemeral() || head.holder == holder)
    }

    /// Checks the closed log that recovering a copy came to: a hand-over's quiesced commit is a lower
    /// bound on it. Detach drains outstanding ordered commits and relocation can advance it too.
    /// The source's writer epoch fences intervening takes. The digest binds the destination to the
    /// complete closed log, byte for byte.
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

fn live(head: &Head) -> bool {
    !head.deleted() && !head.shredded
}

/// This host's incarnation, which names it as an ephemeral cell's.
fn incarnation(d: &Daemon) -> u64 {
    cladefs_core::ephemeral_host::incarnation_on(&d.host)
}

fn pool(d: &Daemon) -> Result<&Arc<DiskPool>, Status> {
    d.disk_pool().ok_or_else(|| errno(Errno::ENOTSUP))
}

/// The disks, every one of them online: on one that isn't may be what an earlier hand-over staged of
/// a cell, which nothing tells from what this one would once the cell is this host's, or a copy of
/// the cell. As for a cell that is found on none ([`DiskPool::find_cell`]).
fn every_disk(d: &Daemon) -> Result<&Arc<DiskPool>, Status> {
    let pool = pool(d)?;
    match pool.degraded().is_empty() {
        true => Ok(pool),
        false => Err(saying(Errno::EIO, "a disk is offline: this host takes no cell".to_owned())),
    }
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
) -> Result<u64, Status> {
    // An ephemeral cell has no token.
    let ephemeral = expected_token.is_none();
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

/// Refuses the cell directory at `path` if no daemon opens it any more: moved, no host could.
async fn refuse_given_up(path: &Path) -> Result<(), Status> {
    match cladefs_core::open_cell::given_up(path).await.map_err(failed)? {
        true => Err(errno(Errno::EBUSY)),
        false => Ok(()),
    }
}

pub(crate) async fn start(
    d: &Arc<Daemon>,
    req: Option<CellHandover>,
    transfer: Vec<u8>,
) -> Result<Vec<u8>, Status> {
    let p = Plan::decode(req.as_ref())?;
    match (p.memory, transfer.as_slice()) {
        (None, []) => {}
        (None, _) | (Some(_), []) => return Err(invalid()),
        #[cfg(any(target_os = "linux", madsim))]
        (Some(memory), ticket) => {
            d.ram_exports().bind_plan(ticket, memory, p.cell, p.key).map_err(errno)?
        }
        #[cfg(not(any(target_os = "linux", madsim)))]
        (Some(_), _) => return Err(errno(Errno::ENOTSUP)),
    }
    pre_copy::revoke(d, &p).await;
    peers::check_on(d, &[]).map_err(errno)?;
    let b = daemon_bucket_on(d).map_err(errno)?;
    finish_pending_install(d, p.cell).await.map_err(errno)?;
    let _preparing = target::taking(d, p.cell).await;
    if d.migrations.aborted(&p.id) {
        // Its abort came first, and answered that nothing moves the cell by this plan any more.
        return Err(stale());
    }
    let path = cells::managed_cell_dir(pool(d)?, p.cell).await.map_err(errno)?;
    let _hold = cells::hold_cell_alone(d, &path).await.map_err(errno)?;
    refuse_given_up(&path).await?;
    // Whichever commit the plan names: what the cell answered for since, or before a cold move,
    // whose plan names none, only this host knows it lost.
    cells::check_whole(d, &path).await.map_err(|err| Status::data_loss(err.to_string()))?;
    let source = held(&b, p.cell).await?;
    // An intervening take may have the same token, even after force-drop. `source.head.wal_peer`
    // stays on `<C>head` across Accept until cold upload catches up.
    let retaken = !p.ephemeral() && p.writer_epoch != 0 && source.head.epoch != p.writer_epoch;
    if !p.at_source(&source.head) || retaken || (p.ephemeral() && source.head.end != 0) {
        return Err(stale());
    }
    p.check_log(validate(d, &path, p.cell, p.source_token()).await?)?;
    let digest = walk(&path, Pass::Source).await?;
    let target = p.target(&digest)?;
    match &source.head.transfer {
        None => {
            let (holder, token) = target;
            let offer = Offer { cell: p.cell, source, holder, token };
            handover::reserve(&*b, p.id, &offer).await.map_err(failed)?;
            count(&COUNTS.offered, 1);
        }
        // Asked again, its answer lost.
        Some(t) if t.group() == p.id && t.decision().is_none() && t.target() == target => {}
        Some(_) => return Err(stale()),
    }
    #[cfg(any(target_os = "linux", madsim))]
    if !transfer.is_empty() {
        d.ram_exports().prepared(&transfer, p.cell, receipt(&p, &digest)).map_err(errno)?;
    }
    Ok(digest)
}

fn receipt(p: &Plan, digest: &[u8]) -> [u8; 32] {
    Sha256::new()
        .chain_update(b"installed")
        .chain_update(p.key)
        .chain_update(digest)
        .finalize()
        .into()
}

/// Ends the plan's hand-over, unless its target took the cell, and says where the cell is.
pub(crate) async fn abort(d: &Arc<Daemon>, req: Option<CellHandover>) -> Result<(), Status> {
    let p = Plan::decode(req.as_ref())?;
    let b = daemon_bucket_on(d).map_err(errno)?;
    // Serialize with preparation on the source and staging on the target, which holds this until its
    // rename is durable.
    pre_copy::revoke(d, &p).await;
    let _taking = target::taking(d, p.cell).await;
    let (ended, head) =
        handover::resolve(&*b, p.cell, p.id, Decision::Abort).await.map_err(failed)?;
    if ended == Some(Decision::Abort) {
        count(&COUNTS.taken_back, 1);
    } else if ended == Some(Decision::Accept) || p.at_target(&head) {
        left_for_target(d, &p, &head).await?;
        return Err(errno(Errno::EEXIST));
    } else if p.at_source(&head) {
        fence(d, &b, &p).await?;
    } else {
        // Another plan moved it since, and this one says nothing of it any more. What this host has
        // of it stays: it may be the cell's one copy.
        return Err(stale());
    }
    pre_copy::forget(d, p.cell, p.live).await?;
    stage::discard(d, p.cell, p.id).await.map_err(failed)?;
    d.migrations.note_aborted(p.id);
    Ok(())
}

/// Clears up after a hand-over that was accepted, `head` the cell's. On its source, removes the copy
/// of an ephemeral cell; a persistent one's stays until it is dropped, as any copy of one that
/// another placement took. On its target, keeps the stage, the one copy of the cell if its install
/// was cut short, for the cell's next opening to install.
async fn left_for_target(d: &Arc<Daemon>, p: &Plan, head: &Head) -> Result<(), Status> {
    pre_copy::forget(d, p.cell, p.live).await?;
    for stage in stage::of_cell(d, p.cell).await.map_err(failed)? {
        if stage.id == p.id {
            d.migrations.note_pending_install(stage);
        }
    }
    if head.ephemeral_owner.is_some_and(|owner| owner != incarnation(d)) {
        remove_local_ephemeral(d, p.cell).await?;
    }
    Ok(())
}

/// Fences the reservation of `p`'s cell, which its head has not: a conditional write of it may be on
/// its way still, sent by a daemon of the source that crashed, and would, once `p`'s abort had
/// answered, leave the cell reserved with nobody to end that.
async fn fence(d: &Arc<Daemon>, b: &ObjectBucket, p: &Plan) -> Result<(), Status> {
    let _closed = match p.mode {
        // Neither its writer nor its opening writes its head: a write of it here fences nobody but
        // the reservation, asked of any host, the cell open or not, and nothing else fences that.
        Mode::Ephemeral { .. } => None,
        // Its writer would be fenced, so only where the cell is, and closed. An opening since took
        // it, a write of its head.
        Mode::Persistent { source_token, .. } => {
            match closed_source(d, p.cell, source_token).await? {
                Some(closed) => Some(closed),
                None => return Ok(()),
            }
        }
    };
    let current = held(b, p.cell).await?;
    if current.head.transfer.is_some() {
        // It landed since.
        let (ended, _) =
            handover::resolve(b, p.cell, p.id, Decision::Abort).await.map_err(failed)?;
        return if ended == Some(Decision::Abort) { Ok(()) } else { Err(stale()) };
    }
    if !p.at_source(&current.head) {
        return Err(stale());
    }
    let retaken = !p.ephemeral() && p.writer_epoch != 0 && current.head.epoch != p.writer_epoch;
    if !retaken {
        head::swap(b, p.cell, &current, current.head.clone()).await.map_err(failed)?;
    }
    Ok(())
}

/// Persistent cell `cell` held closed, if this host is the source that has it by `token`: not if it
/// is open here, nor if what this host has of it is what another placement left.
async fn closed_source(
    d: &Arc<Daemon>,
    cell: CellId,
    token: u64,
) -> Result<Option<cells::AloneHold>, Status> {
    let Some(path) = cells::find_managed_cell(pool(d)?, cell).await.map_err(errno)? else {
        return Ok(None);
    };
    let closed = match cells::hold_cell_alone(d, &path).await {
        Ok(closed) => closed,
        Err(Errno::EBUSY) => return Ok(None),
        Err(err) => return Err(errno(err)),
    };
    // Its tombstone says it, of one whose drop was cut short.
    let described = aio::exists(path.join(local_cell::DESCRIPTION)).await.map_err(failed)?;
    let placed = host_fs::blocking_async(|| match described {
        true => local_cell::host_token(&path).map(Some),
        false => Ok(local_cell::host_deleted_bucket_cell(&path)?.map(|(_, placed, ..)| placed)),
    });
    let placed = match placed.await.map_err(failed)? {
        Some(Some(placed)) => placed,
        Some(None) => cladefs_core::bucket::host_token_on(&d.host)
            .map_err(|refused| failed(anyhow::Error::msg(refused)))?,
        // Nothing of it is left but its directory.
        None => return Ok(None),
    };
    Ok((placed == token).then_some(closed))
}

async fn remove_local_ephemeral(d: &Arc<Daemon>, cell: CellId) -> Result<(), Status> {
    let pool = pool(d)?;
    if let Some(path) = cells::find_managed_cell(pool, cell).await.map_err(errno)? {
        let _hold = cells::hold_cell_alone(d, &path).await.map_err(errno)?;
        host_fs::blocking_async(|| local_cell::remove_cell_dir_on(d.host.local(), &path))
            .await
            .map_err(failed)?;
    } else {
        // A prior `remove_cell_dir_on` may have unlinked the directory in memory and then failed on
        // `sync_dir(parent)` with a transient disk fault; sync any existing tenant directory on
        // retry so a subsequent power loss cannot resurrect the removed cell (board 19189).
        for disk in pool.disks() {
            if let Some(parent) = DiskPool::cell_path(disk, cell).parent()
                && aio::exists(parent).await.map_err(failed)?
            {
                aio::sync_dir(parent).await.map_err(failed)?;
            }
        }
    }
    pool.forget_cell(cell);
    Ok(())
}

/// Removes any stale local copy of ephemeral `cell` on a hand-over's target once `<cell>head` in the
/// bucket authoritatively proves that its source owns it: a leftover from an earlier hand-over away
/// from this host whose local removal or parent-dir `fsync` was interrupted by a crash or transient
/// disk fault (board 19189).
async fn remove_stale_ephemeral_target(d: &Arc<Daemon>, cell: CellId) -> Result<(), Status> {
    let pool = pool(d)?;
    for disk in pool.disks() {
        let stale_path = DiskPool::cell_path(disk, cell);
        if !aio::exists(&stale_path).await.map_err(failed)? {
            continue;
        }
        let _hold = cells::hold_cell_alone(d, &stale_path).await.map_err(errno)?;
        host_fs::blocking_async(|| local_cell::remove_cell_dir_on(d.host.local(), &stale_path))
            .await
            .map_err(failed)?;
        pool.forget_cell(cell);
    }
    Ok(())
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

async fn walk(root: &Path, pass: Pass<'_>) -> Result<Vec<u8>, Status> {
    let tx = match pass {
        Pass::Send(tx, have) => Some((tx, have)),
        _ => None,
    };
    let mut hash = Sha256::new();
    let live = tx.is_some_and(|(_, have)| have.live);
    if matches!(pass, Pass::Staged)
        && aio::exists(root.join("store.deleted")).await.map_err(failed)?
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
    Ok(hash.finalize().to_vec())
}

pub(crate) async fn read(d: &Arc<Daemon>, req: ReadCellTailRequest) -> Result<Tail, Status> {
    if req.secret.len() != 32 || req.cell == 0 {
        return Err(invalid());
    }
    let cell = CellId { tenant: req.tenant, id: req.cell };
    let path = cells::managed_cell_dir(pool(d)?, cell).await.map_err(errno)?;
    let have = Have::decode(&req.have, req.live)?;
    let b = daemon_bucket_on(d).map_err(errno)?;
    let mut revoked = None;
    let hold = if req.live {
        let (mode, epoch, mut stop) = pre_copy::authorized(d, cell, &req.secret)?;
        let acquire = async {
            let h = held(&b, cell).await?.head;
            match mode {
                Mode::Persistent { source_token, .. } => {
                    if h.token != source_token
                        || h.epoch != epoch
                        || h.transfer.is_some()
                        || h.deleted()
                        || h.shredded
                    {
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
                        || h.transfer.is_some()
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
        let h = held(&b, cell).await?;
        if h.head.transfer.as_ref().is_none_or(|t| t.group() != id(&req.secret)) {
            return Err(stale());
        }
        let expected_token = h.head.ephemeral_owner.is_none().then_some(h.head.token);
        validate(d, &path, cell, expected_token).await?;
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

/// Where the target puts the cell: what it stages, and so the disk it installs that on.
struct Install {
    stage: Stage,
}

impl Install {
    /// On the disk that has some of it already, if one has. `holder` is what a stage's name says of
    /// whom it is for.
    async fn locate(d: &Daemon, p: &Plan, holder: Option<u64>) -> Result<Self, Status> {
        let pool = pool(d)?;
        let staged = stage::of_cell(d, p.cell).await.map_err(failed)?;
        let scratch = pre_copy::scratch(d, p.cell, p.live);
        let mut selected = None;
        for disk in pool.disks() {
            let found = staged.iter().find(|s| s.id == p.id && Arc::ptr_eq(&s.disk, disk));
            let stage = found.cloned().unwrap_or_else(|| Stage {
                disk: disk.clone(),
                cell: p.cell,
                id: p.id,
                holder,
            });
            let committed =
                found.is_some() || aio::exists(&stage.installed()).await.map_err(failed)?;
            let pulled =
                scratch.as_ref().is_some_and(|tmp| tmp.parent() == stage.installed().parent());
            if pulled && !committed && !disk.accepts_new_cells() {
                return Err(Status::resource_exhausted("live copy disk no longer takes cells"));
            }
            if committed || pulled {
                if selected.is_some() {
                    return Err(stale());
                }
                selected = Some(stage);
            }
        }
        let stage = match selected {
            Some(stage) => stage,
            None => {
                let disk = pool.pick_disk().map_err(errno)?;
                Stage { disk, cell: p.cell, id: p.id, holder }
            }
        };
        Ok(Self { stage })
    }

    /// Stages the whole cell, checked against the digest `expected` and synced: pulled from `peer`,
    /// but for what is here already.
    async fn prepare(
        &self,
        d: &Arc<Daemon>,
        p: &Plan,
        peer: &str,
        expected: &[u8],
    ) -> Result<Counts, Status> {
        // A step of the target's failing with the errno given, as its disk's would.
        fail::fail_point!("cladefsd::staging_handover", |errno| {
            let errno = errno.expect("cladefsd::staging_handover=return(ERRNO)");
            Err(failed(Errno::from_raw(errno.parse().expect("an errno's number"))))
        });
        let (stage, disk) = (self.stage.path(), &self.stage.disk);
        let mut counts = Counts::default();
        if aio::exists(&self.stage.installed()).await.map_err(failed)? {
            return Err(errno(Errno::EEXIST));
        }
        if aio::exists(&stage).await.map_err(failed)? {
            // A retry after a lost response may find a previous staging
            // attempt. A valid store description says nothing about its WAL.
            if walk(&stage, Pass::Staged).await? != expected {
                return Err(Status::data_loss("staged cell differs from source"));
            }
        } else {
            let tmp = match pre_copy::scratch(d, p.cell, p.live) {
                Some(tmp) => tmp,
                None => {
                    let tmp = DiskPool::staging_path(disk, p.cell.tenant).await.map_err(errno)?;
                    aio::create_dir(&tmp).await.map_err(failed)?;
                    tmp
                }
            };
            let pulled = tokio::time::timeout(LIMIT, self.pull(d, p, peer, Some(expected), &tmp))
                .await
                .map_err(|_| Status::deadline_exceeded("staging cell tail"))
                .and_then(std::convert::identity);
            let result = match pulled {
                Ok(counts) => aio::rename(&tmp, &stage).await.map(|()| counts).map_err(failed),
                Err(err) => Err(err),
            };
            if result.is_err() {
                if pre_copy::scratch(d, p.cell, p.live).is_some() {
                    pre_copy::forget(d, p.cell, p.live).await?;
                } else if let Err(err) = pre_copy::discard(d, &tmp).await {
                    pre_copy::discard_later(d, &tmp, &err);
                }
            }
            counts = result?;
            pre_copy::forget(d, p.cell, p.live).await?;
        }
        aio::sync_dir(stage.parent().ok_or_else(invalid)?).await.map_err(failed)?;
        p.check_log(validate(d, &stage, p.cell, p.source_token()).await?)?;
        Ok(counts)
    }

    /// Pulls the cell from `peer` into `tmp`, which nothing owns until the hand-over is accepted:
    /// so a drain ends it, whatever `peer` does, and a closing copy's source keeps its cell.
    async fn pull(
        &self,
        d: &Daemon,
        p: &Plan,
        peer: &str,
        expected: Option<&[u8]>,
        tmp: &Path,
    ) -> Result<Counts, Status> {
        crate::drain::or_started(d, self.pull_all(d, p, peer, expected, tmp)).await
    }

    async fn pull_all(
        &self,
        d: &Daemon,
        p: &Plan,
        peer: &str,
        expected: Option<&[u8]>,
        tmp: &Path,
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
                have: pre_copy::hints(d, p.cell, p.live),
            }),
        )
        .await?;
        let first = stream.message().await?.ok_or_else(stale)?;
        peers::check_migration_formats(p.cell.id, first.versions)?;
        let dir = host_fs::blocking_async(|| local_cell::HostDir::new_on(d.host.local(), tmp))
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
                    || expected.is_some_and(|digest| chunk.digest != digest)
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
        if let Some(expected) = expected {
            if walk(tmp, Pass::Staged).await? != expected {
                return Err(Status::data_loss("staged cell differs from source"));
            }
            target::sync_tree(tmp).await.map_err(failed)?;
        } else {
            pre_copy::index(d, p.cell, tmp).await?;
        }
        Ok(counts)
    }
}

pub(crate) async fn receive(
    d: &Arc<Daemon>,
    req: Option<CellHandover>,
    peer: String,
    digests: Vec<Vec<u8>>,
) -> Result<(Vec<u8>, u64, u64), Status> {
    #[cfg(madsim)]
    if *d.migrations.fault.lock().unwrap() == Some(super::TargetFault::FileUnanswered) {
        std::future::pending::<()>().await;
    }
    let p = Plan::decode(req.as_ref())?;
    p.names_as_target(d)?;
    let [digest] = <[Vec<u8>; 1]>::try_from(digests).map_err(|_| invalid())?;
    if digest.len() != 32 {
        return Err(invalid());
    }
    peers::check_on(d, std::slice::from_ref(&peer)).map_err(errno)?;
    let daemon = d.clone();
    let installed = receipt(&p, &digest);
    let n = target::to_the_end(d, async move { accept(&daemon, p, &peer, &digest).await }).await?;
    Ok((installed.to_vec(), n.sent, n.reused))
}

/// Takes the plan's cell, asked for the first time or again: copies it from `peer`, but for what is
/// here already, takes it by one write of its head, and installs it.
async fn accept(d: &Arc<Daemon>, p: Plan, peer: &str, digest: &[u8]) -> Result<Counts, Status> {
    let mut counts = Counts::default();
    let b = daemon_bucket_on(d).map_err(errno)?;
    let target = p.target(digest)?;
    let _taking = target::taking(d, p.cell).await;
    let _reservation = pool(d)?.reserve_cell(p.cell).map_err(errno)?;
    let found = held(&b, p.cell).await?.head;
    let undecided = match &found.transfer {
        // A final answer that was lost. Do not treat an unrelated later take as this decision.
        None if p.accepted(&found, target) => false,
        Some(t) if t.group() == p.id && t.alone() && t.target() == target => {
            // An earlier build's, of a persistent cell, may be written before the cell is given.
            t.decision().is_none()
        }
        _ => return Err(stale()),
    };
    if found.transfer.is_some() {
        every_disk(d)?;
    }
    if undecided {
        if let Mode::Ephemeral { source_inc, .. } = p.mode
            && found.ephemeral_owner == Some(source_inc)
        {
            remove_stale_ephemeral_target(d, p.cell).await?;
        }
        stage::retire_others(d, p.cell, (p.id, p.stage_holder(target))).await.map_err(failed)?;
    }
    let mut i = Install::locate(d, &p, p.stage_holder(target)).await?;
    let path = i.stage.installed();
    let _hold = match cells::hold_cell_alone(d, &path).await {
        Ok(hold) => hold,
        // Installed, and opened since.
        Err(Errno::EBUSY)
            if found.transfer.is_none()
                && !aio::exists(&i.stage.path()).await.map_err(failed)?
                && aio::exists(&path).await.map_err(failed)? =>
        {
            pool(d)?.register_cell(p.cell, path);
            d.migrations.clear_pending_install(p.cell);
            return Ok(counts);
        }
        Err(err) => return Err(errno(err)),
    };
    if undecided {
        counts = i.prepare(d, &p, peer, digest).await?;
        if !i.stage.disk.accepts_new_cells() {
            return Err(Status::resource_exhausted("hand-over disk no longer takes cells"));
        }
        #[cfg(madsim)]
        if *d.migrations.fault.lock().unwrap() == Some(super::TargetFault::BeforeAccept) {
            return Err(Status::unavailable("interrupted before acceptance"));
        }
    }
    let mut now = found;
    if now.transfer.is_some() {
        if !i.stage.present().await.map_err(failed)? {
            // Accepted by an earlier build, and its copy gone. Nothing but the reservation says which
            // copy is the cell, if that turns up.
            return Err(Status::data_loss("this host lacks the copy it accepted"));
        }
        // Noted before the cell is this host's: from then on its stage is all there is of it, and an
        // opening that found none would go on from the bucket, without what the stage has.
        i.stage = i.stage.named_for(p.stage_holder(target)).await.map_err(failed)?;
        d.migrations.note_pending_install(i.stage.clone());
        (_, now) = handover::resolve(&*b, p.cell, p.id, Decision::Accept).await.map_err(failed)?;
        if !p.accepted(&now, target) {
            target::drop_staged(d.host.local(), &i.stage.path()).await.map_err(failed)?;
            d.migrations.clear_pending_install(p.cell);
            return Err(stale());
        }
        #[cfg(madsim)]
        if *d.migrations.fault.lock().unwrap() == Some(super::TargetFault::AfterAccept) {
            return Err(Status::unavailable("interrupted after acceptance"));
        }
    }
    i.stage.install(d, p.target_token()).await?;
    d.migrations.clear_pending_install(p.cell);
    forget_own_dead_backup(d, &b, &p, &now).await?;
    if bucket_cell::buggify!(0.20) {
        return Err(Status::unavailable("buggify: the target took the cell, its answer lost"));
    }
    Ok(counts)
}

/// Clears the cell's backup peer, if that is this host before it restarted: the cell's whole log,
/// checked against its digest, is on this host's disk now, and no peer of that incarnation will
/// answer. As in a move between two hosts, each the other's backup. A third host's stays until the
/// cell's upload catches up (review #1540 #6492).
async fn forget_own_dead_backup(
    d: &Daemon,
    b: &ObjectBucket,
    p: &Plan,
    taken: &Head,
) -> Result<(), Status> {
    let (Some(addr), Some(store)) = (peers::address_on(d), d.peer_wal_store()) else {
        return Ok(());
    };
    let dead = |head: &Head| {
        head.wal_peer
            .as_ref()
            .is_some_and(|peer| peer.addr == addr && peer.incarnation != store.incarnation())
    };
    if !dead(taken) {
        return Ok(());
    }
    let found = held(b, p.cell).await?;
    if found.head.transfer.is_some() || !p.at_target(&found.head) || !dead(&found.head) {
        return Ok(());
    }
    let next = Head { wal_peer: None, ..found.head.clone() };
    match head::swap(b, p.cell, &found, next).await {
        // Another took it since, and its backup is its own to see to.
        Ok(_) | Err(bucket_cell::Error::Fenced) => Ok(()),
        Err(err) => Err(failed(err)),
    }
}

pub(crate) async fn check(d: &Arc<Daemon>, req: CheckCellHandoverRequest) -> Result<(), Status> {
    let cell = CellId { tenant: req.tenant, id: req.cell };
    let path = cells::managed_cell_dir(pool(d)?, cell).await.map_err(errno)?;
    #[cfg(any(target_os = "linux", madsim))]
    if !d.ram_exports().received(&req.receiver, cell.tenant) {
        return Err(Status::failed_precondition("receiver is no longer live"));
    }
    #[cfg(not(any(target_os = "linux", madsim)))]
    if !req.receiver.is_empty() {
        return Err(stale());
    }
    // The bucket reservation settled before the first open. StatCell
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

/// Checks that the plan's cell is settled at its target, serving its peers at `peer`, and installed
/// there, beside the RAM that `receiver` got.
#[cfg(any(target_os = "linux", madsim))]
pub(crate) async fn confirmed(
    d: &Arc<Daemon>,
    p: &Plan,
    peer: &str,
    receiver: &[u8],
) -> Result<(), Status> {
    let b = daemon_bucket_on(d).map_err(errno)?;
    let (mut client, _channel) = super::client(d, peer).map_err(errno)?;
    let head = held(&b, p.cell).await?.head;
    if head.transfer.is_some() || !p.at_target(&head) {
        return Err(stale());
    }
    let asked = CheckCellHandoverRequest {
        site: peers::site_on(d).to_owned(),
        tenant: p.cell.tenant,
        cell: p.cell.id,
        token: p.target_token().unwrap_or(0),
        receiver: receiver.to_vec(),
    };
    super::within(LIMIT, client.check_cell_handover(asked)).await?;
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
