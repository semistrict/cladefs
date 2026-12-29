// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: shared reclaim (board 14532): as the host runs short, the governor has the kernel move
//! cold memory of the daemon and its VMs to zram, before the shortage stalls anyone or fills the
//! host.
//!
//! The daemon's cache and its VMs' own RAM compete for one memory, and only the kernel sees both
//! used: VM processes map the cache's arenas, so that the daemon sees no access to them, and a
//! VM's RAM is the VM's. The kernel compares ages within what one request covers, which is a
//! cgroup, and there are two to ask, as neither does alone:
//!
//! - **The lowest cgroup over the daemon and every VM connected** ([`cgroup::common`]) gives the
//!   coldest of it all, whichever side has it. But the kernel is slow to find it among the many VMs
//!   of a full host (395 MiB took it 10 s, of 80 VMs): asked nothing else, a host held a quarter
//!   fewer VMs.
//! - **Each VM's cgroup** gives that VM's coldest, sooner. But it gives memory in use where the VM
//!   has no other, however cold the cache, or the next VM.
//!
//! So the first is asked for a sample ([`SAMPLE`]), which says where the coldest memory is
//! ([`sample`]), and each VM for the rest, in proportion to what it gave of that ([`ask_vms`],
//! [`portion`]). The daemon's portion is asked of the first again, in larger samples while it is
//! most of them: never of the daemon's cgroup alone, as accesses made by processes outside a cgroup
//! don't count in what is asked of it, so that it would give the cache's hottest pages, which only
//! VMs use.
//!
//! The two are asked at once, the VMs by what the last sample said, never one after the other: with
//! its CPUs busy, a host's kernel took up to 28 s over a sample, and a host that asked its VMs for
//! nothing meanwhile was full at 97 VMs, of the 134 it had room for (2026-12-25).
//!
//! The kernel gives what it is asked for, memory in use once none is colder, which is back from
//! zram within microseconds and shows in no VM's memory pressure. So whoever has most of what it
//! gave back a pass later isn't asked for a while ([`Given`]), nor is anyone in its place.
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
    collections::HashMap,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    sync::{Arc, Mutex},
};

/// The memory pressure (PSI `some avg10`, 1.00%) from which a VM's working set is in use: it adds
/// nothing to what is asked for.
pub const PSI_LIMIT_BPS: u32 = 100;

/// The least of the host's swap left free, for the kernel's own reclaim (256 MiB).
pub const MIN_SWAP_FREE: u64 = 256 << 20;

/// The most asked for in a second, by samples and of VMs together (512 MiB), so that a burst of VMs
/// starting compresses cold memory before `allowance()` finds the host full; the shortage bounds it
/// further ([`pass_budget`]).
pub const PASS_MAX: u64 = 512 << 20;

/// How far past the watermark passes bring the host ([`target`]): 128 MiB, about what a VM just
/// started takes. No more, however large the host: past what is cold, the kernel takes memory in
/// use (an eighth of a headroom of 8 GiB had it evict cache that a VM was reading).
pub const PAST: u64 = 128 << 20;

/// The most a VM adds to a pass, and the most one request to the kernel asks for (64 MiB).
pub const STEP_MAX: u64 = 64 << 20;

/// The least worth asking for (4 MiB).
pub const STEP_MIN: u64 = 4 << 20;

/// A VM's resident memory under which it adds nothing (32 MiB): its kernel's and agent's working
/// set, which would come back at once.
pub const MIN_RESIDENT: u64 = 32 << 20;

/// The least time between two passes.
#[cfg_attr(any(not(target_os = "linux"), madsim), allow(dead_code, reason = "used only on Linux"))]
pub(super) const INTERVAL: Duration = Duration::from_secs(1);

/// What a pass first asks of the daemon and its VMs together (16 MiB), to see where the coldest
/// memory is. A quarter of it told cold VMs from busy ones less well (62 to 92% of what was then
/// taken was cold, for 84 to 97%), as little of it is of each.
#[cfg_attr(any(not(target_os = "linux"), madsim), allow(dead_code, reason = "used only on Linux"))]
const SAMPLE: u64 = 16 << 20;

/// How long what gave no cold memory isn't asked again, twice as long each time in a row.
const PUT_OFF_MIN: Duration = Duration::from_secs(2);
const PUT_OFF_MAX: Duration = Duration::from_secs(32);

/// How long after memory was given what of it is back tells whether it was cold: later, other
/// memory may be used than was.
const TELLS: Duration = Duration::from_secs(5);

/// How long the daemon's cache doesn't grow after a pass took something, so as not to fill what
/// was just freed.
#[cfg(target_os = "linux")]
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
    headroom.saturating_add(super::full_until(floor).saturating_sub(held))
}

/// What passes bring the host's `MemAvailable` to, once it is under `watermark`: [`PAST`] it. A
/// host found full is so until it has `watermark` again; passes that ended there left it a few MiB
/// short, each second anew, with VMs refused all the while (2026-12-25).
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn target(watermark: u64) -> u64 {
    watermark.saturating_add(PAST)
}

/// The most a pass may ask for: what the host's available memory lacks of `target`, within
/// [`PASS_MAX`] and what of `swap` may be filled.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn pass_budget(target: u64, host_available: u64, swap: HostSwap) -> u64 {
    worth_asking(target.saturating_sub(host_available).min(PASS_MAX).min(swap.room()))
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

/// What a pass asks for in all: what each VM adds, `shares` ([`vm_share`]), within `pass_budget`.
/// Takes no more of `shares`, each read from the kernel, once they add up to that.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn amount(shares: impl IntoIterator<Item = u64>, pass_budget: u64) -> u64 {
    let mut shares = shares.into_iter();
    let mut added = 0u64;
    while added < pass_budget
        && let Some(share) = shares.next()
    {
        added = added.saturating_add(share);
    }
    worth_asking(added.min(pass_budget))
}

/// The portion of `rest` to ask of one that gave `gave` of the `all` bytes that were given.
#[cfg_attr(any(not(target_os = "linux"), madsim), allow(dead_code, reason = "used only on Linux"))]
fn portion(rest: u64, gave: u64, all: u64) -> u64 {
    let portion = u128::from(rest) * u128::from(gave.min(all)) / u128::from(all.max(1));
    // No more than `rest`.
    portion as u64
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
    /// Whether a sample is taken, and whether VMs are asked.
    #[cfg(all(target_os = "linux", not(madsim)))]
    sampling: AtomicBool,
    #[cfg(all(target_os = "linux", not(madsim)))]
    asking: AtomicBool,
    /// Whether the last request was refused, which is logged once, not a pass.
    #[cfg(all(target_os = "linux", not(madsim)))]
    refused: AtomicBool,
    /// Which of [`FORMS`] the kernel takes, the first until it refuses it.
    #[cfg(all(target_os = "linux", not(madsim)))]
    form: AtomicUsize,
    #[cfg(all(target_os = "linux", not(madsim)))]
    pace: Mutex<Pace>,
    #[cfg(all(target_os = "linux", not(madsim)))]
    asked: Mutex<Asked>,
}

/// Who may be asked now, and for how much of it, and when the daemon's cache may grow.
#[cfg(all(target_os = "linux", not(madsim)))]
#[derive(Default)]
struct Pace {
    /// The daemon and its VMs together, as the kernel refused the last sample, or found too little.
    samples: PutOff,
    /// The VMs, as it refused what was asked of one.
    asks: PutOff,
    daemon: Given,
    /// Each VM connected, by its cgroup.
    vms: HashMap<String, VmPace>,
    /// What the last sample gave, of the daemon and of every VM, in this shortage: none was taken
    /// if none.
    sampled: u64,
    /// When the host was last short.
    short_at: Option<Instant>,
    hold_until: Option<Instant>,
}

#[cfg(all(target_os = "linux", not(madsim)))]
impl Pace {
    /// Notes that the host is short `now`. Where the coldest memory was in a shortage that ended
    /// says nothing of where it is in this one.
    fn short(&mut self, now: Instant) {
        if self.short_at.is_none_or(|at| now.saturating_duration_since(at) > TELLS) {
            self.sampled = 0;
        }
        self.short_at = Some(now);
    }

    /// What each of `vms`, with `swapped` bytes in swap, has there but for what it gave alone.
    fn given_together(&self, vms: &[Vm], swapped: &[u64]) -> Vec<i64> {
        let alone = |vm: &Vm| self.vms.get(&vm.path).map_or(0, |vm| vm.took);
        vms.iter().zip(swapped).map(|(vm, swapped)| *swapped as i64 - alone(vm) as i64).collect()
    }
}

/// A VM's part in shared reclaim.
#[cfg(all(target_os = "linux", not(madsim)))]
#[derive(Default)]
struct VmPace {
    /// What it was asked for alone, and gave.
    given: Given,
    /// All it ever gave so, which is no part of what it gave of a sample taken meanwhile.
    took: u64,
    /// What it gave of the last sample.
    sampled: u64,
}

/// How long something isn't asked again: longer each time in a row that it gave no cold memory.
#[cfg_attr(any(not(target_os = "linux"), madsim), allow(dead_code, reason = "used only on Linux"))]
#[derive(Default)]
struct PutOff {
    /// For how long it last was: nothing if it gave cold memory since.
    last: Duration,
    until: Option<Instant>,
}

#[cfg_attr(any(not(target_os = "linux"), madsim), allow(dead_code, reason = "used only on Linux"))]
impl PutOff {
    fn is_on(&self, now: Instant) -> bool {
        self.until.is_some_and(|until| now < until)
    }

    fn longer(&mut self, now: Instant) {
        self.last = (self.last * 2).clamp(PUT_OFF_MIN, PUT_OFF_MAX);
        self.until = Some(now + self.last);
    }

    fn end(&mut self) {
        *self = Self::default();
    }
}

/// What the daemon, or a VM, last gave, and whether to ask it again.
#[cfg_attr(any(not(target_os = "linux"), madsim), allow(dead_code, reason = "used only on Linux"))]
#[derive(Default)]
struct Given {
    /// When it did, how much, and what it had out of memory then, until the next pass has told
    /// whether it was cold.
    last: Option<(Instant, u64, i64)>,
    put_off: PutOff,
}

#[cfg_attr(any(not(target_os = "linux"), madsim), allow(dead_code, reason = "used only on Linux"))]
impl Given {
    /// Whether it may be asked `now`, with `out` bytes out of memory, by a count whose changes alone
    /// say something: in swap, which they leave as they are used again (zram's do at once). If most
    /// of what it last gave has, that was in use, and it is put off.
    fn may_give(&mut self, now: Instant, out: i64) -> bool {
        if let Some((at, bytes, out_then)) = self.last.take()
            && now.saturating_duration_since(at) < TELLS
        {
            match out_then.saturating_sub(out) > (bytes / 2) as i64 {
                true => self.put_off.longer(now),
                false => self.put_off.end(),
            }
        }
        !self.put_off.is_on(now)
    }

    /// Notes that it gave `took`, with `out` bytes out of memory since. If that was less than it was
    /// asked for, it has little more, cold or not.
    fn gave(&mut self, now: Instant, took: Took, out: i64) {
        match took.met {
            true => self.last = Some((now, took.bytes, out)),
            false => self.put_off.longer(now),
        }
    }
}

/// What a request gave, and whether that is all it was for.
#[cfg_attr(any(not(target_os = "linux"), madsim), allow(dead_code, reason = "used only on Linux"))]
#[derive(Clone, Copy)]
struct Took {
    bytes: u64,
    met: bool,
}

/// What is asked of the kernel, by samples and of VMs together, which run at once.
#[cfg_attr(any(not(target_os = "linux"), madsim), allow(dead_code, reason = "used only on Linux"))]
#[derive(Default)]
struct Asked {
    /// The bytes of the requests it hasn't answered, which the host's memory and swap don't show
    /// in full yet.
    outstanding: u64,
    /// When the last second of requests began, and the bytes asked for in it.
    second: Option<(Instant, u64)>,
}

#[cfg_attr(any(not(target_os = "linux"), madsim), allow(dead_code, reason = "used only on Linux"))]
impl Asked {
    /// How much of `most` to ask for `now`, outstanding from here until [`Self::answered`]: what a
    /// host of `available` memory and `swap`, both read since the last call, lacks of `target`,
    /// within [`PASS_MAX`] a second, whoever asks.
    fn ask(&mut self, now: Instant, most: u64, target: u64, available: u64, swap: HostSwap) -> u64 {
        let available = available.saturating_add(self.outstanding);
        let swap = HostSwap { free: swap.free.saturating_sub(self.outstanding), ..swap };
        let (since, spent) = (self.second)
            .filter(|(since, _)| now.saturating_duration_since(*since) < INTERVAL)
            .unwrap_or((now, 0));
        let left = PASS_MAX.saturating_sub(spent);
        let bytes = worth_asking(most.min(pass_budget(target, available, swap)).min(left));
        self.second = Some((since, spent.saturating_add(bytes)));
        self.outstanding = self.outstanding.saturating_add(bytes);
        bytes
    }

    fn answered(&mut self, bytes: u64) {
        self.outstanding = self.outstanding.saturating_sub(bytes);
    }
}

/// How the kernel is asked for memory it swaps out alone, or, on one that doesn't know how, for
/// that before files' pages, or for any: files' pages count as available to the host already, so
/// taking them gains it nothing.
#[cfg(all(target_os = "linux", not(madsim)))]
const FORMS: [&str; 3] = [" swappiness=max", " swappiness=200", ""];

/// Whether `daemon`'s cache is not to grow now, as memory is reclaimed, or was just before.
#[cfg(all(target_os = "linux", not(madsim)))]
pub(super) fn holds_growth(daemon: &Daemon, now: Instant) -> bool {
    let reclaim = &daemon.governor.reclaim;
    reclaim.sampling.load(Ordering::Acquire)
        || reclaim.asking.load(Ordering::Acquire)
        || reclaim.pace.lock().unwrap().hold_until.is_some_and(|until| now < until)
}

/// Makes a pass, as the host is short of memory: takes a sample, and asks the VMs, each on a
/// blocking worker, as the kernel reclaims in the call: neither the thread that evicts nor the other
/// waits for it. Neither while the last pass's still runs. `target` is what the host's available
/// memory is to be brought to ([`target`]).
#[cfg(all(target_os = "linux", not(madsim)))]
pub(super) fn spawn(daemon: &Arc<Daemon>, target: u64) {
    daemon.governor.reclaim.pace.lock().unwrap().short(Instant::now());
    super::spawn_non_overlapping(
        daemon,
        |daemon| &daemon.governor.reclaim.sampling,
        move |daemon| paced(daemon, |pace| &mut pace.samples, |daemon| sample(daemon, target)),
    );
    super::spawn_non_overlapping(
        daemon,
        |daemon| &daemon.governor.reclaim.asking,
        move |daemon| paced(daemon, |pace| &mut pace.asks, |daemon| ask_vms(daemon, target)),
    );
}

/// Does `work`, unless it is put off, which it is for longer each time in a row that it says so, or
/// that the kernel refuses a request.
#[cfg(all(target_os = "linux", not(madsim)))]
fn paced(
    daemon: &Daemon,
    put_off: fn(&mut Pace) -> &mut PutOff,
    work: impl FnOnce(&Daemon) -> Result<Met, String>,
) {
    let reclaim = &daemon.governor.reclaim;
    if put_off(&mut reclaim.pace.lock().unwrap()).is_on(Instant::now()) {
        return;
    }
    let Met(met) = work(daemon).unwrap_or_else(|refused| {
        reclaim.refuse(&refused);
        Met(false)
    });
    let mut pace = reclaim.pace.lock().unwrap();
    match met {
        true => put_off(&mut pace).end(),
        false => put_off(&mut pace).longer(Instant::now()),
    }
}

/// Whether the kernel found as much as it was asked for: if not, there is little left to take.
#[cfg(all(target_os = "linux", not(madsim)))]
struct Met(bool);

/// The cgroups of the daemon and its VMs, as a pass finds them.
#[cfg(all(target_os = "linux", not(madsim)))]
struct Cgroups {
    /// The daemon's.
    own: PathBuf,
    /// The lowest over it and every VM's.
    over: PathBuf,
    /// Each VM's of its own: one in the daemon's, or over it, has no pressure of its own to go by.
    vms: Vec<Vm>,
}

#[cfg(all(target_os = "linux", not(madsim)))]
struct Vm {
    path: String,
    dir: PathBuf,
}

#[cfg(all(target_os = "linux", not(madsim)))]
impl Cgroups {
    fn of(daemon: &Daemon) -> Result<Self, String> {
        let own = cgroup::of_process(None)?;
        let connected = crate::server::connected_vm_cgroups(daemon)?;
        let over = cgroup::dir(&cgroup::common(&own, &connected));
        let vms = (connected.into_iter().filter(|vm| !cgroup::holds(vm, &own)))
            .map(|path| Vm { dir: cgroup::dir(&path), path })
            .collect();
        Ok(Self { own: cgroup::dir(&own), over, vms })
    }

    /// What a pass asks for now, with the host short of `target`.
    fn amount(&self, target: u64) -> Result<u64, String> {
        let (available, swap) = host_memory()?;
        Ok(amount(self.vms.iter().map(Vm::share), pass_budget(target, available, swap)))
    }

    /// The bytes each VM has in swap: read before [`Pace`] is locked, which the governor's loop
    /// waits for.
    fn vms_swapped(&self) -> Vec<u64> {
        self.vms.iter().map(|vm| swapped(&vm.dir)).collect()
    }
}

#[cfg(all(target_os = "linux", not(madsim)))]
impl Vm {
    /// What it would add to a pass now: nothing if it is gone, as its VM exited.
    fn share(&self) -> u64 {
        let Some(current_bytes) = cgroup::read_u64(&self.dir.join("memory.current")) else {
            return 0;
        };
        vm_share(VmCgroup {
            current_bytes,
            swap_room: cgroup::swap_room(&self.path),
            psi: super::read_psi(&self.dir.join("memory.pressure")),
        })
    }
}

/// The bytes in swap of the cgroup at `dir`: none if it is gone, or the root, which doesn't say.
#[cfg(all(target_os = "linux", not(madsim)))]
fn swapped(dir: &Path) -> u64 {
    cgroup::read_u64(&dir.join("memory.swap.current")).unwrap_or(0)
}

/// What the daemon has out of memory: its bytes in swap, `swapped`, and what the harvest evicted,
/// which has left the swap too, but for the parts read in again, which were in use.
#[cfg(all(target_os = "linux", not(madsim)))]
fn daemon_out(daemon: &Daemon, swapped: u64) -> i64 {
    let harvested = daemon.governor.kernel_cold_harvested_bytes.load(Ordering::Relaxed);
    let read_again = daemon.host.cache().refaults().saturating_mul(SLAB);
    swapped.saturating_add(harvested) as i64 - read_again as i64
}

/// Asks the daemon and its VMs together for a sample, and notes who gave what of it, then for the
/// daemon's portion of the rest that the host lacks of `target`, in more samples, each noted too. An
/// error if the kernel refused one, or how much to ask for and of whom can't be told.
#[cfg(all(target_os = "linux", not(madsim)))]
fn sample(daemon: &Daemon, target: u64) -> Result<Met, String> {
    let reclaim = &daemon.governor.reclaim;
    let cgroups = Cgroups::of(daemon)?;
    // In the root cgroup the daemon's own can't be told from the rest: the doctor warns of it.
    let mut own_swapped = swapped(&cgroups.own);
    let daemon_gives = {
        let now = Instant::now();
        let mut pace = reclaim.pace.lock().unwrap();
        let daemon_gives = pace.daemon.may_give(now, daemon_out(daemon, own_swapped));
        let put_off =
            |vm: &Vm| pace.vms.get(&vm.path).is_some_and(|vm| vm.given.put_off.is_on(now));
        if !daemon_gives && cgroups.vms.iter().all(put_off) {
            return Ok(Met(true));
        }
        daemon_gives
    };
    let vms_swapped = cgroups.vms_swapped();
    let mut before = reclaim.pace.lock().unwrap().given_together(&cgroups.vms, &vms_swapped);
    let (mut left, mut size, mut of_daemon) = (cgroups.amount(target)?, SAMPLE, 0u64);
    while let Some(took) = reclaim.take(&cgroups.over, left.min(size), target)? {
        let own_now = swapped(&cgroups.own);
        let daemon_gave = own_now.saturating_sub(std::mem::replace(&mut own_swapped, own_now));
        of_daemon = of_daemon.saturating_add(daemon_gave);
        let vms_swapped = cgroups.vms_swapped();
        let gave = {
            let mut pace = reclaim.pace.lock().unwrap();
            let now = pace.given_together(&cgroups.vms, &vms_swapped);
            let mut gave = daemon_gave;
            for ((vm, now), before) in cgroups.vms.iter().zip(&now).zip(&before) {
                let vm = pace.vms.entry(vm.path.clone()).or_default();
                vm.sampled = now.saturating_sub(*before).max(0) as u64;
                gave = gave.saturating_add(vm.sampled);
            }
            pace.sampled = gave;
            before = now;
            gave
        };
        if !took.met {
            return Ok(Met(false));
        }
        // A smaller portion waits for the next pass: samples are slow, and mostly the VMs'.
        if !daemon_gives || daemon_gave < gave / 2 {
            break;
        }
        left = portion(left.saturating_sub(took.bytes), daemon_gave, gave);
        size = (size * 2).min(STEP_MAX);
    }
    if of_daemon >= STEP_MIN {
        let took = Took { bytes: of_daemon, met: true };
        let out = daemon_out(daemon, own_swapped);
        reclaim.pace.lock().unwrap().daemon.gave(Instant::now(), took, out);
    }
    Ok(Met(true))
}

/// Asks each VM for its portion of what the host lacks of `target`, by what it gave of the last
/// sample: none before the first of this shortage. An error if the kernel refused a request, or how
/// much to ask for and of whom can't be told.
#[cfg(all(target_os = "linux", not(madsim)))]
fn ask_vms(daemon: &Daemon, target: u64) -> Result<Met, String> {
    let reclaim = &daemon.governor.reclaim;
    let cgroups = Cgroups::of(daemon)?;
    let rest = cgroups.amount(target)?;
    let vms_swapped = cgroups.vms_swapped();
    let (sampled, mut gave) = {
        let now = Instant::now();
        let mut pace = reclaim.pace.lock().unwrap();
        pace.vms.retain(|path, _| cgroups.vms.iter().any(|vm| vm.path == *path));
        let mut gave = Vec::with_capacity(vms_swapped.len());
        for (vm, swapped) in cgroups.vms.into_iter().zip(vms_swapped) {
            let of = pace.vms.entry(vm.path.clone()).or_default();
            let gives = of.given.may_give(now, swapped as i64);
            gave.push((vm, of.sampled, gives));
        }
        (pace.sampled, gave)
    };
    let mut left = portion(rest, gave.iter().map(|(_, gave, _)| gave).sum(), sampled);
    // Those with the most of the coldest first: portions too small to ask for are rounded up, which
    // leaves none for the last.
    gave.sort_unstable_by_key(|(_, gave, _)| std::cmp::Reverse(*gave));
    for (vm, gave, gives) in gave.iter().filter(|(_, gave, _)| *gave > 0) {
        let portion = portion(rest, *gave, sampled).max(STEP_MIN).min(left);
        // Whether it gives it or not: nobody is asked for more in the place of one that doesn't.
        left -= portion;
        if !gives {
            continue;
        }
        let took = match reclaim.take(&vm.dir, portion.min(vm.share()), target) {
            Ok(Some(took)) => took,
            Ok(None) => continue,
            // It exited since, its cgroup with it (cgroupfs is outside the simulation).
            Err(_) if !vm.dir.exists() => continue,
            Err(refused) => return Err(refused),
        };
        let out = swapped(&vm.dir) as i64;
        let mut pace = reclaim.pace.lock().unwrap();
        let of = pace.vms.entry(vm.path.clone()).or_default();
        of.took = of.took.saturating_add(took.bytes);
        of.given.gave(Instant::now(), took, out);
    }
    Ok(Met(true))
}

#[cfg(all(target_os = "linux", not(madsim)))]
impl SharedReclaim {
    /// Takes `most` bytes at most of the cgroup at `dir`: none if the host lacks no more of
    /// `target`, or that is too little to ask for.
    fn take(&self, dir: &Path, most: u64, target: u64) -> Result<Option<Took>, String> {
        // What the host lacks now, and has of swap: a process that exits ends the shortage, and VMs
        // and the kernel's own reclaim fill the swap. Read with `asked` locked, so that a request
        // shows either there or as outstanding.
        let (bytes, swap) = {
            let mut asked = self.asked.lock().unwrap();
            let (available, swap) = host_memory()?;
            (asked.ask(Instant::now(), most, target, available, swap), swap)
        };
        if bytes == 0 {
            return Ok(None);
        }
        let file = dir.join("memory.reclaim");
        let asked = self.ask(&file, bytes);
        self.asked.lock().unwrap().answered(bytes);
        self.attempts.fetch_add(1, Ordering::Relaxed);
        let took = match asked {
            // The kernel says so only once it took `bytes` at least.
            Ok(()) => Took { bytes, met: true },
            // It took less, or was interrupted: what it took shows only in the swap filled since.
            Err(err) if matches!(err.raw_os_error(), Some(libc::EAGAIN | libc::EINTR)) => {
                let (_, after) = host_memory()?;
                Took { bytes: swap.free.saturating_sub(after.free).min(bytes), met: false }
            }
            Err(err) => return Err(format!("{}: {err}", file.display())),
        };
        self.refused.store(false, Ordering::Relaxed);
        if took.bytes > 0 {
            self.bytes.fetch_add(took.bytes, Ordering::Relaxed);
            self.pace.lock().unwrap().hold_until = Some(Instant::now() + HOLD);
        }
        Ok(Some(took))
    }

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

    /// Counts an error, and logs it as the first of its kind.
    fn refuse(&self, refused: &str) {
        self.errors.fetch_add(1, Ordering::Relaxed);
        if !self.refused.swap(true, Ordering::Relaxed) {
            log::warn!(
                "cladefsd: can't ask the kernel for the cold memory of the daemon and its VMs: \
                 {refused} (grant CAP_DAC_OVERRIDE and a writable {}, or give cladefsd's user the \
                 memory.reclaim of the cgroup over the daemon and its VMs, and of each VM's)",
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

    /// What a pass of `budget` asks for of `vms`.
    fn of(vms: impl IntoIterator<Item = VmCgroup>, budget: u64) -> u64 {
        amount(vms.into_iter().map(vm_share), budget)
    }

    /// The brake: only VMs known not to stall on memory add to what is asked for.
    #[test]
    fn a_vm_under_pressure_adds_nothing() {
        assert_eq!(of([calm(512 * MIB)], PASS_MAX), 64 * MIB);
        assert_eq!(of([calm(512 * MIB), pressed(100, 0)], PASS_MAX), 64 * MIB);
        assert_eq!(of([pressed(99, 0)], PASS_MAX), 64 * MIB);
        for busy in [pressed(100, 0), pressed(0, 1), VmCgroup { psi: None, ..calm(1 << 30) }] {
            assert_eq!(of([busy, busy], PASS_MAX), 0, "{busy:?}");
        }
    }

    #[test]
    fn a_pass_stays_within_its_bounds() {
        // Of the VM: its working set, and what it may swap.
        assert_eq!(of([calm(MIN_RESIDENT + STEP_MIN - 1)], PASS_MAX), 0);
        assert_eq!(of([calm(MIN_RESIDENT + STEP_MIN)], PASS_MAX), STEP_MIN);
        let limited = |room| VmCgroup { swap_room: Some(room), ..calm(1 << 30) };
        assert_eq!(of([limited(0)], PASS_MAX), 0);
        assert_eq!(of([limited(9 * MIB + 1)], PASS_MAX), 9 * MIB);
        // Of the pass, however many VMs or large: these never end.
        let endless = std::iter::repeat(calm(u64::MAX));
        assert_eq!(of(endless.clone(), PASS_MAX), PASS_MAX);
        assert_eq!(of(endless, 100 * MIB), 100 * MIB);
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

    /// Samples are taken while VMs are asked: neither sees in the host's memory what the other's
    /// request is still to take, and together they are to keep to the shortage, the swap's reserve
    /// and the most a second.
    #[test]
    fn requests_at_once_share_one_budget() {
        let now = Instant::now();
        let ask = |asked: &mut Asked, now, most, swap| asked.ask(now, most, 100 * MIB, 0, swap);
        // The shortage, of which nothing shows in the host's memory yet.
        let mut asked = Asked::default();
        assert_eq!(ask(&mut asked, now, 64 * MIB, SWAP), 64 * MIB);
        assert_eq!(ask(&mut asked, now, 64 * MIB, SWAP), 36 * MIB);
        assert_eq!(ask(&mut asked, now, 64 * MIB, SWAP), 0);
        asked.answered(36 * MIB);
        assert_eq!(ask(&mut asked, now, 64 * MIB, SWAP), 36 * MIB);
        // The swap's reserve.
        let mut asked = Asked::default();
        let nearly = HostSwap { free: SWAP.reserve() + 16 * MIB, ..SWAP };
        assert_eq!(ask(&mut asked, now, 16 * MIB, nearly), 16 * MIB);
        assert_eq!(ask(&mut asked, now, 16 * MIB, nearly), 0);
        // The most a second, answered or not, and the next second's.
        let mut asked = Asked::default();
        let mut second = |now| {
            let mut all = 0;
            for _ in 0..2 * PASS_MAX / STEP_MAX {
                let bytes = asked.ask(now, STEP_MAX, u64::MAX, 0, SWAP);
                asked.answered(bytes);
                all += bytes;
            }
            all
        };
        assert_eq!(second(now), PASS_MAX);
        assert_eq!(second(now + INTERVAL - Duration::from_millis(1)), 0);
        assert_eq!(second(now + INTERVAL), PASS_MAX);
    }

    /// Reclaim ends past where the host stops being full, not at it: whatever the daemon holds, a
    /// host brought to the target takes VMs again, and does so still with a little less.
    #[test]
    fn a_host_brought_to_the_target_is_not_full() {
        use crate::governor::{HostMemory, MemoryBounds};
        let full = |headroom: u64, floor, held, host_available| {
            let host = HostMemory { total: u64::MAX, available: host_available };
            let bounds = MemoryBounds { ceiling: u64::MAX, memory: u64::MAX, headroom, floor };
            crate::governor::allowance(held, host, &bounds, true).full
        };
        for headroom in [0, 1, 64 * MIB, 1 << 30, 16 << 30] {
            for floor in [SLAB, 1531 * MIB + 5, 8 << 30] {
                for held in [0, floor / 2, floor, floor + floor / 4, floor * 3] {
                    let watermark = watermark(headroom, floor, held);
                    let target = target(watermark);
                    assert!(target - STEP_MIN > watermark, "a pass ends within {STEP_MIN} of it");
                    assert!(!full(headroom, floor, held, watermark), "{headroom} {floor} {held}");
                    if held < floor {
                        assert!(full(headroom, floor, held, watermark - 1));
                    }
                }
            }
        }
    }

    /// Of what counters read one after another say, whatever they do meanwhile.
    #[test]
    fn portions_are_of_the_rest_and_no_more() {
        assert_eq!(portion(496 * MIB, 4 * MIB, 16 * MIB), 124 * MIB);
        assert_eq!(portion(496 * MIB, 0, 16 * MIB), 0);
        assert_eq!(portion(496 * MIB, 0, 0), 0);
        assert_eq!(portion(496 * MIB, 17, 16), 496 * MIB);
        assert_eq!(portion(u64::MAX, u64::MAX, u64::MAX), u64::MAX);
    }

    #[test]
    fn what_gives_no_cold_memory_is_put_off_longer_each_time() {
        let (mut put_off, mut now) = (PutOff::default(), Instant::now());
        for seconds in [2, 4, 8, 16, 32, 32] {
            assert!(!put_off.is_on(now), "before {seconds} s");
            put_off.longer(now);
            now += Duration::from_secs(seconds);
            assert!(put_off.is_on(now - Duration::from_millis(1)), "within {seconds} s");
        }
        put_off.end();
        put_off.longer(now);
        assert!(!put_off.is_on(now + PUT_OFF_MIN));
    }

    /// The kernel meets a request with memory in use too, which is back by the next pass: on a host
    /// of 98 VMs with nothing cold left it did, each second for as long as it was asked
    /// (2026-12-25).
    #[test]
    fn a_vm_that_takes_back_what_it_gave_is_left_alone() {
        const MIB: i64 = self::MIB as i64;
        let (mut given, mut now, mut out) = (Given::default(), Instant::now(), -100 * MIB);
        let gives = |mib: u64, met: bool| Took { bytes: mib * self::MIB, met };
        // Asks it for 8 MiB each second for `seconds`, of which it has `back` MiB back by the next:
        // how many times it was asked.
        let mut asked = |given: &mut Given, seconds: u64, back: i64| {
            let mut asked = 0;
            for _ in 0..seconds {
                if given.may_give(now, out) {
                    given.gave(now, gives(8, true), out + 8 * MIB);
                    out += (8 - back) * MIB;
                    asked += 1;
                }
                now += INTERVAL;
            }
            asked
        };
        // Half of it back is worth it, more is not: asked at 0 s, and seen to have been in use a
        // second after, again 2, 4, 8, 16 and 32 s after that.
        assert_eq!(asked(&mut given, 10, 0), 10);
        assert_eq!(asked(&mut given, 10, 4), 10);
        assert_eq!(asked(&mut given, 68, 5), 6);
        // Cold again, it gives each second once that wait is over.
        assert_eq!(asked(&mut given, 40, 0), 8);
        // What it uses again long after says nothing: it was cold for as long.
        given.gave(now, gives(8, true), 8 * MIB);
        assert!(given.may_give(now + TELLS, 0));
        // Nor is one asked again at once that gave less than it was asked for.
        given.gave(now, gives(4, false), 8 * MIB);
        assert!(!given.may_give(now + INTERVAL, 8 * MIB));
    }
}
