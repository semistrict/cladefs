#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Falsim coverage-guided exploration of cladefs on Linux x86_64: the nightly hotbed schedule
# `falsim-explore-nightly` runs it, and so can `hotbed run --arch amd64` or GitHub Actions.
#
# Run one native libtest case per suite. In a Hotbed workspace the SDK uses
# its authenticated bridge. FALSIM_BACKEND=hotbed on a workstation uses the
# signed-in CLI. Local KVM uses the published engine, kernel and initrd.
# EXPLORE_SUITES=online_sweep EXPLORE_BRANCHES=8 tools/falsim/run_kvm_explore.sh
set -euo pipefail

export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$REPO_ROOT"

if [ "$(uname -s)" != "Linux" ] || [ "$(uname -m)" != "x86_64" ]; then
    echo "error: run_kvm_explore.sh requires Linux x86_64 (found $(uname -s) $(uname -m))" >&2
    exit 1
fi

# Capture explicit user overrides before applying defaults.
USER_FALSIM_REV="${FALSIM_REV:-}"
FALSIM_BACKEND="${FALSIM_BACKEND:-auto}"
EXPLORE_SHARDS="${EXPLORE_SHARDS:-1}"
EXPLORE_NODE="${EXPLORE_NODE:-}"
FALSIM_OVERRIDE_FALSIM="${FALSIM_OVERRIDE_FALSIM:-}"
FALSIM_OVERRIDE_KERNEL="${FALSIM_OVERRIDE_KERNEL:-}"
FALSIM_OVERRIDE_INITRD="${FALSIM_OVERRIDE_INITRD:-}"

if [ "$FALSIM_BACKEND" = "auto" ]; then
    if { [ -n "${HOTBED_FALSIM_URL:-}" ] || [ -n "${HOTBED_PROJECT:-}" ]; } \
        && { [ -z "$USER_FALSIM_REV" ] || [ -n "$FALSIM_OVERRIDE_FALSIM" ] || [ -n "$FALSIM_OVERRIDE_KERNEL" ] || [ -n "$FALSIM_OVERRIDE_INITRD" ]; }; then
        FALSIM_BACKEND=hotbed
    else
        FALSIM_BACKEND=local
    fi
fi
case "$FALSIM_BACKEND" in
    hotbed)
        export HOTBED_PROJECT="${HOTBED_PROJECT:-cladefs}"
        export FALSIM_HOTBED_SHARDS="$EXPLORE_SHARDS" FALSIM_HOTBED_NODE="$EXPLORE_NODE"
        ;;
    local)
        if [ ! -r /dev/kvm ] || [ ! -w /dev/kvm ]; then
            echo "error: /dev/kvm is missing or not read-writable by $(id -un)" >&2
            exit 1
        fi
        ;;
    *)
        echo "error: invalid FALSIM_BACKEND=$FALSIM_BACKEND (expected auto, hotbed, or local)" >&2
        exit 1
        ;;
esac

FALSIM_CACHE_DIR="${FALSIM_CACHE_DIR:-$HOME/.cache/falsim}"
FALSIM_GIT_URL="${FALSIM_GIT_URL:-https://github.com/semistrict/falsim.git}"
SKIP_ROOTFS_BUILD="${SKIP_ROOTFS_BUILD:-0}"
SANCOV="${SANCOV:-1}"
EXPLORE_MINIMIZE="${EXPLORE_MINIMIZE:-1}"
EXPLORE_MINIMIZE_BUDGET_MS="${EXPLORE_MINIMIZE_BUDGET_MS:-90000}"
# Steady-state io_error_ppm and nemesis disk_error_ppm default to 0 because raw block-device
# write EIO can abort ext4's journal and fail post-crash superblock mount (cladefs injects
# file-level EIO/ENOSPC via buggify, and cladefs-falsim-s3 injects S3 500/503/truncated faults).
# Unprotected cladefsd hosts still receive transient virtio-blk stalls (StallDisk) with
# arm_after_mount=True, and callers can opt into EXPLORE_IO_ERROR_PPM>0
# safely across reboots.

CORE_SUITES="k8s_rolling_churn online_sweep full_chaos multi_vm_density concurrent_control same_path_crash discard_resize uffd_commit_vq vm_crash vm_handover"
EXTRA_SUITES="pressure_reclaim_gc mixed ephemeral memory fencing deep multibucket stream_block import_fuzz storage_chaos uffd_memory fdisk_window hostile_fuzz security_drain crash_emfile fdisk_race tamper_fuzz two_bucket_outage toml_jbod warm_hydrator kms_rotate lifecycle_acl"

# Default nightly set: the core suites plus a day-of-week rotating slice (4 suites/night) of the
# 22 extra suites so every suite in the test binary runs every week. Pass EXPLORE_SUITES=all or =extra
# to run every suite in one invocation.
if [ -z "${EXPLORE_SUITES:-}" ] || [ "${EXPLORE_SUITES:-}" = "nightly" ]; then
    read -r -a _EXTRA_ARR <<< "$EXTRA_SUITES"
    _DOW=$(( $(date -u +%j | sed 's/^0*//') % 6 ))
    _SLICE=""
    for _i in 0 1 2 3; do
        _idx=$(( (_DOW * 4 + _i) % ${#_EXTRA_ARR[@]} ))
        _SLICE="$_SLICE ${_EXTRA_ARR[$_idx]}"
    done
    EXPLORE_SUITES="$CORE_SUITES$_SLICE"
elif [ "$EXPLORE_SUITES" = "all" ]; then
    EXPLORE_SUITES="$CORE_SUITES $EXTRA_SUITES"
elif [ "$EXPLORE_SUITES" = "extra" ]; then
    EXPLORE_SUITES="$EXTRA_SUITES"
fi
read -r -a SUITES <<< "${EXPLORE_SUITES//,/ }"
EXPLORE_BUDGET_S="${EXPLORE_BUDGET_S:-600}"
EXPLORE_BRANCHES="${EXPLORE_BRANCHES:-2000}"
EXPLORE_WALL_TIMEOUT_S="${EXPLORE_WALL_TIMEOUT_S:-300}"
EXPLORE_EXTRA_ARGS="${EXPLORE_EXTRA_ARGS:-}"
if [ -z "${EXPLORE_JOBS:-}" ]; then
    EXPLORE_JOBS=$(( $(nproc) / 4 ))
    [ "$EXPLORE_JOBS" -lt 1 ] && EXPLORE_JOBS=1
    # Inside an L1 VM (nested KVM), >4 concurrent 4-VM clusters thrash the L0 hypervisor's
    # kvm->mmu_lock and regress throughput; keep the higher cap for bare-metal L0 hosts.
    if grep -qw hypervisor /proc/cpuinfo 2>/dev/null; then
        [ "$EXPLORE_JOBS" -gt 4 ] && EXPLORE_JOBS=4
    else
        [ "$EXPLORE_JOBS" -gt 12 ] && EXPLORE_JOBS=12
    fi
fi
if [ -z "${EXPLORE_VM_JOBS:-}" ]; then
    EXPLORE_VM_JOBS="$EXPLORE_JOBS"
    [ "$EXPLORE_VM_JOBS" -gt 4 ] && EXPLORE_VM_JOBS=4
fi

export FALSIM_BACKEND EXPLORE_BRANCHES EXPLORE_BUDGET_S EXPLORE_WALL_TIMEOUT_S SANCOV
if [[ -n "$EXPLORE_EXTRA_ARGS" || "${FALSIM_REBUILD:-0}" != 0 ]]; then
    echo "Use native test settings or set FALSIM_BIN, FALSIM_KERNEL and FALSIM_INITRD for a custom engine." >&2
    exit 2
fi
if [[ ! -f vendor/falsim/crates/falsim-test/src/lib.rs ]]; then
    git submodule update --init vendor/falsim
fi
ARTIFACTS_DIR="$REPO_ROOT/target/falsim-artifacts"
mkdir -p "$ARTIFACTS_DIR"
export FALSIM_ARTIFACTS="$ARTIFACTS_DIR"
bazel build --config=musl-x86_64 //tools/falsim:exploration
runner="$(bazel cquery --config=musl-x86_64 --output=files //tools/falsim:exploration)"
export FALSIM_TEST_BINARY="$ARTIFACTS_DIR/cladefs-falsim-test"
install -m 755 "$runner" "$FALSIM_TEST_BINARY.new"
mv "$FALSIM_TEST_BINARY.new" "$FALSIM_TEST_BINARY"
tests="$("$FALSIM_TEST_BINARY" --list)"
if (( ${#SUITES[@]} == 0 )); then echo "no suites selected" >&2; exit 2; fi
for suite in "${SUITES[@]}"; do
    if ! grep -Fxq -- "$suite: test" <<< "$tests"; then
        echo "unknown Falsim test: $suite" >&2
        exit 2
    fi
done

if [[ "$FALSIM_BACKEND" == local ]]; then
    if [[ -z "${FALSIM_BIN:-}" ]]; then
        fetch=(python3 tools/falsim/prebuilt.py --rev "${FALSIM_REV:-v0.9.0}"
            --cache-dir "$FALSIM_CACHE_DIR" --git-url "$FALSIM_GIT_URL")
        if [[ -n "${FALSIM_RELEASE_BASE_URL:-}" ]]; then
            fetch+=(--release-base-url "$FALSIM_RELEASE_BASE_URL")
        fi
        paths="$("${fetch[@]}")"
        mapfile -t runtime <<< "$paths"
        FALSIM_BIN="${runtime[0]}"
        FALSIM_KERNEL="${FALSIM_KERNEL:-${runtime[1]}}"
        FALSIM_INITRD="${FALSIM_INITRD:-${runtime[2]}}"
    fi
    [[ -x "$FALSIM_BIN" && -f "${FALSIM_KERNEL:-}" && -f "${FALSIM_INITRD:-}" ]] || {
        echo "missing Falsim binary, kernel or initrd" >&2
        exit 1
    }
    export FALSIM_BIN FALSIM_KERNEL FALSIM_INITRD
else
    FALSIM_INITRD="${FALSIM_INITRD:-}"
fi
ROOTFS_TARGET=erofs
suffix=erofs
if [[ "$FALSIM_BACKEND" == hotbed ]]; then
    ROOTFS_TARGET=hotbed
    suffix=snapshot
fi
variant=falsim
vm_variant=vm
if [[ "$SANCOV" == 1 ]]; then
    variant=sancov
    vm_variant=vm-sancov
fi
ROOTFS="$ARTIFACTS_DIR/cladefs-rootfs-$variant-x86_64.$suffix"
VM_ROOTFS="$ARTIFACTS_DIR/cladefs-rootfs-$vm_variant-x86_64.$suffix"
# The vm_* suites boot cladefs's own Firecracker and guest kernel, from an image that holds them.
VM=0
for suite in "${SUITES[@]}"; do
    case "$suite" in vm_*) VM=1 ;; esac
done
if [ "$SKIP_ROOTFS_BUILD" != 1 ] || [ ! -f "$ROOTFS" ] || { [ "$VM" = 1 ] && [ ! -f "$VM_ROOTFS" ]; }; then
    ROOTFS_TARGET="$ROOTFS_TARGET" VM="$VM" SANCOV="$SANCOV" FALSIM_INITRD="$FALSIM_INITRD" OUT_DIR="$ARTIFACTS_DIR" \
        "$REPO_ROOT/tools/falsim/build_rootfs.sh"
else
    echo "=== Reusing $ROOTFS (SKIP_ROOTFS_BUILD=1) ==="
fi

# Each suite keeps its own report. Falsim's explore sometimes never returns (board 17626): a
# suite gets its budget, bounded minimization budget, one branch's wall timeout, and a margin,
# then its whole process group (the SDK, its server, the workers) is killed and counted HUNG.
MINIMIZE_LIMIT_S=0
if [ "$EXPLORE_MINIMIZE" = "1" ]; then
    MINIMIZE_LIMIT_S=$(( (EXPLORE_MINIMIZE_BUDGET_MS + 999) / 1000 ))
fi
SUITE_LIMIT_S=$(( EXPLORE_BUDGET_S + MINIMIZE_LIMIT_S + EXPLORE_WALL_TIMEOUT_S + 180 ))
# setsid takes a suite out of this script's process group, so an interrupt (a terminal's Ctrl-C)
# would not reach it: whatever ends this script ends the running suite and its watchdog too.
BOUNDED_GROUPS=""
kill_bounded() {
    local g
    for g in $BOUNDED_GROUPS; do
        kill -KILL -- "-$g" 2>/dev/null || true
    done
}
trap kill_bounded EXIT
trap 'kill_bounded; exit 130' INT TERM
bounded() {
    local limit="$1" pid watchdog rc fired
    shift
    fired="$(mktemp -d "$ARTIFACTS_DIR/.watchdog.XXXXXX")/fired"
    setsid "$@" &
    pid=$!
    # The watchdog has a process group of its own, so that it goes whole when the suite ends first.
    setsid bash -c 'sleep "$1"; touch "$2"; kill -TERM -- "-$3"; sleep 30; kill -KILL -- "-$3"' \
        watchdog "$limit" "$fired" "$pid" </dev/null >/dev/null 2>&1 &
    watchdog=$!
    BOUNDED_GROUPS="$pid $watchdog"
    wait "$pid"
    rc=$?
    kill -KILL -- "-$watchdog" 2>/dev/null || true
    wait "$watchdog" 2>/dev/null || true
    # Whatever the suite left in its group (a server, a worker) goes with it, so nothing outlives it.
    kill -KILL -- "-$pid" 2>/dev/null || true
    BOUNDED_GROUPS=""
    if [ -e "$fired" ]; then
        rm -f "$fired"
        echo "=== HUNG: still running after ${limit}s; killed its process group ===" >&2
        rc=124
    fi
    rmdir "${fired%/*}"
    return "$rc"
}
failed=0
for suite in "${SUITES[@]}"; do
    image="$ROOTFS"
    jobs="$EXPLORE_JOBS"
    if [[ "$suite" == vm_* ]]; then
        image="$VM_ROOTFS"
        jobs="$EXPLORE_VM_JOBS"
    fi
    echo "=== $suite ($FALSIM_BACKEND, $EXPLORE_BRANCHES branches, $jobs jobs) ==="
    set +e
    bounded "$SUITE_LIMIT_S" env FALSIM_ROOTFS="$image" EXPLORE_JOBS="$jobs" \
        "$FALSIM_TEST_BINARY" --exact --nocapture "$suite"
    rc=$?
    set -e
    if (( rc != 0 )); then
        echo "$suite failed (exit $rc)" >&2
        failed=1
    fi
done
exit "$failed"
