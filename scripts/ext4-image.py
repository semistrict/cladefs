#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Builds a sparse ext4 disk image, for `-o dax=always`, from a tar or a newc cpio archive.

`mke2fs -d -` fills it from a tar, so it takes no root: a cpio's device nodes and sticky bits, a
tar's hard links and extended attributes arrive as they are. It needs e2fsprogs 1.47.1 or later,
with libarchive, as cladefs's importer does (docs/operating.md).

Usage:
  scripts/ext4-image.py --tar ROOTFS.tar --size 32G [--verify PATH ...] OUT.img
  scripts/ext4-image.py --cpio INITRAMFS.cpio --size 320M [--verify PATH ...] OUT.img
"""

import argparse
import io
import stat
import subprocess
import tarfile
import tempfile
from pathlib import Path

from pylib import ext4

KINDS = {
    stat.S_IFREG: tarfile.REGTYPE,
    stat.S_IFDIR: tarfile.DIRTYPE,
    stat.S_IFLNK: tarfile.SYMTYPE,
    stat.S_IFCHR: tarfile.CHRTYPE,
    stat.S_IFBLK: tarfile.BLKTYPE,
    stat.S_IFIFO: tarfile.FIFOTYPE,
}


def parse_size(text):
    """A size in bytes, with a binary suffix or none, of whole blocks."""
    number, shift = text, 0
    if text[-1:].upper() in ("K", "M", "G", "T"):
        number, shift = text[:-1], 10 * ("KMGT".index(text[-1].upper()) + 1)
    size = int(number) << shift
    if size <= 0 or size % ext4.BLOCK:
        raise ValueError(f"an image of {text} is not of whole {ext4.BLOCK}-byte blocks")
    return size


def cpio_entries(data):
    """Each entry of an SVR4 newc cpio archive, as (tarfile.TarInfo, contents)."""
    at = 0
    while True:
        header = data[at : at + 110]
        if len(header) != 110 or header[:6] not in (b"070701", b"070702"):
            raise ValueError(f"no newc cpio entry at {at}")
        fields = [int(header[6 + 8 * i : 14 + 8 * i], 16) for i in range(13)]
        _, mode, uid, gid, links, mtime, size, _, _, major, minor, name_size, _ = fields
        name_end = at + 110 + name_size
        start = (name_end + 3) & ~3
        contents = data[start : start + size]
        if name_end > len(data) or len(contents) != size:
            raise ValueError(f"the cpio entry at {at} is cut short")
        name = data[at + 110 : name_end].rstrip(b"\0").decode()
        at = (start + size + 3) & ~3
        if name == "TRAILER!!!":
            return
        kind = KINDS.get(stat.S_IFMT(mode))
        if kind is None:
            raise ValueError(f"{name}: mode {mode:#o} is of no kind of file")
        if kind == tarfile.REGTYPE and links > 1:
            raise ValueError(f"{name}: a hard link, whose other names a cpio leaves to its reader")
        info = tarfile.TarInfo(name)
        info.type, info.mode, info.mtime = kind, stat.S_IMODE(mode), mtime
        info.uid, info.gid, info.devmajor, info.devminor = uid, gid, major, minor
        if kind == tarfile.SYMTYPE:
            info.linkname, contents = contents.decode(), b""
        info.size = len(contents)
        yield info, contents


def tar_of_cpio(cpio, tar):
    with tarfile.open(fileobj=tar, mode="w", format=tarfile.PAX_FORMAT) as out:
        for info, contents in cpio_entries(Path(cpio).read_bytes()):
            out.addfile(info, io.BytesIO(contents))


def verify(image, paths):
    """That `image` holds each of `paths`, through the symbolic links on the way."""
    for path in paths:
        name = '"/{}"'.format(path.lstrip("/"))
        out = subprocess.run([ext4.tool("debugfs"), "-R", f"stat {name}", str(image)],
                             capture_output=True, text=True, check=True)
        if not out.stdout.startswith("Inode:"):
            raise RuntimeError(f"{image} has no {name}: {out.stderr.strip()}")


def build(tar, size, out, paths=()):
    """The image `out`, of `size` bytes, holding what the open file `tar` does."""
    out = Path(out)
    out.parent.mkdir(parents=True, exist_ok=True)
    with out.open("wb") as image:
        image.truncate(size)
    tar.seek(0)
    subprocess.run([ext4.tool("mke2fs"), "-q", "-F", *ext4.LAYOUT, "-i", "16384", "-d", "-", str(out)],
                   stdin=tar, check=True)
    verify(out, paths)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--tar", help="the tar archive, compressed or not")
    source.add_argument("--cpio", help="the SVR4 newc cpio archive")
    parser.add_argument("--size", required=True, type=parse_size, help="the image's size (320M, 32G)")
    parser.add_argument("--verify", action="append", default=[], help="a path the image must hold")
    parser.add_argument("output", help="the image")
    args = parser.parse_args()
    if args.tar:
        with open(args.tar, "rb") as tar:
            build(tar, args.size, args.output, args.verify)
    else:
        with tempfile.TemporaryFile() as tar:
            tar_of_cpio(args.cpio, tar)
            build(tar, args.size, args.output, args.verify)


if __name__ == "__main__":
    main()
