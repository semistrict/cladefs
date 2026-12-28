// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What hand-overs of cells between hosts share ([`handover`]): their bounds, their counts, the state
//! of a daemon's, and the files of a cell's directory that go with it.

use crate::Daemon;
use crate::peers::proto::{MigrateFileRequest, Range};
use cladefs_core::cell_dir::{OFFERED, STAGED};
use cladefs_core::{CellId, Errno};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
#[cfg(madsim)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tonic::Status;

#[doc(hidden)]
pub mod fuzz_hooks {
    use super::target;
    use crate::peers;
    use crate::peers::proto::{Formats, MigrateFileRequest, Range};
    use std::path::{Path, PathBuf};

    pub fn within(staged: &Path, path: &str) -> Option<PathBuf> {
        target::within(staged, path)
    }

    pub fn max_file_len(path: &str) -> u64 {
        target::max_file_len(path)
    }

    pub fn is_segment(relative: &str) -> bool {
        super::is_segment(relative)
    }

    pub fn gaps(data: &[(u64, u64)], len: u64) -> Vec<Range> {
        super::gaps(data, len)
    }

    pub fn validate_file_request(staged: &Path, request: &MigrateFileRequest) -> Result<bool, ()> {
        target::validate_file_request(staged, request).map(|dir| dir.is_some()).map_err(|_| ())
    }

    pub fn check_site(site: &str) -> Result<(), String> {
        peers::check_site(site)
    }

    pub fn check_migration_formats(migration: u64, theirs: Option<Formats>) -> Result<(), ()> {
        peers::check_migration_formats(migration, theirs).map_err(|_| ())
    }
}

/// Chunk size for peer cell tail transfers (1 MiB).
pub(super) const PIECE: usize = 1 << 20;

/// The files at the root of a cell's directory that say what the directory is, no part of the cell:
/// none is sent, nor taken from a peer. A cell whose making its source has not synced yet, still
/// `unmade` there, is made here once its hand-over has synced it.
const CONTROL: [&str; 4] = [local_cell::DELETED, local_cell::UNMADE, OFFERED, STAGED];

/// Bounds the number of hole punches a peer can request in one piece.
const HOLES_MOST: usize = 4096;

/// Default idle timeout for pre-copy scratch and grants.
pub const IDLE: Duration = Duration::from_secs(300);

/// Per-daemon fault injection, all but one of a target's, for deterministic madsim handover crash/timeout tests.
#[cfg(madsim)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TargetFault {
    /// Interrupts the target right after its move landed, its directory marked `staged` still, and
    /// holds off the hand-overs' sweeps while armed, so that restart tests cannot race them before
    /// `restart_host` (board 19223).
    AfterAccept,
    /// Holds the target's moves, their cells staged, for as long as it is armed.
    BeforeMoves,
    /// Holds a target that has just marked a copy staged, for as long as it is armed: it fails then,
    /// as one whose disk failed the marker's sync.
    MarkedStaged,
    FileUnanswered,
    /// Flips a bit of the next piece with data that a persistent hand-over's target reads from its
    /// source, live or closed, once: as what carried it, or either host's memory, may.
    PieceDamaged,
    /// Has the target refuse the cell it is asked to move.
    Refuses(Errno),
    /// Holds a source's aborts that found no offer, before they read the cell's head, for as long as
    /// it is armed.
    AbortLooked,
}

#[cfg(madsim)]
pub fn target_fault(daemon: &Daemon, fault: Option<TargetFault>) {
    *daemon.migrations.fault.armed.lock().unwrap() = fault;
}

/// How many calls the fault armed on `daemon` holds now: a test waits for them by this, as how long
/// a call takes to get there is the seed's.
#[cfg(madsim)]
pub fn fault_holds(daemon: &Daemon) -> usize {
    daemon.migrations.fault.held.load(Ordering::SeqCst)
}

/// The fault armed on a daemon ([`target_fault`]).
#[cfg(madsim)]
#[derive(Default)]
pub(super) struct Fault {
    armed: Mutex<Option<TargetFault>>,
    held: AtomicUsize,
}

#[cfg(madsim)]
impl Fault {
    pub(super) fn armed(&self) -> Option<TargetFault> {
        *self.armed.lock().unwrap()
    }

    /// Returns once `fault` is not armed.
    pub(super) async fn hold_while(&self, fault: TargetFault) {
        if self.armed() != Some(fault) {
            return;
        }
        let _held = Held::new(&self.held);
        while self.armed() == Some(fault) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// A call that a [`Fault`] holds, until it goes on or is dropped.
#[cfg(madsim)]
struct Held<'a>(&'a AtomicUsize);

#[cfg(madsim)]
impl<'a> Held<'a> {
    fn new(held: &'a AtomicUsize) -> Self {
        held.fetch_add(1, Ordering::SeqCst);
        Self(held)
    }
}

#[cfg(madsim)]
impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// `piece`, damaged if [`TargetFault::PieceDamaged`] is armed on `daemon`, which it then no longer is.
#[cfg(madsim)]
fn damaged(
    daemon: &Daemon,
    mut piece: crate::peers::proto::MigrateFileRequest,
) -> crate::peers::proto::MigrateFileRequest {
    let mut fault = daemon.migrations.fault.armed.lock().unwrap();
    if let Some(byte) = piece.bytes.first_mut()
        && *fault == Some(TargetFault::PieceDamaged)
    {
        *byte ^= 1;
        *fault = None;
    }
    piece
}

/// Per-daemon hand-over state (no process-wide statics).
pub(super) struct State {
    pub(super) pre_copy: handover::PreCopy,
    #[cfg(madsim)]
    pub(super) fault: Fault,
    pub(super) taking: Mutex<HashMap<CellId, Arc<tokio::sync::Mutex<()>>>>,
}

impl State {
    pub(super) fn new() -> Self {
        Self {
            pre_copy: handover::PreCopy::default(),
            #[cfg(madsim)]
            fault: Fault::default(),
            taking: Mutex::new(HashMap::new()),
        }
    }
}

/// Process-wide counters of hand-overs exported on `/metrics`.
#[derive(Default)]
pub(super) struct Counts {
    /// Cells this host closed and offered.
    pub offered: AtomicU64,
    /// Offers this host took back, the cell its own still.
    pub taken_back: AtomicU64,
    /// Cells that moved to this host.
    pub moved_here: AtomicU64,
    /// Rounds of live copies to this host.
    pub rounds: AtomicU64,
    pub sent_bytes: AtomicU64,
    pub taken_bytes: AtomicU64,
}

// The process's counts, every simulated host's together, as a process's metrics are.
pub(super) static COUNTS: Counts = Counts {
    offered: AtomicU64::new(0),
    taken_back: AtomicU64::new(0),
    moved_here: AtomicU64::new(0),
    rounds: AtomicU64::new(0),
    sent_bytes: AtomicU64::new(0),
    taken_bytes: AtomicU64::new(0),
};

pub(super) fn count(counter: &AtomicU64, n: u64) {
    counter.fetch_add(n, Ordering::Relaxed);
}

/// The status of a step that failed with `err`, `what` it was doing: with the errno of its cause,
/// so that the caller can tell a moment's trouble from a refusal (board 19531). Never `EEXIST`,
/// `EAGAIN` nor `EBUSY`, which are a hand-over's answers of who holds the cell, given by those that
/// know ([`crate::control::saying`]): a file found where none was meant to be would say the target
/// took it. Its code is `Internal`, whatever the errno: `FailedPrecondition` is a refusal, and a disk
/// read-only for a moment refuses nothing.
fn status(what: impl std::fmt::Display, err: impl Into<anyhow::Error>) -> Status {
    let err = cladefs_core::Error::new(err);
    let reason = format!("{what}: {err:#}");
    let errno = match crate::cells::errno_of(format_args!("{what}"), err) {
        Errno::EEXIST | Errno::EAGAIN | Errno::EBUSY => Errno::EIO,
        errno => errno,
    };
    let said = crate::control::saying(errno, reason);
    Status::with_metadata(tonic::Code::Internal, said.message(), said.metadata().clone())
}

async fn within<T>(
    bound: Duration,
    call: impl std::future::Future<Output = Result<tonic::Response<T>, Status>>,
) -> Result<T, Status> {
    match tokio::time::timeout(bound, call).await {
        Ok(answered) => answered.map(tonic::Response::into_inner),
        Err(_) => Err(Status::deadline_exceeded(format!("no answer within {bound:?}"))),
    }
}

fn client(
    daemon: &Daemon,
    address: &str,
) -> Result<(crate::peers::Client, crate::peers::PeerChannel), Errno> {
    crate::peers::client_on(daemon, address).map_err(|err| {
        log::warn!("cladefsd: migrating to {address}: {err}");
        Errno::EINVAL
    })
}

pub(super) fn idle_on(daemon: &Daemon) -> Duration {
    daemon.migration_idle.get().copied().unwrap_or(IDLE)
}

fn is_segment(relative: &str) -> bool {
    relative.starts_with("segments/")
        && !relative.rsplit('/').next().unwrap_or_default().starts_with("framing-")
}

async fn files(path: &Path) -> std::io::Result<Vec<(String, u64)>> {
    Ok(list_cell(path, false).await?.1)
}

async fn list_cell(path: &Path, live: bool) -> std::io::Result<(Vec<String>, Vec<(String, u64)>)> {
    use std::io::ErrorKind::NotFound;
    let mut directories = Vec::new();
    let mut found = Vec::new();
    let mut pending = vec![String::new()];
    while let Some(dir) = pending.pop() {
        let mut entries = match host_fs::aio::read_dir(path.join(&dir)).await {
            Err(e) if live && !dir.is_empty() && e.kind() == NotFound => continue,
            result => result?,
        };
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name().to_string_lossy().into_owned();
            let relative = if dir.is_empty() { name } else { format!("{dir}/{name}") };
            if CONTROL.contains(&relative.as_str()) {
                continue;
            }
            let metadata = match entry.metadata().await {
                Err(e) if live && e.kind() == NotFound => continue,
                result => result?,
            };
            if metadata.is_dir() {
                directories.push(relative.clone());
                pending.push(relative);
            } else {
                found.push((relative, metadata.len()));
            }
        }
    }
    directories.sort();
    found.sort();
    Ok((directories, found))
}

fn gaps(data: &[(u64, u64)], len: u64) -> Vec<Range> {
    let mut holes = Vec::new();
    let mut at = 0u64;
    for &(start, end) in data {
        let start = start.min(len);
        let end = end.min(len);
        if start > at {
            holes.push(Range { offset: at, len: start - at });
        }
        at = at.max(end);
    }
    if at < len {
        holes.push(Range { offset: at, len: len - at });
    }
    holes
}

pub(crate) mod handover;
#[cfg(madsim)]
pub use handover::stalled_pre_copy;
pub(super) mod target;
