// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Synchronous [`BlockBacking`] implementations for the macOS FSKit `unkernel` engine (`kwblk`):
//! - [`FileBacking`]: local disk image file (`.img`, `.ext4`, `.xfs`, `.erofs`, etc.)
//! - [`CallbackBacking`]: FSKit `FSBlockDeviceResource` via C read/write/flush callbacks
//! - [`CladefsCellBacking`]: a `cladefs` `Kind::Disk` cell opened from a local cell directory,
//!   an immutable bucket-backed cell version (`cladefs://version/...`), or a `cladefsd` VM socket.

use anyhow::{Context, Result, bail, ensure};
use block_device::BlockDevice;
use cladefs_core::{CellId, Host};
use cladefs_fs::Storage;
use cladefs_wire::{DaemonConnection, DaemonDevice};
use extent_device::DeviceHolder;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use unkernel_host::DAX_PAGE_SIZE;

/// Maximum blocks per `BlockDevice` extent (512 * 4 KiB = 2 MiB).
const MAX_EXTENT_BLOCKS: u32 = 512;

/// Parsed mount target from an FSKit resource path or `cladefs://` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceTarget {
    /// Local raw disk image file (`.img`, `.ext4`, `.xfs`, `.erofs`, etc.).
    File(PathBuf),
    /// Standalone `cladefs` cell directory (local, S3, or GCS bucket referenced by its descriptor).
    CladefsDir { dir: PathBuf },
    /// Live `cladefsd` VM Unix socket serving a specific `Kind::Disk` cell.
    CladefsSocket { socket: PathBuf, cell: CellId },
    /// Immutable bucket-backed cell version mounted strictly read-only (`cladefs://version/...`).
    CladefsVersion {
        cell: CellId,
        version: u64,
        bucket: Option<String>,
        config_dir: Option<PathBuf>,
    },
}

impl ResourceTarget {
    /// Parses either a filesystem path, a `file://` URL, or a `cladefs://` URL:
    /// - `/path/to/disk.img` or `file:///path/to/disk.img` -> [`Self::File`]
    /// - `cladefs://dir/path/to/cell_dir` or `cladefs://local/path/to/cell_dir` -> [`Self::CladefsDir`]
    /// - `cladefs://socket/path/to/vm.sock?cell=<cell_id>` -> [`Self::CladefsSocket`]
    pub fn parse(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        ensure!(!trimmed.is_empty(), "empty mount target");

        if !trimmed.contains("://") {
            let p = PathBuf::from(trimmed);
            if p.is_dir() {
                return Ok(Self::CladefsDir { dir: p });
            }
            return Ok(Self::File(p));
        }

        let parsed = url::Url::parse(trimmed).with_context(|| format!("invalid URL: {trimmed}"))?;
        match parsed.scheme() {
            "file" => {
                let p = parsed
                    .to_file_path()
                    .map_err(|()| anyhow::anyhow!("invalid file:// URL: {trimmed}"))?;
                if p.is_dir() { Ok(Self::CladefsDir { dir: p }) } else { Ok(Self::File(p)) }
            }
            "cladefs" => {
                let host = parsed.host_str().unwrap_or("");
                let raw_path = percent_decode(parsed.path())?;
                match host {
                    "dir" | "local" => {
                        ensure!(!raw_path.is_empty(), "cladefs://{host} requires a directory path");
                        Ok(Self::CladefsDir { dir: PathBuf::from(raw_path) })
                    }
                    "file" | "image" => {
                        ensure!(!raw_path.is_empty(), "cladefs://{host} requires a file path");
                        Ok(Self::File(PathBuf::from(raw_path)))
                    }
                    "socket" => {
                        ensure!(!raw_path.is_empty(), "cladefs://socket requires a socket path");
                        let cell_str = parsed
                            .query_pairs()
                            .find(|(k, _)| k == "cell")
                            .map(|(_, v)| v.into_owned())
                            .ok_or_else(|| {
                                anyhow::anyhow!("cladefs://socket URL requires ?cell=<id>")
                            })?;
                        let cell: CellId = cell_str
                            .parse()
                            .map_err(|e| anyhow::anyhow!("invalid cell id '{cell_str}': {e}"))?;
                        Ok(Self::CladefsSocket { socket: PathBuf::from(raw_path), cell })
                    }
                    "version" => {
                        // `cladefs://version/<tenant>/<cell>/<version>?bucket=s3://...&config=/path`
                        let segs: Vec<&str> =
                            raw_path.split('/').filter(|s| !s.is_empty()).collect();
                        ensure!(
                            segs.len() == 3,
                            "cladefs://version URL requires /<tenant>/<cell>/<version>, got '{raw_path}'"
                        );
                        let tenant: u64 = segs[0]
                            .parse()
                            .with_context(|| format!("invalid tenant id '{}'", segs[0]))?;
                        let cell_num: u64 = if let Ok(n) = segs[1].parse::<u64>() {
                            n
                        } else {
                            u64::from_str_radix(segs[1], 36)
                                .with_context(|| format!("invalid cell id '{}'", segs[1]))?
                        };
                        let version: u64 = if let Some(hex) = segs[2].strip_prefix("0x") {
                            u64::from_str_radix(hex, 16)
                                .with_context(|| format!("invalid hex version '{}'", segs[2]))?
                        } else {
                            segs[2]
                                .parse()
                                .with_context(|| format!("invalid version '{}'", segs[2]))?
                        };
                        let mut bucket = None;
                        let mut config_dir = None;
                        for (k, v) in parsed.query_pairs() {
                            match k.as_ref() {
                                "bucket" if !v.is_empty() => bucket = Some(v.into_owned()),
                                "config" if !v.is_empty() => {
                                    config_dir = Some(PathBuf::from(v.into_owned()));
                                }
                                _ => {}
                            }
                        }
                        Ok(Self::CladefsVersion {
                            cell: CellId { tenant, id: cell_num },
                            version,
                            bucket,
                            config_dir,
                        })
                    }
                    "" => {
                        // `cladefs:///path/to/cell_dir` shorthand
                        ensure!(!raw_path.is_empty(), "cladefs:/// requires a path");
                        let p = PathBuf::from(raw_path);
                        if p.is_dir() { Ok(Self::CladefsDir { dir: p }) } else { Ok(Self::File(p)) }
                    }
                    other => bail!("unsupported cladefs:// target host '{other}'"),
                }
            }
            other => bail!("unsupported URL scheme '{other}'"),
        }
    }
}

fn percent_decode(s: &str) -> Result<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            ensure!(i + 2 < bytes.len(), "truncated percent-encoding in URL path");
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).context("URL path is not valid UTF-8")
}

fn hex_val(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => bail!("invalid hex digit in percent-encoding"),
    }
}

/// Abstract synchronous block backing for [`PagedDaxDisk`].
pub trait BlockBacking: Send + Sync + 'static {
    /// Total byte capacity of the underlying disk image (aligned to 512-byte sectors).
    fn disk_size(&self) -> u64;

    /// Whether writes are disallowed.
    fn read_only(&self) -> bool;

    /// Reads exactly `buf.len()` bytes starting at `offset` (zero-filling any tail past EOF).
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;

    /// Writes `data` starting at `offset`.
    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()>;

    /// Flushes durable writes to the backing store.
    fn flush(&self) -> io::Result<()>;

    /// Optional discard/TRIM notification.
    fn discard(&self, _offset: u64, _len: u64) -> io::Result<()> {
        Ok(())
    }
}

/// Local disk image file backing (`.img`, `.ext4`, `.xfs`, `.erofs`, etc.).
pub struct FileBacking {
    file: File,
    size: u64,
    read_only: bool,
}

impl FileBacking {
    pub fn open(path: &Path, read_only: bool) -> Result<Self> {
        let file = if read_only {
            OpenOptions::new().read(true).open(path)
        } else {
            OpenOptions::new().read(true).write(true).open(path)
        }
        .with_context(|| format!("opening disk image {}", path.display()))?;
        let meta = file.metadata().with_context(|| format!("stat {}", path.display()))?;
        let size = meta.len();
        ensure!(
            size >= DAX_PAGE_SIZE,
            "disk image {} is smaller than 4 KiB ({size} bytes)",
            path.display()
        );
        Ok(Self { file, size, read_only })
    }
}

impl BlockBacking for FileBacking {
    fn disk_size(&self) -> u64 {
        self.size
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if offset >= self.size {
            buf.fill(0);
            return Ok(());
        }
        let readable = ((self.size - offset) as usize).min(buf.len());
        let mut done = 0;
        while done < readable {
            let n = self.file.read_at(&mut buf[done..readable], offset + done as u64)?;
            if n == 0 {
                break;
            }
            done += n;
        }
        if done < buf.len() {
            buf[done..].fill(0);
        }
        Ok(())
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        if offset >= self.size {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        let writable = ((self.size - offset) as usize).min(data.len());
        let mut done = 0;
        while done < writable {
            let n = self.file.write_at(&data[done..writable], offset + done as u64)?;
            if n == 0 {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            done += n;
        }
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        if self.read_only {
            return Ok(());
        }
        self.file.sync_data()
    }
}

/// C-callback block backing for FSKit's `FSBlockDeviceResource`.
pub struct CallbackBacking {
    ctx: usize,
    size: u64,
    read_only: bool,
    read_fn: unsafe extern "C" fn(ctx: *mut c_void, offset: u64, buf: *mut u8, len: usize) -> i32,
    write_fn: Option<
        unsafe extern "C" fn(ctx: *mut c_void, offset: u64, buf: *const u8, len: usize) -> i32,
    >,
    flush_fn: Option<unsafe extern "C" fn(ctx: *mut c_void) -> i32>,
    drop_fn: Option<unsafe extern "C" fn(ctx: *mut c_void)>,
}

impl CallbackBacking {
    /// # Safety
    /// All provided C function pointers and `ctx` must be thread-safe (`Send + Sync`) and remain
    /// valid until `drop_fn(ctx)` is invoked.
    pub unsafe fn new(
        ctx: *mut c_void,
        size: u64,
        read_only: bool,
        read_fn: unsafe extern "C" fn(
            ctx: *mut c_void,
            offset: u64,
            buf: *mut u8,
            len: usize,
        ) -> i32,
        write_fn: Option<
            unsafe extern "C" fn(ctx: *mut c_void, offset: u64, buf: *const u8, len: usize) -> i32,
        >,
        flush_fn: Option<unsafe extern "C" fn(ctx: *mut c_void) -> i32>,
        drop_fn: Option<unsafe extern "C" fn(ctx: *mut c_void)>,
    ) -> Self {
        Self { ctx: ctx as usize, size, read_only, read_fn, write_fn, flush_fn, drop_fn }
    }
}

impl Drop for CallbackBacking {
    fn drop(&mut self) {
        if let Some(drop_fn) = self.drop_fn {
            // SAFETY: Caller guaranteed `ctx` is valid until `drop_fn` runs once on drop.
            unsafe {
                drop_fn(self.ctx as *mut c_void);
            }
        }
    }
}

impl BlockBacking for CallbackBacking {
    fn disk_size(&self) -> u64 {
        self.size
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if offset >= self.size {
            buf.fill(0);
            return Ok(());
        }
        let readable = ((self.size - offset) as usize).min(buf.len());
        // SAFETY: `buf[..readable]` is writable and `ctx`/`read_fn` are valid for `self`'s lifetime.
        let rc =
            unsafe { (self.read_fn)(self.ctx as *mut c_void, offset, buf.as_mut_ptr(), readable) };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        if readable < buf.len() {
            buf[readable..].fill(0);
        }
        Ok(())
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        let Some(write_fn) = self.write_fn else {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        };
        if offset >= self.size {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        let writable = ((self.size - offset) as usize).min(data.len());
        // SAFETY: `data[..writable]` is readable and `ctx`/`write_fn` are valid.
        let rc = unsafe { write_fn(self.ctx as *mut c_void, offset, data.as_ptr(), writable) };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        if self.read_only {
            return Ok(());
        }
        if let Some(flush_fn) = self.flush_fn {
            // SAFETY: `ctx`/`flush_fn` are valid for `self`'s lifetime.
            let rc = unsafe { flush_fn(self.ctx as *mut c_void) };
            if rc != 0 {
                return Err(io::Error::from_raw_os_error(rc));
            }
        }
        Ok(())
    }
}

/// `cladefs` `Kind::Disk` cell backing (either standalone cell directory or `cladefsd` VM socket).
pub struct CladefsCellBacking {
    blocks: Arc<BlockDevice>,
    size: u64,
    read_only: bool,
    // Kept alive so the underlying `Host` / runtime / `Storage` outlives `blocks`.
    _owner: Option<Box<dyn std::any::Any + Send + Sync>>,
}

impl CladefsCellBacking {
    /// Opens a standalone `cladefs` cell directory (backing bucket may be local, S3, or GCS).
    pub fn open_dir(dir: &Path, read_only: bool) -> Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("cladefs-fskit-cell")
            .build()
            .context("starting tokio runtime for cladefs cell")?;
        let host = Host::new();
        let storage = rt
            .block_on(Storage::open_on(&host, dir))
            .with_context(|| format!("opening cladefs cell directory {}", dir.display()))?;
        let device = storage.into_device();
        let opts = block_device::Options { max_extent_blocks: MAX_EXTENT_BLOCKS };
        let blocks = if read_only {
            BlockDevice::open_read_only(device, opts)
        } else {
            BlockDevice::open(device, opts)
        }
        .map_err(|e| anyhow::anyhow!("opening BlockDevice on {}: {e:#}", dir.display()))?;
        let size =
            blocks.size().map_err(|e| anyhow::anyhow!("querying BlockDevice size: {e:#}"))?;
        ensure!(size >= DAX_PAGE_SIZE, "cell {} has disk size {size} < 4 KiB", dir.display());
        Ok(Self { blocks, size, read_only, _owner: Some(Box::new((host, rt))) })
    }

    /// Connects to a `cladefsd` VM Unix socket and opens `cell` as a `BlockDevice`.
    pub fn open_socket(socket: &Path, cell: CellId, read_only: bool) -> Result<Self> {
        let conn = DaemonConnection::connect(socket)
            .with_context(|| format!("connecting to cladefsd socket {}", socket.display()))?;
        let client = Arc::new(
            conn.open_cell(cell).with_context(|| format!("opening cell {cell} on cladefsd"))?,
        );
        let device =
            DaemonDevice::new(Arc::clone(&client)).context("creating DaemonDevice over socket")?;
        let opts = block_device::Options { max_extent_blocks: MAX_EXTENT_BLOCKS };
        let blocks = if read_only {
            BlockDevice::open_read_only(DeviceHolder::new(device), opts)
        } else {
            BlockDevice::open(DeviceHolder::new(device), opts)
        }
        .map_err(|e| anyhow::anyhow!("opening BlockDevice for cell {cell}: {e:#}"))?;
        let size = blocks
            .size()
            .map_err(|e| anyhow::anyhow!("querying BlockDevice size for {cell}: {e:#}"))?;
        ensure!(size >= DAX_PAGE_SIZE, "cell {cell} has disk size {size} < 4 KiB");
        Ok(Self { blocks, size, read_only, _owner: Some(Box::new(client)) })
    }

    /// Opens an immutable bucket-backed cell version strictly read-only without mutating the
    /// bucket or fencing any live writer (for inspecting hotbed / production cells).
    pub fn open_version(
        cell: CellId,
        version: u64,
        bucket: Option<&str>,
        config_dir: Option<&Path>,
    ) -> Result<Self> {
        let mut resolved_bucket = bucket.map(str::to_owned);
        if let Some(cfg_dir) = config_dir {
            let from_cfg = apply_cladefs_config_dir(cfg_dir)?;
            if resolved_bucket.is_none() {
                resolved_bucket = from_cfg;
            }
        }
        let bucket_url = resolved_bucket
            .or_else(|| std::env::var("CLADEFSD_BUCKET").ok().filter(|s| !s.is_empty()))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "cladefs://version requires ?bucket=<url>, ?config=<dir>, or CLADEFSD_BUCKET"
                )
            })?;

        let tmp = tempfile::Builder::new()
            .prefix("cladefs-fskit-ver-")
            .tempdir()
            .context("creating temporary directory for read-only cell version")?;
        let ver_dir = tmp.path().join("cell");

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("cladefs-fskit-ver")
            .build()
            .context("starting tokio runtime for bucket cell version")?;
        let host = Host::new();
        let desc = local_cell::Description {
            block_size: cladefs_core::open_cell::OpenCell::BLOCK_SIZE,
            capacity: u64::from(cladefs_core::open_cell::OpenCell::BLOCK_SIZE),
            cell,
        };
        cladefs_core::open_cell::OpenCell::create_at_version_with_on(
            &host,
            &ver_dir,
            (&bucket_url, bucket_cell::cell::Kind::Disk),
            desc,
            version,
            || Ok(()),
        )
        .map_err(|e| {
            anyhow::anyhow!("creating version dir for {cell}@{version} in {bucket_url}: {e:#}")
        })?;

        let storage = rt.block_on(Storage::open_on(&host, &ver_dir)).with_context(|| {
            format!("opening immutable version {cell}@{version} in {bucket_url}")
        })?;
        let device = storage.into_device();
        let opts = block_device::Options { max_extent_blocks: MAX_EXTENT_BLOCKS };
        let blocks = BlockDevice::open_read_only(device, opts).map_err(|e| {
            anyhow::anyhow!("opening read-only BlockDevice for {cell}@{version}: {e:#}")
        })?;
        let size = blocks.size().map_err(|e| {
            anyhow::anyhow!("querying BlockDevice size for {cell}@{version}: {e:#}")
        })?;
        ensure!(size >= DAX_PAGE_SIZE, "cell {cell}@{version} has disk size {size} < 4 KiB");
        Ok(Self { blocks, size, read_only: true, _owner: Some(Box::new((host, rt, tmp))) })
    }
}

// Process-wide lock serializing env-var setup for `cladefsd.env`/`cladefsd.toml` outside madsim.
static CONFIG_ENV_LOCK: Mutex<()> = Mutex::new(());

fn apply_cladefs_config_dir(dir: &Path) -> Result<Option<String>> {
    let _guard = CONFIG_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut bucket_url: Option<String> = None;

    let env_path = dir.join("secrets").join("cladefsd.env");
    if env_path.is_file() {
        let text = std::fs::read_to_string(&env_path)
            .with_context(|| format!("reading {}", env_path.display()))?;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let k = k.trim();
                let v = v.trim().trim_matches('"').trim_matches('\'');
                if !k.is_empty() {
                    if k == "CLADEFSD_BUCKET" && !v.is_empty() {
                        bucket_url = Some(v.to_owned());
                    }
                    // SAFETY: Serialized by `CONFIG_ENV_LOCK` before opening the bucket client.
                    unsafe {
                        std::env::set_var(k, v);
                    }
                }
            }
        }
    }

    let toml_path = dir.join("cladefsd.toml");
    if toml_path.is_file() {
        let text = std::fs::read_to_string(&toml_path)
            .with_context(|| format!("reading {}", toml_path.display()))?;
        let mut section = "";
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                section = line.trim_matches(|c| c == '[' || c == ']').trim();
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let k = k.trim();
                let v = v.trim().trim_matches('"').trim_matches('\'');
                match (section, k) {
                    ("bucket", "url") if !v.is_empty() => bucket_url = Some(v.to_owned()),
                    ("kms", "master_key_file") if !v.is_empty() => {
                        // Prefer `<dir>/secrets/master-key` relative to the granted config dir when
                        // the recorded path points there (keeps App Sandbox security-scoped access).
                        let rel = dir.join("secrets").join(
                            Path::new(v)
                                .file_name()
                                .unwrap_or_else(|| std::ffi::OsStr::new("master-key")),
                        );
                        let chosen = if rel.is_file() { rel } else { PathBuf::from(v) };
                        // SAFETY: Serialized by `CONFIG_ENV_LOCK` before opening the bucket client.
                        unsafe {
                            std::env::set_var("CLADEFS_MASTER_KEY_FILE", &chosen);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    if std::env::var_os("CLADEFSD_PART_CACHE").is_none() {
        let cache_dir = std::env::temp_dir().join("cladefs-fskit-part-cache");
        let _ = std::fs::create_dir_all(&cache_dir);
        // SAFETY: Serialized by `CONFIG_ENV_LOCK` before opening the bucket client.
        unsafe {
            std::env::set_var("CLADEFSD_PART_CACHE", &cache_dir);
        }
    }

    Ok(bucket_url)
}

impl BlockBacking for CladefsCellBacking {
    fn disk_size(&self) -> u64 {
        self.size
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if offset >= self.size {
            buf.fill(0);
            return Ok(());
        }
        let readable = ((self.size - offset) as usize).min(buf.len());
        self.blocks
            .read(offset, &mut buf[..readable])
            .map_err(|e| io::Error::other(format!("BlockDevice::read({offset:#x}): {e:#}")))?;
        if readable < buf.len() {
            buf[readable..].fill(0);
        }
        Ok(())
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        self.blocks
            .write(offset, data)
            .map_err(|e| io::Error::other(format!("BlockDevice::write({offset:#x}): {e:#}")))
    }

    fn flush(&self) -> io::Result<()> {
        if self.read_only {
            return Ok(());
        }
        self.blocks.flush().map_err(|e| io::Error::other(format!("BlockDevice::flush: {e:#}")))
    }

    fn discard(&self, offset: u64, len: u64) -> io::Result<()> {
        if self.read_only {
            return Ok(());
        }
        self.blocks
            .discard(offset, len)
            .map_err(|e| io::Error::other(format!("BlockDevice::discard: {e:#}")))
    }
}

/// Opens a [`ResourceTarget`] as a [`BlockBacking`].
pub fn open_target(target: &ResourceTarget, read_only: bool) -> Result<Arc<dyn BlockBacking>> {
    match target {
        ResourceTarget::File(path) => Ok(Arc::new(FileBacking::open(path, read_only)?)),
        ResourceTarget::CladefsDir { dir } => {
            Ok(Arc::new(CladefsCellBacking::open_dir(dir, read_only)?))
        }
        ResourceTarget::CladefsSocket { socket, cell } => {
            Ok(Arc::new(CladefsCellBacking::open_socket(socket, *cell, read_only)?))
        }
        ResourceTarget::CladefsVersion { cell, version, bucket, config_dir } => {
            Ok(Arc::new(CladefsCellBacking::open_version(
                *cell,
                *version,
                bucket.as_deref(),
                config_dir.as_deref(),
            )?))
        }
    }
}
