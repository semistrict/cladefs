# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Read the same operation and RPC inventories for CI and migration reports."""

import re
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent.parent
CLADEFSD_PROTO = ROOT / "crates/cladefs_proto/proto/cladefs/cladefsd/v1/cladefsd.proto"
PEER_PROTO = ROOT / "crates/cladefs_proto/proto/cladefs/peer/v1/peer.proto"
RPC_INVENTORY = ROOT / "crates/cladefs/tests/sim/rpc_inventory.rs"
OPS_RS = ROOT / "crates/cladefs_model/src/ops.rs"

RPC_DEF_RE = re.compile(r"^\s*rpc\s+([A-Za-z0-9_]+)\s*\(", re.MULTILINE)
INVENTORY_ENTRY_RE = re.compile(
    r'\(\s*"([A-Za-z0-9_]+)"\s*,\s*RpcCoverage::(Simulated|OutOfScope)\s*\{([^}]*)\}\s*,?\s*\)'
)
OP_FIELD_RE = re.compile(r'op\s*:\s*"([A-Za-z0-9_]+)"')
REASON_FIELD_RE = re.compile(r'reason\s*:\s*"([^"]+)"')
OP_ENUM_BLOCK_RE = re.compile(r"pub enum Op\s*\{(.*?)^\}", re.MULTILINE | re.DOTALL)
OP_VARIANT_RE = re.compile(r"^\s{4}([A-Z][A-Za-z0-9_]*)\s*(?:\{|,)", re.MULTILINE)
VARIANT_COUNT_RE = re.compile(r"pub const VARIANT_COUNT:\s*usize\s*=\s*(\d+);")


def extract_proto_rpcs(path: Path) -> list[str]:
    return RPC_DEF_RE.findall(path.read_text())


def extract_inventory_table(text: str, table_name: str) -> list[tuple[str, str, str]]:
    m = re.search(
        rf"pub const {table_name}\b.*?=\s*&\[(.*?)\];",
        text,
        re.DOTALL,
    )
    if not m:
        raise AssertionError(f"missing `{table_name}` table in {RPC_INVENTORY}")
    body = m.group(1)
    entries = []
    for rpc_name, status, fields in INVENTORY_ENTRY_RE.findall(body):
        if status == "Simulated":
            op_m = OP_FIELD_RE.search(fields)
            if not op_m:
                raise AssertionError(f"{table_name}: `{rpc_name}` Simulated entry missing `op`")
            entries.append((rpc_name, status, op_m.group(1)))
        else:
            r_m = REASON_FIELD_RE.search(fields)
            if not r_m or not r_m.group(1).strip():
                raise AssertionError(f"{table_name}: `{rpc_name}` OutOfScope missing `reason`")
            entries.append((rpc_name, status, r_m.group(1).strip()))
    return entries


def extract_op_variants() -> tuple[list[str], int]:
    text = OPS_RS.read_text()
    block = OP_ENUM_BLOCK_RE.search(text)
    if not block:
        raise AssertionError(f"could not locate `pub enum Op` in {OPS_RS}")
    variants = OP_VARIANT_RE.findall(block.group(1))
    count_m = VARIANT_COUNT_RE.search(text)
    if not count_m:
        raise AssertionError(f"could not locate `Op::VARIANT_COUNT` in {OPS_RS}")
    return variants, int(count_m.group(1))


def _matches(pattern, text):
    """A changed declaration must not silently produce an empty inventory."""
    matches = re.findall(pattern, text, re.MULTILINE | re.DOTALL)
    if not matches:
        raise ValueError(f"missing simulation inventory: {pattern}")
    return matches


def _milestones():
    """Collect emitted names separately from the subset required on every corpus replay."""
    names = set()
    for source in RPC_INVENTORY.parent.glob("*.rs"):
        text = source.read_text()
        for arg in re.findall(r"\.milestone\((.*?)\);", text, re.DOTALL):
            if arg == "name" and source.name == "observer.rs":
                continue  # ProtocolObserver forwarding the same name to CoverageReport.
            if arg.isidentifier():
                # A conditional expression bound immediately before the call.
                expr, = _matches(rf"let {arg} =\s*(if [^;]+);\s*self\.observer\(\)\.milestone", text)
                arg = expr
            names.update(_matches(r'"(\w+)"', arg))
    return sorted(names)


def guards():
    """Enumerate what the Rust matches and the RPC checks actually guard."""
    model = OPS_RS.parent
    guards = (RPC_INVENTORY.parent / "coverage_guards.rs").read_text()
    modes = guards + (model / "coverage_guards.rs").read_text()
    enums = {}
    for name, body in _matches(r"fn classify_\w+\(\w+: (\w+)\)(.*?^})", modes):
        enums[name] = _matches(r"^ +\w+::(\w+) =>", body)
    sections = {}
    for name, fields in _matches(r"let (\w+Config) \{(.*?)\} = ", guards):
        sections[name] = _matches(r"^ +(\w+): _", fields)
    rules, = _matches(r"let bucket_cell::Rules \{(.*?)\} = rules;", guards)
    milestones, = _matches(r"pub const REQUIRED_MILESTONES: .*?= &\[(.*?)\];",
                           (model / "observer.rs").read_text())
    core, = _matches(r"pub const PEER_WAL_CORE_ACTIONS: .*?= &\[(.*?)\];",
                     (ROOT / "crates/spec_models/src/peer_wal_trace.rs").read_text())
    rpcs = {}
    for table, proto in [("CLADEFSD_RPCS", CLADEFSD_PROTO), ("PEER_RPCS", PEER_PROTO)]:
        entries = extract_inventory_table(RPC_INVENTORY.read_text(), table)
        if sorted(rpc for rpc, _, _ in entries) != sorted(extract_proto_rpcs(proto)):
            raise ValueError(f"{table} differs from {proto}")
        rpcs[table] = {rpc: {status: detail} for rpc, status, detail in entries}
    emitted = _milestones()
    required = _matches(r'"(\w+)"', milestones)
    missing = set(required).difference(emitted)
    if missing:
        raise ValueError(f"no emission site for required milestones: {sorted(missing)}")
    return {
        "operations": extract_op_variants()[0],
        "milestones": emitted,
        "required_milestones": required,
        "peer_wal_core_actions": _matches(r'"(\w+)"', core),
        "enums": enums,
        "config_fields": sections,
        "rules": _matches(r"^ +(\w+),", rules),
        "rpcs": rpcs,
    }


# A runner phase such as *_needs_* does not imply a production rule was disabled.
MUTATIONS = {
    "wal_follows": {
        "test": "logs_need_to_follow_needs_wal_follows",
        "reach": "Keep A's local free through a crash, upload on B, return to A with the old log",
        "oracle": "An uploaded change on B fences A's log. Check A's first read after retaking the cell",
        "gap": "Need a guest free under bucket blackout, retained disk and paired rule builds",
    },
    "wal_preserve_on_take": {
        "test": "wal_trace::peer_wal_trace_rejects_broken_preserve_peer_on_take",
        "reach": "Peer ACK with bucket behind, writer crash, take with live backup",
        "oracle": "Intact model rejects Take head_peer, mutated model violates AckedNeverLost",
        "gap": "Need normalized Peer WAL events, including the head after the takeover CAS",
    },
}


def require_mutations(active):
    """A libtest filter for an ignored or missing test can exit successfully with zero runs."""
    for rule, mutation in MUTATIONS.items():
        if mutation["test"] not in active:
            raise ValueError(f"missing active negative test for {rule}")


def checklist(cases, phases, corpus):
    """Resolve historical selectors against real libtest binaries, including cross-crate matches."""
    inventory = guards()
    for kind in ("aimed", "sought"):
        if not corpus[kind]:
            raise ValueError(f"empty {kind} corpus")
        for case in corpus[kind]:
            if not case["reaches"] or set(case["reaches"]).difference(inventory["milestones"]):
                raise ValueError(f"invalid {kind} milestones: {case['reaches']}")
    inventory["corpus"] = corpus
    names = {}
    tests = {}
    for (binary, name), phase in sorted(phases.items()):
        tests.setdefault(binary, {})[name] = phase
        if phase in ("simulated", "once"):
            names.setdefault(name, []).append(f"{binary}::{name}")
    require_mutations({name for name, phase in tests["cladefs::madsim"].items()
                       if phase != "ignored"})
    if missing := MUTATIONS.keys() - set(inventory["rules"]):
        raise ValueError(f"missing rule switches: {sorted(missing)}")
    profiles = {name: (profile, bool(nvme)) for name, nvme, profile in _matches(
        r"fn (\w+)\(\) \{\s*run_seed_profile(_nvme)?\(sim::SeedProfile::(\w+)\);",
        (RPC_INVENTORY.parent.parent / "madsim.rs").read_text())}
    regressions = []
    previous = {}
    for seed, targets, bug in cases:
        if not bug or not targets or any(name not in names for name in targets):
            raise ValueError(f"unresolved regression {seed}: {targets} {bug}")
        reference, _, description = bug.partition(": ")
        reach = description or bug
        # Several different failures can share one board item. Resolve shorthand
        # against the latest full entry, keeping this seed's own details separate.
        if reach.startswith("the same"):
            if reference not in previous:
                raise ValueError(f"no earlier description for {seed}: {bug}")
            earlier, cause = previous[reference]
            reach = f"Like seed {earlier} ({cause}): {reach}"
        else:
            previous[reference] = seed, reach
        for name in targets:
            for test in names[name]:
                # A single seed may name both a syscall-level test and a cluster workload.
                # Preserve each obligation even when the same bug triggered both.
                setup = {"scenario": test}
                if name in profiles and test.startswith("cladefs::madsim::"):
                    profile, nvme = profiles[name]
                    setup = {"profile": profile, "force_nvme_latency": nvme}
                regressions.append({
                    "seed": seed, "target": test, "bug": reference, "setup": setup,
                    "reach": reach,
                    "falsim": None, "evidence": None,
                    "gap": "No reviewed reproducer and oracle comparison",
                })
    return {"regressions": regressions, "tests": tests, "guards": inventory,
            "mutations": MUTATIONS}
