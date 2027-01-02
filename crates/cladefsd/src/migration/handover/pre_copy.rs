// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Live rounds produce disposable files only, in a directory of their own, `staged` by no offer yet to
//! move it by, held by its [`Scratch`] until it is done with: a sweep removes it from then on. The
//! source may upload, rewrite or unlink a file during a round. Only what the source offers, whole,
//! authorizes a hand-over, including every byte reused from a live round.

use super::*;
use crate::control::proto::{PreCopyCellHandoverRequest, PreCopyCellHandoverResponse};
use local_cell::Described;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use tokio::{sync::watch, time::Instant};

type Key = [u8; 32];
const MAX_HAVE: usize = 96 * 1024 * 32; // fit a single gRPC request

#[derive(Default)]
pub(crate) struct PreCopy {
    grants: Mutex<HashMap<CellId, Grant>>,
    scratch: Mutex<HashMap<CellId, Scratch>>,
    pulls: Mutex<HashMap<Key, watch::Sender<()>>>,
}

struct Grant {
    key: Key,
    mode: Mode,
    epoch: u64,
    stop: watch::Sender<()>,
    at: Instant,
}

/// What the target has of a cell before its source offered it.
pub(super) struct Scratch {
    key: Key,
    pub(super) path: PathBuf,
    disk: Arc<ManagedDisk>,
    /// Its directory, there from when its source first said what the cell is ([`Self::making`]).
    pub(super) making: Option<MakingDir>,
    /// Keeps the sweep off it.
    pub(super) hold: AloneHold,
    /// The fingerprints of its pieces ([`fingerprints`]).
    pub(super) have: Vec<u8>,
    at: Instant,
}

impl Scratch {
    /// A new one of the cell of `p`, with nothing of it yet.
    pub(super) async fn new(d: &Arc<Daemon>, p: &Plan) -> Result<Self, Status> {
        let pool = pool(d)?;
        let disk = pool.pick_disk().map_err(errno)?;
        let path = DiskPool::dir_of(&disk, p.cell, p.draw_copy()).await.map_err(errno)?;
        // Before the pool knows it: a sweep that found it first would take it for one that is gone.
        let hold = cells::hold_cell_alone(d, &path).await.map_err(errno)?;
        pool.set(&path, CopyState::Staged(None));
        let (key, have, at) = (p.live, Vec::new(), Instant::now());
        Ok(Self { key, path, disk, making: None, hold, have, at })
    }

    /// Its directory, made unless it was before, for the cell that its source says is `described`:
    /// `ESTALE` if it said otherwise then.
    pub(super) async fn making(
        &mut self,
        d: &Daemon,
        described: Described,
    ) -> Result<&MakingDir, Status> {
        let making = match self.making.take() {
            Some(making) => making,
            None => {
                let begin = || MakingDir::begin(d.host.local(), &self.path, described.clone());
                host_fs::blocking_async(begin).await.map_err(failed)?
            }
        };
        let making = self.making.insert(making);
        match making.described() == described {
            true => Ok(making),
            false => Err(stale()),
        }
    }

    /// The cell that it brought, whole: its directory is a cell's from now on.
    pub(super) fn staged(self) -> Staged {
        let Self { path, disk, making, hold, .. } = self;
        making.expect("a directory, what was brought being in it").made();
        Staged { path, disk, _hold: hold }
    }
}

pub(super) fn key(plan: &CellHandover) -> Key {
    let mut live = plan.clone();
    for c in &mut live.cells {
        c.committed = 0;
        c.writer_epoch = 0;
    }
    Sha256::new()
        .chain_update(b"live-cell-copy")
        .chain_update(live.encode_to_vec())
        .finalize()
        .into()
}

pub(crate) async fn allow(d: &Arc<Daemon>, req: Option<CellHandover>) -> Result<(), Status> {
    let p = Plan::decode(req.as_ref())?;
    peers::check_on(d, &[]).map_err(errno)?;
    let b = daemon_bucket_on(d).map_err(errno)?;
    let h = cladefs_core::caller::until_gone(held(&b, p.cell))
        .await
        .ok_or_else(|| errno(Errno::ECONNABORTED))??
        .head;
    if !p.at_source(&h) {
        return Err(stale());
    }
    cells::managed_cell_dir(d, p.cell).await.map_err(errno)?;
    if cladefs_core::caller::is_gone() {
        return Err(errno(Errno::ECONNABORTED));
    }
    let grant = Grant {
        key: p.live,
        mode: p.mode,
        epoch: h.epoch,
        stop: watch::channel(()).0,
        at: Instant::now(),
    };
    d.migrations.pre_copy.grants.lock().unwrap().insert(p.cell, grant);
    Ok(())
}

pub(super) fn authorized(
    d: &Daemon,
    cell: CellId,
    key: &[u8],
) -> Result<(Mode, u64, watch::Receiver<()>), Status> {
    let mut grants = d.migrations.pre_copy.grants.lock().unwrap();
    let grant = grants.get_mut(&cell).ok_or_else(stale)?;
    if grant.key != key || grant.at.elapsed() >= super::super::idle_on(d) {
        return Err(stale());
    }
    grant.at = Instant::now();
    Ok((grant.mode, grant.epoch, grant.stop.subscribe()))
}

// Revoke while a read is acquiring its hold or blocked on the wire.
// Wait for the matching hold to drop before the manager reopens a writer.
pub(super) async fn revoke(d: &Daemon, plan: &Plan) {
    let stopping = {
        let mut grants = d.migrations.pre_copy.grants.lock().unwrap();
        match grants.get(&plan.cell) {
            Some(grant) if grant.key == plan.live => grants.remove(&plan.cell),
            _ => None,
        }
    };
    if let Some(Grant { stop, .. }) = stopping {
        stop.send_replace(());
        stop.closed().await;
    }
}

// The cell's taking lock serializes rounds with acceptance, cancellation and expiry.
/// Takes what a live copy of `cell` by the plan of `key` brought: whoever has it now removes it,
/// moves it, or puts it back.
pub(super) fn take(d: &Daemon, cell: CellId, key: Key) -> Option<Scratch> {
    let mut scratch = d.migrations.pre_copy.scratch.lock().unwrap();
    scratch.get(&cell).filter(|s| s.key == key)?;
    scratch.remove(&cell)
}

/// Ends the live copy of `cell` kept here between its rounds, whichever plan's, its [`target::taking`]
/// held: whether there was one. Whoever waits for its directory with that held would wait for good
/// otherwise, as all that lets go of the directory takes it first.
pub(crate) async fn end_kept(d: &Daemon, cell: CellId) -> bool {
    let kept = d.migrations.pre_copy.scratch.lock().unwrap().remove(&cell);
    let Some(scratch) = kept else { return false };
    discard(d, scratch).await;
    true
}

async fn forget(d: &Daemon, cell: CellId, key: Key) {
    if let Some(scratch) = take(d, cell, key) {
        discard(d, scratch).await;
    }
}

// Cancel before quiescence without touching the source head or fencing its uploader.
pub(crate) async fn cancel(d: &Arc<Daemon>, req: Option<CellHandover>) -> Result<(), Status> {
    cancel_plan(d, &Plan::decode(req.as_ref())?).await.map_err(errno)?;
    Ok(())
}

pub(super) async fn cancel_plan(d: &Arc<Daemon>, p: &Plan) -> Result<(), Errno> {
    revoke(d, p).await;
    let stop = d.migrations.pre_copy.pulls.lock().unwrap().get(&p.live).cloned();
    if let Some(stop) = stop {
        stop.send_replace(());
        cladefs_core::caller::until_gone(stop.closed()).await.ok_or(Errno::ECONNABORTED)?;
    }
    let _taking = target::taking_cancelable(d, p.cell).await?;
    forget(d, p.cell, p.live).await;
    Ok(())
}

pub(crate) async fn reap(d: &Arc<Daemon>, idle: Duration) {
    let state = &d.migrations.pre_copy;
    state.grants.lock().unwrap().retain(|_, g| g.at.elapsed() < idle);
    let expired: Vec<_> = state
        .scratch
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, s)| s.at.elapsed() >= idle)
        .map(|(c, s)| (*c, s.key))
        .collect();
    for (cell, key) in expired {
        let _taking = target::taking(d, cell).await;
        let expired =
            state.scratch.lock().unwrap().get(&cell).is_some_and(|s| s.at.elapsed() >= idle);
        if expired {
            forget(d, cell, key).await;
        }
    }
}

// Register the entire request before its first await. A cancellation can
// arrive before a directory exists.
struct Pull {
    daemon: Arc<Daemon>,
    key: Key,
}

impl Drop for Pull {
    fn drop(&mut self) {
        self.daemon.migrations.pre_copy.pulls.lock().unwrap().remove(&self.key);
    }
}

pub(crate) async fn pre_copy(
    d: &Arc<Daemon>,
    req: PreCopyCellHandoverRequest,
) -> Result<PreCopyCellHandoverResponse, Status> {
    let p = Plan::decode(req.plan.as_ref())?;
    p.names_as_target(d)?;
    if !(1..=16).contains(&req.max_rounds) {
        return Err(invalid());
    }
    peers::check_on(d, std::slice::from_ref(&req.peer)).map_err(errno)?;
    let (signal, mut stop) = watch::channel(());
    {
        let mut pulls = d.migrations.pre_copy.pulls.lock().unwrap();
        let std::collections::hash_map::Entry::Vacant(slot) = pulls.entry(p.live) else {
            return Err(Status::already_exists("live copy already running"));
        };
        slot.insert(signal);
    }
    let running = Pull { daemon: d.clone(), key: p.live };
    target::to_the_end(d, async move {
        let d = &running.daemon;
        let mut result = PreCopyCellHandoverResponse::default();
        for round in 1..=req.max_rounds {
            let counts = {
                let _taking = target::taking(d, p.cell).await;
                if stop.has_changed().map_err(|_| stale())? {
                    return Err(stale());
                }
                let _reservation = pool(d)?.reserve_cell(p.cell).map_err(errno)?;
                refuse_a_cell_here(&pool(d)?.copies(p.cell))?;
                let state = &d.migrations.pre_copy;
                let other = state.scratch.lock().unwrap().get(&p.cell).map(|s| s.key);
                if let Some(key) = other.filter(|&key| key != p.live) {
                    forget(d, p.cell, key).await;
                }
                let mut scratch = match take(d, p.cell, p.live) {
                    Some(scratch) => scratch,
                    None => Scratch::new(d, &p).await?,
                };
                let round = async {
                    let pulled = pull(d, &p, &req.peer, None, &mut scratch).await?;
                    // The next round's, computed while the VM still runs, never on the cutover path.
                    Ok((pulled, fingerprints(d, &scratch.path).await?))
                };
                let pulled = tokio::select! {
                    biased;
                    _ = stop.changed() => Err(stale()),
                    _ = tokio::time::sleep(Duration::from_secs(300)) => Err(Status::deadline_exceeded("live copy")),
                    result = round => result,
                };
                match pulled {
                    Ok((counts, have)) => {
                        (scratch.have, scratch.at) = (have, Instant::now());
                        state.scratch.lock().unwrap().insert(p.cell, scratch);
                        counts
                    }
                    Err(err) => {
                        discard(d, scratch).await;
                        return Err(err);
                    }
                }
            };
            super::count(&super::COUNTS.rounds, 1);
            result.rounds = round;
            result.transferred_bytes += counts.sent;
            result.last_round_bytes = counts.sent;
            result.reused_bytes = counts.reused;
            if counts.sent <= req.stop_below_bytes {
                break;
            }
        }
        Ok(result)
    })
    .await
}

#[derive(Default)]
pub(super) struct Counts {
    pub(super) sent: u64,
    pub(super) reused: u64,
}
impl Counts {
    pub(super) fn add(&mut self, other: Self) {
        self.sent += other.sent;
        self.reused += other.reused;
    }
}

// Bind saved bytes to their exact location. File length is deliberately absent: a file that grew need
// not have all its earlier whole pieces sent again.
fn fingerprint(path: &str, offset: u64, bytes: &[u8]) -> Key {
    Sha256::new()
        .chain_update((path.len() as u64).to_le_bytes())
        .chain_update(path.as_bytes())
        .chain_update(offset.to_le_bytes())
        .chain_update(bytes)
        .finalize()
        .into()
}

pub(super) struct Have {
    keys: HashSet<Key>,
}
impl Have {
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub(super) fn decode(bytes: &[u8]) -> Result<Self, Status> {
        let (keys, rest) = bytes.as_chunks::<32>();
        if !rest.is_empty() || bytes.len() > MAX_HAVE {
            return Err(invalid());
        }
        let unique: HashSet<_> = keys.iter().copied().collect();
        if unique.len() != keys.len() {
            return Err(invalid());
        }
        Ok(Self { keys: unique })
    }
    pub(super) fn matches(&self, msg: &MigrateFileRequest) -> bool {
        !msg.bytes.is_empty()
            && !self.keys.is_empty()
            && self.keys.contains(&fingerprint(&msg.path, msg.offset, &msg.bytes))
    }
}

/// The fingerprints of the pieces at `root`, within the budget all live copies share.
async fn fingerprints(d: &Daemon, root: &Path) -> Result<Vec<u8>, Status> {
    let mut keys = Vec::new();
    for (path, len) in files(root, false).await.map_err(failed)? {
        let full = root.join(&path);
        let file = aio::File::open(&full).await.map_err(failed)?;
        bucket_cell::direct::aio::bypass(&file, &full).await.map_err(failed)?;
        for offset in (0..len).step_by(PIECE) {
            if keys.len() == MAX_HAVE {
                return Err(invalid());
            }
            let mut bytes = vec![0; (len - offset).min(PIECE as u64) as usize];
            bucket_cell::direct::aio::read_at(&file, &mut bytes, offset).await.map_err(failed)?;
            keys.extend_from_slice(&fingerprint(&path, offset, &bytes));
        }
    }
    let scratch = d.migrations.pre_copy.scratch.lock().unwrap();
    let held = scratch.values().map(|s| s.have.len()).sum::<usize>();
    if held + keys.len() > 32 << 20 {
        return Err(Status::resource_exhausted("live copy fingerprint budget"));
    }
    Ok(keys)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(super) fn piece_len(msg: &MigrateFileRequest, reused: u32) -> Result<u64, Status> {
    if reused == 0 {
        return Ok(msg.bytes.len() as u64);
    }
    let n = u64::from(reused);
    if !msg.bytes.is_empty()
        || !msg.offset.is_multiple_of(PIECE as u64)
        || msg.len.checked_sub(msg.offset).map(|left| left.min(PIECE as u64)) != Some(n)
    {
        return Err(invalid());
    }
    target::validate_file_request(Path::new(""), msg)?;
    Ok(n)
}

// An upload or compaction can remove files between any two rounds: what is staged is what the source
// has, file for file. Directories that are empty now say nothing.
pub(super) async fn prune(
    dir: &local_cell::HostDir,
    seen: &std::collections::BTreeSet<String>,
) -> Result<(), Status> {
    use local_cell::Dir as _;
    for (path, _) in files(dir.path(), false).await.map_err(failed)? {
        if !seen.contains(&path) {
            host_fs::blocking_async(|| dir.remove(&path)).await.map_err(failed)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        // These references skip the ordinary data write. Exercise the same
        // path and length restrictions, plus exact, non-overlapping pieces.
        #[test]
        fn references_cover_only_complete_chunks(
            offset in prop_oneof![Just(0), Just(1), Just(1 << 20), Just(u64::MAX), any::<u64>()],
            len in prop_oneof![Just(0), Just(1), Just(1 << 20), Just((1 << 20) + 1), Just(1 << 30), Just((1 << 30) + 1), Just(u64::MAX), any::<u64>()],
            reused in prop_oneof![Just(1), Just(1 << 20), Just((1 << 20) + 1), Just(u32::MAX), 1..u32::MAX],
            path in prop::sample::select(vec!["segments/one", "../file", "logs/", "/absolute"]),
            payload in any::<bool>(),
        ) {
            let msg = MigrateFileRequest {
                path: path.to_owned(), offset, len,
                bytes: if payload { vec![1] } else { Vec::new() },
                ..Default::default()
            };
            let valid = !payload && path == "segments/one" && len <= 1 << 30
                && offset.is_multiple_of(1 << 20) && offset < len
                && offset.saturating_add(u64::from(reused)) == len.min(offset.saturating_add(1 << 20));
            prop_assert_eq!(piece_len(&msg, reused).is_ok(), valid);
        }

        #[test]
        fn inventories_are_bounded_sets(
            count in prop_oneof![Just(0usize), Just(1), 2usize..64],
            extra in prop_oneof![Just(0usize), 1usize..32],
            duplicate in any::<bool>(),
            oversized in any::<bool>(),
        ) {
            let mut bytes = Vec::new();
            for i in 0..count {
                bytes.extend_from_slice(&[if duplicate { 0 } else { i as u8 }; 32]);
            }
            bytes.resize(if oversized { MAX_HAVE + 32 } else { bytes.len() + extra }, 0);
            let valid = !oversized && extra == 0 && (!duplicate || count < 2);
            prop_assert_eq!(Have::decode(&bytes).is_ok(), valid);
        }
    }
}
