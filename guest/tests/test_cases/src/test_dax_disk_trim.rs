// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Measures what trimming a DAX disk (`F_DISK`, `/dev/vext0`) costs, by the disk's size and by what
//! a discarded range holds (board 20178): ext4 trims one block group after another and waits for
//! each, 128 MiB at the most, so that a disk of 10 TiB takes 81,920 discards.
//!
//! The guest says what each took it; the daemon, how many discards it answered and how long it had
//! them, so that what is left is the guest's and the way between them.

use macros::{guest, host};

pub struct TestDaxDiskTrim {
    /// The disk's bytes.
    pub window: u64,
}

#[cfg(feature = "guest")]
const MIB: u64 = 1 << 20;
/// An ext4 block group: the most ext4 discards at once.
#[cfg(feature = "guest")]
const GROUP: u64 = 128 * MIB;

#[host]
mod host {
    use super::*;
    use crate::common::{
        ManagedDaemon, cladefs_guest_should_run, create_disk_cell, setup_rootfs, spawn_host_daemon,
    };
    use crate::vm::Vm;
    use crate::{ShouldRun, Test, TestOutcome, TestSetup};
    use anyhow::ensure;
    use std::ffi::OsStr;

    const CONTAINERFILE: &str = "\
FROM alpine:3.22
RUN apk add --no-cache e2fsprogs
";

    impl Test for TestDaxDiskTrim {
        fn should_run(&self) -> ShouldRun {
            cladefs_guest_should_run()
        }

        fn rootfs_image(&self) -> Option<crate::rootfs::Image> {
            Some(crate::rootfs::Image::new(CONTAINERFILE))
        }

        fn timeout_secs(&self) -> u64 {
            300
        }

        fn start_vm(self: Box<Self>, test_setup: TestSetup) -> anyhow::Result<()> {
            use std::os::unix::fs::PermissionsExt as _;

            let root = setup_rootfs(&test_setup)?;
            // A daemon of its own, whose counters are of this disk alone.
            let sockets = tempfile::Builder::new().prefix("cladefs-trim").tempdir()?;
            // The jailed Firecracker's user reaches the socket through it.
            std::fs::set_permissions(sockets.path(), std::fs::Permissions::from_mode(0o755))?;
            let socket = sockets.path().join("daemon.sock");
            let metrics = crate::measure::metrics_address()?;
            let daemon = ManagedDaemon::new(
                &test_setup,
                spawn_host_daemon(
                    &test_setup,
                    &socket,
                    "daemon",
                    &[("CLADEFSD_METRICS", OsStr::new(&metrics.to_string()))],
                    4 << 30,
                )?,
            );
            let cell = create_disk_cell(&socket, self.window)?;
            // The kernel's own memory for a window of 10 TiB, as dax-disk-ext4-10t gives it.
            let mut vm = Vm::new(2, if self.window > 1 << 40 { 4096 } else { 1024 })?;
            vm.memory_backend(&socket);
            vm.guest_kernel()?;
            vm.cell_id_served("disk", cell, self.window, 0, &socket);
            vm.disk_window(self.window);
            vm.root_image("trim.rootfs.ext4");
            let firecracker =
                vm.spawn_api(&root, &test_setup.test_case, "trim", &Vm::api_socket("trim"))?;
            let (status, console) = firecracker.wait()?;
            crate::vm::split_console(std::fs::File::open(&console)?)?;
            ensure!(status.success(), "the VM exited {status}");
            let (count, seconds) = crate::measure::requests(metrics, "unmap")?;
            eprintln!(
                "trim-profile daemon window={} discards={count} mean_us={:.0}",
                self.window,
                seconds * 1e6 / count.max(1) as f64
            );
            daemon.stop();
            Ok(())
        }

        fn check(self: Box<Self>, stdout: Vec<u8>, _test_setup: TestSetup) -> TestOutcome {
            let output = String::from_utf8_lossy(&stdout);
            if output.trim() == "OK" {
                TestOutcome::Pass
            } else {
                TestOutcome::Fail(format!("expected OK, got {output:?}"))
            }
        }
    }
}

#[guest]
mod guest {
    use super::*;
    use crate::Test;
    use crate::guest_dax::{fs_bytes, make_ext4, trim_range};
    use nix::libc;
    use std::ffi::CString;
    use std::fs::{self, File};
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::FileExt as _;
    use std::time::{Duration, Instant};

    const DEVICE: &str = "/dev/vext0";
    const MNT: &str = "/mnt/disk";
    /// `BLKDISCARD`: `_IO(0x12, 119)`, of a `u64[2]`.
    const BLKDISCARD: libc::Ioctl = 0x1277;
    /// How many ranges of a kind it discards.
    const RANGES: u64 = 128;
    /// How long one trim of the ext4 goes on, at the least a [`STEP`] of it.
    const TRIMS_FOR: Duration = Duration::from_secs(20);
    /// How much of the ext4 it trims before it looks at the time.
    const STEP: u64 = 64 * GROUP;

    fn discard(disk: &File, at: u64, len: u64) {
        let range = [at, len];
        // SAFETY: the request reads a `u64[2]`, alive for the call.
        let ret = unsafe { libc::ioctl(disk.as_raw_fd(), BLKDISCARD, range.as_ptr()) };
        let err = std::io::Error::last_os_error();
        assert_eq!(ret, 0, "discarding {len:#x} bytes at {at:#x}: {err}");
    }

    fn say(window: u64, what: &str, discards: u64, took: Duration) {
        crate::guest_init::complain_out(&format!(
            "trim-profile guest window={window} what={what} discards={discards} total_ms={} \
             mean_us={}",
            took.as_millis(),
            took.as_micros() / u128::from(discards)
        ));
    }

    /// Discards [`RANGES`] ranges of `len` bytes, one in each group from `at` on.
    fn raw(disk: &File, window: u64, what: &str, at: u64, len: u64) {
        let start = Instant::now();
        (0..RANGES).for_each(|i| discard(disk, at + i * GROUP, len));
        say(window, what, RANGES, start.elapsed());
    }

    fn mount() {
        let (source, target) = (CString::new(DEVICE).unwrap(), CString::new(MNT).unwrap());
        fs::create_dir_all(MNT).unwrap();
        // SAFETY: plain C strings, alive for the call.
        let ret = unsafe {
            libc::mount(
                source.as_ptr(),
                target.as_ptr(),
                c"ext4".as_ptr(),
                0,
                c"dax".as_ptr().cast(),
            )
        };
        assert_eq!(ret, 0, "mounting the ext4: {}", std::io::Error::last_os_error());
    }

    fn unmount() {
        let target = CString::new(MNT).unwrap();
        // SAFETY: a plain C string, alive for the call.
        let ret = unsafe { libc::umount(target.as_ptr()) };
        assert_eq!(ret, 0, "unmounting the ext4: {}", std::io::Error::last_os_error());
    }

    /// Trims the ext4 from its start, for no longer than [`TRIMS_FOR`].
    fn trim(window: u64, what: &str) {
        let (start, mut at) = (Instant::now(), 0);
        while at < window && start.elapsed() < TRIMS_FOR {
            trim_range(MNT, at..at + STEP).unwrap();
            at += STEP;
        }
        say(window, what, at.min(window) / GROUP, start.elapsed());
        if at < window {
            crate::guest_init::complain_out(&format!(
                "trim-profile guest window={window} what={what} stopped at {at}"
            ));
        }
    }

    impl Test for TestDaxDiskTrim {
        fn in_guest(self: Box<Self>) {
            crate::guest_dax::wait_for_disk();
            let window = self.window;
            let disk = fs::OpenOptions::new().read(true).write(true).open(DEVICE).unwrap();
            // Of what nothing was ever written to; then again, as discarded and not committed; then
            // of a block written and committed in each group; then of what that committed.
            raw(&disk, window, "untouched", 0, GROUP);
            raw(&disk, window, "untouched-4k", RANGES * GROUP, 4096);
            raw(&disk, window, "discarded", 0, GROUP);
            (0..RANGES).for_each(|i| disk.write_all_at(&[0x5a; 4096], i * GROUP).unwrap());
            disk.sync_all().unwrap();
            raw(&disk, window, "a-block-in-each", 0, GROUP);
            disk.sync_all().unwrap();
            raw(&disk, window, "a-block-committed-away", 0, GROUP);
            drop(disk);

            make_ext4(DEVICE, None);
            mount();
            assert!(fs_bytes(MNT) > window / 2);
            trim(window, "ext4-fresh");
            // ext4 remembers what it trimmed while mounted, and no longer.
            unmount();
            mount();
            trim(window, "ext4-again");
            // Files here and there, some removed: what a disk in use has a trim find.
            for i in 0..256 {
                let file = File::create(format!("{MNT}/{i}")).unwrap();
                file.write_all_at(&vec![0x5a; MIB as usize], 0).unwrap();
            }
            // SAFETY: a plain system call.
            unsafe { libc::sync() };
            (0..256).step_by(2).for_each(|i| fs::remove_file(format!("{MNT}/{i}")).unwrap());
            unmount();
            mount();
            trim(window, "ext4-in-use");
            unmount();
            println!("OK");
        }
    }
}
