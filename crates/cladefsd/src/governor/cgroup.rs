// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cgroup v2, as the memory governor and the doctor read it: which cgroup a process is in, what one
//! holds and is limited to, and the lowest one over several ([`common`]). A cgroup is named by its
//! path from the mount ([`ROOT`]), without a leading slash; the root's is empty.

#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};

/// Where cgroup v2 is mounted, which the governor requires (`super::governed_checks`).
pub const ROOT: &str = "/sys/fs/cgroup";

/// The path of the cgroup `/proc/<pid>/cgroup` names (`0::/<path>`), the root's for `0::/`, as in
/// a container in a cgroup namespace of its own, limited there (review 461 #2934): none for one
/// outside this process's cgroup namespace (`/../..`), or a malformed path.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn path_of(proc_cgroup: &str) -> Option<&str> {
    let named = proc_cgroup.lines().find_map(|line| line.strip_prefix("0::"))?;
    let path = named.trim().strip_prefix('/')?;
    let known = path.is_empty() || !path.split('/').any(|name| name.is_empty() || name == "..");
    known.then_some(path)
}

/// The path of process `pid`'s cgroup, this one's if none is given.
#[cfg(all(target_os = "linux", not(madsim)))]
pub(crate) fn of_process(pid: Option<libc::pid_t>) -> Result<String, String> {
    let file = match pid {
        Some(pid) => format!("/proc/{pid}/cgroup"),
        None => "/proc/self/cgroup".to_owned(),
    };
    // The real kernel's procfs, outside the simulation, as the cfg above says.
    let raw = std::fs::read_to_string(&file).map_err(|err| format!("reading {file}: {err}"))?;
    let path = path_of(&raw).ok_or_else(|| out_of_view(&file, &raw))?;
    Ok(path.to_owned())
}

/// What to say of the `/proc/<pid>/cgroup` at `file`, `raw`, which names no cgroup under [`ROOT`].
#[cfg(all(target_os = "linux", not(madsim)))]
pub(crate) fn out_of_view(file: &str, raw: &str) -> String {
    format!("{file} names no cgroup v2 in this process's cgroup namespace: {:?}", raw.trim())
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

/// The directories of the cgroup at `path` and of each over it, up to the root, which has limits of
/// its own where it is a cgroup namespace's.
#[cfg(target_os = "linux")]
pub(crate) fn up_from(path: &str) -> impl Iterator<Item = PathBuf> {
    std::iter::successors(Some(dir(path)), |dir| dir.parent().map(Path::to_owned))
        .take_while(|dir| dir.starts_with(ROOT))
}

/// The names of the cgroups in the one at `dir`: none if it is a leaf.
#[cfg(all(target_os = "linux", not(madsim)))]
pub(crate) fn children(dir: &Path) -> Result<Vec<String>, String> {
    let said = |err: std::io::Error| format!("listing {}: {err}", dir.display());
    let mut children = Vec::new();
    // cgroupfs, outside the simulation, as the cfg above says.
    for entry in std::fs::read_dir(dir).map_err(said)? {
        let entry = entry.map_err(said)?;
        if entry.file_type().map_err(said)?.is_dir() {
            children.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    Ok(children)
}

/// Whether the cgroup at `path` is the one at `other`, or over it.
#[cfg_attr(any(not(target_os = "linux"), madsim), allow(dead_code, reason = "used only on Linux"))]
pub(crate) fn holds(path: &str, other: &str) -> bool {
    std::path::Path::new(other).starts_with(path)
}

/// The path of the lowest cgroup over the one at `own` and every one of `others`: whole names
/// compared, so that `a/b` isn't over `a/bc`.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn common<S: AsRef<str>>(own: &str, others: &[S]) -> String {
    // The root's path has no name in it, where a split gives an empty one.
    let names = |path| str::split(path, '/').filter(|name| !name.is_empty());
    let mut common: Vec<&str> = names(own).collect();
    for other in others {
        let shared = common.iter().zip(names(other.as_ref())).take_while(|(a, b)| *a == b);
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

/// What the cgroup at `path` may still swap out: the least `memory.swap.max` leaves, its own and
/// each one's over it; none if none limits it.
#[cfg(all(target_os = "linux", not(madsim)))]
pub(crate) fn swap_room(path: &str) -> Option<u64> {
    let room = |dir: PathBuf| {
        let max = read_limit(&dir.join("memory.swap.max"))??;
        let held = read_u64(&dir.join("memory.swap.current")).unwrap_or(0);
        Some(max.saturating_sub(held))
    };
    up_from(path).filter_map(room).min()
}

#[cfg(test)]
mod tests {
    use super::{common, path_of};

    #[test]
    fn the_common_cgroup_is_found_by_whole_names() {
        const NONE: &[&str] = &[];
        for (own, others, over) in [
            // Production's: the daemon a service, its VMs in a tree of the VM manager's.
            ("cladefs.slice/cladefsd.service", &["vms/a", "vms/b"][..], ""),
            (
                "cladefs.slice/cladefsd.service",
                &["cladefs.slice/vms/a", "cladefs.slice/vms/b"],
                "cladefs.slice",
            ),
            // Names that start alike are not one.
            ("a/b", &["a/bc"], "a"),
            ("ab", &["a"], ""),
            // One of them over the rest is it.
            ("a/b", &["a/b/c", "a/b"], "a/b"),
            ("a/b/c", &["a/b"], "a/b"),
            // A VM in the root, or the daemon there, or alone.
            ("a/b", &["a/c", ""], ""),
            ("", &["vms/a"], ""),
            ("", NONE, ""),
            ("a/b", NONE, "a/b"),
        ] {
            assert_eq!(common(own, others), over, "{own:?} and {others:?}");
        }
    }

    /// The root is a cgroup, one out of view is not: taken for none, a VM in the root would be
    /// left out of what [`common`] is over.
    #[test]
    fn the_root_is_told_from_a_cgroup_out_of_view() {
        for (proc_cgroup, path) in [
            ("0::/\n", Some("")),
            ("0::/vms/a\n", Some("vms/a")),
            ("1:cpu:/x\n0::/vms/a\n", Some("vms/a")),
            ("0::/../vms/a\n", None),
            ("0::/..\n", None),
            ("0::vms\n", None),
            ("0::/a//b\n", None),
            ("1:memory:/x\n", None),
            ("", None),
        ] {
            assert_eq!(path_of(proc_cgroup), path, "{proc_cgroup:?}");
        }
    }
}
