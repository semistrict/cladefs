#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

# Runs a Python test binary with Bazel's hermetic cargo and rustc prepended to PATH.
set -euo pipefail

test_bin="$1"
cargo_bin="$2"
rustc_bin="$3"
shift 3

resolve_runfile() {
    local p="$1"
    if [[ -e "$p" ]]; then
        printf '%s/%s\n' "$(cd "$(dirname "$p")" && pwd)" "$(basename "$p")"
    elif [[ "$p" == ../* && -e "$p" ]]; then
        printf '%s/%s\n' "$(cd "$(dirname "$p")" && pwd)" "$(basename "$p")"
    elif [[ "$p" == external/* && -e "../${p#external/}" ]]; then
        local rel="../${p#external/}"
        printf '%s/%s\n' "$(cd "$(dirname "$rel")" && pwd)" "$(basename "$rel")"
    else
        echo "run_py_with_rust.sh: cannot locate tool: $p (pwd=$PWD)" >&2
        exit 1
    fi
}

cargo_abs="$(resolve_runfile "$cargo_bin")"
rustc_abs="$(resolve_runfile "$rustc_bin")"
sysroot="$(dirname "$(dirname "$rustc_abs")")"

# rules_rust 0.76+ symlinks rust_toolchain/bin/rustc into a separate rustc-only repo while keeping
# libstd in rust_toolchain/lib/rustlib; on Linux, rustc resolves /proc/self/exe past the symlink
# and misses libstd unless --sysroot points at rust_toolchain explicitly.
wrapper_dir="${TEST_TMPDIR:-/tmp}/hermetic-rustc-$$"
mkdir -p "$wrapper_dir"
cat > "$wrapper_dir/rustc" <<EOF
#!/usr/bin/env bash
for arg in "\$@"; do
    if [[ "\$arg" == "--sysroot" || "\$arg" == --sysroot=* ]]; then
        exec "$rustc_abs" "\$@"
    fi
done
exec "$rustc_abs" --sysroot "$sysroot" "\$@"
EOF
chmod +x "$wrapper_dir/rustc"

export CARGO="$cargo_abs"
export RUSTC="$wrapper_dir/rustc"
export PATH="$(dirname "$cargo_abs"):$wrapper_dir:${PATH}"

exec "$test_bin" "$@"
