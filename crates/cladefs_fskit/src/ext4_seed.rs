// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! How every new ext4 of FSKit's is made, a cell's or a local image's: no `mke2fs` runs on a Mac.
//!
//! [`make_ext4`] writes the embedded seed, an empty ext4 of [`EXT4_SEED_BYTES`] that
//! `scripts/ext4-seed.py` made, with a UUID and a directory hash seed of its own. On a larger
//! device it then boots the fused guest once, with `lisafsd --block-disk /dev/wda --grow`, whose
//! `EXT4_IOC_RESIZE_FS` grows it to fill the device.

use crate::backing::BlockBacking;
use crate::fs_seed::{crc32c, decode_seed_blocks};
use crate::volume::{MountConfig, MountedVolume};
use anyhow::{Context as _, Result, ensure};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

/// The seed's size, and the least ext4 [`make_ext4`] makes.
pub const EXT4_SEED_BYTES: u64 = 256 << 20;

/// The largest ext4 [`make_ext4`] makes: what the guest's memory is known to do for.
pub const EXT4_MAX_BYTES: u64 = 64 << 30;

const BLOCK_SIZE: usize = 4096;

/// The seed's nonzero bytes, as [`decode_seed_blocks`] reads them.
const EXT4_SEED: &[u8] = include_bytes!("ext4_seed.bin");

/// The seed's superblocks, by the block each is in and where in it: the primary, and group 1's
/// backup (`sparse_super`).
pub const SUPERBLOCKS: [(u32, usize); 2] = [(0, PRIMARY_SUPERBLOCK), (32_768, 0)];
const PRIMARY_SUPERBLOCK: usize = 1024;

// `struct ext4_super_block` (Linux `fs/ext4/ext4.h`), little-endian.
const SB_SIZE: usize = 1024;
const SB_MAGIC: std::ops::Range<usize> = 0x38..0x3a;
const SB_FEATURE_INCOMPAT: std::ops::Range<usize> = 0x60..0x64;
const SB_UUID: std::ops::Range<usize> = 0x68..0x78;
const SB_HASH_SEED: std::ops::Range<usize> = 0xec..0xfc;
const SB_CHECKSUM: std::ops::Range<usize> = 0x3fc..0x400;
const MAGIC: [u8; 2] = 0xef53_u16.to_le_bytes();
/// The metadata's checksums are seeded by a field of the superblock's, not by the UUID.
const INCOMPAT_CSUM_SEED: u32 = 0x2000;

/// What makes one ext4 made of the seed unlike another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    pub uuid: [u8; 16],
    /// What names' hashes in large directories are keyed by, so that nobody can make names that
    /// collide without reading the disk.
    pub hash_seed: [u8; 16],
}

impl Identity {
    pub fn random() -> Result<Self> {
        let uuid = crate::fs_seed::random_uuid_v4()?;
        Ok(Self { uuid, hash_seed: crate::fs_seed::random_uuid_v4()? })
    }
}

/// Whether `start`, the first bytes of a device, holds an ext4's superblock.
pub fn is_ext4(start: &[u8]) -> bool {
    let superblock = start.get(PRIMARY_SUPERBLOCK..).unwrap_or_default();
    superblock.get(SB_MAGIC) == Some(MAGIC.as_slice())
}

/// ext4's checksum of a superblock: CRC32C without the last inversion.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn superblock_checksum(superblock: &[u8]) -> Result<[u8; 4]> {
    let covered = superblock.get(..SB_CHECKSUM.start).context("short ext4 superblock")?;
    Ok((!crc32c(covered)).to_le_bytes())
}

/// Decodes a seed, checks that its superblocks are sound, and gives them `identity`.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn parse_seed(seed: &[u8], identity: Identity) -> Result<BTreeMap<u32, [u8; BLOCK_SIZE]>> {
    let mut blocks = decode_seed_blocks::<BLOCK_SIZE>("ext4", seed)?;
    for (index, at) in SUPERBLOCKS {
        let superblock = blocks
            .get_mut(&index)
            .and_then(|block| block.get_mut(at..)?.get_mut(..SB_SIZE))
            .with_context(|| format!("no ext4 superblock in block {index}"))?;
        ensure!(
            superblock.get(SB_MAGIC) == Some(MAGIC.as_slice()),
            "block {index} holds no ext4 superblock"
        );
        ensure!(
            superblock.get(SB_CHECKSUM) == Some(superblock_checksum(superblock)?.as_slice()),
            "the ext4 superblock in block {index} has a wrong checksum"
        );
        let features = superblock
            .get(SB_FEATURE_INCOMPAT)
            // A range of another length than its type's is a bug, reported below.
            .and_then(|bytes| bytes.try_into().ok())
            .map(u32::from_le_bytes)
            .context("short ext4 superblock")?;
        ensure!(
            features & INCOMPAT_CSUM_SEED != 0,
            "the ext4's checksums are seeded by the UUID of the superblock in block {index}"
        );

        let mut set = |field, bytes: &[u8]| -> Result<()> {
            superblock.get_mut(field).context("short ext4 superblock")?.copy_from_slice(bytes);
            Ok(())
        };
        set(SB_UUID, &identity.uuid)?;
        set(SB_HASH_SEED, &identity.hash_seed)?;
        let checksum = superblock_checksum(superblock)?;
        superblock
            .get_mut(SB_CHECKSUM)
            .context("short ext4 superblock")?
            .copy_from_slice(&checksum);
    }
    Ok(blocks)
}

/// Writes the seed, as `identity`, to `backing`, which is zeros, writable and at least
/// [`EXT4_SEED_BYTES`] long, and flushes it.
pub fn write_seed(backing: &dyn BlockBacking, identity: Identity) -> Result<()> {
    ensure!(!backing.read_only(), "cannot make an ext4 on a read-only device");
    let size = backing.disk_size();
    ensure!(
        size >= EXT4_SEED_BYTES,
        "a new ext4 needs at least {} MiB (got {size} bytes)",
        EXT4_SEED_BYTES >> 20
    );
    for (index, data) in &parse_seed(EXT4_SEED, identity)? {
        let offset = u64::from(*index) * BLOCK_SIZE as u64;
        backing
            .write_at(offset, data)
            .with_context(|| format!("writing the ext4 seed's block {index}"))?;
    }
    backing.flush().context("flushing the ext4 seed")
}

/// Refuses a size [`make_ext4`] can't make an ext4 of: outside `EXT4_SEED_BYTES..=EXT4_MAX_BYTES`,
/// or not a multiple of 4 KiB.
pub fn check_ext4_size(size: u64) -> Result<()> {
    ensure!(
        (EXT4_SEED_BYTES..=EXT4_MAX_BYTES).contains(&size),
        "a new ext4 must be between {} MiB and {} GiB (got {size} bytes)",
        EXT4_SEED_BYTES >> 20,
        EXT4_MAX_BYTES >> 30
    );
    ensure!(size.is_multiple_of(BLOCK_SIZE as u64), "an ext4's size must be 4 KiB aligned");
    Ok(())
}

/// Makes a new ext4 filling `backing`, with an identity of its own: the seed, grown in the guest
/// (`kernel_path`, the fused `unkernel-fs-hardened`) when `backing` is larger than it. Refuses
/// what [`check_ext4_size`] refuses. Returns once the grown ext4 is synced, unmounted and flushed
/// to `backing`.
pub fn make_ext4(backing: Arc<dyn BlockBacking>, kernel_path: &Path) -> Result<()> {
    let size = backing.disk_size();
    check_ext4_size(size)?;
    let needs_grow = size > EXT4_SEED_BYTES;
    if needs_grow {
        // Checked before the seed is written, so that a missing guest leaves the device as it was.
        ensure!(
            kernel_path.is_file(),
            "missing the fused guest unkernel-fs-hardened at {}",
            kernel_path.display()
        );
    }

    write_seed(backing.as_ref(), Identity::random()?)?;
    if needs_grow {
        let mut config = MountConfig::new(kernel_path.to_path_buf());
        config.grow_fs = true;
        let volume = MountedVolume::mount_in_process(Arc::clone(&backing), &config)
            .with_context(|| format!("growing the ext4 seed to {size} bytes"))?;
        let errno = std::io::Error::from_raw_os_error;
        volume.sync().map_err(|err| anyhow::anyhow!("syncing the grown ext4: {}", errno(err)))?;
        volume
            .unmount()
            .map_err(|err| anyhow::anyhow!("unmounting the grown ext4: {}", errno(err)))?;
    }
    backing.flush().context("flushing the new ext4")
}
