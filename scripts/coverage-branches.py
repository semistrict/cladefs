#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""cladefs: the branches a simulation's seeds never take (board 2842, TASK-685.10).

Reads the JSON exports of coverage runs (`cargo llvm-cov report --branch --json`, which
scripts/sim-coverage.sh writes), of this checkout's sources, wherever they ran, and prints, in
Markdown, for each source file: its branch sides and how many no run took, then every side no run
took, by the function it is in, with its line; those of the file's own unit tests (a top-level
`#[cfg(test)]` module) aside. Given several exports, a side is taken if any run took it: what no
simulation reaches. A side is a condition's outcome: `true` never taken is a condition always
false, `false` never taken one always true; `neither`, a condition never reached.

`--simulation` reports every file of the crates the simulation builds, which are those its exports
hold, but the ones LEFT_OUT names with a reason: so that a new file, or one split out of another, is
in the report from the start (board 20210: the hand-over, the drain and the Peer WAL never were, on
a list of files kept by hand). PATTERNs report the files whose path holds one instead, each of which
must match across the exports.

    scripts/coverage-branches.py COVERAGE.json... PATTERN...
    scripts/coverage-branches.py COVERAGE.json... --simulation
"""

import argparse
import json
import re
from collections import defaultdict
from collections.abc import Callable
from pathlib import Path

# The crates whose code the full-stack simulation is there to exercise. An export without one is of
# another build, or of a run that failed.
SIMULATED = {"bucket_cell", "cladefs_core", "cladefsd", "local_cell"}

# What `--simulation` leaves out, a crate, a directory or a file under crates/, and why. Each must
# exist, so that none outlives what it names.
LEFT_OUT = {
    "fuzz_engine": "the harness's own: it drives the simulation from outside",
}

FN = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+(\w+)")


def enclosing_function(lines: list[str], line: int) -> tuple[int, str]:
    """The line and name of the function whose definition is the nearest above `line` (1-based)."""
    for at in range(line - 1, -1, -1):
        found = FN.match(lines[at])
        if found:
            return at + 1, found.group(1)
    return 0, "(top level)"


def tests_start(lines: list[str]) -> int:
    """The line (1-based) where the file's own unit tests begin, a top-level `#[cfg(test)]` module,
    which a simulation never runs: past the end if it has none."""
    for at, line in enumerate(lines):
        if line.startswith("#[cfg(test)]"):
            following = next((rest for rest in lines[at + 1 :] if not rest.startswith("#[")), "")
            if re.match(r"(pub(\([^)]*\))? )?mod \w+ \{", following):
                return at + 1
    return len(lines) + 1


ROOT = Path(__file__).resolve().parent.parent


def simulated(name: str) -> bool:
    """Whether the simulation's report has the file `name`, a path under crates/."""
    return "/src/" in name and not any(
        name == out or name.startswith(f"{out}/") for out in LEFT_OUT)


def merged(
    exports: list[dict], wanted: Callable[[str], bool]
) -> dict[str, dict[tuple[int, int], list[int]]]:
    """The branch sides of each file under crates/ that is `wanted`, by (line, column): how often
    each was taken and not, over every export, once however many records name it (a branch in a
    macro's expansion is recorded once per expansion)."""
    files: dict[str, dict[tuple[int, int], list[int]]] = defaultdict(lambda: defaultdict(lambda: [0, 0]))
    for export in exports:
        for each in export["data"][0]["files"]:
            name = re.sub(r"^(?:.*/)?crates/", "", each["filename"])
            if not wanted(name):
                continue
            sides = files[name]
            for line, column, _end_line, _end_column, taken, not_taken, *_ in each["branches"]:
                counts = sides[line, column]
                counts[0] += taken
                counts[1] += not_taken
    return files


def untaken(sides: dict[tuple[int, int], list[int]]) -> list[tuple[int, int, str]]:
    """Each branch side never taken, as (line, column, side)."""
    found = []
    for (line, column), (taken, not_taken) in sorted(sides.items()):
        if taken == 0 and not_taken == 0:
            found.append((line, column, "neither"))
        elif taken == 0:
            found.append((line, column, "true"))
        elif not_taken == 0:
            found.append((line, column, "false"))
    return found


def row(name: str, total: int, not_taken: int) -> str:
    share = f"{100 * (total - not_taken) / total:.1f}%" if total else "n/a"
    return f"| {name} | {total} | {not_taken} | {share} |"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--simulation", action="store_true")
    parser.add_argument("inputs", nargs="+")
    args = parser.parse_args()
    paths = [arg for arg in args.inputs if arg.endswith(".json")]
    patterns = {arg for arg in args.inputs if not arg.endswith(".json")}
    if not paths or bool(patterns) == args.simulation:
        parser.error("supply coverage JSON and either patterns or --simulation")
    exports = [json.loads(Path(path).read_text()) for path in paths]
    if args.simulation:
        files = merged(exports, simulated)
        missing = SIMULATED - {name.split("/")[0] for name in files}
        if gone := [out for out in LEFT_OUT if not (ROOT / "crates" / out).exists()]:
            raise SystemExit("LEFT_OUT names what is gone: " + ", ".join(sorted(gone)))
    else:
        files = merged(exports, lambda name: any(pattern in name for pattern in patterns))
        missing = {pattern for pattern in patterns if not any(pattern in name for name in files)}
    if missing:
        raise SystemExit("coverage export missing: " + ", ".join(sorted(missing)))
    report, totals = [], [0, 0]
    print("| File | Branch sides | Not taken | Taken |")
    print("|---|---:|---:|---:|")
    for name in sorted(files):
        lines = (ROOT / "crates" / name).read_text().splitlines()
        end = tests_start(lines)
        sides = {at: counts for at, counts in files[name].items() if at[0] < end}
        missed = untaken(sides)
        total = 2 * len(sides)
        if not total:
            continue
        not_taken = sum(2 if side == "neither" else 1 for _, _, side in missed)
        print(row(name, total, not_taken))
        totals[0] += total
        totals[1] += not_taken
        report.append((name, lines, missed))
    print(row("**All**", *totals))
    for name, lines, missed in report:
        if not missed:
            continue
        print(f"\n## {name}\n")
        by_function = defaultdict(list)
        for line, column, side in missed:
            by_function[enclosing_function(lines, line)].append((line, column, side))
        for (at, function), found in sorted(by_function.items()):
            print(f"- `{function}` ({at}):")
            for line, column, side in found:
                text = lines[line - 1].strip()
                print(f"  - {line}:{column} never {side}: `{text[:100]}`")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
