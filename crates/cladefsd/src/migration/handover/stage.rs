// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What a hand-over's target staged of a cell: whole, checked and synced, a rename away from being
//! the cell's directory. Once the cell's head says that it is this host's, the stage is the one copy
//! of the cell, so whoever finds one goes by the head: the boot, before anything opens a cell; the
//! cell's next opening, for a stage this daemon knows of; and the reaper.

use super::*;
use crate::disks::ManagedDisk;
#[cfg(madsim)]
use crate::migration::TargetFault;
use std::io;

/// A copy of a cell on one of this host's disks, for one hand-over.
#[derive(Clone)]
pub(crate) struct Stage {
    pub(super) disk: Arc<ManagedDisk>,
    pub(in crate::migration) cell: CellId,
    /// The hand-over it is for.
    pub(super) id: Id,
    /// The holder that the cell's head has once that hand-over is accepted: none for an ephemeral
    /// cell, whose head has this host's incarnation then. Nor for a persistent one's that a build
    /// before 2026-12-28 staged, which installed it before the head said that it was accepted.
    pub(super) holder: Option<u64>,
}

impl Stage {
    /// `.handover-<32 hex digits of id>-<16 of cell>[-<16 of holder>]`.
    fn name(&self) -> String {
        let name = format!(".handover-{:032x}-{:016x}", u128::from_le_bytes(self.id), self.cell.id);
        match self.holder {
            None => name,
            Some(holder) => format!("{name}-{holder:016x}"),
        }
    }

    pub(super) fn path(&self) -> PathBuf {
        self.installed().with_file_name(self.name())
    }

    /// Where it goes: the cell's directory.
    pub(super) fn installed(&self) -> PathBuf {
        DiskPool::cell_path(&self.disk, self.cell)
    }

    /// That of the directory named `name` of a cell of `tenant`'s on `disk`: none if it is no stage.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn parse(disk: &Arc<ManagedDisk>, tenant: u64, name: &str) -> Option<Self> {
        let mut fields = name.strip_prefix(".handover-")?.split('-');
        let hex = |field: &str, digits: usize| {
            let digit = |c: u8| c.is_ascii_digit() || (b'a'..=b'f').contains(&c);
            if field.len() != digits || !field.bytes().all(digit) {
                return None;
            }
            // Only digits, 32 at most, reach it: no error is dropped.
            u128::from_str_radix(field, 16).ok()
        };
        // 16 digits fit: no error is dropped.
        let number = |field| hex(field, 16).and_then(|n| u64::try_from(n).ok());
        let id = hex(fields.next()?, 32)?.to_le_bytes();
        let cell = CellId { tenant, id: number(fields.next()?)? };
        let holder = match fields.next() {
            None => None,
            Some(field) => Some(number(field)?),
        };
        fields.next().is_none().then(|| Self { disk: disk.clone(), cell, id, holder })
    }

    /// It, named for `holder`: one that an earlier build staged says none, and once the head says
    /// no more of the hand-over than whose the cell is, only the name says that the stage is it.
    /// Before the head is settled, then, and durably, even if an earlier try renamed it: that one's
    /// sync may have failed.
    pub(super) async fn named_for(self, holder: Option<u64>) -> io::Result<Self> {
        let named = Self { holder, ..self.clone() };
        let (from, to) = (self.path(), named.path());
        if from != to && aio::exists(&from).await? {
            aio::rename(&from, &to).await?;
        }
        if let Some(dir) = to.parent() {
            aio::sync_dir(dir).await?;
        }
        Ok(named)
    }

    /// Checks that this host has the copy, before the head is settled for it: staged, or installed
    /// and placed by `token`, a persistent cell's. A directory of the cell alone says nothing: its
    /// source has one, too, and may be asked by mistake.
    pub(super) async fn check_here(&self, d: &Daemon, token: Option<u64>) -> Result<(), Status> {
        if aio::exists(&self.path()).await.map_err(failed)? {
            return Ok(());
        }
        let path = self.installed();
        if !aio::exists(&path).await.map_err(failed)? {
            return Err(Status::data_loss("this host lacks the copy it accepted"));
        }
        validate(d, &path, self.cell, token).await.map(drop)
    }

    /// Makes it the cell's directory, `head`, the cell's, saying that it is this host's. Asked again,
    /// finishes what is left of it, if anything is.
    pub(super) async fn install(
        &self,
        d: &Daemon,
        b: &ObjectBucket,
        head: &Head,
    ) -> Result<(), Status> {
        let token = head.ephemeral_owner.is_none().then_some(head.token);
        let (stage, path) = (self.path(), self.installed());
        let staged = aio::exists(&stage).await.map_err(failed)?;
        if !staged {
            validate(d, &path, self.cell, token).await?;
        } else if aio::exists(&path).await.map_err(failed)? {
            return Err(stale());
        }
        // The copy is here, and its stage still says to a boot after a crash that this is not done.
        self.forget_own_dead_backup(d, b, head).await?;
        if staged {
            if let Some(token) = token {
                // Keep the source digest reproducible up to the decision. The atomic store
                // replacement can be replayed after any crash.
                host_fs::blocking_async(|| {
                    local_cell::place_host_local_on(d.host.local(), &stage, token, false)
                })
                .await
                .map_err(failed)?;
                validate(d, &stage, self.cell, Some(token)).await?;
            }
            aio::rename(&stage, &path).await.map_err(failed)?;
            count(&COUNTS.moved_here, 1);
            validate(d, &path, self.cell, token).await?;
        }
        aio::sync_dir(path.parent().ok_or_else(invalid)?).await.map_err(failed)?;
        pool(d)?.register_cell(self.cell, path);
        Ok(())
    }

    /// Clears the cell's backup peer, if that is this host before it restarted: the cell's whole log,
    /// checked against its digest, is on this host's disk now, and no peer of that incarnation will
    /// answer, without which the cell doesn't open. As in a move between two hosts, each the other's
    /// backup. A third host's stays until the cell's upload catches up (review #1540 #6492).
    async fn forget_own_dead_backup(
        &self,
        d: &Daemon,
        b: &ObjectBucket,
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
        let found = held(b, self.cell).await?;
        let whose = |head: &Head| (head.ephemeral_owner, head.holder, head.token);
        if found.head.transfer.is_some()
            || !live(&found.head)
            || whose(&found.head) != whose(taken)
            || !dead(&found.head)
        {
            return Ok(());
        }
        let next = Head { wal_peer: None, ..found.head.clone() };
        match head::swap(b, self.cell, &found, next).await {
            // Another took it since, and its backup is its own to see to.
            Ok(_) | Err(bucket_cell::Error::Fenced) => Ok(()),
            Err(err) => Err(failed(err)),
        }
    }

    /// What `head`, the cell's, says of it, `here` being this host's incarnation.
    fn verdict(&self, head: &Head, here: u64) -> Verdict {
        if !live(head) || head.end != 0 && head.ephemeral_owner.is_some() {
            return Verdict::Drop;
        }
        match &head.transfer {
            Some(t) if t.group() == self.id => {
                if head.ephemeral_owner.is_some() && t.target_incarnation() != here {
                    // For the host that had this disk before.
                    return Verdict::Drop;
                }
                match t.decision() {
                    // Of several cells, by a build before: that build ends it.
                    _ if !t.alone() => Verdict::Keep,
                    None => Verdict::Keep,
                    Some(Decision::Accept) => {
                        let persistent = head.ephemeral_owner.is_none();
                        Verdict::Accept(persistent.then_some(t.target().0))
                    }
                    Some(Decision::Abort) => Verdict::Drop,
                }
            }
            // As the hand-over left it, accepted. Nobody took the cell since: a taking starts with
            // an opening, which finishes this first.
            _ if match head.ephemeral_owner {
                Some(owner) => self.holder.is_none() && owner == here,
                None => self.holder == Some(head.holder),
            } =>
            {
                Verdict::Install
            }
            _ => Verdict::Drop,
        }
    }

    /// Does what the cell's head says of it.
    async fn settle(self, d: &Arc<Daemon>) -> anyhow::Result<Settled> {
        let mut stage = self;
        let cell = stage.cell;
        // Without a whole description it was cut short before it was staged, and never accepted.
        let whole = match aio::metadata(stage.path().join(local_cell::DESCRIPTION)).await {
            Ok(found) => found.len() != 0,
            Err(err) if err.kind() == io::ErrorKind::NotFound => false,
            Err(err) => return Err(err.into()),
        };
        if !whole {
            return stage.drop_as(d, "not whole").await;
        }
        let b = daemon_bucket_on(d).map_err(|err| anyhow::anyhow!("opening bucket: {err}"))?;
        let Some(mut head) = head::get(&*b, cell).await? else {
            return stage.drop_as(d, "the cell is gone").await;
        };
        match stage.verdict(&head, incarnation(d)) {
            Verdict::Drop => return stage.drop_as(d, "the hand-over was not accepted").await,
            Verdict::Keep => {
                // It may be accepted yet, by a write on its way as this daemon started.
                log::info!("cladefsd: keeping what an undecided hand-over staged of {cell}");
                d.migrations.note_pending_install(stage);
                return Ok(Settled::Kept);
            }
            Verdict::Accept(holder) => {
                stage = stage.named_for(holder).await?;
                (_, head) = handover::resolve(&*b, cell, stage.id, Decision::Accept).await?;
            }
            Verdict::Install => {}
        }
        if aio::exists(&stage.installed()).await? {
            return stage.drop_as(d, "installed already").await;
        }
        stage
            .install(d, &b, &head)
            .await
            .map_err(|status| anyhow::anyhow!("installing: {status}"))?;
        log::info!("cladefsd: installed {cell}, which a hand-over had taken");
        Ok(Settled::Gone)
    }

    async fn drop_as(&self, d: &Daemon, why: &str) -> anyhow::Result<Settled> {
        target::drop_staged(d.host.local(), &self.path()).await?;
        log::info!("cladefsd: dropped what a hand-over staged of {}: {why}", self.cell);
        Ok(Settled::Gone)
    }
}

enum Verdict {
    /// Accepted, and the cell this host's.
    Install,
    /// Accepted by a build before, the cell not given to this host yet, but to be by this holder.
    Accept(Option<u64>),
    /// Undecided.
    Keep,
    /// Aborted, or of a cell that is another's or gone.
    Drop,
}

/// What became of a stage.
#[derive(PartialEq)]
enum Settled {
    /// Installed or dropped.
    Gone,
    /// Its hand-over is undecided.
    Kept,
}

/// The names in `dir`: none if it isn't there.
async fn names(dir: &Path) -> io::Result<Vec<String>> {
    let mut entries = match aio::read_dir(dir).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut names = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        names.extend(entry.file_name().to_str().map(str::to_owned));
    }
    Ok(names)
}

/// What this host staged of the cells of `tenant` on `disk`.
async fn on(disk: &Arc<ManagedDisk>, tenant: u64) -> io::Result<Vec<Stage>> {
    let dir = disk.cells_dir.join(base32_id::Padded(tenant).to_string());
    let names = names(&dir).await?;
    Ok(names.iter().filter_map(|name| Stage::parse(disk, tenant, name)).collect())
}

/// What this host staged of `cell`, on any disk.
pub(super) async fn of_cell(d: &Daemon, cell: CellId) -> io::Result<Vec<Stage>> {
    let mut stages = Vec::new();
    // Without a disk pool it stages nothing.
    for disk in d.disk_pool().map_or(&[][..], |pool| pool.disks()) {
        stages.extend(on(disk, cell.tenant).await?.into_iter().filter(|stage| stage.cell == cell));
    }
    Ok(stages)
}

/// What this host staged, of any cell.
async fn all(pool: &DiskPool) -> io::Result<Vec<Stage>> {
    let mut stages = Vec::new();
    for disk in pool.disks() {
        for tenant in names(&disk.cells_dir).await? {
            if let Some(tenant) = base32_id::parse_padded(&tenant) {
                stages.extend(on(disk, tenant).await?);
            }
        }
    }
    Ok(stages)
}

/// Removes what this host staged of `cell` for hand-over `id`, which ended with nothing moved.
pub(super) async fn discard(d: &Daemon, cell: CellId, id: Id) -> io::Result<()> {
    for stage in of_cell(d, cell).await?.into_iter().filter(|stage| stage.id == id) {
        target::drop_staged(d.host.local(), &stage.path()).await?;
    }
    Ok(())
}

/// Removes what this host staged of `cell` for any hand-over, and holder, but `kept`, which reserves
/// the cell: each other has ended. Before that one is accepted, as from then on an ephemeral cell's
/// head says only whose it is, not which stage holds it, and a boot would install the first it found.
pub(super) async fn retire_others(
    d: &Daemon,
    cell: CellId,
    kept: (Id, Option<u64>),
) -> io::Result<()> {
    for stage in of_cell(d, cell).await?.into_iter().filter(|s| (s.id, s.holder) != kept) {
        target::drop_staged(d.host.local(), &stage.path()).await?;
    }
    Ok(())
}

/// Finishes the install of `cell`, which a hand-over took and an earlier try left staged, before the
/// cell is opened or moved on.
pub(crate) async fn finish_pending_install(d: &Arc<Daemon>, cell: CellId) -> Result<(), Errno> {
    if d.migrations.pending_install(cell).is_none() {
        return Ok(());
    }
    let Some(pool) = d.disk_pool() else { return Ok(()) };
    let _taking = target::taking(d, cell).await;
    // Re-check under `taking`: a retried `receive` or `reap` may have finished.
    let Some(stage) = d.migrations.pending_install(cell) else { return Ok(()) };
    let failed = |err: anyhow::Error| {
        log::warn!("cladefsd: finishing the hand-over of {cell}: {err:#}");
        Errno::EIO
    };
    let exists = async |path: PathBuf| aio::exists(&path).await.map_err(|err| failed(err.into()));
    let path = stage.installed();
    let _hold = match cells::hold_cell_alone(d, &path).await {
        Ok(hold) => hold,
        Err(Errno::EBUSY) if !exists(stage.path()).await? && exists(path.clone()).await? => {
            pool.register_cell(cell, path);
            d.migrations.clear_pending_install(cell);
            return Ok(());
        }
        Err(err) => return Err(err),
    };
    if exists(stage.path()).await? {
        if stage.settle(d).await.map_err(failed)? == Settled::Kept {
            return Ok(());
        }
    } else if exists(path.clone()).await? {
        if let Some(parent) = path.parent() {
            aio::sync_dir(parent).await.map_err(|err| failed(err.into()))?;
        }
        pool.register_cell(cell, path);
    }
    d.migrations.clear_pending_install(cell);
    Ok(())
}

/// Settles every stage that a run before left, as the daemon boots, before it serves: one of a cell
/// that is this host's is installed, or the cell's opening would find none of it.
pub(crate) async fn recover_all_boot_staging(
    d: &Arc<Daemon>,
    pool: &DiskPool,
) -> anyhow::Result<()> {
    for stage in all(pool).await? {
        let path = stage.path();
        stage.settle(d).await.map_err(|err| err.context(path.display().to_string()))?;
    }
    Ok(())
}

/// Reaps expired pre-copy grants and scratch, and settles what hand-overs left staged.
pub(crate) async fn reap(d: &Arc<Daemon>, idle: Duration) {
    pre_copy::reap(d, idle).await;
    d.migrations.forget_aborted();
    // While a target is interrupted about its acceptance, hold off background staging recovery so
    // tests staging a crash there cannot race a periodic reaper tick before restarting the target
    // (board 19223).
    #[cfg(madsim)]
    if matches!(
        *d.migrations.fault.lock().unwrap(),
        Some(TargetFault::BeforeAccept | TargetFault::AfterAccept)
    ) {
        return;
    }
    let Some(pool) = d.disk_pool() else { return };
    let stages = match all(pool).await {
        Ok(stages) => stages,
        Err(err) => {
            log::warn!("cladefsd: looking for what hand-overs left staged, again later: {err}");
            return;
        }
    };
    for stage in stages {
        let (cell, path) = (stage.cell, stage.path());
        let _taking = target::taking(d, cell).await;
        let settled = match aio::exists(&path).await {
            // Gone since it was listed.
            Ok(false) => continue,
            Ok(true) => stage.settle(d).await,
            Err(err) => Err(err.into()),
        };
        match settled {
            Ok(Settled::Gone) => d.migrations.clear_pending_install(cell),
            Ok(Settled::Kept) => {}
            Err(err) => {
                log::warn!("cladefsd: settling {}, again later: {err:#}", path.display());
            }
        }
    }
}
