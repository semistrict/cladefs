// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Snapshot publication, integrity checks and sidecar metadata.

use std::ffi::OsString;
use std::io::{Read as _, Write};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tonic::Status;

use super::{
    MAX_SNAPSHOT_META_BYTES, MAX_SNAPSHOT_STATE_BYTES, NEXT_VM_SEQ, SNAPSHOT_TIMEOUT, Vm,
    open_regular_nofollow,
};
use crate::vmm::{SnapshotCmd, SnapshotReply, fc_http, kvm_mmu};

/// Sidecar metadata for one secondary `Kind::Disk` cell attached to a snapshotted VM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SnapshotExtraDisk {
    /// Firecracker internal device ID (always `[A-Za-z0-9_]`, e.g. `extra_0`).
    pub(super) id: String,
    pub(super) tag: String,
    pub(super) tenant: u64,
    pub(super) cell: u64,
    #[serde(default)]
    pub(super) read_only: bool,
}

/// The format of [`SnapshotMeta`]. Version 1 said none.
const META_FORMAT: formats::Format = formats::Format::new("machine snapshot metadata", 2, 2);

/// Sidecar metadata written atomically beside `snapshot_path` during `SnapshotMachine` and
/// verified before spawning Firecracker on `RestoreMachine`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SnapshotMeta {
    /// [`META_FORMAT`]'s version.
    format: u32,
    pub(super) cpu_fingerprint: String,
    /// Canonical portable CPU template name when the VM was booted with a portable template;
    /// omitted for host-passthrough snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) cpu_template: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) extra_disks: Vec<SnapshotExtraDisk>,
    pub(super) has_network: bool,
    /// Lowercase hex SHA-256 of the companion Firecracker VM state file (`snapshot_path`), binding
    /// this metadata sidecar to the exact snapshot bytes.
    pub(super) state_sha256: String,
    /// The VM's DAX windows and whether its guest sees VMX or SVM, for `RestoreMachine` to check
    /// before Firecracker loads the snapshot (board 17371).
    pub(super) kvm: kvm_mmu::Exposure,
}

fn snapshot_meta_path(snapshot_path: &Path) -> PathBuf {
    let mut os = OsString::from(snapshot_path.as_os_str());
    os.push(".machined-meta.json");
    PathBuf::from(os)
}

fn format_sha256_hex(digest: impl AsRef<[u8]>) -> String {
    let bytes = digest.as_ref();
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Streams `src` (opened with `O_NOFOLLOW | O_NONBLOCK`, verified regular file, bounded to
/// `max_bytes`) into a newly created private copy `dst` (`create_new`, mode `0600`) while
/// computing its SHA-256 digest. Guarantees Firecracker loads the exact bytes verified against the
/// metadata sidecar with zero TOCTOU pathname swap window.
pub(super) fn copy_and_sha256_bounded(
    src: &Path,
    dst: &Path,
    max_bytes: u64,
) -> Result<String, Status> {
    let (file, meta) = open_regular_nofollow(src).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Status::not_found(format!("snapshot file {} not found", src.display()))
        } else {
            Status::failed_precondition(format!("opening snapshot file {}: {e}", src.display()))
        }
    })?;
    if meta.len() > max_bytes {
        return Err(Status::failed_precondition(format!(
            "snapshot file {} is {} bytes, exceeding limit of {max_bytes} bytes",
            src.display(),
            meta.len()
        )));
    }
    let mut out =
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(dst).map_err(
            |e| Status::internal(format!("creating private snapshot copy {}: {e}", dst.display())),
        )?;
    let mut reader = file.take(max_bytes.saturating_add(1));
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                drop(out);
                // Cleanup only. The path may already be gone.
                let _ = std::fs::remove_file(dst);
                return Err(Status::failed_precondition(format!(
                    "reading snapshot file {}: {e}",
                    src.display()
                )));
            }
        };
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            drop(out);
            // Cleanup only. The path may already be gone.
            let _ = std::fs::remove_file(dst);
            return Err(Status::failed_precondition(format!(
                "snapshot file {} exceeds limit of {max_bytes} bytes",
                src.display()
            )));
        }
        if let Err(e) = out.write_all(&buf[..n]) {
            drop(out);
            // Cleanup only. The path may already be gone.
            let _ = std::fs::remove_file(dst);
            return Err(Status::internal(format!(
                "writing private snapshot copy {}: {e}",
                dst.display()
            )));
        }
        hasher.update(&buf[..n]);
    }
    Ok(format_sha256_hex(hasher.finalize()))
}

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

/// Exclusive `0700` scratch directory created with atomic `mkdir` (never deleting or touching any
/// pre-existing neighboring file). Holds an open directory descriptor (`O_DIRECTORY | O_NOFOLLOW`)
/// and `(dev, ino)` identity so cleanup unlinks only our own staged filenames via `unlinkat(2)` on
/// the original directory inode and never recursively removes an unrelated replacement directory.
struct ScratchDir {
    path: PathBuf,
    dir: std::fs::File,
    dev: u64,
    ino: u64,
}

impl ScratchDir {
    fn create_in(parent: &Path) -> Result<Self, Status> {
        use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = NEXT_VM_SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let path = parent.join(format!(".machined-snap-{pid}-{seq}-{nanos:x}"));
            match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => {
                    let dir = std::fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                        .open(&path)
                        .map_err(|e| {
                            // Cleanup only. The path may already be gone.
                            let _ = std::fs::remove_dir(&path);
                            Status::failed_precondition(format!(
                                "opening snapshot scratch directory {}: {e}",
                                path.display()
                            ))
                        })?;
                    let meta = dir.metadata().map_err(|e| {
                        // Cleanup only. The path may already be gone.
                        let _ = std::fs::remove_dir(&path);
                        Status::failed_precondition(format!(
                            "stat snapshot scratch directory {}: {e}",
                            path.display()
                        ))
                    })?;
                    return Ok(Self { path, dir, dev: meta.dev(), ino: meta.ino() });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(Status::failed_precondition(format!(
                        "creating snapshot scratch directory in {}: {e}",
                        parent.display()
                    )));
                }
            }
        }
        Err(Status::internal("exhausted attempts creating unique snapshot scratch directory"))
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// Verifies `self.path` still refers to the exact `(dev, ino)` directory created by
    /// [`Self::create_in`] (never a swapped symlink or replacement directory).
    fn verify_same_dir(&self) -> Result<(), Status> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::symlink_metadata(&self.path).map_err(|e| {
            Status::failed_precondition(format!(
                "verifying snapshot scratch directory {}: {e}",
                self.path.display()
            ))
        })?;
        if !meta.is_dir() || meta.dev() != self.dev || meta.ino() != self.ino {
            return Err(Status::failed_precondition(format!(
                "snapshot scratch directory {} was replaced during snapshot",
                self.path.display()
            )));
        }
        Ok(())
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt as _;
        // Unlink only the two known staged filenames inside the exact directory inode we created,
        // never resolving the pathname again and never recursing into arbitrary contents.
        // SAFETY: `self.dir` is a valid open directory fd and literals are NUL-terminated.
        unsafe {
            libc::unlinkat(self.dir.as_raw_fd(), c"state".as_ptr(), 0);
            libc::unlinkat(self.dir.as_raw_fd(), c"meta.json".as_ptr(), 0);
        }
        if let Ok(meta) = std::fs::symlink_metadata(&self.path)
            && meta.is_dir()
            && meta.dev() == self.dev
            && meta.ino() == self.ino
        {
            // Non-recursive rmdir(2): removes only the empty scratch directory we created.
            let _ = std::fs::remove_dir(&self.path);
        }
    }
}

/// Publishes a staged `(scratch_state, scratch_meta)` pair into `(snapshot_path, meta_path)` using
/// `hard_link` so an existing checkpoint is NEVER clobbered and concurrent snapshots to the same
/// destination serialize atomically (only one winner links `meta_path`; losers return
/// `AlreadyExists` without modifying the winner's or prior checkpoint's files).
///
/// Propagates parent directory `sync_all` errors so a checkpoint whose directory entries are not
/// durably synced is never acknowledged.
fn publish_checkpoint_files(
    scratch_state: &Path,
    scratch_meta: &Path,
    snapshot_path: &Path,
    meta_path: &Path,
) -> Result<(), Status> {
    if let Err(e) = std::fs::hard_link(scratch_meta, meta_path) {
        return Err(if e.kind() == std::io::ErrorKind::AlreadyExists {
            Status::already_exists(format!(
                "snapshot metadata {} already exists; refusing to overwrite existing checkpoint",
                meta_path.display()
            ))
        } else {
            Status::internal(format!("publishing snapshot metadata {}: {e}", meta_path.display()))
        });
    }
    if let Err(e) = std::fs::hard_link(scratch_state, snapshot_path) {
        // Only unlink the `meta_path` we just exclusively created above.
        let _ = std::fs::remove_file(meta_path);
        return Err(if e.kind() == std::io::ErrorKind::AlreadyExists {
            Status::already_exists(format!(
                "snapshot file {} already exists; refusing to overwrite existing checkpoint",
                snapshot_path.display()
            ))
        } else {
            Status::internal(format!("publishing snapshot file {}: {e}", snapshot_path.display()))
        });
    }
    let parent = parent_dir(snapshot_path);
    let dir = std::fs::File::open(parent).map_err(|e| {
        Status::internal(format!("opening snapshot directory {} for sync: {e}", parent.display()))
    })?;
    dir.sync_all().map_err(|e| {
        Status::internal(format!("syncing snapshot directory {}: {e}", parent.display()))
    })?;
    Ok(())
}

pub(super) fn read_snapshot_meta(snapshot_path: &Path) -> Result<SnapshotMeta, Status> {
    let path = snapshot_meta_path(snapshot_path);
    let (file, meta) = open_regular_nofollow(&path).map_err(|e| {
        Status::failed_precondition(format!(
            "reading snapshot metadata {} (required to verify CPU fingerprint and device contract): {e}",
            path.display()
        ))
    })?;
    if meta.len() > MAX_SNAPSHOT_META_BYTES {
        return Err(Status::failed_precondition(format!(
            "snapshot metadata {} is {} bytes, exceeding limit of {MAX_SNAPSHOT_META_BYTES} bytes",
            path.display(),
            meta.len()
        )));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_SNAPSHOT_META_BYTES.saturating_add(1)).read_to_end(&mut bytes).map_err(|e| {
        Status::failed_precondition(format!("reading snapshot metadata {}: {e}", path.display()))
    })?;
    if bytes.len() as u64 > MAX_SNAPSHOT_META_BYTES {
        return Err(Status::failed_precondition(format!(
            "snapshot metadata {} exceeds limit of {MAX_SNAPSHOT_META_BYTES} bytes",
            path.display()
        )));
    }
    decode_snapshot_meta(&bytes).map_err(|e| {
        Status::failed_precondition(format!("snapshot metadata {}: {e}", path.display()))
    })
}

/// Decodes a sidecar's `bytes`, its format first, so that one of another version is refused by
/// name, whatever else it says.
fn decode_snapshot_meta(bytes: &[u8]) -> Result<SnapshotMeta, String> {
    #[derive(Deserialize)]
    struct Versioned {
        format: Option<u32>,
    }
    let versioned: Versioned = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    META_FORMAT.check(versioned.format.unwrap_or(1)).map_err(|e| e.to_string())?;
    let meta: SnapshotMeta = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if meta.state_sha256.len() != 64
        || !meta.state_sha256.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err("invalid state_sha256".into());
    }
    Ok(meta)
}

/// Unlinks a temporary file path on drop (best effort; ignores `NotFound`).
struct RemoveFileOnDrop(PathBuf);

impl Drop for RemoveFileOnDrop {
    fn drop(&mut self) {
        // Cleanup only. The path may already be gone.
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Vm {
    pub(crate) async fn snapshot(&self, cmd: SnapshotCmd) -> Result<SnapshotReply, Status> {
        // Firecracker does not save KVM_GET_NESTED_STATE. Even a paused vCPU may be in L2.
        if self.kvm.nested() {
            return Err(Status::failed_precondition(
                "Firecracker cannot snapshot a guest with nested virtualization enabled",
            ));
        }
        if !cmd.memory_path.is_empty() {
            return Err(Status::unimplemented(
                "Linux Firecracker VMs with backend-served pmem DAX require a ServeMemory \
                 memory_backend_socket; flat memory_path split snapshots are not supported",
            ));
        }
        if !self.caller_memory_backend {
            return Err(Status::failed_precondition(
                "machine uses an auto-managed ephemeral memory cell; start it with a caller-owned \
                 memory_backend_socket (ServeMemory) to take a restorable snapshot",
            ));
        }

        let snapshot_path = PathBuf::from(&cmd.snapshot_path);
        let meta_path = snapshot_meta_path(&snapshot_path);
        // Fail fast before persisting memory or allocating scratch if a checkpoint already exists
        // at the requested destination (use `symlink_metadata` so FIFOs/symlinks never block).
        if std::fs::symlink_metadata(&snapshot_path).is_ok()
            || std::fs::symlink_metadata(&meta_path).is_ok()
        {
            return Err(Status::already_exists(format!(
                "snapshot destination {} already exists; choose a new snapshot_path to avoid \
                 clobbering an existing checkpoint",
                snapshot_path.display()
            )));
        }

        // Allocate an exclusive `0700` scratch directory in the destination's parent directory
        // (owned by `machined`, outside the VM's jail), and a private temporary output filename
        // inside the VM's jailed `/run`. Firecracker writes the state inside its jail, then
        // `machined` copies & hashes the verified regular file into `scratch` before publishing so
        // Firecracker never accesses the host destination directory and cannot modify the bytes
        // after hashing.
        let scratch = ScratchDir::create_in(parent_dir(&snapshot_path))?;
        let snap_seq = NEXT_VM_SEQ.fetch_add(1, Ordering::Relaxed);
        let jail_snap_name = format!("snap-out-{snap_seq}");
        let jail_snap_host = self.jail_run_dir.join(&jail_snap_name);
        let jail_snap_guard = RemoveFileOnDrop(jail_snap_host.clone());
        let jail_snap_guest_path = format!("/run/{jail_snap_name}");

        let body = json!({
            "snapshot_type": "Full",
            "snapshot_path": jail_snap_guest_path,
            "for_migration": cmd.for_migration,
        });
        let resp = fc_http::request(
            &self.api_sock,
            "PUT",
            "/snapshot/create",
            Some(&body),
            SNAPSHOT_TIMEOUT,
        )
        .await?;

        let val = resp.ok_or_else(|| {
            Status::internal(
                "Firecracker PUT /snapshot/create returned an empty response without memory \
                 persistence details",
            )
        })?;
        let (memory_tenant, memory_cell, memory_version, memory_ephemeral) =
            parse_snapshot_persist_reply(&val)?;

        let cpu_fingerprint = self.cpu_fingerprint.clone();
        let cpu_template = self.cpu_template.clone();
        let kvm = self.kvm;
        let extra_disks: Vec<SnapshotExtraDisk> = self
            .extra_disks
            .iter()
            .map(|d| SnapshotExtraDisk {
                id: d.fc_id.clone(),
                tag: d.tag.clone(),
                tenant: d.cell.tenant,
                cell: d.cell.id,
                read_only: d.read_only,
            })
            .collect();
        let has_network = self.has_network;
        let scratch_state = scratch.path().join("state");
        tokio::task::spawn_blocking(move || -> Result<(), Status> {
            let scratch = scratch;
            let jail_snap_guard = jail_snap_guard;
            scratch.verify_same_dir()?;
            let state_sha256 =
                copy_and_sha256_bounded(&jail_snap_host, &scratch_state, MAX_SNAPSHOT_STATE_BYTES)?;
            drop(jail_snap_guard);
            let (state_file, _) = open_regular_nofollow(&scratch_state).map_err(|e| {
                Status::internal(format!(
                    "opening staged snapshot state {} for sync: {e}",
                    scratch_state.display()
                ))
            })?;
            state_file.sync_all().map_err(|e| {
                Status::internal(format!(
                    "syncing staged snapshot state {}: {e}",
                    scratch_state.display()
                ))
            })?;
            let meta = SnapshotMeta {
                format: META_FORMAT.current,
                cpu_fingerprint,
                cpu_template,
                extra_disks,
                has_network,
                state_sha256,
                kvm,
            };
            let scratch_meta = scratch.path().join("meta.json");
            write_snapshot_meta_file(&scratch_meta, &meta_path, &meta)?;
            scratch.verify_same_dir()?;
            publish_checkpoint_files(&scratch_state, &scratch_meta, &snapshot_path, &meta_path)
        })
        .await
        .map_err(|e| Status::internal(format!("committing snapshot task failed: {e}")))??;

        Ok(SnapshotReply {
            memory_tenant,
            memory_cell,
            memory_version,
            memory_ephemeral,
            cpu_fingerprint: self.cpu_fingerprint.clone(),
        })
    }
}

fn write_snapshot_meta_file(
    tmp: &Path,
    display_path: &Path,
    meta: &SnapshotMeta,
) -> Result<(), Status> {
    let bytes = serde_json::to_vec(meta)
        .map_err(|e| Status::internal(format!("serializing snapshot metadata: {e}")))?;
    let mut file =
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(tmp).map_err(
            |e| {
                Status::failed_precondition(format!(
                    "creating snapshot metadata {}: {e}",
                    display_path.display()
                ))
            },
        )?;
    if let Err(e) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        // Cleanup only. The path may already be gone.
        let _ = std::fs::remove_file(tmp);
        return Err(Status::internal(format!(
            "writing snapshot metadata {}: {e}",
            display_path.display()
        )));
    }
    Ok(())
}

fn parse_snapshot_persist_reply(val: &Value) -> Result<(u64, u64, u64, bool), Status> {
    if let Some(err) = val.get("error").and_then(Value::as_str) {
        return Err(Status::internal(format!("cladefsd memory persist failed: {err}")));
    }
    use libcladefs::PersistedMemoryError::*;
    let memory = libcladefs::PersistedMemory::from_reply(val).map_err(|error| {
        let problem = match error {
            MissingInteger(field) => format!("missing integer {field}"),
            MissingEphemeral => "missing bool ephemeral".into(),
            ZeroCell | EphemeralVersion(_) | MissingVersion => {
                "reported unusable memory cell/version".into()
            }
        };
        Status::internal(format!("snapshot persist response {problem}: {val}"))
    })?;
    Ok((memory.tenant, memory.cell, memory.version, memory.ephemeral))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MachineSnapshotMetadata;

    impl formats::golden::Family for MachineSnapshotMetadata {
        const FORMAT: formats::Format = META_FORMAT;

        fn write() -> Vec<(&'static str, Vec<u8>)> {
            let plain = SnapshotMeta {
                format: 2,
                cpu_fingerprint: "GenuineIntel 6/143/8".to_owned(),
                cpu_template: None,
                extra_disks: Vec::new(),
                has_network: false,
                state_sha256: "0123456789abcdef".repeat(4),
                kvm: kvm_mmu::Exposure { dax_window_bytes: 64 << 30, nesting_hidden: true },
            };
            let full = SnapshotMeta {
                cpu_template: Some("t2".to_owned()),
                extra_disks: vec![SnapshotExtraDisk {
                    id: "extra_0".to_owned(),
                    tag: "tools".to_owned(),
                    tenant: 7,
                    cell: 0x0001_0000_0000_002a,
                    read_only: true,
                }],
                has_network: true,
                ..plain.clone()
            };
            let encoded = |meta: &SnapshotMeta| serde_json::to_vec(meta).unwrap();
            vec![("plain", encoded(&plain)), ("full", encoded(&full))]
        }

        fn written(version: u32, _case: &str, bytes: &[u8]) -> Result<String, String> {
            assert_eq!(version, 2);
            decode_snapshot_meta(bytes).map(|meta| format!("{meta:#?}"))
        }

        fn read(_case: &str, bytes: &[u8]) -> Result<(), String> {
            decode_snapshot_meta(bytes).map(drop)
        }

        // None: its decoder refuses fields it doesn't know, and `full` holds each it does.
    }

    #[test]
    fn every_frozen_version_is_read() {
        formats::golden::check::<MachineSnapshotMetadata>(env!("CARGO_MANIFEST_DIR"));
    }

    /// Of another build's sidecar, its version is what is refused, not a field this one lacks or
    /// has beside: the first builds' said no version.
    #[test]
    fn another_version_is_refused_by_name() {
        let newer = META_FORMAT.current + 1;
        for (sidecar, version) in [
            (r#"{"cpu_fingerprint": "x", "has_network": false}"#.to_owned(), 1),
            (format!(r#"{{"format": {newer}, "zones": ["a"]}}"#), newer),
        ] {
            let refused = decode_snapshot_meta(sidecar.as_bytes()).unwrap_err();
            let named = format!("machine snapshot metadata version {version}");
            assert!(refused.contains(&named), "{refused}");
        }
    }
}
