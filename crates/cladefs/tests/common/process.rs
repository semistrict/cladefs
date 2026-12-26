// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Spawning an extent daemon, waiting for its sockets and reaping its process.

use cladefs::config::{DiskEntryConfig, PlacementSpec};
use std::collections::BTreeSet;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

pub fn disk_entry(path: PathBuf) -> DiskEntryConfig {
    DiskEntryConfig {
        id: None,
        path,
        cap: None,
        headroom: None,
        cache_cap: None,
        dirty_budget: None,
        placement: PlacementSpec::ReadWrite,
    }
}

pub fn disk0(path: PathBuf) -> DiskEntryConfig {
    DiskEntryConfig { id: Some("disk0".to_owned()), ..disk_entry(path) }
}

/// Owns the child until a test takes it for graceful shutdown.
pub struct SpawnedDaemon(Option<Child>);

impl SpawnedDaemon {
    pub fn new(child: Child) -> Self {
        Self(Some(child))
    }

    pub fn take(&mut self) -> Option<Child> {
        self.0.take()
    }

    pub fn id(&self) -> u32 {
        self.0.as_ref().unwrap().id()
    }

    /// How the daemon exited, if it has.
    pub fn exited(&mut self) -> Option<ExitStatus> {
        self.0.as_mut().unwrap().try_wait().unwrap()
    }

    pub fn crash(&mut self) {
        let child = self.0.as_mut().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    }

    pub fn reap(&mut self) {
        if let Some(child) = &mut self.0 {
            kill_and_wait(child);
        }
    }

    /// Starts the daemon `command` runs, and returns once it serves each of `sockets`.
    pub fn serving(command: &mut Command, sockets: &[&Path]) -> Self {
        let mut daemon = Self::new(command.spawn().unwrap());
        daemon.wait_serving(sockets, Duration::from_secs(30));
        daemon
    }

    /// Waits until the daemon serves each of `sockets`, all of them `within` one deadline: it binds
    /// them one by one, so that one served says nothing of the others (board 17864).
    ///
    /// A daemon that exits instead, refusing to boot, fails the test at once with its status, what
    /// it said being on its standard error: waited for to the deadline, as if it still booted, it
    /// read as a hang (board 19980).
    pub fn wait_serving(&mut self, sockets: &[&Path], within: Duration) {
        let deadline = Instant::now() + within;
        for socket in sockets {
            while UnixStream::connect(socket).is_err() {
                let at = socket.display();
                if let Some(status) = self.exited() {
                    panic!("the daemon exited before it served {at}: {status}");
                }
                assert!(Instant::now() < deadline, "the daemon never served {at}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    /// Has `kill` kill the daemon serving peers at `address`, and returns once this one has closed
    /// every connection it had to it.
    ///
    /// The kernel ends those connections at the kill, but this daemon uses one until its thread
    /// that polls them has run: on a busy host another daemon could be serving at `address` by
    /// then, and a call to it, sent down the old connection, was lost (`ENOTCONN`, board 19980).
    ///
    /// Nothing else may open a connection to or from this daemon meanwhile: a socket it opens after
    /// the first look is taken for one to `address`, as one reset is in no table that says.
    #[cfg(target_os = "linux")]
    pub fn until_disconnected(&self, address: &str, kill: impl FnOnce()) {
        // First, so that a connection made at any time before the kill is in one set or the other.
        let before = self.sockets();
        let mut old = connected_to(address);
        kill();
        old.extend(self.sockets().difference(&before));
        let deadline = Instant::now() + Duration::from_secs(30);
        while !old.is_disjoint(&self.sockets()) {
            assert!(Instant::now() < deadline, "a daemon keeps its connections to {address}, gone");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The inodes of the sockets the daemon has open: none, if it is dead.
    #[cfg(target_os = "linux")]
    fn sockets(&self) -> BTreeSet<u64> {
        // Not there: the process is gone, or the descriptor closed since it was listed.
        fn there<T>(read: std::io::Result<T>) -> Option<T> {
            match read {
                Ok(read) => Some(read),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                Err(err) => panic!("reading a daemon's descriptors: {err}"),
            }
        }
        there(std::fs::read_dir(format!("/proc/{}/fd", self.id())))
            .into_iter()
            .flatten()
            .filter_map(|fd| there(std::fs::read_link(there(fd)?.path())))
            .filter_map(|file| {
                let inode = file.to_str()?.strip_prefix("socket:[")?.strip_suffix(']')?;
                Some(inode.parse().unwrap())
            })
            .collect()
    }
}

/// The inodes of the sockets connected to `address`, an IPv4 one, those whose other end has closed
/// among them (proc_net_tcp(5)).
#[cfg(target_os = "linux")]
fn connected_to(address: &str) -> BTreeSet<u64> {
    let address: std::net::SocketAddrV4 = address.parse().unwrap();
    let there = format!("{:08X}:{:04X}", u32::from_ne_bytes(address.ip().octets()), address.port());
    std::fs::read_to_string("/proc/net/tcp")
        .unwrap()
        .lines()
        .skip(1)
        .map(|socket| socket.split_ascii_whitespace().collect::<Vec<_>>())
        .filter(|socket| socket[2] == there)
        .map(|socket| socket[9].parse().unwrap())
        // A socket no process has any more.
        .filter(|&inode| inode != 0)
        .collect()
}

impl Drop for SpawnedDaemon {
    fn drop(&mut self) {
        self.reap();
    }
}

/// Best effort on panic or after a test has already killed the daemon.
pub fn kill_and_wait(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}
