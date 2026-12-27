// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Hand-over of cells, persistent and ephemeral. The manager keeps the plan until every directory
//! is installed. Only the receiver decides Accept, after syncing the whole
//! group. Install before settling: even after a crash no ordinary take can
//! open an empty cell in place of a WAL that is still being installed.

use super::{COUNTS, PIECE, count, files, status, target};
use crate::{
    Daemon, cells,
    control::{proto::CellHandover, status as errno},
    disks::{DiskPool, ManagedDisk},
    peers::{
        self,
        proto::{CellTailChunk, CheckCellHandoverRequest, MigrateFileRequest, ReadCellTailRequest},
    },
    storage::daemon_bucket_on,
};
use bucket_cell::{
    head::{
        self,
        handover::{self, Member},
    },
    layout::{CellId, Decision},
    object_bucket::ObjectBucket,
};
use cladefs_core::Errno;
use host_fs::aio;
use prost::Message;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tonic::Status;

mod pre_copy;
use pre_copy::{Counts, Have};
pub(crate) use pre_copy::{PreCopy, allow, cancel, pre_copy};

/// Reaps expired pre-copy grants/scratch AND recovers any post-commit (or cleans up stale/aborted)
/// ephemeral `.handover-*` staging directories on managed disks.
pub(crate) async fn reap(d: &Arc<Daemon>, idle: Duration) {
    pre_copy::reap(d, idle).await;
    // While a target is interrupted about its acceptance, hold off background staging recovery so
    // tests staging a crash there cannot race a periodic reaper tick before restarting the target
    // (board 19223).
    #[cfg(madsim)]
    if matches!(
        *d.migrations.fault.lock().unwrap(),
        Some(super::TargetFault::BeforeAccept | super::TargetFault::AfterAccept)
    ) {
        return;
    }
    let Some(pool) = d.disk_pool().cloned() else {
        return;
    };
    let mut to_settle: BTreeMap<(CellId, Group), Vec<(u64, u64)>> = BTreeMap::new();
    for disk in pool.disks() {
        let Ok(mut tenants) = aio::read_dir(&disk.cells_dir).await else {
            continue;
        };
        while let Ok(Some(tenant_entry)) = tenants.next_entry().await {
            let tenant_name = tenant_entry.file_name();
            let Some(tenant) = tenant_name.to_str().and_then(base32_id::parse_padded) else {
                continue;
            };
            let tenant_dir = tenant_entry.path();
            let Ok(mut cells) = aio::read_dir(&tenant_dir).await else {
                continue;
            };
            while let Ok(Some(entry)) = cells.next_entry().await {
                let name = entry.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                let Some((_, cell_id)) = parse_stage_name(name_str) else {
                    continue;
                };
                let stage_path = entry.path();
                let cell = CellId { tenant, id: cell_id };
                let _taking = target::taking(d, cell).await;
                match aio::exists(&stage_path).await {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(err) => {
                        log::warn!(
                            "cladefsd: stating ephemeral handover staging {}: {err}",
                            stage_path.display()
                        );
                        continue;
                    }
                }
                match recover_boot_staging(d, &pool, disk, tenant, &stage_path).await {
                    Ok(RecoveryAction::Installed(settle)) => {
                        d.migrations.clear_pending_install(cell);
                        if let Some(pending) = settle {
                            to_settle
                                .entry((pending.coord, pending.group_id))
                                .or_insert(pending.members);
                        }
                    }
                    Ok(RecoveryAction::Dropped) => {
                        d.migrations.clear_pending_install(cell);
                    }
                    Ok(RecoveryAction::Kept | RecoveryAction::Skipped) => {}
                    Err(err) => {
                        log::warn!(
                            "cladefsd: reaping ephemeral handover staging {}: {err:#}",
                            stage_path.display()
                        );
                    }
                }
            }
        }
    }
    settle_ready_groups(d, &pool, to_settle).await;
}

type Group = [u8; 16];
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
    /// Whether `head`, the cell's, says that it is its source's still.
    fn is_its_sources(&self, head: &bucket_cell::layout::Head) -> bool {
        !head.deleted()
            && !head.shredded
            && match self.mode {
                Mode::Persistent { source_token, .. } => {
                    head.token == source_token
                        && (self.writer_epoch == 0 || head.epoch >= self.writer_epoch)
                }
                Mode::Ephemeral { source_inc, .. } => head.ephemeral_owner == Some(source_inc),
            }
    }
}

struct Plan {
    live: [u8; 32],
    key: [u8; 32],
    group: Group,
    first: CellId,
    memory: Option<CellId>,
    cells: Vec<Placement>,
}

fn group(key: &[u8]) -> Group {
    *Sha256::digest(key).first_chunk().expect("fixed digest prefix")
}

impl Plan {
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn decode(req: Option<&CellHandover>) -> Result<Self, Status> {
        let req = req.ok_or_else(invalid)?;
        if req.secret.len() != 32
            || req.secret.iter().all(|&v| v == 0)
            || req.cells.len() > 64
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
        let first = cells.first().ok_or_else(invalid)?.cell;
        let memory = (req.source_memory_cell != 0)
            .then_some(CellId { tenant: req.tenant, id: req.source_memory_cell });
        Ok(Self { live: pre_copy::key(req), key, group: group(&key), first, memory, cells })
    }

    /// Refuses a plan that names another host than this one as the target of its ephemeral cells:
    /// its source, asked by mistake, would clear the one copy of a cell as a stale one of a target's,
    /// and a machine that has the address of one lost would take the cell in that one's name, which
    /// no host opens it by (board 19633). That the cells' heads agree with the plan says nothing of
    /// who is asked.
    fn names_as_target(&self, d: &Daemon) -> Result<(), Status> {
        let here = cladefs_core::ephemeral_host::incarnation_on(&d.host);
        let named = |m: &Placement| match m.mode {
            Mode::Ephemeral { target_inc, .. } => target_inc == here,
            // Its tokens name no host, and no copy of it is cleared for one to come (`EEXIST`).
            Mode::Persistent { .. } => true,
        };
        if self.cells.iter().all(named) { Ok(()) } else { Err(stale()) }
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
fn bound(h: &head::Held, id: Group) -> Result<&bucket_cell::layout::Transfer, Status> {
    h.head.transfer.as_ref().filter(|t| t.group() == id).ok_or_else(stale)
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
) -> Result<Vec<Vec<u8>>, Status> {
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
    let _preparing = target::taking(d, p.first).await;
    let mut holds = Vec::new();
    let mut members = Vec::new();
    let mut digests = Vec::new();
    for m in &p.cells {
        let path = cells::managed_cell_dir(pool(d)?, m.cell).await.map_err(errno)?;
        holds.push(cells::hold_cell_alone(d, &path).await.map_err(errno)?);
        refuse_given_up(&path).await?;
        // Whichever commit the plan names: what the cell answered for since, or before a cold move,
        // whose plan names none, only this host knows it lost.
        cells::check_whole(d, &path).await.map_err(|err| Status::data_loss(err.to_string()))?;
        let source = held(&b, m.cell).await?;
        let digest = match m.mode {
            Mode::Persistent { source_token, target_token } => {
                let local = validate(d, &path, m.cell, Some(source_token), false).await?;
                // An intervening take may have the same token, even after force-drop.
                // `source.head.wal_peer` stays on `<C>head` across Accept until cold upload catches up.
                if source.head.token != source_token
                    || (m.writer_epoch != 0 && source.head.epoch != m.writer_epoch)
                {
                    return Err(stale());
                }
                local.check(m)?;
                let digest = walk(&path, Pass::Source).await?;
                let holder = holder(&p.key, &digest)?;
                members.push(Member { cell: m.cell, source, holder, token: target_token });
                digest
            }
            Mode::Ephemeral { source_inc, target_inc } => {
                validate(d, &path, m.cell, None, true).await?.check(m)?;
                if source.head.deleted()
                    || source.head.shredded
                    || source.head.end != 0
                    || source.head.ephemeral_owner != Some(source_inc)
                {
                    return Err(stale());
                }
                let digest = walk(&path, Pass::Source).await?;
                members.push(Member { cell: m.cell, source, holder: target_inc, token: 0 });
                digest
            }
        };
        digests.push(digest);
    }
    if members.iter().all(|m| m.source.head.transfer.is_none()) {
        handover::prepare(&*b, p.group, &members).await.map_err(failed)?;
        count(&COUNTS.offered, members.len() as u64);
    } else {
        // A partially prepared plan must be aborted before a new attempt.
        for m in members {
            let t = bound(&m.source, p.group)?;
            if t.decision().is_some() || t.target() != (m.holder, m.token) {
                return Err(stale());
            }
        }
    }
    #[cfg(any(target_os = "linux", madsim))]
    if !transfer.is_empty() {
        d.ram_exports().prepared(&transfer, receipt(&p, &digests)).map_err(errno)?;
    }
    Ok(digests)
}

fn receipt(p: &Plan, digests: &[Vec<u8>]) -> [u8; 32] {
    let mut hash = Sha256::new().chain_update(b"installed").chain_update(p.key);
    for digest in digests {
        hash.update(digest);
    }
    hash.finalize().into()
}

fn holder(key: &[u8], digest: &[u8]) -> Result<u64, Status> {
    let hash = Sha256::new().chain_update(key).chain_update(digest).finalize();
    Ok(u64::from_le_bytes(hash.first_chunk().copied().ok_or_else(invalid)?))
}

pub(crate) async fn abort(d: &Arc<Daemon>, req: Option<CellHandover>) -> Result<(), Status> {
    let p = Plan::decode(req.as_ref())?;
    let b = daemon_bucket_on(d).map_err(errno)?;
    // Serialize with preparation on the source and staging on the target.
    // Every receive holds its first member until its last rename is durable.
    pre_copy::revoke(d, &p).await;
    let mut locks = Vec::new();
    for m in &p.cells {
        locks.push(target::taking(d, m.cell).await);
    }
    let anchor = held(&b, p.first).await?;
    // Single-cell ephemeral handover: one atomic CAS to clear `transfer` (`Decision::Abort`), unless
    // the target's `Decision::Accept` CAS won first.
    if let [Placement { mode: Mode::Ephemeral { source_inc, target_inc }, .. }] = p.cells[..] {
        let offered = anchor.head.transfer.is_some();
        let abort = Decision::Abort;
        let outcome =
            handover::resolve_single(&*b, p.first, p.group, abort, source_inc, target_inc)
                .await
                .map_err(failed)?;
        if outcome == Decision::Accept {
            // No longer the target's, the cell moved on as its head was read: asked again, it says
            // where to.
            let answer = moved(d, &b, &p).await?.unwrap_or_else(stale);
            keep_accepted(d, &p).await?;
            return Err(answer);
        }
        if offered {
            count(&COUNTS.taken_back, 1);
        } else {
            fence_first(d, &b, &p).await?;
        }
        return discard_staged(d, &p).await;
    }
    if anchor.head.transfer.is_some() {
        take_back(&b, &p).await?;
        count(&COUNTS.taken_back, p.cells.len() as u64);
        return discard_staged(d, &p).await;
    }
    if let Some(answer) = moved(d, &b, &p).await? {
        // The first member settled, every one is installed.
        discard_staged(d, &p).await?;
        return Err(answer);
    }
    // A lost abort reply or a failed first prepare.
    for m in &p.cells {
        let h = held(&b, m.cell).await?.head;
        if h.transfer.is_some() || !m.is_its_sources(&h) {
            return Err(stale());
        }
    }
    fence_first(d, &b, &p).await?;
    discard_staged(d, &p).await
}

/// Publishes, on the first of `p`'s cells, that `p` is aborted, and settles every one of them.
async fn take_back(b: &ObjectBucket, p: &Plan) -> Result<(), Status> {
    handover::publish(b, p.first, p.group, Decision::Abort).await.map_err(failed)?;
    handover::recover(b, p.first, p.group).await.map_err(failed)?;
    Ok(())
}

/// Fences the reservation of `p`'s first cell, which its head has not: a conditional write of it may
/// be on its way still, sent by a daemon of the source that crashed, and would, once `p`'s abort had
/// answered, leave the cell reserved with nobody to end that. The others are reserved after it.
async fn fence_first(d: &Arc<Daemon>, b: &ObjectBucket, p: &Plan) -> Result<(), Status> {
    let first = p.cells.first().ok_or_else(invalid)?;
    let _closed = match first.mode {
        // Neither its writer nor its opening writes its head: a write of it here fences nobody but
        // the reservation, asked of any host, the cell open or not, and nothing else fences that.
        Mode::Ephemeral { .. } => None,
        // Its writer would be fenced, so only where the cell is, and closed. An opening since took
        // it, a write of its head.
        Mode::Persistent { source_token, .. } => {
            match closed_source(d, first.cell, source_token).await? {
                Some(closed) => Some(closed),
                None => return Ok(()),
            }
        }
    };
    let current = held(b, p.first).await?;
    if current.head.transfer.is_some() {
        // It landed since.
        return take_back(b, p).await;
    }
    if !first.is_its_sources(&current.head) {
        return Err(stale());
    }
    let retaken = matches!(first.mode, Mode::Persistent { .. })
        && first.writer_epoch != 0
        && current.head.epoch != first.writer_epoch;
    if !retaken {
        head::swap(b, p.first, &current, current.head.clone()).await.map_err(failed)?;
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

/// Removes what this host staged of `p`'s cells, a hand-over that ended with nothing moved.
async fn discard_staged(d: &Arc<Daemon>, p: &Plan) -> Result<(), Status> {
    for m in &p.cells {
        pre_copy::forget(d, m.cell, p.live).await?;
        for disk in pool(d)?.disks() {
            let stage = stage_path(disk, m.cell, p.group);
            target::drop_staged(d.host.local(), &stage).await.map_err(failed)?;
        }
    }
    Ok(())
}

/// Removes what this host staged of `cell` for any hand-over but `group`, which reserves the cell:
/// each other has ended. Before `group` is accepted, as from then on the cell's head says only whose
/// it is, not which stage holds it, and a boot would install the first it found.
async fn retire_other_stages(d: &Daemon, cell: CellId, group: Group) -> Result<(), Status> {
    for disk in pool(d)?.disks() {
        let path = DiskPool::cell_path(disk, cell);
        let mut entries = match aio::read_dir(path.parent().ok_or_else(invalid)?).await {
            Ok(entries) => entries,
            // No cell of its tenant was ever on this disk.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(failed(err)),
        };
        while let Some(entry) = entries.next_entry().await.map_err(failed)? {
            let staged = entry.file_name().to_str().and_then(parse_stage_name);
            if staged.is_some_and(|(of, id)| id == cell.id && of != group) {
                target::drop_staged(d.host.local(), &entry.path()).await.map_err(failed)?;
            }
        }
    }
    Ok(())
}

/// Keeps what this host staged of `p`'s one cell, a hand-over that was accepted: on the target, the
/// one copy of the cell if its install was cut short, which the cell's next opening finishes.
async fn keep_accepted(d: &Arc<Daemon>, p: &Plan) -> Result<(), Status> {
    pre_copy::forget(d, p.first, p.live).await?;
    for disk in pool(d)?.disks() {
        let stage = stage_path(disk, p.first, p.group);
        if aio::exists(&stage).await.map_err(failed)? {
            d.migrations.note_pending_install(p.first, disk.clone(), stage);
        }
    }
    Ok(())
}

/// What `p`'s abort answers if its target has any of its ephemeral cells, as their heads say: that it
/// has all of `p`'s (`EEXIST`), or, if others have moved again since, persistent ones among them,
/// that `p` says nothing of them any more (`ESTALE`). Removes this host's directories of the
/// ephemeral ones that are another's now, and of no other: one may have come back since, with what
/// its guest wrote here after (board 20351). A persistent cell's stays until it is dropped, as any
/// copy of one that another placement took.
async fn moved(d: &Arc<Daemon>, b: &ObjectBucket, p: &Plan) -> Result<Option<Status>, Status> {
    let here = cladefs_core::ephemeral_host::incarnation_on(&d.host);
    let (mut theirs, mut others) = (0, 0);
    let mut left = Vec::new();
    // Every head is read before anything goes.
    for m in &p.cells {
        let h = held(b, m.cell).await?.head;
        let target_inc = match m.mode {
            Mode::Ephemeral { target_inc, .. } => target_inc,
            Mode::Persistent { target_token, .. } => {
                others += u32::from(h.token != target_token);
                continue;
            }
        };
        match h.ephemeral_owner == Some(target_inc) {
            true => theirs += 1,
            false => others += 1,
        }
        // One on its way here may be installed already, its head yet to say so.
        let coming = h.transfer.as_ref().is_some_and(|t| t.target_incarnation() == here);
        if h.ephemeral_owner.is_some_and(|owner| owner != here) && !coming {
            left.push(m.cell);
        }
    }
    if theirs == 0 {
        return Ok(None);
    }
    for cell in left {
        remove_local_ephemeral(d, cell).await?;
    }
    Ok(Some(if others == 0 { errno(Errno::EEXIST) } else { stale() }))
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

/// Removes any stale local copy of ephemeral `cell` on a handover target once `<cell>head` in the
/// bucket authoritatively proves `source_inc` (not `target_inc`) owns it — e.g. a leftover from an
/// earlier handover away from this host whose local removal or parent-dir `fsync` was interrupted
/// by a crash or transient disk fault (board 19189).
pub(super) async fn remove_stale_ephemeral_target(
    d: &Arc<Daemon>,
    cell: CellId,
    source_inc: u64,
    target_inc: u64,
) -> Result<(), Status> {
    if source_inc == target_inc {
        return Ok(());
    }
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
        bound(&h, group(&req.secret))?;
        let ephemeral = h.head.ephemeral_owner.is_some();
        let expected_token = (!ephemeral).then_some(h.head.token);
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

struct Install {
    disk: Arc<ManagedDisk>,
    placement: Placement,
    stage: PathBuf,
    path: PathBuf,
}

fn stage_path(disk: &ManagedDisk, cell: CellId, group: Group) -> PathBuf {
    let name = format!(".handover-{:032x}-{:016x}", u128::from_le_bytes(group), cell.id);
    DiskPool::cell_path(disk, cell).with_file_name(name)
}

impl Install {
    async fn locate(d: &Daemon, m: Placement, p: &Plan) -> Result<Self, Status> {
        let pool = pool(d)?;
        let at = |disk: &Arc<ManagedDisk>| {
            let path = DiskPool::cell_path(disk, m.cell);
            let stage = stage_path(disk, m.cell, p.group);
            Self { disk: disk.clone(), placement: m, stage, path }
        };
        let scratch = pre_copy::scratch(d, m.cell, p.live);
        let mut selected = None;
        for disk in pool.disks() {
            let candidate = at(disk);
            let committed = aio::exists(&candidate.stage).await.map_err(failed)?
                || aio::exists(&candidate.path).await.map_err(failed)?;
            let staged =
                scratch.as_ref().is_some_and(|tmp| tmp.parent() == candidate.path.parent());
            if staged && !committed && !disk.accepts_new_cells() {
                return Err(Status::resource_exhausted("live copy disk no longer takes cells"));
            }
            if committed || staged {
                if selected.is_some() {
                    return Err(stale());
                }
                selected = Some(candidate);
            }
        }
        let out = match selected {
            Some(out) => out,
            None => at(&pool.pick_disk().map_err(errno)?),
        };
        Ok(out)
    }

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
        let mut counts = Counts::default();
        let m = self.placement;
        if aio::exists(&self.path).await.map_err(failed)? {
            return Err(errno(Errno::EEXIST));
        }
        if aio::exists(&self.stage).await.map_err(failed)? {
            // A retry after a lost response may find a previous staging
            // attempt. A valid store description says nothing about its WAL.
            if walk(&self.stage, Pass::Staged).await? != expected {
                return Err(Status::data_loss("staged cell differs from source"));
            }
        } else {
            let tmp = match pre_copy::scratch(d, m.cell, p.live) {
                Some(tmp) => tmp,
                None => {
                    let tmp =
                        DiskPool::staging_path(&self.disk, m.cell.tenant).await.map_err(errno)?;
                    aio::create_dir(&tmp).await.map_err(failed)?;
                    tmp
                }
            };
            let pulled = tokio::time::timeout(LIMIT, self.pull(d, p, peer, Some(expected), &tmp))
                .await
                .map_err(|_| Status::deadline_exceeded("staging cell tail"))
                .and_then(std::convert::identity);
            let result = match pulled {
                Ok(counts) => aio::rename(&tmp, &self.stage).await.map(|()| counts).map_err(failed),
                Err(err) => Err(err),
            };
            if result.is_err() {
                if pre_copy::scratch(d, m.cell, p.live).is_some() {
                    pre_copy::forget(d, m.cell, p.live).await?;
                } else if let Err(err) = pre_copy::discard(d, &tmp).await {
                    pre_copy::discard_later(d, &tmp, &err);
                }
            }
            counts = result?;
            pre_copy::forget(d, m.cell, p.live).await?;
        }
        aio::sync_dir(self.stage.parent().ok_or_else(invalid)?).await.map_err(failed)?;
        let (expected_token, ephemeral) = match m.mode {
            Mode::Persistent { source_token, .. } => (Some(source_token), false),
            Mode::Ephemeral { .. } => (None, true),
        };
        let local = validate(d, &self.stage, m.cell, expected_token, ephemeral).await?;
        local.check(&m)?;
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
        let m = self.placement;
        let (mut client, _channel) = super::client(d, peer).map_err(errno)?;
        let mut stream = super::within(
            LIMIT,
            client.read_cell_tail(ReadCellTailRequest {
                tenant: m.cell.tenant,
                cell: m.cell.id,
                site: peers::site_on(d).to_owned(),
                secret: if expected.is_some() { p.key } else { p.live }.to_vec(),
                live: expected.is_none(),
                have: pre_copy::hints(d, m.cell, p.live),
            }),
        )
        .await?;
        let first = stream.message().await?.ok_or_else(stale)?;
        peers::check_migration_formats(m.cell.id, first.versions)?;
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
            pre_copy::index(d, m.cell, tmp).await?;
        }
        Ok(counts)
    }

    async fn install(&self, d: &Daemon) -> Result<(), Status> {
        let m = self.placement;
        let (target_token, ephemeral) = match m.mode {
            Mode::Persistent { target_token, .. } => (Some(target_token), false),
            Mode::Ephemeral { .. } => (None, true),
        };
        if aio::exists(&self.stage).await.map_err(failed)? {
            if aio::exists(&self.path).await.map_err(failed)? {
                return Err(stale());
            }
            if let Some(token) = target_token {
                // Keep the source digest reproducible up to the decision. The
                // atomic store replacement can be replayed after any crash.
                host_fs::blocking_async(|| {
                    local_cell::place_host_local_on(d.host.local(), &self.stage, token, false)
                })
                .await
                .map_err(failed)?;
                validate(d, &self.stage, m.cell, target_token, ephemeral).await?;
            }
            aio::rename(&self.stage, &self.path).await.map_err(failed)?;
            count(&COUNTS.moved_here, 1);
        }
        validate(d, &self.path, m.cell, target_token, ephemeral).await?;
        aio::sync_dir(self.path.parent().ok_or_else(invalid)?).await.map_err(failed)?;
        pool(d)?.register_cell(m.cell, self.path.clone());
        Ok(())
    }
}

/// Finishes a post-commit ephemeral handover install whose rename/sync previously hit a transient
/// disk fault (so a subsequent open or migration on the target does not wait for the idle reaper).
pub(crate) async fn finish_pending_install(d: &Arc<Daemon>, cell: CellId) -> Result<(), Errno> {
    if d.migrations.pending_install(cell).is_none() {
        return Ok(());
    }
    let Some(pool) = d.disk_pool() else {
        return Ok(());
    };
    let _taking = target::taking(d, cell).await;
    // Re-check under `taking`: a retried `receive` or `reap` may have finished.
    let Some((disk, stage_path)) = d.migrations.pending_install(cell) else {
        return Ok(());
    };
    let final_path = DiskPool::cell_path(&disk, cell);
    let _hold = match cells::hold_cell_alone(d, &final_path).await {
        Ok(hold) => hold,
        Err(Errno::EBUSY)
            if !aio::exists(&stage_path).await.map_err(|_| Errno::EIO)?
                && aio::exists(&final_path).await.map_err(|_| Errno::EIO)? =>
        {
            pool.register_cell(cell, final_path);
            d.migrations.clear_pending_install(cell);
            return Ok(());
        }
        Err(err) => return Err(err),
    };
    let mut pending_settle = None;
    let mut clear_pending = true;
    if aio::exists(&stage_path).await.map_err(|_| Errno::EIO)? {
        match recover_boot_staging(d, pool, &disk, cell.tenant, &stage_path).await.map_err(
            |err| {
                log::warn!(
                    "cladefsd: completing pending ephemeral handover install {}: {err:#}",
                    stage_path.display()
                );
                Errno::EIO
            },
        )? {
            RecoveryAction::Installed(settle) => pending_settle = settle,
            RecoveryAction::Dropped => {}
            RecoveryAction::Kept | RecoveryAction::Skipped => clear_pending = false,
        }
    } else if aio::exists(&final_path).await.map_err(|_| Errno::EIO)? {
        if let Some(parent) = final_path.parent() {
            aio::sync_dir(parent).await.map_err(|_| Errno::EIO)?;
        }
        pool.register_cell(cell, final_path);
    }
    if clear_pending {
        d.migrations.clear_pending_install(cell);
    }
    drop(_hold);
    drop(_taking);
    if let Some(pending) = pending_settle {
        let mut to_settle = BTreeMap::new();
        to_settle.insert((pending.coord, pending.group_id), pending.members);
        settle_ready_groups(d, pool, to_settle).await;
    }
    Ok(())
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
    if digests.len() != p.cells.len() || digests.iter().any(|v| v.len() != 32) {
        return Err(invalid());
    }
    peers::check_on(d, std::slice::from_ref(&peer)).map_err(errno)?;
    let daemon = d.clone();
    let installed = receipt(&p, &digests);
    let n = target::to_the_end(d, async move { accept(&daemon, p, &peer, digests).await }).await?;
    Ok((installed.to_vec(), n.sent, n.reused))
}

async fn accept(
    d: &Arc<Daemon>,
    p: Plan,
    peer: &str,
    digests: Vec<Vec<u8>>,
) -> Result<Counts, Status> {
    let mut counts = Counts::default();
    let b = daemon_bucket_on(d).map_err(errno)?;
    // Fast single-CAS path for a single ephemeral cell: stage & fsync, verify digest, then ONE
    // bucket CAS (`resolve_single(Decision::Accept)`) moving `ephemeral_owner` to
    // `Some(target_inc)` and clearing `transfer = None`, followed by rename.
    if p.cells.len() == 1
        && let Mode::Ephemeral { source_inc, target_inc } = p.cells[0].mode
    {
        let m = p.cells[0];
        let _taking = target::taking(d, m.cell).await;
        let _reservation = pool(d)?.reserve_cell(m.cell).map_err(errno)?;
        let h = held(&b, m.cell).await?;
        if h.head.transfer.is_none() {
            if settled(&b, m).await? != target_inc {
                return Err(stale());
            }
            let i = Install::locate(d, m, &p).await?;
            match cells::hold_cell_alone(d, &i.path).await {
                Ok(_hold) => i.install(d).await?,
                Err(Errno::EBUSY)
                    if !aio::exists(&i.stage).await.map_err(failed)?
                        && aio::exists(&i.path).await.map_err(failed)? =>
                {
                    pool(d)?.register_cell(m.cell, i.path.clone());
                }
                Err(err) => return Err(errno(err)),
            }
            d.migrations.clear_pending_install(m.cell);
            return Ok(counts);
        }
        let t = bound(&h, p.group)?;
        if t.decision() == Some(Decision::Abort) || t.target() != (target_inc, 0) {
            return Err(stale());
        }
        if t.decision().is_none() && h.head.ephemeral_owner == Some(source_inc) {
            remove_stale_ephemeral_target(d, m.cell, source_inc, target_inc).await?;
            retire_other_stages(d, m.cell, p.group).await?;
        }
        let i = Install::locate(d, m, &p).await?;
        let _hold = cells::hold_cell_alone(d, &i.path).await.map_err(errno)?;
        if t.decision().is_none() {
            counts.add(i.prepare(d, &p, peer, &digests[0]).await?);
            if !i.disk.accepts_new_cells() {
                return Err(Status::resource_exhausted("hand-over disk no longer takes cells"));
            }
        }
        #[cfg(madsim)]
        if *d.migrations.fault.lock().unwrap() == Some(super::TargetFault::BeforeAccept) {
            return Err(Status::unavailable("interrupted before acceptance"));
        }
        let outcome = handover::resolve_single(
            &*b,
            m.cell,
            p.group,
            Decision::Accept,
            source_inc,
            target_inc,
        )
        .await
        .map_err(failed)?;
        if outcome == Decision::Abort {
            target::drop_staged(d.host.local(), &i.stage).await.map_err(failed)?;
            return Err(stale());
        }
        #[cfg(madsim)]
        if *d.migrations.fault.lock().unwrap() == Some(super::TargetFault::AfterAccept) {
            return Err(Status::unavailable("interrupted after acceptance"));
        }
        d.migrations.note_pending_install(m.cell, i.disk.clone(), i.stage.clone());
        i.install(d).await?;
        d.migrations.clear_pending_install(m.cell);
        if bucket_cell::buggify!(0.20) {
            return Err(Status::unavailable("buggify: the target took the cell, its answer lost"));
        }
        return Ok(counts);
    }
    let mut guards = Vec::new();
    let mut installs = Vec::new();
    for m in &p.cells {
        let taking = target::taking(d, m.cell).await;
        let reservation = pool(d)?.reserve_cell(m.cell).map_err(errno)?;
        let install = Install::locate(d, *m, &p).await?;
        let hold = cells::hold_cell_alone(d, &install.path).await.map_err(errno)?;
        guards.push((taking, reservation, hold));
        installs.push(install);
    }
    let anchor = held(&b, p.first).await?;
    let decision = if anchor.head.transfer.is_none() {
        // A lost final response. Do not treat an unrelated later take as this decision.
        for (i, digest) in installs.iter().zip(&digests) {
            let m = i.placement;
            let expected = expected_target_holder(&p.key, m, digest)?;
            if settled(&b, m).await? != expected {
                return Err(stale());
            }
            let (target_token, ephemeral) = match m.mode {
                Mode::Persistent { target_token, .. } => (Some(target_token), false),
                Mode::Ephemeral { .. } => (None, true),
            };
            validate(d, &i.path, m.cell, target_token, ephemeral).await?;
        }
        return Ok(counts);
    } else {
        bound(&anchor, p.group)?.decision()
    };
    if decision == Some(Decision::Abort) {
        return Err(stale());
    }
    for (i, digest) in installs.iter().zip(&digests) {
        let m = i.placement;
        let h = held(&b, m.cell).await?;
        let owner = expected_target_holder(&p.key, m, digest)?;
        let target_token = match m.mode {
            Mode::Persistent { target_token, .. } => target_token,
            Mode::Ephemeral { .. } => 0,
        };
        if decision.is_some() && h.head.transfer.is_none() {
            // A previous attempt settled a prefix of the followers.
            if settled(&b, m).await? != owner {
                return Err(stale());
            }
        } else if bound(&h, p.group)?.target() != (owner, target_token) {
            return Err(stale());
        }
        if decision.is_none() {
            if let Mode::Ephemeral { source_inc, target_inc } = m.mode
                && source_inc != target_inc
                && h.head.ephemeral_owner == Some(source_inc)
            {
                if aio::exists(&i.path).await.map_err(failed)? {
                    // `_hold` on `i.path` is already held in `guards` above.
                    host_fs::blocking_async(|| {
                        local_cell::remove_cell_dir_on(d.host.local(), &i.path)
                    })
                    .await
                    .map_err(failed)?;
                    pool(d)?.forget_cell(m.cell);
                }
                retire_other_stages(d, m.cell, p.group).await?;
            }
            counts.add(i.prepare(d, &p, peer, digest).await?);
        }
    }
    if decision.is_none() {
        if installs.iter().any(|i| !i.disk.accepts_new_cells()) {
            return Err(Status::resource_exhausted("hand-over disk no longer takes cells"));
        }
        handover::publish(&*b, p.first, p.group, Decision::Accept).await.map_err(failed)?;
    }
    #[cfg(madsim)]
    if *d.migrations.fault.lock().unwrap() == Some(super::TargetFault::AfterAccept) {
        return Err(Status::unavailable("interrupted after acceptance"));
    }
    for i in &installs {
        i.install(d).await?;
    }
    handover::recover(&*b, p.first, p.group).await.map_err(failed)?;
    // If a persistent member's preserved `wal_peer` points to THIS host's own address with an
    // older (pre-restart) incarnation—e.g. a 2-host migration where the target was also the
    // source's backup peer and restarted between `Accept` and `install`—the digest-verified tail
    // is now durably installed on this host's disk, so clear the dead self-incarnation while
    // leaving any third-host `wal_peer` intact until cold upload catches up (review #1540 #6492).
    if let Some(own_addr) = peers::address_on(d)
        && let Some(store) = d.peer_wal_store()
    {
        let own_inc = store.incarnation();
        for i in &installs {
            if let Mode::Persistent { target_token, .. } = i.placement.mode
                && let Ok(h) = held(&*b, i.placement.cell).await
                && h.head.token == target_token
                && h.head.transfer.is_none()
                && h.head
                    .wal_peer
                    .as_ref()
                    .is_some_and(|peer| peer.addr == own_addr && peer.incarnation != own_inc)
            {
                let next = bucket_cell::layout::Head { wal_peer: None, ..h.head.clone() };
                // Best-effort CAS clear: if another holder already took the cell, leave it alone.
                let _ = head::swap(&*b, i.placement.cell, &h, next).await;
            }
        }
    }
    Ok(counts)
}

fn expected_target_holder(key: &[u8], m: Placement, digest: &[u8]) -> Result<u64, Status> {
    match m.mode {
        Mode::Persistent { .. } => holder(key, digest),
        Mode::Ephemeral { target_inc, .. } => Ok(target_inc),
    }
}

async fn settled(b: &ObjectBucket, m: Placement) -> Result<u64, Status> {
    let h = held(b, m.cell).await?.head;
    if h.transfer.is_some() || h.deleted() || h.shredded {
        return Err(stale());
    }
    match m.mode {
        Mode::Persistent { target_token, .. } => {
            if h.token != target_token {
                return Err(stale());
            }
            Ok(h.holder)
        }
        Mode::Ephemeral { target_inc, .. } => {
            let owner = h.ephemeral_owner.ok_or_else(stale)?;
            if h.end != 0 || owner != target_inc {
                return Err(stale());
            }
            Ok(owner)
        }
    }
}

/// Parses `.handover-<32 hex group>-<16 hex cell_id>` created by [`stage_path`].
pub(crate) fn parse_stage_name(name: &str) -> Option<(Group, u64)> {
    let rest = name.strip_prefix(".handover-")?;
    let (group_hex, cell_hex) = rest.split_once('-')?;
    if group_hex.len() != 32 || cell_hex.len() != 16 {
        return None;
    }
    // Non-hex names are not handover staging directories; skip them.
    let group_val = u128::from_str_radix(group_hex, 16).ok()?;
    // Non-hex cell IDs are not handover staging directories; skip them.
    let cell_id = u64::from_str_radix(cell_hex, 16).ok()?;
    Some((group_val.to_le_bytes(), cell_id))
}

pub(crate) struct PendingSettle {
    coord: CellId,
    group_id: Group,
    members: Vec<(u64, u64)>,
}

enum StagingDisposition {
    /// Ownership is committed to this host (`my_inc`): rename staged dir into place and register.
    /// `Some(PendingSettle)` means the bucket transfer is accepted and still needs settlement once
    /// every member of the group is installed locally.
    Install(Option<PendingSettle>),
    /// The handover targeting `my_inc` is still undecided (`decision == None`); preserve staging.
    Keep,
    /// Aborted, mismatched, deleted/ended, or settled to another host: safe to drop.
    Drop,
}

pub(crate) enum RecoveryAction {
    Installed(Option<PendingSettle>),
    Kept,
    Dropped,
    Skipped,
}

fn head_owned_by(h: &bucket_cell::layout::Head, my_inc: u64) -> bool {
    !h.deleted() && !h.shredded && h.end == 0 && h.ephemeral_owner == Some(my_inc)
}

async fn classify_staging(
    b: &ObjectBucket,
    cell: CellId,
    group_id: Group,
    my_inc: u64,
) -> anyhow::Result<StagingDisposition> {
    let Some(h) = head::get(b, cell).await? else {
        return Ok(StagingDisposition::Drop);
    };
    if h.deleted() || h.shredded || h.end != 0 || h.ephemeral_owner.is_none() {
        return Ok(StagingDisposition::Drop);
    }
    let Some(t) = h.transfer.as_ref() else {
        return Ok(if head_owned_by(&h, my_inc) {
            StagingDisposition::Install(None)
        } else {
            StagingDisposition::Drop
        });
    };
    if t.group() != group_id || t.target_incarnation() != my_inc {
        return Ok(StagingDisposition::Drop);
    }
    let coord_id = t.members().first().map_or(cell.id, |m| m.0);
    let coord = CellId { tenant: cell.tenant, id: coord_id };
    let decision = if coord == cell {
        t.decision()
    } else {
        // Multi-member follower: `Transfer::check_cell` forbids storing `decision` on followers
        // (`index != 0`), so the authoritative decision lives on `coord` (`members[0]`).
        let coord_head = head::get(b, coord).await?;
        let coord_transfer = coord_head
            .as_ref()
            .filter(|ch| !ch.deleted() && !ch.shredded)
            .and_then(|ch| ch.transfer.as_ref())
            .filter(|ct| ct.group() == group_id && ct.members() == t.members());
        match coord_transfer {
            Some(ct) => ct.decision(),
            None => {
                // `handover::recover` settles every follower before clearing the coordinator.
                // Re-read `<cell>head` so a settlement that completed between the two GETs cannot
                // mistake an accepted follower for an aborted one.
                let Some(now) = head::get(b, cell).await? else {
                    return Ok(StagingDisposition::Drop);
                };
                if now.deleted() || now.shredded || now.end != 0 {
                    return Ok(StagingDisposition::Drop);
                }
                return Ok(match now.transfer.as_ref() {
                    None if head_owned_by(&now, my_inc) => StagingDisposition::Install(None),
                    None => StagingDisposition::Drop,
                    Some(nt) if nt.group() == group_id && nt.target_incarnation() == my_inc => {
                        log::warn!(
                            "cladefsd: follower {cell} still bound to handover group while \
                             coordinator {coord} has no matching transfer; keeping staging"
                        );
                        StagingDisposition::Keep
                    }
                    Some(_) => StagingDisposition::Drop,
                });
            }
        }
    };
    Ok(match decision {
        Some(Decision::Accept) => StagingDisposition::Install(Some(PendingSettle {
            coord,
            group_id,
            members: t.members().to_vec(),
        })),
        None => StagingDisposition::Keep,
        Some(Decision::Abort) => StagingDisposition::Drop,
    })
}

async fn all_members_installed(
    pool: &DiskPool,
    tenant: u64,
    group_id: Group,
    members: &[(u64, u64)],
) -> anyhow::Result<bool> {
    if members.is_empty() {
        return Ok(false);
    }
    for &(id, _) in members {
        let member = CellId { tenant, id };
        let mut has_final = false;
        for disk in pool.disks() {
            if aio::exists(&stage_path(disk, member, group_id)).await? {
                return Ok(false);
            }
            if aio::exists(&DiskPool::cell_path(disk, member)).await? {
                has_final = true;
            }
        }
        if !has_final {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Settles accepted handover groups in the bucket once every member of each group has already been
/// installed at its final path (so persistent siblings still staged in `.handover-*` are never
/// settled before `ReceiveCellHandover` installs them, and ephemeral siblings are all renamed
/// before clearing the group's transfers). Must be called with no `target::taking` locks held.
async fn settle_ready_groups(
    d: &Arc<Daemon>,
    pool: &DiskPool,
    to_settle: BTreeMap<(CellId, Group), Vec<(u64, u64)>>,
) {
    if to_settle.is_empty() {
        return;
    }
    let b = match daemon_bucket_on(d) {
        Ok(b) => b,
        Err(err) => {
            log::warn!("cladefsd: opening bucket to settle accepted handovers: {err}");
            return;
        }
    };
    for ((coord, group_id), members) in to_settle {
        let _taking = target::taking(d, coord).await;
        match all_members_installed(pool, coord.tenant, group_id, &members).await {
            Ok(true) => {
                if let Err(err) = handover::recover(&*b, coord, group_id).await {
                    log::warn!("cladefsd: settling accepted handover {coord}: {err}");
                }
            }
            Ok(false) => {
                log::info!(
                    "cladefsd: deferring bucket settlement for handover {coord} until all \
                     members are installed"
                );
            }
            Err(err) => {
                log::warn!("cladefsd: checking installed handover members for {coord}: {err:#}");
            }
        }
    }
}

/// Scans every managed disk in `pool` for leftover ephemeral `.handover-*` staging directories
/// during daemon boot, completes all local accepted renames across every disk/tenant first, and
/// only then settles fully-installed accepted groups in the bucket.
pub(crate) async fn recover_all_boot_staging(
    d: &Arc<Daemon>,
    pool: &Arc<DiskPool>,
) -> anyhow::Result<()> {
    let disks: Vec<Arc<ManagedDisk>> = pool.disks().iter().cloned().collect();
    let mut to_settle: BTreeMap<(CellId, Group), Vec<(u64, u64)>> = BTreeMap::new();
    for disk in &disks {
        let Ok(mut tenants) = aio::read_dir(&disk.cells_dir).await else { continue };
        while let Ok(Some(tenant_entry)) = tenants.next_entry().await {
            let tenant_name = tenant_entry.file_name();
            let Some(tenant_str) = tenant_name.to_str() else { continue };
            let Some(tenant) = base32_id::parse_padded(tenant_str) else { continue };
            let Ok(mut items) = aio::read_dir(tenant_entry.path()).await else { continue };
            while let Ok(Some(item)) = items.next_entry().await {
                let name = item.file_name();
                if name.to_str().is_some_and(|s| s.starts_with(".handover-"))
                    && let RecoveryAction::Installed(Some(pending)) =
                        recover_boot_staging(d, pool, disk, tenant, &item.path()).await?
                {
                    to_settle.entry((pending.coord, pending.group_id)).or_insert(pending.members);
                }
            }
        }
    }
    settle_ready_groups(d, pool, to_settle).await;
    Ok(())
}

/// Recovers an ephemeral `.handover-<group>-<cell>` staging directory found during daemon boot or
/// idle reaping (storage v11): classifies `<cell>head` (and, for multi-member followers, the
/// coordinator `<members[0]>head`) in the bucket; renames accepted/owned staging directories into
/// place, preserves undecided ones, and drops aborted/mismatched/stale ones.
/// Non-ephemeral (persistent) `.handover-*` staging directories are left intact for VM manager
/// recovery.
pub(crate) async fn recover_boot_staging(
    d: &Arc<Daemon>,
    pool: &Arc<DiskPool>,
    disk: &Arc<ManagedDisk>,
    tenant: u64,
    stage_path: &Path,
) -> anyhow::Result<RecoveryAction> {
    let Some(name) = stage_path.file_name().and_then(|n| n.to_str()) else {
        return Ok(RecoveryAction::Skipped);
    };
    let Some((group_id, cell_id)) = parse_stage_name(name) else {
        return Ok(RecoveryAction::Skipped);
    };
    let is_eph = match host_fs::blocking_async(|| local_cell::host_ephemeral(stage_path)).await {
        Ok(eph) => eph,
        Err(err)
            if err.chain().any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            }) || aio::metadata(stage_path.join(local_cell::DESCRIPTION))
                .await
                .is_ok_and(|m| m.len() == 0) =>
        {
            // A `.handover-*` directory without a durable non-empty `store` description was
            // interrupted before staging finished and could never have committed a bucket CAS;
            // drop it.
            target::drop_staged(d.host.local(), stage_path).await?;
            return Ok(RecoveryAction::Dropped);
        }
        Err(err) => return Err(err),
    };
    if !is_eph {
        return Ok(RecoveryAction::Skipped);
    }
    let cell = CellId { tenant, id: cell_id };
    let b = daemon_bucket_on(d).map_err(|e| anyhow::anyhow!("opening bucket: {e}"))?;
    let my_inc = cladefs_core::ephemeral_host::incarnation_on(&d.host);
    match classify_staging(&*b, cell, group_id, my_inc).await? {
        StagingDisposition::Install(settle) => {
            let final_path = DiskPool::cell_path(disk, cell);
            if !aio::exists(&final_path).await? {
                aio::rename(stage_path, &final_path).await?;
                count(&COUNTS.moved_here, 1);
                if let Some(parent) = final_path.parent() {
                    aio::sync_dir(parent).await?;
                }
            } else {
                target::drop_staged(d.host.local(), stage_path).await?;
            }
            pool.register_cell(cell, final_path);
            log::info!("cladefsd: completed post-commit ephemeral handover rename for {cell}");
            Ok(RecoveryAction::Installed(settle))
        }
        StagingDisposition::Keep => {
            log::info!("cladefsd: keeping undecided ephemeral handover staging {cell}");
            Ok(RecoveryAction::Kept)
        }
        StagingDisposition::Drop => {
            target::drop_staged(d.host.local(), stage_path).await?;
            log::info!("cladefsd: dropped uncommitted ephemeral handover staging {cell}");
            Ok(RecoveryAction::Dropped)
        }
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
        settled(&b, m).await?;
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
    let stream = read(
        d,
        ReadCellTailRequest {
            live: true,
            tenant: p.first.tenant,
            cell: p.first.id,
            secret: p.live.to_vec(),
            site: peers::site_on(d).to_owned(),
            have: vec![],
        },
    )
    .await?
    .into_inner();
    Ok(move || stream.is_closed())
}
