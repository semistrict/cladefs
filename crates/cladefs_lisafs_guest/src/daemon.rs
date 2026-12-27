// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `cladefs-guest lisafsd`: the in-guest gVisor LISAFS server for `cladefs-gofer` (board 16864), a
//! subcommand of the fused guest program.
//!
//! Usage:
//!   `cladefs-guest lisafsd --root DIR [--dax-disk DEV | --block-disk DEV] [--grow] (--vsock PORT | --unix PATH | --tcp ADDR) [--read-only] [--shared-session] [--max-message-size BYTES] [--selftest SPEC]...`

use crate::selftest::Selftest;
use guest_disk::GuestDisk;
use std::path::Path;

/// The daemon, given its arguments (those after `cladefs-guest lisafsd`).
pub fn run(args: impl IntoIterator<Item = String>) {
    use crate::DEFAULT_VSOCK_PORT;
    use crate::server::{
        Config, ExportRoot, RECOMMENDED_NOFILE_LIMIT, bind_vsock, raise_nofile_limit,
        serve_listener_with_shutdown,
    };
    use crate::wire::MessageLimit;
    use std::net::TcpListener;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    // Clear process umask: gVisor's Sentry has already applied the sandbox process's umask to
    // LISAFS create modes before sending them over the wire.
    // SAFETY: `umask` is safe to invoke at single-threaded process startup.
    unsafe {
        libc::umask(0);
    }

    // Raise RLIMIT_NOFILE above Linux's default 1024 soft limit: gVisor's Sentry dentry cache
    // holds one `O_PATH` ControlFD per cached file (up to `MAX_FDS` = 65,536).
    raise_nofile_limit(RECOMMENDED_NOFILE_LIMIT);

    enum Listen {
        Vsock(u32),
        Unix(PathBuf),
        Tcp(String),
    }

    let mut root: Option<PathBuf> = None;
    // The disk to serve, and whether its files are read and written in the device itself (DAX).
    let mut disk: Option<(PathBuf, bool)> = None;
    let mut grow = false;
    let mut selftests: Vec<Selftest> = Vec::new();
    let mut max_message_size = MessageLimit::DEFAULT;
    let mut listen: Option<Listen> = None;
    let mut read_only = false;
    let mut shared_session = false;

    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => {
                root = args.next().map(PathBuf::from);
            }
            "--dax-disk" | "--block-disk" => {
                let dev = args.next().unwrap_or_else(|| usage(&format!("missing {arg} DEV")));
                disk = Some((PathBuf::from(dev), arg == "--dax-disk"));
            }
            "--grow" => {
                grow = true;
            }
            "--max-message-size" => {
                max_message_size = args
                    .next()
                    // Invalid numeric input follows the same path as an omitted option.
                    .and_then(|s| s.parse().ok())
                    .and_then(MessageLimit::new)
                    .unwrap_or_else(|| usage("invalid --max-message-size BYTES"));
            }
            "--selftest" => {
                let spec = args.next();
                selftests.push(
                    spec.as_deref()
                        .and_then(Selftest::parse)
                        .unwrap_or_else(|| usage("invalid --selftest")),
                );
            }
            "--vsock" => {
                let port: u32 = args
                    .next()
                    // Invalid numeric input follows the same path as an omitted option.
                    .and_then(|s| s.parse().ok())
                    .unwrap_or_else(|| usage("invalid --vsock PORT"));
                listen = Some(Listen::Vsock(port));
            }
            "--unix" => {
                let path =
                    args.next().map(PathBuf::from).unwrap_or_else(|| usage("missing --unix PATH"));
                listen = Some(Listen::Unix(path));
            }
            "--tcp" => {
                let addr = args.next().unwrap_or_else(|| usage("missing --tcp ADDR"));
                listen = Some(Listen::Tcp(addr));
            }
            "--read-only" | "--ro" => {
                read_only = true;
            }
            "--shared-session" => {
                shared_session = true;
            }
            "-h" | "--help" => {
                eprintln!("{USAGE}");
                std::process::exit(0);
            }
            other => usage(&format!("unknown argument: {other}")),
        }
    }

    let root_path = root.unwrap_or_else(|| usage("missing --root DIR"));
    let listen = listen.unwrap_or(Listen::Vsock(DEFAULT_VSOCK_PORT));

    if grow && (disk.is_none() || read_only) {
        usage("--grow requires a writable --dax-disk or --block-disk");
    }
    if !selftests.is_empty() && disk.is_none() {
        usage("--selftest requires --dax-disk or --block-disk");
    }

    let disk = disk.map(|(dev, dax)| {
        // The space that files leave is given back when the disk is trimmed, not as each goes:
        // that slows every deletion.
        let options = guest_disk::Options { dax, discard: false, read_only };
        mount(&dev, &root_path, options, grow).unwrap_or_else(|err| {
            eprintln!("cladefs-lisafsd: {} -> {}: {err}", dev.display(), root_path.display());
            std::process::exit(1);
        })
    });
    for selftest in &selftests {
        if let Err(err) = selftest.run(&root_path) {
            eprintln!("cladefs-lisafsd: selftest failed ({selftest}): {err}");
            std::process::exit(1);
        }
        eprintln!("cladefs-lisafsd: selftest ok ({selftest})");
    }

    let stop = Arc::new(AtomicBool::new(false));
    install_signal_handlers(Arc::clone(&stop));

    let allow_internal_shutdown = disk.is_some();
    let export = match ExportRoot::open(
        &root_path,
        Config {
            read_only,
            shared_session,
            allow_internal_shutdown,
            max_message_size,
            ..Default::default()
        },
    ) {
        Ok(e) => Arc::new(e),
        Err(err) => {
            eprintln!("cladefs-lisafsd: open root {}: {err}", root_path.display());
            std::process::exit(1);
        }
    };

    let listener_fd: OwnedFd = match listen {
        Listen::Vsock(port) => match bind_vsock(port) {
            Ok(fd) => {
                eprintln!("cladefs-lisafsd: ready vsock:{port} root={}", root_path.display());
                fd
            }
            Err(err) => {
                eprintln!("cladefs-lisafsd: bind vsock:{port}: {err}");
                std::process::exit(1);
            }
        },
        Listen::Unix(path) => match UnixListener::bind(&path) {
            Ok(l) => {
                eprintln!(
                    "cladefs-lisafsd: ready unix:{} root={}",
                    path.display(),
                    root_path.display()
                );
                OwnedFd::from(l)
            }
            Err(err) => {
                eprintln!("cladefs-lisafsd: bind unix:{}: {err}", path.display());
                std::process::exit(1);
            }
        },
        Listen::Tcp(addr) => match TcpListener::bind(&addr) {
            Ok(l) => {
                let bound = l.local_addr().map(|a| a.to_string()).unwrap_or(addr);
                eprintln!("cladefs-lisafsd: ready tcp:{bound} root={}", root_path.display());
                OwnedFd::from(l)
            }
            Err(err) => {
                eprintln!("cladefs-lisafsd: bind tcp:{addr}: {err}");
                std::process::exit(1);
            }
        },
    };

    // Move our sole `Arc<ExportRoot>` into `serve_listener_with_shutdown` so every open FD under
    // `root_path` is closed before the disk is unmounted below.
    let responder = match serve_listener_with_shutdown(listener_fd, export, Arc::clone(&stop)) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("cladefs-lisafsd: serve failed: {err}");
            std::process::exit(1);
        }
    };

    if let Some(disk) = disk {
        let unmounted = disk.unmount();
        if let Err(err) = &unmounted {
            eprintln!("cladefs-lisafsd: umount {} failed: {err}", root_path.display(),);
        }
        if let Some(r) = responder {
            r.finish(errno_of(&unmounted));
        }
        // As PID 1 inside `unkernel`, stay parked after replying so the kernel does not panic on
        // PID-1 exit before the host's `UnkernelVm::stop(commit_dax)` commits final dirty pages.
        // SAFETY: `getpid` and `pause` have no safety preconditions.
        if unsafe { libc::getpid() } == 1 {
            loop {
                unsafe {
                    libc::pause();
                }
            }
        }
        if unmounted.is_err() {
            std::process::exit(1);
        }
    } else if let Some(r) = responder {
        r.finish(Ok(()));
    }

    if stop.load(Ordering::Acquire) {
        eprintln!("cladefs-lisafsd: stopped");
    }
}

/// Mounts the disk of `dev` at `root`, grown to fill it if `grow`.
fn mount(
    dev: &Path,
    root: &Path,
    options: guest_disk::Options,
    grow: bool,
) -> std::io::Result<GuestDisk> {
    guest_disk::prepare()?;
    let disk = GuestDisk::mount(dev, root, options)?;
    if grow {
        disk.grow()?;
    }
    Ok(disk)
}

fn errno_of(result: &std::io::Result<()>) -> Result<(), i32> {
    match result {
        Ok(()) => Ok(()),
        Err(err) => Err(err.raw_os_error().unwrap_or(libc::EIO)),
    }
}

const USAGE: &str = "usage: cladefs-guest lisafsd --root DIR [--dax-disk DEV | --block-disk DEV] [--grow] [--vsock PORT | --unix PATH | --tcp ADDR] [--read-only] [--shared-session] [--max-message-size BYTES] [--selftest SPEC]...";

fn usage(msg: &str) -> ! {
    eprintln!("cladefs-lisafsd: {msg}");
    eprintln!("{USAGE}");
    std::process::exit(2);
}

static STOP_FLAG: std::sync::OnceLock<std::sync::Arc<std::sync::atomic::AtomicBool>> =
    std::sync::OnceLock::new();

extern "C" fn handle_signal(_sig: libc::c_int) {
    if let Some(flag) = STOP_FLAG.get() {
        flag.store(true, std::sync::atomic::Ordering::Release);
    }
}

fn install_signal_handlers(stop: std::sync::Arc<std::sync::atomic::AtomicBool>) {
    // The first signal handler owns the stop flag.
    let _ = STOP_FLAG.set(stop);
    // SAFETY: `handle_signal` only touches an `AtomicBool` (async-signal-safe).
    unsafe {
        libc::signal(libc::SIGTERM, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}
