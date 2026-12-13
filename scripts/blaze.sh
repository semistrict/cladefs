#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

# Optional wrapper for evaluating and running Indexable Blaze
# (https://github.com/indexable-inc/blaze) on cladefs's Rust workspace.
#
# Bazel remains cladefs's canonical build, test, and lint tool (AGENTS.md).
# This script keeps Blaze's installation and store isolated under BLAZE_HOME
# so it never touches Bazel caches or Cargo target directories.
#
# Usage:
#   scripts/blaze.sh install [--force]        Install Blaze into $BLAZE_HOME
#   scripts/blaze.sh doctor                   Print platform, binary, toolchain, and kernel checks
#   scripts/blaze.sh eval [--crates "..."]    Probe compatibility and cold/warm/incremental timings
#   scripts/blaze.sh <cmd> [args...]          Run `blaze <cmd> [args...]` with cladefs env defaults
#
# Environment overrides:
#   BLAZE_HOME      Blaze home directory (default: $HOME/.blaze; releases before 62e81da0 read
#                   $HOME/.blaze/toolchain directly even when BLAZE_HOME is overridden)
#   BLAZE_BIN       Path to an existing blaze binary (skips $BLAZE_HOME/bin/blaze lookup)
#   BLAZE_VERSION   Explicit Blaze release version (overrides per-platform default)
#   BLAZE_CHANNEL   Release channel when BLAZE_VERSION is set to "channel" (stable|canary)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
BLAZE_HOME="${BLAZE_HOME:-$HOME/.blaze}"
export BLAZE_HOME

# Default pinned releases per platform (as of 2026-12-13):
# - aarch64-unknown-linux-gnu: v0.20261208.0 (latest Tier-1 arm64 release with bundled toolchain)
# - aarch64-apple-darwin:      v0.20261202.1 (v0.20261203.1 pins a missing darwin manifest, #3536)
# - x86_64-unknown-linux-gnu:  no working v2 release yet (upstream #3407, #3588, #3403)
DEFAULT_VERSION_LINUX_ARM64="0.20261208.0"
DEFAULT_VERSION_DARWIN_ARM64="0.20261202.1"

die() {
    printf 'blaze.sh: error: %s\n' "$*" >&2
    exit 1
}

now_ms() {
    python3 -c 'import time; print(int(time.monotonic() * 1000))'
}

host_triple() {
    local os arch
    os="$(uname -s)"
    arch="$(uname -m)"
    case "$os" in
        Darwin)
            case "$arch" in
                arm64 | aarch64) printf 'aarch64-apple-darwin\n' ;;
                *) die "unsupported macOS architecture: $arch (Blaze supports Apple Silicon only)" ;;
            esac
            ;;
        Linux)
            case "$arch" in
                aarch64 | arm64) printf 'aarch64-unknown-linux-gnu\n' ;;
                x86_64 | amd64) printf 'x86_64-unknown-linux-gnu\n' ;;
                *) die "unsupported Linux architecture: $arch" ;;
            esac
            ;;
        *)
            die "unsupported OS: $os"
            ;;
    esac
}

resolve_default_version() {
    local triple="$1"
    if [[ -n ${BLAZE_VERSION:-} ]]; then
        printf '%s\n' "$BLAZE_VERSION"
        return 0
    fi
    case "$triple" in
        aarch64-unknown-linux-gnu)
            printf '%s\n' "$DEFAULT_VERSION_LINUX_ARM64"
            ;;
        aarch64-apple-darwin)
            printf '%s\n' "$DEFAULT_VERSION_DARWIN_ARM64"
            ;;
        x86_64-unknown-linux-gnu)
            die "Blaze has no working x86_64-unknown-linux-gnu release yet (upstream issues #3407 and #3588: v0.20261203.1+ ship arm64 only, v0.20261122.0 lacks its toolchain shelf, and v0.20261105.4 requires FICLONE/reflink). Set BLAZE_BIN=/path/to/blaze or BLAZE_VERSION=<ver> to override."
            ;;
        *)
            die "no default Blaze version for $triple"
            ;;
    esac
}

blaze_bin() {
    if [[ -n ${BLAZE_BIN:-} ]]; then
        [[ -x $BLAZE_BIN ]] || die "BLAZE_BIN=$BLAZE_BIN is not executable"
        printf '%s\n' "$BLAZE_BIN"
        return 0
    fi
    printf '%s/bin/blaze\n' "$BLAZE_HOME"
}

export_cladefs_env() {
    # Provide the same test env defaults as .cargo/config.toml without overriding caller values.
    export CLADEFSD_HEADROOM="${CLADEFSD_HEADROOM:-0}"
    export CLADEFSD_PEER_TLS="${CLADEFSD_PEER_TLS:-$ROOT/crates/cladefs/tests/peer-tls}"
    if [[ -z ${CLADEFS_BUILD_COMMIT:-} ]]; then
        CLADEFS_BUILD_COMMIT="$("$ROOT/scripts/build-commit.sh" "$ROOT")"
        export CLADEFS_BUILD_COMMIT
    fi
}

cmd_install() {
    local force=0
    while (($#)); do
        case "$1" in
            --force) force=1; shift ;;
            -h | --help)
                printf 'Usage: scripts/blaze.sh install [--force]\n'
                return 0
                ;;
            *) die "unknown install option: $1" ;;
        esac
    done

    local triple version bin
    triple="$(host_triple)"
    bin="$(blaze_bin)"

    if [[ $force -eq 0 && -x $bin ]]; then
        printf 'blaze.sh: already installed at %s (%s)\n' "$bin" "$("$bin" --version 2>/dev/null || echo unknown)"
        return 0
    fi

    local installer_args=(--no-completions --no-man)
    if [[ ${BLAZE_VERSION:-} == "channel" ]]; then
        installer_args+=(--channel "${BLAZE_CHANNEL:-stable}")
    else
        version="$(resolve_default_version "$triple")"
        installer_args+=(--version "$version")
    fi

    mkdir -p "$BLAZE_HOME"
    printf 'blaze.sh: installing Blaze for %s into %s (%s)\n' "$triple" "$BLAZE_HOME" "${installer_args[*]}"
    # The upstream installer reads BLAZE_HOME and verifies SHA-256 checksums against
    # https://blaze-releases.ix.dev before installing binaries and the toolchain shelf.
    local installer
    installer="$(mktemp)"
    trap 'rm -f "${installer:-}"' RETURN
    curl -fsSL --retry 5 --retry-all-errors --connect-timeout 15 --max-time 60 \
        https://ix.dev/blaze -o "$installer"
    sh "$installer" "${installer_args[@]}"
}

cmd_doctor() {
    local triple bin
    triple="$(host_triple)"
    bin="$(blaze_bin)"
    printf 'host: %s\n' "$triple"
    printf 'BLAZE_HOME: %s\n' "$BLAZE_HOME"
    printf 'blaze_bin: %s\n' "$bin"
    if [[ -x $bin ]]; then
        printf 'version: %s\n' "$("$bin" --version 2>&1 || true)"
        printf 'toolchain: %s\n' "$("$bin" toolchain 2>&1 || true)"
    else
        printf 'version: not installed (run: scripts/blaze.sh install)\n'
    fi
    if [[ $(uname -s) == Linux ]]; then
        python3 - <<'PY'
import ctypes, os, platform
nr = 425  # io_uring_setup on both x86_64 and aarch64
libc = ctypes.CDLL("libc.so.6", use_errno=True)
buf = ctypes.create_string_buffer(120)
rc = libc.syscall(nr, 1, buf)
err = ctypes.get_errno()
if rc >= 0:
    os.close(rc)
    print(f"io_uring: ok ({platform.release()})")
else:
    print(f"io_uring: unavailable errno={err} ({os.strerror(err)}) ({platform.release()})")
PY
    fi
}

run_bounded() {
    local timeout_secs="$1"
    local out_file="$2"
    shift 2
    python3 - "$timeout_secs" "$out_file" "$@" <<'PY'
import subprocess, sys
timeout_secs = int(sys.argv[1])
out_path = sys.argv[2]
cmd = sys.argv[3:]
with open(out_path, "wb") as f:
    try:
        proc = subprocess.run(cmd, stdout=f, stderr=subprocess.STDOUT, timeout=timeout_secs if timeout_secs > 0 else None)
        sys.exit(proc.returncode)
    except subprocess.TimeoutExpired:
        f.write(f"\nblaze.sh: command timed out after {timeout_secs}s\n".encode())
        sys.exit(124)
PY
}

cmd_eval() {
    local crates="base32_id formats extent_keys extent_frame block_device cladefs_proto local_cell bucket_cell cladefs_core cladefsd cladefs"
    local timeout_secs=300
    while (($#)); do
        case "$1" in
            --crates)
                crates="$2"
                shift 2
                ;;
            --timeout)
                timeout_secs="$2"
                shift 2
                ;;
            -h | --help)
                printf 'Usage: scripts/blaze.sh eval [--crates "pkg1 pkg2 ..."] [--timeout SECS]\n'
                return 0
                ;;
            *) die "unknown eval option: $1" ;;
        esac
    done

    local bin
    bin="$(blaze_bin)"
    [[ -x $bin ]] || die "Blaze is not installed at $bin (run: scripts/blaze.sh install)"
    export PATH="$(dirname "$bin"):$PATH"
    export_cladefs_env

    cd "$ROOT"
    printf '=== blaze --version ===\n'
    "$bin" --version || true
    printf '=== blaze check --help ===\n'
    "$bin" check --help || true

    local results=()
    local incr_pkg=""
    local pkg t0 t1 rc out_file summary
    out_file="$(mktemp)"
    trap 'rm -f "${out_file:-}"' RETURN

    for pkg in $crates; do
        printf '\n=== blaze check -p %s (cold) ===\n' "$pkg"
        t0="$(now_ms)"
        rc=0
        run_bounded "$timeout_secs" "$out_file" "$bin" check -p "$pkg" || rc=$?
        t1="$(now_ms)"
        printf 'rc=%d elapsed=%dms\n' "$rc" "$((t1 - t0))"
        head -n 50 "$out_file"
        if [[ $(wc -l < "$out_file") -gt 50 ]]; then
            printf '... (tail) ...\n'
            tail -n 30 "$out_file"
        fi
        summary="$pkg: check_cold=${rc}($((t1 - t0))ms)"

        if [[ $rc -eq 0 ]]; then
            printf -- '--- blaze check -p %s (warm) ---\n' "$pkg"
            t0="$(now_ms)"
            rc=0
            run_bounded "$timeout_secs" "$out_file" "$bin" check -p "$pkg" || rc=$?
            t1="$(now_ms)"
            printf 'rc=%d elapsed=%dms\n' "$rc" "$((t1 - t0))"
            summary+=" check_warm=${rc}($((t1 - t0))ms)"
            if [[ $rc -eq 0 && -z $incr_pkg && -f "$ROOT/crates/$pkg/src/lib.rs" ]]; then
                incr_pkg="$pkg"
            fi

            printf -- '--- blaze test -p %s ---\n' "$pkg"
            t0="$(now_ms)"
            rc=0
            run_bounded "$timeout_secs" "$out_file" "$bin" test -p "$pkg" || rc=$?
            t1="$(now_ms)"
            printf 'rc=%d elapsed=%dms\n' "$rc" "$((t1 - t0))"
            tail -n 30 "$out_file"
            summary+=" test=${rc}($((t1 - t0))ms)"
        fi
        results+=("$summary")
    done

    # Measure a real item edit (check + test) on the first crate that passed warm check.
    if [[ -n $incr_pkg ]]; then
        local target_rs="$ROOT/crates/$incr_pkg/src/lib.rs"
        local backup
        backup="$(mktemp)"
        cp "$target_rs" "$backup"
        trap 'cp "$backup" "$target_rs" 2>/dev/null || true; rm -f "$backup" "${out_file:-}"' RETURN
        printf '\n#[allow(dead_code)]\nfn _blaze_eval_probe() -> u32 { 42 }\n' >> "$target_rs"
        printf '\n=== blaze check -p %s (after item edit) ===\n' "$incr_pkg"
        t0="$(now_ms)"
        rc=0
        run_bounded "$timeout_secs" "$out_file" "$bin" check -p "$incr_pkg" || rc=$?
        t1="$(now_ms)"
        printf 'rc=%d elapsed=%dms\n' "$rc" "$((t1 - t0))"
        local edit_check="check=${rc}($((t1 - t0))ms)"
        printf -- '--- blaze test -p %s (after item edit) ---\n' "$incr_pkg"
        t0="$(now_ms)"
        rc=0
        run_bounded "$timeout_secs" "$out_file" "$bin" test -p "$incr_pkg" || rc=$?
        t1="$(now_ms)"
        printf 'rc=%d elapsed=%dms\n' "$rc" "$((t1 - t0))"
        tail -n 20 "$out_file"
        cp "$backup" "$target_rs"
        rm -f "$backup"
        results+=("${incr_pkg}_incr_edit: ${edit_check} test=${rc}($((t1 - t0))ms)")
    fi

    printf '\n=== blaze check (full workspace) ===\n'
    t0="$(now_ms)"
    rc=0
    run_bounded "$timeout_secs" "$out_file" "$bin" check || rc=$?
    t1="$(now_ms)"
    printf 'rc=%d elapsed=%dms\n' "$rc" "$((t1 - t0))"
    head -n 80 "$out_file"
    results+=("workspace: check=${rc}($((t1 - t0))ms)")

    printf '\n=== SUMMARY ===\n'
    printf '%s\n' "${results[@]}"
}

usage() {
    cat <<'EOF'
Usage: scripts/blaze.sh <subcommand> [args...]

Optional Indexable Blaze wrapper for cladefs (Bazel remains the canonical build tool).

Subcommands:
  install [--force]      Install Blaze into $BLAZE_HOME
  doctor                 Check host platform, Blaze binary, toolchain, and kernel support
  eval [--crates "..."] [--timeout SECS]
                         Evaluate compatibility and cold/warm/incremental timings across crates
  <cmd> [args...]        Run `blaze <cmd> [args...]` with cladefs environment defaults
EOF
}

if (($# == 0)); then
    usage
    exit 2
fi

case "$1" in
    -h | --help | help)
        usage
        ;;
    install)
        shift
        cmd_install "$@"
        ;;
    doctor)
        shift
        cmd_doctor "$@"
        ;;
    eval)
        shift
        cmd_eval "$@"
        ;;
    *)
        bin="$(blaze_bin)"
        [[ -x $bin ]] || die "Blaze is not installed at $bin (run: scripts/blaze.sh install)"
        export PATH="$(dirname "$bin"):$PATH"
        export_cladefs_env
        cd "$ROOT"
        exec "$bin" "$@"
        ;;
esac
