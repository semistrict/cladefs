# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Native Bazel stamping helpers turning STABLE_CLADEFS_BUILD_COMMIT into rustc_env_files."""

def _cladefs_stamp_env_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".env")
    if not ctx.attr.stamp:
        # Without --stamp, emit a constant commit string with no dependency on
        # stable-status.txt so routine edits and commits never rebuild cladefs_core
        # and everything above it (board 19986).
        ctx.actions.write(
            output = out,
            content = "CLADEFS_BUILD_COMMIT=dev\n",
        )
        return [DefaultInfo(files = depset([out]))]

    ctx.actions.run_shell(
        inputs = [ctx.info_file],
        outputs = [out],
        command = """set -euo pipefail
commit="$(awk '$1 == "STABLE_CLADEFS_BUILD_COMMIT" { print $2; exit }' "$1")"
printf 'CLADEFS_BUILD_COMMIT=%s\\n' "${commit:-unknown}" > "$2"
""",
        arguments = [ctx.info_file.path, out.path],
        mnemonic = "CladefsStampEnv",
        progress_message = "Extracting CLADEFS_BUILD_COMMIT stamp",
    )
    return [DefaultInfo(files = depset([out]))]

_cladefs_stamp_env = rule(
    implementation = _cladefs_stamp_env_impl,
    attrs = {
        "stamp": attr.bool(default = False),
    },
    doc = "Writes a rustc_env_files entry setting CLADEFS_BUILD_COMMIT from Bazel's stable-status.txt when stamped, or 'dev' otherwise.",
)

def cladefs_stamp_env(name, **kwargs):
    _cladefs_stamp_env(
        name = name,
        stamp = select({
            "//tools/bazel:stamp_enabled": True,
            "//conditions:default": False,
        }),
        **kwargs
    )
