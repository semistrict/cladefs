// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
/**
 * Unit and integration tests for `tools/falsim/explore.ts`:
 * - ELF64 `falsim_sites` probe extraction and Hotbed override parsing
 * - Cluster spec topologies (`full_chaos`, `k8s_rolling_churn`, `two_bucket_outage`, `vm_crash`,
 *   `vm_handover`, `online_sweep`, `pressure_reclaim_gc`, `--colocate-driver`, `--host-b-rootfs`)
 * - Hotbed L0 NDJSON bridge streaming, artifact downloads, memory/timeout sizing, and verdicts
 * - Local Falsim TypeScript SDK integration (`Cluster`, `DiskFaults`, `loadFalsimSdk`)
 * - Default Falsim `defineWorkload` export shape
 */

import assert from "node:assert/strict";
import fs from "node:fs";
import http from "node:http";
import type { AddressInfo } from "node:net";
import os from "node:os";
import path from "node:path";
import test from "node:test";

import cladefsWorkload, {
  DEFAULT_TRIGGER_PROBES,
  EPOCH_NOV_2026,
  ExploreError,
  WORKLOAD_BRAND,
  buildClusterSpec,
  buildExploreOptions,
  clusterFromSpec,
  estimateHotbedMemBytes,
  estimateHotbedTimeoutSeconds,
  extractProbeSitesFromElf,
  loadFalsimSdk,
  parseArgs,
  parseOverrideArtifact,
  resolveRootfs,
  resolveSancovSelection,
  resolveTriggerProbes,
  runExplore,
  runOnce,
  whyUnexplored,
  type FalsimClusterLike,
  type FalsimSdkModule,
} from "./explore.ts";

function buildMinimalElf64WithSites(sitesPayload: Buffer): Buffer {
  const shstrtab = Buffer.from("\0.shstrtab\0falsim_sites\0", "utf8");
  const shstrOff = 64;
  const sitesOff = shstrOff + shstrtab.length;
  const shOff = (sitesOff + sitesPayload.length + 7) & ~7;

  const buf = Buffer.alloc(shOff + 3 * 64);
  // e_ident: 64-bit little-endian ELF
  Buffer.from([0x7f, 0x45, 0x4c, 0x46, 0x02, 0x01, 0x01]).copy(buf, 0);
  buf.writeBigUInt64LE(BigInt(shOff), 40);
  buf.writeUInt16LE(64, 58);
  buf.writeUInt16LE(3, 60);
  buf.writeUInt16LE(1, 62);

  shstrtab.copy(buf, shstrOff);
  sitesPayload.copy(buf, sitesOff);

  // Section 1: .shstrtab
  const s1 = shOff + 64;
  buf.writeUInt32LE(1, s1);
  buf.writeBigUInt64LE(BigInt(shstrOff), s1 + 24);
  buf.writeBigUInt64LE(BigInt(shstrtab.length), s1 + 32);

  // Section 2: falsim_sites
  const s2 = shOff + 128;
  buf.writeUInt32LE(shstrtab.indexOf("falsim_sites"), s2);
  buf.writeBigUInt64LE(BigInt(sitesOff), s2 + 24);
  buf.writeBigUInt64LE(BigInt(sitesPayload.length), s2 + 32);
  return buf;
}

class MockHotbedBridge {
  public exploreCalls: Array<Record<string, unknown>> = [];
  public runCalls: Array<Record<string, unknown>> = [];
  public exploreReport: Record<string, unknown> = {};
  public exploreArtifacts: Record<string, Buffer> = {};
  public exploreError: Record<string, unknown> | null = null;
  private server: http.Server;
  public url = "";

  constructor() {
    this.server = http.createServer((req, res) => {
      const chunks: Buffer[] = [];
      req.on("data", (c: Buffer) => chunks.push(c));
      req.on("end", () => {
        const body = Buffer.concat(chunks);
        const reqPath = req.url ?? "";

        if (req.method === "POST" && (reqPath.endsWith("/explore") || reqPath.endsWith("/run"))) {
          const parsed = JSON.parse(body.toString("utf8")) as Record<string, unknown>;
          if (reqPath.endsWith("/run")) {
            this.runCalls.push(parsed);
          } else {
            this.exploreCalls.push(parsed);
          }
          const shardCount = Math.max(1, Number(parsed.shards ?? 1));
          const events: Array<Record<string, unknown>> = [
            {
              type: "started",
              run_id: "fsim-test-1",
              shards: Array.from({ length: shardCount }, (_, i) => ({
                shard: i,
                node: parsed.node || `worker-${i}`,
                state: "running",
              })),
            },
            {
              type: "progress",
              branches: 10,
              passed: 10,
              failed: 0,
              branches_per_sec: 25.5,
              features: 42,
              elapsed_ms: 400,
              status: "exploring",
            },
          ];
          if (this.exploreError !== null) {
            events.push(this.exploreError);
          } else {
            const artMap: Record<string, string> = {};
            for (const name of Object.keys(this.exploreArtifacts)) {
              artMap[name] = `runs/fsim-test-1/artifacts/${name}`;
            }
            events.push({
              type: "result",
              run_id: "fsim-test-1",
              report: this.exploreReport,
              artifacts: artMap,
            });
          }
          const ndjson = Buffer.from(events.map((e) => `${JSON.stringify(e)}\n`).join(""), "utf8");
          res.writeHead(200, {
            "Content-Type": "application/x-ndjson",
            "Content-Length": String(ndjson.length),
          });
          res.end(ndjson);
          return;
        }

        const prefix = "/bridge/runs/fsim-test-1/artifacts/";
        if (req.method === "GET" && reqPath.startsWith(prefix)) {
          const name = decodeURIComponent(reqPath.slice(prefix.length));
          if (name in this.exploreArtifacts) {
            const raw = this.exploreArtifacts[name];
            res.writeHead(200, {
              "Content-Type": "application/octet-stream",
              "Content-Length": String(raw.length),
            });
            res.end(raw);
            return;
          }
        }

        const err = Buffer.from(JSON.stringify({ error: `unknown path ${reqPath}` }), "utf8");
        res.writeHead(404, {
          "Content-Type": "application/json",
          "Content-Length": String(err.length),
        });
        res.end(err);
      });
    });
  }

  async start(): Promise<void> {
    await new Promise<void>((resolve) => {
      this.server.listen(0, "127.0.0.1", () => resolve());
    });
    const addr = this.server.address() as AddressInfo;
    this.url = `http://127.0.0.1:${addr.port}/bridge`;
  }

  async close(): Promise<void> {
    await new Promise<void>((resolve, reject) => {
      this.server.close((err) => (err ? reject(err) : resolve()));
    });
  }
}

function withTempDir<T>(fn: (dir: string) => Promise<T> | T): Promise<T> {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "cladefs-falsim-ts-test-"));
  return Promise.resolve()
    .then(() => fn(dir))
    .finally(() => {
      fs.rmSync(dir, { recursive: true, force: true });
    });
}

test("extractProbeSitesFromElf and parseOverrideArtifact", async () => {
  await withTempDir((tmp) => {
    const elf = path.join(tmp, "cladefsd");
    fs.writeFileSync(
      elf,
      buildMinimalElf64WithSites(
        Buffer.from("\x01fdisk_commit\0\x02bug_site\0\x01fdisk_attach\0\x01fdisk_commit\0", "binary"),
      ),
    );
    assert.deepEqual(extractProbeSitesFromElf(elf), ["fdisk_attach", "fdisk_commit"]);

    const notElf = path.join(tmp, "script.sh");
    fs.writeFileSync(notElf, "#!/bin/sh\n");
    assert.throws(() => extractProbeSitesFromElf(notElf), ExploreError);

    const sha = "a".repeat(64);
    assert.deepEqual(parseOverrideArtifact(`https://example.com/falsim#${sha}`, "--override-falsim"), {
      url: "https://example.com/falsim",
      sha256: sha,
    });
    assert.deepEqual(
      parseOverrideArtifact(
        JSON.stringify({ url: "https://example.com/k", sha256: sha, version: "pr-1" }),
        "--override-kernel",
      ),
      { url: "https://example.com/k", sha256: sha, version: "pr-1" },
    );
    assert.throws(
      () => parseOverrideArtifact("https://example.com/falsim#short", "--override-falsim"),
      ExploreError,
    );
  });
});

test("buildClusterSpec shapes for all topologies, SanCov RAM, and mixed-version rootfs", () => {
  const cases: Array<[string, string[]]> = [
    ["full_chaos", ["bucket", "host-a", "host-b", "driver"]],
    ["k8s_rolling_churn", ["bucket", "host-a", "host-b", "host-c", "driver"]],
    ["two_bucket_outage", ["bucket-b", "bucket", "host-a", "host-b", "driver"]],
    ["vm_crash", ["vm-host"]],
    ["vm_handover", ["bucket", "host-a", "host-b", "driver"]],
  ];

  for (const [suite, expectedNodes] of cases) {
    const args = parseArgs(["--suite", suite, "--rootfs", "cladefs-snap://fsnap-9"]);
    const { spec, forkAt } = buildClusterSpec(args, "cladefs-snap://fsnap-9", {
      rootHash: "sha256:abcd",
    });
    assert.deepEqual(forkAt, { warm_until_signal: "setup_complete" });
    assert.deepEqual(
      spec.nodes.map((n) => n.name),
      expectedNodes,
    );
    for (const node of spec.nodes) {
      assert.equal(node.root, "cladefs-snap://fsnap-9");
      assert.equal(node.root_hash, "sha256:abcd");
      assert.ok(node.env.every((item) => item.includes("=")));
      assert.ok(node.files.every((f) => typeof f.path === "string" && typeof f.contents === "string"));
    }
    if (suite === "vm_crash" || suite === "vm_handover") {
      const nested = spec.nodes.filter((n) => n.nested_kvm).map((n) => n.name);
      assert.ok(nested.length > 0, suite);
    }
    assert.equal(spec.sched_fuzz_ppm, args.schedFuzzPpm);
    if (suite !== "vm_crash") {
      const nem = spec.nemesis!;
      const scale = suite === "vm_handover" ? 2 : 1;
      assert.equal(nem.asymmetric_partition_prob_ppm, Math.trunc(args.asymmetricPartitionPpm / scale));
      assert.equal(nem.clog_prob_ppm, Math.trunc(args.clogPpm / scale));
      assert.equal(nem.clock_step_prob_ppm, Math.trunc(args.clockStepPpm / scale));
      assert.equal(nem.max_clock_step_ms, args.maxClockStepMs);
      assert.equal(nem.clock_drift_prob_ppm, Math.trunc(args.clockDriftChangePpm / scale));
      assert.equal(nem.max_clock_drift_ppm, args.maxClockDriftPpm);
      assert.equal(nem.replace_prob_ppm, suite === "vm_handover" ? 0 : args.replacePpm);
      assert.equal(nem.disk_stall_prob_ppm, Math.trunc(args.diskStallPpm / scale));
      assert.equal(nem.max_disk_stall_ms, args.maxDiskStallMs);
      assert.equal(nem.disk_error_prob_ppm, suite === "vm_handover" ? 0 : args.diskErrorPpm);
      assert.equal(nem.max_disk_error_ms, args.maxDiskErrorMs);
      assert.equal(nem.disk_error_io_ppm, args.diskErrorIoPpm);
    }
  }

  // k8s_rolling_churn uses 3 zoned hosts with dynamic SetScopedPeers (empty initial peers)
  // and passes all 3 host IPs + zones to driver_explore.sh.
  const k8sArgs = parseArgs(["--suite", "k8s_rolling_churn", "--rootfs", "cladefs-snap://fsnap-9"]);
  const { spec: k8sSpec } = buildClusterSpec(k8sArgs, "cladefs-snap://fsnap-9");
  const nodesByName = Object.fromEntries(k8sSpec.nodes.map((n) => [n.name, n]));
  const envToMap = (env: string[]) =>
    Object.fromEntries(
      env.map((item) => {
        const eq = item.indexOf("=");
        return [item.slice(0, eq), item.slice(eq + 1)];
      }),
    );
  for (const [hname, expectedZone] of [
    ["host-a", "zone-a"],
    ["host-b", "zone-b"],
    ["host-c", "zone-c"],
  ] as const) {
    const envDict = envToMap(nodesByName[hname].env);
    assert.equal(envDict.CLADEFSD_PEERS, "");
    assert.equal(envDict.CLADEFSD_ZONE, expectedZone);
    assert.equal(envDict.CLADEFS_LIVE_GC, "1");
  }
  const drvEnv = envToMap(nodesByName.driver.env);
  assert.equal(drvEnv.CHAOS_HOST_IPS, "10.0.0.2 10.0.0.3 10.0.0.4");
  assert.equal(drvEnv.CHAOS_ZONES, "zone-a,zone-b,zone-c");
  const missingK8s = whyUnexplored(
    { passed: 1, probes: ["fdisk_commit"], buggify_sites: 1 },
    "k8s_rolling_churn",
    true,
  );
  assert.ok(missingK8s.some((r) => r.includes("k8s_rolling_churn missed required probes")));

  // SanCov bumps default host guest RAM to 384 MiB (256 MiB without SanCov) unless overridden.
  const sancovArgs = parseArgs([
    "--suite",
    "pressure_reclaim_gc",
    "--rootfs",
    "cladefs-snap://fsnap-9",
    "--sancov-nodes",
    "hosts",
  ]);
  const { spec: sancovSpec } = buildClusterSpec(sancovArgs, "cladefs-snap://fsnap-9");
  const memByNode = Object.fromEntries(sancovSpec.nodes.map((n) => [n.name, n.mem_mib]));
  assert.equal(memByNode["host-a"], 384);
  assert.equal(memByNode["host-b"], 384);
  assert.deepEqual(resolveSancovSelection("hosts", sancovSpec), ["all", ["host-a", "host-b"]]);
  assert.deepEqual(resolveSancovSelection("hosts", k8sSpec), ["all", ["host-a", "host-b", "host-c"]]);

  const vmArgs = parseArgs(["--suite", "vm_crash", "--rootfs", "cladefs-snap://fsnap-9"]);
  const { spec: vmSpec } = buildClusterSpec(vmArgs, "cladefs-snap://fsnap-9");
  assert.deepEqual(resolveSancovSelection("hosts", vmSpec), ["all", ["vm-host"]]);

  const noSancovArgs = parseArgs([
    "--suite",
    "pressure_reclaim_gc",
    "--rootfs",
    "cladefs-snap://fsnap-9",
    "--sancov-nodes",
    "none",
  ]);
  const { spec: noSancovSpec } = buildClusterSpec(noSancovArgs, "cladefs-snap://fsnap-9");
  const noSancovMem = Object.fromEntries(noSancovSpec.nodes.map((n) => [n.name, n.mem_mib]));
  assert.equal(noSancovMem["host-a"], 256);

  // Mixed-version per-node rootfs overrides host-b while leaving bucket/host-a/driver on primary.
  const mixedArgs = parseArgs([
    "--suite",
    "full_chaos",
    "--rootfs",
    "cladefs-snap://fsnap-old",
    "--host-b-rootfs",
    "cladefs-snap://fsnap-new",
    "--host-b-root-hash",
    "sha256:newhash",
  ]);
  const { spec: mixedSpec } = buildClusterSpec(mixedArgs, "cladefs-snap://fsnap-old", {
    rootHash: "sha256:oldhash",
    hostBRootRef: "cladefs-snap://fsnap-new",
    hostBRootHash: "sha256:newhash",
  });
  const rootsByNode = Object.fromEntries(
    mixedSpec.nodes.map((n) => [n.name, [n.root, n.root_hash]]),
  );
  assert.deepEqual(rootsByNode["host-a"], ["cladefs-snap://fsnap-old", "sha256:oldhash"]);
  assert.deepEqual(rootsByNode["host-b"], ["cladefs-snap://fsnap-new", "sha256:newhash"]);
  assert.deepEqual(rootsByNode.bucket, ["cladefs-snap://fsnap-old", "sha256:oldhash"]);
});

test("hotbed explore streams, downloads artifacts, validates options, and handles run-once verdicts", async () => {
  const bridge = new MockHotbedBridge();
  await bridge.start();
  try {
    await withTempDir(async (tmp) => {
      const snapFile = path.join(tmp, "cladefs-rootfs-falsim-x86_64.snapshot");
      fs.writeFileSync(snapFile, "cladefs-snap://fsnap-42\n");
      fs.writeFileSync(
        `${snapFile}.json`,
        JSON.stringify({ root_ref: "cladefs-snap://fsnap-42", root_hash: "sha256:deadbeef" }),
      );
      const elf = path.join(tmp, "cladefsd");
      fs.writeFileSync(
        elf,
        buildMinimalElf64WithSites(Buffer.from("\x01fdisk_commit\0\x01extra_probe\0", "binary")),
      );

      const reportOut = path.join(tmp, "report.json");
      const reportHtml = path.join(tmp, "report.html");
      const reproOut = path.join(tmp, "repro.json");

      bridge.exploreReport = {
        name: "cladefs-explore-full_chaos",
        mode: "guided",
        workers: 4,
        total_branches: 20,
        passed: 20,
        failed: 0,
        elapsed_ms: 10000,
        branches_per_sec: 30.0,
        avg_rewind_ms: 2.1,
        features: 100,
        state_features: 12,
        cross_node_state_pairs: 7,
        sched_fuzz_events: 1234,
        trigger_probes: [...DEFAULT_TRIGGER_PROBES],
        buggify_sites: 15,
        probes: ["fdisk_commit"],
        unreached_probes: ["extra_probe"],
        outcomes: [
          { passed: true, depth: 3, max_probes: { chaos_ops_completed: 150 } },
          { passed: true, depth: 2, max_probes: { chaos_ops_completed: 250 } },
        ],
      };
      bridge.exploreArtifacts = {
        "report.html": Buffer.from("<html>ok</html>"),
        "repro.json": Buffer.from('{"seed":1}'),
      };

      const sha = "b".repeat(64);
      const args = parseArgs([
        "--backend",
        "hotbed",
        "--hotbed-url",
        bridge.url,
        "--suite",
        "full_chaos",
        "--rootfs",
        snapFile,
        "--shards",
        "2",
        "--node",
        "vultr-ord-b92f",
        "--sites-from",
        elf,
        "--known-probe",
        "manual_probe",
        "--override-falsim",
        `https://example.com/falsim#${sha}`,
        "--report-out",
        reportOut,
        "--report-html",
        reportHtml,
        "--repro-out",
        reproOut,
        "--branches",
        "20",
        "--time-budget-s",
        "30",
      ]);

      const rc = await runExplore(args);
      assert.equal(rc, 0);
      assert.equal(bridge.exploreCalls.length, 1);
      const req = bridge.exploreCalls[0] as Record<string, any>;
      assert.equal(req.shards, 2);
      assert.equal(req.node, "vultr-ord-b92f");
      assert.ok(req.mem_bytes >= 4 * 1024 * 1024 * 1024);
      assert.ok(
        estimateHotbedMemBytes(req.spec, 8) > estimateHotbedMemBytes(req.spec, 4),
      );
      assert.ok(estimateHotbedMemBytes(req.spec, 4) > 4 * 1024 * 1024 * 1024);
      // Whole-shard timeout must cover budget + branch wall timeout + margin.
      assert.equal(req.timeout_seconds, 30 + args.wallTimeoutS + 180);

      const longArgs = parseArgs([
        "--backend",
        "hotbed",
        "--suite",
        "full_chaos",
        "--time-budget-s",
        "600",
        "--wall-timeout-s",
        "300",
        "--minimize",
        "--minimize-budget-ms",
        "45000",
      ]);
      assert.equal(estimateHotbedTimeoutSeconds(longArgs), 600 + 45 + 300 + 180);

      const branchOnlyArgs = parseArgs([
        "--backend",
        "hotbed",
        "--suite",
        "full_chaos",
        "--time-budget-s",
        "0",
        "--branches",
        "50",
      ]);
      assert.equal(estimateHotbedTimeoutSeconds(branchOnlyArgs), null);

      assert.deepEqual(req.known_probes, ["extra_probe", "fdisk_commit", "manual_probe"]);
      assert.equal(req.override.falsim.sha256, sha);
      assert.equal(req.spec.nodes[0].root, "cladefs-snap://fsnap-42");
      assert.equal(req.spec.nodes[0].root_hash, "sha256:deadbeef");
      assert.equal(req.options.epoch, EPOCH_NOV_2026);
      assert.equal(req.options.warm_until_signal, "setup_complete");
      assert.equal(req.options.sched_fuzz_ppm, 100_000);
      assert.deepEqual(req.options.trigger_probes, [...DEFAULT_TRIGGER_PROBES]);
      assert.deepEqual(req.options.disk_faults, {
        read_latency_us: 20,
        write_latency_us: 50,
        flush_latency_us: 200,
        jitter_us: 50,
        torn_write_on_crash_ppm: 400_000,
        partial_flush_on_crash_ppm: 400_000,
        io_error_ppm: 0,
        arm_after_mount: true,
      });

      const customArgs = parseArgs([
        "--suite",
        "full_chaos",
        "--sched-fuzz-ppm",
        "0",
        "--no-default-trigger-probes",
        "--trigger-probe",
        "fdisk_*",
        "--trigger-probe",
        "syscall:futex",
        "--no-disk-arm-after-mount",
        "--disk-fail-writes-only",
      ]);
      const customTriggers = resolveTriggerProbes(customArgs);
      assert.deepEqual(customTriggers, ["fdisk_*", "syscall:futex"]);
      const customOpts = buildExploreOptions(
        customArgs,
        { warm_until_signal: "setup_complete" },
        "services",
        null,
        customTriggers,
      ) as Record<string, any>;
      assert.equal("sched_fuzz_ppm" in customOpts, false);
      assert.deepEqual(customOpts.trigger_probes, ["fdisk_*", "syscall:futex"]);
      assert.equal("arm_after_mount" in customOpts.disk_faults, false);
      assert.equal(customOpts.disk_faults.fail_writes_only, true);

      assert.deepEqual(fs.readFileSync(reportHtml), Buffer.from("<html>ok</html>"));
      assert.deepEqual(fs.readFileSync(reproOut), Buffer.from('{"seed":1}'));
      const saved = JSON.parse(fs.readFileSync(reportOut, "utf8")) as Record<string, unknown>;
      assert.equal(saved.real_failures_count, 0);
      assert.deepEqual(saved.aggregate_max_probes, { chaos_ops_completed: 400 });
      assert.equal(saved.total_chaos_ops, 400);
      assert.equal(saved.chaos_ops_per_sec, 40.0);

      // Hotbed backend must refuse --corpus-in/--corpus-out until Hotbed supports corpus I/O.
      const corpusArgs = parseArgs([
        "--backend",
        "hotbed",
        "--hotbed-url",
        bridge.url,
        "--suite",
        "full_chaos",
        "--rootfs",
        snapFile,
        "--corpus-out",
        path.join(tmp, "corpus.json"),
      ]);
      await assert.rejects(() => runExplore(corpusArgs), ExploreError);

      // Local backend must refuse cladefs-snap:// refs.
      const localArgs = parseArgs(["--backend", "local", "--rootfs", snapFile, "--suite", "full_chaos"]);
      assert.throws(() => resolveRootfs(localArgs, "local"), ExploreError);

      // Strict property failure must fail exploration even with passing branches.
      bridge.exploreReport = {
        ...bridge.exploreReport,
        properties_failed: true,
        unmet_properties: ["sometimes_rebalance"],
      };
      assert.equal(await runExplore(args), 1);

      // Hotbed --run-once must require ClusterVerdict.state == "passed".
      const onceArgs = parseArgs([
        "--backend",
        "hotbed",
        "--hotbed-url",
        bridge.url,
        "--suite",
        "full_chaos",
        "--rootfs",
        snapFile,
        "--run-once",
      ]);
      const verdictCases: Array<[unknown, number]> = [
        [{ state: "passed" }, 0],
        [{ state: "failed", reasons: ["driver exited 1"] }, 1],
        [{ state: "unfinished", reason: "timeout" }, 1],
        [null, 1],
      ];
      for (const [verdict, expectedRc] of verdictCases) {
        bridge.exploreReport = { id: "run-1", verdict };
        assert.equal(await runOnce(onceArgs), expectedRc);
      }
    });
  } finally {
    await bridge.close();
  }
});

test("local backend wires Falsim TypeScript SDK Cluster, DiskFaults, explore, runOnce, and FALSIM_TS_SDK", async () => {
  await withTempDir(async (tmp) => {
    const rootfs = path.join(tmp, "rootfs.erofs");
    fs.writeFileSync(rootfs, "fake-erofs");
    const reportOut = path.join(tmp, "local-report.json");
    const corpusIn = path.join(tmp, "corpus-in.json");
    const corpusOut = path.join(tmp, "corpus-out.json");
    fs.writeFileSync(corpusIn, "{}");

    const recorded: {
      clusterOpts?: Record<string, unknown>;
      nodes: Array<{ name: string; command: string[]; opts: Record<string, unknown> }>;
      exploreOpts?: Record<string, unknown>;
      diskFaultsOpts?: Record<string, unknown>;
      closed: number;
      started: number;
      advances: Array<Record<string, unknown>>;
    } = { nodes: [], closed: 0, started: 0, advances: [] };

    class MockDiskFaults {
      public readonly opts: Record<string, unknown>;
      constructor(opts: Record<string, unknown>) {
        this.opts = opts;
        recorded.diskFaultsOpts = opts;
      }
    }

    class MockCluster implements FalsimClusterLike {
      constructor(opts: Record<string, unknown>) {
        recorded.clusterOpts = opts;
      }
      addNode(name: string, command: string[], opts: Record<string, unknown>): void {
        recorded.nodes.push({ name, command, opts });
      }
      async explore(opts: Record<string, unknown>): Promise<Record<string, unknown>> {
        recorded.exploreOpts = opts;
        return {
          name: "cladefs-explore-uffd_commit_vq",
          mode: "guided",
          total_branches: 5,
          passed: 5,
          failed: 0,
          elapsed_ms: 2000,
          branches_per_sec: 2.5,
          buggify_sites: 3,
          probes: ["fdisk_commit"],
          outcomes: [{ passed: true, depth: 1, max_probes: { chaos_ops_completed: 20 } }],
        };
      }
      async start(): Promise<Record<string, unknown>> {
        recorded.started += 1;
        return { ok: true };
      }
      async advance(opts: Record<string, unknown>): Promise<Record<string, unknown>> {
        recorded.advances.push(opts);
        return { stop: "DriverExited", nodes: [{ name: "driver", step: 12, exited: true, exit_code: 0 }] };
      }
      async logs(): Promise<{ lines: string[] }> {
        return { lines: ["boot ok"] };
      }
      async cat(): Promise<string> {
        return "log line";
      }
      async close(): Promise<void> {
        recorded.closed += 1;
      }
    }

    const mockSdk: FalsimSdkModule = {
      Cluster: MockCluster,
      DiskFaults: MockDiskFaults,
    };

    const args = parseArgs([
      "--backend",
      "local",
      "--suite",
      "uffd_commit_vq",
      "--rootfs",
      rootfs,
      "--sancov-nodes",
      "hosts",
      "--corpus-in",
      corpusIn,
      "--corpus-out",
      corpusOut,
      "--report-out",
      reportOut,
      "--branches",
      "12",
      "--time-budget-s",
      "15",
    ]);

    const rc = await runExplore(args, mockSdk);
    assert.equal(rc, 0);
    assert.equal(recorded.closed, 1);
    assert.equal(recorded.clusterOpts?.name, "cladefs-explore-uffd_commit_vq");
    assert.equal(recorded.clusterOpts?.epoch, EPOCH_NOV_2026);
    assert.equal(recorded.clusterOpts?.schedFuzzPpm, 100_000);
    assert.deepEqual(
      recorded.nodes.map((n) => n.name),
      ["bucket", "host-a", "host-b", "driver"],
    );
    assert.equal(recorded.nodes[1].opts.memMib, 384);
    assert.equal(recorded.nodes[1].opts.diskMib, 128);
    assert.equal(recorded.nodes[1].opts.diskMount, "/data");
    assert.equal(recorded.nodes[2].opts.clockSkewMs, 250);
    assert.equal(recorded.nodes[2].opts.clockDriftPpm, 500);
    assert.equal(recorded.diskFaultsOpts?.armAfterMount, true);
    assert.equal(recorded.diskFaultsOpts?.tornWriteOnCrashPpm, 400_000);
    assert.equal(recorded.exploreOpts?.warmUntilSignal, "setup_complete");
    assert.deepEqual(recorded.exploreOpts?.sancovNodes, ["host-a", "host-b"]);
    assert.equal(recorded.exploreOpts?.corpusIn, corpusIn);
    assert.equal(recorded.exploreOpts?.corpusOut, corpusOut);

    // Also verify runOnce local path.
    const onceArgs = parseArgs([
      "--backend",
      "local",
      "--suite",
      "uffd_commit_vq",
      "--rootfs",
      rootfs,
      "--run-once",
    ]);
    assert.equal(await runOnce(onceArgs, mockSdk), 0);
    assert.equal(recorded.started, 1);
    assert.equal(recorded.closed, 2);
    assert.deepEqual(recorded.advances, [{ untilMs: 1000 }]);

    // Verify dynamic SDK loading via FALSIM_TS_SDK.
    const fakeSdkFile = path.join(tmp, "fake-sdk.mjs");
    fs.writeFileSync(
      fakeSdkFile,
      "export class Cluster { constructor(o) { this.o = o; } addNode() {} }\nexport class DiskFaults { constructor(o) { this.o = o; } }\n",
    );
    const prev = process.env.FALSIM_TS_SDK;
    process.env.FALSIM_TS_SDK = fakeSdkFile;
    try {
      const loaded = await loadFalsimSdk();
      const { spec } = buildClusterSpec(args, rootfs);
      const inst = clusterFromSpec(loaded, spec);
      assert.ok(inst);
    } finally {
      if (prev === undefined) delete process.env.FALSIM_TS_SDK;
      else process.env.FALSIM_TS_SDK = prev;
    }
  });
});

test("default export satisfies Falsim defineWorkload contract", () => {
  assert.equal(cladefsWorkload[WORKLOAD_BRAND], true);
  assert.equal(typeof cladefsWorkload.factory, "function");
  const def = cladefsWorkload.factory({
    raw: ["--suite", "full_chaos", "--rootfs", "cladefs-snap://fsnap-7", "--sancov-nodes", "hosts"],
  }) as Record<string, any>;
  assert.equal(def.name, "cladefs-explore-full_chaos");
  assert.equal(def.epoch, EPOCH_NOV_2026);
  assert.deepEqual(Object.keys(def.nodes), ["bucket", "host-a", "host-b", "driver"]);
  assert.equal(def.explore.warmUntilSignal, "setup_complete");
  assert.deepEqual(def.explore.sancovNodes, ["host-a", "host-b"]);
});
