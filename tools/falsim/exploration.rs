// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host discovery and guest execution use the same libtest cases.
mod ebpf;
mod fixture;

use anyhow::{Context, Result, bail, ensure};
use bucket_cell::buggify::falsim_device;
use falsim_harness::chaos_client::{self, OrchestrateOptions};
use falsim_harness::chaos_oracle::{self, ChaosOracleOptions};
use falsim_harness::cluster_audit::{self, ClusterAuditOptions};
use falsim_test::sim;
use fixture::{Cluster, check};
use serde_json::{Value, json};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::FileTypeExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MASTER_KEY: &str = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20";
const VM_HANDOVER_DISK_BYTES: u64 = 134_217_728;
const MAX_EXEC_HEADER_BYTES: usize = 1024;
const MAX_EXEC_OUTPUT_BYTES: usize = 256 * 1024;

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_owned())
}

fn env_parse<T: std::str::FromStr>(key: &str, default: T) -> Result<T> {
    match std::env::var(key) {
        Ok(raw) if !raw.is_empty() => {
            raw.parse().map_err(|_| anyhow::anyhow!("invalid {key}={raw:?}"))
        }
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(default),
        Err(err) => Err(err.into()),
    }
}

fn ensure_falsim_devices() -> Result<()> {
    ensure!(
        std::fs::metadata("/dev/falsim")?.file_type().is_char_device(),
        "missing Falsim device"
    );
    ensure!(std::fs::metadata("/dev/falsim-cov")?.len() > 0, "empty coverage region");
    Ok(())
}

fn report_fail(id: &str, tag: &str, msg: &str) {
    falsim_device::always_fail(id, msg);
    eprintln!("{tag} id={id} msg={msg}");
}

fn agent_health(ip: Ipv4Addr) -> Result<String> {
    let timeout = Duration::from_secs(2);
    let mut socket = TcpStream::connect_timeout(&(ip, 9100).into(), timeout)?;
    socket.set_read_timeout(Some(timeout))?;
    socket.set_write_timeout(Some(timeout))?;
    socket.write_all(b"HEALTH\n")?;
    let mut response = String::new();
    BufReader::new(socket.take(4096)).read_line(&mut response)?;
    Ok(response)
}

enum ExecReply {
    Ok(i32, String),
    Timeout(String),
    Truncated { rc: Option<i32>, body: String, err: String },
    Unreachable(String),
}

fn read_bounded_line(
    reader: &mut BufReader<TcpStream>,
    deadline: Instant,
    max_bytes: usize,
) -> std::io::Result<String> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "header read timed out"));
        };
        if remaining.is_zero() {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "header read timed out"));
        }
        reader.get_ref().set_read_timeout(Some(remaining))?;
        match reader.read(&mut byte) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "EOF before EXEC response header newline",
                ));
            }
            Ok(_) => {
                line.push(byte[0]);
                if byte[0] == b'\n' {
                    return Ok(String::from_utf8_lossy(&line).into_owned());
                }
                if line.len() >= max_bytes {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "EXEC response header exceeded limit",
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

fn read_exact_bounded(
    reader: &mut BufReader<TcpStream>,
    len: usize,
    deadline: Instant,
) -> std::result::Result<Vec<u8>, (Vec<u8>, std::io::Error)> {
    let mut buf = Vec::with_capacity(len.min(4096));
    let mut chunk = [0u8; 4096];
    while buf.len() < len {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err((
                buf,
                std::io::Error::new(std::io::ErrorKind::TimedOut, "body read timed out"),
            ));
        };
        if remaining.is_zero() {
            return Err((
                buf,
                std::io::Error::new(std::io::ErrorKind::TimedOut, "body read timed out"),
            ));
        }
        if let Err(err) = reader.get_ref().set_read_timeout(Some(remaining)) {
            return Err((buf, err));
        }
        let want = (len - buf.len()).min(chunk.len());
        match reader.read(&mut chunk[..want]) {
            Ok(0) => {
                let got = buf.len();
                return Err((
                    buf,
                    std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        format!("truncated EXEC body ({got} of {len} bytes)"),
                    ),
                ));
            }
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err((buf, err)),
        }
    }
    Ok(buf)
}

fn agent_exec_with_timeout(
    ip: Ipv4Addr,
    timeout_ms: u64,
    reply_timeout: Duration,
    cmd: &str,
) -> ExecReply {
    let mut stream = match TcpStream::connect_timeout(&(ip, 9100).into(), Duration::from_secs(2)) {
        Ok(s) => s,
        Err(err) => return ExecReply::Unreachable(format!("connect {ip}:9100: {err}")),
    };
    if let Err(err) = stream.set_write_timeout(Some(Duration::from_secs(2))) {
        return ExecReply::Unreachable(format!("set_write_timeout {ip}:9100: {err}"));
    }

    let req = format!("EXEC {timeout_ms} {cmd}\n");
    if let Err(err) = stream.write_all(req.as_bytes()).and_then(|()| stream.flush()) {
        return ExecReply::Unreachable(format!("write {ip}:9100: {err}"));
    }

    let deadline = Instant::now() + reply_timeout;
    let mut reader = BufReader::new(stream);
    let hdr = match read_bounded_line(&mut reader, deadline, MAX_EXEC_HEADER_BYTES) {
        Ok(h) => h,
        Err(err) => return ExecReply::Unreachable(format!("read header {ip}:9100: {err}")),
    };
    let parts: Vec<&str> = hdr.split_whitespace().collect();
    match parts.as_slice() {
        ["RC", rc_s, len_s] => {
            let Ok(rc) = rc_s.parse::<i32>() else {
                return ExecReply::Unreachable(format!(
                    "malformed RC code from {ip}:9100: {:?}",
                    hdr.trim()
                ));
            };
            let Ok(len) = len_s.parse::<usize>() else {
                return ExecReply::Unreachable(format!(
                    "malformed RC length from {ip}:9100: {:?}",
                    hdr.trim()
                ));
            };
            if len > MAX_EXEC_OUTPUT_BYTES {
                return ExecReply::Unreachable(format!(
                    "oversized RC body from {ip}:9100: {len} > {MAX_EXEC_OUTPUT_BYTES}"
                ));
            }
            match read_exact_bounded(&mut reader, len, deadline) {
                Ok(buf) => ExecReply::Ok(rc, String::from_utf8_lossy(&buf).into_owned()),
                Err((partial, err)) => ExecReply::Truncated {
                    rc: Some(rc),
                    body: String::from_utf8_lossy(&partial).into_owned(),
                    err: format!("read RC body {ip}:9100: {err}"),
                },
            }
        }
        ["TIMEOUT", len_s] => {
            let Ok(len) = len_s.parse::<usize>() else {
                return ExecReply::Unreachable(format!(
                    "malformed TIMEOUT length from {ip}:9100: {:?}",
                    hdr.trim()
                ));
            };
            if len > MAX_EXEC_OUTPUT_BYTES {
                return ExecReply::Unreachable(format!(
                    "oversized TIMEOUT body from {ip}:9100: {len} > {MAX_EXEC_OUTPUT_BYTES}"
                ));
            }
            match read_exact_bounded(&mut reader, len, deadline) {
                Ok(buf) => ExecReply::Timeout(String::from_utf8_lossy(&buf).into_owned()),
                Err((partial, err)) => ExecReply::Truncated {
                    rc: None,
                    body: String::from_utf8_lossy(&partial).into_owned(),
                    err: format!("read TIMEOUT body {ip}:9100: {err}"),
                },
            }
        }
        _ => ExecReply::Unreachable(format!("malformed reply from {ip}:9100: {:?}", hdr.trim())),
    }
}

fn agent_exec(ip: Ipv4Addr, timeout_ms: u64, cmd: &str) -> ExecReply {
    agent_exec_with_timeout(
        ip,
        timeout_ms,
        Duration::from_millis(timeout_ms.saturating_add(5_000)),
        cmd,
    )
}

// Match the original `uffd_commit_vq.sh` bounded reply cap (`ceil(timeout_ms/1000) + 2`,
// clamped to 3..=7s) so stalled connections under nemesis partitions do not consume the suite's
// 20-second virtual budget before drain recovery and cluster audit.
fn uffd_agent_exec(ip: Ipv4Addr, timeout_ms: u64, cmd: &str) -> ExecReply {
    let reply_secs = timeout_ms.div_ceil(1_000).saturating_add(2).clamp(3, 7);
    agent_exec_with_timeout(ip, timeout_ms, Duration::from_secs(reply_secs), cmd)
}

fn agent_exec_checked(ip: Ipv4Addr, timeout_ms: u64, cmd: &str) -> Result<String> {
    match agent_exec(ip, timeout_ms, cmd) {
        ExecReply::Ok(0, body) => Ok(body),
        ExecReply::Ok(rc, body) => {
            eprintln!("agent_exec {ip} rc={rc}: {body}");
            bail!("command on {ip} exited with rc={rc}")
        }
        ExecReply::Timeout(body) => {
            eprintln!("agent_exec {ip} timeout: {body}");
            bail!("command on {ip} timed out after {timeout_ms}ms")
        }
        ExecReply::Truncated { rc, body, err } => {
            eprintln!("agent_exec {ip} truncated (rc={rc:?}): {err}\n{body}");
            bail!("truncated reply from {ip}: {err}")
        }
        ExecReply::Unreachable(err) => {
            eprintln!("agent_exec {ip} unreachable: {err}");
            bail!("host {ip} unreachable: {err}")
        }
    }
}

fn first_token(text: &str) -> Option<&str> {
    text.split_whitespace().next()
}

fn wait_host_ready(ip: Ipv4Addr, tries: usize) -> Result<()> {
    for _ in 0..tries {
        // The host agent starts concurrently with this test. Refused connections
        // during boot are expected, but a reported daemon panic is terminal.
        if let Ok(response) = agent_health(ip) {
            if response.starts_with("PANIC") {
                report_fail("cladefsd_panic", "DRIVER_FAIL", &format!("host={ip} {response}"));
                bail!("{ip}: {response}");
            }
            if response.starts_with("OK") {
                return Ok(());
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("host {ip} never became healthy")
}

/// Ask `cladefs-chaos-client agent` on `ip:9101` to close all cached `CellClient` handles so
/// no lingering test-agent pidfd holds a draining `cladefsd` open (TASK-79.100). Returns `true`
/// only when the agent acknowledged `CloseAllCells` with `ok: true`.
fn close_agent_cells(ip: Ipv4Addr) -> bool {
    let timeout = Duration::from_secs(2);
    let Ok(mut stream) = TcpStream::connect_timeout(&(ip, 9101).into(), timeout) else {
        return false;
    };
    if stream.set_read_timeout(Some(timeout)).is_err()
        || stream.set_write_timeout(Some(timeout)).is_err()
    {
        return false;
    }
    if stream.write_all(b"{\"op\":\"CloseAllCells\"}\n").and_then(|()| stream.flush()).is_err() {
        return false;
    }
    let mut line = String::new();
    let Ok(n) = BufReader::new(stream.take(4096)).read_line(&mut line) else {
        return false;
    };
    if n == 0 {
        return false;
    }
    serde_json::from_str::<Value>(line.trim())
        .ok()
        .and_then(|v| v.get("ok").and_then(Value::as_bool))
        == Some(true)
}

/// Check whether `host-a` can reach the S3 mock endpoint (`10.0.0.1:9000`) — used to distinguish
/// a genuine `cladefsd` SIGTERM drain hang from an active nemesis S3 partition preventing
/// `host.unuploaded` from flushing (mirroring `cladefs-cluster-audit host`).
fn host_can_reach_s3(ip: Ipv4Addr) -> bool {
    matches!(
        uffd_agent_exec(
            ip,
            1_000,
            "printf '' | nc -w 1 10.0.0.1 9000 >/dev/null 2>&1 && echo REACHABLE || echo BLOCKED",
        ),
        ExecReply::Ok(0, ref body) if body.contains("REACHABLE")
    )
}

/// Wait for `cladefsd` on `ip` to exit `old_pid` after SIGTERM and come back healthy under a new
/// incarnation PID (verifying our boot-scoped `/tmp/uffd-sigterm.<old_pid>` marker, PID change,
/// liveness, both sockets, and `/tmp/cladefsd-exit.<old_pid>` atomically on the host). Returns
/// `Ok(true)` only when the supervisor recorded exit status `0` for `old_pid` in the original boot
/// (a clean SIGTERM drain), and `Ok(false)` when the daemon restarted after a non-zero exit or a
/// cold host replacement came back healthy (even if the replacement reused `old_pid`), so neither
/// case falsely awards `uffd_vq_drain_restarted` or falsely reports `uffd_vq_drain_hang`.
fn wait_host_restarted(ip: Ipv4Addr, old_pid: u32, tries: usize) -> Result<bool> {
    let check_cmd = format!(
        r#"pid="$(cat /run/cladefsd/cladefsd.pid 2>/dev/null || true)"; if [ ! -f /tmp/uffd-sigterm.{old_pid} ]; then if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null && [ -S /run/cladefsd/control.sock ] && [ -S /run/cladefsd/vms.sock ]; then printf 'REPLACED %s\n' "$pid"; fi; elif [ -n "$pid" ] && [ "$pid" != "{old_pid}" ] && kill -0 "$pid" 2>/dev/null && [ -S /run/cladefsd/control.sock ] && [ -S /run/cladefsd/vms.sock ]; then rc="$(awk '{{print $1}}' /tmp/cladefsd-exit.{old_pid} 2>/dev/null || echo missing)"; printf 'RESTARTED %s %s\n' "$pid" "$rc"; fi"#
    );
    for _ in 0..tries {
        if let Ok(response) = agent_health(ip)
            && response.starts_with("PANIC")
        {
            report_fail("cladefsd_panic", "DRIVER_FAIL", &format!("host={ip} {response}"));
            bail!("{ip}: {response}");
        }
        if let ExecReply::Ok(0, body) = uffd_agent_exec(ip, 1_000, &check_cmd)
            && let Some(clean_exit) = body.lines().find_map(|line| {
                if let Some(rest) = line.strip_prefix("REPLACED ") {
                    return rest.trim().parse::<u32>().ok().map(|_| false);
                }
                let mut parts = line.strip_prefix("RESTARTED ")?.split_whitespace();
                let pid = parts.next()?.parse::<u32>().ok()?;
                let rc = parts.next()?;
                (pid != old_pid).then_some(rc == "0")
            })
        {
            return Ok(clean_exit);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("host {ip} pid {old_pid} never drained and restarted healthy")
}

fn check_panics(hosts: &[Ipv4Addr]) -> Result<()> {
    for &host in hosts {
        if let Ok(response) = agent_health(host)
            && response.starts_with("PANIC")
        {
            report_fail("cladefsd_panic", "DRIVER_FAIL", &format!("host={host} {response}"));
            bail!("cladefsd panic on {host}: {response}");
        }
    }
    Ok(())
}

fn wait_and_checkpoint() -> Result<Vec<Ipv4Addr>> {
    ensure_falsim_devices()?;
    let hosts = std::env::var("CHAOS_HOST_IPS")?;
    let hosts =
        hosts.split_whitespace().map(str::parse::<Ipv4Addr>).collect::<Result<Vec<_>, _>>()?;
    ensure!(!hosts.is_empty(), "missing hosts");
    for &host in &hosts {
        wait_host_ready(host, 60)?;
    }
    sim::checkpoint()?;
    Ok(hosts)
}

fn audit_cluster(hosts: &[Ipv4Addr], model: Option<&Value>, wal_drain: bool) -> Result<()> {
    // Multi-host Peer WAL clusters may hold orphaned backup replicas whose writers exited or were
    // partitioned under nemesis; budget sequentially for HTTP/2 peer keepalive detection (5 s +
    // 1 s), `DRAIN_ORPHAN_GRACE` (2 s), and tail upload (~2 s) = 10 s while keeping the tighter
    // 3 s default for `ordered_mode` and single-host suites (still far below `cladefsd`'s 60 s
    // default drain bound on any real drain wedge).
    let check_drain_ms = if wal_drain { 10_000 } else { cluster_audit::DEFAULT_CLUSTER_DRAIN_MS };
    let opts = ClusterAuditOptions {
        bucket: env_or("CHAOS_AUDIT_BUCKET", cluster_audit::DEFAULT_BUCKET),
        hosts: hosts.iter().map(|h| format!("{h}:9100")).collect(),
        check_drain_ms,
        ..ClusterAuditOptions::default()
    };
    cluster_audit::audit_cluster(&opts, model)
}

/// Run the concurrent in-process chaos client followed by an independent in-memory cluster audit.
fn chaos_client(suite: &str, zones: &[&str]) -> Result<()> {
    let hosts = wait_and_checkpoint()?;
    let budget_ms: u64 = std::env::var("CHAOS_BUDGET_MS")
        .context("reading CHAOS_BUDGET_MS")?
        .parse()
        .context("parsing CHAOS_BUDGET_MS")?;
    let model = chaos_client::orchestrate(OrchestrateOptions {
        hosts: hosts.iter().map(|h| format!("{h}:9101")).collect(),
        zones: zones.iter().copied().map(String::from).collect(),
        suite: suite.to_owned(),
        workers: 4,
        budget_ms,
        stop: None,
    })?;
    let wal_drain = hosts.len() >= 2 && suite != "ordered_mode";
    audit_cluster(&hosts, Some(&model), wal_drain)
}

/// Run the serial chaos oracle in-process, verifying each operation against its model.
fn chaos_oracle(suite: &str) -> Result<()> {
    let hosts = wait_and_checkpoint()?;
    ensure!(hosts.len() >= 2, "chaos_oracle requires at least 2 hosts (got {})", hosts.len());
    chaos_oracle::run(ChaosOracleOptions {
        host_a: format!("{}:9100", hosts[0]),
        host_b: format!("{}:9100", hosts[1]),
        ops: 36,
        suite: suite.to_owned(),
        budget_ms: 3000,
    })
}

fn dump_log_tail(path: &str, lines: usize) {
    if let Ok(raw) = std::fs::read(path) {
        let text = String::from_utf8_lossy(&raw);
        let all: Vec<&str> = text.lines().collect();
        let start = all.len().saturating_sub(lines);
        for line in &all[start..] {
            eprintln!("{line}");
        }
    }
}

fn parse_kv_u64(line: &str, key: &str) -> Option<u64> {
    let prefix = format!("{key}=");
    line.split_whitespace().find_map(|tok| tok.strip_prefix(&prefix)?.parse::<u64>().ok())
}

// Hand a persistent disk cell over from `src` to `dst` via `CellMove`, retrying across transient
// nemesis partitions/pauses and aborting cleanly if `start` succeeded on `src` and `receive`
// failed.
fn handover_cell(
    hosts: &[Ipv4Addr],
    src: Ipv4Addr,
    dst: Ipv4Addr,
    cell: &str,
    src_tok: u64,
    dst_tok: u64,
) -> Result<bool> {
    let src_peer = format!("{src}:7000");
    for _ in 0..6 {
        check_panics(hosts)?;
        // Read for each plan: a target whose daemon started anew is another host.
        let incarnation_cmd = "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-memory-driver move incarnation \
                               /run/cladefsd/control.sock";
        let Ok(incarnation_out) = agent_exec_checked(dst, 8_000, incarnation_cmd) else {
            std::thread::sleep(Duration::from_millis(250));
            continue;
        };
        let Some(dst_inc) = first_token(&incarnation_out).map(str::to_owned) else {
            std::thread::sleep(Duration::from_millis(250));
            continue;
        };
        let plan_cmd = format!(
            "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-memory-driver move plan-persistent \
             /run/cladefsd/control.sock {cell} {src_peer} {src_tok} {dst_tok} {dst_inc}"
        );
        let Ok(plan_out) = agent_exec_checked(src, 8_000, &plan_cmd) else {
            std::thread::sleep(Duration::from_millis(250));
            continue;
        };
        let Some(plan) = first_token(&plan_out).map(str::to_owned) else {
            std::thread::sleep(Duration::from_millis(250));
            continue;
        };

        // Best-effort pre-copy (may be interrupted by nemesis; start+receive still transfers).
        let _ = agent_exec(
            dst,
            10_000,
            &format!(
                "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-memory-driver move pre-copy \
                 /run/cladefsd/control.sock {plan}"
            ),
        );

        let Ok(quiesced_out) = agent_exec_checked(
            src,
            8_000,
            &format!(
                "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-memory-driver move quiesce \
                 /run/cladefsd/control.sock {plan}"
            ),
        ) else {
            std::thread::sleep(Duration::from_millis(250));
            continue;
        };
        let Some(quiesced) = first_token(&quiesced_out).map(str::to_owned) else {
            std::thread::sleep(Duration::from_millis(250));
            continue;
        };

        let Ok(offered_out) = agent_exec_checked(
            src,
            10_000,
            &format!(
                "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-memory-driver move start \
                 /run/cladefsd/control.sock {quiesced}"
            ),
        ) else {
            std::thread::sleep(Duration::from_millis(250));
            continue;
        };
        let Some(offered) = first_token(&offered_out).map(str::to_owned) else {
            std::thread::sleep(Duration::from_millis(250));
            continue;
        };

        if agent_exec_checked(
            dst,
            15_000,
            &format!(
                "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-memory-driver move receive \
                 /run/cladefsd/control.sock {offered}"
            ),
        )
        .is_ok()
        {
            // Best-effort finish on source; once receive succeeded, target owns the cell.
            let _ = agent_exec(
                src,
                8_000,
                &format!(
                    "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-memory-driver move finish \
                     /run/cladefsd/control.sock {offered}"
                ),
            );
            return Ok(true);
        }

        // Receive failed (e.g., partition): ask source to abort so we learn whether target moved it.
        if let Ok(aborted_out) = agent_exec_checked(
            src,
            8_000,
            &format!(
                "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-memory-driver move abort \
                 /run/cladefsd/control.sock {offered}"
            ),
        ) && first_token(&aborted_out) == Some("MOVED")
        {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(false)
}

// Drain and replace a host pod after migrating its VM off: removes the departing host from the
// surviving host's peer list, sends SIGTERM with `/tmp/pod-wipe-on-restart` so cladefsd drains
// clean and boots a fresh empty-disk pod incarnation, then restores the peer list.
fn drain_and_replace_pod(hosts: &[Ipv4Addr], depart: Ipv4Addr, survivor: Ipv4Addr) -> Result<()> {
    // Best-effort peer list shrink before draining `depart`; partitions may drop this RPC.
    let _ = agent_exec(
        survivor,
        4_000,
        &format!(
            "cladefsctl --socket /run/cladefsd/control.sock --timeout 3 set-peers {survivor}:7000"
        ),
    );
    let drain_cmd = r#"touch /tmp/pod-wipe-on-restart; PID=$(cat /run/cladefsd/cladefsd.pid 2>/dev/null || true); if [ -n "$PID" ]; then kill -TERM "$PID" 2>/dev/null || true; _i=0; while [ "$_i" -lt 100 ] && kill -0 "$PID" 2>/dev/null; do sleep 0.05; _i=$((_i + 1)); done; if kill -0 "$PID" 2>/dev/null; then rm -f /tmp/pod-wipe-on-restart; echo "DRAIN_TIMEOUT"; exit 1; fi; fi; echo "DRAIN_OK""#;
    let drain_timed_out = match agent_exec(depart, 8_000, drain_cmd) {
        ExecReply::Ok(_, body) | ExecReply::Timeout(body) | ExecReply::Truncated { body, .. } => {
            body.contains("DRAIN_TIMEOUT")
        }
        ExecReply::Unreachable(_) => false,
    };
    if drain_timed_out {
        check_panics(hosts)?;
        eprintln!("vm_handover: pod drain on {depart} timed out (likely partitioned); continuing");
        return Ok(());
    }
    check_panics(hosts)?;
    if wait_host_ready(depart, 80).is_ok() {
        let all_peers = "10.0.0.2:7000 10.0.0.3:7000";
        // Best-effort peer list restoration after replacement pod comes up.
        let _ = agent_exec(
            survivor,
            4_000,
            &format!(
                "cladefsctl --socket /run/cladefsd/control.sock --timeout 3 set-peers {all_peers}"
            ),
        );
        let _ = agent_exec(
            depart,
            4_000,
            &format!(
                "cladefsctl --socket /run/cladefsd/control.sock --timeout 3 set-peers {all_peers}"
            ),
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Concurrent chaos-client + independent cluster audit suites
// ---------------------------------------------------------------------------

#[falsim_test::test(
    Cluster::standard("k8s_rolling_churn")
        .third_host_zones()
        .live_gc()
        .virtual_ms(35_000)
        .budget_ms(5_000)
        .check_coverage(|c| check(
            c,
            &[
                "peer_set_peers",
                "peer_wal.peer_attached",
                "peer_wal.ack_via_peer",
                "peer_wal.handoff_under_lag",
                "peer_wal.failover_under_lag",
                "k8s_host_added",
                "k8s_cell_migrated",
                "k8s_ephemeral_migrated",
                "k8s_host_removed",
                "k8s_host_drained",
                "k8s_host_decommissioned",
            ],
        ))
        .suite()
)]
fn k8s_rolling_churn() -> Result<()> {
    chaos_client("k8s_rolling_churn", &["zone-a", "zone-b", "zone-c"])
}

#[falsim_test::test(
    Cluster::standard("online_sweep")
        .bucket_env(&["BUCKET_STORAGE=14"])
        .live_gc()
        .host_env(&["CLADEFSD_EVENTS_POLL_MS=200"])
        .virtual_ms(35_000)
        .budget_ms(5_000)
        .check_coverage(|c| check(
            c,
            &[
                "peer_wal.peer_attached",
                "peer_wal.ack_via_peer",
                "peer_wal.failover_under_lag",
                "online_sweep_started_v14",
                "online_sweep_ratcheted",
                "online_sweep_pass_ok",
                "online_sweep_final_done",
                "online_sweep_post_verified",
                "host_lease_pong_sent",
                "sweep_online_done",
            ],
        ))
        .suite()
)]
fn online_sweep() -> Result<()> {
    chaos_client("online_sweep", &[])
}

#[falsim_test::test(
    Cluster::standard("full_chaos")
        .check_coverage(|c| check(
            c,
            &[
                "peer_wal.peer_attached",
                "peer_wal.ack_via_peer",
                "peer_wal.failover_under_lag",
            ],
        ))
        .suite()
)]
fn full_chaos() -> Result<()> {
    chaos_client("full_chaos", &[])
}

/// Explicit `FsyncLevel::Ordered` regression suite preserving non-WAL coverage after multi-host
/// Falsim suites switched to Peer WAL (`FsyncLevel::Wal`) by default.
#[falsim_test::test(Cluster::standard("ordered_mode").suite())]
fn ordered_mode() -> Result<()> {
    chaos_client("ordered_mode", &[])
}

/// S3 Express One Zone directory-bucket coverage (`*--x-s3`): enforces trailing-`/` prefixes,
/// rejects `start-after`, returns unordered listings, and exercises Peer WAL + live GC + nemesis
/// against the directory bucket.
#[falsim_test::test(
    Cluster::standard("s3_express")
        .s3_express_bucket("cladefs--use1-az4--x-s3")
        .live_gc()
        .check_coverage(|c| check(
            c,
            &[
                "s3_express_put",
                "s3_express_directory_list",
                "s3_express_directory_put",
                "peer_wal.peer_attached",
                "peer_wal.ack_via_peer",
                "peer_wal.failover_under_lag",
            ],
        ))
        .suite()
)]
fn s3_express() -> Result<()> {
    chaos_client("full_chaos", &[])
}

#[falsim_test::test(
    Cluster::standard("multi_vm_density")
        .check_coverage(|c| check(
            c,
            &[
                "peer_wal.peer_attached",
                "peer_wal.ack_via_peer",
                "peer_wal.failover_under_lag",
            ],
        ))
        .suite()
)]
fn multi_vm_density() -> Result<()> {
    chaos_client("multi_vm_density", &[])
}

#[falsim_test::test(
    Cluster::standard("concurrent_control")
        .check_coverage(|c| check(
            c,
            &[
                "peer_wal.peer_attached",
                "peer_wal.ack_via_peer",
                "peer_wal.failover_under_lag",
            ],
        ))
        .suite()
)]
fn concurrent_control() -> Result<()> {
    chaos_client("concurrent_control", &[])
}

#[falsim_test::test(
    Cluster::standard("same_path_crash")
        .check_coverage(|c| check(
            c,
            &[
                "peer_wal.peer_attached",
                "peer_wal.ack_via_peer",
                "peer_wal.failover_under_lag",
            ],
        ))
        .suite()
)]
fn same_path_crash() -> Result<()> {
    chaos_client("same_path_crash", &[])
}

#[falsim_test::test(
    Cluster::standard("discard_resize")
        .check_coverage(|c| check(c, &["peer_wal.peer_attached", "peer_wal.ack_via_peer"]))
        .suite()
)]
fn discard_resize() -> Result<()> {
    chaos_client("discard_resize", &[])
}

#[falsim_test::test(
    Cluster::standard("uffd_commit_vq")
        .check_coverage(|c| check(
            c,
            &["uffd_vq_commits", "uffd_vq_faults", "uffd_vq_reclaims", "uffd_vq_drain_restarted"]
        ))
        .suite()
)]
fn uffd_commit_vq() -> Result<()> {
    let hosts = wait_and_checkpoint()?;
    let host_a = hosts[0];
    let vq_rounds = env_parse::<u64>("CHAOS_VQ_ROUNDS", 2)?.max(10);
    let vq_threads = env_parse::<u64>("CHAOS_VQ_THREADS", 4)?;
    let workers = env_parse::<usize>("CHAOS_WORKERS", 4)?;
    let budget_ms = env_parse::<u64>("CHAOS_BUDGET_MS", 1500)?;

    // Create a dedicated memory cell on host-a via chaos-agent (retry across startup races).
    let mut mem_cell: Option<String> = None;
    for _ in 0..5 {
        if let ExecReply::Ok(0, body) = uffd_agent_exec(
            host_a,
            5_000,
            "cladefs-memory-driver create-ephemeral-memory /run/cladefsd/control.sock 1048576",
        ) && let Some(id) = first_token(&body)
        {
            mem_cell = Some(id.to_owned());
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    let Some(mem_cell) = mem_cell else {
        eprintln!("uffd_commit_vq: failed to create memory cell on host-a");
        check_panics(&hosts)?;
        let empty_model = json!({"cells": []});
        return audit_cluster(&hosts, Some(&empty_model), false);
    };

    // Concurrently hit host-a/host-b with the in-process chaos orchestrator.
    let stop = Arc::new(AtomicBool::new(false));
    let orch_opts = OrchestrateOptions {
        hosts: hosts.iter().map(|h| format!("{h}:9101")).collect(),
        zones: Vec::new(),
        suite: "concurrent_control".to_owned(),
        workers,
        budget_ms,
        stop: Some(Arc::clone(&stop)),
    };
    let orch_handle = std::thread::spawn(move || chaos_client::orchestrate(orch_opts));
    let abort_orch = |stop: &AtomicBool, handle: std::thread::JoinHandle<Result<Value>>| {
        stop.store(true, Ordering::Release);
        // Foreground failure already reported via `report_fail`; wait for the cancelled
        // orchestrator thread to unwind without masking the primary error.
        let _ = handle.join();
    };

    // Foreground Phase 1: high-contention UFFD + F_COMMIT_VQ + clean-node reclaim + reopen
    // integrity stress on host-a. `commit-vq-stress` triggers `ShrinkMemory(0)` in-process
    // concurrently with faults & commits.
    let phase1_cmd = format!(
        "cladefs-memory-driver commit-vq-stress --vms /run/cladefsd/vms.sock \
         --control /run/cladefsd/control.sock --cell {mem_cell} \
         --rounds {vq_rounds} --threads {vq_threads} --reclaim-nodes 4"
    );
    match uffd_agent_exec(host_a, 6_000, &phase1_cmd) {
        ExecReply::Ok(rc, body) => {
            println!("RC {rc} {}\n{body}", body.len());
            if body.contains("UFFD_CORRUPT") || rc == 99 {
                report_fail(
                    "uffd_vq_corrupt",
                    "DRIVER_FAIL",
                    &format!("phase1 rc={rc} host-a cell={mem_cell}"),
                );
                abort_orch(&stop, orch_handle);
                bail!("uffd_vq_corrupt phase1 rc={rc} cell={mem_cell}");
            }
        }
        ExecReply::Timeout(body) => {
            println!("TIMEOUT {}\n{body}", body.len());
            if body.contains("UFFD_CORRUPT") {
                report_fail(
                    "uffd_vq_corrupt",
                    "DRIVER_FAIL",
                    &format!("phase1 timeout host-a cell={mem_cell}"),
                );
                abort_orch(&stop, orch_handle);
                bail!("uffd_vq_corrupt phase1 timeout cell={mem_cell}");
            }
        }
        ExecReply::Truncated { rc, body, err } => {
            eprintln!("uffd_commit_vq phase1 truncated (rc={rc:?}): {err}\n{body}");
            if rc == Some(99) || body.contains("UFFD_CORRUPT") {
                report_fail(
                    "uffd_vq_corrupt",
                    "DRIVER_FAIL",
                    &format!("phase1 truncated rc={rc:?} host-a cell={mem_cell}"),
                );
                abort_orch(&stop, orch_handle);
                bail!("uffd_vq_corrupt phase1 truncated rc={rc:?} cell={mem_cell}");
            }
        }
        ExecReply::Unreachable(err) => {
            eprintln!("uffd_commit_vq phase1 unreachable: {err}");
        }
    }
    if let Err(err) = check_panics(&hosts) {
        abort_orch(&stop, orch_handle);
        return Err(err);
    }

    // Foreground Phase 2: SIGTERM clean drain while UFFD + F_COMMIT_VQ is actively running.
    let drain_cmd = format!(
        "cladefs-memory-driver commit-vq-stress --vms /run/cladefsd/vms.sock \
         --control /run/cladefsd/control.sock --cell {mem_cell} \
         --rounds 6 --threads {vq_threads} --seed 99"
    );
    let drain_handle = std::thread::spawn(move || uffd_agent_exec(host_a, 4_000, &drain_cmd));
    std::thread::sleep(Duration::from_millis(150));
    let sigterm_reply = uffd_agent_exec(
        host_a,
        2_000,
        r#"if [ -f /run/cladefsd/cladefsd.pid ]; then pid="$(cat /run/cladefsd/cladefsd.pid)"; if [ -n "$pid" ] && : > "/tmp/uffd-sigterm.${pid}" && kill -TERM "$pid" 2>/dev/null; then printf 'SIGNALED %s\n' "$pid"; fi; fi"#,
    );
    let signaled_pid: Option<u32> = match &sigterm_reply {
        ExecReply::Ok(0, body) => {
            body.lines().find_map(|line| line.strip_prefix("SIGNALED ")?.trim().parse::<u32>().ok())
        }
        ExecReply::Ok(rc, body) => {
            eprintln!("uffd_commit_vq sigterm rc={rc}: {body}");
            None
        }
        ExecReply::Timeout(body) => {
            eprintln!("uffd_commit_vq sigterm timeout: {body}");
            None
        }
        ExecReply::Truncated { err, .. } | ExecReply::Unreachable(err) => {
            eprintln!("uffd_commit_vq sigterm unreachable (partitioned): {err}");
            None
        }
    };
    let drain_reply = match drain_handle.join() {
        Ok(reply) => reply,
        Err(_) => {
            report_fail(
                "uffd_vq_drain_panic",
                "DRIVER_FAIL",
                &format!("drain stress thread panicked host-a cell={mem_cell}"),
            );
            abort_orch(&stop, orch_handle);
            bail!("uffd_vq_drain_panic cell={mem_cell}");
        }
    };
    let corrupt = match &drain_reply {
        ExecReply::Ok(rc, body) => *rc == 99 || body.contains("UFFD_CORRUPT"),
        ExecReply::Timeout(body) => body.contains("UFFD_CORRUPT"),
        ExecReply::Truncated { rc, body, .. } => *rc == Some(99) || body.contains("UFFD_CORRUPT"),
        ExecReply::Unreachable(_) => false,
    };
    if corrupt {
        report_fail("uffd_vq_corrupt", "DRIVER_FAIL", &format!("drain host-a cell={mem_cell}"));
        match drain_reply {
            ExecReply::Ok(_, body)
            | ExecReply::Timeout(body)
            | ExecReply::Truncated { body, .. } => eprintln!("{body}"),
            ExecReply::Unreachable(_) => {}
        }
        abort_orch(&stop, orch_handle);
        bail!("uffd_vq_corrupt during drain cell={mem_cell}");
    }

    // Join the concurrent orchestrator BEFORE waiting for SIGTERM drain exit so `orchestrate`
    // releases all long-lived `CellClient` pidfds via `CloseAllCells` (TASK-79.100); otherwise a
    // live `keep_open` chaos handle on host-a intentionally keeps `cladefsd` draining until the
    // orchestrator closes it.
    let model = orch_handle
        .join()
        .map_err(|_| anyhow::anyhow!("concurrent orchestrator thread panicked"))??;
    // Verify host-a drained cleanly (exit status 0 recorded in `/tmp/cladefsd-exit.<old_pid>`)
    // without hanging or panicking and came back as a fresh incarnation when SIGTERM was
    // acknowledged. Confirm `CloseAllCells` on host-a's agent before attributing a stalled drain
    // to `cladefsd` (TASK-79.100).
    let close_acked = close_agent_cells(host_a);
    if let Some(old_pid) = signaled_pid {
        match wait_host_restarted(host_a, old_pid, 60) {
            Ok(true) => falsim_device::probe("uffd_vq_drain_restarted"),
            Ok(false) => {
                eprintln!(
                    "uffd_commit_vq: host-a pid {old_pid} restarted without clean exit-0 record \
                     (failed drain or cold host replacement); skipping uffd_vq_drain_restarted"
                );
            }
            Err(err) => {
                check_panics(&hosts)?;
                if close_acked && host_can_reach_s3(host_a) {
                    report_fail(
                        "uffd_vq_drain_hang",
                        "DRIVER_FAIL",
                        &format!("host-a pid {old_pid} did not drain and recover after SIGTERM"),
                    );
                    return Err(err);
                }
                eprintln!(
                    "uffd_commit_vq: host-a pid {old_pid} did not finish draining \
                     (close_acked={close_acked}, likely partitioned from S3/driver); \
                     skipping uffd_vq_drain_restarted probe on this branch"
                );
            }
        }
    } else {
        eprintln!(
            "uffd_commit_vq: SIGTERM not acknowledged on host-a (likely partitioned); \
             skipping uffd_vq_drain_restarted probe on this branch"
        );
        if let Err(err) = wait_host_ready(host_a, 60) {
            check_panics(&hosts)?;
            if close_acked && host_can_reach_s3(host_a) {
                report_fail(
                    "uffd_vq_drain_hang",
                    "DRIVER_FAIL",
                    "host-a did not recover after partitioned drain attempt",
                );
                return Err(err);
            }
        }
    }
    check_panics(&hosts)?;

    // Best-effort cleanup of the ephemeral memory cell before cluster audit; failure is non-fatal.
    let _ = uffd_agent_exec(host_a, 2_000, &format!("cladefsctl --timeout 2 delete {mem_cell}"));

    audit_cluster(&hosts, Some(&model), hosts.len() >= 2)
}

#[falsim_test::test(
    Cluster::standard("pressure_reclaim_gc")
        .live_gc()
        .toml_jbod()
        .host_env(&[
            "DAEMON_MEM_BYTES=16777216",
            "CLADEFSD_PART_CACHE_BYTES=1048576",
            "CLADEFS_DISK_PRIVATE_BYTES=8192",
            "CLADEFS_RSS_SCAN_MS=25",
            "CLADEFSD_JBOD_CAP_MIB=24",
        ])
        .check_coverage(|c| check(c, &["peer_wal.peer_attached", "peer_wal.ack_via_peer"]))
        .suite()
)]
fn pressure_reclaim_gc() -> Result<()> {
    chaos_client("pressure_reclaim_gc", &[])
}

/// What only bad or missing data makes `extent-verify` say: never a fault that passes.
fn is_verify_corruption(body: &str) -> bool {
    body.contains("CORRUPT")
        || body.contains("recovered commits")
        || body.contains("expected tag")
        || body.contains("forbidden tag")
        || body.contains("root version")
        || body.contains("in root")
        || body.contains("not valid UTF-8")
        || body.contains("DATA_LOSS")
        || body.contains("BUGGIFY VIOLATION")
        || body.contains("panicked at")
}

/// The daemon's words for `bucket_cell::Error::WalRestarted` alone: the backup peer is back
/// without what it held. `WalHeld` and `WalUnreadable` may pass, so they are retried.
const WAL_RESTARTED: &str = "which restarted with a new incarnation";

/// What the daemon logs of a cell whose backup peer answered `PeerWalError::WrongIncarnation`, which
/// is what makes [`WAL_RESTARTED`]: the one trace of it where a cell already here is opened.
const PEER_RESTARTED: &str = "failed: backup peer incarnation mismatch (peer restarted)";

/// A mark of its own, and the shell that leaves it for the daemon about to take commits, so that
/// [`PeerWalCell::acker_is_gone`] can tell it from a later one. Not its PID, which each boot gives
/// its daemon again; `/tmp` goes with the boot. `LINES` is then how long the daemon's log was.
fn mark_daemon() -> (u64, String) {
    static MARKS: AtomicU64 = AtomicU64::new(1);
    let mark = MARKS.fetch_add(1, Ordering::Relaxed);
    let shell = format!(
        r#"PID=$(cat /run/cladefsd/cladefsd.pid) && [ -n "$PID" ] && kill -0 "$PID" && echo "$PID" > /tmp/peer-wal-daemon.{mark} && LINES=$(wc -l < /tmp/logs/cladefsd.log) && echo DAEMON_UP || exit 3; "#
    );
    (mark, shell)
}

/// Where guests tell the driver of each commit as it is acknowledged ([`Acks`]).
const ACKS_ADDR: &str = "10.0.0.10:9300";

/// The commits acknowledged to the guests, each with its attempt's mark, as they came: a host that
/// crashes takes with it what the agent would have answered. The guest waits for a byte back before
/// it writes on, so that at most the last is missed.
#[derive(Clone, Default)]
struct Acks(Arc<Mutex<Vec<(u64, u64)>>>);

impl Acks {
    fn listen() -> Result<Self> {
        let listener = TcpListener::bind(("0.0.0.0", 9300))?;
        let acks = Self::default();
        let heard = acks.clone();
        std::thread::spawn(move || {
            for mut guest in listener.incoming().flatten() {
                let heard = heard.clone();
                std::thread::spawn(move || {
                    let Ok(lines) = guest.try_clone().map(BufReader::new) else { return };
                    for line in lines.lines().map_while(std::io::Result::ok) {
                        if let Some((mark, commits)) = line.split_once(' ')
                            && let (Ok(mark), Ok(commits)) = (mark.parse(), commits.parse())
                        {
                            heard.0.lock().expect("no holder panics").push((mark, commits));
                            // A guest that is gone has nothing more to write.
                            if guest.write_all(b"\n").is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });
        Ok(acks)
    }
}

/// A cell of [`peer_wal_reachability`]'s, and what its guest was told is durable.
struct PeerWalCell {
    id: String,
    /// The commits acknowledged, which every readback must find.
    committed: u64,
    acks: Acks,
    /// The mark and the host of each attempt to write, in order.
    attempts: Vec<(u64, Ipv4Addr)>,
    /// Those of them acknowledged from the bucket, which outlive both the writer and its peer.
    uploaded: u64,
    /// The mark and the host of the daemon that acknowledged the last of them: not of one that only
    /// took the cell since, which may be the backup peer too.
    acker: (u64, Ipv4Addr),
    next_token: u64,
}

/// What became of a cell's acknowledged commits.
#[derive(PartialEq)]
enum Readback {
    Verified,
    /// The writer's daemon and its backup peer both ended before the bucket had the tail, which
    /// one backup peer does not survive.
    DoubleLoss,
}

impl PeerWalCell {
    /// A new `Fsync::Wal` cell on `host` with one commit in the bucket.
    fn create(hosts: &[Ipv4Addr], host: Ipv4Addr, acks: &Acks, deadline: Instant) -> Result<Self> {
        // The bursts of a branch whose hosts keep failing have to fit.
        const CAPACITY: u64 = 256 << 20;
        let mut last = String::new();
        while Instant::now() < deadline {
            check_panics(hosts)?;
            Faults::mend()?;
            let made = agent_exec(
                host,
                6_000,
                &format!(
                    "cladefsctl --socket /run/cladefsd/control.sock --timeout 5 \
                     create --fsync wal {CAPACITY}"
                ),
            );
            if let ExecReply::Ok(0, body) = &made
                && let Some(id) = first_token(body)
            {
                let mut cell = Self {
                    id: id.to_owned(),
                    committed: 0,
                    acks: acks.clone(),
                    attempts: Vec::new(),
                    uploaded: 0,
                    acker: (0, host),
                    next_token: 2,
                };
                // A replaced host has lost the cell before its first commit: make another then.
                for _ in 0..4 {
                    let flags = "--count 1 --blocks 1 --mode uploaded --seed 11 --tag init";
                    last = exec_text(&cell.write(host, 8_000, "", flags, "")?).to_owned();
                    if cell.committed > 0 {
                        cell.uploaded = cell.committed;
                        return Ok(cell);
                    }
                    std::thread::sleep(Duration::from_millis(150));
                }
            } else {
                last = exec_text(&made).to_owned();
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        report_fail("peer_wal_create_stuck", "DRIVER_FAIL", &format!("host={host} {last}"));
        bail!("no cell could be made on {host}: {last}")
    }

    /// Runs `extent-write` with `flags` on `host`, started after `before`, then `after` if it
    /// succeeded, counting what was acknowledged however it ended.
    fn write(
        &mut self,
        host: Ipv4Addr,
        timeout_ms: u64,
        before: &str,
        flags: &str,
        after: &str,
    ) -> Result<ExecReply> {
        let (id, (mark, marked)) = (&self.id, mark_daemon());
        let reply = agent_exec(
            host,
            timeout_ms,
            &format!(
                "{marked}{before}CLADEFS_FALSIM_NO_SANCOV=1 cladefs-falsim-driver extent-write \
                 /run/cladefsd/vms.sock {id} {flags} --ack-to {ACKS_ADDR} --ack-as {mark} || \
                 {{ tail -n +$((LINES + 1)) /tmp/logs/cladefsd.log | grep -F {id} | tail -n 4; \
                 exit 4; }}; {after}"
            ),
        );
        self.attempts.push((mark, host));
        let said = exec_text(&reply).lines().filter(|line| line.starts_with("COMMIT_ACK "));
        let said = said.filter_map(|line| parse_kv_u64(line, "commits")).map(|acked| (mark, acked));
        self.acks.0.lock().expect("no holder panics").extend(said);
        self.hear()?;
        Ok(reply)
    }

    /// Counts what was acknowledged so far. An attempt goes on from what it reads of the cell, so
    /// its first commit comes after every one acknowledged before: one that doesn't took the number
    /// of a commit that was lost, which a count alone would hide.
    fn hear(&mut self) -> Result<()> {
        let acks = self.acks.0.lock().expect("no holder panics").clone();
        for &(mark, host) in &self.attempts {
            let of = || acks.iter().filter(move |ack| ack.0 == mark).map(|ack| ack.1);
            let (Some(first), Some(last)) = (of().min(), of().max()) else { continue };
            let before = self
                .attempts
                .iter()
                .take_while(|attempt| attempt.0 != mark)
                .flat_map(|attempt| acks.iter().filter(move |ack| ack.0 == attempt.0))
                .map(|ack| ack.1)
                .max()
                .unwrap_or(0);
            if first <= before {
                let msg = format!("cell={} commit {first} again after {before} on {host}", self.id);
                report_fail("peer_wal_acked_commit_replaced", "DRIVER_FAIL", &msg);
                bail!("peer_wal_acked_commit_replaced {msg}");
            }
            if last > self.committed {
                self.committed = last;
                self.acker = (mark, host);
            }
        }
        Ok(())
    }

    /// Whether the daemon that acknowledged the last commits has ended; none if its host can't say.
    fn acker_is_gone(&self) -> Option<bool> {
        let (mark, host) = self.acker;
        let same = format!(
            r#"if PID=$(cat /tmp/peer-wal-daemon.{mark} 2>/dev/null) && [ "$(cat /run/cladefsd/cladefsd.pid 2>/dev/null)" = "$PID" ] && kill -0 "$PID" 2>/dev/null; then echo SAME; else echo GONE; fi"#
        );
        match agent_exec(host, 2_000, &same) {
            ExecReply::Ok(0, body) if body.contains("GONE") => Some(true),
            ExecReply::Ok(0, body) if body.contains("SAME") => Some(false),
            ExecReply::Ok(..)
            | ExecReply::Timeout(_)
            | ExecReply::Truncated { .. }
            | ExecReply::Unreachable(_) => None,
        }
    }

    /// Reads every acknowledged commit back on `host`, taking the cell there if it isn't there.
    ///
    /// The nemesis ends a host every few seconds, which may be less than a readback takes: what
    /// `faults` doesn't let through is read again with none. A cell that healthy hosts can't read
    /// fails the branch: it is one that never opens again. Only a proven [`Readback::DoubleLoss`]
    /// excuses it.
    ///
    /// A takeover that is broken fails until the nemesis ends the peer too, and then looks like a
    /// double loss: only where the peer stays up does it have no excuse. So the faults stop as soon
    /// as a daemon refuses the cell for any other reason, and in half the branches before the first
    /// read.
    fn read_back(
        &mut self,
        hosts: &[Ipv4Addr],
        host: Ipv4Addr,
        expect_tag: Option<&str>,
        faults: &mut Faults,
    ) -> Result<Readback> {
        let id = self.id.clone();
        let mut last = String::new();
        if !faults.calm && falsim_device::below(2) == 0 {
            faults.stop(hosts)?;
        }
        let calm_limit = Duration::from_secs(40);
        let mut deadline = match faults.calm {
            true => Instant::now() + calm_limit,
            false => faults.until.min(Instant::now() + Duration::from_secs(12)),
        };
        let mut stops = 0;
        loop {
            check_panics(hosts)?;
            self.hear()?;
            if Instant::now() >= deadline {
                // A branch forked off meanwhile has its faults on again, and is owed the time.
                if stops == 4 || faults.are_over()? {
                    break;
                }
                stops += 1;
                faults.stop(hosts)?;
                deadline = Instant::now() + calm_limit;
            }
            let expect = expect_tag.map(|tag| format!("--expect-tag {tag}")).unwrap_or_default();
            let verified = agent_exec(
                host,
                10_000,
                &format!(
                    "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-falsim-driver extent-verify \
                     /run/cladefsd/vms.sock {id} --min-commits {} {expect}",
                    self.committed
                ),
            );
            match &verified {
                ExecReply::Ok(0, _) => return Ok(Readback::Verified),
                ExecReply::Ok(rc, body) if is_verify_corruption(body) => {
                    let msg = format!("cell={id} committed={} rc={rc} {body}", self.committed);
                    report_fail("peer_wal_acked_commit_lost", "DRIVER_FAIL", &msg);
                    bail!("peer_wal_acked_commit_lost {msg}");
                }
                // The cell is open here, and lacks what its guest was told of: the peer must live
                // for that to be told from a double loss.
                ExecReply::Ok(_, body)
                    if body.contains("missing/unreadable live extent")
                        && stops < 4
                        && !faults.are_over()? =>
                {
                    stops += 1;
                    faults.stop(hosts)?;
                    deadline = Instant::now() + calm_limit;
                }
                ExecReply::Ok(..)
                | ExecReply::Timeout(_)
                | ExecReply::Truncated { .. }
                | ExecReply::Unreachable(_) => {}
            }

            // Refused if the host has the cell's directory, whose log a take must not pass over.
            // `sync` then opens the cell, and answers an errno alone: why is in the daemon's log,
            // which its own attempts to upload the cell write to.
            let (token, (_, marked)) = (self.next_token, mark_daemon());
            self.next_token += 1;
            let taken = agent_exec(
                host,
                18_000,
                &format!(
                    "{marked}cladefsctl --socket /run/cladefsd/control.sock --timeout 8 \
                     take --fsync wal {} {id} {token} 2>&1 && echo TAKEN || \
                     {{ cladefsctl --socket /run/cladefsd/control.sock --timeout 8 sync {id} 2>&1; \
                     tail -n +$((LINES + 1)) /tmp/logs/cladefsd.log | grep -F {id} | tail -n 4; }}",
                    256u64 << 20
                ),
            );
            let took = exec_text(&taken);
            let peer_restarted = took.contains(WAL_RESTARTED) || took.contains(PEER_RESTARTED);
            if peer_restarted && self.acker_is_gone() == Some(true) {
                eprintln!("peer_wal_reachability: cell {id} lost its writer and its peer: {took}");
                falsim_device::probe("peer_wal_double_loss");
                report_goal("peer_wal_double_loss_after", &last);
                self.committed = self.uploaded;
                self.attempts.clear();
                return Ok(Readback::DoubleLoss);
            }
            let refused = matches!(taken, ExecReply::Ok(..))
                && took.contains("DAEMON_UP")
                && !took.contains("TAKEN");
            if refused && !peer_restarted && stops < 4 && !faults.are_over()? {
                stops += 1;
                faults.stop(hosts)?;
                deadline = Instant::now() + calm_limit;
            }
            last = format!("verify: {} take: {took}", exec_text(&verified));
            Faults::mend()?;
            std::thread::sleep(Duration::from_millis(200));
        }
        let msg = format!(
            "cell={id} host={host} acker={:?} gone={:?} committed={} {last}{}",
            self.acker,
            self.acker_is_gone(),
            self.committed,
            self.logged(hosts)
        );
        report_fail("peer_wal_cell_stuck", "DRIVER_FAIL", &msg);
        bail!("peer_wal_cell_stuck {msg}")
    }

    /// What each host's daemon logged of the cell, and last, with how long the host has been up.
    fn logged(&self, hosts: &[Ipv4Addr]) -> String {
        let id = &self.id;
        let show = format!(
            "cat /proc/uptime; ls -d /data/*/*/* 2>&1 | tail -n 8; \
             grep -F {id} /tmp/logs/cladefsd.log | tail -n 8 | cut -c1-500; \
             echo ...; tail -n 6 /tmp/logs/cladefsd.log | cut -c1-300"
        );
        hosts
            .iter()
            .map(|&host| format!(" [{host}: {}]", exec_text(&agent_exec(host, 3_000, &show))))
            .collect()
    }

    fn model(&self) -> Value {
        json!({
            "id": self.id,
            "kind": "disk",
            "expected_min_commits": self.committed,
            "owner_host": self.acker.1.to_string(),
        })
    }
}

/// The branch's faults, which the suite stops where it asks what must hold once they are over.
struct Faults {
    /// When they stop for good, so that the branch ends within its own limit.
    until: Instant,
    /// Whether this asked for them to stop. A branch that the explorer forks off has them on again,
    /// which its memory doesn't say: [`Faults::are_over`] does.
    calm: bool,
    /// How often each host had booted once they had stopped.
    boots: Vec<u64>,
}

impl Faults {
    /// Mends what nothing else does, wherever the suite waits or tries again.
    ///
    /// A partition that a fork had scheduled comes also once the nemesis is off, which alone would
    /// heal it. And a host that could not boot is replaced, as its pod would be: Falsim's init
    /// leaves a node with 127 that it can't set up. It comes back with an empty disk.
    ///
    /// That excuses nothing: what it held for a peer went with its daemon, in the crash before, and
    /// what it held as a writer its peer must give, or [`Readback::DoubleLoss`] has to be proven.
    fn mend() -> Result<()> {
        static REPLACED: AtomicU64 = AtomicU64::new(0);
        let status = sim::call("status", json!({}))?;
        let nemesis = status["nemesis_enabled"].as_bool().context("no nemesis_enabled")?;
        let partitions = status["active_partitions"].as_array().context("no active_partitions")?;
        if !nemesis && !partitions.is_empty() {
            sim::call("heal", json!({}))?;
        }
        for node in status["nodes"].as_array().context("the simulation names no nodes")? {
            if let Some(name) = node["name"].as_str()
                && name.starts_with("host-")
                && node["exited"].as_bool() == Some(true)
                && node["exit_code"].as_i64() == Some(127)
            {
                eprintln!("peer_wal_reachability: {name} can't boot: replaced");
                let replaced = REPLACED.fetch_add(1, Ordering::Relaxed) + 1;
                // A maximum is kept of each branch, which says how many branches needed it.
                falsim_device::probe_max("peer_wal_unbootable_hosts_replaced", replaced);
                sim::call("replace", json!({ "node": name }))?;
            }
        }
        Ok(())
    }

    /// Waits until `host` serves.
    fn wait_ready(hosts: &[Ipv4Addr], host: Ipv4Addr, limit: Duration) -> Result<()> {
        let deadline = Instant::now() + limit;
        loop {
            check_panics(hosts)?;
            match wait_host_ready(host, 1) {
                Ok(()) => return Ok(()),
                Err(err) => ensure!(Instant::now() < deadline, "after {limit:?}: {err}"),
            }
            Self::mend()?;
        }
    }

    /// Each host's state, in the order of `hosts`: whether it is paused, and down, and its boots.
    fn hosts(status: &Value) -> Result<Vec<(String, bool, bool, u64)>> {
        let nodes = status["nodes"].as_array().context("the simulation names no nodes")?;
        let host = |node: &Value| {
            let name = node["name"].as_str()?.to_owned();
            let (paused, down) = (node["paused"].as_bool()?, node["crashed"].as_bool()?);
            Some((name, paused, down, node["boot_count"].as_u64()?))
        };
        let mut hosts = nodes
            .iter()
            .map(|node| host(node).with_context(|| format!("a node's status: {node}")))
            .collect::<Result<Vec<_>>>()?;
        hosts.retain(|host| host.0.starts_with("host-"));
        hosts.sort();
        Ok(hosts)
    }

    /// Stops the nemesis, BUGGIFY and the disks' random errors, undoes what they did, and waits for
    /// every host to serve.
    fn stop(&mut self, hosts: &[Ipv4Addr]) -> Result<()> {
        sim::call("set-nemesis", json!({ "enabled": false }))?;
        sim::call("set-buggify", json!({ "enabled": false }))?;
        sim::call("heal", json!({}))?;
        self.calm = true;
        let status = sim::call("status", json!({}))?;
        let hosts_now = Self::hosts(&status)?;
        if env_parse("EXPLORE_IO_ERROR_PPM", 0u32)? != 0 {
            // For good: nothing here knows the rest of the configuration to put it back.
            for name in hosts_now.iter().map(|host| host.0.as_str()).chain(["bucket"]) {
                sim::call("set-disk-faults", json!({ "node": name, "faults": {} }))?;
            }
        }
        for (name, paused, down, _) in hosts_now {
            // Only one that is down: restarting another would crash it, and lose what a backup peer
            // alone holds.
            if down {
                sim::call("restart", json!({ "node": name }))?;
            } else if paused {
                sim::call("resume", json!({ "node": name }))?;
            }
        }
        for &host in hosts {
            Self::wait_ready(hosts, host, Duration::from_secs(30))?;
        }
        let status = sim::call("status", json!({}))?;
        self.boots = Self::hosts(&status)?.into_iter().map(|host| host.3).collect();
        Ok(())
    }

    /// Whether they have been off ever since [`Faults::stop`]: nothing injects any, none that was
    /// scheduled came since, and no host booted again.
    fn are_over(&self) -> Result<bool> {
        let status = sim::call("status", json!({}))?;
        let on = |what: &str| status[what].as_bool().with_context(|| format!("no {what}"));
        let partitions = status["active_partitions"].as_array().context("no active_partitions")?;
        let hosts = Self::hosts(&status)?;
        Ok(self.calm
            && !on("nemesis_enabled")?
            && !on("buggify_enabled")?
            && partitions.is_empty()
            && hosts.iter().all(|host| !host.1 && !host.2)
            && hosts.iter().map(|host| host.3).eq(self.boots.iter().copied()))
    }

    /// Lets faults on again for the next phase, if it is not too late.
    fn resume(&mut self) -> Result<()> {
        if self.calm && Instant::now() < self.until {
            sim::call("set-buggify", json!({ "enabled": true }))?;
            sim::call("set-nemesis", json!({ "enabled": true }))?;
            self.calm = false;
        }
        Ok(())
    }
}

/// Keeps `said` in the report, which has no console but the name of each goal reached.
fn report_goal(goal: &str, said: &str) {
    let said = said.lines().filter(|line| !line.starts_with("COMMIT_ACK "));
    let said = said.flat_map(str::split_whitespace).collect::<Vec<_>>().join("_");
    let said: String = said.chars().take(900).collect();
    falsim_device::sometimes(&format!("{goal}:{said}"), true);
}

/// What a command said, or why nothing is known of it.
fn exec_text(reply: &ExecReply) -> &str {
    match reply {
        ExecReply::Ok(_, body)
        | ExecReply::Timeout(body)
        | ExecReply::Truncated { body, .. }
        | ExecReply::Unreachable(body) => body,
    }
}

/// Requires the two Peer WAL goals that no other suite's workload reaches:
/// 1. `peer_wal.recovery_with_own_extents`: a 4 MiB own extent is acknowledged by the backup peer,
///    the writer is killed and its disk wiped, and the peer's host takes the cell over.
/// 2. `peer_wal.sent_after_waiting_for_room`: commits pass a recovery limit of 6 MiB, which a
///    daemon built for Falsim alone can be given, while earlier segments upload, so that one waits
///    for room and then goes to the peer.
///
/// Every acknowledged commit is read back after each, also one that only the guest was told of before
/// its host crashed. The faults stop early enough for that and the
/// audit to end within the branch's own limit, which would pass a cell that never opens for a slow
/// branch.
#[falsim_test::test(
    Cluster::standard("peer_wal_reachability")
        .host_disk_mib(512)
        .bucket_disk_mib(768)
        .host_env(&["CLADEFSD_FALSIM_WAL_RECOVERY_LIMIT=6291456"])
        .virtual_ms(200_000)
        .check_coverage(|c| check(
            c,
            &[
                "peer_wal.peer_attached",
                "peer_wal.ack_via_peer",
                "peer_wal.recovery_staged",
                "peer_wal.recovery_with_own_extents",
                "peer_wal.waited_for_room",
                "peer_wal.sent_after_waiting_for_room",
                "peer_wal_own_extent_verified",
                "peer_wal_room_burst_verified",
            ],
        ))
        .suite()
)]
fn peer_wal_reachability() -> Result<()> {
    let hosts = wait_and_checkpoint()?;
    let &[host_a, host_b, ..] = hosts.as_slice() else { bail!("two hosts are needed") };
    let start = Instant::now();
    let deadline = start + Duration::from_secs(110);
    let mut faults =
        Faults { until: start + Duration::from_secs(60), calm: false, boots: Vec::new() };
    let acks = Acks::listen()?;

    // Phase 1. Killed as soon as the commit is acknowledged, before the 1 s upload interval.
    let mut own = PeerWalCell::create(&hosts, host_a, &acks, deadline)?;
    // The supervisor wipes the disk only of the daemon named, killed by this signal, and leaves a
    // receipt that it did.
    let crash = r#"echo "$PID" > /tmp/pod-wipe-on-crash; kill -9 "$PID" || { rm -f /tmp/pod-wipe-on-crash; exit 5; }; i=0; while [ ! -e "/tmp/cladefsd-exit.$PID" ] && [ "$i" -lt 100 ]; do sleep 0.05; i=$((i + 1)); done; read -r RC WIPED < "/tmp/cladefsd-exit.$PID" || exit 6; echo "CRASHED rc=$RC wiped=$WIPED""#;
    let mut crashed = false;
    for _ in 0..5 {
        check_panics(&hosts)?;
        let before = own.committed;
        let reply = own.write(
            host_a,
            14_000,
            "",
            "--count 1 --blocks 1024 --mode ordered --seed 42 --tag own_ext",
            crash,
        )?;
        match &reply {
            ExecReply::Ok(0, body) => {
                ensure!(body.contains("CRASHED rc=137 wiped=1"), "the writer wasn't wiped: {body}");
                crashed = true;
            }
            ExecReply::Ok(6, body) => bail!("the supervisor left no receipt of the crash: {body}"),
            ExecReply::Ok(..)
            | ExecReply::Timeout(_)
            | ExecReply::Truncated { .. }
            | ExecReply::Unreachable(_) => {}
        }
        // Without an answer the commit and the crash may have happened: read back what is known.
        if own.committed > before || !matches!(reply, ExecReply::Ok(..)) {
            break;
        }
        eprintln!("peer_wal_reachability: own extent not written: {}", exec_text(&reply));
        std::thread::sleep(Duration::from_millis(200));
    }
    let tag = (own.committed > own.uploaded).then_some("own_ext");
    // The writer is gone: an extent that the bucket lacks now can only come from the peer.
    let bucket_lacks_it = cluster_audit::cell_keys(
        cluster_audit::DEFAULT_S3_URL,
        cluster_audit::DEFAULT_BUCKET,
        &own.id,
    )?
    .iter()
    .all(|key| !key.contains("/ext/"));
    let read = own.read_back(&hosts, host_b, tag, &mut faults)?;
    if read == Readback::Verified && crashed && tag.is_some() && bucket_lacks_it {
        falsim_device::probe("peer_wal_own_extent_verified");
    }

    // Phase 2, with the replacement pod on `host_a` for a backup peer.
    Faults::wait_ready(&hosts, host_a, Duration::from_secs(40))?;
    let mut room = PeerWalCell::create(&hosts, host_b, &acks, deadline)?;
    let id = room.id.clone();
    // Closes segments under the burst, so that their uploads make room on the peer. They may fail
    // as any upload may: the coverage check is what requires that room was made.
    let syncs = format!(
        "(for _ in 1 2; do sleep 0.1; cladefsctl --socket /run/cladefsd/control.sock --timeout 10 \
         sync {id}; done) >/dev/null 2>&1 & "
    );
    let (mut bursts, mut attempt, mut stopped) = (0, 0u64, None::<String>);
    while bursts < 2 {
        // Each burst adds to what is read back: enough of them were tried under faults by then.
        if attempt < 6 {
            faults.resume()?;
        } else if !faults.calm {
            faults.stop(&hosts)?;
        }
        attempt += 1;
        let flags = format!(
            "--count 8 --blocks 384 --mode ordered --seed {} --tag room{attempt} --delay-ms 15",
            100 + attempt
        );
        let reply = room.write(host_b, 15_000, &syncs, &flags, "")?;
        let said = exec_text(&reply);
        let complete = matches!(reply, ExecReply::Ok(0, _)) && said.contains("EXTENT_WRITE_OK");
        // A crash, a pause or an injected I/O error may end a burst, but not every one.
        let refused = said.contains("WRITE_ERR");
        if refused && faults.are_over()? {
            let msg = format!("{said}{}", room.logged(&hosts));
            report_fail("peer_wal_commit_refused_without_faults", "DRIVER_FAIL", &msg);
            bail!("peer_wal_commit_refused_without_faults {msg}");
        }
        if complete && let Some(said) = stopped.take() {
            // Opening a cell again mends one that an error stopped for good: say so, as nothing
            // else would show it.
            falsim_device::probe("peer_wal_commits_resumed_after_reopening");
            report_goal("peer_wal_resumed_after_reopening", &said);
        }
        // A failpoint's error is meant to stop it, and says so in what the cell's daemon logged.
        if refused && !said.contains("buggify failpoint") && room.acker_is_gone() == Some(false) {
            // What stopped it may have come before this attempt, which only found it stopped.
            let before = format!(
                "grep -F {id} /tmp/logs/cladefsd.log | tail -n 2 | cut -c1-200; echo all:; \
                 tail -n 3 /tmp/logs/cladefsd.log | cut -c1-200"
            );
            let before = agent_exec(host_b, 3_000, &before);
            stopped = Some(format!("{said}\nlast_logged: {}", exec_text(&before)));
        }
        if room.read_back(&hosts, host_b, None, &mut faults)? == Readback::DoubleLoss {
            break;
        }
        bursts += u32::from(complete);
        ensure!(
            bursts == 2 || Instant::now() < deadline,
            "{bursts} of 2 bursts were acknowledged whole in {attempt} attempts: {said}"
        );
    }
    if bursts == 2 {
        falsim_device::probe("peer_wal_room_burst_verified");
    }

    check_panics(&hosts)?;
    audit_cluster(&hosts, Some(&json!({ "cells": [own.model(), room.model()] })), true)
}

// ---------------------------------------------------------------------------
// Chaos-oracle suites
// ---------------------------------------------------------------------------

#[falsim_test::test(
    Cluster::standard("mixed")
        .check_coverage(|c| check(c, &["peer_wal.peer_attached", "peer_wal.ack_via_peer"]))
        .suite()
)]
fn mixed() -> Result<()> {
    chaos_oracle("mixed")
}

#[falsim_test::test(Cluster::standard("ephemeral").suite())]
fn ephemeral() -> Result<()> {
    chaos_oracle("ephemeral")
}

#[falsim_test::test(Cluster::standard("memory").suite())]
fn memory() -> Result<()> {
    chaos_oracle("memory")
}

#[falsim_test::test(
    Cluster::standard("fencing")
        .check_coverage(|c| check(c, &["peer_wal.peer_attached", "peer_wal.ack_via_peer"]))
        .suite()
)]
fn fencing() -> Result<()> {
    chaos_oracle("fencing")
}

#[falsim_test::test(Cluster::standard("deep").suite())]
fn deep() -> Result<()> {
    chaos_oracle("deep")
}

#[falsim_test::test(
    Cluster::standard("multibucket")
        .bucket_env(&["EXTRA_BUCKETS=cladefs-extra"])
        .host_b_env(&["CLADEFSD_BUCKET=s3://cladefs-extra"])
        .master_key_file()
        .suite()
)]
fn multibucket() -> Result<()> {
    chaos_oracle("multibucket")
}

#[falsim_test::test(Cluster::standard("stream_block").suite())]
fn stream_block() -> Result<()> {
    chaos_oracle("stream_block")
}

#[falsim_test::test(Cluster::standard("import_fuzz").suite())]
fn import_fuzz() -> Result<()> {
    chaos_oracle("import_fuzz")
}

#[falsim_test::test(Cluster::standard("storage_chaos").toml_jbod().suite())]
fn storage_chaos() -> Result<()> {
    chaos_oracle("storage_chaos")
}

#[falsim_test::test(Cluster::standard("uffd_memory").suite())]
fn uffd_memory() -> Result<()> {
    chaos_oracle("uffd_memory")
}

#[falsim_test::test(Cluster::standard("fdisk_window").suite())]
fn fdisk_window() -> Result<()> {
    chaos_oracle("fdisk_window")
}

#[falsim_test::test(Cluster::standard("hostile_fuzz").suite())]
fn hostile_fuzz() -> Result<()> {
    chaos_oracle("hostile_fuzz")
}

#[falsim_test::test(Cluster::standard("security_drain").suite())]
fn security_drain() -> Result<()> {
    chaos_oracle("security_drain")
}

#[falsim_test::test(Cluster::standard("crash_emfile").host_env(&["CLADEFSD_NOFILE=568"]).suite())]
fn crash_emfile() -> Result<()> {
    chaos_oracle("crash_emfile")
}

#[falsim_test::test(Cluster::standard("fdisk_race").suite())]
fn fdisk_race() -> Result<()> {
    chaos_oracle("fdisk_race")
}

#[falsim_test::test(Cluster::standard("tamper_fuzz").bucket_env(&["BUCKET_AGENT=1"]).suite())]
fn tamper_fuzz() -> Result<()> {
    chaos_oracle("tamper_fuzz")
}

#[falsim_test::test(Cluster::standard("two_bucket_outage").secondary_bucket().suite())]
fn two_bucket_outage() -> Result<()> {
    chaos_oracle("two_bucket_outage")
}

#[falsim_test::test(Cluster::standard("toml_jbod").toml_jbod().suite())]
fn toml_jbod() -> Result<()> {
    chaos_oracle("toml_jbod")
}

#[falsim_test::test(Cluster::standard("warm_hydrator").suite())]
fn warm_hydrator() -> Result<()> {
    chaos_oracle("warm_hydrator")
}

#[falsim_test::test(Cluster::standard("kms_rotate").master_key_file().suite())]
fn kms_rotate() -> Result<()> {
    chaos_oracle("kms_rotate")
}

#[falsim_test::test(Cluster::standard("lifecycle_acl").suite())]
fn lifecycle_acl() -> Result<()> {
    chaos_oracle("lifecycle_acl")
}

// ---------------------------------------------------------------------------
// Nested-KVM Firecracker VM suites (signal setup_complete after disk format)
// ---------------------------------------------------------------------------

#[falsim_test::test(
    Cluster::vm_host("vm_crash")
        .check_coverage(|c| check(c, &["vm_crash_seed_drawn", "vm_crash_steps_checked"]))
        .suite()
)]
fn vm_crash() -> Result<()> {
    ensure_falsim_devices()?;

    let vm_host_fail = |id: &str, msg: &str| -> anyhow::Error {
        report_fail(id, "VM_HOST_FAILED", msg);
        dump_log_tail("/tmp/logs/cladefsd.log", 40);
        anyhow::anyhow!("VM_HOST_FAILED {id}: {msg}")
    };

    let disk_private_bytes = env_or("CLADEFS_DISK_PRIVATE_BYTES", "16384");
    let log_level = env_or("CLADEFS_LOG_LEVEL", "info");
    let daemon_mem_bytes = env_or("DAEMON_MEM_BYTES", "67108864");
    let daemon_headroom_bytes = env_or("DAEMON_HEADROOM_BYTES", "16777216");
    let vm_rounds = env_or("VM_ROUNDS", "3");
    let vm_steps = env_or("VM_STEPS", "24");
    let vm_vcpus = env_or("VM_VCPUS", "2");

    for dir in ["/run/cladefsd", "/run/vm", "/data/cells", "/data/bucket", "/tmp/logs"] {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {dir}"))?;
    }
    if !std::fs::metadata("/dev/kvm").is_ok_and(|m| m.file_type().is_char_device()) {
        return Err(vm_host_fail("vm_host", "this node has no /dev/kvm: is nested_kvm on?"));
    }

    let config = format!(
        r#"[daemon]
vm_socket = "/run/cladefsd/vms.sock"
control_socket = "/run/cladefsd/control.sock"
token = 1

[bucket]
url = "file:///data/bucket"

[memory]
bytes = "{daemon_mem_bytes}"
headroom = "{daemon_headroom_bytes}"

[disk]
cache_cap = "8388608"
part_cache = true

[[disks]]
id = "disk-0"
path = "/data/cells"
"#
    );
    std::fs::write("/tmp/cladefsd.toml", config).context("writing /tmp/cladefsd.toml")?;

    let fmt_status = Command::new("cladefsctl")
        .args(["format-bucket", "file:///data/bucket"])
        .env("CLADEFS_MASTER_KEY", MASTER_KEY)
        .env("CLADEFS_DISK_PRIVATE_BYTES", &disk_private_bytes)
        .env("CLADEFS_LOG_LEVEL", &log_level)
        .status()
        .context("running cladefsctl format-bucket")?;
    ensure!(fmt_status.success(), "cladefsctl format-bucket exited with {fmt_status}");

    // Run cladefsd with injected failures enabled (board #19967): cladefs-vm-crash detects when a
    // round's disk failed and checks that the disk holds a valid ordered prefix of acknowledged
    // steps.
    let log_out = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open("/tmp/logs/cladefsd.log")
        .context("opening /tmp/logs/cladefsd.log")?;
    let log_err = log_out.try_clone().context("cloning cladefsd.log fd")?;
    let mut daemon = Command::new("cladefsd")
        .args(["--config", "/tmp/cladefsd.toml"])
        .env("CLADEFS_MASTER_KEY", MASTER_KEY)
        .env("CLADEFS_DISK_PRIVATE_BYTES", &disk_private_bytes)
        .env("CLADEFS_LOG_LEVEL", &log_level)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err))
        .spawn()
        .context("starting cladefsd")?;

    let mut ready = false;
    for _ in 0..200 {
        let probe_ok = Command::new("cladefsctl")
            .args(["--socket", "/run/cladefsd/control.sock", "cells"])
            .env("CLADEFS_MASTER_KEY", MASTER_KEY)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if probe_ok {
            ready = true;
            break;
        }
        if daemon.try_wait()?.is_some() {
            return Err(vm_host_fail("cladefsd_exited", "before it served"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if !ready {
        return Err(vm_host_fail("cladefsd_unready", "after 200 tries"));
    }

    // Edge coverage is the daemon's, not the harness's; its probes count all the same.
    let vm_status = Command::new("cladefs-vm-crash")
        .args([
            "host",
            "/run/cladefsd/control.sock",
            "/run/cladefsd/vms.sock",
            "/app/vm",
            "/run/vm",
            "--rounds",
            &vm_rounds,
            "--steps",
            &vm_steps,
            "--vcpus",
            &vm_vcpus,
            "--daemon-log",
            "/tmp/logs/cladefsd.log",
        ])
        .env("CLADEFS_MASTER_KEY", MASTER_KEY)
        .env("CLADEFS_DISK_PRIVATE_BYTES", &disk_private_bytes)
        .env("CLADEFS_LOG_LEVEL", &log_level)
        .env("CLADEFS_FALSIM_NO_SANCOV", "1")
        .status()
        .context("running cladefs-vm-crash host")?;

    if !vm_status.success() {
        dump_log_tail("/run/vm/firecracker.log", 40);
        dump_log_tail("/tmp/logs/cladefsd.log", 40);
    }
    if let Ok(raw) = std::fs::read("/tmp/logs/cladefsd.log") {
        let text = String::from_utf8_lossy(&raw);
        if let Some(line) =
            text.lines().find(|l| l.contains("panicked at") || l.contains("BUGGIFY VIOLATION"))
        {
            return Err(vm_host_fail("cladefsd_panic", line));
        }
    }
    if daemon.try_wait()?.is_some() {
        return Err(vm_host_fail("cladefsd_exited", "while VMs ran"));
    }
    ensure!(vm_status.success(), "cladefs-vm-crash host exited with {vm_status}");
    Ok(())
}

#[falsim_test::test(
    Cluster::standard("vm_handover")
        .nested_vm_handover()
        .check_coverage(|c| check(
            c,
            &[
                "vm_crash_seed_drawn",
                "vm_crash_steps_checked",
                "vm_handover_verified",
                "peer_wal.peer_attached",
                "peer_wal.ack_via_peer",
            ],
        ))
        .suite()
)]
fn vm_handover() -> Result<()> {
    ensure_falsim_devices()?;

    let vm_rounds = env_parse::<u64>("VM_ROUNDS", 2)?;
    let vm_steps = env_parse::<u64>("VM_STEPS", 12)?;
    let vm_vcpus = env_parse::<u64>("VM_VCPUS", 2)?;
    let host_a = Ipv4Addr::new(10, 0, 0, 2);
    let host_b = Ipv4Addr::new(10, 0, 0, 3);
    let hosts = [host_a, host_b];

    if let Err(err) = wait_host_ready(host_a, 80) {
        report_fail("vm_handover_host_a_unready", "VM_HANDOVER_FAIL", "host-a unready");
        return Err(err);
    }
    if let Err(err) = wait_host_ready(host_b, 80) {
        report_fail("vm_handover_host_b_unready", "VM_HANDOVER_FAIL", "host-b unready");
        return Err(err);
    }

    // Ensure work dirs exist on both hosts.
    agent_exec_checked(host_a, 3_000, "mkdir -p /run/vm")?;
    agent_exec_checked(host_b, 3_000, "mkdir -p /run/vm")?;

    // Create and format the disk cell on host-a BEFORE signaling setup_complete so every branch
    // forks from an already-formatted multi-host cluster.
    let create_out = agent_exec_checked(
        host_a,
        10_000,
        &format!(
            "cladefsctl --socket /run/cladefsd/control.sock --timeout 5 create --fsync wal {VM_HANDOVER_DISK_BYTES}"
        ),
    );
    let cell = match create_out.ok().and_then(|out| first_token(&out).map(str::to_owned)) {
        Some(id) => id,
        None => {
            report_fail(
                "vm_handover_create",
                "VM_HANDOVER_FAIL",
                "failed to create disk cell on host-a",
            );
            bail!("failed to create disk cell on host-a");
        }
    };

    let format_cmd = format!(
        "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-vm-crash host-round \
         /run/cladefsd/control.sock /run/cladefsd/vms.sock /app/vm /run/vm \
         --cell {cell} --seed 0 --durable 0 --steps 0 --vcpus {vm_vcpus} \
         --format --daemon-log /tmp/logs/cladefsd.log"
    );
    if let Err(err) = agent_exec_checked(host_a, 45_000, &format_cmd) {
        report_fail(
            "vm_handover_format",
            "VM_HANDOVER_FAIL",
            &format!("formatting cell {cell} on host-a failed"),
        );
        return Err(err);
    }

    falsim_device::setup_complete();

    let seed = falsim_device::below(u64::MAX);
    if seed != 0 {
        falsim_device::probe("vm_crash_seed_drawn");
    }

    let mut owner = host_a;
    let mut other = host_b;
    let mut token: u64 = 1;
    let mut durable: u64 = 0;
    let mut may_lose = false;
    let mut handover_received = false;

    for round in 1..=vm_rounds {
        check_panics(&hosts)?;
        let mut extra = String::new();
        if may_lose {
            extra.push_str(" --may-lose");
        }
        // Kill mid-write on odd rounds, cleanly stop on even rounds before handing over.
        if round % 2 == 1 {
            extra.push_str(" --kill");
        }
        let round_cmd = format!(
            "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-vm-crash host-round \
             /run/cladefsd/control.sock /run/cladefsd/vms.sock /app/vm /run/vm \
             --cell {cell} --seed {seed} --durable {durable} --steps {vm_steps} \
             --vcpus {vm_vcpus} --daemon-log /tmp/logs/cladefsd.log{extra}"
        );
        let res = match agent_exec_checked(owner, 45_000, &round_cmd) {
            Ok(out) => out,
            Err(err) => {
                check_panics(&hosts)?;
                report_fail(
                    "vm_handover_round",
                    "VM_HANDOVER_FAIL",
                    &format!("round={round} owner={owner} cell={cell} durable={durable} failed"),
                );
                return Err(err);
            }
        };
        let Some(line) = res.lines().rfind(|l| l.contains("VM_ROUND_RESULT")) else {
            report_fail(
                "vm_handover_parse",
                "VM_HANDOVER_FAIL",
                &format!("missing VM_ROUND_RESULT on round {round}"),
            );
            bail!("missing VM_ROUND_RESULT on round {round}");
        };
        let Some(new_durable) = parse_kv_u64(line, "durable") else {
            report_fail(
                "vm_handover_parse",
                "VM_HANDOVER_FAIL",
                &format!("missing durable= in {line:?}"),
            );
            bail!("missing durable= in {line:?}");
        };
        let Some(disk_failed) = parse_kv_u64(line, "disk_failed").filter(|&v| v <= 1) else {
            report_fail(
                "vm_handover_parse",
                "VM_HANDOVER_FAIL",
                &format!("missing or invalid disk_failed= in {line:?}"),
            );
            bail!("missing or invalid disk_failed= in {line:?}");
        };
        durable = new_durable;
        may_lose = disk_failed != 0;

        let next_token = token + 1;
        if handover_cell(&hosts, owner, other, &cell, token, next_token)? {
            handover_received = true;
            token = next_token;
            let old_owner = owner;
            owner = other;
            other = old_owner;
            // Exercise Kubernetes-style pod termination + wiped-disk replacement on the evacuated
            // host.
            drain_and_replace_pod(&hosts, old_owner, owner)?;
        } else {
            // If nemesis kept the cluster partitioned across all retries, keep verifying on
            // current owner.
            eprintln!(
                "vm_handover: round {round} handover skipped after retries (partitioned); \
                 continuing on {owner}"
            );
        }
    }

    // Final verification VM round on the new owner (steps=0: mount, verify every step, clean
    // reboot).
    check_panics(&hosts)?;
    let extra = if may_lose { " --may-lose" } else { "" };
    let final_cmd = format!(
        "CLADEFS_FALSIM_NO_SANCOV=1 cladefs-vm-crash host-round \
         /run/cladefsd/control.sock /run/cladefsd/vms.sock /app/vm /run/vm \
         --cell {cell} --seed {seed} --durable {durable} --steps 0 \
         --vcpus {vm_vcpus} --daemon-log /tmp/logs/cladefsd.log{extra}"
    );
    if let Err(err) = agent_exec_checked(owner, 45_000, &final_cmd) {
        check_panics(&hosts)?;
        report_fail(
            "vm_handover_final_check",
            "VM_HANDOVER_FAIL",
            &format!("final check on {owner} cell={cell} durable={durable} failed"),
        );
        return Err(err);
    }

    check_panics(&hosts)?;
    if handover_received {
        falsim_test::sdk::probe!("vm_handover_verified");
    }
    println!("VM_HANDOVER_OK cell={cell} durable={durable} owner={owner} rounds={vm_rounds}");
    Ok(())
}
