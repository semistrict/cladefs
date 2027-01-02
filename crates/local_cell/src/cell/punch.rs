// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What a cell gives back to the host's disk of segments that stay ([`give_back`]), once no read is
//! in them ([`PunchPins`]); and its plans for those closed that its bucket doesn't have yet.

use super::index::Punched;
use super::*;

/// Maximum segment span (`f_idx - s_idx + 1 <= MAX_PUNCH_SPAN_SEGMENTS`) across which
/// local hole-punching may punch a dead 1 MiB part in segment `S` based on a free in segment `F`.
/// Strictly bounded below the uploader's `IN_FLIGHT` (32) window so the coalescer can always
/// gather `[S ..= F]` in a single pass without deadlocking (High #8).
const MAX_PUNCH_SPAN_SEGMENTS: usize = 16;

/// The most extents a cell has given back of segments that its bucket doesn't have yet, each of
/// which a hand-over's index names.
pub(crate) const MAX_PUNCHED_EXTENTS: usize = 1 << 16;

/// What was given back of a cell's closed segments that its bucket doesn't have yet (board 17310),
/// which a hand-over's index says too ([`Punched`]).
#[derive(Default)]
pub(super) struct LocalPunchState {
    punched_through_commit: u64,
    /// Exact minimum commit epoch each punched local segment must cover atomically when
    /// coalesced, derived from authenticated segment footers so independent punched ranges (e.g.
    /// separated by a `MakeVersion` cut or spanning > 32 segments) never block one another.
    punched_through_by_seg: BTreeMap<u64, u64>,
    punched_extents: BTreeSet<ExtentId>,
    punched_segments: BTreeSet<u64>,
    /// Whole-part byte ranges whose `FALLOC_FL_PUNCH_HOLE` failed transiently or was deferred by
    /// a read pin; retried on the next wake so transient errors never disable reclamation.
    pending_reclaim: BTreeSet<(u64, u64, u64)>,
    /// The last commit that `punch_dead_local_segments` looked up to when it last looked at every segment.
    last_scanned: u64,
}

/// Active read pins per ephemeral segment number, shared across all openings of a cell directory
/// so recovery after reopen never punches a segment still held by an outstanding reader or
/// [`LocatedParts`] (board 15828, review 477 #3012).
#[derive(Default)]
pub struct PunchPins {
    active: Mutex<BTreeMap<u64, usize>>,
}

impl PunchPins {
    pub(crate) fn is_pinned(&self, segment: u64) -> bool {
        self.active.lock().unwrap().get(&segment).copied().unwrap_or(0) > 0
    }

    fn pin(&self, segment: u64) {
        *self.active.lock().unwrap().entry(segment).or_default() += 1;
    }

    fn unpin(&self, segment: u64) {
        let mut active = self.active.lock().unwrap();
        if let Some(count) = active.get_mut(&segment) {
            *count -= 1;
            if *count == 0 {
                active.remove(&segment);
            }
        }
    }
}

/// RAII guard holding read pins acquired while locating ephemeral segment extents under
/// `LocalCell::state` until `read_parts` completes (board 15828).
pub(super) struct ReadPins {
    pins: Arc<PunchPins>,
    segments: Vec<u64>,
}

impl ReadPins {
    pub(super) fn new(pins: Arc<PunchPins>) -> Self {
        Self { pins, segments: Vec::new() }
    }

    pub(super) fn pin(&mut self, segment: u64) {
        if !self.segments.contains(&segment) {
            self.pins.pin(segment);
            self.segments.push(segment);
        }
    }
}

impl Drop for ReadPins {
    fn drop(&mut self) {
        for &segment in &self.segments {
            self.pins.unpin(segment);
        }
    }
}

/// Gives back `punches`, runs of closed segments that nothing reads any more, to the host's disk.
/// Returns those that are to be given back later: those of a segment that a read located is in
/// ([`PunchPins`], board 15828), and those the host refused.
///
/// `cached` is [`Segments::closed_file_cached`], called holding no other lock than its own.
pub(super) fn give_back<D: Dir>(
    dir: &D,
    pins: &PunchPins,
    punches: Vec<(SegmentId, u64, u64)>,
    mut cached: impl FnMut(SegmentId) -> Option<Option<Arc<D::File>>>,
) -> Vec<(SegmentId, u64, u64)> {
    let mut by_segment: BTreeMap<SegmentId, Vec<(u64, u64)>> = BTreeMap::new();
    for (segment, offset, len) in punches.into_iter().filter(|&(_, _, len)| len > 0) {
        by_segment.entry(segment).or_default().push((offset, len));
    }
    let mut later = Vec::new();
    for (segment, runs) in by_segment {
        let whole = runs.iter().map(|&(offset, len)| (segment, offset, len));
        if pins.is_pinned(segment.number) {
            later.extend(whole);
            continue;
        }
        let file = match cached(segment).flatten() {
            Some(file) => file,
            None => match dir.open(&segment_path(segment), true) {
                Ok(file) => Arc::new(file),
                // Nothing of it is left to give back.
                Err(err) if not_found(&err) => continue,
                Err(err) => {
                    log::warn!("extent store: opening {segment:?} to give back its runs: {err:#}");
                    later.extend(whole);
                    continue;
                }
            },
        };
        for (offset, len) in runs {
            if let Err(err) = file.punch(offset, len) {
                log::warn!(
                    "extent store: giving back {len} bytes at {offset} of {segment:?}: {err:#}"
                );
                later.push((segment, offset, len));
            }
        }
    }
    later
}

/// Seal-to-free dependencies in the order of the segments. A brought index's are checked once, sorted;
/// planning also has to consider dependencies on either side of a proposed span.
#[derive(Default)]
struct PunchSpans(BTreeMap<usize, usize>);

impl PunchSpans {
    fn record(&mut self, seal: usize, free: usize) {
        self.0.entry(seal).and_modify(|e| *e = (*e).max(free)).or_insert(free);
    }

    fn fits(start: usize, end: usize) -> bool {
        end.saturating_sub(start).saturating_add(1) <= MAX_PUNCH_SPAN_SEGMENTS
    }

    fn permits(&self, s_idx: usize, f_idx: usize) -> bool {
        let mut start = s_idx;
        let mut end = f_idx;
        loop {
            let mut expanded = false;
            for (&i, &t) in &self.0 {
                if i <= end && t >= start {
                    if i < start {
                        start = i;
                        expanded = true;
                    }
                    if t > end {
                        end = t;
                        expanded = true;
                    }
                }
            }
            if !expanded {
                break;
            }
        }
        Self::fits(start, end)
    }

    fn validate(self) -> Result<(), Error> {
        let mut cur_span: Option<(usize, usize)> = None;
        for (s_idx, f_idx) in self.0 {
            match cur_span {
                Some((start, end)) if s_idx <= end => {
                    let new_end = end.max(f_idx);
                    ensure!(
                        Self::fits(start, new_end),
                        "brought punch dependency chain [{start}..={new_end}] \
                         exceeds MAX_PUNCH_SPAN_SEGMENTS ({MAX_PUNCH_SPAN_SEGMENTS})"
                    );
                    cur_span = Some((start, new_end));
                }
                _ => {
                    ensure!(
                        Self::fits(s_idx, f_idx),
                        "brought punch dependency [{s_idx}..={f_idx}] exceeds \
                         MAX_PUNCH_SPAN_SEGMENTS ({MAX_PUNCH_SPAN_SEGMENTS})"
                    );
                    cur_span = Some((s_idx, f_idx));
                }
            }
        }
        Ok(())
    }
}

impl LocalPunchState {
    /// What was given back of the segments of a cell brought from another host, as its index says:
    /// `tail`, checked against `wal`, the segments' footers, which are authentic.
    pub(super) fn of_index<F: File>(
        tail: Option<Punched>,
        wal: &Wal<u64>,
        found: Option<&bucket_cell::TakenCell>,
        cell: CellId,
        extents: &Extents,
        segments: &mut Segments<F>,
    ) -> Result<Self, Error> {
        // The exact covering commit of each segment, `punched_through_by_seg` (board 17310).
        let mut local_punch = LocalPunchState::default();
        let Some(tail) = tail else { return Ok(local_punch) };
        let cold_acked = found.and_then(|s| s.last_commit).map_or(0, epoch_of);
        // What the bucket has past them, nothing was given back of.
        if cold_acked < tail.through && wal.segments().len() != 0 {
            // Build authenticated seal -> free map across `wal.segments()` respecting
            // `MakeVersion` cuts and continuation boundaries (H1a) so tampered or
            // un-gatherable entries are refused.
            let wal_segs: Vec<_> = wal.segments().collect();
            let mut sealed_in: HashMap<ExtentId, (usize, u64)> = HashMap::new();
            let mut freed_after: HashMap<ExtentId, (usize, u64, usize, u64)> = HashMap::new();
            let mut prev_continued = false;
            for (idx, (footer, number)) in wal_segs.iter().enumerate() {
                let seg_last = crate::segments::footer_last(footer);
                let is_cont = prev_continued || footer.contents.continued.is_some();
                prev_continued = footer.contents.continued.is_some();
                if is_cont {
                    // Never anchor or bridge a punch across a multi-segment
                    // continuation (H1a).
                    sealed_in.clear();
                    continue;
                }
                for &freed in &footer.contents.frees {
                    if let Some((seal_idx, seal_seg)) = sealed_in.remove(&freed) {
                        freed_after.insert(freed, (seal_idx, seal_seg, idx, seg_last));
                    }
                }
                if footer.contents.versions.is_empty() {
                    for &(ext, _, _) in footer.contents.runs() {
                        sealed_in.insert(ext, (idx, *number));
                    }
                } else {
                    sealed_in.clear();
                }
            }
            let mut unuploaded_runs: HashSet<ExtentId> = HashSet::new();
            for (footer, _) in &wal_segs {
                for &(ext, _, _) in footer.contents.runs() {
                    unuploaded_runs.insert(ext);
                }
            }
            let mut recovered_deps = PunchSpans::default();
            for &ext in &tail.extents {
                ensure!(
                    ext.cell == cell.id,
                    "the cell's index gives back foreign cell extent {ext:?} in cell {}",
                    cell.id
                );
                ensure!(
                    extents.get(&ext).is_none(),
                    "the cell's index gives back still-live extent {ext:?}"
                );
                if unuploaded_runs.contains(&ext) {
                    let Some(&(seal_idx, seal_seg, free_idx, free_commit)) = freed_after.get(&ext)
                    else {
                        bail!(
                            "the cell's index gives back unfreed, continuation-crossing, or \
                             version-pinned extent {ext:?}"
                        );
                    };
                    ensure!(
                        free_commit <= tail.through,
                        "the index's punched extent {ext:?} freed at {free_commit} past \
                         punched_through_commit {}",
                        tail.through
                    );
                    recovered_deps.record(seal_idx, free_idx);
                    local_punch.punched_segments.insert(seal_seg);
                    local_punch
                        .punched_through_by_seg
                        .entry(seal_seg)
                        .and_modify(|m| *m = (*m).max(free_commit))
                        .or_insert(free_commit);
                    segments.mark_punched(SegmentId { cell: cell.id, number: seal_seg });
                }
            }
            // Verify recovered transitive punch chains respect `MAX_PUNCH_SPAN_SEGMENTS`
            // (16 <= IN_FLIGHT/2) so that no un-gatherable chain is taken over (H1a).
            recovered_deps.validate()?;
            local_punch.punched_through_commit = tail.through;
            local_punch.punched_extents = tail.extents;
        }
        Ok(local_punch)
    }
}

impl<D: Dir> LocalCell<D> {
    /// [`give_back`], holding no lock.
    fn give_back(&self, punches: Vec<(SegmentId, u64, u64)>) -> Vec<(SegmentId, u64, u64)> {
        let cached = |segment| self.lock().segments.closed_file_cached(segment);
        give_back(&*self.dir, &self.punch_pins, punches, cached)
    }

    /// What was punched out of its segments' data, if anything was.
    pub(super) fn punched(&self) -> Option<Punched> {
        let punch = self.local_punch.lock().unwrap();
        (punch.punched_through_commit > 0).then(|| Punched {
            through: punch.punched_through_commit,
            extents: punch.punched_extents.clone(),
        })
    }

    pub(super) fn acknowledge_punch(
        &self,
        state: &mut State<D::File>,
        numbers: &[u64],
        after: Option<u64>,
    ) {
        let wal_empty = state.wal.is_empty();
        if self.local_punch_enabled && wal_empty {
            state.segments.set_sector_in_place(false);
        }
        let mut punch = self.local_punch.lock().unwrap();
        let acked_epoch = after.map_or(0, epoch_of);
        for &n in numbers {
            punch.punched_segments.remove(&n);
            punch.punched_through_by_seg.remove(&n);
            punch.pending_reclaim.retain(|&(seg, _, _)| seg != n);
        }
        if punch.punched_through_commit > 0
            && (acked_epoch >= punch.punched_through_commit
                || punch.punched_segments.is_empty()
                || wal_empty)
        {
            *punch = LocalPunchState::default();
        }
    }

    /// Whether closed local segment `number` has had dead 1 MiB parts punched out (board 17310)
    /// and therefore MUST be repacked by the pre-upload coalescer.
    pub(crate) fn is_segment_punched(&self, number: u64) -> bool {
        self.local_punch.lock().unwrap().punched_segments.contains(&number)
    }

    /// Per-segment minimum commit epoch that a coalesced upload group containing punched segment
    /// `number` must cover atomically (returns `None` when `number` is not punched).
    pub(crate) fn segment_punched_through(&self, number: u64) -> Option<u64> {
        self.local_punch.lock().unwrap().punched_through_by_seg.get(&number).copied()
    }

    /// Whether local EBS/PVC hole-punching is enabled for this cell (board 17310).
    pub(crate) fn local_punch_enabled(&self) -> bool {
        self.local_punch_enabled
    }

    /// Reclaims local EBS/PVC blocks on bucket-backed cells by punching
    /// whole 1 MiB `extent_frame::PART` parts (or an entire `< 1 MiB` final part) whose
    /// overlapping runs are 100% dead inside closed, untaken, non-continuation
    /// `Encryption::Sectors` segments, freed by a commit within
    /// `MAX_PUNCH_SPAN_SEGMENTS` with no intervening `MakeVersion` cut (board 17310).
    ///
    /// Every surviving extent remains inside an untouched 1 MiB part with its full HMAC-SHA256
    /// part MAC intact. Runs disk I/O strictly outside `self.state()` and off the guest `fsync` reply
    /// path.
    ///
    /// Returns the total bytes punched on disk.
    pub async fn punch_dead_local_segments(&self) -> Result<u64, Error> {
        if !self.local_punch_enabled {
            return Ok(0);
        }
        crate::upload::blocking(|| -> Result<u64, Error> {
            // Past what the records for its backup peer were made of, they are yet to be read from
            // these files ([`LocalCell::capture`]), dead parts and all.
            let committed = {
                let state = self.lock();
                state.recorded().map_or(state.epoch, |recorded| recorded.min(state.epoch))
            };
            // Step 0: Retry any previously deferred/failed punch ranges outside `self.state()`.
            let mut punched_bytes: u64 = 0;
            let retry_ranges: Vec<(SegmentId, u64, u64)> = {
                let mut punch = self.local_punch.lock().unwrap();
                if committed <= punch.last_scanned && punch.pending_reclaim.is_empty() {
                    return Ok(0);
                }
                std::mem::take(&mut punch.pending_reclaim)
                    .into_iter()
                    .map(|(seg, off, len)| {
                        (SegmentId { cell: self.cell.id, number: seg }, off, len)
                    })
                    .collect()
            };
            if !retry_ranges.is_empty() {
                let attempted: u64 = retry_ranges.iter().map(|&(_, _, len)| len).sum();
                let still_deferred = self.give_back(retry_ranges);
                let deferred_bytes: u64 = still_deferred.iter().map(|&(_, _, len)| len).sum();
                punched_bytes =
                    punched_bytes.saturating_add(attempted.saturating_sub(deferred_bytes));
                if !still_deferred.is_empty() {
                    let mut punch = self.local_punch.lock().unwrap();
                    for (seg_id, off, len) in still_deferred {
                        punch.pending_reclaim.insert((seg_id.number, off, len));
                    }
                }
            }
            let (already_punched, skip_scan) = {
                let punch = self.local_punch.lock().unwrap();
                if committed <= punch.last_scanned {
                    (BTreeSet::new(), true)
                } else {
                    (punch.punched_extents.clone(), false)
                }
            };
            if skip_scan {
                return Ok(punched_bytes);
            }

            // Step 1: Under `state` lock (microseconds, ZERO disk I/O), snapshot up to
            // `MAX_PUNCH_SCAN_SEGMENTS` closed segments starting at the first untaken
            // segment, and enable in-place `Encryption::Sectors` framing while a backlog exists.
            const MAX_PUNCH_SCAN_SEGMENTS: usize = 64;
            let (queued_meta, truncated_scan, initial_prev_cont): (
                Vec<(u64, u64, bool, bool, Option<Footer>)>,
                bool,
                bool,
            ) = {
                let mut state = self.state()?;
                let queued = state.wal.queued_segments().iter();
                let mut iter = queued.take_while(|q| q.last_commit <= committed).peekable();
                // Preserve continuation state across any skipped taken prefix so the untaken
                // ending segment of a split continuation is NEVER eligible for punching (H1).
                let mut prev_taken_cont = false;
                while let Some(q) = iter.peek() {
                    if !q.is_taken() {
                        break;
                    }
                    prev_taken_cont =
                        q.footer.as_ref().is_none_or(|f| f.contents.continued.is_some());
                    iter.next();
                }
                let mut meta = Vec::new();
                for q in iter.by_ref().take(MAX_PUNCH_SCAN_SEGMENTS) {
                    let seg_id = SegmentId { cell: self.cell.id, number: q.number };
                    let framing = state.segments.is_framing(seg_id);
                    meta.push((q.number, q.last_commit, q.is_taken(), framing, q.footer.clone()));
                }
                let truncated = iter.next().is_some();
                if !meta.is_empty() {
                    state.segments.set_sector_in_place(true);
                }
                (meta, truncated, prev_taken_cont)
            };

            // Step 2: Outside `state` lock, load any evicted footers and inspect `Encryption::Sectors`
            // `data_len` for untaken closed segments.
            let keys = self.keys.of(self.cell.id);
            let mut segs: Vec<(u64, u64, bool, Footer, Option<u64>)> = Vec::new();
            let mut incomplete_scan = truncated_scan;
            for (seg_num, last_commit, taken, framing, cached_footer) in queued_meta {
                if framing {
                    incomplete_scan = true;
                    break;
                }
                let seg_id = SegmentId { cell: self.cell.id, number: seg_num };
                let need_frame = !taken || cached_footer.is_none();
                let (footer, sector_data_len) = if need_frame {
                    let path = segment_path(seg_id);
                    let file = match self.dir.open(&path, true) {
                        Ok(f) => f,
                        Err(err) if not_found(&err) => {
                            incomplete_scan = true;
                            break;
                        }
                        Err(err) => {
                            return Err(Error::new(err).context(format!("opening {path}")));
                        }
                    };
                    let Some((parts, raw_footer)) = crate::framed::read_frame(&file, &keys)? else {
                        incomplete_scan = true;
                        break;
                    };
                    let footer = match cached_footer {
                        Some(f) => f,
                        None => match crate::segments::segment_footer(&raw_footer)? {
                            Some(f) => f,
                            None => {
                                incomplete_scan = true;
                                break;
                            }
                        },
                    };
                    let sector_len = match parts.frame.encryption {
                        extent_frame::Encryption::Sectors { .. } => Some(parts.frame.data_len),
                        _ => None,
                    };
                    (footer, sector_len)
                } else {
                    (cached_footer.unwrap(), None)
                };
                segs.push((seg_num, last_commit, taken, footer, sector_data_len));
            }
            if segs.len() < 2 {
                if !incomplete_scan {
                    self.local_punch.lock().unwrap().last_scanned = committed;
                }
                return Ok(punched_bytes);
            }

            // Identify segments that belong to multi-segment continuations so we NEVER punch them.
            let mut in_continuation = vec![false; segs.len()];
            let mut prev_cont = initial_prev_cont;
            for (i, (_, _, _, footer, _)) in segs.iter().enumerate() {
                let cont = footer.contents.continued.is_some();
                if prev_cont || cont {
                    in_continuation[i] = true;
                }
                prev_cont = cont;
            }

            // Track transitive punched-dependency chains `[seg_idx ..= covering_free_idx]` seeded
            // from any already-punched segments in `segs`, so overlapping chains NEVER exceed
            // `MAX_PUNCH_SPAN_SEGMENTS` (16 <= IN_FLIGHT/2) and gathering can NEVER deadlock (H1).
            let mut spans = PunchSpans::default();
            {
                let punch = self.local_punch.lock().unwrap();
                for (i, &(seg_num, _, _, _, _)) in segs.iter().enumerate() {
                    if let Some(&pt) = punch.punched_through_by_seg.get(&seg_num) {
                        let target_idx = segs
                            .iter()
                            .enumerate()
                            .find(|(_, (_, lc, _, _, _))| *lc >= pt)
                            .map_or(segs.len().saturating_sub(1), |(idx, _)| idx);
                        spans.record(i, target_idx.max(i));
                    }
                }
            }
            // Step 3: For each untaken, non-continuation, version-free `Encryption::Sectors`
            // segment `s_idx`, find whole 1 MiB parts (`extent_frame::PART`) whose overlapping
            // runs are 100% dead within `[s_idx + 1 ..= window_end]` (capped by
            // `MAX_PUNCH_SPAN_SEGMENTS` transitively across overlapping chains and stopping at any
            // `MakeVersion` cut).
            struct PartPunch {
                seg_num: u64,
                offset: u64,
                len: u64,
                free_commit: u64,
                new_extents: Vec<ExtentId>,
            }
            let mut part_punches: Vec<PartPunch> = Vec::new();
            for s_idx in 0..segs.len().saturating_sub(1) {
                let (seg_num, _, taken, ref footer, sector_data_len) = segs[s_idx];
                if taken
                    || in_continuation[s_idx]
                    || !footer.contents.versions.is_empty()
                    || self.punch_pins.is_pinned(seg_num)
                {
                    continue;
                }
                let Some(data_len) = sector_data_len else { continue };
                if data_len < crate::raw::SECTOR {
                    continue;
                }
                // Build map of extents freed in `(s_idx + 1 ..= max_f_idx)` before any version cut,
                // recording both `(free_commit, f_idx)` so we can enforce transitive chain bounds.
                let max_f_idx = (s_idx + MAX_PUNCH_SPAN_SEGMENTS - 1).min(segs.len() - 1);
                let mut freed_in_window: HashMap<ExtentId, (u64, usize)> = HashMap::new();
                for f_idx in (s_idx + 1)..=max_f_idx {
                    if in_continuation[f_idx] {
                        // Never anchor or bridge a punch dependency across a multi-segment
                        // continuation: gather requires the full continuation commit unit before
                        // submitting the punched group, which could push it past `IN_FLIGHT` (H1).
                        break;
                    }
                    let (_, f_last, _, ref f_footer, _) = segs[f_idx];
                    for &freed in &f_footer.contents.frees {
                        freed_in_window.entry(freed).or_insert((f_last, f_idx));
                    }
                    if !f_footer.contents.versions.is_empty() {
                        // Never cross a `MakeVersion` cut when authorizing a punch.
                        break;
                    }
                }
                if freed_in_window.is_empty() {
                    continue;
                }
                let runs: Vec<_> = footer.contents.runs().copied().collect();
                let part_size = extent_frame::PART;
                let part_count = data_len.div_ceil(part_size);
                for part_idx in 0..part_count {
                    let part_start = part_idx.saturating_mul(part_size);
                    let part_end = part_start.saturating_add(part_size).min(data_len);
                    let part_len = part_end.saturating_sub(part_start);
                    if part_len < crate::raw::SECTOR
                        || !part_start.is_multiple_of(crate::raw::SECTOR)
                        || !part_len.is_multiple_of(crate::raw::SECTOR)
                    {
                        continue;
                    }
                    let mut any_overlap = false;
                    let mut all_dead = true;
                    let mut new_extents = Vec::new();
                    let mut max_part_free_commit: u64 = 0;
                    let mut max_part_free_idx: usize = s_idx;
                    for &(ext, off, len) in &runs {
                        let run_end = off.saturating_add(len);
                        if off < part_end && run_end > part_start {
                            any_overlap = true;
                            if already_punched.contains(&ext) {
                                continue;
                            }
                            if let Some(&(f_commit, f_idx)) = freed_in_window.get(&ext) {
                                new_extents.push(ext);
                                max_part_free_commit = max_part_free_commit.max(f_commit);
                                max_part_free_idx = max_part_free_idx.max(f_idx);
                            } else {
                                all_dead = false;
                                break;
                            }
                        }
                    }
                    if any_overlap
                        && all_dead
                        && !new_extents.is_empty()
                        && spans.permits(s_idx, max_part_free_idx)
                    {
                        spans.record(s_idx, max_part_free_idx);
                        part_punches.push(PartPunch {
                            seg_num,
                            offset: part_start,
                            len: part_len,
                            free_commit: max_part_free_commit,
                            new_extents,
                        });
                    }
                }
            }
            if part_punches.is_empty() {
                if !incomplete_scan {
                    self.local_punch.lock().unwrap().last_scanned = committed;
                }
                return Ok(punched_bytes);
            }

            // Step 4: No more than a hand-over's index may name.
            let accepted_punches = {
                let mut punched = self.local_punch.lock().unwrap().punched_extents.clone();
                let fits = |part: &PartPunch| {
                    punched.extend(&part.new_extents);
                    punched.len() <= MAX_PUNCHED_EXTENTS
                };
                part_punches.into_iter().take_while(fits).collect::<Vec<_>>()
            };
            if accepted_punches.is_empty() {
                return Ok(punched_bytes);
            }

            // Step 5: Under `state` lock, filter out any segment the uploader raced to take, mark
            // surviving targets punched in `segments` + `local_punch`, and collect their 1 MiB
            // part ranges.
            let mut to_punch: Vec<(SegmentId, u64, u64)> = Vec::new();
            let mut newly_attempted: u64 = 0;
            {
                let mut state = self.state()?;
                let taken_set: BTreeSet<u64> = state
                    .wal
                    .queued_segments()
                    .iter()
                    .filter(|q| q.is_taken())
                    .map(|q| q.number)
                    .collect();
                let mut punch = self.local_punch.lock().unwrap();
                if !incomplete_scan {
                    punch.last_scanned = committed;
                }
                for pp in accepted_punches {
                    if taken_set.contains(&pp.seg_num) || self.punch_pins.is_pinned(pp.seg_num) {
                        continue;
                    }
                    let seg_id = SegmentId { cell: self.cell.id, number: pp.seg_num };
                    punch.punched_through_commit = punch.punched_through_commit.max(pp.free_commit);
                    punch
                        .punched_through_by_seg
                        .entry(pp.seg_num)
                        .and_modify(|m| *m = (*m).max(pp.free_commit))
                        .or_insert(pp.free_commit);
                    for ext in pp.new_extents {
                        punch.punched_extents.insert(ext);
                    }
                    punch.punched_segments.insert(pp.seg_num);
                    state.segments.mark_punched(seg_id);
                    to_punch.push((seg_id, pp.offset, pp.len));
                    newly_attempted = newly_attempted.saturating_add(pp.len);
                }
            }
            if !to_punch.is_empty() {
                let deferred = self.give_back(to_punch);
                let deferred_bytes: u64 = deferred.iter().map(|&(_, _, len)| len).sum();
                punched_bytes =
                    punched_bytes.saturating_add(newly_attempted.saturating_sub(deferred_bytes));
                if !deferred.is_empty() {
                    let mut punch = self.local_punch.lock().unwrap();
                    for (seg_id, off, len) in deferred {
                        punch.pending_reclaim.insert((seg_id.number, off, len));
                    }
                }
            }
            Ok(punched_bytes)
        })
    }
}
