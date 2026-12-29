#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Prove that a bug fix's test diff fails on base and passes on head.

Implements the AGENTS.md rule "Put the bug back and see the test go red": extracts only the test
diff between `--base` and `--head`, applies it onto a clean detached worktree at `--base`, builds
the Bazel test target there, verifies it fails specifically on a test assertion (not a compile
error or empty filter match), and confirms it passes on `--head`.

Exit codes:
  0  Proven: test diff builds on base, fails on a test assertion on base, and passes on head.
  1  Not proven: test passes on base (does not reproduce the bug) or still fails on head.
  2  Could not run: invalid rev, empty test diff, patch failed to apply, or 0 tests matched filter.
  3  Build error on base: test diff does not compile against base (for example, references new API).

Usage:
  scripts/prove-fix.py <bazel_test_target> [--filter REGEX] [--config CONFIG]
                       [--base origin/main] [--head HEAD] [--test-paths PATH...] [--json]
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from pylib.layout import TEST_FILE
from pylib.repo import ROOT

SPEC_MODEL_PATH = re.compile(r"^crates/spec_models/")
RUST_RESULT_RE = re.compile(r"test result:\s+(ok|FAILED)\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;")
PY_RAN_RE = re.compile(r"^Ran\s+(\d+)\s+tests?\s+in\s+", re.MULTILINE)
GO_RUN_RE = re.compile(r"^---\s+(PASS|FAIL):", re.MULTILINE)


def is_test_path(rel_path):
    """Return True if `rel_path` is a test or spec file suitable for the test-only diff."""
    return bool(TEST_FILE.search(rel_path) or SPEC_MODEL_PATH.search(rel_path))


def git_run(repo_root, *args, check=True, input_text=None):
    return subprocess.run(
        ["git", "-C", str(repo_root), "-c", "core.quotePath=false", *args],
        check=check,
        input=input_text,
        capture_output=True,
        text=True,
    )


def detect_test_paths(repo_root, base_sha, head_rev):
    """Return changed test paths between `base_sha` and `head_rev` (or WORKING tree)."""
    if head_rev == "WORKING":
        diff = git_run(repo_root, "diff", "--name-only", base_sha).stdout.splitlines()
        untracked = git_run(
            repo_root, "ls-files", "--others", "--exclude-standard"
        ).stdout.splitlines()
        changed = sorted(set(diff + untracked))
    else:
        changed = git_run(
            repo_root, "diff", "--name-only", base_sha, head_rev
        ).stdout.splitlines()
    return [p for p in changed if p and is_test_path(p)]


def extract_test_patch(repo_root, base_sha, head_rev, test_paths):
    """Return `(unified_patch, new_untracked_files)` for `test_paths`."""
    if not test_paths:
        return "", []
    if head_rev == "WORKING":
        tracked_set = set(
            git_run(repo_root, "ls-files", "--", *test_paths).stdout.splitlines()
        )
        base_set = set(
            git_run(repo_root, "ls-tree", "-r", "--name-only", base_sha, "--", *test_paths).stdout.splitlines()
        )
        diff_paths = [p for p in test_paths if p in tracked_set or p in base_set]
        untracked = [p for p in test_paths if p not in tracked_set and p not in base_set]
        patch = ""
        if diff_paths:
            patch = git_run(
                repo_root, "diff", "--binary", base_sha, "--", *diff_paths
            ).stdout
        return patch, untracked
    patch = git_run(
        repo_root, "diff", "--binary", base_sha, head_rev, "--", *test_paths
    ).stdout
    return patch, []


def classify_test_output(returncode, output):
    """Classify a `bazel test` invocation as `passed`, `assertion_failed`, `no_tests`, or `error`."""
    rust_matches = RUST_RESULT_RE.findall(output)
    if rust_matches:
        total_passed = sum(int(p) for _, p, _ in rust_matches)
        total_failed = sum(int(f) for _, _, f in rust_matches)
        if total_passed + total_failed == 0:
            return "no_tests"
        if returncode == 0 and total_failed == 0:
            return "passed"
        if total_failed > 0:
            return "assertion_failed"

    py_matches = PY_RAN_RE.findall(output)
    if py_matches:
        total_ran = sum(int(n) for n in py_matches)
        if total_ran == 0:
            return "no_tests"
        if returncode == 0:
            return "passed"
        if "FAILED (" in output or "AssertionError" in output or "FAIL:" in output:
            return "assertion_failed"

    go_matches = GO_RUN_RE.findall(output)
    if go_matches:
        if returncode == 0 and "FAIL" not in go_matches:
            return "passed"
        if "FAIL" in go_matches:
            return "assertion_failed"

    if "0 tests" in output and returncode == 0:
        return "no_tests"
    if returncode == 0:
        return "passed"
    # Bazel exits 3 on test failure (vs 1 for build failure, 2 for CLI error).
    if returncode == 3 or "FAIL:" in output or "panicked at" in output or "assertion" in output.lower():
        return "assertion_failed"
    return "error"


def run_bazel_side(work_dir, bazel_bin, target, *, test_filter=None, config=None, extra_args=()):
    """Build then test `target` in `work_dir`, separating build errors from test failures."""
    common_flags = []
    if config:
        common_flags.append(f"--config={config}")
    common_flags.extend(extra_args)

    build_cmd = [bazel_bin, "build", *common_flags, target]
    build_res = subprocess.run(build_cmd, cwd=work_dir, capture_output=True, text=True)
    build_out = (build_res.stdout or "") + (build_res.stderr or "")
    if build_res.returncode != 0:
        return {
            "status": "build_error",
            "returncode": build_res.returncode,
            "output": build_out,
        }

    test_cmd = [
        bazel_bin,
        "test",
        "--nocache_test_results",
        "--test_output=all",
        *common_flags,
    ]
    if test_filter:
        test_cmd.append(f"--test_filter={test_filter}")
    test_cmd.append(target)
    test_res = subprocess.run(test_cmd, cwd=work_dir, capture_output=True, text=True)
    test_out = (test_res.stdout or "") + (test_res.stderr or "")
    status = classify_test_output(test_res.returncode, test_out)
    return {
        "status": status,
        "returncode": test_res.returncode,
        "output": test_out,
    }


def prove_fix(
    repo_root,
    target,
    *,
    base="origin/main",
    head="HEAD",
    test_filter=None,
    config=None,
    test_paths=None,
    bazel_bin="bazel",
    extra_args=(),
):
    """Run the base-vs-head proof and return `(exit_code, result_dict)`."""
    base_probe = git_run(repo_root, "rev-parse", "--verify", f"{base}^{{commit}}", check=False)
    if base_probe.returncode != 0:
        return 2, {"verdict": "error", "reason": f"invalid base revision {base!r}: {base_probe.stderr.strip()}"}
    base_sha = base_probe.stdout.strip()

    head_sha = "WORKING"
    if head != "WORKING":
        head_probe = git_run(repo_root, "rev-parse", "--verify", f"{head}^{{commit}}", check=False)
        if head_probe.returncode != 0:
            return 2, {"verdict": "error", "reason": f"invalid head revision {head!r}: {head_probe.stderr.strip()}"}
        head_sha = head_probe.stdout.strip()

    selected_paths = list(test_paths) if test_paths else detect_test_paths(repo_root, base_sha, head)
    if not selected_paths:
        return 2, {
            "verdict": "error",
            "reason": f"no test files changed between {base} ({base_sha[:10]}) and {head}; pass --test-paths explicitly",
        }

    patch, untracked = extract_test_patch(repo_root, base_sha, head, selected_paths)
    if not patch and not untracked:
        return 2, {
            "verdict": "error",
            "reason": f"selected test paths have an empty diff between {base} and {head}: {selected_paths}",
        }

    tmp_parent = Path(tempfile.mkdtemp(prefix="cladefs-prove-fix-"))
    base_wt = tmp_parent / "base"
    head_wt = None
    try:
        add_base = git_run(
            repo_root, "worktree", "add", "--quiet", "--detach", "--force", str(base_wt), base_sha, check=False
        )
        if add_base.returncode != 0:
            return 2, {"verdict": "error", "reason": f"git worktree add failed: {add_base.stderr.strip()}"}

        if patch:
            applied = git_run(base_wt, "apply", "--3way", check=False, input_text=patch)
            if applied.returncode != 0:
                applied = git_run(base_wt, "apply", check=False, input_text=patch)
            if applied.returncode != 0:
                return 2, {
                    "verdict": "error",
                    "reason": f"test diff did not apply cleanly onto base {base_sha[:10]}: {applied.stderr.strip()}",
                    "test_paths": selected_paths,
                }
        for rel in untracked:
            dst = base_wt / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(repo_root / rel, dst)

        base_res = run_bazel_side(
            base_wt, bazel_bin, target, test_filter=test_filter, config=config, extra_args=extra_args
        )

        # Evaluate head: reuse current repo when clean and at head_sha (or WORKING).
        dirty = bool(git_run(repo_root, "status", "--porcelain", "--untracked-files=no").stdout.strip())
        cur_head = git_run(repo_root, "rev-parse", "HEAD").stdout.strip()
        if head == "WORKING" or (not dirty and cur_head == head_sha):
            head_dir = repo_root
        else:
            head_wt = tmp_parent / "head"
            add_head = git_run(
                repo_root, "worktree", "add", "--quiet", "--detach", "--force", str(head_wt), head_sha, check=False
            )
            if add_head.returncode != 0:
                return 2, {"verdict": "error", "reason": f"git worktree add head failed: {add_head.stderr.strip()}"}
            head_dir = head_wt

        if base_res["status"] == "build_error":
            return 3, {
                "verdict": "build_error_on_base",
                "reason": "test diff failed to compile on base; cannot distinguish runtime bug from missing API",
                "base_sha": base_sha,
                "head_sha": head_sha,
                "test_paths": selected_paths,
                "base": base_res,
            }
        if base_res["status"] == "no_tests":
            return 2, {
                "verdict": "no_tests_on_base",
                "reason": "0 tests matched filter on base",
                "base_sha": base_sha,
                "head_sha": head_sha,
                "test_paths": selected_paths,
                "base": base_res,
            }

        head_res = run_bazel_side(
            head_dir, bazel_bin, target, test_filter=test_filter, config=config, extra_args=extra_args
        )

        result = {
            "base_sha": base_sha,
            "head_sha": head_sha,
            "target": target,
            "filter": test_filter,
            "test_paths": selected_paths,
            "base": {"status": base_res["status"], "returncode": base_res["returncode"]},
            "head": {"status": head_res["status"], "returncode": head_res["returncode"]},
        }

        if head_res["status"] == "build_error":
            result["verdict"] = "error"
            result["reason"] = "target failed to build on head"
            result["head_output"] = head_res["output"][-4000:]
            return 2, result
        if head_res["status"] == "no_tests":
            result["verdict"] = "error"
            result["reason"] = "0 tests matched filter on head"
            return 2, result
        if base_res["status"] == "assertion_failed" and head_res["status"] == "passed":
            result["verdict"] = "proven"
            result["reason"] = f"test fails on base {base_sha[:10]} and passes on head {head_sha[:10]}"
            return 0, result
        if base_res["status"] == "passed":
            result["verdict"] = "not_proven"
            result["reason"] = f"test passed on base {base_sha[:10]} too; it does not reproduce the bug"
            return 1, result
        result["verdict"] = "not_proven"
        result["reason"] = f"base={base_res['status']}, head={head_res['status']}"
        result["head_output"] = head_res["output"][-4000:]
        return 1, result
    finally:
        for wt in (base_wt, head_wt):
            if wt is not None and wt.exists():
                git_run(repo_root, "worktree", "remove", "--force", str(wt), check=False)
        git_run(repo_root, "worktree", "prune", check=False)
        shutil.rmtree(tmp_parent, ignore_errors=True)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("target", help="Bazel test target, e.g. //crates/local_cell:local_cell_test.")
    parser.add_argument("--filter", dest="test_filter", default=None, help="Passed as --test_filter=...")
    parser.add_argument("--config", default=None, help="Optional Bazel --config=NAME (e.g. madsim, sim).")
    parser.add_argument("--base", default="origin/main", help="Base git revision where the bug exists.")
    parser.add_argument(
        "--head",
        default="HEAD",
        help="Head git revision with the fix, or WORKING to include uncommitted changes.",
    )
    parser.add_argument(
        "--test-paths",
        nargs="+",
        default=None,
        help="Explicit repo-relative test file paths to apply onto base (default: auto-detect).",
    )
    parser.add_argument("--root", default=str(ROOT), help="Repository root.")
    parser.add_argument("--bazel", default=os.environ.get("BAZEL", "bazel"), help="Bazel executable.")
    parser.add_argument("--json", dest="as_json", action="store_true", help="Emit JSON verdict.")
    parser.add_argument(
        "--bazel-arg",
        action="append",
        default=[],
        help="Extra Bazel flag (repeatable).",
    )
    args = parser.parse_args(argv)
    code, result = prove_fix(
        Path(args.root),
        args.target,
        base=args.base,
        head=args.head,
        test_filter=args.test_filter,
        config=args.config,
        test_paths=args.test_paths,
        bazel_bin=args.bazel,
        extra_args=args.bazel_arg,
    )
    if args.as_json:
        print(json.dumps(result, indent=2))
    else:
        print(f"[{result.get('verdict', 'error')}] {result.get('reason', '')}")
        if result.get("test_paths"):
            print(f"  test_paths: {', '.join(result['test_paths'])}")
        if result.get("base"):
            print(f"  base: {result['base'].get('status')} (rc={result['base'].get('returncode')})")
        if result.get("head"):
            print(f"  head: {result['head'].get('status')} (rc={result['head'].get('returncode')})")
    return code


if __name__ == "__main__":
    sys.exit(main())
