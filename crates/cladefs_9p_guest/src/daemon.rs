// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `cladefs-guest 9pd`: the in-guest 9P2000.L server for `cladefsd`'s `Serve9p` exports (board
//! 16073), a subcommand of the fused guest program.
//!
//! Usage:
//!   `cladefs-guest 9pd --root DIR [--dax-disk DEV] (--vsock PORT | --unix PATH | --tcp ADDR) [--shutdown-vsock PORT] [--read-only]`

/// The daemon, given its arguments (those after `cladefs-guest 9pd`).
pub fn run(args: impl IntoIterator<Item = String>) {
    use crate::server::{Config, ExportRoot, bind_vsock, serve_listener};
    use crate::{DEFAULT_SHUTDOWN_VSOCK_PORT, DEFAULT_VSOCK_PORT};
    use std::io::Write as _;
    use std::net::TcpListener;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};

    enum Listen {
        Vsock(u32),
        Unix(PathBuf),
        Tcp(String),
    }

    let mut root: Option<PathBuf> = None;
    let mut dax_disk: Option<PathBuf> = None;
    let mut listen: Option<Listen> = None;
    let mut shutdown_vsock: Option<u32> = None;
    let mut read_only = false;

    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => {
                root = args.next().map(PathBuf::from);
            }
            "--dax-disk" => {
                let dev = args.next().unwrap_or_else(|| usage("missing --dax-disk DEV"));
                dax_disk = Some(PathBuf::from(dev));
            }
            "--vsock" => {
                let port: u32 = args
                    .next()
                    // Invalid numeric input follows the same path as an omitted option.
                    .and_then(|s| s.parse().ok())
                    .unwrap_or_else(|| usage("invalid --vsock PORT"));
                listen = Some(Listen::Vsock(port));
            }
            "--shutdown-vsock" => {
                let port: u32 = args
                    .next()
                    // Invalid numeric input follows the same path as an omitted option.
                    .and_then(|s| s.parse().ok())
                    .unwrap_or_else(|| usage("invalid --shutdown-vsock PORT"));
                shutdown_vsock = Some(port);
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
            "-h" | "--help" => {
                eprintln!(
                    "usage: cladefs-guest 9pd --root DIR [--dax-disk DEV] [--vsock PORT | --unix PATH | --tcp ADDR] [--shutdown-vsock PORT] [--read-only]"
                );
                std::process::exit(0);
            }
            other => usage(&format!("unknown argument: {other}")),
        }
    }

    let root_path = root.unwrap_or_else(|| usage("missing --root DIR"));
    let listen = listen.unwrap_or(Listen::Vsock(DEFAULT_VSOCK_PORT));

    let disk = dax_disk.map(|dev| {
        let options = guest_disk::Options { dax: true, discard: true, read_only };
        let mounted = guest_disk::prepare()
            .and_then(|()| guest_disk::GuestDisk::mount(&dev, &root_path, options));
        mounted.unwrap_or_else(|err| {
            eprintln!("cladefs-9pd: {} -> {}: {err}", dev.display(), root_path.display());
            std::process::exit(1);
        })
    });
    if disk.is_some() && shutdown_vsock.is_none() {
        shutdown_vsock = Some(DEFAULT_SHUTDOWN_VSOCK_PORT);
    }

    let stop = Arc::new(AtomicBool::new(false));
    install_signal_handlers(Arc::clone(&stop));

    let shutdown_rx = if let Some(ctrl_port) = shutdown_vsock {
        let ctrl_fd = match bind_vsock(ctrl_port) {
            Ok(fd) => fd,
            Err(err) => {
                eprintln!("cladefs-9pd: bind shutdown vsock:{ctrl_port}: {err}");
                std::process::exit(1);
            }
        };
        let (tx, rx) = mpsc::channel::<std::fs::File>();
        let stop_ctrl = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("cladefs-9p-shutdown".into())
            .spawn(move || {
                while !stop_ctrl.load(Ordering::Acquire) {
                    let mut pfd =
                        libc::pollfd { fd: ctrl_fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                    // SAFETY: valid single-element `pollfd`.
                    let n = unsafe { libc::poll(&mut pfd, 1, 100) };
                    if n <= 0 {
                        continue;
                    }
                    // SAFETY: accepting control connection with `SOCK_CLOEXEC`.
                    let cfd = unsafe {
                        libc::accept4(
                            ctrl_fd.as_raw_fd(),
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                            libc::SOCK_CLOEXEC,
                        )
                    };
                    if cfd >= 0 {
                        // SAFETY: newly accepted valid socket FD.
                        let file = unsafe { std::fs::File::from_raw_fd(cfd) };
                        // Main thread may already be exiting on a signal.
                        let _ = tx.send(file);
                        stop_ctrl.store(true, Ordering::Release);
                        break;
                    }
                }
            })
            .expect("spawn shutdown listener");
        Some(rx)
    } else {
        None
    };

    let export = match ExportRoot::open(&root_path, Config { read_only, ..Default::default() }) {
        Ok(e) => Arc::new(e),
        Err(err) => {
            eprintln!("cladefs-9pd: open root {}: {err}", root_path.display());
            std::process::exit(1);
        }
    };

    let listener_fd: OwnedFd = match listen {
        Listen::Vsock(port) => match bind_vsock(port) {
            Ok(fd) => {
                eprintln!("cladefs-9pd: ready vsock:{port} root={}", root_path.display());
                fd
            }
            Err(err) => {
                eprintln!("cladefs-9pd: bind vsock:{port}: {err}");
                std::process::exit(1);
            }
        },
        Listen::Unix(path) => {
            // Cleanup only. The path may already be gone.
            let _ = std::fs::remove_file(&path);
            match UnixListener::bind(&path) {
                Ok(l) => {
                    eprintln!(
                        "cladefs-9pd: ready unix:{} root={}",
                        path.display(),
                        root_path.display()
                    );
                    OwnedFd::from(l)
                }
                Err(err) => {
                    eprintln!("cladefs-9pd: bind unix:{}: {err}", path.display());
                    std::process::exit(1);
                }
            }
        }
        Listen::Tcp(addr) => match TcpListener::bind(&addr) {
            Ok(l) => {
                let bound = l.local_addr().map(|a| a.to_string()).unwrap_or(addr);
                eprintln!("cladefs-9pd: ready tcp:{bound} root={}", root_path.display());
                OwnedFd::from(l)
            }
            Err(err) => {
                eprintln!("cladefs-9pd: bind tcp:{addr}: {err}");
                std::process::exit(1);
            }
        },
    };

    if let Err(err) = serve_listener(export, listener_fd, Arc::clone(&stop)) {
        eprintln!("cladefs-9pd: serve failed: {err}");
        std::process::exit(1);
    }

    if let Some(disk) = disk {
        let unmounted = disk.unmount();
        if let Err(err) = &unmounted {
            eprintln!("cladefs-9pd: umount {} failed: {err}", root_path.display());
        }
        if let Some(rx) = shutdown_rx
            && let Ok(mut ctrl) = rx.try_recv()
        {
            let reply = match &unmounted {
                Ok(()) => "OK\n".to_owned(),
                Err(err) => format!("ERR:{}\n", err.raw_os_error().unwrap_or(libc::EIO)),
            };
            // Best-effort shutdown status reply; host may already have closed the control socket.
            let _ = ctrl.write_all(reply.as_bytes());
            // Best-effort flush of shutdown status reply.
            let _ = ctrl.flush();
        }
        // As PID 1 inside `unkernel`, park after replying so the kernel never panics on PID-1
        // exit before the host reads `"OK\n"` and stops the VM (committing final dirty DAX pages).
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
    }
}

fn usage(msg: &str) -> ! {
    eprintln!("cladefs-9pd: {msg}");
    eprintln!(
        "usage: cladefs-guest 9pd --root DIR [--dax-disk DEV] [--vsock PORT | --unix PATH | --tcp ADDR] [--shutdown-vsock PORT] [--read-only]"
    );
    std::process::exit(2);
}

fn install_signal_handlers(stop: std::sync::Arc<std::sync::atomic::AtomicBool>) {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};

    static STOP_FLAG: OnceLock<std::sync::Arc<AtomicBool>> = OnceLock::new();
    // The first signal handler owns the stop flag.
    let _ = STOP_FLAG.set(stop);

    extern "C" fn on_signal(_sig: libc::c_int) {
        if let Some(flag) = STOP_FLAG.get() {
            flag.store(true, Ordering::Release);
        }
    }

    // SAFETY: installing a simple async-signal-safe atomic store handler for SIGTERM/SIGINT.
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}
