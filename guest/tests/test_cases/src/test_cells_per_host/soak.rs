// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A host held full for hours (`cells-per-host-soak`, board 19927; `cells-per-host-soak-zygote`, of
//! VMs restored of one snapshot, whose RAM the daemon's cache serves): what its governor's reclaim
//! costs the VMs on it, whose work uses the daemon's cache and their own RAM alike
//! (`super::work`), and whether that stays as it was in the first of the hours.
//!
//! Each minute it says one line, `cells-per-host: soak t_s=...`: the VMs' turns and probes; what
//! went to swap and came back, what the daemon evicted and read in again; the host's CPUs, its
//! memory stalls and its swap; and the daemon's own memory, `unnamed` the most of it that may be
//! none of its holders' (`cladefsd::memory::Held`). Its results are of the whole hold.
//!
//! It fails if a VM does (one that reads back anything but what it wrote among them); if the
//! governor reclaims more than [`super::CHURN`] a second; or if the hold's last quarter is worse
//! than its first: a turn's or probe's median ([`drifted`]), or the daemon's anonymous memory.

use super::host::{Cells, Heard, Host, MIB, check, percentile};
use super::work::{LONGEST_SLEEP, TURNS};
use super::{CHURN, PROBES, TURN_SECS};
use crate::common::Measured;
use crate::measure::meminfo;
use anyhow::{Context as _, ensure};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a window of the hold is, about: the hold is a whole number of them, one at least.
const WINDOW: Duration = Duration::from_secs(60);
/// How long a VM may go without ending a turn: its longest sleep, and the turn.
pub(super) const TURN_WITHIN: Duration = Duration::from_secs(LONGEST_SLEEP + TURN_SECS);
/// What the last quarter's median may be of the first's, and how much more than that in
/// milliseconds: a host's other work moves both.
const DRIFT: f64 = 1.5;
const DRIFT_MS: f64 = 50.0;
/// What the daemon's anonymous memory may be of the first quarter's, and how much more than that.
const DAEMON_DRIFT: f64 = 1.25;
const DAEMON_DRIFT_BYTES: f64 = (64 * MIB) as f64;

/// What the host and its daemon have counted since they started.
struct Counted {
    at: Instant,
    counts: BTreeMap<&'static str, u64>,
}

/// The counts a window says as MiB a second, by what each says of the host: swapped out and in;
/// asked for by the governor; evicted from the daemon's cache, and read into it.
const FLOWS: [&str; 5] = ["swap_out", "swap_in", "reclaimed", "evicted", "paged_in"];
/// Those it says as a share of the time: of the CPUs' (the daemon's, the kernel's and all of the
/// host's own, and what the machine under it took), and that a process stalled for memory.
const SHARES: [&str; 5] = ["daemon_cpu", "system_cpu", "busy_cpu", "stolen_cpu", "stalled"];

impl Counted {
    fn now(host: &Host) -> anyhow::Result<Self> {
        let read =
            |path: &str| std::fs::read_to_string(path).with_context(|| format!("reading {path}"));
        let mut counts = BTreeMap::new();
        let vmstat = read("/proc/vmstat")?;
        for (name, field) in [("swap_out", "pswpout"), ("swap_in", "pswpin")] {
            let pages = (vmstat.lines())
                .find_map(|line| line.strip_prefix(field)?.trim_start().parse::<u64>().ok())
                .with_context(|| format!("/proc/vmstat has no {field}"))?;
            counts.insert(name, pages * 4096);
        }
        let gauges = host.memory.gauges()?;
        for (name, gauge) in [
            ("reclaimed", "vm_reclaim_bytes_total"),
            ("evicted", "memory_kernel_cold_harvested_bytes_total"),
            ("paged_in", "page_in_bytes_total"),
        ] {
            let bytes = gauges.get(&format!("cladefsd_{gauge}"));
            counts.insert(name, *bytes.with_context(|| format!("the daemon has no {gauge}"))?);
        }
        // cpu user nice system idle iowait irq softirq steal: a guest's time is in user's.
        let stat = read("/proc/stat")?;
        let cpu: Vec<u64> = (stat.lines().next().unwrap_or_default().split_whitespace().skip(1))
            .map(|ticks| ticks.parse().context("/proc/stat's ticks"))
            .collect::<anyhow::Result<_>>()?;
        ensure!(cpu.len() >= 8, "/proc/stat's first line has {} counts", cpu.len());
        let system = cpu[2] + cpu[5] + cpu[6];
        counts.insert("system_cpu", system);
        counts.insert("busy_cpu", cpu[0] + cpu[1] + system);
        counts.insert("stolen_cpu", cpu[7]);
        // Its command may hold spaces: what follows its parenthesis starts at the third field.
        let daemon = read(&format!("/proc/{}/stat", host.daemon.id()))?;
        let fields: Vec<&str> =
            daemon.rsplit_once(") ").context("the daemon's stat")?.1.split(' ').collect();
        let ticks = |field: usize| -> anyhow::Result<u64> {
            let text = fields.get(field - 3).context("the daemon's stat ends early")?;
            text.parse().context("the daemon's ticks")
        };
        counts.insert("daemon_cpu", ticks(14)? + ticks(15)?);
        let stalled = read("/proc/pressure/memory")?;
        let stalled = (stalled.lines())
            .find_map(|line| line.strip_prefix("some ")?.rsplit_once("total=")?.1.parse().ok())
            .context("/proc/pressure/memory says no total")?;
        counts.insert("stalled", stalled);
        Ok(Self { at: Instant::now(), counts })
    }

    /// What was counted since `before`, a second, as a window says it: a flow in MiB, a share in
    /// percent, of every CPU or of the time.
    fn since(&self, before: &Self) -> BTreeMap<&'static str, f64> {
        // SAFETY: Plain system calls.
        let (ticks, cpus) = unsafe {
            (
                nix::libc::sysconf(nix::libc::_SC_CLK_TCK) as f64,
                nix::libc::sysconf(nix::libc::_SC_NPROCESSORS_ONLN) as f64,
            )
        };
        let seconds = self.at.duration_since(before.at).as_secs_f64();
        (self.counts.iter())
            .map(|(name, count)| {
                let of_one = match *name {
                    name if FLOWS.contains(&name) => MIB as f64,
                    // Of microseconds, in percent.
                    "stalled" => 1e4,
                    _ => ticks * cpus / 100.0,
                };
                (*name, count.saturating_sub(before.counts[name]) as f64 / seconds / of_one)
            })
            .collect()
    }
}

/// The daemon's holders that say no memory which only they do: a part of `pages`; maps of extents,
/// which `extents` has too; and the room that requests took for the longest replies they may have,
/// most of it never allocated. What the daemon can't name is at most what the others leave.
const NOT_ITS_OWN: [&str; 4] = ["pages-dirty", "decoded-kept", "versions", "in-flight"];

/// What the host and its daemon hold now, in bytes.
fn holds(host: &Host) -> anyhow::Result<BTreeMap<String, u64>> {
    let memory = meminfo(&std::fs::read_to_string("/proc/meminfo")?);
    let of = |name: &str| memory.get(name).copied().with_context(|| format!("no {name}"));
    let daemon = crate::measure::status(host.daemon.id()).context("the daemon's status")?;
    let of_daemon = |name: &str| {
        daemon.get(name).copied().with_context(|| format!("the daemon's status: no {name}"))
    };
    let gauges = host.memory.gauges()?;
    let mut zram = 0;
    for device in std::fs::read_dir("/sys/block")? {
        let stat = device?.path().join("mm_stat");
        if stat.exists() {
            zram += zram_used(&stat)?;
        }
    }
    // In swap or not. Neither counts its cache, which is shared memory.
    let anon = of_daemon("RssAnon")? + of_daemon("VmSwap")?;
    let mut holds = BTreeMap::from(
        [
            ("available", of("MemAvailable")?),
            ("swapped", of("SwapTotal")?.saturating_sub(of("SwapFree")?)),
            ("zram", zram),
            ("daemon_anon", anon),
            ("cache", *gauges.get("cladefsd_memory_bytes").context("no cladefsd_memory_bytes")?),
        ]
        .map(|(name, bytes)| (name.to_owned(), bytes)),
    );
    let mut named = 0;
    for (holder, bytes) in host.daemon_holds()? {
        // Its cache, which isn't its anonymous memory, and is said above.
        if holder == "slabs" {
            continue;
        }
        if !NOT_ITS_OWN.contains(&holder.as_str()) {
            named += bytes;
        }
        holds.insert(format!("daemon_{}", holder.replace('-', "_")), bytes);
    }
    holds.insert("daemon_unnamed".to_owned(), anon.saturating_sub(named));
    Ok(holds)
}

/// The memory a zram device holds what was swapped to it in, its `mm_stat`'s third field.
fn zram_used(stat: &Path) -> anyhow::Result<u64> {
    let text = std::fs::read_to_string(stat)?;
    let used = text.split_whitespace().nth(2).with_context(|| format!("{}", stat.display()))?;
    used.parse().with_context(|| format!("{}: {used:?}", stat.display()))
}

/// How long the VMs' turns and probes took in a stretch of the hold, by name, in milliseconds.
type Took = BTreeMap<&'static str, Vec<u64>>;

/// A window of the hold: how long the VMs' turns and probes took, and what the daemon held.
struct Window {
    took: Took,
    daemon_anon: u64,
}

fn took_in(windows: &[Window]) -> Took {
    let mut all = Took::new();
    for window in windows {
        for (name, ms) in &window.took {
            all.entry(name).or_default().extend(ms);
        }
    }
    all
}

/// Whether a median went from `first` to `last` milliseconds past what a host's other work does.
fn drifted(first: u64, last: u64) -> bool {
    last as f64 > first as f64 * DRIFT + DRIFT_MS
}

/// Holds the host's `cells` as they are for `holding`, and says what came of it.
pub(super) fn hold(
    host: &Host,
    cells: &mut Cells,
    heard: &Mutex<Heard>,
    holding: Duration,
    measured: &mut Measured,
) -> anyhow::Result<()> {
    let vms = cells.list.len();
    let count = (holding.as_secs() / WINDOW.as_secs()).max(1) as u32;
    eprintln!("cells-per-host: holding {vms} VMs for {holding:?}, in {count} windows");
    let hear = || {
        let mut heard = heard.lock().unwrap();
        (std::mem::take(&mut heard.samples), std::mem::take(&mut heard.turns))
    };
    hear();
    let first = Counted::now(host)?;
    let (mut before, mut windows) =
        (Counted { at: first.at, counts: first.counts.clone() }, vec![]);
    for window in 1..=count {
        std::thread::sleep((holding * window / count).saturating_sub(first.at.elapsed()));
        let at = first.at.elapsed().as_secs();
        check(&format!("{at} s held"), cells, heard, host, measured)?;
        // One whose probes go on while its work is stuck.
        let stuck = heard.lock().unwrap().no_turn_for(TURN_WITHIN);
        ensure!(stuck.is_empty(), "{at} s held: VMs {stuck:?} took no turn in {TURN_WITHIN:?}");
        let (samples, turns) = hear();
        let mut took = Took::new();
        for (turn, micros) in turns {
            took.entry(TURNS[turn]).or_default().push(micros / 1000);
        }
        for sample in samples {
            for ((probe, _), micros) in PROBES.iter().zip(sample) {
                took.entry(probe).or_default().push(micros / 1000);
            }
        }
        let (now, held) = (Counted::now(host)?, holds(host)?);
        let mut line = format!("cells-per-host: soak t_s={at} vms={vms}");
        for (name, ms) in &mut took {
            line.push_str(&format!(
                " {name}_n={} {name}_p50_ms={} {name}_p95_ms={}",
                ms.len(),
                percentile(ms, 50),
                percentile(ms, 95)
            ));
        }
        for (name, rate) in now.since(&before) {
            let unit = if FLOWS.contains(&name) { "mib_s" } else { "pct" };
            line.push_str(&format!(" {name}_{unit}={rate:.2}"));
        }
        for (name, bytes) in &held {
            line.push_str(&format!(" {name}_mib={}", bytes / MIB));
        }
        eprintln!("{line}");
        before = now;
        windows.push(Window { took, daemon_anon: held["daemon_anon"] });
    }

    for (name, mut ms) in took_in(&windows) {
        for p in [50, 95, 99] {
            measured.lower(format!("soak.{name}_p{p}"), "ms", percentile(&mut ms, p) as f64);
        }
    }
    let over = before.since(&first);
    for name in FLOWS {
        measured.lower(format!("soak.{name}"), "MiB/s", over[name]);
    }
    for name in SHARES {
        measured.lower(format!("soak.{name}"), "%", over[name]);
    }
    // As scripts/cells-per-host.py's `quarters` has them.
    let quarter = windows.len().div_ceil(4);
    let ends = [&windows[..quarter], &windows[windows.len() - quarter..]];
    let [anon_first, anon_last] = ends.map(|windows| {
        windows.iter().map(|window| window.daemon_anon as f64).sum::<f64>() / windows.len() as f64
    });
    measured.lower("soak.daemon_anon", "MiB", anon_last / MIB as f64);

    let mut worse = Vec::new();
    let [mut took_first, mut took_last] = ends.map(took_in);
    for (name, first) in &mut took_first {
        // A short hold may see none of the few that follow a long sleep.
        let Some(last) = took_last.get_mut(name) else { continue };
        let (was, is) = (percentile(first, 50), percentile(last, 50));
        eprintln!(
            "cells-per-host: soak {name} median: {was} ms in its first quarter, {is} ms in its last"
        );
        if drifted(was, is) {
            worse.push(format!("a {name}'s median went from {was} to {is} ms"));
        }
    }
    if anon_last > anon_first * DAEMON_DRIFT + DAEMON_DRIFT_BYTES {
        worse.push(format!(
            "the daemon's anonymous memory went from {:.0} to {:.0} MiB",
            anon_first / MIB as f64,
            anon_last / MIB as f64
        ));
    }
    ensure!(
        worse.is_empty(),
        "the hold's last quarter is worse than its first: {}",
        worse.join("; ")
    );
    ensure!(
        over["reclaimed"] * MIB as f64 <= CHURN as f64,
        "the governor reclaimed {:.0} MiB a second of a full host, hour after hour: memory in use",
        over["reclaimed"]
    );
    Ok(())
}
