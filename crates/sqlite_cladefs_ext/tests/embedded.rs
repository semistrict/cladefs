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

use cladefs::cladefsd::control::proto::{FsyncLevel, StatCellRequest};
use common::{WAL, by_name, create, grant, load, of_cell, open, rows, take};
use rusqlite::{Connection, params};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::net::TcpListener;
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

/// Returns the `fsync` level reported by `StatCell` on `control` for `cell`.
fn stat_fsync(control: &Path, cell: &str) -> i32 {
    let id: cladefs::CellId = cell.parse().unwrap();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let mut client = cladefs::cladefsd::control::connect(control).await.unwrap();
        client
            .stat_cell(StatCellRequest { tenant: id.tenant, cell: id.id })
            .await
            .unwrap()
            .into_inner()
            .fsync
    })
}

#[test]
fn a_program_embeds_the_daemon_and_makes_its_cells_commits_durable_together() {
    // A socket's path is short (SUN_LEN): in the system's temporary directory.
    let dir = tempfile::tempdir().unwrap();
    let control = dir.path().join("control.sock");
    let peer_control = dir.path().join("peer-control.sock");
    let peer_vm = dir.path().join("peer-vm.sock");
    for sub in ["disk0", "peer-disk0", "bucket"] {
        std::fs::create_dir(dir.path().join(sub)).unwrap();
    }
    let (port_a, port_b) = {
        let la = TcpListener::bind("127.0.0.1:0").unwrap();
        let lb = TcpListener::bind("127.0.0.1:0").unwrap();
        (la.local_addr().unwrap().port(), lb.local_addr().unwrap().port())
    };
    let peer_config_path = dir.path().join("peer.toml");
    std::fs::write(
        &peer_config_path,
        format!(
            "[daemon]\ncontrol_socket = \"{}\"\nvm_socket = \"{}\"\ntoken = 2\n\
             [bucket]\nurl = \"file://{}/\"\n\
             [memory]\nbytes = \"256MiB\"\n\
             [peers]\naddress = \"127.0.0.1:{port_b}\"\npeers = [\"127.0.0.1:{port_a}\"]\n\
             insecure_disable_mtls = true\n\
             [[disks]]\nid = \"disk0\"\npath = \"{}\"\n",
            peer_control.display(),
            peer_vm.display(),
            dir.path().join("bucket").display(),
            dir.path().join("peer-disk0").display(),
        ),
    )
    .unwrap();
    let config = dir.path().join("cladefs.toml");
    std::fs::write(
        &config,
        format!(
            "[daemon]\ncontrol_socket = \"{}\"\ntoken = 1\n\
             [bucket]\nurl = \"file://{}/\"\n\
             [memory]\nbytes = \"256MiB\"\n\
             [peers]\naddress = \"127.0.0.1:{port_a}\"\npeers = [\"127.0.0.1:{port_b}\"]\n\
             insecure_disable_mtls = true\n\
             [[disks]]\nid = \"disk0\"\npath = \"{}\"\n",
            control.display(),
            dir.path().join("bucket").display(),
            dir.path().join("disk0").display(),
        ),
    )
    .unwrap();
    // SAFETY: before this process starts any other thread: the bucket's KMS wraps tenants' keys
    // with this master key, as a host's daemon does.
    unsafe { std::env::set_var("CLADEFS_MASTER_KEY", "5a".repeat(32)) };
    load(None);

    // Boot a loopback Peer WAL peer sharing the same bucket so we can exercise real Peer WAL
    // deferred durability AND cross-host bucket-upload visibility without calling sync.
    let peer_daemon = cladefs::cladefsd::Daemon::new();
    let peer_cfg = cladefs::config::Config::from_toml_file(&peer_config_path).unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(peer_daemon.boot_embedded(peer_cfg))
        .unwrap();

    // Nothing embedded yet: a cell granted so opens nothing, and no wait starts.
    assert_eq!(durable("0000000000000000000000000a"), libc::ESRCH, "durable with no daemon");
    assert_eq!(boot(&config), 0, "booting the embedded daemon");
    assert_eq!(boot(&config), libc::EEXIST, "a second daemon in the process");

    let cell = create(&control, 1 << 30, 0).unwrap().to_string();
    assert_eq!(grant_embedded(&cell, 4), Err(libc::EINVAL), "a flag unknown");
    assert_eq!(grant_embedded("no cell", DEFERRED), Err(libc::EINVAL), "no cell");
    let name = grant_embedded(&cell, DEFERRED).unwrap();
    assert_eq!(grant_embedded(&cell, DEFERRED), Ok(name.clone()), "granted again, the same name");
    assert_eq!(durable(&name), libc::ENOENT, "a database not open has no commits to wait for");

    // Opened in the process, written, a transaction at a time, each ordered as SQLite commits it:
    // for an Ordered cell, sqlite_cladefs_durable waits until commits are uploaded to the bucket.
    let connection = open(&name).unwrap();
    connection.execute_batch("CREATE TABLE log (id INTEGER PRIMARY KEY, text TEXT)").unwrap();
    insert(&connection, 0..100);
    assert_eq!(durable(&name), 0, "the commits so far uploaded to the bucket");
    assert_eq!(durable(&name), 0, "nothing new: durable at once");

    // Verify Ordered deferred durability reached the bucket WITHOUT calling sqlite_cladefs_sync:
    // another host taking the cell from the bucket sees all 100 acknowledged rows immediately.
    drop(connection);
    assert_eq!(take(&peer_control, &cell, 2, 0), 0);
    let on_peer_name = grant(&peer_vm, &cell).unwrap();
    let on_peer = open(&on_peer_name).unwrap();
    assert_eq!(rows(&on_peer).unwrap(), 100, "bucket must hold rows acknowledged by durable()");
    drop(on_peer);
    assert_eq!(of_cell(c"sqlite_cladefs_drop", &peer_control, &cell), 0);

    // Taking an existing local Ordered copy with WAL (without DROP_WAL) must fail with ENOTSUP
    // rather than silently placing it as Ordered.
    assert_eq!(take(&control, &cell, 3, WAL), libc::ENOTSUP);
    assert_eq!(take(&control, &cell, 3, 0), 0);

    let connection = open(&name).unwrap();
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

    // Dropping the Ordered copy and re-taking with WAL upgrades it cleanly to FsyncLevel::Wal.
    assert_eq!(of_cell(c"sqlite_cladefs_sync", &control, &cell), 0);
    assert_eq!(of_cell(c"sqlite_cladefs_drop", &control, &cell), 0);
    assert_eq!(take(&control, &cell, 4, WAL), 0);
    assert_eq!(stat_fsync(&control, &cell), FsyncLevel::Wal as i32);

    // Real Peer WAL cell with DEFERRED durability: commits wait for Peer WAL replication via
    // sqlite_cladefs_durable.
    let wal_cell = create(&control, 1 << 30, WAL).unwrap().to_string();
    assert_eq!(stat_fsync(&control, &wal_cell), FsyncLevel::Wal as i32);
    let wal_name = grant_embedded(&wal_cell, DEFERRED).unwrap();
    let wal_conn = open(&wal_name).unwrap();
    wal_conn.execute_batch("CREATE TABLE log (id INTEGER PRIMARY KEY, text TEXT)").unwrap();
    insert(&wal_conn, 0..50);
    assert_eq!(durable(&wal_name), 0, "Peer WAL commits made durable");
    drop(wal_conn);
    let wal_conn = open(&wal_name).unwrap();
    assert_eq!(rows(&wal_conn).unwrap(), 50);
    drop(wal_conn);
    assert_eq!(of_cell(c"sqlite_cladefs_sync", &control, &wal_cell), 0);

    // A cell granted without SQLITE_CLADEFS_DEFERRED has no deferred durability wait to ask for
    // (Ordered cells granted non-deferred bound upload lag and require sqlite_cladefs_sync for
    // crash durability).
    let eager = create(&control, 1 << 30, 0).unwrap().to_string();
    let eager = grant_embedded(&eager, 0).unwrap();
    let connection = open(&eager).unwrap();
    connection.execute_batch("CREATE TABLE log (id INTEGER PRIMARY KEY, text TEXT)").unwrap();
    insert(&connection, 0..10);
    assert_eq!(
        durable(&eager),
        libc::EOPNOTSUPP,
        "non-deferred grant has no deferred durability wait"
    );
    assert_eq!(rows(&connection).unwrap(), 10);
    drop(connection);
    drop(peer_daemon);
}
