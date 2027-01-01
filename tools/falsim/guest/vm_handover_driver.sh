#!/bin/sh
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Multi-host real-VM hand-over driver (Falsim suite `vm_handover`): boots real 2-vCPU Firecracker
# VMs on two nested-KVM cladefsd hosts (`host-a` at 10.0.0.2, `host-b` at 10.0.0.3) backed by a
# shared S3 bucket (`10.0.0.1`), hands the disk cell over across hosts via `CellMove`
# (`AllowCellPreCopy` -> `PreCopyCellHandover` -> `StartCellHandover` -> `ReceiveCellHandover` ->
# `FinishCellHandover`), and checks every acknowledged step after each hand-over and mid-write kill.
set -eu

export PATH="/app/bin:/bin:/falsim/tools:/falsim/tools/bin:$PATH"
export CLADEFS_FALSIM_NO_SANCOV=1

[ -c /dev/falsim ] || { echo "VM_HANDOVER_FATAL: this guest has no /dev/falsim" >&2; exit 1; }
[ -s /dev/falsim-cov ] || { echo "VM_HANDOVER_FATAL: this guest has no /dev/falsim-cov" >&2; exit 1; }

VM_ROUNDS="${VM_ROUNDS:-2}"
VM_STEPS="${VM_STEPS:-12}"
VM_VCPUS="${VM_VCPUS:-2}"
DISK_BYTES=134217728

report_fail() {
    _id="$1"
    _msg="$2"
    printf 'falsim-sdk 1 always fail %s %s\n' "$_id" "$_msg" >> /dev/falsim 2>/dev/null || true
    printf 'VM_HANDOVER_FAIL id=%s msg=%s\n' "$_id" "$_msg" >&2
}

agent_health() {
    printf 'HEALTH\n' | nc -w 2 "$1" 9100 2>/dev/null || true
}

agent_exec() {
    _host="$1"
    _timeout_ms="$2"
    _cmd="$3"
    _nc_w=$(( (_timeout_ms + 4999) / 1000 ))
    [ "$_nc_w" -lt 5 ] && _nc_w=5
    printf 'EXEC %s %s\n' "$_timeout_ms" "$_cmd" | nc -w "$_nc_w" "$_host" 9100 2>/dev/null || true
}

wait_host_ready() {
    _host="$1"
    _tries=0
    while [ "$_tries" -lt 80 ]; do
        _h=$(agent_health "$_host")
        case "$_h" in
            PANIC*)
                report_fail "cladefsd_panic" "host=$_host $_h"
                return 1
                ;;
            OK*)
                return 0
                ;;
        esac
        _tries=$((_tries + 1))
        sleep 0.1
    done
    return 1
}

check_panics() {
    for _h in 10.0.0.2 10.0.0.3; do
        _res=$(agent_health "$_h")
        case "$_res" in
            PANIC*)
                report_fail "cladefsd_panic" "host=$_h $_res"
                return 1
                ;;
        esac
    done
    return 0
}

run_checked() {
    _host="$1"
    _timeout_ms="$2"
    _cmd="$3"
    _out=$(agent_exec "$_host" "$_timeout_ms" "$_cmd")
    _hdr=$(printf '%s\n' "$_out" | head -n 1)
    _body=$(printf '%s\n' "$_out" | tail -n +2)
    case "$_hdr" in
        "RC 0 "*)
            printf '%s\n' "$_body"
            return 0
            ;;
        *)
            printf '%s\n' "$_out" >&2
            return 1
            ;;
    esac
}

# Hand a persistent disk cell over from $1 (src IP) to $2 (dst IP) via CellMove; retries across
# transient nemesis partitions/pauses, aborting cleanly if start succeeded on src and receive failed.
handover_cell() {
    _src="$1"
    _dst="$2"
    _cell="$3"
    _src_tok="$4"
    _dst_tok="$5"
    _src_peer="${_src}:7000"
    _try=0
    while [ "$_try" -lt 6 ]; do
        _try=$((_try + 1))
        check_panics || return 1
        _plan=$(run_checked "$_src" 8000 "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-memory-driver move plan-persistent /run/cladefsd/control.sock $_cell $_src_peer $_src_tok $_dst_tok" | awk 'NF{print $1; exit}') || { sleep 0.25; continue; }
        [ -n "$_plan" ] || { sleep 0.25; continue; }
        # Best-effort pre-copy (may be interrupted by nemesis; start+receive still transfers).
        agent_exec "$_dst" 10000 "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-memory-driver move pre-copy /run/cladefsd/control.sock $_plan" >/dev/null 2>&1 || true
        _quiesced=$(run_checked "$_src" 8000 "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-memory-driver move quiesce /run/cladefsd/control.sock $_plan" | awk 'NF{print $1; exit}') || { sleep 0.25; continue; }
        [ -n "$_quiesced" ] || { sleep 0.25; continue; }
        _offered=$(run_checked "$_src" 10000 "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-memory-driver move start /run/cladefsd/control.sock $_quiesced" | awk 'NF{print $1; exit}') || { sleep 0.25; continue; }
        [ -n "$_offered" ] || { sleep 0.25; continue; }
        if run_checked "$_dst" 15000 "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-memory-driver move receive /run/cladefsd/control.sock $_offered" >/dev/null; then
            # Best-effort finish on source; once receive succeeded, target owns the cell.
            agent_exec "$_src" 8000 "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-memory-driver move finish /run/cladefsd/control.sock $_offered" >/dev/null 2>&1 || true
            return 0
        fi
        # Receive failed (e.g., partition): ask source to abort so we learn whether target moved it.
        _aborted=$(run_checked "$_src" 8000 "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-memory-driver move abort /run/cladefsd/control.sock $_offered" | awk 'NF{print $1; exit}') || true
        if [ "$_aborted" = "MOVED" ]; then
            return 0
        fi
        sleep 0.25
    done
    return 1
}

# Drain and replace a host pod after migrating its VM off: removes the departing host from the
# surviving host's peer list, sends SIGTERM with /tmp/pod-wipe-on-restart so cladefsd drains clean
# and boots a fresh empty-disk pod incarnation, then restores the peer list.
drain_and_replace_pod() {
    _depart="$1"
    _survivor="$2"
    # Remove departing pod from survivor's peer list before terminating it.
    agent_exec "$_survivor" 4000 "cladefsctl --socket /run/cladefsd/control.sock --timeout 3 set-peers ${_survivor}:7000" >/dev/null 2>&1 || true
    # Clean SIGTERM drain + disk wipe on departing pod.
    _drain_out=$(agent_exec "$_depart" 8000 'touch /tmp/pod-wipe-on-restart; PID=$(cat /run/cladefsd/cladefsd.pid 2>/dev/null || true); if [ -n "$PID" ]; then kill -TERM "$PID" 2>/dev/null || true; _i=0; while [ "$_i" -lt 100 ] && kill -0 "$PID" 2>/dev/null; do sleep 0.05; _i=$((_i + 1)); done; if kill -0 "$PID" 2>/dev/null; then rm -f /tmp/pod-wipe-on-restart; echo "DRAIN_TIMEOUT"; exit 1; fi; fi; echo "DRAIN_OK"')
    if printf '%s\n' "$_drain_out" | grep -q "DRAIN_TIMEOUT"; then
        check_panics || return 1
        echo "vm_handover: pod drain on $_depart timed out (likely partitioned); continuing" >&2
        return 0
    fi
    check_panics || return 1
    # Wait for fresh wiped-disk pod incarnation and re-add it to peers.
    if wait_host_ready "$_depart"; then
        agent_exec "$_survivor" 4000 "cladefsctl --socket /run/cladefsd/control.sock --timeout 3 set-peers 10.0.0.2:7000 10.0.0.3:7000" >/dev/null 2>&1 || true
        agent_exec "$_depart" 4000 "cladefsctl --socket /run/cladefsd/control.sock --timeout 3 set-peers 10.0.0.2:7000 10.0.0.3:7000" >/dev/null 2>&1 || true
    fi
    return 0
}

wait_host_ready 10.0.0.2 || { report_fail "vm_handover_host_a_unready" "host-a unready"; exit 1; }
wait_host_ready 10.0.0.3 || { report_fail "vm_handover_host_b_unready" "host-b unready"; exit 1; }

# Ensure work dirs exist on both hosts.
run_checked 10.0.0.2 3000 "mkdir -p /run/vm" >/dev/null
run_checked 10.0.0.3 3000 "mkdir -p /run/vm" >/dev/null

# Create and format the disk cell on host-a BEFORE signaling setup_complete so every branch forks
# from an already-formatted multi-host cluster.
CELL=$(run_checked 10.0.0.2 10000 "cladefsctl --socket /run/cladefsd/control.sock --timeout 5 create $DISK_BYTES" | awk 'NF{print $1; exit}')
[ -n "$CELL" ] || { report_fail "vm_handover_create" "failed to create disk cell on host-a"; exit 1; }

run_checked 10.0.0.2 45000 "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-vm-crash host-round /run/cladefsd/control.sock /run/cladefsd/vms.sock /app/vm /run/vm --cell $CELL --seed 0 --durable 0 --steps 0 --vcpus $VM_VCPUS --format --daemon-log /tmp/logs/cladefsd.log" >/dev/null || {
    report_fail "vm_handover_format" "formatting cell $CELL on host-a failed"
    exit 1
}

printf '%s\n' '{"antithesis_setup":{"status":"complete"}}' >> /dev/falsim 2>/dev/null || true
sleep 0.02

SEED=$(cladefs-vm-crash draw-seed | awk 'NF{print $1; exit}')
[ -n "$SEED" ] || SEED=1

OWNER="10.0.0.2"
OTHER="10.0.0.3"
TOKEN=1
DURABLE=0
MAY_LOSE=0

_r=1
while [ "$_r" -le "$VM_ROUNDS" ]; do
    check_panics || exit 1
    _extra=""
    [ "$MAY_LOSE" = "1" ] && _extra="$_extra --may-lose"
    # Kill mid-write on odd rounds, cleanly stop on even rounds before handing over.
    if [ $(( _r % 2 )) -eq 1 ]; then
        _extra="$_extra --kill"
    fi
    _res=$(run_checked "$OWNER" 45000 "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-vm-crash host-round /run/cladefsd/control.sock /run/cladefsd/vms.sock /app/vm /run/vm --cell $CELL --seed $SEED --durable $DURABLE --steps $VM_STEPS --vcpus $VM_VCPUS --daemon-log /tmp/logs/cladefsd.log $_extra") || {
        check_panics || exit 1
        report_fail "vm_handover_round" "round=$_r owner=$OWNER cell=$CELL durable=$DURABLE failed"
        exit 1
    }
    _line=$(printf '%s\n' "$_res" | grep 'VM_ROUND_RESULT' | tail -n 1 || true)
    [ -n "$_line" ] || { report_fail "vm_handover_parse" "missing VM_ROUND_RESULT on round $_r"; exit 1; }
    DURABLE=$(printf '%s\n' "$_line" | sed -n 's/.*durable=\([0-9][0-9]*\).*/\1/p')
    MAY_LOSE=$(printf '%s\n' "$_line" | sed -n 's/.*disk_failed=\([0-9][0-9]*\).*/\1/p')

    _next_token=$((TOKEN + 1))
    if handover_cell "$OWNER" "$OTHER" "$CELL" "$TOKEN" "$_next_token"; then
        touch /tmp/handover-received
        TOKEN="$_next_token"
        _old_owner="$OWNER"
        OWNER="$OTHER"
        OTHER="$_old_owner"
        # Exercise Kubernetes-style pod termination + wiped-disk replacement on the evacuated host.
        drain_and_replace_pod "$_old_owner" "$OWNER" || exit 1
    else
        # If nemesis kept the cluster partitioned across all retries, keep verifying on current owner.
        echo "vm_handover: round $_r handover skipped after retries (partitioned); continuing on $OWNER" >&2
    fi
    _r=$((_r + 1))
done

# Final verification VM round on the new owner (steps=0: mount, verify every step, clean reboot).
check_panics || exit 1
_extra=""
[ "$MAY_LOSE" = "1" ] && _extra="--may-lose"
run_checked "$OWNER" 45000 "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-vm-crash host-round /run/cladefsd/control.sock /run/cladefsd/vms.sock /app/vm /run/vm --cell $CELL --seed $SEED --durable $DURABLE --steps 0 --vcpus $VM_VCPUS --daemon-log /tmp/logs/cladefsd.log $_extra" >/dev/null || {
    check_panics || exit 1
    report_fail "vm_handover_final_check" "final check on $OWNER cell=$CELL durable=$DURABLE failed"
    exit 1
}

check_panics || exit 1
echo "VM_HANDOVER_OK cell=$CELL durable=$DURABLE owner=$OWNER rounds=$VM_ROUNDS"
exit 0
