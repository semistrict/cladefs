# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""scripts/hunt-scale.py, and Nightly's and Hunt's jobs that read its plan (board 17468)."""

import datetime
import hashlib
import io
import json
import os
import re
import subprocess
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

import script

ROOT = Path(__file__).resolve().parent.parent.parent
WORKFLOWS = [ROOT / ".github" / "workflows" / name for name in ("nightly.yml", "hunt.yml")]
SCALE = script.load("hunt-scale")
NIGHT = datetime.date(2026, 12, 15)
# What a job reads of the plan: `fromJson(needs.plan.outputs.scale)` and the path past it.
READ = re.compile(r"fromJson\(needs\.plan\.outputs\.scale\)((?:\.[a-z0-9_]+)+)")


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

    def test_hunt_leaves_libtest_options_to_the_fuzz_targets(self):
        """Bazel appends --test_arg to the macro's args. Repeating either option
        stops libtest before corpus replay in both suites (board 17957)."""
        hunt = (ROOT / ".github/workflows/hunt.yml").read_text()
        fuzz = dict(jobs(hunt))["fuzz"]
        self.assertNotRegex(fuzz, r"""--test_arg(?:=|\s+)["']?--(?:nocapture|test-threads)\b""")

    def test_hunt_fuzz_reserves_heavy_build_memory(self):
        """Opt + SanCov Bazel fuzz builds match ci.yml's heavy Linux jobs."""
        hunt = (ROOT / ".github/workflows/hunt.yml").read_text()
        fuzz = dict(jobs(hunt))["fuzz"]
        self.assertEqual(re.findall(r"^      HOTBED_VM_MEMORY: (.+)$", fuzz, re.M), ["8G"])

    def test_hunt_fuzz_scales_and_runs_by_effective_bazel_jobs(self):
        """hunt.yml reads effective Bazel jobs from hunt-scale.py and caps --local_test_jobs."""
        hunt = (ROOT / ".github/workflows/hunt.yml").read_text()
        fuzz = dict(jobs(hunt))["fuzz"]
        self.assertIn(
            'sizes=$(scripts/hunt-scale.py fuzz "$SECS" "$BUDGET" "$targets" "$cpus" --config "$CONFIG")',
            fuzz,
        )
        self.assertIn('read -r secs test_timeout jobs <<< "$sizes"', fuzz)
        self.assertIn('--local_test_jobs="$jobs"', fuzz)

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
                        planned["fdisk"]["seed"] + len(planned["fdisk"]["shards"]) + 1,
                        planned["proptest"]["seed"] + 1]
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

    def test_a_fuzz_job_keeps_its_plans_seconds_where_its_budget_holds_them(self):
        """GitHub's runners (4 vCPUs, //:fuzz_tests's 18 targets in 5 waves) keep their 30 s a
        harness, and hotbed's 48-CPU node its hour; smaller nodes give each harness less."""
        github, hotbed = (SCALE.plan(name, NIGHT)["fuzz"] for name in ("github", "hotbed"))
        self.assertEqual(SCALE.fuzz_run(github["secs"], github["budget"], 18, 4)[0], 30)
        self.assertEqual(SCALE.fuzz_run(hotbed["secs"], hotbed["budget"], 18, 48)[0], 3_600)
        self.assertEqual(SCALE.fuzz_run(hotbed["secs"], hotbed["budget"], 18, 8)[0], 1_200)
        self.assertEqual(SCALE.fuzz_run(hotbed["secs"], hotbed["budget"], 1, 1)[0], 3_600)

    def test_no_fuzz_job_outlasts_its_timeout_on_any_node(self):
        """Whatever node it lands on: every wave of harnesses within the budget, a hang in the last
        wave said by Bazel's TIMEOUT before the job's own (review 1169)."""
        for name in SCALE.SCALES:
            fuzz = SCALE.plan(name, NIGHT)["fuzz"]
            for targets in (1, 4, 18, 19, 40):
                for cpus in (1, 2, 4, 8, 16, 48, 64):
                    secs, test_timeout = SCALE.fuzz_run(fuzz["secs"], fuzz["budget"], targets, cpus)
                    waves = -(-targets // cpus)
                    self.assertGreaterEqual(secs, 1)
                    self.assertLessEqual(secs, fuzz["secs"])
                    last_starts = (waves - 1) * secs * SCALE.MOST_HARNESSES
                    if secs > 1:
                        self.assertLessEqual(last_starts + test_timeout,
                                             fuzz["budget"] + SCALE.FUZZ_SLACK_SECS,
                                             f"{name}: {targets} targets on {cpus} CPUs")
                    self.assertLessEqual(SCALE.FUZZ_BUILD_SECS + fuzz["budget"] + SCALE.FUZZ_SLACK_SECS,
                                         fuzz["timeout"] * 60, name)

    def test_fuzz_sizes_are_said_as_the_step_reads_them(self):
        out = io.StringIO()
        with redirect_stdout(out):
            self.assertEqual(SCALE.main(["fuzz", "30", "1800", "18", "4"], {}), 0)
        self.assertEqual(out.getvalue(), f"30 {30 * 4 + SCALE.FUZZ_SLACK_SECS} 4\n")
        # A count that isn't one, or a suite or node of none (a Bazel query that failed): no sizes,
        # rather than a plan's full seconds for a suite of unknown waves (review 1170).
        for bad in (["eighteen", "4"], ["0", "4"], ["18", "0"], ["18", "4", "--config"]):
            with self.assertRaises(SystemExit), redirect_stdout(io.StringIO()):
                SCALE.main(["fuzz", "30", "1800", *bad], {})
        for bad_env in ("0", "-1", "two"):
            with self.assertRaises(SystemExit), redirect_stdout(io.StringIO()):
                SCALE.main(["fuzz", "30", "1800", "18", "32"], {"CLADEFS_BAZEL_JOBS": bad_env})

    def test_effective_jobs_honors_env_and_bazelrc_caps(self):
        """Raw nproc is capped by CLADEFS_BAZEL_JOBS and .bazelrc --jobs / --local_test_jobs."""
        hotbed = SCALE.plan("hotbed", NIGHT)["fuzz"]
        # Regression for 330m fuzz-0 timeouts: 32-vCPU Hotbed VM capped at --jobs=2.
        out = io.StringIO()
        with redirect_stdout(out):
            self.assertEqual(
                SCALE.main(
                    ["fuzz", str(hotbed["secs"]), str(hotbed["budget"]), "18", "32", "--config", "fuzz"],
                    {"CLADEFS_BAZEL_JOBS": "2"},
                ),
                0,
            )
        secs, test_timeout, jobs = (int(x) for x in out.getvalue().split())
        self.assertEqual((secs, test_timeout, jobs), (400, 400 * 4 + SCALE.FUZZ_SLACK_SECS, 2))

        # Single-target madsim_fuzz_tests still keeps its full hour at --jobs=2.
        out = io.StringIO()
        with redirect_stdout(out):
            self.assertEqual(
                SCALE.main(
                    ["fuzz", str(hotbed["secs"]), str(hotbed["budget"]), "1", "32", "--config", "madsim"],
                    {"CLADEFS_BAZEL_JOBS": "2"},
                ),
                0,
            )
        self.assertEqual(out.getvalue(), f"3600 {3600 * 4 + SCALE.FUZZ_SLACK_SECS} 2\n")

        # CLADEFS_BAZEL_JOBS cannot raise effective jobs above available CPUs.
        self.assertEqual(SCALE.effective_jobs(2, {"CLADEFS_BAZEL_JOBS": "8"}, bazelrc_paths=[]), 2)

        with tempfile.TemporaryDirectory() as tmp:
            rc = Path(tmp) / ".bazelrc"
            rc.write_text(
                "# build --jobs=1\n"
                "common --jobs=8\n"
                "build --jobs=6\n"
                "build --jobs=2\n"
                "test:hotbed-unit --local_test_jobs=1\n"
                "test:fuzz --local_test_jobs=3\n"
            )
            self.assertEqual(SCALE.bazel_rc_jobs([rc], configs=("fuzz",)), 2)
            self.assertEqual(SCALE.bazel_rc_jobs([rc], configs=("hotbed-unit",)), 1)
            # Test-level --jobs overrides build-level --jobs; --local_test_jobs=0 resets.
            rc.write_text(
                "build --jobs=2\n"
                "test --jobs 5\n"
                "test --local_test_jobs=1\n"
                "test --local_test_jobs=0\n"
            )
            self.assertEqual(SCALE.bazel_rc_jobs([rc]), 5)
            # -jN / -j N and auto reset.
            rc.write_text("build -j3\n")
            self.assertEqual(SCALE.bazel_rc_jobs([rc]), 3)
            rc.write_text("build -j 2\nbuild --jobs=auto\n")
            self.assertIsNone(SCALE.bazel_rc_jobs([rc]))
            # HOME/.bazelrc is read automatically even without CLADEFS_BAZEL_JOBS.
            rc.write_text("build --jobs=2\n")
            out = io.StringIO()
            with redirect_stdout(out):
                self.assertEqual(
                    SCALE.main(
                        ["fuzz", str(hotbed["secs"]), str(hotbed["budget"]), "17", "32", "--config", "fuzz"],
                        {"HOME": tmp, "CLADEFS_BAZELRC_PATHS": str(rc)},
                    ),
                    0,
                )
            self.assertEqual(out.getvalue(), f"400 {400 * 4 + SCALE.FUZZ_SLACK_SECS} 2\n")

            # CLI --config expands at its use site AFTER home .bazelrc unconditional flags,
            # including nested --config definitions (review finding #6782).
            workspace_rc = Path(tmp) / "workspace.bazelrc"
            home_rc = Path(tmp) / "home.bazelrc"
            workspace_rc.write_text(
                "build:fuzz --jobs=1\n"
                "build:outer --config=inner\n"
                "build:inner --jobs=1\n"
            )
            home_rc.write_text("build --jobs=2\n")
            self.assertEqual(
                SCALE.effective_jobs(
                    32,
                    {"CLADEFS_BAZEL_JOBS": "2"},
                    bazelrc_paths=[workspace_rc, home_rc],
                    configs=("fuzz",),
                ),
                1,
            )
            self.assertEqual(
                SCALE.effective_jobs(
                    32,
                    {"CLADEFS_BAZEL_JOBS": "2"},
                    bazelrc_paths=[workspace_rc, home_rc],
                    configs=("outer",),
                ),
                1,
            )
            # Platform config expands at the winning --enable_platform_specific_config position,
            # so a later `test --jobs=1` overrides `build:linux --jobs=2` (finding #6784).
            plat_rc = Path(tmp) / "platform.bazelrc"
            plat_rc.write_text(
                "common --enable_platform_specific_config\n"
                "build:linux --jobs=2\n"
                "test --jobs=1\n"
            )
            self.assertEqual(SCALE.bazel_rc_jobs([plat_rc], host_cpus=4, platform_config="linux"), 1)
            plat_rc.write_text(
                "common --enable_platform_specific_config\n"
                "build:linux --jobs=1\n"
                "test --noenable_platform_specific_config\n"
            )
            self.assertIsNone(SCALE.bazel_rc_jobs([plat_rc], host_cpus=4, platform_config="linux"))

            # Resource expressions on both --jobs and --local_test_jobs match Bazel 9.3.3
            # rounding (half ties up), zero handling, and single-op validation (findings #6783/#6785).
            expr_rc = Path(tmp) / "expr.bazelrc"
            expr_rc.write_text("test --jobs=HOST_CPUS*0.5\n")
            self.assertEqual(SCALE.effective_jobs(2, {}, bazelrc_paths=[expr_rc]), 1)
            self.assertEqual(SCALE.effective_jobs(3, {}, bazelrc_paths=[expr_rc]), 2)
            self.assertEqual(
                SCALE.effective_jobs(32, {"CLADEFS_BAZEL_JOBS": "2"}, bazelrc_paths=[expr_rc]),
                1,
            )
            expr_rc.write_text("test --local_test_jobs=HOST_CPUS*0.5\n")
            self.assertEqual(SCALE.effective_jobs(2, {}, bazelrc_paths=[expr_rc]), 1)
            self.assertEqual(SCALE.effective_jobs(3, {}, bazelrc_paths=[expr_rc]), 2)
            expr_rc.write_text("test --local_test_jobs=HOST_CPUS-1\n")
            self.assertEqual(SCALE.effective_jobs(4, {}, bazelrc_paths=[expr_rc]), 3)
            # Zero resets --local_test_jobs to unlimited, while --jobs=HOST_CPUS-2 on 2 CPUs fails.
            expr_rc.write_text("test --local_test_jobs=HOST_CPUS-2\n")
            self.assertEqual(SCALE.effective_jobs(2, {}, bazelrc_paths=[expr_rc]), 2)
            for unsupported in (
                "test --jobs=HOST_CPUS-2\n",
                "test --jobs=HOST_CPUS*0.5-1\n",
                "test --jobs=HOST_CPUS+1\n",
                "test --jobs=HOST_RAM*0.001\n",
                "test --local_test_jobs=HOST_RAM*.5\n",
                "build --jobs=0\n",
            ):
                expr_rc.write_text(unsupported)
                with self.assertRaises(ValueError, msg=unsupported):
                    SCALE.effective_jobs(2, {}, bazelrc_paths=[expr_rc])

    @unittest.skipUnless(hasattr(os, "sched_getaffinity"), "Linux Hotbed CI installer")
    def test_hotbed_installer_and_hunt_scale_agree_on_jobs(self):
        """End-to-end seam: install-bazelisk.sh's --jobs=2 and CLADEFS_BAZEL_JOBS keep fuzz-0
        within its 330m timeout even when nproc reports 32 CPUs."""
        installer = ROOT / ".github" / "actions" / "bazel" / "install-bazelisk.sh"
        hotbed = SCALE.plan("hotbed", NIGHT)["fuzz"]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home = root / "home"
            cache = root / "cache"
            bin_dir = root / "bin"
            (cache / "bin").mkdir(parents=True)
            home.mkdir()
            github_env = root / "github_env"
            github_env.write_text("")
            payload = b"#!/bin/sh\necho fake-bazelisk\n"
            ver_match = re.search(r"^version=(\S+)$", installer.read_text(), re.MULTILINE)
            self.assertIsNotNone(ver_match, "install-bazelisk.sh missing version=")
            cached = cache / "bin" / f"bazelisk-{ver_match.group(1)}-linux-amd64"
            cached.write_bytes(payload)
            cached.chmod(0o755)
            env = {
                "PATH": os.environ["PATH"],
                "HOME": str(home),
                "HOTBED_CI": "true",
                "HOTBED_MEMORY_BYTES": str(8 << 30),
                "GITHUB_ENV": str(github_env),
                "CLADEFS_BAZELISK_CACHE_DIR": str(cache),
                "CLADEFS_BAZELISK_BIN_DIR": str(bin_dir),
                "CLADEFS_BAZELISK_OS": "linux",
                "CLADEFS_BAZELISK_ARCH": "x86_64",
                "CLADEFS_BAZELISK_SHA256": hashlib.sha256(payload).hexdigest(),
            }
            install = 'read() { limit=max; }; nproc() { echo 32; }; source "$0"'
            subprocess.run(["bash", "-c", install, str(installer)], env=env, check=True)
            exported = dict(
                line.split("=", 1) for line in github_env.read_text().splitlines() if "=" in line
            )
            self.assertEqual(exported.get("CLADEFS_BAZEL_JOBS"), "2")
            # Both with GITHUB_ENV applied AND with ~/.bazelrc alone, 18 targets on a 32-vCPU VM
            # scale to 2 jobs (400s/harness) and stay within the 330m timeout.
            for fuzz_env in (
                {"HOME": str(home), "CLADEFS_BAZELRC_PATHS": str(home / ".bazelrc"), **exported},
                {"HOME": str(home), "CLADEFS_BAZELRC_PATHS": str(home / ".bazelrc")},
            ):
                out = io.StringIO()
                with redirect_stdout(out):
                    self.assertEqual(
                        SCALE.main(
                            ["fuzz", str(hotbed["secs"]), str(hotbed["budget"]), "18", "32", "--config", "fuzz"],
                            fuzz_env,
                        ),
                        0,
                    )
                secs, test_timeout, jobs = (int(x) for x in out.getvalue().split())
                self.assertEqual(jobs, 2)
                self.assertEqual(secs, 400)
                waves = -(-18 // jobs)
                worst_case = SCALE.FUZZ_BUILD_SECS + (waves - 1) * secs * SCALE.MOST_HARNESSES + test_timeout
                self.assertLessEqual(worst_case, hotbed["timeout"] * 60)

            # A stricter workspace `build:fuzz --jobs=1` still wins after the installer appends
            # `build --jobs=2` to ~/.bazelrc and exports CLADEFS_BAZEL_JOBS=2.
            ws_rc = root / "workspace.bazelrc"
            ws_rc.write_text("build:fuzz --jobs=1\n")
            out = io.StringIO()
            with redirect_stdout(out):
                self.assertEqual(
                    SCALE.main(
                        ["fuzz", str(hotbed["secs"]), str(hotbed["budget"]), "18", "32", "--config", "fuzz"],
                        {
                            "HOME": str(home),
                            "CLADEFS_BAZELRC_PATHS": os.pathsep.join([str(ws_rc), str(home / ".bazelrc")]),
                            **exported,
                        },
                    ),
                    0,
                )
            self.assertEqual(out.getvalue(), f"200 {200 * 4 + SCALE.FUZZ_SLACK_SECS} 1\n")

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
            self.assertIn("| proptest | 16,384 cases a test, from seed 20261215200000 |",
                          summary.read_text())


if __name__ == "__main__":
    unittest.main()
