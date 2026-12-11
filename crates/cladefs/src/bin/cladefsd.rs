// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefsd, cladefs's daemon, one a host (TASK-475): serves the cells of the VMs on this
//! host, from one memory, to VM processes that connect to its socket (`cladefs::cladefsd`); and, if
//! told to, mounts tenants' cells with FUSE (`cladefs::cladefsd::mount`). A cell is held
//! by this one process, whichever serves them.
//!
//! ```sh
//! cladefsd SOCKET [MEMORY_BYTES]
//! ```
//!
//! Its memory, which the sealed extents it caches are kept in, and VMs' DAX windows map read-only,
//! is a page cache (`cladefs::cladefsd::governor`, TASK-358): as much of the host's as is free,
//! less a headroom (`CLADEFSD_HEADROOM` bytes, by default a sixteenth of the host's or cgroup's
//! limit, 1 GiB at least and half the limit at most), never below a shared working-set floor
//! (`CLADEFSD_MEMORY_FLOOR` bytes, by default an eighth of the limit), shedding derived caches and
//! idle extents on soft headroom dips and shrinking mapped extents gradually under real kernel
//! memory pressure while backing off on refault thrashing, each tenant kept its share by weight
//! (`SetMemoryWeight`). MEMORY_BYTES, if given, fixes it at that instead, ungoverned, as a test's
//! daemon may have it. A cell's private pages, which copy-on-write DAX gives a VM's writes, are of
//! the VM's memory, not of it (backlog doc-13). Out of it, or past a limit the control API sets,
//! the daemon evicts the cached extents asked for longest ago, and fails what it cannot make room
//! for with ENOMEM, rather than stop (TASK-50.3); but a page-in while the host's memory is full
//! waits for room (board 5662). A VMM's extent device connects to the socket its configuration
//! names (cladefs's Firecracker's `cladefsd_socket`).
//!
//! It runs as a host of cladefs's multi-node system: `CLADEFSD_BUCKET` names the bucket its
//! their cells are kept in, and `CLADEFSD_TOKEN` its placement's fencing token, which
//! the system's control plane gives it, and which fences earlier placements' writes and deletes;
//! without them, it refuses to start (`cladefs::bucket::Host`, TASK-45). Tests and development use
//! an in-memory bucket (`memory:///NAME`).
//!
//! One daemon serves every VM on a host. Connections to SOCKET are of the default tenant: with
//! `CLADEFSD_ROOTS` naming directories, separated by colons, they name cells in them alone
//! (`cladefs::cladefsd`, Isolation). SOCKET is the daemon's user's alone, mode 0600: a VM process
//! of another user, as a jail's, connects to a tenant's socket, granted to its user, and never to
//! this one, mounted or not (TASK-155). The VM manager runs jails as another user than the
//! daemon's, and hands them SOCKET's path no more than it does the control socket's.
//!
//! With `CLADEFSD_GRPC` naming a path, the daemon serves its control API there too, gRPC over a
//! Unix socket (`cladefs::cladefsd::control`;
//! `crates/cladefs/proto/cladefs/cladefsd/v1/cladefsd.proto`), through which the host's VM manager
//! makes, forks, syncs and deletes cells, and grants tenants VM sockets of their own: whoever
//! connects may do all of it, so that it is the daemon's user's alone, mode 0600, as SOCKET is,
//! whatever the umask (TASK-159): the VM manager runs as that user, or as root. The tenants'
//! sockets go in the directory `CLADEFSD_TENANTS` names, or `tenants` beside the control socket,
//! each mode 0660 from the first. The control socket serves the standard gRPC health service too
//! (`grpc.health.v1.Health`, TASK-48): SERVING while the daemon accepts VM processes, NOT_SERVING
//! as it starts and as it stops.
//!
//! SIGTERM drains it, and it exits (`cladefs::cladefsd::drain`, TASK-141.4); cladefs: and so do
//! SIGINT, as Ctrl-C in its terminal sends, and SIGHUP, as its terminal or ssh session closing
//! does, which ended it at once before, a crash for every cell (board 8567; hotbed question
//! 502). A second signal, its drain under way, changes nothing: SIGKILL ends it at once.
//! Once the health
//! service reports NOT_SERVING, it takes no more VM processes nor control calls (`UNAVAILABLE`),
//! closes every VM process's connection, whose VM goes as at the daemon's exit, and closes their
//! cells, durable, and the rest it has open, and waits for their uploads: within `CLADEFSD_DRAIN`
//! seconds (60 by default), exiting 0; past them, it logs what is left and exits 1. A host is
//! upgraded so, its VMs moved off or stopped first (`docs/operating.md`).
//!
//! With `CLADEFSD_METRICS` naming an address (`HOST:PORT`), the daemon serves its metrics
//! there, over HTTP, at `/metrics`, in Prometheus' text format (`cladefs::cladefsd::metrics`,
//! TASK-47); cladefs: and its z-pages under `/z/`, its spans by latency, CPU profiles and what it
//! logs, which `POST /z/log?level=LEVELS` changes while it runs (`cladefs::cladefsd::zpages`,
//! TASK-672, board 8571): an address to bind to localhost, or a network only operators reach.
//! `CLADEFSD_ZPAGES` serves the z-pages elsewhere: `off`, nowhere; an address, there alone, the
//! metrics' address serving `/metrics` alone, for a scraper that may not profile the daemon nor
//! change its log (board 8559).
//!
//! `CLADEFSD_BUCKET` names the bucket (`s3://bucket/prefix`, `gs://bucket/prefix`,
//! `az://container/prefix`) each cell it opens keeps its cell in (backlog doc-7), with credentials
//! from the environment's `AWS_*`, `GOOGLE_*` or `AZURE_*` variables: durable commits are uploaded
//! behind them, within a second. With `CLADEFSD_PART_CACHE` naming one or more colon-separated
//! directories (or glob patterns such as `/mnt/nvme*/cladefsd/part-cache`) across JBOD disks,
//! what cells read from the bucket is kept there, sparse, weighted by disk capacity with
//! zero-copy rename adoption onto the cell's own disk, as much as its cells leave of each
//! filesystem, and kept across the daemon's restarts: one daemon at a time locks each directory.
//! `CLADEFSD_PART_CACHE_BYTES` caps what it keeps across all shards combined, in bytes
//! (TASK-406.1): those read least recently go first.
//!
//! The host's disks are governed as its memory is (backlog doc-22): every filesystem the daemon
//! keeps cells or its part cache on is its but for a headroom (`CLADEFSD_DISK_HEADROOM`, bytes or
//! `N%`; by default a twentieth of the filesystem, 4 GiB at least, half of it at most), and no more
//! than `CLADEFSD_DISK_BYTES` on all of them together, if set. The cells come first, the part cache
//! taking what they leave and giving it back at once; near the allowance, the cells' uploaders are
//! urged and each tenant held to its share by weight; past it, guests' writes are refused with
//! ENOSPC, while every cell goes on committing (`docs/operating.md`).
//!
//! With `CLADEFSD_PEER_ADDRESS` naming this host's `HOST:PORT` among the hosts sharing its
//! bucket, and `CLADEFSD_PART_CACHE` a cache, the daemon serves them parts of the bucket's objects
//! there, over gRPC (`proto/cladefs/peer/v1/peer.proto`), and its cells' fetchers ask the host that
//! owns a part, by rendezvous hashing over them, before the bucket (TASK-406.2): a part many hosts
//! read comes from the bucket about once for them all. `CLADEFSD_PEERS` names them at start,
//! comma-separated, each spelled as it names itself; the control API's `SetPeers` replaces them.
//! cladefs: peers authenticate each other by mutual TLS (board 8437): `CLADEFSD_PEER_TLS` names a
//! directory of the hosts' credentials, `ca.crt` (the hosts' CA), `peer.crt` and `peer.key` (this
//! host's certificate, for `cladefs-peer`, and its key, PEM), without which a daemon serving peers
//! refuses to start; every call, served or made, is of a peer whose certificate the CA signed.
//! `[peers].insecure_disable_mtls = true` instead serves and makes peer calls in the clear,
//! unauthenticated, with no credentials: for a network every host of which is trusted, set alike
//! on every host sharing the bucket. What
//! a peer gives is checked against the CRCs of the asker's own tail of the object; on any
//! failure a part comes from the bucket, and the peer is asked nothing for 30 seconds. cladefs:
//! peers are of one cloud region (TASK-633.4, backlog doc-23): a host's region is its home
//! bucket, and a peer refuses one of another region, or another system of buckets, which then
//! asks it nothing again, nor counts it among a part's owners, whatever its list says; within the
//! region, parts of any bucket are served, those of another region's buckets fetched from there
//! once by their owner here.
//! However far behind the bucket its cells fall, what waits for it is on the host's disk, each
//! cell's write-ahead log, bounded by its lag (backlog doc-7, Uploads); what of it the daemon
//! holds in memory is what it uploads at once, `CLADEFSD_UPLOAD_MEMORY` bytes at most (512 MiB
//! by default, 64 MiB at least: an extent, which goes alone), every cell's together (TASK-317).
//! With `CLADEFSD_STATS` naming a file too, the daemon keeps there what it did with the
//! bucket, its requests by kind and its bytes up and down
//! (`bucket_cell::object_bucket::Stats::line`), what serving the
//! cells cost it (`cladefs::stats::Stats`), and the VM processes' requests it served, by kind,
//! rewritten as they change.
//!
//! With `CLADEFSD_READ_TRACES` naming a directory, the daemon writes there a trace of what each VM
//! read of its cell in its first two minutes, its `READ`s and its DAX window's faults, as its VM
//! process goes (`cladefs::cladefsd::reads`, TASK-702.1): what `scripts/read_prediction.py`
//! compares predictions of a version's reads on.
//!
//! With `CLADEFSD_TRACES` set to `otlp`, the daemon exports spans of what it does, over OTLP,
//! to the collector `OTEL_EXPORTER_OTLP_ENDPOINT` names, OpenTelemetry's variables configuring
//! them (`cladefs::cladefsd::otel`, TASK-258; `docs/tracing.md`): off otherwise.
//!
//! It logs to standard error, a line a record (`cladefs::cladefsd::logging`): text by default, its
//! time first and its control characters escaped (board 8571), or, with `CLADEFS_LOG_FORMAT=json`,
//! a JSON object a line, of the record's `timestamp`, `level`, `target`, `message` and key-values
//! (TASK-259), and its span's `trace_id` and `span_id`. SIGQUIT logs its threads' stacks
//! (`cladefs::stacks`), on Linux.
//!
//! cladefs: it is a thin binary over libcladefs, the daemon a process embeds (board 13471), which
//! runs on Linux and macOS (board 13065): on macOS, without the FUSE mount, the memory governor's
//! cgroups and pressure, and VM processes' DAX windows (board 13069). `CLADEFS_LOG_LEVEL` says how much, `info` by
//! default, by target too: `info,bucket_cell::object_bucket=debug` logs each request of object
//! storage. A record about a VM's request names it, `request_id`, the guest's number of it, with
//! its `store` (TASK-260).

// cladefs: Linux release binaries of cladefsd are static musl builds only (with mimalloc) so one
// binary per architecture runs across Ubuntu, Debian, Fedora Asahi, etc. with zero glibc version
// coupling. Debug/sim/test builds still compile for the host target for nextest and clippy.
#[cfg(all(target_os = "linux", not(target_env = "musl"), not(debug_assertions)))]
compile_error!(
    "Linux release builds of cladefsd must target musl (use scripts/build-musl.sh or \
     --target <arch>-unknown-linux-musl)"
);

// cladefs: musl's default mallocng allocator contends heavily under multi-threaded allocation;
// mimalloc uses lock-free per-thread heaps and detects OS page size at runtime so a single static
// arm64 binary runs across 4 KiB (Ubuntu/Debian) and 16 KiB (Fedora Asahi) kernels.
#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(not(madsim))]
fn main() -> anyhow::Result<()> {
    use anyhow::Context;
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.first().map(String::as_str) == Some("--doctor") {
        cladefs::cladefsd::logging::to_stderr()?;
        return doctor(&raw_args[1..]);
    }
    let parsed = parse_args(&raw_args)?;
    let mut config_path = parsed.config_path.or_else(|| {
        std::env::var_os(cladefs_config::CONFIG_ENV)
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
    });
    if parsed.is_setup_host {
        cladefs::cladefsd::logging::to_stderr()?;
        let floor = match config_path {
            Some(path) => {
                let cfg =
                    cladefs_config::Config::from_toml_file(&path).map_err(anyhow::Error::msg)?;
                cfg.memory.floor.map(cladefs_config::ByteSize::bytes)
            }
            None => None,
        };
        return setup_host(floor);
    }
    if let Some((src_dir, dst_dir)) = parsed.macos_import {
        return macos_import_config(&src_dir, &dst_dir);
    }

    let mut env_file = parsed.env_file;
    if parsed.is_macos_agent {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .context("cladefsd --macos-agent requires HOME to be set")?;
        redirect_macos_agent_log(&home)?;
        if config_path.is_none() {
            let primary = home.join(".cladefs").join("cladefsd.toml");
            let fallback = home.join(".config").join("cladefs").join("cladefsd.toml");
            if primary.is_file() {
                config_path = Some(primary);
            } else if fallback.is_file() {
                config_path = Some(fallback);
            } else {
                eprintln!(
                    "cladefsd --macos-agent: no config found at {} or {}; exiting cleanly until configured via CladeFS.app",
                    primary.display(),
                    fallback.display()
                );
                return Ok(());
            }
        }
        if env_file.is_none()
            && let Some(cfg_dir) = config_path.as_deref().and_then(std::path::Path::parent)
        {
            let sibling = cfg_dir.join("secrets").join("cladefsd.env");
            if sibling.is_file() {
                env_file = Some(sibling);
            }
        }
    }

    let config_path = config_path.context(
        "usage: cladefsd --config PATH [--env-file PATH] [--token N] | cladefsd --macos-agent | \
         cladefsd --setup-host [--config PATH] | \
         cladefsd --doctor [--config PATH | MEMORY_BYTES] [--vm <PID|CGROUP_PATH>] (or set CLADEFS_CONFIG=PATH)",
    )?;
    // cladefs: block SIGTERM, SIGINT and SIGHUP immediately upon entering daemon mode — before
    // config I/O, logging, failpoints, on_sigquit, and Daemon::new() — so a signal arriving during
    // startup stays pending for clean drain rather than killing the daemon by default action.
    let signals = cladefs::signals::Signals::block(&[libc::SIGTERM, libc::SIGINT, libc::SIGHUP])
        .context("blocking SIGTERM, SIGINT and SIGHUP")?;
    let extra_env = match &env_file {
        Some(path) => cladefs_config::parse_env_file(path).map_err(anyhow::Error::msg)?,
        None => Vec::new(),
    };
    let mut cfg =
        cladefs_config::Config::from_toml_file(&config_path).map_err(anyhow::Error::msg)?;
    if cfg.bucket.url.as_deref().is_none_or(str::is_empty)
        && let Some((_, url)) =
            extra_env.iter().rev().find(|(k, v)| k == "CLADEFSD_BUCKET" && !v.is_empty())
    {
        cfg.bucket.url = Some(url.clone());
    }
    if let Some(token) = parsed.token {
        cfg.daemon.token = Some(token);
    }
    if parsed.is_macos_agent {
        ensure_agent_dirs(&cfg)?;
    }
    anyhow::ensure!(cfg.daemon.vm_socket.is_some(), "daemon.vm_socket is required in TOML config");
    cladefs::cladefsd::logging::to_stderr_with(&cfg.telemetry)?;
    // cladefs: its large buffers given back as they are freed, before any thread is made
    // (TASK-317).
    cladefs::cladefsd::memory::return_large_allocations();
    // cladefs: a panic holding a lock shared beyond one cell, which no halt contains, stops the
    // daemon, rather than poison the lock for every user after (TASK-149.24).
    local_cell::shared::abort_on_panics();
    // cladefs: the failpoints FAILPOINTS sets, in a daemon built with them (TASK-44.10).
    let _failpoints = fail::FailScenario::setup();
    cladefs::faults::from_seed().map_err(anyhow::Error::msg)?;
    cladefs::cladefsd::rewind_faults::install();
    // cladefs: before any thread is started, which SIGQUIT would end otherwise (TASK-44.13).
    #[cfg(target_os = "linux")]
    cladefs::stacks::on_sigquit().context("handling SIGQUIT")?;
    // cladefs: the daemon libcladefs embeds, this process's (board 13471), nothing of it started
    // before the signals that drain it are blocked.
    let daemon = libcladefs::Daemon::new()?;
    let drain = cladefs::cladefsd::drain::bound_from(cfg.daemon.drain_secs);
    drain_on_signals(signals, daemon.clone(), drain)
        .context("handling SIGTERM, SIGINT and SIGHUP")?;
    // Start OTLP tracing if configured (TASK-258, TASK-707). Its exporter threads start after the
    // signals that drain it are blocked, as every thread but the drain's.
    use cladefs::cladefsd::otel::Tracing;
    match cladefs::cladefsd::otel::configure(cfg.telemetry.otlp).map_err(anyhow::Error::msg)? {
        Tracing::Off => {}
        Tracing::Exported => log::info!("cladefsd: exporting spans over OTLP"),
    }
    // cladefs: its boot run on the daemon's runtime, which raises the limit of open files first
    // (libcladefs).
    futures::executor::block_on(
        daemon.boot(libcladefs::Config::from_config(cfg).with_env_vars(extra_env)),
    )?;
    // Serving stops only as the daemon drains, whose thread exits the process once it has
    // (`drain_on_signals`): not here, its cells still closing.
    loop {
        std::thread::park();
    }
}

#[cfg(not(madsim))]
struct ParsedArgs {
    config_path: Option<std::path::PathBuf>,
    env_file: Option<std::path::PathBuf>,
    token: Option<u64>,
    is_setup_host: bool,
    is_macos_agent: bool,
    macos_import: Option<(std::path::PathBuf, std::path::PathBuf)>,
}

#[cfg(not(madsim))]
fn parse_args(args: &[String]) -> anyhow::Result<ParsedArgs> {
    use anyhow::Context as _;
    let mut config_path = None;
    let mut env_file = None;
    let mut token = None;
    let mut is_setup_host = false;
    let mut is_macos_agent = false;
    let mut macos_import = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--setup-host" => {
                is_setup_host = true;
                i += 1;
            }
            "--macos-agent" => {
                is_macos_agent = true;
                i += 1;
            }
            "--macos-import-config" => {
                let src = args
                    .get(i + 1)
                    .context("--macos-import-config requires <SRC_DIR> <DST_DIR>")?;
                let dst = args
                    .get(i + 2)
                    .context("--macos-import-config requires <SRC_DIR> <DST_DIR>")?;
                macos_import = Some((std::path::PathBuf::from(src), std::path::PathBuf::from(dst)));
                i += 3;
            }
            "--config" | "-c" => {
                let path = args.get(i + 1).context("--config requires a TOML file path")?;
                config_path = Some(std::path::PathBuf::from(path));
                i += 2;
            }
            s if s.starts_with("--config=") => {
                config_path = Some(std::path::PathBuf::from(s.trim_start_matches("--config=")));
                i += 1;
            }
            "--env-file" => {
                let path = args.get(i + 1).context("--env-file requires a file path")?;
                env_file = Some(std::path::PathBuf::from(path));
                i += 2;
            }
            s if s.starts_with("--env-file=") => {
                env_file = Some(std::path::PathBuf::from(s.trim_start_matches("--env-file=")));
                i += 1;
            }
            "--token" => {
                let raw = args.get(i + 1).context("--token requires a positive integer")?;
                let parsed: u64 = raw
                    .parse()
                    .with_context(|| format!("--token must be a number, got {raw:?}"))?;
                anyhow::ensure!(parsed > 0, "--token must be non-zero");
                token = Some(parsed);
                i += 2;
            }
            s if s.starts_with("--token=") => {
                let raw = s.trim_start_matches("--token=");
                let parsed: u64 = raw
                    .parse()
                    .with_context(|| format!("--token must be a number, got {raw:?}"))?;
                anyhow::ensure!(parsed > 0, "--token must be non-zero");
                token = Some(parsed);
                i += 1;
            }
            other => {
                anyhow::bail!(
                    "unexpected argument {other:?}; usage: cladefsd --config PATH [--env-file PATH] [--token N] | \
                     cladefsd --macos-agent | cladefsd --macos-import-config SRC DST | \
                     cladefsd --setup-host [--config PATH] | \
                     cladefsd --doctor [--config PATH | MEMORY_BYTES]"
                );
            }
        }
    }
    Ok(ParsedArgs { config_path, env_file, token, is_setup_host, is_macos_agent, macos_import })
}

/// Imports an existing `cladefs` configuration directory (real TOML `cladefsd.toml` + optional
/// `secrets/cladefsd.env` and KMS master key) into `dst_dir` (e.g. `~/.cladefs`) for the bundled
/// macOS LaunchAgent, preserving all bucket/KMS overrides while assigning macOS-local paths,
/// 8 GiB headroom, and a fresh unique fencing token.
#[cfg(not(madsim))]
fn macos_import_config(src_dir: &std::path::Path, dst_dir: &std::path::Path) -> anyhow::Result<()> {
    use anyhow::Context as _;
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};

    fn create_private_dir(path: &std::path::Path) -> anyhow::Result<()> {
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true).mode(0o700);
        b.create(path).with_context(|| format!("creating {}", path.display()))
    }

    fn write_private_file(path: &std::path::Path, bytes: &[u8], mode: u32) -> anyhow::Result<()> {
        if path.exists() {
            std::fs::remove_file(path)
                .with_context(|| format!("removing existing {}", path.display()))?;
        }
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(mode)
            .open(path)
            .with_context(|| format!("creating {}", path.display()))?;
        f.write_all(bytes).with_context(|| format!("writing {}", path.display()))?;
        f.sync_all().with_context(|| format!("syncing {}", path.display()))?;
        Ok(())
    }

    create_private_dir(dst_dir)?;
    for sub in ["disk", "ephemeral", "tenants", "secrets"] {
        create_private_dir(&dst_dir.join(sub))?;
    }
    let dst_secrets = dst_dir.join("secrets");

    // Preserve any existing token in `dst_dir/cladefsd.toml` across re-imports so a re-import
    // never lowers an operator-assigned fencing token (which would mark prior cells Stale).
    let existing_token = {
        let dst_toml = dst_dir.join("cladefsd.toml");
        if dst_toml.is_file() {
            cladefs_config::Config::from_toml_file(&dst_toml)
                .map_err(anyhow::Error::msg)?
                .daemon
                .token
        } else {
            None
        }
    };

    let src_toml = src_dir.join("cladefsd.toml");
    let mut cfg = if src_toml.is_file() {
        cladefs_config::Config::from_toml_file(&src_toml).map_err(anyhow::Error::msg)?
    } else {
        cladefs_config::Config::default()
    };

    let src_env = src_dir.join("secrets").join("cladefsd.env");
    if src_env.is_file() {
        let env_vars = cladefs_config::parse_env_file(&src_env).map_err(anyhow::Error::msg)?;
        if cfg.bucket.url.as_deref().is_none_or(str::is_empty)
            && let Some((_, url)) =
                env_vars.iter().rev().find(|(k, v)| k == "CLADEFSD_BUCKET" && !v.is_empty())
        {
            cfg.bucket.url = Some(url.clone());
        }
        // Strip `CLADEFSD_TOKEN` from the copied env file so the token is controlled solely by
        // `[daemon].token` in `cladefsd.toml`.
        let filtered: String = env_vars
            .iter()
            .filter(|(k, _)| k != "CLADEFSD_TOKEN")
            .map(|(k, v)| format!("{k}={v}\n"))
            .collect();
        write_private_file(&dst_secrets.join("cladefsd.env"), filtered.as_bytes(), 0o600)?;
    }

    anyhow::ensure!(
        cfg.bucket.url.as_deref().is_some_and(|u| !u.is_empty()),
        "source folder {} has no [bucket].url in cladefsd.toml or CLADEFSD_BUCKET in secrets/cladefsd.env",
        src_dir.display()
    );

    if let Some(orig_key) = cfg.kms.master_key_file.clone() {
        let file_name = orig_key
            .file_name()
            .map(std::ffi::OsStr::to_os_string)
            .unwrap_or_else(|| std::ffi::OsString::from("master-key"));
        let rel_key = src_dir.join("secrets").join(&file_name);
        let src_key = if rel_key.is_file() { rel_key } else { orig_key };
        let key_bytes = std::fs::read(&src_key)
            .with_context(|| format!("reading KMS master key {}", src_key.display()))?;
        let dst_key = dst_secrets.join(&file_name);
        write_private_file(&dst_key, &key_bytes, 0o400)?;
        cfg.kms.master_key_file = Some(dst_key);
    }

    // Fencing tokens are monotonically ordered (`head.token > token` fails as Stale), so never
    // invent a large random token that could outrank control-plane placements or regress on
    // re-import. Use the lowest valid token (1) by default — matching `libcladefs::Config::local`
    // for a local ephemeral/read-only cache daemon — while preserving any higher token already
    // assigned to `dst_dir` or `src_dir`.
    let token = existing_token.into_iter().chain(cfg.daemon.token).max().unwrap_or(1);
    cfg.daemon.token = Some(token);
    cfg.daemon.vm_socket = Some(dst_dir.join("vm.sock"));
    cfg.daemon.control_socket = Some(dst_dir.join("cladefsd.sock"));
    cfg.daemon.tenants_dir = Some(dst_dir.join("tenants"));
    cfg.disk.headroom =
        Some(cladefs_config::HeadroomSpec(cladefs_config::DiskHeadroom::Bytes(8u64 << 30)));
    cfg.disk.cache_cap = Some(cladefs_config::ByteSize(16u64 << 30));
    cfg.disk.ephemeral_journal = Some(dst_dir.join("ephemeral"));
    cfg.disks = vec![cladefs_config::DiskEntryConfig {
        id: None,
        path: dst_dir.join("disk"),
        cap: None,
        headroom: None,
        cache_cap: None,
        dirty_budget: None,
        placement: Default::default(),
    }];

    cfg.validate_for_daemon().map_err(anyhow::Error::msg)?;
    let toml_out = cfg.to_toml_string().map_err(anyhow::Error::msg)?;
    write_private_file(&dst_dir.join("cladefsd.toml"), toml_out.as_bytes(), 0o600)?;
    Ok(())
}

/// Cap on `~/Library/Logs/CladeFS/cladefsd.log` before rotating to `.log.1` on launch (10 MiB).
#[cfg(not(madsim))]
const MAX_AGENT_LOG_BYTES: u64 = 10 * 1024 * 1024;

#[cfg(not(madsim))]
fn redirect_macos_agent_log(home: &std::path::Path) -> anyhow::Result<()> {
    use anyhow::Context as _;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let log_dir = home.join("Library").join("Logs").join("CladeFS");
    std::fs::create_dir_all(&log_dir)
        .with_context(|| format!("creating log directory {}", log_dir.display()))?;
    let log_path = log_dir.join("cladefsd.log");
    match std::fs::metadata(&log_path) {
        Ok(meta) if meta.len() >= MAX_AGENT_LOG_BYTES => {
            let rotated = log_dir.join("cladefsd.log.1");
            std::fs::rename(&log_path, &rotated).with_context(|| {
                format!("rotating {} -> {}", log_path.display(), rotated.display())
            })?;
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("stat log file {}", log_path.display()));
        }
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log_path)
        .with_context(|| format!("opening log file {}", log_path.display()))?;
    // SAFETY: Single-threaded startup; redirecting stderr (fd 2) to an owned open log file fd.
    if unsafe { libc::dup2(file.as_raw_fd(), libc::STDERR_FILENO) } < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("redirecting stderr to {}", log_path.display()));
    }
    Ok(())
}

#[cfg(not(madsim))]
fn ensure_agent_dirs(cfg: &cladefs_config::Config) -> anyhow::Result<()> {
    use anyhow::Context as _;
    for sock in [&cfg.daemon.vm_socket, &cfg.daemon.control_socket] {
        if let Some(parent) = sock.as_deref().and_then(std::path::Path::parent) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating socket parent {}", parent.display()))?;
        }
    }
    if let Some(tenants) = &cfg.daemon.tenants_dir {
        std::fs::create_dir_all(tenants)
            .with_context(|| format!("creating tenants_dir {}", tenants.display()))?;
    }
    if let Some(journal) = &cfg.disk.ephemeral_journal {
        std::fs::create_dir_all(journal)
            .with_context(|| format!("creating ephemeral_journal {}", journal.display()))?;
    }
    for disk in &cfg.disks {
        std::fs::create_dir_all(&disk.path)
            .with_context(|| format!("creating disk directory {}", disk.path.display()))?;
    }
    Ok(())
}

/// `cladefsd --setup-host [--config PATH]`: the host's settings the memory governor needs (Linux's).
#[cfg(not(madsim))]
fn setup_host(floor: Option<u64>) -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    return cladefs::cladefsd::governor::setup_host(floor).map_err(anyhow::Error::msg);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = floor;
        anyhow::bail!("cladefsd --setup-host: the memory governor's host settings are Linux's")
    }
}

#[cfg(not(madsim))]
/// `cladefsd --doctor [--config PATH | MEMORY_BYTES] [--vm <PID|CGROUP_PATH>]`: the host's limits
/// and kernel features, as the daemon checks them as it starts (`cladefsd::doctor`, board 14217),
/// printed, the daemon started not: a memory size given, or a config fixing `[memory].bytes`,
/// skips the memory governor's prerequisites. When `--vm` is given, also verifies that a live VM
/// process or cgroup v2 leaf is isolated, has swap headroom and observable PSI, and is writable by
/// `cladefsd` for proactive TMO `memory.reclaim`. Fails if the daemon would refuse to start or any
/// required VM TMO check fails.
fn doctor(args: &[String]) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let mut vm_target: Option<&str> = None;
    let mut rest: Vec<&str> = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--vm" {
            let target = args.get(i + 1).context(
                "usage: cladefsd --doctor [--config PATH | MEMORY_BYTES] [--vm <PID|CGROUP_PATH>]",
            )?;
            vm_target = Some(target.as_str());
            i += 2;
        } else if let Some(target) = args[i].strip_prefix("--vm=") {
            vm_target = Some(target);
            i += 1;
        } else {
            rest.push(args[i].as_str());
            i += 1;
        }
    }
    let needs = match rest.as_slice() {
        [] => match std::env::var_os(cladefs_config::CONFIG_ENV).filter(|v| !v.is_empty()) {
            Some(path) => {
                let cfg = cladefs_config::Config::from_toml_file(std::path::Path::new(&path))
                    .map_err(anyhow::Error::msg)?;
                cladefs::cladefsd::doctor::Needs {
                    governed: cfg.memory.bytes.is_none(),
                    floor: cfg.memory.floor.map(cladefs_config::ByteSize::bytes),
                    vm_cgroup_delegated: cfg.memory.vm_cgroup_delegated.unwrap_or(false),
                }
            }
            None => cladefs::cladefsd::doctor::Needs {
                governed: true,
                floor: None,
                vm_cgroup_delegated: false,
            },
        },
        [flag, path] if *flag == "--config" || *flag == "-c" => {
            let cfg = cladefs_config::Config::from_toml_file(std::path::Path::new(path))
                .map_err(anyhow::Error::msg)?;
            cladefs::cladefsd::doctor::Needs {
                governed: cfg.memory.bytes.is_none(),
                floor: cfg.memory.floor.map(cladefs_config::ByteSize::bytes),
                vm_cgroup_delegated: cfg.memory.vm_cgroup_delegated.unwrap_or(false),
            }
        }
        [flag] if flag.starts_with("--config=") => {
            let path = flag.trim_start_matches("--config=");
            let cfg = cladefs_config::Config::from_toml_file(std::path::Path::new(path))
                .map_err(anyhow::Error::msg)?;
            cladefs::cladefsd::doctor::Needs {
                governed: cfg.memory.bytes.is_none(),
                floor: cfg.memory.floor.map(cladefs_config::ByteSize::bytes),
                vm_cgroup_delegated: cfg.memory.vm_cgroup_delegated.unwrap_or(false),
            }
        }
        [memory] => {
            let _: u64 = memory.parse().context("MEMORY_BYTES must be a number")?;
            cladefs::cladefsd::doctor::Needs {
                governed: false,
                floor: None,
                vm_cgroup_delegated: false,
            }
        }
        _ => anyhow::bail!(
            "usage: cladefsd --doctor [--config PATH | MEMORY_BYTES] [--vm <PID|CGROUP_PATH>]"
        ),
    };
    // As a boot raises it first (libcladefs).
    cladefs::cladefsd::raise_open_files_limit().context("raising the limit of open files")?;
    let host_report = cladefs::cladefsd::doctor::examine(needs);
    print!("{host_report}");
    let vm_refusal = if let Some(target) = vm_target {
        let vm_report = cladefs::cladefsd::doctor::examine_vm(target);
        print!("{vm_report}");
        vm_report.refusal()
    } else {
        None
    };
    match (host_report.refusal(), vm_refusal) {
        (Some(h), Some(v)) => anyhow::bail!("host and VM checks failed: {h}; {v}"),
        (Some(h), None) => anyhow::bail!("the extent daemon would refuse to start: {h}"),
        (None, Some(v)) => anyhow::bail!("VM TMO cgroup check failed: {v}"),
        (None, None) => Ok(()),
    }
}

/// Drains `daemon` on SIGTERM, as an orchestrator stops it, within `bound`, and exits
/// (`cladefs::cladefsd::drain`, TASK-141.4): 0 once it drained, 1 past its bound; cladefs: its last
/// spans exported within the bound too, as much as it leaves (board 8569). cladefs: on
/// SIGINT and SIGHUP too, whose default action ended it at once, a crash for every cell (board
/// 8567). They are blocked in every thread but one, made here first, which waits for them
/// (`cladefs::signals`), and, once draining, for none again.
#[cfg(not(madsim))]
fn drain_on_signals(
    signals: cladefs::signals::Signals,
    daemon: libcladefs::Daemon,
    bound: std::time::Duration,
) -> std::io::Result<()> {
    cladefs::signals::spawn_taking_no_signals("cladefsd signal", move || {
        // cladefs: its panic, as its drain's, aborts the daemon, which could drain no more
        // (board 8501).
        let _supervised = cladefs::cladefsd::supervised("cladefsd signal");
        // cladefs: unable to wait for them, it stops now, saying why (board 9414): its thread
        // returned, the daemon served on with nothing to drain it, which only SIGKILL then ended,
        // a crash for every cell, its log saying nothing of why at the time.
        let signal = match signals.wait() {
            Ok(signal) => signal,
            Err(error) => {
                log::error!(
                    "cladefsd: waiting for SIGTERM, SIGINT or SIGHUP: {error}: aborting, as \
                     nothing could drain it"
                );
                std::process::abort();
            }
        };
        let name = match signal {
            libc::SIGINT => "SIGINT",
            libc::SIGHUP => "SIGHUP",
            _ => "SIGTERM",
        };
        log::info!("cladefsd: draining, on {name}, within {}s", bound.as_secs());
        let began = std::time::Instant::now();
        let drained = futures::executor::block_on(daemon.stop(bound));
        // cladefs: the last spans exported within what is left of the bound, never past it,
        // whatever the collector (board 8569).
        cladefs::cladefsd::otel::shutdown(bound.saturating_sub(began.elapsed()));
        match drained {
            Ok(()) => {
                log::info!("cladefsd: drained in {:.1?}: every cell closed", began.elapsed());
                std::process::exit(0);
            }
            Err(left) => {
                log::error!("cladefsd: {left}");
                std::process::exit(1);
            }
        }
    })
}

#[cfg(madsim)]
fn main() {
    eprintln!("cladefsd runs outside the simulation only");
    std::process::exit(2);
}
