# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""scripts/intel-checks.py rents a node that costs money by the hour: however a run ends, it is
deleted, and a pass is only ever every part's. And scripts/test-cpu.sh passes on no other vendor's
CPU than the one named. hotbed is a fake here, which keeps what it was asked."""

import json
import os
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

from script import SCRIPTS

# A fake hotbed: its node is `state` as cloud ls has it, each run exits as RUNS says of its part
# (0 unless named; "hang" waits), and cloud destroy fails if DESTROY_FAILS.
HOTBED = r'''#!/usr/bin/env python3
import json, os, sys, time
args = sys.argv[1:]
with open(os.environ["FAKE_LOG"], "a") as log:
    log.write(json.dumps({"args": args, "session": os.environ.get("HOTBED_SESSION")}) + "\n")
node = {"hostname": "aws-1", "state": os.environ.get("FAKE_STATE", "CLOUD_NODE_STATE_READY"),
        "detail": "", "hourlyUsd": 1.33}
if args[0] == "run":
    outcome = json.loads(os.environ.get("FAKE_RUNS", "{}")).get(args[-1], 0)
    if outcome == "hang":
        for _ in range(600):
            if '"destroy"' in open(os.environ["FAKE_LOG"]).read():
                sys.exit(1)
            time.sleep(0.05)
    sys.exit(outcome)
data = {"cloud create": node, "cloud ls": {"nodes": [node]}, "session start": {"id": f"s-{os.getpid()}"}}
if args[:2] == ["cloud", "destroy"] and os.environ.get("FAKE_DESTROY_FAILS"):
    print(json.dumps({"ok": False, "error": {"message": "the provider said no"}}))
    sys.exit(1)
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
                "HOTBED_SESSION": "the-callers", **fake}

    def run_it(self, *args, **fake):
        return subprocess.run(self.command(*args), env=self.environment(**fake), text=True,
                              capture_output=True, timeout=60)

    def asked(self, *start):
        lines = [json.loads(line) for line in self.log.read_text().splitlines()]
        return [line for line in lines if line["args"][:len(start)] == list(start)]

    def assert_deleted(self):
        deleted = self.asked("cloud", "destroy")
        self.assertEqual([line["args"][2] for line in deleted], ["aws-1"])

    def test_every_part_runs_on_the_rented_node_in_a_session_of_its_own(self):
        ran = self.run_it()
        self.assertEqual(ran.returncode, 0, ran.stderr)
        runs = self.asked("run")
        self.assertEqual({run["args"][-1] for run in runs},
                         {"unit", "firecracker", "guest:1/4", "guest:2/4", "guest:3/4", "guest:4/4"})
        for run in runs:
            self.assertEqual(run["args"][run["args"].index("--node") + 1], "aws-1")
        sessions = [run["session"] for run in runs]
        self.assertEqual(len(set(sessions)), len(runs))
        self.assertEqual(sorted(end["session"] for end in self.asked("session", "end")), sorted(sessions))
        self.assert_deleted()

    def test_a_failed_part_fails_the_run_and_the_node_goes(self):
        ran = self.run_it(FAKE_RUNS=json.dumps({"guest:2/4": 1}))
        self.assertEqual(ran.returncode, 1, ran.stderr)
        self.assertIn("guest:2/4: failed (1)", ran.stdout)
        self.assertEqual(len(self.asked("run")), 6)
        self.assert_deleted()

    def test_a_node_that_never_came_up_is_deleted(self):
        ran = self.run_it(FAKE_STATE="CLOUD_NODE_STATE_FAILED")
        self.assertEqual(ran.returncode, 2)
        self.assertEqual(self.asked("run"), [])
        self.assert_deleted()

    def test_terminated_it_deletes_the_node_without_waiting_for_its_runs(self):
        with subprocess.Popen(self.command("unit"), env=self.environment(FAKE_RUNS='{"unit": "hang"}'),
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as running:
            deadline = time.monotonic() + 20
            while not self.asked("run") and time.monotonic() < deadline:
                time.sleep(0.05)
            running.send_signal(signal.SIGTERM)
            self.assertEqual(running.wait(timeout=20), 143)
        self.assert_deleted()

    def test_a_node_that_could_not_be_deleted_is_named(self):
        ran = self.run_it("unit", FAKE_DESTROY_FAILS="1")
        self.assertEqual(ran.returncode, 2)
        self.assertIn("hotbed cloud destroy aws-1", ran.stderr)

    def test_a_node_given_is_neither_rented_nor_deleted(self):
        self.assertEqual(self.run_it("--node", "mine", "unit").returncode, 0)
        self.assertEqual(self.asked("cloud"), [])


class TestCpu(unittest.TestCase):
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
