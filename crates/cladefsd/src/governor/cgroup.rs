// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cgroup v2, as the memory governor and the doctor read it: which cgroup a process is in, what one
//! holds and is limited to, and the lowest one over several ([`common`]). A cgroup is named by its
//! path from the mount ([`ROOT`]), without a leading slash; the root's is empty.

#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};

/// Where cgroup v2 is mounted, which governed mode requires (`super::governed_checks`).
pub const ROOT: &str = "/sys/fs/cgroup";

/// The path of the cgroup `/proc/<pid>/cgroup` names (`0::/<path>`): none for the root, and none
/// for one outside this process's cgroup namespace (`/../..`).
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn path_of(proc_cgroup: &str) -> Option<&str> {
    let path = proc_cgroup.lines().find_map(|line| line.strip_prefix("0::"))?.trim();
    let trimmed = path.trim_matches('/');
    if trimmed.is_empty() || trimmed.split('/').any(|part| part.is_empty() || part == "..") {
        return None;
    }
    Some(trimmed)
}

/// The path of process `pid`'s cgroup, this one's if none is given: `None` for the root.
#[cfg(all(target_os = "linux", not(madsim)))]
pub(crate) fn of_process(pid: Option<libc::pid_t>) -> Result<Option<String>, String> {
    let file = match pid {
        Some(pid) => format!("/proc/{pid}/cgroup"),
        None => "/proc/self/cgroup".to_owned(),
    };
    // The real kernel's procfs, outside the simulation, as the cfg above says.
    let raw = std::fs::read_to_string(&file).map_err(|err| format!("reading {file}: {err}"))?;
    Ok(path_of(&raw).map(str::to_owned))
}

/// The directory of the cgroup at `path`.
#[cfg(target_os = "linux")]
pub(crate) fn dir(path: &str) -> PathBuf {
    match path {
        // Joined, an empty path would leave a slash at the end.
        "" => PathBuf::from(ROOT),
        path => Path::new(ROOT).join(path),
    }
}

/// The directory of the cgroup `/proc/<pid>/cgroup` names, the root's for `0::/`, so that a
/// container in a cgroup namespace of its own, limited there, is looked at (review 461 #2934):
/// none for one outside the namespace, or a malformed path.
#[cfg(all(target_os = "linux", not(madsim)))]
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(super) fn dir_of(proc_cgroup: &str) -> Option<PathBuf> {
    let path = proc_cgroup.lines().find_map(|line| line.strip_prefix("0::"))?.trim();
    match path {
        "/" => Some(PathBuf::from(ROOT)),
        path if path.starts_with('/') => path_of(proc_cgroup).map(dir),
        _ => None,
    }
}

/// Whether the cgroup at `path` is the one at `other`, or over it.
#[cfg_attr(any(not(target_os = "linux"), madsim), allow(dead_code))]
pub(crate) fn holds(path: &str, other: &str) -> bool {
    std::path::Path::new(other).starts_with(path)
}

/// The path of the lowest cgroup over the one at `own`, the root if none, and every one of
/// `others`: whole names compared, so that `a/b` isn't over `a/bc`.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn common<S: AsRef<str>>(own: Option<&str>, others: &[S]) -> String {
    let mut common: Vec<&str> = own.map_or_else(Vec::new, |own| own.split('/').collect());
    for other in others {
        let shared = common.iter().zip(other.as_ref().split('/')).take_while(|(a, b)| *a == b);
        common.truncate(shared.count());
    }
    common.join("/")
}

/// What the cgroup at `dir` leaves room for, if it is limited: its limit (memory.max) less what it
/// holds (memory.current), of which its inactive files' pages (memory.stat's inactive_file) are
/// reclaimable.
#[cfg(target_os = "linux")]
pub(super) fn room(dir: &Path) -> std::io::Result<Option<u64>> {
    Ok(max_and_room(dir)?.map(|(_, room)| room))
}

#[cfg(target_os = "linux")]
pub(super) fn max_and_room(dir: &Path) -> std::io::Result<Option<(u64, u64)>> {
    // Reading Linux cgroupfs memory limits runs outside the simulation.
    let read = |file: &str| match std::fs::read_to_string(dir.join(file)) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    };
    let (Some(max_raw), Some(current), Some(stat)) =
        (read("memory.max")?, read("memory.current")?, read("memory.stat")?)
    else {
        return Ok(None);
    };
    // Reject an invalid limit in the else branch.
    let Some(max) = max_raw.trim().parse::<u64>().ok() else {
        return Ok(None);
    };
    Ok(room_of(&max_raw, &current, &stat).map(|room| (max, room)))
}

/// A cgroup's room, of its memory.max, memory.current and memory.stat: none if unlimited.
pub fn room_of(max: &str, current: &str, stat: &str) -> Option<u64> {
    // max, unlimited, is no number: no room said.
    let max: u64 = max.trim().parse().ok()?;
    // Not a number: no room said, as for a cgroup unlimited.
    let current: u64 = current.trim().parse().ok()?;
    // Not a number: none inactive, as a kernel without the field has none.
    let inactive: u64 = stat
        .lines()
        .find_map(|line| line.strip_prefix("inactive_file "))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    Some((max + inactive).saturating_sub(current))
}

/// The number in the cgroup file at `path`.
#[cfg(all(target_os = "linux", not(madsim)))]
pub(crate) fn read_u64(path: &Path) -> Option<u64> {
    // Missing cgroup file (process exited or memory controller absent): skip this cgroup
    // (cgroupfs runs outside the simulation).
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// The limit in the cgroup file at `path`: `Some(None)` if it is `max`, none.
#[cfg(all(target_os = "linux", not(madsim)))]
pub(crate) fn read_limit(path: &Path) -> Option<Option<u64>> {
    // Missing cgroup file (process exited or swap controller absent): skip this cgroup
    // (cgroupfs runs outside the simulation).
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed == "max" {
        return Some(None);
    }
    // Unparseable numeric limit: ignore this cgroup rather than guessing.
    Some(Some(trimmed.parse().ok()?))
}

/// What the cgroup at `leaf` may still swap out: the least `memory.swap.max` leaves, its own and
/// each ancestor's; none if none limits it.
#[cfg(all(target_os = "linux", not(madsim)))]
pub(crate) fn swap_room(leaf: &Path) -> Option<u64> {
    let mut dir = leaf.to_path_buf();
    let mut tightest: Option<u64> = None;
    loop {
        if let Some(Some(max)) = read_limit(&dir.join("memory.swap.max")) {
            let held = read_u64(&dir.join("memory.swap.current")).unwrap_or(0);
            let room = max.saturating_sub(held);
            tightest = Some(tightest.map_or(room, |best| best.min(room)));
        }
        if !dir.pop() || dir == Path::new(ROOT) || dir == Path::new("/sys/fs") {
            return tightest;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::common;

    #[test]
    fn the_common_cgroup_is_found_by_whole_names() {
        const NONE: &[&str] = &[];
        for (own, others, over) in [
            // Production's: the daemon a service, its VMs in a tree of the VM manager's.
            (Some("cladefs.slice/cladefsd.service"), &["vms/a", "vms/b"][..], ""),
            (
                Some("cladefs.slice/cladefsd.service"),
                &["cladefs.slice/vms/a", "cladefs.slice/vms/b"],
                "cladefs.slice",
            ),
            // Names that start alike are not one.
            (Some("a/b"), &["a/bc"], "a"),
            (Some("ab"), &["a"], ""),
            // One of them over the rest is it.
            (Some("a/b"), &["a/b/c", "a/b"], "a/b"),
            (Some("a/b/c"), &["a/b"], "a/b"),
            // The daemon in the root, or alone.
            (None, &["vms/a"], ""),
            (None, NONE, ""),
            (Some("a/b"), NONE, "a/b"),
        ] {
            assert_eq!(common(own, others), over, "{own:?} and {others:?}");
        }
    }
}
