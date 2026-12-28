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
# No injected failures, only timing: a disk that failed a commit may lose others it had acknowledged,
# which cladefs-vm-crash takes for a loss.
CLADEFS_REWIND_NO_FAILURES=1 /bin/cladefsd --config /tmp/cladefsd.toml > /tmp/logs/cladefsd.log 2>&1 < /dev/null &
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
CLADEFS_REWIND_NO_SANCOV=1 /bin/cladefs-vm-crash host \
    /run/cladefsd/control.sock /run/cladefsd/vms.sock /vm /run/vm \
    --rounds "${VM_ROUNDS:-3}" --steps "${VM_STEPS:-24}" || rc=$?
[ "$rc" = 0 ] || tail -n 40 /run/vm/firecracker.log /tmp/logs/cladefsd.log >&2
if grep -qE "panicked at|BUGGIFY VIOLATION" /tmp/logs/cladefsd.log; then
    fail cladefsd_panic "$(grep -m1 -E 'panicked at|BUGGIFY VIOLATION' /tmp/logs/cladefsd.log)"
fi
kill -0 "$DAEMON" 2>/dev/null || fail cladefsd_exited "while VMs ran"
exit "$rc"
