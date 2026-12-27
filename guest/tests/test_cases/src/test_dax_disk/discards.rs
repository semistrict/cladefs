// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A trim of a fragmented disk, as a filesystem sends it: every other page discarded, one by one,
//! with no flush. They are more than the daemon holds uncommitted, which refuses one more with
//! `EAGAIN` (board 19785): the driver commits them and asks again, so that none fails.

use super::sparse::{PAGE, Page, check_page, finish, flushes, open};
use nix::libc;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;

/// `BLKDISCARD`: `_IO(0x12, 119)`.
// As the C library types requests: musl's an int, glibc's an unsigned long.
const BLKDISCARD: libc::Ioctl = 0x1277;

/// The most the daemon holds, its `MAX_DISK_PENDING_DISCARDS`.
const HELD: u64 = 64 << 10;

/// Past what the daemon holds, and on: it refuses one, that of index [`HELD`]. Not many more, as
/// each is a request of its own, two milliseconds or more.
const DISCARDS: u64 = HELD + 1000;

pub(super) fn exercise(device: &str, window: u64, role: &str) {
    let (disk, writing) = open(device, role);
    let unit: u64 = std::fs::read_to_string("/sys/block/vext0/queue/discard_granularity")
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(2 * DISCARDS * unit <= window, "{DISCARDS} discards of {unit} bytes in {window}");
    // Looked at, some of the discarded units, over all of them, and the one after each, kept: the
    // one refused among them, which only the driver's asking again discards, and its neighbours.
    let refused = HELD - 1..=HELD + 1;
    let marked: std::collections::BTreeSet<u64> =
        (0..DISCARDS).step_by(997).chain(refused).chain([DISCARDS - 1]).collect();
    let kept = |i: u64| (2 * i + 1) * unit;
    if writing {
        // Data in every unit: a discard of nothing is done at once, and none of those held.
        const CHUNK: usize = 256;
        let pages = Box::new([const { Page([0x5a; PAGE]) }; CHUNK]);
        // SAFETY: pages of plain bytes, one after another, alive for as long as `pages`.
        let data = unsafe { std::slice::from_raw_parts(pages.as_ptr().cast::<u8>(), CHUNK * PAGE) };
        for at in (0..2 * DISCARDS * unit).step_by(data.len()) {
            disk.write_all_at(data, at).unwrap();
        }
        disk.sync_all().unwrap();
        // Written, and not flushed: the driver commits it with the discards.
        for &i in &marked {
            disk.write_all_at(&Page([0xc3; PAGE]).0, kept(i)).unwrap();
        }
        let (before, _) = flushes();
        for i in 0..DISCARDS {
            let range = [2 * i * unit, unit];
            // SAFETY: BLKDISCARD of a range of two u64s, alive for the call.
            let ret = unsafe { libc::ioctl(disk.as_raw_fd(), BLKDISCARD, range.as_ptr()) };
            assert_eq!(ret, 0, "discard {i}: {}", std::io::Error::last_os_error());
        }
        let commits = flushes().0 - before;
        assert_eq!(commits, 1, "the driver's commits of {DISCARDS} discards");
        disk.sync_all().unwrap();
    }
    for &i in &marked {
        check_page(&disk, 2 * i * unit, 0);
        check_page(&disk, kept(i), 0xc3);
    }
    finish(writing);
}
