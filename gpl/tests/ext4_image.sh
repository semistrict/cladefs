# SPDX-License-Identifier: GPL-2.0 OR BSD-3-Clause
# Copyright 2026 The cladefs Authors. All rights reserved.
#
# Sourced by the fused guest's tests: ext4 images made and checked with the host's e2fsprogs.

e2fs_tool() {
    PATH="$PATH:/usr/sbin:/sbin" command -v "$1" || {
        echo "missing $1 (e2fsprogs)" >&2
        exit 1
    }
}
mke2fs="$(e2fs_tool mke2fs)"
e2fsck="$(e2fs_tool e2fsck)"

# An ext4 laid out as a disk's is (crates/ext4_layout).
make_ext4() {
    truncate -s 320M "$1"
    "$mke2fs" -q -F -t ext4 -b 4096 -i 16384 -O ^inline_data -G 16384 \
        -E lazy_itable_init=0,lazy_journal_init=0,packed_meta_blocks=1 "$1"
}

# Everything ext4 keeps of the image agrees: nothing is left for a repair to do.
check_ext4() {
    local image="$1" what="$2" log
    if ! log="$("$e2fsck" -fn "$image" 2>&1)"; then
        printf 'FAILED: e2fsck -fn %s\n%s\n' "$what" "$log" >&2
        exit 1
    fi
}
