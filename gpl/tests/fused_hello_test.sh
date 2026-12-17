#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Boots the fused hello guest (gpl/tests/fused_hello.c linked into the unkernel kernel, compiled
# by wasm2c) and checks it ran to the end.
set -uo pipefail
bin="$1"
out="$(timeout 120 "$bin" 2>&1)"
rc=$?
printf '%s\n' "$out" | tail -40
if ! grep -q "FUSED-HELLO-OK" <<<"$out"; then
    echo "fused guest did not finish (exit $rc)" >&2
    exit 1
fi
