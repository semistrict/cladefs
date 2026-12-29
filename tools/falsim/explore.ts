// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
/**
 * CladeFS cluster builder and Falsim exploration runner for `tools/falsim/explore.test.ts`.
 *
 * Boots a Falsim cluster (bucket node running cladefs-falsim-s3, cladefsd hosts, and driver —
 * or nested-KVM VM hosts) and explores it via `HotbedBackend` (when `$HOTBED_FALSIM_URL` is set)
 * or local `Cluster` (using the published `falsim` npm package's built-in release archive +
 * SHA-256 verification).
 */

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

import {
	Cluster,
	DiskFaults,
	HotbedBackend,
	collectKnownProbes,
	estimateHotbedMemBytes,
	normalizeHotbedOverrides,
	type ClusterOptions,
	type ClusterSpecFile,
	type DiskFaultsSpec,
	type ExploreOptions,
	type ExploreOutcome,
	type ExploreReport,
	type ExploreWireOptions,
	type HotbedOverride,
	type NemesisSpecFile,
	type NodeOptions,
	type NodeSpecFile,
} from "falsim";

const HERE = path.dirname(fileURLToPath(import.meta.url));

function findRepoRoot(): string {
	const candidates = [
		path.resolve(HERE, "..", ".."),
		process.env.BUILD_WORKSPACE_DIRECTORY,
		process.env.TEST_SRCDIR ? path.join(process.env.TEST_SRCDIR, "_main") : undefined,
		process.env.RUNFILES_DIR ? path.join(process.env.RUNFILES_DIR, "_main") : undefined,
		path.resolve(process.cwd(), "..", ".."),
		process.cwd(),
	];
	for (const candidate of candidates) {
		if (
			candidate &&
			fs.existsSync(path.join(candidate, "crates", "cladefs", "tests", "peer-tls", "ca.crt"))
		) {
			return candidate;
		}
	}
	return path.resolve(HERE, "..", "..");
}

export const REPO_ROOT = findRepoRoot();
export const WORKSPACE_ROOT = process.env.BUILD_WORKSPACE_DIRECTORY || REPO_ROOT;
export const GUEST_DIR = path.join(REPO_ROOT, "tools", "falsim", "guest");
export const PEER_TLS_DIR = path.join(REPO_ROOT, "crates", "cladefs", "tests", "peer-tls");

// peer-tls cert is valid Nov 23 2026 .. Oct 30 2126.
export const EPOCH_NOV_2026 = 1795651200;

// Probes that only cladefsd's own code reaches, one of them in every suite.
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

export class ExploreError extends Error {
	constructor(message: string) {
		super(message);
		this.name = "ExploreError";
	}
}

export interface ForkAt {
	warm_until_signal?: string;
	warm_ms?: number;
}

/** CladeFS-enriched report persisted to `kvm-<suite>-report.json`. */
export interface CladefsExploreReport extends ExploreReport {
	real_failures_count: number;
	aggregate_max_probes: Record<string, number>;
	total_chaos_ops: number;
	chaos_ops_per_sec: number;
}

export interface LocalFalsimArtifacts {
	bin: string;
	kernel: string;
	initrd: string;
}

export type ClusterTopology = "standard" | "vm_crash" | "vm_handover";

/** Per-scenario options declared on each Vitest test in `explore.test.ts`. */
export interface ScenarioOptions {
	topology?: ClusterTopology;
	fastDriver?: boolean;
	audit?: boolean;
	multiBucket?: boolean;
	twoBuckets?: boolean;
	tomlJbod?: boolean;
	kmsFile?: boolean;
	bucketAgent?: boolean;
	liveGc?: boolean;
	pressure?: boolean;
	rollingZones?: boolean;
	bucketStorage?: number;
	eventsPollMs?: number;
	nofile?: number;
	budgetMs?: number;
	maxVirtualMs?: number;
	defaultTriggerProbes?: boolean;
	requiredProbes?: readonly string[];
}

interface ExploreConfig extends Required<
	Pick<
		ScenarioOptions,
		| "topology"
		| "fastDriver"
		| "audit"
		| "multiBucket"
		| "twoBuckets"
		| "tomlJbod"
		| "kmsFile"
		| "bucketAgent"
		| "liveGc"
		| "pressure"
		| "rollingZones"
		| "nofile"
		| "defaultTriggerProbes"
	>
> {
	suite: string;
	bucketStorage: number | null;
	eventsPollMs: number | null;
	budgetMs: number;
	maxVirtualMs: number;
	requiredProbes: readonly string[];
	backend: "hotbed" | "local";
	hotbedUrl: string | null;
	shards: number;
	node: string | null;
	arch: string;
	overrideFalsim: string | null;
	overrideKernel: string | null;
	overrideInitrd: string | null;
	knownProbe: string[];
	sitesFrom: string[];
	localArtifacts?: LocalFalsimArtifacts;
	rootfs: string;
	rootHash: string | null;
	hostBRootfs: string | null;
	hostBRootHash: string | null;
	reportOut: string;
	reportHtml: string | null;
	reproOut: string | null;
	corpusIn: string | null;
	corpusOut: string | null;
	edgeBuckets: "presence" | "afl";
	sancovNodes: string;
	s3Faults: boolean;
	workers: number;
	auditDrainMs: number;
	hostMemMib: number | null;
	hostDiskMib: number;
	bucketMemMib: number;
	bucketDiskMib: number;
	driverMemMib: number | null;
	colocateDriver: boolean;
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
	mode: "guided" | "flat";
	ops: number;
	branches: number;
	timeBudgetS: number;
	warmMs: number | null;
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
	diskReadLatencyUs: number;
	diskWriteLatencyUs: number;
	diskFlushLatencyUs: number;
	diskJitterUs: number;
	tornPpm: number;
	partialFlushPpm: number;
	ioErrorPpm: number;
	diskArmAfterMount: boolean;
	diskFailWritesOnly: boolean;
	nemesis: boolean;
	buggify: boolean;
	diskFaults: boolean;
	protectBucket: boolean;
	minimize: boolean;
	minimizeBudgetMs: number;
	minimizeMaxTrials: number;
	wallTimeoutS: number;
	runAll: boolean;
	maxFailureGroups: number;
	recordMaxGroups: number;
}

export interface ExploreRunResult {
	report: CladefsExploreReport;
	realFailures: ExploreOutcome[];
	timeoutFailures: ExploreOutcome[];
	unexplored: string[];
	propertiesFailed: boolean;
	unmetProperties: unknown[];
}

function expandUser(rawPath: string): string {
	if (rawPath === "~") return os.homedir();
	if (rawPath.startsWith("~/")) return path.join(os.homedir(), rawPath.slice(2));
	return rawPath;
}

function envInt(name: string, fallback: number, env: NodeJS.ProcessEnv = process.env): number {
	const raw = env[name]?.trim();
	if (!raw) return fallback;
	const n = Number.parseInt(raw, 10);
	if (!Number.isSafeInteger(n)) {
		throw new RangeError(`${name} expects an integer (got ${JSON.stringify(raw)})`);
	}
	return n;
}

function defaultJobs(): number {
	const isHypervisor = (() => {
		try {
			return /\bhypervisor\b/.test(fs.readFileSync("/proc/cpuinfo", "utf8"));
		} catch {
			return false;
		}
	})();
	return Math.max(1, Math.min(isHypervisor ? 4 : 12, Math.floor(os.availableParallelism() / 4)));
}

export function suiteTimeoutMs(env: NodeJS.ProcessEnv = process.env): number {
	const budgetS = envInt("EXPLORE_BUDGET_S", 600, env);
	const wallTimeoutS = envInt("EXPLORE_WALL_TIMEOUT_S", 300, env);
	const minimize = (env.EXPLORE_MINIMIZE ?? "1") === "1";
	const minimizeS = minimize
		? Math.ceil(envInt("EXPLORE_MINIMIZE_BUDGET_MS", 90_000, env) / 1000)
		: 0;
	// Include headroom for initial rootfs build on the first test in a group.
	return (budgetS + minimizeS + wallTimeoutS + 600) * 1000;
}

function findFalsimPackageDir(): string {
	let dir = path.dirname(fileURLToPath(import.meta.resolve("falsim")));
	while (true) {
		const pkgPath = path.join(dir, "package.json");
		if (fs.existsSync(pkgPath)) {
			const pkg = JSON.parse(fs.readFileSync(pkgPath, "utf8")) as { name?: string };
			if (pkg.name === "falsim") return dir;
		}
		const parent = path.dirname(dir);
		if (parent === dir) {
			throw new ExploreError("could not locate installed falsim npm package");
		}
		dir = parent;
	}
}

function falsimCacheBaseDir(env: NodeJS.ProcessEnv = process.env): string {
	if (env.FALSIM_CACHE_DIR) return env.FALSIM_CACHE_DIR;
	if (env.XDG_CACHE_HOME) return path.join(env.XDG_CACHE_HOME, "falsim");
	if (process.platform === "darwin") return path.join(os.homedir(), "Library", "Caches", "falsim");
	return path.join(os.homedir(), ".cache", "falsim");
}

/**
 * Ensures the prebuilt Falsim release matching the installed `falsim` npm package version is
 * downloaded, SHA-256-verified (via `falsim`'s own CLI + `checksums.json`), and cached.
 */
function ensureLocalFalsimRelease(env: NodeJS.ProcessEnv = process.env): LocalFalsimArtifacts {
	const pkgDir = findFalsimPackageDir();
	const pkg = JSON.parse(fs.readFileSync(path.join(pkgDir, "package.json"), "utf8")) as {
		version: string;
	};
	const key = `${process.platform}-${process.arch}`;
	const kernelName = process.arch === "arm64" ? "Image" : "vmlinux";
	const installDir = path.join(falsimCacheBaseDir(env), "releases", `v${pkg.version}`, key);
	const bin = path.join(installDir, "bin", "falsim");
	const kernel = path.join(installDir, "share", "falsim", kernelName);
	const initrd = path.join(installDir, "share", "falsim", "initrd");

	if (!fs.existsSync(bin) || !fs.existsSync(kernel) || !fs.existsSync(initrd)) {
		const cliPath = path.join(pkgDir, "bin", "falsim.js");
		if (!fs.existsSync(cliPath)) {
			throw new ExploreError(`missing falsim CLI entrypoint at ${cliPath}`);
		}
		execFileSync(process.execPath, [cliPath, "--version"], { env, stdio: "inherit" });
	}
	for (const [label, filePath] of [
		["Falsim binary", bin],
		["guest kernel", kernel],
		["guest initrd", initrd],
	] as const) {
		if (!fs.existsSync(filePath)) {
			throw new ExploreError(
				`${label} missing after installing falsim v${pkg.version}: ${filePath}`,
			);
		}
	}
	return { bin, kernel, initrd };
}

function resolveBackend(env: NodeJS.ProcessEnv = process.env): "hotbed" | "local" {
	const raw = (env.FALSIM_BACKEND || "auto").trim().toLowerCase();
	if (raw === "hotbed" || raw === "local") return raw;
	if (raw !== "auto") {
		throw new ExploreError(`invalid FALSIM_BACKEND=${JSON.stringify(raw)}`);
	}
	return env.HOTBED_FALSIM_URL ? "hotbed" : "local";
}

function ensureCacheDirEnv(): void {
	if (process.env.FALSIM_CACHE_DIR) return;
	try {
		fs.accessSync("/work/.hotbed", fs.constants.W_OK);
		process.env.FALSIM_CACHE_DIR = "/work/.hotbed/falsim";
	} catch {
		process.env.FALSIM_CACHE_DIR = falsimCacheBaseDir(process.env);
	}
}

let cachedLocalArtifacts: LocalFalsimArtifacts | null = null;
const builtRootfs = new Set<boolean>();

function prepareRuntime(needVm: boolean): {
	backend: "hotbed" | "local";
	rootfs: string;
	localArtifacts?: LocalFalsimArtifacts;
} {
	if (process.platform !== "linux" || process.arch !== "x64") {
		throw new ExploreError(
			`Falsim KVM tests require Linux x86_64 (found ${process.platform} ${process.arch})`,
		);
	}
	const backend = resolveBackend(process.env);
	if (backend === "hotbed") {
		if (!process.env.HOTBED_FALSIM_URL) {
			throw new ExploreError("FALSIM_BACKEND=hotbed requires HOTBED_FALSIM_URL");
		}
	} else {
		fs.accessSync("/dev/kvm", fs.constants.R_OK | fs.constants.W_OK);
		ensureCacheDirEnv();
		if (!cachedLocalArtifacts) {
			const explicitBin = process.env.FALSIM_BIN;
			const explicitKernel = process.env.FALSIM_KERNEL;
			const explicitInitrd = process.env.FALSIM_INITRD;
			const release =
				!explicitBin || !explicitKernel || !explicitInitrd
					? ensureLocalFalsimRelease(process.env)
					: null;
			cachedLocalArtifacts = {
				bin: explicitBin || release!.bin,
				kernel: explicitKernel || release!.kernel,
				initrd: explicitInitrd || release!.initrd,
			};
		}
	}

	const sancov = (process.env.SANCOV ?? "1") === "1";
	const artifactsDir = path.join(WORKSPACE_ROOT, "target", "falsim-artifacts");
	const ext = backend === "hotbed" ? "snapshot" : "erofs";
	const baseRootfs = path.join(
		artifactsDir,
		sancov ? `cladefs-rootfs-sancov-x86_64.${ext}` : `cladefs-rootfs-falsim-x86_64.${ext}`,
	);
	const vmRootfs = path.join(
		artifactsDir,
		sancov ? `cladefs-rootfs-vm-sancov-x86_64.${ext}` : `cladefs-rootfs-vm-x86_64.${ext}`,
	);
	const targetRootfs = needVm ? vmRootfs : baseRootfs;

	if (!builtRootfs.has(needVm)) {
		const skip = process.env.SKIP_ROOTFS_BUILD === "1" && fs.existsSync(targetRootfs);
		if (!skip) {
			execFileSync(path.join(WORKSPACE_ROOT, "tools", "falsim", "build_rootfs.sh"), [], {
				cwd: WORKSPACE_ROOT,
				stdio: "inherit",
				env: {
					...process.env,
					ROOTFS_TARGET: backend === "hotbed" ? "hotbed" : "erofs",
					VM: needVm ? "1" : "0",
					SANCOV: sancov ? "1" : "0",
					FALSIM_INITRD: cachedLocalArtifacts?.initrd ?? process.env.FALSIM_INITRD ?? "",
					OUT_DIR: artifactsDir,
				},
			});
		}
		builtRootfs.add(false);
		if (needVm) builtRootfs.add(true);
	}

	return {
		backend,
		rootfs: targetRootfs,
		localArtifacts: cachedLocalArtifacts ?? undefined,
	};
}

function resolveRootfsRef(
	raw: string,
	rootHashIn: string | null,
	backend: "hotbed" | "local",
	labelName: string,
): { rootRef: string; rootHash: string | null; label: string } {
	let rootHash = rootHashIn;
	if (raw.startsWith("cladefs-snap://") || raw.startsWith("nbd+unix://")) {
		if (backend === "local" && raw.startsWith("cladefs-snap://")) {
			throw new ExploreError(`${labelName} ${raw} requires hotbed backend`);
		}
		return { rootRef: raw, rootHash, label: raw };
	}

	const resolved = expandUser(raw);
	if (!fs.existsSync(resolved)) {
		throw new ExploreError(`${labelName} ${resolved} does not exist`);
	}

	const base = path.basename(resolved);
	if (base.endsWith(".snapshot.json")) {
		const meta = JSON.parse(fs.readFileSync(resolved, "utf8")) as Record<string, unknown>;
		const ref = typeof meta.root_ref === "string" ? meta.root_ref.trim() : "";
		if (!ref) throw new ExploreError(`${resolved} has no root_ref field`);
		if (!rootHash && typeof meta.root_hash === "string") rootHash = meta.root_hash.trim();
		if (backend === "local" && ref.startsWith("cladefs-snap://")) {
			throw new ExploreError(`${resolved} references ${ref} which requires hotbed backend`);
		}
		return { rootRef: ref, rootHash, label: `${base}(${ref})` };
	}

	if (path.extname(resolved) === ".snapshot") {
		const ref = fs.readFileSync(resolved, "utf8").trim();
		if (!ref) throw new ExploreError(`${resolved} is empty`);
		const siblingMeta = `${resolved}.json`;
		if (!rootHash && fs.existsSync(siblingMeta) && fs.statSync(siblingMeta).isFile()) {
			const meta = JSON.parse(fs.readFileSync(siblingMeta, "utf8")) as Record<string, unknown>;
			if (typeof meta.root_hash === "string") rootHash = meta.root_hash.trim();
		}
		if (backend === "local" && ref.startsWith("cladefs-snap://")) {
			throw new ExploreError(`${resolved} references ${ref} which requires hotbed backend`);
		}
		return { rootRef: ref, rootHash, label: `${base}(${ref})` };
	}

	return { rootRef: resolved, rootHash, label: base };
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

function makeNodeSpec(opts: NodeSpecInput): NodeSpecFile {
	const envEntries = Object.entries(opts.env ?? {})
		.sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
		.map(([k, v]) => `${k}=${v}`);
	const fileEntries = Object.entries(opts.files ?? {})
		.sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
		.map(([p, c]) => ({ path: p, contents: c }));

	const node: NodeSpecFile = {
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

function resolveSancovSelection(raw: string, spec: ClusterSpecFile): [string, string[] | null] {
	const trimmed = raw.trim();
	const lower = trimmed.toLowerCase();
	if (["all", "services", "service", "hosts", "none"].includes(lower)) {
		const filter = lower === "service" ? "services" : lower;
		if (filter === "hosts") {
			const hostNodes = spec.nodes
				.map((n) => n.name)
				.filter((name) => name.startsWith("host-") || name === "vm-host");
			return ["all", hostNodes.length > 0 ? hostNodes : null];
		}
		return [filter, null];
	}
	const nodes = trimmed
		.split(",")
		.map((part) => part.trim())
		.filter(Boolean);
	if (nodes.length === 0) {
		throw new RangeError(`invalid sancovNodes ${JSON.stringify(raw)}`);
	}
	return ["all", nodes];
}

function peerTlsFiles(): Record<string, string> {
	return {
		"/tmp/peer-tls/ca.crt": fs.readFileSync(path.join(PEER_TLS_DIR, "ca.crt"), "utf8"),
		"/tmp/peer-tls/peer.crt": fs.readFileSync(path.join(PEER_TLS_DIR, "peer.crt"), "utf8"),
		"/tmp/peer-tls/peer.key": fs.readFileSync(path.join(PEER_TLS_DIR, "peer.key"), "utf8"),
	};
}

function guestScript(name: string): string {
	return fs.readFileSync(path.join(GUEST_DIR, name), "utf8");
}

function buildVmClusterSpec(
	cfg: ExploreConfig,
	rootRef: string,
	rootHash: string | null,
	rootLabel: string | null,
): ClusterSpecFile {
	console.log(
		`=== cladefs-explore-${cfg.suite} (rootfs=${rootLabel || rootRef}, rounds=${cfg.vmRounds}, ` +
			`steps=${cfg.vmSteps}, vcpus=${cfg.vmVcpus}, max_virtual_ms=${cfg.maxVirtualMs}, ` +
			`mem_mib=${cfg.vmHostMemMib}) ===`,
	);
	const spec: ClusterSpecFile = {
		name: `cladefs-explore-${cfg.suite}`,
		mem_mib: cfg.vmHostMemMib,
		stop_when: "driver",
		max_virtual_ms: cfg.maxVirtualMs,
		network: {},
		nodes: [
			makeNodeSpec({
				name: "vm-host",
				command: ["/bin/sh", "/tmp/vm_host.sh"],
				ip: "10.0.0.2",
				role: "driver",
				root: rootRef,
				rootHash,
				diskMib: cfg.vmHostDiskMib,
				diskMount: "/data",
				nestedKvm: true,
				files: { "/tmp/vm_host.sh": guestScript("vm_host.sh") },
				env: {
					VM_ROUNDS: String(cfg.vmRounds),
					VM_STEPS: String(cfg.vmSteps),
					VM_VCPUS: String(cfg.vmVcpus),
				},
			}),
		],
	};
	if (cfg.schedFuzzPpm > 0) spec.sched_fuzz_ppm = cfg.schedFuzzPpm;
	return spec;
}

function buildVmHandoverClusterSpec(
	cfg: ExploreConfig,
	rootRef: string,
	rootHash: string | null,
	rootLabel: string | null,
	hostBRootRef: string | null,
	hostBRootHash: string | null,
): ClusterSpecFile {
	const rounds = cfg.vmRounds === 3 ? 2 : cfg.vmRounds;
	const steps = cfg.vmSteps === 24 ? 12 : cfg.vmSteps;
	const maxVirtualMs = Math.max(cfg.maxVirtualMs, 30_000);
	console.log(
		`=== cladefs-explore-${cfg.suite} (rootfs=${rootLabel || rootRef}, rounds=${rounds}, ` +
			`steps=${steps}, vcpus=${cfg.vmVcpus}, max_virtual_ms=${maxVirtualMs}, ` +
			`mem_mib=${cfg.vmHostMemMib}) ===`,
	);
	const nemesis: NemesisSpecFile = {
		tick_ms: Math.max(cfg.tickMs, 250),
		partition_prob_ppm: Math.trunc(cfg.partitionPpm / 2),
		asymmetric_partition_prob_ppm: Math.trunc(cfg.asymmetricPartitionPpm / 2),
		clog_prob_ppm: Math.trunc(cfg.clogPpm / 2),
		heal_prob_ppm: Math.max(cfg.healPpm, 500_000),
		pause_prob_ppm: Math.trunc(cfg.pausePpm / 2),
		clock_step_prob_ppm: Math.trunc(cfg.clockStepPpm / 2),
		max_clock_step_ms: cfg.maxClockStepMs,
		clock_drift_prob_ppm: Math.trunc(cfg.clockDriftChangePpm / 2),
		max_clock_drift_ppm: cfg.maxClockDriftPpm,
		crash_prob_ppm: 0,
		restart_prob_ppm: cfg.restartPpm,
		replace_prob_ppm: 0,
		disk_stall_prob_ppm: Math.trunc(cfg.diskStallPpm / 2),
		max_disk_stall_ms: cfg.maxDiskStallMs,
		disk_error_prob_ppm: 0,
		max_disk_error_ms: cfg.maxDiskErrorMs,
		disk_error_io_ppm: cfg.diskErrorIoPpm,
		max_crashed: 0,
		protect_nodes: ["driver", "bucket"],
	};
	const tlsFiles = peerTlsFiles();
	const caPem = tlsFiles["/tmp/peer-tls/ca.crt"];
	const hostScript = guestScript("host_explore.sh");
	const nodes: NodeSpecFile[] = [
		makeNodeSpec({
			name: "bucket",
			command: ["/bin/sh", "/tmp/bucket.sh"],
			ip: "10.0.0.1",
			role: "service",
			root: rootRef,
			rootHash,
			memMib: cfg.bucketMemMib,
			diskMib: cfg.bucketDiskMib,
			diskMount: "/data",
			files: { "/tmp/bucket.sh": guestScript("bucket.sh"), "/tmp/ca.pem": caPem },
			env: { S3_FAULTS: cfg.s3Faults ? "1" : "0", S3_NO_SYNC: "1" },
		}),
	];
	const hosts: Array<[string, string, string]> = [
		["host-a", "10.0.0.2", "1"],
		["host-b", "10.0.0.3", "1"],
	];
	hosts.forEach(([name, ip, token], idx) => {
		nodes.push(
			makeNodeSpec({
				name,
				command: ["/bin/sh", "/tmp/host_explore.sh"],
				ip,
				role: "service",
				root: idx === 1 && hostBRootRef ? hostBRootRef : rootRef,
				rootHash: idx === 1 && hostBRootRef ? hostBRootHash : rootHash,
				memMib: cfg.vmHostMemMib,
				diskMib: cfg.vmHostDiskMib,
				diskMount: "/data",
				nestedKvm: true,
				clockSkewMs: idx === 1 ? cfg.clockSkewMs : 0,
				clockDriftPpm: idx === 1 ? cfg.clockDriftPpm : 0,
				files: { ...tlsFiles, "/tmp/host_explore.sh": hostScript, "/tmp/ca.pem": caPem },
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
				VM_VCPUS: String(cfg.vmVcpus),
			},
		}),
	);
	const spec: ClusterSpecFile = {
		name: `cladefs-explore-${cfg.suite}`,
		mem_mib: 256,
		stop_when: "driver",
		max_virtual_ms: maxVirtualMs,
		network: {
			latency_us: 500,
			jitter_us: 300,
			drop_ppm: cfg.dropPpm,
			duplicate_ppm: cfg.duplicatePpm,
		},
		nemesis,
		nodes,
	};
	if (cfg.schedFuzzPpm > 0) spec.sched_fuzz_ppm = cfg.schedFuzzPpm;
	return spec;
}

function buildClusterSpec(
	cfg: ExploreConfig,
	rootRef: string,
	opts: {
		rootHash?: string | null;
		rootLabel?: string | null;
		hostBRootRef?: string | null;
		hostBRootHash?: string | null;
	} = {},
): { spec: ClusterSpecFile; forkAt: ForkAt } {
	const rootHash = opts.rootHash ?? null;
	const rootLabel = opts.rootLabel ?? null;
	const hostBRootRef = opts.hostBRootRef ?? null;
	const hostBRootHash = opts.hostBRootHash ?? null;

	if (cfg.topology === "vm_crash") {
		return {
			spec: buildVmClusterSpec(cfg, rootRef, rootHash, rootLabel),
			forkAt: { warm_until_signal: "setup_complete" },
		};
	}
	if (cfg.topology === "vm_handover") {
		return {
			spec: buildVmHandoverClusterSpec(
				cfg,
				rootRef,
				rootHash,
				rootLabel,
				hostBRootRef,
				hostBRootHash,
			),
			forkAt: { warm_until_signal: "setup_complete" },
		};
	}

	const protect = ["driver"];
	if (cfg.protectBucket) {
		if (!cfg.colocateDriver) protect.push("bucket");
		if (cfg.twoBuckets) protect.push("bucket-b");
	}
	const nemesis: NemesisSpecFile = {
		tick_ms: cfg.tickMs,
		partition_prob_ppm: cfg.partitionPpm,
		asymmetric_partition_prob_ppm: cfg.asymmetricPartitionPpm,
		clog_prob_ppm: cfg.clogPpm,
		heal_prob_ppm: cfg.healPpm,
		pause_prob_ppm: cfg.pausePpm,
		clock_step_prob_ppm: cfg.clockStepPpm,
		max_clock_step_ms: cfg.maxClockStepMs,
		clock_drift_prob_ppm: cfg.clockDriftChangePpm,
		max_clock_drift_ppm: cfg.maxClockDriftPpm,
		crash_prob_ppm: cfg.crashPpm,
		restart_prob_ppm: cfg.restartPpm,
		replace_prob_ppm: cfg.replacePpm,
		disk_stall_prob_ppm: cfg.diskStallPpm,
		max_disk_stall_ms: cfg.maxDiskStallMs,
		disk_error_prob_ppm: cfg.diskErrorPpm,
		max_disk_error_ms: cfg.maxDiskErrorMs,
		disk_error_io_ppm: cfg.diskErrorIoPpm,
		max_crashed: 1,
		protect_nodes: protect,
	};

	const tlsFiles = peerTlsFiles();
	const caPem = tlsFiles["/tmp/peer-tls/ca.crt"];
	const bucketScript = guestScript("bucket.sh");
	const hostScript = guestScript("host_explore.sh");
	const driverScript = guestScript("driver_explore.sh");

	const useSetupSignal = cfg.warmMs === null;
	const forkAt: ForkAt = useSetupSignal
		? { warm_until_signal: "setup_complete" }
		: { warm_ms: cfg.warmMs ?? undefined };
	const hostMemMib =
		cfg.hostMemMib ?? (cfg.sancovNodes.trim().toLowerCase() !== "none" ? 384 : 256);
	const driverMemMib =
		cfg.driverMemMib ?? (cfg.colocateDriver ? Math.max(160, cfg.bucketMemMib + 32) : 128);

	const clusterName = `cladefs-explore-${cfg.suite}`;
	console.log(
		`=== ${clusterName} (rootfs=${rootLabel || rootRef}, ops=${cfg.ops}, ` +
			`${useSetupSignal ? "signal:setup_complete" : `warm_ms=${cfg.warmMs}`}, ` +
			`max_virtual_ms=${cfg.maxVirtualMs}, s3_faults=${cfg.s3Faults}, fast_driver=${cfg.fastDriver}, ` +
			`workers=${cfg.workers}, budget_ms=${cfg.budgetMs}, ` +
			`mem_mib=host:${hostMemMib}/bucket:${cfg.bucketMemMib}/driver:${driverMemMib}, audit=${cfg.audit}) ===`,
	);

	const bucketEnv: Record<string, string> = {
		S3_FAULTS: cfg.s3Faults ? "1" : "0",
		S3_NO_SYNC: cfg.protectBucket ? "1" : "0",
	};
	if (cfg.bucketStorage !== null) bucketEnv.BUCKET_STORAGE = String(cfg.bucketStorage);
	if (cfg.multiBucket) bucketEnv.EXTRA_BUCKETS = "cladefs-extra";
	if (cfg.bucketAgent) bucketEnv.BUCKET_AGENT = "1";

	const nodes: NodeSpecFile[] = [];
	if (cfg.twoBuckets) {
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
				memMib: cfg.bucketMemMib,
				diskMib: cfg.bucketDiskMib,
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
	if (!cfg.colocateDriver) {
		nodes.push(
			makeNodeSpec({
				name: "bucket",
				command: ["/bin/sh", "/tmp/bucket.sh"],
				ip: "10.0.0.1",
				role: "service",
				root: rootRef,
				rootHash,
				memMib: cfg.bucketMemMib,
				diskMib: cfg.bucketDiskMib,
				diskMount: "/data",
				files: { "/tmp/bucket.sh": bucketScript, "/tmp/ca.pem": caPem },
				env: bucketEnv,
			}),
		);
	}

	const hostDefs: Array<[string, string, string, string]> = [
		["host-a", "10.0.0.2", "1", "zone-a"],
		["host-b", "10.0.0.3", "1", "zone-b"],
	];
	if (cfg.rollingZones) {
		hostDefs.push(["host-c", cfg.twoBuckets ? "10.0.0.5" : "10.0.0.4", "1", "zone-c"]);
	}
	const staticPeers = cfg.rollingZones ? "" : hostDefs.map(([, ip]) => `${ip}:7000`).join(",");

	hostDefs.forEach(([name, ip, token, zone], idx) => {
		const envMap: Record<string, string> = {
			NODE_NAME: name,
			CLADEFSD_TOKEN: token,
			CLADEFSD_PEER_ADDRESS: `${ip}:7000`,
			CLADEFSD_PEERS: staticPeers,
			CLADEFSD_PEER_TLS: "/tmp/peer-tls",
		};
		if (cfg.rollingZones) envMap.CLADEFSD_ZONE = zone;
		if (cfg.nofile) envMap.CLADEFSD_NOFILE = String(cfg.nofile);
		if (cfg.liveGc) envMap.CLADEFS_LIVE_GC = "1";
		if (cfg.eventsPollMs !== null) envMap.CLADEFSD_EVENTS_POLL_MS = String(cfg.eventsPollMs);
		if (cfg.tomlJbod) envMap.CLADEFSD_USE_TOML = "1";
		if (cfg.pressure) {
			envMap.DAEMON_MEM_BYTES = "16777216";
			envMap.CLADEFSD_PART_CACHE_BYTES = "1048576";
			envMap.CLADEFS_DISK_PRIVATE_BYTES = "8192";
			envMap.CLADEFS_RSS_SCAN_MS = "25";
			envMap.CLADEFSD_JBOD_CAP_MIB = "24";
		}
		if (cfg.twoBuckets) {
			envMap.CLADEFSD_BUCKET_1_AWS_ENDPOINT = "http://10.0.0.1:9000";
			envMap.CLADEFSD_BUCKET_2_AWS_ENDPOINT = "http://10.0.0.4:9000";
			if (idx === 1) {
				envMap.CLADEFSD_BUCKET = "s3://cladefs-b";
				envMap.AWS_ENDPOINT = "http://10.0.0.4:9000";
				envMap.CLADEFSD_INIT_ENDPOINT = "10.0.0.4:9000";
				envMap.CLADEFSD_INIT_BUCKET = "cladefs-b";
			}
		} else if (cfg.multiBucket && idx === 1) {
			envMap.CLADEFSD_BUCKET = "s3://cladefs-extra";
		}
		if (cfg.kmsFile) {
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
				diskMib: cfg.hostDiskMib,
				diskMount: "/data",
				clockSkewMs: idx === 1 ? cfg.clockSkewMs : 0,
				clockDriftPpm: idx === 1 ? cfg.clockDriftPpm : 0,
				files: { ...tlsFiles, "/tmp/host_explore.sh": hostScript, "/tmp/ca.pem": caPem },
				env: envMap,
			}),
		);
	});

	const driverEnv: Record<string, string> = {
		CHAOS_OPS: String(cfg.ops),
		CHAOS_SUITE: cfg.suite,
		SIGNAL_SETUP_COMPLETE: useSetupSignal ? "1" : "0",
		CHAOS_HOST_IPS: hostDefs.map(([, ip]) => ip).join(" "),
	};
	if (cfg.rollingZones) driverEnv.CHAOS_ZONES = hostDefs.map(([, , , zone]) => zone).join(",");
	if (cfg.fastDriver) {
		driverEnv.FAST_DRIVER = "1";
		driverEnv.CHAOS_WORKERS = String(cfg.workers);
		driverEnv.CHAOS_BUDGET_MS = String(cfg.budgetMs);
	}
	if (cfg.audit) {
		driverEnv.RUN_AUDIT = "1";
		driverEnv.CHAOS_AUDIT_DRAIN_MS = String(cfg.auditDrainMs);
	}

	if (cfg.colocateDriver) {
		nodes.push(
			makeNodeSpec({
				name: "driver",
				command: ["/bin/sh", "/tmp/colocated_bucket_driver.sh"],
				ip: "10.0.0.1",
				role: "driver",
				root: rootRef,
				rootHash,
				memMib: driverMemMib,
				diskMib: cfg.bucketDiskMib,
				diskMount: "/data",
				files: {
					"/tmp/bucket.sh": bucketScript,
					"/tmp/driver_explore.sh": driverScript,
					"/tmp/colocated_bucket_driver.sh": guestScript("colocated_bucket_driver.sh"),
					"/tmp/ca.pem": caPem,
				},
				env: { ...bucketEnv, ...driverEnv },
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

	const spec: ClusterSpecFile = {
		name: clusterName,
		mem_mib: 256,
		stop_when: "driver",
		max_virtual_ms: cfg.maxVirtualMs,
		network: {
			latency_us: 500,
			jitter_us: 300,
			drop_ppm: cfg.dropPpm,
			duplicate_ppm: cfg.duplicatePpm,
		},
		nemesis,
		nodes,
	};
	if (cfg.schedFuzzPpm > 0) spec.sched_fuzz_ppm = cfg.schedFuzzPpm;
	return { spec, forkAt };
}

function clusterFromSpec(spec: ClusterSpecFile): Cluster {
	const net = spec.network ?? {};
	const opts: ClusterOptions = {
		name: spec.name,
		memMib: spec.mem_mib ?? 256,
		stopWhen: spec.stop_when ?? "driver",
		maxVirtualMs: spec.max_virtual_ms,
		epoch: EPOCH_NOV_2026,
		...(net.latency_us !== undefined ? { latencyUs: net.latency_us } : {}),
		...(net.jitter_us !== undefined ? { jitterUs: net.jitter_us } : {}),
		...(net.drop_ppm !== undefined ? { dropPpm: net.drop_ppm } : {}),
		...(net.duplicate_ppm !== undefined ? { duplicatePpm: net.duplicate_ppm } : {}),
		...(spec.nemesis !== undefined ? { nemesis: spec.nemesis } : {}),
		...(spec.sched_fuzz_ppm ? { schedFuzzPpm: Math.trunc(spec.sched_fuzz_ppm) } : {}),
	};

	const cluster = new Cluster(opts);
	for (const node of spec.nodes) {
		const envDict: Record<string, string> = {};
		for (const item of node.env ?? []) {
			const eq = item.indexOf("=");
			envDict[eq >= 0 ? item.slice(0, eq) : item] = eq >= 0 ? item.slice(eq + 1) : "";
		}
		const filesDict: Record<string, string> = {};
		for (const f of node.files ?? []) filesDict[f.path] = f.contents;
		const nodeOpts: NodeOptions = {
			ip: node.ip,
			role: node.role ?? "service",
			root: node.root,
			files: filesDict,
			env: envDict,
			...(node.root_hash !== undefined ? { rootHash: node.root_hash } : {}),
			...(node.mem_mib !== undefined ? { memMib: node.mem_mib } : {}),
			...(node.disk_mib !== undefined ? { diskMib: node.disk_mib } : {}),
			...(node.disk_mount !== undefined ? { diskMount: node.disk_mount } : {}),
			...(node.nested_kvm !== undefined ? { nestedKvm: node.nested_kvm } : {}),
			...(node.clock_skew_ms !== undefined ? { clockSkewMs: node.clock_skew_ms } : {}),
			...(node.clock_drift_ppm !== undefined ? { clockDriftPpm: node.clock_drift_ppm } : {}),
		};
		cluster.addNode(node.name, node.command, nodeOpts);
	}
	return cluster;
}

function buildExploreOptions(
	cfg: ExploreConfig,
	forkAt: ForkAt,
	sancovFilter: string,
	sancovNodes: string[] | null,
	triggerProbes: readonly string[],
): ExploreWireOptions {
	const opts: ExploreWireOptions = {
		mode: cfg.mode,
		branches: cfg.branches,
		sample_ms: cfg.sampleMs,
		edge_buckets: cfg.edgeBuckets,
		sancov: sancovFilter,
		seed: cfg.seed,
		jobs: cfg.jobs,
		epoch: EPOCH_NOV_2026,
		nemesis_enabled: cfg.nemesis,
		buggify: cfg.buggify,
		all: cfg.runAll,
		strict_properties: cfg.strictProperties,
		edge_pause_ppm: cfg.edgePausePpm,
		edge_pause_mode: cfg.edgePauseMode,
		record_failure: true,
		record_max_groups: cfg.recordMaxGroups,
		minimize: cfg.minimize,
		...forkAt,
	};
	if (cfg.schedFuzzPpm > 0) opts.sched_fuzz_ppm = cfg.schedFuzzPpm;
	if (triggerProbes.length > 0) opts.trigger_probes = [...triggerProbes];
	if (cfg.timeBudgetS) opts.time_budget_ms = cfg.timeBudgetS * 1000;
	if (sancovNodes && sancovNodes.length > 0) opts.sancov_nodes = [...sancovNodes];
	if (cfg.diskFaults) {
		const df: DiskFaultsSpec = {
			read_latency_us: cfg.diskReadLatencyUs,
			write_latency_us: cfg.diskWriteLatencyUs,
			flush_latency_us: cfg.diskFlushLatencyUs,
			jitter_us: cfg.diskJitterUs,
			torn_write_on_crash_ppm: cfg.tornPpm,
			partial_flush_on_crash_ppm: cfg.partialFlushPpm,
			io_error_ppm: cfg.ioErrorPpm,
		};
		if (cfg.diskArmAfterMount) df.arm_after_mount = true;
		if (cfg.diskFailWritesOnly) df.fail_writes_only = true;
		opts.disk_faults = df;
	}
	if (cfg.runAll) opts.max_failure_groups = cfg.maxFailureGroups;
	if (cfg.minimize) {
		opts.minimize_max_trials = cfg.minimizeMaxTrials;
		opts.minimize_budget_ms = cfg.minimizeBudgetMs;
	}
	if (cfg.wallTimeoutS) opts.wall_timeout_ms = cfg.wallTimeoutS * 1000;
	return opts;
}

function estimateHotbedTimeoutSeconds(cfg: ExploreConfig): number | null {
	const budgetS = Math.trunc(cfg.timeBudgetS || 0);
	if (budgetS <= 0) return null;
	const minimizeS =
		cfg.minimize && cfg.minimizeBudgetMs ? Math.floor((cfg.minimizeBudgetMs + 999) / 1000) : 0;
	const branchS = cfg.wallTimeoutS ? Math.trunc(cfg.wallTimeoutS) : 300;
	return budgetS + minimizeS + branchS + 180;
}

function onlyRanOutOfVirtualTime(outcome: ExploreOutcome): boolean {
	const reasons = Array.isArray(outcome.failure_reasons) ? outcome.failure_reasons : [];
	return outcome.stop === "max_virtual_time" && !reasons.some((r) => r.startsWith("node "));
}

function whyUnexplored(
	report: Partial<ExploreReport>,
	cfg: Pick<ExploreConfig, "suite" | "buggify" | "requiredProbes">,
): string[] {
	const reasons: string[] = [];
	const probes = Array.isArray(report.probes) ? report.probes : [];
	const probeSet = new Set(probes);

	if (!report.passed) {
		reasons.push("no branch passed: the cluster never came up, or every branch hung");
	}
	if (!probes.some((p) => DAEMON_PROBES.has(p))) {
		reasons.push("cladefsd reached none of its probes: it did not find Falsim's coverage region");
	}
	if (cfg.buggify && !report.buggify_sites) {
		reasons.push("no BUGGIFY site was drawn: there were no faults to inject");
	}
	const missing = cfg.requiredProbes.filter((p) => !probeSet.has(p));
	if (missing.length > 0) {
		reasons.push(`${cfg.suite} missed required probes: ${missing.join(", ")}`);
	}
	if (report.aborted_reason) {
		reasons.push(`Falsim stopped it early: ${String(report.aborted_reason)}`);
	}
	return reasons;
}

function aggregateBranchMaxProbes(
	outcomes: readonly Pick<ExploreOutcome, "max_probes">[],
): Record<string, number> {
	const totals: Record<string, number> = {};
	for (const outcome of outcomes) {
		const perBranch = outcome.max_probes;
		if (!perBranch || typeof perBranch !== "object") continue;
		for (const [name, val] of Object.entries(perBranch)) {
			if (typeof val === "number" && Number.isFinite(val)) {
				totals[name] = (totals[name] ?? 0) + Math.trunc(val);
			}
		}
	}
	const sorted: Record<string, number> = {};
	for (const key of Object.keys(totals).sort()) sorted[key] = totals[key];
	return sorted;
}

function buildSuiteConfig(
	suite: string,
	scenario: ScenarioOptions = {},
	env: NodeJS.ProcessEnv = process.env,
): ExploreConfig {
	const topology: ClusterTopology = scenario.topology ?? "standard";
	const isVm = topology !== "standard";
	const runtime = prepareRuntime(isVm);
	const jobs = envInt("EXPLORE_JOBS", defaultJobs(), env);
	const vmJobs = envInt("EXPLORE_VM_JOBS", Math.min(jobs, 4), env);
	const sancov = (env.SANCOV ?? "1") === "1";
	const artifactsDir = path.join(WORKSPACE_ROOT, "target", "falsim-artifacts");
	const reportOut = path.join(artifactsDir, `kvm-${suite}-report.json`);
	const reportHtml = path.join(artifactsDir, `kvm-${suite}-report.html`);
	const reproOut = path.join(artifactsDir, `kvm-${suite}-repro.json`);
	for (const p of [reportOut, reportHtml, reproOut]) fs.rmSync(p, { force: true });

	let corpusIn: string | null = null;
	let corpusOut: string | null = null;
	if (runtime.backend === "local" && env.EXPLORE_CORPUS_DIR?.trim()) {
		const dir = env.EXPLORE_CORPUS_DIR.trim();
		fs.mkdirSync(dir, { recursive: true });
		const corpusFile = path.join(dir, `${suite}.json`);
		if (fs.existsSync(corpusFile)) corpusIn = corpusFile;
		corpusOut = corpusFile;
	}

	const fastDriver = scenario.fastDriver ?? false;
	return {
		suite,
		topology,
		fastDriver,
		audit: scenario.audit ?? fastDriver,
		multiBucket: scenario.multiBucket ?? false,
		twoBuckets: scenario.twoBuckets ?? false,
		tomlJbod: scenario.tomlJbod ?? false,
		kmsFile: scenario.kmsFile ?? false,
		bucketAgent: scenario.bucketAgent ?? false,
		liveGc: scenario.liveGc ?? false,
		pressure: scenario.pressure ?? false,
		rollingZones: scenario.rollingZones ?? false,
		bucketStorage: scenario.bucketStorage ?? null,
		eventsPollMs: scenario.eventsPollMs ?? null,
		nofile: scenario.nofile ?? 0,
		budgetMs: scenario.budgetMs ?? (fastDriver ? 1500 : 2000),
		maxVirtualMs: scenario.maxVirtualMs ?? 20_000,
		defaultTriggerProbes: scenario.defaultTriggerProbes ?? true,
		requiredProbes: scenario.requiredProbes ?? [],
		backend: runtime.backend,
		hotbedUrl: env.HOTBED_FALSIM_URL?.trim() || null,
		shards: envInt("EXPLORE_SHARDS", 1, env),
		node: env.EXPLORE_NODE?.trim() || null,
		arch: "amd64",
		overrideFalsim: env.FALSIM_OVERRIDE_FALSIM?.trim() || null,
		overrideKernel: env.FALSIM_OVERRIDE_KERNEL?.trim() || null,
		overrideInitrd: env.FALSIM_OVERRIDE_INITRD?.trim() || null,
		knownProbe: [],
		sitesFrom: [],
		localArtifacts: runtime.localArtifacts,
		rootfs: env.FALSIM_ROOTFS?.trim() || runtime.rootfs,
		rootHash: env.FALSIM_ROOT_HASH?.trim() || null,
		hostBRootfs: env.FALSIM_HOST_B_ROOTFS?.trim() || null,
		hostBRootHash: env.FALSIM_HOST_B_ROOT_HASH?.trim() || null,
		reportOut,
		reportHtml,
		reproOut,
		corpusIn,
		corpusOut,
		edgeBuckets: "presence",
		sancovNodes: sancov ? "hosts" : "none",
		s3Faults: true,
		workers: 4,
		auditDrainMs: 3000,
		hostMemMib: null,
		hostDiskMib: 128,
		bucketMemMib: 128,
		bucketDiskMib: 192,
		driverMemMib: null,
		colocateDriver: false,
		vmRounds: 3,
		vmSteps: 24,
		vmVcpus: 2,
		vmHostMemMib: 768,
		vmHostDiskMib: 512,
		clockSkewMs: 250,
		clockDriftPpm: 500,
		dropPpm: 500,
		duplicatePpm: 500,
		edgePausePpm: isVm ? 0 : envInt("EXPLORE_EDGE_PAUSE_PPM", 1000, env),
		edgePauseMode: "adaptive",
		strictProperties: false,
		mode: "guided",
		ops: 36,
		branches: envInt("EXPLORE_BRANCHES", 2000, env),
		timeBudgetS: envInt("EXPLORE_BUDGET_S", 600, env),
		warmMs: null,
		sampleMs: 50,
		seed: 1,
		jobs: isVm ? vmJobs : jobs,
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
		diskReadLatencyUs: 20,
		diskWriteLatencyUs: 50,
		diskFlushLatencyUs: 200,
		diskJitterUs: 50,
		tornPpm: 400_000,
		partialFlushPpm: 400_000,
		ioErrorPpm: isVm ? 0 : envInt("EXPLORE_IO_ERROR_PPM", 0, env),
		diskArmAfterMount: true,
		diskFailWritesOnly: false,
		nemesis: true,
		buggify: true,
		diskFaults: true,
		protectBucket: true,
		minimize: (env.EXPLORE_MINIMIZE ?? "1") === "1",
		minimizeBudgetMs: envInt("EXPLORE_MINIMIZE_BUDGET_MS", 90_000, env),
		minimizeMaxTrials: 32,
		wallTimeoutS: envInt("EXPLORE_WALL_TIMEOUT_S", 300, env),
		runAll: (env.EXPLORE_RUN_ALL ?? "1") === "1",
		maxFailureGroups: envInt("EXPLORE_MAX_GROUPS", 8, env),
		recordMaxGroups: 4,
	};
}

export function summarizeReport(report: CladefsExploreReport): string {
	return (
		`branches=${report.total_branches ?? 0} passed=${report.passed ?? 0} ` +
		`real_failures=${report.real_failures_count} bps=${Number(report.branches_per_sec ?? 0).toFixed(2)} ` +
		`ops_s=${Number(report.chaos_ops_per_sec ?? 0).toFixed(1)} features=${report.features ?? 0} ` +
		`probes=${Array.isArray(report.probes) ? report.probes.length : 0} ` +
		`buggify=${report.buggify_sites ?? 0}`
	);
}

export async function runCladefsExplore(
	suite: string,
	scenario: ScenarioOptions = {},
): Promise<ExploreRunResult> {
	const cfg = buildSuiteConfig(suite, scenario);
	const triggerProbes = [
		...(cfg.defaultTriggerProbes ? DEFAULT_TRIGGER_PROBES : []),
		...cfg.triggerProbe,
	];
	const {
		rootRef,
		rootHash,
		label: rootLabel,
	} = resolveRootfsRef(cfg.rootfs, cfg.rootHash, cfg.backend, "rootfs");
	const hostB = cfg.hostBRootfs
		? resolveRootfsRef(cfg.hostBRootfs, cfg.hostBRootHash, cfg.backend, "host-b rootfs")
		: { rootRef: null, rootHash: null, label: null };

	const { spec, forkAt } = buildClusterSpec(cfg, rootRef, {
		rootHash,
		rootLabel,
		hostBRootRef: hostB.rootRef,
		hostBRootHash: hostB.rootHash,
	});
	const [sancovFilter, sancovNodes] = resolveSancovSelection(cfg.sancovNodes, spec);

	let rawReport: ExploreReport;
	if (cfg.backend === "hotbed") {
		if (!cfg.hotbedUrl) {
			throw new ExploreError("hotbed backend requires HOTBED_FALSIM_URL");
		}
		const knownProbes = collectKnownProbes({
			knownProbes: cfg.knownProbe,
			sitesFrom: cfg.sitesFrom.map(expandUser),
		});
		const options = buildExploreOptions(cfg, forkAt, sancovFilter, sancovNodes, triggerProbes);
		const jobs = Math.max(1, Math.trunc(cfg.jobs || 1));
		const override: HotbedOverride | undefined = normalizeHotbedOverrides({
			falsim: cfg.overrideFalsim ?? undefined,
			kernel: cfg.overrideKernel ?? undefined,
			initrd: cfg.overrideInitrd ?? undefined,
		});
		const backend = new HotbedBackend(cfg.hotbedUrl);
		let activeRunId = "";
		let lastLogMs = 0;

		rawReport = await backend.explore(spec, options, {
			knownProbes,
			shards: Math.max(1, Math.trunc(cfg.shards)),
			arch: cfg.arch,
			node: cfg.node ?? undefined,
			memBytes: estimateHotbedMemBytes(spec, jobs),
			cpus: jobs,
			timeoutSeconds: estimateHotbedTimeoutSeconds(cfg) ?? undefined,
			wantReportHtml: Boolean(cfg.reportHtml),
			wantRepro: Boolean(cfg.reproOut),
			override,
			reportHtml: cfg.reportHtml ? expandUser(cfg.reportHtml) : undefined,
			reproOut: cfg.reproOut ? expandUser(cfg.reproOut) : undefined,
			forwardProgress: {
				label: `falsim ${cfg.suite}`,
				budgetMs: cfg.timeBudgetS > 0 ? cfg.timeBudgetS * 1000 : undefined,
			},
			onStarted: (ev) => {
				activeRunId = ev.run_id;
				const placement = (ev.shards ?? [])
					.map((s) => `shard#${s.shard}@${s.node || "?"}`)
					.join(", ");
				console.log(`=== Hotbed L0 run ${activeRunId} started (${placement || "scheduled"}) ===`);
			},
			onProgress: (ev) => {
				const nowMs = Date.now();
				if (nowMs - lastLogMs >= 10_000) {
					lastLogMs = nowMs;
					console.log(
						`  [L0 ${activeRunId}] branches=${ev.branches} passed=${ev.passed} failed=${ev.failed} ` +
							`bps=${ev.branches_per_sec.toFixed(2)} features=${ev.features} ` +
							`elapsed=${(ev.elapsed_ms / 1000).toFixed(1)}s (${ev.status ?? "running"})`,
					);
				}
			},
		});
	} else {
		if (cfg.localArtifacts) {
			process.env.FALSIM_BIN = cfg.localArtifacts.bin;
			process.env.FALSIM_KERNEL = cfg.localArtifacts.kernel;
			process.env.FALSIM_INITRD = cfg.localArtifacts.initrd;
		}
		const cluster = clusterFromSpec(spec);
		const diskFaults = cfg.diskFaults
			? new DiskFaults({
					readLatencyUs: cfg.diskReadLatencyUs,
					writeLatencyUs: cfg.diskWriteLatencyUs,
					flushLatencyUs: cfg.diskFlushLatencyUs,
					jitterUs: cfg.diskJitterUs,
					tornWriteOnCrashPpm: cfg.tornPpm,
					partialFlushOnCrashPpm: cfg.partialFlushPpm,
					ioErrorPpm: cfg.ioErrorPpm,
					armAfterMount: cfg.diskArmAfterMount,
					failWritesOnly: cfg.diskFailWritesOnly,
				})
			: undefined;

		const exploreOpts: ExploreOptions = {
			mode: cfg.mode,
			branches: cfg.branches,
			sampleMs: cfg.sampleMs,
			seed: cfg.seed,
			jobs: cfg.jobs,
			nemesis: cfg.nemesis,
			buggify: cfg.buggify,
			all: cfg.runAll,
			strictProperties: cfg.strictProperties,
			edgePausePpm: cfg.edgePausePpm,
			edgePauseMode: cfg.edgePauseMode,
			recordFailure: true,
			recordMaxGroups: cfg.recordMaxGroups,
			minimize: cfg.minimize,
			edgeBuckets: cfg.edgeBuckets,
			sancov: sancovFilter,
			...(forkAt.warm_until_signal !== undefined
				? { warmUntilSignal: forkAt.warm_until_signal }
				: {}),
			...(forkAt.warm_ms !== undefined ? { warmMs: forkAt.warm_ms } : {}),
			...(cfg.timeBudgetS ? { timeBudgetMs: cfg.timeBudgetS * 1000 } : {}),
			...(diskFaults !== undefined ? { diskFaults } : {}),
			...(cfg.runAll ? { maxFailureGroups: cfg.maxFailureGroups } : {}),
			...(cfg.minimize
				? {
						minimizeMaxTrials: cfg.minimizeMaxTrials,
						minimizeBudgetMs: cfg.minimizeBudgetMs,
					}
				: {}),
			...(cfg.reproOut ? { reproOut: expandUser(cfg.reproOut) } : {}),
			...(cfg.reportHtml ? { reportHtml: expandUser(cfg.reportHtml) } : {}),
			...(cfg.wallTimeoutS ? { wallTimeoutMs: cfg.wallTimeoutS * 1000 } : {}),
			...(cfg.sitesFrom.length > 0 ? { sitesFrom: cfg.sitesFrom.map(expandUser) } : {}),
			...(cfg.knownProbe.length > 0 ? { knownProbes: [...cfg.knownProbe] } : {}),
			...(sancovNodes && sancovNodes.length > 0 ? { sancovNodes } : {}),
			...(cfg.corpusIn ? { corpusIn: expandUser(cfg.corpusIn) } : {}),
			...(cfg.corpusOut ? { corpusOut: expandUser(cfg.corpusOut) } : {}),
			...(cfg.schedFuzzPpm > 0 ? { schedFuzzPpm: cfg.schedFuzzPpm } : {}),
			...(triggerProbes.length > 0 ? { triggerProbes } : {}),
		};

		try {
			rawReport = await cluster.explore(exploreOpts);
		} finally {
			await cluster.close();
		}
	}

	const outcomes = Array.isArray(rawReport.outcomes) ? rawReport.outcomes : [];
	const failures = outcomes.filter((o) => o.passed === false);
	const timeoutFailures = failures.filter(onlyRanOutOfVirtualTime);
	const realFailures = failures.filter((o) => !onlyRanOutOfVirtualTime(o));
	const aggMaxProbes = aggregateBranchMaxProbes(outcomes);
	const elapsedMs = Number(rawReport.elapsed_ms ?? 0);
	const totalChaosOps = aggMaxProbes.chaos_ops_completed ?? 0;
	const chaosOpsPerSec =
		elapsedMs > 0 && totalChaosOps > 0
			? Math.round((totalChaosOps / (elapsedMs / 1000)) * 100) / 100
			: 0.0;

	const report: CladefsExploreReport = {
		...rawReport,
		real_failures_count: realFailures.length,
		aggregate_max_probes: aggMaxProbes,
		total_chaos_ops: totalChaosOps,
		chaos_ops_per_sec: chaosOpsPerSec,
	};

	const outPath = expandUser(cfg.reportOut);
	fs.mkdirSync(path.dirname(outPath), { recursive: true });
	fs.writeFileSync(outPath, JSON.stringify(report, null, 2));

	const unexplored = whyUnexplored(report, cfg);
	const propertiesFailed = Boolean(report.properties_failed);
	const unmetProperties = Array.isArray(report.unmet_properties) ? report.unmet_properties : [];
	console.log(`=== ${cfg.suite}: ${summarizeReport(report)} (report: ${outPath}) ===`);

	return {
		report,
		realFailures,
		timeoutFailures,
		unexplored,
		propertiesFailed,
		unmetProperties,
	};
}
