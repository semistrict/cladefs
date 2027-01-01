# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Exhaustiveness check for the unified MadSim simulator (`crates/cladefs/tests/sim/`).

Every `rpc` declared in `cladefsd.proto` and `peer.proto` must be explicitly classified in
`crates/cladefs/tests/sim/rpc_inventory.rs` as either `Simulated { op }` (pointing to a real
variant of `Op` in `crates/cladefs_model/src/ops.rs`) or `OutOfScope { reason }` (with a non-empty
justification). Adding a new RPC without wiring it into the unified simulator fails CI here.
"""

import unittest
from pathlib import Path

import script  # Put scripts/ on sys.path for standalone unittest discovery.
from pylib.sim_inventory import (
    CLADEFSD_PROTO, OPS_RS, PEER_PROTO, RPC_INVENTORY,
    checklist, extract_inventory_table, extract_op_variants, extract_proto_rpcs,
)


class SimExhaustiveness(unittest.TestCase):
    def test_parity_resolves_every_matching_binary_but_never_an_ignored_case(self):
        cases = [(123, ("test",), "board 1: an old log returned")]
        phases = {
            ("cladefs::madsim", "logs_need_to_follow_needs_wal_follows"): "searches",
            ("cladefs::madsim", "wal_trace::peer_wal_trace_rejects_broken_preserve_peer_on_take"):
                "simulated",
            ("first", "test"): "simulated",
            ("second", "test"): "once",
            ("third", "test"): "ignored",
        }
        joint = ["wal_dropped_by_a_refused_take", "settled_by_a_sync"]
        corpus = {
            "aimed": [{"reaches": ["left_log_went_on"]}],
            "sought": [{"reaches": joint}, {"reaches": [joint[0]]}],
            "sought_among": 2000,
        }
        result = checklist(cases, phases, corpus)
        self.assertEqual(result["guards"]["corpus"], corpus)
        with self.assertRaisesRegex(ValueError, "invalid sought milestones"):
            checklist(cases, phases, dict(corpus, sought=[{"reaches": ["missing"]}]))
        self.assertEqual([r["target"] for r in result["regressions"]],
                         ["first::test", "second::test"])
        # Board 17463 has two distinct bugs, each followed by shorthand entries.
        repeated = [(124, ("test",), "board 1: a drainer timed out"),
                    (125, ("test",), "board 1: the same"),
                    (126, ("test",), "board 1: the same, after a crash")]
        rows = checklist(cases + repeated, phases, corpus)["regressions"]
        self.assertEqual(rows[-1]["reach"],
                         "Like seed 124 (a drainer timed out): the same, after a crash")
        with self.assertRaisesRegex(ValueError, "no earlier description"):
            checklist(repeated[1:], phases, corpus)
        with self.assertRaisesRegex(ValueError, "unresolved regression"):
            checklist([(123, ("missing",), "a lost write")], phases, corpus)
        phases["cladefs::madsim", "logs_need_to_follow_needs_wal_follows"] = "ignored"
        with self.assertRaisesRegex(ValueError, "missing active negative test"):
            checklist(cases, phases, corpus)

    def test_op_variant_count_matches_enum(self):
        variants, declared_count = extract_op_variants()
        self.assertEqual(
            len(variants),
            declared_count,
            f"Op::VARIANT_COUNT={declared_count} does not match {len(variants)} variants in {OPS_RS}",
        )
        self.assertEqual(len(variants), len(set(variants)), "duplicate Op variants")

    def test_cladefsd_proto_rpcs_are_exhaustively_inventoried(self):
        self._check_proto(CLADEFSD_PROTO, "CLADEFSD_RPCS")

    def test_peer_proto_rpcs_are_exhaustively_inventoried(self):
        self._check_proto(PEER_PROTO, "PEER_RPCS")

    def _check_proto(self, proto_path: Path, table_name: str):
        proto_rpcs = extract_proto_rpcs(proto_path)
        self.assertGreater(len(proto_rpcs), 0, f"no RPCs parsed from {proto_path}")
        inv_entries = extract_inventory_table(RPC_INVENTORY.read_text(), table_name)
        inv_names = [name for name, _, _ in inv_entries]
        self.assertEqual(
            len(inv_names),
            len(set(inv_names)),
            f"duplicate RPC names in {table_name}",
        )
        proto_set = set(proto_rpcs)
        inv_set = set(inv_names)
        missing = sorted(proto_set - inv_set)
        extra = sorted(inv_set - proto_set)
        self.assertEqual(
            missing,
            [],
            f"{proto_path.name} defines RPCs missing from {table_name} in rpc_inventory.rs: {missing}",
        )
        self.assertEqual(
            extra,
            [],
            f"{table_name} in rpc_inventory.rs lists RPCs absent from {proto_path.name}: {extra}",
        )
        variants, _ = extract_op_variants()
        variant_set = set(variants)
        bad_ops = [
            (rpc, op)
            for rpc, status, op in inv_entries
            if status == "Simulated" and op not in variant_set
        ]
        self.assertEqual(
            bad_ops,
            [],
            f"{table_name} maps Simulated RPCs to non-existent Op variants: {bad_ops}",
        )


if __name__ == "__main__":
    unittest.main()
