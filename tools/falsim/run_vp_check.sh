#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Runs `vp check` (oxfmt + oxlint + typecheck) in a writable temp copy of tools/falsim so oxfmt
# sees regular files instead of Bazel runfiles symlinks.
#
# Usage: run_vp_check.sh <pkg-dir> <vp-bin>
set -euo pipefail

pkg_dir="$1"
vp_bin="$(cd "$(dirname "$2")" && pwd)/$(basename "$2")"

src_dir="$(cd "$pkg_dir" && pwd)"
work="${TEST_TMPDIR:-$(mktemp -d)}/falsim-check"
rm -rf "$work"
mkdir -p "$work"

for entry in "$src_dir"/* "$src_dir"/.[!.]*; do
    [[ -e $entry || -L $entry ]] || continue
    name="$(basename "$entry")"
    case "$name" in
        node_modules)
            ln -s "$entry" "$work/node_modules"
            ;;
        *)
            cp -RL "$entry" "$work/$name"
            chmod -R u+w "$work/$name"
            ;;
    esac
done

cd "$work"
BAZEL_BINDIR=. JS_BINARY__CHDIR="$work" "$vp_bin" check
