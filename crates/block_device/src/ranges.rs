// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Sets of numbers as lists of ranges: sorted, none empty, none meeting the next. A change touches
//! the ranges it meets, found by binary search, and moves those after it, however long the list:
//! a guest that trims a fragmented disk discards a million ranges one by one (board 19760).

use std::ops::{Deref, Range};

/// `ranges`, in any order, sorted and joined where they meet.
pub(crate) fn merged(mut ranges: Vec<Range<u64>>) -> Vec<Range<u64>> {
    ranges.retain(|range| !range.is_empty());
    ranges.sort_unstable_by_key(|range| range.start);
    ranges.dedup_by(|next, last| {
        let meets = next.start <= last.end;
        if meets {
            last.end = last.end.max(next.end);
        }
        meets
    });
    ranges
}

/// The positions in `ranges` of those `met` meets, or lies next to.
fn meeting(ranges: &[Range<u64>], met: &Range<u64>) -> Range<usize> {
    let from = ranges.partition_point(|range| range.end < met.start);
    from..from + ranges[from..].partition_point(|range| range.start <= met.end)
}

/// `added` and the ranges it meets, `met`, as one.
fn joined(met: &[Range<u64>], added: &Range<u64>) -> Range<u64> {
    let start = met.first().map_or(added.start, |first| first.start.min(added.start));
    start..met.last().map_or(added.end, |last| last.end.max(added.end))
}

/// Adds `added` to `ranges`.
pub fn add_range(ranges: &mut Vec<Range<u64>>, added: Range<u64>) {
    if added.is_empty() {
        return;
    }
    let at = meeting(ranges, &added);
    if at.is_empty() {
        return ranges.insert(at.start, added);
    }
    ranges[at.start] = joined(&ranges[at.clone()], &added);
    ranges.drain(at.start + 1..at.end);
}

/// Adds all of `added`, in any order, to `ranges`, moving those after them once.
pub(crate) fn add_ranges(ranges: &mut Vec<Range<u64>>, added: Vec<Range<u64>>) {
    let mut added = merged(added);
    let [first, .., last] = &added[..] else {
        return added.into_iter().for_each(|one| add_range(ranges, one));
    };
    let at = meeting(ranges, &(first.start..last.end));
    added.extend_from_slice(&ranges[at.clone()]);
    ranges.splice(at, merged(added));
}

/// Takes `taken` out of `ranges`, splitting those it cuts through.
pub fn sub_range(ranges: &mut Vec<Range<u64>>, taken: Range<u64>) {
    if taken.is_empty() {
        return;
    }
    let from = ranges.partition_point(|range| range.end <= taken.start);
    let to = from + ranges[from..].partition_point(|range| range.start < taken.end);
    if from == to {
        return;
    }
    let left = [ranges[from].start..taken.start, taken.end..ranges[to - 1].end];
    ranges.splice(from..to, left.into_iter().filter(|range| !range.is_empty()));
}

/// Sorted, disjoint ranges, at most `max` of them: what holds the ranges a guest or a client names,
/// one by one, for as long as it likes, so that it can't take the daemon's memory with them. Adding
/// is the only way in, and refuses one range too many.
#[derive(Debug)]
pub struct BoundedRanges {
    ranges: Vec<Range<u64>>,
    max: usize,
}

/// [`BoundedRanges`] hold as many ranges as they may, and the one refused met none of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Full;

/// A range added to [`BoundedRanges`], to take it back.
#[derive(Debug)]
#[must_use = "what takes the range back, if what it was added for fails"]
pub struct Added {
    joined: Range<u64>,
    /// What `joined` took the place of.
    replaced: Vec<Range<u64>>,
}

impl BoundedRanges {
    pub fn new(max: usize) -> Self {
        Self { ranges: Vec::new(), max }
    }

    /// Adds `added`, joined with those it meets; refused, and nothing changed, if it meets none and
    /// there are `max` already.
    pub fn add(&mut self, added: Range<u64>) -> Result<Added, Full> {
        if added.is_empty() {
            return Ok(Added { joined: added, replaced: Vec::new() });
        }
        let at = meeting(&self.ranges, &added);
        if at.is_empty() && self.ranges.len() >= self.max {
            return Err(Full);
        }
        let joined = joined(&self.ranges[at.clone()], &added);
        let replaced = self.ranges.splice(at, [joined.clone()]).collect();
        Ok(Added { joined, replaced })
    }

    /// Takes back the last range added: the ranges are those before it.
    pub fn undo(&mut self, last: Added) {
        if last.joined.is_empty() {
            return;
        }
        let at = self.ranges.partition_point(|range| range.start < last.joined.start);
        assert_eq!(self.ranges.get(at), Some(&last.joined), "undone, and not the last added");
        self.ranges.splice(at..at + 1, last.replaced);
    }

    /// Takes all the ranges, leaving none.
    pub fn take(&mut self) -> Vec<Range<u64>> {
        std::mem::take(&mut self.ranges)
    }

    /// Lets go of all the ranges, and of their memory.
    pub fn clear(&mut self) {
        drop(self.take());
    }
}

impl Deref for BoundedRanges {
    type Target = [Range<u64>];

    fn deref(&self) -> &Self::Target {
        &self.ranges
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// The numbers the ranges of a test are drawn from: few, so that they meet, and u64's last.
    const NUMBERS: u64 = 24;

    #[derive(Clone, Debug)]
    enum Op {
        Add(Range<u64>),
        AddAll(Vec<Range<u64>>),
        Sub(Range<u64>),
    }

    fn range() -> impl Strategy<Value = Range<u64>> {
        // Some of no numbers, their end before their start among them.
        (0..=NUMBERS, 0..=NUMBERS).prop_map(|(start, end)| start..end)
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            range().prop_map(Op::Add),
            prop::collection::vec(range(), 0..6).prop_map(Op::AddAll),
            range().prop_map(Op::Sub),
        ]
    }

    /// What trimming a fragmented disk adds: with a copy of the list for each, it takes hours.
    #[test]
    fn a_million_ranges_are_added_and_taken_in_no_time() {
        let mut ranges = Vec::new();
        for at in 0..1 << 20 {
            add_range(&mut ranges, 2 * at..2 * at + 1);
        }
        assert_eq!(ranges.len(), 1 << 20);
        for at in (0..1 << 20).rev() {
            sub_range(&mut ranges, 2 * at..2 * at + 1);
        }
        assert!(ranges.is_empty());
    }

    proptest! {
        /// Bounded ranges are those `add_range` makes, but for the ones refused: only past the most
        /// they hold, and changing nothing. Undone, an addition leaves what was before.
        #[test]
        fn bounded_ranges_hold_no_more_than_they_may(
            adds in prop::collection::vec((range(), any::<bool>()), 1..40),
            base in prop_oneof![Just(0), Just(u64::MAX - NUMBERS)],
            max in 0..6usize,
        ) {
            let mut bounded = BoundedRanges::new(max);
            for (range, undone) in adds {
                let range = range.start + base..range.end + base;
                let before = bounded.to_vec();
                let mut after = before.clone();
                add_range(&mut after, range.clone());
                match bounded.add(range) {
                    Ok(added) => {
                        prop_assert_eq!(&bounded[..], &after[..]);
                        prop_assert!(bounded.len() <= max);
                        if undone {
                            bounded.undo(added);
                            prop_assert_eq!(&bounded[..], &before[..]);
                        }
                    }
                    Err(Full) => {
                        prop_assert_eq!(after.len(), max + 1);
                        prop_assert_eq!(&bounded[..], &before[..]);
                    }
                }
            }
        }

        /// After each change the ranges hold what a set of numbers does, sorted and apart, at the
        /// start of u64 and at its end.
        #[test]
        fn ranges_are_the_set_of_their_numbers(
            ops in prop::collection::vec(op(), 1..40),
            base in prop_oneof![Just(0), Just(u64::MAX - NUMBERS)],
        ) {
            let up = |range: &Range<u64>| range.start + base..range.end + base;
            let mut ranges = Vec::new();
            let mut set = [false; NUMBERS as usize];
            for op in ops {
                let (changed, held) = match op {
                    Op::Add(range) => {
                        add_range(&mut ranges, up(&range));
                        (vec![range], true)
                    }
                    Op::AddAll(all) => {
                        add_ranges(&mut ranges, all.iter().map(up).collect());
                        (all, true)
                    }
                    Op::Sub(range) => {
                        sub_range(&mut ranges, up(&range));
                        (vec![range], false)
                    }
                };
                changed.into_iter().flatten().for_each(|number| set[number as usize] = held);
                prop_assert!(ranges.iter().all(|range| !range.is_empty()), "{ranges:?}");
                prop_assert!(ranges.windows(2).all(|two| two[0].end < two[1].start), "{ranges:?}");
                for (held, number) in set.into_iter().zip(base..) {
                    prop_assert_eq!(ranges.iter().any(|range| range.contains(&number)), held);
                }
            }
        }
    }
}
