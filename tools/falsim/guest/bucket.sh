#!/bin/sh
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Falsim guest script for the S3 bucket node: cladefs-falsim-s3, crash-persisted, with BUGGIFY faults.
set -eu

export PATH="/app/bin:/bin:/falsim/tools:/falsim/tools/bin:$PATH"
BUCKET_IP="${BUCKET_IP:-10.0.0.1}"
BUCKET_PORT="${BUCKET_PORT:-9000}"
BUCKET_NAME="${BUCKET_NAME:-cladefs}"
export AWS_ACCESS_KEY_ID="${AWS_ACCESS_KEY_ID:-cladefstest}"
export AWS_SECRET_ACCESS_KEY="${AWS_SECRET_ACCESS_KEY:-cladefstestsecret}"
export AWS_REGION="${AWS_REGION:-us-east-1}"
export AWS_DEFAULT_REGION="$AWS_REGION"
export AWS_ENDPOINT="http://${BUCKET_IP}:${BUCKET_PORT}"
export AWS_ALLOW_HTTP="true"
export SSL_CERT_FILE="/app/peer-tls/ca.crt"
export CLADEFS_MASTER_KEY="${CLADEFS_MASTER_KEY:-0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20}"

mkdir -p /tmp/s3-logs /data/s3
LOG_FILE="/tmp/s3-logs/cladefs-falsim-s3.log"

# When BUCKET_STORAGE=14 is requested on a fresh primary bucket, bootstrap storage-14 metadata and
# layout-46 identity/registry over loopback BEFORE exposing 0.0.0.0:9000 so racing hosts cannot
# auto-format the empty bucket at storage 15 first. Fail hard if seeding or formatting fails so
# `.v14-seeded` is never written unless the bucket is confirmed at storage 14.
if [ "${BUCKET_ROLE:-primary}" = "primary" ] && [ "${BUCKET_STORAGE:-}" = "14" ] && [ ! -f /data/s3/.v14-seeded ]; then
    command -v cladefs-chaos-client >/dev/null 2>&1 || { echo "BUCKET_V14_FATAL: cladefs-chaos-client missing" >&2; exit 1; }
    cladefs-falsim-s3 --listen "127.0.0.1:${BUCKET_PORT}" --data-dir /data/s3 --bucket "$BUCKET_NAME" > /tmp/s3-logs/init-s3.log 2>&1 < /dev/null &
    INIT_S3_PID=$!
    trap 'kill "$INIT_S3_PID" 2>/dev/null || true' EXIT
    cladefs-falsim-driver s3-init \
        "127.0.0.1:${BUCKET_PORT}" \
        "$BUCKET_NAME" \
        "$AWS_ACCESS_KEY_ID" \
        "$AWS_SECRET_ACCESS_KEY" \
        "$AWS_REGION"
    SEED_OUT=$(AWS_ENDPOINT="http://127.0.0.1:${BUCKET_PORT}" cladefs-chaos-client seed-storage14 "s3://${BUCKET_NAME}" 2>&1)
    echo "BUCKET_SEEDED_V14=$SEED_OUT"
    FMT_OUT=$(AWS_ENDPOINT="http://127.0.0.1:${BUCKET_PORT}" cladefsctl format-bucket "s3://${BUCKET_NAME}" --endpoint "http://${BUCKET_IP}:${BUCKET_PORT}" 2>&1)
    echo "BUCKET_FORMATTED_V14=$FMT_OUT"
    kill "$INIT_S3_PID" 2>/dev/null || true
    wait "$INIT_S3_PID" 2>/dev/null || true
    trap - EXIT
    touch /data/s3/.v14-seeded
    sync
fi
set -- --listen "0.0.0.0:${BUCKET_PORT}" --data-dir /data/s3 --bucket "$BUCKET_NAME"
for EXTRA in ${EXTRA_BUCKETS:-}; do
    set -- "$@" --bucket "$EXTRA"
done
if [ "${S3_FAULTS:-1}" = "1" ]; then
    set -- "$@" --faults
fi
if [ "${S3_NO_SYNC:-0}" = "1" ]; then
    set -- "$@" --no-sync
fi
cladefs-falsim-s3 "$@" > "$LOG_FILE" 2>&1 < /dev/null &
S3_PID=$!

# Wait for S3 server readiness and ensure the S3 bucket exists.
cladefs-falsim-driver s3-init \
    "${BUCKET_IP}:${BUCKET_PORT}" \
    "$BUCKET_NAME" \
    "$AWS_ACCESS_KEY_ID" \
    "$AWS_SECRET_ACCESS_KEY" \
    "$AWS_REGION"

# Optional chaos-agent on bucket node (for pre-MAC S3 object tamper nemesis).
if [ "${BUCKET_AGENT:-0}" = "1" ]; then
    cladefs-falsim-driver chaos-agent 0.0.0.0:9100 > /tmp/s3-logs/bucket-agent.log 2>&1 < /dev/null &
fi

# Format bucket on first boot unless this is a secondary bucket node registered by primary.
if [ "${BUCKET_ROLE:-primary}" = "primary" ]; then
    if FMT_OUT=$(cladefsctl format-bucket "s3://${BUCKET_NAME}" --endpoint "http://${BUCKET_IP}:${BUCKET_PORT}" 2>&1); then
        echo "BUCKET_FORMATTED=$FMT_OUT"
    else
        echo "BUCKET_FORMAT_NOTE=$FMT_OUT"
    fi

    # Optional extra buckets on the same S3 server.
    for EXTRA in ${EXTRA_BUCKETS:-}; do
        cladefs-falsim-driver s3-init \
            "${BUCKET_IP}:${BUCKET_PORT}" \
            "$EXTRA" \
            "$AWS_ACCESS_KEY_ID" \
            "$AWS_SECRET_ACCESS_KEY" \
            "$AWS_REGION"
        if ADD_OUT=$(cladefsctl add-bucket "s3://${BUCKET_NAME}" "s3://${EXTRA}" 2>&1); then
            echo "BUCKET_ADDED name=${EXTRA} out=${ADD_OUT}"
        else
            echo "BUCKET_ADD_NOTE name=${EXTRA} out=${ADD_OUT}"
        fi
    done

    # Optional independent secondary S3 server (format: NAME@HOST:PORT).
    if [ -n "${REMOTE_BUCKET_SPEC:-}" ]; then
        RNAME="${REMOTE_BUCKET_SPEC%%@*}"
        RADDR="${REMOTE_BUCKET_SPEC#*@}"
        cladefs-falsim-driver s3-init \
            "$RADDR" \
            "$RNAME" \
            "$AWS_ACCESS_KEY_ID" \
            "$AWS_SECRET_ACCESS_KEY" \
            "$AWS_REGION"
        if ADD_OUT=$(cladefsctl add-bucket "s3://${BUCKET_NAME}" "s3://${RNAME}" --endpoint "http://${RADDR}" 2>&1); then
            echo "REMOTE_BUCKET_ADDED name=${RNAME} ep=${RADDR} out=${ADD_OUT}"
        else
            echo "REMOTE_BUCKET_ADD_NOTE name=${RNAME} ep=${RADDR} out=${ADD_OUT}"
        fi
    fi
fi

echo "BUCKET_READY ip=${BUCKET_IP} port=${BUCKET_PORT} pid=${S3_PID}"

# Keep service alive (and surface the server's log if it exits unexpectedly).
RC=0
wait "$S3_PID" || RC=$?
if [ "$RC" -ne 0 ]; then
    # No cell can be read without it: say so, or the branch looks like one of a cell that is stuck.
    KERN=$(busybox dmesg 2>/dev/null | grep -iE "oom|killed process|out of memory" | tail -n 3 | tr '\n' ' ')
    LAST=$(tail -n 2 "$LOG_FILE" 2>/dev/null | tr '\n' ' ')
    printf 'falsim-sdk 1 always fail bucket_s3_exited rc=%s kernel: %s log: %s\n' "$RC" "${KERN:-none}" "$LAST" > /dev/falsim 2>/dev/null || true
    echo "S3_EXITED_ERROR rc=$RC kernel: ${KERN:-none}"
    cat "$LOG_FILE" || true
    exit 1
fi
