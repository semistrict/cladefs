#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
# Runs a Node.js built-in test file (`node --test`) under Bazel's hermetic Node toolchain.
set -euo pipefail

NODE_BIN="$1"
shift

if [ ! -x "$NODE_BIN" ] && [[ "$NODE_BIN" == external/* ]]; then
    NODE_BIN="../${NODE_BIN#external/}"
fi

exec "$NODE_BIN" --test "$@"
