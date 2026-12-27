#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Makes crates/cladefs_fskit/src/ext4_seed.bin: an empty 256 MiB ext4, its nonzero bytes alone.

  scripts/ext4-seed.py [--out FILE]

It is laid out as a tenant's disk is (crates/ext4_layout), with what it takes to grow well to a size
nobody knows yet: a large disk's 64 MiB journal, and the checksums' seed in the superblock
(metadata_csum_seed), so that a new UUID changes no checksum but the superblocks' own.

Needs e2fsprogs (mke2fs, e2fsck). The same version of it makes the same bytes.
"""

import argparse
import os
import shutil
import struct
import subprocess
import tempfile

SIZE = 256 << 20
BLOCK = 4096
# Zeros between two runs of bytes that cost less kept than another record's header.
GAP = 8
UUID = "00000000-0000-4000-8000-000000000000"
HASH_SEED = "00000000-0000-4000-8000-000000000001"
MADE_AT = "1767225600"  # 2026-01-01T00:00:00Z

ARGS = [
    *("-q", "-F", "-t", "ext4", "-b", str(BLOCK)),
    *("-O", "^inline_data,64bit,metadata_csum,metadata_csum_seed"),
    *("-G", "16384", "-i", "16384", "-J", "size=64", "-U", UUID),
    "-E",
    "lazy_itable_init=0,lazy_journal_init=0,nodiscard,packed_meta_blocks=1,root_owner=0:0,"
    f"hash_seed={HASH_SEED}",
]


def tool(name):
    path = os.pathsep.join(
        [os.environ.get("PATH", ""), "/sbin", "/usr/sbin", "/opt/homebrew/opt/e2fsprogs/sbin"]
    )
    found = shutil.which(name, path=path)
    if not found:
        raise SystemExit(f"{name} not found: install e2fsprogs")
    return found


def records(block):
    """The runs of `block`'s bytes to keep, as (offset, bytes)."""
    at = 0
    while at < len(block):
        if block[at] == 0:
            at += 1
            continue
        end = last = at
        while last < len(block) and last - end <= GAP:
            if block[last] != 0:
                end = last + 1
            last += 1
        yield at, block[at:end]
        at = end


def encode(image):
    out = bytearray()
    for index in range(SIZE // BLOCK):
        block = image.read(BLOCK)
        if block.count(0) == BLOCK:
            continue
        for offset, data in records(block):
            out += struct.pack("<IHH", index, offset, len(data)) + data
    return bytes(out)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    parser.add_argument("--out", default=os.path.join(root, "crates/cladefs_fskit/src/ext4_seed.bin"))
    out = parser.parse_args().out
    with tempfile.TemporaryDirectory() as scratch:
        path = os.path.join(scratch, "seed.img")
        with open(path, "wb") as image:
            image.truncate(SIZE)
        env = {**os.environ, "E2FSPROGS_FAKE_TIME": MADE_AT}
        subprocess.run([tool("mke2fs"), *ARGS, path], check=True, env=env)
        subprocess.run([tool("e2fsck"), "-fn", path], check=True, stdout=subprocess.DEVNULL)
        with open(path, "rb") as image:
            seed = encode(image)
    with open(out, "wb") as file:
        file.write(seed)
    print(f"{out}: {len(seed)} bytes")


if __name__ == "__main__":
    main()
