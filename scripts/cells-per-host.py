#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""How many cells a host held (board 5586): the cells-per-host cases' results in a results directory
whose `e2e` is scripts/test-e2e.sh's (CLADEFS_E2E_RESULTS), as each case says them on its log
(guest/tests/test_cases/src/test_cells_per_host.rs): each step's `cells-per-host: step=... vms=...`
line, how it ended, `cells-per-host: held=N limit=LIMIT`, and, its last word, that nothing after
that failed either, `cells-per-host: passed`. Writes a Markdown summary to standard
output: each case's VMs held, the limit that stopped it, and its last held step's memory per VM,
boots' and their cell work's (board 16307) and probes' p99; then each case's steps, and the minutes a
soak held the host full for (soak.rs beside it, board 19927), as quarters of its hold. With --json,
the same as JSON, each minute whole.

It fails if a case said no end or didn't pass, or held fewer VMs than its floor:
FLOORS', from the recorded measurement, or --floor CASE=N's. --case CASE names the cases the run
ran (default: the two that ramp), so that one run of a single case (scripts/gcs-budgets.sh) is judged of it alone.

Usage: scripts/cells-per-host.py [--json PATH] [--case CASE]... [--floor CASE=N]... RESULTS
"""

import argparse
import json
import re
import statistics
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from guest_results import case_lines, case_logs  # noqa: E402

RAMPS = ("cells-per-host-dax", "cells-per-host-dax-zygote")
SOAKS = ("cells-per-host-soak", "cells-per-host-soak-zygote")
CASES = RAMPS + SOAKS

# The fewest VMs each case may hold, by case: a run on the test host recorded (board 5586), with a
# margin. On vultr-cdg-e019 in a 16 GiB cgroup with jailed Firecrackers and a release guest
# kernel (2026-12-05),
# cells-per-host-dax held 120–121 VMs (without VM cgroup reclaim; 175+ VMs on ubu1 with zram VM
# reclaim) and cells-per-host-dax-zygote held 993 VMs cleanly (1,003 before ENOMEM). Floors of 105
# and 850 leave ~13–14% margin for host/run spread.
FLOORS = {
    "cells-per-host-dax": 105,
    "cells-per-host-dax-zygote": 850,
}

PREFIX = "cells-per-host: "
SOAKED = "soak t_s="
FIELD = re.compile(r"(\w+)=(\S+)")

# The columns of a step, in the order the summary says them.
COLUMNS = ("step", "vms", "added", "room_mib", "per_vm_mib", "ready_s", "boot_p99_ms",
           "cell_p99_ms", "tick_p99_ms", "echo_p99_ms", "cat_p99_ms", "fsync_p99_ms", "past")

# Where a VM's memory goes, as a step says it, each the mean of its VMs, in MiB (board 5649): the
# guest's (its RAM its kernel never had, not available, slab, stacks, page tables, page cache, its
# window's struct pages), its VM process's (share, anonymous, shared, page tables), KVM's page
# tables for it, and the daemon's anonymous memory and extents' pages over the VMs.
BREAKDOWN = ("guest_reserved_mib", "guest_used_mib", "guest_slab_mib", "guest_stack_mib",
             "guest_pt_mib", "guest_cached_mib", "guest_memmap_mib", "vmm_pss_mib", "vmm_anon_mib",
             "vmm_shmem_mib", "vmm_pt_mib", "kvm_pt_mib", "daemon_anon_mib", "daemon_cache_mib")


def number(text):
    """`text` as an int, or a float, or as it is."""
    for kind in (int, float):
        try:
            return kind(text)
        except ValueError:
            pass
    return text


def parse(lines):
    """A case's steps, the minutes it held the host for, and how it ended, of its log's `lines`:
    (steps, minutes, end), each step and minute its fields by name, the end its `held` and `limit`
    and whether it `passed`, or None if it said none."""
    steps, minutes, end = [], [], None
    for line in lines:
        at = line.find(PREFIX)
        if at < 0:
            continue
        fields = {name: number(value) for name, value in FIELD.findall(line[at + len(PREFIX):])}
        if line.startswith(SOAKED, at + len(PREFIX)):
            minutes.append(fields)
        elif "step" in fields:
            steps.append(fields)
        elif "held" in fields and "limit" in fields:
            end = {"held": fields["held"], "limit": fields["limit"], "passed": False}
        elif end and line[at + len(PREFIX):].strip() == "passed":
            end["passed"] = True
    return steps, minutes, end


def starved(lines):
    """What a failed case's log `lines` say of a host denied its CPU time (stolen.rs)."""
    return [line[line.find(PREFIX) + len(PREFIX):].strip() for line in lines if f"{PREFIX}starved: " in line]


def summary(steps, end):
    """What a case's `steps` and `end` say: its end, with its last held step's memory per VM and
    probes' p99, that of the step whose VMs are those it held and that was past no budget."""
    if end is None:
        return None
    found = dict(end)
    held = [step for step in steps if step.get("vms") == end["held"] and "past" not in step]
    if held:
        last = held[-1]
        found.update({name: last[name] for name in COLUMNS[3:-1] + BREAKDOWN if name in last})
    return found


def quarters(minutes):
    """The quarters of a soak's `minutes`, each its fields' medians over its minutes that have them.
    The first and the last are the ones the soak judges (soak.rs), of as many minutes, rounded up;
    the two between share what is left."""
    end = -(-len(minutes) // 4)
    last = max(end, len(minutes) - end)
    middle = end + -(-(last - end) // 2)
    found = []
    for part in (minutes[:end], minutes[end:middle], minutes[middle:last], minutes[last:]):
        names = dict.fromkeys(name for minute in part for name in minute)
        if part:
            found.append({name: round(statistics.median(minute[name] for minute in part if name in minute), 2)
                          for name in names} | {"t_s": part[-1]["t_s"]})
    return found


def markdown(cases):
    """The summary of `cases`, each by name its (summary, steps, minutes), as Markdown."""
    out = ["| case | VMs held | limit | MiB per VM | boot p99 ms | cell p99 ms | tick p99 ms "
           "| echo p99 ms | cat p99 ms | fsync p99 ms |", "|" + " --- |" * 10]
    for case, (found, _, _) in cases.items():
        if found is None:
            out.append(f"| {case} | — | no end said | | | | | | | |")
            continue
        cells = [found.get(name, "") for name in ("per_vm_mib", "boot_p99_ms", "cell_p99_ms",
                                                  "tick_p99_ms", "echo_p99_ms", "cat_p99_ms",
                                                  "fsync_p99_ms")]
        out.append(f"| {case} | {found['held']} | {found['limit']} | "
                   + " | ".join(str(cell) for cell in cells) + " |")
    for case, (_, steps, minutes) in cases.items():
        out += ["", f"## {case}", "", "| " + " | ".join(COLUMNS) + " |", "|" + " --- |" * len(COLUMNS)]
        for step in steps:
            out.append("| " + " | ".join(str(step.get(name, "")) for name in COLUMNS) + " |")
        if any(name in step for step in steps for name in BREAKDOWN):
            columns = ("step", "vms") + BREAKDOWN
            out += ["", f"### {case}: MiB per VM", "", "| " + " | ".join(columns) + " |",
                    "|" + " --- |" * len(columns)]
            for step in steps:
                out.append("| " + " | ".join(str(step.get(name, "")) for name in columns) + " |")
        if minutes:
            held = quarters(minutes)
            out += ["", f"### {case}: the median minute of each quarter of the hold", "",
                    "| until (s) | " + " | ".join(str(part["t_s"]) for part in held) + " |",
                    "|" + " --- |" * (len(held) + 1)]
            for name in dict.fromkeys(name for part in held for name in part if name != "t_s"):
                out.append(f"| {name} | " + " | ".join(str(part.get(name, "")) for part in held) + " |")
    return "\n".join(out) + "\n"


def judge(cases, floors, denied=None):
    """The failures of `cases` against `floors`: each case that said no end or didn't pass, or held
    fewer VMs than its floor; and after each, what its log says of a starved host, `denied` by case."""
    failed = []
    for case, (found, _, _) in cases.items():
        before = len(failed)
        if found is None:
            failed.append(f"{case}: said no end: it failed or never ran")
        elif found["held"] < floors.get(case, 0):
            failed.append(f"{case}: held {found['held']} VMs, fewer than its floor of {floors[case]}")
        elif not found["passed"]:
            failed.append(f"{case}: failed after it held {found['held']} VMs: its log says of what")
        if len(failed) > before:
            failed += [f"{case}: {said}" for said in (denied or {}).get(case, [])]
    return failed


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--json", type=Path)
    parser.add_argument("--case", action="append", choices=CASES, dest="cases")
    parser.add_argument("--floor", action="append", default=[], metavar="CASE=N")
    parser.add_argument("results", type=Path)
    args = parser.parse_args(argv)
    floors = dict(FLOORS)
    for given in args.floor:
        case, _, count = given.partition("=")
        if case not in CASES or not count.isdigit():
            parser.error(f"--floor is CASE=N, CASE one of {', '.join(CASES)}: not {given}")
        floors[case] = int(count)
    cases, denied = {}, {}
    for case in args.cases or RAMPS:
        logs = case_logs(args.results, case)
        lines = list(case_lines(logs[-1])) if logs else []
        steps, minutes, end = parse(lines)
        denied[case] = starved(lines)
        cases[case] = (summary(steps, end), steps, minutes)
    sys.stdout.write(markdown(cases))
    failed = judge(cases, floors, denied)
    if args.json:
        args.json.write_text(json.dumps(
            {"cases": {case: {"summary": found, "steps": steps, "minutes": minutes}
                       for case, (found, steps, minutes) in cases.items()},
             "floors": floors, "failed": failed}, indent=1) + "\n")
    for failure in failed:
        print(f"cells-per-host: {failure}", file=sys.stderr)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
