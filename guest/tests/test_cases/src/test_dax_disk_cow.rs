// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The guest kernel's fs/dax shared-read series (patches 0018-0020) on XFS `dax=always`,
//! `reflink=1`, over `/dev/vext0`, `F_DISK`: copy-on-write faults into 2 MiB DAX entries, the
//! rollback of failed ones, and shared read faults that leave each other's mappings alone
//! (TASK-152).
//!
//! 1. `write`: makes XFS with 2 MiB stripe alignment, so that its files' extents are PMD-aligned
//!    and fault in as 2 MiB entries, mounts it `-o dax=always` and runs the series' own test
//!    program (`test_dax_disk_cow/test_dax.c`) on it: 4K CoW writes into a reflinked file's PMD
//!    entry read back page by page with its twin untouched (0018's downgrade; before it, SIGBUS or
//!    a leaked `nrpages`, which unmounting then hits), with readers, PMD faults and `pwrite(2)`
//!    racing them, read faults of one page through two mappings counted (0020: no ping-pong),
//!    and, on the debug kernel, the same with failslab and fail_page_alloc failing the split's
//!    node allocations and the PTE's page table (0018's retry and rollback, 0019's revert).
//!    Unmounts, and fails on any kernel warning, BUG or oops since the program started.
//! 2. `verify`: a second VM on the same cell mounts it and reads, through `pread(2)` and a 2 MiB
//!    mapping, the files the program kept: the CoW writes it made through 4K mappings and
//!    fsynced, and their twins unchanged. What a fault path dropped of `F_DISK`'s dirty tracking
//!    the host never got, and this VM reads the old bytes.
//!
//! The program's write/invalidate race (`--only-invrace`) is left out: it trips a
//! `WARN_ON_ONCE` in `dax_folio_put()` that the unpatched kernel trips too (the series' tests, 3
//! of 3 runs on its base).

use macros::{guest, host};

pub struct TestDaxDiskCow;

const ROLE: &str = "CLADEFS_DAX_COW_ROLE";
#[cfg(feature = "host")]
const MIB: u64 = 1 << 20;
#[cfg(feature = "host")]
const WINDOW: u64 = 1024 * MIB;
#[cfg(feature = "host")]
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
RUN apk add --no-cache xfsprogs util-linux build-base linux-headers
COPY test_dax.c /tmp/test_dax.c
RUN gcc -O2 -Wall -Wextra -Werror -pthread -static /tmp/test_dax.c -o /usr/local/bin/test_dax \
    && rm -f /tmp/test_dax.c \
    && apk del --no-cache build-base linux-headers
";

    const IMAGE: Image = Image {
        containerfile: CONTAINERFILE,
        downloads: &[],
        files: &[ContextFile {
            name: "test_dax.c",
            contents: include_str!("test_dax_disk_cow/test_dax.c"),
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
        let (status, console) = fc.wait()?;
        crate::vm::split_console(std::fs::File::open(&console)?)?;
        anyhow::ensure!(status.success(), "the {role} VM exited {status}");
        Ok(())
    }

    impl Test for TestDaxDiskCow {
        fn should_run(&self) -> ShouldRun {
            cladefs_guest_should_run()
        }

        fn rootfs_image(&self) -> Option<Image> {
            Some(IMAGE)
        }

        fn timeout_secs(&self) -> u64 {
            // The release kernel's run takes well under a minute; the debug kernel's fault
            // injection rounds, and its checks, take longer.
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
    use crate::guest_dax::is_dax;
    use crate::guest_init::{complain_out, say_out};
    use nix::libc;
    use std::ffi::CString;
    use std::fs;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const DEVICE: &str = "/dev/vext0";
    const MNT: &str = "/mnt/disk";
    const DIR: &str = "/mnt/disk/cow";
    const PAGE: usize = 4096;
    const PMD: usize = 2 << 20;
    const PMD_PAGES: usize = PMD / PAGE;

    /// A page's every byte as test_dax.c's `create_file()` wrote it.
    fn expected_byte(page: usize, salt: u8) -> u8 {
        ((page as u32).wrapping_mul(37) as u8) ^ salt ^ 0x5a
    }

    /// A file the program kept, its salt, and the pages whose first byte it flipped through a 4K
    /// CoW write (`expected_byte ^ 0xff`) and fsynced.
    struct Kept {
        name: &'static str,
        salt: u8,
        flipped: &'static [usize],
    }

    /// What test_dax.c leaves behind: `run_cow_in_pmd_test()`'s files (salt `cow_page_idx + 17`)
    /// and `run_cow_pmd_multi_writes_test()`'s (salt 0x91); each `_b` is the `_a`'s untouched
    /// reflink twin.
    const KEPT: &[Kept] = &[
        Kept { name: "cow_pmd_off0_a", salt: 17, flipped: &[0] },
        Kept { name: "cow_pmd_off0_b", salt: 17, flipped: &[] },
        Kept { name: "cow_pmd_mid_a", salt: 18, flipped: &[1] },
        Kept { name: "cow_pmd_mid_b", salt: 18, flipped: &[] },
        Kept { name: "cow_pmd_end_a", salt: (PMD_PAGES - 1 + 17) as u8, flipped: &[PMD_PAGES - 1] },
        Kept { name: "cow_pmd_end_b", salt: (PMD_PAGES - 1 + 17) as u8, flipped: &[] },
        Kept { name: "multi_a", salt: 0x91, flipped: &[0, 1, 127, 256, 511] },
        Kept { name: "multi_b", salt: 0x91, flipped: &[] },
    ];

    fn run(program: &str, args: &[&str]) {
        let status = Command::new(program)
            .args(args)
            .stdout(Stdio::from(std::io::stderr()))
            .status()
            .unwrap_or_else(|e| panic!("{program}: {e}"));
        assert!(status.success(), "{program} {args:?}: {status}");
    }

    fn mount(source: &str, target: &str, fstype: &str, options: &str) -> std::io::Result<()> {
        let source = CString::new(source).unwrap();
        let target = CString::new(target).unwrap();
        let fstype = CString::new(fstype).unwrap();
        let data = CString::new(options).unwrap();
        // SAFETY: Valid C strings for mount(2).
        let ret = unsafe {
            libc::mount(source.as_ptr(), target.as_ptr(), fstype.as_ptr(), 0, data.as_ptr().cast())
        };
        if ret == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
    }

    fn mount_xfs() {
        mount(DEVICE, MNT, "xfs", "dax=always")
            .unwrap_or_else(|e| panic!("mount {DEVICE} -o dax=always: {e}"));
    }

    fn umount_xfs() {
        let target = CString::new(MNT).unwrap();
        // SAFETY: Valid C string for umount(2).
        let ret = unsafe { libc::umount(target.as_ptr()) };
        assert_eq!(ret, 0, "umount: {}", std::io::Error::last_os_error());
    }

    /// The kernel's log since it was last cleared: what it said went wrong, a line each.
    fn kernel_complaints() -> Vec<String> {
        let output = Command::new("dmesg").output().expect("dmesg");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| {
                ["WARNING:", "BUG:", "kernel BUG", "Oops", "Call Trace", "nrpages"]
                    .iter()
                    .any(|word| line.contains(word))
            })
            .map(str::to_owned)
            .collect()
    }

    fn assert_kernel_quiet(phase: &str) {
        let complaints = kernel_complaints();
        assert!(complaints.is_empty(), "the kernel complained {phase}:\n{}", complaints.join("\n"));
    }

    /// Runs the series' test program on `DIR`, its lines into the log, and asserts it found
    /// nothing.
    fn run_test_dax() {
        let output = Command::new("/usr/local/bin/test_dax")
            .arg(DIR)
            .stderr(Stdio::from(std::io::stderr()))
            .output()
            .expect("test_dax");
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            complain_out(line);
        }
        assert!(output.status.success(), "test_dax exited {}:\n{text}", output.status);
        assert!(text.contains("=== SUMMARY: 0 failures"), "test_dax reported failures:\n{text}");
        let fault_injection = Command::new("sh")
            .args(["-c", "test -w /sys/kernel/debug/failslab/probability"])
            .status()
            .is_ok_and(|status| status.success());
        complain_out(&format!(
            "test_dax: fault injection {}",
            if fault_injection { "on" } else { "off (not the debug kernel)" }
        ));
    }

    /// Reads `kept` whole through pread(2) and through a 2 MiB mapping, and checks each page's
    /// every byte.
    fn check_kept(kept: &Kept) {
        let path = format!("{DIR}/{}", kept.name);
        assert!(is_dax(&path), "{path} is not DAX");
        let file = fs::File::open(&path).unwrap_or_else(|e| panic!("open {path}: {e}"));
        assert_eq!(file.metadata().unwrap().len() as usize, PMD, "{path}: wrong length");
        let mut read = vec![0u8; PMD];
        file.read_exact_at(&mut read, 0).unwrap();
        // SAFETY: Mapping the PMD-long file just opened, read-only.
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                PMD,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        assert_ne!(map, libc::MAP_FAILED, "mmap {path}: {}", std::io::Error::last_os_error());
        // SAFETY: `map` is a valid PMD-long read-only mapping until the munmap below.
        let mapped = unsafe { std::slice::from_raw_parts(map.cast::<u8>(), PMD) };
        for (how, bytes) in [("pread", &read[..]), ("mmap", mapped)] {
            for page in 0..PMD_PAGES {
                let expected = expected_byte(page, kept.salt);
                let first = if kept.flipped.contains(&page) { expected ^ 0xff } else { expected };
                let bytes = &bytes[page * PAGE..(page + 1) * PAGE];
                let bad = bytes
                    .iter()
                    .enumerate()
                    .find(|&(i, &b)| b != if i == 0 { first } else { expected });
                if let Some((i, &b)) = bad {
                    panic!(
                        "{path} ({how}): page {page} byte {i} is {b:#04x}, not {:#04x}{}",
                        if i == 0 { first } else { expected },
                        if kept.flipped.contains(&page) {
                            ": a CoW write the host never got"
                        } else {
                            ""
                        }
                    );
                }
            }
        }
        // SAFETY: `map` was mapped above.
        assert_eq!(unsafe { libc::munmap(map, PMD) }, 0);
    }

    impl Test for TestDaxDiskCow {
        fn in_guest(self: Box<Self>) {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !std::path::Path::new("/sys/block/vext0").exists() {
                assert!(Instant::now() < deadline, "no /dev/vext0 30s after boot");
                std::thread::sleep(Duration::from_millis(10));
            }
            fs::create_dir_all(MNT).unwrap();
            // test_dax.c's fault injection is configured through debugfs: mounted already is
            // fine, and a kernel without it (ENOENT, ENODEV) runs the cases without injection.
            match mount("debugfs", "/sys/kernel/debug", "debugfs", "") {
                Ok(()) => {}
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::EBUSY | libc::ENOENT | libc::ENODEV)
                    ) => {}
                Err(e) => panic!("mount debugfs: {e}"),
            }
            let role = std::env::var(ROLE).expect("role env");
            match role.as_str() {
                "write" => {
                    // su=2m: PMD-aligned extents, so that a file's first read maps a 2 MiB entry,
                    // which test_dax.c checks for.
                    let mkfs =
                        ["-K", "-f", "-d", "su=2m,sw=1", "-m", "reflink=1", "-b", "size=4096"];
                    run("mkfs.xfs", &[&mkfs[..], &[DEVICE]].concat());
                    mount_xfs();
                    fs::create_dir_all(DIR).unwrap();
                    run("dmesg", &["--clear"]);
                    run_test_dax();
                    for kept in KEPT {
                        check_kept(kept);
                    }
                    // SAFETY: plain sync(2).
                    unsafe { libc::sync() };
                    // Unmounting evicts the inodes: a leaked nrpages is a BUG in clear_inode().
                    umount_xfs();
                    assert_kernel_quiet("running test_dax and unmounting");
                    say_out("WRITE_OK");
                }
                "verify" => {
                    mount_xfs();
                    for kept in KEPT {
                        check_kept(kept);
                    }
                    umount_xfs();
                    assert_kernel_quiet("reading the kept files back");
                    say_out("VERIFY_OK");
                }
                other => panic!("unexpected role {other:?}"),
            }
        }
    }
}
