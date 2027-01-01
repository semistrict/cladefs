// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Regression tests for `cladefs-chaos-client` linearizability verification under fencing,
//! crash-lost `Commit::Ordered` tails, and `final_verification_pass` forced reopens (board 19856).

#![cfg(target_os = "linux")]

mod common;
use common::process::SpawnedDaemon;

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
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
        // Hold background timer uploads well past the test deadline so Ordered-only commits
        // remain strictly un-uploaded until an explicit UploadCell/SyncCell or takeover.
        cfg.bucket.upload_interval_secs = Some(3600);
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
fn verify_extents_reopens_fenced_stale_handle_and_tracks_ordered_syncs() {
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

    // 4a. VerifyExtents on fenced Host B (cached handle at 1 < expected_min 3) must detect the
    //     fenced handle via bucket-checked reopen and report `stale_fenced: true` (no DATA_LOSS).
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

    // 4b. VerifyExtents with `force_reopen: true` must ALSO reject a fenced host that still holds
    //     a LIVE cached handle in `state.open_cells` AT the exact `expected_min_commits` floor
    //     (final_verification_pass soundness). Use a fresh takeover cycle so B has an active
    //     cached handle at commit 3 when A fences it at token=4 without advancing commits.
    let attach_b_floor = host_b.call(&json!({
        "op": "AttachCell",
        "tenant": tenant,
        "cell": cell,
        "capacity": 8 * 1024 * 1024,
        "token": 4,
        "kind": "disk",
        "drop_first": true,
        "place_after": false,
    }));
    assert_eq!(attach_b_floor["ok"], json!(true), "AttachCell(B, 4): {attach_b_floor}");
    let cache_b_floor = host_b.call(&json!({
        "op": "VerifyExtents",
        "tenant": tenant,
        "cell": cell,
        "expected_min_commits": 3,
        "strict_min": true,
        "keep_open": true,
    }));
    assert_eq!(cache_b_floor["ok"], json!(true), "cache live handle on B at 3: {cache_b_floor}");
    assert_eq!(cache_b_floor["commits"], json!(3));

    // Fence B via A (token=5) while staying at commit 3; B's cached handle still holds commit 3!
    let close_a = host_a.call(&json!({
        "op": "CloseCell",
        "tenant": tenant,
        "cell": cell,
        "drop_local": false,
    }));
    assert_eq!(close_a["ok"], json!(true), "CloseCell(A): {close_a}");
    let fence_a5 = host_a.call(&json!({
        "op": "PlaceCell",
        "tenant": tenant,
        "cell": cell,
        "token": 5,
    }));
    assert_eq!(fence_a5["ok"], json!(true), "PlaceCell(A, 5): {fence_a5}");

    let v_b_floor = host_b.call(&json!({
        "op": "VerifyExtents",
        "tenant": tenant,
        "cell": cell,
        "expected_min_commits": 3,
        "strict_min": true,
        "force_reopen": true,
        "keep_open": false,
    }));
    assert_eq!(v_b_floor["ok"], json!(false), "force_reopen must reject fenced B: {v_b_floor}");
    assert_eq!(v_b_floor["fatal"], json!(false), "fenced B must not be fatal: {v_b_floor}");
    assert_eq!(v_b_floor["stale_fenced"], json!(true), "expected stale_fenced: {v_b_floor}");

    // 4c. Tracked SyncCell on a CLOSED cell must not leave a cached writer open that blocks a
    //     subsequent in-place PlaceCell with EBUSY (finding #8201).
    let closed_sync = host_a.call(&json!({
        "op": "SyncCell",
        "tenant": tenant,
        "cell": cell,
        "track_commits": true,
    }));
    assert_eq!(closed_sync["ok"], json!(true), "SyncCell on closed A: {closed_sync}");
    assert_eq!(closed_sync["synced_commits"], json!(3));
    let place_after_sync = host_a.call(&json!({
        "op": "PlaceCell",
        "tenant": tenant,
        "cell": cell,
        "token": 6,
    }));
    assert_eq!(
        place_after_sync["ok"],
        json!(true),
        "in-place PlaceCell after tracked SyncCell on closed cell must not hit EBUSY: {place_after_sync}"
    );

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

    // 6. Lost `Commit::Ordered` tail: write 2 Ordered-only commits on Host A (local=5, bucket=3),
    //    then take over on Host B from the bucket (dropping the un-uploaded tail so B recovers at
    //    3). Both UploadCell and SyncCell with `track_commits: true` on B must report
    //    `synced_commits: 3` (never 5), and strict verify passes at 3 while failing at 4.
    let c5_lost = host_a.call(&json!({
        "op": "CommitExtents",
        "tenant": tenant,
        "cell": cell,
        "count": 2,
        "blocks": 1,
        "seed": 3,
        "uploaded": false,
        "keep_open": true,
    }));
    assert_eq!(c5_lost["ok"], json!(true), "ordered CommitExtents on A: {c5_lost}");
    assert_eq!(c5_lost["commits"], json!(5));
    assert_eq!(c5_lost["uploaded"], json!(false));

    let attached_b4 = host_b.call(&json!({
        "op": "AttachCell",
        "tenant": tenant,
        "cell": cell,
        "capacity": 8 * 1024 * 1024,
        "token": 7,
        "kind": "disk",
        "drop_first": true,
        "place_after": true,
    }));
    assert_eq!(attached_b4["ok"], json!(true), "takeover AttachCell(B, 7): {attached_b4}");

    let upload_after_loss = host_b.call(&json!({
        "op": "UploadCell",
        "tenant": tenant,
        "cell": cell,
        "track_commits": true,
    }));
    assert_eq!(upload_after_loss["ok"], json!(true), "UploadCell after loss: {upload_after_loss}");
    assert_eq!(
        upload_after_loss["synced_commits"],
        json!(3),
        "UploadCell must report recovered 3, not lost 5: {upload_after_loss}"
    );

    let sync_after_loss = host_b.call(&json!({
        "op": "SyncCell",
        "tenant": tenant,
        "cell": cell,
        "track_commits": true,
    }));
    assert_eq!(sync_after_loss["ok"], json!(true), "SyncCell after loss: {sync_after_loss}");
    assert_eq!(
        sync_after_loss["synced_commits"],
        json!(3),
        "SyncCell must report recovered 3, not lost 5: {sync_after_loss}"
    );

    // 7. Surviving `Commit::Ordered` tail through BOTH `UploadCell` and `SyncCell`:
    //    7a. Ordered +2 -> UploadCell(track_commits: true) -> 5 durable on peer takeover.
    let c5 = host_b.call(&json!({
        "op": "CommitExtents",
        "tenant": tenant,
        "cell": cell,
        "count": 2,
        "blocks": 1,
        "seed": 4,
        "uploaded": false,
        "keep_open": true,
    }));
    assert_eq!(c5["ok"], json!(true), "ordered CommitExtents on B: {c5}");
    assert_eq!(c5["commits"], json!(5));

    let uploaded_5 = host_b.call(&json!({
        "op": "UploadCell",
        "tenant": tenant,
        "cell": cell,
        "track_commits": true,
    }));
    assert_eq!(uploaded_5["ok"], json!(true), "UploadCell(5): {uploaded_5}");
    assert_eq!(uploaded_5["synced_commits"], json!(5), "UploadCell synced_commits: {uploaded_5}");

    let attached_a5 = host_a.call(&json!({
        "op": "AttachCell",
        "tenant": tenant,
        "cell": cell,
        "capacity": 8 * 1024 * 1024,
        "token": 8,
        "kind": "disk",
        "drop_first": true,
        "place_after": true,
    }));
    assert_eq!(attached_a5["ok"], json!(true), "AttachCell(A, 8): {attached_a5}");

    let v_a5 = host_a.call(&json!({
        "op": "VerifyExtents",
        "tenant": tenant,
        "cell": cell,
        "expected_min_commits": 5,
        "strict_min": true,
        "force_reopen": true,
        "keep_open": true,
    }));
    assert_eq!(v_a5["ok"], json!(true), "VerifyExtents(A, 5): {v_a5}");
    assert_eq!(v_a5["commits"], json!(5));

    //    7b. Ordered +2 -> SyncCell(track_commits: true) -> 7 durable on peer takeover.
    let c7 = host_a.call(&json!({
        "op": "CommitExtents",
        "tenant": tenant,
        "cell": cell,
        "count": 2,
        "blocks": 1,
        "seed": 5,
        "uploaded": false,
        "keep_open": true,
    }));
    assert_eq!(c7["ok"], json!(true), "ordered CommitExtents on A: {c7}");
    assert_eq!(c7["commits"], json!(7));

    let synced_7 = host_a.call(&json!({
        "op": "SyncCell",
        "tenant": tenant,
        "cell": cell,
        "track_commits": true,
    }));
    assert_eq!(synced_7["ok"], json!(true), "SyncCell(7): {synced_7}");
    assert_eq!(synced_7["synced_commits"], json!(7), "SyncCell synced_commits: {synced_7}");

    let attached_b6 = host_b.call(&json!({
        "op": "AttachCell",
        "tenant": tenant,
        "cell": cell,
        "capacity": 8 * 1024 * 1024,
        "token": 9,
        "kind": "disk",
        "drop_first": true,
        "place_after": true,
    }));
    assert_eq!(attached_b6["ok"], json!(true), "AttachCell(B, 9): {attached_b6}");

    let v_b7 = host_b.call(&json!({
        "op": "VerifyExtents",
        "tenant": tenant,
        "cell": cell,
        "expected_min_commits": 7,
        "strict_min": true,
        "force_reopen": true,
        "keep_open": false,
    }));
    assert_eq!(v_b7["ok"], json!(true), "VerifyExtents(B, 7): {v_b7}");
    assert_eq!(v_b7["commits"], json!(7));
}

#[derive(Default)]
struct MockCellState {
    uploaded: u64,
    local: u64,
    capacity: u64,
    owner: usize,
    token: u64,
    final_fence_stage: u8, // 0=none, 1=fenced_sent, 2=reattached, 3=verified_after_reattach
}

const CONTROLLED_CELL_ID: u64 = 100;
const CONTROLLED_DIRECT_PREFIX: u64 = 3;

struct MockCluster {
    next_cell: AtomicU64,
    drop_ordered_tail_on_sync: bool,
    inject_final_fence: bool,
    saw_force_reopen_verify: AtomicBool,
    saw_final_reattach_and_verify: AtomicBool,
    saw_controlled_tail_sync: AtomicU64,
    cells: Mutex<HashMap<u64, MockCellState>>,
}

struct MockAgentServer {
    addr: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockAgentServer {
    fn start(host_idx: usize, cluster: Arc<MockCluster>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let c = Arc::clone(&cluster);
                        let s = Arc::clone(&stop_bg);
                        thread::spawn(move || serve_mock_conn(host_idx, stream, c, s));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { addr, stop, handle: Some(handle) }
    }
}

impl Drop for MockAgentServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            // Test server cleanup: join thread on teardown.
            let _ = h.join();
        }
    }
}

fn serve_mock_conn(
    host_idx: usize,
    stream: TcpStream,
    cluster: Arc<MockCluster>,
    stop: Arc<AtomicBool>,
) {
    // Test socket timeout: non-zero duration cannot fail.
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    while !stop.load(Ordering::Acquire) {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let req: Value = match serde_json::from_str(line.trim()) {
                    Ok(v) => v,
                    Err(_) => break,
                };
                let resp = handle_mock_op(host_idx, &cluster, &req);
                let mut out = serde_json::to_string(&resp).unwrap();
                out.push('\n');
                if writer.write_all(out.as_bytes()).is_err() {
                    break;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
}

fn handle_mock_op(host_idx: usize, cluster: &MockCluster, req: &Value) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    let cell = req.get("cell").and_then(Value::as_u64).unwrap_or(0);
    let tenant = req.get("tenant").and_then(Value::as_u64).unwrap_or(0);
    match op {
        "Health" => json!({ "ok": true, "status": "ok", "bucket": "cladefs" }),
        "CreateCell" => {
            let cap = req.get("capacity").and_then(Value::as_u64).unwrap_or(8 * 1024 * 1024);
            let id =
                if cell != 0 { cell } else { cluster.next_cell.fetch_add(1, Ordering::Relaxed) };
            let mut cells = cluster.cells.lock().unwrap();
            cells.entry(id).or_insert_with(|| MockCellState {
                uploaded: 0,
                local: 0,
                capacity: cap,
                owner: host_idx,
                token: 1,
                final_fence_stage: 0,
            });
            json!({
                "ok": true,
                "tenant": tenant,
                "cell": id,
                "cell_str": format!("{tenant}/{id}"),
                "capacity": cap,
                "bucket": "cladefs",
            })
        }
        "CommitExtents" => {
            let count = req.get("count").and_then(Value::as_u64).unwrap_or(1);
            let mut uploaded = req.get("uploaded").and_then(Value::as_bool).unwrap_or(true);
            let mut cells = cluster.cells.lock().unwrap();
            let Some(st) = cells.get_mut(&cell) else {
                return json!({ "ok": false, "fatal": false, "errno": "ENOENT" });
            };
            if st.owner != host_idx {
                return json!({ "ok": false, "fatal": false, "errno": "ESTALE" });
            }
            if cell == CONTROLLED_CELL_ID {
                // On cell-0 (id=100), allow direct uploaded commits ONLY to establish the exact
                // prefix `CONTROLLED_DIRECT_PREFIX` (3); every subsequent CommitExtents becomes
                // Ordered-only (`uploaded: false`), so ONLY a tracked UploadCell/SyncCell can
                // advance durable commits past 3.
                if st.uploaded < CONTROLLED_DIRECT_PREFIX {
                    st.local = CONTROLLED_DIRECT_PREFIX;
                    st.uploaded = CONTROLLED_DIRECT_PREFIX;
                    uploaded = true;
                } else {
                    st.local += count;
                    uploaded = false;
                }
            } else {
                st.local += count;
                if uploaded {
                    st.uploaded = st.local;
                }
            }
            json!({
                "ok": true,
                "commits": st.local,
                "committed_now": count,
                "last_seq": st.local,
                "hash": "0000000000000000",
                "capacity": st.capacity,
                "used": st.local * 4096,
                "uploaded": uploaded,
            })
        }
        "UploadCell" | "SyncCell" => {
            let track = req.get("track_commits").and_then(Value::as_bool).unwrap_or(false);
            let mut cells = cluster.cells.lock().unwrap();
            let Some(st) = cells.get_mut(&cell) else {
                return json!({ "ok": false, "fatal": false, "errno": "ENOENT" });
            };
            if st.owner != host_idx {
                return json!({ "ok": false, "fatal": false, "errno": "ESTALE" });
            }
            let had_ordered_tail = st.local > st.uploaded;
            if cluster.drop_ordered_tail_on_sync {
                // Simulate a host crash before sync that legally lost un-uploaded Ordered commits.
                st.local = st.uploaded;
            } else {
                st.uploaded = st.local;
            }
            if track {
                if cell == CONTROLLED_CELL_ID && had_ordered_tail {
                    cluster.saw_controlled_tail_sync.fetch_add(1, Ordering::Relaxed);
                }
                json!({ "ok": true, "synced_commits": st.uploaded })
            } else {
                json!({ "ok": true })
            }
        }
        "AttachCell" => {
            let tok = req.get("token").and_then(Value::as_u64).unwrap_or(1);
            let mut cells = cluster.cells.lock().unwrap();
            let Some(st) = cells.get_mut(&cell) else {
                return json!({ "ok": false, "fatal": false, "errno": "ENOENT" });
            };
            if tok >= st.token {
                st.owner = host_idx;
                st.token = tok;
                st.local = st.uploaded;
                if st.final_fence_stage == 1 {
                    st.final_fence_stage = 2;
                }
                json!({ "ok": true, "tenant": tenant, "cell": cell })
            } else {
                json!({ "ok": false, "fatal": false, "errno": "ESTALE" })
            }
        }
        "PlaceCell" => {
            let tok = req.get("token").and_then(Value::as_u64).unwrap_or(1);
            let mut cells = cluster.cells.lock().unwrap();
            let Some(st) = cells.get_mut(&cell) else {
                return json!({ "ok": false, "fatal": false, "errno": "ENOENT" });
            };
            if tok >= st.token {
                st.owner = host_idx;
                st.token = tok;
                st.local = st.uploaded;
                json!({ "ok": true, "token": tok })
            } else {
                json!({ "ok": false, "fatal": false, "errno": "ESTALE" })
            }
        }
        "VerifyExtents" => {
            let force_reopen = req.get("force_reopen").and_then(Value::as_bool).unwrap_or(false);
            let strict_min = req.get("strict_min").and_then(Value::as_bool).unwrap_or(false);
            let expected_min = req.get("expected_min_commits").and_then(Value::as_u64).unwrap_or(0);
            let mut cells = cluster.cells.lock().unwrap();
            let Some(st) = cells.get_mut(&cell) else {
                return json!({ "ok": false, "fatal": false, "errno": "ENOENT" });
            };
            if force_reopen {
                cluster.saw_force_reopen_verify.store(true, Ordering::Release);
                if cluster.inject_final_fence && st.final_fence_stage == 0 {
                    st.final_fence_stage = 1;
                    return json!({
                        "ok": false,
                        "fatal": false,
                        "stale_fenced": true,
                        "errno": "ESTALE",
                    });
                }
            }
            if st.owner != host_idx {
                return json!({
                    "ok": false,
                    "fatal": false,
                    "stale_fenced": true,
                    "errno": "ESTALE",
                });
            }
            if strict_min && st.local < expected_min {
                return json!({
                    "ok": false,
                    "fatal": true,
                    "kind": "data_loss",
                    "error": format!("DATA_LOSS got {} < {expected_min}", st.local),
                });
            }
            if force_reopen && st.final_fence_stage == 2 {
                st.final_fence_stage = 3;
                cluster.saw_final_reattach_and_verify.store(true, Ordering::Release);
            }
            json!({
                "ok": true,
                "commits": st.local,
                "verified_extents": st.local,
                "capacity": st.capacity,
                "used": st.local * 4096,
            })
        }
        "CloseCell" | "CloseAllCells" | "OpenCell" | "SetDiskGovernance" | "ShrinkMemory"
        | "WarmVersion" | "CancelMidRpc" => json!({ "ok": true }),
        "DeleteCell" => {
            let drop_only = req.get("drop_only").and_then(Value::as_bool).unwrap_or(false);
            if !drop_only {
                cluster.cells.lock().unwrap().remove(&cell);
            }
            json!({ "ok": true, "drop_only": drop_only })
        }
        _ => json!({ "ok": false, "fatal": false, "error": format!("unsupported {op}") }),
    }
}

#[test]
fn orchestrate_handles_crash_lost_ordered_tail_and_fenced_final_verify() {
    for drop_ordered_tail_on_sync in [true, false] {
        let cluster = Arc::new(MockCluster {
            next_cell: AtomicU64::new(CONTROLLED_CELL_ID),
            drop_ordered_tail_on_sync,
            inject_final_fence: true,
            saw_force_reopen_verify: AtomicBool::new(false),
            saw_final_reattach_and_verify: AtomicBool::new(false),
            saw_controlled_tail_sync: AtomicU64::new(0),
            cells: Mutex::new(HashMap::new()),
        });
        let a = MockAgentServer::start(0, Arc::clone(&cluster));
        let b = MockAgentServer::start(1, Arc::clone(&cluster));
        let model_dir = tempfile::tempdir().unwrap();
        let model_path = model_dir.path().join("model.json");

        let output = Command::new(env!("CARGO_BIN_EXE_cladefs-chaos-client"))
            .args([
                "orchestrate",
                &a.addr,
                &b.addr,
                "--suite",
                "ordered_mode",
                "--workers",
                "3",
                "--budget-ms",
                "650",
                "--model-out",
                model_path.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "orchestrate failed (drop_ordered={drop_ordered_tail_on_sync}): stdout={stdout} stderr={stderr}"
        );

        assert!(
            cluster.saw_force_reopen_verify.load(Ordering::Acquire),
            "final_verification_pass must send force_reopen=true"
        );
        assert!(
            cluster.saw_final_reattach_and_verify.load(Ordering::Acquire),
            "final_verification_pass must re-attach and re-verify after stale_fenced"
        );
        assert!(
            cluster.saw_controlled_tail_sync.load(Ordering::Relaxed) > 0,
            "orchestrate must cross an Ordered-only tail with a tracked sync on cell-0 (drop_ordered={drop_ordered_tail_on_sync})"
        );

        // On controlled cell-0 (id=100), direct uploaded commits never exceed 3. Therefore:
        // - Under `drop_ordered_tail_on_sync = true`, the model MUST stay at exact floor 3.
        // - Under `drop_ordered_tail_on_sync = false`, the model MUST advance past 3 to exact
        //   `actual.uploaded`, proving `synced_commits` actually updated `expected_min_commits`.
        let model: Value =
            serde_json::from_str(&std::fs::read_to_string(&model_path).unwrap()).unwrap();
        let cells_state = cluster.cells.lock().unwrap();
        let mut saw_controlled = false;
        for entry in model["cells"].as_array().expect("model.cells is array") {
            if entry["deleted"].as_bool() == Some(true) {
                continue;
            }
            let id_str = entry["id"].as_str().expect("cell id string");
            let cid: cladefs::CellId = id_str.parse().expect("valid CellId");
            let expected_min = entry["expected_min_commits"].as_u64().unwrap();
            let actual = cells_state.get(&cid.id).expect("live cell exists in mock cluster");
            assert!(
                expected_min <= actual.uploaded,
                "model expected_min_commits ({expected_min}) exceeded durable uploaded ({}) on cell {} (drop_ordered={drop_ordered_tail_on_sync})",
                actual.uploaded,
                cid.id,
            );
            if cid.id == CONTROLLED_CELL_ID {
                saw_controlled = true;
                assert_eq!(
                    actual.final_fence_stage, 3,
                    "controlled cell-0 must complete fence -> re-attach -> force_reopen verify"
                );
                if drop_ordered_tail_on_sync {
                    assert_eq!(
                        expected_min, CONTROLLED_DIRECT_PREFIX,
                        "lost Ordered tail must keep cell-0 floor at exact prefix {CONTROLLED_DIRECT_PREFIX}"
                    );
                } else {
                    assert!(
                        actual.uploaded > CONTROLLED_DIRECT_PREFIX,
                        "surviving Ordered tail must upload past {CONTROLLED_DIRECT_PREFIX}, got {}",
                        actual.uploaded
                    );
                    assert_eq!(
                        expected_min, actual.uploaded,
                        "orchestrate must advance cell-0 expected_min_commits from synced_commits to exact {}",
                        actual.uploaded
                    );
                }
            }
        }
        assert!(saw_controlled, "controlled cell-0 must be present in model output");
    }
}

#[test]
fn orchestrate_flags_lost_peer_wal_tail_as_data_loss() {
    let cluster = Arc::new(MockCluster {
        next_cell: AtomicU64::new(CONTROLLED_CELL_ID),
        drop_ordered_tail_on_sync: true,
        inject_final_fence: false,
        saw_force_reopen_verify: AtomicBool::new(false),
        saw_final_reattach_and_verify: AtomicBool::new(false),
        saw_controlled_tail_sync: AtomicU64::new(0),
        cells: Mutex::new(HashMap::new()),
    });
    let a = MockAgentServer::start(0, Arc::clone(&cluster));
    let b = MockAgentServer::start(1, Arc::clone(&cluster));
    let model_dir = tempfile::tempdir().unwrap();
    let model_path = model_dir.path().join("model.json");

    let output = Command::new(env!("CARGO_BIN_EXE_cladefs-chaos-client"))
        .args([
            "orchestrate",
            &a.addr,
            &b.addr,
            "--suite",
            "concurrent_control",
            "--workers",
            "3",
            "--budget-ms",
            "650",
            "--model-out",
            model_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains("DATA_LOSS"),
        "Peer WAL suite must flag dropped WAL-acked commits as DATA_LOSS, got status={:?} stderr={stderr}",
        output.status
    );
}
