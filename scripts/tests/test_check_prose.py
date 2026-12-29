# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for scripts/check-prose.py and live verification of repo docs."""

import unittest
from pathlib import Path

import script

prose = script.load("check-prose")
ROOT = script.SCRIPTS.parent


class CheckProseTest(unittest.TestCase):
    def test_repo_docs_have_no_prose_tells(self):
        paths = prose.default_paths(ROOT)
        self.assertTrue(any(p.name == "AGENTS.md" for p in paths))
        self.assertTrue(any("docs/internals" in p.as_posix() for p in paths))
        violations = []
        for path in paths:
            for line_no, rule, snippet in prose.offenders(path):
                violations.append(f"{path}:{line_no}: {rule}: {snippet}")
        self.assertEqual(violations, [])

    def test_flags_banned_words_and_phrases_outside_code(self):
        sample = (
            "# Overview\n"
            "This design will seamlessly leverage a tapestry of layers.\n"
            "It is worth noting that the daemon restarts.\n"
            "Inline `leverage` and `delve()` are code, not prose.\n"
            "```rust\n"
            "// delve into pivotal seamless tapestry\n"
            "```\n"
            "Clean sentence after the fence.\n"
        )
        hits = prose.offenders(Path("doc.md"), text=sample)
        rules = [(line, rule) for line, rule, _ in hits]
        self.assertEqual(
            rules,
            [
                (2, "word 'tapestry'"),
                (2, "word 'leverage'"),
                (3, "phrase 'it is worth noting'"),
            ],
        )


if __name__ == "__main__":
    unittest.main()
