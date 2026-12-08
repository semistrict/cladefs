// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the VFS [`VFS`] registered in the SQLite that loads this crate as a loadable extension
//! (board 16879), serving the cells the host's daemon serves, each by its ID ([`Cells`]): what
//! `sqlite_cladefs_ext`'s shared library exports, for any program's SQLite to load, a Go
//! program's (cgo) among them. A database opened on it is a cell of the daemon already running on
//! the host, as a VM process opens one: its pages the daemon's cache's, mapped into the program's
//! memory, one copy for the host's VMs and programs alike.
//!
//! The extension calls that SQLite alone, through the table of its functions SQLite hands an
//! extension's entry point (`sqlite3_api_routines`, sqlite3ext.h): never the copy this crate links,
//! rusqlite's, a VFS registered in which no connection of the program's would find. libsqlite3-sys's
//! `loadable_extension` feature, which would route rusqlite's own calls so, replaces its `bundled`
//! one, which the rest of the workspace builds with: one set of features a crate, in Cargo's build
//! and in Bazel's.

use crate::Options;
use crate::daemon::Cells;
use crate::vfs::{Sqlite, UriParameter, VfsFind, VfsRegister, VfsUnregister, register_permanently};
use anyhow::{Context as _, Error, ensure};
use rusqlite::ffi;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::mem::transmute;
use std::sync::{LazyLock, Mutex};

/// The VFS's name: `file:TENANT/CELL?vfs=cladefs&socket=PATH`.
pub const VFS: &CStr = c"cladefs";

/// The oldest SQLite the extension registers in: 3.21.0, the first to tell a VFS
/// `SQLITE_FCNTL_COMMIT_PHASETWO`, which commits a transaction under `locking_mode=EXCLUSIVE` with
/// `synchronous=OFF` (board 8400).
const OLDEST: c_int = 3_021_000;

/// The places in `sqlite3_api_routines` of the functions the extension calls: its fields, in
/// sqlite3ext.h's order, every one a function's pointer, which SQLite only ever appends to.
mod at {
    pub const LIBVERSION_NUMBER: usize = 67;
    pub const MALLOC: usize = 68;
    pub const VFS_FIND: usize = 141;
    pub const VFS_REGISTER: usize = 142;
    pub const VFS_UNREGISTER: usize = 143;
    pub const URI_PARAMETER: usize = 189;
}

/// A function of `sqlite3_api_routines`, of no type yet.
type Raw = unsafe extern "C" fn();

/// A function of `sqlite3_api_routines`, as its table holds it.
type Function = Option<Raw>;

/// The function at `at` of `api`, SQLite's table of its functions.
///
/// # Safety
///
/// `api` must be the table SQLite hands an extension, holding at least `at + 1` functions.
unsafe fn function(api: *const Function, at: usize) -> Result<Raw, Error> {
    // SAFETY: as the caller promises, a function's place of the table.
    let function = unsafe { *api.add(at) };
    function.with_context(|| format!("SQLite's extension functions have none at {at}"))
}

impl Sqlite {
    /// The SQLite whose functions `api` holds, as SQLite hands them to an extension, no older than
    /// [`OLDEST`].
    ///
    /// # Safety
    ///
    /// `api` must be the `sqlite3_api_routines` SQLite passed an extension's entry point.
    unsafe fn loading(api: *const c_void) -> Result<Self, Error> {
        let api = api.cast::<Function>();
        ensure!(!api.is_null(), "loaded with no SQLite functions: not by sqlite3_load_extension");
        // SAFETY: each is the function its place in the table holds, of the type sqlite3ext.h
        // declares for it; the table holds `libversion_number` in every SQLite, and every
        // function here in any of [`OLDEST`] on, which the version says it is.
        unsafe {
            let version = function(api, at::LIBVERSION_NUMBER)?;
            let version = transmute::<Raw, unsafe extern "C" fn() -> c_int>(version)();
            ensure!(version >= OLDEST, "SQLite {version} is older than {OLDEST}");
            Ok(Self {
                vfs_find: transmute::<Raw, VfsFind>(function(api, at::VFS_FIND)?),
                vfs_register: transmute::<Raw, VfsRegister>(function(api, at::VFS_REGISTER)?),
                vfs_unregister: transmute::<Raw, VfsUnregister>(function(api, at::VFS_UNREGISTER)?),
                uri_parameter: transmute::<Raw, UriParameter>(function(api, at::URI_PARAMETER)?),
            })
        }
    }
}

/// The extension's entry point: registers [`VFS`] in the SQLite whose functions `api` holds,
/// unless it is registered already, as it is once one of the program's connections loaded the
/// extension. `SQLITE_OK_LOAD_PERMANENTLY`, the shared library kept loaded, as the VFS is of it; or
/// `SQLITE_ERROR`, saying why in `message`.
///
/// # Safety
///
/// As SQLite calls an extension's entry point: `api` its functions, `message` where it takes an
/// error's message, which it frees.
pub unsafe fn init(api: *const c_void, message: *mut *mut c_char) -> c_int {
    // SAFETY: as the caller promises.
    match unsafe { register(api) } {
        Ok(()) => ffi::SQLITE_OK_LOAD_PERMANENTLY,
        Err(error) => {
            log::error!("sqlite_cladefs: loading the extension: {error:#}");
            // SAFETY: as the caller promises.
            unsafe { say(api, message, &format!("sqlite_cladefs: {error:#}")) };
            ffi::SQLITE_ERROR
        }
    }
}

/// Registers [`VFS`] in the SQLite whose functions `api` holds, unless it is registered already.
///
/// # Safety
///
/// As [`init`]'s.
unsafe fn register(api: *const c_void) -> Result<(), Error> {
    say_on_stderr();
    // SAFETY: as the caller promises.
    let sqlite = unsafe { Sqlite::loading(api) }?;
    // The process's: the shared library is loaded once a process, and registers the VFS once in
    // each SQLite that loads it, however many of their connections do, at once or not.
    static REGISTERING: Mutex<()> = Mutex::new(());
    // The process's: the cells it opens, each once, whichever SQLite opens it.
    static CELLS: LazyLock<Cells> = LazyLock::new(|| Cells::new(Options::default()));
    let _registering = REGISTERING.lock().unwrap();
    match sqlite.has_vfs(VFS) {
        true => Ok(()),
        false => register_permanently(VFS, sqlite, &*CELLS),
    }
}

/// Sets `*message` to `text`, in memory of the SQLite whose functions `api` holds, which frees it:
/// nothing if it has none to give, or `api` none at all.
///
/// # Safety
///
/// As [`init`]'s.
unsafe fn say(api: *const c_void, message: *mut *mut c_char, text: &str) {
    let api = api.cast::<Function>();
    if api.is_null() || message.is_null() {
        return;
    }
    let text = text.replace('\0', " ");
    let Ok(len) = c_int::try_from(text.len() + 1) else { return };
    // SAFETY: `malloc` is at its place in every SQLite, of the type sqlite3ext.h declares; what it
    // gives is `len` bytes, or none.
    unsafe {
        let Ok(malloc) = function(api, at::MALLOC) else { return };
        let malloc = transmute::<Raw, unsafe extern "C" fn(c_int) -> *mut c_void>(malloc);
        let out = malloc(len).cast::<u8>();
        if out.is_null() {
            return;
        }
        std::ptr::copy_nonoverlapping(text.as_ptr(), out, text.len());
        *out.add(text.len()) = 0;
        *message = out.cast();
    }
}

/// Says what goes wrong on the program's standard error, warnings and errors: otherwise a program
/// would see only SQLite's codes ("unable to open database file"). The extension's own `log`,
/// which nothing else in its shared library sets: set once, by the first loading.
fn say_on_stderr() {
    struct Stderr;
    impl log::Log for Stderr {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.level() <= log::Level::Warn
        }
        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                eprintln!("{}: {}", record.level(), record.args());
            }
        }
        fn flush(&self) {}
    }
    static STDERR: Stderr = Stderr;
    if log::set_logger(&STDERR).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
}
