// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Coverage-guided fuzz tests for `cladefs_fskit`:
//! - Sparse RLE filesystem seed decoding and superblock validation (`ext4_seed`, `fs_seed`),
//!   seeded from `ext4_seed.bin`
//! - `LisafsClient` untrusted guest wire response decoders over an in-memory mock stream
//! - `ResourceTarget::parse` URL parser and Linux->host errno mapping

use std::io::{self, Read, Write};
use std::time::Duration;

use cladefs_fskit::backing::ResourceTarget;
use cladefs_fskit::errno::linux_errno_to_host;
use cladefs_fskit::ext4_seed::{Identity, SUPERBLOCKS, parse_seed};
use cladefs_fskit::fs_seed::{crc32c, decode_seed_blocks};
use cladefs_fskit::lisafs_client::LisafsClient;
use cladefs_lisafs_guest::wire::{
    CreateCommon, Dirent64, ErrorResp, Inode, MID_CLOSE, MID_ERROR, MID_FALLOCATE, MID_FGET_XATTR,
    MID_FLIST_XATTR, MID_FREMOVE_XATTR, MID_FSET_XATTR, MID_FSTAT, MID_FSTAT_FS, MID_FSYNC,
    MID_GETDENTS64, MID_INTERNAL_SHUTDOWN, MID_INTERNAL_SYNCFS, MID_LINK_AT, MID_MKDIR_AT,
    MID_MOUNT, MID_OPEN_AT, MID_OPEN_CREATE_AT, MID_PREAD, MID_PWRITE, MID_READ_LINK_AT,
    MID_RENAME_AT, MID_SET_STAT, MID_SYMLINK_AT, MID_UNLINK_AT, MID_WALK, MID_WALK_STAT,
    MessageLimit, Mid, MountResp, SetStatReq, SetStatResp, SockHeader, StatFs, Statx, WALK_SUCCESS,
    Writer,
};
use fuzz_engine::{FuzzConfig, InputCursor};

#[global_allocator]
static ALLOCATOR: fuzz_engine::BoundedAlloc = fuzz_engine::BoundedAlloc;

const EXT4_SEED: &[u8] = include_bytes!("../src/ext4_seed.bin");

/// ext4's checksum of the superblock `sb`: CRC32C with no last inversion.
fn superblock_checksum(sb: &[u8]) -> [u8; 4] {
    (!crc32c(&sb[..0x3fc])).to_le_bytes()
}

#[test]
fn fuzz_ext4_seed_parser() {
    // The least that parses: two superblocks alone.
    let mut sb = [0u8; 1024];
    sb[0x38..0x3a].copy_from_slice(&0xef53_u16.to_le_bytes());
    sb[0x60..0x64].copy_from_slice(&0x2000_u32.to_le_bytes());
    let checksum = superblock_checksum(&sb);
    sb[0x3fc..].copy_from_slice(&checksum);
    let mut crafted = Vec::new();
    for (block, at) in SUPERBLOCKS {
        crafted.extend_from_slice(&block.to_le_bytes());
        crafted.extend_from_slice(&u16::try_from(at).unwrap().to_le_bytes());
        crafted.extend_from_slice(&1024u16.to_le_bytes());
        crafted.extend_from_slice(&sb);
    }
    let identity = Identity { uuid: *b"0123456789abcdef", hash_seed: *b"fedcba9876543210" };
    assert!(parse_seed(EXT4_SEED, identity).is_ok());
    assert!(parse_seed(&crafted, identity).is_ok());

    let cfg = FuzzConfig::new("cladefs_fskit::ext4_seed")
        .max_len(14 * 1024)
        .max_duration(Duration::from_secs(2))
        .seed_bytes(EXT4_SEED.to_vec())
        .seed_bytes(crafted)
        .dictionary(vec![0xef53_u16.to_le_bytes().to_vec(), 0x2000_u32.to_le_bytes().to_vec()]);

    let stats = fuzz_engine::run(cfg, |input| {
        if let Ok(blocks) = parse_seed(input, identity) {
            for (block, at) in SUPERBLOCKS {
                let sb = &blocks[&block][at..at + 1024];
                assert_eq!(sb[0x68..0x78], identity.uuid);
                assert_eq!(sb[0xec..0xfc], identity.hash_seed);
                assert_eq!(sb[0x3fc..], superblock_checksum(sb));
            }
        }
        // The decoder alone, at a block size the seed doesn't use, so that its bounds are fuzzed
        // apart from the superblocks' checks after it.
        let _ = decode_seed_blocks::<512>("small", input);
    });

    assert!(stats.executions > 0);
}

struct MockReplyStream<'a> {
    reply: &'a [u8],
    pos: usize,
}

impl<'a> MockReplyStream<'a> {
    fn new(reply: &'a [u8]) -> Self {
        Self { reply, pos: 0 }
    }
}

impl Read for MockReplyStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let avail = self.reply.len().saturating_sub(self.pos);
        if avail == 0 {
            return Ok(0);
        }
        let n = buf.len().min(avail);
        buf[..n].copy_from_slice(&self.reply[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl Write for MockReplyStream<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn framed_reply_seed(op_idx: u8, mid: Mid, body: &[u8]) -> Vec<u8> {
    let mut out = vec![op_idx, 1];
    out.extend_from_slice(&SockHeader { payload_len: body.len() as u32, mid }.encode());
    out.extend_from_slice(body);
    out
}

#[test]
fn fuzz_lisafs_client_responses() {
    let mut seeds = Vec::new();

    // MountResp seed
    let mut w = Writer::with_capacity(256);
    MountResp {
        root: Inode { control_fd: 1, stat: Statx::default() },
        max_message_size: MessageLimit::new(65536).expect("64 KiB limit"),
        supported_ms: vec![MID_MOUNT, MID_FSTAT, MID_WALK],
    }
    .encode(&mut w)
    .unwrap();
    seeds.push(framed_reply_seed(0, MID_MOUNT, w.as_slice()));

    // ErrorResp seed
    let mut w = Writer::with_capacity(16);
    ErrorResp { errno: 2 }.encode(&mut w);
    seeds.push(framed_reply_seed(1, MID_ERROR, w.as_slice()));

    // Statx seed
    let mut w = Writer::with_capacity(160);
    Statx::default().encode(&mut w);
    seeds.push(framed_reply_seed(1, MID_FSTAT, w.as_slice()));

    // SetStatResp seed
    let mut w = Writer::with_capacity(16);
    SetStatResp { failure_mask: 0, failure_errno: 0 }.encode(&mut w);
    seeds.push(framed_reply_seed(2, MID_SET_STAT, w.as_slice()));

    // Walk seed
    let mut w = Writer::with_capacity(256);
    w.u8(WALK_SUCCESS);
    w.u16(1);
    Inode { control_fd: 2, stat: Statx::default() }.encode(&mut w);
    seeds.push(framed_reply_seed(3, MID_WALK, w.as_slice()));

    // Getdents64 seed
    let mut w = Writer::with_capacity(128);
    w.u16(1);
    Dirent64 { ino: 10, dev_minor: 0, dev_major: 0, off: 1, d_type: 8, name: b"file.txt".to_vec() }
        .encode(&mut w)
        .unwrap();
    seeds.push(framed_reply_seed(14, MID_GETDENTS64, w.as_slice()));

    // StatFs seed
    let mut w = Writer::with_capacity(64);
    StatFs {
        fs_type: 0xef53,
        block_size: 4096,
        blocks: 1000,
        blocks_free: 500,
        blocks_available: 500,
        files: 100,
        files_free: 90,
        name_length: 255,
    }
    .encode(&mut w);
    seeds.push(framed_reply_seed(11, MID_FSTAT_FS, w.as_slice()));

    let cfg = FuzzConfig::new("cladefs_fskit::lisafs_client")
        .max_len(8192)
        .max_duration(Duration::from_secs(2))
        .seeds(seeds);

    let stats = fuzz_engine::run(cfg, |input| {
        let mut c = InputCursor::new(input);
        let op = c.u8() % 22;
        let auto_frame = c.bool();
        let rest = c.take_rest();

        let expected_mid = match op {
            0 => MID_MOUNT,
            1 => MID_FSTAT,
            2 => MID_SET_STAT,
            3 => MID_WALK,
            4 => MID_WALK_STAT,
            5 => MID_OPEN_AT,
            6 => MID_OPEN_CREATE_AT,
            7 => MID_CLOSE,
            8 => MID_FSYNC,
            9 => MID_PREAD,
            10 => MID_PWRITE,
            11 => MID_FSTAT_FS,
            12 => MID_MKDIR_AT,
            13 => MID_SYMLINK_AT,
            14 => MID_GETDENTS64,
            15 => MID_LINK_AT,
            16 => MID_FALLOCATE,
            17 => MID_READ_LINK_AT,
            18 => MID_UNLINK_AT,
            19 => MID_RENAME_AT,
            20 => MID_FGET_XATTR,
            _ => MID_FLIST_XATTR,
        };

        let framed;
        let wire_bytes = if auto_frame {
            framed = {
                let mut v = Vec::with_capacity(8 + rest.len());
                v.extend_from_slice(
                    &SockHeader { payload_len: rest.len() as u32, mid: expected_mid }.encode(),
                );
                v.extend_from_slice(rest);
                v
            };
            framed.as_slice()
        } else {
            rest
        };

        let mut client = LisafsClient::new(MockReplyStream::new(wire_bytes));
        let common = CreateCommon { dir_fd: 1, uid: 0, gid: 0, mode: 0o644 };
        match op {
            0 => {
                let _ = client.mount();
            }
            1 => {
                let _ = client.fstat(1);
            }
            2 => {
                let _ = client.set_stat(&SetStatReq {
                    fd: 1,
                    mask: 0,
                    mode: 0o644,
                    uid: 0,
                    gid: 0,
                    size: 0,
                    atime_sec: 0,
                    atime_nsec: 0,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                });
            }
            3 => {
                let _ = client.walk(1, &[b"a", b"b"]);
            }
            4 => {
                let _ = client.walk_stat(1, &[b"a", b"b"]);
            }
            5 => {
                let _ = client.open_at(1, 0);
            }
            6 => {
                let _ = client.open_create_at(common, 0, b"newfile");
            }
            7 => {
                let _ = client.close(&[1, 2]);
            }
            8 => {
                let _ = client.fsync(&[1]);
            }
            9 => {
                let mut dst = [0u8; 256];
                let _ = client.pread(1, 0, &mut dst);
            }
            10 => {
                let _ = client.pwrite(1, 0, b"payload");
            }
            11 => {
                let _ = client.fstat_fs(1);
            }
            12 => {
                let _ = client.mkdir_at(common, b"subdir");
            }
            13 => {
                let _ = client.symlink_at(1, 0, 0, b"sym", b"target");
            }
            14 => {
                let _ = client.getdents64(1, 4096);
            }
            15 => {
                let _ = client.link_at(1, 2, b"hard");
            }
            16 => {
                let _ = client.fallocate(1, 0, 0, 4096);
            }
            17 => {
                let _ = client.read_link_at(1);
            }
            18 => {
                let _ = client.unlink_at(1, b"old", 0);
            }
            19 => {
                let _ = client.rename_at(1, b"a", 1, b"b", 0);
            }
            20 => {
                let _ = client.fget_xattr(1, b"user.k", 128);
                let _ = client.fset_xattr(1, b"user.k", b"v", 0);
                let _ = client.fremove_xattr(1, b"user.k");
            }
            _ => {
                let _ = client.flist_xattr(1, 4096);
                let _ = client.internal_syncfs();
                let _ = client.internal_shutdown();
            }
        }
        // Also touch MID_FSET_XATTR/MID_FREMOVE_XATTR/MID_INTERNAL_* constants for completeness.
        let _ = (MID_FSET_XATTR, MID_FREMOVE_XATTR, MID_INTERNAL_SYNCFS, MID_INTERNAL_SHUTDOWN);
    });

    assert!(stats.executions > 0);
}

#[test]
fn fuzz_resource_target_urls_and_errno() {
    let cfg = FuzzConfig::new("cladefs_fskit::urls_errno")
        .max_len(1024)
        .max_duration(Duration::from_secs(2))
        .seed_bytes(b"cladefs://dir/var/lib/cladefs/cell1".to_vec())
        .seed_bytes(b"cladefs://version/0/1234/42?config=/tmp/cfg&bucket=s3://b".to_vec())
        .seed_bytes(b"cladefs://version/0/dec:309055293751347/42?grpc=/tmp/c.sock".to_vec())
        .seed_bytes(b"cladefs://cell/1/1234?grpc=/tmp/c.sock".to_vec())
        .seed_bytes(b"file:///tmp/my%20disk.ext4".to_vec())
        .dictionary(vec![
            b"cladefs://".to_vec(),
            b"file://".to_vec(),
            b"version/".to_vec(),
            b"cell/".to_vec(),
            b"dir/".to_vec(),
            b"dec:".to_vec(),
            b"?config=".to_vec(),
            b"&grpc=".to_vec(),
            b"&bucket=".to_vec(),
        ]);

    let stats = fuzz_engine::run(cfg, |input| {
        if let Ok(s) = std::str::from_utf8(input) {
            let _ = ResourceTarget::parse(s);
        }
        let mut c = InputCursor::new(input);
        let _ = linux_errno_to_host(c.u32() as i32);
    });

    assert!(stats.executions > 0);
}
