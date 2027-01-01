#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

# One of a host's [[disks]] is read-only as its daemon starts again, as ext4 leaves one whose journal
# it aborted: the daemon serves, and the cells of its other disk open. Each case has two ext4
# filesystems of its own on loop devices, a cell on each, and the real cladefsd, stopped and started
# once the case did what it does to disk 1:
#
#   writable      nothing: the control, in which disk 1's cell opens too
#   remount       mount -o remount,ro
#   fs-error      an error ext4 finds itself (trigger_fs_error), mounted errors=remount-ro
#   no-peer-wal   as remount, disk 1's peer-wal/ removed first
#   part-cache    as remount, with [disk].part_cache
#   alias         as remount, disk 1 configured a second time by a symlink: the daemon refuses that
#
# Usage, as root: readonly-disk.sh CLADEFSD CLADEFSCTL [CASE...], each case once at most. Exits 1 if
# any case fails.
set -euo pipefail

(( EUID == 0 )) || { echo "$0: loop devices and mounts need root" >&2; exit 2; }
(( $# >= 2 )) || { echo "usage: $0 CLADEFSD CLADEFSCTL [CASE...]" >&2; exit 2; }
cladefsd=$(realpath "$1") cladefsctl=$(realpath "$2")
shift 2
cases=" writable remount fs-error no-peer-wal part-cache alias "
# shellcheck disable=SC2086 # Its words are the cases.
(( $# )) || set -- $cases
# Before any is a directory's name, or has anything mounted there.
seen=" "
for case in "$@"; do
    [[ $case =~ ^[a-z-]+$ && $cases == *" $case "* ]] || { echo "$0: no case $case" >&2; exit 2; }
    [[ $seen != *" $case "* ]] || { echo "$0: $case twice" >&2; exit 2; }
    seen+="$case "
done
export CLADEFS_MASTER_KEY=000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f
unset CLADEFS_CONFIG CLADEFSD_TOKEN
top=$(mktemp -d /tmp/readonly-disk.XXXXXX)
daemon=

stop() {
    [[ -n $daemon ]] || return 0
    kill -TERM "$daemon" 2> /dev/null || true
    wait "$daemon" 2> /dev/null || true
    daemon=
}

cleanup() {
    stop
    for mounted in "$top"/*/disk[01]; do
        if mountpoint -q "$mounted"; then umount "$mounted" || umount -l "$mounted"; fi
    done
    rm -rf "$top"
}
trap cleanup EXIT

ctl() { "$cladefsctl" --socket "$dir/control.sock" --timeout 30 "$@"; }

# start LOG: starts the daemon, and returns once it answers its control API; 1 if it exits, or
# doesn't within a minute.
start() {
    rm -f "$dir/control.sock"
    "$cladefsd" --config "$dir/cladefs.toml" > "$1" 2>&1 &
    daemon=$!
    for _ in $(seq 600); do
        if ! kill -0 "$daemon" 2> /dev/null; then
            local status=0
            wait "$daemon" || status=$?
            daemon=
            echo "  cladefsd exited with status $status"
            return 1
        fi
        if [[ -S $dir/control.sock ]] && ctl disks > "$dir/disks" 2>&1; then return 0; fi
        sleep 0.1
    done
    echo "  cladefsd serves nothing after a minute"
    return 1
}

# disk_of CELL: the disks that have a directory of it.
disk_of() {
    local id=${1#*/}
    find "$dir"/disk0/cells "$dir"/disk1/cells -mindepth 2 -maxdepth 2 -name "*$id.*" \
        | sed "s|$dir/\(disk.\)/.*|\1|" | sort -u | tr '\n' ' '
}

run_case() {
    local case=$1 part_cache=false
    dir=$top/$case
    mkdir -p "$dir"/{disk0,disk1,bucket,tenants}
    [[ $case != part-cache ]] || part_cache=true
    local disk
    for disk in disk0 disk1; do
        truncate -s 2G "$dir/$disk.img"
        mkfs.ext4 -q -F "$dir/$disk.img"
        mount -o loop,errors=remount-ro "$dir/$disk.img" "$dir/$disk"
    done
    cat > "$dir/cladefs.toml" <<TOML
[daemon]
vm_socket = "$dir/vms.sock"
control_socket = "$dir/control.sock"
tenants_dir = "$dir/tenants"
token = 1
[bucket]
url = "file://$dir/bucket"
[disk]
headroom = 0
part_cache = $part_cache
[[disks]]
id = "disk0"
path = "$dir/disk0"
[[disks]]
id = "disk1"
path = "$dir/disk1"
TOML
    "$cladefsctl" format-bucket "file://$dir/bucket" > /dev/null
    start "$dir/first.log" || { tail -n 20 "$dir/first.log"; echo "  SETUP FAILED"; return 2; }

    # A cell on each disk, the other not taking new ones meanwhile, and a commit in each.
    local cell0 cell1
    ctl set-disk disk1 --placement drain > /dev/null
    cell0=$(ctl create 16777216)
    ctl set-disk disk1 --placement read_write > /dev/null
    ctl set-disk disk0 --placement drain > /dev/null
    cell1=$(ctl create 16777216)
    ctl version "$cell0" > /dev/null
    ctl version "$cell1" > /dev/null
    if [[ $(disk_of "$cell0") != "disk0 " || $(disk_of "$cell1") != "disk1 " ]]; then
        echo "  SETUP FAILED: $cell0 on $(disk_of "$cell0"), $cell1 on $(disk_of "$cell1")"
        return 2
    fi
    stop
    echo "  after the first boot, disk1 has: $(cd "$dir/disk1" && echo *)"

    case $case in
        writable) ;;
        remount | part-cache | alias) mount -o remount,ro "$dir/disk1" ;;
        no-peer-wal)
            rm -r "$dir/disk1/peer-wal"
            mount -o remount,ro "$dir/disk1"
            ;;
        fs-error)
            local device
            device=$(basename "$(findmnt -n -o SOURCE "$dir/disk1")")
            echo 1 > "/sys/fs/ext4/$device/trigger_fs_error"
            ;;
    esac
    if [[ $case == alias ]]; then
        ln -s disk1 "$dir/alias"
        printf '[[disks]]\nid = "alias"\npath = "%s"\n' "$dir/alias" >> "$dir/cladefs.toml"
    fi
    echo "  disk1 is mounted $(findmnt -n -o OPTIONS "$dir/disk1")"
    local said
    if said=$(touch "$dir/disk1/probe" 2>&1); then
        rm "$dir/disk1/probe"
        [[ $case == writable ]] || { echo "  SETUP FAILED: disk1 is writable"; return 2; }
    else
        echo "  a write to disk1: ${said##*: }"
        [[ $case != writable ]] || { echo "  SETUP FAILED: disk1 is read-only"; return 2; }
    fi

    local failed=0
    if [[ $case == alias ]]; then
        if start "$dir/second.log"; then
            echo "  FAILED: cladefsd serves with one disk configured twice"
            failed=1
        elif ! grep -q 'the directory of disk disk1' "$dir/second.log"; then
            echo "  FAILED: cladefsd doesn't say that one disk is configured twice:"
            tail -n 5 "$dir/second.log" | sed 's/^/    /'
            failed=1
        fi
    elif start "$dir/second.log"; then
        echo "  cladefsd serves; its disks:"
        grep -E '\.(id|state) ' "$dir/disks" | sed 's/^/    /'
        if said=$(ctl version "$cell0" 2>&1); then
            echo "  disk 0's cell opens: version $said"
        else
            echo "  FAILED: disk 0's cell doesn't open: $said"
            failed=1
        fi
        # Of a disk read-only, said and not held to anything.
        if said=$(ctl version "$cell1" 2>&1); then
            echo "  disk 1's cell opens: version $said"
        else
            echo "  disk 1's cell doesn't open: $said"
            [[ $case != writable ]] || failed=1
        fi
    else
        echo "  FAILED: cladefsd doesn't start with disk 1 read-only; it says:"
        grep -v ' INFO\|"INFO"' "$dir/second.log" | tail -n 5 | sed 's/^/    /'
        failed=1
        if command -v strace > /dev/null; then
            echo "  its first calls that fail with EROFS:"
            timeout 60 strace -f -Z -e trace=%file,ftruncate,fallocate,write,pwrite64 \
                -o "$dir/strace" "$cladefsd" --config "$dir/cladefs.toml" > /dev/null 2>&1 || true
            { grep EROFS "$dir/strace" || echo "none seen"; } | head -n 3 | sed 's/^/    /'
        fi
    fi
    stop
    return "$failed"
}

failures=0
for case in "$@"; do
    echo "== $case"
    # Not under `if`, which would have `set -e` ignored in it.
    set +e
    (set -e; trap stop EXIT; run_case "$case")
    status=$?
    set -e
    if (( status == 0 )); then
        echo "  PASS $case"
    else
        echo "  FAIL $case (status $status)"
        failures=$((failures + 1))
    fi
done
echo "$failures of $# cases failed"
(( failures == 0 ))
