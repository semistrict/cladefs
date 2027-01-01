// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Negative protocol-rule search harness for the unified MadSim simulator.
//!
//! Verifies that disabling a protocol safety rule in `bucket_cell::Rules` causes the unified
//! simulator to fail (catching the broken invariant), including `wal_follows` migrated from the
//! retired `crates/local_cell/src/sim/` harness.

use super::executor::{ExecCtx, run_schedule_with_rules};
use super::observer::Outcome;
use super::ops::Op;
use super::seed_gen::SeedProfile;
use cladefs_core::ExtentId;
use fuzz_engine::StateTrace;
use std::sync::{Arc, Mutex};

// Keep the exact read across an unwind in the manager task. Later steps and the final
// recovery sweep must never stand in for the first read after A takes the cell back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Read {
    #[default]
    Missing,
    Checking(ExtentId),
    Verified(ExtentId),
}

#[derive(Default)]
pub(super) struct WalFollows {
    read: Arc<Mutex<Read>>,
    freed: Option<ExtentId>,
    read_on_b: bool,
    finished: bool,
}

impl WalFollows {
    pub(super) async fn step(&mut self, ctx: &mut ExecCtx, op: Op) {
        if self.finished {
            ctx.step(op).await;
            return;
        }
        let read = matches!(op, Op::GuestReadVerify { .. });
        if read && self.read_on_b {
            self.finished = true;
            if let (Some(ext), Some(cell)) = (self.freed, ctx.model.cells.first())
                && cell.owner == 1
                && ctx.fault_free(1)
                && cell.must_read_extents(true).contains_key(&ext)
            {
                *self.read.lock().unwrap() = Read::Checking(ext);
                let outcome = ctx.step(op).await;
                *self.read.lock().unwrap() =
                    if outcome == Outcome::Done { Read::Verified(ext) } else { Read::Missing };
                return;
            }
        }
        let outcome = ctx.step(op).await;
        if !matches!(outcome, Outcome::Done | Outcome::Committed { .. }) {
            self.finished = true;
        } else if matches!(op, Op::GuestFreeCommit { .. }) {
            self.freed = ctx.model.cells[0].ordered_freed.keys().next().copied();
        } else if read {
            self.read_on_b = ctx.model.cells[0].owner == 2 && ctx.fault_free(2);
            self.finished = !self.read_on_b;
        }
    }
}

/// Searches up to `max_seeds` deterministic seeds of `profile` with `rules` enabled and asserts
/// that at least one seed panics (proving the unified simulator catches the violation when that
/// protocol rule is turned off).
pub fn assert_rule_needed(
    rule_name: &str,
    profile: SeedProfile,
    rules: bucket_cell::Rules,
    first_seed: u64,
    max_seeds: u64,
) {
    let wal_follows = rule_name == "wal_follows" && profile == SeedProfile::WalFollows;
    let run = |schedule: &_, rules| {
        let witness = wal_follows.then(WalFollows::default);
        let read = witness.as_ref().map(|w| w.read.clone());
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut trace = StateTrace::default();
            let _ = run_schedule_with_rules(schedule, rules, &mut trace, witness);
        }));
        // Always restore Rules::ALL even on unwind.
        bucket_cell::set_rules(bucket_cell::Rules::ALL);
        (outcome, read.map(|r| *r.lock().unwrap()))
    };
    for offset in 0..max_seeds {
        let seed = first_seed + offset;
        let schedule = profile.generate(seed);
        let (Err(failure), mutant) = run(&schedule, rules) else {
            continue;
        };
        // The standing wal_follows search has a specific witness. A setup or unrelated
        // protocol panic must fail this test, even if the intact run would have passed.
        let expected = if wal_follows {
            let Some(Read::Checking(ext)) = mutant else {
                std::panic::resume_unwind(failure);
            };
            let lost =
                format!("LOST DURABLE EXTENT on cell {} extent {ext:?}: Errno(ENOENT)", ext.cell);
            if failure.downcast_ref::<String>() != Some(&lost) {
                std::panic::resume_unwind(failure);
            }
            Some(Read::Verified(ext))
        } else {
            None
        };
        let (control, read) = run(&schedule, bucket_cell::Rules::ALL);
        assert!(
            control.is_ok(),
            "seed {seed} of {profile:?} fails with every rule on: it says nothing of `{rule_name}`"
        );
        assert_eq!(read, expected, "seed {seed} did not verify the same extent with all rules on");
        eprintln!("caught {rule_name} disabled with {profile:?} seed {seed}, intact replay passed");
        return;
    }
    panic!(
        "negative rule search failed: disabling `{rule_name}` was NOT caught across {max_seeds} \
         seeds of {profile:?} (seeds {first_seed}..{})",
        first_seed + max_seeds
    );
}
