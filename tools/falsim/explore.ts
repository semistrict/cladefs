#!/usr/bin/env node
// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
/**
 * Coverage-guided Falsim exploration of unmodified cladefs, one suite a run.
 *
 * Boots a Falsim cluster (a bucket node running cladefs-falsim-s3, two cladefsd hosts, a driver)
 * and explores it with `Cluster.explore({ mode: "guided" })`:
 *   - `/dev/falsim-cov` BUGGIFY wired into cladefs's `bucket_cell::buggify!()` sites (`--config=falsim-x86_64`)
 *   - named probes, continuous `probe_max` counters, cross-node pairs and switch features
 *   - optional LLVM SanCov 8-bit edge counters (`--config=falsim-sancov-x86_64`, `--sancov-nodes`)
 *   - a nemesis (symmetric/asymmetric partitions, heals, interface clogging, pauses, dynamic clock
 *     steps/drift, hard crashes and cold restarts)
 *   - crash-consistent `virtio-blk` disk faults (torn writes, partial flushes on crash, latency/jitter)
 *   - failure recording and lineage minimization
 *
 * tools/falsim/run_kvm_explore.sh builds everything and runs this once a suite; run by hand, either:
 *   - on Hotbed's managed L0 KVM runner (no local `/dev/kvm`, no Falsim SDK required):
 *       node tools/falsim/explore.ts --backend hotbed --rootfs cladefs-snap://fsnap-... \
 *           --suite full_chaos --time-budget-s 90 --branches 500
 *   - or locally against a Falsim binary, guest kernel, initrd, rootfs, and the Falsim TS SDK:
 *       FALSIM_TS_SDK="$FALSIM_REPO/sdk/ts/sdk/dist/index.js" node tools/falsim/explore.ts \
 *           --suite full_chaos --time-budget-s 90 --branches 500
 *   - or via Falsim's TypeScript workload runner (`default` export):
 *       npx falsim explore tools/falsim/explore.ts -- --suite full_chaos --rootfs ...
 */

import fs from "node:fs";
import http from "node:http";
import https from "node:https";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const HERE = path.dirname(fileURLToPath(import.meta.url));
export const REPO_ROOT = path.resolve(HERE, "..", "..");
export const GUEST_DIR = path.join(REPO_ROOT, "tools", "falsim", "guest");
export const PEER_TLS_DIR = path.join(REPO_ROOT, "crates", "cladefs", "tests", "peer-tls");

// peer-tls cert is valid Nov 23 2026 .. Oct 30 2126.
export const EPOCH_NOV_2026 = 1795651200;

const MIB = 1024 * 1024;
const GIB = 1024 * 1024 * 1024;

// Matches `WORKLOAD_BRAND` in `semistrict/falsim` `sdk/ts/sdk/src/workload.ts`.
export const WORKLOAD_BRAND = Symbol.for("falsim.workload");

// The chaos client's suites (cladefs-chaos-client orchestrate): its concurrent in-process driver
// and the bucket audit after it are on for them unless the command line says otherwise.
export const CHAOS_CLIENT_SUITES: ReadonlySet<string> = new Set([
  "concurrent_control",
  "same_path_crash",
  "discard_resize",
  "uffd_commit_vq",
  "full_chaos",
  "multi_vm_density",
  "pressure_reclaim_gc",
  "online_sweep",
  "k8s_rolling_churn",
]);

// The falsim driver's suites (cladefs-falsim-driver chaos-oracle), one operation at a time.
export const ORACLE_SUITES: readonly string[] = [
  "mixed",
  "ephemeral",
  "memory",
  "fencing",
  "deep",
  "multibucket",
  "stream_block",
  "import_fuzz",
  "storage_chaos",
  "uffd_memory",
  "fdisk_window",
  "hostile_fuzz",
  "security_drain",
  "crash_emfile",
  "fdisk_race",
  "tamper_fuzz",
  "two_bucket_outage",
  "toml_jbod",
  "warm_hydrator",
  "kms_rotate",
  "lifecycle_acl",
];

// The suites whose nodes run cladefs's own Firecracker and guest kernel, on nested KVM: from the
// rootfs that holds them (build_rootfs.sh's VM=1).
export const VM_SUITES: ReadonlySet<string> = new Set(["vm_crash", "vm_handover"]);

export const ALL_SUITES: readonly string[] = [
  ...[...CHAOS_CLIENT_SUITES, ...VM_SUITES].sort(),
  ...ORACLE_SUITES,
];

// Probes that only cladefsd's own code reaches, one of them in every suite: the driver's, the bucket's
// and the audit's say nothing of whether the daemons are instrumented.
export const DAEMON_PROBES: ReadonlySet<string> = new Set([
  "disk_pool_governance_update",
  "fdisk_attach",
  "fdisk_commit",
  "import_ext4_start",
  "stream_auth_ok",
  "upload_fail_fenced",
  "upload_fail_other",
  "wal_recover",
]);

// Critical protocol transitions watched by Falsim's probe-triggered fault/fork frontier.
export const DEFAULT_TRIGGER_PROBES: readonly string[] = [
  "fdisk_commit",
  "fdisk_reclaim_ran",
  "fdisk_discard",
  "wal_recover",
  "bucket_head_fenced",
  "upload_fail_fenced",
  "peer_wal.failover_entered",
  "peer_wal.recovery_staged",
  "peer_wal.handoff_wait_check",
  "sweep_online_cell_converted",
  "host_lease_reaped",
  "writer_cleanup_deleted",
];

// Each node's log files, beside its console, for --run-once.
export const NODE_LOGS: Readonly<Record<string, readonly string[]>> = {
  bucket: ["/tmp/s3-logs/cladefs-falsim-s3.log"],
  host: [
    "/tmp/logs/cladefsd.log",
    "/tmp/logs/chaos-agent.log",
    "/tmp/logs/chaos-client.log",
    "/tmp/logs/cladefs-gc.log",
    "/run/vm/firecracker.log",
  ],
  driver: ["/tmp/chaos-client-orch.log", "/tmp/bucket.log"],
  "vm-host": ["/tmp/logs/cladefsd.log", "/run/vm/firecracker.log"],
};

export class ExploreError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "ExploreError";
  }
}

export interface NodeFileSpec {
  path: string;
  contents: string;
}

export interface NodeSpec {
  name: string;
  ip: string;
  role: string;
  root: string;
  root_hash?: string;
  command: string[];
  env: string[];
  files: NodeFileSpec[];
  mem_mib?: number;
  disk_mib?: number;
  disk_mount?: string;
  nested_kvm?: boolean;
  clock_skew_ms?: number;
  clock_drift_ppm?: number;
}

export interface NemesisSpec {
  tick_ms: number;
  partition_prob_ppm: number;
  asymmetric_partition_prob_ppm: number;
  clog_prob_ppm: number;
  heal_prob_ppm: number;
  pause_prob_ppm: number;
  clock_step_prob_ppm: number;
  max_clock_step_ms: number;
  clock_drift_prob_ppm: number;
  max_clock_drift_ppm: number;
  crash_prob_ppm: number;
  restart_prob_ppm: number;
  replace_prob_ppm: number;
  disk_stall_prob_ppm: number;
  max_disk_stall_ms: number;
  disk_error_prob_ppm: number;
  max_disk_error_ms: number;
  disk_error_io_ppm: number;
  max_crashed: number;
  protect_nodes: string[];
}

export interface NetworkSpec {
  latency_us?: number;
  jitter_us?: number;
  drop_ppm?: number;
  duplicate_ppm?: number;
}

export interface ClusterSpec {
  name: string;
  mem_mib: number;
  stop_when: string;
  max_virtual_ms: number;
  network: NetworkSpec;
  nemesis?: NemesisSpec;
  sched_fuzz_ppm?: number;
  nodes: NodeSpec[];
}

export interface ForkAt {
  warm_until_signal?: string;
  warm_ms?: number;
}

export interface ExploreArgs {
  suite: string;
  backend: string;
  hotbedUrl: string | null;
  shards: number;
  node: string | null;
  arch: string;
  overrideFalsim: string | null;
  overrideKernel: string | null;
  overrideInitrd: string | null;
  knownProbe: string[];
  falsimBin: string | null;
  kernel: string | null;
  initrd: string | null;
  rootfs: string | null;
  rootHash: string | null;
  hostBRootfs: string | null;
  hostBRootHash: string | null;
  reportOut: string | null;
  edgeBuckets: "presence" | "afl";
  sancovNodes: string;
  noS3Faults: boolean;
  fastDriver: boolean | null;
  audit: boolean | null;
  workers: number | null;
  budgetMs: number | null;
  auditDrainMs: number;
  hostMemMib: number | null;
  hostDiskMib: number;
  bucketMemMib: number;
  bucketDiskMib: number;
  driverMemMib: number | null;
  colocateDriver: boolean;
  failOnTimeout: boolean;
  nofile: number;
  vmRounds: number;
  vmSteps: number;
  vmVcpus: number;
  vmHostMemMib: number;
  vmHostDiskMib: number;
  clockSkewMs: number;
  clockDriftPpm: number;
  dropPpm: number;
  duplicatePpm: number;
  edgePausePpm: number;
  edgePauseMode: "uniform" | "adaptive";
  strictProperties: boolean;
  sitesFrom: string[];
  bucketAgent: boolean;
  twoBucketNodes: boolean;
  liveGc: boolean;
  tomlJbod: boolean;
  pressure: boolean;
  mode: "guided" | "flat";
  runOnce: boolean;
  ops: number;
  branches: number;
  timeBudgetS: number;
  warmMs: number | null;
  maxVirtualMs: number | null;
  sampleMs: number;
  seed: number;
  jobs: number;
  tickMs: number;
  partitionPpm: number;
  asymmetricPartitionPpm: number;
  clogPpm: number;
  healPpm: number;
  pausePpm: number;
  clockStepPpm: number;
  maxClockStepMs: number;
  clockDriftChangePpm: number;
  maxClockDriftPpm: number;
  crashPpm: number;
  restartPpm: number;
  replacePpm: number;
  diskStallPpm: number;
  maxDiskStallMs: number;
  diskErrorPpm: number;
  maxDiskErrorMs: number;
  diskErrorIoPpm: number;
  schedFuzzPpm: number;
  triggerProbe: string[];
  noDefaultTriggerProbes: boolean;
  diskReadLatencyUs: number;
  diskWriteLatencyUs: number;
  diskFlushLatencyUs: number;
  diskJitterUs: number;
  tornPpm: number;
  partialFlushPpm: number;
  ioErrorPpm: number;
  diskArmAfterMount: boolean;
  diskFailWritesOnly: boolean;
  noNemesis: boolean;
  noBuggify: boolean;
  diskFaults: boolean;
  protectBucket: boolean;
  multiBucket: boolean;
  kmsFile: boolean;
  minimize: boolean;
  minimizeBudgetMs: number;
  minimizeMaxTrials: number;
  reproOut: string | null;
  reportHtml: string | null;
  corpusIn: string | null;
  corpusOut: string | null;
  wallTimeoutS: number;
  runAll: boolean;
  maxFailureGroups: number;
  recordMaxGroups: number;
}

export interface FalsimClusterLike {
  addNode(name: string, command: string[], opts: Record<string, unknown>): unknown;
  explore(opts: Record<string, unknown>): Promise<Record<string, unknown>>;
  start(): Promise<Record<string, unknown>>;
  advance(opts: Record<string, unknown>): Promise<Record<string, unknown>>;
  logs(node: string): Promise<{ lines: string[]; next_offset?: number }>;
  cat(node: string, guestPath: string): Promise<string>;
  close(): Promise<void>;
}

export interface FalsimSdkModule {
  Cluster: new (opts: Record<string, unknown>) => FalsimClusterLike;
  DiskFaults: new (opts: Record<string, unknown>) => unknown;
}

export function expandUser(rawPath: string): string {
  if (rawPath === "~") return os.homedir();
  if (rawPath.startsWith("~/")) {
    return path.join(os.homedir(), rawPath.slice(2));
  }
  return rawPath;
}

export function artifact(flag: string | null, envName: string, what: string): string {
  const raw = flag || process.env[envName];
  if (!raw) {
    throw new ExploreError(`explore.ts: no ${what}: pass its flag or set ${envName}`);
  }
  const resolved = expandUser(raw);
  if (!fs.existsSync(resolved)) {
    throw new ExploreError(`explore.ts: ${what} ${resolved} does not exist`);
  }
  return resolved;
}

export function resolveBackend(args: ExploreArgs): "hotbed" | "local" {
  const choice = (args.backend || process.env.FALSIM_BACKEND || "auto").trim().toLowerCase();
  if (choice === "hotbed" || choice === "local") {
    return choice;
  }
  if (choice !== "auto") {
    throw new ExploreError(
      `explore.ts: invalid --backend ${JSON.stringify(choice)} (expected auto, hotbed, or local)`,
    );
  }
  const hotbedUrl = args.hotbedUrl || process.env.HOTBED_FALSIM_URL;
  const rawRootfs = args.rootfs || process.env.FALSIM_ROOTFS || "";
  if (
    hotbedUrl ||
    rawRootfs.startsWith("cladefs-snap://") ||
    rawRootfs.endsWith(".snapshot") ||
    rawRootfs.endsWith(".snapshot.json")
  ) {
    return "hotbed";
  }
  return "local";
}

function resolveRootfsRef(
  raw: string,
  rootHashIn: string | null,
  backend: "hotbed" | "local",
  flagName: string,
): { rootRef: string; rootHash: string | null; label: string } {
  let rootHash = rootHashIn;
  if (raw.startsWith("cladefs-snap://") || raw.startsWith("nbd+unix://")) {
    if (backend === "local" && raw.startsWith("cladefs-snap://")) {
      throw new ExploreError(
        `explore.ts: ${flagName} ${raw} is a CladeFS snapshot ref and requires --backend hotbed`,
      );
    }
    return { rootRef: raw, rootHash, label: raw };
  }

  const resolved = expandUser(raw);
  if (!fs.existsSync(resolved)) {
    throw new ExploreError(`explore.ts: ${flagName} ${resolved} does not exist`);
  }

  const base = path.basename(resolved);
  if (base.endsWith(".snapshot.json")) {
    const meta = JSON.parse(fs.readFileSync(resolved, "utf8")) as Record<string, unknown>;
    const ref = String(meta.root_ref ?? "").trim();
    if (!ref) {
      throw new ExploreError(`explore.ts: ${resolved} has no root_ref field`);
    }
    if (!rootHash && meta.root_hash) {
      rootHash = String(meta.root_hash).trim();
    }
    if (backend === "local" && ref.startsWith("cladefs-snap://")) {
      throw new ExploreError(
        `explore.ts: ${resolved} references ${ref} which requires --backend hotbed`,
      );
    }
    return { rootRef: ref, rootHash, label: `${base}(${ref})` };
  }

  if (path.extname(resolved) === ".snapshot") {
    const ref = fs.readFileSync(resolved, "utf8").trim();
    if (!ref) {
      throw new ExploreError(`explore.ts: ${resolved} is empty`);
    }
    const siblingMeta = `${resolved}.json`;
    if (!rootHash && fs.existsSync(siblingMeta) && fs.statSync(siblingMeta).isFile()) {
      let meta: unknown;
      try {
        meta = JSON.parse(fs.readFileSync(siblingMeta, "utf8"));
      } catch (err) {
        throw new ExploreError(
          `explore.ts: invalid snapshot metadata ${siblingMeta}: ${err instanceof Error ? err.message : String(err)}`,
        );
      }
      if (meta && typeof meta === "object" && !Array.isArray(meta)) {
        const hashVal = (meta as Record<string, unknown>).root_hash;
        if (hashVal) {
          rootHash = String(hashVal).trim();
        }
      }
    }
    if (backend === "local" && ref.startsWith("cladefs-snap://")) {
      throw new ExploreError(
        `explore.ts: ${resolved} references ${ref} which requires --backend hotbed`,
      );
    }
    return { rootRef: ref, rootHash, label: `${base}(${ref})` };
  }

  return { rootRef: resolved, rootHash, label: base };
}

export function resolveRootfs(
  args: ExploreArgs,
  backend: "hotbed" | "local",
): { rootRef: string; rootHash: string | null; label: string } {
  const raw = args.rootfs || process.env.FALSIM_ROOTFS;
  if (!raw) {
    throw new ExploreError("explore.ts: no rootfs: pass --rootfs or set FALSIM_ROOTFS");
  }
  const rootHash = args.rootHash || process.env.FALSIM_ROOT_HASH || null;
  return resolveRootfsRef(raw, rootHash, backend, "rootfs");
}

export function resolveHostBRootfs(
  args: ExploreArgs,
  backend: "hotbed" | "local",
): { rootRef: string | null; rootHash: string | null; label: string | null } {
  const raw = args.hostBRootfs || process.env.FALSIM_HOST_B_ROOTFS;
  if (!raw) {
    return { rootRef: null, rootHash: null, label: null };
  }
  const rootHash = args.hostBRootHash || process.env.FALSIM_HOST_B_ROOT_HASH || null;
  return resolveRootfsRef(raw, rootHash, backend, "--host-b-rootfs");
}

/**
 * Extracts unique sorted Falsim probe names (kind == 1) from an ELF64 `falsim_sites` section.
 */
export function extractProbeSitesFromElf(filePath: string): string[] {
  const data = fs.readFileSync(filePath);
  if (
    data.length < 64 ||
    data[0] !== 0x7f ||
    data[1] !== 0x45 ||
    data[2] !== 0x4c ||
    data[3] !== 0x46
  ) {
    throw new ExploreError(`explore.ts: --sites-from ${filePath} is not an ELF binary`);
  }
  const eiClass = data[4];
  const eiData = data[5];
  if (eiClass !== 2 || (eiData !== 1 && eiData !== 2)) {
    throw new ExploreError(`explore.ts: --sites-from ${filePath} must be a 64-bit ELF binary`);
  }
  const le = eiData === 1;
  const readU16 = (off: number) => (le ? data.readUInt16LE(off) : data.readUInt16BE(off));
  const readU32 = (off: number) => (le ? data.readUInt32LE(off) : data.readUInt32BE(off));
  const readU64 = (off: number) => Number(le ? data.readBigUInt64LE(off) : data.readBigUInt64BE(off));

  const shoff = readU64(40);
  const shentsize = readU16(58);
  const shnum = readU16(60);
  const shstrndx = readU16(62);
  if (shoff === 0 || shnum === 0 || shentsize < 64 || shstrndx >= shnum) {
    return [];
  }

  const sectionHdr = (idx: number): { shName: number; shOffset: number; shSize: number } => {
    const off = shoff + idx * shentsize;
    if (off + 64 > data.length) {
      throw new ExploreError(`explore.ts: truncated ELF section header in ${filePath}`);
    }
    return {
      shName: readU32(off),
      shOffset: readU64(off + 24),
      shSize: readU64(off + 32),
    };
  };

  const shstrHdr = sectionHdr(shstrndx);
  const shstr = data.subarray(shstrHdr.shOffset, shstrHdr.shOffset + shstrHdr.shSize);

  const probes = new Set<string>();
  for (let idx = 0; idx < shnum; idx += 1) {
    const { shName, shOffset, shSize } = sectionHdr(idx);
    const end = shstr.indexOf(0, shName);
    const nameStr = shstr.subarray(shName, end === -1 ? shstr.length : end).toString("utf8");
    if (nameStr !== "falsim_sites") {
      continue;
    }
    const sec = data.subarray(shOffset, shOffset + shSize);
    let pos = 0;
    while (pos < sec.length) {
      const nul = sec.indexOf(0, pos);
      if (nul === -1) break;
      const rec = sec.subarray(pos, nul);
      pos = nul + 1;
      if (rec.length >= 2 && rec[0] === 1) {
        probes.add(rec.subarray(1).toString("utf8"));
      }
    }
  }
  return Array.from(probes).sort();
}

/**
 * Parses a Hotbed ManagedArtifact override from JSON or `URL#SHA256` shorthand.
 */
export function parseOverrideArtifact(
  raw: string | null | undefined,
  label: string,
): Record<string, string> | null {
  if (!raw) return null;
  const text = raw.trim();
  if (!text) return null;
  if (text.startsWith("{")) {
    let obj: unknown;
    try {
      obj = JSON.parse(text);
    } catch (err) {
      throw new ExploreError(
        `explore.ts: invalid JSON for ${label}: ${err instanceof Error ? err.message : String(err)}`,
      );
    }
    if (
      !obj ||
      typeof obj !== "object" ||
      Array.isArray(obj) ||
      !String((obj as Record<string, unknown>).sha256 ?? "").trim()
    ) {
      throw new ExploreError(`explore.ts: ${label} JSON must include non-empty 'sha256'`);
    }
    const out: Record<string, string> = {};
    for (const [k, v] of Object.entries(obj as Record<string, unknown>)) {
      if (v !== null && v !== undefined) {
        out[String(k)] = String(v);
      }
    }
    return out;
  }
  const hashIdx = text.lastIndexOf("#");
  if (hashIdx === -1) {
    throw new ExploreError(
      `explore.ts: ${label} must be JSON or URL#SHA256 (got ${JSON.stringify(raw)})`,
    );
  }
  const url = text.slice(0, hashIdx).trim();
  const sha = text.slice(hashIdx + 1).trim().toLowerCase();
  if (!url || !/^[0-9a-f]{64}$/.test(sha)) {
    throw new ExploreError(
      `explore.ts: ${label} requires a valid URL and 64-hex SHA-256 (got ${JSON.stringify(raw)})`,
    );
  }
  return { url, sha256: sha };
}

interface NodeSpecInput {
  name: string;
  command: string[];
  ip: string;
  role: string;
  root: string;
  rootHash?: string | null;
  memMib?: number | null;
  diskMib?: number | null;
  diskMount?: string | null;
  nestedKvm?: boolean;
  clockSkewMs?: number;
  clockDriftPpm?: number;
  files?: Record<string, string>;
  env?: Record<string, string>;
}

function makeNodeSpec(opts: NodeSpecInput): NodeSpec {
  const envEntries = Object.entries(opts.env ?? {})
    .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
    .map(([k, v]) => `${k}=${v}`);
  const fileEntries = Object.entries(opts.files ?? {})
    .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
    .map(([p, c]) => ({ path: p, contents: c }));

  const node: NodeSpec = {
    name: opts.name,
    ip: opts.ip,
    role: opts.role,
    root: opts.root,
    command: [...opts.command],
    env: envEntries,
    files: fileEntries,
  };
  if (opts.rootHash) node.root_hash = opts.rootHash;
  if (opts.memMib !== undefined && opts.memMib !== null) node.mem_mib = opts.memMib;
  if (opts.diskMib !== undefined && opts.diskMib !== null) node.disk_mib = opts.diskMib;
  if (opts.diskMount !== undefined && opts.diskMount !== null) node.disk_mount = opts.diskMount;
  if (opts.nestedKvm) node.nested_kvm = true;
  if (opts.clockSkewMs) node.clock_skew_ms = opts.clockSkewMs;
  if (opts.clockDriftPpm) node.clock_drift_ppm = opts.clockDriftPpm;
  return node;
}

export function parseSancovSelection(raw: string): [string, string[] | null] {
  const spec = raw.trim();
  const lower = spec.toLowerCase();
  if (["all", "services", "service", "hosts", "none"].includes(lower)) {
    return [lower === "service" ? "services" : lower, null];
  }
  const nodes = spec
    .split(",")
    .map((part) => part.trim())
    .filter(Boolean);
  if (nodes.length === 0) {
    throw new RangeError(
      `invalid --sancov-nodes ${JSON.stringify(raw)}: expected comma-separated node names or 'all'|'services'|'hosts'|'none'`,
    );
  }
  return ["all", nodes];
}

export function resolveSancovSelection(
  raw: string,
  spec: ClusterSpec,
): [string, string[] | null] {
  const [sancovFilter, sancovNodes] = parseSancovSelection(raw);
  if (sancovFilter === "hosts") {
    const hostNames = (spec.nodes ?? [])
      .map((node) => node.name)
      .filter((name) => name === "vm-host" || name.startsWith("host-"));
    if (hostNames.length === 0) {
      return ["services", null];
    }
    return ["all", hostNames];
  }
  return [sancovFilter, sancovNodes];
}

export function peerTlsFiles(): Record<string, string> {
  return {
    "/tmp/peer-tls/ca.crt": fs.readFileSync(path.join(PEER_TLS_DIR, "ca.crt"), "utf8"),
    "/tmp/peer-tls/peer.crt": fs.readFileSync(path.join(PEER_TLS_DIR, "peer.crt"), "utf8"),
    "/tmp/peer-tls/peer.key": fs.readFileSync(path.join(PEER_TLS_DIR, "peer.key"), "utf8"),
  };
}

export function guestScript(name: string): string {
  return fs.readFileSync(path.join(GUEST_DIR, name), "utf8");
}

export function configureLocalEnv(args: ExploreArgs): void {
  const falsimBin = artifact(args.falsimBin, "FALSIM_BIN", "Falsim binary");
  const kernel = artifact(args.kernel, "FALSIM_KERNEL", "guest kernel");
  const initrd = artifact(args.initrd, "FALSIM_INITRD", "guest initrd");
  process.env.FALSIM_BIN = falsimBin;
  process.env.FALSIM_KERNEL = kernel;
  process.env.FALSIM_INITRD = initrd;
}

export function buildVmClusterSpec(
  args: ExploreArgs,
  rootRef: string,
  rootHash: string | null = null,
  rootLabel: string | null = null,
): ClusterSpec {
  const rounds = args.vmRounds;
  if (args.warmMs !== null) {
    throw new RangeError(
      `--warm-ms: ${args.suite}'s branches fork once its disk is formatted, at a signal`,
    );
  }
  if (args.noBuggify) {
    throw new RangeError(
      `--no-buggify: ${args.suite} draws its steps and its kills through BUGGIFY`,
    );
  }
  const maxVirtualMs = args.maxVirtualMs !== null ? args.maxVirtualMs : 20_000;
  console.log(
    `=== cladefs-explore-${args.suite} (rootfs=${rootLabel || rootRef}, rounds=${rounds}, ` +
      `steps=${args.vmSteps}, vcpus=${args.vmVcpus}, max_virtual_ms=${maxVirtualMs}, ` +
      `mem_mib=${args.vmHostMemMib}) ===`,
  );
  const spec: ClusterSpec = {
    name: `cladefs-explore-${args.suite}`,
    mem_mib: args.vmHostMemMib,
    stop_when: "driver",
    max_virtual_ms: maxVirtualMs,
    network: {},
    nodes: [
      makeNodeSpec({
        name: "vm-host",
        command: ["/bin/sh", "/tmp/vm_host.sh"],
        ip: "10.0.0.2",
        role: "driver",
        root: rootRef,
        rootHash,
        diskMib: args.vmHostDiskMib,
        diskMount: "/data",
        nestedKvm: true,
        files: { "/tmp/vm_host.sh": guestScript("vm_host.sh") },
        env: {
          VM_ROUNDS: String(rounds),
          VM_STEPS: String(args.vmSteps),
          VM_VCPUS: String(args.vmVcpus),
        },
      }),
    ],
  };
  if (args.schedFuzzPpm > 0) {
    spec.sched_fuzz_ppm = args.schedFuzzPpm;
  }
  return spec;
}

export function buildVmHandoverClusterSpec(
  args: ExploreArgs,
  rootRef: string,
  rootHash: string | null = null,
  rootLabel: string | null = null,
  hostBRootRef: string | null = null,
  hostBRootHash: string | null = null,
): ClusterSpec {
  if (args.warmMs !== null) {
    throw new RangeError(
      `--warm-ms: ${args.suite}'s branches fork once its disk is formatted, at a signal`,
    );
  }
  if (args.noBuggify) {
    throw new RangeError(
      `--no-buggify: ${args.suite} draws its steps and its kills through BUGGIFY`,
    );
  }
  const rounds = args.vmRounds === 3 ? Math.min(args.vmRounds, 2) : args.vmRounds;
  const steps = args.vmSteps === 24 ? Math.min(args.vmSteps, 12) : args.vmSteps;
  const maxVirtualMs = Math.max(args.maxVirtualMs ?? 0, 30_000);
  console.log(
    `=== cladefs-explore-${args.suite} (rootfs=${rootLabel || rootRef}, rounds=${rounds}, ` +
      `steps=${steps}, vcpus=${args.vmVcpus}, max_virtual_ms=${maxVirtualMs}, ` +
      `mem_mib=${args.vmHostMemMib}) ===`,
  );
  const nemesis: NemesisSpec = {
    tick_ms: Math.max(args.tickMs, 250),
    partition_prob_ppm: Math.trunc(args.partitionPpm / 2),
    asymmetric_partition_prob_ppm: Math.trunc(args.asymmetricPartitionPpm / 2),
    clog_prob_ppm: Math.trunc(args.clogPpm / 2),
    heal_prob_ppm: Math.max(args.healPpm, 500_000),
    pause_prob_ppm: Math.trunc(args.pausePpm / 2),
    clock_step_prob_ppm: Math.trunc(args.clockStepPpm / 2),
    max_clock_step_ms: args.maxClockStepMs,
    clock_drift_prob_ppm: Math.trunc(args.clockDriftChangePpm / 2),
    max_clock_drift_ppm: args.maxClockDriftPpm,
    crash_prob_ppm: 0,
    restart_prob_ppm: args.restartPpm,
    replace_prob_ppm: 0,
    disk_stall_prob_ppm: Math.trunc(args.diskStallPpm / 2),
    max_disk_stall_ms: args.maxDiskStallMs,
    disk_error_prob_ppm: 0,
    max_disk_error_ms: args.maxDiskErrorMs,
    disk_error_io_ppm: args.diskErrorIoPpm,
    max_crashed: 0,
    protect_nodes: ["driver", "bucket"],
  };
  const tlsFiles = peerTlsFiles();
  const caPem = tlsFiles["/tmp/peer-tls/ca.crt"];
  const nodes: NodeSpec[] = [
    makeNodeSpec({
      name: "bucket",
      command: ["/bin/sh", "/tmp/bucket.sh"],
      ip: "10.0.0.1",
      role: "service",
      root: rootRef,
      rootHash,
      memMib: args.bucketMemMib,
      diskMib: args.bucketDiskMib,
      diskMount: "/data",
      files: { "/tmp/bucket.sh": guestScript("bucket.sh"), "/tmp/ca.pem": caPem },
      env: { S3_FAULTS: args.noS3Faults ? "0" : "1", S3_NO_SYNC: "1" },
    }),
  ];
  const hostScript = guestScript("host_explore.sh");
  const hosts: Array<[string, string, string]> = [
    ["host-a", "10.0.0.2", "1"],
    ["host-b", "10.0.0.3", "1"],
  ];
  hosts.forEach(([name, ip, token], idx) => {
    const files: Record<string, string> = {
      ...tlsFiles,
      "/tmp/host_explore.sh": hostScript,
      "/tmp/ca.pem": caPem,
    };
    nodes.push(
      makeNodeSpec({
        name,
        command: ["/bin/sh", "/tmp/host_explore.sh"],
        ip,
        role: "service",
        root: idx === 1 && hostBRootRef ? hostBRootRef : rootRef,
        rootHash: idx === 1 && hostBRootRef ? hostBRootHash : rootHash,
        memMib: args.vmHostMemMib,
        diskMib: args.vmHostDiskMib,
        diskMount: "/data",
        nestedKvm: true,
        clockSkewMs: idx === 1 ? args.clockSkewMs : 0,
        clockDriftPpm: idx === 1 ? args.clockDriftPpm : 0,
        files,
        env: {
          NODE_NAME: name,
          CLADEFSD_TOKEN: token,
          CLADEFSD_PEER_ADDRESS: `${ip}:7000`,
          CLADEFSD_PEERS: "10.0.0.2:7000,10.0.0.3:7000",
          CLADEFSD_PEER_TLS: "/tmp/peer-tls",
        },
      }),
    );
  });
  nodes.push(
    makeNodeSpec({
      name: "driver",
      command: ["/bin/sh", "/tmp/vm_handover_driver.sh"],
      ip: "10.0.0.10",
      role: "driver",
      root: rootRef,
      rootHash,
      memMib: 128,
      files: { "/tmp/vm_handover_driver.sh": guestScript("vm_handover_driver.sh") },
      env: {
        VM_ROUNDS: String(rounds),
        VM_STEPS: String(steps),
        VM_VCPUS: String(args.vmVcpus),
      },
    }),
  );
  const spec: ClusterSpec = {
    name: `cladefs-explore-${args.suite}`,
    mem_mib: 256,
    stop_when: "driver",
    max_virtual_ms: maxVirtualMs,
    network: {
      latency_us: 500,
      jitter_us: 300,
      drop_ppm: args.dropPpm,
      duplicate_ppm: args.duplicatePpm,
    },
    nemesis,
    nodes,
  };
  if (args.schedFuzzPpm > 0) {
    spec.sched_fuzz_ppm = args.schedFuzzPpm;
  }
  return spec;
}

/**
 * Declarative `ClusterSpecFile` object for the suite and where exploration forks its branches.
 *
 * Shared verbatim by both the Hotbed L0 bridge and the local Falsim TS SDK backend so the two
 * paths can never drift.
 */
export function buildClusterSpec(
  args: ExploreArgs,
  rootRef: string,
  opts: {
    rootHash?: string | null;
    rootLabel?: string | null;
    hostBRootRef?: string | null;
    hostBRootHash?: string | null;
  } = {},
): { spec: ClusterSpec; forkAt: ForkAt } {
  const rootHash = opts.rootHash ?? null;
  const rootLabel = opts.rootLabel ?? null;
  const hostBRootRef = opts.hostBRootRef ?? null;
  const hostBRootHash = opts.hostBRootHash ?? null;

  if (args.suite === "vm_crash") {
    return {
      spec: buildVmClusterSpec(args, rootRef, rootHash, rootLabel),
      forkAt: { warm_until_signal: "setup_complete" },
    };
  }
  if (args.suite === "vm_handover") {
    return {
      spec: buildVmHandoverClusterSpec(
        args,
        rootRef,
        rootHash,
        rootLabel,
        hostBRootRef,
        hostBRootHash,
      ),
      forkAt: { warm_until_signal: "setup_complete" },
    };
  }

  // Auto-enable topology/runtime flags required by specialized suites so every suite works with
  // just `--suite NAME`.
  const multiBucket = args.multiBucket || args.suite === "multibucket";
  const twoBucketNodes = args.twoBucketNodes || args.suite === "two_bucket_outage";
  const tomlJbod = args.tomlJbod || args.suite === "toml_jbod" || args.suite === "storage_chaos";
  const kmsFile = args.kmsFile || args.suite === "kms_rotate" || args.suite === "multibucket";
  const bucketAgent = args.bucketAgent || args.suite === "tamper_fuzz";
  // cladefsd's most_connections() = (nofile - nofile/4) / cell_open_files() (212), so < 284
  // intentionally serves 0 connections; 568 allows 2 connections under tight FD pressure.
  const nofile = args.nofile ? args.nofile : args.suite === "crash_emfile" ? 568 : 0;

  if (args.colocateDriver && !args.protectBucket) {
    throw new RangeError("--colocate-driver cannot be combined with --no-protect-bucket");
  }

  const protect = ["driver"];
  if (args.protectBucket) {
    if (!args.colocateDriver) {
      protect.push("bucket");
    }
    if (twoBucketNodes) {
      protect.push("bucket-b");
    }
  }
  const nemesis: NemesisSpec = {
    tick_ms: args.tickMs,
    partition_prob_ppm: args.partitionPpm,
    asymmetric_partition_prob_ppm: args.asymmetricPartitionPpm,
    clog_prob_ppm: args.clogPpm,
    heal_prob_ppm: args.healPpm,
    pause_prob_ppm: args.pausePpm,
    clock_step_prob_ppm: args.clockStepPpm,
    max_clock_step_ms: args.maxClockStepMs,
    clock_drift_prob_ppm: args.clockDriftChangePpm,
    max_clock_drift_ppm: args.maxClockDriftPpm,
    crash_prob_ppm: args.crashPpm,
    restart_prob_ppm: args.restartPpm,
    replace_prob_ppm: args.replacePpm,
    disk_stall_prob_ppm: args.diskStallPpm,
    max_disk_stall_ms: args.maxDiskStallMs,
    disk_error_prob_ppm: args.diskErrorPpm,
    max_disk_error_ms: args.maxDiskErrorMs,
    disk_error_io_ppm: args.diskErrorIoPpm,
    max_crashed: 1,
    protect_nodes: protect,
  };

  const tlsFiles = peerTlsFiles();
  const caPem = tlsFiles["/tmp/peer-tls/ca.crt"];
  const bucketScript = guestScript("bucket.sh");
  const hostScript = guestScript("host_explore.sh");
  const driverScript = guestScript("driver_explore.sh");

  const chaosClientSuite = CHAOS_CLIENT_SUITES.has(args.suite);
  const onlineSweep = args.suite === "online_sweep";
  const k8sRollingChurn = args.suite === "k8s_rolling_churn";
  const s3Faults = !args.noS3Faults;
  const fastDriver = args.fastDriver === null ? chaosClientSuite : args.fastDriver;
  const runAudit = args.audit === null ? chaosClientSuite : args.audit;
  const budgetMs =
    args.budgetMs !== null
      ? args.budgetMs
      : onlineSweep || k8sRollingChurn
        ? 5000
        : fastDriver
          ? 1500
          : 2000;
  const maxVirtualMs =
    args.maxVirtualMs !== null
      ? args.maxVirtualMs
      : onlineSweep || k8sRollingChurn
        ? 35_000
        : 20_000;
  const useSetupSignal = args.warmMs === null;
  const forkAt: ForkAt = useSetupSignal
    ? { warm_until_signal: "setup_complete" }
    : { warm_ms: args.warmMs! };
  const workers = args.workers !== null ? args.workers : 4;

  const hostMemMib =
    args.hostMemMib !== null
      ? args.hostMemMib
      : args.sancovNodes.trim().toLowerCase() !== "none"
        ? 384
        : 256;
  const bucketMemMib = args.bucketMemMib;
  const bucketDiskMib = args.bucketDiskMib;
  const driverMemMib =
    args.driverMemMib !== null
      ? args.driverMemMib
      : args.colocateDriver
        ? Math.max(160, bucketMemMib + 32)
        : 128;

  const clusterName = `cladefs-explore-${args.suite}`;
  const warmDesc = useSetupSignal ? "signal:setup_complete" : `warm_ms=${args.warmMs}`;
  console.log(
    `=== ${clusterName} (rootfs=${rootLabel || rootRef}, ops=${args.ops}, ${warmDesc}, ` +
      `max_virtual_ms=${maxVirtualMs}, s3_faults=${s3Faults}, fast_driver=${fastDriver}, ` +
      `colocate_driver=${args.colocateDriver}, workers=${workers}, budget_ms=${budgetMs}, ` +
      `clock_skew_ms=${args.clockSkewMs}, drop_ppm=${args.dropPpm}, ` +
      `mem_mib=host:${hostMemMib}/bucket:${bucketMemMib}/driver:${driverMemMib}, ` +
      `disk_mib=host:${args.hostDiskMib}/bucket:${bucketDiskMib}, audit=${runAudit}) ===`,
  );

  const bucketEnv: Record<string, string> = {
    S3_FAULTS: s3Faults ? "1" : "0",
    // Skip per-PUT/DELETE ext4 fsyncs when the bucket VM is protected from nemesis crashes;
    // keeps atomic temp+rename on /data/s3 without dirtying extra guest RAM pages.
    S3_NO_SYNC: args.protectBucket ? "1" : "0",
  };
  if (onlineSweep) bucketEnv.BUCKET_STORAGE = "14";
  if (multiBucket) bucketEnv.EXTRA_BUCKETS = "cladefs-extra";
  if (bucketAgent) bucketEnv.BUCKET_AGENT = "1";

  const nodes: NodeSpec[] = [];
  if (twoBucketNodes) {
    bucketEnv.REMOTE_BUCKET_SPEC = "cladefs-b@10.0.0.4:9000";
    bucketEnv.CLADEFSD_BUCKET_1_AWS_ENDPOINT = "http://10.0.0.1:9000";
    bucketEnv.CLADEFSD_BUCKET_2_AWS_ENDPOINT = "http://10.0.0.4:9000";
    nodes.push(
      makeNodeSpec({
        name: "bucket-b",
        command: ["/bin/sh", "/tmp/bucket.sh"],
        ip: "10.0.0.4",
        role: "service",
        root: rootRef,
        rootHash,
        memMib: bucketMemMib,
        diskMib: bucketDiskMib,
        diskMount: "/data",
        files: { "/tmp/bucket.sh": bucketScript, "/tmp/ca.pem": caPem },
        env: {
          BUCKET_IP: "10.0.0.4",
          BUCKET_NAME: "cladefs-b",
          BUCKET_ROLE: "secondary",
          S3_FAULTS: bucketEnv.S3_FAULTS,
          S3_NO_SYNC: bucketEnv.S3_NO_SYNC,
        },
      }),
    );
  }
  if (!args.colocateDriver) {
    nodes.push(
      makeNodeSpec({
        name: "bucket",
        command: ["/bin/sh", "/tmp/bucket.sh"],
        ip: "10.0.0.1",
        role: "service",
        root: rootRef,
        rootHash,
        memMib: bucketMemMib,
        diskMib: bucketDiskMib,
        diskMount: "/data",
        files: { "/tmp/bucket.sh": bucketScript, "/tmp/ca.pem": caPem },
        env: bucketEnv,
      }),
    );
  }

  const pressure = args.pressure || args.suite === "pressure_reclaim_gc";
  const hostDefs: Array<[string, string, string, string]> = [
    ["host-a", "10.0.0.2", "1", "zone-a"],
    ["host-b", "10.0.0.3", "1", "zone-b"],
  ];
  if (k8sRollingChurn) {
    hostDefs.push(["host-c", twoBucketNodes ? "10.0.0.5" : "10.0.0.4", "1", "zone-c"]);
  }
  const staticPeers = k8sRollingChurn
    ? ""
    : hostDefs.map(([, ip]) => `${ip}:7000`).join(",");

  hostDefs.forEach(([name, ip, token, zone], idx) => {
    const files: Record<string, string> = {
      ...tlsFiles,
      "/tmp/host_explore.sh": hostScript,
      "/tmp/ca.pem": caPem,
    };
    const envMap: Record<string, string> = {
      NODE_NAME: name,
      CLADEFSD_TOKEN: token,
      CLADEFSD_PEER_ADDRESS: `${ip}:7000`,
      CLADEFSD_PEERS: staticPeers,
      CLADEFSD_PEER_TLS: "/tmp/peer-tls",
    };
    if (k8sRollingChurn) envMap.CLADEFSD_ZONE = zone;
    if (nofile) envMap.CLADEFSD_NOFILE = String(nofile);
    if (args.liveGc || pressure || onlineSweep || k8sRollingChurn) {
      envMap.CLADEFS_LIVE_GC = "1";
    }
    if (onlineSweep) envMap.CLADEFSD_EVENTS_POLL_MS = "200";
    if (tomlJbod || pressure) envMap.CLADEFSD_USE_TOML = "1";
    if (pressure) {
      envMap.DAEMON_MEM_BYTES = "16777216";
      envMap.CLADEFSD_PART_CACHE_BYTES = "1048576";
      envMap.CLADEFS_DISK_PRIVATE_BYTES = "8192";
      envMap.CLADEFS_RSS_SCAN_MS = "25";
      envMap.CLADEFSD_JBOD_CAP_MIB = "24";
    }
    if (twoBucketNodes) {
      envMap.CLADEFSD_BUCKET_1_AWS_ENDPOINT = "http://10.0.0.1:9000";
      envMap.CLADEFSD_BUCKET_2_AWS_ENDPOINT = "http://10.0.0.4:9000";
      if (idx === 1) {
        envMap.CLADEFSD_BUCKET = "s3://cladefs-b";
        envMap.AWS_ENDPOINT = "http://10.0.0.4:9000";
        envMap.CLADEFSD_INIT_ENDPOINT = "10.0.0.4:9000";
        envMap.CLADEFSD_INIT_BUCKET = "cladefs-b";
      }
    } else if (multiBucket && idx === 1) {
      envMap.CLADEFSD_BUCKET = "s3://cladefs-extra";
    }
    if (kmsFile) {
      envMap.CLADEFS_MASTER_KEY_FILE = "/data/master.keys";
      envMap.CLADEFS_MASTER_KEY_INIT =
        "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20";
    }
    nodes.push(
      makeNodeSpec({
        name,
        command: ["/bin/sh", "/tmp/host_explore.sh"],
        ip,
        role: "service",
        root: idx === 1 && hostBRootRef ? hostBRootRef : rootRef,
        rootHash: idx === 1 && hostBRootRef ? hostBRootHash : rootHash,
        memMib: hostMemMib,
        diskMib: args.hostDiskMib,
        diskMount: "/data",
        clockSkewMs: idx === 1 ? args.clockSkewMs : 0,
        clockDriftPpm: idx === 1 ? args.clockDriftPpm : 0,
        files,
        env: envMap,
      }),
    );
  });

  const driverEnv: Record<string, string> = {
    CHAOS_OPS: String(args.ops),
    CHAOS_SUITE: args.suite,
    SIGNAL_SETUP_COMPLETE: useSetupSignal ? "1" : "0",
    CHAOS_HOST_IPS: hostDefs.map(([, ip]) => ip).join(" "),
  };
  if (k8sRollingChurn) {
    driverEnv.CHAOS_ZONES = hostDefs.map(([, , , zone]) => zone).join(",");
  }
  if (fastDriver) {
    driverEnv.FAST_DRIVER = "1";
    driverEnv.CHAOS_WORKERS = String(workers);
    driverEnv.CHAOS_BUDGET_MS = String(budgetMs);
  } else if (args.budgetMs !== null) {
    driverEnv.CHAOS_BUDGET_MS = String(budgetMs);
  }
  if (runAudit) {
    driverEnv.RUN_AUDIT = "1";
    driverEnv.CHAOS_AUDIT_DRAIN_MS = String(args.auditDrainMs);
  }

  if (args.colocateDriver) {
    const colocatedEnv: Record<string, string> = { ...bucketEnv, ...driverEnv };
    nodes.push(
      makeNodeSpec({
        name: "driver",
        command: ["/bin/sh", "/tmp/colocated_bucket_driver.sh"],
        ip: "10.0.0.1",
        role: "driver",
        root: rootRef,
        rootHash,
        memMib: driverMemMib,
        diskMib: bucketDiskMib,
        diskMount: "/data",
        files: {
          "/tmp/bucket.sh": bucketScript,
          "/tmp/driver_explore.sh": driverScript,
          "/tmp/colocated_bucket_driver.sh": guestScript("colocated_bucket_driver.sh"),
          "/tmp/ca.pem": caPem,
        },
        env: colocatedEnv,
      }),
    );
  } else {
    nodes.push(
      makeNodeSpec({
        name: "driver",
        command: ["/bin/sh", "/tmp/driver_explore.sh"],
        ip: "10.0.0.10",
        role: "driver",
        root: rootRef,
        rootHash,
        memMib: driverMemMib,
        files: { "/tmp/driver_explore.sh": driverScript, "/tmp/ca.pem": caPem },
        env: driverEnv,
      }),
    );
  }

  const spec: ClusterSpec = {
    name: clusterName,
    mem_mib: 256,
    stop_when: "driver",
    max_virtual_ms: maxVirtualMs,
    network: {
      latency_us: 500,
      jitter_us: 300,
      drop_ppm: args.dropPpm,
      duplicate_ppm: args.duplicatePpm,
    },
    nemesis,
    nodes,
  };
  if (args.schedFuzzPpm > 0) {
    spec.sched_fuzz_ppm = args.schedFuzzPpm;
  }
  return { spec, forkAt };
}

/**
 * Dynamically loads the Falsim TypeScript SDK (`Cluster`, `DiskFaults`).
 *
 * Resolves `FALSIM_TS_SDK` (explicit path to `sdk/ts/sdk/dist/index.js` or `npm/falsim/sdk/host/index.js`)
 * first, then falls back to importing the `"falsim"` package from Node's module resolution.
 */
export async function loadFalsimSdk(): Promise<FalsimSdkModule> {
  const explicit = process.env.FALSIM_TS_SDK?.trim();
  const specifier = explicit ? pathToFileURL(path.resolve(expandUser(explicit))).href : "falsim";
  let mod: Record<string, unknown>;
  try {
    mod = (await import(specifier)) as Record<string, unknown>;
  } catch (err) {
    throw new ExploreError(
      `explore.ts: failed to load Falsim TypeScript SDK from ${JSON.stringify(explicit || "falsim")}: ` +
        `${err instanceof Error ? err.message : String(err)} ` +
        "(set FALSIM_TS_SDK=/path/to/sdk/ts/sdk/dist/index.js or run via tools/falsim/run_kvm_explore.sh)",
    );
  }
  if (typeof mod.Cluster !== "function" || typeof mod.DiskFaults !== "function") {
    throw new ExploreError(
      `explore.ts: Falsim TypeScript SDK at ${JSON.stringify(explicit || "falsim")} does not export Cluster and DiskFaults`,
    );
  }
  return mod as unknown as FalsimSdkModule;
}

/**
 * Instantiates a local Falsim TS SDK `Cluster` from a declarative `ClusterSpec`.
 */
export function clusterFromSpec(
  sdk: FalsimSdkModule,
  spec: ClusterSpec,
  clusterOpts: Record<string, unknown> = {},
): FalsimClusterLike {
  const net = spec.network ?? {};
  const opts: Record<string, unknown> = {
    name: spec.name,
    memMib: spec.mem_mib ?? 256,
    stopWhen: spec.stop_when ?? "driver",
    maxVirtualMs: spec.max_virtual_ms,
    epoch: EPOCH_NOV_2026,
  };
  if (net.latency_us !== undefined) opts.latencyUs = net.latency_us;
  if (net.jitter_us !== undefined) opts.jitterUs = net.jitter_us;
  if (net.drop_ppm !== undefined) opts.dropPpm = net.drop_ppm;
  if (net.duplicate_ppm !== undefined) opts.duplicatePpm = net.duplicate_ppm;
  if (spec.nemesis !== undefined) opts.nemesis = spec.nemesis;
  if (spec.sched_fuzz_ppm) opts.schedFuzzPpm = Math.trunc(spec.sched_fuzz_ppm);
  Object.assign(opts, clusterOpts);

  const cluster = new sdk.Cluster(opts);
  for (const node of spec.nodes) {
    const envDict: Record<string, string> = {};
    for (const item of node.env ?? []) {
      const eq = item.indexOf("=");
      if (eq >= 0) {
        envDict[item.slice(0, eq)] = item.slice(eq + 1);
      } else {
        envDict[item] = "";
      }
    }
    const filesDict: Record<string, string> = {};
    for (const f of node.files ?? []) {
      filesDict[f.path] = f.contents;
    }
    const nodeOpts: Record<string, unknown> = {
      ip: node.ip,
      role: node.role ?? "service",
      root: node.root,
      files: filesDict,
      env: envDict,
    };
    if (node.root_hash !== undefined) nodeOpts.rootHash = node.root_hash;
    if (node.mem_mib !== undefined) nodeOpts.memMib = node.mem_mib;
    if (node.disk_mib !== undefined) nodeOpts.diskMib = node.disk_mib;
    if (node.disk_mount !== undefined) nodeOpts.diskMount = node.disk_mount;
    if (node.nested_kvm !== undefined) nodeOpts.nestedKvm = node.nested_kvm;
    if (node.clock_skew_ms !== undefined) nodeOpts.clockSkewMs = node.clock_skew_ms;
    if (node.clock_drift_ppm !== undefined) nodeOpts.clockDriftPpm = node.clock_drift_ppm;
    cluster.addNode(node.name, node.command, nodeOpts);
  }
  return cluster;
}

/**
 * Builds the `options` JSON object for Hotbed's `POST $HOTBED_FALSIM_URL/explore`.
 */
export function buildExploreOptions(
  args: ExploreArgs,
  forkAt: ForkAt,
  sancovFilter: string,
  sancovNodes: string[] | null,
  triggerProbes: readonly string[] | null = null,
): Record<string, unknown> {
  const opts: Record<string, unknown> = {
    mode: args.mode,
    branches: args.branches,
    sample_ms: args.sampleMs,
    edge_buckets: args.edgeBuckets,
    sancov: sancovFilter,
    seed: args.seed,
    jobs: args.jobs,
    epoch: EPOCH_NOV_2026,
    nemesis_enabled: !args.noNemesis,
    buggify: !args.noBuggify,
    all: args.runAll,
    strict_properties: args.strictProperties,
    edge_pause_ppm: args.edgePausePpm,
    edge_pause_mode: args.edgePauseMode,
    record_failure: true,
    record_max_groups: args.recordMaxGroups,
    minimize: args.minimize,
    ...forkAt,
  };
  if (args.schedFuzzPpm > 0) {
    opts.sched_fuzz_ppm = args.schedFuzzPpm;
  }
  if (triggerProbes && triggerProbes.length > 0) {
    opts.trigger_probes = [...triggerProbes];
  }
  if (args.timeBudgetS) {
    opts.time_budget_ms = args.timeBudgetS * 1000;
  }
  if (sancovNodes && sancovNodes.length > 0) {
    opts.sancov_nodes = [...sancovNodes];
  }
  if (args.diskFaults) {
    const df: Record<string, number | boolean> = {
      read_latency_us: args.diskReadLatencyUs,
      write_latency_us: args.diskWriteLatencyUs,
      flush_latency_us: args.diskFlushLatencyUs,
      jitter_us: args.diskJitterUs,
      torn_write_on_crash_ppm: args.tornPpm,
      partial_flush_on_crash_ppm: args.partialFlushPpm,
      io_error_ppm: args.ioErrorPpm,
    };
    if (args.diskArmAfterMount) df.arm_after_mount = true;
    if (args.diskFailWritesOnly) df.fail_writes_only = true;
    opts.disk_faults = df;
  }
  if (args.runAll) {
    opts.max_failure_groups = args.maxFailureGroups;
  }
  if (args.minimize) {
    opts.minimize_max_trials = args.minimizeMaxTrials;
    opts.minimize_budget_ms = args.minimizeBudgetMs;
  }
  if (args.wallTimeoutS) {
    opts.wall_timeout_ms = args.wallTimeoutS * 1000;
  }
  return opts;
}

function buildOverridePayload(args: ExploreArgs): Record<string, Record<string, string>> | null {
  const falsimOv = parseOverrideArtifact(
    args.overrideFalsim || process.env.FALSIM_OVERRIDE_FALSIM,
    "--override-falsim",
  );
  const kernelOv = parseOverrideArtifact(
    args.overrideKernel || process.env.FALSIM_OVERRIDE_KERNEL,
    "--override-kernel",
  );
  const initrdOv = parseOverrideArtifact(
    args.overrideInitrd || process.env.FALSIM_OVERRIDE_INITRD,
    "--override-initrd",
  );
  const ov: Record<string, Record<string, string>> = {};
  if (falsimOv) ov.falsim = falsimOv;
  if (kernelOv) ov.kernel = kernelOv;
  if (initrdOv) ov.initrd = initrdOv;
  return Object.keys(ov).length > 0 ? ov : null;
}

function requestRaw(
  rawUrl: string,
  opts: {
    method: "GET" | "POST";
    headers?: Record<string, string>;
    body?: Buffer;
    timeoutMs?: number;
  },
): Promise<{ status: number; body: Buffer }> {
  return new Promise((resolve, reject) => {
    const parsed = new URL(rawUrl);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      reject(new Error(`invalid URL: ${JSON.stringify(rawUrl)}`));
      return;
    }
    const transport = parsed.protocol === "https:" ? https : http;
    const req = transport.request(
      parsed,
      {
        method: opts.method,
        headers: opts.headers,
        timeout: opts.timeoutMs,
      },
      (res) => {
        const chunks: Buffer[] = [];
        res.on("data", (chunk: Buffer) => chunks.push(chunk));
        res.on("end", () => {
          resolve({ status: res.statusCode ?? 0, body: Buffer.concat(chunks) });
        });
        res.on("error", reject);
      },
    );
    req.on("timeout", () => {
      req.destroy(new Error(`request to ${rawUrl} timed out`));
    });
    req.on("error", reject);
    if (opts.body) {
      req.write(opts.body);
    }
    req.end();
  });
}

async function emitHotbedProgress(status: string, percent: number | null = null): Promise<void> {
  const url = process.env.HOTBED_PROGRESS_URL;
  if (!url) return;
  const bodyObj: Record<string, unknown> = { status };
  if (percent !== null) {
    bodyObj.percent = Math.max(0, Math.min(100, Math.trunc(percent)));
  }
  const body = Buffer.from(JSON.stringify(bodyObj), "utf8");
  try {
    await requestRaw(url, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        "Content-Length": String(body.length),
      },
      body,
      timeoutMs: 2000,
    });
  } catch {
    // Progress updates are purely advisory; never fail exploration if telemetry drops.
  }
}

async function downloadBridgeArtifact(
  bridgeUrl: string,
  runId: string,
  name: string,
  destPath: string,
  timeoutMs = 300_000,
): Promise<void> {
  const url =
    `${bridgeUrl.replace(/\/+$/, "")}/runs/${encodeURIComponent(runId)}/artifacts/${encodeURIComponent(name)}`;
  const { status, body } = await requestRaw(url, { method: "GET", timeoutMs });
  if (status < 200 || status >= 300) {
    throw new Error(
      `download artifact ${name} for run ${runId} failed (HTTP ${status}): ${body.toString("utf8").trim()}`,
    );
  }
  fs.mkdirSync(path.dirname(destPath), { recursive: true });
  fs.writeFileSync(destPath, body);
}

function streamHotbedBridge(
  bridgeUrl: string,
  endpoint: string,
  payload: Record<string, unknown>,
  suite: string,
  budgetS: number | null,
): Promise<{
  runId: string;
  report: Record<string, unknown>;
  artifacts: Record<string, string>;
}> {
  return new Promise((resolve, reject) => {
    const url = `${bridgeUrl.replace(/\/+$/, "")}/${endpoint.replace(/^\/+/, "")}`;
    const parsed = new URL(url);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      reject(new Error(`invalid URL: ${JSON.stringify(url)}`));
      return;
    }
    const body = Buffer.from(JSON.stringify(payload), "utf8");
    const transport = parsed.protocol === "https:" ? https : http;
    const req = transport.request(
      parsed,
      {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "Content-Length": String(body.length),
        },
      },
      (res) => {
        const status = res.statusCode ?? 0;
        if (status < 200 || status >= 300) {
          const chunks: Buffer[] = [];
          res.on("data", (chunk: Buffer) => chunks.push(chunk));
          res.on("end", () => {
            let errBody = Buffer.concat(chunks).toString("utf8").trim();
            try {
              const errJson = JSON.parse(errBody) as Record<string, unknown>;
              if (errJson && typeof errJson === "object" && errJson.error) {
                errBody = String(errJson.error);
              }
            } catch {
              // Keep raw body text.
            }
            reject(new Error(`Hotbed Falsim /${endpoint} failed (HTTP ${status}): ${errBody}`));
          });
          res.on("error", reject);
          return;
        }

        let runId = "";
        let lastLogMs = 0;
        let buffer = "";
        let settled = false;

        const handleLine = (rawLine: string) => {
          if (settled) return;
          const line = rawLine.trim();
          if (!line) return;
          let event: Record<string, unknown>;
          try {
            event = JSON.parse(line) as Record<string, unknown>;
          } catch (err) {
            settled = true;
            req.destroy();
            reject(err);
            return;
          }
          const evType = event.type;
          if (evType === "started") {
            runId = String(event.run_id ?? "");
            const shards = Array.isArray(event.shards)
              ? (event.shards as Array<Record<string, unknown>>)
              : [];
            const placement = shards
              .map((s) => `shard#${s.shard ?? 0}@${s.node ?? "?"}`)
              .join(", ");
            console.log(`=== Hotbed L0 run ${runId} started (${placement || "scheduled"}) ===`);
            void emitHotbedProgress(`falsim ${suite}: started (${runId})`, 0);
          } else if (evType === "progress") {
            const nowMs = Date.now();
            const branches = Number(event.branches ?? 0);
            const passed = Number(event.passed ?? 0);
            const failed = Number(event.failed ?? 0);
            const bps = Number(event.branches_per_sec ?? 0);
            const features = Number(event.features ?? 0);
            const elapsedMs = Number(event.elapsed_ms ?? 0);
            const statusText = String(event.status ?? "running");
            if (nowMs - lastLogMs >= 10_000) {
              lastLogMs = nowMs;
              console.log(
                `  [L0 ${runId}] branches=${branches} passed=${passed} failed=${failed} ` +
                  `bps=${bps.toFixed(2)} features=${features} elapsed=${(elapsedMs / 1000).toFixed(1)}s (${statusText})`,
              );
              const pct =
                budgetS && budgetS > 0
                  ? Math.min(99, Math.trunc((elapsedMs / (budgetS * 1000)) * 100))
                  : null;
              void emitHotbedProgress(
                `falsim ${suite}: ${branches} branches (${bps.toFixed(1)}/s, ${features} feat)`,
                pct,
              );
            }
          } else if (evType === "result") {
            const resRunId = String(event.run_id ?? runId);
            const report = event.report;
            if (!report || typeof report !== "object" || Array.isArray(report)) {
              settled = true;
              reject(
                new Error(
                  `Hotbed Falsim /${endpoint} returned non-object report: ${JSON.stringify(report)}`,
                ),
              );
              return;
            }
            const artifacts: Record<string, string> = {};
            if (event.artifacts && typeof event.artifacts === "object") {
              for (const [k, v] of Object.entries(event.artifacts as Record<string, unknown>)) {
                artifacts[String(k)] = String(v);
              }
            }
            void emitHotbedProgress(`falsim ${suite}: completed (${resRunId})`, 100);
            settled = true;
            resolve({
              runId: resRunId,
              report: report as Record<string, unknown>,
              artifacts,
            });
          } else if (evType === "error") {
            const errRunId = String(event.run_id ?? runId);
            const code = String(event.code ?? "failed");
            const msg = String(event.message ?? "unknown error");
            settled = true;
            reject(new Error(`Hotbed L0 run ${errRunId} ${code}: ${msg}`));
          }
        };

        res.on("data", (chunk: Buffer) => {
          buffer += chunk.toString("utf8");
          let nl = buffer.indexOf("\n");
          while (nl !== -1) {
            const line = buffer.slice(0, nl);
            buffer = buffer.slice(nl + 1);
            handleLine(line);
            nl = buffer.indexOf("\n");
          }
        });
        res.on("end", () => {
          if (!settled && buffer.trim()) {
            handleLine(buffer);
          }
          if (!settled) {
            reject(
              new Error(
                `Hotbed Falsim /${endpoint} stream ended before delivering a result (run_id=${runId})`,
              ),
            );
          }
        });
        res.on("error", (err) => {
          if (!settled) {
            settled = true;
            reject(err);
          }
        });
      },
    );
    req.on("error", reject);
    req.write(body);
    req.end();
  });
}

/**
 * Estimates the cgroup MemoryHigh reservation for a Hotbed L0 Falsim shard.
 *
 * Each worker holds guest RAM, RAM-backed /data disks, warm-root snapshot state, and CoW pages;
 * undersizing causes cgroup v2 `memory.high` throttling without OOM-killing.
 */
export function estimateHotbedMemBytes(spec: ClusterSpec, jobs: number): number {
  const defaultMem = Math.trunc(spec.mem_mib || 256);
  let perWorkerMib = 0;
  for (const node of spec.nodes ?? []) {
    perWorkerMib += Math.trunc(node.mem_mib ?? defaultMem);
    perWorkerMib += Math.trunc(node.disk_mib ?? 0);
  }
  const effectiveJobs = Math.max(1, Math.trunc(jobs || 1));
  const estMib = Math.floor((perWorkerMib * effectiveJobs * 3) / 2) + 1024;
  return Math.max(4 * GIB, Math.min(32 * GIB, estMib * MIB));
}

/**
 * Sizes the whole-shard Hotbed deadline for exploration runs.
 *
 * `args.wallTimeoutS` bounds a single branch, whereas Hotbed applies `timeout_seconds` to the
 * entire shard (staging + exploration budget + minimization + one in-flight branch + upload).
 * Matches `run_kvm_explore.sh`'s `SUITE_LIMIT_S`, and omits the cap for branch-count-only runs
 * (`timeBudgetS == 0`) so Hotbed does not clamp them to a single branch timeout.
 */
export function estimateHotbedTimeoutSeconds(args: ExploreArgs): number | null {
  const budgetS = Math.trunc(args.timeBudgetS || 0);
  if (budgetS <= 0) return null;
  const minimizeS =
    args.minimize && args.minimizeBudgetMs ? Math.floor((args.minimizeBudgetMs + 999) / 1000) : 0;
  const branchS = args.wallTimeoutS ? Math.trunc(args.wallTimeoutS) : 300;
  return budgetS + minimizeS + branchS + 180;
}

export async function runHotbedExplore(
  args: ExploreArgs,
  spec: ClusterSpec,
  forkAt: ForkAt,
  sancovFilter: string,
  sancovNodes: string[] | null,
  triggerProbes: readonly string[] | null = null,
): Promise<Record<string, unknown>> {
  const bridgeUrl = args.hotbedUrl || process.env.HOTBED_FALSIM_URL;
  if (!bridgeUrl) {
    throw new ExploreError("explore.ts: --backend hotbed requires --hotbed-url or HOTBED_FALSIM_URL");
  }

  const knownProbes = new Set<string>(args.knownProbe ?? []);
  for (const sitePath of args.sitesFrom ?? []) {
    for (const p of extractProbeSitesFromElf(expandUser(sitePath))) {
      knownProbes.add(p);
    }
  }

  const options = buildExploreOptions(args, forkAt, sancovFilter, sancovNodes, triggerProbes);
  const jobs = Math.max(1, Math.trunc(args.jobs || 1));
  const payload: Record<string, unknown> = {
    spec,
    options,
    known_probes: Array.from(knownProbes).sort(),
    shards: Math.max(1, Math.trunc(args.shards)),
    arch: args.arch,
    mem_bytes: estimateHotbedMemBytes(spec, jobs),
    cpus: jobs,
    want_report_html: Boolean(args.reportHtml),
    want_repro: Boolean(args.reproOut),
  };
  const shardTimeoutS = estimateHotbedTimeoutSeconds(args);
  if (shardTimeoutS !== null) {
    payload.timeout_seconds = shardTimeoutS;
  }
  if (args.node) {
    payload.node = args.node;
  }
  const override = buildOverridePayload(args);
  if (override) {
    payload.override = override;
  }

  const { runId, report, artifacts } = await streamHotbedBridge(
    bridgeUrl,
    "explore",
    payload,
    args.suite,
    args.timeBudgetS,
  );
  if (args.reportHtml && "report.html" in artifacts) {
    await downloadBridgeArtifact(bridgeUrl, runId, "report.html", expandUser(args.reportHtml));
  }
  if (args.reproOut && "repro.json" in artifacts) {
    let reproDest = expandUser(args.reproOut);
    if (fs.existsSync(reproDest) && fs.statSync(reproDest).isDirectory()) {
      reproDest = path.join(reproDest, "repro.json");
    }
    await downloadBridgeArtifact(bridgeUrl, runId, "repro.json", reproDest);
  }
  return report;
}

export function onlyRanOutOfVirtualTime(outcome: Record<string, unknown>): boolean {
  const reasons = Array.isArray(outcome.failure_reasons)
    ? (outcome.failure_reasons as unknown[]).map(String)
    : [];
  return outcome.stop === "max_virtual_time" && !reasons.some((r) => r.startsWith("node "));
}

export function resolveTriggerProbes(args: ExploreArgs): string[] {
  const raw: string[] = [];
  if (!args.noDefaultTriggerProbes && args.suite !== "vm_crash") {
    raw.push(...DEFAULT_TRIGGER_PROBES);
  }
  raw.push(...(args.triggerProbe ?? []));
  const seen = new Set<string>();
  const out: string[] = [];
  for (const item of raw) {
    const name = item.trim();
    if (name && !seen.has(name)) {
      seen.add(name);
      out.push(name);
    }
  }
  return out;
}

export function whyUnexplored(
  report: Record<string, unknown>,
  suite: string,
  buggify: boolean,
): string[] {
  const reasons: string[] = [];
  const probes = Array.isArray(report.probes) ? (report.probes as unknown[]).map(String) : [];
  const probeSet = new Set(probes);

  if (!report.passed) {
    reasons.push("no branch passed: the cluster never came up, or every branch hung");
  }
  // cladefs's shim (bucket_cell::buggify) does without a coverage region it can't open or whose
  // layout it doesn't know, so branches pass without either when its names aren't Falsim's.
  if (!probes.some((p) => DAEMON_PROBES.has(p))) {
    reasons.push("cladefsd reached none of its probes: it did not find Falsim's coverage region");
  }
  if (buggify && !report.buggify_sites) {
    reasons.push("no BUGGIFY site was drawn: there were no faults to inject");
  }
  if (VM_SUITES.has(suite)) {
    if (!probeSet.has("vm_crash_seed_drawn")) {
      reasons.push("no branch drew a seed of its own: they all took the same steps");
    }
    if (!probeSet.has("vm_crash_steps_checked")) {
      reasons.push("no VM checked a step after a crash: each was killed before its first");
    }
  }
  if (suite === "online_sweep") {
    const required = [
      "online_sweep_started_v14",
      "online_sweep_ratcheted",
      "online_sweep_pass_ok",
      "online_sweep_final_done",
      "online_sweep_post_verified",
      "host_lease_pong_sent",
      "sweep_online_done",
    ];
    const missing = required.filter((p) => !probeSet.has(p));
    if (missing.length > 0) {
      reasons.push(`online_sweep missed required probes: ${missing.join(", ")}`);
    }
  }
  if (suite === "k8s_rolling_churn") {
    const required = [
      "peer_set_peers",
      "k8s_host_added",
      "k8s_cell_migrated",
      "k8s_ephemeral_migrated",
      "k8s_host_removed",
      "k8s_host_drained",
      "k8s_host_decommissioned",
    ];
    const missing = required.filter((p) => !probeSet.has(p));
    if (missing.length > 0) {
      reasons.push(`k8s_rolling_churn missed required probes: ${missing.join(", ")}`);
    }
  }
  if (report.aborted_reason) {
    reasons.push(`Falsim stopped it early: ${String(report.aborted_reason)}`);
  }
  return reasons;
}

export function aggregateBranchMaxProbes(
  outcomes: readonly Record<string, unknown>[],
): Record<string, number> {
  const totals: Record<string, number> = {};
  for (const outcome of outcomes) {
    const perBranch = outcome.max_probes;
    if (!perBranch || typeof perBranch !== "object" || Array.isArray(perBranch)) {
      continue;
    }
    for (const [name, val] of Object.entries(perBranch as Record<string, unknown>)) {
      if (typeof val === "number" && Number.isFinite(val)) {
        totals[name] = (totals[name] ?? 0) + Math.trunc(val);
      }
    }
  }
  const sorted: Record<string, number> = {};
  for (const key of Object.keys(totals).sort()) {
    sorted[key] = totals[key];
  }
  return sorted;
}

export async function runExplore(
  args: ExploreArgs,
  sdkOverride?: FalsimSdkModule,
): Promise<number> {
  const backend = resolveBackend(args);
  if (backend === "hotbed" && (args.corpusIn || args.corpusOut)) {
    throw new ExploreError(
      "explore.ts: --corpus-in/--corpus-out are only supported with --backend local",
    );
  }
  parseSancovSelection(args.sancovNodes);
  const triggerProbes = resolveTriggerProbes(args);
  const { rootRef, rootHash, label: rootLabel } = resolveRootfs(args, backend);
  const {
    rootRef: hostBRootRef,
    rootHash: hostBRootHash,
    label: hostBRootLabel,
  } = resolveHostBRootfs(args, backend);
  const { spec, forkAt } = buildClusterSpec(args, rootRef, {
    rootHash,
    rootLabel,
    hostBRootRef,
    hostBRootHash,
  });
  const [sancovFilter, sancovNodes] = resolveSancovSelection(args.sancovNodes, spec);
  const sancovDesc = sancovNodes ? sancovNodes.join(",") : sancovFilter;
  const hostBDesc = hostBRootLabel ? `, host_b_rootfs=${hostBRootLabel}` : "";
  console.log(
    `=== ${args.mode} exploration (${backend}): branches=${args.branches}, budget=${args.timeBudgetS}s, ` +
      `jobs=${args.jobs}, shards=${backend === "hotbed" ? args.shards : 1}, ` +
      `all=${args.runAll}, max_groups=${args.maxFailureGroups}, ` +
      `minimize=${args.minimize}, disk_faults=${args.diskFaults}, io_error_ppm=${args.ioErrorPpm}, ` +
      `disk_arm_after_mount=${args.diskArmAfterMount}, ` +
      `disk_stall_ppm=${args.diskStallPpm}(${args.maxDiskStallMs}ms), ` +
      `disk_error_ppm=${args.diskErrorPpm}(${args.maxDiskErrorMs}ms@${args.diskErrorIoPpm}ppm), ` +
      `disk_lat_us=${args.diskReadLatencyUs}/${args.diskWriteLatencyUs}/${args.diskFlushLatencyUs}` +
      `+-${args.diskJitterUs}, asym_part_ppm=${args.asymmetricPartitionPpm}, ` +
      `clog_ppm=${args.clogPpm}, replace_ppm=${args.replacePpm}, ` +
      `clock_step_ppm=${args.clockStepPpm}(${args.maxClockStepMs}ms), ` +
      `clock_drift_change_ppm=${args.clockDriftChangePpm}(${args.maxClockDriftPpm}ppm), ` +
      `sched_fuzz_ppm=${args.schedFuzzPpm}, trigger_probes=${triggerProbes.length}, ` +
      `edge_pause_ppm=${args.edgePausePpm}(${args.edgePauseMode}), ` +
      `edge_buckets=${args.edgeBuckets}, sancov_nodes=${sancovDesc}${hostBDesc} ===`,
  );

  let report: Record<string, unknown>;
  if (backend === "hotbed") {
    report = await runHotbedExplore(
      args,
      spec,
      forkAt,
      sancovFilter,
      sancovNodes,
      triggerProbes,
    );
  } else {
    const sdk = sdkOverride ?? (await loadFalsimSdk());
    if (!sdkOverride) {
      configureLocalEnv(args);
    }
    const cluster = clusterFromSpec(sdk, spec);
    const diskFaults = args.diskFaults
      ? new sdk.DiskFaults({
          readLatencyUs: args.diskReadLatencyUs,
          writeLatencyUs: args.diskWriteLatencyUs,
          flushLatencyUs: args.diskFlushLatencyUs,
          jitterUs: args.diskJitterUs,
          tornWriteOnCrashPpm: args.tornPpm,
          partialFlushOnCrashPpm: args.partialFlushPpm,
          ioErrorPpm: args.ioErrorPpm,
          armAfterMount: args.diskArmAfterMount,
          failWritesOnly: args.diskFailWritesOnly,
        })
      : undefined;

    const exploreOpts: Record<string, unknown> = {
      mode: args.mode,
      branches: args.branches,
      sampleMs: args.sampleMs,
      seed: args.seed,
      jobs: args.jobs,
      nemesis: !args.noNemesis,
      buggify: !args.noBuggify,
      all: args.runAll,
      strictProperties: args.strictProperties,
      edgePausePpm: args.edgePausePpm,
      edgePauseMode: args.edgePauseMode,
      recordFailure: true,
      recordMaxGroups: args.recordMaxGroups,
      minimize: args.minimize,
      edgeBuckets: args.edgeBuckets,
      sancov: sancovFilter,
    };
    if (forkAt.warm_until_signal !== undefined) {
      exploreOpts.warmUntilSignal = forkAt.warm_until_signal;
    }
    if (forkAt.warm_ms !== undefined) {
      exploreOpts.warmMs = forkAt.warm_ms;
    }
    if (args.timeBudgetS) exploreOpts.timeBudgetMs = args.timeBudgetS * 1000;
    if (diskFaults !== undefined) exploreOpts.diskFaults = diskFaults;
    if (args.runAll) exploreOpts.maxFailureGroups = args.maxFailureGroups;
    if (args.minimize) {
      exploreOpts.minimizeMaxTrials = args.minimizeMaxTrials;
      exploreOpts.minimizeBudgetMs = args.minimizeBudgetMs;
    }
    if (args.reproOut) exploreOpts.reproOut = expandUser(args.reproOut);
    if (args.reportHtml) exploreOpts.reportHtml = expandUser(args.reportHtml);
    if (args.wallTimeoutS) exploreOpts.wallTimeoutMs = args.wallTimeoutS * 1000;
    if (args.sitesFrom.length > 0) {
      exploreOpts.sitesFrom = args.sitesFrom.map((p) => expandUser(p));
    }
    if (args.knownProbe.length > 0) {
      exploreOpts.knownProbes = [...args.knownProbe];
    }
    if (sancovNodes && sancovNodes.length > 0) exploreOpts.sancovNodes = sancovNodes;
    if (args.corpusIn) exploreOpts.corpusIn = expandUser(args.corpusIn);
    if (args.corpusOut) exploreOpts.corpusOut = expandUser(args.corpusOut);
    if (args.schedFuzzPpm > 0) exploreOpts.schedFuzzPpm = args.schedFuzzPpm;
    if (triggerProbes.length > 0) exploreOpts.triggerProbes = triggerProbes;

    try {
      report = await cluster.explore(exploreOpts);
    } finally {
      await cluster.close();
    }
  }

  const outcomes = Array.isArray(report.outcomes)
    ? (report.outcomes as Record<string, unknown>[])
    : [];
  const failures = outcomes.filter((o) => o.passed === false);
  const timeoutFailures = failures.filter(onlyRanOutOfVirtualTime);
  const realFailures = failures.filter((o) => !onlyRanOutOfVirtualTime(o));
  const aggMaxProbes = aggregateBranchMaxProbes(outcomes);
  const elapsedMs = Number(report.elapsed_ms ?? 0);
  const totalChaosOps = aggMaxProbes.chaos_ops_completed ?? 0;
  const chaosOpsPerSec =
    elapsedMs > 0 && totalChaosOps > 0
      ? Math.round((totalChaosOps / (elapsedMs / 1000)) * 100) / 100
      : 0.0;
  report.real_failures_count = realFailures.length; // For run_kvm_explore.sh's summary.
  report.aggregate_max_probes = aggMaxProbes;
  report.total_chaos_ops = totalChaosOps;
  report.chaos_ops_per_sec = chaosOpsPerSec;

  const outPath = args.reportOut
    ? expandUser(args.reportOut)
    : path.join(REPO_ROOT, "target", "falsim-artifacts", `explore-${args.suite}-report.json`);
  fs.mkdirSync(path.dirname(outPath), { recursive: true });
  fs.writeFileSync(outPath, JSON.stringify(report, null, 2));
  console.log(`\n=== Report saved to ${outPath} ===`);

  const corpus = Array.isArray(report.corpus) ? (report.corpus as Record<string, unknown>[]) : [];
  const propertiesFailed = Boolean(report.properties_failed);
  const unmetProperties = Array.isArray(report.unmet_properties)
    ? (report.unmet_properties as unknown[])
    : [];
  const maxDepth = outcomes.reduce((acc, o) => Math.max(acc, Number(o.depth ?? 0)), 0);
  const summary = {
    name: report.name ?? null,
    mode: report.mode ?? null,
    workers: report.workers ?? null,
    warm_ms: report.warm_ms ?? null,
    warm_until_signal: report.warm_until_signal ?? null,
    boot_ms: report.boot_ms ?? null,
    total_branches: report.total_branches ?? null,
    passed: report.passed ?? null,
    failed: report.failed ?? null,
    real_failures_count: realFailures.length,
    timeout_failures_count: timeoutFailures.length,
    properties_failed: propertiesFailed,
    unmet_properties: unmetProperties,
    max_depth: maxDepth,
    elapsed_ms: report.elapsed_ms ?? null,
    branches_per_sec: Math.round(Number(report.branches_per_sec ?? 0) * 100) / 100,
    avg_rewind_ms: Math.round(Number(report.avg_rewind_ms ?? 0) * 100) / 100,
    features: report.features ?? null,
    points: report.points ?? null,
    syscall_features: report.syscall_features ?? null,
    syscalls_dropped: report.syscalls_dropped ?? null,
    corpus_size: report.corpus_size ?? null,
    corpus_loaded: report.corpus_loaded ?? 0,
    corpus_dropped: report.corpus_dropped ?? 0,
    corpus_out_path: report.corpus_out_path ?? null,
    corpus_with_new_syscalls: corpus.filter((entry) => Boolean(entry.new_syscalls)).length,
    cross_node_pairs: report.cross_node_pairs ?? null,
    state_features: report.state_features ?? 0,
    cross_node_state_pairs: report.cross_node_state_pairs ?? 0,
    sched_fuzz_events: report.sched_fuzz_events ?? 0,
    trigger_probes: report.trigger_probes ?? [],
    switch_features: report.switch_features ?? null,
    sancov: report.sancov ?? {},
    buggify_sites: report.buggify_sites ?? 0,
    aborted_reason: report.aborted_reason ?? null,
    probes_reached: Array.isArray(report.probes) ? report.probes.length : 0,
    probes: report.probes ?? [],
    unreached_probes: report.unreached_probes ?? [],
    max_probes: report.max_probes ?? {},
    aggregate_max_probes: aggMaxProbes,
    total_chaos_ops: totalChaosOps,
    chaos_ops_per_sec: chaosOpsPerSec,
    failure_groups: report.failure_groups ?? [],
    recorded_run_id: report.recorded_run_id ?? null,
    real_failures: realFailures.slice(0, 10),
    first_failure: report.first_failure ?? null,
  };
  console.log(JSON.stringify(summary, null, 2));

  const unexplored = whyUnexplored(report, args.suite, !args.noBuggify);
  for (const reason of unexplored) {
    console.error(`explore.ts: ${args.suite} did not explore cladefs: ${reason}`);
  }
  if (propertiesFailed) {
    console.error(
      `explore.ts: ${args.suite} failed strict properties` +
        (unmetProperties.length > 0 ? `: ${unmetProperties.map(String).join(", ")}` : ""),
    );
  }
  if (
    realFailures.length > 0 ||
    unexplored.length > 0 ||
    propertiesFailed ||
    (args.failOnTimeout && timeoutFailures.length > 0)
  ) {
    return 1;
  }
  return 0;
}

export function nodeNames(args: ExploreArgs): string[] {
  if (args.suite === "vm_crash") return ["vm-host"];
  if (args.suite === "vm_handover") return ["bucket", "host-a", "host-b", "driver"];
  const twoBucketNodes = args.twoBucketNodes || args.suite === "two_bucket_outage";
  const names: string[] = [];
  if (twoBucketNodes) names.push("bucket-b");
  if (!args.colocateDriver) names.push("bucket");
  const hosts =
    args.suite === "k8s_rolling_churn" ? ["host-a", "host-b", "host-c"] : ["host-a", "host-b"];
  return [...names, ...hosts, "driver"];
}

/**
 * One branch, no exploration: runs a single deterministic branch and reports its outcome.
 *
 * In `local` mode, steps virtual seconds interactively and dumps every node's console and log
 * files; in `hotbed` mode, submits the spec to `$HOTBED_FALSIM_URL/run`.
 */
export async function runOnce(
  args: ExploreArgs,
  sdkOverride?: FalsimSdkModule,
): Promise<number> {
  const backend = resolveBackend(args);
  const { rootRef, rootHash, label: rootLabel } = resolveRootfs(args, backend);
  const { rootRef: hostBRootRef, rootHash: hostBRootHash } = resolveHostBRootfs(args, backend);
  const { spec } = buildClusterSpec(args, rootRef, {
    rootHash,
    rootLabel,
    hostBRootRef,
    hostBRootHash,
  });

  if (backend === "hotbed") {
    const bridgeUrl = args.hotbedUrl || process.env.HOTBED_FALSIM_URL;
    if (!bridgeUrl) {
      throw new ExploreError("explore.ts: --backend hotbed requires --hotbed-url or HOTBED_FALSIM_URL");
    }
    const options: Record<string, unknown> = {
      seed: args.seed,
      epoch: EPOCH_NOV_2026,
      nemesis_enabled: !args.noNemesis,
      buggify: !args.noBuggify,
    };
    if (args.schedFuzzPpm > 0) options.sched_fuzz_ppm = args.schedFuzzPpm;
    if (spec.max_virtual_ms) options.max_virtual_ms = spec.max_virtual_ms;
    if (args.wallTimeoutS) options.wall_timeout_ms = args.wallTimeoutS * 1000;
    const payload: Record<string, unknown> = {
      spec,
      options,
      arch: args.arch,
      mem_bytes: estimateHotbedMemBytes(spec, 1),
      cpus: 1,
    };
    if (args.wallTimeoutS) payload.timeout_seconds = Math.trunc(args.wallTimeoutS) + 120;
    if (args.node) payload.node = args.node;
    const override = buildOverridePayload(args);
    if (override) payload.override = override;
    const { report: result } = await streamHotbedBridge(
      bridgeUrl,
      "run",
      payload,
      args.suite,
      args.wallTimeoutS,
    );
    console.log(JSON.stringify(result, null, 2));
    const verdict = result.verdict;
    if (
      !verdict ||
      typeof verdict !== "object" ||
      Array.isArray(verdict) ||
      (verdict as Record<string, unknown>).state !== "passed"
    ) {
      console.error(`explore.ts: Hotbed run-once did not pass (verdict=${JSON.stringify(verdict)})`);
      return 1;
    }
    return 0;
  }

  const sdk = sdkOverride ?? (await loadFalsimSdk());
  if (!sdkOverride) {
    configureLocalEnv(args);
  }
  const cluster = clusterFromSpec(sdk, spec, {
    seed: args.seed,
    nemesisEnabled: !args.noNemesis,
    buggify: !args.noBuggify,
  });
  try {
    const began = Date.now();
    console.log(`=== started: ${JSON.stringify(await cluster.start())}`);
    console.log(`=== boot took ${((Date.now() - began) / 1000).toFixed(1)}s of wall time`);
    const maxMs =
      args.maxVirtualMs !== null
        ? args.maxVirtualMs
        : args.suite === "online_sweep"
          ? 28_000
          : 20_000;
    const totalSecs = Math.floor(maxMs / 1000);
    for (let second = 1; second <= totalSecs; second += 1) {
      const stepped = Date.now();
      const state = await cluster.advance({ untilMs: second * 1000 });
      const rawNodes = Array.isArray(state.nodes)
        ? (state.nodes as Array<Record<string, unknown>>)
        : [];
      const nodesStr = rawNodes
        .map(
          (n) =>
            `${n.name}:${n.step}${n.crashed ? "(crashed)" : ""}` +
            `${n.exited ? `(exited ${n.exit_code})` : ""}`,
        )
        .join(" ");
      console.log(
        `=== virtual ${second}s took ${((Date.now() - stepped) / 1000).toFixed(1)}s of wall time ` +
          `(stop=${String(state.stop)}, steps ${nodesStr})`,
      );
      if (state.stop !== null && state.stop !== undefined && state.stop !== "Paused") {
        console.log(`=== stopped: ${JSON.stringify(state).slice(0, 2000)}`);
        break;
      }
    }
    for (const name of nodeNames(args)) {
      console.log(`\n##### ${name}: console`);
      const logRes = await cluster.logs(name);
      console.log((logRes.lines ?? []).join("\n").slice(-6000));
      const kind = Object.keys(NODE_LOGS).find((k) => name.startsWith(k));
      if (kind) {
        for (const guestPath of NODE_LOGS[kind]) {
          console.log(`\n##### ${name}: ${guestPath}`);
          try {
            console.log((await cluster.cat(name, guestPath)).slice(-6000));
          } catch (err) {
            console.log(`(unreadable: ${err instanceof Error ? err.message : String(err)})`);
          }
        }
      }
    }
  } finally {
    await cluster.close();
  }
  return 0;
}

function parseIntStrict(flag: string, raw: string): number {
  if (!/^-?\d+$/.test(raw.trim())) {
    throw new ExploreError(`explore.ts: ${flag} expects an integer (got ${JSON.stringify(raw)})`);
  }
  const n = Number.parseInt(raw.trim(), 10);
  if (!Number.isSafeInteger(n)) {
    throw new ExploreError(`explore.ts: ${flag} integer out of range: ${JSON.stringify(raw)}`);
  }
  return n;
}

function usageText(): string {
  return [
    "Usage: node tools/falsim/explore.ts [OPTIONS]",
    "",
    `Suites: ${ALL_SUITES.join(", ")}`,
    "",
    "Key options:",
    "  --suite NAME              Suite name (default: full_chaos)",
    "  --backend MODE            auto | hotbed | local (default: $FALSIM_BACKEND or auto)",
    "  --rootfs REF              .erofs/.ext4 path, .snapshot/.snapshot.json, or cladefs-snap:// URI",
    "  --host-b-rootfs REF       Optional separate rootfs for host-b (mixed-version clusters)",
    "  --branches N              Maximum exploration branches (default: 500)",
    "  --time-budget-s N         Wall-clock time budget in seconds (default: 90)",
    "  --jobs N                  Parallel workers per shard (default: 4)",
    "  --shards N                Hotbed L0 worker shards (default: $EXPLORE_SHARDS or 1)",
    "  --run-once                Run one deterministic branch and dump node logs",
    "  -h, --help                Show this help",
  ].join("\n");
}

export function parseArgs(argv: readonly string[] = process.argv.slice(2)): ExploreArgs {
  const args: ExploreArgs = {
    suite: "full_chaos",
    backend: process.env.FALSIM_BACKEND || "auto",
    hotbedUrl: null,
    shards: parseIntStrict("EXPLORE_SHARDS", process.env.EXPLORE_SHARDS || "1"),
    node: process.env.EXPLORE_NODE || null,
    arch: "amd64",
    overrideFalsim: null,
    overrideKernel: null,
    overrideInitrd: null,
    knownProbe: [],
    falsimBin: null,
    kernel: null,
    initrd: null,
    rootfs: null,
    rootHash: null,
    hostBRootfs: null,
    hostBRootHash: null,
    reportOut: null,
    edgeBuckets: "presence",
    sancovNodes: "none",
    noS3Faults: false,
    fastDriver: null,
    audit: null,
    workers: null,
    budgetMs: null,
    auditDrainMs: 3000,
    hostMemMib: null,
    hostDiskMib: 128,
    bucketMemMib: 128,
    bucketDiskMib: 192,
    driverMemMib: null,
    colocateDriver: false,
    failOnTimeout: false,
    nofile: 0,
    vmRounds: 3,
    vmSteps: 24,
    vmVcpus: 2,
    vmHostMemMib: 768,
    vmHostDiskMib: 512,
    clockSkewMs: 250,
    clockDriftPpm: 500,
    dropPpm: 500,
    duplicatePpm: 500,
    edgePausePpm: 0,
    edgePauseMode: "adaptive",
    strictProperties: false,
    sitesFrom: [],
    bucketAgent: false,
    twoBucketNodes: false,
    liveGc: false,
    tomlJbod: false,
    pressure: false,
    mode: "guided",
    runOnce: false,
    ops: 36,
    branches: 500,
    timeBudgetS: 90,
    warmMs: null,
    maxVirtualMs: null,
    sampleMs: 50,
    seed: 1,
    jobs: 4,
    tickMs: 120,
    partitionPpm: 35_000,
    asymmetricPartitionPpm: 15_000,
    clogPpm: 15_000,
    healPpm: 350_000,
    pausePpm: 30_000,
    clockStepPpm: 15_000,
    maxClockStepMs: 500,
    clockDriftChangePpm: 10_000,
    maxClockDriftPpm: 2_000,
    crashPpm: 30_000,
    restartPpm: 450_000,
    replacePpm: 10_000,
    diskStallPpm: 15_000,
    maxDiskStallMs: 250,
    diskErrorPpm: 0,
    maxDiskErrorMs: 250,
    diskErrorIoPpm: 100_000,
    schedFuzzPpm: 100_000,
    triggerProbe: [],
    noDefaultTriggerProbes: false,
    diskReadLatencyUs: 20,
    diskWriteLatencyUs: 50,
    diskFlushLatencyUs: 200,
    diskJitterUs: 50,
    tornPpm: 400_000,
    partialFlushPpm: 400_000,
    ioErrorPpm: 0,
    diskArmAfterMount: true,
    diskFailWritesOnly: false,
    noNemesis: false,
    noBuggify: false,
    diskFaults: true,
    protectBucket: true,
    multiBucket: false,
    kmsFile: false,
    minimize: false,
    minimizeBudgetMs: 90_000,
    minimizeMaxTrials: 32,
    reproOut: null,
    reportHtml: null,
    corpusIn: null,
    corpusOut: null,
    wallTimeoutS: 35,
    runAll: true,
    maxFailureGroups: 8,
    recordMaxGroups: 4,
  };

  for (let i = 0; i < argv.length; i += 1) {
    const token = argv[i];
    if (token === "-h" || token === "--help") {
      console.log(usageText());
      process.exit(0);
    }
    if (!token.startsWith("--")) {
      throw new ExploreError(`explore.ts: unexpected argument ${JSON.stringify(token)}`);
    }
    const eq = token.indexOf("=");
    const flag = eq >= 0 ? token.slice(0, eq) : token;
    const inlineVal = eq >= 0 ? token.slice(eq + 1) : null;

    const takeValue = (): string => {
      if (inlineVal !== null) return inlineVal;
      if (i + 1 >= argv.length) {
        throw new ExploreError(`explore.ts: ${flag} requires a value`);
      }
      i += 1;
      return argv[i];
    };
    const ensureNoInlineValue = (): void => {
      if (inlineVal !== null) {
        throw new ExploreError(`explore.ts: ${flag} does not take a value`);
      }
    };

    switch (flag) {
      case "--suite": {
        const val = takeValue();
        if (!ALL_SUITES.includes(val)) {
          throw new ExploreError(
            `explore.ts: invalid --suite ${JSON.stringify(val)} (expected one of: ${ALL_SUITES.join(", ")})`,
          );
        }
        args.suite = val;
        break;
      }
      case "--backend": {
        const val = takeValue();
        if (!["auto", "hotbed", "local"].includes(val)) {
          throw new ExploreError(
            `explore.ts: invalid --backend ${JSON.stringify(val)} (expected auto, hotbed, or local)`,
          );
        }
        args.backend = val;
        break;
      }
      case "--hotbed-url":
        args.hotbedUrl = takeValue();
        break;
      case "--shards":
        args.shards = parseIntStrict(flag, takeValue());
        break;
      case "--node":
        args.node = takeValue();
        break;
      case "--arch":
        args.arch = takeValue();
        break;
      case "--override-falsim":
        args.overrideFalsim = takeValue();
        break;
      case "--override-kernel":
        args.overrideKernel = takeValue();
        break;
      case "--override-initrd":
        args.overrideInitrd = takeValue();
        break;
      case "--known-probe":
        args.knownProbe.push(takeValue());
        break;
      case "--falsim-bin":
        args.falsimBin = takeValue();
        break;
      case "--kernel":
        args.kernel = takeValue();
        break;
      case "--initrd":
        args.initrd = takeValue();
        break;
      case "--rootfs":
        args.rootfs = takeValue();
        break;
      case "--root-hash":
        args.rootHash = takeValue();
        break;
      case "--host-b-rootfs":
        args.hostBRootfs = takeValue();
        break;
      case "--host-b-root-hash":
        args.hostBRootHash = takeValue();
        break;
      case "--report-out":
        args.reportOut = takeValue();
        break;
      case "--edge-buckets": {
        const val = takeValue();
        if (val !== "presence" && val !== "afl") {
          throw new ExploreError(
            `explore.ts: invalid --edge-buckets ${JSON.stringify(val)} (expected presence or afl)`,
          );
        }
        args.edgeBuckets = val;
        break;
      }
      case "--sancov-nodes":
        args.sancovNodes = takeValue();
        break;
      case "--no-s3-faults":
        ensureNoInlineValue();
        args.noS3Faults = true;
        break;
      case "--fast-driver":
        ensureNoInlineValue();
        args.fastDriver = true;
        break;
      case "--no-fast-driver":
        ensureNoInlineValue();
        args.fastDriver = false;
        break;
      case "--audit":
        ensureNoInlineValue();
        args.audit = true;
        break;
      case "--no-audit":
        ensureNoInlineValue();
        args.audit = false;
        break;
      case "--workers":
        args.workers = parseIntStrict(flag, takeValue());
        break;
      case "--budget-ms":
        args.budgetMs = parseIntStrict(flag, takeValue());
        break;
      case "--audit-drain-ms":
        args.auditDrainMs = parseIntStrict(flag, takeValue());
        break;
      case "--host-mem-mib":
        args.hostMemMib = parseIntStrict(flag, takeValue());
        break;
      case "--host-disk-mib":
        args.hostDiskMib = parseIntStrict(flag, takeValue());
        break;
      case "--bucket-mem-mib":
        args.bucketMemMib = parseIntStrict(flag, takeValue());
        break;
      case "--bucket-disk-mib":
        args.bucketDiskMib = parseIntStrict(flag, takeValue());
        break;
      case "--driver-mem-mib":
        args.driverMemMib = parseIntStrict(flag, takeValue());
        break;
      case "--colocate-driver":
        ensureNoInlineValue();
        args.colocateDriver = true;
        break;
      case "--fail-on-timeout":
        ensureNoInlineValue();
        args.failOnTimeout = true;
        break;
      case "--nofile":
        args.nofile = parseIntStrict(flag, takeValue());
        break;
      case "--vm-rounds":
        args.vmRounds = parseIntStrict(flag, takeValue());
        break;
      case "--vm-steps":
        args.vmSteps = parseIntStrict(flag, takeValue());
        break;
      case "--vm-vcpus":
        args.vmVcpus = parseIntStrict(flag, takeValue());
        break;
      case "--vm-host-mem-mib":
        args.vmHostMemMib = parseIntStrict(flag, takeValue());
        break;
      case "--vm-host-disk-mib":
        args.vmHostDiskMib = parseIntStrict(flag, takeValue());
        break;
      case "--clock-skew-ms":
        args.clockSkewMs = parseIntStrict(flag, takeValue());
        break;
      case "--clock-drift-ppm":
        args.clockDriftPpm = parseIntStrict(flag, takeValue());
        break;
      case "--drop-ppm":
        args.dropPpm = parseIntStrict(flag, takeValue());
        break;
      case "--duplicate-ppm":
        args.duplicatePpm = parseIntStrict(flag, takeValue());
        break;
      case "--edge-pause-ppm":
        args.edgePausePpm = parseIntStrict(flag, takeValue());
        break;
      case "--edge-pause-mode": {
        const val = takeValue();
        if (val !== "uniform" && val !== "adaptive") {
          throw new ExploreError(
            `explore.ts: invalid --edge-pause-mode ${JSON.stringify(val)} (expected uniform or adaptive)`,
          );
        }
        args.edgePauseMode = val;
        break;
      }
      case "--strict-properties":
        ensureNoInlineValue();
        args.strictProperties = true;
        break;
      case "--sites-from":
        args.sitesFrom.push(takeValue());
        break;
      case "--bucket-agent":
        ensureNoInlineValue();
        args.bucketAgent = true;
        break;
      case "--two-bucket-nodes":
        ensureNoInlineValue();
        args.twoBucketNodes = true;
        break;
      case "--live-gc":
        ensureNoInlineValue();
        args.liveGc = true;
        break;
      case "--toml-jbod":
        ensureNoInlineValue();
        args.tomlJbod = true;
        break;
      case "--pressure":
        ensureNoInlineValue();
        args.pressure = true;
        break;
      case "--mode": {
        const val = takeValue();
        if (val !== "guided" && val !== "flat") {
          throw new ExploreError(
            `explore.ts: invalid --mode ${JSON.stringify(val)} (expected guided or flat)`,
          );
        }
        args.mode = val;
        break;
      }
      case "--run-once":
        ensureNoInlineValue();
        args.runOnce = true;
        break;
      case "--ops":
        args.ops = parseIntStrict(flag, takeValue());
        break;
      case "--branches":
        args.branches = parseIntStrict(flag, takeValue());
        break;
      case "--time-budget-s":
        args.timeBudgetS = parseIntStrict(flag, takeValue());
        break;
      case "--warm-ms":
        args.warmMs = parseIntStrict(flag, takeValue());
        break;
      case "--max-virtual-ms":
        args.maxVirtualMs = parseIntStrict(flag, takeValue());
        break;
      case "--sample-ms":
        args.sampleMs = parseIntStrict(flag, takeValue());
        break;
      case "--seed":
        args.seed = parseIntStrict(flag, takeValue());
        break;
      case "--jobs":
        args.jobs = parseIntStrict(flag, takeValue());
        break;
      case "--tick-ms":
        args.tickMs = parseIntStrict(flag, takeValue());
        break;
      case "--partition-ppm":
        args.partitionPpm = parseIntStrict(flag, takeValue());
        break;
      case "--asymmetric-partition-ppm":
        args.asymmetricPartitionPpm = parseIntStrict(flag, takeValue());
        break;
      case "--clog-ppm":
        args.clogPpm = parseIntStrict(flag, takeValue());
        break;
      case "--heal-ppm":
        args.healPpm = parseIntStrict(flag, takeValue());
        break;
      case "--pause-ppm":
        args.pausePpm = parseIntStrict(flag, takeValue());
        break;
      case "--clock-step-ppm":
        args.clockStepPpm = parseIntStrict(flag, takeValue());
        break;
      case "--max-clock-step-ms":
        args.maxClockStepMs = parseIntStrict(flag, takeValue());
        break;
      case "--clock-drift-change-ppm":
        args.clockDriftChangePpm = parseIntStrict(flag, takeValue());
        break;
      case "--max-clock-drift-ppm":
        args.maxClockDriftPpm = parseIntStrict(flag, takeValue());
        break;
      case "--crash-ppm":
        args.crashPpm = parseIntStrict(flag, takeValue());
        break;
      case "--restart-ppm":
        args.restartPpm = parseIntStrict(flag, takeValue());
        break;
      case "--replace-ppm":
        args.replacePpm = parseIntStrict(flag, takeValue());
        break;
      case "--disk-stall-ppm":
        args.diskStallPpm = parseIntStrict(flag, takeValue());
        break;
      case "--max-disk-stall-ms":
        args.maxDiskStallMs = parseIntStrict(flag, takeValue());
        break;
      case "--disk-error-ppm":
        args.diskErrorPpm = parseIntStrict(flag, takeValue());
        break;
      case "--max-disk-error-ms":
        args.maxDiskErrorMs = parseIntStrict(flag, takeValue());
        break;
      case "--disk-error-io-ppm":
        args.diskErrorIoPpm = parseIntStrict(flag, takeValue());
        break;
      case "--sched-fuzz-ppm":
        args.schedFuzzPpm = parseIntStrict(flag, takeValue());
        break;
      case "--trigger-probe":
        args.triggerProbe.push(takeValue());
        break;
      case "--no-default-trigger-probes":
        ensureNoInlineValue();
        args.noDefaultTriggerProbes = true;
        break;
      case "--disk-read-latency-us":
        args.diskReadLatencyUs = parseIntStrict(flag, takeValue());
        break;
      case "--disk-write-latency-us":
        args.diskWriteLatencyUs = parseIntStrict(flag, takeValue());
        break;
      case "--disk-flush-latency-us":
        args.diskFlushLatencyUs = parseIntStrict(flag, takeValue());
        break;
      case "--disk-jitter-us":
        args.diskJitterUs = parseIntStrict(flag, takeValue());
        break;
      case "--torn-ppm":
        args.tornPpm = parseIntStrict(flag, takeValue());
        break;
      case "--partial-flush-ppm":
        args.partialFlushPpm = parseIntStrict(flag, takeValue());
        break;
      case "--io-error-ppm":
        args.ioErrorPpm = parseIntStrict(flag, takeValue());
        break;
      case "--disk-arm-after-mount":
        ensureNoInlineValue();
        args.diskArmAfterMount = true;
        break;
      case "--no-disk-arm-after-mount":
        ensureNoInlineValue();
        args.diskArmAfterMount = false;
        break;
      case "--disk-fail-writes-only":
        ensureNoInlineValue();
        args.diskFailWritesOnly = true;
        break;
      case "--no-disk-fail-writes-only":
        ensureNoInlineValue();
        args.diskFailWritesOnly = false;
        break;
      case "--no-nemesis":
        ensureNoInlineValue();
        args.noNemesis = true;
        break;
      case "--no-buggify":
        ensureNoInlineValue();
        args.noBuggify = true;
        break;
      case "--no-disk-faults":
        ensureNoInlineValue();
        args.diskFaults = false;
        break;
      case "--no-protect-bucket":
        ensureNoInlineValue();
        args.protectBucket = false;
        break;
      case "--multi-bucket":
        ensureNoInlineValue();
        args.multiBucket = true;
        break;
      case "--kms-file":
        ensureNoInlineValue();
        args.kmsFile = true;
        break;
      case "--minimize":
        ensureNoInlineValue();
        args.minimize = true;
        break;
      case "--minimize-budget-ms":
        args.minimizeBudgetMs = parseIntStrict(flag, takeValue());
        break;
      case "--minimize-max-trials":
        args.minimizeMaxTrials = parseIntStrict(flag, takeValue());
        break;
      case "--repro-out":
        args.reproOut = takeValue();
        break;
      case "--report-html":
        args.reportHtml = takeValue();
        break;
      case "--corpus-in":
        args.corpusIn = takeValue();
        break;
      case "--corpus-out":
        args.corpusOut = takeValue();
        break;
      case "--wall-timeout-s":
        args.wallTimeoutS = parseIntStrict(flag, takeValue());
        break;
      case "--run-all":
        ensureNoInlineValue();
        args.runAll = true;
        break;
      case "--no-run-all":
        ensureNoInlineValue();
        args.runAll = false;
        break;
      case "--max-failure-groups":
        args.maxFailureGroups = parseIntStrict(flag, takeValue());
        break;
      case "--record-max-groups":
        args.recordMaxGroups = parseIntStrict(flag, takeValue());
        break;
      default:
        throw new ExploreError(`explore.ts: unknown option ${JSON.stringify(flag)}`);
    }
  }

  return args;
}

/**
 * Converts a `ClusterSpec` + `ExploreArgs` into a Falsim TypeScript SDK `MultiNodeWorkload`
 * definition for `npx falsim run|explore tools/falsim/explore.ts`.
 */
export function buildWorkloadDefinition(rawArgs: readonly string[]): Record<string, unknown> {
  const args = parseArgs(rawArgs);
  const backend = resolveBackend(args);
  const { rootRef, rootHash, label: rootLabel } = resolveRootfs(args, backend);
  const { rootRef: hostBRootRef, rootHash: hostBRootHash } = resolveHostBRootfs(args, backend);
  const { spec, forkAt } = buildClusterSpec(args, rootRef, {
    rootHash,
    rootLabel,
    hostBRootRef,
    hostBRootHash,
  });
  const [sancovFilter, sancovNodes] = resolveSancovSelection(args.sancovNodes, spec);
  const triggerProbes = resolveTriggerProbes(args);

  const nodes: Record<string, Record<string, unknown>> = {};
  for (const node of spec.nodes) {
    const files: Record<string, string> = {};
    for (const f of node.files) {
      files[f.path] = f.contents;
    }
    const def: Record<string, unknown> = {
      command: node.command,
      ip: node.ip,
      role: node.role,
      root: node.root,
      env: node.env,
      files,
    };
    if (node.root_hash !== undefined) def.rootHash = node.root_hash;
    if (node.mem_mib !== undefined) def.memMib = node.mem_mib;
    if (node.disk_mib !== undefined) def.diskMib = node.disk_mib;
    if (node.disk_mount !== undefined) def.diskMount = node.disk_mount;
    if (node.nested_kvm !== undefined) def.nestedKvm = node.nested_kvm;
    if (node.clock_skew_ms !== undefined) def.clockSkewMs = node.clock_skew_ms;
    if (node.clock_drift_ppm !== undefined) def.clockDriftPpm = node.clock_drift_ppm;
    nodes[node.name] = def;
  }

  const explore: Record<string, unknown> = {
    mode: args.mode,
    branches: args.branches,
    sampleMs: args.sampleMs,
    seed: args.seed,
    jobs: args.jobs,
    nemesis: !args.noNemesis,
    buggify: !args.noBuggify,
    all: args.runAll,
    strictProperties: args.strictProperties,
    edgePausePpm: args.edgePausePpm,
    edgePauseMode: args.edgePauseMode,
    recordFailure: true,
    recordMaxGroups: args.recordMaxGroups,
    minimize: args.minimize,
    edgeBuckets: args.edgeBuckets,
    sancov: sancovFilter,
  };
  if (forkAt.warm_until_signal !== undefined) explore.warmUntilSignal = forkAt.warm_until_signal;
  if (forkAt.warm_ms !== undefined) explore.warmMs = forkAt.warm_ms;
  if (args.timeBudgetS) explore.timeBudgetMs = args.timeBudgetS * 1000;
  if (sancovNodes) explore.sancovNodes = sancovNodes;
  if (triggerProbes.length > 0) explore.triggerProbes = triggerProbes;
  if (args.wallTimeoutS) explore.wallTimeoutMs = args.wallTimeoutS * 1000;
  if (args.diskFaults) {
    explore.diskFaults = {
      readLatencyUs: args.diskReadLatencyUs,
      writeLatencyUs: args.diskWriteLatencyUs,
      flushLatencyUs: args.diskFlushLatencyUs,
      jitterUs: args.diskJitterUs,
      tornWriteOnCrashPpm: args.tornPpm,
      partialFlushOnCrashPpm: args.partialFlushPpm,
      ioErrorPpm: args.ioErrorPpm,
      armAfterMount: args.diskArmAfterMount,
      failWritesOnly: args.diskFailWritesOnly,
    };
  }

  return {
    name: spec.name,
    memMib: spec.mem_mib,
    stopWhen: spec.stop_when,
    maxVirtualMs: spec.max_virtual_ms,
    epoch: EPOCH_NOV_2026,
    network: {
      latencyUs: spec.network.latency_us,
      jitterUs: spec.network.jitter_us,
      dropPpm: spec.network.drop_ppm,
      duplicatePpm: spec.network.duplicate_ppm,
    },
    ...(spec.nemesis ? { nemesis: spec.nemesis } : {}),
    ...(spec.sched_fuzz_ppm ? { schedFuzzPpm: spec.sched_fuzz_ppm } : {}),
    nodes,
    explore,
  };
}

/**
 * Default export compatible with `npx falsim run|explore tools/falsim/explore.ts`.
 */
const cladefsWorkload = {
  [WORKLOAD_BRAND]: true,
  factory: (cliArgs: { raw?: readonly string[] } = {}) =>
    buildWorkloadDefinition(cliArgs.raw ?? []),
};
export default cladefsWorkload;

export async function main(argv: readonly string[] = process.argv.slice(2)): Promise<number> {
  try {
    const args = parseArgs(argv);
    return args.runOnce ? await runOnce(args) : await runExplore(args);
  } catch (err) {
    if (err instanceof ExploreError || err instanceof RangeError) {
      console.error(err.message);
      return 1;
    }
    console.error(err instanceof Error ? (err.stack ?? err.message) : String(err));
    return 1;
  }
}

const isEntrypoint =
  process.argv[1] !== undefined &&
  path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isEntrypoint) {
  main().then((code) => {
    process.exit(code);
  });
}
