// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! In-process Linux `F_DISK` differential / shadow-disk fuzzer (boards #17386, #17396).
//!
//! Spawns a real in-process `cladefsd` backed by an S3 server (`FaultProxy` optional) and drives a
//! mock Linux VM peer directly over real `mmap`, `/dev/userfaultfd` (`UFFD_FEATURE_EVENT_REMAP`,
//! `UFFD_FEATURE_WP_HUGETLBFS_SHMEM`, `UFFD_FEATURE_WP_UNPOPULATED`, `UFFDIO_REGISTER`,
//! `UFFDIO_WRITEPROTECT`), `MADV_HUGEPAGE`, atomic `mremap(MREMAP_MAYMOVE | MREMAP_FIXED)`,
//! `PAGEMAP_SCAN`, the doc-4 guest stream, and the direct `F_COMMIT_VQ` split virtqueue.
//!
//! Multiple worker threads concurrently execute randomized unaligned and cross-node (`680 KiB` /
//! `2 MiB`) writes, Go-linker-style unreported `mmap` dirty writes, cold/hot/lookahead/zero reads,
//! `<= 4 MiB` and `> 4 MiB` (`BlockDevice::stage()`) `Ordered` and `Durable` commits, full
//! `PAGEMAP_SCAN` commits, `DISCARD`, online `RESIZE`, and cold-restore / re-attach cycles under
//! aggressive `F_DISK` private-page reclaim budgets (`0`, `1 MiB`, `4 MiB`), S3 fault-proxy
//! latency/5xx windows, and seccomp `fault_injection` stall/`ENOSPC` windows.
//!
//! Oracles:
//! 1. **Live coherence**: every byte read from the live `mmap` window must match the ground-truth
//!    shadow byte array — catching silent zeroing from reclaim, `Entry::Zeros`, THP splits,
//!    `PAGEMAP_SCAN`, or `mremap`.
//! 2. **No unexpected `EPERM` or connection teardown**: `open_maps_refused()` must remain zero and
//!    no valid guest stream, `CommitVq`, or `ServeMemory` session may fail unexpectedly while
//!    commits are staging.
//! 3. **Commit durability & error semantics**: acknowledged `Ordered`/`Durable` commits must
//!    survive cold-restore onto a fresh cold daemon; transient `ENOSPC` must not silently roll
//!    back acknowledged writes.

#![cfg(target_os = "linux")]
#![deny(clippy::undocumented_unsafe_blocks)]

use bucket_cell::fault_proxy::{FaultProxy, Mode};
use bucket_cell::faults::Failing;
use bucket_cell::s3_server::{BUCKET, S3Server};
use cladefs::cladefsd::Daemon;
use cladefs::cladefsd::control::proto::cladefsd_client::CladefsdClient;
use cladefs::cladefsd::control::proto::{
    CellKind, CreateCellRequest, FsyncLevel, ResizeCellRequest, StatCellRequest, SyncCellRequest,
    VerifyDiskDaxRequest, VerifyDiskDaxResponse,
};
use cladefs::cladefsd::control::{ServedMemory, connect};
use cladefs::cladefsd::disk::DiskConfig;
use cladefs::cladefsd::governor::DiskHeadroom;
use cladefs::cladefsd::memory_backend::{Budget, Limits, fuzz_hooks};
use cladefs::extent_requests::protocol as doc4;
use cladefs::memory_backend::{Entry, FrameError, FromVmm, GuestRegion, ToVmm, recv, send};
use cladefs::pages::page_size;
use cladefs::{CellClient, CellId, Errno};
use cladefs_core::open_cell::open_maps_refused;
use fault_injection::syscalls::{Injector, Rule};
use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::net::Shutdown;
use std::ops::Range;
use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::time::{Duration, Instant};
use tonic::transport::Channel;

/// `BlockDevice` node span (`680 KiB = 170 * 4 KiB`), intentionally non-2 MiB-aligned so writes
/// and reads stress cross-node and cross-THP boundaries just like board #17386.
const NODE_BYTES: u64 = 680 << 10;

/// 2 MiB THP boundary.
const THP_BYTES: u64 = 2 << 20;

/// Guest RAM region size (Region 0) used for the `F_COMMIT_VQ` split virtqueue rings and buffers.
const GUEST_RAM_SIZE: usize = 2 << 20;
const GUEST_RAM_GPA: u64 = 0;

/// PMEM DAX window reservation size (Region 1): 24 MiB (~36 `BlockDevice` nodes, 12 THP folios).
const WINDOW_LEN: u64 = 24 << 20;
/// Initial logical disk size: 12 MiB (non-multiple of `NODE_BYTES`, leaving a partial tail node).
const INITIAL_DISK_SIZE: u64 = 12 << 20;

/// The seed of a run given none.
const DEFAULT_SEED: u64 = 0x5eed_f015_1738_6001;

/// `F_COMMIT_VQ` ring size and guest-physical addresses inside Region 0.
const VQ_SIZE: u16 = doc4::VIRTIO_EXTENT_COMMIT_VQ_SIZE;
const VQ_DESC_GPA: u64 = 0x0000;
const VQ_AVAIL_GPA: u64 = 0x1000;
const VQ_USED_GPA: u64 = 0x2000;
const VQ_OUT_GPA: u64 = 0x4000;
const VQ_RESP_GPA: u64 = 0x1_8000;

const VIRTQ_DESC_F_NEXT: u16 = 1;
const VIRTQ_DESC_F_WRITE: u16 = 2;

const STREAM_TOKEN: [u8; doc4::STREAM_TOKEN_LEN] = *b"fdisk-shadow-key";
const DEVICE_ID: &str = "disk";

// ============================================================================
// Deterministic PRNG
// ============================================================================

#[derive(Clone, Debug)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9e37_79b9_7f4a_7c15)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, start: u64, end: u64) -> u64 {
        debug_assert!(start < end);
        start + (self.next_u64() % (end - start))
    }

    fn usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }

    fn chance(&mut self, num: u64, den: u64) -> bool {
        (self.next_u64() % den) < num
    }

    fn fill_bytes(&mut self, buf: &mut [u8]) {
        let mut chunks = buf.chunks_exact_mut(8);
        for chunk in &mut chunks {
            chunk.copy_from_slice(&self.next_u64().to_le_bytes());
        }
        let rem = chunks.into_remainder();
        if !rem.is_empty() {
            let tail = self.next_u64().to_le_bytes();
            rem.copy_from_slice(&tail[..rem.len()]);
        }
    }
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| {
            let s = v.trim();
            if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
                u64::from_str_radix(hex, 16).ok()
            } else {
                s.parse::<u64>().ok()
            }
        })
        .unwrap_or(default)
}

// ============================================================================
// Linux /dev/userfaultfd + Firecracker-exact atomic mremap/THP VMA applicator
// ============================================================================

const UFFD_API: u64 = 0xaa;
// Linux `include/uapi/linux/userfaultfd.h`:
//   UFFD_FEATURE_PAGEFAULT_FLAG_WP   = 1 << 0
//   UFFD_FEATURE_EVENT_FORK          = 1 << 1
//   UFFD_FEATURE_EVENT_REMAP         = 1 << 2
//   UFFD_FEATURE_EVENT_REMOVE        = 1 << 3
//   UFFD_FEATURE_WP_HUGETLBFS_SHMEM  = 1 << 12
//   UFFD_FEATURE_WP_UNPOPULATED      = 1 << 13
const UFFD_FEATURE_EVENT_REMAP: u64 = 1 << 2;
const UFFD_FEATURE_WP_HUGETLBFS_SHMEM: u64 = 1 << 12;
const UFFD_FEATURE_WP_UNPOPULATED: u64 = 1 << 13;

const UFFDIO_REGISTER_MODE_MISSING: u64 = 1 << 0;
const UFFDIO_REGISTER_MODE_WP: u64 = 1 << 1;
const UFFDIO_REGISTER_MODE_MINOR: u64 = 1 << 2;

const fn uffd_ioc(dir: u64, nr: u64, size: usize) -> u64 {
    (dir << 30) | ((size as u64) << 16) | (0xaa << 8) | nr
}
const USERFAULTFD_IOC_NEW: u64 = uffd_ioc(0, 0x00, 0);
const UFFDIO_API: u64 = uffd_ioc(3, 0x3f, size_of::<UffdioApi>());
const UFFDIO_REGISTER: u64 = uffd_ioc(3, 0x00, size_of::<UffdioRegister>());

#[repr(C)]
struct UffdioApi {
    api: u64,
    features: u64,
    ioctls: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UffdioRange {
    start: u64,
    len: u64,
}

#[repr(C)]
struct UffdioRegister {
    range: UffdioRange,
    mode: u64,
    ioctls: u64,
}

fn create_linux_uffd() -> io::Result<OwnedFd> {
    let dev = OpenOptions::new().read(true).write(true).open("/dev/userfaultfd")?;
    let flags = libc::O_CLOEXEC | libc::O_NONBLOCK;
    // SAFETY: `USERFAULTFD_IOC_NEW` creates a fresh userfaultfd descriptor owned by this process.
    let raw = unsafe { libc::ioctl(dev.as_raw_fd(), USERFAULTFD_IOC_NEW as _, flags) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a valid newly created fd owned exclusively here.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let required =
        UFFD_FEATURE_EVENT_REMAP | UFFD_FEATURE_WP_HUGETLBFS_SHMEM | UFFD_FEATURE_WP_UNPOPULATED;
    let mut api = UffdioApi { api: UFFD_API, features: required, ioctls: 0 };
    // SAFETY: `api` matches the kernel's `struct uffdio_api` ABI for `UFFDIO_API`.
    if unsafe { libc::ioctl(fd.as_raw_fd(), UFFDIO_API as _, &mut api) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if api.features & required != required {
        return Err(io::Error::other(format!(
            "userfaultfd missing required features: got {:#x}, need {:#x}",
            api.features, required
        )));
    }
    Ok(fd)
}

fn uffd_register(uffd: RawFd, addr: u64, len: usize, mode: u64) -> io::Result<()> {
    let mut reg =
        UffdioRegister { range: UffdioRange { start: addr, len: len as u64 }, mode, ioctls: 0 };
    // SAFETY: `reg` matches the kernel's `struct uffdio_register` ABI for `UFFDIO_REGISTER`.
    if unsafe { libc::ioctl(uffd, UFFDIO_REGISTER as _, &mut reg) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A reserved anonymous virtual-address region owned by the mock VM peer.
struct MappedRegion {
    base: u64,
    size: usize,
    guest_memory: bool,
}

impl MappedRegion {
    fn reserve(size: usize, guest_memory: bool) -> io::Result<Self> {
        // SAFETY: Reserves a fresh private `PROT_NONE` virtual address range owned by this struct.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { base: ptr as u64, size, guest_memory })
    }
}

impl Drop for MappedRegion {
    fn drop(&mut self) {
        // SAFETY: `self.base..self.base + self.size` was reserved by `MappedRegion::reserve` and
        // is only dropped after the memory backend and all worker threads have stopped.
        let rc = unsafe { libc::munmap(self.base as *mut libc::c_void, self.size) };
        debug_assert_eq!(rc, 0, "munmap region failed: {}", io::Error::last_os_error());
    }
}

fn trace_enabled() -> bool {
    std::env::var_os("CLADEFS_FDISK_TRACE").is_some_and(|v| v != "0" && !v.is_empty())
}

fn describe_vma_and_pagemap(addr: u64) -> String {
    let mut out = String::new();
    if let Ok(maps) = std::fs::read_to_string("/proc/self/maps") {
        for line in maps.lines() {
            let Some(range) = line.split_whitespace().next() else { continue };
            let Some((s, e)) = range.split_once('-') else { continue };
            let (Ok(start), Ok(end)) = (u64::from_str_radix(s, 16), u64::from_str_radix(e, 16))
            else {
                continue;
            };
            if addr >= start && addr < end {
                out.push_str(&format!("vma=[{line}]"));
                break;
            }
        }
    }
    if let Ok(pm) = File::open("/proc/self/pagemap") {
        use std::os::unix::fs::FileExt as _;
        let mut raw = [0u8; 8];
        let off = (addr / page_size()) * 8;
        if pm.read_exact_at(&mut raw, off).is_ok() {
            let e = u64::from_ne_bytes(raw);
            out.push_str(&format!(
                " pagemap={e:#018x} (present={} swap={} file={} wp={} excl={})",
                (e >> 63) & 1,
                (e >> 62) & 1,
                (e >> 61) & 1,
                (e >> 57) & 1,
                (e >> 56) & 1,
            ));
        }
    }
    out
}

/// Applies `ToVmm::Map` entries identically to Firecracker's Linux `memory_backend::apply`.
fn apply_entries(
    uffd: RawFd,
    region: &MappedRegion,
    entries: &[Entry],
    fds: &[File],
    atomic: bool,
) -> Result<(), String> {
    if !region.guest_memory && trace_enabled() {
        eprintln!(
            "[TRACE] ToVmm::Map atomic={atomic} pmem_base={:#x} entries={entries:?}",
            region.base
        );
    }
    let ps = page_size();
    for entry in entries {
        let (offset, len) = match *entry {
            Entry::File { offset, len, .. }
            | Entry::Zeros { offset, len }
            | Entry::None { offset, len }
            | Entry::Lazy { offset, len } => (offset, len),
        };
        if !offset.is_multiple_of(ps)
            || !len.is_multiple_of(ps)
            || len == 0
            || offset.checked_add(len).is_none_or(|end| end > region.size as u64)
        {
            return Err(format!("invalid map entry {entry:?} for region size {:#x}", region.size));
        }
        let addr = region.base + offset;
        let len_usize = usize::try_from(len).map_err(|_| "entry len overflow".to_owned())?;
        let (fd, file_offset, flags) = match *entry {
            Entry::File { fd, file_offset, .. } => {
                let f = fds.get(fd).ok_or_else(|| format!("bad fd index {fd}"))?;
                if !file_offset.is_multiple_of(ps) {
                    return Err(format!("unaligned file_offset {file_offset:#x}"));
                }
                (f.as_raw_fd(), file_offset, libc::MAP_PRIVATE)
            }
            Entry::Zeros { .. } | Entry::None { .. } | Entry::Lazy { .. } => {
                (-1, 0, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS)
            }
        };
        let file_offset = libc::off_t::try_from(file_offset)
            .map_err(|_| format!("file_offset overflow: {file_offset:#x}"))?;
        let wp = if region.guest_memory { 0 } else { UFFDIO_REGISTER_MODE_WP };
        let mode = match entry {
            Entry::File { .. } => {
                Some(UFFDIO_REGISTER_MODE_MISSING | UFFDIO_REGISTER_MODE_MINOR | wp)
            }
            Entry::Lazy { .. } => Some(UFFDIO_REGISTER_MODE_MISSING | wp),
            Entry::Zeros { .. } | Entry::None { .. } => None,
        };
        if atomic {
            if let Some(mode) = mode {
                apply_atomic_uffd(uffd, addr, len_usize, fd, file_offset, flags, mode)?;
                continue;
            }
            let prot = if matches!(entry, Entry::None { .. }) {
                libc::PROT_NONE
            } else {
                libc::PROT_READ | libc::PROT_WRITE
            };
            // SAFETY: Replaces a sub-range of `region`'s own reservation atomically under one
            // `mmap_write_lock`.
            let mapped = unsafe {
                libc::mmap(
                    addr as *mut libc::c_void,
                    len_usize,
                    prot,
                    flags | libc::MAP_FIXED | libc::MAP_NORESERVE,
                    fd,
                    file_offset,
                )
            };
            if mapped == libc::MAP_FAILED {
                return Err(format!("atomic mmap({entry:?}): {}", io::Error::last_os_error()));
            }
            if matches!(entry, Entry::Zeros { .. }) {
                // SAFETY: `addr..addr + len_usize` was just mapped above; best-effort THP hint.
                unsafe {
                    libc::madvise(addr as *mut libc::c_void, len_usize, libc::MADV_HUGEPAGE);
                }
            }
            continue;
        }
        // Handshake path (`atomic == false`): PROT_NONE -> UFFDIO_REGISTER -> mprotect(RW).
        // SAFETY: Replaces a sub-range of `region`'s own reservation during handshake before
        // workers access it.
        let mapped = unsafe {
            libc::mmap(
                addr as *mut libc::c_void,
                len_usize,
                libc::PROT_NONE,
                flags | libc::MAP_FIXED | libc::MAP_NORESERVE,
                fd,
                file_offset,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(format!("handshake mmap({entry:?}): {}", io::Error::last_os_error()));
        }
        if matches!(entry, Entry::None { .. }) {
            continue;
        }
        if let Some(mode) = mode {
            uffd_register(uffd, addr, len_usize, mode)
                .map_err(|err| format!("handshake uffd_register({entry:?}): {err}"))?;
        }
        // SAFETY: Opens the range just mapped and registered above.
        if unsafe {
            libc::mprotect(addr as *mut libc::c_void, len_usize, libc::PROT_READ | libc::PROT_WRITE)
        } != 0
        {
            return Err(format!("handshake mprotect({entry:?}): {}", io::Error::last_os_error()));
        }
        if matches!(entry, Entry::Zeros { .. }) {
            // SAFETY: `addr..addr + len_usize` was just mapped and opened above.
            unsafe {
                libc::madvise(addr as *mut libc::c_void, len_usize, libc::MADV_HUGEPAGE);
            }
        }
    }
    Ok(())
}

fn apply_atomic_uffd(
    uffd: RawFd,
    addr: u64,
    len: usize,
    fd: RawFd,
    file_offset: libc::off_t,
    flags: libc::c_int,
    mode: u64,
) -> Result<(), String> {
    // SAFETY: Maps a private staging range at a kernel-chosen address unreachable by any worker.
    let tmp = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            flags | libc::MAP_NORESERVE,
            fd,
            file_offset,
        )
    };
    if tmp == libc::MAP_FAILED {
        return Err(format!("staging mmap: {}", io::Error::last_os_error()));
    }
    if let Err(err) = uffd_register(uffd, tmp as u64, len, mode) {
        // SAFETY: `tmp` was just mapped with length `len`.
        unsafe { libc::munmap(tmp, len) };
        return Err(format!("staging uffd_register: {err}"));
    }
    // SAFETY: `tmp` is a private registered VMA of `len` bytes; `addr` lies inside our region's
    // reservation. `MREMAP_MAYMOVE | MREMAP_FIXED` atomically swaps it over `[addr, addr + len)`
    // while preserving `vm_userfaultfd_ctx` under `UFFD_FEATURE_EVENT_REMAP`.
    let moved = unsafe {
        libc::mremap(
            tmp,
            len,
            len,
            libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED,
            addr as *mut libc::c_void,
        )
    };
    if moved == libc::MAP_FAILED {
        let err = io::Error::last_os_error();
        // SAFETY: `mremap` failed, so `tmp` is still mapped at its staging address.
        unsafe { libc::munmap(tmp, len) };
        return Err(format!("atomic mremap({addr:#x}, {len:#x}): {err}"));
    }
    Ok(())
}

// ============================================================================
// Mock VM Peer (MemoryBackend handshake/reader + CommitVq + GuestStream)
// ============================================================================

#[derive(Debug)]
enum VqReply {
    Attached { id: u64 },
    Refused { id: u64, error: String },
    State { id: u64, next_avail: u16, next_used: u16 },
}

struct MockVmPeer {
    /// Kept alive until after `ServedMemory::join_result()` completes so `cladefsd` never accesses
    /// unmapped addresses.
    ram: MappedRegion,
    pmem: MappedRegion,
    _uffd: OwnedFd,
    writer: Arc<Mutex<UnixStream>>,
    vq_replies: Mutex<mpsc::Receiver<VqReply>>,
    next_vq_id: AtomicU64,
    closing: Arc<AtomicBool>,
    backend_error: Arc<Mutex<Option<String>>>,
    reader_thread: Option<std::thread::JoinHandle<()>>,
    maps_applied: Arc<AtomicU64>,
}

impl MockVmPeer {
    fn connect(
        mem_socket: &Path,
        pmem_size: u64,
        injector: Option<Arc<Injector>>,
    ) -> Result<Self, String> {
        let ps = page_size() as usize;
        let ram = MappedRegion::reserve(GUEST_RAM_SIZE, true)
            .map_err(|err| format!("reserve guest RAM: {err}"))?;
        let pmem = MappedRegion::reserve(pmem_size as usize, false)
            .map_err(|err| format!("reserve pmem window: {err}"))?;
        let uffd = create_linux_uffd().map_err(|err| format!("create /dev/userfaultfd: {err}"))?;
        let stream =
            UnixStream::connect(mem_socket).map_err(|err| format!("connect mem socket: {err}"))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .map_err(|err| format!("set read timeout: {err}"))?;
        let regions_wire = vec![
            GuestRegion {
                base_host_virt_addr: ram.base,
                size: ram.size,
                offset: 0,
                page_size: ps,
                pmem_id: None,
                guest_phys_addr: Some(GUEST_RAM_GPA),
            },
            GuestRegion {
                base_host_virt_addr: pmem.base,
                size: pmem.size,
                offset: ram.size as u64,
                page_size: ps,
                pmem_id: Some(DEVICE_ID.to_owned()),
                guest_phys_addr: None,
            },
        ];
        send(&stream, &FromVmm::Handshake { regions: regions_wire }, &[uffd.as_raw_fd()])
            .map_err(|err| format!("send Handshake: {err}"))?;

        let region_descs = [(ram.base, ram.size, true), (pmem.base, pmem.size, false)];
        let maps_applied = Arc::new(AtomicU64::new(0));
        // Process initial handshake maps synchronously until `ToVmm::Ready`.
        loop {
            let (msg, fds) =
                recv::<ToVmm>(&stream).map_err(|err| format!("handshake recv: {err}"))?;
            match msg {
                ToVmm::Map { id, region, entries } => {
                    let (base, size, guest_memory) =
                        *region_descs.get(region).ok_or_else(|| format!("bad region {region}"))?;
                    let view = MappedRegion { base, size, guest_memory };
                    let res = apply_entries(uffd.as_raw_fd(), &view, &entries, &fds, false);
                    std::mem::forget(view); // Borrowing `ram`/`pmem` owned above.
                    let reply = match res {
                        Ok(()) => {
                            maps_applied.fetch_add(1, Ordering::Relaxed);
                            FromVmm::Mapped { id }
                        }
                        Err(error) => FromVmm::MapRefused { id, error },
                    };
                    send(&stream, &reply, &[]).map_err(|err| format!("send Mapped: {err}"))?;
                }
                ToVmm::Ready => break,
                other => return Err(format!("unexpected handshake message: {other:?}")),
            }
        }

        let writer =
            Arc::new(Mutex::new(stream.try_clone().map_err(|err| format!("clone stream: {err}"))?));
        let (vq_tx, vq_rx) = mpsc::channel();
        let closing = Arc::new(AtomicBool::new(false));
        let backend_error = Arc::new(Mutex::new(None));

        let reader_writer = Arc::clone(&writer);
        let reader_closing = Arc::clone(&closing);
        let reader_err = Arc::clone(&backend_error);
        let reader_maps = Arc::clone(&maps_applied);
        let uffd_raw = uffd.as_raw_fd();
        let reader_thread = std::thread::Builder::new()
            .name("mock-vm-reader".into())
            .spawn(move || {
                if let Some(inj) = injector {
                    inj.exempt();
                }
                // No read timeout during steady-state operation: the thread blocks waiting for
                // `ToVmm::Map` / `CommitQueue*` until shutdown.
                let _ = stream.set_read_timeout(None);
                loop {
                    match recv::<ToVmm>(&stream) {
                        Ok((ToVmm::Map { id, region, entries }, fds)) => {
                            let res = match region_descs.get(region) {
                                Some(&(base, size, guest_memory)) => {
                                    let view = MappedRegion { base, size, guest_memory };
                                    let r = apply_entries(uffd_raw, &view, &entries, &fds, true);
                                    std::mem::forget(view);
                                    r
                                }
                                None => Err(format!("unknown region {region}")),
                            };
                            let reply = match res {
                                Ok(()) => {
                                    reader_maps.fetch_add(1, Ordering::Relaxed);
                                    FromVmm::Mapped { id }
                                }
                                Err(error) => {
                                    let mut slot = reader_err.lock().unwrap();
                                    if slot.is_none() {
                                        *slot = Some(format!("MapRefused({id}): {error}"));
                                    }
                                    FromVmm::MapRefused { id, error }
                                }
                            };
                            if let Err(err) = send(&reader_writer.lock().unwrap(), &reply, &[]) {
                                if !reader_closing.load(Ordering::Acquire) {
                                    let mut slot = reader_err.lock().unwrap();
                                    if slot.is_none() {
                                        *slot = Some(format!("send Mapped reply failed: {err}"));
                                    }
                                }
                                break;
                            }
                        }
                        Ok((ToVmm::CommitQueueAttached { id }, _)) => {
                            // Receiver dropped during shutdown is expected.
                            let _ = vq_tx.send(VqReply::Attached { id });
                        }
                        Ok((ToVmm::CommitQueueRefused { id, error }, _)) => {
                            // Receiver dropped during shutdown is expected.
                            let _ = vq_tx.send(VqReply::Refused { id, error });
                        }
                        Ok((ToVmm::CommitQueueState { id, next_avail, next_used, .. }, _)) => {
                            // Receiver dropped during shutdown is expected.
                            let _ = vq_tx.send(VqReply::State { id, next_avail, next_used });
                        }
                        Ok((other, _)) => {
                            let mut slot = reader_err.lock().unwrap();
                            if slot.is_none() {
                                *slot = Some(format!("unexpected ToVmm message: {other:?}"));
                            }
                            break;
                        }
                        Err(FrameError::Gone) if reader_closing.load(Ordering::Acquire) => break,
                        Err(err) => {
                            if !reader_closing.load(Ordering::Acquire) {
                                let mut slot = reader_err.lock().unwrap();
                                if slot.is_none() {
                                    *slot = Some(format!("memory backend disconnected: {err}"));
                                }
                            }
                            break;
                        }
                    }
                }
            })
            .map_err(|err| format!("spawn mock-vm-reader: {err}"))?;

        Ok(Self {
            ram,
            pmem,
            _uffd: uffd,
            writer,
            vq_replies: Mutex::new(vq_rx),
            next_vq_id: AtomicU64::new(1),
            closing,
            backend_error,
            reader_thread: Some(reader_thread),
            maps_applied,
        })
    }

    fn pmem_base(&self) -> usize {
        self.pmem.base as usize
    }

    fn ram_base(&self) -> usize {
        self.ram.base as usize
    }

    fn check_healthy(&self) -> Result<(), String> {
        if let Some(err) = self.backend_error.lock().unwrap().as_ref() {
            return Err(err.clone());
        }
        Ok(())
    }

    fn attach_commit_vq(&self) -> Result<CommitVq, String> {
        // Pre-fault the guest RAM pages backing the virtqueue rings and buffers.
        // SAFETY: `self.ram` covers `0..GUEST_RAM_SIZE`; `0..0x20000` lies well within it and
        // faults in zero anonymous pages via the live `ServeMemory` handler.
        unsafe {
            let ptr = self.ram.base as *mut u8;
            for off in (0..0x2_0000usize).step_by(page_size() as usize) {
                ptr.add(off).write_volatile(0);
            }
        }
        let make_efd = || -> Result<OwnedFd, String> {
            // SAFETY: Allocates a fresh non-blocking cloexec eventfd owned here.
            let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
            if fd < 0 {
                return Err(format!("eventfd: {}", io::Error::last_os_error()));
            }
            // SAFETY: Freshly created fd owned here.
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        };
        let kick_fd = make_efd()?;
        let call_fd = make_efd()?;
        let id = self.next_vq_id.fetch_add(1, Ordering::Relaxed);
        let rx = self.vq_replies.lock().unwrap();
        send(
            &self.writer.lock().unwrap(),
            &FromVmm::AttachCommitQueue {
                id,
                device: DEVICE_ID.to_owned(),
                size: VQ_SIZE,
                desc_table: VQ_DESC_GPA,
                avail_ring: VQ_AVAIL_GPA,
                used_ring: VQ_USED_GPA,
                next_avail: 0,
                next_used: 0,
            },
            &[kick_fd.as_raw_fd(), call_fd.as_raw_fd()],
        )
        .map_err(|err| format!("send AttachCommitQueue: {err}"))?;
        match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(VqReply::Attached { id: got }) if got == id => Ok(CommitVq {
                ram_base: self.ram_base(),
                kick_fd,
                call_fd,
                next_avail: 0,
                next_used: 0,
            }),
            Ok(VqReply::Refused { id: got, error }) if got == id => {
                Err(format!("AttachCommitQueue refused: {error}"))
            }
            Ok(other) => Err(format!("unexpected AttachCommitQueue reply: {other:?}")),
            Err(err) => Err(format!("AttachCommitQueue timed out: {err}")),
        }
    }

    fn sync_commit_vq(&self, expected_avail: u16, expected_used: u16) -> Result<(), String> {
        let id = self.next_vq_id.fetch_add(1, Ordering::Relaxed);
        let rx = self.vq_replies.lock().unwrap();
        send(
            &self.writer.lock().unwrap(),
            &FromVmm::SyncCommitQueue { id, device: DEVICE_ID.to_owned() },
            &[],
        )
        .map_err(|err| format!("send SyncCommitQueue: {err}"))?;
        match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(VqReply::State { id: got, next_avail, next_used }) if got == id => {
                if next_avail != expected_avail || next_used != expected_used {
                    return Err(format!(
                        "SyncCommitQueue ring mismatch: got ({next_avail}, {next_used}), \
                         expected ({expected_avail}, {expected_used})"
                    ));
                }
                Ok(())
            }
            Ok(VqReply::Refused { id: got, error }) if got == id => {
                Err(format!("SyncCommitQueue refused: {error}"))
            }
            Ok(other) => Err(format!("unexpected SyncCommitQueue reply: {other:?}")),
            Err(err) => Err(format!("SyncCommitQueue timed out: {err}")),
        }
    }

    fn detach_commit_vq(&self, expected_avail: u16, expected_used: u16) -> Result<(), String> {
        let id = self.next_vq_id.fetch_add(1, Ordering::Relaxed);
        let rx = self.vq_replies.lock().unwrap();
        send(
            &self.writer.lock().unwrap(),
            &FromVmm::DetachCommitQueue { id, device: DEVICE_ID.to_owned() },
            &[],
        )
        .map_err(|err| format!("send DetachCommitQueue: {err}"))?;
        match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(VqReply::State { id: got, next_avail, next_used }) if got == id => {
                if next_avail != expected_avail || next_used != expected_used {
                    return Err(format!(
                        "DetachCommitQueue ring mismatch: got ({next_avail}, {next_used}), \
                         expected ({expected_avail}, {expected_used})"
                    ));
                }
                Ok(())
            }
            Ok(VqReply::Refused { id: got, error }) if got == id => {
                Err(format!("DetachCommitQueue refused: {error}"))
            }
            Ok(other) => Err(format!("unexpected DetachCommitQueue reply: {other:?}")),
            Err(err) => Err(format!("DetachCommitQueue timed out: {err}")),
        }
    }

    /// Cleanly disconnects the memory backend socket and joins the reader thread, returning a
    /// `MappingGuard` that keeps `ram` and `pmem` mapped until `ServedMemory::join_result()`
    /// finishes.
    fn disconnect(mut self) -> (Result<(), String>, MappingGuard) {
        self.closing.store(true, Ordering::Release);
        // Socket may already be half-closed if the backend errored.
        let _ = self.writer.lock().unwrap().shutdown(Shutdown::Both);
        if let Some(handle) = self.reader_thread.take() {
            handle.join().expect("mock-vm-reader panicked");
        }
        let err = self.backend_error.lock().unwrap().take();
        let res = match err {
            Some(e) => Err(e),
            None => Ok(()),
        };
        let guard = MappingGuard { _ram: self.ram, _pmem: self.pmem, _uffd: self._uffd };
        (res, guard)
    }
}

/// Holds the VM's `mmap` regions and `uffd` open until `ServedMemory` exits.
struct MappingGuard {
    _ram: MappedRegion,
    _pmem: MappedRegion,
    _uffd: OwnedFd,
}

// ============================================================================
// Direct F_COMMIT_VQ Split Virtqueue Driver
// ============================================================================

struct CommitVq {
    ram_base: usize,
    kick_fd: OwnedFd,
    call_fd: OwnedFd,
    next_avail: u16,
    next_used: u16,
}

impl CommitVq {
    fn write_ram(&self, gpa: u64, bytes: &[u8]) {
        debug_assert!((gpa as usize) + bytes.len() <= GUEST_RAM_SIZE);
        // SAFETY: `ram_base` points to the live `GUEST_RAM_SIZE` mapping owned by `MockVmPeer`
        // (which outlives `CommitVq`), and `CommitVq` is accessed under exclusive `&mut self`.
        unsafe {
            let dst = (self.ram_base + gpa as usize) as *mut u8;
            for (i, &b) in bytes.iter().enumerate() {
                dst.add(i).write_volatile(b);
            }
        }
    }

    fn read_ram_u16(&self, gpa: u64) -> u16 {
        let mut buf = [0u8; 2];
        // SAFETY: `gpa..gpa + 2` lies inside `GUEST_RAM_SIZE` of the live `MockVmPeer`.
        unsafe {
            let src = (self.ram_base + gpa as usize) as *const u8;
            for (i, slot) in buf.iter_mut().enumerate() {
                *slot = src.add(i).read_volatile();
            }
        }
        u16::from_le_bytes(buf)
    }

    fn read_ram_u32(&self, gpa: u64) -> u32 {
        let mut buf = [0u8; 4];
        // SAFETY: `gpa..gpa + 4` lies inside `GUEST_RAM_SIZE` of the live `MockVmPeer`.
        unsafe {
            let src = (self.ram_base + gpa as usize) as *const u8;
            for (i, slot) in buf.iter_mut().enumerate() {
                *slot = src.add(i).read_volatile();
            }
        }
        u32::from_le_bytes(buf)
    }

    fn write_desc(&self, idx: u16, addr: u64, len: u32, flags: u16, next: u16) {
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&addr.to_le_bytes());
        raw[8..12].copy_from_slice(&len.to_le_bytes());
        raw[12..14].copy_from_slice(&flags.to_le_bytes());
        raw[14..16].copy_from_slice(&next.to_le_bytes());
        self.write_ram(VQ_DESC_GPA + u64::from(idx) * 16, &raw);
    }

    /// Submits a `COMMIT_DIRTY` request over the direct `F_COMMIT_VQ` split virtqueue, optionally
    /// splitting the OUT payload across multiple chained descriptors (`split_pieces >= 1`).
    fn commit_dirty(&mut self, runs: &[Range<u64>], split_pieces: usize) -> Result<(), Errno> {
        let max_runs = doc4::MAX_COMMIT_DIRTY_DATA / 16;
        assert!(runs.len() <= max_runs, "too many dirty runs for one VQ request: {}", runs.len());
        let mut payload = Vec::with_capacity(8 + runs.len() * 16);
        payload.extend_from_slice(&doc4::VIRTIO_EXTENT_COMMIT_DIRTY.to_le_bytes());
        payload.extend_from_slice(&(runs.len() as u32).to_le_bytes());
        for r in runs {
            payload.extend_from_slice(&r.start.to_le_bytes());
            payload.extend_from_slice(&(r.end - r.start).to_le_bytes());
        }
        self.write_ram(VQ_OUT_GPA, &payload);
        // Poison response slot with a sentinel so we know `cladefsd` actually wrote it.
        self.write_ram(VQ_RESP_GPA, &0xdead_beefu32.to_le_bytes());

        let pieces = split_pieces.clamp(1, 4).min(payload.len().max(1));
        let head = self.next_avail % VQ_SIZE;
        let mut cur_desc = head;
        let mut off = 0usize;
        for p in 0..pieces {
            let chunk_len = if p + 1 == pieces {
                payload.len() - off
            } else {
                ((payload.len() - off) / (pieces - p)).max(1)
            };
            let next_desc = (cur_desc + 1) % VQ_SIZE;
            self.write_desc(
                cur_desc,
                VQ_OUT_GPA + off as u64,
                chunk_len as u32,
                VIRTQ_DESC_F_NEXT,
                next_desc,
            );
            off += chunk_len;
            cur_desc = next_desc;
        }
        // Final IN descriptor for 4-byte `VqCommitResp`.
        self.write_desc(cur_desc, VQ_RESP_GPA, 4, VIRTQ_DESC_F_WRITE, 0);

        let avail_slot = u64::from(self.next_avail % VQ_SIZE);
        self.write_ram(VQ_AVAIL_GPA + 4 + avail_slot * 2, &head.to_le_bytes());
        fence(Ordering::Release);
        self.next_avail = self.next_avail.wrapping_add(1);
        self.write_ram(VQ_AVAIL_GPA + 2, &self.next_avail.to_le_bytes());

        let kick = 1u64.to_ne_bytes();
        // SAFETY: Writes 8 bytes to our owned `kick_fd` eventfd.
        let n = unsafe { libc::write(self.kick_fd.as_raw_fd(), kick.as_ptr().cast(), kick.len()) };
        assert_eq!(n, 8, "kick_fd write failed: {}", io::Error::last_os_error());

        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let used_idx = self.read_ram_u16(VQ_USED_GPA + 2);
            if used_idx != self.next_used {
                fence(Ordering::Acquire);
                let used_slot = u64::from(self.next_used % VQ_SIZE);
                let used_id = self.read_ram_u32(VQ_USED_GPA + 4 + used_slot * 8);
                let used_len = self.read_ram_u32(VQ_USED_GPA + 4 + used_slot * 8 + 4);
                assert_eq!(used_id, u32::from(head), "CommitVq used.id mismatch");
                assert_eq!(used_len, 4, "CommitVq used.len mismatch");
                self.next_used = self.next_used.wrapping_add(1);
                let status = self.read_ram_u32(VQ_RESP_GPA);
                // Drain `call_fd` non-blockingly so it does not stay hot.
                let mut cnt = [0u8; 8];
                // SAFETY: Non-blocking 8-byte read on our owned `call_fd` eventfd.
                let _ = unsafe { libc::read(self.call_fd.as_raw_fd(), cnt.as_mut_ptr().cast(), 8) };
                return if status == 0 {
                    Ok(())
                } else {
                    Err(Errno::from_raw(status.cast_signed()))
                };
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for CommitVq completion (avail={}, used={})",
                self.next_avail,
                self.next_used
            );
            let mut pfd =
                libc::pollfd { fd: self.call_fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: Single valid `pollfd` on our owned `call_fd`.
            let _ = unsafe { libc::poll(&mut pfd, 1, 50) };
        }
    }
}

// ============================================================================
// Doc-4 Guest Stream Client
// ============================================================================

struct GuestStream {
    stream: UnixStream,
    next_tag: u64,
}

impl GuestStream {
    fn connect(port: &Path) -> Result<Self, String> {
        let mut stream =
            UnixStream::connect(port).map_err(|err| format!("connect guest stream: {err}"))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .map_err(|err| format!("guest stream timeout: {err}"))?;
        stream.write_all(&STREAM_TOKEN).map_err(|err| format!("write stream token: {err}"))?;
        let mut gs = Self { stream, next_tag: 1 };
        let _ = gs.info().map_err(|err| format!("initial INFO failed: {err:?}"))?;
        Ok(gs)
    }

    fn ask(&mut self, readable: &[u8], writable: usize) -> Result<Vec<u8>, Errno> {
        let tag = self.next_tag;
        self.next_tag += 1;
        let mut head = [0u8; 16];
        head[0..8].copy_from_slice(&tag.to_le_bytes());
        head[8..12].copy_from_slice(&(readable.len() as u32).to_le_bytes());
        head[12..16].copy_from_slice(&(writable as u32).to_le_bytes());
        self.stream.write_all(&head).map_err(|_| Errno::EIO)?;
        self.stream.write_all(readable).map_err(|_| Errno::EIO)?;
        let mut reply_head = [0u8; 16];
        self.stream.read_exact(&mut reply_head).map_err(|_| Errno::EIO)?;
        let reply_tag = u64::from_le_bytes(reply_head[0..8].try_into().unwrap());
        assert_eq!(reply_tag, tag, "guest stream reply tag mismatch");
        let written = u32::from_le_bytes(reply_head[8..12].try_into().unwrap()) as usize;
        let mut payload = vec![0u8; written];
        self.stream.read_exact(&mut payload).map_err(|_| Errno::EIO)?;
        let Some(at) = payload.len().checked_sub(8) else {
            return Err(Errno::EIO);
        };
        let status = u32::from_le_bytes(payload[at..at + 4].try_into().unwrap());
        payload.truncate(at);
        if status == 0 { Ok(payload) } else { Err(Errno::from_raw(status.cast_signed())) }
    }

    fn encode_header(type_: u32, flags: u32, unique: u64) -> [u8; 16] {
        let mut h = [0u8; 16];
        h[0..4].copy_from_slice(&type_.to_le_bytes());
        h[4..8].copy_from_slice(&flags.to_le_bytes());
        h[8..16].copy_from_slice(&unique.to_le_bytes());
        h
    }

    fn info(&mut self) -> Result<u64, Errno> {
        let req = Self::encode_header(doc4::VIRTIO_EXTENT_T_INFO, 0, self.next_tag);
        let data = self.ask(&req, 48 + 8)?;
        assert!(data.len() >= 8, "short INFO reply: {} bytes", data.len());
        Ok(u64::from_le_bytes(data[0..8].try_into().unwrap()))
    }

    fn commit_dirty(&mut self, runs: &[Range<u64>]) -> Result<(), Errno> {
        let flags = doc4::VIRTIO_EXTENT_COMMIT_DIRTY;
        let mut req = Vec::with_capacity(16 + 8 + runs.len() * 16);
        req.extend_from_slice(&Self::encode_header(
            doc4::VIRTIO_EXTENT_T_COMMIT,
            flags,
            self.next_tag,
        ));
        // `CommitArgs { root_len: 0, reserved: 0 }`
        req.extend_from_slice(&[0u8; 8]);
        for r in runs {
            req.extend_from_slice(&r.start.to_le_bytes());
            req.extend_from_slice(&(r.end - r.start).to_le_bytes());
        }
        self.ask(&req, 8).map(drop)
    }

    /// Issues an explicit durable (`COMMIT_UPLOADED`) barrier for dirty `runs`: on `F_DISK`,
    /// `COMMIT_DIRTY` and `COMMIT_UPLOADED` are mutually exclusive flags (`interpret.rs`), so a
    /// guest wanting dirty runs durably uploaded sends `COMMIT_DIRTY` followed by `COMMIT_UPLOADED`
    /// (or `commit_full(true)` directly).
    fn commit_dirty_durable(&mut self, runs: &[Range<u64>]) -> Result<(), Errno> {
        if !runs.is_empty() {
            self.commit_dirty(runs)?;
        }
        self.commit_full(true)
    }

    fn commit_full(&mut self, uploaded: bool) -> Result<(), Errno> {
        let flags = if uploaded { doc4::VIRTIO_EXTENT_COMMIT_UPLOADED } else { 0 };
        let mut req = Vec::with_capacity(16 + 8);
        req.extend_from_slice(&Self::encode_header(
            doc4::VIRTIO_EXTENT_T_COMMIT,
            flags,
            self.next_tag,
        ));
        req.extend_from_slice(&[0u8; 8]);
        self.ask(&req, 8).map(drop)
    }

    fn discard(&mut self, at: u64, len: u64) -> Result<(), Errno> {
        let mut req = Vec::with_capacity(16 + 16);
        req.extend_from_slice(&Self::encode_header(doc4::VIRTIO_EXTENT_T_UNMAP, 0, self.next_tag));
        req.extend_from_slice(&at.to_le_bytes());
        req.extend_from_slice(&len.to_le_bytes());
        self.ask(&req, 8).map(drop)
    }
}

// ============================================================================
// In-Process S3 Bucket + FaultProxy + Cold/Warm Daemon Harness
// ============================================================================

struct BucketEnv {
    proxy: FaultProxy,
    _server: S3Server,
    _runtime: tokio::runtime::Runtime,
}

impl BucketEnv {
    /// Starts an in-process S3 server fronted by `FaultProxy` and wires the process's bucket env
    /// vars. Call once at the start of an isolated test process, BEFORE `Injector::install` or any
    /// `Daemon` creation.
    fn start() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let server = runtime.block_on(async { S3Server::start(None) });
        let proxy = FaultProxy::start(server.address()).unwrap();
        // SAFETY: `isolated = True` runs every test in its own process before any daemon threads
        // start reading environment variables.
        unsafe {
            std::env::set_var("CLADEFSD_BUCKET", format!("s3://{BUCKET}/cells"));
            std::env::set_var("CLADEFSD_TOKEN", "1");
            // Keep background `F_DISK` private-page reclaim firing aggressively every 5 ms.
            std::env::set_var("CLADEFS_RSS_SCAN_MS", "5");
            for (name, value) in server.options() {
                std::env::set_var(name.to_ascii_uppercase(), value);
            }
            std::env::set_var("AWS_ENDPOINT", proxy.endpoint());
        }
        Self { proxy, _server: server, _runtime: runtime }
    }
}

struct TestDaemon {
    inner: Arc<Daemon>,
    vms: PathBuf,
    client: Mutex<CladefsdClient<Channel>>,
    runtime: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
}

impl TestDaemon {
    /// Starts a brand-new cold `cladefsd` instance with its own `Host` (empty `ExtentCache` and
    /// empty local disk directory), connected to the shared S3 `FaultProxy`.
    fn start_cold(root: &Path, label: &str) -> Self {
        let dir = tempfile::Builder::new().prefix(label).tempdir_in(root).unwrap();
        let disk_dir = dir.path().join("disk0");
        std::fs::create_dir_all(&disk_dir).unwrap();
        let inner = Daemon::with_host(cladefs::Host::new());
        inner.configure_disks(&[disk_dir.clone()]).unwrap();
        let disk_cfg = DiskConfig { headroom: Some(DiskHeadroom::Bytes(64 << 20)), fixed: None };
        inner.start_disk_governor(disk_cfg).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(inner.warm_home_bucket());

        let vms = dir.path().join("vms.sock");
        let control = dir.path().join("control.sock");
        let tenants = dir.path().join("tenants");
        std::fs::create_dir(&tenants).unwrap();

        let vms_listener = UnixListener::bind(&vms).unwrap();
        let serving = Arc::clone(&inner);
        std::thread::Builder::new()
            .name(format!("cladefsd-vms-{label}"))
            .spawn(move || serving.serve(vms_listener))
            .unwrap();

        let ctrl_listener = UnixListener::bind(&control).unwrap();
        let controlling = Arc::clone(&inner);
        std::thread::Builder::new()
            .name(format!("cladefsd-ctrl-{label}"))
            .spawn(move || controlling.serve_control(ctrl_listener, tenants))
            .unwrap();

        let client = runtime.block_on(connect(&control)).unwrap();
        Self { inner, vms, client: Mutex::new(client), runtime, _dir: dir }
    }

    fn create_cell(
        &self,
        cell_id: u64,
        capacity: u64,
        kind: CellKind,
        token: Option<u64>,
    ) -> CellId {
        let req = CreateCellRequest {
            capacity,
            token,
            tenant: 0,
            cell: cell_id,
            kind: kind as i32,
            fsync: FsyncLevel::Ordered as i32,
            ..Default::default()
        };
        let mut client = self.client.lock().unwrap();
        let resp = self.runtime.block_on(client.create_cell(req)).unwrap().into_inner();
        CellId { tenant: resp.tenant, id: resp.cell }
    }

    fn resize_cell(&self, cell: CellId, capacity: u64) -> Result<(), tonic::Status> {
        let req = ResizeCellRequest { tenant: cell.tenant, cell: cell.id, capacity };
        let mut client = self.client.lock().unwrap();
        self.runtime.block_on(client.resize_cell(req)).map(drop)
    }

    fn sync_cell(&self, cell: CellId) -> Result<(), tonic::Status> {
        let req = SyncCellRequest { tenant: cell.tenant, cell: cell.id };
        let mut client = self.client.lock().unwrap();
        self.runtime.block_on(client.sync_cell(req)).map(drop)
    }

    fn verify_disk_dax(
        &self,
        cell: CellId,
        allow_mismatch: bool,
    ) -> Result<VerifyDiskDaxResponse, tonic::Status> {
        let req = VerifyDiskDaxRequest { tenant: cell.tenant, cell: cell.id, allow_mismatch };
        let mut client = self.client.lock().unwrap();
        self.runtime.block_on(client.verify_disk_dax(req)).map(|r| r.into_inner())
    }

    fn wait_closed(&self, cell: CellId) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let req = StatCellRequest { tenant: cell.tenant, cell: cell.id };
            let open = {
                let mut client = self.client.lock().unwrap();
                self.runtime.block_on(client.stat_cell(req)).unwrap().into_inner().open
            };
            if !open {
                return;
            }
            assert!(Instant::now() < deadline, "cell {cell} remained open past deadline");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn serve_memory(&self, mem_cell: CellId, socket: PathBuf, limits: Limits) -> ServedMemory {
        // SAFETY: `geteuid` and `getegid` are always safe POSIX getters.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        self.runtime
            .block_on(self.inner.serve_memory_cell_with_limits(mem_cell, socket, uid, gid, limits))
            .unwrap()
    }
}

// ============================================================================
// Ground-Truth Shadow Byte Array + Durability Ledger
// ============================================================================

struct DurabilityLedger {
    /// Ground truth of the last acknowledged committed state (`0..WINDOW_LEN`).
    committed: Vec<u8>,
    /// Per-page write epoch of `committed`, so concurrent overlapping commits never regress a
    /// newer epoch with an older snapshot.
    committed_epoch: Vec<u64>,
    /// Discards issued on the live window whose persistence is pending the next commit.
    pending_discards: std::collections::BTreeMap<usize, u64>,
    /// Last acknowledged committed logical disk size.
    committed_size: u64,
}

struct ShadowDisk {
    ps: u64,
    max_pages: usize,
    /// Per-page ground-truth live window bytes (`0..WINDOW_LEN`) guarded by a per-page `RwLock`
    /// acquired in strictly ascending page-index order (`start..end`), allowing concurrent
    /// reads/writes/commits to disjoint pages inside the same 680 KiB node & 2 MiB THP while
    /// enabling fast `memcpy`/`memcmp` verification in unoptimized builds.
    pages: Vec<RwLock<Vec<u8>>>,
    /// Serializes `DISCARD`/`RESIZE` against `COMMIT` ledger transitions while allowing multiple
    /// `COMMIT`s (e.g. `CommitVq` + Guest Stream) and all `mmap` reads/writes to run concurrently.
    barrier_lock: RwLock<()>,
    /// Monotonic write epoch per page (incremented under `pages[p].write()`).
    write_epoch: Box<[AtomicU64]>,
    /// Pages written since they were last included in an acknowledged commit.
    dirty_pages: Box<[AtomicBool]>,
    /// Current logical disk size (`<= WINDOW_LEN`), monotonically non-decreasing.
    disk_size: AtomicU64,
    ledger: Mutex<DurabilityLedger>,
}

impl ShadowDisk {
    fn new(initial_size: u64) -> Self {
        let ps = page_size();
        assert!(WINDOW_LEN.is_multiple_of(ps));
        assert!(initial_size.is_multiple_of(ps) && initial_size <= WINDOW_LEN);
        let max_pages = (WINDOW_LEN / ps) as usize;
        let ps_usize = ps as usize;
        let pages = (0..max_pages).map(|_| RwLock::new(vec![0u8; ps_usize])).collect();
        let write_epoch =
            (0..max_pages).map(|_| AtomicU64::new(0)).collect::<Vec<_>>().into_boxed_slice();
        let dirty_pages =
            (0..max_pages).map(|_| AtomicBool::new(false)).collect::<Vec<_>>().into_boxed_slice();
        let ledger = Mutex::new(DurabilityLedger {
            committed: vec![0u8; WINDOW_LEN as usize],
            committed_epoch: vec![0u64; max_pages],
            pending_discards: Default::default(),
            committed_size: initial_size,
        });
        Self {
            ps,
            max_pages,
            pages,
            barrier_lock: RwLock::new(()),
            write_epoch,
            dirty_pages,
            disk_size: AtomicU64::new(initial_size),
            ledger,
        }
    }

    fn size(&self) -> u64 {
        self.disk_size.load(Ordering::Acquire)
    }

    fn page_range(&self, off: u64, len: u64) -> Range<usize> {
        let start = (off / self.ps) as usize;
        let end = ((off + len).div_ceil(self.ps)) as usize;
        debug_assert!(end <= self.max_pages);
        start..end
    }

    fn lock_pages_read(&self, pages: Range<usize>) -> Vec<std::sync::RwLockReadGuard<'_, Vec<u8>>> {
        pages.map(|p| self.pages[p].read().unwrap()).collect()
    }

    fn lock_pages_write(
        &self,
        pages: Range<usize>,
    ) -> Vec<std::sync::RwLockWriteGuard<'_, Vec<u8>>> {
        pages.map(|p| self.pages[p].write().unwrap()).collect()
    }

    /// Writes `data` at arbitrary byte offset `off` directly into the live `mmap` window and
    /// updates the ground-truth shadow array.
    fn write_live(&self, pmem_base: usize, off: u64, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let len = data.len() as u64;
        assert!(off + len <= self.size());
        let pages = self.page_range(off, len);
        let mut guards = self.lock_pages_write(pages.clone());
        // SAFETY: `off..off + len` lies within `0..disk_size <= WINDOW_LEN` of the live `pmem`
        // mapping, and we hold exclusive page write locks on `pages`. `copy_nonoverlapping` faults
        // every destination page through the MMU identically to guest writes while staying fast in
        // unoptimized builds.
        unsafe {
            let dst = (pmem_base + off as usize) as *mut u8;
            std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
        }
        let ps_usize = self.ps as usize;
        let mut src_off = 0usize;
        for (idx, p) in pages.clone().enumerate() {
            let page_start = p * ps_usize;
            let copy_start = (off as usize).saturating_sub(page_start);
            let copy_len = (ps_usize - copy_start).min(data.len() - src_off);
            guards[idx][copy_start..copy_start + copy_len]
                .copy_from_slice(&data[src_off..src_off + copy_len]);
            src_off += copy_len;
        }
        for p in pages {
            self.write_epoch[p].fetch_add(1, Ordering::Relaxed);
            self.dirty_pages[p].store(true, Ordering::Release);
        }
    }

    /// Reads `off..off + len` from the live `mmap` window and asserts **Oracle 1 (Live Coherence)**:
    /// every byte matches the ground-truth shadow array.
    fn read_and_verify_live(&self, pmem_base: usize, off: u64, len: u64, ctx: &str) {
        if len == 0 {
            return;
        }
        assert!(off + len <= self.size());
        let pages = self.page_range(off, len);
        let guards = self.lock_pages_read(pages.clone());
        let base_idx = off as usize;
        let mut live = vec![0u8; len as usize];
        // SAFETY: `off..off + len` lies within `0..disk_size <= WINDOW_LEN` of the live `pmem`
        // mapping, and we hold shared page read locks on `pages`. `copy_nonoverlapping` faults
        // every source page through the MMU identically to guest reads.
        unsafe {
            let src = (pmem_base + base_idx) as *const u8;
            std::ptr::copy_nonoverlapping(src, live.as_mut_ptr(), len as usize);
        }
        let ps_usize = self.ps as usize;
        let mut live_off = 0usize;
        for (idx, p) in pages.enumerate() {
            let page_start = p * ps_usize;
            let in_page = base_idx.saturating_sub(page_start);
            let cmp_len = (ps_usize - in_page).min(live.len() - live_off);
            let got_slice = &live[live_off..live_off + cmp_len];
            let want_slice = &guards[idx][in_page..in_page + cmp_len];
            if got_slice != want_slice {
                let rel = got_slice
                    .iter()
                    .zip(want_slice)
                    .position(|(a, b)| a != b)
                    .expect("slices differ");
                let got = got_slice[rel];
                let want = want_slice[rel];
                let abs = (page_start + in_page + rel) as u64;
                let node = abs / NODE_BYTES;
                let node_off = abs % NODE_BYTES;
                let thp_off = abs % THP_BYTES;
                let mut page_live = vec![0u8; ps_usize];
                // SAFETY: `page_start..page_start + ps_usize` lies inside `0..disk_size` under the
                // page read locks held above.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        (pmem_base + page_start) as *const u8,
                        page_live.as_mut_ptr(),
                        ps_usize,
                    );
                }
                let got_zeros = page_live.iter().filter(|&&b| b == 0).count();
                let want_zeros = guards[idx].iter().filter(|&&b| b == 0).count();
                let diag = describe_vma_and_pagemap((pmem_base as u64) + abs);
                let ep = self.write_epoch[p].load(Ordering::Relaxed);
                let dirty = self.dirty_pages[p].load(Ordering::Relaxed);
                panic!(
                    "ORACLE 1 VIOLATION (live coherence) during {ctx}: mismatch at \
                     offset {abs:#x} (node {node} +{node_off:#x}, thp +{thp_off:#x}, \
                     read range {off:#x}..{:#x}): got {got:#04x}, expected {want:#04x} \
                     [page={page_start:#x} ep={ep} dirty={dirty} got_zeros={got_zeros}/{} \
                     want_zeros={want_zeros}/{} {diag}]",
                    off + len,
                    self.ps,
                    self.ps,
                );
            }
            live_off += cmp_len;
        }
    }

    /// Snapshots `runs` (page-aligned, sorted, non-overlapping) under page read locks, runs
    /// `do_commit`, and on `Ok(())` advances the durability ledger!
    fn commit_runs<F>(&self, runs: &[Range<u64>], do_commit: F) -> Result<(), Errno>
    where
        F: FnOnce(&[Range<u64>]) -> Result<(), Errno>,
    {
        let _barrier = self.barrier_lock.read().unwrap();
        let mut page_indices: Vec<usize> = Vec::new();
        for r in runs {
            debug_assert!(r.start.is_multiple_of(self.ps) && r.end.is_multiple_of(self.ps));
            let sp = (r.start / self.ps) as usize;
            let ep = (r.end / self.ps) as usize;
            page_indices.extend(sp..ep);
        }
        page_indices.sort_unstable();
        page_indices.dedup();
        let page_guards: Vec<_> =
            page_indices.iter().map(|&p| self.pages[p].read().unwrap()).collect();

        let ps_usize = self.ps as usize;
        let mut snap: Vec<(usize, u64, Vec<u8>)> = Vec::with_capacity(page_indices.len());
        for (idx, &p) in page_indices.iter().enumerate() {
            let epoch = self.write_epoch[p].load(Ordering::Relaxed);
            snap.push((p, epoch, page_guards[idx].clone()));
        }

        do_commit(runs)?;

        // Commit acknowledged: update durability ledger and clear dirty flags for unchanged pages.
        let mut ledger = self.ledger.lock().unwrap();
        let pending_discards = std::mem::take(&mut ledger.pending_discards);
        for (p, disc_epoch) in pending_discards {
            if disc_epoch >= ledger.committed_epoch[p] {
                ledger.committed[p * ps_usize..(p + 1) * ps_usize].fill(0);
                ledger.committed_epoch[p] = disc_epoch;
            }
        }
        for (p, epoch, bytes) in snap {
            if epoch >= ledger.committed_epoch[p] {
                ledger.committed[p * ps_usize..(p + 1) * ps_usize].copy_from_slice(&bytes);
                ledger.committed_epoch[p] = epoch;
            }
            if self.write_epoch[p].load(Ordering::Relaxed) == epoch {
                self.dirty_pages[p].store(false, Ordering::Release);
            }
        }
        ledger.committed_size = ledger.committed_size.max(self.size());
        Ok(())
    }

    /// Full `PAGEMAP_SCAN` commit (`guest_runs: None`): locks all active pages read-only, invokes
    /// `do_commit`, and records the entire live shadow as durably committed.
    fn commit_full<F>(&self, do_commit: F) -> Result<(), Errno>
    where
        F: FnOnce() -> Result<(), Errno>,
    {
        let _barrier = self.barrier_lock.write().unwrap();
        let active_pages = (self.size() / self.ps) as usize;
        let guards = self.lock_pages_read(0..active_pages);
        let ps_usize = self.ps as usize;
        let mut snap = vec![0u8; active_pages * ps_usize];
        for (p, guard) in guards.iter().enumerate() {
            snap[p * ps_usize..(p + 1) * ps_usize].copy_from_slice(guard);
        }
        let epochs: Vec<u64> =
            (0..active_pages).map(|p| self.write_epoch[p].load(Ordering::Relaxed)).collect();

        do_commit()?;

        let mut ledger = self.ledger.lock().unwrap();
        ledger.pending_discards.clear();
        ledger.committed[..snap.len()].copy_from_slice(&snap);
        for (p, &ep) in epochs.iter().enumerate() {
            ledger.committed_epoch[p] = ledger.committed_epoch[p].max(ep);
            self.dirty_pages[p].store(false, Ordering::Release);
        }
        ledger.committed_size = self.size();
        Ok(())
    }

    /// Executes `DISCARD` (`at..at + len`) under exclusive page write locks and updates live shadow
    /// and pending discards.
    fn discard<F>(&self, at: u64, len: u64, do_discard: F) -> Result<(), Errno>
    where
        F: FnOnce(u64, u64) -> Result<(), Errno>,
    {
        debug_assert!(at.is_multiple_of(self.ps) && len.is_multiple_of(self.ps) && len > 0);
        let _barrier = self.barrier_lock.write().unwrap();
        let pages = self.page_range(at, len);
        let mut guards = self.lock_pages_write(pages.clone());

        do_discard(at, len)?;

        for guard in &mut guards {
            guard.fill(0);
        }
        // Each page has its own clock. Taking a range maximum would
        // suppress later writes on its less frequently written pages.
        let mut ledger = self.ledger.lock().unwrap();
        for p in pages {
            let ep = self.write_epoch[p].fetch_add(1, Ordering::Relaxed) + 1;
            ledger.pending_discards.insert(p, ep);
            self.dirty_pages[p].store(false, Ordering::Release);
        }
        Ok(())
    }

    /// Grows logical disk size to `new_size` (page-aligned, `<= WINDOW_LEN`).
    fn resize<F>(&self, new_size: u64, do_resize: F) -> Result<(), String>
    where
        F: FnOnce(u64) -> Result<(), String>,
    {
        let _barrier = self.barrier_lock.write().unwrap();
        let old = self.size();
        assert!(new_size >= old && new_size <= WINDOW_LEN && new_size.is_multiple_of(self.ps));
        do_resize(new_size)?;
        let old_p = (old / self.ps) as usize;
        let new_p = (new_size / self.ps) as usize;
        for p in old_p..new_p {
            self.pages[p].write().unwrap().fill(0);
        }
        self.disk_size.store(new_size, Ordering::Release);
        let mut ledger = self.ledger.lock().unwrap();
        ledger.committed[old as usize..new_size as usize].fill(0);
        ledger.committed_size = new_size;
        Ok(())
    }

    /// Collects coalesced page-aligned dirty runs from `dirty_pages`, optionally sampling a subset
    /// (to leave some pages intentionally dirty & uncommitted for reclaim testing!) and capping
    /// total bytes to `max_bytes`.
    fn collect_dirty_runs(
        &self,
        rng: &mut Rng,
        max_bytes: u64,
        leave_some_dirty: bool,
    ) -> Vec<Range<u64>> {
        let active_pages = (self.size() / self.ps) as usize;
        let max_pages = (max_bytes / self.ps) as usize;
        let mut chosen = Vec::new();
        for p in 0..active_pages {
            if self.dirty_pages[p].load(Ordering::Acquire) {
                if leave_some_dirty && rng.chance(1, 5) {
                    continue;
                }
                chosen.push(p);
                if chosen.len() >= max_pages {
                    break;
                }
            }
        }
        coalesce_pages(&chosen, self.ps)
    }

    /// After a cold-restore onto a fresh daemon, verifies **Oracle 3 (Commit Durability)**:
    /// every single byte in `0..committed_size` read from the cold-restored window matches
    /// `ledger.committed`, then resets the live shadow to `ledger.committed` for the next phase.
    fn verify_cold_restored(&self, pmem_base: usize, restored_size: u64, ctx: &str) {
        let ledger = self.ledger.lock().unwrap();
        assert_eq!(
            restored_size, ledger.committed_size,
            "ORACLE 3 VIOLATION ({ctx}): restored disk size {restored_size:#x} != committed {:#x}",
            ledger.committed_size
        );
        let len = restored_size as usize;
        let mut live = vec![0u8; len];
        // Read sequentially across all 680 KiB nodes, triggering cold faults & lookahead.
        // SAFETY: `0..len` lies within `0..WINDOW_LEN` of the freshly attached `pmem` mapping.
        unsafe {
            std::ptr::copy_nonoverlapping(pmem_base as *const u8, live.as_mut_ptr(), len);
        }
        if live != ledger.committed[..len] {
            let i = live
                .iter()
                .zip(&ledger.committed[..len])
                .position(|(a, b)| a != b)
                .expect("slices differ");
            let abs = i as u64;
            let node = abs / NODE_BYTES;
            let node_off = abs % NODE_BYTES;
            panic!(
                "ORACLE 3 VIOLATION (durability after cold-restore) during {ctx}: \
                 mismatch at offset {abs:#x} (node {node} +{node_off:#x}): \
                 got {:#04x}, expected {:#04x}",
                live[i], ledger.committed[i]
            );
        }
        // Reset live shadow to the cold-restored committed image for subsequent fuzzing rounds.
        let ps_usize = self.ps as usize;
        let restored_pages = len / ps_usize;
        for p in 0..restored_pages {
            self.pages[p]
                .write()
                .unwrap()
                .copy_from_slice(&ledger.committed[p * ps_usize..(p + 1) * ps_usize]);
        }
        for p in 0..self.max_pages {
            self.dirty_pages[p].store(false, Ordering::Release);
        }
        self.disk_size.store(restored_size, Ordering::Release);
    }
}

fn coalesce_pages(pages: &[usize], ps: u64) -> Vec<Range<u64>> {
    if pages.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<Range<u64>> = Vec::new();
    for &p in pages {
        let s = p as u64 * ps;
        let e = s + ps;
        match out.last_mut() {
            Some(last) if last.end == s => last.end = e,
            _ => out.push(s..e),
        }
    }
    out
}

// ============================================================================
// Attached F_DISK Session Lifecycle
// ============================================================================

/// The limits of a VM whose disk window keeps `disk_private_bytes`, and lists `mappings`.
fn limits(disk_private_bytes: u64, mappings: Budget) -> Limits {
    Limits {
        connect: Duration::from_secs(30),
        persist: Duration::from_secs(60),
        mappings,
        disk_private_bytes,
        // Enforce `disk_private_bytes` unconditionally so 0 / 1 MiB / 4 MiB budgets constantly
        // trigger sync and background incremental `reclaim_disk_private`.
        disk_private_reclaim_on_pressure: false,
        ..Limits::default()
    }
}

struct AttachedSession {
    mem_cell: CellId,
    served: ServedMemory,
    peer: MockVmPeer,
    disk_client: CellClient,
    stream: Arc<Mutex<GuestStream>>,
    vq: Arc<Mutex<CommitVq>>,
    attached_size: u64,
}

impl AttachedSession {
    fn attach(
        daemon: &TestDaemon,
        disk_cell: CellId,
        disk_private_bytes: u64,
        session_dir: &Path,
        injector: Option<Arc<Injector>>,
    ) -> Self {
        Self::attach_with_budget(
            daemon,
            disk_cell,
            disk_private_bytes,
            Budget::host(),
            session_dir,
            injector,
        )
    }

    fn attach_with_budget(
        daemon: &TestDaemon,
        disk_cell: CellId,
        disk_private_bytes: u64,
        mappings: Budget,
        session_dir: &Path,
        injector: Option<Arc<Injector>>,
    ) -> Self {
        let limits = limits(disk_private_bytes, mappings);
        Self::attach_with_limits(daemon, disk_cell, limits, session_dir, injector)
    }

    fn attach_with_limits(
        daemon: &TestDaemon,
        disk_cell: CellId,
        limits: Limits,
        session_dir: &Path,
        injector: Option<Arc<Injector>>,
    ) -> Self {
        let mem_cell = daemon.create_cell(0, GUEST_RAM_SIZE as u64, CellKind::Memory, None);
        let mem_sock = session_dir.join("mem.sock");
        let served = daemon.serve_memory(mem_cell, mem_sock.clone(), limits);
        let peer = MockVmPeer::connect(&mem_sock, WINDOW_LEN, injector)
            .expect("MockVmPeer handshake failed");
        let vq = peer.attach_commit_vq().expect("AttachCommitQueue failed");

        let disk_client = CellClient::connect_cell(&daemon.vms, disk_cell)
            .expect("CellClient::connect_cell failed");
        let port = session_dir.join("guest_stream.sock");
        let bound = UnixListener::bind(&port).unwrap();
        disk_client
            .guest_stream(false, false, STREAM_TOKEN, Some(DEVICE_ID), true, false, bound.as_fd())
            .expect("guest_stream attach failed");
        drop(bound);
        let mut stream = GuestStream::connect(&port).expect("GuestStream connect failed");
        let attached_size = stream.info().expect("guest INFO failed");

        Self {
            mem_cell,
            served,
            peer,
            disk_client,
            stream: Arc::new(Mutex::new(stream)),
            vq: Arc::new(Mutex::new(vq)),
            attached_size,
        }
    }

    fn detach_and_verify(mut self, daemon: &TestDaemon, disk_cell: CellId) {
        let (na, nu) = {
            let vq = self.vq.lock().unwrap();
            (vq.next_avail, vq.next_used)
        };
        self.peer.detach_commit_vq(na, nu).expect("ORACLE 2 VIOLATION: DetachCommitQueue failed");
        drop(self.stream);
        drop(self.disk_client);
        daemon.wait_closed(disk_cell);
        let (peer_res, _mapping_guard) = self.peer.disconnect();
        let served_res = self.served.join_result();
        // Drop `_mapping_guard` only AFTER `served.join_result()` has finished.
        drop(_mapping_guard);
        peer_res.expect("ORACLE 2 VIOLATION: mock VM peer hit unexpected error/disconnect");
        served_res.expect("ORACLE 2 VIOLATION: ServeMemory exited with error");
        let _ = self.mem_cell;
    }

    /// Teardown variant used after intentional fault injection where `ServeMemory` or `CommitVq`
    /// may have already transitioned to a failed state; ensures no thread leaks or use-after-unmap.
    fn teardown_best_effort(
        mut self,
        daemon: &TestDaemon,
        disk_cell: CellId,
    ) -> Result<(), String> {
        let (na, nu) = {
            let vq = self.vq.lock().unwrap();
            (vq.next_avail, vq.next_used)
        };
        // Detach may already be refused if the disk failed during fault injection.
        let _ = self.peer.detach_commit_vq(na, nu);
        drop(self.stream);
        drop(self.disk_client);
        daemon.wait_closed(disk_cell);
        let (peer_res, _mapping_guard) = self.peer.disconnect();
        let served_res = self.served.join_result();
        drop(_mapping_guard);
        peer_res.and(served_res)
    }
}

// ============================================================================
// Concurrent Worker Workload
// ============================================================================

#[derive(Default, Debug)]
struct FuzzStats {
    writes: AtomicU64,
    reads: AtomicU64,
    lookahead_sweeps: AtomicU64,
    commits_vq_small: AtomicU64,
    commits_vq_large: AtomicU64,
    commits_stream_ordered: AtomicU64,
    commits_stream_durable: AtomicU64,
    commits_full_scan: AtomicU64,
    discards: AtomicU64,
    discards_refused: AtomicU64,
    resizes: AtomicU64,
}

/// Picks an offset that intentionally hits unaligned bytes, `680 KiB` node boundaries, and `2 MiB`
/// THP boundaries at high frequency.
fn pick_interesting_offset(rng: &mut Rng, disk_size: u64, len: u64, ps: u64) -> u64 {
    let max_off = disk_size.saturating_sub(len);
    if max_off == 0 {
        return 0;
    }
    match rng.usize(6) {
        // Straddle a 680 KiB `BlockDevice` node boundary.
        0 => {
            let max_nodes = (max_off / NODE_BYTES).max(1);
            let node = rng.range(1, max_nodes + 1);
            let boundary = node * NODE_BYTES;
            let back = rng.range(1, len.min(boundary).min(64 << 10) + 1);
            boundary.saturating_sub(back).min(max_off)
        }
        // Straddle a 2 MiB THP boundary.
        1 => {
            let max_thp = (max_off / THP_BYTES).max(1);
            let thp = rng.range(1, max_thp + 1);
            let boundary = thp * THP_BYTES;
            let back = rng.range(1, len.min(boundary).min(64 << 10) + 1);
            boundary.saturating_sub(back).min(max_off)
        }
        // Exact page boundary.
        2 => {
            let pages = (max_off / ps) + 1;
            rng.range(0, pages) * ps
        }
        // Near the partial tail node of the disk.
        3 => max_off.saturating_sub(rng.range(0, (NODE_BYTES / 2).min(max_off) + 1)),
        // Go-linker style non-2MiB / non-680KiB aligned offset (`+0x1000` inside a node).
        4 => {
            let off = rng.range(0, max_off / ps + 1) * ps + (ps / 4);
            off.min(max_off)
        }
        // Arbitrary byte-unaligned offset.
        _ => rng.range(0, max_off + 1),
    }
}

fn run_concurrent_phase(
    seed: u64,
    phase: usize,
    ops_per_worker: usize,
    workers: usize,
    shadow: &Arc<ShadowDisk>,
    session: &AttachedSession,
    daemon: &TestDaemon,
    disk_cell: CellId,
    stats: &Arc<FuzzStats>,
    injector: Option<&Arc<Injector>>,
    allow_resize: bool,
) {
    let pmem_base = session.peer.pmem_base();
    let ps = shadow.ps;
    let baseline_refused = open_maps_refused();

    std::thread::scope(|scope| {
        for wid in 0..workers {
            let shadow = Arc::clone(shadow);
            let stream = Arc::clone(&session.stream);
            let vq = Arc::clone(&session.vq);
            let stats = Arc::clone(stats);
            let peer = &session.peer;
            let inj = injector.cloned();
            scope.spawn(move || {
                if let Some(inj) = inj {
                    inj.exempt();
                }
                let mut rng = Rng::new(
                    seed ^ ((phase as u64) << 32)
                        ^ (wid as u64 + 1).wrapping_mul(0x517c_c1b7_2722_0a95),
                );
                let mut scratch = vec![0u8; 6 << 20];

                for op in 0..ops_per_worker {
                    // Continuously check Oracle 2 (no open-extent EPERM or unexpected teardown).
                    assert_eq!(
                        open_maps_refused(),
                        baseline_refused,
                        "ORACLE 2 VIOLATION (seed={seed}, phase={phase}, worker={wid}, op={op}): \
                         open_maps_refused increased"
                    );
                    peer.check_healthy().unwrap_or_else(|err| {
                        panic!(
                            "ORACLE 2 VIOLATION (seed={seed}, phase={phase}, worker={wid}, op={op}): \
                             {err}"
                        )
                    });

                    let disk_size = shadow.size();
                    let roll = rng.usize(100);

                    if roll < 30 {
                        // Op 1: Randomized unaligned / cross-node / Go-linker / zero-mix write.
                        let len = match rng.usize(5) {
                            0 => rng.range(1, ps),                      // sub-page unaligned
                            1 => rng.range(ps, 128 << 10),              // medium
                            2 => rng.range(256 << 10, NODE_BYTES + ps), // crosses 680 KiB node
                            3 => rng.range(1 << 20, (3 << 20) + 1),     // crosses 2 MiB THP
                            _ => rng.range(16 * ps, 32 * ps),           // >= 64 KiB (hits zero-discard)
                        }
                        .min(disk_size);
                        let off = pick_interesting_offset(&mut rng, disk_size, len, ps);
                        let buf = &mut scratch[..len as usize];
                        if rng.chance(1, 5) {
                            // Explicit all-zero write (tests both `< 64 KiB` hole-preserving
                            // zero write and `>= 64 KiB` discard conversion in `write_disk_pages`).
                            buf.fill(0);
                        } else {
                            rng.fill_bytes(buf);
                        }
                        shadow.write_live(pmem_base, off, buf);
                        stats.writes.fetch_add(1, Ordering::Relaxed);
                        // Occasionally verify immediately (including page 0 patch like Go linker).
                        if rng.chance(1, 3) {
                            shadow.read_and_verify_live(
                                pmem_base,
                                off,
                                len.min(64 << 10),
                                "post-write",
                            );
                        }
                    } else if roll < 52 {
                        // Op 2a: Random unaligned / cross-node live coherence read.
                        let len = rng.range(1, (256 << 10).min(disk_size) + 1);
                        let off = pick_interesting_offset(&mut rng, disk_size, len, ps);
                        shadow.read_and_verify_live(pmem_base, off, len, "random-read");
                        stats.reads.fetch_add(1, Ordering::Relaxed);
                    } else if roll < 62 {
                        // Op 2b: Sequential multi-node lookahead sweep (triggers
                        // `maybe_spawn_disk_lookahead_range` concurrently with staging commits).
                        let nodes = disk_size / NODE_BYTES;
                        if nodes >= 4 {
                            let sweep_nodes = rng.range(3, nodes.min(8) + 1);
                            let start_node = rng.range(0, nodes - sweep_nodes + 1);
                            for n in start_node..start_node + sweep_nodes {
                                let off = n * NODE_BYTES;
                                let len = NODE_BYTES.min(disk_size - off);
                                // Read first and last 8 KiB + middle page of each node sequentially.
                                shadow.read_and_verify_live(
                                    pmem_base,
                                    off,
                                    (2 * ps).min(len),
                                    "lookahead-head",
                                );
                                if len > 4 * ps {
                                    shadow.read_and_verify_live(
                                        pmem_base,
                                        off + (len / 2 / ps) * ps,
                                        ps,
                                        "lookahead-mid",
                                    );
                                }
                            }
                            stats.lookahead_sweeps.fetch_add(1, Ordering::Relaxed);
                        }
                    } else if roll < 76 {
                        // Op 3: `<= 4 MiB` Ordered commit via `CommitVq` (with random multi-desc
                        // scatter-gather chains) or Guest Stream.
                        let runs = shadow.collect_dirty_runs(&mut rng, 3 << 20, true);
                        if !runs.is_empty() {
                            if rng.chance(2, 3) {
                                let split = 1 + rng.usize(4);
                                shadow
                                    .commit_runs(&runs, |r| vq.lock().unwrap().commit_dirty(r, split))
                                    .unwrap_or_else(|e| {
                                        panic!("ORACLE 2 VIOLATION: CommitVq <=4MiB failed: {e:?}")
                                    });
                                stats.commits_vq_small.fetch_add(1, Ordering::Relaxed);
                            } else {
                                shadow
                                    .commit_runs(&runs, |r| {
                                        stream.lock().unwrap().commit_dirty(r)
                                    })
                                    .unwrap_or_else(|e| {
                                        panic!(
                                            "ORACLE 2 VIOLATION: Stream Ordered commit failed: {e:?}"
                                        )
                                    });
                                stats.commits_stream_ordered.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    } else if roll < 84 {
                        // Op 4: `> 4 MiB` (`BlockDevice::stage()`) commit! Write a fresh 4.5..5.5
                        // MiB span across multiple 680 KiB nodes and 2 MiB THPs, then commit via
                        // CommitVq (`Plan::Slow` -> multi-chunk `stage()`) or Guest Stream
                        // (`Ordered` / `Durable`).
                        let span = ((4 << 20) + rng.range(128 << 10, (1536 << 10) + 1))
                            .next_multiple_of(ps)
                            .min(disk_size);
                        let max_pages = (disk_size - span) / ps;
                        let off = rng.range(0, max_pages + 1) * ps;
                        let buf = &mut scratch[..span as usize];
                        rng.fill_bytes(buf);
                        shadow.write_live(pmem_base, off, buf);
                        stats.writes.fetch_add(1, Ordering::Relaxed);
                        let span_range = off..off + span;
                        let runs = std::slice::from_ref(&span_range);
                        let via_vq = rng.chance(1, 2);
                        let durable = !via_vq && rng.chance(1, 2);
                        if via_vq {
                            let split = 1 + rng.usize(3);
                            shadow
                                .commit_runs(runs, |r| vq.lock().unwrap().commit_dirty(r, split))
                                .unwrap_or_else(|e| {
                                    panic!("ORACLE 2 VIOLATION: CommitVq >4MiB failed: {e:?}")
                                });
                            stats.commits_vq_large.fetch_add(1, Ordering::Relaxed);
                        } else if durable {
                            shadow
                                .commit_full(|| {
                                    stream.lock().unwrap().commit_dirty_durable(runs)
                                })
                                .unwrap_or_else(|e| {
                                    panic!(
                                        "ORACLE 2 VIOLATION: Stream >4MiB Durable failed: {e:?}"
                                    )
                                });
                            stats.commits_stream_durable.fetch_add(1, Ordering::Relaxed);
                        } else {
                            shadow
                                .commit_runs(runs, |r| stream.lock().unwrap().commit_dirty(r))
                                .unwrap_or_else(|e| {
                                    panic!(
                                        "ORACLE 2 VIOLATION: Stream >4MiB Ordered failed: {e:?}"
                                    )
                                });
                            stats.commits_stream_ordered.fetch_add(1, Ordering::Relaxed);
                        }
                    } else if roll < 90 {
                        // Op 5: `Durable` (`COMMIT_UPLOADED`) or full `PAGEMAP_SCAN` commit.
                        if rng.chance(1, 2) {
                            let runs = shadow.collect_dirty_runs(&mut rng, 4 << 20, false);
                            shadow
                                .commit_full(|| {
                                    stream.lock().unwrap().commit_dirty_durable(&runs)
                                })
                                .unwrap_or_else(|e| {
                                    panic!("ORACLE 2 VIOLATION: Durable commit failed: {e:?}")
                                });
                            stats.commits_stream_durable.fetch_add(1, Ordering::Relaxed);
                        } else {
                            let uploaded = rng.chance(1, 2);
                            shadow
                                .commit_full(|| stream.lock().unwrap().commit_full(uploaded))
                                .unwrap_or_else(|e| {
                                    panic!(
                                        "ORACLE 2 VIOLATION: Full PAGEMAP_SCAN commit failed: {e:?}"
                                    )
                                });
                            stats.commits_full_scan.fetch_add(1, Ordering::Relaxed);
                        }
                    } else if roll < 97 {
                        // Op 6: `DISCARD` (`VIRTIO_EXTENT_T_UNMAP`), including partial-node,
                        // cross-680KiB-node, and cross-2MiB-THP ranges.
                        let len = match rng.usize(3) {
                            0 => ps * rng.range(1, 8),
                            1 => (NODE_BYTES / 2).next_multiple_of(ps),
                            _ => (NODE_BYTES + 16 * ps).next_multiple_of(ps),
                        }
                        .min(disk_size);
                        let max_pages = (disk_size - len) / ps;
                        let at = rng.range(0, max_pages + 1) * ps;
                        // The guest touches its pages meanwhile: a fault served halfway must not
                        // put back what they held, for the read below to find (board 19798).
                        let discard = || {
                            shadow.discard(at, len, |at, len| {
                                let pages = (at..at + len).step_by(ps as usize);
                                raced_by_reads(pmem_base, pages, || {
                                    stream.lock().unwrap().discard(at, len)
                                })
                            })
                        };
                        // Refused, the disk holding all the discards it may, it commits them, as
                        // the guest's driver does, and asks again: another worker's may be first.
                        while let Err(err) = discard() {
                            assert_eq!(
                                err,
                                Errno::EAGAIN,
                                "ORACLE 2 VIOLATION: DISCARD({at:#x}, {len:#x}) failed"
                            );
                            stats.discards_refused.fetch_add(1, Ordering::Relaxed);
                            shadow
                                .commit_runs(&[], |runs| stream.lock().unwrap().commit_dirty(runs))
                                .expect("ORACLE 2 VIOLATION: committing the discards failed");
                        }
                        // Immediately verify discarded range reads back as zeros.
                        shadow.read_and_verify_live(pmem_base, at, len, "post-discard-zeros");
                        stats.discards.fetch_add(1, Ordering::Relaxed);
                    } else if allow_resize && wid == 0 && disk_size < WINDOW_LEN {
                        // Op 7: Online `RESIZE` (grow by non-2MiB / non-680KiB aligned step up to
                        // `WINDOW_LEN`), running concurrently with other workers reading/writing
                        // `0..old_size`!
                        let step = ((2u64 << 20) + 64 * 1024).next_multiple_of(ps);
                        let new_size = (disk_size + step).min(WINDOW_LEN);
                        shadow
                            .resize(new_size, |ns| {
                                daemon
                                    .resize_cell(disk_cell, ns)
                                    .map_err(|s| format!("ResizeCell({ns:#x}): {s}"))?;
                                let reported = stream
                                    .lock()
                                    .unwrap()
                                    .info()
                                    .map_err(|e| format!("post-resize INFO: {e:?}"))?;
                                if reported != ns {
                                    return Err(format!(
                                        "post-resize INFO mismatch: got {reported:#x}, want {ns:#x}"
                                    ));
                                }
                                Ok(())
                            })
                            .unwrap_or_else(|err| panic!("ORACLE 2 VIOLATION: {err}"));
                        // Verify newly grown tail reads back as zeros.
                        shadow.read_and_verify_live(
                            pmem_base,
                            disk_size,
                            new_size - disk_size,
                            "post-resize-tail-zeros",
                        );
                        stats.resizes.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });

    // End-of-phase full-disk live coherence sweep (Oracle 1) and SyncCommitQueue check (Oracle 2).
    assert_eq!(open_maps_refused(), baseline_refused, "ORACLE 2 VIOLATION: open_maps_refused > 0");
    session.peer.check_healthy().expect("ORACLE 2 VIOLATION: peer unhealthy at end of phase");
    let (na, nu) = {
        let vq = session.vq.lock().unwrap();
        (vq.next_avail, vq.next_used)
    };
    session
        .peer
        .sync_commit_vq(na, nu)
        .expect("ORACLE 2 VIOLATION: SyncCommitQueue failed at end of phase");
    shadow.read_and_verify_live(pmem_base, 0, shadow.size(), "end-of-phase-full-sweep");
}

// ============================================================================
// Test 1a/1b/1c: Per-Budget Reclaim + Stage + Discard + Resize + Cold-Restore
// ============================================================================

#[derive(Clone, Copy)]
enum FinalCommit {
    Uploaded,
    Ordered,
    DirtyRuns,
}

fn run_reclaim_budget_and_cold_restore(
    test_name: &str,
    limits: Limits,
    phase: usize,
    final_commit: FinalCommit,
) {
    let budget = limits.disk_private_bytes;
    let seed = env_u64("CLADEFS_FDISK_FUZZ_SEED", DEFAULT_SEED);
    let num_seeds = env_u64("CLADEFS_FDISK_FUZZ_SEEDS", 1);
    assert!(num_seeds > 0, "expected at least one F_DISK seed");
    if num_seeds > 1 {
        // The listeners own their daemons for the life of the process, and the in-memory
        // bucket keeps every seed's objects (board 17958). Run one cold-restore pair at a
        // time in a fresh process. Draining before restore could hide a missing upload.
        let binary = std::env::current_exe().unwrap();
        for s in 0..num_seeds {
            let case = seed.wrapping_add(s.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let output = std::process::Command::new(&binary)
                .args(["--exact", test_name, "--nocapture"])
                .env("CLADEFS_FDISK_FUZZ_SEED", case.to_string())
                .env("CLADEFS_FDISK_FUZZ_SEEDS", "1")
                .output()
                .unwrap();
            let log = String::from_utf8_lossy(&output.stderr);
            // libtest exits successfully even if --exact matched no tests.
            let passed = format!("{test_name} PASSED (budget={budget}, seed={case:#x})");
            assert!(
                output.status.success() && log.contains(&passed),
                "{test_name} seed={case:#x} ended with {}\n{}\n{log}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
            );
            eprint!("{log}");
        }
        return;
    }

    cladefs::userfaultfd_accessible().expect("/dev/userfaultfd must be accessible on Linux");
    let _bucket = BucketEnv::start();
    let ops_per_worker = env_u64("CLADEFS_FDISK_FUZZ_OPS", 45) as usize;
    let workers = env_u64("CLADEFS_FDISK_FUZZ_WORKERS", 4).clamp(2, 8) as usize;

    let root = tempfile::tempdir().unwrap();
    let stats = Arc::new(FuzzStats::default());

    let shadow = Arc::new(ShadowDisk::new(INITIAL_DISK_SIZE));

    let daemon = TestDaemon::start_cold(root.path(), &format!("d-p{phase}-0"));
    let disk_cell = daemon.create_cell(0, INITIAL_DISK_SIZE, CellKind::Disk, Some(1));

    let session_dir = root.path().join(format!("sess-p{phase}"));
    std::fs::create_dir_all(&session_dir).unwrap();
    let session =
        AttachedSession::attach_with_limits(&daemon, disk_cell, limits, &session_dir, None);
    assert_eq!(session.attached_size, INITIAL_DISK_SIZE);

    run_concurrent_phase(
        seed,
        phase,
        ops_per_worker,
        workers,
        &shadow,
        &session,
        &daemon,
        disk_cell,
        &stats,
        None,
        true,
    );

    // Commit dirty state before cold-restore: test both `Durable` (`COMMIT_UPLOADED` without
    // `SyncCell`, proving `COMMIT_UPLOADED` itself persisted everything to S3) and `Ordered` +
    // `SyncCell` (proving `Ordered` commits flush cleanly to S3).
    if matches!(final_commit, FinalCommit::DirtyRuns) {
        // Leave no opportunity for a full scan to repair a missed dirty run.
        // First submit only still-dirty pages, never replaying earlier acks.
        let mut rng = Rng::new(seed);
        loop {
            let runs = shadow.collect_dirty_runs(&mut rng, 1 << 20, false);
            if runs.is_empty() {
                break;
            }
            shadow
                .commit_runs(&runs, |r| session.stream.lock().unwrap().commit_dirty(r))
                .expect("final stream runs failed");
        }
        // Exercise different page clocks across one discard. The last
        // write must survive on the VQ acknowledgement alone (board 17765).
        let ps = shadow.ps;
        let base = session.peer.pmem_base();
        let (hot, cold) = if shadow.write_epoch[0].load(Ordering::Relaxed)
            >= shadow.write_epoch[1].load(Ordering::Relaxed)
        {
            (0, ps)
        } else {
            (ps, 0)
        };
        shadow.write_live(base, hot, &[1]);
        shadow.write_live(base, hot, &[2]);
        shadow.discard(0, 2 * ps, |a, l| session.stream.lock().unwrap().discard(a, l)).unwrap();
        shadow.write_live(base, cold, &[0xa5]);
        let run = cold..cold + ps;
        shadow
            .commit_runs(std::slice::from_ref(&run), |r| {
                session.vq.lock().unwrap().commit_dirty(r, 2)
            })
            .expect("final VQ run failed");
    } else if matches!(final_commit, FinalCommit::Ordered) {
        shadow
            .commit_full(|| session.stream.lock().unwrap().commit_full(false))
            .expect("final Ordered full commit failed");
    } else {
        shadow
            .commit_full(|| session.stream.lock().unwrap().commit_full(true))
            .expect("final Durable full commit failed");
    }

    let maps_count = session.peer.maps_applied.load(Ordering::Relaxed);
    assert!(maps_count > 0, "expected real ToVmm::Map mremap/mmap activity (got {maps_count})");
    session.detach_and_verify(&daemon, disk_cell);
    if !matches!(final_commit, FinalCommit::Uploaded) {
        daemon.sync_cell(disk_cell).expect("SyncCell after Ordered commit failed");
    }

    // Cold-restore onto a brand-new daemon (empty local disk + empty ExtentCache) and verify
    // every committed byte survived.
    drop(daemon);
    let cold = TestDaemon::start_cold(root.path(), &format!("d-p{phase}-cold"));
    let taken = cold.create_cell(disk_cell.id, shadow.size(), CellKind::Disk, Some(2));
    assert_eq!(taken, disk_cell);

    let final_dir = root.path().join(format!("sess-p{phase}-cold"));
    std::fs::create_dir_all(&final_dir).unwrap();
    let final_session = AttachedSession::attach(&cold, disk_cell, budget, &final_dir, None);
    shadow.verify_cold_restored(
        final_session.peer.pmem_base(),
        final_session.attached_size,
        &format!("seed={seed:#x} phase={phase} budget={budget} cold-restore"),
    );
    final_session.detach_and_verify(&cold, disk_cell);
    drop(cold);

    assert_eq!(open_maps_refused(), 0, "ORACLE 2 VIOLATION: open_maps_refused > 0");
    eprintln!(
        "{test_name} PASSED (budget={budget}, seed={seed:#x}): \
         writes={} reads={} lookahead={} vq_small={} vq_large={} stream_ord={} stream_dur={} \
         full_scan={} discards={} discards_refused={} resizes={}",
        stats.writes.load(Ordering::Relaxed),
        stats.reads.load(Ordering::Relaxed),
        stats.lookahead_sweeps.load(Ordering::Relaxed),
        stats.commits_vq_small.load(Ordering::Relaxed),
        stats.commits_vq_large.load(Ordering::Relaxed),
        stats.commits_stream_ordered.load(Ordering::Relaxed),
        stats.commits_stream_durable.load(Ordering::Relaxed),
        stats.commits_full_scan.load(Ordering::Relaxed),
        stats.discards.load(Ordering::Relaxed),
        stats.discards_refused.load(Ordering::Relaxed),
        stats.resizes.load(Ordering::Relaxed),
    );
}

#[test]
fn fdisk_shadow_fuzz_dirty_runs_and_cold_restore() {
    run_reclaim_budget_and_cold_restore(
        "fdisk_shadow_fuzz_dirty_runs_and_cold_restore",
        limits(1 << 20, Budget::host()),
        3,
        FinalCommit::DirtyRuns,
    );
}

#[test]
fn fdisk_shadow_fuzz_reclaim_budget_0_and_cold_restore() {
    run_reclaim_budget_and_cold_restore(
        "fdisk_shadow_fuzz_reclaim_budget_0_and_cold_restore",
        limits(0, Budget::host()),
        0,
        FinalCommit::Uploaded,
    );
}

#[test]
fn fdisk_shadow_fuzz_reclaim_budget_1mib_and_cold_restore() {
    run_reclaim_budget_and_cold_restore(
        "fdisk_shadow_fuzz_reclaim_budget_1mib_and_cold_restore",
        limits(1 << 20, Budget::host()),
        1,
        FinalCommit::Ordered,
    );
}

#[test]
fn fdisk_shadow_fuzz_reclaim_budget_4mib_and_cold_restore() {
    run_reclaim_budget_and_cold_restore(
        "fdisk_shadow_fuzz_reclaim_budget_4mib_and_cold_restore",
        limits(4 << 20, Budget::host()),
        2,
        FinalCommit::Uploaded,
    );
}

/// A window past its mapping budget much of the time, as a fragmented disk's is: a discard then
/// zeroes pages in place or collapses their nodes, rather than map zeros over them (board 19798).
/// The seed says how tight: too tight for any node to be mapped by its files, or for some. Its guest
/// may leave one discard uncommitted, so that most are refused first (board 19785).
#[test]
fn fdisk_shadow_fuzz_tight_mappings_and_cold_restore() {
    let windows = 4 + (env_u64("CLADEFS_FDISK_FUZZ_SEED", DEFAULT_SEED) % 21) as usize;
    run_reclaim_budget_and_cold_restore(
        "fdisk_shadow_fuzz_tight_mappings_and_cold_restore",
        Limits { disk_pending_discards: 1, ..limits(4 << 20, Budget { memory: 1024, windows }) },
        4,
        FinalCommit::Ordered,
    );
}

// ============================================================================
// Test 2: S3 FaultProxy (Latency + 503/500/429 Windows) under Concurrent F_DISK
// ============================================================================

struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Does `work` while the guest touches the bytes at `offsets` of its window over and over, so that
/// their faults come at any moment of it. Call it with their pages locked: these are plain reads.
fn raced_by_reads<T>(
    pmem_base: usize,
    offsets: impl Iterator<Item = u64> + Clone + Send,
    work: impl FnOnce() -> T,
) -> T {
    let stop = StopOnDrop(Arc::new(AtomicBool::new(false)));
    let started = &std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let stopped = stop.0.clone();
        scope.spawn(move || {
            started.wait();
            while !stopped.load(Ordering::Acquire) {
                for offset in offsets.clone() {
                    // SAFETY: Inside the window, mapped as long as the session; any value will do.
                    unsafe { std::ptr::read_volatile((pmem_base + offset as usize) as *const u8) };
                }
            }
        });
        // Dropped as `work` ends, by a panic too: the scope waits for the reader.
        let _stop = stop;
        started.wait();
        work()
    })
}

#[test]
fn fdisk_shadow_fuzz_bucket_fault_proxy() {
    cladefs::userfaultfd_accessible().expect("/dev/userfaultfd must be accessible on Linux");
    let bucket = BucketEnv::start();
    let seed = env_u64("CLADEFS_FDISK_FUZZ_SEED", 0x5eed_b0c4_e717_3862);
    let ops_per_worker = env_u64("CLADEFS_FDISK_FUZZ_OPS", 55) as usize;
    let root = tempfile::tempdir().unwrap();
    let stats = Arc::new(FuzzStats::default());
    let shadow = Arc::new(ShadowDisk::new(INITIAL_DISK_SIZE));

    let daemon = TestDaemon::start_cold(root.path(), "proxy-a");
    let disk_cell = daemon.create_cell(0, INITIAL_DISK_SIZE, CellKind::Disk, Some(1));
    let sess_dir = root.path().join("sess-proxy");
    std::fs::create_dir_all(&sess_dir).unwrap();
    let session = AttachedSession::attach(&daemon, disk_cell, 1 << 20, &sess_dir, None);

    // Seed initial committed data so cold reads & reclaim have real extents in the bucket.
    let mut seed_rng = Rng::new(seed);
    let mut init_buf = vec![0u8; 2 << 20];
    seed_rng.fill_bytes(&mut init_buf);
    shadow.write_live(session.peer.pmem_base(), 0, &init_buf);
    shadow
        .commit_full(|| session.stream.lock().unwrap().commit_full(true))
        .expect("initial durable seed commit failed");

    // Fault-proxy controller thread cycles latency + 503/500/429 error windows while workers run.
    let stop_faults = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop_faults);
    let proxy = &bucket.proxy;
    std::thread::scope(|outer| {
        outer.spawn(move || {
            let modes = [
                (Mode::Serve, Duration::from_millis(40)),
                (Mode::Failing(Failing::Unavailable), Duration::from_millis(10)),
                (Mode::Serve, Duration::from_millis(80)),
                (Mode::INTERNAL, Duration::from_millis(10)),
                (Mode::TOO_MANY, Duration::from_millis(10)),
                (Mode::Serve, Duration::ZERO),
            ];
            let mut idx = 0usize;
            while !stop_flag.load(Ordering::Acquire) {
                let (mode, lat) = modes[idx % modes.len()];
                proxy.set_latency(lat);
                proxy.set_mode(mode);
                idx += 1;
                std::thread::sleep(Duration::from_millis(180));
            }
            proxy.set_latency(Duration::ZERO);
            proxy.set_mode(Mode::Serve);
        });
        let _stop_guard = StopOnDrop(Arc::clone(&stop_faults));

        // Inner scope runs all mock VM guest workers concurrently while the outer fault thread
        // degrades S3, then stops the fault thread as soon as workers finish.
        std::thread::scope(|workers_scope| {
            let workers = 4;
            let pmem_base = session.peer.pmem_base();
            let ps = shadow.ps;
            for wid in 0..workers {
                let shadow = Arc::clone(&shadow);
                let stream = Arc::clone(&session.stream);
                let vq = Arc::clone(&session.vq);
                let stats = Arc::clone(&stats);
                let peer = &session.peer;
                workers_scope.spawn(move || {
                    let mut rng =
                        Rng::new(seed ^ (wid as u64 + 1).wrapping_mul(0xa5a5_5a5a_1234_5678));
                    let mut scratch = vec![0u8; 5 << 20];
                    for _ in 0..ops_per_worker {
                        assert_eq!(open_maps_refused(), 0, "ORACLE 2: open_maps_refused > 0");
                        peer.check_healthy().expect("ORACLE 2: peer unhealthy during S3 faults");
                        let disk_size = shadow.size();
                        match rng.usize(10) {
                            0..=3 => {
                                let len = rng.range(1, (256 << 10).min(disk_size) + 1);
                                let off = pick_interesting_offset(&mut rng, disk_size, len, ps);
                                rng.fill_bytes(&mut scratch[..len as usize]);
                                shadow.write_live(pmem_base, off, &scratch[..len as usize]);
                                stats.writes.fetch_add(1, Ordering::Relaxed);
                            }
                            4..=5 => {
                                let len = rng.range(1, (256 << 10).min(disk_size) + 1);
                                let off = pick_interesting_offset(&mut rng, disk_size, len, ps);
                                shadow.read_and_verify_live(pmem_base, off, len, "s3-fault-read");
                                stats.reads.fetch_add(1, Ordering::Relaxed);
                            }
                            6..=7 => {
                                let runs = shadow.collect_dirty_runs(&mut rng, 3 << 20, true);
                                if !runs.is_empty() {
                                    shadow
                                        .commit_runs(&runs, |r| {
                                            vq.lock().unwrap().commit_dirty(r, 2)
                                        })
                                        .expect("ORACLE 2: CommitVq failed during S3 fault window");
                                    stats.commits_vq_small.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            8 => {
                                // >4 MiB staged Ordered commit during S3 faults.
                                let span =
                                    ((4u64 << 20) + 512 * 1024).next_multiple_of(ps).min(disk_size);
                                let off = rng.range(0, (disk_size - span) / ps + 1) * ps;
                                rng.fill_bytes(&mut scratch[..span as usize]);
                                shadow.write_live(pmem_base, off, &scratch[..span as usize]);
                                let span_range = off..off + span;
                                let runs = std::slice::from_ref(&span_range);
                                shadow
                                    .commit_runs(runs, |r| stream.lock().unwrap().commit_dirty(r))
                                    .expect(
                                        "ORACLE 2: >4MiB Ordered commit failed during S3 faults",
                                    );
                                stats.commits_stream_ordered.fetch_add(1, Ordering::Relaxed);
                            }
                            _ => {
                                let len = (64 * 1024u64).next_multiple_of(ps).min(disk_size);
                                let at = rng.range(0, (disk_size - len) / ps + 1) * ps;
                                shadow
                                    .discard(at, len, |a, l| stream.lock().unwrap().discard(a, l))
                                    .expect("ORACLE 2: DISCARD failed during S3 faults");
                                shadow.read_and_verify_live(pmem_base, at, len, "s3-post-discard");
                                stats.discards.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                });
            }
        });
        stop_faults.store(true, Ordering::Release);
    });

    // S3 is now healed: verify live coherence, issue a Durable commit (waiting for upload),
    // detach cleanly, and verify every byte survives a cold-restore onto a fresh cold daemon!
    shadow.read_and_verify_live(session.peer.pmem_base(), 0, shadow.size(), "s3-healed-live");
    shadow
        .commit_full(|| session.stream.lock().unwrap().commit_full(true))
        .expect("ORACLE 3: Durable commit failed after S3 fault window healed");
    session.detach_and_verify(&daemon, disk_cell);
    drop(daemon);

    let cold = TestDaemon::start_cold(root.path(), "proxy-cold");
    let taken = cold.create_cell(disk_cell.id, shadow.size(), CellKind::Disk, Some(2));
    assert_eq!(taken, disk_cell);
    let cold_dir = root.path().join("sess-proxy-cold");
    std::fs::create_dir_all(&cold_dir).unwrap();
    let cold_session = AttachedSession::attach(&cold, disk_cell, 1 << 20, &cold_dir, None);
    shadow.verify_cold_restored(
        cold_session.peer.pmem_base(),
        cold_session.attached_size,
        "s3-fault-proxy-cold-restore",
    );
    cold_session.detach_and_verify(&cold, disk_cell);
    assert_eq!(open_maps_refused(), 0, "ORACLE 2 VIOLATION: open_maps_refused > 0");
    eprintln!(
        "fdisk_shadow_fuzz_bucket_fault_proxy PASSED (seed={seed:#x}, proxy={:?})",
        bucket.proxy.counts()
    );
}

// ============================================================================
// Test 3: Seccomp Syscall Stalls & Transient ENOSPC Windows (Board #17396)
// ============================================================================

#[test]
fn fdisk_shadow_fuzz_syscall_stalls_and_enospc() {
    cladefs::userfaultfd_accessible().expect("/dev/userfaultfd must be accessible on Linux");
    let _bucket = BucketEnv::start();
    let seed = env_u64("CLADEFS_FDISK_FUZZ_SEED", 0x5eed_57a1_1e05_bc03);
    let ops_per_worker = env_u64("CLADEFS_FDISK_FUZZ_OPS", 40) as usize;
    let root = tempfile::tempdir().unwrap();

    // Prepare the daemon's disk directory BEFORE installing the seccomp injector so `Rule::under`
    // targets only local cell writes/syncs on the daemon's disk.
    let daemon_dir = tempfile::Builder::new().prefix("inj-a").tempdir_in(root.path()).unwrap();
    let disk_dir = daemon_dir.path().join("disk0");
    std::fs::create_dir_all(&disk_dir).unwrap();

    let stall_rule = Rule::stalled_disk().under(&disk_dir);
    let enospc_rule = Rule::no_space().under(&disk_dir);
    let injector = Injector::install([&stall_rule, &enospc_rule], seed);
    injector.exempt();

    // Start the daemon UNDER the seccomp injector so all daemon/commit/uploader threads inherit it.
    let inner = Daemon::with_host(cladefs::Host::new());
    inner.configure_disks(&[disk_dir.clone()]).unwrap();
    inner
        .start_disk_governor(DiskConfig {
            headroom: Some(DiskHeadroom::Bytes(64 << 20)),
            fixed: None,
        })
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(inner.warm_home_bucket());

    let vms = daemon_dir.path().join("vms.sock");
    let control = daemon_dir.path().join("control.sock");
    let tenants = daemon_dir.path().join("tenants");
    std::fs::create_dir(&tenants).unwrap();

    let vms_listener = UnixListener::bind(&vms).unwrap();
    let serving = Arc::clone(&inner);
    std::thread::Builder::new()
        .name("cladefsd-vms-inj".into())
        .spawn(move || serving.serve(vms_listener))
        .unwrap();

    let ctrl_listener = UnixListener::bind(&control).unwrap();
    let controlling = Arc::clone(&inner);
    std::thread::Builder::new()
        .name("cladefsd-ctrl-inj".into())
        .spawn(move || controlling.serve_control(ctrl_listener, tenants))
        .unwrap();

    let client = runtime.block_on(connect(&control)).unwrap();
    let daemon = TestDaemon { inner, vms, client: Mutex::new(client), runtime, _dir: daemon_dir };

    let shadow = Arc::new(ShadowDisk::new(INITIAL_DISK_SIZE));
    let stats = Arc::new(FuzzStats::default());
    let disk_cell = daemon.create_cell(0, INITIAL_DISK_SIZE, CellKind::Disk, Some(1));
    let sess_dir = root.path().join("sess-inj");
    std::fs::create_dir_all(&sess_dir).unwrap();
    let session = AttachedSession::attach(
        &daemon,
        disk_cell,
        1 << 20,
        &sess_dir,
        Some(Arc::clone(&injector)),
    );

    // --- Phase A: Transient disk write/sync stall windows under concurrent F_DISK load ---
    let stop_stalls = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop_stalls);
    let inj_stall = Arc::clone(&injector);
    let stall_rule_thread = stall_rule.clone();
    std::thread::scope(|outer| {
        outer.spawn(move || {
            inj_stall.exempt();
            while !stop_flag.load(Ordering::Acquire) {
                let window = inj_stall.fault(stall_rule_thread.clone());
                std::thread::sleep(Duration::from_millis(120));
                drop(window);
                std::thread::sleep(Duration::from_millis(150));
            }
        });
        let _stop_guard = StopOnDrop(Arc::clone(&stop_stalls));

        run_concurrent_phase(
            seed,
            0,
            ops_per_worker,
            4,
            &shadow,
            &session,
            &daemon,
            disk_cell,
            &stats,
            Some(&injector),
            false,
        );
        stop_stalls.store(true, Ordering::Release);
    });

    // Commit Phase A durably so all Phase A bytes are acknowledged and uploaded to S3.
    shadow
        .commit_full(|| session.stream.lock().unwrap().commit_full(true))
        .expect("ORACLE 3: Durable commit after stall phase failed");
    shadow.read_and_verify_live(session.peer.pmem_base(), 0, shadow.size(), "post-stall-live");

    // --- Phase B1: Transient ENOSPC window + recovery without restart ---
    // Write a known non-zero pattern across >4 MiB (forcing `BlockDevice::stage()` extent writes)
    // and issue a single `Durable` (`COMMIT_UPLOADED`) commit while local disk writes return
    // `ENOSPC`.
    // - Transient `ENOSPC` must NOT corrupt or silently zero live pages.
    // - Once `ENOSPC` clears, retrying `COMMIT_UPLOADED` on the healthy disk must recover without
    //   requiring a restart (`AGENTS.md` transient-faults rule).
    let mut rng = Rng::new(seed ^ 0xe05c_c000_0001_7396u64);
    let mut enospc_buf_1 = vec![0u8; 5 << 20];
    rng.fill_bytes(&mut enospc_buf_1);
    let enospc_off_1 = (NODE_BYTES + shadow.ps).next_multiple_of(shadow.ps);
    shadow.write_live(session.peer.pmem_base(), enospc_off_1, &enospc_buf_1);

    let fault_win_1 = injector.fault(enospc_rule.clone());
    let durable_res_1 = shadow.commit_full(|| session.stream.lock().unwrap().commit_full(true));
    let failed_syscalls_1 = fault_win_1.failed().total();
    drop(fault_win_1);
    eprintln!(
        "fdisk_shadow_fuzz_syscall_stalls_and_enospc: Phase B1 ENOSPC injected {failed_syscalls_1} \
         failures; durable_res_1={durable_res_1:?}"
    );
    assert!(
        failed_syscalls_1 > 0,
        "expected seccomp ENOSPC window to fail at least one daemon disk write"
    );
    shadow.read_and_verify_live(session.peer.pmem_base(), 0, shadow.size(), "post-enospc-b1-live");
    if let Err(err) = durable_res_1 {
        assert_eq!(
            err,
            Errno::ENOSPC,
            "ORACLE 3 VIOLATION: transient ENOSPC must stay ENOSPC (not {err:?})"
        );
        // Transient fault healed: retry Durable commit without restart and verify it succeeds!
        shadow
            .commit_full(|| session.stream.lock().unwrap().commit_full(true))
            .expect("ORACLE 3 VIOLATION: Durable commit did not recover after transient ENOSPC");
    }

    // --- Phase B2: Transient ENOSPC followed immediately by disconnect & cold-restore ---
    // Write a second >4 MiB pattern at a different non-2MiB-aligned offset, inject `ENOSPC` on
    // a single `COMMIT_UPLOADED` RPC, then immediately tear down and cold-restore onto a brand-new
    // cold daemon WITHOUT retrying:
    // - Every previously acknowledged byte (all of Phase A + Phase B1 outside `enospc_range_2`)
    //   MUST survive cold-restore identically (zero silent rollback!).
    // - Inside `enospc_range_2`: if `durable_res_2` succeeded, every byte must equal
    //   `enospc_buf_2`; if it returned `Err(_)`, every page must equal either the previous
    //   acknowledged Phase B1 page or `enospc_buf_2` (never silent zeros or torn corruption).
    let mut enospc_buf_2 = vec![0u8; 5 << 20];
    rng.fill_bytes(&mut enospc_buf_2);
    let enospc_off_2 = (4 * NODE_BYTES + 3 * shadow.ps).next_multiple_of(shadow.ps);
    let enospc_range_2 = enospc_off_2..enospc_off_2 + (enospc_buf_2.len() as u64);
    shadow.write_live(session.peer.pmem_base(), enospc_off_2, &enospc_buf_2);

    let fault_win_2 = injector.fault(enospc_rule.clone());
    let durable_res_2 = shadow.commit_full(|| session.stream.lock().unwrap().commit_full(true));
    let failed_syscalls_2 = fault_win_2.failed().total();
    drop(fault_win_2);
    eprintln!(
        "fdisk_shadow_fuzz_syscall_stalls_and_enospc: Phase B2 ENOSPC injected {failed_syscalls_2} \
         failures; durable_res_2={durable_res_2:?}"
    );
    assert!(
        failed_syscalls_2 > 0,
        "expected Phase B2 ENOSPC window to fail at least one daemon disk write"
    );
    shadow.read_and_verify_live(session.peer.pmem_base(), 0, shadow.size(), "post-enospc-b2-live");

    let _teardown_res = session.teardown_best_effort(&daemon, disk_cell);
    drop(daemon);

    let cold = TestDaemon::start_cold(root.path(), "inj-cold");
    let taken = cold.create_cell(disk_cell.id, shadow.size(), CellKind::Disk, Some(2));
    assert_eq!(taken, disk_cell);
    let cold_dir = root.path().join("sess-inj-cold");
    std::fs::create_dir_all(&cold_dir).unwrap();
    let cold_session =
        AttachedSession::attach(&cold, disk_cell, 1 << 20, &cold_dir, Some(Arc::clone(&injector)));

    if durable_res_2.is_ok() {
        shadow.verify_cold_restored(
            cold_session.peer.pmem_base(),
            cold_session.attached_size,
            "post-enospc-b2-acknowledged-cold-restore",
        );
    } else {
        let len = cold_session.attached_size as usize;
        let ledger = shadow.ledger.lock().unwrap();
        assert_eq!(
            cold_session.attached_size, ledger.committed_size,
            "ORACLE 3 VIOLATION (post-enospc-b2): restored size mismatch"
        );
        let mut restored = vec![0u8; len];
        // SAFETY: `0..len` lies within `0..WINDOW_LEN` of the freshly attached `pmem` mapping.
        unsafe {
            std::ptr::copy_nonoverlapping(
                cold_session.peer.pmem_base() as *const u8,
                restored.as_mut_ptr(),
                len,
            );
        }
        let ps_usize = shadow.ps as usize;
        for page_off in (0..len).step_by(ps_usize) {
            let page_end = page_off + ps_usize;
            let got = &restored[page_off..page_end];
            let prev = &ledger.committed[page_off..page_end];
            if (page_off as u64) >= enospc_range_2.start && (page_end as u64) <= enospc_range_2.end
            {
                let rel = page_off - (enospc_range_2.start as usize);
                let attempted = &enospc_buf_2[rel..rel + ps_usize];
                assert!(
                    got == prev || got == attempted,
                    "ORACLE 3 VIOLATION (post-enospc-b2): unacknowledged ENOSPC page at \
                     {page_off:#x} is neither prior acknowledged state nor attempted write"
                );
            } else {
                assert_eq!(
                    got, prev,
                    "ORACLE 3 VIOLATION (post-enospc-b2): previously acknowledged page at \
                     {page_off:#x} was silently rolled back or corrupted after transient ENOSPC"
                );
            }
        }
    }
    cold_session.detach_and_verify(&cold, disk_cell);
    assert_eq!(open_maps_refused(), 0, "ORACLE 2 VIOLATION: open_maps_refused > 0");
    eprintln!("fdisk_shadow_fuzz_syscall_stalls_and_enospc PASSED (seed={seed:#x})");
}

// ============================================================================
// Test 4: Host MM Gremlin (MADV_COLD / MADV_PAGEOUT / MADV_COLLAPSE / WILLNEED)
// ============================================================================

/// Linux `madvise(2)` advice values (from `include/uapi/asm-generic/mman-common.h`).
const MADV_COLD: libc::c_int = 20;
const MADV_PAGEOUT: libc::c_int = 21;
const MADV_POPULATE_READ: libc::c_int = 22;
const MADV_COLLAPSE: libc::c_int = 25;

#[derive(Default)]
struct GremlinStats {
    cold_ok: AtomicU64,
    pageout_ok: AtomicU64,
    /// Resident pages that actually transitioned resident -> non-resident across `MADV_PAGEOUT`
    /// (`mincore(2)` before=1, after=0).
    evicted_pages: AtomicU64,
    /// Pages observed with Linux pagemap bit 62 (`PAGE_SWAPPED`) immediately after `MADV_PAGEOUT`.
    swapped_pages: AtomicU64,
    /// Non-resident pages that actually transitioned `0 -> 1` across `MADV_POPULATE_READ`
    /// (`mincore(2)` before=0, after=1), proving real kernel-driven fault-in over `userfaultfd`.
    populated_pages: AtomicU64,
    collapse_ok: AtomicU64,
    willneed_ok: AtomicU64,
    populate_ok: AtomicU64,
    transient_err: AtomicU64,
    /// Bytes of the daemon's cache evicted, the disk's among them, while the guest used it.
    cache_evicted: AtomicU64,
}

fn host_has_active_swap() -> bool {
    std::fs::read_to_string("/proc/swaps")
        .map(|s| s.lines().skip(1).any(|line| !line.trim().is_empty()))
        .unwrap_or(false)
}

/// Counts pages in `[addr, addr + pages * ps)` that have the Linux `/proc/self/pagemap` swapped
/// bit (bit 62) set.
fn count_swapped_pagemap(pagemap: &File, addr: usize, pages: usize, ps: usize) -> u64 {
    use std::os::unix::fs::FileExt as _;
    let mut raw = vec![0u8; pages * 8];
    let byte_off = ((addr / ps) as u64) * 8;
    if pagemap.read_exact_at(&mut raw, byte_off).is_err() {
        return 0;
    }
    raw.chunks_exact(8)
        .filter(|chunk| {
            let entry = u64::from_ne_bytes(chunk[..8].try_into().unwrap());
            (entry & (1u64 << 62)) != 0
        })
        .count() as u64
}

/// Continuously disturbs the live `F_DISK` DAX window with host-side `process_madvise`-able MM
/// operations (`MADV_COLD`, `MADV_PAGEOUT`, `MADV_COLLAPSE`, `MADV_WILLNEED`, `MADV_POPULATE_READ`)
/// while concurrent guest workers read, write, commit, discard, resize, and trigger private-page
/// reclaim. And it evicts the daemon's cache, which the window maps, as the governor does on a host
/// short of memory: the guest comes back to pages of nodes it mapped long ago, beside those a
/// reclaim or a discard holds writes back to.
///
/// Measures real kernel MM state transitions (`mincore` residency drops and `/proc/self/pagemap`
/// swap entries after `MADV_PAGEOUT`), asserting real evictions (and real swap-outs whenever the
/// host has active swap) rather than merely counting `madvise() == 0`. Every disturbance must
/// remain invisible to the existing live-coherence and cold-restore shadow oracles.
#[test]
fn fdisk_shadow_fuzz_mm_gremlin() {
    cladefs::userfaultfd_accessible().expect("/dev/userfaultfd must be accessible on Linux");
    let _bucket = BucketEnv::start();
    let seed = env_u64("CLADEFS_FDISK_FUZZ_SEED", 0x5eed_99e3_11a0_0004);
    let ops_per_worker = env_u64("CLADEFS_FDISK_FUZZ_OPS", 55) as usize;
    let workers = env_u64("CLADEFS_FDISK_FUZZ_WORKERS", 4).clamp(2, 8) as usize;
    let root = tempfile::tempdir().unwrap();
    let stats = Arc::new(FuzzStats::default());
    let gremlin_stats = Arc::new(GremlinStats::default());
    let shadow = Arc::new(ShadowDisk::new(INITIAL_DISK_SIZE));

    // Pre-seed the first 2 MiB with non-zero committed data and reattach on a fresh cold daemon so
    // those offsets start as UFFD-registered `Entry::Lazy` (never anonymous `Entry::Zeros`).
    const SEED_BYTES: usize = 2 << 20;
    let seed_daemon = TestDaemon::start_cold(root.path(), "gremlin-seed");
    let disk_cell = seed_daemon.create_cell(0, INITIAL_DISK_SIZE, CellKind::Disk, Some(1));
    let seed_dir = root.path().join("sess-gremlin-seed");
    std::fs::create_dir_all(&seed_dir).unwrap();
    let seed_session = AttachedSession::attach(&seed_daemon, disk_cell, 4 << 20, &seed_dir, None);
    let mut seed_buf = vec![0u8; SEED_BYTES];
    for (i, b) in seed_buf.iter_mut().enumerate() {
        *b = ((i.wrapping_mul(31) ^ (i >> 8) ^ 0xa5) as u8).max(1);
    }
    shadow.write_live(seed_session.peer.pmem_base(), 0, &seed_buf);
    shadow
        .commit_full(|| seed_session.stream.lock().unwrap().commit_full(true))
        .expect("initial MM gremlin seed commit failed");
    seed_session.detach_and_verify(&seed_daemon, disk_cell);
    drop(seed_daemon);

    let daemon = TestDaemon::start_cold(root.path(), "gremlin-a");
    let taken = daemon.create_cell(disk_cell.id, INITIAL_DISK_SIZE, CellKind::Disk, Some(2));
    assert_eq!(taken, disk_cell);
    let sess_dir = root.path().join("sess-gremlin");
    std::fs::create_dir_all(&sess_dir).unwrap();
    // Tight 1 MiB reclaim budget forces constant compare-then-drop reclaim alongside MM disturbances.
    let session = AttachedSession::attach(&daemon, disk_cell, 1 << 20, &sess_dir, None);
    assert_eq!(session.attached_size, INITIAL_DISK_SIZE);

    let pmem_base = session.peer.pmem_base();
    let ps = shadow.ps;
    let ps_usize = ps as usize;

    // Controlled pre-phase witness: call `MADV_POPULATE_READ` on a known seeded `Entry::Lazy` range
    // before any worker starts, proving the kernel faults through `userfaultfd` (triggering a real
    // `ToVmm::Map` + non-zero page install) rather than populating unregistered `Entry::Zeros`.
    const PROBE_PAGES: usize = 16;
    let probe_len = PROBE_PAGES * ps_usize;
    let mut probe_before = vec![0u8; PROBE_PAGES];
    let mut probe_after = vec![0u8; PROBE_PAGES];
    let maps_before = session.peer.maps_applied.load(Ordering::Relaxed);
    // SAFETY: `[pmem_base, pmem_base + probe_len)` is page-aligned inside `WINDOW_LEN`.
    let before_rc = unsafe {
        libc::mincore(pmem_base as *mut libc::c_void, probe_len, probe_before.as_mut_ptr())
    };
    assert_eq!(before_rc, 0, "controlled pre-phase mincore(before) failed");
    assert!(
        probe_before.iter().any(|&b| (b & 1) == 0),
        "expected cold-attached seeded Entry::Lazy range to start non-resident"
    );
    // SAFETY: Same live page-aligned range inside `WINDOW_LEN`.
    let pop_rc =
        unsafe { libc::madvise(pmem_base as *mut libc::c_void, probe_len, MADV_POPULATE_READ) };
    assert_eq!(
        pop_rc,
        0,
        "controlled MADV_POPULATE_READ on UFFD-registered Entry::Lazy range failed: {}",
        io::Error::last_os_error()
    );
    // SAFETY: Same live page-aligned range inside `WINDOW_LEN`.
    let after_rc = unsafe {
        libc::mincore(pmem_base as *mut libc::c_void, probe_len, probe_after.as_mut_ptr())
    };
    assert_eq!(after_rc, 0, "controlled pre-phase mincore(after) failed");
    let probe_populated = probe_before
        .iter()
        .zip(&probe_after)
        .filter(|&(&b, &a)| (b & 1) == 0 && (a & 1) == 1)
        .count();
    let maps_after = session.peer.maps_applied.load(Ordering::Relaxed);
    assert!(
        probe_populated > 0 && maps_after > maps_before,
        "controlled MADV_POPULATE_READ did not fault through userfaultfd \
         (probe_populated={probe_populated}, maps_before={maps_before}, maps_after={maps_after})"
    );
    shadow.read_and_verify_live(pmem_base, 0, probe_len as u64, "mm-gremlin-uffd-probe");
    let has_swap = host_has_active_swap();
    let pagemap = File::open("/proc/self/pagemap").ok();
    let has_pagemap = pagemap.is_some();
    let stop_gremlin = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop_gremlin);
    let gstats = Arc::clone(&gremlin_stats);
    let shadow_for_gremlin = Arc::clone(&shadow);
    let host = daemon.inner.host();

    std::thread::scope(|outer| {
        outer.spawn(move || {
            let mut rng = Rng::new(seed ^ 0x6772_656d_6c69_6e01u64);
            let mut before = vec![0u8; 64];
            let mut after = vec![0u8; 64];
            while !stop_flag.load(Ordering::Acquire) {
                let disk_size = shadow_for_gremlin.size().min(WINDOW_LEN);
                if rng.chance(1, 8) {
                    let most = rng.range(1, 9) << 20;
                    let evicted = host.cache().evict_least_used(None, |evicted| evicted >= most);
                    gstats.cache_evicted.fetch_add(evicted, Ordering::Relaxed);
                }
                let kind = rng.usize(6);
                let (off, len, advice, counter) = match kind {
                    0 => {
                        let span = (rng.range(1, 33) * ps).min(disk_size);
                        let at = rng.range(0, (disk_size - span) / ps + 1) * ps;
                        (at, span, MADV_COLD, &gstats.cold_ok)
                    }
                    1 | 2 => {
                        let span = (rng.range(1, 33) * ps).min(disk_size);
                        let at = rng.range(0, (disk_size - span) / ps + 1) * ps;
                        (at, span, MADV_PAGEOUT, &gstats.pageout_ok)
                    }
                    3 => {
                        // 2 MiB-aligned range for synchronous THP collapse attempts.
                        let aligned_max = (disk_size / THP_BYTES) * THP_BYTES;
                        let span = THP_BYTES.min(aligned_max.max(ps));
                        let at = if aligned_max >= THP_BYTES {
                            rng.range(0, aligned_max / THP_BYTES) * THP_BYTES
                        } else {
                            0
                        };
                        (at, span, MADV_COLLAPSE, &gstats.collapse_ok)
                    }
                    4 => {
                        let span = (rng.range(1, 33) * ps).min(disk_size);
                        let at = rng.range(0, (disk_size - span) / ps + 1) * ps;
                        (at, span, libc::MADV_WILLNEED, &gstats.willneed_ok)
                    }
                    _ => {
                        let span = (rng.range(1, 17) * ps).min(disk_size);
                        let at = rng.range(0, (disk_size - span) / ps + 1) * ps;
                        (at, span, MADV_POPULATE_READ, &gstats.populate_ok)
                    }
                };
                let target_addr = pmem_base + off as usize;
                let pages = (len as usize) / ps_usize;
                let measure_residency =
                    matches!(advice, MADV_PAGEOUT | MADV_POPULATE_READ) && pages <= before.len();
                let had_before = if measure_residency {
                    // SAFETY: `[target_addr, target_addr + len)` is page-aligned and stays inside
                    // the process's live `WINDOW_LEN` reservation while `session` is alive.
                    let rc = unsafe {
                        libc::mincore(
                            target_addr as *mut libc::c_void,
                            len as usize,
                            before.as_mut_ptr(),
                        )
                    };
                    rc == 0
                } else {
                    false
                };
                // SAFETY: `[target_addr, target_addr + len)` is page-aligned and stays inside
                // the process's live `WINDOW_LEN` reservation for the lifetime of `session`,
                // which outlives this scoped thread.
                let rc = unsafe {
                    libc::madvise(target_addr as *mut libc::c_void, len as usize, advice)
                };
                if rc == 0 {
                    counter.fetch_add(1, Ordering::Relaxed);
                    if had_before {
                        // SAFETY: Same live page-aligned range as above.
                        let after_rc = unsafe {
                            libc::mincore(
                                target_addr as *mut libc::c_void,
                                len as usize,
                                after.as_mut_ptr(),
                            )
                        };
                        if after_rc == 0 {
                            if advice == MADV_PAGEOUT {
                                let evicted = before[..pages]
                                    .iter()
                                    .zip(&after[..pages])
                                    .filter(|&(&b, &a)| (b & 1) == 1 && (a & 1) == 0)
                                    .count() as u64;
                                if evicted > 0 {
                                    gstats.evicted_pages.fetch_add(evicted, Ordering::Relaxed);
                                }
                            } else if advice == MADV_POPULATE_READ {
                                let populated = before[..pages]
                                    .iter()
                                    .zip(&after[..pages])
                                    .filter(|&(&b, &a)| (b & 1) == 0 && (a & 1) == 1)
                                    .count() as u64;
                                if populated > 0 {
                                    gstats.populated_pages.fetch_add(populated, Ordering::Relaxed);
                                }
                            }
                        }
                        if advice == MADV_PAGEOUT
                            && let Some(pm) = &pagemap
                        {
                            let swapped = count_swapped_pagemap(pm, target_addr, pages, ps_usize);
                            if swapped > 0 {
                                gstats.swapped_pages.fetch_add(swapped, Ordering::Relaxed);
                            }
                        }
                    }
                } else {
                    gstats.transient_err.fetch_add(1, Ordering::Relaxed);
                }
                std::thread::yield_now();
            }
        });
        let _stop_guard = StopOnDrop(Arc::clone(&stop_gremlin));

        run_concurrent_phase(
            seed,
            3,
            ops_per_worker,
            workers,
            &shadow,
            &session,
            &daemon,
            disk_cell,
            &stats,
            None,
            true,
        );
        stop_gremlin.store(true, Ordering::Release);
    });

    let cold_ok = gremlin_stats.cold_ok.load(Ordering::Relaxed);
    let pageout_ok = gremlin_stats.pageout_ok.load(Ordering::Relaxed);
    let evicted_pages = gremlin_stats.evicted_pages.load(Ordering::Relaxed);
    let swapped_pages = gremlin_stats.swapped_pages.load(Ordering::Relaxed);
    let populated_pages = gremlin_stats.populated_pages.load(Ordering::Relaxed);
    let collapse_ok = gremlin_stats.collapse_ok.load(Ordering::Relaxed);
    let willneed_ok = gremlin_stats.willneed_ok.load(Ordering::Relaxed);
    let populate_ok = gremlin_stats.populate_ok.load(Ordering::Relaxed);
    let transient_err = gremlin_stats.transient_err.load(Ordering::Relaxed);
    let cache_evicted = gremlin_stats.cache_evicted.load(Ordering::Relaxed);
    eprintln!(
        "fdisk_shadow_fuzz_mm_gremlin: has_swap={has_swap} evicted_pages={evicted_pages} \
         swapped_pages={swapped_pages} populated_pages={populated_pages} cold={cold_ok} \
         pageout={pageout_ok} collapse={collapse_ok} willneed={willneed_ok} \
         populate={populate_ok} transient_err={transient_err} cache_evicted={cache_evicted}"
    );
    assert!(cache_evicted > 0, "MM gremlin evicted nothing of the daemon's cache");
    // Measure actual kernel MM transitions (not just `madvise == 0`) so the test cannot silently
    // pass without disturbing live window pages.
    assert!(
        populated_pages > 0,
        "MM gremlin observed 0 mincore page fault-ins across {populate_ok} MADV_POPULATE_READ calls"
    );
    if has_swap {
        assert!(
            evicted_pages > 0,
            "host has active swap (/proc/swaps), but MM gremlin observed 0 mincore page evictions \
             across {pageout_ok} MADV_PAGEOUT calls"
        );
        if has_pagemap {
            assert!(
                swapped_pages > 0,
                "host has active swap (/proc/swaps), but MM gremlin observed 0 swapped window \
                 pages in /proc/self/pagemap across {pageout_ok} MADV_PAGEOUT calls"
            );
        }
    } else {
        eprintln!(
            "fdisk_shadow_fuzz_mm_gremlin: /proc/swaps has no active swap; swap-backed \
             MADV_PAGEOUT eviction assertions skipped on this host"
        );
    }

    // Durable commit + cold-restore onto a fresh daemon to prove no dirty state was lost to
    // pageout/swap or kernel MM disturbances.
    shadow
        .commit_full(|| session.stream.lock().unwrap().commit_full(true))
        .expect("ORACLE 3: Durable commit failed after MM gremlin phase");
    session.detach_and_verify(&daemon, disk_cell);
    drop(daemon);

    let cold = TestDaemon::start_cold(root.path(), "gremlin-cold");
    let taken = cold.create_cell(disk_cell.id, shadow.size(), CellKind::Disk, Some(3));
    assert_eq!(taken, disk_cell);
    let cold_dir = root.path().join("sess-gremlin-cold");
    std::fs::create_dir_all(&cold_dir).unwrap();
    let cold_session = AttachedSession::attach(&cold, disk_cell, 1 << 20, &cold_dir, None);
    shadow.verify_cold_restored(
        cold_session.peer.pmem_base(),
        cold_session.attached_size,
        "mm-gremlin-cold-restore",
    );
    cold_session.detach_and_verify(&cold, disk_cell);
    assert_eq!(open_maps_refused(), 0, "ORACLE 2 VIOLATION: open_maps_refused > 0");
    eprintln!("fdisk_shadow_fuzz_mm_gremlin PASSED (seed={seed:#x})");
}

/// Deterministic regression test for THP split zero-page deduplication (`PAGE_IS_PFNZERO`):
/// on Linux 6.12+ (`try_to_map_unused_to_zeropage`, commit `b1f202060afe`), splitting a 2 MiB
/// anonymous THP via `MADV_COLD` / `MADV_PAGEOUT` remaps all-zero 4 KiB subpages to the shared
/// kernel `ZERO_PAGE`. Every `cladefsd` path that scans private pages against `BlockDevice` must
/// treat `PAGE_IS_PFNZERO` pages backed by non-hole committed extents as differing from storage:
///
/// 1. `verify_reclaim_candidates` (ORACLE 1): must not declare the node clean and remap it to
///    `Entry::Lazy`, which would resurrect stale pre-zero committed bytes on the next read.
/// 2. `verify_disk_dax_incremental`: must report the uncommitted zero-overwrite mismatch.
/// 3. Full `PAGEMAP_SCAN` commit (`guest_runs: None`, ORACLE 3): must durably commit the zeros.
/// 4. `> 4 MiB` `commit_runs` (`LARGE_DIRTY_CLAIM_BYTES`): must not drop guest-claimed zero pages.
/// 5. A discard past the mapping budget, which zeroes pages in place, must preserve the
///    `PAGE_IS_PFNZERO` pages around them rather than restoring stale `BlockDevice` bytes.
#[test]
fn fdisk_thp_split_zero_page_preserves_reclaim_commit_and_verify() {
    cladefs::userfaultfd_accessible().expect("/dev/userfaultfd must be accessible on Linux");
    let _bucket = BucketEnv::start();
    let root = tempfile::tempdir().unwrap();
    let ps = page_size();
    let ps_usize = ps as usize;

    let daemon = TestDaemon::start_cold(root.path(), "thp-zero-a");
    let disk_cell = daemon.create_cell(0, INITIAL_DISK_SIZE, CellKind::Disk, Some(1));
    let sess_dir = root.path().join("sess-thp-zero");
    std::fs::create_dir_all(&sess_dir).unwrap();
    // `disk_private_bytes = 0` runs synchronous `reclaim_disk_private_sync` at the end of every
    // commit, deterministically exercising `verify_reclaim_candidates` on demand.
    let session = AttachedSession::attach(&daemon, disk_cell, 0, &sess_dir, None);
    let shadow = ShadowDisk::new(INITIAL_DISK_SIZE);
    let pmem_base = session.peer.pmem_base();

    // Pick a 2 MiB-aligned host VA inside the initial `Entry::Zeros` window.
    let thp_va = ((pmem_base as u64) + THP_BYTES).next_multiple_of(THP_BYTES);
    let thp_off = thp_va - (pmem_base as u64);
    assert!(thp_off + THP_BYTES <= INITIAL_DISK_SIZE);

    // As the daemon's scan has it, not `/proc/self/pagemap`'s bits, which call the huge zero page a
    // file's (board 20187).
    let zero_pages = |va: u64, len: u64| {
        fuzz_hooks::zero_page_runs(va, va + len).expect("scanning /proc/self/pagemap")
    };
    let is_shared_zero_page = |va: u64| !zero_pages(va, ps).is_empty();
    // Drops the all-zero `Entry::Zeros` span `[va, va + len)` and reads each of its pages, which
    // maps the shared `ZERO_PAGE` (`PAGE_IS_PFNZERO`) on every Linux kernel: the huge one where the
    // span is a whole 2 MiB and the host maps it.
    let drop_to_shared_zero_pages = |va: u64, len: u64, label: &str| {
        // SAFETY: Page-aligned `Entry::Zeros` subrange inside the live `WINDOW_LEN` mapping;
        // dropping all-zero private pages and faulting them read-only installs `ZERO_PAGE`.
        unsafe {
            let dn = libc::madvise(va as *mut libc::c_void, len as usize, libc::MADV_DONTNEED);
            assert_eq!(dn, 0, "MADV_DONTNEED ({label}) failed: {}", io::Error::last_os_error());
            let mut off = 0u64;
            while off < len {
                let b = std::ptr::read_volatile((va + off) as *const u8);
                assert_eq!(b, 0, "expected zero byte after MADV_DONTNEED ({label})");
                off += ps;
            }
        }
        assert_eq!(
            zero_pages(va, len),
            [va..va + len],
            "expected shared ZERO_PAGE after MADV_DONTNEED ({label}): {}",
            describe_vma_and_pagemap(va)
        );
    };
    // Deterministically transition an all-zero `Entry::Zeros` span `[va, va + len)` into shared
    // `ZERO_PAGE` (`PAGE_IS_PFNZERO`) PTEs:
    // - First attempts the real Linux 6.12+ THP split path (`MADV_COLD(va, ps)`).
    // - If best-effort THP allocation did not occur (e.g. THP disabled, memory fragmented, or
    //   kernel < 6.12 without `try_to_map_unused_to_zeropage`), falls back to
    //   `drop_to_shared_zero_pages`.
    // Returns `true` when the real `MADV_COLD` THP split path itself produced `ZERO_PAGE`.
    let force_shared_zero_pages = |va: u64, len: u64, label: &str| -> bool {
        // SAFETY: Page-aligned address inside the live `WINDOW_LEN` mapping.
        let rc = unsafe { libc::madvise(va as *mut libc::c_void, ps_usize, MADV_COLD) };
        assert_eq!(rc, 0, "MADV_COLD ({label}) failed: {}", io::Error::last_os_error());
        if is_shared_zero_page(va) {
            return true;
        }
        drop_to_shared_zero_pages(va, len, label);
        false
    };

    // --- Part 1: Reclaim (ORACLE 1) + VerifyDiskDax + Full PAGEMAP_SCAN commit (ORACLE 3) ---
    // 1. Write `0xBB` across the entire 2 MiB THP (`thp_off..thp_off + 2 MiB`) and pick a full
    //    680 KiB node (`first_full_node`) strictly inside it.
    // 2. Commit `[node_start..sentinel_off]`, leaving only the last 4 KiB page (`sentinel_off`)
    //    uncommitted so `budget = 0` reclaim sees a modified page and keeps the 2 MiB THP intact
    //    in `Entry::Zeros`.
    // 3. Overwrite `[node_start..sentinel_off]` with all zeros (uncommitted) and transition
    //    `[node_start..sentinel_off]` to the shared `ZERO_PAGE` (`PAGE_IS_PFNZERO`), leaving
    //    `sentinel_off` private (`0xBB`).
    // 4. Commit only `[sentinel_off..node_end]` so `sentinel_off` matches `BlockDevice` and
    //    synchronous `budget = 0` reclaim immediately verifies `first_full_node`.
    let nonzero_2m = vec![0xBBu8; THP_BYTES as usize];
    shadow.write_live(pmem_base, thp_off, &nonzero_2m);
    let first_full_node = thp_off.div_ceil(NODE_BYTES);
    let node_start = first_full_node * NODE_BYTES;
    let node_end = node_start + NODE_BYTES;
    assert!(
        node_start >= thp_off && node_end <= thp_off + THP_BYTES,
        "expected a full 680 KiB node inside the 2 MiB THP"
    );
    let sentinel_off = node_end - ps;
    let zero_len = sentinel_off - node_start;

    shadow
        .commit_runs(&[node_start..sentinel_off], |runs| {
            session.stream.lock().unwrap().commit_dirty(runs)
        })
        .expect("setup commit of node prefix failed");

    // Overwrite `node_start..sentinel_off` with all zeros (uncommitted!), keeping `sentinel_off`
    // non-zero (`0xBB`).
    let zeros = vec![0u8; zero_len as usize];
    shadow.write_live(pmem_base, node_start, &zeros);

    let via_thp_split =
        force_shared_zero_pages((pmem_base as u64) + node_start, zero_len, "part1-reclaim");
    eprintln!(
        "fdisk_thp_split_zero_page: node={first_full_node} {node_start:#x}..{node_end:#x} \
         via_thp_split={via_thp_split}"
    );

    // Commit ONLY `sentinel_off` so `sentinel_off` matches `BlockDevice` and synchronous
    // `budget = 0` reclaim immediately verifies `first_full_node`.
    shadow
        .commit_runs(&[sentinel_off..node_end], |runs| {
            session.stream.lock().unwrap().commit_dirty(runs)
        })
        .expect("sentinel commit failed");

    // ORACLE 1: `node_start..sentinel_off` must still read as all zeros (not reclaimed & reverted
    // to stale committed `0xBB`)!
    shadow.read_and_verify_live(pmem_base, node_start, NODE_BYTES, "thp-zero-after-reclaim");

    // Verify `VerifyDiskDax` detects the exact uncommitted mismatch count: all `THP_BYTES / ps`
    // pages minus the 1 committed `sentinel_off` page (342 surrounding uncommitted `0xBB` pages
    // plus all 169 `PAGE_IS_PFNZERO` zero-overwrite pages = 511 on 4 KiB hosts). Asserting the
    // exact total ensures surrounding private pages cannot mask missed `PAGE_IS_PFNZERO` pages.
    let expected_mismatched = (THP_BYTES / ps) - 1;
    let report = daemon
        .verify_disk_dax(disk_cell, true)
        .expect("verify_disk_dax(allow_mismatch=true) RPC failed");
    assert_eq!(
        report.mismatched_pages,
        expected_mismatched,
        "VerifyDiskDax missed PAGE_IS_PFNZERO divergence: expected exact {expected_mismatched} \
         mismatched pages (including {} PAGE_IS_PFNZERO pages), got {report:?}",
        zero_len / ps,
    );

    // Full `PAGEMAP_SCAN` commit (`guest_runs: None`) must durably commit the `PAGE_IS_PFNZERO`
    // zero overwrite so `VerifyDiskDax` reports 0 mismatches and cold-restore reads zeros.
    shadow
        .commit_full(|| session.stream.lock().unwrap().commit_full(true))
        .expect("full PAGEMAP_SCAN commit after THP split failed");
    let clean_report = daemon
        .verify_disk_dax(disk_cell, false)
        .expect("verify_disk_dax(allow_mismatch=false) after full commit failed");
    assert_eq!(
        clean_report.mismatched_pages, 0,
        "expected 0 mismatches after full PAGEMAP_SCAN commit, got {clean_report:?}"
    );

    session.detach_and_verify(&daemon, disk_cell);

    // --- Part 2: > 4 MiB `commit_runs` (`LARGE_DIRTY_CLAIM_BYTES`) with `PAGE_IS_PFNZERO` ---
    // Reuse the same warm daemon with a fresh disk cell and a 16 MiB budget so all three 2 MiB
    // THPs stay resident in `Entry::Zeros` until we explicitly commit via `commit_dirty`.
    let disk_cell2 = daemon.create_cell(0, INITIAL_DISK_SIZE, CellKind::Disk, Some(1));
    let sess2_dir = root.path().join("sess-thp-zero-large");
    std::fs::create_dir_all(&sess2_dir).unwrap();
    let session2 = AttachedSession::attach(&daemon, disk_cell2, 16 << 20, &sess2_dir, None);
    let shadow2 = ShadowDisk::new(INITIAL_DISK_SIZE);
    let pmem_base2 = session2.peer.pmem_base();
    let thp_va2 = ((pmem_base2 as u64) + THP_BYTES).next_multiple_of(THP_BYTES);
    let thp_off2 = thp_va2 - (pmem_base2 as u64);
    let large_len = 3 * THP_BYTES; // 6 MiB > LARGE_DIRTY_CLAIM_BYTES (4 MiB)
    assert!(thp_off2 + large_len <= INITIAL_DISK_SIZE);

    let nonzero_6m = vec![0xCCu8; large_len as usize];
    shadow2.write_live(pmem_base2, thp_off2, &nonzero_6m);
    shadow2
        .commit_runs(&[thp_off2..thp_off2 + large_len], |runs| {
            session2.stream.lock().unwrap().commit_dirty_durable(runs)
        })
        .expect("initial 6 MiB non-zero commit failed");

    // Overwrite all 6 MiB with zeros and transition each 2 MiB THP to `PAGE_IS_PFNZERO`: the second
    // to the huge zero page where the host maps one, whatever its THP split does. Where it doesn't
    // (`use_zero_page` 0), a read of a dropped THP makes a private one, which only a split undoes.
    let has_huge_zero_page =
        std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/use_zero_page")
            .is_ok_and(|on| on.trim() == "1");
    let zeros_6m = vec![0u8; large_len as usize];
    shadow2.write_live(pmem_base2, thp_off2, &zeros_6m);
    for t in 0..3u64 {
        let va = thp_va2 + t * THP_BYTES;
        let label = format!("part2-thp-{t}");
        if t == 1 && has_huge_zero_page {
            drop_to_shared_zero_pages(va, THP_BYTES, &label);
        } else {
            force_shared_zero_pages(va, THP_BYTES, &label);
        }
    }

    // Commit the 6 MiB range via `commit_dirty` (> LARGE_DIRTY_CLAIM_BYTES), then flush durable
    // via `sync_cell` (NOT `commit_full`, so only the `commit_dirty` path writes these runs!).
    shadow2
        .commit_runs(&[thp_off2..thp_off2 + large_len], |runs| {
            session2.stream.lock().unwrap().commit_dirty(runs)
        })
        .expect("6 MiB zero commit_dirty failed");
    daemon.sync_cell(disk_cell2).expect("sync_cell after 6 MiB zero commit failed");
    session2.detach_and_verify(&daemon, disk_cell2);

    // --- Part 3: an over-budget discard inside `Entry::Zeros` preserves `PAGE_IS_PFNZERO` ---
    let disk_cell3 = daemon.create_cell(0, INITIAL_DISK_SIZE, CellKind::Disk, Some(1));
    let sess3_dir = root.path().join("sess-thp-zero-collapse");
    std::fs::create_dir_all(&sess3_dir).unwrap();
    // `windows: 2` is already at capacity (1 `Entry::Zeros` + 1 `Entry::None` tail), so no
    // sub-range discard inside `Entry::Zeros` can map zeros of its own.
    let session3 = AttachedSession::attach_with_budget(
        &daemon,
        disk_cell3,
        16 << 20,
        Budget { memory: 1024, windows: 2 },
        &sess3_dir,
        None,
    );
    let shadow3 = ShadowDisk::new(INITIAL_DISK_SIZE);
    let pmem_base3 = session3.peer.pmem_base();
    let thp_va3 = ((pmem_base3 as u64) + THP_BYTES).next_multiple_of(THP_BYTES);
    let thp_off3 = thp_va3 - (pmem_base3 as u64);
    let c_node = thp_off3.div_ceil(NODE_BYTES);
    let c_start = c_node * NODE_BYTES;
    let c_end = c_start + NODE_BYTES;
    assert!(c_start >= thp_off3 && c_end <= thp_off3 + THP_BYTES);
    let c_zero_len = 8 * ps;

    shadow3.write_live(pmem_base3, thp_off3, &vec![0xDDu8; THP_BYTES as usize]);
    shadow3
        .commit_runs(&[c_start..c_end], |runs| session3.stream.lock().unwrap().commit_dirty(runs))
        .expect("collapse setup commit failed");
    shadow3.write_live(pmem_base3, c_start, &vec![0u8; c_zero_len as usize]);
    force_shared_zero_pages((pmem_base3 as u64) + c_start, c_zero_len, "part3-collapse");
    // Only the last page of `c_node`.
    shadow3
        .discard(c_end - ps, ps, |at, len| session3.stream.lock().unwrap().discard(at, len))
        .expect("over-budget discard inside Entry::Zeros failed");
    shadow3.read_and_verify_live(pmem_base3, c_start, NODE_BYTES, "thp-zero-after-discard");

    // --- Part 4: Explicit `PAGE_IS_PFNZERO` inside `VmaKind::Uffd` (`unregistered_zeros` empty) ---
    // Attached again with all of it written, the disk is one `VmaKind::Uffd` (`Entry::Lazy`) VMA,
    // whose nodes the budget has installed in place, so `unregistered_zeros` is completely empty:
    // `zero_rel` (`PAGE_IS_PFNZERO`) is the ONLY signal distinguishing a zero-overwritten page from
    // an unpopulated `MADV_DONTNEED` UFFD sibling that must retain its committed storage backing.
    shadow3.write_live(pmem_base3, 0, &vec![0xEEu8; INITIAL_DISK_SIZE as usize]);
    shadow3
        .commit_full(|| session3.stream.lock().unwrap().commit_full(true))
        .expect("commit_full before Part 4 failed");
    session3.detach_and_verify(&daemon, disk_cell3);
    let sess3_dir = root.path().join("sess-thp-zero-lazy");
    std::fs::create_dir_all(&sess3_dir).unwrap();
    let session3 = AttachedSession::attach_with_budget(
        &daemon,
        disk_cell3,
        16 << 20,
        Budget { memory: 1024, windows: 2 },
        &sess3_dir,
        None,
    );
    let pmem_base3 = session3.peer.pmem_base();
    shadow3.read_and_verify_live(pmem_base3, 0, INITIAL_DISK_SIZE, "lazy-before-part4");
    let u_va = ((pmem_base3 as u64) + THP_BYTES).next_multiple_of(THP_BYTES);
    let u_off = u_va - (pmem_base3 as u64);
    let u_node = u_off.div_ceil(NODE_BYTES);
    let u_start = u_node * NODE_BYTES;
    let u_end = u_start + NODE_BYTES;
    assert!(
        u_start >= u_off && u_end <= u_off + THP_BYTES && u_off + THP_BYTES <= INITIAL_DISK_SIZE
    );
    shadow3.write_live(pmem_base3, u_off, &vec![0xEEu8; THP_BYTES as usize]);
    shadow3
        .commit_full(|| session3.stream.lock().unwrap().commit_full(true))
        .expect("Part 4 setup commit_full failed");
    // Collapse the materialized `VmaKind::Uffd` 2 MiB region into a THP, overwrite page 0 of
    // `u_node` with zeros, and split via `MADV_COLD` so page 0 becomes `PAGE_IS_PFNZERO` inside
    // `VmaKind::Uffd` without triggering a UFFD missing fault. Drop neighboring page 1 with
    // `MADV_DONTNEED` so it stays unpopulated and must reload `0xEE` from storage.
    // SAFETY: `u_va..u_va + THP_BYTES` is 2 MiB-aligned inside `WINDOW_LEN`.
    let collapsed = unsafe {
        libc::madvise(u_va as *mut libc::c_void, THP_BYTES as usize, libc::MADV_COLLAPSE)
    };
    shadow3.write_live(pmem_base3, u_start, &vec![0u8; ps_usize]);
    // SAFETY: Page-aligned addresses inside `u_va..u_va + THP_BYTES`.
    unsafe {
        assert_eq!(libc::madvise(u_va as *mut libc::c_void, ps_usize, libc::MADV_COLD), 0);
        assert_eq!(
            libc::madvise(
                ((pmem_base3 as u64) + u_start + ps) as *mut libc::c_void,
                ps_usize,
                libc::MADV_DONTNEED,
            ),
            0
        );
    }
    if collapsed == 0 {
        assert!(
            is_shared_zero_page((pmem_base3 as u64) + u_start),
            "expected PAGE_IS_PFNZERO inside VmaKind::Uffd after MADV_COLLAPSE + MADV_COLD"
        );
    }
    // 1. `VerifyDiskDax`: must report EXACTLY 1 mismatch (page 0 `PAGE_IS_PFNZERO`, not the
    //    unpopulated `MADV_DONTNEED` page 1).
    let p4_report = daemon
        .verify_disk_dax(disk_cell3, true)
        .expect("Part 4 verify_disk_dax(allow_mismatch=true) failed");
    assert_eq!(
        p4_report.mismatched_pages, 1,
        "VerifyDiskDax inside VmaKind::Uffd must flag exactly the 1 PAGE_IS_PFNZERO page \
         (not unpopulated MADV_DONTNEED siblings): {p4_report:?}"
    );
    // 2. Full `PAGEMAP_SCAN` commit (`commit_full`): must commit page 0's `PAGE_IS_PFNZERO` zeros
    //    and preserve unpopulated page 1's `0xEE` backing without splitting the VMA.
    shadow3
        .commit_full(|| session3.stream.lock().unwrap().commit_full(true))
        .expect("Part 4 commit_full of PAGE_IS_PFNZERO inside VmaKind::Uffd failed");
    let p4_clean = daemon
        .verify_disk_dax(disk_cell3, false)
        .expect("Part 4 verify_disk_dax(allow_mismatch=false) after commit_full failed");
    assert_eq!(p4_clean.mismatched_pages, 0);
    shadow3.read_and_verify_live(pmem_base3, u_start, NODE_BYTES, "uffd-pfnzero-after-commit-full");
    // 3. Over-budget discards: restore page 0 to `0xEE`, re-create
    //    `PAGE_IS_PFNZERO` on page 0 + `MADV_DONTNEED` on page 1 (while `u_va..u_va + THP_BYTES`
    //    is still one contiguous `VmaKind::Uffd` VMA), then discard `u_end - ps` and verify page 0
    //    stays all-zero AND unpopulated page 1 reloads `0xEE` from storage. A page discarded while
    //    unpopulated must read zeros, not what storage still holds, and not block the daemon's
    //    thread, which would serve its fault (Finding #6713).
    shadow3.write_live(pmem_base3, u_start, &vec![0xEEu8; ps_usize]);
    shadow3
        .commit_full(|| session3.stream.lock().unwrap().commit_full(true))
        .expect("Part 4 restore-nonzero commit_full failed");
    // SAFETY: `u_va..u_va + THP_BYTES` is 2 MiB-aligned inside `WINDOW_LEN`.
    let collapsed2 = unsafe {
        libc::madvise(u_va as *mut libc::c_void, THP_BYTES as usize, libc::MADV_COLLAPSE)
    };
    shadow3.write_live(pmem_base3, u_start, &vec![0u8; ps_usize]);
    // SAFETY: Page-aligned addresses inside `u_va..u_va + THP_BYTES`.
    unsafe {
        assert_eq!(libc::madvise(u_va as *mut libc::c_void, ps_usize, libc::MADV_COLD), 0);
        assert_eq!(
            libc::madvise(
                ((pmem_base3 as u64) + u_start + ps) as *mut libc::c_void,
                ps_usize,
                libc::MADV_DONTNEED,
            ),
            0
        );
    }
    if collapsed2 == 0 {
        assert!(
            is_shared_zero_page((pmem_base3 as u64) + u_start),
            "expected PAGE_IS_PFNZERO inside VmaKind::Uffd before the discard"
        );
    }
    shadow3
        .discard(u_end - ps, ps, |at, len| session3.stream.lock().unwrap().discard(at, len))
        .expect("Part 4 over-budget discard inside VmaKind::Uffd failed");
    shadow3.read_and_verify_live(pmem_base3, u_start, NODE_BYTES, "uffd-pfnzero-after-discard");
    let gone = u_start + 2 * ps;
    // SAFETY: A page-aligned address inside `u_va..u_va + THP_BYTES`.
    let dropped = unsafe {
        libc::madvise(
            ((pmem_base3 as u64) + gone) as *mut libc::c_void,
            ps_usize,
            libc::MADV_DONTNEED,
        )
    };
    assert_eq!(dropped, 0, "MADV_DONTNEED: {}", io::Error::last_os_error());
    shadow3
        .discard(gone, ps, |at, len| session3.stream.lock().unwrap().discard(at, len))
        .expect("over-budget discard of an unpopulated page failed");
    shadow3.read_and_verify_live(pmem_base3, u_start, NODE_BYTES, "uffd-unpopulated-discarded");
    shadow3
        .commit_full(|| session3.stream.lock().unwrap().commit_full(true))
        .expect("Part 4 final commit_full failed");
    session3.detach_and_verify(&daemon, disk_cell3);

    drop(daemon);

    // Cold-restore check verifying Part 1 (`commit_full`), Part 2 (`> 4 MiB commit_dirty`), and
    // Part 4 (`VmaKind::Uffd` `PAGE_IS_PFNZERO` `commit_full`) survived onto a fresh cold daemon.
    let cold = TestDaemon::start_cold(root.path(), "thp-zero-cold");
    for (label, cell, expected_shadow) in [
        ("thp-zero-full-commit-cold-restore", disk_cell, &shadow),
        ("thp-zero-large-claim-cold-restore", disk_cell2, &shadow2),
        ("thp-zero-uffd-commit-cold-restore", disk_cell3, &shadow3),
    ] {
        let taken = cold.create_cell(cell.id, INITIAL_DISK_SIZE, CellKind::Disk, Some(2));
        assert_eq!(taken, cell);
        let cold_dir = root.path().join(format!("sess-{label}"));
        std::fs::create_dir_all(&cold_dir).unwrap();
        let cold_session = AttachedSession::attach(&cold, cell, 16 << 20, &cold_dir, None);
        expected_shadow.verify_cold_restored(
            cold_session.peer.pmem_base(),
            cold_session.attached_size,
            label,
        );
        cold_session.detach_and_verify(&cold, cell);
    }
    assert_eq!(open_maps_refused(), 0, "ORACLE 2 VIOLATION: open_maps_refused > 0");
    eprintln!("fdisk_thp_split_zero_page_preserves_reclaim_commit_and_verify PASSED");
}

/// A discard past the mapping budget copies nothing of the mapping around it. One page's took all
/// of the `Entry::Zeros` mapping's dirty pages into the daemon's memory, 10.5 GiB of a 10 GiB disk
/// just written, or was refused with `ENOMEM` past the commit limit (board 19848).
#[test]
fn fdisk_over_budget_discard_copies_nothing() {
    cladefs::userfaultfd_accessible().expect("/dev/userfaultfd must be accessible on Linux");
    let _bucket = BucketEnv::start();
    let root = tempfile::tempdir().unwrap();
    let ps = page_size();
    let ps_usize = ps as usize;
    let daemon = TestDaemon::start_cold(root.path(), "over-budget-discard");
    daemon.inner.set_disk_commit_limit_for_test(1 << 20);
    let disk_cell = daemon.create_cell(0, INITIAL_DISK_SIZE, CellKind::Disk, Some(1));
    let session_dir = root.path().join("sess");
    std::fs::create_dir_all(&session_dir).unwrap();
    let session = AttachedSession::attach_with_budget(
        &daemon,
        disk_cell,
        16 << 20,
        Budget { memory: 1024, windows: 2 },
        &session_dir,
        None,
    );
    let shadow = ShadowDisk::new(INITIAL_DISK_SIZE);
    let pmem_base = session.peer.pmem_base();
    // Write 2 MiB of surviving dirty data (> 1 MiB commit cap) plus a distinct marker at 4 MiB.
    shadow.write_live(pmem_base, 0, &vec![0xBBu8; 2 << 20]);
    shadow.write_live(pmem_base, 4 << 20, &vec![0xCCu8; ps_usize]);
    let whole_node = 8 * NODE_BYTES;
    shadow.write_live(pmem_base, whole_node - ps, &vec![0xDDu8; (NODE_BYTES + 2 * ps) as usize]);
    for (at, len) in [(4 << 20, ps), (whole_node, NODE_BYTES), (ps, ps)] {
        shadow
            .discard(at, len, |at, len| session.stream.lock().unwrap().discard(at, len))
            .unwrap_or_else(|err| panic!("over-budget discard({at:#x}, {len:#x}): {err:?}"));
    }
    assert_eq!(
        daemon.inner.disk_commit_peak_bytes_for_test(),
        0,
        "an over-budget discard held guest pages in the daemon's memory"
    );
    shadow.read_and_verify_live(pmem_base, 0, INITIAL_DISK_SIZE, "over-budget-discards");
    shadow.write_live(pmem_base, 0, &vec![0x77u8; 2 * ps_usize]);
    shadow.read_and_verify_live(pmem_base, 0, 2 * ps, "written-after-over-budget-discards");
    session.detach_and_verify(&daemon, disk_cell);
}

/// A discard past the mapping budget that collapses a node mapped by its files, while the guest
/// touches the nodes before it, discarded too and not in memory yet: what the first keeps stays, and
/// the others read zeros, not what storage still holds (board 19798). The collapse serves faults as
/// it copies what it keeps, a moment that random discards and reads nearly never meet.
#[test]
fn fdisk_over_budget_collapse_races_a_fault_in_the_discard() {
    /// How many nodes a discard reaches: the last of them it leaves all but a page of.
    const NODES: u64 = 12;
    cladefs::userfaultfd_accessible().expect("/dev/userfaultfd must be accessible on Linux");
    let _bucket = BucketEnv::start();
    let root = tempfile::tempdir().unwrap();
    let ps = page_size();
    let daemon = TestDaemon::start_cold(root.path(), "collapse-race");
    let disk_cell = daemon.create_cell(0, WINDOW_LEN, CellKind::Disk, Some(1));
    let shadow = ShadowDisk::new(WINDOW_LEN);
    let attach = |name: String, windows: usize| {
        let session_dir = root.path().join(name);
        std::fs::create_dir_all(&session_dir).unwrap();
        AttachedSession::attach_with_budget(
            &daemon,
            disk_cell,
            16 << 20,
            Budget { memory: 1024, windows },
            &session_dir,
            None,
        )
    };
    let fill = |session: AttachedSession| {
        shadow.write_live(session.peer.pmem_base(), 0, &vec![0xEEu8; WINDOW_LEN as usize]);
        shadow
            .commit_full(|| session.stream.lock().unwrap().commit_full(true))
            .expect("committing the disk's contents failed");
        session.detach_and_verify(&daemon, disk_cell);
    };
    fill(attach("fill".into(), 64));
    // How many mappings one node's files take isn't this test's to know: one of these budgets has
    // room for them, and none for the discard's.
    for windows in 2..=7 {
        let session = attach(format!("windows-{windows}"), windows);
        let base = session.peer.pmem_base();
        for block in 0..WINDOW_LEN / (NODES * NODE_BYTES) {
            let at = block * NODES * NODE_BYTES;
            let kept = at + (NODES - 1) * NODE_BYTES;
            shadow.write_live(base, kept, &vec![0xA5u8; NODE_BYTES as usize]);
            shadow
                .discard(at, kept + ps - at, |at, len| {
                    // One node after another, so that some fault comes as the kept one is copied.
                    let nodes = (at..kept).step_by(NODE_BYTES as usize);
                    raced_by_reads(base, nodes, || session.stream.lock().unwrap().discard(at, len))
                })
                .expect("over-budget discard raced by faults failed");
            let ctx = format!("collapse-race windows={windows} kept={kept:#x}");
            shadow.read_and_verify_live(base, at, kept + NODE_BYTES - at, &ctx);
        }
        fill(session);
    }
}

/// A guest that discards every other page and never commits, of data its disk holds: the daemon
/// keeps as many discards as it may, and refuses the rest, each as if never asked (board 19785).
/// One that meets a discard kept is no more to keep, so it is taken. What was refused is discarded
/// once the guest commits, as its driver does, however many times a large trim must.
#[test]
fn fdisk_discards_past_the_cap_wait_for_a_commit() {
    const CAP: u64 = 100;
    cladefs::userfaultfd_accessible().expect("/dev/userfaultfd must be accessible on Linux");
    let _bucket = BucketEnv::start();
    let root = tempfile::tempdir().unwrap();
    let ps = page_size();
    let daemon = TestDaemon::start_cold(root.path(), "discard-cap");
    let disk_cell = daemon.create_cell(0, WINDOW_LEN, CellKind::Disk, Some(1));
    let shadow = ShadowDisk::new(WINDOW_LEN);
    let attach = |name: &str| {
        let session_dir = root.path().join(name);
        std::fs::create_dir_all(&session_dir).unwrap();
        let limits =
            Limits { disk_pending_discards: CAP as usize, ..limits(16 << 20, Budget::host()) };
        AttachedSession::attach_with_limits(&daemon, disk_cell, limits, &session_dir, None)
    };
    let session = attach("fill");
    let data: Vec<u8> = (0..WINDOW_LEN).map(|at| (at / ps % 251) as u8 + 1).collect();
    shadow.write_live(session.peer.pmem_base(), 0, &data);
    shadow.commit_full(|| session.stream.lock().unwrap().commit_full(true)).unwrap();
    session.detach_and_verify(&daemon, disk_cell);

    let session = attach("hostile");
    let base = session.peer.pmem_base();
    let discard = |page: u64| {
        shadow.discard(page * ps, ps, |at, len| session.stream.lock().unwrap().discard(at, len))
    };
    let pages = WINDOW_LEN / ps;
    let spread = pages / (2 * CAP) * 2;
    // Some of the disk is the guest's own memory, not committed, and the rest not touched yet: a
    // page to discard, and two refused.
    for page in [spread, spread + 2, pages - 2] {
        shadow.write_live(base, page * ps + 7, &[0xff; 9]);
    }
    for i in 0..CAP {
        discard(i * spread).unwrap_or_else(|err| panic!("discard {i} of {CAP}: {err:?}"));
    }
    let refused = |page: u64| assert_eq!(discard(page), Err(Errno::EAGAIN), "page {page}");
    // Every other page the disk has, none of which meets a discard kept.
    (0..pages).step_by(2).filter(|page| page % spread != 0).for_each(refused);
    shadow.read_and_verify_live(base, 0, WINDOW_LEN, "refused-discards");
    // One kept already, and those that meet one, on either side.
    for page in [0, 1, 2 * spread - 1] {
        discard(page).unwrap_or_else(|err| panic!("a discard meeting one kept: {err:?}"));
        refused(3 * spread + 2);
    }
    // One over two kept and all between leaves room for one.
    shadow
        .discard(4 * spread * ps, (spread + 1) * ps, |at, len| {
            session.stream.lock().unwrap().discard(at, len)
        })
        .expect("a discard that joins two");
    discard(3 * spread + 2).expect("the room a joined one left");
    refused(3 * spread + 4);
    shadow.read_and_verify_live(base, 0, WINDOW_LEN, "discards-at-the-cap");
    session.detach_and_verify(&daemon, disk_cell);

    // Neither refused nor kept, was any of it committed: the disk is what the last commit left.
    let session = attach("trim");
    let base = session.peer.pmem_base();
    shadow.ledger.lock().unwrap().pending_discards.clear();
    shadow.verify_cold_restored(base, session.attached_size, "discards-never-committed");
    let discard = |page: u64| {
        shadow.discard(page * ps, ps, |at, len| session.stream.lock().unwrap().discard(at, len))
    };
    // A trim of every other page, by a guest that commits only when it must: a page written, and
    // not committed yet, goes with the discards, by the queue and by the stream.
    let mut commits = 0;
    for page in (0..pages).step_by(2) {
        if let Err(err) = discard(page) {
            assert_eq!(err, Errno::EAGAIN, "discarding page {page}");
            let kept = (page + 1) * ps;
            shadow.write_live(base, kept, &[0xee; 16]);
            shadow
                .commit_runs(&[kept..kept + ps], |runs| match commits % 2 {
                    0 => session.stream.lock().unwrap().commit_dirty(runs),
                    _ => session.vq.lock().unwrap().commit_dirty(runs, 1),
                })
                .expect("committing a full list of discards");
            commits += 1;
            discard(page).expect("the discard refused, after a commit");
        }
    }
    assert_eq!(commits, (pages / 2 - 1) / CAP, "a commit for each full list, and no more");
    shadow.read_and_verify_live(base, 0, WINDOW_LEN, "a-large-trim");
    shadow
        .commit_runs(&[], |runs| session.stream.lock().unwrap().commit_dirty(runs))
        .expect("the trim's last commit");
    session.detach_and_verify(&daemon, disk_cell);

    let session = attach("trimmed");
    shadow.verify_cold_restored(session.peer.pmem_base(), session.attached_size, "a-large-trim");
    session.detach_and_verify(&daemon, disk_cell);
}

/// A discard of what holds nothing is answered at once (board 20178), and no other is: not of a page
/// written and not committed, nor of one committed, in this session or before it. This guest may
/// leave one discard uncommitted, and has, so that a discard that has anything to do is refused.
#[test]
fn fdisk_discards_of_nothing_are_told_from_all_others() {
    cladefs::userfaultfd_accessible().expect("/dev/userfaultfd must be accessible on Linux");
    let _bucket = BucketEnv::start();
    let root = tempfile::tempdir().unwrap();
    let ps = page_size();
    let daemon = TestDaemon::start_cold(root.path(), "discard-nothing");
    let disk_cell = daemon.create_cell(0, WINDOW_LEN, CellKind::Disk, Some(1));
    let shadow = ShadowDisk::new(WINDOW_LEN);
    let attach = |daemon: &TestDaemon, name: &str| {
        let session_dir = root.path().join(name);
        std::fs::create_dir_all(&session_dir).unwrap();
        let limits = Limits { disk_pending_discards: 1, ..limits(16 << 20, Budget::host()) };
        AttachedSession::attach_with_limits(daemon, disk_cell, limits, &session_dir, None)
    };
    // Pages 5 MiB apart, `spent` for the discard kept. A store to a page may bring in a huge one,
    // whose other pages are as if written too: nothing is surely held only that far from any.
    let [spent, before, now, written, last] = [1, 6, 11, 16, 21].map(|mib| (mib << 20) + 8 * ps);

    // Discards of nothing, between `data`, the pages holding any, and of ranges with one in them.
    let check = |session: &AttachedSession, data: &[u64], ctx: &str| {
        let base = session.peer.pmem_base();
        let discard = |range: Range<u64>| {
            shadow.discard(range.start, range.end - range.start, |at, len| {
                session.stream.lock().unwrap().discard(at, len)
            })
        };
        discard(spent..spent + ps).unwrap_or_else(|err| panic!("{ctx}: the one kept: {err:?}"));
        let mut from = spent + THP_BYTES;
        for &page in data {
            let nothing = from..page - THP_BYTES;
            discard(nothing.clone()).unwrap_or_else(|err| {
                panic!("{ctx}: {nothing:#x?} holds nothing, and its discard: {err:?}")
            });
            for something in
                [page..page + ps, from..page + ps, page..page + 9 * ps, from..WINDOW_LEN]
            {
                assert_eq!(
                    discard(something.clone()),
                    Err(Errno::EAGAIN),
                    "{ctx}: {something:#x?} holds the page at {page:#x}",
                );
            }
            from = page + THP_BYTES;
        }
        discard(from..WINDOW_LEN).unwrap_or_else(|err| panic!("{ctx}: the rest: {err:?}"));
        shadow.read_and_verify_live(base, 0, WINDOW_LEN, ctx);
    };
    let write = |session: &AttachedSession, page: u64| {
        shadow.write_live(session.peer.pmem_base(), page, &[page as u8 | 1; 64]);
    };
    let commit = |session: &AttachedSession, uploaded: bool| {
        shadow
            .commit_full(|| session.stream.lock().unwrap().commit_full(uploaded))
            .expect("a full commit");
    };

    let session = attach(&daemon, "fresh");
    [spent, before].iter().for_each(|&page| write(&session, page));
    commit(&session, false);
    write(&session, written);
    check(&session, &[before, written], "one committed, one only written");
    [spent, now].iter().for_each(|&page| write(&session, page));
    commit(&session, true);
    check(&session, &[before, now, written], "all committed");
    write(&session, spent);
    commit(&session, true);
    session.detach_and_verify(&daemon, disk_cell);
    drop(daemon);

    // Its image not read yet: where it may hold something, a discard may be refused of nothing, and
    // never taken of something. Reading its pages reads the image's map of them.
    let daemon = TestDaemon::start_cold(root.path(), "discard-nothing-cold");
    assert_eq!(daemon.create_cell(disk_cell.id, WINDOW_LEN, CellKind::Disk, Some(2)), disk_cell);
    let session = attach(&daemon, "cold");
    let ask = |at: u64| session.stream.lock().unwrap().discard(at, ps);
    ask(spent).expect("the one discard kept, of a cold disk");
    for page in [before, now, written] {
        assert_eq!(ask(page), Err(Errno::EAGAIN), "{page:#x} of a cold disk");
    }
    shadow.discard(spent, ps, |_, _| Ok(())).unwrap();
    shadow.read_and_verify_live(session.peer.pmem_base(), 0, WINDOW_LEN, "cold");
    write(&session, spent);
    write(&session, last);
    commit(&session, true);
    check(&session, &[before, now, written, last], "attached again");
    session.detach_and_verify(&daemon, disk_cell);
}
