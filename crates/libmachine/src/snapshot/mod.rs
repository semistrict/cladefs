// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Snapshots: a stopped machine written to a file, and machines restored
//! from it, as many as wanted, each with the guest's RAM a copy-on-write
//! mapping of the file.
//!
//! # The file (format version [`FORMAT_VERSION`])
//!
//! ```text
//! 0       header (64 bytes): magic "lmsnap\0\0", format version (u32),
//!         0 (u32), the state's length (u64), the RAM's offset (u64; 0 for
//!         RAM in a file of its own), the state's SHA-256 (32 bytes)
//! 64      the state: what the machine is (CPU fingerprint, vCPU count, RAM
//!         size, the memory layout, its balloon, disks and extent store
//!         devices, the caller's data), then the backend's: the GIC's and the
//!         host's clock, every vCPU's, the UART's, the RTC's and every PCI
//!         function's with its device's (snapshot::codec)
//! RAM     each RAM region in address order, each at a multiple of 2 MiB,
//!         pages of zeroes left as holes
//! ```
//!
//! Or the RAM is in a file of its own ([`Machine::snapshot_with`]), as a
//! Firecracker snapshot's memory file is: the guest's RAM regions one after
//! the other from its start, pages of zeroes left as holes. Or its caller
//! keeps it ([`SnapshotRam::Kept`]), as a memory cell's version: the file
//! holds none, and a restore is given it (`Machine::restore_with`).
//!
//! Formats are never converted (AGENTS.md): a file of another version, or
//! one whose state another version of libmachine wrote, is refused with an
//! error that says so. So is one whose machine differs from the one a
//! restore asks for: another CPU (by the fingerprint, on this host), vCPU
//! count or address map.
//!
//! The file is written beside its path and renamed over it, read-only for
//! its owner: machines restored from it map it, so it must not change while
//! they run (a file written in place would show its new pages to them).
//!
//! [`Machine::snapshot_with`]: crate::Machine::snapshot_with

pub(crate) mod codec;

use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest, Sha256};
use vm_memory::{GuestAddress, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};

use crate::error::{Error, Result};
use crate::extent::{ExtentCache, ExtentCell, ExtentStore};
use crate::machine::MachineConfig;
use crate::memory::{MemoryLayout, MemoryRegion, RegionKind};
use codec::{Decoder, Encoder};

/// The snapshot format this libmachine writes and reads; any other is
/// refused.
pub const FORMAT_VERSION: u32 = 6;

const MAGIC: [u8; 8] = *b"lmsnap\0\0";
const HEADER_LEN: usize = 64;
/// RAM regions start at multiples of this in the file, so that the host
/// can map them with huge pages.
const RAM_ALIGN: u64 = 2 << 20;
const PAGE: usize = 4096;

/// What a snapshot's machine is, at the head of its state: what a restore
/// builds again before it puts the state back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MachineHeader {
    pub(crate) cpu_fingerprint: String,
    pub(crate) vcpus: u32,
    pub(crate) mem_size: u64,
    pub(crate) layout: MemoryLayout,
    /// Whether it has a balloon.
    pub(crate) balloon: bool,
    /// Whether it has a virtio-net card.
    pub(crate) network: bool,
    /// Its disks, in their order.
    pub(crate) disks: Vec<crate::Disk>,
    /// Its extent store devices, in their order, as virtio_extent saves each once its snapshot
    /// is taken: its configuration, its cell's version (or a migration's), its window's mappings.
    pub(crate) extent_stores: Vec<virtio_extent::persist::State>,
    /// What the caller keeps with the snapshot ([`Snapshot::caller_data`]).
    pub(crate) caller_data: Vec<u8>,
}

/// Validates that the snapshot's PCI device counts fit on PCI bus 0 (`devices::Pci::new` holds at
/// most 31 devices, including the 2 fixed devices `Rng` and `Vsock`; review 374 #2253).
fn validate_pci_topology(
    disks: usize,
    extent_stores: usize,
    balloon: bool,
    network: bool,
) -> Result<()> {
    const FIXED_PCI_DEVICES: usize = 2;
    const MAX_PCI_DEVICES: usize = 31;
    let total = FIXED_PCI_DEVICES
        .saturating_add(disks)
        .saturating_add(extent_stores)
        .saturating_add(usize::from(balloon))
        .saturating_add(usize::from(network));
    if total > MAX_PCI_DEVICES {
        return Err(Error::Snapshot(format!(
            "the snapshot's PCI topology has {total} devices; bus 0 holds at most {MAX_PCI_DEVICES}"
        )));
    }
    Ok(())
}

fn kind_code(kind: RegionKind) -> u8 {
    match kind {
        RegionKind::Ram => 0,
        RegionKind::Mmio32 => 1,
        RegionKind::Platform => 2,
        RegionKind::Mmio64 => 3,
        RegionKind::Pmem => 4,
    }
}

fn kind_of(code: u8) -> Result<RegionKind> {
    Ok(match code {
        0 => RegionKind::Ram,
        1 => RegionKind::Mmio32,
        2 => RegionKind::Platform,
        3 => RegionKind::Mmio64,
        4 => RegionKind::Pmem,
        _ => return Err(Error::Snapshot(format!("unknown region kind {code}"))),
    })
}

impl MachineHeader {
    pub(crate) fn encode_with_caller_data(&self, e: &mut Encoder, caller_data: &[u8]) {
        e.str(&self.cpu_fingerprint);
        e.u32(self.vcpus);
        e.u64(self.mem_size);
        e.count(self.layout.regions.len());
        for r in &self.layout.regions {
            e.u64(r.start);
            e.u64(r.size);
            e.u8(kind_code(r.kind));
        }
        e.bool(self.balloon);
        e.bool(self.network);
        e.count(self.disks.len());
        for disk in &self.disks {
            e.bytes(disk.path.as_os_str().as_bytes());
            e.bool(disk.read_only);
            e.bool(disk.unsafe_flushes);
            e.str(&disk.id);
        }
        e.count(self.extent_stores.len());
        for store in &self.extent_stores {
            if e.has_error() {
                return;
            }
            // Preflight nested serialization against the remaining writer budget (reserving
            // 4 bytes for the byte-slice length prefix + 1 byte for `disk`; review 370 #2194).
            let max_store =
                e.remaining_budget().map(|rem| rem.saturating_sub(5)).unwrap_or(u64::MAX);
            match store.encode_bounded(max_store) {
                Ok(bytes) => {
                    e.bytes(&bytes);
                    e.bool(store.config.disk);
                }
                Err(err) => {
                    e.fail(Error::Snapshot(format!("the snapshot's extent store device: {err}")));
                }
            }
        }
        e.bytes(caller_data);
    }

    pub(crate) fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let cpu_fingerprint = d.str()?;
        let vcpus = d.u32()?;
        let mem_size = d.u64()?;
        let n = d.count(17)?;
        let regions = (0..n)
            .map(|_| Ok(MemoryRegion::new(d.u64()?, d.u64()?, kind_of(d.u8()?)?)))
            .collect::<Result<_>>()?;
        let balloon = d.bool()?;
        let network = d.bool()?;
        let n = d.count(10)?;
        validate_pci_topology(n, 0, balloon, network)?;
        let disks: Vec<crate::Disk> = (0..n)
            .map(|_| {
                let path = PathBuf::from(OsStr::from_bytes(d.bytes()?));
                Ok(crate::Disk {
                    path,
                    read_only: d.bool()?,
                    unsafe_flushes: d.bool()?,
                    id: d.str()?,
                })
            })
            .collect::<Result<_>>()?;
        let n = d.count(4)?;
        validate_pci_topology(disks.len(), n, balloon, network)?;
        let extent_stores = (0..n)
            .map(|_| {
                let mut state = virtio_extent::persist::State::decode(d.bytes()?).map_err(|e| {
                    Error::Snapshot(format!("the snapshot's extent store device: {e}"))
                })?;
                state.config.disk = d.bool()?;
                Ok(state)
            })
            .collect::<Result<_>>()?;
        let caller_data = d.bytes()?.to_vec();
        let layout = MemoryLayout { regions };
        validate_layout(&layout)?;
        Ok(Self {
            cpu_fingerprint,
            vcpus,
            mem_size,
            layout,
            balloon,
            network,
            disks,
            extent_stores,
            caller_data,
        })
    }
}

/// Validates that no region's address range (`start + size`) or total RAM size overflows `u64`,
/// regardless of whether the snapshot is opened inline, split, or without RAM.
fn validate_layout(layout: &MemoryLayout) -> Result<()> {
    let mut ram_total = 0u64;
    for r in &layout.regions {
        r.start
            .checked_add(r.size)
            .ok_or_else(|| Error::Snapshot("snapshot memory region address overflows".into()))?;
        if r.kind == RegionKind::Ram {
            ram_total = ram_total
                .checked_add(r.size)
                .ok_or_else(|| Error::Snapshot("snapshot total RAM size overflows".into()))?;
        }
    }
    Ok(())
}

/// Upper bound on encoded snapshot state size (`state_len`) for both writing and reading
/// (board 15100, review 367 #2164/#2171).
pub(crate) const MAX_STATE_LEN: u64 = 16 << 20;

/// Where each RAM region of `layout` goes in the file, from `ram_offset`.
pub(crate) fn ram_offsets(
    layout: &MemoryLayout,
    ram_offset: u64,
) -> Result<Vec<(MemoryRegion, u64)>> {
    let mut at = ram_offset;
    let mut out = Vec::new();
    for r in layout.of_kind(RegionKind::Ram) {
        let offset = at;
        r.start
            .checked_add(r.size)
            .ok_or_else(|| Error::Snapshot("snapshot RAM region address overflows".into()))?;
        let end = at
            .checked_add(r.size)
            .ok_or_else(|| Error::Snapshot("snapshot RAM offsets overflow".into()))?;
        at = end
            .checked_next_multiple_of(RAM_ALIGN)
            .ok_or_else(|| Error::Snapshot("snapshot RAM offset alignment overflows".into()))?;
        out.push((*r, offset));
    }
    Ok(out)
}

/// Where each RAM region of `layout` goes in a RAM file of its own: one after the other from its
/// start, as Firecracker's memory files hold them.
fn flat_offsets(layout: &MemoryLayout) -> Result<Vec<(MemoryRegion, u64)>> {
    let mut at = 0u64;
    let mut out = Vec::new();
    for r in layout.of_kind(RegionKind::Ram) {
        let offset = at;
        r.start
            .checked_add(r.size)
            .ok_or_else(|| Error::Snapshot("snapshot RAM region address overflows".into()))?;
        at = at
            .checked_add(r.size)
            .ok_or_else(|| Error::Snapshot("snapshot RAM offsets overflow".into()))?;
        out.push((*r, offset));
    }
    Ok(out)
}

/// Where a snapshot's RAM goes ([`SnapshotOptions::ram`](crate::SnapshotOptions::ram)).
#[derive(Debug, Clone, Copy, Default)]
pub enum SnapshotRam<'a> {
    /// In the snapshot's file, after its state ([`Snapshot::open`]).
    #[default]
    Inline,
    /// In a file of its own, at this path, as a Firecracker snapshot's memory file holds it
    /// ([`Snapshot::open_split`]).
    File(&'a Path),
    /// Nowhere: its caller keeps it, as a memory cell's version holds it, and gives it to the
    /// machines restored ([`Snapshot::open_without_ram`]).
    Kept,
}

/// Encoded, checksummed snapshot state ready to publish to disk, allowing callers to complete
/// RAM/diff/persist work before atomically publishing the state file (review 370 #2191/#2192).
pub(crate) struct Prepared {
    header: [u8; HEADER_LEN],
    all: Vec<u8>,
    regions: Vec<(MemoryRegion, u64)>,
}

impl Prepared {
    pub(crate) fn new(
        machine: &MachineHeader,
        caller_data: &[u8],
        state: &[u8],
        ram: SnapshotRam<'_>,
    ) -> Result<Self> {
        validate_layout(&machine.layout)?;
        let preflight = (caller_data.len() as u64).checked_add(state.len() as u64);
        if preflight.is_none_or(|n| n > MAX_STATE_LEN) {
            return Err(Error::Snapshot(format!(
                "snapshot state exceeds limit of {MAX_STATE_LEN} bytes"
            )));
        }
        let mut enc = Encoder::capped(MAX_STATE_LEN as usize);
        machine.encode_with_caller_data(&mut enc, caller_data);
        enc.raw_tail(state);
        let all = enc.finish_checked()?;
        let (ram_offset, regions) = match ram {
            SnapshotRam::Inline => {
                let at = (HEADER_LEN as u64)
                    .checked_add(all.len() as u64)
                    .and_then(|end| end.checked_next_multiple_of(RAM_ALIGN))
                    .ok_or_else(|| Error::Snapshot("snapshot state length overflows".into()))?;
                (at, ram_offsets(&machine.layout, at)?)
            }
            SnapshotRam::File(_) | SnapshotRam::Kept => (0, flat_offsets(&machine.layout)?),
        };

        let mut header = [0u8; HEADER_LEN];
        header[0..8].copy_from_slice(&MAGIC);
        header[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        header[12..16].copy_from_slice(&0u32.to_le_bytes());
        header[16..24].copy_from_slice(&(all.len() as u64).to_le_bytes());
        header[24..32].copy_from_slice(&ram_offset.to_le_bytes());
        header[32..64].copy_from_slice(&Sha256::digest(&all));
        Ok(Self { header, all, regions })
    }

    pub(crate) fn stage_state_file(&self, path: &Path) -> Result<StagedFile> {
        let anchor = DirAnchor::open(path)?;
        self.stage_state_file_at(anchor)
    }

    pub(crate) fn stage_state_file_at(&self, anchor: DirAnchor) -> Result<StagedFile> {
        StagedFile::create_at_anchor(anchor, 0o400, |file| {
            let mut file = file;
            file.write_all(&self.header)?;
            file.write_all(&self.all)
        })
    }

    pub(crate) fn stage_ram_file_at(
        &self,
        anchor: DirAnchor,
        mem: &GuestMemoryMmap,
    ) -> Result<StagedFile> {
        StagedFile::create_at_anchor(anchor, 0o400, |file| write_ram(file, mem, &self.regions))
    }

    pub(crate) fn stage_inline(&self, path: &Path, mem: &GuestMemoryMmap) -> Result<StagedFile> {
        let anchor = DirAnchor::open(path)?;
        StagedFile::create_at_anchor(anchor, 0o400, |file| {
            let mut file = file;
            file.write_all(&self.header)?;
            file.write_all(&self.all)?;
            write_ram(file, mem, &self.regions)
        })
    }
}

/// Writes guest RAM from `mem` into `file` where `regions` say, and sizes the file to their end.
/// Callers guarantee `mem` has no `Backing::None` holes before writing inline or split RAM
/// (review 367 #2167).
fn write_ram(
    file: &File,
    mem: &GuestMemoryMmap,
    regions: &[(MemoryRegion, u64)],
) -> std::io::Result<()> {
    let end = regions.last().map_or(0, |(r, offset)| offset + r.size);
    file.set_len(end.max(file.metadata()?.len()))?;
    for (region, offset) in regions {
        let region_end = region.start + region.size;
        for mapped in mem.iter() {
            let m_start = mapped.start_addr().0;
            let m_end = m_start.saturating_add(mapped.len());
            let from = region.start.max(m_start);
            let to = region_end.min(m_end);
            if from >= to {
                continue;
            }
            let host = mem.get_host_address(GuestAddress(from)).map_err(std::io::Error::other)?;
            // SAFETY: `from..to` lies within a mapped region of `mem` (no `PROT_NONE` holes),
            // and nothing writes it while a snapshot is taken (every vCPU is stopped, the device
            // thread held off, and `GuestRam`'s read lock is held if backed by `GuestRam`).
            let ram = unsafe { std::slice::from_raw_parts(host, (to - from) as usize) };
            write_sparse(file, ram, *offset + (from - region.start))?;
        }
    }
    Ok(())
}

/// Open directory descriptor + destination basename anchored at staging time so callbacks that
/// change the process working directory cannot misdirect publication, cleanup, or parent-directory
/// sync (review 374 #2255).
pub(crate) struct DirAnchor {
    fd: OwnedFd,
    dev: u64,
    ino: u64,
    dest_name: CString,
    dest: PathBuf,
}

impl DirAnchor {
    pub(crate) fn open(dest: &Path) -> Result<Self> {
        let io = |source| Error::Io { path: dest.to_owned(), source };
        let name = dest
            .file_name()
            .ok_or_else(|| Error::InvalidConfig(format!("{} names no file", dest.display())))?;
        if name == OsStr::new(".") || name == OsStr::new("..") {
            return Err(Error::InvalidConfig(format!("{} names no file", dest.display())));
        }
        let dest_name = CString::new(name.as_bytes()).map_err(|_| {
            Error::InvalidConfig(format!("{} contains an embedded NUL byte", dest.display()))
        })?;
        let parent = match dest.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let parent_c = CString::new(parent.as_os_str().as_bytes()).map_err(|_| {
            Error::InvalidConfig(format!("{} contains an embedded NUL byte", dest.display()))
        })?;
        // SAFETY: `parent_c` is a NUL-terminated path; `O_DIRECTORY | O_CLOEXEC` opens only a
        // directory descriptor owned exclusively by this `OwnedFd`.
        let raw_fd = unsafe {
            libc::open(parent_c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
        };
        if raw_fd < 0 {
            return Err(io(std::io::Error::last_os_error()));
        }
        // SAFETY: `raw_fd >= 0` was freshly returned by `libc::open`.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `fd` is an open directory descriptor and `st` is valid for writes.
        if unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) } != 0 {
            return Err(io(std::io::Error::last_os_error()));
        }
        // SAFETY: `fstat` succeeded and initialized `st`.
        let st = unsafe { st.assume_init() };
        #[allow(
            clippy::unnecessary_cast,
            reason = "st_dev and st_ino widths differ across macOS and Linux targets"
        )]
        let (dev, ino) = (st.st_dev as u64, st.st_ino as u64);
        Ok(Self { fd, dev, ino, dest_name, dest: dest.to_owned() })
    }

    pub(crate) fn same_destination(&self, other: &Self) -> bool {
        (self.dev, self.ino, self.dest_name.as_bytes())
            == (other.dev, other.ino, other.dest_name.as_bytes())
    }

    pub(crate) fn dest_exists(&self) -> std::io::Result<bool> {
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `self.fd` is a valid directory fd and `self.dest_name` is a NUL-terminated name.
        let rc = unsafe {
            libc::fstatat(
                self.fd.as_raw_fd(),
                self.dest_name.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc == 0 {
            Ok(true)
        } else {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOENT) { Ok(false) } else { Err(err) }
        }
    }
}

/// Validates and anchors both destination paths of a two-file snapshot (`Full` split or `Diff`):
/// refuses aliased destinations (review 374 #2256) and refuses pre-existing targets (review 374
/// #2250) before any file or backend mutation occurs.
pub(crate) fn validate_pair_destinations(
    state_path: &Path,
    ram_path: &Path,
) -> Result<(DirAnchor, DirAnchor)> {
    let state_anchor = DirAnchor::open(state_path)?;
    let ram_anchor = DirAnchor::open(ram_path)?;
    if state_anchor.same_destination(&ram_anchor) {
        return Err(Error::Snapshot(format!(
            "snapshot state and RAM destinations alias: {}",
            state_path.display()
        )));
    }
    if state_anchor
        .dest_exists()
        .map_err(|source| Error::Io { path: state_path.to_owned(), source })?
    {
        return Err(Error::Snapshot(format!(
            "snapshot destination already exists: {} (two-file snapshots refuse in-place \
             replacement)",
            state_path.display()
        )));
    }
    if ram_anchor.dest_exists().map_err(|source| Error::Io { path: ram_path.to_owned(), source })? {
        return Err(Error::Snapshot(format!(
            "snapshot RAM destination already exists: {} (two-file snapshots refuse in-place \
             replacement)",
            ram_path.display()
        )));
    }
    Ok((state_anchor, ram_anchor))
}

/// A staged snapshot file created exclusively (`O_CREAT | O_EXCL | O_NOFOLLOW`) inside its
/// anchored parent directory descriptor, synced and chmodded, and automatically unlinked via
/// `unlinkat` on drop if not published (review 371 #2207, review 374 #2254/#2255).
pub(crate) struct StagedFile {
    anchor: DirAnchor,
    temp_name: CString,
    published: bool,
    temp_exists: bool,
}

impl StagedFile {
    fn create_at_anchor(
        anchor: DirAnchor,
        final_mode: u32,
        fill: impl FnOnce(&File) -> std::io::Result<()>,
    ) -> Result<Self> {
        let mut nonce = [0u8; 8];
        crate::sys::getrandom(&mut nonce);
        let temp_name = CString::new(format!(".lmsnap.{:016x}.tmp", u64::from_le_bytes(nonce)))
            .expect("ASCII hex name contains no NUL");
        Self::create_named_at_anchor(anchor, temp_name, final_mode, |file| {
            fill(file).map_err(|e| Error::Io { path: PathBuf::new(), source: e })
        })
        .map(|(staged, ())| staged)
    }

    pub(crate) fn create_with_result<T>(
        anchor: DirAnchor,
        final_mode: u32,
        fill: impl FnOnce(&File) -> std::result::Result<T, String>,
    ) -> Result<(Self, T)> {
        let mut nonce = [0u8; 8];
        crate::sys::getrandom(&mut nonce);
        let temp_name = CString::new(format!(".lmsnap.{:016x}.tmp", u64::from_le_bytes(nonce)))
            .expect("ASCII hex name contains no NUL");
        Self::create_named_at_anchor(anchor, temp_name, final_mode, |file| {
            fill(file).map_err(Error::Snapshot)
        })
    }

    fn create_named_at_anchor<T>(
        anchor: DirAnchor,
        temp_name: CString,
        final_mode: u32,
        fill: impl FnOnce(&File) -> Result<T>,
    ) -> Result<(Self, T)> {
        let dest = anchor.dest.clone();
        // SAFETY: `anchor.fd` is a valid directory fd, `temp_name` is a NUL-terminated basename,
        // and the C variadic mode argument is promoted to `libc::c_uint`.
        let raw_fd = unsafe {
            libc::openat(
                anchor.fd.as_raw_fd(),
                temp_name.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if raw_fd < 0 {
            // Do NOT unlink `temp_name`: we did not create it (e.g. `EEXIST`; review 374 #2254).
            return Err(Error::Io { path: dest, source: std::io::Error::last_os_error() });
        }
        // SAFETY: `raw_fd >= 0` was freshly created by `openat(O_CREAT | O_EXCL)`.
        let file = File::from(unsafe { OwnedFd::from_raw_fd(raw_fd) });
        // Arm drop cleanup ONLY after exclusive creation succeeded.
        let staged = Self { anchor, temp_name, published: false, temp_exists: true };
        let out = fill(&file).map_err(|err| match err {
            Error::Io { path, source } if path.as_os_str().is_empty() => {
                Error::Io { path: dest.clone(), source }
            }
            other => other,
        })?;
        file.sync_data().map_err(|source| Error::Io { path: dest.clone(), source })?;
        // SAFETY: `file` is an open file descriptor owned by this scope.
        if unsafe { libc::fchmod(file.as_raw_fd(), final_mode as libc::mode_t) } != 0 {
            return Err(Error::Io { path: dest, source: std::io::Error::last_os_error() });
        }
        drop(file);
        Ok((staged, out))
    }

    /// Atomically replaces `dest` (for single-file `Inline` / `Kept` snapshots), setting
    /// `*state_published = true` as soon as `renameat` succeeds so a trailing parent-directory
    /// `fsync` error never drops extent versions referenced by the now-visible state file
    /// (review 374 #2252).
    pub(crate) fn publish_replace(mut self, state_published: &mut bool) -> Result<()> {
        let io = |source| Error::Io { path: self.anchor.dest.clone(), source };
        // SAFETY: `self.anchor.fd` is an open directory fd and both names are NUL-terminated.
        if unsafe {
            libc::renameat(
                self.anchor.fd.as_raw_fd(),
                self.temp_name.as_ptr(),
                self.anchor.fd.as_raw_fd(),
                self.anchor.dest_name.as_ptr(),
            )
        } != 0
        {
            return Err(io(std::io::Error::last_os_error()));
        }
        self.published = true;
        self.temp_exists = false;
        *state_published = true;
        self.sync_parent()
    }

    /// Exclusively links `temp_name` to `dest_name` (`linkat` fails with `EEXIST` without
    /// overwriting an existing file; review 374 #2250).
    fn link_exclusive(&mut self) -> Result<()> {
        // SAFETY: `self.anchor.fd` is an open directory fd and both names are NUL-terminated.
        if unsafe {
            libc::linkat(
                self.anchor.fd.as_raw_fd(),
                self.temp_name.as_ptr(),
                self.anchor.fd.as_raw_fd(),
                self.anchor.dest_name.as_ptr(),
                0,
            )
        } != 0
        {
            let source = std::io::Error::last_os_error();
            if source.raw_os_error() == Some(libc::EEXIST) {
                return Err(Error::Snapshot(format!(
                    "snapshot destination already exists: {} (two-file snapshots refuse in-place \
                     replacement)",
                    self.anchor.dest.display()
                )));
            }
            return Err(Error::Io { path: self.anchor.dest.clone(), source });
        }
        self.published = true;
        Ok(())
    }

    /// Rolls back an exclusive link created by [`link_exclusive`](Self::link_exclusive) when the
    /// companion file's exclusive link failed.
    fn rollback_exclusive(&mut self) {
        if self.published {
            // SAFETY: `self.anchor.fd` is an open directory fd and `dest_name` was exclusively
            // created by `link_exclusive` in this operation.
            unsafe {
                libc::unlinkat(self.anchor.fd.as_raw_fd(), self.anchor.dest_name.as_ptr(), 0);
            }
            self.published = false;
        }
    }

    fn unlink_temp(&mut self) {
        if self.temp_exists {
            // SAFETY: `self.anchor.fd` is an open directory fd and `temp_name` was exclusively
            // created by this `StagedFile`.
            unsafe {
                libc::unlinkat(self.anchor.fd.as_raw_fd(), self.temp_name.as_ptr(), 0);
            }
            self.temp_exists = false;
        }
    }

    fn sync_parent(&self) -> Result<()> {
        // SAFETY: `self.anchor.fd` is an open directory descriptor.
        if unsafe { libc::fsync(self.anchor.fd.as_raw_fd()) } != 0 {
            return Err(Error::Io {
                path: self.anchor.dest.clone(),
                source: std::io::Error::last_os_error(),
            });
        }
        Ok(())
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        self.unlink_temp();
    }
}

/// Exclusively publishes a two-file snapshot pair (`ram` + `state`) using `linkat` so neither
/// file can ever overwrite an existing generation: if linking `state` fails after linking `ram`,
/// `ram`'s newly created link is rolled back so no split or orphan pair is left visible. Sets
/// `*state_published = true` as soon as `state` is linked so a trailing directory `fsync` error
/// retains extent versions referenced by the visible state file (review 374 #2250/#2252).
pub(crate) fn publish_pair_exclusive(
    mut ram: StagedFile,
    mut state: StagedFile,
    state_published: &mut bool,
) -> Result<()> {
    ram.link_exclusive()?;
    if let Err(err) = state.link_exclusive() {
        ram.rollback_exclusive();
        return Err(err);
    }
    *state_published = true;
    ram.unlink_temp();
    state.unlink_temp();
    let same_dir = (ram.anchor.dev, ram.anchor.ino) == (state.anchor.dev, state.anchor.ino);
    ram.sync_parent()?;
    if !same_dir {
        state.sync_parent()?;
    }
    Ok(())
}

/// Writes `data` at `offset`, leaving pages of zeroes as holes.
fn write_sparse(file: &File, data: &[u8], offset: u64) -> std::io::Result<()> {
    let zero = |page: &[u8]| {
        let (head, words, tail) = as_words(page);
        head.iter().all(|&b| b == 0)
            && words.iter().all(|&w| w == 0)
            && tail.iter().all(|&b| b == 0)
    };
    let mut run: Option<usize> = None;
    let pages = data.len().div_ceil(PAGE);
    for i in 0..=pages {
        let page = data.get(i * PAGE..((i + 1) * PAGE).min(data.len()));
        let keep = page.is_some_and(|p| !zero(p));
        match (keep, run) {
            (true, None) => run = Some(i),
            (false, Some(start)) => {
                let bytes = &data[start * PAGE..(i * PAGE).min(data.len())];
                file.write_all_at(bytes, offset + (start * PAGE) as u64)?;
                run = None;
            }
            _ => {}
        }
    }
    Ok(())
}

/// `bytes` as unaligned head, aligned `u64`s and tail.
fn as_words(bytes: &[u8]) -> (&[u8], &[u64], &[u8]) {
    // SAFETY: any bit pattern is a valid u64; align_to only reinterprets
    // the aligned middle.
    unsafe { bytes.align_to::<u64>() }
}

/// A snapshot file, opened and checked; restore machines from it with
/// [`Machine::restore_with`](crate::Machine::restore_with), as many as wanted, from
/// any thread. Opening reads and checks its state once; each restore maps
/// its RAM.
pub struct Snapshot {
    path: PathBuf,
    /// The file holding its RAM: the snapshot's own, or its RAM file; none if its caller keeps
    /// it ([`SnapshotRam::Kept`]).
    ram: Option<Arc<File>>,
    machine: MachineHeader,
    /// Each RAM region's offset in its file, in the layout's order.
    ram_offsets: Vec<u64>,
    /// The state after the machine's header, which a restore decodes.
    state: Vec<u8>,
}

impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapshot")
            .field("path", &self.path)
            .field("vcpus", &self.machine.vcpus)
            .field("mem_size", &self.machine.mem_size)
            .finish_non_exhaustive()
    }
}

/// Opens `path` read-only with `O_NONBLOCK` and verifies the open descriptor refers to a regular
/// file (never a FIFO, socket, or device node) so snapshot/RAM opens cannot block indefinitely on
/// nonregular paths or suffer check-then-reopen TOCTOU (review 601 #3807).
fn open_regular_file(path: &Path) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let io = |source| Error::Io { path: path.to_owned(), source };
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(io)?;
    if !file.metadata().map_err(io)?.is_file() {
        return Err(io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "snapshot path is not a regular file",
        )));
    }
    Ok(file)
}

impl Snapshot {
    /// Opens the snapshot at `path` and checks it: its format version, its
    /// state's checksum, and that the file holds all of its RAM. One whose
    /// RAM is in a file of its own is opened with [`open_split`](Self::open_split).
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_parts(path.as_ref(), RamPart::Inline)
    }

    /// Opens the snapshot at `path` whose RAM is in the file `ram`
    /// ([`Machine::snapshot_with`](crate::Machine::snapshot_with)), and checks
    /// them as [`open`](Self::open) does.
    pub fn open_split(path: impl AsRef<Path>, ram: impl AsRef<Path>) -> Result<Self> {
        Self::open_parts(path.as_ref(), RamPart::File(ram.as_ref()))
    }

    /// Opens the snapshot at `path` without its RAM, which its caller keeps ([`SnapshotRam::Kept`])
    /// or has from its RAM file another way, and checks it as [`open`](Self::open) does: machines
    /// are restored from it onto RAM given them (`Machine::restore_with`).
    pub fn open_without_ram(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_parts(path.as_ref(), RamPart::Without)
    }

    fn open_parts(path: &Path, ram_path: RamPart<'_>) -> Result<Self> {
        let io = |source| Error::Io { path: path.to_owned(), source };
        let mut file = open_regular_file(path)?;
        let mut header = [0u8; HEADER_LEN];
        file.read_exact(&mut header).map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                not_a_snapshot(path, "it is shorter than a snapshot's header")
            } else {
                io(e)
            }
        })?;
        if header[..8] != MAGIC {
            return Err(not_a_snapshot(path, "it does not start as a snapshot does"));
        }
        let u64_at = |at: usize| u64::from_le_bytes(header[at..at + 8].try_into().unwrap());
        let version = u32::from_le_bytes(header[8..12].try_into().unwrap());
        if version != FORMAT_VERSION {
            return Err(Error::Snapshot(format!(
                "{} is a snapshot of format version {version}; this libmachine reads version \
                 {FORMAT_VERSION} only (snapshots are never converted: take a new one)",
                path.display()
            )));
        }
        let (state_len, ram_offset) = (u64_at(16), u64_at(24));
        let file_len = file.metadata().map_err(io)?.len();
        let inline = ram_offset != 0;
        let state_end = (HEADER_LEN as u64).checked_add(state_len);
        if state_end.is_none_or(|end| end > file_len || (inline && end > ram_offset)) {
            return Err(not_a_snapshot(path, "its header is damaged"));
        }
        if state_len > MAX_STATE_LEN {
            return Err(not_a_snapshot(
                path,
                &format!(
                    "its state ({state_len} bytes) exceeds the limit of {MAX_STATE_LEN} bytes"
                ),
            ));
        }
        let mut state = vec![0; state_len as usize];
        file.read_exact(&mut state)
            .map_err(|_| not_a_snapshot(path, "it ends inside its state"))?;
        if Sha256::digest(&state)[..] != header[32..64] {
            return Err(not_a_snapshot(path, "its state's checksum does not match"));
        }
        let mut d = Decoder::new(&state);
        let machine = MachineHeader::decode(&mut d)?;
        let machine_len = state.len() - d.remaining();
        let rest = state.split_off(machine_len);
        let (ram, ram_path, regions) = match (inline, ram_path) {
            (true, RamPart::Inline) => (file, path, ram_offsets(&machine.layout, ram_offset)?),
            (false, RamPart::File(ram_path)) => {
                let ram = open_regular_file(ram_path)?;
                (ram, ram_path, flat_offsets(&machine.layout)?)
            }
            (_, RamPart::Without) => {
                return Ok(Self {
                    path: path.to_owned(),
                    ram: None,
                    machine,
                    ram_offsets: Vec::new(),
                    state: rest,
                });
            }
            (false, RamPart::Inline) => {
                return Err(not_a_snapshot(
                    path,
                    "its RAM is in a file of its own (open it with Snapshot::open_split)",
                ));
            }
            (true, RamPart::File(ram_path)) => {
                return Err(not_a_snapshot(
                    path,
                    &format!("its RAM is in its own file, not in {}", ram_path.display()),
                ));
            }
        };
        let ram_len =
            ram.metadata().map_err(|source| Error::Io { path: ram_path.into(), source })?;
        let end = regions.last().map_or(Ok(0), |(r, offset)| {
            offset
                .checked_add(r.size)
                .ok_or_else(|| not_a_snapshot(path, "its RAM region offsets overflow"))
        })?;
        if ram_len.len() < end {
            return Err(not_a_snapshot(
                path,
                &format!(
                    "{} ends at {} bytes, before its RAM's end at {end}",
                    ram_path.display(),
                    ram_len.len()
                ),
            ));
        }
        let page = crate::sys::page_size() as u64;
        if let Some((r, offset)) = regions.iter().find(|(_, offset)| !offset.is_multiple_of(page)) {
            return Err(not_a_snapshot(
                path,
                &format!(
                    "its RAM at {:#x} is at {offset} bytes in {}, which this host's {page}-byte \
                     pages cannot map",
                    r.start,
                    ram_path.display()
                ),
            ));
        }
        let ram_offsets = regions.iter().map(|&(_, offset)| offset).collect();
        Ok(Self {
            path: path.to_owned(),
            ram: Some(Arc::new(ram)),
            machine,
            ram_offsets,
            state: rest,
        })
    }

    /// The file's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The configuration of the machine the snapshot was taken of: its
    /// devices (its balloon, disks, and extent store devices, each on the cell
    /// it had, which a restore may change), and no network. Host-side settings the snapshot does
    /// not record, such as the extent daemon and
    /// [`serial_capture_limit`](MachineConfig::serial_capture_limit), are
    /// the defaults; a restore chooses them.
    pub fn config(&self) -> MachineConfig {
        MachineConfig {
            mem_size: self.machine.mem_size as usize,
            vcpus: self.machine.vcpus,
            network: None,
            serial_capture_limit: MachineConfig::DEFAULT_SERIAL_CAPTURE_LIMIT,
            extent_daemon: None,
            extent_stores: self.machine.extent_stores.iter().map(extent_store).collect(),
            nested_virtualization: false,
            balloon: self.machine.balloon,
            disks: self.machine.disks.clone(),
            pmems: Vec::new(),
        }
    }

    /// Whether the snapshotted machine had a virtio-net card: if true, a restore must supply a
    /// `NetworkConfig` in `MachineConfig::network` (with the target host's egress policy).
    pub fn has_network(&self) -> bool {
        self.machine.network
    }

    /// What the caller kept with the snapshot as it took it
    /// ([`Machine::snapshot_with`](crate::Machine::snapshot_with)): empty if nothing.
    pub fn caller_data(&self) -> &[u8] {
        self.machine.caller_data.as_slice()
    }

    /// The fingerprint of the CPU the guest saw
    /// ([`Machine::cpu_fingerprint`](crate::Machine::cpu_fingerprint)): a
    /// restore needs the same on its host.
    pub fn cpu_fingerprint(&self) -> &str {
        &self.machine.cpu_fingerprint
    }

    /// The guest's memory map when the snapshot was taken.
    pub fn memory_layout(&self) -> &MemoryLayout {
        &self.machine.layout
    }

    /// The file the guest's RAM is in: an error if the snapshot was opened without it, whose
    /// restores are given their RAM.
    pub(crate) fn file(&self) -> Result<&Arc<File>> {
        self.ram.as_ref().ok_or_else(|| {
            Error::Snapshot(format!(
                "{} was opened without its RAM (Snapshot::open_without_ram): restore it onto RAM \
                 of its own (Machine::restore_with)",
                self.path.display()
            ))
        })
    }

    pub(crate) fn ram_offsets(&self) -> &[u64] {
        &self.ram_offsets
    }

    /// Its extent store devices' saved state, in their order.
    pub(crate) fn extent_states(&self) -> &[virtio_extent::persist::State] {
        &self.machine.extent_stores
    }

    /// The state past the machine's header.
    pub(crate) fn state(&self) -> Decoder<'_> {
        Decoder::new(&self.state)
    }

    /// Checks that a machine of `config` is the snapshot's: what a restore
    /// can tell before it builds one (the CPU fingerprint is checked on the
    /// machine it builds). Its devices are the snapshot's but for where they
    /// are on the host: a disk's file, an extent store device's cell.
    pub(crate) fn check(&self, config: &MachineConfig, layout: &MemoryLayout) -> Result<()> {
        let m = &self.machine;
        if config.network.is_some() != m.network {
            return Err(Error::Snapshot(format!(
                "the snapshot's machine {} a network; this one would {}",
                if m.network { "has" } else { "has no" },
                if config.network.is_some() { "have one" } else { "have none" },
            )));
        }
        if config.vcpus != m.vcpus {
            return Err(Error::Snapshot(format!(
                "the snapshot was taken of a machine with {} vCPUs; this one would have {}",
                m.vcpus, config.vcpus
            )));
        }
        if *layout != m.layout {
            return Err(Error::Snapshot(format!(
                "the snapshot's memory map ({} bytes of RAM) differs from this machine's ({} \
                 bytes): {:x?} against {:x?}",
                m.mem_size, config.mem_size, m.layout.regions, layout.regions
            )));
        }
        if config.balloon != m.balloon {
            return Err(Error::Snapshot(format!(
                "the snapshot's machine {} a balloon; this one would {}",
                if m.balloon { "has" } else { "has no" },
                if config.balloon { "have one" } else { "have none" },
            )));
        }
        let unplaced = |disk: &crate::Disk| crate::Disk { path: PathBuf::new(), ..disk.clone() };
        if config.disks.iter().map(unplaced).ne(m.disks.iter().map(unplaced)) {
            return Err(Error::Snapshot(format!(
                "the snapshot's disks are {:?}; this machine's would be {:?} (a restore may move \
                 their files, nothing else)",
                m.disks, config.disks
            )));
        }
        let snapshot: Vec<ExtentStore> = m.extent_stores.iter().map(extent_store).collect();
        let unplaced = |store: &ExtentStore| ExtentStore {
            cell: ExtentCell::Directory(PathBuf::new()),
            stream_port: None,
            ..store.clone()
        };
        if config.extent_stores.iter().map(unplaced).ne(snapshot.iter().map(unplaced)) {
            return Err(Error::Snapshot(format!(
                "the snapshot's extent store devices are {snapshot:?}; this machine's would be \
                 {:?} (a restore may open them on other cells, nothing else)",
                config.extent_stores
            )));
        }
        Ok(())
    }

    /// Checks the fingerprint of the CPU a restored machine shows.
    pub(crate) fn check_cpu(&self, fingerprint: &str) -> Result<()> {
        if fingerprint != self.machine.cpu_fingerprint {
            return Err(Error::Snapshot(format!(
                "the snapshot's guest saw a CPU with fingerprint {}; this host's gives \
                 {fingerprint}",
                self.machine.cpu_fingerprint
            )));
        }
        Ok(())
    }
}

/// Where [`Snapshot::open_parts`] finds a snapshot's RAM.
#[derive(Clone, Copy)]
enum RamPart<'a> {
    /// In its own file.
    Inline,
    /// In a file of its own.
    File(&'a Path),
    /// Nowhere: its restores are given it.
    Without,
}

/// The extent store device a snapshot's `state` is of, on the cell it had.
fn extent_store(state: &virtio_extent::persist::State) -> ExtentStore {
    let config = &state.config;
    ExtentStore {
        id: config.id.clone(),
        tag: config.tag.clone(),
        cell: ExtentCell::from_path_on_host(&config.path_on_host),
        capacity: config.capacity,
        dax_window_size: config.dax_window_size,
        dax_private_max_bytes: config.dax_private_max_bytes,
        cache: match config.cache_type {
            virtio_extent::CacheType::Writeback => ExtentCache::Writeback,
            virtio_extent::CacheType::Unsafe => ExtentCache::Unsafe,
        },
        stream_port: config.stream.as_ref().map(|stream| stream.port),
        disk: config.disk,
    }
}

fn not_a_snapshot(path: &Path, why: &str) -> Error {
    Error::Snapshot(format!("{} is not a usable snapshot: {why}", path.display()))
}
