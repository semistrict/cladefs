// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The guest agent as the guest's init, under cladefs's Firecracker, which has no init of its own:
//! it sets the guest up as libkrun's init did before it runs the agent, and resets
//! the VM, which ends it, once the test is done.
//!
//! The guest's only console is the VMM's serial port, which carries the agent's standard output,
//! between `STDOUT_START` and `STDOUT_END`, its standard error, between `STDERR_START` and
//! `STDERR_END`, and what the kernel says, which the host splits apart (`vm`), so that the output
//! stays the test's alone.

use nix::libc;
use std::ffi::CStr;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::mpsc;
use std::time::Duration;

use crate::{AGENT_EXIT_FAILED, AGENT_EXIT_OK, STDERR_END, STDERR_START, STDOUT_END, STDOUT_START};

/// The guest, set up: the console, and what forwards the agent's output to it.
pub struct Init {
    console: File,
    /// Say the forwarders have forwarded all there was.
    forwarded: Vec<mpsc::Receiver<()>>,
}

/// Mounts what libkrun's init mounts, has the console pass the test's output as it is written,
/// and forwards the agent's output there, framed.
pub fn set_up() -> Init {
    const NOEXEC: libc::c_ulong = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    let mounts: [(&CStr, &CStr, &CStr, libc::c_ulong); 6] = [
        // The kernel mounts it itself where it is configured to.
        (c"devtmpfs", c"/dev", c"devtmpfs", libc::MS_RELATIME),
        (c"proc", c"/proc", c"proc", NOEXEC | libc::MS_RELATIME),
        (c"sysfs", c"/sys", c"sysfs", NOEXEC | libc::MS_RELATIME),
        (c"cgroup2", c"/sys/fs/cgroup", c"cgroup2", NOEXEC | libc::MS_RELATIME),
        (c"devpts", c"/dev/pts", c"devpts", libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_RELATIME),
        (c"tmpfs", c"/dev/shm", c"tmpfs", NOEXEC | libc::MS_RELATIME),
    ];
    for (source, target, fstype, flags) in mounts {
        // SAFETY: Plain system calls on NUL-terminated strings.
        unsafe {
            libc::mkdir(target.as_ptr(), 0o755);
            if libc::mount(
                source.as_ptr(),
                target.as_ptr(),
                fstype.as_ptr(),
                flags,
                std::ptr::null(),
            ) < 0
                && std::io::Error::last_os_error().raw_os_error() != Some(libc::EBUSY)
            {
                eprintln!("mount({target:?}): {}", std::io::Error::last_os_error());
            }
        }
    }
    // The kernel gives init no PATH.
    if std::env::var_os("PATH").is_none() {
        // SAFETY: The agent has no other threads yet.
        unsafe {
            std::env::set_var(
                "PATH",
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            )
        };
    }
    // The console turns "\n" into "\r\n", but the host compares the output byte for byte.
    // SAFETY: termios is plain data, which tcgetattr fills.
    unsafe {
        let mut termios: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(libc::STDOUT_FILENO, &mut termios) == 0 {
            termios.c_oflag &= !libc::OPOST;
            libc::tcsetattr(libc::STDOUT_FILENO, libc::TCSANOW, &termios);
        }
    }
    // The workload's output goes through pipes, as libkrun's init has it, so that programs that
    // act differently on a terminal, such as fio, do not.
    // SAFETY: Duplicates the console, which the copy owned below refers to.
    let console = unsafe {
        let console = libc::fcntl(libc::STDOUT_FILENO, libc::F_DUPFD_CLOEXEC, 0);
        assert!(console >= 0, "dup: {}", std::io::Error::last_os_error());
        File::from(OwnedFd::from_raw_fd(console))
    };
    let forwarded = vec![
        forward(libc::STDOUT_FILENO, (STDOUT_START, STDOUT_END), &console),
        forward(libc::STDERR_FILENO, (STDERR_START, STDERR_END), &console),
    ];
    say_boot(&console);
    start_watchdog();
    Init { console, forwarded }
}

/// cladefs: says on the console, beside the kernel's messages, how long the guest took to boot: its
/// kernel from its start to running init, as the kernel's log has it, and the guest to here, the
/// agent set up, by CLOCK_BOOTTIME, as `cladefs: boot kernel_ns=K agent_ns=A` (TASK-267 compared
/// virtio-PCI's boot with MMIO's by it).
fn say_boot(mut console: &File) {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: A plain system call, which fills `now`.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut now) } != 0 {
        return;
    }
    let agent = now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64;
    let kernel = crate::kernel_log::init_started_ns()
        .map_or_else(|| "unknown".to_owned(), |ns| ns.to_string());
    let _ = writeln!(console, "cladefs: boot kernel_ns={kernel} agent_ns={agent}");
}

/// cladefs: says where the guest is stuck if the test still runs [`crate::GUEST_WATCHDOG`] seconds
/// after the agent starts, shortly before the runner kills it: its stacks
/// ([`crate::kernel_log::stacks`]), on standard error, once.
fn start_watchdog() {
    let Some(secs) = std::env::var(crate::GUEST_WATCHDOG).ok().and_then(|secs| secs.parse().ok())
    else {
        return;
    };
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(secs));
        eprintln!("watchdog: still running after {secs} s: the guest's stacks follow");
        eprint!("{}", crate::kernel_log::stacks().concat());
    });
}

/// Makes `fd` a pipe, which the agent's children inherit, and forwards what is written to it to
/// the console, a write at a time, each between `frame`'s bytes. Returns what says it is all
/// forwarded.
fn forward(fd: libc::c_int, (start, end): (u8, u8), console: &File) -> mpsc::Receiver<()> {
    let mut fds = [0; 2];
    // SAFETY: Plain system calls; the read end is owned below.
    let pipe = unsafe {
        assert_eq!(libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC), 0);
        assert_eq!(libc::dup2(fds[1], fd), fd);
        libc::close(fds[1]);
        File::from(OwnedFd::from_raw_fd(fds[0]))
    };
    let mut console = console.try_clone().expect("dup the console");
    let (done, forwarded) = mpsc::channel();
    std::thread::spawn(move || {
        let mut pipe = pipe;
        let mut buffer = vec![0; 4096];
        let mut framed = Vec::with_capacity(buffer.len() + 2);
        loop {
            let n = match pipe.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            framed.clear();
            framed.push(start);
            framed.extend_from_slice(&buffer[..n]);
            framed.push(end);
            // One write, which the other forwarder's cannot come in the middle of.
            if console.write_all(&framed).is_err() {
                break;
            }
        }
        let _ = done.send(());
    });
    forwarded
}

/// cladefs: the console, opened anew: for a process the agent's pipes and forwarders may not serve
/// (`say`, `crash`).
fn console() -> File {
    use std::os::unix::fs::OpenOptionsExt;
    File::options()
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open("/dev/console")
        .expect("open the console")
}

/// cladefs: says `line` on the console as the agent's standard output, in a frame of its own, one
/// write: from a process whose agent's forwarders may be stuck, as a crash test's stopping one
/// (TASK-119.16). Its frame comes between the forwarders', which may end mid-line: hence a line
/// begun anew.
pub fn say(line: &str) {
    say_to(&mut console(), (STDOUT_START, STDOUT_END), line);
}

fn say_to(console: &mut File, (start, end): (u8, u8), line: &str) {
    let framed = [&[start, b'\n'], line.as_bytes(), &[b'\n', end]].concat();
    console.write_all(&framed).expect("write to the console");
}

/// cladefs: [`say`]s `line`, which has left the guest once this returns: the agent's standard
/// output waits in its pipe and the console, which a VM stopping loses, though what follows the
/// line reached the cell (a crash soak's repeat 21 of 50, 2026-10-31).
pub fn say_out(line: &str) {
    say_drained((STDOUT_START, STDOUT_END), line);
}

/// cladefs: [`say_out`], but as the agent's standard error: for a process about to [`crash`], whose
/// standard error's pipe the VM stopping would lose.
pub fn complain_out(text: &str) {
    say_drained((STDERR_START, STDERR_END), text);
}

fn say_drained(frame: (u8, u8), text: &str) {
    let mut console = console();
    say_to(&mut console, frame, text);
    // SAFETY: A plain system call.
    assert_eq!(
        unsafe { libc::tcdrain(console.as_raw_fd()) },
        0,
        "tcdrain: {}",
        std::io::Error::last_os_error()
    );
}

/// cladefs: resets the VM at once, without syncing, as a crash does, once the console has passed
/// what was written to it: the last lines came out in the midst of the reset's kernel messages
/// otherwise, and a crash test missed the line it looked for (TASK-119.16, GCE r215, r221).
pub fn crash() -> ! {
    // SAFETY: Plain system calls.
    unsafe {
        assert_eq!(
            libc::tcdrain(console().as_raw_fd()),
            0,
            "tcdrain: {}",
            std::io::Error::last_os_error()
        );
        libc::reboot(libc::RB_AUTOBOOT);
    }
    panic!("reboot: {}", std::io::Error::last_os_error());
}

impl Init {
    /// Resets the VM, which ends it, once the test's output has reached the host, recording
    /// whether the guest agent returned cleanly (`ok`) unframed on the console so the host can
    /// reject panics or early kernel reboots even when Firecracker exits 0 (board 19608).
    pub fn reset(mut self, ok: bool) -> ! {
        let _ = std::io::stdout().flush();
        // The forwarders forward all there is once nothing has the pipes open, which a process
        // the test left running may still.
        // SAFETY: Closes the agent's output, which nothing uses from now on.
        unsafe {
            libc::close(libc::STDOUT_FILENO);
            libc::close(libc::STDERR_FILENO);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        for forwarded in &self.forwarded {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let _ = forwarded.recv_timeout(left);
        }
        let marker = if ok { AGENT_EXIT_OK } else { AGENT_EXIT_FAILED };
        let _ = writeln!(self.console, "\n{marker}");
        // SAFETY: Plain system calls.
        unsafe {
            // What the test wrote reaches the host's storage, as libkrun's init has it.
            libc::sync();
            libc::tcdrain(self.console.as_raw_fd());
            libc::reboot(libc::RB_AUTOBOOT);
        }
        panic!("reboot: {}", std::io::Error::last_os_error());
    }
}
