// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: how long this process's cells' framings took, phase by phase (TASK-165.9).

use std::sync::Mutex;
use std::time::Instant;

/// The phases of a framing ([`crate::LocalCell::framing`]): cladefs: reading its raw data, part by
/// part, each checksummed and sampled if it may be framed in place (`framing::read`), but for the
/// parts looks ahead saw as it filled, read only for a copy (TASK-400); compressing them, if it is
/// to be framed in a copy (`framing::pack`); writing its framed file, or its tail (TASK-336: one
/// phase, `write`, said nothing of whether a framing's second went to the host's CPUs or its
/// disk); and writing that back to the host's disk.
pub const FRAMING_PHASES: [&str; 4] = ["read", "compress", "write", "back"];

/// Something timed, phase by phase, in microseconds: [`FRAMING_PHASES`]. cladefs: and of that time, how long the threads it ran on waited to run,
/// runnable, the host's CPUs busy with others' ([`Waits`], TASK-336): what tells a phase that took
/// long for want of a CPU from one waiting for the host's disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Phases<const N: usize> {
    pub us: [u64; N],
    pub runnable_us: u64,
}

impl<const N: usize> Default for Phases<N> {
    fn default() -> Self {
        Self { us: [0; N], runnable_us: 0 }
    }
}

impl<const N: usize> Phases<N> {
    /// The whole's.
    pub fn total_us(&self) -> u64 {
        self.us.iter().sum()
    }

    /// Phase `phase` took from `since` till now; returns now, when the next began.
    pub(crate) fn took(&mut self, phase: usize, since: Instant) -> Instant {
        let now = Instant::now();
        self.us[phase] += (now - since).as_micros() as u64;
        now
    }

    /// The longer of each phase of `self`'s and `other`'s, and of their waits to run.
    fn max(self, other: Self) -> Self {
        Self {
            us: std::array::from_fn(|phase| self.us[phase].max(other.us[phase])),
            runnable_us: self.runnable_us.max(other.runnable_us),
        }
    }

    /// Each phase of `self`'s and `other`'s, and their waits to run, summed.
    fn plus(self, other: Self) -> Self {
        Self {
            us: std::array::from_fn(|phase| self.us[phase] + other.us[phase]),
            runnable_us: self.runnable_us + other.runnable_us,
        }
    }
}

/// cladefs: how long the calling thread has waited to run, runnable, in nanoseconds, since it
/// started, as the host's scheduler counts it (Linux's `/proc/thread-self/schedstat`, its second
/// field); 0 where it doesn't (TASK-336). A read of a file of /proc's, a few microseconds: once or
/// twice per thing timed.
pub fn runnable_ns() -> u64 {
    #[cfg(target_os = "linux")]
    {
        use std::io::Read;
        let mut stat = [0u8; 96];
        // cladefs: outside the simulation: procfs, the host's, not its disk (doc-24).
        let read = std::fs::File::open("/proc/thread-self/schedstat")
            .and_then(|mut file| file.read(&mut stat));
        let Ok(read) = read else { return 0 };
        let text = std::str::from_utf8(&stat[..read]).unwrap_or("");
        // Unread, or not a number: none counted, as a kernel without schedstat counts.
        text.split_ascii_whitespace().nth(1).and_then(|ns| ns.parse().ok()).unwrap_or(0)
    }
    #[cfg(not(target_os = "linux"))]
    0
}

/// cladefs: the waits to run of a thing timed ([`Phases::runnable_us`]): those of the thread timing
/// it, since it started, but for the spans it handed to others, whose own waits are added instead
/// (TASK-336).
pub(crate) struct Waits {
    since: u64,
    ns: u64,
}

impl Waits {
    /// Counting the calling thread's from now.
    pub fn start() -> Self {
        Self { since: runnable_ns(), ns: 0 }
    }

    /// The calling thread hands what it times to others, which wait `waited` nanoseconds to run
    /// while it waits for them, from `handing`, what [`Waits::handing`] returned, till now: their
    /// wait counted in its stead.
    pub fn handed(&mut self, handing: u64, waited: u64) {
        let now = runnable_ns();
        self.ns += waited;
        self.since += now.saturating_sub(handing);
    }

    /// The calling thread's count now, before it hands what it times to others
    /// ([`Waits::handed`]): its own waits so far, banked.
    pub fn handing(&mut self) -> u64 {
        let now = runnable_ns();
        self.ns += now.saturating_sub(self.since);
        self.since = now;
        now
    }

    /// In microseconds, all told, till now.
    pub fn us(mut self) -> u64 {
        self.handing();
        self.ns / 1000
    }
}

/// cladefs: something being timed on the calling thread, phase by phase, and its waits to run
/// ([`Phases`], [`Waits`]): each phase from the end of the one before (TASK-336).
pub(crate) struct Timing<const N: usize> {
    phases: Phases<N>,
    at: Instant,
    pub waits: Waits,
}

impl<const N: usize> Timing<N> {
    /// From now, or from `since`, as its first phase began.
    pub fn since(since: Instant) -> Self {
        Self { phases: Phases::default(), at: since, waits: Waits::start() }
    }

    /// Phase `phase` took from the end of the one before till now.
    pub fn took(&mut self, phase: usize) {
        self.at = self.phases.took(phase, self.at);
    }

    /// Its phases, and its waits to run, all told.
    pub fn end(self) -> Phases<N> {
        Phases { runnable_us: self.waits.us(), ..self.phases }
    }
}

/// What took [`Phases`]: so many, and so many past cladefsd's turn, 50 ms; the phases of the
/// longest; the longest of each phase, of any; and each phase's time, summed over all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timed<const N: usize> {
    pub count: u64,
    pub slow: u64,
    pub slowest: Phases<N>,
    pub max: Phases<N>,
    pub sum: Phases<N>,
}

impl<const N: usize> Default for Timed<N> {
    fn default() -> Self {
        Self::NONE
    }
}

impl<const N: usize> Timed<N> {
    const NONE: Self = Self {
        count: 0,
        slow: 0,
        slowest: Phases { us: [0; N], runnable_us: 0 },
        max: Phases { us: [0; N], runnable_us: 0 },
        sum: Phases { us: [0; N], runnable_us: 0 },
    };

    /// One took `phases`.
    fn record(&mut self, phases: Phases<N>) {
        self.count += 1;
        if phases.total_us() > 50_000 {
            self.slow += 1;
        }
        if phases.total_us() > self.slowest.total_us() {
            self.slowest = phases;
        }
        self.max = self.max.max(phases);
        self.sum = self.sum.plus(phases);
    }
}

/// How long this process's cells' framings took.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Timings {
    pub framings: Timed<4>,
}

/// [`Timings`] of this process's cells.
static TIMINGS: Mutex<Timings> = Mutex::new(Timings { framings: Timed::NONE });

/// cladefs: how long this process's cells' framings took ([`Timings`]).
pub fn timings() -> Timings {
    *TIMINGS.lock().unwrap()
}

/// `phases`, named by `names`, as a slow framing's warning says them, in milliseconds:
/// cladefs: and how long of them its threads waited to run (TASK-336).
fn named<const N: usize>(names: &[&str; N], phases: Phases<N>) -> String {
    let ms = |us: u64| us as f64 / 1000.0;
    let named = names.iter().zip(phases.us);
    let named: Vec<String> = named.map(|(phase, us)| format!("{phase} {:.1}", ms(us))).collect();
    format!("{} ms; runnable {:.1} ms", named.join(", "), ms(phases.runnable_us))
}

/// A framing of a cell of this process's, of `segment`, took `phases`: one past cladefsd's turn
/// said as it happens; cladefs: with `how` it framed it, in place or not, and what of it it read
/// (TASK-400).
pub(crate) fn framed(
    segment: impl std::fmt::Debug,
    how: impl std::fmt::Display,
    phases: Phases<4>,
) {
    if phases.total_us() > 50_000 {
        log::warn!(
            "extent store: framing {segment:?} ({how}) took {:.1} ms ({})",
            phases.total_us() as f64 / 1000.0,
            named(&FRAMING_PHASES, phases)
        );
    }
    TIMINGS.lock().unwrap().framings.record(phases);
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// cladefs: a thread spinning beside more spinning threads than there are CPUs it may run on
    /// waits to run, as its scheduler counts it: what a framing's warning says of the host's CPUs
    /// (TASK-336). Pinned to one CPU, with three others there, it runs about a quarter of the time.
    #[test]
    fn waits_to_run_are_counted() {
        use std::sync::atomic::{AtomicBool, Ordering};
        assert!(std::fs::metadata("/proc/thread-self/schedstat").is_ok(), "CONFIG_SCHED_INFO");
        let pin = || {
            // SAFETY: pins the calling thread to CPU 0 of those it may run on.
            unsafe {
                let mut allowed: libc::cpu_set_t = std::mem::zeroed();
                let size = std::mem::size_of::<libc::cpu_set_t>();
                assert_eq!(libc::sched_getaffinity(0, size, &mut allowed), 0);
                let first = (0..libc::CPU_SETSIZE as usize)
                    .find(|&cpu| libc::CPU_ISSET(cpu, &allowed))
                    .expect("a CPU");
                let mut one: libc::cpu_set_t = std::mem::zeroed();
                libc::CPU_SET(first, &mut one);
                assert_eq!(libc::sched_setaffinity(0, size, &one), 0);
            }
        };
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    pin();
                    while !done.load(Ordering::Relaxed) {
                        std::hint::spin_loop();
                    }
                });
            }
            let timed = scope.spawn(|| {
                pin();
                let waits = Waits::start();
                let started = Instant::now();
                while started.elapsed() < std::time::Duration::from_millis(400) {
                    std::hint::spin_loop();
                }
                (waits.us(), started.elapsed().as_micros() as u64)
            });
            let (runnable_us, took_us) = timed.join().unwrap();
            done.store(true, Ordering::Relaxed);
            assert!(
                runnable_us > took_us / 2 && runnable_us < took_us,
                "waited {runnable_us} µs of {took_us} µs, a quarter of a CPU's"
            );
        });
    }
}

/// The indices of [`FRAMING_PHASES`].
pub(crate) mod framing {
    pub const READ: usize = 0;
    pub const COMPRESS: usize = 1;
    pub const WRITE: usize = 2;
    pub const BACK: usize = 3;
}
