// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Tests of cladefsctl, cladefs's tool for VMs' disks: offline commands (bucket administration,
//! `import`, `import-memory`, read-only `stat`) without a daemon, and live-cell / control commands
//! through an extent daemon's control API (TASK-43.5, board 11705, hotbed question 542).

use std::path::{Path, PathBuf};
use std::process::Command;

mod common;
use common::process::SpawnedDaemon;

/// cladefsctl, acting on cells itself, with `env` in its environment, or through a daemon,
/// `cladefsd`, of its own.
struct Cladefsctl {
    /// The daemon's control socket, and the daemon, which goes with this.
    daemon: Option<(PathBuf, SpawnedDaemon)>,
    env: Vec<(&'static str, String)>,
}

impl Cladefsctl {
    /// cladefsctl acting through a daemon of its own, serving in `dir`, with `env` in its
    /// environment too.
    fn through_daemon(dir: &Path, env: &[(&str, &str)]) -> Self {
        Self { daemon: Some(daemon(dir, env, std::process::Stdio::inherit())), env: Vec::new() }
    }

    /// Runs cladefsctl with `args`: `(succeeded, stdout, stderr)`.
    fn run_raw(&self, args: &[&Path]) -> (bool, String, String) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cladefsctl"));
        for name in ["CLADEFSD_GRPC", "CLADEFSD_BUCKET", "CLADEFSD_TOKEN", "CLADEFS_CONFIG"] {
            command.env_remove(name);
        }
        if let Some((control, _)) = &self.daemon {
            command.arg("--socket").arg(control);
        }
        for (name, value) in &self.env {
            if *name == "CLADEFSD_GRPC" {
                command.arg("--socket").arg(value);
            } else {
                command.env(name, value);
            }
        }
        command.args(args);
        let output = command.output().expect("running cladefsctl failed");
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    /// Runs cladefsctl with `args`: what it prints, or, if it fails, what it says.
    fn run(&self, args: &[&Path]) -> Result<String, String> {
        let (ok, stdout, stderr) = self.run_raw(args);
        match ok {
            true => Ok(stdout),
            false => Err(stderr),
        }
    }
}

/// Builds a `cladefs::config::Config` for a test daemon in `dir` from `(key, value)` pairs,
/// returning `(config, remaining_process_env)`.
fn build_daemon_config(
    dir: &Path,
    disk: &Path,
    env: &[(&str, &str)],
) -> (cladefs::config::Config, Vec<(String, String)>) {
    let mut cfg = cladefs::config::Config::default();
    cfg.daemon.vm_socket = Some(dir.join("vms.sock"));
    cfg.daemon.control_socket = Some(dir.join("control.sock"));
    cfg.daemon.token = Some(1);
    cfg.bucket.url = Some("memory:///cells".to_owned());
    cfg.disks.push(common::process::disk_entry(disk.to_path_buf()));
    let mut extra_env = Vec::new();
    for &(name, value) in env {
        match name {
            "CLADEFSD_BUCKET" => cfg.bucket.url = Some(value.to_owned()),
            "CLADEFSD_TOKEN" => cfg.daemon.token = value.parse().ok(),
            "CLADEFSD_GRPC" => cfg.daemon.control_socket = Some(PathBuf::from(value)),
            "CLADEFSD_ROOTS" => {
                cfg.disks = std::env::split_paths(value).map(common::process::disk_entry).collect();
            }
            "CLADEFSD_PART_CACHE" => cfg.disk.part_cache = true,
            "CLADEFSD_EPHEMERAL" => cfg.disk.ephemeral_journal = Some(PathBuf::from(value)),
            "CLADEFSD_PEER_ADDRESS" => {
                cfg.peers.address = Some(value.to_owned());
                if cfg.peers.tls_dir.is_none() {
                    cfg.peers.tls_dir = Some(common::peer_tls_dir());
                }
            }
            "CLADEFSD_PEER_SITE" => cfg.peers.site = Some(value.to_owned()),
            "CLADEFS_LOG_FORMAT" => cfg.telemetry.log_format = Some(value.to_owned()),
            "CLADEFS_KMS" => cfg.kms.url = Some(value.to_owned()),
            "CLADEFSD_KMS_LOCAL" => cfg.kms.allow_local = Some(value == "1"),
            other => extra_env.push((other.to_owned(), value.to_owned())),
        }
    }
    (cfg, extra_env)
}

/// An extent daemon serving in `dir`, a host as tests have it ([`HOST`]), with `env` in its
/// environment too, and its standard error `stderr`, once it serves its control API and VM
/// processes: the control socket, and the daemon, which goes with this. Each socket waited for: on
/// macOS a test's VM found no `vms.sock` yet once the control socket served.
fn daemon(
    dir: &Path,
    env: &[(&str, &str)],
    stderr: std::process::Stdio,
) -> (PathBuf, SpawnedDaemon) {
    let disk = dir.join("disk0");
    std::fs::create_dir_all(&disk).unwrap();
    let (cfg, extra_env) = build_daemon_config(dir, &disk, env);
    let control = cfg.daemon.control_socket.clone().unwrap();
    let config_path = common::write_config(&dir.join("cladefs.toml"), &cfg);
    let mut command = Command::new(env!("CARGO_BIN_EXE_cladefsd"));
    command.args(["--config", config_path.to_str().unwrap()]).envs(extra_env).stderr(stderr);
    let child = SpawnedDaemon::serving(&mut command, &[&control, &dir.join("vms.sock")]);
    (control, child)
}

/// TASK-154: `cladefsctl drop` deletes what `take` made, a copy of a cell this host holds nothing
/// of, and a second finds nothing there.
#[test]
fn copies_are_dropped_through_the_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let cladefsctl = Cladefsctl::through_daemon(dir.path(), &[]);
    let capacity = Path::new("16777216");
    let cell = cladefsctl.run(&[Path::new("create"), capacity]).unwrap();
    let cell = Path::new(cell.trim());
    cladefsctl.run(&[Path::new("drop"), cell]).unwrap();
    assert!(cladefsctl.run(&[Path::new("drop"), cell]).is_err(), "a second drop found a cell");
    cladefsctl.run(&[Path::new("take"), capacity, cell, Path::new("2")]).unwrap();
    cladefsctl.run(&[Path::new("drop"), cell]).unwrap();
    assert!(cladefsctl.run(&[Path::new("drop"), cell]).is_err(), "a second drop found a cell");
}

/// TASK-395.7: `cladefsctl share` / `unshare` / `drop-versions` manage a cell's versions through
/// the daemon.
#[test]
fn versions_are_shared_and_unshared_through_the_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let bucket = format!("file://{}", dir.path().join("bucket").display());
    std::fs::create_dir(dir.path().join("bucket")).unwrap();
    let cladefsctl =
        Cladefsctl::through_daemon(dir.path(), &[("CLADEFSD_BUCKET", bucket.as_str())]);
    let base = cladefsctl.run(&[Path::new("create"), Path::new("16777216")]).unwrap();
    let base = Path::new(base.trim());
    let printed = cladefsctl.run(&[Path::new("version"), base]).unwrap();
    let version = printed.trim().to_owned();
    let listed = || cladefsctl.run(&[Path::new("versions"), base]).unwrap();
    assert_eq!(listed(), format!("{version} uploaded\n"));
    let id = Path::new(&version);
    cladefsctl.run(&[Path::new("share"), base, id]).unwrap();
    assert_eq!(listed(), format!("{version} uploaded shared\n"));
    cladefsctl.run(&[Path::new("unshare"), base, id]).unwrap();
    assert_eq!(listed(), format!("{version} uploaded\n"));
    cladefsctl.run(&[Path::new("drop-versions"), base, id]).unwrap();
    assert_eq!(listed(), "");
}

/// `cladefsctl set-peers` names addresses alone: they are of the site of the daemon it asks, whichever
/// that is, never dropped as another's (review 1631).
#[test]
fn peers_set_by_address_are_of_the_daemons_site() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("daemon.log");
    let env = [("CLADEFSD_PEER_ADDRESS", "127.0.0.1:0"), ("CLADEFSD_PEER_SITE", "site-a")];
    let stderr = std::fs::File::create(&log).unwrap();
    let daemon = daemon(dir.path(), &env, stderr.into());
    let cladefsctl = Cladefsctl { daemon: Some(daemon), env: Vec::new() };
    let peers = ["127.0.0.1:7001", "127.0.0.1:7002"];
    cladefsctl.run(&[Path::new("set-peers"), Path::new(peers[0]), Path::new(peers[1])]).unwrap();
    // Logged before the call is answered: what the daemon keeps of those it was given.
    let logged = std::fs::read_to_string(&log).unwrap();
    let kept = format!("peers (site \"site-a\"): {}", peers.join(","));
    assert!(logged.contains(&kept), "{logged}");
}

/// cladefsctl changes no cell another process has open: through the daemon, it refuses (`EBUSY`).
#[test]
fn cells_open_elsewhere_are_left_alone_through_the_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let cladefsctl = Cladefsctl::through_daemon(dir.path(), &[]);
    let vm = cladefs::CellClient::connect_new(dir.path().join("vms.sock"), 0, 1 << 24).unwrap();
    let cell = cladefs::CellId { tenant: 0, id: vm.cell() }.to_string();
    let error =
        cladefsctl.run(&[Path::new("delete"), Path::new(&cell)]).expect_err("deleted an open cell");
    assert!(error.contains("EBUSY (errno 16)"), "{error}");
    drop(vm);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while cladefsctl.run(&[Path::new("delete"), Path::new(&cell)]).is_err() {
        assert!(std::time::Instant::now() < deadline, "delete never succeeded after close");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn declare_wal_lost_writes_declaration_for_peer_incarnation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("bucket");
    std::fs::create_dir(&root).unwrap();
    let url = format!("file://{}/", root.display());
    let master = "ab".repeat(32);
    let ctl = Cladefsctl { daemon: None, env: vec![("CLADEFS_MASTER_KEY", master)] };
    ctl.run(&[Path::new("format-bucket"), Path::new(&url)]).unwrap();

    // Unified storage-15 boot ID (v3): base32 short input writes `lost-wal-volumes/<Padded>`.
    let boot_id = 0xfeed_face_cafe_0001u64;
    let boot_str = base32_id::Short(boot_id).to_string();
    let boot_key = base32_id::Padded(boot_id).to_string();
    ctl.run(&[
        Path::new("declare-wal-lost"),
        Path::new(&url),
        Path::new(&boot_str),
        Path::new("double node loss"),
    ])
    .unwrap();
    assert!(
        root.join("lost-wal-volumes").join(&boot_key).exists(),
        "declare-wal-lost must write lost-wal-volumes/{boot_key}"
    );

    // Legacy storage-14 UUIDv7 (v2) remains accepted and writes `lost-wal-volumes/<uuid>`.
    let inc = bucket_cell::layout::new_wal_uuid_v7();
    let id = bucket_cell::layout::format_wal_uuid(inc);
    ctl.run(&[
        Path::new("declare-wal-lost"),
        Path::new(&url),
        Path::new(&id),
        Path::new("legacy double node loss"),
    ])
    .unwrap();
    assert!(
        root.join("lost-wal-volumes").join(&id).exists(),
        "declare-wal-lost must write lost-wal-volumes/{id}"
    );
}

#[test]
fn managed_disk_refuses_symlinked_cells_dir() {
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("disk");
    let outside = dir.path().join("outside");
    std::fs::create_dir(&disk).unwrap();
    std::fs::create_dir(&outside).unwrap();
    let (cfg, _) = build_daemon_config(dir.path(), &disk, &[]);
    let config = common::write_config(&dir.path().join("cladefs.toml"), &cfg);
    let master = "ab".repeat(32);
    std::os::unix::fs::symlink(&outside, disk.join("cells")).unwrap();
    let message = boot_refusal(dir.path(), &config, &master);
    assert!(message.contains("cells") || message.contains("symlink"), "{message}");
}

fn boot_refusal(dir: &Path, config: &Path, master: &str) -> String {
    use std::time::{Duration, Instant};
    let log = dir.join("daemon.log");
    let mut child = SpawnedDaemon::new(
        Command::new(env!("CARGO_BIN_EXE_cladefsd"))
            .arg("--config")
            .arg(config)
            .env("CLADEFS_MASTER_KEY", master)
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    let exited = loop {
        if let Some(exited) = child.exited() {
            break exited;
        }
        assert!(Instant::now() < deadline, "daemon did not refuse the disk");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!exited.success());
    std::fs::read_to_string(log).unwrap()
}

/// A bucket at the storage version before this build's is refused by everything but
/// `cladefsctl sweep-storage`, which each refusal names, and which converts it once, resumed after
/// it was stopped by an object it couldn't read. A daemon of this build then serves its cells, a
/// version's fork among them, as they were left (hotbed question 744).
#[test]
fn a_bucket_of_the_storage_version_before_is_converted_then_served() {
    use bucket_cell::{keys::CachingKms, layout, metadata::Metadata, object_bucket::ObjectBucket};
    use cladefs::{CellClient, CellId, ExtentId, VolatileSlice, VolatileSliceMut};
    use formats::gates::{CONVERTED_STORAGE, CURRENT_STORAGE, OLDEST_STORAGE};
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let (root, older_host) = (dir.path().join("bucket"), dir.path().join("older"));
    let newer_host = dir.path().join("newer");
    for made in [&root, &older_host, &newer_host] {
        std::fs::create_dir(made).unwrap();
    }
    let url = format!("file://{}/", root.display());
    let master = "ab".repeat(32);
    let env = [("CLADEFSD_BUCKET", url.as_str()), ("CLADEFS_MASTER_KEY", master.as_str())];
    fn run(ctl: &Cladefsctl, args: &[&str]) -> Result<String, String> {
        ctl.run(&args.iter().map(Path::new).collect::<Vec<_>>())
    }
    let block = |sequence: u64| vec![0x40 + sequence as u8; 64 << 10];
    let extent = |cell: CellId, sequence| ExtentId { cell: cell.id, sequence };

    // 1. A cell with a version, a fork of it, and what each wrote since, all in the bucket.
    let ctl = Cladefsctl::through_daemon(&older_host, &env);
    let vms = older_host.join("vms.sock");
    let write = |cell: CellId, sequences: std::ops::RangeInclusive<u64>| {
        let client = CellClient::connect_cell(&vms, cell).unwrap();
        for sequence in sequences {
            let bytes = block(sequence);
            client.write(extent(cell, sequence), 0, &[VolatileSlice::from(&bytes[..])]).unwrap();
            client.commit(Some(format!("root {sequence}").as_bytes())).unwrap();
        }
    };
    let sync = |cell: CellId| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while let Err(err) = run(&ctl, &["sync", &cell.to_string()]) {
            assert!(err.contains("EBUSY") && std::time::Instant::now() < deadline, "{err}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    let base: CellId = run(&ctl, &["create", "16777216"]).unwrap().trim().parse().unwrap();
    write(base, 1..=2);
    sync(base);
    let version = run(&ctl, &["version", &base.to_string()]).unwrap().trim().to_owned();
    let fork = run(&ctl, &["fork", &base.to_string(), &version]).unwrap();
    let fork: CellId = fork.split_whitespace().next().unwrap().parse().unwrap();
    write(fork, 1..=1);
    write(base, 3..=3);
    sync(fork);
    sync(base);
    drop(ctl);

    // 2. As the build before wrote it.
    let vars = extent_keys::kms::Vars::new([("CLADEFS_MASTER_KEY".to_owned(), master.clone())]);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let bucket = Arc::new(ObjectBucket::from_url(&url).unwrap());
        let kms = bucket_cell::bucket_kms::from_vars(&vars, || Ok(bucket.clone())).unwrap();
        bucket_cell::upgrade::testing::turn_back(&*bucket, &CachingKms::new(kms.shared())).await;
    });
    let ctl = Cladefsctl { daemon: None, env: vec![("CLADEFS_MASTER_KEY", master.clone())] };
    let disk = newer_host.join("disk0");
    std::fs::create_dir(&disk).unwrap();
    let (config, _) = build_daemon_config(&newer_host, &disk, &env[..1]);
    let config = common::write_config(&newer_host.join("cladefs.toml"), &config);
    let refused_all = |state: &str| {
        let refused = boot_refusal(&newer_host, &config, &master);
        assert!(refused.contains("cladefsctl sweep-storage"), "{state}: {refused}");
        let refused = run(&ctl, &["ratchet", &url]).unwrap_err();
        assert!(refused.contains("cladefsctl sweep-storage"), "{state}: {refused}");
    };
    refused_all("unconverted");

    // 3. A dry run says what it would do, and does none of it.
    let stored = || {
        let mut objects = std::collections::BTreeMap::new();
        let mut dirs = vec![root.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                match path.is_dir() {
                    true => dirs.push(path),
                    false => drop(objects.insert(path.clone(), std::fs::read(&path).unwrap())),
                }
            }
        }
        objects
    };
    let before = stored();
    let would = run(&ctl, &["sweep-storage", &url, "--dry-run"]).unwrap();
    assert!(would.starts_with("done 0\nalready 0\n"), "{would}");
    assert!(would.contains("converted head 2\n"), "{would}");
    assert_eq!(stored(), before, "a dry run wrote to the bucket");

    // 4. An object it can't read stops it before it writes any.
    let (segment, whole) = (before.iter())
        .find(|(path, _)| {
            let key = path.strip_prefix(&root).unwrap().to_str().unwrap();
            matches!(layout::kind(key), layout::Kind::Segment { .. })
        })
        .unwrap();
    std::fs::write(segment, &whole[..whole.len() / 2]).unwrap();
    let torn = stored();
    let stopped = run(&ctl, &["sweep-storage", &url]).unwrap_err();
    assert!(stopped.contains("1 cells or objects block it"), "{stopped}");
    assert_eq!(stored(), torn, "it wrote to a bucket that it can't convert");
    refused_all("blocked");
    std::fs::write(segment, whole).unwrap();

    // 5. Stopped before its last object, as if killed, its bucket stays refused. Run again, it
    // converts the rest, and once more it finds nothing to do.
    run(&ctl, &["sweep-storage", &url]).unwrap();
    for left in [segment, &root.join(layout::METADATA)] {
        std::fs::write(left, &before[left]).unwrap();
    }
    refused_all("half converted");
    let report: serde_json::Value =
        serde_json::from_str(&run(&ctl, &["sweep-storage", &url, "--json"]).unwrap()).unwrap();
    assert_eq!(report["done"], true, "{report}");
    assert!(report["already"].as_u64().unwrap() > 0, "{report}");
    assert_eq!(report["converted"], serde_json::json!({ "segment": 1 }), "{report}");
    assert_eq!(run(&ctl, &["sweep-storage", &url]).unwrap(), "done 1\nalready 0\n");
    let metadata = std::fs::read(root.join(layout::METADATA)).unwrap();
    let metadata = Metadata::decode(&metadata).unwrap();
    assert_eq!(metadata.storage, CURRENT_STORAGE);
    assert_eq!(metadata.storage_versions, [CURRENT_STORAGE].into());
    assert_eq!(CONVERTED_STORAGE + 1, OLDEST_STORAGE);

    // 6. Another host takes the cells: they read as written, and take more.
    let ctl = Cladefsctl::through_daemon(&newer_host, &env);
    for (cell, own, inherited, root) in [(base, 1..=3, 0, "root 3"), (fork, 1..=1, 2, "root 1")] {
        run(&ctl, &["take", "16777216", &cell.to_string(), "2"]).unwrap();
        let client = CellClient::connect_cell(newer_host.join("vms.sock"), cell).unwrap();
        assert_eq!(client.root().unwrap(), root.as_bytes());
        let own = own.map(|sequence| extent(cell, sequence));
        for extent in own.chain((1..=inherited).map(|sequence| extent(base, sequence))) {
            let mut read = vec![0; 64 << 10];
            client.read(extent, 0, &mut [VolatileSliceMut::from(&mut read[..])]).unwrap();
            assert!(read == block(extent.sequence), "{extent:?} read otherwise");
        }
        let next = extent(cell, 9);
        client.write(next, 0, &[VolatileSlice::from(&block(9)[..])]).unwrap();
        client.commit(Some(b"after")).unwrap();
    }
}

/// `cladefsctl ratchet` never lowers a bucket, nor raises it past this build's own storage version.
#[test]
fn a_ratchet_stays_within_what_this_build_writes() {
    use formats::gates::{CURRENT_STORAGE, OLDEST_WRITABLE_STORAGE};

    let dir = tempfile::tempdir().unwrap();
    let url = format!("file://{}/", dir.path().display());
    let ctl = Cladefsctl { daemon: None, env: vec![("CLADEFS_MASTER_KEY", "ab".repeat(32))] };
    let run = |args: &[&str]| ctl.run(&args.iter().map(Path::new).collect::<Vec<_>>());
    run(&["format-bucket", &url]).unwrap();
    for wrong in [0, OLDEST_WRITABLE_STORAGE - 1, CURRENT_STORAGE + 1, u32::MAX] {
        let refused = run(&["ratchet", &url, "--storage", &wrong.to_string()]);
        assert!(refused.is_err(), "ratcheted to {wrong}: {refused:?}");
    }
    let again = format!("storage_from {CURRENT_STORAGE}\nstorage {CURRENT_STORAGE}\n");
    assert_eq!(run(&["ratchet", &url]).unwrap(), again);
    let shown = run(&["formats", &url]).unwrap();
    let at = format!("storage {CURRENT_STORAGE}\nstorage_versions {CURRENT_STORAGE}\n");
    assert!(shown.starts_with(&at), "{shown}");
}

/// A daemon refuses a disk with cell directories of a build before, which name no copy, and says
/// which: the bucket has what they hold once their host was drained (hotbed question 744).
#[test]
fn a_daemon_refuses_the_cell_directories_of_a_build_before() {
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("disk");
    let tenant = disk.join("cells").join(base32_id::Padded(0).to_string());
    std::fs::create_dir_all(&tenant).unwrap();
    let (config, _) = build_daemon_config(dir.path(), &disk, &[]);
    let config = common::write_config(&dir.path().join("cladefs.toml"), &config);
    let old = [
        base32_id::Padded(0xcafe).to_string(),
        ".staging-1234".to_owned(),
        format!(".handover-{:032x}-{:016x}", 7, 0xcafe),
    ];
    for name in old {
        let path = tenant.join(&name);
        std::fs::create_dir(&path).unwrap();
        let refused = boot_refusal(dir.path(), &config, &"ab".repeat(32));
        assert!(refused.contains(&name), "{name}: {refused}");
        assert!(path.exists(), "{name} was removed");
        std::fs::remove_dir(&path).unwrap();
    }
}

/// A non-empty bucket with neither `metadata.json` nor `identity` is refused as foreign, and a
/// `metadata.json` with an unsupported format version is refused by name.
#[test]
fn foreign_and_corrupt_metadata_buckets_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let master = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let ctl = Cladefsctl { daemon: None, env: vec![("CLADEFS_MASTER_KEY", master.to_owned())] };

    // 1. Foreign non-empty bucket (missing `metadata.json` and `identity`).
    let foreign_dir = dir.path().join("bucket-foreign");
    std::fs::create_dir_all(&foreign_dir).unwrap();
    std::fs::write(foreign_dir.join("some-object"), b"x").unwrap();
    let foreign_url = format!("file://{}", foreign_dir.display());
    for args in [vec!["format-bucket", &foreign_url], vec!["formats", &foreign_url]] {
        let p_args: Vec<&Path> = args.iter().map(Path::new).collect();
        let err = ctl.run(&p_args).expect_err(&format!("cladefsctl {args:?} must refuse foreign"));
        assert!(err.contains("no bucket of cladefs's"), "cladefsctl {args:?}: {err}");
    }
    let disk_foreign = dir.path().join("disk-foreign");
    std::fs::create_dir_all(&disk_foreign).unwrap();
    let (cfg_foreign, _) =
        build_daemon_config(dir.path(), &disk_foreign, &[("CLADEFSD_BUCKET", &foreign_url)]);
    let cfg_foreign_path = common::write_config(&dir.path().join("foreign.toml"), &cfg_foreign);
    let msg = boot_refusal(dir.path(), &cfg_foreign_path, master);
    assert!(msg.contains("no bucket of cladefs's"), "{msg}");

    // 2. Unsupported `metadata.json` format version is refused by name.
    let bad_dir = dir.path().join("bucket-bad-meta");
    std::fs::create_dir_all(&bad_dir).unwrap();
    let bad_format = bucket_cell::metadata::FORMAT.current + 1;
    std::fs::write(
        bad_dir.join(bucket_cell::layout::METADATA),
        format!(r#"{{"format":{bad_format},"storage":1,"storage_versions":[1]}}"#),
    )
    .unwrap();
    let bad_url = format!("file://{}", bad_dir.display());
    let err = ctl
        .run(&[Path::new("formats"), Path::new(&bad_url)])
        .expect_err("cladefsctl formats must refuse unsupported metadata format");
    assert!(err.contains(&format!("bucket metadata version {bad_format}")), "{err}");
}

/// Online `cladefsctl sweep-storage` on a bucket ratcheted from storage 14 to 15 skips open cells
/// (confirmed live via challenger-writes `hosts/<id>/{ping,pong}` answered by the online daemon)
/// and their ancestors, exits non-zero while skipped cells remain, converts closed cells, and
/// completes (exit 0, `done: true`, `storage_versions = [15]`) once open cells close cleanly.
#[test]
fn online_sweep_storage_skips_open_cells_and_completes_once_closed() {
    use bucket_cell::{layout, metadata::Metadata, object_bucket::ObjectBucket};
    use cladefs::{CellClient, CellId, ExtentId, VolatileSlice, VolatileSliceMut};
    use formats::gates::{CURRENT_STORAGE, OLDEST_WRITABLE_STORAGE};

    let dir = tempfile::tempdir().unwrap();
    let (root, host_dir) = (dir.path().join("bucket"), dir.path().join("host"));
    for made in [&root, &host_dir] {
        std::fs::create_dir(made).unwrap();
    }
    let url = format!("file://{}/", root.display());
    let master = "cd".repeat(32);

    // Format bucket at storage 14 (`OLDEST_WRITABLE_STORAGE`) so cells created before ratchet are
    // written in bucket layout 46.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let bucket = ObjectBucket::from_url(&url).unwrap();
        let meta = Metadata::at(OLDEST_WRITABLE_STORAGE);
        bucket_cell::bucket::create(&bucket, layout::METADATA, meta.encode().unwrap())
            .await
            .unwrap();
    });

    let env = [("CLADEFSD_BUCKET", url.as_str()), ("CLADEFS_MASTER_KEY", master.as_str())];
    let ctl = Cladefsctl::through_daemon(&host_dir, &env);
    let offline = Cladefsctl { daemon: None, env: vec![("CLADEFS_MASTER_KEY", master.clone())] };
    fn run(ctl: &Cladefsctl, args: &[&str]) -> Result<String, String> {
        ctl.run(&args.iter().map(Path::new).collect::<Vec<_>>())
    }
    let block = |sequence: u64| vec![0x60 + sequence as u8; 64 << 10];
    let extent = |cell: CellId, sequence| ExtentId { cell: cell.id, sequence };
    let vms = host_dir.join("vms.sock");
    let sync = |cell: CellId| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while let Err(err) = run(&ctl, &["sync", &cell.to_string()]) {
            assert!(err.contains("EBUSY") && std::time::Instant::now() < deadline, "{err}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };

    // 1. Create `closed_cell` and `parent_cell` while bucket is at storage 14 (layout 46).
    let closed_cell: CellId = run(&ctl, &["create", "16777216"]).unwrap().trim().parse().unwrap();
    let parent_cell: CellId = run(&ctl, &["create", "16777216"]).unwrap().trim().parse().unwrap();
    {
        let c = CellClient::connect_cell(&vms, closed_cell).unwrap();
        c.write(extent(closed_cell, 1), 0, &[VolatileSlice::from(&block(1)[..])]).unwrap();
        c.commit(Some(b"closed-1")).unwrap();
    }
    {
        let p = CellClient::connect_cell(&vms, parent_cell).unwrap();
        p.write(extent(parent_cell, 1), 0, &[VolatileSlice::from(&block(2)[..])]).unwrap();
        p.commit(Some(b"parent-1")).unwrap();
    }
    sync(closed_cell);
    sync(parent_cell);
    let version = run(&ctl, &["version", &parent_cell.to_string()]).unwrap().trim().to_owned();
    sync(parent_cell);
    drop(ctl);

    // 2. Ratchet the bucket to storage 15 and start an online daemon on the ratcheted bucket.
    // Fork `open_child` from layout-46 `parent_cell` and keep it open via `CellClient`.
    run(&offline, &["ratchet", &url]).unwrap();
    let host_dir2 = dir.path().join("host2");
    std::fs::create_dir(&host_dir2).unwrap();
    let ctl = Cladefsctl::through_daemon(&host_dir2, &env);
    let vms = host_dir2.join("vms.sock");
    let sync = |cell: CellId| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while let Err(err) = run(&ctl, &["sync", &cell.to_string()]) {
            assert!(err.contains("EBUSY") && std::time::Instant::now() < deadline, "{err}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    let open_child = run(&ctl, &["fork", &parent_cell.to_string(), &version]).unwrap();
    let open_child: CellId = open_child.split_whitespace().next().unwrap().parse().unwrap();
    let open_client = CellClient::connect_cell(&vms, open_child).unwrap();
    open_client.write(extent(open_child, 1), 0, &[VolatileSlice::from(&block(3)[..])]).unwrap();
    open_client.commit(Some(b"child-open")).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let rec = runtime.block_on(async {
            let bucket = ObjectBucket::from_url(&url).unwrap();
            bucket_cell::bucket::get(&bucket, &layout::head(open_child))
                .await
                .unwrap()
                .map(|obj| layout::Record::decode(open_child, &obj.bytes).unwrap())
        });
        if rec.is_some_and(|r| r.format == 47 && r.open_host.is_some()) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "open_child head never persisted at layout 47 with open_host"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    // 3. Run online `sweep-storage` while `open_child` is held open by the daemon:
    // must exit non-zero (`done: false`), skip `open_child` and its ancestor `parent_cell`,
    // and convert `closed_cell`.
    let (ok1, stdout1, stderr1) = offline.run_raw(&[
        Path::new("sweep-storage"),
        Path::new(&url),
        Path::new("--lease-wait"),
        Path::new("15"),
        Path::new("--ratchet-settle"),
        Path::new("0"),
        Path::new("--json"),
    ]);
    assert!(!ok1, "sweep-storage must exit non-zero while open cells are skipped: {stdout1}");
    assert!(stderr1.contains("skipped"), "{stderr1}");
    let report1: serde_json::Value = serde_json::from_str(&stdout1).unwrap();
    assert_eq!(report1["done"], false, "{report1}");
    let skipped: Vec<&str> = report1["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["key"].as_str().unwrap())
        .collect();
    assert!(skipped.contains(&layout::head(open_child).as_str()), "{report1}");
    assert!(skipped.contains(&layout::head(parent_cell).as_str()), "{report1}");

    // `open_child` stays completely healthy and accepts another commit while online sweep ran.
    open_client.write(extent(open_child, 2), 0, &[VolatileSlice::from(&block(4)[..])]).unwrap();
    open_client.commit(Some(b"child-after-sweep")).unwrap();
    drop(open_client);
    sync(open_child);

    // Wait for daemon's clean close to clear `open_host = None` on `open_child`.
    let close_deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let open_host = runtime.block_on(async {
            let bucket = ObjectBucket::from_url(&url).unwrap();
            bucket_cell::bucket::get(&bucket, &layout::head(open_child))
                .await
                .unwrap()
                .and_then(|obj| layout::Record::decode(open_child, &obj.bytes).unwrap().open_host)
        });
        if open_host.is_none() {
            break;
        }
        assert!(std::time::Instant::now() < close_deadline, "open_host not cleared on clean close");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    // 4. Re-run `sweep-storage`: now exits 0 with `done: true` and `storage_versions = [15]`.
    let out2 = run(
        &offline,
        &["sweep-storage", &url, "--lease-wait", "15", "--ratchet-settle", "0", "--json"],
    )
    .unwrap();
    let report2: serde_json::Value = serde_json::from_str(&out2).unwrap();
    assert_eq!(report2["done"], true, "{report2}");
    let meta = Metadata::decode(&std::fs::read(root.join(layout::METADATA)).unwrap()).unwrap();
    assert_eq!(meta.storage, CURRENT_STORAGE);
    assert_eq!(meta.storage_versions, [CURRENT_STORAGE].into());

    // 5. All data in `closed_cell`, `parent_cell`, and `open_child` reads back intact.
    let c = CellClient::connect_cell(&vms, open_child).unwrap();
    assert_eq!(c.root().unwrap(), b"child-after-sweep");
    for (ext, seq) in
        [(extent(parent_cell, 1), 2), (extent(open_child, 1), 3), (extent(open_child, 2), 4)]
    {
        let mut buf = vec![0u8; 64 << 10];
        c.read(ext, 0, &mut [VolatileSliceMut::from(&mut buf[..])]).unwrap();
        assert_eq!(buf, block(seq), "{ext:?} corrupted");
    }
}
