// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the daemon's memory as a page cache (TASK-358): as Linux's page cache, it has no size
//! of its own, but takes whatever of the host's memory is free, and gives it back as others need
//! it. Under DAX, the daemon's memory is a guest's only cache of its files, and cladefs is the only
//! thing on its hosts: memory left free is memory wasted.
//!
//! A thread looks at the host's memory every [`INTERVAL`]: what is available to the daemon, the
//! host's (`MemAvailable`) or, if less, its cgroups', each ancestor's limit less what it holds
//! but could reclaim. The daemon may hold what it holds and that, less a headroom left for VMs'
//! memory to grow into between looks and for the host ([`headroom`]). It sets the limit on every
//! tenant's memory together to that ([`super::memory::govern`]); held past it, the daemon evicts at
//! once, each tenant first down to its share of it by weight ([`shares`]), then any, least recently
//! used first. cladefs: what it holds counts the parts of segments its cells pack as they fill,
//! held until their framings, which it lets go of first, before any tenant's page: derived, their
//! framings read them back (`super::memory::held_parts`, TASK-400).
//!
//! cladefs: never less than a floor ([`floor`], board 5662). Under DAX the daemon's pages are its
//! guests' page cache: squeezed below what their windows use, every fault evicts another's page,
//! and at the last finds none, which killed the VMs faulting (cells-per-host-dax at 159 VMs, the
//! daemon's limit down to a few chunks). So the governor keeps the floor whatever the host leaves,
//! and says the host is full while the room for the daemon is under it ([`full`]): the daemon then
//! refuses to make cells (`CreateCell`, `ForkCell`), so that the VM manager places no VM more here,
//! and what more the guests already running take comes out of the host's own headroom. And a
//! page-in finding no page waits for one rather than fails (`crate::cache`,
//! `HostSlabs::room_may_come`).
//!
//! cladefs: which memory is cold, of the cache and of the VMs' own RAM, the kernel says, the only
//! one to see both used: as the host runs short, the governor asks it for the coldest, of them all
//! together and of each VM ([`reclaim`]), which goes to swap, in zram alone ([`swap`]); and a part
//! of the cache half swapped out it evicts for good, as its bytes are kept elsewhere
//! (`spawn_cold_harvest`).
//!
//! cladefs: `[memory].bytes` is a ceiling, never a way around the governor (hotbed board 20029): the
//! daemon may hold that much at most, and less as the host runs short, as without it. Only what a
//! page-in finding no page does differs: at the ceiling it fails, as nothing it could wait for
//! comes; below it, it waits for the host's memory ([`memory`]). The bounds of the daemon's work
//! are scaled to what it may have, whatever set that ([`MemoryBounds::memory`], board 17698).
//!
//! cladefs: the host's disk, governed alike (backlog doc-22, TASK-539.9): each filesystem the
//! daemon keeps cells or its part cache on, a disk (`bucket_cell::host_disk`), is the daemon's but
//! for a headroom ([`disk_headroom`]), and no more than `[disk].cap` of all of them
//! together, if that is set. Its cells come first; the part cache takes what they leave, evicted at
//! once as they need it; then, its cells near the allowance ([`pressured`]), their uploaders are
//! urged, and past it their guests' writes refused. The policy is here, its look at the disks in
//! `super::disk`.

pub mod cgroup;
pub mod reclaim;
pub mod swap;

use crate::Daemon;
use crate::memory;
use cladefs_core::slabs::SLAB;
use reclaim::HostSwap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// How often the governor looks at the host's memory.
pub const INTERVAL: Duration = Duration::from_millis(100);

/// The memory governor's settings, TOML's `[memory]` (board 15645).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryGovernorConfig {
    /// The most the daemon's caches may hold, whatever the host has free, in whole slabs (`None` =
    /// all of the host's memory).
    pub ceiling: Option<u64>,
    /// Free memory headroom left for VMs and host (`None` = `max(limit / 16, 1 GiB)`, capped at
    /// `limit / 2`).
    pub headroom: Option<u64>,
    /// Minimum working-set floor kept before declaring the host full (`None` = an eighth of what
    /// the host and the daemon's cgroups let it have, or the ceiling if less).
    pub floor: Option<u64>,
    /// Whether the cgroup over the daemon and its VMs, and each VM's, is delegated to `cladefsd`'s
    /// user, who may then write their `memory.reclaim` without `CAP_DAC_OVERRIDE` ([`reclaim`]).
    pub vm_cgroup_delegated: bool,
}

impl MemoryGovernorConfig {
    /// Builds a [`MemoryGovernorConfig`] from the TOML `[memory]` section.
    pub fn from_toml(cfg: &cladefs_config::MemoryConfig) -> Self {
        Self {
            ceiling: cfg.bytes.map(cladefs_config::ByteSize::bytes),
            headroom: cfg.headroom.map(cladefs_config::ByteSize::bytes),
            floor: cfg.floor.map(cladefs_config::ByteSize::bytes),
            vm_cgroup_delegated: cfg.vm_cgroup_delegated.unwrap_or(false),
        }
    }
}

/// What the governor holds a daemon to on its host, for the daemon's life: worked out once, from
/// [`MemoryGovernorConfig`] and the host's memory, for the boot, the doctor and `--setup-host`
/// alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryBounds {
    /// The most the daemon's caches may hold, whatever the host has free: `[memory].bytes`, or all
    /// of the host's memory, if less or if that is unset; in whole slabs.
    pub ceiling: u64,
    /// The memory the daemon may have: the least of the ceiling, the host's memory and the
    /// daemon's cgroups' limits ([`limit`]), in whole slabs. The bounds of its work beside its caches, its uploads'
    /// memory and its cells' dirty pages, are scaled to it as it boots
    /// (`local_cell::upload::default_upload_memory_for`, `local_cell::pages::Options::within`,
    /// board 17698); the rest of its work keeps its own, as the headroom takes them
    /// (`crate::process::AnonBudget`).
    pub memory: u64,
    /// What it leaves free of the memory available to it, for VMs' memory to grow into between
    /// looks and for the host's own ([`headroom_for`], board 8357): of the host's memory, whatever
    /// the ceiling, as it is the host's.
    pub headroom: u64,
    /// The least it leaves the daemon ([`floor_for`]), within [`Self::memory`]; and so how early it
    /// finds the host full and reclaims cold memory ([`allowance`], [`reclaim::watermark`]): by
    /// default as early with a ceiling as without, unless the ceiling is under it.
    pub floor: u64,
}

impl MemoryBounds {
    /// The bounds `cfg` gives on this host.
    #[cfg(not(madsim))]
    pub fn on_this_host(cfg: MemoryGovernorConfig) -> Result<Self, String> {
        let host = host_memory().map_err(|err| format!("reading the host's memory: {err}"))?;
        Self::of(cfg, host.total, limit(host.total))
    }

    /// The bounds `cfg` gives on a simulated host, whose memory goes by the ceiling ([`simulated`]).
    #[cfg(madsim)]
    pub fn on_this_host(cfg: MemoryGovernorConfig) -> Result<Self, String> {
        let ceiling = cfg.ceiling.ok_or("a simulated host is given its memory ([memory].bytes)")?;
        let total = simulated::total(ceiling);
        Self::of(cfg, total, total)
    }

    /// The bounds `cfg` gives on a host of `total` bytes of memory, of which the daemon's cgroups
    /// let it have `limit`; refused if they contradict each other.
    pub fn of(cfg: MemoryGovernorConfig, total: u64, limit: u64) -> Result<Self, String> {
        let whole = total / SLAB * SLAB;
        let ceiling = match cfg.ceiling {
            Some(bytes) if bytes < SLAB || !bytes.is_multiple_of(SLAB) => {
                return Err(format!("[memory].bytes is whole slabs of {SLAB} bytes, not {bytes}"));
            }
            Some(bytes) => bytes.min(whole),
            None => whole,
        };
        let memory = ceiling.min(limit) / SLAB * SLAB;
        let floor = match cfg.floor {
            Some(_) => floor_for(memory, cfg.floor),
            // The host's: what its VMs share of the cache goes by the host, not by the ceiling. By
            // the ceiling, a host of 6 GiB with one of 1.5 found itself full, and began to reclaim,
            // 0.7 GiB later than without: the next VMs' start ran it out of memory (2026-12-27).
            None => floor_for(limit, None).min(memory).max(SLAB),
        };
        if floor > memory {
            return Err(format!(
                "[memory].floor, {floor} bytes, is over the memory the daemon may have, {memory} \
                 bytes (the least of [memory].bytes, the host's memory and its cgroups' memory.max)"
            ));
        }
        Ok(Self { ceiling, memory, headroom: headroom_for(limit, cfg.headroom), floor })
    }
}

/// What the governor leaves free of the memory available to the daemon: `[memory].headroom` bytes,
/// `set`, or a sixteenth of the memory its host and cgroups let it have, `limit` ([`limit`]), 1 GiB
/// at least and half of `limit` at most.
pub fn headroom_for(limit: u64, set: Option<u64>) -> u64 {
    set.unwrap_or_else(|| (limit / 16).max(1 << 30).min(limit / 2))
}

/// Computes the memory governor's minimum working-set floor for `limit`, rounded down to whole
/// slabs (at least one slab).
pub fn floor_for(limit: u64, set: Option<u64>) -> u64 {
    let bytes = set.unwrap_or(limit / 8);
    (bytes / SLAB * SLAB).max(SLAB)
}

pub fn headroom_of(limit: u64, set: Option<&str>) -> Result<u64, String> {
    match set {
        Some(bytes) if !bytes.is_empty() => bytes
            .parse()
            .map(|b| headroom_for(limit, Some(b)))
            .map_err(|_| format!("memory.headroom is bytes, not {bytes:?}")),
        _ => Ok(headroom_for(limit, None)),
    }
}

/// cladefs: the least the governor leaves the daemon's memory, however little the host has left:
/// `[memory].floor` bytes, or an eighth of the memory the daemon may have, `limit`
/// ([`limit`]), in whole slabs (one slab at least).
pub fn floor_of(limit: u64, set: Option<&str>) -> Result<u64, String> {
    let bytes = match set {
        Some(bytes) if !bytes.is_empty() => {
            Some(bytes.parse().map_err(|_| format!("memory.floor is bytes, not {bytes:?}"))?)
        }
        _ => None,
    };
    Ok(floor_for(limit, bytes))
}

/// The memory the host and the daemon's cgroups let it have: the host's, `total`, or, if less, the
/// least limit of its cgroups (memory.max, its own and each ancestor's).
#[cfg(target_os = "linux")]
pub fn limit(total: u64) -> u64 {
    // Reading Linux procfs/cgroup memory limits runs outside the simulation.
    let Ok(cgroups) = std::fs::read_to_string("/proc/self/cgroup") else { return total };
    let Some(path) = cgroups.lines().find_map(|line| line.strip_prefix("0::")) else {
        return total;
    };
    let mut dir = std::path::Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/'));
    let mut limit = total;
    loop {
        // Unread: a cgroup with no memory controller, which limits nothing (outside the simulation).
        let max = std::fs::read_to_string(dir.join("memory.max")).ok();
        // max, unlimited, is no number: no limit here.
        if let Some(max) = max.and_then(|max| max.trim().parse::<u64>().ok()) {
            limit = limit.min(max);
        }
        if !dir.pop() || dir == std::path::Path::new("/sys/fs") {
            return limit;
        }
    }
}

/// The memory the host lets the daemon have: all of it (macOS has no cgroups).
#[cfg(target_os = "macos")]
pub fn limit(total: u64) -> u64 {
    total
}

/// cladefs: the memory governor's state, owned by [`Daemon`].
#[derive(Default)]
pub(super) struct State {
    /// What the governor holds the daemon to, once it started ([`start_on`]).
    bounds: std::sync::OnceLock<MemoryBounds>,
    sustained: std::sync::Mutex<Sustained>,
    full: AtomicBool,
    pressured: AtomicBool,
    thrashing: AtomicBool,
    disk_reclaim_pressured: AtomicBool,
    fulls: AtomicU64,
    target: AtomicU64,
    refaults_per_sec: AtomicU64,
    psi_some_avg10_bps: AtomicU64,
    psi_full_avg10_bps: AtomicU64,
    kernel_cold_harvested_bytes: AtomicU64,
    #[cfg(all(target_os = "linux", not(madsim)))]
    cold_harvest_busy: AtomicBool,
    reclaim: reclaim::SharedReclaim,
}

/// cladefs: whether `daemon`'s host is full: the room the governor last found for the daemon's
/// memory was under its floor ([`allowance`]), so that the daemon makes no cell more (board 5662).
pub(super) fn full_on(daemon: &Daemon) -> bool {
    daemon.governor.full.load(Ordering::Relaxed)
}

/// The most `daemon`'s governor ever allows it ([`MemoryBounds::ceiling`]): no bound before it
/// starts.
pub(super) fn ceiling_on(daemon: &Daemon) -> u64 {
    daemon.governor.bounds.get().map_or(u64::MAX, |bounds| bounds.ceiling)
}

/// Whether speculative `ExtentCache` lookahead (e.g. `BlockDevice` sequential node lookahead,
/// board 15559) is permitted on `daemon`: immediately suppressed whenever the memory governor
/// reports full, pressured, or refault-thrashing.
#[cfg_attr(any(not(target_os = "linux"), madsim), allow(dead_code, reason = "used only on Linux"))]
pub(crate) fn lookahead_allowed_on(daemon: &Daemon) -> bool {
    let g = &daemon.governor;
    !g.full.load(Ordering::Relaxed)
        && !g.pressured.load(Ordering::Relaxed)
        && !g.thrashing.load(Ordering::Relaxed)
}

/// Free-memory watermark below which disk private-page reclaim triggers for a host or cgroup with
/// total limit `limit` bytes: one eighth of `limit`, at least 256 MiB and at most half of `limit`
/// (board 15816).
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
#[cfg_attr(any(not(target_os = "linux"), madsim), allow(dead_code, reason = "used only on Linux"))]
pub(crate) fn disk_reclaim_watermark(limit: u64) -> u64 {
    (limit / 8).max(256 << 20).min(limit / 2)
}

/// Whether the governor last found the host short enough of memory to reclaim `F_DISK` private pages
/// (board 15816, board 16619): by the host's raw `MemAvailable` against
/// [`governed_disk_reclaim_watermarks`] and host-wide fullness, ignoring soft
/// `ReclaimMode::IdleOnly` cache dips and `cladefsd`'s own cgroup cap on a spacious host.
#[cfg_attr(any(not(target_os = "linux"), madsim), allow(dead_code, reason = "used only on Linux"))]
pub(crate) fn disk_reclaim_pressured_on(daemon: &Daemon) -> bool {
    daemon.governor.disk_reclaim_pressured.load(Ordering::Relaxed)
}

/// Whether the VM process `pid` resides in a cgroup v2 hierarchy with a finite `memory.max` whose
/// remaining reclaimable room (`memory.max - memory.current + inactive_file`) has fallen below
/// [`disk_reclaim_watermark`] (board 15816). Prevents per-VM or container cgroup OOM even when the
/// physical host has ample free RAM, including containers running inside a private cgroup namespace
/// where `/proc/<pid>/cgroup` reports `0::/` (review 461 #2934).
#[cfg(all(target_os = "linux", not(madsim)))]
pub(crate) fn pid_cgroup_pressured(pid: libc::pid_t) -> bool {
    // Missing/unreadable `/proc/<pid>/cgroup` (e.g. exiting peer or non-cgroup2 host): defer to
    // host-level pressure check rather than stalling teardown (procfs runs outside the simulation).
    let Ok(cgroups) = std::fs::read_to_string(format!("/proc/{pid}/cgroup")) else {
        return false;
    };
    let Some(path) = cgroup::path_of(&cgroups) else {
        return false;
    };
    cgroup::up_from(path).any(|dir| {
        let limited = cgroup::max_and_room(&dir);
        limited
            .is_ok_and(|limit| limit.is_some_and(|(max, room)| room < disk_reclaim_watermark(max)))
    })
}

#[cfg(all(target_os = "linux", madsim))]
#[allow(dead_code, reason = "stub matches non-madsim Linux pid_cgroup_pressured signature")]
pub(crate) fn pid_cgroup_pressured(_pid: libc::pid_t) -> bool {
    false
}

/// cladefs: whether the process's default daemon's host is full.
#[cfg(not(madsim))]
pub fn full() -> bool {
    full_on(Daemon::process())
}

/// cladefs: what the governor last found and did, for the daemon's metrics and `GetStats`
/// (board 8565): whether the host is full ([`full`]); whether the daemon is under memory pressure;
/// whether its extent cache is actively refault-thrashing; how often the host became full; the
/// floor it keeps and the raw headroom-adjusted target allowance (0 until the governor starts);
/// the current 1-second DAX part refault rate; and the last observed memory PSI averages in basis
/// points (hundredths of a percent).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Governed {
    /// Whether the host is full.
    pub full: bool,
    /// Whether the daemon is under memory pressure (holding past target, cgroup PSI pressured, or
    /// thrashing).
    pub pressured: bool,
    /// Whether the extent cache is actively refault-thrashing (recently evicted parts faulting
    /// back in rapidly).
    pub thrashing: bool,
    /// How often the host became full.
    pub fulls: u64,
    /// The floor the governor keeps the daemon's memory at, 0 until it starts.
    pub floor: u64,
    /// The governor's headroom-adjusted target allowance, 0 until it starts.
    pub target: u64,
    /// Current 1-second sliding-window DAX part refault rate (parts/sec).
    pub refaults_per_sec: u64,
    /// Last observed memory PSI `some avg10` in basis points (`0..=10_000`, 0 if unavailable).
    pub psi_some_avg10_bps: u64,
    /// Last observed memory PSI `full avg10` in basis points (`0..=10_000`, 0 if unavailable).
    pub psi_full_avg10_bps: u64,
    /// Total bytes of the cache's parts evicted once the kernel had swapped half of them out as
    /// cold.
    pub kernel_cold_harvested_bytes: u64,
    /// Total bytes of cold memory, the daemon's and its VMs', the kernel took as asked
    /// ([`reclaim`]).
    pub vm_reclaim_bytes: u64,
    /// Total requests for it (`memory.reclaim` writes).
    pub vm_reclaim_attempts: u64,
    /// Total of those the kernel refused, rather than met in part.
    pub vm_reclaim_errors: u64,
}

/// cladefs: what `daemon`'s governor last found and did ([`Governed`]).
pub(super) fn governed_on(daemon: &Daemon) -> Governed {
    Governed {
        full: full_on(daemon),
        pressured: daemon.governor.pressured.load(Ordering::Relaxed),
        thrashing: daemon.governor.thrashing.load(Ordering::Relaxed),
        fulls: daemon.governor.fulls.load(Ordering::Relaxed),
        floor: daemon.governor.bounds.get().map_or(0, |bounds| bounds.floor),
        target: daemon.governor.target.load(Ordering::Relaxed),
        refaults_per_sec: daemon.governor.refaults_per_sec.load(Ordering::Relaxed),
        psi_some_avg10_bps: daemon.governor.psi_some_avg10_bps.load(Ordering::Relaxed),
        psi_full_avg10_bps: daemon.governor.psi_full_avg10_bps.load(Ordering::Relaxed),
        kernel_cold_harvested_bytes: daemon
            .governor
            .kernel_cold_harvested_bytes
            .load(Ordering::Relaxed),
        vm_reclaim_bytes: daemon.governor.reclaim.bytes.load(Ordering::Relaxed),
        vm_reclaim_attempts: daemon.governor.reclaim.attempts.load(Ordering::Relaxed),
        vm_reclaim_errors: daemon.governor.reclaim.errors.load(Ordering::Relaxed),
    }
}

/// cladefs: what the process's default daemon's governor last found and did ([`Governed`]).
#[cfg(not(madsim))]
pub fn governed() -> Governed {
    governed_on(Daemon::process())
}

/// The host's memory, as the daemon may use it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostMemory {
    /// All of it.
    pub total: u64,
    /// What is available to the daemon now: free, or reclaimable, the host's and its cgroups'.
    pub available: u64,
}

/// Linux Pressure Stall Information (PSI) for memory (`/proc/pressure/memory` or a cgroup's
/// `memory.pressure`): `some` and `full` 10-second averages in basis points (hundredths of a
/// percent, so `12.34%` is `1234`), and cumulative stall microseconds (`total=`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryPressure {
    /// `some avg10` in basis points (`0..=10_000`).
    pub some_avg10_bps: u32,
    /// `full avg10` in basis points (`0..=10_000`).
    pub full_avg10_bps: u32,
    /// Cumulative `some` stall microseconds (`total=`).
    pub some_total_us: u64,
    /// Cumulative `full` stall microseconds (`total=`).
    pub full_total_us: u64,
}

/// One governor observation of the host's and daemon's cgroup memory and PSI pressure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemorySample {
    /// Host total and effective available memory (`min(MemAvailable, cgroup_available)`).
    pub host: HostMemory,
    /// Raw host-wide `/proc/meminfo` `MemAvailable` in bytes (without clamping to `cladefsd`'s
    /// own cgroup `memory.max`). Shared reclaim triggers only from raw host shortage, never
    /// because `cladefsd`'s own cgroup limit is tight.
    pub host_available: u64,
    /// Room remaining inside the daemon's own limited cgroup(s) (`memory.max - memory.current +
    /// inactive_file`), if any ancestor sets a finite `memory.max`. Tracked separately from
    /// host-wide `MemAvailable` because exhausting own-cgroup room triggers `cladefsd`'s own OOM
    /// killer regardless of sibling VMs.
    pub cgroup_available: Option<u64>,
    /// Host-wide `/proc/pressure/memory`, if available.
    pub host_psi: Option<MemoryPressure>,
    /// Own non-root cgroup `memory.pressure`, if available. Measures reclaim stalls experienced by
    /// `cladefsd` itself without sibling VM cgroups' `memory.high` throttling propagating into
    /// `/proc/pressure/memory`.
    pub cgroup_psi: Option<MemoryPressure>,
    /// The host's swap.
    pub swap: HostSwap,
}

/// The host's memory now (Linux: /proc/meminfo, and the daemon's cgroups').
#[cfg(target_os = "linux")]
pub fn host_memory() -> std::io::Result<HostMemory> {
    Ok(memory_sample()?.host)
}

/// The host's and daemon cgroup's memory and PSI pressure now (Linux).
#[cfg(target_os = "linux")]
pub fn memory_sample() -> std::io::Result<MemorySample> {
    // Reading Linux /proc/meminfo and /proc/self/cgroup runs outside the simulation.
    let meminfo = std::fs::read_to_string("/proc/meminfo")?;
    let (total, host_available) = meminfo_of(&meminfo).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "/proc/meminfo: no MemTotal, MemAvailable",
        )
    })?;
    let swap = HostSwap::of(&meminfo);
    // Reading Linux /proc/self/cgroup runs outside the simulation.
    let cgroups = std::fs::read_to_string("/proc/self/cgroup")?;
    let mut cgroup_available: Option<u64> = None;
    let mut cgroup_psi: Option<MemoryPressure> = None;
    if let Some(path) = cgroup::path_of(&cgroups) {
        // The root's is the whole host's.
        if !path.is_empty() {
            cgroup_psi = read_psi(&cgroup::dir(path).join("memory.pressure"));
        }
        for dir in cgroup::up_from(path) {
            if let Some(room) = cgroup::room(&dir)? {
                cgroup_available = Some(cgroup_available.map_or(room, |best| best.min(room)));
            }
        }
    }
    let host_psi = read_psi(std::path::Path::new("/proc/pressure/memory"));
    let available = host_available.min(cgroup_available.unwrap_or(u64::MAX));
    Ok(MemorySample {
        host: HostMemory { total, available },
        host_available,
        cgroup_available,
        host_psi,
        cgroup_psi,
        swap,
    })
}

/// Reads and parses a Linux PSI file (`/proc/pressure/memory` or `<cgroup>/memory.pressure`).
/// Missing or unsupported PSI (kernels without `CONFIG_PSI`) returns `None`.
#[cfg(target_os = "linux")]
pub(crate) fn read_psi(path: &std::path::Path) -> Option<MemoryPressure> {
    // Missing or unsupported PSI on kernels without CONFIG_PSI (or restricted cgroups): fall back
    // to watermark-based governance rather than failing the governor tick (outside the simulation).
    let text = std::fs::read_to_string(path).ok()?;
    psi_of(&text)
}

/// The host's memory now (macOS: what it says is available, `kern.memorystatus_level`).
#[cfg(target_os = "macos")]
pub fn host_memory() -> std::io::Result<HostMemory> {
    let total = sysctl_u64(c"hw.memsize")?;
    // cladefs: the share of it macOS says is available (`kern.memorystatus_level`, a percentage:
    // what its memory pressure is reckoned from), its inactive and purgeable pages among it, which
    // the kernel takes back as it needs. Free and speculative pages alone, as before, said a busy
    // Mac's memory was full, its daemon making no cell more (board 13065).
    let level = sysctl_u64(c"kern.memorystatus_level")?.min(100);
    Ok(HostMemory { total, available: total / 100 * level })
}

/// The host's memory sample on macOS (no cgroups or Linux PSI).
#[cfg(target_os = "macos")]
pub fn memory_sample() -> std::io::Result<MemorySample> {
    let host = host_memory()?;
    Ok(MemorySample {
        host,
        host_available: host.available,
        cgroup_available: None,
        host_psi: None,
        cgroup_psi: None,
        swap: HostSwap::default(),
    })
}

#[cfg(target_os = "macos")]
fn sysctl_u64(name: &std::ffi::CStr) -> std::io::Result<u64> {
    let mut value = [0u8; 8];
    let mut len = value.len();
    // SAFETY: a sysctl read into `value`, of `len` bytes, which it says how many it filled.
    let read = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if read != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(match len {
        4 => u32::from_ne_bytes(value[..4].try_into().unwrap()).into(),
        _ => u64::from_ne_bytes(value),
    })
}

/// Parses Linux PSI memory pressure text (`/proc/pressure/memory` or `<cgroup>/memory.pressure`).
/// Returns `None` if no valid `some` line is present; a missing `full` line defaults its fields to
/// zero.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn psi_of(text: &str) -> Option<MemoryPressure> {
    let parse_line = |prefix: &str| -> Option<(u32, u64)> {
        let rest = text.lines().find_map(|line| line.strip_prefix(prefix))?;
        let mut avg10: Option<u32> = None;
        let mut total: Option<u64> = None;
        for token in rest.split_whitespace() {
            if let Some(value) = token.strip_prefix("avg10=") {
                avg10 = Some(parse_pct_bps(value)?);
            } else if let Some(value) = token.strip_prefix("total=") {
                // Malformed PSI field: ignore this line.
                total = Some(value.parse().ok()?);
            }
        }
        Some((avg10?, total?))
    };
    let (some_avg10_bps, some_total_us) = parse_line("some ")?;
    let (full_avg10_bps, full_total_us) = parse_line("full ").unwrap_or((0, 0));
    Some(MemoryPressure { some_avg10_bps, full_avg10_bps, some_total_us, full_total_us })
}

/// Parses a non-negative PSI percentage string (e.g. `"12.34"`, `"0.5"`, `"100.00"`) into basis
/// points (`0..=10_000`), rejecting values outside `0..=100.00` or containing non-digits.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn parse_pct_bps(value: &str) -> Option<u32> {
    let (whole_str, frac_str) = match value.split_once('.') {
        Some((w, f)) => (w, f),
        None => (value, ""),
    };
    if whole_str.is_empty() || !whole_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if !frac_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // Malformed or overflowing integer percentage: reject.
    let whole: u32 = whole_str.parse().ok()?;
    if whole > 100 {
        return None;
    }
    let frac_bytes = frac_str.as_bytes();
    let d1 = frac_bytes.first().map_or(0u32, |b| u32::from(b.saturating_sub(b'0')));
    let d2 = frac_bytes.get(1).map_or(0u32, |b| u32::from(b.saturating_sub(b'0')));
    let frac = d1.checked_mul(10)?.checked_add(d2)?;
    let bps = whole.checked_mul(100)?.checked_add(frac)?;
    (bps <= 10_000).then_some(bps)
}

/// /proc/meminfo's MemTotal and MemAvailable, in bytes.
pub fn meminfo_of(meminfo: &str) -> Option<(u64, u64)> {
    let field = |name: &str| {
        let line = meminfo.lines().find_map(|line| line.strip_prefix(name))?;
        // Not a number: not the field.
        let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
        Some(kib * 1024)
    };
    Some((field("MemTotal:")?, field("MemAvailable:")?))
}

/// /proc/meminfo's `SwapFree:` in bytes (0 if absent or unparseable).
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn swap_free_of(meminfo: &str) -> u64 {
    meminfo_field(meminfo, "SwapFree:").unwrap_or(0)
}

/// /proc/meminfo's `SwapTotal:` in bytes (0 if absent or unparseable).
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn swap_total_of(meminfo: &str) -> u64 {
    meminfo_field(meminfo, "SwapTotal:").unwrap_or(0)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn meminfo_field(meminfo: &str, name: &str) -> Option<u64> {
    let line = meminfo.lines().find_map(|line| line.strip_prefix(name))?;
    // Malformed meminfo value: treat as absent.
    let kib = line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()?;
    Some(kib.saturating_mul(1024))
}

/// Whether `/sys/kernel/mm/lru_gen/enabled` reports MGLRU enabled (non-zero hex `0x...` or
/// decimal mask).
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn mglru_enabled_of(raw: &str) -> bool {
    let trimmed = raw.trim();
    let parsed =
        if let Some(hex) = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")) {
            // Malformed hex mask: treat MGLRU as disabled.
            u64::from_str_radix(hex, 16).ok()
        } else {
            // Malformed decimal mask: treat MGLRU as disabled.
            trimmed.parse::<u64>().ok()
        };
    parsed.is_some_and(|mask| mask != 0)
}

/// Whether `/proc/self/status` `CapEff:` includes `CAP_DAC_OVERRIDE` (bit 1), required to write
/// the `memory.reclaim` of a cgroup another user owns ([`reclaim`]).
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn has_cap_dac_override(proc_status: &str) -> bool {
    const CAP_DAC_OVERRIDE_BIT: u64 = 1 << 1;
    let Some(hex) = proc_status.lines().find_map(|line| line.strip_prefix("CapEff:")) else {
        return false;
    };
    // Malformed capability bitmask: treat capability as absent.
    u64::from_str_radix(hex.trim(), 16).ok().is_some_and(|mask| mask & CAP_DAC_OVERRIDE_BIT != 0)
}

/// Minimum interval between harvests of the cache's parts the kernel swapped out.
#[cfg(all(target_os = "linux", not(madsim)))]
const COLD_HARVEST_INTERVAL: Duration = Duration::from_secs(5);

/// The most parts a harvest looks at, going on where the last left off: a `cachestat(2)` each, of
/// some 9 µs (measured on ubu1, 2026-12-24), so a third of a second for a cache of 32 GiB.
#[cfg(all(target_os = "linux", not(madsim)))]
const COLD_HARVEST_PARTS: usize = 32 << 10;

/// The most bytes a harvest evicts, each part unmapped from every VM process that maps it: the rest
/// stays in zram for the next.
#[cfg(all(target_os = "linux", not(madsim)))]
const COLD_HARVEST_MAX_BYTES: u64 = 512 << 20;

/// What the daemon may hold: its `bytes`, and whether the host is `full`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Allowance {
    /// What the daemon may hold, its floor at least.
    pub bytes: u64,
    /// Whether the host is full: the room for the daemon under its floor.
    pub full: bool,
}

/// The room for the daemon under which a host found full, its room under `floor`, is so still: a
/// quarter more, so that one at its edge doesn't refuse and take cells by turns (board 5662).
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn full_until(floor: u64) -> u64 {
    floor.saturating_add(floor / 4)
}

/// What the daemon may hold, holding `held`, of `host`, within `bounds`: what leaves the headroom,
/// the floor at least and the ceiling at most, in whole slabs. cladefs: and whether the host is
/// full, the room under the floor, whatever the ceiling, `was` it as the last look found it
/// ([`full_until`]).
pub fn allowance(held: u64, host: HostMemory, bounds: &MemoryBounds, was: bool) -> Allowance {
    let room = (held + host.available).saturating_sub(bounds.headroom);
    let full = match was {
        true => room < full_until(bounds.floor),
        false => room < bounds.floor,
    };
    Allowance { bytes: room.max(bounds.floor).min(bounds.ceiling) / SLAB * SLAB, full }
}

/// Each tenant's share of `target` bytes by its weight, of `tenants`' (ID, weight): what it keeps
/// under pressure while it uses it. A tenant of weight 0 has none.
pub fn shares(target: u64, tenants: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let total: u128 = tenants.iter().map(|(_, weight)| u128::from(*weight)).sum();
    tenants
        .iter()
        .map(|&(tenant, weight)| {
            let share = match total {
                0 => 0,
                total => (u128::from(target) * u128::from(weight) / total) as u64,
            };
            (tenant, share)
        })
        .collect()
}

/// Starts `daemon`'s memory governor on its runtime for the rest of the daemon's life, the host's
/// support for it checked by the doctor first, which refuses to start the daemon without it
/// ([`governed_checks`], board 14217), rather than silently degrading to a broken split-brain
/// configuration.
/// cladefs: a supervised service on the daemon's runtime ([`super::run::service`]), as its shrinks
/// wait for the pages they evict holding no thread (board 2946).
pub(super) fn start_on(daemon: &Arc<Daemon>, bounds: MemoryBounds) -> Result<(), String> {
    daemon.governor.bounds.set(bounds).map_err(|_| "the memory governor started already")?;
    // Its first look comes only once its thread runs: within the memory it may have till then.
    memory::apply_initial_limits(daemon, bounds.memory);
    // Unify periodic memory governance with reactive slab relief onto one OS eviction thread
    // outside madsim/Shuttle (board 11703), avoiding a second eviction loop competing with relief.
    #[cfg(not(madsim))]
    {
        daemon.host.cache().relieve_pressure();
        let weak = Arc::downgrade(daemon);
        let mut tick = GovernorLoop::new(daemon.host.cache().refaults(), bounds);
        let mut started = false;
        if daemon.host.slabs().attach_governor(INTERVAL, move |service_relief| {
            if !started {
                started = true;
                // Triggered on the unified eviction thread under `Awaited("memory governor")` so
                // supervision tests and runtime panic aborts still verify the live governor path
                // (hotbed review 140 finding 521).
                fail::fail_point!("cladefsd::service::memory governor");
            }
            let Some(daemon) = weak.upgrade() else { return };
            if let Some((allowance, mode)) = tick.sample_and_decide(&daemon) {
                memory::govern_with_sync_on(&daemon, allowance, mode, service_relief);
                record_pass(&daemon);
            }
        }) {
            return Ok(());
        }
    }
    let governing = Arc::clone(daemon);
    crate::run::service(daemon, "memory governor", move || govern_every(governing, bounds))
        .map_err(|err| format!("starting the memory governor: {err}"))
}

/// The host's support for the governor on Linux (board 14217's doctor runs these, every one, before
/// the daemon starts, refusing if any fails): `cachestat(2)`; MGLRU enabled; host swap
/// (`SwapTotal >= floor`), on zram alone ([`swap`]); and what shared reclaim needs ([`reclaim`]), a
/// writable cgroup2 `/sys/fs/cgroup` plus either `CAP_DAC_OVERRIDE` or explicit
/// `[memory].vm_cgroup_delegated = true`. Each check's name, and what it found, or what is wrong.
#[cfg(all(target_os = "linux", not(madsim)))]
pub fn governed_checks(
    floor: u64,
    vm_cgroup_delegated: bool,
) -> Vec<(&'static str, Result<String, String>)> {
    let cachestat = cladefs_core::slabs::require_cachestat()
        .map(|()| "cachestat(2) works".to_owned())
        .map_err(|err| format!("{err} (Linux 6.5 or later)"));
    // Host kernel sysfs/procfs checks run outside the simulation.
    let mglru = match std::fs::read_to_string("/sys/kernel/mm/lru_gen/enabled") {
        Err(err) => Err(format!(
            "reading /sys/kernel/mm/lru_gen/enabled: {err} (Linux MGLRU is required, by which the \
             kernel tells cold memory from hot)"
        )),
        Ok(raw) if mglru_enabled_of(&raw) => Ok(format!("enabled ({})", raw.trim())),
        Ok(_) => Err("MGLRU is disabled (/sys/kernel/mm/lru_gen/enabled=0); run `cladefsd \
             --setup-host` or `echo y > /sys/kernel/mm/lru_gen/enabled`"
            .into()),
    };
    // Host procfs swap check runs outside the simulation.
    let swap_size = std::fs::read_to_string("/proc/meminfo")
        .map_err(|err| format!("reading /proc/meminfo: {err}"))
        .and_then(|meminfo| match swap_total_of(&meminfo) {
            total if total >= floor => Ok(format!("{total} bytes, the floor {floor}")),
            total => Err(format!(
                "{total} bytes of swap (SwapTotal), below the governed floor {floor} bytes; run \
                 `cladefsd --setup-host` to provision zram"
            )),
        });
    let reclaim = match vm_cgroup_delegated {
        // Which cgroup that is, only its VMs say, once connected (`cladefsd --doctor --vm`).
        true => Ok("delegated, as [memory].vm_cgroup_delegated says".to_owned()),
        // Host procfs capability check runs outside the simulation.
        false => std::fs::read_to_string("/proc/self/status")
            .map_err(|err| format!("reading /proc/self/status: {err}"))
            .and_then(|status| match has_cap_dac_override(&status) {
                true => Ok("CAP_DAC_OVERRIDE held".to_owned()),
                false => Err("missing CAP_DAC_OVERRIDE to write the memory.reclaim of the cgroup \
                     over the daemon and its VMs, and of each VM's (set \
                     AmbientCapabilities=CAP_CHOWN CAP_FOWNER CAP_KILL CAP_DAC_OVERRIDE, or give \
                     the daemon's user those files and set [memory].vm_cgroup_delegated = true)"
                    .to_owned()),
            }),
    };
    vec![
        ("cachestat", cachestat),
        ("MGLRU", mglru),
        ("swap", swap_size),
        ("swap on zram alone", swap::on_zram_alone()),
        ("cgroup2 at /sys/fs/cgroup", cgroup2_writable()),
        ("shared memory reclaim", reclaim),
    ]
}

/// Whether `/sys/fs/cgroup` is cgroup v2, mounted writable: shared reclaim finds the cgroups of the
/// daemon and its VMs by their cgroup v2 paths alone ([`cgroup::path_of`]), so that a v1 or hybrid
/// mount, which passed before, left it reclaiming nothing (board 14217).
#[cfg(all(target_os = "linux", not(madsim)))]
fn cgroup2_writable() -> Result<String, String> {
    // SAFETY: `libc::statfs` is a plain C struct where an all-zero bit pattern is valid.
    let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: a valid NUL-terminated path and an initialized statfs buffer.
    if unsafe { libc::statfs(c"/sys/fs/cgroup".as_ptr(), &raw mut fs) } != 0 {
        return Err(format!("statfs(/sys/fs/cgroup): {}", std::io::Error::last_os_error()));
    }
    if fs.f_type as i64 != libc::CGROUP2_SUPER_MAGIC as i64 {
        return Err(format!(
            "/sys/fs/cgroup is not cgroup v2 (its filesystem's magic is {:#x}): boot with \
             systemd.unified_cgroup_hierarchy=1",
            fs.f_type
        ));
    }
    // SAFETY: `libc::statvfs` is a plain C struct where an all-zero bit pattern is valid.
    let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a valid NUL-terminated path and an initialized statvfs buffer.
    if unsafe { libc::statvfs(c"/sys/fs/cgroup".as_ptr(), &raw mut vfs) } != 0 {
        return Err(format!("statvfs(/sys/fs/cgroup): {}", std::io::Error::last_os_error()));
    }
    if (vfs.f_flag & libc::ST_RDONLY) != 0 {
        return Err("/sys/fs/cgroup is mounted read-only (set ProtectControlGroups=no and \
             ReadWritePaths=... /sys/fs/cgroup)"
            .into());
    }
    Ok("cgroup v2, writable".into())
}

/// The governor's prerequisites, as [`governed_checks`] finds them: the first failing.
#[cfg(all(target_os = "linux", not(madsim)))]
pub fn require_host_support(floor: u64, vm_cgroup_delegated: bool) -> Result<(), String> {
    match governed_checks(floor, vm_cgroup_delegated).into_iter().find(|(_, found)| found.is_err())
    {
        Some((check, Err(err))) => Err(format!("memory governor: {check}: {err}")),
        _ => Ok(()),
    }
}

/// Idempotent root pre-start host setup (`cladefsd --setup-host`, e.g. systemd
/// `ExecStartPre=+/usr/local/bin/cladefsd --setup-host`): verifies `cachestat(2)` and that no swap
/// is on a disk ([`swap`]), which it leaves for the operator to turn off, enables MGLRU and sets
/// `min_ttl_ms` if zero, and provisions a zstd zram swap device sized to `MemTotal` (zero physical
/// RAM used until pages compress into it at ~4–5×) if host swap is below the governed floor.
/// Additional zram `disksize` (in bytes, aligned up to [`SLAB`]) needed to bring a host's logical
/// zram swap up to `MemTotal` (and at least `required + SLAB`), or `None` when existing swap
/// already satisfies the target within one slab of `mkswap` header overhead.
#[cfg(any(test, all(target_os = "linux", not(madsim))))]
fn zram_deficit(total: u64, swap_total: u64, required: u64) -> Option<u64> {
    let target = (total / SLAB * SLAB).max(required.saturating_add(SLAB));
    if swap_total >= required && swap_total.saturating_add(SLAB) >= target {
        return None;
    }
    let missing = target.saturating_sub(swap_total);
    let aligned = missing.div_ceil(SLAB).saturating_mul(SLAB).max(SLAB);
    // Reserve an extra slab when `swap_total` is below `required` so `mkswap`'s header never
    // leaves `SwapTotal` one page short of `floor`.
    let min_for_floor = required
        .saturating_sub(swap_total)
        .saturating_add(SLAB)
        .div_ceil(SLAB)
        .saturating_mul(SLAB);
    Some(aligned.max(min_for_floor))
}

#[cfg(test)]
#[test]
fn zram_deficit_tops_up_partial_swap_and_is_idempotent() {
    const GIB: u64 = 1 << 30;
    let total = 12 * GIB;
    let floor = 1536 << 20;
    // No swap yet: full MemTotal.
    assert_eq!(zram_deficit(total, 0, floor), Some(total));
    // Hotbed VM booted with 50% zram: top up the remaining 6 GiB instead of stopping at floor.
    assert_eq!(zram_deficit(total, 6 * GIB, floor), Some(6 * GIB));
    // After mkswap trims a 4 KiB header from a 12 GiB zram device: idempotent.
    assert_eq!(zram_deficit(total, total - 4096, floor), None);
    assert_eq!(zram_deficit(total, total, floor), None);
    // Swap just under floor on a tiny host still leaves an extra slab for mkswap's header.
    assert_eq!(zram_deficit(64 << 20, (64 << 20) - 4096, 64 << 20), Some(2 * SLAB));
}

#[cfg(all(target_os = "linux", not(madsim)))]
pub fn setup_host(cfg: MemoryGovernorConfig) -> Result<(), String> {
    use confine::spawn::Spawn;

    struct ZramCleanup(Option<u32>);
    impl Drop for ZramCleanup {
        fn drop(&mut self) {
            if let Some(dev_num) = self.0 {
                // Best-effort removal of a newly hot-added zram device if setup fails partway
                // (sysfs setup runs outside the simulation).
                let _ =
                    std::fs::write("/sys/class/zram-control/hot_remove", format!("{dev_num}\n"));
            }
        }
    }

    cladefs_core::slabs::require_cachestat().map_err(|err| format!("setup-host: {err}"))?;
    swap::on_zram_alone().map_err(|err| format!("setup-host: {err}"))?;

    // Host sysfs MGLRU configuration runs outside the simulation.
    let lru_path = std::path::Path::new("/sys/kernel/mm/lru_gen/enabled");
    let lru_raw = std::fs::read_to_string(lru_path)
        .map_err(|err| format!("setup-host: reading {}: {err}", lru_path.display()))?;
    if !mglru_enabled_of(&lru_raw) {
        // Host sysfs MGLRU configuration runs outside the simulation.
        std::fs::write(lru_path, "y\n").map_err(|err| {
            format!("setup-host: enabling MGLRU at {}: {err}", lru_path.display())
        })?;
        log::info!("cladefsd --setup-host: enabled MGLRU");
    }

    // Host sysfs MGLRU TTL configuration runs outside the simulation.
    let ttl_path = std::path::Path::new("/sys/kernel/mm/lru_gen/min_ttl_ms");
    if let Ok(ttl_raw) = std::fs::read_to_string(ttl_path)
        && ttl_raw.trim() == "0"
    {
        // Host sysfs MGLRU TTL configuration runs outside the simulation.
        std::fs::write(ttl_path, "1000\n")
            .map_err(|err| format!("setup-host: setting {} to 1000: {err}", ttl_path.display()))?;
        log::info!("cladefsd --setup-host: set lru_gen/min_ttl_ms=1000");
    }

    // Host procfs meminfo read runs outside the simulation.
    let meminfo = std::fs::read_to_string("/proc/meminfo")
        .map_err(|err| format!("setup-host: reading /proc/meminfo: {err}"))?;
    let (total, _) = meminfo_of(&meminfo)
        .ok_or_else(|| "setup-host: /proc/meminfo missing MemTotal/MemAvailable".to_owned())?;
    let required = MemoryBounds::of(cfg, total, limit(total))
        .map_err(|err| format!("setup-host: {err}"))?
        .floor;
    let swap_total = swap_total_of(&meminfo);
    let Some(disksize) = zram_deficit(total, swap_total, required) else {
        log::info!(
            "cladefsd --setup-host: host ready (SwapTotal={swap_total}, MemTotal={total}, floor={required})"
        );
        return Ok(());
    };

    // Host sysfs zram provisioning runs outside the simulation.
    let hot_add = std::path::Path::new("/sys/class/zram-control/hot_add");
    if !hot_add.exists() {
        let mut modprobe = Spawn::new("modprobe");
        modprobe.command().arg("zram");
        let status =
            modprobe.status().map_err(|err| format!("setup-host: running modprobe zram: {err}"))?;
        if !status.success() {
            return Err(format!("setup-host: modprobe zram failed with {status}"));
        }
    }
    // Host sysfs zram provisioning runs outside the simulation.
    let dev_num = std::fs::read_to_string(hot_add)
        .map_err(|err| format!("setup-host: allocating zram via {}: {err}", hot_add.display()))?;
    let dev_num: u32 = dev_num
        .trim()
        .parse()
        .map_err(|err| format!("setup-host: invalid zram device number {dev_num:?}: {err}"))?;
    let mut cleanup = ZramCleanup(Some(dev_num));
    let sys_dev = std::path::PathBuf::from(format!("/sys/block/zram{dev_num}"));
    let dev_path = format!("/dev/zram{dev_num}");

    // Host sysfs zram algorithm configuration runs outside the simulation.
    let comp_path = sys_dev.join("comp_algorithm");
    if let Err(err) = std::fs::write(&comp_path, "zstd\n") {
        // Fallback to lz4 only if zstd isn't compiled into the host kernel's crypto/zram module
        // (outside the simulation).
        if err.raw_os_error() == Some(libc::EINVAL) {
            std::fs::write(&comp_path, "lz4\n")
                .map_err(|e| format!("setup-host: setting {} to lz4: {e}", comp_path.display()))?;
        } else {
            return Err(format!("setup-host: setting {} to zstd: {err}", comp_path.display()));
        }
    }

    // Size logical zstd zram to reach `MemTotal` (zero physical RAM until swapped into; at ~4.5x
    // compression this holds hundreds to 1,000+ cold VM working sets in ~20% physical RAM),
    // topping up hosts that booted with a smaller zram device (e.g. 50% of RAM) so shared reclaim
    // is not starved of swap headroom (host sysfs runs outside the simulation).
    let size_path = sys_dev.join("disksize");
    std::fs::write(&size_path, format!("{disksize}\n")).map_err(|err| {
        format!("setup-host: setting {} to {disksize}: {err}", size_path.display())
    })?;

    let mut mkswap = Spawn::new("mkswap");
    mkswap.command().arg(&dev_path);
    let mkswap =
        mkswap.status().map_err(|err| format!("setup-host: running mkswap {dev_path}: {err}"))?;
    if !mkswap.success() {
        return Err(format!("setup-host: mkswap {dev_path} failed with {mkswap}"));
    }

    let mut swapon = Spawn::new("swapon");
    swapon.command().args(["-p", "100", &dev_path]);
    let swapon = swapon
        .status()
        .map_err(|err| format!("setup-host: running swapon -p 100 {dev_path}: {err}"))?;
    if !swapon.success() {
        return Err(format!("setup-host: swapon -p 100 {dev_path} failed with {swapon}"));
    }

    cleanup.0 = None;
    log::info!("cladefsd --setup-host: provisioned {dev_path} ({disksize} bytes, priority 100)");
    Ok(())
}

/// Part refaults/sec at or above which the governor considers the extent cache actively thrashing
/// (~32 MiB/s of recently governor-evicted parts being immediately re-read from disk/ZFS).
pub const REFAULT_THRASH_ENTER: u64 = 32;

/// Part refaults/sec at or below which thrashing clears (hysteresis).
pub const REFAULT_THRASH_EXIT: u64 = 8;

/// Own-cgroup PSI `some avg10` threshold (5.00%) triggering mapped-extent reclaim.
const OWN_PSI_SOME_BPS: u32 = 500;
/// Own-cgroup PSI `full avg10` threshold (1.00%) triggering mapped-extent reclaim.
const OWN_PSI_FULL_BPS: u32 = 100;
/// Own-cgroup instantaneous `some` stall rate threshold in basis points (10.00% of elapsed tick).
const OWN_PSI_DELTA_BPS: u64 = 1_000;

/// Host-wide PSI `some avg10` threshold (10.00%), considered only once host `MemAvailable` falls
/// below `headroom / 2` so sibling cgroups' `memory.high` throttling does not evict `cladefsd`'s
/// hot DAX cache while the host still has ample memory.
const HOST_PSI_SOME_BPS: u32 = 1_000;
/// Host-wide PSI `full avg10` threshold (2.00%), considered only below `headroom / 2`.
const HOST_PSI_FULL_BPS: u32 = 200;
/// Host-wide instantaneous `some` stall rate threshold in basis points (20.00% of elapsed tick),
/// considered only below `headroom / 2`.
const HOST_PSI_DELTA_BPS: u64 = 2_000;

/// Minimum mapped-extent shrink step per tick when shrinking cold mapped extents under host or
/// own-cgroup PSI pressure.
pub const MAPPED_SHRINK_MIN: u64 = 64 << 20;
/// Maximum mapped-extent shrink step per tick (2.5 GiB/s max drain rate at 100 ms ticks), giving
/// the 1-second refault window time to detect hot working sets before dumping gigabytes of cache.
pub const MAPPED_SHRINK_MAX: u64 = 256 << 20;

/// Sliding 1-second wall-clock window of DAX part refault counts (parts/sec).
#[derive(Clone, Debug)]
pub struct RefaultWindow {
    last_total: u64,
    now_ms: u64,
    samples: VecDeque<(u64, u64, u64)>,
    sum: u64,
}

impl RefaultWindow {
    /// Initializes a window seeded with the cache's current monotonic refault count.
    pub fn new(initial_total: u64) -> Self {
        Self { last_total: initial_total, now_ms: 0, samples: VecDeque::new(), sum: 0 }
    }

    /// Records the latest monotonic refault count after `elapsed` wall-clock time and returns the
    /// refault rate in parts per second over the last second (normalized when ticks exceed 1 s).
    pub fn record_elapsed(&mut self, current_total: u64, elapsed: Duration) -> u64 {
        let elapsed_ms = elapsed.as_millis().clamp(1, u64::MAX as u128) as u64;
        self.now_ms = self.now_ms.saturating_add(elapsed_ms);
        let delta = current_total.saturating_sub(self.last_total);
        self.last_total = current_total;
        if delta > 0 {
            self.samples.push_back((self.now_ms, delta, elapsed_ms));
            self.sum = self.sum.saturating_add(delta);
        }
        while let Some(&(ts, old_delta, _)) = self.samples.front() {
            if self.now_ms.saturating_sub(ts) >= 1_000 {
                self.samples.pop_front();
                self.sum = self.sum.saturating_sub(old_delta);
            } else {
                break;
            }
        }
        let span_ms = match self.samples.front() {
            Some(&(first_ts, _, first_dur)) => {
                self.now_ms.saturating_sub(first_ts).saturating_add(first_dur).max(1_000)
            }
            None => 1_000,
        };
        if span_ms > 1_000 {
            (u128::from(self.sum).saturating_mul(1_000) / u128::from(span_ms)) as u64
        } else {
            self.sum
        }
    }

    /// Records the latest monotonic refault count assuming a nominal [`INTERVAL`] (100 ms) tick.
    pub fn record(&mut self, current_total: u64) -> u64 {
        self.record_elapsed(current_total, INTERVAL)
    }
}

/// How aggressively the governor reclaims cached memory on one tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReclaimMode {
    /// Plenty of memory: allow caches to grow up to `allowance`, no eviction.
    None,
    /// Soft headroom dip without real kernel reclaim pressure, or active refault thrashing above
    /// the emergency watermark: shed derived caches, spare slabs, and *idle (unmapped)* DAX
    /// extents toward `allowance`, and cap `total_cap` at the remaining mapped working set
    /// (`>= floor`) so `cladefsd` stops growing without surrendering hot mapped DAX extents in a
    /// ratchet loop.
    IdleOnly,
    /// Past the ceiling, or genuine memory pressure (own cgroup `memory.max` tight/emergency, own
    /// cgroup PSI active, or host low with active kernel memory pressure or emergency headroom):
    /// reclaim derived caches and idle extents immediately, and shrink mapped DAX extents by at
    /// most `max_shrink_bytes` toward `allowance` (never below `floor`).
    Mapped {
        /// Maximum mapped DAX bytes to evict in this tick (`u64::MAX` past the ceiling, and when
        /// own `memory.max` is below the emergency watermark `headroom / 4` to prevent cgroup OOM
        /// kills).
        max_shrink_bytes: u64,
    },
}

/// Host `MemAvailable` watermarks `(enter, exit)` for `F_DISK` private-page reclaim on a governed
/// daemon (board 16619).
///
/// A warm governed daemon (`held >= floor`) intentionally expands its DAX cache until host
/// `MemAvailable` sits near `headroom`. Setting `enter = headroom / 2` (matching [`decide`]'s
/// critical watermark) and `exit = 3/4 * headroom` keeps healthy warm nodes unpressured while
/// shedding VM private DAX pages proactively before host OOM; when cold (`held < floor`), both
/// watermarks rise by `floor - held` (capped at `host_total / 2`) so VMs shed clean private DAX
/// pages before `allowance()` trips `full`.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn governed_disk_reclaim_watermarks(
    headroom: u64,
    floor: u64,
    held: u64,
    host_total: u64,
) -> (u64, u64) {
    let cap = host_total / 2;
    let enter = (headroom / 2).saturating_add(floor.saturating_sub(held)).min(cap);
    let exit = enter.saturating_add(headroom / 4).min(cap);
    (enter, exit)
}

/// Hysteresis and previous-tick state carried across [`decide`] calls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PolicyState {
    /// Whether the host or daemon cgroup was full on the previous tick.
    pub full: bool,
    /// Whether raw physical host memory was full on the previous tick, tracked independently of
    /// `cladefsd`'s own cgroup limit so finite daemon cgroup caps preserve raw host fullness
    /// hysteresis (board 16619, review 842 #4941).
    pub host_full: bool,
    /// Whether the extent cache was thrashing on the previous tick.
    pub thrashing: bool,
    /// Whether `F_DISK` private-page reclaim was pressured on the previous tick (board 16619).
    pub disk_reclaim_pressured: bool,
    /// Previous own-cgroup PSI `some_total_us` for instantaneous stall deltas.
    pub prev_cgroup_some_us: Option<u64>,
    /// Previous host-wide PSI `some_total_us` for instantaneous stall deltas.
    pub prev_host_some_us: Option<u64>,
}

/// The governor's decision for one tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    /// Target memory allowance (`>= floor`, slab-aligned).
    pub allowance: u64,
    /// Reclaim aggressiveness for this tick.
    pub mode: ReclaimMode,
    /// Whether the host or cgroup is full (`room < floor` with hysteresis).
    pub full: bool,
    /// Whether the daemon is under memory pressure (holding above target, own PSI active, or
    /// actively thrashing).
    pub pressured: bool,
    /// Whether active DAX refault thrashing is detected.
    pub thrashing: bool,
    /// Whether raw host memory pressure warrants reclaiming clean `F_DISK` private DAX pages
    /// (board 16619).
    pub disk_reclaim_pressured: bool,
}

fn psi_delta_us(psi: Option<MemoryPressure>, prev: &mut Option<u64>) -> u64 {
    match (psi, *prev) {
        (Some(p), Some(last)) => {
            *prev = Some(p.some_total_us);
            p.some_total_us.saturating_sub(last)
        }
        (Some(p), None) => {
            *prev = Some(p.some_total_us);
            0
        }
        (None, _) => {
            *prev = None;
            0
        }
    }
}

/// Computes the governor's reclaim and backpressure decision for one tick from the daemon's
/// governed bytes, host/cgroup memory and PSI sample, bounds, 1-second refault rate, and elapsed time
/// since the previous tick.
pub fn decide(
    held: u64,
    sample: MemorySample,
    bounds: &MemoryBounds,
    refaults_per_sec: u64,
    elapsed: Duration,
    state: &mut PolicyState,
) -> Decision {
    let MemoryBounds { ceiling, headroom, floor, .. } = *bounds;
    let base = allowance(held, sample.host, bounds, state.full);
    let thrashing = match state.thrashing {
        true => refaults_per_sec > REFAULT_THRASH_EXIT,
        false => refaults_per_sec >= REFAULT_THRASH_ENTER,
    };
    let elapsed_us = elapsed.as_micros().clamp(1, u64::MAX as u128);
    let own_delta_us = psi_delta_us(sample.cgroup_psi, &mut state.prev_cgroup_some_us);
    let host_delta_us = psi_delta_us(sample.host_psi, &mut state.prev_host_some_us);
    let own_delta_bps = u128::from(own_delta_us).saturating_mul(10_000) / elapsed_us;
    let host_delta_bps = u128::from(host_delta_us).saturating_mul(10_000) / elapsed_us;

    let critical_headroom = headroom / 2;
    let emergency_headroom = headroom / 4;
    let cgroup_emergency = sample.cgroup_available.is_some_and(|avail| avail < emergency_headroom);
    let cgroup_tight = sample.cgroup_available.is_some_and(|avail| avail < headroom);
    let own_psi_pressured = sample.cgroup_psi.is_some_and(|psi| {
        psi.some_avg10_bps >= OWN_PSI_SOME_BPS
            || psi.full_avg10_bps >= OWN_PSI_FULL_BPS
            || own_delta_bps >= u128::from(OWN_PSI_DELTA_BPS)
    });

    let host_emergency = sample.host.available < emergency_headroom;
    let host_reclaim_pressured = if sample.host.available < critical_headroom {
        match sample.host_psi {
            Some(psi) => {
                psi.some_avg10_bps >= HOST_PSI_SOME_BPS
                    || psi.full_avg10_bps >= HOST_PSI_FULL_BPS
                    || host_delta_bps >= u128::from(HOST_PSI_DELTA_BPS)
            }
            // Kernels without PSI (or macOS): wait until the critical watermark rather than
            // evicting hot mapped extents on every headroom dip.
            None => true,
        }
    } else {
        false
    };

    let excess = held.saturating_sub(base.bytes);
    let rate_limited = (excess / 4).clamp(MAPPED_SHRINK_MIN, MAPPED_SHRINK_MAX);
    let mode = if held <= base.bytes {
        ReclaimMode::None
    } else if held > ceiling || cgroup_emergency {
        // Past its ceiling, or own cgroup `memory.max` critically low (< headroom / 4): shrink
        // promptly, to hold no more than it was given, or to avoid cgroup OOM kill, even while
        // refaulting.
        ReclaimMode::Mapped { max_shrink_bytes: u64::MAX }
    } else if host_emergency {
        // Host `MemAvailable` critically low (< headroom / 4): never let `thrashing` veto host
        // give-back (prevents host OOM killing VMs while cladefsd sits at OOMScoreAdjust -900),
        // but step down at the bounded rate rather than dumping gigabytes on a transient spike.
        ReclaimMode::Mapped { max_shrink_bytes: rate_limited }
    } else if (cgroup_tight || own_psi_pressured || host_reclaim_pressured) && !thrashing {
        ReclaimMode::Mapped { max_shrink_bytes: rate_limited }
    } else {
        // Soft headroom dip without kernel reclaim pressure, or active refault thrashing above
        // the emergency watermark: shed derived caches, spares, and idle (unmapped) extents and
        // stop growing, keeping mapped DAX extents resident.
        ReclaimMode::IdleOnly
    };

    let (disk_enter_watermark, disk_exit_watermark) =
        governed_disk_reclaim_watermarks(headroom, floor, held, sample.host.total);
    // Only genuine raw host-wide fullness (never `cladefsd`'s own cgroup cap on a spacious host)
    // triggers VM `F_DISK` private-page reclaim, with its own `floor` / `floor + floor / 4`
    // hysteresis band independent of `cladefsd`'s cgroup fullness (board 16619, review 842 #4941).
    let host_room = held.saturating_add(sample.host_available).saturating_sub(headroom);
    let host_full = match state.host_full {
        true => host_room < full_until(floor),
        false => host_room < floor,
    };
    let disk_reclaim_pressured = match state.disk_reclaim_pressured {
        true => sample.host_available < disk_exit_watermark || host_full,
        false => sample.host_available < disk_enter_watermark || host_full,
    };

    let pressured = held > base.bytes || own_psi_pressured || thrashing;
    state.full = base.full;
    state.host_full = host_full;
    state.thrashing = thrashing;
    state.disk_reclaim_pressured = disk_reclaim_pressured;

    Decision {
        allowance: base.bytes,
        mode,
        full: base.full,
        pressured,
        thrashing,
        disk_reclaim_pressured,
    }
}

struct GovernorLoop {
    bounds: MemoryBounds,
    #[cfg(madsim)]
    others: simulated::Others,
    policy: PolicyState,
    refaults: RefaultWindow,
    last_tick: std::time::Instant,
    #[cfg(all(target_os = "linux", not(madsim)))]
    last_cold_harvest: std::time::Instant,
    #[cfg(all(target_os = "linux", not(madsim)))]
    last_reclaim: std::time::Instant,
}

impl GovernorLoop {
    fn new(initial_refaults: u64, bounds: MemoryBounds) -> Self {
        let now = std::time::Instant::now();
        Self {
            bounds,
            #[cfg(madsim)]
            others: simulated::Others::default(),
            policy: PolicyState::default(),
            refaults: RefaultWindow::new(initial_refaults),
            last_tick: now,
            #[cfg(all(target_os = "linux", not(madsim)))]
            last_cold_harvest: now,
            #[cfg(all(target_os = "linux", not(madsim)))]
            last_reclaim: now,
        }
    }

    fn sample_and_decide(&mut self, daemon: &Arc<Daemon>) -> Option<(u64, ReclaimMode)> {
        let now = std::time::Instant::now();
        let elapsed = now.saturating_duration_since(self.last_tick).max(Duration::from_millis(1));
        let held = memory::governed_bytes_on(daemon);
        #[cfg(madsim)]
        let sample = self.others.sample(self.bounds.ceiling, held);
        #[cfg(not(madsim))]
        let sample = match memory_sample() {
            Ok(sample) => sample,
            Err(err) => {
                log::error!("cladefsd: reading the host's memory: {err}");
                return None;
            }
        };
        self.last_tick = now;
        daemon.host.cache().advance_ms(elapsed.as_millis().min(u64::MAX as u128) as u64);
        let refaults_per_sec =
            self.refaults.record_elapsed(daemon.host.cache().refaults(), elapsed);
        let was_full = daemon.governor.full.load(Ordering::Relaxed);
        let was_thrashing = daemon.governor.thrashing.load(Ordering::Relaxed);
        self.policy.full = was_full;
        let decision =
            decide(held, sample, &self.bounds, refaults_per_sec, elapsed, &mut self.policy);
        let reported_psi = sample.cgroup_psi.or(sample.host_psi).unwrap_or_default();
        daemon.governor.pressured.store(decision.pressured, Ordering::Relaxed);
        daemon.governor.thrashing.store(decision.thrashing, Ordering::Relaxed);
        daemon
            .governor
            .disk_reclaim_pressured
            .store(decision.disk_reclaim_pressured, Ordering::Relaxed);
        daemon.governor.target.store(decision.allowance, Ordering::Relaxed);
        daemon.governor.refaults_per_sec.store(refaults_per_sec, Ordering::Relaxed);
        daemon
            .governor
            .psi_some_avg10_bps
            .store(u64::from(reported_psi.some_avg10_bps), Ordering::Relaxed);
        daemon
            .governor
            .psi_full_avg10_bps
            .store(u64::from(reported_psi.full_avg10_bps), Ordering::Relaxed);
        if decision.full && !was_full {
            daemon.governor.fulls.fetch_add(1, Ordering::Relaxed);
        }
        if decision.full != was_full {
            log::warn!(
                "cladefsd: the host's memory is {}: {} bytes available, the floor {}",
                if decision.full { "full, making no cell more" } else { "no longer full" },
                sample.host.available,
                self.bounds.floor
            );
        }
        if decision.thrashing != was_thrashing {
            log::warn!(
                "cladefsd: extent cache refault thrashing {}: {refaults_per_sec} refaults/s, \
                 {} bytes available, target {}, floor {}",
                if decision.thrashing { "detected, holding mapped extents" } else { "cleared" },
                sample.host.available,
                decision.allowance,
                self.bounds.floor
            );
        }
        daemon.governor.full.store(decision.full, Ordering::Relaxed);

        #[cfg(all(target_os = "linux", not(madsim)))]
        {
            if now.saturating_duration_since(self.last_cold_harvest) >= COLD_HARVEST_INTERVAL {
                self.last_cold_harvest = now;
                if !decision.thrashing
                    && (decision.pressured
                        || sample.host.available < self.bounds.headroom.saturating_mul(2))
                {
                    spawn_cold_harvest(daemon);
                }
            }
            if now.saturating_duration_since(self.last_reclaim) >= reclaim::INTERVAL {
                self.last_reclaim = now;
                // By the host's own `MemAvailable`, never the room in the daemon's cgroup, if
                // limited: what is swapped out elsewhere makes none there.
                let watermark = reclaim::watermark(self.bounds.headroom, self.bounds.floor, held);
                let target = reclaim::target(watermark);
                if sample.host_available < watermark
                    && reclaim::pass_budget(target, sample.host_available, sample.swap) > 0
                {
                    reclaim::spawn(daemon, target);
                }
            }
        }

        // While memory is reclaimed, and just after, the daemon grows no further than it is, so
        // that it doesn't push the VMs' memory out only to take the room itself.
        #[cfg(all(target_os = "linux", not(madsim)))]
        let effective_allowance = if reclaim::holds_growth(daemon, now) {
            let held_aligned = held.div_ceil(SLAB).saturating_mul(SLAB).max(self.bounds.floor);
            decision.allowance.min(held_aligned)
        } else {
            decision.allowance
        };
        #[cfg(not(all(target_os = "linux", not(madsim))))]
        let effective_allowance = decision.allowance;

        Some((effective_allowance, decision.mode))
    }
}

/// cladefs: governs `daemon`'s memory now and every [`INTERVAL`] after, within `bounds`
/// ([`start_on`]), used when no OS eviction thread runs (madsim / Shuttle).
async fn govern_every(daemon: Arc<Daemon>, bounds: MemoryBounds) {
    let mut tick = GovernorLoop::new(daemon.host.cache().refaults(), bounds);
    loop {
        if let Some((effective_allowance, mode)) = tick.sample_and_decide(&daemon) {
            memory::govern_with_on(&daemon, effective_allowance, mode).await;
            record_pass(&daemon);
        }
        tokio::time::sleep(INTERVAL).await;
    }
}

/// A simulated host's memory, which the governor governs its daemon by as by a real host's: the
/// process's `/proc` is the test host's, which every simulated host would share.
#[cfg(madsim)]
mod simulated {
    use super::{HostMemory, HostSwap, MemorySample};

    /// All the memory of a host whose daemon may hold `ceiling`: twice that, so that, the headroom
    /// (half of so small a host) left, the daemon may hold its ceiling while nothing else takes any.
    pub(super) fn total(ceiling: u64) -> u64 {
        ceiling.saturating_mul(2)
    }

    /// What else on the host, its VMs, holds of its memory.
    #[derive(Default)]
    pub(super) struct Others {
        bytes: u64,
    }

    impl Others {
        /// The host's memory as a daemon of `ceiling` holding `held` finds it, others taking some of
        /// it and giving it back as the run says: a quarter of the ceiling at most, which leaves the
        /// daemon three quarters, so never full, as a run's cells are to be made.
        pub(super) fn sample(&mut self, ceiling: u64, held: u64) -> MemorySample {
            if bucket_cell::buggify!(0.1) {
                self.bytes = bucket_cell::buggify::below(ceiling / 4 + 1);
            }
            let total = total(ceiling);
            let available = total.saturating_sub(held).saturating_sub(self.bytes);
            MemorySample {
                host: HostMemory { total, available },
                host_available: available,
                cgroup_available: None,
                host_psi: None,
                cgroup_psi: None,
                swap: HostSwap::default(),
            }
        }
    }
}

/// Highest cache total held for three consecutive passes. A stats poll
/// can miss a trim entirely or see one between-pass spike for several reads (board 18868).
#[derive(Default)]
struct Sustained {
    previous: [Option<memory::Held>; 2],
    peak: Option<memory::Held>,
}

impl Sustained {
    fn record(&mut self, now: memory::Held) {
        if let [Some(a), Some(b)] = self.previous {
            let least = [a, b, now].into_iter().min_by_key(memory::Held::caches).unwrap();
            if self.peak.is_none_or(|peak| least.caches() > peak.caches()) {
                self.peak = Some(least);
            }
        }
        self.previous = [self.previous[1], Some(now)];
    }
}

fn record_pass(daemon: &Daemon) {
    if daemon.stats_file.get().is_some_and(Option::is_some) {
        let now = memory::Held::on(daemon);
        daemon.governor.sustained.lock().unwrap().record(now);
    }
}

pub(super) fn sustained_on(daemon: &Daemon) -> Option<memory::Held> {
    daemon.governor.sustained.lock().unwrap().peak
}

#[test]
fn sustained_cache_peak_requires_three_consecutive_passes() {
    let mut window = Sustained::default();
    for (slabs, expected) in [
        (77, None),
        (79, None),
        (64, Some(64)),
        (81, Some(64)),
        (78, Some(64)),
        (80, Some(78)),
        (82, Some(78)),
        (81, Some(80)),
        (0, Some(80)),
    ] {
        window.record(memory::Held { slabs, ..Default::default() });
        assert_eq!(window.peak.map(|held| held.caches()), expected);
    }
}

/// Runs one non-overlapping background blocking task guarded by an `AtomicBool` on `daemon`,
/// ensuring concurrent triggers skip rather than pile up and the flag always clears on exit/panic.
#[cfg(all(target_os = "linux", not(madsim)))]
fn spawn_non_overlapping(
    daemon: &Arc<Daemon>,
    busy: fn(&Daemon) -> &AtomicBool,
    work: impl FnOnce(&Daemon) + Send + 'static,
) {
    if busy(daemon).compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return;
    }
    let daemon = Arc::clone(daemon);
    let runtime = daemon.runtime().handle().clone();
    // Background Linux blocking pass (cachestat(2) / cgroup memory.reclaim), outside the simulation.
    runtime.spawn_blocking(move || {
        struct Clear<'a>(&'a AtomicBool);
        impl Drop for Clear<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _clear = Clear(busy(&daemon));
        work(&daemon);
    });
}

/// Evicts the cache's parts the kernel swapped half of out as cold ([`reclaim`]), which would else
/// hold zram for what is kept elsewhere: on a blocking worker, never the thread that evicts.
#[cfg(all(target_os = "linux", not(madsim)))]
fn spawn_cold_harvest(daemon: &Arc<Daemon>) {
    spawn_non_overlapping(
        daemon,
        |d| &d.governor.cold_harvest_busy,
        |daemon| {
            let harvested =
                daemon.host.cache().evict_kernel_cold(COLD_HARVEST_PARTS, COLD_HARVEST_MAX_BYTES);
            if harvested > 0 {
                daemon.governor.kernel_cold_harvested_bytes.fetch_add(harvested, Ordering::Relaxed);
            }
        },
    );
}

/// cladefs: what the disk governor leaves free of a filesystem, as `[disk].headroom` or
/// `[[disks]].headroom` says.
pub use bucket_cell::host_disk::{DiskHeadroom, pressure_threshold};

/// cladefs: the headroom `value` gives, if any: bytes, or `N%` of each filesystem; refused
/// otherwise.
pub fn disk_headroom_of(value: Option<&str>) -> Result<Option<DiskHeadroom>, String> {
    let Some(value) = value.filter(|value| !value.is_empty()) else { return Ok(None) };
    let refused = || format!("[disk].headroom is bytes or N%, not {value:?}");
    match value.strip_suffix('%') {
        Some(percent) => match percent.parse() {
            Ok(percent) if percent < 100 => Ok(Some(DiskHeadroom::Percent(percent))),
            _ => Err(refused()),
        },
        None => value.parse().map(|bytes| Some(DiskHeadroom::Bytes(bytes))).map_err(|_| refused()),
    }
}

/// cladefs: what the disk governor leaves free of a filesystem of `size` bytes: `set`, or, unset, a
/// twentieth of it, 4 GiB at least (on macOS 8 GiB: `DiskHeadroom::resolve`), half of it at most:
/// room for others' writes between its looks, for what its cells' commits add unadmitted
/// (TASK-539.15), and a neighbour's (user, 2026-11-18: 5%, 4 GiB at least).
pub fn disk_headroom(size: u64, set: Option<DiskHeadroom>) -> u64 {
    DiskHeadroom::resolve(size, set)
}

/// cladefs: what the daemon may keep on a disk, holding `held`, its filesystem `free`, `in_flight`
/// of what it holds not on the disk yet, leaving `headroom`: as the memory's allowance, held and
/// free less the headroom.
pub fn disk_allowance(held: u64, free: u64, in_flight: u64, headroom: u64) -> u64 {
    (held + free).saturating_sub(in_flight + headroom)
}

/// cladefs: whether a disk whose cells leave `spare` of its allowance is under pressure, `was` it
/// as the last look found it ([`pressure_threshold`]).
pub fn pressured(was: bool, spare: u64, headroom: u64) -> bool {
    spare < pressure_threshold(was, headroom)
}
