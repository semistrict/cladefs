# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""scripts/hunt-scale.py, and Nightly's and Hunt's jobs that read its plan (board 17468)."""

import datetime
import io
import json
import re
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path

import script

ROOT = Path(__file__).resolve().parent.parent.parent
WORKFLOWS = [ROOT / ".github" / "workflows" / name for name in ("nightly.yml", "hunt.yml")]
SCALE = script.load("hunt-scale")
NIGHT = datetime.date(2026, 12, 15)
# What a job reads of the plan: `fromJson(needs.plan.outputs.scale)` and the path past it.
READ = re.compile(r"fromJson\(needs\.plan\.outputs\.scale\)((?:\.[a-z_]+)+)")


def jobs(text):
    """Each job of a workflow's `text`: its key and its text."""
    body = text.split("\njobs:\n", 1)[1]
    return re.findall(r"^  ([a-z][a-z0-9-]*):\n(.*?)(?=^  [a-z]|\Z)", body, re.MULTILINE | re.DOTALL)


class Workflows(unittest.TestCase):
    """What the workflows read of the plan is there at every scale: a path the plan lacks is ''
    to GitHub's expressions, a matrix of no shards a job skipped and a timeout of nothing its six
    hours, none of it said."""

    def test_every_path_a_job_reads_is_in_every_scales_plan(self):
        reads = 0
        for workflow in WORKFLOWS:
            for path in READ.findall(workflow.read_text()):
                reads += 1
                for name in SCALE.SCALES:
                    value = SCALE.plan(name, NIGHT)
                    for key in path.strip(".").split("."):
                        self.assertIn(key, value, f"{workflow.name}: {path} at {name}")
                        value = value[key]
                    self.assertNotIn(value, ("", [], None), f"{workflow.name}: {path} at {name}")
        self.assertGreater(reads, 20)

    def test_every_job_reading_the_plan_needs_it(self):
        for workflow in WORKFLOWS:
            for key, text in jobs(workflow.read_text()):
                if READ.search(text):
                    self.assertRegex(text, r"\n    needs: (plan|\[.*\bplan\b.*\])\n",
                                     f"{workflow.name}: {key}")

    def test_the_plan_is_made_once_a_run_by_the_script(self):
        for workflow in WORKFLOWS:
            plan = dict(jobs(workflow.read_text()))["plan"]
            self.assertIn("scale: ${{ steps.scale.outputs.scale }}", plan)
            self.assertIn('run: scripts/hunt-scale.py --scale "$SCALE"', plan)


class Scales(unittest.TestCase):

    def test_hotbed_where_hotbed_runs_the_job_and_github_elsewhere(self):
        self.assertEqual(SCALE.chosen("", {"HOTBED_CI": "true"}), "hotbed")
        self.assertEqual(SCALE.chosen("", {}), "github")
        self.assertEqual(SCALE.chosen("", {"HOTBED_CI": "1"}), "github")

    def test_what_is_asked_for_wins_the_input_first(self):
        self.assertEqual(SCALE.chosen("", {"HOTBED_CI": "true", "CLADEFS_HUNT_SCALE": "smoke"}),
                         "smoke")
        self.assertEqual(SCALE.chosen("github", {"CLADEFS_HUNT_SCALE": "smoke"}), "github")

    def test_a_scale_no_one_has_is_refused(self):
        with self.assertRaisesRegex(ValueError, "no scale 'huge'"):
            SCALE.chosen("huge", {})
        with self.assertRaises(SystemExit), redirect_stderr(io.StringIO()):
            SCALE.main(["--scale", "huge"], {})

    def test_no_two_scales_of_a_night_or_two_nights_share_a_seed(self):
        """GitHub's runs and hotbed's search different seeds each night, and new ones the next."""
        ranges = []
        for night in (NIGHT, NIGHT + datetime.timedelta(days=1)):
            for name in SCALE.SCALES:
                planned = SCALE.plan(name, night)
                used = [planned["madsim"]["first"] + planned["madsim"]["count"],
                        planned["hostile"]["seed"] + len(planned["hostile"]["shards"]) + 1,
                        planned["fdisk"]["seed"] + len(planned["fdisk"]["shards"]) + 1]
                ranges.append((planned["seed"], max(used), f"{name} {night}"))
        ranges.sort()
        for (_, end, name), (start, _, other) in zip(ranges, ranges[1:]):
            self.assertLessEqual(end, start, f"{name} reaches {other}")

    def test_no_job_outlasts_six_hours(self):
        for name in SCALE.SCALES:
            planned = SCALE.plan(name, NIGHT)
            for hunter, values in planned.items():
                if isinstance(values, dict):
                    self.assertLessEqual(values["timeout"], 330, f"{name} {hunter}")
                    self.assertLessEqual(values.get("test_timeout", 0), values["timeout"] * 60,
                                         f"{name} {hunter}")

    def test_the_plan_is_an_output_and_the_summary_a_table(self):
        with tempfile.TemporaryDirectory() as directory:
            output, summary = Path(directory) / "output", Path(directory) / "summary"
            with redirect_stderr(io.StringIO()):
                SCALE.main(["--date", "20261215"], {"HOTBED_CI": "true",
                                                    "GITHUB_OUTPUT": str(output),
                                                    "GITHUB_STEP_SUMMARY": str(summary)})
            key, value = output.read_text().rstrip("\n").split("=", 1)
            self.assertEqual(key, "scale")
            self.assertEqual(json.loads(value), SCALE.plan("hotbed", NIGHT))
            self.assertIn("| madsim | 20,000 seeds from 20261215200000, 20 shards |",
                          summary.read_text())


if __name__ == "__main__":
    unittest.main()
