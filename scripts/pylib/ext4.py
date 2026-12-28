# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""The ext4 images scripts make: laid out as a tenant's disk is (crates/ext4_layout)."""

import os
import shutil

BLOCK = 4096
LAYOUT = [
    *("-t", "ext4", "-b", str(BLOCK), "-O", "^inline_data", "-G", "16384", "-E"),
    "lazy_itable_init=0,lazy_journal_init=0,nodiscard,packed_meta_blocks=1",
]


def tool(name):
    """The path of e2fsprogs's `name`."""
    path = os.pathsep.join(
        [os.environ.get("PATH", ""), "/sbin", "/usr/sbin", "/opt/homebrew/opt/e2fsprogs/sbin"]
    )
    found = shutil.which(name, path=path)
    if not found:
        raise SystemExit(f"{name} not found: install e2fsprogs")
    return found
