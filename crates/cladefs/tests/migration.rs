// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Live migration of an ephemeral cell between two extent daemons sharing a bucket (backlog doc-25,
//! TASK-698.4, board 11369), by the calls a VM manager makes (`CellMove`): forked from a version on
//! the first, written there while the second copies it in rounds, handed over once its guest is gone,
//! read whole on the second, its head then the second's alone. A hand-over while its cell is open is
//! refused, and so is one that was taken back.

#![cfg(target_os = "linux")]

mod common;
use common::process::SpawnedDaemon;

use cladefs::cladefsd::control::cell_move::CellMove;
use cladefs::cladefsd::control::proto::{
    DecommissionHostRequest, EphemeralHost, ForkCellRequest, ListEphemeralHostsRequest,
    MakeVersionRequest, ReceiveCellHandoverResponse, SyncCellRequest,
};
use cladefs::testing::{Control, HeldAddress};
use cladefs::{CellClient, CellId, ExtentId, VolatileSlice, VolatileSliceMut};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const CAPACITY: u64 = 1 << 31;
const EXTENT: usize = 1 << 20;
/// Extents written before the migration begins: past eight segments of 32 MiB, so that some are
/// kept, which the rounds send while the guest runs.
const BEFORE: u64 = 300;
/// Extents written while the migration's rounds run.
const DURING: u64 = 40;

/// Canonical on-disk cell directory for `cell` on a host rooted at `host_dir`.
fn cell_dir(host_dir: &Path, cell: CellId) -> PathBuf {
    host_dir
        .join("disk0/cells")
        .join(base32_id::Padded(cell.tenant).to_string())
        .join(base32_id::Padded(cell.id).to_string())
}

/// A daemon of a host: its process, its VM socket, a client of its control API, and its
/// ephemeral cells' directory.
struct Daemon {
    process: SpawnedDaemon,
    vms: PathBuf,
    control: Control,
    ephemeral: PathBuf,
}

/// A daemon serving in `dir`, keeping its cells in the file bucket at `bucket`, its
/// ephemeral cells' directory in `dir`, serving its peers at `peers`' first address.
fn daemon(dir: &Path, bucket: &Path, peers: &[String]) -> Daemon {
    daemon_with(dir, bucket, peers, &[])
}

/// A daemon as [`daemon`] starts one, its environment `env` besides: failpoints (FAILPOINTS) its
/// build has, as this crate's tests build it with the `failpoints` feature.
fn daemon_with(dir: &Path, bucket: &Path, peers: &[String], env: &[(&str, &str)]) -> Daemon {
    daemon_logging(dir, bucket, peers, env, Stdio::inherit())
}

/// A daemon as [`daemon_with`] starts one, what it logs going to `log`.
fn daemon_logging(
    dir: &Path,
    bucket: &Path,
    peers: &[String],
    env: &[(&str, &str)],
    log: Stdio,
) -> Daemon {
    let disk = dir.join("disk0");
    std::fs::create_dir_all(&disk).unwrap();
    let (vms, control, ephemeral) =
        (dir.join("cladefsd.sock"), dir.join("control.sock"), dir.join("ephemeral"));
    // A daemon killed before leaves its sockets, which one started again would bind.
    for socket in [&vms, &control] {
        let _ = std::fs::remove_file(socket);
    }
    let mut cfg = cladefs::config::Config::default();
    cfg.daemon.vm_socket = Some(vms.clone());
    cfg.daemon.control_socket = Some(control.clone());
    cfg.daemon.token = Some(1);
    cfg.bucket.url = Some(format!("file://{}/", bucket.display()));
    cfg.disk.part_cache = true;
    cfg.disk.ephemeral_journal = Some(ephemeral.clone());
    cfg.disks.push(common::process::disk0(disk));
    cfg.peers.address = Some(peers[0].clone());
    cfg.peers.peers = peers.to_vec();
    cfg.peers.tls_dir = Some(
        std::env::var_os("CLADEFSD_PEER_TLS")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/peer-tls")
            }),
    );
    let mut command = Command::new(env!("CARGO_BIN_EXE_cladefsd"));
    for (name, value) in env {
        match *name {
            "CLADEFSD_MIGRATION_IDLE" => {
                cfg.peers.migration_idle_secs = Some(value.parse().unwrap())
            }
            "CLADEFSD_UPLOAD_INTERVAL" => {
                cfg.bucket.upload_interval_secs = Some(value.parse().unwrap());
            }
            other => {
                command.env(other, value);
            }
        }
    }
    let config_path = dir.join("cladefs.toml");
    std::fs::write(&config_path, cfg.to_toml_string().unwrap()).unwrap();
    command.args(["--config", config_path.to_str().unwrap()]).stderr(log);
    let process = SpawnedDaemon::serving(&mut command, &[&vms, &control]);
    let control = Control::connect(&control).unwrap();
    Daemon { process, vms, control, ephemeral }
}

impl Daemon {
    /// Makes a base cell here with an extent, and a version of it.
    fn based(&self) -> (ExtentId, cladefs::CellVersion) {
        let client = CellClient::connect_new(&self.vms, 0, CAPACITY).unwrap();
        let (tenant, cell) = (0, client.cell());
        let extent = ExtentId { cell, sequence: 1 };
        write(&client, extent);
        drop(client);
        let making = MakeVersionRequest { tenant, cell, keep_last: 0 };
        let made = self.control.call(async |client| client.make_version(making.clone()).await);
        let syncing = SyncCellRequest { tenant, cell };
        self.control.call(async |client| client.sync_cell(syncing.clone()).await).unwrap();
        (extent, cladefs::CellVersion { tenant, cell, version: made.unwrap().version })
    }

    /// Forks an ephemeral cell of `from` here.
    fn fork(&self, from: &cladefs::CellVersion) -> CellId {
        let request = ForkCellRequest {
            tenant: from.tenant,
            cell: from.cell,
            version: from.version,
            persistent: Some(false),
            ..Default::default()
        };
        let forked = self.control.call(async |client| client.fork_cell(request.clone()).await);
        let forked = forked.unwrap();
        CellId { tenant: forked.tenant, id: forked.cell }
    }

    /// Writes the first `extents` of `cell`, open here meanwhile.
    fn write_first(&self, cell: CellId, extents: u64) {
        let client = CellClient::connect_cell(&self.vms, cell).unwrap();
        for sequence in 1..=extents {
            write(&client, ExtentId { cell: cell.id, sequence });
        }
    }

    /// Lets `moving`'s target copy its cells while they are open here.
    fn allow(&self, moving: &CellMove) -> Result<(), cladefs::Error> {
        self.control.call(async |client| moving.allow(client).await).map(drop)
    }

    /// Copies the cells of `moving` here, while they are open at its source.
    fn pre_copy(&self, moving: &CellMove) -> Result<(), cladefs::Error> {
        self.control.call(async |client| moving.pre_copy(client, 4).await).map(drop)
    }

    /// Reserves the cells of `moving`, closed here, for its target.
    fn start(&self, moving: &mut CellMove) -> Result<(), cladefs::Error> {
        self.control.call(async |client| moving.start(client).await)
    }

    /// Moves the cells of `moving` here.
    fn receive(&self, moving: &CellMove) -> Result<ReceiveCellHandoverResponse, cladefs::Error> {
        self.control.call(async |client| moving.receive(client).await)
    }

    /// Removes what this host has left of the cells of `moving`, which its target has.
    fn finish(&self, moving: &CellMove) -> Result<(), cladefs::Error> {
        self.control.call(async |client| moving.finish(client).await).map(drop)
    }

    /// Takes the cells of `moving` back; `EEXIST` if its target has them.
    fn abort(&self, moving: &CellMove) -> Result<(), cladefs::Error> {
        self.control.call(async |client| moving.abort(client).await).map(drop)
    }

    fn decommission(&self, incarnation: u64, none_ok: bool) -> Result<(), cladefs::Error> {
        let request = DecommissionHostRequest { incarnation, none_ok };
        self.control.call(async |client| client.decommission_host(request).await).map(drop)
    }

    fn ephemeral_hosts(&self) -> Vec<EphemeralHost> {
        let request = ListEphemeralHostsRequest {};
        let listed = self.control.call(async |client| client.list_ephemeral_hosts(request).await);
        listed.unwrap().hosts
    }

    /// Reads the host's persisted ephemeral incarnation (`cladefs ephemeral host 2`).
    fn incarnation(&self) -> u64 {
        let raw = std::fs::read_to_string(self.ephemeral.join("incarnation")).unwrap();
        let (format, value) = raw.split_once('\n').unwrap();
        assert_eq!(format, "cladefs ephemeral host 2");
        value.trim().parse().unwrap()
    }

    /// Kills its process, as a crash does.
    fn kill(&mut self) {
        self.process.reap();
    }
}

/// Bytes of extent `sequence` that don't compress.
fn data(sequence: u64) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64 ^ sequence;
    (0..EXTENT)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

fn write(client: &CellClient, extent: ExtentId) {
    client.write(extent, 0, &[VolatileSlice::from(&data(extent.sequence)[..])]).unwrap();
    client.commit(None).unwrap();
}

fn read(client: &CellClient, extent: ExtentId) -> Vec<u8> {
    let mut read = vec![0; EXTENT];
    client.read(extent, 0, &mut [VolatileSliceMut::from(&mut read[..])]).unwrap();
    read
}

/// Decodes `<cell>head` directly from the file bucket at `bucket`.
fn read_head(bucket: &Path, cell: CellId) -> bucket_cell::layout::Record {
    let bytes = std::fs::read(bucket.join(bucket_cell::layout::head(cell))).unwrap();
    bucket_cell::layout::Record::decode(cell, &bytes).unwrap()
}

/// Whether the permanent clone reference `<parent>refs/<at>/<child>` exists in `bucket`.
fn clone_ref_exists(bucket: &Path, origin: bucket_cell::layout::Origin, child: CellId) -> bool {
    bucket.join(bucket_cell::layout::reference(origin.parent, origin.at, child)).exists()
}

#[test]
fn ephemeral_cells_migrate_live_between_hosts() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    let hosts = [dir.path().join("source"), dir.path().join("target")];
    for path in [&bucket, &hosts[0], &hosts[1]] {
        std::fs::create_dir(path).unwrap();
    }
    let held = [HeldAddress::new(), HeldAddress::new()];
    let [source_at, target_at] = held.each_ref().map(HeldAddress::to_string);
    let source = daemon(&hosts[0], &bucket, &[source_at.clone(), target_at.clone()]);
    let target = daemon(&hosts[1], &bucket, &[target_at, source_at.clone()]);

    // A version on the source, its parent's extent inherited by the ephemeral cell forked from it.
    let (inherited, version) = source.based();
    let child = source.fork(&version);
    let here = cell_dir(&hosts[0], child);
    let there = cell_dir(&hosts[1], child);
    let source_inc = source.incarnation();
    let target_inc = target.incarnation();
    let initial_head = read_head(&bucket, child);
    assert!(!initial_head.deleted(), "newly forked ephemeral head is live");
    assert_eq!(initial_head.ephemeral_owner, Some(source_inc), "head names source incarnation");
    assert!(initial_head.transfer.is_none(), "no pending transfer before hand-over");
    assert!(
        !initial_head.keks.is_empty(),
        "ephemeral fork head must carry a wrapped KEK (board 19189)"
    );
    assert!(
        !initial_head.deks.is_empty(),
        "ephemeral fork head must carry its initial DEK (board 19189)"
    );
    assert!(
        !initial_head.inherited.is_empty(),
        "ephemeral fork head must carry inherited parent DEKs (board 19189)"
    );
    let origin = initial_head.made.origin().expect("ephemeral fork records its origin");
    assert!(clone_ref_exists(&bucket, origin, child), "permanent clone reference written at fork");

    let client = CellClient::connect_cell(&source.vms, child).unwrap();
    let own = |sequence| ExtentId { cell: child.id, sequence };
    for sequence in 1..=BEFORE {
        write(&client, own(sequence));
    }
    let mut moving = CellMove::new(child, (source_inc, &source_at), target_inc);
    source.allow(&moving).unwrap();
    std::thread::scope(|scope| {
        let copying = scope.spawn(|| target.pre_copy(&moving));
        for sequence in BEFORE + 1..=BEFORE + DURING {
            write(&client, own(sequence));
        }
        copying.join().unwrap().unwrap();
    });
    // Open still, the cell is not handed over.
    let busy = source.start(&mut moving).unwrap_err();
    assert_eq!(busy.errno(), Some(cladefs::Errno::EBUSY));
    drop(client);
    source.start(&mut moving).unwrap();
    let received = target.receive(&moving).unwrap();
    assert!(received.reused_bytes > 0, "nothing of the live copy was used");
    let moved = source.abort(&moving).unwrap_err();
    assert_eq!(moved.errno(), Some(cladefs::Errno::EEXIST), "the source answers that it moved");
    assert!(here.exists(), "an abort removed the source's cell directory");
    source.finish(&moving).unwrap();
    assert!(!here.exists(), "the source's cell directory goes as the move is finished");
    assert!(there.exists(), "the target's cell directory is installed once handed over");
    let head = read_head(&bucket, child);
    assert!(!head.deleted(), "handed-over ephemeral head is live");
    assert_eq!(head.ephemeral_owner, Some(target_inc), "head names the target incarnation alone");
    assert!(head.transfer.is_none(), "hand-over transfer settled and cleared");
    assert_eq!(head.made.origin(), Some(origin), "origin preserved across hand-over");
    assert_eq!(head.keks, initial_head.keks, "wrapped KEKs preserved across hand-over");
    assert_eq!(head.deks, initial_head.deks, "DEKs preserved across hand-over");
    assert_eq!(head.inherited, initial_head.inherited, "inherited DEKs preserved across hand-over");
    assert!(clone_ref_exists(&bucket, origin, child), "permanent clone reference stays in place");

    let client = CellClient::connect_cell(&target.vms, child).unwrap();
    assert_eq!(client.cell(), child.id);
    assert!(read(&client, inherited) == data(1), "the parent's extent read otherwise");
    for sequence in 1..=BEFORE + DURING {
        assert!(read(&client, own(sequence)) == data(sequence), "extent {sequence} read otherwise");
    }
    let next = own(BEFORE + DURING + 1);
    write(&client, next);
    drop(client);
    let client = CellClient::connect_cell(&target.vms, child).unwrap();
    assert!(read(&client, next) == data(next.sequence));
    drop(client);
    println!(
        "{} MiB migrated, the target's incarnation {target_inc:x}, head owner {:?}",
        BEFORE + DURING,
        head.ephemeral_owner
    );
}

/// A cell forked on the source, written there, closed: the source's and target's daemons, the
/// cell's ID, each host's peers, their addresses held for its daemon's every start, and the
/// directory the bucket and both hosts are in.
struct Forked {
    // Dropped in this order: the daemons first, killed, then the directory they serve from. The
    // directory gone under a daemon still closing a cell, it logged that it lost the cell's files.
    source: Daemon,
    target: Daemon,
    child: CellId,
    inherited: ExtentId,
    /// What the cell was forked from, which has the inherited extent.
    version: cladefs::CellVersion,
    peers: [[String; 2]; 2],
    _held: [HeldAddress; 2],
    dir: tempfile::TempDir,
}

/// Forks an ephemeral cell on a source, of a version of a base there, and writes `extents` of its
/// own, closed after.
fn forked(extents: u64) -> Forked {
    let dir = tempfile::tempdir().unwrap();
    let bucket = dir.path().join("bucket");
    let hosts = [dir.path().join("source"), dir.path().join("target")];
    for path in [&bucket, &hosts[0], &hosts[1]] {
        std::fs::create_dir(path).unwrap();
    }
    let held = [HeldAddress::new(), HeldAddress::new()];
    let [source_at, target_at] = held.each_ref().map(HeldAddress::to_string);
    let peers = [[source_at.clone(), target_at.clone()], [target_at, source_at]];
    let source = daemon(&hosts[0], &bucket, &peers[0]);
    let target = daemon(&hosts[1], &bucket, &peers[1]);
    let (inherited, version) = source.based();
    let child = source.fork(&version);
    source.write_first(child, extents);
    Forked { source, target, child, inherited, version, peers, _held: held, dir }
}

impl Forked {
    /// Another cell forked on the source as the first was, `extents` of its own written.
    fn fork_another(&self, extents: u64) -> CellId {
        let cell = self.source.fork(&self.version);
        self.source.write_first(cell, extents);
        cell
    }

    fn bucket(&self) -> PathBuf {
        self.dir.path().join("bucket")
    }

    /// The directory of host `host`: 0 the source's, 1 the target's.
    fn host(&self, host: usize) -> PathBuf {
        self.dir.path().join(["source", "target"][host])
    }

    fn here(&self) -> PathBuf {
        cell_dir(&self.host(0), self.child)
    }

    fn there(&self) -> PathBuf {
        cell_dir(&self.host(1), self.child)
    }

    /// A move of the cell from the source to the target, of which nothing is done.
    fn planned(&self) -> CellMove {
        let source = (self.source.incarnation(), self.peers[0][0].as_str());
        CellMove::new(self.child, source, self.target.incarnation())
    }

    /// A move of the cell from the source to the target, which copied it already.
    fn copied(&self) -> CellMove {
        let moving = self.planned();
        self.source.allow(&moving).unwrap();
        self.target.pre_copy(&moving).unwrap();
        moving
    }

    /// Asserts that `moving` moved the cell, whose first `extents` read as written on the target, and
    /// that the source, the move finished, keeps nothing of it.
    fn assert_moved(&self, moving: &CellMove, extents: u64) {
        self.source.finish(moving).unwrap();
        let owner = read_head(&self.bucket(), self.child).ephemeral_owner;
        assert_eq!(owner, Some(self.target.incarnation()));
        assert!(!self.here().exists(), "the source keeps nothing of a cell handed over");
        assert!(self.there().exists(), "the target has no directory of a cell handed over");
        let client = CellClient::connect_cell(&self.target.vms, self.child).unwrap();
        assert!(read(&client, self.inherited) == data(1), "the parent's extent read otherwise");
        for sequence in 1..=extents {
            let extent = ExtentId { cell: self.child.id, sequence };
            assert!(read(&client, extent) == data(sequence), "extent {sequence} read otherwise");
        }
    }

    /// Host `host`'s daemon, killed, as a crash does, and started again.
    fn restart(&mut self, host: usize) {
        self.restart_with(host, &[]);
    }

    /// Host `host`'s daemon, killed, as a crash does, and started again with `env` besides.
    fn restart_with(&mut self, host: usize, env: &[(&str, &str)]) {
        self.restart_logging(host, env, Stdio::inherit());
    }

    /// Host `host`'s daemon, killed, as a crash does, and started again with `env` besides, what
    /// it logs going to `log`. The other has closed its connections to the one killed by then, so
    /// that what it is asked next, it asks the one started.
    fn restart_logging(&mut self, host: usize, env: &[(&str, &str)], log: Stdio) {
        let (dir, bucket) = (self.host(host), self.bucket());
        let (killed, other) = match host {
            0 => (&mut self.source, &self.target),
            _ => (&mut self.target, &self.source),
        };
        killed.kill();
        other.process.wait_disconnected(&self.peers[host][0]);
        *killed = daemon_logging(&dir, &bucket, &self.peers[host], env, log);
    }

    /// Asserts the cell served on the source again, the target holding nothing of it: `<child>head`
    /// owned by the source with no pending transfer, its permanent clone reference intact, and its
    /// `extents` reading as written.
    fn assert_served_again(&self, extents: u64) {
        assert!(!self.there().exists(), "the target holds no cell directory");
        assert!(self.here().exists(), "the source keeps its cell directory");
        let source_inc = self.source.incarnation();
        let head = read_head(&self.bucket(), self.child);
        assert!(!head.deleted(), "aborted hand-over leaves head live");
        assert_eq!(head.ephemeral_owner, Some(source_inc), "head names the source incarnation");
        assert!(head.transfer.is_none(), "aborted transfer cleared from head");
        let origin = head.made.origin().expect("ephemeral fork preserves its origin");
        assert!(
            clone_ref_exists(&self.bucket(), origin, self.child),
            "permanent clone reference stays in place"
        );
        let client = CellClient::connect_cell(&self.source.vms, self.child).unwrap();
        assert!(read(&client, self.inherited) == data(1), "the parent's extent read otherwise");
        for sequence in [1, extents / 2, extents] {
            let extent = ExtentId { cell: self.child.id, sequence };
            assert!(read(&client, extent) == data(sequence), "extent {sequence} read otherwise");
        }
    }
}

/// A hand-over whose target never answers leaves a pending `Transfer` in `<child>head` that names the
/// target's incarnation: the cell opens nowhere, across its source's restart too, and no other
/// hand-over of it begins. Told to take it back, the source clears the `Transfer` by one conditional
/// write, and the hand-over is refused from then on: it serves the cell with all its extents, and
/// hands it over anew, whole.
#[test]
fn a_hand_over_ended_leaves_the_source_serving() {
    let mut forked = forked(4);
    let source_inc = forked.source.incarnation();
    let target_inc = forked.target.incarnation();
    let origin = read_head(&forked.bucket(), forked.child)
        .made
        .origin()
        .expect("ephemeral fork records its origin");

    let mut moving = forked.copied();
    let prepared = read_head(&forked.bucket(), forked.child);
    assert_eq!(prepared.ephemeral_owner, Some(source_inc), "pre-copy leaves source as owner");
    assert!(prepared.transfer.is_none(), "pre-copy does not reserve Transfer yet");
    assert!(clone_ref_exists(&forked.bucket(), origin, forked.child));

    forked.target.kill();
    forked.source.start(&mut moving).unwrap();
    let pending = read_head(&forked.bucket(), forked.child);
    assert!(!pending.deleted());
    assert_eq!(pending.ephemeral_owner, Some(source_inc), "source remains owner while pending");
    let transfer = pending.transfer.as_ref().expect("a hand-over begun reserves Transfer");
    assert_eq!(transfer.target_incarnation(), target_inc, "Transfer names target incarnation");
    assert_eq!(transfer.decision(), None, "Transfer decision still undecided");
    let opens = |forked: &Forked| CellClient::connect_cell(&forked.source.vms, forked.child);
    assert!(opens(&forked).is_err(), "fenced by pending Transfer, it opens not");
    // The source restarted keeps the cell fenced by `<child>head.transfer`.
    forked.restart(0);
    assert!(opens(&forked).is_err(), "fenced by pending Transfer across source restart");
    let after_source_restart = read_head(&forked.bucket(), forked.child);
    assert_eq!(after_source_restart.ephemeral_owner, Some(source_inc));
    let transfer = after_source_restart
        .transfer
        .as_ref()
        .expect("pending Transfer persists across source restart");
    assert_eq!(transfer.target_incarnation(), target_inc);
    assert_eq!(transfer.decision(), None);

    forked.restart(1);
    assert!(!forked.there().exists(), "restarted target holds no uncommitted cell directory");
    let again = forked.source.start(&mut forked.planned()).unwrap_err();
    assert_eq!(again.errno(), Some(cladefs::Errno::ESTALE), "handed over twice at once: {again:#}");
    forked.source.abort(&moving).unwrap();
    let late = forked.target.receive(&moving).unwrap_err();
    assert_eq!(late.errno(), Some(cladefs::Errno::ESTALE), "{late:#}");
    forked.assert_served_again(4);

    let mut moving = forked.copied();
    forked.source.start(&mut moving).unwrap();
    forked.target.receive(&moving).unwrap();
    forked.assert_moved(&moving, 4);
}

/// Board 19633: the calls of a hand-over's target, sent to its source by mistake, are refused, and
/// leave the one copy of the cell, which they would clear as one of a target's from an earlier move.
#[test]
fn a_source_asked_as_the_target_keeps_the_cell() {
    let forked = forked(4);
    let mut moving = forked.planned();
    forked.source.allow(&moving).unwrap();
    let refused = |answer: Result<(), cladefs::Error>| {
        let refused = answer.unwrap_err();
        assert_eq!(refused.errno(), Some(cladefs::Errno::ESTALE), "{refused:#}");
        assert!(forked.here().exists(), "the source removed the one copy of its cell");
    };
    refused(forked.source.pre_copy(&moving));
    forked.source.start(&mut moving).unwrap();
    refused(forked.source.receive(&moving).map(drop));
    forked.target.receive(&moving).unwrap();
    forked.assert_moved(&moving, 4);
}

/// A VM's cells move at the same time, each by a plan of its own. The source asked to take each back
/// says that it moved, and keeps nothing of it once the move is finished: asked again too, as after
/// an answer lost.
#[test]
fn the_cells_of_a_vm_move_at_the_same_time() {
    let forked = forked(2);
    let cells = [(forked.child, 2), (forked.fork_another(3), 3), (forked.fork_another(1), 1)];
    let source = (forked.source.incarnation(), forked.peers[0][0].as_str());
    let target = forked.target.incarnation();
    let there = |host, cell| cell_dir(&forked.host(host), cell).exists();
    let forked = &forked;
    std::thread::scope(|vm| {
        for (cell, _) in cells {
            vm.spawn(move || {
                let mut moving = CellMove::new(cell, source, target);
                forked.source.start(&mut moving).unwrap();
                forked.target.receive(&moving).unwrap();
                for asked in ["first", "again"] {
                    let moved = forked.source.abort(&moving).unwrap_err();
                    let said = moved.errno();
                    assert_eq!(said, Some(cladefs::Errno::EEXIST), "asked {asked}: {moved:#}");
                    forked.source.finish(&moving).unwrap();
                    let kept = (there(0, cell), there(1, cell));
                    assert_eq!(kept, (false, true), "asked {asked}: {cell}");
                }
            });
        }
    });
    for (cell, extents) in cells {
        let client = CellClient::connect_cell(&forked.target.vms, cell).unwrap();
        for sequence in 1..=extents {
            let extent = ExtentId { cell: cell.id, sequence };
            assert!(read(&client, extent) == data(sequence), "{cell}'s extent {sequence}");
        }
    }
}

/// A cell moved, came back, and was written to here. The end of its first move, asked again as after
/// an answer lost, takes nothing of it: its abort says that the cell is here, and to finish it is
/// refused.
#[test]
fn a_move_ended_again_leaves_a_cell_that_came_back() {
    use cladefs::Errno;
    let forked = forked(2);
    let (here, there) = (forked.source.incarnation(), forked.target.incarnation());
    let mut away = forked.planned();
    forked.source.start(&mut away).unwrap();
    forked.target.receive(&away).unwrap();
    // Not told yet, the source has its copy still.
    let mut back = CellMove::new(forked.child, (there, forked.peers[1][0].as_str()), here);
    forked.target.start(&mut back).unwrap();
    forked.source.receive(&back).unwrap();
    forked.target.finish(&back).unwrap();
    let client = CellClient::connect_cell(&forked.source.vms, forked.child).unwrap();
    write(&client, ExtentId { cell: forked.child.id, sequence: 3 });
    drop(client);

    for asked in ["first", "again"] {
        forked.source.abort(&away).unwrap();
        let refused = forked.source.finish(&away).unwrap_err();
        assert_eq!(refused.errno(), Some(Errno::ESTALE), "asked {asked}: {refused:#}");
        let at = (forked.here().exists(), forked.there().exists());
        assert_eq!(at, (true, false), "asked {asked}");
        let late = forked.target.receive(&away).unwrap_err();
        assert_eq!(late.errno(), Some(Errno::ESTALE), "asked {asked}: {late:#}");
    }
    forked.assert_served_again(3);
}

/// Board 19531: a read of the bucket that fails for a moment, on the source as a hand-over starts
/// or on the target as it receives it, is answered with its errno, which tells the caller to ask
/// again; asked again once the bucket answers, each does what it was asked.
#[test]
fn a_bucket_failing_for_a_moment_says_its_errno_and_the_hand_over_goes_on() {
    use cladefs::Errno;
    const FAILING: [(&str, &str); 1] = [("FAILPOINTS", "head::record_read=return")];
    let mut forked = forked(4);
    let mut moving = forked.planned();

    forked.restart_with(0, &FAILING);
    let failed = forked.source.allow(&moving).unwrap_err();
    assert_eq!(failed.errno(), Some(Errno::EIO), "{failed:#}");
    let failed = forked.source.start(&mut moving).unwrap_err();
    assert_eq!(failed.errno(), Some(Errno::EIO), "{failed:#}");
    forked.restart(0);
    forked.source.start(&mut moving).unwrap();

    forked.restart_with(1, &FAILING);
    let failed = forked.target.receive(&moving).unwrap_err();
    assert_eq!(failed.errno(), Some(Errno::EIO), "{failed:#}");
    assert!(forked.here().exists(), "a hand-over that failed leaves the source its cell");

    // The target failing with an errno that would say, were it an answer, that it refuses the cell
    // or who holds it: the hand-over is neither ended nor taken for done, and can be asked again.
    for (failing, said) in [
        (Errno::EROFS, Errno::EROFS),
        (Errno::ESTALE, Errno::ESTALE),
        (Errno::EBUSY, Errno::EIO),
        (Errno::EAGAIN, Errno::EIO),
        (Errno::EEXIST, Errno::EIO),
    ] {
        let staging = format!("cladefsd::staging_handover=return({})", failing.raw());
        forked.restart_with(1, &[("FAILPOINTS", &staging)]);
        let failed = forked.target.receive(&moving).unwrap_err();
        assert_eq!(failed.errno(), Some(said), "{failing:?}: {failed:#}");
        assert!(forked.here().exists(), "{failing:?}: the source lost its cell");
    }
    forked.restart(1);
    forked.target.receive(&moving).unwrap();
    forked.assert_moved(&moving, 4);
}

/// Board 8521: an operator finds a lost host's incarnation by the cells whose heads name it, and
/// decommissions that one alone: a mistyped one, which no cell's head names, is refused before its
/// tombstone, which is for good, is written, unless said to be a host that kept none.
#[test]
fn a_lost_host_is_decommissioned_by_its_own_incarnation() {
    let mut forked = forked(1);
    let lost = forked.source.incarnation();
    let host =
        |incarnation, cells, decommissioned| EphemeralHost { incarnation, cells, decommissioned };
    forked.source.kill();
    let operator = &forked.target;
    assert_eq!(operator.ephemeral_hosts(), [host(lost, 1, false)]);

    let mistyped = lost ^ 2;
    let refused = operator.decommission(mistyped, false).unwrap_err();
    assert_eq!(refused.errno(), Some(cladefs::Errno::ENOENT), "{refused}");
    assert_eq!(operator.ephemeral_hosts(), [host(lost, 1, false)], "a tombstone was written");
    // Its own, and one no host makes, are refused whatever is said of them.
    for wrong in [operator.incarnation(), lost ^ 1] {
        let refused = operator.decommission(wrong, true).unwrap_err();
        assert_eq!(refused.errno(), Some(cladefs::Errno::EINVAL), "{refused}");
    }

    operator.decommission(lost, false).unwrap();
    assert_eq!(operator.ephemeral_hosts(), [host(lost, 1, true)]);
    // Asked again, as a call cut off is, and of a host that kept no cell.
    operator.decommission(lost, false).unwrap();
    operator.decommission(mistyped, true).unwrap();
    let mut both = [host(lost, 1, true), host(mistyped, 0, true)];
    both.sort_by_key(|host| host.incarnation);
    assert_eq!(operator.ephemeral_hosts(), both);
}
