// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: since when a cell's commits wait to be uploaded ([`Ages`]).

use std::collections::VecDeque;
use std::time::SystemTime;

/// The most it says of apart. Commits go on for as long as their cell's disk has room, the bucket out
/// of reach, or the disk refusing to record what that acknowledged (board 19947).
const MOST: usize = 1024;

/// When each of a cell's latest commits that are not uploaded was seen first, by its epoch, oldest
/// first: the first is when the oldest commit waiting was (TASK-50.5).
///
/// Of more than [`MOST`], each two next to each other are taken for one, seen as the older was, and
/// waiting until the newer is uploaded: a commit is never said to wait for less long than it does,
/// and the oldest's age is exact until some are uploaded.
#[derive(Default)]
pub(super) struct Ages(VecDeque<(u64, SystemTime)>);

impl Ages {
    /// The cell's latest commit is `epoch`, as of `now`.
    pub(super) fn see(&mut self, epoch: u64, now: SystemTime) {
        if self.0.back().is_some_and(|&(seen, _)| seen >= epoch) {
            return;
        }
        if self.0.len() >= MOST {
            let ages = self.0.make_contiguous();
            self.0 = ages.chunks(2).map(|both| (both[both.len() - 1].0, both[0].1)).collect();
        }
        self.0.push_back((epoch, now));
    }

    /// The commits through `epoch` are uploaded.
    pub(super) fn uploaded_through(&mut self, epoch: u64) {
        while self.0.front().is_some_and(|&(seen, _)| seen <= epoch) {
            self.0.pop_front();
        }
    }

    /// The latest one waiting, if any waits.
    pub(super) fn latest(&self) -> Option<u64> {
        self.0.back().map(|&(epoch, _)| epoch)
    }

    /// When the oldest one waiting was seen first, if any waits.
    pub(super) fn oldest(&self) -> Option<SystemTime> {
        self.0.front().map(|&(_, seen)| seen)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// However many commits wait, no more than [`MOST`] are kept, none is said to wait for less long
    /// than it does, and one that waits is never forgotten.
    #[test]
    fn any_number_of_commits_waiting_have_an_age() {
        const COMMITS: u64 = 20 * MOST as u64;
        let at = |epoch| SystemTime::UNIX_EPOCH + Duration::from_secs(epoch);
        let mut ages = Ages::default();
        for epoch in 1..=COMMITS {
            ages.see(epoch, at(epoch));
            ages.see(epoch, at(epoch + 1));
            assert!(ages.0.len() <= MOST);
            assert_eq!(ages.oldest(), Some(at(1)));
        }
        for epoch in 1..COMMITS {
            ages.uploaded_through(epoch);
            assert!(ages.oldest().is_some_and(|oldest| oldest <= at(epoch + 1)), "{epoch}");
        }
        ages.uploaded_through(COMMITS);
        assert_eq!(ages.oldest(), None);
    }
}
