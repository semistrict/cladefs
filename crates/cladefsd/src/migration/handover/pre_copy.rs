// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Live rounds produce disposable files only, in a directory of their own marked `staged`, with no
//! offer to move it by, held by its [`Scratch`] until it is done with: a sweep removes it from then
//! on, and the next boot's what a daemon that died left. The source may upload,
//! rewrite or unlink a file during a round. Only the closed source manifest
//! authorizes a hand-over, including every byte reused from a live round.

use super::*;
use crate::control::proto::{PreCopyCellHandoverRequest, PreCopyCellHandoverResponse};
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

/// What the target has of a cell before its source closed it.
pub(super) struct Scratch {
    key: Key,
    pub(super) path: PathBuf,
    pub(super) disk: Arc<ManagedDisk>,
    /// Keeps the sweep off it.
    pub(super) hold: AloneHold,
    /// The fingerprints of its pieces ([`index`]).
    pub(super) have: Vec<u8>,
    at: Instant,
}

impl Scratch {
    /// A new directory for the cell of `m`, empty but for its marker.
    pub(super) async fn new(d: &Arc<Daemon>, p: &Plan, m: &Placement) -> Result<Self, Status> {
        let pool = pool(d)?;
        let disk = pool.pick_disk().map_err(errno)?;
        let path = DiskPool::draw_dir(&disk, m.cell).await.map_err(errno)?;
        // Before the pool knows it: a sweep that found it first would take it for one that is gone.
        let hold = cells::hold_cell_alone(d, &path).await.map_err(errno)?;
        pool.set(m.cell, &path, CopyState::Staged);
        let made = async {
            aio::create_dir(&path).await.map_err(failed)?;
            aio::sync_dir(path.parent().ok_or_else(invalid)?).await.map_err(failed)?;
            let target = m.target_incarnation();
            let said = HandOver { plan: p.id, swaps: None, target, digest: [0; 32] };
            mark(d, &path, STAGED, said).await
        };
        match made.await {
            Ok(()) => {
                let (key, have, at) = (p.live, Vec::new(), Instant::now());
                Ok(Self { key, path, disk, hold, have, at })
            }
            Err(err) => {
                discard(d, m.cell, &path).await;
                Err(err)
            }
        }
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
    let mut grants = Vec::new();
    for m in &p.cells {
        let h = held(&b, m.cell).await?.head;
        if !m.at_source(&h) {
            return Err(stale());
        }
        cells::managed_cell_dir(d, m.cell).await.map_err(errno)?;
        grants.push((
            m.cell,
            Grant {
                key: p.live,
                mode: m.mode,
                epoch: h.epoch,
                stop: watch::channel(()).0,
                at: Instant::now(),
            },
        ));
    }
    d.migrations.pre_copy.grants.lock().unwrap().extend(grants);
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
// Wait for the matching holds to drop before the manager reopens a writer.
pub(super) async fn revoke(d: &Daemon, plan: &Plan) {
    let mut stopping = Vec::new();
    {
        let mut grants = d.migrations.pre_copy.grants.lock().unwrap();
        for m in &plan.cells {
            if grants.get(&m.cell).is_some_and(|g| g.key == plan.live)
                && let Some(g) = grants.remove(&m.cell)
            {
                g.stop.send_replace(());
                stopping.push(g.stop);
            }
        }
    }
    for stop in stopping {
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

/// Whether the directory at `path` is one a live copy of `cell` has.
pub(super) fn has(d: &Daemon, cell: CellId, path: &Path) -> bool {
    d.migrations.pre_copy.scratch.lock().unwrap().get(&cell).is_some_and(|s| s.path == path)
}

async fn forget(d: &Daemon, cell: CellId, key: Key) {
    if let Some(scratch) = take(d, cell, key) {
        discard(d, cell, &scratch.path).await;
    }
}

// Cancel before quiescence without touching the source head or fencing its uploader.
pub(crate) async fn cancel(d: &Arc<Daemon>, req: Option<CellHandover>) -> Result<(), Status> {
    cancel_plan(d, &Plan::decode(req.as_ref())?).await;
    Ok(())
}

pub(super) async fn cancel_plan(d: &Arc<Daemon>, p: &Plan) {
    revoke(d, p).await;
    let stop = d.migrations.pre_copy.pulls.lock().unwrap().get(&p.live).cloned();
    if let Some(stop) = stop {
        stop.send_replace(());
        stop.closed().await;
    }
    for m in &p.cells {
        let _taking = target::taking(d, m.cell).await;
        forget(d, m.cell, p.live).await;
    }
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
// arrive before a directory exists or between two members of a round.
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
            let mut counts = Counts::default();
            for &m in &p.cells {
                let _taking = target::taking(d, m.cell).await;
                if stop.has_changed().map_err(|_| stale())? {
                    return Err(stale());
                }
                let _reservation = pool(d)?.reserve_cell(m.cell).map_err(errno)?;
                refuse_a_cell_here(&pool(d)?.copies(m.cell)).await?;
                let state = &d.migrations.pre_copy;
                let other = state.scratch.lock().unwrap().get(&m.cell).map(|s| s.key);
                if let Some(key) = other.filter(|&key| key != p.live) {
                    forget(d, m.cell, key).await;
                }
                let mut scratch = match take(d, m.cell, p.live) {
                    Some(scratch) => scratch,
                    None => Scratch::new(d, &p, &m).await?,
                };
                let have = std::mem::take(&mut scratch.have);
                let round = async {
                    let into = (scratch.path.as_path(), have);
                    let pulled = pull(d, (&p, &m), &req.peer, None, into).await?;
                    // The next round's, computed while the VM still runs, never on the cutover path.
                    Ok((pulled, index(d, &scratch.path).await?))
                };
                let pulled = tokio::select! {
                    biased;
                    _ = stop.changed() => Err(stale()),
                    _ = tokio::time::sleep(Duration::from_secs(300)) => Err(Status::deadline_exceeded("live copy")),
                    result = round => result,
                };
                match pulled {
                    Ok((n, have)) => {
                        counts.add(n);
                        (scratch.have, scratch.at) = (have, Instant::now());
                        state.scratch.lock().unwrap().insert(m.cell, scratch);
                    }
                    Err(err) => {
                        discard(d, m.cell, &scratch.path).await;
                        return Err(err);
                    }
                }
            }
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

// Bind saved bytes to their exact location. File length is deliberately absent:
// appending to a log need not retransmit all its earlier complete chunks.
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
    pub(super) live: bool,
    keys: HashSet<Key>,
}
impl Have {
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub(super) fn decode(bytes: &[u8], live: bool) -> Result<Self, Status> {
        let (keys, rest) = bytes.as_chunks::<32>();
        if !rest.is_empty() || bytes.len() > MAX_HAVE {
            return Err(invalid());
        }
        let unique: HashSet<_> = keys.iter().copied().collect();
        if unique.len() != keys.len() {
            return Err(invalid());
        }
        Ok(Self { live, keys: unique })
    }
    pub(super) fn matches(&self, msg: &MigrateFileRequest) -> bool {
        !msg.bytes.is_empty()
            && !self.keys.is_empty()
            && self.keys.contains(&fingerprint(&msg.path, msg.offset, &msg.bytes))
    }
}

/// The fingerprints of the pieces at `root`, within the budget all live copies share.
async fn index(d: &Daemon, root: &Path) -> Result<Vec<u8>, Status> {
    let mut keys = Vec::new();
    for (path, len) in files(root).await.map_err(failed)? {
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
        || target::validate_file_request(Path::new(""), msg)?.is_some()
    {
        return Err(invalid());
    }
    Ok(n)
}

// An upload or compaction can remove files between any two rounds. Never
// let a stale log from staging participate in recovery.
pub(super) async fn prune(
    dir: &local_cell::HostDir,
    seen: &std::collections::BTreeSet<String>,
) -> Result<(), Status> {
    use local_cell::Dir as _;
    let tmp = dir.path();
    let (directories, documents) = super::super::list_cell(tmp, false).await.map_err(failed)?;
    for (path, _) in documents {
        if !seen.contains(&path) {
            host_fs::blocking_async(|| dir.remove(&path)).await.map_err(failed)?;
        }
    }
    for path in directories.into_iter().rev() {
        if !seen.contains(&format!("{path}/")) {
            aio::remove_dir(tmp.join(path)).await.map_err(failed)?;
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
            path in prop::sample::select(vec!["segments/one", "store.deleted", "../file", "logs/", "/absolute"]),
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
            prop_assert_eq!(Have::decode(&bytes, true).is_ok(), valid);
        }
    }
}
