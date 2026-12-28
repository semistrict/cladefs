#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Builds workerd from vendor/workerd, or runs its cluster tests on cladefs cells, only when asked
# (boards 16890, 16894):
#
#   bazel run //tools/workerd [-- BAZEL_ARGS...]        # build workerd
#   bazel run //tools/workerd:test [-- [--multithreaded] BAZEL_ARGS...]   # cluster tests on cells
#   bazel run -c opt //tools/workerd:density [-- BAZEL_ARGS... [-- OPTIONS...]]
#
# BAZEL_ARGS go to workerd's own `bazel build` or `bazel test`. vendor/workerd is a
# submodule of semistrict/workerd, branch `cladefs`, always based on Cloudflare's latest main. Its
# `update = none` keeps every other `git submodule update --init [--recursive]` (CI's checkouts,
# hotbed's bases) from cloning it, and .bazelignore keeps cladefs's `//...` out of it. workerd's
# MODULE.bazel uses include(), which only a root module may, so workerd builds as a workspace of
# its own, with its own .bazelrc, never inside cladefs's module graph.
#
# The tests run workerd's cluster suite with each instance's objects' databases in SQLite cells of a
# cladefsd of its own (CLUSTER_CELLS_CLADEFSD), through the extension (CLUSTER_CELLS_EXTENSION),
# both this build's test variants: the library must be the daemon's build, as their wire is not
# frozen, and a test's sandbox has none of what the daemon's memory governor needs of a host.
#
# The density benchmark (vendor/workerd's tests/cluster/density.mjs, whose header lists its
# OPTIONS) measures how many Durable Objects one workerd holds live at once, and what each costs,
# in workerd's default storage and on cells, with descriptors raised to the hard limit. Its daemon is
# as it ships, so the host is to be set up for it: `cladefsd --setup-host`, as root.
set -euo pipefail

root=${BUILD_WORKSPACE_DIRECTORY:?run it as: bazel run //tools/workerd[:test] [-- BAZEL_ARGS...]}
mode=$1
shift

# The test's daemon and extension, by absolute path: workerd's tests run in its own workspace.
# (Relative to this script's runfiles, the directory `bazel run` starts it in.)
test_env=()
if [[ $mode == test ]]; then
    suite=//src/workerd/server/tests/cluster:cluster-test
    if [[ ${1:-} == --multithreaded ]]; then
        suite=//src/workerd/server/tests/multithreaded:cluster-multithreaded-test
        shift
    fi
    test_env=(
        "--test_env=CLUSTER_CELLS_CLADEFSD=$PWD/${CLADEFSD:?}"
        "--test_env=CLUSTER_CELLS_EXTENSION=$PWD/${SQLITE_CLADEFS_EXT:?}"
    )
elif [[ $mode == density ]]; then
    # A benchmark measures optimized builds. The extension, which workerd's (glibc) process loads,
    # is this run's: `bazel run -c opt //tools/workerd:density`, refused otherwise. cladefsd is
    # built as it ships, an optimized static musl binary (cladefsd.rs refuses an optimized glibc
    # one), by its own build here: `bazel run` has let go of this workspace by now.
    ext=$(readlink -f "${SQLITE_CLADEFS_EXT:?}")
    if [[ $ext != */bazel-out/*-opt/* ]]; then
        echo "workerd.sh: the extension is not an optimized build ($ext):" \
            "run it as bazel run -c opt //tools/workerd:density" >&2
        exit 2
    fi
    case $(uname -m) in
        x86_64) musl=musl-x86_64 ;;
        aarch64) musl=musl-aarch64 ;;
        *) echo "workerd.sh: no musl build of cladefsd for $(uname -m)" >&2; exit 2 ;;
    esac
    (cd "$root" && "${BAZEL:-bazel}" build --config="$musl" //crates/cladefs:cladefsd)
    daemon=$(cd "$root" && "${BAZEL:-bazel}" cquery --config="$musl" --output=files \
        //crates/cladefs:cladefsd 2>/dev/null)
    export CLUSTER_CELLS_CLADEFSD=$root/$daemon
    export CLUSTER_CELLS_EXTENSION=$ext
fi

# --checkout is the one way past `update = none`: the commit cladefs pins, nothing newer.
git -C "$root" submodule update --init --checkout --depth 1 vendor/workerd

startup=()
if [[ -n ${HOTBED_BAZELRC:-} && -r $HOTBED_BAZELRC ]]; then
    startup+=("--bazelrc=$HOTBED_BAZELRC")
fi

# On Linux, workerd's boring-sys build script invokes bindgen against workerd's hermetic LLVM 23
# headers and Debian sysroot, but clang-sys still probes `clang` on PATH: a host /usr/bin/clang
# of another LLVM version injects its own lib/clang/N/include (sharing __CLANG_STDINT_H), which
# short-circuits `#include_next <stdint.h>`. Pointing CLANG_PATH at /bin/false prevents probing
# host clang without touching workerd's MODULE.bazel.lock.
common_args=()
if [[ $(uname -s) == Linux ]]; then
    common_args+=("--action_env=CLANG_PATH=/bin/false")
fi

cd "$root/vendor/workerd"
# (The empty arrays spelled so that macOS's bash 3.2 takes them under `set -u`.)
case $mode in
    build)
        "${BAZEL:-bazel}" ${startup[@]+"${startup[@]}"} build \
            ${common_args[@]+"${common_args[@]}"} "$@" //src/workerd/server:workerd
        echo "workerd: $root/vendor/workerd/bazel-bin/src/workerd/server/workerd"
        ;;
    test)
        "${BAZEL:-bazel}" ${startup[@]+"${startup[@]}"} test \
            ${common_args[@]+"${common_args[@]}"} ${test_env[@]+"${test_env[@]}"} "$@" \
            "$suite"
        ;;
    density)
        # BAZEL_ARGS, then after a `--` the benchmark's options.
        bazel_args=()
        while [[ $# -gt 0 && $1 != -- ]]; do
            bazel_args+=("$1")
            shift
        done
        [[ $# -gt 0 ]] && shift
        # workerd optimized too: its `opt` (BAZEL_ARGS may add to it).
        # (An "unlimited" hard limit is the kernel's fs.nr_open.)
        hard=$(ulimit -Hn)
        [[ $hard == unlimited ]] && hard=$(cat /proc/sys/fs/nr_open)
        ulimit -n "$hard"
        "${BAZEL:-bazel}" ${startup[@]+"${startup[@]}"} run --config=opt \
            ${common_args[@]+"${common_args[@]}"} \
            ${bazel_args[@]+"${bazel_args[@]}"} //src/workerd/server/tests/cluster:density -- "$@"
        ;;
    *)
        echo "workerd.sh: no mode $mode: build, test or density" >&2
        exit 2
        ;;
esac
