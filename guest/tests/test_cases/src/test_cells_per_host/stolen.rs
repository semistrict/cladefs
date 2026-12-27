// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What the machine under a test's host took of the CPU time that the host asked for, watched all
//! through a case, so that one that fails says whether its host was starved meanwhile.
//!
//! A host that is a VM shares its machine's CPUs with others. Denied them, its VMs hang together,
//! their guests' watchdogs report soft lockups, and it looks like a bug of cladefs's: twice on
//! 2026-12-27, 59 VMs of a host that had memory to spare and 4% of its CPU time (board 20514).

use anyhow::{Context as _, ensure};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a look at the counts is of.
const LOOK: Duration = Duration::from_secs(5);
/// The share of what a host asked for that was taken, past which it is starved: half.
const STARVED: f64 = 0.5;
/// The CPUs' worth of time taken, past which a share says anything: an idle host asks for little.
const TAKEN: f64 = 1.0;

/// The ticks of all CPUs since boot, by what became of them.
#[derive(Clone, Copy)]
pub(super) struct Ticks {
    pub user: u64,
    pub system: u64,
    /// Wanted, and given to others.
    pub stolen: u64,
}

impl Ticks {
    pub(super) fn now() -> anyhow::Result<Self> {
        let stat = std::fs::read_to_string("/proc/stat").context("reading /proc/stat")?;
        // cpu user nice system idle iowait irq softirq steal: a guest's time is in user's.
        let cpu: Vec<u64> = (stat.lines().next().unwrap_or_default().split_whitespace().skip(1))
            .map(|ticks| ticks.parse().context("/proc/stat's ticks"))
            .collect::<anyhow::Result<_>>()?;
        ensure!(cpu.len() >= 8, "/proc/stat's first line has {} counts", cpu.len());
        Ok(Self { user: cpu[0] + cpu[1], system: cpu[2] + cpu[5] + cpu[6], stolen: cpu[7] })
    }

    /// Of the time asked for since `before`, the share taken, if more than [`TAKEN`] CPUs' over
    /// `seconds`.
    fn share_taken(&self, before: &Self, seconds: f64) -> Option<f64> {
        let stolen = self.stolen.saturating_sub(before.stolen) as f64;
        let had = (self.user + self.system).saturating_sub(before.user + before.system) as f64;
        // SAFETY: A plain system call.
        let second = unsafe { nix::libc::sysconf(nix::libc::_SC_CLK_TCK) } as f64;
        (stolen > TAKEN * second * seconds).then(|| stolen / (stolen + had))
    }
}

#[derive(Default)]
struct Seen {
    starved_secs: f64,
    worst: f64,
}

/// The watch: it ends with the process.
pub(super) struct Watch(Arc<Mutex<Seen>>);

impl Watch {
    pub(super) fn start() -> anyhow::Result<Self> {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let (mut before, mut at) = (Ticks::now()?, Instant::now());
        let watched = Arc::clone(&seen);
        let watch = move || loop {
            std::thread::sleep(LOOK);
            let now = Ticks::now().expect("/proc/stat was read before");
            // A starved host's sleep is longer than asked for.
            let seconds = at.elapsed().as_secs_f64();
            at = Instant::now();
            if let Some(share) = now.share_taken(&before, seconds).filter(|share| *share > STARVED)
            {
                let mut seen = watched.lock().unwrap();
                seen.starved_secs += seconds;
                seen.worst = seen.worst.max(share);
            }
            before = now;
        };
        std::thread::Builder::new().name("stolen".into()).spawn(watch).context("a thread")?;
        Ok(Self(seen))
    }

    /// For how long the host was starved, and how badly at worst, if it was for longer than a look.
    pub(super) fn starved(&self) -> Option<String> {
        let seen = self.0.lock().unwrap();
        (seen.starved_secs > 2.0 * LOOK.as_secs_f64()).then(|| {
            format!(
                "starved: for {:.0} s in all, the machine under this host gave others more than half \
                 of the CPU time it asked for, {:.0}% at worst: see to that before looking for a bug",
                seen.starved_secs,
                seen.worst * 100.0
            )
        })
    }
}
