// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! How the ext4 of a DAX disk is laid out: the one place that says it, for the importer, which
//! makes tenants' disks, and for the tests' guests, which make their own.

/// The least disk whose journal mke2fs would make 64 MiB or more. A smaller one's is smaller.
const LARGE: u64 = 2 << 30;

/// The least disk that mke2fs gives as few inodes as it should have: one for each 16 KiB, or fewer.
const SPARSE_INODES: u64 = 512 << 20;

/// The bytes of disk for each inode, as `mke2fs -i` takes them, the fewest inodes first, up to one
/// a block, the most a group has.
const BYTES_PER_INODE: [(u64, &str); 3] = [(16384, "16384"), (8192, "8192"), (4096, "4096")];

/// What `mke2fs` is given to make the ext4 of a disk of `disk_size` bytes that is to hold `inodes`
/// files and directories at first, beside its device and what to populate it with.
///
/// The metadata is kept together, so that what a file's change touches of it lies in few of the
/// disk's extents, where ext4 spreads it over all of the disk, some for each 2 GiB:
///
/// - `packed_meta_blocks` puts every group's bitmaps and inode table, and the journal, at the
///   disk's start.
/// - `-G 16384` does so for the groups a growth adds: those of 2 TiB share one run of metadata. No
///   more than that, as the kernel counts a flexible group's free blocks in 31 bits, and grows
///   with no larger one (`MAX_RESIZE_BG`).
/// - The journal is 64 MiB at the most, where a large disk's would be 1 GiB: ext4 writes all of it
///   in turn, each block of it new data to commit and upload.
/// - A small disk has an inode for each 16 KiB, as a large one has. mke2fs would make four times as
///   many, and so would every group a growth adds: their tables would take 6% of the disk. Only a
///   disk whose first files need more has more, with room for as many files again.
/// - Nothing is left for the mounted filesystem to zero (`lazy_*_init=0`). The new disk isn't
///   discarded (`nodiscard`): it reads zeros as it is.
pub fn mke2fs_args(disk_size: u64, inodes: u64) -> Vec<&'static str> {
    let mut args = vec!["-t", "ext4", "-b", "4096", "-O", "^inline_data", "-G", "16384", "-E"];
    args.push("lazy_itable_init=0,lazy_journal_init=0,nodiscard,packed_meta_blocks=1");
    let room = inodes.saturating_mul(2);
    let [fewest, .., most] = BYTES_PER_INODE;
    if disk_size < SPARSE_INODES || room > disk_size / fewest.0 {
        let enough = BYTES_PER_INODE.into_iter().find(|(bytes, _)| room <= disk_size / bytes);
        args.extend(["-i", enough.unwrap_or(most).1]);
    }
    if disk_size >= LARGE {
        args.extend(["-J", "size=64"]);
    }
    args
}
