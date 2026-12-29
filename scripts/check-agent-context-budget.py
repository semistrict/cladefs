#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Enforce byte-size ratchets on always-loaded agent context files.

Tracks `AGENTS.md` and every `.claude/agents/*.md` file in `scripts/agent-context-budget.json`:
- Default (`--check`): verifies `scripts/agent-context-budget.json` equals the exact measured byte
  sizes on disk so context files cannot grow silently without updating the budget file.
- `--write`: rewrites `scripts/agent-context-budget.json` to match the current files on disk.
- `--compare-base REV`: checks that no tracked file present in `REV:scripts/agent-context-budget.json`
  grew beyond its base size unless `--allow-increase` is passed (set by the `agent-context-increase`
  PR label in `.github/workflows/agent-context-budget.yml`).
"""

import argparse
import json
import subprocess
import sys
from pathlib import Path

from pylib.repo import ROOT

BUDGET_REL = Path("scripts/agent-context-budget.json")


def tracked_files(root=ROOT):
    """Return tracked agent context files as sorted repo-relative POSIX paths."""
    paths = []
    agents_md = root / "AGENTS.md"
    if agents_md.is_file():
        paths.append(agents_md)
    agents_dir = root / ".claude" / "agents"
    if agents_dir.is_dir():
        paths.extend(sorted(p for p in agents_dir.glob("*.md") if p.is_file()))
    return sorted(p.relative_to(root).as_posix() for p in paths)


def measure(root=ROOT):
    """Measure exact UTF-8 byte sizes of every tracked agent context file."""
    return {rel: (root / rel).stat().st_size for rel in tracked_files(root)}


def load_budget(path):
    """Load and validate a budget JSON file as `{rel_path: int_bytes}`."""
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict) or not all(
        isinstance(k, str) and isinstance(v, int) and not isinstance(v, bool) and v >= 0
        for k, v in data.items()
    ):
        raise ValueError(f"{path}: expected JSON object mapping file paths to non-negative ints")
    return data


def format_budget(measured):
    return json.dumps(dict(sorted(measured.items())), indent=2) + "\n"


def check_exact(root=ROOT, budget_path=None):
    """Verify the on-disk budget JSON matches the live measured byte sizes."""
    budget_file = Path(budget_path) if budget_path else root / BUDGET_REL
    measured = measure(root)
    if not budget_file.is_file():
        return [f"{budget_file}: missing budget file (run scripts/check-agent-context-budget.py --write)"]
    recorded = load_budget(budget_file)
    errors = []
    for key in sorted(set(measured) | set(recorded)):
        if key not in recorded:
            errors.append(
                f"{key}: untracked in {BUDGET_REL} (actual {measured[key]} bytes); "
                "run scripts/check-agent-context-budget.py --write"
            )
        elif key not in measured:
            errors.append(
                f"{key}: listed in {BUDGET_REL} ({recorded[key]} bytes) but missing on disk; "
                "run scripts/check-agent-context-budget.py --write"
            )
        elif recorded[key] != measured[key]:
            delta = measured[key] - recorded[key]
            sign = "+" if delta > 0 else ""
            errors.append(
                f"{key}: recorded {recorded[key]} bytes != actual {measured[key]} bytes "
                f"({sign}{delta}); run scripts/check-agent-context-budget.py --write"
            )
    return errors


def compare_budgets(base_budget, head_budget):
    """Return list of `(key, base_bytes, head_bytes)` entries that grew vs `base_budget`."""
    grown = []
    for key, head_val in sorted(head_budget.items()):
        base_val = base_budget.get(key)
        if base_val is not None and head_val > base_val:
            grown.append((key, base_val, head_val))
    return grown


def load_git_budget(root, rev, rel=BUDGET_REL):
    """Read `rel` from git revision `rev`, or return None if absent there."""
    spec = f"{rev}:{rel.as_posix()}"
    probe = subprocess.run(
        ["git", "-C", str(root), "cat-file", "-e", spec],
        capture_output=True,
        text=True,
    )
    if probe.returncode != 0:
        return None
    shown = subprocess.run(
        ["git", "-C", str(root), "show", spec],
        check=True,
        capture_output=True,
        text=True,
    )
    data = json.loads(shown.stdout)
    if not isinstance(data, dict):
        raise ValueError(f"{spec}: expected JSON object")
    return data


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", default=str(ROOT), help="Repository root.")
    parser.add_argument("--write", action="store_true", help="Rewrite budget JSON from disk.")
    parser.add_argument(
        "--compare-base",
        default=None,
        help="Git revision whose budget JSON to compare against (fails on growth).",
    )
    parser.add_argument(
        "--allow-increase",
        action="store_true",
        help="Allow growth compared to --compare-base (for agent-context-increase PR label).",
    )
    args = parser.parse_args(argv)
    root = Path(args.root)
    budget_file = root / BUDGET_REL

    if args.write:
        measured = measure(root)
        budget_file.write_text(format_budget(measured), encoding="utf-8")
        print(f"Wrote {BUDGET_REL} ({len(measured)} files, {sum(measured.values())} bytes total).")
        return 0

    errors = check_exact(root, budget_file)
    if errors:
        for err in errors:
            print(f"agent-context-budget: {err}", file=sys.stderr)
        return 1

    if args.compare_base:
        base_budget = load_git_budget(root, args.compare_base)
        if base_budget is None:
            print(f"{args.compare_base} has no {BUDGET_REL} yet.")
            return 0
        head_budget = load_budget(budget_file)
        grown = compare_budgets(base_budget, head_budget)
        if not grown:
            print("Agent context is not larger than base.")
            return 0
        print("Agent context grew compared to base:")
        for key, old, new in grown:
            print(f"  {key}: {old} -> {new} (+{new - old})")
        if args.allow_increase:
            print("Accepted by --allow-increase (agent-context-increase label).")
            return 0
        print(
            "agent-context-budget: cut the added text, route details into docs/internals/, "
            "or ask a maintainer to add the agent-context-increase label.",
            file=sys.stderr,
        )
        return 1

    measured = measure(root)
    print(f"OK: {len(measured)} agent context files match {BUDGET_REL} ({sum(measured.values())} bytes total).")
    return 0


if __name__ == "__main__":
    sys.exit(main())
