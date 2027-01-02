// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Container images as filesystems (TASK-39.5): an image's layers, tar archives of what each
//! changes, applied in turn to a block-device filesystem ([`DiskImporter`]), such as a base cell's, which VMs boot forks of.
//!
//! A layer is applied as the OCI image spec says (`layer.md`, "Applying Changesets"):
//!
//! - Each entry makes a file, directory, symlink, hard link, or device or FIFO node, with the
//!   entry's permissions, owner, times and extended attributes (PAX `SCHILY.xattr.*` records). It
//!   replaces what its path names already, except that a directory over a directory keeps its
//!   entries, taking the new one's attributes.
//! - A whiteout, `.wh.NAME`, removes what the layers below made at `NAME`, and an opaque whiteout,
//!   `.wh..wh..opq`, what they made in its directory: whatever the order of the layer's entries,
//!   what the layer itself makes stays, and a directory it keeps, making something in it, or
//!   giving it attributes, is as the layer says, not as the layers below left it.
//! - The directories an entry's path passes through that no entry made are made, root's, with
//!   permissions 0755, at the Unix epoch.
//!
//! A `docker export` tarball is an image of one layer. An image in an OCI image layout, as
//! `skopeo copy` or `docker save` makes, is [`OciImage`]: its layers, gzipped or not, which are
//! checked against their digests as they are applied.
//!
//! What an image makes depends on the image alone: the same image gives the same files, with the
//! same contents, owners, permissions, times and attributes; only their inode numbers and change
//! times differ. Directories' times are set once every layer is applied, as the entries made in a
//! directory change its times. A file's runs of zeros a block long are left as holes.

pub mod disk;
#[cfg(feature = "testing")]
pub mod testing;

#[cfg(not(madsim))]
pub use disk::import_disk;
pub use disk::{DiskFs, DiskImportOptions, DiskImporter, import_disk_live};

use crate::storage::Storage;
use anyhow::{Context as _, bail, ensure};
use cladefs_core::error::{Errno, Error};
use cladefs_core::host_cell::CellOf;
use cladefs_core::open_cell::LiveCell;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// File owner UID and GID parsed from tar/OCI headers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owner {
    pub uid: u32,
    pub gid: u32,
}

/// The prefix of a whiteout's name.
const WHITEOUT: &[u8] = b".wh.";
/// The name of an opaque whiteout.
const OPAQUE: &[u8] = b".wh..wh..opq";
/// The PAX records' prefix of an extended attribute's name.
const PAX_XATTR: &str = "SCHILY.xattr.";
/// How much of a file is read from a layer at a time, and written to it at most at once.
const CHUNK: usize = 1 << 20;
/// The size of the holes left in a file: of its blocks this long that hold only zeros.
const HOLE: usize = 4096;
/// The root's path.
const ROOT: &[u8] = b"";

pub use cladefs_core::memory::{MEMORY_IMPORT_BYTES, PageRun, memory_capacity, runs_of_zeros};

/// Makes a memory cell at `path`, which must not exist, holding the snapshot memory file `file`
/// (board 11222): non-empty, a whole number of 4 KiB pages, zero pages discarded as holes,
/// committed at once, and optionally making an initial version. Returns the new cell's ID and
/// its initial version if requested. A cell that cannot be made whole is deleted.
#[cfg(not(madsim))]
pub async fn import_memory(
    path: impl AsRef<Path>,
    file: &Path,
    make_version: bool,
) -> Result<(cladefs_core::CellId, Option<u64>), Error> {
    let host = cladefs_core::Host::process();
    let keeping = cladefs_core::host_cell::keeping_on(host).map_err(Error::new)?;
    let of = CellOf::New(cladefs_core::host_cell::DEFAULT_TENANT);
    let path = path.as_ref();
    let live = import_memory_live(host, path, file, of, false, keeping).await?;
    made_and_closed(host, path, live, make_version).await
}

/// Closes `live`, just imported at `path` on `host`, for a process that has it for the import alone,
/// with an initial version if `make_version`: its ID and the version's. Deleted if that fails.
#[cfg(not(madsim))]
async fn made_and_closed(
    host: &std::sync::Arc<cladefs_core::Host>,
    path: &Path,
    live: std::sync::Arc<LiveCell>,
    make_version: bool,
) -> Result<(cladefs_core::CellId, Option<u64>), Error> {
    let version = match make_version {
        true => live.make_version(None).await.map(Some),
        false => Ok(None),
    };
    let closed = live.close().await.map_err(Error::new);
    match version.and_then(|version| closed.map(|()| version)) {
        Ok(version) => Ok((live.cell(), version)),
        Err(err) => {
            drop(live);
            delete_half_made(host.clone(), path.to_owned()).await;
            Err(err)
        }
    }
}

/// Opens `path` as a regular file without blocking on FIFOs (boards 15614, 15621): passes
/// `O_NONBLOCK` (and `O_NOFOLLOW` when `nofollow` is true) on Unix, verifies `fstat`
/// `metadata.is_file()` on the opened descriptor, and clears `O_NONBLOCK` via `F_SETFL` before
/// returning. Maps non-regular files and symlink loops (`ELOOP`) to `Errno::EINVAL` and preserves
/// `ENOENT` / `EACCES`.
pub(crate) fn open_regular_file(
    path: &Path,
    nofollow: bool,
) -> anyhow::Result<(std::fs::File, std::fs::Metadata)> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut flags = libc::O_NONBLOCK;
        if nofollow {
            flags |= libc::O_NOFOLLOW;
        }
        opts.custom_flags(flags);
    }
    let opened = opts.open(path).map_err(|err| {
        let errno = match err.kind() {
            std::io::ErrorKind::NotFound => Errno::ENOENT,
            std::io::ErrorKind::PermissionDenied => Errno::EACCES,
            _ if err.raw_os_error() == Some(libc::ELOOP) => Errno::EINVAL,
            _ => Errno::EIO,
        };
        anyhow::Error::new(errno).context(format!("{}: {err}", path.display()))
    })?;
    let metadata = opened.metadata().with_context(|| format!("stat {}", path.display()))?;
    if !metadata.is_file() {
        return Err(refused(format!("{} is not a regular file", path.display())));
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd as _;
        let fd = opened.as_raw_fd();
        // SAFETY: `fd` is an open regular file descriptor owned by `opened`.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            let err = std::io::Error::last_os_error();
            return Err(anyhow::Error::new(Errno::EIO)
                .context(format!("{}: fcntl(F_GETFL): {err}", path.display())));
        }
        if (flags & libc::O_NONBLOCK) != 0 {
            // SAFETY: `fd` is an open regular file descriptor owned by `opened`; clearing
            // `O_NONBLOCK` restores normal blocking reads now that `is_file()` is verified.
            if unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0 {
                let err = std::io::Error::last_os_error();
                return Err(anyhow::Error::new(Errno::EIO)
                    .context(format!("{}: fcntl(F_SETFL): {err}", path.display())));
            }
        }
    }
    Ok((opened, metadata))
}

/// Linux `statfs.f_type` magics for memory-backed filesystems that live in RAM with no disk page
/// cache and reject `O_DIRECT` with `EINVAL`.
#[cfg(target_os = "linux")]
const TMPFS_MAGIC: u64 = 0x0102_1994;
#[cfg(target_os = "linux")]
const RAMFS_MAGIC: u64 = 0x8584_58f6;

/// Buffer size used by [`DirectFileReader`] and [`DirectFileWriter`] for `O_DIRECT` streaming I/O
/// (multiple of [`bucket_cell::direct::DIRECT_BLOCK`]).
const DIRECT_READ_CHUNK: usize = 64 << 10;

/// Returns whether `fd` resides on a Linux RAM-backed filesystem (`tmpfs`/`ramfs`) that has no
/// disk page cache and rejects `O_DIRECT` with `EINVAL`.
#[cfg(target_os = "linux")]
pub(crate) fn is_ram_backed_fs(fd: std::os::fd::RawFd, path: &Path) -> anyhow::Result<bool> {
    // SAFETY: Zeroed `statfs` filled by `fstatfs` on a valid open file descriptor.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is valid and `stat` is writable.
    if unsafe { libc::fstatfs(fd, &raw mut stat) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(
            anyhow::Error::new(Errno::EIO).context(format!("{}: fstatfs: {err}", path.display()))
        );
    }
    Ok(matches!(stat.f_type as u64, TMPFS_MAGIC | RAMFS_MAGIC))
}

/// Configures an opened regular file descriptor to bypass the host OS page cache (`O_DIRECT` on
/// Linux, `F_NOCACHE` on macOS) and clears `O_NONBLOCK` if set, so host-side imports stay within
/// the daemon's single memory budget (TASK-433).
///
/// Returns `Ok(false)` only on Linux RAM-backed filesystems (`tmpfs`/`ramfs`, which have no disk
/// page cache and reject `O_DIRECT` with `EINVAL`). Fails hard on disk-backed filesystems if
/// page-cache bypass or `STATX_DIOALIGN` compatibility is refused.
pub(crate) fn bypass_disk_page_cache(file: &std::fs::File, path: &Path) -> anyhow::Result<bool> {
    use std::os::fd::AsRawFd as _;
    let fd = file.as_raw_fd();
    // SAFETY: `fd` is a valid open regular file descriptor owned by `file`.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        let err = std::io::Error::last_os_error();
        return Err(anyhow::Error::new(Errno::EIO)
            .context(format!("{}: fcntl(F_GETFL): {err}", path.display())));
    }
    #[cfg(target_os = "linux")]
    let needs_direct = !is_ram_backed_fs(fd, path)?;
    #[cfg(target_os = "linux")]
    let target_flags = if needs_direct {
        (flags & !libc::O_NONBLOCK) | libc::O_DIRECT
    } else {
        flags & !libc::O_NONBLOCK
    };
    #[cfg(not(target_os = "linux"))]
    let (needs_direct, target_flags) = (true, flags & !libc::O_NONBLOCK);
    if target_flags != flags {
        // SAFETY: `fd` is a valid open regular file descriptor owned by `file`.
        if unsafe { libc::fcntl(fd, libc::F_SETFL, target_flags) } < 0 {
            let err = std::io::Error::last_os_error();
            let errno = err.raw_os_error().map_or(Errno::EIO, Errno::from_raw);
            return Err(anyhow::Error::new(errno)
                .context(format!("{}: setting O_DIRECT/blocking flags: {err}", path.display())));
        }
    }
    #[cfg(target_os = "linux")]
    if needs_direct {
        bucket_cell::direct::verify_linux_dio_align(fd, path).map_err(|err| {
            let errno = err.raw_os_error().map_or(Errno::EINVAL, Errno::from_raw);
            anyhow::Error::new(errno).context(err.to_string())
        })?;
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: `fd` is a valid open regular file descriptor owned by `file`.
        if unsafe { libc::fcntl(fd, libc::F_NOCACHE, 1) } != 0 {
            let err = std::io::Error::last_os_error();
            let errno = err.raw_os_error().map_or(Errno::EIO, Errno::from_raw);
            return Err(anyhow::Error::new(errno)
                .context(format!("{}: setting F_NOCACHE: {err}", path.display())));
        }
    }
    Ok(needs_direct)
}

/// Reads an exact `DIRECT_BLOCK`-aligned slice at `offset` from `file`, returning `UnexpectedEof`
/// on a short or mid-block truncated read so `O_DIRECT` never retries with an unaligned offset.
pub(crate) fn read_exact_aligned_at(
    file: &std::fs::File,
    mut buf: &mut [u8],
    mut offset: u64,
) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt as _;
    let block = bucket_cell::direct::DIRECT_BLOCK;
    while !buf.is_empty() {
        debug_assert!(
            offset.is_multiple_of(block)
                && (buf.len() as u64).is_multiple_of(block)
                && (buf.as_ptr() as usize).is_multiple_of(block as usize),
            "O_DIRECT read_at requires DIRECT_BLOCK alignment"
        );
        match file.read_at(buf, offset) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "unexpected EOF reading file",
                ));
            }
            Ok(read) if !(read as u64).is_multiple_of(block) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "short unaligned read on file",
                ));
            }
            Ok(read) => {
                buf = &mut buf[read..];
                offset = offset.saturating_add(read as u64);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Sequential [`Read`] adapter over a regular file bypassing the host OS page cache (`O_DIRECT` /
/// `F_NOCACHE`) via a `DIRECT_BLOCK`-aligned bounce [`bucket_cell::direct::Buffer`].
pub(crate) struct DirectFileReader {
    file: std::fs::File,
    buf: bucket_cell::direct::Buffer,
    direct: bool,
    expected_len: u64,
    offset: u64,
    pos: usize,
    filled: usize,
    eof: bool,
}

impl DirectFileReader {
    pub(crate) fn new(file: std::fs::File, path: &Path) -> anyhow::Result<Self> {
        let expected_len =
            file.metadata().with_context(|| format!("stat {}", path.display()))?.len();
        let direct = bypass_disk_page_cache(&file, path)?;
        Ok(Self {
            file,
            buf: bucket_cell::direct::Buffer::new(DIRECT_READ_CHUNK),
            direct,
            expected_len,
            offset: 0,
            pos: 0,
            filled: 0,
            eof: false,
        })
    }

    pub(crate) fn rewind(&mut self) {
        self.offset = 0;
        self.pos = 0;
        self.filled = 0;
        self.eof = false;
    }

    /// Processes a single `pread` return value `got` against `current_len` and `expected_len`,
    /// distinguishing genuine EOF from premature truncation or a mid-file short read.
    fn classify_read_result(
        offset: u64,
        got: usize,
        direct: bool,
        expected_len: u64,
        current_len: impl FnOnce() -> std::io::Result<u64>,
    ) -> std::io::Result<(u64, bool)> {
        let block = bucket_cell::direct::DIRECT_BLOCK;
        if got == 0 {
            if offset < expected_len {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    format!("file truncated at {offset} of {expected_len} bytes"),
                ));
            }
            return Ok((offset, true));
        }
        let end = offset.saturating_add(got as u64);
        if (got as u64).is_multiple_of(block) {
            return Ok((end, false));
        }
        let actual_len = current_len()?;
        if end < actual_len {
            if direct {
                return Err(std::io::Error::other(format!(
                    "short unaligned O_DIRECT read of {got} bytes at {offset} before EOF ({actual_len})"
                )));
            }
            // Non-direct descriptor (e.g. tmpfs): short read before EOF can safely continue.
            return Ok((end, false));
        }
        if end < expected_len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("file truncated at {end} of {expected_len} bytes"),
            ));
        }
        Ok((end, true))
    }
}

impl Read for DirectFileReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        use std::os::unix::fs::FileExt as _;
        if out.is_empty() {
            return Ok(0);
        }
        if self.pos == self.filled {
            if self.eof {
                return Ok(0);
            }
            let got = loop {
                match self.file.read_at(self.buf.bytes_mut(), self.offset) {
                    Ok(n) => break n,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(err) => return Err(err),
                }
            };
            let (next_offset, is_eof) = Self::classify_read_result(
                self.offset,
                got,
                self.direct,
                self.expected_len,
                || self.file.metadata().map(|m| m.len()),
            )?;
            self.pos = 0;
            self.filled = got;
            self.offset = next_offset;
            self.eof = is_eof;
            if got == 0 {
                return Ok(0);
            }
        }
        let avail = self.filled - self.pos;
        let take = avail.min(out.len());
        out[..take].copy_from_slice(&self.buf.bytes()[self.pos..self.pos + take]);
        self.pos += take;
        Ok(take)
    }
}

/// Streaming writer that bypasses the host OS page cache (`O_DIRECT` / `F_NOCACHE`) using one
/// fixed-size `DIRECT_BLOCK`-aligned [`bucket_cell::direct::Buffer`], padding only the final block
/// on [`Self::finish`] and truncating to the exact byte length.
#[cfg(all(target_os = "linux", not(madsim)))]
pub(crate) struct DirectFileWriter {
    file: std::fs::File,
    path: PathBuf,
    buf: bucket_cell::direct::Buffer,
    buffered: usize,
    written: u64,
}

#[cfg(all(target_os = "linux", not(madsim)))]
impl DirectFileWriter {
    pub(crate) fn create(path: &Path) -> anyhow::Result<Self> {
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .with_context(|| format!("creating {}", path.display()))?;
        bypass_disk_page_cache(&file, path)?;
        Ok(Self {
            file,
            path: path.to_owned(),
            buf: bucket_cell::direct::Buffer::new(DIRECT_READ_CHUNK),
            buffered: 0,
            written: 0,
        })
    }

    pub(crate) fn write_all(&mut self, mut bytes: &[u8]) -> anyhow::Result<()> {
        use std::os::unix::fs::FileExt as _;
        let cap = DIRECT_READ_CHUNK;
        while !bytes.is_empty() {
            let take = bytes.len().min(cap - self.buffered);
            self.buf.bytes_mut()[self.buffered..self.buffered + take]
                .copy_from_slice(&bytes[..take]);
            self.buffered += take;
            bytes = &bytes[take..];
            if self.buffered == cap {
                self.file
                    .write_all_at(self.buf.bytes(), self.written)
                    .with_context(|| format!("writing {}", self.path.display()))?;
                self.written = self.written.saturating_add(cap as u64);
                self.buffered = 0;
            }
        }
        Ok(())
    }

    pub(crate) fn finish(mut self) -> anyhow::Result<()> {
        use std::os::unix::fs::FileExt as _;
        let block = bucket_cell::direct::DIRECT_BLOCK as usize;
        if self.buffered > 0 {
            let aligned = self.buffered.div_ceil(block) * block;
            let slice = &mut self.buf.bytes_mut()[..aligned];
            if aligned > self.buffered {
                slice[self.buffered..].fill(0);
            }
            self.file
                .write_all_at(slice, self.written)
                .with_context(|| format!("writing {}", self.path.display()))?;
            let total = self.written.saturating_add(self.buffered as u64);
            if aligned > self.buffered {
                self.file
                    .set_len(total)
                    .with_context(|| format!("sizing {}", self.path.display()))?;
            }
        }
        Ok(())
    }
}

/// Writes `bytes` to `path` bypassing the host OS page cache (`O_DIRECT` / `F_NOCACHE`), padding
/// the final block and truncating to the exact byte length so scratch scripts/xattr files never
/// populate ext4's page cache.
#[cfg(all(target_os = "linux", not(madsim)))]
pub(crate) fn write_file_direct(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let mut writer = DirectFileWriter::create(path)?;
    writer.write_all(bytes)?;
    writer.finish()
}

/// cladefs: makes a memory cell at `path` on `host` as [`import_memory`] does, the new cell `of`
/// says, kept as `keeping` says (board 11222), and returns it whole, in memory; when `ephemeral`, a
/// standalone host-local ephemeral memory cell, with zero bucket uploads.
pub async fn import_memory_live(
    host: &std::sync::Arc<cladefs_core::Host>,
    path: &Path,
    file: &Path,
    of: CellOf,
    ephemeral: bool,
    keeping: local_cell::upload::Options,
) -> Result<std::sync::Arc<LiveCell>, Error> {
    let page = cladefs_core::OpenCell::BLOCK_SIZE as u64;
    let source_path = file.to_owned();
    let (source, size) = host_fs::blocking_async(move || -> Result<_, Error> {
        let (opened, metadata) = open_regular_file(&source_path, false).map_err(Error::new)?;
        let size = metadata.len();
        if size == 0 || !size.is_multiple_of(page) {
            return Err(Error::new(Errno::EINVAL).context(format!(
                "memory file {} is {size} bytes, not a non-empty multiple of {page}",
                source_path.display()
            )));
        }
        bypass_disk_page_cache(&opened, &source_path).map_err(Error::new)?;
        Ok((opened, size))
    })
    .await?;
    if host_fs::blocking_async(|| Storage::is_unmade_on(host, path)).await? {
        Storage::delete_on(host, path).await?;
    } else if host_fs::aio::exists(path).await.map_err(Error::new)? {
        return Err(Error::new(Errno::EEXIST));
    }
    let capacity = memory_capacity(size);
    let storage = if ephemeral {
        Storage::create_unmade_ephemeral_kind_keeping_on(
            host,
            path,
            (capacity, of),
            bucket_cell::cell::Kind::Memory,
            keeping,
        )
        .await?
    } else {
        Storage::create_unmade_kind_keeping_on(
            host,
            path,
            (capacity, of),
            bucket_cell::cell::Kind::Memory,
            keeping,
        )
        .await?
    };
    let unfinished = Unfinished::of(host, path, of);
    let (device, kind) = storage.into_parts();
    let open_cell = match kind {
        crate::storage::Kind::Image { cell, .. } => {
            cell.upgrade().expect("its device holds the open cell")
        }
        crate::storage::Kind::Memory => unreachable!("created on disk"),
    };
    let writing = async move {
        let opening = block_device::BlockDevice::open_async(device, Default::default());
        let blocks = opening.await.map_err(Error::new)?;
        blocks.resize_async(size).await.map_err(Error::new)?;
        let page = blocks.block_size() as usize;
        let mut buffer = bucket_cell::direct::Buffer::new(MEMORY_IMPORT_BYTES);
        let mut offset = 0u64;
        while offset < size {
            let len = (size - offset).min(MEMORY_IMPORT_BYTES as u64) as usize;
            let chunk = &mut buffer.bytes_mut()[..len];
            host_fs::blocking_async(|| read_exact_aligned_at(&source, chunk, offset))
                .await
                .map_err(Error::new)?;
            for (at, run) in runs_of_zeros(chunk, page) {
                let at = offset + at as u64;
                let written = match run {
                    PageRun::Zeros(len) => blocks.discard_async(at, len as u64).await,
                    PageRun::Data(bytes) => blocks.write_async(at, bytes).await,
                };
                written.map_err(Error::new)?;
            }
            offset += len as u64;
        }
        blocks.flush_async().await.map_err(Error::new)
    };
    let written = writing.await;
    unfinished.finished(open_cell, written).await
}

/// A cell being made, at the path it holds, which is deleted unless it is
/// [`finish`](Self::finish)ed: as filling it fails ([`delete`](Self::delete)), or panics, or the
/// future making it is dropped, as this drops. The future filling it, which owns its storage, is
/// made after this, so it is dropped first, closing the storage, which [`Storage::delete_on`] needs
/// closed. One whose ID its caller minted is the caller's to delete, which alone knows a head another
/// host took since from the making's.
struct Unfinished {
    host: std::sync::Arc<cladefs_core::Host>,
    path: Option<PathBuf>,
}

impl Unfinished {
    /// The cell `of` says, being made at `path` on `host`.
    fn of(
        host: &std::sync::Arc<cladefs_core::Host>,
        path: &Path,
        of: cladefs_core::CellOf,
    ) -> Self {
        let deletes = !matches!(of, cladefs_core::CellOf::Minted(_));
        Self { host: host.clone(), path: deletes.then(|| path.to_owned()) }
    }

    /// The cell, which its making has as `open_cell`, once its filling ended as `filled` says: whole,
    /// and in memory still; or closed, and deleted.
    async fn finished(
        mut self,
        open_cell: std::sync::Arc<cladefs_core::OpenCell>,
        filled: Result<(), Error>,
    ) -> Result<std::sync::Arc<LiveCell>, Error> {
        let live = open_cell.live().clone();
        cladefs_core::open_cell::release(open_cell).await;
        let whole = async {
            filled?;
            live.make_local().await.map_err(Error::new)?;
            fail::fail_point!("cladefsd::publishing_import");
            host_fs::blocking_async(|| Storage::made_on(&self.host, live.path())).await
        };
        match whole.await {
            Ok(()) => {
                self.path = None;
                Ok(live)
            }
            Err(err) => {
                // Logged by the close itself; why it isn't made is said.
                let _ = live.close().await;
                drop(live);
                self.delete().await;
                Err(err)
            }
        }
    }

    /// Deletes the cell, half made.
    async fn delete(mut self) {
        fail::fail_point!("cladefs_fs::import_failed");
        if let Some(path) = self.path.take() {
            delete_half_made(self.host.clone(), path).await;
        }
    }
}

/// Deletes the cell half made at `path` ([`Unfinished`]).
async fn delete_half_made(host: std::sync::Arc<cladefs_core::Host>, path: PathBuf) {
    if let Err(err) = Storage::delete_on(&host, &path).await {
        log::error!("cladefs: deleting the cell half made at {}: {err:#}", path.display());
    }
}

impl Drop for Unfinished {
    /// cladefs: given up on, or panicking: deleted by a task of the runtime the making ran on, its
    /// own; or, on a thread no runtime runs, waiting here, an outermost entry's (board 5614). A
    /// task its host dies before leaves the cell unmade, which its next making deletes
    /// (TASK-196).
    fn drop(&mut self) {
        let Some(path) = self.path.take() else { return };
        let deleting = delete_half_made(self.host.clone(), path);
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn(deleting)),
            // No runtime: the thread is the dropper's to block.
            Err(_) => local_cell::upload::wait_on_host(self.host.local(), deleting),
        }
    }
}

/// A node's access and modification times.
#[derive(Clone, Copy)]
struct Times {
    atime: SystemTime,
    mtime: SystemTime,
}

impl Times {
    const EPOCH: Self = Self { atime: UNIX_EPOCH, mtime: UNIX_EPOCH };
}

/// What a layer's entry says of the node it makes, beyond its type.
#[derive(Clone)]
struct Metadata {
    perm: u16,
    owner: Owner,
    times: Times,
    xattrs: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Metadata {
    /// A directory's that an entry's path passes through, which no entry made.
    fn implicit() -> Self {
        Self { perm: 0o755, owner: Owner { uid: 0, gid: 0 }, times: Times::EPOCH, xattrs: vec![] }
    }
}

/// The ranges of `data` to write, leaving the rest as holes: the runs of its consecutive blocks of
/// [`HOLE`] bytes, the last of them maybe shorter, that hold more than zeros.
fn data_runs(data: &[u8]) -> impl Iterator<Item = Range<usize>> + '_ {
    fn holds_data((_, block): &(usize, &[u8])) -> bool {
        block.iter().any(|&byte| byte != 0)
    }
    let mut blocks = data.chunks(HOLE).enumerate().peekable();
    std::iter::from_fn(move || {
        let (first, block) = blocks.find(holds_data)?;
        let start = first * HOLE;
        let mut end = start + block.len();
        while let Some((_, block)) = blocks.next_if(holds_data) {
            end += block.len();
        }
        Some(start..end)
    })
}

/// What a fault of the image itself is: `EINVAL`, as a caller tells a bad image from a failed host
/// by it (TASK-79.88). A tar header's own parse errors stay as they are, I/O errors, as a read of
/// the image failing is.
fn refused(what: impl std::fmt::Display + Send + Sync + 'static) -> anyhow::Error {
    anyhow::Error::new(Errno::EINVAL).context(what)
}

/// Maximum Linux extended attribute name length (`XATTR_NAME_MAX`).
const XATTR_NAME_MAX: usize = 255;

/// Maximum Linux extended attribute value length (`XATTR_SIZE_MAX`).
const XATTR_VALUE_MAX: usize = 65_536;

/// Maximum number of extended attributes on a single inode.
const MAX_XATTRS_PER_INODE: usize = 1024;

/// Standard Linux extended attribute namespace prefixes accepted from untrusted archives.
const VALID_XATTR_NAMESPACES: [&str; 4] = ["user.", "trusted.", "security.", "system."];

/// Validates a Linux extended attribute name from an untrusted archive: requires one of the
/// standard Linux namespaces (`user.`, `trusted.`, `security.`, `system.`), a non-empty suffix,
/// no NUL bytes, and length <= `XATTR_NAME_MAX`. Refusing invalid names at ingest blocks both
/// internal namespace spoofing (e.g. `cladefs.*`) and option-like names (e.g. `-f...`) (board
/// 15306).
pub(crate) fn validate_xattr_name(name: &str) -> anyhow::Result<()> {
    if name.len() > XATTR_NAME_MAX || name.contains('\0') {
        return Err(refused(format!("invalid xattr name {name:?}")));
    }
    let Some(suffix) = VALID_XATTR_NAMESPACES.iter().find_map(|ns| name.strip_prefix(ns)) else {
        return Err(refused(format!("unsupported or invalid xattr namespace in {name:?}")));
    };
    if suffix.is_empty() {
        return Err(refused(format!("empty xattr attribute name in {name:?}")));
    }
    Ok(())
}

/// What `entry` says of the node it makes: its header, and its PAX records, which take
/// precedence.
fn metadata(entry: &TarEntry) -> anyhow::Result<Metadata> {
    let header = &entry.header;
    let perm = (header.mode().map_err(refused)? & 0o7777) as u16;
    let too_large = |_| refused("the owner's uid or gid is too large");
    let mut uid = header.uid().map_err(refused)?;
    let mut gid = header.gid().map_err(refused)?;
    let mtime = since_epoch(Duration::from_secs(header.mtime().map_err(refused)?))?;
    let mut times = Times { atime: mtime, mtime };
    let mut atime = None;
    let mut xattrs = BTreeMap::new();
    for (key, value) in &entry.pax {
        if let Some(name) = key.strip_prefix(PAX_XATTR) {
            validate_xattr_name(name)?;
            if value.len() > XATTR_VALUE_MAX {
                return Err(refused(format!(
                    "xattr {name:?} value of {} bytes exceeds {XATTR_VALUE_MAX}",
                    value.len()
                )));
            }
            xattrs.insert(name.as_bytes().to_vec(), value.clone());
            if xattrs.len() > MAX_XATTRS_PER_INODE {
                return Err(refused(format!("inode xattr count exceeds {MAX_XATTRS_PER_INODE}")));
            }
            continue;
        }
        let text = || std::str::from_utf8(value);
        match key.as_str() {
            "uid" => {
                uid = text()
                    .map_err(|_| refused("failed to parse pax uid"))?
                    .parse()
                    .map_err(|_| refused("failed to parse pax uid"))?;
            }
            "gid" => {
                gid = text()
                    .map_err(|_| refused("failed to parse pax gid"))?
                    .parse()
                    .map_err(|_| refused("failed to parse pax gid"))?;
            }
            "mtime" => times.mtime = pax_time(text().map_err(|_| refused("the PAX time"))?)?,
            "atime" => atime = Some(pax_time(text().map_err(|_| refused("the PAX time"))?)?),
            _ => {}
        }
    }
    let uid = u32::try_from(uid).map_err(too_large)?;
    let gid = u32::try_from(gid).map_err(too_large)?;
    times.atime = atime.unwrap_or(times.mtime);
    // BTreeMap keeps the last value per key and yields names in sorted order, however the layer
    // lists them.
    let xattrs = xattrs.into_iter().collect();
    Ok(Metadata { perm, owner: Owner { uid, gid }, times, xattrs })
}

/// The time a PAX record gives, as seconds since the Unix epoch, with a fraction or not. Times
/// before the epoch are the epoch.
fn pax_time(value: &str) -> anyhow::Result<SystemTime> {
    let (secs, fraction) = value.split_once('.').unwrap_or((value, ""));
    let bad = || refused(format!("the PAX time {value:?}"));
    let secs: i64 = secs.parse().map_err(|_| bad())?;
    let Ok(secs) = u64::try_from(secs) else {
        return Ok(UNIX_EPOCH);
    };
    if !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(bad());
    }
    let nanos = format!("{:0<9}", &fraction[..fraction.len().min(9)]).parse::<u32>()?;
    since_epoch(Duration::new(secs, nanos))
}

/// The time `since` after the Unix epoch, unless it is past what a `SystemTime` holds (`EINVAL`,
/// as for a time past what the filesystem's nanoseconds hold): a header holds its seconds in 64 bits, and
/// the host's time may hold fewer.
fn since_epoch(since: Duration) -> anyhow::Result<SystemTime> {
    let time = UNIX_EPOCH.checked_add(since).ok_or(Errno::EINVAL);
    time.with_context(|| format!("the time {since:?} since the Unix epoch is out of range"))
}

/// The most bytes of an entry's path, Linux's `PATH_MAX` less its NUL: what no path of a file
/// system the image is of holds more of. cladefs: an image is untrusted (AGENTS.md, Trust
/// boundaries): past it, an entry's path, of any length in a PAX record, made the importer hold a
/// copy of each of its prefixes, memory quadratic in its depth (board 2526).
const MAX_PATH: usize = 4095;

/// `path`, an entry's, relative to the root: without leading slashes, `.` or empty components.
/// Paths through `..` are refused, as images are not to name what is outside them; and those
/// longer than [`MAX_PATH`].
fn normalize(path: &[u8]) -> anyhow::Result<Vec<u8>> {
    if path.len() > MAX_PATH {
        return Err(refused(format!("a path of {} bytes, past {MAX_PATH}", path.len())));
    }
    let mut normal = Vec::with_capacity(path.len());
    for component in path.split(|&byte| byte == b'/') {
        match component {
            b"" | b"." => {}
            b".." => {
                let path = String::from_utf8_lossy(path);
                return Err(refused(format!("the path {path:?} goes through ..")));
            }
            component => {
                if !normal.is_empty() {
                    normal.push(b'/');
                }
                normal.extend_from_slice(component);
            }
        }
    }
    Ok(normal)
}

/// `path`'s parent and last component, unless it is the root.
fn split(path: &[u8]) -> Option<(&[u8], &[u8])> {
    match path.iter().rposition(|&byte| byte == b'/') {
        _ if path.is_empty() => None,
        Some(slash) => Some((&path[..slash], &path[slash + 1..])),
        None => Some((&[], path)),
    }
}

fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    if dir.is_empty() { name.to_vec() } else { [dir, b"/", name].concat() }
}

/// The paths in the directory at `path`, which is not the root, in byte order: from `path/` up to
/// `path0`, as `0` follows `/`.
fn inside(path: &[u8]) -> Range<Vec<u8>> {
    [path, b"/"].concat()..[path, b"0"].concat()
}

/// Maximum size of a single tar extension payload (PAX or GNU long name/link), and maximum
/// cumulative retained PAX metadata per entry or across global PAX headers, bounding untrusted
/// archive memory (AGENTS.md, Trust boundaries).
const MAX_EXTENSION: u64 = 1 << 20;
const MAX_RETAINED_PAX: usize = 1 << 20;
/// Maximum consecutive extension headers before a real entry.
const MAX_EXTENSIONS: usize = 64;

/// Whether a PAX key affects entry resolution or metadata; unknown keys are ignored rather than
/// retained in `global_pax` or `local_pax`.
fn relevant_pax_key(key: &str) -> bool {
    matches!(key, "path" | "linkpath" | "size" | "uid" | "gid" | "mtime" | "atime")
        || key.starts_with(PAX_XATTR)
        || key.starts_with("GNU.sparse.")
}

/// A tar entry's parsed metadata, owned so it is `Send` across filesystem awaits.
struct TarEntry {
    header: tar::Header,
    path: Vec<u8>,
    link_name: Option<Vec<u8>>,
    size: u64,
    pax: Vec<(String, Vec<u8>)>,
}

/// Error wrapped in `std::io::Error` when a decompressed layer stream exceeds its byte budget.
#[derive(Debug)]
struct DecompressedLimitExceeded {
    limit: u64,
}

impl std::fmt::Display for DecompressedLimitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "decompressed layer exceeds limit of {} bytes", self.limit)
    }
}

impl std::error::Error for DecompressedLimitExceeded {}

/// Reader wrapper that bounds the total bytes yielded from an untrusted decompressed layer stream
/// (AGENTS.md, Trust boundaries; board 19201).
pub(crate) struct BoundedReader<R> {
    inner: R,
    read: u64,
    limit: u64,
}

impl<R> BoundedReader<R> {
    pub(crate) fn new(inner: R, limit: u64) -> Self {
        Self { inner, read: 0, limit }
    }

    pub(crate) fn bytes_read(&self) -> u64 {
        self.read
    }
}

impl<R: Read> Read for BoundedReader<R> {
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let remaining = self.limit.saturating_sub(self.read);
        if remaining == 0 {
            // Probe one byte so streams of exact length `limit` reach EOF cleanly while
            // `limit + 1` fails immediately.
            let mut probe = [0u8; 1];
            loop {
                match self.inner.read(&mut probe) {
                    Ok(0) => return Ok(0),
                    Ok(_) => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            DecompressedLimitExceeded { limit: self.limit },
                        ));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(err),
                }
            }
        }
        let cap = usize::try_from(remaining).unwrap_or(usize::MAX).min(buf.len());
        let Some(slice) = buf.get_mut(..cap) else {
            return Ok(0);
        };
        let n = self.inner.read(slice)?;
        let added = u64::try_from(n).unwrap_or(u64::MAX);
        self.read = self.read.checked_add(added).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                DecompressedLimitExceeded { limit: self.limit },
            )
        })?;
        Ok(n)
    }
}

/// Reads from a layer stream, mapping [`DecompressedLimitExceeded`] to `EINVAL` (`refused`).
fn read_layer(layer: &mut impl Read, buf: &mut [u8]) -> anyhow::Result<usize> {
    read_full(layer, buf).map_err(|err| {
        if let Some(exceeded) =
            err.get_ref().and_then(|inner| inner.downcast_ref::<DecompressedLimitExceeded>())
        {
            refused(exceeded.to_string())
        } else {
            anyhow::Error::new(err).context("reading the layer")
        }
    })
}

/// cladefs: streaming `Send` tar archive reader built directly on `tar::Header` (board 10238).
/// Replaces `astral-tokio-tar` (unmaintained, RUSTSEC-2026-0440) without `tar::Archive`'s `!Send`
/// `RefCell`.
struct TarReader<R> {
    layer: R,
    global_pax: BTreeMap<String, Vec<u8>>,
    global_pax_bytes: usize,
    remaining: u64,
    padding: u64,
}

impl<R: Read> TarReader<R> {
    fn new(layer: R) -> Self {
        Self { layer, global_pax: BTreeMap::new(), global_pax_bytes: 0, remaining: 0, padding: 0 }
    }

    fn into_inner(self) -> R {
        self.layer
    }

    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn read_entry_data(&mut self, buf: &mut [u8]) -> anyhow::Result<usize> {
        let cap = usize::try_from(self.remaining).unwrap_or(usize::MAX).min(buf.len());
        let Some(slice) = buf.get_mut(..cap) else {
            return Ok(0);
        };
        if slice.is_empty() {
            return Ok(0);
        }
        let read = read_layer(&mut self.layer, slice)?;
        self.remaining = self.remaining.saturating_sub(u64::try_from(read).unwrap_or(u64::MAX));
        Ok(read)
    }

    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn skip_remaining(&mut self) -> anyhow::Result<()> {
        let mut scratch = [0u8; 4096];
        while self.remaining > 0 {
            let want = usize::try_from(self.remaining).unwrap_or(scratch.len()).min(scratch.len());
            let slice = scratch.get_mut(..want).ok_or_else(|| refused("tar skip range"))?;
            let read = read_layer(&mut self.layer, slice)?;
            if read == 0 {
                return Err(refused("the layer ends in the entry"));
            }
            self.remaining = self.remaining.saturating_sub(u64::try_from(read).unwrap_or(u64::MAX));
        }
        while self.padding > 0 {
            let want = usize::try_from(self.padding).unwrap_or(scratch.len()).min(scratch.len());
            let slice = scratch.get_mut(..want).ok_or_else(|| refused("tar padding range"))?;
            let read = read_layer(&mut self.layer, slice)?;
            if read == 0 {
                self.padding = 0;
                break;
            }
            self.padding = self.padding.saturating_sub(u64::try_from(read).unwrap_or(u64::MAX));
        }
        Ok(())
    }

    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn read_extension_payload(&mut self, size: u64) -> anyhow::Result<Vec<u8>> {
        if size > MAX_EXTENSION {
            return Err(refused(format!(
                "tar extension header of {size} bytes exceeds {MAX_EXTENSION}"
            )));
        }
        let len = usize::try_from(size).map_err(|_| refused("tar extension header too large"))?;
        let mut buf = vec![0u8; len];
        let read = read_layer(&mut self.layer, &mut buf)?;
        if read != len {
            return Err(refused("truncated tar extension header"));
        }
        self.padding = tar_padding(size);
        self.skip_remaining()?;
        Ok(buf)
    }

    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn next_entry(&mut self) -> anyhow::Result<Option<TarEntry>> {
        self.skip_remaining()?;
        let mut gnu_longname: Option<Vec<u8>> = None;
        let mut gnu_longlink: Option<Vec<u8>> = None;
        let mut local_pax: Vec<(String, Vec<u8>)> = Vec::new();
        let mut local_pax_bytes: usize = 0;
        let mut extensions: usize = 0;
        loop {
            let mut raw = [0u8; 512];
            let read = read_layer(&mut self.layer, &mut raw)?;
            let at_end = if read == 0 {
                true
            } else if read < raw.len() {
                return Err(refused("truncated tar header"));
            } else {
                raw.iter().all(|&b| b == 0)
            };
            if at_end {
                if gnu_longname.is_some() || gnu_longlink.is_some() || !local_pax.is_empty() {
                    return Err(refused("tar extension header was not followed by a member"));
                }
                return Ok(None);
            }
            verify_tar_checksum(&raw)?;
            let header = tar::Header::from_byte_slice(&raw).clone();
            let header_size = header.entry_size().map_err(refused)?;
            match header.entry_type() {
                tar::EntryType::GNULongName => {
                    extensions = extensions.saturating_add(1);
                    if extensions > MAX_EXTENSIONS {
                        return Err(refused("too many consecutive tar extension headers"));
                    }
                    let mut bytes = self.read_extension_payload(header_size)?;
                    while bytes.last() == Some(&0) {
                        bytes.pop();
                    }
                    gnu_longname = Some(bytes);
                }
                tar::EntryType::GNULongLink => {
                    extensions = extensions.saturating_add(1);
                    if extensions > MAX_EXTENSIONS {
                        return Err(refused("too many consecutive tar extension headers"));
                    }
                    let mut bytes = self.read_extension_payload(header_size)?;
                    while bytes.last() == Some(&0) {
                        bytes.pop();
                    }
                    gnu_longlink = Some(bytes);
                }
                tar::EntryType::XHeader => {
                    extensions = extensions.saturating_add(1);
                    if extensions > MAX_EXTENSIONS {
                        return Err(refused("too many consecutive tar extension headers"));
                    }
                    let bytes = self.read_extension_payload(header_size)?;
                    for (key, value) in parse_pax(&bytes)? {
                        if !relevant_pax_key(&key) {
                            continue;
                        }
                        let added = key
                            .len()
                            .checked_add(value.len())
                            .ok_or_else(|| refused("PAX metadata exceeds limit"))?;
                        local_pax_bytes = local_pax_bytes
                            .checked_add(added)
                            .filter(|&total| total <= MAX_RETAINED_PAX)
                            .ok_or_else(|| refused("PAX metadata exceeds limit"))?;
                        local_pax.push((key, value));
                    }
                }
                tar::EntryType::XGlobalHeader => {
                    extensions = extensions.saturating_add(1);
                    if extensions > MAX_EXTENSIONS {
                        return Err(refused("too many consecutive tar extension headers"));
                    }
                    let bytes = self.read_extension_payload(header_size)?;
                    for (key, value) in parse_pax(&bytes)? {
                        if key.starts_with(PAX_XATTR) {
                            return Err(refused("global PAX xattrs are not supported"));
                        }
                        if !relevant_pax_key(&key) {
                            continue;
                        }
                        if value.is_empty() {
                            if let Some(prev) = self.global_pax.remove(&key) {
                                let prev_bytes = key.len().saturating_add(prev.len());
                                self.global_pax_bytes =
                                    self.global_pax_bytes.saturating_sub(prev_bytes);
                            }
                            continue;
                        }
                        let prev_bytes = self
                            .global_pax
                            .get(&key)
                            .map_or(0, |prev| key.len().saturating_add(prev.len()));
                        let new_bytes = key
                            .len()
                            .checked_add(value.len())
                            .ok_or_else(|| refused("global PAX metadata exceeds limit"))?;
                        let next_total = self
                            .global_pax_bytes
                            .saturating_sub(prev_bytes)
                            .checked_add(new_bytes)
                            .filter(|&total| total <= MAX_RETAINED_PAX)
                            .ok_or_else(|| refused("global PAX metadata exceeds limit"))?;
                        self.global_pax_bytes = next_total;
                        self.global_pax.insert(key, value);
                    }
                }
                entry_type => {
                    if entry_type == tar::EntryType::GNUSparse
                        || local_pax.iter().any(|(k, _)| k.starts_with("GNU.sparse."))
                        || self.global_pax.keys().any(|k| k.starts_with("GNU.sparse."))
                    {
                        return Err(refused("GNU sparse tar entries are not supported"));
                    }
                    let pax_find = |list: &[(String, Vec<u8>)], name: &str| {
                        list.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.clone())
                    };
                    let path = pax_find(&local_pax, "path")
                        .or(gnu_longname)
                        .or_else(|| self.global_pax.get("path").cloned())
                        .unwrap_or_else(|| header.path_bytes().into_owned());
                    let link_name = pax_find(&local_pax, "linkpath")
                        .or(gnu_longlink)
                        .or_else(|| self.global_pax.get("linkpath").cloned())
                        .or_else(|| header.link_name_bytes().map(|b| b.into_owned()))
                        .filter(|b| !b.is_empty());
                    let size = match pax_find(&local_pax, "size")
                        .or_else(|| self.global_pax.get("size").cloned())
                    {
                        Some(raw_size) => std::str::from_utf8(&raw_size)
                            .map_err(|_| refused("failed to parse pax size"))?
                            .parse::<u64>()
                            .map_err(|_| refused("failed to parse pax size"))?,
                        None => header_size,
                    };
                    if size != 0
                        && !matches!(
                            entry_type,
                            tar::EntryType::Regular | tar::EntryType::Continuous
                        )
                    {
                        return Err(refused(format!(
                            "non-regular tar entry of type {entry_type:?} has non-zero size {size}"
                        )));
                    }
                    let mut pax: Vec<(String, Vec<u8>)> =
                        self.global_pax.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                    pax.extend(local_pax);
                    self.remaining = size;
                    self.padding = tar_padding(size);
                    return Ok(Some(TarEntry { header, path, link_name, size, pax }));
                }
            }
        }
    }
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn tar_padding(size: u64) -> u64 {
    let rem = size % 512;
    if rem == 0 { 0 } else { 512u64.saturating_sub(rem) }
}

/// Validates a 512-byte tar header's checksum against both unsigned and signed byte sums.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn verify_tar_checksum(raw: &[u8; 512]) -> anyhow::Result<()> {
    let header = tar::Header::from_byte_slice(raw);
    let expected = header.cksum().map_err(refused)?;
    let mut unsigned_sum: u32 = 0;
    let mut signed_sum: i32 = 0;
    for (idx, &byte) in raw.iter().enumerate() {
        let effective = if (148..156).contains(&idx) { b' ' } else { byte };
        unsigned_sum = unsigned_sum
            .checked_add(u32::from(effective))
            .ok_or_else(|| refused("tar checksum overflow"))?;
        signed_sum = signed_sum
            .checked_add(i32::from(effective as i8))
            .ok_or_else(|| refused("tar checksum overflow"))?;
    }
    if expected == unsigned_sum || i64::from(expected) == i64::from(signed_sum) {
        Ok(())
    } else {
        Err(refused("tar header checksum mismatch"))
    }
}

/// Parses PAX extended header records (`<len> <key>=<value>\n`) from untrusted tar bytes.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn parse_pax(data: &[u8]) -> anyhow::Result<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::new();
    let mut pos: usize = 0;
    while pos < data.len() {
        let rest = data.get(pos..).ok_or_else(|| refused("truncated PAX record"))?;
        let space = rest
            .iter()
            .position(|&b| b == b' ')
            .ok_or_else(|| refused("PAX record missing length delimiter"))?;
        let len_bytes = rest.get(..space).ok_or_else(|| refused("PAX record length"))?;
        let len_str = std::str::from_utf8(len_bytes).map_err(|_| refused("PAX record length"))?;
        let record_len: usize = len_str.parse().map_err(|_| refused("PAX record length"))?;
        let body_start = space.checked_add(1).ok_or_else(|| refused("PAX record overflow"))?;
        if record_len <= body_start {
            return Err(refused("PAX record length too small"));
        }
        let end = pos.checked_add(record_len).ok_or_else(|| refused("PAX record overflow"))?;
        let record = data.get(pos..end).ok_or_else(|| refused("truncated PAX record"))?;
        if record.last() != Some(&b'\n') {
            return Err(refused("PAX record missing trailing newline"));
        }
        let body_end = record_len.checked_sub(1).ok_or_else(|| refused("PAX record length"))?;
        let body = record.get(body_start..body_end).ok_or_else(|| refused("PAX record body"))?;
        let eq = body
            .iter()
            .position(|&b| b == b'=')
            .ok_or_else(|| refused("PAX record missing '='"))?;
        let key_bytes = body.get(..eq).ok_or_else(|| refused("PAX record key"))?;
        let key =
            std::str::from_utf8(key_bytes).map_err(|_| refused("PAX record key not UTF-8"))?;
        let val_start = eq.checked_add(1).ok_or_else(|| refused("PAX record overflow"))?;
        let value = body.get(val_start..).ok_or_else(|| refused("PAX record value"))?;
        out.push((key.to_owned(), value.to_vec()));
        pos = end;
    }
    Ok(out)
}

/// Reads from `reader` into `buf` until it is full or `reader` ends, and returns how much it read.
fn read_full(reader: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut len = 0;
    while len < buf.len() {
        match reader.read(&mut buf[len..]) {
            Ok(0) => break,
            Ok(read) => len += read,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(len)
}

/// An image in an OCI image layout (the OCI image spec's `image-layout.md`): a directory with an
/// `index.json` naming its images' manifests, and the blobs they name, under `blobs/sha256`.
pub struct OciImage {
    layout: PathBuf,
    layers: Vec<Descriptor>,
}

/// A blob's descriptor: its digest, and, in an index, its annotations and platform.
#[derive(Deserialize)]
struct Descriptor {
    digest: String,
    #[serde(default)]
    annotations: HashMap<String, String>,
    platform: Option<Platform>,
}

#[derive(Deserialize)]
struct Platform {
    architecture: String,
    os: String,
}

/// An index of manifests, or a manifest, of layers.
#[derive(Deserialize)]
struct Blob {
    manifests: Option<Vec<Descriptor>>,
    layers: Option<Vec<Descriptor>>,
}

/// The annotations that name an image in an index: OCI's, the tag, and containerd's, which
/// `docker save` writes, the image's full name.
const REF_NAMES: [&str; 2] = ["org.opencontainers.image.ref.name", "io.containerd.image.name"];

impl OciImage {
    /// The image `reference`, which an annotation of its manifest in the layout's index names
    /// (`org.opencontainers.image.ref.name`, or `io.containerd.image.name`), or the layout's only
    /// image; for this host's architecture, if it is one of several platforms'.
    pub fn open(layout: impl AsRef<Path>, reference: Option<&str>) -> Result<Self, Error> {
        let layout = layout.as_ref();
        Self::open_layout(layout, reference)
            .with_context(|| format!("opening the OCI image layout {}", layout.display()))
            .map_err(Error::new)
    }

    fn open_layout(layout: &Path, reference: Option<&str>) -> anyhow::Result<Self> {
        let index = read_small(layout, &["index.json"]).context("reading index.json")?;
        let index: Blob = serde_json::from_slice(&index).context("parsing index.json")?;
        let manifests = index.manifests.context("index.json lists no manifests")?;
        let names = |descriptor: &Descriptor| -> Vec<String> {
            REF_NAMES.iter().filter_map(|key| descriptor.annotations.get(*key)).cloned().collect()
        };
        let mut matching: Vec<Descriptor> = match reference {
            Some(reference) => manifests
                .into_iter()
                .filter(|descriptor| names(descriptor).iter().any(|name| name == reference))
                .collect(),
            None => manifests,
        };
        let manifest = match (matching.len(), reference) {
            (1, _) => matching.remove(0),
            (0, Some(reference)) => bail!("no image is named {reference:?}"),
            (_, _) => {
                let named: Vec<Vec<String>> = matching.iter().map(names).collect();
                bail!("the layout holds several images, so one must be named: {named:?}")
            }
        };
        let mut layers = None;
        let mut descriptor = manifest;
        // An index of the image's manifests for several platforms, or the manifest.
        for _ in 0..8 {
            let blob: Blob = serde_json::from_slice(&read_blob(layout, &descriptor.digest)?)
                .with_context(|| format!("parsing {}", descriptor.digest))?;
            if let Some(found) = blob.layers {
                layers = Some(found);
                break;
            }
            let manifests = blob.manifests.context("a blob is neither a manifest nor an index")?;
            descriptor = platform(manifests)?;
        }
        let layers = layers.context("indexes nest too deeply")?;
        Ok(Self { layout: layout.to_owned(), layers })
    }
}

/// The manifest of `manifests`, an index's, for this host's platform.
fn platform(manifests: Vec<Descriptor>) -> anyhow::Result<Descriptor> {
    let architecture = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    manifests
        .into_iter()
        .find(|descriptor| {
            descriptor.platform.as_ref().is_some_and(|platform| {
                platform.os == "linux" && platform.architecture == architecture
            })
        })
        .with_context(|| format!("the image has no manifest for linux/{architecture}"))
}

/// Validates `digest` as `sha256:<64 hex digits>` and returns the hex filename component.
fn blob_hex(digest: &str) -> anyhow::Result<&str> {
    let hex = digest.strip_prefix("sha256:").with_context(|| format!("the digest {digest:?}"))?;
    ensure!(
        hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "the digest {digest:?} is not a SHA-256 digest"
    );
    Ok(hex)
}

/// The most bytes `index.json`, a manifest or an index holds: what registries take
/// (distribution-spec's 4 MiB), past which one is refused before it is read (board 8541).
const MAX_MANIFEST: u64 = 4 << 20;

/// Opens `components` (at least one component) relative to `layout` by stepping through every
/// intermediate directory with `openat(..., O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` and opening the
/// final leaf with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` (board 8541, board 15182): refuses any
/// intermediate or leaf symlink, non-directory intermediate, or non-regular leaf with `EINVAL`.
fn open_regular_under(layout: &Path, components: &[&str]) -> anyhow::Result<std::fs::File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::fs::OpenOptionsExt as _;

    let (&leaf, dirs) = components
        .split_last()
        .ok_or_else(|| refused(format!("empty path inside {}", layout.display())))?;

    let mut cur: OwnedFd = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(layout)
        .with_context(|| format!("opening {}", layout.display()))?
        .into();

    let mut walked = layout.to_path_buf();
    for &dir in dirs {
        walked.push(dir);
        let c_name = CString::new(dir)
            .map_err(|_| refused(format!("{} contains a NUL byte", walked.display())))?;
        // SAFETY: `cur` is a valid open directory fd and `c_name` is a NUL-terminated C string.
        let fd = unsafe {
            libc::openat(
                cur.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::ELOOP) => Err(refused(format!("{} is a symlink", walked.display()))),
                Some(libc::ENOTDIR) => {
                    Err(refused(format!("{} is not a directory", walked.display())))
                }
                _ => Err(anyhow::Error::new(err).context(format!("opening {}", walked.display()))),
            };
        }
        // SAFETY: `openat` returned a newly allocated valid file descriptor.
        cur = unsafe { OwnedFd::from_raw_fd(fd) };
    }

    walked.push(leaf);
    let c_leaf = CString::new(leaf)
        .map_err(|_| refused(format!("{} contains a NUL byte", walked.display())))?;
    // SAFETY: `cur` is a valid open directory fd and `c_leaf` is a NUL-terminated C string.
    let fd = unsafe {
        libc::openat(
            cur.as_raw_fd(),
            c_leaf.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return match err.raw_os_error() {
            Some(libc::ELOOP) => Err(refused(format!("{} is a symlink", walked.display()))),
            _ => Err(anyhow::Error::new(err).context(format!("opening {}", walked.display()))),
        };
    }
    // SAFETY: `openat` returned a newly allocated valid file descriptor.
    let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let metadata = file.metadata().with_context(|| format!("reading {}", walked.display()))?;
    if !metadata.is_file() {
        return Err(refused(format!("{} is not a regular file", walked.display())));
    }
    Ok(file)
}

/// The file at `components` under `layout`, as [`open_regular_under`] opens it, read whole:
/// refused (`EINVAL`) past [`MAX_MANIFEST`], before it is read, or as it is if it grows meanwhile.
fn read_small(layout: &Path, components: &[&str]) -> anyhow::Result<Vec<u8>> {
    let mut path = layout.to_path_buf();
    for component in components {
        path.push(component);
    }
    let file = open_regular_under(layout, components)?;
    let len = file.metadata().with_context(|| format!("reading {}", path.display()))?.len();
    let too_large = || refused(format!("{} is larger than {MAX_MANIFEST} bytes", path.display()));
    if len > MAX_MANIFEST {
        return Err(too_large());
    }
    let mut read = Vec::with_capacity(len as usize);
    let reader = DirectFileReader::new(file, &path)?;
    reader
        .take(MAX_MANIFEST + 1)
        .read_to_end(&mut read)
        .with_context(|| format!("reading {}", path.display()))?;
    if read.len() as u64 > MAX_MANIFEST {
        return Err(too_large());
    }
    Ok(read)
}

/// The blob `digest` names in `layout`, a manifest or an index, checked against it.
fn read_blob(layout: &Path, digest: &str) -> anyhow::Result<Vec<u8>> {
    let hex = blob_hex(digest)?;
    let blob = read_small(layout, &["blobs", "sha256", hex])?;
    check_digest(digest, Sha256::digest(&blob).as_slice())?;
    Ok(blob)
}

/// A layer's blob, opened once and checked against its digest ([`verified_blob`]).
struct Verified {
    /// Where it is in the layout: no longer what is read.
    path: PathBuf,
    /// The blob, rewound: what is applied.
    file: DirectFileReader,
}

/// A layer's blob as it is applied, hashing what is read of it ([`OciImage::import_hashed`]).
struct Hashing {
    file: DirectFileReader,
    hasher: Sha256,
}

impl Read for Hashing {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let len = self.file.read(buf)?;
        self.hasher.update(&buf[..len]);
        Ok(len)
    }
}

/// The blob `digest` names in `layout`, a layer, opened once, its contents checked against it,
/// and rewound: what is applied (board 8541, board 15182).
fn verified_blob(layout: &Path, digest: &str) -> anyhow::Result<Verified> {
    let hex = blob_hex(digest)?;
    let path = layout.join("blobs/sha256").join(hex);
    let raw = open_regular_under(layout, &["blobs", "sha256", hex])?;
    let mut file = DirectFileReader::new(raw, &path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0; CHUNK];
    loop {
        let len = read_full(&mut file, &mut buf)
            .with_context(|| format!("reading {}", path.display()))?;
        if len == 0 {
            break;
        }
        hasher.update(&buf[..len]);
    }
    check_digest(digest, hasher.finalize().as_slice())?;
    file.rewind();
    Ok(Verified { path, file })
}

fn check_digest(digest: &str, sha256: &[u8]) -> anyhow::Result<()> {
    let actual: String = sha256.iter().map(|byte| format!("{byte:02x}")).collect();
    ensure!(digest == format!("sha256:{actual}"), "the blob {digest} holds sha256:{actual}");
    Ok(())
}

/// Internal pure-Rust parser entrypoints exposed for integration fuzz harnesses.
#[doc(hidden)]
pub mod fuzz_hooks {
    use super::*;
    use std::io::BufRead as _;

    pub fn parse_pax_records(data: &[u8]) -> anyhow::Result<Vec<(String, Vec<u8>)>> {
        parse_pax(data)
    }

    pub fn parse_pax_time(value: &str) -> anyhow::Result<SystemTime> {
        pax_time(value)
    }

    pub fn validate_xattr(name: &str) -> anyhow::Result<()> {
        validate_xattr_name(name)
    }

    pub fn normalize_entry_path(path: &[u8]) -> anyhow::Result<Vec<u8>> {
        normalize(path)
    }

    pub fn verify_tar_header_checksum(raw: &[u8; 512]) -> anyhow::Result<()> {
        verify_tar_checksum(raw)
    }

    pub fn parse_tar_stream_metadata(input: &[u8]) -> anyhow::Result<usize> {
        let mut reader = std::io::BufReader::new(input);
        let magic = reader.fill_buf().context("reading the layer")?;
        let layer: Box<dyn Read + '_> = match magic {
            [0x1f, 0x8b, ..] => Box::new(flate2::bufread::MultiGzDecoder::new(reader)),
            [0x28, 0xb5, 0x2f, 0xfd, ..] => {
                return Err(refused("zstd-compressed layers are not supported"));
            }
            _ => Box::new(reader),
        };
        let layer = BoundedReader::new(layer, 16 << 20);
        let mut archive = TarReader::new(layer);
        let mut count = 0usize;
        while let Some(entry) = archive.next_entry()? {
            let _normalized = normalize(&entry.path)?;
            let _meta = metadata(&entry)?;
            if let Some(link) = &entry.link_name {
                // Fuzz harness exercises link path validation; refusal is an expected outcome.
                let _ = normalize(link);
            }
            count = count.saturating_add(1);
            if count >= 256 {
                break;
            }
        }
        Ok(count)
    }

    pub fn parse_oci_blob_json(input: &[u8]) -> anyhow::Result<()> {
        let blob: Blob = serde_json::from_slice(input)?;
        if let Some(manifests) = blob.manifests {
            for desc in &manifests {
                // Fuzz harness exercises digest validation; invalid digests are expected.
                let _ = blob_hex(&desc.digest);
            }
            // Fuzz harness exercises platform selection; unmatched platforms are expected.
            let _ = platform(manifests);
        }
        if let Some(layers) = blob.layers {
            for desc in &layers {
                // Fuzz harness exercises digest validation; invalid digests are expected.
                let _ = blob_hex(&desc.digest);
            }
        }
        Ok(())
    }

    pub fn data_runs_check(data: &[u8]) -> usize {
        data_runs(data).count()
    }
}
