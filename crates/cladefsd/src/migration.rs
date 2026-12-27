// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What hand-overs of cells between hosts share ([`handover`]): their bounds, their counts, the state
//! of a daemon's, and the files of a cell's directory that go with it.

use crate::Daemon;
use crate::peers::proto::{MigrateFileRequest, Range};
use cladefs_core::{CellId, Errno};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;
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

    pub fn cell_path_in_roots(roots: &[PathBuf], to: &str) -> Option<PathBuf> {
        target::cell_path_in_roots(roots, to)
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

/// Bounds the number of hole punches a peer can request in one piece.
const HOLES_MOST: usize = 4096;

/// Default idle timeout for pre-copy scratch and grants.
pub const IDLE: Duration = Duration::from_secs(300);

/// How long a daemon remembers that it aborted a hand-over, and the longest that a start may have
/// waited for its cell's lock, so that it finds any abort that overtook it.
const ABORTED_KEPT: Duration = Duration::from_secs(24 * 60 * 60);

/// Per-target fault injection for deterministic madsim handover crash/timeout tests.
#[cfg(madsim)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TargetFault {
    /// Interrupts the target as soon as the cell is its own by the bucket (before local
    /// install) and holds off `handover::reap` staging recovery while armed so restart-recovery
    /// tests cannot race a periodic reaper tick before `restart_host` (board 19223).
    AfterAccept,
    /// Interrupts the target once it staged the cell, before it takes it.
    BeforeAccept,
    FileUnanswered,
    /// Flips a bit of the next piece with data that a persistent hand-over's target reads from its
    /// source, live or closed, once: as what carried it, or either host's memory, may.
    PieceDamaged,
}

#[cfg(madsim)]
pub fn target_fault(daemon: &Daemon, fault: Option<TargetFault>) {
    *daemon.migrations.fault.lock().unwrap() = fault;
}

/// `piece`, damaged if [`TargetFault::PieceDamaged`] is armed on `daemon`, which it then no longer is.
#[cfg(madsim)]
fn damaged(
    daemon: &Daemon,
    mut piece: crate::peers::proto::MigrateFileRequest,
) -> crate::peers::proto::MigrateFileRequest {
    let mut fault = daemon.migrations.fault.lock().unwrap();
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
    pub(super) fault: Mutex<Option<TargetFault>>,
    pub(super) taking: Mutex<HashMap<CellId, Arc<tokio::sync::Mutex<()>>>>,
    /// What hand-overs staged of cells that are this host's, or may be yet: a cell's opening
    /// installs it first.
    pending_installs: Mutex<BTreeMap<CellId, handover::Stage>>,
    /// The hand-overs aborted here, and when: a start of one that its abort overtook reserves
    /// nothing. In memory, as such a start ends with this daemon.
    aborted: Mutex<HashMap<handover::Id, Instant>>,
}

impl State {
    pub(super) fn new() -> Self {
        Self {
            pre_copy: handover::PreCopy::default(),
            #[cfg(madsim)]
            fault: Mutex::new(None),
            taking: Mutex::new(HashMap::new()),
            pending_installs: Mutex::new(BTreeMap::new()),
            aborted: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn note_pending_install(&self, stage: handover::Stage) {
        self.pending_installs.lock().unwrap().insert(stage.cell, stage);
    }

    pub(super) fn clear_pending_install(&self, cell: CellId) {
        self.pending_installs.lock().unwrap().remove(&cell);
    }

    pub(super) fn pending_install(&self, cell: CellId) -> Option<handover::Stage> {
        self.pending_installs.lock().unwrap().get(&cell).cloned()
    }

    fn note_aborted(&self, id: handover::Id) {
        self.aborted.lock().unwrap().insert(id, Instant::now());
    }

    /// Whether an abort of `id` overtook its start, asked at `asked`, or may have. Under the cell's
    /// `taking`, which an abort holds as it is noted.
    fn overtaken(&self, id: &handover::Id, asked: Instant) -> bool {
        // Held over both, or an abort could be forgotten between them.
        let aborted = self.aborted.lock().unwrap();
        asked.elapsed() >= ABORTED_KEPT || aborted.contains_key(id)
    }

    fn forget_aborted(&self) {
        self.aborted.lock().unwrap().retain(|_, at| at.elapsed() < ABORTED_KEPT);
    }
}

/// Process-wide counters of hand-overs exported on `/metrics`.
#[derive(Default)]
pub(super) struct Counts {
    /// Cells this host closed and offered.
    pub offered: AtomicU64,
    /// Cells this host had offered and took back, its own still.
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
            if matches!(relative.as_str(), "store.deleted") {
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
