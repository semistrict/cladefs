#!/bin/sh
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Falsim guest script for a node with nested KVM that runs real VMs: cladefsd, on a bucket in a
# local directory, and cladefs-vm-crash, which boots Firecracker on it, kills it and checks what the
# disk kept. The node ends as cladefs-vm-crash does.
set -eu

export PATH="/bin:/falsim/tools:/falsim/tools/bin:$PATH"
export CLADEFS_MASTER_KEY="0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20"
export CLADEFS_DISK_PRIVATE_BYTES="${CLADEFS_DISK_PRIVATE_BYTES:-16384}"
export CLADEFS_LOG_LEVEL="${CLADEFS_LOG_LEVEL:-info}"

[ -c /dev/falsim ] || { echo "VM_HOST_FATAL: this node has no /dev/falsim" >&2; exit 1; }
[ -s /dev/falsim-cov ] || { echo "VM_HOST_FATAL: this node has no /dev/falsim-cov" >&2; exit 1; }

fail() {
    printf 'falsim-sdk 1 always fail %s %s\n' "$1" "$2" > /dev/falsim
    echo "VM_HOST_FAILED $1 $2" >&2
    tail -n 40 /tmp/logs/cladefsd.log >&2
    exit 1
}

# What the daemon's memory governor leaves free of the node's memory: by default half, which its VMs
# and its bucket's directory would have it take from its caches.
DAEMON_HEADROOM_BYTES="${DAEMON_HEADROOM_BYTES:-16777216}"

mkdir -p /run/cladefsd /run/vm /data/cells /data/bucket /tmp/logs
[ -c /dev/kvm ] || fail vm_host "this node has no /dev/kvm: is nested_kvm on?"

# Attach kernel eBPF detectors once before starting cladefsd and Firecracker so every snapshot
# rewind in vm_crash keeps KVM/UFFD/MMU-notifier and ext4 detectors attached in guest RAM.
if [ "${CLADEFS_EBPF_DISABLE:-0}" != "1" ] && [ -x /bin/cladefs-falsim-ebpf ] && [ -f /lib/cladefs_detectors.bpf.o ]; then
    rm -f /run/falsim-ebpf.ready
    CLADEFS_FALSIM_NO_SANCOV=1 /bin/cladefs-falsim-ebpf \
        --obj /lib/cladefs_detectors.bpf.o \
        --ready /run/falsim-ebpf.ready \
        --fail-kvm-retry-storm > /tmp/logs/falsim-ebpf.log 2>&1 < /dev/null &
    EBPF_PID=$!
    _ebpf_tries=0
    while [ ! -f /run/falsim-ebpf.ready ] && [ "$_ebpf_tries" -lt 100 ]; do
        kill -0 "$EBPF_PID" 2>/dev/null || break
        _ebpf_tries=$((_ebpf_tries + 1))
        sleep 0.05
    done
    if [ ! -f /run/falsim-ebpf.ready ]; then
        echo "WARN: cladefs-falsim-ebpf did not become ready on vm-host:" >&2
        cat /tmp/logs/falsim-ebpf.log >&2 || true
    fi
fi

cat > /tmp/cladefsd.toml <<TOML
[daemon]
vm_socket = "/run/cladefsd/vms.sock"
control_socket = "/run/cladefsd/control.sock"
token = 1

[bucket]
url = "file:///data/bucket"

[memory]
bytes = "${DAEMON_MEM_BYTES:-67108864}"
headroom = "${DAEMON_HEADROOM_BYTES}"

[disk]
cache_cap = "8388608"
part_cache = true

[[disks]]
id = "disk-0"
path = "/data/cells"
TOML
/bin/cladefsctl format-bucket file:///data/bucket
# Run cladefsd with injected failures enabled (board #19967): cladefs-vm-crash detects when a
# round's disk failed and checks that the disk holds a valid ordered prefix of acknowledged steps.
/bin/cladefsd --config /tmp/cladefsd.toml > /tmp/logs/cladefsd.log 2>&1 < /dev/null &
DAEMON=$!
tries=0
until /bin/cladefsctl --socket /run/cladefsd/control.sock cells > /dev/null 2>&1; do
    kill -0 "$DAEMON" 2>/dev/null || fail cladefsd_exited "before it served"
    tries=$((tries + 1))
    [ "$tries" -lt 200 ] || fail cladefsd_unready "after $tries tries"
    sleep 0.05
done

rc=0
# Edge coverage is the daemon's, not the harness's; its probes count all the same.
CLADEFS_FALSIM_NO_SANCOV=1 /bin/cladefs-vm-crash host \
    /run/cladefsd/control.sock /run/cladefsd/vms.sock /vm /run/vm \
    --rounds "${VM_ROUNDS:-3}" --steps "${VM_STEPS:-24}" \
    --vcpus "${VM_VCPUS:-2}" --daemon-log /tmp/logs/cladefsd.log || rc=$?
[ "$rc" = 0 ] || tail -n 40 /run/vm/firecracker.log /tmp/logs/cladefsd.log >&2
if grep -qE "panicked at|BUGGIFY VIOLATION" /tmp/logs/cladefsd.log; then
    fail cladefsd_panic "$(grep -m1 -E 'panicked at|BUGGIFY VIOLATION' /tmp/logs/cladefsd.log)"
fi
kill -0 "$DAEMON" 2>/dev/null || fail cladefsd_exited "while VMs ran"
exit "$rc"
