// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Passing descriptors with the first bytes of a Unix stream frame.

// Memory-backend descriptors are host memfds outside the simulation.
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

/// The extent protocol retries interrupted calls here. The memory backend returns control
/// to its caller on every interruption so nonblocking calls can check their deadline.
#[derive(Clone, Copy)]
enum Protocol {
    Extent,
    Memory,
}

/// cladefs: what every `sendmsg` of a connection's asks: that a connection whose other end went
/// fail it (`EPIPE`) rather than signal the process (`SIGPIPE`), which ends one that doesn't
/// ignore it; on macOS, which has no such flag, the socket says so once ([`crate::wire::no_sigpipe`]).
#[cfg(target_os = "linux")]
const SEND_FLAGS: libc::c_int = libc::MSG_NOSIGNAL;
#[cfg(not(target_os = "linux"))]
const SEND_FLAGS: libc::c_int = 0;

/// cladefs: what every `recvmsg` of a connection's asks: its descriptors close-on-exec as they
/// come, on Linux; on macOS each once it came ([`recv`]).
#[cfg(target_os = "linux")]
const RECEIVE_FLAGS: libc::c_int = libc::MSG_CMSG_CLOEXEC;
#[cfg(not(target_os = "linux"))]
const RECEIVE_FLAGS: libc::c_int = 0;

/// cladefs: has the descriptor `fd`, just received, close on exec (macOS: [`recv`]).
#[cfg(not(target_os = "linux"))]
fn close_on_exec(fd: RawFd) -> io::Result<()> {
    fail::fail_point!("scm::close_on_exec", |_| Err(io::Error::from_raw_os_error(libc::EIO)));
    // SAFETY: Sets a flag of a descriptor this process owns.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Applies `set` (close-on-exec) to every descriptor in `owned`. Because every installed
/// descriptor is already owned before the loop begins, any failure drops and closes them all
/// (boards 17925, 17932).
#[cfg(any(not(target_os = "linux"), test))]
fn mark_close_on_exec(
    owned: Vec<OwnedFd>,
    mut set: impl FnMut(RawFd) -> io::Result<()>,
) -> io::Result<Vec<OwnedFd>> {
    for fd in &owned {
        set(fd.as_raw_fd())?;
    }
    Ok(owned)
}

/// Takes ownership of every `SCM_RIGHTS` descriptor in `msg` before any fallible step runs so no
/// installed descriptor can leak if a later step fails (boards 17925, 17932).
///
/// # Safety
/// `msg` must have been populated by a successful `recvmsg` call whose control buffer is still
/// alive.
unsafe fn take_received_fds(msg: &libc::msghdr) -> Vec<OwnedFd> {
    let mut owned = Vec::new();
    let control_end = (msg.msg_control as usize).saturating_add(msg.msg_controllen as usize);
    // SAFETY: The kernel filled in `msg`'s control buffer, which the macros walk.
    let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(msg) };
    while !cmsg.is_null() {
        // SAFETY: `cmsg` is a valid control message header within `msg.msg_control`.
        unsafe {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(cmsg);
                // Clamp to `msg.msg_controllen` so a truncated `SCM_RIGHTS` header on macOS
                // (`MSG_CTRUNC`) never reads past the kernel-populated region into unused buffer
                // slots (board 19203).
                let cmsg_end =
                    (cmsg as usize).saturating_add((*cmsg).cmsg_len as usize).min(control_end);
                let data_bytes = cmsg_end.saturating_sub(data as usize);
                let count = data_bytes / size_of::<RawFd>();
                let data = data.cast::<RawFd>();
                for index in 0..count {
                    let raw = std::ptr::read_unaligned(data.add(index));
                    if raw >= 0 {
                        owned.push(OwnedFd::from_raw_fd(raw));
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(msg, cmsg);
        }
    }
    owned
}

/// Send the first available bytes of an extent message or batch, with its descriptors.
pub fn send(
    stream: &UnixStream,
    parts: &[&[u8]],
    fds: &[BorrowedFd<'_>],
    nonblocking: bool,
) -> io::Result<usize> {
    assert!(fds.len() <= crate::wire::MAX_FDS, "too many descriptors for a message");
    let mut iov: Vec<libc::iovec> = (parts.iter())
        .map(|part| libc::iovec { iov_base: part.as_ptr() as *mut _, iov_len: part.len() })
        .collect();
    let flags = SEND_FLAGS | if nonblocking { libc::MSG_DONTWAIT } else { 0 };
    send_iov(stream, &mut iov, fds.iter().map(AsRawFd::as_raw_fd), flags, Protocol::Extent)
}

pub(crate) fn send_memory(
    stream: &UnixStream,
    bytes: &[u8],
    fds: &[RawFd],
    flags: libc::c_int,
) -> io::Result<usize> {
    assert!(fds.len() <= crate::memory_backend::MAX_FDS, "{} descriptors in a frame", fds.len());
    #[cfg(not(target_os = "macos"))]
    let flags = flags | libc::MSG_NOSIGNAL;
    let mut iov = [libc::iovec { iov_base: bytes.as_ptr() as *mut _, iov_len: bytes.len() }];
    send_iov(stream, &mut iov, fds.iter().copied(), flags, Protocol::Memory)
}

fn send_iov(
    stream: &UnixStream,
    iov: &mut [libc::iovec],
    fds: impl ExactSizeIterator<Item = RawFd>,
    flags: libc::c_int,
    protocol: Protocol,
) -> io::Result<usize> {
    let len = (fds.len() * size_of::<RawFd>()) as u32;
    // SAFETY: CMSG_SPACE only computes a size.
    let space = unsafe { libc::CMSG_SPACE(len) } as usize;
    // Fill with `0xff` (-1 as `RawFd`) so an unpopulated slot can never alias fd 0 (stdin).
    let mut control = vec![0xffu8; space];
    // SAFETY: A zeroed msghdr is a valid empty one.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = iov.as_mut_ptr();
    msg.msg_iovlen = iov.len() as _;
    if len != 0 {
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        // SAFETY: `msg`'s control buffer has room for one header and the descriptors.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(len) as _;
            let data = libc::CMSG_DATA(cmsg).cast::<RawFd>();
            for (index, fd) in fds.enumerate() {
                std::ptr::write_unaligned(data.add(index), fd);
            }
        }
    }
    #[cfg(target_os = "macos")]
    if matches!(protocol, Protocol::Memory) {
        let on: libc::c_int = 1;
        // SAFETY: Sets an option of the stream's socket from `on`, which outlives the call.
        let set = unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&raw const on).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if set < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    loop {
        // SAFETY: `msg` points at live buffers for the call.
        let sent = unsafe { libc::sendmsg(stream.as_raw_fd(), &msg, flags) };
        if sent >= 0 {
            return Ok(sent as usize);
        }
        let err = io::Error::last_os_error();
        if matches!(protocol, Protocol::Memory) || err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Receive bytes and descriptors for the extent protocol.
pub fn recv(
    stream: &UnixStream,
    bytes: &mut [u8],
    nonblocking: bool,
) -> io::Result<(usize, Vec<OwnedFd>)> {
    let flags = RECEIVE_FLAGS | if nonblocking { libc::MSG_DONTWAIT } else { 0 };
    receive(stream, bytes, flags, Protocol::Extent, crate::wire::MAX_FDS)
}

pub(crate) fn recv_memory(
    stream: &UnixStream,
    bytes: &mut [u8],
    flags: libc::c_int,
) -> io::Result<(usize, Vec<File>)> {
    #[cfg(not(target_os = "macos"))]
    let flags = flags | libc::MSG_CMSG_CLOEXEC;
    receive(stream, bytes, flags, Protocol::Memory, crate::memory_backend::MAX_FDS)
}

/// Receives what of `bytes` one `recvmsg` does, and the descriptors that came with them.
/// cladefs: each close-on-exec: as it comes on Linux (`MSG_CMSG_CLOEXEC`); on macOS, which has no
/// such flag, once it came, a moment in which a thread of this process's forking and executing
/// another program would leak it to that program.
fn receive<F: From<OwnedFd>>(
    stream: &UnixStream,
    bytes: &mut [u8],
    flags: libc::c_int,
    protocol: Protocol,
    max_fds: usize,
) -> io::Result<(usize, Vec<F>)> {
    let mut iov = libc::iovec { iov_base: bytes.as_mut_ptr().cast(), iov_len: bytes.len() };
    // SAFETY: CMSG_SPACE only computes a size.
    let space = unsafe { libc::CMSG_SPACE((max_fds * size_of::<RawFd>()) as u32) } as usize;
    // Fill with `0xff` (-1 as `RawFd`) so an unpopulated slot can never alias fd 0 (stdin).
    let mut control = vec![0xffu8; space];
    // SAFETY: A zeroed msghdr is a valid empty one.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    let received = loop {
        if matches!(protocol, Protocol::Memory) {
            fail::fail_point!("scm::recv_memory_eintr", |_| {
                Err(io::Error::from_raw_os_error(libc::EINTR))
            });
        }
        // SAFETY: `msg` points at live buffers for the call.
        let received = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut msg, flags) };
        if received >= 0 {
            break received as usize;
        }
        let err = io::Error::last_os_error();
        if matches!(protocol, Protocol::Memory) || err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    };
    // SAFETY: `recvmsg` succeeded and populated `msg`'s control buffer (`control` is still alive).
    let owned = unsafe { take_received_fds(&msg) };
    if msg.msg_flags & libc::MSG_CTRUNC != 0 {
        drop(owned);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SCM_RIGHTS control message truncated (MSG_CTRUNC)",
        ));
    }
    #[cfg(not(target_os = "linux"))]
    let owned = mark_close_on_exec(owned, close_on_exec)?;
    let fds = owned.into_iter().map(F::from).collect();
    Ok((received, fds))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    #[cfg(not(target_os = "linux"))]
    use std::os::fd::AsFd;

    fn pipe_pair() -> (OwnedFd, File) {
        let mut fds = [0 as RawFd; 2];
        // SAFETY: `fds` has space for two descriptors.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: `pipe` just created both descriptors.
        unsafe { (OwnedFd::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) }
    }

    fn write_end_closed(writer: &mut File) -> bool {
        #[cfg(target_os = "macos")]
        {
            let on: libc::c_int = 1;
            // SAFETY: Setting `F_SETNOSIGPIPE` on a pipe descriptor this test owns.
            unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_SETNOSIGPIPE, on) };
        }
        let mut pfd = libc::pollfd { fd: writer.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
        // SAFETY: `pfd` points to a single valid `pollfd`.
        let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
        if ready > 0 && (pfd.revents & (libc::POLLERR | libc::POLLHUP)) != 0 {
            return true;
        }
        matches!(writer.write(b"x"), Err(err) if err.kind() == io::ErrorKind::BrokenPipe)
    }

    #[test]
    fn mark_close_on_exec_closes_all_descriptors_on_first_failure() {
        let (r1, mut w1) = pipe_pair();
        let (r2, mut w2) = pipe_pair();
        let mut calls = 0usize;
        let err = mark_close_on_exec(vec![r1, r2], |_| {
            calls += 1;
            Err(io::Error::from_raw_os_error(libc::EIO))
        })
        .expect_err("failure on first descriptor must propagate");
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        assert_eq!(calls, 1);
        assert!(write_end_closed(&mut w1), "first descriptor must be closed on failure");
        assert!(write_end_closed(&mut w2), "second descriptor must be closed on failure");
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn receive_closes_all_descriptors_when_close_on_exec_fails() {
        let _scenario = fail::FailScenario::setup();
        let (tx, rx) = UnixStream::pair().unwrap();

        // Extent protocol: fail fcntl on the first of two descriptors; neither may leak (board 17932).
        let (r1, mut w1) = pipe_pair();
        let (r2, mut w2) = pipe_pair();
        send(&tx, &[b"hi"], &[r1.as_fd(), r2.as_fd()], false).unwrap();
        drop((r1, r2));
        fail::cfg("scm::close_on_exec", "1*return->off").unwrap();
        let mut buf = [0u8; 2];
        let err = recv(&rx, &mut buf, false).expect_err("extent recv must report cloexec failure");
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        assert!(write_end_closed(&mut w1), "extent first descriptor leaked");
        assert!(write_end_closed(&mut w2), "extent second descriptor leaked");

        // Memory protocol: fail fcntl on the first of two descriptors; must report error and close
        // every descriptor (boards 17925, 17932).
        let (r1, mut w1) = pipe_pair();
        let (r2, mut w2) = pipe_pair();
        send_memory(&tx, b"hi", &[r1.as_raw_fd(), r2.as_raw_fd()], 0).unwrap();
        drop((r1, r2));
        fail::cfg("scm::close_on_exec", "1*return->off").unwrap();
        let err =
            recv_memory(&rx, &mut buf, 0).expect_err("memory recv must report cloexec failure");
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        assert!(write_end_closed(&mut w1), "memory first descriptor leaked");
        assert!(write_end_closed(&mut w2), "memory second descriptor leaked");
    }

    #[test]
    fn receive_rejects_truncated_scm_rights_and_closes_partial_fds() {
        // Send more descriptors than `MAX_FDS` so the kernel sets `MSG_CTRUNC` on receive
        // (board 19203). Every partially installed descriptor must be closed by `receive`.
        for (protocol, max_fds) in [
            (Protocol::Extent, crate::wire::MAX_FDS),
            (Protocol::Memory, crate::memory_backend::MAX_FDS),
        ] {
            let (tx, rx) = UnixStream::pair().unwrap();
            let count = max_fds + 2;
            let mut readers = Vec::with_capacity(count);
            let mut writers = Vec::with_capacity(count);
            for _ in 0..count {
                let (r, w) = pipe_pair();
                readers.push(r);
                writers.push(w);
            }
            let raw: Vec<RawFd> = readers.iter().map(AsRawFd::as_raw_fd).collect();
            let mut iov = [libc::iovec { iov_base: b"hi".as_ptr() as *mut _, iov_len: 2 }];
            send_iov(&tx, &mut iov, raw.into_iter(), SEND_FLAGS, protocol).unwrap();
            drop(readers);

            let mut buf = [0u8; 2];
            let err = match protocol {
                Protocol::Extent => recv(&rx, &mut buf, false).map(|_| ()),
                Protocol::Memory => recv_memory(&rx, &mut buf, 0).map(|_| ()),
            }
            .expect_err("truncated SCM_RIGHTS must fail with InvalidData");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            // Every descriptor that fit into the receiver's control buffer was installed in our
            // process and must be closed immediately by `receive` (on macOS, XNU discards excess
            // untransferred rights asynchronously via `unp_gc`).
            let check_sync = if cfg!(target_os = "linux") { count } else { max_fds };
            for (i, w) in writers.iter_mut().take(check_sync).enumerate() {
                assert!(write_end_closed(w), "descriptor {i} leaked after MSG_CTRUNC truncation");
            }
        }
    }
}
