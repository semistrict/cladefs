// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What the extension's tests share: its library, loaded into this test's SQLite, rusqlite's, as a
//! program loads it into its own; a daemon's control API; databases opened on the VFS by URI.

#![allow(
    dead_code,
    reason = "shared SQLite extension test harness compiled into multiple test binaries"
)]

use cladefs::cladefsd::control::proto::{CellKind, CreateCellRequest};
use rusqlite::{Connection, OpenFlags};
use std::ffi::{CStr, CString, c_char, c_int};
use std::path::{Path, PathBuf};

/// The extension's shared library: where Bazel's build says (`SQLITE_CLADEFS_EXT`), or, in Cargo's,
/// where Cargo built the package's library for its tests: beside this test in `deps/`, Cargo's
/// layout of old, or, in its build directory's layout, in another of the package's units
/// (`build/sqlite_cladefs_ext/<hash>/`, this test's own among them, CI's runs of 2026-12-08), or
/// uplifted above them; the newest, should several builds have left one.
pub fn library() -> PathBuf {
    const FILE: &str = "libsqlite_cladefs_ext.so";
    if let Some(path) = std::env::var_os("SQLITE_CLADEFS_EXT") {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().unwrap();
    let here = exe.parent().unwrap();
    let mut found: Vec<PathBuf> = here.ancestors().take(5).map(|dir| dir.join(FILE)).collect();
    if let Some(units) = here.parent().and_then(Path::parent)
        && let Ok(entries) = std::fs::read_dir(units)
    {
        for unit in entries.map(|entry| entry.unwrap().path()) {
            found.extend(["out", "deps"].map(|dir| unit.join(dir).join(FILE)));
        }
    }
    let newest = found
        .iter()
        .filter_map(|path| Some((std::fs::metadata(path).ok()?.modified().ok()?, path)))
        .max()
        .map(|(_, path)| path.clone());
    newest.unwrap_or_else(|| {
        panic!("no {FILE} in {found:?}, as Cargo builds it, and SQLITE_CLADEFS_EXT names none")
    })
}

/// Loads the extension into this test's SQLite, by `entry`, or by its default entry point.
pub fn load(entry: Option<&str>) {
    let loader = Connection::open_in_memory().unwrap();
    // SAFETY: the extension's library, built with this test.
    unsafe {
        loader.load_extension_enable().unwrap();
        loader.load_extension(library(), entry).unwrap();
    }
}

/// A new cell of the default tenant's of `kind`, as a program makes one (CreateCell); or, given
/// `cell`, the cell kept in the daemon's bucket, taken (CreateCell's `cell`).
pub fn make_cell(
    control: &cladefs::testing::Control,
    kind: CellKind,
    cell: Option<cladefs::CellId>,
) -> cladefs::CellId {
    let request = CreateCellRequest {
        capacity: 1 << 30,
        kind: kind as i32,
        tenant: cell.map_or(0, |cell| cell.tenant),
        cell: cell.map_or(0, |cell| cell.id),
        ..Default::default()
    };
    let made = control.call(async |client| client.create_cell(request).await).unwrap();
    cladefs::CellId { tenant: made.tenant, id: made.cell }
}

/// A new SQLite cell, or the one kept in the bucket taken, as [`make_cell`] makes it.
pub fn sqlite_cell(
    control: &cladefs::testing::Control,
    cell: Option<cladefs::CellId>,
) -> cladefs::CellId {
    make_cell(control, CellKind::Sqlite, cell)
}

/// The library's function `symbol`, as a program finds it once SQLite loaded the library.
fn function(symbol: &CStr) -> *mut std::ffi::c_void {
    let path = CString::new(library().into_os_string().into_encoded_bytes()).unwrap();
    // SAFETY: the library SQLite loaded already (`RTLD_NOLOAD`), which stays loaded for good.
    let library = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_NOLOAD) };
    assert!(!library.is_null(), "the extension's library is not loaded: load it first");
    // SAFETY: a lookup of a C string in a library loaded.
    let found = unsafe { libc::dlsym(library, symbol.as_ptr()) };
    assert!(!found.is_null(), "the library has no {symbol:?}");
    found
}

/// Calls `symbol` (either `sqlite_cladefs_grant` or `sqlite_cladefs_grant_readonly`) and returns
/// the granted capability name, or its errno.
fn grant_by(symbol: &CStr, socket: &Path, cell: &str) -> Result<String, i32> {
    type Grant = unsafe extern "C" fn(*const c_char, *const c_char, *mut c_char, usize) -> c_int;
    // SAFETY: `sqlite_cladefs_grant` / `sqlite_cladefs_grant_readonly` match this C signature
    // (include/sqlite_cladefs.h).
    let grant = unsafe { std::mem::transmute::<*mut std::ffi::c_void, Grant>(function(symbol)) };
    let socket = CString::new(socket.as_os_str().as_encoded_bytes()).unwrap();
    let cell = CString::new(cell).unwrap();
    let mut name = [0 as c_char; 27];
    // SAFETY: C strings, and room of `name.len()` bytes.
    match unsafe { grant(socket.as_ptr(), cell.as_ptr(), name.as_mut_ptr(), name.len()) } {
        0 => {
            // SAFETY: a C string `grant` wrote.
            Ok(unsafe { CStr::from_ptr(name.as_ptr()) }.to_str().unwrap().to_owned())
        }
        errno => Err(errno),
    }
}

/// The name `sqlite_cladefs_grant` gives SQLite cell `cell` of the daemon at `socket`, or its errno.
pub fn grant(socket: &Path, cell: &str) -> Result<String, i32> {
    grant_by(c"sqlite_cladefs_grant", socket, cell)
}

/// The read-only capability name `sqlite_cladefs_grant_readonly` gives SQLite cell `cell` of the
/// daemon at `socket`, or its errno (board 16957).
pub fn grant_readonly(socket: &Path, cell: &str) -> Result<String, i32> {
    grant_by(c"sqlite_cladefs_grant_readonly", socket, cell)
}

/// Takes back `name` (`sqlite_cladefs_revoke`): 0, or its errno.
pub fn revoke(name: &str) -> i32 {
    type Revoke = unsafe extern "C" fn(*const c_char) -> c_int;
    // SAFETY: the library's `sqlite_cladefs_revoke`, of this type (include/sqlite_cladefs.h).
    let revoke = unsafe {
        std::mem::transmute::<*mut std::ffi::c_void, Revoke>(function(c"sqlite_cladefs_revoke"))
    };
    let name = CString::new(name).unwrap();
    // SAFETY: a C string.
    unsafe { revoke(name.as_ptr()) }
}

/// The database `name` on the VFS `cladefs` (`file:NAME?vfs=cladefs`), reading in place.
pub fn open(name: &str) -> rusqlite::Result<Connection> {
    open_uri(&format!("file:{name}?vfs=cladefs"))
}

/// The database `name` on the VFS `cladefs` opened read-only (`file:NAME?vfs=cladefs&mode=ro`).
pub fn open_ro(name: &str) -> rusqlite::Result<Connection> {
    let uri = format!("file:{name}?vfs=cladefs&mode=ro");
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
    let connection = Connection::open_with_flags(&uri, flags)?;
    connection.execute_batch("PRAGMA mmap_size = 1073741824")?;
    Ok(connection)
}

/// The database at `uri`, reading in place.
pub fn open_uri(uri: &str) -> rusqlite::Result<Connection> {
    let connection = Connection::open_with_flags(uri, OpenFlags::default())?;
    connection.execute_batch("PRAGMA mmap_size = 1073741824")?;
    Ok(connection)
}

/// How many rows the log holds.
pub fn rows(connection: &Connection) -> rusqlite::Result<i64> {
    connection.query_row("SELECT count(*) FROM log", [], |row| row.get(0))
}

/// The library's function `symbol`, of type `F`, as a program finds it once SQLite loaded the
/// library.
///
/// # Safety
///
/// `F` must be the type `include/sqlite_cladefs.h` declares `symbol` of.
unsafe fn typed<F: Copy>(symbol: &CStr) -> F {
    let found = function(symbol);
    // SAFETY: as the caller promises, of the size of a function's pointer.
    unsafe { std::mem::transmute_copy::<*mut std::ffi::c_void, F>(&found) }
}

/// `text` as a C string.
fn c(text: impl AsRef<std::ffi::OsStr>) -> CString {
    CString::new(text.as_ref().as_encoded_bytes()).unwrap()
}

/// What a function writing a cell's ID wrote, or its errno.
fn written(errno: c_int, out: &[c_char]) -> Result<cladefs::CellId, i32> {
    match errno {
        // SAFETY: a C string the function wrote.
        0 => Ok(unsafe { CStr::from_ptr(out.as_ptr()) }.to_str().unwrap().parse().unwrap()),
        errno => Err(errno),
    }
}

/// `SQLITE_CLADEFS_CELL_BYTES`.
const CELL_BYTES: usize = 28;
/// `SQLITE_CLADEFS_WAL`.
pub const WAL: u32 = 1;
/// `SQLITE_CLADEFS_DROP_WAL`.
pub const DROP_WAL: u32 = 2;

/// A new SQLite cell of the default tenant's (`sqlite_cladefs_create`), or its errno.
pub fn create(control: &Path, capacity: u64, flags: u32) -> Result<cladefs::CellId, i32> {
    type Create = unsafe extern "C" fn(*const c_char, u64, u64, u32, *mut c_char, usize) -> c_int;
    // SAFETY: its type in the header.
    let create = unsafe { typed::<Create>(c"sqlite_cladefs_create") };
    let mut cell = [0 as c_char; CELL_BYTES];
    // SAFETY: a C string, and room of `cell.len()` bytes.
    let errno =
        unsafe { create(c(control).as_ptr(), 0, capacity, flags, cell.as_mut_ptr(), cell.len()) };
    written(errno, &cell)
}

/// Takes `cell` onto the daemon whose control socket is `control` at `token`
/// (`sqlite_cladefs_take`): 0, or its errno.
pub fn take(control: &Path, cell: &str, token: u64, flags: u32) -> i32 {
    type Take = unsafe extern "C" fn(*const c_char, *const c_char, u64, u64, u32) -> c_int;
    // SAFETY: its type in the header.
    let take = unsafe { typed::<Take>(c"sqlite_cladefs_take") };
    // SAFETY: C strings.
    unsafe { take(c(control).as_ptr(), c(cell).as_ptr(), token, 1 << 30, flags) }
}

/// A fork of `cell` as it is now, placed at `token` (`sqlite_cladefs_fork`), or its errno.
pub fn fork(control: &Path, cell: &str, token: u64) -> Result<cladefs::CellId, i32> {
    fork_flags(control, cell, token, 0)
}

/// Like [`fork`], passing explicit `flags` (`SQLITE_CLADEFS_WAL`).
pub fn fork_flags(
    control: &Path,
    cell: &str,
    token: u64,
    flags: u32,
) -> Result<cladefs::CellId, i32> {
    type Fork =
        unsafe extern "C" fn(*const c_char, *const c_char, u64, u32, *mut c_char, usize) -> c_int;
    // SAFETY: its type in the header.
    let fork = unsafe { typed::<Fork>(c"sqlite_cladefs_fork") };
    let mut out = [0 as c_char; CELL_BYTES];
    // SAFETY: C strings, and room of `out.len()` bytes.
    let errno = unsafe {
        fork(c(control).as_ptr(), c(cell).as_ptr(), token, flags, out.as_mut_ptr(), out.len())
    };
    written(errno, &out)
}

/// One of the calls of a cell alone, `symbol` (`sqlite_cladefs_sync`, `_drop`, `_delete`): 0, or
/// its errno.
pub fn of_cell(symbol: &CStr, control: &Path, cell: &str) -> i32 {
    type OfCell = unsafe extern "C" fn(*const c_char, *const c_char) -> c_int;
    // SAFETY: the type of each of them in the header.
    let call = unsafe { typed::<OfCell>(symbol) };
    // SAFETY: C strings.
    unsafe { call(c(control).as_ptr(), c(cell).as_ptr()) }
}

/// `sqlite_cladefs_hold` or `sqlite_cladefs_release` (`symbol`) of `name`: 0, or its errno.
pub fn by_name(symbol: &CStr, name: &str) -> i32 {
    type ByName = unsafe extern "C" fn(*const c_char) -> c_int;
    // SAFETY: the type of each of them in the header.
    let call = unsafe { typed::<ByName>(symbol) };
    // SAFETY: a C string.
    unsafe { call(c(name).as_ptr()) }
}
