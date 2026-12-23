// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the VFS [`VFS`] registered in the SQLite that loads this crate as a loadable extension
//! (board 16879), serving the SQLite cells the host's daemon serves, each by a name the program
//! granted for it ([`grant`], [`Cells`]): what `sqlite_cladefs_ext`'s shared library exports, for
//! any program's SQLite to load, a Go program's (cgo) among them. A database opened on it is a cell
//! of the daemon already running on the host, as a VM process opens one: its pages the daemon's
//! cache's, mapped into the program's memory, one copy for the host's VMs and programs alike.
//!
//! The program grants a cell through a C function ([`grant`]), which no SQL calls, and opens it by
//! the name it is given: SQL reaches no cell but those whose names it is given (board 16904).
//!
//! The extension calls that SQLite alone, through the table of its functions SQLite hands an
//! extension's entry point (`sqlite3_api_routines`, sqlite3ext.h): never the copy this crate links,
//! rusqlite's, a VFS registered in which no connection of the program's would find. libsqlite3-sys's
//! `loadable_extension` feature, which would route rusqlite's own calls so, replaces its `bundled`
//! one, which the rest of the workspace builds with: one set of features a crate, in Cargo's build
//! and in Bazel's.

use crate::Options;
use crate::daemon::Cells;
use crate::vfs::{Sqlite, VfsFind, VfsRegister, VfsUnregister, register_permanently};
use anyhow::{Context as _, Error, ensure};
use rusqlite::ffi;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::mem::transmute;
use std::sync::{LazyLock, Mutex};

/// The VFS's name: `file:NAME?vfs=cladefs`, `NAME` one [`grant`] gave.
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

/// The process's: the cells it grants and opens, each once, whichever SQLite opens it.
static CELLS: LazyLock<Cells> = LazyLock::new(|| Cells::new(Options::default()));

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
    // The process has one stderr logger for the extension, outside the simulation.
    static STDERR: Stderr = Stderr;
    if log::set_logger(&STDERR).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
}

/// The bytes [`grant`] writes a name in at most: its 26 digits and a NUL.
pub const NAME_BYTES: usize = 27;

/// Grants the SQLite cell `cell` (`TENANT/CELL`, base 32, as the daemon's VM socket writes it),
/// which the daemon listening at `socket` serves, to the extension's VFS, writing the name its
/// database opens by from then on (`file:NAME?vfs=cladefs`) in `name`, [`NAME_BYTES`] at least: the
/// name it was granted by, if it was ([`Cells::grant`]). 0, or an errno: `EINVAL` for an argument
/// that is no C string or no cell, `ERANGE` for room too small, `EIO` for no randomness.
///
/// A C function, which no SQL calls: SQL reaches no cell but those whose names it is given.
///
/// # Safety
///
/// `socket` and `cell` must be C strings, and `name` hold `len` writable bytes.
pub unsafe fn grant(
    socket: *const c_char,
    cell: *const c_char,
    name: *mut c_char,
    len: usize,
) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { grant_with(socket, cell, name, len, false) }
}

/// Grants an uploaded immutable version `cell` (`TENANT/CELL@VERSION`, non-zero decimal version)
/// on the daemon listening at `socket` for strictly read-only opens, requiring no placement or
/// fencing token and writing nothing to the cell's head.
///
/// Writes the capability name (`file:NAME?vfs=cladefs&mode=ro`) into `name` (`len` >=
/// [`NAME_BYTES`]). Writes through the opened database fail with `SQLITE_READONLY` even if the
/// caller omits `mode=ro`. Returns 0 or an errno (`EINVAL`, `ERANGE`, `EIO`).
///
/// # Safety
///
/// `socket` and `cell` must be C strings, and `name` hold `len` writable bytes.
pub unsafe fn grant_readonly(
    socket: *const c_char,
    cell: *const c_char,
    name: *mut c_char,
    len: usize,
) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { grant_with(socket, cell, name, len, true) }
}

/// Shared implementation of [`grant`] and [`grant_readonly`].
///
/// # Safety
///
/// `socket` and `cell` must be C strings, and `name` hold `len` writable bytes.
unsafe fn grant_with(
    socket: *const c_char,
    cell: *const c_char,
    name: *mut c_char,
    len: usize,
    read_only: bool,
) -> c_int {
    say_on_stderr();
    // SAFETY: as the caller promises.
    let (socket, cell) = unsafe { (text(socket), text(cell)) };
    let (Some(socket), Some(cell_str)) = (socket, cell) else { return libc::EINVAL };
    let path = std::path::Path::new(socket);
    match read_only {
        true => {
            let Some((cell_part, ver_part)) = cell_str.rsplit_once('@') else {
                return libc::EINVAL;
            };
            let Ok(cell) = cell_part.parse::<cladefs::CellId>() else { return libc::EINVAL };
            let Ok(version) = ver_part.parse::<u64>() else { return libc::EINVAL };
            if version == 0 {
                return libc::EINVAL;
            }
            // SAFETY: as the caller promises.
            unsafe { granting(cell_str, name, len, || CELLS.grant_read_only(path, cell, version)) }
        }
        false => {
            let Ok(cell) = cell_str.parse::<cladefs::CellId>() else { return libc::EINVAL };
            // SAFETY: as the caller promises.
            unsafe { granting(cell_str, name, len, || CELLS.grant(path, cell)) }
        }
    }
}

/// `grant_embedded`'s flag: the cell's commits are ordered as SQLite makes them, and durable once
/// [`durable`] reports success. The program can overlap waits for different cells and must
/// acknowledge each commit only after its wait succeeds (`SQLITE_CLADEFS_DEFERRED`).
pub const DEFERRED: u32 = 1;

/// Grants, as [`grant`] does, the SQLite cell `cell` of the daemon this process embeds ([`boot`]):
/// its database opens in this process, with no connection, window or thread of its own; with
/// [`DEFERRED`] in `flags`, its commits durable once [`durable`] says. 0, or an errno as
/// [`grant`]'s, `EINVAL` for a flag unknown too.
///
/// # Safety
///
/// `cell` must be a C string, and `name` hold `len` writable bytes.
#[cfg(not(madsim))]
pub unsafe fn grant_embedded(
    cell: *const c_char,
    flags: u32,
    name: *mut c_char,
    len: usize,
) -> c_int {
    say_on_stderr();
    if flags & !DEFERRED != 0 {
        return libc::EINVAL;
    }
    // SAFETY: as the caller promises.
    let Some(cell_str) = (unsafe { text(cell) }) else { return libc::EINVAL };
    let Ok(cell) = cell_str.parse::<cladefs::CellId>() else { return libc::EINVAL };
    let deferred = flags & DEFERRED != 0;
    // SAFETY: as the caller promises.
    unsafe { granting(cell_str, name, len, || CELLS.grant_embedded(cell, deferred)) }
}

/// Writes the name `grant` gives `cell_str` in `name`, which holds `len` bytes: 0, or an errno.
///
/// # Safety
///
/// `name` must hold `len` writable bytes, or be null.
unsafe fn granting(
    cell_str: &str,
    name: *mut c_char,
    len: usize,
    grant: impl FnOnce() -> Result<String, Error>,
) -> c_int {
    if name.is_null() || len < NAME_BYTES {
        return libc::ERANGE;
    }
    match grant() {
        Ok(granted) => {
            // SAFETY: `name` holds `len` bytes, at least the name's and its NUL.
            unsafe {
                std::ptr::copy_nonoverlapping(granted.as_ptr(), name.cast::<u8>(), granted.len());
                *name.add(granted.len()) = 0;
            }
            0
        }
        Err(error) => {
            log::error!("sqlite_cladefs: granting cell {cell_str}: {error:#}");
            libc::EIO
        }
    }
}

/// What [`durable`] calls once the commits it waits for are durable, or failed: with its `arg`,
/// and 0 or the errno of the failure; from a thread of the daemon's, so that it must not block,
/// nor call SQLite or the extension.
pub type Done = Option<unsafe extern "C" fn(arg: *mut c_void, errno: c_int)>;

/// Waits, on the embedded daemon's runtime, for the commits so far of the database open as `name`
/// (granted [`DEFERRED`]) to be durable, then calls `done(arg, 0)`, or `done(arg, errno)` if they
/// failed (`EIO` too for a wait that panicked), once, from a thread of the daemon's: the program
/// acknowledges those commits then. 0 once the wait is started, or an errno, `done` never called:
/// `EINVAL` for a name that is no C string or no `done`, `ENOENT` for a database not open,
/// `EOPNOTSUPP` for one whose commits are durable as made (no deferred grant), `ESRCH` for no
/// daemon embedded.
///
/// # Safety
///
/// `name` must be a C string; `done`, callable from any thread with `arg`, which must be valid
/// until it is.
#[cfg(not(madsim))]
pub unsafe fn durable(name: *const c_char, done: Done, arg: *mut c_void) -> c_int {
    // SAFETY: as the caller promises.
    let (Some(name), Some(done)) = (unsafe { text(name) }, done) else { return libc::EINVAL };
    let Some(daemon) = libcladefs::Daemon::current().filter(libcladefs::Daemon::is_booted) else {
        return libc::ESRCH;
    };
    // One look: the database found, and its wait, if it defers durability; never a second look
    // that, the database closed meanwhile, would say "durable as made" of one that is not.
    let Some(database) = <Cells as crate::Databases>::find(&CELLS, name) else {
        return libc::ENOENT;
    };
    let Some(wait) = database.durable() else { return libc::EOPNOTSUPP };
    drop(database);
    /// `arg`, sent to the daemon's thread that calls `done` with it, as the caller promised.
    struct Arg(*mut c_void);
    // SAFETY: the caller promises `done` takes `arg` from any thread.
    unsafe impl Send for Arg {}
    let arg = Arg(arg);
    daemon.spawn(async move {
        // A wait that panicked answers too: `done` is called once, whatever ends the wait.
        let waited = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(wait)).await;
        let errno = match waited {
            Ok(Ok(())) => 0,
            Ok(Err(error)) => {
                log::error!("sqlite_cladefs: making a cell's commits durable: {error:#}");
                errno_of(&error)
            }
            // Panic payload from `catch_unwind` is reported to the C caller as `EIO`.
            Err(_) => {
                log::error!("sqlite_cladefs: a wait making a cell's commits durable panicked");
                libc::EIO
            }
        };
        let arg = arg;
        // SAFETY: as the caller promised: `done` takes `arg`, valid until this call.
        unsafe { done(arg.0, errno) };
    });
    0
}

/// The errno `error` carries: the daemon's, said over a socket or embedded; else `EIO`.
fn errno_of(error: &Error) -> c_int {
    error
        .chain()
        .find_map(|cause| {
            (cause.downcast_ref::<cladefs::Error>().and_then(cladefs::Error::errno))
                .or_else(|| cause.downcast_ref::<cladefs::Errno>().copied())
        })
        .map_or(libc::EIO, |errno| errno.raw())
}

/// Boots the daemon this process embeds (libcladefs) from the cladefsd configuration at `config`
/// (a TOML file, `cladefsd --config`'s): its disks, WAL, bucket and memory budget, and the sockets
/// it names, its control socket among them, which the control functions here reach it at. Its cells
/// granted with no socket ([`grant`]) open in this process then, with no connection, window or
/// thread of their own. Once a process, which runs no other daemon. 0, or an errno: `EINVAL` for a
/// path that is no C string or a configuration refused, `EEXIST` if this process made its daemon
/// already, `EIO` for a boot that failed (its error logged).
///
/// # Safety
///
/// `config` must be a C string.
#[cfg(not(madsim))]
pub unsafe fn boot(config: *const c_char) -> c_int {
    say_on_stderr();
    // SAFETY: as the caller promises.
    let Some(path) = (unsafe { text(config) }) else { return libc::EINVAL };
    let config = match libcladefs::Config::from_file(path) {
        Ok(config) => config,
        Err(error) => {
            log::error!("sqlite_cladefs: reading the daemon's configuration {path}: {error:#}");
            return libc::EINVAL;
        }
    };
    let daemon = match libcladefs::Daemon::new() {
        Ok(daemon) => daemon,
        Err(error) => {
            log::error!("sqlite_cladefs: embedding a daemon: {error:#}");
            return libc::EEXIST;
        }
    };
    match futures::executor::block_on(daemon.boot(config)) {
        Ok(()) => 0,
        Err(error) => {
            log::error!("sqlite_cladefs: booting the embedded daemon from {path}: {error:#}");
            libc::EIO
        }
    }
}

/// Takes back the name `name` [`grant`] gave: no database opens by it from then on, but those
/// open keep it. 0, or `ENOENT` if it gave none such, `EINVAL` if `name` is no C string.
///
/// # Safety
///
/// `name` must be a C string.
pub unsafe fn revoke(name: *const c_char) -> c_int {
    // SAFETY: as the caller promises.
    let Some(name) = (unsafe { text(name) }) else { return libc::EINVAL };
    match CELLS.revoke(name) {
        true => 0,
        false => libc::ENOENT,
    }
}

/// The cell `text` names (`TENANT/CELL`, base 32), a C string: none if it names none.
///
/// # Safety
///
/// `text` must be a C string or null.
unsafe fn cell(text: *const c_char) -> Option<cladefs::CellId> {
    // SAFETY: as the caller promises.
    unsafe { self::text(text) }?.parse().ok()
}

/// Writes `cell` as text, NUL-terminated, in `out`, which holds `len` bytes: 0, or `ERANGE` for
/// room too small.
///
/// # Safety
///
/// `out` must hold `len` writable bytes, or be null.
unsafe fn write_cell(cell: cladefs::CellId, out: *mut c_char, len: usize) -> c_int {
    let text = cell.to_string();
    if out.is_null() || len <= text.len() {
        return libc::ERANGE;
    }
    // SAFETY: `out` holds `len` bytes, more than the text's.
    unsafe {
        std::ptr::copy_nonoverlapping(text.as_ptr(), out.cast::<u8>(), text.len());
        *out.add(text.len()) = 0;
    }
    0
}

/// The control socket `socket` names, a C string: none if it is null or not UTF-8.
///
/// # Safety
///
/// `socket` must be a C string or null.
unsafe fn socket<'a>(socket: *const c_char) -> Option<&'a std::path::Path> {
    // SAFETY: as the caller promises.
    unsafe { text(socket) }.map(std::path::Path::new)
}

/// What a control call answered, as the C functions return it: 0, or its errno.
fn errno<T>(result: Result<T, c_int>) -> c_int {
    result.map_or_else(|errno| errno, |_| 0)
}

/// Makes a new SQLite cell (`crate::control::create`), writing its ID in `cell`, which holds `len`
/// bytes, [`crate::control::CELL_BYTES`] at least. 0, or an errno: `EINVAL` for an argument that is
/// no C string or a flag unknown, `ERANGE` for room too small, the daemon's otherwise.
///
/// # Safety
///
/// `socket` must be a C string, and `cell` hold `len` writable bytes.
pub unsafe fn create(
    socket: *const c_char,
    tenant: u64,
    capacity: u64,
    flags: u32,
    cell: *mut c_char,
    len: usize,
) -> c_int {
    say_on_stderr();
    // SAFETY: as the caller promises.
    let Some(socket) = (unsafe { self::socket(socket) }) else { return libc::EINVAL };
    if cell.is_null() || len < crate::control::CELL_BYTES {
        return libc::ERANGE;
    }
    match crate::control::create(socket, tenant, capacity, flags) {
        // SAFETY: as the caller promises.
        Ok(made) => unsafe { write_cell(made, cell, len) },
        Err(errno) => errno,
    }
}

/// Takes the SQLite cell `cell` onto this host at the placement `token` (`crate::control::take`).
/// 0, or an errno: `EINVAL` for an argument that is no C string, no cell, cell ID 0, or an
/// unknown flag; the daemon's otherwise (`ESTALE` for a strictly smaller token `<` on a remote
/// take; equal tokens `==` are accepted as idempotent retries so callers must assign strictly
/// greater tokens per distinct placement).
///
/// # Safety
///
/// `socket` and `cell` must be C strings.
pub unsafe fn take(
    socket: *const c_char,
    cell: *const c_char,
    token: u64,
    capacity: u64,
    flags: u32,
) -> c_int {
    say_on_stderr();
    // SAFETY: as the caller promises.
    let (socket, cell) = unsafe { (self::socket(socket), self::cell(cell)) };
    let (Some(socket), Some(cell)) = (socket, cell) else { return libc::EINVAL };
    errno(crate::control::take(socket, cell, token, capacity, flags))
}

/// Forks the SQLite cell `cell` as it is now (`crate::control::fork`), writing the fork's ID in
/// `fork`, which holds `len` bytes. 0, or an errno as [`create`]'s.
///
/// # Safety
///
/// `socket` and `cell` must be C strings, and `fork` hold `len` writable bytes.
pub unsafe fn fork(
    socket: *const c_char,
    cell: *const c_char,
    token: u64,
    flags: u32,
    fork: *mut c_char,
    len: usize,
) -> c_int {
    say_on_stderr();
    // SAFETY: as the caller promises.
    let (socket, cell) = unsafe { (self::socket(socket), self::cell(cell)) };
    let (Some(socket), Some(cell)) = (socket, cell) else { return libc::EINVAL };
    if fork.is_null() || len < crate::control::CELL_BYTES {
        return libc::ERANGE;
    }
    match crate::control::fork(socket, cell, token, flags) {
        // SAFETY: as the caller promises.
        Ok(forked) => unsafe { write_cell(forked, fork, len) },
        Err(errno) => errno,
    }
}

/// A control call of `cell` alone: `call` on the cell `cell` names, at the daemon `socket` names.
/// 0, or an errno: `EINVAL` for an argument that is no C string or no cell, the daemon's otherwise.
///
/// # Safety
///
/// `socket` and `cell` must be C strings.
unsafe fn of_cell(
    socket: *const c_char,
    cell: *const c_char,
    call: fn(&std::path::Path, cladefs::CellId) -> Result<(), c_int>,
) -> c_int {
    say_on_stderr();
    // SAFETY: as the caller promises.
    let (socket, cell) = unsafe { (self::socket(socket), self::cell(cell)) };
    let (Some(socket), Some(cell)) = (socket, cell) else { return libc::EINVAL };
    errno(call(socket, cell))
}

/// Waits for the bucket to hold `cell`'s commits so far (`crate::control::sync`), as [`of_cell`].
///
/// # Safety
///
/// As [`of_cell`]'s.
pub unsafe fn sync(socket: *const c_char, cell: *const c_char) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { of_cell(socket, cell, crate::control::sync) }
}

/// Deletes this host's copy of `cell` (`crate::control::drop_copy`), as [`of_cell`].
///
/// # Safety
///
/// As [`of_cell`]'s.
pub unsafe fn drop_copy(socket: *const c_char, cell: *const c_char) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { of_cell(socket, cell, crate::control::drop_copy) }
}

/// Deletes `cell` (`crate::control::delete`), as [`of_cell`].
///
/// # Safety
///
/// As [`of_cell`]'s.
pub unsafe fn delete(socket: *const c_char, cell: *const c_char) -> c_int {
    // SAFETY: as the caller promises.
    unsafe { of_cell(socket, cell, crate::control::delete) }
}

/// Holds open the cell granted as `name` (`Cells::hold`), as a connection does, so that its
/// database's connections closing and opening meanwhile never wait for its daemon to let it go
/// and open it again. 0, or an errno: `EINVAL` for a name that is no C string, `ENOENT` for one
/// not granted, the daemon's for the cell not opened (`ESTALE`: this host's copy is behind another
/// writer's commits past its own: drop it and take the cell again), else `EIO`.
///
/// # Safety
///
/// `name` must be a C string.
pub unsafe fn hold(name: *const c_char) -> c_int {
    say_on_stderr();
    // SAFETY: as the caller promises.
    let Some(name) = (unsafe { text(name) }) else { return libc::EINVAL };
    match CELLS.hold(name) {
        Ok(()) => 0,
        Err(error) if error.is::<crate::daemon::NotGranted>() => libc::ENOENT,
        Err(error) => {
            // The daemon's refusal, as it said it: `ESTALE` for this host's copy of the cell left
            // behind by another writer's commits past its own (doc-14), which the program drops
            // and takes again; else EIO.
            let errno = errno_of(&error);
            log::error!("sqlite_cladefs: holding a cell open: {error:#}");
            errno
        }
    }
}

/// Lets go of a hold [`hold`] took. 0, or an errno: `EINVAL` for a name that is no C string,
/// `ENOENT` for one held by nothing, `EIO`.
///
/// # Safety
///
/// `name` must be a C string.
pub unsafe fn release(name: *const c_char) -> c_int {
    // SAFETY: as the caller promises.
    let Some(name) = (unsafe { text(name) }) else { return libc::EINVAL };
    match CELLS.release(name) {
        Ok(true) => 0,
        Ok(false) => libc::ENOENT,
        Err(error) => {
            log::error!("sqlite_cladefs: letting go of a cell held open: {error:#}");
            libc::EIO
        }
    }
}

/// `text`, a C string, as UTF-8: none if it is null or not UTF-8.
///
/// # Safety
///
/// `text` must be a C string or null.
unsafe fn text<'a>(text: *const c_char) -> Option<&'a str> {
    // SAFETY: as the caller promises, a C string, not null.
    (!text.is_null()).then(|| unsafe { CStr::from_ptr(text) }.to_str().ok()).flatten()
}
