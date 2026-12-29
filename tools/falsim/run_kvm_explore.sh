#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Thin entrypoint for `falsim-explore-nightly` and ad-hoc runs; delegates directly to Vitest
# (`bazel run //tools/falsim:vitest -- --run`).
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$REPO_ROOT"

VITEST_ARGS=(--run)
if [ $# -gt 0 ]; then
    VITEST_ARGS+=("$@")
elif [ -n "${EXPLORE_SUITES:-}" ] && [ "${EXPLORE_SUITES}" != "all" ]; then
    case "$EXPLORE_SUITES" in
        core|nightly) VITEST_ARGS+=(-t "^falsim (core|vm) ") ;;
        extra)        VITEST_ARGS+=(-t "^falsim extra ") ;;
        *)
            pattern="$(printf '%s' "${EXPLORE_SUITES//,/ }" | xargs | tr ' ' '|')"
            VITEST_ARGS+=(-t " (${pattern})\$")
            ;;
    esac
fi

exec bazel run //tools/falsim:vitest -- "${VITEST_ARGS[@]}"
