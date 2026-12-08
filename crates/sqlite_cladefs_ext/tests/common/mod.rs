// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What the extension's tests share: its library, loaded into this test's SQLite, rusqlite's, as a
//! program loads it into its own; a daemon's control API; databases opened on the VFS by URI.

#![allow(dead_code)]

use cladefs::cladefsd::control::proto::{CellKind, CreateCellRequest};
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};

/// The extension's shared library: where Bazel's build says (`SQLITE_CLADEFS_EXT`), or, in Cargo's,
/// beside this test, as Cargo builds the package's library for its tests.
pub fn library() -> PathBuf {
    if let Some(path) = std::env::var_os("SQLITE_CLADEFS_EXT") {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().unwrap();
    let path = exe.parent().unwrap().join("libsqlite_cladefs_ext.so");
    assert!(path.exists(), "no {}: SQLITE_CLADEFS_EXT names none either", path.display());
    path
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

/// A new SQLite cell of the default tenant's, as a program makes one (CreateCell); or, given `cell`,
/// the cell kept in the daemon's bucket, taken (CreateCell's `cell`).
pub fn sqlite_cell(
    control: &cladefs::testing::Control,
    cell: Option<cladefs::CellId>,
) -> cladefs::CellId {
    let request = CreateCellRequest {
        capacity: 1 << 30,
        kind: CellKind::Sqlite as i32,
        tenant: cell.map_or(0, |cell| cell.tenant),
        cell: cell.map_or(0, |cell| cell.id),
        ..Default::default()
    };
    let made = control.call(async |client| client.create_cell(request).await).unwrap();
    cladefs::CellId { tenant: made.tenant, id: made.cell }
}

/// The database `name` on the VFS `cladefs`, by its URI, with the daemon's `socket` if given.
pub fn open(name: &str, socket: Option<&Path>) -> rusqlite::Result<Connection> {
    let uri = match socket {
        Some(socket) => format!("file:{name}?vfs=cladefs&socket={}", socket.display()),
        None => format!("file:{name}?vfs=cladefs"),
    };
    let connection = Connection::open_with_flags(uri, OpenFlags::default())?;
    connection.execute_batch("PRAGMA mmap_size = 1073741824")?;
    Ok(connection)
}

/// How many rows the log holds.
pub fn rows(connection: &Connection) -> rusqlite::Result<i64> {
    connection.query_row("SELECT count(*) FROM log", [], |row| row.get(0))
}
