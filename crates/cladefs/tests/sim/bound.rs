// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! How long a simulation gives work of cladefs's to finish: in time of the work's own, what
//! BUGGIFY held meanwhile left out.
//!
//! BUGGIFY holds a bucket's write up to `ZOMBIE_HOLD`, a head's read 2 s, a replicator's step half
//! a second, each as often as the seed says. A fixed bound shorter than the holds a path crosses
//! fails on the rare seed that draws them all, and one made of a count of them goes stale with the
//! next write put on the path, or is so long that it hides work that is slow by itself (boards
//! 17463, 17594, 19252, 19609, 19671, 19724, 19725). So [`Bound`]'s clock stops while anything is
//! held (`buggify::held`), and says how long that was when it is passed.

use std::fmt;
use std::time::Duration;

/// `most` of the simulation's time from [`Bound::new`] on, what BUGGIFY held since left out.
/// Displayed, and debugged, as how much of it went by.
pub struct Bound {
    most: Duration,
    started: madsim::time::Instant,
    held_before: Duration,
}

impl Bound {
    pub fn new(most: Duration) -> Self {
        let started = madsim::time::Instant::now();
        Self { most, started, held_before: bucket_cell::buggify::held() }
    }

    fn held(&self) -> Duration {
        bucket_cell::buggify::held().saturating_sub(self.held_before)
    }

    fn left(&self) -> Duration {
        (self.most + self.held()).saturating_sub(self.started.elapsed())
    }

    /// Whether it went by: what a loop polling for something asks each time around.
    pub fn passed(&self) -> bool {
        self.left().is_zero()
    }
}

impl fmt::Display for Bound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (waited, held) = (self.started.elapsed(), self.held());
        write!(f, "bound of {:?}: waited {waited:?}, BUGGIFY held {held:?} of it", self.most)
    }
}

impl fmt::Debug for Bound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// What `work` came to, or the [`Bound`] of `most` it passed.
pub async fn within<T>(most: Duration, work: impl Future<Output = T>) -> Result<T, Bound> {
    let bound = Bound::new(most);
    let mut work = std::pin::pin!(work);
    loop {
        // What is left stands still while something is held: asked again after it, in steps no
        // shorter than this.
        let step = bound.left().max(Duration::from_millis(10));
        let Ok(done) = madsim::time::timeout(step, &mut work).await else {
            if bound.passed() {
                return Err(bound);
            }
            continue;
        };
        return Ok(done);
    }
}
