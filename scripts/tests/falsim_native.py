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
        self.assertEqual(len(cases), 35)
        with tempfile.TemporaryDirectory() as tmp, _MockHotbedBridge() as bridge:
            root = "cladefs-snap://fsnap-test"
            other = "cladefs-snap://fsnap-previous"
            runtime = Path(tmp) / "runtime"
            runtime.mkdir()
            tool = runtime / "tool"
            tool.write_bytes(b"one")
            tool.chmod(0o755)
            env = dict(os.environ, FALSIM_BACKEND="hotbed", HOTBED_FALSIM_URL=bridge.url,
                       FALSIM_HOME=tmp, FALSIM_RUNTIME_DIR=str(runtime),
                       FALSIM_ROOTFS=root, FALSIM_HOST_B_ROOTFS=other, FALSIM_ARTIFACTS=tmp,
                       FALSIM_HOTBED_SHARDS="2", EXPLORE_JOBS="3", EXPLORE_BRANCHES="7")
            probes = ["fdisk_commit", "vm_crash_seed_drawn", "vm_crash_steps_checked",
                      "online_sweep_started_v14", "online_sweep_ratcheted", "online_sweep_pass_ok",
                      "online_sweep_final_done", "online_sweep_post_verified", "host_lease_pong_sent",
                      "sweep_online_done", "peer_set_peers", "k8s_host_added", "k8s_cell_migrated",
                      "k8s_ephemeral_migrated", "k8s_host_removed", "k8s_host_drained",
                      "k8s_host_decommissioned", "vm_handover_verified",
                      "uffd_vq_commits", "uffd_vq_faults", "uffd_vq_reclaims",
                      "uffd_vq_drain_restarted",
                      "peer_wal.peer_attached", "peer_wal.ack_via_peer",
                      "peer_wal.handoff_under_lag", "peer_wal.failover_under_lag",
                      "peer_wal.recovery_staged", "peer_wal.recovery_with_own_extents",
                      "peer_wal.waited_for_room", "peer_wal.sent_after_waiting_for_room",
                      "peer_wal_own_extent_verified", "peer_wal_room_burst_verified",
                      "s3_express_put", "s3_express_directory_list", "s3_express_directory_put"]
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
                self.assertEqual(driver["command"][:3], ["/app/.falsim-test", "--exact", case])
                self.assertEqual(driver["root"], root)
                ref, = bridge.mounts.values()
                for node in nodes.values():
                    self.assertEqual(node["mounts"], [
                        dict(source=ref["root_ref"], target="/app", read_only=True)])
                self.assertEqual(len(bridge.uploads), 1)
                self.assertTrue(bridge.uploads[0][".falsim-test"] & 0o111)
                self.assertEqual(bridge.uploads[0]["tool"], 0o755)
                if case == "vm_crash":
                    self.assertTrue(driver["nested_kvm"])
                    self.assertEqual(len(nodes), 1)
                    ebpf = driver.get("ebpf", [])
                    self.assertEqual(len(ebpf), 1)
                    self.assertEqual(ebpf[0]["kind"], "rust_source")
                    self.assertEqual(ebpf[0]["name"], "cladefs_kernel_detectors")
                    self.assertEqual(ebpf[0]["track_procs"], ["cladefsd"])
                    self.assertIn("ext4_buffered_write_iter", ebpf[0]["source"])
                else:
                    self.assertEqual(nodes["host-b"]["root"], other)
                    self.assertEqual(nodes["host-a"]["root"], root)
                    self.assertEqual(nodes["host-a"]["mem_mib"], 768 if case == "vm_handover" else 384)
                    self.assertEqual("bucket-b" in nodes, case == "two_bucket_outage")
                    self.assertEqual("host-c" in nodes, case == "k8s_rolling_churn")
                    for ebpf_trigger in (
                        "ebpf_ext4_punch_hole",
                        "ebpf_kvm_tdp_map_during_mmu_inval",
                        "ebpf_uffd_during_kvm_pf",
                        "ebpf_uffd_wp_during_kvm_pf",
                        "ebpf_madv_dontneed_vs_uffd",
                    ):
                        self.assertIn(ebpf_trigger, opts["trigger_probes"])
                    for name, node in nodes.items():
                        if name.startswith("host-"):
                            host_ebpf = node.get("ebpf", [])
                            self.assertEqual(len(host_ebpf), 2, name)
                            self.assertEqual(
                                [e["kind"] for e in host_ebpf],
                                ["rust_source", "rust_source"],
                                name,
                            )
                            self.assertEqual(
                                [e["name"] for e in host_ebpf],
                                ["cladefs_kernel_detectors", "cladefs_direct_io_guard"],
                                name,
                            )
                            for entry in host_ebpf:
                                self.assertEqual(entry["track_procs"], ["cladefsd"], name)
                            self.assertIn(
                                "ebpf_cladefsd_ext4_buffered_write",
                                host_ebpf[1]["source"],
                                name,
                            )
                            self.assertIn(
                                "ebpf_cladefsd_ext4_buffered_read",
                                host_ebpf[1]["source"],
                                name,
                            )
                        else:
                            self.assertFalse(node.get("ebpf"), name)
                attempt, = (Path(tmp) / case).iterdir()
                self.assertEqual(json.loads((attempt / "repro.json").read_text()), {"seed": 1})
                self.assertEqual((attempt / "report.html").read_bytes(), b"html")
            self.assertEqual(len(bridge.explore_calls), len(cases))
            report["outcomes"] = [{"max_probes": {
                "__falsim_test/falsim-test/exploration::mixed/completed": 1}}]
            no_ebpf = subprocess.run(
                [BINARY, "--exact", "--nocapture", "mixed"],
                env=dict(env, EXPLORE_EBPF="0"),
                text=True,
                capture_output=True,
                timeout=15,
            )
            self.assertEqual(no_ebpf.returncode, 0, no_ebpf.stderr)
            for node in bridge.explore_calls[-1]["spec"]["nodes"]:
                self.assertFalse(node.get("ebpf"))
            tool.write_bytes(b"two")
            for case, missing in [("uffd_commit_vq", "uffd_vq_commits"),
                                  ("vm_handover", "vm_handover_verified"),
                                  ("mixed", "peer_wal.ack_via_peer"),
                                  ("s3_express", "s3_express_directory_put"),
                                  ("peer_wal_reachability", "peer_wal.recovery_with_own_extents"),
                                  ("peer_wal_reachability", "peer_wal.sent_after_waiting_for_room")]:
                probes.remove(missing)
                report["outcomes"] = [{"max_probes": {
                    f"__falsim_test/falsim-test/exploration::{case}/completed": 1}}]
                self.assertIn(f"missing required probe {missing}", invoke(case).stderr)
                probes.append(missing)
            self.assertEqual(len(bridge.uploads), 2)
            driver = bridge.explore_calls[-1]["spec"]["nodes"][-1]
            self.assertEqual(driver["root"], root)
            self.assertNotEqual(driver["mounts"][0]["source"], ref["root_ref"])
            report["outcomes"] = [{}]
            self.assertNotEqual(invoke("mixed").returncode, 0)
            report["outcomes"] = [{"max_probes": {"__falsim_test/falsim-test/exploration::mixed/completed": 1}}]
            report["buggify_sites"] = 0
            self.assertIn("no BUGGIFY", invoke("mixed").stderr)
            # A slow branch may exhaust virtual time, but a simultaneous
            # assertion, or a search with no completed test, must fail.
            key = "__falsim_test/falsim-test/exploration::mixed/completed"
            deadline = dict(stop="max_virtual_time", passed=False, budget_cutoff=False,
                            max_probes={key: 0},
                            failure_reasons=["cluster reached max_virtual_ms before driver completed"])
            report.update(verdict="failed", total_branches=2, failed=1, errors=0,
                          buggify_sites=4, outcomes=[
                              dict(max_probes={key: 1}, passed=True, failure_reasons=[]), deadline])
            result = invoke("mixed")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("inconclusive=1", result.stderr)
            deadline["failure_reasons"].append("node driver failed")
            self.assertNotEqual(invoke("mixed").returncode, 0)
            deadline["failure_reasons"].pop()
            report.update(passed=0, failed=2, outcomes=[deadline, deadline])
            self.assertNotEqual(invoke("mixed").returncode, 0)
            bridge.explore_error = {"type": "error", "message": "worker lost"}
            self.assertIn("worker lost", invoke("mixed").stderr)


if __name__ == "__main__":
    unittest.main()
