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

    /// Whether the host's KVM lets its guests run VMs.
    fn nested() -> bool {
        ["kvm_amd", "kvm_intel"].iter().any(|module| {
            // Not found: the module of the other vendor's CPUs.
            std::fs::read_to_string(format!("/sys/module/{module}/parameters/nested"))
                .is_ok_and(|nested| ["1", "Y"].contains(&nested.trim()))
        })
    }

    impl Test for TestNestedKvmPvKick {
        fn linux_only(&self) -> Option<&'static str> {
            Some("KVM's async page faults")
        }

        fn should_run(&self) -> ShouldRun {
            if !cfg!(target_arch = "x86_64") {
                return ShouldRun::No("only x86-64's KVM has async page faults and PV kicks");
            }
            if !nested() {
                return ShouldRun::No("the host's KVM has nested virtualization off");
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
