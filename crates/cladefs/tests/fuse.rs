// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! FUSE disk files (board 16153): a daemon's disk cells as `MOUNTPOINT/TENANT/CELL/volume.img`,
//! mounted for real through `/dev/fuse`: a pattern written and synced, read back on another host,
//! which takes the cell from the bucket once the one that wrote it drained; ext4 made on a file,
//! loop-mounted, its files written, read back the same way, a trim of it discarding through the
//! file; and a second writer refused, whichever way it comes, the first never fenced.
//!
//! Root's, as a FUSE mount every tenant's user reaches is (`allow_other`), and loop devices:
//! ignored, run as root by `scripts/test-fuse-disks.sh` on a host with `/dev/fuse`, loop devices
//! and e2fsprogs.

#![cfg(all(target_os = "linux", not(madsim)))]

mod common;

use cladefs::CellId;
use cladefs::cladefsd::drain::drain_daemon;
use cladefs_config::{FuseConfig, FuseSync};
use common::daemon::Daemon;
use std::fs::OpenOptions;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Sets the bucket every daemon of the test shares: a directory of `dir`'s, as a host's bucket is
/// another's than its disks.
fn shared_bucket(dir: &Path) {
    let bucket = dir.join("bucket");
    std::fs::create_dir(&bucket).unwrap();
    let master_key: String = (0..32u8).map(|b| format!("{b:02x}")).collect();
    // SAFETY: each test runs in a process of its own (nextest), whose other threads don't read
    // the environment yet.
    unsafe {
        std::env::remove_var("CLADEFS_KMS");
        std::env::set_var("CLADEFS_MASTER_KEY", &master_key);
        std::env::set_var("CLADEFSD_BUCKET", format!("file://{}/", bucket.display()));
        std::env::set_var("CLADEFSD_TOKEN", "1");
    }
}

/// The hosts of a test, sharing one bucket: each a daemon of its own, with disks of its own.
struct Hosts {
    dir: PathBuf,
    hosts: usize,
}

impl Hosts {
    fn new(dir: &Path) -> Self {
        shared_bucket(dir);
        Self { dir: dir.to_owned(), hosts: 0 }
    }

    /// The next host's daemon, its disk files mounted on its mountpoint, which it returns.
    fn daemon(&mut self, fsync: FuseSync) -> (Daemon, PathBuf) {
        self.daemon_with(FuseConfig { fsync, ..FuseConfig::default() })
    }

    /// The next host's daemon, its disk files mounted on its mountpoint as `config` says.
    fn daemon_with(&mut self, config: FuseConfig) -> (Daemon, PathBuf) {
        self.hosts += 1;
        let dir = self.dir.join(format!("host{}", self.hosts));
        let mountpoint = dir.join("files");
        std::fs::create_dir_all(&mountpoint).unwrap();
        let daemon = Daemon::cold(&dir);
        let config = FuseConfig { mountpoint: Some(mountpoint.clone()), ..config };
        daemon.inner.mount_fuse(&config).unwrap();
        assert!(daemon.inner.fuse_mounted());
        (daemon, mountpoint)
    }

    /// The next host's daemon, as [`Hosts::daemon`], having taken `cell` from the bucket, as its
    /// control plane would move it there once the host before drained.
    fn taking(&mut self, fsync: FuseSync, cell: CellId) -> (Daemon, PathBuf) {
        let (mut daemon, mountpoint) = self.daemon(fsync);
        let token = 1 + self.hosts as u64;
        assert_eq!(daemon.create(cell, Some(token)).unwrap(), cell);
        (daemon, mountpoint)
    }
}

/// Drains `daemon`, which must drain whole, its disk files unmounted with it.
fn drain(daemon: &Daemon, mountpoint: &Path) {
    let inner = &daemon.inner;
    inner.block_on(drain_daemon(inner, Duration::from_secs(60))).unwrap();
    assert!(!inner.fuse_mounted());
    let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap();
    assert!(!mounts.contains(mountpoint.to_str().unwrap()), "{mountpoint:?} unmounted: {mounts}");
}

/// The path of `cell`'s file `name` under `mountpoint`.
fn file(mountpoint: &Path, cell: CellId, name: &str) -> PathBuf {
    mountpoint.join(format!("{cell}")).join(name)
}

/// Runs `command` with `args`, which must succeed: what it printed.
fn run(command: &str, args: &[&str]) -> String {
    let ran = Command::new(command).args(args).output().unwrap();
    assert!(ran.status.success(), "{command} {args:?}: {}", String::from_utf8_lossy(&ran.stderr));
    String::from_utf8_lossy(&ran.stdout).into_owned()
}

/// Makes the ext4 cladefs gives its disks on the file at `volume`.
fn make_ext4(volume: &str) {
    let layout = ext4_layout::mke2fs_args(EXT4_CAPACITY, 0);
    let mut args: Vec<&str> = layout.iter().map(String::as_str).collect();
    args.extend(["-q", "-F", volume]);
    run("mke2fs", &args);
}

/// A new disk cell of the default tenant's on `daemon`, of `capacity` bytes.
fn disk_cell(daemon: &mut Daemon, capacity: u64) -> CellId {
    use cladefs::cladefsd::control::proto::{CellKind, CreateCellRequest};
    let request =
        CreateCellRequest { capacity, kind: CellKind::Disk as i32, ..CreateCellRequest::default() };
    let made = daemon.runtime.block_on(daemon.client.create_cell(request)).unwrap().into_inner();
    CellId { tenant: made.tenant, id: made.cell }
}

/// The bytes of the cells of the tests that need no filesystem on them.
const CAPACITY: u64 = 64 << 20;

/// The bytes of a cell ext4 is made on.
const EXT4_CAPACITY: u64 = 512 << 20;

/// Opens `cell` as a VM process does, once the mount's files of it are let go of: a `close(2)`
/// returns before the kernel lets go of the file (`FUSE_RELEASE` comes after), and the cell
/// closes after that, so an opening refused meanwhile (`EBUSY`) is tried again, for 10 s at most.
fn open_once_released(daemon: &Daemon, cell: CellId) -> cladefs::CellClient {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match cladefs::CellClient::connect_cell(&daemon.vms, cell) {
            Ok(client) => return client,
            Err(err) if std::time::Instant::now() < deadline => {
                assert!(format!("{err:#}").contains("EBUSY"), "opening {cell}: {err:#}");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("opening {cell}, its files let go of 10 s ago: {err:#}"),
        }
    }
}

/// What a test writes at `at` of an image: [`common::pattern`]'s bytes of `seed`.
const WRITES: [(u64, u64); 3] = [(0, 1), (5 << 20, 2), (CAPACITY - (64 << 10), 3)];

/// A pattern written to a cell's `volume.img` and synced reads back the same on another host,
/// which takes the cell from the bucket once the one that wrote it drained, its mount gone with
/// it; where nothing was written, zeros. The file is the cell's capacity; its directory lists `cell.json`
/// beside it, which says the cell's capacity and that no one writes it.
#[test]
#[ignore = "root's: mounts FUSE for every user (scripts/test-fuse-disks.sh)"]
fn a_pattern_written_and_synced_survives_reopening() {
    let dir = tempfile::tempdir().unwrap();
    let mut hosts = Hosts::new(dir.path());
    let (mut daemon, mountpoint) = hosts.daemon(FuseSync::Local);
    let cell = disk_cell(&mut daemon, CAPACITY);
    let volume = file(&mountpoint, cell, "volume.img");
    let tenant_dir: Vec<_> = std::fs::read_dir(mountpoint.join("0"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    let cell_name = format!("{cell}").rsplit('/').next().unwrap().to_owned();
    assert_eq!(tenant_dir, [cell_name]);
    assert_eq!(std::fs::metadata(&volume).unwrap().len(), CAPACITY);
    {
        let image = OpenOptions::new().read(true).write(true).open(&volume).unwrap();
        for (at, seed) in WRITES {
            image.write_all_at(&common::pattern(seed), at).unwrap();
        }
        image.sync_all().unwrap();
    }
    drain(&daemon, &mountpoint);

    let (daemon, mountpoint) = hosts.taking(FuseSync::Local, cell);
    let volume = file(&mountpoint, cell, "volume.img");
    let image = OpenOptions::new().read(true).open(&volume).unwrap();
    for (at, seed) in WRITES {
        let mut read = vec![0; 64 << 10];
        image.read_exact_at(&mut read, at).unwrap();
        assert!(read == common::pattern(seed), "the pattern of {seed} at {at}");
    }
    let mut hole = vec![1; 64 << 10];
    image.read_exact_at(&mut hole, 1 << 20).unwrap();
    assert!(hole.iter().all(|&byte| byte == 0), "what was never written reads as zeros");
    let mut past = Vec::new();
    let mut end = image.try_clone().unwrap();
    end.seek(SeekFrom::Start(CAPACITY - 10)).unwrap();
    end.read_to_end(&mut past).unwrap();
    assert_eq!(past.len(), 10, "reads end at its capacity");
    drop((image, end));
    let meta: serde_json::Value =
        serde_json::from_slice(&std::fs::read(file(&mountpoint, cell, "cell.json")).unwrap())
            .unwrap();
    assert_eq!(meta["capacity"], CAPACITY);
    assert_eq!(meta["writer"], "nobody");
    drain(&daemon, &mountpoint);
}

/// ext4 made on a cell's `volume.img` through the mount, loop-mounted, its files written and
/// unmounted, reads back whole on another host, which takes the cell from the bucket; a trim of it, its
/// discards punched holes in the file, leaves what it keeps. Its fsyncs wait for the bucket here
/// (`[fuse].fsync = "uploaded"`), as a host whose disk doesn't outlive it has them.
#[test]
#[ignore = "root's: mounts FUSE for every user, and ext4 on a loop device (scripts/test-fuse-disks.sh)"]
fn ext4_on_a_loop_device_survives_reopening() {
    let dir = tempfile::tempdir().unwrap();
    let mut hosts = Hosts::new(dir.path());
    let (mut daemon, mountpoint) = hosts.daemon(FuseSync::Uploaded);
    let cell = disk_cell(&mut daemon, EXT4_CAPACITY);
    let volume = file(&mountpoint, cell, "volume.img");
    let mounted = dir.path().join("ext4");
    std::fs::create_dir(&mounted).unwrap();
    let (volume_path, mounted_path) = (volume.to_str().unwrap(), mounted.to_str().unwrap());
    make_ext4(volume_path);
    run("mount", &["-o", "loop", volume_path, mounted_path]);
    let files: Vec<(String, Vec<u8>)> = (0..16u64)
        .map(|n| (format!("dir{}/file{n}", n % 3), (0..n + 1).flat_map(common::pattern).collect()))
        .collect();
    for (name, contents) in &files {
        let path = mounted.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::File::create(&path).unwrap().write_all(contents).unwrap();
    }
    std::fs::write(mounted.join("doomed"), vec![7u8; 8 << 20]).unwrap();
    run("sync", &[]);
    std::fs::remove_file(mounted.join("doomed")).unwrap();
    let trimmed = run("fstrim", &["-v", mounted_path]);
    assert!(trimmed.contains("trimmed"), "fstrim: {trimmed}");
    run("umount", &[mounted_path]);
    drain(&daemon, &mountpoint);

    let (daemon, mountpoint) = hosts.taking(FuseSync::Uploaded, cell);
    let volume = file(&mountpoint, cell, "volume.img");
    let volume_path = volume.to_str().unwrap();
    run("e2fsck", &["-f", "-n", volume_path]);
    run("mount", &["-o", "loop,ro", volume_path, mounted_path]);
    for (name, contents) in &files {
        assert!(std::fs::read(mounted.join(name)).unwrap() == *contents, "{name} read back");
    }
    assert!(!mounted.join("doomed").exists());
    run("umount", &[mounted_path]);
    drain(&daemon, &mountpoint);
}

/// A cell's image is written by one at a time: while a file writes it, a second file's opening to
/// write is refused, and a VM process's opening of the cell; while a VM process has it, the file's
/// opening is refused, the VM process never fenced: its cell still its, open and writable.
#[test]
#[ignore = "root's: mounts FUSE for every user (scripts/test-fuse-disks.sh)"]
fn a_second_writer_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut hosts = Hosts::new(dir.path());
    let (mut daemon, mountpoint) = hosts.daemon(FuseSync::Local);
    let cell = disk_cell(&mut daemon, CAPACITY);
    let volume = file(&mountpoint, cell, "volume.img");
    let busy =
        |opened: std::io::Result<std::fs::File>| opened.map(drop).map_err(|err| err.raw_os_error());

    let writing = OpenOptions::new().read(true).write(true).open(&volume).unwrap();
    assert_eq!(busy(OpenOptions::new().write(true).open(&volume)), Err(Some(libc::EBUSY)));
    let refused = cladefs::CellClient::connect_cell(&daemon.vms, cell).map(drop);
    assert!(refused.is_err(), "a VM process's opening is refused while a file writes the cell");
    // Read alone, a file shares it with the one writing.
    drop(OpenOptions::new().read(true).open(&volume).unwrap());
    drop(writing);

    let vm = open_once_released(&daemon, cell);
    assert_eq!(
        busy(OpenOptions::new().read(true).write(true).open(&volume)),
        Err(Some(libc::EBUSY))
    );
    assert_eq!(busy(OpenOptions::new().read(true).open(&volume)), Err(Some(libc::EBUSY)));
    assert!(daemon.stat(cell).unwrap().open, "the VM process has its cell still");
    drop(vm);
    daemon.wait_closed(cell);
    // The cell is the file's again once the VM process lets it go.
    let mut writing = OpenOptions::new().write(true).open(&volume).unwrap();
    writing.write_all(b"the cell is the file's once the VM process lets it go").unwrap();
    writing.sync_all().unwrap();
    drop(writing);
    drain(&daemon, &mountpoint);
}

/// Of a cell with several directories here that no hand-over marks, as a disk that was offline leaves
/// one while the cell leaves the host and comes back, `cell.json` is that of the one its head names:
/// a VM process that has the cell open is its writer.
#[test]
#[ignore = "root's: mounts FUSE for every user (scripts/test-fuse-disks.sh)"]
fn a_cells_meta_is_of_the_directory_its_head_names() {
    let dir = tempfile::tempdir().unwrap();
    let mut hosts = Hosts::new(dir.path());
    let (mut daemon, mountpoint) = hosts.daemon(FuseSync::Local);
    let cell = disk_cell(&mut daemon, CAPACITY);
    let current = daemon.cell_path(cell);
    drain(&daemon, &mountpoint);
    // The same host's disk, its daemon started again: the cell, and older ones of it, eight, as
    // whichever is listed first was taken.
    let (before, after) = (dir.path().join("host1"), dir.path().join("host2"));
    std::fs::create_dir(&after).unwrap();
    let copied = |from: &Path, to: &Path| {
        run("cp", &["-a", from.to_str().unwrap(), to.to_str().unwrap()]);
    };
    copied(&before.join("disk0"), &after.join("disk0"));
    let tenant = after.join(current.parent().unwrap().strip_prefix(&before).unwrap());
    for _ in 0..8 {
        let older = cladefs_core::copies::path(&tenant, cell, cladefs_core::copies::draw());
        copied(&current, &older);
    }

    let (mut daemon, mountpoint) = hosts.daemon(FuseSync::Local);
    let vm = daemon.open(cell);
    let meta = std::fs::read(file(&mountpoint, cell, "cell.json")).unwrap();
    let meta: serde_json::Value = serde_json::from_slice(&meta).unwrap();
    assert_eq!(meta["writer"], "other", "{meta}");
    drop(vm);
    daemon.wait_closed(cell);
    // No whole drain: these older ones, of the epoch the cell has still, say of no commit of theirs
    // that it is uploaded, as one that the cell left since wouldn't be asked.
    let inner = &daemon.inner;
    let left = inner.block_on(drain_daemon(inner, Duration::from_secs(5))).unwrap_err();
    assert_eq!(left.unuploaded, 8, "{left}");
    assert!(!inner.fuse_mounted());
}

/// RAII guard that creates a sibling cgroup v2 leaf with `memory.high` set, moves the current
/// process into it so both the FUSE daemon (workers + page-cache flushers) and writers experience
/// real kernel direct reclaim and throttling without memcg OOM-kills, and restores the original
/// cgroup on drop.
struct TightMemoryCgroup {
    parent_procs: PathBuf,
    leaf: PathBuf,
}

/// Outcome of attempting to enter a tight cgroup v2 `memory.high` leaf.
enum CgroupSetup {
    /// Entered the leaf cgroup; the caller must assert direct-reclaim events (`high > 0`).
    Entered(TightMemoryCgroup),
    /// Host lacks writable unified cgroup v2 with the `memory` controller.
    Unsupported(String),
}

impl TightMemoryCgroup {
    fn enter(memory_high_bytes: u64) -> Result<CgroupSetup, String> {
        let root = Path::new("/sys/fs/cgroup");
        if !root.join("cgroup.controllers").exists() {
            return Ok(CgroupSetup::Unsupported(
                "/sys/fs/cgroup/cgroup.controllers absent (not unified cgroup v2)".into(),
            ));
        }
        let root_controllers = std::fs::read_to_string(root.join("cgroup.controllers"))
            .map_err(|e| format!("reading {}/cgroup.controllers: {e}", root.display()))?;
        if !root_controllers.split_whitespace().any(|c| c == "memory") {
            return Ok(CgroupSetup::Unsupported(format!(
                "kernel cgroup v2 lacks memory controller ({root_controllers:?})"
            )));
        }
        let cgroups = std::fs::read_to_string("/proc/self/cgroup")
            .map_err(|e| format!("reading /proc/self/cgroup: {e}"))?;
        let Some(rel) = cgroups.lines().find_map(|line| line.strip_prefix("0::")) else {
            return Ok(CgroupSetup::Unsupported(format!(
                "process not on unified cgroup v2 ({cgroups:?})"
            )));
        };
        let trimmed = rel.trim_start_matches('/');
        let current = if trimmed.is_empty() { root.to_path_buf() } else { root.join(trimmed) };
        // When running directly in the cgroup v2 root (`0::/`), create a child directly under
        // `/sys/fs/cgroup` (the root cgroup is exempt from the no-internal-processes rule).
        // Otherwise create a sibling leaf under `current`'s parent.
        let parent = if current == root {
            root
        } else {
            current
                .parent()
                .ok_or_else(|| format!("current cgroup {} has no parent", current.display()))?
        };
        let subtree_path = parent.join("cgroup.subtree_control");
        let subtree = std::fs::read_to_string(&subtree_path)
            .map_err(|e| format!("reading {}: {e}", subtree_path.display()))?;
        if !subtree.split_whitespace().any(|c| c == "memory") {
            if let Err(err) = std::fs::write(&subtree_path, "+memory") {
                if matches!(
                    err.raw_os_error(),
                    Some(libc::EROFS | libc::EACCES | libc::EPERM | libc::EBUSY)
                ) {
                    return Ok(CgroupSetup::Unsupported(format!(
                        "cannot enable +memory in {}: {err}",
                        subtree_path.display()
                    )));
                }
                return Err(format!("enabling +memory in {}: {err}", subtree_path.display()));
            }
            let updated = std::fs::read_to_string(&subtree_path)
                .map_err(|e| format!("re-reading {}: {e}", subtree_path.display()))?;
            if !updated.split_whitespace().any(|c| c == "memory") {
                return Err(format!(
                    "memory controller still absent in {} after +memory ({updated:?})",
                    subtree_path.display()
                ));
            }
        }
        let leaf = parent.join(format!("cladefs-fuse-reclaim-{}", std::process::id()));
        let _ = std::fs::remove_dir(&leaf);
        if let Err(err) = std::fs::create_dir(&leaf) {
            if matches!(err.raw_os_error(), Some(libc::EROFS | libc::EACCES | libc::EPERM)) {
                return Ok(CgroupSetup::Unsupported(format!(
                    "cgroupfs {} is not writable: {err}",
                    parent.display()
                )));
            }
            return Err(format!("mkdir {}: {err}", leaf.display()));
        }
        if let Err(err) = std::fs::write(leaf.join("memory.high"), memory_high_bytes.to_string())
            .and_then(|()| {
                std::fs::write(leaf.join("cgroup.procs"), std::process::id().to_string())
            })
        {
            let _ = std::fs::remove_dir(&leaf);
            return Err(format!("configuring {}: {err}", leaf.display()));
        }
        Ok(CgroupSetup::Entered(Self { parent_procs: current.join("cgroup.procs"), leaf }))
    }

    fn high_events(&self) -> u64 {
        std::fs::read_to_string(self.leaf.join("memory.events"))
            .unwrap_or_default()
            .lines()
            .find_map(|line| line.strip_prefix("high "))
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0)
    }
}

impl Drop for TightMemoryCgroup {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.parent_procs, std::process::id().to_string());
        let _ = std::fs::remove_dir(&self.leaf);
    }
}

/// Heavy dirty writeback on a loop-mounted ext4 over FUSE under a tight cgroup v2 `memory.high`
/// reclaim threshold (when the memory controller is enabled in `cgroup.subtree_control`) must
/// complete without deadlocking FUSE worker or `local_cell::pages` flusher threads, and verifies
/// both thread pools on this daemon activated `PR_SET_IO_FLUSHER` (`PR_GET_IO_FLUSHER == 1`).
#[test]
#[ignore = "root's: mounts FUSE and ext4 on a loop device (scripts/test-fuse-disks.sh)"]
fn ext4_loop_heavy_writeback_does_not_deadlock_fuse_workers() {
    let dir = tempfile::tempdir().unwrap();
    let mut hosts = Hosts::new(dir.path());
    let (mut daemon, mountpoint) = hosts.daemon(FuseSync::Local);
    let cell = disk_cell(&mut daemon, EXT4_CAPACITY);
    let volume = file(&mountpoint, cell, "volume.img");
    let mounted = dir.path().join("ext4");
    std::fs::create_dir(&mounted).unwrap();
    let (volume_path, mounted_path) = (volume.to_str().unwrap(), mounted.to_str().unwrap());
    make_ext4(volume_path);
    run("mount", &["-o", "loop", volume_path, mounted_path]);

    // Set a 64 MiB cgroup v2 `memory.high` threshold while writing 128 MiB of dirty ext4 page-cache
    // data so kernel direct reclaim and throttling fire without OOM-killing the in-process daemon.
    // Fail hard on broken cgroup setup rather than silently skipping the reclaim assertion.
    let cgroup = match TightMemoryCgroup::enter(64 << 20)
        .expect("failed to configure tight cgroup v2 memory.high")
    {
        CgroupSetup::Entered(cg) => Some(cg),
        CgroupSetup::Unsupported(why) => {
            eprintln!("fuse writeback test: running without cgroup v2 memory.high ({why})");
            None
        }
    };
    let payload = vec![0x5au8; 1 << 20];
    std::thread::scope(|scope| {
        for worker in 0..4usize {
            let mounted = mounted.clone();
            let payload = &payload;
            scope.spawn(move || {
                for i in 0..32usize {
                    let path = mounted.join(format!("w{worker}-{i}.bin"));
                    let mut f = std::fs::File::create(&path).unwrap();
                    f.write_all(payload).unwrap();
                    if i % 8 == 7 {
                        f.sync_data().unwrap();
                    }
                }
            });
        }
    });
    run("sync", &[]);
    if let Some(cg) = &cgroup {
        let high = cg.high_events();
        eprintln!("fuse writeback cgroup memory.events high={high}");
        assert!(
            high > 0,
            "expected 128 MiB writeback under 64 MiB memory.high to trigger direct reclaim"
        );
    }
    drop(cgroup);

    // Root mounts must activate PR_SET_IO_FLUSHER on both this daemon's FUSE worker threads and
    // its own Host's page-cache flusher threads (verified via PR_GET_IO_FLUSHER == 1).
    assert!(
        daemon.inner.fuse_io_flusher_threads() > 0,
        "expected FUSE worker threads to activate PR_SET_IO_FLUSHER under root"
    );
    assert!(
        daemon.inner.page_cache_io_flusher_threads() > 0,
        "expected daemon page-cache flusher threads to activate PR_SET_IO_FLUSHER under root"
    );

    run("umount", &[mounted_path]);
    run("e2fsck", &["-f", "-n", volume_path]);
    drain(&daemon, &mountpoint);
}

/// `[fuse]`'s owner and mode, with `allow_other`, are what the kernel holds every user to: `stat`
/// says them, the user they name reads the cell's files, and another user is refused.
#[test]
#[ignore = "root's: mounts FUSE for every user, runs commands as others (scripts/test-fuse-disks.sh)"]
fn the_configured_owner_alone_reaches_the_files() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let dir = tempfile::tempdir().unwrap();
    // The way to the mount open to every user: a tempdir is its maker's alone.
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut hosts = Hosts::new(dir.path());
    let config = FuseConfig {
        uid: Some(65534),
        gid: Some(65534),
        mode: Some("0600".to_owned()),
        allow_other: true,
        ..FuseConfig::default()
    };
    let (mut daemon, mountpoint) = hosts.daemon_with(config);
    std::fs::set_permissions(mountpoint.parent().unwrap(), std::fs::Permissions::from_mode(0o755))
        .unwrap();
    let cell = disk_cell(&mut daemon, CAPACITY);
    let volume = file(&mountpoint, cell, "volume.img");
    let stat = std::fs::metadata(&volume).unwrap();
    assert_eq!((stat.uid(), stat.gid(), stat.mode() & 0o7777), (65534, 65534, 0o600));
    let dir_mode = std::fs::metadata(volume.parent().unwrap()).unwrap().mode() & 0o7777;
    assert_eq!(dir_mode, 0o700);
    let as_user = |uid: u32, path: &Path| {
        let id = uid.to_string();
        Command::new("setpriv")
            .args(["--reuid", &id, "--regid", &id, "--clear-groups", "head", "-c", "16"])
            .arg(path)
            .output()
            .unwrap()
    };
    let owner = as_user(65534, &volume);
    assert!(owner.status.success(), "the owner reads: {}", String::from_utf8_lossy(&owner.stderr));
    assert_eq!(owner.stdout, vec![0; 16], "a new image reads as zeros");
    let meta = as_user(65534, &file(&mountpoint, cell, "cell.json"));
    assert!(meta.status.success(), "the owner reads cell.json");
    let other = as_user(65533, &volume);
    assert!(!other.status.success(), "another user is refused");
    assert!(
        String::from_utf8_lossy(&other.stderr).contains("Permission denied"),
        "refused for permission: {}",
        String::from_utf8_lossy(&other.stderr)
    );
    drain(&daemon, &mountpoint);
}
