#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Bounds a Bazel --disk_cache directory before a build starts so per-job GitHub Actions disk
caches fit within the repository's 10 GiB cache quota without evicting sibling jobs or the shared
repository cache.

Matches Bazel 9's DiskCacheGarbageCollector order: skips top-level `tmp` and `gc` directories and
evicts the oldest entries by (mtime_ns, relative_path) — so `ac/` entries sort before `cas/`
entries of equal timestamp — down to `--target-bytes` whenever total size exceeds `--max-bytes`.
Running synchronously before Bazel starts avoids racing `actions/cache`'s post-job tar step against
Bazel's background idle GC task.
"""

import argparse
import os
import stat
from pathlib import Path

EXCLUDED_TOP_LEVEL = {"tmp", "gc"}
DEFAULT_MAX_BYTES = 2 * 1024 * 1024 * 1024  # 2 GiB uncompressed (~700-900 MiB zstd-compressed)
DEFAULT_TARGET_BYTES = 1536 * 1024 * 1024   # 1.5 GiB uncompressed


def prune_disk_cache(root: Path, max_bytes: int, target_bytes: int) -> tuple[int, int, int]:
    """Prunes `root` when total bytes exceed `max_bytes` down to `target_bytes`.

    Returns `(initial_bytes, deleted_count, final_bytes)`.
    """
    if max_bytes <= 0 or target_bytes < 0 or target_bytes > max_bytes:
        raise ValueError(f"invalid bounds: max_bytes={max_bytes}, target_bytes={target_bytes}")
    if not root.is_dir():
        return (0, 0, 0)

    entries: list[tuple[int, str, int, Path]] = []
    total = 0
    for dirpath, dirnames, filenames in os.walk(root):
        rel_dir = os.path.relpath(dirpath, root)
        if rel_dir == ".":
            dirnames[:] = [d for d in dirnames if d not in EXCLUDED_TOP_LEVEL]
            rel_prefix = ""
        else:
            rel_prefix = rel_dir.replace(os.sep, "/") + "/"
        for name in filenames:
            path = Path(dirpath) / name
            try:
                st = path.lstat()
            except FileNotFoundError:
                continue
            if not stat.S_ISREG(st.st_mode):
                continue
            entries.append((st.st_mtime_ns, rel_prefix + name, st.st_size, path))
            total += st.st_size

    if total <= max_bytes:
        return (total, 0, total)

    entries.sort(key=lambda item: (item[0], item[1]))
    deleted = 0
    remaining = total
    for _, _, size, path in entries:
        if remaining <= target_bytes:
            break
        try:
            path.unlink()
            remaining -= size
            deleted += 1
        except FileNotFoundError:
            pass
    return (total, deleted, remaining)


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("cache_dir", type=Path)
    parser.add_argument("--max-bytes", type=int, default=DEFAULT_MAX_BYTES)
    parser.add_argument("--target-bytes", type=int, default=DEFAULT_TARGET_BYTES)
    args = parser.parse_args(argv)
    initial, deleted, final = prune_disk_cache(args.cache_dir, args.max_bytes, args.target_bytes)
    if deleted:
        mib = 1024 * 1024
        print(
            f"Pruned Bazel disk cache {args.cache_dir}: removed {deleted} entries "
            f"({initial // mib} MiB -> {final // mib} MiB)"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
