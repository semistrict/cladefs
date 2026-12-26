// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host block device trait exposed to `unkernel` guests as `/dev/wda`, `/dev/wdb`, ...

#![deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]

use std::io::{self, IoSlice, IoSliceMut};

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

    /// Makes the `len` bytes at `offset` zeros, all of them.
    fn write_zeroes(&self, offset: u64, len: u64) -> io::Result<()> {
        write_zeros_with(offset, len, |at, zeros| self.write_at(at, zeros))
    }

    /// Optional discard/TRIM support.
    fn discard(&self, _offset: u64, _len: u64) -> io::Result<()> {
        Ok(())
    }
}

/// Writes `len` zeros at `offset` through `write`, a piece at a time.
pub fn write_zeros_with(
    offset: u64,
    len: u64,
    mut write: impl FnMut(u64, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    static ZEROS: [u8; 64 << 10] = [0; 64 << 10];

    let end = offset.checked_add(len).ok_or_else(|| io::Error::from_raw_os_error(EINVAL))?;
    let mut at = offset;
    while at < end {
        let piece = ZEROS.len().min(usize::try_from(end - at).unwrap_or(usize::MAX));
        write(at, &ZEROS[..piece])?;
        at += piece as u64;
    }
    Ok(())
}
