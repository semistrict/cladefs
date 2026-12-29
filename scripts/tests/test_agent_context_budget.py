# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for scripts/check-agent-context-budget.py and live repo budget parity."""

import json
import subprocess
import tempfile
import unittest
from pathlib import Path

import script
from pylib.git_repo_case import GitRepoCase

budget_mod = script.load("check-agent-context-budget")
ROOT = script.SCRIPTS.parent


class AgentContextBudgetRepoTest(unittest.TestCase):
    def test_repo_budget_matches_live_files(self):
        errors = budget_mod.check_exact(ROOT)
        self.assertEqual(errors, [], f"Agent context budget mismatch: {errors}")
        measured = budget_mod.measure(ROOT)
        self.assertIn("AGENTS.md", measured)
        self.assertIn(".claude/agents/verifying-reviewer.md", measured)
        # Keep AGENTS.md under 15 KiB so always-loaded context stays lean.
        self.assertLessEqual(measured["AGENTS.md"], 15 * 1024)


class AgentContextBudgetRatchetTest(GitRepoCase):
    def setUp(self):
        super().setUp()
        self.init_repo()
        self.write("AGENTS.md", "# Rules\nShort index.\n")
        self.write(".claude/agents/reviewer.md", "# Reviewer\nBrief prompt.\n")
        measured = budget_mod.measure(self.repo)
        self.write("scripts/agent-context-budget.json", budget_mod.format_budget(measured))
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "base")

    def run_check(self, *args):
        return subprocess.run(
            ["python3", str(script.SCRIPTS / "check-agent-context-budget.py"),
             "--root", str(self.repo), *args],
            capture_output=True,
            text=True,
        )

    def test_stale_budget_file_fails(self):
        self.write("AGENTS.md", "# Rules\nShort index with unrecorded growth.\n")
        res = self.run_check()
        self.assertEqual(res.returncode, 1)
        self.assertIn("AGENTS.md", res.stderr)

    def test_growth_fails_without_allow_increase_and_passes_with_it(self):
        self.write("AGENTS.md", "# Rules\nShort index plus extra bytes.\n")
        write_res = self.run_check("--write")
        self.assertEqual(write_res.returncode, 0, write_res.stderr)
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "grow")

        denied = self.run_check("--compare-base", "HEAD^1")
        self.assertEqual(denied.returncode, 1)
        self.assertIn("AGENTS.md", denied.stdout)

        allowed = self.run_check("--compare-base", "HEAD^1", "--allow-increase")
        self.assertEqual(allowed.returncode, 0, allowed.stderr)

    def test_shrink_and_new_agent_pass_without_label(self):
        self.write("AGENTS.md", "# Rules\n")
        self.write(".claude/agents/new-reviewer.md", "# New\nFocused.\n")
        self.assertEqual(self.run_check("--write").returncode, 0)
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "shrink and add")

        res = self.run_check("--compare-base", "HEAD^1")
        self.assertEqual(res.returncode, 0, res.stderr)


if __name__ == "__main__":
    unittest.main()
