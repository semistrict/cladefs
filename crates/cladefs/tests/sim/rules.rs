// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Negative protocol-rule search harness for the unified MadSim simulator.
//!
//! Verifies that disabling a protocol safety rule in `bucket_cell::Rules` causes the unified
//! simulator to fail (catching the broken invariant).

use super::executor::run_schedule_with_rules;
use super::seed_gen::SeedProfile;
use fuzz_engine::StateTrace;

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
    let run = |schedule: &_, rules| {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut trace = StateTrace::default();
            let _ = run_schedule_with_rules(schedule, rules, &mut trace);
        }));
        // Always restore Rules::ALL even on unwind.
        bucket_cell::set_rules(bucket_cell::Rules::ALL);
        outcome
    };
    for offset in 0..max_seeds {
        let seed = first_seed + offset;
        let schedule = profile.generate(seed);
        if run(&schedule, rules).is_ok() {
            continue;
        }
        assert!(
            run(&schedule, bucket_cell::Rules::ALL).is_ok(),
            "seed {seed} of {profile:?} fails with every rule on: it says nothing of `{rule_name}`"
        );
        eprintln!("caught {rule_name} disabled with {profile:?} seed {seed}, intact replay passed");
        return;
    }
    panic!(
        "negative rule search failed: disabling `{rule_name}` was NOT caught across {max_seeds} \
         seeds of {profile:?} (seeds {first_seed}..{})",
        first_seed + max_seeds
    );
}
