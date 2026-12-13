// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host block device trait exposed to `unkernel` guests as `/dev/wda`, `/dev/wdb`, ...

use std::io;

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

    /// Flushes durable writes to storage.
    fn flush(&self) -> io::Result<()> {
        Ok(())
    }

    /// Optional discard/TRIM support.
    fn discard(&self, _offset: u64, _len: u64) -> io::Result<()> {
        Ok(())
    }
}
