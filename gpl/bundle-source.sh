#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Materializes the complete GPL-2.0 Corresponding Source bundle for the
# standalone GPL-2.0 AOT `wasm2c` subprocess binaries (`cladefs-unkernel-dax`
# and `unkernel-fs-hardened`) into a single directory suitable for shipping or
# hosting alongside distributed binaries.
#
# Reads the exact pinned commits of Linux and rekernel (its patches to Rust's std)
# directly from `gpl/unkernel/kernel/build.sh` and `tools/bazel/unkernel.bzl` so the
# bundle can never drift from the sources that built the binaries.
#
# Usage:
#   ./gpl/bundle-source.sh <output-dir>
set -euo pipefail

if [[ $# -ne 1 ]]; then
    echo "usage: $0 <output-dir>" >&2
    exit 2
fi

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
ROOT="$SCRIPT_DIR/.."
UNKERNEL_DIR="$SCRIPT_DIR/unkernel"
WABT_DIR="$SCRIPT_DIR/wabt"
OUT_DIR="$1"

if [[ ! -f "$UNKERNEL_DIR/kernel/build.sh" || ! -f "$WABT_DIR/CMakeLists.txt" ]]; then
    echo "error: missing helper sources (run: git submodule update --init gpl/unkernel gpl/wabt)" >&2
    exit 1
fi

# git archive skips submodule contents. Pair the build rules and Rust
# sources with the exact trees they name, even if a checkout is stale.
CLADEFS_COMMIT=$(git -C "$ROOT" rev-parse HEAD)
UNKERNEL_COMMIT=$(git -C "$ROOT" rev-parse "$CLADEFS_COMMIT:gpl/unkernel")
WABT_COMMIT=$(git -C "$ROOT" rev-parse "$CLADEFS_COMMIT:gpl/wabt")
if [[ $(git -C "$UNKERNEL_DIR" rev-parse HEAD) != "$UNKERNEL_COMMIT" ||
      $(git -C "$WABT_DIR" rev-parse HEAD) != "$WABT_COMMIT" ]]; then
    echo "error: update helper sources with git submodule update --init gpl/unkernel gpl/wabt" >&2
    exit 1
fi

BUILD_SCRIPT=$(git -C "$UNKERNEL_DIR" show "$UNKERNEL_COMMIT:kernel/build.sh")
LINUX_REPO=$(sed -n 's/^LINUX_REPO="\${LINUX_REPO:-\([^}]*\)}"$/\1/p' <<< "$BUILD_SCRIPT")
LINUX_BASE=$(sed -n 's/^LINUX_BASE=\([0-9a-f]\{40\}\)$/\1/p' <<< "$BUILD_SCRIPT")
if [[ -z "$LINUX_REPO" || -z "$LINUX_BASE" ]]; then
    echo "error: failed to parse LINUX_REPO/LINUX_BASE from gpl/unkernel/kernel/build.sh" >&2
    exit 1
fi

BAZEL_PINS=$(git -C "$ROOT" show "$CLADEFS_COMMIT:tools/bazel/unkernel.bzl")
REKERNEL_REPO=$(sed -n 's/^_REKERNEL_REPO = "\(.*\)"$/\1/p' <<< "$BAZEL_PINS")
REKERNEL_COMMIT=$(sed -n 's/^_REKERNEL_COMMIT = "\([0-9a-f]\{40\}\)"$/\1/p' <<< "$BAZEL_PINS")
if [[ -z "$REKERNEL_REPO" || -z "$REKERNEL_COMMIT" ]]; then
    echo "error: failed to parse _REKERNEL_REPO/_REKERNEL_COMMIT from tools/bazel/unkernel.bzl" >&2
    exit 1
fi

mkdir -p "$OUT_DIR"
OUT_DIR=$(cd "$OUT_DIR" && pwd)
# An older bundle can contain archives that are no longer in the manifest.
shopt -s nullglob dotglob
entries=("$OUT_DIR"/*)
if (( ${#entries[@]} )); then
    echo "error: choose an empty output directory for the source bundle" >&2
    exit 1
fi

echo "==> Archiving cladefs ($CLADEFS_COMMIT) and the two helper dependencies"
git -C "$ROOT" archive --format=tar.gz --prefix=cladefs/ "$CLADEFS_COMMIT" -o "$OUT_DIR/cladefs-src.tar.gz"
git -C "$UNKERNEL_DIR" archive --format=tar.gz --prefix=unkernel/ "$UNKERNEL_COMMIT" -o "$OUT_DIR/unkernel-src.tar.gz"
git -C "$WABT_DIR" archive --format=tar.gz --prefix=wabt/ "$WABT_COMMIT" -o "$OUT_DIR/wabt-src.tar.gz"

# Keep the standalone overlay and helper archives for existing consumers.
git -C "$ROOT" show "$CLADEFS_COMMIT:gpl/README.md" > "$OUT_DIR/README.md"
git -C "$ROOT" show "$CLADEFS_COMMIT:gpl/LICENSE" > "$OUT_DIR/LICENSE"
git -C "$ROOT" archive -o "$OUT_DIR/cladefs-unkernel-patches.tar.gz" "$CLADEFS_COMMIT:gpl" patches
git -C "$ROOT" archive -o "$OUT_DIR/cladefs-unkernel-dax-src.tar.gz" "$CLADEFS_COMMIT:gpl" cladefs_unkernel_dax

FETCH_TMP=$(mktemp -d)
trap 'rm -rf "$FETCH_TMP"' EXIT
# archive_upstream NAME REPO COMMIT [PATH...] archives COMMIT of REPO, or its PATHs alone.
archive_upstream() {
    local name=$1 repo=$2 commit=$3
    shift 3
    echo "==> Fetching upstream $name source at $commit ($repo)"
    git init -q "$FETCH_TMP/$name"
    git -C "$FETCH_TMP/$name" fetch --depth 1 "$repo" "$commit"
    git -C "$FETCH_TMP/$name" archive --format=tar.gz --prefix="$name-${commit:0:12}/" \
        -o "$OUT_DIR/$name-${commit:0:12}.tar.gz" "$commit" "$@"
}
archive_upstream linux "$LINUX_REPO" "$LINUX_BASE"
archive_upstream rekernel "$REKERNEL_REPO" "$REKERNEL_COMMIT" \
    examples/codex-wasm64/LICENSE-{MIT,APACHE} examples/codex-wasm64/patches

echo "==> Writing MANIFEST.txt"
(
    cd "$OUT_DIR"
    {
        echo "# GPL-2.0 Corresponding Source Manifest"
        echo "cladefs_commit=$CLADEFS_COMMIT"
        echo "unkernel_commit=$UNKERNEL_COMMIT"
        echo "wabt_commit=$WABT_COMMIT"
        echo "linux_repo=$LINUX_REPO"
        echo "linux_commit=$LINUX_BASE"
        echo "rekernel_repo=$REKERNEL_REPO"
        echo "rekernel_commit=$REKERNEL_COMMIT"
        echo ""
        echo "# SHA-256 checksums"
        ARCHIVES=(
            README.md
            LICENSE
            cladefs-src.tar.gz
            cladefs-unkernel-patches.tar.gz
            cladefs-unkernel-dax-src.tar.gz
            unkernel-src.tar.gz
            wabt-src.tar.gz
            "linux-${LINUX_BASE:0:12}.tar.gz"
            "rekernel-${REKERNEL_COMMIT:0:12}.tar.gz"
        )
        if command -v sha256sum >/dev/null 2>&1; then
            sha256sum "${ARCHIVES[@]}"
        else
            shasum -a 256 "${ARCHIVES[@]}"
        fi
    } > MANIFEST.txt
)

echo "Done: GPL-2.0 Corresponding Source bundle written to $OUT_DIR"
