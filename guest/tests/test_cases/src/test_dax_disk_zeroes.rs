// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zeroed ranges of a DAX disk (`F_DISK`, `/dev/vext0`), which the guest's driver makes discards of
//! if large and stores if small (`REQ_OP_WRITE_ZEROES`, guest/linux/drivers/virtio_extent/disk.c):
//! they read zeros, all of them and nothing else, and growing an ext4 doesn't write the zeros of
//! its new inode tables.
//!
//! 1. `raw`: fills a part of the disk, then zeroes ranges of it and writes over others, [`steps`]
//!    of any sector and of lengths around a page's and the driver's cutoffs, the one for a kernel
//!    thread's ranges reached through a loop device's; syncs now and then; reads the part as a
//!    model of it says; syncs; and resets the VM, as a crash does.
//! 2. `grow`: makes a small ext4 in another part of the disk, mounts it, grows it to eight times
//!    its size, waits until ext4's kernel thread has zeroed every new group's inode table, syncs, and
//!    resets the VM. The daemon's disks have then committed little: those tables alone, written,
//!    would be [`GROWN_TABLES`].
//! 3. `check`: reads the first part again as the model says; replays the ext4's journal, checks it
//!    with e2fsck, and finds its size the grown one.
//!
//! `dax-disk-zeroes-profile` measures instead what a zeroed range costs, discarded and stored, with
//! the write that follows it, by its length: where the driver's cutoffs should be; and what the
//! blocks an ext4 allocates, each zeroed first, cost its writers.

use macros::{guest, host};

pub enum TestDaxDiskZeroes {
    Correct,
    Profile,
}

const MIB: u64 = 1 << 20;
const WINDOW: u64 = 64 << 30;
const ROLE: &str = "CLADEFS_DAX_DISK_ZEROES_ROLE";

/// The ext4's size as made, and as grown.
const FS_MADE: u64 = 4 << 30;
const FS_GROWN: u64 = 32 << 30;
const GROUP: u64 = 128 * MIB;
/// The inode tables of the groups the growth adds: 2 MiB for each.
const GROWN_TABLES: u64 = (FS_GROWN - FS_MADE) / GROUP * 2 * MIB;
/// The part of the disk `raw` works on, past the ext4's.
const PART: u64 = FS_GROWN + 3 * MIB;
const PART_LEN: u64 = 128 * MIB;

#[host]
mod host {
    use super::*;
    use crate::common::{
        ManagedDaemon, cladefs_guest_should_run, create_disk_cell, setup_rootfs, spawn_host_daemon,
    };
    use crate::vm::Vm;
    use crate::{ShouldRun, Test, TestOutcome, TestSetup};
    use anyhow::ensure;
    use std::ffi::{CString, OsStr};
    use std::path::Path;

    /// Whether the daemon counts what its disks commit: a Mac's doesn't yet (board 20101), and a
    /// counter that never moves is under any bound.
    const COUNTED: bool = cfg!(target_os = "linux");

    const CONTAINERFILE: &str = "\
FROM alpine:3.22
RUN apk add --no-cache e2fsprogs e2fsprogs-extra
";

    fn boot(
        test_setup: &TestSetup,
        root: &Path,
        role: &str,
        cell: cladefs::CellId,
        cladefsd: &Path,
    ) -> anyhow::Result<()> {
        let mut vm = Vm::new(2, 2048)?;
        vm.memory_backend(cladefsd);
        vm.guest_kernel()?;
        vm.cell_id_served("disk", cell, WINDOW, 0, cladefsd);
        vm.disk_window(WINDOW);
        vm.env(&CString::new(format!("{ROLE}={role}"))?);
        vm.root_image(&format!("{role}.rootfs.ext4"));
        let firecracker = vm.spawn_api(root, &test_setup.test_case, role, &Vm::api_socket(role))?;
        let (status, console) = firecracker.wait()?;
        crate::vm::split_console(std::fs::File::open(&console)?)?;
        ensure!(status.success(), "the {role} VM exited {status}");
        Ok(())
    }

    impl Test for TestDaxDiskZeroes {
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
            let sockets = tempfile::Builder::new().prefix("cladefs-zeroes").tempdir()?;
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
            let committed =
                || crate::measure::counter(metrics, "cladefsd_disk_committed_bytes_total");
            let cell = create_disk_cell(&socket, WINDOW)?;
            match *self {
                Self::Profile => boot(&test_setup, &root, "profile", cell, &socket)?,
                Self::Correct => {
                    boot(&test_setup, &root, "raw", cell, &socket)?;
                    let before = committed()?;
                    ensure!(
                        !COUNTED || before >= PART_LEN,
                        "the part's {PART_LEN} bytes were synced, and {before} counted"
                    );
                    boot(&test_setup, &root, "grow", cell, &socket)?;
                    let grown = committed()? - before;
                    eprintln!("making and growing the ext4 committed {grown} bytes");
                    ensure!(
                        !COUNTED || (1..GROWN_TABLES / 8).contains(&grown),
                        "making and growing the ext4 committed {grown} bytes: its new inode \
                         tables are {GROWN_TABLES}, of zeros"
                    );
                    boot(&test_setup, &root, "check", cell, &socket)?;
                }
            }
            daemon.stop();
            Ok(())
        }

        fn check(self: Box<Self>, stdout: Vec<u8>, _test_setup: TestSetup) -> TestOutcome {
            let output = String::from_utf8_lossy(&stdout);
            let expected: &[&str] = match *self {
                Self::Profile => &["OK"],
                Self::Correct => &["RAW", "GROWN", "OK"],
            };
            if output.lines().filter(|line| !line.is_empty()).eq(expected.iter().copied()) {
                TestOutcome::Pass
            } else {
                TestOutcome::Fail(format!("expected the lines {expected:?}, got {output:?}"))
            }
        }
    }
}

#[guest]
mod guest {
    use super::*;
    use crate::Test;
    use nix::libc;
    use std::ffi::{CStr, CString};
    use std::fs::{self, File};
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::{FileExt as _, OpenOptionsExt as _};
    use std::process::Command;
    use std::time::{Duration, Instant};

    const DEVICE: &str = "/dev/vext0";
    const MNT: &str = "/mnt/disk";
    const SECTOR: u64 = 512;
    const PAGE: u64 = 4096;

    /// The driver's `VEXT_DISK_UNMAP_ZEROES_MIN` and `VEXT_DISK_UNMAP_ZEROES_MIN_KTHREAD`.
    const CUTOFF: u64 = 32 * MIB;
    const THREAD_CUTOFF: u64 = 2 * MIB;
    /// A loop device over the whole disk: its kernel thread zeroes what is zeroed through it.
    const LOOP: &str = "/dev/loop0";
    const STEPS: usize = 120;

    /// `BLKDISCARD` and `BLKZEROOUT`: `_IO(0x12, 119)` and `_IO(0x12, 127)`, of a `u64[2]`.
    const BLKDISCARD: libc::Ioctl = 0x1277;
    const BLKZEROOUT: libc::Ioctl = 0x127f;
    /// `EXT4_IOC_RESIZE_FS`: `_IOW('f', 16, __u64)`, of the filesystem's blocks.
    const EXT4_IOC_RESIZE_FS: libc::Ioctl = 0x4008_6610;

    #[repr(C, align(4096))]
    #[derive(Clone)]
    struct Page([u8; PAGE as usize]);

    /// Bytes at an address O_DIRECT takes.
    struct Aligned(Vec<Page>, usize);

    impl Aligned {
        fn new(len: u64, byte: u8) -> Self {
            Self(vec![Page([byte; PAGE as usize]); len.div_ceil(PAGE) as usize], len as usize)
        }

        fn bytes(&mut self) -> &mut [u8] {
            // SAFETY: the vector's pages, plain bytes one after another, are as long or longer.
            unsafe { std::slice::from_raw_parts_mut(self.0.as_mut_ptr().cast(), self.1) }
        }
    }

    fn open(device: &str) -> File {
        (fs::OpenOptions::new().read(true).write(true))
            .custom_flags(libc::O_DIRECT)
            .open(device)
            .unwrap()
    }

    fn on_range(disk: &File, request: libc::Ioctl, offset: u64, len: u64) {
        let range = [offset, len];
        // SAFETY: both requests read a `u64[2]`, alive for the call.
        let ret = unsafe { libc::ioctl(disk.as_raw_fd(), request, range.as_ptr()) };
        let err = std::io::Error::last_os_error();
        assert_eq!(ret, 0, "ioctl {request:#x} of {len:#x} bytes at {offset:#x}: {err}");
    }

    /// Something done to `len` bytes at `at` of the part, whole sectors.
    #[derive(Debug, Clone, Copy)]
    struct Step {
        at: u64,
        len: u64,
        what: What,
    }

    #[derive(Debug, Clone, Copy)]
    enum What {
        Write(u8),
        Zero,
        /// Zeroed by a kernel thread, through [`LOOP`].
        ZeroByThread,
    }

    /// The same steps each time: the limits first, then lengths and places drawn from around a
    /// page's and the cutoffs' edges.
    fn steps() -> Vec<Step> {
        let zero = |at, len| Step { at, len, what: What::Zero };
        let by_thread = |at, len| Step { at, len, what: What::ZeroByThread };
        let mut steps = vec![
            zero(0, SECTOR),
            zero(PART_LEN - SECTOR, SECTOR),
            // A cutoff, its neighbours, and as long a range whose whole pages are fewer.
            by_thread(4 * MIB, THREAD_CUTOFF),
            by_thread(7 * MIB, THREAD_CUTOFF - SECTOR),
            by_thread(10 * MIB, THREAD_CUTOFF + SECTOR),
            by_thread(13 * MIB + SECTOR, THREAD_CUTOFF),
            // Whole pages of the cutoff, and part of one at either end.
            by_thread(16 * MIB - SECTOR, THREAD_CUTOFF + 2 * SECTOR),
            // Written after it was zeroed, before any sync.
            Step { at: 17 * MIB + 3 * SECTOR, len: 9 * SECTOR, what: What::Write(0x99) },
            by_thread(20 * MIB + 5 * SECTOR, 10 * MIB),
            // The same of the other cutoff, over what those left.
            zero(PART_LEN - 34 * MIB - SECTOR, CUTOFF + 2 * SECTOR),
            Step { at: PART_LEN - 20 * MIB + SECTOR, len: 9 * SECTOR, what: What::Write(0x77) },
            zero(40 * MIB, CUTOFF - SECTOR),
            zero(SECTOR, CUTOFF),
        ];
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut draw = |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % bound
        };
        while steps.len() < STEPS {
            let around = [
                PAGE,
                16 * PAGE,
                MIB,
                THREAD_CUTOFF,
                THREAD_CUTOFF + PAGE,
                3 * THREAD_CUTOFF,
                CUTOFF,
                CUTOFF + PAGE,
            ][draw(8) as usize];
            let len = around + draw(3) * SECTOR - SECTOR;
            // Half begin at a page, half anywhere.
            let unit = if draw(2) == 0 { PAGE } else { SECTOR };
            let at = draw((PART_LEN - len) / unit + 1) * unit;
            let what = [What::Write(steps.len() as u8 | 1), What::Zero, What::ZeroByThread];
            steps.push(Step { at, len, what: what[draw(3) as usize] });
        }
        steps
    }

    /// The part before any step: no byte of it zero.
    fn filled() -> Aligned {
        let mut model = Aligned::new(PART_LEN, 0);
        for (i, byte) in model.bytes().iter_mut().enumerate() {
            *byte = (i % 251) as u8 + 1;
        }
        model
    }

    fn apply(step: Step, model: &mut [u8]) {
        let byte = match step.what {
            What::Write(byte) => byte,
            What::Zero | What::ZeroByThread => 0,
        };
        model[step.at as usize..][..step.len as usize].fill(byte);
    }

    fn check_part(disk: &File, model: &mut Aligned, when: &str) {
        let mut found = Aligned::new(PART_LEN, 0xee);
        disk.read_exact_at(found.bytes(), PART).unwrap();
        let (found, model) = (found.bytes(), model.bytes());
        if let Some(at) = found.iter().zip(&*model).position(|(found, model)| found != model) {
            panic!("{when}: the part's byte {at:#x} is {:#x}, not {:#x}", found[at], model[at]);
        }
    }

    fn raw() {
        let disk = open(DEVICE);
        run("losetup", &[LOOP, DEVICE]);
        let looped = open(LOOP);
        let mut model = filled();
        disk.write_all_at(model.bytes(), PART).unwrap();
        disk.sync_all().unwrap();
        for (i, step) in steps().into_iter().enumerate() {
            match step.what {
                What::Write(byte) => {
                    let mut data = Aligned::new(step.len, byte);
                    disk.write_all_at(data.bytes(), PART + step.at).unwrap();
                }
                What::Zero => on_range(&disk, BLKZEROOUT, PART + step.at, step.len),
                What::ZeroByThread => on_range(&looped, BLKZEROOUT, PART + step.at, step.len),
            }
            apply(step, model.bytes());
            if i % 7 == 6 {
                disk.sync_all().unwrap();
            }
            if i % 20 == 8 {
                check_part(&disk, &mut model, &format!("after step {i}, {step:?}"));
            }
        }
        check_part(&disk, &mut model, "after every step");
        disk.sync_all().unwrap();
    }

    fn mount(options: &CStr) {
        fs::create_dir_all(MNT).unwrap();
        let (source, target) = (CString::new(DEVICE).unwrap(), CString::new(MNT).unwrap());
        // SAFETY: plain C strings, alive for the call.
        let ret = unsafe {
            libc::mount(
                source.as_ptr(),
                target.as_ptr(),
                c"ext4".as_ptr(),
                0,
                options.as_ptr().cast(),
            )
        };
        assert_eq!(ret, 0, "mounting the ext4: {}", std::io::Error::last_os_error());
    }

    fn run(program: &str, args: &[&str]) {
        let status = (std::process::Command::new(program).args(args))
            .stdout(std::process::Stdio::from(std::io::stderr()))
            .status()
            .unwrap();
        assert!(status.success(), "{program} {args:?}: {status}");
    }

    fn make_ext4(bytes: u64) {
        // Every inode table zeroed as it is made, none left to the mounted filesystem.
        let options = "lazy_itable_init=0,lazy_journal_init=0,nodiscard";
        let blocks = (bytes / PAGE).to_string();
        run("mkfs.ext4", &["-q", "-F", "-b", "4096", "-E", options, DEVICE, &blocks]);
    }

    /// Waits until each of the grown ext4's groups says its inode table is zeroed, which ext4's
    /// kernel thread begins up to 5 s after the growth: before, none of its writes would show.
    fn wait_for_zeroed_tables() {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let dumped = Command::new("dumpe2fs").arg(DEVICE).output().unwrap();
            let said = String::from_utf8_lossy(&dumped.stdout);
            // A group's line: "Group 0: (Blocks 0-32767) csum 0x2a6f [ITABLE_ZEROED]".
            let lines = || said.lines().filter(|line| line.contains(": (Blocks "));
            let groups = lines().count() as u64;
            let zeroed = lines().filter(|line| line.contains("ITABLE_ZEROED")).count() as u64;
            // It says what it could read of the groups even as it fails.
            if dumped.status.success() && groups == FS_GROWN / GROUP && zeroed == groups {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{zeroed} of {groups} groups' inode tables zeroed; dumpe2fs: {}, {}",
                dumped.status,
                String::from_utf8_lossy(&dumped.stderr)
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn grow() {
        make_ext4(FS_MADE);
        // With no pause from one group's table to the next: zeroing them is what's looked at.
        mount(c"dax,init_itable=0");
        let made = crate::guest_dax::fs_bytes(MNT);
        let mnt = File::open(MNT).unwrap();
        let blocks = FS_GROWN / PAGE;
        // SAFETY: the request reads a `u64`, alive for the call.
        let ret = unsafe { libc::ioctl(mnt.as_raw_fd(), EXT4_IOC_RESIZE_FS, &blocks) };
        assert_eq!(ret, 0, "growing the ext4: {}", std::io::Error::last_os_error());
        let grown = crate::guest_dax::fs_bytes(MNT);
        assert!(grown > 7 * made, "the ext4, {made} bytes, grew to {grown}");
        wait_for_zeroed_tables();
        // SAFETY: takes no pointer.
        assert_eq!(unsafe { libc::syncfs(mnt.as_raw_fd()) }, 0, "syncing the ext4");
    }

    fn check() {
        let mut model = filled();
        steps().into_iter().for_each(|step| apply(step, model.bytes()));
        check_part(&open(DEVICE), &mut model, "after the crash");
        mount(c"");
        let grown = crate::guest_dax::fs_bytes(MNT);
        assert!(grown > FS_GROWN / 2, "the ext4 has {grown} bytes after the crash");
        let target = CString::new(MNT).unwrap();
        // SAFETY: a plain C string, alive for the call.
        assert_eq!(unsafe { libc::umount(target.as_ptr()) }, 0, "unmounting the ext4");
        run("e2fsck", &["-f", "-n", DEVICE]);
    }

    /// The ranges of one length a profile zeroes one way.
    const RANGES: u64 = 16;

    /// How a profile zeroes a range: as the driver does one past a cutoff, or one below it.
    #[derive(Debug, Clone, Copy)]
    enum How {
        Discarded,
        Stored,
    }

    /// The mean microseconds of zeroing `len` bytes as `how`, and of the write over them after.
    fn cost(disk: &File, how: How, at: u64, len: u64, resident: bool) -> (u128, u128) {
        let mut data = Aligned::new(len, 0x5a);
        let ranges = || (0..RANGES).map(|i| at + i * 2 * len);
        if resident {
            ranges().for_each(|at| disk.write_all_at(data.bytes(), at).unwrap());
            disk.sync_all().unwrap();
        }
        let (mut zeroing, mut writing) = (0, 0);
        for at in ranges() {
            let start = Instant::now();
            match how {
                How::Discarded => on_range(disk, BLKDISCARD, at, len),
                How::Stored => (0..len)
                    .step_by(MIB as usize)
                    .for_each(|from| on_range(disk, BLKZEROOUT, at + from, MIB.min(len - from))),
            }
            zeroing += start.elapsed().as_micros();
            let start = Instant::now();
            disk.write_all_at(data.bytes(), at).unwrap();
            writing += start.elapsed().as_micros();
        }
        disk.sync_all().unwrap();
        (zeroing / u128::from(RANGES), writing / u128::from(RANGES))
    }

    fn profile() {
        let disk = open(DEVICE);
        let mut at = FS_GROWN;
        for len in [PAGE, 16 * PAGE, 64 * PAGE, MIB, 2 * MIB, 8 * MIB, 32 * MIB] {
            for resident in [false, true] {
                for how in [How::Stored, How::Discarded] {
                    let (zeroing, writing) = cost(&disk, how, at, len, resident);
                    crate::guest_init::complain_out(&format!(
                        "zeroes-profile range len={len} resident={resident} how={how:?} \
                         zeroing_us={zeroing} write_after_us={writing}"
                    ));
                    // Past what this one touched, on a node of its own.
                    at = (at + 2 * RANGES * len).next_multiple_of(64 * MIB);
                }
            }
        }
        drop(disk);
        make_ext4(FS_MADE);
        mount(c"dax");
        for len in [PAGE, 16 * PAGE, MIB, 8 * MIB] {
            let writes = (256 * MIB / len).min(4096);
            let data = vec![0x5a; len as usize];
            let file = File::create(format!("{MNT}/of-{len}")).unwrap();
            let start = Instant::now();
            (0..writes).for_each(|i| file.write_all_at(&data, i * len).unwrap());
            let written = start.elapsed();
            file.sync_all().unwrap();
            let synced = start.elapsed();
            crate::guest_init::complain_out(&format!(
                "zeroes-profile ext4 len={len} writes={writes} write_ns={} total_us={}",
                written.as_nanos() / u128::from(writes),
                synced.as_micros()
            ));
        }
    }

    impl Test for TestDaxDiskZeroes {
        fn in_guest(self: Box<Self>) {
            crate::guest_dax::wait_for_disk();
            match std::env::var(ROLE).expect("the VM's role").as_str() {
                "raw" => {
                    raw();
                    crate::guest_init::say_out("RAW");
                    crate::guest_init::crash();
                }
                "grow" => {
                    grow();
                    crate::guest_init::say_out("GROWN");
                    crate::guest_init::crash();
                }
                "check" => check(),
                "profile" => profile(),
                role => panic!("no role {role:?}"),
            }
            println!("OK");
        }
    }
}
