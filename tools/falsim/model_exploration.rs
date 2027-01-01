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

mod model_wal_trace;

use anyhow::{Context, Result, anyhow, bail, ensure};
use cladefs_model::config::BucketFaultLevel;
use cladefs_model::coverage_guards::{SimCellKind, SimCommit, SimFsync};
use cladefs_model::model::{
    BlockSpec, Crash, Ending, PinnedReader, Publicness, VersionSnapshot, is_loss_error,
};
use cladefs_model::observer::{
    ActiveFaults, CoverageReport, Outcome, REQUIRED_MILESTONES, StepObservation, WalPhase,
};
use cladefs_model::ops::{
    Beside, DiskGovAction, During, HandoverAction, NetFaultKind, PEERS_BY_NAME, PressureAction,
    StaleAsk, WriteSize,
};
use cladefs_model::{CellModel, ClusterModel, Op, Schedule, SeedProfile, corpus, tape};
use extent_device::ExtentId;
use falsim_test::{ClusterSpecFile, Coverage, DiskFaults, Explore, Suite, sdk, sim};
use model_wal_trace::{
    PeerWalTraceCollector, PreserveOnTakeVerdict, RawPeerWalEventKind, RawWalId,
    TRACE_COLLECTOR_ADDR, check_preserve_on_take_trace, normalize_cell_trace,
    record_trace_coverage, summarize_trace_coverage, validate_intact_trace,
};
use serde_json::{Value, json};
use spec_models::trace::TraceCoverage;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

const GUEST_PATH: &str = "PATH=/app/bin:/bin:/falsim/tools:/falsim/tools/bin";
const CHAOS_AGENT_PORT: u16 = 9100;
const AGENT_PORT: u16 = 9101;
const DEFAULT_CELL_CAPACITY: u64 = 8 * 1024 * 1024;
const LARGE_CELL_CAPACITY: u64 = 16 * 1024 * 1024;
const MAX_CELLS: usize = 6;
const MAX_READERS: usize = 8;
const DISK_MARK: &str = "/data/.model-disk";
/// How often, and how far apart, anything is tried once every fault is healed.
const HEAL_ATTEMPTS: usize = 150;
const HEAL_AGAIN_AFTER: Duration = Duration::from_millis(100);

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

fn record_falsim_hit(id: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open("/dev/falsim") {
        // Best-effort single-syscall telemetry write to Falsim's mark channel inside the guest VM.
        let line = format!("falsim-sdk 1 sometimes hit {id}\n");
        let _ = f.write_all(line.as_bytes());
    }
}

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
    host_count: usize,
    virtual_ms: u64,
    default_branches: usize,
    buggify: bool,
    nemesis: bool,
    allow_virtual_timeouts: bool,
    s3_faults: bool,
    peer_wal_trace: bool,
    jbod: bool,
    storage_14: bool,
    /// Host 3 in host 1's zone, as the corpus's Peer WAL schedules have it: host 2 alone can keep
    /// the Peer WAL of either.
    alternating_zones: bool,
    host_env: Vec<&'static str>,
    trigger_probes: Vec<&'static str>,
    coverage_check: fn(&Coverage) -> Result<()>,
}

impl ModelCluster {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            host_count: 2,
            virtual_ms: 25_000,
            default_branches: 16,
            buggify: true,
            nemesis: false,
            allow_virtual_timeouts: false,
            s3_faults: false,
            peer_wal_trace: false,
            jbod: false,
            storage_14: false,
            alternating_zones: false,
            host_env: Vec::new(),
            trigger_probes: FENCING_TRIGGER_PROBES.to_vec(),
            coverage_check: |cov| check_daemon_probes(cov, &[]),
        }
    }

    fn no_buggify(mut self) -> Self {
        self.buggify = false;
        self
    }

    fn hosts(mut self, count: usize) -> Self {
        self.host_count = count.clamp(2, 3);
        self
    }

    fn peer_wal_trace(mut self) -> Self {
        self.peer_wal_trace = true;
        self
    }

    fn jbod(mut self) -> Self {
        self.jbod = true;
        self
    }

    fn alternating_zones(mut self) -> Self {
        self.alternating_zones = true;
        self
    }

    fn storage_14(mut self) -> Self {
        self.storage_14 = true;
        self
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
        let mut bucket_env =
            vec![GUEST_PATH.to_owned(), s3_faults.to_owned(), "S3_NO_SYNC=1".to_owned()];
        if self.storage_14 {
            bucket_env.push("BUCKET_STORAGE=14".to_owned());
        }
        let bucket = json!({
            "name": "bucket",
            "ip": "10.0.0.1",
            "role": "service",
            "root": root,
            "command": ["/bin/sh", "/app/guest/bucket.sh"],
            "env": bucket_env,
            "mem_mib": 128,
            "disk_mib": 192,
            "disk_mount": "/data",
        });

        let all_hosts = [
            ("host-a", "10.0.0.2", "az-a", 1usize),
            ("host-b", "10.0.0.3", "az-b", 2usize),
            ("host-c", "10.0.0.4", if self.alternating_zones { "az-a" } else { "az-c" }, 3usize),
        ];
        let hosts = &all_hosts[..self.host_count];
        let peers_csv =
            hosts.iter().map(|(_, ip, _, _)| format!("{ip}:7000")).collect::<Vec<_>>().join(",");
        let model_hosts_csv = hosts
            .iter()
            .map(|(name, ip, _, _)| format!("{name}={ip}"))
            .collect::<Vec<_>>()
            .join(",");

        let mut nodes = vec![bucket];
        for &(name, ip, zone, host_id) in hosts {
            let mut vars = vec![
                GUEST_PATH.to_owned(),
                format!("NODE_NAME={name}"),
                "CLADEFSD_TOKEN=1".to_owned(),
                format!("CLADEFSD_PEER_ADDRESS={ip}:7000"),
                format!("CLADEFSD_PEERS={peers_csv}"),
                "CLADEFSD_PEER_TLS=/app/peer-tls".to_owned(),
                format!("CLADEFSD_ZONE={zone}"),
                format!("CLADEFS_FALSIM_HOST_ID={host_id}"),
                "CLADEFSD_DISK_HEADROOM=5%".to_owned(),
            ];
            if self.peer_wal_trace {
                vars.push(format!("CLADEFS_PEER_WAL_TRACE_ADDR={TRACE_COLLECTOR_ADDR}"));
            }
            if self.jbod {
                vars.push("CLADEFSD_USE_TOML=1".to_owned());
                vars.push("CLADEFSD_JBOD_CAP_MIB=48".to_owned());
            }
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

        let mut driver_env = vec![
            GUEST_PATH.to_owned(),
            format!("MODEL_HOSTS={model_hosts_csv}"),
            format!("MODEL_BUGGIFY={}", u8::from(self.buggify)),
            "CLADEFS_FALSIM_NO_SANCOV=1".to_owned(),
            "AWS_ACCESS_KEY_ID=cladefstest".to_owned(),
            "AWS_SECRET_ACCESS_KEY=cladefstestsecret".to_owned(),
            "AWS_REGION=us-east-1".to_owned(),
            "AWS_DEFAULT_REGION=us-east-1".to_owned(),
            "AWS_ENDPOINT=http://10.0.0.1:9000".to_owned(),
            "AWS_ALLOW_HTTP=true".to_owned(),
            "SSL_CERT_FILE=/app/peer-tls/ca.crt".to_owned(),
            "CLADEFS_MASTER_KEY=0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20"
                .to_owned(),
        ];
        if self.peer_wal_trace {
            driver_env.push(format!("CLADEFS_PEER_WAL_TRACE_ADDR={TRACE_COLLECTOR_ADDR}"));
        }
        if self.jbod {
            driver_env.push("MODEL_JBOD=1".to_owned());
        }
        if self.alternating_zones {
            driver_env.push("MODEL_ALTERNATING_ZONES=1".to_owned());
        }
        nodes.push(json!({
            "name": "driver",
            "ip": "10.0.0.10",
            "root": root,
            "mem_mib": 192,
            "env": driver_env,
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
        if self.buggify {
            search = search.buggify();
        }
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
                    let text = serde_json::to_string(op)?;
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
            Ok(serde_json::from_str(&text)?)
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

/// A request that failed before any of it was sent: the daemon never heard of it.
#[derive(Debug)]
struct NotSent;

impl std::fmt::Display for NotSent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("never sent")
    }
}

impl std::error::Error for NotSent {}

fn agent_call(ip: Ipv4Addr, req: &Value, timeout: Duration) -> Result<Value> {
    let mut line = serde_json::to_vec(req)?;
    line.push(b'\n');
    let not_sent = |err: std::io::Error| {
        anyhow::Error::new(NotSent).context(format!("reaching {ip}:{AGENT_PORT}: {err}"))
    };
    let mut stream =
        TcpStream::connect_timeout(&(ip, AGENT_PORT).into(), timeout).map_err(not_sent)?;
    stream.set_read_timeout(Some(timeout)).map_err(not_sent)?;
    stream.set_write_timeout(Some(timeout)).map_err(not_sent)?;
    // Failed at its first write, none of it went. Later, some may have, and the agent has it.
    let sent = match stream.write(&line) {
        Ok(0) => return Err(not_sent(std::io::ErrorKind::WriteZero.into())),
        Ok(sent) => sent,
        Err(err) => return Err(not_sent(err)),
    };
    stream.write_all(line.get(sent..).unwrap_or_default())?;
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

enum ExecResult {
    Completed(Option<i32>, String),
    /// TCP connection failed before sending the `EXEC` command; the remote command never started.
    NotSent(anyhow::Error),
    /// Command was sent (or write failed mid-stream), so the remote side may have started/finished.
    Ambiguous(anyhow::Error),
}

fn chaos_agent_exec_checked(ip: Ipv4Addr, timeout_ms: u64, shell_cmd: &str) -> ExecResult {
    let sock_timeout = Duration::from_millis(timeout_ms.saturating_add(2_000));
    let mut stream = match TcpStream::connect_timeout(&(ip, CHAOS_AGENT_PORT).into(), sock_timeout)
    {
        Ok(s) => s,
        Err(err) => {
            return ExecResult::NotSent(
                anyhow!(err).context(format!("connecting to {ip}:{CHAOS_AGENT_PORT}")),
            );
        }
    };
    if let Err(err) = stream.set_read_timeout(Some(sock_timeout)) {
        return ExecResult::NotSent(anyhow!(err));
    }
    if let Err(err) = stream.set_write_timeout(Some(sock_timeout)) {
        return ExecResult::NotSent(anyhow!(err));
    }
    if let Err(err) = writeln!(stream, "EXEC {timeout_ms} {shell_cmd}") {
        return ExecResult::Ambiguous(anyhow!(err));
    }
    if let Err(err) = stream.flush() {
        return ExecResult::Ambiguous(anyhow!(err));
    }
    let mut reader = BufReader::new(stream);
    let mut header = String::new();
    match reader.read_line(&mut header) {
        Ok(0) => return ExecResult::Ambiguous(anyhow!("empty chaos-agent EXEC header from {ip}")),
        Ok(_) => {}
        Err(err) => return ExecResult::Ambiguous(anyhow!(err)),
    }
    const MAX_CHAOS_AGENT_REPLY_BYTES: usize = 32 * 1024;
    let parts: Vec<&str> = header.split_whitespace().collect();
    let (rc, len): (Option<i32>, usize) = match parts.as_slice() {
        ["RC", rc_s, len_s] => match (rc_s.parse(), len_s.parse()) {
            (Ok(r), Ok(l)) => (Some(r), l),
            _ => {
                return ExecResult::Ambiguous(anyhow!(
                    "malformed chaos-agent RC header from {ip}: {header:?}"
                ));
            }
        },
        ["TIMEOUT", len_s] => match len_s.parse() {
            Ok(l) => (None, l),
            Err(err) => return ExecResult::Ambiguous(anyhow!(err)),
        },
        _ => {
            return ExecResult::Ambiguous(anyhow!(
                "unexpected chaos-agent header from {ip}: {header:?}"
            ));
        }
    };
    if len > MAX_CHAOS_AGENT_REPLY_BYTES {
        return ExecResult::Ambiguous(anyhow!(
            "chaos-agent EXEC reply from {ip} exceeded {MAX_CHAOS_AGENT_REPLY_BYTES} bytes ({len})"
        ));
    }
    let mut body = vec![0u8; len];
    if len > 0
        && let Err(err) = reader.read_exact(&mut body)
    {
        return ExecResult::Ambiguous(anyhow!(err));
    }
    ExecResult::Completed(rc, String::from_utf8_lossy(&body).into_owned())
}

fn chaos_agent_exec(
    ip: Ipv4Addr,
    timeout_ms: u64,
    shell_cmd: &str,
) -> Result<(Option<i32>, String)> {
    match chaos_agent_exec_checked(ip, timeout_ms, shell_cmd) {
        ExecResult::Completed(rc, out) => Ok((rc, out)),
        ExecResult::NotSent(err) | ExecResult::Ambiguous(err) => Err(err),
    }
}

/// Polls the per-PID exit record written by `host_explore.sh` strictly after `wait` and after any
/// requested `/tmp/pod-wipe-on-restart` cleanup completes. Returns `Some((rc, wiped))`.
fn wait_drain_exit_record(ip: Ipv4Addr, pid: u64, timeout: Duration) -> Option<(i32, bool)> {
    let deadline = Instant::now() + timeout;
    let cmd = format!("cat /tmp/cladefsd-exit.{pid} 2>/dev/null");
    while Instant::now() < deadline {
        if let Ok((Some(0), out)) = chaos_agent_exec(ip, 1500, &cmd) {
            let mut parts = out.split_whitespace();
            if let (Some(rc_s), Some(wiped_s)) = (parts.next(), parts.next())
                && let (Ok(rc), Ok(wiped)) = (rc_s.parse::<i32>(), wiped_s.parse::<u8>())
            {
                return Some((rc, wiped != 0));
            }
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    None
}

fn driver_run_bin(bin: &str, args: &[&str], extra_env: &[(&str, &str)]) -> Result<(i32, String)> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .env("CLADEFS_FALSIM_NO_SANCOV", "1")
        .env("AWS_ACCESS_KEY_ID", "cladefstest")
        .env("AWS_SECRET_ACCESS_KEY", "cladefstestsecret")
        .env("AWS_REGION", "us-east-1")
        .env("AWS_DEFAULT_REGION", "us-east-1")
        .env("AWS_ENDPOINT", "http://10.0.0.1:9000")
        .env("AWS_ALLOW_HTTP", "true")
        .env("SSL_CERT_FILE", "/app/peer-tls/ca.crt")
        .env(
            "CLADEFS_MASTER_KEY",
            "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20",
        );
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    let output = cmd.output().with_context(|| format!("running {bin} {args:?}"))?;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.stderr.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&String::from_utf8_lossy(&output.stderr));
    }
    Ok((output.status.code().unwrap_or(128), text))
}

fn fetch_incarnation(ip: Ipv4Addr) -> Option<u64> {
    // Unanswered as the host starts: its caller says whether to ask again.
    let resp = agent_call(ip, &json!({ "op": "GetIncarnation" }), Duration::from_secs(2)).ok()?;
    resp.get("incarnation").and_then(Value::as_u64).filter(|&incarnation| incarnation != 0)
}

fn fetch_host_boot_id(ip: Ipv4Addr) -> Option<u64> {
    let (Some(0), out) = chaos_agent_exec(
        ip,
        3000,
        "CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl stats --leave-out vms --json",
    )
    .ok()?
    else {
        return None;
    };
    let val: Value = serde_json::from_str(out.trim()).ok()?;
    let raw = val.pointer("/cladefsd/boot_id").and_then(Value::as_str)?;
    base32_id::parse(raw)
}

fn cell_b32(tenant: u64, cell: u64) -> String {
    format!("{}/{}", base32_id::Short(tenant), base32_id::Short(cell))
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

fn is_ok(resp: &Value) -> bool {
    resp.get("ok").and_then(Value::as_bool) == Some(true)
}

fn errno_of(resp: &Value) -> &str {
    resp.get("errno").and_then(Value::as_str).unwrap_or("")
}

fn code_of(resp: &Value) -> &str {
    resp.get("code").and_then(Value::as_str).unwrap_or("")
}

/// Whether the agent answered but the daemon did not: its RPC timed out, or its transport broke.
/// The call may have landed, or may yet, so the model must not take it for a refusal.
fn is_unanswered(resp: &Value) -> bool {
    // A reply that lists what each item came to says for itself what is unsure.
    if is_ok(resp) || ["told", "asked", "results"].iter().any(|key| resp.get(*key).is_some()) {
        return false;
    }
    match code_of(resp) {
        "" => matches!(errno_of(resp), "" | "ETIMEDOUT"),
        code => matches!(code, "DeadlineExceeded" | "Unavailable" | "Cancelled" | "Unknown"),
    }
}

/// No host has the cell, by the daemon's own word.
fn is_not_found(resp: &Value) -> bool {
    !is_ok(resp) && (code_of(resp) == "NotFound" || errno_of(resp) == "ENOENT")
}

fn is_eperm(resp: &Value) -> bool {
    !is_ok(resp) && (code_of(resp) == "PermissionDenied" || errno_of(resp) == "EPERM")
}

/// Checks whether a host reply represents protocol-level fencing:
/// `bucket_cell::Error::Fenced` maps to `EROFS` on active writers, while
/// `bucket_cell::Error::{Stale, Diverged}` map to `ESTALE` (see `cladefs_core::bucket::bucket_error_errno`).
/// Explicitly rejects unrelated `FailedPrecondition` errnos such as `EBUSY` and `ENOTSUP`.
fn is_fenced_reply(resp: &Value) -> bool {
    if resp.get("ok").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    if let Some(errno) = resp.get("errno").and_then(Value::as_str) {
        if matches!(errno, "ESTALE" | "EROFS") {
            return true;
        }
        if !errno.is_empty() && errno != "UNKNOWN" {
            // Concrete non-fencing errno (e.g. EBUSY, ENOTSUP, EPERM, ENOENT).
            return false;
        }
    }
    if resp.get("stale_fenced").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    resp.get("error").and_then(Value::as_str).is_some_and(|e| {
        let lower = e.to_ascii_lowercase();
        lower.contains("estale")
            || lower.contains("erofs")
            || lower.contains("fenced")
            || lower.contains("stale token")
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

#[derive(Clone, Debug)]
struct WalTakeoverExpectation {
    trace_mark: usize,
    taker_host: u8,
    unforced: bool,
}

#[derive(Clone, Debug)]
struct LiveVersionReader {
    reader_id: u64,
    meta: PinnedReader,
}

#[derive(Clone, Debug)]
struct PendingHandover {
    cell_id: u64,
    tenant: u64,
    src: u8,
    dst: u8,
    peer: String,
    secret_hex: String,
    source_token: u64,
    target_token: u64,
    source_inc: u64,
    target_inc: u64,
    committed: u64,
    writer_epoch: u64,
    digests_hex: Vec<String>,
    offers: Vec<Value>,
    is_eph: bool,
    /// How often each host had crashed when its part of the plan began.
    src_mark: HostCrashes,
    dst_mark: HostCrashes,
    taken: TakenBeside,
    /// An abort said that the cell stays on its source: no `receive` may land after that.
    said_stayed: bool,
    /// An answer said that the cell moved.
    said_moved: bool,
    /// The cell opened on `dst`, which only a landed move allows.
    opened_on_target: bool,
}

/// Fails unless what `plan`'s callers were told of its cell agrees.
fn ensure_told(agreed: bool, plan: &PendingHandover, what: &str) -> Result<()> {
    sdk::always!(
        agreed,
        "hand-over-answers-disagree",
        "cell {} from host {} to {} is {what}: {plan:?}",
        plan.cell_id,
        plan.src,
        plan.dst
    );
    ensure!(agreed, "cell {} from host {} to {} is {what}", plan.cell_id, plan.src, plan.dst);
    Ok(())
}

/// Crashes of one host that the executor knows of.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct HostCrashes {
    disk_losses: u32,
    boots: u32,
}

/// What came of a take on the target beside its hand-over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TakenBeside {
    No,
    /// Unanswered: it may have landed.
    Unsure,
    Landed,
}

impl PendingHandover {
    /// Keeps what `start` answered, for the target to check the copy against.
    fn note_offer(&mut self, started: &Value) -> Result<()> {
        self.digests_hex = started
            .get("digests_hex")
            .and_then(Value::as_array)
            .context("ModelHandover(start) missing digests_hex")?
            .iter()
            .map(|d| d.as_str().map(str::to_owned).context("digest is no string"))
            .collect::<Result<_>>()?;
        self.offers = started
            .get("offers")
            .and_then(Value::as_array)
            .cloned()
            .context("ModelHandover(start) missing offers")?;
        Ok(())
    }

    fn base_req(&self, phase: &str) -> Value {
        json!({
            "op": "ModelHandover",
            "phase": phase,
            "secret_hex": self.secret_hex,
            "tenant": self.tenant,
            "cell": self.cell_id,
            "peer": self.peer,
            "source_token": self.source_token,
            "target_token": self.target_token,
            "committed": self.committed,
            "writer_epoch": self.writer_epoch,
            "source_incarnation": self.source_inc,
            "target_incarnation": self.target_inc,
            "digests_hex": self.digests_hex,
            "offers": self.offers,
        })
    }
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
    buggify: bool,
    disk_faults: bool,
    nvme_latency: bool,
    jbod: bool,
    alternating_zones: bool,
    verify_gc_quiet: bool,
    evacuate_on_heal: bool,
    governor_dirty_hosts: BTreeSet<u8>,
    disk_gov_dirty_hosts: BTreeSet<u8>,
    model: ClusterModel<u64>,
    report: CoverageReport,
    open_guests: BTreeMap<u64, u8>,
    live_readers: Vec<LiveVersionReader>,
    pending_handovers: BTreeMap<u64, PendingHandover>,
    last_plan: Option<PendingHandover>,
    late_plan_flip: bool,
    host_crashes: BTreeMap<u8, HostCrashes>,
    /// The daemon's last refusal to take or open a cell, for checks that turn on its reason.
    last_refusal: Option<Value>,
    /// The last take got as far as a `CreateCell` that may have reached the bucket.
    take_begun: bool,
    /// The first `StatCell` once a daemon restarted must answer.
    stat_at_once: bool,
    /// Cells told deleted from under a hand-over: none may have a live head.
    told_deleted: BTreeSet<u64>,
    /// Hosts whose disks have [`DISK_MARK`], for all the executor knows.
    marked: BTreeSet<u8>,
    /// Final verification has begun: what it does itself says nothing of what the steps reach.
    healed: bool,
    plan_seq: u64,
    wal_follows_witness: Option<WalFollowsWitness>,
    trace_collector: Option<PeerWalTraceCollector>,
    trace_start_idx: usize,
    initial_boots: Vec<(u8, u64)>,
    host_boots: BTreeMap<u8, u64>,
    host_incarnations: BTreeMap<u8, u64>,
    lost_incarnations: BTreeSet<u64>,
    decommissioned_incarnations: BTreeSet<u64>,
    lost_wal_incarnations: BTreeSet<RawWalId>,
    wal_takeover_expectations: BTreeMap<u64, WalTakeoverExpectation>,
    check_preserve_on_take: bool,
    trace_coverage: TraceCoverage,
    wal_attach_cells: BTreeMap<u64, (u8, RawWalId)>,
}

impl VmExecutor {
    fn new(hosts: Vec<(String, Ipv4Addr)>, track_wal_follows: bool, nemesis: bool) -> Self {
        let host_count = u8::try_from(hosts.len()).expect("host count fits u8");
        let buggify = env::var("MODEL_BUGGIFY").ok().as_deref() != Some("0");
        let jbod = env::var("MODEL_JBOD").ok().as_deref() == Some("1");
        let alternating_zones = env::var("MODEL_ALTERNATING_ZONES").ok().as_deref() == Some("1");
        let mut host_boots = BTreeMap::new();
        let mut host_incarnations = BTreeMap::new();
        for (i, (_, ip)) in hosts.iter().enumerate() {
            let h = (i + 1) as u8;
            if let Some(boot_id) = fetch_host_boot_id(*ip) {
                host_boots.insert(h, boot_id);
            }
            if let Ok(resp) =
                agent_call(*ip, &json!({ "op": "GetIncarnation" }), Duration::from_secs(2))
                && let Some(inc) = resp.get("incarnation").and_then(Value::as_u64)
                && inc != 0
            {
                host_incarnations.insert(h, inc);
            }
        }
        Self {
            hosts,
            down_hosts: BTreeSet::new(),
            bucket_fault: BucketFaultLevel::Healthy,
            net_partitioned: false,
            nemesis,
            buggify,
            disk_faults: false,
            nvme_latency: false,
            jbod,
            alternating_zones,
            verify_gc_quiet: false,
            evacuate_on_heal: false,
            governor_dirty_hosts: BTreeSet::new(),
            disk_gov_dirty_hosts: BTreeSet::new(),
            model: ClusterModel::new(host_count),
            report: CoverageReport::default(),
            open_guests: BTreeMap::new(),
            live_readers: Vec::new(),
            pending_handovers: BTreeMap::new(),
            last_plan: None,
            late_plan_flip: false,
            host_crashes: BTreeMap::new(),
            last_refusal: None,
            take_begun: false,
            stat_at_once: false,
            told_deleted: BTreeSet::new(),
            marked: BTreeSet::new(),
            healed: false,
            plan_seq: 1,
            wal_follows_witness: track_wal_follows.then(WalFollowsWitness::default),
            trace_collector: None,
            trace_start_idx: 0,
            initial_boots: Vec::new(),
            host_boots,
            host_incarnations,
            lost_incarnations: BTreeSet::new(),
            decommissioned_incarnations: BTreeSet::new(),
            lost_wal_incarnations: BTreeSet::new(),
            wal_takeover_expectations: BTreeMap::new(),
            check_preserve_on_take: false,
            trace_coverage: TraceCoverage::default(),
            wal_attach_cells: BTreeMap::new(),
        }
    }

    fn with_verify_gc_quiet(mut self, enabled: bool) -> Self {
        self.verify_gc_quiet = enabled;
        self
    }

    fn with_evacuate_on_heal(mut self, enabled: bool) -> Self {
        self.evacuate_on_heal = enabled;
        self
    }

    fn with_trace_collector(
        mut self,
        collector: PeerWalTraceCollector,
        check_preserve_on_take: bool,
    ) -> Self {
        let host_count = self.host_count();
        self.initial_boots.clear();
        for h in 1..=host_count {
            let (_, ip) = self.host_info(h);
            if let Some(boot_id) = fetch_host_boot_id(ip) {
                self.host_boots.insert(h, boot_id);
                self.initial_boots.push((h, boot_id));
            }
            if let Ok(resp) =
                agent_call(ip, &json!({ "op": "GetIncarnation" }), Duration::from_secs(2))
                && let Some(inc) = resp.get("incarnation").and_then(Value::as_u64)
                && inc != 0
            {
                self.host_incarnations.insert(h, inc);
            }
        }
        self.trace_start_idx = collector.mark();
        self.trace_collector = Some(collector);
        self.check_preserve_on_take = check_preserve_on_take;
        self
    }

    /// Leaves a file on `host`'s disk, which is there for as long as that disk is.
    fn mark_disk(&self, host: u8) -> Result<()> {
        let (_, ip) = self.host_info(host);
        let mark = format!("touch {DISK_MARK} && sync {DISK_MARK} /data");
        for _ in 0..HEAL_ATTEMPTS {
            // Cut off or restarting under nemesis: asked again.
            if matches!(chaos_agent_exec(ip, 4000, &mark), Ok((Some(0), _))) {
                return Ok(());
            }
            std::thread::sleep(HEAL_AGAIN_AFTER);
        }
        bail!("host {host}'s disk can't be marked");
    }

    /// Learns each host's boot and marks its disk, before the first operation.
    fn mark_disks(&mut self) -> Result<()> {
        (1..=self.host_count()).try_for_each(|host| self.refresh_host_identities(host))
    }

    /// Whether `host`'s disk is the one that was marked; `None` if it does not say.
    fn disk_kept(&self, host: u8) -> Option<bool> {
        let (_, ip) = self.host_info(host);
        let look = format!("if [ -e {DISK_MARK} ]; then echo kept; else echo lost; fi");
        match chaos_agent_exec(ip, 2000, &look) {
            Ok((Some(0), said)) if said.trim() == "kept" => Some(true),
            Ok((Some(0), said)) if said.trim() == "lost" => Some(false),
            // Cut off or restarting under nemesis: no evidence of either.
            Ok(_) | Err(_) => None,
        }
    }

    /// Tells the model of a crash of `host` that nemesis made, if its disk or its daemon's boot says
    /// so. Whether both said: a host that can't be asked is taken for neither crashed nor up.
    fn reconcile_host(&mut self, host: u8) -> Result<bool> {
        let (_, ip) = self.host_info(host);
        let known = self.host_boots.get(&host).copied();
        let known = known.with_context(|| format!("host {host}'s boot was never told"))?;
        let (Some(boot), Some(kept)) = (fetch_host_boot_id(ip), self.disk_kept(host)) else {
            return Ok(false);
        };
        let crash = match (kept, boot == known) {
            (false, _) => Crash::DiskLost,
            (true, false) => Crash::PowerLost,
            (true, true) => return Ok(true),
        };
        record_falsim_hit(&format!("model_unseen_crash.{crash:?}"));
        self.note_unseen_crash(host, crash);
        self.refresh_host_identities(host)?;
        Ok(true)
    }

    fn note_unseen_crash(&mut self, host: u8, crash: Crash) {
        let incarnation = self.host_incarnations.get(&host).copied().unwrap_or(0);
        if incarnation != 0 {
            self.lost_incarnations.insert(incarnation);
        }
        self.open_guests.retain(|_, owner| *owner != host);
        self.live_readers.retain(|reader| reader.meta.host != host);
        self.note_host_crash(host, crash, incarnation);
        self.model.on_host_restart(host);
    }

    /// Before an operation: what nemesis crashed since the last one, so that what this one is
    /// answered counts for the boots and disks that answer. False if a host that should be up can't
    /// be asked, and so the operation not either.
    fn reconcile_hosts(&mut self) -> Result<bool> {
        for host in 1..=self.host_count() {
            if self.is_host_down(host) {
                continue;
            }
            let mut told = false;
            for _ in 0..10 {
                told = self.reconcile_host(host)?;
                if told {
                    break;
                }
                std::thread::sleep(HEAL_AGAIN_AFTER);
            }
            if !told {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn refresh_host_identities(&mut self, host: u8) -> Result<()> {
        // Before its new boot and incarnation are learned: what is lost is the last ones.
        if self.nemesis {
            // Marked before, and kept by what it is known to have gone through since.
            if self.marked.contains(&host) {
                let mut kept = None;
                for _ in 0..HEAL_ATTEMPTS {
                    kept = self.disk_kept(host);
                    if kept.is_some() {
                        break;
                    }
                    std::thread::sleep(HEAL_AGAIN_AFTER);
                }
                if !kept.with_context(|| format!("host {host}'s disk can't be read"))? {
                    record_falsim_hit("model_unseen_crash.DiskLost");
                    self.note_unseen_crash(host, Crash::DiskLost);
                }
            }
        }
        let (_, ip) = self.host_info(host);
        let mut boot = fetch_host_boot_id(ip);
        if self.nemesis {
            // Known for sure, or the next look would take this boot for a crash since.
            for _ in 0..HEAL_ATTEMPTS {
                if boot.is_some() {
                    break;
                }
                std::thread::sleep(HEAL_AGAIN_AFTER);
                boot = fetch_host_boot_id(ip);
            }
            ensure!(boot.is_some(), "host {host} does not tell its boot");
        }
        if let Some(boot_id) = boot {
            let prev = self.host_boots.insert(host, boot_id);
            if prev != Some(boot_id) {
                if let Some(old_boot) = prev {
                    self.lost_wal_incarnations.insert(RawWalId::Boot(old_boot));
                }
                if let Some(c) = self.trace_collector.as_ref() {
                    c.record_host_boot(host, boot_id);
                }
            }
        }
        let mut incarnation = fetch_incarnation(ip);
        if self.nemesis {
            // As its boot: an ephemeral cell made by one that is not known could not be given up.
            for _ in 0..HEAL_ATTEMPTS {
                if incarnation.is_some() {
                    break;
                }
                std::thread::sleep(HEAL_AGAIN_AFTER);
                incarnation = fetch_incarnation(ip);
            }
            ensure!(incarnation.is_some(), "host {host} does not tell its incarnation");
        }
        if let Some(incarnation) = incarnation {
            self.host_incarnations.insert(host, incarnation);
        }
        if self.nemesis {
            self.mark_disk(host)?;
            self.marked.insert(host);
        }
        self.send_zones(host)
    }

    fn seed_boots_snapshot(&self) -> Vec<(u8, u64)> {
        self.initial_boots.clone()
    }

    fn resolve_peer_host(&self, peer: &model_wal_trace::RawPeerSnap) -> Option<u8> {
        wal_host_from_peer_addr(&peer.addr).or_else(|| {
            self.host_boots
                .iter()
                .find_map(|(&bh, &b)| (RawWalId::Boot(b) == peer.incarnation).then_some(bh))
        })
    }

    /// Refreshes backup attachment state for every live WAL cell from a single complete trace
    /// snapshot, covering `LandAttachCas`, `LandHandoffCas`, `Take` head changes, and clears.
    fn refresh_all_peer_wal_attachments(&mut self) -> Result<()> {
        let Some(collector) = self.trace_collector.as_ref() else {
            return Ok(());
        };
        let raw = collector.snapshot_since(self.trace_start_idx, &self.seed_boots_snapshot())?;
        let mut latest_by_cell: BTreeMap<u64, Option<(u8, RawWalId)>> = BTreeMap::new();
        for ev in &raw {
            let Some((_, cell_id)) = ev.cell else {
                continue;
            };
            match &ev.kind {
                RawPeerWalEventKind::LandAttachCas { peer, .. }
                | RawPeerWalEventKind::LandHandoffCas { new_peer: peer, .. } => {
                    if let Some(backup_host) = self.resolve_peer_host(peer) {
                        latest_by_cell.insert(cell_id, Some((backup_host, peer.incarnation)));
                    }
                }
                RawPeerWalEventKind::Take { head_peer, .. } => match head_peer {
                    Some(peer) => {
                        if let Some(backup_host) = self.resolve_peer_host(peer) {
                            latest_by_cell.insert(cell_id, Some((backup_host, peer.incarnation)));
                        }
                    }
                    None => {
                        latest_by_cell.insert(cell_id, None);
                    }
                },
                RawPeerWalEventKind::FinishDetach { .. }
                | RawPeerWalEventKind::FinishFailover { .. }
                | RawPeerWalEventKind::FinishRecovery { .. } => {
                    latest_by_cell.insert(cell_id, None);
                }
                _ => {}
            }
        }
        self.wal_attach_cells.clear();
        let zones: Vec<&str> = (1..=self.host_count()).map(|host| self.zone_of(host)).collect();
        let zone = |host: u8| zones.get(usize::from(host.saturating_sub(1)));
        for c in &mut self.model.cells {
            if c.deleted || !c.is_wal() {
                continue;
            }
            match latest_by_cell.get(&c.cell).copied().flatten() {
                Some((backup_host, backup_inc)) => {
                    self.wal_attach_cells.insert(c.cell, (backup_host, backup_inc));
                    c.wal.attached_backup = Some(backup_host);
                    c.wal.attached_incarnation = match backup_inc {
                        RawWalId::Boot(b) => Some(b),
                        RawWalId::LegacyUuid(_) => None,
                    };
                    let cross_zone = zone(backup_host) != zone(c.owner);
                    c.wal.phase = WalPhase::Attached { cross_zone };
                    if cross_zone {
                        self.report.milestone("wal_attached_cross_zone");
                    }
                }
                None => {
                    c.wal.attached_backup = None;
                    c.wal.attached_incarnation = None;
                }
            }
        }
        Ok(())
    }

    fn record_peer_wal_attachment(&mut self, _tenant: u64, _cell_id: u64) {
        // Best-effort refresh during normal commits; `op_declare_wal_lost` requires a clean error-free
        // refresh via `refresh_all_peer_wal_attachments()?`.
        let _ = self.refresh_all_peer_wal_attachments();
    }

    fn verify_preserve_on_take_for_cell(&mut self, tenant: u64, cell_id: u64) -> Result<()> {
        let Some(collector) = self.trace_collector.as_ref() else {
            return Ok(());
        };
        let expectation = self.wal_takeover_expectations.get(&cell_id).cloned();
        let observed_new_take = if let Some(exp) = &expectation {
            let found = collector.wait_for_matching(exp.trace_mark, Duration::from_secs(3), |ev| {
                if ev.cell == Some((tenant, cell_id))
                    && ev.host == u64::from(exp.taker_host)
                    && let RawPeerWalEventKind::Take { head_epoch, head_peer, forced_lost, .. } =
                        &ev.kind
                    && *head_epoch > 1
                {
                    Some((*head_epoch, head_peer.is_some(), *forced_lost))
                } else {
                    None
                }
            });
            let Some((take_epoch, has_peer, forced_lost)) = found else {
                bail!(
                    "cell {cell_id}: expected Take(host={}, head_epoch > 1) never arrived after trace_mark={}",
                    exp.taker_host,
                    exp.trace_mark
                );
            };
            if has_peer {
                let recovered = collector.wait_for(exp.trace_mark, Duration::from_secs(5), |ev| {
                    ev.cell == Some((tenant, cell_id))
                        && ev.host == u64::from(exp.taker_host)
                        && matches!(
                            ev.kind,
                            RawPeerWalEventKind::FinishRecovery { writer_epoch, .. }
                            if writer_epoch == take_epoch
                        )
                });
                ensure!(
                    recovered,
                    "cell {cell_id}: FinishRecovery(host={}, writer_epoch={take_epoch}) never arrived after Take with head_peer=Some",
                    exp.taker_host
                );
            }
            Some((exp.unforced && !forced_lost, take_epoch))
        } else {
            None
        };

        let raw = collector.snapshot_since(self.trace_start_idx, &self.seed_boots_snapshot())?;
        let trace = normalize_cell_trace(&raw, (tenant, cell_id))?;
        if trace.is_empty() {
            ensure!(
                expectation.is_none(),
                "cell {cell_id}: empty Peer WAL trace after expected takeover"
            );
            return Ok(());
        }
        let verified_unforced_takeover = observed_new_take.is_some_and(|(unforced, _)| unforced);
        match check_preserve_on_take_trace(&trace) {
            PreserveOnTakeVerdict::IntactValid(report) => {
                if verified_unforced_takeover {
                    sdk::always!(true, "wal-preserve-on-take");
                    sdk::sometimes!(
                        report.final_state.w_writer_crash_recovered,
                        "wal-preserve-on-take-recovered"
                    );
                }
                record_trace_coverage(&mut self.trace_coverage, &report);
                if report.final_state.w_writer_crash_recovered {
                    self.report.milestone("wal_remote_recovered");
                }
                Ok(())
            }
            PreserveOnTakeVerdict::BrokenPreserveOnTake { intact_err, defect_err } => {
                sdk::always!(
                    false,
                    "wal-preserve-on-take",
                    "intact model rejected missing head_peer ({intact_err}); mutated model caught AckedNeverLost ({defect_err})"
                );
                bail!("wal-preserve-on-take violated: intact={intact_err}; mutated={defect_err}");
            }
            PreserveOnTakeVerdict::OtherMismatch(msg) => {
                sdk::always!(false, "peer-wal-trace-invalid", "{msg}");
                bail!("peer-wal trace mismatch: {msg}");
            }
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
            disk_faults: self.disk_faults,
            nvme_latency: self.nvme_latency,
            buggify: self.buggify,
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

    /// Asks the agent on `host`, failing if the daemon behind it gave no answer.
    fn call_host(&self, host: u8, req: &Value) -> Result<Value> {
        let (_, ip) = self.host_info(host);
        let resp = agent_call(ip, req, Duration::from_secs(4))?;
        if is_unanswered(&resp) {
            // The agent's own words for a daemon that it could not connect to.
            let said = resp.get("error").and_then(Value::as_str).unwrap_or("");
            if said.starts_with("connecting to ") || said.starts_with("timeout connecting to ") {
                return Err(anyhow::Error::new(NotSent).context(format!("host {host}: {said}")));
            }
            bail!("host {host} gave no answer: {resp}");
        }
        Ok(resp)
    }

    fn crashes_of(&self, host: u8) -> HostCrashes {
        self.host_crashes.get(&host).copied().unwrap_or_default()
    }

    fn note_host_crash(&mut self, host: u8, crash: Crash, ephemeral_incarnation: u64) {
        if crash == Crash::DiskLost {
            self.marked.remove(&host);
        }
        let crashes = self.host_crashes.entry(host).or_default();
        crashes.boots += 1;
        crashes.disk_losses += u32::from(crash == Crash::DiskLost);
        self.model.on_host_crash(host, crash, ephemeral_incarnation);
    }

    /// The worst crash of `host` since `mark`.
    fn crashed_since(&self, host: u8, mark: HostCrashes) -> Option<Crash> {
        let now = self.crashes_of(host);
        if now.disk_losses != mark.disk_losses {
            Some(Crash::DiskLost)
        } else {
            (now.boots != mark.boots).then_some(Crash::PowerLost)
        }
    }

    /// Drops the copy of cell `idx` on `host`, which a manager does only where the cell is not.
    fn drop_copy(&mut self, idx: usize, host: u8) -> std::result::Result<(), Option<Value>> {
        let cell = &mut self.model.cells[idx];
        cell.copy_in_doubt(host);
        let req = json!({
            "op": "DeleteCell",
            "tenant": cell.tenant,
            "cell": cell.cell,
            "close_first": true,
            "drop_only": true,
        });
        match self.call_host(host, &req) {
            Ok(resp) if is_ok(&resp) => {
                self.model.cells[idx].copy_gone(host);
                Ok(())
            }
            Ok(resp) => Err(Some(resp)),
            // Unanswered: it may still land on a copy that comes later.
            Err(_) => {
                self.model.cells[idx].drop_unanswered(host);
                Err(None)
            }
        }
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

        self.take_begun = true;
        let create_resp = match self.call_host(host, &create_req) {
            Ok(v) => v,
            Err(err) => {
                self.take_begun = err.downcast_ref::<NotSent>().is_none();
                return Err(None);
            }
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
        // Refused for the copy there, before it asked the bucket anything.
        self.take_begun = false;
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
        self.take_begun = true;
        let retry_resp = match self.call_host(host, &create_req) {
            Ok(v) => v,
            Err(err) => {
                self.take_begun = err.downcast_ref::<NotSent>().is_none();
                return Err(None);
            }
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
                self.report.milestone("stale_copy_dropped");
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
            self.last_refusal = None;
            Ok(Ok(()))
        } else {
            self.last_refusal = Some(resp.clone());
            Ok(Err(Some(resp)))
        }
    }

    fn execute_op(&mut self, op: Op) -> Result<Outcome> {
        // These ask nothing of a host, and may be what brings one back.
        let no_host = matches!(
            op,
            Op::BucketFault { .. }
                | Op::NetworkFault { .. }
                | Op::DiskFault { .. }
                | Op::AdvanceTime { .. }
        );
        if self.nemesis && !no_host && !self.reconcile_hosts()? {
            record_falsim_hit("model_step.host_unreached");
            return Ok(Outcome::Skipped);
        }
        let target_cell = match op {
            Op::TakeCell { cell_idx, .. }
            | Op::PlaceCell { cell_idx }
            | Op::DropCell { cell_idx }
            | Op::DeleteCell { cell_idx }
            | Op::ResizeCell { cell_idx, .. }
            | Op::StatCell { cell_idx }
            | Op::SyncCell { cell_idx }
            | Op::MakePublic { cell_idx }
            | Op::MakeVersion { cell_idx, .. }
            | Op::ListVersions { cell_idx, .. }
            | Op::DropVersion { cell_idx, .. }
            | Op::ShareVersion { cell_idx, .. }
            | Op::WarmVersion { cell_idx, .. }
            | Op::ReadVersion { cell_idx, .. }
            | Op::ForkCell { cell_idx, .. }
            | Op::OpenVersionReader { cell_idx, .. }
            | Op::ReadOnlyOpenVerify { cell_idx, .. }
            | Op::HandoverCell { cell_idx, .. }
            | Op::DeclareWalLost { cell_idx }
            | Op::ShredCell { cell_idx }
            | Op::CollectPass { cell_idx, .. }
            | Op::GuestOpen { cell_idx }
            | Op::GuestClose { cell_idx }
            | Op::GuestWriteCommit { cell_idx, .. }
            | Op::GuestFreeCommit { cell_idx, .. }
            | Op::GuestReadVerify { cell_idx }
            | Op::RivalTake { cell_idx, .. }
            | Op::StaleManagerAsk { cell_idx, .. }
            | Op::TakeDiskOut { cell_idx } => self.pick_live_cell(cell_idx),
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
        if !matches!(outcome, Outcome::Skipped) {
            record_falsim_hit("model_step.effective");
        }
        match outcome {
            Outcome::Done | Outcome::Committed { .. } | Outcome::Forked { .. } => {
                record_falsim_hit("model_step.succeeded");
            }
            Outcome::Refused(_) | Outcome::WalHeldRefused => {
                record_falsim_hit("model_step.refused");
            }
            Outcome::Skipped => record_falsim_hit("model_step.skipped"),
            Outcome::GaveUp | Outcome::Failed { .. } => record_falsim_hit("model_step.failed"),
        }
        if !matches!(op, Op::HandoverCell { .. }) {
            self.maybe_end_late_plan()?;
        }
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
        // Never dispatch any cell-targeted operation while a handover on that cell is unsettled;
        // `heal_and_verify_all` settles `pending_handovers` definitively via `abort` first.
        if let Some(idx) = target_cell
            && self.model.cells[idx].is_moving()
        {
            return Ok(Outcome::Skipped);
        }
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
            Op::MakePublic { .. } => self.op_make_public(target_cell),
            Op::MakeVersion { keep_last, .. } => self.op_make_version(target_cell, keep_last),
            Op::ListVersions { on_host, .. } => self.op_list_versions(target_cell, on_host),
            Op::DropVersion { ver_idx, .. } => self.op_drop_version(target_cell, ver_idx),
            Op::ShareVersion { ver_idx, shared, .. } => {
                self.op_share_version(target_cell, ver_idx, shared)
            }
            Op::WarmVersion { ver_idx, on_host, .. } => {
                self.op_warm_version(target_cell, ver_idx, on_host)
            }
            Op::ReadVersion { ver_idx, on_host, .. } => {
                self.op_read_version(target_cell, ver_idx, on_host)
            }
            Op::ForkCell {
                ver_idx, target_host, target_tenant, persistent, fsync, warm, ..
            } => self.op_fork_cell(
                target_cell,
                ForkArgs { ver_idx, target_host, target_tenant, persistent, fsync, warm },
            ),
            Op::OpenVersionReader { ver_idx, on_host, .. } => {
                self.op_open_version_reader(target_cell, ver_idx, on_host)
            }
            Op::VerifyCloseVersionReader { reader_idx } => {
                self.op_verify_close_version_reader(reader_idx)
            }
            Op::ReadOnlyOpenVerify { on_host, .. } => {
                self.op_read_only_open_verify(target_cell, on_host)
            }
            Op::GuestOpen { .. } => self.op_guest_open(target_cell),
            Op::GuestClose { .. } => self.op_guest_close(target_cell),
            Op::GuestWriteCommit { commit, size, burst_len, salt, .. } => {
                self.op_guest_write_commit(target_cell, commit, size, burst_len, salt)
            }
            Op::GuestFreeCommit { commit, .. } => self.op_guest_free_commit(target_cell, commit),
            Op::GuestReadVerify { .. } => self.op_guest_read_verify(target_cell),
            Op::DecommissionHost { inc_idx } => self.op_decommission_host(inc_idx),
            Op::HandoverCell { target_host, action, with_others, beside, .. } => {
                self.op_handover_cell(target_cell, target_host, action, with_others, beside)
            }
            Op::DrainHost { host, restart_after, lose_disk } => {
                self.op_drain_host(host, restart_after, lose_disk)
            }
            Op::DeclareWalLost { .. } => self.op_declare_wal_lost(target_cell),
            Op::SetPeers { host, peer_mask } => {
                if (peer_mask & PEERS_BY_NAME) != 0 {
                    Ok(Outcome::Skipped)
                } else {
                    self.op_set_peers(host, peer_mask)
                }
            }
            Op::DiskGovernance { host, action } => self.op_disk_governance(host, action),
            Op::GovernorPressure { host, action } => self.op_governor_pressure(host, action),
            Op::TenantControl { host, tenant, grant } => {
                self.op_tenant_control(host, tenant, grant)
            }
            Op::InspectHost { host } => self.op_inspect_host(host),
            Op::ShredCell { .. } => self.op_shred_cell(target_cell),
            Op::ForgetTenantKeys { host, tenant } => self.op_forget_tenant_keys(host, tenant),
            Op::CollectPass { one_cell, kill_midway, .. } => {
                self.op_collect_pass(target_cell, one_cell, kill_midway)
            }
            Op::CheckReopenEquivalence { host } => self.op_check_reopen_equivalence(host),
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
            Op::DiskFault { io_faults, nvme_latency, crash_cut } => {
                self.op_disk_fault(io_faults, nvme_latency, crash_cut)
            }
            Op::AdvanceTime { millis } => {
                // As long as MadSim waits, but under nemesis, whose branches have less time in all.
                let most = if self.nemesis { 2000 } else { 4000 };
                std::thread::sleep(Duration::from_millis(u64::from(millis.min(most))));
                Ok(Outcome::Done)
            }
            Op::RatchetBucket => self.op_ratchet_bucket(),
            // `host_fs::faults::kill_disk` per-directory EIO while keeping rootfs/daemon live is
            // an in-process simulator contract (documented in `docs/madsim-parity.md`).
            Op::TakeDiskOut { .. } => Ok(Outcome::Skipped),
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
        let eph_inc = ephemeral.then(|| self.host_incarnations.get(&h).copied().unwrap_or(1));
        let mut cell =
            CellModel::new(cell_id, resp_tenant, eff_kind, eff_fsync, capacity, h, token, eph_inc);
        if eff_fsync == SimFsync::Wal {
            cell.wal.phase = WalPhase::Detached;
            self.report.milestone("wal_cell_created");
        }
        if ephemeral {
            self.report.milestone("ephemeral_created");
        }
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
        if self.model.cells[idx].is_ephemeral() || self.model.cells[idx].is_moving() {
            return Ok(Outcome::Skipped);
        }
        let dst = self.pick_host(target_host);
        if self.is_host_down(dst) {
            return Ok(Outcome::Skipped);
        }
        let cell_id = self.model.cells[idx].cell;
        let tenant = self.model.cells[idx].tenant;
        let old_owner = self.model.cells[idx].owner;
        let was_wal = self.model.cells[idx].is_wal();
        if old_owner != dst || self.model.cells[idx].needs_reopen || self.model.cells[idx].contested
        {
            self.close_open_guest_for_cell(cell_id);
            // Also ensure no stale handle remains cached on `dst` before CreateCell/PlaceCell.
            let _ = self.call_host(
                dst,
                &json!({
                    "op": "CloseCell",
                    "tenant": tenant,
                    "cell": cell_id,
                    "drop_local": false,
                }),
            );
        }
        let take_mark = self.trace_collector.as_ref().map(|c| c.mark()).unwrap_or(0);
        let new_token = self.model.alloc_token();
        let took = self.take_or_place(idx, dst, new_token, force_drop_wal);
        self.last_refusal = took.as_ref().err().cloned().flatten();
        if took.is_err() && self.take_begun && force_drop_wal && was_wal {
            // It may have dropped the Peer WAL before it failed, which only the head says.
            self.model.cells[idx].forced_take_unsure();
        }
        match took {
            Ok(()) => {
                let c = &mut self.model.cells[idx];
                let recovered =
                    !force_drop_wal && was_wal && c.wal.phase == WalPhase::WriterLostLocal;
                c.taken(dst, new_token, force_drop_wal);
                c.head_durable = true;
                if force_drop_wal && was_wal {
                    self.report.milestone("wal_force_dropped");
                }
                if was_wal && old_owner != dst {
                    self.wal_takeover_expectations.insert(
                        cell_id,
                        WalTakeoverExpectation {
                            trace_mark: take_mark,
                            taker_host: dst,
                            unforced: !force_drop_wal,
                        },
                    );
                }
                if self.check_preserve_on_take && was_wal && !force_drop_wal && old_owner != dst {
                    self.verify_preserve_on_take_for_cell(tenant, cell_id)?;
                } else if recovered && self.op_guest_read_verify(Some(idx))? == Outcome::Done {
                    // Recovered once all that its lost writer was told reads back.
                    self.report.milestone("wal_remote_recovered");
                }
                Ok(Outcome::Done)
            }
            Err(Some(resp)) => {
                let msg = resp.get("error").and_then(Value::as_str).unwrap_or("");
                let loss = is_loss_error(msg);
                sdk::always!(!loss, "take-cell-loss-error", "TakeCell reported loss: {resp}");
                ensure!(!loss, "TakeCell reported data loss/corruption: {resp}");
                self.model.cells[idx].contested = true;
                let code = resp.get("code").and_then(Value::as_str).unwrap_or("");
                let errno = resp.get("errno").and_then(Value::as_str).unwrap_or("");
                let expected_inc_cli =
                    self.wal_attach_cells.get(&cell_id).map(|(_, inc)| inc.display_cli());
                let lower = msg.to_ascii_lowercase();
                // Mirrors `crates/cladefs/tests/sim/model.rs::says_wal_held` and
                // `bucket_cell::Error::{WalHeld, WalUnreadable}`:
                // FailedPrecondition + EBUSY + "backup peer {wal}" naming the expected incarnation.
                let names_wal_hold = code == "FailedPrecondition"
                    && errno == "EBUSY"
                    && lower.contains("backup peer")
                    && expected_inc_cli.as_deref().is_some_and(|id| msg.contains(id));
                if was_wal && !force_drop_wal && names_wal_hold {
                    self.model.cells[idx].wal.phase = WalPhase::DoubleLossHeld;
                    self.report.milestone("wal_held_refused_naming_incarnation");
                    return Ok(Outcome::WalHeldRefused);
                }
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
        if self.is_host_down(owner)
            || self.model.cells[idx].is_ephemeral()
            || self.model.cells[idx].is_moving()
        {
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
        if self.is_host_down(owner)
            || self.model.cells[idx].is_ephemeral()
            || self.model.cells[idx].is_moving()
        {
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
                self.model.cells[idx].ending_unanswered(Ending::Delete);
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
        if self.is_host_down(owner)
            || self.model.cells[idx].is_ephemeral()
            || self.model.cells[idx].is_moving()
        {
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
            if c.promote_all_to_cold() {
                self.report.milestone("settled_by_a_sync");
            }
            if !c.settled.is_empty() {
                self.report.milestone("synced_beside_a_left_log");
            }
            c.head_durable = true;
            Ok(Outcome::Done)
        } else {
            Ok(Outcome::Refused(0))
        }
    }

    fn op_make_public(&mut self, target_cell: Option<usize>) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        if self.model.cells[idx].is_ephemeral() || self.model.cells[idx].tenant != 0 {
            return Ok(Outcome::Skipped);
        }
        let owner = self.model.cells[idx].owner;
        if self.is_host_down(owner) {
            return Ok(Outcome::Skipped);
        }
        let (_, ip) = self.host_info(owner);
        let id_str = cell_b32(self.model.cells[idx].tenant, self.model.cells[idx].cell);
        let cmd = format!("CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl public {id_str}");
        match chaos_agent_exec(ip, 4000, &cmd) {
            Ok((Some(0), _)) => {
                self.model.cells[idx].made_public();
                Ok(Outcome::Done)
            }
            Ok((Some(_), _)) => {
                self.model.cells[idx].maybe_made_public();
                Ok(Outcome::Refused(0))
            }
            Ok((None, _)) | Err(_) => {
                self.model.cells[idx].maybe_made_public();
                Ok(Outcome::GaveUp)
            }
        }
    }

    fn op_make_version(&mut self, target_cell: Option<usize>, keep_last: u8) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        let owner = self.model.cells[idx].owner;
        if self.is_host_down(owner)
            || self.model.cells[idx].is_ephemeral()
            || self.model.cells[idx].is_moving()
        {
            return Ok(Outcome::Skipped);
        }
        let cell_id = self.model.cells[idx].cell;
        self.close_open_guest_for_cell(cell_id);
        let keep = keep_last % 4;
        let req = json!({
            "op": "MakeVersion",
            "tenant": self.model.cells[idx].tenant,
            "cell": cell_id,
            "keep_last": keep,
        });
        let resp = match self.call_host(owner, &req) {
            Ok(v) => v,
            Err(_) => {
                self.model.cells[idx].version_unanswered(keep);
                return Ok(Outcome::GaveUp);
            }
        };
        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
            if let Some(ver_id) = resp.get("version").and_then(Value::as_u64) {
                let c = &mut self.model.cells[idx];
                if c.version_made(ver_id, keep) {
                    self.report.milestone("settled_by_a_version");
                }
                c.head_durable = true;
                self.report.milestone("version_made");
                // No guest writes to a block image: each version is of what it was made with.
                let image = self
                    .model
                    .block_versions
                    .range((cell_id, 0)..=(cell_id, u64::MAX))
                    .next()
                    .map(|(_, image)| image.clone());
                if let Some(image) = image {
                    self.model.block_versions.insert((cell_id, ver_id), image);
                }
            }
            Ok(Outcome::Done)
        } else {
            let err_s = resp.get("error").and_then(Value::as_str).unwrap_or("");
            let code = resp.get("code").and_then(Value::as_str).unwrap_or("");
            let lower = err_s.to_ascii_lowercase();
            let ambiguous = lower.contains("timeout")
                || lower.contains("timed out")
                || lower.contains("transport")
                || matches!(code, "DeadlineExceeded" | "Unavailable" | "Cancelled" | "Unknown");
            if ambiguous {
                self.model.cells[idx].version_unanswered(keep);
                Ok(Outcome::GaveUp)
            } else {
                self.model.cells[idx].version_maybe_made(keep);
                Ok(Outcome::Refused(0))
            }
        }
    }

    fn op_list_versions(&mut self, target_cell: Option<usize>, on_host: u8) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        if self.model.cells[idx].is_ephemeral() || self.model.cells[idx].is_moving() {
            return Ok(Outcome::Skipped);
        }
        let h = self.pick_host(on_host);
        if self.is_host_down(h) {
            return Ok(Outcome::Skipped);
        }
        let (_, ip) = self.host_info(h);
        let id_str = cell_b32(self.model.cells[idx].tenant, self.model.cells[idx].cell);
        let cmd = format!("CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl versions {id_str}");
        match chaos_agent_exec(ip, 4000, &cmd) {
            Ok((Some(0), out)) => {
                let mut uploaded = Vec::new();
                for line in out.lines() {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if parts.len() >= 2
                        && parts[1] == "uploaded"
                        && let Ok(ver_id) = u64::from_str_radix(parts[0], 16)
                    {
                        uploaded.push(ver_id);
                    }
                }
                if let Some(why) = self.model.cells[idx].versions_unexplained(&uploaded) {
                    let cid = self.model.cells[idx].cell;
                    sdk::always!(
                        false,
                        "versions-unexplained",
                        "cell {cid:x} versions on host {h}: {why}"
                    );
                    bail!("cell {cid:x} versions on host {h}: {why}");
                }
                self.report.milestone("versions_listed");
                Ok(Outcome::Done)
            }
            Ok((Some(_), _)) => Ok(Outcome::Refused(0)),
            Ok((None, _)) | Err(_) => Ok(Outcome::GaveUp),
        }
    }

    fn op_drop_version(&mut self, target_cell: Option<usize>, ver_idx: u8) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        let owner = self.model.cells[idx].owner;
        if self.is_host_down(owner)
            || self.model.cells[idx].is_ephemeral()
            || self.model.cells[idx].is_moving()
        {
            return Ok(Outcome::Skipped);
        }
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
        let ver_id = self.model.cells[idx].versions[vi].id;
        let (_, ip) = self.host_info(owner);
        let id_str = cell_b32(self.model.cells[idx].tenant, self.model.cells[idx].cell);
        let cmd =
            format!("CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl drop-versions {id_str} {ver_id:x}");
        match chaos_agent_exec(ip, 4000, &cmd) {
            Ok((Some(0), _)) => {
                self.model.cells[idx].versions[vi].dropped = true;
                Ok(Outcome::Done)
            }
            Ok((Some(_), _)) => {
                self.model.cells[idx].versions[vi].maybe_dropped = true;
                Ok(Outcome::Refused(0))
            }
            Ok((None, _)) | Err(_) => {
                self.model.cells[idx].versions[vi].maybe_dropped = true;
                Ok(Outcome::GaveUp)
            }
        }
    }

    fn op_share_version(
        &mut self,
        target_cell: Option<usize>,
        ver_idx: u8,
        shared: bool,
    ) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        let owner = self.model.cells[idx].owner;
        if self.is_host_down(owner)
            || self.model.cells[idx].is_ephemeral()
            || self.model.cells[idx].is_moving()
        {
            return Ok(Outcome::Skipped);
        }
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
        let ver_id = self.model.cells[idx].versions[vi].id;
        let (_, ip) = self.host_info(owner);
        let id_str = cell_b32(self.model.cells[idx].tenant, self.model.cells[idx].cell);
        let sub = if shared { "share" } else { "unshare" };
        let cmd = format!("CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl {sub} {id_str} {ver_id:x}");
        match chaos_agent_exec(ip, 4000, &cmd) {
            Ok((Some(0), _)) => {
                self.model.cells[idx].versions[vi].shared = shared;
                Ok(Outcome::Done)
            }
            Ok((Some(_), _)) => Ok(Outcome::Refused(0)),
            Ok((None, _)) | Err(_) => Ok(Outcome::GaveUp),
        }
    }

    fn op_warm_version(
        &mut self,
        target_cell: Option<usize>,
        ver_idx: u8,
        on_host: u8,
    ) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        let h = self.pick_host(on_host);
        if self.is_host_down(h) || self.model.cells[idx].is_ephemeral() {
            return Ok(Outcome::Skipped);
        }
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
        let ver_id = self.model.cells[idx].versions[vi].id;
        let req = json!({
            "op": "WarmVersion",
            "tenant": self.model.cells[idx].tenant,
            "cell": self.model.cells[idx].cell,
            "version": ver_id,
        });
        match self.call_host(h, &req) {
            Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true) => Ok(Outcome::Done),
            Ok(_) => Ok(Outcome::Refused(0)),
            Err(_) => Ok(Outcome::GaveUp),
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
        let eph_inc = (!persistent).then(|| self.host_incarnations.get(&dst).copied().unwrap_or(1));
        let child = self.model.cells[idx]
            .fork_from(&ver, child_id, dst_tenant, dst, token, eff_fsync, eph_inc);
        self.model.cells.push(child);
        self.report.milestone("fork_created");
        Ok(Outcome::Forked { cross_host, ephemeral: !persistent, cross_tenant })
    }

    fn op_read_version(
        &mut self,
        target_cell: Option<usize>,
        ver_idx: u8,
        on_host: u8,
    ) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        if self.model.cells[idx].kind != SimCellKind::Disk || self.model.cells[idx].is_ephemeral() {
            return Ok(Outcome::Skipped);
        }
        let cell_id = self.model.cells[idx].cell;
        let tenant = self.model.cells[idx].tenant;

        let mut blk_vers: Vec<u64> = self.model.cells[idx]
            .versions
            .iter()
            .filter(|v| !v.dropped && self.model.block_versions.contains_key(&(cell_id, v.id)))
            .map(|v| v.id)
            .collect();

        if blk_vers.is_empty() {
            let pristine = {
                let c = &self.model.cells[idx];
                !c.guest_open
                    && !c.block_image
                    && c.durable.is_empty()
                    && c.unsure.is_empty()
                    && c.versions.is_empty()
                    && !c.needs_reopen
                    && !self.is_host_down(c.owner)
            };
            if pristine {
                let owner = self.model.cells[idx].owner;
                let cap: u64 = 64 << 10;
                let expected: Vec<u8> = (0..4096usize)
                    .map(|i| ((i.wrapping_mul(31) ^ (cell_id as usize)) & 0xff) as u8)
                    .collect();
                let init_resp = match self.call_host(
                    owner,
                    &json!({
                        "op": "ModelInitBlockImage",
                        "tenant": tenant,
                        "cell": cell_id,
                        "capacity": cap,
                        "data_hex": encode_hex(&expected),
                        "uploaded": true,
                    }),
                ) {
                    Ok(v) if is_ok(&v) => v,
                    _ => return Ok(Outcome::GaveUp),
                };
                ensure!(
                    init_resp.get("capacity").and_then(Value::as_u64) == Some(cap),
                    "block image of cell {cell_id} made with another capacity: {init_resp}"
                );
                self.model.cells[idx].block_image = true;
                self.model.cells[idx].head_durable = true;

                let mut made_ver = None;
                for _ in 0..8 {
                    match self.call_host(
                        owner,
                        &json!({
                            "op": "MakeVersion",
                            "tenant": tenant,
                            "cell": cell_id,
                            "keep_last": 0,
                        }),
                    ) {
                        Ok(resp) if resp.get("ok").and_then(Value::as_bool) == Some(true) => {
                            made_ver = resp.get("version").and_then(Value::as_u64);
                            break;
                        }
                        Ok(resp)
                            if resp.get("code").and_then(Value::as_str)
                                == Some("FailedPrecondition") =>
                        {
                            std::thread::sleep(Duration::from_millis(30));
                        }
                        _ => break,
                    }
                }
                let Some(ver_id) = made_ver else {
                    return Ok(Outcome::GaveUp);
                };
                self.model.cells[idx].version_made(ver_id, 0);
                self.model.block_versions.insert((cell_id, ver_id), (cap, expected));
                blk_vers.push(ver_id);
            }
        }

        let h = self.pick_host(on_host);
        if self.is_host_down(h) {
            return Ok(Outcome::Skipped);
        }
        let fault_free = self.fault_free(h);

        if !blk_vers.is_empty() {
            let ver_id = blk_vers[usize::from(ver_idx) % blk_vers.len()];
            let (expected_cap, expected_bytes) =
                self.model.block_versions[&(cell_id, ver_id)].clone();
            let resp = match self.call_host(
                h,
                &json!({
                    "op": "ReadVersion",
                    "tenant": tenant,
                    "cell": cell_id,
                    "version": ver_id,
                    "offset": 0,
                    "len": expected_bytes.len(),
                }),
            ) {
                Ok(v) => v,
                Err(_) => return Ok(Outcome::GaveUp),
            };
            if resp.get("ok").and_then(Value::as_bool) == Some(true) {
                let got_cap = resp.get("capacity").and_then(Value::as_u64).unwrap_or(0);
                let got_bytes =
                    decode_hex(resp.get("data_hex").and_then(Value::as_str).unwrap_or(""))?;
                sdk::always!(
                    got_cap == expected_cap && got_bytes == expected_bytes,
                    "read-version-data-mismatch",
                    "ReadVersion mismatch cell={cell_id} ver={ver_id} cap={got_cap}/{expected_cap}"
                );
                ensure!(
                    got_cap == expected_cap && got_bytes == expected_bytes,
                    "ReadVersion mismatch cell={cell_id} ver={ver_id}"
                );
                // Warm cached reader capacity probe (`len == 0`).
                if let Ok(probe) = self.call_host(
                    h,
                    &json!({
                        "op": "ReadVersion",
                        "tenant": tenant,
                        "cell": cell_id,
                        "version": ver_id,
                        "offset": 0,
                        "len": 0,
                    }),
                ) {
                    if probe.get("ok").and_then(Value::as_bool) == Some(true) {
                        let probe_cap = probe.get("capacity").and_then(Value::as_u64).unwrap_or(0);
                        let probe_hex = probe.get("data_hex").and_then(Value::as_str).unwrap_or("");
                        ensure!(
                            probe_cap == expected_cap && probe_hex.is_empty(),
                            "warm ReadVersion probe mismatch cell={cell_id} ver={ver_id}"
                        );
                        self.report.milestone("version_block_warm_probe");
                    } else if fault_free {
                        bail!("warm ReadVersion probe failed on healthy host {h}: {probe}");
                    }
                }
                self.report.milestone("version_block_read");
                return Ok(Outcome::Done);
            }
            return Ok(Outcome::Refused(0));
        }

        let dropped_blk: Vec<u64> = self.model.cells[idx]
            .versions
            .iter()
            .filter(|v| v.dropped && self.model.block_versions.contains_key(&(cell_id, v.id)))
            .map(|v| v.id)
            .collect();
        if !dropped_blk.is_empty() {
            let ver_id = dropped_blk[usize::from(ver_idx) % dropped_blk.len()];
            let probe = match self.call_host(
                h,
                &json!({
                    "op": "ReadVersion",
                    "tenant": tenant,
                    "cell": cell_id,
                    "version": ver_id,
                    "offset": 0,
                    "len": 0,
                }),
            ) {
                Ok(v) => v,
                Err(_) => return Ok(Outcome::GaveUp),
            };
            if probe.get("ok").and_then(Value::as_bool) == Some(true) {
                sdk::always!(
                    false,
                    "dropped-read-version-succeeded",
                    "ReadVersion probe succeeded on dropped block version cell={cell_id} ver={ver_id}"
                );
                bail!(
                    "ReadVersion probe succeeded on dropped block version cell={cell_id} ver={ver_id}"
                );
            }
            let resp = match self.call_host(
                h,
                &json!({
                    "op": "ReadVersion",
                    "tenant": tenant,
                    "cell": cell_id,
                    "version": ver_id,
                    "offset": 0,
                    "len": 64,
                }),
            ) {
                Ok(v) => v,
                Err(_) => return Ok(Outcome::GaveUp),
            };
            if resp.get("ok").and_then(Value::as_bool) == Some(true) {
                sdk::always!(
                    false,
                    "dropped-read-version-succeeded",
                    "ReadVersion succeeded on dropped block version cell={cell_id} ver={ver_id}"
                );
                bail!("ReadVersion succeeded on dropped block version cell={cell_id} ver={ver_id}");
            }
            if fault_free && !self.nemesis {
                for refused in [&probe, &resp] {
                    ensure!(
                        matches!(code_of(refused), "NotFound" | "PermissionDenied"),
                        "dropped ReadVersion on healthy host {h} refused for another reason: {refused}"
                    );
                }
            }
            if fault_free && code_of(&resp) == "NotFound" {
                self.report.milestone("version_block_dropped_enoent");
            }
            return Ok(Outcome::Refused(0));
        }

        // Non-CLADEBLK Disk cell: probe a live version and assert it never succeeds.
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
        let ver_id = self.model.cells[idx].versions[vi].id;
        let resp = match self.call_host(
            h,
            &json!({
                "op": "ReadVersion",
                "tenant": tenant,
                "cell": cell_id,
                "version": ver_id,
                "offset": 0,
                "len": 4096,
            }),
        ) {
            Ok(v) => v,
            Err(_) => return Ok(Outcome::GaveUp),
        };
        if resp.get("ok").and_then(Value::as_bool) == Some(true)
            && !self.model.cells[idx].block_image
        {
            sdk::always!(
                false,
                "non-block-read-version-succeeded",
                "ReadVersion succeeded on non-CLADEBLK cell={cell_id} ver={ver_id}"
            );
            bail!("ReadVersion succeeded on non-CLADEBLK cell={cell_id} ver={ver_id}");
        }
        Ok(Outcome::Refused(0))
    }

    fn open_version_reader_on(
        &self,
        host: u8,
        idx: usize,
        ver: &VersionSnapshot,
    ) -> Result<std::result::Result<LiveVersionReader, Option<Value>>> {
        let cell = &self.model.cells[idx];
        let kind_str = match cell.kind {
            SimCellKind::Sqlite => "sqlite",
            SimCellKind::Disk | SimCellKind::Memory => "disk",
        };
        let resp = match self.call_host(
            host,
            &json!({
                "op": "ModelOpenVersionReader",
                "tenant": cell.tenant,
                "cell": cell.cell,
                "version": ver.id,
                "kind": kind_str,
            }),
        ) {
            Ok(v) => v,
            Err(_) => return Ok(Err(None)),
        };
        if resp.get("ok").and_then(Value::as_bool) != Some(true) {
            return Ok(Err(Some(resp)));
        }
        let reader_id = resp
            .get("reader_id")
            .and_then(Value::as_u64)
            .context("ModelOpenVersionReader missing reader_id")?;
        Ok(Ok(LiveVersionReader {
            reader_id,
            meta: PinnedReader {
                tenant: cell.tenant,
                cell_id: cell.cell,
                version_id: ver.id,
                host,
                expected_durable: ver.durable.clone(),
                expected_unsure: ver.unsure.clone(),
            },
        }))
    }

    fn verify_and_close_version_reader(
        &self,
        reader: LiveVersionReader,
        fault_free: bool,
    ) -> Result<bool> {
        let host = reader.meta.host;
        let close_reader = || {
            if !self.is_host_down(host) {
                // Best-effort close of temporary/pinned reader handle on the agent.
                let _ = self.call_host(
                    host,
                    &json!({ "op": "ModelCloseVersionReader", "reader_id": reader.reader_id }),
                );
            }
        };
        let mut query = Vec::new();
        for (&ext, spec) in &reader.meta.expected_durable {
            query.push(json!({ "cell": ext.cell, "seq": ext.sequence, "len": spec.len }));
        }
        for (&ext, spec) in &reader.meta.expected_unsure {
            if !reader.meta.expected_durable.contains_key(&ext) {
                query.push(json!({ "cell": ext.cell, "seq": ext.sequence, "len": spec.len }));
            }
        }
        if query.is_empty() {
            close_reader();
            return Ok(true);
        }
        let resp = match self.call_host(
            host,
            &json!({
                "op": "ModelReadVersionExtents",
                "reader_id": reader.reader_id,
                "extents": query,
            }),
        ) {
            Ok(v) => v,
            Err(_) => {
                close_reader();
                return Ok(false);
            }
        };
        close_reader();
        if resp.get("ok").and_then(Value::as_bool) != Some(true) {
            if fault_free {
                bail!(
                    "fault-free version reader failed on cell {} ver {}: {resp}",
                    reader.meta.cell_id,
                    reader.meta.version_id
                );
            }
            return Ok(false);
        }
        let results = resp
            .get("results")
            .and_then(Value::as_array)
            .context("ModelReadVersionExtents missing results")?;
        let mut by_ext: BTreeMap<ExtentId, &Value> = BTreeMap::new();
        for item in results {
            if let (Some(ec), Some(es)) =
                (item.get("cell").and_then(Value::as_u64), item.get("seq").and_then(Value::as_u64))
            {
                by_ext.insert(ExtentId::new(ec, es), item);
            }
        }
        for (&ext, spec) in &reader.meta.expected_durable {
            let item =
                by_ext.get(&ext).copied().context("missing version reader durable extent")?;
            match item.get("status").and_then(Value::as_str).unwrap_or("err") {
                "ok" => {
                    let actual =
                        decode_hex(item.get("data_hex").and_then(Value::as_str).unwrap_or(""))?;
                    let want = spec.bytes();
                    let matches = actual == want;
                    sdk::always!(
                        matches,
                        "version-reader-byte-mismatch",
                        "CORRUPT version reader extent cell={} ver={} ext={ext:?}",
                        reader.meta.cell_id,
                        reader.meta.version_id
                    );
                    ensure!(matches, "CORRUPT version reader extent {ext:?}");
                }
                "enoent" => {
                    if fault_free {
                        let msg = format!(
                            "LOST PINNED VERSION EXTENT cell={} ver={} ext={ext:?}",
                            reader.meta.cell_id, reader.meta.version_id
                        );
                        sdk::always!(false, "version-reader-lost-extent", "{msg}");
                        bail!("{msg}");
                    }
                    return Ok(false);
                }
                _ => {
                    if fault_free {
                        bail!("unexpected version reader error on healthy host {host}: {item}");
                    }
                    return Ok(false);
                }
            }
        }
        for (&ext, spec) in &reader.meta.expected_unsure {
            if reader.meta.expected_durable.contains_key(&ext) {
                continue;
            }
            let item = by_ext.get(&ext).copied().context("missing version reader unsure extent")?;
            match item.get("status").and_then(Value::as_str) {
                // Never written, or read whole.
                Some("enoent") => {}
                Some("ok") => {
                    let actual =
                        decode_hex(item.get("data_hex").and_then(Value::as_str).unwrap_or(""))?;
                    let matches = actual == spec.bytes();
                    sdk::always!(
                        matches,
                        "version-reader-byte-mismatch",
                        "CORRUPT unsure version reader extent cell={} ver={} ext={ext:?}",
                        reader.meta.cell_id,
                        reader.meta.version_id
                    );
                    ensure!(matches, "CORRUPT unsure version reader extent {ext:?}");
                }
                _ => {
                    ensure!(!fault_free, "version reader error on healthy host {host}: {item}");
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn op_open_version_reader(
        &mut self,
        target_cell: Option<usize>,
        ver_idx: u8,
        on_host: u8,
    ) -> Result<Outcome> {
        if self.live_readers.len() >= MAX_READERS {
            return Ok(Outcome::Skipped);
        }
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        if self.model.cells[idx].kind == SimCellKind::Memory || self.model.cells[idx].is_ephemeral()
        {
            return Ok(Outcome::Skipped);
        }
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
        let h = self.pick_host(on_host);
        if self.is_host_down(h) {
            return Ok(Outcome::Skipped);
        }
        match self.open_version_reader_on(h, idx, &ver)? {
            Ok(reader) => {
                self.model.readers.push(reader.meta.clone());
                self.live_readers.push(reader);
                self.report.milestone("version_reader_pinned");
                Ok(Outcome::Done)
            }
            Err(Some(_)) => Ok(Outcome::Failed { at_commit: false, errno: 0 }),
            Err(None) => Ok(Outcome::GaveUp),
        }
    }

    fn op_verify_close_version_reader(&mut self, reader_idx: u8) -> Result<Outcome> {
        if self.live_readers.is_empty() {
            return Ok(Outcome::Skipped);
        }
        let ri = usize::from(reader_idx) % self.live_readers.len();
        let reader = self.live_readers.remove(ri);
        self.model.readers.retain(|r| {
            !(r.cell_id == reader.meta.cell_id
                && r.version_id == reader.meta.version_id
                && r.host == reader.meta.host)
        });
        if self.is_host_down(reader.meta.host) {
            return Ok(Outcome::Skipped);
        }
        let fault_free = self.fault_free(reader.meta.host);
        if !self.verify_and_close_version_reader(reader, fault_free)? {
            return Ok(Outcome::GaveUp);
        }
        self.report.milestone("version_reader_verified");
        Ok(Outcome::Done)
    }

    fn op_read_only_open_verify(
        &mut self,
        target_cell: Option<usize>,
        on_host: u8,
    ) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        if self.model.cells[idx].kind == SimCellKind::Memory || self.model.cells[idx].is_ephemeral()
        {
            return Ok(Outcome::Skipped);
        }
        let Some(ver) = self.model.cells[idx].versions.iter().rev().find(|v| !v.dropped).cloned()
        else {
            return Ok(Outcome::Skipped);
        };
        let h = self.pick_host(on_host);
        if self.is_host_down(h) {
            return Ok(Outcome::Skipped);
        }
        let reader = match self.open_version_reader_on(h, idx, &ver)? {
            Ok(r) => r,
            Err(Some(_)) => return Ok(Outcome::Failed { at_commit: false, errno: 0 }),
            Err(None) => return Ok(Outcome::GaveUp),
        };
        let fault_free = self.fault_free(h);
        if self.verify_and_close_version_reader(reader, fault_free)? {
            Ok(Outcome::Done)
        } else {
            Ok(Outcome::GaveUp)
        }
    }

    fn forget_shredded_readers(&mut self, cell_id: u64) {
        let mut kept = Vec::with_capacity(self.live_readers.len());
        for lr in std::mem::take(&mut self.live_readers) {
            let affected = lr.meta.cell_id == cell_id
                || lr.meta.expected_durable.keys().any(|e| e.cell == cell_id)
                || lr.meta.expected_unsure.keys().any(|e| e.cell == cell_id);
            if affected {
                if !self.is_host_down(lr.meta.host) {
                    // Best-effort close of invalidated pinned reader after cell shred.
                    let _ = self.call_host(
                        lr.meta.host,
                        &json!({ "op": "ModelCloseVersionReader", "reader_id": lr.reader_id }),
                    );
                }
            } else {
                kept.push(lr);
            }
        }
        self.live_readers = kept;
        self.model.readers.retain(|r| {
            r.cell_id != cell_id
                && !r.expected_durable.keys().any(|e| e.cell == cell_id)
                && !r.expected_unsure.keys().any(|e| e.cell == cell_id)
        });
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
        let keep_open =
            self.open_guests.contains_key(&cell_id) || (self.check_preserve_on_take && is_wal);
        if !self.open_guests.contains_key(&cell_id) {
            match self.ensure_open_on_cell(idx, true)? {
                Ok(()) => {
                    if keep_open {
                        self.open_guests.insert(cell_id, owner);
                        self.model.cells[idx].guest_open = true;
                    }
                }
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
            if tenant != 0 {
                self.report.milestone("tenant_cell_committed");
            }
            if is_wal && size == WriteSize::MultiPart96K {
                self.report.milestone("wal_multipart_commit");
            }
            if is_wal {
                self.record_peer_wal_attachment(tenant, cell_id);
            }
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
        let is_wal = self.model.cells[idx].is_wal();
        let fault_free = self.fault_free(owner);
        let keep_open =
            self.open_guests.contains_key(&cell_id) || (self.check_preserve_on_take && is_wal);

        // Open the cell BEFORE inspecting expectations or returning on an empty extent set, so
        // empty cells are verified openable and stale-copy recovery (`on_left_copy` -> `make_again`)
        // updates the model before we derive `must_read_extents` / `must_be_freed` / `unsure`.
        if !self.open_guests.contains_key(&cell_id) {
            match self.ensure_open_on_cell(idx, true)? {
                Ok(()) => {
                    if keep_open {
                        self.open_guests.insert(cell_id, owner);
                        self.model.cells[idx].guest_open = true;
                    }
                }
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
            if self.model.cells[idx].settle(settled_present, settled_absent) {
                self.report.milestone("left_log_went_on");
            }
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
        pause: bool,
    ) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        if self.model.cells[idx].is_ephemeral() || self.model.cells[idx].is_moving() {
            return Ok(Outcome::Skipped);
        }
        let h = self.pick_host(host);
        if h == self.model.cells[idx].owner || self.is_host_down(h) {
            return Ok(Outcome::Skipped);
        }
        if pause {
            let name = self.host_info(h).0.to_owned();
            sim::call("pause", json!({ "node": name }))?;
            std::thread::sleep(Duration::from_millis(40));
            sim::call("resume", json!({ "node": name }))?;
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
                    self.report.milestone("stale_token_fenced");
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
                        self.report.milestone("stale_token_fenced");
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
                    self.report.milestone("stale_token_fenced");
                    Ok(Outcome::Done)
                } else {
                    Ok(Outcome::Refused(0))
                }
            }
            StaleAsk::Delete => match self.drop_copy(idx, h) {
                Ok(()) => Ok(Outcome::Done),
                Err(Some(_)) => Ok(Outcome::Refused(0)),
                Err(None) => Ok(Outcome::GaveUp),
            },
        }
    }

    fn op_decommission_host(&mut self, inc_idx: u8) -> Result<Outcome> {
        let incs: Vec<u64> = self.lost_incarnations.iter().copied().collect();
        if incs.is_empty() {
            return Ok(Outcome::Skipped);
        }
        let h = self.pick_host(inc_idx);
        if self.is_host_down(h) {
            return Ok(Outcome::Skipped);
        }
        let inc = incs[usize::from(inc_idx) % incs.len()];
        let mut resp = match self.call_host(
            h,
            &json!({ "op": "DecommissionHost", "incarnation": inc, "none_ok": false }),
        ) {
            Ok(v) => v,
            Err(_) => return Ok(Outcome::GaveUp),
        };
        if resp.get("ok").and_then(Value::as_bool) != Some(true)
            && resp.get("code").and_then(Value::as_str) == Some("NotFound")
        {
            resp = match self.call_host(
                h,
                &json!({ "op": "DecommissionHost", "incarnation": inc, "none_ok": true }),
            ) {
                Ok(v) => v,
                Err(_) => return Ok(Outcome::GaveUp),
            };
        }
        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
            self.decommissioned_incarnations.insert(inc);
            self.report.milestone("host_decommissioned");
            Ok(Outcome::Done)
        } else {
            Ok(Outcome::Refused(0))
        }
    }

    fn next_handover_secret_hex(&mut self) -> String {
        let salt = self.plan_seq;
        self.plan_seq = self.plan_seq.wrapping_add(1);
        let bytes: Vec<u8> = (0u8..32)
            .map(|i| (salt as u8).wrapping_add(i).wrapping_mul(37).wrapping_add((salt >> 8) as u8))
            .collect();
        encode_hex(&bytes)
    }

    /// Kills only the `cladefsd` process on `host` (kernel and `/data` disk preserved) via
    /// `StopDaemon` (`/tmp/intentional-kill`), waits for `host_explore.sh` to restart a fresh
    /// `cladefsd`, and updates the model (`Crash::Stopped` -> `daemon_stopped`).
    fn stop_process(&mut self, host: u8) -> Result<bool> {
        if self.is_host_down(host) {
            return Ok(false);
        }
        let (name, ip) = {
            let (n, ip) = self.host_info(host);
            (n.to_owned(), ip)
        };
        let old_boot = self.host_boots.get(&host).copied().filter(|&b| b != 0);
        let eph_inc = self.host_incarnations.get(&host).copied().unwrap_or(0);
        let to_remove: Vec<u64> = self
            .open_guests
            .iter()
            .filter_map(|(&cid, &owner)| (owner == host).then_some(cid))
            .collect();
        for cid in to_remove {
            self.open_guests.remove(&cid);
        }
        self.live_readers.retain(|r| r.meta.host != host);
        for c in &mut self.model.cells {
            if c.owner == host {
                c.guest_open = false;
            }
        }
        let stopped = agent_call(
            ip,
            &json!({ "op": "StopDaemon", "timeout_ms": 4000 }),
            Duration::from_secs(6),
        );
        let told = matches!(&stopped, Ok(resp) if is_ok(resp));
        if let Ok(resp) = &stopped
            && let Some(pid) = resp.get("pid").and_then(Value::as_u64)
        {
            // Without its record the health check below says when the next daemon serves.
            let _ = wait_drain_exit_record(ip, pid, Duration::from_secs(3));
        }
        wait_host_healthy(&name, ip, 120)?;
        // Unanswered, it may have been killed all the same: its boot ID says.
        if !told && old_boot.is_some() && fetch_host_boot_id(ip) == old_boot {
            return Ok(false);
        }
        if eph_inc != 0 {
            self.lost_incarnations.insert(eph_inc);
        }
        if let Some(b) = old_boot {
            self.lost_wal_incarnations.insert(RawWalId::Boot(b));
        }
        self.note_host_crash(host, Crash::Stopped, eph_inc);
        self.model.on_host_restart(host);
        self.refresh_host_identities(host)?;
        if told {
            self.report.milestone("daemon_stopped");
        }
        Ok(told)
    }

    fn build_handover_plan(
        &mut self,
        idx: usize,
        src: u8,
        dst: u8,
    ) -> Result<Option<PendingHandover>> {
        let tenant = self.model.cells[idx].tenant;
        let cell_id = self.model.cells[idx].cell;
        let is_eph = self.model.cells[idx].is_ephemeral();
        let (_, src_ip) = self.host_info(src);
        let (_, dst_ip) = self.host_info(dst);
        let peer = format!("{src_ip}:7000");

        let (source_token, target_token, source_inc, target_inc) = if is_eph {
            let src_inc = match agent_call(
                src_ip,
                &json!({ "op": "GetIncarnation" }),
                Duration::from_secs(3),
            ) {
                Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true) => {
                    v.get("incarnation").and_then(Value::as_u64).unwrap_or(0)
                }
                _ => return Ok(None),
            };
            let dst_inc = match agent_call(
                dst_ip,
                &json!({ "op": "GetIncarnation" }),
                Duration::from_secs(3),
            ) {
                Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true) => {
                    v.get("incarnation").and_then(Value::as_u64).unwrap_or(0)
                }
                _ => return Ok(None),
            };
            if src_inc == 0 || dst_inc == 0 {
                return Ok(None);
            }
            if self.model.cells[idx]
                .ephemeral
                .as_ref()
                .is_some_and(|e| e.owner_incarnation != 0 && e.owner_incarnation != src_inc)
            {
                return Ok(None);
            }
            (0, 0, src_inc, dst_inc)
        } else {
            let src_tok = self.model.cells[idx].token;
            let dst_tok = self.model.alloc_token();
            self.model.cells[idx].takes_asked.insert(dst_tok);
            (src_tok, dst_tok, 0, 0)
        };
        let secret_hex = self.next_handover_secret_hex();
        Ok(Some(PendingHandover {
            cell_id,
            tenant,
            src,
            dst,
            peer,
            secret_hex,
            source_token,
            target_token,
            source_inc,
            target_inc,
            committed: 0,
            writer_epoch: 0,
            digests_hex: Vec::new(),
            offers: Vec::new(),
            is_eph,
            src_mark: self.crashes_of(src),
            dst_mark: self.crashes_of(dst),
            taken: TakenBeside::No,
            said_stayed: false,
            said_moved: false,
            opened_on_target: false,
        }))
    }

    /// Whether the cell of `plan` left its source, if the model can tell.
    fn left_by(&self, plan: &PendingHandover) -> Option<bool> {
        let c = self.model.cells.iter().find(|c| c.cell == plan.cell_id)?;
        if c.deleted || c.maybe_deleted || c.needs_reopen || !c.surely_its_owners() {
            return None;
        }
        match &c.ephemeral {
            Some(ephemeral) => Some(ephemeral.owner_incarnation != plan.source_inc),
            None if c.token == plan.source_token => Some(false),
            None if c.token == plan.target_token => Some(true),
            // Taken at another token since.
            None => None,
        }
    }

    /// Asks a host of the last plan settled to finish or abort it once more, as a manager that lost
    /// its answer would: what it says must be as true of the cell as before.
    fn maybe_end_late_plan(&mut self) -> Result<()> {
        let Some(plan) = self.last_plan.take() else { return Ok(()) };
        let host = if self.late_plan_flip { plan.dst } else { plan.src };
        let do_finish = !self.late_plan_flip;
        self.late_plan_flip = !self.late_plan_flip;
        if self.is_host_down(host) || !self.fault_free(host) {
            return Ok(());
        }
        let left = self.left_by(&plan);
        let phase = if do_finish { "finish" } else { "abort" };
        // Unanswered or refused, it says nothing of the cell.
        let Ok(resp) = self.call_host(host, &plan.base_req(phase)) else { return Ok(()) };
        if !is_ok(&resp) {
            return Ok(());
        }
        let said = do_finish || resp.get("moved").and_then(Value::as_bool) == Some(true);
        let agreed = left.is_none_or(|left| left == said);
        sdk::always!(
            agreed,
            "late-plan-disagrees",
            "host {host}, asked late to {phase}, says cell {} left: {said}; it did: {left:?}",
            plan.cell_id
        );
        ensure!(agreed, "late {phase} on host {host} disagrees on cell {}: {resp}", plan.cell_id);
        self.report.milestone(if do_finish { "plan_finished_late" } else { "plan_aborted_late" });
        Ok(())
    }

    /// Whether the directory that `plan` offered is on its source's disks; `None` if they can't be
    /// read.
    fn offered_copy_left(&self, plan: &PendingHandover) -> Option<bool> {
        let copy = plan.offers.first()?.get("copy")?.as_u64()?;
        let (_, ip) = self.host_info(plan.src);
        let find = format!(
            "find /data -type d -path '*/cells/{}/{}.{}'",
            base32_id::Padded(plan.tenant),
            base32_id::Padded(plan.cell_id),
            base32_id::Padded(copy)
        );
        match chaos_agent_exec(ip, 4000, &find) {
            Ok((Some(0), found)) => Some(!found.trim().is_empty()),
            // The host may be down by now.
            Ok(_) | Err(_) => None,
        }
    }

    /// Has the source of `plan`, whose cell moved, remove the copy that it left.
    fn finish_handover_source(&mut self, plan: &PendingHandover) -> Result<()> {
        if self.is_host_down(plan.src) {
            return Ok(());
        }
        // Unanswered or failed, the copy is in nobody's way.
        let Ok(resp) = self.call_host(plan.src, &plan.base_req("finish")) else { return Ok(()) };
        if is_ok(&resp) {
            // Unread, its disk says nothing either way.
            if let Some(left) = self.offered_copy_left(plan) {
                sdk::always!(
                    !left,
                    "finished-copy-left",
                    "host {} says that the copy cell {} left is gone, and has it",
                    plan.src,
                    plan.cell_id
                );
                ensure!(!left, "host {} kept the copy cell {} left", plan.src, plan.cell_id);
                self.report.milestone(if plan.is_eph {
                    "ephemeral_source_copy_removed"
                } else {
                    "persistent_source_copy_removed"
                });
            }
        } else if errno_of(&resp) == "EBUSY" {
            sdk::always!(
                false,
                "moved-cell-busy-on-source",
                "cell {} moved from host {}, which says: {resp}",
                plan.cell_id,
                plan.src
            );
            bail!("cell {} moved from host {}, which says: {resp}", plan.cell_id, plan.src);
        }
        Ok(())
    }

    /// The cell is its target's, by an answer: what that host lost since, the cell lost too.
    fn note_handed_over(&mut self, idx: usize, plan: PendingHandover) -> Result<()> {
        let since = self.crashed_since(plan.dst, plan.dst_mark);
        ensure_told(
            !plan.said_stayed && plan.taken != TakenBeside::Landed,
            &plan,
            "told moved, after it was told otherwise",
        )?;
        self.finish_handover_source(&plan)?;
        let cell = &mut self.model.cells[idx];
        if plan.is_eph {
            cell.ephemeral_handed_over(plan.dst, plan.target_inc);
            if since.is_some() {
                // It was bound to the boot that ended.
                cell.lost_with_its_disk();
                self.report.milestone("ephemeral_lost_with_its_disk");
            } else {
                self.report.milestone(if self.healed {
                    "healed_cell_moved"
                } else {
                    "ephemeral_handed_over"
                });
            }
        } else {
            cell.handed_over(plan.dst, plan.target_token, since);
            cell.head_durable = true;
            self.report.milestone("handover_committed");
        }
        self.last_plan = Some(plan);
        Ok(())
    }

    /// Closes the cell on its source and has it offered to the target. Refused, its source may have
    /// closed it all the same, so the plan is ended before this fails.
    fn start_handover(
        &mut self,
        idx: usize,
        mut plan: PendingHandover,
    ) -> Result<std::result::Result<PendingHandover, Outcome>> {
        if self.open_guests.contains_key(&plan.cell_id) {
            // Failed, the plan names no commit, as MadSim's does.
            if !plan.is_eph
                && let Ok(q) = self.call_host(plan.src, &plan.base_req("quiesce"))
                && is_ok(&q)
            {
                plan.committed = q.get("committed").and_then(Value::as_u64).unwrap_or(0);
                plan.writer_epoch = q.get("writer_epoch").and_then(Value::as_u64).unwrap_or(0);
            }
            self.close_open_guest_for_cell(plan.cell_id);
        }
        self.model.cells[idx].begins_to_move();
        match self.call_host(plan.src, &plan.base_req("start")) {
            Ok(resp) if is_ok(&resp) => {
                plan.note_offer(&resp)?;
                Ok(Ok(plan))
            }
            Ok(_) => Ok(Err(self.settle_failed_handover(idx, plan, true)?)),
            Err(_) => Ok(Err(self.settle_failed_handover(idx, plan, false)?)),
        }
    }

    /// Learns where the cell is from what its target answered, or else from an abort.
    fn settle_received(
        &mut self,
        idx: usize,
        plan: PendingHandover,
        received: Result<Value>,
    ) -> Result<Outcome> {
        let answered = match received {
            Ok(resp) if is_ok(&resp) => {
                self.note_handed_over(idx, plan)?;
                return Ok(Outcome::Done);
            }
            Ok(resp) => !is_unanswered(&resp),
            Err(_) => false,
        };
        match plan.taken {
            TakenBeside::No => self.settle_failed_handover(idx, plan, answered),
            TakenBeside::Landed => {
                ensure_told(!plan.said_moved, &plan, "told moved, and was taken instead")?;
                let since = self.crashed_since(plan.dst, plan.dst_mark);
                let cell = &mut self.model.cells[idx];
                cell.taken_beside(plan.dst, plan.target_token, since);
                cell.head_durable = true;
                self.last_plan = Some(plan);
                Ok(Outcome::Done)
            }
            TakenBeside::Unsure => {
                // Either host may have it: a later take says.
                let cell = &mut self.model.cells[idx];
                cell.moving = None;
                cell.settle_crash();
                cell.demote_ordered_to_unsure();
                cell.contested = true;
                Ok(Outcome::GaveUp)
            }
        }
    }

    fn op_handover_cell(
        &mut self,
        target_cell: Option<usize>,
        target_host: u8,
        action: HandoverAction,
        with_others: bool,
        beside: Beside,
    ) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        let src = self.model.cells[idx].owner;
        let dst = self.pick_other_host(src, target_host);
        if self.is_host_down(src)
            || self.is_host_down(dst)
            || (self.model.cells[idx].needs_reopen && !self.model.cells[idx].is_ephemeral())
            || self.model.cells[idx].is_moving()
        {
            return Ok(Outcome::Skipped);
        }

        // When `with_others` is set, move up to 3 other eligible cells of the same tenant from
        // `src` to `dst` concurrently alongside the primary cell (`cells_moved_together`).
        if with_others {
            let tenant = self.model.cells[idx].tenant;
            let mut others = Vec::new();
            for (i, c) in self.model.cells.iter().enumerate() {
                if i != idx
                    && !c.deleted
                    && c.owner == src
                    && c.tenant == tenant
                    && !c.needs_reopen
                    && c.surely_its_owners()
                    && c.crash.is_none()
                    && others.len() < 3
                {
                    others.push(i);
                }
            }
            if !others.is_empty() {
                return self.hand_over_beside_others(idx, &others, src, dst, action, beside);
            }
        }

        self.handover_one_cell(idx, src, dst, action, beside)
    }

    /// Hands `others` over by plans of their own, under way while cell `idx`'s hand-over, and what
    /// happens `beside` it, goes on.
    fn hand_over_beside_others(
        &mut self,
        idx: usize,
        others: &[usize],
        src: u8,
        dst: u8,
        action: HandoverAction,
        beside: Beside,
    ) -> Result<Outcome> {
        let mut under_way: Vec<(usize, PendingHandover)> = Vec::new();
        for &i in others {
            let Some(plan) = self.plan_handover(i, src, dst)? else { continue };
            if let Ok(plan) = self.start_handover(i, plan)? {
                under_way.push((i, plan));
            }
        }
        let (_, dst_ip) = self.host_info(dst);
        let (outcome, answers) = std::thread::scope(|scope| {
            let receiving: Vec<_> = under_way
                .iter()
                .map(|(_, plan)| {
                    let req = plan.base_req("receive");
                    scope.spawn(move || agent_call(dst_ip, &req, Duration::from_secs(6)))
                })
                .collect();
            let outcome = self.handover_one_cell(idx, src, dst, action, beside);
            let answers: Vec<Result<Value>> = receiving
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|_| Err(anyhow!("receive thread panicked"))))
                .collect();
            (outcome, answers)
        });
        let outcome = outcome?;
        for ((i, plan), received) in under_way.into_iter().zip(answers) {
            self.settle_received(i, plan, received)?;
        }
        let moved = |i: &usize| {
            let c = &self.model.cells[*i];
            !c.deleted && !c.is_moving() && c.owner == dst
        };
        if std::iter::once(&idx).chain(others).filter(|i| moved(i)).count() >= 2 {
            self.report.milestone("cells_moved_together");
        }
        Ok(outcome)
    }

    /// Plans a hand-over, once any copy that `dst` has of the cell from before is out of its way.
    /// `None` if it can't be asked for.
    fn plan_handover(&mut self, idx: usize, src: u8, dst: u8) -> Result<Option<PendingHandover>> {
        if !self.model.cells[idx].is_ephemeral() && !self.model.cells[idx].contested {
            match self.drop_copy(idx, dst) {
                Ok(()) => self.report.milestone("stale_copy_dropped"),
                // None there.
                Err(Some(_)) => {}
                // A `DropCell` unanswered must not be raced with a hand-over onto the same host.
                Err(None) => return Ok(None),
            }
        }
        self.build_handover_plan(idx, src, dst)
    }

    fn handover_one_cell(
        &mut self,
        idx: usize,
        src: u8,
        dst: u8,
        action: HandoverAction,
        beside: Beside,
    ) -> Result<Outcome> {
        let cell_id = self.model.cells[idx].cell;
        let Some(mut plan) = self.plan_handover(idx, src, dst)? else {
            return Ok(Outcome::GaveUp);
        };

        let do_precopy = matches!(
            action,
            HandoverAction::PreCopyAndCommit
                | HandoverAction::PreCopyAndCancel
                | HandoverAction::PreCopyAndLeave
        );
        if do_precopy {
            // Unanswered, it may be allowed all the same: the pre-copy says.
            if let Ok(refused) = self.call_host(src, &plan.base_req("allow"))
                && !is_ok(&refused)
            {
                return Ok(Outcome::Refused(0));
            }

            let (_, dst_ip) = self.host_info(dst);
            let pre_req = plan.base_req("pre-copy");
            // Run pre-copy on `dst` concurrently with a live guest write on `src` when possible
            // (`written_while_precopied`).
            let can_write_during = !self.model.cells[idx].block_image
                && !self.model.cells[idx].needs_reopen
                && self.model.cells[idx].public() == Publicness::No;
            let (pre_res, wrote_during) = if can_write_during {
                let (pre, wrote) = std::thread::scope(|scope| {
                    let h =
                        scope.spawn(move || agent_call(dst_ip, &pre_req, Duration::from_secs(6)));
                    let wrote = self.op_guest_write_commit(
                        Some(idx),
                        SimCommit::Ordered,
                        WriteSize::Block4K,
                        1,
                        (self.plan_seq & 0xff) as u8,
                    );
                    let pre = h.join().unwrap_or_else(|_| Err(anyhow!("pre-copy thread panicked")));
                    (pre, wrote)
                });
                (pre, matches!(wrote?, Outcome::Committed { .. }))
            } else {
                (agent_call(dst_ip, &pre_req, Duration::from_secs(6)), false)
            };
            let copied =
                matches!(&pre_res, Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true));
            if copied {
                if wrote_during {
                    self.report.milestone("written_while_precopied");
                }
                self.report.milestone("handover_precopied");
            }
            if action == HandoverAction::PreCopyAndLeave {
                if copied {
                    self.report.milestone("handover_precopy_left");
                }
                return Ok(Outcome::Done);
            }
            if action == HandoverAction::PreCopyAndCancel {
                let cancel_resp = match self.call_host(src, &plan.base_req("cancel")) {
                    Ok(v) => v,
                    Err(_) => return Ok(Outcome::GaveUp),
                };
                if cancel_resp.get("ok").and_then(Value::as_bool) == Some(true) {
                    self.report.milestone("handover_precopy_cancelled");
                    return Ok(Outcome::Done);
                }
                return Ok(Outcome::Refused(0));
            }
            // Written once it is copied, which the closed cell's copy is to have. Not copied ahead,
            // the hand-over copies it all.
            if can_write_during
                && matches!(
                    self.op_guest_write_commit(
                        Some(idx),
                        SimCommit::Ordered,
                        WriteSize::Block4K,
                        1,
                        (self.plan_seq.wrapping_add(7) & 0xff) as u8,
                    )?,
                    Outcome::Committed { .. }
                )
                && copied
            {
                self.report.milestone("handover_written_since_precopy");
            }
        }

        plan = match self.start_handover(idx, plan)? {
            Ok(plan) => plan,
            Err(ended) => return Ok(ended),
        };

        if action == HandoverAction::StartAndAbort {
            // Finished before its target has it, the source would lose the one copy of the cell.
            if let Ok(fin) = self.call_host(src, &plan.base_req("finish")) {
                let unsure = self.model.cells[idx].contested || self.model.cells[idx].maybe_deleted;
                sdk::always!(
                    !is_ok(&fin) || unsure,
                    "finished-never-received",
                    "host {src} finished cell {cell_id}'s hand-over, which no host received"
                );
                ensure!(
                    !is_ok(&fin) || unsure,
                    "host {src} finished cell {cell_id}'s hand-over, which no host received"
                );
                if errno_of(&fin) == "EBUSY" {
                    self.report.milestone("handover_finished_too_soon");
                }
            }
            self.settle_failed_handover(idx, plan, true)?;
            if self.model.cells[idx].is_moving() {
                return Ok(Outcome::GaveUp);
            }
            self.report.milestone("handover_aborted");
            return Ok(Outcome::Done);
        }

        // `receive` runs on `dst` while what `beside` says happens.
        let (_, dst_ip) = self.host_info(dst);
        let recv_req = plan.base_req("receive");
        let (disturbed, received) = std::thread::scope(|scope| {
            let receiving =
                scope.spawn(move || agent_call(dst_ip, &recv_req, Duration::from_secs(6)));
            if beside.after != 0 {
                std::thread::sleep(Duration::from_micros(250 << (beside.after % 12)));
            }
            let disturbed = self.apply_handover_disturbance(idx, &mut plan, beside.during);
            let received =
                receiving.join().unwrap_or_else(|_| Err(anyhow!("receive thread panicked")));
            (disturbed, received)
        });
        if disturbed? {
            self.report.milestone("hand_over_disturbed");
        }
        self.settle_received(idx, plan, received)
    }

    fn apply_handover_disturbance(
        &mut self,
        idx: usize,
        plan: &mut PendingHandover,
        during: During,
    ) -> Result<bool> {
        match during {
            During::Nothing | During::SourceDiskOut | During::TargetDiskOut => Ok(false),
            During::CrashSource => Ok(self.op_crash_host(plan.src, false, true)? == Outcome::Done),
            During::CrashTarget => Ok(self.op_crash_host(plan.dst, false, true)? == Outcome::Done),
            During::LoseSource => {
                // Keep the lost source's disk wiped and offline until resolved on destination
                // (`falsim-lost-source-handover-witness`: production pods never come back).
                Ok(self.op_crash_host(plan.src, true, false)? == Outcome::Done)
            }
            During::LoseTarget => Ok(self.op_crash_host(plan.dst, true, true)? == Outcome::Done),
            During::StopSource => self.stop_process(plan.src),
            During::StopTarget => self.stop_process(plan.dst),
            During::CutPeers => Ok(self
                .op_network_fault(NetFaultKind::Shifting { host_a: plan.src, host_b: plan.dst })?
                == Outcome::Done),
            During::Abort => {
                if let Ok(v) = self.call_host(plan.src, &plan.base_req("abort"))
                    && v.get("ok").and_then(Value::as_bool) == Some(true)
                {
                    if v.get("moved").and_then(Value::as_bool) == Some(true) {
                        plan.said_moved = true;
                        self.report.milestone("handover_moved_unanswered");
                    } else {
                        plan.said_stayed = true;
                        self.report.milestone("handover_taken_back");
                    }
                    self.report.milestone("hand_over_settled_by_abort");
                    return Ok(true);
                }
                Ok(false)
            }
            During::Again => {
                if let Ok(sr) = self.call_host(plan.src, &plan.base_req("start"))
                    && sr.get("ok").and_then(Value::as_bool) == Some(true)
                {
                    // Refused once the cell has moved: the first call says.
                    let again = self.call_host(plan.dst, &plan.base_req("receive"));
                    plan.said_moved |= matches!(&again, Ok(resp) if is_ok(resp));
                    return Ok(true);
                }
                Ok(false)
            }
            During::OpenOnSource => {
                // It gets the cell or an error, never a stale copy: read while its guest has it.
                if self.op_guest_read_verify(Some(idx))? == Outcome::Done {
                    self.report.milestone("offered_cell_opened_on_source");
                    return Ok(true);
                }
                Ok(!self.is_host_down(plan.src))
            }
            During::OpenOnTarget => {
                let open = json!({
                    "op": "OpenCell",
                    "tenant": plan.tenant,
                    "cell": plan.cell_id,
                    "keep_open": false,
                });
                // Held up perhaps, with a whole copy that is no cell's: its daemon stops then, and
                // the next one finds it.
                for stop_first in [false, true] {
                    if stop_first && !self.stop_process(plan.dst)? {
                        break;
                    }
                    for _ in 0..8 {
                        if let Ok(resp) = self.call_host(plan.dst, &open)
                            && is_ok(&resp)
                        {
                            plan.opened_on_target = true;
                            self.report.milestone("moved_cell_opened_on_target");
                            return Ok(true);
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
                Ok(!self.is_host_down(plan.dst))
            }
            During::DeleteOnSource => {
                if self.model.live_cell_indices().len() <= 1 {
                    return Ok(false);
                }
                match self.call_host(
                    plan.src,
                    &json!({
                        "op": "DeleteCell",
                        "tenant": plan.tenant,
                        "cell": plan.cell_id,
                        "close_first": true,
                        "drop_only": false,
                    }),
                ) {
                    Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true) => {
                        self.model.cells[idx].deletion_unsure();
                        self.told_deleted.insert(plan.cell_id);
                        self.report.milestone("deleted_while_handed_over");
                        Ok(true)
                    }
                    Ok(v) if v.get("errno").and_then(Value::as_str) == Some("EBUSY") => Ok(true),
                    Ok(_) => {
                        self.model.cells[idx].deletion_unsure();
                        Ok(true)
                    }
                    Err(_) => {
                        self.model.cells[idx].ending_unanswered(Ending::Delete);
                        Ok(false)
                    }
                }
            }
            During::TakeOnTarget => {
                if plan.is_eph {
                    return Ok(false);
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
                let take_req = json!({
                    "op": "CreateCell",
                    "tenant": plan.tenant,
                    "cell": plan.cell_id,
                    "capacity": self.model.cells[idx].capacity,
                    "token": plan.target_token,
                    "kind": kind_str,
                    "fsync": fsync_str,
                    "ephemeral": false,
                    "force_drop_wal": false,
                });
                let take = |exec: &Self| match exec.call_host(plan.dst, &take_req) {
                    Ok(resp) if is_ok(&resp) => TakenBeside::Landed,
                    // In the midst of its move, or there by it. A hold of its Peer WAL is `EBUSY`
                    // too, but only after the take claimed its token in the bucket.
                    Ok(resp)
                        if errno_of(&resp) == "EEXIST"
                            || code_of(&resp) == "AlreadyExists"
                            || (errno_of(&resp) == "EBUSY"
                                && !resp
                                    .get("error")
                                    .and_then(Value::as_str)
                                    .is_some_and(|e| e.contains("backup peer"))) =>
                    {
                        TakenBeside::No
                    }
                    Ok(_) | Err(_) => TakenBeside::Unsure,
                };
                let mut taken = take(self);
                if taken == TakenBeside::No && self.stop_process(plan.dst)? {
                    taken = take(self);
                }
                plan.taken = taken;
                if taken != TakenBeside::Landed {
                    return Ok(false);
                }
                // Its files are there from now on, for a crash to take.
                plan.dst_mark = self.crashes_of(plan.dst);
                self.report.milestone("taken_beside_its_hand_over");
                let late = self.call_host(plan.dst, &plan.base_req("receive"));
                plan.said_moved |= matches!(&late, Ok(resp) if is_ok(resp));
                if matches!(&late, Ok(resp) if errno_of(resp) == "ESTALE") {
                    self.report.milestone("move_of_a_taken_cell_refused");
                }
                Ok(true)
            }
            During::DecommissionTarget => {
                if !plan.is_eph || plan.target_inc == 0 {
                    return Ok(false);
                }
                let decom = self.call_host(
                    plan.src,
                    &json!({
                        "op": "DecommissionHost",
                        "incarnation": plan.target_inc,
                        "none_ok": true,
                    }),
                );
                if !matches!(decom, Ok(v) if is_ok(&v)) {
                    return Ok(false);
                }
                self.decommissioned_incarnations.insert(plan.target_inc);
                // The move under way may land yet. One asked for from now on never does.
                if let Ok(ab) = self.call_host(plan.src, &plan.base_req("abort"))
                    && is_ok(&ab)
                {
                    if ab.get("moved").and_then(Value::as_bool) == Some(true) {
                        plan.said_moved = true;
                    } else {
                        plan.said_stayed = true;
                        self.offer_to_decommissioned(plan)?;
                    }
                }
                self.op_crash_host(plan.dst, true, true)?;
                Ok(true)
            }
        }
    }

    /// Offers the cell of `settled` to its target again, decommissioned since, which must refuse it
    /// and leave it on its source.
    fn offer_to_decommissioned(&mut self, settled: &PendingHandover) -> Result<()> {
        let mut plan = settled.clone();
        plan.secret_hex = self.next_handover_secret_hex();
        // Not offered, nothing is asked of the target.
        let Ok(started) = self.call_host(plan.src, &plan.base_req("start")) else { return Ok(()) };
        if !is_ok(&started) {
            return Ok(());
        }
        plan.note_offer(&started)?;
        let received = self.call_host(plan.dst, &plan.base_req("receive"));
        let landed = matches!(&received, Ok(r) if is_ok(r));
        sdk::always!(
            !landed,
            "moved-to-decommissioned",
            "cell {} moved to host {}, decommissioned",
            plan.cell_id,
            plan.dst
        );
        ensure!(!landed, "cell {} moved to host {}, decommissioned", plan.cell_id, plan.dst);
        let aborted = self.call_host(plan.src, &plan.base_req("abort"));
        let stayed = matches!(&aborted, Ok(r)
            if is_ok(r) && r.get("moved").and_then(Value::as_bool) == Some(false));
        if received.is_ok() && stayed {
            self.report.milestone("move_to_decommissioned_refused");
        }
        Ok(())
    }

    fn settle_failed_handover(
        &mut self,
        idx: usize,
        pending: PendingHandover,
        was_refused: bool,
    ) -> Result<Outcome> {
        // When the source pod was permanently lost (or is currently down), resolve on `dst`
        // (`docs/operating.md` "A move cut short") rather than depending on `src` returning.
        let src_lost = self.crashes_of(pending.src).disk_losses != pending.src_mark.disk_losses;
        let abort_host =
            if src_lost || self.is_host_down(pending.src) { pending.dst } else { pending.src };
        let abort_resp = self.call_host(abort_host, &pending.base_req("abort"));
        match abort_resp {
            Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true) => {
                if v.get("moved").and_then(Value::as_bool) == Some(true) {
                    self.report.milestone("handover_moved_unanswered");
                    self.note_handed_over(idx, pending)?;
                    Ok(Outcome::Done)
                } else {
                    self.report.milestone("handover_taken_back");
                    ensure_told(!pending.said_moved, &pending, "told to stay, after it moved")?;
                    sdk::always!(
                        !pending.opened_on_target,
                        "opened-where-it-is-not",
                        "cell {} opened on host {}, which it was not moved to",
                        pending.cell_id,
                        pending.dst
                    );
                    ensure!(
                        !pending.opened_on_target,
                        "cell {} opened on host {}, which it was not moved to",
                        pending.cell_id,
                        pending.dst
                    );
                    let dst_lost =
                        self.crashed_since(pending.dst, pending.dst_mark) == Some(Crash::DiskLost);
                    self.model.cells[idx].moving = None;
                    self.model.cells[idx].settle_crash();
                    if pending.is_eph
                        && self.crashed_since(pending.src, pending.src_mark).is_some()
                        && !self.model.cells[idx].deleted
                    {
                        // It is bound to the boot that ended, its disk kept or not.
                        self.model.cells[idx].lost_with_its_disk();
                        self.report.milestone("ephemeral_lost_with_its_disk");
                    }
                    if pending.is_eph && dst_lost && !self.model.cells[idx].deleted {
                        self.report.milestone("ephemeral_kept_from_a_replaced_host");
                    }
                    self.last_plan = Some(pending);
                    Ok(if was_refused { Outcome::Refused(0) } else { Outcome::GaveUp })
                }
            }
            Ok(v)
                if v.get("code").and_then(Value::as_str) == Some("NotFound")
                    && self.model.cells[idx].maybe_deleted =>
            {
                self.model.cells[idx].moving = None;
                self.model.cells[idx].deleted = true;
                Ok(Outcome::Done)
            }
            Ok(_) | Err(_) => {
                // Keep `moving` live and settle via `abort` on `src` once healed.
                self.model.cells[idx].contested = true;
                self.pending_handovers.insert(pending.cell_id, pending);
                Ok(if was_refused { Outcome::Refused(0) } else { Outcome::GaveUp })
            }
        }
    }

    fn op_drain_host(&mut self, host: u8, restart_after: bool, lose_disk: bool) -> Result<Outcome> {
        let h = self.pick_host(host);
        if self.is_host_down(h) {
            return Ok(Outcome::Skipped);
        }
        let (name, ip) = {
            let (n, ip) = self.host_info(h);
            (n.to_owned(), ip)
        };
        let draining_backup = self
            .model
            .cells
            .iter()
            .any(|c| !c.deleted && c.is_wal() && c.wal.attached_backup == Some(h));
        if draining_backup {
            for c in &mut self.model.cells {
                if !c.deleted && c.is_wal() && c.wal.attached_backup == Some(h) {
                    c.wal.phase = WalPhase::BackupDraining;
                }
            }
            self.report.milestone("wal_backup_draining");
        }
        let to_remove: Vec<u64> = self
            .open_guests
            .iter()
            .filter_map(|(&cid, &owner)| (owner == h).then_some(cid))
            .collect();
        for cid in to_remove {
            self.open_guests.remove(&cid);
        }
        self.live_readers.retain(|r| r.meta.host != h);
        for c in &mut self.model.cells {
            if c.owner == h {
                c.guest_open = false;
            }
        }
        let old_boot = self.host_boots.get(&h).copied().filter(|&b| b != 0);
        let eph_inc = self.host_incarnations.get(&h).copied().unwrap_or(0);
        let resp = match agent_call(
            ip,
            &json!({ "op": "DrainHost", "wipe_disk": lose_disk, "timeout_ms": 8000 }),
            Duration::from_secs(10),
        ) {
            Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true) => v,
            Ok(_) | Err(_) => {
                // Only model a crash/incarnation loss if the daemon actually died or rebooted.
                let cur_boot = fetch_host_boot_id(ip);
                if old_boot.is_some() && cur_boot == old_boot {
                    return Ok(Outcome::GaveUp);
                }
                if let Some(b) = old_boot
                    && cur_boot.is_some()
                    && cur_boot != old_boot
                {
                    self.lost_wal_incarnations.insert(RawWalId::Boot(b));
                    self.note_host_crash(h, Crash::PowerLost, eph_inc);
                    self.model.on_host_restart(h);
                    self.refresh_host_identities(h)?;
                } else if wait_host_healthy(&name, ip, 30).is_ok() {
                    let post_boot = fetch_host_boot_id(ip);
                    if let (Some(old_b), Some(new_b)) = (old_boot, post_boot)
                        && new_b != old_b
                    {
                        self.lost_wal_incarnations.insert(RawWalId::Boot(old_b));
                        self.note_host_crash(h, Crash::PowerLost, eph_inc);
                        self.model.on_host_restart(h);
                        self.refresh_host_identities(h)?;
                    }
                }
                return Ok(Outcome::GaveUp);
            }
        };
        if let Some(inc) = resp.get("drained_incarnation").and_then(Value::as_u64)
            && inc != 0
        {
            self.lost_incarnations.insert(inc);
        }
        let pid = resp.get("pid").and_then(Value::as_u64);
        let exit_record = pid.and_then(|p| wait_drain_exit_record(ip, p, Duration::from_secs(4)));
        let clean_exit = matches!(exit_record, Some((0, wiped)) if !lose_disk || wiped);
        if clean_exit {
            if let Some(b) = old_boot {
                self.lost_wal_incarnations.insert(RawWalId::Boot(b));
            }
            if self.model.on_host_drained(h) {
                self.report.milestone("unopened_cell_host_drained");
            }
            let crash = if lose_disk { Crash::DiskLost } else { Crash::Stopped };
            if crash == Crash::DiskLost {
                self.report.milestone("host_drained_disk_lost");
            }
            self.note_host_crash(h, crash, eph_inc);
            if restart_after {
                wait_host_healthy(&name, ip, 120)?;
                self.model.on_host_restart(h);
                self.refresh_host_identities(h)?;
            } else {
                // Wipe (if requested) already completed before `/tmp/cladefsd-exit.{pid}` was
                // published; now stop the VM until `RestartHost` or final heal.
                sim::call("crash", json!({ "node": name }))?;
                self.down_hosts.insert(h);
            }
            Ok(Outcome::Done)
        } else {
            // Non-zero exit or missing completion record: do NOT promote local commits to cold
            // and do NOT return `Outcome::Done`.
            if exit_record.is_some() {
                if let Some(b) = old_boot {
                    self.lost_wal_incarnations.insert(RawWalId::Boot(b));
                }
                self.note_host_crash(h, Crash::PowerLost, eph_inc);
                if restart_after {
                    let _ = wait_host_healthy(&name, ip, 120);
                    self.model.on_host_restart(h);
                    self.refresh_host_identities(h)?;
                } else {
                    sim::call("crash", json!({ "node": name }))?;
                    self.down_hosts.insert(h);
                }
                return Ok(Outcome::Refused(0));
            }
            Ok(Outcome::GaveUp)
        }
    }

    fn op_declare_wal_lost(&mut self, target_cell: Option<usize>) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        if !self.model.cells[idx].is_wal() {
            return Ok(Outcome::Skipped);
        }
        let cell_id = self.model.cells[idx].cell;
        if self.refresh_all_peer_wal_attachments().is_err() {
            return Ok(Outcome::GaveUp);
        }
        let Some(&(backup_host, backup_inc)) = self.wal_attach_cells.get(&cell_id) else {
            return Ok(Outcome::Skipped);
        };
        if !self.is_host_down(backup_host) && !self.lost_wal_incarnations.contains(&backup_inc) {
            return Ok(Outcome::Skipped);
        }
        let cli_id = backup_inc.display_cli();
        let mut extra = Vec::new();
        if self.trace_collector.is_some() {
            extra.push(("CLADEFS_PEER_WAL_TRACE_ADDR", TRACE_COLLECTOR_ADDR));
        }
        let (rc, _out) = driver_run_bin(
            "/app/bin/cladefsctl",
            &["declare-wal-lost", "s3://cladefs", &cli_id, "falsim-model-declare"],
            &extra,
        )?;
        if rc == 0 {
            let affected_cells: Vec<u64> = self
                .wal_attach_cells
                .iter()
                .filter_map(|(&cid, &(_, inc))| (inc == backup_inc).then_some(cid))
                .collect();
            for c in &mut self.model.cells {
                if !c.deleted && c.is_wal() && affected_cells.contains(&c.cell) {
                    c.backup_declared_lost();
                    c.wal.phase = WalPhase::DeclaredLost;
                }
            }
            self.report.milestone("wal_declared_lost");
            Ok(Outcome::Done)
        } else {
            Ok(Outcome::GaveUp)
        }
    }

    fn zone_of(&self, host: u8) -> &'static str {
        match host {
            1 => "az-a",
            2 => "az-b",
            _ if self.alternating_zones => "az-a",
            _ => "az-c",
        }
    }

    /// Tells `host` of the hosts in `peer_mask`, and itself, each with its zone.
    fn send_peers(&self, host: u8, peer_mask: u8) -> Result<Value> {
        let mut peers = Vec::new();
        for other in 1..=self.host_count() {
            if (peer_mask & (1 << (other - 1))) != 0 || other == host {
                let (_, ip) = self.host_info(other);
                let zone = self.zone_of(other);
                peers.push(json!({ "address": format!("{ip}:7000"), "zone": zone }));
            }
        }
        self.call_host(host, &json!({ "op": "SetScopedPeers", "peers": peers }))
    }

    /// Sends a daemon that just started the peers, as its control plane must
    /// (`docs/operating.md`): those in its configuration have no zones to choose a backup by.
    fn send_zones(&self, host: u8) -> Result<()> {
        if !self.alternating_zones {
            return Ok(());
        }
        let mut last = String::new();
        for _ in 0..HEAL_ATTEMPTS {
            match self.send_peers(host, u8::MAX) {
                Ok(resp) if is_ok(&resp) => return Ok(()),
                Ok(resp) => last = resp.to_string(),
                Err(err) => last = err.to_string(),
            }
            std::thread::sleep(HEAL_AGAIN_AFTER);
        }
        bail!("host {host} takes no peers: {last}");
    }

    fn op_set_peers(&mut self, host: u8, peer_mask: u8) -> Result<Outcome> {
        let h = self.pick_host(host);
        if self.is_host_down(h) {
            return Ok(Outcome::Skipped);
        }
        match self.send_peers(h, peer_mask) {
            Ok(resp) if is_ok(&resp) => Ok(Outcome::Done),
            Ok(_) => Ok(Outcome::Refused(0)),
            Err(_) => Ok(Outcome::GaveUp),
        }
    }

    fn op_disk_governance(&mut self, host: u8, action: DiskGovAction) -> Result<Outcome> {
        let h = self.pick_host(host);
        if self.is_host_down(h) {
            return Ok(Outcome::Skipped);
        }
        let (_, ip) = self.host_info(h);
        if action == DiskGovAction::ListOnly {
            return match chaos_agent_exec(
                ip,
                4000,
                "CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl disks --json",
            ) {
                Ok((Some(0), _)) => Ok(Outcome::Done),
                Ok((Some(_), _)) => Ok(Outcome::Refused(0)),
                Ok((None, _)) | Err(_) => Ok(Outcome::GaveUp),
            };
        }
        let target_disk = if self.jbod { "disk-1" } else { "disk-0" };
        let req = match action {
            DiskGovAction::CapAndClear => json!({
                "op": "SetDiskGovernance",
                "disk_id": "disk-0",
                "clear_cap": true,
            }),
            DiskGovAction::SetDrain => {
                self.disk_gov_dirty_hosts.insert(h);
                json!({
                    "op": "SetDiskGovernance",
                    "disk_id": target_disk,
                    "placement": "drain",
                })
            }
            DiskGovAction::SetReadWrite => json!({
                "op": "SetDiskGovernance",
                "disk_id": target_disk,
                "placement": "read_write",
            }),
            DiskGovAction::ListOnly => unreachable!("handled above"),
        };
        match self.call_host(h, &req) {
            Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true) => {
                if action == DiskGovAction::SetReadWrite {
                    self.disk_gov_dirty_hosts.remove(&h);
                }
                Ok(Outcome::Done)
            }
            Ok(_) => Ok(Outcome::Refused(0)),
            Err(_) => Ok(Outcome::GaveUp),
        }
    }

    fn op_governor_pressure(&mut self, host: u8, action: PressureAction) -> Result<Outcome> {
        let h = self.pick_host(host);
        if self.is_host_down(h) {
            return Ok(Outcome::Skipped);
        }
        let (_, ip) = self.host_info(h);
        match action {
            PressureAction::ShrinkMemory => {
                match self
                    .call_host(h, &json!({ "op": "ShrinkMemory", "target_bytes": 4 * 1024 * 1024 }))
                {
                    Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true) => {
                        Ok(Outcome::Done)
                    }
                    Ok(_) => Ok(Outcome::Refused(0)),
                    Err(_) => Ok(Outcome::GaveUp),
                }
            }
            PressureAction::TightMemory { mib } => {
                self.governor_dirty_hosts.insert(h);
                let bytes = u64::from(mib.max(16)) << 20;
                let cmd = format!("CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl memory-limit {bytes}");
                match chaos_agent_exec(ip, 4000, &cmd) {
                    Ok((Some(0), _)) => Ok(Outcome::Done),
                    Ok((Some(_), _)) => Ok(Outcome::Refused(0)),
                    Ok((None, _)) | Err(_) => Ok(Outcome::GaveUp),
                }
            }
            PressureAction::TightDisk { mib } => {
                self.governor_dirty_hosts.insert(h);
                let bytes = u64::from(mib.max(32)) << 20;
                let cmd = format!("CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl disk-limit {bytes}");
                match chaos_agent_exec(ip, 4000, &cmd) {
                    Ok((Some(0), _)) => Ok(Outcome::Done),
                    Ok((Some(_), _)) => Ok(Outcome::Refused(0)),
                    Ok((None, _)) | Err(_) => Ok(Outcome::GaveUp),
                }
            }
            PressureAction::WeightsAndInFlight => {
                self.governor_dirty_hosts.insert(h);
                let cmd = "CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl memory-weight 1 2 && \
                           CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl disk-weight 1 2 && \
                           CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl in-flight 67108864";
                match chaos_agent_exec(ip, 4000, cmd) {
                    Ok((Some(0), _)) => Ok(Outcome::Done),
                    Ok((Some(_), _)) => Ok(Outcome::Refused(0)),
                    Ok((None, _)) | Err(_) => Ok(Outcome::GaveUp),
                }
            }
            PressureAction::LiftAll => {
                let cmd = "CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl memory-limit none && \
                           CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl disk-limit none";
                match chaos_agent_exec(ip, 4000, cmd) {
                    Ok((Some(0), _)) => {
                        self.governor_dirty_hosts.remove(&h);
                        Ok(Outcome::Done)
                    }
                    Ok((Some(_), _)) => Ok(Outcome::Refused(0)),
                    Ok((None, _)) | Err(_) => Ok(Outcome::GaveUp),
                }
            }
        }
    }

    fn op_tenant_control(&mut self, host: u8, tenant: u8, grant: bool) -> Result<Outcome> {
        let h = self.pick_host(host);
        if self.is_host_down(h) {
            return Ok(Outcome::Skipped);
        }
        let (_, ip) = self.host_info(h);
        let tid = base32_id::Short(u64::from((tenant % 2) + 1));
        let sub = if grant { "grant" } else { "revoke" };
        let cmd = format!("CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl {sub} {tid}");
        match chaos_agent_exec(ip, 4000, &cmd) {
            Ok((Some(0), _)) => Ok(Outcome::Done),
            Ok((Some(_), _)) => Ok(Outcome::Refused(0)),
            Ok((None, _)) | Err(_) => Ok(Outcome::GaveUp),
        }
    }

    fn op_inspect_host(&mut self, host: u8) -> Result<Outcome> {
        let h = self.pick_host(host);
        if self.is_host_down(h) {
            return Ok(Outcome::Skipped);
        }
        let (_, ip) = self.host_info(h);
        let cmd = "CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl cells --json >/dev/null && \
                   CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl counters --json >/dev/null && \
                   CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl stats --leave-out vms --json >/dev/null && \
                   CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl tenant-disk --json >/dev/null && \
                   CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl ephemeral-hosts >/dev/null";
        match chaos_agent_exec(ip, 5000, cmd) {
            Ok((Some(0), _)) => Ok(Outcome::Done),
            Ok((Some(_), _)) => Ok(Outcome::Refused(0)),
            Ok((None, _)) | Err(_) => Ok(Outcome::GaveUp),
        }
    }

    fn op_shred_cell(&mut self, target_cell: Option<usize>) -> Result<Outcome> {
        let Some(idx) = target_cell else { return Ok(Outcome::Skipped) };
        if self.model.cells[idx].is_ephemeral()
            || self.model.cells[idx].is_moving()
            || self.model.live_cell_indices().len() <= 1
        {
            return Ok(Outcome::Skipped);
        }
        let owner = self.model.cells[idx].owner;
        if self.is_host_down(owner) {
            return Ok(Outcome::Skipped);
        }
        let cell_id = self.model.cells[idx].cell;
        let tenant = self.model.cells[idx].tenant;
        self.close_open_guest_for_cell(cell_id);
        let (_, ip) = self.host_info(owner);
        let id_str = cell_b32(tenant, cell_id);
        let cmd = format!("CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl shred-cell {id_str}");
        match chaos_agent_exec_checked(ip, 5000, &cmd) {
            ExecResult::Completed(Some(0), _) => {
                let c = &mut self.model.cells[idx];
                c.deleted = true;
                c.shredded = true;
                c.shredded_by = Some(owner);
                for other in &mut self.model.cells {
                    other.forget_extents_of(cell_id);
                }
                self.forget_shredded_readers(cell_id);
                self.report.milestone("cell_shredded");
                Ok(Outcome::Done)
            }
            ExecResult::Completed(Some(_), out) => {
                let lower = out.to_ascii_lowercase();
                let definite_refusal = lower.contains("busy")
                    || lower.contains("in use")
                    || lower.contains("open")
                    || lower.contains("not found")
                    || lower.contains("no such")
                    || lower.contains("invalid")
                    || lower.contains("failed_precondition");
                if !definite_refusal {
                    self.model.cells[idx].shred_unsure = true;
                    self.model.cells[idx].deletion_unsure();
                    for other in &mut self.model.cells {
                        other.forget_extents_of(cell_id);
                    }
                    self.forget_shredded_readers(cell_id);
                }
                Ok(Outcome::Refused(0))
            }
            ExecResult::NotSent(_) => {
                // Connection failed before `EXEC` was transmitted: shred-cell never ran.
                Ok(Outcome::GaveUp)
            }
            ExecResult::Completed(None, _) | ExecResult::Ambiguous(_) => {
                self.model.cells[idx].shred_unsure = true;
                self.model.cells[idx].ending_unanswered(Ending::Shred);
                for other in &mut self.model.cells {
                    other.forget_extents_of(cell_id);
                }
                self.forget_shredded_readers(cell_id);
                Ok(Outcome::GaveUp)
            }
        }
    }

    fn op_forget_tenant_keys(&mut self, host: u8, tenant: u8) -> Result<Outcome> {
        let h = self.pick_host(host);
        if self.is_host_down(h) {
            return Ok(Outcome::Skipped);
        }
        let tid = u64::from(tenant % 2);
        let (_, ip) = self.host_info(h);
        let cmd = format!(
            "CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl forget-tenant-keys {}",
            base32_id::Short(tid)
        );
        match chaos_agent_exec(ip, 4000, &cmd) {
            Ok((Some(0), _)) => {
                let to_close: Vec<u64> = self
                    .model
                    .cells
                    .iter()
                    .filter(|c| !c.deleted && c.owner == h && c.tenant == tid)
                    .map(|c| c.cell)
                    .collect();
                for cid in to_close {
                    self.close_open_guest_for_cell(cid);
                }
                let mut kept = Vec::with_capacity(self.live_readers.len());
                for lr in std::mem::take(&mut self.live_readers) {
                    if lr.meta.host == h && lr.meta.tenant == tid {
                        // Best-effort close of invalidated pinned reader after key eviction.
                        let _ = self.call_host(
                            h,
                            &json!({ "op": "ModelCloseVersionReader", "reader_id": lr.reader_id }),
                        );
                    } else {
                        kept.push(lr);
                    }
                }
                self.live_readers = kept;
                self.model.readers.retain(|r| !(r.host == h && r.tenant == tid));
                Ok(Outcome::Done)
            }
            Ok((Some(_), _)) => Ok(Outcome::Refused(0)),
            Ok((None, _)) | Err(_) => Ok(Outcome::GaveUp),
        }
    }

    fn op_collect_pass(
        &mut self,
        target_cell: Option<usize>,
        one_cell: bool,
        kill_midway: bool,
    ) -> Result<Outcome> {
        let cell_arg = match (one_cell, target_cell) {
            (false, _) => None,
            (true, None) => return Ok(Outcome::Skipped),
            (true, Some(idx)) => {
                let c = &self.model.cells[idx];
                if c.is_ephemeral() {
                    return Ok(Outcome::Skipped);
                }
                Some(cell_b32(c.tenant, c.cell))
            }
        };
        let mut args = vec!["s3://cladefs", "--lease", "2"];
        if let Some(ref cid) = cell_arg {
            args.push("--cell");
            args.push(cid.as_str());
        }
        if kill_midway {
            let mut cmd = Command::new("/app/bin/cladefs-gc");
            cmd.args(&args)
                .env("CLADEFS_FALSIM_NO_SANCOV", "1")
                .env("AWS_ACCESS_KEY_ID", "cladefstest")
                .env("AWS_SECRET_ACCESS_KEY", "cladefstestsecret")
                .env("AWS_REGION", "us-east-1")
                .env("AWS_DEFAULT_REGION", "us-east-1")
                .env("AWS_ENDPOINT", "http://10.0.0.1:9000")
                .env("AWS_ALLOW_HTTP", "true")
                .env("SSL_CERT_FILE", "/app/peer-tls/ca.crt")
                .env(
                    "CLADEFS_MASTER_KEY",
                    "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20",
                );
            let mut child = cmd.spawn().context("spawning cladefs-gc for kill_midway")?;
            std::thread::sleep(Duration::from_millis(40));
            if child.try_wait()?.is_none() {
                // Intentionally terminate the collector mid-pass; ignore AlreadyExited races.
                let _ = child.kill();
                let _ = child.wait();
                self.report.milestone("collector_killed_midway");
                return Ok(Outcome::Done);
            }
            let status = child.wait()?;
            if status.success() {
                self.report.milestone(if one_cell {
                    "collector_cell_pass"
                } else {
                    "collector_pass"
                });
                return Ok(Outcome::Done);
            }
            return Ok(Outcome::GaveUp);
        }
        let (rc, _out) = driver_run_bin("/app/bin/cladefs-gc", &args, &[])?;
        if rc == 0 {
            self.report.milestone(if one_cell { "collector_cell_pass" } else { "collector_pass" });
            Ok(Outcome::Done)
        } else {
            Ok(Outcome::GaveUp)
        }
    }

    /// What `host` says of cell `idx`, just placed there by a daemon that just started. Asked again
    /// when it gives no answer, or `ESTALE`: its first `StatCell` waits for a take that its own hold
    /// keeps from ending, for 6.4 s (`wsi_PW4RiUM-er1HHoKP`), which `stat_after_restart_needs_fix`
    /// shows. A daemon that never answers is described as it is then.
    fn stat_reopened(&self, host: u8, idx: usize) -> Result<Value> {
        let cell = &self.model.cells[idx];
        let req = json!({ "op": "StatCell", "tenant": cell.tenant, "cell": cell.cell });
        if self.stat_at_once {
            let said = self.call_host(host, &req);
            let answered = matches!(&said, Ok(resp) if is_ok(resp));
            sdk::always!(
                answered,
                "stat-waits-for-its-own-hold",
                "host {host}'s first StatCell of cell {} once reopened: {said:?}",
                cell.cell
            );
            return said;
        }
        let asked = Instant::now();
        let mut last = String::new();
        while asked.elapsed() < Duration::from_secs(20) {
            match self.call_host(host, &req) {
                Ok(resp) if is_ok(&resp) => return Ok(resp),
                Ok(resp) => last = resp.to_string(),
                Err(err) => last = err.to_string(),
            }
            std::thread::sleep(HEAL_AGAIN_AFTER);
        }
        let (_, ip) = self.host_info(host);
        let describe = "CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl cells --json; \
                        tail -n 12 /tmp/logs/cladefsd.log";
        let state = chaos_agent_exec(ip, 4000, describe);
        bail!("host {host} says nothing of cell {} once reopened: {last}; {state:?}", cell.cell);
    }

    /// Real-VM reopen equivalence check for persistent `at_rest` cells on `host`:
    /// snapshots `StatCell` + every readable extent, stops & restarts `cladefsd` cleanly on the
    /// same ext4 disk (`Crash::Stopped` via `StopDaemon`), and verifies the freshly reopened daemon
    /// reports identical capacities and bit-for-bit extents.
    fn op_check_reopen_equivalence(&mut self, host: u8) -> Result<Outcome> {
        let h = self.pick_host(host);
        if self.is_host_down(h) || !self.fault_free(h) {
            return Ok(Outcome::Skipped);
        }
        // Stopping `cladefsd` ends its ephemeral boot ID; skip if `h` owns any live ephemeral or
        // moving cell.
        let has_unsafe = self.model.cells.iter().any(|c| {
            !c.deleted && c.owner == h && (c.is_ephemeral() || c.is_moving() || c.contested)
        });
        if has_unsafe {
            return Ok(Outcome::Skipped);
        }
        let targets: Vec<usize> = self
            .model
            .cells
            .iter()
            .enumerate()
            .filter_map(|(i, c)| {
                (!c.deleted
                    && !c.maybe_deleted
                    && !c.needs_reopen
                    && !c.block_image
                    && c.owner == h
                    && c.at_rest
                    && c.public() == Publicness::No
                    && !c.durable.is_empty())
                .then_some(i)
            })
            .collect();
        if targets.is_empty() {
            return Ok(Outcome::Skipped);
        }

        // Snapshot live state (capacity + extents) before restarting `cladefsd`.
        let mut pre_stats: BTreeMap<usize, u64> = BTreeMap::new();
        for &idx in &targets {
            let resp = match self.call_host(
                h,
                &json!({
                    "op": "StatCell",
                    "tenant": self.model.cells[idx].tenant,
                    "cell": self.model.cells[idx].cell,
                }),
            ) {
                Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true) => v,
                _ => return Ok(Outcome::GaveUp),
            };
            let cap = resp
                .get("capacity")
                .and_then(Value::as_u64)
                .context("StatCell missing capacity before reopening")?;
            pre_stats.insert(idx, cap);
            if self.op_guest_read_verify(Some(idx))? != Outcome::Done {
                return Ok(Outcome::GaveUp);
            }
        }

        if !self.stop_process(h)? {
            return Ok(Outcome::GaveUp);
        }

        // Re-take & verify every `at_rest` cell on the freshly booted daemon against pre-restart
        // snapshot and the independent model.
        for &idx in &targets {
            ensure!(
                self.op_take_cell(Some(idx), h, false)? == Outcome::Done,
                "reopen equivalence: TakeCell failed on host {h} for cell {}",
                self.model.cells[idx].cell
            );
            let stat = self.stat_reopened(h, idx)?;
            let post_cap = stat
                .get("capacity")
                .and_then(Value::as_u64)
                .with_context(|| format!("StatCell missing capacity once reopened: {stat}"))?;
            let want_cap = pre_stats[&idx];
            sdk::always!(
                post_cap == want_cap,
                "reopen-equivalence-capacity",
                "reopen capacity mismatch on cell {}: pre={want_cap} post={post_cap}",
                self.model.cells[idx].cell
            );
            ensure!(
                post_cap == want_cap,
                "reopen capacity mismatch on cell {}: pre={want_cap} post={post_cap}",
                self.model.cells[idx].cell
            );
            ensure!(
                self.op_guest_read_verify(Some(idx))? == Outcome::Done,
                "reopen equivalence: read verify failed on host {h} for cell {}",
                self.model.cells[idx].cell
            );
        }
        // Not MadSim's `reopen_equivalence_checked`, which compares a second daemon, on a copy of
        // the same disk and bucket, with the one that has the cells open.
        self.report.milestone("reopened_after_restart");
        Ok(Outcome::Done)
    }

    fn op_disk_fault(
        &mut self,
        io_faults: bool,
        nvme_latency: bool,
        crash_cut: bool,
    ) -> Result<Outcome> {
        let host_names: Vec<String> = self.hosts.iter().map(|(n, _)| n.clone()).collect();
        let (read_us, write_us, flush_us, jitter_us) =
            if nvme_latency { (150u64, 300u64, 800u64, 100u64) } else { (20, 50, 200, 50) };
        let crash_ppm: u32 = if crash_cut || self.nemesis { 500_000 } else { 0 };
        for name in &host_names {
            // Keep `io_error_ppm = 0` so raw block-device write EIO never corrupts ext4's journal
            // across reboots; inject safe transient VirtIO-blk stalls when `io_faults` is armed.
            sim::call(
                "set_disk_faults",
                json!({
                    "node": name,
                    "faults": {
                        "read_latency_us": read_us,
                        "write_latency_us": write_us,
                        "flush_latency_us": flush_us,
                        "jitter_us": jitter_us,
                        "partial_flush_on_crash_ppm": crash_ppm,
                        "torn_write_on_crash_ppm": crash_ppm,
                        "io_error_ppm": 0,
                        "arm_after_mount": true,
                    }
                }),
            )?;
            if io_faults {
                // A stall, which ends by itself, puts the guest kernel's block layer under load.
                sim::call("stall_disk", json!({ "node": name, "duration_ms": 100 }))?;
            }
        }
        self.disk_faults = io_faults;
        self.nvme_latency = nvme_latency;
        if crash_cut {
            self.report.milestone("disk_crash_cuts_armed");
        }
        Ok(Outcome::Done)
    }

    fn op_ratchet_bucket(&mut self) -> Result<Outcome> {
        let (rc, _out) = driver_run_bin("/app/bin/cladefsctl", &["ratchet", "s3://cladefs"], &[])?;
        if rc == 0 {
            self.report.milestone("bucket_ratcheted");
            Ok(Outcome::Done)
        } else {
            Ok(Outcome::GaveUp)
        }
    }

    /// Waits for `host`, started again, to serve. One without a disk has to read the bucket to boot:
    /// while that is out of reach it stays down for the steps to come, and final healing starts it.
    fn await_restarted(&mut self, host: u8) -> Result<bool> {
        let (name, ip) = {
            let (n, ip) = self.host_info(host);
            (n.to_owned(), ip)
        };
        if self.bucket_fault == BucketFaultLevel::BlackHole {
            if wait_host_healthy(&name, ip, 20).is_err() {
                self.down_hosts.insert(host);
                return Ok(false);
            }
        } else {
            wait_host_healthy(&name, ip, 120)?;
        }
        self.model.on_host_restart(host);
        self.refresh_host_identities(host)?;
        Ok(true)
    }

    fn op_crash_host(&mut self, host: u8, lose_disk: bool, restart_now: bool) -> Result<Outcome> {
        let h = self.pick_host(host);
        if self.is_host_down(h) {
            return Ok(Outcome::Skipped);
        }
        let name = self.host_info(h).0.to_owned();
        if let Some(&inc) = self.host_incarnations.get(&h)
            && inc != 0
        {
            self.lost_incarnations.insert(inc);
        }
        if let Some(&boot_id) = self.host_boots.get(&h)
            && boot_id != 0
        {
            self.lost_wal_incarnations.insert(RawWalId::Boot(boot_id));
        }
        let eph_inc = self.host_incarnations.get(&h).copied().unwrap_or(0);
        let to_remove: Vec<u64> = self
            .open_guests
            .iter()
            .filter_map(|(&cid, &owner)| (owner == h).then_some(cid))
            .collect();
        for cid in to_remove {
            self.open_guests.remove(&cid);
        }
        self.live_readers.retain(|r| r.meta.host != h);
        for c in &mut self.model.cells {
            if c.owner == h {
                c.guest_open = false;
            }
        }

        if let Some(c) = self.trace_collector.as_ref() {
            c.record_crash_host(h);
        }

        if lose_disk {
            sim::call("replace", json!({ "node": name }))?;
            self.note_host_crash(h, Crash::DiskLost, eph_inc);
            if restart_now {
                self.await_restarted(h)?;
            } else {
                sim::call("crash", json!({ "node": name }))?;
                self.down_hosts.insert(h);
            }
        } else {
            sim::call("crash", json!({ "node": name }))?;
            self.note_host_crash(h, Crash::PowerLost, eph_inc);
            if restart_now {
                sim::call("restart", json!({ "node": name }))?;
                self.await_restarted(h)?;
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
        let name = self.host_info(h).0.to_owned();
        sim::call("restart", json!({ "node": name }))?;
        self.down_hosts.remove(&h);
        Ok(if self.await_restarted(h)? { Outcome::Done } else { Outcome::GaveUp })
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
                // When tracing Peer WAL cells that have committed writes, wait briefly for backup
                // attachment (`LandAttachCas`) before cutting the bucket so ordered commits can
                // deterministically exercise `AckViaPeer` under S3 BlackHole.
                if let Some(collector) = self.trace_collector.as_ref() {
                    let wal_cells: Vec<(u64, u64)> = self
                        .model
                        .cells
                        .iter()
                        .filter(|c| !c.deleted && c.is_wal() && c.opened_by_owner)
                        .map(|c| (c.tenant, c.cell))
                        .collect();
                    for &(tenant, cid) in &wal_cells {
                        if !self.wal_attach_cells.contains_key(&cid) {
                            let _ = collector.wait_for(
                                self.trace_start_idx,
                                Duration::from_secs(4),
                                |ev| {
                                    ev.cell == Some((tenant, cid))
                                        && matches!(
                                            ev.kind,
                                            RawPeerWalEventKind::LandAttachCas { .. }
                                        )
                                },
                            );
                        }
                    }
                    for (tenant, cid) in wal_cells {
                        self.record_peer_wal_attachment(tenant, cid);
                    }
                }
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
                            "latency_us": 15_000,
                            "jitter_us": 10_000,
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
                            "latency_us": u64::from(latency_ms.max(2)) * 1_000,
                            "drop_ppm": drop_ppm,
                            "bidirectional": true,
                        }),
                    )?;
                }
                self.report.milestone("network_lossy");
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
        if self.disk_faults || self.nvme_latency {
            let _ = self.op_disk_fault(false, false, false)?;
        }

        // Resume and restart any host left paused or crashed (explicitly or by nemesis).
        for idx in 0..self.hosts.len() {
            let h = (idx + 1) as u8;
            let (name, ip) = {
                let (n, ip) = self.host_info(h);
                (n.to_owned(), ip)
            };
            // Best-effort resume in case the node was paused by an op or nemesis.
            let _ = sim::call("resume", json!({ "node": name }));
            let was_down = self.down_hosts.remove(&h);
            let quick_ok = !was_down
                && agent_call(ip, &json!({ "op": "Health" }), Duration::from_millis(500))
                    .ok()
                    .and_then(|v| v.get("ok").and_then(Value::as_bool))
                    == Some(true);
            if !quick_ok {
                // Best-effort restart if node was stopped/crashed.
                let _ = sim::call("restart", json!({ "node": name }));
                wait_host_healthy(&name, ip, 120)?;
                self.model.on_host_restart(h);
            }
            if self.nemesis && !was_down && !self.marked.is_empty() {
                let mut told = false;
                for _ in 0..HEAL_ATTEMPTS {
                    told = self.reconcile_host(h)?;
                    if told {
                        break;
                    }
                    std::thread::sleep(HEAL_AGAIN_AFTER);
                }
                ensure!(told, "host {h} tells neither its boot nor its disk, healed");
            }
            self.refresh_host_identities(h)?;
        }

        self.healed = true;
        // What a pinned reader was opened on must read back still. Nemesis may have restarted its
        // host unseen, which ends the reader.
        for lr in std::mem::take(&mut self.live_readers) {
            let (host, cell) = (lr.meta.host, lr.meta.cell_id);
            let served = self.verify_and_close_version_reader(lr, !self.nemesis)?;
            ensure!(
                served || self.nemesis,
                "healed host {host} no longer serves a pinned reader of cell {cell}"
            );
        }
        self.model.readers.clear();

        // Unconditionally drop all cached guest handles before final verification so even
        // zero-extent cells under nemesis must contact the live daemon via `OpenCell`.
        self.open_guests.clear();
        for c in &mut self.model.cells {
            c.guest_open = false;
        }

        // Verify all hosts are reachable and lift any governor or disk placement limits.
        for (i, (name, ip)) in self.hosts.iter().enumerate() {
            let h = (i + 1) as u8;
            wait_host_healthy(name, *ip, 60)?;
            if self.governor_dirty_hosts.contains(&h) {
                let (rc, out) = chaos_agent_exec(
                    *ip,
                    4000,
                    "CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl memory-limit none && \
                     CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl disk-limit none",
                )?;
                ensure!(
                    rc == Some(0),
                    "lifting governor limits on {name} failed (rc={rc:?}): {out}"
                );
            }
            if self.disk_gov_dirty_hosts.contains(&h) {
                let target_disk = if self.jbod { "disk-1" } else { "disk-0" };
                let resp = self.call_host(
                    h,
                    &json!({
                        "op": "SetDiskGovernance",
                        "disk_id": target_disk,
                        "placement": "read_write",
                    }),
                )?;
                ensure!(
                    resp.get("ok").and_then(Value::as_bool) == Some(true),
                    "lifting disk placement on {name} failed: {resp}"
                );
            }
        }
        self.governor_dirty_hosts.clear();
        self.disk_gov_dirty_hosts.clear();

        // Replay any remaining last handover plan late once healed if not yet replayed.
        self.maybe_end_late_plan()?;

        // Settle any handovers whose `receive` / `abort` replies were lost under faults.
        // Require a definitive `abort` answer (`ok == true`) once healed so no unresolved move can
        // persist into final verification or overwrite a different owner.
        let pending_list: Vec<PendingHandover> =
            std::mem::take(&mut self.pending_handovers).into_values().collect();
        for pending in pending_list {
            let Some(idx) = self.model.cells.iter().position(|c| c.cell == pending.cell_id) else {
                continue;
            };
            if self.model.cells[idx].deleted || !self.model.cells[idx].is_moving() {
                continue;
            }
            let mut settled = false;
            for attempt in 0..8 {
                let _outcome = self.settle_failed_handover(idx, pending.clone(), false)?;
                if !self.model.cells[idx].is_moving() {
                    settled = true;
                    break;
                }
                if attempt + 1 < 8 {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            ensure!(
                settled,
                "final heal could not settle pending handover for cell {} on host {}",
                pending.cell_id,
                pending.src
            );
        }

        // Settle any unanswered DeleteCell / ShredCell endings (`heal.rs::settle_ending`).
        for idx in 0..self.model.cells.len() {
            self.settle_ending_healed(idx)?;
        }

        // Decommission any lost host incarnations so lost ephemeral heads can be collected.
        let pending_decom: Vec<u64> =
            self.lost_incarnations.difference(&self.decommissioned_incarnations).copied().collect();
        for inc in pending_decom {
            self.decommission_healed(inc)?;
        }

        // Optional clean host evacuation (mirrors `heal.rs::evacuate` -> `final_host_evacuated`).
        if self.evacuate_on_heal
            && !self.model.cells.iter().any(|c| !c.deleted && (c.contested || c.is_moving()))
        {
            for h in 1..=self.host_count() {
                let has_ephemeral =
                    self.model.cells.iter().any(|c| !c.deleted && c.is_ephemeral() && c.owner == h);
                let has_persistent = self
                    .model
                    .cells
                    .iter()
                    .any(|c| !c.deleted && !c.is_ephemeral() && c.owner == h);
                // Its copy of a public base is to be checked as one, which goes with its disk.
                let has_public = self
                    .model
                    .cells
                    .iter()
                    .any(|c| !c.deleted && c.owner == h && c.public() != Publicness::No);
                if !has_ephemeral && !has_public && has_persistent {
                    if self.op_drain_host(h, true, true)? == Outcome::Done {
                        self.report.milestone("final_host_evacuated");
                    }
                    break;
                }
            }
        }

        self.settle_deletions_healed()?;

        // Ephemeral cells: each lost with its host is gone for good, and each other is whole, and
        // is whole once it moved again.
        for idx in 0..self.model.cells.len() {
            if !self.model.cells[idx].is_ephemeral() {
                continue;
            }
            if self.model.cells[idx].lost && !self.moved_after_all(idx)? {
                continue;
            }
            if self.model.cells[idx].deleted || self.model.cells[idx].maybe_deleted {
                continue;
            }
            self.read_ephemeral_healed(idx)?;
            if self.host_count() >= 2 {
                let src = self.model.cells[idx].owner;
                let mut last = Outcome::GaveUp;
                for _ in 0..HEAL_ATTEMPTS {
                    let dst = self.pick_other_host(src, src);
                    let action = HandoverAction::CommitWithoutPreCopy;
                    last = self.op_handover_cell(Some(idx), dst, action, false, Beside::WAIT)?;
                    if last == Outcome::Done {
                        break;
                    }
                    std::thread::sleep(HEAL_AGAIN_AFTER);
                }
                ensure!(
                    last == Outcome::Done,
                    "healed ephemeral cell {} can't leave host {src}: {last:?}",
                    self.model.cells[idx].cell
                );
                self.read_ephemeral_healed(idx)?;
            }
            self.report.milestone("final_ephemeral_cell_verified");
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
            let its_owners =
                !self.model.cells[idx].needs_reopen && !self.model.cells[idx].contested;
            // Mirrors `crates/cladefs/tests/sim/heal.rs::reopen_healed`:
            // resolve `Publicness::Maybe` by attempting a local open first (without demoting
            // ordered writes), and for confirmed `Publicness::Yes` prove the owner refuses local
            // writers and sync to cold before verifying on another host.
            if its_owners && self.model.cells[idx].public() == Publicness::Maybe {
                let open_resp = self.call_host(
                    owner,
                    &json!({
                        "op": "OpenCell",
                        "tenant": self.model.cells[idx].tenant,
                        "cell": self.model.cells[idx].cell,
                        "force_reopen": true,
                        "keep_open": false,
                    }),
                );
                if let Ok(resp) = open_resp {
                    if resp.get("ok").and_then(Value::as_bool) != Some(true)
                        && (resp.get("errno").and_then(Value::as_str) == Some("EPERM")
                            || resp.get("code").and_then(Value::as_str) == Some("PermissionDenied"))
                    {
                        self.model.cells[idx].made_public();
                    }
                }
            }
            if self.model.cells[idx].public() == Publicness::Yes {
                let cid = self.model.cells[idx].cell;
                if its_owners {
                    let mut perm_refused = false;
                    let mut last_open: Option<Value> = None;
                    for attempt in 0..8 {
                        match self.call_host(
                            owner,
                            &json!({
                                "op": "OpenCell",
                                "tenant": self.model.cells[idx].tenant,
                                "cell": cid,
                                "force_reopen": true,
                                "keep_open": false,
                            }),
                        ) {
                            Ok(open_resp) => {
                                let writer_allowed =
                                    open_resp.get("ok").and_then(Value::as_bool) == Some(true);
                                if writer_allowed {
                                    sdk::always!(
                                        false,
                                        "public-base-writer-refused",
                                        "public base cell {cid} unexpectedly allowed a local writer on host {owner}: {open_resp}"
                                    );
                                    bail!(
                                        "public base cell {cid} allowed local writer on host {owner}: {open_resp}"
                                    );
                                }
                                let is_perm = open_resp.get("errno").and_then(Value::as_str)
                                    == Some("EPERM")
                                    || open_resp.get("code").and_then(Value::as_str)
                                        == Some("PermissionDenied");
                                if is_perm {
                                    perm_refused = true;
                                    break;
                                }
                                last_open = Some(open_resp);
                            }
                            Err(err) => {
                                last_open = Some(json!({ "transport_error": err.to_string() }));
                            }
                        }
                        if attempt + 1 < 8 {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                    ensure!(
                        perm_refused,
                        "public base cell {cid} did not return EPERM/PermissionDenied on host {owner}: {last_open:?}"
                    );
                    sdk::always!(true, "public-base-writer-refused");
                    // Sync the public base copy before moving so ordered writes reach cold storage.
                    self.sync_healed(idx)?;
                }
                let verify_host = self.pick_other_host(owner, owner);
                let mut verified = false;
                for attempt in 0..8 {
                    if self.op_take_cell(Some(idx), verify_host, false)? == Outcome::Done {
                        let read_out = self.op_guest_read_verify(Some(idx))?;
                        if read_out == Outcome::Done {
                            verified = true;
                            break;
                        }
                        // Placed on a copy that is a public base, which no writer opens: its
                        // manager drops that copy and has the cell made there again.
                        let tok = self.model.alloc_token();
                        if self.last_refusal.as_ref().is_some_and(is_eperm)
                            && self.make_again(idx, verify_host, tok)?
                        {
                            self.model.cells[idx].taken(verify_host, tok, false);
                            self.model.cells[idx].head_durable = true;
                            self.report.milestone("final_public_copy_dropped");
                            if self.op_guest_read_verify(Some(idx))? == Outcome::Done {
                                verified = true;
                                break;
                            }
                        }
                    }
                    if attempt + 1 < 8 {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                if !verified {
                    sdk::always!(
                        false,
                        "final-recovery-failed",
                        "final public-base verification failed for cell {cid}"
                    );
                    bail!("final public-base verification failed for cell {cid}");
                }
                self.report.milestone("final_public_base");
                self.report.milestone("final_cell_verified");
                self.verify_versions_healed(idx)?;
                continue;
            }
            if self.model.cells[idx].needs_reopen || self.model.cells[idx].contested {
                let mut last = Outcome::GaveUp;
                for _ in 0..HEAL_ATTEMPTS {
                    last = self.op_take_cell(Some(idx), owner, false)?;
                    match last {
                        Outcome::Done => break,
                        Outcome::WalHeldRefused => {
                            if self.op_declare_wal_lost(Some(idx))? == Outcome::Done {
                                self.report.milestone("final_wal_declared_lost");
                                continue;
                            }
                        }
                        // Refused for what passes, not for the hold of the dead backup that its head
                        // names.
                        Outcome::Refused(_)
                            if self
                                .last_refusal
                                .as_ref()
                                .is_some_and(|r| code_of(r) == "FailedPrecondition")
                                && self.backup_is_dead(idx)? =>
                        {
                            self.report.milestone("final_take_refused_beside_dead_backup");
                        }
                        _ => {}
                    }
                    std::thread::sleep(HEAL_AGAIN_AFTER);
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
            if self.model.cells[idx].block_image {
                // It has blocks for extents: it must open, and its versions hold its bytes.
                self.open_block_image_healed(idx)?;
                self.report.milestone("final_cell_verified");
                self.verify_versions_healed(idx)?;
                continue;
            }
            let mut last_read = Outcome::GaveUp;
            for attempt in 0..8 {
                last_read = self.op_guest_read_verify(Some(idx))?;
                if last_read == Outcome::Done {
                    break;
                }
                if self.model.cells[idx].public() != Publicness::No
                    && self.last_refusal.as_ref().is_some_and(is_eperm)
                {
                    let tok = self.model.alloc_token();
                    if self.make_again(idx, owner, tok)? {
                        self.model.cells[idx].taken(owner, tok, false);
                        self.model.cells[idx].head_durable = true;
                        self.report.milestone("final_public_copy_dropped");
                        continue;
                    }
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
            self.report.milestone("final_cell_verified");
            self.verify_versions_healed(idx)?;
        }

        // Also validate any Peer WAL traces collected during this branch.
        if self.check_preserve_on_take && self.trace_collector.is_some() {
            let wal_cells: Vec<(u64, u64)> = self
                .model
                .cells
                .iter()
                .filter(|c| !c.deleted && c.is_wal())
                .map(|c| (c.tenant, c.cell))
                .collect();
            for (tenant, cid) in wal_cells {
                self.verify_preserve_on_take_for_cell(tenant, cid)?;
            }
        }

        // Optional GC-quiet verification (`verify_gc_quiet` -> `gc_quiet_verified`).
        if self.verify_gc_quiet {
            self.verify_gc_quiet_healed()?;
        }

        let (wal_covered, wal_total, _) = summarize_trace_coverage(&self.trace_coverage);
        for &tag in &self.report.ops_done {
            record_falsim_hit(&format!("model_op.{tag}"));
        }
        for (name, &(eff, _)) in &self.report.op_stats {
            if eff > 0 {
                record_falsim_hit(&format!("model_op_eff.{name}"));
            }
        }
        for ms in &self.report.milestones {
            record_falsim_hit(&format!("model_ms.{ms}"));
        }
        for &ms in REQUIRED_MILESTONES {
            if self.report.milestones.contains(ms) {
                record_falsim_hit(&format!("model_req_ms.{ms}"));
            }
        }
        for action in self.trace_coverage.observed_counts.keys() {
            record_falsim_hit(&format!("peer_wal_core.{action}"));
        }
        let req_ms_hit =
            REQUIRED_MILESTONES.iter().filter(|m| self.report.milestones.contains(*m)).count();
        eprintln!("{}", self.report.format_diagnostics("falsim-model"));
        eprintln!(
            "sim-parity[falsim-model]: completed_ops={}/{} effective={} refused={} skipped={} \
             failed={} required_milestones={}/{} total_milestones={} peer_wal_core={}/{}",
            self.report.ops_done.len(),
            Op::VARIANT_COUNT,
            self.report.ops_effective,
            self.report.ops_refused,
            self.report.ops_skipped,
            self.report.ops_failed,
            req_ms_hit,
            REQUIRED_MILESTONES.len(),
            self.report.milestones.len(),
            wal_covered,
            wal_total,
        );
        Ok(())
    }

    fn settle_ending_healed(&mut self, idx: usize) -> Result<()> {
        let Some(ending) = self.model.cells[idx].ending.take() else {
            return Ok(());
        };
        if self.model.cells[idx].deleted {
            if ending == Ending::Shred {
                self.forget_shredded_readers(self.model.cells[idx].cell);
            }
            if !self.model.cells[idx].lost {
                self.report.milestone("final_ending_landed");
            }
            return Ok(());
        }
        let cell_id = self.model.cells[idx].cell;
        let tenant = self.model.cells[idx].tenant;
        let owner = self.model.cells[idx].owner;
        self.close_open_guest_for_cell(cell_id);
        let (_, ip) = self.host_info(owner);
        let id_str = cell_b32(tenant, cell_id);
        for _ in 0..HEAL_ATTEMPTS {
            match ending {
                Ending::Delete => {
                    let Ok(resp) = self.call_host(
                        owner,
                        &json!({
                            "op": "DeleteCell",
                            "tenant": tenant,
                            "cell": cell_id,
                            "close_first": true,
                            "drop_only": false,
                        }),
                    ) else {
                        // Unanswered again: asked anew.
                        std::thread::sleep(HEAL_AGAIN_AFTER);
                        continue;
                    };
                    if resp.get("ok").and_then(Value::as_bool) == Some(true) {
                        self.model.cells[idx].deleted = true;
                        self.report.milestone("final_deletion_settled");
                        return Ok(());
                    }
                    if is_not_found(&resp) {
                        self.report.milestone("final_ending_over");
                        return Ok(());
                    }
                    if self.model.cells[idx].contested && is_fenced_reply(&resp) {
                        self.report.milestone("final_ending_fenced");
                        return Ok(());
                    }
                }
                Ending::Shred => {
                    let cmd = format!("CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl shred-cell {id_str}");
                    match chaos_agent_exec(ip, 5000, &cmd)? {
                        (Some(0), _) => {
                            let c = &mut self.model.cells[idx];
                            c.deleted = true;
                            c.shredded = true;
                            c.shredded_by = Some(owner);
                            for other in &mut self.model.cells {
                                other.forget_extents_of(cell_id);
                            }
                            self.forget_shredded_readers(cell_id);
                            self.report.milestone("final_shredding_settled");
                            return Ok(());
                        }
                        (Some(_), out)
                            if out.to_ascii_lowercase().contains("not found")
                                || out.to_ascii_lowercase().contains("no such") =>
                        {
                            self.model.cells[idx].shred_unsure = true;
                            self.report.milestone("final_ending_over");
                            return Ok(());
                        }
                        _ => {}
                    }
                }
            }
            std::thread::sleep(HEAL_AGAIN_AFTER);
        }
        bail!("{ending:?} of cell {cell_id} answers not, healed");
    }

    /// The cells, as TENANT/CELL, that the bucket has a live head of.
    fn live_heads(&self) -> Result<BTreeSet<String>> {
        let mut last = String::new();
        for _ in 0..HEAL_ATTEMPTS {
            let (rc, out) =
                driver_run_bin("/app/bin/cladefs-gc", &["s3://cladefs", "--cells"], &[])?;
            if rc == 0 {
                let first = |line: &str| line.split_whitespace().next().map(str::to_owned);
                return Ok(out.lines().filter_map(first).collect());
            }
            last = out;
            std::thread::sleep(HEAL_AGAIN_AFTER);
        }
        bail!("the live cells of a healed bucket can't be listed: {last}");
    }

    /// Learns from the bucket what became of each cell whose deletion gave no sure answer, so that
    /// one that survived is read as any other. One told deleted must be gone.
    fn settle_deletions_healed(&mut self) -> Result<()> {
        let live = self.live_heads()?;
        for cell in &mut self.model.cells {
            // What a shredding leaves of a cell reads no more, its head there or not.
            if cell.shredded || cell.shred_unsure || cell.lost {
                continue;
            }
            let lives = live.contains(&cell_b32(cell.tenant, cell.cell));
            if cell.deleted || self.told_deleted.contains(&cell.cell) {
                sdk::always!(
                    !lives,
                    "deleted-cell-lives",
                    "cell {} was told deleted, and its head lives",
                    cell.cell
                );
                ensure!(!lives, "cell {} was told deleted, and its head lives", cell.cell);
                cell.deleted = true;
            } else if cell.maybe_deleted && lives {
                cell.maybe_deleted = false;
                // Its host may have closed it before it refused.
                cell.contested |= !cell.is_ephemeral();
                self.report.milestone("final_cell_outlived_its_deletion");
            } else if cell.maybe_deleted {
                cell.deleted = true;
                self.report.milestone("final_cell_maybe_deleted");
            }
        }
        Ok(())
    }

    /// Decommissions a host lost for good, which a healed bucket must allow.
    fn decommission_healed(&mut self, incarnation: u64) -> Result<()> {
        let req = json!({ "op": "DecommissionHost", "incarnation": incarnation, "none_ok": true });
        let mut last = None;
        for _ in 0..HEAL_ATTEMPTS {
            match self.call_host(1, &req) {
                Ok(resp) if is_ok(&resp) => {
                    self.decommissioned_incarnations.insert(incarnation);
                    return Ok(());
                }
                Ok(resp) => last = Some(resp.to_string()),
                Err(err) => last = Some(err.to_string()),
            }
            std::thread::sleep(HEAL_AGAIN_AFTER);
        }
        bail!("incarnation {incarnation:x} is decommissioned not, healed: {last:?}");
    }

    /// Whether cell `idx`, taken for lost with its host, moved after all. Its host decommissioned,
    /// the collector ends its head unless it moved before. The bucket says which: a host that kept
    /// its disk may have the copy of a boot that ended, and refuses it.
    fn moved_after_all(&mut self, idx: usize) -> Result<bool> {
        let (tenant, cell) = (self.model.cells[idx].tenant, self.model.cells[idx].cell);
        let open = json!({ "op": "OpenCell", "tenant": tenant, "cell": cell, "keep_open": false });
        let id = cell_b32(tenant, cell);
        let mut said = Vec::new();
        for _ in 0..HEAL_ATTEMPTS {
            said.clear();
            for host in 1..=self.host_count() {
                match self.call_host(host, &open) {
                    Ok(resp) if is_ok(&resp) => {
                        let incarnation = self.host_incarnations.get(&host).copied().unwrap_or(0);
                        self.model.cells[idx].moved_from_a_lost_disk();
                        self.model.cells[idx].ephemeral_handed_over(host, incarnation);
                        self.report.milestone("final_moved_from_a_lost_disk");
                        return Ok(true);
                    }
                    Ok(resp) => said.push(resp.to_string()),
                    // Asked again with the others.
                    Err(err) => said.push(err.to_string()),
                }
            }
            let (swept, out) =
                driver_run_bin("/app/bin/cladefs-gc", &["s3://cladefs", "--lease", "2"], &[])?;
            let live = self.live_heads()?;
            if swept == 0 && !live.contains(&id) {
                self.report.milestone("final_ephemeral_lost");
                return Ok(false);
            }
            said.push(format!("collector rc={swept}: {out}; live cells: {live:?}"));
            std::thread::sleep(HEAL_AGAIN_AFTER);
        }
        bail!("ephemeral cell {id}, its host decommissioned, has a head still: {said:?}");
    }

    /// Opens and reads an ephemeral cell whole, which must succeed.
    fn read_ephemeral_healed(&mut self, idx: usize) -> Result<()> {
        for _ in 0..HEAL_ATTEMPTS {
            if self.op_guest_read_verify(Some(idx))? == Outcome::Done {
                return Ok(());
            }
            std::thread::sleep(HEAL_AGAIN_AFTER);
        }
        bail!(
            "ephemeral cell {} opens not, healed: {:?}",
            self.model.cells[idx].cell,
            self.last_refusal
        );
    }

    /// Whether the Peer WAL that cell `idx`'s head names is one that no running host keeps.
    fn backup_is_dead(&mut self, idx: usize) -> Result<bool> {
        if !self.model.cells[idx].is_wal() {
            return Ok(false);
        }
        self.refresh_all_peer_wal_attachments()?;
        let attached = self.wal_attach_cells.get(&self.model.cells[idx].cell);
        Ok(attached.is_some_and(|(_, inc)| self.lost_wal_incarnations.contains(inc)))
    }

    /// The uploaded versions of cell `idx` that its owner lists, which what became of the cell must
    /// explain.
    fn versions_named_healed(&mut self, idx: usize) -> Result<Vec<u64>> {
        let cell = self.model.cells[idx].clone();
        let (_, ip) = self.host_info(cell.owner);
        let id_str = cell_b32(cell.tenant, cell.cell);
        let cmd = format!("CLADEFS_FALSIM_NO_SANCOV=1 cladefsctl versions {id_str}");
        let mut last = String::new();
        for _ in 0..HEAL_ATTEMPTS {
            match chaos_agent_exec(ip, 4000, &cmd) {
                Ok((Some(0), out)) => {
                    let mut named = Vec::new();
                    for line in out.lines() {
                        let mut parts = line.split_whitespace();
                        if let (Some(id), Some("uploaded")) = (parts.next(), parts.next()) {
                            named.push(
                                u64::from_str_radix(id, 16)
                                    .with_context(|| format!("version ID in {line:?}"))?,
                            );
                        }
                    }
                    if let Some(why) = cell.versions_unexplained(&named) {
                        sdk::always!(
                            false,
                            "final-versions-unexplained",
                            "cell {:x}, healed: {why} (named={named:?})",
                            cell.cell
                        );
                        bail!("cell {:x}, healed: {why} (named={named:?})", cell.cell);
                    }
                    return Ok(named);
                }
                Ok((rc, out)) => last = format!("rc={rc:?}: {out}"),
                Err(err) => last = err.to_string(),
            }
            std::thread::sleep(HEAL_AGAIN_AFTER);
        }
        bail!("versions of cell {:x} can't be listed, healed: {last}", cell.cell);
    }

    /// Reads every version of cell `idx` that its manager was told of and its head names, on every
    /// host.
    fn verify_versions_healed(&mut self, idx: usize) -> Result<()> {
        let cell = self.model.cells[idx].clone();
        if cell.deleted
            || cell.maybe_deleted
            || cell.kind == SimCellKind::Memory
            || cell.is_ephemeral()
            || cell.versions.is_empty()
        {
            return Ok(());
        }
        let named = self.versions_named_healed(idx)?;
        let told = |id: &u64| cell.versions.iter().any(|v| v.id == *id);
        let pruned = |v: &VersionSnapshot| {
            v.maybe_pruned.is_some() && !v.maybe_dropped && !named.contains(&v.id)
        };
        if cell.late_keeps.contains_key(&cell.owner)
            && cell.versions.iter().any(pruned)
            && !named.iter().all(told)
        {
            self.report.milestone("told_version_dropped_late");
        }
        if cell.block_image {
            for ver in cell.versions.iter().filter(|v| named.contains(&v.id)) {
                for host in 1..=self.host_count() {
                    self.verify_block_version_healed(idx, ver.id, host)?;
                }
            }
            return Ok(());
        }
        for ver in cell.versions.iter().filter(|v| named.contains(&v.id)) {
            for host in 1..=self.host_count() {
                self.verify_version_healed(idx, ver, host)?;
            }
        }
        Ok(())
    }

    /// Has all that cell `idx` holds uploaded, trying a while, as a healed host must.
    fn sync_healed(&mut self, idx: usize) -> Result<()> {
        let mut last = Outcome::GaveUp;
        for _ in 0..HEAL_ATTEMPTS {
            last = self.op_sync_cell(Some(idx))?;
            // Skipped: its host has nothing of it to upload.
            if matches!(last, Outcome::Done | Outcome::Skipped) {
                return Ok(());
            }
            std::thread::sleep(HEAL_AGAIN_AFTER);
        }
        bail!("cell {} syncs not, healed: {last:?}", self.model.cells[idx].cell);
    }

    fn open_block_image_healed(&mut self, idx: usize) -> Result<()> {
        for _ in 0..HEAL_ATTEMPTS {
            if self.ensure_open_on_cell(idx, false)?.is_ok() {
                return Ok(());
            }
            std::thread::sleep(HEAL_AGAIN_AFTER);
        }
        bail!(
            "block image cell {} opens not, healed: {:?}",
            self.model.cells[idx].cell,
            self.last_refusal
        );
    }

    /// Reads the block image that version `ver` is of on `host`, by `ReadVersion`.
    fn verify_block_version_healed(&mut self, idx: usize, ver: u64, host: u8) -> Result<()> {
        let (tenant, cell) = (self.model.cells[idx].tenant, self.model.cells[idx].cell);
        let (capacity, bytes) = self
            .model
            .block_versions
            .get(&(cell, ver))
            .cloned()
            .with_context(|| format!("version {ver:x} of cell {cell} is of no known image"))?;
        let req = json!({
            "op": "ReadVersion",
            "tenant": tenant,
            "cell": cell,
            "version": ver,
            "offset": 0,
            "len": bytes.len(),
        });
        let mut last = None;
        for _ in 0..HEAL_ATTEMPTS {
            match self.call_host(host, &req) {
                Ok(resp) if is_ok(&resp) => {
                    let got =
                        decode_hex(resp.get("data_hex").and_then(Value::as_str).unwrap_or(""))?;
                    let same = got == bytes
                        && resp.get("capacity").and_then(Value::as_u64) == Some(capacity);
                    sdk::always!(
                        same,
                        "read-version-data-mismatch",
                        "version {ver:x} of cell {cell} reads back otherwise on host {host}, healed"
                    );
                    ensure!(same, "version {ver:x} of cell {cell} differs on host {host}, healed");
                    self.report.milestone("final_version_verified");
                    return Ok(());
                }
                Ok(resp) => last = Some(resp.to_string()),
                Err(err) => last = Some(err.to_string()),
            }
            if !self.versions_named_healed(idx)?.contains(&ver) {
                return Ok(());
            }
            std::thread::sleep(HEAL_AGAIN_AFTER);
        }
        bail!("version {ver:x} of cell {cell} reads not on host {host}, healed: {last:?}");
    }

    fn verify_version_healed(&mut self, idx: usize, ver: &VersionSnapshot, host: u8) -> Result<()> {
        let mut last = None;
        for _ in 0..HEAL_ATTEMPTS {
            match self.open_version_reader_on(host, idx, ver)? {
                Ok(reader) => {
                    if self.verify_and_close_version_reader(reader, true)? {
                        self.report.milestone("final_version_verified");
                        return Ok(());
                    }
                }
                Err(refused) => last = refused,
            }
            // A drop that gave no answer may land only now.
            if !self.versions_named_healed(idx)?.contains(&ver.id) {
                return Ok(());
            }
            std::thread::sleep(HEAL_AGAIN_AFTER);
        }
        bail!(
            "version {:x} of cell {} opens not on host {host}, healed: {last:?}",
            ver.id,
            self.model.cells[idx].cell
        );
    }

    fn verify_gc_quiet_healed(&mut self) -> Result<()> {
        // Drop left copies on non-owning hosts for all persistent cells.
        for idx in 0..self.model.cells.len() {
            if self.model.cells[idx].is_ephemeral() {
                continue;
            }
            let cell_id = self.model.cells[idx].cell;
            let owner = self.model.cells[idx].owner;
            let deleted = self.model.cells[idx].deleted;
            for h in 1..=self.host_count() {
                if !deleted && h == owner {
                    continue;
                }
                let mut last = None;
                for _ in 0..HEAL_ATTEMPTS {
                    last = self.drop_copy(idx, h).err();
                    match &last {
                        None => {
                            self.report.milestone("final_left_copy_dropped");
                            break;
                        }
                        Some(Some(refused)) if is_not_found(refused) => {
                            last = None;
                            break;
                        }
                        Some(_) => std::thread::sleep(HEAL_AGAIN_AFTER),
                    }
                }
                ensure!(
                    last.is_none(),
                    "host {h} drops not the copy of cell {cell_id} left there, healed: {last:?}"
                );
            }
        }
        // Sync all surviving persistent cells before running quiet GC passes.
        let live = self.model.live_cell_indices();
        for idx in &live {
            let c = &self.model.cells[*idx];
            if !c.deleted && !c.shredded && !c.maybe_deleted && !c.is_ephemeral() {
                self.sync_healed(*idx)?;
            }
        }
        // No writer is left as it sweeps, but on a host with an ephemeral cell, which has nothing
        // but there. Each comes back without its disk, so that what is read after comes from the
        // bucket and from no cache.
        let mut stopped = Vec::new();
        for host in 1..=self.host_count() {
            let keeps = |c: &CellModel<u64>| !c.deleted && c.is_ephemeral() && c.owner == host;
            if self.model.cells.iter().any(keeps) {
                continue;
            }
            let drained = self.op_drain_host(host, false, true)?;
            ensure!(drained == Outcome::Done, "host {host} drains not, healed: {drained:?}");
            stopped.push(host);
        }
        // Until two sweeps in a row read every cell and find nothing to take: one that left a cell
        // aside, held by another pass or changed meanwhile, says nothing of it.
        let mut quiet = 0;
        let mut said = String::new();
        for _ in 0..HEAL_ATTEMPTS {
            let (rc, out) =
                driver_run_bin("/app/bin/cladefs-gc", &["s3://cladefs", "--lease", "2"], &[])?;
            ensure!(rc == 0, "a healed collector sweep failed (rc={rc}): {out}");
            // Its line for all cells, not one cell's.
            let total = out
                .lines()
                .find(|line| line.contains(" held by other passes"))
                .with_context(|| format!("a collector sweep without its totals: {out}"))?;
            let idle = total.contains("deleted 0 (") && total.contains("retired 0 references");
            let whole = [
                " 0 held by other passes",
                " 0 swept by them since",
                " 0 changing as read",
                " 0 of formats",
                " 0 failed",
            ];
            let whole = whole.iter().all(|none| total.contains(none));
            quiet = if idle && whole { quiet + 1 } else { 0 };
            said = out;
            if quiet == 2 {
                break;
            }
            if !whole {
                std::thread::sleep(HEAL_AGAIN_AFTER);
            }
        }
        ensure!(quiet == 2, "the collector never finds the bucket clean: {said}");
        for host in stopped {
            let started = self.op_restart_host(host)?;
            ensure!(started == Outcome::Done, "host {host} starts not, healed: {started:?}");
        }
        for idx in live {
            let c = &self.model.cells[idx];
            if c.deleted || c.shredded || c.maybe_deleted || c.is_ephemeral() {
                continue;
            }
            let (owner, retake) = (c.owner, c.needs_reopen || c.contested);
            let read = !c.block_image && c.public() == Publicness::No;
            let mut done = false;
            for _ in 0..HEAL_ATTEMPTS {
                done = !(retake && self.model.cells[idx].needs_reopen)
                    || self.op_take_cell(Some(idx), owner, false)? == Outcome::Done;
                done = done && (!read || self.op_guest_read_verify(Some(idx))? == Outcome::Done);
                if done {
                    break;
                }
                std::thread::sleep(HEAL_AGAIN_AFTER);
            }
            ensure!(
                done,
                "cell {} reads not once the collector is done: {:?}",
                self.model.cells[idx].cell,
                self.last_refusal
            );
            self.verify_versions_healed(idx)?;
        }
        self.report.milestone("gc_quiet_verified");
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
    let exec = VmExecutor::new(hosts.clone(), false, false);
    for host in 1..=exec.host_count() {
        exec.send_zones(host)?;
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
    exec.mark_disks()?;
    for op in ops {
        exec.execute_op(op)?;
    }
    exec.heal_and_verify_all()
}

fn run_wal_preserve_on_take_workload() -> Result<()> {
    let collector = PeerWalTraceCollector::start()?;
    let hosts = setup_hosts()?;
    let mut exec = VmExecutor::new(hosts, false, false).with_trace_collector(collector, true);

    // Canonical Peer WAL writer-crash takeover schedules matching
    // `crates/cladefs/tests/madsim/wal_trace.rs::peer_wal_trace_rejects_broken_preserve_peer_on_take`.
    // Host 1 creates a WAL cell, commits block 1 to attach a backup peer (host 2, cross-AZ),
    // blackholes S3, commits block 2 via Peer WAL (`AckViaPeer`), crashes host 1, heals S3,
    // and takes the cell on host 3 (`force_drop_wal = false`), followed by `GuestReadVerify`.
    let make_seed = |salt_a: u8, salt_b: u8, taker_host: u8| -> Vec<Op> {
        vec![
            Op::CreateCell {
                host: 1,
                tenant: 0,
                kind: SimCellKind::Disk,
                fsync: SimFsync::Wal,
                ephemeral: false,
                large_cap: false,
                short_upload_interval: false,
            },
            Op::GuestOpen { cell_idx: 0 },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 1,
                salt: salt_a,
            },
            Op::BucketFault { level: BucketFaultLevel::BlackHole },
            Op::GuestWriteCommit {
                cell_idx: 0,
                commit: SimCommit::Ordered,
                size: WriteSize::Block4K,
                burst_len: 1,
                salt: salt_b,
            },
            Op::CrashHost { host: 1, lose_disk: false, restart_now: false },
            Op::BucketFault { level: BucketFaultLevel::Healthy },
            Op::TakeCell { cell_idx: 0, target_host: taker_host, force_drop_wal: false },
            Op::GuestReadVerify { cell_idx: 0 },
        ]
    };

    let seeds = vec![make_seed(50, 51, 3), make_seed(60, 61, 3), make_seed(70, 71, 2)];

    let ops = explore_ops(&seeds)?;
    for op in ops {
        exec.execute_op(op)?;
    }
    exec.heal_and_verify_all()
}

fn wal_host_from_peer_addr(addr: &str) -> Option<u8> {
    if addr.starts_with("10.0.0.2:") {
        Some(1)
    } else if addr.starts_with("10.0.0.3:") {
        Some(2)
    } else if addr.starts_with("10.0.0.4:") {
        Some(3)
    } else {
        None
    }
}

fn create_and_attach_wal_cell(
    hosts: &[(String, Ipv4Addr)],
    collector: &PeerWalTraceCollector,
    start_idx: usize,
    seed_boots: &[(u8, u64)],
    token: u64,
    salt: u8,
) -> Result<(u64, u8, RawWalId)> {
    let (_, ip1) = &hosts[0];
    let create = agent_call(
        *ip1,
        &json!({
            "op": "CreateCell",
            "tenant": 0,
            "cell": 0,
            "capacity": DEFAULT_CELL_CAPACITY,
            "token": token,
            "kind": "disk",
            "fsync": "wal",
            "ephemeral": false,
            "force_drop_wal": false,
        }),
        Duration::from_secs(4),
    )?;
    ensure!(create.get("ok").and_then(Value::as_bool) == Some(true), "CreateCell failed: {create}");
    let cell = create.get("cell").and_then(Value::as_u64).context("missing cell id")?;
    let open = agent_call(
        *ip1,
        &json!({ "op": "OpenCell", "tenant": 0, "cell": cell }),
        Duration::from_secs(4),
    )?;
    ensure!(open.get("ok").and_then(Value::as_bool) == Some(true), "OpenCell failed: {open}");
    commit_one_wal(*ip1, cell, salt, true)?;
    let attached = collector.wait_for(start_idx, Duration::from_secs(5), |ev| {
        ev.cell == Some((0, cell)) && matches!(ev.kind, RawPeerWalEventKind::LandAttachCas { .. })
    });
    if !attached {
        let raw = collector.snapshot_since(start_idx, seed_boots);
        let log_a = chaos_agent_exec(
            hosts[0].1,
            3000,
            "cat /tmp/cladefsd.toml; echo ---LOGA---; tail -n 40 /tmp/logs/cladefsd.log",
        )
        .map(|(rc, out)| format!("rc={rc:?} {out}"))
        .unwrap_or_else(|e| format!("err={e}"));
        let log_b = chaos_agent_exec(hosts[1].1, 3000, "tail -n 20 /tmp/logs/cladefsd.log")
            .map(|(rc, out)| format!("rc={rc:?} {out}"))
            .unwrap_or_else(|e| format!("err={e}"));
        bail!(
            "cell {cell} never attached a backup peer; events={raw:?}; host-a={log_a}; host-b={log_b}"
        );
    }
    let raw = collector.snapshot_since(start_idx, seed_boots)?;
    let (backup_host, backup_inc) = raw
        .iter()
        .rev()
        .find_map(|ev| {
            if ev.cell == Some((0, cell))
                && let RawPeerWalEventKind::LandAttachCas { peer, .. } = &ev.kind
            {
                let h = wal_host_from_peer_addr(&peer.addr).or_else(|| {
                    seed_boots
                        .iter()
                        .find_map(|&(bh, b)| (RawWalId::Boot(b) == peer.incarnation).then_some(bh))
                })?;
                Some((h, peer.incarnation))
            } else {
                None
            }
        })
        .context("LandAttachCas missing peer details")?;
    Ok((cell, backup_host, backup_inc))
}

fn commit_one_wal(ip: Ipv4Addr, cell: u64, salt: u8, keep_open: bool) -> Result<()> {
    let alloc = agent_call(
        ip,
        &json!({ "op": "ModelAllocSeq", "tenant": 0, "cell": cell, "keep_open": true }),
        Duration::from_secs(4),
    )?;
    ensure!(
        alloc.get("ok").and_then(Value::as_bool) == Some(true),
        "ModelAllocSeq failed: {alloc}"
    );
    let seq = alloc.get("next_seq").and_then(Value::as_u64).context("missing next_seq")?;
    let spec = BlockSpec { cell, sequence: seq, len: 4096, salt };
    let write = agent_call(
        ip,
        &json!({
            "op": "ModelWriteCommit",
            "tenant": 0,
            "cell": cell,
            "writes": [{ "seq": seq, "data_hex": encode_hex(&spec.bytes()), "uploaded": false }],
            "keep_open": keep_open,
        }),
        Duration::from_secs(4),
    )?;
    ensure!(
        write.get("ok").and_then(Value::as_bool) == Some(true),
        "ModelWriteCommit failed on cell {cell}: {write}"
    );
    Ok(())
}

fn set_bucket_partition(hosts: &[(String, Ipv4Addr)], blackhole: bool) -> Result<()> {
    let host_names: Vec<String> = hosts.iter().map(|(n, _)| n.clone()).collect();
    if blackhole {
        sim::call("partition", json!({ "a": ["bucket"], "b": host_names, "symmetric": true }))?;
    } else {
        sim::call("heal", json!({ "a": ["bucket"], "b": host_names }))?;
    }
    Ok(())
}

fn take_wal_cell_on(ip: Ipv4Addr, cell: u64, token: u64) -> Result<()> {
    for _ in 0..20 {
        let resp = agent_call(
            ip,
            &json!({
                "op": "CreateCell",
                "tenant": 0,
                "cell": cell,
                "capacity": DEFAULT_CELL_CAPACITY,
                "token": token,
                "kind": "disk",
                "fsync": "wal",
                "ephemeral": false,
                "force_drop_wal": false,
            }),
            Duration::from_secs(4),
        )?;
        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("take_wal_cell_on timed out for cell {cell} on {ip}")
}

fn snapshot_host_boots(hosts: &[(String, Ipv4Addr)]) -> Result<Vec<(u8, u64)>> {
    let mut out = Vec::with_capacity(hosts.len());
    for (i, (name, ip)) in hosts.iter().enumerate() {
        wait_host_healthy(name, *ip, 120)?;
        let boot_id = fetch_host_boot_id(*ip)
            .with_context(|| format!("fetching boot_id for {name} ({ip})"))?;
        out.push(((i + 1) as u8, boot_id));
    }
    Ok(out)
}

fn run_peer_wal_trace_coverage_workload() -> Result<()> {
    let collector = PeerWalTraceCollector::start()?;
    let hosts = setup_hosts()?;
    ensure!(hosts.len() == 3, "peer_wal_trace_coverage requires 3 hosts, got {}", hosts.len());

    // Enter Falsim's structured operation checkpoint before running the six Peer WAL trace
    // scenarios so every branch explores real scheduling interleavings and validates all 6
    // normalized traces independently against `spec_models::peer_wal_trace`.
    let seeds = vec![
        vec![Op::AdvanceTime { millis: 10 }, Op::AdvanceTime { millis: 20 }],
        vec![Op::AdvanceTime { millis: 25 }],
    ];
    let ops = explore_ops(&seeds)?;
    for op in ops {
        if let Op::AdvanceTime { millis } = op {
            std::thread::sleep(Duration::from_millis(u64::from(millis.min(100))));
        }
    }

    let mut coverage = TraceCoverage::default();
    let mut next_token = 10u64;

    // 1. Steady-state & clean detach
    {
        let boots = snapshot_host_boots(&hosts)?;
        let start = collector.mark();
        let (cell, _b1, _b1_inc) =
            create_and_attach_wal_cell(&hosts, &collector, start, &boots, next_token, 1)?;
        next_token += 1;
        set_bucket_partition(&hosts, true)?;
        commit_one_wal(hosts[0].1, cell, 2, true)?;
        commit_one_wal(hosts[0].1, cell, 3, true)?;
        let _ = agent_call(
            hosts[0].1,
            &json!({ "op": "CloseCell", "tenant": 0, "cell": cell, "drop_local": false }),
            Duration::from_secs(4),
        )?;
        set_bucket_partition(&hosts, false)?;
        let detached = collector.wait_for(start, Duration::from_secs(6), |ev| {
            ev.cell == Some((0, cell))
                && matches!(ev.kind, RawPeerWalEventKind::FinishDetach { .. })
        });
        ensure!(detached, "scenario 1 (steady-state): FinishDetach never arrived");
        let raw = collector.snapshot_since(start, &boots)?;
        let trace = normalize_cell_trace(&raw, (0, cell))?;
        let report = validate_intact_trace(&trace).map_err(|err| {
            sdk::always!(false, "peer-wal-trace-steady", "{err}");
            anyhow!("steady-state trace invalid: {err}")
        })?;
        sdk::always!(
            report.final_state.w_steady_peer_ack,
            "peer-wal-witness-steady",
            "steady-state scenario did not witness w_steady_peer_ack"
        );
        ensure!(report.final_state.w_steady_peer_ack, "missing w_steady_peer_ack");
        record_trace_coverage(&mut coverage, &report);
    }

    // 2. Zero-pause handoff (B1 -> B2 during SIGTERM drain under S3 BlackHole)
    {
        let boots = snapshot_host_boots(&hosts)?;
        let start = collector.mark();
        let (cell, b1, _b1_inc) =
            create_and_attach_wal_cell(&hosts, &collector, start, &boots, next_token, 10)?;
        next_token += 1;
        let b1_idx = usize::from(b1 - 1);
        let b1_ip = hosts[b1_idx].1;
        set_bucket_partition(&hosts, true)?;
        let drain_res = std::thread::scope(|scope| -> Result<Value> {
            let drain_handle = scope.spawn(move || {
                agent_call(
                    b1_ip,
                    &json!({ "op": "DrainHost", "wipe_disk": false, "timeout_ms": 15_000 }),
                    Duration::from_secs(18),
                )
            });
            let started = collector.wait_for(start, Duration::from_secs(5), |ev| {
                ev.cell == Some((0, cell))
                    && matches!(ev.kind, RawPeerWalEventKind::StartHandoff { .. })
            });
            ensure!(started, "scenario 2 (handoff): StartHandoff never arrived");
            // Commits while S3 is blackholed and handoff waits on `need_cold` must ack via peers.
            commit_one_wal(hosts[0].1, cell, 11, true)?;
            commit_one_wal(hosts[0].1, cell, 12, true)?;
            set_bucket_partition(&hosts, false)?;
            drain_handle.join().map_err(|_| anyhow!("drain thread panicked"))?
        })?;
        ensure!(
            drain_res.get("ok").and_then(Value::as_bool) == Some(true),
            "scenario 2 DrainHost failed: {drain_res}"
        );
        let drain_pid = drain_res
            .get("pid")
            .and_then(Value::as_u64)
            .context("scenario 2 DrainHost missing pid")?;
        ensure!(
            matches!(
                wait_drain_exit_record(b1_ip, drain_pid, Duration::from_secs(4)),
                Some((0, _))
            ),
            "scenario 2 cladefsd pid {drain_pid} did not exit cleanly"
        );
        let _ = agent_call(
            hosts[0].1,
            &json!({ "op": "CloseCell", "tenant": 0, "cell": cell, "drop_local": false }),
            Duration::from_secs(4),
        )?;
        let detached = collector.wait_for(start, Duration::from_secs(6), |ev| {
            ev.cell == Some((0, cell))
                && matches!(ev.kind, RawPeerWalEventKind::FinishDetach { .. })
        });
        ensure!(detached, "scenario 2 (handoff): FinishDetach never arrived");
        let raw = collector.snapshot_since(start, &boots)?;
        let trace = normalize_cell_trace(&raw, (0, cell))?;
        let report = validate_intact_trace(&trace).map_err(|err| {
            sdk::always!(false, "peer-wal-trace-handoff", "{err}");
            anyhow!("handoff trace invalid: {err}")
        })?;
        sdk::always!(
            report.final_state.w_zero_pause_handoff,
            "peer-wal-witness-handoff",
            "handoff scenario did not witness w_zero_pause_handoff"
        );
        ensure!(report.final_state.w_zero_pause_handoff, "missing w_zero_pause_handoff");
        record_trace_coverage(&mut coverage, &report);
        wait_host_healthy(&hosts[b1_idx].0, b1_ip, 120)?;
    }

    // 3. Writer crash recovery (non-backup survivor takes cell and recovers tail from B1)
    {
        let boots = snapshot_host_boots(&hosts)?;
        let start = collector.mark();
        let (cell, b1, _b1_inc) =
            create_and_attach_wal_cell(&hosts, &collector, start, &boots, next_token, 20)?;
        next_token += 1;
        let taker: u8 = if b1 == 2 { 3 } else { 2 };
        set_bucket_partition(&hosts, true)?;
        commit_one_wal(hosts[0].1, cell, 21, true)?;
        collector.record_crash_host(1);
        sim::call("crash", json!({ "node": hosts[0].0 }))?;
        set_bucket_partition(&hosts, false)?;
        take_wal_cell_on(hosts[usize::from(taker - 1)].1, cell, next_token)?;
        next_token += 1;
        let recovered = collector.wait_for(start, Duration::from_secs(6), |ev| {
            ev.cell == Some((0, cell))
                && matches!(ev.kind, RawPeerWalEventKind::FinishRecovery { .. })
        });
        ensure!(recovered, "scenario 3 (writer crash): FinishRecovery never arrived");
        let raw = collector.snapshot_since(start, &boots)?;
        let trace = normalize_cell_trace(&raw, (0, cell))?;
        let report = validate_intact_trace(&trace).map_err(|err| {
            sdk::always!(false, "peer-wal-trace-writer-crash", "{err}");
            anyhow!("writer-crash recovery trace invalid: {err}")
        })?;
        sdk::always!(
            report.final_state.w_writer_crash_recovered,
            "peer-wal-witness-writer-crash",
            "writer-crash scenario did not witness w_writer_crash_recovered"
        );
        ensure!(report.final_state.w_writer_crash_recovered, "missing w_writer_crash_recovered");
        record_trace_coverage(&mut coverage, &report);
        sim::call("restart", json!({ "node": hosts[0].0 }))?;
        wait_host_healthy(&hosts[0].0, hosts[0].1, 120)?;
    }

    // 4. Backup crash failover (B1 dies, writer fails over to S3 and clears head.wal_peer)
    {
        let boots = snapshot_host_boots(&hosts)?;
        let start = collector.mark();
        let (cell, b1, _b1_inc) =
            create_and_attach_wal_cell(&hosts, &collector, start, &boots, next_token, 30)?;
        next_token += 1;
        let b1_idx = usize::from(b1 - 1);
        collector.record_crash_host(b1);
        sim::call("crash", json!({ "node": hosts[b1_idx].0 }))?;
        commit_one_wal(hosts[0].1, cell, 31, true)?;
        let failover = collector.wait_for(start, Duration::from_secs(6), |ev| {
            ev.cell == Some((0, cell))
                && matches!(ev.kind, RawPeerWalEventKind::FinishFailover { .. })
        });
        ensure!(failover, "scenario 4 (backup crash): FinishFailover never arrived");
        let raw = collector.snapshot_since(start, &boots)?;
        let trace = normalize_cell_trace(&raw, (0, cell))?;
        let report = validate_intact_trace(&trace).map_err(|err| {
            sdk::always!(false, "peer-wal-trace-backup-crash", "{err}");
            anyhow!("backup-crash failover trace invalid: {err}")
        })?;
        sdk::always!(
            report.final_state.w_backup_crash_failover,
            "peer-wal-witness-backup-crash",
            "backup-crash scenario did not witness w_backup_crash_failover"
        );
        ensure!(report.final_state.w_backup_crash_failover, "missing w_backup_crash_failover");
        record_trace_coverage(&mut coverage, &report);
        sim::call("restart", json!({ "node": hosts[b1_idx].0 }))?;
        wait_host_healthy(&hosts[b1_idx].0, hosts[b1_idx].1, 120)?;
    }

    // 5. Orphan self-drain (writer dies, backup B1 drains and self-recovers orphan tail)
    {
        let boots = snapshot_host_boots(&hosts)?;
        let start = collector.mark();
        let (cell, b1, _b1_inc) =
            create_and_attach_wal_cell(&hosts, &collector, start, &boots, next_token, 40)?;
        next_token += 1;
        let b1_idx = usize::from(b1 - 1);
        set_bucket_partition(&hosts, true)?;
        commit_one_wal(hosts[0].1, cell, 41, true)?;
        collector.record_crash_host(1);
        sim::call("crash", json!({ "node": hosts[0].0 }))?;
        set_bucket_partition(&hosts, false)?;
        let drain_res = agent_call(
            hosts[b1_idx].1,
            &json!({ "op": "DrainHost", "wipe_disk": false, "timeout_ms": 15_000 }),
            Duration::from_secs(18),
        )?;
        ensure!(
            drain_res.get("ok").and_then(Value::as_bool) == Some(true),
            "scenario 5 orphan DrainHost failed: {drain_res}"
        );
        let drain_pid = drain_res
            .get("pid")
            .and_then(Value::as_u64)
            .context("scenario 5 DrainHost missing pid")?;
        ensure!(
            matches!(
                wait_drain_exit_record(hosts[b1_idx].1, drain_pid, Duration::from_secs(4)),
                Some((0, _))
            ),
            "scenario 5 cladefsd pid {drain_pid} did not exit cleanly"
        );
        let recovered = collector.wait_for(start, Duration::from_secs(6), |ev| {
            ev.cell == Some((0, cell))
                && matches!(ev.kind, RawPeerWalEventKind::FinishRecovery { orphan_drain: true, .. })
        });
        ensure!(recovered, "scenario 5 (orphan self-drain): FinishRecovery(orphan) never arrived");
        let raw = collector.snapshot_since(start, &boots)?;
        let trace = normalize_cell_trace(&raw, (0, cell))?;
        let report = validate_intact_trace(&trace).map_err(|err| {
            sdk::always!(false, "peer-wal-trace-orphan-drain", "{err}");
            anyhow!("orphan self-drain trace invalid: {err}")
        })?;
        sdk::always!(
            report.final_state.w_orphan_self_drained,
            "peer-wal-witness-orphan-drain",
            "orphan self-drain scenario did not witness w_orphan_self_drained"
        );
        ensure!(report.final_state.w_orphan_self_drained, "missing w_orphan_self_drained");
        record_trace_coverage(&mut coverage, &report);
        sim::call("restart", json!({ "node": hosts[0].0 }))?;
        wait_host_healthy(&hosts[0].0, hosts[0].1, 120)?;
        wait_host_healthy(&hosts[b1_idx].0, hosts[b1_idx].1, 120)?;
    }

    // 6. Double loss declare & force recover (both writer and backup crash; operator declares loss)
    {
        let boots = snapshot_host_boots(&hosts)?;
        let start = collector.mark();
        let (cell, b1, b1_inc) =
            create_and_attach_wal_cell(&hosts, &collector, start, &boots, next_token, 50)?;
        next_token += 1;
        let b1_idx = usize::from(b1 - 1);
        let survivor: u8 = if b1 == 2 { 3 } else { 2 };
        let survivor_ip = hosts[usize::from(survivor - 1)].1;
        set_bucket_partition(&hosts, true)?;
        commit_one_wal(hosts[0].1, cell, 51, true)?;
        collector.record_crash_host(1);
        sim::call("crash", json!({ "node": hosts[0].0 }))?;
        collector.record_crash_host(b1);
        sim::call("crash", json!({ "node": hosts[b1_idx].0 }))?;
        set_bucket_partition(&hosts, false)?;
        let cli_id = b1_inc.display_cli();
        let (rc, out) = driver_run_bin(
            "/app/bin/cladefsctl",
            &["declare-wal-lost", "s3://cladefs", &cli_id, "falsim-trace-double-loss"],
            &[("CLADEFS_PEER_WAL_TRACE_ADDR", TRACE_COLLECTOR_ADDR)],
        )?;
        ensure!(rc == 0, "cladefsctl declare-wal-lost failed (rc={rc}): {out}");
        take_wal_cell_on(survivor_ip, cell, next_token)?;
        let open = agent_call(
            survivor_ip,
            &json!({ "op": "OpenCell", "tenant": 0, "cell": cell }),
            Duration::from_secs(4),
        )?;
        ensure!(open.get("ok").and_then(Value::as_bool) == Some(true), "survivor OpenCell: {open}");
        let commit_mark = collector.mark();
        commit_one_wal(survivor_ip, cell, 52, true)?;
        let acked = collector.wait_for(commit_mark, Duration::from_secs(5), |ev| {
            ev.cell == Some((0, cell))
                && ev.host == u64::from(survivor)
                && matches!(
                    ev.kind,
                    RawPeerWalEventKind::AckViaS3 { .. } | RawPeerWalEventKind::AckViaPeer { .. }
                )
        });
        ensure!(acked, "scenario 6 (double-loss): survivor commit acknowledgement never arrived");
        let raw = collector.snapshot_since(start, &boots)?;
        let trace = normalize_cell_trace(&raw, (0, cell))?;
        let report = validate_intact_trace(&trace).map_err(|err| {
            sdk::always!(false, "peer-wal-trace-double-loss", "{err}");
            anyhow!("double-loss trace invalid: {err}")
        })?;
        sdk::always!(
            report.final_state.w_double_loss_declared,
            "peer-wal-witness-double-loss",
            "double-loss scenario did not witness w_double_loss_declared"
        );
        ensure!(report.final_state.w_double_loss_declared, "missing w_double_loss_declared");
        record_trace_coverage(&mut coverage, &report);
        sim::call("restart", json!({ "node": hosts[0].0 }))?;
        sim::call("restart", json!({ "node": hosts[b1_idx].0 }))?;
        wait_host_healthy(&hosts[0].0, hosts[0].1, 120)?;
        wait_host_healthy(&hosts[b1_idx].0, hosts[b1_idx].1, 120)?;
    }

    let (covered, total, missing) = summarize_trace_coverage(&coverage);
    for action in coverage.observed_counts.keys() {
        record_falsim_hit(&format!("peer_wal_core.{action}"));
    }
    for action in coverage.silent_counts.keys() {
        record_falsim_hit(&format!("peer_wal_silent.{action}"));
    }
    eprintln!(
        "sim-parity[peer-wal-trace]: core_actions={covered}/{total} ({:.1}%) observed={:?} silent={:?} missing={missing:?}",
        (covered as f64 / total as f64) * 100.0,
        coverage.observed_counts,
        coverage.silent_counts,
    );
    sdk::always!(
        covered >= 18,
        "peer-wal-core-action-floor",
        "observed {covered}/{total} Peer WAL core actions (< 18 floor); missing={missing:?}"
    );
    ensure!(
        covered >= 18,
        "expected >= 18 observed Peer WAL core actions, got {covered}/{total} (missing={missing:?})"
    );
    Ok(())
}

fn run_profiles_and_corpus_workload() -> Result<()> {
    let collector = PeerWalTraceCollector::start()?;
    let hosts = setup_hosts()?;
    let mut exec = VmExecutor::new(hosts, false, true).with_trace_collector(collector, false);

    // Build structured seed pool spanning all seeded profiles plus every corpus family.
    let mut seeds: Vec<Vec<Op>> = Vec::new();
    for profile in
        [SeedProfile::PeerWal, SeedProfile::Bases, SeedProfile::Ephemeral, SeedProfile::Swarm]
    {
        let sched = profile.generate(1);
        let ops: Vec<Op> = sched.ops.into_iter().take(28).collect();
        if !ops.is_empty() {
            seeds.push(ops);
        }
    }
    for raw in corpus::peer_wal_seeds().into_iter().take(4) {
        let ops: Vec<Op> = tape::decode_schedule(&raw).ops.into_iter().take(28).collect();
        if !ops.is_empty() {
            seeds.push(ops);
        }
    }
    for raw in corpus::ephemeral_and_handover_seeds().into_iter().take(4) {
        let ops: Vec<Op> = tape::decode_schedule(&raw).ops.into_iter().take(28).collect();
        if !ops.is_empty() {
            seeds.push(ops);
        }
    }
    for raw in corpus::gc_forks_and_cleanup_seeds().into_iter().take(3) {
        let ops: Vec<Op> = tape::decode_schedule(&raw).ops.into_iter().take(28).collect();
        if !ops.is_empty() {
            seeds.push(ops);
        }
    }
    for raw in corpus::core_and_config_seeds().into_iter().take(3) {
        let ops: Vec<Op> = tape::decode_schedule(&raw).ops.into_iter().take(28).collect();
        if !ops.is_empty() {
            seeds.push(ops);
        }
    }
    for aimed in corpus::aimed_seeds().into_iter().take(2) {
        let ops: Vec<Op> = tape::decode_schedule(&aimed.tape).ops.into_iter().take(28).collect();
        if !ops.is_empty() {
            seeds.push(ops);
        }
    }
    for sought in corpus::sought().into_iter().take(2) {
        let raw = (sought.schedule)(1);
        let ops: Vec<Op> = tape::decode_schedule(&raw).ops.into_iter().take(28).collect();
        if !ops.is_empty() {
            seeds.push(ops);
        }
    }

    let ops = explore_ops(&seeds)?;
    exec.mark_disks()?;
    for op in ops {
        exec.execute_op(op)?;
    }
    exec.heal_and_verify_all()
}

/// Says why a workload failed in the run's report, which has only the exit code of one that returns
/// an error.
fn reported(run: Result<()>) -> Result<()> {
    if let Err(err) = &run {
        sdk::always!(false, "model-workload-failed", "{err:#}");
    }
    run
}

/// Runs all 15 `corpus::aimed_seeds()` (14 left-log witnesses + 1 Peer WAL
/// declared-lost witness) on real VMs and recording exact per-record aim satisfaction.
fn run_aimed_corpus_workload() -> Result<()> {
    let collector = PeerWalTraceCollector::start()?;
    let hosts = setup_hosts()?;
    let mut exec = VmExecutor::new(hosts, false, false).with_trace_collector(collector, false);

    let aimed_list = corpus::aimed_seeds();
    let seeds: Vec<Vec<Op>> =
        aimed_list.iter().map(|a| tape::decode_schedule(&a.tape).ops).collect();

    let ops = explore_ops(&seeds)?;
    let matched_idx = seeds.iter().position(|s| s == &ops);
    for op in ops {
        exec.execute_op(op)?;
    }
    exec.heal_and_verify_all()?;

    if let Some(i) = matched_idx {
        let aimed = &aimed_list[i];
        let met = aimed.reaches.iter().all(|m| exec.report.milestones.contains(m));
        let missing: Vec<&str> =
            aimed.reaches.iter().copied().filter(|m| !exec.report.milestones.contains(m)).collect();
        if met {
            record_falsim_hit(&format!("aimed_witness.{i}"));
        }
        eprintln!(
            "sim-parity[aimed-{i}]: met={met} required={:?} missing={missing:?}",
            aimed.reaches
        );
        sdk::sometimes!(met, "aimed-corpus-witness");
    }
    Ok(())
}

/// Versions, readers pinned on them, forks, public bases, shredding and the collector, which at the
/// end must come to find nothing more to take.
fn run_versions_readers_gc_workload() -> Result<()> {
    let hosts = setup_hosts()?;
    let mut exec =
        VmExecutor::new(hosts, false, false).with_verify_gc_quiet(true).with_evacuate_on_heal(true);
    let mut seeds: Vec<Vec<Op>> = corpus::gc_forks_and_cleanup_seeds()
        .iter()
        .map(|raw| tape::decode_schedule(raw).ops)
        .collect();
    let positions = push_sought(&mut seeds, &[8]);
    let ops = explore_ops(&seeds)?;
    let sought = positions.iter().find(|(pos, _)| seeds[*pos] == ops).map(|&(_, si)| si);
    for op in ops {
        exec.execute_op(op)?;
    }
    exec.heal_and_verify_all()?;
    witness_sought(&exec, sought);
    Ok(())
}

/// What operators and managers do to hosts: peers, disks, limits, pauses, rivals, stale managers and
/// faults, and a bucket ratcheted under a cell in use.
fn run_core_and_config_workload() -> Result<()> {
    let hosts = setup_hosts()?;
    let mut exec = VmExecutor::new(hosts, false, false);
    let mut seeds: Vec<Vec<Op>> =
        corpus::core_and_config_seeds().iter().map(|raw| tape::decode_schedule(raw).ops).collect();
    seeds.push(vec![
        create_disk(SimFsync::Ordered, false),
        write_4k(0, SimCommit::Uploaded, 2, 41),
        Op::RatchetBucket,
        write_4k(0, SimCommit::Uploaded, 1, 44),
        Op::DiskGovernance { host: 1, action: DiskGovAction::CapAndClear },
        Op::GovernorPressure { host: 1, action: PressureAction::TightDisk { mib: 40 } },
        Op::GovernorPressure { host: 1, action: PressureAction::LiftAll },
        Op::TakeCell { cell_idx: 0, target_host: 2, force_drop_wal: false },
        Op::StaleManagerAsk { cell_idx: 0, host: 1, ask: StaleAsk::TakeBackOldToken, pause: false },
        Op::StaleManagerAsk { cell_idx: 0, host: 1, ask: StaleAsk::Sync, pause: true },
        Op::StaleManagerAsk { cell_idx: 0, host: 1, ask: StaleAsk::Delete, pause: false },
        Op::GuestReadVerify { cell_idx: 0 },
    ]);
    for op in explore_ops(&seeds)? {
        exec.execute_op(op)?;
    }
    exec.heal_and_verify_all()
}

/// The schedule that `wsi_PW4RiUM-er1HHoKP` was found by.
fn run_stat_after_restart_workload() -> Result<()> {
    let hosts = setup_hosts()?;
    let mut exec = VmExecutor::new(hosts, false, false);
    exec.stat_at_once = true;
    let first = corpus::core_and_config_seeds().into_iter().next().context("no such schedule")?;
    for op in explore_ops(&[tape::decode_schedule(&first).ops])? {
        exec.execute_op(op)?;
    }
    // Or it passed without asking: its one schedule restarts a daemon and has to get that far.
    let asked = exec.report.milestones.contains("reopened_after_restart");
    sdk::always!(asked, "stat-after-restart-not-asked", "no StatCell was asked after a restart");
    ensure!(asked, "no StatCell was asked after a restart");
    exec.heal_and_verify_all()
}

/// Peer WALs whose writer, backup or both are lost.
fn run_peer_wal_corpus_workload() -> Result<()> {
    let collector = PeerWalTraceCollector::start()?;
    let hosts = setup_hosts()?;
    let mut exec = VmExecutor::new(hosts, false, false).with_trace_collector(collector, false);
    // A search runs its schedules in order, one a branch: those for what none else reaches first.
    let mut seeds: Vec<Vec<Op>> = Vec::new();
    // As `peer_wal_gone_seeds` has it, but for the bucket, back only once both hosts are lost: a
    // real uploader empties the Peer WAL in the time that a crash takes here.
    let lose = |host| Op::CrashHost { host, lose_disk: true, restart_now: false };
    let take = |target_host| Op::TakeCell { cell_idx: 0, target_host, force_drop_wal: false };
    seeds.push(vec![
        create_disk(SimFsync::Wal, false),
        Op::GuestOpen { cell_idx: 0 },
        write_4k(0, SimCommit::Uploaded, 1, 0x41),
        write_4k(0, SimCommit::Ordered, 1, 0x42),
        Op::BucketFault { level: BucketFaultLevel::BlackHole },
        write_4k(0, SimCommit::Ordered, 1, 0x43),
        lose(1),
        lose(2),
        Op::BucketFault { level: BucketFaultLevel::Healthy },
        take(3),
        Op::DeclareWalLost { cell_idx: 0 },
        Op::RestartHost { host: 1 },
        take(3),
        Op::GuestReadVerify { cell_idx: 0 },
        Op::SyncCell { cell_idx: 0 },
    ]);
    let positions = push_sought(&mut seeds, &[7]);
    seeds.extend(corpus::peer_wal_seeds().iter().map(|raw| tape::decode_schedule(raw).ops));
    let ops = explore_ops(&seeds)?;
    let sought = positions.iter().find(|(pos, _)| seeds[*pos] == ops).map(|&(_, si)| si);
    for op in ops {
        exec.execute_op(op)?;
    }
    exec.heal_and_verify_all()?;
    witness_sought(&exec, sought);
    Ok(())
}

fn create_disk(fsync: SimFsync, ephemeral: bool) -> Op {
    Op::CreateCell {
        host: 1,
        tenant: 0,
        kind: SimCellKind::Disk,
        fsync,
        ephemeral,
        large_cap: false,
        short_upload_interval: false,
    }
}

fn write_4k(cell_idx: u8, commit: SimCommit, burst_len: u8, salt: u8) -> Op {
    Op::GuestWriteCommit { cell_idx, commit, size: WriteSize::Block4K, burst_len, salt }
}

/// Adds the first schedule of each of these `corpus::sought()` families: where each is.
fn push_sought(seeds: &mut Vec<Vec<Op>>, families: &[usize]) -> Vec<(usize, usize)> {
    let sought = corpus::sought();
    families
        .iter()
        .map(|&family| {
            seeds.push(tape::decode_schedule(&(sought[family].schedule)(1)).ops);
            (seeds.len() - 1, family)
        })
        .collect()
}

/// Notes whether a run of the unchanged first schedule of `family` reached all that it is for.
fn witness_sought(exec: &VmExecutor, family: Option<usize>) {
    let Some(family) = family else { return };
    let reaches = corpus::sought()[family].reaches;
    let met = reaches.iter().all(|m| exec.report.milestones.contains(m));
    if met {
        record_falsim_hit(&format!("sought_witness.{family}"));
    }
    eprintln!("sim-parity[sought-{family}]: met={met} required={reaches:?}");
    sdk::sometimes!(met, "sought-corpus-witness");
}

/// The corpus's schedules of ephemeral cells and hand-overs. Apart from
/// [`run_handover_and_sought_workload`]'s and in two halves, as one search takes no more than 64 KiB
/// of schedules.
fn run_handover_corpus_workload(half: usize) -> Result<()> {
    let collector = PeerWalTraceCollector::start()?;
    let hosts = setup_hosts()?;
    let mut exec = VmExecutor::new(hosts, false, false).with_trace_collector(collector, false);
    let corpus = corpus::ephemeral_and_handover_seeds();
    let seeds: Vec<Vec<Op>> = corpus
        .chunks(corpus.len().div_ceil(2))
        .nth(half)
        .context("the corpus has two halves")?
        .iter()
        .map(|raw| tape::decode_schedule(raw).ops)
        .collect();
    for op in explore_ops(&seeds)? {
        exec.execute_op(op)?;
    }
    exec.heal_and_verify_all()
}

/// Hand-overs: each action, several cells at once, and all that a VM can have happen beside one.
fn run_handover_and_sought_workload() -> Result<()> {
    let collector = PeerWalTraceCollector::start()?;
    let hosts = setup_hosts()?;
    let mut exec = VmExecutor::new(hosts, false, false).with_trace_collector(collector, false);

    let mut seeds: Vec<Vec<Op>> = Vec::new();
    // Targeted disturbed-handover schedules covering every real-VM `During::*` variant +
    // `with_others: true` (`cells_moved_together`).
    let make_disturbed = |during: During, ephemeral: bool, with_others: bool| -> Vec<Op> {
        let commit = if ephemeral { SimCommit::Ordered } else { SimCommit::Uploaded };
        vec![
            create_disk(SimFsync::Ordered, ephemeral),
            create_disk(SimFsync::Ordered, ephemeral),
            write_4k(0, commit, 1, 90),
            write_4k(1, commit, 1, 91),
            Op::HandoverCell {
                cell_idx: 0,
                target_host: 2,
                action: HandoverAction::CommitWithoutPreCopy,
                with_others,
                beside: Beside { after: 1, during },
            },
            Op::NetworkFault { kind: NetFaultKind::Heal },
            Op::GuestReadVerify { cell_idx: 0 },
        ]
    };
    for (during, ephemeral, with_others) in [
        (During::Nothing, true, true),
        (During::CrashSource, false, true),
        (During::CrashTarget, false, false),
        (During::LoseSource, false, false),
        (During::LoseTarget, true, false),
        (During::StopSource, false, false),
        (During::StopTarget, false, false),
        (During::CutPeers, false, false),
        (During::Abort, false, false),
        (During::Again, false, false),
        (During::OpenOnSource, false, false),
        (During::OpenOnTarget, false, false),
        (During::DeleteOnSource, true, false),
        (During::TakeOnTarget, false, false),
        (During::DecommissionTarget, true, false),
    ] {
        seeds.push(make_disturbed(during, ephemeral, with_others));
    }

    // Persistent handover (PreCopyAndCancel, StartAndAbort, PreCopyAndCommit, CommitWithoutPreCopy)
    // plus unopened cell host drain (`unopened_cell_host_drained`, `host_drained_disk_lost`).
    seeds.push(vec![
        Op::CreateCell {
            host: 1,
            tenant: 0,
            kind: SimCellKind::Disk,
            fsync: SimFsync::Ordered,
            ephemeral: false,
            large_cap: false,
            short_upload_interval: false,
        },
        Op::GuestOpen { cell_idx: 0 },
        Op::GuestWriteCommit {
            cell_idx: 0,
            commit: SimCommit::Ordered,
            size: WriteSize::Block4K,
            burst_len: 2,
            salt: 71,
        },
        Op::HandoverCell {
            cell_idx: 0,
            target_host: 2,
            action: HandoverAction::PreCopyAndCancel,
            with_others: false,
            beside: Beside::WAIT,
        },
        Op::HandoverCell {
            cell_idx: 0,
            target_host: 2,
            action: HandoverAction::StartAndAbort,
            with_others: false,
            beside: Beside::WAIT,
        },
        Op::HandoverCell {
            cell_idx: 0,
            target_host: 2,
            action: HandoverAction::PreCopyAndCommit,
            with_others: false,
            beside: Beside::WAIT,
        },
        Op::DrainHost { host: 2, restart_after: true, lose_disk: true },
        Op::TakeCell { cell_idx: 0, target_host: 3, force_drop_wal: false },
        Op::GuestReadVerify { cell_idx: 0 },
    ]);

    let positions = push_sought(&mut seeds, &[6]);
    let ops = explore_ops(&seeds)?;
    let sought = positions.iter().find(|(pos, _)| seeds[*pos] == ops).map(|&(_, si)| si);
    for op in ops {
        exec.execute_op(op)?;
    }
    exec.heal_and_verify_all()?;
    witness_sought(&exec, sought);
    Ok(())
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
    ModelCluster::new("wal_preserve_on_take_intact")
        .hosts(3)
        .peer_wal_trace()
        .no_buggify()
        .default_branches(8)
        .virtual_ms(30_000)
        .check_coverage(|cov| check_daemon_probes(cov, &["bucket_head_take_cas"]))
        .suite()
)]
fn wal_preserve_on_take_intact() -> Result<()> {
    run_wal_preserve_on_take_workload()
}

#[falsim_test::test(
    ModelCluster::new("wal_preserve_on_take_mutant_needs_rule")
        .hosts(3)
        .peer_wal_trace()
        .no_buggify()
        .default_branches(8)
        .virtual_ms(30_000)
        .host_env(&["CLADEFS_FALSIM_DISABLE_RULE=wal_preserve_on_take"])
        .suite()
)]
#[ignore = "paired mutant proof: expects wal-preserve-on-take failure with wal_preserve_on_take disabled"]
fn wal_preserve_on_take_mutant_needs_rule() -> Result<()> {
    run_wal_preserve_on_take_workload()
}

#[falsim_test::test(
    ModelCluster::new("peer_wal_trace_coverage")
        .hosts(3)
        .peer_wal_trace()
        .no_buggify()
        .default_branches(4)
        .virtual_ms(60_000)
        .check_coverage(|cov| check_daemon_probes(cov, &["bucket_head_take_cas"]))
        .suite()
)]
fn peer_wal_trace_coverage() -> Result<()> {
    run_peer_wal_trace_coverage_workload()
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
    reported(run_corpus_ops_workload())
}

#[falsim_test::test(
    ModelCluster::new("model_profiles_and_corpus")
        .hosts(3)
        .peer_wal_trace()
        .default_branches(16)
        .virtual_ms(35_000)
        .nemesis()
        .suite()
)]
fn model_profiles_and_corpus() -> Result<()> {
    reported(run_profiles_and_corpus_workload())
}

#[falsim_test::test(
    ModelCluster::new("model_aimed_corpus")
        .hosts(3)
        .peer_wal_trace()
        .no_buggify()
        .alternating_zones()
        .default_branches(16)
        .virtual_ms(120_000)
        .suite()
)]
fn model_aimed_corpus() -> Result<()> {
    reported(run_aimed_corpus_workload())
}

#[falsim_test::test(
    ModelCluster::new("model_versions_readers_gc")
        .hosts(3)
        .no_buggify()
        .default_branches(20)
        .virtual_ms(120_000)
        .suite()
)]
fn model_versions_readers_gc() -> Result<()> {
    reported(run_versions_readers_gc_workload())
}

#[falsim_test::test(
    ModelCluster::new("model_core_and_config")
        .hosts(3)
        .jbod()
        .storage_14()
        .no_buggify()
        .default_branches(16)
        .virtual_ms(120_000)
        .suite()
)]
fn model_core_and_config() -> Result<()> {
    reported(run_core_and_config_workload())
}

#[falsim_test::test(
    ModelCluster::new("model_peer_wal_corpus")
        .hosts(3)
        .peer_wal_trace()
        .no_buggify()
        .alternating_zones()
        .default_branches(48)
        .virtual_ms(120_000)
        .suite()
)]
fn model_peer_wal_corpus() -> Result<()> {
    reported(run_peer_wal_corpus_workload())
}

#[falsim_test::test(
    ModelCluster::new("model_handover_and_sought")
        .hosts(3)
        .peer_wal_trace()
        .no_buggify()
        .alternating_zones()
        .default_branches(32)
        .virtual_ms(120_000)
        .suite()
)]
fn model_handover_and_sought() -> Result<()> {
    reported(run_handover_and_sought_workload())
}

#[falsim_test::test(
    ModelCluster::new("model_handover_corpus_first")
        .hosts(3)
        .peer_wal_trace()
        .alternating_zones()
        .no_buggify()
        .default_branches(29)
        .virtual_ms(120_000)
        .suite()
)]
fn model_handover_corpus_first() -> Result<()> {
    reported(run_handover_corpus_workload(0))
}

#[falsim_test::test(
    ModelCluster::new("model_handover_corpus_second")
        .hosts(3)
        .peer_wal_trace()
        .alternating_zones()
        .no_buggify()
        .default_branches(29)
        .virtual_ms(120_000)
        .suite()
)]
fn model_handover_corpus_second() -> Result<()> {
    reported(run_handover_corpus_workload(1))
}

#[falsim_test::test(
    ModelCluster::new("stat_after_restart_needs_fix")
        .hosts(3)
        .jbod()
        .storage_14()
        .no_buggify()
        .default_branches(1)
        .virtual_ms(120_000)
        .suite()
)]
#[ignore = "expected to fail until wsi_PW4RiUM-er1HHoKP is fixed: StatCell waits for its own hold"]
fn stat_after_restart_needs_fix() -> Result<()> {
    run_stat_after_restart_workload()
}
