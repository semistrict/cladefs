// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host-side gVisor LISAFS Unix-socket + `flipcall` transport (board 16864).
//!
//! Speaks upstream `gvisor.dev/gvisor/pkg/lisafs` on a Unix domain socket (`sockHeader` +
//! `SCM_RIGHTS`) and spawns `flipcall` shared-memory channels on `MID_CHANNEL` (supporting
//! channel creation over both the main UDS and existing `flipcall` channels via `fdchannel`).

use crate::flipcall::{
    Endpoint, FlipcallError, PACKET_HEADER_BYTES, PacketWindowAllocator, ShutdownHandle,
    new_fd_channel_pair,
};
use cladefs_lisafs_guest::wire::{
    CHANNEL_HEADER_LEN, ChannelHeader, ChannelResp, Cursor, DEFAULT_MAX_MESSAGE_SIZE, ErrorResp,
    MAX_ALLOWED_MESSAGE_SIZE, MID_CHANNEL, MID_ERROR, MID_MOUNT, Mid, MountResp, SOCK_HEADER_LEN,
    SockHeader, Writer,
};
use std::io;
use std::os::fd::{AsRawFd as _, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

/// Maximum concurrent `flipcall` channels per LISAFS connection (matches gVisor `maxChannels()`).
pub const MAX_CHANNELS: usize = 4;

/// Backend RPC channel to the filesystem server (e.g. an `AF_VSOCK` stream to `cladefs-lisafsd`
/// inside `unkernel`, or an in-process `cladefs_lisafs_guest::server::Session` in tests).
pub trait RpcChannel: Send {
    fn call(&mut self, mid: Mid, payload: &[u8]) -> io::Result<(Mid, Vec<u8>)>;
}

/// Factory opening one [`RpcChannel`] per main UDS / `flipcall` worker thread.
pub trait RpcBackend: Send + Sync + 'static {
    type Channel: RpcChannel;
    fn open_channel(&self) -> io::Result<Self::Channel>;
}

/// In-process [`RpcBackend`] backed directly by a [`cladefs_lisafs_guest::server::Session`],
/// used for standalone host-directory serving (`--root`) and tests.
pub struct InProcessRpcBackend {
    session: Arc<cladefs_lisafs_guest::server::Session>,
}

impl InProcessRpcBackend {
    pub fn new(session: Arc<cladefs_lisafs_guest::server::Session>) -> Self {
        Self { session }
    }
}

pub struct InProcessRpcChannel {
    session: Arc<cladefs_lisafs_guest::server::Session>,
}

impl RpcChannel for InProcessRpcChannel {
    fn call(&mut self, mid: Mid, payload: &[u8]) -> io::Result<(Mid, Vec<u8>)> {
        Ok(self.session.dispatch(mid, payload))
    }
}

impl RpcBackend for InProcessRpcBackend {
    type Channel = InProcessRpcChannel;

    fn open_channel(&self) -> io::Result<Self::Channel> {
        Ok(InProcessRpcChannel { session: Arc::clone(&self.session) })
    }
}

struct LiveChannel {
    shutdown: Arc<ShutdownHandle>,
    _fd_sock: OwnedFd,
    handle: JoinHandle<()>,
}

struct ChannelManagerState {
    closed: bool,
    allocator: PacketWindowAllocator,
    channels: Vec<LiveChannel>,
}

/// Shared state for creating and tearing down `flipcall` channels belonging to one LISAFS client.
struct ChannelManager<B: RpcBackend> {
    backend: Arc<B>,
    max_message_size: AtomicU32,
    state: Mutex<ChannelManagerState>,
}

impl<B: RpcBackend> ChannelManager<B> {
    fn new(backend: Arc<B>) -> io::Result<Self> {
        Ok(Self {
            backend,
            max_message_size: AtomicU32::new(DEFAULT_MAX_MESSAGE_SIZE),
            state: Mutex::new(ChannelManagerState {
                closed: false,
                allocator: PacketWindowAllocator::new()?,
                channels: Vec::new(),
            }),
        })
    }

    fn set_max_message_size(&self, size: u32) {
        let clamped = size.clamp(4096, MAX_ALLOWED_MESSAGE_SIZE);
        self.max_message_size.store(clamped, Ordering::Release);
    }

    fn max_message_size(&self) -> u32 {
        self.max_message_size.load(Ordering::Acquire)
    }

    /// Creates a new `flipcall` channel + `fdchannel` pair, spawns its worker thread, and returns
    /// `(ChannelResp, client_memfd, client_fd_sock)`.
    fn create_channel(self: &Arc<Self>) -> Result<(ChannelResp, OwnedFd, OwnedFd), i32> {
        let max_msg = self.max_message_size() as usize;
        let window_need = PACKET_HEADER_BYTES
            .checked_add(CHANNEL_HEADER_LEN)
            .and_then(|v| v.checked_add(max_msg))
            .ok_or(libc::ENOMEM)?;

        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if st.closed {
            return Err(libc::ENOSYS);
        }
        if st.channels.len() >= MAX_CHANNELS {
            return Err(libc::ENOMEM);
        }

        let desc = st.allocator.allocate(window_need).map_err(errno_of)?;
        let server_memfd = st.allocator.dup_fd().map_err(errno_of)?;
        let client_memfd = st.allocator.dup_fd().map_err(errno_of)?;
        let (server_fd_sock, client_fd_sock) = new_fd_channel_pair().map_err(errno_of)?;
        let endpoint = Endpoint::new_server(server_memfd.as_raw_fd(), desc).map_err(errno_of)?;
        drop(server_memfd); // Endpoint holds its mmap; memfd stays alive in `allocator`.

        let rpc_ch = self.backend.open_channel().map_err(errno_of)?;
        let shutdown = endpoint.shutdown_handle();
        let mgr = Arc::clone(self);
        let fd_sock_raw = server_fd_sock.as_raw_fd();
        let handle = std::thread::spawn(move || {
            run_flipcall_channel(endpoint, fd_sock_raw, rpc_ch, mgr);
        });
        st.channels.push(LiveChannel { shutdown, _fd_sock: server_fd_sock, handle });

        let resp = ChannelResp { data_offset: desc.offset, data_length: desc.length as u64 };
        Ok((resp, client_memfd, client_fd_sock))
    }

    fn shutdown_and_join(&self) {
        let channels = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.closed = true;
            for ch in &st.channels {
                ch.shutdown.shutdown();
            }
            std::mem::take(&mut st.channels)
        };
        for ch in channels {
            let _ = ch.handle.join();
        }
    }
}

/// Dispatches one RPC `(mid, payload)` on either the main UDS or a `flipcall` channel, returning
/// `(resp_mid, resp_payload, donated_fds)`.
fn dispatch_rpc<B: RpcBackend>(
    mid: Mid,
    payload: &[u8],
    rpc: &mut B::Channel,
    mgr: &Arc<ChannelManager<B>>,
) -> (Mid, Vec<u8>, Vec<OwnedFd>) {
    match mid {
        MID_CHANNEL => match mgr.create_channel() {
            Ok((resp, memfd, fd_sock)) => {
                let mut w = Writer::with_capacity(16);
                resp.encode(&mut w);
                (MID_CHANNEL, w.into_vec(), vec![memfd, fd_sock])
            }
            Err(errno) => {
                let (m, b) = encode_error(errno);
                (m, b, Vec::new())
            }
        },
        MID_MOUNT => match rpc.call(mid, payload) {
            Ok((MID_MOUNT, body)) => match MountResp::decode(&mut Cursor::new(&body)) {
                Ok(mut mount) => {
                    if !mount.supported_ms.contains(&MID_CHANNEL) {
                        mount.supported_ms.push(MID_CHANNEL);
                    }
                    mgr.set_max_message_size(mount.max_message_size);
                    let mut w = Writer::with_capacity(body.len() + 2);
                    match mount.encode(&mut w) {
                        Ok(()) => (MID_MOUNT, w.into_vec(), Vec::new()),
                        Err(_) => {
                            let (m, b) = encode_error(libc::EIO);
                            (m, b, Vec::new())
                        }
                    }
                }
                Err(_) => {
                    let (m, b) = encode_error(libc::EIO);
                    (m, b, Vec::new())
                }
            },
            Ok((other_mid, body)) => (other_mid, body, Vec::new()),
            Err(err) => {
                let (m, b) = encode_error(errno_of(err));
                (m, b, Vec::new())
            }
        },
        _ => match rpc.call(mid, payload) {
            Ok((resp_mid, body)) => (resp_mid, body, Vec::new()),
            Err(err) => {
                let (m, b) = encode_error(errno_of(err));
                (m, b, Vec::new())
            }
        },
    }
}

fn run_flipcall_channel<B: RpcBackend>(
    endpoint: Endpoint,
    fd_sock_raw: RawFd,
    mut rpc: B::Channel,
    mgr: Arc<ChannelManager<B>>,
) {
    let mut recv_len = match endpoint.recv_first() {
        Ok(n) => n,
        Err(FlipcallError::Shutdown) => return,
        Err(err) => {
            log::warn!("cladefs-gofer: flipcall recv_first failed: {err}");
            return;
        }
    };

    loop {
        let req_bytes = match endpoint.read_data(recv_len) {
            Ok(b) => b,
            Err(err) => {
                log::warn!("cladefs-gofer: flipcall read_data failed: {err}");
                return;
            }
        };
        let (resp_mid, resp_payload, donated_fds) = if req_bytes.len() < CHANNEL_HEADER_LEN {
            let (m, b) = encode_error(libc::EIO);
            (m, b, Vec::new())
        } else {
            let hdr_arr: [u8; CHANNEL_HEADER_LEN] = [
                req_bytes[0],
                req_bytes[1],
                req_bytes[2],
                req_bytes[3],
            ];
            let hdr = ChannelHeader::decode(&hdr_arr);
            dispatch_rpc(hdr.mid, &req_bytes[CHANNEL_HEADER_LEN..], &mut rpc, &mgr)
        };

        // Donate any supplementary FDs (e.g. nested `MID_CHANNEL` requests) over `fdchannel`
        // BEFORE handing control back over `flipcall` (matches gVisor `channel.sendFDs`).
        let mut sent_fds: u8 = 0;
        for fd in &donated_fds {
            if send_fd_seqpacket(fd_sock_raw, fd.as_raw_fd()).is_ok() {
                sent_fds = sent_fds.saturating_add(1);
            } else {
                break;
            }
        }
        drop(donated_fds);

        let mut frame = Vec::with_capacity(CHANNEL_HEADER_LEN + resp_payload.len());
        frame.extend_from_slice(
            &ChannelHeader { mid: resp_mid, num_fds: sent_fds }.encode(),
        );
        frame.extend_from_slice(&resp_payload);

        let send_len = match endpoint.write_data(&frame) {
            Ok(n) => n,
            Err(err) => {
                log::warn!("cladefs-gofer: flipcall write_data failed: {err}");
                return;
            }
        };
        match endpoint.send_recv(send_len) {
            Ok(next) => recv_len = next,
            Err(FlipcallError::Shutdown) => return,
            Err(err) => {
                log::warn!("cladefs-gofer: flipcall send_recv failed: {err}");
                return;
            }
        }
    }
}

/// Serves one connected gVisor LISAFS Unix domain socket (`sock_fd`) until EOF or `stop`.
pub fn serve_connection<B: RpcBackend>(
    sock_fd: OwnedFd,
    backend: Arc<B>,
    stop: Arc<AtomicBool>,
) -> io::Result<()> {
    let raw = sock_fd.as_raw_fd();
    let mgr = Arc::new(ChannelManager::new(Arc::clone(&backend))?);
    let mut main_rpc = backend.open_channel()?;
    let mut hdr_buf = [0u8; SOCK_HEADER_LEN];
    let mut payload_buf = Vec::new();

    let res = (|| -> io::Result<()> {
        while !stop.load(Ordering::Acquire) {
            if !poll_readable(raw, 200)? {
                continue;
            }
            if !read_exact_fd_or_eof(raw, &mut hdr_buf)? {
                return Ok(());
            }
            let hdr = SockHeader::decode(&hdr_buf);
            let max_msg = mgr.max_message_size() as usize;
            let payload_len = hdr.payload_len as usize;
            if payload_len > max_msg {
                let (m, b) = encode_error(libc::EIO);
                let _ = write_sock_msg(raw, m, &b, &[]);
                return Err(io::Error::from_raw_os_error(libc::EMSGSIZE));
            }
            payload_buf.resize(payload_len, 0);
            if payload_len > 0 && !read_exact_fd_or_eof(raw, &mut payload_buf)? {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated LISAFS socket payload",
                ));
            }

            let (resp_mid, resp_body, donated_fds) =
                dispatch_rpc(hdr.mid, &payload_buf, &mut main_rpc, &mgr);
            let raw_fds: Vec<RawFd> = donated_fds.iter().map(|f| f.as_raw_fd()).collect();
            write_sock_msg(raw, resp_mid, &resp_body, &raw_fds)?;
            drop(donated_fds);
        }
        Ok(())
    })();

    mgr.shutdown_and_join();
    res
}

/// Accepts LISAFS connections on a listening Unix socket until `stop` becomes `true`.
pub fn serve_unix_listener<B: RpcBackend>(
    listener_fd: OwnedFd,
    backend: Arc<B>,
    stop: Arc<AtomicBool>,
) -> io::Result<()> {
    let mut workers: Vec<(Arc<AtomicBool>, JoinHandle<()>)> = Vec::new();

    while !stop.load(Ordering::Acquire) {
        let mut i = 0;
        while i < workers.len() {
            if workers[i].0.load(Ordering::Acquire) {
                let (_, h) = workers.swap_remove(i);
                let _ = h.join();
            } else {
                i += 1;
            }
        }
        if !poll_readable(listener_fd.as_raw_fd(), 200)? {
            continue;
        }
        // SAFETY: `listener_fd` is a valid listening Unix socket.
        let client_fd = unsafe {
            libc::accept4(
                listener_fd.as_raw_fd(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                libc::SOCK_CLOEXEC,
            )
        };
        if client_fd < 0 {
            let e = io::Error::last_os_error();
            if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) {
                continue;
            }
            return Err(e);
        }
        // SAFETY: `client_fd` is a newly accepted valid file descriptor.
        let sock = unsafe { std::os::fd::FromRawFd::from_raw_fd(client_fd) };
        let b = Arc::clone(&backend);
        let s = Arc::clone(&stop);
        let done = Arc::new(AtomicBool::new(false));
        let done_w = Arc::clone(&done);
        let h = std::thread::spawn(move || {
            if let Err(err) = serve_connection(sock, b, s) {
                log::warn!("cladefs-gofer: LISAFS connection ended with error: {err}");
            }
            done_w.store(true, Ordering::Release);
        });
        workers.push((done, h));
    }

    for (_, h) in workers {
        let _ = h.join();
    }
    Ok(())
}

fn encode_error(errno: i32) -> (Mid, Vec<u8>) {
    let mut w = Writer::with_capacity(4);
    ErrorResp { errno: errno.max(1) as u32 }.encode(&mut w);
    (MID_ERROR, w.into_vec())
}

fn errno_of(err: io::Error) -> i32 {
    err.raw_os_error().unwrap_or(libc::EIO)
}

fn poll_readable(fd: RawFd, timeout_ms: i32) -> io::Result<bool> {
    let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    // SAFETY: `pfd` points to a valid `pollfd`.
    let rc = unsafe { libc::poll(&raw mut pfd, 1, timeout_ms) };
    if rc < 0 {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(e);
    }
    Ok(rc > 0)
}

fn read_exact_fd_or_eof(fd: RawFd, buf: &mut [u8]) -> io::Result<bool> {
    let mut got = 0;
    while got < buf.len() {
        // SAFETY: `fd` is a valid socket and `buf[got..]` is writable.
        let n = unsafe {
            libc::recv(
                fd,
                buf[got..].as_mut_ptr().cast(),
                buf.len() - got,
                0,
            )
        };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            return if got == 0 {
                Ok(false)
            } else {
                Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read on LISAFS socket"))
            };
        }
        got += n as usize;
    }
    Ok(true)
}

/// Sends a single FD as a zero-length datagram over an `AF_UNIX` `SOCK_SEQPACKET` socket
/// (matches `gvisor.dev/gvisor/pkg/fdchannel.Endpoint.SendFD`).
fn send_fd_seqpacket(sock_fd: RawFd, donate_fd: RawFd) -> io::Result<()> {
    let fds = [donate_fd as libc::c_int];
    let data_len = std::mem::size_of_val(&fds);
    // SAFETY: `CMSG_SPACE` / `CMSG_LEN` compute standard alignment sizes for `data_len`.
    let cmsg_space = unsafe { libc::CMSG_SPACE(data_len as libc::c_uint) } as usize;
    let cmsg_len = unsafe { libc::CMSG_LEN(data_len as libc::c_uint) };
    let mut cmsg_buf = vec![0u8; cmsg_space];

    // SAFETY: zero-initializing `msghdr` and populating `msg_control` from `cmsg_buf`.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_control = cmsg_buf.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_space;

        let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = cmsg_len as _;
        std::ptr::copy_nonoverlapping(
            fds.as_ptr().cast::<u8>(),
            libc::CMSG_DATA(cmsg),
            data_len,
        );
        msg.msg_controllen = cmsg_len as _;

        loop {
            let n = libc::sendmsg(sock_fd, &raw const msg, libc::MSG_NOSIGNAL);
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            return Ok(());
        }
    }
}

/// Writes a sock-framed LISAFS message on `sock_fd`, attaching `fds` via `SCM_RIGHTS` on the
/// first `sendmsg` call (matches `gvisor.dev/gvisor/pkg/lisafs/sock.go:writeTo`).
fn write_sock_msg(sock_fd: RawFd, mid: Mid, payload: &[u8], fds: &[RawFd]) -> io::Result<()> {
    let payload_len =
        u32::try_from(payload.len()).map_err(|_| io::Error::from_raw_os_error(libc::EMSGSIZE))?;
    let hdr = SockHeader { payload_len, mid }.encode();
    let mut frame = Vec::with_capacity(SOCK_HEADER_LEN + payload.len());
    frame.extend_from_slice(&hdr);
    frame.extend_from_slice(payload);

    let mut sent = 0usize;
    let mut fds_sent = fds.is_empty();
    while sent < frame.len() {
        let chunk = &frame[sent..];
        let mut iov = libc::iovec { iov_base: chunk.as_ptr().cast_mut().cast(), iov_len: chunk.len() };
        let cmsg_fds: Vec<libc::c_int> = if !fds_sent {
            fds.iter().map(|&f| f as libc::c_int).collect()
        } else {
            Vec::new()
        };
        let data_len = cmsg_fds.len() * std::mem::size_of::<libc::c_int>();
        let mut cmsg_buf = if !cmsg_fds.is_empty() {
            // SAFETY: `CMSG_SPACE` computes standard control buffer size.
            vec![0u8; unsafe { libc::CMSG_SPACE(data_len as libc::c_uint) } as usize]
        } else {
            Vec::new()
        };

        // SAFETY: `iov` and `cmsg_buf` outlive the `sendmsg` call.
        let n = unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &raw mut iov;
            msg.msg_iovlen = 1;
            if !cmsg_fds.is_empty() {
                msg.msg_control = cmsg_buf.as_mut_ptr().cast();
                msg.msg_controllen = cmsg_buf.len();
                let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
                let cmsg_len = libc::CMSG_LEN(data_len as libc::c_uint);
                (*cmsg).cmsg_level = libc::SOL_SOCKET;
                (*cmsg).cmsg_type = libc::SCM_RIGHTS;
                (*cmsg).cmsg_len = cmsg_len as _;
                std::ptr::copy_nonoverlapping(
                    cmsg_fds.as_ptr().cast::<u8>(),
                    libc::CMSG_DATA(cmsg),
                    data_len,
                );
                msg.msg_controllen = cmsg_len as _;
            }
            libc::sendmsg(sock_fd, &raw const msg, libc::MSG_NOSIGNAL)
        };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "zero-byte sendmsg on LISAFS UDS"));
        }
        sent += n as usize;
        fds_sent = true;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flipcall::PacketWindowDescriptor;
    use cladefs_lisafs_guest::server::{Config, ExportRoot, Session};
    use cladefs_lisafs_guest::wire::{
        CreateCommon, Inode, MID_OPEN_CREATE_AT, MID_PREAD, MID_PWRITE, NO_GID, NO_UID,
    };
    use std::os::fd::FromRawFd as _;

    fn recv_sock_msg(sock_fd: RawFd, want_fds: usize) -> (Mid, Vec<u8>, Vec<OwnedFd>) {
        let mut hdr_buf = [0u8; SOCK_HEADER_LEN];
        let mut iov = libc::iovec { iov_base: hdr_buf.as_mut_ptr().cast(), iov_len: hdr_buf.len() };
        let cmsg_space = if want_fds > 0 {
            // SAFETY: standard `CMSG_SPACE` sizing.
            (unsafe { libc::CMSG_SPACE((want_fds * std::mem::size_of::<libc::c_int>()) as u32) })
                as usize
        } else {
            0
        };
        let mut cmsg_buf = vec![0u8; cmsg_space];
        let mut fds = Vec::new();

        // SAFETY: `iov` and `cmsg_buf` are valid buffers for `recvmsg`.
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &raw mut iov;
            msg.msg_iovlen = 1;
            if cmsg_space > 0 {
                msg.msg_control = cmsg_buf.as_mut_ptr().cast();
                msg.msg_controllen = cmsg_buf.len();
            }
            let n = libc::recvmsg(sock_fd, &raw mut msg, libc::MSG_WAITALL);
            assert_eq!(n as usize, SOCK_HEADER_LEN);
            if cmsg_space > 0 {
                let mut cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
                while !cmsg.is_null() {
                    if (*cmsg).cmsg_level == libc::SOL_SOCKET
                        && (*cmsg).cmsg_type == libc::SCM_RIGHTS
                    {
                        let hdr_len = libc::CMSG_LEN(0) as usize;
                        let data_bytes = ((*cmsg).cmsg_len as usize).saturating_sub(hdr_len);
                        let count = data_bytes / std::mem::size_of::<libc::c_int>();
                        let ptr = libc::CMSG_DATA(cmsg).cast::<libc::c_int>();
                        for i in 0..count {
                            let raw = ptr.add(i).read_unaligned();
                            fds.push(OwnedFd::from_raw_fd(raw));
                        }
                    }
                    cmsg = libc::CMSG_NXTHDR(&raw const msg, cmsg);
                }
            }
        }
        let hdr = SockHeader::decode(&hdr_buf);
        let mut body = vec![0u8; hdr.payload_len as usize];
        if !body.is_empty() {
            assert!(read_exact_fd_or_eof(sock_fd, &mut body).unwrap());
        }
        (hdr.mid, body, fds)
    }

    #[test]
    fn mount_channel_and_flipcall_file_io() {
        let dir = tempfile::tempdir().unwrap();
        let export = Arc::new(ExportRoot::open(dir.path(), Config::default()).unwrap());
        let session = Arc::new(Session::new(export));
        let backend = Arc::new(InProcessRpcBackend::new(session));

        let mut pair = [-1i32; 2];
        // SAFETY: `socketpair` fills `pair` with two connected Unix stream sockets.
        assert_eq!(
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                    0,
                    pair.as_mut_ptr(),
                )
            },
            0
        );
        // SAFETY: `pair` holds two newly created valid fds.
        let (client_sock, server_sock) =
            unsafe { (OwnedFd::from_raw_fd(pair[0]), OwnedFd::from_raw_fd(pair[1])) };

        let stop = Arc::new(AtomicBool::new(false));
        let stop_s = Arc::clone(&stop);
        let server_thread = std::thread::spawn(move || {
            serve_connection(server_sock, backend, stop_s).unwrap();
        });

        // 1. Mount over main UDS; verify MID_CHANNEL is advertised.
        write_sock_msg(client_sock.as_raw_fd(), MID_MOUNT, &[], &[]).unwrap();
        let (mid, body, fds) = recv_sock_msg(client_sock.as_raw_fd(), 0);
        assert_eq!(mid, MID_MOUNT);
        assert!(fds.is_empty());
        let mount = MountResp::decode(&mut Cursor::new(&body)).unwrap();
        assert!(mount.supported_ms.contains(&MID_CHANNEL));

        // 2. Create a flipcall channel via MID_CHANNEL over main UDS.
        write_sock_msg(client_sock.as_raw_fd(), MID_CHANNEL, &[], &[]).unwrap();
        let (mid, body, fds) = recv_sock_msg(client_sock.as_raw_fd(), 2);
        assert_eq!(mid, MID_CHANNEL);
        assert_eq!(fds.len(), 2);
        let ch_resp = ChannelResp::decode(&mut Cursor::new(&body)).unwrap();

        let ep = Endpoint::new_client(
            fds[0].as_raw_fd(),
            PacketWindowDescriptor {
                offset: ch_resp.data_offset,
                length: ch_resp.data_length as usize,
            },
        )
        .unwrap();
        ep.connect().unwrap();

        // 3. Create + PWrite + PRead a file over the flipcall channel.
        let mut w = Writer::new();
        w.bytes(&ChannelHeader { mid: MID_OPEN_CREATE_AT, num_fds: 0 }.encode());
        CreateCommon { dir_fd: mount.root.control_fd, uid: NO_UID, gid: NO_GID, mode: 0o644 }
            .encode(&mut w);
        w.u32(libc::O_RDWR as u32);
        w.sized_bytes(b"via_flipcall.txt").unwrap();
        let len = ep.write_data(w.as_slice()).unwrap();
        let rn = ep.send_recv(len).unwrap();
        let resp = ep.read_data(rn).unwrap();
        assert_eq!(ChannelHeader::decode(&resp[..4].try_into().unwrap()).mid, MID_OPEN_CREATE_AT);
        let mut c = Cursor::new(&resp[4..]);
        let _inode = Inode::decode(&mut c).unwrap();
        let open_fd = c.u64().unwrap();

        let mut w = Writer::new();
        w.bytes(&ChannelHeader { mid: MID_PWRITE, num_fds: 0 }.encode());
        w.u64(0);
        w.u64(open_fd);
        w.u32(13);
        w.bytes(b"gvisor-lisafs");
        let len = ep.write_data(w.as_slice()).unwrap();
        let rn = ep.send_recv(len).unwrap();
        let resp = ep.read_data(rn).unwrap();
        assert_eq!(ChannelHeader::decode(&resp[..4].try_into().unwrap()).mid, MID_PWRITE);
        assert_eq!(Cursor::new(&resp[4..]).u64().unwrap(), 13);

        let mut w = Writer::new();
        w.bytes(&ChannelHeader { mid: MID_PREAD, num_fds: 0 }.encode());
        w.u64(0);
        w.u64(open_fd);
        w.u32(64);
        w.u32(0);
        let len = ep.write_data(w.as_slice()).unwrap();
        let rn = ep.send_recv(len).unwrap();
        let resp = ep.read_data(rn).unwrap();
        assert_eq!(ChannelHeader::decode(&resp[..4].try_into().unwrap()).mid, MID_PREAD);
        let mut c = Cursor::new(&resp[4..]);
        assert_eq!(c.u64().unwrap(), 13);
        assert_eq!(c.take(13).unwrap(), b"gvisor-lisafs");

        // Close client socket & flipcall endpoint; server must exit cleanly.
        ep.shutdown();
        drop(client_sock);
        server_thread.join().unwrap();
    }
}
