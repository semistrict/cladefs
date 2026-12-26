#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0 OR BSD-3-Clause
# Copyright 2026 The cladefs Authors. All rights reserved.
#
# Differential verification: native Linux vs. fused SMP unikernel across 1, 2, and 4 CPUs.
#
#   1. Runs diff-guest-native (--abi) on real Linux as the ground-truth oracle.
#   2. Boots diff-guest-fused (--abi) on 1, 2, and 4 CPUs and requires byte-for-byte identical
#      output against real Linux.
#   3. Creates a fresh ext4 image, runs diff-guest-fused (--ext4 /dev/wda) across seeds & CPU counts
#      (exercising writable MAP_SHARED, punched, zeroed, collapsed and inserted ranges,
#      copy_file_range, clean unmount), checks metadata with `e2fsck -fn`, and reboots read-only
#      with `norecovery` (--ext4-verify) to prove clean unmount & persistence.
#
#   fused_diff_test.sh NATIVE_BIN FUSED_BIN [--no-sandbox]
set -euo pipefail
# shellcheck source=gpl/tests/ext4_image.sh
source "$(dirname "$0")/ext4_image.sh"

native_bin="$1"
fused_bin="$2"
sandbox_flag=(--sandbox)
if [[ "${3:-}" == "--no-sandbox" ]]; then
    sandbox_flag=()
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

seeds="${CLADEFS_DIFF_SEEDS:-1 2 3}"
ops="${CLADEFS_DIFF_OPS:-400}"

# ---- Part 1: Native Linux vs. Fused Unikernel ABI + tmpfs fsx diff ----
for seed in $seeds; do
    native_dir="$work/native-$seed"
    mkdir -p "$native_dir"
    native_out="$work/native-$seed.out"
    "$native_bin" --abi --dir "$native_dir" --seed "$seed" --ops "$ops" >"$native_out"
    grep -q "^DIFF-ABI-OK$" "$native_out" || { cat "$native_out" >&2; exit 1; }

    for cpus in 1 2 4; do
        fused_out="$work/fused-$seed-c$cpus.out"
        fused_err="$work/fused-$seed-c$cpus.err"
        if ! timeout 120 "$fused_bin" --mem 256 --cpus "$cpus" --watchdog 90 "${sandbox_flag[@]}" \
            -- --abi --seed "$seed" --ops "$ops" >"$fused_out" 2>"$fused_err"; then
            echo "FAILED: diff-guest-fused --abi seed=$seed cpus=$cpus" >&2
            cat "$fused_err" >&2
            tail -60 "$fused_out" >&2
            exit 1
        fi
        # Keep only diff_guest's canonical lines (hvc0 emits CRLF; strip CR and skip kernel printk).
        tr -d '\r' <"$fused_out" | grep -E '^(mmap |vma_fuzz |fd |conc |futex |ipc |fs |fsx |DIFF-ABI-OK$)' >"$fused_out.canon"
        if ! diff -u "$native_out" "$fused_out.canon"; then
            echo "DIVERGENCE: native Linux vs. fused unikernel (seed=$seed cpus=$cpus)" >&2
            cat "$fused_err" >&2
            exit 1
        fi
    done
done

# ---- Part 2: ext4 + MAP_SHARED + clean umount + e2fsck + ro,norecovery ----
for cpus in 1 2 4; do
    for seed in $seeds; do
        img="$work/ext4-c$cpus-s$seed.img"
        make_ext4 "$img"

        rw_out="$work/ext4-rw-c$cpus-s$seed.out"
        rw_err="$work/ext4-rw-c$cpus-s$seed.err"
        if ! timeout 180 "$fused_bin" --mem 256 --cpus "$cpus" --watchdog 120 "${sandbox_flag[@]}" \
            --disk "$img" -- --ext4 /dev/wda --seed "$seed" --ops "$ops" >"$rw_out" 2>"$rw_err"; then
            echo "FAILED: diff-guest-fused --ext4 seed=$seed cpus=$cpus" >&2
            cat "$rw_err" >&2
            tail -60 "$rw_out" >&2
            exit 1
        fi
        tr -d '\r' <"$rw_out" | grep -q "^DIFF-EXT4-OK$" || {
            echo "MISSING DIFF-EXT4-OK (seed=$seed cpus=$cpus)" >&2
            cat "$rw_err" >&2
            tail -60 "$rw_out" >&2
            exit 1
        }

        check_ext4 "$img" "after seed=$seed cpus=$cpus"

        ro_out="$work/ext4-ro-c$cpus-s$seed.out"
        ro_err="$work/ext4-ro-c$cpus-s$seed.err"
        if ! timeout 120 "$fused_bin" --mem 256 --cpus "$cpus" --watchdog 90 "${sandbox_flag[@]}" \
            --disk "$img:ro" -- --ext4-verify /dev/wda --seed "$seed" --ops "$ops" >"$ro_out" 2>"$ro_err"; then
            echo "FAILED: diff-guest-fused --ext4-verify seed=$seed cpus=$cpus" >&2
            cat "$ro_err" >&2
            tail -60 "$ro_out" >&2
            exit 1
        fi
        tr -d '\r' <"$ro_out" | grep -q "^DIFF-EXT4-VERIFY-OK$" || {
            echo "MISSING DIFF-EXT4-VERIFY-OK (seed=$seed cpus=$cpus)" >&2
            cat "$ro_err" >&2
            tail -60 "$ro_out" >&2
            exit 1
        }
        rm -f "$img"
    done
done

echo "FUSED-DIFF-OK (seeds=[$seeds], ops=$ops, cpus=[1 2 4])"
