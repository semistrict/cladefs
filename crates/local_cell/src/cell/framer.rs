// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What a cell does to its directory behind its callers ([`Framer`]): it frames the segments that
//! closed, and removes the files that nothing refers to any more; and the waits for it.

use super::*;
use super::punch::give_back;
use crate::state::Refused;
use std::ops::ControlFlow;

/// What a cell's segments are framed with, behind what closed them ([`LocalCell::frame_behind`]):
/// its directory, its state, which each framing ends itself in, and what is notified as one does. A
/// framer frames the segments closed, one after another, in the order they closed
/// (`Unframed::frame_as`), and tidies the directory between them ([`Framer::tidy`]): on a thread of
/// its own, started as there is work for it, and gone once there is none.
struct Framer<D: Dir> {
    dir: Arc<D>,
    state: Arc<SharedLock<Mutex<State<D::File>>>>,
    idle: Arc<Event>,
    segment_written: Arc<std::sync::OnceLock<Arc<tokio::sync::Notify>>>,
    held: Arc<HeldParts>,
    stop_retries: Arc<std::sync::atomic::AtomicBool>,
    bucket_ratchet: Option<Arc<formats::Ratchet>>,
    punch_pins: Arc<PunchPins>,
}

impl<D: Dir> Clone for Framer<D> {
    fn clone(&self) -> Self {
        Self {
            dir: self.dir.clone(),
            state: self.state.clone(),
            idle: self.idle.clone(),
            segment_written: self.segment_written.clone(),
            held: self.held.clone(),
            stop_retries: self.stop_retries.clone(),
            bucket_ratchet: self.bucket_ratchet.clone(),
            punch_pins: self.punch_pins.clone(),
        }
    }
}

impl<D: Dir> Framer<D> {
    fn lock(&self) -> Locked<'_, D::File> {
        Locked::new(self.state.with(Mutex::lock))
    }

    /// Has the uploader look again at the segment it waits for.
    fn wake_uploader(&self) {
        if let Some(wake) = self.segment_written.get() {
            wake.notify_one();
        }
    }

    fn retries_stopped(&self) -> bool {
        self.stop_retries.load(std::sync::atomic::Ordering::Acquire)
    }

    /// What failed with `error`, to be tried again, if the host refused it for now, `tries` counting
    /// how often in a row: until the cell closes, however long that is. The disk may work again, and
    /// a cell failed for it would lose what it was answered for, by its daemon's queues too, which it
    /// knows nothing of (boards 19668, 19855). Refused that often, it is overdue.
    fn again(&self, state: &State<D::File>, error: &Error, tries: &mut u32) -> Option<Refused> {
        if self.retries_stopped()
            || state.standing.whole().is_err()
            || state.standing.is_closed()
            || !is_transient_io(error)
        {
            return None;
        }
        *tries = tries.saturating_add(1);
        let overdue = *tries > MAX_FRAMING_RETRIES;
        if overdue {
            self.wake_uploader();
        }
        Some(Refused::with(error, overdue))
    }

    /// Whether what failed with `error`, done on the thread of whoever holds `state`, is left to be
    /// tried again at the next kick, as the host refused it for now.
    fn deferred_here(&self, state: &State<D::File>, error: &Error) -> bool {
        !self.retries_stopped()
            && state.standing.whole().is_ok()
            && !state.standing.is_closed()
            && is_transient_io(error)
    }

    /// The framer's thread: frames the segments queued, one after another, looks ahead at the parts
    /// queued between, and tidies, until there is nothing of these to do; its turn over early if the
    /// host refused it a framing. It never goes with a segment queued, so that what waits for a
    /// framing needs start none.
    fn frame_queued(&self, tries: &mut u32) -> Turn {
        let mut state = self.lock();
        loop {
            // First, as it makes room, which a framing may have been refused for.
            if std::mem::take(&mut state.framing.tidy) {
                state = self.tidy(state);
                continue;
            }
            let unframed = match state.framing.queue.pop_front() {
                None => break,
                Some(Job::See(number, part)) => {
                    state = self.see(state, number, part);
                    continue;
                }
                Some(Job::Frame(unframed)) => unframed,
            };
            // cladefs: none once the cell failed, a segment before it among what failed, saying so
            // (TASK-165.9).
            let whole = state.standing.whole();
            let number = unframed.number();
            let (ahead, raw_stays) = (state.segments.take_seen(number), raw_stays(&state, number));
            drop(state);
            let framed = whole.and_then(|()| self.frame(&unframed, ahead, raw_stays));
            state = self.lock();
            if framed.is_ok() {
                *tries = 0;
            } else if let Err(ref error) = framed
                && let Some(refused) = self.again(&state, error, tries)
            {
                log::warn!("extent store: framing segment {number:?}: {error:#}: trying again");
                state.framing.refused = Some(refused);
                state.framing.queue.push_front(Job::Frame(unframed));
                self.idle.notify(usize::MAX);
                return Turn::Again;
            }
            let retired = self.framing_ended(&mut state, number, framed, raw_stays);
            drop(state);
            remove_raw(&*self.dir, retired);
            state = self.lock();
        }
        state.framing.running = false;
        self.idle.notify(usize::MAX);
        Turn::Done
    }

    /// On the caller's thread, holding `state`, if the directory's I/O is its callers' alone, or the
    /// host refuses a thread to frame on: does what the framer's thread does. No framer runs
    /// meanwhile. Transient OS errors leave the failed job queued without poisoning the cell
    /// (board 15015, review 245) and return the error so waiters can retry.
    fn frame_here(&self, state: &mut State<D::File>) -> Option<Error> {
        let mut deferred = None;
        loop {
            if std::mem::take(&mut state.framing.tidy) {
                self.tidy_here(state);
                continue;
            }
            let unframed = match state.framing.queue.pop_front() {
                None => break,
                Some(Job::See(number, part)) => {
                    self.see_here(state, number, part);
                    continue;
                }
                Some(Job::Frame(unframed)) => unframed,
            };
            let number = unframed.number();
            let (ahead, raw_stays) = (state.segments.take_seen(number), raw_stays(state, number));
            let whole = state.standing.whole();
            let framed = whole.and_then(|()| self.frame(&unframed, ahead, raw_stays));
            if let Err(error) = &framed
                && self.deferred_here(state, error)
            {
                log::warn!(
                    "extent store: framing segment {number:?} on caller thread: {error:#}: \
                     deferring retry"
                );
                state.framing.refused = Some(Refused::with(error, false));
                state.framing.queue.push_front(Job::Frame(unframed));
                // Drop speculative look-ahead jobs queued behind the deferred frame so idle waiters
                // need no progress from the deferred `Job::Frame` (review 255 #1390).
                state.framing.queue.retain(|job| matches!(job, Job::Frame(_)));
                deferred = framed.err();
                break;
            }
            remove_raw(&*self.dir, self.framing_ended(state, number, framed, raw_stays));
        }
        state.framing.running = false;
        self.idle.notify(usize::MAX);
        deferred
    }

    /// Frames `unframed`, whose parts looked at ahead are `ahead`, its raw file to stay if
    /// `raw_stays`.
    fn frame(
        &self,
        unframed: &Unframed<D::File>,
        ahead: Vec<Option<crate::framing::Looked>>,
        raw_stays: bool,
    ) -> Result<Arc<Framed<D::File>>, Error> {
        let format = bucket_layout_format(self.dir.host(), self.bucket_ratchet.as_deref())?;
        unframed.frame_as(&*self.dir, ahead, (format, raw_stays))
    }

    /// Segment `number`'s framing ended, as `framed` says, in `state`: the segment is read from its
    /// framed file from now on, or the cell failed, which the framing of a segment closed is part
    /// of, its error naming it. Returns the raw files that go now.
    fn framing_ended(
        &self,
        state: &mut State<D::File>,
        number: SegmentId,
        framed: Result<Arc<Framed<D::File>>, Error>,
        raw_stays: bool,
    ) -> RetiredRaw<D::File> {
        state.framing.refused = None;
        match framed {
            Ok(framed) => state.segments.framed(number, framed, raw_stays),
            Err(error) => {
                log::error!("extent store: framing segment {number:?}: {error:#}");
                let error = anyhow!("framing segment {number:?}: {error:#}");
                state.fail(&error);
                state.segments.framing_failed(number, format!("{error:#}"));
            }
        }
        // What an ephemeral cell let go of in it goes now, as it is the cell's only copy from here
        // on, nobody's to acknowledge.
        state.framing.tidy |= state.untidy();
        self.idle.notify(usize::MAX);
        self.wake_uploader();
        state.segments.retire(state.recorded())
    }

    /// Removes the files that nothing the cell holds refers to any more, and gives back the runs of
    /// an ephemeral cell's segments that hold nothing of it, holding no lock as it does. What the
    /// host refuses is tried again as the cell is next tidied.
    fn tidy<'a>(&'a self, mut state: Locked<'a, D::File>) -> Locked<'a, D::File> {
        let (paths, punches) = state.take_untidy();
        drop(state);
        let left = remove_files(&*self.dir, paths);
        let cached = |segment| self.lock().segments.closed_file_cached(segment);
        let deferred = give_back(&*self.dir, &self.punch_pins, punches, cached);
        let mut state = self.lock();
        state.untidied(left, deferred);
        state
    }

    /// [`Framer::tidy`], holding `state`.
    fn tidy_here(&self, state: &mut State<D::File>) {
        let (paths, punches) = state.take_untidy();
        let left = remove_files(&*self.dir, paths);
        let cached = |segment| state.segments.closed_file_cached(segment);
        let deferred = give_back(&*self.dir, &self.punch_pins, punches, cached);
        state.untidied(left, deferred);
    }

    /// cladefs: looks ahead at part `part` of segment `number`, written whole, holding no lock, as
    /// its segment fills, as [`Framer::see_here`] does (TASK-400).
    fn see<'a>(
        &'a self,
        mut state: Locked<'a, D::File>,
        number: SegmentId,
        part: u64,
    ) -> Locked<'a, D::File> {
        let Some((raw, look, raw_only)) = Self::to_see(&state, number) else { return state };
        state.framing.looking = true;
        drop(state);
        fail::fail_point!("cell::looking_ahead");
        let seen = self.look(&*raw, part, look, raw_only);
        let mut state = self.lock();
        Self::saw(&mut state, (number, part), seen);
        state.framing.looking = false;
        self.idle.notify(usize::MAX);
        state
    }

    /// cladefs: looks ahead at part `part` of segment `number`, written whole, holding `state`: for
    /// its framing, which reads it no more if it frames the segment in place, nor if it holds it
    /// packed, which this has it do if the segment looks as if it will be framed in a copy; unless
    /// its framing took its parts' looks already, or the cell failed, or closed (TASK-400).
    fn see_here(&self, state: &mut State<D::File>, number: SegmentId, part: u64) {
        if let Some((raw, look, raw_only)) = Self::to_see(state, number) {
            let seen = self.look(&*raw, part, look, raw_only);
            Self::saw(state, (number, part), seen);
        }
    }

    /// cladefs: segment `number`'s raw file, if a look ahead at a part of it is for anything
    /// ([`Framer::see_here`]), the look at its parts seen so far, and whether the cell is
    /// ephemeral (raw-only look-ahead, board 11365).
    fn to_see(
        state: &State<D::File>,
        number: SegmentId,
    ) -> Option<(Arc<RawFile<D::File>>, Look, bool)> {
        let open = state.standing.whole().is_ok() && !state.standing.is_closing();
        open.then(|| state.segments.see(number)).flatten()
    }

    /// cladefs: a look ahead at part `part` of a segment, in its raw file `raw`, whose parts seen
    /// before it look as `look` says ([`framing::look_ahead`]): what it saw, and the part held, if
    /// it is to be packed: by the threads packing ahead, at the host's lowest priority, held
    /// pending until then ([`framing::pack_ahead`]); here and now, on a directory whose I/O is its
    /// callers' alone, as the cell's tests' are, and in the Shuttle tests, whose schedule no thread
    /// of the cell's runs outside of. cladefs: of an encrypted raw file too, its part seen as
    /// stored and packed, and held, in the clear, in memory, until its framing encrypts it
    /// (TASK-411.23, TASK-421). Ephemeral segments (`raw_only`) skip decryption and compression
    /// sampling (board 11365).
    fn look(
        &self,
        raw: &RawFile<D::File>,
        part: u64,
        look: Look,
        raw_only: bool,
    ) -> io::Result<(Seen, Option<Hold>)> {
        if raw_only {
            return Ok((framing::see_raw(raw, part)?, None));
        }
        if !self.dir.concurrent() || cfg!(feature = "shuttle") {
            let (seen, packed) = framing::see(raw, part, look)?;
            return Ok((seen, packed.map(|packed| self.held.hold(packed))));
        }
        let (seen, data) = framing::look_ahead(raw, part, look)?;
        let held = data.map(|data| {
            let (held, pending) = self.held.pend();
            framing::pack_ahead(self.dir.host().map(Arc::as_ref), part, data, pending);
            held
        });
        Ok((seen, held))
    }

    /// cladefs: a look ahead at part `part` of segment `number` saw `seen`, holding the part, or
    /// to, if it is to be packed, or failed: its framing reads the part itself then, which fails as
    /// it may.
    fn saw(
        state: &mut State<D::File>,
        (number, part): (SegmentId, u64),
        seen: io::Result<(Seen, Option<Hold>)>,
    ) {
        match seen {
            Ok((seen, held)) => state.segments.saw(number, part, seen, held),
            Err(err) => log::warn!("extent store: looking at part {part} of {number:?}: {err}"),
        }
    }

    /// Has a thread frame the segments queued, `Framing::running` said: `false` if the host refuses
    /// one.
    fn spawn_framer(&self) -> bool {
        let (framer, mut tries) = (self.clone(), 0);
        spawn_turns(move || framer.frame_queued(&mut tries))
    }
}

/// The raw files of segments framed, to be removed, with the handles on them open still.
type RetiredRaw<F> = Vec<(SegmentId, Option<Arc<RawFile<F>>>)>;

/// Whether segment `number`'s raw file stays once it is framed, for records to be made from it.
fn raw_stays<F: File>(state: &State<F>, number: SegmentId) -> bool {
    state.segments.raw_stays(number, state.recorded())
}

/// Removes `retired`, each before the last handle on it goes, which so writes none of its pages back.
pub(super) fn remove_raw<D: Dir>(dir: &D, retired: RetiredRaw<D::File>) {
    for (number, raw) in retired {
        remove_files(dir, [open_segment_path(number)]);
        drop(raw);
    }
}

/// Removes the files at `paths`. Returns those it couldn't, having logged why.
pub(super) fn remove_files<D: Dir>(
    dir: &D,
    paths: impl IntoIterator<Item = String>,
) -> Vec<String> {
    let stays = |path: &String| match dir.remove(path) {
        Err(err) if !not_found(&err) => {
            log::warn!("extent store: failed to remove {path}: {err}");
            true
        }
        _ => false,
    };
    paths.into_iter().filter(stays).collect()
}

impl<D: Dir> LocalCell<D> {
    /// cladefs: what frames the cell's segments off its commits ([`Framer`]).
    fn framer(&self) -> Framer<D> {
        Framer {
            dir: self.dir.clone(),
            state: self.state.clone(),
            idle: self.idle.clone(),
            segment_written: self.segment_written.clone(),
            held: self.held.clone(),
            stop_retries: self.stop_retries.clone(),
            bucket_ratchet: self.bucket_ratchet.clone(),
            punch_pins: self.punch_pins.clone(),
        }
    }

    /// Registers an uploader wakeup notified whenever a closed segment finishes writing its
    /// framed file.
    pub(crate) fn wake_on_segment_written(&self, wake: Arc<tokio::sync::Notify>) {
        // Registered once when the cell's uploader opens it.
        let _ = self.segment_written.set(wake);
    }

    /// cladefs: frames `closed`, segments just closed, which `state` holds, off what closed them:
    /// a commit, a write finding no room, a closing between commits or a fork's commit, alike. Its
    /// framing writes its file ([`Unframed::frame_as`]), then ends itself, holding the state: the
    /// segment read from its framed file from now on, its raw file going ([`Segments::retire`]); or
    /// the cell failed. Whatever comes next, or never does, only waits for that, as a hand-over, the
    /// cell's closing and [`LocalCell::close_now`] do (TASK-153.8): it ends whether or not a commit
    /// comes after (TASK-150.2), and a closing waits for every one, being counted
    /// ([`Segments::framings`], TASK-79.99). On a thread of its own, which would otherwise hold up
    /// every write and commit behind it for as long as reading, compressing and writing a segment
    /// takes (TASK-41: 67 ms under pgbench, the cell's commits' time); on the caller's, if the
    /// directory's I/O is its callers' alone ([`Dir::concurrent`], TASK-79.79), or if the host
    /// refuses a thread, rather than panic through the cell's locks, which the caller holds
    /// (TASK-79.80).
    pub(super) fn frame_behind(
        &self,
        state: &mut State<D::File>,
        closed: impl IntoIterator<Item = Unframed<D::File>>,
    ) {
        // One framer at a time, in the order the segments closed, which the uploader takes them in.
        for unframed in closed {
            state.segments.framing_begun(unframed.number());
            state.framing.queue.push_back(Job::Frame(unframed));
        }
        // Deferred caller-thread framing errors remain queued, for whoever waits for the framing to
        // try again ([`LocalCell::wait_for_framings`]).
        let _ = self.kick_framing(state);
    }

    /// cladefs: has the framer look ahead at the parts of segments written whole since it last did,
    /// as they fill, behind the framings queued before them, as it frames them
    /// ([`LocalCell::frame_behind`]): its framings in place read them no more (TASK-400). A
    /// segment's framing read all of its data back as it closed, seconds after its guest wrote it,
    /// from the host's disk once the host had let its pages go, its 16 GiB at its limit in the long
    /// mode, 0.7-5.7 s with eight VMs and their bucket keeping the disk busy.
    pub(super) fn see_ahead(&self, state: &mut State<D::File>) {
        let seeing = state.segments.take_seeing();
        if seeing.is_empty() {
            return;
        }
        let jobs = seeing.into_iter().map(|(number, part)| Job::See(number, part));
        state.framing.queue.extend(jobs);
        // Deferred caller-thread framing errors remain queued for the next kick.
        let _ = self.kick_framing(state);
    }

    /// Has the cell tidied behind its callers ([`Framer::tidy`]), if there is anything to tidy.
    pub(super) fn tidy_behind(&self, state: &mut State<D::File>) {
        if state.untidy() {
            state.framing.tidy = true;
            // Deferred caller-thread framing errors remain queued for the next kick.
            let _ = self.kick_framing(state);
        }
    }

    /// Runs the framer, if none runs and there is work for it, as after a framing that the host
    /// refused the caller's thread: returning a transient error if that deferred work again
    /// (board 15015, review 245).
    pub(super) fn kick_framing(&self, state: &mut State<D::File>) -> Option<Error> {
        let idle = state.framing.queue.is_empty() && !state.framing.tidy;
        if idle || std::mem::replace(&mut state.framing.running, true) {
            return None;
        }
        let framer = self.framer();
        if self.dir.concurrent() && framer.spawn_framer() {
            return None;
        }
        framer.frame_here(state)
    }

    /// Why the cell's framings are overdue, if they are ([`Refused::overdue`]), which what waits for
    /// one is told rather than wait on. Not once their retries stopped: the next try is the last.
    pub(super) fn framings_overdue(&self, state: &State<D::File>) -> Option<Error> {
        let stopped = self.stop_retries.load(std::sync::atomic::Ordering::Acquire);
        state.framing.overdue().filter(|_| !stopped)
    }

    /// cladefs: waits, holding no lock, for the cell's framings, until `done` says of its state what
    /// came of those its caller waits for. Fails, saying why, if none may come of them for now: put
    /// off by the caller-thread path, no thread to try them again (board 15015); or refused by the
    /// host for so long that nothing says when they end, which the caller may hold up itself, and so
    /// what would free a full disk (board 19668): with what the last try met, the next one's time
    /// not come yet.
    pub(super) async fn wait_for_framings<T>(
        &self,
        done: impl Fn(&State<D::File>) -> Option<T>,
    ) -> Result<T, Error> {
        loop {
            // Kicked under the lock that looks, so that a deferred caller-thread job never stalls
            // it; and listened for under it, so that no change after the look is missed.
            let changed = crate::upload::blocking(|| {
                let mut state = self.lock();
                let deferred = self.kick_framing(&mut state);
                if let Some(done) = done(&state) {
                    return Ok(ControlFlow::Break(done));
                }
                if !state.framing.running {
                    return Err(deferred.unwrap_or_else(|| anyhow!("deferred framing")));
                }
                if let Some(overdue) = self.framings_overdue(&state) {
                    return Err(overdue);
                }
                Ok(ControlFlow::Continue(self.idle.listen()))
            });
            match changed? {
                ControlFlow::Break(done) => return Ok(done),
                ControlFlow::Continue(changed) => changed.await,
            }
        }
    }

    /// cladefs: the numbers of the cell's segments being framed behind what closed them
    /// ([`LocalCell::frame_behind`]): their framed files, in the cell directory already, are whole
    /// only once their framings end, their raw files holding their data meanwhile. What reads the
    /// directory beside the cell, as a test does, reads no other framed file (TASK-189).
    pub fn framing(&self) -> Vec<u64> {
        let state = self.lock();
        let framing = state.segments.framings().iter();
        let ours = framing.filter(|segment| segment.cell == self.cell.id);
        ours.map(|segment| segment.number).collect()
    }

    /// Kicks any deferred caller-thread framing on a blocking thread,
    /// returning the transient error if the caller-thread path still deferred work (review 250).
    pub(super) fn kick_deferred_framing(&self) -> Option<Error> {
        crate::upload::blocking(|| {
            let mut state = self.lock();
            self.kick_framing(&mut state)
        })
    }

    /// cladefs: waits, holding no lock, for the framings of segment `number` and those before it to
    /// end: fails if one failed.
    pub(super) async fn wait_framed_through(&self, number: u64) -> Result<(), Error> {
        let framing =
            |segment: &SegmentId| segment.cell == self.cell.id && segment.number <= number;
        let failure = self
            .wait_for_framings(|state| {
                let segment = SegmentId { cell: self.cell.id, number };
                let ended = !state.segments.framings().iter().any(framing);
                ended.then(|| state.segments.framing_failure(segment).map(str::to_owned))
            })
            .await
            .with_context(|| format!("framing segment {}", Short(number)))?;
        match failure {
            Some(error) => bail!("framing segment {}: {error}", Short(number)),
            None => Ok(()),
        }
    }

    /// cladefs: waits, holding no lock, for the framings of `segments` to end, each of which ends
    /// itself ([`LocalCell::frame_behind`]): fails if one failed.
    pub(super) async fn wait_framed_all(&self, segments: Vec<SegmentId>) -> Result<(), Error> {
        let failure = self
            .wait_for_framings(|state| {
                let ended = !segments.iter().any(|&number| state.segments.is_framing(number));
                let failed = || segments.iter().find_map(|&n| state.segments.framing_failure(n));
                ended.then(|| failed().map(str::to_owned))
            })
            .await
            .context("framing a segment")?;
        match failure {
            Some(error) => bail!("framing a segment: {error}"),
            None => Ok(()),
        }
    }

    /// cladefs: waits, holding no lock, for every framing running to end, or to have failed, which it
    /// fails then.
    pub async fn wait_framed(&self) -> Result<(), Error> {
        // Taken before the framings are kicked, so that a permanent caller-thread failure during the
        // kick is still found among them (review 255 #1390, review 256 #1402).
        let framing = self.state()?.segments.framings().iter().copied().collect();
        self.wait_framed_all(framing).await?;
        self.lock().standing.whole()
    }

    /// cladefs: waits, holding no lock, until the cell does nothing to its directory off its
    /// callers' threads: no segment is being framed, no look ahead is queued or reading
    /// (`LocalCell::see_ahead`), and what nothing refers to any more is gone. What reads the
    /// directory beside the cell, as a test does, finds then every file it lists still there under
    /// the name listed, as after [`LocalCell::close`], until its callers, or its uploader, do
    /// something more (TASK-463). Fails if the cell failed.
    pub async fn wait_idle(&self) -> Result<(), Error> {
        self.wait_for_framings(|state| {
            let idle = state.segments.framings().is_empty() && state.framing.is_idle();
            idle.then(|| state.standing.whole())
        })
        .await
        .context("waiting for cell idle")?
    }
}
