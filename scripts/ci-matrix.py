#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Computes the CI job matrices and job flags for .github/workflows/ci.yml.

All Linux and macOS Rust, Go, guest-test, Firecracker, madsim, shuttle/loom, sim, clippy, soak,
object-stores, guide, Cloudflare Worker (`workers/cladefs-gc`), and musl-release CI jobs build and
test via Bazel (`./.github/actions/bazel` with `lld` on Linux and Apple ld on macOS). Only
`deny`, `firecracker-lock`, and `firecracker-series` stay outside Bazel.

On full runs, `push` (main), `workflow_dispatch` and `schedule` (nightly), every Linux part (full
workspace, unified clippy, sim, 200-seed madsim + rule searches, shuttle, scripts with
Coccinelle, guest, go, firecracker, worker), full macOS suite (workspace + guest), object-stores,
soak, and musl-release run in full.

On `pull_request`, PR feedback stays fast and avoids runner queue starvation across all PR checks:
- `macos` is skipped on PRs by default. With --macos-compile, Rust PRs compile only
  (full macOS workspace + guest run on full runs,
  and `macos (shuttle)` / `macos (madsim)` run in `nightly.yml`).
- FUSE is dropped from PR CI (`fuse3` is not installed and FUSE tests are excluded from PR `unit`
  runs; `cladefsd` pure-Rust FUSE unit tests still run in `workspace` on `push: main`, and root
  FUSE disk tests run via `scripts/test-fuse-disks.sh`).
- `object-stores` (3m) runs on PRs that change what its tests build of the daemon, or its scripts:
  a daemon change broke one of its KMS tests on main, unseen for four days (#428).
- `soak`, `fuzz`, and `RPC latency` are skipped on PRs
  and run post-merge on `push: main` / nightly (`hunt.yml` also runs `soak` 30m/night).
  `musl-release` runs on nightly (`schedule`), `workflow_dispatch`, and `release.yml`.
- Rust PRs run one warm Bazel `unit` job (remaining tests, FUSE and RPC latency excluded), one unified Bazel
  `clippy` job (`.rmeta`-only rustfmt + core + the VM tests (`guest/tests`) + shuttle/loom +
  strict libmachine + madsim; PRs that change only the VM tests run it too), one
  Bazel `madsim` job (`fuzz-madsim` + targeted regression seeds + 20 fresh + `cold_base` and the
  corpus once, no rule searches), `shuttle`, and fast `scripts` (only unkernel, no rustup, no redundant
  firecracker-lock, Coccinelle on guest, rule or installer changes). Keeping each suite on a single warm Bazel server
  avoids duplicating 5-7m of workspace compilation and cache churn across tiny shards while
  preserving 100% of test coverage.
- Top-level auxiliary jobs (`firecracker-lock`, `deny`, `formats` proto compat, `ops-examples`,
  `firecracker-series`, `unkernel-sanitizers`) are path-filtered via `changes` outputs rather than running on every PR,
  and lightweight git-only checks (`test-weakening`, `format-freeze`, `firecracker-forward`) run
  directly inside `changes`.
- `guest`, `go`, `firecracker`, `worker`, `shuttle`, `madsim`, `clippy`, and `unit` are
  path-filtered on PRs, ignoring Markdown docs and hand-mutants under `crates/`, and routing
  subsystem-specific `tools/bazel/*` files (such as `guest_kernel.bzl` or `wasm.bzl`) only to
  the subsystem that loads them.
"""

import argparse
import json
import re
import sys

# Minimal apt packages per Linux CI job class (no fuse3: nothing in ci.yml mounts FUSE), past the
# lld every Bazel job's exec links take, which ./.github/actions/bazel installs (board 17457).
TEST_RUNTIME_PACKAGES = "elfutils sqlite3"

# Board 17858: Bazel's exclusive tag serializes test actions but leaves the
# measurement in the same VM after the whole suite and its disk traffic.
LATENCY_TARGET = "//crates/cladefs:latency_budget_test"
# The guest tests' host half, which the suite builds but doesn't run. It calls cladefsd's control
# API: a pull request that changes only that API runs no job `guest`, and broke it unseen (#447).
GUEST_CASES_TARGET = "//guest/tests/test_cases:test_cases_host"
# One Bazel invocation shares dependency builds and saves one workspace archive.
SUITE_TARGETS = f"//crates/... {GUEST_CASES_TARGET} -{LATENCY_TARGET}"

# Files under crates/ that do not affect Bazel or Cargo builds (docs and hand-mutants only;
# BUILD.bazel and *.bzl DO affect Bazel CI jobs).
NON_CODE_IN_CRATES = re.compile(
    r"^crates/(?:.*/)?(?:[^/]+\.md$|mutants(?:\.sh|/.*)$)"
)

# Subsystem-scoped helpers under tools/bazel/ that are only loaded by one subsystem (verified
# against BUILD.bazel / MODULE.bazel). Any other or newly added file under tools/bazel/ still
# falls through to BAZEL_CORE (fail-safe default).
BAZEL_SCOPED_TOOLS = (
    r"guest_kernel\.bzl|kernel\.bzl|wasm\.bzl|run_worker_check\.sh|"
    r"firecracker_seccomp_build\.rs|opt_binary\.bzl|run_spec_model\.sh|run_py_with_rust\.sh|"
    r"unkernel\.bzl|unkernel_kernel\.bzl"
)

# Path patterns that trigger each subsystem on pull_request.
# Always include .github/workflows/ci.yml and scripts/ci-matrix.py so CI changes self-test.
CI_SELF = r"(\.github/workflows/ci\.yml$|scripts/ci-matrix\.py$|scripts/ci-linux-test\.sh$)"
RUST_CORE = r"(Cargo\.(toml|lock)$|\.cargo/|rust-toolchain\.toml$|\.config/nextest\.toml$|scripts/(test\.sh|lib/bazel-test\.sh)$)"
BAZEL_CORE = (
    rf"(\.bazelrc$|\.bazelversion$|MODULE\.bazel(\.lock)?$|^BUILD\.bazel$|"
    rf"tools/platforms/|tools/bazel/(?!({BAZEL_SCOPED_TOOLS})$)|\.github/actions/bazel/)"
)

PATTERNS = {
    "rust": re.compile(
        r"^(crates/|formats/|clippy\.toml$|rustfmt\.toml$|"
        rf"tools/bazel/(unkernel|unkernel_kernel)\.bzl$|{BAZEL_CORE}|{RUST_CORE}|{CI_SELF})"
    ),
    "madsim": re.compile(
        r"^(crates/(node_local|host_fs|bucket_cell|local_cell|cladefs_core|cladefs_fs|"
        r"cladefs_wire|cladefsd|cladefs|cladefs_model|libcladefs|sqlite_cladefs|extent_frame|extent_keys|formats|"
        r"formats_macros|base32_id|extent_device|block_device|cladefs_config|cladefs_proto|"
        rf"gcs_proto|fault_injection|unkernel_host)/|scripts/madsim-seeds\.py$|{BAZEL_CORE}|{RUST_CORE}|{CI_SELF})"
    ),
    "shuttle": re.compile(
        r"^(crates/(local_cell|cladefs_core|cladefsd|virtio_extent|host_fs|bucket_cell|"
        rf"extent_frame|extent_keys|formats|formats_macros|base32_id|extent_device|block_device)/|{BAZEL_CORE}|{RUST_CORE}|{CI_SELF})"
    ),
    "guest": re.compile(
        r"^(guest/|crates/(virtio_extent|libmachine|libmachine_agent|"
        r"libmachine_firecracker|machined)/|tools/bazel/(guest_kernel|kernel)\.bzl$|"
        rf"Cargo\.lock$|{BAZEL_CORE}|scripts/(test\.sh|lib/bazel-test\.sh)$|{CI_SELF})"
    ),
    "vm_tests": re.compile(r"^guest/tests/"),
    "go": re.compile(
        rf"^(go/|crates/cladefs_proto/|{BAZEL_CORE}|scripts/test\.sh$|{CI_SELF})"
    ),
    "firecracker": re.compile(
        r"^(vendor/(firecracker|BUILD\.bazel)|crates/(virtio_extent|cladefs_wire)/|"
        r"tools/bazel/(firecracker_seccomp_build\.rs|opt_binary\.bzl)$|"
        rf"Cargo\.lock$|{BAZEL_CORE}|scripts/(firecracker-cargo\.sh|test\.sh|lib/bazel-test\.sh)$|{CI_SELF})"
    ),
    "worker": re.compile(
        # A storage version raised in crates/formats changes which buckets the collector takes.
        r"^(workers/|crates/(gc_wasm|formats)/|tools/bazel/(wasm\.bzl|run_worker_check\.sh)$|"
        rf"Cargo\.lock$|{BAZEL_CORE}|scripts/test\.sh$|{CI_SELF})"
    ),
    "cocci": re.compile(
        rf"^(guest/|\.github/actions/apt-install/|scripts/cocci|scripts/tests/test_cocci_guest\.py$|{CI_SELF})"
    ),
    "scripts": re.compile(
        r"^(scripts/|gpl/|crates/.*/mutants|vendor/firecracker\.lock$|"
        rf"tools/bazel/(run_py_with_rust\.sh|run_spec_model\.sh)$|{CI_SELF})"
    ),
    "firecracker_lock": re.compile(
        r"^(Cargo\.(toml|lock)$|crates/[^/]+/Cargo\.toml$|vendor/firecracker($|\.lock$)|"
        rf"scripts/firecracker-cargo\.sh$|{CI_SELF})"
    ),
    "deny": re.compile(
        r"^(Cargo\.(toml|lock)$|crates/[^/]+/Cargo\.toml$|guest/tests/(?:.*/)?Cargo\.(toml|lock)$|"
        r"vendor/firecracker($|\.lock$)|deny\.toml$|rust-toolchain\.toml$|"
        rf"scripts/(audit|firecracker-cargo)\.sh$|{CI_SELF})"
    ),
    "proto_compat": re.compile(
        rf"^(crates/(cladefs_proto|machined)/proto/|go/(compat|buf)\.sh$|{CI_SELF})"
    ),
    "ops_examples": re.compile(
        rf"^(docs/examples/|scripts/check-alerts\.sh$|{CI_SELF})"
    ),
    "firecracker_series": re.compile(
        r"^(vendor/firecracker($|\.(base|rewrites)$)|scripts/firecracker-series-check\.sh$)"
    ),
    # The tests against real object stores and KMSes, which no other job of a PR runs.
    "object_stores": re.compile(
        r"^(crates/(extent_keys|bucket_cell|local_cell|cladefs_core|cladefsd|cladefs)/|"
        r"scripts/test-(rustfs|azurite|local-kms|openbao)\.sh$|"
        r"scripts/lib/(containers|openbao|rustfs|test-kms)\.sh$|"
        rf"{BAZEL_CORE}|{RUST_CORE}|{CI_SELF})"
    ),
    # What goes into a fused guest: gpl/ (its submodules' pointers too), and the rules, toolchain
    # pins and configs that build it. Each --config=unkernel-* compiles the module and its host
    # differently, and unkernel-tsan checks what the module calls: a submodule bump tried on
    # unkernel-fast alone broke it, unseen until Hunt (board 19722).
    "unkernel_sanitizers": re.compile(
        r"^(gpl/|\.bazelrc$|tools/bazel/(unkernel|unkernel_kernel)\.bzl$|"
        r"tools/bazel/(wasm_function_names|unkernel_kit_lds)\.py$|crates/fused_guest/)"
    ),
    # Real-kernel Falsim smoke (`uffd_commit_vq`): covers Linux UFFD + F_COMMIT_VQ + O_DIRECT +
    # VirtIO disk power-loss faults + tools/falsim harness packaging without overlapping MadSim.
    "falsim_smoke": re.compile(
        r"^(tools/falsim/|scripts/tests/falsim_native\.py$|crates/(cladefsd|local_cell|bucket_cell|cladefs_core|cladefs|cladefs_model|falsim_harness|"
        r"sqlite_cladefs|cladefs_wire|cladefs_proto|extent_frame|extent_keys|formats|"
        rf"formats_macros|base32_id|extent_device|block_device|cladefs_config)/|"
        rf"{BAZEL_CORE}|{RUST_CORE}|{CI_SELF})"
    ),
}


def matches_any(files, key):
    pat = PATTERNS[key]
    if key == "scripts":
        candidates = files
    else:
        candidates = [path for path in files if not NON_CODE_IN_CRATES.search(path)]
    return any(pat.search(path) for path in candidates)


def linux_entry(name, parts, **overrides):
    entry = {
        "name": name,
        "parts": parts,
        "packages": "",
        "extra_args": "",
        "use_bazel": True,
        "cache_key": parts,
        "free_disk": False,
        "submodules": False,
        "skip_cocci": False,
        "skip_firecracker_lock": False,
        "skip_fuse": False,
        "unit_targets": "",
        "workspace_targets": "",
        "clippy_part": "",
        "madsim_seeds": 20,
        "madsim_searches": 0,
        "madsim_shard": "",
        "madsim_targeted_regressions": False,
        "fuzz_secs": "",
    }
    entry.update(overrides)
    return entry


# Runs of the whole tree as it is, with no commits to compare: by hand and nightly.
WHOLE_TREE_EVENTS = ("workflow_dispatch", "schedule")


def compute(event, files, *, firecracker_moved=False, macos_compile=False):
    full = event != "pull_request"

    def want(key):
        return full or matches_any(files, key)

    linux = []
    if want("rust"):
        if full:
            linux.append(linux_entry(
                "workspace",
                "workspace",
                packages=TEST_RUNTIME_PACKAGES,
                workspace_targets=SUITE_TARGETS,
                free_disk=True,
            ))
            linux.append(linux_entry(
                "RPC latency",
                "workspace",
                packages=TEST_RUNTIME_PACKAGES,
                workspace_targets=LATENCY_TARGET,
                skip_fuse=False,
                cache_key="latency",
            ))
            linux.append(linux_entry(
                "fuzz",
                "fuzz",
                cache_key="fuzz",
                fuzz_secs="5",
            ))
        else:
            linux.append(linux_entry(
                "unit",
                "unit",
                packages=TEST_RUNTIME_PACKAGES,
                # The same tests' builds as main's `workspace`, whose cache a PR can restore.
                cache_key="workspace",
                free_disk=True,
                skip_fuse=True,
                unit_targets=SUITE_TARGETS,
            ))

    # Lints the VM tests too, which build against the daemon's crates: a change to either.
    if want("rust") or want("vm_tests"):
        linux.append(linux_entry(
            "clippy",
            "clippy",
            cache_key="clippy",
            clippy_part="all",
        ))

    if want("madsim"):
        # `fuzz-madsim` builds the exact same `--config=madsim` graph as `madsim` and runs in ~8s:
        # running both in one job avoids duplicating a full `--config=madsim` build and runner slot.
        if full:
            linux.append(linux_entry(
                "madsim",
                "madsim",
                cache_key="madsim",
                madsim_seeds=200,
                madsim_searches=1,
                madsim_targeted_regressions=False,
                fuzz_secs="5",
            ))
        else:
            linux.append(linux_entry(
                "madsim",
                "madsim",
                cache_key="madsim",
                madsim_seeds=20,
                madsim_searches=0,
                madsim_targeted_regressions=True,
                fuzz_secs="2",
            ))

    if want("shuttle"):
        linux.append(linux_entry("shuttle", "shuttle"))

    # Always run scripts when scripts/rust/guest/cocci changed, or on full runs.
    if full or want("scripts") or want("rust") or want("cocci"):
        need_cocci = want("cocci")
        linux.append(linux_entry(
            "scripts",
            "scripts",
            packages="coccinelle" if need_cocci else "",
            cache_key="scripts",
            submodules=False,
            skip_cocci=not need_cocci,
            skip_firecracker_lock=True,
        ))

    if want("guest"):
        linux.append(linux_entry("guest", "guest"))

    if want("go"):
        linux.append(linux_entry("go", "go"))

    if want("firecracker"):
        linux.append(linux_entry(
            "firecracker",
            "firecracker",
            packages="clang libclang-dev libseccomp-dev",
            submodules=True,
        ))

    if want("worker"):
        linux.append(linux_entry("worker", "worker"))

    # macOS runs full workspace + guest on full runs (plus madsim/shuttle
    # in nightly.yml), and is skipped on pull_request to keep PR wall-clock low.
    macos = []
    if full:
        macos.append({
            "name": "workspace",
            "parts": "workspace",
            "cache_key": "macos-workspace",
        })
        macos.append({
            "name": "guest",
            "parts": "guest",
            "cache_key": "macos-guest",
        })
    elif macos_compile and want("rust"):
        macos.append({
            "name": "compile",
            "parts": "macos-compile",
            "cache_key": "macos-compile",
        })

    run_proto_compat = (
        event == "push"
        or (event == "pull_request" and matches_any(files, "proto_compat"))
    )
    run_firecracker_series = (
        event in WHOLE_TREE_EVENTS
        or firecracker_moved
        or (event == "pull_request" and matches_any(files, "firecracker_series"))
    )
    run_unkernel_sanitizers = (
        event in WHOLE_TREE_EVENTS
        or (event == "pull_request" and matches_any(files, "unkernel_sanitizers"))
    )

    return {
        "linux": linux,
        "macos": macos,
        "run_object_stores": want("object_stores"),
        "run_soak": full,
        "run_musl_release": event in WHOLE_TREE_EVENTS,
        "run_firecracker_lock": want("firecracker_lock"),
        "run_deny": want("deny"),
        "run_proto_compat": run_proto_compat,
        "run_ops_examples": want("ops_examples"),
        "run_firecracker_series": run_firecracker_series,
        "run_unkernel_sanitizers": run_unkernel_sanitizers,
        "run_falsim_smoke": want("falsim_smoke"),
        "save_cache": full,
    }


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--event", required=True)
    parser.add_argument("--github-output", help="write GitHub Actions step outputs to this file")
    parser.add_argument(
        "--firecracker-moved",
        action="store_true",
        help="vendor/firecracker submodule pointer changed between base and head",
    )
    parser.add_argument(
        "--macos-compile", action="store_true",
        help="include one compile-only macOS job on Rust PRs (pending cost approval)",
    )
    args = parser.parse_args(argv)

    files = []
    if args.event == "pull_request":
        files = [line.strip() for line in sys.stdin if line.strip()]

    result = compute(args.event, files, firecracker_moved=args.firecracker_moved,
                     macos_compile=args.macos_compile)
    # Hotbed reads literal job env before expanding a matrix. RPC latency
    # shares unit/workspace's parts but builds only one target.
    linux, heavy = [], []
    for entry in result["linux"]:
        if entry["name"] in {"unit", "workspace", "clippy", "madsim"}:
            heavy.append(entry)
        else:
            linux.append(entry)
    outputs = {
        "linux": json.dumps(linux, separators=(",", ":")),
        "has_linux": "true" if linux else "false",
        "linux_heavy": json.dumps(heavy, separators=(",", ":")),
        "has_linux_heavy": "true" if heavy else "false",
        "macos": json.dumps(result["macos"], separators=(",", ":")),
        "has_macos": "true" if result["macos"] else "false",
        "run_object_stores": "true" if result["run_object_stores"] else "false",
        "run_soak": "true" if result["run_soak"] else "false",
        "run_musl_release": "true" if result["run_musl_release"] else "false",
        "run_firecracker_lock": "true" if result["run_firecracker_lock"] else "false",
        "run_deny": "true" if result["run_deny"] else "false",
        "run_proto_compat": "true" if result["run_proto_compat"] else "false",
        "run_ops_examples": "true" if result["run_ops_examples"] else "false",
        "run_firecracker_series": "true" if result["run_firecracker_series"] else "false",
        "run_unkernel_sanitizers": "true" if result["run_unkernel_sanitizers"] else "false",
        "run_falsim_smoke": "true" if result["run_falsim_smoke"] else "false",
        "save_cache": "true" if result["save_cache"] else "false",
    }
    if args.github_output:
        with open(args.github_output, "a", encoding="utf-8") as fh:
            for key, value in outputs.items():
                fh.write(f"{key}={value}\n")
    else:
        print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
