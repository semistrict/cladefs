#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

# Run, on this Linux x86-64 KVM host, the checks whose outcome can depend on its CPU's vendor, and
# fail unless the vendor is the one named: production runs on Intel, and CI's runners and the usual
# test hosts are AMD, so a pass that doesn't say where it ran says nothing about production.
#
#   scripts/test-cpu.sh intel|amd [PART...]     (default: every part)
#
# The parts, and what in each is the CPU's own:
# - unit: the workspace's unit tests (scripts/test.sh's part). The encryption's, checksums' and
#   compression's libraries pick their instructions as they run (AES-NI or VAES, PCLMULQDQ,
#   AVX-512). Run here and now, never a pass from Bazel's cache or another node's CPU
#   (CLADEFS_TEST_HERE).
# - firecracker: every test of the VMM's (scripts/test.sh's part, with CLADEFS_FIRECRACKER_TESTS=all),
#   its CPU templates', CPUID's and MSRs' among them, which upstream writes per vendor.
# - guest, or guest:K/N, the Kth of N shares of it: the nightly guest suite as nightly.yml runs it,
#   Firecracker jailed under its seccomp filter, cells in S3. KVM's second stage (EPT or NPT), its
#   dirty logging and interrupts, and what the guest kernel does for the vendor's CPUs at boot.
#
# Left out, as no CPU's vendor changes what they find: the simulations and models (madsim, Shuttle,
# loom, Stateright), clippy, the scripts' and Go's tests, and the sanitizer guest kernels' suites
# (KASAN, KCSAN). For one of those, CLADEFS_GUEST_KERNEL_BUILD=KIND has the guest part boot that
# kernel (scripts/guest-kernel.sh's kinds).
#
# Each part's log and the guest cases' results go in CLADEFS_CPU_RESULTS (default: a new directory
# in /var/tmp), with the CPU they ran on in cpu.txt. Every part runs, whatever failed before it.
# On hotbed, scripts/intel-checks.py rents an Intel node and runs this there.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)

usage() {
    echo "usage: scripts/test-cpu.sh intel|amd [unit|firecracker|guest|guest:K/N ...]" >&2
    exit 2
}
case ${1:-} in
    intel) want=GenuineIntel ;;
    amd) want=AuthenticAMD ;;
    *) usage ;;
esac
shift
parts=("$@")
(( ${#parts[@]} )) || parts=(unit firecracker guest)
for part in "${parts[@]}"; do
    [[ $part =~ ^(unit|firecracker|guest|guest:[1-9][0-9]*/[1-9][0-9]*)$ ]] || usage
done

# CLADEFS_CPUINFO names the file that says this host's CPU, for the tests.
cpuinfo=${CLADEFS_CPUINFO:-/proc/cpuinfo}
cpu_field() { # NAME: the first CPU's
    sed -n "/^$1[[:space:]]*:/{s/^[^:]*: *//p;q;}" "$cpuinfo"
}
vendor=$(cpu_field vendor_id)
if [[ $vendor != "$want" ]]; then
    echo "test-cpu.sh: this host's CPU is ${vendor:-of no x86 vendor}, not $want" >&2
    exit 2
fi

# scripts/test.sh leaves out the VMM's tests that need KVM where it can't have it.
if [[ " ${parts[*]}" != " unit" && ! ( -r /dev/kvm && -w /dev/kvm ) ]]; then
    echo "test-cpu.sh: ${parts[*]} need read and write access to /dev/kvm" >&2
    exit 2
fi

results=${CLADEFS_CPU_RESULTS:-$(mktemp -d /var/tmp/cladefs-cpu.XXXXXX)}
mkdir -p "$results"
results=$(cd "$results" && pwd)
# Reachable by the jailed VMs' user, who writes its sockets in tmp.
chmod 755 "$results"
mkdir -p "$results/tmp"
chmod 1777 "$results/tmp"
printf '%s\n' "vendor_id $vendor" "family $(cpu_field 'cpu family') model $(cpu_field model)" \
    "model name $(cpu_field 'model name')" "kernel $(uname -r)" | tee "$results/cpu.txt"

guest() { # [K/N]
    local shard=("${@/#/--shard=}") kernel
    local kind=${CLADEFS_GUEST_KERNEL_BUILD:-release}
    # Built as this user, then run as root, as podman and the jailer need.
    CLADEFS_E2E_BUILD_ONLY="$results/artifacts" "$root/scripts/test-e2e.sh" &&
        kernel=$("$root/scripts/guest-kernel.sh" "$kind") &&
        sudo --preserve-env env "PATH=$PATH" "HOME=$HOME" "TMPDIR=$results/tmp" \
            "CLADEFS_E2E_PREBUILT=$results/artifacts" "CLADEFS_GUEST_KERNEL=$kernel" \
            "CLADEFS_GUEST_KERNEL_BUILD=$kind" \
            CLADEFS_FIRECRACKER_JAIL=1 CLADEFS_FIRECRACKER_SECCOMP=real \
            "CLADEFS_E2E_RESULTS=$results/guest" \
            "$root/scripts/test-e2e-rustfs.sh" --tag nightly ${shard[@]+"${shard[@]}"}
}

failed=()
for part in "${parts[@]}"; do
    echo "=== $part ($vendor)"
    log=$results/${part//[:\/]/-}.log
    started=$SECONDS status=0
    case $part in
        unit) CLADEFS_TEST_HERE=1 CLADEFS_TEST_PARTS=unit "$root/scripts/test.sh" ;;
        firecracker) CLADEFS_FIRECRACKER_TESTS=all CLADEFS_TEST_PARTS=firecracker "$root/scripts/test.sh" ;;
        guest) guest ;;
        guest:*) guest "${part#guest:}" ;;
    esac 2>&1 | tee "$log" || status=$?
    if (( status )); then
        failed+=("$part")
        echo "=== $part: failed ($status) after $(( SECONDS - started )) s"
    else
        echo "=== $part: passed in $(( SECONDS - started )) s"
    fi
done
# What the parts said, but for the cells, images and artifacts: to bring back from a rented node.
# As root, whose the guests' files are, some in directories no one else may read.
as_root() { if (( EUID == 0 )); then "$@"; else sudo -n "$@"; fi; }
# shellcheck disable=SC2016 # $1 is the inner shell's
as_root bash -c 'set -o pipefail; cd "$1" && find . \( -name tmp -o -name artifacts \) -prune -o \
    \( -name "*.txt" -o -name "*.log" -o -name "*.json" \) -type f -print0 |
    tar --null -T - -czf logs.tar.gz' _ "$results" ||
    echo "test-cpu.sh: logs.tar.gz is missing or not whole" >&2
if (( ${#failed[@]} )); then
    echo "test-cpu.sh: failed on $vendor: ${failed[*]} (logs in $results)" >&2
    exit 1
fi
echo "test-cpu.sh: passed on $vendor: ${parts[*]} (logs in $results)"
