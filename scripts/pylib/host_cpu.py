# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Which CPU this host has, for the records of what ran on it."""

import re
from pathlib import Path


def model(cpuinfo=Path("/proc/cpuinfo")):
    """The first CPU's model name, as `cpuinfo` says it: "unknown" where nothing does (a Mac, or an
    arm64 Linux host, whose cpuinfo names no model)."""
    if not cpuinfo.exists():
        return "unknown"
    named = re.search(r"^model name\s*:\s*(.+)$", cpuinfo.read_text(), re.MULTILINE)
    return named.group(1).strip() if named else "unknown"
