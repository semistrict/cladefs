#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Builds workerd from vendor/workerd, only when asked (board 16890):
#
#   bazel run //tools/workerd [-- BAZEL_ARGS...]
#
# BAZEL_ARGS go to workerd's own `bazel build` (`-- --config=hotbed` builds on hotbed's REAPI:
# hotbed's bazelrc is read whenever $HOTBED_BAZELRC names one). vendor/workerd is a submodule of
# semistrict/workerd, branch `cladefs`, always based on Cloudflare's latest main. Its
# `update = none` keeps every other `git submodule update --init [--recursive]` (CI's checkouts,
# hotbed's bases) from cloning it, and .bazelignore keeps cladefs's `//...` out of it. workerd's
# MODULE.bazel uses include(), which only a root module may, so workerd builds as a workspace of
# its own, with its own .bazelrc, never inside cladefs's module graph.
set -euo pipefail

root=${BUILD_WORKSPACE_DIRECTORY:?run it as: bazel run //tools/workerd [-- BAZEL_ARGS...]}

# --checkout is the one way past `update = none`: the commit cladefs pins, nothing newer.
git -C "$root" submodule update --init --checkout --depth 1 vendor/workerd

startup=()
if [[ -n ${HOTBED_BAZELRC:-} && -r $HOTBED_BAZELRC ]]; then
    startup+=("--bazelrc=$HOTBED_BAZELRC")
fi

cd "$root/vendor/workerd"
# (The empty array spelled so that macOS's bash 3.2 takes it under `set -u`.)
"${BAZEL:-bazel}" ${startup[@]+"${startup[@]}"} build "$@" //src/workerd/server:workerd
echo "workerd: $root/vendor/workerd/bazel-bin/src/workerd/server/workerd"
