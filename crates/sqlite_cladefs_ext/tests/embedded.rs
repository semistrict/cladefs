// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The daemon a program embeds through the extension (board 16889): booted in the program's process
//! from cladefsd's configuration (`sqlite_cladefs_boot`), its SQLite cells granted to the VFS with
//! no socket (`sqlite_cladefs_grant_embedded`) and opened in the process, and, granted deferred,
//! their commits made durable together once asked (`sqlite_cladefs_durable`), as workerd's cluster
//! holds a database per live object.

#![cfg(target_os = "linux")]

mod common;

use common::{WAL, by_name, create, load, of_cell, open, rows};
use rusqlite::{Connection, params};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::Path;
use std::sync::mpsc;

/// `SQLITE_CLADEFS_DEFERRED`.
const DEFERRED: u32 = 1;

/// The library's function `symbol`, of type `F`, once SQLite loaded the library.
///
/// # Safety
///
/// `F` must be the type `include/sqlite_cladefs.h` declares `symbol` of.
unsafe fn typed<F: Copy>(symbol: &CStr) -> F {
    let path = CString::new(common::library().into_os_string().into_encoded_bytes()).unwrap();
    // SAFETY: the library SQLite loaded already (`RTLD_NOLOAD`), which stays loaded for good.
    let library = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_NOLOAD) };
    assert!(!library.is_null(), "the extension's library is not loaded: load it first");
    // SAFETY: a lookup of a C string in a library loaded.
    let found = unsafe { libc::dlsym(library, symbol.as_ptr()) };
    assert!(!found.is_null(), "the library has no {symbol:?}");
    // SAFETY: as the caller promises, of the size of a function's pointer.
    unsafe { std::mem::transmute_copy::<*mut c_void, F>(&found) }
}

/// Boots the embedded daemon from the configuration at `config` (`sqlite_cladefs_boot`): 0, or its
/// errno.
fn boot(config: &Path) -> i32 {
    type Boot = unsafe extern "C" fn(*const c_char) -> c_int;
    // SAFETY: its type in the header.
    let boot = unsafe { typed::<Boot>(c"sqlite_cladefs_boot") };
    let config = CString::new(config.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: a C string.
    unsafe { boot(config.as_ptr()) }
}

/// The name `sqlite_cladefs_grant_embedded` gives `cell` with `flags`, or its errno.
fn grant_embedded(cell: &str, flags: u32) -> Result<String, i32> {
    type Grant = unsafe extern "C" fn(*const c_char, u32, *mut c_char, usize) -> c_int;
    // SAFETY: its type in the header.
    let grant = unsafe { typed::<Grant>(c"sqlite_cladefs_grant_embedded") };
    let cell = CString::new(cell).unwrap();
    let mut name = [0 as c_char; 27];
    // SAFETY: a C string, and room of `name.len()` bytes.
    match unsafe { grant(cell.as_ptr(), flags, name.as_mut_ptr(), name.len()) } {
        // SAFETY: a C string `grant` wrote.
        0 => Ok(unsafe { CStr::from_ptr(name.as_ptr()) }.to_str().unwrap().to_owned()),
        errno => Err(errno),
    }
}

/// What `sqlite_cladefs_durable` calls: sends its errno to the waiter `arg` boxed.
unsafe extern "C" fn durable_done(arg: *mut c_void, errno: c_int) {
    // SAFETY: the sender `durable` boxed for this call, which the library calls once.
    let done = unsafe { Box::from_raw(arg.cast::<mpsc::Sender<c_int>>()) };
    done.send(errno).unwrap();
}

/// Starts a wait for `name`'s commits so far to be durable (`sqlite_cladefs_durable`): what its
/// callback will say, or the errno it refused with at once.
fn start_durable(name: &str) -> Result<mpsc::Receiver<c_int>, i32> {
    type Done = Option<unsafe extern "C" fn(*mut c_void, c_int)>;
    type Durable = unsafe extern "C" fn(*const c_char, Done, *mut c_void) -> c_int;
    // SAFETY: its type in the header.
    let durable = unsafe { typed::<Durable>(c"sqlite_cladefs_durable") };
    let (done, answer) = mpsc::channel();
    let done = Box::into_raw(Box::new(done));
    let name = CString::new(name).unwrap();
    // SAFETY: a C string, and a callback taking the box made for it, once, unless refused at once.
    match unsafe { durable(name.as_ptr(), Some(durable_done), done.cast()) } {
        0 => Ok(answer),
        refused => {
            // SAFETY: never handed on: refused, the library calls no callback.
            drop(unsafe { Box::from_raw(done) });
            Err(refused)
        }
    }
}

/// What a wait [`start_durable`] started said: its callback's errno.
fn answer(waiting: mpsc::Receiver<c_int>) -> i32 {
    waiting.recv_timeout(std::time::Duration::from_secs(30)).expect("a durable callback")
}

/// Asks for `name`'s commits so far to be durable: the errno it refused with at once, or the one
/// its callback said.
fn durable(name: &str) -> i32 {
    start_durable(name).map_or_else(|refused| refused, answer)
}

/// Appends `ids` to the log, a transaction each.
fn insert(connection: &Connection, ids: std::ops::Range<i64>) {
    for id in ids {
        connection
            .execute("INSERT INTO log VALUES (?1, ?2)", params![id, format!("row {id}")])
            .unwrap();
    }
}

#[test]
fn a_program_embeds_the_daemon_and_makes_its_cells_commits_durable_together() {
    // A socket's path is short (SUN_LEN): in the system's temporary directory.
    let dir = tempfile::tempdir().unwrap();
    let control = dir.path().join("control.sock");
    for sub in ["disk0", "wal", "bucket"] {
        std::fs::create_dir(dir.path().join(sub)).unwrap();
    }
    let config = dir.path().join("cladefs.toml");
    std::fs::write(
        &config,
        format!(
            "[daemon]\ncontrol_socket = \"{}\"\ntoken = 1\n[bucket]\nurl = \"file://{}/\"\n\
             [memory]\nbytes = \"256MiB\"\n[wal]\ndir = \"{}\"\n[[disks]]\nid = \"disk0\"\n\
             path = \"{}\"\n",
            control.display(),
            dir.path().join("bucket").display(),
            dir.path().join("wal").display(),
            dir.path().join("disk0").display(),
        ),
    )
    .unwrap();
    // SAFETY: before this process starts any other thread: the bucket's KMS wraps tenants' keys
    // with this master key, as a host's daemon does.
    unsafe { std::env::set_var("CLADEFS_MASTER_KEY", "5a".repeat(32)) };
    load(None);

    // Nothing embedded yet: a cell granted so opens nothing, and no wait starts.
    assert_eq!(durable("0000000000000000000000000a"), libc::ESRCH, "durable with no daemon");
    assert_eq!(boot(&config), 0, "booting the embedded daemon");
    assert_eq!(boot(&config), libc::EEXIST, "a second daemon in the process");

    // A cell made through the control socket the configuration names, on the host's WAL.
    let cell = create(&control, 1 << 30, WAL).unwrap().to_string();
    assert_eq!(grant_embedded(&cell, 4), Err(libc::EINVAL), "a flag unknown");
    assert_eq!(grant_embedded("no cell", DEFERRED), Err(libc::EINVAL), "no cell");
    let name = grant_embedded(&cell, DEFERRED).unwrap();
    assert_eq!(grant_embedded(&cell, DEFERRED), Ok(name.clone()), "granted again, the same name");
    assert_eq!(durable(&name), libc::ENOENT, "a database not open has no commits to wait for");

    // Opened in the process, written, a transaction at a time, each ordered as SQLite commits it:
    // durable once the daemon says, for many commits at once.
    let connection = open(&name).unwrap();
    connection.execute_batch("CREATE TABLE log (id INTEGER PRIMARY KEY, text TEXT)").unwrap();
    insert(&connection, 0..100);
    assert_eq!(durable(&name), 0, "the commits so far made durable");
    assert_eq!(durable(&name), 0, "nothing new: durable at once");
    insert(&connection, 100..150);
    assert_eq!(durable(&name), 0, "the later commits made durable");

    // Closed and opened again in the process, its database holds every row; synced to the bucket
    // through the control socket, as before a move.
    drop(connection);
    let connection = open(&name).unwrap();
    assert_eq!(rows(&connection).unwrap(), 150);
    assert_eq!(of_cell(c"sqlite_cladefs_sync", &control, &cell), 0, "synced to the bucket");

    // A wait in flight as the last connection closes: answered, durable, and the cell closed after
    // it, opened again at once, holding every row.
    insert(&connection, 150..160);
    let waiting = start_durable(&name).unwrap();
    drop(connection);
    assert_eq!(answer(waiting), 0, "a wait the last connection's close came during");
    let connection = open(&name).unwrap();
    assert_eq!(rows(&connection).unwrap(), 160);

    // A wait with no callback is refused, never started.
    {
        type Durable = unsafe extern "C" fn(
            *const c_char,
            Option<unsafe extern "C" fn(*mut c_void, c_int)>,
            *mut c_void,
        ) -> c_int;
        // SAFETY: its type in the header.
        let call = unsafe { typed::<Durable>(c"sqlite_cladefs_durable") };
        let name = CString::new(name.as_str()).unwrap();
        // SAFETY: a C string, and no callback, which the library refuses.
        assert_eq!(unsafe { call(name.as_ptr(), None, std::ptr::null_mut()) }, libc::EINVAL);
    }

    // Held open between connections, as workerd holds an object's cells.
    assert_eq!(by_name(c"sqlite_cladefs_hold", &name), 0);
    drop(connection);
    let connection = open(&name).unwrap();
    insert(&connection, 160..161);
    assert_eq!(durable(&name), 0);
    drop(connection);
    assert_eq!(by_name(c"sqlite_cladefs_release", &name), 0);

    // A cell granted not deferred commits durably as SQLite commits: no wait to ask for.
    let eager = create(&control, 1 << 30, WAL).unwrap().to_string();
    let eager = grant_embedded(&eager, 0).unwrap();
    let connection = open(&eager).unwrap();
    connection.execute_batch("CREATE TABLE log (id INTEGER PRIMARY KEY, text TEXT)").unwrap();
    insert(&connection, 0..10);
    assert_eq!(durable(&eager), libc::EOPNOTSUPP, "commits durable as made: nothing to wait for");
    assert_eq!(rows(&connection).unwrap(), 10);
}
