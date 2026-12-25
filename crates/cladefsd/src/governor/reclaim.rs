// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: shared reclaim (board 14532): as the host runs short, the governor has the kernel move
//! the coldest memory of the daemon and its VMs, taken together, to zram, before the shortage
//! stalls anyone or fills the host.
//!
//! The daemon's cache and its VMs' own RAM compete for one memory, and only the kernel sees both
//! used: VM processes map the cache's arenas, so that the daemon sees no access to them, and a
//! VM's RAM is the VM's. So what to take is the kernel's choice, by one measure of age over all of
//! it, and the request goes to the lowest cgroup over the daemon and every VM connected
//! ([`cgroup::common`]). Never to one of them alone: reclaim asked of a cgroup takes from that one
//! whatever lies colder elsewhere, and doesn't count accesses made by processes outside it. Asked
//! of each VM, as it was until 2026-12-24, it took VMs' hot RAM beside a cold cache; asked of the
//! daemon, it would take the cache's hottest pages, which only VMs use.
//!
//! How much to ask for ([`amount`]) goes by each VM's own pressure: a VM stalling on memory adds
//! nothing. Its stalls count the cache's pages too, as its own threads fault them back in.
//!
//! Parts of the cache swapped out so are cold by the kernel's measure, and are evicted for good by
//! the governor's harvest (`ExtentCache::evict_kernel_cold`), their bytes in the part cache or the
//! bucket already.

use super::MemoryPressure;
#[cfg(all(target_os = "linux", not(madsim)))]
use super::cgroup;
#[cfg(all(target_os = "linux", not(madsim)))]
use crate::Daemon;
use cladefs_core::slabs::SLAB;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};
#[cfg(all(target_os = "linux", not(madsim)))]
use std::{
    path::Path,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    sync::{Arc, Mutex},
};

/// The memory pressure (PSI `some avg10`, 1.00%) from which a VM's working set is in use: it adds
/// nothing to what is asked for.
pub const PSI_LIMIT_BPS: u32 = 100;

/// The least of the host's swap left free, for the kernel's own reclaim (256 MiB).
pub const MIN_SWAP_FREE: u64 = 256 << 20;

/// The most asked for in one pass (512 MiB, a pass a second), so that a burst of VMs starting
/// compresses cold memory before `allowance()` finds the host full; the shortage bounds it further
/// ([`pass_budget`]).
pub const PASS_MAX: u64 = 512 << 20;

/// The most a VM adds to a pass, and the most one request to the kernel asks for (64 MiB): the
/// next is made only if this one was met.
pub const STEP_MAX: u64 = 64 << 20;

/// The least worth asking for (4 MiB).
pub const STEP_MIN: u64 = 4 << 20;

/// A VM's resident memory under which it adds nothing (32 MiB): its kernel's and agent's working
/// set, which would come back at once.
pub const MIN_RESIDENT: u64 = 32 << 20;

/// The least time between two passes.
#[cfg(all(target_os = "linux", not(madsim)))]
pub(super) const INTERVAL: Duration = Duration::from_secs(1);

/// How long no pass is made after one the kernel didn't meet, twice as long each time.
const BACKOFF_MIN: Duration = Duration::from_secs(2);
const BACKOFF_MAX: Duration = Duration::from_secs(32);

/// How long the daemon's cache doesn't grow after a pass took something, so as not to fill what
/// was just freed.
const HOLD: Duration = Duration::from_secs(5);

/// The host's swap, in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostSwap {
    /// What of it is free (`SwapFree`).
    pub free: u64,
    /// All of it (`SwapTotal`).
    pub total: u64,
}

impl HostSwap {
    /// The one `/proc/meminfo` says.
    pub fn of(meminfo: &str) -> Self {
        Self { free: super::swap_free_of(meminfo), total: super::swap_total_of(meminfo) }
    }

    /// What of it stays free for the kernel's own reclaim: an eighth, [`MIN_SWAP_FREE`] at least.
    pub fn reserve(self) -> u64 {
        (self.total / 8).max(MIN_SWAP_FREE)
    }

    /// What of it a pass may fill.
    pub fn room(self) -> u64 {
        self.free.saturating_sub(self.reserve())
    }
}

/// A VM's cgroup, as [`vm_share`] goes by it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VmCgroup {
    /// Its resident memory (`memory.current`).
    pub current_bytes: u64,
    /// What it may still swap out (`memory.swap.max`, its own and its ancestors'), if limited.
    pub swap_room: Option<u64>,
    /// Its memory pressure (`memory.pressure`), if the kernel says.
    pub psi: Option<MemoryPressure>,
}

/// The host's `MemAvailable` under which passes are made: `headroom`, and more by what the daemon
/// holds, `held`, lacks of its floor and a quarter: on a host of many VMs over one image, whose
/// cache is small, cold memory is to be compressed before `allowance()` finds the host full.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn watermark(headroom: u64, floor: u64, held: u64) -> u64 {
    let floor_exit_band = floor.saturating_add(floor / 4);
    headroom.saturating_add(floor_exit_band.saturating_sub(held))
}

/// The most a pass may ask for: what the host's available memory lacks of `watermark`, within
/// [`PASS_MAX`] and what of `swap` may be filled.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn pass_budget(watermark: u64, host_available: u64, swap: HostSwap) -> u64 {
    worth_asking(watermark.saturating_sub(host_available).min(PASS_MAX).min(swap.room()))
}

/// Whether a VM of the memory pressure `psi` stalls on memory, and so adds nothing to a pass.
pub fn stalls(psi: MemoryPressure) -> bool {
    psi.some_avg10_bps >= PSI_LIMIT_BPS || psi.full_avg10_bps > 0
}

/// What one VM adds to a pass: an eighth of its resident memory, unless it is under pressure, or
/// can't be told to be free of it.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn vm_share(vm: VmCgroup) -> u64 {
    if vm.psi.is_none_or(stalls) {
        return 0;
    }
    let above_floor = vm.current_bytes.saturating_sub(MIN_RESIDENT);
    let share = (vm.current_bytes / 8).min(above_floor).min(STEP_MAX);
    worth_asking(share.min(vm.swap_room.unwrap_or(u64::MAX)))
}

/// What a pass asks for, of the daemon and its VMs together: what each of `vms` adds
/// ([`vm_share`]), within `pass_budget`. Takes no more of `vms`, each read from the kernel, once
/// they add up to that.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn amount(vms: impl IntoIterator<Item = VmCgroup>, pass_budget: u64) -> u64 {
    let mut vms = vms.into_iter();
    let mut added = 0u64;
    while added < pass_budget
        && let Some(vm) = vms.next()
    {
        added = added.saturating_add(vm_share(vm));
    }
    worth_asking(added.min(pass_budget))
}

/// `bytes` in whole slabs, or none if under [`STEP_MIN`].
fn worth_asking(bytes: u64) -> u64 {
    let whole = bytes / SLAB * SLAB;
    if whole < STEP_MIN { 0 } else { whole }
}

/// Shared reclaim's state, in the governor's.
#[derive(Default)]
pub(super) struct SharedReclaim {
    /// What the kernel took, as asked.
    pub bytes: AtomicU64,
    /// The requests made of the kernel.
    pub attempts: AtomicU64,
    /// Those it refused, rather than didn't meet.
    pub errors: AtomicU64,
    /// Whether a pass runs.
    #[cfg(all(target_os = "linux", not(madsim)))]
    busy: AtomicBool,
    /// Whether the last request was refused, which is logged once, not a pass.
    #[cfg(all(target_os = "linux", not(madsim)))]
    refused: AtomicBool,
    /// Which of [`FORMS`] the kernel takes, the first until it refuses it.
    #[cfg(all(target_os = "linux", not(madsim)))]
    form: AtomicUsize,
    #[cfg(all(target_os = "linux", not(madsim)))]
    pace: Mutex<Pace>,
}

/// When passes may be made, and the daemon's cache may grow.
#[cfg_attr(any(not(target_os = "linux"), madsim), allow(dead_code))]
#[derive(Default)]
struct Pace {
    /// How long the last pass not met put off the next; none if the last was met.
    backoff: Duration,
    next_pass: Option<Instant>,
    hold_until: Option<Instant>,
}

#[cfg_attr(any(not(target_os = "linux"), madsim), allow(dead_code))]
impl Pace {
    fn puts_off(&self, now: Instant) -> bool {
        self.next_pass.is_some_and(|at| now < at)
    }

    fn holds_growth(&self, now: Instant) -> bool {
        self.hold_until.is_some_and(|until| now < until)
    }

    /// Notes that a request took something.
    fn took(&mut self, now: Instant) {
        self.hold_until = Some(now + HOLD);
    }

    /// Notes that a pass made requests, and whether the kernel met every one. One not met puts the
    /// next off, whatever it took: there was little cold memory left to take.
    fn passed(&mut self, now: Instant, met: bool) {
        if met {
            (self.backoff, self.next_pass) = (Duration::ZERO, None);
        } else {
            self.backoff = (self.backoff * 2).clamp(BACKOFF_MIN, BACKOFF_MAX);
            self.next_pass = Some(now + self.backoff);
        }
    }
}

/// How the kernel is asked for memory it swaps out alone, or, on one that doesn't know how, for
/// that before files' pages, or for any: files' pages count as available to the host already, so
/// taking them gains it nothing.
#[cfg(all(target_os = "linux", not(madsim)))]
const FORMS: [&str; 3] = [" swappiness=max", " swappiness=200", ""];

/// Whether `daemon`'s cache is not to grow now, as a pass runs, or took something just before.
#[cfg(all(target_os = "linux", not(madsim)))]
pub(super) fn holds_growth(daemon: &Daemon, now: Instant) -> bool {
    let reclaim = &daemon.governor.reclaim;
    reclaim.busy.load(Ordering::Acquire) || reclaim.pace.lock().unwrap().holds_growth(now)
}

/// Makes a pass on a blocking worker, as the kernel reclaims in the call: the thread that evicts
/// never waits for it. None while another runs. `watermark` is what the host's available memory is
/// to be brought to.
#[cfg(all(target_os = "linux", not(madsim)))]
pub(super) fn spawn(daemon: &Arc<Daemon>, watermark: u64) {
    super::spawn_non_overlapping(
        daemon,
        |daemon| &daemon.governor.reclaim.busy,
        move |daemon| {
            let reclaim = &daemon.governor.reclaim;
            if reclaim.pace.lock().unwrap().puts_off(Instant::now()) {
                return;
            }
            let met = match pass(daemon, watermark) {
                // Nothing to ask for, which says nothing of what the kernel would have taken.
                Ok(None) => return,
                Ok(Some(met)) => met,
                Err(refused) => {
                    reclaim.refuse(&refused);
                    false
                }
            };
            reclaim.pace.lock().unwrap().passed(Instant::now(), met);
        },
    );
}

/// Asks the kernel for what this pass is to take: whether it met every request, or none if there
/// was nothing to ask for. An error if it refused one, or how much and of which cgroup can't be
/// told.
#[cfg(all(target_os = "linux", not(madsim)))]
fn pass(daemon: &Daemon, watermark: u64) -> Result<Option<bool>, String> {
    let reclaim = &daemon.governor.reclaim;
    let own = cgroup::of_process(None)?;
    let vms = crate::server::connected_vm_cgroups(daemon)?;
    let shares = vms
        .iter()
        // One in the daemon's own cgroup, or over it, has no pressure of its own to go by.
        .filter(|vm| !cgroup::holds(vm, &own))
        .filter_map(|vm| {
            let dir = cgroup::dir(vm);
            Some(VmCgroup {
                // Gone since, as its VM exited: it adds nothing.
                current_bytes: cgroup::read_u64(&dir.join("memory.current"))?,
                swap_room: cgroup::swap_room(vm),
                psi: super::read_psi(&dir.join("memory.pressure")),
            })
        });
    let (available, swap) = host_memory()?;
    let mut left = amount(shares, pass_budget(watermark, available, swap));
    let file = cgroup::dir(&cgroup::common(&own, &vms)).join("memory.reclaim");
    let mut met = None;
    // From here, however long the VMs took to look at.
    let started = Instant::now();
    while started.elapsed() < INTERVAL {
        // What the host lacks now, and has of swap: a process that exits ends the shortage, and VMs
        // and the kernel's own reclaim fill the swap.
        let (available, swap) = host_memory()?;
        let step = left.min(STEP_MAX).min(pass_budget(watermark, available, swap));
        if step == 0 {
            break;
        }
        let asked = reclaim.ask(&file, step);
        reclaim.attempts.fetch_add(1, Ordering::Relaxed);
        match asked {
            // The kernel says so only once it took `step` at least.
            Ok(()) => reclaim.took(step),
            // It took less, or was interrupted: what it took shows only in the swap filled since.
            Err(err) if matches!(err.raw_os_error(), Some(libc::EAGAIN | libc::EINTR)) => {
                let (_, after) = host_memory()?;
                reclaim.took(swap.free.saturating_sub(after.free).min(step));
                return Ok(Some(false));
            }
            Err(err) => return Err(format!("{}: {err}", file.display())),
        }
        met = Some(true);
        left = worth_asking(left.saturating_sub(step));
    }
    Ok(met)
}

#[cfg(all(target_os = "linux", not(madsim)))]
impl SharedReclaim {
    /// Asks the kernel to reclaim `bytes` from the cgroup whose `memory.reclaim` is `file`.
    fn ask(&self, file: &Path, bytes: u64) -> std::io::Result<()> {
        use std::os::fd::AsRawFd as _;
        loop {
            let form = self.form.load(Ordering::Relaxed);
            let request = format!("{bytes}{}\n", FORMS[form]);
            // Never created, a cgroup gone since an error: cgroupfs, outside the simulation.
            let opened = std::fs::OpenOptions::new().write(true).open(file)?;
            // One write(2), not `std::io::Write`'s, which makes it again when interrupted: the
            // kernel stops short on a signal, and would start over.
            // SAFETY: an open file, and `request.len()` readable bytes at `request`.
            let wrote =
                unsafe { libc::write(opened.as_raw_fd(), request.as_ptr().cast(), request.len()) };
            if wrote >= 0 {
                return Ok(());
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EINVAL) || form + 1 == FORMS.len() {
                return Err(err);
            }
            self.form.store(form + 1, Ordering::Relaxed);
        }
    }

    /// Notes that the kernel took a request, and `bytes` for it.
    fn took(&self, bytes: u64) {
        self.refused.store(false, Ordering::Relaxed);
        if bytes > 0 {
            self.bytes.fetch_add(bytes, Ordering::Relaxed);
            self.pace.lock().unwrap().took(Instant::now());
        }
    }

    /// Counts an error, and logs it as the first of its kind.
    fn refuse(&self, refused: &str) {
        self.errors.fetch_add(1, Ordering::Relaxed);
        if !self.refused.swap(true, Ordering::Relaxed) {
            log::warn!(
                "cladefsd: can't ask the kernel for the cold memory of the daemon and its VMs: \
                 {refused} (grant CAP_DAC_OVERRIDE and a writable {}, or give cladefsd's user the \
                 memory.reclaim of the cgroup over the daemon and its VMs)",
                cgroup::ROOT
            );
        }
    }
}

/// The host's available memory, and its swap, now.
#[cfg(all(target_os = "linux", not(madsim)))]
fn host_memory() -> Result<(u64, HostSwap), String> {
    // The real kernel's procfs, outside the simulation, as the cfg above says.
    let meminfo = std::fs::read_to_string("/proc/meminfo")
        .map_err(|err| format!("reading /proc/meminfo: {err}"))?;
    let (_, available) = super::meminfo_of(&meminfo).ok_or("/proc/meminfo: no MemAvailable")?;
    Ok((available, HostSwap::of(&meminfo)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;
    const SWAP: HostSwap = HostSwap { free: 64 << 30, total: 64 << 30 };

    fn calm(current_bytes: u64) -> VmCgroup {
        VmCgroup { current_bytes, swap_room: None, psi: Some(MemoryPressure::default()) }
    }

    fn pressed(some_avg10_bps: u32, full_avg10_bps: u32) -> VmCgroup {
        let psi = MemoryPressure { some_avg10_bps, full_avg10_bps, ..Default::default() };
        VmCgroup { psi: Some(psi), ..calm(1 << 30) }
    }

    /// The brake: only VMs known not to stall on memory add to what is asked for.
    #[test]
    fn a_vm_under_pressure_adds_nothing() {
        assert_eq!(amount([calm(512 * MIB)], PASS_MAX), 64 * MIB);
        assert_eq!(amount([calm(512 * MIB), pressed(100, 0)], PASS_MAX), 64 * MIB);
        assert_eq!(amount([pressed(99, 0)], PASS_MAX), 64 * MIB);
        for busy in [pressed(100, 0), pressed(0, 1), VmCgroup { psi: None, ..calm(1 << 30) }] {
            assert_eq!(amount([busy, busy], PASS_MAX), 0, "{busy:?}");
        }
    }

    #[test]
    fn a_pass_stays_within_its_bounds() {
        // Of the VM: its working set, and what it may swap.
        assert_eq!(amount([calm(MIN_RESIDENT + STEP_MIN - 1)], PASS_MAX), 0);
        assert_eq!(amount([calm(MIN_RESIDENT + STEP_MIN)], PASS_MAX), STEP_MIN);
        let limited = |room| VmCgroup { swap_room: Some(room), ..calm(1 << 30) };
        assert_eq!(amount([limited(0)], PASS_MAX), 0);
        assert_eq!(amount([limited(9 * MIB + 1)], PASS_MAX), 9 * MIB);
        // Of the pass, however many VMs or large: these never end.
        let endless = std::iter::repeat(calm(u64::MAX));
        assert_eq!(amount(endless.clone(), PASS_MAX), PASS_MAX);
        assert_eq!(amount(endless, 100 * MIB), 100 * MIB);
        // Of the host's shortage.
        assert_eq!(pass_budget(u64::MAX, 0, SWAP), PASS_MAX);
        assert_eq!(pass_budget(10 * MIB, 10 * MIB - STEP_MIN, SWAP), STEP_MIN);
        assert_eq!(pass_budget(10 * MIB, 11 * MIB, SWAP), 0);
        // Of its swap, the reserve left.
        let reserve = SWAP.reserve();
        assert_eq!(pass_budget(u64::MAX, 0, HostSwap { free: reserve, ..SWAP }), 0);
        let nearly = HostSwap { free: reserve + 10 * MIB, ..SWAP };
        assert_eq!(pass_budget(u64::MAX, 0, nearly), 10 * MIB);
    }

    /// A pass the kernel doesn't meet puts the next off for twice as long, though it took
    /// something, as such a pass mostly does.
    #[test]
    fn passes_not_met_are_put_off_longer_each_time() {
        let (mut pace, mut now) = (Pace::default(), Instant::now());
        for seconds in [2, 4, 8, 16, 32, 32] {
            assert!(!pace.puts_off(now), "before {seconds} s");
            pace.took(now);
            pace.passed(now, false);
            now += Duration::from_secs(seconds);
            assert!(pace.puts_off(now - Duration::from_millis(1)), "within {seconds} s");
        }
        pace.passed(now, true);
        assert!(!pace.puts_off(now));
        pace.passed(now, false);
        assert!(!pace.puts_off(now + BACKOFF_MIN));
    }
}
