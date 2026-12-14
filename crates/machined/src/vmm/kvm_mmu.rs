// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What the host's KVM MMU costs for a VM's DAX windows, outside every budget (board 17371).
//!
//! KVM's shadow MMU keeps a reverse map and a write-tracking count for every page of every
//! memslot (`rmap` and `write_count`, ~10 bytes a 4 KiB page), allocated with `__vcalloc` for
//! all of a VM's memslots at once: neither cladefsd's governor nor the VM's cgroup (no
//! `memory.max`) bounds it, and a 10 TiB window costs ~26 GiB of it. With the TDP MMU, a VM
//! has no shadow MMU until its guest runs a nested guest, which machined hides from it
//! (`cpu_template::no_nested_x86_template`). Without the TDP MMU (`kvm.tdp_mmu` off, or
//! two-dimensional paging off, which it needs), KVM allocates them as each memslot is
//! registered, so on such a host machined refuses windows past [`EAGER_RMAP_WINDOWS`].

use tonic::Status;

/// The most bytes of DAX windows a VM may have on a host whose KVM allocates rmaps as memslots
/// are registered: the 512 GiB windows were capped at before they reached 16 TiB, ~1.25 GiB of
/// rmaps.
const EAGER_RMAP_WINDOWS: u64 = 512 << 30;

/// Refuses `windows` bytes of DAX windows for one VM where this host's KVM would allocate their
/// rmaps as their memslots are registered and they are past [`EAGER_RMAP_WINDOWS`].
pub(crate) fn check_windows(windows: u64) -> Result<(), Status> {
    check_windows_on(windows, sysfs_param)
}

/// [`check_windows`] with `param(module, name)` reading a KVM module's parameter (`None`: the
/// module or the parameter is not there).
fn check_windows_on(
    windows: u64,
    param: impl Fn(&str, &str) -> std::io::Result<Option<String>>,
) -> Result<(), Status> {
    // Only x86_64's KVM keeps rmaps; arm64's windows end at 512 GiB anyway.
    if !cfg!(target_arch = "x86_64") || windows <= EAGER_RMAP_WINDOWS {
        return Ok(());
    }
    if eager_rmaps(param)? {
        return Err(Status::failed_precondition(format!(
            "{windows} bytes of DAX windows: this host's KVM has no TDP MMU (kvm.tdp_mmu, \
             kvm_intel.ept or kvm_amd.npt off), so it would allocate ~10 bytes of host kernel \
             memory for each of their pages as they are registered, outside every budget; at most \
             {EAGER_RMAP_WINDOWS} bytes here, or turn the TDP MMU on"
        )));
    }
    Ok(())
}

/// Whether this host's KVM allocates a VM's rmaps as its memslots are registered: it has no
/// `kvm.tdp_mmu` (before Linux 5.10), or it is off, or the loaded vendor module's two-dimensional
/// paging (`kvm_intel.ept`, `kvm_amd.npt`), without which KVM uses no TDP MMU, is.
fn eager_rmaps(
    param: impl Fn(&str, &str) -> std::io::Result<Option<String>>,
) -> Result<bool, Status> {
    let flag = |module: &str, name: &str| -> Result<Option<bool>, Status> {
        let what = format!("/sys/module/{module}/parameters/{name}");
        let value = param(module, name)
            .map_err(|e| Status::failed_precondition(format!("reading {what}: {e}")))?;
        value
            .map(|v| match v.trim() {
                "Y" | "1" => Ok(true),
                "N" | "0" => Ok(false),
                other => {
                    Err(Status::failed_precondition(format!("{what}: {other:?} is not a boolean")))
                }
            })
            .transpose()
    };
    if flag("kvm", "tdp_mmu")? != Some(true) {
        return Ok(true);
    }
    // A host has one vendor's module loaded; the other's parameters are not there.
    let tdp = [flag("kvm_intel", "ept")?, flag("kvm_amd", "npt")?];
    Ok(tdp.contains(&Some(false)) || tdp == [None, None])
}

fn sysfs_param(module: &str, name: &str) -> std::io::Result<Option<String>> {
    match std::fs::read_to_string(format!("/sys/module/{module}/parameters/{name}")) {
        Ok(value) => Ok(Some(value)),
        // Not there: the module is not loaded, or the kernel predates the parameter.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host whose KVM parameters are `params` (`module`, `name`, value).
    fn host(
        params: &'static [(&str, &str, &str)],
    ) -> impl Fn(&str, &str) -> std::io::Result<Option<String>> {
        move |module, name| {
            Ok(params.iter().find(|p| p.0 == module && p.1 == name).map(|p| p.2.to_owned()))
        }
    }

    #[test]
    fn eager_rmaps_follow_the_tdp_mmu() {
        let cases: &[(&'static [(&str, &str, &str)], bool)] = &[
            (&[("kvm", "tdp_mmu", "Y\n"), ("kvm_amd", "npt", "1\n")], false),
            (&[("kvm", "tdp_mmu", "Y\n"), ("kvm_intel", "ept", "Y\n")], false),
            (&[("kvm", "tdp_mmu", "N\n"), ("kvm_amd", "npt", "1\n")], true),
            (&[("kvm", "tdp_mmu", "0\n"), ("kvm_intel", "ept", "Y\n")], true),
            (&[("kvm", "tdp_mmu", "Y\n"), ("kvm_amd", "npt", "0\n")], true),
            (&[("kvm", "tdp_mmu", "Y\n"), ("kvm_intel", "ept", "N\n")], true),
            // A kernel before the TDP MMU, and a host with no vendor module.
            (&[("kvm_intel", "ept", "Y\n")], true),
            (&[("kvm", "tdp_mmu", "Y\n")], true),
        ];
        for &(params, eager) in cases {
            assert_eq!(eager_rmaps(host(params)).unwrap(), eager, "{params:?}");
        }
        let garbled: &'static [_] = &[("kvm", "tdp_mmu", "maybe")];
        assert_eq!(eager_rmaps(host(garbled)).unwrap_err().code(), tonic::Code::FailedPrecondition);
        let unreadable = |_: &str, _: &str| Err(std::io::Error::other("EIO"));
        assert_eq!(eager_rmaps(unreadable).unwrap_err().code(), tonic::Code::FailedPrecondition);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn eager_rmaps_refuse_windows_past_512_gib() {
        let eager = host(&[("kvm", "tdp_mmu", "N\n"), ("kvm_amd", "npt", "1\n")]);
        let lazy = host(&[("kvm", "tdp_mmu", "Y\n"), ("kvm_amd", "npt", "1\n")]);
        for windows in [0, 1, EAGER_RMAP_WINDOWS] {
            assert!(check_windows_on(windows, &eager).is_ok(), "{windows}");
        }
        for windows in [EAGER_RMAP_WINDOWS + 1, 10 << 40, u64::MAX] {
            assert_eq!(
                check_windows_on(windows, &eager).unwrap_err().code(),
                tonic::Code::FailedPrecondition,
                "{windows}"
            );
            assert!(check_windows_on(windows, &lazy).is_ok(), "{windows}");
        }
    }
}
