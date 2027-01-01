// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! End-of-branch cluster and host invariant auditor for Falsim deterministic exploration
//! (board 15732).
//!
//! Two subcommands:
//! - `host`: runs locally inside a host VM (`host-a` / `host-b`) after the workload finishes:
//!   1. Scans `/tmp/logs/cladefsd.log` for panics, BUGGIFY violations, assertion failures, and
//!      fatal signals.
//!   2. Checks `/proc/<pid>/fd` against `--max-fds` for file-descriptor leaks.
//!   3. When `--check-drain-ms > 0`, sends `SIGTERM` to `cladefsd` and verifies it exits cleanly
//!      within the deadline (catching shutdown/drain wedges).
//!   4. Walks `--data-root` (`/data/cells`, `/data/jbod0`, `/data/jbod1`, `/data/ephemeral`) for
//!      post-drain on-disk metadata contradictions and re-scans `/tmp/logs/cladefsd.log` to catch
//!      any drop-time panics (such as `OpenCell::drop`).
//! - `cluster`: runs on `driver` after the workload finishes:
//!   1. Reads `--model` JSON (if present) and fetches live bucket keys from `--s3` via
//!      `GET /_audit/keys?bucket=<bucket>` (falling back to unsigned S3 ListObjectsV2
//!      `GET /<bucket>?list-type=2` XML parsing on 404). Verifies every live, non-ephemeral cell
//!      with `expected_min_commits > 0` still has its `head` and objects in S3.
//!   2. Invokes `cladefs-cluster-audit host` on each host in `--hosts` over `chaos-agent`'s TCP
//!      `EXEC` protocol and propagates any host failure immediately via `always_fail`.
//!   3. Emits `bucket_cell::buggify::probe("cluster_audit_passed")` on clean pass.

#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(all(target_os = "linux", not(madsim)))]
mod imp {
    use anyhow::{Context, Result, anyhow, bail};
    use cladefs_core::cell_dir;
    use falsim_harness::cluster_audit::{one_line, parse_http_endpoint};
    use serde_json::Value;
    use std::fs;
    use std::net::TcpStream;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    const DEFAULT_DATA_ROOT: &str = "/data";
    const DEFAULT_PID_FILE: &str = "/run/cladefsd/cladefsd.pid";
    const DEFAULT_LOG_FILE: &str = "/tmp/logs/cladefsd.log";
    const DEFAULT_MAX_FDS: usize = 256;
    const DEFAULT_S3_URL: &str = "http://10.0.0.1:9000";
    const DEFAULT_BUCKET: &str = "cladefs";
    const DEFAULT_CLUSTER_DRAIN_MS: u64 = 3000;
    const EPHEMERAL_HOST_HEADER: &str = "cladefs ephemeral host ";
    const MAX_WALK_DEPTH: usize = 8;

    fn usage() -> &'static str {
        "usage:\n  \
         cladefs-cluster-audit host [--data-root /data] [--pid-file /run/cladefsd/cladefsd.pid] \
         [--log-file /tmp/logs/cladefsd.log] [--max-fds 256] [--check-drain-ms 0] \
         [--s3 http://10.0.0.1:9000]\n  \
         cladefs-cluster-audit cluster [--s3 http://10.0.0.1:9000] [--bucket cladefs] \
         [--model /tmp/chaos-model.json] [--hosts 10.0.0.2:9100,10.0.0.3:9100] \
         [--check-drain-ms 3000] [--max-fds 256] [--data-root /data] \
         [--pid-file /run/cladefsd/cladefsd.pid]"
    }

    fn audit_fail(id: &str, tag: &str, msg: &str) -> ! {
        bucket_cell::buggify::falsim_device::always_fail(id, msg);
        eprintln!("{tag} {msg}");
        std::process::exit(1);
    }

    fn next_flag_value<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str> {
        *i += 1;
        args.get(*i).map(String::as_str).ok_or_else(|| anyhow!("missing value for {flag}"))
    }

    // -------------------------------------------------------------------------
    // `host` subcommand
    // -------------------------------------------------------------------------

    struct HostArgs {
        data_root: PathBuf,
        pid_file: PathBuf,
        log_file: PathBuf,
        max_fds: usize,
        check_drain_ms: u64,
        s3: Option<String>,
    }

    fn parse_host_args(args: &[String]) -> Result<HostArgs> {
        let mut out = HostArgs {
            data_root: PathBuf::from(DEFAULT_DATA_ROOT),
            pid_file: PathBuf::from(DEFAULT_PID_FILE),
            log_file: PathBuf::from(DEFAULT_LOG_FILE),
            max_fds: DEFAULT_MAX_FDS,
            check_drain_ms: 0,
            s3: None,
        };
        let mut i = 0usize;
        while i < args.len() {
            let arg = args[i].as_str();
            if let Some(val) = arg.strip_prefix("--data-root=") {
                out.data_root = PathBuf::from(val);
            } else if arg == "--data-root" {
                out.data_root = PathBuf::from(next_flag_value(args, &mut i, arg)?);
            } else if let Some(val) = arg.strip_prefix("--pid-file=") {
                out.pid_file = PathBuf::from(val);
            } else if arg == "--pid-file" {
                out.pid_file = PathBuf::from(next_flag_value(args, &mut i, arg)?);
            } else if let Some(val) = arg.strip_prefix("--log-file=") {
                out.log_file = PathBuf::from(val);
            } else if arg == "--log-file" {
                out.log_file = PathBuf::from(next_flag_value(args, &mut i, arg)?);
            } else if let Some(val) = arg.strip_prefix("--max-fds=") {
                out.max_fds = val.parse().with_context(|| format!("invalid --max-fds {val:?}"))?;
            } else if arg == "--max-fds" {
                let val = next_flag_value(args, &mut i, arg)?;
                out.max_fds = val.parse().with_context(|| format!("invalid --max-fds {val:?}"))?;
            } else if let Some(val) = arg.strip_prefix("--check-drain-ms=") {
                out.check_drain_ms =
                    val.parse().with_context(|| format!("invalid --check-drain-ms {val:?}"))?;
            } else if arg == "--check-drain-ms" {
                let val = next_flag_value(args, &mut i, arg)?;
                out.check_drain_ms =
                    val.parse().with_context(|| format!("invalid --check-drain-ms {val:?}"))?;
            } else if let Some(val) = arg.strip_prefix("--s3=") {
                out.s3 = Some(val.to_owned());
            } else if arg == "--s3" {
                out.s3 = Some(next_flag_value(args, &mut i, arg)?.to_owned());
            } else if arg == "-h" || arg == "--help" {
                println!("{}", usage());
                std::process::exit(0);
            } else {
                bail!("unknown host flag {arg:?}\n{}", usage());
            }
            i += 1;
        }
        Ok(out)
    }

    /// The first line of the daemon's log at `log_path` that says it panicked or found
    /// corruption; none if no line does, or if there is no log and `ran`, whether a daemon ran
    /// here by its pid file, says none did. A log unreadable, or missing for a daemon that ran,
    /// fails the audit.
    fn find_panic_line(log_path: &Path, ran: bool) -> Option<String> {
        let bytes = match fs::read(log_path) {
            Ok(bytes) => bytes,
            // No log and no daemon ran here: none logged a panic.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && !ran => return None,
            Err(err) => audit_fail(
                "cladefsd_log_unreadable",
                "DAEMON_LOG_UNREADABLE",
                &format!("log={} err={err}", log_path.display()),
            ),
        };
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            if line.contains("panicked at")
                || line.contains("BUGGIFY VIOLATION")
                || line.contains("assertion failed")
                || line.contains("assertion `")
                || line.contains("SIGSEGV")
                || line.contains("SIGABRT")
                || line.contains("fatal runtime error")
                || line.contains("placed in another tenant's arena")
                || line.contains("an object's part, by its tag")
                || line.contains("an object's part, by its CRC")
                || line.contains("an object's part, by zstd")
                || line.contains("an object's part, cut short")
                || line.contains("an object's trailer, by its magic")
                || line.contains("has invalid frame trailer")
                || line.contains("checksum mismatch")
                || line.contains("MAC mismatch")
                || line.contains("fatal error persisting a VM's memory")
            {
                return Some(line.to_owned());
            }
        }
        None
    }

    fn check_daemon_log(log_path: &Path, phase: &str, ran: bool) {
        if let Some(line) = find_panic_line(log_path, ran) {
            audit_fail(
                "cladefsd_panic",
                "DAEMON_PANIC_CORRUPT",
                &format!("phase={phase} log={} line={}", log_path.display(), one_line(&line)),
            );
        }
    }

    fn read_pid_with_grace(pid_file: &Path, grace: Duration) -> Option<i32> {
        let deadline = Instant::now() + grace;
        loop {
            if let Ok(raw) = fs::read_to_string(pid_file)
                && let Ok(pid) = raw.trim().parse::<i32>()
                && pid > 0
            {
                return Some(pid);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Returns true while `/proc/<pid>` exists and is not in Zombie (`Z`) or Dead (`X`) state.
    fn proc_is_alive(pid: i32) -> bool {
        let stat_path = format!("/proc/{pid}/stat");
        let Ok(stat) = fs::read_to_string(&stat_path) else {
            return false;
        };
        // In `/proc/<pid>/stat`, field 2 (`comm`) is enclosed in `(...)` and may contain spaces
        // or parentheses; the process state char immediately follows the last `')'`.
        let Some((_, rest)) = stat.rsplit_once(')') else {
            return true;
        };
        let state = rest.trim_start().chars().next();
        !matches!(state, Some('Z' | 'X' | 'x'))
    }

    /// Returns whether `/proc/<pid>/status` shows `SIGTERM` (signal 15, bit 14) blocked in
    /// `SigBlk`, or `None` if the status file cannot be read.
    fn proc_blocks_sigterm(pid: i32) -> Option<bool> {
        // Unreadable (the process gone, or procfs failing): none; the caller decides.
        let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        for line in status.lines() {
            if let Some(hex) = line.strip_prefix("SigBlk:") {
                // Not hex: none, as for an unreadable status; the caller decides.
                let mask = u64::from_str_radix(hex.trim(), 16).ok()?;
                return Some((mask & (1u64 << (libc::SIGTERM - 1))) != 0);
            }
        }
        None
    }

    fn count_open_fds(pid: i32) -> Result<Option<usize>> {
        let fd_dir = format!("/proc/{pid}/fd");
        match fs::read_dir(&fd_dir) {
            Ok(entries) => {
                let mut count = 0usize;
                for entry in entries {
                    if entry.is_ok() {
                        count += 1;
                    }
                }
                Ok(Some(count))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).with_context(|| format!("reading {fd_dir}")),
        }
    }

    #[derive(Default)]
    struct HygieneStats {
        cells_scanned: usize,
        ephemeral_files: usize,
        unmade: usize,
        promoting: usize,
        offered: usize,
        staged: usize,
        store_deleted: usize,
    }

    fn audit_cell_dir(dir: &Path, stats: &mut HygieneStats) {
        let has_store = dir.join(local_cell::DESCRIPTION).is_file();
        let has_store_deleted = dir.join("store.deleted").is_file();
        let has_unmade = dir.join("unmade").exists();
        let has_promoting = dir.join(local_cell::PROMOTING_MARKER).exists();
        let has_offered = dir.join(cell_dir::OFFERED).exists();
        let has_staged = dir.join(cell_dir::STAGED).exists();

        if !(has_store
            || has_store_deleted
            || has_unmade
            || has_promoting
            || has_offered
            || has_staged)
        {
            return;
        }

        stats.cells_scanned += 1;
        if has_unmade {
            stats.unmade += 1;
        }
        if has_promoting {
            stats.promoting += 1;
        }
        if has_offered {
            stats.offered += 1;
        }
        if has_staged {
            stats.staged += 1;
        }
        if has_store_deleted {
            stats.store_deleted += 1;
        }

        // Invariant 1: `commit_delete_host` atomically renames `store` -> `store.deleted`, and no
        // code path ever creates a live `store` inside a tombstoned directory.
        if has_store && has_store_deleted {
            audit_fail(
                "metadata_hygiene",
                "METADATA_HYGIENE_CORRUPT",
                &format!("cell directory {} contains both store and store.deleted", dir.display()),
            );
        }
    }

    fn walk_cell_tree(dir: &Path, depth: usize, stats: &mut HygieneStats) {
        if depth > MAX_WALK_DEPTH {
            return;
        }
        let Ok(meta) = fs::symlink_metadata(dir) else {
            return;
        };
        if !meta.is_dir() {
            return;
        }

        audit_cell_dir(dir, stats);

        // Once inside a cell directory, don't recurse into its internal extent/segment/log dirs.
        if dir.join(local_cell::DESCRIPTION).exists()
            || dir.join("store.deleted").exists()
            || dir.join("unmade").exists()
        {
            return;
        }

        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            if name == "part-cache" {
                continue;
            }
            if let Ok(ft) = entry.file_type()
                && ft.is_dir()
            {
                walk_cell_tree(&path, depth + 1, stats);
            }
        }
    }

    fn is_ephemeral_staged(path: &Path) -> bool {
        path.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.ends_with(".new") || name.contains(".new."))
    }

    fn verify_ephemeral_record(path: &Path) {
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
            Err(err) => {
                audit_fail(
                    "metadata_hygiene",
                    "METADATA_HYGIENE_CORRUPT",
                    &format!("failed reading ephemeral journal {}: {err}", path.display()),
                );
            }
        };
        let mut parts = bytes.splitn(2, |&b| b == b'\n');
        let first = parts.next().unwrap_or_default();
        let json = parts.next().unwrap_or_default();
        let Ok(header) = std::str::from_utf8(first) else {
            audit_fail(
                "metadata_hygiene",
                "METADATA_HYGIENE_CORRUPT",
                &format!("ephemeral journal {} has non-UTF8 header", path.display()),
            );
        };
        let Some(ver_str) = header.strip_prefix(EPHEMERAL_HOST_HEADER) else {
            audit_fail(
                "metadata_hygiene",
                "METADATA_HYGIENE_CORRUPT",
                &format!(
                    "ephemeral journal {} has invalid header {:?}",
                    path.display(),
                    one_line(header)
                ),
            );
        };
        let version = if !ver_str.is_empty() && ver_str.bytes().all(|b| b.is_ascii_digit()) {
            // Digits that overflow a u32: no version, which fails the audit below.
            ver_str.parse::<u32>().ok()
        } else {
            None
        };
        let Some(version) = version else {
            audit_fail(
                "metadata_hygiene",
                "METADATA_HYGIENE_CORRUPT",
                &format!(
                    "ephemeral journal {} has non-numeric version {:?}",
                    path.display(),
                    ver_str
                ),
            );
        };
        if let Err(err) = cladefs_core::ephemeral_host::FORMAT.check(version) {
            audit_fail(
                "metadata_hygiene",
                "METADATA_HYGIENE_CORRUPT",
                &format!("ephemeral journal {} has unsupported version: {err}", path.display()),
            );
        }
        if let Err(err) = serde_json::from_slice::<Value>(json) {
            audit_fail(
                "metadata_hygiene",
                "METADATA_HYGIENE_CORRUPT",
                &format!("ephemeral journal {} has corrupt JSON body: {err}", path.display()),
            );
        }
    }

    fn audit_ephemeral_dir(eph_dir: &Path, stats: &mut HygieneStats) {
        if !eph_dir.is_dir() {
            return;
        }
        let incarnation = eph_dir.join("incarnation");
        if incarnation.is_file() {
            stats.ephemeral_files += 1;
            verify_ephemeral_record(&incarnation);
        }
        for sub in ["cells", "accepted"] {
            let sub_dir = eph_dir.join(sub);
            let Ok(entries) = fs::read_dir(&sub_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if is_ephemeral_staged(&path) {
                    continue;
                }
                if let Ok(ft) = entry.file_type()
                    && ft.is_file()
                {
                    stats.ephemeral_files += 1;
                    verify_ephemeral_record(&path);
                }
            }
        }
    }

    fn cmd_host(args: &[String]) -> Result<()> {
        let cfg = parse_host_args(args)?;

        // Read daemon PID (with brief grace in case host loop is mid-restart).
        let pid = read_pid_with_grace(&cfg.pid_file, Duration::from_millis(500));

        // Check 1: No panics / BUGGIFY violations / assertion failures / fatal signals in log.
        check_daemon_log(&cfg.log_file, "pre-drain", pid.is_some());

        // Check 2: File descriptor leak check.
        let mut observed_fds: Option<usize> = None;
        let mut alive_pid: Option<i32> = None;
        if let Some(p) = pid
            && proc_is_alive(p)
        {
            if let Some(fd_count) = count_open_fds(p)? {
                observed_fds = Some(fd_count);
                alive_pid = Some(p);
                if fd_count > cfg.max_fds {
                    audit_fail(
                        "fd_leak",
                        "FD_LEAK_CORRUPT",
                        &format!("pid={p} open_fds={fd_count} max_fds={}", cfg.max_fds),
                    );
                }
            }
        }

        // Check 3: Clean SIGTERM drain within strict deadline (when `--check-drain-ms > 0`).
        let mut drained_ms: Option<u128> = None;
        if cfg.check_drain_ms > 0
            && let Some(p) = alive_pid
        {
            // If `cladefsd` was just spawned (e.g. right after a nemesis reboot), wait briefly
            // for the kernel `fork`->`execve`->`main()` path to install its `SIGTERM` block
            // (`SigBlk` bit 14) so we don't kill it before `main()` starts.
            let ready_deadline = Instant::now() + Duration::from_millis(500);
            // A status unreadable while it lives is no sign of readiness: waited on to the deadline.
            while proc_is_alive(p)
                && !proc_blocks_sigterm(p).unwrap_or(false)
                && Instant::now() < ready_deadline
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            let start = Instant::now();
            // SAFETY: `p` is a positive PID read from `cladefsd`'s pid file; `libc::kill` with
            // `SIGTERM` is a standard POSIX syscall with no memory-safety preconditions.
            let rc = unsafe { libc::kill(p, libc::SIGTERM) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::ESRCH) {
                    bail!("kill({p}, SIGTERM) failed: {err}");
                }
                drained_ms = Some(0);
            } else {
                let s3_endpoint = cfg.s3.as_deref().map(parse_http_endpoint).transpose()?;
                let wait_until_exit = |budget_ms: u64| -> bool {
                    let deadline = Instant::now() + Duration::from_millis(budget_ms);
                    loop {
                        if !proc_is_alive(p) {
                            return true;
                        }
                        if Instant::now() >= deadline {
                            return false;
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                };
                let mut exited = wait_until_exit(cfg.check_drain_ms);
                let mut s3_partitioned = false;
                if !exited
                    && let Some(ref endpoint) = s3_endpoint
                    && TcpStream::connect_timeout(&endpoint.addr, Duration::from_millis(250))
                        .is_err()
                {
                    // Under active nemesis, this host may be partitioned from S3 during the
                    // SIGTERM drain window, preventing `cladefsd` from flushing/settling
                    // `host.unuploaded` until the partition heals. Wait up to 2s for S3
                    // reachability (or daemon exit), then enforce the full `check_drain_ms`
                    // deadline once S3 is reachable so genuine daemon deadlocks still fail
                    // `drain_wedge` promptly without blowing the branch's virtual-time budget.
                    let heal_deadline = Instant::now() + Duration::from_secs(2);
                    let mut s3_healed = false;
                    while Instant::now() < heal_deadline {
                        if !proc_is_alive(p) {
                            exited = true;
                            break;
                        }
                        if TcpStream::connect_timeout(&endpoint.addr, Duration::from_millis(250))
                            .is_ok()
                        {
                            s3_healed = true;
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    if !exited {
                        if s3_healed {
                            exited = wait_until_exit(cfg.check_drain_ms);
                        } else {
                            s3_partitioned = true;
                            bucket_cell::buggify::falsim_device::probe("drain_s3_partitioned");
                            eprintln!(
                                "HOST_AUDIT_DRAIN_S3_PARTITIONED pid={p} s3={} \
                                 (S3 unreachable for entire drain + 2s heal window)",
                                endpoint.host_header
                            );
                        }
                    }
                }
                if !exited && !s3_partitioned {
                    let tail = match std::fs::read_to_string(&cfg.log_file) {
                        Ok(text) => {
                            let lines: Vec<&str> = text.lines().collect();
                            let start = lines.len().saturating_sub(15);
                            lines[start..].join(" | ")
                        }
                        Err(err) => format!("<unreadable log: {err}>"),
                    };
                    audit_fail(
                        "drain_wedge",
                        "DRAIN_WEDGE_CORRUPT",
                        &format!(
                            "cladefsd pid={p} failed to exit within {}ms after SIGTERM; \
                             log_tail=[{tail}]",
                            cfg.check_drain_ms
                        ),
                    );
                }
                drained_ms = exited.then(|| start.elapsed().as_millis());
                // Allow a brief beat for stderr/log flushing after daemon process exit.
                if exited {
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }

        // Check 4: Post-drain on-disk metadata hygiene + post-drain daemon log re-scan.
        let mut stats = HygieneStats::default();
        for sub in ["cells", "jbod0", "jbod1"] {
            let root = cfg.data_root.join(sub);
            if root.is_dir() {
                walk_cell_tree(&root, 0, &mut stats);
            }
        }
        audit_ephemeral_dir(&cfg.data_root.join("ephemeral"), &mut stats);

        // Re-scan daemon log after SIGTERM drain to catch drop-time panics (e.g. `OpenCell::drop`).
        check_daemon_log(&cfg.log_file, "post-drain", pid.is_some());

        println!(
            "HOST_AUDIT_OK pid={} fds={} drained_ms={} cells={} eph_files={} \
             transient=(unmade={},promoting={},offered={},staged={},deleted={})",
            pid.map_or_else(|| "none".to_owned(), |p| p.to_string()),
            observed_fds.map_or_else(|| "none".to_owned(), |n| n.to_string()),
            drained_ms.map_or_else(|| "skip".to_owned(), |ms| ms.to_string()),
            stats.cells_scanned,
            stats.ephemeral_files,
            stats.unmade,
            stats.promoting,
            stats.offered,
            stats.staged,
            stats.store_deleted,
        );
        Ok(())
    }

    // -------------------------------------------------------------------------
    // `cluster` subcommand
    // -------------------------------------------------------------------------

    struct ClusterArgs {
        s3: String,
        bucket: String,
        model: Option<PathBuf>,
        hosts: Vec<String>,
        check_drain_ms: u64,
        max_fds: usize,
        data_root: String,
        pid_file: String,
    }

    fn parse_cluster_args(args: &[String]) -> Result<ClusterArgs> {
        let mut out = ClusterArgs {
            s3: DEFAULT_S3_URL.to_owned(),
            bucket: DEFAULT_BUCKET.to_owned(),
            model: None,
            hosts: Vec::new(),
            check_drain_ms: DEFAULT_CLUSTER_DRAIN_MS,
            max_fds: DEFAULT_MAX_FDS,
            data_root: DEFAULT_DATA_ROOT.to_owned(),
            pid_file: DEFAULT_PID_FILE.to_owned(),
        };
        let mut i = 0usize;
        while i < args.len() {
            let arg = args[i].as_str();
            if let Some(val) = arg.strip_prefix("--s3=") {
                out.s3 = val.to_owned();
            } else if arg == "--s3" {
                out.s3 = next_flag_value(args, &mut i, arg)?.to_owned();
            } else if let Some(val) = arg.strip_prefix("--bucket=") {
                out.bucket = val.to_owned();
            } else if arg == "--bucket" {
                out.bucket = next_flag_value(args, &mut i, arg)?.to_owned();
            } else if let Some(val) = arg.strip_prefix("--model=") {
                out.model = Some(PathBuf::from(val));
            } else if arg == "--model" {
                out.model = Some(PathBuf::from(next_flag_value(args, &mut i, arg)?));
            } else if let Some(val) = arg.strip_prefix("--hosts=") {
                out.hosts = parse_hosts_list(val);
            } else if arg == "--hosts" {
                let val = next_flag_value(args, &mut i, arg)?;
                out.hosts = parse_hosts_list(val);
            } else if let Some(val) = arg.strip_prefix("--check-drain-ms=") {
                out.check_drain_ms =
                    val.parse().with_context(|| format!("invalid --check-drain-ms {val:?}"))?;
            } else if arg == "--check-drain-ms" {
                let val = next_flag_value(args, &mut i, arg)?;
                out.check_drain_ms =
                    val.parse().with_context(|| format!("invalid --check-drain-ms {val:?}"))?;
            } else if let Some(val) = arg.strip_prefix("--max-fds=") {
                out.max_fds = val.parse().with_context(|| format!("invalid --max-fds {val:?}"))?;
            } else if arg == "--max-fds" {
                let val = next_flag_value(args, &mut i, arg)?;
                out.max_fds = val.parse().with_context(|| format!("invalid --max-fds {val:?}"))?;
            } else if let Some(val) = arg.strip_prefix("--data-root=") {
                out.data_root = val.to_owned();
            } else if arg == "--data-root" {
                out.data_root = next_flag_value(args, &mut i, arg)?.to_owned();
            } else if let Some(val) = arg.strip_prefix("--pid-file=") {
                out.pid_file = val.to_owned();
            } else if arg == "--pid-file" {
                out.pid_file = next_flag_value(args, &mut i, arg)?.to_owned();
            } else if arg == "-h" || arg == "--help" {
                println!("{}", usage());
                std::process::exit(0);
            } else {
                bail!("unknown cluster flag {arg:?}\n{}", usage());
            }
            i += 1;
        }
        Ok(out)
    }

    fn parse_hosts_list(raw: &str) -> Vec<String> {
        raw.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
    }

    fn cmd_cluster(args: &[String]) -> Result<()> {
        let cfg = parse_cluster_args(args)?;
        let model: Option<Value> = match &cfg.model {
            Some(path) => match fs::read_to_string(path) {
                Ok(text) => Some(
                    serde_json::from_str(&text)
                        .with_context(|| format!("parsing --model JSON {}", path.display()))?,
                ),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                Err(err) => {
                    return Err(err).with_context(|| format!("reading --model {}", path.display()));
                }
            },
            None => None,
        };
        let opts = falsim_harness::cluster_audit::ClusterAuditOptions {
            s3: cfg.s3,
            bucket: cfg.bucket,
            hosts: cfg.hosts,
            check_drain_ms: cfg.check_drain_ms,
            max_fds: cfg.max_fds,
            data_root: cfg.data_root,
            pid_file: cfg.pid_file,
        };
        falsim_harness::cluster_audit::audit_cluster(&opts, model.as_ref())
    }

    pub fn run() -> Result<()> {
        let args: Vec<String> = std::env::args().collect();
        let Some(sub) = args.get(1).map(String::as_str) else {
            bail!("{}", usage());
        };
        match sub {
            "host" => cmd_host(&args[2..]),
            "cluster" => cmd_cluster(&args[2..]),
            "-h" | "--help" => {
                println!("{}", usage());
                Ok(())
            }
            other => bail!("unknown subcommand {other:?}\n{}", usage()),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn host_args_parse_s3_endpoint() {
            let args: Vec<String> = [
                "--data-root",
                "/data",
                "--pid-file",
                "/run/cladefsd/cladefsd.pid",
                "--check-drain-ms",
                "3000",
                "--s3",
                "http://127.0.0.1:9000",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect();
            let cfg = parse_host_args(&args).unwrap();
            assert_eq!(cfg.check_drain_ms, 3000);
            assert_eq!(cfg.s3.as_deref(), Some("http://127.0.0.1:9000"));
            let ep = falsim_harness::cluster_audit::parse_http_endpoint(cfg.s3.as_deref().unwrap())
                .unwrap();
            assert_eq!(ep.host_header, "127.0.0.1:9000");
        }

        #[test]
        fn classify_host_failure_keeps_distinct_categories() {
            assert_eq!(
                falsim_harness::cluster_audit::classify_host_failure(
                    "DRAIN_WEDGE_CORRUPT pid=68 failed to exit"
                ),
                "drain_wedge"
            );
            assert_eq!(
                falsim_harness::cluster_audit::classify_host_failure(
                    "DAEMON_PANIC_CORRUPT panicked at foo"
                ),
                "cladefsd_panic"
            );
            assert_eq!(
                falsim_harness::cluster_audit::classify_host_failure(
                    "FD_LEAK_CORRUPT open_fds=300"
                ),
                "fd_leak"
            );
        }
    }
}

#[cfg(all(target_os = "linux", not(madsim)))]
fn main() {
    if let Err(err) = imp::run() {
        eprintln!("CLUSTER_AUDIT_FATAL: {err:#}");
        std::process::exit(1);
    }
}

#[cfg(not(all(target_os = "linux", not(madsim))))]
fn main() {
    eprintln!("cladefs-cluster-audit runs on Linux outside madsim only");
    std::process::exit(2);
}
