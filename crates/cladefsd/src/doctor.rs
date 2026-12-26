// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the daemon's doctor (board 14217): the host's limits and kernel features, every one
//! checked in one place, at every boot (`boot_daemon`, `boot_embedded`) and by `cladefsd
//! --doctor`, which starts no daemon.
//!
//! Each check is a warning or a requirement. A warning is something the daemon runs with, worse:
//! too few open files cap the cells it serves; too few mappings cap the windows it gives VMs; no
//! memory pressure stall information leaves its governor guessing. A requirement is something
//! running without would be wrong: a kernel that can't say which process a VM process's socket
//! is would have the daemon kill another (board 8533); pages it makes no slabs of; in governed
//! mode, the memory governor's prerequisites (`governor::governed_checks`). Every check runs and
//! says what it found, passing or not, before any refusal, so that one start says all a host
//! lacks, not the first thing.
//!
//! What a check needs of the daemon's configuration, whether its memory is governed, the boot
//! says ([`Needs`]). What only one cell's opening finds (a cell directory's filesystem, its part
//! cache's) stays with that opening.

use std::fmt;

/// What the boot needs of the host, beside what every daemon does.
#[derive(Clone, Copy, Debug, Default)]
pub struct Needs {
    /// Whether its memory is governed, no size given: the governor's prerequisites required.
    pub governed: bool,
    /// Optional explicit `[memory].floor` in bytes (default: `limit / 8`).
    pub floor: Option<u64>,
    /// Whether the cgroup over the daemon and its VMs is delegated to `cladefsd`'s user
    /// (`[memory].vm_cgroup_delegated`).
    pub vm_cgroup_delegated: bool,
    /// The daemon whose cgroup is looked at, this process if none is given, as it boots.
    pub daemon: Option<libc::pid_t>,
}

/// How much a check failing matters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    /// The daemon runs, worse.
    Warning,
    /// The daemon refuses to start.
    Required,
}

/// A check's result: what it found, or what is wrong.
#[derive(Debug)]
pub struct Finding {
    pub check: &'static str,
    pub severity: Severity,
    pub found: Result<String, String>,
}

/// Every check's finding, in the order they ran.
#[derive(Debug)]
pub struct Report {
    pub findings: Vec<Finding>,
}

/// Checks the host for a daemon that needs `needs`.
pub fn examine(needs: Needs) -> Report {
    let mut findings = Vec::new();
    let mut check = |check, severity, found| findings.push(Finding { check, severity, found });
    check("page size", Severity::Required, page_size());
    check("open files", Severity::Warning, open_files());
    check("SO_PEERPIDFD", Severity::Required, peer_pidfds());
    check("vm.max_map_count", Severity::Warning, max_map_count());
    // Test binaries built with `tests-kms` (forbidden in release builds by `lib.rs`) run
    // unprivileged integration tests without host swap or CAP_DAC_OVERRIDE; production binaries
    // always require them.
    #[cfg(all(target_os = "linux", not(madsim), not(feature = "tests-kms")))]
    if needs.governed {
        match governed_floor(needs.floor) {
            Ok(floor) => {
                for (name, found) in
                    crate::governor::governed_checks(floor, needs.vm_cgroup_delegated)
                {
                    check(name, Severity::Required, found);
                }
            }
            Err(err) => check("memory governor's floor", Severity::Required, Err(err)),
        }
        check("memory pressure (PSI)", Severity::Warning, psi());
        check("swap sizing", Severity::Warning, swap_sizing());
        check("daemon's own memory limits", Severity::Warning, own_memory_limits(needs.daemon));
        check("daemon's cold memory", Severity::Warning, own_swap(needs.daemon));
    }
    #[cfg(not(all(target_os = "linux", not(madsim), not(feature = "tests-kms"))))]
    let _ = needs;
    Report { findings }
}

/// Checks whether a live VM process (`<pid>`) or cgroup v2 path (`<path>` or
/// `/sys/fs/cgroup/<path>`) is placed as shared reclaim (`governor::reclaim`) needs it: in a cgroup
/// of its own, whose pressure the kernel says, and which may swap; and whether its `memory.reclaim`
/// and that of the cgroup over it and `daemon`, this process if none is given, may be written
/// (`cladefsd --doctor --vm <PID|CGROUP> --daemon <PID>`).
pub fn examine_vm(target: &str, daemon: Option<libc::pid_t>) -> Report {
    #[cfg(all(target_os = "linux", not(madsim)))]
    {
        examine_vm_linux(target, daemon)
    }
    #[cfg(not(all(target_os = "linux", not(madsim))))]
    {
        let _ = (target, daemon);
        Report {
            findings: vec![Finding {
                check: "VM cgroup v2",
                severity: Severity::Required,
                found: Err("shared memory reclaim is Linux-only".into()),
            }],
        }
    }
}

/// The cgroup path (`governor::cgroup`) of an argument `/sys/fs/cgroup/foo/bar`, `/foo/bar` or
/// `foo/bar`: neither the root nor one that leaves the mount (`..`).
#[cfg_attr(not(all(target_os = "linux", not(madsim))), allow(dead_code))]
fn vm_cgroup_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix("/sys/fs/cgroup").unwrap_or(trimmed).trim_matches('/');
    if stripped.is_empty() {
        return Err(
            "VM is in the root cgroup (/): place each Firecracker VM in its own leaf cgroup v2"
                .into(),
        );
    }
    if stripped.split('/').any(|part| part.is_empty() || part == "." || part == "..") {
        return Err(format!("invalid cgroup v2 path {raw:?}"));
    }
    Ok(stripped.to_owned())
}

#[cfg(all(target_os = "linux", not(madsim)))]
fn examine_vm_linux(target: &str, daemon: Option<libc::pid_t>) -> Report {
    use crate::governor::reclaim::{
        HostSwap, MIN_RESIDENT, PSI_LIMIT_BPS, VmCgroup, stalls, vm_share,
    };
    use crate::governor::{cgroup, read_psi};

    let mut findings = Vec::new();
    let mut check = |check, severity, found| findings.push(Finding { check, severity, found });

    let own = match cgroup::of_process(daemon) {
        Ok(own) => own,
        Err(err) => {
            check("daemon's cgroup", Severity::Required, Err(err));
            return Report { findings };
        }
    };
    let own_dir = cgroup::dir(&own);
    let whose = match daemon {
        Some(pid) => format!("process {pid}'s"),
        None => "this process's: name a running daemon's with --daemon PID".to_owned(),
    };
    check("daemon's cgroup", Severity::Required, Ok(format!("{} ({whose})", own_dir.display())));

    let path = match target.parse::<libc::pid_t>() {
        // No process ID is a cgroup's path.
        Err(_) => vm_cgroup_path(target),
        Ok(pid) => cgroup::of_process(Some(pid)).and_then(|path| vm_cgroup_path(&path)),
    };
    let path = match path {
        Ok(path) => path,
        Err(err) => {
            check("VM cgroup v2 leaf", Severity::Required, Err(err));
            return Report { findings };
        }
    };

    let dir = cgroup::dir(&path);
    let within = match cgroup::children(&dir) {
        Ok(within) => within,
        Err(err) => {
            check("VM cgroup v2 leaf", Severity::Required, Err(err));
            return Report { findings };
        }
    };
    let leaf_check = if !within.is_empty() {
        Err(format!(
            "{} has cgroups of its own ({}): each VM must be in a leaf cgroup of its own, whose \
             memory pressure is the VM's alone",
            dir.display(),
            within.join(", ")
        ))
    } else if cgroup::holds(&path, &own) {
        Err(format!(
            "{} is the daemon's own cgroup, or over it ({}): each VM must be in a leaf cgroup of \
             its own, whose memory pressure is the VM's alone",
            dir.display(),
            own_dir.display()
        ))
    } else {
        Ok(dir.display().to_string())
    };
    let leaf_ok = leaf_check.is_ok();
    check("VM cgroup v2 leaf", Severity::Required, leaf_check);
    if !leaf_ok {
        return Report { findings };
    }

    let current_bytes = cgroup::read_u64(&dir.join("memory.current"));
    let swapped = cgroup::read_u64(&dir.join("memory.swap.current")).unwrap_or(0);
    let mem_ctrl = match current_bytes {
        Some(current) => Ok(format!(
            "memory.current={} MiB, memory.swap.current={} MiB",
            current >> 20,
            swapped >> 20
        )),
        None => Err(format!(
            "cannot read {}/memory.current (enable +memory in parent cgroup.subtree_control)",
            dir.display()
        )),
    };
    check("VM memory controller", Severity::Required, mem_ctrl);

    let psi = read_psi(&dir.join("memory.pressure"));
    let limit = f64::from(PSI_LIMIT_BPS) / 100.0;
    let psi_check = match psi {
        Some(p) => Ok(format!(
            "some avg10={:.2}%, full avg10={:.2}% (under pressure from {limit:.2}%)",
            f64::from(p.some_avg10_bps) / 100.0,
            f64::from(p.full_avg10_bps) / 100.0,
        )),
        None => Err(format!(
            "cannot read {}/memory.pressure: no cold memory is reclaimed for a VM whose pressure \
             the kernel doesn't say (check CONFIG_PSI)",
            dir.display()
        )),
    };
    check("VM cgroup PSI", Severity::Required, psi_check);

    let swap_room = cgroup::swap_room(&path);
    let swap_check = match swap_room {
        Some(0) => Err(format!(
            "effective memory.swap.max headroom is 0 bytes on {} or an ancestor: set \
             memory.swap.max=max (or non-zero) so that its cold pages can be compressed into zram",
            dir.display()
        )),
        Some(room) => Ok(format!("{} MiB free within cgroup memory.swap.max", room >> 20)),
        None => Ok("unlimited (memory.swap.max=max)".into()),
    };
    check("VM swap headroom", Severity::Required, swap_check);

    let reclaim_access = |dir: &std::path::Path, whose: &str| {
        let reclaim = dir.join("memory.reclaim");
        // cladefs: outside the simulation: cgroupfs, and none of this is built under madsim.
        match std::fs::OpenOptions::new().write(true).open(&reclaim) {
            Ok(_) => Ok(format!("{} writable by the current user", reclaim.display())),
            Err(err) => Err(format!(
                "cannot open {} for write, {whose}: {err} (Linux 6.1 or later; run cladefsd with \
                 CAP_DAC_OVERRIDE, or give its user that file and set \
                 [memory].vm_cgroup_delegated)",
                reclaim.display()
            )),
        }
    };
    let over = cgroup::dir(&cgroup::common(&own, &[&path]));
    let shared = reclaim_access(&over, "of the lowest cgroup over the daemon and this VM");
    check("shared memory.reclaim access", Severity::Required, shared);
    let vms_own = reclaim_access(&dir, "of this VM's cgroup");
    check("VM's memory.reclaim access", Severity::Required, vms_own);

    // cladefs: outside the simulation: procfs, and none of this is built under madsim.
    let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let swap = HostSwap::of(&meminfo);
    let share = if swap.room() == 0 {
        Err(format!(
            "host SwapFree={} MiB <= reserve={} MiB (SwapTotal={} MiB): nothing is reclaimed until \
             host swap has headroom",
            swap.free >> 20,
            swap.reserve() >> 20,
            swap.total >> 20
        ))
    } else if let Some(current_bytes) = current_bytes {
        let share = vm_share(VmCgroup { current_bytes, swap_room, psi }).min(swap.room());
        if share > 0 {
            Ok(format!("up to {} MiB a second, as the host runs short", share >> 20))
        } else if current_bytes <= MIN_RESIDENT {
            Ok(format!(
                "none while it holds {} MiB, within the {} MiB of a VM's working set",
                current_bytes >> 20,
                MIN_RESIDENT >> 20
            ))
        } else if psi.is_some_and(stalls) {
            Ok(format!("none now, as it is under memory pressure (from {limit:.2}%)"))
        } else {
            Ok("none, as it is too small, or may swap too little".into())
        }
    } else {
        Ok("waiting on memory controller".into())
    };
    check("VM's share of shared reclaim", Severity::Warning, share);

    Report { findings }
}

impl Report {
    /// Logs each finding: those passing as information, a warning's problem as a warning, a
    /// requirement's as an error.
    pub fn log(&self) {
        for Finding { check, severity, found } in &self.findings {
            match (found, severity) {
                (Ok(found), _) => log::info!("cladefsd: doctor: {check}: {found}"),
                (Err(wrong), Severity::Warning) => log::warn!("cladefsd: doctor: {check}: {wrong}"),
                (Err(wrong), Severity::Required) => {
                    log::error!("cladefsd: doctor: {check}: {wrong}")
                }
            }
        }
    }

    /// What of the host the daemon refuses to start without, if anything: each requirement
    /// failing, named.
    pub fn refusal(&self) -> Option<String> {
        let failed: Vec<String> = (self.findings.iter())
            .filter(|finding| finding.severity == Severity::Required)
            .filter_map(|Finding { check, found, .. }| {
                found.as_ref().err().map(|wrong| format!("{check}: {wrong}"))
            })
            .collect();
        (!failed.is_empty()).then(|| failed.join("; "))
    }
}

/// One line a finding: `ok`, `warning` or `refused`, the check, and what it found.
impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for Finding { check, severity, found } in &self.findings {
            let (mark, said) = match (found, severity) {
                (Ok(found), _) => ("ok", found),
                (Err(wrong), Severity::Warning) => ("warning", wrong),
                (Err(wrong), Severity::Required) => ("refused", wrong),
            };
            writeln!(f, "{mark:<8} {check}: {said}")?;
        }
        Ok(())
    }
}

/// Checks the host at a boot needing `needs`: every finding logged, and the boot refused if a
/// requirement failed. Outside the simulation, whose hosts share its process's (`boot_daemon`).
#[cfg(not(madsim))]
pub(super) fn at_boot(needs: Needs) -> anyhow::Result<()> {
    let report = examine(needs);
    report.log();
    match report.refusal() {
        Some(refused) => anyhow::bail!("the host lacks what the extent daemon needs: {refused}"),
        None => Ok(()),
    }
}

/// The host's page size, which slabs must be a whole number of (`slabs::pages_fit`): anything
/// asking it panics otherwise.
fn page_size() -> Result<String, String> {
    // SAFETY: sysconf has no preconditions.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let size = u64::try_from(size).map_err(|_| format!("sysconf(_SC_PAGESIZE) said {size}"))?;
    match cladefs_core::slabs::pages_fit(size) {
        true => Ok(format!("{size} bytes")),
        false => Err(format!("pages of {size} bytes: slabs need pages of 4 KiB to 1 MiB")),
    }
}

/// The soft limit of open files, which the daemon raised to the hard one first
/// (`raise_open_files_limit`): a warning under [`crate::open_files_floor`], its own files and its
/// floor of cells' at their most, as it runs then, refusing connections past what the limit
/// leaves (`server::most_connections`). It refused to start under it before (board 8595); the
/// user, 2026-11-26: a warning, production's limit being far higher (`LimitNOFILE=1048576`).
fn open_files() -> Result<String, String> {
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: A plain system call writing the process's limit into `limit`.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(format!("reading RLIMIT_NOFILE: {}", std::io::Error::last_os_error()));
    }
    let (soft, floor) = (limit.rlim_cur, crate::open_files_floor());
    let cells = soft.saturating_sub(crate::OWN_OPEN_FILES) / crate::cell_open_files();
    match soft >= floor {
        true => Ok(format!("{soft} (room for {cells} cells' files at their most)")),
        false => Err(format!(
            "RLIMIT_NOFILE is {soft}, under the {floor} for {} cells' files at their most: the \
             daemon serves room for {cells}; raise its hard limit (LimitNOFILE= of its systemd \
             unit, or ulimit -Hn; on macOS, kern.maxfilesperproc too)",
            crate::FLOOR_CELLS
        )),
    }
}

/// Whether the kernel names a socket's peer process by a pidfd (`SO_PEERPIDFD`, Linux 6.5), which
/// the daemon knows a VM process by, to kill it and no other (board 8533).
fn peer_pidfds() -> Result<String, String> {
    match crate::server::require_peer_pidfds() {
        Ok(()) if cfg!(all(target_os = "linux", not(madsim))) => Ok("supported".into()),
        Ok(()) => Ok("not needed here".into()),
        Err(err) => Err(err.to_string()),
    }
}

/// The most mappings a process may make (`vm.max_map_count`), which VM processes' windows budget
/// their runs of pages by (`dax::uffd::budget`): a warning at Linux's default, which caps them,
/// none where the host limits none.
fn max_map_count() -> Result<String, String> {
    /// What a host of many VMs' windows wants at least.
    const WANTED: u64 = 262_144;
    match cladefs_core::pages::max_map_count() {
        Ok(None) => Ok("no limit here".into()),
        Ok(Some(count)) if count >= WANTED => Ok(count.to_string()),
        Ok(Some(count)) => Err(format!(
            "{count}, under the {WANTED} a host of many VMs' windows wants: their windows map \
             fewer runs of pages at once (sysctl vm.max_map_count=1048576)"
        )),
        Err(err) => Err(format!("reading /proc/sys/vm/max_map_count: {err}")),
    }
}

/// The memory governor's floor on this host (`governor::floor_for`).
#[cfg(all(target_os = "linux", not(madsim), not(feature = "tests-kms")))]
fn governed_floor(configured: Option<u64>) -> Result<u64, String> {
    let host =
        crate::governor::host_memory().map_err(|err| format!("reading /proc/meminfo: {err}"))?;
    Ok(crate::governor::floor_for(crate::governor::limit(host.total), configured))
}

/// Whether the kernel says how long memory pressure stalled tasks (PSI, `CONFIG_PSI`), which the
/// governor goes by, or guesses from watermarks without, as shared reclaim asks for nothing.
#[cfg(all(target_os = "linux", not(madsim), not(feature = "tests-kms")))]
fn psi() -> Result<String, String> {
    // The real kernel's /proc, outside the simulation, as the cfg above says.
    match std::fs::read_to_string("/proc/pressure/memory") {
        Ok(_) => Ok("/proc/pressure/memory".into()),
        Err(err) => Err(format!(
            "reading /proc/pressure/memory: {err}: the governor goes by watermarks alone, and \
             reclaims no cold memory (a kernel with CONFIG_PSI, not psi=0)"
        )),
    }
}

/// Advisory check that host logical swap is sized for many idle VMs' memory, compressed in zram (at
/// least half of `MemTotal`, with `MemTotal` recommended by `cladefsd --setup-host`).
#[cfg(all(target_os = "linux", not(madsim), not(feature = "tests-kms")))]
fn swap_sizing() -> Result<String, String> {
    // cladefs: outside the simulation: procfs, and not built under madsim.
    let meminfo = std::fs::read_to_string("/proc/meminfo")
        .map_err(|err| format!("reading /proc/meminfo: {err}"))?;
    let Some((total, _)) = crate::governor::meminfo_of(&meminfo) else {
        return Err("missing MemTotal in /proc/meminfo".into());
    };
    let swap_total = crate::governor::swap_total_of(&meminfo);
    let half = total / 2;
    if swap_total >= half {
        Ok(format!(
            "{} MiB ({:.0}% of {} MiB MemTotal)",
            swap_total >> 20,
            (swap_total as f64 / total.max(1) as f64) * 100.0,
            total >> 20
        ))
    } else {
        Err(format!(
            "SwapTotal is {} MiB (< 50% of {} MiB MemTotal): each idle VM leaves ~30-40 MiB in \
             zram (~37 GiB logical for 1,000 VMs); size zstd zram to MemTotal via `cladefsd \
             --setup-host`",
            swap_total >> 20,
            total >> 20
        ))
    }
}

/// Whether shared reclaim can take the daemon's cold memory, its cache's, and tell it from its
/// VMs' RAM: by what of it is in swap, which the root cgroup doesn't count.
#[cfg(all(target_os = "linux", not(madsim), not(feature = "tests-kms")))]
fn own_swap(daemon: Option<libc::pid_t>) -> Result<String, String> {
    use crate::governor::cgroup;
    let own = cgroup::of_process(daemon)?;
    let swapped = cgroup::dir(&own).join("memory.swap.current");
    match (cgroup::read_u64(&swapped), cgroup::swap_room(&own)) {
        (None, _) => Err(format!(
            "no {}: run the daemon in a cgroup of its own, not the root's, or its cold cache stays \
             in memory at its VMs' expense",
            swapped.display()
        )),
        (_, Some(0)) => Err(format!(
            "memory.swap.max leaves {} nothing to swap: remove it (MemorySwapMax= of its unit), or \
             its cold cache stays in memory at its VMs' expense",
            cgroup::dir(&own).display()
        )),
        (Some(bytes), _) => Ok(format!("may be swapped, {} MiB of it is", bytes >> 20)),
    }
}

/// Whether the daemon's own cgroup leaves its memory to the governor and to shared reclaim: its
/// cache is its VMs', which use it from their cgroups. Protected there (`memory.min`,
/// `memory.low`), the kernel keeps cold cache and takes the VMs' memory for it; limited there
/// (`memory.high`, `memory.max`), it takes the daemon's at the limit, however hot, seeing no VM use
/// it (measured: board 14532).
#[cfg(all(target_os = "linux", not(madsim), not(feature = "tests-kms")))]
fn own_memory_limits(daemon: Option<libc::pid_t>) -> Result<String, String> {
    use crate::governor::cgroup;
    let dir = cgroup::dir(&cgroup::of_process(daemon)?);
    let set = |file: &str, unset: Option<u64>| {
        let limit = cgroup::read_limit(&dir.join(file)).filter(|limit| *limit != unset)?;
        Some(limit.map_or_else(|| format!("{file}=max"), |bytes| format!("{file}={bytes}")))
    };
    let protected: Vec<String> =
        ["memory.min", "memory.low"].iter().filter_map(|file| set(file, Some(0))).collect();
    let limited: Vec<String> =
        ["memory.high", "memory.max"].iter().filter_map(|file| set(file, None)).collect();
    let mut wrong = Vec::new();
    if !protected.is_empty() {
        wrong.push(format!(
            "{} keeps the daemon's cold cache in memory at its VMs' expense",
            protected.join(", ")
        ));
    }
    if !limited.is_empty() {
        wrong.push(format!(
            "{} has the kernel swap the daemon's cache out at that limit, however hot, whatever \
             the host has free",
            limited.join(", ")
        ));
    }
    match wrong.is_empty() {
        true => Ok(format!("none set on {}", dir.display())),
        false => Err(format!(
            "{} on {}: remove them (MemoryMin=, MemoryLow=, MemoryHigh=, MemoryMax= of its unit), \
             as the governor bounds a governed daemon's memory",
            wrong.join("; "),
            dir.display()
        )),
    }
}
