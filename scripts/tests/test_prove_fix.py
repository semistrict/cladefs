# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for scripts/prove-fix.py verifying distinct exit codes for proven, not-proven,
build-error-on-base, and empty-filter outcomes."""

import json
import os
import stat
import subprocess
import unittest
from pathlib import Path

import script
from pylib.git_repo_case import GitRepoCase

PROVE_FIX = script.SCRIPTS / "prove-fix.py"


class ProveFixTest(GitRepoCase):
    def setUp(self):
        super().setUp()
        self.init_repo()
        self.write("crates/demo/src/lib.rs", "pub fn answer() -> i32 { 41 }\n")
        self.write("crates/demo/tests/demo_test.rs", "#[test]\nfn basic() { assert!(true); }\n")
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "base")
        self.base = self.git("rev-parse", "HEAD")

        # Fake Bazel executable that evaluates `crates/demo/src/lib.rs` and `crates/demo/tests/demo_test.rs`
        # inside its current working directory so worktree isolation is genuinely exercised.
        self.fake_bazel = self.repo.parent / "fake-bazel"
        self.fake_bazel.write_text(
            "#!/usr/bin/env python3\n"
            "import pathlib, sys\n"
            "cmd = sys.argv[1]\n"
            "lib = pathlib.Path('crates/demo/src/lib.rs').read_text()\n"
            "test = pathlib.Path('crates/demo/tests/demo_test.rs').read_text()\n"
            "if 'NEEDS_NEW_API' in test and 'pub fn new_api' not in lib:\n"
            "    print('error[E0425]: cannot find function `new_api`', file=sys.stderr)\n"
            "    sys.exit(1)\n"
            "if cmd == 'build':\n"
            "    sys.exit(0)\n"
            "if '--test_filter=nomatch' in sys.argv:\n"
            "    print('test result: ok. 0 passed; 0 failed; 0 ignored;')\n"
            "    sys.exit(0)\n"
            "if 'assert_eq!(answer(), 42)' in test:\n"
            "    if '42' in lib:\n"
            "        print('test result: ok. 1 passed; 0 failed; 0 ignored;')\n"
            "        sys.exit(0)\n"
            "    print('thread main panicked at assertion left == right')\n"
            "    print('test result: FAILED. 0 passed; 1 failed; 0 ignored;')\n"
            "    sys.exit(3)\n"
            "print('test result: ok. 1 passed; 0 failed; 0 ignored;')\n"
            "sys.exit(0)\n",
            encoding="utf-8",
        )
        self.fake_bazel.chmod(self.fake_bazel.stat().st_mode | stat.S_IXUSR)

    def run_prove(self, *extra):
        return subprocess.run(
            [
                "python3",
                str(PROVE_FIX),
                "//crates/demo:demo_test",
                "--root",
                str(self.repo),
                "--base",
                self.base,
                "--bazel",
                str(self.fake_bazel),
                "--json",
                *extra,
            ],
            capture_output=True,
            text=True,
        )

    def test_proven_bug_fix_returns_zero(self):
        self.write("crates/demo/src/lib.rs", "pub fn answer() -> i32 { 42 }\n")
        self.write(
            "crates/demo/tests/demo_test.rs",
            "#[test]\nfn regression() { assert_eq!(answer(), 42); }\n",
        )
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "fix bug with regression test")

        res = self.run_prove()
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        data = json.loads(res.stdout)
        self.assertEqual(data["verdict"], "proven")
        self.assertEqual(data["base"]["status"], "assertion_failed")
        self.assertEqual(data["head"]["status"], "passed")

    def test_passing_on_base_returns_one(self):
        self.write(
            "crates/demo/tests/demo_test.rs",
            "#[test]\nfn tautology() { assert!(1 == 1); }\n",
        )
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "weak test")

        res = self.run_prove()
        self.assertEqual(res.returncode, 1, res.stdout + res.stderr)
        data = json.loads(res.stdout)
        self.assertEqual(data["verdict"], "not_proven")

    def test_compile_error_on_base_returns_three(self):
        self.write("crates/demo/src/lib.rs", "pub fn new_api() -> i32 { 42 }\n")
        self.write(
            "crates/demo/tests/demo_test.rs",
            "#[test]\nfn uses_new_api() { /* NEEDS_NEW_API */ }\n",
        )
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "new api and test")

        res = self.run_prove()
        self.assertEqual(res.returncode, 3, res.stdout + res.stderr)
        data = json.loads(res.stdout)
        self.assertEqual(data["verdict"], "build_error_on_base")

    def test_empty_filter_match_returns_two(self):
        self.write("crates/demo/src/lib.rs", "pub fn answer() -> i32 { 42 }\n")
        self.write(
            "crates/demo/tests/demo_test.rs",
            "#[test]\nfn regression() { assert_eq!(answer(), 42); }\n",
        )
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "fix")

        res = self.run_prove("--filter", "nomatch")
        self.assertEqual(res.returncode, 2, res.stdout + res.stderr)
        data = json.loads(res.stdout)
        self.assertEqual(data["verdict"], "no_tests_on_base")


if __name__ == "__main__":
    unittest.main()
