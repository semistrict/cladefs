// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
/**
 * CladeFS Falsim coverage-guided exploration tests (Vitest + `falsim@0.3.0`).
 *
 * Run a single scenario, subset, or everything directly through Vitest via Bazel:
 *   bazel run //tools/falsim:vitest -- --run -t uffd_commit_vq
 *   bazel run //tools/falsim:vitest -- --run -t "full_chaos|same_path_crash"
 *   bazel run //tools/falsim:vitest -- --run -t "^falsim (core|vm)"
 *   bazel run //tools/falsim:vitest -- --run
 */

import { describe, expect, test } from "vite-plus/test";

import {
	runCladefsExplore,
	suiteTimeoutMs,
	summarizeReport,
	type ScenarioOptions,
} from "./explore.ts";

const TIMEOUT_MS = suiteTimeoutMs();

function exploreTest(suite: string, scenario: ScenarioOptions = {}): void {
	test(
		suite,
		async (ctx) => {
			const res = await runCladefsExplore(suite, scenario);
			await ctx.annotate(summarizeReport(res.report), "falsim");
			expect(res.unexplored, `${suite} did not explore cladefs`).toEqual([]);
			expect(res.propertiesFailed, `${suite} failed strict properties`).toBe(false);
			expect(res.realFailures, `${suite} found real failures`).toEqual([]);
		},
		TIMEOUT_MS,
	);
}

describe("falsim", () => {
	describe("core", () => {
		exploreTest("k8s_rolling_churn", {
			fastDriver: true,
			rollingZones: true,
			liveGc: true,
			budgetMs: 5000,
			maxVirtualMs: 35_000,
			requiredProbes: [
				"peer_set_peers",
				"k8s_host_added",
				"k8s_cell_migrated",
				"k8s_ephemeral_migrated",
				"k8s_host_removed",
				"k8s_host_drained",
				"k8s_host_decommissioned",
			],
		});
		exploreTest("online_sweep", {
			fastDriver: true,
			liveGc: true,
			bucketStorage: 14,
			eventsPollMs: 200,
			budgetMs: 5000,
			maxVirtualMs: 35_000,
			requiredProbes: [
				"online_sweep_started_v14",
				"online_sweep_ratcheted",
				"online_sweep_pass_ok",
				"online_sweep_final_done",
				"online_sweep_post_verified",
				"host_lease_pong_sent",
				"sweep_online_done",
			],
		});
		exploreTest("full_chaos", { fastDriver: true });
		exploreTest("multi_vm_density", { fastDriver: true });
		exploreTest("concurrent_control", { fastDriver: true });
		exploreTest("same_path_crash", { fastDriver: true });
		exploreTest("discard_resize", { fastDriver: true });
		exploreTest("uffd_commit_vq", { fastDriver: true });
	});

	describe("vm", () => {
		const vmProbes = ["vm_crash_seed_drawn", "vm_crash_steps_checked"] as const;
		exploreTest("vm_crash", {
			topology: "vm_crash",
			defaultTriggerProbes: false,
			requiredProbes: vmProbes,
		});
		exploreTest("vm_handover", {
			topology: "vm_handover",
			requiredProbes: vmProbes,
		});
	});

	describe("extra", () => {
		exploreTest("pressure_reclaim_gc", {
			fastDriver: true,
			pressure: true,
			tomlJbod: true,
			liveGc: true,
		});
		exploreTest("mixed");
		exploreTest("ephemeral");
		exploreTest("memory");
		exploreTest("fencing");
		exploreTest("deep");
		exploreTest("multibucket", { multiBucket: true, kmsFile: true });
		exploreTest("stream_block");
		exploreTest("import_fuzz");
		exploreTest("storage_chaos", { tomlJbod: true });
		exploreTest("uffd_memory");
		exploreTest("fdisk_window");
		exploreTest("hostile_fuzz");
		exploreTest("security_drain");
		// cladefsd's most_connections() = (nofile - nofile/4) / cell_open_files() (212), so < 284
		// intentionally serves 0 connections; 568 allows 2 connections under tight FD pressure.
		exploreTest("crash_emfile", { nofile: 568 });
		exploreTest("fdisk_race");
		exploreTest("tamper_fuzz", { bucketAgent: true });
		exploreTest("two_bucket_outage", { twoBuckets: true });
		exploreTest("toml_jbod", { tomlJbod: true });
		exploreTest("warm_hydrator");
		exploreTest("kms_rotate", { kmsFile: true });
		exploreTest("lifecycle_acl");
	});
});
