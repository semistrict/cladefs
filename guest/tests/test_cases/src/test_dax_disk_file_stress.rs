// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A stress test of the files of an ext4 on `/dev/vext0` (`F_DISK`, `-o dax`), every byte of which
//! it can tell, through crashes and cold restores from the bucket.
//!
//! It runs `cladefs_lisafs_guest`'s `file_stress`, which the unkernel guest runs too: directed cases
//! of `copy_file_range`, `fallocate`'s modes, `ftruncate`, files in many extents, `MAP_SHARED` stores
//! never `msync`ed and threads that read, store and copy at once, at the edges of pages, extents
//! and 2 MiB; then a random walk over a few files beside a model of them. Three phases:
//!
//! 1. **`write`**: makes the ext4 on a 1 GiB cell, runs the directed cases and the first round of
//!    the walk, each verified by the host's Untracked DAX Mutation Oracle (`VerifyDiskDax`), and
//!    syncs the cell to a bucket.
//! 2. **`reclaim_crash`**: restores the cell cold on a new `cladefsd` that reclaims private pages at
//!    once (`CLADEFS_DISK_PRIVATE_BYTES=0`) over a slow bucket (15 ms), checks what phase 1 left,
//!    runs the walk's second round, makes it all durable, starts threads that copy and overwrite
//!    files in the background, and `SIGKILL`s Firecracker in their midst, once the host has
//!    reclaimed pages (`cladefsd_disk_reclaimed_nodes_total`).
//! 3. **`verify`**: restores the cell cold on a third daemon, mounts it (which replays the
//!    journal), drops the caches, checks every byte of every file by `pread` and `MAP_SHARED`
//!    against the model replayed, has the host verify the disk once unmounted, and checks the
//!    ext4 (`e2fsck -f -n`).

use macros::{guest, host};

pub struct TestDaxDiskFileStress;

const MIB: u64 = 1 << 20;
const DISK_CAP: u64 = 1024 * MIB;
#[cfg(feature = "host")]
const WINDOW: u64 = DISK_CAP;
#[cfg(feature = "host")]
const VCPUS: u8 = 4;
#[cfg(feature = "host")]
const RAM_MIB: u32 = 1024;

const PHASE_ENV: &str = "CLADEFS_FILE_STRESS_PHASE";
const SEED_ENV: &str = "CLADEFS_FILE_STRESS_SEED";
const OPS_ENV: &str = "CLADEFS_FILE_STRESS_OPS";
const ORACLE_ENV: &str = "CLADEFS_FILE_STRESS_ORACLE";

#[cfg(feature = "host")]
const DEFAULT_SEED: u64 = 0x6669_6c65_7374_7273;
#[cfg(feature = "host")]
const DEFAULT_OPS: usize = 120;

const ORACLE_PORT: u32 = 5085;
const CRASH_PORT: u32 = 5086;

#[host]
mod host {
    use super::*;
    use crate::common::{
        ManagedDaemon, cladefs_guest_should_run, control, create_disk_cell, give_to_the_jail,
        guest_kernel_slowness, setup_rootfs, spawn_host_daemon, wait_closed,
    };
    use crate::dax_oracle::{BARRIER_TIMEOUT, bind_oracle_listener, wait_vm_with_oracle};
    use crate::vm::Vm;
    use crate::{ShouldRun, Test, TestOutcome, TestSetup};
    use anyhow::{Context, ensure};
    use cladefs::cladefsd::control::proto::{
        CellKind, CreateCellRequest, PlaceCellRequest, SyncCellRequest,
    };
    use std::ffi::{CString, OsStr};
    use std::io::{BufRead, BufReader, Write};
    use std::net::SocketAddr;
    use std::os::unix::net::UnixListener;
    use std::path::Path;
    use std::time::Duration;

    const CONTAINERFILE: &str = "\
FROM alpine:3.22
RUN apk add --no-cache e2fsprogs util-linux
";

    /// The disk nodes the daemon whose metrics are at `address` has reclaimed.
    fn reclaimed_nodes(address: SocketAddr) -> anyhow::Result<u64> {
        crate::measure::counter(address, "cladefsd_disk_reclaimed_nodes_total")
    }

    fn sync_cell(cladefsd: &Path, cell: cladefs::CellId) -> anyhow::Result<()> {
        control(cladefsd)?.call(async |client| {
            client.sync_cell(SyncCellRequest { tenant: cell.tenant, cell: cell.id }).await
        })?;
        Ok(())
    }

    fn place_cold_cell(cladefsd: &Path, cell: cladefs::CellId, token: u64) -> anyhow::Result<()> {
        let ctrl = control(cladefsd)?;
        ctrl.call(async |client| {
            client
                .create_cell(CreateCellRequest {
                    capacity: DISK_CAP,
                    tenant: cell.tenant,
                    cell: cell.id,
                    kind: CellKind::Disk.into(),
                    ..Default::default()
                })
                .await
        })
        .with_context(|| format!("create_cell {cell} for cold restore token={token}"))?;
        ctrl.call(async |client| {
            client
                .place_cell(PlaceCellRequest {
                    tenant: cell.tenant,
                    cell: cell.id,
                    token,
                    require_fsync: None,
                })
                .await
        })
        .with_context(|| format!("place_cell {cell} token={token}"))?;
        Ok(())
    }

    fn build_vm(
        phase: &str,
        seed: u64,
        ops: usize,
        use_oracle: bool,
        cell: cladefs::CellId,
        cladefsd: &Path,
    ) -> anyhow::Result<Vm> {
        let mut vm = Vm::new(VCPUS, RAM_MIB)?;
        vm.memory_backend(cladefsd);
        vm.guest_kernel()?;
        vm.cell_id_served("disk", cell, DISK_CAP, 0, cladefsd);
        vm.disk_window(WINDOW);
        vm.env(&CString::new(format!("{PHASE_ENV}={phase}"))?);
        vm.env(&CString::new(format!("{SEED_ENV}={seed}"))?);
        vm.env(&CString::new(format!("{OPS_ENV}={ops}"))?);
        vm.env(&CString::new(format!("{ORACLE_ENV}={}", u8::from(use_oracle)))?);
        vm.root_image(&format!("{phase}.rootfs.ext4"));
        Ok(vm)
    }

    fn run_phase_with_optional_oracle(
        test_setup: &TestSetup,
        root: &Path,
        phase: &str,
        seed: u64,
        ops: usize,
        cell: cladefs::CellId,
        cladefsd: &Path,
        min_barriers: usize,
    ) -> anyhow::Result<()> {
        let use_oracle = cfg!(target_os = "linux");
        let vm_name = format!("{phase}-vm");
        let mut vm = build_vm(phase, seed, ops, use_oracle, cell, cladefsd)?;
        if use_oracle {
            let (uds, listener) = bind_oracle_listener(&test_setup.test_case, phase, ORACLE_PORT)?;
            let sock_path = format!("{}_{ORACLE_PORT}", uds.display());
            give_to_the_jail(Path::new(&sock_path))?;
            vm.vsock(&uds);
            let fc =
                vm.spawn_api(root, &test_setup.test_case, &vm_name, &Vm::api_socket(&vm_name))?;
            wait_vm_with_oracle(
                fc,
                &uds,
                ORACLE_PORT,
                &listener,
                cladefsd,
                &[cell],
                phase,
                Duration::from_secs(180),
                BARRIER_TIMEOUT,
                min_barriers,
            )?;
        } else {
            let fc =
                vm.spawn_api(root, &test_setup.test_case, &vm_name, &Vm::api_socket(&vm_name))?;
            fc.wait_clean(phase)?;
        }
        Ok(())
    }

    impl TestDaxDiskFileStress {
        fn run(&self, test_setup: &TestSetup) -> anyhow::Result<()> {
            use std::os::unix::fs::PermissionsExt as _;

            let root = setup_rootfs(test_setup)?;
            let dir = &test_setup.tmp_dir;
            let seed: u64 = std::env::var(SEED_ENV)
                .ok()
                .filter(|s| !s.is_empty())
                .map(|s| {
                    s.strip_prefix("0x")
                        .map(|hex| u64::from_str_radix(hex, 16))
                        .unwrap_or_else(|| s.parse::<u64>())
                        .context("parsing CLADEFS_FILE_STRESS_SEED")
                })
                .transpose()?
                .unwrap_or(DEFAULT_SEED);
            let ops: usize = std::env::var(OPS_ENV)
                .ok()
                .filter(|s| !s.is_empty())
                .map(|s| s.parse::<usize>().context("parsing CLADEFS_FILE_STRESS_OPS"))
                .transpose()?
                .unwrap_or(DEFAULT_OPS);
            eprintln!("dax-disk-file-stress: seed={seed:#x} ops={ops}");

            let bucket_dir = dir.join("shared-bucket");
            std::fs::create_dir_all(&bucket_dir)?;
            let bucket_url = format!("file://{}/", bucket_dir.display());
            let sockets = tempfile::Builder::new().prefix("cladefs-file-stress").tempdir()?;
            std::fs::set_permissions(sockets.path(), std::fs::Permissions::from_mode(0o755))?;

            // --- Phase 1: the directed cases, the first round and VerifyDiskDax ---
            let write_roots = dir.join("write-cells");
            std::fs::create_dir_all(&write_roots)?;
            let write_sock = sockets.path().join("write-daemon.sock");
            let write_daemon = ManagedDaemon::new(
                test_setup,
                spawn_host_daemon(
                    test_setup,
                    &write_sock,
                    "write-daemon",
                    &[
                        ("CLADEFSD_BUCKET", OsStr::new(&bucket_url)),
                        ("CLADEFSD_TOKEN", OsStr::new("1")),
                        ("CLADEFSD_ROOTS", write_roots.as_os_str()),
                    ],
                    2 << 30,
                )?,
            );
            let cell = create_disk_cell(&write_sock, DISK_CAP)?;
            run_phase_with_optional_oracle(
                test_setup,
                &root,
                "write",
                seed,
                ops,
                cell,
                &write_sock,
                2,
            )?;
            wait_closed(&write_sock, cell)?;
            sync_cell(&write_sock, cell).context("syncing phase 1's cell to bucket")?;
            write_daemon.stop();

            // --- Phase 2: Cold-restore + eager reclaim (0) + Round 2 + SIGKILL crash ---
            let crash_roots = dir.join("crash-cells");
            std::fs::create_dir_all(&crash_roots)?;
            let crash_sock = sockets.path().join("crash-daemon.sock");
            let crash_metrics_addr = crate::measure::metrics_address()?;
            let crash_metrics_str = crash_metrics_addr.to_string();
            let crash_daemon = ManagedDaemon::new(
                test_setup,
                spawn_host_daemon(
                    test_setup,
                    &crash_sock,
                    "crash-daemon",
                    &[
                        ("CLADEFSD_BUCKET", OsStr::new(&bucket_url)),
                        ("CLADEFSD_TOKEN", OsStr::new("2")),
                        ("CLADEFSD_ROOTS", crash_roots.as_os_str()),
                        ("CLADEFS_BUCKET_LATENCY_MS", OsStr::new("15")),
                        ("CLADEFS_DISK_PRIVATE_BYTES", OsStr::new("0")),
                        ("CLADEFSD_METRICS", OsStr::new(&crash_metrics_str)),
                    ],
                    2 << 30,
                )?,
            );
            place_cold_cell(&crash_sock, cell, 2)?;

            let uds_crash = Vm::own_socket("file-stress.vsock");
            let listen_path = format!("{}_{CRASH_PORT}", uds_crash.display());
            let _ = std::fs::remove_file(&listen_path);
            let listener = UnixListener::bind(&listen_path)
                .with_context(|| format!("binding {listen_path}"))?;
            give_to_the_jail(Path::new(&listen_path))?;

            let mut crash_vm = build_vm("reclaim_crash", seed, ops, false, cell, &crash_sock)?;
            crash_vm.vsock(&uds_crash);
            let mut crash_fc = crash_vm.spawn_api(
                &root,
                &test_setup.test_case,
                "crash-vm",
                &Vm::api_socket("crash-vm"),
            )?;
            let stream = crash_fc.accept_within(&listener, Some(Duration::from_secs(300)))?;
            let mut writer = stream.try_clone()?;
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line)?;
            ensure!(
                line.trim() == "ready-for-sigkill",
                "reclaim_crash guest sent unexpected vsock line {line:?}"
            );

            let crash_reclaimed = reclaimed_nodes(crash_metrics_addr)?;
            eprintln!("dax-disk-file-stress: reclaim_crash reclaimed_nodes={crash_reclaimed}");
            #[cfg(target_os = "linux")]
            ensure!(
                crash_reclaimed > 0,
                "Phase 2 (eager reclaim during the stress) reclaimed 0 F_DISK nodes"
            );

            // Confirm the guest and its background churn workers are still healthy right
            // up to SIGKILL (after the metrics scrape), so an early worker failure or guest exit
            // can never hide behind SIGKILL.
            writeln!(writer, "ping")?;
            writer.flush()?;
            line.clear();
            reader.read_line(&mut line)?;
            ensure!(
                line.trim() == "alive",
                "reclaim_crash guest failed final pre-SIGKILL health check: {line:?}"
            );
            drop(reader);
            drop(writer);

            // Hard crash (SIGKILL) while the background threads are writing,
            // and verify Firecracker actually died from SIGKILL.
            let crash_console = crash_fc.kill_expect_sigkill()?;
            let _ = std::fs::remove_file(&listen_path);
            crate::vm::split_console(std::fs::File::open(&crash_console)?)?;
            crate::vm::verify_crash_console("reclaim_crash", &crash_console)?;
            wait_closed(&crash_sock, cell)?;
            sync_cell(&crash_sock, cell).context("syncing the killed VM's cell to bucket")?;
            crash_daemon.stop();

            // --- Phase 3: cold restore, journal replay, every byte, e2fsck ---
            let verify_roots = dir.join("verify-cells");
            std::fs::create_dir_all(&verify_roots)?;
            let verify_sock = sockets.path().join("verify-daemon.sock");
            let verify_daemon = ManagedDaemon::new(
                test_setup,
                spawn_host_daemon(
                    test_setup,
                    &verify_sock,
                    "verify-daemon",
                    &[
                        ("CLADEFSD_BUCKET", OsStr::new(&bucket_url)),
                        ("CLADEFSD_TOKEN", OsStr::new("3")),
                        ("CLADEFSD_ROOTS", verify_roots.as_os_str()),
                    ],
                    2 << 30,
                )?,
            );
            place_cold_cell(&verify_sock, cell, 3)?;
            run_phase_with_optional_oracle(
                test_setup,
                &root,
                "verify",
                seed,
                ops,
                cell,
                &verify_sock,
                1,
            )?;
            verify_daemon.stop();

            println!("OK dax-disk-file-stress");
            Ok(())
        }
    }

    impl Test for TestDaxDiskFileStress {
        fn should_run(&self) -> ShouldRun {
            cladefs_guest_should_run()
        }

        fn rootfs_image(&self) -> Option<crate::rootfs::Image> {
            Some(crate::rootfs::Image::new(CONTAINERFILE))
        }

        fn timeout_secs(&self) -> u64 {
            (360.0 * guest_kernel_slowness().unwrap_or(1.0)) as u64
        }

        fn start_vm(self: Box<Self>, test_setup: TestSetup) -> anyhow::Result<()> {
            self.run(&test_setup)
        }

        fn check(self: Box<Self>, stdout: Vec<u8>, _test_setup: TestSetup) -> TestOutcome {
            let output = String::from_utf8_lossy(&stdout);
            if output.contains("OK dax-disk-file-stress") {
                TestOutcome::Pass
            } else {
                TestOutcome::Fail(format!("missing OK dax-disk-file-stress\n{output}"))
            }
        }
    }
}

#[guest]
mod guest {
    use super::*;
    use crate::Test;
    use crate::crash_harness::guest::{MNT, fsck, mkfs, mount_dax, umount, wait_for_disk};
    use crate::guest_dax::{DaxOracleClient, try_vsock_connect};
    use nix::libc;
    use std::fs::{self, File, OpenOptions};
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::fs::FileExt as _;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    // The unkernel guest's half of it, and what its host side reads back, are dead code here.
    #[allow(
        dead_code,
        reason = "included file_stress module carries unkernel helpers unused on guest side"
    )]
    mod file_stress {
        use nix::libc;
        include!("../../../../crates/cladefs_lisafs_guest/src/file_stress.rs");
    }

    use file_stress::{FileModel, StressConfig, StressReport, run_directed, verify_directed};

    const WORK_DIR: &str = "/mnt/disk/stress";
    const BG_DIR: &str = "/mnt/disk/bg";

    /// Unmounts the disk, once the host's oracle, if any, has verified it.
    fn settle_and_verify(oracle: &mut Option<DaxOracleClient>, label: &str) {
        match oracle {
            Some(client) => client.verify_settled(label, &[MNT]),
            None => {
                // SAFETY: plain sync(2).
                unsafe { libc::sync() };
                umount();
            }
        }
    }

    /// Threads that make, copy and overwrite files until the VM is killed.
    struct Churn {
        iters: Vec<Arc<AtomicUsize>>,
        failed: Arc<Mutex<Option<String>>>,
    }

    impl Churn {
        fn spawn() -> Self {
            fs::create_dir_all(BG_DIR).unwrap();
            let failed = Arc::new(Mutex::new(None));
            let iters = (0..2)
                .map(|worker| {
                    let iters = Arc::new(AtomicUsize::new(0));
                    let (counted, failed) = (Arc::clone(&iters), Arc::clone(&failed));
                    std::thread::spawn(move || {
                        loop {
                            let iter = counted.load(Ordering::Relaxed);
                            if let Err(err) = churn(worker, iter) {
                                let said = format!("worker {worker} iteration {iter}: {err}");
                                failed.lock().unwrap().get_or_insert(said);
                                return;
                            }
                            counted.fetch_add(1, Ordering::Release);
                        }
                    });
                    iters
                })
                .collect();
            Self { iters, failed }
        }

        fn failure(&self) -> Option<String> {
            self.failed.lock().unwrap().clone()
        }

        fn check(&self) {
            if let Some(err) = self.failure() {
                panic!("the background churn failed: {err}");
            }
        }

        /// Waits until each thread has done `iterations`.
        fn wait_for(&self, iterations: usize) {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                self.check();
                let done: Vec<usize> =
                    self.iters.iter().map(|iters| iters.load(Ordering::Acquire)).collect();
                if done.iter().all(|&done| done >= iterations) {
                    return;
                }
                assert!(Instant::now() < deadline, "the background churn is slow: {done:?}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    /// One iteration of a [`Churn`] thread: a file of 4 MiB made anew, copied over another, and the
    /// copy overwritten in part and flushed.
    fn churn(worker: usize, iter: usize) -> std::io::Result<()> {
        const LEN: usize = 4 << 20;
        let create = |name: &str| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(format!("{BG_DIR}/{name}_{worker}.bin"))
        };
        let byte = (iter as u8).wrapping_mul(29).wrapping_add(worker as u8) | 1;
        let mut src = create("src")?;
        src.write_all(&vec![byte; LEN])?;
        // The standard library copies a file to a file with copy_file_range(2).
        let mut dst = create("dst")?;
        let copied =
            std::io::copy(&mut File::open(format!("{BG_DIR}/src_{worker}.bin"))?, &mut dst)?;
        assert_eq!(copied, LEN as u64, "a short copy");
        dst.write_all_at(&[!byte; 64 << 10], (iter % 32) as u64 * 4096)?;
        dst.sync_data()
    }

    /// Tells the host that the churn runs, answers its last check of it, and waits to be killed.
    fn await_sigkill(churn: &Churn) -> ! {
        let mut conn =
            crate::reconnect::exchange(|| try_vsock_connect(CRASH_PORT), |f| f.try_clone())
                .expect("connecting to host crash vsock");
        let mut lines = BufReader::new(conn.try_clone().unwrap());
        writeln!(conn, "ready-for-sigkill").unwrap();
        let mut ping = String::new();
        lines.read_line(&mut ping).expect("reading the host's ping");
        assert_eq!(ping.trim(), "ping", "unexpected host handshake line: {ping:?}");
        if let Some(err) = churn.failure() {
            // The host fails on this line, which names the error; the panic is this VM's end.
            writeln!(conn, "err: {err}").unwrap();
            panic!("the background churn failed before the SIGKILL: {err}");
        }
        writeln!(conn, "alive").unwrap();
        loop {
            churn.check();
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    impl Test for TestDaxDiskFileStress {
        fn in_guest(self: Box<Self>) {
            wait_for_disk(DISK_CAP);
            let phase = std::env::var(PHASE_ENV).unwrap();
            let seed: u64 = std::env::var(SEED_ENV).unwrap().parse().unwrap();
            let ops: usize = std::env::var(OPS_ENV).unwrap().parse().unwrap();
            let use_oracle = std::env::var(ORACLE_ENV).as_deref() == Ok("1");
            let connect = || use_oracle.then(|| DaxOracleClient::connect(ORACLE_PORT));
            let (first, second) = ((seed, ops), (seed.wrapping_add(1), (ops / 2).max(48)));

            let cfg = StressConfig::firecracker(seed, ops);
            let work = Path::new(WORK_DIR);
            let mut report = StressReport::default();

            match phase.as_str() {
                "write" => {
                    let mut oracle = connect();
                    mkfs();
                    mount_dax();
                    fs::create_dir_all(work).unwrap();
                    run_directed(work, &cfg, &mut report).expect("the directed cases");
                    eprintln!("dax-disk-file-stress: the directed cases passed: {report:?}");
                    settle_and_verify(&mut oracle, "file-stress-directed");

                    mount_dax();
                    FileModel::new(cfg)
                        .run_round(work, first.0, first.1, true, &mut report)
                        .expect("the first round");
                    eprintln!("dax-disk-file-stress: the first round passed: {report:?}");
                    settle_and_verify(&mut oracle, "file-stress-round-1");
                    if let Some(client) = oracle {
                        client.finish();
                    }
                }
                "reclaim_crash" => {
                    mount_dax();
                    verify_directed(work, &cfg).expect("the directed files, restored cold");
                    let mut model = FileModel::replay_rounds(cfg, &[first]);
                    model.verify_on_disk(work).expect("the first round's files, restored cold");
                    model
                        .run_round(work, second.0, second.1, false, &mut report)
                        .expect("the second round");
                    eprintln!("dax-disk-file-stress: the second round passed: {report:?}");

                    // What the verify phase checks is durable before the churn, and the kill.
                    File::open(work).unwrap().sync_all().unwrap();
                    // SAFETY: plain sync(2).
                    unsafe { libc::sync() };
                    let churn = Churn::spawn();
                    churn.wait_for(2);
                    await_sigkill(&churn);
                }
                "verify" => {
                    let mut oracle = connect();
                    mount_dax();
                    fs::write("/proc/sys/vm/drop_caches", "3").unwrap();
                    verify_directed(work, &cfg).expect("the directed files, after the kill");
                    FileModel::replay_rounds(cfg, &[first, second])
                        .verify_on_disk(work)
                        .expect("both rounds' files, after the kill");
                    settle_and_verify(&mut oracle, "file-stress-verify");
                    fsck();
                    if let Some(client) = oracle {
                        client.finish();
                    }
                }
                other => panic!("unexpected {PHASE_ENV} {other:?}"),
            }
        }
    }
}
