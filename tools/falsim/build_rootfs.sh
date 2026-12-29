#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Builds the rootfs Falsim exploration's guests boot (tools/falsim/explore.py): what
# //:falsim_bins holds, static (musl) with Falsim's probes, BUGGIFY and failpoints
# (--config=falsim-x86_64; --config=falsim-sancov-x86_64 with SANCOV=1), a static busybox, and
# e2fsprogs with its shared libraries. With VM=1, also a second image, which adds
# cladefs's Firecracker, its guest kernel and an initramfs, for the suites whose nodes run real VMs.
# Linux x86_64 only; run_kvm_explore.sh runs it.
#
# Output targets (ROOTFS_TARGET):
#   hotbed  Incrementally syncs the staged rootfs into a dedicated CladeFS ext4 cell via Hotbed's
#           in-VM bridge ($HOTBED_FALSIM_URL/rootfs/{plan,commit}), uploading only changed files
#           and writing `cladefs-rootfs-*.snapshot` (+ `.snapshot.json`). Zero `.erofs` repacking.
#   erofs   Packs a standalone LZ4HC `.erofs` image locally via `mkfs.erofs` (used on GitHub
#           Actions and local KVM machines outside Hotbed).
#   auto    Uses `hotbed` when `$HOTBED_FALSIM_URL` is non-empty, else `erofs` (default).
#
# Environment:
#   ROOTFS_TARGET    auto | hotbed | erofs (default auto)
#   ROOTFS_SIZE_MIB  CladeFS ext4 cell size in MiB for `hotbed` target (default 512)
#   VM               1 for the second image too (default 0)
#   SANCOV           1 for LLVM SanCov edge counters on top of the probes (default 0)
#   FALSIM_INITRD    Falsim's guest initrd, whose static busybox the rootfs takes when it has one
#                    (default: busybox-static from apt)
#   OUT_DIR          where images or snapshot refs go (default <repo>/target/falsim-artifacts)
#   CACHE_DIR        where collected fs tools and stripped binaries are kept between runs
#                    (default /work/.hotbed when writable, else <repo>/target/falsim-cache)
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$REPO_ROOT"
export PATH="$PATH:/usr/sbin:/sbin"

if [ "$(uname -s)" != "Linux" ] || [ "$(uname -m)" != "x86_64" ]; then
    echo "error: build_rootfs.sh builds on Linux x86_64 (found $(uname -s) $(uname -m))" >&2
    exit 1
fi

SANCOV="${SANCOV:-0}"
VM="${VM:-0}"
FALSIM_INITRD="${FALSIM_INITRD:-}"
ROOTFS_TARGET="${ROOTFS_TARGET:-auto}"
ROOTFS_SIZE_MIB="${ROOTFS_SIZE_MIB:-512}"
if [ "$ROOTFS_TARGET" = "auto" ]; then
    if [ -n "${HOTBED_FALSIM_URL:-}" ]; then
        ROOTFS_TARGET=hotbed
    else
        ROOTFS_TARGET=erofs
    fi
fi
case "$ROOTFS_TARGET" in
    hotbed)
        if [ -z "${HOTBED_FALSIM_URL:-}" ]; then
            echo "error: ROOTFS_TARGET=hotbed requires HOTBED_FALSIM_URL to be set" >&2
            exit 1
        fi
        ;;
    erofs) ;;
    *)
        echo "error: invalid ROOTFS_TARGET=$ROOTFS_TARGET (expected auto, hotbed, or erofs)" >&2
        exit 1
        ;;
esac
OUT_DIR="${OUT_DIR:-$REPO_ROOT/target/falsim-artifacts}"
if [ -z "${CACHE_DIR:-}" ]; then
    if mkdir -p /work/.hotbed 2>/dev/null && [ -w /work/.hotbed ]; then
        CACHE_DIR=/work/.hotbed
    else
        CACHE_DIR="$REPO_ROOT/target/falsim-cache"
    fi
fi
if [ "$SANCOV" = "1" ]; then
    BAZEL_CFG=falsim-sancov-x86_64
    BASE_VARIANT=sancov-x86_64
    VM_VARIANT=sancov-vm-x86_64
    EROFS="$OUT_DIR/cladefs-rootfs-sancov-x86_64.erofs"
    VM_EROFS="$OUT_DIR/cladefs-rootfs-vm-sancov-x86_64.erofs"
    SNAP_REF="$OUT_DIR/cladefs-rootfs-sancov-x86_64.snapshot"
    VM_SNAP_REF="$OUT_DIR/cladefs-rootfs-vm-sancov-x86_64.snapshot"
else
    BAZEL_CFG=falsim-x86_64
    BASE_VARIANT=falsim-x86_64
    VM_VARIANT=falsim-vm-x86_64
    EROFS="$OUT_DIR/cladefs-rootfs-falsim-x86_64.erofs"
    VM_EROFS="$OUT_DIR/cladefs-rootfs-vm-x86_64.erofs"
    SNAP_REF="$OUT_DIR/cladefs-rootfs-falsim-x86_64.snapshot"
    VM_SNAP_REF="$OUT_DIR/cladefs-rootfs-vm-x86_64.snapshot"
fi
STRIP_CACHE="$CACHE_DIR/stripped-$BAZEL_CFG"
mkdir -p "$OUT_DIR" "$CACHE_DIR" "$STRIP_CACHE"
STAGE="$(mktemp -d "$OUT_DIR/.stage-rootfs.XXXXXX")"
BB_TMP=""
INITRAMFS=""
cleanup() {
    rm -rf "$STAGE" ${BB_TMP:+"$BB_TMP"} ${INITRAMFS:+"$INITRAMFS"}
}
trap cleanup EXIT

SUDO=""
if [ "$(id -u)" -ne 0 ]; then
    SUDO=sudo
fi
apt_install() {
    $SUDO apt-get update -qq
    $SUDO apt-get install -y -qq --no-install-recommends "$@" >/dev/null
}

echo "=== Building //:falsim_bins and eBPF detectors (--config=$BAZEL_CFG) ==="
bazel build --config="$BAZEL_CFG" //:falsim_bins //tools/falsim:cladefs_detectors_bpf_o
mapfile -t BINS < <(bazel cquery --config="$BAZEL_CFG" --output=files //:falsim_bins 2>/dev/null)
if [ "${#BINS[@]}" -eq 0 ]; then
    echo "error: bazel cquery listed no files for //:falsim_bins" >&2
    exit 1
fi
EBPF_OBJ="$(bazel cquery --config="$BAZEL_CFG" --output=files //tools/falsim:cladefs_detectors_bpf_o 2>/dev/null | head -n 1)"
if [ -z "$EBPF_OBJ" ] || [ ! -f "$EBPF_OBJ" ]; then
    echo "error: bazel cquery listed no file for //tools/falsim:cladefs_detectors_bpf_o" >&2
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

if [ "$ROOTFS_TARGET" = "erofs" ]; then
    command -v mkfs.erofs >/dev/null 2>&1 || apt_install erofs-utils
fi

# e2fsprogs (a libarchive-capable mke2fs, and debugfs), dynamically linked: collect each with its
# shared library closure, ld.so included.
FS_TOOLS="$CACHE_DIR/x86_64-fs-tools-v3"
FS_TOOL_NAMES=(mke2fs debugfs)
fs_tools_ready() {
    local tool
    for tool in "${FS_TOOL_NAMES[@]}"; do
        [ -x "$FS_TOOLS/bin/$tool" ] || return 1
    done
    [ -f "$FS_TOOLS/lib/ld-linux-x86-64.so.2" ]
}
if ! fs_tools_ready; then
    echo "=== Collecting e2fsprogs and its shared libraries ==="
    apt_install e2fsprogs
    apt_install libarchive13t64 2>/dev/null || apt_install libarchive13
    rm -rf "$FS_TOOLS"
    mkdir -p "$FS_TOOLS/bin" "$FS_TOOLS/lib"
    for tool in "${FS_TOOL_NAMES[@]}"; do
        found="$(command -v "$tool")" || { echo "error: no $tool after installing it" >&2; exit 1; }
        cp -L "$found" "$FS_TOOLS/bin/$tool"
    done
    python3 - "$FS_TOOLS" <<'PYEOF'
import os, shutil, subprocess, sys

cache = sys.argv[1]
bin_dir = os.path.join(cache, "bin")
lib_dir = os.path.join(cache, "lib")
ldconfig = {}
for line in subprocess.check_output(["ldconfig", "-p"], text=True).splitlines():
    if "=>" in line and "x86-64" in line:
        lhs, rhs = line.split("=>", 1)
        ldconfig.setdefault(lhs.strip().split()[0], rhs.strip())

def find_lib(soname):
    for d in ("/usr/lib/x86_64-linux-gnu", "/lib/x86_64-linux-gnu", "/lib64", "/usr/lib64"):
        cand = os.path.join(d, soname)
        if os.path.exists(cand):
            return cand
    return ldconfig.get(soname)

# libarchive is dlopen()ed by mke2fs -d, so no NEEDED entry names it.
queue = [os.path.join(bin_dir, t) for t in os.listdir(bin_dir)]
missing = []
for extra in ("libarchive.so.13", "ld-linux-x86-64.so.2"):
    src = find_lib(extra)
    if src is None:
        missing.append(extra)
        continue
    shutil.copy2(src, os.path.join(lib_dir, extra))
    queue.append(os.path.join(lib_dir, extra))
seen = set()
while queue:
    path = queue.pop()
    if path in seen:
        continue
    seen.add(path)
    out = subprocess.check_output(["readelf", "-d", path], text=True)
    for line in out.splitlines():
        if "(NEEDED)" not in line:
            continue
        so = line.split("[", 1)[1].split("]", 1)[0]
        dst = os.path.join(lib_dir, so)
        if not os.path.exists(dst):
            src = find_lib(so)
            if src is None:
                missing.append(f"{os.path.basename(path)} -> {so}")
                continue
            shutil.copy2(src, dst)
        queue.append(dst)
if missing:
    sys.exit(f"missing shared libraries: {sorted(set(missing))}")
print(f"fs tools closure OK ({len(seen)} ELFs, {len(os.listdir(lib_dir))} libraries)")
PYEOF
fi

mkdir -p "$STAGE"/{bin,dev,proc,sys,tmp,run,data,etc,lib,lib64,usr/lib/x86_64-linux-gnu}
printf '127.0.0.1 localhost\n10.0.0.1 bucket\n10.0.0.2 host-a\n10.0.0.3 host-b\n10.0.0.10 driver\n' > "$STAGE/etc/hosts"
printf 'hosts: files\n' > "$STAGE/etc/nsswitch.conf"
if [ -f /etc/ssl/certs/ca-certificates.crt ]; then
    mkdir -p "$STAGE/etc/ssl/certs"
    cp /etc/ssl/certs/ca-certificates.crt "$STAGE/etc/ssl/certs/ca-certificates.crt"
fi

# busybox: Falsim's own when its initrd holds an x86-64 one, else Debian's static build.
if [ -n "$FALSIM_INITRD" ] && [ -f "$FALSIM_INITRD" ]; then
    BB_TMP="$(mktemp -d)"
    if gzip -t "$FALSIM_INITRD" 2>/dev/null; then
        (cd "$BB_TMP" && gzip -dc "$FALSIM_INITRD" | cpio -id --quiet "falsim/tools/busybox" "./falsim/tools/busybox" 2>/dev/null) || true
    else
        (cd "$BB_TMP" && cpio -id --quiet "falsim/tools/busybox" "./falsim/tools/busybox" < "$FALSIM_INITRD" 2>/dev/null) || true
    fi
    if [ -f "$BB_TMP/falsim/tools/busybox" ] && readelf -h "$BB_TMP/falsim/tools/busybox" | grep -q 'X86-64'; then
        cp "$BB_TMP/falsim/tools/busybox" "$STAGE/bin/busybox"
    fi
fi
if [ ! -f "$STAGE/bin/busybox" ]; then
    # A dynamically linked busybox (one with an interpreter) can't run in the guest.
    if [ ! -x /bin/busybox ] || readelf -l /bin/busybox | grep -q INTERP; then
        apt_install busybox-static
    fi
    cp -L /bin/busybox "$STAGE/bin/busybox"
fi
for cmd in sh ash awk basename cat chmod cp cut dd dirname echo env false grep head id kill ln ls mkdir mkfifo mv nc od printf pwd rm rmdir sed seq sleep sort stat sync tail tee test touch tr true uname uniq wc which xargs; do
    ln -sf busybox "$STAGE/bin/$cmd"
done

cp -a "$FS_TOOLS/lib/"* "$STAGE/usr/lib/x86_64-linux-gnu/"
ln -sf /usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2 "$STAGE/lib64/ld-linux-x86-64.so.2"
ln -sf /usr/lib/x86_64-linux-gnu "$STAGE/lib/x86_64-linux-gnu"
for tool in "${FS_TOOL_NAMES[@]}"; do
    cp "$FS_TOOLS/bin/$tool" "$STAGE/bin/$tool"
done
ln -sf mke2fs "$STAGE/bin/mkfs.ext4"

# Debug info off the rootfs's copies keeps the image small and the VMs' boots and rewinds fast;
# the probes and SanCov sections stay. Cache stripped binaries by source SHA-256 so incremental
# rootfs rebuilds avoid re-stripping unchanged ELFs.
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
    stage_stripped "$bin" "$STAGE/bin/$base" "$base"
done
chmod 755 "$STAGE"/bin/*
cp "$EBPF_OBJ" "$STAGE/lib/cladefs_detectors.bpf.o"
chmod 644 "$STAGE/lib/cladefs_detectors.bpf.o"

publish_stage() {
    local variant="$1" erofs_out="$2" snap_out="$3"
    if [ "$ROOTFS_TARGET" = "hotbed" ]; then
        python3 "$REPO_ROOT/tools/falsim/hotbed_rootfs.py" \
            --name "$variant" \
            --stage-dir "$STAGE" \
            --size-mib "$ROOTFS_SIZE_MIB" \
            --out-ref "$snap_out" \
            --out-json "${snap_out}.json"
    else
        rm -f "${erofs_out}.tmp"
        mkfs.erofs -zlz4hc "${erofs_out}.tmp" "$STAGE"
        mv -f "${erofs_out}.tmp" "$erofs_out"
        ls -lh "$erofs_out"
    fi
}
publish_stage "$BASE_VARIANT" "$EROFS" "$SNAP_REF"

# The VMs' image: what production boots, Firecracker built for musl with its seccomp filter and the
# guest kernel of this tree, and an initramfs whose init is cladefs-vm-crash, with mke2fs.
if [ "$VM" = 1 ]; then
    echo "=== Building Firecracker and the guest kernel ==="
    bazel build --config=musl-x86_64 //vendor:firecracker
    firecracker="$(bazel cquery --config=musl-x86_64 --output=files //vendor:firecracker 2>/dev/null)"
    vmlinux="$(CLADEFS_GUEST_KERNEL_LOG="$OUT_DIR/guest-kernel.log" "$REPO_ROOT/scripts/guest-kernel.sh")"
    command -v cpio >/dev/null 2>&1 || apt_install cpio

    INITRAMFS="$(mktemp -d "$OUT_DIR/.stage-initramfs.XXXXXX")"
    mkdir -p "$INITRAMFS"/{bin,dev,proc,sys,mnt,lib64,usr/lib/x86_64-linux-gnu}
    cp "$STAGE/bin/cladefs-vm-crash" "$INITRAMFS/init"
    cp "$FS_TOOLS/bin/mke2fs" "$INITRAMFS/bin/mke2fs"
    "$FS_TOOLS/lib/ld-linux-x86-64.so.2" --library-path "$FS_TOOLS/lib" --list "$FS_TOOLS/bin/mke2fs" \
        | awk '$2 == "=>" { print $3 }' \
        | xargs -I{} cp {} "$INITRAMFS/usr/lib/x86_64-linux-gnu/"
    cp "$FS_TOOLS/lib/ld-linux-x86-64.so.2" "$INITRAMFS/lib64/"
    # Deterministic mtimes and root ownership so unchanged inputs produce an identical initrd SHA-256
    # and Hotbed's incremental rootfs sync hits up_to_date with zero bytes uploaded.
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
    publish_stage "$VM_VARIANT" "$VM_EROFS" "$VM_SNAP_REF"
fi
