// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Page faults of `/dev/vext0`'s DAX mappings against what else changes a file, on ext4 `-o dax`
//! over an `F_DISK` cell.
//!
//! 1. `write`: makes the ext4 and runs the program of the cases (`test_dax_disk_faults/faults.c`):
//!    a truncate that waits for a pin of a folio another process keeps mapping (the guest
//!    kernel's patch 0024), stores
//!    through a small mapping into a file's 2 MiB entry, and fsyncs racing the faults of the pages
//!    they flush. It keeps its cases' last files (`--keep`), each described by a `KEEP` line of
//!    what it must hold, which go into `kept.log` on the disk; it checks them all
//!    (`--check-kept`), unmounts, and fails on any kernel warning, BUG or oops.
//! 2. `verify`: a second VM on the same cell mounts it and checks the kept files again, every
//!    byte, from the host's copy: what a fault path dropped of `F_DISK`'s dirty tracking the
//!    host never got, and this VM reads the old bytes. Then it checks the ext4 (`e2fsck -f -n`).

use macros::{guest, host};

pub struct TestDaxDiskFaults;

const ROLE: &str = "CLADEFS_DAX_FAULTS_ROLE";
const MIB: u64 = 1 << 20;
#[cfg(feature = "host")]
const WINDOW: u64 = 1024 * MIB;
const CAPACITY: u64 = 1024 * MIB;

#[host]
mod host {
    use super::*;
    use crate::common::{
        cladefs_guest_should_run, create_disk_cell, guest_kernel_slowness, setup_rootfs,
    };
    use crate::rootfs::{ContextFile, Image};
    use crate::vm::Vm;
    use crate::{ShouldRun, Test, TestOutcome, TestSetup};
    use anyhow::Context;
    use std::ffi::CString;
    use std::path::{Path, PathBuf};

    const CONTAINERFILE: &str = "\
FROM alpine:3.22
RUN apk add --no-cache e2fsprogs util-linux build-base linux-headers
COPY faults.c /tmp/faults.c
RUN gcc -O2 -Wall -Wextra -Werror -pthread -static /tmp/faults.c -o /usr/local/bin/dax-faults \
    && rm -f /tmp/faults.c \
    && apk del --no-cache build-base linux-headers
";

    const IMAGE: Image = Image {
        containerfile: CONTAINERFILE,
        downloads: &[],
        files: &[ContextFile {
            name: "faults.c",
            contents: include_str!("test_dax_disk_faults/faults.c"),
        }],
    };

    fn boot_vm(
        test_setup: &TestSetup,
        root: &Path,
        role: &str,
        cell: cladefs::CellId,
        daemon_sock: &Path,
    ) -> anyhow::Result<()> {
        let mut vm = Vm::new(4, 1024)?;
        vm.memory_backend(daemon_sock);
        vm.guest_kernel()?;
        vm.cell_id_served("disk", cell, CAPACITY, 0, daemon_sock);
        vm.disk_window(WINDOW);
        vm.env(&CString::new(format!("{ROLE}={role}"))?);
        vm.root_image(&format!("{role}.rootfs.ext4"));
        let fc = vm.spawn_api(root, &test_setup.test_case, role, &Vm::api_socket(role))?;
        fc.wait_clean(role)?;
        Ok(())
    }

    impl Test for TestDaxDiskFaults {
        fn should_run(&self) -> ShouldRun {
            cladefs_guest_should_run()
        }

        fn rootfs_image(&self) -> Option<Image> {
            Some(IMAGE)
        }

        fn timeout_secs(&self) -> u64 {
            // The release kernel's run takes well under a minute; a debug kernel's checks, longer.
            (240.0 * guest_kernel_slowness().unwrap_or(1.0)) as u64
        }

        fn start_vm(self: Box<Self>, test_setup: TestSetup) -> anyhow::Result<()> {
            let root = setup_rootfs(&test_setup)?;
            let cladefsd: PathBuf =
                std::env::var_os("CLADEFSD").context("CLADEFSD not set")?.into();
            let cell = create_disk_cell(&cladefsd, CAPACITY)?;
            boot_vm(&test_setup, &root, "write", cell, &cladefsd)?;
            boot_vm(&test_setup, &root, "verify", cell, &cladefsd)?;
            Ok(())
        }

        fn check(self: Box<Self>, stdout: Vec<u8>, _test_setup: TestSetup) -> TestOutcome {
            let output = String::from_utf8_lossy(&stdout);
            if output.contains("WRITE_OK") && output.contains("VERIFY_OK") {
                TestOutcome::Pass
            } else {
                TestOutcome::Fail(format!("unexpected output:\n{output}"))
            }
        }
    }
}

#[guest]
mod guest {
    use super::*;
    use crate::Test;
    use crate::crash_harness::guest::{MNT, fsck, mkfs, mount_dax, umount, wait_for_disk};
    use crate::guest_dax::run;
    use crate::guest_init::{complain_out, say_out};
    use nix::libc;
    use std::fs;
    use std::io::Write;
    use std::process::{Command, Stdio};

    /// The `KEEP` lines of the write VM's run of the cases, on the disk for the verify VM.
    const KEPT: &str = "/mnt/disk/kept.log";

    fn dir() -> String {
        format!("{MNT}/faults")
    }

    /// The kernel's log since it was last cleared (since it booted, in the verify VM): what it said
    /// went wrong, a line each. That is what the runner fails a console on
    /// (`kernel_complaints::complaints_in`), whose rule a list of this test's own once missed: it
    /// took the host CPU's boot advisories ("Speculative Return Stack Overflow: WARNING: See
    /// ...", on GitHub's AMD runners) for a complaint (board 19020). Added to it are a task's
    /// stack ("Call Trace"), such as a blocked task's report, which the runner lets by, and a
    /// leaked `nrpages`.
    fn assert_kernel_quiet(phase: &str) {
        let output = Command::new("dmesg").output().expect("dmesg");
        assert!(output.status.success(), "dmesg exited {}", output.status);
        let log = String::from_utf8_lossy(&output.stdout);
        let complained = crate::kernel_complaints::complaints_in(&log);
        let complaints: Vec<&str> = log
            .lines()
            .filter(|line| {
                complained.contains(line)
                    || ["Call Trace", "nrpages"].iter().any(|word| line.contains(word))
            })
            .collect();
        assert!(complaints.is_empty(), "the kernel complained {phase}:\n{}", complaints.join("\n"));
    }

    /// Runs the cases' program with `args`, `input` its standard input, its lines into the log;
    /// asserts it exited 0. Its standard output.
    fn run_faults(args: &[&str], input: Stdio) -> String {
        let output = Command::new("/usr/local/bin/dax-faults")
            .args(args)
            .arg(dir())
            .stdin(input)
            .stderr(Stdio::from(std::io::stderr()))
            .output()
            .expect("dax-faults");
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        for line in text.lines() {
            complain_out(line);
        }
        assert!(output.status.success(), "dax-faults {args:?} exited {}:\n{text}", output.status);
        text
    }

    /// Checks every file `KEPT` describes, byte by byte.
    fn check_kept() {
        let kept = fs::File::open(KEPT).unwrap_or_else(|e| panic!("{KEPT}: {e}"));
        let text = run_faults(&["--check-kept"], Stdio::from(kept));
        assert!(
            text.contains(" ok, 0 failed ==="),
            "a kept file lost a write the host never got:\n{text}"
        );
    }

    /// The write VM's work: the cases, keeping their files, then those checked.
    fn write() {
        mkfs();
        mount_dax();
        fs::create_dir_all(dir()).unwrap();
        run("dmesg", &["--clear"]);
        let text = run_faults(&["--keep"], Stdio::null());
        assert!(text.contains("=== SUMMARY: 0 failures"), "a case failed:\n{text}");
        let kept: Vec<&str> = text.lines().filter(|line| line.contains("KEEP case=")).collect();
        assert!(!kept.is_empty(), "the cases kept no files:\n{text}");
        assert_kernel_quiet("running the cases");
        let mut log = fs::File::create(KEPT).unwrap_or_else(|e| panic!("{KEPT}: {e}"));
        log.write_all(format!("{}\n", kept.join("\n")).as_bytes()).unwrap();
        log.sync_all().unwrap();
        drop(log);
        check_kept();
        // SAFETY: plain sync(2).
        unsafe { libc::sync() };
        // Unmounting evicts the inodes: a leaked nrpages is a BUG in clear_inode().
        umount();
        assert_kernel_quiet("checking the kept files and unmounting");
    }

    impl Test for TestDaxDiskFaults {
        fn in_guest(self: Box<Self>) {
            wait_for_disk(CAPACITY);
            match std::env::var(ROLE).expect("role env").as_str() {
                "write" => {
                    write();
                    say_out("WRITE_OK");
                }
                "verify" => {
                    mount_dax();
                    check_kept();
                    umount();
                    fsck();
                    assert_kernel_quiet("reading the kept files back");
                    say_out("VERIFY_OK");
                }
                other => panic!("unexpected role {other:?}"),
            }
        }
    }
}
