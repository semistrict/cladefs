// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs's own: sqlite_cladefs as a SQLite loadable extension (board 16879), the shared library
//! `libsqlite_cladefs_ext.so`, which any program's SQLite loads (`sqlite3_load_extension`, a Go
//! program's through cgo among them) to register the VFS `cladefs` in it, permanently: its
//! databases are the cells the host's running daemon serves, by ID, opened as a VM process opens
//! them, their pages the daemon's cache's, mapped into the program's memory
//! (`sqlite_cladefs::extension`).
//!
//! The program grants it each cell through C functions no SQL calls (`sqlite_cladefs_grant`,
//! `sqlite_cladefs_revoke`, `include/sqlite_cladefs.h`), and opens the cell's database by the name
//! a grant gives, which no SQL can make up (board 16904):
//!
//! ```text
//! file:NAME?vfs=cladefs
//! ```
//!
//! It makes, takes, forks, syncs, drops and deletes cells through the daemon's control API with C
//! functions of the same header (board 16891), for a program that speaks no gRPC.
//!
//! It speaks the daemon's own wire, which is not frozen: the library goes with the cladefsd it
//! was built with.

// Every unsafe block says why it is sound, other threads included (TASK-444.4).
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(target_os = "linux")]
use std::ffi::{c_char, c_int, c_void};

/// The entry point SQLite looks for in an extension it is given no entry point's name for.
///
/// # Safety
///
/// As SQLite calls an extension's entry point: `message` where it takes an error's message, `api`
/// its functions.
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_extension_init(
    _db: *mut c_void,
    message: *mut *mut c_char,
    api: *const c_void,
) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { sqlite_cladefs::extension::init(api, message) }
}

/// The entry point SQLite names after the library's file, `libsqlite_cladefs_ext.so`: `sqlite3_`,
/// the letters of its name after `lib` and before the first `.`, then `_init`; for a program that
/// names it, or links several extensions.
///
/// # Safety
///
/// As [`sqlite3_extension_init`]'s.
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_sqlitecladefsext_init(
    _db: *mut c_void,
    message: *mut *mut c_char,
    api: *const c_void,
) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { sqlite_cladefs::extension::init(api, message) }
}

/// Grants a SQLite cell of the host's daemon to the VFS, writing the name its database opens by
/// (`include/sqlite_cladefs.h`, `sqlite_cladefs::extension::grant`).
///
/// # Safety
///
/// `socket` and `cell` must be C strings, and `name` hold `len` writable bytes.
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite_cladefs_grant(
    socket: *const c_char,
    cell: *const c_char,
    name: *mut c_char,
    len: usize,
) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { sqlite_cladefs::extension::grant(socket, cell, name, len) }
}

/// Grants a SQLite cell of the host's daemon to the VFS for strictly read-only opens at its latest
/// uploaded bucket state, requiring no placement or fencing token (`include/sqlite_cladefs.h`,
/// `sqlite_cladefs::extension::grant_readonly`, board 16957).
///
/// # Safety
///
/// `socket` and `cell` must be C strings, and `name` hold `len` writable bytes.
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite_cladefs_grant_readonly(
    socket: *const c_char,
    cell: *const c_char,
    name: *mut c_char,
    len: usize,
) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { sqlite_cladefs::extension::grant_readonly(socket, cell, name, len) }
}

/// Boots the daemon this process embeds, from cladefsd's configuration at `config`
/// (`include/sqlite_cladefs.h`, `sqlite_cladefs::extension::boot`).
///
/// # Safety
///
/// `config` must be a C string.
#[cfg(all(target_os = "linux", not(madsim)))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite_cladefs_boot(config: *const c_char) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { sqlite_cladefs::extension::boot(config) }
}

/// Grants a SQLite cell of the daemon this process embeds to the VFS, writing the name its database
/// opens by (`include/sqlite_cladefs.h`, `sqlite_cladefs::extension::grant_embedded`).
///
/// # Safety
///
/// `cell` must be a C string, and `name` hold `len` writable bytes.
#[cfg(all(target_os = "linux", not(madsim)))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite_cladefs_grant_embedded(
    cell: *const c_char,
    flags: u32,
    name: *mut c_char,
    len: usize,
) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { sqlite_cladefs::extension::grant_embedded(cell, flags, name, len) }
}

/// Waits for a deferred database's commits to be durable, calling `done` then
/// (`include/sqlite_cladefs.h`, `sqlite_cladefs::extension::durable`).
///
/// # Safety
///
/// `name` must be a C string; `done` callable from any thread with `arg`, valid until it is.
#[cfg(all(target_os = "linux", not(madsim)))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite_cladefs_durable(
    name: *const c_char,
    done: sqlite_cladefs::extension::Done,
    arg: *mut c_void,
) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { sqlite_cladefs::extension::durable(name, done, arg) }
}

/// Takes back a name [`sqlite_cladefs_grant`] gave (`include/sqlite_cladefs.h`).
///
/// # Safety
///
/// `name` must be a C string.
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite_cladefs_revoke(name: *const c_char) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { sqlite_cladefs::extension::revoke(name) }
}

/// Makes a new SQLite cell, writing its ID in `cell` (`include/sqlite_cladefs.h`,
/// `sqlite_cladefs::extension::create`).
///
/// # Safety
///
/// `control` must be a C string, and `cell` hold `len` writable bytes.
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite_cladefs_create(
    control: *const c_char,
    tenant: u64,
    capacity: u64,
    flags: u32,
    cell: *mut c_char,
    len: usize,
) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { sqlite_cladefs::extension::create(control, tenant, capacity, flags, cell, len) }
}

/// Takes a SQLite cell onto this host at a placement's fencing token (`include/sqlite_cladefs.h`,
/// `sqlite_cladefs::extension::take`).
///
/// # Safety
///
/// `control` and `cell` must be C strings.
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite_cladefs_take(
    control: *const c_char,
    cell: *const c_char,
    token: u64,
    capacity: u64,
    flags: u32,
) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { sqlite_cladefs::extension::take(control, cell, token, capacity, flags) }
}

/// Forks a live SQLite cell, writing the fork's ID in `fork` (`include/sqlite_cladefs.h`,
/// `sqlite_cladefs::extension::fork`).
///
/// # Safety
///
/// `control` and `cell` must be C strings, and `fork` hold `len` writable bytes.
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite_cladefs_fork(
    control: *const c_char,
    cell: *const c_char,
    token: u64,
    flags: u32,
    fork: *mut c_char,
    len: usize,
) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { sqlite_cladefs::extension::fork(control, cell, token, flags, fork, len) }
}

/// Waits for the bucket to hold a cell's commits so far (`include/sqlite_cladefs.h`).
///
/// # Safety
///
/// `control` and `cell` must be C strings.
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite_cladefs_sync(control: *const c_char, cell: *const c_char) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { sqlite_cladefs::extension::sync(control, cell) }
}

/// Deletes this host's copy of a cell (`include/sqlite_cladefs.h`).
///
/// # Safety
///
/// `control` and `cell` must be C strings.
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite_cladefs_drop(control: *const c_char, cell: *const c_char) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { sqlite_cladefs::extension::drop_copy(control, cell) }
}

/// Deletes a cell, its bucket's copy too (`include/sqlite_cladefs.h`).
///
/// # Safety
///
/// `control` and `cell` must be C strings.
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite_cladefs_delete(
    control: *const c_char,
    cell: *const c_char,
) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { sqlite_cladefs::extension::delete(control, cell) }
}

/// Holds a granted cell open, as a connection does (`include/sqlite_cladefs.h`).
///
/// # Safety
///
/// `name` must be a C string.
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite_cladefs_hold(name: *const c_char) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { sqlite_cladefs::extension::hold(name) }
}

/// Lets go of a hold `sqlite_cladefs_hold` took (`include/sqlite_cladefs.h`).
///
/// # Safety
///
/// `name` must be a C string.
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite_cladefs_release(name: *const c_char) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { sqlite_cladefs::extension::release(name) }
}
