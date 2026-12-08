// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! External `cladefsd` VM-socket DAX backing device for `unkernel_host` (board 16864).
//!
//! Connects to `cladefsd`'s existing tenant VM socket via `cladefs_wire::DaemonConnection` /
//! `CellClient` + `CustomStage` (the exact same untrusted wire boundary Firecracker uses) and
//! maps `cladefsd`'s shared read-only tenant slab arenas directly into `v8_wasm`'s `memory64`
//! DAX window with zero changes to `cladefsd`.

use anyhow::{Context, Result, bail, ensure};
use block_device::{BlockDevice, Contents};
use cladefs_core::dax::{Anew, Private};
use cladefs_core::pages::{ArenaId, PhysLocation};
use cladefs_core::{CellId, MappingContents, WindowMapping, slabs};
use cladefs_wire::{CellClient, CustomStage, DaemonConnection, DaemonDevice};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use storage_device::DeviceHolder;
use unkernel_host::{
    DAX_DEFAULT_BASE, DAX_PAGE_SIZE, DAX_SECTION_SIZE, DAX_SUBSECTION_SIZE, DaxDevice,
    DaxMemoryLayout,
};
use v8_wasm::{DaxOptions, Isolate, WasmMemory};

/// Maximum blocks per `BlockDevice` extent (512 * 4 KiB = 2 MiB, matching `cladefsd` `F_DISK`).
const MAX_EXTENT_BLOCKS: u32 = 512;

/// Demand-fault coalescing window size (64 KiB).
const FAULT_CHUNK_BYTES: u64 = 64 * 1024;

#[derive(Default)]
struct StageState {
    /// Host pages currently backed by a shared `cladefsd` arena FD (`hp_idx = window_off / host_ps`).
    mapped_hps: HashMap<u64, PhysLocation>,
    /// Host pages holding private anonymous/COW bytes (never overwritten by `STAGE_MAP` until
    /// explicitly released on `Private::End` or cleared before a fresh `map_many_warm`).
    private_hps: HashSet<u64>,
    released: bool,
}

/// Forces an atomic OS copy-on-write break away from `arena_fd` on a host-page-aligned `MAP_PRIVATE`
/// window page without unmapping it underneath an in-flight Wasm load or clobbering concurrent
/// writes. Propagates any `mprotect` failure so `cladefsd` never receives `Made::Ack` for an
/// unrevoked arena mapping.
fn force_cow_break(dest: *mut u8, host_ps: u64, read_only: bool) -> std::io::Result<()> {
    if read_only {
        // SAFETY: `dest` is host-page-aligned (8-byte aligned) and mapped `MAP_PRIVATE`.
        unsafe {
            if libc::mprotect(
                dest.cast::<c_void>(),
                host_ps as usize,
                libc::PROT_READ | libc::PROT_WRITE,
            ) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            (*dest.cast::<AtomicU64>()).fetch_or(0, Ordering::SeqCst);
            if libc::mprotect(dest.cast::<c_void>(), host_ps as usize, libc::PROT_READ) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
    } else {
        // SAFETY: `dest` is host-page-aligned (8-byte aligned) and mapped `PROT_READ|PROT_WRITE|MAP_PRIVATE`.
        unsafe {
            (*dest.cast::<AtomicU64>()).fetch_or(0, Ordering::SeqCst);
        }
    }
    Ok(())
}

struct ExternalDaxState {
    client: Arc<CellClient>,
    blocks: Arc<BlockDevice>,
    base_ptr: *mut u8,
    ram_limit: u64,
    phys_base: u64,
    disk_size: u64,
    host_ps: u64,
    read_only: bool,
    state_table: Box<[AtomicU8]>,
    dirty_list: Box<[AtomicU32]>,
    dirty_count: Box<AtomicU32>,
    dirty_cap: u32,
    stage: OnceLock<Arc<GoferCustomStage>>,
    fault_lock: Mutex<()>,
    fatal_err: Mutex<Option<String>>,
}

// SAFETY: `ExternalDaxState` synchronizes faults/commits with `fault_lock`, uses atomics for
// V8's `state_table`/`dirty_list`/`dirty_count`, and `base_ptr` remains valid until
// `mem.detach_dax()` and `client.detach_custom_window()` complete before drop.
unsafe impl Send for ExternalDaxState {}
// SAFETY: Same as `Send`.
unsafe impl Sync for ExternalDaxState {}

/// Leaf-locked [`CustomStage`] bridging `cladefsd`'s `STAGE_MAP` / `STAGE_REMAP` / `STAGE_UNMAP`
/// messages directly into V8's `memory64` DAX window.
///
/// Lock ordering rule: `state` is strictly a leaf lock and MUST NEVER acquire
/// `ExternalDaxState::fault_lock` or issue blocking IPC (`client.*`).
struct GoferCustomStage {
    dax: Weak<ExternalDaxState>,
    arenas: HashMap<ArenaId, OwnedFd>,
    window_len: u64,
    host_ps: u64,
    read_only: bool,
    state: Mutex<StageState>,
}

impl GoferCustomStage {
    fn clear_private_ranges(&self, ranges: impl IntoIterator<Item = (u64, u64)>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let host_ps = self.host_ps;
        for (offset, len) in ranges {
            let mut hp = offset;
            let end = offset.saturating_add(len).min(self.window_len);
            while hp < end {
                st.private_hps.remove(&(hp / host_ps));
                hp = hp.saturating_add(host_ps);
            }
        }
    }

    fn mapped_mask(&self, window_offset: u64, count_hp: usize) -> Vec<bool> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let base_hp = window_offset / self.host_ps;
        (0..count_hp).map(|i| st.mapped_hps.contains_key(&(base_hp + i as u64))).collect()
    }

    fn map_locked(
        &self,
        dax: &ExternalDaxState,
        st: &mut StageState,
        offset: u64,
        phys: PhysLocation,
        len: u64,
    ) -> std::io::Result<()> {
        if st.released || len == 0 {
            return Ok(());
        }
        let host_ps = self.host_ps;
        if !offset.is_multiple_of(host_ps)
            || !len.is_multiple_of(host_ps)
            || !phys.offset.is_multiple_of(host_ps)
            || offset.checked_add(len).is_none_or(|end| end > self.window_len)
        {
            return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        }
        let arena_fd = self
            .arenas
            .get(&phys.arena)
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::ENOENT))?;

        let prot =
            if self.read_only { libc::PROT_READ } else { libc::PROT_READ | libc::PROT_WRITE };

        let mut cur = 0u64;
        while cur < len {
            let hp = offset + cur;
            let hp_idx = hp / host_ps;
            if st.private_hps.contains(&hp_idx) {
                cur += host_ps;
                continue;
            }
            let dst = (dax.phys_base + hp) as usize;
            let arena_off = (phys.offset + cur) as libc::off_t;
            // SAFETY: `[dst..dst+host_ps]` is host-page-aligned inside our exclusive `memory64` window.
            let rc = unsafe {
                libc::mmap(
                    dax.base_ptr.add(dst).cast::<c_void>(),
                    host_ps as usize,
                    prot,
                    libc::MAP_PRIVATE | libc::MAP_FIXED,
                    arena_fd.as_raw_fd(),
                    arena_off,
                )
            };
            if rc == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error());
            }
            st.mapped_hps
                .insert(hp_idx, PhysLocation { arena: phys.arena, offset: phys.offset + cur });
            cur += host_ps;
        }
        Ok(())
    }

    fn unmap_locked(
        &self,
        dax: &ExternalDaxState,
        st: &mut StageState,
        offset: u64,
        len: u64,
        private: Private,
    ) -> std::io::Result<()> {
        if st.released || len == 0 {
            return Ok(());
        }
        let host_ps = self.host_ps;
        if !offset.is_multiple_of(host_ps)
            || !len.is_multiple_of(host_ps)
            || offset.checked_add(len).is_none_or(|end| end > self.window_len)
        {
            return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        }

        let mut hp = offset;
        let end = offset + len;
        while hp < end {
            let hp_idx = hp / host_ps;
            if st.mapped_hps.contains_key(&hp_idx) {
                // SAFETY: `hp` is a host-page-aligned mapped offset inside our window.
                let dest = unsafe { dax.base_ptr.add((dax.phys_base + hp) as usize) };
                force_cow_break(dest, host_ps, self.read_only)?;
                st.mapped_hps.remove(&hp_idx);
                if matches!(private, Private::Keep) {
                    st.private_hps.insert(hp_idx);
                } else {
                    st.private_hps.remove(&hp_idx);
                }
            } else if matches!(private, Private::End) {
                st.private_hps.remove(&hp_idx);
            }
            hp += host_ps;
        }
        Ok(())
    }
}

impl CustomStage for GoferCustomStage {
    fn size(&self) -> u64 {
        self.window_len
    }

    fn map(&self, offset: u64, phys: PhysLocation, len: u64) -> std::io::Result<()> {
        let Some(dax) = self.dax.upgrade() else {
            return Ok(());
        };
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.map_locked(&dax, &mut st, offset, phys, len)
    }

    fn unmap(&self, offset: u64, len: u64, private: Private) -> std::io::Result<()> {
        let Some(dax) = self.dax.upgrade() else {
            return Ok(());
        };
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.unmap_locked(&dax, &mut st, offset, len, private)
    }

    fn remap(&self, offset: u64, len: u64, private: Private, anew: &[Anew]) -> std::io::Result<()> {
        let Some(dax) = self.dax.upgrade() else {
            return Ok(());
        };
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.released {
            return Ok(());
        }
        self.unmap_locked(&dax, &mut st, offset, len, private)?;
        for entry in anew {
            if let Anew::Map { offset, phys, len } = *entry {
                self.map_locked(&dax, &mut st, offset, phys, len)?;
            }
        }
        Ok(())
    }

    fn release(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.released = true;
        st.mapped_hps.clear();
        st.private_hps.clear();
    }

    fn on_daemon_lost(&self) {
        let Some(dax) = self.dax.upgrade() else {
            return;
        };
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.released = true;
        for slot in &dax.state_table {
            slot.store(0, Ordering::Release);
        }
        // Detach every shared arena PTE onto an anonymous zero page BEFORE `cladefsd` sees EOF
        // and recycles the arena slabs.
        let mut hps: Vec<u64> = st.mapped_hps.keys().copied().collect();
        hps.sort_unstable();
        for hp_idx in hps {
            let hp = hp_idx * self.host_ps;
            if hp + self.host_ps <= self.window_len {
                let _ = dax.map_anon_zero(hp, self.host_ps);
            }
        }
        st.mapped_hps.clear();
        st.private_hps.clear();
    }

    fn installed(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).mapped_hps.len() as u64
    }
}

impl ExternalDaxState {
    fn dax_pfn_for_disk_off(&self, disk_off: u64) -> Option<usize> {
        let lin = self.phys_base.checked_add(disk_off)?;
        let rel = lin.checked_sub(self.ram_limit)?;
        let pfn = (rel / DAX_PAGE_SIZE) as usize;
        (pfn < self.state_table.len()).then_some(pfn)
    }

    fn set_host_page_clean(&self, disk_hp: u64) {
        let sub_pages = self.host_ps / DAX_PAGE_SIZE;
        for i in 0..sub_pages {
            if let Some(pfn) = self.dax_pfn_for_disk_off(disk_hp + i * DAX_PAGE_SIZE) {
                self.state_table[pfn].store(1, Ordering::Release);
            }
        }
    }

    fn is_host_page_mapped(&self, disk_hp: u64) -> bool {
        let sub_pages = self.host_ps / DAX_PAGE_SIZE;
        for i in 0..sub_pages {
            let Some(pfn) = self.dax_pfn_for_disk_off(disk_hp + i * DAX_PAGE_SIZE) else {
                return false;
            };
            if self.state_table[pfn].load(Ordering::Acquire) == 0 {
                return false;
            }
        }
        true
    }

    fn map_anon_zero(&self, disk_at: u64, len: u64) -> Result<()> {
        let prot =
            if self.read_only { libc::PROT_READ } else { libc::PROT_READ | libc::PROT_WRITE };
        let dst = (self.phys_base + disk_at) as usize;
        // SAFETY: `[dst..dst+len]` is host-page-aligned inside our exclusive `memory64` window.
        let rc = unsafe {
            libc::mmap(
                self.base_ptr.add(dst).cast::<c_void>(),
                len as usize,
                prot,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        if rc == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("mmap(MAP_ANON, {len}) at disk {disk_at:#x}"));
        }
        Ok(())
    }

    fn populate_read_copy_host_page(&self, hp: u64) -> Result<()> {
        let host_ps = self.host_ps;
        let read_len = host_ps.min(self.disk_size.saturating_sub(hp)) as usize;
        let mut buf = vec![0u8; host_ps as usize];
        if read_len > 0 {
            self.blocks
                .read(hp, &mut buf[..read_len])
                .with_context(|| format!("blocks.read({hp:#x}, {read_len})"))?;
        }
        let dst = (self.phys_base + hp) as usize;
        // SAFETY: Map RW anonymous page, copy bytes, then restore RO protection if read-only.
        unsafe {
            let rc = libc::mmap(
                self.base_ptr.add(dst).cast::<c_void>(),
                host_ps as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
                -1,
                0,
            );
            if rc == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error())
                    .with_context(|| format!("mmap(RW anon) at disk {hp:#x}"));
            }
            ptr::copy_nonoverlapping(buf.as_ptr(), self.base_ptr.add(dst), host_ps as usize);
            if self.read_only
                && libc::mprotect(
                    self.base_ptr.add(dst).cast::<c_void>(),
                    host_ps as usize,
                    libc::PROT_READ,
                ) != 0
            {
                return Err(std::io::Error::last_os_error())
                    .with_context(|| format!("mprotect(RO) at disk {hp:#x}"));
            }
        }
        self.set_host_page_clean(hp);
        Ok(())
    }

    fn handle_fault(&self, dax_offset: u64) -> Result<()> {
        let _guard = self.fault_lock.lock().unwrap_or_else(|e| e.into_inner());
        let lin_off =
            self.ram_limit.checked_add(dax_offset).context("DAX fault linear offset overflow")?;
        if lin_off < self.phys_base {
            bail!("DAX fault in PROT_NONE hole at {lin_off:#x} < physBase {:#x}", self.phys_base);
        }
        let disk_off = lin_off - self.phys_base;
        if disk_off >= self.disk_size {
            bail!("DAX fault at disk offset {disk_off:#x} >= disk_size {:#x}", self.disk_size);
        }

        let host_ps = self.host_ps;
        let hp_start = (disk_off / host_ps) * host_ps;
        if self.is_host_page_mapped(hp_start) {
            return Ok(());
        }

        let mut chunk_end = (hp_start + FAULT_CHUNK_BYTES).min(self.disk_size);
        chunk_end = (chunk_end / host_ps) * host_ps;
        if chunk_end <= hp_start {
            chunk_end = hp_start + host_ps;
        }
        let mut scan = hp_start + host_ps;
        while scan < chunk_end {
            if self.is_host_page_mapped(scan) {
                chunk_end = scan;
                break;
            }
            scan += host_ps;
        }

        let chunk_len = chunk_end - hp_start;
        let extents = self
            .blocks
            .runs(hp_start, chunk_len)
            .with_context(|| format!("blocks.runs({hp_start:#x}, {chunk_len})"))?;

        let num_hps = (chunk_len / host_ps) as usize;
        let mut handled = vec![false; num_hps];
        let mut ext_batch: Vec<(WindowMapping, usize, usize)> = Vec::new();

        for (bytes, contents) in extents {
            let run_start = bytes.start.max(hp_start);
            let run_end = bytes.end.min(chunk_end);
            let aligned_start = (run_start + host_ps - 1) & !(host_ps - 1);
            let aligned_end = run_end & !(host_ps - 1);
            if aligned_start >= aligned_end {
                continue;
            }
            let len = aligned_end - aligned_start;
            let first_hp = ((aligned_start - hp_start) / host_ps) as usize;
            let count_hp = (len / host_ps) as usize;
            match contents {
                Some(Contents::Zeros) => {
                    self.map_anon_zero(aligned_start, len)?;
                    for i in 0..count_hp {
                        let hp = aligned_start + (i as u64) * host_ps;
                        self.set_host_page_clean(hp);
                        handled[first_hp + i] = true;
                    }
                }
                Some(Contents::Extent { extent, offset }) => {
                    let ext_off = offset + (aligned_start - bytes.start);
                    if ext_off.is_multiple_of(host_ps) {
                        ext_batch.push((
                            WindowMapping {
                                window_offset: aligned_start,
                                len,
                                contents: MappingContents::Extent { extent, offset: ext_off },
                            },
                            first_hp,
                            count_hp,
                        ));
                    }
                }
                None => {}
            }
        }

        if !ext_batch.is_empty() {
            let stage = self.stage.get().context("GoferCustomStage not attached")?;
            stage.clear_private_ranges(ext_batch.iter().map(|(m, _, _)| (m.window_offset, m.len)));
            let mappings: Vec<WindowMapping> =
                ext_batch.iter().map(|(m, _, _)| m.clone()).collect();
            self.client.map_many_warm(&mappings).map_err(|errno| {
                anyhow::anyhow!(
                    "external map_many_warm({} extents, {hp_start:#x}..{chunk_end:#x}): {errno}",
                    mappings.len()
                )
            })?;
            for (m, first_hp, count_hp) in &ext_batch {
                let mut mask = stage.mapped_mask(m.window_offset, *count_hp);
                if mask.iter().any(|&mapped| !mapped) {
                    for (i, &mapped) in mask.iter().enumerate() {
                        if !mapped {
                            let hp = m.window_offset + (i as u64) * host_ps;
                            self.client.fault_in(hp).map_err(|errno| {
                                anyhow::anyhow!("external fault_in({hp:#x}): {errno}")
                            })?;
                        }
                    }
                    mask = stage.mapped_mask(m.window_offset, *count_hp);
                }
                for (i, mapped) in mask.into_iter().enumerate() {
                    if mapped {
                        let hp = m.window_offset + (i as u64) * host_ps;
                        self.set_host_page_clean(hp);
                        handled[*first_hp + i] = true;
                    }
                }
            }
        }

        for (idx, done) in handled.into_iter().enumerate() {
            if !done {
                let hp = hp_start + (idx as u64) * host_ps;
                self.populate_read_copy_host_page(hp)?;
            }
        }
        Ok(())
    }
}

unsafe extern "C" fn on_dax_fault(
    ctx: *mut c_void,
    dax_offset: u64,
    _access_size: u32,
    _is_write: bool,
) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: `ctx` is an `Arc<ExternalDaxState>` kept alive by `ExternalDaxDisk` until `detach_dax`.
    let state = unsafe { &*ctx.cast::<ExternalDaxState>() };
    let res = catch_unwind(AssertUnwindSafe(|| state.handle_fault(dax_offset)));
    match res {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            let msg = format!("external DAX demand fault failed at {dax_offset:#x}: {err:#}");
            log::error!("cladefs-gofer: {msg}");
            let mut fatal = state.fatal_err.lock().unwrap_or_else(|e| e.into_inner());
            if fatal.is_none() {
                *fatal = Some(msg);
            }
        }
        Err(_) => {
            let msg = format!("panic in external DAX demand fault at {dax_offset:#x}");
            log::error!("cladefs-gofer: {msg}");
            let _ = catch_unwind(AssertUnwindSafe(|| {
                let mut fatal = state.fatal_err.lock().unwrap_or_else(|e| e.into_inner());
                if fatal.is_none() {
                    *fatal = Some(msg);
                }
            }));
        }
    }
}

unsafe extern "C" fn munmap_deleter(data: *mut c_void, length: usize, deleter_data: *mut c_void) {
    let total = if !deleter_data.is_null() { deleter_data as usize } else { length };
    if !data.is_null() && total > 0 {
        // SAFETY: `data` and `total` were produced by `mmap` in `create_memory`.
        unsafe {
            libc::munmap(data, total);
        }
    }
}

/// `unkernel_host::DaxDevice` backed by an external `cladefsd` VM socket (`cladefs_wire::CellClient`).
pub struct ExternalDaxDisk {
    client: Option<Arc<CellClient>>,
    blocks: Option<Arc<BlockDevice>>,
    disk_size: u64,
    window_len: u64,
    phys_base: u64,
    read_only: bool,
    host_ps: u64,
    state: Option<Arc<ExternalDaxState>>,
}

impl ExternalDaxDisk {
    /// Connects to `cladefsd`'s tenant VM socket at `vm_socket` and opens `cell` as a `BlockDevice`.
    pub fn open(vm_socket: &Path, cell: CellId, read_only: bool) -> Result<Self> {
        let host_ps = slabs::page_size().max(DAX_PAGE_SIZE);
        let conn = DaemonConnection::connect(vm_socket)
            .with_context(|| format!("connecting to cladefsd VM socket {}", vm_socket.display()))?;
        let client = Arc::new(
            conn.open_cell(cell).with_context(|| format!("opening cell {cell} on cladefsd"))?,
        );
        Self::from_client(client, read_only, host_ps)
    }

    /// Wraps an already-opened [`CellClient`] as an [`ExternalDaxDisk`].
    pub fn from_client(client: Arc<CellClient>, read_only: bool, host_ps: u64) -> Result<Self> {
        let device =
            DaemonDevice::new(Arc::clone(&client)).context("creating DaemonDevice over client")?;
        let opts = block_device::Options { max_extent_blocks: MAX_EXTENT_BLOCKS };
        let blocks = if read_only {
            BlockDevice::open_read_only(DeviceHolder::new(device), opts)
                .context("opening read-only BlockDevice over external cladefsd cell")?
        } else {
            let b = BlockDevice::open(DeviceHolder::new(device), opts)
                .context("opening BlockDevice over external cladefsd cell")?;
            b.set_sparse_denom(8);
            b
        };
        let disk_size = blocks.size().context("querying BlockDevice size")?;
        ensure!(
            disk_size > 0 && disk_size.is_multiple_of(host_ps),
            "cell disk size ({disk_size}) must be a positive multiple of host page size ({host_ps})"
        );
        let window_len =
            unkernel_host::dax::align_up(disk_size, DAX_SUBSECTION_SIZE).max(DAX_SECTION_SIZE);
        Ok(Self {
            client: Some(client),
            blocks: Some(blocks),
            disk_size,
            window_len,
            phys_base: DAX_DEFAULT_BASE,
            read_only,
            host_ps,
            state: None,
        })
    }
}

impl DaxDevice for ExternalDaxDisk {
    fn window_len(&self) -> u64 {
        self.window_len
    }

    fn disk_size(&self) -> u64 {
        self.disk_size
    }

    fn page_size(&self) -> u32 {
        self.host_ps as u32
    }

    fn phys_base(&self) -> Option<u64> {
        Some(self.phys_base)
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn create_memory(
        &mut self,
        iso: &Isolate,
        ram_bytes: u64,
        total_bytes: u64,
        shared: bool,
    ) -> Result<Option<WasmMemory>> {
        let total = total_bytes as usize;
        let ram = ram_bytes as usize;
        // SAFETY: Reserve `[0, total)` as `PROT_NONE`, then enable RW on `[0, ram)`.
        let base = unsafe {
            let ptr = libc::mmap(
                ptr::null_mut(),
                total,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            if ptr == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error())
                    .with_context(|| format!("mmap(PROT_NONE, {total}) failed"));
            }
            if ram > 0 && libc::mprotect(ptr, ram, libc::PROT_READ | libc::PROT_WRITE) != 0 {
                let err = std::io::Error::last_os_error();
                libc::munmap(ptr, total);
                return Err(err).with_context(|| format!("mprotect(RW, {ram}) failed"));
            }
            ptr
        };

        // SAFETY: Ownership of `base` (`total` bytes) transfers to V8 with `munmap_deleter`.
        let mem = unsafe {
            iso.new_external_memory64(
                base,
                ram,
                total,
                shared,
                Some(munmap_deleter),
                total as *mut c_void,
            )
            .map_err(|err| {
                libc::munmap(base, total);
                anyhow::anyhow!("new_external_memory64: {err}")
            })?
        };
        Ok(Some(mem))
    }

    fn attach_memory(&mut self, mem: &WasmMemory, layout: DaxMemoryLayout) -> Result<()> {
        let client = self.client.as_ref().context("ExternalDaxDisk already closed")?;
        let blocks = self.blocks.as_ref().context("ExternalDaxDisk already closed")?;
        if !self.read_only {
            blocks.flush().context("flushing BlockDevice before DAX attach")?;
        }

        let span = mem.span();
        ensure!(
            !span.data.is_null()
                && (span.byte_length as u64) >= layout.ram_bytes
                && (span.byte_capacity as u64) >= layout.total_bytes,
            "DAX backing span too small"
        );
        ensure!(
            layout.ram_limit == layout.ram_bytes && layout.ram_limit <= span.byte_length as u64,
            "DAX ram_limit must equal mapped RAM prefix"
        );

        let dax_bytes =
            layout.total_bytes.checked_sub(layout.ram_limit).context("total_bytes < ram_limit")?;
        let state_len = (dax_bytes / DAX_PAGE_SIZE) as usize;
        let dirty_cap =
            ((layout.window_len / DAX_PAGE_SIZE) * 2).clamp(1024, u32::MAX as u64) as u32;

        let state = Arc::new(ExternalDaxState {
            client: Arc::clone(client),
            blocks: Arc::clone(blocks),
            base_ptr: span.data,
            ram_limit: layout.ram_limit,
            phys_base: layout.phys_base,
            disk_size: self.disk_size,
            host_ps: self.host_ps,
            read_only: self.read_only,
            state_table: (0..state_len).map(|_| AtomicU8::new(0)).collect(),
            dirty_list: (0..dirty_cap as usize).map(|_| AtomicU32::new(0)).collect(),
            dirty_count: Box::new(AtomicU32::new(0)),
            dirty_cap,
            stage: OnceLock::new(),
            fault_lock: Mutex::new(()),
            fatal_err: Mutex::new(None),
        });

        let arenas: HashMap<ArenaId, OwnedFd> = client
            .arena_memories()
            .context("cloning cladefsd arena FDs")?
            .into_iter()
            .collect();
        let stage = Arc::new(GoferCustomStage {
            dax: Arc::downgrade(&state),
            arenas,
            window_len: layout.window_len,
            host_ps: self.host_ps,
            read_only: self.read_only,
            state: Mutex::new(StageState::default()),
        });
        client
            .attach_custom_window(stage.clone())
            .context("attaching custom DAX window to cladefsd VM socket")?;
        let _ = state.stage.set(stage);

        let opts = DaxOptions {
            ram_limit: layout.ram_limit,
            dax_total_size: layout.total_bytes,
            state_table: state.state_table.as_ptr().cast_mut().cast::<u8>(),
            state_table_len: state.state_table.len(),
            dirty_list: state.dirty_list.as_ptr().cast_mut().cast::<u32>(),
            dirty_count: state.dirty_count.as_ptr(),
            dirty_cap: state.dirty_cap,
            fault_cb: Some(on_dax_fault),
            fault_ctx: Arc::as_ptr(&state).cast_mut().cast::<c_void>(),
            fast_wp_dirty_list: true,
            read_only: self.read_only,
        };
        // SAFETY: `state` is kept alive in `self.state` until after `mem.detach_dax()`.
        if let Err(err) = unsafe { mem.attach_dax(&opts) } {
            let _ = client.detach_custom_window();
            return Err(anyhow::anyhow!("WasmMemory::attach_dax: {err}"));
        }
        self.state = Some(state);
        Ok(())
    }

    fn commit(&mut self, mem: &WasmMemory, disk_size: u64) -> Result<()> {
        if self.read_only {
            return Ok(());
        }
        let Some(state) = &self.state else {
            return Ok(());
        };
        if let Some(err) = state.fatal_err.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            bail!("refusing commit after DAX fault failure: {err}");
        }

        let _guard = state.fault_lock.lock().unwrap_or_else(|e| e.into_inner());
        let max_unique_dirty = (state.disk_size / DAX_PAGE_SIZE) as usize;
        let cap = (state.dirty_cap as usize).max(max_unique_dirty);
        let mut pfns = vec![0u32; cap];
        let total = mem.begin_dax_commit(&mut pfns);
        if total > pfns.len() {
            mem.end_dax_commit();
            bail!("DAX commit dirty count ({total}) exceeded buffer capacity ({})", pfns.len());
        }

        let mut dirty_disk_pages: Vec<u64> = Vec::with_capacity(total);
        pfns.truncate(total);
        for pfn in pfns {
            let lin = state.ram_limit + u64::from(pfn) * DAX_PAGE_SIZE;
            if lin >= state.phys_base {
                let disk_off = lin - state.phys_base;
                if disk_off < disk_size {
                    dirty_disk_pages.push(disk_off);
                }
            }
        }
        dirty_disk_pages.sort_unstable();
        dirty_disk_pages.dedup();

        let mut write_res: Result<()> = Ok(());
        let mut idx = 0;
        while idx < dirty_disk_pages.len() {
            let start_off = dirty_disk_pages[idx];
            let mut end_off = start_off + DAX_PAGE_SIZE;
            idx += 1;
            while idx < dirty_disk_pages.len()
                && dirty_disk_pages[idx] == end_off
                && (end_off - start_off) < (512 * DAX_PAGE_SIZE)
            {
                end_off += DAX_PAGE_SIZE;
                idx += 1;
            }
            let len = (end_off - start_off) as usize;
            let src = (state.phys_base + start_off) as usize;
            // SAFETY: `[src..src+len]` is mapped RW and quiesced by `begin_dax_commit`.
            let slice = unsafe { std::slice::from_raw_parts(state.base_ptr.add(src), len) };
            if let Err(err) = state.blocks.write(start_off, slice) {
                write_res = Err(err).with_context(|| format!("blocks.write({start_off:#x}, {len})"));
                break;
            }
        }
        if write_res.is_ok()
            && let Err(err) = state.blocks.flush()
        {
            write_res = Err(err).context("blocks.flush()");
        }
        if write_res.is_ok() {
            for &off in &dirty_disk_pages {
                if let Some(pfn) = state.dax_pfn_for_disk_off(off) {
                    state.state_table[pfn].store(1, Ordering::Release);
                }
            }
        }
        mem.end_dax_commit();
        write_res
    }

    fn unmap(&mut self, _mem: &WasmMemory, offset: u64, len: u64) -> Result<()> {
        if self.read_only || len == 0 {
            return Ok(());
        }
        let Some(state) = &self.state else {
            return Ok(());
        };
        let _guard = state.fault_lock.lock().unwrap_or_else(|e| e.into_inner());
        let end = offset.saturating_add(len).min(state.disk_size);
        if offset >= end {
            return Ok(());
        }
        let aligned_start = (offset + DAX_PAGE_SIZE - 1) & !(DAX_PAGE_SIZE - 1);
        let aligned_end = end & !(DAX_PAGE_SIZE - 1);
        if aligned_start < aligned_end {
            state.blocks.discard(aligned_start, aligned_end - aligned_start)?;
            let hp_start = (aligned_start + state.host_ps - 1) & !(state.host_ps - 1);
            let hp_end = aligned_end & !(state.host_ps - 1);
            if hp_start < hp_end {
                let _ = state.client.unmap(hp_start, hp_end - hp_start);
                state.map_anon_zero(hp_start, hp_end - hp_start)?;
                for hp in (hp_start..hp_end).step_by(state.host_ps as usize) {
                    state.set_host_page_clean(hp);
                }
            }
        }
        Ok(())
    }

    fn detach_and_close(&mut self, mem: &WasmMemory, commit_dirty: bool) -> Result<()> {
        let mut first_err: Option<anyhow::Error> = None;
        if commit_dirty
            && !self.read_only
            && let Err(err) = self.commit(mem, self.disk_size)
        {
            first_err = Some(err);
        }
        mem.detach_dax();
        if let Some(client) = &self.client
            && let Err(err) = client.detach_custom_window()
            && first_err.is_none()
        {
            first_err = Some(anyhow::anyhow!("detach_custom_window: {err:#}"));
        }
        self.state = None;
        self.blocks = None;
        self.client = None;
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libcladefs::{Config, Daemon};

    #[test]
    fn external_dax_vm_socket_fault_and_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("master.key");
        std::fs::write(&key_path, [0x42u8; 32]).unwrap();
        let cfg = Config::local(dir.path().join("daemon"))
            .memory(64 << 20)
            .master_key_file(key_path);
        let daemon = futures::executor::block_on(Daemon::start(cfg)).unwrap();

        let sock_path = dir.path().join("vm.sock");
        daemon.serve_vm_processes(&sock_path).unwrap();

        let host_ps = slabs::page_size().max(DAX_PAGE_SIZE);
        let disk_size = 256 * 1024;
        let capacity = 4 * 1024 * 1024;

        // 1. Seed a Kind::Disk cell via cladefsd's VM socket.
        let seed_conn = DaemonConnection::connect(&sock_path).unwrap();
        let seed_client = Arc::new(seed_conn.create_disk_cell(0, capacity).unwrap());
        let cell_id = CellId { tenant: seed_client.tenant(), id: seed_client.cell() };
        {
            let dev = DaemonDevice::new(Arc::clone(&seed_client)).unwrap();
            let blocks = BlockDevice::open(
                DeviceHolder::new(dev),
                block_device::Options { max_extent_blocks: MAX_EXTENT_BLOCKS },
            )
            .unwrap();
            blocks.resize(disk_size).unwrap();
            blocks.write(0, &vec![0xA5u8; 64 * 1024]).unwrap();
            blocks.flush().unwrap();
        }
        drop(seed_client);

        // 2. Reopen via ExternalDaxDisk::open over the real VM socket.
        let disk = ExternalDaxDisk::open(&sock_path, cell_id, false).unwrap();
        assert_eq!(disk.disk_size(), disk_size);

        let ram_bytes = 64 * 1024u64;
        let phys_base = ram_bytes;
        let window_len = disk.window_len();
        let total_bytes = (phys_base + window_len) as usize;
        // SAFETY: Anonymous PROT_NONE reservation for test memory64 window.
        let base_ptr = unsafe {
            let p = libc::mmap(
                ptr::null_mut(),
                total_bytes,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            assert_ne!(p, libc::MAP_FAILED);
            p.cast::<u8>()
        };

        let client = disk.client.as_ref().unwrap();
        let blocks = disk.blocks.as_ref().unwrap();
        let state_len = ((total_bytes as u64 - ram_bytes) / DAX_PAGE_SIZE) as usize;
        let state = Arc::new(ExternalDaxState {
            client: Arc::clone(client),
            blocks: Arc::clone(blocks),
            base_ptr,
            ram_limit: ram_bytes,
            phys_base,
            disk_size,
            host_ps,
            read_only: false,
            state_table: (0..state_len).map(|_| AtomicU8::new(0)).collect(),
            dirty_list: Vec::new().into_boxed_slice(),
            dirty_count: Box::new(AtomicU32::new(0)),
            dirty_cap: 0,
            stage: OnceLock::new(),
            fault_lock: Mutex::new(()),
            fatal_err: Mutex::new(None),
        });
        let arenas: HashMap<ArenaId, OwnedFd> =
            client.arena_memories().unwrap().into_iter().collect();
        let stage = Arc::new(GoferCustomStage {
            dax: Arc::downgrade(&state),
            arenas,
            window_len,
            host_ps,
            read_only: false,
            state: Mutex::new(StageState::default()),
        });
        client.attach_custom_window(stage.clone()).unwrap();
        let _ = state.stage.set(Arc::clone(&stage));

        // 3. Demand-fault offset 0 (sealed extent) and offset 128 KiB (zero hole).
        state.handle_fault(0).unwrap();
        assert!(stage.installed() > 0, "extent pages must be zero-copy mapped from cladefsd arena");
        // SAFETY: Offset 0 was just faulted in via STAGE_MAP.
        assert_eq!(unsafe { *base_ptr.add(phys_base as usize) }, 0xA5);

        state.handle_fault(128 * 1024).unwrap();
        // SAFETY: Zero hole at 128 KiB was mapped by map_anon_zero.
        assert_eq!(unsafe { *base_ptr.add(phys_base as usize + 128 * 1024) }, 0x00);

        // 4. Simulate STAGE_UNMAP(Private::Keep) eviction: force_cow_break must preserve bytes
        //    while dropping all arena references.
        stage.unmap(0, 64 * 1024, Private::Keep).unwrap();
        assert_eq!(stage.installed(), 0);
        // SAFETY: Page 0 was COW-broken onto anonymous memory and remains readable.
        assert_eq!(unsafe { *base_ptr.add(phys_base as usize) }, 0xA5);

        client.detach_custom_window().unwrap();
        drop(state);
        drop(disk);
        // SAFETY: Releasing test mmap after detaching custom window.
        unsafe {
            libc::munmap(base_ptr.cast::<c_void>(), total_bytes);
        }
        futures::executor::block_on(daemon.stop(std::time::Duration::from_secs(5))).unwrap();
    }
}
