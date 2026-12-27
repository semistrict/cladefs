# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""scripts/intel-checks.py rents a node that costs money by the hour: however a run ends, it is
deleted, and a pass is only ever every part's. And scripts/test-cpu.sh passes on no other vendor's
CPU than the one named. hotbed is a fake here, which keeps what it was asked."""

import json
import os
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import time
import unittest
from pathlib import Path

from script import SCRIPTS

# A fake hotbed. A run of `test-cpu.sh build` is the part "build" to it. Its node is FAKE_STATE as cloud
# ls has it, each run exits as FAKE_RUNS says of its part (0 unless named; "hang" waits, through a
# SIGTERM with FAKE_DEAF), and the node goes when asked to unless FAKE_STAYS; FAKE_DESTROY_FAILS refuses
# the asking. FAKE_SLOW names a command that takes a second.
HOTBED = r'''#!/usr/bin/env python3
import json, os, signal, sys, time
args = sys.argv[1:]
with open(os.environ["FAKE_LOG"], "a") as log:
    log.write(json.dumps({"args": args, "session": os.environ.get("HOTBED_SESSION")}) + "\n")
node = {"hostname": "aws-1", "state": os.environ.get("FAKE_STATE", "CLOUD_NODE_STATE_READY"),
        "detail": "", "hourlyUsd": 1.33}
if args[0] == "run":
    outcome = json.loads(os.environ.get("FAKE_RUNS", "{}")).get("build" if "build" in args else args[-1], 0)
    if os.environ.get("FAKE_DEAF"):
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
    if outcome == "hang":
        for _ in range(600):
            if '"destroy"' in open(os.environ["FAKE_LOG"]).read():
                sys.exit(1)
            time.sleep(0.05)
    sys.exit(outcome)
asked = open(os.environ["FAKE_LOG"]).read()
if args[:2] == ["cloud", "create"]:
    # As Go's signal.Notify, which hotbed uses, does.
    signal.pthread_sigmask(signal.SIG_UNBLOCK, [signal.SIGINT])
    time.sleep(float(os.environ.get("FAKE_ORDER_SECS", 0)))
    if os.environ.get("FAKE_UNCONFIRMED"):
        print(json.dumps({"ok": False, "error": {"message": "AWS did not answer", "suggestion": "aws-1 may exist"}}))
        sys.exit(1)
if " ".join(args[:2]) == os.environ.get("FAKE_SLOW"):
    time.sleep(1)
    with open(os.environ["FAKE_LOG"], "a") as log:
        log.write("done: " + " ".join(args[:2]) + "\n")
if args[:2] == ["workspace", "snapshot-rm"] and os.environ.get("FAKE_SNAPSHOT_STAYS"):
    print(json.dumps({"ok": False, "error": {"message": "the snapshot stays"}}))
    sys.exit(1)
if args[:2] == ["cloud", "destroy"] and os.environ.get("FAKE_DESTROY_FAILS"):
    print(json.dumps({"ok": False, "error": {"message": "the provider said no"}}))
    sys.exit(1)
if '"destroy"' in asked and args[:2] == ["cloud", "ls"]:
    if os.environ.get("FAKE_STAYS"):
        node.update(state="CLOUD_NODE_STATE_DESTROYING", detail="AWS refused: asking again")
    else:
        node["state"] = "CLOUD_NODE_STATE_DESTROYED"
if args[:2] == ["workspace", "download"]:
    os.makedirs(args[args.index("-o") + 1], exist_ok=True)
data = {"workspace snapshot": {"id": "snap-1"}, "cloud create": node,
        "cloud ls": {"nodes": [node]}, "session start": {"id": f"s-{os.getpid()}"}}
print(json.dumps({"ok": True, "data": data.get(" ".join(args[:2]), {})}))
'''


class IntelChecks(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(self.enterContext(tempfile.TemporaryDirectory()))
        (self.tmp / "hotbed").write_text(HOTBED)
        (self.tmp / "hotbed").chmod(0o755)
        self.log = self.tmp / "asked"
        self.log.touch()

    def command(self, *args):
        return [sys.executable, str(SCRIPTS / "intel-checks.py"), "--output", str(self.tmp / "out"), *args]

    def environment(self, **fake):
        return {**os.environ, "PATH": f"{self.tmp}:{os.environ['PATH']}", "FAKE_LOG": str(self.log),
                "HOTBED_SESSION": "the-callers", "INTEL_CHECKS_POLL_SECS": "0.05",
                "INTEL_CHECKS_GONE_SECS": "0.5", **fake}

    def run_it(self, *args, **fake):
        return subprocess.run(self.command(*args), env=self.environment(**fake), text=True,
                              capture_output=True, timeout=60)

    def asked(self, *start):
        lines = [json.loads(line) for line in self.log.read_text().splitlines() if line.startswith("{")]
        return [line for line in lines if line["args"][:len(start)] == list(start)]

    def runs(self):
        """The parts' runs, without the build's."""
        return [run for run in self.asked("run") if "build" not in run["args"]]

    def assert_deleted(self):
        self.assertEqual([line["args"][2] for line in self.asked("workspace", "snapshot-rm")], ["snap-1"])
        deleted = self.asked("cloud", "destroy")
        self.assertEqual([line["args"][2] for line in deleted], ["aws-1"])

    def test_every_part_runs_on_the_rented_node_in_a_session_of_its_own(self):
        ran = self.run_it()
        self.assertEqual(ran.returncode, 0, ran.stderr)
        runs = self.runs()
        self.assertEqual({run["args"][-1] for run in runs},
                         {"unit", "firecracker", "guest:1/4", "guest:2/4", "guest:3/4", "guest:4/4"})
        for run in runs:
            self.assertEqual(run["args"][run["args"].index("--node") + 1], "aws-1")
            self.assertEqual(run["args"][run["args"].index("--from-snapshot") + 1], "snap-1")
        sessions = [run["session"] for run in runs]
        self.assertEqual(len(set(sessions)), len(runs))
        [building] = [run for run in self.asked("run") if "build" in run["args"]]
        self.assertEqual(building["args"][-4:], ["build", "unit", "firecracker", "guest"])
        self.assertEqual(sorted(end["session"] for end in self.asked("session", "end")),
                         sorted([building["session"], *sessions]))
        self.assert_deleted()

    def test_what_does_not_build_rents_nothing(self):
        ran = self.run_it(FAKE_RUNS='{"build": 1}')
        self.assertEqual(ran.returncode, 2)
        self.assertIn("build.log", ran.stderr)
        self.assertEqual(self.asked("cloud"), [])
        self.assertEqual(self.runs(), [])

    def test_a_part_ends_in_time_for_its_logs_to_come_back(self):
        self.assertEqual(self.run_it("unit", "--max-minutes", "30").returncode, 0)
        [run] = self.runs()
        [until] = [arg.partition("=")[2] for arg in run["args"] if arg.startswith("CLADEFS_CPU_UNTIL=")]
        self.assertTrue(19 * 60 < int(until) - time.time() <= 20 * 60, until)
        self.assertEqual(run["args"][run["args"].index("--hard-limit") + 1], "0")

    def test_a_failed_part_fails_the_run_and_the_node_goes(self):
        ran = self.run_it(FAKE_RUNS=json.dumps({"guest:2/4": 1}))
        self.assertEqual(ran.returncode, 1, ran.stderr)
        self.assertIn("guest:2/4: failed (1)", ran.stdout)
        self.assertEqual(len(self.runs()), 6)
        self.assert_deleted()

    def test_a_node_that_never_came_up_is_deleted(self):
        ran = self.run_it(FAKE_STATE="CLOUD_NODE_STATE_FAILED")
        self.assertEqual(ran.returncode, 2)
        self.assertEqual(self.runs(), [])
        self.assert_deleted()

    def ended_after(self, *asked, ending=signal.SIGTERM, status=143, options=(), **fake):
        """Ends a run, by `ending` to its whole process group as a terminal's Ctrl-C is, once it has
        asked hotbed for `asked`; what it says on stderr."""
        with subprocess.Popen(self.command("unit", *options), env=self.environment(**fake), text=True,
                              stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
                              start_new_session=True) as running:
            deadline = time.monotonic() + 20
            while not (self.runs() if asked == ("run",) else self.asked(*asked)) and time.monotonic() < deadline:
                time.sleep(0.02)
            os.killpg(running.pid, ending)
            _, said = running.communicate(timeout=20)
            self.assertEqual(running.returncode, status, said)
            return said

    def test_terminated_it_deletes_the_node_without_waiting_for_its_runs(self):
        self.ended_after("run", FAKE_RUNS='{"unit": "hang"}')
        self.assert_deleted()

    def test_terminated_on_a_node_that_stays_it_ends_its_runs(self):
        self.ended_after("run", options=("--node", "mine"), FAKE_RUNS='{"unit": "hang"}', FAKE_DEAF="1")
        self.assertEqual(self.asked("cloud"), [])
        self.assertEqual(len(self.asked("session", "end")), 2)
        self.assertEqual(len(self.asked("workspace", "snapshot-rm")), 1)

    def test_terminated_as_it_orders_it_deletes_what_it_ordered(self):
        self.ended_after("cloud", "create", FAKE_ORDER_SECS="1")
        self.assertEqual(self.runs(), [])
        self.assert_deleted()

    def test_interrupted_as_it_orders_it_deletes_what_it_ordered(self):
        self.ended_after("cloud", "create", ending=signal.SIGINT, status=-signal.SIGINT, FAKE_ORDER_SECS="1")
        self.assert_deleted()

    def test_terminated_as_an_order_goes_unconfirmed_it_still_names_the_node(self):
        said = self.ended_after("cloud", "create", status=2, FAKE_ORDER_SECS="1", FAKE_UNCONFIRMED="1")
        self.assertIn("aws-1 may exist", said)

    def test_terminated_as_a_session_starts_it_ends_it(self):
        self.ended_after("session", "start", FAKE_SLOW="session start")
        self.assertEqual(self.runs(), [])
        self.assertEqual(len(self.asked("session", "end")), 1)

    def test_interrupted_as_it_cleans_up_it_cleans_up_all(self):
        for step in (("cloud", "destroy"), ("workspace", "snapshot-rm")):
            with self.subTest(step=step):
                self.log.write_text("")
                # Everything passed, and the interrupt comes too late to stop anything.
                self.ended_after(*step, ending=signal.SIGINT, status=0, FAKE_SLOW=" ".join(step))
                self.assert_deleted()
                self.assertEqual(self.log.read_text().count("done: " + " ".join(step)), 1)

    def test_a_snapshot_that_stays_does_not_hide_a_node_that_does(self):
        ran = self.run_it("unit", FAKE_STAYS="1", FAKE_SNAPSHOT_STAYS="1")
        self.assertEqual(ran.returncode, 2)
        self.assertIn("hotbed cloud destroy aws-1", ran.stderr)
        self.assertIn("the snapshot stays", ran.stderr)

    def test_with_no_one_reading_what_it_says_it_deletes_the_node(self):
        with subprocess.Popen(self.command("unit"), env=self.environment(FAKE_SLOW="cloud create"), text=True,
                              stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as running:
            self.assertIn("built", running.stdout.readline())
            running.stdout.close()
            self.assertNotEqual(running.wait(timeout=20), 0)
        self.assert_deleted()

    def test_an_order_aws_did_not_confirm_names_the_node(self):
        ran = self.run_it("unit", FAKE_UNCONFIRMED="1")
        self.assertEqual(ran.returncode, 2)
        self.assertIn("aws-1 may exist", ran.stderr)

    def test_a_node_that_could_not_be_deleted_is_named(self):
        ran = self.run_it("unit", FAKE_DESTROY_FAILS="1", FAKE_STAYS="1")
        self.assertEqual(ran.returncode, 2)
        self.assertIn("hotbed cloud destroy aws-1", ran.stderr)

    def test_a_node_that_stays_is_named_not_said_to_be_deleted(self):
        ran = self.run_it("unit", FAKE_STAYS="1")
        self.assertEqual(ran.returncode, 2)
        self.assertNotIn("deleted aws-1", ran.stdout)
        self.assertIn("hotbed cloud destroy aws-1 (AWS refused", ran.stderr)

    def test_a_relative_output_is_the_callers(self):
        ran = subprocess.run([sys.executable, str(SCRIPTS / "intel-checks.py"), "--output", "out", "unit"],
                             cwd=self.tmp, env=self.environment(), capture_output=True, text=True, timeout=60)
        self.assertEqual(ran.returncode, 0, ran.stderr)
        self.assertEqual({path.name for path in (self.tmp / "out").iterdir()},
                         {"build.log", "unit", "unit.log"})

    def test_a_node_given_is_neither_rented_nor_deleted(self):
        self.assertEqual(self.run_it("--node", "mine", "unit").returncode, 0)
        self.assertEqual(self.asked("cloud"), [])


# Stands for scripts/test.sh: says whether it was to build only, and takes FAKE_SECS.
TEST_SH = """#!/bin/sh
echo "build only: $CLADEFS_TEST_BUILD_ONLY"
sleep "${FAKE_SECS:-0}"
"""


class TestCpu(unittest.TestCase):
    def run_unit(self, mode, **environment):
        """test-cpu.sh MODE unit on an Intel CPU, over TEST_SH; and the unit part's log it left."""
        with tempfile.TemporaryDirectory() as tmp:
            scripts = Path(tmp) / "scripts"
            scripts.mkdir()
            for name, text in (("test-cpu.sh", (SCRIPTS / "test-cpu.sh").read_text()), ("test.sh", TEST_SH),
                               ("sudo", '#!/bin/sh\nshift\nexec "$@"\n'),
                               # Board 20333: isolate from hotbed's bazel wrapper, which makes
                               # bazel_cpus() source .hotbed/build-resources.sh absent from tmp.
                               ("bazel", '#!/bin/sh\nexit 0\n')):
                (scripts / name).write_text(text)
                (scripts / name).chmod(0o755)
            (Path(tmp) / "cpuinfo").write_text("vendor_id\t: GenuineIntel\n")
            ran = subprocess.run([str(scripts / "test-cpu.sh"), mode, "unit"], text=True, capture_output=True,
                                 env={**os.environ, "PATH": f"{scripts}:{os.environ['PATH']}",
                                      "CLADEFS_CPUINFO": f"{tmp}/cpuinfo", "CLADEFS_CPU_RESULTS": f"{tmp}/results",
                                      **environment})
            with tarfile.open(f"{tmp}/results/logs.tar.gz") as logs:
                # A Mac's tar adds a ._ file beside each.
                [name] = [name for name in logs.getnames() if name in ("./unit.log", "./build-unit.log")]
                return ran, logs.extractfile(name).read().decode()

    def test_only_build_builds_only(self):
        for mode, expected in (("intel", "0"), ("build", "1")):
            with self.subTest(mode=mode):
                ran, log = self.run_unit(mode, CLADEFS_TEST_BUILD_ONLY="1")
                self.assertEqual(ran.returncode, 0, ran.stderr)
                self.assertEqual(log, f"build only: {expected}\n")

    @unittest.skipUnless(shutil.which("timeout"), "coreutils' timeout isn't here")
    def test_out_of_time_it_fails_and_keeps_its_logs(self):
        ran, log = self.run_unit("intel", FAKE_SECS="30", CLADEFS_CPU_UNTIL=str(int(time.time()) + 3))
        self.assertNotEqual(ran.returncode, 0)
        self.assertNotIn("passed", ran.stdout)
        self.assertEqual(log, "build only: 0\n")

    def run_it(self, vendor, *args):
        with tempfile.TemporaryDirectory() as tmp:
            cpuinfo = Path(tmp) / "cpuinfo"
            cpuinfo.write_text(f"processor\t: 0\n{vendor}model name\t: A CPU\n")
            return subprocess.run([str(SCRIPTS / "test-cpu.sh"), *args], text=True, capture_output=True,
                                  env={**os.environ, "CLADEFS_CPUINFO": str(cpuinfo),
                                       "CLADEFS_CPU_RESULTS": f"{tmp}/results"})

    def test_another_vendors_cpu_is_refused_before_anything_runs(self):
        for vendor in ("vendor_id\t: AuthenticAMD\n", ""):
            with self.subTest(vendor=vendor):
                ran = self.run_it(vendor, "intel")
                self.assertEqual((ran.returncode, ran.stdout), (2, ""))
                self.assertIn("not GenuineIntel", ran.stderr)

    def test_an_unknown_part_is_refused(self):
        for part in ("guests", "guest:0/4", "guest:1"):
            with self.subTest(part=part):
                self.assertEqual(self.run_it("vendor_id\t: GenuineIntel\n", "intel", part).returncode, 2)


if __name__ == "__main__":
    unittest.main()
