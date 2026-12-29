#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Fail on LLM prose tells in repository documentation and agent prompts.

Checks `AGENTS.md`, `docs/**/*.md`, and `.claude/agents/*.md` for stock AI buzzwords and filler
phrases outside fenced code blocks and inline code spans. Mechanical and fast, so reviews stay
focused on substance.

    scripts/check-prose.py            # check AGENTS.md, docs/, and .claude/agents/
    scripts/check-prose.py PATH...    # check explicit Markdown files or directories
"""

import argparse
import re
import sys
from pathlib import Path

from pylib.repo import ROOT

BANNED_WORDS = (
    "delve",
    "tapestry",
    "meticulous",
    "pivotal",
    "intricate",
    "interplay",
    "garner",
    "bolster",
    "vibrant",
    "bustling",
    "multifaceted",
    "seamless",
    "commendable",
    "ever-evolving",
    "realm",
    "testament",
    "showcase",
    "foster",
    "elevate",
    "embark",
    "profound",
    "nuanced",
    "holistic",
    "myriad",
    "plethora",
    "leverage",
)

BANNED_PHRASES = (
    "it is important to note",
    "it is worth noting",
    "it should be noted",
    "keep in mind that",
    "plays a crucial role",
    "stands as a testament",
    "in the heart of",
    "nestled in",
    "hidden gem",
    "it just works",
    "batteries included",
    "zero config",
    "from the ground up",
    "first-class citizen",
    "game changer",
    "despite these challenges",
    "challenges remain",
    "only time will tell",
    "to be honest",
    "let me be clear",
    "that is the whole point",
)

WORD_PATTERNS = [(word, re.compile(rf"\b{re.escape(word)}\b")) for word in BANNED_WORDS]
INLINE_CODE = re.compile(r"`[^`]*`")
FENCE = re.compile(r"^\s*(`{3,}|~{3,})")


def default_paths(root=ROOT):
    """Return sorted Markdown files checked by default."""
    found = []
    agents_md = root / "AGENTS.md"
    if agents_md.is_file():
        found.append(agents_md)
    for subdir in ("docs", ".claude/agents"):
        base = root / subdir
        if base.is_dir():
            found.extend(sorted(p for p in base.rglob("*.md") if p.is_file()))
    return found


def expand_paths(raw_paths, root=ROOT):
    if not raw_paths:
        return default_paths(root)
    found = []
    for item in raw_paths:
        p = Path(item)
        if not p.is_absolute():
            p = (root / p) if (root / p).exists() else p
        if p.is_dir():
            found.extend(sorted(f for f in p.rglob("*.md") if f.is_file()))
        elif p.is_file():
            found.append(p)
    return found


def offenders(path, text=None):
    """Return `(line_no, rule, snippet)` tuples for every banned prose tell in `path`."""
    content = text if text is not None else Path(path).read_text(encoding="utf-8", errors="replace")
    hits = []
    in_fence = None
    for line_no, raw in enumerate(content.splitlines(), start=1):
        fence = FENCE.match(raw)
        if fence:
            marker = fence.group(1)[0]
            if in_fence is None:
                in_fence = marker
            elif in_fence == marker:
                in_fence = None
            continue
        if in_fence is not None:
            continue
        stripped = INLINE_CODE.sub("", raw).lower()
        for phrase in BANNED_PHRASES:
            if phrase in stripped:
                hits.append((line_no, f"phrase {phrase!r}", raw.strip()))
        for word, pattern in WORD_PATTERNS:
            if pattern.search(stripped):
                hits.append((line_no, f"word {word!r}", raw.strip()))
    return hits


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("paths", nargs="*", help="Markdown files or directories to check.")
    args = parser.parse_args(argv)
    paths = expand_paths(args.paths)
    total = 0
    for path in paths:
        for line_no, rule, snippet in offenders(path):
            try:
                rel = path.resolve().relative_to(ROOT.resolve())
            except ValueError:
                rel = path
            print(f"{rel}:{line_no}: prose-hygiene: {rule}: {snippet}")
            total += 1
    if total:
        print(f"check-prose: {total} violation(s) across {len(paths)} file(s)", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
