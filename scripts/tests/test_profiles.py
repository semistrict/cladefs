# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for scripts/profiles.py and live validation of the repo's profiles/ store."""

import copy
import importlib.util
import json
import tempfile
import unittest
from pathlib import Path

from script import SCRIPTS

ROOT = SCRIPTS.parent

spec = importlib.util.spec_from_file_location("profiles_mod", SCRIPTS / "profiles.py")
profiles = importlib.util.module_from_spec(spec)
spec.loader.exec_module(profiles)


def sample_record(run_id="2026-12-08-sample", baseline_id=None, p50=100.0, ops=10000.0):
    return {
        "schema_version": profiles.CURRENT_SCHEMA_VERSION,
        "id": run_id,
        "recorded_at": "2026-12-08T20:00:00Z",
        "kind": "benchmark",
        "title": "Sample benchmark run",
        "tags": ["wal", "fsync"],
        "source": {
            "commit": "ea30c6d4e31234567890",
            "branch": "main",
            "dirty": False,
            "pr": 28,
            "board_task": 16921,
            "baseline_id": baseline_id,
        },
        "environment": {
            "host": "vultr-cdg-c174",
            "arch": "amd64",
            "os": "linux",
            "kernel": "6.18.62+",
            "cpu_model": "AMD EPYC",
            "cpus": 32,
            "filesystem": "xfs (/dev/vext0)",
            "isolated_bench": False,
            "build_config": "bazel --config=release",
        },
        "command": "bazel-out/k8-opt/bin/crates/cladefs_examples/wal-bench",
        "cases": [
            {
                "suite": "wal-bench",
                "name": "single-cell-4k",
                "parameters": {"extent_bytes": 4096, "ops": 500},
                "metrics": [
                    {
                        "name": "latency_p50",
                        "value": p50,
                        "unit": "us",
                        "direction": "lower_is_better",
                    },
                    {
                        "name": "throughput",
                        "value": ops,
                        "unit": "ops/s",
                        "direction": "higher_is_better",
                    },
                ],
                "breakdown": [
                    {"phase": "local_commit", "mean_us": 5.0, "share_pct": 5.0},
                    {"phase": "wal_sync", "mean_us": 95.0, "share_pct": 95.0},
                ],
            }
        ],
        "notes": "Synthetic sample.",
    }


class ProfilesTest(unittest.TestCase):
    def test_repo_profiles_store_is_valid(self):
        errors, _ = profiles.validate_store(ROOT / "profiles")
        self.assertEqual(errors, [], f"Repo profiles/ store has validation errors: {errors}")

    def test_validate_rejects_old_schema_version_and_unknown_fields(self):
        rec = sample_record()
        self.assertEqual(profiles.validate_record(rec, expected_id=rec["id"]), [])

        stale = copy.deepcopy(rec)
        stale["schema_version"] = profiles.CURRENT_SCHEMA_VERSION - 1
        errs = profiles.validate_record(stale, expected_id=stale["id"])
        self.assertTrue(any("schema_version" in e for e in errs), errs)

        extra = copy.deepcopy(rec)
        extra["unexpected_top_field"] = 123
        errs = profiles.validate_record(extra, expected_id=extra["id"])
        self.assertTrue(any("unknown field" in e for e in errs), errs)

        bad_unit = copy.deepcopy(rec)
        bad_unit["cases"][0]["metrics"][0]["unit"] = "furlongs"
        errs = profiles.validate_record(bad_unit, expected_id=bad_unit["id"])
        self.assertTrue(any("unit" in e for e in errs), errs)

        mismatch = profiles.validate_record(rec, expected_id="different-filename")
        self.assertTrue(any("filename stem" in e for e in mismatch), mismatch)

    def test_validate_store_checks_baseline_links_and_schema_const(self):
        with tempfile.TemporaryDirectory() as tmp:
            pdir = Path(tmp)
            (pdir / "runs").mkdir()
            schema = json.loads((ROOT / "profiles" / "schema.json").read_text(encoding="utf-8"))
            (pdir / "schema.json").write_text(json.dumps(schema), encoding="utf-8")

            base = sample_record("base-run")
            cand = sample_record("cand-run", baseline_id="missing-run")
            (pdir / "runs" / "base-run.json").write_text(json.dumps(base), encoding="utf-8")
            (pdir / "runs" / "cand-run.json").write_text(json.dumps(cand), encoding="utf-8")

            errs, _ = profiles.validate_store(pdir)
            self.assertTrue(any("missing-run" in e for e in errs), errs)

            cand["source"]["baseline_id"] = "base-run"
            (pdir / "runs" / "cand-run.json").write_text(json.dumps(cand), encoding="utf-8")
            errs, recs = profiles.validate_store(pdir)
            self.assertEqual(errs, [])
            self.assertEqual(sorted(recs.keys()), ["base-run", "cand-run"])

    def test_samples_are_finite_and_hold_their_value(self):
        rec = sample_record()
        metric = rec["cases"][0]["metrics"][0]
        metric["samples"] = [90.0, 100.0, 130.0]
        self.assertEqual(profiles.validate_record(rec, expected_id=rec["id"]), [])
        for samples, value, says in (
            ([], 100.0, "samples"),
            ([100.0, float("nan")], 100.0, "samples"),
            ([100.0, True], 100.0, "samples"),
            ("100", 100.0, "samples"),
            ([90.0, 99.0], 100.0, "outside its samples"),
        ):
            bad = copy.deepcopy(rec)
            bad["cases"][0]["metrics"][0].update(samples=samples, value=value)
            errs = profiles.validate_record(bad, expected_id=bad["id"])
            self.assertTrue(any(says in e for e in errs), (samples, errs))

    def test_compare_shows_each_sides_spread(self):
        left = sample_record("base", p50=100.0)
        right = sample_record("cand", p50=100.0)
        left["cases"][0]["metrics"][0]["samples"] = [95.0, 100.0, 105.0]
        rows = {r["metric"]: r for r in profiles.compare_runs(left, right)["rows"]}
        self.assertAlmostEqual(rows["latency_p50"]["left_spread_pct"], 10.0)
        self.assertIsNone(rows["latency_p50"]["right_spread_pct"])
        self.assertIsNone(rows["throughput"]["left_spread_pct"])
        md = profiles.format_comparison_md(profiles.compare_runs(left, right))
        self.assertIn("Spread (base / cand)", md)
        self.assertIn("10.0% / –", md)

    def test_compare_computes_direction_aware_speedup_and_env_warnings(self):
        left = sample_record("base", p50=100.0, ops=10000.0)
        right = sample_record("opt", p50=50.0, ops=20000.0)
        right["environment"]["host"] = "other-host"

        cmp = profiles.compare_runs(left, right)
        self.assertTrue(any("environment.host" in w for w in cmp["warnings"]), cmp["warnings"])
        self.assertTrue(any("isolated_bench=false" in w for w in cmp["warnings"]), cmp["warnings"])
        by_metric = {r["metric"]: r for r in cmp["rows"]}
        self.assertAlmostEqual(by_metric["latency_p50"]["speedup"], 2.0)
        self.assertAlmostEqual(by_metric["latency_p50"]["delta_pct"], -50.0)
        self.assertAlmostEqual(by_metric["throughput"]["speedup"], 2.0)
        self.assertAlmostEqual(by_metric["throughput"]["delta_pct"], 100.0)

    def test_host_load_and_steal_warnings(self):
        left = sample_record("base", p50=100.0)
        right = sample_record("cand", p50=95.0)
        left["environment"]["isolated_bench"] = True
        right["environment"]["isolated_bench"] = True
        cmp = profiles.compare_runs(
            left,
            right,
            left_host_load={"cpus": 8, "steal_pct": 4.5, "load1": 1.0},
            right_host_load={"cpus": 8, "other_cpu_cores": 3.0},
        )
        self.assertTrue(any("4.5% CPU steal" in w for w in cmp["warnings"]), cmp["warnings"])
        self.assertTrue(any("3.0 competing CPU cores" in w for w in cmp["warnings"]), cmp["warnings"])

    def test_aa_noise_floors_and_verdict_gating(self):
        aa1 = sample_record("aa1", p50=100.0, ops=10000.0)
        aa2 = sample_record("aa2", p50=102.0, ops=9800.0)
        aa1["cases"][0]["metrics"][0]["samples"] = [98.0, 100.0, 102.0, 101.0]
        aa2["cases"][0]["metrics"][0]["samples"] = [99.0, 102.0, 104.0, 101.0]
        aa1["cases"][0]["metrics"][1]["samples"] = [4000.0, 10000.0, 16000.0, 10000.0]
        aa2["cases"][0]["metrics"][1]["samples"] = [3000.0, 9800.0, 17000.0, 9800.0]

        noise = profiles.compute_noise_floors([(aa1, aa2)])
        p50_floor = noise["floors"]["wal-bench/single-cell-4k/latency_p50"]
        ops_floor = noise["floors"]["wal-bench/single-cell-4k/throughput"]
        self.assertTrue(p50_floor["gate"])
        self.assertGreater(p50_floor["floor"], 0.0)
        self.assertFalse(ops_floor["gate"])

        # Candidate within noise stays "within noise"; real improvement clears floor.
        cand_same = sample_record("cand-same", p50=101.0, ops=20000.0)
        cand_same["cases"][0]["metrics"][0]["samples"] = [99.0, 101.0, 103.0, 101.0]
        cand_same["cases"][0]["metrics"][1]["samples"] = [19000.0, 20000.0, 21000.0, 20000.0]
        cmp_same = profiles.compare_runs(aa1, cand_same, floors=noise)
        by_m = {r["metric"]: r for r in cmp_same["rows"]}
        self.assertEqual(by_m["latency_p50"]["verdict"], "within noise")
        self.assertEqual(by_m["throughput"]["verdict"], "better (too noisy to gate)")

        cand_fast = sample_record("cand-fast", p50=70.0, ops=10000.0)
        cand_fast["cases"][0]["metrics"][0]["samples"] = [68.0, 70.0, 72.0, 70.0]
        cmp_fast = profiles.compare_runs(aa1, cand_fast, floors=noise)
        by_m_fast = {r["metric"]: r for r in cmp_fast["rows"]}
        self.assertEqual(by_m_fast["latency_p50"]["verdict"], "better")
        md = profiles.format_comparison_md(cmp_fast)
        self.assertIn("| Verdict |", md)


if __name__ == "__main__":
    unittest.main()
