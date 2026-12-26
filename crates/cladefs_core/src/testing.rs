// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: what tests share of looking at the host's disk beside cells (the `testing` feature,
//! TASK-463): the files under a directory that hold what a test wrote in the clear, as tests of
//! encrypted cells look for (TASK-411.5), here and in sqlite_cladefs'; and the addresses of the
//! daemons a test starts ([`HeldAddress`]).

use std::collections::BTreeSet;
use std::io;
use std::path::Path;

/// The paths of the files under `dir`, at every depth, that hold any of `pieces`, all of one
/// length. What keeps files there must be still meanwhile: its cells closed, or their work
/// behind their callers waited for (`Cell::wait_idle`, and their uploaders' `wait_uploaded`). A
/// file listed, then gone before it is read, fails, as a cell working on would.
pub fn files_holding(dir: &Path, pieces: &[&[u8]]) -> Vec<String> {
    let mut held = BTreeSet::new();
    pass(dir, pieces, &mut held, Gone::Fails, &mut |_| {});
    held.into_iter().collect()
}

/// [`files_holding`], beside what works on in `dir` that the test cannot wait for, as a daemon's
/// cells do, behind its API: a file or directory listed, then gone before it is read, ends the
/// pass short, and another walks `dir` again, until one reads everything it lists. Each pass's
/// finds are kept, so a file renamed between passes is found under either name: none is lost
/// for going, which a pass that skipped it and returned would lose.
pub fn files_holding_beside(dir: &Path, pieces: &[&[u8]]) -> Vec<String> {
    beside(dir, pieces, &mut |_| {})
}

/// [`files_holding_beside`], `listed` called with each directory as a pass lists it.
fn beside(dir: &Path, pieces: &[&[u8]], listed: &mut dyn FnMut(&Path)) -> Vec<String> {
    let mut held = BTreeSet::new();
    while !pass(dir, pieces, &mut held, Gone::EndsShort, listed) {}
    held.into_iter().collect()
}

/// What a pass does with a file or directory gone between its listing and its reading.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Gone {
    Fails,
    EndsShort,
}

/// Walks `dir` once, adding to `held` the paths of the files holding any of `pieces`, calling
/// `listed` with each directory once it listed it: returns whether it read every file and
/// directory it listed, those gone meanwhile handled as `gone` says. Any other error fails.
fn pass(
    dir: &Path,
    pieces: &[&[u8]],
    held: &mut BTreeSet<String>,
    gone: Gone,
    listed: &mut dyn FnMut(&Path),
) -> bool {
    let len = pieces.first().expect("pieces to look for").len();
    assert!(pieces.iter().all(|piece| piece.len() == len), "pieces of lengths unlike");
    let mut whole = true;
    let mut went = |at: &Path, error: io::Error| {
        let tolerated = gone == Gone::EndsShort && error.kind() == io::ErrorKind::NotFound;
        assert!(tolerated, "{}: {error}", at.display());
        whole = false;
    };
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(at) = dirs.pop() {
        let entries = std::fs::read_dir(&at).and_then(Iterator::collect::<io::Result<Vec<_>>>);
        let entries = match entries {
            Ok(entries) => entries,
            Err(error) => {
                went(&at, error);
                continue;
            }
        };
        listed(&at);
        for path in entries.into_iter().map(|entry| entry.path()) {
            // As a symbolic link's target is, if it is one.
            match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_dir() => dirs.push(path),
                Ok(_) => match std::fs::read(&path) {
                    Ok(bytes) if bytes.windows(len).any(|window| pieces.contains(&window)) => {
                        held.insert(path.display().to_string());
                    }
                    Ok(_) => {}
                    Err(error) => went(&path, error),
                },
                Err(error) => went(&path, error),
            }
        }
    }
    whole
}

/// A loopback address for a daemon a test starts, and may kill and start again: the test's for as
/// long as this lives.
///
/// Peers are configured with each other's addresses, so a test picks them before any daemon
/// listens. Picked by binding port 0 and closing the socket, a port is free again at once: the
/// kernel gives it to the next socket that asks for any port, another test's or a connection's own
/// end, and the daemon then refuses to boot, its address in use (board 19980). Here the socket
/// stays bound, never listening, so that the kernel gives the port to no one (as long as
/// `ip_autobind_reuse` is off, its default), while a daemon still binds it by name: both set
/// `SO_REUSEADDR`, as `std`'s listeners do, which Linux allows as long as none listens. With no
/// daemon there, a connection to it is refused, as to any free port.
#[cfg(all(target_os = "linux", not(madsim)))]
pub struct HeldAddress {
    _held: tokio::net::TcpSocket,
    address: std::net::SocketAddr,
}

#[cfg(all(target_os = "linux", not(madsim)))]
impl HeldAddress {
    /// An address no one else has, held from now on.
    #[expect(clippy::new_without_default, reason = "each is another address, no default one")]
    pub fn new() -> Self {
        let held = tokio::net::TcpSocket::new_v4().unwrap();
        held.set_reuseaddr(true).unwrap();
        held.bind((std::net::Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let address = held.local_addr().unwrap();
        Self { _held: held, address }
    }
}

/// `HOST:PORT`, as a daemon's configuration says it.
#[cfg(all(target_os = "linux", not(madsim)))]
impl std::fmt::Display for HeldAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.address.fmt(f)
    }
}

#[cfg(all(
    test,
    target_os = "linux",
    not(madsim),
    not(feature = "shuttle"),
    not(feature = "loom")
))]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddr, TcpListener};
    use std::os::fd::AsRawFd as _;

    /// `linux/in.h`'s, of Linux 6.3, which libc doesn't name.
    const IP_LOCAL_PORT_RANGE: libc::c_int = 51;

    /// A socket the kernel may give no port but `port` of its own accord, whether it binds port 0
    /// or connects unbound: what another process's sockets get by chance, made certain.
    fn given_only(port: u16) -> tokio::net::TcpSocket {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_reuseaddr(true).unwrap();
        let range = u32::from(port) << 16 | u32::from(port);
        // SAFETY: the option's value is a u32, which `range` is, for the call's length.
        let set = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IP,
                IP_LOCAL_PORT_RANGE,
                (&raw const range).cast(),
                size_of_val(&range) as libc::socklen_t,
            )
        };
        assert_eq!(set, 0, "{}", io::Error::last_os_error());
        socket
    }

    /// Board 19980: a daemon's address is given to no other socket before it listens, nor between
    /// its kill and its next start, and it can listen there each time.
    #[tokio::test]
    async fn a_held_address_is_given_to_no_other_socket() {
        let any: SocketAddr = (Ipv4Addr::LOCALHOST, 0).into();
        let elsewhere = TcpListener::bind(any).unwrap();
        let held = HeldAddress::new();
        for _start in 0..2 {
            let bound = given_only(held.address.port()).bind(any);
            assert_eq!(bound.unwrap_err().kind(), io::ErrorKind::AddrInUse);
            let connecting = given_only(held.address.port());
            let connected = connecting.connect(elsewhere.local_addr().unwrap()).await;
            assert_eq!(connected.unwrap_err().kind(), io::ErrorKind::AddrNotAvailable);
            let daemon = TcpListener::bind(held.to_string()).unwrap();
            // Served once, so that its next start finds a connection of its last still closing.
            let client = std::net::TcpStream::connect(held.address).unwrap();
            drop(daemon.accept().unwrap());
            drop((daemon, client));
        }
    }
}
