// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host block device trait exposed to `unkernel` guests as `/dev/wda`, `/dev/wdb`, ...

#![deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]

use std::io::{self, IoSlice, IoSliceMut};
use std::ops::Range;

const EINVAL: i32 = 22;

/// Host block device exposed to the `unkernel` guest as `/dev/wda`, `/dev/wdb`, ...
pub trait BlockDisk: Send + Sync {
    /// Total disk capacity in bytes (multiple of 512).
    fn size(&self) -> u64;

    /// Logical block size in bytes (default: 512 so 1K/2K/4K filesystems all mount).
    fn block_size(&self) -> u32 {
        512
    }

    /// Whether the disk is read-only.
    fn read_only(&self) -> bool {
        false
    }

    /// Reads `buf.len()` bytes starting at byte offset `offset`.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;

    /// Writes `data` starting at byte offset `offset`.
    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()>;

    /// Reads into multiple disjoint scatter-gather buffers starting at `offset`.
    /// Default implementation loops over [`Self::read_at`]; file-backed disks override with
    /// `preadv` to collapse multi-page guest requests into a single syscall.
    fn read_vectored_at(&self, offset: u64, bufs: &mut [IoSliceMut<'_>]) -> io::Result<()> {
        let mut cur = offset;
        for b in bufs {
            if !b.is_empty() {
                self.read_at(cur, b)?;
                cur = cur
                    .checked_add(b.len() as u64)
                    .ok_or_else(|| io::Error::from_raw_os_error(EINVAL))?;
            }
        }
        Ok(())
    }

    /// Writes from multiple scatter-gather buffers starting at `offset`.
    /// Default implementation loops over [`Self::write_at`]; file-backed disks override with
    /// `pwritev`.
    fn write_vectored_at(&self, offset: u64, bufs: &[IoSlice<'_>]) -> io::Result<()> {
        let mut cur = offset;
        for b in bufs {
            if !b.is_empty() {
                self.write_at(cur, b)?;
                cur = cur
                    .checked_add(b.len() as u64)
                    .ok_or_else(|| io::Error::from_raw_os_error(EINVAL))?;
            }
        }
        Ok(())
    }

    /// Flushes durable writes to storage.
    fn flush(&self) -> io::Result<()> {
        Ok(())
    }

    /// Makes the `len` bytes at `offset` zeros, all of them, or none if they aren't all the disk's.
    fn write_zeroes(&self, offset: u64, len: u64) -> io::Result<()> {
        write_zeros_with(range_within(self.size(), offset, len)?, |at, zeros| {
            self.write_at(at, zeros)
        })
    }

    /// Optional discard/TRIM support.
    fn discard(&self, _offset: u64, _len: u64) -> io::Result<()> {
        Ok(())
    }
}

/// The `len` bytes at `offset` of a disk of `size` bytes, which must hold them all.
pub fn range_within(size: u64, offset: u64, len: u64) -> io::Result<Range<u64>> {
    match offset.checked_add(len) {
        Some(end) if end <= size => Ok(offset..end),
        _ => Err(io::Error::from_raw_os_error(EINVAL)),
    }
}

/// Writes zeros over `range` through `write`, a piece at a time.
pub fn write_zeros_with(
    range: Range<u64>,
    mut write: impl FnMut(u64, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    static ZEROS: [u8; 64 << 10] = [0; 64 << 10];

    for at in range.clone().step_by(ZEROS.len()) {
        let left = usize::try_from(range.end.saturating_sub(at)).ok();
        write(at, left.and_then(|left| ZEROS.get(..left)).unwrap_or(&ZEROS))?;
    }
    Ok(())
}
