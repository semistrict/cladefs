#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0 OR BSD-3-Clause
# Copyright 2026 The cladefs Authors. All rights reserved.
#
# Fuzzing suite for the fused wasm64 SMP unikernel:
#   1. Hostile guest-syscall fuzzer (--hostile-syscalls) on 1 and 4 CPUs under --sandbox, the
#      multi-CPU ABI torture, and what a guest leaves mapped when it exits.
#   2. Multi-CPU (4 threads / 4 CPUs) concurrent ext4 workload fuzzer with clean unmount, host
#      `e2fsck -fn`, and `ro,norecovery` byte-for-byte verification.
#   3. Random SIGKILL crash-point fuzzing on clean ext4: kill mid-workload -> journal replay ->
#      `e2fsck -fn` -> `ro,norecovery` verify of every fsynced checkpoint + seed file.
#   4. Corrupted / hostile ext4 images (ext4_corrupt.py): the superblock, group descriptors,
#      bitmaps, inodes, extent blocks, directories and the journal; boot under --sandbox
#      --watchdog 15 and assert bounded failure (zero hangs, zero host ASan/SIGSEGV/SIGABRT).
#
#   fused_ext4_fuzz_test.sh FUSED_BIN [--no-sandbox]
set -euo pipefail
tests=gpl/tests
# shellcheck source=gpl/tests/ext4_image.sh
source "$tests/ext4_image.sh"

fused_bin="$1"
sandbox_flag=(--sandbox)
if [[ "${2:-}" == "--no-sandbox" ]]; then
    sandbox_flag=()
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

base_seed="${CLADEFS_TORTURE_SEED:-0}"
hostile_ops="${CLADEFS_HOSTILE_OPS:-2000}"
abi_torture_secs="${CLADEFS_ABI_TORTURE_SECS:-3}"
fuzz_seeds="${CLADEFS_EXT4_FUZZ_SEEDS:-1 2}"
fuzz_ops="${CLADEFS_EXT4_FUZZ_OPS:-150}"
crash_rounds="${CLADEFS_EXT4_CRASH_ROUNDS:-3}"
corrupt_cases="${CLADEFS_EXT4_CORRUPT_CASES:-18}"

out="$work/guest.out"
err="$work/guest.err"

fail() {
    echo "FAILED: $1" >&2
    cat "$err" >&2
    tail -60 "$out" >&2
    exit 1
}

# guest WATCHDOG CPUS ARG...: the fused guest, its output in $out and $err.
guest() {
    local watchdog="$1" cpus="$2"
    shift 2
    timeout "$((watchdog + 15))" "$fused_bin" --mem 256 --cpus "$cpus" --watchdog "$watchdog" \
        "${sandbox_flag[@]}" "$@" >"$out" 2>"$err"
}

# expect WHAT LINE WATCHDOG CPUS ARG...: a guest that succeeds and prints a line starting so.
expect() {
    local what="$1" line="$2"
    shift 2
    guest "$@" || fail "$what (rc=$?)"
    grep -q "^$line" "$out" || fail "$what: no $line"
}

# ---- Part 1: Hostile guest-syscall fuzzer (1 and 4 CPUs) ----
if [[ "$hostile_ops" -gt 0 ]]; then
    for cpus in 1 4; do
        expect "hostile-syscalls cpus=$cpus" "HOSTILE-SYSCALLS-OK " 45 "$cpus" \
            -- --hostile-syscalls --seed "$((base_seed + 100 + cpus))" --ops "$hostile_ops"
    done
fi

# ---- Part 1b: Oversubscribed multi-CPU ABI/futex/mmap/pthread/signal torture ----
if [[ "$abi_torture_secs" -gt 0 ]]; then
    expect "abi-torture secs=$abi_torture_secs" "ABI-TORTURE-OK " "$((abi_torture_secs + 60))" 4 \
        -- --abi-torture --seed "$((base_seed + 200))" --secs "$abi_torture_secs" --threads 6
    if command -v taskset >/dev/null 2>&1; then
        # Force heavy host-level preemption across 4 vCPUs (exposes SMP wake/clone races).
        p_secs=$((abi_torture_secs < 4 ? abi_torture_secs : 4))
        timeout "$((p_secs + 60))" taskset -c 0 "$fused_bin" --mem 256 --cpus 4 \
            --watchdog "$((p_secs + 40))" "${sandbox_flag[@]}" \
            -- --abi-torture --seed "$((base_seed + 201))" --secs "$p_secs" --threads 6 \
            >"$out" 2>"$err" || fail "abi-torture (taskset -c 0 preempted) secs=$p_secs"
        grep -q "^ABI-TORTURE-OK " "$out" || fail "abi-torture (preempted): no ABI-TORTURE-OK"
    fi
fi

# ---- Part 1c: Un-munmap'd writable MAP_SHARED persistence across PID 1 exit ----
img="$work/exit-flush.img"
make_ext4 "$img"
expect "ext4-exit-flush write" "EXT4-EXIT-FLUSH-WRITTEN" 30 2 \
    --disk "$img" -- --ext4-exit-flush /dev/wda
expect "ext4-exit-flush verify" "EXT4-EXIT-FLUSH-OK" 30 2 \
    --disk "$img" -- --ext4-exit-flush-verify /dev/wda
check_ext4 "$img" "after exit-flush"
rm -f "$img"

# ---- Part 2: Multi-CPU (4 threads / 4 CPUs) concurrent ext4 fuzzer ----
base_img="$work/base-populated.img"
for seed in $fuzz_seeds; do
    img="$work/fuzz-s$seed.img"
    make_ext4 "$img"
    fuzz=(/dev/wda --seed "$seed" --ops "$fuzz_ops" --threads 4)
    expect "ext4-fuzz clean seed=$seed" "EXT4-FUZZ-OK " 90 4 --disk "$img" -- --ext4-fuzz "${fuzz[@]}"
    check_ext4 "$img" "after clean ext4-fuzz seed=$seed"
    expect "ext4-fuzz-verify clean seed=$seed" "EXT4-FUZZ-VERIFY-OK .* committed_threads=4" 60 4 \
        --disk "$img:ro" -- --ext4-fuzz-verify "${fuzz[@]}"
    if [[ ! -f "$base_img" ]]; then
        mv "$img" "$base_img"
    else
        rm -f "$img"
    fi
done

# ---- Part 3: SIGKILL crash-point fuzzing on clean ext4 ----
# last_steps LINE FILE: the last step of each thread that FILE's lines of LINE name, as "tN STEP".
last_steps() {
    { grep -aoE "^$1 t[0-9]+ [0-9]+" "$2" || true; } |
        awk '$3 > last[$2] + 0 { last[$2] = $3 } END { for (t in last) print t, last[t] }' | sort
}

# check_kept WHAT ACKED FOUND: every step a thread was told was committed, in ACKED, is still there,
# or a later one, by FOUND.
check_kept() {
    local what="$1" thread step found
    while read -r thread step; do
        found="$(awk -v t="$thread" '$1 == t { print $2 }' "$3")"
        [[ "${found:-0}" -ge "$step" ]] || fail "$what: $thread's commit $step lost, ${found:-none} found"
    done <"$2"
}

# With several rounds, the first is killed as the guest makes its first files, before any commit
# perhaps. Any other is killed after so many of its threads' commits, spread over the run and short of
# the last. What was committed before the kill must all be there after it.
crash_ops=300
crash_commits=$((4 * crash_ops / 25))
for r in $(seq 1 "$crash_rounds"); do
    img="$work/crash-$r.img"
    make_ext4 "$img"
    fuzz=(/dev/wda --seed "$((1000 + r))" --ops "$crash_ops" --threads 4)
    : >"$out"
    "$fused_bin" --mem 256 --cpus 4 --watchdog 60 "${sandbox_flag[@]}" \
        --disk "$img" -- --ext4-fuzz "${fuzz[@]}" --until-killed >"$out" 2>"$err" &
    pid=$!
    after=$(((r - 1) * (crash_commits - 8) / crash_rounds))
    if [[ "$crash_rounds" -eq 1 ]]; then
        after=$((crash_commits / 4))
    fi
    if [[ "$after" -eq 0 ]]; then
        while ! grep -q "^EXT4-FUZZ-STARTED" "$out"; do
            kill -0 "$pid" 2>/dev/null || fail "ext4-fuzz ended before starting mutations, round=$r"
            sleep 0.01
        done
    fi
    while [[ "$(grep -c "^EXT4-FUZZ-COMMITTED " "$out")" -lt "$after" ]]; do
        kill -0 "$pid" 2>/dev/null || fail "ext4-fuzz ended before commit $after, round=$r"
        sleep 0.01
    done
    kill -9 "$pid" 2>/dev/null || true
    rc=0
    wait "$pid" 2>/dev/null || rc=$?
    [[ "$rc" -eq 137 ]] || fail "ext4-fuzz ended by itself (rc=$rc), round=$r"
    last_steps EXT4-FUZZ-COMMITTED "$out" >"$work/acked"
    [[ "$after" -eq 0 || -s "$work/acked" ]] || fail "no commit read, round=$r"

    # Replay the journal via RW mount + clean unmount.
    expect "ext4-replay after SIGKILL round=$r" "EXT4-REPLAY-OK" 45 2 --disk "$img" -- --ext4-replay /dev/wda
    check_ext4 "$img" "after SIGKILL replay round=$r"
    expect "ext4-fuzz-verify after SIGKILL round=$r" "EXT4-FUZZ-VERIFY-OK " 45 4 \
        --disk "$img:ro" -- --ext4-fuzz-verify "${fuzz[@]}"
    last_steps EXT4-FUZZ-FOUND "$out" >"$work/found"
    check_kept "SIGKILL round=$r" "$work/acked" "$work/found"
    rm -f "$img"
done

# corrupt WHAT KIND-OR-CASE MODE: a guest over the populated image so corrupted, in $rc. Whatever
# the image holds, the guest ends in time, by itself, with no sanitizer's report and no panic.
corrupt() {
    local what="$1" kind="$2" mode="$3" bad="$work/bad.img" disk="$work/bad.img" probe=--ext4-corrupt-rw
    cp --sparse=auto "$base_img" "$bad"
    python3 "$tests/ext4_corrupt.py" "$bad" "$kind"
    if [[ "$mode" == "ro" ]]; then
        disk="$bad:ro"
        probe=--ext4-corrupt
    fi
    rc=0
    guest 15 2 --disk "$disk" -- "$probe" /dev/wda || rc=$?
    rm -f "$bad"
    [[ "$rc" -ne 124 ]] || fail "$what hung past the watchdog"
    ! grep -qE "ERROR: (Address|Thread|UndefinedBehavior)Sanitizer" "$err" || fail "$what: a host sanitizer's report"
    [[ "$rc" -ne 253 ]] || fail "$what panicked the guest kernel"
    [[ "$rc" -le 128 || "$rc" -eq 254 ]] || fail "$what killed the host with signal $((rc - 128))"
}

# ---- Part 4a: One corruption for each check that must refuse it, its checksum right ----
# KIND|MODE|what the kernel says|what the program is told. Some checks only log: a directory's bad
# block is skipped by readdir, and a hash tree not understood is searched block by block.
refused='^EXT4-CORRUPT-REJECTED errno='
if [[ "$corrupt_cases" -gt 0 ]]; then
    while IFS='|' read -r kind mode says told; do
        what="targeted corruption $kind"
        corrupt "$what" "$kind" "$mode"
        [[ "$rc" -eq 0 ]] || fail "$what exited rc=$rc"
        grep -qE "$says" "$out" || fail "$what: the kernel didn't say '$says'"
        grep -qE "$told" "$out" || fail "$what: the program wasn't told '$told'"
    done <<TARGETS
superblock_inodes_per_group|ro|invalid inodes per group|${refused}(22|117)
descriptor_inode_table|ro|Inode table for group .* not in group|${refused}117
descriptor_free_blocks|rw|block bitmap and bg descriptor inconsistent|^EXT4-CORRUPT-SURVIVED
inode_extent_depth|ro|bad header/extent: too large eh_depth|refused=[1-9]
inode_extent_on_superblock|ro|bad header/extent: invalid extent entries|refused=[1-9]
extents_entries|ro|bad header/extent: invalid eh_entries|refused=[1-9]
names_rec_len|ro|bad entry in directory: rec_len is smaller than minimal|^EXT4-CORRUPT-SURVIVED
hash_tree_limit|ro|dx entry: limit [0-9]+ != root limit|^EXT4-CORRUPT-SURVIVED
TARGETS
fi

# ---- Part 4b: Random corruption (host safety & bounded failure), its checksums right in odd cases ----
rejected=0
survived=0
trapped=0
for idx in $(seq 1 "$corrupt_cases"); do
    corrupt "corrupt ext4 case=$idx" "$idx" ro
    if [[ "$rc" -eq 254 ]]; then
        trapped=$((trapped + 1))
    elif [[ "$rc" -ne 0 ]]; then
        fail "corrupt ext4 case=$idx exited rc=$rc"
    elif grep -q "$refused" "$out"; then
        rejected=$((rejected + 1))
    elif grep -q "^EXT4-CORRUPT-SURVIVED " "$out"; then
        survived=$((survived + 1))
    else
        fail "corrupt ext4 case=$idx: neither refused nor walked"
    fi
done

echo "FUSED-EXT4-FUZZ-OK (hostile_ops=$hostile_ops, seeds=[$fuzz_seeds], crash_rounds=$crash_rounds, corrupt=$corrupt_cases [rejected=$rejected survived=$survived trapped=$trapped])"
