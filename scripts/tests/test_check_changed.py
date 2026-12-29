# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for scripts/check-changed.py compact diagnostic extraction and step planning."""

import unittest
from pathlib import Path

import script

cc = script.load("check-changed")
ROOT = script.SCRIPTS.parent


class CompactOutputTest(unittest.TestCase):
    def test_short_output_passes_through_unchanged(self):
        text = "\n\nline 1\nline 2\nline 3\n"
        self.assertEqual(cc.compact_output(text, max_lines=10), "line 1\nline 2\nline 3")

    def test_focuses_window_around_first_primary_diagnostic_with_ansi(self):
        lines = [f"INFO: compiling target {i}" for i in range(60)]
        lines[45] = "\x1b[31merror[E0308]: mismatched types\x1b[0m"
        lines[46] = "  --> crates/local_cell/src/lib.rs:10:5"
        out = cc.compact_output("\n".join(lines), max_lines=12)
        self.assertIn("... (43 earlier lines omitted)", out)
        self.assertIn("error[E0308]: mismatched types", out)
        self.assertIn("crates/local_cell/src/lib.rs:10:5", out)
        self.assertIn("more lines omitted", out)

    def test_falls_back_to_head_and_tail_without_diagnostic_markers(self):
        lines = [f"noise line {i}" for i in range(80)]
        out = cc.compact_output("\n".join(lines), max_lines=10)
        self.assertIn("noise line 0", out)
        self.assertIn("noise line 79", out)
        self.assertIn("70 lines omitted", out)


class PlanStepsTest(unittest.TestCase):
    def test_plans_docs_and_agent_context_checks(self):
        steps = cc.plan_steps(
            ROOT,
            ["AGENTS.md", "docs/internals/profiling.md"],
            "deadbeef",
            static_only=False,
        )
        names = [s.name for s in steps]
        self.assertIn("agent-context-budget", names)
        self.assertIn("check-prose", names)
        self.assertIn("markdown", names)
        self.assertNotIn("bazel-clippy", names)

    def test_plans_targeted_crate_clippy_and_libmachine_strict(self):
        steps = cc.plan_steps(
            ROOT,
            ["crates/local_cell/src/lib.rs", "crates/machined/src/lib.rs"],
            "deadbeef",
            static_only=False,
        )
        by_name = {s.name: s.cmd for s in steps}
        self.assertIn("rust-rules", by_name)
        self.assertIn("bazel-rustfmt", by_name)
        self.assertIn("//crates/local_cell/...", by_name["bazel-clippy"])
        self.assertNotIn("//crates/machined/...", by_name["bazel-clippy"])
        self.assertIn("//crates/machined/...", by_name["bazel-clippy-strict"])

    def test_static_only_skips_bazel_steps(self):
        steps = cc.plan_steps(
            ROOT,
            ["crates/local_cell/src/lib.rs"],
            "deadbeef",
            static_only=True,
        )
        self.assertFalse(any(s.name.startswith("bazel-") for s in steps))


if __name__ == "__main__":
    unittest.main()
