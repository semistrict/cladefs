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
