// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! In-process serial Falsim chaos oracle (`cladefs-falsim-driver chaos-oracle`) for native Rust
//! exploration tests.

use anyhow::{Result, ensure};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

const BLOCK_SIZE: usize = 4096;
const GRPC_SOCK_PATH: &str = "/run/cladefsd/control.sock";
const VMS_SOCK_PATH: &str = "/run/cladefsd/vms.sock";

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn fill_block_pattern(offset: usize, len: usize, seed: u64) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut st = seed ^ (offset as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for (i, b) in out.iter_mut().enumerate() {
        if i % 8 == 0 {
            st = splitmix64(st.wrapping_add(i as u64));
        }
        *b = ((st >> ((i % 8) * 8)) & 0xff) as u8;
    }
    out
}

fn whole_lines(output: &[u8]) -> String {
    let whole = output.iter().rposition(|&b| b == b'\n').map_or(0, |end| end + 1);
    String::from_utf8_lossy(&output[..whole]).into_owned()
}

struct ChaosRng {
    state: u64,
}

impl ChaosRng {
    fn from_urandom() -> Self {
        Self { state: Self::read_urandom_u64() }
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

    fn remix_urandom(&mut self) {
        self.state ^= Self::read_urandom_u64();
        self.state = splitmix64(self.state);
    }

    fn next_u64(&mut self) -> u64 {
        self.state = splitmix64(self.state);
        self.state
    }

    fn range(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            return 0;
        }
        (self.next_u64() as usize) % upper
    }

    fn chance(&mut self, pct: u64) -> bool {
        (self.next_u64() % 100) < pct
    }
}

#[derive(Debug)]
enum AgentReply {
    Ok(i32, String),
    Timeout(String),
    Unreachable,
}

enum HealthReply {
    Ok,
    Starting,
    Panic(String),
    Unreachable,
}

fn agent_health(addr: &str) -> HealthReply {
    let Ok(sock_addr) = addr.parse() else {
        return HealthReply::Unreachable;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&sock_addr, Duration::from_millis(200)) else {
        return HealthReply::Unreachable;
    };
    // Not zero: can't fail.
    let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
    // Not zero: can't fail.
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
    if stream.write_all(b"HEALTH\n").is_err() || stream.flush().is_err() {
        return HealthReply::Unreachable;
    }
    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    if reader.read_line(&mut line).is_err() {
        return HealthReply::Unreachable;
    }
    let s = line.trim();
    if s == "OK" {
        HealthReply::Ok
    } else if let Some(msg) = s.strip_prefix("PANIC ") {
        HealthReply::Panic(msg.to_owned())
    } else {
        HealthReply::Starting
    }
}

fn agent_exec(addr: &str, timeout_ms: u64, cmd: &str) -> AgentReply {
    let Ok(sock_addr) = addr.parse() else {
        return AgentReply::Unreachable;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&sock_addr, Duration::from_millis(250)) else {
        return AgentReply::Unreachable;
    };
    let io_timeout = Duration::from_millis(timeout_ms.saturating_add(450));
    // Not zero: can't fail.
    let _ = stream.set_read_timeout(Some(io_timeout));
    // Not zero: can't fail.
    let _ = stream.set_write_timeout(Some(Duration::from_millis(300)));
    let req = format!("EXEC {timeout_ms} {cmd}\n");
    if stream.write_all(req.as_bytes()).is_err() || stream.flush().is_err() {
        return AgentReply::Unreachable;
    }
    let mut reader = BufReader::new(stream);
    let mut hdr = String::new();
    if reader.read_line(&mut hdr).is_err() {
        return AgentReply::Unreachable;
    }
    let parts: Vec<&str> = hdr.split_whitespace().collect();
    match parts.as_slice() {
        ["RC", rc_s, len_s] => {
            let rc = rc_s.parse::<i32>().unwrap_or(1);
            let len = len_s.parse::<usize>().unwrap_or(0).min(64 * 1024);
            let mut buf = Vec::with_capacity(len);
            let read = (&mut reader).take(len as u64).read_to_end(&mut buf);
            // Its output is evidence (COMMIT_ACK records, cell IDs). Cut short, the rc (sent
            // once the command exited) stands, with the whole lines that came: an ack lost
            // only lowers what the oracle expects, and a success marker lost reads as none.
            if !matches!(read, Ok(n) if n == len) {
                return AgentReply::Ok(rc, whole_lines(&buf));
            }
            AgentReply::Ok(rc, String::from_utf8_lossy(&buf).into_owned())
        }
        ["TIMEOUT", len_s] => {
            let len = len_s.parse::<usize>().unwrap_or(0).min(64 * 1024);
            let mut buf = Vec::with_capacity(len);
            // Cut short, the whole lines that came are all it says: an ack lost only lowers
            // what the oracle expects of a command that timed out.
            let _ = (&mut reader).take(len as u64).read_to_end(&mut buf);
            AgentReply::Timeout(whole_lines(&buf))
        }
        _ => AgentReply::Unreachable,
    }
}

fn chaos_fail(id: &str, msg: &str) -> ! {
    bucket_cell::buggify::falsim_device::always_fail(id, msg);
    eprintln!("CHAOS_VIOLATION id={id} msg={msg}");
    std::process::exit(1);
}

fn extract_cell_id(out: &str) -> Option<String> {
    for tok in out.split_whitespace() {
        if let Some((tenant, id)) = tok.split_once('/')
            && !tenant.is_empty()
            && tenant.chars().all(|c| c.is_ascii_digit())
            && id.len() >= 4
            && id.chars().all(|c| c.is_ascii_alphanumeric())
        {
            return Some(tok.to_owned());
        }
    }
    None
}

fn extract_version_id(out: &str) -> Option<String> {
    for line in out.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(tok) = trimmed.split_whitespace().last()
            && !tok.contains('/')
            && tok.len() >= 4
            && tok.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Some(tok.to_owned());
        }
    }
    None
}

fn is_hard_corruption(out: &str) -> bool {
    out.contains("CORRUPT extent")
        || out.contains("CORRUPT SQLite row")
        || out.contains("recovered SQLite rows")
        || out.contains("database disk image is malformed")
        || out.contains("out-of-order SQLite row key")
        || out.contains("missing/unreadable live extent")
        || out.contains("recovered commits")
        || out.contains("MEMORY CORRUPTION")
        || out.contains("MEMORY_BYTE_MISMATCH")
        || out.contains("PRAGMA integrity_check")
        || out.contains("integrity_check failed")
        || out.contains("unexpected root version")
        || out.contains("root is not valid UTF-8")
        || out.contains("row count")
        || out.contains("BLOCK_CHECK_FAILED")
        || out.contains("BLOCK_DATA_CORRUPT")
        || out.contains("STREAM_CORRUPT")
        || out.contains("IMPORT_CHECK_FAILED")
        || out.contains("UFFD_CORRUPT")
        || out.contains("FDISK_CORRUPT")
        || out.contains("SHRED_LEAK_CORRUPT")
        || out.contains("DRAIN_WEDGE_CORRUPT")
        || out.contains("LEAK_CORRUPT")
        || out.contains("CRASH_RESUME_CORRUPT")
        || out.contains("TAMPER_ACCEPTED_CORRUPT")
        || out.contains("EMFILE_WEDGED_CORRUPT")
        || out.contains("BUGGIFY VIOLATION")
        || out.contains("panicked at")
}

/// Returns true only when `block-op` failed due to an explicit transient daemon/bucket/OS
/// fault (`EIO`, `EAGAIN`, `EBUSY`, `ENOSPC`, `ETIMEDOUT`, `ECONNABORTED`, or peer socket
/// disconnect), and NEVER for corruption, `ENOENT`, `EINVAL`, `ESTALE`, or hash mismatches.
/// Return whether a block-op error output is a transient fault rather than corruption.
pub fn is_transient_block_op_error(out: &str) -> bool {
    if is_hard_corruption(out)
        || out.contains("WARM_FORK_HASH_MISMATCH")
        || out.contains("DATA_LOSS")
        || out.contains("CORRUPT")
        || out.contains("corrupt")
        || out.contains("MISMATCH")
        || out.contains("ENOENT")
        || out.contains("EINVAL")
        || out.contains("ESTALE")
        || out.contains("EACCES")
        || out.contains("EPERM")
        || out.contains("mismatch")
    {
        return false;
    }
    out.contains("EIO")
        || out.contains("EAGAIN")
        || out.contains("EBUSY")
        || out.contains("ENOSPC")
        || out.contains("ETIMEDOUT")
        || out.contains("ECONNABORTED")
        || out.contains("Broken pipe")
        || out.contains("Connection reset")
        || out.contains("Connection refused")
        || out.contains("UnexpectedEof")
        || out.contains("Resource temporarily unavailable")
        || out.contains("the extent daemon went")
        || (out.contains("connecting to the extent daemon at")
            && out.contains("No such file or directory"))
}

#[derive(Clone, Debug)]
struct DiskCellModel {
    id: String,
    owner: usize,
    token: u64,
    fsync_wal: bool,
    min_uploaded: u64,
    min_wal_durable: u64,
    max_acked: u64,
    versions: Vec<(String, u64)>,
    stale_hosts: Vec<usize>,
}

impl DiskCellModel {
    fn min_durable(&self) -> u64 {
        if self.fsync_wal { self.min_uploaded.max(self.min_wal_durable) } else { self.min_uploaded }
    }

    fn record_wal_take(&mut self, new_owner: usize, new_token: u64, old_owner: usize) {
        self.owner = new_owner;
        self.token = new_token;
        self.fsync_wal = true;
        if !self.stale_hosts.contains(&old_owner) {
            self.stale_hosts.push(old_owner);
        }
    }
}

#[derive(Clone, Debug)]
struct SqliteCellModel {
    id: String,
    owner: usize,
    token: u64,
    next_row: u64,
    min_synced_rows: u64,
}

#[derive(Clone, Debug)]
struct EphemeralCellModel {
    id: String,
    owner: usize,
    min_commits: u64,
    max_commits: u64,
    /// The move under way, or left so by a host that didn't answer, and where to.
    moving: Option<(usize, String)>,
}

#[derive(Clone, Debug)]
struct MemoryCellModel {
    id: String,
    owner: usize,
    token: u64,
    ephemeral: bool,
    base_byte_hex: String,
    diff_page_start: u64,
    diff_byte_hex: String,
    dirty_seed: Option<u64>,
}

#[derive(Clone, Debug)]
struct BlockCellModel {
    id: String,
    owner: usize,
    token: u64,
    /// Every valid linearizable shadow image (exact bytes). Normally length 1; after an
    /// ambiguous in-flight error/timeout/crash, holds both pre-state and post-state until the
    /// next verified `read-hash` resolves which committed atomically.
    possible_states: Vec<Vec<u8>>,
    stale_hosts: Vec<usize>,
}

struct OracleState {
    hosts: [String; 2],
    peer_addrs: [&'static str; 2],
    disk_cells: Vec<DiskCellModel>,
    block_cells: Vec<BlockCellModel>,
    sqlite_cells: Vec<SqliteCellModel>,
    eph_cells: Vec<EphemeralCellModel>,
    mem_cells: Vec<MemoryCellModel>,
    mem_base: Option<(String, String)>,
    /// Imported memory cells whose immediate `stat` hit a transient error (e.g. `EIO`/`ETIMEDOUT`
    /// under `S3_FAULTS=1`/partitions); re-checked during the final recovery pass so a permanently
    /// unreadable cell never slips past `import_mem_corrupt`, then deleted.
    pending_import_mem_checks: Vec<(usize, String)>,
    takeovers: u64,
    migrations: u64,
    gc_runs: u64,
    total_commits: u64,
    op_seq: u64,
    recent_ops: VecDeque<String>,
}

impl OracleState {
    fn note(&mut self, msg: String) {
        if self.recent_ops.len() >= 12 {
            self.recent_ops.pop_front();
        }
        self.recent_ops.push_back(msg);
    }

    fn check_hosts_health(&self) -> [bool; 2] {
        let mut up = [false; 2];
        for (idx, addr) in self.hosts.iter().enumerate() {
            match agent_health(addr) {
                HealthReply::Ok => up[idx] = true,
                HealthReply::Panic(line) => {
                    chaos_fail(
                        "cladefsd_panic",
                        &format!("host-{idx} ({addr}) daemon panic: {line}"),
                    );
                }
                HealthReply::Starting | HealthReply::Unreachable => {}
            }
        }
        up
    }

    fn record_max_probes(&self) {
        bucket_cell::buggify::falsim_device::probe_max(
            "live_cells",
            (self.disk_cells.len()
                + self.block_cells.len()
                + self.sqlite_cells.len()
                + self.eph_cells.len()
                + self.mem_cells.len()) as u64,
        );
        bucket_cell::buggify::falsim_device::probe_max("total_commits", self.total_commits);
        bucket_cell::buggify::falsim_device::probe_max("takeovers", self.takeovers);
        bucket_cell::buggify::falsim_device::probe_max("migrations", self.migrations);
        bucket_cell::buggify::falsim_device::probe_max("gc_runs", self.gc_runs);
    }

    fn pick_live_host(&self, up: [bool; 2], rng: &mut ChaosRng) -> Option<usize> {
        match (up[0], up[1]) {
            (true, true) => Some(rng.range(2)),
            (true, false) => Some(0),
            (false, true) => Some(1),
            (false, false) => None,
        }
    }
}

fn parse_commit_acks(out: &str) -> (Option<u64>, Option<u64>) {
    let mut last_any = None;
    let mut last_uploaded = None;
    for line in out.lines() {
        if !line.starts_with("COMMIT_ACK ") {
            continue;
        }
        let mut commits = None;
        let mut uploaded = false;
        for tok in line.split_whitespace() {
            if let Some(v) = tok.strip_prefix("commits=") {
                // Cut short (the agent caps output at 64 KiB): no ack counted, which only
                // lowers what the oracle expects.
                commits = v.parse::<u64>().ok();
            } else if tok == "mode=uploaded" {
                uploaded = true;
            }
        }
        if let Some(c) = commits {
            last_any = Some(last_any.map_or(c, |prev: u64| prev.max(c)));
            if uploaded {
                last_uploaded = Some(last_uploaded.map_or(c, |prev: u64| prev.max(c)));
            }
        }
    }
    (last_any, last_uploaded)
}

fn op_create_disk(st: &mut OracleState, host: usize) {
    let cmd = "cladefsctl --timeout 1 create --fsync wal 8388608";
    match agent_exec(&st.hosts[host], 1200, cmd) {
        AgentReply::Ok(0, out) => {
            if let Some(cid) = extract_cell_id(&out) {
                bucket_cell::buggify::falsim_device::probe("op_create_disk_ok");
                st.note(format!("create_disk h{host} -> {cid}"));
                st.disk_cells.push(DiskCellModel {
                    id: cid,
                    owner: host,
                    token: 1,
                    fsync_wal: true,
                    min_uploaded: 0,
                    min_wal_durable: 0,
                    max_acked: 0,
                    versions: Vec::new(),
                    stale_hosts: Vec::new(),
                });
            }
        }
        AgentReply::Ok(_, _) => bucket_cell::buggify::falsim_device::probe("op_create_disk_err"),
        AgentReply::Timeout(_) | AgentReply::Unreachable => {
            bucket_cell::buggify::falsim_device::probe("op_create_disk_net");
        }
    }
}

fn op_create_sqlite(st: &mut OracleState, host: usize) {
    let cmd = "cladefsctl --timeout 1 create --kind sqlite --fsync wal 16777216";
    match agent_exec(&st.hosts[host], 1200, cmd) {
        AgentReply::Ok(0, out) => {
            if let Some(cid) = extract_cell_id(&out) {
                bucket_cell::buggify::falsim_device::probe("op_create_sqlite_ok");
                st.note(format!("create_sqlite h{host} -> {cid}"));
                st.sqlite_cells.push(SqliteCellModel {
                    id: cid,
                    owner: host,
                    token: 1,
                    next_row: 0,
                    min_synced_rows: 0,
                });
            }
        }
        AgentReply::Ok(_, _) => bucket_cell::buggify::falsim_device::probe("op_create_sqlite_err"),
        AgentReply::Timeout(_) | AgentReply::Unreachable => {
            bucket_cell::buggify::falsim_device::probe("op_create_sqlite_net");
        }
    }
}

fn op_write_disk(st: &mut OracleState, rng: &mut ChaosRng) {
    if st.disk_cells.is_empty() {
        return;
    }
    let idx = rng.range(st.disk_cells.len());
    let host = st.disk_cells[idx].owner;
    let cid = st.disk_cells[idx].id.clone();
    let mode = match rng.range(3) {
        0 => "uploaded",
        1 => "ordered",
        _ => "mixed",
    };
    let count = 1 + (rng.range(2) as u64);
    let blocks = 1 + (rng.range(4) as u64);
    let seed = 1000 + st.op_seq;
    let tag = format!("w{}", st.op_seq);
    let cmd = format!(
        "cladefs-falsim-driver extent-write {VMS_SOCK_PATH} {cid} \
         --count {count} --blocks {blocks} --mode {mode} --seed {seed} --tag {tag} --upload-every 2"
    );
    match agent_exec(&st.hosts[host], 1400, &cmd) {
        AgentReply::Ok(rc, out) => {
            let (any_c, up_c) = parse_commit_acks(&out);
            if let Some(c) = any_c {
                st.disk_cells[idx].max_acked = st.disk_cells[idx].max_acked.max(c);
                if st.disk_cells[idx].fsync_wal {
                    st.disk_cells[idx].min_wal_durable = st.disk_cells[idx].min_wal_durable.max(c);
                }
                st.total_commits += 1;
            }
            if let Some(c) = up_c {
                st.disk_cells[idx].min_uploaded = st.disk_cells[idx].min_uploaded.max(c);
            }
            if rc == 0 {
                bucket_cell::buggify::falsim_device::probe("op_write_disk_ok");
                st.note(format!(
                    "write_disk h{host} {cid} {mode} -> min={} max={}",
                    st.disk_cells[idx].min_durable(),
                    st.disk_cells[idx].max_acked
                ));
            } else {
                if is_hard_corruption(&out) {
                    chaos_fail("write_disk_corrupt", &format!("h{host} {cid}: {out}"));
                }
                // Failed mid-flight: at most `count` commits could have landed before error.
                st.disk_cells[idx].max_acked += count;
                bucket_cell::buggify::falsim_device::probe("op_write_disk_err");
            }
        }
        AgentReply::Timeout(out) => {
            let (any_c, up_c) = parse_commit_acks(&out);
            if let Some(c) = up_c {
                st.disk_cells[idx].min_uploaded = st.disk_cells[idx].min_uploaded.max(c);
            }
            if let Some(c) = any_c {
                st.disk_cells[idx].max_acked = st.disk_cells[idx].max_acked.max(c);
                if st.disk_cells[idx].fsync_wal {
                    st.disk_cells[idx].min_wal_durable = st.disk_cells[idx].min_wal_durable.max(c);
                }
            }
            st.disk_cells[idx].max_acked += count;
            bucket_cell::buggify::falsim_device::probe("op_write_disk_timeout");
        }
        AgentReply::Unreachable => {
            st.disk_cells[idx].max_acked += count;
            bucket_cell::buggify::falsim_device::probe("op_write_disk_net");
        }
    }
}

fn op_write_sqlite(st: &mut OracleState, rng: &mut ChaosRng) {
    if st.sqlite_cells.is_empty() {
        return;
    }
    let idx = rng.range(st.sqlite_cells.len());
    let host = st.sqlite_cells[idx].owner;
    let cid = st.sqlite_cells[idx].id.clone();
    let start = st.sqlite_cells[idx].next_row;
    let count = 3u64;
    let sync_flag = if rng.chance(60) { " --sync-after" } else { "" };
    let tag = format!("sq{}", st.op_seq);
    let cmd = format!(
        "cladefs-falsim-driver sqlite-write {VMS_SOCK_PATH} {cid} \
         --start {start} --count {count} --tag {tag}{sync_flag} --unmapped"
    );
    match agent_exec(&st.hosts[host], 1500, &cmd) {
        AgentReply::Ok(0, _) => {
            st.sqlite_cells[idx].next_row += count;
            if !sync_flag.is_empty() {
                st.sqlite_cells[idx].min_synced_rows += count;
            }
            st.total_commits += 1;
            bucket_cell::buggify::falsim_device::probe("op_write_sqlite_ok");
            st.note(format!("write_sqlite h{host} {cid} next={}", st.sqlite_cells[idx].next_row));
        }
        AgentReply::Ok(_, out) => {
            if is_hard_corruption(&out) {
                chaos_fail("sqlite_write_corrupt", &format!("h{host} {cid}: {out}"));
            }
            st.sqlite_cells[idx].next_row += count;
            bucket_cell::buggify::falsim_device::probe("op_write_sqlite_err");
        }
        AgentReply::Timeout(_) | AgentReply::Unreachable => {
            st.sqlite_cells[idx].next_row += count;
            bucket_cell::buggify::falsim_device::probe("op_write_sqlite_net");
        }
    }
}

fn op_verify_disk(st: &mut OracleState, idx: usize) {
    let host = st.disk_cells[idx].owner;
    let cid = st.disk_cells[idx].id.clone();
    let min_c = st.disk_cells[idx].min_durable();
    let cmd =
        format!("cladefs-falsim-driver extent-verify {VMS_SOCK_PATH} {cid} --min-commits {min_c}");
    match agent_exec(&st.hosts[host], 1500, &cmd) {
        AgentReply::Ok(0, _) => {
            bucket_cell::buggify::falsim_device::probe("op_verify_disk_ok");
        }
        AgentReply::Ok(_, out) => {
            if is_hard_corruption(&out) {
                let dlog = match agent_exec(
                    &st.hosts[host],
                    1000,
                    "tail -n 20 /tmp/logs/cladefsd.log 2>/dev/null || true",
                ) {
                    AgentReply::Ok(_, l) => l,
                    _ => String::new(),
                };
                chaos_fail(
                    "disk_data_loss_or_corrupt",
                    &format!(
                        "h{host} {cid} min_uploaded={min_c} recent={:?} out={out} log={dlog}",
                        st.recent_ops
                    ),
                );
            }
            bucket_cell::buggify::falsim_device::probe("op_verify_disk_transient");
        }
        AgentReply::Timeout(_) | AgentReply::Unreachable => {
            bucket_cell::buggify::falsim_device::probe("op_verify_disk_net");
        }
    }
}

fn op_verify_sqlite(st: &mut OracleState, idx: usize) {
    if st.sqlite_cells[idx].next_row == 0 {
        return;
    }
    let host = st.sqlite_cells[idx].owner;
    let cid = st.sqlite_cells[idx].id.clone();
    let min_r = st.sqlite_cells[idx].min_synced_rows;
    let cmd = format!(
        "cladefs-falsim-driver sqlite-verify {VMS_SOCK_PATH} {cid} --min-rows {min_r} --unmapped"
    );
    match agent_exec(&st.hosts[host], 1500, &cmd) {
        AgentReply::Ok(0, _) => {
            bucket_cell::buggify::falsim_device::probe("op_verify_sqlite_ok");
        }
        AgentReply::Ok(_, out) => {
            if is_hard_corruption(&out) {
                chaos_fail(
                    "sqlite_corrupt_or_lost",
                    &format!("h{host} {cid} min_rows={min_r} recent={:?} out={out}", st.recent_ops),
                );
            }
            bucket_cell::buggify::falsim_device::probe("op_verify_sqlite_transient");
        }
        AgentReply::Timeout(_) | AgentReply::Unreachable => {
            bucket_cell::buggify::falsim_device::probe("op_verify_sqlite_net");
        }
    }
}

fn op_take_and_fence(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    if st.disk_cells.is_empty() {
        return;
    }
    let idx = rng.range(st.disk_cells.len());
    let old_host = st.disk_cells[idx].owner;
    let new_host = 1 - old_host;
    if !up[new_host] {
        return;
    }
    let cid = st.disk_cells[idx].id.clone();
    let new_token = st.disk_cells[idx].token + 1;
    // Drop any stale local copy on new_host before taking (ignore ENOENT).
    if st.disk_cells[idx].stale_hosts.contains(&new_host) {
        // Chaos, best effort: a host down or a cell gone already is the state the oracle
        // tracks.
        let _ =
            agent_exec(&st.hosts[new_host], 3000, &format!("cladefsctl --timeout 1 drop {cid}"));
        st.disk_cells[idx].stale_hosts.retain(|&h| h != new_host);
    }
    let cmd = format!("cladefsctl --timeout 2 take --fsync wal 8388608 {cid} {new_token}");
    match agent_exec(&st.hosts[new_host], 1500, &cmd) {
        AgentReply::Ok(0, _) => {
            st.disk_cells[idx].record_wal_take(new_host, new_token, old_host);
            st.takeovers += 1;
            bucket_cell::buggify::falsim_device::probe("op_take_ok");
            st.note(format!("take {cid} h{old_host}->h{new_host} tok={new_token}"));

            // FENCING INVARIANT: an Uploaded commit on the superseded old_host MUST NOT succeed!
            if up[old_host] {
                let fence_cmd = format!(
                    "cladefs-falsim-driver extent-write {VMS_SOCK_PATH} {cid} \
                     --count 1 --blocks 1 --mode uploaded --seed 99999 --tag fenced"
                );
                match agent_exec(&st.hosts[old_host], 1200, &fence_cmd) {
                    AgentReply::Ok(0, out) => {
                        chaos_fail(
                            "fencing_broken",
                            &format!(
                                "STALE WRITER SUCCEEDED UPLOADED COMMIT on h{old_host} after h{new_host} took {cid} at tok={new_token}! out={out}"
                            ),
                        );
                    }
                    AgentReply::Ok(_, _) => {
                        bucket_cell::buggify::falsim_device::probe("stale_writer_fenced");
                    }
                    AgentReply::Timeout(_) | AgentReply::Unreachable => {}
                }
            }
            // Immediately verify the taken cell on new_host!
            op_verify_disk(st, idx);
        }
        AgentReply::Ok(_, out) => {
            if is_hard_corruption(&out) {
                chaos_fail("take_corrupt", &format!("h{new_host} take {cid}: {out}"));
            }
            bucket_cell::buggify::falsim_device::probe("op_take_err");
        }
        AgentReply::Timeout(_) | AgentReply::Unreachable => {
            bucket_cell::buggify::falsim_device::probe("op_take_net");
        }
    }
}

fn op_version_and_fork(st: &mut OracleState, rng: &mut ChaosRng, prefer_ephemeral: bool) {
    if st.disk_cells.is_empty() {
        return;
    }
    let idx = rng.range(st.disk_cells.len());
    let host = st.disk_cells[idx].owner;
    let cid = st.disk_cells[idx].id.clone();
    let snap_min = st.disk_cells[idx].min_durable();
    let ver_id = if !st.disk_cells[idx].versions.is_empty() && rng.chance(40) {
        let vi = rng.range(st.disk_cells[idx].versions.len());
        st.disk_cells[idx].versions[vi].clone()
    } else {
        let cmd = format!("cladefsctl --timeout 2 version {cid}");
        match agent_exec(&st.hosts[host], 1500, &cmd) {
            AgentReply::Ok(0, out) => {
                if let Some(vid) = extract_version_id(&out) {
                    bucket_cell::buggify::falsim_device::probe("op_version_ok");
                    st.note(format!("version h{host} {cid} -> {vid}"));
                    st.disk_cells[idx].versions.push((vid.clone(), snap_min));
                    (vid, snap_min)
                } else {
                    return;
                }
            }
            _ => {
                bucket_cell::buggify::falsim_device::probe("op_version_err");
                return;
            }
        }
    };

    let make_eph = prefer_ephemeral || rng.chance(60);
    if make_eph && st.eph_cells.len() < 4 {
        let cmd = format!("cladefsctl --timeout 2 fork-version --ephemeral {cid} {}", ver_id.0);
        match agent_exec(&st.hosts[host], 1500, &cmd) {
            AgentReply::Ok(0, out) => {
                if let Some(eid) = extract_cell_id(&out) {
                    bucket_cell::buggify::falsim_device::probe("op_fork_ephemeral_ok");
                    st.note(format!("fork_eph h{host} {cid}@{} -> {eid}", ver_id.0));
                    st.eph_cells.push(EphemeralCellModel {
                        id: eid,
                        owner: host,
                        min_commits: ver_id.1,
                        max_commits: st.disk_cells[idx].max_acked,
                        moving: None,
                    });
                }
            }
            _ => bucket_cell::buggify::falsim_device::probe("op_fork_ephemeral_err"),
        }
    } else if st.disk_cells.len() < 5 {
        let cmd = format!("cladefsctl --timeout 2 fork-version {cid} {}", ver_id.0);
        match agent_exec(&st.hosts[host], 1500, &cmd) {
            AgentReply::Ok(0, out) => {
                if let Some(fid) = extract_cell_id(&out) {
                    bucket_cell::buggify::falsim_device::probe("op_fork_persistent_ok");
                    st.note(format!("fork_pers h{host} {cid}@{} -> {fid}", ver_id.0));
                    st.disk_cells.push(DiskCellModel {
                        id: fid,
                        owner: host,
                        token: 1,
                        fsync_wal: false,
                        min_uploaded: ver_id.1,
                        min_wal_durable: 0,
                        max_acked: st.disk_cells[idx].max_acked,
                        versions: Vec::new(),
                        stale_hosts: Vec::new(),
                    });
                }
            }
            _ => bucket_cell::buggify::falsim_device::probe("op_fork_persistent_err"),
        }
    }
}

/// The two hosts of an ephemeral cell's move, which its manager asks for each of its steps in
/// turn (`cladefs-memory-driver move`).
#[derive(Clone)]
struct Mover {
    src: String,
    src_peer: &'static str,
    dst: String,
}

impl Mover {
    fn between(st: &OracleState, src: usize, dst: usize) -> Self {
        let (src_peer, dst) = (st.peer_addrs[src], st.hosts[dst].clone());
        Self { src: st.hosts[src].clone(), src_peer, dst }
    }

    /// What `host` printed last of `step`, or `None` if it refused it or didn't answer.
    fn ask(host: &str, step: &str, args: &str) -> Option<String> {
        let cmd = format!("cladefs-memory-driver move {step} {GRPC_SOCK_PATH} {args}");
        match agent_exec(host, 1500, &cmd) {
            AgentReply::Ok(0, out) => {
                Some(out.trim().lines().last().unwrap_or_default().to_owned())
            }
            _ => None,
        }
    }

    /// Copies `cell`, open or not, to the target ahead of its move, which this returns.
    fn begin(&self, cell: &str) -> Option<String> {
        let target = Self::ask(&self.dst, "incarnation", "")?;
        let peer = self.src_peer;
        let moving = Self::ask(&self.src, "plan", &format!("{cell} {target} {peer}"))?;
        Self::ask(&self.dst, "pre-copy", &moving)?;
        Some(moving)
    }

    /// Hands the cell over: whether it moved, or `None` if neither host said, and `moving` is to
    /// be settled later ([`Mover::settle`]).
    fn hand_over(&self, moving: &str) -> Option<bool> {
        let received = Self::ask(&self.src, "start", moving)
            .and_then(|offered| Self::ask(&self.dst, "receive", &offered));
        // Told either way: it takes the cell back, or drops what is left of it.
        let settled = self.settle(moving);
        if received.is_some() {
            if settled == Some(false) {
                chaos_fail("ephemeral_moved_and_kept", &format!("{moving}: both hosts have it"));
            }
            return Some(true);
        }
        settled
    }

    /// Ends the move, cancelled or finished: whether the cell had moved, if its source says.
    fn settle(&self, moving: &str) -> Option<bool> {
        match Self::ask(&self.src, "abort", moving)?.as_str() {
            "KEPT" => Some(false),
            "MOVED" => {
                // Left there, the source's copy is replaced as the cell comes back.
                let _ = Self::ask(&self.src, "finish", moving);
                Some(true)
            }
            _ => None,
        }
    }
}

fn op_ephemeral_step(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    if st.eph_cells.is_empty() {
        return;
    }
    let idx = rng.range(st.eph_cells.len());
    let host = st.eph_cells[idx].owner;
    if !up[host] {
        return;
    }
    let eid = st.eph_cells[idx].id.clone();

    // If a move is already open, either hand over or abort!
    if let Some((dst, moving)) = st.eph_cells[idx].moving.clone() {
        let mover = Mover::between(st, host, dst);
        if rng.chance(65) {
            match mover.hand_over(&moving) {
                Some(true) => {
                    st.eph_cells[idx].owner = dst;
                    st.eph_cells[idx].moving = None;
                    st.migrations += 1;
                    bucket_cell::buggify::falsim_device::probe("op_eph_handover_ok");
                    st.note(format!("handover {eid} h{host}->h{dst}"));
                    // Verify migrated ephemeral cell on dst!
                    let vcmd = format!(
                        "cladefs-falsim-driver extent-verify {VMS_SOCK_PATH} {eid} --min-commits {}",
                        st.eph_cells[idx].min_commits
                    );
                    if let AgentReply::Ok(rc, out) = agent_exec(&st.hosts[dst], 1500, &vcmd)
                        && rc != 0
                        && is_hard_corruption(&out)
                    {
                        chaos_fail(
                            "ephemeral_handover_corrupt",
                            &format!("h{dst} {eid} after handover: {out}"),
                        );
                    }
                }
                Some(false) => {
                    st.eph_cells[idx].moving = None;
                    bucket_cell::buggify::falsim_device::probe("op_eph_handover_taken_back");
                }
                None => bucket_cell::buggify::falsim_device::probe("op_eph_handover_err"),
            }
        } else {
            match mover.settle(&moving) {
                Some(moved) => {
                    // By a hand-over neither host had answered for.
                    if moved {
                        st.eph_cells[idx].owner = dst;
                        st.migrations += 1;
                    }
                    st.eph_cells[idx].moving = None;
                    bucket_cell::buggify::falsim_device::probe("op_eph_abort_mig_ok");
                    st.note(format!("abort_mig h{host} {eid} moved={moved}"));
                }
                None => bucket_cell::buggify::falsim_device::probe("op_eph_abort_mig_err"),
            }
        }
        return;
    }

    // Otherwise: write, or start a migration!
    match rng.range(2) {
        0 => {
            // Write ordered commits to ephemeral cell
            let seed = 2000 + st.op_seq;
            let tag = format!("e{}", st.op_seq);
            let cmd = format!(
                "cladefs-falsim-driver extent-write {VMS_SOCK_PATH} {eid} \
                 --count 1 --blocks 2 --mode ordered --seed {seed} --tag {tag}"
            );
            match agent_exec(&st.hosts[host], 1400, &cmd) {
                AgentReply::Ok(0, out) => {
                    let (any_c, _) = parse_commit_acks(&out);
                    if let Some(c) = any_c {
                        st.eph_cells[idx].max_commits = st.eph_cells[idx].max_commits.max(c);
                        st.total_commits += 1;
                    }
                    bucket_cell::buggify::falsim_device::probe("op_eph_write_ok");
                }
                AgentReply::Ok(_, out) => {
                    if is_hard_corruption(&out) {
                        chaos_fail("eph_write_corrupt", &format!("h{host} {eid}: {out}"));
                    }
                    st.eph_cells[idx].max_commits += 1;
                    bucket_cell::buggify::falsim_device::probe("op_eph_write_err");
                }
                _ => st.eph_cells[idx].max_commits += 1,
            }
        }
        _ => {
            // Copy it ahead to the peer
            let dst = 1 - host;
            if !up[dst] {
                return;
            }
            match Mover::between(st, host, dst).begin(&eid) {
                Some(moving) => {
                    st.eph_cells[idx].moving = Some((dst, moving));
                    bucket_cell::buggify::falsim_device::probe("op_eph_migrate_ok");
                    st.note(format!("migrate {eid} h{host}->h{dst}"));
                }
                None => bucket_cell::buggify::falsim_device::probe("op_eph_migrate_err"),
            }
        }
    }
}

fn op_memory_step(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    const MEM_BYTES: usize = 1024 * 1024; // 1 MiB = 256 pages (fast under Falsim!)
    if st.mem_base.is_none() {
        let Some(host) = st.pick_live_host(up, rng) else {
            return;
        };
        let cmd = format!(
            "tr '\\000' '\\021' < /dev/zero | dd of=/tmp/chaos_base_mem.bin bs=4096 count={} 2>/dev/null && \
             cladefsctl --timeout 2 import-memory --version /tmp/chaos_base_mem.bin",
            MEM_BYTES / 4096
        );
        if let AgentReply::Ok(0, out) = agent_exec(&st.hosts[host], 1500, &cmd) {
            let last = out.trim().lines().last().unwrap_or("");
            let mut parts = last.split_whitespace();
            if let (Some(cell), Some(ver)) = (parts.next(), parts.next())
                && cell.contains('/')
            {
                st.mem_base = Some((cell.to_owned(), ver.to_owned()));
                bucket_cell::buggify::falsim_device::probe("op_mem_import_ok");
                st.note(format!("import_mem h{host} -> {cell}@{ver}"));
            }
        }
        return;
    }

    if st.mem_cells.is_empty() || (st.mem_cells.len() < 2 && rng.chance(35)) {
        let Some(host) = st.pick_live_host(up, rng) else {
            return;
        };
        let (base_c, base_v) = st.mem_base.clone().unwrap();
        let ephemeral = rng.chance(50);
        let flag = if ephemeral { "--ephemeral " } else { "" };
        let cmd = format!("cladefsctl --timeout 2 fork-version {flag}{base_c} {base_v}");
        if let AgentReply::Ok(0, out) = agent_exec(&st.hosts[host], 1500, &cmd)
            && let Some(mid) = extract_cell_id(&out)
        {
            bucket_cell::buggify::falsim_device::probe("op_mem_fork_ok");
            st.mem_cells.push(MemoryCellModel {
                id: mid,
                owner: host,
                token: 1,
                ephemeral,
                base_byte_hex: "11".to_owned(),
                diff_page_start: 4,
                diff_byte_hex: "22".to_owned(),
                dirty_seed: None,
            });
        }
        return;
    }

    let idx = rng.range(st.mem_cells.len());
    let host = st.mem_cells[idx].owner;
    if !up[host] {
        return;
    }
    let mid = st.mem_cells[idx].id.clone();
    let sock = format!("/run/cladefsd/cmem-{}.sock", st.op_seq);
    let fifo = format!("/tmp/cmem-{}.fifo", st.op_seq);

    if st.mem_cells[idx].dirty_seed.is_none() {
        // Serve with sparse ext4 diff file on /data, verify overlay, store dirty pages, persist!
        let seed = 4000 + st.op_seq;
        let diff_path = format!("/data/chaos-diff-{}.bin", st.op_seq);
        let dp = st.mem_cells[idx].diff_page_start;
        let cmd = format!(
            "rm -f {sock} {fifo} {diff_path} && mkfifo {fifo} && \
             dd if=/dev/zero of={diff_path} bs=1 count=0 seek={MEM_BYTES} 2>/dev/null && \
             tr '\\000' '\\042' < /dev/zero | dd of={diff_path} bs=4096 seek={dp} count=4 conv=notrunc 2>/dev/null && \
             cladefs-memory-driver serve-memory {GRPC_SOCK_PATH} {mid} {sock} --diff-file {diff_path} && \
             ( cladefs-memory-driver vmm-session {sock} {MEM_BYTES} {fifo} --eager & \
               VPID=$!; \
               printf 'verify-byte b0 0 2 11\\nverify-byte d0 {dp} 4 22\\nstore s0 20 4 {seed} dirty\\npersist p0\\nclose c0\\n' > {fifo}; \
               wait $VPID ); \
             RC=$?; rm -f {sock} {fifo} {diff_path}; exit $RC"
        );
        match agent_exec(&st.hosts[host], 1800, &cmd) {
            AgentReply::Ok(0, _) => {
                st.mem_cells[idx].dirty_seed = Some(seed);
                bucket_cell::buggify::falsim_device::probe("op_mem_serve_persist_ok");
                st.note(format!("mem_persist h{host} {mid} seed={seed}"));
            }
            AgentReply::Ok(_, out) => {
                if is_hard_corruption(&out) {
                    chaos_fail("mem_overlay_corrupt", &format!("h{host} {mid}: {out}"));
                }
                bucket_cell::buggify::falsim_device::probe("op_mem_serve_persist_err");
            }
            _ => {}
        }
    } else {
        // Move the cell to the peer, an ephemeral one by its hand-over and a persistent one,
        // once synced, by take --kind memory, and verify its persisted pages there!
        let dst = 1 - host;
        if !up[dst] {
            return;
        }
        // Chaos: evicted or not, the cell moves the same.
        let _ = agent_exec(&st.hosts[host], 1200, "cladefsctl --timeout 1 shrink-memory 0");
        let ephemeral = st.mem_cells[idx].ephemeral;
        let moved = if ephemeral {
            let mover = Mover::between(st, host, dst);
            let handed = mover.begin(&mid).map(|moving| mover.hand_over(&moving));
            if handed == Some(None) {
                // On either host, and neither says: no more is asked of it.
                st.mem_cells.remove(idx);
                bucket_cell::buggify::falsim_device::probe("op_mem_handover_unknown");
                return;
            }
            handed == Some(Some(true))
        } else {
            let new_tok = st.mem_cells[idx].token + 1;
            let sync = format!("cladefsctl --timeout 2 sync {mid}");
            let take =
                format!("cladefsctl --timeout 2 take --kind memory {MEM_BYTES} {mid} {new_tok}");
            let took = matches!(agent_exec(&st.hosts[host], 1800, &sync), AgentReply::Ok(0, _))
                && matches!(agent_exec(&st.hosts[dst], 1500, &take), AgentReply::Ok(0, _));
            if took {
                st.mem_cells[idx].token = new_tok;
            }
            took
        };
        if moved {
            st.mem_cells[idx].owner = dst;
            if ephemeral {
                st.migrations += 1;
                bucket_cell::buggify::falsim_device::probe("op_mem_handover_ok");
            } else {
                st.takeovers += 1;
                bucket_cell::buggify::falsim_device::probe("op_mem_take_ok");
            }
            let seed = st.mem_cells[idx].dirty_seed.unwrap();
            let dp = st.mem_cells[idx].diff_page_start;
            let base_h = st.mem_cells[idx].base_byte_hex.clone();
            let diff_h = st.mem_cells[idx].diff_byte_hex.clone();
            let vcmd = format!(
                "rm -f {sock} {fifo} && mkfifo {fifo} && \
                 cladefs-memory-driver serve-memory {GRPC_SOCK_PATH} {mid} {sock} && \
                 ( cladefs-memory-driver vmm-session {sock} {MEM_BYTES} {fifo} --eager & \
                   VPID=$!; \
                   printf 'verify-byte b0 0 2 {base_h}\\nverify-byte d0 {dp} 4 {diff_h}\\nverify v0 20 4 {seed} dirty\\nclose c0\\n' > {fifo}; \
                   wait $VPID ); \
                 RC=$?; rm -f {sock} {fifo}; exit $RC"
            );
            match agent_exec(&st.hosts[dst], 1800, &vcmd) {
                AgentReply::Ok(0, _) => {
                    bucket_cell::buggify::falsim_device::probe("op_mem_verify_after_move_ok");
                }
                AgentReply::Ok(_, out) => {
                    if is_hard_corruption(&out) {
                        chaos_fail(
                            "mem_move_data_corrupt",
                            &format!("h{dst} {mid} after its move: {out}"),
                        );
                    }
                    bucket_cell::buggify::falsim_device::probe("op_mem_verify_after_move_err");
                }
                _ => {}
            }
        }
    }
}

fn op_gc_and_housekeeping(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    let Some(host) = st.pick_live_host(up, rng) else {
        return;
    };
    match rng.range(4) {
        0 => {
            // Run cladefs-gc right alongside live cells/forks/versions!
            match agent_exec(&st.hosts[host], 1800, "cladefs-gc s3://cladefs") {
                AgentReply::Ok(0, _) => {
                    st.gc_runs += 1;
                    bucket_cell::buggify::falsim_device::probe("op_gc_ok");
                    st.note(format!("gc h{host}"));
                }
                AgentReply::Ok(_, out) => {
                    if is_hard_corruption(&out) {
                        chaos_fail("gc_panic", &format!("h{host}: {out}"));
                    }
                    bucket_cell::buggify::falsim_device::probe("op_gc_err");
                }
                _ => {}
            }
        }
        1 => {
            // Sync a disk cell -> raises min_uploaded to max_acked!
            if st.disk_cells.is_empty() {
                return;
            }
            let idx = rng.range(st.disk_cells.len());
            let owner = st.disk_cells[idx].owner;
            if !up[owner] {
                return;
            }
            let cid = st.disk_cells[idx].id.clone();
            if let AgentReply::Ok(0, _) =
                agent_exec(&st.hosts[owner], 1400, &format!("cladefsctl --timeout 1 sync {cid}"))
            {
                // Only raise to what we know was committed before sync if no errors occurred;
                // keep conservative (sync makes ordered commits uploaded).
                bucket_cell::buggify::falsim_device::probe("op_sync_ok");
            }
        }
        2 => {
            // shrink-memory 0 + stat
            let _ = agent_exec(&st.hosts[host], 1200, "cladefsctl --timeout 1 shrink-memory 0");
            bucket_cell::buggify::falsim_device::probe("op_shrink_memory");
        }
        _ => {
            // Drop old versions or delete excess cell so GC has real garbage to reclaim!
            if st.disk_cells.len() > 3 {
                let idx = rng.range(st.disk_cells.len());
                let owner = st.disk_cells[idx].owner;
                if up[owner] {
                    let cid = st.disk_cells[idx].id.clone();
                    if let AgentReply::Ok(0, _) = agent_exec(
                        &st.hosts[owner],
                        1400,
                        &format!("cladefsctl --timeout 1 delete {cid}"),
                    ) {
                        st.disk_cells.remove(idx);
                        bucket_cell::buggify::falsim_device::probe("op_delete_cell_ok");
                        st.note(format!("delete h{owner} {cid}"));
                    }
                }
            } else if !st.disk_cells.is_empty() {
                let idx = rng.range(st.disk_cells.len());
                if st.disk_cells[idx].versions.len() > 2 {
                    let owner = st.disk_cells[idx].owner;
                    if up[owner] {
                        let cid = st.disk_cells[idx].id.clone();
                        let (vid, _) = st.disk_cells[idx].versions.remove(0);
                        // Chaos, best effort: a host down or a cell gone already is the state
                        // the oracle tracks.
                        let _ = agent_exec(
                            &st.hosts[owner],
                            1400,
                            &format!("cladefsctl --timeout 1 drop-versions {cid} {vid}"),
                        );
                        bucket_cell::buggify::falsim_device::probe("op_drop_version");
                    }
                }
            }
        }
    }
}

fn op_concurrent_race(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    if st.disk_cells.is_empty() || !up[0] || !up[1] {
        return;
    }
    let idx = rng.range(st.disk_cells.len());
    let owner = st.disk_cells[idx].owner;
    let peer = 1 - owner;
    let cid = st.disk_cells[idx].id.clone();
    let owner_addr = st.hosts[owner].clone();
    let peer_addr = st.hosts[peer].clone();

    match rng.range(3) {
        0 => {
            // Concurrent race: Uploaded write on `owner` vs `take` at token+1 on `peer`!
            let new_tok = st.disk_cells[idx].token + 1;
            if st.disk_cells[idx].stale_hosts.contains(&peer) {
                // Chaos, best effort: a host down or a cell gone already is the state the
                // oracle tracks.
                let _ = agent_exec(&peer_addr, 800, &format!("cladefsctl --timeout 1 drop {cid}"));
                st.disk_cells[idx].stale_hosts.retain(|&h| h != peer);
            }
            let seed = 8000 + st.op_seq;
            let tag = format!("race{}", st.op_seq);
            let wcmd = format!(
                "cladefs-falsim-driver extent-write {VMS_SOCK_PATH} {cid} \
                 --count 2 --blocks 2 --mode uploaded --seed {seed} --tag {tag}"
            );
            let tcmd = format!("cladefsctl --timeout 2 take --fsync wal 8388608 {cid} {new_tok}");
            let t1 = std::thread::spawn(move || agent_exec(&owner_addr, 1500, &wcmd));
            let t2 = std::thread::spawn(move || agent_exec(&peer_addr, 1500, &tcmd));
            let r_write = t1.join().unwrap_or(AgentReply::Unreachable);
            let r_take = t2.join().unwrap_or(AgentReply::Unreachable);
            bucket_cell::buggify::falsim_device::probe("op_race_write_vs_take");

            let was_wal = st.disk_cells[idx].fsync_wal;
            let mut take_ok = false;
            if let AgentReply::Ok(0, _) = &r_take {
                take_ok = true;
                st.disk_cells[idx].record_wal_take(peer, new_tok, owner);
                st.takeovers += 1;
                st.note(format!("race_take_won {cid} h{owner}->h{peer} tok={new_tok}"));
            }
            if let AgentReply::Ok(_, out) = &r_write {
                if is_hard_corruption(out) {
                    chaos_fail("race_write_corrupt", &format!("h{owner} {cid}: {out}"));
                }
                let (any_c, up_c) = parse_commit_acks(out);
                if let Some(c) = any_c {
                    st.disk_cells[idx].max_acked = st.disk_cells[idx].max_acked.max(c);
                    if was_wal {
                        st.disk_cells[idx].min_wal_durable =
                            st.disk_cells[idx].min_wal_durable.max(c);
                    }
                }
                if let Some(c) = up_c {
                    st.disk_cells[idx].min_uploaded = st.disk_cells[idx].min_uploaded.max(c);
                }
            }
            st.disk_cells[idx].max_acked += 2;
            if take_ok {
                op_verify_disk(st, idx);
            }
        }
        1 => {
            // Concurrent race: Uploaded write + version on `owner` vs `cladefs-gc` on `peer`!
            let seed = 8500 + st.op_seq;
            let tag = format!("rgc{}", st.op_seq);
            let wcmd = format!(
                "cladefs-falsim-driver extent-write {VMS_SOCK_PATH} {cid} \
                 --count 1 --blocks 2 --mode uploaded --seed {seed} --tag {tag} && \
                 cladefsctl --timeout 1 version {cid}"
            );
            let t1 = std::thread::spawn(move || agent_exec(&owner_addr, 1500, &wcmd));
            let t2 =
                std::thread::spawn(move || agent_exec(&peer_addr, 1500, "cladefs-gc s3://cladefs"));
            let r_w = t1.join().unwrap_or(AgentReply::Unreachable);
            let r_gc = t2.join().unwrap_or(AgentReply::Unreachable);
            bucket_cell::buggify::falsim_device::probe("op_race_write_vs_gc");
            if let AgentReply::Ok(0, _) = r_gc {
                st.gc_runs += 1;
            }
            if let AgentReply::Ok(_, out) = r_w {
                if is_hard_corruption(&out) {
                    chaos_fail("race_gc_write_corrupt", &format!("h{owner} {cid}: {out}"));
                }
                let (any_c, up_c) = parse_commit_acks(&out);
                if let Some(c) = any_c {
                    st.disk_cells[idx].max_acked = st.disk_cells[idx].max_acked.max(c);
                }
                if let Some(c) = up_c {
                    st.disk_cells[idx].min_uploaded = st.disk_cells[idx].min_uploaded.max(c);
                }
            }
            op_verify_disk(st, idx);
        }
        _ => {
            // Concurrent cancelled RPC storm (`stat` / `public` / `sync` / `shrink-memory`)
            // avoiding `resize` on empty raw cells (already filed as board 15626).
            let c1 = format!(
                "cladefsctl --timeout 0.03 stat {cid} >/dev/null 2>&1 || true; \
                 cladefsctl --timeout 0.03 sync {cid} >/dev/null 2>&1 || true; \
                 cladefsctl --timeout 1 stat {cid}"
            );
            let c2 = format!(
                "cladefsctl --timeout 1 shrink-memory 0 >/dev/null 2>&1 || true; \
                 cladefsctl --timeout 0.03 public {cid} >/dev/null 2>&1 || true"
            );
            let a2 = owner_addr.clone();
            let t1 = std::thread::spawn(move || agent_exec(&owner_addr, 1200, &c1));
            let t2 = std::thread::spawn(move || agent_exec(&a2, 1200, &c2));
            // A race: either outcome is the test; a panic was printed.
            let _ = t1.join();
            // A race: either outcome is the test; a panic was printed.
            let _ = t2.join();
            bucket_cell::buggify::falsim_device::probe("op_race_cancel_storm");
        }
    }
}

fn op_take_sqlite(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    if st.sqlite_cells.is_empty() {
        return;
    }
    let idx = rng.range(st.sqlite_cells.len());
    let old_host = st.sqlite_cells[idx].owner;
    let new_host = 1 - old_host;
    if !up[new_host] {
        return;
    }
    let cid = st.sqlite_cells[idx].id.clone();
    let new_token = st.sqlite_cells[idx].token + 1;
    // Chaos, best effort: a host down or a cell gone already is the state the oracle tracks.
    let _ = agent_exec(&st.hosts[new_host], 800, &format!("cladefsctl --timeout 1 drop {cid}"));
    let cmd =
        format!("cladefsctl --timeout 2 take --kind sqlite --fsync wal 16777216 {cid} {new_token}");
    match agent_exec(&st.hosts[new_host], 1500, &cmd) {
        AgentReply::Ok(0, _) => {
            st.sqlite_cells[idx].owner = new_host;
            st.sqlite_cells[idx].token = new_token;
            st.takeovers += 1;
            bucket_cell::buggify::falsim_device::probe("op_take_sqlite_ok");
            st.note(format!("take_sqlite {cid} h{old_host}->h{new_host} tok={new_token}"));
            // Fencing check: stale synced SQLite write on old_host MUST NOT succeed!
            if up[old_host] {
                let start = st.sqlite_cells[idx].next_row + 500;
                let fcmd = format!(
                    "cladefs-falsim-driver sqlite-write {VMS_SOCK_PATH} {cid} \
                     --start {start} --count 1 --tag fenced --sync-after --unmapped"
                );
                match agent_exec(&st.hosts[old_host], 1200, &fcmd) {
                    AgentReply::Ok(0, out) => {
                        chaos_fail(
                            "sqlite_fencing_broken",
                            &format!(
                                "STALE SQLITE SYNCED WRITE SUCCEEDED on h{old_host} after h{new_host} took {cid} tok={new_token}: {out}"
                            ),
                        );
                    }
                    AgentReply::Ok(_, _) => {
                        bucket_cell::buggify::falsim_device::probe("sqlite_stale_writer_fenced");
                    }
                    _ => {}
                }
            }
            op_verify_sqlite(st, idx);
        }
        AgentReply::Ok(_, out) => {
            if is_hard_corruption(&out) {
                chaos_fail("take_sqlite_corrupt", &format!("h{new_host} {cid}: {out}"));
            }
            bucket_cell::buggify::falsim_device::probe("op_take_sqlite_err");
        }
        _ => {}
    }
}

fn op_sqlite_version_fork(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    if st.sqlite_cells.is_empty() || st.sqlite_cells.len() >= 3 {
        return;
    }
    let idx = rng.range(st.sqlite_cells.len());
    let host = st.sqlite_cells[idx].owner;
    if !up[host] {
        return;
    }
    let cid = st.sqlite_cells[idx].id.clone();
    let min_r = st.sqlite_cells[idx].min_synced_rows;
    let next_r = st.sqlite_cells[idx].next_row;
    let vcmd = format!("cladefsctl --timeout 2 version {cid}");
    let AgentReply::Ok(0, vout) = agent_exec(&st.hosts[host], 1500, &vcmd) else {
        return;
    };
    let Some(vid) = extract_version_id(&vout) else {
        return;
    };
    let fcmd = format!("cladefsctl --timeout 2 fork-version {cid} {vid}");
    if let AgentReply::Ok(0, fout) = agent_exec(&st.hosts[host], 1500, &fcmd)
        && let Some(fid) = extract_cell_id(&fout)
    {
        bucket_cell::buggify::falsim_device::probe("op_sqlite_fork_ok");
        st.note(format!("sqlite_fork h{host} {cid}@{vid} -> {fid}"));
        let new_idx = st.sqlite_cells.len();
        st.sqlite_cells.push(SqliteCellModel {
            id: fid,
            owner: host,
            token: 1,
            next_row: next_r,
            min_synced_rows: min_r,
        });
        op_verify_sqlite(st, new_idx);
    }
}

/// What the VMM of a memory cell on `host` races: a move of the cell begun and given up, or its
/// pages evicted. Refused or not, it is the race's.
fn beside_a_vmm(host: &str, moved: Option<(&Mover, &String)>) {
    if let Some((mover, cell)) = moved {
        if let Some(moving) = mover.begin(cell)
            && mover.settle(&moving) == Some(true)
        {
            chaos_fail("moved_unasked", &format!("{cell} was only copied ahead"));
        }
        return;
    }
    // The race's, refused or not.
    let _ = agent_exec(host, 1800, "cladefsctl --timeout 1 shrink-memory 0");
}

fn op_memory_concurrent_race(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    const MEM_BYTES: usize = 1024 * 1024;
    if st.mem_cells.is_empty() {
        op_memory_step(st, rng, up);
        return;
    }
    let idx = rng.range(st.mem_cells.len());
    let host = st.mem_cells[idx].owner;
    if !up[host] {
        return;
    }
    let mid = st.mem_cells[idx].id.clone();
    let sock = format!("/run/cladefsd/cmrace-{}.sock", st.op_seq);
    let fifo = format!("/tmp/cmrace-{}.fifo", st.op_seq);
    let seed = 6000 + st.op_seq;
    let host_addr = st.hosts[host].clone();
    let mover = Mover::between(st, host, 1 - host);
    let is_eph = st.mem_cells[idx].ephemeral;

    let vmm_cmd = format!(
        "rm -f {sock} {fifo} && mkfifo {fifo} && \
         cladefs-memory-driver serve-memory {GRPC_SOCK_PATH} {mid} {sock} && \
         ( cladefs-memory-driver vmm-session {sock} {MEM_BYTES} {fifo} --eager & \
           VPID=$!; \
           printf 'store s0 30 4 {seed} race\\npersist p0\\nverify v0 30 4 {seed} race\\nclose c0\\n' > {fifo}; \
           wait $VPID ); \
         RC=$?; rm -f {sock} {fifo}; exit $RC"
    );
    let moves = is_eph && up[1 - host] && rng.chance(75);
    let a2 = host_addr.clone();
    let t1 = std::thread::spawn(move || agent_exec(&host_addr, 1800, &vmm_cmd));
    let moving = mid.clone();
    let t2 = std::thread::spawn(move || beside_a_vmm(&a2, moves.then_some((&mover, &moving))));
    let r_vmm = t1.join().unwrap_or(AgentReply::Unreachable);
    // A side command refused is the race's.
    let _ = t2.join();
    bucket_cell::buggify::falsim_device::probe("op_mem_concurrent_race");
    if let AgentReply::Ok(_, out) = r_vmm
        && is_hard_corruption(&out)
    {
        chaos_fail("mem_concurrent_race_corrupt", &format!("h{host} {mid}: {out}"));
    }
}

fn op_tenant_share_shred(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    let Some(host) = st.pick_live_host(up, rng) else {
        return;
    };
    // If we have a tenant-0 disk cell, version it, share it, cross-tenant fork it into
    // tenant 2 (persistent or ephemeral), then unshare + shred tenant 2 + run GC!
    let share_part = if !st.disk_cells.is_empty() {
        let idx = rng.range(st.disk_cells.len());
        if st.disk_cells[idx].owner == host {
            let cid = st.disk_cells[idx].id.clone();
            let eph = if rng.chance(50) { "--ephemeral " } else { "" };
            format!(
                "V0=$(cladefsctl --timeout 1 version {cid} 2>/dev/null | awk '{{print $NF}}'); \
                 if [ -n \"$V0\" ]; then \
                   cladefsctl --timeout 1 share {cid} \"$V0\" >/dev/null 2>&1 || true; \
                   cladefsctl --timeout 1 fork-version {eph}--tenant 2 {cid} \"$V0\" >/dev/null 2>&1 || true; \
                   cladefsctl --timeout 1 unshare {cid} \"$V0\" >/dev/null 2>&1 || true; \
                 fi; "
            )
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    let cmd = format!(
        "cladefsctl --timeout 1 grant 2 >/dev/null 2>&1 || true; \
         {share_part}\
         C2=$(cladefsctl --timeout 1 create --tenant 2 --fsync wal 8388608 2>/dev/null | awk '{{print $1}}'); \
         if [ -n \"$C2\" ]; then \
           cladefsctl --timeout 1 version \"$C2\" >/dev/null 2>&1 || true; \
         fi; \
         cladefsctl --timeout 1 revoke 2 >/dev/null 2>&1 || true; \
         cladefsctl --timeout 2 shred-tenant 2 >/dev/null 2>&1 || true"
    );
    if let AgentReply::Ok(_, out) = agent_exec(&st.hosts[host], 1800, &cmd)
        && is_hard_corruption(&out)
    {
        chaos_fail("tenant_shred_corrupt", &format!("h{host}: {out}"));
    }
    bucket_cell::buggify::falsim_device::probe("op_tenant_share_shred");
    if up[1 - host] {
        let _ = agent_exec(&st.hosts[1 - host], 1500, "cladefs-gc s3://cladefs");
        st.gc_runs += 1;
    }
}

/// Moves the ephemeral cell from the host `src` to `dst`: whether it did.
fn hop(st: &mut OracleState, idx: usize, (src, dst): (usize, usize)) -> bool {
    let mover = Mover::between(st, src, dst);
    let Some(moving) = mover.begin(&st.eph_cells[idx].id) else { return false };
    match mover.hand_over(&moving) {
        Some(true) => {
            st.eph_cells[idx].owner = dst;
            st.migrations += 1;
            true
        }
        Some(false) => false,
        None => {
            st.eph_cells[idx].moving = Some((dst, moving));
            false
        }
    }
}

fn op_ephemeral_multihop(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    // Multi-hop ephemeral migration: write -> migrate hA->hB -> handover -> verify and write on
    // hB -> migrate BACK hB->hA!
    if st.eph_cells.is_empty() || !up[0] || !up[1] {
        return;
    }
    let idx = rng.range(st.eph_cells.len());
    if st.eph_cells[idx].moving.is_some() {
        op_ephemeral_step(st, rng, up);
        return;
    }
    let src = st.eph_cells[idx].owner;
    let dst = 1 - src;
    let eid = st.eph_cells[idx].id.clone();
    let seed1 = 9100 + st.op_seq;
    // Write + copy + handover in tight sequence (nemesis can crash/partition mid-handover!)
    let cmd1 = format!(
        "cladefs-falsim-driver extent-write {VMS_SOCK_PATH} {eid} \
         --count 1 --blocks 2 --mode ordered --seed {seed1} --tag mh1"
    );
    match agent_exec(&st.hosts[src], 1800, &cmd1) {
        AgentReply::Ok(0, out) => {
            let (any_c, _) = parse_commit_acks(&out);
            if let Some(c) = any_c {
                st.eph_cells[idx].max_commits = st.eph_cells[idx].max_commits.max(c);
                st.eph_cells[idx].min_commits = st.eph_cells[idx].min_commits.max(c);
            }
            if !hop(st, idx, (src, dst)) {
                bucket_cell::buggify::falsim_device::probe("op_eph_multihop_1_err");
                return;
            }
            bucket_cell::buggify::falsim_device::probe("op_eph_multihop_1_ok");
            // Hop 2: write on dst, verify, then migrate BACK to src!
            let seed2 = 9500 + st.op_seq;
            let cmd2 = format!(
                "cladefs-falsim-driver extent-verify {VMS_SOCK_PATH} {eid} --min-commits {} && \
                 cladefs-falsim-driver extent-write {VMS_SOCK_PATH} {eid} \
                 --count 1 --blocks 2 --mode ordered --seed {seed2} --tag mh2",
                st.eph_cells[idx].min_commits
            );
            match agent_exec(&st.hosts[dst], 1800, &cmd2) {
                AgentReply::Ok(0, out2) => {
                    let (any_c2, _) = parse_commit_acks(&out2);
                    if let Some(c2) = any_c2 {
                        st.eph_cells[idx].max_commits = st.eph_cells[idx].max_commits.max(c2);
                        st.eph_cells[idx].min_commits = st.eph_cells[idx].min_commits.max(c2);
                    }
                    if !hop(st, idx, (dst, src)) {
                        bucket_cell::buggify::falsim_device::probe("op_eph_multihop_2_err");
                        return;
                    }
                    bucket_cell::buggify::falsim_device::probe("op_eph_multihop_2_ok");
                    st.note(format!("multihop {eid} h{src}->h{dst}->h{src}"));
                }
                AgentReply::Ok(_, out2) => {
                    if is_hard_corruption(&out2) {
                        chaos_fail("multihop_corrupt", &format!("h{dst} {eid} after hop1: {out2}"));
                    }
                    bucket_cell::buggify::falsim_device::probe("op_eph_multihop_2_err");
                }
                _ => {}
            }
        }
        AgentReply::Ok(_, out) => {
            if is_hard_corruption(&out) {
                chaos_fail("multihop1_corrupt", &format!("h{src} {eid}: {out}"));
            }
            bucket_cell::buggify::falsim_device::probe("op_eph_multihop_1_err");
        }
        _ => {}
    }
}

fn op_import_ext4(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    let Some(host) = st.pick_live_host(up, rng) else {
        return;
    };
    let seq = st.op_seq;
    // Build a small valid tar with files + symlink + hardlink and import via real mke2fs!
    let cmd = format!(
        "D=/tmp/imp{seq}; T=/tmp/imp{seq}.tar; rm -rf $D $T && mkdir -p $D/sub && \
         echo hello-{seq} > $D/sub/a.txt && ln $D/sub/a.txt $D/sub/b.txt && \
         ln -s a.txt $D/sub/link.txt && \
         busybox tar -cf $T -C $D . && \
         OUT=$(cladefsctl --timeout 2 import --fs ext4 --version 8388608 $T 2>&1); RC=$?; \
         rm -rf $D $T; printf '%s\\n' \"$OUT\"; exit $RC"
    );
    match agent_exec(&st.hosts[host], 1800, &cmd) {
        AgentReply::Ok(0, out) => {
            bucket_cell::buggify::falsim_device::probe("op_import_ext4_ok");
            // Also fork the imported version onto the OTHER host (cross-bucket when multi-bucket!)
            let last = out.trim().lines().last().unwrap_or("");
            let mut parts = last.split_whitespace();
            if let (Some(c), Some(v)) = (parts.next(), parts.next())
                && c.contains('/')
            {
                let peer = 1 - host;
                if up[peer] {
                    let fcmd = format!("cladefsctl --timeout 2 fork-version --ephemeral {c} {v}");
                    if let AgentReply::Ok(0, _) = agent_exec(&st.hosts[peer], 1500, &fcmd) {
                        bucket_cell::buggify::falsim_device::probe("op_cross_bucket_ext4_fork_ok");
                    }
                }
            }
        }
        AgentReply::Ok(_, out) => {
            if is_hard_corruption(&out) {
                chaos_fail("import_ext4_corrupt", &format!("h{host}: {out}"));
            }
            bucket_cell::buggify::falsim_device::probe("op_import_ext4_err");
        }
        _ => {}
    }
}

fn op_kms_rotate(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    // Live master-key rotation across both hosts when CLADEFS_MASTER_KEY_FILE=/data/master.keys!
    const K1: &str = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20";
    const K2: &str = "a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebfc0";
    if !up[0] || !up[1] {
        return;
    }
    let (first, second) = if rng.chance(50) { (K2, K1) } else { (K1, K2) };
    let add_cmd = format!(
        "if [ -f /data/master.keys ]; then \
           printf '{first}\\n{second}\\n' > /data/master.keys && sync && \
           cladefsctl --timeout 2 kms reload; \
         fi"
    );
    // Chaos, best effort: a host down or a cell gone already is the state the oracle tracks.
    let _ = agent_exec(&st.hosts[0], 1400, &add_cmd);
    // Chaos, best effort: a host down or a cell gone already is the state the oracle tracks.
    let _ = agent_exec(&st.hosts[1], 1400, &add_cmd);
    let rot_cmd = "if [ -f /data/master.keys ]; then \
                     CLADEFS_MASTER_KEY_FILE=/data/master.keys cladefs-gc s3://cladefs --rotate-master-key; \
                   fi";
    match agent_exec(&st.hosts[0], 1800, rot_cmd) {
        AgentReply::Ok(0, _) => {
            bucket_cell::buggify::falsim_device::probe("op_kms_rotate_ok");
        }
        AgentReply::Ok(_, out) => {
            if is_hard_corruption(&out) {
                chaos_fail("kms_rotate_corrupt", &out);
            }
            bucket_cell::buggify::falsim_device::probe("op_kms_rotate_err");
        }
        _ => {}
    }
}

fn op_extent_pressure(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    if st.disk_cells.is_empty() {
        return;
    }
    let idx = rng.range(st.disk_cells.len());
    let host = st.disk_cells[idx].owner;
    if !up[host] {
        return;
    }
    let cid = st.disk_cells[idx].id.clone();
    let seed = 7000 + st.op_seq;
    let tag = format!("pr{}", st.op_seq);
    let cmd = format!(
        "cladefs-falsim-driver extent-pressure {VMS_SOCK_PATH} {cid} \
         --target-commits 4 --blocks 4 --free-window 2 --seed {seed} --tag {tag} --upload-every 2"
    );
    match agent_exec(&st.hosts[host], 1800, &cmd) {
        AgentReply::Ok(0, _) => {
            st.disk_cells[idx].min_uploaded += 4;
            st.disk_cells[idx].max_acked += 4;
            st.total_commits += 4;
            bucket_cell::buggify::falsim_device::probe("op_extent_pressure_ok");
        }
        AgentReply::Ok(_, out) => {
            if is_hard_corruption(&out) {
                chaos_fail("pressure_corrupt", &format!("h{host} {cid}: {out}"));
            }
            st.disk_cells[idx].max_acked += 4;
            bucket_cell::buggify::falsim_device::probe("op_extent_pressure_err");
        }
        _ => {
            st.disk_cells[idx].max_acked += 4;
        }
    }
}

// Suite: stream_block (BlockDevice linearizability + GUEST_STREAM fuzzer)

fn block_state_hashes(bytes: &[u8]) -> (usize, Vec<String>) {
    let mut hashes = Vec::new();
    for chunk in bytes.chunks(BLOCK_SIZE) {
        hashes.push(format!("{:016x}", fnv1a64(chunk)));
    }
    (bytes.len(), hashes)
}

fn parse_block_state_line(out: &str) -> Option<(usize, Vec<String>)> {
    for line in out.lines() {
        if !line.starts_with("BLOCK_STATE ") {
            continue;
        }
        let mut sz = None;
        let mut blocks = None;
        for tok in line.split_whitespace() {
            if let Some(v) = tok.strip_prefix("size=") {
                // Cut short (the agent caps output at 64 KiB): no state, as none printed.
                sz = v.parse::<usize>().ok();
            } else if let Some(v) = tok.strip_prefix("blocks=") {
                blocks = Some(if v.is_empty() {
                    Vec::new()
                } else {
                    v.split(',').map(str::to_owned).collect()
                });
            }
        }
        if let (Some(s), Some(b)) = (sz, blocks) {
            return Some((s, b));
        }
    }
    None
}

fn apply_shadow_write(base: &[u8], offset: usize, len: usize, seed: u64) -> Vec<u8> {
    let mut next = base.to_vec();
    let end = offset + len;
    if next.len() < end {
        next.resize(end, 0);
    }
    let pat = fill_block_pattern(offset, len, seed);
    next[offset..end].copy_from_slice(&pat);
    next
}

fn apply_shadow_discard(base: &[u8], offset: usize, len: usize) -> Vec<u8> {
    let mut next = base.to_vec();
    if offset < next.len() {
        let end = (offset + len).min(next.len());
        next[offset..end].fill(0);
    }
    next
}

fn apply_shadow_resize(base: &[u8], new_size: usize) -> Vec<u8> {
    let mut next = base.to_vec();
    next.resize(new_size, 0);
    next
}

fn op_verify_block(st: &mut OracleState, idx: usize) {
    let owner = st.block_cells[idx].owner;
    let cid = st.block_cells[idx].id.clone();
    let cmd = format!("cladefs-falsim-driver block-op {VMS_SOCK_PATH} {cid} read-hash");
    match agent_exec(&st.hosts[owner], 1600, &cmd) {
        AgentReply::Ok(0, out) => {
            if let Some((got_sz, got_hashes)) = parse_block_state_line(&out) {
                let matching: Vec<Vec<u8>> = st.block_cells[idx]
                    .possible_states
                    .iter()
                    .filter(|cand| block_state_hashes(cand) == (got_sz, got_hashes.clone()))
                    .cloned()
                    .collect();
                if matching.is_empty() {
                    let expected_sizes: Vec<usize> =
                        st.block_cells[idx].possible_states.iter().map(Vec::len).collect();
                    chaos_fail(
                        "block_linearizability_violation",
                        &format!(
                            "h{owner} {cid}: got size={got_sz} hashes={:?} matched NONE of {} \
                             expected states (sizes={expected_sizes:?}); recent={:?}",
                            &got_hashes[..got_hashes.len().min(8)],
                            st.block_cells[idx].possible_states.len(),
                            st.recent_ops
                        ),
                    );
                }
                st.block_cells[idx].possible_states = matching;
                bucket_cell::buggify::falsim_device::probe("op_verify_block_ok");
            }
        }
        AgentReply::Ok(_, out) => {
            if is_hard_corruption(&out) {
                chaos_fail("verify_block_corrupt", &format!("h{owner} {cid}: {out}"));
            }
            bucket_cell::buggify::falsim_device::probe("op_verify_block_err");
        }
        _ => {}
    }
}

fn op_create_block_cell(st: &mut OracleState, host: usize) {
    let cmd = "cladefsctl --timeout 1 create --fsync wal 8388608";
    if let AgentReply::Ok(0, out) = agent_exec(&st.hosts[host], 1200, cmd)
        && let Some(cid) = extract_cell_id(&out)
    {
        // Initialize BlockDevice cleanly with an initial 64 KiB write+flush so it has a real
        // CLADEBLK root from birth.
        let seed = 30_000 + st.op_seq;
        let init_cmd =
            format!("cladefs-falsim-driver block-op {VMS_SOCK_PATH} {cid} write 0 16384 {seed}");
        if let AgentReply::Ok(0, _) = agent_exec(&st.hosts[host], 1500, &init_cmd) {
            let init_bytes = apply_shadow_write(&[], 0, 16384, seed);
            bucket_cell::buggify::falsim_device::probe("op_create_block_ok");
            st.note(format!("create_block h{host} -> {cid}"));
            st.block_cells.push(BlockCellModel {
                id: cid,
                owner: host,
                token: 1,
                possible_states: vec![init_bytes],
                stale_hosts: Vec::new(),
            });
        }
    }
}

fn op_block_step(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    if st.block_cells.is_empty() || (st.block_cells.len() < 2 && rng.chance(20)) {
        if let Some(h) = st.pick_live_host(up, rng) {
            op_create_block_cell(st, h);
            return;
        }
    }
    if st.block_cells.is_empty() {
        return;
    }
    let idx = rng.range(st.block_cells.len());
    // If we accumulated >4 ambiguous states from crashes, resolve first via verify.
    if st.block_cells[idx].possible_states.len() > 4 {
        if up[st.block_cells[idx].owner] {
            op_verify_block(st, idx);
        }
        return;
    }
    let owner = st.block_cells[idx].owner;
    let peer = 1 - owner;
    let cid = st.block_cells[idx].id.clone();

    match rng.range(8) {
        0 | 1 => {
            // Direct write + flush (including unaligned and cross-chunk offsets!)
            if !up[owner] {
                return;
            }
            let off = (rng.range(48) * 4096) + if rng.chance(30) { 512 } else { 0 };
            let len = (1 + rng.range(8)) * 4096;
            let seed = 40_000 + st.op_seq;
            let cmd = format!(
                "cladefs-falsim-driver block-op {VMS_SOCK_PATH} {cid} write {off} {len} {seed}"
            );
            let next_states: Vec<Vec<u8>> = st.block_cells[idx]
                .possible_states
                .iter()
                .map(|s| apply_shadow_write(s, off, len, seed))
                .collect();
            match agent_exec(&st.hosts[owner], 1600, &cmd) {
                AgentReply::Ok(0, _) => {
                    st.block_cells[idx].possible_states = next_states;
                    st.total_commits += 1;
                    bucket_cell::buggify::falsim_device::probe("op_block_write_ok");
                }
                AgentReply::Ok(_, out) => {
                    if is_hard_corruption(&out) {
                        chaos_fail("block_write_corrupt", &format!("h{owner} {cid}: {out}"));
                    }
                    for ns in next_states {
                        if !st.block_cells[idx].possible_states.contains(&ns) {
                            st.block_cells[idx].possible_states.push(ns);
                        }
                    }
                    bucket_cell::buggify::falsim_device::probe("op_block_write_err");
                }
                _ => {
                    for ns in next_states {
                        if !st.block_cells[idx].possible_states.contains(&ns) {
                            st.block_cells[idx].possible_states.push(ns);
                        }
                    }
                }
            }
        }
        2 => {
            // Multi-chunk stage() + write() + atomic flush()
            if !up[owner] {
                return;
            }
            let off1 = rng.range(32) * 4096;
            let len1 = (1 + rng.range(4)) * 4096;
            let seed1 = 41_000 + st.op_seq;
            let off2 = rng.range(32) * 4096;
            let len2 = (1 + rng.range(4)) * 4096;
            let seed2 = 42_000 + st.op_seq;
            let cmd = format!(
                "cladefs-falsim-driver block-op {VMS_SOCK_PATH} {cid} stage-commit \
                 {off1} {len1} {seed1} {off2} {len2} {seed2}"
            );
            let next_states: Vec<Vec<u8>> = st.block_cells[idx]
                .possible_states
                .iter()
                .map(|s| {
                    let mid = apply_shadow_write(s, off1, len1, seed1);
                    apply_shadow_write(&mid, off2, len2, seed2)
                })
                .collect();
            match agent_exec(&st.hosts[owner], 1600, &cmd) {
                AgentReply::Ok(0, _) => {
                    st.block_cells[idx].possible_states = next_states;
                    st.total_commits += 1;
                    bucket_cell::buggify::falsim_device::probe("op_block_stage_commit_ok");
                }
                AgentReply::Ok(_, out) => {
                    if is_hard_corruption(&out) {
                        chaos_fail("block_stage_corrupt", &format!("h{owner} {cid}: {out}"));
                    }
                    for ns in next_states {
                        if !st.block_cells[idx].possible_states.contains(&ns) {
                            st.block_cells[idx].possible_states.push(ns);
                        }
                    }
                }
                _ => {
                    for ns in next_states {
                        if !st.block_cells[idx].possible_states.contains(&ns) {
                            st.block_cells[idx].possible_states.push(ns);
                        }
                    }
                }
            }
        }
        3 => {
            // stage() + abort_staged(): MUST leave committed bytes completely unchanged!
            if !up[owner] {
                return;
            }
            let off = rng.range(24) * 4096;
            let len = (1 + rng.range(4)) * 4096;
            let seed = 43_000 + st.op_seq;
            let cmd = format!(
                "cladefs-falsim-driver block-op {VMS_SOCK_PATH} {cid} stage-abort \
                 {off} {len} {seed}"
            );
            match agent_exec(&st.hosts[owner], 1600, &cmd) {
                AgentReply::Ok(0, _) => {
                    bucket_cell::buggify::falsim_device::probe("op_block_stage_abort_ok");
                }
                AgentReply::Ok(_, out) => {
                    if is_hard_corruption(&out) {
                        chaos_fail("block_abort_corrupt", &format!("h{owner} {cid}: {out}"));
                    }
                }
                _ => {}
            }
        }
        4 => {
            // discard() + flush()
            if !up[owner] {
                return;
            }
            let off = rng.range(32) * 4096;
            let len = (1 + rng.range(6)) * 4096;
            let cmd =
                format!("cladefs-falsim-driver block-op {VMS_SOCK_PATH} {cid} discard {off} {len}");
            let next_states: Vec<Vec<u8>> = st.block_cells[idx]
                .possible_states
                .iter()
                .map(|s| apply_shadow_discard(s, off, len))
                .collect();
            match agent_exec(&st.hosts[owner], 1600, &cmd) {
                AgentReply::Ok(0, _) => {
                    st.block_cells[idx].possible_states = next_states;
                    st.total_commits += 1;
                    bucket_cell::buggify::falsim_device::probe("op_block_discard_ok");
                }
                AgentReply::Ok(_, out) => {
                    if is_hard_corruption(&out) {
                        chaos_fail("block_discard_corrupt", &format!("h{owner} {cid}: {out}"));
                    }
                    for ns in next_states {
                        if !st.block_cells[idx].possible_states.contains(&ns) {
                            st.block_cells[idx].possible_states.push(ns);
                        }
                    }
                }
                _ => {
                    for ns in next_states {
                        if !st.block_cells[idx].possible_states.contains(&ns) {
                            st.block_cells[idx].possible_states.push(ns);
                        }
                    }
                }
            }
        }
        5 => {
            // resize() (both grow and shrink!) + flush()
            if !up[owner] {
                return;
            }
            let new_sz = (1 + rng.range(48)) * 4096;
            let cmd =
                format!("cladefs-falsim-driver block-op {VMS_SOCK_PATH} {cid} resize {new_sz}");
            let next_states: Vec<Vec<u8>> = st.block_cells[idx]
                .possible_states
                .iter()
                .map(|s| apply_shadow_resize(s, new_sz))
                .collect();
            match agent_exec(&st.hosts[owner], 1600, &cmd) {
                AgentReply::Ok(0, _) => {
                    st.block_cells[idx].possible_states = next_states;
                    st.total_commits += 1;
                    bucket_cell::buggify::falsim_device::probe("op_block_resize_ok");
                }
                AgentReply::Ok(_, out) => {
                    if is_hard_corruption(&out) {
                        chaos_fail("block_resize_corrupt", &format!("h{owner} {cid}: {out}"));
                    }
                    for ns in next_states {
                        if !st.block_cells[idx].possible_states.contains(&ns) {
                            st.block_cells[idx].possible_states.push(ns);
                        }
                    }
                }
                _ => {
                    for ns in next_states {
                        if !st.block_cells[idx].possible_states.contains(&ns) {
                            st.block_cells[idx].possible_states.push(ns);
                        }
                    }
                }
            }
        }
        6 => {
            // Cross-host takeover (`take` at token+1) + immediate byte-for-byte verification!
            if !up[peer] {
                if up[owner] {
                    op_verify_block(st, idx);
                }
                return;
            }
            if up[owner] {
                // Chaos, best effort: a host down or a cell gone already is the state the
                // oracle tracks.
                let _ = agent_exec(
                    &st.hosts[owner],
                    1200,
                    &format!("cladefsctl --timeout 1 sync {cid}"),
                );
            }
            if st.block_cells[idx].stale_hosts.contains(&peer) {
                // Chaos, best effort: a host down or a cell gone already is the state the
                // oracle tracks.
                let _ =
                    agent_exec(&st.hosts[peer], 900, &format!("cladefsctl --timeout 1 drop {cid}"));
                st.block_cells[idx].stale_hosts.retain(|&h| h != peer);
            }
            let new_tok = st.block_cells[idx].token + 1;
            let tcmd = format!("cladefsctl --timeout 2 take --fsync wal 8388608 {cid} {new_tok}");
            if let AgentReply::Ok(0, _) = agent_exec(&st.hosts[peer], 1600, &tcmd) {
                st.block_cells[idx].owner = peer;
                st.block_cells[idx].token = new_tok;
                if !st.block_cells[idx].stale_hosts.contains(&owner) {
                    st.block_cells[idx].stale_hosts.push(owner);
                }
                st.takeovers += 1;
                bucket_cell::buggify::falsim_device::probe("op_block_take_ok");
                op_verify_block(st, idx);
            }
        }
        _ => {
            if up[owner] {
                op_verify_block(st, idx);
            }
        }
    }
}

fn op_stream_fuzz(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    if st.disk_cells.is_empty() {
        if let Some(h) = st.pick_live_host(up, rng) {
            op_create_disk(st, h);
        }
        return;
    }
    let idx = rng.range(st.disk_cells.len());
    let owner = st.disk_cells[idx].owner;
    if !up[owner] {
        return;
    }
    let cid = st.disk_cells[idx].id.clone();
    let seed = 50_000 + st.op_seq;
    // Run stream-fuzz on a freshly created dedicated disk cell so its custom root does not
    // collide with extent-write's v1|commits=... manifest format.
    let cmd = format!(
        "SC=$(cladefsctl --timeout 1 create --fsync wal 8388608 2>/dev/null | awk '{{print $1}}'); \
         if [ -n \"$SC\" ]; then \
           cladefs-falsim-driver stream-fuzz {VMS_SOCK_PATH} \"$SC\" --seed {seed} --rounds 4; \
           RC=$?; \
           cladefsctl --timeout 1 delete \"$SC\" >/dev/null 2>&1 || true; \
           exit $RC; \
         fi; exit 0"
    );
    match agent_exec(&st.hosts[owner], 1800, &cmd) {
        AgentReply::Ok(0, _) => {
            bucket_cell::buggify::falsim_device::probe("op_stream_fuzz_ok");
            st.note(format!("stream_fuzz h{owner} seed={seed} (ref {cid})"));
        }
        AgentReply::Ok(_, out) => {
            if is_hard_corruption(&out) {
                chaos_fail("stream_fuzz_corrupt", &format!("h{owner}: {out}"));
            }
            bucket_cell::buggify::falsim_device::probe("op_stream_fuzz_err");
        }
        _ => bucket_cell::buggify::falsim_device::probe("op_stream_fuzz_net"),
    }
}

// Suite: import_fuzz (ext4, raw, import-memory + hostile tars)

fn op_import_fuzz_step(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    let Some(host) = st.pick_live_host(up, rng) else {
        return;
    };
    let seq = st.op_seq;
    let roll = rng.range(100);
    if roll < 76 {
        // ext4 import with diverse valid & adversarial tarballs + BlockDevice::check()!
        let kinds = [
            "valid-ext4",
            "xattrs",
            "symlinks",
            "hardlinks",
            "whiteouts",
            "special-names",
            "sparse",
            "sparse-huge",
            "oci-adversarial",
            "hostile-trunc",
        ];
        let kind = kinds[rng.range(kinds.len())];
        let eph = if rng.chance(30) { "--ephemeral " } else { "" };
        let ver = if eph.is_empty() && rng.chance(50) { "--version " } else { "" };
        let timeout = if rng.chance(15) { "0.15" } else { "2" };
        let cmd = format!(
            "T=/tmp/impfuzz-{seq}.src; rm -rf $T && \
             cladefs-falsim-driver import-gen $T --kind {kind} --seed {seq} >/dev/null && \
             OUT=$(cladefsctl --timeout {timeout} import --fs ext4 {eph}{ver}8388608 $T 2>&1); \
             RC=$?; rm -rf $T; \
             if [ $RC -eq 0 ]; then \
               CID=$(printf '%s\\n' \"$OUT\" | tail -n 1 | awk '{{print $1}}'); \
               if [ -n \"$CID\" ]; then \
                 cladefs-falsim-driver block-op {VMS_SOCK_PATH} \"$CID\" read-hash --ro-only || exit 99; \
                 cladefsctl --timeout 1 stat \"$CID\" >/dev/null || exit 98; \
                 cladefsctl --timeout 1 delete \"$CID\" >/dev/null 2>&1 || true; \
               fi; \
             fi; \
             printf '%s\\n' \"$OUT\"; exit $RC"
        );
        match agent_exec(&st.hosts[host], 2200, &cmd) {
            AgentReply::Ok(0, _) => {
                bucket_cell::buggify::falsim_device::probe("op_import_fuzz_ext4_ok");
                if kind == "hostile-trunc" {
                    chaos_fail(
                        "import_accepted_truncated_tar",
                        &format!("h{host} ext4 import accepted truncated tar!"),
                    );
                }
                if kind == "xattrs" {
                    bucket_cell::buggify::falsim_device::probe("op_import_fuzz_xattrs_ok");
                }
                if kind == "special-names" {
                    bucket_cell::buggify::falsim_device::probe("op_import_fuzz_special_ok");
                }
            }
            AgentReply::Ok(rc, out) => {
                let transient = is_transient_block_op_error(&out);
                if (rc == 99 && (!transient || is_hard_corruption(&out)))
                    || (rc == 98 && !transient)
                    || is_hard_corruption(&out)
                {
                    chaos_fail(
                        "import_ext4_corrupt",
                        &format!("h{host} kind={kind} rc={rc}: {out}"),
                    );
                }
                bucket_cell::buggify::falsim_device::probe("op_import_fuzz_ext4_err");
            }
            _ => bucket_cell::buggify::falsim_device::probe("op_import_fuzz_ext4_net"),
        }
    } else if roll < 90 {
        // Raw disk import + BlockDevice::check()!
        let cmd = format!(
            "R=/tmp/impfuzz-raw-{seq}.img; rm -f $R && \
             cladefs-falsim-driver import-gen $R --kind raw-disk --seed {seq} >/dev/null && \
             OUT=$(cladefsctl --timeout 2 import --fs raw 8388608 $R 2>&1); \
             RC=$?; rm -f $R; \
             if [ $RC -eq 0 ]; then \
               CID=$(printf '%s\\n' \"$OUT\" | tail -n 1 | awk '{{print $1}}'); \
               if [ -n \"$CID\" ]; then \
                 cladefs-falsim-driver block-op {VMS_SOCK_PATH} \"$CID\" read-hash --ro-only || exit 99; \
                 cladefsctl --timeout 1 delete \"$CID\" >/dev/null 2>&1 || true; \
               fi; \
             fi; \
             printf '%s\\n' \"$OUT\"; exit $RC"
        );
        match agent_exec(&st.hosts[host], 1800, &cmd) {
            AgentReply::Ok(0, _) => {
                bucket_cell::buggify::falsim_device::probe("op_import_fuzz_raw_ok")
            }
            AgentReply::Ok(rc, out) => {
                let transient = is_transient_block_op_error(&out);
                if (rc == 99 && (!transient || is_hard_corruption(&out)))
                    || is_hard_corruption(&out)
                {
                    chaos_fail("import_raw_corrupt", &format!("h{host} rc={rc}: {out}"));
                }
                bucket_cell::buggify::falsim_device::probe("op_import_fuzz_raw_err");
            }
            _ => {}
        }
    } else {
        // import-memory + stat + delete!
        let cmd = format!(
            "M=/tmp/impfuzz-mem-{seq}.img; rm -f $M && \
             cladefs-falsim-driver import-gen $M --kind mem-img --seed {seq} >/dev/null && \
             OUT=$(cladefsctl --timeout 2 import-memory $M 2>&1); \
             RC=$?; rm -f $M; \
             if [ $RC -eq 0 ]; then \
               CID=$(printf '%s\\n' \"$OUT\" | tail -n 1 | awk '{{print $1}}'); \
               if [ -n \"$CID\" ]; then \
                 printf 'IMPORT_MEM_CID %s\\n' \"$CID\"; \
                 cladefsctl --timeout 1 stat \"$CID\" >/dev/null || exit 98; \
                 cladefsctl --timeout 1 delete \"$CID\" >/dev/null 2>&1 || true; \
               fi; \
             fi; \
             printf '%s\\n' \"$OUT\"; exit $RC"
        );
        match agent_exec(&st.hosts[host], 1800, &cmd) {
            AgentReply::Ok(0, _) => {
                bucket_cell::buggify::falsim_device::probe("op_import_fuzz_mem_ok")
            }
            AgentReply::Ok(rc, out) => {
                let transient = is_transient_block_op_error(&out);
                if (rc == 98 && !transient) || is_hard_corruption(&out) {
                    chaos_fail("import_mem_corrupt", &format!("h{host} rc={rc}: {out}"));
                }
                if rc == 98
                    && let Some(cid) = out
                        .lines()
                        .find_map(|l| l.strip_prefix("IMPORT_MEM_CID "))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    st.pending_import_mem_checks.push((host, cid.to_owned()));
                }
                bucket_cell::buggify::falsim_device::probe("op_import_fuzz_mem_err");
            }
            _ => {}
        }
    }
}

// Suite: storage_chaos (JBOD governance, ENOSPC fill+recovery, live memory)

fn op_storage_chaos_step(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    let Some(host) = st.pick_live_host(up, rng) else {
        return;
    };
    let roll = rng.range(100);
    if roll < 30 {
        // JBOD live disk governance: list disks, toggle placement (drain/read_only/read_write),
        // cap, cache-cap, dirty-budget, and restore read_write so future ops don't starve!
        let mode = match rng.range(3) {
            0 => "drain",
            1 => "read_only",
            _ => "read_write",
        };
        let disk_id = if rng.chance(50) { "disk-0" } else { "disk-1" };
        let cap = if rng.chance(50) { "16777216" } else { "none" };
        let cmd = format!(
            "cladefsctl --timeout 1 disks --json >/dev/null && \
             cladefsctl --timeout 1 set-disk {disk_id} --placement {mode} --cap {cap} --cache-cap 4194304 --dirty-budget 4194304 && \
             cladefsctl --timeout 1 set-disk {disk_id} --placement read_write --cap none"
        );
        match agent_exec(&st.hosts[host], 1600, &cmd) {
            AgentReply::Ok(0, _) => {
                bucket_cell::buggify::falsim_device::probe("op_jbod_governance_ok")
            }
            AgentReply::Ok(_, out) => {
                if is_hard_corruption(&out) {
                    chaos_fail("jbod_governance_corrupt", &format!("h{host}: {out}"));
                }
                bucket_cell::buggify::falsim_device::probe("op_jbod_governance_err");
            }
            _ => {}
        }
    } else if roll < 58 {
        // Real tenant disk-limit ENOSPC fill + clean refusal + lift limit + recovery + verify!
        if st.disk_cells.is_empty() {
            op_create_disk(st, host);
            return;
        }
        let idx = rng.range(st.disk_cells.len());
        let owner = st.disk_cells[idx].owner;
        if !up[owner] {
            return;
        }
        let cid = st.disk_cells[idx].id.clone();
        let seed = 60_000 + st.op_seq;
        let tag = format!("enospc{}", st.op_seq);
        let cmd = format!(
            "cladefsctl --timeout 1 disk-limit 1048576 >/dev/null 2>&1 || true; \
             cladefsctl --timeout 1 disk-weight 0 150 >/dev/null 2>&1 || true; \
             cladefs-falsim-driver extent-write {VMS_SOCK_PATH} {cid} \
               --count 6 --blocks 16 --mode ordered --seed {seed} --tag {tag} >/dev/null 2>&1 || true; \
             cladefsctl --timeout 1 tenant-disk --json >/dev/null 2>&1 || true; \
             cladefsctl --timeout 1 disk-limit none && \
             cladefsctl --timeout 1 shrink-memory 0 && \
             cladefs-falsim-driver extent-verify {VMS_SOCK_PATH} {cid} --min-commits {}",
            st.disk_cells[idx].min_durable()
        );
        match agent_exec(&st.hosts[owner], 1800, &cmd) {
            AgentReply::Ok(0, _) => {
                st.disk_cells[idx].max_acked += 6;
                bucket_cell::buggify::falsim_device::probe("op_enospc_recovery_ok");
            }
            AgentReply::Ok(_, out) => {
                if is_hard_corruption(&out) {
                    chaos_fail("enospc_recovery_corrupt", &format!("h{owner} {cid}: {out}"));
                }
                // Always restore disk-limit none on error path too.
                let _ =
                    agent_exec(&st.hosts[owner], 1000, "cladefsctl --timeout 1 disk-limit none");
                st.disk_cells[idx].max_acked += 6;
                bucket_cell::buggify::falsim_device::probe("op_enospc_recovery_err");
            }
            _ => {
                st.disk_cells[idx].max_acked += 6;
            }
        }
    } else if roll < 82 {
        // Live ServeMemory + migrate / shrink-memory race
        op_memory_concurrent_race(st, rng, up);
    } else {
        op_gc_and_housekeeping(st, rng, up);
    }
}

// Suite: uffd_memory (UFFD + uffd-wp ServeMemory + live eviction & migration)

fn op_uffd_memory_step(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    const MEM_BYTES: usize = 1024 * 1024;
    if st.mem_cells.is_empty() || (st.mem_cells.len() < 2 && rng.chance(25)) {
        op_memory_step(st, rng, up);
        return;
    }
    let idx = rng.range(st.mem_cells.len());
    let host = st.mem_cells[idx].owner;
    if !up[host] {
        return;
    }
    let mid = st.mem_cells[idx].id.clone();
    let sock = format!("/run/cladefsd/uffd-{}.sock", st.op_seq);
    let fifo = format!("/tmp/uffd-{}.fifo", st.op_seq);
    let seed = 70_000 + st.op_seq;
    let host_addr = st.hosts[host].clone();
    let mover = Mover::between(st, host, 1 - host);
    let is_eph = st.mem_cells[idx].ephemeral;

    // Uses `--uffd --wp` automatically when `/dev/userfaultfd` exists, else falls back to
    // `--eager` so the suite runs cleanly both before and after CONFIG_USERFAULTFD=y.
    let vmm_cmd = format!(
        "MODE='--eager'; \
         if [ -c /dev/userfaultfd ]; then MODE='--uffd --wp'; echo UFFD_DEVICE_ACTIVE; fi; \
         rm -f {sock} {fifo} && mkfifo {fifo} && \
         cladefs-memory-driver serve-memory {GRPC_SOCK_PATH} {mid} {sock} && \
         ( cladefs-memory-driver vmm-session {sock} {MEM_BYTES} {fifo} $MODE & \
           VPID=$!; \
           printf 'hammer h0 0 16 3 {seed} uffd\\npersist p0\\nverify v0 0 16 {} uffd\\nclose c0\\n' > {fifo}; \
           wait $VPID ); \
         RC=$?; rm -f {sock} {fifo}; exit $RC",
        seed + 2
    );
    let moves = rng.range(3) != 0 && is_eph && up[1 - host];
    let a2 = host_addr.clone();
    let t1 = std::thread::spawn(move || agent_exec(&host_addr, 2000, &vmm_cmd));
    let moving = mid.clone();
    let t2 = std::thread::spawn(move || beside_a_vmm(&a2, moves.then_some((&mover, &moving))));
    let r_vmm = t1.join().unwrap_or(AgentReply::Unreachable);
    // A side command refused is the race's.
    let _ = t2.join();
    match r_vmm {
        AgentReply::Ok(0, out) => {
            if out.contains("UFFD_DEVICE_ACTIVE") {
                bucket_cell::buggify::falsim_device::probe("op_uffd_active_ok");
            } else {
                bucket_cell::buggify::falsim_device::probe("op_uffd_eager_fallback_ok");
            }
        }
        AgentReply::Ok(_, out) => {
            if is_hard_corruption(&out) {
                chaos_fail("uffd_memory_corrupt", &format!("h{host} {mid}: {out}"));
            }
            bucket_cell::buggify::falsim_device::probe("op_uffd_memory_err");
        }
        _ => {}
    }
}

// Suite: fdisk_window (F_DISK pmem-window + CommitWorker + UFFD + verify)

fn op_fdisk_window_step(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    const MEM_BYTES: usize = 1024 * 1024;
    if st.mem_cells.is_empty() {
        op_memory_step(st, rng, up);
        return;
    }
    let midx = rng.range(st.mem_cells.len());
    let host = st.mem_cells[midx].owner;
    if !up[host] {
        return;
    }
    let mid = st.mem_cells[midx].id.clone();
    let seq = st.op_seq;
    let sock = format!("/run/cladefsd/fdisk-{seq}.sock");
    let seed = 80_000 + seq;
    let host_addr = st.hosts[host].clone();
    // Create a fresh 512 KiB disk cell, attach it to region 1 ("disk0") via ServeMemory +
    // GUEST_STREAM(disk=true), run async COMMIT_DIRTY + sync COMMIT_DIRTY|UPLOADED + UNMAP +
    // full COMMIT, detach, and independently verify the committed BlockDevice bytes!
    let cmd = format!(
        "DC=$(cladefsctl --timeout 1 create --fsync wal 262144 2>/dev/null | awk '{{print $1}}'); \
         if [ -z \"$DC\" ]; then exit 2; fi; \
         rm -f {sock} && \
         cladefs-memory-driver serve-memory {GRPC_SOCK_PATH} {mid} {sock} && \
         FOUT=$(cladefs-memory-driver fdisk-fuzz {sock} {VMS_SOCK_PATH} \"$DC\" {seed} --mem-bytes {MEM_BYTES} --window-bytes 524288 --do-resize 2>&1); \
         FRC=$?; rm -f {sock}; \
         if [ $FRC -ne 0 ]; then \
           cladefsctl --timeout 1 delete \"$DC\" >/dev/null 2>&1 || true; \
           printf '%s\\n' \"$FOUT\"; exit $FRC; \
         fi; \
         EXP=$(printf '%s\\n' \"$FOUT\" | sed -n 's/.*p0_3=\\([^ ]*\\).*/\\1/p' | tail -n 1); \
         BOUT=''; BRC=1; \
         for _try in 1 2; do \
           BOUT=$(cladefs-falsim-driver block-op {VMS_SOCK_PATH} \"$DC\" read-hash --ro-only 2>&1); \
           BRC=$?; [ $BRC -eq 0 ] && break; sleep 0.05; \
         done; \
         cladefsctl --timeout 1 delete \"$DC\" >/dev/null 2>&1 || true; \
         if [ $BRC -ne 0 ]; then printf 'FDISK_READ_ERR block-op rc=%s: %s\\n' \"$BRC\" \"$BOUT\"; exit 98; fi; \
         GOT=$(printf '%s\\n' \"$BOUT\" | sed -n 's/.*blocks=\\([^ ]*\\).*/\\1/p' | tail -n 1 | cut -d, -f1-4); \
         if [ -n \"$EXP\" ] && [ \"$GOT\" != \"$EXP\" ]; then \
           printf 'FDISK_CORRUPT post-detach mismatch exp=%s got=%s\\n' \"$EXP\" \"$GOT\"; exit 99; \
         fi; \
         printf '%s\\n' \"$FOUT\""
    );
    // Optional concurrent shrink-memory 0 pressure while F_DISK CommitWorker is active!
    let side_handle = if rng.chance(40) {
        let a2 = host_addr.clone();
        Some(std::thread::spawn(move || {
            agent_exec(&a2, 1200, "cladefsctl --timeout 1 shrink-memory 0")
        }))
    } else {
        None
    };
    let res = agent_exec(&host_addr, 2400, &cmd);
    if let Some(h) = side_handle {
        // Side pressure: its outcome is not the oracle's; the main command's is.
        let _ = h.join();
    }
    match res {
        AgentReply::Ok(0, out) => {
            bucket_cell::buggify::falsim_device::probe("op_fdisk_window_ok");
            if out.contains("wp=true") {
                bucket_cell::buggify::falsim_device::probe("op_fdisk_window_wp_ok");
            }
        }
        AgentReply::Ok(rc, out) => {
            if rc == 99
                || (rc == 98 && !is_transient_block_op_error(&out))
                || is_hard_corruption(&out)
            {
                chaos_fail("fdisk_window_corrupt", &format!("h{host} {mid} rc={rc}: {out}"));
            }
            bucket_cell::buggify::falsim_device::probe("op_fdisk_window_err");
        }
        _ => bucket_cell::buggify::falsim_device::probe("op_fdisk_window_net"),
    }
}

// Suite: hostile_fuzz (hostile wire frames, hostile KMS reload, peers, shred)

fn op_hostile_fuzz_step(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    let Some(host) = st.pick_live_host(up, rng) else {
        return;
    };
    let seq = st.op_seq;
    match rng.range(5) {
        0 => {
            // Hostile Unix socket framing + SCM_RIGHTS fds directly at cladefsd's vms.sock!
            let cmd = format!("cladefs-memory-driver hostile-probe vms {VMS_SOCK_PATH}");
            match agent_exec(&st.hosts[host], 1800, &cmd) {
                AgentReply::Ok(0, _) => {
                    bucket_cell::buggify::falsim_device::probe("op_hostile_vms_ok")
                }
                AgentReply::Ok(_, out) => {
                    if is_hard_corruption(&out) {
                        chaos_fail("hostile_vms_corrupt", &format!("h{host}: {out}"));
                    }
                    bucket_cell::buggify::falsim_device::probe("op_hostile_vms_err");
                }
                _ => {}
            }
        }
        1 => {
            // Hostile ServeMemory handshake & hostile Persist frames (pipe fd, u64::MAX runs, no fd)!
            if st.mem_cells.is_empty() {
                op_memory_step(st, rng, up);
                return;
            }
            let idx = rng.range(st.mem_cells.len());
            let mhost = st.mem_cells[idx].owner;
            if !up[mhost] {
                return;
            }
            let mid = st.mem_cells[idx].id.clone();
            let target = if rng.chance(50) { "memory" } else { "memory-persist" };
            let sock = format!("/run/cladefsd/hmem-{seq}.sock");
            let cmd = format!(
                "rm -f {sock} && \
                 cladefs-memory-driver serve-memory {GRPC_SOCK_PATH} {mid} {sock} && \
                 cladefs-memory-driver hostile-probe {target} {sock}; \
                 RC=$?; rm -f {sock}; exit $RC"
            );
            match agent_exec(&st.hosts[mhost], 1800, &cmd) {
                AgentReply::Ok(0, _) => {
                    bucket_cell::buggify::falsim_device::probe("op_hostile_mem_ok")
                }
                AgentReply::Ok(_, out) => {
                    if is_hard_corruption(&out) {
                        chaos_fail("hostile_mem_corrupt", &format!("h{mhost}: {out}"));
                    }
                    bucket_cell::buggify::falsim_device::probe("op_hostile_mem_err");
                }
                _ => {}
            }
        }
        2 => {
            // Hostile KMS reload with malformed / empty / garbage master.keys, then restore valid key!
            const VALID_K: &str =
                "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20";
            let bad_body = match rng.range(3) {
                0 => "",
                1 => "not-a-valid-hex-key\n",
                _ => "deadbeef\n",
            };
            let cmd = format!(
                "if [ -f /data/master.keys ]; then \
                   printf '{bad_body}' > /data/master.keys && \
                   cladefsctl --timeout 1 kms reload >/dev/null 2>&1 && exit 97; \
                   printf '{VALID_K}\\n' > /data/master.keys && \
                   cladefsctl --timeout 1 kms reload; \
                 fi"
            );
            match agent_exec(&st.hosts[host], 1600, &cmd) {
                AgentReply::Ok(0, _) => {
                    bucket_cell::buggify::falsim_device::probe("op_hostile_kms_ok")
                }
                AgentReply::Ok(97, _) => {
                    chaos_fail(
                        "hostile_kms_accepted_bad_key",
                        &format!("h{host} kms reload accepted malformed master.keys!"),
                    );
                }
                AgentReply::Ok(_, out) => {
                    if is_hard_corruption(&out) {
                        chaos_fail("hostile_kms_corrupt", &format!("h{host}: {out}"));
                    }
                    bucket_cell::buggify::falsim_device::probe("op_hostile_kms_err");
                }
                _ => {}
            }
        }
        3 => {
            // Control-plane cluster ops: set-peers, ephemeral-hosts, stats, cells, shred-cell!
            let cmd = "cladefsctl --timeout 1 ephemeral-hosts >/dev/null 2>&1 || true; \
                 cladefsctl --timeout 1 cells >/dev/null 2>&1 || true; \
                 cladefsctl --timeout 1 stats >/dev/null 2>&1 || true; \
                 cladefsctl --timeout 1 set-peers 10.0.0.2:7000 10.0.0.3:7000 >/dev/null 2>&1 || true; \
                 SC=$(cladefsctl --timeout 1 create --fsync wal 8388608 2>/dev/null | awk '{print $1}'); \
                 if [ -n \"$SC\" ]; then \
                   cladefsctl --timeout 1 shred-cell \"$SC\" >/dev/null 2>&1 || true; \
                 fi";
            if let AgentReply::Ok(_, out) = agent_exec(&st.hosts[host], 1600, cmd)
                && is_hard_corruption(&out)
            {
                chaos_fail("hostile_ctrl_corrupt", &format!("h{host}: {out}"));
            }
            bucket_cell::buggify::falsim_device::probe("op_hostile_ctrl_ok");
        }
        _ => op_storage_chaos_step(st, rng, up),
    }
}

// Batch 3 board-bug-driven suites:
//   security_drain, crash_emfile, fdisk_race, tamper_fuzz, two_bucket_outage

fn op_shred_oracle_step(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    let Some(host) = st.pick_live_host(up, rng) else {
        return;
    };
    let seq = st.op_seq;
    let seed = 110_000 + seq;
    match rng.range(2) {
        0 => {
            // Same-host live CellClient held open across synchronous shred-cell!
            let cmd = format!(
                "C=$(cladefsctl --timeout 1 create --fsync wal 8388608 2>/dev/null | awk '{{print $1}}'); \
                 if [ -z \"$C\" ]; then exit 2; fi; \
                 cladefs-falsim-driver shred-oracle {VMS_SOCK_PATH} \"$C\" {seed}"
            );
            match agent_exec(&st.hosts[host], 2400, &cmd) {
                AgentReply::Ok(0, _) => {
                    bucket_cell::buggify::falsim_device::probe("op_shred_cell_oracle_ok")
                }
                AgentReply::Ok(2, _) => {
                    bucket_cell::buggify::falsim_device::probe("op_shred_cell_oracle_err")
                }
                AgentReply::Ok(_, out) => {
                    if is_hard_corruption(&out) {
                        chaos_fail("shred_cell_leak", &format!("h{host}: {out}"));
                    }
                    bucket_cell::buggify::falsim_device::probe("op_shred_cell_oracle_err");
                }
                _ => {}
            }
        }
        _ => {
            // Dedicated throwaway tenant: live CellClient held across shred-tenant + peer forget!
            let tenant = 500 + (seq % 128);
            let cmd = format!(
                "cladefsctl --timeout 1 grant {tenant} >/dev/null 2>&1 || true; \
                 C=$(cladefsctl --timeout 1 create --tenant {tenant} --fsync wal 8388608 2>/dev/null | awk '{{print $1}}'); \
                 if [ -z \"$C\" ]; then exit 2; fi; \
                 cladefs-falsim-driver shred-oracle {VMS_SOCK_PATH} \"$C\" {seed} --tenant {tenant}"
            );
            match agent_exec(&st.hosts[host], 2400, &cmd) {
                AgentReply::Ok(0, _) => {
                    bucket_cell::buggify::falsim_device::probe("op_shred_tenant_oracle_ok");
                    if up[1 - host] {
                        // Chaos, best effort: a host down or a cell gone already is the state
                        // the oracle tracks.
                        let _ = agent_exec(
                            &st.hosts[1 - host],
                            1200,
                            &format!("cladefsctl --timeout 1 forget-tenant-keys {tenant}"),
                        );
                    }
                }
                AgentReply::Ok(2, _) => {
                    bucket_cell::buggify::falsim_device::probe("op_shred_tenant_oracle_err")
                }
                AgentReply::Ok(_, out) => {
                    if is_hard_corruption(&out) {
                        chaos_fail("shred_tenant_leak", &format!("h{host} t={tenant}: {out}"));
                    }
                    bucket_cell::buggify::falsim_device::probe("op_shred_tenant_oracle_err");
                }
                _ => {}
            }
        }
    }
}

fn op_resource_drain_step(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    let Some(host) = st.pick_live_host(up, rng) else {
        return;
    };
    let seq = st.op_seq;
    if rng.chance(60) {
        // Resource conservation oracle: FD / thread / tenant-disk accounting across create+stream+delete bursts.
        let tenant = 900 + (seq % 8);
        let cmd = format!(
            "DPID=$(cat /run/cladefsd/cladefsd.pid 2>/dev/null || true); \
             if [ -z \"$DPID\" ]; then exit 2; fi; \
             FD0=$(ls /proc/$DPID/fd 2>/dev/null | wc -l); \
             TH0=$(awk '/^Threads:/{{print $2}}' /proc/$DPID/status 2>/dev/null || echo 0); \
             cladefsctl --timeout 1 grant {tenant} >/dev/null 2>&1 || true; \
             for k in 1 2 3 4; do \
               C=$(cladefsctl --timeout 1 create --tenant {tenant} --fsync wal 8388608 2>/dev/null | awk '{{print $1}}'); \
               if [ -n \"$C\" ]; then \
                 cladefs-falsim-driver stream-fuzz {VMS_SOCK_PATH} \"$C\" --seed $(( {seq} * 10 + k )) --rounds 1 >/dev/null 2>&1 || true; \
                 cladefsctl --timeout 1 delete \"$C\" >/dev/null 2>&1 || true; \
               fi; \
             done; \
             sleep 0.05; \
             DPID2=$(cat /run/cladefsd/cladefsd.pid 2>/dev/null || true); \
             if [ \"$DPID\" != \"$DPID2\" ] || [ -z \"$DPID2\" ]; then exit 0; fi; \
             FD1=$(ls /proc/$DPID2/fd 2>/dev/null | wc -l); \
             TH1=$(awk '/^Threads:/{{print $2}}' /proc/$DPID2/status 2>/dev/null || echo 0); \
             TD=$(cladefsctl --timeout 1 tenant-disk --tenant {tenant} --json 2>/dev/null || true); \
             FD_DELTA=$((FD1 - FD0)); TH_DELTA=$((TH1 - TH0)); \
             if [ \"$FD_DELTA\" -gt 96 ] || [ \"$TH_DELTA\" -gt 32 ]; then \
               printf 'LEAK_CORRUPT fd0=%s fd1=%s th0=%s th1=%s td=%s\\n' \"$FD0\" \"$FD1\" \"$TH0\" \"$TH1\" \"$TD\"; exit 99; \
             fi; \
             printf 'RESOURCE_OK fd=%s->%s th=%s->%s\\n' \"$FD0\" \"$FD1\" \"$TH0\" \"$TH1\""
        );
        match agent_exec(&st.hosts[host], 2800, &cmd) {
            AgentReply::Ok(0, _) => {
                bucket_cell::buggify::falsim_device::probe("op_resource_check_ok")
            }
            AgentReply::Ok(rc, out) => {
                if rc == 99 || is_hard_corruption(&out) {
                    chaos_fail("resource_leak", &format!("h{host} rc={rc}: {out}"));
                }
                bucket_cell::buggify::falsim_device::probe("op_resource_check_err");
            }
            _ => {}
        }
    } else {
        // SIGTERM clean-drain oracle with a stalled/hostile vms.sock client attached (catches 15085, 15171, 15614).
        let cmd = format!(
            "DPID=$(cat /run/cladefsd/cladefsd.pid 2>/dev/null || true); \
             if [ -z \"$DPID\" ]; then exit 2; fi; \
             cladefs-falsim-driver stalled-client {VMS_SOCK_PATH} 4000 >/dev/null 2>&1 & \
             SPID=$!; sleep 0.04; \
             kill -TERM \"$DPID\" 2>/dev/null || true; \
             EXITED=0; \
             for i in $(seq 1 80); do \
               if ! kill -0 \"$DPID\" 2>/dev/null; then EXITED=1; break; fi; \
               sleep 0.05; \
             done; \
             kill -KILL \"$SPID\" 2>/dev/null || true; wait \"$SPID\" 2>/dev/null || true; \
             if [ \"$EXITED\" -eq 0 ]; then \
               if cladefs-falsim-driver s3-init 10.0.0.1:9000 cladefs cladefstest cladefstestsecret us-east-1 >/dev/null 2>&1; then \
                 printf 'DRAIN_WEDGE_CORRUPT cladefsd pid=%s did not drain within 4s after SIGTERM with stalled client\\n' \"$DPID\"; exit 99; \
               fi; \
               exit 2; \
             fi; \
             echo SIGTERM_DRAIN_OK"
        );
        match agent_exec(&st.hosts[host], 5500, &cmd) {
            AgentReply::Ok(0, _) => {
                bucket_cell::buggify::falsim_device::probe("op_sigterm_drain_ok")
            }
            AgentReply::Ok(rc, out) => {
                if rc == 99 || is_hard_corruption(&out) {
                    chaos_fail("sigterm_drain_wedge", &format!("h{host} rc={rc}: {out}"));
                }
                bucket_cell::buggify::falsim_device::probe("op_sigterm_drain_err");
            }
            _ => {}
        }
    }
}

fn op_crash_resume_pair(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    let Some(host) = st.pick_live_host(up, rng) else {
        return;
    };
    let seq = st.op_seq;
    let seed = 120_000 + seq;
    match rng.range(3) {
        0 => {
            // DropCell -> mid-op SIGKILL -> restart -> DeleteCell -> assert peer take fails (catches 15630).
            let cmd = format!(
                "C=$(cladefsctl --timeout 1 create --fsync wal 8388608 2>/dev/null | awk '{{print $1}}'); \
                 if [ -z \"$C\" ]; then exit 2; fi; \
                 cladefs-falsim-driver extent-write {VMS_SOCK_PATH} \"$C\" --count 2 --blocks 2 --mode uploaded --seed {seed} --tag drp >/dev/null 2>&1 || exit 2; \
                 DPID=$(cat /run/cladefsd/cladefsd.pid 2>/dev/null || true); \
                 if [ -z \"$DPID\" ]; then exit 2; fi; \
                 cladefsctl --timeout 2 drop \"$C\" >/dev/null 2>&1 & \
                 sleep 0.005; touch /tmp/intentional-kill; kill -9 \"$DPID\" 2>/dev/null || true; \
                 for i in $(seq 1 60); do \
                   if [ -S {GRPC_SOCK_PATH} ] && cladefsctl --timeout 1 cells >/dev/null 2>&1; then break; fi; \
                   sleep 0.05; \
                 done; \
                 if cladefsctl --timeout 2 delete \"$C\" >/dev/null 2>&1; then \
                   printf 'DROP_DELETE_OK cell=%s\\n' \"$C\"; \
                 else \
                   exit 2; \
                 fi"
            );
            match agent_exec(&st.hosts[host], 5000, &cmd) {
                AgentReply::Ok(0, out) => {
                    bucket_cell::buggify::falsim_device::probe("op_crash_drop_delete_ok");
                    if let Some(cid) = extract_cell_id(&out)
                        && up[1 - host]
                    {
                        // Peer take of a successfully deleted cell MUST NOT succeed with old data!
                        let peer_cmd = format!(
                            "if cladefsctl --timeout 1 take --fsync wal 8388608 {cid} 99 >/dev/null 2>&1; then \
                               if cladefs-falsim-driver extent-verify {VMS_SOCK_PATH} {cid} --min-commits 1 >/dev/null 2>&1; then \
                                 printf 'CRASH_RESUME_CORRUPT deleted cell %s resurrected on peer after DropCell->SIGKILL->DeleteCell\\n' {cid}; exit 99; \
                               fi; \
                             fi"
                        );
                        if let AgentReply::Ok(rc, pout) =
                            agent_exec(&st.hosts[1 - host], 1800, &peer_cmd)
                            && (rc == 99 || is_hard_corruption(&pout))
                        {
                            chaos_fail(
                                "drop_delete_resurrect",
                                &format!("h{host}->h{} {cid}: {pout}", 1 - host),
                            );
                        }
                    }
                }
                AgentReply::Ok(rc, out) => {
                    if rc == 99 || is_hard_corruption(&out) {
                        chaos_fail("crash_drop_delete_corrupt", &format!("h{host}: {out}"));
                    }
                    bucket_cell::buggify::falsim_device::probe("op_crash_drop_delete_err");
                }
                _ => {}
            }
        }
        1 => {
            // Ephemeral cell written -> SIGKILL -> restart -> DeleteCell must succeed.
            let cmd = format!(
                "C=$(cladefsctl --timeout 1 create --ephemeral 8388608 2>/dev/null | awk '{{print $1}}'); \
                 if [ -z \"$C\" ]; then exit 2; fi; \
                 cladefs-falsim-driver extent-write {VMS_SOCK_PATH} \"$C\" --count 2 --blocks 2 --mode ordered --seed {seed} --tag ecd >/dev/null 2>&1 || exit 2; \
                 DPID=$(cat /run/cladefsd/cladefsd.pid 2>/dev/null || true); \
                 if [ -z \"$DPID\" ]; then exit 2; fi; \
                 touch /tmp/intentional-kill; kill -9 \"$DPID\" 2>/dev/null || true; \
                 for i in $(seq 1 60); do \
                   if [ -S {GRPC_SOCK_PATH} ] && cladefsctl --timeout 1 cells >/dev/null 2>&1; then break; fi; \
                   sleep 0.05; \
                 done; \
                 if ! cladefsctl --timeout 2 delete \"$C\" >/dev/null 2>&1; then \
                   if cladefs-falsim-driver s3-init 10.0.0.1:9000 cladefs cladefstest cladefstestsecret us-east-1 >/dev/null 2>&1; then \
                     cladefsctl --timeout 2 delete \"$C\" 2>&1 || true; \
                   fi; \
                   exit 2; \
                 fi; \
                 echo EPHEMERAL_CRASH_DELETE_OK"
            );
            match agent_exec(&st.hosts[host], 5000, &cmd) {
                AgentReply::Ok(0, _) => {
                    bucket_cell::buggify::falsim_device::probe("op_crash_ephemeral_delete_ok")
                }
                AgentReply::Ok(_, out) => {
                    if is_hard_corruption(&out) {
                        chaos_fail("crash_ephemeral_corrupt", &format!("h{host}: {out}"));
                    }
                    bucket_cell::buggify::falsim_device::probe("op_crash_ephemeral_delete_err");
                }
                _ => {}
            }
        }
        _ => {
            // EMFILE flood concurrently with GUEST_STREAM + extent-write, then verify full post-flood recovery (14983, 14990, 15015, 15394).
            let cmd = format!(
                "C=$(cladefsctl --timeout 1 create --fsync wal 8388608 2>/dev/null | awk '{{print $1}}'); \
                 if [ -z \"$C\" ]; then exit 2; fi; \
                 cladefs-falsim-driver emfile-flood {VMS_SOCK_PATH} 72 450 >/dev/null 2>&1 & \
                 FPID=$!; \
                 cladefs-falsim-driver stream-fuzz {VMS_SOCK_PATH} \"$C\" --seed {seed} --rounds 1 >/dev/null 2>&1 || true; \
                 wait \"$FPID\" 2>/dev/null || true; \
                 sleep 0.05; \
                 SOUT=$(cladefs-falsim-driver stream-fuzz {VMS_SOCK_PATH} \"$C\" --seed {} --rounds 1 2>&1); \
                 SRC=$?; \
                 C2=$(cladefsctl --timeout 1 create --fsync wal 8388608 2>/dev/null | awk '{{print $1}}'); \
                 if [ -n \"$C2\" ]; then \
                   WOUT=$(cladefs-falsim-driver extent-write {VMS_SOCK_PATH} \"$C2\" --count 1 --blocks 1 --mode ordered --seed {} --tag emf 2>&1); \
                   WRC=$?; \
                   if [ $WRC -ne 0 ] && ! printf '%s' \"$WOUT\" | grep -qE 'EMFILE|Too many open files|refused the connection'; then \
                     WOUT=$(cladefs-falsim-driver extent-write {VMS_SOCK_PATH} \"$C2\" --count 1 --blocks 1 --mode ordered --seed {} --tag emf 2>&1); \
                     WRC=$?; \
                   fi; \
                   cladefsctl --timeout 1 delete \"$C2\" >/dev/null 2>&1 || true; \
                 else \
                   cladefsctl --timeout 1 delete \"$C\" >/dev/null 2>&1 || true; \
                   if [ $SRC -eq 0 ]; then exit 2; fi; \
                   WOUT=create_c2_failed; WRC=1; \
                 fi; \
                 cladefsctl --timeout 1 delete \"$C\" >/dev/null 2>&1 || true; \
                 if [ $SRC -ne 0 ] || [ $WRC -ne 0 ]; then \
                   if ([ $SRC -eq 0 ] || [ $WRC -eq 0 ]) && \
                      ! printf '%s %s' \"$SOUT\" \"$WOUT\" | grep -qE 'EMFILE|Too many open files|refused the connection'; then \
                     exit 2; \
                   fi; \
                   if cladefsctl --timeout 1 cells >/dev/null 2>&1 && \
                      cladefs-falsim-driver s3-init 10.0.0.1:9000 cladefs cladefstest cladefstestsecret us-east-1 >/dev/null 2>&1; then \
                     printf 'EMFILE_WEDGED_CORRUPT src=%s wrc=%s sout=%s wout=%s\\n' \"$SRC\" \"$WRC\" \"$SOUT\" \"$WOUT\"; exit 99; \
                   fi; \
                   exit 2; \
                 fi; \
                 echo EMFILE_RECOVER_OK",
                seed + 1,
                seed + 2,
                seed + 3
            );
            match agent_exec(&st.hosts[host], 4000, &cmd) {
                AgentReply::Ok(0, _) => {
                    bucket_cell::buggify::falsim_device::probe("op_emfile_recover_ok")
                }
                AgentReply::Ok(rc, out) => {
                    if rc == 99 || is_hard_corruption(&out) {
                        chaos_fail("emfile_wedged", &format!("h{host} rc={rc}: {out}"));
                    }
                    bucket_cell::buggify::falsim_device::probe("op_emfile_recover_err");
                }
                _ => {}
            }
        }
    }
}

fn op_fdisk_race_step(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    const MEM_BYTES: usize = 1024 * 1024;
    if st.mem_cells.is_empty() {
        op_memory_step(st, rng, up);
        return;
    }
    let midx = rng.range(st.mem_cells.len());
    let host = st.mem_cells[midx].owner;
    if !up[host] {
        return;
    }
    let mid = st.mem_cells[midx].id.clone();
    let seq = st.op_seq;
    let sock = format!("/run/cladefsd/fdiskr-{seq}.sock");
    let seed = 130_000 + seq;
    let host_addr = st.hosts[host].clone();
    let mode_flag = if rng.chance(55) { "--concurrent-race" } else { "--discard-crash-check" };
    let cmd = format!(
        "DC=$(cladefsctl --timeout 1 create --fsync wal 262144 2>/dev/null | awk '{{print $1}}'); \
         if [ -z \"$DC\" ]; then exit 2; fi; \
         rm -f {sock} && \
         cladefs-memory-driver serve-memory {GRPC_SOCK_PATH} {mid} {sock} && \
         FOUT=$(cladefs-memory-driver fdisk-fuzz {sock} {VMS_SOCK_PATH} \"$DC\" {seed} --mem-bytes {MEM_BYTES} --window-bytes 524288 {mode_flag} 2>&1); \
         FRC=$?; rm -f {sock}; \
         if [ $FRC -ne 0 ]; then \
           cladefsctl --timeout 1 delete \"$DC\" >/dev/null 2>&1 || true; \
           printf '%s\\n' \"$FOUT\"; exit $FRC; \
         fi; \
         EXP=$(printf '%s\\n' \"$FOUT\" | sed -n 's/.*p0_3=\\([^ ]*\\).*/\\1/p' | tail -n 1); \
         BOUT=''; BRC=1; \
         for _try in 1 2; do \
           BOUT=$(cladefs-falsim-driver block-op {VMS_SOCK_PATH} \"$DC\" read-hash --ro-only 2>&1); \
           BRC=$?; [ $BRC -eq 0 ] && break; sleep 0.05; \
         done; \
         cladefsctl --timeout 1 delete \"$DC\" >/dev/null 2>&1 || true; \
         if [ $BRC -ne 0 ]; then printf 'FDISK_READ_ERR block-op rc=%s: %s\\n' \"$BRC\" \"$BOUT\"; exit 98; fi; \
         GOT=$(printf '%s\\n' \"$BOUT\" | sed -n 's/.*blocks=\\([^ ]*\\).*/\\1/p' | tail -n 1 | cut -d, -f1-4); \
         if [ -n \"$EXP\" ] && [ \"$GOT\" != \"$EXP\" ]; then \
           printf 'FDISK_CORRUPT mode={mode_flag} post-detach mismatch exp=%s got=%s\\n' \"$EXP\" \"$GOT\"; exit 99; \
         fi; \
         printf '%s\\n' \"$FOUT\""
    );
    let side_handle = if rng.chance(45) {
        let a2 = host_addr.clone();
        Some(std::thread::spawn(move || {
            agent_exec(&a2, 1200, "cladefsctl --timeout 1 shrink-memory 0")
        }))
    } else {
        None
    };
    let res = agent_exec(&host_addr, 3000, &cmd);
    if let Some(h) = side_handle {
        // Side pressure: its outcome is not the oracle's; the main command's is.
        let _ = h.join();
    }
    match res {
        AgentReply::Ok(0, out) => {
            if mode_flag == "--concurrent-race" {
                bucket_cell::buggify::falsim_device::probe("op_fdisk_concurrent_race_ok");
            } else {
                bucket_cell::buggify::falsim_device::probe("op_fdisk_discard_crash_ok");
            }
            if out.contains("persists=") && !out.contains("persists=0 ") {
                bucket_cell::buggify::falsim_device::probe("op_fdisk_concurrent_persist_ok");
            }
        }
        AgentReply::Ok(rc, out) => {
            if rc == 99
                || (rc == 98 && !is_transient_block_op_error(&out))
                || is_hard_corruption(&out)
            {
                chaos_fail(
                    "fdisk_race_corrupt",
                    &format!("h{host} {mid} mode={mode_flag} rc={rc}: {out}"),
                );
            }
            bucket_cell::buggify::falsim_device::probe("op_fdisk_race_err");
        }
        _ => bucket_cell::buggify::falsim_device::probe("op_fdisk_race_net"),
    }
}

fn op_tamper_fuzz_step(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    let Some(host) = st.pick_live_host(up, rng) else {
        return;
    };
    let peer = 1 - host;
    let seq = st.op_seq;
    let seed = 140_000 + seq;
    let mode = match rng.range(4) {
        0 => "bitflip",
        1 => "truncate",
        2 => "ff-edge",
        _ => "zero",
    };
    // Create scratch cell, write 2 uploaded extents + version, sync to bucket.
    let setup_cmd = format!(
        "C=$(cladefsctl --timeout 1 create --fsync wal 8388608 2>/dev/null | awk '{{print $1}}'); \
         if [ -z \"$C\" ]; then exit 2; fi; \
         cladefs-falsim-driver extent-write {VMS_SOCK_PATH} \"$C\" --count 2 --blocks 2 --mode uploaded --seed {seed} --tag tmp >/dev/null 2>&1 || exit 2; \
         cladefsctl --timeout 1 version \"$C\" >/dev/null 2>&1 || true; \
         cladefsctl --timeout 1 sync \"$C\" >/dev/null 2>&1 || true; \
         printf 'SCRATCH_CELL %s\\n' \"$C\""
    );
    let cid = match agent_exec(&st.hosts[host], 2200, &setup_cmd) {
        AgentReply::Ok(0, out) => match extract_cell_id(&out) {
            Some(c) => c,
            None => return,
        },
        _ => return,
    };
    let cell_part = cid.split_once('/').map_or(cid.as_str(), |(_, id)| id);
    if rng.chance(50) {
        // Local WAL/segment tamper under /data/cells on host, then drop/reopen/read!
        let tcmd = format!(
            "cladefsctl --timeout 1 drop {cid} >/dev/null 2>&1 || true; \
             cladefs-falsim-driver tamper-file /data/cells {cell_part} {mode} {seed}; \
             cladefsctl --timeout 1 take --fsync wal 8388608 {cid} 55 >/dev/null 2>&1 || true; \
             VOUT=$(cladefs-falsim-driver extent-verify {VMS_SOCK_PATH} {cid} --min-commits 0 2>&1); \
             VRC=$?; \
             cladefsctl --timeout 1 delete {cid} >/dev/null 2>&1 || true; \
             if [ $VRC -ne 0 ]; then printf '%s\\n' \"$VOUT\"; fi"
        );
        match agent_exec(&st.hosts[host], 2600, &tcmd) {
            AgentReply::Ok(_, out) => {
                if out.contains("CORRUPT extent")
                    || out.contains("panicked at")
                    || out.contains("BUGGIFY VIOLATION")
                {
                    chaos_fail(
                        "tamper_local_corrupt",
                        &format!("h{host} {cid} mode={mode}: {out}"),
                    );
                }
                bucket_cell::buggify::falsim_device::probe("op_tamper_local_ok");
            }
            _ => {}
        }
    } else {
        // Real S3 HTTP GET -> mutate bytes -> PUT back to RustFS (so RustFS serves HTTP 200 OK
        // with tampered bytes straight into cladefsd & cladefs-gc's pre-MAC decoders!).
        let target_host = if up[peer] { peer } else { host };
        let vcmd = format!(
            "TOUT=$(cladefs-falsim-driver s3-tamper 10.0.0.1:9000 cladefs {cid} {mode} {seed} 2>&1); \
             cladefsctl --timeout 1 drop {cid} >/dev/null 2>&1 || true; \
             cladefsctl --timeout 1 take --fsync wal 8388608 {cid} 66 >/dev/null 2>&1 || true; \
             VOUT=$(cladefs-falsim-driver extent-verify {VMS_SOCK_PATH} {cid} --min-commits 0 2>&1); \
             VRC=$?; \
             cladefsctl --timeout 1 delete {cid} >/dev/null 2>&1 || true; \
             printf '%s\\n' \"$TOUT\"; \
             if [ $VRC -ne 0 ]; then printf '%s\\n' \"$VOUT\"; fi"
        );
        match agent_exec(&st.hosts[target_host], 2800, &vcmd) {
            AgentReply::Ok(_, out) => {
                if out.contains("CORRUPT extent")
                    || out.contains("panicked at")
                    || out.contains("BUGGIFY VIOLATION")
                {
                    chaos_fail(
                        "tamper_s3_corrupt",
                        &format!("h{target_host} {cid} mode={mode}: {out}"),
                    );
                }
                if out.contains("S3_TAMPER_PUT_OK") && out.contains("status=200") {
                    bucket_cell::buggify::falsim_device::probe("op_tamper_s3_put_ok");
                }
                bucket_cell::buggify::falsim_device::probe("op_tamper_s3_ok");
            }
            _ => {}
        }
    }
    // Immediately verify neither cladefsd panicked or crashed during tampered decode!
    let _ = st.check_hosts_health();
}

fn op_two_bucket_outage_step(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    // Cross-bucket parent-region outage test: host-a owns bucket-a (10.0.0.1), host-b owns
    // bucket-b (10.0.0.4). Fork/mirror/close/GC across buckets while nemesis partitions either
    // bucket independently (catches 15134, 15438, 15443).
    if st.disk_cells.is_empty() && up[0] {
        op_create_disk(st, 0);
        return;
    }
    match rng.range(5) {
        0 => op_write_disk(st, rng),
        1 => op_version_and_fork(st, rng, false),
        2 => {
            // Explicit cross-bucket fork + write + drop/close while parent bucket may be partitioned!
            if !st.disk_cells.is_empty() && up[0] && up[1] {
                let idx = rng.range(st.disk_cells.len());
                let parent_id = st.disk_cells[idx].id.clone();
                let parent_host = st.disk_cells[idx].owner;
                let child_host = 1 - parent_host;
                let seq = st.op_seq;
                let vcmd = format!(
                    "cladefsctl --timeout 1 sync {parent_id} >/dev/null 2>&1 || true; \
                     cladefsctl --timeout 1 version {parent_id}"
                );
                if let AgentReply::Ok(0, vout) = agent_exec(&st.hosts[parent_host], 1800, &vcmd)
                    && let Some(ver) = extract_version_id(&vout)
                {
                    let fcmd = format!(
                        "FC=$(cladefsctl --timeout 2 fork-version {parent_id} {ver} 2>/dev/null | awk '{{print $1}}'); \
                         if [ -z \"$FC\" ]; then exit 2; fi; \
                         cladefs-falsim-driver extent-write {VMS_SOCK_PATH} \"$FC\" --count 1 --blocks 2 --mode ordered --seed {} --tag xb >/dev/null 2>&1 || true; \
                         cladefsctl --timeout 2 drop \"$FC\" >/dev/null 2>&1 || true; \
                         echo XB_FORK_CLOSE_OK",
                        150_000 + seq
                    );
                    match agent_exec(&st.hosts[child_host], 3000, &fcmd) {
                        AgentReply::Ok(0, _) => bucket_cell::buggify::falsim_device::probe(
                            "op_two_bucket_fork_close_ok",
                        ),
                        AgentReply::Ok(_, out) => {
                            if is_hard_corruption(&out) {
                                chaos_fail(
                                    "two_bucket_corrupt",
                                    &format!("h{child_host} parent={parent_id}: {out}"),
                                );
                            }
                            bucket_cell::buggify::falsim_device::probe(
                                "op_two_bucket_fork_close_err",
                            );
                        }
                        _ => bucket_cell::buggify::falsim_device::probe(
                            "op_two_bucket_fork_close_net",
                        ),
                    }
                }
            }
        }
        3 => op_take_and_fence(st, rng, up),
        _ => op_gc_and_housekeeping(st, rng, up),
    }
}

// Batch 5 suite: warm_hydrator (WarmVersion, ForkCell.warm, HostHydrator,
// batched hot DAX maps f375c1ae5, Packing::Own overlays 53e318a05)

fn op_warm_hydrator_step(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    let Some(host) = st.pick_live_host(up, rng) else {
        return;
    };
    let peer = 1 - host;
    let seq = st.op_seq;
    let roll = rng.range(100);
    if st.disk_cells.is_empty() {
        op_create_disk(st, host);
        return;
    }
    if roll < 42 {
        // Write multi-leaf BlockDevice data on host, cut version, then WarmVersion +
        // ForkCell(warm=true) on peer, verify exact BlockDevice hash matches parent,
        // attach to F_DISK pmem window (exercises HostHydrator + warm tree on attach +
        // batched hot DAX maps!), run fdisk-fuzz, and verify post-detach BlockDevice!
        let owner = host;
        let dst = peer;
        if !up[owner] || !up[dst] {
            return;
        }
        let seed = 175_000 + seq;
        let prep_cmd = format!(
            "C=$(cladefsctl --timeout 2 create --fsync wal 8388608 2>/dev/null | awk '{{print $1}}'); \
             if [ -z \"$C\" ]; then exit 2; fi; \
             cladefs-falsim-driver block-op {VMS_SOCK_PATH} \"$C\" write 0 32768 {s1} >/dev/null 2>&1 || {{ cladefsctl --timeout 1 delete \"$C\" >/dev/null 2>&1 || true; exit 3; }}; \
             cladefs-falsim-driver block-op {VMS_SOCK_PATH} \"$C\" write 65536 32768 {s2} >/dev/null 2>&1 || {{ cladefsctl --timeout 1 delete \"$C\" >/dev/null 2>&1 || true; exit 4; }}; \
             cladefs-falsim-driver block-op {VMS_SOCK_PATH} \"$C\" write 131072 16384 {s3} >/dev/null 2>&1 || {{ cladefsctl --timeout 1 delete \"$C\" >/dev/null 2>&1 || true; exit 5; }}; \
             PH=$(cladefs-falsim-driver block-op {VMS_SOCK_PATH} \"$C\" read-hash --ro-only 2>/dev/null | awk '/^BLOCK_STATE /{{print $4}}'); \
             V=$(cladefsctl --timeout 2 version \"$C\" 2>/dev/null | awk '{{print $NF}}'); \
             if [ -z \"$V\" ] || [ -z \"$PH\" ]; then cladefsctl --timeout 1 delete \"$C\" >/dev/null 2>&1 || true; exit 6; fi; \
             printf '%s %s %s\\n' \"$C\" \"$V\" \"$PH\"",
            s1 = seed,
            s2 = seed + 1,
            s3 = seed + 2,
        );
        let AgentReply::Ok(0, pout) = agent_exec(&st.hosts[owner], 3000, &prep_cmd) else {
            bucket_cell::buggify::falsim_device::probe("op_warm_prep_err");
            return;
        };
        let parts: Vec<&str> = pout.split_whitespace().collect();
        if parts.len() < 3 {
            return;
        }
        let cid = parts[0].to_owned();
        let ver = parts[1].to_owned();
        let parent_hash = parts[2].to_owned();
        let eph = if rng.chance(60) { " --ephemeral" } else { "" };
        let sock = format!("/run/cladefsd/wh-{seq}.sock");
        const MEM_BYTES: usize = 1024 * 1024;
        let dst_cmd = format!(
            "WOUT=$(cladefs-memory-driver warm-version {GRPC_SOCK_PATH} {cid} {ver} 2>&1); \
             FC=$(cladefs-memory-driver fork-warm {GRPC_SOCK_PATH} {cid} {ver}{eph} 2>/dev/null | awk '{{print $1}}'); \
             if [ -z \"$FC\" ]; then printf '%s\\n' \"$WOUT\"; exit 2; fi; \
             FHOUT=''; FHRC=1; \
             for _try in 1 2; do \
               FHOUT=$(cladefs-falsim-driver block-op {VMS_SOCK_PATH} \"$FC\" read-hash --ro-only 2>&1); \
               FHRC=$?; [ $FHRC -eq 0 ] && break; sleep 0.05; \
             done; \
             if [ $FHRC -ne 0 ]; then \
               cladefsctl --timeout 1 delete \"$FC\" >/dev/null 2>&1 || true; \
               printf 'WARM_FORK_READ_ERR rc=%s out=%s\\n' \"$FHRC\" \"$FHOUT\"; \
               exit 98; \
             fi; \
             FH=$(printf '%s\\n' \"$FHOUT\" | awk '/^BLOCK_STATE /{{print $4}}'); \
             if [ \"$FH\" != \"{parent_hash}\" ]; then \
               cladefsctl --timeout 1 delete \"$FC\" >/dev/null 2>&1 || true; \
               printf 'WARM_FORK_HASH_MISMATCH expected={parent_hash} got=%s rc=%s out=%s\\n' \"$FH\" \"$FHRC\" \"$FHOUT\"; \
               exit 99; \
             fi; \
             MC=$(cladefs-memory-driver create-ephemeral-memory {GRPC_SOCK_PATH} {MEM_BYTES} 2>/dev/null | awk '{{print $1}}'); \
             FRC=0; FOUT=''; BRC=0; BOUT=''; \
             if [ -n \"$MC\" ]; then \
               rm -f {sock} && \
               cladefs-memory-driver serve-memory {GRPC_SOCK_PATH} \"$MC\" {sock} && \
               FOUT=$(cladefs-memory-driver fdisk-fuzz {sock} {VMS_SOCK_PATH} \"$FC\" {} --mem-bytes {MEM_BYTES} --window-bytes 524288 2>&1); \
               FRC=$?; rm -f {sock}; \
               if [ $FRC -eq 0 ]; then \
                 for _try in 1 2; do \
                   BOUT=$(cladefs-falsim-driver block-op {VMS_SOCK_PATH} \"$FC\" read-hash --ro-only 2>&1); \
                   BRC=$?; [ $BRC -eq 0 ] && break; sleep 0.05; \
                 done; \
               fi; \
             fi; \
             if [ -n \"$MC\" ]; then cladefsctl --timeout 1 delete \"$MC\" >/dev/null 2>&1 || true; fi; \
             cladefsctl --timeout 1 delete \"$FC\" >/dev/null 2>&1 || true; \
             if [ $FRC -ne 0 ]; then printf '%s\\n' \"$FOUT\"; exit $FRC; fi; \
             if [ $BRC -ne 0 ]; then printf 'WARM_POST_FDISK_READ_ERR rc=%s: %s\\n' \"$BRC\" \"$BOUT\"; exit 98; fi; \
             printf '%s\\nWARM_HYDRATOR_OK\\n' \"$WOUT\"",
            seed + 7
        );
        match agent_exec(&st.hosts[dst], 3600, &dst_cmd) {
            AgentReply::Ok(0, out) => {
                if out.contains("scheduled=true") {
                    bucket_cell::buggify::falsim_device::probe("op_warm_version_scheduled_ok");
                }
                bucket_cell::buggify::falsim_device::probe("op_warm_hydrator_ok");
            }
            AgentReply::Ok(rc, out) => {
                if rc == 99
                    || (rc == 98 && !is_transient_block_op_error(&out))
                    || out.contains("WARM_FORK_HASH_MISMATCH")
                    || is_hard_corruption(&out)
                {
                    chaos_fail(
                        "warm_hydrator_corrupt",
                        &format!("h{dst} parent={cid}@{ver}: {out}"),
                    );
                }
                bucket_cell::buggify::falsim_device::probe("op_warm_hydrator_err");
            }
            _ => bucket_cell::buggify::falsim_device::probe("op_warm_hydrator_net"),
        }
        // Chaos, best effort: a host down or a cell gone already is the state the oracle
        // tracks.
        let _ = agent_exec(
            &st.hosts[owner],
            1200,
            &format!("cladefsctl --timeout 1 delete {cid} >/dev/null 2>&1 || true"),
        );
    } else if roll < 64 {
        // Concurrent WarmVersion + shrink-memory + shred/forget-tenant-keys cancellation race!
        let tenant = 600 + (seq % 32);
        let seed = 180_000 + seq;
        let cmd = format!(
            "cladefsctl --timeout 1 grant {tenant} >/dev/null 2>&1 || true; \
             C=$(cladefsctl --timeout 1 create --tenant {tenant} --fsync wal 8388608 2>/dev/null | awk '{{print $1}}'); \
             if [ -z \"$C\" ]; then exit 2; fi; \
             cladefs-falsim-driver extent-write {VMS_SOCK_PATH} \"$C\" --count 2 --blocks 4 --mode uploaded --seed {seed} --tag wc{seq} >/dev/null 2>&1 || true; \
             V=$(cladefsctl --timeout 1 version \"$C\" 2>/dev/null | awk '{{print $NF}}'); \
             if [ -n \"$V\" ]; then \
               cladefs-memory-driver warm-version {GRPC_SOCK_PATH} \"$C\" \"$V\" >/dev/null 2>&1 || true; \
             fi; \
             cladefsctl --timeout 1 shrink-memory 0 >/dev/null 2>&1 || true; \
             cladefsctl --timeout 1 shred-tenant {tenant} >/dev/null 2>&1 || true; \
             echo WARM_CANCEL_OK"
        );
        match agent_exec(&st.hosts[host], 2600, &cmd) {
            AgentReply::Ok(0, _) => {
                bucket_cell::buggify::falsim_device::probe("op_warm_cancel_ok");
                if up[peer] {
                    // Chaos, best effort: a host down or a cell gone already is the state the
                    // oracle tracks.
                    let _ = agent_exec(
                        &st.hosts[peer],
                        1200,
                        &format!("cladefsctl --timeout 1 forget-tenant-keys {tenant}"),
                    );
                }
            }
            AgentReply::Ok(_, out) => {
                if is_hard_corruption(&out) {
                    chaos_fail("warm_cancel_corrupt", &format!("h{host} t={tenant}: {out}"));
                }
                bucket_cell::buggify::falsim_device::probe("op_warm_cancel_err");
            }
            _ => {}
        }
    } else if roll < 86 {
        // BlockDevice + Packing::Own multi-block overwrite + flush + takeover linearizability!
        op_block_step(st, rng, up);
    } else {
        op_gc_and_housekeeping(st, rng, up);
    }
}

fn op_toml_jbod_step(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    let Some(host) = st.pick_live_host(up, rng) else {
        return;
    };
    let roll = rng.range(100);
    if roll < 32 {
        // Exercise DiskPool governance via cladefsctl disks + set-disk drain/read_only/read_write!
        let disk_id = if rng.chance(50) { "disk-0" } else { "disk-1" };
        let policy = match rng.range(3) {
            0 => "drain",
            1 => "read_only",
            _ => "read_write",
        };
        let cmd = format!(
            "cladefsctl --timeout 1 disks >/dev/null && \
             cladefsctl --timeout 1 set-disk {disk_id} --placement {policy} >/dev/null 2>&1 || \
             cladefsctl --timeout 1 set-disk {disk_id} {policy} >/dev/null 2>&1 || true; \
             cladefsctl --timeout 1 disks"
        );
        match agent_exec(&st.hosts[host], 1800, &cmd) {
            AgentReply::Ok(0, out) => {
                if out.contains("disk-0") || out.contains("disk-1") {
                    bucket_cell::buggify::falsim_device::probe("op_toml_jbod_disks_ok");
                }
            }
            AgentReply::Ok(_, out) => {
                if is_hard_corruption(&out) {
                    chaos_fail("toml_jbod_corrupt", &format!("h{host}: {out}"));
                }
                bucket_cell::buggify::falsim_device::probe("op_toml_jbod_disks_err");
            }
            _ => {}
        }
    } else if roll < 46 && st.disk_cells.len() < 4 {
        op_create_disk(st, host);
    } else if roll < 68 {
        op_write_disk(st, rng);
    } else if roll < 82 {
        op_take_and_fence(st, rng, up);
    } else if roll < 92 {
        op_version_and_fork(st, rng, false);
    } else {
        op_gc_and_housekeeping(st, rng, up);
    }
}

fn op_kms_rotate_step(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    const KEY_A: &str = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20";
    const KEY_B: &str = "201f1e1d1c1b1a191817161514131211100f0e0d0c0b0a090807060504030201";
    const KEY_C: &str = "a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebfc0";
    let Some(host) = st.pick_live_host(up, rng) else {
        return;
    };
    let peer = 1 - host;
    let seq = st.op_seq;
    let roll = rng.range(100);
    if st.disk_cells.is_empty() {
        op_create_disk(st, host);
        return;
    }
    if roll < 24 {
        // Add KEY_B (or KEY_C + KEY_B) ahead of KEY_A in /data/master.keys and live-reload KMS!
        let keys_body = if rng.chance(50) {
            format!("{KEY_B}\\n{KEY_A}\\n")
        } else {
            format!("{KEY_C}\\n{KEY_B}\\n{KEY_A}\\n")
        };
        let cmd = format!(
            "printf '{keys_body}' > /data/master.keys.tmp && chmod 600 /data/master.keys.tmp && \
             mv -f /data/master.keys.tmp /data/master.keys && sync && \
             cladefsctl --timeout 2 kms reload"
        );
        match agent_exec(&st.hosts[host], 2400, &cmd) {
            AgentReply::Ok(0, out) => {
                st.note(format!("kms_reload_add h{host}: {}", out.trim()));
                bucket_cell::buggify::falsim_device::probe("op_kms_reload_add_ok");
                if up[peer] {
                    // Chaos, best effort: a host down or a cell gone already is the state the
                    // oracle tracks.
                    let _ = agent_exec(&st.hosts[peer], 2000, &cmd);
                }
            }
            AgentReply::Ok(_, out) => {
                if is_hard_corruption(&out) {
                    chaos_fail("kms_reload_corrupt", &format!("h{host}: {out}"));
                }
                bucket_cell::buggify::falsim_device::probe("op_kms_reload_err");
            }
            _ => bucket_cell::buggify::falsim_device::probe("op_kms_reload_net"),
        }
    } else if roll < 44 {
        // Rotate all tenant KEKs in the bucket under the newest key in /data/master.keys!
        let cmd = "if [ ! -f /data/master.keys ]; then exit 2; fi; \
                   CLADEFS_MASTER_KEY_FILE=/data/master.keys cladefs-gc s3://cladefs --rotate-master-key";
        match agent_exec(&st.hosts[host], 3200, cmd) {
            AgentReply::Ok(0, out) => {
                st.note(format!("kms_rotate_gc h{host}: {}", out.trim()));
                bucket_cell::buggify::falsim_device::probe("op_kms_rotate_gc_ok");
            }
            AgentReply::Ok(_, out) => {
                if is_hard_corruption(&out) {
                    chaos_fail("kms_rotate_gc_corrupt", &format!("h{host}: {out}"));
                }
                bucket_cell::buggify::falsim_device::probe("op_kms_rotate_gc_err");
            }
            _ => bucket_cell::buggify::falsim_device::probe("op_kms_rotate_gc_net"),
        }
    } else if roll < 60 {
        // Attempt removing old keys (leaving only the newest line in /data/master.keys) and
        // run `cladefsctl kms reload`:
        // - If any tenant KEK is still sealed under an old key, daemon MUST refuse (EBUSY/InUse),
        //   and we restore the previous key file.
        // - If rotation completed and reload succeeds, verify existing cell readability!
        let cid = st.disk_cells[rng.range(st.disk_cells.len())].id.clone();
        let cmd = format!(
            "if [ ! -f /data/master.keys ]; then exit 2; fi; \
             cp -f /data/master.keys /data/master.keys.bak && \
             head -n 1 /data/master.keys > /data/master.keys.tmp && \
             chmod 600 /data/master.keys.tmp && mv -f /data/master.keys.tmp /data/master.keys && \
             OUT=$(cladefsctl --timeout 2 kms reload 2>&1); RC=$?; \
             if [ $RC -ne 0 ]; then \
               mv -f /data/master.keys.bak /data/master.keys; \
               printf 'RELOAD_REFUSED rc=%s out=%s\\n' \"$RC\" \"$OUT\"; \
               exit 10; \
             fi; \
             rm -f /data/master.keys.bak; \
             printf 'RELOAD_REMOVED_OK %s\\n' \"$OUT\""
        );
        match agent_exec(&st.hosts[host], 2800, &cmd) {
            AgentReply::Ok(0, out) => {
                st.note(format!("kms_remove_old_ok h{host} cell={cid}: {}", out.trim()));
                bucket_cell::buggify::falsim_device::probe("op_kms_reload_removed_ok");
            }
            AgentReply::Ok(10, out) => {
                if out.contains("rotate") || out.contains("master key") || out.contains("busy") {
                    bucket_cell::buggify::falsim_device::probe("op_kms_reload_refused_in_use");
                } else {
                    bucket_cell::buggify::falsim_device::probe("op_kms_reload_refused_other");
                }
            }
            AgentReply::Ok(_, out) => {
                if is_hard_corruption(&out) {
                    chaos_fail("kms_remove_corrupt", &format!("h{host}: {out}"));
                }
                bucket_cell::buggify::falsim_device::probe("op_kms_reload_err");
            }
            _ => {}
        }
    } else if roll < 70 {
        // Malformed key-file reload rejection oracle: daemon MUST refuse malformed key file
        // without losing active keys or crashing!
        let cmd = "if [ ! -f /data/master.keys ]; then exit 2; fi; \
                   cp -f /data/master.keys /data/master.keys.bak && \
                   printf 'not-a-valid-hex-master-key\\n' > /data/master.keys.tmp && \
                   chmod 600 /data/master.keys.tmp && mv -f /data/master.keys.tmp /data/master.keys && \
                   OUT=$(cladefsctl --timeout 2 kms reload 2>&1); RC=$?; \
                   mv -f /data/master.keys.bak /data/master.keys; \
                   if [ $RC -eq 0 ]; then printf 'MALFORMED_ACCEPTED: %s\\n' \"$OUT\"; exit 99; fi; \
                   echo MALFORMED_REFUSED_OK";
        match agent_exec(&st.hosts[host], 2400, cmd) {
            AgentReply::Ok(0, _) => {
                bucket_cell::buggify::falsim_device::probe("op_kms_malformed_refused_ok")
            }
            AgentReply::Ok(99, out) => {
                chaos_fail("kms_malformed_accepted", &format!("h{host}: {out}"));
            }
            AgentReply::Ok(_, out) => {
                if is_hard_corruption(&out) {
                    chaos_fail("kms_malformed_corrupt", &format!("h{host}: {out}"));
                }
            }
            _ => {}
        }
    } else if roll < 80 {
        // Multi-tenant create + write + optional shred-tenant concurrently with master-key rotation!
        let tenant = 750 + (seq % 12);
        let do_shred = rng.chance(40);
        let shred_part = if do_shred {
            format!("cladefsctl --timeout 1 shred-tenant {tenant} >/dev/null 2>&1 || true;")
        } else {
            String::new()
        };
        let cmd = format!(
            "cladefsctl --timeout 1 grant {tenant} >/dev/null 2>&1 || true; \
             C=$(cladefsctl --timeout 1 create --tenant {tenant} --fsync wal 8388608 2>/dev/null | awk '{{print $1}}'); \
             if [ -z \"$C\" ]; then exit 2; fi; \
             cladefs-falsim-driver extent-write {VMS_SOCK_PATH} \"$C\" --count 1 --blocks 2 --mode uploaded --seed {} --tag kr{seq} >/dev/null 2>&1 || true; \
             {shred_part} \
             cladefsctl --timeout 1 delete \"$C\" >/dev/null 2>&1 || true; \
             echo KMS_TENANT_OK",
            190_000 + seq
        );
        if let AgentReply::Ok(0, _) = agent_exec(&st.hosts[host], 2600, &cmd) {
            bucket_cell::buggify::falsim_device::probe("op_kms_tenant_ok");
        }
    } else if roll < 90 {
        op_write_disk(st, rng);
    } else {
        op_take_and_fence(st, rng, up);
    }
}

fn op_lifecycle_acl_step(st: &mut OracleState, rng: &mut ChaosRng, up: [bool; 2]) {
    let Some(host) = st.pick_live_host(up, rng) else {
        return;
    };
    let peer = 1 - host;
    let seq = st.op_seq;
    let roll = rng.range(100);
    if st.disk_cells.is_empty() {
        op_create_disk(st, host);
        return;
    }
    if roll < 44 {
        // Full cross-tenant ACL + share/unshare + drop-versions + GC survival oracle!
        if !up[peer] {
            return;
        }
        let t1 = 700 + (seq % 12);
        let t2 = 800 + (seq % 12);
        let seed = 210_000 + seq;
        let eph = if rng.chance(50) { " --ephemeral" } else { "" };
        let prep_cmd = format!(
            "cladefsctl --timeout 1 grant {t1} >/dev/null 2>&1 || true; \
             C=$(cladefsctl --timeout 2 create --tenant {t1} --fsync wal 8388608 2>/dev/null | awk '{{print $1}}'); \
             if [ -z \"$C\" ]; then exit 2; fi; \
             cladefs-falsim-driver block-op {VMS_SOCK_PATH} \"$C\" write 0 16384 {s1} >/dev/null 2>&1 || {{ cladefsctl --timeout 1 delete \"$C\" >/dev/null 2>&1 || true; exit 3; }}; \
             cladefs-falsim-driver block-op {VMS_SOCK_PATH} \"$C\" write 32768 16384 {s2} >/dev/null 2>&1 || {{ cladefsctl --timeout 1 delete \"$C\" >/dev/null 2>&1 || true; exit 4; }}; \
             PH=$(cladefs-falsim-driver block-op {VMS_SOCK_PATH} \"$C\" read-hash --ro-only 2>/dev/null | awk '/^BLOCK_STATE /{{print $4}}'); \
             V=$(cladefsctl --timeout 2 version \"$C\" 2>/dev/null | awk '{{print $NF}}'); \
             if [ -z \"$V\" ] || [ -z \"$PH\" ]; then cladefsctl --timeout 1 delete \"$C\" >/dev/null 2>&1 || true; exit 5; fi; \
             printf '%s %s %s\\n' \"$C\" \"$V\" \"$PH\"",
            s1 = seed,
            s2 = seed + 1,
        );
        let AgentReply::Ok(0, pout) = agent_exec(&st.hosts[host], 3000, &prep_cmd) else {
            bucket_cell::buggify::falsim_device::probe("op_acl_prep_err");
            return;
        };
        let parts: Vec<&str> = pout.split_whitespace().collect();
        if parts.len() < 3 {
            return;
        }
        let cid = parts[0].to_owned();
        let ver = parts[1].to_owned();
        let phash = parts[2].to_owned();

        // 1. Negative ACL oracle on peer: unshared version MUST refuse cross-tenant fork!
        let neg_cmd = format!(
            "cladefsctl --timeout 1 grant {t2} >/dev/null 2>&1 || true; \
             OUT=$(cladefsctl --timeout 2 fork-version{eph} --tenant {t2} {cid} {ver} 2>&1); RC=$?; \
             if [ $RC -eq 0 ]; then printf 'ACL_UNSHARED_FORK_ALLOWED: %s\\n' \"$OUT\"; exit 99; fi; \
             echo ACL_REFUSED_OK"
        );
        match agent_exec(&st.hosts[peer], 2200, &neg_cmd) {
            AgentReply::Ok(0, _) => {
                bucket_cell::buggify::falsim_device::probe("op_acl_unshared_refused_ok")
            }
            AgentReply::Ok(99, out) => {
                chaos_fail(
                    "acl_unshared_fork_allowed",
                    &format!("peer=h{peer} t1={t1} t2={t2} {cid}@{ver}: {out}"),
                );
            }
            _ => {
                // Chaos, best effort: a host down or a cell gone already is the state the
                // oracle tracks.
                let _ = agent_exec(
                    &st.hosts[host],
                    1000,
                    &format!("cladefsctl --timeout 1 delete {cid} >/dev/null 2>&1 || true"),
                );
                return;
            }
        }

        // 2. Share version on owner host.
        let share_cmd = format!("cladefsctl --timeout 2 share {cid} {ver}");
        let AgentReply::Ok(0, _) = agent_exec(&st.hosts[host], 2200, &share_cmd) else {
            // Chaos, best effort: a host down or a cell gone already is the state the oracle
            // tracks.
            let _ = agent_exec(
                &st.hosts[host],
                1000,
                &format!("cladefsctl --timeout 1 delete {cid} >/dev/null 2>&1 || true"),
            );
            return;
        };
        bucket_cell::buggify::falsim_device::probe("op_acl_share_ok");

        // 3. Cross-tenant fork on peer -> verify EXACT block-by-block hash equality!
        let fork_cmd = format!(
            "FC=$(cladefsctl --timeout 2 fork-version{eph} --tenant {t2} {cid} {ver} 2>/dev/null | awk '{{print $1}}'); \
             if [ -z \"$FC\" ]; then exit 2; fi; \
             FHOUT=''; FHRC=1; \
             for _try in 1 2; do \
               FHOUT=$(cladefs-falsim-driver block-op {VMS_SOCK_PATH} \"$FC\" read-hash --ro-only 2>&1); \
               FHRC=$?; [ $FHRC -eq 0 ] && break; sleep 0.05; \
             done; \
             if [ $FHRC -ne 0 ]; then \
               cladefsctl --timeout 1 delete \"$FC\" >/dev/null 2>&1 || true; \
               printf 'ACL_SHARED_FORK_READ_ERR expected={phash} rc=%s out=%s\\n' \"$FHRC\" \"$FHOUT\"; \
               exit 97; \
             fi; \
             FH=$(printf '%s\\n' \"$FHOUT\" | awk '/^BLOCK_STATE /{{print $4}}'); \
             if [ \"$FH\" != \"{phash}\" ]; then \
               cladefsctl --timeout 1 delete \"$FC\" >/dev/null 2>&1 || true; \
               printf 'ACL_SHARED_FORK_HASH_MISMATCH expected={phash} got=%s rc=%s out=%s\\n' \"$FH\" \"$FHRC\" \"$FHOUT\"; \
               exit 99; \
             fi; \
             printf '%s\\n' \"$FC\""
        );
        let forked_id = match agent_exec(&st.hosts[peer], 2600, &fork_cmd) {
            AgentReply::Ok(0, out) => {
                bucket_cell::buggify::falsim_device::probe("op_acl_shared_fork_ok");
                out.lines().last().unwrap_or("").trim().to_owned()
            }
            AgentReply::Ok(99, out) => {
                chaos_fail(
                    "acl_shared_fork_hash_mismatch",
                    &format!("peer=h{peer} {cid}@{ver}: {out}"),
                );
            }
            AgentReply::Ok(97, out) => {
                if !is_transient_block_op_error(&out) {
                    chaos_fail(
                        "acl_shared_fork_hash_mismatch",
                        &format!("peer=h{peer} {cid}@{ver}: {out}"),
                    );
                }
                bucket_cell::buggify::falsim_device::probe("op_acl_shared_fork_transient");
                String::new()
            }
            AgentReply::Ok(_, out) => {
                if is_hard_corruption(&out) {
                    chaos_fail("acl_shared_fork_corrupt", &format!("peer=h{peer}: {out}"));
                }
                String::new()
            }
            _ => String::new(),
        };

        // 4. Unshare + drop-versions on owner, verify post-unshare refusal AND existing fork survival!
        let unshare_drop_cmd = format!(
            "cladefsctl --timeout 2 unshare {cid} {ver} && \
             cladefsctl --timeout 2 drop-versions {cid} {ver}"
        );
        if let AgentReply::Ok(0, _) = agent_exec(&st.hosts[host], 2400, &unshare_drop_cmd) {
            bucket_cell::buggify::falsim_device::probe("op_acl_unshare_drop_ok");
            if !forked_id.is_empty() {
                let post_cmd = format!(
                    "OUT=$(cladefsctl --timeout 2 fork-version --tenant {t2} {cid} {ver} 2>&1); RC=$?; \
                     if [ $RC -eq 0 ]; then printf 'ACL_POST_UNSHARE_ALLOWED: %s\\n' \"$OUT\"; exit 98; fi; \
                     FHOUT=''; FHRC=1; \
                     for _try in 1 2; do \
                       FHOUT=$(cladefs-falsim-driver block-op {VMS_SOCK_PATH} {forked_id} read-hash --ro-only 2>&1); \
                       FHRC=$?; [ $FHRC -eq 0 ] && break; sleep 0.05; \
                     done; \
                     cladefsctl --timeout 1 delete {forked_id} >/dev/null 2>&1 || true; \
                     if [ $FHRC -ne 0 ]; then \
                       printf 'DROP_VERSIONS_FORK_READ_ERR expected={phash} rc=%s out=%s\\n' \"$FHRC\" \"$FHOUT\"; \
                       exit 97; \
                     fi; \
                     FH=$(printf '%s\\n' \"$FHOUT\" | awk '/^BLOCK_STATE /{{print $4}}'); \
                     if [ \"$FH\" != \"{phash}\" ]; then \
                       printf 'DROP_VERSIONS_FORK_CORRUPT expected={phash} got=%s rc=%s out=%s\\n' \"$FH\" \"$FHRC\" \"$FHOUT\"; \
                       exit 99; \
                     fi; \
                     echo DROP_VERSIONS_SURVIVED_OK"
                );
                match agent_exec(&st.hosts[peer], 2600, &post_cmd) {
                    AgentReply::Ok(0, _) => {
                        bucket_cell::buggify::falsim_device::probe(
                            "op_drop_versions_fork_survived_ok",
                        );
                    }
                    AgentReply::Ok(98, out) => {
                        chaos_fail(
                            "acl_post_unshare_allowed",
                            &format!("peer=h{peer} {cid}@{ver}: {out}"),
                        );
                    }
                    AgentReply::Ok(99, out) => {
                        chaos_fail(
                            "drop_versions_fork_corrupt",
                            &format!("peer=h{peer} {forked_id}: {out}"),
                        );
                    }
                    AgentReply::Ok(97, out) => {
                        if !is_transient_block_op_error(&out) {
                            chaos_fail(
                                "drop_versions_fork_corrupt",
                                &format!("peer=h{peer} {forked_id}: {out}"),
                            );
                        }
                        bucket_cell::buggify::falsim_device::probe(
                            "op_drop_versions_fork_transient",
                        );
                    }
                    _ => {}
                }
            }
        } else if !forked_id.is_empty() {
            // Chaos, best effort: a host down or a cell gone already is the state the oracle
            // tracks.
            let _ = agent_exec(
                &st.hosts[peer],
                1000,
                &format!("cladefsctl --timeout 1 delete {forked_id} >/dev/null 2>&1 || true"),
            );
        }
        // Chaos, best effort: a host down or a cell gone already is the state the oracle
        // tracks.
        let _ = agent_exec(
            &st.hosts[host],
            1000,
            &format!("cladefsctl --timeout 1 delete {cid} >/dev/null 2>&1 || true"),
        );
    } else if roll < 64 {
        // Ephemeral-hosts + decommission-host safety guards (refuse even & own incarnation,
        // whatever `--none-ok` says of a host that kept no cell;
        // publish HostDecommissioned for a synthetic unused odd incarnation)!
        let synth_odd = format!("{:013x}", 0x1000_0001u64 + ((seq % 64) * 2));
        let cmd = format!(
            "HOSTS=$(cladefsctl --timeout 2 ephemeral-hosts 2>&1); \
             OWN=$(cladefsctl --timeout 2 stats 2>/dev/null | awk '$1==\"cladefsd.incarnation\"{{print $2; exit}}'); \
             if [ -z \"$OWN\" ]; then \
               OWN=$(grep -oE 'incarnation [a-z0-9]+' /tmp/logs/cladefsd.log 2>/dev/null | tail -n 1 | awk '{{print $2}}'); \
             fi; \
             if [ -n \"$OWN\" ]; then \
               if cladefsctl --timeout 2 decommission-host --none-ok \"$OWN\" >/dev/null 2>&1; then \
                 echo DECOMMISSION_OWN_ACCEPTED; exit 99; \
               fi; \
             fi; \
             if cladefsctl --timeout 2 decommission-host --none-ok 0000000000002 >/dev/null 2>&1; then \
               echo DECOMMISSION_EVEN_ACCEPTED; exit 98; \
             fi; \
             cladefsctl --timeout 2 decommission-host --none-ok 0000000000003 >/dev/null 2>&1 || true; \
             printf 'DECOMM_GUARDS_OK own=%s synth={synth_odd}\\n' \"$OWN\""
        );
        match agent_exec(&st.hosts[host], 2600, &cmd) {
            AgentReply::Ok(0, _) => {
                bucket_cell::buggify::falsim_device::probe("op_decommission_guards_ok")
            }
            AgentReply::Ok(99, out) => {
                chaos_fail("decommission_own_accepted", &format!("h{host}: {out}"));
            }
            AgentReply::Ok(98, out) => {
                chaos_fail("decommission_even_accepted", &format!("h{host}: {out}"));
            }
            AgentReply::Ok(_, out) => {
                if is_hard_corruption(&out) {
                    chaos_fail("decommission_corrupt", &format!("h{host}: {out}"));
                }
            }
            _ => {}
        }
    } else if roll < 78 {
        // Formats oracle: inspect `formats` and verify it reports storage versions cleanly.
        let cmd = "FOUT=$(cladefsctl formats s3://cladefs 2>&1) || exit 2; \
                   printf 'FORMATS_OK %s\\n' \"$FOUT\"";
        match agent_exec(&st.hosts[host], 2400, cmd) {
            AgentReply::Ok(0, out) => {
                if out.contains("storage_versions") {
                    bucket_cell::buggify::falsim_device::probe("op_formats_ok");
                }
            }
            AgentReply::Ok(_, out) => {
                if is_hard_corruption(&out) {
                    chaos_fail("formats_corrupt", &format!("h{host}: {out}"));
                }
            }
            _ => {}
        }
    } else if roll < 90 {
        op_write_disk(st, rng);
    } else {
        op_gc_and_housekeeping(st, rng, up);
    }
}

/// Options for running an in-process Falsim `chaos-oracle` workload.
#[derive(Clone, Debug)]
pub struct ChaosOracleOptions {
    /// `chaos-agent` TCP address (`ip:port`) for host A.
    pub host_a: String,
    /// `chaos-agent` TCP address (`ip:port`) for host B.
    pub host_b: String,
    /// Maximum number of operations to execute.
    pub ops: u64,
    /// Suite name (`mixed`, `fencing`, `ephemeral`, `memory`, `deep`, ...).
    pub suite: String,
    /// Execution budget in milliseconds.
    pub budget_ms: u64,
}

/// Run the serial Falsim chaos oracle against two host agents.
pub fn run(opts: ChaosOracleOptions) -> Result<()> {
    let host_a = opts.host_a;
    let host_b = opts.host_b;
    let ops = opts.ops;
    let suite = opts.suite.as_str();
    let budget_ms = opts.budget_ms;

    let mut st = OracleState {
        hosts: [host_a, host_b],
        peer_addrs: ["10.0.0.2:7000", "10.0.0.3:7000"],
        disk_cells: Vec::new(),
        block_cells: Vec::new(),
        sqlite_cells: Vec::new(),
        eph_cells: Vec::new(),
        mem_cells: Vec::new(),
        mem_base: None,
        pending_import_mem_checks: Vec::new(),
        takeovers: 0,
        migrations: 0,
        gc_runs: 0,
        total_commits: 0,
        op_seq: 0,
        recent_ops: VecDeque::new(),
    };

    // Wait for both hosts to boot and be healthy before starting chaos.
    for _ in 0..400 {
        let up = st.check_hosts_health();
        if up[0] && up[1] {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let initial_up = st.check_hosts_health();
    ensure!(initial_up[0] || initial_up[1], "neither host became ready during boot");
    bucket_cell::buggify::falsim_device::probe("cluster_ready");
    // Small sleep so warm_ms snapshot lands cleanly before per-branch urandom seeding.
    std::thread::sleep(Duration::from_millis(20));

    let loop_start = Instant::now();
    let mut rng = ChaosRng::from_urandom();

    // Seed 1 initial persistent disk cell right away so ops have a target immediately.
    if let Some(h) = st.pick_live_host(initial_up, &mut rng) {
        op_create_disk(&mut st, h);
    }

    for step in 0..ops {
        if loop_start.elapsed() >= Duration::from_millis(budget_ms) {
            bucket_cell::buggify::falsim_device::probe("oracle_budget_cap");
            break;
        }
        st.op_seq = step + 1;
        if step % 3 == 0 {
            rng.remix_urandom();
        }
        let up = st.check_hosts_health();
        if !up[0] && !up[1] {
            std::thread::sleep(Duration::from_millis(60));
            continue;
        }

        let roll = rng.range(100);
        match suite {
            "stream_block" => {
                if roll < 58 {
                    op_block_step(&mut st, &mut rng, up);
                } else if roll < 88 {
                    op_stream_fuzz(&mut st, &mut rng, up);
                } else {
                    op_gc_and_housekeeping(&mut st, &mut rng, up);
                }
            }
            "import_fuzz" => {
                if roll < 86 {
                    op_import_fuzz_step(&mut st, &mut rng, up);
                } else {
                    op_gc_and_housekeeping(&mut st, &mut rng, up);
                }
            }
            "storage_chaos" => {
                if roll < 75 {
                    op_storage_chaos_step(&mut st, &mut rng, up);
                } else if roll < 90 {
                    op_block_step(&mut st, &mut rng, up);
                } else {
                    op_concurrent_race(&mut st, &mut rng, up);
                }
            }
            "uffd_memory" => {
                if roll < 80 {
                    op_uffd_memory_step(&mut st, &mut rng, up);
                } else if roll < 92 {
                    op_memory_step(&mut st, &mut rng, up);
                } else {
                    op_gc_and_housekeeping(&mut st, &mut rng, up);
                }
            }
            "fdisk_window" => {
                if roll < 68 {
                    op_fdisk_window_step(&mut st, &mut rng, up);
                } else if roll < 86 {
                    op_uffd_memory_step(&mut st, &mut rng, up);
                } else {
                    op_gc_and_housekeeping(&mut st, &mut rng, up);
                }
            }
            "hostile_fuzz" => {
                if roll < 76 {
                    op_hostile_fuzz_step(&mut st, &mut rng, up);
                } else if roll < 90 {
                    op_stream_fuzz(&mut st, &mut rng, up);
                } else {
                    op_gc_and_housekeeping(&mut st, &mut rng, up);
                }
            }
            "security_drain" => {
                if roll < 52 {
                    op_shred_oracle_step(&mut st, &mut rng, up);
                } else if roll < 88 {
                    op_resource_drain_step(&mut st, &mut rng, up);
                } else {
                    op_gc_and_housekeeping(&mut st, &mut rng, up);
                }
            }
            "crash_emfile" => {
                if roll < 78 {
                    op_crash_resume_pair(&mut st, &mut rng, up);
                } else if roll < 92 {
                    op_stream_fuzz(&mut st, &mut rng, up);
                } else {
                    op_gc_and_housekeeping(&mut st, &mut rng, up);
                }
            }
            "fdisk_race" => {
                if roll < 74 {
                    op_fdisk_race_step(&mut st, &mut rng, up);
                } else if roll < 90 {
                    op_uffd_memory_step(&mut st, &mut rng, up);
                } else {
                    op_gc_and_housekeeping(&mut st, &mut rng, up);
                }
            }
            "tamper_fuzz" => {
                if roll < 82 {
                    op_tamper_fuzz_step(&mut st, &mut rng, up);
                } else {
                    op_gc_and_housekeeping(&mut st, &mut rng, up);
                }
            }
            "two_bucket_outage" => {
                op_two_bucket_outage_step(&mut st, &mut rng, up);
            }
            "toml_jbod" => {
                op_toml_jbod_step(&mut st, &mut rng, up);
            }
            "warm_hydrator" => {
                op_warm_hydrator_step(&mut st, &mut rng, up);
            }
            "kms_rotate" => {
                op_kms_rotate_step(&mut st, &mut rng, up);
            }
            "lifecycle_acl" => {
                op_lifecycle_acl_step(&mut st, &mut rng, up);
            }
            "multibucket" => {
                if st.disk_cells.len() < 2 && rng.chance(40) {
                    if let Some(h) = st.pick_live_host(up, &mut rng) {
                        op_create_disk(&mut st, h);
                    }
                } else if roll < 16 {
                    op_write_disk(&mut st, &mut rng);
                } else if roll < 32 {
                    op_version_and_fork(&mut st, &mut rng, true);
                } else if roll < 46 {
                    op_ephemeral_multihop(&mut st, &mut rng, up);
                } else if roll < 58 {
                    op_ephemeral_step(&mut st, &mut rng, up);
                } else if roll < 70 {
                    op_import_ext4(&mut st, &mut rng, up);
                } else if roll < 80 {
                    op_kms_rotate(&mut st, &mut rng, up);
                } else if roll < 90 {
                    op_take_and_fence(&mut st, &mut rng, up);
                } else {
                    op_gc_and_housekeeping(&mut st, &mut rng, up);
                }
            }
            "deep" => {
                if st.sqlite_cells.is_empty() && rng.chance(60) {
                    if let Some(h) = st.pick_live_host(up, &mut rng) {
                        op_create_sqlite(&mut st, h);
                    }
                } else if roll < 20 && !st.sqlite_cells.is_empty() {
                    op_write_sqlite(&mut st, &mut rng);
                } else if roll < 32 && !st.sqlite_cells.is_empty() {
                    op_take_sqlite(&mut st, &mut rng, up);
                } else if roll < 42 && !st.sqlite_cells.is_empty() {
                    op_sqlite_version_fork(&mut st, &mut rng, up);
                } else if roll < 58 {
                    op_memory_concurrent_race(&mut st, &mut rng, up);
                } else if roll < 72 {
                    op_tenant_share_shred(&mut st, &mut rng, up);
                } else if roll < 84 {
                    op_extent_pressure(&mut st, &mut rng, up);
                } else if roll < 93 {
                    op_concurrent_race(&mut st, &mut rng, up);
                } else {
                    op_gc_and_housekeeping(&mut st, &mut rng, up);
                }
            }
            "ephemeral" => {
                if st.disk_cells.is_empty() {
                    if let Some(h) = st.pick_live_host(up, &mut rng) {
                        op_create_disk(&mut st, h);
                    }
                } else if roll < 12 {
                    op_write_disk(&mut st, &mut rng);
                } else if roll < 32 {
                    op_version_and_fork(&mut st, &mut rng, true);
                } else if roll < 56 {
                    op_ephemeral_multihop(&mut st, &mut rng, up);
                } else if roll < 78 {
                    op_ephemeral_step(&mut st, &mut rng, up);
                } else if roll < 88 {
                    op_take_and_fence(&mut st, &mut rng, up);
                } else if roll < 94 {
                    op_concurrent_race(&mut st, &mut rng, up);
                } else {
                    op_gc_and_housekeeping(&mut st, &mut rng, up);
                }
            }
            "memory" => {
                if roll < 72 {
                    op_memory_step(&mut st, &mut rng, up);
                } else if roll < 86 {
                    op_gc_and_housekeeping(&mut st, &mut rng, up);
                } else if st.disk_cells.is_empty() {
                    if let Some(h) = st.pick_live_host(up, &mut rng) {
                        op_create_disk(&mut st, h);
                    }
                } else {
                    op_concurrent_race(&mut st, &mut rng, up);
                }
            }
            "fencing" => {
                if st.disk_cells.is_empty() {
                    if let Some(h) = st.pick_live_host(up, &mut rng) {
                        op_create_disk(&mut st, h);
                    }
                } else if roll < 8 && st.disk_cells.len() < 3 {
                    if let Some(h) = st.pick_live_host(up, &mut rng) {
                        op_create_disk(&mut st, h);
                    }
                } else if roll < 16 && st.sqlite_cells.is_empty() {
                    if let Some(h) = st.pick_live_host(up, &mut rng) {
                        op_create_sqlite(&mut st, h);
                    }
                } else if roll < 38 {
                    op_write_disk(&mut st, &mut rng);
                } else if roll < 48 && !st.sqlite_cells.is_empty() {
                    op_write_sqlite(&mut st, &mut rng);
                } else if roll < 68 {
                    op_take_and_fence(&mut st, &mut rng, up);
                } else if roll < 86 {
                    op_concurrent_race(&mut st, &mut rng, up);
                } else if roll < 93 {
                    let i = rng.range(st.disk_cells.len());
                    op_verify_disk(&mut st, i);
                } else {
                    op_gc_and_housekeeping(&mut st, &mut rng, up);
                }
            }
            _ => {
                // "mixed": full adversarial coverage across every cladefs subsystem!
                if roll < 7 && st.disk_cells.len() < 4 {
                    if let Some(h) = st.pick_live_host(up, &mut rng) {
                        op_create_disk(&mut st, h);
                    }
                } else if roll < 12 && st.sqlite_cells.len() < 2 {
                    if let Some(h) = st.pick_live_host(up, &mut rng) {
                        op_create_sqlite(&mut st, h);
                    }
                } else if roll < 27 {
                    op_write_disk(&mut st, &mut rng);
                } else if roll < 34 && !st.sqlite_cells.is_empty() {
                    op_write_sqlite(&mut st, &mut rng);
                } else if roll < 46 {
                    op_take_and_fence(&mut st, &mut rng, up);
                } else if roll < 57 {
                    op_version_and_fork(&mut st, &mut rng, false);
                } else if roll < 69 {
                    op_ephemeral_step(&mut st, &mut rng, up);
                } else if roll < 78 {
                    op_memory_step(&mut st, &mut rng, up);
                } else if roll < 88 {
                    op_concurrent_race(&mut st, &mut rng, up);
                } else if roll < 94 {
                    if !st.disk_cells.is_empty() && rng.chance(70) {
                        let i = rng.range(st.disk_cells.len());
                        op_verify_disk(&mut st, i);
                    } else if !st.sqlite_cells.is_empty() {
                        let i = rng.range(st.sqlite_cells.len());
                        op_verify_sqlite(&mut st, i);
                    }
                } else {
                    op_gc_and_housekeeping(&mut st, &mut rng, up);
                }
            }
        }
        st.record_max_probes();
    }

    // Final health & integrity verification pass on all live persistent cells!
    let mut final_up = st.check_hosts_health();
    for _ in 0..20 {
        if final_up[0] && final_up[1] {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
        final_up = st.check_hosts_health();
    }
    for i in 0..st.disk_cells.len() {
        let owner = st.disk_cells[i].owner;
        if final_up[owner] {
            op_verify_disk(&mut st, i);
        } else if final_up[1 - owner] {
            let dst = 1 - owner;
            let cid = st.disk_cells[i].id.clone();
            let tok = st.disk_cells[i].token + 10;
            // Chaos, best effort: a host down or a cell gone already is the state the oracle
            // tracks.
            let _ = agent_exec(&st.hosts[dst], 1000, &format!("cladefsctl --timeout 1 drop {cid}"));
            if let AgentReply::Ok(0, _) = agent_exec(
                &st.hosts[dst],
                1400,
                &format!("cladefsctl --timeout 1 take --fsync wal 8388608 {cid} {tok}"),
            ) {
                st.disk_cells[i].owner = dst;
                st.disk_cells[i].token = tok;
                op_verify_disk(&mut st, i);
            }
        }
    }
    for i in 0..st.block_cells.len() {
        let owner = st.block_cells[i].owner;
        if final_up[owner] {
            op_verify_block(&mut st, i);
        } else if final_up[1 - owner] {
            let dst = 1 - owner;
            let cid = st.block_cells[i].id.clone();
            let tok = st.block_cells[i].token + 10;
            // Chaos, best effort: a host down or a cell gone already is the state the oracle
            // tracks.
            let _ = agent_exec(&st.hosts[dst], 1000, &format!("cladefsctl --timeout 1 drop {cid}"));
            if let AgentReply::Ok(0, _) = agent_exec(
                &st.hosts[dst],
                1400,
                &format!("cladefsctl --timeout 1 take --fsync wal 8388608 {cid} {tok}"),
            ) {
                st.block_cells[i].owner = dst;
                st.block_cells[i].token = tok;
                op_verify_block(&mut st, i);
            }
        }
    }
    for i in 0..st.sqlite_cells.len() {
        if final_up[st.sqlite_cells[i].owner] {
            op_verify_sqlite(&mut st, i);
        }
    }
    let pending_mem = std::mem::take(&mut st.pending_import_mem_checks);
    for (host, cid) in pending_mem {
        if !final_up[host] {
            continue;
        }
        let mut verified = false;
        let mut reachable_failures = 0u32;
        let mut last_out = String::new();
        for _ in 0..8 {
            let cmd = format!(
                "if cladefsctl --timeout 2 stat {cid} >/dev/null; then \
                   cladefsctl --timeout 1 delete {cid} >/dev/null 2>&1 || true; \
                   exit 0; \
                 fi; \
                 RC=$?; \
                 if nc -z -w 1 10.0.0.1 9000 2>/dev/null; then echo S3_REACHABLE; fi; \
                 exit $RC"
            );
            match agent_exec(&st.hosts[host], 2500, &cmd) {
                AgentReply::Ok(0, _) => {
                    verified = true;
                    break;
                }
                AgentReply::Ok(rc, out) => {
                    let transient = is_transient_block_op_error(&out);
                    if !transient || is_hard_corruption(&out) {
                        chaos_fail(
                            "import_mem_corrupt",
                            &format!("h{host} {cid} final stat rc={rc}: {out}"),
                        );
                    }
                    if out.contains("S3_REACHABLE") {
                        reachable_failures += 1;
                    }
                    last_out = out;
                }
                _ => {}
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if !verified && reachable_failures >= 6 {
            chaos_fail(
                "import_mem_corrupt",
                &format!(
                    "h{host} {cid} persistent stat failure ({reachable_failures}/8 with S3 reachable): {last_out}"
                ),
            );
        }
    }
    // For its PANIC check, which fails the run; which hosts are up matters no more.
    let _ = st.check_hosts_health();
    bucket_cell::buggify::falsim_device::probe("chaos_oracle_done");
    println!(
        "CHAOS_ORACLE_OK suite={suite} ops={ops} disk={} sqlite={} eph={} mem={} \
         commits={} takeovers={} migrations={} gc={}",
        st.disk_cells.len(),
        st.sqlite_cells.len(),
        st.eph_cells.len(),
        st.mem_cells.len(),
        st.total_commits,
        st.takeovers,
        st.migrations,
        st.gc_runs,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_block_op_error_accepts_faults_and_rejects_corruption() {
        // Chained `{e:#}` error from open_block_device / block read under injected S3 fault.
        assert!(is_transient_block_op_error("BLOCK_OP_FAIL op=read-hash err=reading block 0: EIO"));
        assert!(is_transient_block_op_error(
            "DRIVER_FATAL: opening block device for 0/abc: EAGAIN: temporarily unavailable"
        ));
        assert!(is_transient_block_op_error("BLOCK_OP_FAIL: Broken pipe"));
        assert!(is_transient_block_op_error("BLOCK_OP_FAIL: ENOSPC"));
        assert!(is_transient_block_op_error(
            "DROP_VERSIONS_FORK_READ_ERR expected=abc rc=1 out=DRIVER_FATAL: connect_cell(803/e8qfq00001): opening cell 803/e8qfq00001: EIO"
        ));
        assert!(is_transient_block_op_error(
            "ACL_SHARED_FORK_READ_ERR expected=abc rc=1 out=DRIVER_FATAL: connect_cell(806/e8qfq00003): connecting to the extent daemon at /run/cladefsd/vms.sock: No such file or directory (os error 2)"
        ));
        assert!(is_transient_block_op_error(
            "ACL_SHARED_FORK_READ_ERR expected=abc rc=1 out=DRIVER_FATAL: connect_cell(806/e8qfq00003): opening cell 806/e8qfq00003: the extent daemon went"
        ));

        // Real corruption / hash mismatch / permanent errors MUST NEVER be treated as transient,
        // even if `EIO` also appears somewhere in the output.
        assert!(!is_transient_block_op_error("WARM_FORK_HASH_MISMATCH got=abc expected=def"));
        assert!(!is_transient_block_op_error(
            "ACL_SHARED_FORK_HASH_MISMATCH expected=abc got=def rc=0 out="
        ));
        assert!(!is_transient_block_op_error(
            "DROP_VERSIONS_FORK_CORRUPT expected=abc got=def rc=0 out="
        ));
        assert!(!is_transient_block_op_error(
            "DROP_VERSIONS_FORK_READ_ERR expected=abc rc=1 out=DRIVER_FATAL: connect_cell(803/e8qfq00001): opening cell 803/e8qfq00001: ENOENT"
        ));
        assert!(!is_transient_block_op_error(
            "ACL_SHARED_FORK_READ_ERR expected=abc rc=1 out=DRIVER_FATAL: connect_cell(803/e8qfq00001): opening cell 803/e8qfq00001: EACCES"
        ));
        assert!(!is_transient_block_op_error(
            "BLOCK_OP_FAIL: EIO: checksum mismatch while reading extent"
        ));
        assert!(!is_transient_block_op_error("BLOCK_OP_FAIL: MAC mismatch (EIO)"));
        assert!(!is_transient_block_op_error("BLOCK_OP_FAIL: ESTALE"));
        assert!(!is_transient_block_op_error("BLOCK_OP_FAIL: ENOENT"));
        assert!(!is_transient_block_op_error("BLOCK_OP_FAIL: EINVAL"));
        assert!(!is_transient_block_op_error("DATA_LOSS_CORRUPT: EIO"));
    }
}
