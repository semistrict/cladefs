// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! In-process concurrent async chaos orchestrator (`cladefs-chaos-client orchestrate`) for Falsim
//! deterministic exploration.

use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

/// Maximum JSON-lines frame size exchanged between orchestrator and host agents.
pub const MAX_JSON_LINE_BYTES: usize = 256 * 1024;
/// Default capacity in bytes for extent-mode disk cells.
pub const DEFAULT_CELL_CAPACITY: u64 = 8 * 1024 * 1024;
/// Default capacity in bytes for `F_DISK` cells.
pub const DEFAULT_FDISK_CAPACITY: u64 = 256 * 1024;
/// Maximum capacity in bytes for resized `F_DISK` cells.
pub const MAX_FDISK_CAPACITY: u64 = 4 * 1024 * 1024;

/// Return the host OS page size in bytes (falling back to 4096).
pub fn page_size() -> u64 {
    // SAFETY: `sysconf(_SC_PAGESIZE)` is a read-only libc query with no preconditions.
    let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if ps > 0 { ps as u64 } else { 4096 }
}

/// SplitMix64 mixing step used by [`ChaosRng`].
pub fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Deterministic PRNG seeded and periodically remixed from guest `/dev/urandom` (which Falsim
/// controls deterministically per exploration branch).
pub struct ChaosRng {
    state: u64,
}

impl ChaosRng {
    /// Create a generator seeded from `/dev/urandom` mixed with `salt`.
    pub fn from_urandom(salt: u64) -> Self {
        let seed = Self::read_urandom_u64() ^ splitmix64(salt.wrapping_add(1));
        Self { state: if seed == 0 { 0x9e37_79b9_7f4a_7c15 } else { seed } }
    }

    fn read_urandom_u64() -> u64 {
        let mut buf = [0u8; 8];
        // SAFETY: `buf` is a valid writable 8-byte buffer passed to Linux `getrandom(2)`.
        let n = unsafe { libc::getrandom(buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n == 8 {
            let v = u64::from_le_bytes(buf);
            return if v == 0 { 0x9e37_79b9_7f4a_7c15 } else { v };
        }
        0x517c_c1b7_2722_0a95
    }

    /// Mix a fresh draw from `/dev/urandom` into the generator state.
    pub fn remix_urandom(&mut self) {
        self.state ^= Self::read_urandom_u64();
        self.state = splitmix64(self.state);
    }

    /// Return the next pseudo-random `u64`.
    pub fn next_u64(&mut self) -> u64 {
        self.state = splitmix64(self.state);
        self.state
    }

    /// Return a value uniformly in `0..upper` (or `0` when `upper <= 1`).
    pub fn range(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            return 0;
        }
        (self.next_u64() as usize) % upper
    }

    /// Return `true` with probability `pct / 100`.
    pub fn chance(&mut self, pct: u64) -> bool {
        (self.next_u64() % 100) < pct
    }
}

/// Write all bytes to a Tokio `TcpStream` without requiring `tokio/io-util`.
pub async fn tcp_write_all(stream: &TcpStream, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        stream.writable().await?;
        match stream.try_write(data) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "tcp write returned 0 bytes",
                ));
            }
            Ok(n) => data = &data[n..],
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Read one newline-delimited UTF-8 JSON line from a Tokio `TcpStream`.
pub async fn tcp_read_line(
    stream: &TcpStream,
    buf: &mut Vec<u8>,
    max_len: usize,
) -> std::io::Result<Option<String>> {
    loop {
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = buf.drain(..=pos).collect();
            let line = String::from_utf8(line_bytes).map_err(|e| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, format!("utf8: {e}"))
            })?;
            return Ok(Some(line));
        }
        if buf.len() >= max_len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "json line exceeded max_len",
            ));
        }
        stream.readable().await?;
        let mut tmp = [0u8; 4096];
        match stream.try_read(&mut tmp) {
            Ok(0) => {
                if buf.is_empty() {
                    return Ok(None);
                }
                let rem = std::mem::take(buf);
                let line = String::from_utf8(rem).map_err(|e| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, format!("utf8: {e}"))
                })?;
                return Ok(Some(line));
            }
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Serialize `value` as a single JSON line and write it to `stream`.
pub async fn tcp_write_json(stream: &TcpStream, value: &Value) -> std::io::Result<()> {
    let mut line = serde_json::to_string(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    tcp_write_all(stream, line.as_bytes()).await
}

/// Return whether an error message indicates a terminal corruption, panic, or invariant violation.
pub fn is_fatal_message(msg: &str) -> bool {
    let upper = msg.to_ascii_uppercase();
    upper.contains("CORRUPT")
        || upper.contains("DATA_LOSS")
        || upper.contains("DATA LOSS")
        || upper.contains("PANIC")
        || upper.contains("BUGGIFY VIOLATION")
        || upper.contains("ASSERTION FAILED")
        || upper.contains("INVARIANT")
        || upper.contains("SIZE_REGRESSION")
        || upper.contains("RESIZE_LOST")
        || upper.contains("DISCARD_CORRUPT")
        || upper.contains("SIGSEGV")
        || upper.contains("SIGABRT")
}

/// Extract a string field from a JSON object.
pub fn req_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// Extract a `u64` field from a JSON object, falling back to `default`.
pub fn req_u64(v: &Value, key: &str, default: u64) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(default)
}

/// Extract an optional `u64` field from a JSON object.
pub fn req_opt_u64(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(Value::as_u64)
}

/// Extract a `bool` field from a JSON object, falling back to `default`.
pub fn req_bool(v: &Value, key: &str, default: bool) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(default)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Suite {
    ConcurrentControl,
    SamePathCrash,
    DiscardResize,
    MultiVmDensity,
    FullChaos,
    OrderedMode,
    PressureReclaimGc,
    OnlineSweep,
    K8sRollingChurn,
}

impl Suite {
    fn parse(s: &str) -> Result<(Self, String)> {
        let suite = match s {
            "concurrent_control" => Self::ConcurrentControl,
            "same_path_crash" => Self::SamePathCrash,
            "discard_resize" => Self::DiscardResize,
            "multi_vm_density" => Self::MultiVmDensity,
            "full_chaos" | "mixed" => Self::FullChaos,
            "ordered_mode" => Self::OrderedMode,
            "pressure_reclaim_gc" => Self::PressureReclaimGc,
            "online_sweep" => Self::OnlineSweep,
            "k8s_rolling_churn" => Self::K8sRollingChurn,
            other => bail!(
                "unknown --suite {other:?} (expected concurrent_control|same_path_crash|discard_resize|multi_vm_density|full_chaos|ordered_mode|pressure_reclaim_gc|online_sweep|k8s_rolling_churn|mixed)"
            ),
        };
        Ok((suite, s.to_owned()))
    }
}

/// Configuration for an in-process Falsim `orchestrate` run.
#[derive(Clone, Debug)]
pub struct OrchestrateOptions {
    /// Host `cladefs-chaos-client agent` TCP addresses (`ip:9101`).
    pub hosts: Vec<String>,
    /// Optional per-host zone names (`zone-a`, `zone-b`, ...); defaults to `zone-a..`.
    pub zones: Vec<String>,
    /// Workload suite name (`concurrent_control`, `k8s_rolling_churn`, `online_sweep`, ...).
    pub suite: String,
    /// Number of concurrent async worker tasks (clamped to `1..=32`).
    pub workers: usize,
    /// Execution time budget in milliseconds (minimum 100 ms).
    pub budget_ms: u64,
    /// Optional early-cancel flag allowing a caller (such as `uffd_commit_vq`) to stop workers.
    pub stop: Option<Arc<AtomicBool>>,
}

struct OrchestrateConfig {
    hosts: Vec<String>,
    peer_addrs: Vec<String>,
    zones: Vec<String>,
    suite: Suite,
    suite_name: String,
    workers: usize,
    budget_ms: u64,
    stop: Option<Arc<AtomicBool>>,
}

impl OrchestrateConfig {
    fn from_options(opts: OrchestrateOptions) -> Result<Self> {
        ensure!(
            opts.hosts.len() >= 2,
            "orchestrate requires at least 2 host addresses (got {})",
            opts.hosts.len()
        );
        let peer_addrs: Vec<String> = opts.hosts.iter().map(|h| derive_peer_addr(h)).collect();
        let zones: Vec<String> = (0..opts.hosts.len())
            .map(|idx| opts.zones.get(idx).cloned().unwrap_or_else(|| default_zone_name(idx)))
            .collect();
        let (suite, suite_name) = Suite::parse(&opts.suite)?;
        Ok(Self {
            hosts: opts.hosts,
            peer_addrs,
            zones,
            suite,
            suite_name,
            workers: opts.workers.clamp(1, 32),
            budget_ms: opts.budget_ms.max(100),
            stop: opts.stop,
        })
    }
}

fn derive_peer_addr(agent_addr: &str) -> String {
    let ip = agent_addr.rsplit_once(':').map_or(agent_addr, |(h, _)| h);
    format!("{ip}:7000")
}

fn default_zone_name(idx: usize) -> String {
    let letter = char::from(b'a' + (idx % 26) as u8);
    format!("zone-{letter}")
}

fn pick_other_host(rng: &mut ChaosRng, num_hosts: usize, exclude: usize) -> usize {
    if num_hosts <= 1 {
        return 0;
    }
    let step = 1 + rng.range(num_hosts - 1);
    (exclude + step) % num_hosts
}

fn pick_active_host(rng: &mut ChaosRng, draining: &[bool]) -> usize {
    let active: Vec<usize> =
        draining.iter().enumerate().filter_map(|(i, &d)| (!d).then_some(i)).collect();
    if active.is_empty() {
        rng.range(draining.len().max(1))
    } else {
        active[rng.range(active.len())]
    }
}

fn pick_other_active_host(rng: &mut ChaosRng, draining: &[bool], exclude: usize) -> usize {
    let active: Vec<usize> = draining
        .iter()
        .enumerate()
        .filter_map(|(i, &d)| (!d && i != exclude).then_some(i))
        .collect();
    if active.is_empty() {
        pick_other_host(rng, draining.len(), exclude)
    } else {
        active[rng.range(active.len())]
    }
}

/// Parse CLI arguments for `cladefs-chaos-client orchestrate`, returning [`OrchestrateOptions`]
/// and the `--model-out` path.
pub fn parse_orchestrate_cli_args(
    args: &[String],
    usage_str: &str,
) -> Result<(OrchestrateOptions, PathBuf)> {
    let mut positional = Vec::new();
    let mut suite_str = "full_chaos".to_owned();
    let mut workers: usize = 6;
    let mut budget_ms: u64 = 3000;
    let mut model_out = PathBuf::from("/tmp/chaos-model.json");
    let mut zones_arg: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if let Some(val) = arg.strip_prefix("--suite=") {
            suite_str = val.to_owned();
            i += 1;
        } else if arg == "--suite" {
            suite_str = args.get(i + 1).context("--suite requires NAME")?.clone();
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--workers=") {
            workers = val.parse().context("parsing --workers")?;
            i += 1;
        } else if arg == "--workers" {
            workers = args
                .get(i + 1)
                .context("--workers requires N")?
                .parse()
                .context("parsing --workers")?;
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--budget-ms=") {
            budget_ms = val.parse().context("parsing --budget-ms")?;
            i += 1;
        } else if arg == "--budget-ms" {
            budget_ms = args
                .get(i + 1)
                .context("--budget-ms requires MS")?
                .parse()
                .context("parsing --budget-ms")?;
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--model-out=") {
            model_out = PathBuf::from(val);
            i += 1;
        } else if arg == "--model-out" {
            model_out = PathBuf::from(args.get(i + 1).context("--model-out requires PATH")?);
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--zones=") {
            zones_arg = Some(val.to_owned());
            i += 1;
        } else if arg == "--zones" {
            zones_arg = Some(args.get(i + 1).context("--zones requires LIST")?.clone());
            i += 2;
        } else if arg.starts_with('-') {
            bail!("unknown orchestrate flag {arg:?}\n{usage_str}");
        } else {
            positional.push(arg.to_owned());
            i += 1;
        }
    }
    ensure!(
        positional.len() >= 2,
        "orchestrate requires at least <host_addr_1> <host_addr_2> [host_addr_3 ...]\n{usage_str}"
    );
    let hosts = positional;
    let zones: Vec<String> = zones_arg
        .as_deref()
        .map(|raw| raw.split(',').map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    let (_, suite) = Suite::parse(&suite_str)?;
    Ok((OrchestrateOptions { hosts, zones, suite, workers, budget_ms, stop: None }, model_out))
}

#[derive(Default)]
struct Probes {
    ops_completed: AtomicU64,
    commits: AtomicU64,
    cancels: AtomicU64,
    migrations: AtomicU64,
    warm_races: AtomicU64,
    place_races: AtomicU64,
    resizes: AtomicU64,
    verifies: AtomicU64,
    density_vms: AtomicU64,
    density_disconnects: AtomicU64,
}

impl Probes {
    fn inc_ops(&self) -> u64 {
        let v = self.ops_completed.fetch_add(1, Ordering::Relaxed) + 1;
        bucket_cell::buggify::falsim_device::probe("chaos_ops_completed");
        bucket_cell::buggify::falsim_device::probe_max("chaos_ops_completed", v);
        v
    }

    fn add_commits(&self, n: u64) {
        if n == 0 {
            return;
        }
        let v = self.commits.fetch_add(n, Ordering::Relaxed) + n;
        bucket_cell::buggify::falsim_device::probe("chaos_commits");
        bucket_cell::buggify::falsim_device::probe_max("chaos_commits", v);
    }

    fn inc_cancels(&self) {
        let v = self.cancels.fetch_add(1, Ordering::Relaxed) + 1;
        bucket_cell::buggify::falsim_device::probe("chaos_cancels");
        bucket_cell::buggify::falsim_device::probe_max("chaos_cancels", v);
    }

    fn inc_migrations(&self) {
        let v = self.migrations.fetch_add(1, Ordering::Relaxed) + 1;
        bucket_cell::buggify::falsim_device::probe("chaos_migrations");
        bucket_cell::buggify::falsim_device::probe_max("chaos_migrations", v);
    }

    fn inc_warm_races(&self) {
        let v = self.warm_races.fetch_add(1, Ordering::Relaxed) + 1;
        bucket_cell::buggify::falsim_device::probe("chaos_warm_races");
        bucket_cell::buggify::falsim_device::probe_max("chaos_warm_races", v);
    }

    fn inc_place_races(&self) {
        let v = self.place_races.fetch_add(1, Ordering::Relaxed) + 1;
        bucket_cell::buggify::falsim_device::probe("chaos_place_races");
        bucket_cell::buggify::falsim_device::probe_max("chaos_place_races", v);
    }

    fn inc_resizes(&self) {
        self.add_resizes(1);
    }

    fn add_resizes(&self, n: u64) {
        if n == 0 {
            return;
        }
        let v = self.resizes.fetch_add(n, Ordering::Relaxed) + n;
        bucket_cell::buggify::falsim_device::probe("chaos_resizes");
        bucket_cell::buggify::falsim_device::probe_max("chaos_resizes", v);
    }

    fn inc_verifies(&self) {
        let v = self.verifies.fetch_add(1, Ordering::Relaxed) + 1;
        bucket_cell::buggify::falsim_device::probe("chaos_verifies");
        bucket_cell::buggify::falsim_device::probe_max("chaos_verifies", v);
    }

    fn add_density_vms(&self, n: u64) {
        if n == 0 {
            return;
        }
        let v = self.density_vms.fetch_add(n, Ordering::Relaxed) + n;
        bucket_cell::buggify::falsim_device::probe("chaos_density_vms");
        bucket_cell::buggify::falsim_device::probe_max("chaos_density_vms", v);
    }

    fn add_density_disconnects(&self, n: u64) {
        if n == 0 {
            return;
        }
        let v = self.density_disconnects.fetch_add(n, Ordering::Relaxed) + n;
        bucket_cell::buggify::falsim_device::probe("chaos_density_disconnects");
        bucket_cell::buggify::falsim_device::probe_max("chaos_density_disconnects", v);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CellMode {
    Extent,
    Fdisk,
}

#[derive(Clone)]
struct TrackedCell {
    logical_id: String,
    cladefs_id: Option<(u64, u64)>,
    kind: String,
    mode: CellMode,
    fsync_wal: bool,
    deleted: bool,
    expected_min_size: u64,
    expected_min_commits: u64,
    last_wal_commits: u64,
    bucket: String,
    owner_host_idx: usize,
    owner_gen: u64,
    token: u64,
    versions: Vec<u64>,
    last_fdisk_seed: u64,
    last_fdisk_discard_page: u64,
    last_fdisk_tail: Option<(u64, u64)>,
    fdisk_lock: Arc<tokio::sync::Mutex<()>>,
}

impl TrackedCell {
    /// Minimum commit count guaranteed durable across single-node loss: includes confirmed
    /// Peer WAL acknowledgements on `fsync_wal` cells (in addition to cold S3 uploads).
    fn min_durable_commits(&self) -> u64 {
        if self.fsync_wal {
            self.expected_min_commits.max(self.last_wal_commits)
        } else {
            self.expected_min_commits
        }
    }
}

#[derive(Clone)]
struct EphemeralCell {
    tenant: u64,
    cell: u64,
    owner_host_idx: usize,
    /// The move under way, or left so by a host that didn't answer, and where to.
    moving: Option<(usize, String)>,
}

struct SharedModel {
    suite: String,
    hosts: Vec<String>,
    host_buckets: Vec<String>,
    host_draining: Vec<bool>,
    cells: Vec<TrackedCell>,
    ephemerals: Vec<EphemeralCell>,
    next_token: u64,
}

impl SharedModel {
    fn new(suite: Suite, suite_name: String, hosts: Vec<String>) -> Self {
        let num_hosts = hosts.len().max(1);
        // Multi-host Falsim suites default to Peer WAL (`FsyncLevel::Wal`) so every concurrent
        // chaos workload exercises distributed WAL replication, failover, and recovery. Mixed
        // suites retain one `Ordered` cell (also preserving `via_vms` creation coverage), and
        // `OrderedMode` runs the full chaos workload with 100% `FsyncLevel::Ordered` cells.
        let specs: Vec<(CellMode, bool)> = match suite {
            Suite::DiscardResize => {
                vec![(CellMode::Fdisk, true), (CellMode::Fdisk, true), (CellMode::Fdisk, true)]
            }
            Suite::MultiVmDensity => vec![(CellMode::Fdisk, true); 6],
            Suite::FullChaos => {
                vec![(CellMode::Extent, true), (CellMode::Extent, true), (CellMode::Fdisk, true)]
            }
            Suite::OrderedMode => {
                vec![(CellMode::Extent, false), (CellMode::Extent, false), (CellMode::Fdisk, false)]
            }
            Suite::PressureReclaimGc => vec![
                (CellMode::Extent, true),
                (CellMode::Extent, true),
                (CellMode::Extent, false),
                (CellMode::Fdisk, true),
                (CellMode::Fdisk, true),
            ],
            Suite::OnlineSweep => vec![
                (CellMode::Extent, true),
                (CellMode::Extent, true),
                (CellMode::Extent, false),
                (CellMode::Fdisk, true),
            ],
            Suite::K8sRollingChurn => vec![
                (CellMode::Extent, true),
                (CellMode::Extent, true),
                (CellMode::Extent, true),
                (CellMode::Fdisk, true),
                (CellMode::Extent, false),
            ],
            Suite::ConcurrentControl => {
                vec![(CellMode::Extent, true), (CellMode::Extent, true), (CellMode::Extent, false)]
            }
            Suite::SamePathCrash => {
                vec![(CellMode::Extent, true), (CellMode::Extent, true), (CellMode::Extent, true)]
            }
        };
        // In k8s_rolling_churn, seed initial cells on hosts 0..2 before scaling up host-c.
        let seed_hosts = if suite == Suite::K8sRollingChurn { 2.min(num_hosts) } else { num_hosts };
        let cells = specs
            .into_iter()
            .enumerate()
            .map(|(idx, (mode, fsync_wal))| TrackedCell {
                logical_id: format!("cell-{idx}"),
                cladefs_id: None,
                kind: "disk".to_owned(),
                mode,
                fsync_wal,
                deleted: false,
                expected_min_size: 0,
                expected_min_commits: 0,
                last_wal_commits: 0,
                bucket: "cladefs".to_owned(),
                owner_host_idx: idx % seed_hosts,
                owner_gen: 1,
                token: 2 + idx as u64,
                versions: Vec::new(),
                last_fdisk_seed: 0,
                last_fdisk_discard_page: 1,
                last_fdisk_tail: None,
                fdisk_lock: Arc::new(tokio::sync::Mutex::new(())),
            })
            .collect();
        Self {
            suite: suite_name,
            host_buckets: vec!["cladefs".to_owned(); num_hosts],
            host_draining: vec![false; num_hosts],
            hosts,
            cells,
            ephemerals: Vec::new(),
            next_token: 10,
        }
    }

    fn alloc_token(&mut self) -> u64 {
        let t = self.next_token;
        self.next_token += 1;
        t
    }

    fn to_output_json(&self, ops_completed: u64) -> Value {
        let cells: Vec<Value> = self
            .cells
            .iter()
            .filter_map(|c| {
                let (tenant, cell) = c.cladefs_id?;
                let cell_id = format!("{}/{}", base32_id::Short(tenant), base32_id::Short(cell));
                Some(json!({
                    "id": cell_id,
                    "logical_id": c.logical_id,
                    "kind": c.kind,
                    "deleted": c.deleted,
                    "expected_min_size": c.expected_min_size,
                    "expected_min_commits": c.min_durable_commits(),
                    "bucket": c.bucket,
                    "owner_host": self.hosts[c.owner_host_idx],
                }))
            })
            .collect();
        json!({
            "suite": self.suite,
            "ops_completed": ops_completed,
            "cells": cells,
        })
    }
}

struct OrchestrateCtx {
    cfg: OrchestrateConfig,
    model: Arc<Mutex<SharedModel>>,
    probes: Arc<Probes>,
    fatal_flag: Arc<AtomicBool>,
    fatal_msg: Arc<Mutex<Option<String>>>,
    density_burst_locks: Vec<Arc<Mutex<()>>>,
    cancel_notify: Arc<tokio::sync::Notify>,
    deadline: Instant,
}

impl OrchestrateCtx {
    async fn record_fatal(&self, kind: &str, msg: String) {
        if !self.fatal_flag.swap(true, Ordering::AcqRel) {
            bucket_cell::buggify::falsim_device::always_fail(kind, &msg);
            *self.fatal_msg.lock().await = Some(format!("{kind}: {msg}"));
            eprintln!("CHAOS_FATAL [{kind}]: {msg}");
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cfg.stop.as_ref().is_some_and(|s| s.load(Ordering::Acquire))
    }

    async fn wait_cancelled(&self) {
        let Some(stop) = self.cfg.stop.as_ref() else {
            std::future::pending::<()>().await;
            return;
        };
        loop {
            let notified = self.cancel_notify.notified();
            if stop.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    fn is_stopped(&self) -> bool {
        self.fatal_flag.load(Ordering::Acquire)
            || self.is_cancelled()
            || Instant::now() >= self.deadline
    }
}

/// Persistent TCP JSON-lines client per worker to all host agents.
struct AgentClients {
    hosts: Vec<String>,
    conns: Vec<Option<(TcpStream, Vec<u8>)>>,
}

impl AgentClients {
    fn new(hosts: Vec<String>) -> Self {
        let n = hosts.len();
        let mut conns = Vec::with_capacity(n);
        conns.resize_with(n, || None);
        Self { hosts, conns }
    }

    async fn call(
        &mut self,
        ctx: &OrchestrateCtx,
        host_idx: usize,
        req: &Value,
        timeout_dur: Duration,
    ) -> Option<Value> {
        if ctx.is_cancelled() {
            self.conns[host_idx] = None;
            return None;
        }
        let addr = self.hosts[host_idx].clone();
        if self.conns[host_idx].is_none() {
            let connected = tokio::select! {
                biased;
                () = ctx.wait_cancelled() => return None,
                res = tokio::time::timeout(Duration::from_millis(350), TcpStream::connect(&addr)) => res,
            };
            let Ok(Ok(stream)) = connected else {
                return None;
            };
            if ctx.is_cancelled() {
                return None;
            }
            // Latency only: a connection without it still serves.
            let _ = stream.set_nodelay(true);
            self.conns[host_idx] = Some((stream, Vec::with_capacity(4096)));
        }
        let (stream, buf) = self.conns[host_idx].as_mut().expect("connected");
        let io_res = tokio::select! {
            biased;
            () = ctx.wait_cancelled() => {
                self.conns[host_idx] = None;
                return None;
            }
            res = tokio::time::timeout(timeout_dur, async {
                tcp_write_json(stream, req).await?;
                tcp_read_line(stream, buf, MAX_JSON_LINE_BYTES).await
            }) => res,
        };

        let line = match io_res {
            Ok(Ok(Some(line))) => line,
            _ => {
                self.conns[host_idx] = None;
                return None;
            }
        };
        if ctx.is_cancelled() {
            self.conns[host_idx] = None;
            return None;
        }
        let val = match serde_json::from_str::<Value>(line.trim()) {
            Ok(v) => v,
            // An answer not JSON: the connection dropped, answered as none (lost), as chaos
            // may.
            Err(_) => {
                self.conns[host_idx] = None;
                return None;
            }
        };
        if val.get("fatal").and_then(Value::as_bool) == Some(true) {
            let kind = req_str(&val, "kind").unwrap_or("chaos_invariant");
            let err = req_str(&val, "error").unwrap_or("fatal agent error").to_owned();
            ctx.record_fatal(kind, format!("host={} {err}", self.hosts[host_idx])).await;
        }
        Some(val)
    }
}

struct OrchestrateOutcome {
    model: Value,
    summary_line: Option<String>,
}

/// Run the concurrent in-process chaos orchestrator and return the recorded cluster model JSON
/// in memory (for passing directly to [`crate::cluster_audit::audit_cluster`]).
pub fn orchestrate(opts: OrchestrateOptions) -> Result<Value> {
    let outcome = run_orchestrate_inner(opts)?;
    if let Some(summary) = outcome.summary_line {
        bucket_cell::buggify::falsim_device::probe("chaos_oracle_done");
        println!("{summary}");
    }
    Ok(outcome.model)
}

/// Run the concurrent chaos orchestrator for the CLI, atomically writing and renaming `model_out`
/// before announcing completion or emitting `chaos_oracle_done`.
pub fn orchestrate_to_file(opts: OrchestrateOptions, model_out: &std::path::Path) -> Result<()> {
    let outcome = run_orchestrate_inner(opts)?;
    if let Some(parent) = model_out.parent()
        && !parent.as_os_str().is_empty()
    {
        // Its failure shows in the write after, which fails the run.
        let _ = std::fs::create_dir_all(parent);
    }
    let serialized = serde_json::to_string_pretty(&outcome.model)?;
    let tmp_out = model_out.with_extension("json.tmp");
    std::fs::write(&tmp_out, &serialized)
        .with_context(|| format!("writing {}", tmp_out.display()))?;
    std::fs::rename(&tmp_out, model_out)
        .with_context(|| format!("renaming {} -> {}", tmp_out.display(), model_out.display()))?;
    if let Some(summary) = outcome.summary_line {
        bucket_cell::buggify::falsim_device::probe("chaos_oracle_done");
        println!("{summary} model={}", model_out.display());
    }
    Ok(())
}

fn run_orchestrate_inner(opts: OrchestrateOptions) -> Result<OrchestrateOutcome> {
    let cfg = OrchestrateConfig::from_options(opts)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(cfg.workers.clamp(2, 8))
        .enable_all()
        .build()
        .context("building orchestrate tokio runtime")?;
    rt.block_on(orchestrate_main(cfg))
}

async fn orchestrate_main(cfg: OrchestrateConfig) -> Result<OrchestrateOutcome> {
    let model = Arc::new(Mutex::new(SharedModel::new(
        cfg.suite,
        cfg.suite_name.clone(),
        cfg.hosts.clone(),
    )));
    let probes = Arc::new(Probes::default());
    let fatal_flag = Arc::new(AtomicBool::new(false));
    let fatal_msg = Arc::new(Mutex::new(None));

    // 1. Wait for host agents to report Health == ok (prefer all up, require at least one).
    let num_hosts = cfg.hosts.len();
    let mut boot_clients = AgentClients::new(cfg.hosts.clone());
    let mut ready = vec![false; num_hosts];
    let boot_deadline = Instant::now() + Duration::from_secs(20);
    let mut first_ready_at: Option<Instant> = None;
    let density_burst_locks: Vec<Arc<Mutex<()>>> =
        (0..num_hosts).map(|_| Arc::new(Mutex::new(()))).collect();
    struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            if let Some(h) = self.0.take() {
                h.abort();
            }
        }
    }
    let cancel_notify = Arc::new(tokio::sync::Notify::new());
    let _cancel_watcher = AbortOnDrop(cfg.stop.clone().map(|stop_flag| {
        let notify = Arc::clone(&cancel_notify);
        tokio::spawn(async move {
            loop {
                if stop_flag.load(Ordering::Acquire) {
                    notify.notify_waiters();
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
    }));
    let tmp_ctx = Arc::new(OrchestrateCtx {
        cfg,
        model,
        probes,
        fatal_flag,
        fatal_msg,
        density_burst_locks,
        cancel_notify: Arc::clone(&cancel_notify),
        deadline: Instant::now() + Duration::from_secs(3600),
    });

    while Instant::now() < boot_deadline {
        if tmp_ctx.is_cancelled() {
            return Ok(OrchestrateOutcome {
                model: json!({ "cancelled": true }),
                summary_line: None,
            });
        }
        if tmp_ctx.fatal_flag.load(Ordering::Acquire) {
            let msg = tmp_ctx
                .fatal_msg
                .lock()
                .await
                .clone()
                .unwrap_or_else(|| "fatal error during boot".into());
            bail!("{msg}");
        }
        for (h, is_ready) in ready.iter_mut().enumerate() {
            if tmp_ctx.is_cancelled() {
                return Ok(OrchestrateOutcome {
                    model: json!({ "cancelled": true }),
                    summary_line: None,
                });
            }
            if let Some(resp) = boot_clients
                .call(&tmp_ctx, h, &json!({ "op": "Health" }), Duration::from_millis(500))
                .await
            {
                *is_ready = resp.get("ok").and_then(Value::as_bool) == Some(true);
                if let Some(b) = req_str(&resp, "bucket") {
                    tmp_ctx.model.lock().await.host_buckets[h] = b.to_owned();
                }
            }
        }
        if ready.iter().all(|&r| r) {
            break;
        }
        if ready.iter().any(|&r| r) {
            let since = *first_ready_at.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_millis(1200) {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    if tmp_ctx.is_cancelled() {
        return Ok(OrchestrateOutcome { model: json!({ "cancelled": true }), summary_line: None });
    }
    ensure!(ready.iter().any(|&r| r), "no chaos agent became healthy ({:?})", tmp_ctx.cfg.hosts);
    bucket_cell::buggify::falsim_device::probe("cluster_ready");
    // Short pause so Falsim warm_ms snapshot lands cleanly before per-branch urandom seeding.
    tokio::time::sleep(Duration::from_millis(20)).await;
    if tmp_ctx.is_cancelled() {
        return Ok(OrchestrateOutcome { model: json!({ "cancelled": true }), summary_line: None });
    }

    // 2. Seed initial shared working set so all workers collide immediately, BEFORE starting
    // the concurrent chaos budget timer so seeding cannot eat into the worker window.
    if tmp_ctx.cfg.suite == Suite::K8sRollingChurn {
        init_k8s_rolling_churn_peers(&tmp_ctx, &mut boot_clients, &ready, false).await;
    }
    seed_initial_cells(&tmp_ctx, &mut boot_clients, &ready).await;
    if tmp_ctx.is_cancelled() {
        return Ok(OrchestrateOutcome { model: json!({ "cancelled": true }), summary_line: None });
    }
    if tmp_ctx.cfg.suite == Suite::K8sRollingChurn {
        // Establish active cross-host Peer WAL streams and live ephemeral forks on hosts 0..2
        // before dynamically scaling up host-c into the live peer set.
        seed_k8s_rolling_churn_live_state(&tmp_ctx, &mut boot_clients, &ready).await;
        init_k8s_rolling_churn_peers(&tmp_ctx, &mut boot_clients, &ready, true).await;
    }
    if tmp_ctx.cfg.suite == Suite::OnlineSweep {
        seed_online_sweep_v14_state(&tmp_ctx, &mut boot_clients, &ready).await;
    }
    if tmp_ctx.is_cancelled() {
        return Ok(OrchestrateOutcome { model: json!({ "cancelled": true }), summary_line: None });
    }
    if tmp_ctx.fatal_flag.load(Ordering::Acquire) {
        let msg =
            tmp_ctx.fatal_msg.lock().await.clone().unwrap_or_else(|| "fatal seed error".into());
        bail!("{msg}");
    }

    let budget_ms = tmp_ctx.cfg.budget_ms;
    let ctx = Arc::new(OrchestrateCtx {
        cfg: OrchestrateConfig {
            hosts: tmp_ctx.cfg.hosts.clone(),
            peer_addrs: tmp_ctx.cfg.peer_addrs.clone(),
            zones: tmp_ctx.cfg.zones.clone(),
            suite: tmp_ctx.cfg.suite,
            suite_name: tmp_ctx.cfg.suite_name.clone(),
            workers: tmp_ctx.cfg.workers,
            budget_ms,
            stop: tmp_ctx.cfg.stop.clone(),
        },
        model: Arc::clone(&tmp_ctx.model),
        probes: Arc::clone(&tmp_ctx.probes),
        fatal_flag: Arc::clone(&tmp_ctx.fatal_flag),
        fatal_msg: Arc::clone(&tmp_ctx.fatal_msg),
        density_burst_locks: tmp_ctx.density_burst_locks.iter().map(Arc::clone).collect(),
        cancel_notify,
        deadline: Instant::now() + Duration::from_millis(budget_ms),
    });

    // 3. Spawn `--workers` concurrent async worker tasks hammering the shared working set!
    let mut handles = Vec::with_capacity(ctx.cfg.workers + 2);
    for worker_id in 0..ctx.cfg.workers {
        let w_ctx = Arc::clone(&ctx);
        handles.push(tokio::spawn(async move {
            worker_loop(w_ctx, worker_id).await;
        }));
    }
    if ctx.cfg.suite == Suite::OnlineSweep {
        let s_ctx = Arc::clone(&ctx);
        handles.push(tokio::spawn(async move {
            online_sweep_loop(s_ctx).await;
        }));
    }
    if ctx.cfg.suite == Suite::K8sRollingChurn {
        let k_ctx = Arc::clone(&ctx);
        handles.push(tokio::spawn(async move {
            k8s_rolling_churn_loop(k_ctx).await;
        }));
    }
    let mut next_handle = 0;
    while next_handle < handles.len() {
        tokio::select! {
            biased;
            () = ctx.wait_cancelled() => {
                for h in &handles[next_handle..] {
                    h.abort();
                }
                break;
            }
            res = &mut handles[next_handle] => {
                if let Err(e) = res
                    && !ctx.is_cancelled()
                {
                    ctx.record_fatal("worker_panic", format!("worker task panicked: {e}")).await;
                }
                next_handle += 1;
            }
        }
    }

    // Explicit cancellation (e.g. `uffd_commit_vq` aborting after a foreground failure): exit
    // immediately without running final verification or emitting completion probes.
    if ctx.is_cancelled() {
        return Ok(OrchestrateOutcome { model: json!({ "cancelled": true }), summary_line: None });
    }
    if ctx.fatal_flag.load(Ordering::Acquire) {
        let msg = ctx.fatal_msg.lock().await.clone().unwrap_or_else(|| "fatal chaos error".into());
        bail!("{msg}");
    }

    // 4. Final quiescent health + integrity verification pass on all live shared cells.
    if ctx.cfg.suite == Suite::K8sRollingChurn {
        finish_k8s_rolling_churn(&ctx, &mut boot_clients).await;
    }
    final_verification_pass(&ctx, &mut boot_clients).await;
    if ctx.is_cancelled() {
        return Ok(OrchestrateOutcome { model: json!({ "cancelled": true }), summary_line: None });
    }
    if ctx.cfg.suite == Suite::OnlineSweep && !ctx.fatal_flag.load(Ordering::Acquire) {
        finish_online_sweep_and_reverify(&ctx, &mut boot_clients).await;
    }
    if ctx.is_cancelled() {
        return Ok(OrchestrateOutcome { model: json!({ "cancelled": true }), summary_line: None });
    }
    if ctx.fatal_flag.load(Ordering::Acquire) {
        let msg =
            ctx.fatal_msg.lock().await.clone().unwrap_or_else(|| "fatal verification error".into());
        bail!("{msg}");
    }

    // 5. Build the output model JSON with exact schema for in-memory audit (or CLI export).
    let ops_completed = ctx.probes.ops_completed.load(Ordering::Relaxed);
    let model_json = {
        let m = ctx.model.lock().await;
        m.to_output_json(ops_completed)
    };

    let summary_line = format!(
        "CHAOS_ORCHESTRATE_OK suite={} workers={} ops={} commits={} verifies={} cancels={} migrations={} warm_races={} place_races={} resizes={} density_vms={} density_disconnects={}",
        ctx.cfg.suite_name,
        ctx.cfg.workers,
        ops_completed,
        ctx.probes.commits.load(Ordering::Relaxed),
        ctx.probes.verifies.load(Ordering::Relaxed),
        ctx.probes.cancels.load(Ordering::Relaxed),
        ctx.probes.migrations.load(Ordering::Relaxed),
        ctx.probes.warm_races.load(Ordering::Relaxed),
        ctx.probes.place_races.load(Ordering::Relaxed),
        ctx.probes.resizes.load(Ordering::Relaxed),
        ctx.probes.density_vms.load(Ordering::Relaxed),
        ctx.probes.density_disconnects.load(Ordering::Relaxed),
    );
    Ok(OrchestrateOutcome { model: model_json, summary_line: Some(summary_line) })
}

async fn seed_initial_cells(ctx: &OrchestrateCtx, clients: &mut AgentClients, ready: &[bool]) {
    let count = ctx.model.lock().await.cells.len();
    for idx in 0..count {
        if ctx.is_cancelled() || ctx.fatal_flag.load(Ordering::Acquire) {
            return;
        }
        let (mode, fsync_wal, preferred, token) = {
            let m = ctx.model.lock().await;
            let c = &m.cells[idx];
            (c.mode, c.fsync_wal, c.owner_host_idx, c.token)
        };
        let host_idx = if ready.get(preferred).copied().unwrap_or(false) {
            preferred
        } else if let Some(alt) = ready.iter().position(|&r| r) {
            alt
        } else {
            continue;
        };
        let cap = match mode {
            CellMode::Extent => DEFAULT_CELL_CAPACITY,
            CellMode::Fdisk => DEFAULT_FDISK_CAPACITY,
        };
        let req = json!({
            "op": "CreateCell",
            "capacity": cap,
            "token": token,
            "tenant": 0,
            "cell": 0,
            "kind": "disk",
            "fsync": if fsync_wal { "wal" } else { "ordered" },
            "ephemeral": false,
        });
        if let Some(resp) = clients.call(ctx, host_idx, &req, Duration::from_secs(2)).await
            && resp.get("ok").and_then(Value::as_bool) == Some(true)
        {
            let tenant = req_u64(&resp, "tenant", 0);
            let cell = req_u64(&resp, "cell", 0);
            let resp_bucket = req_str(&resp, "bucket").map(str::to_owned);
            if cell != 0 {
                let mut m = ctx.model.lock().await;
                let bucket = resp_bucket.unwrap_or_else(|| m.host_buckets[host_idx].clone());
                let c = &mut m.cells[idx];
                c.cladefs_id = Some((tenant, cell));
                c.bucket = bucket;
                c.owner_host_idx = host_idx;
                c.deleted = false;
                c.expected_min_size = cap;
                c.expected_min_commits = 0;
                c.last_wal_commits = 0;
            }
        }
    }
}

async fn worker_loop(ctx: Arc<OrchestrateCtx>, worker_id: usize) {
    let mut rng = ChaosRng::from_urandom((worker_id as u64 + 1) * 0x9e37_79b9);
    let mut clients = AgentClients::new(ctx.cfg.hosts.clone());
    let mut local_ops = 0u64;

    while !ctx.is_stopped() {
        if local_ops % 4 == 0 {
            rng.remix_urandom();
        }
        local_ops += 1;

        match ctx.cfg.suite {
            Suite::ConcurrentControl => {
                step_concurrent_control(&ctx, &mut clients, &mut rng).await;
            }
            Suite::SamePathCrash => {
                step_same_path_crash(&ctx, &mut clients, &mut rng).await;
            }
            Suite::DiscardResize => {
                step_discard_resize(&ctx, &mut clients, &mut rng).await;
            }
            Suite::MultiVmDensity => {
                step_multi_vm_density(&ctx, &mut clients, &mut rng).await;
            }
            Suite::FullChaos | Suite::OrderedMode => {
                step_full_chaos(&ctx, &mut clients, &mut rng).await;
            }
            Suite::PressureReclaimGc => {
                step_pressure_reclaim_gc(&ctx, &mut clients, &mut rng).await;
            }
            Suite::OnlineSweep => {
                step_online_sweep(&ctx, &mut clients, &mut rng).await;
            }
            Suite::K8sRollingChurn => {
                step_k8s_rolling_churn(&ctx, &mut clients, &mut rng).await;
            }
        }
        ctx.probes.inc_ops();
    }
}

// Shared operation primitives used across suites

async fn ensure_slot_created(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
    slot_idx: usize,
) -> Option<TrackedCell> {
    let (snap, host_idx, tok) = {
        let mut m = ctx.model.lock().await;
        let snap = m.cells[slot_idx].clone();
        if snap.cladefs_id.is_some() && !snap.deleted {
            return Some(snap);
        }
        let host_idx = pick_active_host(rng, &m.host_draining);
        let tok = m.alloc_token();
        (snap, host_idx, tok)
    };
    let cap = match snap.mode {
        CellMode::Extent => DEFAULT_CELL_CAPACITY,
        CellMode::Fdisk => DEFAULT_FDISK_CAPACITY,
    };
    let req = json!({
        "op": "CreateCell",
        "capacity": cap,
        "token": tok,
        "tenant": 0,
        "cell": 0,
        "kind": "disk",
        "fsync": if snap.fsync_wal { "wal" } else { "ordered" },
        "ephemeral": false,
        "via_vms": !snap.fsync_wal && snap.mode == CellMode::Extent && rng.chance(25),
    });
    let resp = clients.call(ctx, host_idx, &req, Duration::from_secs(2)).await?;
    if resp.get("ok").and_then(Value::as_bool) == Some(true) {
        let tenant = req_u64(&resp, "tenant", 0);
        let cell = req_u64(&resp, "cell", 0);
        let resp_bucket = req_str(&resp, "bucket").map(str::to_owned);
        if cell != 0 {
            let mut m = ctx.model.lock().await;
            let bucket = resp_bucket.unwrap_or_else(|| m.host_buckets[host_idx].clone());
            let c = &mut m.cells[slot_idx];
            if c.cladefs_id.is_none() || c.deleted {
                c.cladefs_id = Some((tenant, cell));
                c.bucket = bucket;
                c.deleted = false;
                c.owner_host_idx = host_idx;
                c.owner_gen += 1;
                c.token = tok;
                c.expected_min_size = cap;
                c.expected_min_commits = 0;
                c.last_wal_commits = 0;
                c.versions.clear();
                c.last_fdisk_seed = 0;
                c.last_fdisk_tail = None;
            }
            return Some(c.clone());
        }
    }
    None
}

async fn do_commit_extents(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
    slot_idx: usize,
    force_uploaded: bool,
) {
    let write_lock = {
        let m = ctx.model.lock().await;
        Arc::clone(&m.cells[slot_idx].fdisk_lock)
    };
    let _write_guard = write_lock.lock().await;
    let Some(slot) = ensure_slot_created(ctx, clients, rng, slot_idx).await else {
        return;
    };
    if slot.mode != CellMode::Extent {
        return;
    }
    let Some((tenant, cell)) = slot.cladefs_id else {
        return;
    };
    let uploaded = force_uploaded || if slot.fsync_wal { rng.chance(30) } else { rng.chance(65) };
    let count = 1 + (rng.next_u64() % 4);
    // Mostly small commits, and at times one of 5..=8 blocks (20..=32 KiB).
    let blocks = if rng.chance(25) { 5 + (rng.next_u64() % 4) } else { 1 + (rng.next_u64() % 3) };
    let seed = rng.next_u64().max(1);
    let free_old = rng.chance(30);
    let keep_open = if slot.fsync_wal { rng.chance(95) } else { rng.chance(75) };
    let req = json!({
        "op": "CommitExtents",
        "tenant": tenant,
        "cell": cell,
        "count": count,
        "blocks": blocks,
        "seed": seed,
        "uploaded": uploaded,
        "free_old": free_old,
        "keep_open": keep_open,
    });
    let Some(resp) = clients.call(ctx, slot.owner_host_idx, &req, Duration::from_secs(3)).await
    else {
        return;
    };
    if resp.get("ok").and_then(Value::as_bool) == Some(true) {
        let commits = req_u64(&resp, "commits", 0);
        let committed_now = req_u64(&resp, "committed_now", 0);
        let did_upload = req_bool(&resp, "uploaded", false);
        ctx.probes.add_commits(committed_now);
        let mut m = ctx.model.lock().await;
        let c = &mut m.cells[slot_idx];
        if c.cladefs_id == Some((tenant, cell)) && !c.deleted {
            if did_upload {
                c.expected_min_commits = c.expected_min_commits.max(commits);
            }
            if c.fsync_wal && commits > 0 {
                c.last_wal_commits = c.last_wal_commits.max(commits);
            }
        }
    }
}

async fn do_verify_extents(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
    slot_idx: usize,
    strict_min: bool,
) {
    let slot = {
        let m = ctx.model.lock().await;
        m.cells[slot_idx].clone()
    };
    if slot.deleted || slot.mode != CellMode::Extent {
        return;
    }
    let Some((tenant, cell)) = slot.cladefs_id else {
        return;
    };
    let min_durable = slot.min_durable_commits();
    let req = json!({
        "op": "VerifyExtents",
        "tenant": tenant,
        "cell": cell,
        "expected_min_commits": min_durable,
        "expected_min_size": slot.expected_min_size,
        "strict_min": strict_min,
        "max_extents": 16,
        "keep_open": rng.chance(70),
    });
    let Some(resp) = clients.call(ctx, slot.owner_host_idx, &req, Duration::from_secs(3)).await
    else {
        return;
    };
    if resp.get("ok").and_then(Value::as_bool) == Some(true) {
        ctx.probes.inc_verifies();
        let got_commits = req_u64(&resp, "commits", 0);
        let got_cap = req_u64(&resp, "capacity", 0);
        // Linearizable check: if the cell was not deleted or moved while verify ran, it MUST
        // observe at least the durable (uploaded or Peer WAL-acked) commits and capacity that
        // preceded verify!
        let m = ctx.model.lock().await;
        let cur = &m.cells[slot_idx];
        if cur.cladefs_id == Some((tenant, cell)) && !cur.deleted && cur.owner_gen == slot.owner_gen
        {
            if got_commits < min_durable {
                drop(m);
                ctx.record_fatal(
                    "data_loss",
                    format!(
                        "DATA_LOSS linearizable commit regression on {} ({tenant}/{cell}): got {got_commits} < expected_min {min_durable}",
                        slot.logical_id
                    ),
                )
                .await;
                return;
            }
            if got_cap < slot.expected_min_size {
                drop(m);
                ctx.record_fatal(
                    "size_regression",
                    format!(
                        "DATA_LOSS size regression on {} ({tenant}/{cell}): got {got_cap} < expected_min {}",
                        slot.logical_id, slot.expected_min_size
                    ),
                )
                .await;
            }
        }
    }
}

async fn do_upload_or_sync(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
    slot_idx: usize,
) {
    let slot = {
        let m = ctx.model.lock().await;
        m.cells[slot_idx].clone()
    };
    if slot.deleted {
        return;
    }
    let Some((tenant, cell)) = slot.cladefs_id else {
        return;
    };
    let op = if rng.chance(50) { "UploadCell" } else { "SyncCell" };
    let req = json!({
        "op": op,
        "tenant": tenant,
        "cell": cell,
        "track_commits": slot.mode == CellMode::Extent,
    });
    let Some(resp) = clients.call(ctx, slot.owner_host_idx, &req, Duration::from_secs(3)).await
    else {
        return;
    };
    if let Some(synced) = req_opt_u64(&resp, "synced_commits") {
        // A confirmed `synced_commits` on a live daemon handle is bucket-durable for this
        // non-deleted `(tenant, cell)` regardless of concurrent placement races or a trailing
        // control-RPC timeout after `Commit::Uploaded` succeeded, just like `did_upload`.
        let mut m = ctx.model.lock().await;
        let c = &mut m.cells[slot_idx];
        if c.cladefs_id == Some((tenant, cell)) && !c.deleted {
            c.expected_min_commits = c.expected_min_commits.max(synced);
        }
    }
}

async fn do_make_version_and_warm(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
    slot_idx: usize,
) {
    let slot = {
        let m = ctx.model.lock().await;
        m.cells[slot_idx].clone()
    };
    if slot.deleted {
        return;
    }
    let Some((tenant, cell)) = slot.cladefs_id else {
        return;
    };
    let version = if slot.versions.is_empty() || rng.chance(40) {
        let req = json!({
            "op": "MakeVersion",
            "tenant": tenant,
            "cell": cell,
            "keep_last": 6,
        });
        let Some(resp) = clients.call(ctx, slot.owner_host_idx, &req, Duration::from_secs(2)).await
        else {
            return;
        };
        if resp.get("ok").and_then(Value::as_bool) != Some(true) {
            return;
        }
        let v = req_u64(&resp, "version", 0);
        if v == 0 {
            return;
        }
        // Upload so the version is visible on both hosts!
        let sync_resp = clients
            .call(
                ctx,
                slot.owner_host_idx,
                &json!({
                    "op": "SyncCell",
                    "tenant": tenant,
                    "cell": cell,
                    "track_commits": slot.mode == CellMode::Extent,
                }),
                Duration::from_secs(2),
            )
            .await;
        let synced_commits = sync_resp.as_ref().and_then(|r| req_opt_u64(r, "synced_commits"));
        let mut m = ctx.model.lock().await;
        let c = &mut m.cells[slot_idx];
        if c.cladefs_id == Some((tenant, cell)) && !c.deleted {
            if let Some(synced) = synced_commits {
                c.expected_min_commits = c.expected_min_commits.max(synced);
            }
            if !c.versions.contains(&v) {
                c.versions.push(v);
                if c.versions.len() > 6 {
                    c.versions.remove(0);
                }
            }
        }
        v
    } else {
        slot.versions[rng.range(slot.versions.len())]
    };

    // Fire WarmVersion + ShrinkMemory race across hosts!
    let target_host = rng.range(ctx.cfg.hosts.len());
    let warm_req = json!({
        "op": "WarmVersion",
        "tenant": tenant,
        "cell": cell,
        "version": version,
    });
    // Chaos: call records a fatal answer itself; a lost or refused one is the chaos's.
    let _ = clients.call(ctx, target_host, &warm_req, Duration::from_secs(2)).await;
    ctx.probes.inc_warm_races();

    if rng.chance(55) {
        let target_bytes = if rng.chance(50) { 0 } else { 4 * 1024 * 1024 };
        // Chaos: call records a fatal answer itself; a lost or refused one is the chaos's.
        let _ = clients
            .call(
                ctx,
                target_host,
                &json!({ "op": "ShrinkMemory", "target_bytes": target_bytes }),
                Duration::from_secs(2),
            )
            .await;
    }
}

async fn do_open_close_storm(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
    slot_idx: usize,
) {
    let slot = {
        let m = ctx.model.lock().await;
        m.cells[slot_idx].clone()
    };
    if slot.deleted || slot.mode != CellMode::Extent {
        return;
    }
    let Some((tenant, cell)) = slot.cladefs_id else {
        return;
    };
    let host = slot.owner_host_idx;
    if rng.chance(60) {
        let req = json!({
            "op": "OpenCell",
            "tenant": tenant,
            "cell": cell,
            "force_reopen": rng.chance(30),
            "race_duplicate": rng.chance(35),
        });
        // Chaos: call records a fatal answer itself; a lost or refused one is the chaos's.
        let _ = clients.call(ctx, host, &req, Duration::from_secs(2)).await;
    } else {
        let req = json!({
            "op": "CloseCell",
            "tenant": tenant,
            "cell": cell,
            "drop_local": false,
        });
        // Chaos: call records a fatal answer itself; a lost or refused one is the chaos's.
        let _ = clients.call(ctx, host, &req, Duration::from_secs(2)).await;
    }
}

async fn do_place_or_failover(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
    slot_idx: usize,
    allow_same_host_reattach: bool,
) {
    let (slot, new_tok) = {
        let mut m = ctx.model.lock().await;
        let tok = m.alloc_token();
        (m.cells[slot_idx].clone(), tok)
    };
    if slot.deleted {
        return;
    }
    let Some((tenant, cell)) = slot.cladefs_id else {
        return;
    };
    ctx.probes.inc_place_races();

    // Sync before takeover so uploaded durability invariants advance cleanly.
    if rng.chance(70) {
        let sync_req = json!({
            "op": "SyncCell",
            "tenant": tenant,
            "cell": cell,
            "track_commits": slot.mode == CellMode::Extent,
        });
        if let Some(resp) =
            clients.call(ctx, slot.owner_host_idx, &sync_req, Duration::from_secs(2)).await
            && let Some(synced) = req_opt_u64(&resp, "synced_commits")
        {
            let mut m = ctx.model.lock().await;
            let c = &mut m.cells[slot_idx];
            if c.cladefs_id == Some((tenant, cell)) && !c.deleted {
                c.expected_min_commits = c.expected_min_commits.max(synced);
            }
        }
    }

    let target_host = if allow_same_host_reattach && rng.chance(45) {
        slot.owner_host_idx
    } else {
        let draining = ctx.model.lock().await.host_draining.clone();
        pick_other_active_host(rng, &draining, slot.owner_host_idx)
    };

    if target_host == slot.owner_host_idx && rng.chance(40) {
        // In-place PlaceCell fencing token bump on current host.
        let req = json!({
            "op": "PlaceCell",
            "tenant": tenant,
            "cell": cell,
            "token": new_tok,
        });
        if let Some(resp) = clients.call(ctx, target_host, &req, Duration::from_secs(2)).await
            && resp.get("ok").and_then(Value::as_bool) == Some(true)
        {
            let mut m = ctx.model.lock().await;
            let c = &mut m.cells[slot_idx];
            if c.cladefs_id == Some((tenant, cell)) && !c.deleted && new_tok >= c.token {
                c.owner_host_idx = target_host;
                c.owner_gen += 1;
                c.token = new_tok;
            }
        }
        return;
    }

    // Same-path / cross-host drop + AttachCell (`CreateCell` with explicit `cell != 0`)!
    let cap = slot.expected_min_size.max(match slot.mode {
        CellMode::Extent => DEFAULT_CELL_CAPACITY,
        CellMode::Fdisk => DEFAULT_FDISK_CAPACITY,
    });
    let drop_first = target_host == slot.owner_host_idx || rng.chance(75);
    if drop_first && target_host == slot.owner_host_idx {
        // Invalidate any in-flight generation-scoped checks BEFORE calling `DropCell` on the
        // current owner.
        let mut m = ctx.model.lock().await;
        let c = &mut m.cells[slot_idx];
        if c.cladefs_id == Some((tenant, cell)) && !c.deleted {
            c.owner_gen += 1;
        }
    }
    let req = json!({
        "op": "AttachCell",
        "tenant": tenant,
        "cell": cell,
        "capacity": cap,
        "token": new_tok,
        "kind": "disk",
        "fsync": if slot.fsync_wal { "wal" } else { "ordered" },
        "drop_first": drop_first,
        "place_after": rng.chance(40),
    });
    if let Some(resp) = clients.call(ctx, target_host, &req, Duration::from_secs(3)).await
        && resp.get("ok").and_then(Value::as_bool) == Some(true)
    {
        let old_host = slot.owner_host_idx;
        {
            let mut m = ctx.model.lock().await;
            let c = &mut m.cells[slot_idx];
            if c.cladefs_id == Some((tenant, cell)) && !c.deleted && new_tok >= c.token {
                c.owner_host_idx = target_host;
                c.owner_gen += 1;
                c.token = new_tok;
            }
        }
        if old_host != target_host && rng.chance(60) {
            // Chaos: call records a fatal answer itself; a lost or refused one is the chaos's.
            let _ = clients
                .call(
                    ctx,
                    old_host,
                    &json!({ "op": "CloseCell", "tenant": tenant, "cell": cell, "drop_local": true }),
                    Duration::from_secs(2),
                )
                .await;
        }
    }
}

async fn do_fork_migrate(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
    slot_idx: usize,
) {
    // Either create an ephemeral fork from a version of `slot_idx` OR act on an existing
    // ephemeral fork (Migrate / HandOver / Abort / Delete).
    let existing_eph = {
        let m = ctx.model.lock().await;
        if m.ephemerals.is_empty() {
            None
        } else {
            let i = rng.range(m.ephemerals.len());
            Some((i, m.ephemerals[i].clone()))
        }
    };

    if existing_eph.is_none() || rng.chance(30) {
        let slot = {
            let m = ctx.model.lock().await;
            m.cells[slot_idx].clone()
        };
        if slot.deleted {
            return;
        }
        let Some((tenant, cell)) = slot.cladefs_id else {
            return;
        };
        let (version, ephemeral) = if let Some(&v) = slot.versions.last()
            && rng.chance(75)
        {
            (v, true)
        } else {
            (0, false)
        };
        let host_idx = if version != 0 {
            let draining = ctx.model.lock().await.host_draining.clone();
            pick_active_host(rng, &draining)
        } else {
            slot.owner_host_idx
        };
        let req = json!({
            "op": "ForkCell",
            "tenant": tenant,
            "cell": cell,
            "version": version,
            "ephemeral": ephemeral,
            "warm": version != 0 && rng.chance(60),
        });
        if let Some(resp) = clients.call(ctx, host_idx, &req, Duration::from_secs(3)).await
            && resp.get("ok").and_then(Value::as_bool) == Some(true)
        {
            let f_tenant = req_u64(&resp, "tenant", 0);
            let f_cell = req_u64(&resp, "cell", 0);
            if f_cell != 0 {
                if ephemeral {
                    let delete_excess = {
                        let mut m = ctx.model.lock().await;
                        if m.ephemerals.len() < 4 {
                            m.ephemerals.push(EphemeralCell {
                                tenant: f_tenant,
                                cell: f_cell,
                                owner_host_idx: host_idx,
                                moving: None,
                            });
                            false
                        } else {
                            true
                        }
                    };
                    if delete_excess {
                        // Delete excess fork to keep disk usage bounded (model lock released).
                        let _ = clients
                            .call(
                                ctx,
                                host_idx,
                                &json!({ "op": "DeleteCell", "tenant": f_tenant, "cell": f_cell, "close_first": true }),
                                Duration::from_secs(2),
                            )
                            .await;
                    }
                } else {
                    // Quick write + delete on persistent fork child so Fork+Upload+Delete is exercised.
                    let _ = clients
                        .call(
                            ctx,
                            host_idx,
                            &json!({
                                "op": "CommitExtents",
                                "tenant": f_tenant,
                                "cell": f_cell,
                                "count": 1,
                                "blocks": 1,
                                "seed": rng.next_u64().max(1),
                                "uploaded": true,
                                "keep_open": false,
                            }),
                            Duration::from_secs(2),
                        )
                        .await;
                    // Chaos: call records a fatal answer itself; a lost or refused one is the
                    // chaos's.
                    let _ = clients
                        .call(
                            ctx,
                            host_idx,
                            &json!({ "op": "DeleteCell", "tenant": f_tenant, "cell": f_cell, "close_first": true }),
                            Duration::from_secs(2),
                        )
                        .await;
                }
            }
        }
        return;
    }

    let Some((eph_idx, eph)) = existing_eph else {
        return;
    };
    if rng.chance(12) {
        // Delete the ephemeral child.
        let _ = clients
            .call(
                ctx,
                eph.owner_host_idx,
                &json!({ "op": "DeleteCell", "tenant": eph.tenant, "cell": eph.cell, "close_first": true }),
                Duration::from_secs(2),
            )
            .await;
        let mut m = ctx.model.lock().await;
        if let Some(pos) = m.ephemerals.iter().position(|e| e.cell == eph.cell) {
            m.ephemerals.remove(pos);
        }
    } else {
        // Move the ephemeral cell across hosts: copied ahead, then handed over or given up.
        let src = eph.owner_host_idx;
        let (moving, owner) = match &eph.moving {
            Some((dst, plan)) => {
                let dst = *dst;
                if rng.chance(70)
                    && let Some(started) = move_step(ctx, clients, src, &eph, "start", plan).await
                    && let Some(offered) = req_str(&started, "move")
                {
                    // Refused or lost, its source says next.
                    let _ = move_step(ctx, clients, dst, &eph, "receive", offered).await;
                }
                let settled = move_step(ctx, clients, src, &eph, "abort", plan).await;
                match settled.map(|said| req_bool(&said, "moved", false)) {
                    Some(true) => {
                        // Left there, the source's copy is replaced as the cell comes back.
                        let _ = move_step(ctx, clients, src, &eph, "finish", plan).await;
                        ctx.probes.inc_migrations();
                        (None, dst)
                    }
                    Some(false) => (None, src),
                    None => (eph.moving.clone(), src),
                }
            }
            None => {
                let draining = ctx.model.lock().await.host_draining.clone();
                let dst = pick_other_active_host(rng, &draining, src);
                let Some(plan) = move_begun(ctx, clients, (src, dst), &eph).await else {
                    return;
                };
                (Some((dst, plan)), src)
            }
        };
        let mut m = ctx.model.lock().await;
        if let Some(e) = m.ephemerals.get_mut(eph_idx)
            && e.cell == eph.cell
        {
            (e.moving, e.owner_host_idx) = (moving, owner);
        }
    }
}

/// Asks `host_idx` for a step of the move `moving` of `eph`: its answer, unless it refused it,
/// or gave none.
async fn move_step(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    host_idx: usize,
    eph: &EphemeralCell,
    phase: &str,
    moving: &str,
) -> Option<Value> {
    let req = json!({ "op": "MigrateCell", "tenant": eph.tenant, "cell": eph.cell, "phase": phase, "move": moving });
    let reply = clients.call(ctx, host_idx, &req, Duration::from_secs(3)).await?;
    req_bool(&reply, "ok", false).then_some(reply)
}

/// Plans the move of `eph` from `src` to `dst`, and has it copied ahead.
async fn move_begun(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    (src, dst): (usize, usize),
    eph: &EphemeralCell,
) -> Option<String> {
    let target = move_step(ctx, clients, dst, eph, "incarnation", "").await?;
    let req = json!({
        "op": "MigrateCell",
        "tenant": eph.tenant,
        "cell": eph.cell,
        "phase": "plan",
        "incarnation": req_u64(&target, "incarnation", 0),
        "peer": ctx.cfg.peer_addrs[src],
    });
    let planned = clients.call(ctx, src, &req, Duration::from_secs(3)).await?;
    let plan = req_str(&planned, "move")?.to_owned();
    // Copied ahead or not, the hand-over copies what is left.
    let _ = move_step(ctx, clients, dst, eph, "pre-copy", &plan).await;
    Some(plan)
}

async fn do_block_discard_resize(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
    slot_idx: usize,
) {
    let fdisk_lock = {
        let m = ctx.model.lock().await;
        Arc::clone(&m.cells[slot_idx].fdisk_lock)
    };
    let _fdisk_guard = fdisk_lock.lock().await;
    let Some(slot) = ensure_slot_created(ctx, clients, rng, slot_idx).await else {
        return;
    };
    if slot.mode != CellMode::Fdisk {
        return;
    }
    let Some((tenant, cell)) = slot.cladefs_id else {
        return;
    };
    let ps = page_size();
    let cur_min = slot.expected_min_size.max(DEFAULT_FDISK_CAPACITY);
    let step = ((1 + (rng.next_u64() % 4)) * 64 * 1024).max(ps);
    let new_size = if rng.chance(75) && cur_min < MAX_FDISK_CAPACITY {
        (cur_min + step).min(MAX_FDISK_CAPACITY).next_multiple_of(ps)
    } else {
        cur_min
    };
    let seed = rng.next_u64().max(1);
    let discard_page = rng.next_u64() % 4;
    // Clear exact shadow page expectation before issuing a multi-step local-commit + UNMAP +
    // upload sequence: if a transient fault interrupts after step 2 (`COMMIT_DIRTY`), the cell
    // legally holds step 2's committed pages rather than the previous completed run's pages.
    // We re-arm `last_fdisk_seed` below once `COMMIT_UPLOADED` succeeds atomically, while
    // `expected_min_size` remains monotonically enforced across all outcomes.
    {
        let mut m = ctx.model.lock().await;
        let c = &mut m.cells[slot_idx];
        if c.cladefs_id == Some((tenant, cell)) {
            c.last_fdisk_seed = 0;
            c.last_fdisk_tail = None;
        }
    }
    let req = json!({
        "op": "BlockDiscardAndResize",
        "tenant": tenant,
        "cell": cell,
        "new_size": new_size,
        "expected_min_size": slot.expected_min_size,
        "strict_min": false,
        "seed": seed,
        "discard_page": discard_page,
        "verify_reopen": true,
        "verify_only": false,
    });
    let Some(resp) = clients.call(ctx, slot.owner_host_idx, &req, Duration::from_secs(5)).await
    else {
        return;
    };
    if resp.get("ok").and_then(Value::as_bool) == Some(true) {
        let final_size = req_u64(&resp, "size", cur_min);
        let dp = req_u64(&resp, "discard_page", discard_page);
        if req_bool(&resp, "resized", false) {
            ctx.probes.inc_resizes();
        }
        ctx.probes.add_commits(1);
        ctx.probes.inc_verifies();

        let mut m = ctx.model.lock().await;
        let c = &mut m.cells[slot_idx];
        if c.cladefs_id == Some((tenant, cell)) && !c.deleted && c.owner_gen == slot.owner_gen {
            if final_size < slot.expected_min_size {
                drop(m);
                ctx.record_fatal(
                    "size_regression",
                    format!(
                        "DATA_LOSS fdisk size regression on {} ({tenant}/{cell}): got {final_size} < expected_min {}",
                        slot.logical_id, slot.expected_min_size
                    ),
                )
                .await;
                return;
            }
            c.expected_min_size = c.expected_min_size.max(final_size);
            c.expected_min_commits += 1;
            c.last_fdisk_seed = seed;
            c.last_fdisk_discard_page = dp;
            if let (Some(tp), Some(ts)) =
                (req_opt_u64(&resp, "tail_page"), req_opt_u64(&resp, "tail_seed"))
            {
                c.last_fdisk_tail = Some((tp, ts));
            }
        }
    }
}

async fn do_cancel_mid_rpc(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
    slot_idx: usize,
    rpcs: &[&str],
) {
    let (slot, tok) = {
        let mut m = ctx.model.lock().await;
        let tok = m.alloc_token();
        (m.cells[slot_idx].clone(), tok)
    };
    let Some((tenant, cell)) = slot.cladefs_id else {
        return;
    };
    let target_rpc = rpcs[rng.range(rpcs.len())];
    // Never send raw `vms_write` to an F_DISK cell (which holds a BlockDevice binary root).
    let target_rpc = if target_rpc == "vms_write" && slot.mode != CellMode::Extent {
        "upload"
    } else {
        target_rpc
    };
    let host_idx = rng.range(ctx.cfg.hosts.len());
    let peer_idx = pick_other_host(rng, ctx.cfg.hosts.len(), host_idx);
    let peer = ctx.cfg.peer_addrs[peer_idx].clone();
    let delay_ms = rng.next_u64() % 16;
    let close_socket = rng.chance(50);
    let version = slot.versions.last().copied().unwrap_or(1);
    let req = json!({
        "op": "CancelMidRpc",
        "target_rpc": target_rpc,
        "delay_ms": delay_ms,
        "close_socket": close_socket,
        "tenant": tenant,
        "cell": cell,
        "version": version,
        "token": tok,
        "peer": peer,
        "fsync": if slot.fsync_wal { "wal" } else { "ordered" },
        "capacity": slot.expected_min_size.max(DEFAULT_CELL_CAPACITY),
        "seed": rng.next_u64().max(1),
    });
    // Chaos: call records a fatal answer itself; a lost or refused one is the chaos's.
    let _ = clients.call(ctx, host_idx, &req, Duration::from_secs(2)).await;
    ctx.probes.inc_cancels();
}

async fn do_delete_and_recreate_slot(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
    slot_idx: usize,
) {
    // Keep slot 0 alive throughout the entire run so monotonic commits/size are verified end-to-end.
    if slot_idx == 0 {
        return;
    }
    let prev = {
        let mut m = ctx.model.lock().await;
        let c = &mut m.cells[slot_idx];
        if c.deleted {
            return;
        }
        let snap = c.clone();
        c.deleted = true;
        c.owner_gen += 1;
        snap
    };
    if let Some((tenant, cell)) = prev.cladefs_id {
        // Chaos: call records a fatal answer itself; a lost or refused one is the chaos's.
        let _ = clients
            .call(
                ctx,
                prev.owner_host_idx,
                &json!({ "op": "DeleteCell", "tenant": tenant, "cell": cell, "close_first": true }),
                Duration::from_secs(2),
            )
            .await;
        for h in 0..ctx.cfg.hosts.len() {
            if h == prev.owner_host_idx {
                continue;
            }
            // Chaos: call records a fatal answer itself; a lost or refused one is the chaos's.
            let _ = clients
                .call(
                    ctx,
                    h,
                    &json!({ "op": "DeleteCell", "tenant": tenant, "cell": cell, "close_first": true, "drop_only": true }),
                    Duration::from_secs(2),
                )
                .await;
        }
    }
    // Created or not: the slot is tried again at its next step.
    let _ = ensure_slot_created(ctx, clients, rng, slot_idx).await;
}

// Suite dispatchers

async fn step_concurrent_control(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
) {
    let slot_idx = rng.range(3);
    let roll = rng.range(100);
    if roll < 18 {
        do_commit_extents(ctx, clients, rng, slot_idx, false).await;
    } else if roll < 32 {
        do_make_version_and_warm(ctx, clients, rng, slot_idx).await;
    } else if roll < 45 {
        do_open_close_storm(ctx, clients, rng, slot_idx).await;
    } else if roll < 58 {
        do_place_or_failover(ctx, clients, rng, slot_idx, true).await;
    } else if roll < 73 {
        do_fork_migrate(ctx, clients, rng, slot_idx).await;
    } else if roll < 88 {
        do_cancel_mid_rpc(
            ctx,
            clients,
            rng,
            slot_idx,
            &[
                "warm_version",
                "place_cell",
                "migrate",
                "create_cell",
                "fork",
                "upload",
                "shrink_memory",
                "vms_write",
            ],
        )
        .await;
    } else if roll < 96 {
        do_verify_extents(ctx, clients, rng, slot_idx, false).await;
    } else {
        do_upload_or_sync(ctx, clients, rng, slot_idx).await;
    }
}

async fn step_same_path_crash(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
) {
    let slot_idx = rng.range(3);
    let roll = rng.range(100);
    if roll < 26 {
        // Mix Peer WAL commits (`Commit::Ordered` on `Fsync::Wal`) with uploaded commits so both
        // peer-replicated tails and durable `expected_min_commits` are exercised across crashes.
        let force_uploaded = rng.chance(40);
        do_commit_extents(ctx, clients, rng, slot_idx, force_uploaded).await;
    } else if roll < 52 {
        // Drop + re-attach on exact same `(tenant, cell)` path across both hosts!
        do_place_or_failover(ctx, clients, rng, slot_idx, true).await;
        do_verify_extents(ctx, clients, rng, slot_idx, false).await;
    } else if roll < 68 {
        do_open_close_storm(ctx, clients, rng, slot_idx).await;
    } else if roll < 80 {
        do_verify_extents(ctx, clients, rng, slot_idx, false).await;
    } else if roll < 90 {
        do_cancel_mid_rpc(
            ctx,
            clients,
            rng,
            slot_idx,
            &["create_cell", "place_cell", "fork", "upload", "vms_write"],
        )
        .await;
    } else if roll < 96 {
        do_fork_migrate(ctx, clients, rng, slot_idx).await;
    } else {
        do_delete_and_recreate_slot(ctx, clients, rng, slot_idx).await;
    }
}

async fn step_discard_resize(ctx: &OrchestrateCtx, clients: &mut AgentClients, rng: &mut ChaosRng) {
    let slot_idx = rng.range(3);
    let roll = rng.range(100);
    if roll < 56 {
        do_block_discard_resize(ctx, clients, rng, slot_idx).await;
    } else if roll < 74 {
        do_place_or_failover(ctx, clients, rng, slot_idx, true).await;
    } else if roll < 84 {
        // Standalone gRPC ResizeCell race!
        let slot = {
            let m = ctx.model.lock().await;
            m.cells[slot_idx].clone()
        };
        if !slot.deleted
            && let Some((tenant, cell)) = slot.cladefs_id
        {
            let ps = page_size();
            let next_cap = (slot.expected_min_size.max(DEFAULT_FDISK_CAPACITY) + 64 * 1024)
                .min(MAX_FDISK_CAPACITY)
                .next_multiple_of(ps);
            if let Some(resp) = clients
                .call(
                    ctx,
                    slot.owner_host_idx,
                    &json!({ "op": "ResizeCell", "tenant": tenant, "cell": cell, "capacity": next_cap }),
                    Duration::from_secs(2),
                )
                .await
                && resp.get("ok").and_then(Value::as_bool) == Some(true)
            {
                ctx.probes.inc_resizes();
                // `ResizeCell` flushes the capacity commit locally (`LocalCell::set_capacity`
                // calls `self.flush()`, not bucket upload). Only promote `next_cap` into the
                // cross-failover durable `expected_min_size` once `UploadCell` confirms it
                // landed in the bucket under the same owner generation; otherwise a concurrent
                // takeover on the peer host can legally fence this host before the resize
                // uploads.
                if let Some(up) = clients
                    .call(
                        ctx,
                        slot.owner_host_idx,
                        &json!({ "op": "UploadCell", "tenant": tenant, "cell": cell }),
                        Duration::from_secs(2),
                    )
                    .await
                    && up.get("ok").and_then(Value::as_bool) == Some(true)
                {
                    let mut m = ctx.model.lock().await;
                    let c = &mut m.cells[slot_idx];
                    if c.cladefs_id == Some((tenant, cell))
                        && !c.deleted
                        && c.owner_gen == slot.owner_gen
                    {
                        c.expected_min_size = c.expected_min_size.max(next_cap);
                    }
                }
            }
        }
    } else if roll < 92 {
        do_cancel_mid_rpc(
            ctx,
            clients,
            rng,
            slot_idx,
            &["resize", "upload", "place_cell", "shrink_memory"],
        )
        .await;
    } else {
        do_upload_or_sync(ctx, clients, rng, slot_idx).await;
    }
}

async fn do_multi_vm_density_burst(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
) {
    // At most one 6-VM burst per host at a time so peak RAM & FD usage stay bounded while
    // other workers concurrently pile ShrinkMemory(0), ResizeCell, PlaceCell, and CancelMidRpc
    // onto the active burst!
    let num_hosts = ctx.cfg.hosts.len();
    let preferred = rng.range(num_hosts);
    let mut acquired = None;
    for offset in 0..num_hosts {
        let h = (preferred + offset) % num_hosts;
        if let Ok(g) = ctx.density_burst_locks[h].clone().try_lock_owned() {
            acquired = Some((h, g));
            break;
        }
    }
    let Some((host_idx, _burst_guard)) = acquired else {
        // Chaos: call records a fatal answer itself; a lost or refused one is the chaos's.
        let _ = clients
            .call(
                ctx,
                preferred,
                &json!({ "op": "ShrinkMemory", "target_bytes": 0 }),
                Duration::from_secs(2),
            )
            .await;
        return;
    };

    let slot_count = ctx.model.lock().await.cells.len();
    for idx in 0..slot_count {
        let needs_create = {
            let m = ctx.model.lock().await;
            m.cells[idx].cladefs_id.is_none() || m.cells[idx].deleted
        };
        if needs_create {
            // Created or not: the slot is tried again at its next step.
            let _ = ensure_slot_created(ctx, clients, rng, idx).await;
        }
    }

    // Gather up to 4 live `CellMode::Fdisk` slots owned by `host_idx` in canonical order.
    let candidates: Vec<(usize, Arc<tokio::sync::Mutex<()>>)> = {
        let m = ctx.model.lock().await;
        m.cells
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                !c.deleted
                    && c.mode == CellMode::Fdisk
                    && c.cladefs_id.is_some()
                    && c.owner_host_idx == host_idx
            })
            .take(4)
            .map(|(idx, c)| (idx, Arc::clone(&c.fdisk_lock)))
            .collect()
    };

    let mut locked_slots: Vec<(usize, TrackedCell, tokio::sync::OwnedMutexGuard<()>)> =
        Vec::with_capacity(candidates.len());
    for (idx, lock) in candidates {
        if let Ok(guard) = lock.try_lock_owned() {
            let snap = {
                let m = ctx.model.lock().await;
                m.cells[idx].clone()
            };
            if !snap.deleted
                && snap.mode == CellMode::Fdisk
                && snap.cladefs_id.is_some()
                && snap.owner_host_idx == host_idx
            {
                locked_slots.push((idx, snap, guard));
            }
        }
    }

    let ps = page_size();
    let mut cell_reqs: Vec<Value> = Vec::with_capacity(locked_slots.len());
    {
        let mut m = ctx.model.lock().await;
        for (slot_idx, snap, _) in &locked_slots {
            let Some((tenant, cell)) = snap.cladefs_id else {
                continue;
            };
            let cur_min = snap.expected_min_size.max(DEFAULT_FDISK_CAPACITY);
            let step = ((1 + (rng.next_u64() % 2)) * 256 * 1024).max(ps);
            let new_size = if rng.chance(85) && cur_min < MAX_FDISK_CAPACITY {
                (cur_min + step).min(MAX_FDISK_CAPACITY).next_multiple_of(ps)
            } else {
                cur_min
            };
            let discard_page = rng.next_u64() % 4;
            // Clear exact shadow page expectation before issuing multi-step burst; re-armed
            // below when a clean full `COMMIT_UPLOADED` completes.
            let c = &mut m.cells[*slot_idx];
            if c.cladefs_id == Some((tenant, cell)) {
                c.last_fdisk_seed = 0;
                c.last_fdisk_tail = None;
            }
            cell_reqs.push(json!({
                "tenant": tenant,
                "cell": cell,
                "new_size": new_size,
                "expected_min_size": snap.expected_min_size,
                "strict_min": true,
                "discard_page": discard_page,
            }));
        }
    }

    let seed = rng.next_u64().max(1);
    let req = json!({
        "op": "MultiVmBurst",
        "seed": seed,
        "shrink_rounds": 3,
        "cells": cell_reqs,
    });
    let Some(resp) = clients.call(ctx, host_idx, &req, Duration::from_secs(8)).await else {
        return;
    };
    if resp.get("ok").and_then(Value::as_bool) != Some(true) {
        return;
    }

    ctx.probes.add_density_vms(req_u64(&resp, "vms_started", 0));
    ctx.probes.add_density_disconnects(req_u64(&resp, "disconnects", 0));
    ctx.probes.add_resizes(req_u64(&resp, "resizes", 0));

    if let Some(arr) = resp.get("cells").and_then(Value::as_array) {
        for item in arr {
            if item.get("ok").and_then(Value::as_bool) != Some(true) {
                continue;
            }
            let tenant = req_u64(item, "tenant", 0);
            let cell = req_u64(item, "cell", 0);
            let Some((slot_idx, snap, _)) =
                locked_slots.iter().find(|(_, s, _)| s.cladefs_id == Some((tenant, cell)))
            else {
                continue;
            };
            let final_size = req_u64(item, "size", snap.expected_min_size);
            let uploaded = req_bool(item, "uploaded", false);
            let disconnected = req_bool(item, "disconnected", false);
            let dp = req_u64(item, "discard_page", 1);
            let cell_seed = req_u64(item, "seed", seed);
            let tail = match (req_opt_u64(item, "tail_page"), req_opt_u64(item, "tail_seed")) {
                (Some(tp), Some(ts)) => Some((tp, ts)),
                _ => None,
            };

            if final_size < snap.expected_min_size {
                ctx.record_fatal(
                    "size_regression",
                    format!(
                        "DATA_LOSS density size regression on {} ({tenant}/{cell}): got {final_size} < expected_min {}",
                        snap.logical_id, snap.expected_min_size
                    ),
                )
                .await;
                return;
            }

            if uploaded {
                ctx.probes.add_commits(1);
                ctx.probes.inc_verifies();
                let mut m = ctx.model.lock().await;
                let c = &mut m.cells[*slot_idx];
                if c.cladefs_id == Some((tenant, cell))
                    && !c.deleted
                    && c.owner_gen == snap.owner_gen
                {
                    c.expected_min_size = c.expected_min_size.max(final_size);
                    c.expected_min_commits += 1;
                    if !disconnected {
                        c.last_fdisk_seed = cell_seed;
                        c.last_fdisk_discard_page = dp;
                        c.last_fdisk_tail = tail;
                    }
                }
            }
        }
    }
}

async fn step_multi_vm_density(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
) {
    let slot_count = ctx.model.lock().await.cells.len();
    let slot_idx = rng.range(slot_count);
    let roll = rng.range(100);
    if roll < 55 {
        do_multi_vm_density_burst(ctx, clients, rng).await;
    } else if roll < 72 {
        let fdisk_lock = {
            let m = ctx.model.lock().await;
            Arc::clone(&m.cells[slot_idx].fdisk_lock)
        };
        let _guard = fdisk_lock.lock().await;
        do_place_or_failover(ctx, clients, rng, slot_idx, true).await;
    } else if roll < 82 {
        do_block_discard_resize(ctx, clients, rng, slot_idx).await;
    } else if roll < 90 {
        do_cancel_mid_rpc(
            ctx,
            clients,
            rng,
            slot_idx,
            &["resize", "upload", "place_cell", "shrink_memory"],
        )
        .await;
    } else if roll < 96 {
        let host_idx = rng.range(ctx.cfg.hosts.len());
        // Chaos: call records a fatal answer itself; a lost or refused one is the chaos's.
        let _ = clients
            .call(
                ctx,
                host_idx,
                &json!({ "op": "ShrinkMemory", "target_bytes": 0 }),
                Duration::from_secs(2),
            )
            .await;
    } else {
        do_upload_or_sync(ctx, clients, rng, slot_idx).await;
    }
}

async fn step_full_chaos(ctx: &OrchestrateCtx, clients: &mut AgentClients, rng: &mut ChaosRng) {
    let slot_idx = rng.range(3);
    let mode = {
        let m = ctx.model.lock().await;
        m.cells[slot_idx].mode
    };
    if mode == CellMode::Fdisk {
        let roll = rng.range(100);
        if roll < 62 {
            do_block_discard_resize(ctx, clients, rng, slot_idx).await;
        } else if roll < 82 {
            do_place_or_failover(ctx, clients, rng, slot_idx, true).await;
        } else if roll < 92 {
            do_cancel_mid_rpc(ctx, clients, rng, slot_idx, &["resize", "upload", "place_cell"])
                .await;
        } else {
            do_upload_or_sync(ctx, clients, rng, slot_idx).await;
        }
        return;
    }

    let roll = rng.range(100);
    if roll < 20 {
        do_commit_extents(ctx, clients, rng, slot_idx, false).await;
    } else if roll < 34 {
        do_place_or_failover(ctx, clients, rng, slot_idx, true).await;
    } else if roll < 46 {
        do_make_version_and_warm(ctx, clients, rng, slot_idx).await;
    } else if roll < 58 {
        do_fork_migrate(ctx, clients, rng, slot_idx).await;
    } else if roll < 70 {
        do_verify_extents(ctx, clients, rng, slot_idx, false).await;
    } else if roll < 76 {
        do_set_disk_governance(ctx, clients, rng).await;
    } else if roll < 82 {
        do_stream_abuse(ctx, clients, rng, slot_idx).await;
    } else if roll < 90 {
        do_cancel_mid_rpc(
            ctx,
            clients,
            rng,
            slot_idx,
            &[
                "warm_version",
                "place_cell",
                "migrate",
                "create_cell",
                "fork",
                "upload",
                "vms_write",
            ],
        )
        .await;
    } else if roll < 95 {
        do_open_close_storm(ctx, clients, rng, slot_idx).await;
    } else {
        do_upload_or_sync(ctx, clients, rng, slot_idx).await;
    }
}

/// High-churn extent write burst -> forced `ShrinkMemory(0)` reclaim/eviction -> cold readback
/// verification across up to 32 extents to catch evicted-piece `ENOENT` and stale-cache bugs.
async fn do_pressure_reclaim_burst(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
    slot_idx: usize,
) {
    let write_lock = {
        let m = ctx.model.lock().await;
        Arc::clone(&m.cells[slot_idx].fdisk_lock)
    };
    let _write_guard = write_lock.lock().await;
    let Some(slot) = ensure_slot_created(ctx, clients, rng, slot_idx).await else {
        return;
    };
    if slot.mode != CellMode::Extent {
        return;
    }
    let Some((tenant, cell)) = slot.cladefs_id else {
        return;
    };

    let uploaded = rng.chance(55);
    let count = 4 + (rng.next_u64() % 5);
    let blocks = 2 + (rng.next_u64() % 5);
    let req = json!({
        "op": "CommitExtents",
        "tenant": tenant,
        "cell": cell,
        "count": count,
        "blocks": blocks,
        "seed": rng.next_u64().max(1),
        "uploaded": uploaded,
        "free_old": true,
        "keep_open": false,
    });
    if let Some(resp) = clients.call(ctx, slot.owner_host_idx, &req, Duration::from_secs(4)).await
        && resp.get("ok").and_then(Value::as_bool) == Some(true)
    {
        let commits = req_u64(&resp, "commits", 0);
        let committed_now = req_u64(&resp, "committed_now", 0);
        let did_upload = req_bool(&resp, "uploaded", false);
        ctx.probes.add_commits(committed_now);
        bucket_cell::buggify::falsim_device::probe("pressure_reclaim_burst_ok");
        let mut m = ctx.model.lock().await;
        let c = &mut m.cells[slot_idx];
        if c.cladefs_id == Some((tenant, cell)) && !c.deleted {
            if did_upload {
                c.expected_min_commits = c.expected_min_commits.max(commits);
            }
            if c.fsync_wal && commits > 0 {
                c.last_wal_commits = c.last_wal_commits.max(commits);
            }
        }
    }

    // Immediately pressure memory governor + part cache on the owner host to force reclaim/evict.
    let _ = clients
        .call(
            ctx,
            slot.owner_host_idx,
            &json!({ "op": "ShrinkMemory", "target_bytes": 0 }),
            Duration::from_secs(2),
        )
        .await;

    // Cold-readback verify across up to 32 extents to fault reclaimed/evicted pieces back in.
    let cur = {
        let m = ctx.model.lock().await;
        m.cells[slot_idx].clone()
    };
    if cur.deleted || cur.cladefs_id != Some((tenant, cell)) {
        return;
    }
    let min_durable = cur.min_durable_commits();
    let vreq = json!({
        "op": "VerifyExtents",
        "tenant": tenant,
        "cell": cell,
        "expected_min_commits": min_durable,
        "expected_min_size": cur.expected_min_size,
        "strict_min": false,
        "max_extents": 32,
        "keep_open": false,
    });
    if let Some(resp) = clients.call(ctx, cur.owner_host_idx, &vreq, Duration::from_secs(4)).await
        && resp.get("ok").and_then(Value::as_bool) == Some(true)
    {
        let got_commits = req_u64(&resp, "commits", 0);
        let got_cap = req_u64(&resp, "capacity", 0);
        let m = ctx.model.lock().await;
        let now = &m.cells[slot_idx];
        if now.cladefs_id == Some((tenant, cell)) && !now.deleted && now.owner_gen == cur.owner_gen
        {
            if got_commits < min_durable {
                drop(m);
                ctx.record_fatal(
                    "data_loss",
                    format!(
                        "DATA_LOSS pressure-reclaim commit regression on {} ({tenant}/{cell}): got {got_commits} < expected_min {min_durable}",
                        cur.logical_id
                    ),
                )
                .await;
                return;
            }
            if got_cap < cur.expected_min_size {
                drop(m);
                ctx.record_fatal(
                    "size_regression",
                    format!(
                        "DATA_LOSS pressure-reclaim size regression on {} ({tenant}/{cell}): got {got_cap} < expected_min {}",
                        cur.logical_id, cur.expected_min_size
                    ),
                )
                .await;
                return;
            }
        }
        drop(m);
        ctx.probes.inc_verifies();
        bucket_cell::buggify::falsim_device::probe("pressure_reclaim_verify_ok");
    }
}

/// Multi-hop fork chain (`root -> c1 -> c2 -> c3`) mixing `MakeVersion`, writes, uploads,
/// `ShrinkMemory(0)`, and deleting intermediate ancestors while verifying the deepest leaf
/// under concurrent `cladefs-gc` sweeps.
async fn do_deep_fork_chain(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
    slot_idx: usize,
) {
    let Some(slot) = ensure_slot_created(ctx, clients, rng, slot_idx).await else {
        return;
    };
    if slot.deleted || slot.mode != CellMode::Extent {
        return;
    }
    let Some((mut cur_t, mut cur_c)) = slot.cladefs_id else {
        return;
    };
    let mut cur_host = slot.owner_host_idx;
    let mut created: Vec<(usize, u64, u64)> = Vec::new();
    let hops = 2 + rng.range(2); // 2 or 3 nested fork hops

    for hop in 0..hops {
        let use_ver = rng.chance(60);
        let mut version = 0u64;
        if use_ver
            && let Some(vresp) = clients
                .call(
                    ctx,
                    cur_host,
                    &json!({ "op": "MakeVersion", "tenant": cur_t, "cell": cur_c, "keep_last": 4 }),
                    Duration::from_secs(2),
                )
                .await
            && vresp.get("ok").and_then(Value::as_bool) == Some(true)
        {
            version = req_u64(&vresp, "version", 0);
        }
        let ephemeral = hop + 1 == hops && version != 0 && rng.chance(50);
        let next_host = if version != 0 && rng.chance(50) {
            pick_other_host(rng, ctx.cfg.hosts.len(), cur_host)
        } else {
            cur_host
        };
        let freq = json!({
            "op": "ForkCell",
            "tenant": cur_t,
            "cell": cur_c,
            "version": version,
            "ephemeral": ephemeral,
            "warm": version != 0 && rng.chance(50),
        });
        let Some(fresp) = clients.call(ctx, next_host, &freq, Duration::from_secs(3)).await else {
            break;
        };
        if fresp.get("ok").and_then(Value::as_bool) != Some(true) {
            break;
        }
        let nt = req_u64(&fresp, "tenant", 0);
        let nc = req_u64(&fresp, "cell", 0);
        if nc == 0 {
            break;
        }
        created.push((next_host, nt, nc));
        // Write + upload 2 extents on each generation so every layer owns segments.
        let _ = clients
            .call(
                ctx,
                next_host,
                &json!({
                    "op": "CommitExtents",
                    "tenant": nt,
                    "cell": nc,
                    "count": 2,
                    "blocks": 2,
                    "seed": rng.next_u64().max(1),
                    "uploaded": !ephemeral,
                    "free_old": true,
                    "keep_open": false,
                }),
                Duration::from_secs(3),
            )
            .await;
        cur_host = next_host;
        cur_t = nt;
        cur_c = nc;
    }

    if created.len() >= 2 {
        bucket_cell::buggify::falsim_device::probe("pressure_deep_fork_chain");
        // Delete intermediate ancestors first, shrink memory, then verify deepest leaf still reads!
        let (leaf_host, leaf_t, leaf_c) = *created.last().unwrap();
        for &(h, t, c) in &created[..created.len() - 1] {
            // Chaos: call records a fatal answer itself; a lost or refused one is the chaos's.
            let _ = clients
                .call(
                    ctx,
                    h,
                    &json!({ "op": "DeleteCell", "tenant": t, "cell": c, "close_first": true }),
                    Duration::from_secs(2),
                )
                .await;
        }
        // Chaos: call records a fatal answer itself; a lost or refused one is the chaos's.
        let _ = clients
            .call(
                ctx,
                leaf_host,
                &json!({ "op": "ShrinkMemory", "target_bytes": 0 }),
                Duration::from_secs(2),
            )
            .await;
        if let Some(vresp) = clients
            .call(
                ctx,
                leaf_host,
                &json!({
                    "op": "VerifyExtents",
                    "tenant": leaf_t,
                    "cell": leaf_c,
                    "expected_min_commits": 0,
                    "expected_min_size": 0,
                    "strict_min": false,
                    "max_extents": 24,
                    "keep_open": false,
                }),
                Duration::from_secs(3),
            )
            .await
            && vresp.get("ok").and_then(Value::as_bool) == Some(true)
        {
            ctx.probes.inc_verifies();
            bucket_cell::buggify::falsim_device::probe("pressure_deep_fork_leaf_verified");
        }
        // Chaos: call records a fatal answer itself; a lost or refused one is the chaos's.
        let _ = clients
            .call(
                ctx,
                leaf_host,
                &json!({ "op": "DeleteCell", "tenant": leaf_t, "cell": leaf_c, "close_first": true }),
                Duration::from_secs(2),
            )
            .await;
    } else {
        for (h, t, c) in created {
            // Chaos: call records a fatal answer itself; a lost or refused one is the chaos's.
            let _ = clients
                .call(
                    ctx,
                    h,
                    &json!({ "op": "DeleteCell", "tenant": t, "cell": c, "close_first": true }),
                    Duration::from_secs(2),
                )
                .await;
        }
    }
}

async fn do_set_disk_governance(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
) {
    let host_idx = rng.range(ctx.cfg.hosts.len());
    let disk_id = if rng.chance(50) { "disk-0" } else { "disk-1" };
    let tight = rng.chance(55);
    let req = if tight {
        json!({
            "op": "SetDiskGovernance",
            "disk_id": disk_id,
            "cap_bytes": if rng.chance(50) { 4 * 1024 * 1024 } else { 8 * 1024 * 1024 },
            "cache_cap_bytes": 256 * 1024,
            "dirty_budget_bytes": 256 * 1024,
            "headroom_percent": 10,
        })
    } else {
        json!({
            "op": "SetDiskGovernance",
            "disk_id": disk_id,
            "cap_bytes": 48 * 1024 * 1024,
            "cache_cap_bytes": 4 * 1024 * 1024,
            "clear_dirty_budget": true,
            "headroom_percent": 10,
        })
    };
    // Chaos: call records a fatal answer itself; a lost or refused one is the chaos's.
    let _ = clients.call(ctx, host_idx, &req, Duration::from_secs(2)).await;
}

async fn do_stream_abuse(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
    slot_idx: usize,
) {
    let Some(snap) = ensure_slot_created(ctx, clients, rng, slot_idx).await else {
        return;
    };
    let Some((tenant, cell)) = snap.cladefs_id else {
        return;
    };
    let seed = rng.next_u64().max(1);
    let req = json!({
        "op": "StreamAbuse",
        "tenant": tenant,
        "cell": cell,
        "seed": seed,
    });
    // Chaos: call records a fatal answer itself; a lost or refused one is the chaos's.
    let _ = clients.call(ctx, snap.owner_host_idx, &req, Duration::from_secs(4)).await;
}

async fn step_pressure_reclaim_gc(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
) {
    let slot_count = ctx.model.lock().await.cells.len();
    let slot_idx = rng.range(slot_count);
    let mode = {
        let m = ctx.model.lock().await;
        m.cells[slot_idx].mode
    };
    if mode == CellMode::Fdisk {
        let roll = rng.range(100);
        if roll < 42 {
            do_block_discard_resize(ctx, clients, rng, slot_idx).await;
        } else if roll < 58 {
            let host_idx = rng.range(ctx.cfg.hosts.len());
            // Chaos: call records a fatal answer itself; a lost or refused one is the chaos's.
            let _ = clients
                .call(
                    ctx,
                    host_idx,
                    &json!({ "op": "ShrinkMemory", "target_bytes": 0 }),
                    Duration::from_secs(2),
                )
                .await;
        } else if roll < 70 {
            do_set_disk_governance(ctx, clients, rng).await;
        } else if roll < 80 {
            do_stream_abuse(ctx, clients, rng, slot_idx).await;
        } else if roll < 90 {
            let fdisk_lock = {
                let m = ctx.model.lock().await;
                Arc::clone(&m.cells[slot_idx].fdisk_lock)
            };
            let _guard = fdisk_lock.lock().await;
            do_place_or_failover(ctx, clients, rng, slot_idx, true).await;
        } else {
            do_cancel_mid_rpc(
                ctx,
                clients,
                rng,
                slot_idx,
                &["resize", "upload", "place_cell", "shrink_memory"],
            )
            .await;
        }
        return;
    }

    let roll = rng.range(100);
    if roll < 26 {
        do_pressure_reclaim_burst(ctx, clients, rng, slot_idx).await;
    } else if roll < 42 {
        do_deep_fork_chain(ctx, clients, rng, slot_idx).await;
    } else if roll < 54 {
        do_set_disk_governance(ctx, clients, rng).await;
    } else if roll < 66 {
        do_stream_abuse(ctx, clients, rng, slot_idx).await;
    } else if roll < 76 {
        do_make_version_and_warm(ctx, clients, rng, slot_idx).await;
    } else if roll < 85 {
        do_fork_migrate(ctx, clients, rng, slot_idx).await;
    } else if roll < 92 {
        do_place_or_failover(ctx, clients, rng, slot_idx, true).await;
    } else if roll < 96 {
        do_cancel_mid_rpc(
            ctx,
            clients,
            rng,
            slot_idx,
            &["shrink_memory", "upload", "fork", "migrate", "warm_version"],
        )
        .await;
    } else {
        do_upload_or_sync(ctx, clients, rng, slot_idx).await;
    }
}

// Online storage 14 -> 15 ratchet + challenger-writes host-lease sweep suite

const ONLINE_SWEEP_BUCKET_URL: &str = "s3://cladefs";

fn open_sweep_bucket() -> Result<Arc<bucket_cell::object_bucket::ObjectBucket>> {
    bucket_cell::object_bucket::ObjectBucket::from_url(ONLINE_SWEEP_BUCKET_URL)
        .map(Arc::new)
        .map_err(|err| anyhow::anyhow!("{err}"))
}

async fn sweep_bucket_formats()
-> std::result::Result<Result<Option<bucket_cell::metadata::Metadata>>, tokio::task::JoinError> {
    tokio::spawn(async move {
        let bucket = open_sweep_bucket()?;
        bucket_cell::gates::metadata(&*bucket).await.map_err(Into::into)
    })
    .await
}

async fn sweep_ratchet_bucket(
    storage: u32,
) -> std::result::Result<Result<bucket_cell::gates::Ratcheted>, tokio::task::JoinError> {
    tokio::spawn(async move {
        let bucket = open_sweep_bucket()?;
        bucket_cell::gates::ratchet(&*bucket, storage).await.map_err(Into::into)
    })
    .await
}

async fn sweep_convert_storage(
    mut options: bucket_cell::upgrade::Options,
) -> std::result::Result<Result<bucket_cell::upgrade::Report>, tokio::task::JoinError> {
    // Emit `sweep_online_*` coverage probes through `falsim_device` even when running inside
    // `--config=musl-x86_64` `//tools/falsim:exploration` (which omits `--cfg=falsim_cov`).
    options.emit_falsim_probes = true;
    let handle = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        handle.block_on(async move {
            let vars = extent_keys::kms::Vars::from_env()
                .map_err(|err| anyhow::anyhow!("{err}"))?
                .shared();
            let bucket = open_sweep_bucket()?;
            let kms = async |bucket_cell::upgrade::Named { identity, registry }| {
                let entry = registry.iter().flat_map(|registry| &registry.buckets).find(|entry| {
                    identity.is_some_and(|ours| (ours.number, ours.id) == (entry.number, entry.id))
                });
                let kms =
                    bucket_cell::bucket_kms::for_home_bucket(entry, &vars, || Ok(bucket.clone()))
                        .map_err(bucket_cell::Error::Kms)?;
                if let (Some(kms), Some(identity)) = (kms.bucket(), identity) {
                    kms.identify(identity.id);
                }
                Ok(bucket_cell::keys::CachingKms::new(kms.shared()))
            };
            bucket_cell::upgrade::convert(&*bucket, kms, options).await.map_err(Into::into)
        })
    })
    .await
}

/// Populates real storage-14 / layout-46 cells before the online ratchet fires:
/// - slot 0: written, versioned, forked into a live persistent child (slot 4, kept open on the
///   peer host), then slot 0 is cleanly closed (`drop_local: true`) so it becomes a closed
///   layout-46 fork ancestor of an open child (`sweep_online_skip_ancestor`).
/// - slot 1: written and kept actively open across the ratchet (`#7816` ratchet settle +
///   host-lease pong + `sweep_online_skip_open`).
/// - slot 2: written and cleanly closed (`drop_local: true`) so `open_host == None` and the
///   online sweeper converts it immediately once `ratchet_settle` elapses.
/// - slot 3 (`Fdisk`): written once so an F_DISK layout-46 cell is also in play.
async fn seed_online_sweep_v14_state(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    ready: &[bool],
) {
    match sweep_bucket_formats().await {
        Ok(Ok(Some(meta))) => {
            if meta.storage == formats::gates::OLDEST_WRITABLE_STORAGE {
                bucket_cell::buggify::falsim_device::probe("online_sweep_started_v14");
            } else {
                ctx.record_fatal(
                    "online_sweep_not_v14",
                    format!(
                        "expected bucket at storage {} before ratchet, found storage {} ({:?})",
                        formats::gates::OLDEST_WRITABLE_STORAGE,
                        meta.storage,
                        meta.storage_versions
                    ),
                )
                .await;
                return;
            }
        }
        // Transient bucket/partition errors during initial v14 check are retried by the sweep loop.
        Ok(Ok(None) | Err(_)) => {}
        Err(err) => {
            ctx.record_fatal("online_sweep_panic", format!("seed metadata task panicked: {err}"))
                .await;
            return;
        }
    }
    let mut rng = ChaosRng::from_urandom(0x5eed_0014_57ee_b001);
    let slots: Vec<TrackedCell> = {
        let m = ctx.model.lock().await;
        m.cells.clone()
    };

    // Slot 0: write uploaded extents, make a version, fork persistent child (kept open),
    // then cleanly close/drop parent slot 0.
    if let Some(parent) = slots.first()
        && let Some((tenant, cell)) = parent.cladefs_id
    {
        do_commit_extents(ctx, clients, &mut rng, 0, true).await;
        if let Some(vresp) = clients
            .call(
                ctx,
                parent.owner_host_idx,
                &json!({ "op": "MakeVersion", "tenant": tenant, "cell": cell, "keep_last": 6 }),
                Duration::from_secs(2),
            )
            .await
            && vresp.get("ok").and_then(Value::as_bool) == Some(true)
        {
            let ver = req_u64(&vresp, "version", 0);
            if ver != 0 {
                // Best-effort sync so peer host sees the version under storage 14.
                let _ = clients
                    .call(
                        ctx,
                        parent.owner_host_idx,
                        &json!({ "op": "SyncCell", "tenant": tenant, "cell": cell }),
                        Duration::from_secs(2),
                    )
                    .await;
                let child_host = (0..ready.len())
                    .find(|&h| h != parent.owner_host_idx && ready[h])
                    .unwrap_or(parent.owner_host_idx);
                if let Some(fresp) = clients
                    .call(
                        ctx,
                        child_host,
                        &json!({
                            "op": "ForkCell",
                            "tenant": tenant,
                            "cell": cell,
                            "version": ver,
                            "ephemeral": false,
                            "fsync": "wal",
                        }),
                        Duration::from_secs(3),
                    )
                    .await
                    && fresp.get("ok").and_then(Value::as_bool) == Some(true)
                {
                    let f_tenant = req_u64(&fresp, "tenant", 0);
                    let f_cell = req_u64(&fresp, "cell", 0);
                    if f_cell != 0 {
                        let child_idx = {
                            let mut m = ctx.model.lock().await;
                            let tok = m.alloc_token();
                            let idx = m.cells.len();
                            let bucket = m.host_buckets[child_host].clone();
                            m.cells.push(TrackedCell {
                                logical_id: format!("cell-fork-{idx}"),
                                cladefs_id: Some((f_tenant, f_cell)),
                                kind: "disk".to_owned(),
                                mode: CellMode::Extent,
                                fsync_wal: true,
                                deleted: false,
                                expected_min_size: DEFAULT_CELL_CAPACITY,
                                expected_min_commits: 0,
                                last_wal_commits: 0,
                                bucket,
                                owner_host_idx: child_host,
                                owner_gen: 1,
                                token: tok,
                                versions: Vec::new(),
                                last_fdisk_seed: 0,
                                last_fdisk_discard_page: 1,
                                last_fdisk_tail: None,
                                fdisk_lock: Arc::new(tokio::sync::Mutex::new(())),
                            });
                            idx
                        };
                        // Write to forked child and keep it open across the ratchet!
                        if let Some(cresp) = clients
                            .call(
                                ctx,
                                child_host,
                                &json!({
                                    "op": "CommitExtents",
                                    "tenant": f_tenant,
                                    "cell": f_cell,
                                    "count": 2,
                                    "blocks": 2,
                                    "seed": rng.next_u64().max(1),
                                    "uploaded": true,
                                    "keep_open": true,
                                }),
                                Duration::from_secs(3),
                            )
                            .await
                            && cresp.get("ok").and_then(Value::as_bool) == Some(true)
                        {
                            let commits = req_u64(&cresp, "commits", 0);
                            ctx.probes.add_commits(2);
                            let mut m = ctx.model.lock().await;
                            if let Some(c) = m.cells.get_mut(child_idx) {
                                c.expected_min_commits = c.expected_min_commits.max(commits);
                            }
                        }
                    }
                }
                // Cleanly close & drop parent slot 0 so it sits closed with an open child.
                let _ = clients
                    .call(
                        ctx,
                        parent.owner_host_idx,
                        &json!({
                            "op": "CloseCell",
                            "tenant": tenant,
                            "cell": cell,
                            "drop_local": true,
                        }),
                        Duration::from_secs(2),
                    )
                    .await;
            }
        }
    }

    // Slot 1: write uploaded extents and keep it actively open across the ratchet.
    if let Some(open_slot) = slots.get(1)
        && let Some((tenant, cell)) = open_slot.cladefs_id
    {
        if let Some(cresp) = clients
            .call(
                ctx,
                open_slot.owner_host_idx,
                &json!({
                    "op": "CommitExtents",
                    "tenant": tenant,
                    "cell": cell,
                    "count": 2,
                    "blocks": 2,
                    "seed": rng.next_u64().max(1),
                    "uploaded": true,
                    "keep_open": true,
                }),
                Duration::from_secs(3),
            )
            .await
            && cresp.get("ok").and_then(Value::as_bool) == Some(true)
        {
            let commits = req_u64(&cresp, "commits", 0);
            ctx.probes.add_commits(2);
            let mut m = ctx.model.lock().await;
            if let Some(c) = m.cells.get_mut(1) {
                c.expected_min_commits = c.expected_min_commits.max(commits);
            }
        }
    }

    // Slot 2: write uploaded extents and cleanly drop it (`open_host == None`).
    if let Some(closed_slot) = slots.get(2)
        && let Some((tenant, cell)) = closed_slot.cladefs_id
    {
        do_commit_extents(ctx, clients, &mut rng, 2, true).await;
        // Cleanly release slot 2 so the online sweeper sees a closed layout-46 cell.
        let _ = clients
            .call(
                ctx,
                closed_slot.owner_host_idx,
                &json!({
                    "op": "CloseCell",
                    "tenant": tenant,
                    "cell": cell,
                    "drop_local": true,
                }),
                Duration::from_secs(2),
            )
            .await;
    }

    // Slot 3 (Fdisk): seed a storage-14 F_DISK write.
    if slots.len() > 3 {
        do_block_discard_resize(ctx, clients, &mut rng, 3).await;
    }
}

async fn run_one_online_sweep(
    ctx: &OrchestrateCtx,
    options: bucket_cell::upgrade::Options,
    label: &str,
) -> Option<bucket_cell::upgrade::Report> {
    let res = match sweep_convert_storage(options).await {
        Ok(res) => res,
        Err(err) => {
            ctx.record_fatal("online_sweep_panic", format!("{label}: sweep task panicked: {err}"))
                .await;
            return None;
        }
    };
    match res {
        Ok(report) => {
            if !report.blocked.is_empty() {
                ctx.record_fatal(
                    "online_sweep_blocked",
                    format!("{label}: online sweep reported blocked objects: {:?}", report.blocked),
                )
                .await;
                return None;
            }
            if report.done {
                match sweep_bucket_formats().await {
                    Ok(Ok(Some(meta))) => {
                        let expected: std::collections::BTreeSet<u32> =
                            [formats::gates::CURRENT_STORAGE].into();
                        if meta.storage != formats::gates::CURRENT_STORAGE
                            || meta.storage_versions != expected
                        {
                            ctx.record_fatal(
                                "online_sweep_bad_metadata",
                                format!(
                                    "{label}: report.done=true but metadata is storage={} storage_versions={:?}",
                                    meta.storage, meta.storage_versions
                                ),
                            )
                            .await;
                            return None;
                        }
                        bucket_cell::buggify::falsim_device::probe("sweep_online_done");
                    }
                    Ok(Ok(None)) => {
                        ctx.record_fatal(
                            "online_sweep_bad_metadata",
                            format!("{label}: report.done=true but metadata.json is missing"),
                        )
                        .await;
                        return None;
                    }
                    Ok(Err(err)) => {
                        let msg = format!("{err:#}");
                        if msg.contains("metadata.json:")
                            || msg.contains("no bucket of cladefs's")
                            || is_fatal_message(&msg)
                        {
                            ctx.record_fatal(
                                "online_sweep_bad_metadata",
                                format!("{label}: metadata read failed after done: {msg}"),
                            )
                            .await;
                        }
                        // Never accept `done = true` without a confirmed metadata reread
                        // (review #2037 #7963).
                        return None;
                    }
                    Err(err) => {
                        ctx.record_fatal(
                            "online_sweep_panic",
                            format!("{label}: metadata check task panicked: {err}"),
                        )
                        .await;
                        return None;
                    }
                }
            }
            Some(report)
        }
        // Transient S3 / partition / bucket-unreachable errors are expected during active
        // nemesis faults; fatal corruption or format violations surface via `report.blocked`.
        Err(err) => {
            let msg = format!("{err:#}");
            if is_fatal_message(&msg) {
                ctx.record_fatal("online_sweep_corrupt", format!("{label}: {msg}")).await;
            }
            None
        }
    }
}

async fn try_ratchet_to_current(ctx: &OrchestrateCtx) -> bool {
    match sweep_ratchet_bucket(formats::gates::CURRENT_STORAGE).await {
        Ok(Ok(_)) => {
            bucket_cell::buggify::falsim_device::probe("online_sweep_ratcheted");
            true
        }
        Ok(Err(err)) => {
            let msg = format!("{err:#}");
            if is_fatal_message(&msg) {
                ctx.record_fatal("online_sweep_ratchet_fatal", msg).await;
            }
            false
        }
        Err(err) => {
            ctx.record_fatal("online_sweep_panic", format!("ratchet task panicked: {err}")).await;
            false
        }
    }
}

/// Background task running online ratchet (14 -> 15) and repeated online `sweep-storage`
/// passes concurrently with active chaos workers, host crashes/restarts, partitions, S3
/// faults, and `cladefs-gc`.
async fn online_sweep_loop(ctx: Arc<OrchestrateCtx>) {
    // Give workers a brief head-start on storage 14 before ratcheting online.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut ratcheted = false;
    while !ctx.is_stopped() && !ratcheted {
        if try_ratchet_to_current(&ctx).await {
            ratcheted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    if !ratcheted || ctx.is_stopped() {
        return;
    }

    // Immediate pre-settle sweep: exercises `#7816` skipping freshly ratcheted layout-46 heads
    // whose daemons have not yet observed storage 15 and stamped `open_host`.
    let pre_opts = bucket_cell::upgrade::Options {
        dry_run: false,
        at_once: 8,
        lease_wait: Duration::from_millis(1500),
        lease_poll: Duration::from_millis(100),
        ratchet_settle: Duration::from_millis(1000),
        emit_falsim_probes: true,
    };
    let mut passes = 0u64;
    if run_one_online_sweep(&ctx, pre_opts, "pre_settle").await.is_some() {
        passes += 1;
        bucket_cell::buggify::falsim_device::probe("online_sweep_pass_ok");
        bucket_cell::buggify::falsim_device::probe_max("online_sweep_passes", passes);
    }

    // Repeated online sweeps racing with live writers, closes, forks, failovers, crashes,
    // partitions, and concurrent GC.
    let live_opts = bucket_cell::upgrade::Options {
        dry_run: false,
        at_once: 8,
        lease_wait: Duration::from_millis(1500),
        lease_poll: Duration::from_millis(100),
        ratchet_settle: Duration::from_millis(700),
        emit_falsim_probes: true,
    };
    while !ctx.is_stopped() {
        if run_one_online_sweep(&ctx, live_opts, "mid_chaos").await.is_some() {
            passes += 1;
            bucket_cell::buggify::falsim_device::probe("online_sweep_pass_ok");
            bucket_cell::buggify::falsim_device::probe_max("online_sweep_passes", passes);
        }
        if !ctx.is_stopped() {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }
}

async fn step_online_sweep(ctx: &OrchestrateCtx, clients: &mut AgentClients, rng: &mut ChaosRng) {
    let slot_count = ctx.model.lock().await.cells.len();
    let slot_idx = rng.range(slot_count);
    let mode = {
        let m = ctx.model.lock().await;
        m.cells[slot_idx].mode
    };
    if mode == CellMode::Fdisk {
        let roll = rng.range(100);
        if roll < 58 {
            do_block_discard_resize(ctx, clients, rng, slot_idx).await;
        } else if roll < 78 {
            do_place_or_failover(ctx, clients, rng, slot_idx, true).await;
        } else {
            do_upload_or_sync(ctx, clients, rng, slot_idx).await;
        }
        return;
    }

    let roll = rng.range(100);
    if roll < 26 {
        // Mix uploaded and ordered commits while holding or releasing the cell open.
        let uploaded = rng.chance(60);
        do_commit_extents(ctx, clients, rng, slot_idx, uploaded).await;
    } else if roll < 42 {
        // Cleanly drop/close the cell (`drop_local: true`) so `open_host` clears to `None`
        // and the concurrent sweeper sees a cleanly closed cell, or reopen it!
        let slot = {
            let m = ctx.model.lock().await;
            m.cells[slot_idx].clone()
        };
        if !slot.deleted
            && let Some((tenant, cell)) = slot.cladefs_id
        {
            if rng.chance(55) {
                // Chaos: call records a fatal answer itself; a lost or refused one is the chaos's.
                let _ = clients
                    .call(
                        ctx,
                        slot.owner_host_idx,
                        &json!({
                            "op": "CloseCell",
                            "tenant": tenant,
                            "cell": cell,
                            "drop_local": true,
                        }),
                        Duration::from_secs(2),
                    )
                    .await;
            } else {
                do_open_close_storm(ctx, clients, rng, slot_idx).await;
            }
        }
    } else if roll < 58 {
        do_place_or_failover(ctx, clients, rng, slot_idx, true).await;
    } else if roll < 72 {
        do_verify_extents(ctx, clients, rng, slot_idx, false).await;
    } else if roll < 84 {
        do_make_version_and_warm(ctx, clients, rng, slot_idx).await;
    } else if roll < 94 {
        do_fork_migrate(ctx, clients, rng, slot_idx).await;
    } else {
        do_upload_or_sync(ctx, clients, rng, slot_idx).await;
    }
}

/// After chaos ends and all live cells pass byte-for-byte verification:
/// 1. Ensure the bucket is ratcheted to storage 15.
/// 2. Cleanly drop all tracked persistent cells and delete tracked ephemeral cells on
///    reachable hosts so `open_host` clears to `None`.
/// 3. Run a final online `sweep-storage` pass (expecting zero `blocked` objects and probing
///    `online_sweep_final_done` when `storage_versions` converges to `[15]`).
/// 4. Re-verify every tracked live cell byte-for-byte after conversion so converted layout-47
///    heads, segments, and migrated checkpoints are proven readable by `cladefsd`.
async fn finish_online_sweep_and_reverify(ctx: &OrchestrateCtx, clients: &mut AgentClients) {
    for _ in 0..3 {
        if try_ratchet_to_current(ctx).await || ctx.fatal_flag.load(Ordering::Acquire) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    if ctx.fatal_flag.load(Ordering::Acquire) {
        return;
    }

    let (slots, ephemerals) = {
        let mut m = ctx.model.lock().await;
        let slots = m.cells.clone();
        let ephemerals = std::mem::take(&mut m.ephemerals);
        (slots, ephemerals)
    };

    let num_hosts = ctx.cfg.hosts.len();
    // Close all open `CellClient` connections FIRST so `cladefsd` finishes EOF teardown
    // before `DropCell` / `DeleteCell` runs (avoiding spurious `EBUSY` leaving cells open).
    for h in 0..num_hosts {
        // Best-effort connection close before DropCell/DeleteCell on each host.
        let _ =
            clients.call(ctx, h, &json!({ "op": "CloseAllCells" }), Duration::from_secs(2)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;

    for eph in ephemerals {
        for h in 0..num_hosts {
            // Best-effort cleanup of ephemeral cells before final sweep convergence.
            let _ = clients
                .call(
                    ctx,
                    h,
                    &json!({
                        "op": "DeleteCell",
                        "tenant": eph.tenant,
                        "cell": eph.cell,
                        "close_first": true,
                    }),
                    Duration::from_secs(2),
                )
                .await;
        }
    }

    for slot in &slots {
        if slot.deleted {
            continue;
        }
        let Some((tenant, cell)) = slot.cladefs_id else {
            continue;
        };
        for h in 0..num_hosts {
            // Best-effort clean drop on all hosts so `open_host` clears to `None`.
            let _ = clients
                .call(
                    ctx,
                    h,
                    &json!({
                        "op": "CloseCell",
                        "tenant": tenant,
                        "cell": cell,
                        "drop_local": true,
                    }),
                    Duration::from_secs(2),
                )
                .await;
        }
    }

    let final_opts = bucket_cell::upgrade::Options {
        dry_run: false,
        at_once: 8,
        lease_wait: Duration::from_millis(1500),
        lease_poll: Duration::from_millis(100),
        ratchet_settle: Duration::ZERO,
        emit_falsim_probes: true,
    };
    let mut converged = false;
    for attempt in 0..6 {
        if ctx.is_cancelled() || ctx.fatal_flag.load(Ordering::Acquire) {
            return;
        }
        if let Some(report) = run_one_online_sweep(ctx, final_opts, "final_sweep").await {
            if report.done {
                converged = true;
                bucket_cell::buggify::falsim_device::probe("online_sweep_final_done");
                break;
            }
            if attempt == 0 || attempt == 5 {
                eprintln!(
                    "online_sweep final_sweep attempt={attempt} done=false skipped={:?} failed={:?}",
                    report.skipped, report.failed
                );
            }
            // Release any remaining open, Peer-WAL-attached, or untracked ephemeral cells reported
            // by the sweep (e.g. a fork whose chaos DeleteCell timed out, a cell that raced
            // DropCell, or a Peer WAL cell whose writer crashed leaving `<C>head.wal_peer` set).
            for left in &report.skipped {
                if let bucket_cell::layout::Kind::Head { cell } =
                    bucket_cell::layout::kind(&left.key)
                {
                    let is_eph = left.why.contains("ephemeral");
                    let is_peer_wal = left.why.contains("Peer WAL");
                    for h in 0..num_hosts {
                        let req = if is_eph {
                            json!({
                                "op": "DeleteCell",
                                "tenant": cell.tenant,
                                "cell": cell.id,
                                "close_first": true,
                            })
                        } else {
                            json!({
                                "op": "CloseCell",
                                "tenant": cell.tenant,
                                "cell": cell.id,
                                "drop_local": true,
                            })
                        };
                        // Best-effort cleanup of cells still skipped by the final sweep.
                        let _ = clients.call(ctx, h, &req, Duration::from_secs(2)).await;
                    }
                    if is_peer_wal && attempt >= 1 {
                        // A Peer WAL cell whose writer crashed is no longer open locally, so
                        // `CloseCell` alone cannot clear `<C>head.wal_peer`. Attach it in Ordered
                        // mode on a reachable host to recover and upload the backup tail and
                        // detach `wal_peer`, then drop it cleanly.
                        let tok = ctx.model.lock().await.alloc_token() + 100;
                        for h in 0..num_hosts {
                            let attach = clients
                                .call(
                                    ctx,
                                    h,
                                    &json!({
                                        "op": "AttachCell",
                                        "tenant": cell.tenant,
                                        "cell": cell.id,
                                        "capacity": DEFAULT_CELL_CAPACITY,
                                        "token": tok,
                                        "kind": "disk",
                                        "fsync": "ordered",
                                        "drop_first": true,
                                        "place_after": true,
                                    }),
                                    Duration::from_secs(3),
                                )
                                .await;
                            // Best-effort drop after recovering/detaching Peer WAL.
                            let _ = clients
                                .call(
                                    ctx,
                                    h,
                                    &json!({
                                        "op": "CloseCell",
                                        "tenant": cell.tenant,
                                        "cell": cell.id,
                                        "drop_local": true,
                                    }),
                                    Duration::from_secs(2),
                                )
                                .await;
                            if attach.as_ref().and_then(|v| v.get("ok")).and_then(Value::as_bool)
                                == Some(true)
                            {
                                break;
                            }
                        }
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    if !ctx.fatal_flag.load(Ordering::Acquire) {
        // Re-attach and verify EVERY live tracked persistent cell from the converted bucket
        // with a fresh placement token so `online_sweep_post_verified` only fires when this
        // exact branch confirmed `storage_versions == [15]` AND successfully reattached and
        // verified every live persistent cell (review #2036 #7957, review #2037 #7962/#7963).
        let mut up = vec![false; num_hosts];
        for _ in 0..15 {
            for (h, is_up) in up.iter_mut().enumerate() {
                if let Some(resp) = clients
                    .call(ctx, h, &json!({ "op": "Health" }), Duration::from_millis(500))
                    .await
                {
                    *is_up = resp.get("ok").and_then(Value::as_bool) == Some(true);
                }
            }
            if ctx.fatal_flag.load(Ordering::Acquire) {
                return;
            }
            if up.iter().all(|&u| u) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        for (h, &is_up) in up.iter().enumerate() {
            if !is_up {
                continue;
            }
            for disk_id in ["disk-0", "disk-1"] {
                // Best-effort governance cap relaxation before post-sweep reattach/verify.
                let _ = clients
                    .call(
                        ctx,
                        h,
                        &json!({
                            "op": "SetDiskGovernance",
                            "disk_id": disk_id,
                            "clear_cap": true,
                            "cache_cap_bytes": 8 * 1024 * 1024,
                            "clear_dirty_budget": true,
                            "headroom_percent": 10,
                        }),
                        Duration::from_secs(1),
                    )
                    .await;
            }
        }
        let reattach_slots: Vec<(usize, TrackedCell)> = {
            let m = ctx.model.lock().await;
            m.cells.iter().cloned().enumerate().collect()
        };
        let mut live_cells = 0usize;
        let mut all_verified = true;
        for (idx, slot) in reattach_slots {
            if ctx.fatal_flag.load(Ordering::Acquire) {
                return;
            }
            if slot.deleted {
                continue;
            }
            let Some((tenant, cell)) = slot.cladefs_id else {
                continue;
            };
            live_cells += 1;
            let primary = slot.owner_host_idx;
            let mut candidates: Vec<usize> = Vec::with_capacity(num_hosts);
            if up.get(primary).copied().unwrap_or(false) {
                candidates.push(primary);
            }
            for (h, &is_up) in up.iter().enumerate() {
                if h != primary && is_up {
                    candidates.push(h);
                }
            }
            if candidates.is_empty() {
                all_verified = false;
                continue;
            }
            let cap = slot.expected_min_size.max(match slot.mode {
                CellMode::Extent => DEFAULT_CELL_CAPACITY,
                CellMode::Fdisk => DEFAULT_FDISK_CAPACITY,
            });
            let verify_req = match slot.mode {
                CellMode::Extent => json!({
                    "op": "VerifyExtents",
                    "tenant": tenant,
                    "cell": cell,
                    "expected_min_commits": slot.min_durable_commits(),
                    "expected_min_size": slot.expected_min_size,
                    "strict_min": true,
                    "max_extents": 32,
                    "keep_open": false,
                }),
                CellMode::Fdisk => json!({
                    "op": "BlockDiscardAndResize",
                    "tenant": tenant,
                    "cell": cell,
                    "expected_min_size": slot.expected_min_size,
                    "strict_min": true,
                    "verify_only": true,
                    "expected_seed": slot.last_fdisk_seed,
                    "expected_discard_page": slot.last_fdisk_discard_page,
                    "expected_tail_page": slot.last_fdisk_tail.map(|(p, _)| p),
                    "expected_tail_seed": slot.last_fdisk_tail.map(|(_, s)| s),
                }),
            };
            let mut cell_ok = false;
            for attempt in 0..4 {
                if ctx.fatal_flag.load(Ordering::Acquire) {
                    return;
                }
                let dst = candidates[attempt % candidates.len()];
                let tok = ctx.model.lock().await.alloc_token() + 100;
                let attach = clients
                    .call(
                        ctx,
                        dst,
                        &json!({
                            "op": "AttachCell",
                            "tenant": tenant,
                            "cell": cell,
                            "capacity": cap,
                            "token": tok,
                            "kind": "disk",
                            "fsync": if slot.fsync_wal { "wal" } else { "ordered" },
                            "drop_first": true,
                            "place_after": true,
                        }),
                        Duration::from_secs(3),
                    )
                    .await;
                if attach.as_ref().and_then(|v| v.get("ok")).and_then(Value::as_bool) != Some(true)
                {
                    if attempt == 3 {
                        eprintln!(
                            "online_sweep post_verify attach failed slot={idx} cell={tenant}/{cell} resp={attach:?}"
                        );
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                {
                    let mut m = ctx.model.lock().await;
                    m.cells[idx].owner_host_idx = dst;
                    m.cells[idx].token = tok;
                }
                let resp = clients.call(ctx, dst, &verify_req, Duration::from_secs(4)).await;
                if resp.as_ref().and_then(|v| v.get("ok")).and_then(Value::as_bool) == Some(true) {
                    ctx.probes.inc_verifies();
                    cell_ok = true;
                    break;
                }
                if attempt == 3 {
                    eprintln!(
                        "online_sweep post_verify read failed slot={idx} cell={tenant}/{cell} resp={resp:?}"
                    );
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            if !cell_ok {
                all_verified = false;
            }
        }
        for (h, &is_up) in up.iter().enumerate() {
            if is_up {
                // Best-effort handle cleanup after post-sweep verification.
                let _ = clients
                    .call(ctx, h, &json!({ "op": "CloseAllCells" }), Duration::from_secs(2))
                    .await;
            }
        }
        if converged && live_cells > 0 && all_verified && !ctx.fatal_flag.load(Ordering::Acquire) {
            bucket_cell::buggify::falsim_device::probe("online_sweep_post_verified");
        }
    }
}

// Kubernetes Deployment rolling pod churn suite (`k8s_rolling_churn`)

fn build_scoped_peers_payload(ctx: &OrchestrateCtx, active_hosts: &[usize]) -> Value {
    let peers: Vec<Value> = active_hosts
        .iter()
        .map(|&h| {
            json!({
                "address": ctx.cfg.peer_addrs[h],
                "zone": ctx.cfg.zones[h],
            })
        })
        .collect();
    json!({ "op": "SetScopedPeers", "peers": peers })
}

async fn push_scoped_peers(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    active_hosts: &[usize],
) -> usize {
    let req = build_scoped_peers_payload(ctx, active_hosts);
    let mut applied = 0usize;
    for &h in active_hosts {
        if let Some(resp) = clients.call(ctx, h, &req, Duration::from_secs(2)).await
            && resp.get("ok").and_then(Value::as_bool) == Some(true)
        {
            applied += 1;
        }
    }
    applied
}

/// Seeds active cross-host Peer WAL streams and live ephemeral forks on hosts 0..2 BEFORE
/// adding `host-c`, so the very first rolling pod drain exercises zero-pause Peer WAL handoff
/// (`B1 -> B2` when `B1` receives `SIGTERM`) and ephemeral live migration + `DecommissionHost`.
async fn seed_k8s_rolling_churn_live_state(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    ready: &[bool],
) {
    let cells: Vec<(usize, TrackedCell)> = {
        let m = ctx.model.lock().await;
        m.cells.iter().cloned().enumerate().collect()
    };
    let mut version_source: Option<(usize, u64, u64, usize)> = None;
    for (idx, c) in &cells {
        let Some((tenant, cell)) = c.cladefs_id else {
            continue;
        };
        if c.mode != CellMode::Extent {
            continue;
        }
        if c.fsync_wal {
            // Keep WAL cells open with an un-uploaded WAL commit so host-a and host-b hold
            // live PeerWalStreams to each other before host-c joins and host-a drains.
            if let Some(resp) = clients
                .call(
                    ctx,
                    c.owner_host_idx,
                    &json!({
                        "op": "CommitExtents",
                        "tenant": tenant,
                        "cell": cell,
                        "count": 1,
                        "blocks": 2,
                        "seed": 100 + (*idx as u64),
                        "uploaded": false,
                        "free_old": false,
                        "keep_open": true,
                    }),
                    Duration::from_secs(4),
                )
                .await
                && req_bool(&resp, "ok", false)
            {
                let commits = req_u64(&resp, "commits", 0);
                let mut m = ctx.model.lock().await;
                let slot = &mut m.cells[*idx];
                slot.last_wal_commits = slot.last_wal_commits.max(commits);
            }
        } else if version_source.is_none() {
            version_source = Some((*idx, tenant, cell, c.owner_host_idx));
        }
    }

    // Publish one version on the non-WAL cell and fork 1 ephemeral cell onto each initial host
    // (host-a and host-b) so every pod drain has live ephemeral cells to migrate off.
    let Some((src_idx, tenant, cell, owner)) = version_source else {
        return;
    };
    let committed = clients
        .call(
            ctx,
            owner,
            &json!({
                "op": "CommitExtents",
                "tenant": tenant,
                "cell": cell,
                "count": 1,
                "blocks": 2,
                "seed": 4242,
                "uploaded": true,
                "free_old": false,
                "keep_open": false,
            }),
            Duration::from_secs(4),
        )
        .await
        .filter(|r| req_bool(r, "ok", false));
    if let Some(resp) = committed {
        let commits = req_u64(&resp, "commits", 0);
        ctx.model.lock().await.cells[src_idx].expected_min_commits = commits;
    }
    let Some(vresp) = clients
        .call(
            ctx,
            owner,
            &json!({ "op": "MakeVersion", "tenant": tenant, "cell": cell }),
            Duration::from_secs(4),
        )
        .await
    else {
        return;
    };
    if !req_bool(&vresp, "ok", false) {
        return;
    }
    let ver = req_u64(&vresp, "version", 0);
    if ver == 0 {
        return;
    }
    {
        let mut m = ctx.model.lock().await;
        m.cells[src_idx].versions.push(ver);
    }
    for host_idx in 0..2.min(ready.len()) {
        if !ready[host_idx] {
            continue;
        }
        if let Some(fresp) = clients
            .call(
                ctx,
                host_idx,
                &json!({
                    "op": "ForkCell",
                    "tenant": tenant,
                    "cell": cell,
                    "version": ver,
                    "ephemeral": true,
                    "warm": false,
                }),
                Duration::from_secs(4),
            )
            .await
            && req_bool(&fresp, "ok", false)
        {
            let f_tenant = req_u64(&fresp, "tenant", 0);
            let f_cell = req_u64(&fresp, "cell", 0);
            if f_cell != 0 {
                ctx.model.lock().await.ephemerals.push(EphemeralCell {
                    tenant: f_tenant,
                    cell: f_cell,
                    owner_host_idx: host_idx,
                    moving: None,
                });
            }
        }
    }
}

/// Configures dynamic peer membership via `SetScopedPeers`: starts with hosts 0..2 (`include_extra == false`),
/// then dynamically adds host-c (`h >= 2`) once initial cells are seeded (`include_extra == true`).
async fn init_k8s_rolling_churn_peers(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    ready: &[bool],
    include_extra: bool,
) {
    let limit = if include_extra { ready.len() } else { 2.min(ready.len()) };
    let active: Vec<usize> = (0..limit).filter(|&h| ready[h]).collect();
    if active.is_empty() {
        return;
    }
    let applied = push_scoped_peers(ctx, clients, &active).await;
    if include_extra && ready.len() > 2 && applied >= 2 {
        bucket_cell::buggify::falsim_device::probe("k8s_host_added");
    }
}

/// Live-migrates a persistent bucket-backed cell from `src` to `dst` using the production
/// `CellHandover` sequence (`AllowCellPreCopy` -> `PreCopyCellHandover` ->
/// `QuiesceCellHandover` -> `StartCellHandover` -> `ReceiveCellHandover` ->
/// `FinishCellHandover`, or `AbortCellHandover` on transient fault).
/// Returns `true` if `dst` now owns the cell (at `target_token`).
async fn migrate_persistent_cell_live(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    slot_idx: usize,
    src: usize,
    dst: usize,
) -> bool {
    let fdisk_lock = {
        let m = ctx.model.lock().await;
        Arc::clone(&m.cells[slot_idx].fdisk_lock)
    };
    let _slot_guard = fdisk_lock.lock().await;

    let (slot, target_token) = {
        let mut m = ctx.model.lock().await;
        let s = m.cells[slot_idx].clone();
        if s.deleted || s.owner_host_idx != src || s.cladefs_id.is_none() {
            return false;
        }
        let tok = m.alloc_token();
        (s, tok)
    };
    let Some((tenant, cell)) = slot.cladefs_id else {
        return false;
    };
    let source_token = slot.token;

    // 1. Plan on source (AllowCellPreCopy) + best-effort pre-copy on destination while live.
    let plan_req = json!({
        "op": "MigrateCell",
        "tenant": tenant,
        "cell": cell,
        "phase": "plan",
        "source_token": source_token,
        "target_token": target_token,
        "peer": ctx.cfg.peer_addrs[src],
    });
    let Some(planned) = clients.call(ctx, src, &plan_req, Duration::from_secs(3)).await else {
        return false;
    };
    if !req_bool(&planned, "ok", false) {
        return false;
    }
    let Some(plan_hex) = req_str(&planned, "move").map(str::to_owned) else {
        return false;
    };

    // Best-effort pre-copy while cell is still serving writes on source.
    let _ = clients
        .call(
            ctx,
            dst,
            &json!({
                "op": "MigrateCell",
                "tenant": tenant,
                "cell": cell,
                "phase": "pre-copy",
                "move": plan_hex,
            }),
            Duration::from_secs(3),
        )
        .await;

    // 2. Quiesce live writer before closing and starting handover.
    let quiesced_hex = match clients
        .call(
            ctx,
            src,
            &json!({
                "op": "MigrateCell",
                "tenant": tenant,
                "cell": cell,
                "phase": "quiesce",
                "move": plan_hex,
            }),
            Duration::from_secs(3),
        )
        .await
    {
        Some(r) if req_bool(&r, "ok", false) => {
            req_str(&r, "move").map(str::to_owned).unwrap_or(plan_hex)
        }
        _ => return false,
    };

    // 3. Close cell on source and obtain offer (`StartCellHandover`).
    let Some(started) = clients
        .call(
            ctx,
            src,
            &json!({
                "op": "MigrateCell",
                "tenant": tenant,
                "cell": cell,
                "phase": "start",
                "move": quiesced_hex,
            }),
            Duration::from_secs(3),
        )
        .await
    else {
        return false;
    };
    if !req_bool(&started, "ok", false) {
        return false;
    }
    let Some(offered_hex) = req_str(&started, "move").map(str::to_owned) else {
        return false;
    };

    // 4. Cut over on destination (`ReceiveCellHandover`).
    let received = clients
        .call(
            ctx,
            dst,
            &json!({
                "op": "MigrateCell",
                "tenant": tenant,
                "cell": cell,
                "phase": "receive",
                "move": offered_hex,
            }),
            Duration::from_secs(4),
        )
        .await;

    let moved = if received.as_ref().is_some_and(|r| req_bool(r, "ok", false)) {
        true
    } else {
        // Unknown/failed receive: abort on source; `moved == true` (EEXIST) means dst took it.
        match clients
            .call(
                ctx,
                src,
                &json!({
                    "op": "MigrateCell",
                    "tenant": tenant,
                    "cell": cell,
                    "phase": "abort",
                    "move": offered_hex,
                }),
                Duration::from_secs(3),
            )
            .await
        {
            Some(r) if req_bool(&r, "ok", false) => req_bool(&r, "moved", false),
            _ => false,
        }
    };

    if !moved {
        return false;
    }

    // 5. Remove source's retired copy (`FinishCellHandover`, best effort so source drain
    // does not hold up).
    let _ = clients
        .call(
            ctx,
            src,
            &json!({
                "op": "MigrateCell",
                "tenant": tenant,
                "cell": cell,
                "phase": "finish",
                "move": offered_hex,
            }),
            Duration::from_secs(3),
        )
        .await;

    // 6. Update ownership and verify acknowledged commits (including un-uploaded WAL commits!)
    // survived live migration onto `dst`.
    let expected_after_move = {
        let mut m = ctx.model.lock().await;
        let c = &mut m.cells[slot_idx];
        if c.cladefs_id == Some((tenant, cell)) && !c.deleted && target_token >= c.token {
            c.owner_host_idx = dst;
            c.owner_gen += 1;
            c.token = target_token;
        }
        c.min_durable_commits()
    };
    ctx.probes.inc_migrations();
    bucket_cell::buggify::falsim_device::probe("k8s_cell_migrated");

    if slot.mode == CellMode::Extent && expected_after_move > 0 {
        let verify_req = json!({
            "op": "VerifyExtents",
            "tenant": tenant,
            "cell": cell,
            "expected_min_commits": expected_after_move,
            "expected_min_size": slot.expected_min_size,
            "strict_min": true,
            "max_extents": 16,
            "keep_open": false,
        });
        if let Some(vresp) = clients.call(ctx, dst, &verify_req, Duration::from_secs(3)).await
            && req_bool(&vresp, "ok", false)
        {
            ctx.probes.inc_verifies();
            bucket_cell::buggify::falsim_device::probe("k8s_wal_verified_after_move");
        }
    }
    true
}

/// Background Kubernetes control-plane loop for `k8s_rolling_churn`: repeatedly picks a pod,
/// evacuates all its persistent and ephemeral cells via `CellMove`, removes it via
/// `SetScopedPeers`, cleanly `SIGTERM`-drains and wipes its disk (`DrainHost`), decommissions
/// its departed incarnation (`DecommissionHost`), waits for the fresh replacement pod
/// incarnation, and re-adds it via `SetScopedPeers`.
async fn k8s_rolling_churn_loop(ctx: Arc<OrchestrateCtx>) {
    let mut clients = AgentClients::new(ctx.cfg.hosts.clone());
    let num_hosts = ctx.cfg.hosts.len();
    let mut victim = 0usize;

    // Give workers a brief head start so cells have active WAL writes before the first drain.
    tokio::time::sleep(Duration::from_millis(250)).await;

    while !ctx.is_stopped() {
        let others: Vec<usize> = (0..num_hosts).filter(|&h| h != victim).collect();
        if others.is_empty() {
            break;
        }

        // Require at least 2 healthy non-victim hosts (or 1 on 2-host fallback) before
        // starting a planned pod drain so we don't intentionally create a double outage.
        let min_healthy_others = if num_hosts >= 3 { 2 } else { 1 };
        let mut healthy_others: Vec<usize> = Vec::new();
        for &h in &others {
            if let Some(resp) =
                clients.call(&ctx, h, &json!({ "op": "Health" }), Duration::from_millis(500)).await
                && req_bool(&resp, "ok", false)
            {
                healthy_others.push(h);
            }
        }
        if healthy_others.len() < min_healthy_others {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        }

        // Confirm victim is currently up so we exercise clean drain of a live pod.
        let victim_up = clients
            .call(&ctx, victim, &json!({ "op": "Health" }), Duration::from_millis(500))
            .await
            .is_some_and(|r| req_bool(&r, "ok", false));
        if !victim_up {
            victim = (victim + 1) % num_hosts;
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        }

        // 1. Fence new scheduling on victim pod.
        ctx.model.lock().await.host_draining[victim] = true;
        bucket_cell::buggify::falsim_device::probe("k8s_host_drain_start");

        // 2. Evacuate all persistent cells currently owned by `victim`.
        let slot_indices: Vec<usize> = {
            let m = ctx.model.lock().await;
            m.cells
                .iter()
                .enumerate()
                .filter_map(|(i, c)| {
                    (!c.deleted && c.cladefs_id.is_some() && c.owner_host_idx == victim)
                        .then_some(i)
                })
                .collect()
        };
        for (k, slot_idx) in slot_indices.into_iter().enumerate() {
            if ctx.is_stopped() {
                break;
            }
            let dst = healthy_others[k % healthy_others.len()];
            let moved =
                migrate_persistent_cell_live(&ctx, &mut clients, slot_idx, victim, dst).await;
            if !moved {
                // Fallback if victim was partitioned/fenced mid-handover: re-attach on `dst`
                // with a higher fencing token (the control plane's bucket-takeover path).
                let (slot, tok) = {
                    let mut m = ctx.model.lock().await;
                    let s = m.cells[slot_idx].clone();
                    let tok = m.alloc_token();
                    (s, tok)
                };
                if let Some((tenant, cell)) = slot.cladefs_id {
                    let cap = slot.expected_min_size.max(match slot.mode {
                        CellMode::Extent => DEFAULT_CELL_CAPACITY,
                        CellMode::Fdisk => DEFAULT_FDISK_CAPACITY,
                    });
                    if let Some(resp) = clients
                        .call(
                            &ctx,
                            dst,
                            &json!({
                                "op": "AttachCell",
                                "tenant": tenant,
                                "cell": cell,
                                "capacity": cap,
                                "token": tok,
                                "kind": "disk",
                                "fsync": if slot.fsync_wal { "wal" } else { "ordered" },
                                "drop_first": true,
                                "place_after": true,
                            }),
                            Duration::from_secs(3),
                        )
                        .await
                        && req_bool(&resp, "ok", false)
                    {
                        let mut m = ctx.model.lock().await;
                        let c = &mut m.cells[slot_idx];
                        if c.cladefs_id == Some((tenant, cell)) && !c.deleted && tok >= c.token {
                            c.owner_host_idx = dst;
                            c.owner_gen += 1;
                            c.token = tok;
                        }
                    }
                }
            }
        }

        // 3. Evacuate all live ephemeral cells currently owned by `victim`.
        let ephs_to_move: Vec<EphemeralCell> = {
            let m = ctx.model.lock().await;
            m.ephemerals
                .iter()
                .filter(|e| e.owner_host_idx == victim && e.moving.is_none())
                .cloned()
                .collect()
        };
        for (k, eph) in ephs_to_move.into_iter().enumerate() {
            if ctx.is_stopped() {
                break;
            }
            let dst = healthy_others[k % healthy_others.len()];
            if let Some(plan) = move_begun(&ctx, &mut clients, (victim, dst), &eph).await
                && let Some(started) =
                    move_step(&ctx, &mut clients, victim, &eph, "start", &plan).await
                && let Some(offered) = req_str(&started, "move")
            {
                let received = move_step(&ctx, &mut clients, dst, &eph, "receive", offered).await;
                let moved = if received.is_some() {
                    true
                } else {
                    move_step(&ctx, &mut clients, victim, &eph, "abort", &plan)
                        .await
                        .is_some_and(|r| req_bool(&r, "moved", false))
                };
                if moved {
                    // Best-effort source copy cleanup after ephemeral cell cutover.
                    let _ = move_step(&ctx, &mut clients, victim, &eph, "finish", &plan).await;
                    ctx.probes.inc_migrations();
                    bucket_cell::buggify::falsim_device::probe("k8s_ephemeral_migrated");
                    let mut m = ctx.model.lock().await;
                    if let Some(e) = m.ephemerals.iter_mut().find(|e| e.cell == eph.cell) {
                        e.owner_host_idx = dst;
                        e.moving = None;
                    }
                }
            }
        }

        // 4. Remove `victim` from surviving hosts' peer lists via `SetScopedPeers`.
        let applied = push_scoped_peers(&ctx, &mut clients, &healthy_others).await;
        if applied > 0 {
            bucket_cell::buggify::falsim_device::probe("k8s_host_removed");
        }

        // 5. Cleanly SIGTERM-drain `victim` and wipe its /data disk (pod termination + fresh pod).
        let mut drained_incarnation = 0u64;
        if let Some(dresp) = clients
            .call(
                &ctx,
                victim,
                &json!({ "op": "DrainHost", "wipe_disk": true, "timeout_ms": 6000 }),
                Duration::from_secs(7),
            )
            .await
            && req_bool(&dresp, "ok", false)
        {
            drained_incarnation = req_u64(&dresp, "drained_incarnation", 0);
            bucket_cell::buggify::falsim_device::probe("k8s_host_drained");
        }

        // 6. Decommission the departed pod's incarnation on a surviving host so collector can
        // reclaim its ephemeral cells' data.
        if drained_incarnation != 0 {
            for &survivor in &healthy_others {
                if let Some(dec) = clients
                    .call(
                        &ctx,
                        survivor,
                        &json!({
                            "op": "DecommissionHost",
                            "incarnation": drained_incarnation,
                            "none_ok": true,
                        }),
                        Duration::from_secs(3),
                    )
                    .await
                    && req_bool(&dec, "ok", false)
                {
                    bucket_cell::buggify::falsim_device::probe("k8s_host_decommissioned");
                    break;
                }
            }
        }

        // 7. Wait for the fresh replacement pod incarnation to come up, then re-add via
        // `SetScopedPeers` across all live hosts.
        let rejoin_deadline = Instant::now() + Duration::from_secs(6);
        let mut rejoined = false;
        while Instant::now() < rejoin_deadline && !ctx.is_stopped() {
            if let Some(hresp) = clients
                .call(&ctx, victim, &json!({ "op": "Health" }), Duration::from_millis(500))
                .await
                && req_bool(&hresp, "ok", false)
            {
                let inc_ok = if drained_incarnation == 0 {
                    true
                } else {
                    clients
                        .call(
                            &ctx,
                            victim,
                            &json!({ "op": "GetIncarnation" }),
                            Duration::from_millis(800),
                        )
                        .await
                        .is_some_and(|r| {
                            req_bool(&r, "ok", false)
                                && req_u64(&r, "incarnation", 0) != drained_incarnation
                        })
                };
                if inc_ok {
                    rejoined = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }

        ctx.model.lock().await.host_draining[victim] = false;
        let all_hosts: Vec<usize> = (0..num_hosts).collect();
        let readded = push_scoped_peers(&ctx, &mut clients, &all_hosts).await;
        if rejoined && readded >= 2 {
            bucket_cell::buggify::falsim_device::probe("k8s_host_rejoined");
        }

        victim = (victim + 1) % num_hosts;
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

async fn step_k8s_rolling_churn(
    ctx: &OrchestrateCtx,
    clients: &mut AgentClients,
    rng: &mut ChaosRng,
) {
    let slot_count = ctx.model.lock().await.cells.len();
    let slot_idx = rng.range(slot_count);
    let mode = {
        let m = ctx.model.lock().await;
        m.cells[slot_idx].mode
    };
    if mode == CellMode::Fdisk {
        let roll = rng.range(100);
        if roll < 55 {
            do_block_discard_resize(ctx, clients, rng, slot_idx).await;
        } else if roll < 80 {
            let (src, draining) = {
                let m = ctx.model.lock().await;
                (m.cells[slot_idx].owner_host_idx, m.host_draining.clone())
            };
            let dst = pick_other_active_host(rng, &draining, src);
            if dst != src {
                // Chaos: migration may be preempted by pod drain or partition; next step retries.
                let _ = migrate_persistent_cell_live(ctx, clients, slot_idx, src, dst).await;
            }
        } else {
            do_upload_or_sync(ctx, clients, rng, slot_idx).await;
        }
        return;
    }

    let roll = rng.range(100);
    if roll < 32 {
        do_commit_extents(ctx, clients, rng, slot_idx, false).await;
    } else if roll < 48 {
        do_verify_extents(ctx, clients, rng, slot_idx, true).await;
    } else if roll < 64 {
        // Live-migrate a persistent WAL/ordered cell between active hosts.
        let (src, draining) = {
            let m = ctx.model.lock().await;
            (m.cells[slot_idx].owner_host_idx, m.host_draining.clone())
        };
        let dst = pick_other_active_host(rng, &draining, src);
        if dst != src {
            // Chaos: migration may race with pod drain or partition; workers retry on next step.
            let _ = migrate_persistent_cell_live(ctx, clients, slot_idx, src, dst).await;
        }
    } else if roll < 78 {
        do_fork_migrate(ctx, clients, rng, slot_idx).await;
    } else if roll < 88 {
        do_make_version_and_warm(ctx, clients, rng, slot_idx).await;
    } else if roll < 94 {
        do_place_or_failover(ctx, clients, rng, slot_idx, true).await;
    } else {
        do_upload_or_sync(ctx, clients, rng, slot_idx).await;
    }
}

async fn finish_k8s_rolling_churn(ctx: &OrchestrateCtx, clients: &mut AgentClients) {
    let num_hosts = ctx.cfg.hosts.len();
    {
        let mut m = ctx.model.lock().await;
        for d in &mut m.host_draining {
            *d = false;
        }
    }
    let all_hosts: Vec<usize> = (0..num_hosts).collect();
    // Best-effort peer list restoration before quiescent verification; unreachable hosts are skipped.
    let _ = push_scoped_peers(ctx, clients, &all_hosts).await;
}

async fn final_verification_pass(ctx: &OrchestrateCtx, clients: &mut AgentClients) {
    if ctx.is_cancelled() {
        return;
    }
    let num_hosts = ctx.cfg.hosts.len();
    let mut up = vec![false; num_hosts];
    for _ in 0..15 {
        if ctx.is_cancelled() {
            return;
        }
        for (h, is_up) in up.iter_mut().enumerate() {
            if ctx.is_cancelled() {
                return;
            }
            if let Some(resp) =
                clients.call(ctx, h, &json!({ "op": "Health" }), Duration::from_millis(500)).await
            {
                *is_up = resp.get("ok").and_then(Value::as_bool) == Some(true);
            }
        }
        if ctx.is_cancelled() || ctx.fatal_flag.load(Ordering::Acquire) {
            return;
        }
        if up.iter().all(|&u| u) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    // Restore relaxed disk governance caps before final verification so a tight cap
    // applied during chaos does not block quiescent reads/attaches.
    for (h, &is_up) in up.iter().enumerate() {
        if ctx.is_cancelled() {
            return;
        }
        if !is_up {
            continue;
        }
        for disk_id in ["disk-0", "disk-1"] {
            // Chaos: call records a fatal answer itself; a lost or refused one is the chaos's.
            let _ = clients
                .call(
                    ctx,
                    h,
                    &json!({
                        "op": "SetDiskGovernance",
                        "disk_id": disk_id,
                        "clear_cap": true,
                        "cache_cap_bytes": 8 * 1024 * 1024,
                        "clear_dirty_budget": true,
                        "headroom_percent": 10,
                    }),
                    Duration::from_secs(1),
                )
                .await;
        }
    }

    let slots: Vec<TrackedCell> = {
        let m = ctx.model.lock().await;
        m.cells.clone()
    };
    for (idx, slot) in slots.into_iter().enumerate() {
        if ctx.is_cancelled() || ctx.fatal_flag.load(Ordering::Acquire) {
            return;
        }
        if slot.deleted {
            continue;
        }
        let Some((tenant, cell)) = slot.cladefs_id else {
            continue;
        };
        let mut verify_host = slot.owner_host_idx;
        if !up.get(verify_host).copied().unwrap_or(false)
            && let Some(dst) = up.iter().position(|&u| u)
        {
            let tok = ctx.model.lock().await.alloc_token() + 100;
            let cap = slot.expected_min_size.max(match slot.mode {
                CellMode::Extent => DEFAULT_CELL_CAPACITY,
                CellMode::Fdisk => DEFAULT_FDISK_CAPACITY,
            });
            let attach = clients
                .call(
                    ctx,
                    dst,
                    &json!({
                        "op": "AttachCell",
                        "tenant": tenant,
                        "cell": cell,
                        "capacity": cap,
                        "token": tok,
                        "kind": "disk",
                        "fsync": if slot.fsync_wal { "wal" } else { "ordered" },
                        "drop_first": true,
                        "place_after": true,
                    }),
                    Duration::from_secs(3),
                )
                .await;
            if attach.as_ref().and_then(|v| v.get("ok")).and_then(Value::as_bool) == Some(true) {
                verify_host = dst;
                let mut m = ctx.model.lock().await;
                m.cells[idx].owner_host_idx = dst;
                m.cells[idx].token = tok;
            } else {
                continue;
            }
        } else if !up.get(verify_host).copied().unwrap_or(false) {
            continue;
        }

        match slot.mode {
            CellMode::Extent => {
                // Always force a bucket-checked reopen in the quiescent final pass so a fenced
                // host still holding a cached/Kept handle at `expected_min_commits` cannot
                // mask corruption or divergence on the authoritative bucket copy.
                let req = json!({
                    "op": "VerifyExtents",
                    "tenant": tenant,
                    "cell": cell,
                    "expected_min_commits": slot.min_durable_commits(),
                    "expected_min_size": slot.expected_min_size,
                    "strict_min": true,
                    "force_reopen": true,
                    "max_extents": 32,
                    "keep_open": false,
                });
                let mut resp = clients.call(ctx, verify_host, &req, Duration::from_secs(4)).await;
                if !ctx.fatal_flag.load(Ordering::Acquire)
                    && resp.as_ref().and_then(|v| v.get("ok")).and_then(Value::as_bool)
                        != Some(true)
                {
                    // `verify_host` may have been fenced during chaos (e.g. by a cancelled
                    // `PlaceCell`/`CreateCell` or timed-out `AttachCell`); re-attach with a
                    // fresh token and strictly verify against the live bucket head.
                    let mut retry_hosts = Vec::with_capacity(num_hosts);
                    retry_hosts.push(verify_host);
                    for h in 0..num_hosts {
                        if h != verify_host {
                            retry_hosts.push(h);
                        }
                    }
                    for dst in retry_hosts {
                        if !up[dst] || ctx.fatal_flag.load(Ordering::Acquire) {
                            continue;
                        }
                        let tok = ctx.model.lock().await.alloc_token() + 100;
                        let cap = slot.expected_min_size.max(DEFAULT_CELL_CAPACITY);
                        let attach = clients
                            .call(
                                ctx,
                                dst,
                                &json!({
                                    "op": "AttachCell",
                                    "tenant": tenant,
                                    "cell": cell,
                                    "capacity": cap,
                                    "token": tok,
                                    "kind": "disk",
                                    "fsync": if slot.fsync_wal { "wal" } else { "ordered" },
                                    "drop_first": true,
                                    "place_after": true,
                                }),
                                Duration::from_secs(3),
                            )
                            .await;
                        if attach.as_ref().and_then(|v| v.get("ok")).and_then(Value::as_bool)
                            == Some(true)
                        {
                            {
                                let mut m = ctx.model.lock().await;
                                m.cells[idx].owner_host_idx = dst;
                                m.cells[idx].token = tok;
                            }
                            resp = clients.call(ctx, dst, &req, Duration::from_secs(4)).await;
                            if resp.as_ref().and_then(|v| v.get("ok")).and_then(Value::as_bool)
                                == Some(true)
                            {
                                break;
                            }
                        }
                    }
                }
                if resp.as_ref().and_then(|v| v.get("ok")).and_then(Value::as_bool) == Some(true) {
                    ctx.probes.inc_verifies();
                } else if !ctx.fatal_flag.load(Ordering::Acquire) {
                    eprintln!(
                        "final_verification_pass unverified extent cell {} ({tenant}/{cell}) resp={resp:?}",
                        slot.logical_id
                    );
                }
            }
            CellMode::Fdisk => {
                let req = json!({
                    "op": "BlockDiscardAndResize",
                    "tenant": tenant,
                    "cell": cell,
                    "expected_min_size": slot.expected_min_size,
                    "strict_min": true,
                    "verify_only": true,
                    "expected_seed": slot.last_fdisk_seed,
                    "expected_discard_page": slot.last_fdisk_discard_page,
                    "expected_tail_page": slot.last_fdisk_tail.map(|(p, _)| p),
                    "expected_tail_seed": slot.last_fdisk_tail.map(|(_, s)| s),
                });
                if let Some(resp) =
                    clients.call(ctx, verify_host, &req, Duration::from_secs(4)).await
                    && resp.get("ok").and_then(Value::as_bool) == Some(true)
                {
                    ctx.probes.inc_verifies();
                }
            }
        }
    }

    // Release all open `CellClient` connections (and their mapped `/memfd` pages) on ALL
    // agents before `orchestrate` returns so a concurrent or subsequent SIGTERM drain does not
    // wait on long-lived agent `pidfd`s (TASK-79.100). `CloseAllCells` runs locally inside the
    // agent without calling `cladefsd` gRPC, so send it even when `up[h]` is false (a draining
    // daemon refuses `Health`/`GetCounters` while still waiting for open `CellClient` handles).
    for h in 0..num_hosts {
        // Chaos: call records a fatal answer itself; a lost or refused one is the chaos's.
        let _ =
            clients.call(ctx, h, &json!({ "op": "CloseAllCells" }), Duration::from_secs(2)).await;
    }
}
