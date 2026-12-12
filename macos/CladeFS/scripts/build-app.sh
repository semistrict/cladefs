#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Builds the standalone CladeFS.app macOS FSKit bundle:
#   1. Builds `libcladefs_fskit.dylib` via Bazel (uses hardened AOT `wasm2c` by default without V8;
#      set `CLADEFS_FSKIT_V8=1` to additionally link legacy in-process V8 for non-ext4/XFS images).
#   2. Cross-builds `cladefs-lisafsd` (static musl aarch64) via Bazel (`--config=musl-aarch64`).
#   3. Stages `cladefs-setup`, `libcladefs_fskit.dylib`, `cladefs-lisafsd`, and `unkernel-fs-hardened`
#      (and optional `unkernel.wasm` when `CLADEFS_FSKIT_V8=1`) into `staged/`.
#   4. Builds & signs `CladeFS.app` (embedding `CladeFSExtension.appex`) with `xcodebuild`.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
APP_DIR="$REPO_ROOT/macos/CladeFS"
STAGED_DIR="$APP_DIR/staged"
BUILD_DIR="$APP_DIR/build"

UNKERNEL_W2C_BIN="${UNKERNEL_W2C_BIN:-$STAGED_DIR/unkernel-fs-hardened}"
UNKERNEL_WASM="${UNKERNEL_WASM:-$STAGED_DIR/unkernel.wasm}"
UNKERNEL_RELEASE_TAG="${UNKERNEL_RELEASE_TAG:-v0.3.0-261211-8c60aa6}"
CLADEFS_FSKIT_V8="${CLADEFS_FSKIT_V8:-0}"
BAZEL_OPT_CONFIG="${BAZEL_OPT_CONFIG:---config=release}"

mkdir -p "$STAGED_DIR"

if [[ -s "$UNKERNEL_W2C_BIN" ]]; then
    echo "==> [0/4] Using hardened wasm2c binary $UNKERNEL_W2C_BIN"
    if [[ "$UNKERNEL_W2C_BIN" != "$STAGED_DIR/unkernel-fs-hardened" ]]; then
        cp -fL "$UNKERNEL_W2C_BIN" "$STAGED_DIR/unkernel-fs-hardened"
        chmod 755 "$STAGED_DIR/unkernel-fs-hardened"
    fi
elif [[ -f "$REPO_ROOT/gpl/unkernel-w2c/unikernel/tools/native.ts" && -s "$REPO_ROOT/gpl/unkernel-w2c/vendor/build/kernel-fs-hardened/vmlinux" ]]; then
    echo "==> [0/4] Building unkernel-fs-hardened via gpl/unkernel-w2c native.ts --harden"
    node "$REPO_ROOT/gpl/unkernel-w2c/unikernel/tools/native.ts" \
        "$REPO_ROOT/gpl/unkernel-w2c/vendor/build/kernel-fs-hardened/vmlinux" \
        --harden -o "$STAGED_DIR/unkernel-fs-hardened"
    chmod 755 "$STAGED_DIR/unkernel-fs-hardened"
elif [[ "$CLADEFS_FSKIT_V8" != "1" ]]; then
    echo "error: missing hardened wasm2c binary ($UNKERNEL_W2C_BIN) and gpl/unkernel-w2c/vendor/build/kernel-fs-hardened/vmlinux; pass UNKERNEL_W2C_BIN=/path/to/unkernel-fs-hardened or set CLADEFS_FSKIT_V8=1" >&2
    exit 1
fi

if [[ "$CLADEFS_FSKIT_V8" == "1" ]]; then
    if [[ ! -s "$UNKERNEL_WASM" ]]; then
        echo "==> [0/4] Downloading unkernel.wasm ($UNKERNEL_RELEASE_TAG) from pithings/unkernel"
        gh release download "$UNKERNEL_RELEASE_TAG" -R pithings/unkernel -p unkernel.wasm -O "$STAGED_DIR/unkernel.wasm" --clobber
        UNKERNEL_WASM="$STAGED_DIR/unkernel.wasm"
    fi
else
    # Never ship a stale staged unkernel.wasm into a non-V8 dylib build.
    rm -f "$STAGED_DIR/unkernel.wasm"
fi

V8_BAZEL_FLAGS=()
if [[ "$CLADEFS_FSKIT_V8" == "1" ]]; then
    V8_BAZEL_FLAGS=(--config=v8)
fi

echo "==> [1/4] Building libcladefs_fskit.dylib (Bazel $BAZEL_OPT_CONFIG ${V8_BAZEL_FLAGS[*]:-w2c-aot})"
(cd "$REPO_ROOT" && bazel build $BAZEL_OPT_CONFIG ${V8_BAZEL_FLAGS[@]+"${V8_BAZEL_FLAGS[@]}"} //crates/cladefs_fskit:cladefs_fskit_cdylib)
DYLIB_SRC="$REPO_ROOT/bazel-bin/crates/cladefs_fskit/libcladefs_fskit.dylib"
cp -f "$DYLIB_SRC" "$STAGED_DIR/libcladefs_fskit.dylib"
chmod 755 "$STAGED_DIR/libcladefs_fskit.dylib"
strip -x "$STAGED_DIR/libcladefs_fskit.dylib" || true
install_name_tool -id "@rpath/libcladefs_fskit.dylib" "$STAGED_DIR/libcladefs_fskit.dylib"

echo "==> Building the bucket setup helper"
(cd "$REPO_ROOT" && bazel build $BAZEL_OPT_CONFIG //crates/cladefs_fskit:cladefs-setup)
install -m 755 "$REPO_ROOT/bazel-bin/crates/cladefs_fskit/cladefs-setup" "$STAGED_DIR/cladefs-setup"

echo "==> [2/4] Building static aarch64 cladefs-lisafsd (Bazel --config=musl-aarch64)"
(cd "$REPO_ROOT" && bazel build $BAZEL_OPT_CONFIG --config=musl-aarch64 //crates/cladefs_lisafs_guest:cladefs-lisafsd)
cp -f "$REPO_ROOT/bazel-bin/crates/cladefs_lisafs_guest/cladefs-lisafsd" "$STAGED_DIR/cladefs-lisafsd"
chmod 755 "$STAGED_DIR/cladefs-lisafsd"

if [[ "$CLADEFS_FSKIT_V8" == "1" && -s "$UNKERNEL_WASM" ]]; then
    echo "==> [3/4] Staging optional unkernel.wasm from $UNKERNEL_WASM"
    if [[ "$UNKERNEL_WASM" != "$STAGED_DIR/unkernel.wasm" ]]; then
        cp -fL "$UNKERNEL_WASM" "$STAGED_DIR/unkernel.wasm"
    fi
fi

echo "==> [4/4] Building CladeFS.app with xcodebuild"
SIGN_ARGS=()
if [[ "${SIGN:-1}" == "0" ]]; then
    SIGN_ARGS=(CODE_SIGNING_ALLOWED=NO)
elif [[ "${ALLOW_PROVISIONING_UPDATES:-0}" == "1" ]]; then
    SIGN_ARGS=(-allowProvisioningUpdates)
fi
xcodebuild \
    -project "$APP_DIR/CladeFS.xcodeproj" \
    -target CladeFS \
    -configuration Release \
    ${SIGN_ARGS[@]+"${SIGN_ARGS[@]}"} \
    CONFIGURATION_BUILD_DIR="$BUILD_DIR" \
    build

echo "==> Built: $BUILD_DIR/CladeFS.app"
