# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Exercise libtest discovery, topology, artifacts and verdicts over the Hotbed bridge."""

import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

from test_falsim_hotbed import TOOLS_FALSIM, _MockHotbedBridge

BINARY = Path(sys.argv.pop(1)).resolve()


class NativeTest(unittest.TestCase):
    def test_native_cases(self):
        listing = subprocess.check_output([BINARY, "--list"], text=True)
        cases = re.findall(r"^(\w+): test$", listing, re.M)
        launcher = (TOOLS_FALSIM / "run_kvm_explore.sh").read_text()
        scheduled = re.findall(r'^(?:CORE|EXTRA)_SUITES="([^"]+)"', launcher, re.M)
        self.assertCountEqual(cases, " ".join(scheduled).split())
        self.assertEqual(len(cases), 32)
        with tempfile.TemporaryDirectory() as tmp, _MockHotbedBridge() as bridge:
            root = "cladefs-snap://fsnap-test"
            other = "cladefs-snap://fsnap-previous"
            env = dict(os.environ, FALSIM_BACKEND="hotbed", HOTBED_FALSIM_URL=bridge.url,
                       FALSIM_ROOTFS=root, FALSIM_HOST_B_ROOTFS=other, FALSIM_ARTIFACTS=tmp,
                       FALSIM_HOTBED_SHARDS="2", EXPLORE_JOBS="3", EXPLORE_BRANCHES="7")
            probes = ["fdisk_commit", "vm_crash_seed_drawn", "vm_crash_steps_checked",
                      "online_sweep_started_v14", "online_sweep_ratcheted", "online_sweep_pass_ok",
                      "online_sweep_final_done", "online_sweep_post_verified", "host_lease_pong_sent",
                      "sweep_online_done", "peer_set_peers", "k8s_host_added", "k8s_cell_migrated",
                      "k8s_ephemeral_migrated", "k8s_host_removed", "k8s_host_drained",
                      "k8s_host_decommissioned"]
            bridge.explore_artifacts = {"report.html": b"html", "repro.json": b'{"seed":1}'}
            report = bridge.explore_report = dict(mode="guided", verdict="passed", passed=1,
                                                   total_branches=1, failed=0, probes=probes, buggify_sites=4)

            def invoke(case):
                return subprocess.run([BINARY, "--exact", "--nocapture", case],
                                      env=env, text=True, capture_output=True, timeout=15)

            for case in cases:
                marker = f"__falsim_test/falsim-test/exploration::{case}/completed"
                report["outcomes"] = [{"max_probes": {marker: 1}}]
                result = invoke(case)
                self.assertEqual(result.returncode, 0, result.stderr)
                req = bridge.explore_calls[-1]
                self.assertEqual(req["shards"], 2)
                opts = req["options"]
                self.assertEqual((opts["jobs"], opts["branches"], opts["sample_ms"]), (3, 7, 50))
                self.assertTrue(opts["disk_faults"]["arm_after_mount"])
                self.assertEqual(opts["warm_until_signal"],
                                 "setup_complete" if case.startswith("vm_") else "falsim-rust-checkpoint")
                nodes = {n["name"]: n for n in req["spec"]["nodes"]}
                driver, = [n for n in nodes.values() if n["role"] == "driver"]
                self.assertEqual(driver["command"][:3], ["/bin/cladefs-falsim-test", "--exact", case])
                self.assertEqual(driver["root"], root)
                if case == "vm_crash":
                    self.assertTrue(driver["nested_kvm"])
                    self.assertEqual(len(nodes), 1)
                else:
                    self.assertEqual(nodes["host-b"]["root"], other)
                    self.assertEqual(nodes["host-a"]["root"], root)
                    self.assertEqual(nodes["host-a"]["mem_mib"], 768 if case == "vm_handover" else 384)
                    self.assertEqual("bucket-b" in nodes, case == "two_bucket_outage")
                    self.assertEqual("host-c" in nodes, case == "k8s_rolling_churn")
                attempt, = (Path(tmp) / case).iterdir()
                self.assertEqual(json.loads((attempt / "repro.json").read_text()), {"seed": 1})
                self.assertEqual((attempt / "report.html").read_bytes(), b"html")
            self.assertEqual(len(bridge.explore_calls), len(cases))
            report["outcomes"] = [{}]
            self.assertNotEqual(invoke("mixed").returncode, 0)
            report["outcomes"] = [{"max_probes": {"__falsim_test/falsim-test/exploration::mixed/completed": 1}}]
            report["buggify_sites"] = 0
            self.assertIn("no BUGGIFY", invoke("mixed").stderr)
            bridge.explore_error = {"type": "error", "message": "worker lost"}
            self.assertIn("worker lost", invoke("mixed").stderr)


if __name__ == "__main__":
    unittest.main()
