// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fault probabilities for MadSim's bucket.

use bucket_cell::faults::Odds;
pub use cladefs_model::config::*;
use std::time::Duration;

pub const fn odds(level: BucketFaultLevel) -> Odds {
    match level {
        BucketFaultLevel::Healthy => Odds::NONE,
        BucketFaultLevel::Light => Odds {
            fail_before: 0.03,
            fail_after: 0.02,
            out_of_reach: 0.0,
            out_for: Duration::from_millis(100),
        },
        BucketFaultLevel::Medium => Odds {
            fail_before: 0.05,
            fail_after: 0.05,
            out_of_reach: 0.01,
            out_for: Duration::from_millis(300),
        },
        BucketFaultLevel::Heavy => Odds {
            fail_before: 0.10,
            fail_after: 0.10,
            out_of_reach: 0.03,
            out_for: Duration::from_millis(500),
        },
        BucketFaultLevel::BlackHole => Odds { fail_before: 1.0, ..Odds::NONE },
    }
}
