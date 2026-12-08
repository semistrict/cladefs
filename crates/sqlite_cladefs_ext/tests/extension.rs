// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The extension's shared library loaded into a program's SQLite, this test's, rusqlite's, as a Go
//! program loads it into its own (board 16879): its VFS registered there, not in a SQLite of the
//! library's; its databases cells of a daemon already running, opened by ID over its socket, each
//! once however many connections open it, and let go as the last closes.

#![cfg(target_os = "linux")]

use cladefs::cladefsd::control::proto::{CellKind, CreateCellRequest};
use rusqlite::{Connection, ErrorCode, OpenFlags, params};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};

/// The extension's shared library: where Bazel's build says (`SQLITE_CLADEFS_EXT`), or, in Cargo's,
/// beside this test, as Cargo builds the package's library for its tests.
fn library() -> PathBuf {
    if let Some(path) = std::env::var_os("SQLITE_CLADEFS_EXT") {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().unwrap();
    let path = exe.parent().unwrap().join("libsqlite_cladefs_ext.so");
    assert!(path.exists(), "no {}: SQLITE_CLADEFS_EXT names none either", path.display());
    path
}

/// A daemon on a thread of this process, as a host runs its own, a bucket in its memory, and its
/// control API: its VM socket, a client of its control API, and the directory both are in.
fn serve() -> (tempfile::TempDir, PathBuf, cladefs::testing::Control) {
    // SAFETY: before this process starts any other thread.
    unsafe {
        std::env::set_var("CLADEFSD_BUCKET", "memory:///sqlite-cladefs-ext");
        std::env::set_var("CLADEFSD_TOKEN", "1");
    }
    // A socket's path is short (SUN_LEN): in the system's temporary directory.
    let dir = tempfile::tempdir().unwrap();
    cladefs::cladefsd::Daemon::process().configure_disks(&[dir.path().join("disk0")]).unwrap();
    let socket = dir.path().join("vm.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || cladefs::cladefsd::serve(listener));
    let control_socket = dir.path().join("control.sock");
    let listener = UnixListener::bind(&control_socket).unwrap();
    let tenants = dir.path().join("tenants");
    std::fs::create_dir(&tenants).unwrap();
    std::thread::spawn(move || cladefs::cladefsd::control::serve_control(listener, tenants));
    let control = cladefs::testing::Control::connect(&control_socket).unwrap();
    (dir, socket, control)
}

/// A new SQLite cell of the default tenant's, as a program makes one (CreateCell).
fn sqlite_cell(control: &cladefs::testing::Control) -> cladefs::CellId {
    let request = CreateCellRequest {
        capacity: 1 << 30,
        kind: CellKind::Sqlite as i32,
        ..Default::default()
    };
    let made = control.call(async |client| client.create_cell(request).await).unwrap();
    cladefs::CellId { tenant: made.tenant, id: made.cell }
}

/// The database `name` on the VFS `cladefs`, by its URI, with the daemon's `socket` if given.
fn open(name: &str, socket: Option<&Path>) -> rusqlite::Result<Connection> {
    let uri = match socket {
        Some(socket) => format!("file:{name}?vfs=cladefs&socket={}", socket.display()),
        None => format!("file:{name}?vfs=cladefs"),
    };
    let connection = Connection::open_with_flags(uri, OpenFlags::default())?;
    connection.execute_batch("PRAGMA mmap_size = 1073741824")?;
    Ok(connection)
}

/// How many rows the log holds.
fn rows(connection: &Connection) -> i64 {
    connection.query_row("SELECT count(*) FROM log", [], |row| row.get(0)).unwrap()
}

#[test]
fn a_programs_sqlite_opens_cells_of_the_running_daemon_through_the_extension() {
    let (_dir, socket, control) = serve();
    let cell = sqlite_cell(&control);
    let name = cell.to_string();

    // No VFS before the extension is loaded; loaded into this program's SQLite, by its default
    // entry point, then by the one named after its file, again, which finds it registered.
    assert!(open(&name, Some(&socket)).is_err(), "a VFS `cladefs` before loading the extension");
    for entry in [None, Some("sqlite3_sqlitecladefsext_init")] {
        let loader = Connection::open_in_memory().unwrap();
        // SAFETY: the extension's library, built with this test.
        unsafe {
            loader.load_extension_enable().unwrap();
            loader.load_extension(library(), entry).unwrap();
        }
    }

    // Written in transactions, read by a second connection, which shares the cell's one opening:
    // a second opening of it would be refused (EBUSY).
    let writer = open(&name, Some(&socket)).unwrap();
    writer
        .execute_batch("CREATE TABLE log (id INTEGER PRIMARY KEY, command TEXT, output BLOB)")
        .unwrap();
    for batch in 0..8 {
        let transaction = writer.unchecked_transaction().unwrap();
        for at in 0..100 {
            let id = batch * 100 + at;
            let output = vec![id as u8; 512];
            transaction
                .execute("INSERT INTO log VALUES (?1, ?2, ?3)", params![id, "true", output])
                .unwrap();
        }
        transaction.commit().unwrap();
    }
    let reader = open(&name, Some(&socket)).unwrap();
    assert_eq!(rows(&reader), 800);
    reader.execute("INSERT INTO log VALUES (800, 'echo', x'00')", []).unwrap();
    assert_eq!(rows(&writer), 801);
    // WAL mode is refused: SQLite keeps to the rollback journal.
    let mode: String = writer.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0)).unwrap();
    assert_eq!(mode, "delete");
    drop((writer, reader));

    // The last connection's close let the cell go: a VM process opens it at once.
    drop(cladefs::CellClient::connect_cell(&socket, cell).unwrap());

    // Opened again by connections at once, the cell opened once among them, the rows there.
    let threads: Vec<_> = (0..4)
        .map(|thread| {
            let (name, socket) = (name.clone(), socket.clone());
            std::thread::spawn(move || {
                let connection = open(&name, Some(&socket)).unwrap();
                connection.busy_timeout(std::time::Duration::from_secs(10)).unwrap();
                connection
                    .execute("INSERT INTO log VALUES (?1, 'thread', x'01')", [1000 + thread])
                    .unwrap();
                connection
            })
        })
        .collect();
    let connections: Vec<_> = threads.into_iter().map(|thread| thread.join().unwrap()).collect();
    assert_eq!(rows(&connections[0]), 805);
    let sum: i64 = connections[0]
        .query_row("SELECT sum(length(output)) FROM log WHERE id < 800", [], |row| row.get(0))
        .unwrap();
    assert_eq!(sum, 800 * 512);
    drop(connections);

    // Refused: a cell with no daemon named, a name no cell's, a cell the daemon has not, a
    // journal's name as a database's.
    let refused = |name: &str, socket: Option<&Path>| {
        let error = open(name, socket).err().unwrap_or_else(|| panic!("{name} opened"));
        assert_eq!(error.sqlite_error_code(), Some(ErrorCode::CannotOpen), "{name}: {error}");
    };
    refused(&name, None);
    refused("not-a-cell", Some(&socket));
    refused(&cladefs::CellId { tenant: 0, id: cell.id + 1000 }.to_string(), Some(&socket));
    refused(&format!("{name}-journal"), Some(&socket));
    refused(&name, Some(&_dir.path().join("no-daemon.sock")));
}
