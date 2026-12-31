// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs's own: a host's write-ahead log of a cell (doc-14): its closed segments not yet
//! acknowledged, each stamped by its writer's chain, the very object it is to be in the bucket. A
//! segment is in the log before its upload starts, so that every segment that may land in the
//! writer's name is the log's; one leaves it once acknowledged.
//!
//! A writer taking the cell over, here after a crash or elsewhere, puts the log after the
//! cell's end ([`Wal::rebase`]), as the head it took names it (doc-7, The head; TASK-407), by
//! commits: the log keeps its start, the cell's last commit before its first segment, and the
//! cell's last commit says how far the log landed. If it is one of the log's, the log's segments
//! to it are the cell's; if it is that one, or the start, the rest are stamped again on the new
//! writer's chain, after the head's end; otherwise another writer's commits moved the cell on,
//! and the log diverged ([`Error::Diverged`]): its commits, never acknowledged, are lost once
//! `cladefsctl take` drops it. By commits, not by the keys the head names: a log stamped again on a
//! writer's chain is kept so in memory alone (TASK-165.9), a crash after finding it stamped as
//! before, at the keys of none of what landed. A head names a writer's segments only between its
//! commits, so that the log keeps a commit whole until the cell has it whole.

use crate::layout::{Chain, Footer, Fsync, Head};
use crate::{Error, rules};
use extent_frame::segment::{epoch_of, writer_of};
use std::collections::VecDeque;

/// What a writer taking a cell over found ([`Writer::taken`]): the head as it took it, what it
/// names, the cell's segments; the cell's last commit, and the forks it holds, by their
/// children and owners; and the writer's chain then, where its first segment goes, at the head's
/// end. What a host's log is put after ([`Wal::rebase`]).
///
/// [`Writer::taken`]: crate::Writer::taken
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TakenCell {
    pub head: Head,
    pub last_commit: Option<u64>,
    pub chain: Chain,
}

impl TakenCell {
    /// What a writer whose chain is `chain` found taking a cell whose head is `head`, `state` the
    /// cell's state as it names it.
    pub fn of(head: Head, state: &crate::State, chain: Chain) -> Self {
        Self { head, last_commit: state.last_commit, chain }
    }
}

/// What putting a host's log after the end of a cell took out of it ([`Wal::rebase`]).
#[derive(Debug, PartialEq, Eq)]
pub struct Rebased<T> {
    /// The segments the cell holds, landed and named by its head, by their footers, with what
    /// the host keeps of each.
    pub landed: Vec<(Footer, T)>,
}

/// A host's write-ahead log of a cell: its start, the cell's last commit before its first
/// segment, which the guest's history goes on from; then its segments, in order, by their footers,
/// with what the host keeps of each, `T`: its data, or the files holding it.
#[derive(Clone, Debug)]
pub struct Wal<T> {
    start: Option<u64>,
    segments: VecDeque<(Footer, T)>,
}

impl<T> Wal<T> {
    /// An empty log, whose next segment goes on from `start`.
    pub fn new(start: Option<u64>) -> Self {
        Self { start, segments: VecDeque::new() }
    }

    /// cladefs: the log a host's disk held, after `start`, of `segments`, in order, stamped as they
    /// were, which needn't follow each other: what follows the cell is the log's commits, and
    /// [`Wal::rebase`] stamps it anew (TASK-165.9).
    pub fn of(start: Option<u64>, segments: impl IntoIterator<Item = (Footer, T)>) -> Self {
        Self { start, segments: segments.into_iter().collect() }
    }

    /// The cell's last commit before its first segment.
    pub fn start(&self) -> Option<u64> {
        self.start
    }

    /// Its segments, in order.
    pub fn segments(&self) -> impl ExactSizeIterator<Item = &(Footer, T)> {
        self.segments.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    /// The guest's last commit: the last its segments make, or its start.
    pub fn head(&self) -> Option<u64> {
        self.heads().last().copied().flatten()
    }

    /// Adds a segment its writer closed, the next of its chain.
    pub fn push(&mut self, footer: Footer, data: T) {
        if let Some((last, _)) = self.segments.back() {
            debug_assert_eq!(
                (footer.segment, footer.epoch),
                (last.segment + 1, last.epoch),
                "a chain's"
            );
        }
        self.segments.push_back((footer, data));
    }

    /// Takes out its segments to number `through`, acknowledged, and returns them: its start is
    /// then the last commit they make.
    pub fn acknowledge(&mut self, through: u64) -> Vec<(Footer, T)> {
        let count =
            self.segments.iter().take_while(|(footer, _)| footer.segment <= through).count();
        self.take(count)
    }

    /// Takes out its first `count` segments, and returns them: its start is then the last commit
    /// they make.
    fn take(&mut self, count: usize) -> Vec<(Footer, T)> {
        self.start = self.heads()[count];
        self.segments.drain(..count).collect()
    }

    /// The guest's last commit as of each of its first `n` segments, `n` from none to all: its
    /// start, then the last commit each makes, or the one before's, for a segment that makes none
    /// (its fork's alone).
    fn heads(&self) -> Vec<Option<u64>> {
        let mut head = self.start;
        let mut heads = vec![head];
        for (footer, _) in &self.segments {
            head = footer.contents.commits.last().copied().or(head);
            heads.push(head);
        }
        heads
    }

    /// Whether this local WAL of an `Fsync::Wal` cell is already covered by `taken.last_commit`:
    /// requires `taken.head.wal_peer.is_none()` (proving any backup peer's orphan self-drain
    /// finished uploading every peer-acked commit and cleared `wal_peer` under `upload_before_clear`
    /// rather than failing partway), and either (1) `taken.last_commit` is an exact commit tag
    /// from inside one of our local segments (trailing commits in the local WAL were never
    /// peer-acked or S3-acked), or (2) our local WAL ends at an earlier commit of the exact same
    /// writer epoch (`writer_of(head) == writer_of(last)` and `epoch_of(head) < epoch_of(last)`,
    /// e.g. an unsynced `Fsync::Wal` disk lost tail commits on crash that the backup peer uploaded
    /// to the bucket).
    ///
    /// Because `writer_of` is the bucket-fenced writer epoch (unique to one writer), `wal_peer` is
    /// cleared only after all peer-acked commits are cold in the bucket, and every answered commit
    /// on an `Fsync::Wal` cell is replicated to the backup peer or S3 before answering, this never
    /// drops answered commits or masks true divergence from another writer or stale cloned disk.
    fn covered_by_peer_wal(&self, taken: &TakenCell) -> bool {
        if taken.head.level != Some(Fsync::Wal) || taken.head.wal_peer.is_some() {
            return false;
        }
        let Some(last) = taken.last_commit else {
            return false;
        };
        if self.segments.iter().any(|(footer, _)| footer.contents.commits.contains(&last)) {
            return true;
        }
        self.head().is_some_and(|head| {
            writer_of(head) == writer_of(last) && epoch_of(head) < epoch_of(last)
        })
    }

    /// Puts the log after the end of the cell a writer took over, as `taken` says it found it,
    /// by commits: takes out and returns the segments the cell holds, those to the one ending
    /// its last commit, if it is one of the log's, and after it those making no commit, a fork's
    /// alone, whose forks the cell holds (a head names a writer's segments between commits, so
    /// that a fork's alone, after them, is the cell's as its fork is); and stamps the rest again
    /// on the writer's chain, after the head's end, their data as it was and their extents of their
    /// own at the writer's keys; the writer then takes them as it takes any segment it closed. The
    /// log's start is then the cell's last commit, which what it stamped again follows.
    ///
    /// Fails with [`Error::Diverged`], the log unchanged, if another writer's commits moved the
    /// cell on (`wal_follows`): its last commit is neither one of the log's nor its start. An
    /// empty log never diverges: taking a cell with one is how a host takes it, wherever it was.
    pub fn rebase(&mut self, taken: &TakenCell) -> Result<Rebased<T>, Error> {
        let last = taken.last_commit;
        let heads = self.heads();
        let landed = match heads.iter().position(|&head| head == last) {
            Some(landed) => landed,
            None if self.segments.is_empty() || !rules().wal_follows => 0,
            None if self.covered_by_peer_wal(taken) => self.segments.len(),
            None => return Err(Error::Diverged),
        };
        let landed = self.take(landed);
        let mut chain = taken.chain;
        for (footer, _) in &mut self.segments {
            *footer = chain.close(footer.contents.clone());
        }
        self.start = taken.last_commit;
        Ok(Rebased { landed })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{CellId, Contents};
    use extent_frame::segment::tag;

    fn footer_with_commits(cell: CellId, epoch: u64, segment: u64, commits: Vec<u64>) -> Footer {
        let mut chain = Chain::new(cell, epoch, segment, 0);
        chain.close(Contents { commits, ..Contents::default() })
    }

    fn taken(
        cell: CellId,
        level: Option<Fsync>,
        last_commit: Option<u64>,
        epoch: u64,
    ) -> TakenCell {
        TakenCell {
            head: Head { level, epoch, ..Head::default() },
            last_commit,
            chain: Chain::new(cell, epoch, 10, 0),
        }
    }

    #[test]
    fn wal_cell_rebase_covers_mid_segment_peer_wal_commit() {
        let cell = CellId { tenant: 0, id: 7 };
        let c1 = tag(6, 1);
        let c2 = tag(6, 2);
        let seg = footer_with_commits(cell, 6, 0, vec![c1, c2]);

        let mut wal = Wal::of(None, [(seg.clone(), 0u64)]);
        let rebased = wal.rebase(&taken(cell, Some(Fsync::Wal), Some(c1), 8)).unwrap();
        assert_eq!(rebased.landed.len(), 1);
        assert!(wal.is_empty());
        assert_eq!(wal.start(), Some(c1));

        for level in [Some(Fsync::Ordered), None] {
            let mut ordered = Wal::of(None, [(seg.clone(), 0u64)]);
            let err = ordered.rebase(&taken(cell, level, Some(c1), 8)).unwrap_err();
            assert!(matches!(err, Error::Diverged), "level={level:?}: {err:?}");
        }
    }

    #[test]
    fn wal_cell_rebase_covers_same_writer_prefix_and_rejects_other_writer() {
        let cell = CellId { tenant: 0, id: 9 };
        let w3_c1 = tag(3, 1);
        let w3_c2 = tag(3, 2);
        let w4_c2 = tag(4, 2);
        let seg = footer_with_commits(cell, 3, 0, vec![w3_c1]);

        let mut wal = Wal::of(None, [(seg.clone(), 0u64)]);
        let rebased = wal.rebase(&taken(cell, Some(Fsync::Wal), Some(w3_c2), 5)).unwrap();
        assert_eq!(rebased.landed.len(), 1);
        assert!(wal.is_empty());
        assert_eq!(wal.start(), Some(w3_c2));

        let mut diverged_writer = Wal::of(None, [(seg.clone(), 0u64)]);
        let err =
            diverged_writer.rebase(&taken(cell, Some(Fsync::Wal), Some(w4_c2), 5)).unwrap_err();
        assert!(matches!(err, Error::Diverged), "{err:?}");

        let mut ordered = Wal::of(None, [(seg, 0u64)]);
        let err = ordered.rebase(&taken(cell, Some(Fsync::Ordered), Some(w3_c2), 5)).unwrap_err();
        assert!(matches!(err, Error::Diverged), "{err:?}");
    }

    #[test]
    fn wal_cell_rebase_rejects_partial_orphan_drain_while_wal_peer_remains() {
        let cell = CellId { tenant: 0, id: 11 };
        let c1 = tag(6, 1);
        let c2 = tag(6, 2);
        let c3 = tag(6, 3);
        let seg_mid = footer_with_commits(cell, 6, 0, vec![c1, c2]);
        let seg_prefix = footer_with_commits(cell, 6, 0, vec![c1]);

        let mut partial = taken(cell, Some(Fsync::Wal), Some(c1), 7);
        partial.head.wal_peer = Some(crate::layout::WalPeer {
            epoch: 6,
            incarnation: crate::layout::WalId::Boot(1),
            addr: "10.0.0.2:7001".to_owned(),
        });
        let mut wal_mid = Wal::of(None, [(seg_mid, 0u64)]);
        let err = wal_mid.rebase(&partial).unwrap_err();
        assert!(matches!(err, Error::Diverged), "mid-segment with live wal_peer: {err:?}");
        assert_eq!(wal_mid.segments().len(), 1, "must keep local WAL intact on Diverged");

        let mut partial_prefix = taken(cell, Some(Fsync::Wal), Some(c3), 7);
        partial_prefix.head.wal_peer = partial.head.wal_peer;
        let mut wal_prefix = Wal::of(None, [(seg_prefix, 0u64)]);
        let err = wal_prefix.rebase(&partial_prefix).unwrap_err();
        assert!(matches!(err, Error::Diverged), "prefix with live wal_peer: {err:?}");
        assert_eq!(wal_prefix.segments().len(), 1, "must keep local WAL intact on Diverged");
    }
}
