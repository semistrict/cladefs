// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: daemon-owned JBOD disk pool (`[[disks]]`), placement, cell-ID lookup, and live
//! per-disk governance (hotbed question 547).
//!
//! Callers never pick host directories: `cladefsd` owns every configured disk root and lays out
//! `cells/<TENANT>/<CELL>.<COPY>` ([`cladefs_core::copies`]) and `part-cache/` inside each root
//! automatically. As it owns them, what it has in memory of them ([`DiskPool::copies`]) is all
//! there is: listed at boot, and kept up with each directory made and removed.

use bucket_cell::host_disk::{DiskHeadroom, DiskPlacement, DiskPolicy, HostDisk};
use cladefs_core::config::{DiskDefaultsConfig, DiskEntryConfig};
use cladefs_core::{CellId, Errno, cell_dir, copies};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Subdirectory inside each managed disk root holding cell directories (`<TENANT>/<CELL>.<COPY>`).
pub(crate) const CELLS_SUBDIR: &str = "cells";
/// Subdirectory inside each managed disk root holding that disk's part-cache shard.
pub(crate) const PART_CACHE_SUBDIR: &str = "part-cache";
/// The directory made in a managed disk's root, and removed, as its daemon boots ([`takes_writes`]).
const PROBE: &str = ".cladefsd-probe";

/// One managed local disk inside [`DiskPool`].
#[derive(Debug)]
pub(crate) struct ManagedDisk {
    /// Operator-facing stable disk ID (e.g. `"nvme0"` or `"disk-0"`).
    pub id: String,
    /// `<root>/cells` where cell directories live as `<TENANT>/<CELL>.<COPY>`, padded.
    pub cells_dir: PathBuf,
    /// Per-filesystem [`HostDisk`] carrying live accounting, allowance, caps, and health.
    pub host_disk: Arc<HostDisk>,
    /// Per-entry policy copy so virtual multi-disk setups sharing one test filesystem still track
    /// distinct per-entry placement/cap governance independently.
    policy: Mutex<DiskPolicy>,
    /// True if another [`ManagedDisk`] in this pool shares the same `st_dev` (single-FS tests).
    shared_fs: bool,
    /// cladefs: its root, locked for the daemon's life: one extent daemon owns a disk, and its
    /// cells, which nothing else opens beside it (the user, 2026-11-26, board 14305).
    #[allow(dead_code, reason = "held for its lock")]
    owned: host_fs::aio::Flock,
}

impl ManagedDisk {
    /// Current placement mode for this managed disk entry.
    pub(crate) fn placement(&self) -> DiskPlacement {
        if self.shared_fs {
            self.policy.lock().unwrap().placement
        } else {
            self.host_disk.placement()
        }
    }

    /// Configured hard cap for this managed disk entry.
    pub(crate) fn cap(&self) -> Option<u64> {
        if self.shared_fs { self.policy.lock().unwrap().cap } else { self.host_disk.cap() }
    }

    /// Configured part-cache cap for this managed disk entry.
    pub(crate) fn cache_cap(&self) -> Option<u64> {
        if self.shared_fs {
            self.policy.lock().unwrap().cache_cap
        } else {
            self.host_disk.cache_cap()
        }
    }

    /// Configured dirty-page budget for this managed disk entry.
    pub(crate) fn dirty_budget(&self) -> Option<u64> {
        if self.shared_fs {
            self.policy.lock().unwrap().dirty_budget
        } else {
            self.host_disk.dirty_budget()
        }
    }

    /// Whether new cells may be placed on this managed disk entry.
    pub(crate) fn accepts_new_cells(&self) -> bool {
        self.host_disk.health() == bucket_cell::host_disk::DiskHealthState::Online
            && self.placement() == DiskPlacement::ReadWrite
    }

    /// Spare bytes available for placing new cells on this managed disk entry.
    pub(crate) fn spare(&self) -> u64 {
        let allowance = self.host_disk.allowance();
        let effective = match self.cap() {
            Some(cap) => allowance.min(cap),
            None => allowance,
        };
        effective
            .saturating_sub(self.host_disk.cells.charged())
            .saturating_sub(self.host_disk.wal.get())
    }
}

/// Live runtime governance update applied via `SetDiskGovernance`.
#[derive(Clone, Debug, Default)]
pub(crate) struct GovernanceUpdate {
    /// `Some(Some(bytes))` sets a cap, `Some(None)` clears it, `None` leaves unchanged.
    pub cap: Option<Option<u64>>,
    /// `Some(Some(bytes))` sets a part-cache cap, `Some(None)` clears it, `None` leaves unchanged.
    pub cache_cap: Option<Option<u64>>,
    /// `Some(Some(headroom))` sets a headroom override, `Some(None)` restores default.
    pub headroom: Option<Option<DiskHeadroom>>,
    /// `Some(Some(bytes))` sets a per-disk dirty budget, `Some(None)` restores auto-division.
    pub dirty_budget: Option<Option<u64>>,
    /// `Some(placement)` changes placement mode (`ReadWrite`, `Drain`, `ReadOnly`).
    pub placement: Option<DiskPlacement>,
}

/// What a cell directory is, as far as is known without a read of its cell's head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyState {
    /// The cell; or, by its other files, what its making or its deletion left of it.
    Cell,
    /// Closed for a hand-over ([`cell_dir::OFFERED`]): the cell, for as long as its head names it.
    Offered,
    /// Brought, or being brought, by a hand-over ([`cell_dir::STAGED`]): the cell once its head
    /// names it.
    Staged,
    /// The cell no more, which it won't be again: kept for `DropCell`.
    Left,
}

/// What a [`CellReservation`] is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reserved {
    /// A call for a cell whose ID its caller named.
    Named,
    /// The making of a new cell whose ID nobody was told yet, or its clearing, having failed.
    Untold,
}

/// One directory of a cell's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CellCopy {
    pub path: PathBuf,
    pub state: CopyState,
}

/// Where a cell is, as far as is known without a read of its head.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Found {
    Cell(PathBuf),
    /// Its head says which of its directories it is, if any ([`crate::copies::settle`]).
    AskHead,
    Nowhere,
}

/// What left a directory that could not be removed then, which says how a sweep clears it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Leftover {
    /// A making that failed or was cut short: cleaned up if it is unmade still.
    Making,
    /// A removal that was cut short past its point of no return (`store.deleted`): finished here
    /// alone, as a deletion does its part in the bucket before its tombstone is there.
    Removal,
    /// A local-only copy removal already renamed out of the cell namespace (`.removing-<CELL>.<COPY>`):
    /// finished strictly locally without ever touching the bucket head (review #2118 #8482).
    LocalRemoval,
    /// A cell directory with neither a description nor a marker (`store`, `store.deleted`,
    /// `unmade`): what a removal's last steps or a making's first left, cleared after retiring any
    /// ephemeral head it may name.
    Empty,
}

/// What a disk's listing found in its tenants' directories.
#[derive(Default)]
struct Listed {
    copies: Vec<(CellId, CellCopy)>,
    /// Those a cell's making or removal left, among `copies` too, and those with nothing of a cell
    /// left in them, or not yet.
    leftovers: Vec<(CellId, PathBuf, Leftover)>,
    /// Names of a build before copies had theirs.
    unnamed: Vec<PathBuf>,
}

/// RAII guard reserving a caller-named [`CellId`] across concurrent `CreateCell(cell != 0)` or
/// handover calls so retries receive `EBUSY` instead of racing on the lookup,
/// `removed_if_unmade_marked_on`, or `pick_disk` (or falsely reporting `EEXIST` for a cell not yet
/// published on disk where `DropCell` returns `ENOENT`).
pub(crate) struct CellReservation {
    pool: Arc<DiskPool>,
    cell: CellId,
}

impl Drop for CellReservation {
    fn drop(&mut self) {
        self.pool
            .inflight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.cell);
    }
}

/// cladefs: the disk at `root` owned by this daemon: its root locked, exclusively, as long as the
/// daemon runs; refused while another process owns it, another extent daemon, which a host has
/// one of (board 14305).
async fn own(root: &std::path::Path) -> Result<host_fs::aio::Flock, String> {
    let dir = host_fs::aio::File::open(root).await.map_err(|err| format!("opening it: {err}"))?;
    host_fs::aio::Flock::try_lock(dir).await.map_err(|err| match err.kind() {
        std::io::ErrorKind::WouldBlock => {
            "another extent daemon owns it: a host has one, which its cells are opened through"
                .to_owned()
        }
        _ => format!("locking it: {err}"),
    })
}

/// Makes a directory on the disk at `root`, locked, and removes it: one that takes no writes, a file
/// system its kernel made read-only, fails that, whatever its mount's options say, where making the
/// directories it has already doesn't. A full one takes writes, once it has room.
///
/// A directory, as neither making nor removing one touches what else has that name: a crash may have
/// left this one, and anything else there is refused.
async fn takes_writes(root: &Path) -> std::io::Result<()> {
    let probe = root.join(PROBE);
    match host_fs::aio::create_dir(&probe).await {
        Ok(()) => {}
        // A full disk isn't a read-only one.
        Err(err) if matches!(err.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT)) => {
            return Ok(());
        }
        // Left by a boot cut short: removing it is a write too.
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    host_fs::aio::remove_dir(&probe).await?;
    // For good: one that a loss of power brings back is there until the next boot.
    host_fs::aio::sync_dir(root).await
}

/// Whether more than one of `copies`, a cell's directories, may be the cell, so that only its head
/// says which is: a disk that was offline while the cell left this host and came back to another
/// disk has one that nothing marks, whatever a hand-over marked the other.
fn contended(copies: &[CellCopy]) -> bool {
    copies.iter().filter(|copy| copy.state != CopyState::Left).count() > 1
}

/// A configured multi-disk JBOD entry that failed at boot with `EIO`, or takes no writes (`EROFS`,
/// as ext4 leaves a disk whose journal it aborted), retained offline for the lifetime of this daemon
/// process, the others serving (board 15027, review 424 #2633, review 427 #2663-#2666):
/// - [`DiskPool::find`] returns `EIO` on any miss across healthy disks so a cell living on the offline
///   disk is never mistaken for absent (`ENOENT`) and no duplicate cell ID can be created.
/// - `ListDisks` reports it as `DiskHealthOffline`, and `cladefsd_disks_offline_at_boot` counts it,
///   so operators see the degraded disk.
/// - Nothing is placed on it, a new cell or a backup of another host's: it is none of
///   [`DiskPool::disks`]. A drain counts it among the disks that may have commits it can't vouch for.
/// - We intentionally never attempt lazy in-place recovery via `create_dir_all` on an unmounted
///   mountpoint; bringing a failed cell disk back online requires repairing/remounting the disk
///   and restarting the daemon.
pub(crate) struct DegradedDisk {
    pub id: String,
    pub policy: DiskPolicy,
}

/// The daemon's managed pool of local disks, and the cells' directories on them.
pub(crate) struct DiskPool {
    /// What counts the cells whose commits the bucket may lack: a directory found on a disk, or
    /// brought by a hand-over, among them from when it is the cell ([`DiskPool::set`]).
    host: Arc<local_cell::Host>,
    disks: Vec<Arc<ManagedDisk>>,
    /// Configured disks that failed to open at boot and remain offline for this run.
    degraded: Vec<DegradedDisk>,
    /// Ordered `<disk>/part-cache` directories for every configured disk, including disks that
    /// failed to open with `EIO` during degraded multi-disk boot so the part cache keeps their
    /// shard slot and probes them back online when the disk returns (board 15027).
    part_cache_dirs: Vec<PathBuf>,
    /// Every directory of every cell on the listed disks.
    copies: Mutex<BTreeMap<CellId, Vec<CellCopy>>>,
    /// The directories that makings left, and could not remove yet: a sweep's to clean up
    /// ([`crate::copies::sweep_all`]).
    leftovers: Mutex<BTreeMap<PathBuf, (CellId, Leftover)>>,
    /// The disks whose cells a fault kept from being listed, by their place in `disks`: a cell not
    /// found may be there. A lookup that misses lists them again.
    unlisted: Mutex<BTreeSet<usize>>,
    /// Caller-named cells currently being created/taken across the pool.
    inflight: Mutex<HashMap<CellId, Reserved>>,
}

impl DiskPool {
    /// Opens and validates all configured `[[disks]]`, creating `cells/` and (when requested)
    /// `part-cache/` inside each root and applying each disk's [`DiskPolicy`].
    pub(crate) async fn open(
        host: &Arc<local_cell::Host>,
        entries: &[DiskEntryConfig],
        defaults: &DiskDefaultsConfig,
        enable_part_cache: bool,
    ) -> Result<Self, String> {
        if entries.is_empty() {
            return Err("DiskPool requires at least one configured disk".to_owned());
        }
        let multi = entries.len() > 1;
        let is_eio = |err: &std::io::Error| err.raw_os_error() == Some(libc::EIO);
        // Of what is written below an entry's directory, which is there: one that isn't, on a
        // read-only file system, is a path configured wrong.
        let is_disks =
            |err: &std::io::Error| is_eio(err) || err.raw_os_error() == Some(libc::EROFS);
        let mut dev_counts: HashMap<u64, usize> = HashMap::new();
        let mut roots: HashMap<PathBuf, String> = HashMap::new();
        let mut raw_disks = Vec::with_capacity(entries.len());
        let mut degraded = Vec::new();
        let mut part_cache_dirs = Vec::with_capacity(entries.len());
        let mut last_eio: Option<String> = None;
        for (i, entry) in entries.iter().enumerate() {
            let id = entry.effective_id(i);
            let policy = entry.to_policy(i, defaults);
            let opened: Result<
                (String, PathBuf, PathBuf, Arc<HostDisk>, DiskPolicy, host_fs::aio::Flock, PathBuf),
                (bool, String),
            > = async {
                host_fs::aio::create_dir_all(&entry.path).await.map_err(|err| {
                    (is_eio(&err), format!("disk {id} ({}): {err}", entry.path.display()))
                })?;
                let root = host_fs::aio::canonicalize(&entry.path).await.map_err(|err| {
                    (is_eio(&err), format!("disk {id} ({}): {err}", entry.path.display()))
                })?;
                // cladefs: one directory named twice, as by a symlink, is refused as such, not
                // taken for another daemon's, its first entry's lock refusing its second
                // (review 170).
                if let Some(other) = roots.get(&root) {
                    return Err((
                        false,
                        format!("disk {id} ({}): the directory of disk {other}", root.display()),
                    ));
                }
                // Whatever becomes of it from here on, offline too.
                roots.insert(root.clone(), id.clone());
                let owned = own(&root).await.map_err(|err| {
                    let eio = err.contains("Input/output error") || err.contains("os error 5");
                    (eio, format!("disk {id} ({}): {err}", root.display()))
                })?;
                let cells_dir = root.join(CELLS_SUBDIR);
                let part_cache_dir = root.join(PART_CACHE_SUBDIR);
                match host_fs::aio::symlink_metadata(&cells_dir).await {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err((
                            false,
                            format!(
                                "disk {id} ({}): cells directory cannot be a symlink",
                                cells_dir.display()
                            ),
                        ));
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => {
                        return Err((
                            is_eio(&err),
                            format!("disk {id} ({}): {err}", cells_dir.display()),
                        ));
                    }
                }
                host_fs::aio::create_dir_all(&cells_dir).await.map_err(|err| {
                    (is_disks(&err), format!("disk {id} ({}): {err}", cells_dir.display()))
                })?;
                takes_writes(&root).await.map_err(|err| {
                    (
                        is_disks(&err),
                        format!("disk {id} ({}): writing to it: {err}", root.display()),
                    )
                })?;
                if enable_part_cache {
                    host_fs::aio::create_dir_all(&part_cache_dir).await.map_err(|err| {
                        (is_disks(&err), format!("disk {id} ({}): {err}", part_cache_dir.display()))
                    })?;
                }
                let host_disk =
                    HostDisk::of_on_async(host.bucket(), &cells_dir).await.map_err(|err| {
                        (is_eio(&err), format!("disk {id} ({}): {err}", cells_dir.display()))
                    })?;
                Ok((id.clone(), cells_dir, part_cache_dir, host_disk, policy.clone(), owned, root))
            }
            .await;
            match opened {
                Ok((id, cells_dir, part_cache_dir, host_disk, policy, owned, root)) => {
                    if let Some(dev) = host_disk.dev() {
                        let count = dev_counts.entry(dev).or_insert(0);
                        *count += 1;
                        if *count > 1 {
                            log::warn!(
                                "cladefsd: disk {id} ({}) shares filesystem dev {dev:#x} with another disk",
                                root.display()
                            );
                        }
                    }
                    part_cache_dirs.push(part_cache_dir);
                    raw_disks.push((id, cells_dir, host_disk, policy, owned));
                }
                Err((true, msg)) if multi => {
                    log::error!(
                        "cladefsd: {msg}: serving without this disk, offline until it is repaired \
                         and the daemon restarted"
                    );
                    part_cache_dirs.push(entry.path.join(PART_CACHE_SUBDIR));
                    // Its part cache's shard is used again once it is back, as it was configured.
                    let shard = entry.path.join(PART_CACHE_SUBDIR);
                    HostDisk::expect_on(host.bucket(), &shard, policy.clone());
                    degraded.push(DegradedDisk { id, policy });
                    last_eio = Some(msg);
                }
                Err((_, msg)) => return Err(msg),
            }
        }
        if raw_disks.is_empty() {
            return Err(last_eio.unwrap_or_else(|| "no healthy managed disks available".to_owned()));
        }
        let mut disks = Vec::with_capacity(raw_disks.len());
        let mut shared_devs: HashSet<u64> = HashSet::new();
        for (id, cells_dir, host_disk, policy, owned) in raw_disks {
            let shared_fs =
                host_disk.dev().is_some_and(|dev| dev_counts.get(&dev).copied().unwrap_or(0) > 1);
            if !shared_fs {
                host_disk.set_policy(policy.clone());
            } else if let Some(dev) = host_disk.dev() {
                shared_devs.insert(dev);
            }
            disks.push(Arc::new(ManagedDisk {
                id,
                cells_dir,
                host_disk,
                policy: Mutex::new(policy),
                shared_fs,
                owned,
            }));
        }
        let pool = Self {
            host: Arc::clone(host),
            disks,
            degraded,
            part_cache_dirs,
            copies: Mutex::default(),
            leftovers: Mutex::default(),
            unlisted: Mutex::default(),
            inflight: Mutex::new(HashMap::new()),
        };
        for dev in shared_devs {
            pool.sync_shared_host_disk(dev);
        }
        pool.list_all().await?;
        Ok(pool)
    }

    /// Creates a [`DiskPool`] from root directories (for tests).
    #[cfg(any(test, not(madsim)))]
    pub(crate) async fn from_roots(
        host: &Arc<local_cell::Host>,
        roots: &[PathBuf],
    ) -> Result<Self, String> {
        let entries: Vec<DiskEntryConfig> = roots
            .iter()
            .enumerate()
            .map(|(i, path)| DiskEntryConfig {
                id: Some(format!("disk-{i}")),
                path: path.clone(),
                cap: None,
                headroom: None,
                cache_cap: None,
                dirty_budget: None,
                placement: cladefs_core::config::PlacementSpec::ReadWrite,
            })
            .collect();
        Self::open(host, &entries, &DiskDefaultsConfig::default(), false).await
    }

    /// Lists every disk's cells, at boot: refused if a disk has directories of a build before copies
    /// had their names, which no lookup would find.
    async fn list_all(&self) -> Result<(), String> {
        for (at, disk) in self.disks.iter().enumerate() {
            match list(&disk.cells_dir).await {
                Ok(listed) if !listed.unnamed.is_empty() => {
                    let names: Vec<_> =
                        listed.unnamed.iter().take(8).map(|p| p.display().to_string()).collect();
                    return Err(format!(
                        "disk {} has {} cell directories of a build before storage 14, which this \
                         one doesn't open: {}{}. Drain the host with the build that made them, or \
                         remove them if their cells are elsewhere",
                        disk.id,
                        listed.unnamed.len(),
                        names.join(", "),
                        if listed.unnamed.len() > names.len() { ", ..." } else { "" },
                    ));
                }
                Ok(listed) => self.add_listed(listed).await,
                Err(err) => {
                    log::warn!("cladefsd: listing the cells of disk {}: {err}", disk.id);
                    self.unlisted.lock().unwrap().insert(at);
                }
            }
        }
        Ok(())
    }

    /// Lists again the disks a fault kept from being listed, if any: before what a cell's
    /// directories here are decides anything.
    pub(crate) async fn list_rest(&self) {
        let unlisted: Vec<usize> = self.unlisted.lock().unwrap().iter().copied().collect();
        for at in unlisted {
            let Some(disk) = self.disks.get(at) else { continue };
            match list(&disk.cells_dir).await {
                Ok(listed) if listed.unnamed.is_empty() => {
                    self.add_listed(listed).await;
                    self.unlisted.lock().unwrap().remove(&at);
                }
                Ok(listed) => log::error!(
                    "cladefsd: disk {} has cell directories of a build before storage 14: {:?}",
                    disk.id,
                    listed.unnamed
                ),
                Err(err) => log::warn!("cladefsd: listing the cells of disk {}: {err}", disk.id),
            }
        }
    }

    /// Adds what a listing found, but for what is known already, by who made it since. What a cell
    /// has here may be all there is of its last commits, until a look at its bucket says otherwise.
    async fn add_listed(&self, listed: Listed) {
        for (cell, path, left) in listed.leftovers {
            // One known is being made.
            if self.state(cell, &path).is_none() {
                self.leave(cell, &path, left);
            }
        }
        for (cell, copy) in listed.copies {
            if self.state(cell, &copy.path).is_some() {
                continue;
            }
            // Counted if its description can't be read: what looks at it then finds out.
            let uploads = !crate::cells::never_uploads(&copy.path).await.unwrap_or(false);
            // Known and counted at once: whoever lists the disk beside this one takes what is known
            // for counted, and the disk for listed.
            let mut copies = self.copies.lock().unwrap();
            let of = copies.entry(cell).or_default();
            if of.iter().any(|known| known.path == copy.path) {
                continue;
            }
            of.push(copy.clone());
            if !uploads {
                continue;
            }
            match copy.state {
                CopyState::Cell => self.host.count_unattended(&copy.path, cell),
                // The head says whose it is. A move here may have landed that this host heard
                // nothing of, a crash or its bucket's trouble taking the answer.
                CopyState::Offered | CopyState::Staged => {
                    self.host.count_handing_over(&copy.path, cell);
                }
                CopyState::Left => {}
            }
        }
    }

    /// The directory at `path`, of `cell`, is one that `left` left, and could not remove yet.
    pub(crate) fn leave(&self, cell: CellId, path: &Path, left: Leftover) {
        self.leftovers.lock().unwrap().insert(path.to_owned(), (cell, left));
    }

    /// Every directory that a making left ([`Self::leave`]) and nobody cleaned up since.
    pub(crate) fn leftovers(&self) -> Vec<(CellId, PathBuf, Leftover)> {
        let leftovers = self.leftovers.lock().unwrap();
        leftovers.iter().map(|(path, &(cell, left))| (cell, path.clone(), left)).collect()
    }

    /// Nothing that a making left is at `path` any more.
    pub(crate) fn cleaned(&self, path: &Path) {
        self.leftovers.lock().unwrap().remove(path);
    }

    /// All healthy managed disks in configuration order.
    pub(crate) fn disks(&self) -> &[Arc<ManagedDisk>] {
        &self.disks
    }

    /// Configured disks that booted offline (reported by `ListDisks` as `DiskHealthOffline`; review
    /// 427 #2664).
    pub(crate) fn degraded(&self) -> &[DegradedDisk] {
        &self.degraded
    }

    /// All `<disk>/cells` root directories.
    pub(crate) fn cell_roots(&self) -> Vec<PathBuf> {
        self.disks.iter().map(|d| d.cells_dir.clone()).collect()
    }

    /// All `<disk>/part-cache` directories (including offline disks during degraded boot).
    pub(crate) fn part_cache_dirs(&self) -> Vec<PathBuf> {
        self.part_cache_dirs.clone()
    }

    /// Picks the best managed disk for placing a new cell:
    /// 1. Only disks that are `Online` and `ReadWrite` (`accepts_new_cells()`).
    /// 2. Strongly prefers disks not under pressure.
    /// 3. Among candidates, picks the disk with the most `spare` bytes (ties broken by config order).
    /// Returns `ENOSPC` if no disk is eligible or every eligible disk has zero spare space.
    pub(crate) fn pick_disk(&self) -> Result<Arc<ManagedDisk>, Errno> {
        self.pick_matching(|_| true)
    }

    pub(crate) fn pick_matching(
        &self,
        eligible: impl Fn(&ManagedDisk) -> bool,
    ) -> Result<Arc<ManagedDisk>, Errno> {
        if bucket_cell::buggify_fault!("disks::pick_disk_enospc", 0.05) {
            return Err(Errno::ENOSPC);
        }
        let mut best_healthy: Option<(u64, &Arc<ManagedDisk>)> = None;
        let mut best_pressured: Option<(u64, &Arc<ManagedDisk>)> = None;
        for disk in &self.disks {
            if !disk.accepts_new_cells() || !eligible(disk) {
                continue;
            }
            let spare = disk.spare();
            if spare == 0 {
                continue;
            }
            if !disk.host_disk.under_pressure() {
                if best_healthy.is_none_or(|(best_spare, _)| spare > best_spare) {
                    best_healthy = Some((spare, disk));
                }
            } else if best_pressured.is_none_or(|(best_spare, _)| spare > best_spare) {
                best_pressured = Some((spare, disk));
            }
        }
        best_healthy.or(best_pressured).map(|(_, d)| Arc::clone(d)).ok_or(Errno::ENOSPC)
    }

    /// Ensures `<disk.cells_dir>/<TENANT_PADDED>` exists durably on `disk` and returns it.
    pub(crate) async fn ensure_tenant_dir(
        disk: &ManagedDisk,
        tenant: u64,
    ) -> Result<PathBuf, Errno> {
        let dir = disk.cells_dir.join(base32_id::Padded(tenant).to_string());
        host_fs::aio::create_dir_all_durably(&dir).await.map_err(|err| {
            log::warn!("cladefsd: creating tenant dir {}: {err}", dir.display());
            io_errno(&err)
        })?;
        Ok(dir)
    }

    /// Ensures `<disk.cells_dir>/<TENANT_PADDED>` exists on every managed disk and returns them all
    /// (for `Grant` per-disk allotments). Stable across `Drain`/`ReadOnly` placement changes so
    /// re-granting remains idempotent.
    pub(crate) async fn ensure_tenant_dirs(&self, tenant: u64) -> Result<Vec<PathBuf>, Errno> {
        let mut dirs = Vec::with_capacity(self.disks.len());
        let mut first_err: Option<Errno> = None;
        for disk in &self.disks {
            let dir = disk.cells_dir.join(base32_id::Padded(tenant).to_string());
            match host_fs::aio::is_dir(&dir).await {
                Ok(true) => dirs.push(dir),
                Ok(false) => match Self::ensure_tenant_dir(disk, tenant).await {
                    Ok(created) => dirs.push(created),
                    Err(errno) => {
                        first_err.get_or_insert(errno);
                    }
                },
                Err(err) => {
                    let errno = io_errno(&err);
                    log::warn!("cladefsd: checking tenant dir {}: {err}", dir.display());
                    first_err.get_or_insert(errno);
                }
            }
        }
        if dirs.is_empty() {
            return Err(first_err.unwrap_or(Errno::ENOSPC));
        }
        Ok(dirs)
    }

    /// The cell that the directory at `path` is one of, by its name and its parent's: none if they
    /// are none of [`Self::new_dir`]'s.
    pub(crate) fn cell_at(path: &Path) -> Option<CellId> {
        let name = |path: &Path| path.file_name()?.to_str().map(str::to_owned);
        let tenant = base32_id::parse_padded(&name(path.parent()?)?)?;
        let (id, _) = copies::parse(&name(path)?)?;
        Some(CellId { tenant, id })
    }

    /// The path of a new directory for `cell` on `disk`, `<TENANT>/<CELL>.<COPY>` of a copy drawn
    /// at random, not made yet: its tenant's directory is, durably. Known as `state` from here on,
    /// so that whatever its maker leaves of it if it fails is found; its maker takes it out
    /// ([`Self::forget`]) if it removes it.
    pub(crate) async fn new_dir(
        &self,
        disk: &ManagedDisk,
        cell: CellId,
        state: CopyState,
    ) -> Result<PathBuf, Errno> {
        let path = Self::dir_of(disk, cell, copies::draw()).await?;
        self.set(cell, &path, state);
        Ok(path)
    }

    /// Where the directory of `copy`, a new one, goes on `disk`: known to no one but its caller yet,
    /// which says what it is ([`Self::set`]) once it holds it.
    pub(crate) async fn dir_of(
        disk: &ManagedDisk,
        cell: CellId,
        copy: u64,
    ) -> Result<PathBuf, Errno> {
        let tenant_dir = Self::ensure_tenant_dir(disk, cell.tenant).await?;
        Ok(copies::path(&tenant_dir, cell, copy))
    }

    /// Reserves a caller-named `cell` against concurrent `CreateCell(cell != 0)` or handover calls
    /// so retries receive `EBUSY` instead of racing on the lookup, `removed_if_unmade_marked_on`,
    /// or `pick_disk`. Returns `EBUSY` (not `EEXIST`) so `EEXIST` / `AlreadyExists` strictly means
    /// an on-disk cell directory exists in `DiskPool` — matching `DropCell` (`find_managed_cell`)
    /// rather than answering `AlreadyExists` while `DropCell` answers `ENOENT`.
    pub(crate) fn reserve_cell(self: &Arc<Self>, cell: CellId) -> Result<CellReservation, Errno> {
        self.reserve(cell, Reserved::Named)
    }

    /// Reserves `cell`, a new one whose ID nobody was told, as [`Self::reserve_cell`] does, and
    /// hides it: whoever found the ID in the bucket finds no cell of it here ([`Self::find`]),
    /// whose commits its clearing, should its making fail, would lose.
    pub(crate) fn reserve_untold(self: &Arc<Self>, cell: CellId) -> Result<CellReservation, Errno> {
        self.reserve(cell, Reserved::Untold)
    }

    fn reserve(self: &Arc<Self>, cell: CellId, by: Reserved) -> Result<CellReservation, Errno> {
        use std::collections::hash_map::Entry;
        let mut inflight = self.inflight.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Entry::Vacant(free) = inflight.entry(cell) else { return Err(Errno::EBUSY) };
        free.insert(by);
        Ok(CellReservation { pool: Arc::clone(self), cell })
    }

    /// Whether `cell` currently holds an active in-flight reservation in this pool.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn is_cell_reserved(&self, cell: CellId) -> bool {
        self.inflight.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains_key(&cell)
    }

    /// Finds `cell` on the pool's disks. A `stat` that fails is `EIO`, never taken for no cell
    /// there: a cell taken for absent would be made anew on another disk (board 14795). One nobody
    /// was told of yet is `EBUSY` ([`Self::reserve_untold`]). Nor is a cell not found, if a disk
    /// booted degraded (offline), or could not be listed: that is `EIO` too (review 424 #2633,
    /// review 427 #2663).
    pub(crate) async fn find(&self, cell: CellId) -> Result<Found, Errno> {
        let found = self.find_stated(cell).await;
        if matches!(found, Ok(Found::Cell(_))) || self.unlisted.lock().unwrap().is_empty() {
            return found;
        }
        self.list_rest().await;
        self.find_stated(cell).await
    }

    async fn find_stated(&self, cell: CellId) -> Result<Found, Errno> {
        let there = async |path: &Path| exists(path, host_fs::aio::symlink_metadata(path).await);
        self.find_with(cell, there).await
    }

    /// [`Self::find`] for synchronous FUSE handlers and white-box tests (`Daemon::cell_path`): the
    /// directory of `cell`, one offered to another host too, as only the head tells otherwise.
    pub(crate) fn find_sync(&self, cell: CellId) -> Result<Option<PathBuf>, Errno> {
        // sync host_fs: synchronous lookup for the FUSE kernel thread and white-box test
        // helper `Daemon::cell_path`.
        let there = async |path: &Path| exists(path, host_fs::symlink_metadata(path));
        let mut found = std::pin::pin!(self.find_with(cell, there));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let found = match std::future::Future::poll(found.as_mut(), &mut cx) {
            std::task::Poll::Ready(found) => found?,
            std::task::Poll::Pending => unreachable!("find_with only awaits ready futures"),
        };
        Ok(match found {
            Found::Cell(path) => Some(path),
            Found::AskHead => {
                let copies = self.copies(cell);
                let of = |state| copies.iter().find(|copy| copy.state == state);
                of(CopyState::Offered).or(of(CopyState::Cell)).map(|copy| copy.path.clone())
            }
            Found::Nowhere => None,
        })
    }

    async fn find_with<F>(&self, cell: CellId, mut there: F) -> Result<Found, Errno>
    where
        F: AsyncFnMut(&Path) -> Result<bool, Errno>,
    {
        self.told(cell)?;
        let mut ask = false;
        let (copies, whole) = self.look(cell);
        let contended = contended(&copies);
        for CellCopy { path, state } in copies {
            if state == CopyState::Left || !there(&path).await? {
                continue;
            }
            // Its making may have begun since: it is reserved from before it has a directory.
            self.told(cell)?;
            match state {
                CopyState::Cell if !contended => return Ok(Found::Cell(path)),
                _ => ask = true,
            }
        }
        self.told(cell)?;
        match ask {
            true => Ok(Found::AskHead),
            false if whole => Ok(Found::Nowhere),
            false => Err(Errno::EIO),
        }
    }

    /// Whether a cell not among those known may be on a disk of the pool's all the same: one that
    /// booted offline, or that a fault kept from being listed.
    fn partial(&self) -> bool {
        self.unknown() > 0
    }

    /// Whether a disk of the pool's is not listed that may be yet ([`Self::list_rest`]).
    pub(crate) fn unlisted(&self) -> bool {
        !self.unlisted.lock().unwrap().is_empty()
    }

    /// How many disks of the pool's may have cells not among those known ([`Self::partial`]).
    pub(crate) fn unknown(&self) -> usize {
        self.degraded.len() + self.unlisted.lock().unwrap().len()
    }

    /// Every directory of `cell`'s that is known, and whether there can be no other: for whoever
    /// takes one that isn't there for gone.
    pub(crate) fn look(&self, cell: CellId) -> (Vec<CellCopy>, bool) {
        // In this order: what a disk has is known before the disk counts as listed, as another
        // task may list it meanwhile ([`Self::list_rest`]).
        let whole = !self.partial();
        (self.copies(cell), whole)
    }

    /// Whether only its head says which of `cell`'s directories is the cell ([`contended`]).
    #[cfg(not(madsim))]
    pub(crate) fn is_contended(&self, cell: CellId) -> bool {
        contended(&self.copies(cell))
    }

    /// Every directory of `cell`'s that is known.
    pub(crate) fn copies(&self, cell: CellId) -> Vec<CellCopy> {
        self.copies.lock().unwrap().get(&cell).cloned().unwrap_or_default()
    }

    /// Makes what was removed of `cell`'s directories gone for good, on every disk: a removal whose
    /// sync failed leaves nothing else to say so once its daemon restarts.
    pub(crate) async fn sync_tenant(&self, cell: CellId) -> Result<(), Errno> {
        for disk in &self.disks {
            let tenant = disk.cells_dir.join(base32_id::Padded(cell.tenant).to_string());
            let synced = async {
                match host_fs::aio::exists(&tenant).await? {
                    true => host_fs::aio::sync_dir(&tenant).await,
                    false => Ok(()),
                }
            };
            synced.await.map_err(|err| {
                log::warn!("cladefsd: syncing {}: {err}", tenant.display());
                Errno::EIO
            })?;
        }
        Ok(())
    }

    /// Fails (`EBUSY`) if `cell` is a new one whose ID nobody was told yet ([`Self::reserve_untold`]).
    fn told(&self, cell: CellId) -> Result<(), Errno> {
        let held = self.inflight.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        match held.get(&cell) {
            Some(Reserved::Untold) => Err(Errno::EBUSY),
            Some(Reserved::Named) | None => Ok(()),
        }
    }

    /// The cells with a directory that a hand-over closed or brought, which a sweep looks at
    /// ([`crate::copies::sweep`]).
    pub(crate) fn unsettled(&self) -> Vec<CellId> {
        let unsettled =
            |copy: &CellCopy| matches!(copy.state, CopyState::Offered | CopyState::Staged);
        let copies = self.copies.lock().unwrap();
        copies.iter().filter(|(_, of)| of.iter().any(unsettled)).map(|(&cell, _)| cell).collect()
    }

    /// The directory at `path` is `cell`'s, and `state`. One that is the cell from now on, as a
    /// hand-over brought it, or left it here, holds commits that nobody uploads
    /// ([`local_cell::Host::unattended`]): said here, where it becomes so, whoever has it do so.
    /// One whose offer ended is as it was before it was offered: closed for a hand-over.
    pub(crate) fn set(&self, cell: CellId, path: &Path, state: CopyState) {
        let before = {
            let mut copies = self.copies.lock().unwrap();
            let of = copies.entry(cell).or_default();
            match of.iter_mut().find(|copy| copy.path == path) {
                Some(copy) => Some(std::mem::replace(&mut copy.state, state)),
                None => {
                    of.push(CellCopy { path: path.to_owned(), state });
                    None
                }
            }
        };
        match (before, state) {
            (Some(CopyState::Staged), CopyState::Cell) => self.host.count_unattended(path, cell),
            (Some(CopyState::Offered), CopyState::Cell) => {
                self.host.count_handing_over(path, cell);
            }
            (_, CopyState::Left) => self.host.strike_closed(path),
            _ => {}
        }
    }

    /// What the directory at `path`, of `cell`'s, is: none if it is not known.
    pub(crate) fn state(&self, cell: CellId, path: &Path) -> Option<CopyState> {
        let copies = self.copies.lock().unwrap();
        copies.get(&cell)?.iter().find(|copy| copy.path == path).map(|copy| copy.state)
    }

    /// The directory at `path`, of `cell`'s, is gone.
    pub(crate) fn forget(&self, cell: CellId, path: &Path) {
        let mut copies = self.copies.lock().unwrap();
        if let Some(of) = copies.get_mut(&cell) {
            of.retain(|copy| copy.path != path);
            if of.is_empty() {
                copies.remove(&cell);
            }
        }
    }

    /// Returns the managed disk ID whose `cells_dir` contains `path`, if any.
    pub(crate) fn disk_id_for_path(&self, path: &Path) -> Option<String> {
        self.disk_of(path).map(|disk| disk.id.clone())
    }

    /// The managed disk whose cells the directory at `path` is among, if any.
    pub(crate) fn disk_of(&self, path: &Path) -> Option<Arc<ManagedDisk>> {
        self.disks.iter().find(|d| path.starts_with(&d.cells_dir)).map(Arc::clone)
    }

    /// Looks up a managed disk by its configured ID.
    pub(crate) fn by_id(&self, id: &str) -> Option<Arc<ManagedDisk>> {
        self.disks.iter().find(|d| d.id == id).map(Arc::clone)
    }

    /// Applies a live runtime governance update to the disk identified by `disk_id`.
    pub(crate) fn update_governance(
        &self,
        disk_id: &str,
        update: GovernanceUpdate,
    ) -> Result<(), Errno> {
        let disk = self.by_id(disk_id).ok_or(Errno::ENOENT)?;
        bucket_cell::buggify::probe("disk_pool_governance_update");
        if let Some(Some(0)) = update.cap {
            return Err(Errno::EINVAL);
        }
        if let Some(Some(0)) = update.cache_cap {
            return Err(Errno::EINVAL);
        }
        if let Some(Some(DiskHeadroom::Percent(p))) = update.headroom
            && p >= 100
        {
            return Err(Errno::EINVAL);
        }
        if let Some(Some(0)) = update.dirty_budget {
            return Err(Errno::EINVAL);
        }
        {
            let mut policy = disk.policy.lock().unwrap();
            if let Some(cap) = update.cap {
                policy.cap = cap;
            }
            if let Some(cache_cap) = update.cache_cap {
                policy.cache_cap = cache_cap;
            }
            if let Some(headroom) = update.headroom {
                policy.headroom = headroom;
            }
            if let Some(dirty_budget) = update.dirty_budget {
                policy.dirty_budget = dirty_budget;
            }
            if let Some(placement) = update.placement {
                policy.placement = placement;
            }
        }
        if !disk.shared_fs {
            if let Some(cap) = update.cap {
                disk.host_disk.set_cap(cap);
            }
            if let Some(cache_cap) = update.cache_cap {
                disk.host_disk.set_cache_cap(cache_cap);
            }
            if let Some(headroom) = update.headroom {
                disk.host_disk.set_policy_headroom(headroom);
            }
            if let Some(dirty_budget) = update.dirty_budget {
                disk.host_disk.set_dirty_budget(dirty_budget);
            }
            if let Some(placement) = update.placement {
                disk.host_disk.set_placement(placement);
            }
        } else if let Some(dev) = disk.host_disk.dev() {
            self.sync_shared_host_disk(dev);
        }
        Ok(())
    }

    /// Recomputes and applies an order-independent aggregate [`DiskPolicy`] on the shared
    /// [`HostDisk`] backing all [`ManagedDisk`] entries on filesystem `dev`:
    /// - `cap`, `cache_cap`, `dirty_budget`: strictest (minimum) configured limit across siblings so
    ///   an uncapped sibling never silently disables another sibling's cap.
    /// - `headroom`: strictest (largest resolved bytes) headroom override across siblings.
    /// - `placement`: `ReadOnly` iff all siblings are `ReadOnly`, else `Drain` iff all are
    ///   `Drain`/`ReadOnly`, else `ReadWrite`.
    fn sync_shared_host_disk(&self, dev: u64) {
        let siblings: Vec<&Arc<ManagedDisk>> =
            self.disks.iter().filter(|d| d.host_disk.dev() == Some(dev)).collect();
        let Some(first) = siblings.first() else { return };
        // Sample disk size once to compare mixed Bytes/Percent headroom overrides consistently;
        // falls back to 0 when statvfs is unavailable.
        let disk_size = first.host_disk.sample().map(|s| s.size).unwrap_or(0);
        let mut cap: Option<u64> = None;
        let mut cache_cap: Option<u64> = None;
        let mut dirty_budget: Option<u64> = None;
        let mut headroom: Option<DiskHeadroom> = None;
        let mut all_ro = true;
        let mut all_no_new = true;
        for d in &siblings {
            let p = d.policy.lock().unwrap();
            if let Some(c) = p.cap {
                cap = Some(cap.map_or(c, |cur| cur.min(c)));
            }
            if let Some(c) = p.cache_cap {
                cache_cap = Some(cache_cap.map_or(c, |cur| cur.min(c)));
            }
            if let Some(b) = p.dirty_budget {
                dirty_budget = Some(dirty_budget.map_or(b, |cur| cur.min(b)));
            }
            if let Some(h) = p.headroom {
                headroom = Some(match headroom {
                    None => h,
                    Some(cur)
                        if DiskHeadroom::resolve(disk_size, Some(h))
                            > DiskHeadroom::resolve(disk_size, Some(cur)) =>
                    {
                        h
                    }
                    Some(cur) => cur,
                });
            }
            if p.placement != DiskPlacement::ReadOnly {
                all_ro = false;
            }
            if p.placement == DiskPlacement::ReadWrite {
                all_no_new = false;
            }
        }
        let placement = if all_ro {
            DiskPlacement::ReadOnly
        } else if all_no_new {
            DiskPlacement::Drain
        } else {
            DiskPlacement::ReadWrite
        };
        let mut merged = DiskPolicy::default();
        merged.cap = cap;
        merged.cache_cap = cache_cap;
        merged.dirty_budget = dirty_budget;
        merged.headroom = headroom;
        merged.placement = placement;
        first.host_disk.set_policy(merged);
    }
}

/// Whether something is at `path`, by its `stat`: `EIO` if that failed.
fn exists(path: &Path, stat: std::io::Result<host_fs::Metadata>) -> Result<bool, Errno> {
    match stat {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(crate::cells::stat_failed(path, err)),
    }
}

/// Whether the disk at `root`, which may not be open, has cells, or can't be told to have none.
pub(crate) async fn may_have_cells(root: &Path) -> bool {
    match list(&root.join(CELLS_SUBDIR)).await {
        Ok(listed) => !listed.copies.is_empty() || !listed.unnamed.is_empty(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => {
            log::warn!("cladefsd: listing the cells of the disk at {}: {err}", root.display());
            true
        }
    }
}

/// Lists the cell directories in `cells_dir`, a disk's: all of them, or its error.
async fn list(cells_dir: &Path) -> std::io::Result<Listed> {
    let mut listed = Listed::default();
    let mut tenants = host_fs::aio::read_dir(cells_dir).await?;
    while let Some(tenant_entry) = tenants.next_entry().await? {
        let name = tenant_entry.file_name();
        let Some(tenant) = name.to_str().and_then(base32_id::parse_padded) else { continue };
        let tenant_dir = tenant_entry.path();
        if !host_fs::aio::is_dir(&tenant_dir).await? {
            continue;
        }
        let mut entries = host_fs::aio::read_dir(&tenant_dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let (name, path) = (entry.file_name(), entry.path());
            let Some(name) = name.to_str() else { continue };
            if let Some(rest) = name.strip_prefix(crate::copies::REMOVING_PREFIX)
                && let Some((id, _)) = copies::parse(rest)
            {
                if host_fs::aio::is_dir(&path).await? {
                    listed.leftovers.push((CellId { tenant, id }, path, Leftover::LocalRemoval));
                }
                continue;
            }
            let named = copies::parse(name);
            let unnamed = base32_id::parse_padded(name).is_some()
                || name.starts_with(".staging-")
                || name.starts_with(".handover-");
            if !(named.is_some() || unnamed) || !host_fs::aio::is_dir(&path).await? {
                continue;
            }
            let Some((id, _)) = named else {
                listed.unnamed.push(path);
                continue;
            };
            let cell = CellId { tenant, id };
            match kept_in(&path).await? {
                Some((state, left)) => {
                    if let Some(left) = left {
                        listed.leftovers.push((cell, path.clone(), left));
                    }
                    listed.copies.push((cell, CellCopy { path, state }));
                }
                None => listed.leftovers.push((cell, path, Leftover::Empty)),
            }
        }
    }
    Ok(listed)
}

/// What the cell directory at `path` is, by the names in it, and what left it if it is unmade or
/// being removed, for a sweep to clear: none if it has neither a cell's description nor what a
/// making or a deletion leaves. One that a hand-over was bringing was made elsewhere: it is the
/// sweep's.
async fn kept_in(path: &Path) -> std::io::Result<Option<(CopyState, Option<Leftover>)>> {
    let (mut described, mut deleting, mut unmade) = (false, false, false);
    let mut state = CopyState::Cell;
    let mut names = host_fs::aio::read_dir(path).await?;
    while let Some(entry) = names.next_entry().await? {
        match entry.file_name().to_str() {
            Some(local_cell::DESCRIPTION) => described = true,
            Some(local_cell::DELETED) => deleting = true,
            Some(local_cell::UNMADE) => unmade = true,
            // It was the cell before it was offered, whatever brought it here.
            Some(cell_dir::OFFERED) => state = CopyState::Offered,
            Some(cell_dir::STAGED) if state == CopyState::Cell => state = CopyState::Staged,
            _ => {}
        }
    }
    let left = if deleting {
        Some(Leftover::Removal)
    } else if unmade && state != CopyState::Staged {
        Some(Leftover::Making)
    } else {
        None
    };
    Ok((described || deleting || unmade).then_some((state, left)))
}

/// Maps a host filesystem `io::Error` to its Linux [`Errno`], preserving transient disk errors
/// instead of collapsing them into `EIO` or `ENOSPC` (board 19109).
fn io_errno(err: &std::io::Error) -> Errno {
    if let Some(raw) = err.raw_os_error() {
        return match raw {
            libc::ENOSPC | libc::EDQUOT => Errno::ENOSPC,
            libc::EROFS => Errno::EROFS,
            libc::EACCES => Errno::EACCES,
            libc::EPERM => Errno::EPERM,
            libc::EMFILE => Errno::EMFILE,
            libc::ENFILE => Errno::ENFILE,
            libc::ENOTDIR => Errno::ENOTDIR,
            libc::ENOENT => Errno::ENOENT,
            libc::EEXIST => Errno::EEXIST,
            libc::EINVAL => Errno::EINVAL,
            libc::EBUSY => Errno::EBUSY,
            libc::EIO => Errno::EIO,
            _ => Errno::EIO,
        };
    }
    match err.kind() {
        std::io::ErrorKind::PermissionDenied => Errno::EACCES,
        std::io::ErrorKind::ReadOnlyFilesystem => Errno::EROFS,
        std::io::ErrorKind::StorageFull => Errno::ENOSPC,
        std::io::ErrorKind::NotADirectory => Errno::ENOTDIR,
        std::io::ErrorKind::NotFound => Errno::ENOENT,
        std::io::ErrorKind::AlreadyExists => Errno::EEXIST,
        std::io::ErrorKind::InvalidInput => Errno::EINVAL,
        _ => Errno::EIO,
    }
}

#[cfg(all(test, not(madsim)))]
mod tests {
    use super::*;

    /// Board 19989: a lookup that began before the cell's making did, and finds the directory that
    /// made meanwhile, doesn't hand it out: whoever writes to it would lose what it wrote, should
    /// the making fail.
    #[tokio::test]
    async fn a_lookup_finds_no_cell_whose_making_began_meanwhile() {
        let root = tempfile::tempdir().unwrap();
        let host = local_cell::Host::new();
        let pool = DiskPool::from_roots(&host, &[root.path().join("disk")]).await.unwrap();
        let pool = Arc::new(pool);
        let cell = CellId { tenant: 0, id: 1 };
        let path = pool.new_dir(&pool.disks[0], cell, CopyState::Cell).await.unwrap();
        let mut making = None;
        let found = pool.find_with(cell, async |_: &Path| {
            making = Some(pool.reserve_untold(cell)?);
            Ok(true)
        });
        assert_eq!(found.await, Err(Errno::EBUSY));
        drop(making);
        pool.forget(cell, &path);
        let found = pool.find_with(cell, async |_: &Path| Ok(false)).await;
        assert_eq!(found, Ok(Found::Nowhere));
    }

    /// A pool refused for one of its disks, which another daemon has, removes nothing from those
    /// before it: that disk may be anywhere below one of them.
    #[tokio::test]
    async fn a_pool_refused_removes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let outer = root.path().join("disk");
        let inner = outer.join("peer-wal").join("other");
        let kept = inner.join(CELLS_SUBDIR).join("kept");
        std::fs::create_dir_all(&kept).unwrap();
        let _other = own(&inner).await.unwrap();
        let refused = DiskPool::from_roots(&local_cell::Host::new(), &[outer, inner]).await;
        let why = refused.err().expect("another daemon's disk taken");
        assert!(why.contains("another extent daemon owns it"), "{why}");
        assert!(kept.exists());
    }
}

#[cfg(all(test, not(madsim)))]
mod ensure_tenant_dirs_tests {
    use super::*;

    #[tokio::test]
    async fn ensure_tenant_dirs_preserves_filesystem_errno_instead_of_enospc() {
        let dir = tempfile::tempdir().unwrap();
        let disk_root = dir.path().join("disk0");
        let host = local_cell::Host::new();
        let entry = DiskEntryConfig {
            id: Some("d0".into()),
            path: disk_root.clone(),
            cap: None,
            headroom: None,
            cache_cap: None,
            dirty_budget: None,
            placement: cladefs_core::config::PlacementSpec::ReadWrite,
        };
        let pool =
            DiskPool::open(&host, &[entry], &DiskDefaultsConfig::default(), false).await.unwrap();

        // Place a regular file where the tenant directory belongs so `create_dir_all_durably`
        // fails with EEXIST / ENOTDIR rather than ENOSPC (board 19109).
        let tenant = 42u64;
        let blocking_file =
            disk_root.join(CELLS_SUBDIR).join(base32_id::Padded(tenant).to_string());
        std::fs::write(&blocking_file, b"not a dir").unwrap();

        let err = pool.ensure_tenant_dirs(tenant).await.expect_err("file blocking tenant dir");
        assert_ne!(err, Errno::ENOSPC, "must preserve real filesystem errno, not fabricate ENOSPC");
        assert!(
            err == Errno::EEXIST || err == Errno::ENOTDIR,
            "unexpected errno for blocking file: {err:?}"
        );

        assert_eq!(io_errno(&std::io::Error::from_raw_os_error(libc::EIO)), Errno::EIO);
        assert_eq!(io_errno(&std::io::Error::from_raw_os_error(libc::EROFS)), Errno::EROFS);
        assert_eq!(io_errno(&std::io::Error::from_raw_os_error(libc::EACCES)), Errno::EACCES);
    }
}
