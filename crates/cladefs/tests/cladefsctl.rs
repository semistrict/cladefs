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

    /// Runs cladefsctl with `args`: what it prints, or, if it fails, what it says.
    fn run(&self, args: &[&Path]) -> Result<String, String> {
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
        match output.status.success() {
            true => Ok(String::from_utf8(output.stdout).unwrap()),
            false => Err(String::from_utf8_lossy(&output.stderr).into_owned()),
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
    let child = command.spawn().unwrap();
    let child = SpawnedDaemon::new(child);
    common::process::wait_for_sockets(&[&control, &dir.join("vms.sock")], |socket| {
        format!("the daemon never served at {}", socket.display())
    });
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
    let inc = bucket_cell::layout::new_wal_uuid_v7();
    let id = bucket_cell::layout::format_wal_uuid(inc);
    ctl.run(&[
        Path::new("declare-wal-lost"),
        Path::new(&url),
        Path::new(&id),
        Path::new("double node loss"),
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

/// A bucket an older build wrote to opens with a warning, once an operator ratcheted it: new cells
/// work end-to-end, opening an older-format cell fails with `ENOTSUP` naming its format, and the
/// collector leaves old objects untouched.
#[test]
fn older_build_bucket_boots_serves_new_cells_and_refuses_old_cell() {
    use bucket_cell::identity::{Details, Entry, Identity, ROOT, Registry};
    use bucket_cell::metadata::Metadata;
    use bucket_cell::object_bucket::ObjectBucket;
    use bucket_cell::{collector::Collector, layout, samples};
    use cladefs::{CellClient, CellId, ExtentId, VolatileSlice, VolatileSliceMut};
    use formats::gates::{CURRENT_STORAGE, OLDEST_STORAGE};
    use std::collections::BTreeSet;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("bucket");
    std::fs::create_dir_all(&root).unwrap();
    let url = format!("file://{}/", root.display());

    let old_storage = OLDEST_STORAGE - 1;
    let old_format = layout::FORMAT.oldest - 1;
    let bucket_id = 0x0102_0304_0506_0708_u64;

    // 1. Hand-craft a bucket from an older build: metadata.json with [12], identity + registry at
    //    format 44, and an old cell's head (format 44) plus a segment object.
    let old_meta = Metadata::at(old_storage).encode().unwrap();
    std::fs::write(root.join(layout::METADATA), old_meta).unwrap();

    let identity = Identity { format: old_format, number: ROOT, id: bucket_id };
    let registry = Registry {
        format: old_format,
        version: 1,
        buckets: vec![Entry { number: ROOT, id: bucket_id, details: Details::default() }],
    };
    std::fs::write(root.join(layout::IDENTITY), layout::encode(&identity)).unwrap();
    std::fs::write(root.join(layout::BUCKETS), layout::encode(&registry)).unwrap();

    let old_cell = CellId { tenant: 0, id: (u64::from(ROOT) << 48) | 0xcafe_0007 };
    let mut old_head = samples::objects()
        .into_iter()
        .find_map(|sample| (sample.kind == samples::Object::Record).then_some(sample.bytes))
        .expect("Record sample");
    old_head[..4].copy_from_slice(&old_format.to_le_bytes());

    let old_head_path = root.join(layout::head(old_cell));
    std::fs::create_dir_all(old_head_path.parent().unwrap()).unwrap();
    std::fs::write(&old_head_path, &old_head).unwrap();

    let old_seg_path = root.join(layout::segment(old_cell, 0, 4));
    std::fs::create_dir_all(old_seg_path.parent().unwrap()).unwrap();
    std::fs::write(&old_seg_path, b"old-segment-bytes").unwrap();

    // 2. Ratchet it, and boot a real daemon against it.
    let operator = Cladefsctl { daemon: None, env: Vec::new() };
    assert_eq!(
        operator.run(&[Path::new("ratchet"), Path::new(&url)]).unwrap(),
        format!("storage_from {old_storage}\nstorage {CURRENT_STORAGE}\n")
    );
    let ctl = Cladefsctl::through_daemon(dir.path(), &[("CLADEFSD_BUCKET", url.as_str())]);
    let vms = dir.path().join("vms.sock");

    // 3. Create a new cell, write an extent and commit, then reconnect and read it back.
    let created = ctl.run(&[Path::new("create"), Path::new("16777216")]).unwrap();
    let new_cell: CellId = created.trim().parse().unwrap();
    let payload = vec![0x5a_u8; 4096];
    let extent = ExtentId { cell: new_cell.id, sequence: 1 };
    let open = CellClient::connect_cell(&vms, new_cell).unwrap();
    open.write(extent, 0, &[VolatileSlice::from(&payload[..])]).unwrap();
    open.commit(Some(b"fresh")).unwrap();
    drop(open);

    let again = {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match CellClient::connect_cell(&vms, new_cell) {
                Ok(client) => break client,
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(err) => panic!("reconnecting to new cell {new_cell}: {err}"),
            }
        }
    };
    assert_eq!(again.root().unwrap(), b"fresh");
    let mut read_back = vec![0u8; payload.len()];
    again.read(extent, 0, &mut [VolatileSliceMut::from(&mut read_back[..])]).unwrap();
    assert_eq!(read_back, payload);
    drop(again);
    let sync_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while let Err(err) = ctl.run(&[Path::new("sync"), Path::new(created.trim())]) {
        assert!(
            err.contains("EBUSY") && std::time::Instant::now() < sync_deadline,
            "sync new cell failed: {err}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    // 4. Opening the old cell from the bucket fails with ENOTSUP naming its format version.
    let old_cell_str = old_cell.to_string();
    let err = ctl
        .run(&[Path::new("take"), Path::new("16777216"), Path::new(&old_cell_str), Path::new("2")])
        .expect_err("taking an older-format cell must fail");
    assert!(err.contains("ENOTSUP"), "expected ENOTSUP, got: {err}");
    assert!(
        err.contains(&format!("bucket layout version {old_format}")),
        "expected refusal naming bucket layout version {old_format}, got: {err}"
    );

    // 5. Running the collector reports the unreadable cell's format error and deletes none of its
    //    objects.
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let bucket = ObjectBucket::from_url(&url).unwrap();
        let res = Collector::new().collect(&bucket, 99).await;
        assert!(
            matches!(
                res,
                Err(bucket_cell::Error::Format { cell, format })
                    if cell == old_cell && format == old_format
            ),
            "collector must report Format error for old cell without deleting it: {res:?}"
        );
    });
    assert!(old_head_path.exists(), "collector must not delete old cell head");
    assert!(old_seg_path.exists(), "collector must not delete old cell segment");

    // 6. The bucket is at this build's storage version, and `metadata.json` still says that it may
    //    hold objects of the old one's. So does `cladefsctl formats`.
    let raw_meta = std::fs::read(root.join(layout::METADATA)).unwrap();
    let meta = Metadata::decode(&raw_meta).unwrap();
    assert_eq!(meta.storage, CURRENT_STORAGE);
    assert_eq!(meta.storage_versions, BTreeSet::from([old_storage, CURRENT_STORAGE]));
    let shown = ctl.run(&[Path::new("formats"), Path::new(&url)]).unwrap();
    assert!(
        shown.starts_with(&format!(
            "storage {CURRENT_STORAGE}\nstorage_versions {old_storage} {CURRENT_STORAGE}\n"
        )),
        "{shown}"
    );
}

/// `[bucket] ratchet = "manual"`, the default: a daemon refuses to boot on a bucket an older build
/// left, naming what an operator is to run; `cladefsctl ratchet` never lowers a bucket, nor raises
/// it past this build's own storage version.
#[test]
fn a_daemon_leaves_the_ratchet_to_an_operator() {
    use bucket_cell::metadata::Metadata;
    use formats::gates::{CURRENT_STORAGE, OLDEST_WRITABLE_STORAGE};

    let dir = tempfile::tempdir().unwrap();
    let (disk, root) = (dir.path().join("disk"), dir.path().join("bucket"));
    std::fs::create_dir(&disk).unwrap();
    std::fs::create_dir(&root).unwrap();
    let url = format!("file://{}/", root.display());
    let (mut config, _) = build_daemon_config(dir.path(), &disk, &[]);
    config.bucket.url = Some(url.clone());
    let config = common::write_config(&dir.path().join("cladefs.toml"), &config);
    let master = "ab".repeat(32);
    let ctl = Cladefsctl { daemon: None, env: vec![("CLADEFS_MASTER_KEY", master.clone())] };
    let run = |args: &[&str]| ctl.run(&args.iter().map(Path::new).collect::<Vec<_>>());

    run(&["format-bucket", &url]).unwrap();
    let older = OLDEST_WRITABLE_STORAGE - 1;
    let left = Metadata::at(older).encode().unwrap();
    std::fs::write(root.join(bucket_cell::layout::METADATA), left).unwrap();

    let refused = boot_refusal(dir.path(), &config, &master);
    assert!(refused.contains("cladefsctl ratchet"), "{refused}");
    let shown = run(&["formats", &url]).unwrap();
    assert!(shown.starts_with(&format!("storage {older}\nstorage_versions {older}\n")), "{shown}");
    for wrong in [older - 1, older, CURRENT_STORAGE + 1] {
        let refused = run(&["ratchet", &url, "--storage", &wrong.to_string()]);
        assert!(refused.is_err(), "ratcheted to {wrong}: {refused:?}");
    }
    let ratcheted = format!("storage_from {older}\nstorage {CURRENT_STORAGE}\n");
    assert_eq!(run(&["ratchet", &url]).unwrap(), ratcheted);
    let again = format!("storage_from {CURRENT_STORAGE}\nstorage {CURRENT_STORAGE}\n");
    assert_eq!(run(&["ratchet", &url]).unwrap(), again);
    let shown = run(&["formats", &url]).unwrap();
    let raised = format!("storage {CURRENT_STORAGE}\nstorage_versions {older} {CURRENT_STORAGE}\n");
    assert!(shown.starts_with(&raised), "{shown}");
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
