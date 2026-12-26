# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Exercise the nightly report against LLVM exports from another checkout (board 17537)."""

import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import script

report = script.load("coverage-branches")


class CoverageReport(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.report = self.root / "scripts/coverage-branches.py"
        self.report.parent.mkdir()
        shutil.copyfile(script.SCRIPTS / self.report.name, self.report)

    def export(self, name, paths, counts=(1, 0), branches=True, more=()):
        files = list(more)
        for path in paths:
            source = self.root / "crates" / path
            source.parent.mkdir(parents=True, exist_ok=True)
            source.write_text("fn run() { if ready() {} }\n")
            branch = [[1, 15, 1, 22, *counts]] if branches else []
            files.append({"filename": f"/worker/crates/{path}", "branches": branch})
        target = self.root / f"{name}.json"
        target.write_text(json.dumps({"data": [{"files": files}]}))
        return target

    def run_report(self, *args):
        return subprocess.run([sys.executable, self.report, *args], capture_output=True, text=True)

    def test_each_pattern_must_match_across_the_combined_exports(self):
        first = self.export("first", ["local_cell/src/upload.rs"])
        second = self.export("second", ["local_cell/src/upload.rs", "bucket_cell/src/head.rs"], (0, 1))
        result = self.run_report(first, second, "crates/local_cell/src/upload.rs", "head.rs")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("| local_cell/src/upload.rs | 2 | 0 | 100.0% |", result.stdout)
        self.assertIn("never true", result.stdout)

        missing = self.run_report(first, second, "upload.rs", "old/cells.rs", "old/peers.rs")
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn("old/cells.rs", missing.stderr)
        self.assertIn("old/peers.rs", missing.stderr)
        self.assertEqual(missing.stdout, "")

    def simulation(self, *paths, **options):
        """An export of a file of each crate the simulation is there for, and of `paths`."""
        for out in report.LEFT_OUT:
            (self.root / "crates" / out).mkdir(parents=True, exist_ok=True)
        required = [f"{crate}/src/lib.rs" for crate in report.SIMULATED]
        return self.export("full", [*required, *paths], **options)

    def test_the_simulation_reports_every_file_it_builds_but_those_left_out(self):
        # The hand-over, the drain and the Peer WAL were in no report (board 20210).
        new = ["cladefsd/src/drain.rs", "cladefsd/src/migration/handover.rs", "new_crate/src/lib.rs"]
        out = [f"{out}/src/lib.rs" for out in report.LEFT_OUT]
        elsewhere = {"filename": "/worker/tools/src/main.rs", "branches": [[1, 1, 1, 2, 1, 0]]}
        full = self.simulation(*new, *out, "cladefs/tests/madsim.rs", more=[elsewhere])
        result = self.run_report(full, "--simulation")
        self.assertEqual(result.returncode, 0, result.stderr)
        for path in new:
            self.assertIn(f"| {path} | 2 | 1 | 50.0% |", result.stdout)
        for path in [*out, "cladefs/tests/madsim.rs"]:
            self.assertNotIn(path, result.stdout)
        sides = 2 * (len(report.SIMULATED) + len(new))
        self.assertIn(f"| **All** | {sides} | {sides // 2} | 50.0% |", result.stdout)

    def test_an_export_of_another_build_is_refused(self):
        self.simulation()
        result = self.run_report(self.export("other", ["cladefsd/src/lib.rs"]), "--simulation")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("local_cell", result.stderr)
        self.assertEqual(result.stdout, "")

    def test_an_export_without_branches_is_refused(self):
        result = self.run_report(self.simulation(branches=False), "--simulation")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cladefsd", result.stderr)

    def test_code_after_a_files_unit_tests_is_reported(self):
        # As local_cell/src/wal.rs has.
        wal = "local_cell/src/wal.rs"
        source = ["fn a() { if x {} }", "#[cfg(test)]", "#[rustfmt::skip]", "mod tests {",
                  "    fn t() { if x {} }", "}", "fn recovers() { if x {} }",
                  "#[cfg(test)]", "mod none {}", "fn b() { if x {} }", "struct S {", "}"]
        branches = [[line, 10, line, 11, 1, 0] for line in (1, 5, 7, 10)]
        full = self.simulation(more=[{"filename": f"/worker/crates/{wal}", "branches": branches}])
        (self.root / "crates" / wal).write_text("\n".join(source))
        result = self.run_report(full, "--simulation")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"| {wal} | 6 | 3 | 50.0% |", result.stdout)
        self.assertIn("`recovers` (7)", result.stdout)
        self.assertIn("`b` (10)", result.stdout)
        self.assertNotIn("`t`", result.stdout)

    def test_what_is_left_out_must_be_there(self):
        full = self.simulation()
        for out in report.LEFT_OUT:
            (self.root / "crates" / out).rmdir()
        result = self.run_report(full, "--simulation")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(next(iter(report.LEFT_OUT)), result.stderr)


if __name__ == "__main__":
    unittest.main()
