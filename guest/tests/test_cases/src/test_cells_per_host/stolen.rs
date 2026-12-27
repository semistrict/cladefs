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
use std::time::Duration;

/// How often the counts are looked at, if the watch isn't denied the CPU itself.
const LOOK: Duration = Duration::from_secs(5);
/// The share of what a host asked for that was taken, past which it is starved: half.
const STARVED: f64 = 0.5;
/// The CPUs' worth of time taken, past which a share says anything: an idle host asks for little.
const TAKEN: f64 = 1.0;
/// How long a host is to be starved for, in seconds, before that may be what a case failed of.
const LONG: f64 = 10.0;

/// The ticks of all CPUs since boot, by what became of them.
#[derive(Clone, Copy)]
pub(super) struct Ticks {
    pub user: u64,
    pub system: u64,
    /// Wanted, and given to others.
    pub stolen: u64,
    /// All of them, idle ones too: what time has passed, by the counts' own clock.
    all: u64,
}

impl Ticks {
    pub(super) fn now() -> anyhow::Result<Self> {
        let stat = std::fs::read_to_string("/proc/stat").context("reading /proc/stat")?;
        // cpu user nice system idle iowait irq softirq steal: a guest's time is in user's.
        let cpu: Vec<u64> = (stat.lines().next().unwrap_or_default().split_whitespace().skip(1))
            .map(|ticks| ticks.parse().context("/proc/stat's ticks"))
            .collect::<anyhow::Result<_>>()?;
        ensure!(cpu.len() >= 8, "/proc/stat's first line has {} counts", cpu.len());
        Ok(Self {
            user: cpu[0] + cpu[1],
            system: cpu[2] + cpu[5] + cpu[6],
            stolen: cpu[7],
            all: cpu[..8].iter().sum(),
        })
    }

    /// The ticks since `before`; none if a count went back, as the kernel's may.
    fn since(&self, before: &Self) -> Option<Self> {
        Some(Self {
            user: self.user.checked_sub(before.user)?,
            system: self.system.checked_sub(before.system)?,
            stolen: self.stolen.checked_sub(before.stolen)?,
            all: self.all.checked_sub(before.all)?,
        })
    }
}

/// What was seen up to the last look.
struct Seen {
    last: Ticks,
    starved_secs: f64,
    worst: f64,
}

impl Seen {
    fn look(&mut self) -> anyhow::Result<()> {
        let now = Ticks::now()?;
        let passed = now.since(&self.last);
        self.last = now;
        let Some(passed) = passed else { return Ok(()) };
        // SAFETY: Plain system calls.
        let (second, cpus) = unsafe {
            (
                nix::libc::sysconf(nix::libc::_SC_CLK_TCK) as f64,
                nix::libc::sysconf(nix::libc::_SC_NPROCESSORS_ONLN) as f64,
            )
        };
        let seconds = passed.all as f64 / cpus / second;
        let (stolen, had) = (passed.stolen as f64, (passed.user + passed.system) as f64);
        let share = stolen / (stolen + had);
        if stolen > TAKEN * second * seconds && share > STARVED {
            self.starved_secs += seconds;
            self.worst = self.worst.max(share);
        }
        Ok(())
    }
}

/// The watch, whose thread ends with the process. It only ever adds to what a failed case says: one
/// that can't be kept is said on the log, and fails nothing.
pub(super) struct Watch(Option<Arc<Mutex<Seen>>>);

impl Watch {
    pub(super) fn start() -> Self {
        let started = || -> anyhow::Result<_> {
            let last = Ticks::now()?;
            let seen = Arc::new(Mutex::new(Seen { last, starved_secs: 0.0, worst: 0.0 }));
            let watched = Arc::clone(&seen);
            let watch = move || {
                loop {
                    std::thread::sleep(LOOK);
                    if let Err(err) = watched.lock().unwrap().look() {
                        eprintln!("cells-per-host: the host's stolen CPU time: {err:#}");
                    }
                }
            };
            std::thread::Builder::new().name("stolen".into()).spawn(watch)?;
            Ok(seen)
        };
        Self(match started() {
            Ok(seen) => Some(seen),
            Err(err) => {
                eprintln!("cells-per-host: the host's stolen CPU time isn't watched: {err:#}");
                None
            }
        })
    }

    /// For how long the host was starved up to now, and how badly at worst, if for [`LONG`].
    pub(super) fn starved(&self) -> Option<String> {
        let mut seen = self.0.as_ref()?.lock().unwrap();
        // The thread may have been denied the CPU since long before the case failed.
        if let Err(err) = seen.look() {
            eprintln!("cells-per-host: the host's stolen CPU time: {err:#}");
        }
        (seen.starved_secs > LONG).then(|| {
            format!(
                "starved: for {:.0} s in all, the machine under this host gave others more than half \
                 of the CPU time it asked for, {:.0}% at worst: see to that before looking for a bug",
                seen.starved_secs,
                seen.worst * 100.0
            )
        })
    }
}
