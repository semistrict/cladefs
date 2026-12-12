// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Per-cell POSIX WAL replay and segment retention. Segment numbers do not
//! change on rollover, so an active pin and a closed pin are the same pin.

use super::{CellId, ChunkKind, KeyId, RecoveredEntry, RecoveredPart, Salt};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

/// One exclusive opening. A kept taking can reuse a head epoch, so the Arc
/// identity also distinguishes consecutive openings of that taking.
pub(super) struct WalOpening {
    pub(super) cell: CellId,
    pub(super) head_epoch: u64,
}

struct Watermark {
    opening: Arc<WalOpening>,
    through: u64,
}

#[derive(Default)]
struct CellState {
    release: Option<Watermark>,
    entries: BTreeMap<u64, RecoveredEntry>,
    reset: Option<RecoveredPart>,
    partials: BTreeMap<(u64, u64), PartialMulti>,
    /// Segment number -> highest commit still pinning it.
    pins: BTreeMap<u64, u64>,
}

#[derive(Default)]
pub(super) struct Cells {
    cells: HashMap<CellId, CellState>,
    /// Reverse index for reclaim and pressure notifications. No commit
    /// numbers here: only CellState decides when a pin is satisfied.
    pinning: BTreeMap<u64, BTreeSet<CellId>>,
    #[cfg(madsim)]
    observed: HashMap<CellId, Observed>,
}

// Independent of pin accounting, release requests and replay locator
// removal. Record actual syncs and the uploader's observed durability.
#[cfg(madsim)]
struct Observed {
    opening: Arc<WalOpening>,
    acked: u64,
    durable: u64,
    synced: BTreeMap<u64, u64>,
}

impl Cells {
    #[cfg(madsim)]
    pub(super) fn observe_acked(&mut self, opening: &Arc<WalOpening>, through: u64) {
        if let Some(obs) = self.observed.get_mut(&opening.cell)
            && Arc::ptr_eq(&obs.opening, opening)
        {
            obs.acked = obs.acked.max(through);
        }
    }

    #[cfg(madsim)]
    pub(super) fn observe_durable(&mut self, opening: &Arc<WalOpening>, through: u64) {
        if let Some(obs) = self.observed.get_mut(&opening.cell)
            && Arc::ptr_eq(&obs.opening, opening)
        {
            obs.durable = obs.durable.max(through);
            obs.synced.retain(|_, seq| *seq > obs.durable);
        }
    }

    /// Adopt the existing replay evidence, never the previous writer's
    /// release authority. Even a cell with no entries may have a watermark.
    pub(super) fn open(&mut self, cell: CellId, head_epoch: u64) -> Arc<WalOpening> {
        // A cancelled multipart append from a prior opening cannot be finished
        // by this one; clear abandoned partials and lower or drop their pins
        // while preserving completed entries, resets, and unverified startup
        // pre-reset pins (review 1088 #5802).
        self.clear_partials(cell);
        let opening = Arc::new(WalOpening { cell, head_epoch });
        let state = self.cells.entry(cell).or_default();
        state.release = Some(Watermark { opening: opening.clone(), through: 0 });
        #[cfg(madsim)]
        self.observed.insert(
            cell,
            Observed { opening: opening.clone(), acked: 0, durable: 0, synced: BTreeMap::new() },
        );
        opening
    }

    fn clear_partials(&mut self, cell: CellId) {
        let Some(state) = self.cells.get_mut(&cell) else { return };
        if state.partials.is_empty() {
            return;
        }
        let partial_segs: BTreeSet<u64> = state
            .partials
            .values()
            .flat_map(|partial| partial.parts.iter().map(|part| part.seg_seq))
            .collect();
        state.partials.clear();
        let reset = state.reset;
        let mut recomputed: BTreeMap<u64, u64> = BTreeMap::new();
        for seg in partial_segs {
            // Preserve unverified startup pre-reset pins untouched; live partials
            // only exist in segments at or after any reset boundary.
            if reset.is_some_and(|r| seg < r.seg_seq) {
                continue;
            }
            let mut max = reset.filter(|r| r.seg_seq == seg).map_or(0, |r| r.commit_seq.max(1));
            for entry in state.entries.values() {
                if entry.parts.iter().any(|p| p.seg_seq == seg) {
                    max = max.max(entry.commit_seq.max(1));
                }
            }
            recomputed.insert(seg, max);
        }
        for (seg, max) in recomputed {
            if max > 0 {
                if let Some(pin) = state.pins.get_mut(&seg) {
                    *pin = max;
                }
            } else if state.pins.remove(&seg).is_some()
                && let Some(members) = self.pinning.get_mut(&seg)
            {
                members.remove(&cell);
                if members.is_empty() {
                    self.pinning.remove(&seg);
                }
            }
        }
    }

    pub(super) fn current(&self, opening: &Arc<WalOpening>) -> bool {
        self.cells
            .get(&opening.cell)
            .and_then(|s| s.release.as_ref())
            .is_some_and(|r| Arc::ptr_eq(&r.opening, opening))
    }

    pub(super) fn check_epoch(&self, cell: CellId, epoch: u64) -> Result<(), super::WalError> {
        if let Some(release) = self.cells.get(&cell).and_then(|s| s.release.as_ref())
            && release.opening.head_epoch != epoch
        {
            return Err(super::WalError::Sync(format!(
                "stale WAL writer for {cell} at epoch {epoch}"
            )));
        }
        Ok(())
    }

    pub(super) fn close(&mut self, opening: &Arc<WalOpening>) {
        if self.current(opening) && self.cells[&opening.cell].pins.is_empty() {
            self.cells.remove(&opening.cell);
            #[cfg(madsim)]
            self.observed.remove(&opening.cell);
        }
    }

    pub(super) fn pinning(&self, segment: u64) -> impl Iterator<Item = CellId> + '_ {
        self.pinning.get(&segment).into_iter().flatten().copied()
    }

    pub(super) fn can_reclaim(&self, segment: u64) -> bool {
        if self.pinning.contains_key(&segment) {
            return false;
        }
        #[cfg(madsim)]
        for (&cell, obs) in &self.observed {
            if let Some(seq) = obs.synced.get(&segment) {
                panic!(
                    "reclaiming WAL segment {segment} with synced {cell} epoch {} commit {seq} above durable {}",
                    obs.opening.head_epoch, obs.durable
                );
            }
        }
        true
    }

    fn pin(&mut self, cell: CellId, segment: u64, commit: u64) {
        let state = self.cells.entry(cell).or_default();
        let pin = state.pins.entry(segment).or_insert_with(|| {
            self.pinning.entry(segment).or_default().insert(cell);
            0
        });
        *pin = (*pin).max(commit);
    }

    fn retain_pins(&mut self, cell: CellId, keep: impl Fn(u64, u64) -> bool) {
        let Some(state) = self.cells.get_mut(&cell) else { return };
        state.pins.retain(|&segment, max| {
            if keep(segment, *max) {
                return true;
            }
            let members = self.pinning.get_mut(&segment).expect("indexed WAL pin");
            members.remove(&cell);
            if members.is_empty() {
                self.pinning.remove(&segment);
            }
            false
        });
    }

    pub(super) fn recovered(&self, cutoff: u64) -> Vec<CellId> {
        let mut cells: Vec<_> = self
            .cells
            .keys()
            .copied()
            .filter(|&cell| self.has_startup_entries(cell, cutoff))
            .collect();
        cells.sort_unstable();
        cells
    }

    pub(super) fn has_startup_entries(&self, cell: CellId, cutoff: u64) -> bool {
        self.cells.get(&cell).is_some_and(|state| {
            state.reset.is_some_and(|p| p.seg_seq <= cutoff)
                || state.entries.values().any(|e| e.parts.iter().any(|p| p.seg_seq <= cutoff))
        })
    }

    pub(super) fn has_recovered(&self, cell: CellId) -> bool {
        self.cells.get(&cell).is_some_and(|s| !s.entries.is_empty() || s.reset.is_some())
    }

    pub(super) fn entries(&self, cell: CellId) -> Vec<RecoveredEntry> {
        self.cells.get(&cell).map(|s| s.entries.values().cloned().collect()).unwrap_or_default()
    }

    pub(super) fn reset(&self, cell: CellId) -> Option<RecoveredPart> {
        self.cells.get(&cell).and_then(|s| s.reset)
    }

    pub(super) fn discard_recovered(&mut self, cell: CellId, cutoff: u64) {
        if let Some(state) = self.cells.get_mut(&cell) {
            state.entries.retain(|_, e| e.parts.iter().any(|p| p.seg_seq > cutoff));
            if state.reset.is_some_and(|p| p.seg_seq <= cutoff) {
                state.reset = None;
            }
            self.retain_pins(cell, |seg, _| seg > cutoff);
        }
    }

    pub(super) fn verified(&mut self, cell: CellId, reset: RecoveredPart) {
        let Some(state) = self.cells.get(&cell) else { return };
        let max = state
            .entries
            .values()
            .filter(|e| e.parts.iter().any(|p| p.seg_seq == reset.seg_seq))
            .map(|e| e.commit_seq)
            .max()
            .unwrap_or(0)
            .max(reset.commit_seq.max(1));
        self.retain_pins(cell, |seg, _| seg > reset.seg_seq);
        self.pin(cell, reset.seg_seq, max);
    }

    pub(super) fn discard(&mut self, cell: CellId) {
        self.retain_pins(cell, |_, _| false);
        if let Some(state) = self.cells.get_mut(&cell) {
            let release = state.release.take().map(|mut r| {
                r.through = 0;
                r
            });
            *state = CellState { release, ..Default::default() };
        }
        // A discard (`discard_cell_on_open` or a fresh `ChunkKind::Reset` after a
        // cold-caught-up detach or an un-acknowledged failed append attempt) drops
        // prior segment pins; verify no acknowledged commit is still un-durable
        // before clearing the tracked synced-segment map.
        #[cfg(madsim)]
        if let Some(obs) = self.observed.get_mut(&cell) {
            assert!(
                obs.acked <= obs.durable,
                "discarding WAL entries for {cell} epoch {} with acked {} above durable {}",
                obs.opening.head_epoch,
                obs.acked,
                obs.durable,
            );
            obs.synced.clear();
        }
    }

    pub(super) fn release(&mut self, opening: &Arc<WalOpening>, through: u64) -> bool {
        let cell = opening.cell;
        let Some(state) = self.cells.get_mut(&cell) else { return false };
        let Some(release) = &mut state.release else { return false };
        if !Arc::ptr_eq(&release.opening, opening) {
            return false;
        }
        release.through = release.through.max(through);
        state.entries.retain(|&seq, _| seq > through);
        // Remaining entries are strictly post-reset (review 932 #5399).
        if state.reset.is_some_and(|p| p.commit_seq <= through) {
            state.reset = None;
        }
        state.partials.retain(|&(_, seq), _| seq > through);
        self.retain_pins(cell, |_, max| max > through);
        true
    }

    pub(super) fn synced(&mut self, cell: CellId, epoch: u64, part: RecoveredPart) {
        // Reject in-flight writes from a superseded opening that passed
        // `check_epoch` before `open_cell` ran so they can neither pin/index
        // stale commits nor discard the new opening on `Reset` (review 1088 #5801).
        if self.check_epoch(cell, epoch).is_err() {
            return;
        }
        if part.kind == ChunkKind::Reset {
            self.discard(cell);
            self.cells.entry(cell).or_default().reset = Some(part);
        } else {
            let state = self.cells.entry(cell).or_default();
            #[cfg(madsim)]
            if let Some(obs) = self.observed.get_mut(&cell)
                && obs.opening.head_epoch == epoch
                && part.commit_seq > obs.durable
            {
                obs.synced
                    .entry(part.seg_seq)
                    .and_modify(|n| *n = (*n).max(part.commit_seq))
                    .or_insert(part.commit_seq);
            }
            if state
                .release
                .as_ref()
                .is_some_and(|r| r.opening.head_epoch == epoch && part.commit_seq <= r.through)
            {
                return;
            }
            index_wal_part(cell, epoch, part, &mut state.partials, &mut state.entries, false);
        }
        // Live partials must stay pinned while the rest is being appended.
        self.pin(cell, part.seg_seq, part.commit_seq.max(1));
    }

    pub(super) fn scanned(&mut self, cell: CellId, epoch: u64, part: RecoveredPart) {
        let state = self.cells.entry(cell).or_default();
        if part.kind == ChunkKind::Reset {
            // Keep pre-reset pins until the reader authenticates this boundary
            // under the cell's DEK (review 916 #5348, #5349).
            state.entries.clear();
            state.partials.clear();
            state.reset = Some(part);
            self.pin(cell, part.seg_seq, part.commit_seq.max(1));
        } else if let Some(parts) =
            index_wal_part(cell, epoch, part, &mut state.partials, &mut state.entries, true)
        {
            // Only complete commits survive startup (review 916 #5350).
            for p in parts {
                self.pin(cell, p.seg_seq, part.commit_seq.max(1));
            }
        }
    }

    pub(super) fn finish_scan(&mut self) {
        self.cells.retain(|_, state| {
            state.partials.clear();
            !state.pins.is_empty()
        });
    }
}

struct PartialMulti {
    streamed: bool,
    key_id: KeyId,
    salt: Salt,
    parts: Vec<RecoveredPart>,
}

/// Indexes one non-`Reset` [`RecoveredPart`] into `partials` and `recovered`, returning the
/// completed [`RecoveredEntry`]'s parts when this part completes a commit (`Full`, `Last`, or
/// `StreamEnd`) in $O(\log N)$ time (review 916 #5350, #5351, #5355).
fn index_wal_part(
    cell: CellId,
    head_epoch: u64,
    part: RecoveredPart,
    partials: &mut BTreeMap<(u64, u64), PartialMulti>,
    recovered: &mut BTreeMap<u64, RecoveredEntry>,
    collect_completed: bool,
) -> Option<Vec<RecoveredPart>> {
    let key = (head_epoch, part.commit_seq);
    match part.kind {
        ChunkKind::Full => {
            partials.remove(&key);
            let parts = vec![part];
            let ret = if collect_completed { Some(parts.clone()) } else { None };
            recovered.insert(
                part.commit_seq,
                RecoveredEntry {
                    cell,
                    head_epoch,
                    commit_seq: part.commit_seq,
                    key_id: part.key_id,
                    streamed: false,
                    parts,
                },
            );
            ret
        }
        ChunkKind::First => {
            partials.insert(
                key,
                PartialMulti {
                    streamed: false,
                    key_id: part.key_id,
                    salt: part.salt,
                    parts: vec![part],
                },
            );
            None
        }
        ChunkKind::Middle => {
            if let Some(acc) = partials.get_mut(&key) {
                let expected_idx = usize::try_from(part.part_idx);
                if !acc.streamed
                    && expected_idx == Ok(acc.parts.len())
                    && acc.key_id == part.key_id
                    && acc.salt == part.salt
                {
                    acc.parts.push(part);
                } else {
                    partials.remove(&key);
                }
            }
            None
        }
        ChunkKind::Last => {
            if let Some(mut acc) = partials.remove(&key) {
                let expected_idx = usize::try_from(part.part_idx);
                if !acc.streamed
                    && expected_idx == Ok(acc.parts.len())
                    && acc.key_id == part.key_id
                    && acc.salt == part.salt
                {
                    acc.parts.push(part);
                    let parts = acc.parts.clone();
                    recovered.insert(
                        part.commit_seq,
                        RecoveredEntry {
                            cell,
                            head_epoch,
                            commit_seq: part.commit_seq,
                            key_id: acc.key_id,
                            streamed: false,
                            parts: acc.parts,
                        },
                    );
                    return Some(parts);
                }
            }
            None
        }
        ChunkKind::StreamPart => {
            if part.part_idx == 0 {
                partials.insert(
                    key,
                    PartialMulti {
                        streamed: true,
                        key_id: part.key_id,
                        salt: part.salt,
                        parts: vec![part],
                    },
                );
            } else if let Some(acc) = partials.get_mut(&key) {
                let expected_idx = usize::try_from(part.part_idx);
                if acc.streamed
                    && expected_idx == Ok(acc.parts.len())
                    && acc.key_id == part.key_id
                    && acc.salt == part.salt
                {
                    acc.parts.push(part);
                } else {
                    partials.remove(&key);
                }
            }
            None
        }
        ChunkKind::StreamEnd => {
            if part.part_idx == 0 {
                partials.remove(&key);
                let parts = vec![part];
                recovered.insert(
                    part.commit_seq,
                    RecoveredEntry {
                        cell,
                        head_epoch,
                        commit_seq: part.commit_seq,
                        key_id: part.key_id,
                        streamed: true,
                        parts: parts.clone(),
                    },
                );
                Some(parts)
            } else if let Some(mut acc) = partials.remove(&key) {
                let expected_idx = usize::try_from(part.part_idx);
                if acc.streamed
                    && expected_idx == Ok(acc.parts.len())
                    && acc.key_id == part.key_id
                    && acc.salt == part.salt
                {
                    acc.parts.push(part);
                    let parts = acc.parts.clone();
                    recovered.insert(
                        part.commit_seq,
                        RecoveredEntry {
                            cell,
                            head_epoch,
                            commit_seq: part.commit_seq,
                            key_id: acc.key_id,
                            streamed: true,
                            parts: acc.parts,
                        },
                    );
                    return Some(parts);
                }
                None
            } else {
                None
            }
        }
        ChunkKind::Reset => None,
    }
}

/// A closing uploader can complete after a new opening even when the
/// taking was kept. Force the one-segment ENOSPC path before and after
/// the current uploader releases, with no scheduling luck required.
#[cfg(all(test, not(madsim), not(feature = "shuttle")))]
#[tokio::test]
async fn late_release_cannot_unlink_another_openings_active_segment() {
    use super::{
        MIN_SEGMENT_BYTES, MemWalStore, PosixWal, WalAppendItem, WalCommitPayload, WalError,
        WalOptions,
    };

    for head_epoch in [7, 9] {
        let store = MemWalStore::new();
        store.set_max_segments(Some(1));
        let options = WalOptions {
            segment_bytes: MIN_SEGMENT_BYTES,
            preallocate_segments: 0,
            max_bytes: None,
        };
        let wal = PosixWal::open_with_store(store.clone(), options).await.unwrap();
        let cell = CellId { tenant: 1, id: 1 };
        let old = wal.open_cell(cell, 7);
        let current = wal.open_cell(cell, head_epoch);
        let dek = extent_keys::Secret::from_bytes(&[42; 32]);
        let payload = WalCommitPayload::Data {
            extents: vec![(extent_device::ExtentId::new(1, 1), vec![7; 32768])],
            frees: Vec::new(),
            root: None,
            capacity: None,
            next_sequence: 2,
        };
        let item = |commit_seq| WalAppendItem {
            cell,
            head_epoch,
            commit_seq,
            dek: &dek,
            key_id: KeyId { cell: 1, generation: 1 },
            payload: &payload,
        };
        wal.append_commits(&[item(1)]).await.unwrap();
        old.release_cell_through(10).await;
        drop(old);
        assert!(
            matches!(wal.append_commits(&[item(2)]).await, Err(WalError::Io(e)) if super::is_space_error(&e))
        );
        let recovered =
            PosixWal::open_with_store(store.crash_and_reattach(), options).await.unwrap();
        let entries = recovered.recovered_entries(cell);
        assert_eq!(
            entries.iter().map(|e| (e.head_epoch, e.commit_seq)).collect::<Vec<_>>(),
            [(head_epoch, 1)]
        );
        current.release_cell_through(1).await;
        wal.append_commits(&[item(2)]).await.unwrap();
    }
}

/// A stale follower in a group commit must not fail another tenant's
/// fsync. Hold the writer until both followers have joined (review 1088).
#[cfg(all(test, not(madsim), not(feature = "shuttle")))]
#[tokio::test]
async fn stale_follower_does_not_fail_another_tenants_group_commit() {
    use super::{MemWalStore, PosixWal, WalAppendItem, WalCommitPayload, WalError, WalOptions};
    let wal = PosixWal::open_with_store(MemWalStore::new(), WalOptions::default()).await.unwrap();
    let stale = CellId { tenant: 1, id: 1 };
    let live = CellId { tenant: 2, id: 2 };
    let _new = wal.open_cell(stale, 9);
    let _live = wal.open_cell(live, 1);
    let dek = extent_keys::Secret::from_bytes(&[42; 32]);
    let payload = WalCommitPayload::Data {
        extents: Vec::new(),
        frees: Vec::new(),
        root: None,
        capacity: None,
        next_sequence: 2,
    };
    let item = |cell: CellId, head_epoch, commit_seq| {
        [WalAppendItem {
            cell,
            head_epoch,
            commit_seq,
            dek: &dek,
            key_id: KeyId { cell: cell.id, generation: 1 },
            payload: &payload,
        }]
    };
    let first = item(live, 1, 1);
    let old = item(stale, 7, 1);
    let next = item(live, 1, 2);
    let blocked = wal.active.lock().await;
    let mut leader = std::pin::pin!(wal.append_commits(&first));
    let mut fenced = std::pin::pin!(wal.append_commits(&old));
    let mut follower = std::pin::pin!(wal.append_commits(&next));
    assert!(futures::poll!(&mut leader).is_pending());
    assert!(futures::poll!(&mut fenced).is_pending());
    assert!(futures::poll!(&mut follower).is_pending());
    assert_eq!(wal.queue.lock().unwrap().pending.len(), 2);
    drop(blocked);
    leader.await.unwrap();
    assert!(matches!(fenced.await, Err(WalError::Sync(_))));
    follower.await.unwrap();
    assert!(wal.recovered_entries(stale).is_empty());
    assert_eq!(wal.recovered_entries(live).len(), 2);
}

/// An in-flight stale write that passed `check_epoch` before `open_cell` must
/// neither pin/index its commit nor wipe the new opening via `Reset` (review
/// 1088 #5801).
#[cfg(test)]
#[test]
fn inflight_stale_write_after_open_does_not_pin_or_wipe_new_opening() {
    let mut cells = Cells::default();
    let cell = CellId { tenant: 1, id: 1 };
    let _old = cells.open(cell, 1);
    let current = cells.open(cell, 3);
    let part = |seg_seq, commit_seq, kind| RecoveredPart {
        seg_seq,
        entry_offset: 4096,
        entry_len: 128,
        commit_seq,
        kind,
        part_idx: 0,
        key_id: KeyId { cell: 1, generation: 1 },
        salt: Salt::random(),
    };
    cells.synced(cell, 3, part(2, 2, ChunkKind::Full));
    // Stale epoch-1 data commit 50 and stale Reset arrive after open(cell, 3).
    cells.synced(cell, 1, part(1, 50, ChunkKind::Full));
    cells.synced(cell, 1, part(1, 50, ChunkKind::Reset));
    assert_eq!(
        cells.entries(cell).iter().map(|e| (e.head_epoch, e.commit_seq)).collect::<Vec<_>>(),
        [(3, 2)]
    );
    assert!(cells.can_reclaim(1));
    assert!(!cells.can_reclaim(2));
    assert!(cells.release(&current, 2));
    assert!(cells.can_reclaim(2));
    assert!(cells.entries(cell).is_empty());
}

/// Reopening a cell that left an incomplete streamed commit alongside completed
/// entries must drop the abandoned partial's pins so releasing the completed
/// entries allows FIFO segment reclamation (review 1088 #5802).
#[cfg(all(test, not(madsim), not(feature = "shuttle")))]
#[tokio::test]
async fn reopen_drops_abandoned_partial_pins_while_keeping_completed_entries() {
    use super::{
        MIN_SEGMENT_BYTES, MemWalStore, PosixWal, WalAppendItem, WalCommitPayload, WalOptions,
    };

    let options =
        WalOptions { segment_bytes: MIN_SEGMENT_BYTES, preallocate_segments: 0, max_bytes: None };
    let wal = PosixWal::open_with_store(MemWalStore::new(), options).await.unwrap();
    let cell = CellId { tenant: 1, id: 1 };
    let other = CellId { tenant: 2, id: 2 };
    let dek = extent_keys::Secret::from_bytes(&[42; 32]);
    let key_id = KeyId { cell: 1, generation: 1 };

    let first = wal.open_cell(cell, 1);
    let data = WalCommitPayload::Data {
        extents: vec![(extent_device::ExtentId::new(1, 1), vec![5; 4096])],
        frees: Vec::new(),
        root: None,
        capacity: None,
        next_sequence: 2,
    };
    wal.append_commits(&[WalAppendItem {
        cell,
        head_epoch: 1,
        commit_seq: 1,
        dek: &dek,
        key_id,
        payload: &data,
    }])
    .await
    .unwrap();
    let partial_payload = WalCommitPayload::ExtentSlice {
        extent: extent_device::ExtentId::new(1, 2),
        offset: 0,
        data: vec![9; 4096],
    };
    let partial = wal
        .seal_stream_entry(
            cell,
            1,
            2,
            (&dek, key_id),
            Salt::random(),
            ChunkKind::StreamPart,
            0,
            &partial_payload,
        )
        .unwrap();
    wal.append_sealed_entries(vec![partial]).await.unwrap();
    drop(first);

    let second = wal.open_cell(cell, 2);
    assert_eq!(wal.recovered_entries(cell).iter().map(|e| e.commit_seq).collect::<Vec<_>>(), [1]);
    second.release_cell_through(1).await;
    drop(second);

    // Roll segment 1 into closed_segments via an unrelated cell and release it.
    let other_lease = wal.open_cell(other, 1);
    let big = WalCommitPayload::Data {
        extents: vec![(extent_device::ExtentId::new(2, 1), vec![7; 32768])],
        frees: Vec::new(),
        root: None,
        capacity: None,
        next_sequence: 2,
    };
    for commit_seq in 1..=3 {
        wal.append_commits(&[WalAppendItem {
            cell: other,
            head_epoch: 1,
            commit_seq,
            dek: &dek,
            key_id: KeyId { cell: 2, generation: 1 },
            payload: &big,
        }])
        .await
        .unwrap();
    }
    other_lease.release_cell_through(3).await;
    drop(other_lease);
    assert_eq!(wal.stats().3, 0, "abandoned partial must not wedge FIFO reclamation");
}
