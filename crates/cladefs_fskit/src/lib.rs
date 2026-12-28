// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Hardened `wasm2c` AOT `unkernel` + LISAFS filesystem volume engine and C FFI for macOS FSKit.
//!
//! Mounts ext4, and the XFS disks made before 2026-12-26, on local disk images, FSKit block devices or `cladefs` `Kind::Disk` cells,
//! inside a jailed `wasm2c` AOT `unkernel` whose kernel runs the fused guest's `lisafsd`, with zero
//! V8, zero Node.js, zero VM hypervisor, and zero kernel extensions. A new ext4, a cell's or an
//! image's, is the embedded seed grown in the guest ([`ext4_seed::make_ext4`]), never `mke2fs`.

pub mod backing;
mod config_dir;
pub mod daemon;
pub mod errno;
pub mod ext4_seed;
pub mod ffi;
pub mod fs_seed;
pub mod lisafs_client;
pub mod volume;

pub use backing::{
    BlockBacking, CallbackBacking, CladefsCellBacking, FileBacking, ResourceTarget, open_target,
};
pub use unkernel_host::SandboxMode;
pub use volume::{DirEntry, FSKIT_ROOT_ID, ItemAttr, MountBackend, MountConfig, MountedVolume};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backing::load_cladefs_config_dir;
    use crate::errno::linux_errno_to_host;
    use crate::volume::{
        RO_CACHE_MAX_BYTES, RoMetaCache, from_linux_xattr_name, ino_to_item_id, to_linux_xattr_name,
    };
    use cladefs_core::{CellId, Host};
    use cladefs_lisafs_guest::wire::Statx;
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::Arc;

    #[test]
    fn resource_target_url_edge_cases() {
        assert_eq!(
            ResourceTarget::parse("/tmp/nonexistent-disk.img").unwrap(),
            ResourceTarget::File(PathBuf::from("/tmp/nonexistent-disk.img"))
        );
        assert_eq!(
            ResourceTarget::parse("file:///tmp/my%20disk.ext4").unwrap(),
            ResourceTarget::File(PathBuf::from("/tmp/my disk.ext4"))
        );
        assert_eq!(
            ResourceTarget::parse("cladefs://dir/var/lib/cladefs/cell1").unwrap(),
            ResourceTarget::CladefsDir { dir: PathBuf::from("/var/lib/cladefs/cell1") }
        );

        // `cladefs://version/<tenant>/<cell>/<version>` uses Crockford base-32 (`CellId::from_str`)
        // by default so all-digit base-32 IDs match `cladefsctl` output, and supports `dec:` for
        // raw decimal IDs.
        let expected_cell: CellId = "0/1234".parse().unwrap();
        assert_eq!(expected_cell.id, 34_916);
        assert_eq!(
            ResourceTarget::parse("cladefs://version/0/1234/42").unwrap(),
            ResourceTarget::CladefsVersion {
                cell: expected_cell,
                version: 42,
                bucket: None,
                config_dir: None,
                grpc: None,
            }
        );
        assert_eq!(
            ResourceTarget::parse(
                "cladefs://version/0/dec:309055293751347/406744557331239510?config=/tmp/cfg"
            )
            .unwrap(),
            ResourceTarget::CladefsVersion {
                cell: CellId { tenant: 0, id: 309_055_293_751_347 },
                version: 406_744_557_331_239_510,
                bucket: None,
                config_dir: Some(PathBuf::from("/tmp/cfg")),
                grpc: None,
            }
        );
        // 'u' is invalid in Crockford base-32 (must not silently fall back to base-36).
        assert!(ResourceTarget::parse("cladefs://version/0/uuu/1").is_err());

        // `cladefs://cell/<tenant>/<cell>[?grpc=<sock>]` persistent RW cell URL.
        assert_eq!(
            ResourceTarget::parse("cladefs://cell/1/1234").unwrap(),
            ResourceTarget::CladefsCell { cell: "1/1234".parse().unwrap(), grpc: None }
        );
        assert_eq!(
            ResourceTarget::parse("cladefs://cell/1/1234?grpc=/tmp/c.sock").unwrap(),
            ResourceTarget::CladefsCell {
                cell: "1/1234".parse().unwrap(),
                grpc: Some(PathBuf::from("/tmp/c.sock")),
            }
        );
        assert!(ResourceTarget::parse("cladefs://cell/1").is_err());
        assert!(ResourceTarget::parse("cladefs://cell/1/2/3").is_err());

        assert!(ResourceTarget::parse("").is_err());
        assert!(ResourceTarget::parse("http://example.com/disk.img").is_err());
        assert!(ResourceTarget::parse("cladefs://socket/tmp/vm.sock").is_err());
        assert!(ResourceTarget::parse("cladefs://unknown/foo").is_err());
        assert!(ResourceTarget::parse("cladefs://dir/bad%ZZ").is_err());
    }

    #[test]
    fn ino_to_item_id_is_collision_free_and_avoids_reserved() {
        for root_ino in [1u64, 2, 36, 128, 256, 999_999] {
            assert_eq!(ino_to_item_id(root_ino, root_ino), FSKIT_ROOT_ID);
            let mut seen = HashSet::new();
            for ino in [0u64, 1, 2, 3, 4, 36, 128, 256, 999_999, 1_000_000] {
                let id = ino_to_item_id(root_ino, ino);
                assert!(id >= FSKIT_ROOT_ID, "reserved FSKit ID {id} returned for ino={ino}");
                if ino != root_ino {
                    assert_ne!(id, FSKIT_ROOT_ID, "non-root ino={ino} collided with root");
                }
                assert!(seen.insert(id), "collision for root_ino={root_ino}, ino={ino} -> id={id}");
            }
        }
    }

    #[test]
    fn ro_meta_cache_enforces_byte_budget_and_eviction() {
        let mut cache = RoMetaCache::default();
        let st = Statx::default();
        cache.insert_attr(10, st);
        cache.insert_lookup(FSKIT_ROOT_ID, b"foo".to_vec(), Ok(ItemAttr { item_id: 10, stat: st }));
        assert!(cache.approx_bytes() > 0);
        cache.evict_item(10);
        assert_eq!(cache.approx_bytes(), 0);

        // Repeatedly inserting large directories must never exceed `RO_CACHE_MAX_BYTES`.
        for dir_id in 100..260u64 {
            let entries: Vec<DirEntry> = (0..1024u64)
                .map(|i| DirEntry {
                    item_id: dir_id * 10_000 + i,
                    name: vec![b'a'; 128],
                    d_type: 8,
                    cookie: i + 1,
                })
                .collect();
            cache.insert_dir(dir_id, entries);
            assert!(
                cache.approx_bytes() <= RO_CACHE_MAX_BYTES,
                "RoMetaCache exceeded byte budget: {} > {}",
                cache.approx_bytes(),
                RO_CACHE_MAX_BYTES
            );
        }
    }

    /// Ranges zeroed in a cell read as zeros to the byte, whatever their edges, and a large one
    /// keeps nothing of itself in the cell: a growing ext4 zeroes 2 MiB for each group it adds.
    #[test]
    fn a_cell_zeroes_a_range_exactly_and_stores_none_of_a_large_one() {
        const LEN: usize = 6 << 20;
        let device = cladefs_fs::Storage::memory(64 << 20).into_device();
        let blocks =
            block_device::BlockDevice::open(device, block_device::Options::default()).unwrap();
        blocks.resize(LEN as u64).unwrap();
        let cell = CladefsCellBacking::from_block_device(blocks.clone(), false, None).unwrap();
        let mut model: Vec<u8> = (0..LEN).map(|i| (i % 251) as u8 + 1).collect();
        cell.write_at(0, &model).unwrap();
        const MIB: usize = 1 << 20;
        for (at, len) in [
            (0, 0),
            (512, 512),
            (3584, 1024),
            (4096, MIB - 4096),
            (MIB + 512, MIB),
            (2 * MIB + 512, MIB + 4096),
            (4 * MIB, 2 * MIB),
        ] {
            cell.write_zeroes(at as u64, len as u64).unwrap();
            model[at..at + len].fill(0);
        }
        cell.flush().unwrap();
        let mut read = vec![0; LEN];
        cell.read_at(0, &mut read).unwrap();
        assert!(
            read == model,
            "differs at {:?}",
            read.iter().zip(&model).position(|(a, b)| a != b)
        );
        let stored =
            blocks.committed_non_hole_runs_in(std::slice::from_ref(&(0..LEN as u64))).unwrap();
        assert!(stored.iter().all(|range| range.end <= 4 * MIB as u64), "{stored:?}");
        assert_refuses_zeroes_outside(&cell);
        cell.read_at(0, &mut read).unwrap();
        assert!(read == model, "a refused range changed the cell");
    }

    /// An image's file zeroes a range to the byte, and nothing of one it doesn't hold whole.
    #[test]
    fn a_file_zeroes_a_range_exactly_or_not_at_all() {
        const LEN: usize = 200 << 10;
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut model = vec![7; LEN];
        std::fs::write(file.path(), &model).unwrap();
        let image = FileBacking::open(file.path(), false).unwrap();
        for (at, len) in [(0, 0), (3584, 1024), (8192, 100 << 10), (LEN - 512, 512), (LEN, 0)] {
            image.write_zeroes(at as u64, len as u64).unwrap();
            model[at..at + len].fill(0);
        }
        assert_refuses_zeroes_outside(&image);
        assert!(std::fs::read(file.path()).unwrap() == model);
    }

    fn assert_refuses_zeroes_outside(backing: &dyn BlockBacking) {
        let size = backing.disk_size();
        for (at, len) in [
            (size - 512, 1024),
            (size, 1),
            (size + 1, 0),
            (0, size + 1),
            (0, u64::MAX),
            (u64::MAX - 1, 1),
            (u64::MAX, 2),
        ] {
            let refused = backing.write_zeroes(at, len).unwrap_err();
            assert_eq!(refused.raw_os_error(), Some(libc::EINVAL), "{len} at {at}");
        }
    }

    #[test]
    fn callback_backing_refuses_rw_flush_without_flush_fn() {
        unsafe extern "C" fn dummy_read(
            _ctx: *mut std::ffi::c_void,
            _offset: u64,
            buf: *mut u8,
            len: usize,
        ) -> i32 {
            // SAFETY: Test buffer valid for `len` bytes.
            unsafe { std::ptr::write_bytes(buf, 0, len) };
            0
        }
        let rw = unsafe {
            CallbackBacking::new(std::ptr::null_mut(), 4096, false, dummy_read, None, None, None)
        };
        let err = rw.flush().expect_err("RW flush without flush_fn must fail");
        assert_eq!(err.raw_os_error(), Some(libc::EOPNOTSUPP));

        let ro = unsafe {
            CallbackBacking::new(std::ptr::null_mut(), 4096, true, dummy_read, None, None, None)
        };
        ro.flush().expect("RO flush is a no-op");
    }

    #[test]
    fn load_cladefs_config_dir_isolates_per_host_without_mutating_env() {
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir1.path().join("secrets")).unwrap();
        std::fs::create_dir_all(dir2.path().join("secrets")).unwrap();
        std::fs::write(dir1.path().join("secrets/master-key"), "k1").unwrap();
        std::fs::write(dir2.path().join("secrets/master-key"), "k2").unwrap();
        std::fs::write(
            dir1.path().join("cladefsd.toml"),
            "[bucket]\nurl = \"file:///tmp/b1\"\n[kms]\nmaster_key_file = \"/elsewhere/master-key\"\n",
        )
        .unwrap();
        std::fs::write(
            dir2.path().join("cladefsd.toml"),
            "[bucket]\nurl = \"file:///tmp/b2\"\n[kms]\nmaster_key_file = \"/elsewhere/master-key\"\n",
        )
        .unwrap();
        std::fs::write(
            dir1.path().join("secrets/cladefsd.env"),
            "AWS_ACCESS_KEY_ID=AKIA111\nAWS_SECRET_ACCESS_KEY=SECRET111\n",
        )
        .unwrap();
        std::fs::write(
            dir2.path().join("secrets/cladefsd.env"),
            "AWS_ACCESS_KEY_ID=AKIA222\nAWS_SECRET_ACCESS_KEY=SECRET222\n",
        )
        .unwrap();

        let l1 = load_cladefs_config_dir(dir1.path()).unwrap();
        let l2 = load_cladefs_config_dir(dir2.path()).unwrap();
        let h1 = Host::new();
        let h2 = Host::new();
        h1.configure_with_vars(&l1.config, l1.extra_vars).unwrap();
        h2.configure_with_vars(&l2.config, l2.extra_vars).unwrap();

        assert_eq!(h1.home_bucket_url().as_deref(), Some("file:///tmp/b1"));
        assert_eq!(h2.home_bucket_url().as_deref(), Some("file:///tmp/b2"));
        assert_eq!(
            h1.kms_vars().unwrap().get("CLADEFS_MASTER_KEY_FILE"),
            Some(dir1.path().join("secrets/master-key").to_str().unwrap())
        );
        assert_eq!(
            h2.kms_vars().unwrap().get("CLADEFS_MASTER_KEY_FILE"),
            Some(dir2.path().join("secrets/master-key").to_str().unwrap())
        );
        assert_eq!(h1.kms_vars().unwrap().get("AWS_ACCESS_KEY_ID"), Some("AKIA111"));
        assert_eq!(h2.kms_vars().unwrap().get("AWS_ACCESS_KEY_ID"), Some("AKIA222"));
        // Process environment must not have been mutated.
        assert_ne!(std::env::var("AWS_ACCESS_KEY_ID").ok().as_deref(), Some("AKIA222"));
        assert_ne!(std::env::var("AWS_ACCESS_KEY_ID").ok().as_deref(), Some("AKIA111"));
    }

    #[test]
    fn daemon_save_and_import_config_preserves_monotonic_token_and_socket_layout() {
        let root = tempfile::tempdir().unwrap();
        let cfg_dir = root.path().join("cladefs");
        let sock_dir = root.path().join("group");
        let key_src = root.path().join("src-key");
        std::fs::write(&key_src, "test-master-key-bytes").unwrap();

        daemon::save_config(
            &cfg_dir,
            &sock_dir,
            &daemon::SaveConfigParams {
                bucket_url: "s3://test-bucket".into(),
                endpoint_url: Some("https://r2.example.invalid".into()),
                region: Some("auto".into()),
                access_key_id: Some("AKIA_TEST".into()),
                secret_access_key: Some("SECRET_TEST".into()),
                kms_url: None,
                master_key_file: Some(key_src.clone()),
            },
        )
        .unwrap();

        let loaded = cladefs_config::Config::from_toml_file(&cfg_dir.join("cladefsd.toml"))
            .map_err(anyhow::Error::msg)
            .unwrap();
        assert_eq!(loaded.daemon.token, Some(1));
        assert_eq!(
            loaded.daemon.control_socket.as_deref(),
            Some(sock_dir.join("c.sock").as_path())
        );
        assert_eq!(loaded.daemon.vm_socket.as_deref(), Some(sock_dir.join("v.sock").as_path()));
        assert_eq!(loaded.daemon.tenants_dir.as_deref(), Some(sock_dir.join("t").as_path()));
        assert_eq!(loaded.bucket.url.as_deref(), Some("s3://test-bucket"));
        assert_eq!(
            loaded.kms.master_key_file.as_deref(),
            Some(cfg_dir.join("secrets/src-key").as_path())
        );
        let env_vars = cladefs_config::parse_env_file(&cfg_dir.join("secrets/cladefsd.env"))
            .map_err(anyhow::Error::msg)
            .unwrap();
        assert!(env_vars.iter().any(|(k, v)| k == "AWS_ACCESS_KEY_ID" && v == "AKIA_TEST"));
        assert!(
            env_vars
                .iter()
                .any(|(k, v)| k == "AWS_ENDPOINT_URL" && v == "https://r2.example.invalid")
        );

        // Importing a source config with a higher token raises the token monotonically, and
        // re-importing a lower token never regresses it.
        let src = root.path().join("import-src");
        std::fs::create_dir_all(src.join("secrets")).unwrap();
        std::fs::write(
            src.join("cladefsd.toml"),
            "[daemon]\ntoken = 7\n[bucket]\nurl = \"s3://imported\"\n",
        )
        .unwrap();
        std::fs::write(
            src.join("secrets/cladefsd.env"),
            "CLADEFSD_TOKEN=999\nAWS_ACCESS_KEY_ID=AKIA_IMP\n",
        )
        .unwrap();
        daemon::import_config_dir(&src, &cfg_dir, &sock_dir).unwrap();
        let after_hi = cladefs_config::Config::from_toml_file(&cfg_dir.join("cladefsd.toml"))
            .map_err(anyhow::Error::msg)
            .unwrap();
        assert_eq!(after_hi.daemon.token, Some(7));
        let imp_env = cladefs_config::parse_env_file(&cfg_dir.join("secrets/cladefsd.env"))
            .map_err(anyhow::Error::msg)
            .unwrap();
        assert!(!imp_env.iter().any(|(k, _)| k == "CLADEFSD_TOKEN"));
        assert!(imp_env.iter().any(|(k, v)| k == "AWS_ACCESS_KEY_ID" && v == "AKIA_IMP"));

        // Saving again must preserve token = 7 (never regress back to 1).
        daemon::save_config(
            &cfg_dir,
            &sock_dir,
            &daemon::SaveConfigParams {
                bucket_url: "s3://imported".into(),
                endpoint_url: None,
                region: None,
                access_key_id: None,
                secret_access_key: None,
                kms_url: None,
                master_key_file: None,
            },
        )
        .unwrap();
        let after_resave = cladefs_config::Config::from_toml_file(&cfg_dir.join("cladefsd.toml"))
            .map_err(anyhow::Error::msg)
            .unwrap();
        assert_eq!(after_resave.daemon.token, Some(7));
    }

    #[test]
    fn errno_and_xattr_translation() {
        assert_eq!(linux_errno_to_host(2), libc::ENOENT);
        assert_eq!(linux_errno_to_host(36), libc::ENAMETOOLONG);
        assert_eq!(linux_errno_to_host(39), libc::ENOTEMPTY);
        assert_eq!(linux_errno_to_host(95), libc::EOPNOTSUPP);
        #[cfg(target_os = "macos")]
        assert_eq!(linux_errno_to_host(61), libc::ENOATTR);

        assert_eq!(to_linux_xattr_name(b"com.apple.FinderInfo"), b"user.com.apple.FinderInfo");
        assert_eq!(to_linux_xattr_name(b"user.already"), b"user.already");
        assert_eq!(
            from_linux_xattr_name(b"user.com.apple.quarantine"),
            Some(b"com.apple.quarantine".to_vec())
        );
        assert_eq!(from_linux_xattr_name(b"security.selinux"), None);
        assert_eq!(from_linux_xattr_name(b"user."), None);
    }

    /// The fused guest (`unkernel-fs-hardened`, whose kernel runs `lisafsd`) that tests booting a
    /// guest use, when `CLADEFS_UNKERNEL_W2C` names it.
    fn fused_guest() -> Option<PathBuf> {
        std::env::var_os("CLADEFS_UNKERNEL_W2C").map(PathBuf::from)
    }

    #[test]
    fn a_new_ext4_is_the_seed_with_an_identity_of_its_own_grown_to_its_device() {
        use ext4_seed::{EXT4_MAX_BYTES, EXT4_SEED_BYTES, Identity};

        let dir = tempfile::tempdir().unwrap();
        let image = |name: &str, size: u64| {
            let path = dir.path().join(name);
            std::fs::File::create(&path).unwrap().set_len(size).unwrap();
            path
        };
        let size = EXT4_SEED_BYTES + (128 << 20);

        // Both superblocks carry the identity, with a checksum that holds: CRC32C with no last
        // inversion.
        for name in ["cell1.ext4", "cell2.ext4"] {
            let backing = FileBacking::open(&image(name, size), false).unwrap();
            let identity = Identity::random().unwrap();
            assert_ne!(identity.uuid, identity.hash_seed);
            assert_ne!(identity, Identity::random().unwrap());
            ext4_seed::write_seed(&backing, identity).unwrap();
            for (block, at) in ext4_seed::SUPERBLOCKS {
                let mut sb = [0u8; 1024];
                backing.read_at(u64::from(block) * 4096 + at as u64, &mut sb).unwrap();
                assert_eq!(sb[0x38..0x3a], 0xef53_u16.to_le_bytes());
                assert_eq!(sb[0x68..0x78], identity.uuid);
                assert_eq!(sb[0xec..0xfc], identity.hash_seed);
                assert_eq!(sb[0x3fc..], (!fs_seed::crc32c(&sb[..0x3fc])).to_le_bytes());
            }
        }

        // Undersized and read-only backings must fail hard.
        let identity = Identity::random().unwrap();
        let tiny = FileBacking::open(&image("tiny.ext4", 16 << 20), false).unwrap();
        assert!(ext4_seed::write_seed(&tiny, identity).is_err());
        let read_only = FileBacking::open(&image("ro.ext4", size), true).unwrap();
        assert!(ext4_seed::write_seed(&read_only, identity).is_err());

        // `make_ext4`'s bounds, at their edges.
        let (min, max) = (EXT4_SEED_BYTES, EXT4_MAX_BYTES);
        for ok in [min, min + 4096, max - 4096, max] {
            ext4_seed::check_ext4_size(ok).unwrap_or_else(|e| panic!("{ok} refused: {e:#}"));
        }
        for bad in [0, 1, min - 4096, min + 1, max - 1, max + 4096, u64::MAX] {
            assert!(ext4_seed::check_ext4_size(bad).is_err(), "{bad} accepted");
        }

        // A device holding no filesystem it mounts is refused by name before any guest boots.
        let plain = image("plain.img", 1 << 20);
        let plain_backing = open_target(&ResourceTarget::File(plain), true).unwrap();
        let refused =
            MountedVolume::mount_in_process(plain_backing, &MountConfig::new(PathBuf::new()))
                .err()
                .expect("a device without an ext4 must be refused");
        assert!(
            format!("{refused:#}").contains("neither an ext4"),
            "unexpected refusal: {refused:#}"
        );

        // With the fused guest, make a new ext4 as cells and images are made (`make_ext4`: the seed
        // grown past its own size), exercise 2.5 MiB bulk read/write, batch
        // syncfs, single-FD fsync and a clean-sync no-op, unmount, and remount RO.
        let Some(kernel) = fused_guest() else {
            eprintln!("SKIPPED in-guest ext4 grow check: set CLADEFS_UNKERNEL_W2C");
            return;
        };
        let grown = image("grown.ext4", size);
        ext4_seed::make_ext4(Arc::new(FileBacking::open(&grown, false).unwrap()), &kernel)
            .expect("make_ext4");
        let bulk_len: usize = 2 * 1024 * 1024 + 512 * 1024 + 137;
        let bulk_byte = |i: usize| ((i.wrapping_mul(31) ^ (i >> 7)) & 0xff) as u8;
        {
            let backing = open_target(&ResourceTarget::File(grown.clone()), false).unwrap();
            let vol = MountedVolume::mount_in_process(backing, &MountConfig::new(kernel.clone()))
                .expect("mount grown ext4");
            let stfs = vol.statfs().expect("statfs after grow");
            let total_bytes = stfs.blocks * u64::try_from(stfs.block_size).unwrap();
            assert!(
                total_bytes > EXT4_SEED_BYTES,
                "expected the ext4 to be larger than its seed, got {total_bytes}"
            );
            let f = vol.create_file(FSKIT_ROOT_ID, b"hello.txt", 0o644, 0, 0).expect("create");
            assert_eq!(vol.write(f.item_id, 0, b"fresh new cell").expect("write"), 14);
            vol.setxattr(f.item_id, b"com.apple.FinderInfo", b"FNDRTG", 0).expect("setxattr");
            assert_eq!(
                vol.getxattr(f.item_id, b"com.apple.FinderInfo").expect("getxattr"),
                b"FNDRTG"
            );

            // Multi-packet bulk write + read (2.5 MiB + unaligned tail + short read).
            let bulk_src: Vec<u8> = (0..bulk_len).map(bulk_byte).collect();
            let bulk_f = vol.create_file(FSKIT_ROOT_ID, b"bulk.bin", 0o644, 0, 0).expect("bulk");
            assert_eq!(vol.write(bulk_f.item_id, 0, &bulk_src).expect("bulk write"), bulk_len);
            let mut bulk_dst = vec![0u8; bulk_len + 4096];
            assert_eq!(vol.read(bulk_f.item_id, 0, &mut bulk_dst).expect("bulk read"), bulk_len);
            assert_eq!(&bulk_dst[..bulk_len], &bulk_src[..]);
            // Unaligned offset read across a chunk boundary.
            let mut mid_dst = vec![0u8; 64 * 1024];
            let mid_off = 1024 * 1024 - 123;
            assert_eq!(
                vol.read(bulk_f.item_id, mid_off as u64, &mut mid_dst).expect("unaligned read"),
                mid_dst.len()
            );
            assert_eq!(&mid_dst[..], &bulk_src[mid_off..mid_off + mid_dst.len()]);

            // Multi-file creation + batch syncfs + repeated clean sync no-op + single-FD fsync.
            let mut last_id = 0;
            for i in 0..16u32 {
                let name = format!("file_{i:02}.txt");
                let f =
                    vol.create_file(FSKIT_ROOT_ID, name.as_bytes(), 0o644, 0, 0).expect("create");
                assert_eq!(vol.write(f.item_id, 0, b"fresh new file").expect("write"), 14);
                last_id = f.item_id;
            }
            vol.sync().expect("batch syncfs");
            vol.sync().expect("clean sync no-op");
            assert_eq!(vol.write(last_id, 0, b"updated file!!").expect("overwrite"), 14);
            vol.sync().expect("single-FD fsync");
            vol.unmount().expect("unmount");
        }
        {
            let backing = open_target(&ResourceTarget::File(grown), true).unwrap();
            let mut ro_cfg = MountConfig::new(kernel);
            ro_cfg.read_only = true;
            let vol = MountedVolume::mount_in_process(backing, &ro_cfg).expect("remount ext4 RO");
            let f = vol.lookup(FSKIT_ROOT_ID, b"hello.txt").expect("lookup persisted");
            let mut buf = [0u8; 32];
            let n = vol.read(f.item_id, 0, &mut buf).expect("read persisted");
            assert_eq!(&buf[..n], b"fresh new cell");
            assert_eq!(
                vol.getxattr(f.item_id, b"com.apple.FinderInfo").expect("getxattr RO"),
                b"FNDRTG"
            );
            let bulk_f = vol.lookup(FSKIT_ROOT_ID, b"bulk.bin").expect("lookup bulk.bin");
            let mut bulk_dst = vec![0u8; bulk_len];
            assert_eq!(vol.read(bulk_f.item_id, 0, &mut bulk_dst).expect("read bulk RO"), bulk_len);
            for (i, &b) in bulk_dst.iter().enumerate() {
                assert_eq!(b, bulk_byte(i), "mismatch at {i}");
            }
            let f0 = vol.lookup(FSKIT_ROOT_ID, b"file_00.txt").expect("lookup persisted 00");
            let f15 = vol.lookup(FSKIT_ROOT_ID, b"file_15.txt").expect("lookup persisted 15");
            let n0 = vol.read(f0.item_id, 0, &mut buf).expect("read persisted 00");
            assert_eq!(&buf[..n0], b"fresh new file");
            let n15 = vol.read(f15.item_id, 0, &mut buf).expect("read persisted 15");
            assert_eq!(&buf[..n15], b"updated file!!");
            assert_eq!(
                vol.create_file(FSKIT_ROOT_ID, b"ro_fail.txt", 0o644, 0, 0).unwrap_err(),
                libc::EROFS
            );
            vol.unmount().expect("unmount RO");
        }
    }

    #[test]
    fn file_backing_vectored_io_handles_scatter_gather_and_eof_zero_fill() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("vec.img");
        let f = std::fs::File::create(&img).unwrap();
        f.set_len(16 * 1024).unwrap();
        drop(f);

        let backing = backing::FileBacking::open(&img, false).unwrap();
        let p1 = [0xAAu8; 4096];
        let p2 = [0xBBu8; 2048];
        let p3 = [0xCCu8; 4096];
        backing
            .write_vectored_at(
                4096,
                &[
                    std::io::IoSlice::new(&p1),
                    std::io::IoSlice::new(&p2),
                    std::io::IoSlice::new(&p3),
                ],
            )
            .unwrap();

        let mut r1 = [0xFFu8; 3000];
        let mut r2 = [0xFFu8; 3144];
        let mut r3 = [0xFFu8; 6144]; // extends past 16 KiB EOF; trailing 2048 bytes must be zeroed
        backing
            .read_vectored_at(
                4096,
                &mut [
                    std::io::IoSliceMut::new(&mut r1),
                    std::io::IoSliceMut::new(&mut r2),
                    std::io::IoSliceMut::new(&mut r3),
                ],
            )
            .unwrap();
        let mut combined = Vec::new();
        combined.extend_from_slice(&r1);
        combined.extend_from_slice(&r2);
        combined.extend_from_slice(&r3);
        assert_eq!(&combined[..4096], &p1);
        assert_eq!(&combined[4096..6144], &p2);
        assert_eq!(&combined[6144..10240], &p3);
        assert!(combined[10240..].iter().all(|&b| b == 0));
    }

    /// Reproducible throughput benchmark across `MountedVolume` on a fresh ext4 image.
    #[test]
    #[ignore = "throughput benchmark; run manually with CLADEFS_UNKERNEL_W2C"]
    fn bench_kwshm_vs_vsock_inline() {
        let kernel = fused_guest().expect("set CLADEFS_UNKERNEL_W2C");

        let dir = tempfile::tempdir().unwrap();
        let total_mib = 256usize;
        let total_bytes = total_mib * 1024 * 1024;
        let buf_1m = vec![0x5Au8; 1024 * 1024];
        let mut rd_1m = vec![0u8; 1024 * 1024];
        let buf_128k = vec![0x3Cu8; 128 * 1024];
        let mut rd_128k = vec![0u8; 128 * 1024];
        let mut rd_4k = vec![0u8; 4096];

        let img = dir.path().join("bench_ext4.img");
        std::fs::File::create(&img).unwrap().set_len(1024 * 1024 * 1024).unwrap();
        // A 1 GiB ext4, grown once before benchmarking.
        ext4_seed::make_ext4(Arc::new(FileBacking::open(&img, false).unwrap()), &kernel)
            .expect("make_ext4");

        let backing = open_target(&ResourceTarget::File(img), false).unwrap();
        let vol = MountedVolume::mount_in_process(backing, &MountConfig::new(kernel))
            .expect("bench mount");

        let fname = "bench_inline.dat";
        let file = vol
            .create_file(FSKIT_ROOT_ID, fname.as_bytes(), 0o644, 0, 0)
            .expect("create bench file");

        // 1. Sequential 1 MiB write (256 MiB) + end fsync
        let t0 = std::time::Instant::now();
        let mut off = 0u64;
        while (off as usize) < total_bytes {
            assert_eq!(vol.write(file.item_id, off, &buf_1m).unwrap(), buf_1m.len());
            off += buf_1m.len() as u64;
        }
        vol.sync().unwrap();
        let seq_w_1m = total_mib as f64 / t0.elapsed().as_secs_f64();

        // 2. Sequential 1 MiB read (256 MiB, hot in guest page cache -> pure transport speed)
        let t1 = std::time::Instant::now();
        off = 0;
        while (off as usize) < total_bytes {
            assert_eq!(vol.read(file.item_id, off, &mut rd_1m).unwrap(), rd_1m.len());
            off += rd_1m.len() as u64;
        }
        let seq_r_1m_hot = total_mib as f64 / t1.elapsed().as_secs_f64();

        // 3. Sequential 128 KiB write (128 MiB) + end fsync
        let bytes_128 = 128 * 1024 * 1024usize;
        let t2 = std::time::Instant::now();
        off = 0;
        while (off as usize) < bytes_128 {
            assert_eq!(vol.write(file.item_id, off, &buf_128k).unwrap(), buf_128k.len());
            off += buf_128k.len() as u64;
        }
        vol.sync().unwrap();
        let seq_w_128k = 128.0 / t2.elapsed().as_secs_f64();

        // 4. Sequential 128 KiB read (128 MiB)
        let t3 = std::time::Instant::now();
        off = 0;
        while (off as usize) < bytes_128 {
            assert_eq!(vol.read(file.item_id, off, &mut rd_128k).unwrap(), rd_128k.len());
            off += rd_128k.len() as u64;
        }
        let seq_r_128k_hot = 128.0 / t3.elapsed().as_secs_f64();

        // 5. Random 4 KiB read (4000 ops -> verify no small-I/O regression)
        let ops_4k = 4000usize;
        let t4 = std::time::Instant::now();
        let mut rng = 0x1234_5678_9abc_def0u64;
        for _ in 0..ops_4k {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            let page = ((rng >> 16) as usize) % (total_bytes / 4096);
            assert_eq!(vol.read(file.item_id, (page * 4096) as u64, &mut rd_4k).unwrap(), 4096);
        }
        let rand_r_4k_iops = ops_4k as f64 / t4.elapsed().as_secs_f64();

        vol.unlink(FSKIT_ROOT_ID, fname.as_bytes(), false).unwrap();
        vol.unmount().unwrap();

        eprintln!(
            "BENCH fs=ext4 mode=w2c-inline seq_write_1m_mib_s={seq_w_1m:.2} seq_read_1m_mib_s={seq_r_1m_hot:.2} seq_write_128k_mib_s={seq_w_128k:.2} seq_read_128k_mib_s={seq_r_128k_hot:.2} rand_read_4k_iops={rand_r_4k_iops:.1}"
        );
    }

    /// End-to-end hardened `wasm2c` `unkernel` mount test when `CLADEFS_UNKERNEL_W2C` and
    /// `CLADEFS_FSKIT_TEST_IMG` (an ext4 image or `cladefs://` URL) are provided in the environment.
    #[test]
    fn end_to_end_unkernel_mount_if_configured() {
        let (Some(kernel), Ok(img)) = (fused_guest(), std::env::var("CLADEFS_FSKIT_TEST_IMG"))
        else {
            return;
        };
        let scratch = tempfile::tempdir().expect("tempdir");
        let cfg = MountConfig::new(kernel);

        // Boot 1 (RW): exercise mkdir, create, write, read, xattrs, symlink, hardlink, readdir,
        // rename, unlink, sync, and clean unmount.
        {
            let backing = open_target(&ResourceTarget::parse(&img).unwrap(), false).unwrap();
            let vol = MountedVolume::mount_in_process(backing, &cfg).expect("mount #1");
            if !unkernel_host::is_process_already_sandboxed() {
                assert_eq!(vol.backend_name(), "w2c-process");
                assert!(vol.is_sandboxed(), "expected Seatbelt/seccomp sandbox on w2c helper");
            }
            let stfs = vol.statfs().expect("statfs");
            assert!(stfs.block_size > 0);

            let dir = vol.mkdir(FSKIT_ROOT_ID, b"fskit_e2e", 0o755, 0, 0).expect("mkdir");
            let file = vol.create_file(dir.item_id, b"hello.txt", 0o644, 0, 0).expect("create");
            assert_eq!(vol.write(file.item_id, 0, b"hello macOS FSKit!").expect("write"), 18);
            let mut buf = [0u8; 32];
            let n = vol.read(file.item_id, 0, &mut buf).expect("read");
            assert_eq!(&buf[..n], b"hello macOS FSKit!");

            // Multi-packet write/read (> 32 KiB KWVSOCK_RX_MAX) verifies vsock segmentation.
            let big = vol.create_file(dir.item_id, b"big.bin", 0o644, 0, 0).expect("create big");
            let big_payload: Vec<u8> = (0..(128 * 1024)).map(|i| (i % 251) as u8).collect();
            assert_eq!(
                vol.write(big.item_id, 0, &big_payload).expect("write 128K"),
                big_payload.len()
            );
            let mut big_back = vec![0u8; big_payload.len()];
            assert_eq!(
                vol.read(big.item_id, 0, &mut big_back).expect("read 128K"),
                big_payload.len()
            );
            assert_eq!(big_back, big_payload);
            vol.unlink(dir.item_id, b"big.bin", false).expect("unlink big");

            // macOS xattr <-> Linux user.* round-trip
            vol.setxattr(file.item_id, b"com.apple.FinderInfo", b"TAGDATA", 0).expect("setxattr");
            assert_eq!(
                vol.getxattr(file.item_id, b"com.apple.FinderInfo").expect("getxattr"),
                b"TAGDATA"
            );
            let xnames = vol.listxattr(file.item_id).expect("listxattr");
            assert!(xnames.iter().any(|n| n == b"com.apple.FinderInfo"));

            // Symlink + hardlink + rename + readdir
            let sym = vol.symlink(dir.item_id, b"link.txt", b"hello.txt", 0, 0).expect("symlink");
            assert_eq!(vol.readlink(sym.item_id).expect("readlink"), b"hello.txt");
            let hl = vol.link(dir.item_id, file.item_id, b"hard.txt").expect("hardlink");
            assert_eq!(hl.item_id, file.item_id);
            vol.rename(dir.item_id, b"hard.txt", dir.item_id, b"hard_renamed.txt").expect("rename");
            let entries = vol.readdir(dir.item_id).expect("readdir");
            let names: Vec<&[u8]> = entries.iter().map(|e| e.name.as_slice()).collect();
            assert!(names.contains(&b"hello.txt".as_slice()));
            assert!(names.contains(&b"link.txt".as_slice()));
            assert!(names.contains(&b"hard_renamed.txt".as_slice()));
            vol.unlink(dir.item_id, b"hard_renamed.txt", false).expect("unlink");

            vol.sync().expect("sync");
            vol.unmount().expect("unmount #1");
        }

        // Boot 2 (RO): verify persistence across reboot and host-enforced EROFS.
        {
            let backing = open_target(&ResourceTarget::parse(&img).unwrap(), true).unwrap();
            let mut ro_cfg = cfg.clone();
            ro_cfg.read_only = true;
            let vol = MountedVolume::mount_in_process(backing, &ro_cfg).expect("mount #2");
            let dir = vol.lookup(FSKIT_ROOT_ID, b"fskit_e2e").expect("lookup dir");
            let file = vol.lookup(dir.item_id, b"hello.txt").expect("lookup file");
            let mut buf = [0u8; 32];
            let n = vol.read(file.item_id, 0, &mut buf).expect("read persisted");
            assert_eq!(&buf[..n], b"hello macOS FSKit!");
            assert_eq!(
                vol.getxattr(file.item_id, b"com.apple.FinderInfo").expect("getxattr persisted"),
                b"TAGDATA"
            );
            let sym = vol.lookup(dir.item_id, b"link.txt").expect("lookup symlink");
            assert_eq!(vol.readlink(sym.item_id).expect("readlink persisted"), b"hello.txt");
            assert_eq!(
                vol.create_file(dir.item_id, b"forbidden.txt", 0o644, 0, 0).unwrap_err(),
                libc::EROFS
            );
            vol.unmount().expect("unmount #2");
        }

        // Untrusted corrupt/garbage disk image must fail cleanly without hanging or leaking.
        {
            let corrupt_path = scratch.path().join("corrupt.img");
            std::fs::write(&corrupt_path, vec![0xDEu8; 64 * 1024]).expect("write corrupt img");
            let backing = open_target(&ResourceTarget::File(corrupt_path), true).unwrap();
            let mut ro_cfg = cfg.clone();
            ro_cfg.read_only = true;
            assert!(
                MountedVolume::mount_in_process(backing, &ro_cfg).is_err(),
                "corrupt garbage image must fail mount cleanly"
            );
        }
    }

    #[test]
    fn mount_hotbed_version_live() {
        let Ok(target_url) = std::env::var("CLADEFS_HOTBED_TEST_URL") else {
            return;
        };
        let Some(kernel) = fused_guest() else {
            return;
        };
        let parsed = ResourceTarget::parse(&target_url).expect("parse hotbed URL");
        let backing = open_target(&parsed, true).expect("open hotbed bucket version");
        eprintln!("opened hotbed cell backing: {} bytes", backing.disk_size());
        let mut cfg = MountConfig::new(kernel);
        cfg.read_only = true;
        let vol = MountedVolume::mount_in_process(backing, &cfg).expect("mount hotbed cell");
        let stfs = vol.statfs().expect("statfs");
        eprintln!(
            "statfs: block_size={} blocks={} blocks_free={}",
            stfs.block_size, stfs.blocks, stfs.blocks_free
        );
        let entries = vol.readdir(FSKIT_ROOT_ID).expect("readdir /");
        let names: Vec<String> =
            entries.iter().map(|e| String::from_utf8_lossy(&e.name).into_owned()).collect();
        eprintln!("root entries ({}): {:?}", names.len(), names);
        assert!(!names.is_empty(), "hotbed cell root should be non-empty");
        // Verify `stat_child` returns the exact same deterministic item_id as `readdir` without
        // opening guest control FDs.
        for e in &entries {
            let st = vol.stat_child(FSKIT_ROOT_ID, &e.name).expect("stat_child");
            assert_eq!(st.item_id, e.item_id, "stat_child/readdir item_id mismatch");
        }
        if let Ok(etc) = vol.lookup(FSKIT_ROOT_ID, b"etc")
            && let Ok(osr) = vol.lookup(etc.item_id, b"os-release")
        {
            if crate::volume::mode_to_fskit_type(osr.stat.mode) == 3 {
                let target = vol.readlink(osr.item_id).expect("readlink /etc/os-release");
                eprintln!("/etc/os-release -> {}", String::from_utf8_lossy(&target));
            } else {
                let mut buf = vec![0u8; 512];
                let n = vol.read(osr.item_id, 0, &mut buf).expect("read /etc/os-release");
                eprintln!("/etc/os-release:\n{}", String::from_utf8_lossy(&buf[..n]));
            }
        }
        vol.unmount().expect("unmount hotbed cell");
    }
}
