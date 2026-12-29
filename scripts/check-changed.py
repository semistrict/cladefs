#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Run fast local static checks and targeted affected Bazel checks for changed files.

Wraps `scripts/ci-matrix.py` so local verification matches CI's path routing while staying compact
in agent context:

    scripts/check-changed.py                  # compare against closest merge-base with origin/main
    scripts/check-changed.py origin/main      # explicit base revision
    scripts/check-changed.py --compact        # suppress passing output; ~40-line window on failure
    scripts/check-changed.py --static-only    # skip Bazel steps (fast static checks only)
    scripts/check-changed.py --list           # print planned steps without executing them
"""

import argparse
import importlib.util
import os
import re
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path

from pylib.repo import ROOT

ANSI_ESCAPE = re.compile(r"\x1b\[[0-9;]*m")
PRIMARY_DIAGNOSTIC = re.compile(
    r"(?:^|\s)(?:error(?:\[E\d+\])?:|FAIL:|FAILED\b|panicked at|AssertionError|ERROR:)"
)
FALLBACK_DIAGNOSTIC = re.compile(r"(?:^|\s)(?:warning:|Traceback \(most recent call last\):)")

LIBMACHINE_CRATES = frozenset({
    "libmachine",
    "libmachine_agent",
    "libmachine_firecracker",
    "machine_net",
    "machined",
})


@dataclass(frozen=True)
class Step:
    name: str
    cmd: tuple


def _load_ci_matrix(root=ROOT):
    path = root / "scripts" / "ci-matrix.py"
    spec = importlib.util.spec_from_file_location("ci_matrix_mod", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def compact_output(output, max_lines=40):
    """Extract a compact diagnostic window (~`max_lines`) around the first error line."""
    raw = output.rstrip().splitlines()
    first = 0
    while first < len(raw) and not raw[first].strip():
        first += 1
    lines = raw[first:]
    if len(lines) <= max_lines:
        return "\n".join(lines)

    first_diag = -1
    for idx, raw_line in enumerate(lines):
        plain = ANSI_ESCAPE.sub("", raw_line) if "\x1b[" in raw_line else raw_line
        if PRIMARY_DIAGNOSTIC.search(plain):
            first_diag = idx
            break
        if first_diag < 0 and FALLBACK_DIAGNOSTIC.search(plain):
            first_diag = idx

    if first_diag >= 0:
        start = min(max(0, first_diag - 2), max(0, len(lines) - max_lines))
        end = min(len(lines), start + max_lines)
        out = []
        if start > 0:
            out.append(f"... ({start} earlier lines omitted)")
        out.extend(lines[start:end])
        if end < len(lines):
            out.append(
                f"... ({len(lines) - end} more lines omitted; rerun without --compact for full output)"
            )
        return "\n".join(out)

    head = max_lines // 2
    tail = max_lines - head
    return "\n".join([
        *lines[:head],
        f"... ({len(lines) - max_lines} lines omitted; rerun without --compact for full output)",
        *lines[len(lines) - tail:],
    ])


def git_run(root, *args, check=True):
    return subprocess.run(
        ["git", "-C", str(root), "-c", "core.quotePath=false", *args],
        check=check,
        capture_output=True,
        text=True,
    )


def resolve_base(root, explicit_ref=None):
    """Resolve the merge-base commit SHA against `explicit_ref` or `origin/main` / `main`."""
    candidates = [explicit_ref] if explicit_ref else ["origin/main", "main", "HEAD~1"]
    for ref in candidates:
        probe = git_run(root, "merge-base", "HEAD", ref, check=False)
        if probe.returncode == 0 and probe.stdout.strip():
            return ref, probe.stdout.strip()
    raise RuntimeError(f"could not resolve merge-base from {candidates}")


def changed_files(root, base_sha):
    """Return sorted repo-relative POSIX paths changed since `base_sha` (including working tree)."""
    committed = git_run(root, "diff", "--name-only", base_sha, "HEAD", check=False).stdout.splitlines()
    unstaged = git_run(root, "diff", "--name-only", check=False).stdout.splitlines()
    staged = git_run(root, "diff", "--cached", "--name-only", check=False).stdout.splitlines()
    untracked = git_run(
        root, "ls-files", "--others", "--exclude-standard", check=False
    ).stdout.splitlines()
    return sorted({p for p in (*committed, *unstaged, *staged, *untracked) if p})


def _touched_crates(files):
    crates = set()
    for path in files:
        match = re.match(r"^crates/([^/]+)/", path)
        if match:
            crates.add(match.group(1))
    return sorted(crates)


def plan_steps(root, files, base_sha, *, static_only=False, bazel_bin="bazel", has_commits=False, has_staged=False):
    """Plan fast static checks and targeted Bazel checks from `files` via `scripts/ci-matrix.py`."""
    if not files:
        return []
    ci_matrix = _load_ci_matrix(root)
    matrix = ci_matrix.compute("pull_request", files)
    linux_names = {entry["name"] for entry in matrix["linux"]}
    steps = []

    if any(p.startswith(("crates/", "scripts/subsystem-verification")) or p == "MODULE.bazel" for p in files):
        steps.append(Step("subsystem-inventory", ("python3", "scripts/check-subsystem-verification.py", "--inventory-only")))

    if any(p == "AGENTS.md" or p.startswith((".claude/agents/", "scripts/agent-context-budget")) for p in files):
        steps.append(Step("agent-context-budget", ("python3", "scripts/check-agent-context-budget.py")))

    if any(p == "AGENTS.md" or p.startswith(("docs/", ".claude/agents/")) for p in files):
        steps.append(Step("check-prose", ("python3", "scripts/check-prose.py")))

    if any(p.endswith(".md") for p in files):
        steps.append(Step("markdown", ("scripts/markdown.sh",)))

    rust_changed = [p for p in files if p.startswith("crates/") and p.endswith(".rs") and (root / p).is_file()]
    if any(p.startswith("scripts/rust-rules") for p in files):
        steps.append(Step("rust-rules", ("python3", "scripts/rust-rules.py")))
        steps.append(Step("rust-rules-mutants", ("python3", "scripts/rust-rules.py", "--mutants")))
    elif rust_changed:
        steps.append(Step("rust-rules", ("python3", "scripts/rust-rules.py", *rust_changed)))

    if has_commits:
        steps.append(Step("test-weakening", ("python3", "scripts/test-weakening.py", f"{base_sha}..HEAD")))
        steps.append(Step("format-freeze", ("python3", "scripts/format-freeze.py", f"{base_sha}..HEAD")))
    elif has_staged:
        steps.append(Step("test-weakening-staged", ("python3", "scripts/test-weakening.py", "--staged")))
        steps.append(Step("format-freeze-staged", ("python3", "scripts/format-freeze.py", "--staged")))

    if any(p.startswith(("crates/", "scripts/")) for p in files):
        steps.append(Step("check-exclusions", ("python3", "scripts/check-exclusions.py")))

    if any(p.endswith((".rs", ".go", ".c", ".h", ".sh", ".py")) for p in files):
        steps.append(Step("license-headers", ("python3", "scripts/license-headers.py")))

    if any(p.startswith("profiles/") or p == "scripts/profiles.py" for p in files):
        steps.append(Step("profiles-validate", ("python3", "scripts/profiles.py", "validate")))

    if static_only:
        return steps

    touched_crates = _touched_crates(files)
    if "clippy" in linux_names and touched_crates:
        std_targets = [f"//crates/{c}/..." for c in touched_crates if c not in LIBMACHINE_CRATES]
        strict_targets = [f"//crates/{c}/..." for c in touched_crates if c in LIBMACHINE_CRATES]
        all_targets = std_targets + strict_targets
        steps.append(Step("bazel-rustfmt", (bazel_bin, "build", "--keep_going", "--config=rustfmt", *all_targets)))
        if std_targets:
            steps.append(Step("bazel-clippy", (bazel_bin, "build", "--keep_going", "--config=clippy-cladefs", *std_targets)))
        if strict_targets:
            steps.append(Step("bazel-clippy-strict", (bazel_bin, "build", "--keep_going", "--config=clippy-strict", *strict_targets)))

    if "scripts" in linux_names:
        script_tests = sorted({
            f"//scripts/tests:{Path(p).stem}"
            for p in files
            if p.startswith("scripts/tests/test_") and p.endswith(".py") and (root / p).is_file()
        })
        if script_tests:
            steps.append(Step("bazel-script-tests", (bazel_bin, "test", "--keep_going", *script_tests)))
        elif any(p.startswith("scripts/") for p in files):
            # Map touched scripts/<name>.py -> //scripts/tests:test_<name_underscored> when present.
            mapped = []
            for p in files:
                if p.startswith("scripts/") and "/" not in p[len("scripts/"):]:
                    stem = Path(p).stem.replace("-", "_")
                    candidate = root / "scripts" / "tests" / f"test_{stem}.py"
                    if candidate.is_file():
                        mapped.append(f"//scripts/tests:test_{stem}")
            if mapped:
                steps.append(Step("bazel-script-tests", (bazel_bin, "test", "--keep_going", *sorted(set(mapped)))))

    return steps


def run_steps(root, steps, *, compact=False, max_lines=40):
    """Execute planned `steps`, returning `(all_ok, results)`."""
    results = []
    all_ok = True
    for step in steps:
        t0 = time.monotonic()
        done = subprocess.run(step.cmd, cwd=root, capture_output=True, text=True)
        elapsed = time.monotonic() - t0
        ok = done.returncode == 0
        if not ok:
            all_ok = False
        combined = (done.stdout or "") + (done.stderr or "")
        status = "pass" if ok else "FAIL"
        results.append((step.name, status, elapsed))
        if not compact or not ok:
            print(f"\n> {step.name}  {status}  {elapsed:.1f}s")
            if combined.strip():
                print(compact_output(combined, max_lines=max_lines) if compact else combined.rstrip())
    return all_ok, results


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("base", nargs="?", default=None, help="Base git ref (default: origin/main).")
    parser.add_argument("--root", default=str(ROOT), help="Repository root.")
    parser.add_argument("--compact", action="store_true", help="Compact output (~40 lines around first error).")
    parser.add_argument("--max-lines", type=int, default=40, help="Max lines per failing step in --compact mode.")
    parser.add_argument("--static-only", action="store_true", help="Run fast static checks only (skip Bazel).")
    parser.add_argument("--list", dest="list_only", action="store_true", help="Print planned steps and exit.")
    parser.add_argument("--bazel", default=os.environ.get("BAZEL", "bazel"), help="Bazel executable.")
    args = parser.parse_args(argv)

    root = Path(args.root)
    base_ref, base_sha = resolve_base(root, args.base)
    files = changed_files(root, base_sha)
    if not files:
        print(f"check-changed: no files changed relative to {base_ref} ({base_sha[:10]}).")
        return 0

    has_commits = bool(git_run(root, "rev-list", "--count", f"{base_sha}..HEAD", check=False).stdout.strip() not in ("", "0"))
    has_staged = bool(git_run(root, "diff", "--cached", "--name-only", check=False).stdout.strip())
    steps = plan_steps(
        root,
        files,
        base_sha,
        static_only=args.static_only,
        bazel_bin=args.bazel,
        has_commits=has_commits,
        has_staged=has_staged,
    )
    if args.list_only:
        print(f"Base: {base_ref} ({base_sha[:10]}), {len(files)} changed file(s)")
        for step in steps:
            print(f"  {step.name}: {' '.join(step.cmd)}")
        return 0

    all_ok, results = run_steps(root, steps, compact=args.compact, max_lines=args.max_lines)
    print(f"\nSummary ({base_ref} {base_sha[:10]}, {len(files)} changed file(s)):")
    for name, status, elapsed in results:
        print(f"  {status:4s}  {elapsed:5.1f}s  {name}")
    return 0 if all_ok else 1


if __name__ == "__main__":
    sys.exit(main())
