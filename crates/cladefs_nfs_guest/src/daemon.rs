// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `cladefs-guest nfsd`: the in-guest Linux `knfsd` NFSv4 controller for `cladefsd`'s `ServeNfs`
//! exports (board 16074), a subcommand of the fused guest program.
//!
//! Usage:
//!   `cladefs-guest nfsd --root DIR [--dax-disk DEV] [--port PORT] [--vsock PORT] [--shutdown-vsock PORT] [--threads N] [--read-only]`

/// The daemon, given its arguments (those after `cladefs-guest nfsd`).
pub fn run(args: impl IntoIterator<Item = String>) {
    use crate::knfsd::{Config, run};
    use crate::{
        DEFAULT_NFS_PORT, DEFAULT_NFS_THREADS, DEFAULT_SHUTDOWN_VSOCK_PORT, DEFAULT_VSOCK_PORT,
    };
    use std::io::Write as _;
    use std::net::{Ipv4Addr, Shutdown, SocketAddrV4, TcpStream};
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};

    let mut root: Option<PathBuf> = None;
    let mut dax_disk: Option<PathBuf> = None;
    let mut port: u16 = DEFAULT_NFS_PORT;
    let mut vsock_port: Option<u32> = None;
    let mut shutdown_vsock: Option<u32> = None;
    let mut threads: u16 = DEFAULT_NFS_THREADS;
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
            "--port" => {
                port = args
                    .next()
                    // Invalid numeric input follows the same path as an omitted option.
                    .and_then(|s| s.parse().ok())
                    .unwrap_or_else(|| usage("invalid --port PORT"));
            }
            "--vsock" => {
                vsock_port = Some(
                    args.next()
                        // Invalid numeric input follows the same path as an omitted option.
                        .and_then(|s| s.parse().ok())
                        .unwrap_or_else(|| usage("invalid --vsock PORT")),
                );
            }
            "--shutdown-vsock" => {
                shutdown_vsock = Some(
                    args.next()
                        // Invalid numeric input follows the same path as an omitted option.
                        .and_then(|s| s.parse().ok())
                        .unwrap_or_else(|| usage("invalid --shutdown-vsock PORT")),
                );
            }
            "--threads" => {
                threads = args
                    .next()
                    // Invalid numeric input follows the same path as an omitted option.
                    .and_then(|s| s.parse().ok())
                    .unwrap_or_else(|| usage("invalid --threads N"));
            }
            "--read-only" | "--ro" => {
                read_only = true;
            }
            "-h" | "--help" => {
                eprintln!(
                    "usage: cladefs-guest nfsd --root DIR [--dax-disk DEV] [--port PORT] [--vsock PORT] [--shutdown-vsock PORT] [--threads N] [--read-only]"
                );
                std::process::exit(0);
            }
            other => usage(&format!("unknown argument: {other}")),
        }
    }

    let root_path = root.unwrap_or_else(|| usage("missing --root DIR"));

    let disk = dax_disk.map(|dev| {
        mount_disk_and_loopback(&dev, &root_path, read_only).unwrap_or_else(|err| {
            eprintln!("cladefs-nfsd: {} -> {}: {err}", dev.display(), root_path.display());
            std::process::exit(1);
        })
    });
    if disk.is_some() {
        vsock_port.get_or_insert(DEFAULT_VSOCK_PORT);
        shutdown_vsock.get_or_insert(DEFAULT_SHUTDOWN_VSOCK_PORT);
    }

    let mut cfg = Config::new(root_path.clone());
    cfg.port = port;
    cfg.threads = threads;
    cfg.read_only = read_only;

    let stop = Arc::new(AtomicBool::new(false));
    install_signal_handlers(Arc::clone(&stop));

    // Bind the vsock->loopback bridge BEFORE starting knfsd so once knfsd prints `ready`,
    // host connections to `vsock:<port>` are immediately accepted and forwarded to 127.0.0.1:<port>.
    let bridge_handle = if let Some(vport) = vsock_port {
        let vfd = match bind_vsock(vport) {
            Ok(fd) => fd,
            Err(err) => {
                eprintln!("cladefs-nfsd: bind vsock:{vport}: {err}");
                std::process::exit(1);
            }
        };
        let stop_bridge = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("cladefs-nfs-vsock-bridge".into())
            .spawn(move || {
                run_vsock_tcp_bridge(vfd, port, stop_bridge);
            })
            .expect("spawn vsock-tcp bridge");
        Some(handle)
    } else {
        None
    };

    let shutdown_rx = if let Some(ctrl_port) = shutdown_vsock {
        let ctrl_fd = match bind_vsock(ctrl_port) {
            Ok(fd) => fd,
            Err(err) => {
                eprintln!("cladefs-nfsd: bind shutdown vsock:{ctrl_port}: {err}");
                std::process::exit(1);
            }
        };
        let (tx, rx) = mpsc::channel::<std::fs::File>();
        let stop_ctrl = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("cladefs-nfs-shutdown".into())
            .spawn(move || {
                while !stop_ctrl.load(Ordering::Acquire) {
                    let mut pfd =
                        libc::pollfd { fd: ctrl_fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                    let n = unsafe { libc::poll(&mut pfd, 1, 100) };
                    if n <= 0 {
                        continue;
                    }
                    let cfd = unsafe {
                        libc::accept4(
                            ctrl_fd.as_raw_fd(),
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                            libc::SOCK_CLOEXEC,
                        )
                    };
                    if cfd >= 0 {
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

    let run_res = run(&cfg, Arc::clone(&stop));
    stop.store(true, Ordering::Release);
    if let Some(h) = bridge_handle {
        // Joining for teardown; a panicked bridge thread has already stopped.
        let _ = h.join();
    }

    if let Some(disk) = disk {
        let unmounted = disk.unmount();
        if let Err(err) = &unmounted {
            eprintln!("cladefs-nfsd: umount {} failed: {err}", root_path.display());
        }
        if let Some(rx) = shutdown_rx
            && let Ok(mut ctrl) = rx.try_recv()
        {
            let reply = match (&run_res, &unmounted) {
                (Ok(()), Ok(())) => "OK\n".to_owned(),
                (_, Err(err)) => format!("ERR:{}\n", err.raw_os_error().unwrap_or(libc::EIO)),
                (Err(err), Ok(())) => format!("ERR:{err}\n"),
            };
            // Best-effort shutdown status reply; host may already have closed the control socket.
            let _ = ctrl.write_all(reply.as_bytes());
            // Best-effort flush of shutdown status reply.
            let _ = ctrl.flush();
        }
        if unsafe { libc::getpid() } == 1 {
            loop {
                unsafe {
                    libc::pause();
                }
            }
        }
        if run_res.is_err() || unmounted.is_err() {
            std::process::exit(1);
        }
    } else if let Err(err) = run_res {
        eprintln!("cladefs-nfsd: {err}");
        std::process::exit(1);
    }

    fn run_vsock_tcp_bridge(listener: OwnedFd, nfs_port: u16, stop: Arc<AtomicBool>) {
        let target = SocketAddrV4::new(Ipv4Addr::LOCALHOST, nfs_port);
        while !stop.load(Ordering::Acquire) {
            let mut pfd =
                libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let n = unsafe { libc::poll(&mut pfd, 1, 100) };
            if n <= 0 {
                continue;
            }
            let cfd = unsafe {
                libc::accept4(
                    listener.as_raw_fd(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    libc::SOCK_CLOEXEC,
                )
            };
            if cfd < 0 {
                continue;
            }
            // SAFETY: `cfd` is a freshly accepted AF_VSOCK socket.
            let vsock_file = unsafe { std::fs::File::from_raw_fd(cfd) };
            // Dropping `vsock_file` on spawn failure closes the connection so the client sees EOF.
            let _ = std::thread::Builder::new().name("cladefs-nfs-conn".into()).spawn(move || {
                let Ok(tcp) = TcpStream::connect(target) else {
                    return;
                };
                // Socket tuning hint only; connection remains usable.
                let _ = tcp.set_nodelay(true);
                let Ok(mut tcp_rd) = tcp.try_clone() else {
                    return;
                };
                let mut tcp_wr = tcp;
                let Ok(mut vsock_wr) = vsock_file.try_clone() else {
                    return;
                };
                let mut vsock_rd = vsock_file;
                let vfd_wr = vsock_wr.as_raw_fd();
                let t = std::thread::spawn(move || {
                    // Proxy stops on EOF or peer reset; half-close propagates closure below.
                    let _ = std::io::copy(&mut vsock_rd, &mut tcp_wr);
                    // Peer may already be disconnected during proxy teardown.
                    let _ = tcp_wr.shutdown(Shutdown::Write);
                });
                // Proxy stops on EOF or peer reset; half-close propagates closure below.
                let _ = std::io::copy(&mut tcp_rd, &mut vsock_wr);
                // SAFETY: `vfd_wr` is open while `vsock_wr` is in scope; peer may already be gone.
                unsafe {
                    libc::shutdown(vfd_wr, libc::SHUT_WR);
                }
                // Joining proxy pump on teardown; a panicked pump has already exited.
                let _ = t.join();
            });
        }
    }
}

fn bind_vsock(port: u32) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};

    let fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut addr: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
    addr.svm_cid = libc::VMADDR_CID_ANY;
    addr.svm_port = port;
    if unsafe {
        libc::bind(
            owned.as_raw_fd(),
            (&raw const addr).cast(),
            size_of::<libc::sockaddr_vm>() as libc::socklen_t,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::listen(owned.as_raw_fd(), 64) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(owned)
}

fn bring_up_loopback() -> std::io::Result<()> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};

    let raw = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let sock = unsafe { OwnedFd::from_raw_fd(raw) };

    let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
    ifr.ifr_name[0] = b'l' as libc::c_char;
    ifr.ifr_name[1] = b'o' as libc::c_char;

    let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    sa.sin_family = libc::AF_INET as libc::sa_family_t;
    sa.sin_addr.s_addr = u32::from(std::net::Ipv4Addr::LOCALHOST).to_be();
    // SAFETY: copying `sockaddr_in` into `ifr_ifru.ifru_addr` (`sockaddr` has same 16-byte size).
    unsafe {
        std::ptr::copy_nonoverlapping(
            (&raw const sa).cast::<u8>(),
            (&raw mut ifr.ifr_ifru.ifru_addr).cast::<u8>(),
            size_of::<libc::sockaddr_in>(),
        );
    }
    if unsafe { libc::ioctl(sock.as_raw_fd(), libc::SIOCSIFADDR as _, &mut ifr) } != 0 {
        return Err(std::io::Error::last_os_error());
    }

    let mut mask: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    mask.sin_family = libc::AF_INET as libc::sa_family_t;
    mask.sin_addr.s_addr = u32::from(std::net::Ipv4Addr::new(255, 0, 0, 0)).to_be();
    unsafe {
        std::ptr::copy_nonoverlapping(
            (&raw const mask).cast::<u8>(),
            (&raw mut ifr.ifr_ifru.ifru_netmask).cast::<u8>(),
            size_of::<libc::sockaddr_in>(),
        );
    }
    if unsafe { libc::ioctl(sock.as_raw_fd(), libc::SIOCSIFNETMASK as _, &mut ifr) } != 0 {
        return Err(std::io::Error::last_os_error());
    }

    if unsafe { libc::ioctl(sock.as_raw_fd(), libc::SIOCGIFFLAGS as _, &mut ifr) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    unsafe {
        ifr.ifr_ifru.ifru_flags |= (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
    }
    if unsafe { libc::ioctl(sock.as_raw_fd(), libc::SIOCSIFFLAGS as _, &mut ifr) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Mounts what the kernel's NFS server needs beside its disk, brings up the loopback interface it
/// is reached over, and mounts the disk.
fn mount_disk_and_loopback(
    dev: &std::path::Path,
    root: &std::path::Path,
    read_only: bool,
) -> std::io::Result<guest_disk::GuestDisk> {
    guest_disk::prepare()?;
    let flags = libc::MS_NODEV | libc::MS_NOEXEC | libc::MS_NOSUID;
    guest_disk::mount_pseudo("sysfs", std::path::Path::new("/sys"), flags)?;
    bring_up_loopback()?;
    let options = guest_disk::Options { dax: true, discard: true, read_only };
    guest_disk::GuestDisk::mount(dev, root, options)
}

fn usage(msg: &str) -> ! {
    eprintln!("cladefs-nfsd: {msg}");
    eprintln!(
        "usage: cladefs-guest nfsd --root DIR [--dax-disk DEV] [--port PORT] [--vsock PORT] [--shutdown-vsock PORT] [--threads N] [--read-only]"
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
