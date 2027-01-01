// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Where a cell's commits may be that its bucket may lack, as the model knows it: what a host may
//! bring back that no other host reads.

use extent_device::ExtentId;
use std::collections::{BTreeMap, BTreeSet};

/// The logs of a cell, each with the extents that a commit it may hold wrote or freed, but for those
/// the bucket has too. A host is in it as long as it has a log to go on from: one the cell left does
/// so while no commit of a later owner's is in the bucket (rule `wal_follows`).
#[derive(Clone, Debug)]
pub struct Logs {
    hosts: BTreeMap<u8, BTreeSet<ExtentId>>,
    /// The Peer WAL's, which the next host to take the cell recovers.
    peer_wal: BTreeSet<ExtentId>,
}

impl Logs {
    /// Those of a cell made on `owner`.
    pub fn new(owner: u8) -> Logs {
        Logs { hosts: BTreeMap::from([(owner, BTreeSet::new())]), peer_wal: BTreeSet::new() }
    }

    /// A commit on `owner` that wrote or freed `extent` may have landed: in the Peer WAL too, if the
    /// cell has one (`is_wal`).
    pub fn committed(&mut self, owner: u8, extent: ExtentId, is_wal: bool) {
        self.hosts.entry(owner).or_default().insert(extent);
        if is_wal {
            self.peer_wal.insert(extent);
        }
    }

    /// `owner` uploaded all it had of `extent`.
    pub fn uploaded(&mut self, owner: u8, extent: ExtentId) {
        if let Some(log) = self.hosts.get_mut(&owner) {
            log.remove(&extent);
        }
        self.peer_wal.remove(&extent);
    }

    /// `owner` uploaded a commit of its own, which no other host's log goes on from.
    pub fn end_all_but(&mut self, owner: u8) {
        self.hosts.retain(|host, _| *host == owner);
    }

    /// `host` took the cell: it goes on from its own log, if it has one, and from the Peer WAL's
    /// commits.
    pub fn taken(&mut self, host: u8) {
        self.hosts.entry(host).or_default().extend(&self.peer_wal);
    }

    /// `host` took the cell told to drop the Peer WAL, and its own log with it.
    pub fn taken_without_wal(&mut self, host: u8) {
        self.peer_wal_gone();
        self.hosts.insert(host, BTreeSet::new());
    }

    /// What the log of `host` may hold.
    pub fn of(&self, host: u8) -> BTreeSet<ExtentId> {
        self.hosts.get(&host).cloned().unwrap_or_default()
    }

    /// `target` was handed the cell's files, whose log may hold `log`, for any it had.
    pub fn handed(&mut self, target: u8, log: BTreeSet<ExtentId>) {
        self.hosts.insert(target, log);
    }

    /// Whether the Peer WAL may hold anything that the bucket lacks.
    pub fn in_peer_wal(&self) -> bool {
        !self.peer_wal.is_empty()
    }

    /// No host to take the cell recovers what the Peer WAL held.
    pub fn peer_wal_gone(&mut self) {
        self.peer_wal.clear();
    }

    /// `host` has nothing of the cell more.
    pub fn dropped(&mut self, host: u8) {
        self.hosts.remove(&host);
    }

    /// Whether another host than `owner` may go on from a log that says otherwise of `extent`.
    pub fn left(&self, owner: u8, extent: ExtentId) -> bool {
        self.hosts.iter().any(|(host, log)| *host != owner && log.contains(&extent))
    }

    /// The extents of `cell` are shredded.
    pub fn forget_extents_of(&mut self, cell: u64) {
        for log in self.hosts.values_mut().chain([&mut self.peer_wal]) {
            log.retain(|extent| extent.cell != cell);
        }
    }
}
