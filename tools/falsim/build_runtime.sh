#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Assemble one application tree for Falsim's read-only /app mount.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$REPO_ROOT"
OUT_DIR="${OUT_DIR:-$REPO_ROOT/target/falsim-artifacts}"
CACHE_DIR="${CACHE_DIR:-$REPO_ROOT/target/falsim-cache}"
FS_TOOLS="$CACHE_DIR/x86_64-fs-tools-v3"
SANCOV="${SANCOV:-0}"
VM="${VM:-0}"
BAZEL_CFG=falsim-x86_64
if [[ "$SANCOV" == 1 ]]; then BAZEL_CFG=falsim-sancov-x86_64; fi
STRIP_CACHE="$CACHE_DIR/stripped-$BAZEL_CFG"
mkdir -p "$OUT_DIR" "$STRIP_CACHE"
STAGE="$(mktemp -d "$OUT_DIR/.runtime.XXXXXX")"
INITRAMFS=""
cleanup() {
    rm -rf "$STAGE" ${INITRAMFS:+"$INITRAMFS"}
}
trap cleanup EXIT

echo "=== Building //:falsim_bins (--config=$BAZEL_CFG) ==="
bazel build --config="$BAZEL_CFG" //:falsim_bins
mapfile -t BINS < <(bazel cquery --config="$BAZEL_CFG" --output=files //:falsim_bins 2>/dev/null)
if [ "${#BINS[@]}" -eq 0 ]; then
    echo "error: bazel cquery listed no files for //:falsim_bins" >&2
    exit 1
fi
if [ "$SANCOV" = "1" ]; then
    for bin in "${BINS[@]}"; do
        if [ "$(basename "$bin")" = cladefsd ]; then
            echo "=== SanCov sections in cladefsd ==="
            readelf -S "$bin" | grep -E 'sancov|falsim' || { echo "error: cladefsd has no SanCov sections" >&2; exit 1; }
        fi
    done
fi

mkdir -p "$STAGE"/{bin,guest,peer-tls}
cp tools/falsim/guest/*.sh "$STAGE/guest/"
cp crates/cladefs/tests/peer-tls/{ca.crt,peer.crt,peer.key} "$STAGE/peer-tls/"
# Keep probes and SanCov counters while caching stripped ELFs by content.
STRIP="$(command -v llvm-strip || command -v strip)"
stage_stripped() {
    local src="$1" dst="$2" key_name="$3" hash cached tmp
    hash="$(sha256sum "$src" | awk '{print $1}')"
    cached="$STRIP_CACHE/${key_name}.${hash}"
    if [ ! -f "$cached" ]; then
        tmp="$cached.$$.tmp"
        "$STRIP" --strip-debug -o "$tmp" "$src"
        mv -f "$tmp" "$cached"
        find "$STRIP_CACHE" -maxdepth 1 -type f -name "${key_name}.*" ! -name "${key_name}.${hash}" -delete 2>/dev/null || true
    fi
    cp "$cached" "$dst"
}

for bin in "${BINS[@]}"; do
    base="$(basename "$bin")"
    if [ "$VM" != 1 ] && [ "$base" = "cladefs-vm-crash" ]; then
        continue
    fi
    stage_stripped "$bin" "$STAGE/bin/$base" "$base"
done
chmod 755 "$STAGE"/bin/*

# Firecracker boots its own initramfs inside the Falsim guest.
if [ "$VM" = 1 ]; then
    echo "=== Building Firecracker and the guest kernel ==="
    bazel build --config=musl-x86_64 //vendor:firecracker
    firecracker="$(bazel cquery --config=musl-x86_64 --output=files //vendor:firecracker 2>/dev/null)"
    vmlinux="$(CLADEFS_GUEST_KERNEL_LOG="$OUT_DIR/guest-kernel.log" "$REPO_ROOT/scripts/guest-kernel.sh")"
    if ! command -v cpio >/dev/null; then
        echo "Install cpio to build the nested guest initramfs" >&2
        exit 1
    fi

    INITRAMFS="$(mktemp -d "$OUT_DIR/.stage-initramfs.XXXXXX")"
    mkdir -p "$INITRAMFS"/{bin,dev,proc,sys,mnt,lib64,usr/lib/x86_64-linux-gnu}
    cp "$STAGE/bin/cladefs-vm-crash" "$INITRAMFS/init"
    cp "$FS_TOOLS/bin/mke2fs" "$INITRAMFS/bin/mke2fs"
    "$FS_TOOLS/lib/ld-linux-x86-64.so.2" --library-path "$FS_TOOLS/lib" --list "$FS_TOOLS/bin/mke2fs" \
        | awk '$2 == "=>" { print $3 }' \
        | xargs -I{} cp {} "$INITRAMFS/usr/lib/x86_64-linux-gnu/"
    cp "$FS_TOOLS/lib/ld-linux-x86-64.so.2" "$INITRAMFS/lib64/"
    # Deterministic mtimes and root ownership so unchanged inputs produce an identical initrd SHA-256
    # and Hotbed can reuse the mounted application tree.
    find "$INITRAMFS" -exec touch -h -d "@0" {} +

    mkdir -p "$STAGE/vm"
    CPIO_REPRO=()
    if cpio --help 2>&1 | grep -q -- '--reproducible'; then
        CPIO_REPRO=(--reproducible)
    fi
    (cd "$INITRAMFS" && find . | LC_ALL=C sort | cpio --quiet "${CPIO_REPRO[@]}" -o -H newc -R 0:0) > "$STAGE/vm/initrd"
    stage_stripped "$vmlinux" "$STAGE/vm/vmlinux" "vmlinux"
    stage_stripped "$firecracker" "$STAGE/bin/firecracker" "firecracker"
    chmod 755 "$STAGE/bin/firecracker"
    ls -lh "$STAGE/vm"
fi

runtime="$OUT_DIR/runtime-$BAZEL_CFG"
if [[ "$VM" == 1 ]]; then runtime="$runtime-vm"; fi
rm -rf "$runtime"
mv "$STAGE" "$runtime"
