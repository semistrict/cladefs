// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The extension's control of SQLite cells (board 16891), as a program that speaks no gRPC moves a
//! database between hosts (workerd's cluster, an object's leadership moving, board 16889): two
//! daemons of one bucket, a cell made on one, written, taken by the other at a later placement,
//! which fences the first, taken back, forked live, and deleted, all through the library's C
//! functions, the databases opened on its VFS.

#![cfg(target_os = "linux")]

mod common;

use cladefs::cladefsd::control::proto::{ListVersionsRequest, MakeVersionRequest};
use common::{DROP_WAL, WAL, create, fork, fork_flags, grant, load, of_cell, open, take};
use rusqlite::{Connection, params};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Lists the retained version IDs of `cell` via the daemon's control socket.
fn list_versions(control: &Path, cell: cladefs::CellId) -> Vec<u64> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let mut client = cladefs::cladefsd::control::connect(control).await.unwrap();
        let response = client
            .list_versions(ListVersionsRequest { tenant: cell.tenant, cell: cell.id })
            .await
            .unwrap()
            .into_inner();
        response.versions.into_iter().map(|v| v.id).collect()
    })
}

/// Cuts an explicit version of `cell` via the daemon's control socket.
fn make_version(control: &Path, cell: cladefs::CellId) -> u64 {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let mut client = cladefs::cladefsd::control::connect(control).await.unwrap();
        client
            .make_version(MakeVersionRequest {
                tenant: cell.tenant,
                cell: cell.id,
                ..Default::default()
            })
            .await
            .unwrap()
            .into_inner()
            .version
    })
}

/// A host: its daemon, of the process's bucket, serving on threads of this process, and the paths
/// of its VM and control sockets.
struct Host {
    _daemon: Arc<cladefs::cladefsd::Daemon>,
    vms: PathBuf,
    control: PathBuf,
}

impl Host {
    /// A daemon serving in `dir`, its own disk, cells and grants, the bucket every host here shares
    /// (`cladefs::Host::process`'s, in memory).
    fn new(dir: &Path) -> Self {
        let daemon = cladefs::cladefsd::Daemon::with_host(Arc::clone(cladefs::Host::process()));
        daemon.configure_disks(&[dir.join("disk0")]).unwrap();
        let headroom = Some(cladefs::cladefsd::governor::DiskHeadroom::Bytes(64 << 20));
        let disks = cladefs::cladefsd::disk::DiskConfig { headroom, fixed: None };
        daemon.start_disk_governor(disks).unwrap();
        let (vms, control) = (dir.join("vm.sock"), dir.join("control.sock"));
        let listener = UnixListener::bind(&vms).unwrap();
        let serving = Arc::clone(&daemon);
        std::thread::spawn(move || serving.serve(listener));
        let listener = UnixListener::bind(&control).unwrap();
        let tenants = dir.join("tenants");
        std::fs::create_dir(&tenants).unwrap();
        let controlling = Arc::clone(&daemon);
        std::thread::spawn(move || controlling.serve_control(listener, tenants));
        Self { _daemon: daemon, vms, control }
    }

    /// The database of `cell` on this host, opened on the VFS by a name granted for it here.
    fn open(&self, cell: &str) -> rusqlite::Result<Connection> {
        open(&grant(&self.vms, cell).unwrap())
    }
}

/// Two hosts of one bucket, in directories of their own under the system's temporary directory,
/// a socket's path being short (SUN_LEN).
fn hosts() -> (tempfile::TempDir, Host, Host) {
    // SAFETY: before this process starts any other thread.
    unsafe {
        std::env::set_var("CLADEFSD_BUCKET", "memory:///sqlite-cladefs-control");
        std::env::set_var("CLADEFSD_TOKEN", "1");
    }
    let dir = tempfile::tempdir().unwrap();
    let [a, b] = ["a", "b"].map(|host| {
        let at = dir.path().join(host);
        std::fs::create_dir(&at).unwrap();
        at
    });
    let (a, b) = (Host::new(&a), Host::new(&b));
    load(None);
    (dir, a, b)
}

/// Appends `ids` to the log, a transaction each.
fn insert(connection: &Connection, ids: std::ops::Range<i64>) -> rusqlite::Result<()> {
    for id in ids {
        connection.execute("INSERT INTO log VALUES (?1, ?2)", params![id, format!("row {id}")])?;
    }
    Ok(())
}

/// The log's IDs, in order.
fn ids(connection: &Connection) -> rusqlite::Result<Vec<i64>> {
    let mut statement = connection.prepare("SELECT id FROM log ORDER BY id")?;
    statement.query_map([], |row| row.get(0))?.collect()
}

#[test]
fn a_cell_moves_between_hosts_through_the_extensions_control() {
    let (_dir, a, b) = hosts();

    // Made on host A, written, closed, and synced: closing alone uploads nothing before another
    // host may take the cell, so a host lets a cell go by syncing it.
    let cell = create(&a.control, 1 << 30, 0).unwrap().to_string();
    let writer = a.open(&cell).unwrap();
    writer.execute_batch("CREATE TABLE log (id INTEGER PRIMARY KEY, text TEXT)").unwrap();
    insert(&writer, 0..10).unwrap();
    drop(writer);
    assert_eq!(of_cell(c"sqlite_cladefs_sync", &a.control, &cell), 0);

    // Taken by host B at a later placement: it reads what A wrote, and writes on.
    assert_eq!(take(&b.control, &cell, 2, 0), 0);
    let on_b = b.open(&cell).unwrap();
    assert_eq!(ids(&on_b).unwrap(), (0..10).collect::<Vec<_>>());
    insert(&on_b, 10..20).unwrap();

    // Its commits uploaded, B lets it go; A's copy is behind B's, so A drops it. A strictly older
    // token fails with ESTALE; an equal token is accepted as an idempotent retry; a later token
    // takes the cell back, and A reads all B wrote.
    assert_eq!(of_cell(c"sqlite_cladefs_sync", &b.control, &cell), 0);
    drop(on_b);
    assert_eq!(of_cell(c"sqlite_cladefs_drop", &a.control, &cell), 0);
    assert_eq!(take(&a.control, &cell, 1, 0), libc::ESTALE);
    assert_eq!(take(&b.control, &cell, 2, 0), 0, "equal-token retry on existing copy");
    assert_eq!(take(&a.control, &cell, 3, 0), 0);
    let back = a.open(&cell).unwrap();
    assert_eq!(ids(&back).unwrap(), (0..20).collect::<Vec<_>>());

    // A fork of the live cell, as it is now, is a cell of its own: written apart from it, and the
    // temporary version cut for the fork is dropped automatically without touching unrelated
    // versions.
    let cell_id: cladefs::CellId = cell.parse().unwrap();
    let kept_version = make_version(&a.control, cell_id);
    let forked = fork(&a.control, &cell, 3).unwrap().to_string();
    assert_ne!(forked, cell);
    assert_eq!(
        list_versions(&a.control, cell_id),
        vec![kept_version],
        "fork must drop its temporary version while preserving existing versions"
    );
    let fork_db = a.open(&forked).unwrap();
    assert_eq!(ids(&fork_db).unwrap(), (0..20).collect::<Vec<_>>());
    insert(&fork_db, 20..25).unwrap();
    assert_eq!(ids(&back).unwrap(), (0..20).collect::<Vec<_>>(), "the fork wrote its cell");

    // Deleted, the fork no longer opens.
    drop(fork_db);
    assert_eq!(of_cell(c"sqlite_cladefs_delete", &a.control, &forked), 0);
    assert!(a.open(&forked).is_err(), "a deleted cell opened");
}

#[test]
fn a_writer_is_fenced_by_a_later_take_and_loses_nothing_it_was_told_was_kept() {
    let (_dir, a, b) = hosts();
    let cell = create(&a.control, 1 << 30, 0).unwrap().to_string();
    let on_a = a.open(&cell).unwrap();
    on_a.execute_batch("CREATE TABLE log (id INTEGER PRIMARY KEY, text TEXT)").unwrap();
    insert(&on_a, 0..5).unwrap();
    assert_eq!(of_cell(c"sqlite_cladefs_sync", &a.control, &cell), 0);

    // B takes the cell at a later placement while A still has it open: A is cut off. What A's
    // commits made from then on is refused at the latest when A syncs them, never taken for kept.
    assert_eq!(take(&b.control, &cell, 2, 0), 0);
    let on_b = b.open(&cell).unwrap();
    assert_eq!(ids(&on_b).unwrap(), (0..5).collect::<Vec<_>>());
    let cut_off = insert(&on_a, 5..6).and_then(|()| {
        match of_cell(c"sqlite_cladefs_sync", &a.control, &cell) {
            0 => Ok(()),
            errno => Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
                Some(format!("sync: errno {errno}")),
            )),
        }
    });
    assert!(cut_off.is_err(), "a fenced writer's commit synced");
    insert(&on_b, 5..8).unwrap();
    assert_eq!(ids(&on_b).unwrap(), (0..8).collect::<Vec<_>>());
}

#[test]
fn a_host_taking_a_cell_back_over_its_stale_copy_never_reads_it_stale() {
    let (_dir, a, b) = hosts();
    let cell = create(&a.control, 1 << 30, 0).unwrap().to_string();
    let on_a = a.open(&cell).unwrap();
    on_a.execute_batch("CREATE TABLE log (id INTEGER PRIMARY KEY, text TEXT)").unwrap();
    insert(&on_a, 0..5).unwrap();
    drop(on_a);
    assert_eq!(of_cell(c"sqlite_cladefs_sync", &a.control, &cell), 0);
    assert_eq!(take(&b.control, &cell, 2, 0), 0);
    let on_b = b.open(&cell).unwrap();
    insert(&on_b, 5..10).unwrap();
    assert_eq!(of_cell(c"sqlite_cladefs_sync", &b.control, &cell), 0);
    drop(on_b);

    // A kept its copy, behind B's, and takes the cell back without dropping it: the cell opens as
    // the bucket holds it, A's copy, with no commits of its own past B's, caught up (doc-14).
    assert_eq!(take(&a.control, &cell, 3, 0), 0);
    let back = a.open(&cell).unwrap();
    assert_eq!(ids(&back).unwrap(), (0..10).collect::<Vec<_>>(), "A read its stale copy");
}

#[test]
fn the_control_functions_refuse_what_means_nothing() {
    let (_dir, a, _b) = hosts();

    // Refuse unknown flags and DROP_WAL on creation. Host::new configures disks without
    // booting durable volumes, so a WAL request must fail rather than downgrade to Ordered.
    assert_eq!(create(&a.control, 1 << 30, 1 << 7), Err(libc::EINVAL));
    assert_eq!(create(&a.control, 1 << 30, DROP_WAL), Err(libc::EINVAL));
    assert!(create(&a.control, 1 << 30, WAL).is_err(), "a WAL cell of a daemon with no WAL");

    // No cell, zero ID, no socket, no daemon there.
    let cell_id = create(&a.control, 1 << 30, 0).unwrap();
    let cell = cell_id.to_string();
    assert_eq!(take(&a.control, "not a cell", 2, 0), libc::EINVAL);
    assert_eq!(take(&a.control, "0/0", 2, 0), libc::EINVAL, "zero cell ID must never mint a cell");
    assert_eq!(fork(&a.control, "0/0", 2), Err(libc::EINVAL));
    assert_eq!(of_cell(c"sqlite_cladefs_sync", &a.control, "0/0"), libc::EINVAL);
    assert_eq!(of_cell(c"sqlite_cladefs_drop", &a.control, "0/0"), libc::EINVAL);
    assert_eq!(of_cell(c"sqlite_cladefs_delete", &a.control, "0/0"), libc::EINVAL);
    assert_eq!(take(&a.control, &cell, 2, 1 << 7), libc::EINVAL);
    assert_eq!(of_cell(c"sqlite_cladefs_sync", &a.control, "0/"), libc::EINVAL);
    let nowhere = a.control.with_file_name("nowhere.sock");
    assert_eq!(of_cell(c"sqlite_cladefs_sync", &nowhere, &cell), libc::EIO);

    // A failed WAL fork on a standalone daemon must still clean up its temporary version without
    // touching unrelated versions.
    let kept_version = make_version(&a.control, cell_id);
    assert_eq!(fork_flags(&a.control, &cell, 2, WAL), Err(libc::ENOTSUP));
    assert_eq!(
        list_versions(&a.control, cell_id),
        vec![kept_version],
        "failed fork must not leak its temporary version"
    );

    // A cell the bucket doesn't keep isn't taken.
    let missing = cladefs::CellId { tenant: 0, id: u64::MAX >> 8 }.to_string();
    assert_eq!(take(&a.control, &missing, 2, 0), libc::ENOENT);
}

#[test]
fn a_cell_closed_opens_again_at_once_by_a_name_granted_anew() {
    let (_dir, a, _b) = hosts();
    let cell = create(&a.control, 1 << 30, 0).unwrap().to_string();
    let first = a.open(&cell).unwrap();
    first.execute_batch("CREATE TABLE log (id INTEGER PRIMARY KEY, text TEXT)").unwrap();
    insert(&first, 0..3).unwrap();
    // A program's object closed and reopened at once, as a cluster resumes one where it was closed:
    // its last connection gone, a name granted anew, written again.
    drop(first);
    for round in 1..=3_i64 {
        let started = std::time::Instant::now();
        let again = a.open(&cell).unwrap();
        insert(&again, round * 10..round * 10 + 3).unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "{:?}", started.elapsed());
        drop(again);
    }
    let last = a.open(&cell).unwrap();
    assert_eq!(ids(&last).unwrap(), vec![0, 1, 2, 10, 11, 12, 20, 21, 22, 30, 31, 32]);

    // Two connections, the earlier left open while a later one writes, as an object's instance
    // gone may linger: the later one's writes go through once the earlier holds no transaction.
    let lingering = a.open(&cell).unwrap();
    assert_eq!(ids(&lingering).unwrap().len(), 12);
    insert(&last, 40..41).unwrap();
    drop(lingering);
}

#[test]
fn a_cell_held_stays_open_between_its_connections() {
    use common::by_name;
    let (_dir, a, _b) = hosts();
    let id = create(&a.control, 1 << 30, 0).unwrap();
    let cell = id.to_string();
    let name = grant(&a.vms, &cell).unwrap();
    assert_eq!(by_name(c"sqlite_cladefs_hold", "not granted"), libc::ENOENT);
    assert_eq!(by_name(c"sqlite_cladefs_release", &name), libc::ENOENT, "nothing held yet");

    // Held, then written and closed: the cell stays open, so another opening of it is refused,
    // and a connection opening it again finds it open.
    assert_eq!(by_name(c"sqlite_cladefs_hold", &name), 0);
    assert_eq!(by_name(c"sqlite_cladefs_hold", &name), 0, "held again, held once");
    let writer = open(&name).unwrap();
    writer.execute_batch("CREATE TABLE log (id INTEGER PRIMARY KEY, text TEXT)").unwrap();
    insert(&writer, 0..3).unwrap();
    drop(writer);
    let elsewhere = cladefs::CellClient::connect_cell(&a.vms, id);
    assert!(elsewhere.is_err(), "a cell held open was opened again elsewhere");
    let again = open(&name).unwrap();
    assert_eq!(ids(&again).unwrap(), vec![0, 1, 2]);
    drop(again);

    // Let go, with no connection left: the cell goes, and opens elsewhere.
    assert_eq!(by_name(c"sqlite_cladefs_release", &name), 0);
    assert_eq!(by_name(c"sqlite_cladefs_release", &name), libc::ENOENT);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match cladefs::CellClient::connect_cell(&a.vms, id) {
            Ok(client) => break drop(client),
            Err(error) if std::time::Instant::now() > deadline => panic!("never let go: {error:#}"),
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
        }
    }
}
