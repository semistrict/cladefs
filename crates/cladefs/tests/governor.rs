// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Memory governor policy tests: the bounds `[memory]` gives and what it refuses, the ceiling on
//! the governor's allowance, shared DAX cache floor sizing, Linux PSI parsing.

use cladefs::cladefsd::governor::{
    Decision, HostMemory, INTERVAL, MemoryBounds, MemoryGovernorConfig, MemoryPressure,
    MemorySample, PolicyState, REFAULT_THRASH_ENTER, ReclaimMode, allowance, decide, floor_of,
    psi_of, reclaim::HostSwap,
};
use cladefs::slabs::SLAB;

const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;

#[test]
fn default_floor_scales_as_one_eighth_of_limit_and_honors_override() {
    // 27.7 GiB host (ubu1): ~3.46 GiB shared DAX working-set floor, not 443 MiB.
    let ubu1 = 29_742_647_296u64;
    let ubu1_floor = floor_of(ubu1, None).unwrap();
    assert_eq!(ubu1_floor % SLAB, 0);
    assert_eq!(ubu1_floor, (ubu1 / 8) / SLAB * SLAB);
    assert!(ubu1_floor > 3 * GIB, "expected >3 GiB floor on 27.7 GiB host, got {ubu1_floor}");

    assert_eq!(floor_of(64 * GIB, None), Ok(8 * GIB));
    assert_eq!(floor_of(17 * GIB, None), Ok(2 * GIB + 128 * MIB));
    assert_eq!(floor_of(8 * GIB, None), Ok(GIB));
    assert_eq!(floor_of(2 * GIB, None), Ok(256 * MIB));
    assert_eq!(floor_of(GIB, None), Ok(128 * MIB));
    assert_eq!(floor_of(512 * MIB, None), Ok(64 * MIB));
    // Tiny limit clamps up to one slab.
    assert_eq!(floor_of(SLAB, None), Ok(SLAB));
    assert_eq!(floor_of(0, None), Ok(SLAB));

    // Explicit override rounds down to whole slabs (min 1 slab) and rejects malformed text.
    assert_eq!(floor_of(ubu1, Some(&(512 * MIB).to_string())), Ok(512 * MIB));
    assert_eq!(floor_of(ubu1, Some("1")), Ok(SLAB));
    assert!(floor_of(ubu1, Some("4G")).is_err());
}

fn bounds(ceiling: Option<u64>, floor: Option<u64>, total: u64) -> Result<MemoryBounds, String> {
    let cfg = MemoryGovernorConfig { ceiling, floor, ..Default::default() };
    MemoryBounds::of(cfg, total, total)
}

/// What the governor decides of a daemon holding `held` of a host of 64 GiB, `available` of it.
fn decision(bounds: &MemoryBounds, held: u64, available: u64, refaults: u64) -> Decision {
    let sample = MemorySample {
        host: HostMemory { total: 64 * GIB, available },
        host_available: available,
        cgroup_available: None,
        host_psi: Some(MemoryPressure::default()),
        cgroup_psi: None,
        swap: HostSwap::default(),
    };
    decide(held, sample, bounds, refaults, INTERVAL, &mut PolicyState::default())
}

#[test]
fn a_ceiling_only_caps_what_the_host_leaves() {
    let edges = |at: u64| [at.saturating_sub(1), at, at + 1];
    // The floor given, and the default one, an eighth of the host's.
    for (set, floor) in [(Some(SLAB), SLAB), (None, 8 * GIB)] {
        let open = bounds(None, set, 64 * GIB).unwrap();
        assert_eq!((open.ceiling, open.floor), (64 * GIB, floor));
        for ceiling in [SLAB, 64 * MIB, 8 * GIB - SLAB, 8 * GIB, 12 * GIB, 64 * GIB] {
            let capped = bounds(Some(ceiling), set, 64 * GIB).unwrap();
            let floor = floor.min(ceiling);
            assert_eq!(capped, MemoryBounds { ceiling, memory: ceiling, floor, ..open });
            for held in [0, SLAB, ceiling / 2, ceiling] {
                for room in [0, SLAB, floor, ceiling, 48 * GIB].into_iter().flat_map(edges) {
                    let available = (room + open.headroom).saturating_sub(held);
                    let host = HostMemory { total: 64 * GIB, available };
                    for was in [false, true] {
                        let free = allowance(held, host, &open, was);
                        let given = allowance(held, host, &capped, was);
                        let case = format!("{ceiling} {floor} {held} {room} {was}");
                        assert_eq!(given.bytes, free.bytes.min(ceiling), "{case}");
                        // VMs are refused, and cold memory reclaimed, as early as without it.
                        if floor == open.floor {
                            assert_eq!(given.full, free.full, "it hides no full host: {case}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn a_daemon_past_its_ceiling_shrinks_at_once_whatever_the_host_has() {
    let capped = bounds(Some(64 * MIB), Some(8 * MIB), 64 * GIB).unwrap();
    let free = 60 * GIB;
    let past = decision(&capped, 64 * MIB + 1, free, REFAULT_THRASH_ENTER);
    assert_eq!(past.allowance, 64 * MIB);
    assert_eq!(past.mode, ReclaimMode::Mapped { max_shrink_bytes: u64::MAX });
    assert!(!past.full && !past.disk_reclaim_pressured, "the host is short of nothing: {past:?}");
    assert_eq!(decision(&capped, 64 * MIB, free, 0).mode, ReclaimMode::None);
    // The host short: under its ceiling, as any daemon.
    let short = decision(&capped, 48 * MIB, capped.headroom - 16 * MIB, 0);
    assert_eq!((short.allowance, short.mode), (32 * MIB, ReclaimMode::IdleOnly));
}

#[test]
fn bounds_that_contradict_are_refused() {
    for ceiling in [0, 1, SLAB - 1, SLAB + 1, u64::MAX] {
        assert!(bounds(Some(ceiling), None, 64 * GIB).is_err(), "a ceiling of {ceiling} bytes");
    }
    assert!(bounds(Some(64 * MIB), Some(65 * MIB), 64 * GIB).is_err(), "a floor over the ceiling");
    assert!(bounds(Some(64 * MIB), Some(64 * MIB), 64 * GIB).is_ok());
    // The daemon's cgroups let it have less than its ceiling: the floor is within that.
    let limited = |floor, limit| {
        let cfg = MemoryGovernorConfig { ceiling: Some(4 * GIB), floor, ..Default::default() };
        MemoryBounds::of(cfg, 64 * GIB, limit)
    };
    assert!(limited(Some(GIB + SLAB), GIB).is_err(), "a floor over the cgroup's limit");
    assert_eq!(limited(Some(GIB), GIB + SLAB - 1).unwrap().memory, GIB, "whole slabs");
    assert_eq!(limited(None, GIB).unwrap().floor, GIB / 8);
    assert!(limited(None, SLAB - 1).is_err(), "not a slab for the floor");
    // A ceiling past the host's memory is the host's.
    assert_eq!(bounds(Some(64 * GIB), None, 16 * GIB), bounds(None, None, 16 * GIB));
}

#[test]
fn psi_parser_handles_valid_and_malformed_inputs() {
    let sample = "some avg10=12.34 avg60=5.67 avg300=0.50 total=987654\n\
                  full avg10=1.05 avg60=0.00 avg300=0.00 total=12345\n";
    assert_eq!(
        psi_of(sample),
        Some(MemoryPressure {
            some_avg10_bps: 1234,
            full_avg10_bps: 105,
            some_total_us: 987_654,
            full_total_us: 12_345,
        })
    );
    // Edge percentages: 0, 100.00, single fractional digit, integer without dot, missing full.
    let edge = "some avg10=100.00 avg60=0.00 avg300=0.00 total=0\n";
    assert_eq!(
        psi_of(edge),
        Some(MemoryPressure {
            some_avg10_bps: 10_000,
            full_avg10_bps: 0,
            some_total_us: 0,
            full_total_us: 0,
        })
    );
    let one_digit = "some avg10=0.5 avg60=0 total=42\nfull avg10=2 avg60=0 total=7\n";
    assert_eq!(
        psi_of(one_digit),
        Some(MemoryPressure {
            some_avg10_bps: 50,
            full_avg10_bps: 200,
            some_total_us: 42,
            full_total_us: 7,
        })
    );
    // Reject out-of-range, negative, non-numeric, or missing required fields.
    for bad in [
        "",
        "full avg10=1.00 total=10\n",
        "some avg10=100.01 total=10\n",
        "some avg10=-1.00 total=10\n",
        "some avg10=NaN total=10\n",
        "some avg10=1.00\n",
        "some avg10=999999999999999999999 total=10\n",
    ] {
        assert_eq!(psi_of(bad), None, "expected None for {bad:?}");
    }
}
