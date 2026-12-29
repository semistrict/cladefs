// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Regression tests for `cladefs-chaos-client` linearizability verification under fencing and
//! `SyncCell` commit tracking (board 19856).

#![cfg(target_os = "linux")]

mod common;
use common::process::SpawnedDaemon;

use serde_json::{Value, json};
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

const TEST_MASTER_KEY: &str = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20";

struct DaemonAndAgent {
    addr: String,
    _agent: SpawnedDaemon,
    _daemon: SpawnedDaemon,
    _dir: tempfile::TempDir,
}

impl DaemonAndAgent {
    fn start(bucket_url: &str, token: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("disk0");
        std::fs::create_dir_all(&disk).unwrap();
        let vms = dir.path().join("vms.sock");
        let control = dir.path().join("control.sock");

        let mut cfg = cladefs::config::Config::default();
        cfg.daemon.vm_socket = Some(vms.clone());
        cfg.daemon.control_socket = Some(control.clone());
        cfg.daemon.token = Some(token);
        cfg.bucket.url = Some(bucket_url.to_owned());
        cfg.disk.headroom =
            Some(cladefs::config::HeadroomSpec(cladefs::config::DiskHeadroom::Bytes(0)));
        cfg.disks.push(common::process::disk0(disk));
        let config_path = dir.path().join("cladefs.toml");
        std::fs::write(&config_path, cfg.to_toml_string().unwrap()).unwrap();

        let mut daemon_cmd = Command::new(env!("CARGO_BIN_EXE_cladefsd"));
        daemon_cmd
            .args(["--config", config_path.to_str().unwrap()])
            .env("CLADEFS_MASTER_KEY", TEST_MASTER_KEY);
        let daemon = SpawnedDaemon::serving(&mut daemon_cmd, &[&control, &vms]);

        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let addr = format!("127.0.0.1:{port}");
        let mut agent_cmd = Command::new(env!("CARGO_BIN_EXE_cladefs-chaos-client"));
        agent_cmd.args([
            "agent",
            "--listen",
            &addr,
            "--control",
            control.to_str().unwrap(),
            "--vms",
            vms.to_str().unwrap(),
            "--data-root",
            dir.path().to_str().unwrap(),
        ]);
        let mut agent = SpawnedDaemon::new(agent_cmd.spawn().unwrap());

        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = agent.exited() {
                panic!("cladefs-chaos-client agent exited early: {status}");
            }
            if let Ok(resp) = try_call(&addr, &json!({ "op": "Health" }))
                && resp.get("ok").and_then(Value::as_bool) == Some(true)
            {
                break;
            }
            assert!(Instant::now() < deadline, "chaos agent at {addr} never became healthy");
            std::thread::sleep(Duration::from_millis(25));
        }

        Self { addr, _agent: agent, _daemon: daemon, _dir: dir }
    }

    fn call(&self, req: &Value) -> Value {
        try_call(&self.addr, req).unwrap_or_else(|err| panic!("call {req} on {}: {err}", self.addr))
    }
}

fn try_call(addr: &str, req: &Value) -> std::io::Result<Value> {
    let mut stream = TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut line = serde_json::to_string(req).unwrap();
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    let mut reader = BufReader::new(stream);
    let mut reply = String::new();
    reader.read_line(&mut reply)?;
    serde_json::from_str(reply.trim())
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

fn format_file_bucket(dir: &PathBuf) -> String {
    let url = format!("file://{}", dir.display());
    let output = Command::new(env!("CARGO_BIN_EXE_cladefsctl"))
        .args(["format-bucket", &url])
        .env("CLADEFS_MASTER_KEY", TEST_MASTER_KEY)
        .env_remove("CLADEFS_CONFIG")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "format-bucket failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    url
}

#[test]
fn verify_extents_reopens_fenced_stale_handle_and_keeps_real_regression_fatal() {
    let bucket_dir = tempfile::tempdir().unwrap();
    let bucket_url = format_file_bucket(&bucket_dir.path().to_path_buf());

    let host_a = DaemonAndAgent::start(&bucket_url, 1);
    let host_b = DaemonAndAgent::start(&bucket_url, 1);

    // 1. Host A creates cell and uploads 1 commit.
    let created = host_a.call(&json!({
        "op": "CreateCell",
        "capacity": 8 * 1024 * 1024,
        "tenant": 0,
        "cell": 0,
        "kind": "disk",
        "ephemeral": false,
    }));
    assert_eq!(created["ok"], json!(true), "CreateCell: {created}");
    let tenant = created["tenant"].as_u64().unwrap();
    let cell = created["cell"].as_u64().unwrap();

    let c1 = host_a.call(&json!({
        "op": "CommitExtents",
        "tenant": tenant,
        "cell": cell,
        "count": 1,
        "blocks": 1,
        "seed": 1,
        "uploaded": true,
        "keep_open": false,
    }));
    assert_eq!(c1["ok"], json!(true), "CommitExtents(1): {c1}");
    assert_eq!(c1["commits"], json!(1));

    // 2. Host B attaches with token=2 and holds an open handle at commit 1 (without dropping A).
    let attached_b = host_b.call(&json!({
        "op": "AttachCell",
        "tenant": tenant,
        "cell": cell,
        "capacity": 8 * 1024 * 1024,
        "token": 2,
        "kind": "disk",
        "drop_first": true,
        "place_after": false,
    }));
    assert_eq!(attached_b["ok"], json!(true), "AttachCell(B): {attached_b}");

    let v_b1 = host_b.call(&json!({
        "op": "VerifyExtents",
        "tenant": tenant,
        "cell": cell,
        "expected_min_commits": 1,
        "strict_min": true,
        "keep_open": true,
    }));
    assert_eq!(v_b1["ok"], json!(true), "VerifyExtents(B, 1): {v_b1}");
    assert_eq!(v_b1["commits"], json!(1));

    // 3. Host A fences Host B via PlaceCell(token=3) and uploads commits 2 & 3.
    let placed_a = host_a.call(&json!({
        "op": "PlaceCell",
        "tenant": tenant,
        "cell": cell,
        "token": 3,
    }));
    assert_eq!(placed_a["ok"], json!(true), "PlaceCell(A, 3): {placed_a}");

    let c3 = host_a.call(&json!({
        "op": "CommitExtents",
        "tenant": tenant,
        "cell": cell,
        "count": 2,
        "blocks": 1,
        "seed": 2,
        "uploaded": true,
        "keep_open": true,
    }));
    assert_eq!(c3["ok"], json!(true), "CommitExtents(A, +2): {c3}");
    assert_eq!(c3["commits"], json!(3));

    // 4. VerifyExtents on fenced Host B must detect the stale open handle via bucket-checked
    //    reopen and report `stale_fenced: true` rather than a false `DATA_LOSS`.
    let v_b_stale = host_b.call(&json!({
        "op": "VerifyExtents",
        "tenant": tenant,
        "cell": cell,
        "expected_min_commits": 3,
        "strict_min": true,
        "keep_open": true,
    }));
    assert_eq!(v_b_stale["ok"], json!(false), "fenced B must not answer ok: {v_b_stale}");
    assert_eq!(v_b_stale["fatal"], json!(false), "fenced B must not fire DATA_LOSS: {v_b_stale}");
    assert_eq!(v_b_stale["stale_fenced"], json!(true), "expected stale_fenced: {v_b_stale}");

    // 5. VerifyExtents on unfenced Host A still strictly reports `DATA_LOSS` if the bucket-verified
    //    commit count is genuinely below `expected_min_commits` (proving no weakening).
    let v_a_ok = host_a.call(&json!({
        "op": "VerifyExtents",
        "tenant": tenant,
        "cell": cell,
        "expected_min_commits": 3,
        "strict_min": true,
        "keep_open": true,
    }));
    assert_eq!(v_a_ok["ok"], json!(true), "live A at 3 commits: {v_a_ok}");
    assert_eq!(v_a_ok["commits"], json!(3));

    let v_a_regress = host_a.call(&json!({
        "op": "VerifyExtents",
        "tenant": tenant,
        "cell": cell,
        "expected_min_commits": 4,
        "strict_min": true,
        "keep_open": false,
    }));
    assert_eq!(v_a_regress["ok"], json!(false), "real regression must fail: {v_a_regress}");
    assert_eq!(v_a_regress["fatal"], json!(true), "real regression must be fatal: {v_a_regress}");
    assert_eq!(v_a_regress["kind"], json!("data_loss"), "kind must be data_loss: {v_a_regress}");

    // 6. Ordered-only commits followed by tracked SyncCell report `synced_commits`, and re-attaching
    //    on Host B observes all 5 uploaded commits.
    let c5 = host_a.call(&json!({
        "op": "CommitExtents",
        "tenant": tenant,
        "cell": cell,
        "count": 2,
        "blocks": 1,
        "seed": 3,
        "uploaded": false,
        "keep_open": true,
    }));
    assert_eq!(c5["ok"], json!(true), "ordered CommitExtents: {c5}");
    assert_eq!(c5["commits"], json!(5));
    assert_eq!(c5["uploaded"], json!(false));

    let synced = host_a.call(&json!({
        "op": "SyncCell",
        "tenant": tenant,
        "cell": cell,
        "track_commits": true,
    }));
    assert_eq!(synced["ok"], json!(true), "SyncCell(track_commits): {synced}");
    assert_eq!(synced["synced_commits"], json!(5), "synced_commits must match: {synced}");

    let attached_b4 = host_b.call(&json!({
        "op": "AttachCell",
        "tenant": tenant,
        "cell": cell,
        "capacity": 8 * 1024 * 1024,
        "token": 4,
        "kind": "disk",
        "drop_first": true,
        "place_after": true,
    }));
    assert_eq!(attached_b4["ok"], json!(true), "re-AttachCell(B, 4): {attached_b4}");

    let v_b5 = host_b.call(&json!({
        "op": "VerifyExtents",
        "tenant": tenant,
        "cell": cell,
        "expected_min_commits": 5,
        "strict_min": true,
        "keep_open": false,
    }));
    assert_eq!(v_b5["ok"], json!(true), "VerifyExtents(B, 5): {v_b5}");
    assert_eq!(v_b5["commits"], json!(5));
}
