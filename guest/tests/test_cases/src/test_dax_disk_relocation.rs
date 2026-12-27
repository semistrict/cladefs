// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A DAX disk (`F_DISK`, `/dev/vext0`) whose cell has it relocate, under the guest: the block
//! device writes live blocks again elsewhere, has the guest's window map them there, and frees what
//! they were in (doc-27, Writers compact). The guest must see none of it (board 20034).
//!
//! 1. `fill`: writes every block, each in a commit and so an extent of its own, as the cell has
//!    only whole extents dead or not, and resets the VM, as a crash does.
//! 2. `write`: another VM reads them all, so that its window maps the cell's extents: what a VM
//!    wrote itself is in pages of its own, which no relocation touches. Then each commit writes
//!    some blocks over that the last ones wrote, and a few others in turn, but some never, so that
//!    each segment of the cell is soon sparse and not empty, those its window maps among them. Now
//!    and then it reads all of them. Then it resets the VM. The host syncs the cell meanwhile, each
//!    sync a segment or more of its own: what comes after so many of them, a round of relocation,
//!    does within seconds.
//! 3. `read`: another VM, whose window maps the disk anew, reads what the others wrote.
//!
//! The daemon must have relocated something as the second VM ran: only then has the disk a block
//! device that does, and the first is gone too soon for a round.

use macros::{guest, host};

pub struct TestDaxDiskRelocation;

const WINDOW: u64 = 256 << 20;
const ROLE: &str = "CLADEFS_DAX_DISK_RELOCATION_ROLE";

#[host]
mod host {
    use super::*;
    use crate::common::{
        ManagedDaemon, cladefs_guest_should_run, create_disk_cell, setup_rootfs, spawn_host_daemon,
        sync_cell,
    };
    use crate::vm::Vm;
    use crate::{ShouldRun, Test, TestOutcome, TestSetup};
    use anyhow::{Context, ensure};
    use std::ffi::CString;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    const CONTAINERFILE: &str = "\
FROM alpine:3.22
";

    fn boot(
        test_setup: &TestSetup,
        root: &Path,
        role: &str,
        cell: cladefs::CellId,
        cladefsd: &Path,
    ) -> anyhow::Result<()> {
        let mut vm = Vm::new(2, 512)?;
        vm.memory_backend(cladefsd);
        vm.guest_kernel()?;
        vm.cell_id_served("disk", cell, 2 * WINDOW, 0, cladefsd);
        vm.disk_window(WINDOW);
        vm.env(&CString::new(format!("{ROLE}={role}"))?);
        vm.root_image(&format!("{role}.rootfs.ext4"));
        let firecracker = vm.spawn_api(root, &test_setup.test_case, role, &Vm::api_socket(role))?;
        let (status, console) = firecracker.wait()?;
        crate::vm::split_console(std::fs::File::open(&console)?)?;
        ensure!(status.success(), "the {role} VM exited {status}");
        Ok(())
    }

    fn is_busy(err: &anyhow::Error) -> bool {
        let errno = err.downcast_ref::<cladefs::Error>().and_then(cladefs::Error::errno);
        errno == Some(cladefs::Errno::EBUSY)
    }

    /// The bytes relocated by the daemon whose stats are in `stats`, as it last wrote them.
    fn relocated(stats: &Path) -> anyhow::Result<u64> {
        let said = std::fs::read_to_string(stats)
            .with_context(|| format!("reading {}", stats.display()))?;
        let field =
            said.split_whitespace().find_map(|field| field.strip_prefix("relocated_bytes="));
        Ok(field.context("no relocated_bytes in the daemon's stats")?.parse()?)
    }

    impl Test for TestDaxDiskRelocation {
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
            // A daemon of its own, whose stats are of this disk alone.
            let sockets = tempfile::Builder::new().prefix("cladefs-relocation").tempdir()?;
            // The jailed Firecracker's user reaches the socket through it.
            std::fs::set_permissions(sockets.path(), std::fs::Permissions::from_mode(0o755))?;
            let socket = sockets.path().join("daemon.sock");
            let stats = test_setup.tmp_dir.join("relocation-stats.txt");
            let env = [("CLADEFSD_STATS", stats.as_os_str())];
            let daemon = ManagedDaemon::new(
                &test_setup,
                spawn_host_daemon(&test_setup, &socket, "daemon", &env, 4 << 30)?,
            );
            let cell = create_disk_cell(&socket, 2 * WINDOW)?;

            boot(&test_setup, &root, "fill", cell, &socket)?;
            let written = AtomicBool::new(false);
            let syncs = std::thread::scope(|scope| {
                let syncing = scope.spawn(|| -> anyhow::Result<u64> {
                    let mut syncs = 0;
                    while !written.load(Ordering::Acquire) {
                        match sync_cell(&socket, cell) {
                            Ok(()) => syncs += 1,
                            // The VM is taking the disk, or letting it go.
                            Err(err) if is_busy(&err) => {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            Err(err) => return Err(err).context("syncing the disk of a guest"),
                        }
                    }
                    Ok(syncs)
                });
                let booted = boot(&test_setup, &root, "write", cell, &socket);
                written.store(true, Ordering::Release);
                let syncs = syncing.join().expect("the syncing thread");
                booted?;
                syncs
            })?;
            // The daemon writes its stats now and then.
            let until = Instant::now() + Duration::from_secs(10);
            while relocated(&stats)? == 0 {
                ensure!(Instant::now() < until, "nothing was relocated in {syncs} syncs");
                std::thread::sleep(Duration::from_millis(100));
            }
            eprintln!("{} bytes relocated in {syncs} syncs", relocated(&stats)?);

            boot(&test_setup, &root, "read", cell, &socket)?;
            daemon.stop();
            Ok(())
        }

        fn check(self: Box<Self>, stdout: Vec<u8>, _test_setup: TestSetup) -> TestOutcome {
            let output = String::from_utf8_lossy(&stdout);
            let expected = ["FILLED", "WRITTEN", "OK"];
            if output.lines().filter(|line| !line.is_empty()).eq(expected) {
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
    use crate::guest_dax::Aligned;
    use nix::libc;
    use std::fs::{File, OpenOptions};
    use std::os::unix::fs::{FileExt as _, OpenOptionsExt as _};
    use std::time::Duration;

    const DEVICE: &str = "/dev/vext0";
    /// A page of the host's, at the most: a Mac's.
    const BLOCK: usize = 16 << 10;
    const BLOCKS: usize = 1024;
    /// Of so many blocks, the first is written over and over, those of [`COLD`] in turn, and the
    /// rest never again.
    const GROUP: usize = 16;
    const COLD: [usize; 12] = [1, 2, 3, 4, 6, 7, 8, 9, 11, 12, 13, 14];
    const GROUPS: usize = BLOCKS / GROUP;
    const COMMITS: usize = 2000;
    /// Between commits, so that the host's syncs, slower than they, are many beside them.
    const PAUSE: Duration = Duration::from_millis(10);

    /// The blocks commit `commit` writes.
    fn blocks(commit: usize) -> impl Iterator<Item = usize> {
        let hot = (0..13).map(move |nth| (commit * 13 + nth) % GROUPS * GROUP);
        let cold = (0..3).map(move |nth| {
            let nth = (commit * 3 + nth) % (GROUPS * COLD.len());
            nth / COLD.len() * GROUP + COLD[nth % COLD.len()]
        });
        hot.chain(cold)
    }

    /// Fills `block` with what write `seed` puts there, which no compression makes smaller.
    fn fill(block: &mut [u8], seed: usize) {
        let mut state = (seed as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        for word in block.chunks_exact_mut(8) {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            word.copy_from_slice(&state.to_le_bytes());
        }
    }

    /// The disk's blocks after `commits` commits, each block's write in `seeds`.
    struct Model {
        seeds: Vec<usize>,
        found: Aligned,
        block: Aligned,
    }

    impl Model {
        fn new() -> Self {
            Self {
                seeds: (0..BLOCKS).collect(),
                found: Aligned::new((BLOCKS * BLOCK) as u64, 0),
                block: Aligned::new(BLOCK as u64, 0),
            }
        }

        fn commit(&mut self, commit: usize) {
            for block in blocks(commit) {
                self.seeds[block] = BLOCKS * (commit + 1) + block;
            }
        }

        fn write(&mut self, disk: &File, block: usize) {
            fill(self.block.bytes(), self.seeds[block]);
            disk.write_all_at(self.block.bytes(), (block * BLOCK) as u64).unwrap();
        }

        fn check(&mut self, disk: &File, when: &str) {
            disk.read_exact_at(self.found.bytes(), 0).unwrap();
            for (nth, found) in self.found.bytes().chunks_exact(BLOCK).enumerate() {
                fill(self.block.bytes(), self.seeds[nth]);
                assert!(found == self.block.bytes(), "{when}: block {nth} is not as written");
            }
        }
    }

    impl Test for TestDaxDiskRelocation {
        fn in_guest(self: Box<Self>) {
            crate::guest_dax::wait_for_disk();
            let disk = (OpenOptions::new().read(true).write(true))
                .custom_flags(libc::O_DIRECT)
                .open(DEVICE)
                .unwrap();
            let mut model = Model::new();
            match std::env::var(ROLE).expect("the VM's role").as_str() {
                "fill" => {
                    for block in 0..BLOCKS {
                        model.write(&disk, block);
                        disk.sync_all().unwrap();
                    }
                    crate::guest_init::say_out("FILLED");
                    crate::guest_init::crash();
                }
                "write" => {
                    model.check(&disk, "before any commit");
                    for commit in 0..COMMITS {
                        model.commit(commit);
                        blocks(commit).for_each(|block| model.write(&disk, block));
                        disk.sync_all().unwrap();
                        if commit % 50 == 49 {
                            model.check(&disk, &format!("after commit {commit}"));
                        }
                        std::thread::sleep(PAUSE);
                    }
                    crate::guest_init::say_out("WRITTEN");
                    crate::guest_init::crash();
                }
                "read" => {
                    (0..COMMITS).for_each(|commit| model.commit(commit));
                    model.check(&disk, "after the crash");
                    println!("OK");
                }
                role => panic!("no role {role:?}"),
            }
        }
    }
}
