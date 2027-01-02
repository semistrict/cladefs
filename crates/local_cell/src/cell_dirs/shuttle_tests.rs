// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the life of a cell directory, its removal against the next making at the same path, under
//! Shuttle, whose scheduler chooses every interleaving of their threads at each look at what the
//! directory is. `bazel test //crates/local_cell:local_cell_shuttle_lib_test`.

use super::*;
use bucket_cell::layout::test_cell;
use shuttle::scheduler::{PctScheduler, RandomScheduler, Scheduler};
use shuttle::thread;
use std::collections::BTreeSet;

/// The schedules the test runs, randomly and by PCT; `SHUTTLE_SOAK` multiplies them.
fn runs() -> usize {
    let soak: usize = std::env::var("SHUTTLE_SOAK").map_or(1, |soak| soak.parse().unwrap());
    200 * soak
}

fn explore(scheduler: impl Scheduler + 'static, schedule: impl Fn() + Send + Sync + 'static) {
    let mut config = shuttle::Config::new();
    config.stack_size = 4 << 20;
    shuttle::Runner::new(scheduler, config).run(schedule);
}

/// The head of the cell that the maker `holder` makes.
fn head(holder: u64) -> UnmadeHead {
    UnmadeHead::OwnedBy { holder }
}

/// The makers that a cell directory has in turn: each but the last gives up.
const MAKERS: u64 = 3;

/// One schedule: makers make a cell at one path in turn, each as soon as it may, all but the last
/// giving up, while two sweeps remove what is being removed there, and one more clears the path
/// whatever is there. Each maker begins once the head of the one before is ended and its files are
/// gone, and no sweep ever takes what it made; no head is ended but that of a maker that gave up.
fn makers_and_sweeps() {
    let disk = Arc::new(tempfile::tempdir().unwrap());
    let host = Host::without_flusher();
    let path = disk.path().join("cell");
    let ended = Arc::new(Mutex::new(BTreeSet::new()));
    let refused = |err: io::Error, errnos: &[i32]| {
        assert!(err.raw_os_error().is_some_and(|errno| errnos.contains(&errno)), "{err}");
    };

    let sweep = |_| {
        let (host, path, ended) = (host.clone(), path.clone(), ended.clone());
        thread::spawn(move || {
            while host.whole_cell_at(&path).is_err() {
                for path in host.removals() {
                    if let Some(CellDir { stage: Stage::Removing { owes: Some(owed) }, .. }) =
                        host.cell_dir(&path)
                    {
                        let UnmadeHead::OwnedBy { holder } = owed else { panic!("{owed:?}") };
                        ended.lock().unwrap().insert(holder);
                        host.head_ended(&path, owed);
                    }
                    // Another sweep has it, or a maker by now.
                    if let Err(err) = clear(&host, &path) {
                        refused(err, &[libc::EAGAIN, libc::EBUSY]);
                    }
                }
                thread::yield_now();
            }
        })
    };
    let mut threads: Vec<_> = (0..2).map(sweep).collect();
    threads.push({
        let (host, path) = (host.clone(), path.clone());
        thread::spawn(move || {
            if let Err(err) = clear(&host, &path) {
                refused(err, &[libc::EAGAIN, libc::EBUSY]);
            }
        })
    });

    for holder in 1..=MAKERS {
        let description =
            Description { cell: test_cell(holder), block_size: 4096, capacity: 1 << 20 };
        let making = loop {
            match MakingDir::begin(&host, &path, description.into()) {
                Ok(making) => break making,
                Err(err) => refused(err, &[libc::EEXIST]),
            }
            thread::yield_now();
        };
        assert_eq!(
            *ended.lock().unwrap(),
            (1..holder).collect::<BTreeSet<_>>(),
            "maker {holder}'s turn"
        );
        making.owns(head(holder));
        making.fill(|_| Ok(())).unwrap();
        thread::yield_now();
        assert!(path.join("segments").is_dir(), "maker {holder}'s directory went");
        assert_eq!(host.whole_cell_at(&path).unwrap_err().downcast_ref(), Some(&Unmade));
        if holder == MAKERS {
            making.made();
        }
    }
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(host.whole_cell_at(&path).unwrap().cell, test_cell(MAKERS));
    assert!(path.join("segments").is_dir());
    assert_eq!(*ended.lock().unwrap(), (1..MAKERS).collect::<BTreeSet<_>>());
}

#[test]
fn a_removal_never_takes_the_next_making() {
    explore(RandomScheduler::new(runs()), makers_and_sweeps);
    explore(PctScheduler::new(3, runs()), makers_and_sweeps);
}
