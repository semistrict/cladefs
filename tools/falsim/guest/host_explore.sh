#!/bin/sh
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Autonomous Falsim guest script for coverage-guided exploration of a cladefs host node.
# Runs unmodified `cladefsd` (with SanCov + BUGGIFY + probe instrumentation) alongside
# `cladefs-falsim-driver chaos-agent` on port 9100. Survives nemesis cold-restarts and
# temporary bucket partitions without false failures, while immediately reporting any
# cladefsd panic or BUGGIFY VIOLATION straight to `/dev/falsim`.
set -eu

export PATH="/app/bin:/bin:/falsim/tools:/falsim/tools/bin:$PATH"
NODE_NAME="${NODE_NAME:-host}"
DAEMON_MEM_BYTES="${DAEMON_MEM_BYTES:-67108864}"
# What the daemon's memory governor leaves free of the guest's 256 MiB: by default half, which would
# leave the daemon's caches next to nothing, and the host full.
DAEMON_HEADROOM_BYTES="${DAEMON_HEADROOM_BYTES:-16777216}"
# What the disk governor leaves free of the guest's 128 MiB disk: by default min(4 GiB, size/2) =
# half the disk, which leaves `allowance < 1.25 * headroom` (`spare_for_new_backup() == 0`) so
# Peer WAL backups are refused as ENOSPC after the first governor tick.
CLADEFSD_DISK_HEADROOM="${CLADEFSD_DISK_HEADROOM:-10%}"

export CLADEFSD_BUCKET="${CLADEFSD_BUCKET:-s3://cladefs}"
export CLADEFSD_TOKEN="${CLADEFSD_TOKEN:-1}"
if [ -n "${CLADEFS_MASTER_KEY_FILE:-}" ]; then
    unset CLADEFS_MASTER_KEY || true
    mkdir -p "$(dirname "$CLADEFS_MASTER_KEY_FILE")"
    if [ ! -f "$CLADEFS_MASTER_KEY_FILE" ] && [ -n "${CLADEFS_MASTER_KEY_INIT:-}" ]; then
        printf '%s\n' "$CLADEFS_MASTER_KEY_INIT" > "$CLADEFS_MASTER_KEY_FILE"
        chmod 600 "$CLADEFS_MASTER_KEY_FILE"
        sync
    fi
else
    export CLADEFS_MASTER_KEY="${CLADEFS_MASTER_KEY:-0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20}"
fi
export CLADEFSD_GRPC="/run/cladefsd/control.sock"
export CLADEFS_CONFIG="/tmp/cladefsd.toml"
CLADEFSD_PART_CACHE_BYTES="${CLADEFSD_PART_CACHE_BYTES:-8388608}"
export CLADEFS_LOG_LEVEL="${CLADEFS_LOG_LEVEL:-warn}"
export CLADEFS_DISK_PRIVATE_BYTES="${CLADEFS_DISK_PRIVATE_BYTES:-16384}"
export CLADEFS_RSS_SCAN_MS="${CLADEFS_RSS_SCAN_MS:-250}"

export AWS_ACCESS_KEY_ID="${AWS_ACCESS_KEY_ID:-cladefstest}"
export AWS_SECRET_ACCESS_KEY="${AWS_SECRET_ACCESS_KEY:-cladefstestsecret}"
export AWS_REGION="${AWS_REGION:-us-east-1}"
export AWS_DEFAULT_REGION="$AWS_REGION"
export AWS_ENDPOINT="${AWS_ENDPOINT:-http://10.0.0.1:9000}"
export AWS_ALLOW_HTTP="true"
# Bound S3 connect and request timeouts well below `--check-drain-ms` (3000 ms) and the branch's
# 20 s virtual-time budget so an established TCP socket pushed into multi-second Linux RTO backoff
# by a nemesis partition aborts and retries on a fresh socket once the partition heals instead of
# waiting out `bucket_cell::client::Client::DEFAULT.stall` (30 s).
export AWS_CONNECT_TIMEOUT="${AWS_CONNECT_TIMEOUT:-500ms}"
export AWS_TIMEOUT="${AWS_TIMEOUT:-1200ms}"
export SSL_CERT_FILE="/app/peer-tls/ca.crt"

mkdir -p /run/cladefsd /data/cells /data/ephemeral /tmp/logs

# Start chaos-agent immediately so driver can probe HEALTH and panic watchdog runs from t=0.
# Keep SanCov edge coverage focused strictly on the SUT (`cladefsd`, `cladefs-gc`) while keeping
# `/dev/falsim-cov` probes active on harness helpers (`CLADEFS_FALSIM_NO_SANCOV=1`).
CLADEFS_FALSIM_NO_SANCOV=1 cladefs-falsim-driver chaos-agent 0.0.0.0:9100 > /tmp/logs/chaos-agent.log 2>&1 < /dev/null &
AGENT_PID=$!

# Start fast in-process chaos-client agent alongside chaos-agent when installed (board 15730).
if command -v cladefs-chaos-client >/dev/null 2>&1; then
    CLADEFS_FALSIM_NO_SANCOV=1 cladefs-chaos-client agent \
        --listen 0.0.0.0:9101 \
        --control /run/cladefsd/control.sock \
        --vms /run/cladefsd/vms.sock \
        --data-root /data > /tmp/logs/chaos-client.log 2>&1 < /dev/null &
    CHAOS_CLIENT_PID=$!
fi

# Optional concurrent live GC sweeps racing against writers, forks, and crashes.
# Run cladefs-gc as a single persistent --every loop so it registers one SanCov module per host
# instead of re-execing and registering 100+ transient modules per branch.
if [ "${CLADEFS_LIVE_GC:-0}" = "1" ] && command -v cladefs-gc >/dev/null 2>&1; then
    (
        sleep 0.6
        while true; do
            cladefs-gc "$CLADEFSD_BUCKET" --every 0.4 --lease 2 >> /tmp/logs/cladefs-gc.log 2>&1 || true
            if grep -qE "panicked at|BUGGIFY VIOLATION|SIGSEGV|SIGABRT|fatal runtime error|assertion failed" /tmp/logs/cladefs-gc.log 2>/dev/null; then
                LINE=$(grep -m1 -E "panicked at|BUGGIFY VIOLATION|SIGSEGV|SIGABRT|fatal runtime error|assertion failed" /tmp/logs/cladefs-gc.log || true)
                printf 'falsim-sdk 1 always fail cladefs_gc_panic %s: %s\n' "$NODE_NAME" "$LINE" > /dev/falsim 2>/dev/null || true
                echo "CLADEFS_GC_PANIC node=${NODE_NAME} line=${LINE}"
                exit 1
            fi
            sleep 0.4
        done
    ) &
    LIVE_GC_PID=$!
fi

# Keep cladefsd running across transient startup bucket-unreachable retries (e.g. cold restart
# during a nemesis partition), but NEVER hide a panic/signal/BUGGIFY violation!
while true; do
    rm -f /run/cladefsd/vms.sock /run/cladefsd/control.sock
    INIT_EP="${CLADEFSD_INIT_ENDPOINT:-10.0.0.1:9000}"
    INIT_BK="${CLADEFSD_INIT_BUCKET:-cladefs}"
    CLADEFS_FALSIM_NO_SANCOV=1 cladefs-falsim-driver s3-init \
        "$INIT_EP" \
        "$INIT_BK" \
        "$AWS_ACCESS_KEY_ID" \
        "$AWS_SECRET_ACCESS_KEY" \
        "$AWS_REGION" > /dev/null 2>&1 || true

    set +e
    mkdir -p /data/jbod0 /data/jbod1
    cat > /tmp/cladefsd.toml <<TOML
[daemon]
vm_socket = "/run/cladefsd/vms.sock"
control_socket = "/run/cladefsd/control.sock"
token = ${CLADEFSD_TOKEN}
TOML
    if [ -n "${CLADEFSD_EVENTS_POLL_MS:-}" ]; then
        cat >> /tmp/cladefsd.toml <<TOML
events_poll_ms = ${CLADEFSD_EVENTS_POLL_MS}
TOML
    fi
    cat >> /tmp/cladefsd.toml <<TOML

[bucket]
url = "${CLADEFSD_BUCKET}"
TOML
    if [ -n "${CLADEFS_MASTER_KEY_FILE:-}" ]; then
        cat >> /tmp/cladefsd.toml <<TOML

[kms]
master_key_file = "${CLADEFS_MASTER_KEY_FILE}"
TOML
    fi
    cat >> /tmp/cladefsd.toml <<TOML

[memory]
bytes = "${DAEMON_MEM_BYTES}"
headroom = "${DAEMON_HEADROOM_BYTES}"

[disk]
cache_cap = "${CLADEFSD_PART_CACHE_BYTES}"
ephemeral_journal = "/data/ephemeral"
part_cache = true
TOML
    if [ -n "${CLADEFSD_DISK_HEADROOM:-}" ]; then
        cat >> /tmp/cladefsd.toml <<TOML
headroom = "${CLADEFSD_DISK_HEADROOM}"
TOML
    fi
    if [ "${CLADEFSD_USE_TOML:-0}" = "1" ]; then
        JBOD_CAP="${CLADEFSD_JBOD_CAP_MIB:-48}MiB"
        cat >> /tmp/cladefsd.toml <<TOML

[[disks]]
id = "disk-0"
path = "/data/jbod0"
cap = "${JBOD_CAP}"

[[disks]]
id = "disk-1"
path = "/data/jbod1"
cap = "${JBOD_CAP}"
TOML
    else
        cat >> /tmp/cladefsd.toml <<TOML

[[disks]]
id = "disk-0"
path = "/data/cells"
TOML
    fi
    PEERS_TOML=""
    if [ -n "${CLADEFSD_PEERS:-}" ]; then
        _old_ifs="$IFS"
        IFS=','
        for _p in $CLADEFSD_PEERS; do
            [ -n "$_p" ] || continue
            if [ -n "$PEERS_TOML" ]; then
                PEERS_TOML="${PEERS_TOML}, \"${_p}\""
            else
                PEERS_TOML="\"${_p}\""
            fi
        done
        IFS="$_old_ifs"
    fi
    cat >> /tmp/cladefsd.toml <<TOML

[peers]
address = "${CLADEFSD_PEER_ADDRESS}"
peers = [${PEERS_TOML}]
tls_dir = "/app/peer-tls"
TOML
    if [ -n "${CLADEFSD_ZONE:-}" ]; then
        cat >> /tmp/cladefsd.toml <<TOML
zone = "${CLADEFSD_ZONE}"
TOML
    fi
    if [ -n "${CLADEFSD_WAL_RECOVERY_LIMIT:-}" ]; then
        cat >> /tmp/cladefsd.toml <<TOML
wal_recovery_limit = "${CLADEFSD_WAL_RECOVERY_LIMIT}"
TOML
    fi
    export CLADEFS_CONFIG="/tmp/cladefsd.toml"
    if [ -n "${CLADEFSD_NOFILE:-}" ]; then
        (ulimit -n "$CLADEFSD_NOFILE" && exec cladefsd --config /tmp/cladefsd.toml) >> /tmp/logs/cladefsd.log 2>&1 < /dev/null &
    else
        cladefsd --config /tmp/cladefsd.toml >> /tmp/logs/cladefsd.log 2>&1 < /dev/null &
    fi
    CLADEFSD_PID=$!
    echo "$CLADEFSD_PID" > /run/cladefsd/cladefsd.pid
    wait "$CLADEFSD_PID"
    RC=$?
    rm -f /run/cladefsd/cladefsd.pid
    set -e

    if grep -qE "panicked at|BUGGIFY VIOLATION|SIGSEGV|SIGABRT|fatal runtime error|assertion failed" /tmp/logs/cladefsd.log 2>/dev/null; then
        LINE=$(grep -m1 -E "panicked at|BUGGIFY VIOLATION|SIGSEGV|SIGABRT|fatal runtime error|assertion failed" /tmp/logs/cladefsd.log || true)
        printf 'falsim-sdk 1 always fail cladefsd_panic %s: %s\n' "$NODE_NAME" "$LINE" > /dev/falsim 2>/dev/null || true
        echo "CLADEFSD_PANIC node=${NODE_NAME} rc=${RC} line=${LINE}"
        exit 1
    fi
    # A config cladefsd refuses fails every start alike: say so, rather than retry it to the
    # branch's time limit, where it would pass for a hang.
    if grep -q "^Error: in config" /tmp/logs/cladefsd.log 2>/dev/null; then
        LINE=$(grep -m1 "^Error: in config" /tmp/logs/cladefsd.log)
        printf 'falsim-sdk 1 always fail cladefsd_config %s: %s\n' "$NODE_NAME" "$LINE" > /dev/falsim 2>/dev/null || true
        echo "CLADEFSD_CONFIG node=${NODE_NAME} line=${LINE}"
        exit 1
    fi
    WIPED=0
    # A test that kills a pod for good names the daemon it kills. A request another daemon's end
    # finds is dropped, so that it never wipes the disk of one it wasn't for.
    WIPE_PID=$(cat /tmp/pod-wipe-on-crash 2>/dev/null || true)
    rm -f /tmp/pod-wipe-on-crash
    if [ "$WIPE_PID" = "$CLADEFSD_PID" ] && [ "$RC" -eq 137 ]; then
        rm -rf /data/cells /data/ephemeral /data/jbod0 /data/jbod1
        mkdir -p /data/cells /data/ephemeral /data/jbod0 /data/jbod1
        WIPED=1
        printf '%s %s\n' "$RC" "$WIPED" > "/tmp/cladefsd-exit.${CLADEFSD_PID}.tmp"
        mv "/tmp/cladefsd-exit.${CLADEFSD_PID}.tmp" "/tmp/cladefsd-exit.${CLADEFSD_PID}"
        sleep 0.05
        continue
    fi
    if [ -f /tmp/intentional-kill ]; then
        rm -f /tmp/intentional-kill
        printf '%s %s\n' "$RC" "$WIPED" > "/tmp/cladefsd-exit.${CLADEFSD_PID}.tmp"
        mv "/tmp/cladefsd-exit.${CLADEFSD_PID}.tmp" "/tmp/cladefsd-exit.${CLADEFSD_PID}"
        sleep 0.05
        continue
    fi
    if [ -f /tmp/pod-wipe-on-restart ]; then
        rm -f /tmp/pod-wipe-on-restart
        if [ "$RC" -eq 0 ]; then
            rm -rf /data/cells /data/ephemeral /data/jbod0 /data/jbod1
            mkdir -p /data/cells /data/ephemeral /data/jbod0 /data/jbod1
            WIPED=1
        fi
        printf '%s %s\n' "$RC" "$WIPED" > "/tmp/cladefsd-exit.${CLADEFSD_PID}.tmp"
        mv "/tmp/cladefsd-exit.${CLADEFSD_PID}.tmp" "/tmp/cladefsd-exit.${CLADEFSD_PID}"
        sleep 0.05
        continue
    fi
    printf '%s %s\n' "$RC" "$WIPED" > "/tmp/cladefsd-exit.${CLADEFSD_PID}.tmp"
    mv "/tmp/cladefsd-exit.${CLADEFSD_PID}.tmp" "/tmp/cladefsd-exit.${CLADEFSD_PID}"
    if [ "$RC" -ge 128 ]; then
        # Who sent it: the kernel's own word (an OOM kill names its victim and the memory it held).
        KERN=$(busybox dmesg 2>/dev/null | grep -iE "oom|killed process|out of memory" | tail -n 3 | tr '\n' ' ')
        printf 'falsim-sdk 1 always fail cladefsd_signal %s exited with signal rc=%s kernel: %s\n' "$NODE_NAME" "$RC" "${KERN:-none}" > /dev/falsim 2>/dev/null || true
        echo "CLADEFSD_SIGNAL node=${NODE_NAME} rc=${RC} kernel: ${KERN:-none}"
        busybox dmesg 2>/dev/null | tail -n 40 || true
        exit 1
    fi

    # Otherwise bucket wasn't reachable yet (boot race or nemesis partition) or clean SIGTERM drain:
    sleep 0.15
done
