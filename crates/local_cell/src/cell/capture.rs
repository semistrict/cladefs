// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What an [`Fsync::Wal`](bucket_cell::layout::Fsync) cell keeps of its commits for its backup peer
//! ([`Capture`]), and the records it makes of them ([`LocalCell::capture`]).
//!
//! A commit keeps its contents here, which name its data where it is: in segments' raw files, and
//! in files of large extents. Those stay until the commit's record is made, which is as an fsync
//! waits for it, or until the bucket has the commit, which needs no record then. The records go
//! into the [`Outbox`](crate::peer_wal::Outbox), their data with them.

use super::*;
use crate::peer_wal::ReplicaRecord;
use crate::peer_wal::record::{LogRecord, Runs, SegmentLog};
use crate::segments::Recording;
use extent_frame::segment::epoch_of;
use std::collections::VecDeque;

/// The commits that no record is made of yet.
pub(crate) struct Capture {
    /// The last commit that a record was made of, or that needs none.
    recorded: u64,
    /// Those after it, in order.
    waiting: VecDeque<Committed>,
    /// The files of extents' data that nothing else refers to any more, each with the last commit
    /// whose record may be made from it, in these commits' order.
    unreferenced: VecDeque<(u64, String)>,
}

/// A commit, and its contents, by the segments it spans.
struct Committed {
    commit: u64,
    contents: Vec<(SegmentId, Contents)>,
}

/// The log that the records of a segment's commits go in. A cell has one at a time: its commits go
/// on from a segment to the next, never back.
pub(super) type Log = Option<(SegmentId, SegmentLog)>;

/// What a commit has in one segment, read back.
struct ReadBack<F> {
    segment: SegmentId,
    /// What the segment's log is written under.
    recording: Recording<F>,
    record: LogRecord,
    /// The files of the extents stored on their own that it names.
    own_extents: Vec<(u64, Vec<u8>)>,
}

impl Capture {
    /// Keeps the commits after `commit`.
    pub fn after(commit: u64) -> Self {
        Self { recorded: commit, waiting: VecDeque::new(), unreferenced: VecDeque::new() }
    }

    /// The last commit that a record was made of, or that needs none.
    pub fn recorded(&self) -> u64 {
        self.recorded
    }

    /// Commit `commit`, the next, is made, its contents `contents`.
    pub fn committed(&mut self, commit: u64, contents: Vec<(SegmentId, Contents)>) {
        self.waiting.push_back(Committed { commit, contents });
    }

    /// The file at `path`, of an extent's data, is referred to by nothing but a record to be made
    /// of a commit up to `commit`: returns it if none is.
    pub fn leave(&mut self, commit: u64, path: String) -> Option<String> {
        if commit <= self.recorded {
            return Some(path);
        }
        self.unreferenced.push_back((commit, path));
        None
    }

    /// The commits up to `commit` need no record any more: returns the files that were kept for
    /// theirs.
    fn done(&mut self, commit: u64) -> impl Iterator<Item = String> {
        self.recorded = self.recorded.max(commit);
        let recorded = self.recorded;
        while self.waiting.pop_front_if(|waiting| waiting.commit <= recorded).is_some() {}
        let gone = self.unreferenced.iter().take_while(|(commit, _)| *commit <= recorded).count();
        self.unreferenced.drain(..gone).map(|(_, path)| path)
    }
}

impl<F: File> State<F> {
    /// The last commit that a record was made of for the cell's backup peer, or that needs none, if
    /// any is made.
    pub fn recorded(&self) -> Option<u64> {
        self.capture.as_ref().map(Capture::recorded)
    }

    /// The commits up to `commit` need no record any more, one made, or the bucket having them.
    pub fn need_no_record(&mut self, commit: u64) {
        if let Some(capture) = &mut self.capture {
            self.unreferenced.extend(capture.done(commit));
        }
    }

    /// The raw files of the segments framed that no record is to be made from any more, to be removed.
    pub fn retire_raw(&mut self) -> framer::RetiredRaw<F> {
        let recorded = self.recorded();
        self.segments.retire(recorded)
    }
}

impl<D: Dir> LocalCell<D> {
    /// Has the cell keep its commits from now on for its backup peer.
    pub(crate) fn enable_capture(&self) {
        let mut state = self.lock();
        let commit = state.epoch;
        state.capture.get_or_insert_with(|| Capture::after(commit));
    }

    /// Makes the records of the commits up to `through` that none was made of, in the
    /// [`outbox`](LocalCell::peer_wal_outbox). One that the host refuses for now leaves its commit
    /// for the next to ask; one that fails otherwise fails the cell.
    pub(crate) async fn capture(&self, through: u64) -> Result<(), Error> {
        let mut log = self.capturing.lock().await;
        host_fs::blocking_async(|| {
            while self.capture_next(&mut log, through)? {}
            Ok(())
        })
        .await
    }

    /// Makes the records of the first commit that none was made of: returns whether there was one
    /// up to `through`.
    fn capture_next(&self, log: &mut Log, through: u64) -> Result<bool, Error> {
        let format = self.record_format()?;
        let next = |state: &mut State<D::File>| {
            let waiting = &mut state.capture.as_mut()?.waiting;
            waiting.pop_front_if(|waiting| waiting.commit <= through)
        };
        let Some(Committed { commit, contents }) = next(&mut self.lock()) else { return Ok(false) };
        let read = self.read_back(&contents);
        let mut state = self.lock();
        let recorded = state.recorded().unwrap_or(commit);
        let read = match read {
            // Its files went with the bucket's having it, maybe.
            _ if commit <= recorded => return Ok(true),
            Ok(read) => read,
            Err(err) => {
                let err = err.context(format!("reading commit {commit} back for its backup peer"));
                if is_transient_io(&err) {
                    let capture = state.capture.as_mut().expect("a commit kept");
                    capture.waiting.push_front(Committed { commit, contents });
                } else {
                    state.fail(&err);
                }
                return Err(err);
            }
        };
        let mut outbox = self.peer_wal_outbox();
        for ReadBack { segment, recording, record, own_extents } in read {
            let records = match log.take() {
                Some((of, records)) if of == segment => records,
                _ => SegmentLog::new(recording.salt, recording.encryption, format),
            };
            let (_, records) = log.insert((segment, records));
            let (log_header, framed_record) = records.append(segment, &record);
            let contents = record.contents;
            let continued = contents.continued.as_ref().map(|part| part.commit);
            let last = continued.or_else(|| contents.commits.last().copied());
            let record = ReplicaRecord {
                commit_seq: last.map_or(0, epoch_of),
                segment: segment.number,
                log_header,
                framed_record,
                own_extents,
                // The end of a commit that spans segments says that the peer has all of it (review
                // #1540 #6488).
                completes_commit: continued.is_none(),
            };
            outbox.push(record, &contents);
        }
        drop(outbox);
        state.need_no_record(commit);
        let retired = state.retire_raw();
        self.tidy_behind(&mut state);
        drop(state);
        framer::remove_raw(&*self.dir, retired);
        Ok(true)
    }

    /// What a commit whose contents are `contents` has in each segment it spans, read back.
    fn read_back(
        &self,
        contents: &[(SegmentId, Contents)],
    ) -> Result<Vec<ReadBack<D::File>>, Error> {
        let of_segment = |(segment, contents): &(SegmentId, Contents)| {
            let recording = self.lock().segments.recording(&*self.dir, *segment)?;
            let runs = Runs::held(contents, &*recording.file)?;
            let own = contents.own.iter().map(|&(sequence, _)| {
                let path = extent_path(ExtentId { cell: self.cell.id, sequence });
                let bytes = self.read_file(&path).with_context(|| format!("reading {path}"))?;
                Ok((sequence, bytes))
            });
            let own_extents = own.collect::<Result<_, Error>>()?;
            let record = LogRecord { contents: contents.clone(), runs };
            Ok(ReadBack { segment: *segment, recording, record, own_extents })
        };
        contents.iter().map(of_segment).collect()
    }

    /// The bytes of the cell's file at `path`.
    fn read_file(&self, path: &str) -> Result<Vec<u8>, Error> {
        let file = self.dir.open(path, false)?;
        let mut bytes = vec![0; usize::try_from(file.size()?)?];
        file.read_at(&mut bytes, 0)?;
        Ok(bytes)
    }

    /// The version that its records are written at, which its bucket's storage version says.
    fn record_format(&self) -> Result<u32, Error> {
        let storage = crate::layout::storage_for_dir(&*self.dir);
        Ok(crate::peer_wal::record::format_for_storage(storage)?)
    }

    /// The records made for the cell's backup peer, not taken yet.
    pub(crate) fn peer_wal_outbox(&self) -> std::sync::MutexGuard<'_, crate::peer_wal::Outbox> {
        self.peer_wal_outbox.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
