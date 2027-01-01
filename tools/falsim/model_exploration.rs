// Copyright 2027 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Native Rust Falsim structured operation and named-probe ordering tests driven by `cladefs_model`.
//!
//! Each test performs deterministic cluster readiness setup before calling
//! `falsim_test::sim::operations(...)`, executes the branch's typed `Vec<cladefs_model::Op>`
//! sequence against real `cladefsd` hosts and `cladefs-falsim-s3`, verifies every read
//! independently against `cladefs_model::ClusterModel`, and always runs final heal and recovery
//! checks even if minimization shrinks the sequence to empty.

use anyhow::{Context, Result, anyhow, bail, ensure};
use cladefs_model::config::BucketFaultLevel;
use cladefs_model::coverage_guards::{SimCellKind, SimCommit, SimFsync};
use cladefs_model::model::{BlockSpec, Crash, is_loss_error};
use cladefs_model::observer::{ActiveFaults, CoverageReport, Outcome, StepObservation};
use cladefs_model::ops::{NetFaultKind, StaleAsk, WriteSize};
use cladefs_model::{CellModel, ClusterModel, Op, Schedule, SeedProfile, corpus, tape};
use extent_device::ExtentId;
use falsim_test::{ClusterSpecFile, Coverage, DiskFaults, Explore, Suite, sdk, sim};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

const GUEST_PATH: &str = "PATH=/app/bin:/bin:/falsim/tools:/falsim/tools/bin";
const AGENT_PORT: u16 = 9101;
const DEFAULT_CELL_CAPACITY: u64 = 8 * 1024 * 1024;
const LARGE_CELL_CAPACITY: u64 = 16 * 1024 * 1024;
const MAX_CELLS: usize = 6;

const FENCING_TRIGGER_PROBES: &[&str] = &[
    "bucket_head_take_cas",
    "bucket_head_swap_cas",
    "bucket_head_count_check",
    "bucket_head_fenced",
    "upload_fail_fenced",
    "wal_recover",
];

// ---------------------------------------------------------------------------
// Host-side Suite / Explore configuration
// ---------------------------------------------------------------------------

fn optional_env(key: &str) -> Result<Option<String>> {
    match env::var(key) {
        Ok(value) if !value.is_empty() => Ok(Some(value)),
        Ok(_) | Err(env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn env_setting<T: std::str::FromStr>(key: &str, default: T) -> Result<T> {
    match optional_env(key)? {
        Some(raw) => raw.parse().map_err(|_| anyhow!("invalid {key}={raw:?}")),
        None => Ok(default),
    }
}

fn resolve_image(value: String) -> Result<String> {
    if value.ends_with(".snapshot") {
        let reference = std::fs::read_to_string(&value)?;
        ensure!(
            reference.trim().starts_with("cladefs-snap://fsnap-"),
            "invalid snapshot in {value}"
        );
        return Ok(reference.trim().to_string());
    }
    Ok(value)
}

fn check_daemon_probes(cov: &Coverage, required: &[&str]) -> Result<()> {
    const DAEMON: &[&str] = &[
        "bucket_head_count_check",
        "bucket_head_fenced",
        "bucket_head_swap_cas",
        "bucket_head_take_cas",
        "disk_pool_governance_update",
        "upload_fail_fenced",
        "upload_fail_other",
        "wal_recover",
    ];
    ensure!(cov.probes.iter().any(|p| DAEMON.contains(&p.as_str())), "no cladefsd probe reached");
    for probe in required {
        ensure!(cov.probes.iter().any(|p| p == probe), "missing required probe {probe}");
    }
    Ok(())
}

struct ModelCluster {
    name: &'static str,
    virtual_ms: u64,
    default_branches: usize,
    nemesis: bool,
    allow_virtual_timeouts: bool,
    s3_faults: bool,
    host_env: Vec<&'static str>,
    trigger_probes: Vec<&'static str>,
    coverage_check: fn(&Coverage) -> Result<()>,
}

impl ModelCluster {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            virtual_ms: 25_000,
            default_branches: 16,
            nemesis: false,
            allow_virtual_timeouts: false,
            s3_faults: false,
            host_env: Vec::new(),
            trigger_probes: FENCING_TRIGGER_PROBES.to_vec(),
            coverage_check: |cov| check_daemon_probes(cov, &[]),
        }
    }

    fn virtual_ms(mut self, ms: u64) -> Self {
        self.virtual_ms = ms;
        self
    }

    fn default_branches(mut self, branches: usize) -> Self {
        self.default_branches = branches;
        self
    }

    fn nemesis(mut self) -> Self {
        self.nemesis = true;
        self.s3_faults = true;
        self.allow_virtual_timeouts = true;
        self
    }

    fn host_env(mut self, vars: &[&'static str]) -> Self {
        self.host_env.extend_from_slice(vars);
        self
    }

    fn check_coverage(mut self, check_fn: fn(&Coverage) -> Result<()>) -> Self {
        self.coverage_check = check_fn;
        self
    }

    fn build_spec(&self, root: &str, sancov: bool) -> Result<ClusterSpecFile> {
        let s3_faults = if self.s3_faults { "S3_FAULTS=1" } else { "S3_FAULTS=0" };
        let bucket = json!({
            "name": "bucket",
            "ip": "10.0.0.1",
            "role": "service",
            "root": root,
            "command": ["/bin/sh", "/app/guest/bucket.sh"],
            "env": [GUEST_PATH, s3_faults, "S3_NO_SYNC=1"],
            "mem_mib": 128,
            "disk_mib": 192,
            "disk_mount": "/data",
        });

        let hosts = [("host-a", "10.0.0.2"), ("host-b", "10.0.0.3")];
        let mut nodes = vec![bucket];
        for (name, ip) in hosts {
            let mut vars = vec![
                GUEST_PATH.to_owned(),
                format!("NODE_NAME={name}"),
                "CLADEFSD_TOKEN=1".to_owned(),
                format!("CLADEFSD_PEER_ADDRESS={ip}:7000"),
                "CLADEFSD_PEERS=10.0.0.2:7000,10.0.0.3:7000".to_owned(),
                "CLADEFSD_PEER_TLS=/app/peer-tls".to_owned(),
            ];
            vars.extend(self.host_env.iter().copied().map(String::from));
            let mut node = json!({
                "name": name,
                "ip": ip,
                "role": "service",
                "root": root,
                "command": ["/bin/sh", "/app/guest/host_explore.sh"],
                "env": vars,
                "mem_mib": if sancov { 384 } else { 256 },
                "disk_mib": 128,
                "disk_mount": "/data",
            });
            if self.nemesis && name == "host-b" {
                node["clock_skew_ms"] = json!(250);
                node["clock_drift_ppm"] = json!(500);
            }
            nodes.push(node);
        }

        nodes.push(json!({
            "name": "driver",
            "ip": "10.0.0.10",
            "root": root,
            "mem_mib": 192,
            "env": [
                GUEST_PATH,
                "MODEL_HOSTS=host-a=10.0.0.2,host-b=10.0.0.3",
                "CLADEFS_FALSIM_NO_SANCOV=1",
            ],
        }));

        let mut spec = json!({
            "name": format!("cladefs-model-{}", self.name),
            "mem_mib": 256,
            "max_virtual_ms": self.virtual_ms,
            "network": {
                "latency_us": 500,
                "jitter_us": if self.nemesis { 300 } else { 100 },
                "drop_ppm": if self.nemesis { 500 } else { 0 },
                "duplicate_ppm": if self.nemesis { 500 } else { 0 },
            },
            "sched_fuzz_ppm": 100_000,
            "nodes": nodes,
        });
        if self.nemesis {
            spec["nemesis"] = json!({
                "tick_ms": 150,
                "partition_prob_ppm": 25_000,
                "asymmetric_partition_prob_ppm": 10_000,
                "clog_prob_ppm": 15_000,
                "heal_prob_ppm": 400_000,
                "pause_prob_ppm": 25_000,
                "clock_step_prob_ppm": 15_000,
                "max_clock_step_ms": 500,
                "clock_drift_prob_ppm": 10_000,
                "max_clock_drift_ppm": 2_000,
                "crash_prob_ppm": 20_000,
                "restart_prob_ppm": 450_000,
                "replace_prob_ppm": 5_000,
                "disk_stall_prob_ppm": 10_000,
                "max_disk_stall_ms": 200,
                "disk_error_prob_ppm": 0,
                "max_disk_error_ms": 200,
                "disk_error_io_ppm": 100_000,
                "max_crashed": 1,
                "protect_nodes": ["driver", "bucket"],
            });
        }
        Ok(serde_json::from_value(spec)?)
    }

    fn suite(self) -> Suite {
        self.try_suite().expect("configuring model exploration Falsim cluster")
    }

    fn try_suite(self) -> Result<Suite> {
        let root =
            env::var("FALSIM_ROOTFS").context("set FALSIM_ROOTFS to a prepared guest image")?;
        let sancov = env_setting("SANCOV", 1)? == 1;
        let mut spec = self.build_spec(&resolve_image(root)?, sancov)?;
        for node in &mut spec.nodes {
            node.root_hash = optional_env("FALSIM_ROOT_HASH")?;
        }
        let branches = env_setting("EXPLORE_BRANCHES", self.default_branches)?;
        let mut search = Explore::new(branches)
            .operations()
            .sample_ms(50)
            .epoch(1_795_651_200)
            .buggify()
            .disk_faults(DiskFaults {
                read_latency_us: 20,
                write_latency_us: 50,
                flush_latency_us: 200,
                jitter_us: 50,
                partial_flush_on_crash_ppm: if self.nemesis { 400_000 } else { 0 },
                torn_write_on_crash_ppm: if self.nemesis { 400_000 } else { 0 },
                arm_after_mount: true,
                io_error_ppm: env_setting("EXPLORE_IO_ERROR_PPM", 0)?,
                ..DiskFaults::default()
            })
            .sanitizer_nodes(
                spec.nodes
                    .iter()
                    .filter(|n| sancov && n.name.starts_with("host-"))
                    .map(|n| &n.name),
            )
            .trigger_probes(self.trigger_probes.iter().copied())
            .check_coverage(self.coverage_check);
        if self.nemesis {
            search =
                search.nemesis().adaptive_edge_pauses(env_setting("EXPLORE_EDGE_PAUSE_PPM", 1000)?);
        }
        if self.allow_virtual_timeouts {
            search = search.allow_virtual_timeouts();
        }
        if env_setting("EXPLORE_MINIMIZE", 1)? == 1 {
            search = search
                .minimize(32)
                .minimize_budget_ms(env_setting("EXPLORE_MINIMIZE_BUDGET_MS", 90_000)?);
        }
        let budget = env_setting::<u64>("EXPLORE_BUDGET_S", 180)?;
        if budget > 0 {
            search = search.time_budget_ms(budget.checked_mul(1000).context("budget overflow")?);
        }
        let artifacts = env_setting("FALSIM_ARTIFACTS", String::from("target/falsim-artifacts"))?;
        let suite = Suite::new(spec)
            .runtime_dir(
                env::var("FALSIM_RUNTIME_DIR")
                    .context("set FALSIM_RUNTIME_DIR to the built application tree")?,
            )
            .test_node("driver")
            .seed(env_setting("EXPLORE_SEED", 1)?)
            .max_workers(env_setting("EXPLORE_JOBS", 1)?)
            .wall_timeout_ms(
                env_setting::<u64>("EXPLORE_WALL_TIMEOUT_S", 300)?
                    .checked_mul(1000)
                    .context("timeout overflow")?,
            );
        Ok(suite.explore(search.artifacts(PathBuf::from(artifacts).join(self.name))))
    }
}

// ---------------------------------------------------------------------------
// Guest-side serde bridge for `cladefs_model::Op` <-> `sim::operations`
// ---------------------------------------------------------------------------

fn explore_ops(seeds: &[Vec<Op>]) -> Result<Vec<Op>> {
    let json_seeds: Vec<Vec<Value>> = seeds
        .iter()
        .map(|seq| {
            seq.iter()
                .map(|op| {
                    let text = model_serde_json::to_string(op)?;
                    Ok(serde_json::from_str(&text)?)
                })
                .collect::<Result<Vec<Value>>>()
        })
        .collect::<Result<Vec<Vec<Value>>>>()?;
    let chosen: Vec<Value> = sim::operations(&json_seeds)?;
    chosen
        .into_iter()
        .map(|value| {
            let text = serde_json::to_string(&value)?;
            Ok(model_serde_json::from_str(&text)?)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Guest-side agent client and hex helpers
// ---------------------------------------------------------------------------

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex(raw: &str) -> Result<Vec<u8>> {
    ensure!(raw.len().is_multiple_of(2), "odd hex length {}", raw.len());
    let mut out = Vec::with_capacity(raw.len() / 2);
    let nibble = |b: u8| -> Result<u8> {
        match b {
            b'0'..=b'9' => Ok(b - b'0'),
            b'a'..=b'f' => Ok(b - b'a' + 10),
            b'A'..=b'F' => Ok(b - b'A' + 10),
            _ => bail!("invalid hex byte {b}"),
        }
    };
    for pair in raw.as_bytes().chunks_exact(2) {
        out.push((nibble(pair[0])? << 4) | nibble(pair[1])?);
    }
    Ok(out)
}

fn agent_call(ip: Ipv4Addr, req: &Value, timeout: Duration) -> Result<Value> {
    let mut stream = TcpStream::connect_timeout(&(ip, AGENT_PORT).into(), timeout)
        .with_context(|| format!("connecting to {ip}:{AGENT_PORT}"))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let mut line = serde_json::to_vec(req)?;
    line.push(b'\n');
    stream.write_all(&line)?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    let n = reader.read_line(&mut resp)?;
    ensure!(n > 0, "empty response from {ip}:{AGENT_PORT}");
    let reply: Value = serde_json::from_str(resp.trim())?;
    if reply.get("kind").and_then(Value::as_str) == Some("cladefsd_panic")
        || reply.get("fatal").and_then(Value::as_bool) == Some(true)
    {
        sdk::always!(false, "daemon-panic", "{ip}: {reply}");
        bail!("fatal daemon/agent error on {ip}: {reply}");
    }
    Ok(reply)
}

fn wait_host_healthy(name: &str, ip: Ipv4Addr, attempts: usize) -> Result<()> {
    let health_req = json!({ "op": "Health" });
    for _ in 0..attempts {
        match agent_call(ip, &health_req, Duration::from_secs(2)) {
            Ok(resp) if resp.get("ok").and_then(Value::as_bool) == Some(true) => return Ok(()),
            // Host daemon or agent still starting up during boot/restart.
            Ok(_) | Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    bail!("host {name} ({ip}) never became healthy after {attempts} attempts")
}

fn parse_hosts() -> Result<Vec<(String, Ipv4Addr)>> {
    let raw = env::var("MODEL_HOSTS").context("missing MODEL_HOSTS env")?;
    let mut hosts = Vec::new();
    for entry in raw.split(',') {
        let Some((name, ip_str)) = entry.split_once('=') else {
            bail!("invalid MODEL_HOSTS entry {entry:?}");
        };
        let ip: Ipv4Addr = ip_str.parse().with_context(|| format!("parsing IP {ip_str:?}"))?;
        hosts.push((name.to_owned(), ip));
    }
    ensure!(!hosts.is_empty(), "empty MODEL_HOSTS");
    Ok(hosts)
}

// ---------------------------------------------------------------------------
// WalFollows exact witness (mirrors `crates/cladefs/tests/sim/rules.rs`)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct WalFollowsWitness {
    owner_a: Option<u8>,
    /// True once host A recorded an un-uploaded local `Ordered` commit (free under bucket blackout
    /// or local write) before a disk-preserving crash.
    local_wal_dirty_on_a: bool,
    crashed_a_with_disk: bool,
    owner_b: Option<u8>,
    read_on_b: bool,
    uploaded_on_b: bool,
    restarted_a: bool,
    taken_back_on_a: bool,
    /// Non-`None` strictly during the designated post-take-back `Op::GuestReadVerify` on host A
    /// (never during `heal_and_verify_all`), so shrinking must preserve every witness precondition.
    designated_extents: Option<BTreeSet<ExtentId>>,
    verified_on_a: bool,
    finished: bool,
}

/// Checks whether a host reply represents protocol-level fencing:
/// `bucket_cell::Error::Fenced` maps to `EROFS` on active writers, while
/// `bucket_cell::Error::{Stale, Diverged}` map to `ESTALE` (see `cladefs_core::bucket::bucket_error_errno`).
fn is_fenced_reply(resp: &Value) -> bool {
    if resp.get("ok").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    matches!(resp.get("errno").and_then(Value::as_str), Some("ESTALE" | "EROFS"))
        || resp.get("stale_fenced").and_then(Value::as_bool) == Some(true)
        || resp.get("code").and_then(Value::as_str) == Some("FailedPrecondition")
        || resp.get("error").and_then(Value::as_str).is_some_and(|e| {
            let lower = e.to_ascii_lowercase();
            lower.contains("estale") || lower.contains("erofs") || lower.contains("fenced")
        })
}

struct CreateArgs {
    host: u8,
    tenant: u8,
    kind: SimCellKind,
    fsync: SimFsync,
    ephemeral: bool,
    large_cap: bool,
    short_upload_interval: bool,
}

struct ForkArgs {
    ver_idx: u8,
    target_host: u8,
    target_tenant: u8,
    persistent: bool,
    fsync: SimFsync,
    warm: bool,
}

// ---------------------------------------------------------------------------
// Real-VM `cladefs_model::Op` executor
// ---------------------------------------------------------------------------

struct VmExecutor {
    hosts: Vec<(String, Ipv4Addr)>,
    down_hosts: BTreeSet<u8>,
    bucket_fault: BucketFaultLevel,
    net_partitioned: bool,
    nemesis: bool,
    model: ClusterModel<u64>,
    report: CoverageReport,
    open_guests: BTreeMap<u64, u8>,
    wal_follows_witness: Option<WalFollowsWitness>,
}

impl VmExecutor {
    fn new(hosts: Vec<(String, Ipv4Addr)>, track_wal_follows: bool, nemesis: bool) -> Self {
        let host_count = u8::try_from(hosts.len()).expect("host count fits u8");
        Self {
            hosts,
            down_hosts: BTreeSet::new(),
            bucket_fault: BucketFaultLevel::Healthy,
            net_partitioned: false,
            nemesis,
            model: ClusterModel::new(host_count),
            report: CoverageReport::default(),
            open_guests: BTreeMap::new(),
            wal_follows_witness: track_wal_follows.then(WalFollowsWitness::default),
        }
    }

    fn host_count(&self) -> u8 {
        self.hosts.len() as u8
    }

    fn host_info(&self, host: u8) -> (&str, Ipv4Addr) {
        let idx = usize::from(host.saturating_sub(1)) % self.hosts.len();
        let (name, ip) = &self.hosts[idx];
        (name.as_str(), *ip)
    }

    fn pick_host(&self, selector: u8) -> u8 {
        let n = self.host_count();
        if selector >= 1 && selector <= n { selector } else { (selector % n) + 1 }
    }

    fn pick_other_host(&self, current: u8, selector: u8) -> u8 {
        let n = self.host_count();
        let mut h = self.pick_host(selector);
        if h == current {
            h = (current % n) + 1;
        }
        h
    }

    fn is_host_down(&self, host: u8) -> bool {
        self.down_hosts.contains(&host)
    }

    fn fault_free(&self, host: u8) -> bool {
        self.bucket_fault == BucketFaultLevel::Healthy
            && !self.net_partitioned
            && !self.is_host_down(host)
    }

    fn active_faults(&self) -> ActiveFaults {
        ActiveFaults {
            bucket: self.bucket_fault,
            net_partitioned: self.net_partitioned,
            disk_faults: false,
            nvme_latency: false,
            buggify: true,
            down_hosts: self.down_hosts.len() as u8,
        }
    }

    fn pick_live_cell(&self, selector: u8) -> Option<usize> {
        let live = self.model.live_cell_indices();
        if live.is_empty() {
            return None;
        }
        Some(live[usize::from(selector) % live.len()])
    }

    fn call_host(&self, host: u8, req: &Value) -> Result<Value> {
        let (_, ip) = self.host_info(host);
        agent_call(ip, req, Duration::from_secs(4))
    }

    fn close_open_guest_for_cell(&mut self, cell_id: u64) {
        if let Some(host) = self.open_guests.remove(&cell_id) {
            let tenant = self.model.cells.iter_mut().find(|c| c.cell == cell_id).map(|cell| {
                cell.guest_open = false;
                cell.tenant
            });
            if let Some(tenant) = tenant
                && !self.is_host_down(host)
            {
                // Best-effort close before ownership moves; host may be partitioned or down.
                let _ = self.call_host(
                    host,
                    &json!({
                        "op": "CloseCell",
                        "tenant": tenant,
                        "cell": cell_id,
                        "drop_local": false,
                    }),
                );
            }
        }
    }

    fn take_or_place(
        &mut self,
        idx: usize,
        host: u8,
        token: u64,
        force_drop_wal: bool,
    ) -> std::result::Result<(), Option<Value>> {
        let (tenant, cell_id, capacity, kind_str, fsync_str, owner, left) = {
            let c = &mut self.model.cells[idx];
            c.takes_asked.insert(token);
            let kind = match c.kind {
                SimCellKind::Disk => "disk",
                SimCellKind::Sqlite => "sqlite",
                SimCellKind::Memory => "memory",
            };
            let fsync = match c.fsync {
                SimFsync::Ordered => "ordered",
                SimFsync::Wal => "wal",
            };
            (c.tenant, c.cell, c.capacity, kind, fsync, c.owner, host != c.owner || c.contested)
        };

        let create_req = json!({
            "op": "CreateCell",
            "tenant": tenant,
            "cell": cell_id,
            "capacity": capacity,
            "token": token,
            "kind": kind_str,
            "fsync": fsync_str,
            "ephemeral": false,
            "force_drop_wal": force_drop_wal,
        });

        let create_resp = match self.call_host(host, &create_req) {
            Ok(v) => v,
            Err(_) => return Err(None),
        };
        if create_resp.get("ok").and_then(Value::as_bool) == Some(true) {
            let c = &mut self.model.cells[idx];
            if host == owner {
                c.demote_ordered_to_unsure();
                c.owner_files_left();
            }
            c.copy_gone(host);
            c.on_left_copy = false;
            return Ok(());
        }

        let already_exists = create_resp.get("code").and_then(Value::as_str)
            == Some("AlreadyExists")
            || create_resp.get("errno").and_then(Value::as_str) == Some("EEXIST");
        if !already_exists {
            return Err(Some(create_resp));
        }
        if host == owner && force_drop_wal {
            return Err(Some(create_resp));
        }

        if !force_drop_wal {
            let place_req = json!({
                "op": "PlaceCell",
                "tenant": tenant,
                "cell": cell_id,
                "token": token,
            });
            let place_resp = match self.call_host(host, &place_req) {
                Ok(v) => v,
                Err(_) => return Err(None),
            };
            if place_resp.get("ok").and_then(Value::as_bool) == Some(true) {
                self.model.cells[idx].on_left_copy |= left;
                return Ok(());
            }
            let errno = place_resp.get("errno").and_then(Value::as_str).unwrap_or("");
            let code = place_resp.get("code").and_then(Value::as_str).unwrap_or("");
            let msg = place_resp.get("error").and_then(Value::as_str).unwrap_or("");
            let stale_or_missing =
                left && (errno == "ESTALE" || msg.contains("ESTALE") || code == "NotFound");
            if !stale_or_missing {
                return Err(Some(place_resp));
            }
            if host == owner {
                let c = &mut self.model.cells[idx];
                c.demote_ordered_to_unsure();
                c.owner_files_left();
            }
        }

        // Drop stale local copy and re-create from the bucket.
        let drop_req = json!({
            "op": "DeleteCell",
            "tenant": tenant,
            "cell": cell_id,
            "close_first": true,
            "drop_only": true,
        });
        let drop_resp = match self.call_host(host, &drop_req) {
            Ok(v) => v,
            Err(_) => return Err(None),
        };
        if drop_resp.get("ok").and_then(Value::as_bool) != Some(true) {
            let code = drop_resp.get("code").and_then(Value::as_str).unwrap_or("");
            if code != "NotFound" {
                return Err(Some(drop_resp));
            }
        }
        let retry_resp = match self.call_host(host, &create_req) {
            Ok(v) => v,
            Err(_) => return Err(None),
        };
        if retry_resp.get("ok").and_then(Value::as_bool) == Some(true) {
            self.model.cells[idx].on_left_copy = false;
            Ok(())
        } else {
            Err(Some(retry_resp))
        }
    }

    /// Drops any stale local copy of cell `idx` on `host` and re-creates it from the bucket
    /// (mirrors MadSim's `ExecCtx::make_again`).
    fn make_again(&mut self, idx: usize, host: u8, token: u64) -> Result<bool> {
        let (tenant, cell_id, capacity, kind_str, fsync_str) = {
            let c = &mut self.model.cells[idx];
            c.takes_asked.insert(token);
            let kind = match c.kind {
                SimCellKind::Disk => "disk",
                SimCellKind::Sqlite => "sqlite",
                SimCellKind::Memory => "disk",
            };
            let fsync = match c.fsync {
                SimFsync::Ordered => "ordered",
                SimFsync::Wal => "wal",
            };
            (c.tenant, c.cell, c.capacity, kind, fsync)
        };
        let drop_req = json!({
            "op": "DeleteCell",
            "tenant": tenant,
            "cell": cell_id,
            "close_first": true,
            "drop_only": true,
        });
        let Ok(drop_resp) = self.call_host(host, &drop_req) else {
            return Ok(false);
        };
        if drop_resp.get("ok").and_then(Value::as_bool) != Some(true)
            && drop_resp.get("code").and_then(Value::as_str) != Some("NotFound")
        {
            return Ok(false);
        }
        let create_req = json!({
            "op": "CreateCell",
            "tenant": tenant,
            "cell": cell_id,
            "capacity": capacity,
            "token": token,
            "kind": kind_str,
            "fsync": fsync_str,
            "ephemeral": false,
            "force_drop_wal": false,
        });
        let Ok(create_resp) = self.call_host(host, &create_req) else {
            return Ok(false);
        };
        if create_resp.get("ok").and_then(Value::as_bool) == Some(true) {
            self.model.cells[idx].on_left_copy = false;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn close_temp_handle(&self, host: u8, tenant: u64, cell_id: u64) {
        if !self.is_host_down(host) && !self.open_guests.contains_key(&cell_id) {
            // Release any temporary agent handle when the model does not hold an open guest.
            let _ = self.call_host(
                host,
                &json!({
                    "op": "CloseCell",
                    "tenant": tenant,
                    "cell": cell_id,
                    "drop_local": false,
                }),
            );
        }
    }

    /// Ensures cell `idx` can be opened on its current owner, mirroring MadSim's
    /// `ExecCtx::open_guest_on_cell`: when `PlaceCell` left the cell on an old local copy
    /// (`on_left_copy`) and `OpenCell` returns `ESTALE` (because `Wal::rebase` detected
    /// divergence under `wal_follows`), drops the stale local copy, re-takes from the bucket,
    /// and re-opens cleanly.
    fn ensure_open_on_cell(
        &mut self,
        idx: usize,
        keep_open: bool,
    ) -> Result<std::result::Result<(), Option<Value>>> {
        let owner = self.model.cells[idx].owner;
        let tenant = self.model.cells[idx].tenant;
        let cell_id = self.model.cells[idx].cell;
        let open_req = json!({
            "op": "OpenCell",
            "tenant": tenant,
            "cell": cell_id,
            "keep_open": keep_open,
        });
        let mut resp = match self.call_host(owner, &open_req) {
            Ok(v) => v,
            Err(_) => return Ok(Err(None)),
        };
        let is_estale = resp.get("ok").and_then(Value::as_bool) != Some(true)
            && (resp.get("errno").and_then(Value::as_str) == Some("ESTALE")
                || resp.get("error").and_then(Value::as_str).is_some_and(|e| e.contains("ESTALE")));
        if is_estale && self.model.cells[idx].on_left_copy {
            let token = self.model.alloc_token();
            let made = self.make_again(idx, owner, token)?;
            let cell = &mut self.model.cells[idx];
            cell.maybe_dropped();
            if made {
                cell.taken(owner, token, false);
                cell.head_durable = true;
                resp = match self.call_host(owner, &open_req) {
                    Ok(v) => v,
                    Err(_) => return Ok(Err(None)),
                };
            } else {
                // `make_again` may have dropped the stale local copy before `CreateCell` failed.
                cell.needs_reopen = true;
            }
        }
        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
            let cell = &mut self.model.cells[idx];
            cell.opened_by_owner = true;
            cell.on_left_copy = false;
            cell.closing_refused = false;
            cell.uncommitted = false;
            Ok(Ok(()))
        } else {
            Ok(Err(Some(resp)))
        }
    }

    fn execute_op(&mut self, op: Op) -> Result<Outcome> {
        let target_cell = match op {
            Op::TakeCell { cell_idx, .. }
            | Op::PlaceCell { cell_idx }
            | Op::DropCell { cell_idx }
            | Op::DeleteCell { cell_idx }
            | Op::ResizeCell { cell_idx, .. }
            | Op::StatCell { cell_idx }
            | Op::SyncCell { cell_idx }
            | Op::MakeVersion { cell_idx, .. }
            | Op::ForkCell { cell_idx, .. }
            | Op::GuestOpen { cell_idx }
            | Op::GuestClose { cell_idx }
            | Op::GuestWriteCommit { cell_idx, .. }
            | Op::GuestFreeCommit { cell_idx, .. }
            | Op::GuestReadVerify { cell_idx }
            | Op::RivalTake { cell_idx, .. }
            | Op::StaleManagerAsk { cell_idx, .. } => self.pick_live_cell(cell_idx),
            _ => None,
        };
        let before = target_cell.map(|i| self.model.cells[i].abstract_state());

        let outcome = if self.wal_follows_witness.is_some() {
            self.step_with_wal_follows_witness(op, target_cell)?
        } else {
            self.dispatch_op(op, target_cell)?
        };

        let after =
            target_cell.and_then(|i| self.model.cells.get(i)).map(CellModel::abstract_state);
        self.report.record_step(
            &op,
            StepObservation {
                op_tag: op.tag(),
                outcome,
                before,
                after,
                faults: self.active_faults(),
            },
        );
        if let Some(after) = after {
            sdk::state_tag(0, u64::from(after.bits));
        }
        sdk::state_tag(1, self.report.ops_effective);
        Ok(outcome)
    }

    fn step_with_wal_follows_witness(
        &mut self,
        op: Op,
        target_cell: Option<usize>,
    ) -> Result<Outcome> {
        let finished = self.wal_follows_witness.as_ref().is_none_or(|w| w.finished);
        if finished {
            return self.dispatch_op(op, target_cell);
        }
        let is_read = matches!(op, Op::GuestReadVerify { .. });
        let ready_for_designated = self.wal_follows_witness.as_ref().is_some_and(|w| {
            w.owner_a.is_some()
                && w.local_wal_dirty_on_a
                && w.crashed_a_with_disk
                && w.read_on_b
                && w.uploaded_on_b
                && w.restarted_a
                && w.taken_back_on_a
        });
        let owner_a = self.wal_follows_witness.as_ref().and_then(|w| w.owner_a);
        if is_read && ready_for_designated {
            let expected_extents: BTreeSet<ExtentId> = self
                .model
                .cells
                .first()
                .map(|c| c.must_read_extents(true).into_keys().collect())
                .unwrap_or_default();
            if let (Some(a), Some(cell)) = (owner_a, self.model.cells.first())
                && cell.owner == a
                && self.fault_free(a)
                && !expected_extents.is_empty()
            {
                if let Some(w) = self.wal_follows_witness.as_mut() {
                    w.designated_extents = Some(expected_extents);
                    w.finished = true;
                }
                let res = self.dispatch_op(op, target_cell);
                if let Some(w) = self.wal_follows_witness.as_mut() {
                    w.designated_extents = None;
                }
                let outcome = res?;
                if outcome == Outcome::Done {
                    if let Some(w) = self.wal_follows_witness.as_mut() {
                        w.verified_on_a = true;
                    }
                    sdk::sometimes!(true, "wal-follows-witness-verified");
                }
                return Ok(outcome);
            }
        }
        let blackholed_before = self.bucket_fault == BucketFaultLevel::BlackHole;
        let outcome = self.dispatch_op(op, target_cell)?;
        if !matches!(outcome, Outcome::Done | Outcome::Committed { .. }) {
            // Do not disarm the witness when an unrelated/intermediate op fails or skips (e.g.
            // an upload attempt on host A's stale copy before the final GuestReadVerify).
            return Ok(outcome);
        }
        match op {
            Op::GuestFreeCommit { commit: SimCommit::Ordered, .. } => {
                if self.wal_follows_witness.as_ref().is_some_and(|w| !w.crashed_a_with_disk)
                    && blackholed_before
                    && let Some(cell) = self.model.cells.first()
                    && !cell.ordered_freed.is_empty()
                {
                    let a = cell.owner;
                    if let Some(w) = self.wal_follows_witness.as_mut() {
                        w.owner_a = Some(a);
                        w.local_wal_dirty_on_a = true;
                    }
                }
            }
            Op::GuestWriteCommit { commit: SimCommit::Ordered, .. } => {
                if self.wal_follows_witness.as_ref().is_some_and(|w| !w.crashed_a_with_disk)
                    && let Some(cell) = self.model.cells.first()
                    && !cell.ordered_pending.is_empty()
                {
                    let a = cell.owner;
                    if let Some(w) = self.wal_follows_witness.as_mut() {
                        w.owner_a = Some(a);
                        w.local_wal_dirty_on_a = true;
                    }
                }
            }
            Op::CrashHost { host, lose_disk, .. } => {
                let crashed_host = self.pick_host(host);
                if let Some(w) = self.wal_follows_witness.as_mut()
                    && w.local_wal_dirty_on_a
                    && w.owner_a == Some(crashed_host)
                    && !lose_disk
                {
                    w.crashed_a_with_disk = true;
                }
            }
            Op::GuestReadVerify { .. } => {
                if let Some(cell) = self.model.cells.first() {
                    let cur_owner = cell.owner;
                    let fault_free = self.fault_free(cur_owner);
                    if let Some(w) = self.wal_follows_witness.as_mut()
                        && w.crashed_a_with_disk
                        && !w.read_on_b
                        && w.owner_a.is_some_and(|a| cur_owner != a)
                        && fault_free
                    {
                        w.owner_b = Some(cur_owner);
                        w.read_on_b = true;
                    }
                }
            }
            Op::GuestWriteCommit { commit: SimCommit::Uploaded, .. } => {
                if let Some(cell) = self.model.cells.first() {
                    let cur_owner = cell.owner;
                    if let Some(w) = self.wal_follows_witness.as_mut()
                        && w.read_on_b
                        && w.owner_b == Some(cur_owner)
                    {
                        w.uploaded_on_b = true;
                    }
                }
            }
            Op::RestartHost { host } => {
                let restarted = self.pick_host(host);
                if let Some(w) = self.wal_follows_witness.as_mut()
                    && w.uploaded_on_b
                    && w.owner_a == Some(restarted)
                {
                    w.restarted_a = true;
                }
            }
            Op::TakeCell { target_host, .. } => {
                let dst = self.pick_host(target_host);
                if let Some(w) = self.wal_follows_witness.as_mut()
                    && w.restarted_a
                    && w.owner_a == Some(dst)
                {
                    w.taken_back_on_a = true;
                }
            }
            _ => {}
        }
        Ok(outcome)
    }

    fn dispatch_op(&mut self, op: Op, target_cell: Option<usize>) -> Result<Outcome> {
        match op {
            Op::CreateCell {
                host,
                tenant,
                kind,
                fsync,
                ephemeral,
                large_cap,
                short_upload_interval,
            } => self.op_create_cell(CreateArgs {
                host,
                tenant,
                kind,
                fsync,
                ephemeral,
                large_cap,
                short_upload_interval,
            }),
            Op::TakeCell { target_host, force_drop_wal, .. } => {
                self.op_take_cell(target_cell, target_host, force_drop_wal)
            }
            Op::PlaceCell { .. } => self.op_place_cell(target_cell),
            Op::DropCell { .. } => self.op_drop_cell(target_cell),
            Op::DeleteCell { .. } => self.op_delete_cell(target_cell),
            Op::ResizeCell { grow_steps, .. } => self.op_resize_cell(target_cell, grow_steps),
            Op::StatCell { .. } => self.op_stat_cell(target_cell),
            Op::SyncCell { .. } => self.op_sync_cell(target_cell),
            Op::MakeVersion { keep_last, .. } => self.op_make_version(target_cell, keep_last),
            Op::ForkCell {
                ver_idx, target_host, target_tenant, persistent, fsync, warm, ..
            } => self.op_fork_cell(
                target_cell,
                ForkArgs { ver_idx, target_host, target_tenant, persistent, fsync, warm },
            ),
            Op::GuestOpen { .. } => self.op_guest_open(target_cell),
            Op::GuestClose { .. } => self.op_guest_close(target_cell),
            Op::GuestWriteCommit { commit, size, burst_len, salt, .. } => {
                self.op_guest_write_commit(target_cell, commit, size, burst_len, salt)
            }
            Op::GuestFreeCommit { commit, .. } => self.op_guest_free_commit(target_cell, commit),
            Op::GuestReadVerify { .. } => self.op_guest_read_verify(target_cell),
            Op::RivalTake { rival_host, .. } => self.op_rival_take(target_cell, rival_host),
            Op::StaleManagerAsk { host, ask, pause, .. } => {
                self.op_stale_manager_ask(target_cell, host, ask, pause)
            }
            Op::CrashHost { host, lose_disk, restart_now } => {
                self.op_crash_host(host, lose_disk, restart_now)
            }
            Op::RestartHost { host } => self.op_restart_host(host),
            Op::PauseHost { host, millis } => self.op_pause_host(host, millis),
            Op::BucketFault { level } => self.op_bucket_fault(level),
            Op::NetworkFault { kind } => self.op_network_fault(kind),
            Op::AdvanceTime { millis } => {
                std::thread::sleep(Duration::from_millis(u64::from(millis.min(2000))));
                Ok(Outcome::Done)
            }
            _ => Ok(Outcome::Skipped),
        }
    }

    fn op_create_cell(&mut self, args: CreateArgs) -> Result<Outcome> {
        let CreateArgs { host, tenant, kind, fsync, ephemeral, large_cap, short_upload_interval } =
            args;
        if self.model.live_cell_indices().len() >= MAX_CELLS {
            return Ok(Outcome::Skipped);
        }
        let h = self.pick_host(host);
        if self.is_host_down(h) {
            return Ok(Outcome::Skipped);
        }
        let eff_kind = if kind == SimCellKind::Memory { SimCellKind::Disk } else { kind };
        let eff_fsync = if ephemeral { SimFsync::Ordered } else { fsync };
        let capacity = if large_cap { LARGE_CELL_CAPACITY } else { DEFAULT_CELL_CAPACITY };
        let token = self.model.alloc_token();
        let req = json!({
            "op": "CreateCell",
            "tenant": u64::from(tenant % 2),
            "cell": 0,
            "capacity": capacity,
            "token": token,
            "kind": match eff_kind {
                SimCellKind::Disk => "disk",
                SimCellKind::Sqlite => "sqlite",
                SimCellKind::Memory => "disk",
            },
            "fsync": match eff_fsync {
                SimFsync::Ordered => "ordered",
                SimFsync::Wal => "wal",
            },
            "ephemeral": ephemeral,
            "upload_interval_ms": if short_upload_interval { Value::from(500) } else { Value::Null },
        });
        let resp = match self.call_host(h, &req) {
            Ok(v) => v,
            Err(_) => return Ok(Outcome::GaveUp),
        };
        if resp.get("ok").and_then(Value::as_bool) != Some(true) {
            return Ok(Outcome::Refused(0));
        }
        let cell_id = resp.get("cell").and_then(Value::as_u64).context("missing cell id")?;
        let resp_tenant = resp.get("tenant").and_then(Value::as_u64).unwrap_or(0);
        let eph_inc = ephemeral.then_some(1);
        let cell =
            CellModel::new(cell_id, resp_tenant, eff_kind, eff_fsync, capacity, h, token, eph_inc);
        self.model.cells.push(cell);
        self.report.cell_kinds.insert(eff_kind);
        self.report.fsync_modes.insert(eff_fsync);
        Ok(Outcome::Done)
    }

    fn op_take_cell(
        &mut self,
        target_cell: Option<usize>,
        target_host: u8,
        force_drop_wal: bool,
    ) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        if self.model.cells[idx].is_ephemeral() {
            return Ok(Outcome::Skipped);
        }
        let dst = self.pick_host(target_host);
        if self.is_host_down(dst) {
            return Ok(Outcome::Skipped);
        }
        let cell_id = self.model.cells[idx].cell;
        let old_owner = self.model.cells[idx].owner;
        if old_owner != dst || self.model.cells[idx].needs_reopen || self.model.cells[idx].contested
        {
            self.close_open_guest_for_cell(cell_id);
            // Also ensure no stale handle remains cached on `dst` before CreateCell/PlaceCell.
            let _ = self.call_host(
                dst,
                &json!({
                    "op": "CloseCell",
                    "tenant": self.model.cells[idx].tenant,
                    "cell": cell_id,
                    "drop_local": false,
                }),
            );
        }
        let new_token = self.model.alloc_token();
        match self.take_or_place(idx, dst, new_token, force_drop_wal) {
            Ok(()) => {
                let c = &mut self.model.cells[idx];
                c.taken(dst, new_token, force_drop_wal);
                c.head_durable = true;
                Ok(Outcome::Done)
            }
            Err(Some(resp)) => {
                let msg = resp.get("error").and_then(Value::as_str).unwrap_or("");
                let loss = is_loss_error(msg);
                sdk::always!(!loss, "take-cell-loss-error", "TakeCell reported loss: {resp}");
                ensure!(!loss, "TakeCell reported data loss/corruption: {resp}");
                self.model.cells[idx].contested = true;
                Ok(Outcome::Refused(0))
            }
            Err(None) => {
                let c = &mut self.model.cells[idx];
                c.contested = true;
                if old_owner != dst {
                    c.demote_ordered_to_unsure();
                }
                Ok(Outcome::GaveUp)
            }
        }
    }

    fn op_place_cell(&mut self, target_cell: Option<usize>) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        let owner = self.model.cells[idx].owner;
        if self.is_host_down(owner) || self.model.cells[idx].is_ephemeral() {
            return Ok(Outcome::Skipped);
        }
        let token = self.model.alloc_token();
        let req = json!({
            "op": "PlaceCell",
            "tenant": self.model.cells[idx].tenant,
            "cell": self.model.cells[idx].cell,
            "token": token,
        });
        let resp = match self.call_host(owner, &req) {
            Ok(v) => v,
            Err(_) => {
                self.model.cells[idx].contested = true;
                return Ok(Outcome::GaveUp);
            }
        };
        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
            self.model.cells[idx].fenced(token);
            Ok(Outcome::Done)
        } else {
            self.model.cells[idx].contested = true;
            Ok(Outcome::Refused(0))
        }
    }

    fn op_drop_cell(&mut self, target_cell: Option<usize>) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        let owner = self.model.cells[idx].owner;
        if self.is_host_down(owner) || self.model.cells[idx].is_ephemeral() {
            return Ok(Outcome::Skipped);
        }
        let cell_id = self.model.cells[idx].cell;
        self.close_open_guest_for_cell(cell_id);
        let req = json!({
            "op": "DeleteCell",
            "tenant": self.model.cells[idx].tenant,
            "cell": cell_id,
            "close_first": true,
            "drop_only": true,
        });
        let resp = match self.call_host(owner, &req) {
            Ok(v) => v,
            Err(_) => return Ok(Outcome::GaveUp),
        };
        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
            let c = &mut self.model.cells[idx];
            c.demote_ordered_to_unsure();
            c.needs_reopen = true;
            c.copy_gone(owner);
            Ok(Outcome::Done)
        } else {
            Ok(Outcome::Refused(0))
        }
    }

    fn op_delete_cell(&mut self, target_cell: Option<usize>) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        // Keep at least one live cell in short structured exploration sequences.
        if self.model.live_cell_indices().len() <= 1 {
            return Ok(Outcome::Skipped);
        }
        let owner = self.model.cells[idx].owner;
        if self.is_host_down(owner) {
            return Ok(Outcome::Skipped);
        }
        let cell_id = self.model.cells[idx].cell;
        self.close_open_guest_for_cell(cell_id);
        let req = json!({
            "op": "DeleteCell",
            "tenant": self.model.cells[idx].tenant,
            "cell": cell_id,
            "close_first": true,
            "drop_only": false,
        });
        let resp = match self.call_host(owner, &req) {
            Ok(v) => v,
            Err(_) => {
                self.model.cells[idx].maybe_deleted = true;
                return Ok(Outcome::GaveUp);
            }
        };
        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
            self.model.cells[idx].deleted = true;
            Ok(Outcome::Done)
        } else {
            Ok(Outcome::Refused(0))
        }
    }

    fn op_resize_cell(&mut self, target_cell: Option<usize>, grow_steps: u8) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        let owner = self.model.cells[idx].owner;
        if self.is_host_down(owner) {
            return Ok(Outcome::Skipped);
        }
        let delta = u64::from((grow_steps % 4) + 1) * (1024 * 1024);
        let next_cap = self.model.cells[idx].capacity.saturating_add(delta).min(32 * 1024 * 1024);
        let req = json!({
            "op": "ResizeCell",
            "tenant": self.model.cells[idx].tenant,
            "cell": self.model.cells[idx].cell,
            "capacity": next_cap,
        });
        let resp = match self.call_host(owner, &req) {
            Ok(v) => v,
            Err(_) => return Ok(Outcome::GaveUp),
        };
        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
            self.model.cells[idx].capacity = next_cap;
            Ok(Outcome::Done)
        } else {
            Ok(Outcome::Refused(0))
        }
    }

    fn op_stat_cell(&mut self, target_cell: Option<usize>) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        let owner = self.model.cells[idx].owner;
        if self.is_host_down(owner) {
            return Ok(Outcome::Skipped);
        }
        let req = json!({
            "op": "StatCell",
            "tenant": self.model.cells[idx].tenant,
            "cell": self.model.cells[idx].cell,
        });
        let resp = match self.call_host(owner, &req) {
            Ok(v) => v,
            Err(_) => return Ok(Outcome::GaveUp),
        };
        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(Outcome::Done)
        } else {
            Ok(Outcome::Refused(0))
        }
    }

    fn op_sync_cell(&mut self, target_cell: Option<usize>) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        let owner = self.model.cells[idx].owner;
        if self.is_host_down(owner) || self.model.cells[idx].is_ephemeral() {
            return Ok(Outcome::Skipped);
        }
        let req = json!({
            "op": "SyncCell",
            "tenant": self.model.cells[idx].tenant,
            "cell": self.model.cells[idx].cell,
        });
        let resp = match self.call_host(owner, &req) {
            Ok(v) => v,
            Err(_) => return Ok(Outcome::GaveUp),
        };
        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
            let c = &mut self.model.cells[idx];
            c.promote_all_to_cold();
            c.head_durable = true;
            Ok(Outcome::Done)
        } else {
            Ok(Outcome::Refused(0))
        }
    }

    fn op_make_version(&mut self, target_cell: Option<usize>, keep_last: u8) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        let owner = self.model.cells[idx].owner;
        if self.is_host_down(owner) || self.model.cells[idx].is_ephemeral() {
            return Ok(Outcome::Skipped);
        }
        let req = json!({
            "op": "MakeVersion",
            "tenant": self.model.cells[idx].tenant,
            "cell": self.model.cells[idx].cell,
            "keep_last": keep_last,
        });
        let resp = match self.call_host(owner, &req) {
            Ok(v) => v,
            Err(_) => return Ok(Outcome::GaveUp),
        };
        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
            if let Some(ver_id) = resp.get("version").and_then(Value::as_u64) {
                let c = &mut self.model.cells[idx];
                c.promote_all_to_cold();
                c.head_durable = true;
                let snap = c.snapshot_version(ver_id);
                c.versions.push(snap);
            }
            Ok(Outcome::Done)
        } else {
            Ok(Outcome::Refused(0))
        }
    }

    fn op_fork_cell(&mut self, target_cell: Option<usize>, args: ForkArgs) -> Result<Outcome> {
        let ForkArgs { ver_idx, target_host, target_tenant, persistent, fsync, warm } = args;
        if self.model.live_cell_indices().len() >= MAX_CELLS {
            return Ok(Outcome::Skipped);
        }
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        let live_vers: Vec<usize> = self.model.cells[idx]
            .versions
            .iter()
            .enumerate()
            .filter_map(|(i, v)| (!v.dropped).then_some(i))
            .collect();
        if live_vers.is_empty() {
            return Ok(Outcome::Skipped);
        }
        let vi = live_vers[usize::from(ver_idx) % live_vers.len()];
        let ver = self.model.cells[idx].versions[vi].clone();
        let dst = self.pick_host(target_host);
        if self.is_host_down(dst) {
            return Ok(Outcome::Skipped);
        }
        let token = self.model.alloc_token();
        let parent_tenant = self.model.cells[idx].tenant;
        let dst_tenant = if ver.shared && target_tenant != 0 {
            u64::from(target_tenant % 2)
        } else {
            parent_tenant
        };
        let eff_fsync = if persistent { fsync } else { SimFsync::Ordered };
        let req = json!({
            "op": "ForkCell",
            "tenant": parent_tenant,
            "cell": self.model.cells[idx].cell,
            "version": ver.id,
            "ephemeral": !persistent,
            "warm": warm,
            "token": if persistent { Value::from(token) } else { Value::Null },
            "capacity": if persistent { Value::from(self.model.cells[idx].capacity) } else { Value::Null },
            "fsync": match eff_fsync {
                SimFsync::Ordered => "ordered",
                SimFsync::Wal => "wal",
            },
            "target_tenant": if dst_tenant != parent_tenant { Value::from(dst_tenant) } else { Value::Null },
        });
        let resp = match self.call_host(dst, &req) {
            Ok(v) => v,
            Err(_) => return Ok(Outcome::GaveUp),
        };
        if resp.get("ok").and_then(Value::as_bool) != Some(true) {
            return Ok(Outcome::Refused(0));
        }
        let child_id = resp.get("cell").and_then(Value::as_u64).context("missing fork cell id")?;
        let cross_host = dst != self.model.cells[idx].owner;
        let cross_tenant = dst_tenant != parent_tenant;
        let child = self.model.cells[idx].fork_from(
            &ver,
            child_id,
            dst_tenant,
            dst,
            token,
            eff_fsync,
            (!persistent).then_some(1),
        );
        self.model.cells.push(child);
        Ok(Outcome::Forked { cross_host, ephemeral: !persistent, cross_tenant })
    }

    fn op_guest_open(&mut self, target_cell: Option<usize>) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        if self.model.cells[idx].needs_reopen || self.model.cells[idx].block_image {
            return Ok(Outcome::Skipped);
        }
        let owner = self.model.cells[idx].owner;
        if self.is_host_down(owner) {
            return Ok(Outcome::Skipped);
        }
        let cell_id = self.model.cells[idx].cell;
        if self.open_guests.contains_key(&cell_id) {
            return Ok(Outcome::Skipped);
        }
        match self.ensure_open_on_cell(idx, true)? {
            Ok(()) => {
                self.open_guests.insert(cell_id, owner);
                self.model.cells[idx].guest_open = true;
                Ok(Outcome::Done)
            }
            Err(Some(_)) => Ok(Outcome::Failed { at_commit: false, errno: 0 }),
            Err(None) => Ok(Outcome::GaveUp),
        }
    }

    fn op_guest_close(&mut self, target_cell: Option<usize>) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        let cell_id = self.model.cells[idx].cell;
        if !self.open_guests.contains_key(&cell_id) {
            return Ok(Outcome::Skipped);
        }
        self.close_open_guest_for_cell(cell_id);
        Ok(Outcome::Done)
    }

    fn op_guest_write_commit(
        &mut self,
        target_cell: Option<usize>,
        commit: SimCommit,
        size: WriteSize,
        burst_len: u8,
        salt: u8,
    ) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        if self.model.cells[idx].needs_reopen || self.model.cells[idx].block_image {
            return Ok(Outcome::Skipped);
        }
        let owner = self.model.cells[idx].owner;
        if self.is_host_down(owner) {
            return Ok(Outcome::Skipped);
        }
        let cell_id = self.model.cells[idx].cell;
        let tenant = self.model.cells[idx].tenant;
        let is_wal = self.model.cells[idx].is_wal();
        let keep_open = self.open_guests.contains_key(&cell_id);
        if !keep_open {
            match self.ensure_open_on_cell(idx, true)? {
                Ok(()) => {}
                Err(Some(_)) => return Ok(Outcome::Failed { at_commit: false, errno: 0 }),
                Err(None) => return Ok(Outcome::GaveUp),
            }
        }

        let alloc_req = json!({
            "op": "ModelAllocSeq",
            "tenant": tenant,
            "cell": cell_id,
            "keep_open": true,
        });
        let alloc_resp = match self.call_host(owner, &alloc_req) {
            Ok(v) => v,
            Err(_) => {
                self.close_temp_handle(owner, tenant, cell_id);
                return Ok(Outcome::GaveUp);
            }
        };
        if alloc_resp.get("ok").and_then(Value::as_bool) != Some(true) {
            self.close_temp_handle(owner, tenant, cell_id);
            return Ok(Outcome::Failed { at_commit: false, errno: 0 });
        }
        let Some(base_seq) = alloc_resp.get("next_seq").and_then(Value::as_u64) else {
            self.close_temp_handle(owner, tenant, cell_id);
            bail!("ModelAllocSeq missing next_seq");
        };

        let count = match size {
            WriteSize::LargeExtent => 1,
            _ => burst_len.clamp(1, 3),
        };
        let byte_len = match size {
            WriteSize::Block4K => 4096,
            WriteSize::Medium16K => 16 * 1024,
            WriteSize::MultiPart96K => 96 * 1024,
            // Bound single-extent JSON line size cleanly inside the agent's 4 MiB line cap.
            WriteSize::LargeExtent => 64 * 1024,
        };

        let mut specs = BTreeMap::new();
        let mut writes = Vec::with_capacity(usize::from(count));
        for i in 0..count {
            let seq = base_seq + u64::from(i);
            let spec = BlockSpec {
                cell: cell_id,
                sequence: seq,
                len: byte_len,
                salt: salt.wrapping_add(i),
            };
            let uploaded = commit == SimCommit::Uploaded && i + 1 == count;
            writes.push(json!({
                "seq": seq,
                "data_hex": encode_hex(&spec.bytes()),
                "uploaded": uploaded,
            }));
            specs.insert(seq, spec);
        }

        self.model.cells[idx].at_rest = false;
        let write_req = json!({
            "op": "ModelWriteCommit",
            "tenant": tenant,
            "cell": cell_id,
            "writes": writes,
            "keep_open": keep_open,
        });
        let resp = match self.call_host(owner, &write_req) {
            Ok(v) => v,
            Err(_) => {
                // Unknown delivery: mark every extent in the burst unsure.
                let all_asked: Vec<_> = specs
                    .into_iter()
                    .map(|(seq, spec)| (ExtentId::new(cell_id, seq), spec))
                    .collect();
                self.model.cells[idx].maybe_written(all_asked);
                self.open_guests.remove(&cell_id);
                self.model.cells[idx].guest_open = false;
                self.close_temp_handle(owner, tenant, cell_id);
                return Ok(Outcome::GaveUp);
            }
        };
        if !keep_open {
            self.close_temp_handle(owner, tenant, cell_id);
        }

        let mut told_entries = Vec::new();
        if let Some(arr) = resp.get("told").and_then(Value::as_array) {
            for item in arr {
                if let Some(seq) = item.get("seq").and_then(Value::as_u64) {
                    let uploaded = item.get("uploaded").and_then(Value::as_bool).unwrap_or(false);
                    if let Some(&spec) = specs.get(&seq) {
                        told_entries.push((ExtentId::new(cell_id, seq), spec, uploaded));
                    }
                }
            }
        }
        let mut asked_entries = Vec::new();
        if let Some(arr) = resp.get("asked").and_then(Value::as_array) {
            for item in arr {
                if let Some(seq) = item.as_u64()
                    && let Some(&spec) = specs.get(&seq)
                {
                    asked_entries.push((ExtentId::new(cell_id, seq), spec));
                }
            }
        }

        let c = &mut self.model.cells[idx];
        c.opened_by_owner = true;
        let uploaded_burst = told_entries.last().is_some_and(|(_, _, u)| *u);
        for (ext, spec, item_uploaded) in told_entries {
            let eff = if uploaded_burst || item_uploaded {
                SimCommit::Uploaded
            } else {
                SimCommit::Ordered
            };
            c.write_acknowledged(ext, spec, eff);
            c.commit_acknowledged(eff);
            if eff == SimCommit::Uploaded {
                c.head_durable = true;
            }
        }
        c.maybe_written(asked_entries);

        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(Outcome::Committed { uploaded: commit == SimCommit::Uploaded, wal: is_wal })
        } else {
            self.model.cells[idx].uncommitted = true;
            let at_commit = resp.get("at_commit").and_then(Value::as_bool).unwrap_or(false);
            let raw_errno = resp.get("raw_errno").and_then(Value::as_i64).unwrap_or(0) as i32;
            Ok(Outcome::Failed { at_commit, errno: raw_errno })
        }
    }

    fn op_guest_free_commit(
        &mut self,
        target_cell: Option<usize>,
        commit: SimCommit,
    ) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        if self.model.cells[idx].needs_reopen || self.model.cells[idx].block_image {
            return Ok(Outcome::Skipped);
        }
        let owner = self.model.cells[idx].owner;
        if self.is_host_down(owner) {
            return Ok(Outcome::Skipped);
        }
        let cell_id = self.model.cells[idx].cell;
        let victim = {
            let cell = &self.model.cells[idx];
            let settled = cell.settled.iter().filter(|(_, s)| s.there);
            cell.durable
                .keys()
                .chain(cell.wal_durable.keys())
                .chain(cell.ordered_pending.keys())
                .chain(settled.map(|(ext, _)| ext))
                .find(|e| e.cell == cell_id)
                .copied()
        };
        let Some(ext) = victim else { return Ok(Outcome::Skipped) };
        let keep_open = self.open_guests.contains_key(&cell_id);
        let is_wal = self.model.cells[idx].is_wal();
        let tenant = self.model.cells[idx].tenant;
        if !keep_open {
            match self.ensure_open_on_cell(idx, true)? {
                Ok(()) => {}
                Err(Some(_)) => return Ok(Outcome::Failed { at_commit: false, errno: 0 }),
                Err(None) => return Ok(Outcome::GaveUp),
            }
        }
        self.model.cells[idx].at_rest = false;

        let req = json!({
            "op": "ModelFreeCommit",
            "tenant": tenant,
            "cell": cell_id,
            "ext_cell": ext.cell,
            "ext_seq": ext.sequence,
            "uploaded": commit == SimCommit::Uploaded,
            "keep_open": keep_open,
        });
        let resp = match self.call_host(owner, &req) {
            Ok(v) => v,
            Err(_) => {
                self.model.cells[idx].free_interrupted(ext);
                self.open_guests.remove(&cell_id);
                self.model.cells[idx].guest_open = false;
                self.close_temp_handle(owner, tenant, cell_id);
                return Ok(Outcome::GaveUp);
            }
        };
        if !keep_open {
            self.close_temp_handle(owner, tenant, cell_id);
        }
        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
            let c = &mut self.model.cells[idx];
            c.free_acknowledged(ext, commit);
            c.commit_acknowledged(commit);
            if commit == SimCommit::Uploaded {
                c.head_durable = true;
            }
            Ok(Outcome::Committed { uploaded: commit == SimCommit::Uploaded, wal: is_wal })
        } else {
            self.model.cells[idx].free_interrupted(ext);
            self.model.cells[idx].uncommitted = true;
            let at_commit = resp.get("at_commit").and_then(Value::as_bool).unwrap_or(false);
            let raw_errno = resp.get("raw_errno").and_then(Value::as_i64).unwrap_or(0) as i32;
            Ok(Outcome::Failed { at_commit, errno: raw_errno })
        }
    }

    fn op_guest_read_verify(&mut self, target_cell: Option<usize>) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        if self.model.cells[idx].needs_reopen || self.model.cells[idx].block_image {
            return Ok(Outcome::Skipped);
        }
        let owner = self.model.cells[idx].owner;
        if self.is_host_down(owner) {
            return Ok(Outcome::Skipped);
        }
        let cell_id = self.model.cells[idx].cell;
        let tenant = self.model.cells[idx].tenant;
        let fault_free = self.fault_free(owner);
        let keep_open = self.open_guests.contains_key(&cell_id);

        // Open the cell BEFORE inspecting expectations or returning on an empty extent set, so
        // empty cells are verified openable and stale-copy recovery (`on_left_copy` -> `make_again`)
        // updates the model before we derive `must_read_extents` / `must_be_freed` / `unsure`.
        if !keep_open {
            match self.ensure_open_on_cell(idx, true)? {
                Ok(()) => {}
                Err(Some(resp)) => {
                    let err = resp.get("error").and_then(Value::as_str).unwrap_or("unknown");
                    let loss = is_loss_error(err);
                    sdk::always!(
                        !loss,
                        "read-open-loss-error",
                        "read open reported loss/corruption on cell {cell_id}: {err}"
                    );
                    ensure!(
                        !loss,
                        "read open reported data loss/corruption on cell {cell_id}: {resp}"
                    );
                    let raw_errno =
                        resp.get("raw_errno").and_then(Value::as_i64).unwrap_or(0) as i32;
                    return Ok(Outcome::Failed { at_commit: false, errno: raw_errno });
                }
                Err(None) => return Ok(Outcome::GaveUp),
            }
        }

        let expected = self.model.cells[idx].must_read_extents(true);
        let freed = self.model.cells[idx].must_be_freed(true);
        let unsure = self.model.cells[idx].unsure.clone();

        let mut query = Vec::new();
        for (&ext, spec) in &expected {
            query.push(json!({ "cell": ext.cell, "seq": ext.sequence, "len": spec.len }));
        }
        for &ext in &freed {
            query.push(json!({ "cell": ext.cell, "seq": ext.sequence, "len": 4096 }));
        }
        for (&ext, spec) in &unsure {
            if !expected.contains_key(&ext) && !freed.contains(&ext) {
                query.push(json!({ "cell": ext.cell, "seq": ext.sequence, "len": spec.len }));
            }
        }
        if query.is_empty() {
            if !keep_open {
                self.close_temp_handle(owner, tenant, cell_id);
            }
            return Ok(Outcome::Done);
        }

        let req = json!({
            "op": "ModelReadExtents",
            "tenant": tenant,
            "cell": cell_id,
            "extents": query,
            "keep_open": keep_open,
            "force_reopen": false,
        });
        let resp = match self.call_host(owner, &req) {
            Ok(v) => v,
            Err(_) => {
                self.open_guests.remove(&cell_id);
                self.model.cells[idx].guest_open = false;
                self.close_temp_handle(owner, tenant, cell_id);
                return Ok(Outcome::GaveUp);
            }
        };
        if !keep_open {
            self.close_temp_handle(owner, tenant, cell_id);
        }
        if resp.get("ok").and_then(Value::as_bool) != Some(true) {
            if fault_free {
                let err = resp.get("error").and_then(Value::as_str).unwrap_or("unknown");
                sdk::always!(
                    false,
                    "unexpected-read-error",
                    "fault-free read open failed on cell {cell_id}: {err}"
                );
                bail!("fault-free read failed on cell {cell_id}: {resp}");
            }
            return Ok(Outcome::GaveUp);
        }

        let results = resp
            .get("results")
            .and_then(Value::as_array)
            .context("ModelReadExtents missing results")?;
        let mut by_ext: BTreeMap<ExtentId, &Value> = BTreeMap::new();
        for item in results {
            if let (Some(ec), Some(es)) =
                (item.get("cell").and_then(Value::as_u64), item.get("seq").and_then(Value::as_u64))
            {
                by_ext.insert(ExtentId::new(ec, es), item);
            }
        }

        let designated_wal_follows =
            self.wal_follows_witness.as_ref().and_then(|w| w.designated_extents.as_ref());

        for (&ext, spec) in &expected {
            let item = by_ext.get(&ext).copied().context("missing expected extent result")?;
            let status = item.get("status").and_then(Value::as_str).unwrap_or("err");
            let is_wal_follows_target =
                designated_wal_follows.is_some_and(|set| set.contains(&ext));
            match status {
                "ok" => {
                    let hex = item.get("data_hex").and_then(Value::as_str).unwrap_or("");
                    let actual = decode_hex(hex)?;
                    let want = spec.bytes();
                    let matches = actual == want;
                    sdk::always!(
                        matches,
                        "extent-byte-mismatch",
                        "CORRUPT extent on cell {cell_id} extent {ext:?}: len actual={} want={}",
                        actual.len(),
                        want.len()
                    );
                    ensure!(matches, "CORRUPT extent bytes on cell {cell_id} extent {ext:?}");
                    if is_wal_follows_target {
                        sdk::always!(true, "wal-follows-lost-durable-extent");
                    } else {
                        sdk::always!(true, "lost-durable-extent");
                    }
                }
                "enoent" => {
                    if fault_free {
                        if is_wal_follows_target {
                            let msg = format!(
                                "WAL_FOLLOWS WITNESS LOST DURABLE EXTENT on cell {cell_id} extent {ext:?}: Errno(ENOENT)"
                            );
                            sdk::always!(false, "wal-follows-lost-durable-extent", "{msg}");
                            bail!("{msg}");
                        }
                        let msg = format!(
                            "LOST DURABLE EXTENT on cell {cell_id} extent {ext:?}: Errno(ENOENT)"
                        );
                        sdk::always!(false, "lost-durable-extent", "{msg}");
                        bail!("{msg}");
                    }
                    return Ok(Outcome::GaveUp);
                }
                _ => {
                    let errno = item.get("errno").and_then(Value::as_str).unwrap_or("UNKNOWN");
                    if fault_free {
                        let msg = format!(
                            "unexpected read error on fault-free cell {cell_id} extent {ext:?}: {errno}"
                        );
                        sdk::always!(false, "unexpected-read-error", "{msg}");
                        bail!("{msg}");
                    }
                    return Ok(Outcome::GaveUp);
                }
            }
        }

        for &ext in &freed {
            let item = by_ext.get(&ext).copied().context("missing freed extent result")?;
            let status = item.get("status").and_then(Value::as_str).unwrap_or("err");
            match status {
                "enoent" => {}
                "ok" => {
                    if fault_free {
                        let msg =
                            format!("FREED EXTENT RESURRECTED on cell {cell_id} extent {ext:?}");
                        sdk::always!(false, "freed-extent-resurrected", "{msg}");
                        bail!("{msg}");
                    }
                    return Ok(Outcome::GaveUp);
                }
                _ => {
                    let errno = item.get("errno").and_then(Value::as_str).unwrap_or("UNKNOWN");
                    if fault_free {
                        let msg = format!(
                            "unexpected read error checking freed extent on fault-free cell {cell_id} extent {ext:?}: {errno}"
                        );
                        sdk::always!(false, "unexpected-read-error", "{msg}");
                        bail!("{msg}");
                    }
                    return Ok(Outcome::GaveUp);
                }
            }
        }

        let mut settled_present = Vec::new();
        let mut settled_absent = Vec::new();
        for (&ext, spec) in &unsure {
            if expected.contains_key(&ext) || freed.contains(&ext) {
                continue;
            }
            let item = by_ext.get(&ext).copied().context("missing unsure extent result")?;
            match item.get("status").and_then(Value::as_str).unwrap_or("err") {
                "ok" => {
                    let hex = item.get("data_hex").and_then(Value::as_str).unwrap_or("");
                    let actual = decode_hex(hex)?;
                    let want = spec.bytes();
                    let matches = actual == want;
                    sdk::always!(
                        matches,
                        "extent-byte-mismatch",
                        "CORRUPT unsure extent on cell {cell_id} extent {ext:?}"
                    );
                    ensure!(matches, "CORRUPT unsure extent on cell {cell_id} extent {ext:?}");
                    settled_present.push((ext, *spec));
                }
                "enoent" => settled_absent.push(ext),
                _ => {
                    let errno = item.get("errno").and_then(Value::as_str).unwrap_or("UNKNOWN");
                    if fault_free {
                        let msg = format!(
                            "unexpected read error checking unsure extent on fault-free cell {cell_id} extent {ext:?}: {errno}"
                        );
                        sdk::always!(false, "unexpected-read-error", "{msg}");
                        bail!("{msg}");
                    }
                    return Ok(Outcome::GaveUp);
                }
            }
        }

        if fault_free && self.model.cells[idx].head_durable {
            self.model.cells[idx].settle(settled_present, settled_absent);
        }
        Ok(Outcome::Done)
    }

    /// Concurrent cross-node fencing race: races `owner`'s conditional head upload
    /// (`ModelWriteCommit(Uploaded)` -> `bucket_head_count_check` / `bucket_head_swap_cas`) against
    /// `rival`'s forced takeover ownership CAS (`CreateCell(force_drop_wal: true)` ->
    /// `bucket_head_take_cas`).
    fn op_rival_take(&mut self, target_cell: Option<usize>, rival_host: u8) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        if self.model.cells[idx].is_ephemeral() || self.model.cells[idx].needs_reopen {
            return Ok(Outcome::Skipped);
        }
        let owner = self.model.cells[idx].owner;
        let rival = self.pick_other_host(owner, rival_host);
        if self.is_host_down(owner) || self.is_host_down(rival) {
            return Ok(Outcome::Skipped);
        }

        let tenant = self.model.cells[idx].tenant;
        let cell_id = self.model.cells[idx].cell;
        let capacity = self.model.cells[idx].capacity;
        let kind_str = match self.model.cells[idx].kind {
            SimCellKind::Disk => "disk",
            SimCellKind::Sqlite => "sqlite",
            SimCellKind::Memory => "disk",
        };
        let fsync_str = match self.model.cells[idx].fsync {
            SimFsync::Ordered => "ordered",
            SimFsync::Wal => "wal",
        };

        // Ensure owner has an open cell handle and obtain its next sequence before the race.
        let alloc_resp = match self.call_host(
            owner,
            &json!({
                "op": "ModelAllocSeq",
                "tenant": tenant,
                "cell": cell_id,
                "keep_open": true,
            }),
        ) {
            Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true) => v,
            _ => return Ok(Outcome::GaveUp),
        };
        let seq1 = alloc_resp
            .get("next_seq")
            .and_then(Value::as_u64)
            .context("RivalTake ModelAllocSeq missing next_seq")?;
        let spec1 = BlockSpec { cell: cell_id, sequence: seq1, len: 4096, salt: 0x5a };
        let spec2 = BlockSpec { cell: cell_id, sequence: seq1 + 1, len: 4096, salt: 0xa5 };
        let write_req = json!({
            "op": "ModelWriteCommit",
            "tenant": tenant,
            "cell": cell_id,
            "writes": [
                { "seq": seq1, "data_hex": encode_hex(&spec1.bytes()), "uploaded": true },
                { "seq": seq1 + 1, "data_hex": encode_hex(&spec2.bytes()), "uploaded": true },
            ],
            "keep_open": true,
        });

        let new_token = self.model.alloc_token();
        self.model.cells[idx].takes_asked.insert(new_token);
        let (_, owner_ip) = self.host_info(owner);
        let (_, rival_ip) = self.host_info(rival);
        let take_create_req = json!({
            "op": "CreateCell",
            "tenant": tenant,
            "cell": cell_id,
            "capacity": capacity,
            "token": new_token,
            "kind": kind_str,
            "fsync": fsync_str,
            "ephemeral": false,
            "force_drop_wal": true,
        });
        let take_drop_req = json!({
            "op": "DeleteCell",
            "tenant": tenant,
            "cell": cell_id,
            "close_first": true,
            "drop_only": true,
        });

        let (write_res, take_res) = std::thread::scope(|scope| {
            let t_write =
                scope.spawn(move || agent_call(owner_ip, &write_req, Duration::from_secs(4)));
            let t_take = scope.spawn(move || -> Result<Value> {
                let first = agent_call(rival_ip, &take_create_req, Duration::from_secs(4))?;
                let exists = first.get("code").and_then(Value::as_str) == Some("AlreadyExists")
                    || first.get("errno").and_then(Value::as_str) == Some("EEXIST");
                if !exists {
                    return Ok(first);
                }
                // Rival still had a stale local copy from an earlier turn; drop and re-take.
                let _ = agent_call(rival_ip, &take_drop_req, Duration::from_secs(4));
                agent_call(rival_ip, &take_create_req, Duration::from_secs(4))
            });
            let w = t_write.join().map_err(|_| anyhow!("write race thread panicked"))?;
            let t = t_take.join().map_err(|_| anyhow!("take race thread panicked"))?;
            Ok::<_, anyhow::Error>((w, t))
        })?;

        // Reconcile the concurrent write outcome first (if acknowledged, it happened before rival
        // fenced the owner; if fenced/errored, mark any unacknowledged writes unsure).
        let mut write_fenced = false;
        let specs = [(seq1, spec1), (seq1 + 1, spec2)];
        match &write_res {
            Ok(resp) => {
                if let Some(arr) = resp.get("told").and_then(Value::as_array) {
                    for item in arr {
                        if let Some(seq) = item.get("seq").and_then(Value::as_u64)
                            && let Some(&(_, spec)) = specs.iter().find(|&&(s, _)| s == seq)
                        {
                            let ext = ExtentId::new(cell_id, seq);
                            let c = &mut self.model.cells[idx];
                            c.write_acknowledged(ext, spec, SimCommit::Uploaded);
                            c.commit_acknowledged(SimCommit::Uploaded);
                            c.head_durable = true;
                        }
                    }
                }
                if let Some(arr) = resp.get("asked").and_then(Value::as_array) {
                    let asked: Vec<_> = arr
                        .iter()
                        .filter_map(Value::as_u64)
                        .filter_map(|seq| {
                            specs
                                .iter()
                                .find(|&&(s, _)| s == seq)
                                .map(|&(_, spec)| (ExtentId::new(cell_id, seq), spec))
                        })
                        .collect();
                    self.model.cells[idx].maybe_written(asked);
                }
                if is_fenced_reply(resp) {
                    write_fenced = true;
                }
            }
            Err(_) => {
                // Transport error / timeout is inconclusive, NOT proof of protocol fencing.
                let all: Vec<_> =
                    specs.iter().map(|&(seq, spec)| (ExtentId::new(cell_id, seq), spec)).collect();
                self.model.cells[idx].maybe_written(all);
            }
        }

        match take_res {
            Ok(resp) if resp.get("ok").and_then(Value::as_bool) == Some(true) => {
                // If owner's concurrent upload did not already observe a protocol fencing error,
                // send a post-take uploaded commit on owner's still-open stale handle to prove
                // protocol fencing rejects it (retrying once on transient non-fenced errors).
                if write_fenced {
                    sdk::sometimes!(true, "rival-upload-fenced");
                } else {
                    for attempt in 0..2 {
                        let stale_seq = seq1 + 2 + attempt;
                        let stale_spec = BlockSpec {
                            cell: cell_id,
                            sequence: stale_seq,
                            len: 4096,
                            salt: 0xeeu8.wrapping_add(attempt as u8),
                        };
                        let stale_req = json!({
                            "op": "ModelWriteCommit",
                            "tenant": tenant,
                            "cell": cell_id,
                            "writes": [
                                { "seq": stale_seq, "data_hex": encode_hex(&stale_spec.bytes()), "uploaded": true },
                            ],
                            "keep_open": attempt == 0,
                        });
                        match agent_call(owner_ip, &stale_req, Duration::from_secs(4)) {
                            Ok(stale_resp) => {
                                let stale_ok =
                                    stale_resp.get("ok").and_then(Value::as_bool) == Some(true);
                                sdk::always!(
                                    !stale_ok,
                                    "stale-writer-fenced",
                                    "stale owner {owner} uploaded after rival {rival} took cell {cell_id} at token {new_token}"
                                );
                                ensure!(
                                    !stale_ok,
                                    "stale owner {owner} succeeded upload after rival {rival} took cell {cell_id}"
                                );
                                if is_fenced_reply(&stale_resp) {
                                    sdk::sometimes!(true, "rival-upload-fenced");
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }
                self.close_open_guest_for_cell(cell_id);
                // Ensure the old owner's agent releases any handle opened for the race.
                let _ = self.call_host(
                    owner,
                    &json!({
                        "op": "CloseCell",
                        "tenant": tenant,
                        "cell": cell_id,
                        "drop_local": false,
                    }),
                );
                let c = &mut self.model.cells[idx];
                c.taken(rival, new_token, true);
                c.head_durable = true;
                Ok(Outcome::Done)
            }
            Ok(resp) => {
                self.open_guests.remove(&cell_id);
                self.model.cells[idx].guest_open = false;
                self.close_temp_handle(owner, tenant, cell_id);
                let msg = resp.get("error").and_then(Value::as_str).unwrap_or("");
                let loss = is_loss_error(msg);
                sdk::always!(!loss, "take-cell-loss-error", "RivalTake reported loss: {resp}");
                ensure!(!loss, "RivalTake reported data loss/corruption: {resp}");
                self.model.cells[idx].contested = true;
                Ok(Outcome::Refused(0))
            }
            Err(_) => {
                self.open_guests.remove(&cell_id);
                self.model.cells[idx].guest_open = false;
                self.close_temp_handle(owner, tenant, cell_id);
                self.model.cells[idx].contested = true;
                self.model.cells[idx].demote_ordered_to_unsure();
                Ok(Outcome::GaveUp)
            }
        }
    }

    fn op_stale_manager_ask(
        &mut self,
        target_cell: Option<usize>,
        host: u8,
        ask: StaleAsk,
        _pause: bool,
    ) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        if self.model.cells[idx].is_ephemeral() {
            return Ok(Outcome::Skipped);
        }
        let h = self.pick_host(host);
        if h == self.model.cells[idx].owner || self.is_host_down(h) {
            return Ok(Outcome::Skipped);
        }
        let tenant = self.model.cells[idx].tenant;
        let cell_id = self.model.cells[idx].cell;
        match ask {
            StaleAsk::Sync => {
                // Done or refused, a stale SyncCell tells nothing about the live owner.
                let _ = self
                    .call_host(h, &json!({ "op": "SyncCell", "tenant": tenant, "cell": cell_id }));
                Ok(Outcome::Done)
            }
            StaleAsk::TakeBackOldToken => {
                let Some(&stale_tok) = self.model.cells[idx].stale_tokens.first() else {
                    return Ok(Outcome::Skipped);
                };
                if self.model.cells[idx].token <= stale_tok {
                    return Ok(Outcome::Skipped);
                }
                let kind_str = match self.model.cells[idx].kind {
                    SimCellKind::Disk => "disk",
                    SimCellKind::Sqlite => "sqlite",
                    SimCellKind::Memory => "disk",
                };
                let fsync_str = match self.model.cells[idx].fsync {
                    SimFsync::Ordered => "ordered",
                    SimFsync::Wal => "wal",
                };
                let create_req = json!({
                    "op": "CreateCell",
                    "tenant": tenant,
                    "cell": cell_id,
                    "capacity": self.model.cells[idx].capacity,
                    "token": stale_tok,
                    "kind": kind_str,
                    "fsync": fsync_str,
                    "ephemeral": false,
                    "force_drop_wal": false,
                });
                let Ok(resp) = self.call_host(h, &create_req) else {
                    return Ok(Outcome::GaveUp);
                };
                let durable_head = self.model.cells[idx].head_durable;
                if resp.get("ok").and_then(Value::as_bool) == Some(true) {
                    if durable_head {
                        sdk::always!(
                            false,
                            "stale-token-accepted",
                            "stale token {stale_tok} accepted on CreateCell over {}",
                            self.model.cells[idx].token
                        );
                        bail!("stale token {stale_tok} accepted on cell {cell_id}");
                    }
                    return Ok(Outcome::Done);
                }
                if is_fenced_reply(&resp) {
                    if durable_head {
                        sdk::always!(true, "stale-token-accepted");
                    }
                    return Ok(Outcome::Done);
                }
                let exists = resp.get("code").and_then(Value::as_str) == Some("AlreadyExists")
                    || resp.get("errno").and_then(Value::as_str) == Some("EEXIST");
                if !exists {
                    return Ok(Outcome::Refused(0));
                }
                // PlaceCell records the token locally without hitting the bucket; opening the
                // cell must check the bucket head and fence the stale token with ESTALE.
                let Ok(place) = self.call_host(
                    h,
                    &json!({
                        "op": "PlaceCell",
                        "tenant": tenant,
                        "cell": cell_id,
                        "token": stale_tok,
                    }),
                ) else {
                    return Ok(Outcome::GaveUp);
                };
                if place.get("ok").and_then(Value::as_bool) != Some(true) {
                    if is_fenced_reply(&place) {
                        if durable_head {
                            sdk::always!(true, "stale-token-accepted");
                        }
                        return Ok(Outcome::Done);
                    }
                    return Ok(Outcome::Refused(0));
                }
                let Ok(open) = self.call_host(
                    h,
                    &json!({
                        "op": "OpenCell",
                        "tenant": tenant,
                        "cell": cell_id,
                        "force_reopen": true,
                        "keep_open": false,
                    }),
                ) else {
                    return Ok(Outcome::GaveUp);
                };
                if open.get("ok").and_then(Value::as_bool) == Some(true) {
                    if durable_head {
                        sdk::always!(
                            false,
                            "stale-token-accepted",
                            "stale token {stale_tok} accepted on OpenCell over {}",
                            self.model.cells[idx].token
                        );
                        bail!("stale token {stale_tok} accepted on cell {cell_id}");
                    }
                    return Ok(Outcome::Done);
                }
                if is_fenced_reply(&open) {
                    if durable_head {
                        sdk::always!(true, "stale-token-accepted");
                    }
                    Ok(Outcome::Done)
                } else {
                    Ok(Outcome::Refused(0))
                }
            }
            StaleAsk::Delete => Ok(Outcome::Skipped),
        }
    }

    fn op_crash_host(&mut self, host: u8, lose_disk: bool, restart_now: bool) -> Result<Outcome> {
        let h = self.pick_host(host);
        if self.is_host_down(h) {
            return Ok(Outcome::Skipped);
        }
        let (name, ip) = {
            let (n, ip) = self.host_info(h);
            (n.to_owned(), ip)
        };
        let to_remove: Vec<u64> = self
            .open_guests
            .iter()
            .filter_map(|(&cid, &owner)| (owner == h).then_some(cid))
            .collect();
        for cid in to_remove {
            self.open_guests.remove(&cid);
        }

        if lose_disk {
            sim::call("replace", json!({ "node": name }))?;
            self.model.on_host_crash(h, Crash::DiskLost, 0);
            wait_host_healthy(&name, ip, 120)?;
            self.model.on_host_restart(h);
        } else {
            sim::call("crash", json!({ "node": name }))?;
            self.model.on_host_crash(h, Crash::PowerLost, 0);
            if restart_now {
                sim::call("restart", json!({ "node": name }))?;
                wait_host_healthy(&name, ip, 120)?;
                self.model.on_host_restart(h);
            } else {
                self.down_hosts.insert(h);
            }
        }
        Ok(Outcome::Done)
    }

    fn op_restart_host(&mut self, host: u8) -> Result<Outcome> {
        let h = self.pick_host(host);
        if !self.is_host_down(h) {
            return Ok(Outcome::Skipped);
        }
        let (name, ip) = {
            let (n, ip) = self.host_info(h);
            (n.to_owned(), ip)
        };
        sim::call("restart", json!({ "node": name }))?;
        wait_host_healthy(&name, ip, 120)?;
        self.down_hosts.remove(&h);
        self.model.on_host_restart(h);
        Ok(Outcome::Done)
    }

    fn op_pause_host(&mut self, host: u8, millis: u16) -> Result<Outcome> {
        let h = self.pick_host(host);
        if self.is_host_down(h) {
            return Ok(Outcome::Skipped);
        }
        let name = self.host_info(h).0.to_owned();
        sim::call("pause", json!({ "node": name }))?;
        std::thread::sleep(Duration::from_millis(u64::from(millis.min(400))));
        sim::call("resume", json!({ "node": name }))?;
        Ok(Outcome::Done)
    }

    fn op_bucket_fault(&mut self, level: BucketFaultLevel) -> Result<Outcome> {
        let host_names: Vec<String> = self.hosts.iter().map(|(n, _)| n.clone()).collect();
        match level {
            BucketFaultLevel::Healthy => {
                sim::call("heal", json!({ "a": ["bucket"], "b": host_names }))?;
                for name in &host_names {
                    sim::call(
                        "set_link",
                        json!({
                            "from": name,
                            "to": "bucket",
                            "latency_us": 500,
                            "jitter_us": 100,
                            "drop_ppm": 0,
                            "bidirectional": true,
                        }),
                    )?;
                }
            }
            BucketFaultLevel::BlackHole => {
                // Isolate bucket from cladefsd hosts while keeping driver connected to hosts.
                sim::call(
                    "partition",
                    json!({ "a": ["bucket"], "b": host_names, "symmetric": true }),
                )?;
            }
            BucketFaultLevel::Light | BucketFaultLevel::Medium | BucketFaultLevel::Heavy => {
                sim::call("heal", json!({ "a": ["bucket"], "b": host_names }))?;
                let drop_ppm = match level {
                    BucketFaultLevel::Light => 50_000,
                    BucketFaultLevel::Medium => 150_000,
                    BucketFaultLevel::Heavy => 300_000,
                    BucketFaultLevel::Healthy | BucketFaultLevel::BlackHole => 0,
                };
                for name in &host_names {
                    sim::call(
                        "set_link",
                        json!({
                            "from": name,
                            "to": "bucket",
                            "latency_ms": 15,
                            "jitter_ms": 10,
                            "drop_ppm": drop_ppm,
                            "bidirectional": true,
                        }),
                    )?;
                }
            }
        }
        self.bucket_fault = level;
        Ok(Outcome::Done)
    }

    fn op_network_fault(&mut self, kind: NetFaultKind) -> Result<Outcome> {
        match kind {
            NetFaultKind::Heal => {
                sim::call("heal", json!({}))?;
                self.net_partitioned = false;
                self.bucket_fault = BucketFaultLevel::Healthy;
            }
            NetFaultKind::CutHost { host } => {
                let h = self.pick_host(host);
                let name = self.host_info(h).0.to_owned();
                let mut others: Vec<String> =
                    self.hosts.iter().filter(|(n, _)| *n != name).map(|(n, _)| n.clone()).collect();
                others.push("bucket".to_owned());
                sim::call("partition", json!({ "a": [name], "b": others, "symmetric": true }))?;
                self.net_partitioned = true;
            }
            NetFaultKind::OneWayIn { host } => {
                let h = self.pick_host(host);
                let name = self.host_info(h).0.to_owned();
                sim::call(
                    "partition",
                    json!({ "a": ["bucket"], "b": [name], "symmetric": false }),
                )?;
                self.net_partitioned = true;
            }
            NetFaultKind::OneWayOut { host } => {
                let h = self.pick_host(host);
                let name = self.host_info(h).0.to_owned();
                sim::call(
                    "partition",
                    json!({ "a": [name], "b": ["bucket"], "symmetric": false }),
                )?;
                self.net_partitioned = true;
            }
            NetFaultKind::Shifting { host_a, host_b } => {
                let a = self.pick_host(host_a);
                let b = self.pick_other_host(a, host_b);
                let na = self.host_info(a).0.to_owned();
                let nb = self.host_info(b).0.to_owned();
                sim::call("partition", json!({ "a": [na], "b": [nb], "symmetric": true }))?;
                self.net_partitioned = true;
            }
            NetFaultKind::Lossy { rate_pct, latency_ms } => {
                let drop_ppm = u32::from(rate_pct.min(15)) * 10_000;
                for (name, _) in &self.hosts {
                    sim::call(
                        "set_link",
                        json!({
                            "from": name,
                            "to": "bucket",
                            "latency_ms": u64::from(latency_ms.max(2)),
                            "drop_ppm": drop_ppm,
                            "bidirectional": true,
                        }),
                    )?;
                }
            }
            NetFaultKind::CutFromGcs { .. } => return Ok(Outcome::Skipped),
        }
        Ok(Outcome::Done)
    }

    /// Always runs after the operation sequence finishes, even when shrinking empties `ops`.
    fn heal_and_verify_all(&mut self) -> Result<()> {
        sim::call("heal", json!({}))?;
        self.net_partitioned = false;
        self.op_bucket_fault(BucketFaultLevel::Healthy)?;

        let down: Vec<u8> = self.down_hosts.iter().copied().collect();
        for h in down {
            let (name, ip) = {
                let (n, ip) = self.host_info(h);
                (n.to_owned(), ip)
            };
            sim::call("restart", json!({ "node": name }))?;
            wait_host_healthy(&name, ip, 120)?;
            self.down_hosts.remove(&h);
            self.model.on_host_restart(h);
        }

        // Verify all hosts are reachable after healing.
        for (name, ip) in &self.hosts {
            wait_host_healthy(name, *ip, 60)?;
        }

        let live = self.model.live_cell_indices();
        for idx in live {
            if self.model.cells[idx].deleted
                || self.model.cells[idx].lost
                || self.model.cells[idx].shredded
                || self.model.cells[idx].maybe_deleted
                || self.model.cells[idx].is_ephemeral()
            {
                continue;
            }
            let owner = self.model.cells[idx].owner;
            if self.model.cells[idx].needs_reopen || self.model.cells[idx].contested {
                let mut last = Outcome::GaveUp;
                for attempt in 0..8 {
                    last = self.op_take_cell(Some(idx), owner, false)?;
                    if last == Outcome::Done {
                        break;
                    }
                    if attempt + 1 < 8 {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                if last != Outcome::Done {
                    let cid = self.model.cells[idx].cell;
                    sdk::always!(
                        false,
                        "final-recovery-failed",
                        "final recovery take failed for cell {cid} after retries: {last:?}"
                    );
                    bail!("final recovery take failed for cell {cid}: {last:?}");
                }
            }
            let mut last_read = Outcome::GaveUp;
            for attempt in 0..8 {
                last_read = self.op_guest_read_verify(Some(idx))?;
                if last_read == Outcome::Done {
                    break;
                }
                if self.nemesis && self.model.cells[idx].head_durable {
                    // Under Falsim Nemesis, a host crash or disk replacement can happen outside
                    // `Op::CrashHost`, leaving the local copy missing/stale without `needs_reopen`.
                    // Re-take the cell on its owner from the bucket before retrying verification.
                    let _ = self.op_take_cell(Some(idx), owner, false)?;
                }
                if attempt + 1 < 8 {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            if last_read != Outcome::Done {
                let cid = self.model.cells[idx].cell;
                sdk::always!(
                    false,
                    "final-recovery-failed",
                    "final recovery read failed for cell {cid} after retries: {last_read:?}"
                );
                bail!("final recovery read failed for cell {cid}: {last_read:?}");
            }
        }

        eprintln!("{}", self.report.format_diagnostics("falsim-model"));
        Ok(())
    }
}

fn setup_hosts() -> Result<Vec<(String, Ipv4Addr)>> {
    use std::os::unix::fs::FileTypeExt;
    ensure!(
        std::fs::metadata("/dev/falsim")?.file_type().is_char_device(),
        "missing Falsim device"
    );
    ensure!(std::fs::metadata("/dev/falsim-cov")?.len() > 0, "empty coverage region");
    let hosts = parse_hosts()?;
    for (name, ip) in &hosts {
        wait_host_healthy(name, *ip, 120)?;
    }
    Ok(hosts)
}

fn run_wal_follows_workload() -> Result<()> {
    let hosts = setup_hosts()?;
    let mut exec = VmExecutor::new(hosts, true, false);

    // Seed with the canonical WalFollows prefix from SeedProfile::WalFollows (seeds 1..=3).
    // Truncating each seed to the exact 16-op WalFollows protocol prefix keeps the JSON payload
    // compact while still allowing Falsim's structured mutator to permute and shrink steps.
    let seeds: Vec<Vec<Op>> = (1..=3)
        .map(|seed| {
            let sched: Schedule = SeedProfile::WalFollows.generate(seed);
            sched.ops.into_iter().take(16).collect()
        })
        .collect();

    let ops = explore_ops(&seeds)?;
    for op in ops {
        exec.execute_op(op)?;
    }
    exec.heal_and_verify_all()
}

fn run_fencing_probe_ordering_workload() -> Result<()> {
    let hosts = setup_hosts()?;
    let mut exec = VmExecutor::new(hosts, false, false);

    // Deterministic setup before the operation checkpoint: create one persistent cell on host-a
    // and upload two initial durable extents so both hosts can race head publish vs takeover.
    ensure!(
        exec.execute_op(Op::CreateCell {
            host: 1,
            tenant: 0,
            kind: SimCellKind::Disk,
            fsync: SimFsync::Ordered,
            ephemeral: false,
            large_cap: false,
            short_upload_interval: true,
        })? == Outcome::Done,
        "setup CreateCell failed"
    );
    ensure!(exec.execute_op(Op::GuestOpen { cell_idx: 0 })? == Outcome::Done, "setup Open failed");
    ensure!(
        matches!(
            exec.execute_op(Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Uploaded,
                size: WriteSize::Block4K,
                burst_len: 2,
                salt: 7,
            })?,
            Outcome::Committed { uploaded: true, .. }
        ),
        "setup initial uploaded write failed"
    );

    let seeds = vec![
        vec![
            Op::RivalTake { cell_idx: 0, rival_host: 2 },
            Op::GuestReadVerify { cell_idx: 0 },
            Op::RivalTake { cell_idx: 0, rival_host: 1 },
            Op::GuestReadVerify { cell_idx: 0 },
        ],
        vec![
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 2,
                salt: 19,
            },
            Op::RivalTake { cell_idx: 0, rival_host: 2 },
            Op::GuestReadVerify { cell_idx: 0 },
            Op::StaleManagerAsk {
                cell_idx: 0,
                host: 1,
                ask: StaleAsk::TakeBackOldToken,
                pause: false,
            },
        ],
        vec![
            Op::RivalTake { cell_idx: 0, rival_host: 2 },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Uploaded,
                size: WriteSize::Block4K,
                burst_len: 1,
                salt: 33,
            },
            Op::RivalTake { cell_idx: 0, rival_host: 1 },
            Op::GuestReadVerify { cell_idx: 0 },
        ],
    ];

    let ops = explore_ops(&seeds)?;
    for op in ops {
        exec.execute_op(op)?;
    }
    exec.heal_and_verify_all()
}

fn run_corpus_ops_workload() -> Result<()> {
    let hosts = setup_hosts()?;
    let mut exec = VmExecutor::new(hosts, false, true);

    // Seed from decoded `cladefs_model::corpus` tapes plus `SeedProfile::{Plain, Zombies}`.
    let mut seeds: Vec<Vec<Op>> = Vec::new();
    for raw in corpus::all_seeds().into_iter().take(2) {
        let sched = tape::decode_schedule(&raw);
        let ops: Vec<Op> = sched.ops.into_iter().take(18).collect();
        if !ops.is_empty() {
            seeds.push(ops);
        }
    }
    for profile in [SeedProfile::Plain, SeedProfile::Zombies] {
        let sched = profile.generate(1);
        let ops: Vec<Op> = sched.ops.into_iter().take(18).collect();
        if !ops.is_empty() {
            seeds.push(ops);
        }
    }

    let ops = explore_ops(&seeds)?;
    for op in ops {
        exec.execute_op(op)?;
    }
    exec.heal_and_verify_all()
}

// ---------------------------------------------------------------------------
// Native Falsim tests
// ---------------------------------------------------------------------------

#[falsim_test::test(
    ModelCluster::new("wal_follows_intact")
        .default_branches(8)
        .virtual_ms(25_000)
        .check_coverage(|cov| check_daemon_probes(cov, &["wal_recover"]))
        .suite()
)]
fn wal_follows_intact() -> Result<()> {
    run_wal_follows_workload()
}

#[falsim_test::test(
    ModelCluster::new("wal_follows_mutant_needs_rule")
        .default_branches(8)
        .virtual_ms(25_000)
        .host_env(&["CLADEFS_FALSIM_DISABLE_RULE=wal_follows"])
        .suite()
)]
#[ignore = "paired mutant proof: expects lost-durable-extent failure with wal_follows disabled"]
fn wal_follows_mutant_needs_rule() -> Result<()> {
    run_wal_follows_workload()
}

#[falsim_test::test(
    ModelCluster::new("fencing_probe_ordering")
        .default_branches(16)
        .virtual_ms(25_000)
        .check_coverage(|cov| check_daemon_probes(cov, &["bucket_head_fenced", "upload_fail_fenced"]))
        .suite()
)]
fn fencing_probe_ordering() -> Result<()> {
    run_fencing_probe_ordering_workload()
}

#[falsim_test::test(
    ModelCluster::new("model_corpus_ops")
        .default_branches(12)
        .virtual_ms(25_000)
        .nemesis()
        .suite()
)]
fn model_corpus_ops() -> Result<()> {
    run_corpus_ops_workload()
}
