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
//! ```text
//! file:TENANT/CELL?vfs=cladefs&socket=/run/cladefsd/vm.sock
//! ```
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
