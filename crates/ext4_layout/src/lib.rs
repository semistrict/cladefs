// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! How the ext4 of a DAX disk is laid out: the one place that says it, for the importer, which
//! makes tenants' disks, and for the tests' guests, which make their own.

/// The least disk whose journal mke2fs would make 64 MiB or more. A smaller one's is smaller.
const LARGE: u64 = 2 << 30;

/// The least disk that mke2fs gives as few inodes as it should have: one for each 16 KiB, or fewer.
const SPARSE_INODES: u64 = 512 << 20;

const BLOCK: u64 = 4096;

/// A block group: as many blocks as one block's bitmap tells of.
const GROUP: u64 = 8 * BLOCK * BLOCK;

/// The inodes of a whole group with one for each 16 KiB.
const GROUP_INODES: u64 = GROUP / (16 << 10);

/// The least last group that mke2fs may keep: it leaves one out of the filesystem, and its inodes to
/// the others, that hasn't blocks for two bitmaps, its inode table and 50 more. Its table is half
/// that of [`GROUP_INODES`], of 256 bytes each, where one group's inodes are shared by two. Up to
/// twice as large a group may yet be left out, which has the others' inodes too many, not too few.
const LEAST_GROUP: u64 = (2 + GROUP_INODES / 2 * 256 / BLOCK + 50) * BLOCK;

/// The inodes ext4 keeps for itself: ten reserved ones, `lost+found`'s and the orphan file's.
const OWN_INODES: u64 = 12;

/// What `mke2fs` is given to make a DAX disk's ext4, whatever its size.
///
/// The metadata is kept together, so that what a file's change touches of it lies in few of the
/// disk's extents, where ext4 spreads it over all of the disk, some for each 2 GiB:
///
/// - `packed_meta_blocks` puts every group's bitmaps and inode table, and the journal, at the
///   disk's start.
/// - `-G 16384` does so for the groups a growth adds: those of 2 TiB share one run of metadata. No
///   more than that, as the kernel counts a flexible group's free blocks in 31 bits, and grows
///   with no larger one (`MAX_RESIZE_BG`).
///
/// Nothing is left for the mounted filesystem to zero (`lazy_*_init=0`). The new disk isn't
/// discarded (`nodiscard`): it reads zeros as it is.
const LAYOUT: [&str; 10] = [
    "-t",
    "ext4",
    "-b",
    "4096",
    "-O",
    "^inline_data",
    "-G",
    "16384",
    "-E",
    "lazy_itable_init=0,lazy_journal_init=0,nodiscard,packed_meta_blocks=1",
];

/// What `mke2fs` is given to make the ext4 of a disk of `disk_size` bytes that is to hold `files`
/// files and directories at first, beside its device and what to populate it with: [`LAYOUT`], and
///
/// - A journal of 64 MiB at the most, where a large disk's would be 1 GiB: ext4 writes all of it in
///   turn, each block of it new data to commit and upload.
/// - Of a small disk, as many inodes for each group as a large one has: one for each 16 KiB of a
///   whole group. mke2fs would make four times as many, whose tables would take 6% of the disk.
///   Every group a growth adds has as many as the first, so a disk smaller than a group has those
///   of a whole one, or one for each of its blocks if that is fewer.
/// - Of a disk whose first files need more than that, as many as they need, and as many again, up to
///   one for each block.
pub fn mke2fs_args(disk_size: u64, files: u64) -> Vec<String> {
    let mut args = LAYOUT.map(str::to_owned).to_vec();
    let room = files.saturating_mul(2).saturating_add(OWN_INODES);
    // mke2fs gives a disk of many TiB an inode for each 64 KiB at the least.
    if disk_size < SPARSE_INODES || room > disk_size / (64 << 10) {
        let last = u64::from(disk_size % GROUP >= LEAST_GROUP);
        let groups = (disk_size / GROUP + last).max(1);
        let inodes = room.max(groups.saturating_mul(GROUP_INODES)).min(disk_size / BLOCK);
        args.extend(["-N".to_owned(), inodes.min(u64::from(u32::MAX)).to_string()]);
    }
    if disk_size >= LARGE {
        args.extend(["-J", "size=64"].map(str::to_owned));
    }
    args
}

/// [`mke2fs_args`] for disks of sizes not known yet, a test suite's: an inode for each 16 KiB.
pub fn mke2fs_args_of_any_size() -> Vec<String> {
    LAYOUT.into_iter().chain(["-i", "16384"]).map(str::to_owned).collect()
}
