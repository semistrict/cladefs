#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Builds workerd from vendor/workerd, or runs its cluster tests on cladefs cells, only when asked
# (boards 16890, 16894):
#
#   bazel run //tools/workerd [-- BAZEL_ARGS...]        # build workerd
#   bazel run //tools/workerd:test [-- BAZEL_ARGS...]   # its cluster tests, on cells
#
# BAZEL_ARGS go to workerd's own `bazel build` or `bazel test` (`-- --config=hotbed` builds on
# hotbed's REAPI: hotbed's bazelrc is read whenever $HOTBED_BAZELRC names one). vendor/workerd is a
# submodule of semistrict/workerd, branch `cladefs`, always based on Cloudflare's latest main. Its
# `update = none` keeps every other `git submodule update --init [--recursive]` (CI's checkouts,
# hotbed's bases) from cloning it, and .bazelignore keeps cladefs's `//...` out of it. workerd's
# MODULE.bazel uses include(), which only a root module may, so workerd builds as a workspace of
# its own, with its own .bazelrc, never inside cladefs's module graph.
#
# The tests run workerd's cluster suite with each instance's objects' databases in SQLite cells of a
# cladefsd of its own (CLUSTER_CELLS_CLADEFSD), through the extension (CLUSTER_CELLS_EXTENSION),
# both this build's: the library must be the daemon's build, as their wire is not frozen.
set -euo pipefail

root=${BUILD_WORKSPACE_DIRECTORY:?run it as: bazel run //tools/workerd[:test] [-- BAZEL_ARGS...]}
mode=$1
shift

# The test's daemon and extension, by absolute path: workerd's tests run in its own workspace.
# (Relative to this script's runfiles, the directory `bazel run` starts it in.)
test_env=()
if [[ $mode == test ]]; then
    test_env=(
        "--test_env=CLUSTER_CELLS_CLADEFSD=$PWD/${CLADEFSD:?}"
        "--test_env=CLUSTER_CELLS_EXTENSION=$PWD/${SQLITE_CLADEFS_EXT:?}"
    )
fi

# --checkout is the one way past `update = none`: the commit cladefs pins, nothing newer.
git -C "$root" submodule update --init --checkout --depth 1 vendor/workerd

startup=()
if [[ -n ${HOTBED_BAZELRC:-} && -r $HOTBED_BAZELRC ]]; then
    startup+=("--bazelrc=$HOTBED_BAZELRC")
fi

cd "$root/vendor/workerd"
# (The empty arrays spelled so that macOS's bash 3.2 takes them under `set -u`.)
case $mode in
    build)
        "${BAZEL:-bazel}" ${startup[@]+"${startup[@]}"} build "$@" //src/workerd/server:workerd
        echo "workerd: $root/vendor/workerd/bazel-bin/src/workerd/server/workerd"
        ;;
    test)
        "${BAZEL:-bazel}" ${startup[@]+"${startup[@]}"} test ${test_env[@]+"${test_env[@]}"} "$@" \
            //src/workerd/server/tests/cluster:cluster-test
        ;;
    *)
        echo "workerd.sh: no mode $mode: build or test" >&2
        exit 2
        ;;
esac
