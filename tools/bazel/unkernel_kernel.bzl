# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Native Bazel rules for building unkernel's Wasm64 DAX kernel with pinned toolchains (board 17009).

Splits the build into three independently cached Bazel actions:
1. `unkernel_wasm_ld`: builds patched LLVM 22.1.8 `wasm-ld` (`lld`) from `@unkernel_llvm_src` using
   pinned `@unkernel_llvm_toolchain`, `@unkernel_cmake`, and `@unkernel_ninja`.
2. `unkernel_kwemu`: builds `libkwemu.a` (`-Dkwemu-jit=false`) using pinned `@unkernel_zig`.
3. `unkernel_dax_kernel`: builds the Wasm64 `vmlinux` (`kw_defconfig` + `kw_dax.config`) from
   pinned `@unkernel_linux`, `gpl/unkernel/kernel/patches/linux/`, and `gpl/patches/`.

Standard Linux kbuild host utilities (`make`, `gcc`, `patch`, `flex`, `bison`, `bc`, `perl`,
`awk`, `tar`) are still taken from the host environment and verified up front before compiling.
"""

_KERNEL_BUILD_DATE = "2026-04-08T00:00:00Z"

def _sh_words(words):
    """Each word single-quoted for the shell, so that no path or option is split or expanded."""
    return " ".join(["'" + w.replace("'", "'\\''") + "'" for w in words])

def _rust_lld(ctx):
    """Returns (@rules_rust hermetic gcc-ld/ld.lld, rust_tc.all_files).

    Upstream prebuilt LLVM 22.1.8's bin/ld.lld dynamically links host libxml2.so.2, which newer
    distros (e.g. Ubuntu 26.04, libxml2.so.16 only) do not ship (board 17334). Using @rules_rust's
    hermetic ld.lld keeps unkernel host links independent of host distro shared libraries.
    """
    rust_tc = ctx.toolchains["@rules_rust//rust:toolchain_type"]
    ld_lld = [
        f
        for f in rust_tc.all_files.to_list()
        if f.path.endswith("/gcc-ld/ld.lld")
    ]
    if not ld_lld:
        fail("rules_rust toolchain ({}) does not provide bin/gcc-ld/ld.lld".format(rust_tc.exec_triple))
    return ld_lld[0], rust_tc.all_files

def _unkernel_wasm_ld_impl(ctx):
    out_lld = ctx.actions.declare_file("out/wasm-ld")
    clang_bin = ctx.file.clang_bin
    cmake_bin = ctx.file.cmake_bin
    ninja_bin = ctx.file.ninja_bin
    tc_root = clang_bin.dirname[:-len("/bin")]
    rust_lld, rust_files = _rust_lld(ctx)
    patch_paths = sorted([f.path for f in ctx.files.patches])
    patch_list = " ".join(['"$root/{}"'.format(p) for p in patch_paths])

    cmd = """set -euo pipefail
for tool in patch tar; do
    command -v "$tool" >/dev/null 2>&1 || {{ echo "missing required host build tool: $tool" >&2; exit 1; }}
done

root="$PWD"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

src="$work/llvm-src"
bld="$work/llvm-build"
mkdir -p "$src"
tar -xf "$root/{llvm_tar}" -C "$src"

for p in {patch_list}; do
    patch -d "$src" -p1 -s < "$p"
done

tc="$root/{tc_root}"
rust_lld="$root/{rust_lld}"
cmake_bin="$root/{cmake_bin}"
ninja_bin="$root/{ninja_bin}"
export LD_LIBRARY_PATH="$tc/lib:${{LD_LIBRARY_PATH:-}}"
export PATH="$(dirname "$rust_lld"):$tc/bin:$(dirname "$cmake_bin"):$(dirname "$ninja_bin"):$PATH"
jobs="${{CLADEFS_UNKERNEL_JOBS:-$(nproc)}}"

# Link patched wasm-ld with @rules_rust's hermetic gcc-ld/ld.lld rather than
# @unkernel_llvm_toolchain's bin/ld.lld: upstream's prebuilt LLVM 22.1.8 lld dynamically links
# host libxml2.so.2, which newer distros (e.g. Ubuntu 26.04, libxml2.so.16 only) do not ship
# (board 17334). The built wasm-ld itself disables libxml2 (-DLLVM_ENABLE_LIBXML2=OFF).
"$cmake_bin" -G Ninja -S "$src/llvm" -B "$bld" \\
    -DCMAKE_MAKE_PROGRAM="$ninja_bin" \\
    -DCMAKE_BUILD_TYPE=Release \\
    -DLLVM_ENABLE_PROJECTS=lld \\
    -DLLVM_TARGETS_TO_BUILD=WebAssembly \\
    -DLLVM_ENABLE_ASSERTIONS=ON \\
    -DCMAKE_C_COMPILER="$tc/bin/clang" \\
    -DCMAKE_CXX_COMPILER="$tc/bin/clang++" \\
    -DLLVM_USE_LINKER="$rust_lld" \\
    -DLLVM_INCLUDE_TESTS=OFF \\
    -DLLVM_INCLUDE_BENCHMARKS=OFF \\
    -DLLVM_INCLUDE_EXAMPLES=OFF \\
    -DLLVM_ENABLE_ZSTD=OFF \\
    -DLLVM_ENABLE_LIBXML2=OFF

"$ninja_bin" -C "$bld" -j"$jobs" lld
cp "$bld/bin/lld" "$root/{out_lld}"
chmod 755 "$root/{out_lld}"
""".format(
        llvm_tar = ctx.file.llvm_archive.path,
        patch_list = patch_list,
        tc_root = tc_root,
        rust_lld = rust_lld.path,
        cmake_bin = cmake_bin.path,
        ninja_bin = ninja_bin.path,
        out_lld = out_lld.path,
    )

    ctx.actions.run_shell(
        inputs = depset(
            direct = ctx.files.patches + ctx.files.llvm_toolchain + ctx.files.cmake_files + [
                ctx.file.llvm_archive,
                clang_bin,
                cmake_bin,
                ninja_bin,
            ],
            transitive = [rust_files],
        ),
        outputs = [out_lld],
        command = cmd,
        use_default_shell_env = True,
        mnemonic = "UnkernelWasmLd",
        progress_message = "Building patched unkernel wasm-ld (LLVM 22.1.8)",
    )

    return [DefaultInfo(files = depset([out_lld]), executable = out_lld)]

unkernel_wasm_ld = rule(
    implementation = _unkernel_wasm_ld_impl,
    toolchains = ["@rules_rust//rust:toolchain_type"],
    attrs = {
        "patches": attr.label_list(mandatory = True, allow_files = True),
        "llvm_archive": attr.label(
            default = "@unkernel_llvm_src//:llvm.tar",
            allow_single_file = [".tar"],
        ),
        "llvm_toolchain": attr.label(
            default = "@unkernel_llvm_toolchain//:all",
            allow_files = True,
        ),
        "clang_bin": attr.label(
            default = "@unkernel_llvm_toolchain//:bin/clang",
            allow_single_file = True,
        ),
        "cmake_files": attr.label(
            default = "@unkernel_cmake//:all",
            allow_files = True,
        ),
        "cmake_bin": attr.label(
            default = "@unkernel_cmake//:bin/cmake",
            allow_single_file = True,
        ),
        "ninja_bin": attr.label(
            default = "@unkernel_ninja//:ninja",
            allow_single_file = True,
        ),
    },
    doc = "Builds unkernel's patched LLVM 22.1.8 wasm-ld linker using pinned LLVM clang, CMake, Ninja, and @rules_rust's hermetic ld.lld (no host libxml2.so.2 dependency; board 17334).",
)

def _unkernel_kwemu_impl(ctx):
    out_lib = ctx.actions.declare_file("out/libkwemu.a")
    zig_bin = ctx.file.zig_bin

    cmd = """set -euo pipefail
root="$PWD"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

src="$work/unkernel"
mkdir -p "$src"
cp -R "$root/gpl/unkernel/build.zig" "$root/gpl/unkernel/build.zig.zon" \\
    "$root/gpl/unkernel/include" "$root/gpl/unkernel/src" "$src/"
mkdir -p "$src/test"
cp -R "$root/gpl/unkernel/test/guest" "$src/test/"

export ZIG_GLOBAL_CACHE_DIR="$work/zig-global"
export ZIG_LOCAL_CACHE_DIR="$work/zig-local"
export HOME="$work/home"
mkdir -p "$ZIG_GLOBAL_CACHE_DIR" "$ZIG_LOCAL_CACHE_DIR" "$HOME"

(cd "$src" && "$root/{zig_bin}" build -Dkwemu-jit={jit_flag} --prefix "$work/out")
cp "$work/out/lib/libkwemu.a" "$root/{out_lib}"
""".format(
        zig_bin = zig_bin.path,
        jit_flag = "true" if ctx.attr.jit else "false",
        out_lib = out_lib.path,
    )

    ctx.actions.run_shell(
        inputs = ctx.files.srcs + ctx.files.zig_toolchain + [zig_bin],
        outputs = [out_lib],
        command = cmd,
        use_default_shell_env = True,
        mnemonic = "UnkernelKwemu",
        progress_message = "Building unkernel libkwemu.a (Zig 0.16.0, jit={})".format(ctx.attr.jit),
    )

    return [DefaultInfo(files = depset([out_lib]))]

unkernel_kwemu = rule(
    implementation = _unkernel_kwemu_impl,
    attrs = {
        "srcs": attr.label_list(mandatory = True, allow_files = True),
        "jit": attr.bool(default = False),
        "zig_toolchain": attr.label(
            default = "@unkernel_zig//:all",
            allow_files = True,
        ),
        "zig_bin": attr.label(
            default = "@unkernel_zig//:zig",
            allow_single_file = True,
        ),
    },
    doc = "Builds unkernel's wasm64 libkwemu.a static archive using pinned Zig 0.16.0.",
)

def _unkernel_dax_kernel_impl(ctx):
    out_dir = ctx.attr.out_name
    out_vmlinux = ctx.actions.declare_file("out/{}/vmlinux".format(out_dir))
    out_config = ctx.actions.declare_file("out/{}/config".format(out_dir))
    out_kit = ctx.actions.declare_directory("out/{}/kit".format(out_dir)) if ctx.attr.kit else None
    if not ctx.attr.kit and not ctx.file.kwemu:
        fail("{}: a kernel without kwemu runs no program, so it is a unikernel kit (kit = True)".format(ctx.label))
    clang_bin = ctx.file.clang_bin
    tc_root = clang_bin.dirname[:-len("/bin")]
    extra_patch_paths = sorted([f.path for f in ctx.files.extra_patches])
    extra_patch_list = " ".join(['"$root/{}"'.format(p) for p in extra_patch_paths])
    defconfigs_str = " ".join(ctx.attr.defconfigs)

    cmd = """set -euo pipefail
for tool in make gcc patch flex bison bc perl awk tar python3; do
    command -v "$tool" >/dev/null 2>&1 || {{ echo "missing required host build tool: $tool" >&2; exit 1; }}
done

root="$PWD"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

src="$work/linux"
out="$work/kout"
real_llvm="$work/real-llvm"
fake_llvm="$work/fake-llvm"
mkdir -p "$src" "$out" "$real_llvm" "$fake_llvm"

tar -xf "$root/{kernel_tar}" -C "$src"

# Apply unkernel's Linux patch series in exact series order.
while IFS= read -r p; do
    [[ -z "$p" || "$p" == "#"* ]] && continue
    patch -d "$src" -p1 -s < "$root/gpl/unkernel/kernel/patches/linux/$p"
done < "$root/gpl/unkernel/kernel/patches/linux/series"

# Apply cladefs overlay patches (e.g. kwdax atomic commit coalescing, board 17008).
# Validate unified diff hunk line counts first: GNU patch stops reading a patch file without
# failing if a hunk header undercounts its lines, which would silently drop subsequent hunks.
for p in {extra_patch_list}; do
    python3 - "$p" <<'PY'
import re, sys
path = sys.argv[1]
lines = open(path, "r", encoding="utf-8").read().splitlines()
i = 0
hunks = 0
while i < len(lines):
    m = re.match(r"^@@ -(\\d+)(?:,(\\d+))? \\+(\\d+)(?:,(\\d+))? @@", lines[i])
    if not m:
        i += 1
        continue
    hunks += 1
    want_old = int(m.group(2)) if m.group(2) is not None else 1
    want_new = int(m.group(4)) if m.group(4) is not None else 1
    got_old = got_new = 0
    i += 1
    while i < len(lines) and not lines[i].startswith(("@@ ", "diff --git ", "--- ")):
        line = lines[i]
        if line.startswith("+"):
            got_new += 1
        elif line.startswith("-"):
            got_old += 1
        elif line.startswith(" ") or line == "":
            got_old += 1
            got_new += 1
        elif line.startswith("\\\\ No newline"):
            pass
        else:
            raise SystemExit(f"{{path}}:{{i+1}}: unexpected hunk line: {{line!r}}")
        i += 1
    if (got_old, got_new) != (want_old, want_new):
        raise SystemExit(
            f"{{path}}: hunk #{{hunks}} line count mismatch: header (-{{want_old}}, +{{want_new}}) != body (-{{got_old}}, +{{got_new}})"
        )
if hunks == 0:
    raise SystemExit(f"{{path}}: no unified diff hunks found")
PY
    patch -d "$src" -p1 -s --fuzz=0 < "$p"
done

# Keep arch/wasm/include/asm/kw_emu.h synchronized with include/kw_emu.h (matches build.sh).
cp -L "$root/{kw_emu_h}" "$src/arch/wasm/include/asm/kw_emu.h"

# Assemble REAL_LLVM directory (pinned LLVM 22.1.8 prebuilt tools + patched wasm-ld).
tc="$root/{tc_root}"
export LD_LIBRARY_PATH="$tc/lib:${{LD_LIBRARY_PATH:-}}"
for t in clang llvm-ar llvm-nm llvm-objcopy llvm-objdump llvm-ranlib llvm-readelf llvm-strip; do
    ln -sf "$tc/bin/$t" "$real_llvm/$t"
done
ln -sf "$root/{wasm_ld}" "$real_llvm/wasm-ld"

cp -RL "$root/gpl/unkernel/kernel/tools/fake-llvm/." "$fake_llvm/"
chmod 755 "$fake_llvm"/*

# Raise wasm64 max linear memory from upstream's 16 GiB (1 << 34) to 1 TiB (1 << 40), matching
# arch/wasm MAX_PHYSMEM_BITS=40 and V8's !V8_ENABLE_SANDBOX kSpecMaxMemory64Pages=16,777,216 so
# cladefs-gofer can map cells up to cladefs_core::protocol::MAX_WINDOW (512 GiB; board 17016).
python3 - "$fake_llvm" <<'PY'
import pathlib, sys

fake_dir = pathlib.Path(sys.argv[1])
old = "MAX_MEMORY_WASM64 = 1 << 34"
new = "MAX_MEMORY_WASM64 = 1 << 40"
patched = 0
for name in ("clang", "ld.lld", "llvm-wrapper.py"):
    p = fake_dir / name
    if not p.exists():
        continue
    text = p.read_text()
    if old not in text:
        raise SystemExit(f"expected {{old!r}} in {{p}}")
    p.write_text(text.replace(old, new, 1))
    patched += 1
if patched == 0:
    raise SystemExit(f"no fake-llvm wrapper files found in {{fake_dir}}")
PY

commit="$(awk '$1 == "STABLE_CLADEFS_BUILD_COMMIT" {{ print substr($2, 1, 12); exit }}' "$root/{status_file}")"
export KBUILD_BUILD_USER=unkernel
export KBUILD_BUILD_HOST=unkernel
export KBUILD_BUILD_VERSION="${{commit:-bazel}}"
export KBUILD_BUILD_TIMESTAMP="{build_date}"

jobs="${{CLADEFS_UNKERNEL_JOBS:-$(nproc)}}"
make_cmd=(make -C "$src" O="$out" ARCH=wasm
    LLVM="$fake_llvm/" REAL_LLVM="$real_llvm/"
    CROSS_COMPILE=wasm64-unknown-unknown- HOSTCC=gcc
    KWEMU={kwemu})

"${{make_cmd[@]}}" {defconfigs}

# Verify every option set by {defconfigs} survived Kconfig (matches build.sh).
bad="$(cd "$src/arch/wasm/configs" && awk -v cfg="$out/.config" '
    function key(l) {{
        if (l ~ /^CONFIG_[A-Za-z0-9_]+=/) {{ sub(/=.*/, "", l); return l }}
        if (l ~ /^# CONFIG_[A-Za-z0-9_]+ is not set$/) {{ l = substr(l, 3); sub(/ is not set$/, "", l); return l }}
        return ""
    }}
    {{ k = key($0) }}
    k == "" {{ next }}
    FILENAME != cfg {{ want[k] = $0; next }}
    {{ have[k] = $0 }}
    END {{
        for (k in want) {{
            w = want[k]; h = (k in have) ? have[k] : "# " k " is not set"
            if (w ~ /^#/ ? h !~ /^#/ : w != h) print "  " w " (.config: " h ")"
        }}
    }}' {defconfigs} "$out/.config")"
if [[ -n "$bad" ]]; then
    echo "unkernel .config lacks required options:" >&2
    echo "$bad" >&2
    exit 1
fi

"${{make_cmd[@]}}" -j"$jobs" vmlinux

# A unikernel kit: the kernel as one relocatable object, its linker script with room for a fused
# guest's data before `_end`, and the kernel's UAPI headers for the guest's libc (unkernel's
# `kernel/build.sh unikernel-base`).
if [[ "{kit}" == "1" ]]; then
    kit="$root/{out_kit}"
    mkdir -p "$kit"
    python3 "$root/{kit_lds}" "$out/arch/wasm/kernel/vmlinux.lds" "$kit/vmlinux.lds"
    cp "$out/vmlinux.o" "$kit/vmlinux.o"
    cp "$out/init/version-timestamp.o" "$kit/version-timestamp.o"
    if [[ -f "$out/.vmlinux.export.o" ]]; then
        cp "$out/.vmlinux.export.o" "$kit/vmlinux.export.o"
    fi
    "${{make_cmd[@]}}" headers_install INSTALL_HDR_PATH="$work/uapi" >/dev/null
    cp -R "$work/uapi/include" "$kit/include"
fi

# Verify the linked vmlinux declares a 1 TiB (16,777,216-page) memory64 import when check_1tib=1.
if [[ "{check_1tib}" == "1" ]]; then
python3 - "$out/vmlinux" <<'PY'
import pathlib, sys

data = pathlib.Path(sys.argv[1]).read_bytes()
if data[:4] != bytes([0, 97, 115, 109]):
    raise SystemExit("vmlinux is not a WebAssembly binary")

def read_uleb(buf, pos):
    val = 0
    shift = 0
    while True:
        b = buf[pos]
        pos += 1
        val |= (b & 0x7F) << shift
        if (b & 0x80) == 0:
            return val, pos
        shift += 7

pos = 8
want_pages = (1 << 40) // 65536
found = None
while pos < len(data):
    sec_id = data[pos]
    pos += 1
    sec_len, pos = read_uleb(data, pos)
    sec_end = pos + sec_len
    if sec_id == 2:
        p = pos
        count, p = read_uleb(data, p)
        for _ in range(count):
            mlen, p = read_uleb(data, p)
            mod = data[p : p + mlen].decode("utf-8", "replace")
            p += mlen
            nlen, p = read_uleb(data, p)
            name = data[p : p + nlen].decode("utf-8", "replace")
            p += nlen
            kind = data[p]
            p += 1
            if kind == 0:
                _, p = read_uleb(data, p)
            elif kind == 1:
                p += 1
                flags = data[p]
                p += 1
                _, p = read_uleb(data, p)
                if flags & 0x01:
                    _, p = read_uleb(data, p)
            elif kind == 2:
                flags = data[p]
                p += 1
                min_p, p = read_uleb(data, p)
                max_p = None
                if flags & 0x01:
                    max_p, p = read_uleb(data, p)
                if mod == "env" and name == "memory":
                    found = (flags, min_p, max_p)
            elif kind == 3:
                p += 2
            elif kind == 4:
                p += 1
                _, p = read_uleb(data, p)
            else:
                raise SystemExit(f"unknown wasm import kind {{kind}}")
        break
    pos = sec_end

if found is None:
    raise SystemExit("vmlinux missing env.memory import")
flags, _min_p, max_p = found
if (flags & 0x04) == 0:
    raise SystemExit(f"vmlinux env.memory import is not memory64 (flags={{flags:#x}})")
if max_p != want_pages:
    raise SystemExit(f"vmlinux env.memory max={{max_p}} pages, want {{want_pages}} (1 TiB)")
PY
fi

cp "$out/vmlinux" "$root/{out_vmlinux}"
cp "$out/.config" "$root/{out_config}"
""".format(
        kernel_tar = ctx.file.kernel_archive.path,
        extra_patch_list = extra_patch_list,
        kw_emu_h = ctx.file.kw_emu_h.path,
        tc_root = tc_root,
        wasm_ld = ctx.file.wasm_ld.path,
        status_file = ctx.info_file.path,
        build_date = _KERNEL_BUILD_DATE,
        kwemu = '"$root/{}"'.format(ctx.file.kwemu.path) if ctx.file.kwemu else "",
        kit = "1" if ctx.attr.kit else "0",
        out_kit = out_kit.path if out_kit else "",
        kit_lds = ctx.file.kit_lds.path,
        defconfigs = defconfigs_str,
        check_1tib = "1" if ctx.attr.check_1tib else "0",
        out_vmlinux = out_vmlinux.path,
        out_config = out_config.path,
    )

    ctx.actions.run_shell(
        inputs = (
            ctx.files.linux_patches +
            ctx.files.extra_patches +
            ctx.files.fake_llvm +
            ctx.files.llvm_toolchain +
            [
                ctx.file.kernel_archive,
                ctx.file.kw_emu_h,
                ctx.file.wasm_ld,
                ctx.file.kit_lds,
                clang_bin,
                ctx.info_file,
            ] +
            ([ctx.file.kwemu] if ctx.file.kwemu else [])
        ),
        outputs = [out_vmlinux, out_config] + ([out_kit] if out_kit else []),
        command = cmd,
        use_default_shell_env = True,
        mnemonic = "UnkernelKernel",
        progress_message = "Building unkernel Wasm64 kernel ({})".format(out_dir),
    )

    return [
        DefaultInfo(files = depset([out_vmlinux, out_config] + ([out_kit] if out_kit else []))),
        OutputGroupInfo(
            vmlinux = depset([out_vmlinux]),
            config = depset([out_config]),
            kit = depset([out_kit] if out_kit else []),
        ),
    ]

unkernel_dax_kernel = rule(
    implementation = _unkernel_dax_kernel_impl,
    attrs = {
        "linux_patches": attr.label_list(mandatory = True, allow_files = True),
        "extra_patches": attr.label_list(default = [], allow_files = True),
        "fake_llvm": attr.label_list(mandatory = True, allow_files = True),
        "kw_emu_h": attr.label(mandatory = True, allow_single_file = True),
        "wasm_ld": attr.label(mandatory = True, allow_single_file = True),
        # Absent for a unikernel kit, whose guest programs are fused Wasm64 (AGENTS.md: never kwemu).
        "kwemu": attr.label(allow_single_file = True),
        "kit": attr.bool(
            default = False,
            doc = "Also emit the unikernel link kit (`kit` output group): vmlinux.o, vmlinux.lds, version-timestamp.o, the UAPI headers.",
        ),
        "kit_lds": attr.label(
            default = "//tools/bazel:unkernel_kit_lds.py",
            allow_single_file = True,
        ),
        "defconfigs": attr.string_list(default = ["kw_defconfig", "kw_dax.config"]),
        "out_name": attr.string(default = "vmlinux-dax"),
        "check_1tib": attr.bool(default = True),
        "kernel_archive": attr.label(
            default = "@unkernel_linux//:kernel.tar",
            allow_single_file = [".tar"],
        ),
        "llvm_toolchain": attr.label(
            default = "@unkernel_llvm_toolchain//:all",
            allow_files = True,
        ),
        "clang_bin": attr.label(
            default = "@unkernel_llvm_toolchain//:bin/clang",
            allow_single_file = True,
        ),
    },
    doc = "Builds an unkernel Wasm64 Linux kernel (vmlinux) with pinned LLVM/Zig toolchains, and with `kit`, the unikernel link kit its fused guests link against.",
)

def _unkernel_musl_sysroot_impl(ctx):
    out = ctx.actions.declare_directory("out/{}".format(ctx.attr.name))
    kit = ctx.files.kit
    if len(kit) != 1 or not kit[0].is_directory:
        fail("{}: kit must be one unikernel kit directory (an unkernel_dax_kernel's `kit` output group)".format(ctx.label))
    clang_bin = ctx.file.clang_bin
    tc_root = clang_bin.dirname[:-len("/bin")]

    cmd = """set -euo pipefail
root="$PWD"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# build-musl.sh runs inside an unkernel tree: give it the parts it reads, and musl's pinned
# tarball where its fetch_verified finds it (so it downloads nothing).
uk="$work/unkernel"
mkdir -p "$uk/kernel/tools" "$uk/vendor/downloads"
cp -L "$root/gpl/unkernel/kernel/tools/env.sh" "$uk/kernel/tools/env.sh"
cp -RL "$root/gpl/unkernel/unikernel" "$uk/unikernel"
cp -L "$root/{musl_tar}" "$uk/vendor/downloads/musl-{musl_version}.tar.gz"

# The kernel's UAPI headers go in first, so that musl's own POSIX headers win where both exist.
mkdir -p "$work/out/sysroot/include"
cp -R "$root/{kit}/include/." "$work/out/sysroot/include/"

export ZIG_GLOBAL_CACHE_DIR="$work/zig-global"
export ZIG_LOCAL_CACHE_DIR="$work/zig-local"
export HOME="$work/home"
mkdir -p "$HOME"
tc="$root/{tc_root}"
export LD_LIBRARY_PATH="$tc/lib:${{LD_LIBRARY_PATH:-}}"
CLANG="$tc/bin/clang" LLVM_AR="$tc/bin/llvm-ar" LLVM_RANLIB="$tc/bin/llvm-ranlib" \
    ZIG="$root/{zig_bin}" KW_UNIKERNEL_OUT="$work/out" JOBS="${{CLADEFS_UNKERNEL_JOBS:-$(nproc)}}" \
    bash "$uk/unikernel/musl/build-musl.sh"

# A sysroot missing either piece links programs that fail only once fused.
for f in lib/libc.a lib/crt0.o lib/libcompiler_rt.a include/kw_unikernel.h include/linux/types.h; do
    [[ -s "$work/out/sysroot/$f" ]] || {{ echo "wasm64 musl sysroot lacks $f" >&2; exit 1; }}
done
cp -R "$work/out/sysroot/." "$root/{out}/"
""".format(
        musl_tar = ctx.file.musl_archive.path,
        musl_version = ctx.attr.musl_version,
        kit = kit[0].path,
        tc_root = tc_root,
        zig_bin = ctx.file.zig_bin.path,
        out = out.path,
    )

    ctx.actions.run_shell(
        inputs = (
            ctx.files.srcs +
            ctx.files.llvm_toolchain +
            ctx.files.zig_toolchain +
            kit +
            [ctx.file.musl_archive, clang_bin, ctx.file.zig_bin]
        ),
        outputs = [out],
        command = cmd,
        use_default_shell_env = True,
        mnemonic = "UnkernelMusl",
        progress_message = "Building unkernel's wasm64 musl sysroot ({})".format(ctx.attr.name),
    )

    return [DefaultInfo(files = depset([out]))]

unkernel_musl_sysroot = rule(
    implementation = _unkernel_musl_sysroot_impl,
    attrs = {
        "srcs": attr.label_list(
            mandatory = True,
            allow_files = True,
            doc = "gpl/unkernel's unikernel/ tree and kernel/tools/env.sh.",
        ),
        "kit": attr.label(
            mandatory = True,
            doc = "The unikernel kit whose UAPI headers the sysroot takes.",
        ),
        "musl_archive": attr.label(
            default = "@unkernel_musl//:musl.tar.gz",
            allow_single_file = True,
        ),
        # Must match MUSL_VERSION in gpl/unkernel/unikernel/musl/build-musl.sh, which checks the
        # tarball against its own SHA-256.
        "musl_version": attr.string(default = "1.2.5"),
        "llvm_toolchain": attr.label(
            default = "@unkernel_llvm_toolchain//:all",
            allow_files = True,
        ),
        "clang_bin": attr.label(
            default = "@unkernel_llvm_toolchain//:bin/clang",
            allow_single_file = True,
        ),
        "zig_toolchain": attr.label(
            default = "@unkernel_zig//:all",
            allow_files = True,
        ),
        "zig_bin": attr.label(
            default = "@unkernel_zig//:zig",
            allow_single_file = True,
        ),
    },
    doc = "Builds unkernel's wasm64 musl sysroot (libc.a, crt0.o, compiler-rt, headers) that fused guest programs link against.",
)

# Compile flags of unkernel's wasm64 musl (build-musl.sh's WASM_FEATURES), which a guest program
# must share: Wasm exception handling carries its setjmp/longjmp.
_WASM64_GUEST_CFLAGS = [
    "--target=wasm64-unknown-unknown",
    "-mbulk-memory",
    "-msimd128",
    "-mrelaxed-simd",
    "-mtail-call",
    "-mextended-const",
    "-mexception-handling",
    "-mllvm",
    "-wasm-enable-sjlj",
    "-mllvm",
    "-wasm-use-legacy-eh=false",
    # The kernel is SMP and links against a shared memory.
    "-matomics",
]

# The kernel's own final link (fake-llvm's ld.lld wrapper and arch/wasm's LDFLAGS_vmlinux), with
# the 1 TiB memory cladefs's kernels take (MAX_MEMORY_WASM64, board 17016).
_FUSED_LINK_FLAGS = [
    "-mwasm64",
    "-no-gc-sections",
    "--no-merge-data-segments",
    "--no-entry",
    "--import-memory",
    "--shared-memory",
    # Its objects needn't all declare atomics: unkernel's musl is built without them (rekernel's
    # unikernel link passes it too).
    "--no-check-features",
    "--max-memory=1099511627776",
    "--import-undefined",
    "--error-limit=0",
    "--export-table",
    "--export=_start",
    "--export=ret_from_fork",
    "--export=kw_resume",
    "--export=wasm_host_irqs",
    "--export=linux_banner",
    "--export=_end",
    "--export=kw_prof",
    "--export-if-defined=kw_secondary_entry",
    "--export-if-defined=kw_secondary_resume",
    "--export-if-defined=__wasm_init_memory_flag",
    "--export-if-defined=kw_abi_version",
]

def _unkernel_fused_guest_impl(ctx):
    out = ctx.actions.declare_file("out/{}.wasm".format(ctx.attr.name))
    kit = ctx.files.kit
    sysroot = ctx.files.sysroot
    if len(kit) != 1 or not kit[0].is_directory:
        fail("{}: kit must be one unikernel kit directory".format(ctx.label))
    if len(sysroot) != 1 or not sysroot[0].is_directory:
        fail("{}: sysroot must be one wasm64 musl sysroot directory".format(ctx.label))
    clang_bin = ctx.file.clang_bin
    tc_root = clang_bin.dirname[:-len("/bin")]

    cmd = """set -euo pipefail
root="$PWD"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
tc="$root/{tc_root}"
export LD_LIBRARY_PATH="$tc/lib:${{LD_LIBRARY_PATH:-}}"
clang="$tc/bin/clang"
wasm_ld="$root/{wasm_ld}"
kit="$root/{kit}"
sysroot="$root/{sysroot}"

# 1. The program, compiled against the wasm64 musl.
objs=()
i=0
cflags=({cflags})
copts=({copts})
for src in {srcs}; do
    "$clang" "${{cflags[@]}}" ${{copts[@]+"${{copts[@]}}"}} -O2 -pthread -D__linux__ -D__unix__ \\
        -nostdinc -isystem "$sysroot/include" -c "$root/$src" -o "$work/prog_$i.o"
    objs+=("$work/prog_$i.o")
    i=$((i + 1))
done
for o in {objects}; do
    objs+=("$root/$o")
done

# 2. The program with its runtime as one relocatable object: crt0 (kw_unikernel_entry), musl,
#    compiler-rt. What it leaves undefined (kw_uk_syscall, ...) the kernel defines.
"$wasm_ld" -mwasm64 -r "${{objs[@]}}" "$sysroot/lib/crt0.o" \\
    "$sysroot/lib/libc.a" "$sysroot/lib/libcompiler_rt.a" -o "$work/program.o"

# 3. Every symbol it defines made local but the entry, its constructors deferred to the runner
#    crt0 calls once the kernel runs it.
"$root/{localize}" --keep kw_unikernel_entry --runner __uk_run_user_ctors \\
    "$work/program.o" "$work/program_local.o" "$work/ctors.S"
"$clang" "${{cflags[@]}}" -c "$work/ctors.S" -o "$work/ctors.o"

# 4. Fused with the kernel.
export_o=()
[[ -f "$kit/vmlinux.export.o" ]] && export_o=("$kit/vmlinux.export.o")
"$wasm_ld" --script="$kit/vmlinux.lds" {link_flags} \\
    "$kit/vmlinux.o" ${{export_o[@]+"${{export_o[@]}}"}} "$kit/version-timestamp.o" \\
    "$work/program_local.o" "$work/ctors.o" -o "$root/{out}"
""".format(
        tc_root = tc_root,
        wasm_ld = ctx.file.wasm_ld.path,
        kit = kit[0].path,
        sysroot = sysroot[0].path,
        srcs = _sh_words([f.path for f in ctx.files.srcs]),
        objects = _sh_words([f.path for f in ctx.files.objects]),
        cflags = _sh_words(_WASM64_GUEST_CFLAGS),
        copts = _sh_words(ctx.attr.copts),
        localize = ctx.executable._localize.path,
        link_flags = " ".join(_FUSED_LINK_FLAGS),
        out = out.path,
    )

    ctx.actions.run_shell(
        inputs = (
            ctx.files.srcs + ctx.files.objects + kit + sysroot + ctx.files.llvm_toolchain +
            [ctx.file.wasm_ld, clang_bin]
        ),
        tools = [ctx.executable._localize],
        outputs = [out],
        command = cmd,
        use_default_shell_env = True,
        mnemonic = "UnkernelFuse",
        progress_message = "Fusing {} into the unkernel kernel".format(ctx.label.name),
    )
    return [DefaultInfo(files = depset([out]))]

unkernel_fused_guest = rule(
    implementation = _unkernel_fused_guest_impl,
    attrs = {
        "srcs": attr.label_list(allow_files = [".c"], doc = "The program's C sources."),
        "objects": attr.label_list(
            allow_files = [".o", ".a"],
            doc = "The program's wasm64 objects or archives, built elsewhere (a Rust program's).",
        ),
        "copts": attr.string_list(),
        "kit": attr.label(mandatory = True, doc = "The unikernel kit (an unkernel_dax_kernel's `kit` group)."),
        "sysroot": attr.label(mandatory = True, doc = "The wasm64 musl sysroot (unkernel_musl_sysroot)."),
        "wasm_ld": attr.label(mandatory = True, allow_single_file = True),
        "llvm_toolchain": attr.label(
            default = "@unkernel_llvm_toolchain//:all",
            allow_files = True,
        ),
        "clang_bin": attr.label(
            default = "@unkernel_llvm_toolchain//:bin/clang",
            allow_single_file = True,
        ),
        "_localize": attr.label(
            default = "//crates/fused_guest:fused-guest-localize",
            executable = True,
            cfg = "exec",
        ),
    },
    doc = "Links a guest program into the unkernel kernel as one Wasm module (a fused guest; AGENTS.md: never kwemu).",
)

def _unkernel_wasm2c_impl(ctx):
    out_bin = ctx.actions.declare_file("out/wasm2c")
    clang_bin = ctx.file.clang_bin
    cmake_bin = ctx.file.cmake_bin
    ninja_bin = ctx.file.ninja_bin
    tc_root = clang_bin.dirname[:-len("/bin")]

    cmd = """set -euo pipefail
root="$PWD"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

tc="$root/{tc_root}"
cmake_bin="$root/{cmake_bin}"
ninja_bin="$root/{ninja_bin}"
export LD_LIBRARY_PATH="$tc/lib:${{LD_LIBRARY_PATH:-}}"
export PATH="$tc/bin:$(dirname "$cmake_bin"):$(dirname "$ninja_bin"):$PATH"
jobs="${{CLADEFS_UNKERNEL_JOBS:-$(nproc)}}"

cp -RL "$root/gpl/wabt" "$work/wabt"
chmod -R u+w "$work/wabt"

"$cmake_bin" -G Ninja -S "$work/wabt" -B "$work/bld" \\
    -DCMAKE_MAKE_PROGRAM="$ninja_bin" \\
    -DCMAKE_BUILD_TYPE=Release \\
    -DCMAKE_C_COMPILER="$tc/bin/clang" \\
    -DCMAKE_CXX_COMPILER="$tc/bin/clang++" \\
    -DBUILD_TESTS=OFF \\
    -DBUILD_LIBWASM=OFF \\
    -DUSE_INTERNAL_SHA256=ON

"$ninja_bin" -C "$work/bld" -j"$jobs" wasm2c
cp "$work/bld/wasm2c" "$root/{out_bin}"
chmod 755 "$root/{out_bin}"
""".format(
        tc_root = tc_root,
        cmake_bin = cmake_bin.path,
        ninja_bin = ninja_bin.path,
        out_bin = out_bin.path,
    )

    ctx.actions.run_shell(
        inputs = ctx.files.wabt_srcs + ctx.files.llvm_toolchain + ctx.files.cmake_files + [
            clang_bin,
            cmake_bin,
            ninja_bin,
        ],
        outputs = [out_bin],
        command = cmd,
        use_default_shell_env = True,
        mnemonic = "UnkernelWasm2c",
        progress_message = "Building unkernel wasm2c (wabt, zero Node.js)",
    )
    return [DefaultInfo(files = depset([out_bin]), executable = out_bin)]

unkernel_wasm2c = rule(
    implementation = _unkernel_wasm2c_impl,
    attrs = {
        "wabt_srcs": attr.label_list(mandatory = True, allow_files = True),
        "llvm_toolchain": attr.label(
            default = "@unkernel_llvm_toolchain//:all",
            allow_files = True,
        ),
        "clang_bin": attr.label(
            default = "@unkernel_llvm_toolchain//:bin/clang",
            allow_single_file = True,
        ),
        "cmake_files": attr.label(
            default = "@unkernel_cmake//:all",
            allow_files = True,
        ),
        "cmake_bin": attr.label(
            default = "@unkernel_cmake//:bin/cmake",
            allow_single_file = True,
        ),
        "ninja_bin": attr.label(
            default = "@unkernel_ninja//:ninja",
            allow_single_file = True,
        ),
    },
    doc = "Builds unkernel's patched wasm2c transpiler (with WASM_RT_DAX support) without Node.js.",
)

def _unkernel_w2c_archive_impl(ctx):
    out_lib = ctx.actions.declare_file("out/lib{}.a".format(ctx.attr.lib_name))
    clang_bin = ctx.file.clang_bin
    tc_root = clang_bin.dirname[:-len("/bin")]
    dax_flag = "-DWASM_RT_DAX=1" if ctx.attr.dax else ""
    mem_mib = ctx.attr.default_mem_mib

    cmd = """set -euo pipefail
root="$PWD"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

tc="$root/{tc_root}"
export LD_LIBRARY_PATH="$tc/lib:${{LD_LIBRARY_PATH:-}}"
cc="$tc/bin/clang"
ar="$tc/bin/llvm-ar"
jobs="${{CLADEFS_UNKERNEL_JOBS:-$(nproc)}}"

"$root/{wasm2c}" "$root/{vmlinux}" \\
    --no-debug-names \\
    --module-name=uk \\
    --num-outputs={shards} \\
    -o "$work/uk.c"

cat > "$work/uk_embedded_meta.c" <<'EOF'
#include <stddef.h>
const unsigned char uk_embedded_initrd[1] = {{0}};
const size_t uk_embedded_initrd_len = 0ULL;
const char uk_embedded_cmdline[] = "console=hvc0 quiet";
const size_t uk_embedded_mem_mib = {mem_mib}ULL;
EOF

rt_dir="$root/gpl/wabt/wasm2c"
inc_dir="$root/gpl/unkernel/unikernel/include"
simde_dir="$root/gpl/wabt/third_party/simde"
cp "$root/gpl/unkernel/unikernel/tools/wasm2c-host.c" "$work/wasm2c-host.c"
# Expose full DAX linear-memory pages via `memory.size` (so Linux `arch/wasm` sets
# `wasm_linear_end = dax_total_bytes` for `kwdax` windows at >= 4 GiB) while keeping
# `mem.size = ram_bytes` so RAM accesses stay on the fast path and DAX accesses fault through
# `wasm_rt_dax_slow_check`.
python3 - "$work/wasm2c-host.c" <<'PY'
import pathlib, sys
p = pathlib.Path(sys.argv[1])
old = "\\t\\tvm->env.mem.pages = pages;\\n\\t\\tvm->env.mem.max_pages = pages;\\n\\t\\tvm->env.mem.size = ram_bytes;"
new = "\\t\\tu64 total_pages = vm->dax_total_bytes / 65536ULL;\\n\\t\\tvm->env.mem.pages = total_pages;\\n\\t\\tvm->env.mem.max_pages = total_pages;\\n\\t\\tvm->env.mem.size = ram_bytes;"
text = p.read_text()
if old not in text:
    raise SystemExit("expected DAX mem.pages initialization in wasm2c-host.c")
p.write_text(text.replace(old, new, 1))
PY
host_c="$work/wasm2c-host.c"

base_flags=(
    -O3
    -fstack-protector-strong
    -ftrivial-auto-var-init=zero
    -DKW_W2C_LIB=1
    -DWASM_RT_SKIP_SIGNAL_RECOVERY=1
    -DWASM_RT_FIXED_MEMORY_SIZE=1
    -DWASM_RT_SINGLE_THREAD_UNWIND=1
    {dax_flag}
    "-I$rt_dir"
    "-I$inc_dir"
    "-I$work"
)
if [[ -d "$simde_dir" ]]; then
    base_flags+=("-I$simde_dir")
fi

# Compile runtime, host, meta, and sharded generated C files in parallel.
srcs=(
    "$rt_dir/wasm-rt-impl.c"
    "$rt_dir/wasm-rt-mem-impl.c"
    "$rt_dir/wasm-rt-exceptions-impl.c"
    "$host_c"
    "$work/uk_embedded_meta.c"
)
for f in "$work"/uk.c "$work"/uk_*.c; do
    [[ -f "$f" ]] || continue
    [[ "$f" == "$work/uk_embedded_meta.c" ]] && continue
    srcs+=("$f")
done

pids=()
objs=()
idx=0
for src in "${{srcs[@]}}"; do
    obj="$work/obj_${{idx}}.o"
    objs+=("$obj")
    idx=$((idx + 1))
    extra=()
    if [[ "$src" == "$work/uk"* && "$src" != "$work/uk_embedded_meta.c" ]]; then
        extra+=(-Wno-unused-function -Wno-unused-variable -Wno-unused-but-set-variable -Wno-parentheses-equality)
    fi
    "$cc" "${{base_flags[@]}}" ${{extra[@]+"${{extra[@]}}"}} -c "$src" -o "$obj" &
    pids+=($!)
    if [[ ${{#pids[@]}} -ge $jobs ]]; then
        wait "${{pids[0]}}"
        pids=("${{pids[@]:1}}")
    fi
done
for pid in "${{pids[@]}}"; do
    wait "$pid"
done

"$ar" rcs "$root/{out_lib}" "${{objs[@]}}"
""".format(
        tc_root = tc_root,
        wasm2c = ctx.file.wasm2c.path,
        vmlinux = ctx.file.vmlinux.path,
        shards = ctx.attr.shards,
        mem_mib = mem_mib,
        dax_flag = dax_flag,
        out_lib = out_lib.path,
    )

    ctx.actions.run_shell(
        inputs = ctx.files.runtime_srcs + ctx.files.llvm_toolchain + [
            ctx.file.wasm2c,
            ctx.file.vmlinux,
            clang_bin,
        ],
        outputs = [out_lib],
        command = cmd,
        use_default_shell_env = True,
        mnemonic = "UnkernelW2cLib",
        progress_message = "Transpiling & compiling lib{}.a (wasm2c AOT, dax={})".format(
            ctx.attr.lib_name,
            ctx.attr.dax,
        ),
    )
    return [DefaultInfo(files = depset([out_lib]))]

unkernel_w2c_archive = rule(
    implementation = _unkernel_w2c_archive_impl,
    attrs = {
        "vmlinux": attr.label(mandatory = True, allow_single_file = True),
        "wasm2c": attr.label(mandatory = True, allow_single_file = True),
        "runtime_srcs": attr.label_list(mandatory = True, allow_files = True),
        "lib_name": attr.string(default = "unkernel_dax_w2c"),
        "dax": attr.bool(default = True),
        "shards": attr.int(default = 32),
        "default_mem_mib": attr.int(default = 256),
        "llvm_toolchain": attr.label(
            default = "@unkernel_llvm_toolchain//:all",
            allow_files = True,
        ),
        "clang_bin": attr.label(
            default = "@unkernel_llvm_toolchain//:bin/clang",
            allow_single_file = True,
        ),
    },
    doc = "Transpiles a wasm64 vmlinux via wasm2c and compiles a static library archive (zero Node.js).",
)

def _unkernel_w2c_bin_impl(ctx):
    out_bin = ctx.actions.declare_file("out/{}".format(ctx.attr.bin_name))
    clang_bin = ctx.file.clang_bin
    tc_root = clang_bin.dirname[:-len("/bin")]
    rust_lld, rust_files = _rust_lld(ctx)

    cmd = """set -euo pipefail
root="$PWD"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

tc="$root/{tc_root}"
export LD_LIBRARY_PATH="$tc/lib:${{LD_LIBRARY_PATH:-}}"
cc="$tc/bin/clang"
jobs="${{CLADEFS_UNKERNEL_JOBS:-$(nproc)}}"

"$root/{wasm2c}" "$root/{vmlinux}" {wasm2c_flags} \\
    --no-debug-names \\
    --module-name=uk \\
    --num-outputs={shards} \\
    -o "$work/uk.c"

cat > "$work/uk_embedded_meta.c" <<'EOF'
#include <stddef.h>
const unsigned char uk_embedded_initrd[1] = {{0}};
const size_t uk_embedded_initrd_len = 0ULL;
const char uk_embedded_cmdline[] = "console=hvc0 quiet";
const size_t uk_embedded_mem_mib = 128ULL;
EOF

rt_dir="$root/gpl/wabt/wasm2c"
inc_dir="$root/gpl/unkernel/unikernel/include"
simde_dir="$root/gpl/wabt/third_party/simde"
cp "$root/gpl/unkernel/unikernel/tools/wasm2c-host.c" "$work/wasm2c-host.c"
chmod u+w "$work/wasm2c-host.c"
# cladefs's overlays on the host (gpl/patches/host), each applying exactly.
for p in {host_patches}; do
    patch --fuzz=0 -s "$work/wasm2c-host.c" < "$root/$p"
done
# Expose full DAX linear-memory pages via `memory.size` (so Linux `arch/wasm` sets
# `wasm_linear_end = dax_total_bytes` for `kwdax` windows at >= 4 GiB) while keeping
# `mem.size = ram_bytes` so RAM accesses stay on the fast path and DAX accesses fault through
# `wasm_rt_dax_slow_check`.
python3 - "$work/wasm2c-host.c" <<'PY'
import pathlib, sys
p = pathlib.Path(sys.argv[1])
old = "\\t\\tvm->env.mem.pages = pages;\\n\\t\\tvm->env.mem.max_pages = pages;\\n\\t\\tvm->env.mem.size = ram_bytes;"
new = "\\t\\tu64 total_pages = vm->dax_total_bytes / 65536ULL;\\n\\t\\tvm->env.mem.pages = total_pages;\\n\\t\\tvm->env.mem.max_pages = total_pages;\\n\\t\\tvm->env.mem.size = ram_bytes;"
text = p.read_text()
if old not in text:
    raise SystemExit("expected DAX mem.pages initialization in wasm2c-host.c")
p.write_text(text.replace(old, new, 1))
PY
host_c="$work/wasm2c-host.c"

base_flags=(
    -O3
    -fstack-protector-strong
    -ftrivial-auto-var-init=zero
    -DWASM_RT_FIXED_MEMORY_SIZE=1
    -DWASM_RT_SINGLE_THREAD_UNWIND=1
    {shared_memory_cflags}
    "-I$rt_dir"
    "-I$inc_dir"
    "-I$work"
)
if [[ -d "$simde_dir" ]]; then
    base_flags+=("-I$simde_dir")
fi

srcs=(
    "$rt_dir/wasm-rt-impl.c"
    "$rt_dir/wasm-rt-mem-impl.c"
    "$rt_dir/wasm-rt-exceptions-impl.c"
    "$host_c"
    "$work/uk_embedded_meta.c"
)
for f in "$work"/uk.c "$work"/uk_*.c; do
    [[ -f "$f" ]] || continue
    [[ "$f" == "$work/uk_embedded_meta.c" ]] && continue
    srcs+=("$f")
done

pids=()
objs=()
idx=0
for src in "${{srcs[@]}}"; do
    obj="$work/obj_${{idx}}.o"
    objs+=("$obj")
    idx=$((idx + 1))
    extra=()
    if [[ "$src" == "$work/uk"* && "$src" != "$work/uk_embedded_meta.c" ]]; then
        extra+=(-Wno-unused-function -Wno-unused-variable -Wno-unused-but-set-variable -Wno-parentheses-equality)
    fi
    "$cc" "${{base_flags[@]}}" ${{extra[@]+"${{extra[@]}}"}} -c "$src" -o "$obj" &
    pids+=($!)
    if [[ ${{#pids[@]}} -ge $jobs ]]; then
        wait "${{pids[0]}}"
        pids=("${{pids[@]:1}}")
    fi
done
for pid in "${{pids[@]}}"; do
    wait "$pid"
done

"$cc" -O3 --ld-path="$root/{rust_lld}" "${{objs[@]}}" -lpthread -lm -o "$root/{out_bin}"
chmod 755 "$root/{out_bin}"
""".format(
        tc_root = tc_root,
        rust_lld = rust_lld.path,
        wasm2c = ctx.file.wasm2c.path,
        vmlinux = ctx.file.vmlinux.path,
        shards = ctx.attr.shards,
        out_bin = out_bin.path,
        wasm2c_flags = "--enable-threads" if ctx.attr.shared_memory else "",
        shared_memory_cflags = "-DUK_SHARED_MEMORY=1" if ctx.attr.shared_memory else "",
        host_patches = _sh_words([f.path for f in ctx.files.host_patches]),
    )

    ctx.actions.run_shell(
        inputs = depset(
            direct = ctx.files.runtime_srcs + ctx.files.host_patches + ctx.files.llvm_toolchain + [
                ctx.file.wasm2c,
                ctx.file.vmlinux,
                clang_bin,
            ],
            transitive = [rust_files],
        ),
        outputs = [out_bin],
        command = cmd,
        use_default_shell_env = True,
        mnemonic = "UnkernelW2cBin",
        progress_message = "Transpiling & linking {} (wasm2c AOT, zero Node.js)".format(
            ctx.attr.bin_name,
        ),
    )
    return [DefaultInfo(files = depset([out_bin]), executable = out_bin)]

unkernel_w2c_bin = rule(
    implementation = _unkernel_w2c_bin_impl,
    toolchains = ["@rules_rust//rust:toolchain_type"],
    attrs = {
        "shared_memory": attr.bool(
            default = False,
            doc = "The kernel is SMP and imports a shared memory (a fused guest's): wasm2c --enable-threads, host -DUK_SHARED_MEMORY.",
        ),
        "host_patches": attr.label_list(
            default = [],
            allow_files = [".patch"],
            doc = "cladefs's overlays on gpl/unkernel's wasm2c-host.c (gpl/patches/host).",
        ),
        "vmlinux": attr.label(mandatory = True, allow_single_file = True),
        "wasm2c": attr.label(mandatory = True, allow_single_file = True),
        "runtime_srcs": attr.label_list(mandatory = True, allow_files = True),
        "bin_name": attr.string(default = "unkernel-fs-hardened"),
        "shards": attr.int(default = 16),
        "llvm_toolchain": attr.label(
            default = "@unkernel_llvm_toolchain//:all",
            allow_files = True,
        ),
        "clang_bin": attr.label(
            default = "@unkernel_llvm_toolchain//:bin/clang",
            allow_single_file = True,
        ),
    },
    doc = "Transpiles a wasm64 vmlinux via wasm2c and links a standalone executable (zero Node.js).",
)
