// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Upstream `xfstests` on `F_DISK` DAX block devices (`/dev/vext0` as `TEST_DEV`, `/dev/vext1` as
//! `SCRATCH_DEV`), ext4 with `dax`, in a cached Fedora 43 rootfs holding the pinned `xfstests-dev` (`refs/tags/v2026.10.15`). Two suites ([`Suite`]):
//!
//! - `Dax`: the `dax` group and two tests more ([`DAX`]), then `ltp/fsx` with `>2 MiB` PMD-crossing files and operations
//!   (`-l 8388608 -o 3145728`) and every `fallocate` mode, 4 KiB-aligned and unaligned.
//! - `Broad`: the groups [`BROAD_GROUPS`], some 800 tests, in parts, a case each (board 19691).
//!
//! `CLADEFS_XFSTESTS` runs other tests or groups instead: `generic/013,clone`.
//!
//! Each case boots two VMs:
//! 1. Writer: runs the tests in batches ([`BATCH`]). After each it settles the filesystems, unmounts
//!    them, and has the host's Untracked DAX Mutation Oracle (`VerifyDiskDax`) compare both disks'
//!    windows with what their cells committed.
//! 2. Reader, booted cold: `e2fsck -f -n` on both disks, and, of `Dax`, fsx's
//!    files read back against the writer's SHA-256 digests; then the oracle again.
//!
//! What the tests came to is the host's to judge ([`outcome::Outcome::verdict`]): a failure that
//! isn't of [`KNOWN_FAILURES`], one there that passes, a test never reached and a skip for a reason
//! not of [`KNOWN_SKIPS`] each fail the case.

use crate::Shard;
use macros::{guest, host};

#[cfg(feature = "host")]
mod outcome;
#[cfg(any(feature = "guest", test))]
mod selection;

/// The groups of [`Suite::Broad`]: what upstream runs of every change, all of it (`auto`, `quick`);
/// all that share extents, which checks that ext4 refuses to; all that recover a log; and all that
/// grow a filesystem, as our disks are.
#[cfg_attr(
    feature = "host",
    allow(dead_code, reason = "used by the guest half of this dual-compiled test")
)]
const BROAD_GROUPS: [&str; 6] = ["auto", "quick", "clone", "log", "shutdown", "resize"];

/// Which of xfstests' tests a case runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Suite {
    /// [`DAX`], and fsx.
    Dax,
    /// A part of [`BROAD_GROUPS`].
    #[cfg_attr(
        feature = "host",
        allow(dead_code, reason = "used by the guest half of this dual-compiled test")
    )]
    Broad(Shard),
}

/// What [`Suite::Dax`] picks: the group, and the tests of what a mapping stores past a file's end, in
/// its last block, which must read as zeros once the file grows over it: ext4's code for that under DAX
/// missed `write(2)` and the `fallocate` modes that shift a file (guest/linux/patches' 0028, 0029).
#[cfg_attr(
    feature = "host",
    allow(dead_code, reason = "used by the guest half of this dual-compiled test")
)]
const DAX: [&str; 3] = ["dax", "generic/363", "generic/794"];

/// How many parts [`Suite::Broad`] runs in, a case each.
pub const BROAD_PARTS: usize = 4;

pub struct TestDaxXfstests {
    pub suite: Suite,
}

/// Tests of a group picked that no case runs, as they fail at random whatever the kernel does.
#[cfg_attr(
    feature = "host",
    allow(dead_code, reason = "used by the guest half of this dual-compiled test")
)]
const EXCLUDED: [&str; 1] = [
    // It wants each file aligned to a RAID's stripe, which ext4 doesn't promise: its allocator mostly
    // starts at a power of two, and now and then takes the first free block instead. ext4's
    // maintainer leaves it out of his own runs as flaky for that (xfstests-bld).
    "generic/223",
];

/// Tests that fail for what the guest or its disk doesn't do, or for a bug of upstream's that has no
/// fix yet or that no guest of ours is likely to hit: any other failure fails its case, as does one
/// of these passing, so that none stays that needn't. scripts/check-exclusions.py holds each to a
/// comment saying why.
///
/// Never a bug of ours, nor one we are likely to hit that upstream has a patch for (the user,
/// 2026-12-24): fix the one, and take the other's patch into guest/linux/patches.
#[cfg(feature = "host")]
const KNOWN_FAILURES: [&str; 0] = [];

/// Of the reasons tests give as they skip themselves, how those looked at begin, after the test's
/// name and a colon where they'd say as much of what we care for in another test: a test skipped
/// for another fails its case, as it may be coverage lost.
#[cfg(feature = "host")]
const KNOWN_SKIPS: [&str; 35] = [
    // The guest's kernel has no device-mapper, whose targets these lose, fail or delay writes with.
    // The debug kernels have none either, as those targets fail with DAX.
    "Cannot run tests with fsdax on ",
    "This test requires dm linear support",
    "This test requires a valid $LOGWRITES_DEV",
    // A journal on a device of its own, which no guest of ours has.
    "This test requires a valid $SCRATCH_LOGDEV",
    // What a write does through the page cache, which files under DAX bypass.
    "test requires delayed allocation",
    // They mount without DAX, or with it by file, and the disks are mounted with it for all.
    "mount option \"dax\" not allowed in this test",
    // A file under DAX can't be swapped to.
    "swapfiles are not supported",
    // The guest's kernel is built without fs-verity, scsi_debug and SELinux's policy, and 6.18 has no
    // delegations by fcntl yet.
    "fsverity utility required",
    "scsi_debug module not found",
    "Require selinux to be enabled",
    "Require fcntl setdeleg support",
    // The disk writes no more than a page at once untorn, nor zeroes without writing.
    "write atomic not supported by this block device",
    "multi-block atomic writes not supported by this filesystem",
    "xfs_io pwrite doesn't support -A",
    "xfs_io fwzero  support is missing",
    // They want 16 GiB of scratch, or 10 free: disks that large cost every other test their time.
    "scratch device too small",
    "This test requires at least 10GB free",
    // Of the tests' own surroundings, no filesystem's: process accounting and hibernation.
    "accton utility required",
    "userspace hibernation to swap is enabled",
    // ext4 mounts no filesystem that may hold inline data under DAX, which the test takes for a
    // kernel without the feature.
    "Kernel doesn't support the ext4 feature(s): inline_data",
    // Files of ext4 share no extents, nor swap them for each other's under DAX.
    "Reflink not supported by ",
    "Dedupe not supported by ",
    "ext4 online defrag not supported with DAX",
    "xfs_io swapext  not supported on ext4",
    "xfs_io startupdate  not supported on ext4",
    // Features ext4 lacks.
    "xfs_io exchangerange",
    "ext4 does not support cross-device copy_file_range",
    "ext4 does not define maximum ACL count",
    "file_getattr not supported for special files on ext4",
    "this test requires extsize support on the filesystem",
    "generic/740: not suitable for this filesystem type: ext4",
    // Its files end at 16 TiB, and the test wants one of nearly 8 EiB.
    "generic/525: filesystem does not support huge file size",
    // The guest's kernel is built without the tables that names' case takes, the ciphers but
    // AES-256's, and encryption by the disk.
    "ext4 does not support casefold feature",
    "encryption policy '",
    "/dev/vext1 doesn't support hardware-wrapped inline encryption keys",
];

const ROLE: &str = "CLADEFS_DAX_XFSTESTS_ROLE";
const ORACLE_PORT: u32 = 5083;
/// What fsx leaves on the scratch disk for the reader.
const FSX_FILES: [&str; 2] = ["fsx-pmd", "fsx-unaligned"];
/// Before a batch's tests, on a line of the guest's: which batch, of how many (`2/5`), then the
/// tests.
const ASKED: &str = "XFSTESTS_ASKED ";
/// After them, `check`'s exit status, on another.
const EXITED: &str = "XFSTESTS_EXIT ";
/// How many tests run between two of the oracle's barriers.
#[cfg_attr(
    feature = "host",
    allow(dead_code, reason = "used by the guest half of this dual-compiled test")
)]
const BATCH: usize = 40;

#[host]
mod host {
    use super::outcome::Outcome;
    use super::*;
    use crate::common::{
        cladefs_guest_should_run, create_disk_cell, guest_kernel_slowness, setup_rootfs,
    };
    use crate::dax_oracle::{BARRIER_TIMEOUT, bind_oracle_listener, wait_vm_with_oracle};
    use crate::vm::{Vm, without_kernel_lines};
    use crate::{ShouldRun, Test, TestOutcome, TestSetup};
    use anyhow::Context;
    use std::collections::BTreeSet;
    use std::ffi::CString;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    const CONTAINERFILE: &str = concat!(
        "FROM fedora:43\n",
        "RUN dnf install -y acl attr autoconf automake bc coreutils dbench diffutils dump duperemove ",
        "e2fsprogs findutils fio fio-engine-libaio gawk gcc gdbm-devel git gzip hostname indent ",
        "iproute keyutils kmod libacl-devel libaio-devel libattr-devel libtool liburing-devel ",
        "libuuid-devel make openssl-devel perl procps-ng psmisc python3 quota sed shadow-utils tar ",
        "util-linux which xfsprogs xfsprogs-devel && dnf clean all\n",
        "RUN git init /xfstests \\\n",
        " && git -C /xfstests fetch --depth 1 ",
        "https://git.kernel.org/pub/scm/fs/xfs/xfstests-dev.git refs/tags/v2026.10.15 \\\n",
        " && git -C /xfstests checkout FETCH_HEAD\n",
        "WORKDIR /xfstests\n",
        "RUN make -j$(nproc) && useradd -m fsgqa && useradd -m 123456-fsgqa && useradd -m fsgqa2\n",
        // Keep extracted rootfs files owner-readable on the host (Fedora ships `/usr/bin/sudo`
        // mode 0111 and `/etc/shadow` mode 0000, which breaks the runner's host-side encryption
        // tree scan when running unprivileged).
        "RUN find / -xdev -type f ! -perm -u+r -exec chmod u+r {} +\n",
    );

    impl Suite {
        /// The bytes of each disk, and of its DAX window. Of `Broad`, as much as nearly all of the
        /// tests ask for: three want 16 GiB of scratch.
        fn disk_size(self) -> u64 {
            match self {
                Self::Dax => 1 << 30,
                Self::Broad(_) => 10 << 30,
            }
        }

        /// The guest's memory, in MiB.
        fn memory(self) -> u32 {
            match self {
                Self::Dax => 2048,
                Self::Broad(_) => 4096,
            }
        }

        /// The longest a batch of its tests takes a release kernel.
        fn batch_limit(self) -> Duration {
            match self {
                Self::Dax => BARRIER_TIMEOUT,
                Self::Broad(_) => Duration::from_secs(30 * 60),
            }
        }

        fn limit(self) -> Duration {
            match self {
                Self::Dax => Duration::from_secs(30 * 60),
                Self::Broad(_) => Duration::from_secs(90 * 60),
            }
        }
    }

    impl TestDaxXfstests {
        /// `limit`, a release kernel's, as this one's.
        fn scaled(limit: Duration) -> Duration {
            limit.mul_f64(guest_kernel_slowness().unwrap_or(1.0))
        }

        fn boot(
            &self,
            test_setup: &TestSetup,
            root: &Path,
            role: &str,
            test_cell: cladefs::CellId,
            scratch_cell: cladefs::CellId,
            cladefsd: &Path,
            min_barriers: usize,
        ) -> anyhow::Result<()> {
            let size = self.suite.disk_size();
            // Room for the disk and its cell's tree.
            let capacity = 2 * size;
            let mut vm = Vm::new(4, self.suite.memory())?;
            vm.memory_backend(cladefsd);
            vm.guest_kernel()?;
            vm.cell_id_served("test", test_cell, capacity, 0, cladefsd);
            vm.disk_window(size);
            vm.cell_id_served("scratch", scratch_cell, capacity, 0, cladefsd);
            vm.disk_window(size);
            vm.env(&CString::new(format!("{ROLE}={role}"))?);
            if let Ok(tests) = std::env::var("CLADEFS_XFSTESTS")
                && !tests.is_empty()
            {
                vm.env(&CString::new(format!("XFSTESTS={tests}"))?);
            }
            if let Ok(ops) = std::env::var("CLADEFS_FSX_OPS")
                && !ops.is_empty()
            {
                vm.env(&CString::new(format!("FSX_OPS={ops}"))?);
            }
            vm.root_image(&format!("{role}.rootfs.ext4"));
            let (uds, listener) = bind_oracle_listener(&test_setup.test_case, role, ORACLE_PORT)?;
            vm.vsock(&uds);
            let firecracker =
                vm.spawn_api(root, &test_setup.test_case, role, &Vm::api_socket(role))?;
            wait_vm_with_oracle(
                firecracker,
                &uds,
                ORACLE_PORT,
                &listener,
                cladefsd,
                &[test_cell, scratch_cell],
                role,
                Duration::from_secs(120),
                Self::scaled(self.suite.batch_limit()),
                min_barriers,
            )?;
            Ok(())
        }
    }

    impl Test for TestDaxXfstests {
        fn should_run(&self) -> ShouldRun {
            cladefs_guest_should_run()
        }

        fn rootfs_image(&self) -> Option<crate::rootfs::Image> {
            Some(crate::rootfs::Image::new(CONTAINERFILE))
        }

        fn timeout_secs(&self) -> u64 {
            Self::scaled(self.suite.limit()).as_secs()
        }

        fn start_vm(self: Box<Self>, test_setup: TestSetup) -> anyhow::Result<()> {
            let root = setup_rootfs(&test_setup)?;
            let cladefsd: PathBuf =
                std::env::var_os("CLADEFSD").context("CLADEFSD not set")?.into();
            let test_cell = create_disk_cell(&cladefsd, 2 * self.suite.disk_size())?;
            let scratch_cell = create_disk_cell(&cladefsd, 2 * self.suite.disk_size())?;
            // Of `Dax`, one after its tests and one after fsx; of `Broad`, one a batch.
            let barriers = if self.suite == Suite::Dax { 2 } else { 1 };
            self.boot(&test_setup, &root, "write", test_cell, scratch_cell, &cladefsd, barriers)?;
            self.boot(&test_setup, &root, "read", test_cell, scratch_cell, &cladefsd, 1)
        }

        fn check(self: Box<Self>, stdout: Vec<u8>, _test_setup: TestSetup) -> TestOutcome {
            // The kernel's lines go to the same console, into the midst of `check`'s: the stacks
            // the guest's watcher asks for went into the list of a batch's tests.
            let stdout = without_kernel_lines(&String::from_utf8_lossy(&stdout));
            let outcome = Outcome::read(&stdout);
            let tests = outcome.verdict(&KNOWN_FAILURES, &KNOWN_SKIPS);
            let read_back = verify_read_back(&stdout, self.suite);
            let why: Vec<String> = [tests, read_back].into_iter().filter_map(Result::err).collect();
            eprintln!(
                "xfstests: {} ran, {} skipped themselves, {} failed",
                outcome.ran(),
                outcome.skipped.len(),
                outcome.failed.len(),
            );
            if why.is_empty() {
                TestOutcome::Pass
            } else {
                TestOutcome::Fail(format!("{}\n{stdout}", why.join("\n")))
            }
        }
    }

    /// Whether the reader VM found the disks sound, and, of [`Suite::Dax`], fsx's files as the
    /// writer left them.
    fn verify_read_back(stdout: &str, suite: Suite) -> Result<(), String> {
        let digests = |prefix: &str| -> BTreeSet<&str> {
            stdout.lines().filter_map(|line| line.strip_prefix(prefix)).collect()
        };
        let (written, read) = (digests("FSX_SHA256 "), digests("FSX_READ_SHA256 "));
        if suite == Suite::Dax && written.len() < FSX_FILES.len() {
            return Err(format!("fsx said {written:?}, not a digest of each file"));
        }
        if written != read {
            return Err(format!(
                "fsx's files read back otherwise after a cold boot: written \
                 {written:?}, read {read:?}"
            ));
        }
        if !stdout.lines().any(|line| line == "OK") {
            return Err("reader VM did not emit `OK`".to_owned());
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::{Suite, verify_read_back};

        #[test]
        fn a_cold_boot_reads_what_fsx_wrote() {
            let good = "\
FSX_SHA256 fsx-pmd 8388608 aabbcc
FSX_SHA256 fsx-unaligned 6291456 ddeeff
FSX_READ_SHA256 fsx-pmd 8388608 aabbcc
FSX_READ_SHA256 fsx-unaligned 6291456 ddeeff
OK
";
            let verify = |stdout: &str| verify_read_back(stdout, Suite::Dax);
            assert_eq!(verify(good), Ok(()));
            let another = good
                .replace("READ_SHA256 fsx-pmd 8388608 aabbcc", "READ_SHA256 fsx-pmd 8388608 00");
            assert!(verify(&another).is_err());
            assert!(verify("OK\n").is_err());
            assert!(verify(good.strip_suffix("OK\n").unwrap()).is_err());
        }
    }
}

#[guest]
mod guest {
    use super::*;
    use crate::Test;
    use crate::guest_dax::{DaxOracleClient, is_dax, is_mount_point, make_ext4, run};
    use nix::libc;
    use std::ffi::CString;
    use std::fs;
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    const XFSTESTS: &str = "/xfstests";
    const TEST_MNT: &str = "/mnt/test";
    const SCRATCH_MNT: &str = "/mnt/scratch";
    const WATCH_EVERY: Duration = Duration::from_secs(300);

    fn wait_block_devices() -> (String, String) {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !Path::new("/sys/block/vext0/tag").exists()
            || !Path::new("/sys/block/vext1/tag").exists()
        {
            assert!(std::time::Instant::now() < deadline, "vext0/vext1 did not appear within 30 s");
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut test_dev = None;
        let mut scratch_dev = None;
        for name in ["vext0", "vext1"] {
            let tag =
                fs::read_to_string(format!("/sys/block/{name}/tag")).unwrap().trim().to_owned();
            let dev = format!("/dev/{name}");
            match tag.as_str() {
                "test" => test_dev = Some(dev),
                "scratch" => scratch_dev = Some(dev),
                other => panic!("unexpected vext tag {other:?} on {dev}"),
            }
        }
        (test_dev.expect("test disk"), scratch_dev.expect("scratch disk"))
    }

    fn fsck(dev: &str) {
        run("e2fsck", &["-f", "-n", dev]);
    }

    fn mount_dax(dev: &str, mnt: &str) {
        let source = CString::new(dev).unwrap();
        let target = CString::new(mnt).unwrap();
        // SAFETY: plain NUL-terminated C strings alive for the call.
        let ret = unsafe {
            libc::mount(
                source.as_ptr(),
                target.as_ptr(),
                c"ext4".as_ptr(),
                0,
                c"dax".as_ptr().cast(),
            )
        };
        assert_eq!(ret, 0, "mount {dev} on {mnt} (dax): {}", std::io::Error::last_os_error());
    }

    fn sha256_file(path: &str) -> (u64, String) {
        let len = fs::metadata(path).unwrap().size();
        let out = Command::new("sha256sum").arg(path).output().expect("sha256sum");
        assert!(out.status.success(), "sha256sum {path} failed");
        let text = String::from_utf8(out.stdout).unwrap();
        let hash = text.split_whitespace().next().unwrap().to_owned();
        (len, hash)
    }

    /// The end of each of `failed`'s logs, which the console is all that leaves the guest.
    fn print_logs(failed: &[&str]) {
        const LOG_TAIL: usize = 4096;
        for test in failed {
            for log in ["out.bad", "full", "dmesg"] {
                let path = format!("{XFSTESTS}/results/{test}.{log}");
                let Ok(data) = fs::read(&path) else { continue };
                let tail = String::from_utf8_lossy(&data[data.len().saturating_sub(LOG_TAIL)..]);
                eprintln!("==> {path}\n{tail}");
            }
        }
    }

    /// The tests this case runs, or CLADEFS_XFSTESTS's.
    fn selected(suite: Suite) -> Vec<String> {
        let lists = ["generic", "ext4"].map(|dir| {
            let path = format!("{XFSTESTS}/tests/{dir}/group.list");
            (dir, fs::read_to_string(&path).unwrap_or_else(|err| panic!("{path}: {err}")))
        });
        let select = |picks: &[&str]| selection::select(&lists, picks, &EXCLUDED).unwrap();
        match (std::env::var("XFSTESTS"), suite) {
            (Ok(picks), _) => select(&picks.split(',').collect::<Vec<_>>()),
            (Err(_), Suite::Dax) => select(&DAX),
            (Err(_), Suite::Broad(part)) => part.of(select(&BROAD_GROUPS)),
        }
    }

    /// Runs `tests`, the batch at `place`, through xfstests' `check`, and prints the logs of those
    /// that failed. What it says goes to the console as it says it: a test's name before the test,
    /// which is all a guest that hangs there leaves.
    fn check(place: &str, tests: &[String], test_dev: &str, scratch_dev: &str) {
        // Of no size, as tests make filesystems of any with these.
        let mkfs_opts = ext4_layout::mke2fs_args_of_any_size().join(" ");
        println!("{ASKED}{place} {}", tests.join(" "));
        // With a session keyring, which a login gives: without one each `keyctl` gets one of its own,
        // and the keys a test adds die with it. No test may wait on the console for input.
        let mut check = Command::new("keyctl")
            .args(["session", "-", "./check"])
            .args(tests)
            .stdin(Stdio::null())
            .current_dir(XFSTESTS)
            .envs([
                ("FSTYP", "ext4"),
                ("TEST_DEV", test_dev),
                ("TEST_DIR", TEST_MNT),
                ("SCRATCH_DEV", scratch_dev),
                ("SCRATCH_MNT", SCRATCH_MNT),
                ("MOUNT_OPTIONS", "-o dax"),
                ("TEST_FS_MOUNT_OPTS", "-o dax"),
                ("MKFS_OPTIONS", &mkfs_opts),
                ("USE_KMEMLEAK", "no"),
            ])
            .stdout(Stdio::piped())
            .spawn()
            .expect("running xfstests ./check");
        let mut from = check.stdout.take().unwrap();
        let (mut said, mut buf) = (Vec::new(), [0; 4096]);
        loop {
            let len = from.read(&mut buf).expect("reading what check says");
            if len == 0 {
                break;
            }
            said.extend_from_slice(&buf[..len]);
            std::io::stdout().write_all(&buf[..len]).unwrap();
            std::io::stdout().flush().unwrap();
        }
        let status = check.wait().unwrap();
        println!("{EXITED}{status}");
        let said = String::from_utf8_lossy(&said);
        let failed: Vec<&str> = said
            .lines()
            .filter_map(|line| line.strip_prefix("Failures: "))
            .flat_map(str::split_whitespace)
            .collect();
        print_logs(&failed);
    }

    /// Leaves both disks with no store the oracle can't tell from a dead one, unmounted: the
    /// test's filesystem settled, whether or not the last test left it mounted, and the scratch
    /// disk's too if it was. Of `Broad`, the scratch disk is made anew, all of it discarded: its
    /// tests make filesystems of part of it, and what an earlier one left past the last's end no
    /// `FITRIM` reaches.
    fn settle(
        oracle: &mut DaxOracleClient,
        label: &str,
        case: &TestDaxXfstests,
        test_dev: &str,
        scratch_dev: &str,
    ) {
        if !is_mount_point(TEST_MNT) {
            mount_dax(test_dev, TEST_MNT);
        }
        let mut mounts = vec![TEST_MNT];
        if is_mount_point(SCRATCH_MNT) {
            mounts.push(SCRATCH_MNT);
        } else if case.suite != Suite::Dax {
            run("blkdiscard", &["-f", scratch_dev]);
            make_ext4(scratch_dev, None);
        }
        oracle.verify_settled(label, &mounts);
    }

    fn setup_xfstests_guest_env() {
        for dir in [TEST_MNT, SCRATCH_MNT] {
            fs::create_dir_all(dir).unwrap();
        }
        for (link, target) in [
            ("/dev/fd", "/proc/self/fd"),
            ("/dev/stdin", "/proc/self/fd/0"),
            ("/dev/stdout", "/proc/self/fd/1"),
            ("/dev/stderr", "/proc/self/fd/2"),
        ] {
            let _ = std::os::unix::fs::symlink(target, link);
        }
        for (kind, at) in [("debugfs", "/sys/kernel/debug"), ("tracefs", "/sys/kernel/tracing")] {
            if !is_mount_point(at) {
                run("mount", &["-t", kind, kind, at]);
            }
        }
        run("ip", &["link", "set", "lo", "up"]);
        for user in ["fsgqa", "fsgqa2", "123456-fsgqa"] {
            let owner = format!("{user}:{user}");
            let home = format!("/home/{user}");
            run("chown", &["-R", &owner, &home]);
        }
    }

    fn run_write(case: &TestDaxXfstests, test_dev: &str, scratch_dev: &str) {
        setup_xfstests_guest_env();
        let mut oracle = DaxOracleClient::connect(ORACLE_PORT);
        std::thread::spawn(|| {
            loop {
                std::thread::sleep(WATCH_EVERY);
                let _ = fs::write("/proc/sysrq-trigger", "l");
            }
        });

        make_ext4(test_dev, None);
        make_ext4(scratch_dev, None);
        let tests = selected(case.suite);
        let batches = tests.chunks(BATCH);
        let of = batches.len();
        for (at, batch) in batches.enumerate() {
            check(&format!("{}/{of}", at + 1), batch, test_dev, scratch_dev);
            let label = format!("xfstests-{at}");
            settle(&mut oracle, &label, case, test_dev, scratch_dev);
        }
        if case.suite == Suite::Dax {
            run_fsx(scratch_dev, &mut oracle);
        }
        oracle.finish();
    }

    /// Upstream `ltp/fsx` with `>2 MiB` PMD extents and every fallocate mode (prealloc,
    /// punch_hole, zero_range, collapse_range, insert_range), mmap and truncate.
    fn run_fsx(scratch_dev: &str, oracle: &mut DaxOracleClient) {
        make_ext4(scratch_dev, None);
        mount_dax(scratch_dev, SCRATCH_MNT);

        let ops = std::env::var("FSX_OPS").unwrap_or_else(|_| "1500".to_owned());
        let pmd_file = format!("{SCRATCH_MNT}/fsx-pmd");
        let unaligned_file = format!("{SCRATCH_MNT}/fsx-unaligned");

        // 4 KiB aligned >2 MiB PMD-crossing fsx run.
        run(
            "/xfstests/ltp/fsx",
            &[
                "-q", "-N", &ops, "-S", "1", "-l", "8388608", "-o", "3145728", "-r", "4096", "-w",
                "4096", &pmd_file,
            ],
        );
        // 1-byte unaligned >2 MiB PMD-crossing fsx run.
        run(
            "/xfstests/ltp/fsx",
            &[
                "-q",
                "-N",
                &ops,
                "-S",
                "2",
                "-l",
                "6291456",
                "-o",
                "2621440",
                "-r",
                "1",
                "-w",
                "1",
                &unaligned_file,
            ],
        );

        for (name, path) in [("fsx-pmd", &pmd_file), ("fsx-unaligned", &unaligned_file)] {
            assert!(is_dax(path), "{path} must have STATX_ATTR_DAX");
            fs::OpenOptions::new().read(true).write(true).open(path).unwrap().sync_all().unwrap();
            let (len, hash) = sha256_file(path);
            println!("FSX_SHA256 {name} {len} {hash}");
        }

        oracle.verify_settled("xfstests-fsx-pmd", &[SCRATCH_MNT]);
    }

    fn run_read(case: &TestDaxXfstests, test_dev: &str, scratch_dev: &str) {
        fs::create_dir_all(SCRATCH_MNT).unwrap();
        fsck(test_dev);
        fsck(scratch_dev);

        mount_dax(scratch_dev, SCRATCH_MNT);
        let written = if case.suite == Suite::Dax { &FSX_FILES[..] } else { &[] };
        for name in written {
            let path = format!("{SCRATCH_MNT}/{name}");
            assert!(is_dax(&path), "{path} must have STATX_ATTR_DAX on cold read");
            let (len, hash) = sha256_file(&path);
            println!("FSX_READ_SHA256 {name} {len} {hash}");
        }
        let mut oracle = DaxOracleClient::connect(ORACLE_PORT);
        oracle.verify_settled("xfstests-cold-read", &[SCRATCH_MNT]);
        oracle.finish();
        println!("OK");
    }

    impl Test for TestDaxXfstests {
        fn in_guest(self: Box<Self>) {
            let (test_dev, scratch_dev) = wait_block_devices();
            match std::env::var(ROLE).expect("CLADEFS_DAX_XFSTESTS_ROLE").as_str() {
                "write" => run_write(&self, &test_dev, &scratch_dev),
                "read" => run_read(&self, &test_dev, &scratch_dev),
                other => panic!("unexpected role {other:?}"),
            }
        }
    }
}
