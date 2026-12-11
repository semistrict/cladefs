// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Mounted FSKit volume backed by an in-process V8 `unkernel` running `cladefs-lisafsd` over
//! `AF_VSOCK` (or an external Unix-socket LISAFS proxy for split-process helper mode).

use crate::backing::BlockBacking;
use crate::errno::{
    LINUX_AT_REMOVEDIR, LINUX_O_RDONLY, LINUX_O_RDWR, LINUX_O_TRUNC, POSIX_S_IFDIR, POSIX_S_IFLNK,
    POSIX_S_IFMT, POSIX_S_IFREG,
};
use crate::lisafs_client::{FsResult, LisafsClient};
use anyhow::{Context, Result, bail, ensure};
use cladefs_lisafs_guest::DEFAULT_VSOCK_PORT;
use cladefs_lisafs_guest::wire::{
    CreateCommon, Dirent64, Fdid, NO_GID, NO_UID, SetStatReq, StatFs, Statx, WALK_SUCCESS,
};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};
use unkernel_host::{BlockDisk, ConsoleSink, CpioBuilder, UnkernelVm, VmConfig, VsockStream};

struct BackingBlockDisk {
    backing: Arc<dyn BlockBacking>,
    read_only: bool,
}

impl BlockDisk for BackingBlockDisk {
    fn size(&self) -> u64 {
        self.backing.disk_size()
    }

    fn read_only(&self) -> bool {
        self.read_only || self.backing.read_only()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        self.backing.read_at(offset, buf)
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> std::io::Result<()> {
        if self.read_only() {
            return Err(std::io::Error::from_raw_os_error(libc::EROFS));
        }
        self.backing.write_at(offset, data)
    }

    fn flush(&self) -> std::io::Result<()> {
        if self.read_only() {
            return Ok(());
        }
        self.backing.flush()
    }

    fn discard(&self, offset: u64, len: u64) -> std::io::Result<()> {
        if self.read_only() {
            return Ok(());
        }
        self.backing.discard(offset, len)
    }
}

/// FSKit's reserved root directory item identifier (`FSItem.Identifier.rootDirectory = 2`).
pub const FSKIT_ROOT_ID: u64 = 2;

/// First dynamically assigned FSKit item identifier (above FSKit's reserved 0..=2).
const FIRST_DYNAMIC_ITEM_ID: u64 = 3;

const BOOT_READY_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONSOLE_TAIL: usize = 8192;

/// Prefix Linux requires for user-space extended attributes on ext4/xfs/btrfs.
const LINUX_USER_XATTR_PREFIX: &[u8] = b"user.";

/// Runtime configuration for booting an in-process `unkernel` volume.
#[derive(Clone, Debug)]
pub struct MountConfig {
    /// Path to `unkernel.wasm` (Linux 7.3 Wasm64 kernel).
    pub kernel_path: PathBuf,
    /// Path to static `aarch64` Linux `cladefs-lisafsd` binary (used as PID 1 `/init`).
    pub lisafsd_path: PathBuf,
    /// Optional on-disk V8 compiled Wasm module cache file for ~90ms warm boots.
    pub wasm_cache_path: Option<PathBuf>,
    /// Guest RAM in MiB (default: 256).
    pub memory_mib: u64,
    /// Mount read-only.
    pub read_only: bool,
}

impl MountConfig {
    pub fn new(kernel_path: PathBuf, lisafsd_path: PathBuf) -> Self {
        Self { kernel_path, lisafsd_path, wasm_cache_path: None, memory_mib: 256, read_only: false }
    }
}

/// Captures guest console output and wakes the host immediately when `cladefs-lisafsd` prints its
/// readiness line (`cladefs-lisafsd: ready vsock:`).
struct ConsoleReadySignal {
    needle: String,
    state: Mutex<ConsoleReadyState>,
    cv: Condvar,
}

struct ConsoleReadyState {
    tail: String,
    ready: bool,
    exited: bool,
}

impl ConsoleReadySignal {
    fn new(needle: String) -> Arc<Self> {
        Arc::new(Self {
            needle,
            state: Mutex::new(ConsoleReadyState {
                tail: String::new(),
                ready: false,
                exited: false,
            }),
            cv: Condvar::new(),
        })
    }

    fn wait(&self, vm: &UnkernelVm, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !st.ready {
            if let Some(exit) = vm.exit_result() {
                bail!("unkernel guest exited before ready ({exit:?}); console:\n{}", st.tail);
            }
            if st.exited {
                bail!("unkernel console closed before ready; console:\n{}", st.tail);
            }
            let now = Instant::now();
            if now >= deadline {
                bail!("timed out waiting for unkernel guest readiness; console:\n{}", st.tail);
            }
            let wait_for = (deadline - now).min(Duration::from_millis(50));
            let (guard, _) = self.cv.wait_timeout(st, wait_for).unwrap_or_else(|e| e.into_inner());
            st = guard;
        }
        Ok(())
    }

    fn tail(&self) -> String {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).tail.clone()
    }
    fn on_output(&self, bytes: &[u8]) {
        let text = String::from_utf8_lossy(bytes);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.tail.push_str(&text);
        if st.tail.len() > MAX_CONSOLE_TAIL {
            let drain = st.tail.len() - MAX_CONSOLE_TAIL;
            let split = st.tail.ceil_char_boundary(drain);
            st.tail.drain(..split);
        }
        if !st.ready && st.tail.contains(&self.needle) {
            st.ready = true;
            self.cv.notify_all();
        }
    }

    fn into_sink(self: &Arc<Self>) -> ConsoleSink {
        let this = Arc::clone(self);
        Arc::new(move |bytes: &[u8]| this.on_output(bytes))
    }
}

/// Type-erased bidirectional byte stream (`VsockStream` for in-process `unkernel` or `UnixStream`
/// for split-process helper mode).
enum ClientStream {
    Vsock(VsockStream),
    Unix(UnixStream),
}

impl Read for ClientStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Vsock(s) => s.read(buf),
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for ClientStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Vsock(s) => s.write(buf),
            Self::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Vsock(s) => s.flush(),
            Self::Unix(s) => s.flush(),
        }
    }
}

/// Validates that `bytes` looks like a 64-bit little-endian AArch64 ELF binary (`EM_AARCH64`).
fn validate_aarch64_elf(bytes: &[u8], path: &Path) -> Result<()> {
    ensure!(
        bytes.len() >= 20
            && &bytes[0..4] == b"\x7fELF"
            && bytes[4] == 2 // ELFCLASS64
            && bytes[5] == 1 // ELFDATA2LSB
            && u16::from_le_bytes([bytes[18], bytes[19]]) == 183, // EM_AARCH64
        "{} is not an aarch64 Linux ELF binary (build //crates/cladefs_lisafs_guest:cladefs-lisafsd with --config=musl-aarch64)",
        path.display()
    );
    Ok(())
}

/// Builds the minimal PID-1 `newc` CPIO initramfs containing only `/dev`, `/proc`, `/mnt/cell`,
/// and `/init` (`cladefs-lisafsd`).
fn build_pid1_initrd(lisafsd_bytes: &[u8]) -> Result<Vec<u8>> {
    let mut cpio = CpioBuilder::new();
    cpio.add_dir("dev", 0o755)?;
    cpio.add_dir("proc", 0o755)?;
    cpio.add_dir("mnt", 0o755)?;
    cpio.add_dir("mnt/cell", 0o755)?;
    cpio.add_file("init", 0o755, lisafsd_bytes)?;
    Ok(cpio.finish())
}

#[derive(Debug)]
struct ItemEntry {
    control_fd: Fdid,
    open_ro: Option<Fdid>,
    open_rw: Option<Fdid>,
    /// Linux inode number `(dev_major, dev_minor, ino)` key for hardlink deduplication.
    ino_key: (u32, u32, u64),
    file_type: u16,
}

struct SessionState {
    client: LisafsClient<ClientStream>,
    items: HashMap<u64, ItemEntry>,
    ino_to_id: HashMap<(u32, u32, u64), u64>,
    next_id: u64,
    unmounted: bool,
}

impl SessionState {
    fn register_inode(&mut self, control_fd: Fdid, stat: &Statx) -> (u64, Option<Fdid>) {
        let key = (stat.dev_major, stat.dev_minor, stat.ino);
        if let Some(&existing_id) = self.ino_to_id.get(&key) {
            // Item already tracked (e.g., hardlink or repeated lookup); return existing ID and
            // tell the caller to close the duplicate control_fd.
            let dup = if self.items.get(&existing_id).is_some_and(|e| e.control_fd != control_fd) {
                Some(control_fd)
            } else {
                None
            };
            return (existing_id, dup);
        }
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let file_type = stat.mode & POSIX_S_IFMT;
        self.items.insert(
            id,
            ItemEntry { control_fd, open_ro: None, open_rw: None, ino_key: key, file_type },
        );
        self.ino_to_id.insert(key, id);
        (id, None)
    }

    fn control_fd(&self, item_id: u64) -> FsResult<Fdid> {
        if self.unmounted {
            return Err(libc::ENXIO);
        }
        self.items.get(&item_id).map(|e| e.control_fd).ok_or(libc::ENOENT)
    }

    fn ensure_open_fd(&mut self, item_id: u64, writable: bool) -> FsResult<Fdid> {
        if self.unmounted {
            return Err(libc::ENXIO);
        }
        let (control_fd, existing, is_dir) = {
            let entry = self.items.get(&item_id).ok_or(libc::ENOENT)?;
            let fd = if writable { entry.open_rw } else { entry.open_rw.or(entry.open_ro) };
            (entry.control_fd, fd, entry.file_type == POSIX_S_IFDIR)
        };
        if let Some(fd) = existing {
            return Ok(fd);
        }
        if writable && is_dir {
            return Err(libc::EISDIR);
        }
        let flags = if writable { LINUX_O_RDWR } else { LINUX_O_RDONLY };
        let open_fd = self.client.open_at(control_fd, flags)?;
        if let Some(entry) = self.items.get_mut(&item_id) {
            if writable {
                entry.open_rw = Some(open_fd);
            } else {
                entry.open_ro = Some(open_fd);
            }
        }
        Ok(open_fd)
    }

    fn all_open_rw_fds(&self) -> Vec<Fdid> {
        self.items.values().filter_map(|e| e.open_rw).collect()
    }
}

/// Attributes returned to FSKit / callers for any mounted item.
#[derive(Debug, Clone, Copy)]
pub struct ItemAttr {
    pub item_id: u64,
    pub stat: Statx,
}

/// Directory entry returned by [`MountedVolume::readdir`].
#[derive(Debug, Clone)]
pub struct DirEntry {
    pub item_id: u64,
    pub name: Vec<u8>,
    pub d_type: u8,
    pub cookie: u64,
}

/// Bounded metadata cache for immutable read-only volumes. Checked under a shared `RwLock` before
/// taking [`MountedVolume::state`] so Finder's repeated `getattr`, `lookup` (including `.DS_Store`
/// and `._*` misses), `readdir`, `readlink`, and `getxattr`/`listxattr` probes never block on V8.
const RO_CACHE_MAX_ITEMS: usize = 65_536;
const RO_CACHE_MAX_DIRS: usize = 4_096;

#[derive(Default)]
struct CachedDir {
    entries: Vec<DirEntry>,
    names: HashSet<Vec<u8>>,
}

#[derive(Default)]
struct RoMetaCache {
    statfs: Option<StatFs>,
    attrs: HashMap<u64, Statx>,
    lookups: HashMap<(u64, Vec<u8>), FsResult<ItemAttr>>,
    dirs: HashMap<u64, CachedDir>,
    symlinks: HashMap<u64, Vec<u8>>,
    xattr_lists: HashMap<u64, Vec<Vec<u8>>>,
    xattrs: HashMap<(u64, Vec<u8>), FsResult<Vec<u8>>>,
}

impl RoMetaCache {
    fn clear(&mut self) {
        self.statfs = None;
        self.attrs.clear();
        self.lookups.clear();
        self.dirs.clear();
        self.symlinks.clear();
        self.xattr_lists.clear();
        self.xattrs.clear();
    }

    fn evict_item(&mut self, item_id: u64) {
        self.attrs.remove(&item_id);
        self.dirs.remove(&item_id);
        self.symlinks.remove(&item_id);
        self.xattr_lists.remove(&item_id);
        self.xattrs.retain(|(id, _), _| *id != item_id);
        self.lookups.retain(|(dir_id, _), res| {
            *dir_id != item_id && !matches!(res, Ok(attr) if attr.item_id == item_id)
        });
    }
}

#[cfg(target_os = "macos")]
const HOST_ENOATTR: i32 = libc::ENOATTR;
#[cfg(not(target_os = "macos"))]
const HOST_ENOATTR: i32 = libc::ENODATA;

/// Live mounted volume bridging FSKit calls to `cladefs-lisafsd` inside an in-process `UnkernelVm`
/// (or over a Unix-socket proxy).
pub struct MountedVolume {
    vm: Option<Arc<UnkernelVm>>,
    console: Option<Arc<ConsoleReadySignal>>,
    read_only: bool,
    ro_cache: Option<RwLock<RoMetaCache>>,
    state: Mutex<SessionState>,
}

impl MountedVolume {
    /// Boots an in-process V8 `unkernel` over `backing` and mounts the Linux filesystem inside it.
    pub fn mount_in_process(backing: Arc<dyn BlockBacking>, config: &MountConfig) -> Result<Self> {
        let read_only = config.read_only || backing.read_only();
        let kernel_bytes = std::fs::read(&config.kernel_path)
            .with_context(|| format!("reading kernel {}", config.kernel_path.display()))?;
        let lisafsd_bytes = std::fs::read(&config.lisafsd_path)
            .with_context(|| format!("reading lisafsd {}", config.lisafsd_path.display()))?;
        validate_aarch64_elf(&lisafsd_bytes, &config.lisafsd_path)?;
        let initrd = build_pid1_initrd(&lisafsd_bytes)?;

        let vsock_port = DEFAULT_VSOCK_PORT;
        let ready_needle = format!("cladefs-lisafsd: ready vsock:{vsock_port}");
        let console = ConsoleReadySignal::new(ready_needle);

        let ro_flag = if read_only { " --read-only" } else { "" };
        let cmdline = format!(
            "console=hvc0 quiet rdinit=/init -- --init-dev /dev/wda --root /mnt/cell --vsock {vsock_port}{ro_flag}"
        );

        let disk = BackingBlockDisk { backing, read_only };
        let mut vm_cfg = VmConfig::new(kernel_bytes);
        vm_cfg.initrd = Some(initrd);
        vm_cfg.cmdline = Some(cmdline);
        vm_cfg.memory_mib = config.memory_mib.max(64);
        vm_cfg.wasm_cache = config.wasm_cache_path.clone();
        vm_cfg.console_sink = Some(console.into_sink());
        vm_cfg.block.push(Box::new(disk));

        let vm = Arc::new(UnkernelVm::boot(vm_cfg).context("booting in-process unkernel")?);
        if let Err(err) = console.wait(&vm, BOOT_READY_TIMEOUT) {
            let _ = vm.stop(false);
            return Err(err);
        }

        let vsock = match vm.connect_vsock(vsock_port, CONNECT_TIMEOUT) {
            Ok(s) => s,
            Err(err) => {
                let tail = console.tail();
                let _ = vm.stop(false);
                return Err(err)
                    .with_context(|| format!("connecting vsock:{vsock_port}; console:\n{tail}"));
            }
        };

        Self::from_stream(ClientStream::Vsock(vsock), Some(vm), Some(console), read_only)
    }

    /// Connects to an already-running LISAFS Unix socket proxy (split-process helper fallback).
    pub fn mount_unix_proxy(socket_path: &Path, read_only: bool) -> Result<Self> {
        let stream = UnixStream::connect(socket_path)
            .with_context(|| format!("connecting to LISAFS proxy {}", socket_path.display()))?;
        Self::from_stream(ClientStream::Unix(stream), None, None, read_only)
    }

    fn from_stream(
        stream: ClientStream,
        vm: Option<Arc<UnkernelVm>>,
        console: Option<Arc<ConsoleReadySignal>>,
        read_only: bool,
    ) -> Result<Self> {
        let mut client = LisafsClient::new(stream);
        let mount_resp = client.mount().map_err(|errno| {
            anyhow::anyhow!("LISAFS Mount failed: {}", std::io::Error::from_raw_os_error(errno))
        })?;
        let root_stat = mount_resp.root.stat;
        let root_key = (root_stat.dev_major, root_stat.dev_minor, root_stat.ino);
        let mut items = HashMap::new();
        let mut ino_to_id = HashMap::new();
        items.insert(
            FSKIT_ROOT_ID,
            ItemEntry {
                control_fd: mount_resp.root.control_fd,
                open_ro: None,
                open_rw: None,
                ino_key: root_key,
                file_type: POSIX_S_IFDIR,
            },
        );
        ino_to_id.insert(root_key, FSKIT_ROOT_ID);

        let ro_cache = if read_only {
            let mut cache = RoMetaCache::default();
            cache.attrs.insert(FSKIT_ROOT_ID, root_stat);
            Some(RwLock::new(cache))
        } else {
            None
        };

        Ok(Self {
            vm,
            console,
            read_only,
            ro_cache,
            state: Mutex::new(SessionState {
                client,
                items,
                ino_to_id,
                next_id: FIRST_DYNAMIC_ITEM_ID,
                unmounted: false,
            }),
        })
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    pub fn console_tail(&self) -> String {
        self.console.as_ref().map_or_else(String::new, |c| c.tail())
    }

    pub fn statfs(&self) -> FsResult<StatFs> {
        if let Some(cache) = &self.ro_cache {
            if let Some(st) = cache.read().unwrap_or_else(|e| e.into_inner()).statfs {
                return Ok(st);
            }
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let root_fd = st.control_fd(FSKIT_ROOT_ID)?;
        let res = st.client.fstat_fs(root_fd)?;
        drop(st);
        if let Some(cache) = &self.ro_cache {
            cache.write().unwrap_or_else(|e| e.into_inner()).statfs = Some(res);
        }
        Ok(res)
    }

    pub fn getattr(&self, item_id: u64) -> FsResult<Statx> {
        if let Some(cache) = &self.ro_cache {
            if let Some(&stat) = cache.read().unwrap_or_else(|e| e.into_inner()).attrs.get(&item_id)
            {
                return Ok(stat);
            }
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let fd = st.control_fd(item_id)?;
        let stat = st.client.fstat(fd)?;
        drop(st);
        if let Some(cache) = &self.ro_cache {
            let mut w = cache.write().unwrap_or_else(|e| e.into_inner());
            if w.attrs.len() < RO_CACHE_MAX_ITEMS {
                w.attrs.insert(item_id, stat);
            }
        }
        Ok(stat)
    }

    pub fn setattr(&self, item_id: u64, mut req: SetStatReq) -> FsResult<Statx> {
        if self.read_only {
            return Err(libc::EROFS);
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let fd = st.control_fd(item_id)?;
        req.fd = fd;
        st.client.set_stat(&req)?;
        st.client.fstat(fd)
    }

    pub fn lookup(&self, dir_id: u64, name: &[u8]) -> FsResult<ItemAttr> {
        if name == b"." {
            let stat = self.getattr(dir_id)?;
            return Ok(ItemAttr { item_id: dir_id, stat });
        }
        if let Some(cache) = &self.ro_cache {
            let r = cache.read().unwrap_or_else(|e| e.into_inner());
            if let Some(&hit) = r.lookups.get(&(dir_id, name.to_vec())) {
                return hit;
            }
            if let Some(dir) = r.dirs.get(&dir_id)
                && !dir.names.contains(name)
            {
                return Err(libc::ENOENT);
            }
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let dir_fd = st.control_fd(dir_id)?;
        let res = st.client.walk(dir_fd, &[name]);
        let outcome = match res {
            Ok(w) if w.status == WALK_SUCCESS && !w.inodes.is_empty() => {
                let inode = w.inodes[0];
                let (item_id, dup_fd) = st.register_inode(inode.control_fd, &inode.stat);
                if let Some(dup) = dup_fd {
                    // Intentionally ignore duplicate close error on already-tracked inode.
                    let _ = st.client.close(&[dup]);
                }
                Ok(ItemAttr { item_id, stat: inode.stat })
            }
            Ok(_) => Err(libc::ENOENT),
            Err(errno) => Err(errno),
        };
        drop(st);
        if let Some(cache) = &self.ro_cache
            && matches!(outcome, Ok(_) | Err(libc::ENOENT))
        {
            let mut w = cache.write().unwrap_or_else(|e| e.into_inner());
            if w.lookups.len() < RO_CACHE_MAX_ITEMS {
                w.lookups.insert((dir_id, name.to_vec()), outcome);
            }
            if let Ok(attr) = outcome
                && w.attrs.len() < RO_CACHE_MAX_ITEMS
            {
                w.attrs.insert(attr.item_id, attr.stat);
            }
        }
        outcome
    }

    pub fn create_file(
        &self,
        dir_id: u64,
        name: &[u8],
        mode: u16,
        uid: u32,
        gid: u32,
    ) -> FsResult<ItemAttr> {
        if self.read_only {
            return Err(libc::EROFS);
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let dir_fd = st.control_fd(dir_id)?;
        let common = CreateCommon {
            dir_fd,
            uid: if uid == u32::MAX { NO_UID } else { uid },
            gid: if gid == u32::MAX { NO_GID } else { gid },
            mode: mode & 0o7777,
        };
        let (inode, open_fd) =
            st.client.open_create_at(common, LINUX_O_RDWR | LINUX_O_TRUNC, name)?;
        let (item_id, dup_fd) = st.register_inode(inode.control_fd, &inode.stat);
        if let Some(dup) = dup_fd {
            // Intentionally ignore duplicate control_fd cleanup.
            let _ = st.client.close(&[dup]);
        }
        if let Some(entry) = st.items.get_mut(&item_id) {
            if let Some(prev) = entry.open_rw.replace(open_fd) {
                let _ = st.client.close(&[prev]);
            }
        } else {
            let _ = st.client.close(&[open_fd]);
        }
        Ok(ItemAttr { item_id, stat: inode.stat })
    }

    pub fn mkdir(
        &self,
        dir_id: u64,
        name: &[u8],
        mode: u16,
        uid: u32,
        gid: u32,
    ) -> FsResult<ItemAttr> {
        if self.read_only {
            return Err(libc::EROFS);
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let dir_fd = st.control_fd(dir_id)?;
        let common = CreateCommon {
            dir_fd,
            uid: if uid == u32::MAX { NO_UID } else { uid },
            gid: if gid == u32::MAX { NO_GID } else { gid },
            mode: mode & 0o7777,
        };
        let inode = st.client.mkdir_at(common, name)?;
        let (item_id, dup_fd) = st.register_inode(inode.control_fd, &inode.stat);
        if let Some(dup) = dup_fd {
            let _ = st.client.close(&[dup]);
        }
        Ok(ItemAttr { item_id, stat: inode.stat })
    }

    pub fn symlink(
        &self,
        dir_id: u64,
        name: &[u8],
        target: &[u8],
        uid: u32,
        gid: u32,
    ) -> FsResult<ItemAttr> {
        if self.read_only {
            return Err(libc::EROFS);
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let dir_fd = st.control_fd(dir_id)?;
        let inode = st.client.symlink_at(
            dir_fd,
            if uid == u32::MAX { NO_UID } else { uid },
            if gid == u32::MAX { NO_GID } else { gid },
            name,
            target,
        )?;
        let (item_id, dup_fd) = st.register_inode(inode.control_fd, &inode.stat);
        if let Some(dup) = dup_fd {
            let _ = st.client.close(&[dup]);
        }
        Ok(ItemAttr { item_id, stat: inode.stat })
    }

    pub fn readlink(&self, item_id: u64) -> FsResult<Vec<u8>> {
        if let Some(cache) = &self.ro_cache {
            if let Some(target) =
                cache.read().unwrap_or_else(|e| e.into_inner()).symlinks.get(&item_id)
            {
                return Ok(target.clone());
            }
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let fd = st.control_fd(item_id)?;
        let target = st.client.read_link_at(fd)?;
        drop(st);
        if let Some(cache) = &self.ro_cache {
            let mut w = cache.write().unwrap_or_else(|e| e.into_inner());
            if w.symlinks.len() < RO_CACHE_MAX_ITEMS {
                w.symlinks.insert(item_id, target.clone());
            }
        }
        Ok(target)
    }

    pub fn link(&self, dir_id: u64, target_id: u64, name: &[u8]) -> FsResult<ItemAttr> {
        if self.read_only {
            return Err(libc::EROFS);
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let dir_fd = st.control_fd(dir_id)?;
        let target_fd = st.control_fd(target_id)?;
        let inode = st.client.link_at(dir_fd, target_fd, name)?;
        let (item_id, dup_fd) = st.register_inode(inode.control_fd, &inode.stat);
        if let Some(dup) = dup_fd {
            let _ = st.client.close(&[dup]);
        }
        Ok(ItemAttr { item_id, stat: inode.stat })
    }

    pub fn unlink(&self, dir_id: u64, name: &[u8], is_dir: bool) -> FsResult<()> {
        if self.read_only {
            return Err(libc::EROFS);
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let dir_fd = st.control_fd(dir_id)?;
        let flags = if is_dir { LINUX_AT_REMOVEDIR } else { 0 };
        st.client.unlink_at(dir_fd, name, flags)
    }

    pub fn rename(
        &self,
        old_dir_id: u64,
        old_name: &[u8],
        new_dir_id: u64,
        new_name: &[u8],
    ) -> FsResult<()> {
        if self.read_only {
            return Err(libc::EROFS);
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let old_dir = st.control_fd(old_dir_id)?;
        let new_dir = st.control_fd(new_dir_id)?;
        st.client.rename_at(old_dir, old_name, new_dir, new_name, 0)
    }

    pub fn read(&self, item_id: u64, offset: u64, dst: &mut [u8]) -> FsResult<usize> {
        if dst.is_empty() {
            return Ok(0);
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let open_fd = st.ensure_open_fd(item_id, false)?;
        st.client.pread(open_fd, offset, dst)
    }

    pub fn write(&self, item_id: u64, offset: u64, src: &[u8]) -> FsResult<usize> {
        if self.read_only {
            return Err(libc::EROFS);
        }
        if src.is_empty() {
            return Ok(0);
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let open_fd = st.ensure_open_fd(item_id, true)?;
        st.client.pwrite(open_fd, offset, src)
    }

    /// Reads all non-`.`/`..` entries of `dir_id` (assigning stable FSKit item IDs for entries
    /// already in the inode table, or synthetic IDs for unwalked entries so FSKit `readdir` works
    /// cleanly).
    pub fn readdir(&self, dir_id: u64) -> FsResult<Vec<DirEntry>> {
        if let Some(cache) = &self.ro_cache {
            if let Some(dir) = cache.read().unwrap_or_else(|e| e.into_inner()).dirs.get(&dir_id) {
                return Ok(dir.entries.clone());
            }
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let open_fd = st.ensure_open_fd(dir_id, false)?;
        let mut all: Vec<Dirent64> = Vec::new();
        let mut first = true;
        loop {
            // Negative count resets directory cursor to 0 on the first batch.
            let req = if first { -65536 } else { 65536 };
            first = false;
            let batch = st.client.getdents64(open_fd, req)?;
            if batch.is_empty() {
                break;
            }
            all.extend(batch);
        }

        let mut out = Vec::with_capacity(all.len());
        let mut cookie: u64 = 1;
        for d in all {
            if d.name == b"." || d.name == b".." {
                continue;
            }
            let key = (d.dev_major, d.dev_minor, d.ino);
            let item_id = if let Some(&id) = st.ino_to_id.get(&key) {
                id
            } else {
                // Use a deterministic non-reserved item ID derived from Linux `ino` when not yet
                // walked; `lookup()` will register the real `control_fd`.
                if d.ino >= FIRST_DYNAMIC_ITEM_ID { d.ino } else { d.ino.saturating_add(1 << 48) }
            };
            out.push(DirEntry { item_id, name: d.name, d_type: d.d_type, cookie });
            cookie = cookie.saturating_add(1);
        }
        drop(st);
        if let Some(cache) = &self.ro_cache {
            let mut w = cache.write().unwrap_or_else(|e| e.into_inner());
            if w.dirs.len() < RO_CACHE_MAX_DIRS {
                let names = out.iter().map(|e| e.name.clone()).collect();
                w.dirs.insert(dir_id, CachedDir { entries: out.clone(), names });
            }
        }
        Ok(out)
    }

    pub fn reclaim(&self, item_id: u64) {
        if item_id == FSKIT_ROOT_ID {
            return;
        }
        if let Some(cache) = &self.ro_cache {
            cache.write().unwrap_or_else(|e| e.into_inner()).evict_item(item_id);
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = st.items.remove(&item_id) else {
            return;
        };
        st.ino_to_id.remove(&entry.ino_key);
        let mut to_close = Vec::with_capacity(3);
        to_close.push(entry.control_fd);
        if let Some(fd) = entry.open_ro {
            to_close.push(fd);
        }
        if let Some(fd) = entry.open_rw {
            to_close.push(fd);
        }
        if !st.unmounted {
            // Best-effort guest FD release during kernel vnode reclaim.
            let _ = st.client.close(&to_close);
        }
    }

    pub fn getxattr(&self, item_id: u64, macos_name: &[u8]) -> FsResult<Vec<u8>> {
        if let Some(cache) = &self.ro_cache {
            let r = cache.read().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = r.xattrs.get(&(item_id, macos_name.to_vec())) {
                return hit.clone();
            }
            if let Some(list) = r.xattr_lists.get(&item_id)
                && !list.iter().any(|n| n.as_slice() == macos_name)
            {
                return Err(HOST_ENOATTR);
            }
        }
        let linux_name = to_linux_xattr_name(macos_name);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let fd = st.control_fd(item_id)?;
        let res = st.client.fget_xattr(fd, &linux_name, 0);
        drop(st);
        if let Some(cache) = &self.ro_cache
            && (res.is_ok() || res == Err(HOST_ENOATTR) || res == Err(libc::ENOTSUP))
        {
            let mut w = cache.write().unwrap_or_else(|e| e.into_inner());
            if w.xattrs.len() < RO_CACHE_MAX_ITEMS {
                w.xattrs.insert((item_id, macos_name.to_vec()), res.clone());
            }
        }
        res
    }

    pub fn setxattr(
        &self,
        item_id: u64,
        macos_name: &[u8],
        value: &[u8],
        linux_flags: u32,
    ) -> FsResult<()> {
        if self.read_only {
            return Err(libc::EROFS);
        }
        let linux_name = to_linux_xattr_name(macos_name);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let fd = st.control_fd(item_id)?;
        st.client.fset_xattr(fd, &linux_name, value, linux_flags)
    }

    pub fn removexattr(&self, item_id: u64, macos_name: &[u8]) -> FsResult<()> {
        if self.read_only {
            return Err(libc::EROFS);
        }
        let linux_name = to_linux_xattr_name(macos_name);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let fd = st.control_fd(item_id)?;
        st.client.fremove_xattr(fd, &linux_name)
    }

    pub fn listxattr(&self, item_id: u64) -> FsResult<Vec<Vec<u8>>> {
        if let Some(cache) = &self.ro_cache {
            if let Some(list) =
                cache.read().unwrap_or_else(|e| e.into_inner()).xattr_lists.get(&item_id)
            {
                return Ok(list.clone());
            }
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let fd = st.control_fd(item_id)?;
        let raw = st.client.flist_xattr(fd, 0)?;
        drop(st);
        let list: Vec<Vec<u8>> =
            raw.into_iter().filter_map(|n| from_linux_xattr_name(&n)).collect();
        if let Some(cache) = &self.ro_cache {
            let mut w = cache.write().unwrap_or_else(|e| e.into_inner());
            if w.xattr_lists.len() < RO_CACHE_MAX_ITEMS {
                w.xattr_lists.insert(item_id, list.clone());
            }
        }
        Ok(list)
    }

    /// Flushes all open writable guest FDs to the guest filesystem (and commits dirty DAX pages
    /// when backed by an in-process VM).
    pub fn sync(&self) -> FsResult<()> {
        if self.read_only {
            return Ok(());
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.unmounted {
            return Err(libc::ENXIO);
        }
        let open_fds = st.all_open_rw_fds();
        if !open_fds.is_empty() {
            st.client.fsync(&open_fds)?;
        }
        Ok(())
    }

    /// Cleanly syncs, unmounts the guest filesystem via `MID_INTERNAL_SHUTDOWN`, and stops the
    /// in-process `UnkernelVm` committing all dirty pages to the backing store.
    pub fn unmount(&self) -> FsResult<()> {
        if let Some(cache) = &self.ro_cache {
            cache.write().unwrap_or_else(|e| e.into_inner()).clear();
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.unmounted {
            return Ok(());
        }
        st.unmounted = true;

        let mut all_fds = Vec::new();
        for entry in st.items.values() {
            if let Some(fd) = entry.open_ro {
                all_fds.push(fd);
            }
            if let Some(fd) = entry.open_rw {
                all_fds.push(fd);
            }
            all_fds.push(entry.control_fd);
        }
        st.items.clear();
        st.ino_to_id.clear();

        if !all_fds.is_empty() {
            // Best-effort close before shutdown RPC.
            let _ = st.client.close(&all_fds);
        }
        let shutdown_res = if self.vm.is_some() { st.client.internal_shutdown() } else { Ok(()) };
        drop(st);

        if let Some(vm) = &self.vm {
            vm.stop(!self.read_only).map_err(|err| {
                log::error!("cladefs_fskit: UnkernelVm::stop failed: {err:#}");
                libc::EIO
            })?;
        }
        shutdown_res
    }
}

impl Drop for MountedVolume {
    fn drop(&mut self) {
        // Ensure guest unmount + DAX commit runs even if caller dropped without calling `unmount`.
        let _ = self.unmount();
    }
}

/// Maps a macOS xattr name (e.g. `com.apple.FinderInfo`) into Linux's `user.*` namespace.
pub(crate) fn to_linux_xattr_name(macos_name: &[u8]) -> Vec<u8> {
    if macos_name.starts_with(LINUX_USER_XATTR_PREFIX) {
        macos_name.to_vec()
    } else {
        let mut out = Vec::with_capacity(LINUX_USER_XATTR_PREFIX.len() + macos_name.len());
        out.extend_from_slice(LINUX_USER_XATTR_PREFIX);
        out.extend_from_slice(macos_name);
        out
    }
}

/// Maps a Linux `user.*` xattr name back to a bare macOS xattr name (ignoring non-`user.` attrs).
pub(crate) fn from_linux_xattr_name(linux_name: &[u8]) -> Option<Vec<u8>> {
    linux_name.strip_prefix(LINUX_USER_XATTR_PREFIX).filter(|s| !s.is_empty()).map(|s| s.to_vec())
}

/// Helper for mapping Linux `mode & S_IFMT` to FSKit item type constants (`1=file, 2=dir, 3=symlink`).
pub fn mode_to_fskit_type(mode: u16) -> u32 {
    match mode & POSIX_S_IFMT {
        POSIX_S_IFREG => 1,
        POSIX_S_IFDIR => 2,
        POSIX_S_IFLNK => 3,
        _ => 0,
    }
}
