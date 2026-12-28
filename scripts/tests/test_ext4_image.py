# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for scripts/ext4-image.py: what an archive holds, as debugfs finds it in the image."""

import io
import re
import stat
import subprocess
import tarfile
import tempfile
import unittest
from pathlib import Path

import script
from pylib import ext4

ext4_image = script.load("ext4-image")
SIZE = 64 << 20


def build_newc_cpio(entries):
    """Build an SVR4 newc ('070701') cpio archive from (name, mode, data, major, minor) tuples."""
    buf = bytearray()
    for ino, (name, mode, data, major, minor) in enumerate(entries, start=1):
        name_bytes = name.encode("utf-8") + b"\x00"
        header = (
            f"070701{ino:08X}{mode:08X}{0:08X}{0:08X}{1:08X}{0:08X}{len(data):08X}"
            f"{0:08X}{0:08X}{major:08X}{minor:08X}{len(name_bytes):08X}{0:08X}"
        ).encode("ascii")
        buf.extend(header)
        buf.extend(name_bytes)
        while len(buf) % 4:
            buf.append(0)
        buf.extend(data)
        while len(buf) % 4:
            buf.append(0)
    trailer = b"TRAILER!!!\x00"
    buf.extend(
        f"070701{0:08X}{0:08X}{0:08X}{0:08X}{1:08X}{0:08X}{0:08X}"
        f"{0:08X}{0:08X}{0:08X}{0:08X}{len(trailer):08X}{0:08X}".encode("ascii")
    )
    buf.extend(trailer)
    while len(buf) % 4:
        buf.append(0)
    return bytes(buf)


def reads_tars():
    """Whether the host's mke2fs fills an image from a tar: e2fsprogs 1.47.1 on, with libarchive."""
    with tempfile.NamedTemporaryFile() as image, tempfile.TemporaryFile() as empty:
        image.truncate(SIZE)
        try:
            return not subprocess.run([ext4.tool("mke2fs"), "-q", "-F", "-t", "ext4", "-d", "-", image.name],
                                      stdin=empty, capture_output=True).returncode
        except SystemExit:
            return False


def look(image, request):
    return subprocess.run([ext4.tool("debugfs"), "-R", request, str(image)],
                          capture_output=True, text=True, check=True).stdout


class Ext4ImageTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.dir = Path(scratch.name)

    def build(self, tar, paths=()):
        if not reads_tars():
            self.skipTest("the host's mke2fs reads no tar")
        out = self.dir / "out.img"
        ext4_image.build(tar, SIZE, out, paths)
        subprocess.run([ext4.tool("e2fsck"), "-fn", str(out)], check=True, capture_output=True)
        return out

    def test_a_cpio_arrives_with_its_devices_sticky_bits_and_links(self):
        cpio = self.dir / "initramfs.cpio"
        cpio.write_bytes(build_newc_cpio([
            ("init", stat.S_IFREG | 0o755, b"#!/bin/sh\n", 0, 0),
            ("usr", stat.S_IFDIR | 0o755, b"", 0, 0),
            ("usr/sbin", stat.S_IFDIR | 0o755, b"", 0, 0),
            ("usr/sbin/two words", stat.S_IFREG | 0o4755, b"ELF", 0, 0),
            ("sbin", stat.S_IFLNK | 0o777, b"usr/sbin", 0, 0),
            ("dev", stat.S_IFDIR | 0o755, b"", 0, 0),
            ("dev/console", stat.S_IFCHR | 0o600, b"", 5, 1),
            ("tmp", stat.S_IFDIR | 0o1777, b"", 0, 0),
        ]))
        with tempfile.TemporaryFile() as tar:
            ext4_image.tar_of_cpio(cpio, tar)
            out = self.build(tar, ["init", "/sbin/two words"])
        for path, kind, mode in (
            ("/init", "regular", 0o755),
            ("/usr/sbin/two words", "regular", 0o4755),
            ("/sbin", "symlink", 0o777),
            ("/tmp", "directory", 0o1777),
            ("/dev/console", "character special", 0o600),
        ):
            found = re.search(r"Type: (.*?) +Mode: +(\d+)", look(out, f'stat "{path}"'))
            self.assertEqual((found[1], int(found[2], 8)), (kind, mode), path)
        self.assertIn("05:01", look(out, "stat /dev/console"))
        self.assertEqual(look(out, "cat /init"), "#!/bin/sh\n")
        with self.assertRaisesRegex(RuntimeError, "nonexistent"):
            ext4_image.verify(out, ["sbin/nonexistent"])

    def test_a_tar_keeps_its_hard_links(self):
        path = self.dir / "rootfs.tar"
        with tarfile.open(path, "w") as tar:
            info = tarfile.TarInfo("init")
            info.size = 3
            tar.addfile(info, io.BytesIO(b"ELF"))
            link = tarfile.TarInfo("init-link")
            link.type, link.linkname = tarfile.LNKTYPE, "init"
            tar.addfile(link)
        with path.open("rb") as tar:
            out = self.build(tar)
        inodes = {re.search(r"Inode: (\d+)", look(out, f"stat {name}"))[1]
                  for name in ("/init", "/init-link")}
        self.assertEqual(len(inodes), 1)

    def test_a_cpio_cut_short_or_of_no_known_kind_is_refused(self):
        whole = build_newc_cpio([("init", stat.S_IFREG | 0o755, b"ELF!" * 8, 0, 0)])
        for data in (b"", whole[:60], whole[:130], b"0707070" + whole[7:],
                     build_newc_cpio([("sock", stat.S_IFSOCK | 0o600, b"", 0, 0)])):
            with self.assertRaises(ValueError):
                list(ext4_image.cpio_entries(data))


if __name__ == "__main__":
    unittest.main()
