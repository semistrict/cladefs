// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// A stress test of a disk's files, whose every byte it can tell (`pread`, `pwrite`, `MAP_SHARED`,
// `copy_file_range`, `fallocate`'s modes, `ftruncate`, files unlinked and made again): directed cases
// at the edges of pages, extents and 2 MiB, then a random walk over a few files beside a model of
// them.
//
// Compiled into both:
// - `cladefs_lisafs_guest`, which runs it in the unkernel guest over `/dev/kwdax0`
//   (`lisafsd --selftest`), and whose results `cladefs_gofer` reads back over LISAFS, and
// - `guest/tests/test_cases`, which runs it in Firecracker's guests over `/dev/vext0`.
//
// Uses only `std` and `libc` (no external tools) so it runs identically in Firecracker guests
// and in the fused Wasm64 guest (`cladefs-guest lisafsd`).

use std::collections::{BTreeMap, VecDeque};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const PAGE: usize = 4096;
const KIB: usize = 1 << 10;
const MIB: usize = 1 << 20;
const PMD: usize = 2 * MIB;

/// Where in a page of `conc_b` that a mapping stores to, and how much, `pwrite(2)` writes.
const CONC_RACED_OFF: usize = 1041;
const CONC_RACED_LEN: usize = 512;

// Linux UAPI ioctl constants (identical on x86_64, aarch64, and wasm64).
/// `FS_IOC_FIEMAP = _IOWR('f', 11, struct fiemap)`.
const FS_IOC_FIEMAP: u32 = 0xc020_660b;
/// `FITRIM = _IOWR('X', 121, struct fstrim_range)`.
const FITRIM: u32 = 0xc018_5879;

const FIEMAP_FLAG_SYNC: u32 = 1;
const FIEMAP_EXTENT_LAST: u32 = 0x0000_0001;

// Linux `fallocate(2)` mode flags (`include/uapi/linux/falloc.h`).
const FALLOC_FL_KEEP_SIZE: libc::c_int = 0x01;
const FALLOC_FL_PUNCH_HOLE: libc::c_int = 0x02;
const FALLOC_FL_COLLAPSE_RANGE: libc::c_int = 0x08;
const FALLOC_FL_ZERO_RANGE: libc::c_int = 0x10;
const FALLOC_FL_INSERT_RANGE: libc::c_int = 0x20;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct FiemapExtent {
    pub logical: u64,
    pub physical: u64,
    pub length: u64,
    pub reserved64: [u64; 2],
    pub flags: u32,
    pub reserved: [u32; 3],
}

#[repr(C)]
struct FiemapBuf {
    start: u64,
    length: u64,
    flags: u32,
    mapped_extents: u32,
    extent_count: u32,
    reserved: u32,
    extents: [FiemapExtent; 64],
}

/// Workload profile controlling sizes, op counts, and platform-specific assertions.
#[derive(Clone, Copy, Debug)]
pub struct StressConfig {
    pub seed: u64,
    pub ops: usize,
    pub pool_files: usize,
    pub max_file_len: usize,
    /// Size of the directed multi-MiB PMD-crossing files (must be >= 2 MiB + 12 KiB).
    pub directed_large_len: usize,
    pub enable_mmap: bool,
    /// Require that a mapping shows what is written to its file after it was made: Firecracker's
    /// guests, not `unkernel`'s. Its programs have no page tables, so a mapping of anything but one
    /// written extent, or at a fixed address, is a copy, stored back by `msync` and `munmap` (board
    /// 20354).
    pub maps_follow_writes: bool,
    pub enable_threads: bool,
    pub require_dax: bool,
    /// Require that the file of 2 MiB is mapped by a single PMD (case 2): Firecracker's guests, not
    /// `unkernel`'s.
    pub require_pmd: bool,
    pub require_fitrim: bool,
    pub drop_caches: bool,
    pub verify_every: usize,
}

impl StressConfig {
    /// Heavy profile for Firecracker KVM guests.
    pub fn firecracker(seed: u64, ops: usize) -> Self {
        Self {
            seed,
            ops,
            pool_files: 6,
            max_file_len: 8 * MIB,
            directed_large_len: PMD + 12 * KIB,
            enable_mmap: true,
            maps_follow_writes: true,
            enable_threads: true,
            require_dax: true,
            require_pmd: true,
            require_fitrim: true,
            drop_caches: true,
            verify_every: 24,
        }
    }

    /// Profile for the `unkernel` guest: the same cases, over smaller files.
    pub fn unkernel(seed: u64, ops: usize) -> Self {
        Self {
            seed,
            ops,
            pool_files: 6,
            max_file_len: 3 * MIB,
            directed_large_len: PMD + 12 * KIB,
            enable_mmap: true,
            maps_follow_writes: false,
            enable_threads: true,
            require_dax: true,
            require_pmd: false,
            require_fitrim: false,
            drop_caches: false,
            verify_every: 20,
        }
    }
}

/// Summary metrics reported after running the workload.
#[derive(Clone, Copy, Debug, Default)]
pub struct StressReport {
    pub directed_files: usize,
    pub model_ops: usize,
    pub copy_file_ranges: usize,
    pub mmap_writes: usize,
    pub falloc_ops: usize,
    pub truncates: usize,
    pub recreated: usize,
}

/// Deterministic SplitMix64 PRNG so every run is reproducible from its seed.
#[derive(Clone)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn usize_lt(&mut self, bound: usize) -> usize {
        assert!(bound > 0);
        (self.next_u64() as usize) % bound
    }

    fn usize_range(&mut self, lo: usize, hi_incl: usize) -> usize {
        assert!(lo <= hi_incl);
        lo + self.usize_lt(hi_incl - lo + 1)
    }

    fn chance(&mut self, num: u64, den: u64) -> bool {
        (self.next_u64() % den) < num
    }

    /// Picks an offset in `0..=limit`, biased toward 0, 4 KiB pages, 680 KiB `BlockDevice` node
    /// edges, 2 MiB PMD edges, and arbitrary unaligned offsets.
    fn pick_offset(&mut self, limit: usize) -> usize {
        if limit == 0 {
            return 0;
        }
        match self.next_u64() % 10 {
            0 => 0,
            1..=2 => {
                let pages = limit / PAGE;
                if pages == 0 { 0 } else { self.usize_range(0, pages) * PAGE }
            }
            3 => {
                let pages = limit / PAGE;
                if pages == 0 {
                    self.usize_range(0, limit)
                } else {
                    let p = self.usize_range(1, pages) * PAGE;
                    p.saturating_sub(self.usize_range(1, 512)).min(limit)
                }
            }
            4 => {
                const NODE: usize = 680 * KIB;
                let nodes = limit / NODE;
                if nodes == 0 {
                    self.usize_range(0, limit)
                } else {
                    let n = self.usize_range(1, nodes) * NODE;
                    n.saturating_sub(PAGE).saturating_add(self.usize_range(0, 2 * PAGE)).min(limit)
                }
            }
            5 => {
                let pmds = limit / PMD;
                if pmds == 0 {
                    self.usize_range(0, limit)
                } else {
                    let m = self.usize_range(1, pmds) * PMD;
                    m.saturating_sub(PAGE).saturating_add(self.usize_range(0, 2 * PAGE)).min(limit)
                }
            }
            _ => self.usize_range(0, limit),
        }
    }

    /// Picks a block-aligned offset in `0..=limit`.
    fn pick_aligned_offset(&mut self, limit: usize) -> usize {
        let max_pages = limit / PAGE;
        if max_pages == 0 {
            return 0;
        }
        match self.next_u64() % 6 {
            0 => 0,
            1 => {
                let pmds = limit / PMD;
                if pmds == 0 {
                    self.usize_range(0, max_pages) * PAGE
                } else {
                    let m = self.usize_range(1, pmds) * PMD;
                    m.saturating_sub(PAGE * self.usize_range(0, 4)).min(max_pages * PAGE)
                }
            }
            _ => self.usize_range(0, max_pages) * PAGE,
        }
    }

    /// Picks a write/read length in `1..=max_len`.
    fn pick_len(&mut self, max_len: usize) -> usize {
        assert!(max_len > 0);
        let chosen = match self.next_u64() % 10 {
            0..=2 => self.usize_range(1, 2 * PAGE),
            3..=5 => self.usize_range(PAGE, 128 * KIB),
            6..=8 => self.usize_range(64 * KIB, 768 * KIB),
            _ => self.usize_range(512 * KIB, PMD + 64 * KIB),
        };
        chosen.min(max_len).max(1)
    }

    /// Picks a block-aligned length in `PAGE..=max_len` (when `max_len >= PAGE`).
    fn pick_aligned_len(&mut self, max_len: usize) -> usize {
        let max_pages = max_len / PAGE;
        assert!(max_pages > 0);
        let pages = match self.next_u64() % 8 {
            0..=2 => self.usize_range(1, 8),
            3..=5 => self.usize_range(4, 64),
            6 => self.usize_range(32, 256),
            _ => self.usize_range(128, 576), // spans > 2 MiB PMD when available
        };
        pages.min(max_pages).max(1) * PAGE
    }
}

/// Deterministic non-zero payload byte uniquely identifying `(tag, offset)`.
/// Never returns `0x00` so unexpected zero-fills fail immediately.
#[inline]
fn data_byte(tag: u64, offset: usize) -> u8 {
    let mut x = tag.wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ (offset as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    let b = (x as u8) ^ ((x >> 8) as u8);
    if b == 0 { 0xa5 } else { b }
}

fn fill_payload(buf: &mut [u8], tag: u64, start_offset: usize) {
    for (i, slot) in buf.iter_mut().enumerate() {
        *slot = data_byte(tag, start_offset + i);
    }
}

fn make_payload(len: usize, tag: u64, start_offset: usize) -> Vec<u8> {
    let mut v = vec![0u8; len];
    fill_payload(&mut v, tag, start_offset);
    v
}

fn open_rw_create(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path)
}

fn open_rw(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).write(true).open(path)
}

fn is_dax(path: &Path) -> io::Result<bool> {
    const STATX_ATTR_DAX: u64 = 0x200000;
    let mut buf = [0u64; 32];
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: `c_path` is NUL-terminated and `buf` is a 256-byte aligned buffer for `struct statx`.
    let ret = unsafe {
        crate::sys::statx(
            libc::AT_FDCWD,
            c_path.as_ptr(),
            0,
            0x7ff, // STATX_BASIC_STATS
            buf.as_mut_ptr().cast(),
        )
    };
    if ret != 0 {
        return Err(io::Error::last_os_error());
    }
    let (attributes, mask) = (buf[1], buf[7]);
    if (mask & STATX_ATTR_DAX) == 0 {
        return Err(io::Error::other("kernel statx did not report STATX_ATTR_DAX in mask"));
    }
    Ok((attributes & STATX_ATTR_DAX) != 0)
}

fn assert_dax_if_required(path: &Path, require_dax: bool) -> io::Result<()> {
    if require_dax {
        let dax = is_dax(path)?;
        if !dax {
            return Err(io::Error::other(format!("{} missing STATX_ATTR_DAX", path.display())));
        }
    }
    Ok(())
}

fn copy_file_range_all(
    src: &File,
    mut src_off: i64,
    dst: &File,
    mut dst_off: i64,
    mut remaining: usize,
) -> io::Result<()> {
    while remaining > 0 {
        // SAFETY: Valid open descriptors and mutable `loff_t` pointers for `copy_file_range(2)`.
        let rc = unsafe {
            crate::sys::copy_file_range(
                src.as_raw_fd(),
                &mut src_off,
                dst.as_raw_fd(),
                &mut dst_off,
                remaining,
                0,
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("copy_file_range hit unexpected EOF with {remaining} bytes left"),
            ));
        }
        remaining -= rc as usize;
    }
    Ok(())
}

fn fallocate_raw(file: &File, mode: libc::c_int, off: usize, len: usize) -> io::Result<()> {
    // SAFETY: Valid open descriptor; `off` and `len` fit in `off_t`.
    let rc =
        unsafe { libc::fallocate(file.as_raw_fd(), mode, off as libc::off_t, len as libc::off_t) };
    if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn query_fiemap(file: &File) -> io::Result<Vec<FiemapExtent>> {
    let mut out = Vec::new();
    let mut start = 0u64;
    loop {
        let mut buf = FiemapBuf {
            start,
            length: u64::MAX - start,
            flags: FIEMAP_FLAG_SYNC,
            mapped_extents: 0,
            extent_count: 64,
            reserved: 0,
            extents: [FiemapExtent::default(); 64],
        };
        // SAFETY: Valid fd and properly aligned `struct fiemap` with `extent_count = 64`.
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP as _, &mut buf) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        let n = (buf.mapped_extents as usize).min(buf.extents.len());
        if n == 0 {
            break;
        }
        let mut saw_last = false;
        let mut next_start = start;
        for ext in &buf.extents[..n] {
            out.push(*ext);
            if (ext.flags & FIEMAP_EXTENT_LAST) != 0 {
                saw_last = true;
            }
            next_start = next_start.max(ext.logical.saturating_add(ext.length));
        }
        if saw_last || next_start <= start || out.len() >= 4096 {
            break;
        }
        start = next_start;
    }
    Ok(out)
}

fn fiemap_summary(file: &File, offset: u64) -> String {
    match query_fiemap(file) {
        Ok(extents) => {
            let near: Vec<String> = extents
                .iter()
                .filter(|e| {
                    let end = e.logical.saturating_add(e.length);
                    end >= offset.saturating_sub(64 * KIB as u64)
                        && e.logical <= offset.saturating_add(256 * KIB as u64)
                })
                .take(8)
                .map(|e| {
                    format!(
                        "[log={:#x}..{:#x} phys={:#x} flags={:#x}]",
                        e.logical,
                        e.logical + e.length,
                        e.physical,
                        e.flags
                    )
                })
                .collect();
            if near.is_empty() {
                format!("{} extents (none near {offset:#x})", extents.len())
            } else {
                near.join(", ")
            }
        }
        Err(err) => format!("FIEMAP failed: {err}"),
    }
}

fn run_fitrim(dir: &Path, require_fitrim: bool) -> io::Result<()> {
    let dir_file = File::open(dir)?;
    let mut range = [0u64, u64::MAX, 0];
    // SAFETY: `FITRIM` takes a 3-element `struct fstrim_range`.
    let rc = unsafe { libc::ioctl(dir_file.as_raw_fd(), FITRIM as _, range.as_mut_ptr()) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if !require_fitrim && matches!(err.raw_os_error(), Some(libc::EOPNOTSUPP | libc::ENOTTY)) {
        return Ok(());
    }
    Err(io::Error::other(format!("FITRIM {}: {err}", dir.display())))
}

fn try_drop_caches(enabled: bool) {
    if !enabled {
        return;
    }
    // Best-effort cache drop inside guest environments where `/proc/sys/vm/drop_caches` is writable.
    let _ = fs::write("/proc/sys/vm/drop_caches", b"3\n");
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Page-aligned `MAP_SHARED` mapping covering `[off..off + len)`.
struct MmapSlice {
    base: *mut u8,
    map_len: usize,
    delta: usize,
    len: usize,
}

impl MmapSlice {
    fn new(file: &File, off: usize, len: usize, writable: bool) -> io::Result<Self> {
        assert!(len > 0);
        let map_off = off & !(PAGE - 1);
        let delta = off - map_off;
        let map_len = delta + len;
        let prot = if writable { libc::PROT_READ | libc::PROT_WRITE } else { libc::PROT_READ };
        // SAFETY: Kernel chooses address; caller ensures that the range ends in the file's last page
        // at most.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                map_len,
                prot,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                map_off as libc::off_t,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { base: base.cast(), map_len, delta, len })
    }

    /// Maps the first `len` bytes of the file, wherever the kernel puts them.
    fn whole(file: &File, len: usize, writable: bool) -> io::Result<Self> {
        Self::new(file, 0, len, writable)
    }

    /// Maps `len` bytes starting at file offset 0 at a 2 MiB-aligned virtual address so that a
    /// DAX file whose extents are 2 MiB-aligned too can be mapped by PMDs.
    fn new_pmd_aligned(file: &File, len: usize, writable: bool) -> io::Result<Self> {
        assert!(len > 0);
        let reserve = len + PMD;
        // SAFETY: Anonymous PROT_NONE reservation to locate a 2 MiB-aligned VA range.
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                reserve,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let raw_addr = raw as usize;
        let aligned = (raw_addr + PMD - 1) & !(PMD - 1);
        let prot = if writable { libc::PROT_READ | libc::PROT_WRITE } else { libc::PROT_READ };
        // SAFETY: `aligned..aligned+len` lies inside the reserved `PROT_NONE` region.
        let mapped = unsafe {
            libc::mmap(
                aligned as *mut libc::c_void,
                len,
                prot,
                libc::MAP_SHARED | libc::MAP_FIXED,
                file.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            let err = io::Error::last_os_error();
            // SAFETY: Releasing the original reservation on failure; preserving the primary mmap error.
            unsafe {
                // Best-effort cleanup of the PROT_NONE reservation while returning the primary mmap error.
                let _ = libc::munmap(raw, reserve);
            }
            return Err(err);
        }
        if aligned > raw_addr {
            // SAFETY: Unmapping unused prefix of the reservation.
            let rc = unsafe { libc::munmap(raw, aligned - raw_addr) };
            assert_eq!(rc, 0, "munmap prefix failed: {}", io::Error::last_os_error());
        }
        let tail = aligned + len;
        let raw_end = raw_addr + reserve;
        if raw_end > tail {
            // SAFETY: Unmapping unused suffix of the reservation.
            let rc = unsafe { libc::munmap(tail as *mut libc::c_void, raw_end - tail) };
            assert_eq!(rc, 0, "munmap suffix failed: {}", io::Error::last_os_error());
        }
        Ok(Self { base: mapped.cast(), map_len: len, delta: 0, len })
    }

    fn read_into(&self, dst: &mut [u8]) {
        assert_eq!(dst.len(), self.len);
        // SAFETY: `self.delta + self.len <= self.map_len`, readable mapping.
        unsafe {
            std::ptr::copy_nonoverlapping(self.base.add(self.delta), dst.as_mut_ptr(), self.len);
        }
    }

    fn write_at(&mut self, rel_off: usize, src: &[u8]) {
        assert!(rel_off.checked_add(src.len()).unwrap() <= self.len);
        // SAFETY: `self.delta + rel_off + src.len() <= self.map_len`, writable mapping.
        unsafe {
            std::ptr::copy_nonoverlapping(
                src.as_ptr(),
                self.base.add(self.delta + rel_off),
                src.len(),
            );
        }
    }

    fn write_from(&mut self, src: &[u8]) {
        self.write_at(0, src);
    }

    fn msync(&self, flags: libc::c_int) -> io::Result<()> {
        // SAFETY: `self.base` is page-aligned and mapped for `self.map_len`.
        let rc = unsafe { libc::msync(self.base.cast(), self.map_len, flags) };
        if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }
}

impl Drop for MmapSlice {
    fn drop(&mut self) {
        // SAFETY: Owns this mapping exclusively.
        let rc = unsafe { libc::munmap(self.base.cast(), self.map_len) };
        assert_eq!(rc, 0, "munmap failed: {}", io::Error::last_os_error());
    }
}

/// The longest window mapped at a time where PTEs are meant: too short for a PMD.
const PTE_MMAP_CHUNK: usize = MIB;

fn mmap_read_pte_chunked(file: &File, mut off: usize, dst: &mut [u8]) -> io::Result<()> {
    let mut done = 0usize;
    while done < dst.len() {
        // Keep `map_len = (off % PAGE) + chunk <= PTE_MMAP_CHUNK < PMD`.
        let max_chunk = PTE_MMAP_CHUNK - (off % PAGE);
        let chunk = (dst.len() - done).min(max_chunk);
        let map = MmapSlice::new(file, off, chunk, false)?;
        map.read_into(&mut dst[done..done + chunk]);
        drop(map);
        off += chunk;
        done += chunk;
    }
    Ok(())
}

fn mmap_write_pte_chunked(
    file: &File,
    mut off: usize,
    src: &[u8],
    msync_mode: u8,
) -> io::Result<()> {
    let mut done = 0usize;
    while done < src.len() {
        let max_chunk = PTE_MMAP_CHUNK - (off % PAGE);
        let chunk = (src.len() - done).min(max_chunk);
        let mut map = MmapSlice::new(file, off, chunk, true)?;
        map.write_from(&src[done..done + chunk]);
        match msync_mode {
            0 => map.msync(libc::MS_SYNC)?,
            1 => map.msync(libc::MS_ASYNC)?,
            _ => {} // Deliberately no msync before munmap.
        }
        drop(map);
        off += chunk;
        done += chunk;
    }
    Ok(())
}

/// The bytes of a file's last page past its end, `end`: where they start, and how many. Only a
/// mapping reaches them.
fn past_end(end: usize) -> (usize, usize) {
    (end, end.next_multiple_of(PAGE) - end)
}

const PM_PRESENT: u64 = 1u64 << 63;
const PM_PFN_MASK: u64 = (1u64 << 55) - 1;

fn read_pagemap_entry(addr: *const u8) -> io::Result<u64> {
    let pagemap = File::open("/proc/self/pagemap")?;
    let page_idx = (addr as usize as u64) / (PAGE as u64);
    let mut buf = [0u8; 8];
    pagemap.read_exact_at(&mut buf, page_idx * 8)?;
    Ok(u64::from_le_bytes(buf))
}

fn verify_live_pmd_fault(label: &str, base: *const u8, expected_byte0: u8) -> io::Result<u64> {
    // Touch ONLY byte 0 of the 2 MiB-aligned VMA. If the kernel installed a 2 MiB PMD entry,
    // `/proc/self/pagemap` immediately reports page 511 present with `pfn(511) == pfn(0) + 511`
    // without userspace ever reading page 511; a 4 KiB PTE fallback leaves page 511 absent.
    // SAFETY: `base` is mapped readable for at least `PMD` bytes.
    let b0 = unsafe { std::ptr::read_volatile(base) };
    if b0 != expected_byte0 {
        return Err(io::Error::other(format!(
            "{label}: byte 0 mismatch on PMD fault: got={b0:#04x} expected={expected_byte0:#04x}"
        )));
    }
    let e0 = read_pagemap_entry(base)?;
    // SAFETY: `base + PMD - PAGE` lies inside the `PMD`-byte mapping.
    let e511 = read_pagemap_entry(unsafe { base.add(PMD - PAGE) })?;
    if (e0 & PM_PRESENT) == 0 || (e511 & PM_PRESENT) == 0 {
        return Err(io::Error::other(format!(
            "{label}: expected 2 MiB PMD fault after touching byte 0, but pagemap shows \
             page0={e0:#018x} page511={e511:#018x} (fell back to 4 KiB PTEs)"
        )));
    }
    let pfn0 = e0 & PM_PFN_MASK;
    let pfn511 = e511 & PM_PFN_MASK;
    if pfn0 == 0 || pfn511 != pfn0 + 511 {
        return Err(io::Error::other(format!(
            "{label}: expected contiguous 2 MiB PMD PFNs (pfn0+511), got pfn0={pfn0:#x} pfn511={pfn511:#x}"
        )));
    }
    Ok(pfn0)
}

fn check_bytes(
    label: &str,
    file: &File,
    base_off: usize,
    actual: &[u8],
    expected: &[u8],
    context: &str,
) -> io::Result<()> {
    if actual.len() != expected.len() {
        return Err(io::Error::other(format!(
            "LENGTH MISMATCH [{label}]: got {} expected {} ({context})",
            actual.len(),
            expected.len()
        )));
    }
    if actual == expected {
        return Ok(());
    }
    let first = actual.iter().zip(expected.iter()).position(|(a, b)| a != b).unwrap_or(0);
    let abs = base_off + first;
    let zeros = actual[first..].iter().take_while(|&&b| b == 0).count();
    let mismatch_count = actual.iter().zip(expected.iter()).filter(|(a, b)| a != b).count();
    Err(io::Error::other(format!(
        "DATA CORRUPTION [{label}] at offset {abs:#x} (page {}): got={:#04x} expected={:#04x} \
         mismatched_bytes={mismatch_count} leading_zeros={zeros} fiemap={} ({context})",
        abs / PAGE,
        actual[first],
        expected[first],
        fiemap_summary(file, abs as u64),
    )))
}

fn verify_file_exact(
    path: &Path,
    expected: &[u8],
    enable_mmap: bool,
    require_dax: bool,
    context: &str,
) -> io::Result<()> {
    assert_dax_if_required(path, require_dax)?;
    let file = File::open(path)?;
    let actual_len = file.metadata()?.len() as usize;
    if actual_len != expected.len() {
        return Err(io::Error::other(format!(
            "SIZE MISMATCH {}: disk={} expected={} ({context})",
            path.display(),
            actual_len,
            expected.len()
        )));
    }
    if expected.is_empty() {
        return Ok(());
    }
    let mut got = vec![0u8; expected.len()];
    file.read_exact_at(&mut got, 0)?;
    check_bytes(&format!("pread {}", path.display()), &file, 0, &got, expected, context)?;

    if enable_mmap {
        let mut mapped = vec![0u8; expected.len()];
        mmap_read_pte_chunked(&file, 0, &mut mapped)?;
        check_bytes(&format!("mmap {}", path.display()), &file, 0, &mapped, expected, context)?;
    }
    Ok(())
}

/// The writes at the edges of pages, of the volume's index nodes and of 2 MiB: where, how much, and
/// what of.
const EDGE_WRITES: [(usize, usize, u64); 8] = [
    (7, 31, 0x1010),
    (PAGE - 1, 17, 0x1011),
    (2 * PAGE, PAGE, 0x1015),
    (680 * KIB - 13, 128, 0x1012),
    (MIB + 123, 256, 0x1021),
    (PMD - 64, 40, 0x1022),
    (PMD - 17, 64, 0x1013),
    (PMD + 60, 4099, 0x1014),
];

/// A file of 2 MiB's stores: within its first page, amid it and up to its end.
const PMD_WRITES: [(usize, usize, u64); 3] =
    [(0, 128, 0x1031), (MIB + 123, 256, 0x1032), (PMD - 64, 64, 0x1033)];

/// The fragmented file's segments, of which each four are two written, a hole and an unwritten one.
const FRAG_SEGMENTS: usize = 96;
const FRAG_STEP: usize = 2 * PAGE;

/// The bytes the fragmented file starts with.
fn fragmented() -> Vec<u8> {
    let mut data = vec![0u8; FRAG_SEGMENTS * FRAG_STEP];
    for s in (0..FRAG_SEGMENTS).filter(|s| s % 4 < 2) {
        let off = s * FRAG_STEP;
        fill_payload(&mut data[off..off + FRAG_STEP], 0x6000 + s as u64, off);
    }
    data
}

/// Computes the exact expected contents of every file the directed cases leave, by its path under
/// the root (`directed/<name>`).
pub fn expected_directed_files(cfg: &StressConfig) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let large_len = cfg.directed_large_len;

    // 1. Writes at the edges.
    let mut edges = make_payload(large_len, 0x1001, 0);
    for (off, len, tag) in EDGE_WRITES {
        fill_payload(&mut edges[off..off + len], tag, off);
    }
    out.insert("directed/edges_pwrite.bin".to_owned(), edges.clone());
    out.insert("directed/edges_mmap.bin".to_owned(), edges);
    let mut unwritten = vec![0u8; large_len];
    for (off, len, tag) in EDGE_WRITES {
        fill_payload(&mut unwritten[off..off + len], tag, off);
    }
    out.insert("directed/unwritten_pwrite.bin".to_owned(), unwritten.clone());
    out.insert("directed/unwritten_mmap.bin".to_owned(), unwritten.clone());
    out.insert("directed/hole_pwrite.bin".to_owned(), unwritten.clone());
    out.insert("directed/hole_mmap.bin".to_owned(), unwritten);

    // 2. A file a PMD maps.
    let mut pmd = make_payload(PMD, 0x1030, 0);
    for (off, len, tag) in PMD_WRITES {
        fill_payload(&mut pmd[off..off + len], tag, off);
    }
    out.insert("directed/pmd.bin".to_owned(), pmd);

    // 3. copy_file_range: whole blocks, any bytes, within a file.
    let mut cfr_src = make_payload(large_len, 0x4001, 0);
    let mut cfr_aligned = cfr_src[0..PMD].to_vec();
    let mut cfr_unaligned = vec![0u8; 137];
    cfr_unaligned.extend_from_slice(&cfr_src[137..137 + 131_333]);
    let intra = cfr_aligned[64 * KIB..128 * KIB].to_vec();
    cfr_aligned.extend_from_slice(&intra);
    fill_payload(&mut cfr_src[8 * KIB..16 * KIB], 0x4002, 8 * KIB);
    fill_payload(&mut cfr_aligned[64 * KIB + 19..68 * KIB + 19], 0x4003, 64 * KIB + 19);
    fill_payload(&mut cfr_unaligned[4000..8200], 0x4004, 4000);
    out.insert("directed/cfr_src.bin".to_owned(), cfr_src);
    out.insert("directed/cfr_aligned.bin".to_owned(), cfr_aligned);
    out.insert("directed/cfr_unaligned.bin".to_owned(), cfr_unaligned);

    // 4. fallocate's modes and ftruncate.
    let orig = make_payload(large_len, 0x5001, 0);
    let mut falloc = orig.clone();
    falloc[12 * KIB + 17..28 * KIB + 3].fill(0);
    falloc[PMD - 8 * KIB..PMD + 4 * KIB].fill(0);
    falloc[256 * KIB + 100..320 * KIB + 200].fill(0);
    falloc.drain(512 * KIB..576 * KIB);
    falloc.splice(384 * KIB..384 * KIB, std::iter::repeat_n(0u8, 32 * KIB));
    out.insert("directed/falloc.bin".to_owned(), falloc);

    let mut trunc = orig.clone();
    trunc.truncate(37_123);
    trunc.resize(512 * KIB, 0);
    out.insert("directed/trunc.bin".to_owned(), trunc);

    // 5. As Go's linker writes its output: truncated, allocated, stored to through a mapping,
    // grown, mapped again, its header written last. From empty, and from what is left of a file.
    let mut fresh = vec![0u8; GROW_FINAL];
    fill_payload(&mut fresh[0..GROW_FIRST], 0x5101, 0);
    fill_payload(&mut fresh[GROW_FIRST..GROW_FINAL], 0x5102, GROW_FIRST);
    fill_payload(&mut fresh[0..GROW_HEADER], 0x5103, 0);
    out.insert("directed/grow_fresh.bin".to_owned(), fresh);

    let mut inplace = orig;
    inplace.truncate(REGROW_KEPT);
    inplace.resize(REGROW_FINAL, 0);
    fill_payload(&mut inplace[REGROW_KEPT..REGROW_FINAL], 0x5104, REGROW_KEPT);
    fill_payload(&mut inplace[0..REGROW_HEADER], 0x5105, 0);
    out.insert("directed/grow_inplace.bin".to_owned(), inplace);

    // 6. A fragmented file, and one written over since.
    let frag_a = fragmented();
    let mut frag_b = frag_a.clone();
    for s in 0..FRAG_SEGMENTS {
        let off = s * FRAG_STEP;
        if s % 2 == 1 {
            fill_payload(&mut frag_b[off + 13..off + PAGE + 29], 0x6100 + s as u64, off + 13);
        } else {
            fill_payload(&mut frag_b[off..off + 512], 0x6200 + s as u64, off);
        }
    }
    out.insert("directed/frag_a.bin".to_owned(), frag_a);
    out.insert("directed/frag_b.bin".to_owned(), frag_b);

    // 7. Files several threads use at once.
    if cfg.enable_threads {
        let conc_a = make_payload(large_len, 0x7001, 0);
        let mut conc_b = conc_a.clone();
        let mut conc_c = conc_a.clone();
        for p in (0..64usize).step_by(2) {
            let off = p * PAGE;
            fill_payload(&mut conc_b[off..off + 256], 0x7100 + p as u64, off);
            let at = off + CONC_RACED_OFF;
            fill_payload(&mut conc_b[at..at + CONC_RACED_LEN], 0x7300 + p as u64, at);
        }
        for p in (1..64usize).step_by(2) {
            let off = p * PAGE;
            fill_payload(&mut conc_c[off + 17..off + 512], 0x7200 + p as u64, off + 17);
        }
        out.insert("directed/conc_a.bin".to_owned(), conc_a);
        out.insert("directed/conc_b.bin".to_owned(), conc_b);
        out.insert("directed/conc_c.bin".to_owned(), conc_c);
    }

    out
}

const GROW_FIRST: usize = MIB + 17 * PAGE;
const GROW_FINAL: usize = PMD + 123_457;
const GROW_HEADER: usize = 2020;
const REGROW_KEPT: usize = MIB - 512;
const REGROW_FINAL: usize = PMD + 65_432;
const REGROW_HEADER: usize = 1777;

/// Stores `data` at `off` through a mapping of the file of its own (`pwrite`s it, where the profile
/// maps nothing), and leaves it to the unmapping: no `msync`.
fn store(
    file: &File,
    off: usize,
    data: &[u8],
    cfg: &StressConfig,
    report: &mut StressReport,
) -> io::Result<()> {
    if !cfg.enable_mmap {
        return file.write_all_at(data, off as u64);
    }
    MmapSlice::new(file, off, data.len(), true)?.write_from(data);
    report.mmap_writes += 1;
    Ok(())
}

/// Runs the directed cases inside `root_dir/directed/`, and keeps their files, to be verified again
/// after a reboot and over LISAFS.
pub fn run_directed(
    root_dir: &Path,
    cfg: &StressConfig,
    report: &mut StressReport,
) -> io::Result<()> {
    let dir = root_dir.join("directed");
    fs::create_dir_all(&dir)?;
    let expected = expected_directed_files(cfg);
    let large_len = cfg.directed_large_len;

    // --- Case 1: Writes at the edges, of written blocks, of unwritten ones and of holes ---
    for (name, mapped) in [
        ("edges_pwrite", false),
        ("edges_mmap", true),
        ("unwritten_pwrite", false),
        ("unwritten_mmap", true),
        ("hole_pwrite", false),
        ("hole_mmap", true),
    ] {
        let path = dir.join(format!("{name}.bin"));
        let file = open_rw_create(&path)?;
        if name.starts_with("hole") {
            file.set_len(large_len as u64)?;
        } else {
            fallocate_raw(&file, 0, 0, large_len)?;
        }
        if name.starts_with("edges") {
            file.write_all_at(&make_payload(large_len, 0x1001, 0), 0)?;
        }
        file.sync_all()?;
        assert_dax_if_required(&path, cfg.require_dax)?;

        // A mapping made before the writes sees them all.
        let seen = if cfg.maps_follow_writes {
            let map = MmapSlice::new(&file, 0, large_len, false)?;
            let mut before = vec![0u8; large_len];
            map.read_into(&mut before);
            Some(map)
        } else {
            None
        };
        for (off, len, tag) in EDGE_WRITES {
            let data = make_payload(len, tag, off);
            if mapped {
                store(&file, off, &data, cfg, report)?;
            } else {
                file.write_all_at(&data, off as u64)?;
            }
        }
        if let Some(map) = seen {
            let mut after = vec![0u8; large_len];
            map.read_into(&mut after);
            let want = &expected[&format!("directed/{name}.bin")];
            check_bytes(name, &file, 0, &after, want, "a mapping made before the writes")?;
        }
        file.sync_all()?;
    }

    // --- Case 2: A file of 2 MiB, mapped by one PMD where the platform does ---
    {
        let path = dir.join("pmd.bin");
        let file = open_rw_create(&path)?;
        fallocate_raw(&file, 0, 0, PMD)?;
        let mut now = make_payload(PMD, 0x1030, 0);
        file.write_all_at(&now, 0)?;
        file.sync_all()?;
        if cfg.enable_mmap {
            // Only a PMD needs the alignment, which takes a mapping at a fixed address: of that,
            // `unkernel` makes a copy whatever the file's extents (board 20354), and of any other
            // over this file's one written extent, the disk's own bytes.
            let map = if cfg.require_pmd { MmapSlice::new_pmd_aligned } else { MmapSlice::whole };
            let read = map(&file, PMD, false)?;
            let mut write = map(&file, PMD, true)?;
            if cfg.require_pmd {
                verify_live_pmd_fault("pmd read", read.base, now[0])?;
                verify_live_pmd_fault("pmd write", write.base, now[0])?;
            }
            let mut got = vec![0u8; PMD];
            for (off, len, tag) in PMD_WRITES {
                let data = make_payload(len, tag, off);
                write.write_at(off, &data);
                now[off..off + len].copy_from_slice(&data);
                read.read_into(&mut got);
                check_bytes("pmd", &file, 0, &got, &now, "after a store through another mapping")?;
                report.mmap_writes += 1;
            }
        } else {
            for (off, len, tag) in PMD_WRITES {
                file.write_all_at(&make_payload(len, tag, off), off as u64)?;
            }
        }
        file.sync_all()?;
    }

    // --- Case 3: copy_file_range (whole blocks, any bytes, within a file) ---
    {
        let f_src = open_rw_create(&dir.join("cfr_src.bin"))?;
        let f_al = open_rw_create(&dir.join("cfr_aligned.bin"))?;
        let f_un = open_rw_create(&dir.join("cfr_unaligned.bin"))?;
        f_src.write_all_at(&make_payload(large_len, 0x4001, 0), 0)?;
        f_src.sync_all()?;

        copy_file_range_all(&f_src, 0, &f_al, 0, PMD)?;
        copy_file_range_all(&f_src, 137, &f_un, 137, 131_333)?;
        copy_file_range_all(&f_al, (64 * KIB) as i64, &f_al, PMD as i64, 64 * KIB)?;
        report.copy_file_ranges += 3;

        // What is written to either since doesn't show in the other.
        f_src.write_all_at(&make_payload(8 * KIB, 0x4002, 8 * KIB), (8 * KIB) as u64)?;
        f_al.write_all_at(&make_payload(4 * KIB, 0x4003, 64 * KIB + 19), (64 * KIB + 19) as u64)?;
        f_un.write_all_at(&make_payload(4200, 0x4004, 4000), 4000)?;
        f_src.sync_all()?;
        f_al.sync_all()?;
        f_un.sync_all()?;
    }

    // --- Case 4: fallocate's modes and ftruncate, on written blocks ---
    let orig = make_payload(large_len, 0x5001, 0);
    {
        let f_fall = open_rw_create(&dir.join("falloc.bin"))?;
        f_fall.write_all_at(&orig, 0)?;
        f_fall.sync_all()?;
        for (mode, off, len) in [
            (FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 12 * KIB + 17, 16 * KIB - 14),
            (FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, PMD - 8 * KIB, 12 * KIB),
            (FALLOC_FL_ZERO_RANGE | FALLOC_FL_KEEP_SIZE, 256 * KIB + 100, 64 * KIB + 100),
            (FALLOC_FL_COLLAPSE_RANGE, 512 * KIB, 64 * KIB),
            (FALLOC_FL_INSERT_RANGE, 384 * KIB, 32 * KIB),
        ] {
            fallocate_raw(&f_fall, mode, off, len)?;
            report.falloc_ops += 1;
        }
        f_fall.sync_all()?;

        let f_trunc = open_rw_create(&dir.join("trunc.bin"))?;
        f_trunc.write_all_at(&orig, 0)?;
        f_trunc.sync_all()?;
        f_trunc.set_len(37_123)?;
        f_trunc.set_len((512 * KIB) as u64)?;
        report.truncates += 2;
        f_trunc.sync_all()?;
    }

    // --- Case 5: Truncated, allocated, mapped, grown, mapped again, as Go's linker does ---
    {
        let fresh = open_rw_create(&dir.join("grow_fresh.bin"))?;
        fresh.write_all_at(&orig, 0)?;
        fresh.sync_all()?;
        fresh.set_len(0)?;
        fallocate_raw(&fresh, 0, 0, GROW_FIRST)?;
        store(&fresh, 0, &make_payload(GROW_FIRST, 0x5101, 0), cfg, report)?;
        fallocate_raw(&fresh, 0, 0, GROW_FINAL)?;
        let tail = make_payload(GROW_FINAL - GROW_FIRST, 0x5102, GROW_FIRST);
        store(&fresh, GROW_FIRST, &tail, cfg, report)?;
        fresh.write_all_at(&make_payload(GROW_HEADER, 0x5103, 0), 0)?;
        fresh.sync_all()?;

        let inplace = open_rw_create(&dir.join("grow_inplace.bin"))?;
        inplace.write_all_at(&orig, 0)?;
        inplace.sync_all()?;
        inplace.set_len(REGROW_KEPT as u64)?;
        fallocate_raw(&inplace, 0, 0, REGROW_FINAL)?;
        let tail = make_payload(REGROW_FINAL - REGROW_KEPT, 0x5104, REGROW_KEPT);
        store(&inplace, REGROW_KEPT, &tail, cfg, report)?;
        inplace.write_all_at(&make_payload(REGROW_HEADER, 0x5105, 0), 0)?;
        inplace.sync_all()?;
        report.truncates += 2;
        report.falloc_ops += 3;
    }

    // --- Case 6: A file of written segments, holes and unwritten ones, then written over ---
    for name in ["frag_a.bin", "frag_b.bin"] {
        let file = open_rw_create(&dir.join(name))?;
        file.set_len((FRAG_SEGMENTS * FRAG_STEP) as u64)?;
        let data = fragmented();
        for s in 0..FRAG_SEGMENTS {
            let off = s * FRAG_STEP;
            match s % 4 {
                0 | 1 => file.write_all_at(&data[off..off + FRAG_STEP], off as u64)?,
                2 => {} // A hole.
                _ => fallocate_raw(
                    &file,
                    FALLOC_FL_ZERO_RANGE | FALLOC_FL_KEEP_SIZE,
                    off,
                    FRAG_STEP,
                )?,
            }
        }
        file.sync_all()?;
        if name == "frag_a.bin" {
            continue;
        }
        for s in 0..FRAG_SEGMENTS {
            let off = s * FRAG_STEP;
            if s % 2 == 1 {
                let data = make_payload(PAGE + 16, 0x6100 + s as u64, off + 13);
                file.write_all_at(&data, (off + 13) as u64)?;
            } else {
                store(&file, off, &make_payload(512, 0x6200 + s as u64, off), cfg, report)?;
            }
        }
        file.sync_all()?;
    }

    // --- Case 7: Readers, writers and files that come and go, at once ---
    if cfg.enable_threads {
        report.mmap_writes += run_concurrent(&dir, large_len, cfg.enable_mmap)?;
    }

    sync_dir(&dir)?;
    try_drop_caches(cfg.drop_caches);
    run_fitrim(&dir, cfg.require_fitrim)?;

    verify_directed(root_dir, cfg)?;
    report.directed_files = expected.len();
    Ok(())
}

/// Stores to `conc_b` through mappings, with `pwrite(2)`s of other bytes of the very pages being
/// stored to, where neither may lose the other's, and `pwrite(2)`s to `conc_c`. A reader of
/// `conc_a`, which nobody writes, and a thread whose files take blocks and free them again must see
/// none of it, both running while the writers do. Returns how many stores went through mappings.
fn run_concurrent(dir: &Path, len: usize, enable_mmap: bool) -> io::Result<usize> {
    let orig = make_payload(len, 0x7001, 0);
    let paths = ["conc_a.bin", "conc_b.bin", "conc_c.bin"].map(|name| dir.join(name));
    for path in &paths {
        let file = open_rw_create(path)?;
        fallocate_raw(&file, 0, 0, len)?;
        file.write_all_at(&orig, 0)?;
        file.sync_all()?;
    }
    let [path_a, path_b, path_c] = paths;

    // The rounds the reader and the churner made since the first store, for the writer to wait for.
    let (reads, churns) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let (writing, stop) = (AtomicBool::new(false), AtomicBool::new(false));
    let start = Barrier::new(5);

    let reader = || -> io::Result<()> {
        let file = File::open(&path_a);
        start.wait();
        let file = file?;
        let mut buf = vec![0u8; PAGE];
        for step in 0usize.. {
            if stop.load(Ordering::Acquire) {
                break;
            }
            let during = writing.load(Ordering::Acquire);
            let off = (step * 17) % (len / PAGE) * PAGE;
            if enable_mmap && step % 2 == 0 {
                MmapSlice::new(&file, off, PAGE, false)?.read_into(&mut buf);
            } else {
                file.read_exact_at(&mut buf, off as u64)?;
            }
            check_bytes("conc_a", &file, off, &buf, &orig[off..off + PAGE], "beside writers")?;
            if during {
                reads.fetch_add(1, Ordering::Release);
            }
        }
        Ok(())
    };

    let churner = || -> io::Result<()> {
        start.wait();
        let mut buf = vec![0u8; 16 * PAGE];
        for round in 0u64.. {
            if stop.load(Ordering::Acquire) {
                break;
            }
            let during = writing.load(Ordering::Acquire);
            let path = dir.join(format!("conc_tmp_{}.bin", round % 24));
            let file = open_rw_create(&path)?;
            let data = make_payload(16 * PAGE, 0x7400 + round, 0);
            file.write_all_at(&data, 0)?;
            if round % 8 == 0 {
                file.sync_all()?;
            }
            file.read_exact_at(&mut buf, 0)?;
            check_bytes("conc_tmp", &file, 0, &buf, &data, "beside writers")?;
            drop(file);
            fs::remove_file(&path)?;
            if during {
                churns.fetch_add(1, Ordering::Release);
            }
        }
        Ok(())
    };

    let storer = || -> io::Result<usize> {
        let file = open_rw(&path_b);
        start.wait();
        let file = file?;
        let mut stores = 0;
        for p in (0..64usize).step_by(2) {
            let off = p * PAGE;
            let data = make_payload(256, 0x7100 + p as u64, off);
            if enable_mmap {
                MmapSlice::new(&file, off, 256, true)?.write_from(&data);
                stores += 1;
            } else {
                file.write_all_at(&data, off as u64)?;
            }
            writing.store(true, Ordering::Release);
            if p == 32 {
                // Halfway, until the others ran beside the first half.
                let deadline = Instant::now() + Duration::from_secs(30);
                while reads.load(Ordering::Acquire) == 0 || churns.load(Ordering::Acquire) == 0 {
                    if Instant::now() >= deadline {
                        return Err(io::Error::other(format!(
                            "no overlap with the writers in 30 s: {} reads, {} files made",
                            reads.load(Ordering::Acquire),
                            churns.load(Ordering::Acquire)
                        )));
                    }
                    std::thread::yield_now();
                }
            } else if p % 8 == 0 {
                std::thread::yield_now();
            }
        }
        file.sync_all()?;
        Ok(stores)
    };

    // `pwrite`s `len` bytes at `at` of every other page of the first 64, from page `first` on.
    let pwriter = |path: &Path, first: usize, at: usize, len: usize, tag: u64| -> io::Result<()> {
        let file = open_rw(path);
        start.wait();
        let file = file?;
        for p in (first..64).step_by(2) {
            let off = p * PAGE + at;
            file.write_all_at(&make_payload(len, tag + p as u64, off), off as u64)?;
            if p % 8 == first {
                std::thread::yield_now();
            }
        }
        file.sync_all()
    };

    std::thread::scope(|scope| {
        let background = [scope.spawn(reader), scope.spawn(churner)];
        let storer = scope.spawn(storer);
        let writers = [
            scope.spawn(|| pwriter(&path_b, 0, CONC_RACED_OFF, CONC_RACED_LEN, 0x7300)),
            scope.spawn(|| pwriter(&path_c, 1, 17, 512 - 17, 0x7200)),
        ];
        // Every thread is joined, and the background ones stopped, before any error is returned.
        let stores = joined(storer);
        let written = writers.map(joined);
        stop.store(true, Ordering::Release);
        let background = background.map(joined);
        for result in background.into_iter().chain(written) {
            result?;
        }
        stores
    })
}

fn joined<T>(thread: std::thread::ScopedJoinHandle<'_, io::Result<T>>) -> io::Result<T> {
    thread.join().unwrap_or_else(|_| Err(io::Error::other("a thread of the stress panicked")))
}

/// Verifies all files the directed cases left against [`expected_directed_files`].
pub fn verify_directed(root_dir: &Path, cfg: &StressConfig) -> io::Result<()> {
    for (rel, exp) in &expected_directed_files(cfg) {
        verify_file_exact(
            &root_dir.join(rel),
            exp,
            cfg.enable_mmap,
            cfg.require_dax,
            "directed verify",
        )?;
    }
    Ok(())
}

#[derive(Clone, Debug)]
enum Op {
    Pwrite {
        idx: usize,
        off: usize,
        len: usize,
    },
    Pread {
        idx: usize,
        off: usize,
        len: usize,
    },
    MmapWrite {
        idx: usize,
        off: usize,
        len: usize,
        msync_mode: u8,
    },
    MmapRead {
        idx: usize,
        off: usize,
        len: usize,
    },
    /// Stores through a mapping past the file's end, within its last page: no part of the file.
    StorePastEnd {
        idx: usize,
    },
    CopyFileRange {
        src: usize,
        dst: usize,
        src_off: usize,
        dst_off: usize,
        len: usize,
    },
    FallocPunchHole {
        idx: usize,
        off: usize,
        len: usize,
    },
    FallocZeroRange {
        idx: usize,
        off: usize,
        len: usize,
        keep_size: bool,
    },
    FallocDefault {
        idx: usize,
        off: usize,
        len: usize,
    },
    FallocKeepSize {
        idx: usize,
        off: usize,
        len: usize,
    },
    FallocCollapseRange {
        idx: usize,
        off: usize,
        len: usize,
    },
    FallocInsertRange {
        idx: usize,
        off: usize,
        len: usize,
    },
    Truncate {
        idx: usize,
        new_len: usize,
    },
    /// Unlinked and made again, with new contents.
    Recreate {
        idx: usize,
        len: usize,
    },
    FsyncAll,
}

/// A random walk over a pool of files, after fsx, holding what every one of them must read.
pub struct FileModel {
    cfg: StressConfig,
    files: Vec<Vec<u8>>,
    op_seq: u64,
    history: VecDeque<String>,
}

impl FileModel {
    pub fn new(cfg: StressConfig) -> Self {
        assert!(cfg.pool_files >= 2);
        assert!(cfg.max_file_len >= 2 * PAGE);
        Self {
            cfg,
            files: vec![Vec::new(); cfg.pool_files],
            op_seq: 0,
            history: VecDeque::with_capacity(64),
        }
    }

    pub fn files(&self) -> &[Vec<u8>] {
        &self.files
    }

    /// Replays `rounds` of `(seed, ops)` purely in memory to reconstruct exact ground truth for
    /// cold-reboot or host-side LISAFS/FIEMAP verification.
    pub fn replay_rounds(cfg: StressConfig, rounds: &[(u64, usize)]) -> Self {
        let mut model = Self::new(cfg);
        for &(seed, ops) in rounds {
            let mut rng = Rng::new(seed);
            for _ in 0..ops {
                let op = model.next_op(&mut rng);
                model.apply_model(&op);
            }
        }
        model
    }

    fn record(&mut self, desc: String) {
        if self.history.len() == 64 {
            self.history.pop_front();
        }
        self.history.push_back(desc);
    }

    fn pick_distinct_pair(&self, rng: &mut Rng) -> (usize, usize) {
        let a = rng.usize_lt(self.files.len());
        let mut b = rng.usize_lt(self.files.len() - 1);
        if b >= a {
            b += 1;
        }
        (a, b)
    }

    fn next_op(&self, rng: &mut Rng) -> Op {
        let n = self.files.len();
        let max_len = self.cfg.max_file_len;

        // An empty file is given contents first, so that every operation has some to work on.
        if let Some(empty_idx) = self.files.iter().position(|f| f.is_empty()) {
            let len = rng.usize_range(4 * PAGE, (256 * KIB).min(max_len));
            return Op::Pwrite { idx: empty_idx, off: 0, len };
        }

        let roll = rng.next_u64() % 100;
        match roll {
            0..=21 => {
                let idx = rng.usize_lt(n);
                let off = rng.pick_offset(max_len - 1);
                let len = rng.pick_len(max_len - off);
                Op::Pwrite { idx, off, len }
            }
            22..=39 if self.cfg.enable_mmap => {
                let idx = rng.usize_lt(n);
                let cur = self.files[idx].len();
                let off = rng.pick_offset(cur - 1);
                let len = rng.pick_len(cur - off);
                let msync_mode = (rng.next_u64() % 3) as u8;
                Op::MmapWrite { idx, off, len, msync_mode }
            }
            // Most files end amid a page; the few that don't are read.
            40..=42 if self.cfg.enable_mmap => {
                let idx = rng.usize_lt(n);
                match self.files[idx].len() {
                    cur if cur % PAGE == 0 => Op::Pread { idx, off: cur - PAGE, len: PAGE },
                    _ => Op::StorePastEnd { idx },
                }
            }
            40..=45 => {
                let idx = rng.usize_lt(n);
                let cur = self.files[idx].len();
                let off = rng.pick_offset(cur - 1);
                let len = rng.pick_len(cur - off);
                Op::Pread { idx, off, len }
            }
            46..=52 if self.cfg.enable_mmap => {
                let idx = rng.usize_lt(n);
                let cur = self.files[idx].len();
                let off = rng.pick_offset(cur - 1);
                let len = rng.pick_len(cur - off);
                Op::MmapRead { idx, off, len }
            }
            53..=62 => {
                // Half of them of whole blocks, half of any bytes.
                let (src, dst) = self.pick_distinct_pair(rng);
                let src_len = self.files[src].len();
                let aligned = rng.chance(1, 2) && src_len >= PAGE;
                if aligned {
                    let src_al = (src_len / PAGE) * PAGE;
                    let src_off = rng.pick_aligned_offset(src_al - PAGE);
                    let len = rng.pick_aligned_len((src_al - src_off).min(max_len));
                    let dst_off = rng.pick_aligned_offset(max_len - len);
                    Op::CopyFileRange { src, dst, src_off, dst_off, len }
                } else {
                    let src_off = rng.pick_offset(src_len - 1);
                    let len = rng.pick_len((src_len - src_off).min(max_len));
                    let dst_off = rng.pick_offset(max_len - len);
                    Op::CopyFileRange { src, dst, src_off, dst_off, len }
                }
            }
            63..=70 => {
                let idx = rng.usize_lt(n);
                let cur = self.files[idx].len();
                let off = rng.pick_offset(cur - 1);
                let len = rng.pick_len(cur - off);
                Op::FallocPunchHole { idx, off, len }
            }
            71..=77 => {
                let idx = rng.usize_lt(n);
                let cur = self.files[idx].len();
                let keep_size = rng.chance(1, 2);
                let off = rng.pick_offset(if keep_size { cur - 1 } else { max_len - 1 });
                let avail = if keep_size { cur - off } else { max_len - off };
                let len = rng.pick_len(avail);
                Op::FallocZeroRange { idx, off, len, keep_size }
            }
            78..=82 => {
                let idx = rng.usize_lt(n);
                let off = rng.pick_offset(max_len - 1);
                let len = rng.pick_len(max_len - off);
                if rng.chance(1, 2) {
                    Op::FallocDefault { idx, off, len }
                } else {
                    Op::FallocKeepSize { idx, off, len }
                }
            }
            83..=86 => {
                let idx = rng.usize_lt(n);
                let cur = self.files[idx].len();
                let max_end_pages = cur.saturating_sub(1) / PAGE;
                if max_end_pages >= 2 {
                    let off_page = rng.usize_lt(max_end_pages - 1);
                    let len_pages = rng.usize_range(1, (max_end_pages - off_page).min(64));
                    Op::FallocCollapseRange { idx, off: off_page * PAGE, len: len_pages * PAGE }
                } else {
                    Op::FsyncAll
                }
            }
            87..=90 => {
                let idx = rng.usize_lt(n);
                let cur = self.files[idx].len();
                let cur_pages = cur / PAGE;
                let headroom_pages = max_len.saturating_sub(cur) / PAGE;
                if cur_pages >= 1 && headroom_pages >= 1 {
                    let off_page = rng.usize_lt(cur_pages);
                    let len_pages = rng.usize_range(1, headroom_pages.min(64));
                    Op::FallocInsertRange { idx, off: off_page * PAGE, len: len_pages * PAGE }
                } else {
                    Op::FsyncAll
                }
            }
            91..=95 => {
                let idx = rng.usize_lt(n);
                let cur = self.files[idx].len();
                let new_len = if rng.chance(1, 2) && cur > PAGE {
                    rng.pick_offset(cur - 1)
                } else {
                    rng.pick_offset(max_len)
                };
                Op::Truncate { idx, new_len }
            }
            96..=98 => {
                let idx = rng.usize_lt(n);
                let len = rng.pick_len(max_len);
                Op::Recreate { idx, len }
            }
            _ => Op::FsyncAll,
        }
    }

    fn apply_model(&mut self, op: &Op) {
        self.op_seq += 1;
        let seq = self.op_seq;
        match *op {
            Op::Pwrite { idx, off, len } | Op::MmapWrite { idx, off, len, .. } => {
                if off + len > self.files[idx].len() {
                    self.files[idx].resize(off + len, 0);
                }
                fill_payload(&mut self.files[idx][off..off + len], seq, off);
            }
            Op::Pread { .. }
            | Op::MmapRead { .. }
            | Op::StorePastEnd { .. }
            | Op::FallocKeepSize { .. }
            | Op::FsyncAll => {}
            Op::Recreate { idx, len } => {
                self.files[idx] = make_payload(len, seq, 0);
            }
            Op::CopyFileRange { src, dst, src_off, dst_off, len } => {
                let slice = self.files[src][src_off..src_off + len].to_vec();
                if dst_off + len > self.files[dst].len() {
                    self.files[dst].resize(dst_off + len, 0);
                }
                self.files[dst][dst_off..dst_off + len].copy_from_slice(&slice);
            }
            Op::FallocPunchHole { idx, off, len } => {
                let end = (off + len).min(self.files[idx].len());
                if off < end {
                    self.files[idx][off..end].fill(0);
                }
            }
            Op::FallocZeroRange { idx, off, len, keep_size } => {
                if !keep_size && off + len > self.files[idx].len() {
                    self.files[idx].resize(off + len, 0);
                }
                let end = (off + len).min(self.files[idx].len());
                if off < end {
                    self.files[idx][off..end].fill(0);
                }
            }
            Op::FallocDefault { idx, off, len } => {
                if off + len > self.files[idx].len() {
                    self.files[idx].resize(off + len, 0);
                }
            }
            Op::FallocCollapseRange { idx, off, len } => {
                self.files[idx].drain(off..off + len);
            }
            Op::FallocInsertRange { idx, off, len } => {
                self.files[idx].splice(off..off, std::iter::repeat_n(0u8, len));
            }
            Op::Truncate { idx, new_len } => {
                self.files[idx].resize(new_len, 0);
            }
        }
    }

    fn file_path(model_dir: &Path, idx: usize) -> PathBuf {
        model_dir.join(format!("file_{idx:02}.bin"))
    }

    fn history_dump(&self) -> String {
        let mut s = format!("seed={:#x} op_seq={}\n", self.cfg.seed, self.op_seq);
        for h in &self.history {
            s.push_str("  ");
            s.push_str(h);
            s.push('\n');
        }
        s
    }

    /// Executes one deterministic round of `(seed, ops)` on `root_dir/model/`, advancing this model
    /// in lockstep and periodically verifying the entire pool byte-for-byte.
    pub fn run_round(
        &mut self,
        root_dir: &Path,
        seed: u64,
        ops: usize,
        create_fresh: bool,
        report: &mut StressReport,
    ) -> io::Result<()> {
        let model_dir = root_dir.join("model");
        fs::create_dir_all(&model_dir)?;
        let mut handles: Vec<File> = Vec::with_capacity(self.files.len());
        for idx in 0..self.files.len() {
            let path = Self::file_path(&model_dir, idx);
            let f = if create_fresh { open_rw_create(&path)? } else { open_rw(&path)? };
            handles.push(f);
        }

        let mut rng = Rng::new(seed);
        for step in 0..ops {
            let op = self.next_op(&mut rng);
            let next_seq = self.op_seq + 1;
            self.record(format!("#{next_seq}: {op:?}"));
            self.execute_op(&model_dir, &mut handles, &op, next_seq, report).map_err(|err| {
                io::Error::other(format!(
                    "op #{next_seq} {op:?} failed: {err}\n{}",
                    self.history_dump()
                ))
            })?;
            self.apply_model(&op);
            report.model_ops += 1;

            if self.cfg.verify_every > 0 && (step + 1) % self.cfg.verify_every == 0 {
                for f in &handles {
                    f.sync_all()?;
                }
                try_drop_caches(self.cfg.drop_caches);
                self.verify_pool(&model_dir, &handles)?;
            }
        }

        for f in &handles {
            f.sync_all()?;
        }
        sync_dir(&model_dir)?;
        try_drop_caches(self.cfg.drop_caches);
        self.verify_pool(&model_dir, &handles)?;
        Ok(())
    }

    fn execute_op(
        &self,
        model_dir: &Path,
        handles: &mut [File],
        op: &Op,
        next_seq: u64,
        report: &mut StressReport,
    ) -> io::Result<()> {
        let ctx = || self.history_dump();
        match *op {
            Op::Pwrite { idx, off, len } => {
                let buf = make_payload(len, next_seq, off);
                handles[idx].write_all_at(&buf, off as u64)?;
            }
            Op::Pread { idx, off, len } => {
                let mut got = vec![0u8; len];
                handles[idx].read_exact_at(&mut got, off as u64)?;
                check_bytes(
                    &format!("file[{idx}] pread"),
                    &handles[idx],
                    off,
                    &got,
                    &self.files[idx][off..off + len],
                    &ctx(),
                )?;
            }
            Op::MmapWrite { idx, off, len, msync_mode } => {
                let mut before = vec![0u8; len];
                mmap_read_pte_chunked(&handles[idx], off, &mut before)?;
                check_bytes(
                    &format!("file[{idx}] mmap-before-write"),
                    &handles[idx],
                    off,
                    &before,
                    &self.files[idx][off..off + len],
                    &ctx(),
                )?;
                let payload = make_payload(len, next_seq, off);
                mmap_write_pte_chunked(&handles[idx], off, &payload, msync_mode)?;
                report.mmap_writes += 1;
            }
            Op::StorePastEnd { idx } => {
                let (end, len) = past_end(self.files[idx].len());
                MmapSlice::new(&handles[idx], end, len, true)?
                    .write_from(&make_payload(len, next_seq, end));
                report.mmap_writes += 1;
            }
            Op::MmapRead { idx, off, len } => {
                let mut got = vec![0u8; len];
                mmap_read_pte_chunked(&handles[idx], off, &mut got)?;
                check_bytes(
                    &format!("file[{idx}] mmap-read"),
                    &handles[idx],
                    off,
                    &got,
                    &self.files[idx][off..off + len],
                    &ctx(),
                )?;
            }
            Op::CopyFileRange { src, dst, src_off, dst_off, len } => {
                copy_file_range_all(
                    &handles[src],
                    src_off as i64,
                    &handles[dst],
                    dst_off as i64,
                    len,
                )?;
                report.copy_file_ranges += 1;
            }
            Op::FallocPunchHole { idx, off, len } => {
                fallocate_raw(&handles[idx], FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, off, len)?;
                report.falloc_ops += 1;
            }
            Op::FallocZeroRange { idx, off, len, keep_size } => {
                let mode = if keep_size {
                    FALLOC_FL_ZERO_RANGE | FALLOC_FL_KEEP_SIZE
                } else {
                    FALLOC_FL_ZERO_RANGE
                };
                fallocate_raw(&handles[idx], mode, off, len)?;
                report.falloc_ops += 1;
            }
            Op::FallocDefault { idx, off, len } => {
                fallocate_raw(&handles[idx], 0, off, len)?;
                report.falloc_ops += 1;
            }
            Op::FallocKeepSize { idx, off, len } => {
                fallocate_raw(&handles[idx], FALLOC_FL_KEEP_SIZE, off, len)?;
                report.falloc_ops += 1;
            }
            Op::FallocCollapseRange { idx, off, len } => {
                fallocate_raw(&handles[idx], FALLOC_FL_COLLAPSE_RANGE, off, len)?;
                self.check_past_end(&handles[idx], self.files[idx].len() - len)?;
                report.falloc_ops += 1;
            }
            Op::FallocInsertRange { idx, off, len } => {
                fallocate_raw(&handles[idx], FALLOC_FL_INSERT_RANGE, off, len)?;
                self.check_past_end(&handles[idx], self.files[idx].len() + len)?;
                report.falloc_ops += 1;
            }
            Op::Truncate { idx, new_len } => {
                handles[idx].set_len(new_len as u64)?;
                if new_len < self.files[idx].len() {
                    self.check_past_end(&handles[idx], new_len)?;
                }
                report.truncates += 1;
            }
            Op::Recreate { idx, len } => {
                let path = Self::file_path(model_dir, idx);
                fs::remove_file(&path)?;
                let file = open_rw_create(&path)?;
                file.write_all_at(&make_payload(len, next_seq, 0), 0)?;
                handles[idx] = file;
                report.recreated += 1;
            }
            Op::FsyncAll => {
                for f in handles.iter() {
                    f.sync_all()?;
                }
                run_fitrim(model_dir, self.cfg.require_fitrim)?;
            }
        }
        Ok(())
    }

    /// Checks that a new mapping of a file whose end just moved, to `end`, has zeros past it, not
    /// what [`Op::StorePastEnd`] stored past the old one.
    fn check_past_end(&self, file: &File, end: usize) -> io::Result<()> {
        if !self.cfg.enable_mmap || end % PAGE == 0 {
            return Ok(());
        }
        let (end, len) = past_end(end);
        let mut got = vec![0u8; len];
        MmapSlice::new(file, end, len, false)?.read_into(&mut got);
        check_bytes("past the end", file, end, &got, &vec![0u8; len], &self.history_dump())
    }

    fn verify_pool(&self, model_dir: &Path, handles: &[File]) -> io::Result<()> {
        let ctx = self.history_dump();
        for (idx, exp) in self.files.iter().enumerate() {
            let path = Self::file_path(model_dir, idx);
            let actual_len = handles[idx].metadata()?.len() as usize;
            if actual_len != exp.len() {
                return Err(io::Error::other(format!(
                    "POOL SIZE MISMATCH {}: disk={} expected={}\n{ctx}",
                    path.display(),
                    actual_len,
                    exp.len()
                )));
            }
            if exp.is_empty() {
                continue;
            }
            let mut got = vec![0u8; exp.len()];
            handles[idx].read_exact_at(&mut got, 0)?;
            check_bytes(&format!("pool pread {idx}"), &handles[idx], 0, &got, exp, &ctx)?;
            if self.cfg.enable_mmap {
                mmap_read_pte_chunked(&handles[idx], 0, &mut got)?;
                check_bytes(&format!("pool mmap {idx}"), &handles[idx], 0, &got, exp, &ctx)?;
            }
        }
        Ok(())
    }

    /// Cold-reboot verification of every file in `root_dir/model/` against this replayed model.
    pub fn verify_on_disk(&self, root_dir: &Path) -> io::Result<()> {
        let model_dir = root_dir.join("model");
        for (idx, exp) in self.files.iter().enumerate() {
            let path = Self::file_path(&model_dir, idx);
            verify_file_exact(
                &path,
                exp,
                self.cfg.enable_mmap,
                self.cfg.require_dax,
                &format!("cold verify idx={idx}"),
            )?;
        }
        Ok(())
    }
}

/// Runs the directed cases, then a round of the model, under `root_dir`,
/// syncing all files and directories cleanly before returning.
pub fn run_full_suite(root_dir: &Path, cfg: &StressConfig) -> io::Result<StressReport> {
    fs::create_dir_all(root_dir)?;
    let mut report = StressReport::default();
    run_directed(root_dir, cfg, &mut report)?;
    let mut model = FileModel::new(*cfg);
    model.run_round(root_dir, cfg.seed, cfg.ops, true, &mut report)?;
    sync_dir(root_dir)?;
    Ok(report)
}

/// Verifies the directed cases' files, and the model's after `rounds`, under `root_dir`.
pub fn verify_full_suite(
    root_dir: &Path,
    cfg: &StressConfig,
    rounds: &[(u64, usize)],
) -> io::Result<()> {
    verify_directed(root_dir, cfg)?;
    let model = FileModel::replay_rounds(*cfg, rounds);
    model.verify_on_disk(root_dir)?;
    Ok(())
}

/// Computes all expected `(relative_path, contents)` pairs produced by [`run_full_suite`] so host
/// tests (e.g. `cladefs-gofer` over LISAFS + `FiemapInterceptChannel`) can check every byte
/// without storing oracle state on the disk under test.
pub fn expected_full_suite_files(
    cfg: &StressConfig,
    rounds: &[(u64, usize)],
) -> BTreeMap<String, Vec<u8>> {
    let mut out = expected_directed_files(cfg);
    let model = FileModel::replay_rounds(*cfg, rounds);
    for (idx, data) in model.files().iter().enumerate() {
        out.insert(format!("model/file_{idx:02}.bin"), data.clone());
    }
    out
}
