// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! An OCI image imported on the host into an `F_DISK` cell as ext4, in a guest on `/dev/vext0`:
//!
//! Imports a 2-layer image (gzipped lower + raw upper, with permissions including setuid/sticky,
//! arbitrary uid/gid, mtimes, symlinks short & long, hard links, char/block devices, FIFO,
//! `security.capability` + `user.origin` xattrs, 3 MiB file, 1 MiB holey file, whiteouts, opaque
//! dir, implicit dirs) via `ImportImage` (`IMPORT_FILESYSTEM_EXT4`, `make_version = true`) into a
//! 128 MiB cell, forks its version, boots a Firecracker VM on the fork inside a 256 MiB DAX window,
//! runs `e2fsck -f -n`, mounts `-o dax`, verifies every entry and DAX, writes a file and
//! overwrites an imported one (a page, part of one, a page mapped, the tail), and checks both,
//! and the ext4, once remounted.

use macros::{guest, host};

pub struct TestDaxDiskImport;

const MTIME: u64 = 1_600_000_000;
const PASSWD: &[u8] = b"root:x:0:0:root:/root:/bin/sh\nuser:x:1000:1000::/home/user:/bin/sh\n";
const NOTES: &[u8] = b"the user's notes\n";
const MOTD: &[u8] = b"replaced by the upper layer\n";
const CAPABILITY: [u8; 20] = [1, 0, 0, 2, 0, 0x20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
#[cfg(feature = "guest")]
const WRITTEN: &str = "written-by-the-guest";

const CAPACITY: u64 = 128 << 20;
#[cfg(feature = "host")]
const WINDOW: u64 = 256 << 20;

fn large() -> Vec<u8> {
    (0..(3 << 20) + 4321).map(|i: usize| (i % 251) as u8 ^ (i / 4096) as u8).collect()
}

fn holey() -> Vec<u8> {
    [&b"before the hole"[..], &[0; 1 << 20], b"after the hole"].concat()
}

fn long_symlink_target() -> String {
    "a".repeat(300)
}

#[host]
mod host {
    use super::*;
    use crate::common::{cladefs_guest_should_run, setup_rootfs};
    use crate::vm::Vm;
    use crate::{ShouldRun, Test, TestOutcome, TestSetup};
    use anyhow::Context as _;
    use cladefs::cladefsd::control::proto::{
        ForkCellRequest, ImportFilesystem, ImportImageRequest,
    };
    use cladefs::import::testing::{Entry, Kind, gzip, layer, oci_layout, opaque, whiteout};
    use cladefs::testing::control_path;
    use std::path::PathBuf;

    const CONTAINERFILE: &str = "\
FROM alpine:3.22
RUN apk add --no-cache e2fsprogs util-linux
";

    fn layers() -> anyhow::Result<Vec<Vec<u8>>> {
        let large = large();
        let holey = holey();
        let long_sym = long_symlink_target();
        let lower = layer(&[
            Entry::new("etc", Kind::Dir).mtime(MTIME + 1),
            Entry::new("etc/passwd", Kind::File(PASSWD)).mtime(MTIME + 2),
            Entry::new("etc/motd", Kind::File(b"the lower layer's\n")),
            Entry::new("tmp", Kind::Dir).perm(0o1777).mtime(MTIME),
            Entry::new("usr/bin/sudo", Kind::File(b"#!/bin/false\n")).perm(0o4755).mtime(MTIME),
            Entry::new("bin/ping", Kind::File(b"#!/bin/false\n"))
                .perm(0o755)
                .mtime(MTIME)
                .xattrs(&[("security.capability", &CAPABILITY), ("user.origin", b"lower")]),
            Entry::new("home/user", Kind::Dir).perm(0o700).owner(1000, 1000).mtime(MTIME),
            Entry::new("home/user/notes", Kind::File(NOTES))
                .perm(0o600)
                .owner(1000, 100)
                .mtime(MTIME),
            Entry::new("home/user/link", Kind::Symlink("notes")).owner(1000, 100).mtime(MTIME),
            Entry::new("home/user/longlink", Kind::Symlink(&long_sym))
                .owner(1000, 100)
                .mtime(MTIME),
            Entry::new("dev/null", Kind::CharDevice(1, 3)).perm(0o666).mtime(MTIME),
            Entry::new("dev/sda1", Kind::BlockDevice(8, 1)).perm(0o660).owner(0, 6).mtime(MTIME),
            Entry::new("run/fifo", Kind::Fifo).perm(0o620).mtime(MTIME),
            Entry::new("data/large", Kind::File(&large)).mtime(MTIME),
            Entry::new("data/holey", Kind::File(&holey)).mtime(MTIME),
            Entry::new("gone", Kind::File(b"whited out\n")),
            Entry::new("cache/stale", Kind::File(b"stale\n")),
            Entry::new("home/user/hard", Kind::HardLink("home/user/notes")),
        ])?;
        let upper = layer(&[
            Entry::new(&whiteout("gone"), Kind::File(b"")),
            Entry::new(&opaque("cache"), Kind::File(b"")),
            Entry::new("cache/fresh", Kind::File(b"fresh\n")).mtime(MTIME),
            Entry::new("etc/motd", Kind::File(MOTD)).owner(1, 2).mtime(MTIME + 3),
        ])?;
        Ok(vec![gzip(&lower)?, upper])
    }

    impl Test for TestDaxDiskImport {
        fn should_run(&self) -> ShouldRun {
            cladefs_guest_should_run()
        }

        fn rootfs_image(&self) -> Option<crate::rootfs::Image> {
            Some(crate::rootfs::Image::new(CONTAINERFILE))
        }

        fn timeout_secs(&self) -> u64 {
            180
        }

        fn start_vm(self: Box<Self>, test_setup: TestSetup) -> anyhow::Result<()> {
            let root = setup_rootfs(&test_setup)?;
            let dir = &test_setup.tmp_dir;
            let layout = dir.join("image");
            oci_layout(&layout, "cladefs/test:disk-import", &layers()?)?;

            let cladefsd: PathBuf =
                std::env::var_os("CLADEFSD").context("CLADEFSD not set")?.into();
            let control = crate::common::control(&cladefsd)?;
            let imported = control.call(async |client| {
                client
                    .import_image(ImportImageRequest {
                        capacity: CAPACITY,
                        image: control_path(&layout),
                        reference: "cladefs/test:disk-import".into(),
                        tenant: 0,
                        filesystem: ImportFilesystem::Ext4.into(),
                        make_version: true,
                        ephemeral: false,
                    })
                    .await
            })?;
            anyhow::ensure!(imported.version != 0, "expected non-zero version from import_image");
            let base = cladefs::CellId { tenant: imported.tenant, id: imported.cell };
            let fork = control
                .call(async |client| {
                    client
                        .fork_cell(ForkCellRequest {
                            tenant: base.tenant,
                            cell: base.id,
                            version: imported.version,
                            ..Default::default()
                        })
                        .await
                })
                .map(|r| cladefs::CellId { tenant: r.tenant, id: r.cell })?;

            let mut vm = Vm::new(2, 512)?;
            vm.memory_backend(&cladefsd);
            vm.guest_kernel()?;
            vm.cell_id_served("disk", fork, CAPACITY, 0, &cladefsd);
            vm.disk_window(WINDOW);
            let firecracker =
                vm.spawn_api(&root, &test_setup.test_case, "guest", &Vm::api_socket("guest"))?;
            firecracker.wait_clean("guest")?;
            Ok(())
        }

        fn check(self: Box<Self>, stdout: Vec<u8>, _test_setup: TestSetup) -> TestOutcome {
            let output = String::from_utf8_lossy(&stdout);
            if output == "OK\n" {
                TestOutcome::Pass
            } else {
                TestOutcome::Fail(format!("expected \"OK\\n\", got {output:?}"))
            }
        }
    }
}

#[guest]
mod guest {
    use super::*;
    use crate::Test;
    use crate::crash_harness::guest::{MNT, fsck, mount_dax, umount, wait_for_disk};
    use crate::guest_dax::{SharedMapping, is_dax};
    use nix::libc;
    use std::ffi::CString;
    use std::fs;
    use std::os::unix::fs::{FileExt as _, FileTypeExt as _, MetadataExt as _};

    fn path(rel: &str) -> String {
        format!("{MNT}/{rel}")
    }

    fn stat(rel: &str) -> (u32, u32, u32, i64) {
        let md = fs::symlink_metadata(path(rel)).unwrap();
        (md.mode(), md.uid(), md.gid(), md.mtime())
    }

    fn xattr(rel: &str, name: &str) -> Vec<u8> {
        let (p, n) = (CString::new(path(rel)).unwrap(), CString::new(name).unwrap());
        let mut value = vec![0u8; 256];
        // SAFETY: valid NUL-terminated C strings and writable `value` buffer.
        let len = unsafe {
            libc::lgetxattr(p.as_ptr(), n.as_ptr(), value.as_mut_ptr().cast(), value.len())
        };
        assert!(len >= 0, "lgetxattr {rel} {name}: {}", std::io::Error::last_os_error());
        value.truncate(len as usize);
        value
    }

    fn names(rel: &str) -> Vec<String> {
        let mut out: Vec<String> = fs::read_dir(path(rel))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != "lost+found")
            .collect();
        out.sort();
        out
    }

    /// Overwrites the imported `large` at `path` and flushes it: a page, part of one, a page by a
    /// mapping, and its end. What it holds then.
    fn overwrite(path: &str) -> Vec<u8> {
        let mut holds = large();
        let file = fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
        let tail = 3 << 20;
        for (offset, len, byte) in
            [(0, 4096, 0xa1), (4096 + 137, 500, 0xb2), (tail, holds.len() - tail, 0xd4)]
        {
            let range = &mut holds[offset..offset + len];
            range.fill(byte);
            file.write_all_at(range, offset as u64).unwrap();
        }
        let mut mapping = SharedMapping::new(&file, 8192, 4096);
        mapping.write(0, &[0xc3; 4096]);
        mapping.sync();
        holds[8192..12288].fill(0xc3);
        file.sync_all().unwrap();
        holds
    }

    impl Test for TestDaxDiskImport {
        fn in_guest(self: Box<Self>) {
            wait_for_disk(CAPACITY);
            fsck();
            mount_dax();

            let mtime = MTIME as i64;
            assert_eq!(stat("etc"), (0o40755, 0, 0, mtime + 1));
            assert_eq!(stat("etc/passwd"), (0o100644, 0, 0, mtime + 2));
            assert_eq!(fs::read(path("etc/passwd")).unwrap(), PASSWD);
            assert_eq!(stat("tmp"), (0o41777, 0, 0, mtime));
            assert_eq!(stat("usr/bin/sudo"), (0o104755, 0, 0, mtime));
            assert_eq!(stat("usr"), (0o40755, 0, 0, 0));

            assert_eq!(xattr("bin/ping", "security.capability"), CAPABILITY);
            assert_eq!(xattr("bin/ping", "user.origin"), b"lower");

            assert_eq!(stat("home/user"), (0o40700, 1000, 1000, mtime));
            assert_eq!(stat("home/user/notes"), (0o100600, 1000, 100, mtime));
            let notes = fs::metadata(path("home/user/notes")).unwrap();
            let hard = fs::metadata(path("home/user/hard")).unwrap();
            assert_eq!((hard.ino(), hard.nlink()), (notes.ino(), 2));
            assert_eq!(fs::read(path("home/user/hard")).unwrap(), NOTES);
            assert_eq!(stat("home/user/link"), (0o120777, 1000, 100, mtime));
            assert_eq!(fs::read_link(path("home/user/link")).unwrap().to_str(), Some("notes"));
            assert_eq!(fs::read(path("home/user/link")).unwrap(), NOTES);
            assert_eq!(
                fs::read_link(path("home/user/longlink")).unwrap().to_str(),
                Some(long_symlink_target().as_str())
            );

            let null = fs::symlink_metadata(path("dev/null")).unwrap();
            assert!(null.file_type().is_char_device());
            assert_eq!(
                (null.mode() & 0o7777, libc::major(null.rdev()), libc::minor(null.rdev())),
                (0o666, 1, 3)
            );
            let sda1 = fs::symlink_metadata(path("dev/sda1")).unwrap();
            assert!(sda1.file_type().is_block_device());
            assert_eq!((sda1.gid(), libc::major(sda1.rdev()), libc::minor(sda1.rdev())), (6, 8, 1));
            assert_eq!(stat("run/fifo"), (0o10620, 0, 0, mtime));

            assert_eq!(fs::read(path("data/large")).unwrap(), large());
            assert_eq!(fs::read(path("data/holey")).unwrap(), holey());
            assert!(is_dax(&path("data/large")), "imported large file must be DAX");

            // Upper layer overrides, whiteout, opaque directory.
            assert_eq!(stat("etc/motd"), (0o100644, 1, 2, mtime + 3));
            assert_eq!(fs::read(path("etc/motd")).unwrap(), MOTD);
            assert!(!fs::exists(path("gone")).unwrap());
            assert_eq!(names("cache"), ["fresh"]);
            assert_eq!(
                names(""),
                ["bin", "cache", "data", "dev", "etc", "home", "run", "tmp", "usr"]
            );

            // Guest writes to the forked disk persist across unmount/fsck/remount.
            fs::write(path(WRITTEN), b"the fork's own").unwrap();
            assert!(is_dax(&path(WRITTEN)), "written file must be DAX");

            // So do its writes over what was imported, which the fork shares with its version.
            let overwritten = overwrite(&path("data/large"));

            umount();
            fsck();
            mount_dax();
            assert_eq!(fs::read(path(WRITTEN)).unwrap(), b"the fork's own");
            assert_eq!(fs::read(path("data/large")).unwrap(), overwritten);
            umount();
            println!("OK");
        }
    }
}
