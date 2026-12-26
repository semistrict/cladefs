// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! How the ext4 of a DAX disk is laid out: the one place that says it, for the importer, which
//! makes tenants' disks, and for the tests' guests, which make their own.

/// The least disk whose journal mke2fs would make 64 MiB or more. A smaller one's is smaller.
const LARGE: u64 = 2 << 30;

/// What `mke2fs` is given to make the ext4 of a disk of `disk_size` bytes, beside its device and
/// what to populate it with.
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
/// - Nothing is left for the mounted filesystem to zero (`lazy_*_init=0`). The new disk isn't
///   discarded (`nodiscard`): it reads zeros as it is.
pub fn mke2fs_args(disk_size: u64) -> Vec<&'static str> {
    let mut args = vec!["-t", "ext4", "-b", "4096", "-O", "^inline_data", "-G", "16384", "-E"];
    args.push("lazy_itable_init=0,lazy_journal_init=0,nodiscard,packed_meta_blocks=1");
    if disk_size >= LARGE {
        args.extend(["-J", "size=64"]);
    }
    args
}
