// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Durable per-disk volume identity, exclusive locking, automatic startup disk upgrade, and
//! O(cells) un-uploaded cell discovery for EBS/PVC-backed cell directories (boards 17271, 17308).
//!
//! Replaces the live `PosixWal` ring buffer with a lightweight volume superblock (`volume.sb`,
//! RFC 9562 UUIDv7) and exclusive `flock` (`volume.lock`) at the root of each managed disk:
//! - Reuses the bucket's existing `Record::wal = Some(volume_id)` field for volume-level fencing
//!   with zero bucket format changes.
//! - On startup, automatically upgrades disks from the retired `<disk>/wal/wal.sb` layout by
//!   inheriting the exact 16-byte `wal_id` into `<disk>/volume.sb` (preserving `Record::wal`
//!   continuity across rolling upgrades).
//! - Discovers cells with un-uploaded durable commits in O(cells) by enumerating `<disk>/cells/`
//!   instead of scanning a multi-GiB WAL ring.

use crate::layout::{CellFile, DESCRIPTION, LOGS, OPEN_SEGMENTS, SEGMENTS, format_for_storage};
use anyhow::{Context as _, Error, ensure};
use bucket_cell::Bucket;
use bucket_cell::layout::{CellId, format_wal_uuid, new_wal_uuid_v7};
use bucket_cell::writer::Writer;
use event_listener::Event;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Persistent volume superblock filename at `<disk_root>/volume.sb`.
pub const SUPERBLOCK_FILE: &str = "volume.sb";
const SUPERBLOCK_TMP_FILE: &str = "volume.sb.tmp";
/// Exclusive volume lock filename at `<disk_root>/volume.lock`.
pub const LOCK_FILE: &str = "volume.lock";

const MAGIC: &[u8; 8] = b"CLADEVOL";
const FORMAT_VERSION: u32 = 1;
const SECTOR_SIZE: usize = 4096;

/// On-disk 4 KiB volume superblock carrying this disk's persistent RFC 9562 UUIDv7 identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VolumeSuperblock {
    pub volume_id: [u8; 16],
}

impl VolumeSuperblock {
    pub fn encode(&self) -> [u8; SECTOR_SIZE] {
        let mut buf = [0u8; SECTOR_SIZE];
        buf[0..8].copy_from_slice(MAGIC);
        buf[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        buf[12..28].copy_from_slice(&self.volume_id);
        // [28..32] flags = 0, [32..4092] reserved zeros.
        let crc = extent_frame::crc(&buf[0..SECTOR_SIZE - 4]);
        buf[SECTOR_SIZE - 4..SECTOR_SIZE].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        ensure!(
            bytes.len() == SECTOR_SIZE,
            "volume superblock length {} != {SECTOR_SIZE}",
            bytes.len()
        );
        let magic = bytes.get(0..8).context("short magic")?;
        ensure!(magic == MAGIC, "invalid volume superblock magic");
        let ver_bytes: [u8; 4] = bytes.get(8..12).context("short version")?.try_into()?;
        let version = u32::from_le_bytes(ver_bytes);
        ensure!(version == FORMAT_VERSION, "unsupported volume superblock version {version}");
        let id_bytes: [u8; 16] = bytes.get(12..28).context("short volume_id")?.try_into()?;
        ensure!(
            bucket_cell::layout::is_valid_wal_uuid(id_bytes),
            "invalid volume_id UUIDv7 {}",
            format_wal_uuid(id_bytes)
        );
        let flags_bytes: [u8; 4] = bytes.get(28..32).context("short flags")?.try_into()?;
        let flags = u32::from_le_bytes(flags_bytes);
        ensure!(flags == 0, "unknown volume superblock flags {flags:#x}");
        let reserved = bytes.get(32..SECTOR_SIZE - 4).context("short reserved")?;
        ensure!(reserved.iter().all(|&b| b == 0), "non-zero reserved bytes in volume superblock");
        let crc_bytes: [u8; 4] =
            bytes.get(SECTOR_SIZE - 4..SECTOR_SIZE).context("short crc")?.try_into()?;
        let expected_crc = u32::from_le_bytes(crc_bytes);
        let payload = bytes.get(0..SECTOR_SIZE - 4).context("short payload")?;
        let actual_crc = extent_frame::crc(payload);
        ensure!(
            actual_crc == expected_crc,
            "volume superblock crc mismatch: expected {expected_crc:#x}, got {actual_crc:#x}"
        );
        Ok(Self { volume_id: id_bytes })
    }
}

/// Exclusive handle to a durable disk volume (`volume.sb` + `volume.lock`) whose `cells/`
/// directory stores un-uploaded durable commits directly on EBS/PVC (board 17308).
pub struct WalVolume {
    root: PathBuf,
    volume_id: [u8; 16],
    lock: Mutex<Option<Arc<host_fs::aio::Flock>>>,
}

impl std::fmt::Debug for WalVolume {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WalVolume")
            .field("root", &self.root)
            .field("volume_id", &format_wal_uuid(self.volume_id))
            .finish()
    }
}

impl WalVolume {
    /// Opens or initializes a durable volume at `root`, acquiring the exclusive `volume.lock`
    /// `flock`.
    ///
    /// Automatic startup disk upgrade: if `root/volume.sb` does not exist yet and
    /// `legacy_wal_dir/wal.sb` exists from an older `PosixWal` build, inherits its exact 16-byte
    /// RFC 9562 UUIDv7 into `root/volume.sb` so bucket `Record::wal` fencing stays continuous.
    pub async fn open(
        root: impl AsRef<Path>,
        legacy_wal_dir: Option<&Path>,
    ) -> Result<Arc<Self>, Error> {
        let root = root.as_ref().to_path_buf();
        host_fs::aio::create_dir_all_durably(&root)
            .await
            .with_context(|| format!("creating durable volume dir {}", root.display()))?;

        let lock_path = root.join(LOCK_FILE);
        let lock_file = host_fs::aio::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .await
            .with_context(|| format!("opening {}", lock_path.display()))?;
        let lock = host_fs::aio::Flock::try_lock(lock_file).await.map_err(|err| {
            if err.kind() == io::ErrorKind::WouldBlock {
                Error::new(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!("durable volume {} is already locked by another process", root.display()),
                ))
            } else {
                Error::new(err).context(format!("locking {}", lock_path.display()))
            }
        })?;

        // Clean up any stale temporary superblock from an interrupted boot upgrade.
        let tmp_sb = root.join(SUPERBLOCK_TMP_FILE);
        if host_fs::aio::exists(&tmp_sb).await? {
            match host_fs::aio::remove_file(&tmp_sb).await {
                Ok(()) => host_fs::aio::sync_dir(&root).await?,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }

        let sb_path = root.join(SUPERBLOCK_FILE);
        let volume_id = if host_fs::aio::exists(&sb_path).await? {
            let bytes = host_fs::aio::read(&sb_path)
                .await
                .with_context(|| format!("reading {}", sb_path.display()))?;
            VolumeSuperblock::decode(&bytes)
                .with_context(|| format!("decoding {}", sb_path.display()))?
                .volume_id
        } else {
            // Check for a legacy `<disk>/wal/wal.sb` to inherit its exact UUIDv7 on startup
            // upgrade.
            let inherited = if let Some(legacy_dir) = legacy_wal_dir {
                let legacy_sb = legacy_dir.join(crate::posix_wal::format::SUPERBLOCK_FILE);
                if host_fs::aio::exists(&legacy_sb).await? {
                    let bytes = host_fs::aio::read(&legacy_sb)
                        .await
                        .with_context(|| format!("reading legacy {}", legacy_sb.display()))?;
                    let decoded = crate::posix_wal::format::Superblock::decode(&bytes)
                        .with_context(|| format!("decoding legacy {}", legacy_sb.display()))?;
                    log::info!(
                        "cladefs: upgraded legacy POSIX WAL volume {} at {} to durable volume \
                         at {}",
                        format_wal_uuid(decoded.wal_id),
                        legacy_dir.display(),
                        root.display(),
                    );
                    Some(decoded.wal_id)
                } else {
                    None
                }
            } else {
                None
            };
            let volume_id = inherited.unwrap_or_else(new_wal_uuid_v7);
            let encoded = VolumeSuperblock { volume_id }.encode();
            write_superblock_atomic(&root, &tmp_sb, &sb_path, &encoded).await?;
            volume_id
        };

        Ok(Arc::new(Self { root, volume_id, lock: Mutex::new(Some(Arc::new(lock))) }))
    }

    /// Persistent RFC 9562 UUIDv7 of this durable volume (stored in bucket `Record::wal`).
    pub fn id(&self) -> [u8; 16] {
        self.volume_id
    }

    /// Root directory of this durable volume.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Releases the exclusive `volume.lock` `flock` cleanly once all open cells and uploaders on
    /// this volume have stopped (board 17273).
    pub async fn shutdown(&self) {
        let lock = self.lock.lock().unwrap().take();
        drop(lock);
    }
}

async fn write_superblock_atomic(
    root: &Path,
    tmp_path: &Path,
    final_path: &Path,
    encoded: &[u8; SECTOR_SIZE],
) -> Result<(), Error> {
    let mut file = host_fs::aio::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(tmp_path)
        .await
        .with_context(|| format!("creating {}", tmp_path.display()))?;
    file.write_all(encoded)
        .await
        .with_context(|| format!("writing {}", tmp_path.display()))?;
    file.sync_data()
        .await
        .with_context(|| format!("syncing {}", tmp_path.display()))?;
    drop(file);
    host_fs::aio::rename(tmp_path, final_path)
        .await
        .with_context(|| format!("renaming {} -> {}", tmp_path.display(), final_path.display()))?;
    host_fs::aio::sync_dir(root)
        .await
        .with_context(|| format!("syncing dir {}", root.display()))?;
    Ok(())
}

/// Summary of a bucket-backed cell discovered under `<disk>/cells/` at daemon startup.
#[derive(Clone, Debug)]
pub struct DiscoveredCell {
    pub cell: CellId,
    pub path: PathBuf,
    pub has_unuploaded: bool,
    pub upgraded: bool,
}

/// Walks `<cells_dir>/<tenant>/<cell>/` in O(cells) at daemon startup:
/// 1. Automatically upgrades existing non-ephemeral local cell `store` descriptions to the
///    bucket's ratcheted format version (e.g., v20 -> v21 at `storage >= 9`) when `target_storage`
///    is higher than the description's current version.
/// 2. Reports every bucket-backed cell that currently holds un-uploaded local segments/logs so the
///    background drainer resumes uploading them without scanning payload data (boards 17308, 17310).
pub fn discover_and_upgrade_cells(
    cells_dir: &Path,
    target_storage: u32,
) -> Result<Vec<DiscoveredCell>, Error> {
    let mut out = Vec::new();
    let entries = match host_fs::read_dir(cells_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(out),
        Err(err) => {
            return Err(Error::new(err).context(format!("reading {}", cells_dir.display())));
        }
    };
    let target_format = format_for_storage(target_storage);
    for tenant_entry in entries {
        let tenant_entry = tenant_entry?;
        let tenant_path = tenant_entry.path();
        if !host_fs::metadata(&tenant_path).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let cell_entries = match host_fs::read_dir(&tenant_path) {
            Ok(e) => e,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(Error::new(err).context(format!("reading {}", tenant_path.display())));
            }
        };
        for cell_entry in cell_entries {
            let cell_entry = cell_entry?;
            let cell_path = cell_entry.path();
            if !host_fs::metadata(&cell_path).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            // Skip unmade, deleted, or non-cell directories.
            if host_fs::exists(&cell_path.join(crate::cell::UNMADE))?
                || host_fs::exists(&cell_path.join("store.deleted"))?
            {
                continue;
            }
            let desc_path = cell_path.join(DESCRIPTION);
            let text = match host_fs::read_to_string(&desc_path) {
                Ok(text) => text,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(Error::new(err).context(format!("reading {}", desc_path.display())));
                }
            };
            let (current_version, file) = match CellFile::parse_with_version(&text) {
                Ok(parsed) => parsed,
                Err(err) => {
                    log::warn!(
                        "cladefs: skipping unreadable cell description at {}: {err:#}",
                        desc_path.display()
                    );
                    continue;
                }
            };
            if file.ephemeral || file.bucket.is_none() || file.version.is_some() {
                continue;
            }
            // Automatic startup disk upgrade: upgrade local cell description to `target_format`
            // (e.g. v20 -> v21 once bucket is ratcheted to `storage >= 9`).
            let mut upgraded = false;
            if current_version < target_format
                && let Ok(new_text) = file.text_for_storage(target_storage)
            {
                if let Err(err) = rewrite_description_atomic(&cell_path, &new_text) {
                    log::warn!(
                        "cladefs: auto-upgrading cell {} at {} to v{target_format} failed: {err:#}",
                        file.cell,
                        cell_path.display()
                    );
                } else {
                    upgraded = true;
                }
            }
            let has_unuploaded = cell_has_unuploaded_local_files(&cell_path)?;
            out.push(DiscoveredCell {
                cell: file.cell,
                path: cell_path,
                has_unuploaded,
                upgraded,
            });
        }
    }
    Ok(out)
}

/// Marker file written in a cell directory BEFORE attaching `<C>head.wal = Some(volume_id)` and
/// removed AFTER clearing `<C>head.wal = None`. Guarantees `WalPresenceInvariant` (`head.wal = w`
/// always leaves the cell discoverable in O(cells) on startup/reattach even if all local segments
/// finished uploading right before a crash or fast `SIGTERM` shutdown).
pub const WAL_ATTACHED: &str = "wal-attached";

/// Returns whether a cell directory contains any local segment/open-segment/log files awaiting
/// bucket upload, or holds a `WAL_ATTACHED` marker indicating `<C>head.wal` may still name this
/// volume (O(1) directory check — reads no payload data).
pub fn cell_has_unuploaded_local_files(cell_dir: &Path) -> Result<bool, Error> {
    if host_fs::exists(&cell_dir.join(WAL_ATTACHED))? {
        return Ok(true);
    }
    for sub in [SEGMENTS, OPEN_SEGMENTS, LOGS] {
        let dir = cell_dir.join(sub);
        if dir_has_any_file(&dir)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn dir_has_any_file(root: &Path) -> Result<bool, Error> {
    let entries = match host_fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(Error::new(err).context(format!("reading {}", root.display()))),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if host_fs::metadata(&path).is_ok_and(|m| m.is_dir()) {
            if dir_has_any_file(&path)? {
                return Ok(true);
            }
        } else {
            return Ok(true);
        }
    }
    Ok(false)
}

fn rewrite_description_atomic(cell_dir: &Path, new_text: &str) -> Result<(), Error> {
    let tmp = cell_dir.join("store.upgrade.tmp");
    let dest = cell_dir.join(DESCRIPTION);
    {
        use std::io::Write as _;
        let mut f = host_fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(new_text.as_bytes())
            .with_context(|| format!("writing {}", tmp.display()))?;
        f.sync_data().with_context(|| format!("syncing {}", tmp.display()))?;
    }
    host_fs::rename(&tmp, &dest)
        .with_context(|| format!("renaming {} -> {}", tmp.display(), dest.display()))?;
    host_fs::sync_dir(cell_dir).with_context(|| format!("syncing {}", cell_dir.display()))?;
    Ok(())
}

/// Counts `(cells_with_unuploaded, total_local_bytes)` across all cells under `cells_dir` for
/// `DrainMode::Wal` shutdown logging (board 17273).
pub fn unuploaded_volume_summary(cells_dir: &Path) -> (usize, u64) {
    // Diagnostic-only shutdown summary: log nothing and return zero if the directory disappeared.
    let Ok(cells) = discover_and_upgrade_cells(cells_dir, 0) else {
        return (0, 0);
    };
    let mut count = 0usize;
    let mut bytes = 0u64;
    for c in cells {
        if c.has_unuploaded {
            count += 1;
            bytes = bytes.saturating_add(dir_tree_bytes(&c.path));
        }
    }
    (count, bytes)
}

fn dir_tree_bytes(root: &Path) -> u64 {
    let mut sum = 0u64;
    // Diagnostic-only byte count for shutdown logging; skip entries removed concurrently.
    let Ok(entries) = host_fs::read_dir(root) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = host_fs::metadata(&path) {
            if meta.is_dir() {
                sum = sum.saturating_add(dir_tree_bytes(&path));
            } else {
                sum = sum.saturating_add(meta.len());
            }
        }
    }
    sum
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeadAttachState {
    Detached,
    Attaching,
    Attached([u8; 16]),
    Detaching,
}

#[derive(Debug)]
struct HeadAttachInner {
    state: HeadAttachState,
    in_flight: usize,
    max_wal_commit: u64,
    cold_acked: u64,
}

/// Drop guard holding an in-flight `make_wal_durable` commit barrier against concurrent
/// `Record::wal = None` detachment on [`VolumeHeadAttachment`].
pub(crate) struct VolumeCommitGuard {
    ctrl: Arc<VolumeHeadAttachment>,
}

impl Drop for VolumeCommitGuard {
    fn drop(&mut self) {
        let mut guard = self.ctrl.inner.lock().unwrap();
        guard.in_flight = guard.in_flight.saturating_sub(1);
        drop(guard);
        self.ctrl.changed.notify(usize::MAX);
    }
}

/// Race-free 4-state (`Detached / Attaching / Attached / Detaching`) per-cell controller for
/// `<C>head.wal = Some(volume_id)` on EBS/PVC-backed cell directories (boards 17272, 17308).
///
/// Unlike the retired `PosixWal` `WalHeadController`, `cell_dir` stores commits directly on the
/// durable volume with 1:1 commit numbering, so no `Reset` sentinel, no `replayed_wal_map`, and
/// no `DetachReleaseGuard` are needed.
pub(crate) struct VolumeHeadAttachment {
    inner: Mutex<HeadAttachInner>,
    changed: Event,
}

impl VolumeHeadAttachment {
    pub fn new(initial_wal: Option<[u8; 16]>, cold_acked: u64, recovered_local_epoch: u64) -> Self {
        let state = match initial_wal {
            Some(id) => HeadAttachState::Attached(id),
            None => HeadAttachState::Detached,
        };
        let max_wal_commit =
            if initial_wal.is_some() { recovered_local_epoch } else { 0 };
        Self {
            inner: Mutex::new(HeadAttachInner {
                state,
                in_flight: 0,
                max_wal_commit,
                cold_acked,
            }),
            changed: Event::new(),
        }
    }

    pub fn attached_wal(&self) -> Option<[u8; 16]> {
        match self.inner.lock().unwrap().state {
            HeadAttachState::Attached(id) => Some(id),
            _ => None,
        }
    }

    pub fn is_attached_to(&self, volume_id: [u8; 16]) -> bool {
        matches!(self.inner.lock().unwrap().state, HeadAttachState::Attached(id) if id == volume_id)
    }

    pub fn note_cold_acked(&self, cold_acked: u64) {
        let mut inner = self.inner.lock().unwrap();
        if cold_acked > inner.cold_acked {
            inner.cold_acked = cold_acked;
            drop(inner);
            self.changed.notify(usize::MAX);
        }
    }

    pub fn can_detach(&self) -> bool {
        let inner = self.inner.lock().unwrap();
        let no_in_flight =
            !bucket_cell::rules().wal_detach_waits_in_flight || inner.in_flight == 0;
        matches!(inner.state, HeadAttachState::Attached(_))
            && no_in_flight
            && inner.cold_acked >= inner.max_wal_commit
    }

    /// Acquires an in-flight commit guard, waiting if a detach CAS is currently in flight so
    /// `Record::wal` is never cleared concurrently with a durable `Fsync::Wal` write.
    pub async fn begin_commit(self: &Arc<Self>) -> VolumeCommitGuard {
        loop {
            let wait = {
                let mut inner = self.inner.lock().unwrap();
                if inner.state != HeadAttachState::Detaching {
                    inner.in_flight += 1;
                    return VolumeCommitGuard { ctrl: Arc::clone(self) };
                }
                self.changed.listen()
            };
            wait.await;
        }
    }
}

struct RevertStateGuard<'a> {
    ctrl: &'a VolumeHeadAttachment,
    prev: Option<HeadAttachState>,
}

impl RevertStateGuard<'_> {
    fn disarm(&mut self) {
        self.prev = None;
    }
}

impl Drop for RevertStateGuard<'_> {
    fn drop(&mut self) {
        if let Some(prev) = self.prev.take() {
            let mut inner = self.ctrl.inner.lock().unwrap();
            inner.state = prev;
            drop(inner);
            self.ctrl.changed.notify(usize::MAX);
        }
    }
}

impl VolumeHeadAttachment {
    /// Ensures `<C>head.wal == Some(volume_id)` in object storage and records `through` in
    /// `max_wal_commit`. Fast-paths to zero network I/O when already attached to `volume_id`.
    pub async fn ensure_attached<B: Bucket>(
        &self,
        writer: &Writer<B>,
        volume_id: [u8; 16],
        through: u64,
    ) -> Result<(), bucket_cell::Error> {
        loop {
            let action = {
                let mut inner = self.inner.lock().unwrap();
                match inner.state {
                    HeadAttachState::Attached(id) if id == volume_id => {
                        inner.max_wal_commit = inner.max_wal_commit.max(through);
                        return Ok(());
                    }
                    HeadAttachState::Attaching | HeadAttachState::Detaching => {
                        Err(self.changed.listen())
                    }
                    HeadAttachState::Detached | HeadAttachState::Attached(_) => {
                        let prev = inner.state;
                        inner.state = HeadAttachState::Attaching;
                        Ok(prev)
                    }
                }
            };
            match action {
                Err(wait) => wait.await,
                Ok(prev) => {
                    let mut guard = RevertStateGuard { ctrl: self, prev: Some(prev) };
                    bucket_cell::buggify::maybe_yield("wal_volume::before_attach_cas").await;
                    let res = writer.set_wal(Some(volume_id)).await;
                    guard.disarm();
                    let mut inner = self.inner.lock().unwrap();
                    match res {
                        Ok(_) => {
                            inner.state = HeadAttachState::Attached(volume_id);
                            inner.max_wal_commit = inner.max_wal_commit.max(through);
                            drop(inner);
                            self.changed.notify(usize::MAX);
                            return Ok(());
                        }
                        Err(err) => {
                            inner.state = prev;
                            drop(inner);
                            self.changed.notify(usize::MAX);
                            return Err(err);
                        }
                    }
                }
            }
        }
    }

    /// Clears `<C>head.wal = None` via CAS if currently attached, no commit barrier is in flight,
    /// and `cold_acked >= max_wal_commit`. Awaits any concurrent `Attaching`/`Detaching`
    /// transition so callers (clean close, startup drainer) never return early while a bucket
    /// `set_wal(None)` CAS is still in flight.
    pub async fn detach_if_caught_up<B: Bucket>(
        &self,
        writer: &Writer<B>,
        cold_acked: u64,
    ) -> Result<bool, bucket_cell::Error> {
        loop {
            let step = {
                let mut inner = self.inner.lock().unwrap();
                inner.cold_acked = inner.cold_acked.max(cold_acked);
                match inner.state {
                    HeadAttachState::Attached(id)
                        if (!bucket_cell::rules().wal_detach_waits_in_flight
                            || inner.in_flight == 0)
                            && inner.cold_acked >= inner.max_wal_commit =>
                    {
                        inner.state = HeadAttachState::Detaching;
                        Ok(Some(id))
                    }
                    HeadAttachState::Attaching | HeadAttachState::Detaching => {
                        Err(self.changed.listen())
                    }
                    HeadAttachState::Detached | HeadAttachState::Attached(_) => Ok(None),
                }
            };
            match step {
                Err(wait) => wait.await,
                Ok(None) => return Ok(false),
                Ok(Some(prev_id)) => {
                    let mut guard = RevertStateGuard {
                        ctrl: self,
                        prev: Some(HeadAttachState::Attached(prev_id)),
                    };
                    bucket_cell::buggify::maybe_yield("wal_volume::before_detach_cas").await;
                    let res = writer.set_wal(None).await;
                    guard.disarm();
                    let mut inner = self.inner.lock().unwrap();
                    match res {
                        Ok(_) => {
                            inner.state = HeadAttachState::Detached;
                            drop(inner);
                            self.changed.notify(usize::MAX);
                            return Ok(true);
                        }
                        Err(err) => {
                            inner.state = HeadAttachState::Attached(prev_id);
                            drop(inner);
                            self.changed.notify(usize::MAX);
                            return Err(err);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_superblock_roundtrip_and_rejects_corrupt() {
        let id = new_wal_uuid_v7();
        let encoded = VolumeSuperblock { volume_id: id }.encode();
        assert_eq!(VolumeSuperblock::decode(&encoded).unwrap(), VolumeSuperblock { volume_id: id });

        let mut bad_magic = encoded;
        bad_magic[0] ^= 0xff;
        assert!(VolumeSuperblock::decode(&bad_magic).is_err());

        let mut bad_flags = encoded;
        bad_flags[28] = 1;
        let crc = extent_frame::crc(&bad_flags[0..SECTOR_SIZE - 4]);
        bad_flags[SECTOR_SIZE - 4..SECTOR_SIZE].copy_from_slice(&crc.to_le_bytes());
        assert!(VolumeSuperblock::decode(&bad_flags).is_err());

        let mut bad_crc = encoded;
        bad_crc[SECTOR_SIZE - 1] ^= 1;
        assert!(VolumeSuperblock::decode(&bad_crc).is_err());

        assert!(VolumeSuperblock::decode(&encoded[..128]).is_err());
    }
}
