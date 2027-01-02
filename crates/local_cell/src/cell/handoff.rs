// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Handing closed segments to the uploader and acknowledging them.

use super::*;

impl<D: Dir> LocalCell<D> {
    /// cladefs: the cell's closed segments not yet taken, oldest first, `limit` of them at most, for
    /// the uploader, which has them until it says they are acknowledged
    /// ([`LocalCell::acknowledged`]): the rest it takes later, their files not opened meanwhile.
    /// Those being framed it waits for, holding no lock: each framing ends itself, whatever comes
    /// next, which may be nothing, as after a write that closed one for want of room (TASK-150.2,
    /// TASK-153.8).
    pub async fn closed(&self, limit: usize) -> Result<Vec<Closed<D::File>>, Error> {
        let framing = self.being_framed(&*self.state()?, limit);
        self.wait_framed_all(framing).await?;
        let taken = self.take_closed_or_pending(limit).await?;
        Ok(taken.closed)
    }

    /// Those of the first `limit` segments not yet taken that are being framed.
    fn being_framed(&self, state: &State<D::File>, limit: usize) -> Vec<SegmentId> {
        let segment = |number| SegmentId { cell: self.cell.id, number };
        let framing = state.wal.being_framed(limit, |number| {
            // When Shuttle tests turn `framings_end_themselves` off (board 13424), segments in
            // `state.deferred` have not started framing yet; waiting on them would deadlock instead
            // of surfacing the missing segment to the caller.
            let deferred = state.deferred.iter().any(|closed| closed.number() == segment(number));
            state.segments.is_framing(segment(number)) && !deferred
        });
        framing.into_iter().map(segment).collect()
    }

    /// Atomically takes up to `limit` closed segments that are framed, and reports whether an
    /// untaken one is still being framed in the background or deferred on the caller-thread path
    /// (review 250 #1343, review 255 #1389).
    ///
    /// Looking for those under the same `state` lock as `wal.take` eliminates any wakeup race with
    /// `Framer::framing_ended` notifying `segment_written`: if `waiting_for_background_framer` is
    /// `true`, a background framer thread is running and will notify `segment_written` when it
    /// finishes (or fails). If caller-thread framing deferred an error, `deferred_retry` is set so
    /// the uploader schedules a retry timer independently of admitting any ready prefix.
    pub(crate) async fn take_closed_or_pending(
        &self,
        limit: usize,
    ) -> Result<ClosedForUpload<D::File>, Error> {
        crate::upload::blocking(|| {
            let mut state = self.state()?;
            let state = &mut *state;
            let deferred_err = self.kick_framing(state);
            let segments = &state.segments;
            let framing = |number| segments.is_framing(SegmentId { cell: self.cell.id, number });
            let taken: Vec<Taken> = (state.wal.take(framing, limit).into_iter())
                .map(|queued| Taken {
                    number: queued.number,
                    footer: queued.footer.clone(),
                    restamped: queued.restamped,
                    data_len: queued.data_len(),
                })
                .collect();
            let numbers: Vec<u64> = taken.iter().map(|taken| taken.number).collect();
            let mut closed = Vec::with_capacity(taken.len());
            for (i, taken) in taken.into_iter().enumerate() {
                let number = taken.number;
                match self.open_taken(state, taken) {
                    Ok(item) => closed.push(item),
                    Err(err) if !closed.is_empty() && is_transient_io(&err) => {
                        // Keep the already-opened prefix and untake only the unopened suffix so
                        // descriptor exhaustion on a later segment cannot prevent uploading and
                        // releasing earlier segments (review 257 #1406).
                        log::warn!(
                            "extent store: opening segment {} to upload it failed for now \
                             ({err:#}): uploading the {} before it first",
                            Short(number),
                            closed.len()
                        );
                        state.wal.untake(&numbers[i..]);
                        return Ok(ClosedForUpload {
                            closed,
                            waiting_for_background_framer: false,
                            deferred_retry: true,
                        });
                    }
                    Err(err) => {
                        state.wal.untake(&numbers);
                        return Err(err);
                    }
                }
            }
            let room = limit.saturating_sub(closed.len());
            if room == 0 || self.being_framed(state, room).is_empty() {
                return Ok(ClosedForUpload {
                    closed,
                    waiting_for_background_framer: false,
                    deferred_retry: false,
                });
            }
            let overdue = self.framings_overdue(state);
            if state.framing.running && overdue.is_none() {
                return Ok(ClosedForUpload {
                    closed,
                    waiting_for_background_framer: true,
                    deferred_retry: false,
                });
            }
            // Caller-thread framing deferred a transient error, no background framer running; or the
            // disk refuses the one that does for so long that what waits for an upload is to know.
            if closed.is_empty()
                && let Some(err) = overdue.or(deferred_err)
            {
                return Err(err);
            }
            Ok(ClosedForUpload {
                closed,
                waiting_for_background_framer: false,
                deferred_retry: true,
            })
        })
    }

    /// `taken`, its files open, for its upload.
    fn open_taken(
        &self,
        state: &mut State<D::File>,
        taken: Taken,
    ) -> Result<Closed<D::File>, Error> {
        let Taken { number, footer, restamped, data_len } = taken;
        let segment = SegmentId { cell: self.cell.id, number };
        let file = state.segments.framed_file(&*self.dir, segment)?.file.clone();
        let footer = match footer {
            Some(footer) => footer,
            None => {
                let Some((_, raw_footer)) =
                    crate::framed::read_frame(&*file, &self.keys.of(self.cell.id))?
                else {
                    bail!("segment {} framed file tail unreadable", Short(number));
                };
                crate::segments::segment_footer(&raw_footer)?
                    .ok_or_else(|| anyhow!("segment {} has no footer", Short(number)))?
            }
        };
        let bucket_format = bucket_layout_format(self.dir.host(), self.bucket_ratchet.as_deref())?;
        let cell_id = self.cell.id;
        let mut own = Vec::with_capacity(footer.contents.own.len());
        for (extent, location) in footer.own() {
            let path = extent_path(extent);
            let size = match state.own_files.size(extent) {
                Some(size) => size,
                None => state.own_files.file(&*self.dir, extent)?.size(),
            };
            let (dir, keys) = (self.dir.clone(), Arc::clone(&self.keys));
            own.push(crate::uploads::ClosedOwn::new(location.key.to_string(), size, move || {
                let file = dir.open(&path, true)?;
                let object = crate::framed::read_object_exact(&file, size)?;
                crate::uploads::restamp_own_if_older(object, &keys, cell_id, bucket_format)
            }));
        }
        Ok(Closed {
            number,
            footer,
            file,
            own,
            restamped,
            keys: self.keys.clone(),
            data_len,
            bucket_format,
            unchecked_sectors: state.segments.is_unchecked_sectors(segment),
        })
    }

    /// Restores the segments `numbers` to untaken when `upload::Shared::gather` fails before
    /// handing them to the bucket writer (board 15015, review 245).
    pub(crate) fn untake_closed(&self, numbers: &[u64]) {
        if !numbers.is_empty() {
            self.lock().wal.untake(numbers);
        }
    }

    /// cladefs: segment `number`, which [`LocalCell::closed`] gave, the first not acknowledged, is
    /// acknowledged in the bucket: the extents sealed in it, and those stored on their own its
    /// footer names, are read there from now on ([`BucketData`]), and their files leave the cell
    /// for the host's cache, or go: the extents' own files, and the segment's, once no extent's data
    /// is in it here (TASK-165.8). The frees of its commits are the bucket's to keep.
    pub async fn acknowledged(&self, number: u64) -> Result<(), Error> {
        self.wait_framed_through(number).await?;
        let spec = AckSpec::Single { number, shifted: None, reencoded: None };
        self.finish_acknowledged_specs(&[&spec], &[number]).await
    }

    /// Non-blocking acknowledgement for a batch of [`AckSpec`]s (supporting verbatim, shifted, and
    /// coalesced multi-segment upload groups; board 17309).
    ///
    /// Returns `(specs_acknowledged, background_worker_running)`.
    pub(crate) async fn try_acknowledged_specs(
        &self,
        specs: &[&AckSpec],
    ) -> Result<(usize, bool), Error> {
        if specs.is_empty() {
            return Ok((0, false));
        }
        let (ready_specs, ready_numbers, worker_running) =
            crate::upload::blocking(|| -> Result<(usize, Vec<u64>, bool), Error> {
                let mut state = self.lock();
                let deferred_err = self.kick_framing(&mut state);
                for spec in specs {
                    for &number in spec.numbers() {
                        let segment = SegmentId { cell: self.cell.id, number };
                        if let Some(error) = state.segments.framing_failure(segment) {
                            bail!("framing segment {}: {error}", Short(number));
                        }
                    }
                }
                let mut ready_specs = 0usize;
                let mut ready_numbers = Vec::new();
                for spec in specs {
                    let max_num = spec.numbers().iter().copied().max();
                    if let Some(max_num) = max_num
                        && state
                            .segments
                            .framings()
                            .iter()
                            .any(|s| s.cell == self.cell.id && s.number <= max_num)
                    {
                        break;
                    }
                    ready_specs += 1;
                    ready_numbers.extend_from_slice(spec.numbers());
                }
                // Never split a local multi-segment continuation when only a partial prefix is
                // ready, and never acknowledge a leading `Continued` spec without its ending
                // `Coalesced` spec.
                if ready_specs < specs.len() {
                    let complete_nums = state.wal.complete_prefix(ready_numbers.len());
                    while ready_numbers.len() > complete_nums && ready_specs > 0 {
                        ready_specs -= 1;
                        let drop_n = specs[ready_specs].numbers().len();
                        ready_numbers.truncate(ready_numbers.len().saturating_sub(drop_n));
                    }
                    while ready_specs > 0 && matches!(specs[ready_specs - 1], AckSpec::Continued) {
                        ready_specs -= 1;
                    }
                }
                let worker_running = state.framing.running;
                let overdue = self.framings_overdue(&state);
                if ready_specs == 0 && (!worker_running || overdue.is_some()) {
                    let last =
                        specs.iter().rev().find_map(|s| s.numbers().last().copied()).unwrap_or(0);
                    let err = overdue
                        .or(deferred_err)
                        .unwrap_or_else(|| anyhow!("deferred framing for segment {}", Short(last)));
                    return Err(err.context(format!("framing segment {}", Short(last))));
                }
                Ok((ready_specs, ready_numbers, worker_running))
            })?;
        if ready_specs == 0 {
            return Ok((0, worker_running));
        }
        if !ready_numbers.is_empty() {
            self.finish_acknowledged_specs(&specs[..ready_specs], &ready_numbers).await?;
        }
        Ok((ready_specs, worker_running))
    }

    /// What `specs` say of the segments `numbers`, the first not acknowledged, all framed, is so.
    async fn finish_acknowledged_specs(
        &self,
        specs: &[&AckSpec],
        numbers: &[u64],
    ) -> Result<(), Error> {
        let leaving = host_fs::blocking_async(|| {
            let mut state = self.state()?;
            let state = &mut *state;
            ensure!(
                state.wal.begins_with(numbers),
                "segment {} is not the next to be acknowledged",
                Short(numbers[0])
            );
            let mut leaving = Vec::new();
            for spec in specs {
                leaving.extend(self.acknowledge_spec(state, spec));
            }
            state.trim_kept(state.epoch);
            // Those no extent's data is in here any more leave now.
            let reaped = state.segments.reap().into_iter();
            leaving.extend(reaped.map(|(number, key)| (segment_path(number), key)));
            let after = state.wal.start();
            self.acknowledge_punch(state, numbers, after);
            // Nor does the backup peer need what the bucket has.
            state.need_no_record(after.map_or(0, epoch_of));
            let retired = state.segments.retire(state.recorded());
            self.tidy_behind(state);
            Ok::<_, Error>((leaving, retired))
        })
        .await;
        let (leaving, retired) = leaving?;
        host_fs::blocking_async(|| framer::remove_raw(&*self.dir, retired)).await;
        let left = leave_async(&*self.dir, self.cache.as_deref(), leaving).await;
        if !left.is_empty() {
            self.lock().unreferenced.extend(left);
        }
        Ok(())
    }

    /// The segments of `spec` are acknowledged in the bucket, where it says. Returns the files that
    /// leave the cell, by their paths, with their keys in the bucket, if for the host's cache.
    fn acknowledge_spec(
        &self,
        state: &mut State<D::File>,
        spec: &AckSpec,
    ) -> Vec<(String, Option<String>)> {
        let mut leaving = Vec::new();
        // cladefs: those whose acknowledgements are whole, of a commit spanning segments all once
        // its last is acknowledged (`Queue::acknowledge`, TASK-338).
        let mut whole = |state: &mut State<D::File>, number| {
            let whole = state.wal.acknowledge(number).expect("the first, as found");
            for queued in &whole {
                state.release_kept(queued.last_commit);
            }
            whole
        };
        match spec {
            AckSpec::Continued => {}
            AckSpec::Single { number, shifted, reencoded } => {
                if let Some((seg, epoch)) = *shifted {
                    state.wal.set_shifted(*number, seg, epoch);
                }
                let reencoded = (reencoded.as_ref())
                    .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire));
                for queued in whole(state, *number) {
                    let key =
                        layout::segment(self.cell, queued.bucket_segment, queued.bucket_epoch);
                    let own = queued.own_locations(self.cell);
                    let segment = SegmentId { cell: self.cell.id, number: queued.number };
                    let at = (key.as_str(), !queued.restamped && !reencoded);
                    leaving.extend(state.acknowledge(segment, at, &own, queued.data_len()));
                }
            }
            AckSpec::Coalesced { numbers, overrides, own, elided_own, sizes } => {
                let segments: Vec<SegmentId> = (numbers.iter())
                    .flat_map(|&number| whole(state, number))
                    .map(|queued| SegmentId { cell: self.cell.id, number: queued.number })
                    .collect();
                leaving.extend(
                    state.acknowledge_repacked(&segments, overrides, own, elided_own, sizes),
                );
            }
        }
        leaving
    }
}

/// A segment that the uploader took ([`LocalCell::take_closed_or_pending`]).
struct Taken {
    number: u64,
    /// If in memory still.
    footer: Option<Footer>,
    restamped: bool,
    data_len: u64,
}
