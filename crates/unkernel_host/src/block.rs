// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host side of `kwblk` (`drivers/block/kwblk.c`): standard synchronous block devices (`/dev/wda`,
//! `/dev/wdb`, ...) for stock upstream `unkernel.wasm` builds without requiring `kwdax`.

use crate::wasi::RamSlice;
use std::io;

const MAX_DEVS: usize = 16;

const OP_READ: u32 = 0;
const OP_WRITE: u32 = 1;
const OP_FLUSH: u32 = 2;
const OP_DISCARD: u32 = 3;
const OP_WRITE_ZEROES: u32 = 4;

const F_RO: u32 = 1;
const F_FLUSH: u32 = 2;
const F_DISCARD: u32 = 4;
const F_WRITE_ZEROES: u32 = 8;

const EIO: i32 = 5;
const ENODEV: i32 = 19;
const EROFS: i32 = 30;
const EOPNOTSUPP: i32 = 95;

// `struct kwblk_req` layout: dev u32 @0, op u32 @4, sector u64 @8, bytes u64 @16,
// nr_segs u32 @24, status s32 @28, segs[] { addr u64, len u64 } @32.
const REQ_SEGS_OFFSET: usize = 32;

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

pub(crate) struct BlockHost {
    disks: Vec<Box<dyn BlockDisk>>,
}

impl BlockHost {
    pub(crate) fn new(mut disks: Vec<Box<dyn BlockDisk>>) -> Self {
        disks.truncate(MAX_DEVS);
        Self { disks }
    }

    /// `wasm_driver_block_info(dev, info_ptr) -> i32`
    pub(crate) fn driver_info(&self, ram: &RamSlice, dev: u32, info_ptr: usize) -> i32 {
        let Some(disk) = self.disks.get(dev as usize) else {
            return -ENODEV;
        };
        let mut flags = F_FLUSH | F_DISCARD | F_WRITE_ZEROES;
        if disk.read_only() {
            flags |= F_RO;
        }
        if ram.write_u64(info_ptr, disk.size()).is_none()
            || ram.write_u32(info_ptr + 8, flags).is_none()
            || ram.write_u32(info_ptr + 12, disk.block_size()).is_none()
        {
            return -EIO;
        }
        0
    }

    /// `wasm_driver_block_submit(req_ptr) -> i32` (0 = completed synchronously, <0 = -errno).
    pub(crate) fn driver_submit(&self, ram: &RamSlice, req_ptr: usize) -> i32 {
        let Some(dev) = ram.read_u32(req_ptr) else {
            return -EIO;
        };
        let Some(op) = ram.read_u32(req_ptr + 4) else {
            return -EIO;
        };
        let Some(sector) = ram.read_u64(req_ptr + 8) else {
            return -EIO;
        };
        let Some(bytes) = ram.read_u64(req_ptr + 16) else {
            return -EIO;
        };
        let Some(nr_segs) = ram.read_u32(req_ptr + 24) else {
            return -EIO;
        };

        let Some(disk) = self.disks.get(dev as usize) else {
            return -ENODEV;
        };
        if op == OP_FLUSH {
            if let Err(err) = disk.flush() {
                log::error!("kwblk flush dev={dev}: {err}");
                return -EIO;
            }
            return 0;
        }
        let Some(off) = sector.checked_mul(512) else {
            return -EIO;
        };
        let Some(end) = off.checked_add(bytes) else {
            return -EIO;
        };
        if end > disk.size() {
            return -EIO;
        }

        match op {
            OP_READ => {
                let mut cur_off = off;
                for i in 0..(nr_segs as usize) {
                    let seg_ptr = req_ptr.saturating_add(REQ_SEGS_OFFSET).saturating_add(i * 16);
                    let (Some(addr), Some(len)) =
                        (ram.read_u64(seg_ptr), ram.read_u64(seg_ptr + 8))
                    else {
                        return -EIO;
                    };
                    let (Ok(addr_u), Ok(len_u)) = (usize::try_from(addr), usize::try_from(len))
                    else {
                        return -EIO;
                    };
                    let mut tmp = vec![0u8; len_u];
                    if let Err(err) = disk.read_at(cur_off, &mut tmp) {
                        log::error!("kwblk read dev={dev} off={cur_off:#x} len={len_u}: {err}");
                        return -EIO;
                    }
                    if ram.write_bytes(addr_u, &tmp).is_none() {
                        return -EIO;
                    }
                    cur_off = cur_off.saturating_add(len);
                }
                0
            }
            OP_WRITE => {
                if disk.read_only() {
                    return -EROFS;
                }
                let mut cur_off = off;
                for i in 0..(nr_segs as usize) {
                    let seg_ptr = req_ptr.saturating_add(REQ_SEGS_OFFSET).saturating_add(i * 16);
                    let (Some(addr), Some(len)) =
                        (ram.read_u64(seg_ptr), ram.read_u64(seg_ptr + 8))
                    else {
                        return -EIO;
                    };
                    let (Ok(addr_u), Ok(len_u)) = (usize::try_from(addr), usize::try_from(len))
                    else {
                        return -EIO;
                    };
                    let Some(src) = ram.get(addr_u, len_u) else {
                        return -EIO;
                    };
                    if let Err(err) = disk.write_at(cur_off, src) {
                        log::error!("kwblk write dev={dev} off={cur_off:#x} len={len_u}: {err}");
                        return -EIO;
                    }
                    cur_off = cur_off.saturating_add(len);
                }
                0
            }
            OP_FLUSH => {
                if let Err(err) = disk.flush() {
                    log::error!("kwblk flush dev={dev}: {err}");
                    return -EIO;
                }
                0
            }
            OP_DISCARD => {
                if disk.read_only() {
                    return -EROFS;
                }
                if let Err(err) = disk.discard(off, bytes) {
                    log::error!("kwblk discard dev={dev} off={off:#x} len={bytes}: {err}");
                    return -EIO;
                }
                0
            }
            OP_WRITE_ZEROES => {
                if disk.read_only() {
                    return -EROFS;
                }
                let zeros = vec![0u8; 65536];
                let mut rem = bytes;
                let mut cur_off = off;
                while rem > 0 {
                    let chunk = (rem as usize).min(zeros.len());
                    if let Err(err) = disk.write_at(cur_off, &zeros[..chunk]) {
                        log::error!("kwblk write_zeroes dev={dev} off={cur_off:#x}: {err}");
                        return -EIO;
                    }
                    cur_off = cur_off.saturating_add(chunk as u64);
                    rem = rem.saturating_sub(chunk as u64);
                }
                0
            }
            _ => -EOPNOTSUPP,
        }
    }

    /// `wasm_driver_block_reap() -> i64` (all requests finish synchronously, so always 0).
    pub(crate) fn driver_reap(&self) -> i64 {
        0
    }
}
