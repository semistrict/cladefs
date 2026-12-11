// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! C ABI bridge exported to the macOS Swift FSKit extension (`include/cladefs_fskit.h`).
//!
//! Every `extern "C"` entrypoint wraps its body in [`std::panic::catch_unwind`] so a Rust panic
//! can never unwind across the C/Swift FFI boundary.

use crate::backing::{CallbackBacking, ResourceTarget, open_target};
use crate::volume::{MountConfig, MountedVolume, mode_to_fskit_type};
use cladefs_lisafs_guest::wire::{SetStatReq, StatFs, Statx};
use std::ffi::{CStr, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::ptr;
use std::slice;
use std::sync::Arc;

/// Opaque C handle owning a [`MountedVolume`].
pub struct CladefsVolume {
    inner: MountedVolume,
}

#[repr(C)]
pub struct CladefsMountConfig {
    pub kernel_path: *const c_char,
    pub lisafsd_path: *const c_char,
    pub wasm_cache_path: *const c_char,
    pub memory_mib: u64,
    pub read_only: bool,
}

#[repr(C)]
pub struct CladefsBlockCallbacks {
    pub ctx: *mut c_void,
    pub disk_size: u64,
    pub read_only: bool,
    pub read_fn: Option<
        unsafe extern "C" fn(ctx: *mut c_void, offset: u64, buf: *mut u8, len: usize) -> i32,
    >,
    pub write_fn: Option<
        unsafe extern "C" fn(ctx: *mut c_void, offset: u64, buf: *const u8, len: usize) -> i32,
    >,
    pub flush_fn: Option<unsafe extern "C" fn(ctx: *mut c_void) -> i32>,
    pub drop_fn: Option<unsafe extern "C" fn(ctx: *mut c_void)>,
}

#[repr(C)]
#[derive(Default)]
pub struct CladefsStat {
    pub item_id: u64,
    pub item_type: u32,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub alloc_size: u64,
    pub atime_sec: i64,
    pub atime_nsec: u32,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub ctime_sec: i64,
    pub ctime_nsec: u32,
    pub btime_sec: i64,
    pub btime_nsec: u32,
}

#[repr(C)]
pub struct CladefsSetAttr {
    pub mask: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub atime_sec: i64,
    pub atime_nsec: i64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
}

#[repr(C)]
#[derive(Default)]
pub struct CladefsStatFs {
    pub block_size: u64,
    pub total_blocks: u64,
    pub free_blocks: u64,
    pub avail_blocks: u64,
    pub total_files: u64,
    pub free_files: u64,
    pub name_max: u64,
}

#[repr(C)]
pub struct CladefsDirent {
    pub item_id: u64,
    pub cookie: u64,
    pub item_type: u32,
    pub name_ptr: *const u8,
    pub name_len: usize,
}

#[repr(C)]
pub struct CladefsDirentList {
    pub entries: *mut CladefsDirent,
    pub count: usize,
    pub opaque: *mut c_void,
}

#[repr(C)]
pub struct CladefsByteBuf {
    pub ptr: *mut u8,
    pub len: usize,
    pub cap: usize,
}

struct DirentBox {
    _names: Vec<Vec<u8>>,
    entries: Vec<CladefsDirent>,
}

fn write_err(err_buf: *mut c_char, err_cap: usize, msg: &str) {
    if err_buf.is_null() || err_cap == 0 {
        return;
    }
    let bytes = msg.as_bytes();
    let n = bytes.len().min(err_cap - 1);
    // SAFETY: `err_buf` has capacity `err_cap > n`.
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), err_buf.cast::<u8>(), n);
        *err_buf.add(n) = 0;
    }
}

unsafe fn cstr_to_str<'a>(p: *const c_char) -> Option<&'a str> {
    if p.is_null() {
        return None;
    }
    // SAFETY: Caller passes a valid NUL-terminated C string.
    unsafe { CStr::from_ptr(p) }.to_str().ok()
}

unsafe fn parse_mount_config(cfg: *const CladefsMountConfig) -> anyhow::Result<MountConfig> {
    if cfg.is_null() {
        anyhow::bail!("null CladefsMountConfig");
    }
    // SAFETY: Checked non-null; caller guarantees valid struct pointer.
    let c = unsafe { &*cfg };
    let kernel = unsafe { cstr_to_str(c.kernel_path) }
        .ok_or_else(|| anyhow::anyhow!("missing kernel_path"))?;
    let lisafsd = unsafe { cstr_to_str(c.lisafsd_path) }
        .ok_or_else(|| anyhow::anyhow!("missing lisafsd_path"))?;
    let mut out = MountConfig::new(PathBuf::from(kernel), PathBuf::from(lisafsd));
    if let Some(cache) = unsafe { cstr_to_str(c.wasm_cache_path) }
        && !cache.is_empty()
    {
        out.wasm_cache_path = Some(PathBuf::from(cache));
    }
    if c.memory_mib > 0 {
        out.memory_mib = c.memory_mib;
    }
    out.read_only = c.read_only;
    Ok(out)
}

fn fill_stat(item_id: u64, st: &Statx) -> CladefsStat {
    CladefsStat {
        item_id,
        item_type: mode_to_fskit_type(st.mode),
        mode: u32::from(st.mode),
        nlink: st.nlink,
        uid: st.uid,
        gid: st.gid,
        size: st.size,
        alloc_size: st.blocks.saturating_mul(512),
        atime_sec: st.atime.sec,
        atime_nsec: st.atime.nsec,
        mtime_sec: st.mtime.sec,
        mtime_nsec: st.mtime.nsec,
        ctime_sec: st.ctime.sec,
        ctime_nsec: st.ctime.nsec,
        btime_sec: st.btime.sec,
        btime_nsec: st.btime.nsec,
    }
}

fn fill_statfs(st: &StatFs) -> CladefsStatFs {
    CladefsStatFs {
        block_size: st.block_size.max(512) as u64,
        total_blocks: st.blocks,
        free_blocks: st.blocks_free,
        avail_blocks: st.blocks_available,
        total_files: st.files,
        free_files: st.files_free,
        name_max: st.name_length.max(255),
    }
}

fn vec_into_bytebuf(mut v: Vec<u8>) -> CladefsByteBuf {
    let buf = CladefsByteBuf { ptr: v.as_mut_ptr(), len: v.len(), cap: v.capacity() };
    std::mem::forget(v);
    buf
}

fn dtype_to_fskit_type(d_type: u8) -> u32 {
    match d_type {
        8 => 1,  // DT_REG
        4 => 2,  // DT_DIR
        10 => 3, // DT_LNK
        _ => 0,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_mount_target(
    target: *const c_char,
    config: *const CladefsMountConfig,
    err_buf: *mut c_char,
    err_cap: usize,
) -> *mut CladefsVolume {
    let res = catch_unwind(AssertUnwindSafe(|| -> anyhow::Result<MountedVolume> {
        let target_str =
            unsafe { cstr_to_str(target) }.ok_or_else(|| anyhow::anyhow!("null target string"))?;
        let cfg = unsafe { parse_mount_config(config) }?;
        let parsed = ResourceTarget::parse(target_str)?;
        let backing = open_target(&parsed, cfg.read_only)?;
        MountedVolume::mount_in_process(backing, &cfg)
    }));
    match res {
        Ok(Ok(vol)) => Box::into_raw(Box::new(CladefsVolume { inner: vol })),
        Ok(Err(err)) => {
            write_err(err_buf, err_cap, &format!("{err:#}"));
            ptr::null_mut()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic inside cladefs_fskit_mount_target");
            ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_mount_block(
    callbacks: *const CladefsBlockCallbacks,
    config: *const CladefsMountConfig,
    err_buf: *mut c_char,
    err_cap: usize,
) -> *mut CladefsVolume {
    let res = catch_unwind(AssertUnwindSafe(|| -> anyhow::Result<MountedVolume> {
        if callbacks.is_null() {
            anyhow::bail!("null CladefsBlockCallbacks");
        }
        let cb = unsafe { &*callbacks };
        let read_fn = cb.read_fn.ok_or_else(|| anyhow::anyhow!("missing read_fn callback"))?;
        let ro_cb = cb.read_only || cb.write_fn.is_none();
        // Construct `CallbackBacking` before parsing `config` so `drop_fn` always runs on error.
        // SAFETY: Caller guarantees callbacks and `ctx` remain valid until `drop_fn`.
        let backing = Arc::new(unsafe {
            CallbackBacking::new(
                cb.ctx,
                cb.disk_size,
                ro_cb,
                read_fn,
                cb.write_fn,
                cb.flush_fn,
                cb.drop_fn,
            )
        });
        let cfg = unsafe { parse_mount_config(config) }?;
        let mut cfg = cfg;
        cfg.read_only = cfg.read_only || ro_cb;
        MountedVolume::mount_in_process(backing, &cfg)
    }));
    match res {
        Ok(Ok(vol)) => Box::into_raw(Box::new(CladefsVolume { inner: vol })),
        Ok(Err(err)) => {
            write_err(err_buf, err_cap, &format!("{err:#}"));
            ptr::null_mut()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic inside cladefs_fskit_mount_block");
            ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_mount_unix_proxy(
    socket_path: *const c_char,
    read_only: bool,
    err_buf: *mut c_char,
    err_cap: usize,
) -> *mut CladefsVolume {
    let res = catch_unwind(AssertUnwindSafe(|| -> anyhow::Result<MountedVolume> {
        let path_str = unsafe { cstr_to_str(socket_path) }
            .ok_or_else(|| anyhow::anyhow!("null socket_path"))?;
        MountedVolume::mount_unix_proxy(&PathBuf::from(path_str), read_only)
    }));
    match res {
        Ok(Ok(vol)) => Box::into_raw(Box::new(CladefsVolume { inner: vol })),
        Ok(Err(err)) => {
            write_err(err_buf, err_cap, &format!("{err:#}"));
            ptr::null_mut()
        }
        Err(_) => {
            write_err(err_buf, err_cap, "panic inside cladefs_fskit_mount_unix_proxy");
            ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_unmount(vol: *mut CladefsVolume) -> i32 {
    if vol.is_null() {
        return 0;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller transfers ownership of `vol` returned by a mount function.
        let boxed = unsafe { Box::from_raw(vol) };
        boxed.inner.unmount()
    })) {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_is_read_only(vol: *const CladefsVolume) -> bool {
    if vol.is_null() {
        return true;
    }
    // SAFETY: Caller passes a live `CladefsVolume` handle.
    unsafe { &*vol }.inner.read_only()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_statfs(
    vol: *const CladefsVolume,
    out: *mut CladefsStatFs,
) -> i32 {
    if vol.is_null() || out.is_null() {
        return libc::EINVAL;
    }
    match catch_unwind(AssertUnwindSafe(|| unsafe { &*vol }.inner.statfs())) {
        Ok(Ok(st)) => {
            unsafe { *out = fill_statfs(&st) };
            0
        }
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_getattr(
    vol: *const CladefsVolume,
    item_id: u64,
    out: *mut CladefsStat,
) -> i32 {
    if vol.is_null() || out.is_null() {
        return libc::EINVAL;
    }
    match catch_unwind(AssertUnwindSafe(|| unsafe { &*vol }.inner.getattr(item_id))) {
        Ok(Ok(st)) => {
            unsafe { *out = fill_stat(item_id, &st) };
            0
        }
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_setattr(
    vol: *const CladefsVolume,
    item_id: u64,
    req: *const CladefsSetAttr,
    out: *mut CladefsStat,
) -> i32 {
    if vol.is_null() || req.is_null() || out.is_null() {
        return libc::EINVAL;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        let r = unsafe { &*req };
        let wire_req = SetStatReq {
            fd: 0,
            mask: r.mask,
            mode: r.mode,
            uid: r.uid,
            gid: r.gid,
            size: r.size,
            atime_sec: r.atime_sec,
            atime_nsec: r.atime_nsec,
            mtime_sec: r.mtime_sec,
            mtime_nsec: r.mtime_nsec,
        };
        unsafe { &*vol }.inner.setattr(item_id, wire_req)
    })) {
        Ok(Ok(st)) => {
            unsafe { *out = fill_stat(item_id, &st) };
            0
        }
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_lookup(
    vol: *const CladefsVolume,
    dir_id: u64,
    name: *const u8,
    name_len: usize,
    out: *mut CladefsStat,
) -> i32 {
    if vol.is_null() || name.is_null() || out.is_null() {
        return libc::EINVAL;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        let name_slice = unsafe { slice::from_raw_parts(name, name_len) };
        unsafe { &*vol }.inner.lookup(dir_id, name_slice)
    })) {
        Ok(Ok(attr)) => {
            unsafe { *out = fill_stat(attr.item_id, &attr.stat) };
            0
        }
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_stat_child(
    vol: *const CladefsVolume,
    dir_id: u64,
    name: *const u8,
    name_len: usize,
    out: *mut CladefsStat,
) -> i32 {
    if vol.is_null() || name.is_null() || out.is_null() {
        return libc::EINVAL;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        let name_slice = unsafe { slice::from_raw_parts(name, name_len) };
        unsafe { &*vol }.inner.stat_child(dir_id, name_slice)
    })) {
        Ok(Ok(attr)) => {
            unsafe { *out = fill_stat(attr.item_id, &attr.stat) };
            0
        }
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_create(
    vol: *const CladefsVolume,
    dir_id: u64,
    name: *const u8,
    name_len: usize,
    mode: u32,
    uid: u32,
    gid: u32,
    out: *mut CladefsStat,
) -> i32 {
    if vol.is_null() || name.is_null() || out.is_null() {
        return libc::EINVAL;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        let name_slice = unsafe { slice::from_raw_parts(name, name_len) };
        unsafe { &*vol }.inner.create_file(dir_id, name_slice, (mode & 0o7777) as u16, uid, gid)
    })) {
        Ok(Ok(attr)) => {
            unsafe { *out = fill_stat(attr.item_id, &attr.stat) };
            0
        }
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_mkdir(
    vol: *const CladefsVolume,
    dir_id: u64,
    name: *const u8,
    name_len: usize,
    mode: u32,
    uid: u32,
    gid: u32,
    out: *mut CladefsStat,
) -> i32 {
    if vol.is_null() || name.is_null() || out.is_null() {
        return libc::EINVAL;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        let name_slice = unsafe { slice::from_raw_parts(name, name_len) };
        unsafe { &*vol }.inner.mkdir(dir_id, name_slice, (mode & 0o7777) as u16, uid, gid)
    })) {
        Ok(Ok(attr)) => {
            unsafe { *out = fill_stat(attr.item_id, &attr.stat) };
            0
        }
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_symlink(
    vol: *const CladefsVolume,
    dir_id: u64,
    name: *const u8,
    name_len: usize,
    target: *const u8,
    target_len: usize,
    uid: u32,
    gid: u32,
    out: *mut CladefsStat,
) -> i32 {
    if vol.is_null() || name.is_null() || target.is_null() || out.is_null() {
        return libc::EINVAL;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        let name_slice = unsafe { slice::from_raw_parts(name, name_len) };
        let target_slice = unsafe { slice::from_raw_parts(target, target_len) };
        unsafe { &*vol }.inner.symlink(dir_id, name_slice, target_slice, uid, gid)
    })) {
        Ok(Ok(attr)) => {
            unsafe { *out = fill_stat(attr.item_id, &attr.stat) };
            0
        }
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_readlink(
    vol: *const CladefsVolume,
    item_id: u64,
    out: *mut CladefsByteBuf,
) -> i32 {
    if vol.is_null() || out.is_null() {
        return libc::EINVAL;
    }
    match catch_unwind(AssertUnwindSafe(|| unsafe { &*vol }.inner.readlink(item_id))) {
        Ok(Ok(target)) => {
            unsafe { *out = vec_into_bytebuf(target) };
            0
        }
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_link(
    vol: *const CladefsVolume,
    dir_id: u64,
    target_id: u64,
    name: *const u8,
    name_len: usize,
    out: *mut CladefsStat,
) -> i32 {
    if vol.is_null() || name.is_null() || out.is_null() {
        return libc::EINVAL;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        let name_slice = unsafe { slice::from_raw_parts(name, name_len) };
        unsafe { &*vol }.inner.link(dir_id, target_id, name_slice)
    })) {
        Ok(Ok(attr)) => {
            unsafe { *out = fill_stat(attr.item_id, &attr.stat) };
            0
        }
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_unlink(
    vol: *const CladefsVolume,
    dir_id: u64,
    name: *const u8,
    name_len: usize,
    is_dir: bool,
) -> i32 {
    if vol.is_null() || name.is_null() {
        return libc::EINVAL;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        let name_slice = unsafe { slice::from_raw_parts(name, name_len) };
        unsafe { &*vol }.inner.unlink(dir_id, name_slice, is_dir)
    })) {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_rename(
    vol: *const CladefsVolume,
    old_dir_id: u64,
    old_name: *const u8,
    old_name_len: usize,
    new_dir_id: u64,
    new_name: *const u8,
    new_name_len: usize,
) -> i32 {
    if vol.is_null() || old_name.is_null() || new_name.is_null() {
        return libc::EINVAL;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        let old_slice = unsafe { slice::from_raw_parts(old_name, old_name_len) };
        let new_slice = unsafe { slice::from_raw_parts(new_name, new_name_len) };
        unsafe { &*vol }.inner.rename(old_dir_id, old_slice, new_dir_id, new_slice)
    })) {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_read(
    vol: *const CladefsVolume,
    item_id: u64,
    offset: u64,
    dst: *mut u8,
    len: usize,
    out_read: *mut usize,
) -> i32 {
    if vol.is_null() || out_read.is_null() || (len > 0 && dst.is_null()) {
        return libc::EINVAL;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        let buf = if len == 0 { &mut [] } else { unsafe { slice::from_raw_parts_mut(dst, len) } };
        unsafe { &*vol }.inner.read(item_id, offset, buf)
    })) {
        Ok(Ok(n)) => {
            unsafe { *out_read = n };
            0
        }
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_write(
    vol: *const CladefsVolume,
    item_id: u64,
    offset: u64,
    src: *const u8,
    len: usize,
    out_written: *mut usize,
) -> i32 {
    if vol.is_null() || out_written.is_null() || (len > 0 && src.is_null()) {
        return libc::EINVAL;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        let buf = if len == 0 { &[] } else { unsafe { slice::from_raw_parts(src, len) } };
        unsafe { &*vol }.inner.write(item_id, offset, buf)
    })) {
        Ok(Ok(n)) => {
            unsafe { *out_written = n };
            0
        }
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_readdir(
    vol: *const CladefsVolume,
    dir_id: u64,
    out: *mut CladefsDirentList,
) -> i32 {
    if vol.is_null() || out.is_null() {
        return libc::EINVAL;
    }
    match catch_unwind(AssertUnwindSafe(|| unsafe { &*vol }.inner.readdir(dir_id))) {
        Ok(Ok(dirents)) => {
            let mut names: Vec<Vec<u8>> = Vec::with_capacity(dirents.len());
            let mut entries: Vec<CladefsDirent> = Vec::with_capacity(dirents.len());
            for d in dirents {
                let ptr = d.name.as_ptr();
                let len = d.name.len();
                names.push(d.name);
                entries.push(CladefsDirent {
                    item_id: d.item_id,
                    cookie: d.cookie,
                    item_type: dtype_to_fskit_type(d.d_type),
                    name_ptr: ptr,
                    name_len: len,
                });
            }
            let count = entries.len();
            let mut boxed = Box::new(DirentBox { _names: names, entries });
            let entries_ptr = boxed.entries.as_mut_ptr();
            let opaque = Box::into_raw(boxed).cast::<c_void>();
            unsafe {
                *out = CladefsDirentList { entries: entries_ptr, count, opaque };
            }
            0
        }
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_free_dirents(list: *mut CladefsDirentList) {
    if list.is_null() {
        return;
    }
    let l = unsafe { &mut *list };
    if !l.opaque.is_null() {
        // SAFETY: `opaque` was created by `Box::into_raw(Box<DirentBox>)` in `readdir`.
        unsafe {
            drop(Box::from_raw(l.opaque.cast::<DirentBox>()));
        }
        l.opaque = ptr::null_mut();
        l.entries = ptr::null_mut();
        l.count = 0;
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_reclaim(vol: *const CladefsVolume, item_id: u64) {
    if vol.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        unsafe { &*vol }.inner.reclaim(item_id);
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_sync(vol: *const CladefsVolume) -> i32 {
    if vol.is_null() {
        return libc::EINVAL;
    }
    match catch_unwind(AssertUnwindSafe(|| unsafe { &*vol }.inner.sync())) {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_getxattr(
    vol: *const CladefsVolume,
    item_id: u64,
    name: *const u8,
    name_len: usize,
    out: *mut CladefsByteBuf,
) -> i32 {
    if vol.is_null() || name.is_null() || out.is_null() {
        return libc::EINVAL;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        let name_slice = unsafe { slice::from_raw_parts(name, name_len) };
        unsafe { &*vol }.inner.getxattr(item_id, name_slice)
    })) {
        Ok(Ok(val)) => {
            unsafe { *out = vec_into_bytebuf(val) };
            0
        }
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_setxattr(
    vol: *const CladefsVolume,
    item_id: u64,
    name: *const u8,
    name_len: usize,
    value: *const u8,
    value_len: usize,
    policy_flags: u32,
) -> i32 {
    if vol.is_null() || name.is_null() || (value_len > 0 && value.is_null()) {
        return libc::EINVAL;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        let name_slice = unsafe { slice::from_raw_parts(name, name_len) };
        let val_slice =
            if value_len == 0 { &[] } else { unsafe { slice::from_raw_parts(value, value_len) } };
        unsafe { &*vol }.inner.setxattr(item_id, name_slice, val_slice, policy_flags)
    })) {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_removexattr(
    vol: *const CladefsVolume,
    item_id: u64,
    name: *const u8,
    name_len: usize,
) -> i32 {
    if vol.is_null() || name.is_null() {
        return libc::EINVAL;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        let name_slice = unsafe { slice::from_raw_parts(name, name_len) };
        unsafe { &*vol }.inner.removexattr(item_id, name_slice)
    })) {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_listxattr(
    vol: *const CladefsVolume,
    item_id: u64,
    out_nul_separated: *mut CladefsByteBuf,
) -> i32 {
    if vol.is_null() || out_nul_separated.is_null() {
        return libc::EINVAL;
    }
    match catch_unwind(AssertUnwindSafe(|| unsafe { &*vol }.inner.listxattr(item_id))) {
        Ok(Ok(names)) => {
            let mut joined = Vec::new();
            for n in names {
                joined.extend_from_slice(&n);
                joined.push(0);
            }
            unsafe { *out_nul_separated = vec_into_bytebuf(joined) };
            0
        }
        Ok(Err(e)) => e,
        Err(_) => libc::EIO,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn cladefs_fskit_free_buf(buf: *mut CladefsByteBuf) {
    if buf.is_null() {
        return;
    }
    let b = unsafe { &mut *buf };
    if !b.ptr.is_null() {
        // SAFETY: `ptr`/`len`/`cap` were produced by `vec_into_bytebuf`.
        unsafe {
            drop(Vec::from_raw_parts(b.ptr, b.len, b.cap));
        }
        b.ptr = ptr::null_mut();
        b.len = 0;
        b.cap = 0;
    }
}
