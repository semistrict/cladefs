// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The guest kernel's own KVM, which a guest that runs VMs uses, keeps a PV spinlock's kick across
//! an async page-ready ([`crate::kvm_pv_kick`], board 19089).
//!
//! The host's KVM is asked the same first, and its answer goes to the case's log: where it loses
//! kicks, any guest with two vCPUs or more may soft-lock while its memory is paged in, whatever its
//! own KVM does. That fails no case, as the host's kernel isn't cladefs's.

use macros::{guest, host};

pub struct TestNestedKvmPvKick;

#[host]
mod host {
    use super::*;
    use crate::common::{cladefs_guest_should_run, setup_rootfs};
    use crate::vm::Vm;
    use crate::{ShouldRun, Test, TestSetup};

    /// Why the host's KVM can't have its guests run [`crate::kvm_pv_kick`]'s VM, if it can't.
    fn cannot_nest() -> Option<&'static str> {
        let on = |parameter: &str| {
            // Not found: the module of the other vendor's CPUs.
            std::fs::read_to_string(format!("/sys/module/{parameter}"))
                .is_ok_and(|on| ["1", "Y"].contains(&on.trim()))
        };
        if on("kvm_amd/parameters/nested") {
            None
        } else if !on("kvm_intel/parameters/nested") {
            Some("the host's KVM has nested virtualization off")
        } else if !on("kvm_intel/parameters/unrestricted_guest") {
            // Nor has a guest's KVM any then.
            Some("the host's KVM has no unrestricted guests, for real mode")
        } else {
            None
        }
    }

    impl Test for TestNestedKvmPvKick {
        fn linux_only(&self) -> Option<&'static str> {
            Some("KVM's async page faults")
        }

        fn should_run(&self) -> ShouldRun {
            if !cfg!(target_arch = "x86_64") {
                return ShouldRun::No("only x86-64's KVM has async page faults and PV kicks");
            }
            if let Some(why) = cannot_nest() {
                return ShouldRun::No(why);
            }
            cladefs_guest_should_run()
        }

        fn timeout_secs(&self) -> u64 {
            60
        }

        fn start_vm(self: Box<Self>, test_setup: TestSetup) -> anyhow::Result<()> {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            eprintln!("the host's KVM: a PV kick is {:?}", crate::kvm_pv_kick::probe()?);
            let mut vm = Vm::new(2, 512)?;
            vm.guest_kernel()?;
            vm.enter(&setup_rootfs(&test_setup)?, &test_setup.test_case)
        }
    }
}

#[guest]
mod guest {
    use super::*;
    use crate::Test;

    impl Test for TestNestedKvmPvKick {
        #[cfg(target_arch = "x86_64")]
        fn in_guest(self: Box<Self>) {
            use crate::kvm_pv_kick::{Kick, probe};
            let kick = probe().unwrap_or_else(|err| panic!("the guest's KVM: {err:#}"));
            assert_eq!(kick, Kick::Kept, "the guest's KVM loses a PV kick: it lacks patch 0028");
            println!("OK");
        }
    }
}
