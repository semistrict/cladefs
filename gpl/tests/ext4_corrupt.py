#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0 OR BSD-3-Clause
# Copyright 2026 The cladefs Authors. All rights reserved.
"""Corrupts an ext4 image, for fused_ext4_fuzz_test.sh.

    ext4_corrupt.py IMAGE KIND       one corruption, checksums right, that a named check must refuse
    ext4_corrupt.py IMAGE CASE       a random one: checksums right if CASE (a number) is odd

A corruption with its checksum made right again gets past crc32c to the checks of what the
structure says, and to the code that trusts them.
"""

import os
import random
import struct
import sys

SB_AT = 1024
SB_LEN = 1024
INCOMPAT_64BIT = 0x80
INCOMPAT_CSUM_SEED = 0x2000
RO_COMPAT_METADATA_CSUM = 0x400
BG_INODE_UNINIT = 0x1
BG_BLOCK_UNINIT = 0x2
INODE_EXTENTS = 0x80000
INODE_INDEX = 0x1000
EXTENT_MAGIC = 0xF30A
JOURNAL_INO = 8
JOURNAL_MAGIC = 0xC03B3998

CRC32C_TABLE = []
for i in range(256):
    c = i
    for _ in range(8):
        c = (c >> 1) ^ 0x82F63B78 if c & 1 else c >> 1
    CRC32C_TABLE.append(c)


def crc32c(crc, data):
    """As the kernel's: neither end inverted here."""
    for b in data:
        crc = CRC32C_TABLE[(crc ^ b) & 0xFF] ^ (crc >> 8)
    return crc


def u16(buf, at):
    return struct.unpack_from("<H", buf, at)[0]


def u32(buf, at):
    return struct.unpack_from("<I", buf, at)[0]


def zeroed(buf, *fields):
    out = bytearray(buf)
    for at, size in fields:
        out[at : at + size] = bytes(size)
    return bytes(out)


class Ext4:
    """The image's metadata: found, its checksums checked, and written back with them right."""

    def __init__(self, f):
        self.f = f
        self.sb = bytearray(self.read(SB_AT, SB_LEN))
        if u16(self.sb, 0x38) != 0xEF53:
            raise SystemExit("not an ext4 image")
        if not u32(self.sb, 0x64) & RO_COMPAT_METADATA_CSUM:
            raise SystemExit("an ext4 without metadata_csum")
        if not u32(self.sb, 0x60) & INCOMPAT_64BIT:
            raise SystemExit("an ext4 without 64bit")
        self.block = 1024 << u32(self.sb, 0x18)
        self.blocks = u32(self.sb, 0x04) | u32(self.sb, 0x150) << 32
        self.per_group = u32(self.sb, 0x20)
        self.inodes_per_group = u32(self.sb, 0x28)
        self.inode_size = u16(self.sb, 0x58)
        self.desc_size = u16(self.sb, 0xFE)
        self.groups = -(-(self.blocks - u32(self.sb, 0x14)) // self.per_group)
        if u32(self.sb, 0x60) & INCOMPAT_CSUM_SEED:
            self.seed = u32(self.sb, 0x270)
        else:
            self.seed = crc32c(0xFFFFFFFF, self.sb[0x68:0x78])
        self.check("superblock", u32(self.sb, 0x3FC), self.superblock_csum(self.sb))

    @staticmethod
    def check(what, stored, computed):
        if stored != computed:
            raise SystemExit(f"{what}: checksum {stored:#x}, computed {computed:#x}")

    def read(self, at, size):
        self.f.seek(at)
        buf = self.f.read(size)
        if len(buf) != size:
            raise SystemExit(f"short read at {at:#x}")
        return buf

    def write(self, at, buf):
        self.f.seek(at)
        self.f.write(buf)

    # The superblock

    @staticmethod
    def superblock_csum(sb):
        return crc32c(0xFFFFFFFF, sb[:0x3FC])

    def write_superblock(self, sb):
        struct.pack_into("<I", sb, 0x3FC, self.superblock_csum(sb))
        self.write(SB_AT, sb)

    # Group descriptors, and the bitmaps whose checksums they hold

    def desc_at(self, group):
        return (SB_AT // self.block + 1) * self.block + group * self.desc_size

    def desc_csum(self, group, desc):
        csum = crc32c(self.seed, struct.pack("<I", group))
        return crc32c(csum, zeroed(desc, (0x1E, 2))) & 0xFFFF

    def desc(self, group):
        desc = bytearray(self.read(self.desc_at(group), self.desc_size))
        self.check(f"descriptor {group}", u16(desc, 0x1E), self.desc_csum(group, desc))
        return desc

    def write_desc(self, group, desc):
        struct.pack_into("<H", desc, 0x1E, self.desc_csum(group, desc))
        self.write(self.desc_at(group), desc)

    def bitmap(self, group, inodes):
        """A group's block or inode bitmap: where it is, and its bytes. None if it isn't written."""
        desc = self.desc(group)
        if u16(desc, 0x12) & (BG_INODE_UNINIT if inodes else BG_BLOCK_UNINIT):
            return None
        lo, hi = (0x04, 0x24) if inodes else (0x00, 0x20)
        at = (u32(desc, lo) | u32(desc, hi) << 32) * self.block
        size = (self.inodes_per_group if inodes else self.per_group) // 8
        buf = bytearray(self.read(at, size))
        lo, hi = (0x1A, 0x3A) if inodes else (0x18, 0x38)
        self.check(f"bitmap of {group}", u16(desc, lo) | u16(desc, hi) << 16, crc32c(self.seed, buf))
        return at, buf

    def write_bitmap(self, group, inodes, at, buf):
        self.write(at, buf)
        desc = self.desc(group)
        csum = crc32c(self.seed, buf)
        lo, hi = (0x1A, 0x3A) if inodes else (0x18, 0x38)
        struct.pack_into("<H", desc, lo, csum & 0xFFFF)
        struct.pack_into("<H", desc, hi, csum >> 16)
        self.write_desc(group, desc)

    # Inodes, and the blocks whose checksums start from an inode's

    def inode_at(self, ino):
        group, index = divmod(ino - 1, self.inodes_per_group)
        desc = self.desc(group)
        table = u32(desc, 0x08) | u32(desc, 0x28) << 32
        return table * self.block + index * self.inode_size

    def inode_seed(self, ino, inode):
        return crc32c(crc32c(self.seed, struct.pack("<I", ino)), inode[0x64:0x68])

    def inode_csum(self, ino, inode):
        return crc32c(self.inode_seed(ino, inode), zeroed(inode, (0x7C, 2), (0x82, 2)))

    def inode(self, ino):
        inode = bytearray(self.read(self.inode_at(ino), self.inode_size))
        stored = u16(inode, 0x7C) | u16(inode, 0x82) << 16
        self.check(f"inode {ino}", stored, self.inode_csum(ino, inode))
        return inode

    def write_inode(self, ino, inode):
        csum = self.inode_csum(ino, inode)
        struct.pack_into("<H", inode, 0x7C, csum & 0xFFFF)
        struct.pack_into("<H", inode, 0x82, csum >> 16)
        self.write(self.inode_at(ino), inode)

    def own_inodes(self):
        """The names of the inodes ext4 keeps to itself: its journal's, its list of orphans'."""
        return {f"inode {ino}" for ino in (JOURNAL_INO, u32(self.sb, 0x280))}

    def inodes(self):
        """Every inode in use that holds extents: the root, the journal and the files made."""
        for group in range(self.groups):
            found = self.bitmap(group, True)
            if found is None:
                continue
            for index in range(self.inodes_per_group):
                ino = group * self.inodes_per_group + index + 1
                if not found[1][index // 8] >> (index % 8) & 1:
                    continue
                if ino < 11 and ino not in (2, JOURNAL_INO):
                    continue
                inode = self.inode(ino)
                if u16(inode, 0x1A) and u32(inode, 0x20) & INODE_EXTENTS:
                    yield ino, inode

    def extent_blocks(self, inode):
        """The blocks of extents right under an inode's root."""
        root = inode[0x28 : 0x28 + 60]
        if u16(root, 6) == 0:
            return []
        return [u32(root, 12 * (n + 1) + 4) | u16(root, 12 * (n + 1) + 8) << 32
                for n in range(u16(root, 2))]

    def data_blocks(self, inode):
        """The first block of each extent an inode holds itself."""
        root = inode[0x28 : 0x28 + 60]
        if u16(root, 6) != 0:
            return []
        return [u32(root, 12 * (n + 1) + 8) | u16(root, 12 * (n + 1) + 6) << 32
                for n in range(u16(root, 2))]

    def structures(self):
        """(kind, name, bytes, ranges of live fields, write back) of each structure."""
        yield ("superblock", "superblock", bytearray(self.sb),
               [(0x00, 0x38), (0x3A, 0x68), (0xC8, 0x100), (0x150, 0x175), (0x178, 0x180)],
               self.write_superblock)
        for group in range(self.groups):
            yield ("descriptor", f"descriptor {group}", self.desc(group),
                   [(0x00, 0x14), (0x1C, 0x1E), (0x20, 0x34)],
                   lambda buf, group=group: self.write_desc(group, buf))
            for inodes, kind in ((False, "block bitmap"), (True, "inode bitmap")):
                found = self.bitmap(group, inodes)
                if found is not None:
                    at, buf = found
                    yield (kind, f"{kind} {group}", buf, [(0, min(len(buf), 512))],
                           lambda buf, group=group, inodes=inodes, at=at:
                           self.write_bitmap(group, inodes, at, buf))
        for ino, inode in self.inodes():
            entries = u16(inode, 0x28 + 2)
            yield ("inode", f"inode {ino}", bytearray(inode),
                   [(0x00, 0x24), (0x28, 0x28 + 12 * (entries + 1)), (0x68, 0x7C), (0x80, 0x82)],
                   lambda buf, ino=ino: self.write_inode(ino, buf))
            yield from self.blocks_of(ino, inode)

    def blocks_of(self, ino, inode):
        """The metadata an inode's own blocks hold."""
        seed = self.inode_seed(ino, inode)
        for number in self.extent_blocks(inode):
            at = number * self.block
            buf = bytearray(self.read(at, self.block))
            tail = 12 + 12 * u16(buf, 4)
            self.check(f"extents of {ino}", u32(buf, tail), crc32c(seed, buf[:tail]))

            def write_extents(buf, at=at, tail=tail):
                struct.pack_into("<I", buf, tail, crc32c(seed, buf[:tail]))
                self.write(at, buf)

            yield ("extents", f"extents of {ino}", buf, [(0, 12 * (u16(buf, 2) + 1))], write_extents)
        if ino == JOURNAL_INO:
            at = self.data_blocks(inode)[0] * self.block
            buf = bytearray(self.read(at, 1024))
            if struct.unpack_from(">I", buf)[0] != JOURNAL_MAGIC:
                raise SystemExit("no journal superblock")

            def write_journal(buf):
                csum = crc32c(0xFFFFFFFF, zeroed(buf, (0xFC, 4)))
                struct.pack_into(">I", buf, 0xFC, csum)
                self.write(at, buf)

            yield ("journal", "journal superblock", buf, [(0x04, 0x30), (0x50, 0x54)], write_journal)
        if u16(inode, 0) & 0xF000 != 0x4000:
            return
        for nth, number in enumerate(self.data_blocks(inode)):
            at = number * self.block
            buf = bytearray(self.read(at, self.block))
            if nth == 0 and u32(inode, 0x20) & INODE_INDEX:
                # The root of the names' hash tree: 24 bytes of `.` and `..`, 8 of its own, then
                # its limit, its count and the entries, and a checksum after the last there is
                # room for.
                def tail_and_csum(buf):
                    """Where the checksum goes, by the limit and the count the block now has, and
                    what it is. None if they leave no room for it: then none can be right."""
                    tail, end = (0x20 + 8 * u16(buf, field) for field in (0x20, 0x22))
                    if max(tail, end) > self.block - 8:
                        return None
                    crc = crc32c(crc32c(seed, buf[:end]), buf[tail : tail + 4])
                    return tail + 4, crc32c(crc, bytes(4))

                def write_names(buf, at=at):
                    if found := tail_and_csum(buf):
                        struct.pack_into("<I", buf, *found)
                    self.write(at, buf)

                found = tail_and_csum(buf)
                if found is None:
                    raise SystemExit(f"hash tree of {ino}: no room for its checksum")
                self.check(f"hash tree of {ino}", u32(buf, found[0]), found[1])
                live = [(0x18, 0x20 + 8 * u16(buf, 0x22))]
                yield "hash tree", f"hash tree of {ino}", buf, live, write_names
            elif buf[-5] == 0xDE:
                tail = self.block - 12
                self.check(f"names of {ino}", u32(buf, tail + 8), crc32c(seed, buf[:tail]))

                def write_dir(buf, at=at, tail=tail):
                    struct.pack_into("<I", buf, tail + 8, crc32c(seed, buf[:tail]))
                    self.write(at, buf)

                yield "names", f"names of {ino}", buf, [(0, 256)], write_dir


def corrupt_named(fs, kind):
    """A corruption one check must refuse, in every structure of its kind, so that the walk of the
    whole tree, or the first allocation, meets it."""

    def inode_tables_outside(buf):
        struct.pack_into("<II", buf, 0x08, (fs.blocks + 1000) & 0xFFFFFFFF, 0)
        struct.pack_into("<I", buf, 0x28, (fs.blocks + 1000) >> 32)

    def free_blocks_fewer(buf):
        # The bitmap, or what the kernel makes of a group never used, has them free.
        if u16(buf, 0x0C) < 8:
            return False
        struct.pack_into("<H", buf, 0x0C, u16(buf, 0x0C) - 8)
        return True

    def regular_only(change):
        def on_inode(buf):
            if u16(buf, 0) & 0xF000 != 0x8000 or u16(buf, 0x28 + 2) == 0:
                return False
            change(buf)
            return True

        return on_inode

    def on_the_superblock(buf):
        if u16(buf, 0x28 + 6) == 0:
            struct.pack_into("<HI", buf, 0x28 + 12 + 6, 0, 0)

    def too_deep(buf):
        # One entry of an index, whose block is the disk's, as that is checked before the depth: the
        # first entry, or what the first extent becomes, its block the extent's first. Of all the
        # files so changed, the kernel names the one it meets first alone.
        if u16(buf, 0x28 + 6) == 0:
            start = u32(buf, 0x28 + 12 + 8)
            struct.pack_into("<IHH", buf, 0x28 + 12 + 4, start, 0, 0)
        struct.pack_into("<H", buf, 0x28 + 2, 1)
        struct.pack_into("<H", buf, 0x28 + 6, 33)

    changes = {
        "superblock_inodes_per_group": ("superblock", lambda b: struct.pack_into("<I", b, 0x28, 0)),
        "descriptor_inode_table": ("descriptor", inode_tables_outside),
        "descriptor_free_blocks": ("descriptor", free_blocks_fewer),
        "inode_extent_depth": ("inode", regular_only(too_deep)),
        "inode_extent_on_superblock": ("inode", regular_only(on_the_superblock)),
        "extents_entries": ("extents", lambda b: struct.pack_into("<H", b, 2, u16(b, 4) + 1)),
        "names_rec_len": ("names", lambda b: struct.pack_into("<H", b, 4, 3)),
        "hash_tree_limit": ("hash tree", lambda b: struct.pack_into("<H", b, 0x20, u16(b, 0x20) - 1)),
    }
    target, change = changes[kind]
    found = 0
    for kind_of, name, buf, _, write_back in list(fs.structures()):
        # A mount needs its own files' inodes: without them it is refused before the check meant.
        if kind_of == target and name not in fs.own_inodes() and change(buf) is not False:
            write_back(buf)
            found += 1
    if found == 0:
        raise SystemExit(f"no {target} to corrupt")


def corrupt_checksummed(fs, rng, case):
    """One to four live words of a structure changed, and its checksum made right."""
    by_kind = {}
    for item in fs.structures():
        by_kind.setdefault(item[0], []).append(item)
    missing = {"superblock", "descriptor", "block bitmap", "inode bitmap", "inode", "extents",
               "journal", "names", "hash tree"} - by_kind.keys()
    if missing:
        raise SystemExit(f"the image holds no {', '.join(sorted(missing))}")
    kinds = sorted(by_kind)
    kind = kinds[(case // 2) % len(kinds)]
    _, name, buf, live, write_back = rng.choice(by_kind[kind])
    before = bytes(buf)
    halves = [at for lo, hi in live for at in range(lo, hi - 1, 2)]
    for at in rng.sample(halves, min(len(halves), rng.randint(1, 4))):
        was = bytes(buf[at : at + 2])
        if rng.random() < 0.6:
            struct.pack_into("<H", buf, at, rng.choice([0, 1, 2, 0x7FFF, 0x8000, 0xFFFF]))
        if bytes(buf[at : at + 2]) == was:
            buf[at + rng.randrange(2)] ^= 1 << rng.randrange(8)
    if bytes(buf) == before:
        raise SystemExit(f"{name}: nothing changed")
    write_back(buf)


def corrupt_raw(fs, rng, case):
    """Bytes changed wherever ext4 keeps its metadata, checksums left wrong."""
    descs = [fs.desc(group) for group in range(fs.groups)]
    hot = [0, fs.block]
    for desc in descs:
        hot += [(u32(desc, lo) | u32(desc, hi) << 32) * fs.block
                for lo, hi in ((0x00, 0x20), (0x04, 0x24), (0x08, 0x28))]
    for ino in (2, JOURNAL_INO):
        first = fs.data_blocks(fs.inode(ino))[0] * fs.block
        hot += [first, first + fs.block]
    hot = sorted(set(hot))
    at = rng.choice(hot)
    mode = (case // 2) % 4
    if mode == 0:
        buf = bytearray(fs.read(at, 4096))
        for _ in range(rng.randint(1, 24)):
            buf[rng.randrange(len(buf))] ^= 1 << rng.randrange(8)
        fs.write(at, buf)
    elif mode == 1:
        fs.write(at, bytes([0xFF] * 4096) if case & 8 else rng.randbytes(4096))
    elif mode == 2:
        for _ in range(16):
            fs.write(rng.choice(hot) + rng.randrange(4096), rng.randbytes(rng.randint(1, 64)))
    else:
        fs.write(at, bytes(4096))


def main():
    path, what = sys.argv[1:]
    with open(path, "r+b") as f:
        fs = Ext4(f)
        if not what.isdigit():
            corrupt_named(fs, what)
            return
        case = int(what)
        rng = random.Random(0x45585434 + case)
        (corrupt_checksummed if case % 2 else corrupt_raw)(fs, rng, case)
        f.flush()
        os.fsync(f.fileno())


if __name__ == "__main__":
    main()
