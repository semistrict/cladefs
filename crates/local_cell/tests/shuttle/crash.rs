// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The crash tests' closing rounds (tests/crash/), with the cell's threads (TASK-79.79): in a directory
//! whose cell frames the segments its commits close on threads of its own, as on the host, while the
//! workload goes on, so that the file system fails where their I/O and the workload's interleave, which
//! a serial directory never sees. Each round runs under Shuttle, on a random schedule seeded by the
//! round, as its workload is: so that it is a function of its seed still, which each round, run twice
//! at once, shows by leaving the same directories, and a round that failed fails again.
//!
//! So a failing round is replayed by its number, which its failure names, not by the schedule
//! Shuttle prints: [`same`] compares a round's two runs once both are done, outside any of
//! Shuttle's executions, and of its failure Shuttle's panic hook prints the schedule of the last
//! execution on the test's thread, which replaying would pass.

#[path = "../crash/rounds.rs"]
mod rounds;

use super::config;
use local_cell::{MemDir, Rules, set_rules};
use rounds::{Kept, ROUNDS, closing, same, twice};
use shuttle::Runner;
use shuttle::future::block_on;
use shuttle::scheduler::RandomScheduler;
use std::sync::{Arc, Mutex};

/// Round `round` of `run`, in a directory whose cell does I/O on threads of its own, under
/// Shuttle, on a random schedule seeded by the round: what it returned.
fn concurrently<T: Send + 'static>(round: u64, run: fn(u64, MemDir) -> T) -> T {
    // std's: the result leaves the run in it.
    let returned = Arc::new(Mutex::new(None));
    let theirs = returned.clone();
    let scheduler = RandomScheduler::new_from_seed(round, 1);
    Runner::new(scheduler, config()).run(move || {
        *theirs.lock().unwrap() = Some(run(round, MemDir::new()));
    });
    returned.lock().unwrap().take().expect("the round ran")
}

#[test]
fn a_cell_closed_opens_as_of_its_last_commit_concurrently() {
    set_rules(Rules::ALL);
    let (mut whole, mut elsewhere) = (0, 0);
    for round in 0..ROUNDS {
        let ((first, failed_elsewhere), (second, _)) =
            futures::executor::block_on(twice(async || {
                concurrently(round, |round, dir| {
                    let kept = if round % 2 == 0 { Kept::Persistent } else { Kept::Ephemeral };
                    let closed = block_on(closing(round, dir.clone(), kept));
                    (closed, dir.failed_elsewhere())
                })
            }));
        assert_eq!(first.whole, second.whole, "round {round}");
        same(round, &first.left, &second.left);
        whole += first.whole as u64;
        elsewhere += failed_elsewhere as u64;
    }
    assert!((ROUNDS / 3..ROUNDS * 9 / 10).contains(&whole), "{whole} rounds closed whole");
    // The disks failed the cells' own threads, framing, as well as the workloads.
    assert!(elsewhere > ROUNDS / 30, "{elsewhere} disks failed the cells' threads");
}
