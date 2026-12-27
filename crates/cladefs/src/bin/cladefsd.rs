// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefsd, cladefs's daemon, one a host (TASK-475): serves the cells of the VMs on this
//! host, from one memory, to the VM processes that connect to its sockets, and its control API to
//! the host's VM manager. A cell is held by this one process, whichever serves it.
//!
//! ```sh
//! cladefsd --config PATH [--token N]
//! cladefsd --setup-host [--config PATH]
//! cladefsd --doctor [--config PATH | MEMORY_BYTES] [--vm <PID|CGROUP_PATH>]
//! ```
//!
//! It is configured by one TOML file, `--config`'s or the one `CLADEFS_CONFIG` names: every key is
//! described in `cladefs_config`, shown in `docs/cladefs.example.toml`, and explained for operators
//! in `docs/operating.md`. The environment gives it secrets and what each placement changes alone:
//! `CLADEFSD_TOKEN` (the fencing token, as `--token` or `[daemon].token`), the object storage's
//! credentials (`AWS_*`, `GOOGLE_*`, `AZURE_*`), the KMS's, and OpenTelemetry's `OTEL_*`
//! (`docs/tracing.md`). Without a bucket, a disk to keep cells on and a token that isn't zero, it
//! refuses to start.
//!
//! `--setup-host` sets what of the host the memory governor needs, and `--doctor` checks the host
//! as the daemon does as it starts: both exit then.
//!
//! SIGTERM, SIGINT and SIGHUP drain it (`cladefs::cladefsd::drain`; board 8567, hotbed question
//! 502), within `[daemon].drain_secs`. A second signal, its drain under way, changes nothing:
//! SIGKILL ends it at once. SIGQUIT logs its threads' stacks (`cladefs::stacks`), on Linux.
//!
//! cladefs: it is a thin binary over libcladefs, the daemon a process embeds (board 13471), which
//! runs on Linux and macOS (board 13065): on macOS, without the memory governor's cgroups and
//! pressure.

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
    let (config_path, token_override, is_setup_host) = parse_args(&raw_args)?;
    let config_path = config_path.or_else(|| {
        std::env::var_os(cladefs_config::CONFIG_ENV)
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
    });
    if is_setup_host {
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
    let config_path = config_path.context(
        "usage: cladefsd --config PATH [--token N] | cladefsd --setup-host [--config PATH] | \
         cladefsd --doctor [--config PATH | MEMORY_BYTES] [--vm <PID|CGROUP_PATH>] (or set CLADEFS_CONFIG=PATH)",
    )?;
    // cladefs: block SIGTERM, SIGINT and SIGHUP immediately upon entering daemon mode — before
    // config I/O, logging, failpoints, on_sigquit, and Daemon::new() — so a signal arriving during
    // startup stays pending for clean drain rather than killing the daemon by default action.
    let signals = cladefs::signals::Signals::block(&[libc::SIGTERM, libc::SIGINT, libc::SIGHUP])
        .context("blocking SIGTERM, SIGINT and SIGHUP")?;
    let mut cfg =
        cladefs_config::Config::from_toml_file(&config_path).map_err(anyhow::Error::msg)?;
    if let Some(token) = token_override {
        cfg.daemon.token = Some(token);
    } else if cfg.daemon.token.is_none()
        && let Ok(raw) = std::env::var("CLADEFSD_TOKEN")
        && !raw.is_empty()
    {
        let token: u64 = raw
            .parse()
            .with_context(|| format!("CLADEFSD_TOKEN must be a positive integer, got {raw:?}"))?;
        cfg.daemon.token = Some(token);
    }
    cfg.validate_for_daemon().map_err(anyhow::Error::msg)?;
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
    let otlp = cfg.telemetry.otlp;
    // cladefs: told of its disks before a signal can have it drain, one that came already too.
    let config = libcladefs::Config::from_config(cfg);
    daemon.about_to_boot(&config);
    let stopping = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    drain_on_signals(signals, daemon.clone(), drain, stopping.clone())
        .context("handling SIGTERM, SIGINT and SIGHUP")?;
    // Start OTLP tracing if configured (TASK-258, TASK-707). Its exporter threads start after the
    // signals that drain it are blocked, as every thread but the drain's.
    use cladefs::cladefsd::otel::Tracing;
    match cladefs::cladefsd::otel::configure(otlp).map_err(anyhow::Error::msg)? {
        Tracing::Off => {}
        Tracing::Exported => log::info!("cladefsd: exporting spans over OTLP"),
    }
    // cladefs: its boot run on the daemon's runtime, which raises the limit of open files first
    // (libcladefs).
    let boot = futures::executor::block_on(daemon.boot(config));
    // A signal can interrupt boot while it holds volume locks. Once one came, the signal thread
    // owns the exit, whose status is its drain's: boot's error, an interruption or a refusal of
    // its own, is only logged, never returned past a drain still releasing those locks.
    match boot {
        Err(error) if stopping.load(std::sync::atomic::Ordering::Acquire) => {
            log::error!("cladefsd: boot ended while draining: {error:#}");
        }
        boot => boot?,
    }
    // Serving stops only as the daemon drains, whose thread exits the process once it has
    // (`drain_on_signals`): not here, its cells still closing.
    loop {
        std::thread::park();
    }
}

#[cfg(not(madsim))]
fn parse_args(args: &[String]) -> anyhow::Result<(Option<std::path::PathBuf>, Option<u64>, bool)> {
    use anyhow::Context as _;
    let mut config_path = None;
    let mut token = None;
    let mut is_setup_host = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--setup-host" => {
                is_setup_host = true;
                i += 1;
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
                    "unexpected argument {other:?}; usage: cladefsd --config PATH [--token N] | \
                     cladefsd --setup-host [--config PATH] | cladefsd --doctor [--config PATH | MEMORY_BYTES]"
                );
            }
        }
    }
    Ok((config_path, token, is_setup_host))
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
/// (`cladefs::cladefsd::drain`, TASK-141.4): 0 once it drained, 1 past its bound, a boot
/// it interrupted or that failed meanwhile logged by `main` (board 17689); cladefs: its last
/// spans exported within the bound too, as much as it leaves (board 8569). cladefs: on
/// SIGINT and SIGHUP too, whose default action ended it at once, a crash for every cell (board
/// 8567). They are blocked in every thread but one, made here first, which waits for them
/// (`cladefs::signals`), and, once draining, for none again.
#[cfg(not(madsim))]
fn drain_on_signals(
    signals: cladefs::signals::Signals,
    daemon: libcladefs::Daemon,
    bound: std::time::Duration,
    stopping: std::sync::Arc<std::sync::atomic::AtomicBool>,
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
        stopping.store(true, std::sync::atomic::Ordering::Release);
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
