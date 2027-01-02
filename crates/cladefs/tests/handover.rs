// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A cell whose VM process goes is whole for the next one that opens it, as of its last commit,
//! uploaded or only ordered, as a guest's fsyncs are (TASK-26.6.2), for as long as its daemon serves:
//! what it committed the daemon has, uploaded or not yet. An ephemeral cell ends with its VM, which
//! can't be suspended to have another VM process open it.

// cladefs: the daemon's, on Linux and macOS (board 13065).
#![cfg(not(madsim))]

mod common;
use common::process::SpawnedDaemon;

use cladefs::cladefsd::control::proto::ListVersionsRequest;
use cladefs::{CellClient, DaemonConnection, Errno, ExtentId, VolatileSlice, VolatileSliceMut};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// The control socket of the [`daemon`] serving in `dir`.
fn control_socket(dir: &Path) -> PathBuf {
    dir.join("control.sock")
}

/// A daemon serving in `dir`, and its VM socket: its cells in a file bucket there.
fn daemon(dir: &Path) -> (SpawnedDaemon, PathBuf) {
    let socket = dir.join("cladefsd.sock");
    let bucket = format!("file://{}/", dir.canonicalize().unwrap().join("bucket").display());
    let mut cfg = common::test_daemon_config(&socket, dir, &bucket, 1);
    let control = control_socket(dir);
    cfg.daemon.control_socket = Some(control.clone());
    let config_path = common::write_config(&dir.join("cladefs.toml"), &cfg);
    let mut command = Command::new(env!("CARGO_BIN_EXE_cladefsd"));
    command.args(["--config", config_path.to_str().unwrap()]);
    let daemon = SpawnedDaemon::serving(&mut command, &[&socket, &control]);
    (daemon, socket)
}

#[test]
fn cells_open_whole_again_once_their_vm_goes() {
    let dir = common::daemon::isolated_test_dir();
    let (_daemon, socket) = daemon(dir.path());
    let cell = common::cell_of(&CellClient::connect_new(&socket, 0, 1 << 28).unwrap());
    let (mut root, mut sequence) = (Vec::new(), 1);
    for round in 0..50 {
        let client = CellClient::connect_cell(&socket, cell).unwrap();
        assert_eq!(client.root().unwrap(), root, "round {round}");
        // A cell that holds no extent says 0.
        assert_eq!(client.info().unwrap().next_sequence.max(1), sequence, "round {round}");
        for commit in 0..20 {
            for _ in 0..4 {
                let extent = ExtentId { cell: client.cell(), sequence };
                sequence += 1;
                let data = vec![(round * 20 + commit) as u8; 3 * 4096];
                client.write(extent, 0, &[VolatileSlice::from(&data[..])]).unwrap();
            }
            root = format!("round {round} commit {commit}").into_bytes();
            client.commit(Some(&root)).unwrap();
        }
    }
}

/// A guest's fsyncs are ordered commits, uploaded later: a cell whose VM goes right after them opens
/// again with every one of them.
#[test]
fn ordered_commits_are_whole_once_their_vm_goes() {
    let dir = common::daemon::isolated_test_dir();
    let (_daemon, socket) = daemon(dir.path());
    let cell = common::cell_of(&CellClient::connect_new(&socket, 0, 1 << 28).unwrap());
    let (mut last, mut sequence) = (Vec::<(ExtentId, Vec<u8>)>::new(), 1);
    for round in 0..50u64 {
        let client = CellClient::connect_cell(&socket, cell).unwrap();
        for (extent, data) in last.drain(..) {
            let mut read = vec![0; data.len()];
            let found = client.read(extent, 0, &mut [VolatileSliceMut::from(&mut read[..])]);
            assert_eq!(found.map(|()| read), Ok(data), "round {round}: {extent:?}");
        }
        for commit in 0..20u64 {
            let extent = ExtentId { cell: client.cell(), sequence };
            sequence += 1;
            let data = vec![(round * 20 + commit) as u8; 4096];
            client.write(extent, 0, &[VolatileSlice::from(&data[..])]).unwrap();
            client.commit_ordered(None).unwrap();
            last.push((extent, data));
        }
    }
}

/// TASK-50.2: a cell whose daemon goes is told at once, and what it asks fails from then on; one
/// that closes its connection itself is told nothing.
#[test]
fn cells_are_told_when_their_daemon_goes() {
    let dir = tempfile::tempdir().unwrap();
    let (mut daemon, socket) = daemon(dir.path());
    let closed = CellClient::connect_new(&socket, 0, 1 << 28).unwrap();
    let (told, lost) = std::sync::mpsc::channel();
    let told_closed = told.clone();
    closed.on_daemon_lost(move || told_closed.send("closed").unwrap());
    drop(closed);

    let client = CellClient::connect_new(&socket, 0, 1 << 28).unwrap();
    client.on_daemon_lost(move || told.send("cell").unwrap());
    let write = |sequence| {
        let extent = ExtentId { cell: client.cell(), sequence };
        client.write(extent, 0, &[VolatileSlice::from(&[7; 4096][..])])
    };
    write(1).unwrap();
    daemon.crash();
    assert_eq!(lost.recv_timeout(Duration::from_secs(10)), Ok("cell"));
    assert_eq!(write(2), Err(cladefs::Errno::EIO));
    assert!(lost.try_recv().is_err(), "a cell closed was told");
}

/// A VM with an ephemeral cell can't be suspended, whichever of its cells the VMM asks a version of
/// first: refused (`ENOTSUP`), it has made none, and each of the VM's cells goes on, as it was. The
/// same VM is suspended once it has persistent cells alone.
#[test]
fn a_vm_with_an_ephemeral_cell_is_not_suspended() {
    let dir = common::daemon::isolated_test_dir();
    let (_daemon, socket) = daemon(dir.path());
    let control = cladefs::testing::Control::connect(control_socket(dir.path())).unwrap();
    let persistent = CellClient::connect_new(&socket, 0, 1 << 28).unwrap();
    let disk = common::cell_of(&persistent);
    let versions = || {
        let of = ListVersionsRequest { tenant: disk.tenant, cell: disk.id };
        control.call(async |client| client.list_versions(of).await).unwrap().versions
    };
    let connection = DaemonConnection::connect(&socket).unwrap();
    let ephemeral = connection.open_disk_ephemeral("0/0", 1 << 28).unwrap();
    assert!(ephemeral.is_ephemeral() && !persistent.is_ephemeral());

    for cell in [&persistent, &ephemeral] {
        let extent = |sequence| ExtentId { cell: cell.cell(), sequence };
        let write = |sequence| {
            let data = [sequence as u8; 4096];
            cell.write(extent(sequence), 0, &[VolatileSlice::from(&data[..])]).unwrap();
            cell.commit_ordered(None).unwrap();
        };
        write(1);
        assert_eq!(cell.make_version(), Err(Errno::ENOTSUP));
        assert!(versions().is_empty(), "a refused version was made");
        write(2);
        for sequence in [1, 2] {
            let mut read = [0; 4096];
            cell.read(extent(sequence), 0, &mut [VolatileSliceMut::from(&mut read[..])]).unwrap();
            assert_eq!(read, [sequence as u8; 4096]);
        }
    }

    drop(ephemeral);
    let made = persistent.make_version().unwrap();
    assert_eq!(versions().iter().map(|listed| listed.id).collect::<Vec<_>>(), [made.version]);
}
