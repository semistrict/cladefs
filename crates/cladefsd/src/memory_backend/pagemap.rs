// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A VM process's private pages, as its pagemap says (`PAGEMAP_SCAN`,
//! `include/uapi/linux/fs.h`, Linux 6.7+, falling back to `pread` on `/proc/<pid>/pagemap` on
//! older kernels such as Linux 6.5–6.6; board 15517): those in memory or swapped, of no file's,
//! nor the zero page. What a guest stored since its memory was mapped, and pages a copy installed:
//! what a persist keeps.

use cladefs_core::pages::page_size;
use std::collections::HashSet;
// VM memory backend reads Linux /proc/<pid>/pagemap outside the simulation.
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::fd::AsRawFd;
// VM memory backend reads Linux /proc/<pid>/pagemap outside the simulation.
use std::os::unix::fs::FileExt as _;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

const PAGE_IS_FILE: u64 = 1 << 2;
const PAGE_IS_PRESENT: u64 = 1 << 3;
const PAGE_IS_SWAPPED: u64 = 1 << 4;
const PAGE_IS_PFNZERO: u64 = 1 << 5;

/// `/proc/<pid>/pagemap` 64-bit entry flags (`Documentation/admin-guide/mm/pagemap.rst`).
const PM_PRESENT: u64 = 1 << 63;
const PM_SWAP: u64 = 1 << 62;
const PM_FILE: u64 = 1 << 61;
const PM_UFFD_WP: u64 = 1 << 57;
const PM_MMAP_EXCLUSIVE: u64 = 1 << 56;
const PM_PFN_MASK: u64 = (1 << 55) - 1;
const PM_SWAP_TYPE_MASK: u64 = 0x1f;
const PM_SWAP_OFFSET_SHIFT: u32 = 5;
const PM_SWAP_OFFSET_MASK: u64 = (1 << 50) - 1;
/// `PTE_MARKER_UFFD_WP` (`BIT(0)`) stored in the swap offset of a `SWP_PTE_MARKER` entry.
const PTE_MARKER_UFFD_WP_OFFSET: u64 = 1;

/// `/proc/kpageflags` bit 24 (`include/uapi/linux/kernel-page-flags.h`, Linux 2.6.29+).
const KPF_ZERO_PAGE: u64 = 1 << 24;

// This kernel property is common to the process.
static PTE_MARKER_SWAP_TYPE: OnceLock<Option<u64>> = OnceLock::new();

/// Dynamically discovers the running kernel's `SWP_PTE_MARKER` swap type (5-bit value, e.g. 31)
/// by arming `UFFDIO_WRITEPROTECT` on an unpopulated 1-page `MAP_PRIVATE` memfd and reading its
/// `/proc/self/pagemap` entry once per process (board 15781).
///
/// On Linux 6.x/7.x, `UFFDIO_WRITEPROTECT` installs `PTE_MARKER_UFFD_WP` swap entries on
/// unpopulated `shmem`/`memfd` pages, and `PAGEMAP_SCAN` reports them with `PAGE_IS_SWAPPED`
/// (`!PAGE_IS_FILE`). Identifying `SWP_PTE_MARKER` lets `private_runs` exclude these non-present
/// markers without hardcoding Kconfig-dependent swap type numbers.
fn pte_marker_swap_type() -> Option<u64> {
    *PTE_MARKER_SWAP_TYPE.get_or_init(probe_pte_marker_swap_type)
}

fn probe_pte_marker_swap_type() -> Option<u64> {
    #[repr(C)]
    struct UffdApi {
        api: u64,
        features: u64,
        ioctls: u64,
    }
    #[repr(C)]
    struct UffdRange {
        start: u64,
        len: u64,
    }
    #[repr(C)]
    struct UffdRegister {
        range: UffdRange,
        mode: u64,
        ioctls: u64,
    }
    #[repr(C)]
    struct UffdWriteProtect {
        range: UffdRange,
        mode: u64,
    }
    const UFFD_API: u64 = 0xaa;
    const UFFDIO_API: u64 = (3 << 30) | ((size_of::<UffdApi>() as u64) << 16) | (0xaa << 8) | 0x3f;
    const UFFDIO_REGISTER: u64 =
        (3 << 30) | ((size_of::<UffdRegister>() as u64) << 16) | (0xaa << 8) | 0x00;
    const UFFDIO_WRITEPROTECT: u64 =
        (3 << 30) | ((size_of::<UffdWriteProtect>() as u64) << 16) | (0xaa << 8) | 0x06;
    const UFFDIO_REGISTER_MODE_WP: u64 = 1 << 1;
    const UFFDIO_WRITEPROTECT_MODE_WP: u64 = 1 << 0;
    const UFFD_USER_MODE_ONLY: libc::c_long = 1;

    let ps = page_size() as usize;
    // SAFETY: Creates a private 1-page memfd, maps it `MAP_PRIVATE`, arms UFFD-WP on its
    // unpopulated page, reads our own pagemap entry, and closes/unmaps all resources before return.
    unsafe {
        let memfd = libc::memfd_create(c"cladefs-pm-probe".as_ptr(), libc::MFD_CLOEXEC);
        if memfd < 0 {
            return None;
        }
        let mut result = None;
        if libc::ftruncate(memfd, ps as libc::off_t) == 0 {
            let ptr = libc::mmap(
                std::ptr::null_mut(),
                ps,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE,
                memfd,
                0,
            );
            if ptr != libc::MAP_FAILED {
                let base_flags = (libc::O_CLOEXEC | libc::O_NONBLOCK) as libc::c_long;
                let mut uffd = libc::syscall(libc::SYS_userfaultfd, base_flags) as libc::c_int;
                if uffd < 0 {
                    uffd = libc::syscall(libc::SYS_userfaultfd, base_flags | UFFD_USER_MODE_ONLY)
                        as libc::c_int;
                }
                if uffd >= 0 {
                    let mut api = UffdApi { api: UFFD_API, features: 0, ioctls: 0 };
                    if libc::ioctl(uffd, UFFDIO_API as _, &mut api) == 0 {
                        let range = UffdRange { start: ptr as u64, len: ps as u64 };
                        let mut reg =
                            UffdRegister { range, mode: UFFDIO_REGISTER_MODE_WP, ioctls: 0 };
                        if libc::ioctl(uffd, UFFDIO_REGISTER as _, &mut reg) == 0 {
                            let mut wp = UffdWriteProtect {
                                range: UffdRange { start: ptr as u64, len: ps as u64 },
                                mode: UFFDIO_WRITEPROTECT_MODE_WP,
                            };
                            if libc::ioctl(uffd, UFFDIO_WRITEPROTECT as _, &mut wp) == 0
                                && let Ok(pm) = File::open("/proc/self/pagemap")
                            {
                                let mut raw = [0u8; size_of::<u64>()];
                                let byte_off = (ptr as u64 / ps as u64) * size_of::<u64>() as u64;
                                // Without a complete kernel sample the page cannot be classified.
                                if read_at_to_eof(&pm, byte_off, &mut raw).ok()
                                    == Some(size_of::<u64>())
                                {
                                    let entry = u64::from_ne_bytes(raw);
                                    if (entry & (PM_PRESENT | PM_SWAP | PM_UFFD_WP))
                                        == (PM_SWAP | PM_UFFD_WP)
                                        && ((entry >> PM_SWAP_OFFSET_SHIFT) & PM_SWAP_OFFSET_MASK)
                                            == PTE_MARKER_UFFD_WP_OFFSET
                                    {
                                        result = Some(entry & PM_SWAP_TYPE_MASK);
                                    }
                                }
                            }
                        }
                    }
                    libc::close(uffd);
                }
                libc::munmap(ptr, ps);
            }
        }
        libc::close(memfd);
        result
    }
}

fn is_uffd_wp_marker(entry: u64, marker_type: Option<u64>) -> bool {
    marker_type.is_some_and(|ty| {
        (entry & (PM_PRESENT | PM_SWAP | PM_UFFD_WP)) == (PM_SWAP | PM_UFFD_WP)
            && (entry & PM_SWAP_TYPE_MASK) == ty
            && ((entry >> PM_SWAP_OFFSET_SHIFT) & PM_SWAP_OFFSET_MASK) == PTE_MARKER_UFFD_WP_OFFSET
    })
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PageRegion {
    start: u64,
    end: u64,
    categories: u64,
}

#[repr(C)]
#[derive(Default)]
struct ScanArg {
    size: u64,
    flags: u64,
    start: u64,
    end: u64,
    walk_end: u64,
    vec: u64,
    vec_len: u64,
    max_pages: u64,
    category_inverted: u64,
    category_mask: u64,
    category_anyof_mask: u64,
    return_mask: u64,
}

/// `_IOWR('f', 16, struct pm_scan_arg)`.
pub(super) const PAGEMAP_SCAN: u64 =
    (3 << 30) | ((size_of::<ScanArg>() as u64) << 16) | (0x66 << 8) | 16;

/// How many regions a `PAGEMAP_SCAN` ioctl returns at a time.
const REGIONS: usize = 512;

/// How many 8-byte `/proc/<pid>/pagemap` entries the fallback `pread`s per syscall (32 KiB =
/// 16 MiB of 4 KiB VA space per read).
const PREAD_ENTRIES: usize = 4096;

/// Whether the running kernel supports `PAGEMAP_SCAN` (Linux 6.7+). Cleared once `ENOTTY`,
/// `ENOSYS`, or `EOPNOTSUPP` is observed so Linux 6.5–6.6 hosts fall back to `pread` without
/// retrying the ioctl on every scan (board 15517).
// The ioctl is a kernel capability shared by the process.
static PAGEMAP_SCAN_SUPPORTED: AtomicBool = AtomicBool::new(true);

// This process reads one host kernel page table.
static KPAGEFLAGS: OnceLock<File> = OnceLock::new();
// This process reads one host kernel page table.
static KPAGEFLAGS_DENIED: AtomicBool = AtomicBool::new(false);

fn kpageflags() -> io::Result<Option<&'static File>> {
    if let Some(file) = KPAGEFLAGS.get() {
        return Ok(Some(file));
    }
    if KPAGEFLAGS_DENIED.load(Ordering::Acquire) {
        return Ok(None);
    }
    match File::open("/proc/kpageflags") {
        Ok(file) => {
            // Another thread may have initialized `KPAGEFLAGS` concurrently.
            let _ = KPAGEFLAGS.set(file);
            Ok(KPAGEFLAGS.get())
        }
        Err(err)
            if matches!(err.raw_os_error(), Some(libc::EACCES | libc::EPERM | libc::ENOENT)) =>
        {
            KPAGEFLAGS_DENIED.store(true, Ordering::Release);
            Ok(None)
        }
        // Transient open errors (e.g. EMFILE/ENFILE) must not permanently poison future scans.
        Err(err) => Err(err),
    }
}

/// Non-file resident/swapped pages in a scanned range, split between private anonymous pages
/// (holding guest RAM or swap) and shared zero pages (`PAGE_IS_PFNZERO`).
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct ScannedPages {
    /// Private anonymous pages (`(PRESENT || SWAPPED) && !FILE && !PFNZERO && !PTE_MARKER_UFFD_WP`).
    pub(super) private: Vec<Range<u64>>,
    /// Shared zero pages (`PRESENT && !FILE && PFNZERO`).
    ///
    /// On Linux 6.12+ (`try_to_map_unused_to_zeropage`, commit `b1f202060afe`), splitting a 2 MiB
    /// anonymous THP (e.g. via `MADV_COLD`, `MADV_PAGEOUT`, reclaim, or compaction) remaps every
    /// all-zero 4 KiB subpage to the shared kernel `ZERO_PAGE`, even if that page previously held
    /// committed non-zero bytes and was later overwritten with zeros. KSM (`merge_zero_pages`) can
    /// do the same on any `MAP_PRIVATE` mapping.
    pub(super) zero: Vec<Range<u64>>,
}

/// The private pages from `start` to `end` of the process whose pagemap is `pagemap`, as runs of
/// its addresses, in order, apart. Excludes shared zero pages (`PAGE_IS_PFNZERO`) for RSS
/// accounting (`ReclaimScan`).
pub(super) fn private_runs(pagemap: &File, start: u64, end: u64) -> io::Result<Vec<Range<u64>>> {
    Ok(scan_runs_with(pagemap, start, end, &PAGEMAP_SCAN_SUPPORTED, false)?.private)
}

/// Non-file pages from `start` to `end`, returning both private anonymous runs and shared zero
/// page (`PAGE_IS_PFNZERO`) runs in one scan.
pub(super) fn scan_non_file_runs(pagemap: &File, start: u64, end: u64) -> io::Result<ScannedPages> {
    scan_runs_with(pagemap, start, end, &PAGEMAP_SCAN_SUPPORTED, true)
}

fn scan_runs_with(
    pagemap: &File,
    start: u64,
    end: u64,
    scan_supported: &AtomicBool,
    collect_zero: bool,
) -> io::Result<ScannedPages> {
    if start >= end {
        return Ok(ScannedPages::default());
    }
    if scan_supported.load(Ordering::Acquire) {
        match scan_runs_ioctl(pagemap, start, end, collect_zero) {
            Ok(scanned) => return Ok(scanned),
            Err(err)
                if matches!(
                    err.raw_os_error(),
                    Some(libc::ENOTTY | libc::ENOSYS | libc::EOPNOTSUPP)
                ) =>
            {
                if scan_supported.swap(false, Ordering::Release) {
                    log::info!(
                        "cladefsd: PAGEMAP_SCAN ioctl unsupported ({err}); falling back to \
                         /proc/<pid>/pagemap pread"
                    );
                }
            }
            Err(err) => return Err(err),
        }
    }
    scan_runs_pread(pagemap, start, end, collect_zero)
}

fn scan_runs_ioctl(
    pagemap: &File,
    start: u64,
    end: u64,
    collect_zero: bool,
) -> io::Result<ScannedPages> {
    let mut out = ScannedPages::default();
    let mut regions = vec![PageRegion::default(); REGIONS];
    let mut scratch: Vec<u8> = Vec::new();
    let (category_inverted, category_mask, return_mask) = if collect_zero {
        (PAGE_IS_FILE, PAGE_IS_FILE, PAGE_IS_PRESENT | PAGE_IS_SWAPPED | PAGE_IS_PFNZERO)
    } else {
        // Of no file's, not the zero page: both clear.
        (
            PAGE_IS_FILE | PAGE_IS_PFNZERO,
            PAGE_IS_FILE | PAGE_IS_PFNZERO,
            PAGE_IS_PRESENT | PAGE_IS_SWAPPED,
        )
    };
    let mut at = start;
    while at < end {
        let mut arg = ScanArg {
            size: size_of::<ScanArg>() as u64,
            start: at,
            end,
            vec: regions.as_mut_ptr() as u64,
            vec_len: REGIONS as u64,
            category_inverted,
            category_mask,
            category_anyof_mask: PAGE_IS_PRESENT | PAGE_IS_SWAPPED,
            return_mask,
            ..ScanArg::default()
        };
        // SAFETY: PAGEMAP_SCAN, with its argument and the regions it fills, which outlive it.
        let found = unsafe { libc::ioctl(pagemap.as_raw_fd(), PAGEMAP_SCAN as _, &mut arg) };
        if found < 0 {
            return Err(io::Error::last_os_error());
        }
        for region in &regions[..found as usize] {
            if collect_zero && (region.categories & PAGE_IS_PFNZERO) != 0 {
                push_run(&mut out.zero, region.start, region.end);
            } else if (region.categories & PAGE_IS_SWAPPED) != 0
                && let Some(marker_type) = pte_marker_swap_type()
            {
                push_non_marker_swapped_runs(
                    pagemap,
                    region.start,
                    region.end,
                    marker_type,
                    &mut scratch,
                    &mut out.private,
                )?;
            } else {
                push_run(&mut out.private, region.start, region.end);
            }
        }
        if arg.walk_end <= at {
            return Err(io::Error::other(format!("a pagemap scan stuck at {at:#x}")));
        }
        at = arg.walk_end;
    }
    Ok(out)
}

/// Filters `PTE_MARKER_UFFD_WP` swap markers out of a `PAGEMAP_SCAN` `PAGE_IS_SWAPPED` region so
/// unpopulated UFFD-WP-protected `shmem`/`memfd` pages are not mistaken for swapped-out private
/// pages (board 15781).
fn push_non_marker_swapped_runs(
    pagemap: &File,
    start: u64,
    end: u64,
    marker_type: u64,
    raw: &mut Vec<u8>,
    runs: &mut Vec<Range<u64>>,
) -> io::Result<()> {
    let ps = page_size();
    let mut at = start;
    while at < end {
        let pages = ((end - at) / ps).min(PREAD_ENTRIES as u64) as usize;
        let want = pages * size_of::<u64>();
        if raw.len() < want {
            raw.resize(want, 0);
        }
        let byte_off = (at / ps)
            .checked_mul(size_of::<u64>() as u64)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        let got = read_at_to_eof(pagemap, byte_off, &mut raw[..want])?;
        let count = got / size_of::<u64>();
        for (i, chunk) in raw[..count * size_of::<u64>()].chunks_exact(size_of::<u64>()).enumerate()
        {
            let entry = u64::from_ne_bytes(chunk.try_into().expect("8-byte pagemap entry"));
            if is_uffd_wp_marker(entry, Some(marker_type)) {
                continue;
            }
            let page_start = at + (i as u64) * ps;
            push_run(runs, page_start, page_start + ps);
        }
        if got < want {
            break;
        }
        at += (count as u64) * ps;
    }
    Ok(())
}

/// Fallback scanner for Linux < 6.7 (`ENOTTY` on `PAGEMAP_SCAN`): reads 8-byte entries from
/// `/proc/<pid>/pagemap` in chunks and classifies `(PM_PRESENT || PM_SWAP) && !PM_FILE` into
/// private pages vs shared zero pages (`KPF_ZERO_PAGE` / non-exclusive present anonymous pages),
/// while excluding `PTE_MARKER_UFFD_WP` swap markers (board 15781).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreadPageClass {
    Ignore,
    Private,
    Zero,
}

/// Classifies a single 64-bit `/proc/<pid>/pagemap` entry for the `pread` fallback scanner.
///
/// Only pages proven to be `KPF_ZERO_PAGE` (via an unmasked PFN and `/proc/kpageflags`) return
/// [`PreadPageClass::Zero`]. When PFNs are masked (`pfn == 0`, without `CAP_SYS_ADMIN`) or
/// `/proc/kpageflags` is denied, a present non-file non-exclusive anonymous page cannot be
/// distinguished from a CoW-shared or KSM non-zero page, so it is classified conservatively as
/// [`PreadPageClass::Private`] (never `Zero`, preventing callers from filling zeros over or
/// omitting a shared non-zero page).
fn classify_pread_entry<F>(
    entry: u64,
    marker_type: Option<u64>,
    mut check_zero_pfn: F,
) -> io::Result<PreadPageClass>
where
    F: FnMut(u64) -> io::Result<Option<bool>>,
{
    let present = (entry & PM_PRESENT) != 0;
    let swapped = (entry & PM_SWAP) != 0;
    let file = (entry & PM_FILE) != 0;
    if (!present && !swapped) || file || is_uffd_wp_marker(entry, marker_type) {
        return Ok(PreadPageClass::Ignore);
    }
    if swapped || (entry & PM_MMAP_EXCLUSIVE) != 0 {
        return Ok(PreadPageClass::Private);
    }
    let pfn = entry & PM_PFN_MASK;
    if pfn == 0 {
        return Ok(PreadPageClass::Private);
    }
    match check_zero_pfn(pfn)? {
        Some(true) => Ok(PreadPageClass::Zero),
        Some(false) | None => Ok(PreadPageClass::Private),
    }
}

fn scan_runs_pread(
    pagemap: &File,
    start: u64,
    end: u64,
    collect_zero: bool,
) -> io::Result<ScannedPages> {
    let ps = page_size();
    if start >= end {
        return Ok(ScannedPages::default());
    }
    if !start.is_multiple_of(ps) || !end.is_multiple_of(ps) {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let mut out = ScannedPages::default();
    let mut raw = vec![0u8; PREAD_ENTRIES * size_of::<u64>()];
    let mut zero_pfns: HashSet<u64> = HashSet::new();
    let mut kpf_loaded: Option<Option<&'static File>> = None;
    let marker_type = pte_marker_swap_type();
    let mut at = start;
    while at < end {
        let pages = ((end - at) / ps).min(PREAD_ENTRIES as u64) as usize;
        let want = pages * size_of::<u64>();
        let byte_off = (at / ps)
            .checked_mul(size_of::<u64>() as u64)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        let got = read_at_to_eof(pagemap, byte_off, &mut raw[..want])?;
        let count = got / size_of::<u64>();
        for (i, chunk) in raw[..count * size_of::<u64>()].chunks_exact(size_of::<u64>()).enumerate()
        {
            let entry = u64::from_ne_bytes(chunk.try_into().expect("8-byte pagemap entry"));
            let class = classify_pread_entry(entry, marker_type, |pfn| {
                let kpf = match kpf_loaded {
                    Some(cached) => cached,
                    None => {
                        let opened = kpageflags()?;
                        kpf_loaded = Some(opened);
                        opened
                    }
                };
                match kpf {
                    Some(kpf) => Ok(Some(is_zero_pfn(kpf, pfn, &mut zero_pfns)?)),
                    None => Ok(None),
                }
            })?;
            let page_start = at + (i as u64) * ps;
            match class {
                PreadPageClass::Ignore => {}
                PreadPageClass::Private => {
                    push_run(&mut out.private, page_start, page_start + ps);
                }
                PreadPageClass::Zero if collect_zero => {
                    push_run(&mut out.zero, page_start, page_start + ps);
                }
                PreadPageClass::Zero => {}
            }
        }
        if got < want {
            break;
        }
        at += (count as u64) * ps;
    }
    Ok(out)
}

fn is_zero_pfn(kpf: &File, pfn: u64, zero_pfns: &mut HashSet<u64>) -> io::Result<bool> {
    if zero_pfns.contains(&pfn) {
        return Ok(true);
    }
    let off = pfn
        .checked_mul(size_of::<u64>() as u64)
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
    let mut raw = [0u8; size_of::<u64>()];
    let got = read_at_to_eof(kpf, off, &mut raw)?;
    if got != size_of::<u64>() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("short /proc/kpageflags read for pfn {pfn:#x} ({got} bytes)"),
        ));
    }
    let flags = u64::from_ne_bytes(raw);
    if (flags & KPF_ZERO_PAGE) != 0 {
        zero_pfns.insert(pfn);
        Ok(true)
    } else {
        Ok(false)
    }
}

fn read_at_to_eof(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match file.read_at(&mut buf[filled..], offset + filled as u64) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

fn push_run(runs: &mut Vec<Range<u64>>, start: u64, end: u64) {
    match runs.last_mut() {
        Some(last) if last.end == start => last.end = end,
        _ => runs.push(start..end),
    }
}

#[cfg(test)]
#[allow(
    clippy::single_range_in_vec_init,
    reason = "a list of one page run is a list of runs, as the code under test takes"
)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn assert_ioctl_matches(
        res: io::Result<ScannedPages>,
        expected: &ScannedPages,
        context: &str,
    ) {
        match res {
            Ok(got) => assert_eq!(&got, expected, "{context}"),
            Err(err)
                if matches!(
                    err.raw_os_error(),
                    Some(libc::ENOTTY | libc::ENOSYS | libc::EOPNOTSUPP)
                ) => {}
            Err(err) => panic!("{context}: unexpected PAGEMAP_SCAN error: {err}"),
        }
    }

    /// board 15517: `private_runs_pread` must match `PAGEMAP_SCAN` across untouched pages,
    /// read-only shared zero pages, written anonymous pages, clean file-backed `MAP_PRIVATE`
    /// pages, and CoW-written file-backed `MAP_PRIVATE` pages.
    #[test]
    fn pread_fallback_matches_pagemap_scan_on_anon_zero_and_cow_file_pages() {
        let ps = page_size() as usize;
        let anon_len = 8 * ps;
        // SAFETY: Anonymous private mapping owned by this test and unmapped before return.
        let anon = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                anon_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(anon, libc::MAP_FAILED);

        // Page 0: untouched.
        // Page 1: read-only (faults in the shared ZERO_PAGE — must NOT appear as private!).
        // Pages 2..=3: written (private, coalesced into one run).
        // Page 4: untouched.
        // Page 5: written (separate private run).
        // Pages 6..=7: read-only zero pages.
        // SAFETY: Within the valid `anon_len` mapping.
        unsafe {
            let p = anon as *mut u8;
            let z1 = std::ptr::read_volatile(p.add(ps));
            assert_eq!(z1, 0);
            std::ptr::write_volatile(p.add(2 * ps), 0xAA);
            std::ptr::write_volatile(p.add(3 * ps), 0xBB);
            std::ptr::write_volatile(p.add(5 * ps), 0xCC);
            let z6 = std::ptr::read_volatile(p.add(6 * ps));
            let z7 = std::ptr::read_volatile(p.add(7 * ps));
            assert_eq!((z6, z7), (0, 0));
        }

        let mut tmp = tempfile::tempfile().unwrap();
        tmp.write_all(&vec![0x55u8; 4 * ps]).unwrap();
        tmp.flush().unwrap();
        let file_len = 4 * ps;
        // SAFETY: File-backed `MAP_PRIVATE` mapping owned by this test and unmapped before return.
        let fmap = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                file_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE,
                tmp.as_raw_fd(),
                0,
            )
        };
        assert_ne!(fmap, libc::MAP_FAILED);
        // Page 0: untouched file page.
        // Page 1: read-only file page (`PM_FILE` — must NOT appear as private!).
        // Page 2: CoW-written file page (private!).
        // Page 3: read-only file page.
        // SAFETY: Within the valid `file_len` mapping.
        unsafe {
            let p = fmap as *mut u8;
            assert_eq!(std::ptr::read_volatile(p.add(ps)), 0x55);
            std::ptr::write_volatile(p.add(2 * ps), 0x99);
            assert_eq!(std::ptr::read_volatile(p.add(3 * ps)), 0x55);
        }

        let pagemap = File::open("/proc/self/pagemap").unwrap();
        let anon_base = anon as u64;
        let expected_anon_private = vec![
            anon_base + 2 * ps as u64..anon_base + 4 * ps as u64,
            anon_base + 5 * ps as u64..anon_base + 6 * ps as u64,
        ];
        let expected_anon_zero = vec![
            anon_base + ps as u64..anon_base + 2 * ps as u64,
            anon_base + 6 * ps as u64..anon_base + 8 * ps as u64,
        ];
        let mut page1_raw = [0u8; size_of::<u64>()];
        let page1_off = ((anon_base + ps as u64) / ps as u64) * size_of::<u64>() as u64;
        assert_eq!(read_at_to_eof(&pagemap, page1_off, &mut page1_raw).unwrap(), size_of::<u64>());
        let has_pfn_and_kpf = (u64::from_ne_bytes(page1_raw) & PM_PFN_MASK) != 0
            && kpageflags().ok().flatten().is_some();

        let got_anon_pread =
            scan_runs_pread(&pagemap, anon_base, anon_base + anon_len as u64, true).unwrap();
        if has_pfn_and_kpf {
            assert_eq!(got_anon_pread.private, expected_anon_private);
            assert_eq!(got_anon_pread.zero, expected_anon_zero);
        } else {
            // Without `CAP_SYS_ADMIN` (masked PFNs or denied `/proc/kpageflags`), `pread` cannot
            // distinguish `ZERO_PAGE` from a shared CoW/KSM non-zero page, so it conservatively
            // classifies present non-exclusive anonymous pages as `private` and leaves `zero`
            // empty.
            assert!(
                got_anon_pread.zero.is_empty(),
                "pread must never emit unverified zero runs without PFN+kpageflags: \
                 {got_anon_pread:?}"
            );
            assert_eq!(
                got_anon_pread.private,
                vec![
                    anon_base + ps as u64..anon_base + 4 * ps as u64,
                    anon_base + 5 * ps as u64..anon_base + 8 * ps as u64,
                ]
            );
        }

        let file_base = fmap as u64;
        let expected_file = vec![file_base + 2 * ps as u64..file_base + 3 * ps as u64];
        let got_file_pread =
            scan_runs_pread(&pagemap, file_base, file_base + file_len as u64, true).unwrap();
        assert_eq!(got_file_pread.private, expected_file);
        assert!(got_file_pread.zero.is_empty());

        // `PAGEMAP_SCAN` always reports exact `PAGE_IS_PFNZERO` even without `CAP_SYS_ADMIN`.
        assert_ioctl_matches(
            scan_runs_ioctl(&pagemap, anon_base, anon_base + anon_len as u64, true),
            &ScannedPages {
                private: expected_anon_private.clone(),
                zero: expected_anon_zero,
            },
            "anon collect_zero ioctl classification",
        );
        assert_ioctl_matches(
            scan_runs_ioctl(&pagemap, anon_base, anon_base + anon_len as u64, false),
            &ScannedPages { private: expected_anon_private, zero: Vec::new() },
            "anon private-only parity",
        );
        assert_ioctl_matches(
            scan_runs_ioctl(&pagemap, file_base, file_base + file_len as u64, true),
            &got_file_pread,
            "file CoW parity",
        );

        // SAFETY: Unmapping the two regions mapped above.
        unsafe {
            libc::munmap(anon, anon_len);
            libc::munmap(fmap, file_len);
        }
    }

    /// board 15517: on Linux < 6.7 (`ENOTTY` on `PAGEMAP_SCAN`), `private_runs_with` caches the
    /// fallback flag and returns the right runs via `pread`.
    #[test]
    fn enotty_caches_pread_fallback() {
        fault_injection::seccomp::refuse_system_call(
            libc::SYS_ioctl,
            &[(1, PAGEMAP_SCAN as u32)],
            libc::ENOTTY as u16,
        );
        let ps = page_size() as usize;
        // SAFETY: Anonymous mapping owned by this test and unmapped before return.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                2 * ps,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(ptr, libc::MAP_FAILED);
        // SAFETY: Within the valid mapping.
        unsafe { std::ptr::write_volatile((ptr as *mut u8).add(ps), 0x42) };

        let pagemap = File::open("/proc/self/pagemap").unwrap();
        let supported = AtomicBool::new(true);
        let base = ptr as u64;
        let runs =
            scan_runs_with(&pagemap, base, base + (2 * ps) as u64, &supported, false).unwrap();
        assert!(!supported.load(Ordering::Acquire), "ENOTTY must cache fallback");
        assert_eq!(runs.private, vec![base + ps as u64..base + 2 * ps as u64]);

        // Second call stays on the cached `pread` path and returns identical runs.
        let runs2 =
            scan_runs_with(&pagemap, base, base + (2 * ps) as u64, &supported, false).unwrap();
        assert_eq!(runs2, runs);

        // SAFETY: Unmapping the region mapped above.
        unsafe { libc::munmap(ptr, 2 * ps) };
    }

    /// Board 15781: `UFFDIO_WRITEPROTECT` on an unpopulated `MAP_PRIVATE` memfd installs
    /// `PTE_MARKER_UFFD_WP` swap markers (`PM_SWAP | PM_UFFD_WP`, `swp_type = SWP_PTE_MARKER`).
    /// Both `PAGEMAP_SCAN` and the `/proc/<pid>/pagemap` pread fallback must exclude those
    /// non-present markers and report only genuinely CoW-written private pages.
    #[test]
    fn uffd_wp_marker_on_unpopulated_memfd_is_not_reported_as_private() {
        #[repr(C)]
        struct UffdApi {
            api: u64,
            features: u64,
            ioctls: u64,
        }
        #[repr(C)]
        struct UffdRange {
            start: u64,
            len: u64,
        }
        #[repr(C)]
        struct UffdRegister {
            range: UffdRange,
            mode: u64,
            ioctls: u64,
        }
        #[repr(C)]
        struct UffdWriteProtect {
            range: UffdRange,
            mode: u64,
        }
        const UFFD_API: u64 = 0xaa;
        const UFFDIO_API: u64 =
            (3 << 30) | ((size_of::<UffdApi>() as u64) << 16) | (0xaa << 8) | 0x3f;
        const UFFDIO_REGISTER: u64 =
            (3 << 30) | ((size_of::<UffdRegister>() as u64) << 16) | (0xaa << 8) | 0x00;
        const UFFDIO_WRITEPROTECT: u64 =
            (3 << 30) | ((size_of::<UffdWriteProtect>() as u64) << 16) | (0xaa << 8) | 0x06;
        const UFFDIO_REGISTER_MODE_WP: u64 = 1 << 1;
        const UFFDIO_WRITEPROTECT_MODE_WP: u64 = 1 << 0;

        let ps = page_size() as usize;
        let len = 4 * ps;
        // SAFETY: Allocates a private 4-page memfd, writes page 2, arms UFFD-WP across all 4
        // pages, verifies pagemap filtering, and cleans up all fds/mappings before returning.
        unsafe {
            let memfd = libc::memfd_create(c"cladefs-wp-marker-test".as_ptr(), libc::MFD_CLOEXEC);
            assert!(memfd >= 0);
            assert_eq!(libc::ftruncate(memfd, len as libc::off_t), 0);
            let ptr = libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE,
                memfd,
                0,
            );
            assert_ne!(ptr, libc::MAP_FAILED);
            // Page 0, 1, 3: unpopulated memfd pages; Page 2: genuine CoW private page.
            std::ptr::write_volatile((ptr as *mut u8).add(2 * ps), 0x77);

            let uffd = libc::syscall(
                libc::SYS_userfaultfd,
                (libc::O_CLOEXEC | libc::O_NONBLOCK) as libc::c_long,
            ) as libc::c_int;
            if uffd >= 0 {
                let mut api = UffdApi { api: UFFD_API, features: 0, ioctls: 0 };
                assert_eq!(libc::ioctl(uffd, UFFDIO_API as _, &mut api), 0);
                let range = UffdRange { start: ptr as u64, len: len as u64 };
                let mut reg = UffdRegister { range, mode: UFFDIO_REGISTER_MODE_WP, ioctls: 0 };
                assert_eq!(libc::ioctl(uffd, UFFDIO_REGISTER as _, &mut reg), 0);
                let mut wp = UffdWriteProtect {
                    range: UffdRange { start: ptr as u64, len: len as u64 },
                    mode: UFFDIO_WRITEPROTECT_MODE_WP,
                };
                assert_eq!(libc::ioctl(uffd, UFFDIO_WRITEPROTECT as _, &mut wp), 0);

                let pagemap = File::open("/proc/self/pagemap").unwrap();
                let base = ptr as u64;
                let expected = [base + 2 * ps as u64..base + 3 * ps as u64];
                let pread_scanned =
                    scan_runs_pread(&pagemap, base, base + len as u64, true).unwrap();
                assert_eq!(
                    pread_scanned.private.as_slice(),
                    &expected,
                    "pread fallback must exclude PTE_MARKER_UFFD_WP entries"
                );
                assert!(
                    pread_scanned.zero.is_empty(),
                    "pread fallback must not report PTE_MARKER_UFFD_WP as zero pages"
                );
                assert_ioctl_matches(
                    scan_runs_ioctl(&pagemap, base, base + len as u64, true),
                    &pread_scanned,
                    "PAGEMAP_SCAN must match pread fallback on PTE_MARKER_UFFD_WP entries",
                );
                libc::close(uffd);
            }
            libc::munmap(ptr, len);
            libc::close(memfd);
        }
    }

    /// Linux 6.12+ (`try_to_map_unused_to_zeropage`, commit `b1f202060afe`) remaps all-zero 4 KiB
    /// subpages of a split anonymous THP to the shared `ZERO_PAGE` (`PAGE_IS_PFNZERO`). Both
    /// `PAGEMAP_SCAN` and the `/proc/<pid>/pagemap` pread fallback must classify them in
    /// `ScannedPages::zero` (and keep non-zero siblings in `ScannedPages::private`).
    #[test]
    fn scan_non_file_classifies_thp_split_zero_pages_in_ioctl_and_pread() {
        const THP: usize = 2 << 20;
        let ps = page_size() as usize;
        let map_len = 2 * THP;
        // SAFETY: Anonymous private mapping owned by this test and unmapped before return.
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                map_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        assert_ne!(raw, libc::MAP_FAILED);
        let raw_addr = raw as usize;
        let aligned = raw_addr.next_multiple_of(THP);
        // SAFETY: `aligned..aligned + THP` lies strictly inside `raw..raw + 2 * THP`.
        unsafe {
            assert_eq!(libc::madvise(aligned as *mut libc::c_void, THP, libc::MADV_HUGEPAGE), 0);
            std::ptr::write_bytes(aligned as *mut u8, 0x55, THP);
            // Overwrite pages 0..2 with zeros, keeping page 2 non-zero (`0x55`).
            std::ptr::write_bytes(aligned as *mut u8, 0x00, 2 * ps);
            assert_eq!(libc::madvise(aligned as *mut libc::c_void, ps, libc::MADV_COLD), 0);
        }

        let pagemap = File::open("/proc/self/pagemap").unwrap();
        let start = aligned as u64;
        let end = start + (3 * ps) as u64;
        let pread_res = scan_runs_pread(&pagemap, start, end, true).unwrap();
        let mut p0_raw = [0u8; size_of::<u64>()];
        let p0_off = (start / ps as u64) * size_of::<u64>() as u64;
        assert_eq!(read_at_to_eof(&pagemap, p0_off, &mut p0_raw).unwrap(), size_of::<u64>());
        let has_pfn_and_kpf = (u64::from_ne_bytes(p0_raw) & PM_PFN_MASK) != 0
            && kpageflags().ok().flatten().is_some();
        // Page 2 must always be private; pages 0..2 must be classified in `zero` (when proven
        // `ZERO_PAGE`) or `private` (without THP split dedup or without PFN+kpageflags), never
        // omitted from both.
        assert!(
            pread_res.private.iter().any(|r| r.contains(&(start + (2 * ps) as u64))),
            "non-zero page 2 must be classified as private: {pread_res:?}"
        );
        for page_idx in 0..2u64 {
            let addr = start + page_idx * ps as u64;
            let in_priv = pread_res.private.iter().any(|r| r.contains(&addr));
            let in_zero = pread_res.zero.iter().any(|r| r.contains(&addr));
            assert!(
                in_priv ^ in_zero,
                "overwritten zero page {page_idx} must be in exactly one of private/zero: \
                 {pread_res:?}"
            );
        }
        if has_pfn_and_kpf {
            assert_ioctl_matches(
                scan_runs_ioctl(&pagemap, start, end, true),
                &pread_res,
                "PAGEMAP_SCAN and pread fallback must agree after THP split",
            );
        } else {
            match scan_runs_ioctl(&pagemap, start, end, true) {
                Ok(ioctl_res) => {
                    assert!(
                        ioctl_res.private.iter().any(|r| r.contains(&(start + (2 * ps) as u64))),
                        "ioctl must report non-zero page 2 as private: {ioctl_res:?}"
                    );
                    for page_idx in 0..2u64 {
                        let addr = start + page_idx * ps as u64;
                        let in_priv = ioctl_res.private.iter().any(|r| r.contains(&addr));
                        let in_zero = ioctl_res.zero.iter().any(|r| r.contains(&addr));
                        assert!(
                            in_priv ^ in_zero,
                            "ioctl must report zero page {page_idx} in private^zero: {ioctl_res:?}"
                        );
                    }
                }
                Err(err)
                    if matches!(
                        err.raw_os_error(),
                        Some(libc::ENOTTY | libc::ENOSYS | libc::EOPNOTSUPP)
                    ) => {}
                Err(err) => panic!("unexpected PAGEMAP_SCAN error after THP split: {err}"),
            }
        }

        // SAFETY: Unmapping the region mapped above.
        unsafe {
            libc::munmap(raw, map_len);
        }
    }

    #[test]
    fn classify_pread_entry_treats_ambiguous_shared_pages_as_private() {
        let marker_ty = Some(31u64);
        let wp_marker = PM_SWAP | PM_UFFD_WP | (PTE_MARKER_UFFD_WP_OFFSET << PM_SWAP_OFFSET_SHIFT) | 31;
        assert_eq!(
            classify_pread_entry(wp_marker, marker_ty, |_| unreachable!()).unwrap(),
            PreadPageClass::Ignore
        );
        assert_eq!(
            classify_pread_entry(PM_PRESENT | PM_FILE | 0x1234, marker_ty, |_| unreachable!())
                .unwrap(),
            PreadPageClass::Ignore
        );
        assert_eq!(
            classify_pread_entry(PM_PRESENT | PM_MMAP_EXCLUSIVE, marker_ty, |_| unreachable!())
                .unwrap(),
            PreadPageClass::Private
        );
        // Masked PFN (`pfn == 0`, non-exclusive): must NOT be classified as `Zero`.
        assert_eq!(
            classify_pread_entry(PM_PRESENT, marker_ty, |_| unreachable!()).unwrap(),
            PreadPageClass::Private
        );
        // Denied `/proc/kpageflags` (`None`): must NOT be classified as `Zero`.
        assert_eq!(
            classify_pread_entry(PM_PRESENT | 0x42, marker_ty, |_| Ok(None)).unwrap(),
            PreadPageClass::Private
        );
        // Confirmed CoW/KSM shared non-zero PFN (`Some(false)`): `Private`.
        assert_eq!(
            classify_pread_entry(PM_PRESENT | 0x42, marker_ty, |_| Ok(Some(false))).unwrap(),
            PreadPageClass::Private
        );
        // Confirmed `KPF_ZERO_PAGE` (`Some(true)`): `Zero`.
        assert_eq!(
            classify_pread_entry(PM_PRESENT | 0x42, marker_ty, |_| Ok(Some(true))).unwrap(),
            PreadPageClass::Zero
        );
        // Transient `kpageflags` error propagates.
        let err = classify_pread_entry(PM_PRESENT | 0x42, marker_ty, |_| {
            Err(io::Error::from_raw_os_error(libc::EMFILE))
        })
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EMFILE));
    }
}
