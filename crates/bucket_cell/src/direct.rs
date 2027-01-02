// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: reads and writes of the host's files bypassing its page cache (TASK-433): `O_DIRECT` on
//! Linux, `F_NOCACHE` on macOS, where the file system allows. cladefs keeps what it caches in
//! memory of its own, budgeted (its extent cache, the fetchers' parts, held parts); the host's page
//! cache is a second memory, unbudgeted, holding the same bytes again, which the files it writes
//! and reads keep out of.
//!
//! Direct I/O on Linux moves whole blocks, from memory aligned to them: what is read here is read
//! by the blocks around it, into a buffer aligned so, and what is written that doesn't start or
//! end at a block's edge is merged into the blocks it touches, read first, unless the caller holds
//! the block that ends what it wrote before ([`Tail`]), as a log appended to does. A file that
//! can't bypass the cache (a file system without `O_DIRECT`, such as eCryptfs) is not read or
//! written at all: [`bypass`] fails, and so does the opening of what it is for, a cell's file or
//! the part cache, rather than run in the host's page cache, a second memory no budget counts
//! (TASK-433.6). Its setup is to be fixed: a file system that bypasses it.

// sync host_fs: low-level synchronous O_DIRECT/F_NOCACHE block-aligned pread/pwrite primitive over
// open `host_fs::File` descriptors.
use host_fs::File;
use host_fs::FileExt as _;
use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::io;
use std::ops::Range;
#[cfg(not(madsim))]
use std::os::fd::AsRawFd as _;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// The block that direct I/O moves, and aligns memory to: the largest a host's disks have.
pub const DIRECT_BLOCK: u64 = 4096;

/// Makes I/O on `file`, at `path`, bypass the host's page cache, or fails, naming `path`, if its
/// file system refuses (`InvalidInput`): nothing is read or written through the host's cache. The
/// `direct::bypass` failpoint refuses as such a file system does, for tests.
pub fn bypass(file: &File, path: &Path) -> io::Result<()> {
    let refused = |err: io::Error| {
        let why = format!(
            "{}: its file system can't bypass the host's page cache (O_DIRECT, F_NOCACHE): {err}",
            path.display()
        );
        io::Error::new(io::ErrorKind::InvalidInput, why)
    };
    fail::fail_point!("direct::bypass", |_| Err(refused(io::Error::from_raw_os_error(
        libc::EINVAL
    ))));
    match bypassed(file) {
        true => Ok(()),
        false => Err(refused(io::Error::last_os_error())),
    }
}

/// Verifies via Linux `statx(STATX_DIOALIGN)` that `fd` actually supports `O_DIRECT` I/O with
/// alignment compatible with [`DIRECT_BLOCK`].
///
/// Linux `ext4` sets `FMODE_CAN_ODIRECT` on open even for files where `ext4_dio_alignment()`
/// returns `0` (e.g. `data=journal`, `fs-verity`, inline data), so `fcntl(F_SETFL, O_DIRECT)` can
/// succeed while reads still fall back to buffered page-cache I/O. Checking `STATX_DIOALIGN`
/// rejects unsupported or incompatible files before reading or writing (fail-hard, TASK-433).
#[cfg(target_os = "linux")]
pub fn verify_linux_dio_align(fd: std::os::fd::RawFd, path: &Path) -> io::Result<()> {
    #[cfg(madsim)]
    {
        let _ = (fd, path);
        Ok(())
    }
    #[cfg(not(madsim))]
    {
        const STATX_DIOALIGN: u32 = 0x2000;

        #[repr(C)]
        #[derive(Clone, Copy)]
        struct StatxTimestamp {
            tv_sec: i64,
            tv_nsec: u32,
            __reserved: i32,
        }

        #[repr(C)]
        struct LinuxStatx {
            stx_mask: u32,
            stx_blksize: u32,
            stx_attributes: u64,
            stx_nlink: u32,
            stx_uid: u32,
            stx_gid: u32,
            stx_mode: u16,
            __spare0: [u16; 1],
            stx_ino: u64,
            stx_size: u64,
            stx_blocks: u64,
            stx_attributes_mask: u64,
            stx_atime: StatxTimestamp,
            stx_btime: StatxTimestamp,
            stx_ctime: StatxTimestamp,
            stx_mtime: StatxTimestamp,
            stx_rdev_major: u32,
            stx_rdev_minor: u32,
            stx_dev_major: u32,
            stx_dev_minor: u32,
            stx_mnt_id: u64,
            stx_dio_mem_align: u32,
            stx_dio_offset_align: u32,
            stx_subvol: u64,
            stx_atomic_write_unit_min: u32,
            stx_atomic_write_unit_max: u32,
            stx_atomic_write_segments_max: u32,
            stx_dio_read_offset_align: u32,
            stx_atomic_write_unit_max_opt: u32,
            __spare2: [u32; 1],
            __spare3: [u64; 8],
        }
        const _: () = assert!(std::mem::size_of::<LinuxStatx>() == 256);

        // SAFETY: `LinuxStatx` is a plain-old-data C struct matching Linux UAPI `struct statx`.
        let mut stx: LinuxStatx = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is an open file descriptor, `""` is NUL-terminated, and `stx` is writable.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_statx,
                fd,
                c"".as_ptr(),
                libc::AT_EMPTY_PATH,
                STATX_DIOALIGN,
                &raw mut stx,
            )
        };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOSYS) {
                return Ok(());
            }
            return Err(err);
        }
        if (stx.stx_mask & STATX_DIOALIGN) != 0 {
            let mem = u64::from(stx.stx_dio_mem_align);
            let off = u64::from(stx.stx_dio_offset_align);
            if mem == 0
                || off == 0
                || mem > DIRECT_BLOCK
                || off > DIRECT_BLOCK
                || !DIRECT_BLOCK.is_multiple_of(mem)
                || !DIRECT_BLOCK.is_multiple_of(off)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "{}: incompatible O_DIRECT alignment from statx \
                         (mem={mem}, offset={off}, direct_block={DIRECT_BLOCK})",
                        path.display()
                    ),
                ));
            }
        }
        Ok(())
    }
}

/// Whether I/O on `file` bypasses the host's page cache from now on, as it asked.
#[cfg(not(madsim))]
fn bypassed(file: &File) -> bool {
    let fd = file.as_raw_fd();
    #[cfg(target_os = "linux")]
    // SAFETY: Reads and sets the status flags of an open file descriptor.
    let set = unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_DIRECT) == 0
    };
    #[cfg(target_os = "macos")]
    // SAFETY: Sets an option of an open file descriptor.
    let set = unsafe { libc::fcntl(fd, libc::F_NOCACHE, 1) == 0 };
    set
}

/// cladefs: a simulated host's disk in memory has no page cache to bypass (doc-24), but still
/// enforces Linux `O_DIRECT` block alignment so misaligned reads/writes fail in simulation
/// (board 16703).
#[cfg(madsim)]
fn bypassed(file: &File) -> bool {
    file.set_direct_io(DIRECT_BLOCK);
    true
}

/// Memory aligned to [`DIRECT_BLOCK`], zeroed as it is allocated, a whole number of blocks long.
struct Aligned {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: It owns its memory, which nothing else points to.
unsafe impl Send for Aligned {}

impl Aligned {
    /// `blocks` blocks, zeroed.
    fn zeroed(blocks: u64) -> Self {
        let len = (blocks.max(1) * DIRECT_BLOCK) as usize;
        let layout =
            Layout::from_size_align(len, DIRECT_BLOCK as usize).expect("a block-aligned layout");
        // SAFETY: The layout is of a non-zero size.
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        Self { ptr, len }
    }
}

impl Drop for Aligned {
    fn drop(&mut self) {
        let layout = Layout::from_size_align(self.len, DIRECT_BLOCK as usize).expect("its layout");
        // SAFETY: Allocated with this layout by `zeroed`.
        unsafe { dealloc(self.ptr, layout) };
    }
}

/// The most of a single [`Buffer`] kept in the shared spare pool: a 1 MiB part (or write-back's
/// `CHUNK`) plus up to two rounding blocks so an unaligned 1 MiB direct read/write reuses a spare
/// bounce buffer instead of allocating and zeroing 1 MiB + 4 KiB per part (board 2530 / TASK-567).
const SPARE_MOST: usize = (1 << 20) + 2 * (DIRECT_BLOCK as usize);

/// Default total byte ceiling of idle direct-I/O bounce buffers kept across all threads. Keeping
/// spares in a bounded process-wide pool rather than per-thread storage prevents hundreds of
/// daemon worker threads from each pinning 1 MiB+ of ungoverned memory.
pub const DEFAULT_SPARE_CAP: u64 = 16 << 20;
const MAX_SMALL_SPARES: usize = 16;
const MAX_LARGE_SPARES: usize = 16;

/// Small-buffer boundary: writes of `<= SMALL_DIRECT` bytes use the small bucket so a burst of
/// 4 KiB WAL/header writes never fills the slots reserved for large (up to 1 MiB) write-back
/// buffers, and small writes do not steal large spares.
const SMALL_DIRECT: usize = 64 << 10;

struct DirectBuckets {
    small: Vec<Aligned>,
    large: Vec<Aligned>,
}

struct DirectPool {
    kept: Mutex<DirectBuckets>,
    bytes: AtomicU64,
    cap: AtomicU64,
}

impl DirectPool {
    const fn new() -> Self {
        Self {
            kept: Mutex::new(DirectBuckets { small: Vec::new(), large: Vec::new() }),
            bytes: AtomicU64::new(0),
            cap: AtomicU64::new(DEFAULT_SPARE_CAP),
        }
    }

    fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Acquire)
    }

    fn take(&self, blocks: u64) -> Aligned {
        let need = (blocks.max(1) * DIRECT_BLOCK) as usize;
        let popped = {
            let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
            let bucket = if need <= SMALL_DIRECT { &mut kept.small } else { &mut kept.large };
            let best = bucket
                .iter()
                .enumerate()
                .filter(|(_, buf)| buf.len >= need)
                .min_by_key(|(_, buf)| buf.len)
                .map(|(i, _)| i);
            best.map(|i| {
                let buf = bucket.swap_remove(i);
                self.bytes.fetch_sub(buf.len as u64, Ordering::AcqRel);
                buf
            })
        };
        popped.unwrap_or_else(|| Aligned::zeroed(blocks))
    }

    fn give(&self, aligned: Aligned) {
        let len = aligned.len;
        if len > SPARE_MOST {
            return;
        }
        let cap = self.cap.load(Ordering::Acquire);
        if cap == 0 || (len as u64) > cap {
            return;
        }
        let mut evicted = Vec::new();
        {
            let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
            // Reload `cap` under lock so a concurrent `evict_to` lowering `cap` cannot race.
            let cap = self.cap.load(Ordering::Acquire);
            let mut cur = self.bytes.load(Ordering::Acquire);
            let len_u64 = len as u64;
            let is_small = len <= SMALL_DIRECT;
            let limit = if is_small { MAX_SMALL_SPARES } else { MAX_LARGE_SPARES };
            let bucket_len = if is_small { kept.small.len() } else { kept.large.len() };
            if cap == 0 || len_u64 > cap {
                evicted.push(aligned);
            } else if bucket_len < limit && cur.saturating_add(len_u64) <= cap {
                if is_small {
                    kept.small.push(aligned);
                } else {
                    kept.large.push(aligned);
                }
                self.bytes.store(cur.saturating_add(len_u64), Ordering::Release);
            } else {
                // Evict strictly smaller entries (smallest first) when I/O sizes grow so neither
                // the slot limit nor the byte cap can permanently exclude larger buffers (e.g.
                // 1 MiB write-backs after 128 KiB writes under a 2 MiB cap, or 1 MiB + 4 KiB
                // unaligned reads when 16 x 1 MiB buffers sit at the 16 MiB cap).
                let need_free = cur.saturating_add(len_u64).saturating_sub(cap);
                let need_slot = bucket_len >= limit;
                let bucket_smaller: u64 = if is_small { &kept.small } else { &kept.large }
                    .iter()
                    .filter(|b| b.len < len)
                    .map(|b| b.len as u64)
                    .sum();
                let small_overflow: u64 =
                    if !is_small { kept.small.iter().map(|b| b.len as u64).sum() } else { 0 };
                let can_free_slot = !need_slot || bucket_smaller > 0;
                if can_free_slot && bucket_smaller.saturating_add(small_overflow) >= need_free {
                    let bucket = if is_small { &mut kept.small } else { &mut kept.large };
                    while bucket.len() >= limit || cur.saturating_add(len_u64) > cap {
                        let Some(idx) = bucket
                            .iter()
                            .enumerate()
                            .filter(|(_, b)| b.len < len)
                            .min_by_key(|(_, b)| b.len)
                            .map(|(i, _)| i)
                        else {
                            break;
                        };
                        let old = bucket.swap_remove(idx);
                        cur = cur.saturating_sub(old.len as u64);
                        evicted.push(old);
                    }
                    if !is_small {
                        while cur.saturating_add(len_u64) > cap {
                            let Some(idx) = kept
                                .small
                                .iter()
                                .enumerate()
                                .min_by_key(|(_, b)| b.len)
                                .map(|(i, _)| i)
                            else {
                                break;
                            };
                            let old = kept.small.swap_remove(idx);
                            cur = cur.saturating_sub(old.len as u64);
                            evicted.push(old);
                        }
                    }
                    let bucket = if is_small { &mut kept.small } else { &mut kept.large };
                    bucket.push(aligned);
                    cur = cur.saturating_add(len_u64);
                    self.bytes.store(cur, Ordering::Release);
                } else {
                    evicted.push(aligned);
                }
            }
        }
        drop(evicted);
    }

    fn evict_to(&self, target: u64) -> u64 {
        let cap = target.min(DEFAULT_SPARE_CAP);
        let prev = self.cap.swap(cap, Ordering::AcqRel);
        if cap >= prev && self.bytes.load(Ordering::Acquire) <= cap {
            return 0;
        }
        let mut dropped = Vec::new();
        let freed = {
            let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
            let mut total: u64 =
                kept.small.iter().chain(kept.large.iter()).map(|b| b.len as u64).sum();
            let before = total;
            while total > cap {
                let Some(buf) = kept.large.pop().or_else(|| kept.small.pop()) else {
                    break;
                };
                total = total.saturating_sub(buf.len as u64);
                dropped.push(buf);
            }
            self.bytes.store(total, Ordering::Release);
            before.saturating_sub(total)
        };
        drop(dropped);
        freed
    }
}

// The process's pool of spare direct-I/O bounce buffers: what it holds is no host's.
static SPARES: DirectPool = DirectPool::new();

/// Bytes currently held in the process-wide pool of spare direct-I/O bounce buffers.
pub fn spare_bytes() -> u64 {
    SPARES.bytes()
}

/// Lowers (or raises up to the default cap) the byte ceiling of idle direct-I/O bounce buffers
/// and frees any excess buffers immediately, returning bytes freed.
pub fn evict_spares_to(target: u64) -> u64 {
    SPARES.evict_to(target)
}

/// cladefs: `len` bytes aligned to [`DIRECT_BLOCK`], what direct I/O reads into and writes from as
/// they are: a spare buffer from the bounded process pool if one fits, which held what its last
/// user held, or memory allocated zeroed. Each write-back, read and write here used to allocate a
/// zeroed buffer of its own: on Linux a MiB of fresh pages each, faulted in, zeroed and freed
/// again, a quarter of the time of a cell's writes (TASK-433.8).
pub struct Buffer {
    aligned: Option<Aligned>,
    len: usize,
}

impl Buffer {
    /// `len` bytes, aligned to [`DIRECT_BLOCK`]: what they hold is unspecified, zeros or what a
    /// previous buffer held.
    pub fn new(len: usize) -> Self {
        let blocks = (len as u64).div_ceil(DIRECT_BLOCK).max(1);
        let aligned = SPARES.take(blocks);
        Self { aligned: Some(aligned), len }
    }

    /// Its bytes.
    pub fn bytes(&self) -> &[u8] {
        let aligned = self.aligned.as_ref().expect("held until dropped");
        // SAFETY: It owns `aligned.len` bytes at `ptr`, initialized, `len` or more.
        unsafe { std::slice::from_raw_parts(aligned.ptr, self.len) }
    }

    /// Its bytes, to fill.
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        let aligned = self.aligned.as_ref().expect("held until dropped");
        // SAFETY: It owns `aligned.len` bytes at `ptr`, initialized, `len` or more, and is
        // borrowed mutably.
        unsafe { std::slice::from_raw_parts_mut(aligned.ptr, self.len) }
    }
}

/// Returns its memory to the bounded spare pool if within [`SPARE_MOST`] and the current cap.
impl Drop for Buffer {
    fn drop(&mut self) {
        let Some(aligned) = self.aligned.take() else { return };
        SPARES.give(aligned);
    }
}

/// Whether `bytes` at `offset` are whole blocks, from memory aligned to them: what direct I/O
/// moves as it is.
fn aligned(bytes: &[u8], offset: u64) -> bool {
    offset.is_multiple_of(DIRECT_BLOCK)
        && (bytes.len() as u64).is_multiple_of(DIRECT_BLOCK)
        && (bytes.as_ptr() as usize).is_multiple_of(DIRECT_BLOCK as usize)
}

/// The blocks around `range`: from the block it starts in to the end of the block it ends in.
fn blocks(range: &Range<u64>) -> Range<u64> {
    let start = range.start / DIRECT_BLOCK * DIRECT_BLOCK;
    start..range.end.div_ceil(DIRECT_BLOCK) * DIRECT_BLOCK
}

/// cladefs: the bytes a write of `range` ([`write_at`], [`aio::write_at`]) has the disk take: the
/// blocks around it, which an unaligned write merges what is there into (board 17485).
pub fn written(range: &Range<u64>) -> u64 {
    let around = blocks(range);
    around.end - around.start
}

/// Reads all of `buf` at `offset` in `file`, zeros past its end.
///
/// Every `file.read_at` call stays [`DIRECT_BLOCK`]-aligned for Linux `O_DIRECT` (board 16703):
/// a short read whose length is not a multiple of [`DIRECT_BLOCK`] has reached EOF mid-block, so
/// looping with the unaligned remainder would issue an illegal `O_DIRECT` `pread` that returns
/// `EINVAL` if a concurrent writer momentarily extends `i_size`.
fn read_fully(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        debug_assert!(aligned(buf, offset), "O_DIRECT read_at requires DIRECT_BLOCK alignment");
        match file.read_at(buf, offset) {
            Ok(0) => {
                buf.fill(0);
                return Ok(());
            }
            Ok(read) if !(read as u64).is_multiple_of(DIRECT_BLOCK) => {
                buf[read..].fill(0);
                return Ok(());
            }
            Ok(read) => {
                buf = &mut buf[read..];
                offset += read as u64;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Reads `len` bytes at `offset` in `file` into a block-aligned bounce [`Buffer`] and passes the
/// exact requested slice to `f`, avoiding an intermediate `Vec<u8>` allocation when the caller
/// consumes or unpacks the bytes in place (board 2530 / TASK-567, review 492 #3097).
pub fn read_at_with<R>(
    file: &File,
    offset: u64,
    len: usize,
    f: impl FnOnce(&mut [u8]) -> R,
) -> io::Result<R> {
    if len == 0 {
        return Ok(f(&mut []));
    }
    let range = offset..offset + len as u64;
    let around = blocks(&range);
    let mut bounce = Buffer::new((around.end - around.start) as usize);
    read_fully(file, bounce.bytes_mut(), around.start)?;
    let from = (offset - around.start) as usize;
    Ok(f(&mut bounce.bytes_mut()[from..from + len]))
}

/// Reads `buf.len()` bytes at `offset` in `file`, which bypasses the page cache ([`bypass`]): by
/// the blocks around them, into memory aligned to them. Bytes past the file's end read as zeros.
pub fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    let range = offset..offset + buf.len() as u64;
    if buf.is_empty() || aligned(buf, offset) {
        return read_fully(file, buf, offset);
    }
    let around = blocks(&range);
    let mut bounce = Buffer::new((around.end - around.start) as usize);
    read_fully(file, bounce.bytes_mut(), around.start)?;
    let from = (offset - around.start) as usize;
    buf.copy_from_slice(&bounce.bytes()[from..from + buf.len()]);
    Ok(())
}

/// The block a writer holds that ends what it wrote to a file before, which its next write merges
/// into rather than read from the file: a log's last block, partly filled, appended to again and
/// again, which would be read back from the disk for each append otherwise.
#[derive(Default)]
pub struct Tail {
    held: Option<(u64, Box<[u8]>)>,
    /// True logical file length when an unaligned direct write extended `i_size` to a
    /// [`DIRECT_BLOCK`] boundary and the trailing `set_len` failed. Kept until a subsequent
    /// `set_len` succeeds (or a write reaches the padded boundary) so retries, `size()`, and
    /// `sync()` never observe or preserve the temporary padding.
    pending_len: Option<u64>,
}

impl Tail {
    /// The block at `at`, if held.
    fn block(&self, at: u64) -> Option<&[u8]> {
        self.held.as_ref().filter(|(held, _)| *held == at).map(|(_, block)| &**block)
    }

    /// Drops any cached tail block (e.g. before truncating or punching the file, board 16208).
    pub fn clear(&mut self) {
        self.held = None;
    }

    /// Clears any recorded pending truncation length after an explicit `set_len` succeeded.
    pub fn clear_pending_len(&mut self) {
        self.pending_len = None;
    }

    /// True logical length of a file whose on-disk metadata reports `physical` bytes.
    pub fn logical_len(&self, physical: u64) -> u64 {
        self.pending_len.map_or(physical, |pending| pending.min(physical))
    }
}

/// Retries any pending tail truncation recorded in `tail` after an earlier unaligned direct write
/// failed its trailing `set_len`.
pub fn flush_pending_len(file: &File, tail: &mut Tail) -> io::Result<()> {
    if let Some(pending) = tail.pending_len {
        if file.metadata()?.len() > pending {
            file.set_len(pending)?;
        }
        tail.pending_len = None;
    }
    Ok(())
}

/// Writes `bytes` at `offset` in `file`, which bypasses the page cache ([`bypass`]): whole blocks,
/// from memory aligned to them, what `bytes` doesn't cover of the first and last block merged in,
/// read from the file unless `tail` holds the last it wrote. The file's size is as a plain write's
/// would leave it: the blocks written past the end of what was written are cut off. `tail` holds,
/// after, the block that ends what this wrote, if it ends partway through one. Whole blocks from
/// memory aligned to them ([`Buffer`]) are written as they are: no copy, nothing merged.
///
/// Callers must serialize concurrent writes to the same file (board 16703): an unaligned write
/// performs a block-granularity read-modify-write and momentarily extends `i_size` to the next
/// [`DIRECT_BLOCK`] boundary before calling `set_len`.
pub fn write_at(file: &File, tail: &mut Tail, bytes: &[u8], offset: u64) -> io::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    if offset.is_multiple_of(DIRECT_BLOCK) && (bytes.len() as u64).is_multiple_of(DIRECT_BLOCK) {
        // Whole blocks at a block-aligned offset never need edge-block read-modify-write or
        // `set_len`. Skipping `file.metadata()` here both avoids an unnecessary `fstat` and keeps
        // the `host_fs` operation sequence independent of whether `bytes.as_ptr()` happens to be
        // `DIRECT_BLOCK`-aligned (required for MadSim determinism under `host_fs::faults::Latency`).
        tail.held = None;
        if (bytes.as_ptr() as usize).is_multiple_of(DIRECT_BLOCK as usize) {
            debug_assert!(
                aligned(bytes, offset),
                "O_DIRECT write_all_at requires DIRECT_BLOCK alignment"
            );
            file.write_all_at(bytes, offset)?;
        } else {
            let mut buf = Buffer::new(bytes.len());
            buf.bytes_mut().copy_from_slice(bytes);
            debug_assert!(
                aligned(buf.bytes(), offset),
                "O_DIRECT write_all_at requires DIRECT_BLOCK alignment"
            );
            file.write_all_at(buf.bytes(), offset)?;
        }
        if let Some(pending) = tail.pending_len {
            let range_end = offset + bytes.len() as u64;
            if range_end >= pending {
                // A block-aligned end at or past `pending` necessarily reaches or passes the
                // padded block boundary, so no trailing trim remains even if metadata() would fail.
                tail.pending_len = None;
            } else {
                if file.metadata()?.len() > pending {
                    file.set_len(pending)?;
                }
                tail.pending_len = None;
            }
        }
        return Ok(());
    }
    let range = offset..offset + bytes.len() as u64;
    let around = blocks(&range);
    let physical_len = file.metadata()?.len();
    let len = tail.logical_len(physical_len);
    let mut buf = Buffer::new((around.end - around.start) as usize);
    // The edges' blocks, what this doesn't write of them: as held, or as on the disk; none past
    // the file's end, zeros there. One block alone is read once.
    let (first, last) = (around.start, around.end - DIRECT_BLOCK);
    if range.start > first {
        merge_from(file, tail, len, &mut buf, around.start, first)?;
    }
    if range.end < last + DIRECT_BLOCK && !(last == first && range.start > first) {
        merge_from(file, tail, len, &mut buf, around.start, last)?;
    }
    let from = (offset - around.start) as usize;
    buf.bytes_mut()[from..from + bytes.len()].copy_from_slice(bytes);
    fail::fail_point!("direct::write_at::after_merge");
    // cladefs: held no more until this write and its truncation are done (board 5746): failing
    // part way, the disk holds what neither the block held nor this write says, which the next
    // write merging into it reads back.
    tail.held = None;
    debug_assert!(
        aligned(buf.bytes(), around.start),
        "O_DIRECT write_all_at requires DIRECT_BLOCK alignment"
    );
    file.write_all_at(buf.bytes(), around.start)?;
    // What a plain write would leave: the file as long as what it held, or what this wrote.
    let end = len.max(range.end);
    let after_physical = physical_len.max(around.end);
    if after_physical > end {
        tail.pending_len = Some(end);
        file.set_len(end)?;
        tail.pending_len = None;
    } else {
        tail.pending_len = None;
    }
    let last = around.end - DIRECT_BLOCK;
    tail.held = (range.end % DIRECT_BLOCK != 0).then(|| {
        let at = (last - around.start) as usize;
        (last, buf.bytes()[at..at + DIRECT_BLOCK as usize].into())
    });
    Ok(())
}

/// Fills the block at `at` of `buf`, which holds the blocks from `start` on, with what the file of
/// `len` bytes holds there: as `tail` holds it, or read; zeros past the file's end, as `buf` holds
/// what it held before ([`Buffer::new`]).
fn merge_from(
    file: &File,
    tail: &Tail,
    len: u64,
    buf: &mut Buffer,
    start: u64,
    at: u64,
) -> io::Result<()> {
    let place = (at - start) as usize..(at - start + DIRECT_BLOCK) as usize;
    if at >= len {
        buf.bytes_mut()[place].fill(0);
        return Ok(());
    }
    match tail.block(at) {
        Some(held) => buf.bytes_mut()[place].copy_from_slice(held),
        None => {
            let slot = &mut buf.bytes_mut()[place];
            read_fully(file, slot, at)?;
            if at + DIRECT_BLOCK > len {
                slot[(len - at) as usize..].fill(0);
            }
        }
    }
    Ok(())
}

/// Per-syscall async direct-I/O helpers over [`host_fs::aio::File`] (board 17174).
///
/// Mirrors [`bypass`], [`read_at`], [`read_at_with`], and [`write_at`] while keeping every
/// underlying `read_at`, `write_all_at`, `metadata`, and `set_len` call on its own
/// [`host_fs::aio`] `.await` point so MadSim can interleave concurrent tasks and inject
/// mid-syscall crashes even between read-modify-write and truncation steps.
pub mod aio {
    use super::{Buffer, DIRECT_BLOCK, Tail, aligned, blocks};
    use std::io;
    use std::path::Path;

    /// Configures `file` to bypass the host's page cache (`O_DIRECT` / `F_NOCACHE`).
    pub async fn bypass(file: &host_fs::aio::File, path: &Path) -> io::Result<()> {
        host_fs::blocking_async(|| super::bypass(file.as_inner(), path)).await
    }

    async fn read_fully(
        file: &host_fs::aio::File,
        mut buf: &mut [u8],
        mut offset: u64,
    ) -> io::Result<()> {
        while !buf.is_empty() {
            debug_assert!(aligned(buf, offset), "O_DIRECT read_at requires DIRECT_BLOCK alignment");
            match file.read_at(buf, offset).await {
                Ok(0) => {
                    buf.fill(0);
                    return Ok(());
                }
                Ok(read) if !(read as u64).is_multiple_of(DIRECT_BLOCK) => {
                    buf[read..].fill(0);
                    return Ok(());
                }
                Ok(read) => {
                    buf = &mut buf[read..];
                    offset += read as u64;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    /// Reads `len` bytes at `offset` in `file` into a block-aligned bounce [`Buffer`] and passes
    /// the exact requested slice to `f`.
    pub async fn read_at_with<R>(
        file: &host_fs::aio::File,
        offset: u64,
        len: usize,
        f: impl FnOnce(&mut [u8]) -> R,
    ) -> io::Result<R> {
        if len == 0 {
            return Ok(f(&mut []));
        }
        let range = offset..offset + len as u64;
        let around = blocks(&range);
        let mut bounce = Buffer::new((around.end - around.start) as usize);
        read_fully(file, bounce.bytes_mut(), around.start).await?;
        let from = (offset - around.start) as usize;
        Ok(f(&mut bounce.bytes_mut()[from..from + len]))
    }

    /// Reads `buf.len()` bytes at `offset` in `file`, bypassing the page cache.
    pub async fn read_at(file: &host_fs::aio::File, buf: &mut [u8], offset: u64) -> io::Result<()> {
        let range = offset..offset + buf.len() as u64;
        if buf.is_empty() || aligned(buf, offset) {
            return read_fully(file, buf, offset).await;
        }
        let around = blocks(&range);
        let mut bounce = Buffer::new((around.end - around.start) as usize);
        read_fully(file, bounce.bytes_mut(), around.start).await?;
        let from = (offset - around.start) as usize;
        buf.copy_from_slice(&bounce.bytes()[from..from + buf.len()]);
        Ok(())
    }

    /// Writes `bytes` at `offset` in `file`, bypassing the page cache, with every individual
    /// metadata/read/write/truncate syscall executed via [`host_fs::aio`].
    pub async fn write_at(
        file: &host_fs::aio::File,
        tail: &mut Tail,
        bytes: &[u8],
        offset: u64,
    ) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if offset.is_multiple_of(DIRECT_BLOCK) && (bytes.len() as u64).is_multiple_of(DIRECT_BLOCK)
        {
            tail.held = None;
            if (bytes.as_ptr() as usize).is_multiple_of(DIRECT_BLOCK as usize) {
                debug_assert!(
                    aligned(bytes, offset),
                    "O_DIRECT write_all_at requires DIRECT_BLOCK alignment"
                );
                file.write_all_at(bytes, offset).await?;
            } else {
                let mut buf = Buffer::new(bytes.len());
                buf.bytes_mut().copy_from_slice(bytes);
                debug_assert!(
                    aligned(buf.bytes(), offset),
                    "O_DIRECT write_all_at requires DIRECT_BLOCK alignment"
                );
                file.write_all_at(buf.bytes(), offset).await?;
            }
            if let Some(pending) = tail.pending_len {
                let range_end = offset + bytes.len() as u64;
                if range_end >= pending {
                    tail.pending_len = None;
                } else {
                    if file.metadata().await?.len() > pending {
                        file.set_len(pending).await?;
                    }
                    tail.pending_len = None;
                }
            }
            return Ok(());
        }
        let range = offset..offset + bytes.len() as u64;
        let around = blocks(&range);
        let physical_len = file.metadata().await?.len();
        let len = tail.logical_len(physical_len);
        let mut buf = Buffer::new((around.end - around.start) as usize);
        let (first, last) = (around.start, around.end - DIRECT_BLOCK);
        if range.start > first {
            merge_from(file, tail, len, &mut buf, around.start, first).await?;
        }
        if range.end < last + DIRECT_BLOCK && !(last == first && range.start > first) {
            merge_from(file, tail, len, &mut buf, around.start, last).await?;
        }
        let from = (offset - around.start) as usize;
        buf.bytes_mut()[from..from + bytes.len()].copy_from_slice(bytes);
        fail::fail_point!("direct::write_at::after_merge");
        tail.held = None;
        debug_assert!(
            aligned(buf.bytes(), around.start),
            "O_DIRECT write_all_at requires DIRECT_BLOCK alignment"
        );
        file.write_all_at(buf.bytes(), around.start).await?;
        let end = len.max(range.end);
        let after_physical = physical_len.max(around.end);
        if after_physical > end {
            tail.pending_len = Some(end);
            file.set_len(end).await?;
            tail.pending_len = None;
        } else {
            tail.pending_len = None;
        }
        let last = around.end - DIRECT_BLOCK;
        tail.held = (range.end % DIRECT_BLOCK != 0).then(|| {
            let at = (last - around.start) as usize;
            (last, buf.bytes()[at..at + DIRECT_BLOCK as usize].into())
        });
        Ok(())
    }

    async fn merge_from(
        file: &host_fs::aio::File,
        tail: &Tail,
        len: u64,
        buf: &mut Buffer,
        start: u64,
        at: u64,
    ) -> io::Result<()> {
        let place = (at - start) as usize..(at - start + DIRECT_BLOCK) as usize;
        if at >= len {
            buf.bytes_mut()[place].fill(0);
            return Ok(());
        }
        match tail.block(at) {
            Some(held) => buf.bytes_mut()[place].copy_from_slice(held),
            None => {
                let slot = &mut buf.bytes_mut()[place];
                read_fully(file, slot, at).await?;
                if at + DIRECT_BLOCK > len {
                    slot[(len - at) as usize..].fill(0);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_pool_bounds_retention_and_evicts_to_cap() {
        let pool = DirectPool::new();
        let blocks = (1 << 20) / DIRECT_BLOCK; // 1 MiB
        let bufs: Vec<_> = (0..20).map(|_| pool.take(blocks)).collect();
        for buf in bufs {
            pool.give(buf);
        }
        assert!(
            pool.bytes() <= DEFAULT_SPARE_CAP,
            "direct pool retained {} bytes past {DEFAULT_SPARE_CAP} cap",
            pool.bytes()
        );
        assert!(pool.bytes() >= 1 << 20, "expected retained spares before eviction");

        // Lowering cap to 0 frees all kept buffers and blocks subsequent returns.
        let freed = pool.evict_to(0);
        assert!(freed >= 1 << 20);
        assert_eq!(pool.bytes(), 0);
        let extra = pool.take(blocks);
        pool.give(extra);
        assert_eq!(pool.bytes(), 0, "pool must not refill while cap is 0");

        // Small writes should not steal a 1 MiB buffer when a small buffer can be allocated.
        pool.evict_to(DEFAULT_SPARE_CAP);
        pool.give(Aligned::zeroed(blocks));
        let large_bytes = pool.bytes();
        let small = pool.take(1);
        assert_eq!(small.len, DIRECT_BLOCK as usize);
        assert_eq!(pool.bytes(), large_bytes, "4 KiB take must leave 1 MiB spare intact");
        pool.give(small);
        assert_eq!(pool.bytes(), large_bytes + DIRECT_BLOCK);

        // Filling the small bucket with 32 x 4 KiB buffers must not prevent caching and reusing
        // subsequent 1 MiB buffers, and growing within a bucket replaces undersized entries.
        let pool2 = DirectPool::new();
        for _ in 0..32 {
            pool2.give(Aligned::zeroed(1));
        }
        let small_total = pool2.bytes();
        assert_eq!(small_total, (MAX_SMALL_SPARES as u64) * DIRECT_BLOCK);
        pool2.give(Aligned::zeroed(blocks));
        assert_eq!(pool2.bytes(), small_total + (1 << 20));
        let reused_large = pool2.take(blocks);
        assert_eq!(reused_large.len, 1 << 20);
        assert_eq!(pool2.bytes(), small_total, "1 MiB take must reuse cached large spare");

        // Growing from 128 KiB to 1 MiB in a full large bucket replaces an undersized entry and
        // serves the next 1 MiB take from the pool rather than allocating afresh.
        let medium = (128 << 10) / DIRECT_BLOCK;
        for _ in 0..MAX_LARGE_SPARES {
            pool2.give(Aligned::zeroed(medium));
        }
        let full_medium = small_total + (MAX_LARGE_SPARES as u64) * (128 << 10);
        assert_eq!(pool2.bytes(), full_medium);
        pool2.give(reused_large);
        let after_give = small_total + ((MAX_LARGE_SPARES - 1) as u64) * (128 << 10) + (1 << 20);
        assert_eq!(pool2.bytes(), after_give, "1 MiB give must replace one 128 KiB spare");
        let after_replace = pool2.take(blocks);
        assert_eq!(after_replace.len, 1 << 20);
        assert_eq!(
            pool2.bytes(),
            after_give - (1 << 20),
            "1 MiB take must reuse the cached replacement spare"
        );

        // Under a tight 2 MiB byte cap filled with 16 x 128 KiB buffers, returning a 1 MiB buffer
        // evicts enough smaller entries to fit and serve subsequent 1 MiB takes from the pool.
        let tight = DirectPool::new();
        tight.evict_to(2 << 20);
        for _ in 0..MAX_LARGE_SPARES {
            tight.give(Aligned::zeroed(medium));
        }
        assert_eq!(tight.bytes(), 2 << 20);
        tight.give(after_replace);
        assert_eq!(tight.bytes(), 2 << 20);
        let hit_tight = tight.take(blocks);
        assert_eq!(hit_tight.len, 1 << 20);
        assert_eq!(
            tight.bytes(),
            1 << 20,
            "tight-cap 1 MiB take must hit the pool after multi-entry eviction"
        );

        // At the default 16 MiB cap filled with 16 x 1 MiB buffers, a 1 MiB + 4 KiB unaligned
        // bounce buffer evicts two 1 MiB spares so it is cached and reused.
        let full_large = DirectPool::new();
        for _ in 0..MAX_LARGE_SPARES {
            full_large.give(Aligned::zeroed(blocks));
        }
        assert_eq!(full_large.bytes(), DEFAULT_SPARE_CAP);
        full_large.give(Aligned::zeroed(blocks + 1));
        let expected_unaligned = (14 << 20) + (1 << 20) + DIRECT_BLOCK;
        assert_eq!(full_large.bytes(), expected_unaligned);
        let hit_unaligned = full_large.take(blocks + 1);
        assert_eq!(hit_unaligned.len, (1 << 20) + DIRECT_BLOCK as usize);
        assert_eq!(
            full_large.bytes(),
            14 << 20,
            "1 MiB + 4 KiB take must hit the pool after evicting two 1 MiB spares"
        );
    }
}
