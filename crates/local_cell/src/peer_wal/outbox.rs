// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What an `Fsync::Wal` cell's writer has flushed for its backup peer and not sent it yet, each
//! record with where it is in the writer's log ([`Placed`]).
//!
//! A peer's ack of a record says that the peer has that record, not the log before it: some of
//! that may never have been sent. Commits recovered from the host's disk are never queued here,
//! and a record taken from here is gone if attaching a peer fails, or its caller stops waiting.
//! The bucket may be without them for a while yet. So each record says what it follows, and
//! [`super::PeerWalReplicator`] counts a peer's ack of it only once the log before it is on that
//! peer or in the bucket (rule `ack_only_joined`).

use super::ReplicaRecord;
use extent_frame::segment::{Contents, epoch_of};
use std::collections::VecDeque;
use std::sync::Arc;

/// A record, and where it is in its writer's log.
#[derive(Clone, Debug)]
pub struct Placed {
    pub record: Arc<ReplicaRecord>,
    /// Its place in the log: one more than that of the record just before it, and two if commits
    /// between them were never queued.
    pub(super) place: u64,
    /// The commit that, in the bucket, has the bucket hold all of the log before this record: the
    /// last before it, or, if this record goes on with a commit, that commit.
    pub(super) after: u64,
}

/// The records queued, in the order of the log.
#[derive(Debug, Default)]
pub(crate) struct Outbox {
    /// The place of the last record queued.
    place: u64,
    /// The last commit any record queued is of.
    last: u64,
    queued: VecDeque<Placed>,
}

impl Outbox {
    /// Queues `record`, of `contents`, the log's next.
    pub(crate) fn push(&mut self, record: ReplicaRecord, contents: &Contents) {
        let continued = contents.continued.as_ref().map(|part| part.commit);
        let first = contents.commits.first().copied().or(continued).map_or(0, epoch_of);
        let before = first.saturating_sub(1);
        // Commits none of which was queued, as those before the cell opened are not.
        let skipped = before > self.last;
        self.place += if skipped { 2 } else { 1 };
        let after = self.last.max(before);
        self.last = self.last.max(record.commit_seq);
        self.queued.push_back(Placed { record: Arc::new(record), place: self.place, after });
    }

    /// Takes the records of commits up to `through`, in order.
    pub(crate) fn take(&mut self, through: u64) -> Vec<Placed> {
        let taken = self.queued.iter().take_while(|p| p.record.commit_seq <= through).count();
        self.queued.drain(..taken).collect()
    }

    /// Forgets the records of commits up to `in_bucket`, which the bucket has.
    pub(crate) fn trim(&mut self, in_bucket: u64) {
        drop(self.take(in_bucket));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use extent_frame::segment::Continued;

    /// A record of the commits `whole`, and of a part of the commit `part`, if any.
    fn push(outbox: &mut Outbox, whole: &[u64], part: Option<u64>) {
        let tagged = |commit: u64| extent_frame::segment::tag(3, commit);
        let contents = Contents {
            commits: whole.iter().copied().map(tagged).collect(),
            continued: part.map(|part| Continued { commit: tagged(part), extents: Vec::new() }),
            ..Contents::default()
        };
        let record = ReplicaRecord {
            commit_seq: part.or(whole.last().copied()).unwrap(),
            segment: 0,
            log_header: Vec::new(),
            framed_record: vec![0],
            own_extents: Vec::new(),
            completes_commit: part.is_none(),
        };
        outbox.push(record, &contents);
    }

    fn placed(outbox: &mut Outbox, through: u64) -> Vec<(u64, u64)> {
        outbox.take(through).iter().map(|p| (p.place, p.after)).collect()
    }

    /// What says where a record is, for each way the one before it can be missing here or be a part
    /// of the same commit.
    #[test]
    fn a_record_says_what_it_follows() {
        let mut outbox = Outbox::default();
        // The cell opened with commits up to 4 recovered from its disk.
        push(&mut outbox, &[5, 6], None);
        push(&mut outbox, &[7], Some(8));
        push(&mut outbox, &[], Some(8));
        push(&mut outbox, &[8, 9], None);
        // 10 was never queued.
        push(&mut outbox, &[11], None);
        assert_eq!(placed(&mut outbox, 6), [(2, 4)]);
        // The end of a commit follows its other parts, which the bucket has only with all of it.
        assert_eq!(placed(&mut outbox, 9), [(3, 6), (4, 8), (5, 8)]);
        assert_eq!(placed(&mut outbox, u64::MAX), [(7, 10)]);
        // The first commit of a cell follows none.
        let mut outbox = Outbox::default();
        push(&mut outbox, &[1], None);
        assert_eq!(placed(&mut outbox, 1), [(1, 0)]);
    }
}
