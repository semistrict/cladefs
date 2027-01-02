// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A cell's closed segments that its bucket hasn't acknowledged yet, in order ([`Queue`]): what its
//! uploader takes, and what a hand-over's index names.

use crate::segments::footer_last;
use extent_frame::segment::{CellId, Footer};
use std::collections::VecDeque;

/// Maximum number of full [`Footer`] structs retained in memory per cell's [`Queue`] before
/// older durably-framed segments evict their footers and reload them on demand from disk at
/// upload time (board 17310).
const WAL_FOOTER_CACHE_LIMIT: usize = 64;

/// A segment, closed, and not yet acknowledged: its number, lightweight metadata kept
/// in RAM for O(1) backlog scaling, optional cached [`Footer`] (evicted when deep backlogs grow
/// past [`WAL_FOOTER_CACHE_LIMIT`] and reloaded from the framed file tail on upload), whether its
/// writer's chain stamped it anew after a takeover, its data/own byte counts, and whether the
/// uploader took it.
pub(crate) struct Queued {
    pub number: u64,
    pub last_commit: u64,
    pub commit_end: Option<u64>,
    pub continues: bool,
    pub bucket_segment: u64,
    pub bucket_epoch: u64,
    pub own: Vec<(u64, u64)>,
    pub data_len: u64,
    pub footer: Option<Footer>,
    pub restamped: bool,
    pub bytes: u64,
    taken: bool,
}

/// A cell's closed segments not yet acknowledged, in order, which the uploader takes once they are
/// framed, and acknowledges in order; and its start, the cell's commit before the first, which
/// acknowledging moves on.
pub(crate) struct Queue {
    segments: VecDeque<Queued>,
    start: Option<u64>,
    /// cladefs: those acknowledged that go on with a commit the next end, held until the one ending
    /// it is acknowledged too ([`Queue::acknowledge`], TASK-338).
    held: Vec<Queued>,
    /// Incremental sum of [`Queued::bytes`] across `segments` (tracked in `u128` so saturation on
    /// `push` still decrements accurately on `acknowledge`) so [`Queue::bytes`] is O(1) (board
    /// 2654 / TASK-628).
    bytes: u128,
}

impl Queue {
    /// A queue of `segments`, after `start`.
    pub fn new(start: Option<u64>, segments: impl IntoIterator<Item = Queued>) -> Self {
        let segments: VecDeque<Queued> = segments.into_iter().collect();
        let bytes = segments.iter().fold(0u128, |acc, queued| acc + u128::from(queued.bytes));
        Self { segments, start, held: Vec::new(), bytes }
    }

    /// Segment `number`, closed, whose footer is `footer`, holding `bytes` of data with the
    /// extents stored on their own its footer names, as its writer's chain stamped it as it closed.
    pub fn push(&mut self, number: u64, footer: Footer, bytes: u64) {
        let queued = Queued::new(number, footer, false, bytes);
        self.bytes += u128::from(queued.bytes);
        self.segments.push_back(queued);
    }

    /// Evicts cached [`Footer`] structs from queued segments past [`WAL_FOOTER_CACHE_LIMIT`] when
    /// `can_evict(number)` confirms the segment is framed, its footer in its file, and it is not
    /// restamped (board 17310).
    pub fn evict_excess_footers(&mut self, can_evict: impl Fn(u64) -> bool) {
        if self.segments.len() <= WAL_FOOTER_CACHE_LIMIT {
            return;
        }
        let mut cached = self.segments.iter().filter(|q| q.footer.is_some()).count();
        if cached <= WAL_FOOTER_CACHE_LIMIT {
            return;
        }
        // Evict from the back first (deepest backlog segments furthest from upload) so the front
        // window stays hot in RAM.
        for queued in self.segments.iter_mut().rev() {
            if cached <= WAL_FOOTER_CACHE_LIMIT {
                break;
            }
            if queued.footer.is_some()
                && !queued.taken
                && !queued.restamped
                && can_evict(queued.number)
            {
                queued.footer = None;
                cached -= 1;
            }
        }
    }

    /// The bytes of the segments not yet acknowledged: what the uploader's lag counts.
    pub fn bytes(&self) -> u64 {
        self.bytes.min(u128::from(u64::MAX)) as u64
    }

    /// Read-only view of queued closed segments in order (used by local EBS hole-punching;
    /// board 17310).
    pub fn queued_segments(&self) -> &VecDeque<Queued> {
        &self.segments
    }

    /// The cell's commit before the first: the last acknowledged.
    pub fn start(&self) -> Option<u64> {
        self.start
    }

    /// The segments in order, those acknowledged that are held among them.
    pub fn all(&self) -> impl Iterator<Item = &Queued> {
        self.held.iter().chain(&self.segments)
    }

    /// Returns whether the queue holds no un-acknowledged closed segments.
    pub fn is_empty(&self) -> bool {
        self.segments.is_empty() && self.held.is_empty()
    }

    /// Takes the segments not yet taken, in order, `limit` of them at most: up to the first that
    /// `framing` says is being framed, whose framed file is what is uploaded.
    pub fn take(&mut self, framing: impl Fn(u64) -> bool, limit: usize) -> Vec<&Queued> {
        let mut taken = Vec::new();
        for queued in self.segments.iter_mut().filter(|queued| !queued.taken) {
            if taken.len() == limit || framing(queued.number) {
                break;
            }
            queued.taken = true;
            taken.push(&*queued);
        }
        taken
    }

    /// Marks segments in `numbers` untaken again when taking or gathering them fails transiently
    /// before they are handed to the bucket writer (board 15015, review 245).
    pub fn untake(&mut self, numbers: &[u64]) {
        for queued in &mut self.segments {
            if numbers.contains(&queued.number) {
                queued.taken = false;
            }
        }
    }

    /// The numbers of those not yet taken, of the first `limit`, that `framing` says are being
    /// framed, in order.
    pub fn being_framed(&self, limit: usize, framing: impl Fn(u64) -> bool) -> Vec<u64> {
        let untaken = self.segments.iter().filter(|queued| !queued.taken).take(limit);
        untaken.map(|queued| queued.number).filter(|&number| framing(number)).collect()
    }

    /// Whether the queue begins with `numbers`, in that order.
    pub fn begins_with(&self, numbers: &[u64]) -> bool {
        self.segments.len() >= numbers.len()
            && self.segments.iter().zip(numbers).all(|(queued, number)| queued.number == *number)
    }

    /// Longest prefix of `self.segments` up to `max_len` that ends at a complete commit boundary
    /// (not mid-continuation), so that what the bucket acknowledged is let go of even while a later
    /// segment is still being framed (review 256 #1403).
    pub fn complete_prefix(&self, max_len: usize) -> usize {
        let mut len = max_len.min(self.segments.len());
        while len > 0 && self.segments[len - 1].continues {
            len -= 1;
        }
        len
    }

    /// Overrides the bucket `(segment, epoch)` for a queued segment whose bucket number shifted
    /// after an earlier coalesced upload group and marks it `restamped = true` (board 17309).
    pub fn set_shifted(&mut self, number: u64, bucket_segment: u64, bucket_epoch: u64) {
        if let Some(queued) = self.segments.iter_mut().find(|q| q.number == number) {
            queued.bucket_segment = bucket_segment;
            queued.bucket_epoch = bucket_epoch;
            queued.restamped = true;
        }
    }

    /// Segment `number`, the first, is acknowledged: it leaves the queue, which goes on from its
    /// last commit. Returns the segments whose acknowledgements are whole now, which their cell
    /// may let go of: it, and those held before it; none if it goes on with a commit, which it is
    /// held for, until the segment ending that commit is acknowledged: a hand-over's index names the
    /// commit's segments whole or not at all (TASK-338). None if it is not the first.
    pub fn acknowledge(&mut self, number: u64) -> Option<Vec<Queued>> {
        if self.segments.front().is_none_or(|queued| queued.number != number) {
            return None;
        }
        let queued = self.segments.pop_front().unwrap();
        self.bytes = self.bytes.saturating_sub(u128::from(queued.bytes));
        self.start = queued.commit_end.or(self.start);
        let continues = queued.continues;
        self.held.push(queued);
        if continues {
            Some(Vec::new())
        } else {
            Some(std::mem::take(&mut self.held))
        }
    }
}

impl Queued {
    /// Whether the uploader has already taken this queued segment.
    pub fn is_taken(&self) -> bool {
        self.taken
    }

    /// cladefs: the bytes of its data: what it holds but its footer's extents stored on their own
    /// (doc-27: what its density is measured against once acknowledged).
    pub fn data_len(&self) -> u64 {
        self.data_len
    }

    /// Bucket object locations for extents stored on their own in this segment.
    pub fn own_locations(
        &self,
        cell: CellId,
    ) -> Vec<(extent_device::ExtentId, extent_frame::segment::Location)> {
        self.own
            .iter()
            .map(|&(sequence, len)| {
                let extent = extent_device::ExtentId::new(cell.id, sequence);
                let key = extent_frame::segment::extent_key(
                    cell,
                    self.bucket_epoch,
                    self.bucket_segment,
                    extent,
                );
                (extent, extent_frame::segment::Location { key: key.into(), offset: 0, len })
            })
            .collect()
    }

    pub fn new(number: u64, footer: Footer, restamped: bool, bytes: u64) -> Self {
        let last_commit = footer_last(&footer);
        let commit_end = footer.contents.commits.last().copied();
        let continues = footer.contents.continued.is_some();
        let bucket_segment = footer.segment;
        let bucket_epoch = footer.epoch;
        let own = footer.contents.own.clone();
        let own_bytes: u64 = own.iter().map(|(_, len)| len).sum();
        let data_len = bytes.saturating_sub(own_bytes);
        Self {
            number,
            last_commit,
            commit_end,
            continues,
            bucket_segment,
            bucket_epoch,
            own,
            data_len,
            footer: Some(footer),
            restamped,
            bytes,
            taken: false,
        }
    }
}
