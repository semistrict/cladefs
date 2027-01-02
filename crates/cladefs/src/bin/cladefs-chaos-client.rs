// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! High-throughput in-process concurrent async chaos driver for Falsim exploration (board 15730).
//!
//! Replaces the serial `/bin/sh` + `cladefsctl` shell-out loop with two subcommands:
//! - `agent`: runs alongside `cladefsd` on each host VM, maintaining a reconnecting persistent
//!   multiplexed gRPC channel to `control.sock` and direct `vms.sock` (`cladefs_wire::CellClient`)
//!   + `ServeMemory` / `F_DISK` connections, serving concurrent JSON-lines TCP connections with
//!   zero subprocess spawning.
//! - `orchestrate`: runs on the `driver` VM, spawning `--workers` concurrent async tasks sharing
//!   an `Arc<Mutex<SharedModel>>` over a small high-contention set of 2–3 shared cells across both
//!   hosts, emitting Falsim coverage probes, enforcing strict corruption/data-loss/size-regression
//!   invariants via `bucket_cell::buggify::falsim_device::always_fail`, and writing `--model-out` on completion.

#![deny(clippy::undocumented_unsafe_blocks)]
#![recursion_limit = "256"]

// cladefs: musl's default mallocng allocator contends heavily under multi-threaded allocation;
// mimalloc uses lock-free per-thread heaps and detects OS page size at runtime.
#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(all(target_os = "linux", not(madsim)))]
fn main() {
    if let Err(err) = linux_main::run() {
        eprintln!("CHAOS_CLIENT_FATAL: {err:#}");
        std::process::exit(1);
    }
}

#[cfg(not(all(target_os = "linux", not(madsim))))]
fn main() {
    eprintln!("cladefs-chaos-client requires Linux outside madsim");
    std::process::exit(2);
}

#[cfg(all(target_os = "linux", not(madsim)))]
mod linux_main {
    use anyhow::{Context as _, Result, anyhow, bail, ensure};
    use cladefs::cladefsd::control::cell_move::{self, CellMove};
    use cladefs::cladefsd::control::proto::cladefsd_client::CladefsdClient;
    use cladefs::cladefsd::control::{self, proto};
    use cladefs::extent_requests::protocol as doc4;
    use cladefs::{
        CellClient, CellId, Commit, DaemonConnection, Errno, ExtentId, VolatileSlice,
        VolatileSliceMut, WriteBarriers,
    };
    use cladefs_wire::memory_backend::{self as mem_proto, Entry, FromVmm, GuestRegion, ToVmm};
    use serde_json::{Value, json};
    use std::collections::{HashMap, VecDeque};
    use std::fs::{File, OpenOptions};
    use std::io::{Read as _, Write as _};
    use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::ptr::NonNull;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::{Duration, Instant};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::Mutex;
    use tonic::transport::Channel;
    use tonic::{Code, Status};

    const BLOCK_SIZE: usize = 4096;
    const EXTENT_MAGIC: &[u8; 8] = b"CLCHAO01";
    const FDISK_PAGE_MAGIC: u64 = 0x434C_4348_414F_5331; // "CLCHAOS1"
    const MAX_JSON_LINE_BYTES: usize = 4 * 1024 * 1024;
    const DEFAULT_CELL_CAPACITY: u64 = 8 * 1024 * 1024;
    const DEFAULT_FDISK_CAPACITY: u64 = 256 * 1024;
    const MAX_FDISK_CAPACITY: u64 = 4 * 1024 * 1024;
    const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_millis(2500);
    /// How long a cell no VM has is given to leave its daemon's memory: one just made waits there
    /// for its VM for a minute, and uploads take their time.
    const LEFT_MEMORY_WITHIN: Duration = Duration::from_secs(5);
    const CLADEFSD_LOG_PATH: &str = "/tmp/logs/cladefsd.log";

    // =========================================================================
    // CLI entry point
    // =========================================================================

    pub fn run() -> Result<()> {
        let mut args = std::env::args().skip(1);
        let cmd = args.next().ok_or_else(|| anyhow!(usage()))?;
        let rest: Vec<String> = args.collect();
        match cmd.as_str() {
            "agent" => run_agent(&rest),
            "orchestrate" => run_orchestrate(&rest),
            "vm-session" => run_vm_session(&rest),
            "seed-storage14" => run_seed_storage14(&rest),
            "--help" | "-h" | "help" => {
                println!("{}", usage());
                Ok(())
            }
            other => bail!("unknown subcommand {other:?}\n{}", usage()),
        }
    }

    fn usage() -> &'static str {
        "usage:\n  \
         cladefs-chaos-client agent [--listen ADDR] [--control PATH] [--vms PATH] [--data-root PATH]\n  \
         cladefs-chaos-client orchestrate <host_addr_1> <host_addr_2> [--suite concurrent_control|same_path_crash|discard_resize|multi_vm_density|full_chaos|pressure_reclaim_gc|online_sweep|mixed] [--workers N] [--budget-ms MS] [--model-out PATH]\n  \
         cladefs-chaos-client seed-storage14 <bucket_url>"
    }

    /// Seeds `metadata.json` at `OLDEST_WRITABLE_STORAGE` (storage 14) on an empty bucket so a
    /// subsequent `cladefsctl format-bucket` formats the bucket at storage 14 / layout 46 for
    /// online ratchet + `sweep-storage` Falsim exploration.
    fn run_seed_storage14(args: &[String]) -> Result<()> {
        let url = args
            .first()
            .filter(|_| args.len() == 1)
            .ok_or_else(|| anyhow!("usage: cladefs-chaos-client seed-storage14 <bucket_url>"))?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("building seed-storage14 runtime")?;
        rt.block_on(async move {
            let bucket = cladefs_core::host_cell::bucket(url)
                .with_context(|| format!("opening bucket {url}"))?;
            let bytes =
                bucket_cell::metadata::Metadata::at(formats::gates::OLDEST_WRITABLE_STORAGE)
                    .encode()
                    .context("encoding storage-14 metadata")?;
            match bucket_cell::bucket::create(&*bucket, bucket_cell::layout::METADATA, bytes)
                .await
                .with_context(|| format!("creating {} in {url}", bucket_cell::layout::METADATA))?
            {
                bucket_cell::bucket::Created::Created(_) => {
                    println!("seeded storage {} at {url}", formats::gates::OLDEST_WRITABLE_STORAGE);
                }
                bucket_cell::bucket::Created::Exists(obj) => {
                    let meta = bucket_cell::metadata::Metadata::decode(&obj.bytes)
                        .context("decoding existing metadata.json during storage-14 bootstrap")?;
                    ensure!(
                        meta.storage == formats::gates::OLDEST_WRITABLE_STORAGE,
                        "existing metadata.json at {url} is already at storage {} (expected {})",
                        meta.storage,
                        formats::gates::OLDEST_WRITABLE_STORAGE
                    );
                    println!("metadata.json already seeded at storage {} in {url}", meta.storage);
                }
            }
            Ok(())
        })
    }

    // =========================================================================
    // Shared deterministic PRNG, hashing, payload verification & manifest
    // =========================================================================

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

    fn page_size() -> u64 {
        // SAFETY: `sysconf(_SC_PAGESIZE)` is a read-only libc query with no preconditions.
        let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if ps > 0 { ps as u64 } else { 4096 }
    }

    /// Deterministic verifiable extent payload keyed by `(cell_id, seq, offset, seed)`.
    fn build_extent_payload(cell_id: u64, seq: u64, blocks: u64, seed: u64) -> Vec<u8> {
        let count = usize::try_from(blocks.max(1)).expect("blocks fits usize");
        let mut buf = vec![0u8; count * BLOCK_SIZE];
        for b in 0..count {
            let offset = (b * BLOCK_SIZE) as u64;
            let block = &mut buf[b * BLOCK_SIZE..(b + 1) * BLOCK_SIZE];
            block[0..8].copy_from_slice(EXTENT_MAGIC);
            block[8..16].copy_from_slice(&cell_id.to_le_bytes());
            block[16..24].copy_from_slice(&seq.to_le_bytes());
            block[24..32].copy_from_slice(&offset.to_le_bytes());
            block[32..40].copy_from_slice(&seed.to_le_bytes());
            let mut st = seed
                ^ cell_id.rotate_left(17)
                ^ seq.wrapping_mul(0x9e37_79b9_7f4a_7c15)
                ^ offset.wrapping_mul(0xbf58_476d_1ce4_e5b9);
            for chunk in block[40..4088].chunks_exact_mut(8) {
                st = splitmix64(st);
                chunk.copy_from_slice(&st.to_le_bytes());
            }
            let csum = fnv1a64(&block[0..4088]);
            block[4088..4096].copy_from_slice(&csum.to_le_bytes());
        }
        buf
    }

    fn verify_extent_payload(
        buf: &[u8],
        cell_id: u64,
        seq: u64,
        blocks: u64,
        seed: u64,
    ) -> Result<()> {
        let expected = build_extent_payload(cell_id, seq, blocks, seed);
        ensure!(
            buf.len() == expected.len(),
            "CORRUPT extent ({cell_id}, {seq}) length mismatch: got {} expected {}",
            buf.len(),
            expected.len()
        );
        if buf != expected.as_slice() {
            let pos = buf.iter().zip(expected.iter()).position(|(a, b)| a != b).unwrap_or(0);
            let block_idx = pos / BLOCK_SIZE;
            let b_off = block_idx * BLOCK_SIZE;
            let got_blk = &buf[b_off..b_off + BLOCK_SIZE];
            let exp_blk = &expected[b_off..b_off + BLOCK_SIZE];
            let got_csum = fnv1a64(&got_blk[0..4088]);
            let stored_csum = u64::from_le_bytes(got_blk[4088..4096].try_into().expect("8 bytes"));
            bail!(
                "CORRUPT extent ({cell_id}, {seq}) block={block_idx} byte={pos}: \
                 got={:#04x} exp={:#04x} csum_match={} got_hdr={:02x?} exp_hdr={:02x?}",
                buf[pos],
                expected[pos],
                got_csum == stored_csum,
                &got_blk[0..40],
                &exp_blk[0..40]
            );
        }
        Ok(())
    }

    fn fill_fdisk_page(buf: &mut [u8], cell_id: u64, page_idx: u64, seed: u64) {
        let ps = buf.len();
        assert!(ps >= 40 && ps.is_multiple_of(8));
        buf[0..8].copy_from_slice(&FDISK_PAGE_MAGIC.to_le_bytes());
        buf[8..16].copy_from_slice(&cell_id.to_le_bytes());
        buf[16..24].copy_from_slice(&page_idx.to_le_bytes());
        buf[24..32].copy_from_slice(&seed.to_le_bytes());
        let mut st = FDISK_PAGE_MAGIC
            ^ cell_id.rotate_left(13)
            ^ page_idx.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            ^ seed;
        for chunk in buf[32..ps - 8].chunks_exact_mut(8) {
            st = splitmix64(st);
            chunk.copy_from_slice(&st.to_le_bytes());
        }
        let csum = fnv1a64(&buf[0..ps - 8]);
        buf[ps - 8..ps].copy_from_slice(&csum.to_le_bytes());
    }

    fn verify_fdisk_page(got: &[u8], cell_id: u64, page_idx: u64, seed: u64) -> Result<()> {
        let mut expected = vec![0u8; got.len()];
        fill_fdisk_page(&mut expected, cell_id, page_idx, seed);
        if got != expected.as_slice() {
            let first = got.iter().zip(expected.iter()).position(|(a, b)| a != b).unwrap_or(0);
            bail!(
                "CORRUPT fdisk cell={cell_id} page={page_idx} byte={first}: got={:#04x} exp={:#04x} (seed={seed})",
                got[first],
                expected[first],
            );
        }
        Ok(())
    }

    /// Atomic root manifest tracking committed extent runs across forks and failovers.
    /// Format: `v1|commits=<N>|runs=<start>-<end>:<owner_cell>:<blocks>:<seed>;...`
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct ExtentRun {
        start: u64,
        end: u64,
        owner_cell: u64,
        blocks: u64,
        seed: u64,
    }

    #[derive(Clone, Debug, Default)]
    struct Manifest {
        commits: u64,
        runs: VecDeque<ExtentRun>,
    }

    impl Manifest {
        fn parse(bytes: &[u8], default_owner_cell: u64) -> Result<Self> {
            if bytes.is_empty() {
                return Ok(Self::default());
            }
            let text = std::str::from_utf8(bytes)
                .with_context(|| format!("CORRUPT root is not UTF-8 ({} bytes)", bytes.len()))?;
            let mut parts = text.split('|');
            let ver = parts.next().ok_or_else(|| anyhow!("CORRUPT empty root"))?;
            ensure!(ver == "v1", "CORRUPT unexpected root version {ver:?}");
            let commits_s = parts
                .next()
                .ok_or_else(|| anyhow!("CORRUPT missing commits field in root"))?
                .strip_prefix("commits=")
                .ok_or_else(|| anyhow!("CORRUPT malformed commits prefix in root"))?;
            let commits: u64 =
                commits_s.parse().with_context(|| format!("CORRUPT bad commits {commits_s:?}"))?;
            let runs_s = parts
                .next()
                .ok_or_else(|| anyhow!("CORRUPT missing runs field in root"))?
                .strip_prefix("runs=")
                .ok_or_else(|| anyhow!("CORRUPT malformed runs prefix in root"))?;
            let mut runs = VecDeque::new();
            if !runs_s.is_empty() {
                for item in runs_s.split(';') {
                    let fields: Vec<&str> = item.split(':').collect();
                    ensure!(
                        fields.len() == 3 || fields.len() == 4,
                        "CORRUPT malformed run {item:?} in root"
                    );
                    let (start_s, end_s) = fields[0]
                        .split_once('-')
                        .ok_or_else(|| anyhow!("CORRUPT malformed run range {:?}", fields[0]))?;
                    let start: u64 = start_s.parse()?;
                    let end: u64 = end_s.parse()?;
                    ensure!(start <= end, "CORRUPT inverted run range {start}-{end}");
                    let (owner_cell, blocks, seed) = if fields.len() == 4 {
                        (fields[1].parse()?, fields[2].parse()?, fields[3].parse()?)
                    } else {
                        (default_owner_cell, fields[1].parse()?, fields[2].parse()?)
                    };
                    runs.push_back(ExtentRun { start, end, owner_cell, blocks, seed });
                }
            }
            Ok(Self { commits, runs })
        }

        fn encode(&self) -> String {
            let mut out = format!("v1|commits={}|runs=", self.commits);
            for (idx, r) in self.runs.iter().enumerate() {
                if idx > 0 {
                    out.push(';');
                }
                use std::fmt::Write as _;
                let _ =
                    write!(out, "{}-{}:{}:{}:{}", r.start, r.end, r.owner_cell, r.blocks, r.seed);
            }
            out
        }

        fn append_extent(&mut self, owner_cell: u64, seq: u64, blocks: u64, seed: u64) {
            self.commits += 1;
            if let Some(last) = self.runs.back_mut()
                && last.owner_cell == owner_cell
                && last.end + 1 == seq
                && last.blocks == blocks
                && last.seed == seed
            {
                last.end = seq;
                return;
            }
            self.runs.push_back(ExtentRun { start: seq, end: seq, owner_cell, blocks, seed });
            // Keep encoded root safely under `cladefsd`'s 4096-byte VM wire root limit.
            while self.runs.len() > 64 {
                self.runs.pop_front();
            }
            while self.runs.len() > 1 && self.encode().len() > 3800 {
                self.runs.pop_front();
            }
        }

        fn live_count(&self) -> u64 {
            self.runs.iter().map(|r| r.end - r.start + 1).sum()
        }

        fn pop_oldest(&mut self) -> Option<(u64, u64)> {
            let first = self.runs.front_mut()?;
            let out = (first.owner_cell, first.start);
            if first.start == first.end {
                self.runs.pop_front();
            } else {
                first.start += 1;
            }
            Some(out)
        }

        fn next_own_seq(&self, owner_cell: u64, floor: u64) -> u64 {
            let max_own = self
                .runs
                .iter()
                .filter(|r| r.owner_cell == owner_cell)
                .map(|r| r.end + 1)
                .max()
                .unwrap_or(1);
            floor.max(max_own).max(1)
        }
    }

    // =========================================================================
    // Async JSON-lines TCP framing (uses tokio `net` only — no `io-util` needed)
    // =========================================================================

    async fn tcp_write_all(stream: &TcpStream, mut data: &[u8]) -> std::io::Result<()> {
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

    async fn tcp_read_line(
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

    async fn tcp_write_json(stream: &TcpStream, value: &Value) -> std::io::Result<()> {
        let mut line = serde_json::to_string(value)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        line.push('\n');
        tcp_write_all(stream, line.as_bytes()).await
    }

    // =========================================================================
    // Panic log inspection & strict error classification
    // =========================================================================

    fn find_daemon_panic_line() -> Option<String> {
        // Not there yet (no daemon started), or unreadable for now: none this time; the watchdog
        // reads it again in 150 ms, and the host audit at the end fails on a log it can't read.
        // Read lossily: a byte not UTF-8 (a line torn by a crash) must not hide a panic after it.
        let content = std::fs::read(CLADEFSD_LOG_PATH).ok()?;
        let content = String::from_utf8_lossy(&content);
        for line in content.lines() {
            if line.contains("panicked at")
                || line.contains("BUGGIFY VIOLATION")
                || line.contains("SIGSEGV")
                || line.contains("SIGABRT")
                || line.contains("fatal runtime error")
                || line.contains("assertion failed")
            {
                return Some(line.chars().take(240).collect());
            }
        }
        None
    }

    fn is_fatal_message(msg: &str) -> bool {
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

    fn is_fatal_errno(errno: Errno) -> bool {
        matches!(errno, Errno::EBADMSG | Errno::EUCLEAN)
    }

    fn is_transport_status(status: &Status) -> bool {
        if status.code() == Code::Unavailable {
            return true;
        }
        if control::errno(status).is_some() {
            return false;
        }
        let msg = status.message().to_ascii_lowercase();
        msg.contains("transport")
            || msg.contains("broken pipe")
            || msg.contains("connection reset")
            || msg.contains("connection refused")
            || msg.contains("h2 protocol error")
            || msg.contains("eof")
            || msg.contains("closed")
    }

    fn classify_tonic_status(op: &str, status: &Status) -> Value {
        let errno = control::errno(status);
        let errno_name = errno.and_then(Errno::name).unwrap_or("NONE");
        let msg = status.message();
        let fatal = errno.is_some_and(is_fatal_errno)
            || is_fatal_message(msg)
            || (status.code() == Code::Internal && errno.is_none() && !is_transport_status(status));
        if fatal {
            let detail = format!("{op}: code={:?} errno={errno_name} msg={msg}", status.code());
            bucket_cell::buggify::falsim_device::always_fail("internal_invariant", &detail);
            return json!({
                "ok": false,
                "fatal": true,
                "kind": "internal_invariant",
                "code": format!("{:?}", status.code()),
                "errno": errno_name,
                "error": detail,
            });
        }
        json!({
            "ok": false,
            "fatal": false,
            "code": format!("{:?}", status.code()),
            "errno": errno_name,
            "error": format!("{op}: {:?} ({errno_name}): {msg}", status.code()),
        })
    }

    fn classify_errno(op: &str, errno: Errno) -> Value {
        let name = errno.name().unwrap_or("UNKNOWN");
        if is_fatal_errno(errno) {
            let detail = format!("{op}: fatal errno {name} ({})", errno.raw());
            bucket_cell::buggify::falsim_device::always_fail("extent_corrupt", &detail);
            return json!({
                "ok": false,
                "fatal": true,
                "kind": "extent_corrupt",
                "errno": name,
                "error": detail,
            });
        }
        json!({
            "ok": false,
            "fatal": false,
            "errno": name,
            "error": format!("{op}: errno {name}"),
        })
    }

    fn classify_cladefs_error(op: &str, err: &cladefs::Error) -> Value {
        if let Some(errno) = err.errno() {
            if is_fatal_errno(errno) {
                let detail = format!("{op}: {err:#}");
                bucket_cell::buggify::falsim_device::always_fail("extent_corrupt", &detail);
                return json!({
                    "ok": false,
                    "fatal": true,
                    "kind": "extent_corrupt",
                    "errno": errno.name().unwrap_or("UNKNOWN"),
                    "error": detail,
                });
            }
            return json!({
                "ok": false,
                "fatal": false,
                "errno": errno.name().unwrap_or("UNKNOWN"),
                "error": format!("{op}: {err:#}"),
            });
        }
        let msg = format!("{err:#}");
        if is_fatal_message(&msg) {
            let detail = format!("{op}: {msg}");
            bucket_cell::buggify::falsim_device::always_fail("extent_corrupt", &detail);
            return json!({
                "ok": false,
                "fatal": true,
                "kind": "extent_corrupt",
                "error": detail,
            });
        }
        json!({
            "ok": false,
            "fatal": false,
            "error": format!("{op}: {msg}"),
        })
    }

    fn fatal_reply(kind: &str, msg: impl Into<String>) -> Value {
        let msg = msg.into();
        bucket_cell::buggify::falsim_device::always_fail(kind, &msg);
        json!({
            "ok": false,
            "fatal": true,
            "kind": kind,
            "error": msg,
        })
    }

    /// Whether `err`, a read's on a socket with a timeout, is that timeout.
    fn is_timeout(err: &std::io::Error) -> bool {
        matches!(err.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
    }

    /// A task of the client's that panicked: a fatal answer of its own kind, so that the run fails
    /// on the client's bug, never passes over it, and no corruption is claimed.
    fn harness_panic(msg: impl Into<String>) -> Value {
        let msg = msg.into();
        bucket_cell::buggify::falsim_device::always_fail("harness_panic", &msg);
        json!({ "ok": false, "fatal": true, "kind": "harness_panic", "error": msg })
    }

    fn transient_reply(msg: impl Into<String>) -> Value {
        json!({
            "ok": false,
            "fatal": false,
            "error": msg.into(),
        })
    }

    // JSON helpers
    fn req_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
        v.get(key).and_then(Value::as_str)
    }

    fn req_u64(v: &Value, key: &str, default: u64) -> u64 {
        v.get(key).and_then(Value::as_u64).unwrap_or(default)
    }

    fn req_opt_u64(v: &Value, key: &str) -> Option<u64> {
        v.get(key).and_then(Value::as_u64)
    }

    fn req_bool(v: &Value, key: &str, default: bool) -> bool {
        v.get(key).and_then(Value::as_bool).unwrap_or(default)
    }

    fn req_opt_bool(v: &Value, key: &str) -> Option<bool> {
        v.get(key).and_then(Value::as_bool)
    }

    fn parse_cell_kind(kind: &str) -> i32 {
        match kind {
            "sqlite" => proto::CellKind::Sqlite as i32,
            "memory" => proto::CellKind::Memory as i32,
            _ => proto::CellKind::Disk as i32,
        }
    }

    fn parse_fsync_level(req: &Value) -> i32 {
        match req_str(req, "fsync").unwrap_or("ordered") {
            "wal" => proto::FsyncLevel::Wal as i32,
            _ => proto::FsyncLevel::Ordered as i32,
        }
    }

    // =========================================================================
    // AGENT subcommand
    // =========================================================================

    struct AgentConfig {
        listen: String,
        control_sock: PathBuf,
        vms_sock: PathBuf,
        data_root: PathBuf,
    }

    fn parse_agent_args(args: &[String]) -> Result<AgentConfig> {
        let mut listen = "0.0.0.0:9101".to_owned();
        let mut control_sock = PathBuf::from("/run/cladefsd/control.sock");
        let mut vms_sock = PathBuf::from("/run/cladefsd/vms.sock");
        let mut data_root = PathBuf::from("/data");
        let mut i = 0;
        while i < args.len() {
            let arg = args[i].as_str();
            if let Some(val) = arg.strip_prefix("--listen=") {
                listen = val.to_owned();
                i += 1;
            } else if arg == "--listen" {
                listen = args.get(i + 1).context("--listen requires ADDR")?.clone();
                i += 2;
            } else if let Some(val) = arg.strip_prefix("--control=") {
                control_sock = PathBuf::from(val);
                i += 1;
            } else if arg == "--control" {
                control_sock = PathBuf::from(args.get(i + 1).context("--control requires PATH")?);
                i += 2;
            } else if let Some(val) = arg.strip_prefix("--vms=") {
                vms_sock = PathBuf::from(val);
                i += 1;
            } else if arg == "--vms" {
                vms_sock = PathBuf::from(args.get(i + 1).context("--vms requires PATH")?);
                i += 2;
            } else if let Some(val) = arg.strip_prefix("--data-root=") {
                data_root = PathBuf::from(val);
                i += 1;
            } else if arg == "--data-root" {
                data_root = PathBuf::from(args.get(i + 1).context("--data-root requires PATH")?);
                i += 2;
            } else {
                bail!("unexpected agent argument {arg:?}\n{}", usage());
            }
        }
        Ok(AgentConfig { listen, control_sock, vms_sock, data_root })
    }

    fn detect_home_bucket() -> String {
        // Unset (or not unicode): the default bucket.
        std::env::var("CLADEFSD_BUCKET")
            .ok()
            .and_then(|raw| {
                let trimmed = raw.trim();
                let without_scheme = trimmed
                    .strip_prefix("s3://")
                    .or_else(|| trimmed.strip_prefix("S3://"))
                    .unwrap_or(trimmed);
                let bucket = without_scheme.split('/').next().unwrap_or("").trim();
                if bucket.is_empty() { None } else { Some(bucket.to_owned()) }
            })
            .unwrap_or_else(|| "cladefs".to_owned())
    }

    struct AgentState {
        control_sock: PathBuf,
        vms_sock: PathBuf,
        _data_root: PathBuf,
        home_bucket: String,
        control_client: Mutex<Option<CladefsdClient<Channel>>>,
        open_cells: Mutex<HashMap<(u64, u64), Arc<CellClient>>>,
        version_readers: Mutex<HashMap<u64, Arc<CellClient>>>,
        next_reader_id: AtomicU64,
        cell_io_locks: Mutex<HashMap<(u64, u64), Arc<Mutex<()>>>>,
        seeded_eager_cells: Mutex<[Option<(u64, u64, u64)>; 2]>,
        panic_line: Mutex<Option<String>>,
        tmp_seq: AtomicU64,
    }

    impl AgentState {
        fn new(cfg: &AgentConfig) -> Self {
            Self {
                control_sock: cfg.control_sock.clone(),
                vms_sock: cfg.vms_sock.clone(),
                _data_root: cfg.data_root.clone(),
                home_bucket: detect_home_bucket(),
                control_client: Mutex::new(None),
                open_cells: Mutex::new(HashMap::new()),
                version_readers: Mutex::new(HashMap::new()),
                next_reader_id: AtomicU64::new(1),
                cell_io_locks: Mutex::new(HashMap::new()),
                seeded_eager_cells: Mutex::new([None, None]),
                panic_line: Mutex::new(None),
                tmp_seq: AtomicU64::new(1),
            }
        }

        async fn check_panic(&self) -> Option<String> {
            if let Some(line) = self.panic_line.lock().await.clone() {
                return Some(line);
            }
            if let Some(line) = find_daemon_panic_line() {
                bucket_cell::buggify::falsim_device::always_fail("cladefsd_panic", &line);
                *self.panic_line.lock().await = Some(line.clone());
                return Some(line);
            }
            None
        }

        async fn control_client(&self) -> Result<CladefsdClient<Channel>, String> {
            if let Some(c) = self.control_client.lock().await.clone() {
                return Ok(c);
            }
            let connected = tokio::time::timeout(
                Duration::from_millis(600),
                control::connect(&self.control_sock),
            )
            .await
            .map_err(|_| format!("timeout connecting to {}", self.control_sock.display()))?
            .map_err(|e| format!("connecting to {}: {e}", self.control_sock.display()))?;
            let mut guard = self.control_client.lock().await;
            *guard = Some(connected.clone());
            Ok(connected)
        }

        async fn invalidate_control(&self) {
            *self.control_client.lock().await = None;
        }

        async fn cell_io_lock(&self, key: (u64, u64)) -> Arc<Mutex<()>> {
            let mut map = self.cell_io_locks.lock().await;
            Arc::clone(map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
        }

        async fn take_open_cell(&self, key: (u64, u64)) -> Option<Arc<CellClient>> {
            self.open_cells.lock().await.remove(&key)
        }

        async fn get_or_open_cell(
            &self,
            tenant: u64,
            cell: u64,
            keep_open: bool,
        ) -> Result<Arc<CellClient>, Value> {
            let key = (tenant, cell);
            {
                let mut guard = self.open_cells.lock().await;
                if let Some(existing) = guard.get(&key) {
                    if !existing.daemon_lost() {
                        return Ok(Arc::clone(existing));
                    }
                    guard.remove(&key);
                }
            }
            let vms_sock = self.vms_sock.clone();
            let cid = CellId { tenant, id: cell };
            let opened = tokio::task::spawn_blocking(move || {
                DaemonConnection::connect(&vms_sock)?.open_cell(cid)
            })
            .await
            .map_err(|e| transient_reply(format!("open_cell join: {e}")))?
            .map_err(|e| classify_cladefs_error("open_cell", &e))?;
            let arc = Arc::new(opened);
            if keep_open {
                let mut guard = self.open_cells.lock().await;
                guard.insert(key, Arc::clone(&arc));
            }
            Ok(arc)
        }

        async fn evict_if_lost(&self, key: (u64, u64), client: &Arc<CellClient>) {
            if client.daemon_lost() {
                let mut guard = self.open_cells.lock().await;
                if guard.get(&key).is_some_and(|c| Arc::ptr_eq(c, client)) {
                    guard.remove(&key);
                }
            }
        }

        async fn close_cell_now(&self, key: (u64, u64)) -> bool {
            if let Some(client) = self.take_open_cell(key).await {
                // A panic in its drop was printed by the hook; closed either way.
                let _ = tokio::task::spawn_blocking(move || drop(client)).await;
                true
            } else {
                false
            }
        }

        async fn close_all_cells(&self) -> usize {
            let drained: Vec<Arc<CellClient>> = {
                let mut open = self.open_cells.lock().await;
                open.drain().map(|(_, c)| c).collect()
            };
            let count = drained.len();
            if count > 0 {
                // A panic in its drop was printed by the hook; closed either way.
                let _ = tokio::task::spawn_blocking(move || drop(drained)).await;
            }
            count
        }

        async fn close_all_version_readers(&self) -> usize {
            let drained: Vec<Arc<CellClient>> = {
                let mut open = self.version_readers.lock().await;
                open.drain().map(|(_, c)| c).collect()
            };
            let count = drained.len();
            if count > 0 {
                // A panic in its drop was printed by the hook; closed either way.
                let _ = tokio::task::spawn_blocking(move || drop(drained)).await;
            }
            count
        }
    }

    fn run_agent(args: &[String]) -> Result<()> {
        let cfg = parse_agent_args(args)?;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .context("building agent tokio runtime")?;
        rt.block_on(agent_main(cfg))
    }

    async fn agent_main(cfg: AgentConfig) -> Result<()> {
        let state = Arc::new(AgentState::new(&cfg));

        // Background daemon panic watchdog so crashes fail immediately even during partitions.
        let watchdog = Arc::clone(&state);
        tokio::spawn(async move {
            loop {
                if let Some(line) = find_daemon_panic_line() {
                    bucket_cell::buggify::falsim_device::always_fail("cladefsd_panic", &line);
                    *watchdog.panic_line.lock().await = Some(line.clone());
                    eprintln!("CHAOS_AGENT_PANIC_DETECTED: {line}");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        });

        let listener = TcpListener::bind(&cfg.listen)
            .await
            .with_context(|| format!("binding chaos agent on {}", cfg.listen))?;
        println!(
            "CHAOS_CLIENT_AGENT_READY listen={} control={} vms={}",
            cfg.listen,
            cfg.control_sock.display(),
            cfg.vms_sock.display()
        );
        // No one reads stdout: the agent serves all the same.
        let _ = std::io::stdout().flush();

        loop {
            let (stream, _peer) = match listener.accept().await {
                Ok(pair) => pair,
                // An accept failed (descriptors out, for now): tried again shortly.
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                }
            };
            // Latency only: a connection without it still serves.
            let _ = stream.set_nodelay(true);
            let st = Arc::clone(&state);
            tokio::spawn(async move {
                handle_agent_connection(st, stream).await;
            });
        }
    }

    async fn handle_agent_connection(state: Arc<AgentState>, stream: TcpStream) {
        let mut buf = Vec::with_capacity(4096);
        loop {
            let line = match tcp_read_line(&stream, &mut buf, MAX_JSON_LINE_BYTES).await {
                Ok(Some(line)) => line,
                // The connection closed or broken: its orchestrator reconnects.
                Ok(None) | Err(_) => return,
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let reply = match serde_json::from_str::<Value>(trimmed) {
                Ok(req) => dispatch_agent_op(&state, &req).await,
                Err(e) => transient_reply(format!("bad json request: {e}")),
            };
            if tcp_write_json(&stream, &reply).await.is_err() {
                return;
            }
        }
    }

    async fn dispatch_agent_op(state: &Arc<AgentState>, req: &Value) -> Value {
        let Some(op) = req_str(req, "op") else {
            return transient_reply("missing op field");
        };
        if let Some(panic_line) = state.check_panic().await {
            return json!({
                "ok": false,
                "fatal": true,
                "kind": "cladefsd_panic",
                "status": "panic",
                "error": panic_line,
            });
        }
        match op {
            "Health" => op_health(state).await,
            "CreateCell" => op_create_cell(state, req).await,
            "OpenCell" => op_open_cell(state, req).await,
            "AttachCell" => op_attach_cell(state, req).await,
            "CloseCell" => op_close_cell(state, req).await,
            "CloseAllCells" => {
                let closed = state.close_all_cells().await;
                let closed_readers = state.close_all_version_readers().await;
                json!({ "ok": true, "closed": closed, "closed_readers": closed_readers })
            }
            "DeleteCell" => op_delete_cell(state, req).await,
            "ForkCell" => op_fork_cell(state, req).await,
            "MakeVersion" => op_make_version(state, req).await,
            "ReadVersion" => op_read_version(state, req).await,
            "ModelInitBlockImage" => op_model_init_block_image(state, req).await,
            "ModelOpenVersionReader" => op_model_open_version_reader(state, req).await,
            "ModelReadVersionExtents" => op_model_read_version_extents(state, req).await,
            "ModelCloseVersionReader" => op_model_close_version_reader(state, req).await,
            "ModelHandover" => op_model_handover(state, req).await,
            "CommitExtents" => op_commit_extents(state, req).await,
            "VerifyExtents" => op_verify_extents(state, req).await,
            "ModelAllocSeq" => op_model_alloc_seq(state, req).await,
            "ModelWriteCommit" => op_model_write_commit(state, req).await,
            "ModelFreeCommit" => op_model_free_commit(state, req).await,
            "ModelReadExtents" => op_model_read_extents(state, req).await,
            "UploadCell" => op_upload_cell(state, req).await,
            "SyncCell" => op_sync_cell(state, req).await,
            "StatCell" => op_stat_cell(state, req).await,
            "WarmVersion" => op_warm_version(state, req).await,
            "ShrinkMemory" => op_shrink_memory(state, req).await,
            "PlaceCell" => op_place_cell(state, req).await,
            "MigrateCell" => op_migrate_cell(state, req).await,
            "ResizeCell" => op_resize_cell(state, req).await,
            "BlockDiscardAndResize" => op_block_discard_and_resize(state, req).await,
            "MultiVmBurst" => op_multi_vm_burst(state, req).await,
            "CancelMidRpc" => op_cancel_mid_rpc(state, req).await,
            "SetDiskGovernance" => op_set_disk_governance(state, req).await,
            "StreamAbuse" => op_stream_abuse(state, req).await,
            "SetScopedPeers" => op_set_scoped_peers(state, req).await,
            "DecommissionHost" => op_decommission_host(state, req).await,
            "GetIncarnation" => op_get_incarnation(state).await,
            "DrainHost" => op_drain_host(state, req).await,
            "StopDaemon" => op_stop_daemon(state, req).await,
            other => transient_reply(format!("unknown op {other:?}")),
        }
    }

    async fn op_health(state: &AgentState) -> Value {
        if !state.vms_sock.exists() || !state.control_sock.exists() {
            return json!({ "ok": false, "fatal": false, "status": "starting" });
        }
        let mut client = match state.control_client().await {
            Ok(c) => c,
            Err(e) => {
                return json!({ "ok": false, "fatal": false, "status": "starting", "error": e });
            }
        };
        match tokio::time::timeout(
            Duration::from_millis(500),
            client.get_counters(proto::GetCountersRequest {}),
        )
        .await
        {
            Ok(Ok(_)) => json!({ "ok": true, "status": "ok", "bucket": state.home_bucket }),
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                let mut v = classify_tonic_status("Health", &status);
                if v.get("fatal").and_then(Value::as_bool) != Some(true) {
                    v["status"] = json!("starting");
                }
                v
            }
            // Timed out: answered as starting, the control channel remade.
            Err(_) => {
                state.invalidate_control().await;
                json!({ "ok": false, "fatal": false, "status": "starting", "error": "health timeout" })
            }
        }
    }

    async fn op_create_cell(state: &AgentState, req: &Value) -> Value {
        let capacity = req_u64(req, "capacity", DEFAULT_CELL_CAPACITY);
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        let kind_str = req_str(req, "kind").unwrap_or("disk");
        let ephemeral = req_bool(req, "ephemeral", false);
        let token = req_opt_u64(req, "token");
        let via_vms = req_bool(req, "via_vms", false);

        let fsync = parse_fsync_level(req);
        if via_vms && cell == 0 && fsync == proto::FsyncLevel::Ordered as i32 {
            let vms_sock = state.vms_sock.clone();
            let opened = tokio::task::spawn_blocking(move || {
                let conn = DaemonConnection::connect(&vms_sock)?;
                if ephemeral {
                    let target = CellId { tenant, id: 0 }.to_string();
                    conn.open_disk_ephemeral(Path::new(&target), capacity)
                } else {
                    conn.create_cell(tenant, capacity)
                }
            })
            .await;
            return match opened {
                Ok(Ok(client)) => {
                    let cid = CellId { tenant: client.tenant(), id: client.cell() };
                    let cap = client.capacity();
                    let keep_open = req_bool(req, "keep_open", false);
                    if keep_open {
                        state
                            .open_cells
                            .lock()
                            .await
                            .insert((cid.tenant, cid.id), Arc::new(client));
                    } else {
                        // A panic in its drop was printed by the hook; closed either way.
                        let _ = tokio::task::spawn_blocking(move || drop(client)).await;
                    }
                    json!({
                        "ok": true,
                        "tenant": cid.tenant,
                        "cell": cid.id,
                        "cell_str": cid.to_string(),
                        "capacity": cap,
                        "bucket": state.home_bucket,
                    })
                }
                Ok(Err(err)) => classify_cladefs_error("CreateCell(vms)", &err),
                Err(e) => transient_reply(format!("CreateCell(vms) join: {e}")),
            };
        }

        let mut client = match state.control_client().await {
            Ok(c) => c,
            Err(e) => return transient_reply(e),
        };
        let grpc_req = proto::CreateCellRequest {
            capacity,
            token: if ephemeral { None } else { token },
            tenant,
            cell,
            kind: parse_cell_kind(kind_str),
            fsync,
            upload_interval_ms: req_opt_u64(req, "upload_interval_ms"),
            ephemeral,
            force_drop_wal: req_bool(req, "force_drop_wal", false),
        };
        match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, client.create_cell(grpc_req)).await {
            Ok(Ok(resp)) => {
                let r = resp.into_inner();
                let cid = CellId { tenant: r.tenant, id: r.cell };
                json!({
                    "ok": true,
                    "tenant": r.tenant,
                    "cell": r.cell,
                    "cell_str": cid.to_string(),
                    "capacity": capacity,
                    "bucket": state.home_bucket,
                })
            }
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                classify_tonic_status("CreateCell", &status)
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.invalidate_control().await;
                transient_reply("CreateCell timeout")
            }
        }
    }

    async fn op_open_cell(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        if cell == 0 {
            return transient_reply("OpenCell requires non-zero cell");
        }
        let force_reopen = req_bool(req, "force_reopen", false);
        let race_duplicate = req_bool(req, "race_duplicate", false);
        let keep_open = req_bool(req, "keep_open", true);
        let key = (tenant, cell);

        if force_reopen {
            // Whether it was open: closed now either way; no error.
            let _ = state.close_cell_now(key).await;
        }
        if race_duplicate {
            let vms_sock = state.vms_sock.clone();
            let cid = CellId { tenant, id: cell };
            let opened = tokio::task::spawn_blocking(move || {
                DaemonConnection::connect(&vms_sock)?.open_cell(cid)
            })
            .await;
            return match opened {
                Ok(Ok(c)) => {
                    let cap = c.capacity();
                    let eph = c.is_ephemeral();
                    if keep_open {
                        state.open_cells.lock().await.insert(key, Arc::new(c));
                    } else {
                        // A panic in its drop was printed by the hook; closed either way.
                        let _ = tokio::task::spawn_blocking(move || drop(c)).await;
                    }
                    json!({ "ok": true, "tenant": tenant, "cell": cell, "capacity": cap, "ephemeral": eph })
                }
                Ok(Err(err)) => classify_cladefs_error("OpenCell(race)", &err),
                Err(e) => transient_reply(format!("OpenCell(race) join: {e}")),
            };
        }

        match state.get_or_open_cell(tenant, cell, keep_open).await {
            Ok(c) => {
                let resp = json!({
                    "ok": true,
                    "tenant": c.tenant(),
                    "cell": c.cell(),
                    "capacity": c.capacity(),
                    "ephemeral": c.is_ephemeral(),
                });
                if !keep_open {
                    drop(c);
                    // Temporary open requested: release any cached handle for this cell.
                    let _ = state.close_cell_now(key).await;
                }
                resp
            }
            Err(v) => v,
        }
    }

    async fn op_attach_cell(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        if cell == 0 {
            return transient_reply("AttachCell requires non-zero cell");
        }
        let capacity = req_u64(req, "capacity", DEFAULT_CELL_CAPACITY);
        let token = req_opt_u64(req, "token");
        let kind_str = req_str(req, "kind").unwrap_or("disk");
        let drop_first = req_bool(req, "drop_first", false);
        let place_after = req_bool(req, "place_after", false);

        if drop_first {
            // Whether it was open: closed now either way; no error.
            let _ = state.close_cell_now((tenant, cell)).await;
            if let Ok(mut c) = state.control_client().await {
                // Chaos, best effort: dropped or not, the next step tracks either.
                let _ = tokio::time::timeout(
                    Duration::from_millis(1200),
                    c.drop_cell(proto::DropCellRequest { tenant, cell }),
                )
                .await;
            }
        }

        let mut client = match state.control_client().await {
            Ok(c) => c,
            Err(e) => return transient_reply(e),
        };
        let grpc_req = proto::CreateCellRequest {
            capacity,
            token,
            tenant,
            cell,
            kind: parse_cell_kind(kind_str),
            fsync: parse_fsync_level(req),
            upload_interval_ms: None,
            ephemeral: false,
            force_drop_wal: false,
        };
        match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, client.create_cell(grpc_req)).await {
            Ok(Ok(resp)) => {
                let r = resp.into_inner();
                if place_after && let Some(tok) = token {
                    // Chaos, best effort: placed or not, the next step tracks either.
                    let _ = tokio::time::timeout(
                        Duration::from_millis(1200),
                        client.place_cell(proto::PlaceCellRequest {
                            tenant: r.tenant,
                            cell: r.cell,
                            token: tok,
                            require_fsync: None,
                        }),
                    )
                    .await;
                }
                json!({ "ok": true, "tenant": r.tenant, "cell": r.cell })
            }
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                classify_tonic_status("AttachCell", &status)
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.invalidate_control().await;
                transient_reply("AttachCell timeout")
            }
        }
    }

    async fn op_close_cell(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        let drop_local = req_bool(req, "drop_local", false);
        let was_open = state.close_cell_now((tenant, cell)).await;
        if drop_local && cell != 0 {
            let mut client = match state.control_client().await {
                Ok(c) => c,
                Err(e) => return transient_reply(e),
            };
            match tokio::time::timeout(
                DEFAULT_RPC_TIMEOUT,
                client.drop_cell(proto::DropCellRequest { tenant, cell }),
            )
            .await
            {
                Ok(Ok(_)) => return json!({ "ok": true, "was_open": was_open, "dropped": true }),
                Ok(Err(status)) => {
                    if is_transport_status(&status) {
                        state.invalidate_control().await;
                    }
                    return classify_tonic_status("DropCell", &status);
                }
                // Timed out: answered as a transient failure, naming the call.
                Err(_) => {
                    state.invalidate_control().await;
                    return transient_reply("DropCell timeout");
                }
            }
        }
        json!({ "ok": true, "was_open": was_open, "dropped": false })
    }

    async fn op_delete_cell(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        if cell == 0 {
            return transient_reply("DeleteCell requires non-zero cell");
        }
        let close_first = req_bool(req, "close_first", true);
        let drop_only = req_bool(req, "drop_only", false);
        if close_first {
            // Whether it was open: closed now either way; no error.
            let _ = state.close_cell_now((tenant, cell)).await;
        }
        let mut client = match state.control_client().await {
            Ok(c) => c,
            Err(e) => return transient_reply(e),
        };
        let res = if drop_only {
            tokio::time::timeout(
                DEFAULT_RPC_TIMEOUT,
                client.drop_cell(proto::DropCellRequest { tenant, cell }),
            )
            .await
            .map(|r| r.map(|_| ()))
        } else {
            tokio::time::timeout(
                DEFAULT_RPC_TIMEOUT,
                client.delete_cell(proto::DeleteCellRequest { tenant, cell }),
            )
            .await
            .map(|r| r.map(|_| ()))
        };
        match res {
            Ok(Ok(())) => json!({ "ok": true, "drop_only": drop_only }),
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                classify_tonic_status(if drop_only { "DropCell" } else { "DeleteCell" }, &status)
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.invalidate_control().await;
                transient_reply("DeleteCell timeout")
            }
        }
    }

    async fn op_fork_cell(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        if cell == 0 {
            return transient_reply("ForkCell requires non-zero cell");
        }
        let version = req_u64(req, "version", 0);
        let ephemeral = req_bool(req, "ephemeral", false);
        let warm = req_opt_bool(req, "warm");
        let target_tenant = req_opt_u64(req, "target_tenant");
        let mut client = match state.control_client().await {
            Ok(c) => c,
            Err(e) => return transient_reply(e),
        };
        let grpc_req = proto::ForkCellRequest {
            version,
            tenant,
            cell,
            target_tenant,
            persistent: Some(!ephemeral),
            warm,
            token: if ephemeral { None } else { req_opt_u64(req, "token") },
            capacity: if ephemeral { None } else { req_opt_u64(req, "capacity") },
            fsync: if req_str(req, "fsync").is_some() { parse_fsync_level(req) } else { 0 },
        };
        match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, client.fork_cell(grpc_req)).await {
            Ok(Ok(resp)) => {
                let r = resp.into_inner();
                let cid = CellId { tenant: r.tenant, id: r.cell };
                json!({
                    "ok": true,
                    "tenant": r.tenant,
                    "cell": r.cell,
                    "cell_str": cid.to_string(),
                    "ephemeral": ephemeral,
                    "bucket": state.home_bucket,
                })
            }
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                classify_tonic_status("ForkCell", &status)
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.invalidate_control().await;
                transient_reply("ForkCell timeout")
            }
        }
    }

    async fn op_make_version(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        let keep_last = req_u64(req, "keep_last", 8).min(u32::MAX as u64) as u32;
        if cell == 0 {
            return transient_reply("MakeVersion requires non-zero cell");
        }
        let mut client = match state.control_client().await {
            Ok(c) => c,
            Err(e) => return transient_reply(e),
        };
        let grpc_req = proto::MakeVersionRequest { keep_last, tenant, cell };
        match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, client.make_version(grpc_req)).await {
            Ok(Ok(resp)) => {
                let v = resp.into_inner().version;
                json!({ "ok": true, "version": v, "version_hex": format!("{v:x}") })
            }
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                classify_tonic_status("MakeVersion", &status)
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.invalidate_control().await;
                transient_reply("MakeVersion timeout")
            }
        }
    }

    async fn op_commit_extents(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        if cell == 0 {
            return transient_reply("CommitExtents requires non-zero cell");
        }
        let count = req_u64(req, "count", 2).clamp(1, 16);
        let blocks = req_u64(req, "blocks", 2).clamp(1, 8);
        let seed = req_u64(req, "seed", 1);
        let uploaded = req_bool(req, "uploaded", true);
        let free_old = req_bool(req, "free_old", false);
        let keep_open = req_bool(req, "keep_open", true);

        let key = (tenant, cell);
        let io_lock = state.cell_io_lock(key).await;
        let _guard = io_lock.lock().await;

        let client = match state.get_or_open_cell(tenant, cell, keep_open).await {
            Ok(c) => c,
            Err(v) => return v,
        };
        let info = match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, client.info_async()).await {
            Ok(Ok(info)) => info,
            Ok(Err(errno)) => {
                state.evict_if_lost(key, &client).await;
                return classify_errno("CommitExtents.info", errno);
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.evict_if_lost(key, &client).await;
                return transient_reply("CommitExtents.info timeout");
            }
        };
        let root_bytes = match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, client.root_async()).await
        {
            Ok(Ok(root)) => root,
            Ok(Err(errno)) => {
                state.evict_if_lost(key, &client).await;
                return classify_errno("CommitExtents.root", errno);
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.evict_if_lost(key, &client).await;
                return transient_reply("CommitExtents.root timeout");
            }
        };
        let mut manifest = match Manifest::parse(&root_bytes, client.cell()) {
            Ok(m) => m,
            Err(e) => return fatal_reply("extent_corrupt", format!("CommitExtents root: {e:#}")),
        };
        let mut next_seq =
            manifest.next_own_seq(client.cell(), info.next_sequence.max(info.sequence_floor));
        let mut last_seq = next_seq;
        let mut last_hash = 0u64;
        let mut committed_now = 0u64;

        for i in 0..count {
            let seq = next_seq;
            next_seq += 1;
            let payload = build_extent_payload(client.cell(), seq, blocks, seed);
            let h = fnv1a64(&payload);
            let write_res = tokio::time::timeout(
                DEFAULT_RPC_TIMEOUT,
                client.write_with_barriers_async(
                    ExtentId { cell: client.cell(), sequence: seq },
                    0,
                    &[VolatileSlice::from(payload.as_slice())],
                    WriteBarriers::default(),
                ),
            )
            .await;
            match write_res {
                Ok(Ok(())) => {}
                Ok(Err(errno)) => {
                    state.evict_if_lost(key, &client).await;
                    if committed_now > 0 {
                        return json!({
                            "ok": true,
                            "partial": true,
                            "commits": manifest.commits,
                            "committed_now": committed_now,
                            "last_seq": last_seq,
                            "hash": format!("{last_hash:016x}"),
                            "capacity": info.capacity,
                            "used": info.used,
                            "uploaded": false,
                        });
                    }
                    return classify_errno("CommitExtents.write", errno);
                }
                // Timed out: answered as a transient failure, naming the call.
                Err(_) => {
                    state.evict_if_lost(key, &client).await;
                    return transient_reply("CommitExtents.write timeout");
                }
            }

            let mut next_manifest = manifest.clone();
            let to_free = if free_old && next_manifest.live_count() > 24 {
                next_manifest.pop_oldest()
            } else {
                None
            };
            next_manifest.append_extent(client.cell(), seq, blocks, seed);
            let encoded = next_manifest.encode();
            let commit_mode = if uploaded && (i + 1 == count || count == 1) {
                Commit::Uploaded
            } else {
                Commit::Ordered
            };
            let commit_res = tokio::time::timeout(
                DEFAULT_RPC_TIMEOUT,
                client.commit_async(Some(encoded.as_bytes()), commit_mode),
            )
            .await;
            match commit_res {
                Ok(Ok(())) => {
                    // Free the retired extent only AFTER the new root stops referencing it;
                    // `LocalCell::free` removes the extent from uncommitted in-memory state
                    // immediately, so freeing before a failed `commit` would leave the old root
                    // pointing at an already-freed extent on the same open handle.
                    if let Some((old_owner, old_seq)) = to_free {
                        // Freed or not: the old extent is the cell's to collect either way.
                        let _ = tokio::time::timeout(
                            Duration::from_millis(800),
                            client.free_async(ExtentId { cell: old_owner, sequence: old_seq }),
                        )
                        .await;
                    }
                    manifest = next_manifest;
                    last_seq = seq;
                    last_hash = h;
                    committed_now += 1;
                }
                Ok(Err(errno)) => {
                    state.evict_if_lost(key, &client).await;
                    if committed_now > 0 {
                        return json!({
                            "ok": true,
                            "partial": true,
                            "commits": manifest.commits,
                            "committed_now": committed_now,
                            "last_seq": last_seq,
                            "hash": format!("{last_hash:016x}"),
                            "capacity": info.capacity,
                            "used": info.used,
                            "uploaded": false,
                        });
                    }
                    return classify_errno("CommitExtents.commit", errno);
                }
                // Timed out: answered as a transient failure, naming the call.
                Err(_) => {
                    state.evict_if_lost(key, &client).await;
                    return transient_reply("CommitExtents.commit timeout");
                }
            }
        }

        if !keep_open {
            drop(client);
        }
        json!({
            "ok": true,
            "commits": manifest.commits,
            "committed_now": committed_now,
            "last_seq": last_seq,
            "hash": format!("{last_hash:016x}"),
            "capacity": info.capacity,
            "used": info.used,
            "uploaded": uploaded,
        })
    }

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
        let bytes = raw.as_bytes();
        let nibble = |b: u8| -> Result<u8> {
            match b {
                b'0'..=b'9' => Ok(b - b'0'),
                b'a'..=b'f' => Ok(b - b'a' + 10),
                b'A'..=b'F' => Ok(b - b'A' + 10),
                _ => bail!("invalid hex byte {b}"),
            }
        };
        for pair in bytes.chunks_exact(2) {
            out.push((nibble(pair[0])? << 4) | nibble(pair[1])?);
        }
        Ok(out)
    }

    async fn op_model_alloc_seq(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        if cell == 0 {
            return transient_reply("ModelAllocSeq requires non-zero cell");
        }
        let keep_open = req_bool(req, "keep_open", true);
        let key = (tenant, cell);
        let io_lock = state.cell_io_lock(key).await;
        let _guard = io_lock.lock().await;
        let client = match state.get_or_open_cell(tenant, cell, keep_open).await {
            Ok(c) => c,
            Err(v) => return v,
        };
        let reply = match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, client.info_async()).await {
            Ok(Ok(info)) => json!({
                "ok": true,
                "next_seq": info.next_sequence.max(info.sequence_floor),
                "capacity": info.capacity,
            }),
            Ok(Err(errno)) => {
                state.evict_if_lost(key, &client).await;
                classify_errno("ModelAllocSeq.info", errno)
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.evict_if_lost(key, &client).await;
                transient_reply("ModelAllocSeq.info timeout")
            }
        };
        if !keep_open {
            drop(client);
            // Temporary handle requested: ensure no cached entry survives this call.
            let _ = state.close_cell_now(key).await;
        }
        reply
    }

    async fn op_model_write_commit(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        if cell == 0 {
            return transient_reply("ModelWriteCommit requires non-zero cell");
        }
        let keep_open = req_bool(req, "keep_open", true);
        let Some(writes) = req.get("writes").and_then(Value::as_array) else {
            return transient_reply("ModelWriteCommit requires writes array");
        };
        let mut decoded = Vec::with_capacity(writes.len());
        for entry in writes {
            let seq = req_u64(entry, "seq", 0);
            let uploaded = req_bool(entry, "uploaded", false);
            let Some(hex_str) = req_str(entry, "data_hex") else {
                return transient_reply("ModelWriteCommit entry missing data_hex");
            };
            let data = match decode_hex(hex_str) {
                Ok(d) => d,
                Err(e) => return transient_reply(format!("ModelWriteCommit hex: {e:#}")),
            };
            decoded.push((seq, data, uploaded));
        }

        let key = (tenant, cell);
        let io_lock = state.cell_io_lock(key).await;
        let _guard = io_lock.lock().await;
        let client = match state.get_or_open_cell(tenant, cell, keep_open).await {
            Ok(c) => c,
            Err(v) => return v,
        };

        let mut told = Vec::new();
        let mut asked = Vec::new();
        for (seq, payload, uploaded) in decoded {
            asked.push(seq);
            let write_res = tokio::time::timeout(
                DEFAULT_RPC_TIMEOUT,
                client.write_with_barriers_async(
                    ExtentId { cell: client.cell(), sequence: seq },
                    0,
                    &[VolatileSlice::from(payload.as_slice())],
                    WriteBarriers::default(),
                ),
            )
            .await;
            match write_res {
                Ok(Ok(())) => {}
                Ok(Err(errno)) => {
                    state.evict_if_lost(key, &client).await;
                    if !keep_open {
                        drop(client);
                        // Temporary handle requested: ensure no cached entry survives this call.
                        let _ = state.close_cell_now(key).await;
                    }
                    let mut reply = classify_errno("ModelWriteCommit.write", errno);
                    reply["told"] = json!(told);
                    reply["asked"] = json!(asked);
                    reply["at_commit"] = json!(false);
                    reply["raw_errno"] = json!(errno.raw());
                    return reply;
                }
                // Timed out: answered as a transient failure, preserving partial progress.
                Err(_) => {
                    state.evict_if_lost(key, &client).await;
                    if !keep_open {
                        drop(client);
                        // Temporary handle requested: ensure no cached entry survives this call.
                        let _ = state.close_cell_now(key).await;
                    }
                    return json!({
                        "ok": false,
                        "fatal": false,
                        "errno": "ETIMEDOUT",
                        "raw_errno": Errno::ETIMEDOUT.raw(),
                        "at_commit": false,
                        "told": told,
                        "asked": asked,
                        "error": "ModelWriteCommit.write timeout",
                    });
                }
            }
            let commit_mode = if uploaded { Commit::Uploaded } else { Commit::Ordered };
            let commit_res =
                tokio::time::timeout(DEFAULT_RPC_TIMEOUT, client.commit_async(None, commit_mode))
                    .await;
            match commit_res {
                Ok(Ok(())) => {
                    asked.pop();
                    told.push(json!({ "seq": seq, "uploaded": uploaded }));
                }
                Ok(Err(errno)) => {
                    state.evict_if_lost(key, &client).await;
                    if !keep_open {
                        drop(client);
                        // Temporary handle requested: ensure no cached entry survives this call.
                        let _ = state.close_cell_now(key).await;
                    }
                    let mut reply = classify_errno("ModelWriteCommit.commit", errno);
                    reply["told"] = json!(told);
                    reply["asked"] = json!(asked);
                    reply["at_commit"] = json!(true);
                    reply["raw_errno"] = json!(errno.raw());
                    return reply;
                }
                // Timed out: commit outcome is ambiguous; return asked so model marks unsure.
                Err(_) => {
                    state.evict_if_lost(key, &client).await;
                    if !keep_open {
                        drop(client);
                        // Temporary handle requested: ensure no cached entry survives this call.
                        let _ = state.close_cell_now(key).await;
                    }
                    return json!({
                        "ok": false,
                        "fatal": false,
                        "errno": "ETIMEDOUT",
                        "raw_errno": Errno::ETIMEDOUT.raw(),
                        "at_commit": true,
                        "told": told,
                        "asked": asked,
                        "error": "ModelWriteCommit.commit timeout",
                    });
                }
            }
        }
        if !keep_open {
            drop(client);
            // Temporary handle requested: ensure no cached entry survives this call.
            let _ = state.close_cell_now(key).await;
        }
        json!({ "ok": true, "told": told, "asked": asked })
    }

    async fn op_model_free_commit(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        let ext_cell = req_u64(req, "ext_cell", cell);
        let ext_seq = req_u64(req, "ext_seq", 0);
        let uploaded = req_bool(req, "uploaded", false);
        let keep_open = req_bool(req, "keep_open", true);
        if cell == 0 || ext_seq == 0 {
            return transient_reply("ModelFreeCommit requires non-zero cell and ext_seq");
        }
        let key = (tenant, cell);
        let io_lock = state.cell_io_lock(key).await;
        let _guard = io_lock.lock().await;
        let client = match state.get_or_open_cell(tenant, cell, keep_open).await {
            Ok(c) => c,
            Err(v) => return v,
        };
        let ext = ExtentId { cell: ext_cell, sequence: ext_seq };
        match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, client.free_async(ext)).await {
            Ok(Ok(())) => {}
            Ok(Err(errno)) => {
                state.evict_if_lost(key, &client).await;
                if !keep_open {
                    drop(client);
                    // Temporary handle requested: ensure no cached entry survives this call.
                    let _ = state.close_cell_now(key).await;
                }
                let mut reply = classify_errno("ModelFreeCommit.free", errno);
                reply["at_commit"] = json!(false);
                reply["raw_errno"] = json!(errno.raw());
                return reply;
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.evict_if_lost(key, &client).await;
                if !keep_open {
                    drop(client);
                    // Temporary handle requested: ensure no cached entry survives this call.
                    let _ = state.close_cell_now(key).await;
                }
                return json!({
                    "ok": false,
                    "fatal": false,
                    "errno": "ETIMEDOUT",
                    "raw_errno": Errno::ETIMEDOUT.raw(),
                    "at_commit": false,
                    "error": "ModelFreeCommit.free timeout",
                });
            }
        }
        let commit_mode = if uploaded { Commit::Uploaded } else { Commit::Ordered };
        let reply =
            match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, client.commit_async(None, commit_mode))
                .await
            {
                Ok(Ok(())) => json!({ "ok": true, "uploaded": uploaded }),
                Ok(Err(errno)) => {
                    state.evict_if_lost(key, &client).await;
                    let mut reply = classify_errno("ModelFreeCommit.commit", errno);
                    reply["at_commit"] = json!(true);
                    reply["raw_errno"] = json!(errno.raw());
                    reply
                }
                // Timed out: commit outcome is ambiguous; driver marks extent unsure.
                Err(_) => {
                    state.evict_if_lost(key, &client).await;
                    json!({
                        "ok": false,
                        "fatal": false,
                        "errno": "ETIMEDOUT",
                        "raw_errno": Errno::ETIMEDOUT.raw(),
                        "at_commit": true,
                        "error": "ModelFreeCommit.commit timeout",
                    })
                }
            };
        if !keep_open {
            drop(client);
            // Temporary handle requested: ensure no cached entry survives this call.
            let _ = state.close_cell_now(key).await;
        }
        reply
    }

    async fn op_model_read_extents(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        if cell == 0 {
            return transient_reply("ModelReadExtents requires non-zero cell");
        }
        let keep_open = req_bool(req, "keep_open", true);
        let force_reopen = req_bool(req, "force_reopen", false);
        let Some(extents) = req.get("extents").and_then(Value::as_array) else {
            return transient_reply("ModelReadExtents requires extents array");
        };
        let key = (tenant, cell);
        let io_lock = state.cell_io_lock(key).await;
        let _guard = io_lock.lock().await;
        let client = if force_reopen {
            match reopen_cell_fresh(state, key, None, keep_open, "ModelReadExtents").await {
                Ok(c) => c,
                Err(v) => return v,
            }
        } else {
            match state.get_or_open_cell(tenant, cell, keep_open).await {
                Ok(c) => c,
                Err(v) => return v,
            }
        };

        let mut results = Vec::with_capacity(extents.len());
        for entry in extents {
            let ext_cell = req_u64(entry, "cell", cell);
            let ext_seq = req_u64(entry, "seq", 0);
            let len = usize::try_from(req_u64(entry, "len", 4096)).unwrap_or(4096);
            let mut buf = vec![0u8; len];
            let read_res = {
                let mut slices = [VolatileSliceMut::from(buf.as_mut_slice())];
                tokio::time::timeout(
                    DEFAULT_RPC_TIMEOUT,
                    client.read_async(
                        ExtentId { cell: ext_cell, sequence: ext_seq },
                        0,
                        &mut slices,
                    ),
                )
                .await
            };
            match read_res {
                Ok(Ok(())) => {
                    results.push(json!({
                        "cell": ext_cell,
                        "seq": ext_seq,
                        "status": "ok",
                        "data_hex": encode_hex(&buf),
                    }));
                }
                Ok(Err(Errno::ENOENT)) => {
                    results.push(json!({
                        "cell": ext_cell,
                        "seq": ext_seq,
                        "status": "enoent",
                        "errno": "ENOENT",
                        "raw_errno": Errno::ENOENT.raw(),
                    }));
                }
                Ok(Err(errno)) => {
                    state.evict_if_lost(key, &client).await;
                    if is_fatal_errno(errno) {
                        if !keep_open {
                            drop(client);
                            // Temporary handle requested: ensure no cached entry survives this call.
                            let _ = state.close_cell_now(key).await;
                        }
                        return classify_errno("ModelReadExtents.read", errno);
                    }
                    results.push(json!({
                        "cell": ext_cell,
                        "seq": ext_seq,
                        "status": "err",
                        "errno": errno.name().unwrap_or("UNKNOWN"),
                        "raw_errno": errno.raw(),
                    }));
                }
                // Timed out: report ETIMEDOUT to the independent driver oracle.
                Err(_) => {
                    state.evict_if_lost(key, &client).await;
                    results.push(json!({
                        "cell": ext_cell,
                        "seq": ext_seq,
                        "status": "err",
                        "errno": "ETIMEDOUT",
                        "raw_errno": Errno::ETIMEDOUT.raw(),
                    }));
                }
            }
        }
        if !keep_open {
            drop(client);
            // Temporary handle requested: ensure no cached entry survives this call.
            let _ = state.close_cell_now(key).await;
        }
        json!({ "ok": true, "results": results })
    }

    async fn read_info_and_manifest(
        state: &AgentState,
        key: (u64, u64),
        client: &Arc<CellClient>,
        op: &str,
    ) -> std::result::Result<(cladefs::ExtentInfo, Manifest), Value> {
        let (tenant, cell) = key;
        let info = match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, client.info_async()).await {
            Ok(Ok(info)) => info,
            Ok(Err(errno)) => {
                state.evict_if_lost(key, client).await;
                return Err(classify_errno(&format!("{op}.info"), errno));
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.evict_if_lost(key, client).await;
                return Err(transient_reply(format!("{op}.info timeout")));
            }
        };
        let root_bytes = match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, client.root_async()).await
        {
            Ok(Ok(root)) => root,
            Ok(Err(errno)) => {
                state.evict_if_lost(key, client).await;
                return Err(classify_errno(&format!("{op}.root"), errno));
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.evict_if_lost(key, client).await;
                return Err(transient_reply(format!("{op}.root timeout")));
            }
        };
        let manifest = match Manifest::parse(&root_bytes, client.cell()) {
            Ok(m) => m,
            Err(e) => {
                return Err(fatal_reply(
                    "extent_corrupt",
                    format!("{op} root {tenant}/{cell}: {e:#}"),
                ));
            }
        };
        Ok((info, manifest))
    }

    /// Waits for the cell, which no VM has, to leave the daemon's memory, as it does once it is
    /// uploaded: whoever opens it then has it as the bucket's head says. A transient failure if it
    /// stays, as with the bucket out of reach. An ephemeral one, which has no head, always does.
    async fn left_memory(
        state: &AgentState,
        (tenant, cell): (u64, u64),
        op: &str,
    ) -> std::result::Result<(), Value> {
        let deadline = Instant::now() + LEFT_MEMORY_WITHIN;
        loop {
            let mut control = state.control_client().await.map_err(transient_reply)?;
            let listing = control.list_cells(proto::ListCellsRequest {});
            match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, listing).await {
                Ok(Ok(listed)) => {
                    let cells = listed.into_inner().stores;
                    let here = cells.iter().find(|one| (one.tenant, one.cell) == (tenant, cell));
                    if here.and_then(|one| one.stat.as_ref()).is_none_or(|stat| stat.ephemeral) {
                        return Ok(());
                    }
                }
                Ok(Err(status)) => {
                    if is_transport_status(&status) {
                        state.invalidate_control().await;
                    }
                    return Err(classify_tonic_status("ListCells", &status));
                }
                Err(_elapsed) => {
                    state.invalidate_control().await;
                    return Err(transient_reply("ListCells timeout"));
                }
            }
            if Instant::now() >= deadline {
                return Err(transient_reply(format!("{op}: {tenant}/{cell} is in memory still")));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Opens the cell on a connection of its own.
    async fn opened(
        state: &AgentState,
        (tenant, cell): (u64, u64),
        op: &str,
    ) -> std::result::Result<Arc<CellClient>, Value> {
        let vms_sock = state.vms_sock.clone();
        let cid = CellId { tenant, id: cell };
        let opened = tokio::task::spawn_blocking(move || {
            DaemonConnection::connect(&vms_sock)?.open_cell(cid)
        })
        .await;
        match opened {
            Ok(Ok(client)) => Ok(Arc::new(client)),
            Ok(Err(err)) if matches!(err.errno(), Some(Errno::ESTALE | Errno::ENOENT)) => {
                let errno_name = err.errno().and_then(Errno::name).unwrap_or("ESTALE");
                Err(json!({
                    "ok": false,
                    "fatal": false,
                    "stale_fenced": true,
                    "errno": errno_name,
                    "error": format!("{op} reopen fenced/gone: {err:#}"),
                }))
            }
            Ok(Err(err)) => Err(classify_cladefs_error(&format!("{op}.reopen"), &err)),
            Err(e) => Err(transient_reply(format!("{op}.reopen join: {e}"))),
        }
    }

    /// Opens the cell anew, as the bucket's head says ([`left_memory`]), `client` and any other
    /// connection of the agent's to it closed.
    async fn reopen_cell_fresh(
        state: &AgentState,
        key: (u64, u64),
        client: Option<Arc<CellClient>>,
        keep_open: bool,
        op: &str,
    ) -> std::result::Result<Arc<CellClient>, Value> {
        // One just made waits in memory for its VM, which comes and goes here.
        let came = opened(state, key, op).await?;
        let cached = state.take_open_cell(key).await;
        // Dropping the last reference to a client closes its connection, which may block.
        let _ = tokio::task::spawn_blocking(move || drop((cached, client, came))).await;
        left_memory(state, key, op).await?;
        let fresh = opened(state, key, op).await?;
        if keep_open {
            state.open_cells.lock().await.insert(key, Arc::clone(&fresh));
        }
        Ok(fresh)
    }

    async fn op_verify_extents(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        if cell == 0 {
            return transient_reply("VerifyExtents requires non-zero cell");
        }
        let expected_min_commits = req_u64(req, "expected_min_commits", 0);
        let expected_min_size = req_u64(req, "expected_min_size", 0);
        let strict_min = req_bool(req, "strict_min", false);
        let force_reopen = req_bool(req, "force_reopen", false);
        let max_extents = req_u64(req, "max_extents", 24).clamp(1, 256) as usize;
        let keep_open = req_bool(req, "keep_open", true);

        let key = (tenant, cell);
        let io_lock = state.cell_io_lock(key).await;
        let _guard = io_lock.lock().await;

        let mut client = if force_reopen {
            match reopen_cell_fresh(state, key, None, keep_open, "VerifyExtents").await {
                Ok(c) => c,
                Err(v) => return v,
            }
        } else {
            match state.get_or_open_cell(tenant, cell, keep_open).await {
                Ok(c) => c,
                Err(v) => return v,
            }
        };
        let (mut info, mut manifest) =
            match read_info_and_manifest(state, key, &client, "VerifyExtents").await {
                Ok(pair) => pair,
                Err(v) => return v,
            };

        // CladeFS reads of a cell in the daemon's memory are purely local and do not re-read the
        // bucket head: a host fenced by another owner legally serves its pre-fencing state until
        // its next upload, or until the cell leaves its memory.
        // Whenever an apparent size or commit regression is observed (and we haven't already
        // forced a bucket-checked reopen above), force a close and fresh bucket-checked reopen
        // before reporting `DATA_LOSS`. If reopening fails with `ESTALE` or `ENOENT`, this host
        // was merely holding a fenced stale handle; if reopening succeeds and still observes
        // `< expected_min`, the regression is confirmed against the bucket head.
        let looks_regressed = (expected_min_size > 0 && info.capacity < expected_min_size)
            || (expected_min_commits > 0 && manifest.commits < expected_min_commits);
        if !force_reopen && looks_regressed {
            client = match reopen_cell_fresh(state, key, Some(client), keep_open, "VerifyExtents")
                .await
            {
                Ok(c) => c,
                Err(v) => return v,
            };
            (info, manifest) =
                match read_info_and_manifest(state, key, &client, "VerifyExtents.reopen").await {
                    Ok(pair) => pair,
                    Err(v) => return v,
                };
        }

        if strict_min && info.capacity < expected_min_size {
            return fatal_reply(
                "size_regression",
                format!(
                    "DATA_LOSS size regression on cell {tenant}/{cell}: got {} < expected_min_size {}",
                    info.capacity, expected_min_size
                ),
            );
        }
        if strict_min && manifest.commits < expected_min_commits {
            return fatal_reply(
                "data_loss",
                format!(
                    "DATA_LOSS commit regression on cell {tenant}/{cell}: got {} < expected_min_commits {}",
                    manifest.commits, expected_min_commits
                ),
            );
        }

        // Gather up to `max_extents` committed extents (prioritizing newest + oldest).
        let mut to_check: Vec<(u64, u64, u64, u64)> = Vec::new();
        for run in manifest.runs.iter().rev() {
            let mut seq = run.end;
            loop {
                to_check.push((run.owner_cell, seq, run.blocks, run.seed));
                if to_check.len() >= max_extents || seq == run.start {
                    break;
                }
                seq -= 1;
            }
            if to_check.len() >= max_extents {
                break;
            }
        }
        if let Some(first) = manifest.runs.front() {
            let entry = (first.owner_cell, first.start, first.blocks, first.seed);
            if !to_check.contains(&entry) {
                to_check.push(entry);
            }
        }

        let mut verified = 0u64;
        for (owner_cell, seq, blocks, seed) in to_check {
            let len = usize::try_from(blocks.max(1)).expect("blocks fits usize") * BLOCK_SIZE;
            let mut buf = vec![0u8; len];
            let read_res = {
                let mut slices = [VolatileSliceMut::from(buf.as_mut_slice())];
                tokio::time::timeout(
                    DEFAULT_RPC_TIMEOUT,
                    client.read_async(ExtentId { cell: owner_cell, sequence: seq }, 0, &mut slices),
                )
                .await
            };
            match read_res {
                Ok(Ok(())) => {
                    if let Err(err) = verify_extent_payload(&buf, owner_cell, seq, blocks, seed) {
                        return fatal_reply(
                            "extent_corrupt",
                            format!("VerifyExtents cell {tenant}/{cell}: {err:#}"),
                        );
                    }
                    verified += 1;
                }
                Ok(Err(Errno::ENOENT)) => {
                    return fatal_reply(
                        "extent_corrupt",
                        format!(
                            "CORRUPT missing committed extent ({owner_cell}, {seq}) in cell {tenant}/{cell} (commits={})",
                            manifest.commits
                        ),
                    );
                }
                Ok(Err(errno)) => {
                    state.evict_if_lost(key, &client).await;
                    return classify_errno("VerifyExtents.read", errno);
                }
                // Timed out: answered as a transient failure, naming the call.
                Err(_) => {
                    state.evict_if_lost(key, &client).await;
                    return transient_reply("VerifyExtents.read timeout");
                }
            }
        }

        if !keep_open {
            drop(client);
        }
        json!({
            "ok": true,
            "commits": manifest.commits,
            "verified_extents": verified,
            "capacity": info.capacity,
            "used": info.used,
        })
    }

    async fn sync_cell_rpc_only(state: &AgentState, tenant: u64, cell: u64) -> Value {
        let mut client = match state.control_client().await {
            Ok(c) => c,
            Err(e) => return transient_reply(e),
        };
        match tokio::time::timeout(
            DEFAULT_RPC_TIMEOUT,
            client.sync_cell(proto::SyncCellRequest { tenant, cell }),
        )
        .await
        {
            Ok(Ok(_)) => json!({ "ok": true }),
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                classify_tonic_status("SyncCell", &status)
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.invalidate_control().await;
                transient_reply("SyncCell timeout")
            }
        }
    }

    async fn read_live_manifest_commits(
        state: &AgentState,
        key: (u64, u64),
        client: &Arc<CellClient>,
    ) -> std::result::Result<u64, Value> {
        let root_bytes = match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, client.root_async()).await
        {
            Ok(Ok(root)) => root,
            Ok(Err(errno)) => {
                state.evict_if_lost(key, client).await;
                return Err(classify_errno("SyncCell.root", errno));
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.evict_if_lost(key, client).await;
                return Err(transient_reply("SyncCell.root timeout"));
            }
        };
        let (tenant, cell) = key;
        match Manifest::parse(&root_bytes, client.cell()) {
            Ok(m) => Ok(m.commits),
            Err(e) => {
                Err(fatal_reply("extent_corrupt", format!("SyncCell root {tenant}/{cell}: {e:#}")))
            }
        }
    }

    async fn finish_tracked_sync(
        state: &AgentState,
        key: (u64, u64),
        tracked: Option<&Arc<CellClient>>,
        before_commits: Option<u64>,
        flush_succeeded: bool,
        sync_rpc_ok: bool,
        mut resp: Value,
    ) -> Value {
        let (tenant, cell) = key;
        if (!flush_succeeded && !sync_rpc_ok)
            || resp.get("fatal").and_then(Value::as_bool) == Some(true)
        {
            return resp;
        }
        let (Some(before), Some(open)) = (before_commits, tracked) else {
            return resp;
        };
        if open.daemon_lost() {
            // An acknowledged `Commit::Uploaded` on `open` already proved `before` bucket-durable
            // before the connection was lost.
            if flush_succeeded {
                resp["synced_commits"] = json!(before);
            }
            return resp;
        }
        // When only the control-plane `SyncCell` succeeded (not `open.commit_async(Uploaded)`),
        // report `synced_commits` only if the same live daemon connection stayed up across the
        // sync, guaranteeing no crash-restart dropped un-uploaded `Commit::Ordered` commits
        // between reading `before_commits` and completing the durability barrier. On the same live
        // handle under `cell_io_lock`, a smaller commit count is a real regression and a fatal root
        // parse/read error must never be masked by a successful sync reply.
        match read_live_manifest_commits(state, key, open).await {
            Ok(after) if after < before => fatal_reply(
                "data_loss",
                format!(
                    "DATA_LOSS root commit regression across sync on cell {tenant}/{cell}: after={after} < before={before}"
                ),
            ),
            Ok(_after) => {
                resp["synced_commits"] = json!(before);
                resp
            }
            Err(err_val) if err_val.get("fatal").and_then(Value::as_bool) == Some(true) => err_val,
            Err(_transient) => {
                if flush_succeeded {
                    resp["synced_commits"] = json!(before);
                }
                resp
            }
        }
    }

    async fn drop_ephemeral_client(client: Option<Arc<CellClient>>) {
        if let Some(client) = client {
            // Drop on a blocking thread so if this was a temporary handle (not cached in
            // `state.open_cells`), closing the vms.sock fd completes cleanly before returning.
            let _ = tokio::task::spawn_blocking(move || drop(client)).await;
        }
    }

    async fn op_upload_cell(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        if cell == 0 {
            return transient_reply("UploadCell requires non-zero cell");
        }
        let track_commits = req_bool(req, "track_commits", false);
        let key = (tenant, cell);
        let io_lock = state.cell_io_lock(key).await;
        let _guard = io_lock.lock().await;

        // Pass `keep_open = false` when sampling so an already-cached handle stays cached, while a
        // closed cell is only opened temporarily and released before returning (avoiding `EBUSY`
        // on a subsequent in-place `PlaceCell`).
        let tracked = if track_commits {
            match state.get_or_open_cell(tenant, cell, false).await {
                Ok(c) => Some(c),
                Err(v) => {
                    if v.get("fatal").and_then(Value::as_bool) == Some(true) {
                        return v;
                    }
                    None
                }
            }
        } else {
            state.open_cells.lock().await.get(&key).cloned().filter(|c| !c.daemon_lost())
        };
        let mut before_commits = None;
        if track_commits && let Some(open) = tracked.as_ref() {
            match read_live_manifest_commits(state, key, open).await {
                Ok(commits) => before_commits = Some(commits),
                Err(v) => {
                    if v.get("fatal").and_then(Value::as_bool) == Some(true) {
                        drop_ephemeral_client(tracked).await;
                        return v;
                    }
                }
            }
        }

        // If held open locally, flush via Commit::Uploaded first.
        let mut flush_succeeded = false;
        if let Some(open) = tracked.as_ref()
            && !open.daemon_lost()
        {
            match tokio::time::timeout(
                DEFAULT_RPC_TIMEOUT,
                open.commit_async(None, Commit::Uploaded),
            )
            .await
            {
                Ok(Ok(())) => {
                    flush_succeeded = true;
                }
                Ok(Err(errno)) => {
                    state.evict_if_lost(key, open).await;
                    if is_fatal_errno(errno) {
                        drop_ephemeral_client(tracked).await;
                        return classify_errno("UploadCell.commit", errno);
                    }
                }
                // Timed out under faults: this check skipped; a fatal answer is checked above.
                Err(_) => {}
            }
        }
        let resp = sync_cell_rpc_only(state, tenant, cell).await;
        // Either an acknowledged `Commit::Uploaded` OR a successful `SyncCell` confirms that every
        // commit ordered before the barrier is bucket-durable.
        let sync_rpc_ok = resp.get("ok").and_then(Value::as_bool) == Some(true);
        let out = finish_tracked_sync(
            state,
            key,
            tracked.as_ref(),
            before_commits,
            flush_succeeded,
            sync_rpc_ok,
            resp,
        )
        .await;
        drop_ephemeral_client(tracked).await;
        out
    }

    async fn op_sync_cell(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        if cell == 0 {
            return transient_reply("SyncCell requires non-zero cell");
        }
        let track_commits = req_bool(req, "track_commits", false);
        if !track_commits {
            return sync_cell_rpc_only(state, tenant, cell).await;
        }
        let key = (tenant, cell);
        let io_lock = state.cell_io_lock(key).await;
        let _guard = io_lock.lock().await;
        let tracked = match state.get_or_open_cell(tenant, cell, false).await {
            Ok(c) => Some(c),
            Err(v) => {
                if v.get("fatal").and_then(Value::as_bool) == Some(true) {
                    return v;
                }
                None
            }
        };
        let mut before_commits = None;
        if let Some(open) = tracked.as_ref() {
            match read_live_manifest_commits(state, key, open).await {
                Ok(commits) => before_commits = Some(commits),
                Err(v) => {
                    if v.get("fatal").and_then(Value::as_bool) == Some(true) {
                        drop_ephemeral_client(tracked).await;
                        return v;
                    }
                }
            }
        }
        let resp = sync_cell_rpc_only(state, tenant, cell).await;
        let sync_rpc_ok = resp.get("ok").and_then(Value::as_bool) == Some(true);
        let out = finish_tracked_sync(
            state,
            key,
            tracked.as_ref(),
            before_commits,
            false,
            sync_rpc_ok,
            resp,
        )
        .await;
        drop_ephemeral_client(tracked).await;
        out
    }

    async fn op_stat_cell(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        if cell == 0 {
            return transient_reply("StatCell requires non-zero cell");
        }
        let mut client = match state.control_client().await {
            Ok(c) => c,
            Err(e) => return transient_reply(e),
        };
        match tokio::time::timeout(
            DEFAULT_RPC_TIMEOUT,
            client.stat_cell(proto::StatCellRequest { tenant, cell }),
        )
        .await
        {
            Ok(Ok(resp)) => {
                let s = resp.into_inner();
                json!({
                    "ok": true,
                    "tenant": s.tenant,
                    "cell": s.cell,
                    "capacity": s.capacity,
                    "used": s.used,
                    "committed": s.committed,
                    "uploaded": s.uploaded,
                    "open": s.open,
                    "ephemeral": s.ephemeral,
                    "placement_token": s.placement_token,
                })
            }
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                classify_tonic_status("StatCell", &status)
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.invalidate_control().await;
                transient_reply("StatCell timeout")
            }
        }
    }

    async fn op_warm_version(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        let version = req_u64(req, "version", 0);
        if cell == 0 || version == 0 {
            return transient_reply("WarmVersion requires non-zero cell and version");
        }
        let mut client = match state.control_client().await {
            Ok(c) => c,
            Err(e) => return transient_reply(e),
        };
        let grpc_req = proto::WarmVersionRequest {
            tenant,
            cell,
            version,
            target_tenant: req_opt_u64(req, "target_tenant"),
        };
        match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, client.warm_version(grpc_req)).await {
            Ok(Ok(resp)) => json!({ "ok": true, "scheduled": resp.into_inner().scheduled }),
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                classify_tonic_status("WarmVersion", &status)
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.invalidate_control().await;
                transient_reply("WarmVersion timeout")
            }
        }
    }

    async fn op_shrink_memory(state: &AgentState, req: &Value) -> Value {
        let tenant = req_opt_u64(req, "tenant").filter(|&t| t != 0);
        let target_bytes = req_u64(req, "target_bytes", 0);
        let mut client = match state.control_client().await {
            Ok(c) => c,
            Err(e) => return transient_reply(e),
        };
        let grpc_req = proto::ShrinkMemoryRequest { tenant, target_bytes };
        match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, client.shrink_memory(grpc_req)).await {
            Ok(Ok(resp)) => json!({ "ok": true, "bytes": resp.into_inner().bytes }),
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                classify_tonic_status("ShrinkMemory", &status)
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.invalidate_control().await;
                transient_reply("ShrinkMemory timeout")
            }
        }
    }

    async fn op_place_cell(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        let token = req_u64(req, "token", 1);
        if cell == 0 {
            return transient_reply("PlaceCell requires non-zero cell");
        }
        let mut client = match state.control_client().await {
            Ok(c) => c,
            Err(e) => return transient_reply(e),
        };
        let grpc_req = proto::PlaceCellRequest { token, tenant, cell, require_fsync: None };
        match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, client.place_cell(grpc_req)).await {
            Ok(Ok(_)) => json!({ "ok": true, "token": token }),
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                classify_tonic_status("PlaceCell", &status)
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.invalidate_control().await;
                transient_reply("PlaceCell timeout")
            }
        }
    }

    /// A step of the move of an ephemeral cell, each asked of the host it is for: `incarnation` of
    /// the target, `plan` of the source, `pre-copy` of the target, `start` of the source, `receive`
    /// of the target; then, of the source, `abort`, which says whether the cell has moved, and
    /// `finish`, if it has.
    async fn op_migrate_cell(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        let phase = req_str(req, "phase").unwrap_or("incarnation");
        let moving = req_str(req, "move").and_then(CellMove::from_hex);
        let mut client = match state.control_client().await {
            Ok(c) => c,
            Err(e) => return transient_reply(e),
        };
        let client = &mut client;
        let stepped = async {
            let done = json!({ "ok": true, "phase": phase });
            match (phase, moving) {
                ("incarnation", _) => {
                    let incarnation = cell_move::incarnation(client).await?.into_inner();
                    Ok(json!({ "ok": true, "phase": phase, "incarnation": incarnation }))
                }
                ("plan", _) => {
                    let peer = req_str(req, "peer").unwrap_or_default();
                    let moved = cladefs::CellId { tenant, id: cell };
                    let source_token = req_u64(req, "source_token", 0);
                    let target_token = req_u64(req, "target_token", 0);
                    let moving = if source_token != 0 && target_token != 0 {
                        CellMove::new_persistent(moved, peer, source_token, target_token)
                    } else {
                        let source = cell_move::incarnation(client).await?.into_inner();
                        let target = req_u64(req, "incarnation", 0);
                        CellMove::new(moved, (source, peer), target)
                    };
                    moving.allow(client).await?;
                    Ok(json!({ "ok": true, "phase": phase, "move": moving.to_hex() }))
                }
                ("pre-copy", Some(moving)) => moving.pre_copy(client, 2).await.map(|_| done),
                ("quiesce", Some(mut moving)) => {
                    // Quiesce while open if live; if already closed (ENOENT), leave committed=0.
                    match moving.quiesce(client).await {
                        Ok(_) => {}
                        Err(status) if control::errno(&status) == Some(Errno::ENOENT) => {}
                        Err(status) => return Err(status),
                    }
                    Ok(json!({ "ok": true, "phase": phase, "move": moving.to_hex() }))
                }
                ("start", Some(mut moving)) => {
                    // Whether it was open: closed now either way; no error.
                    let _ = state.close_cell_now((tenant, cell)).await;
                    moving.start(client).await?;
                    Ok(json!({ "ok": true, "phase": phase, "move": moving.to_hex() }))
                }
                ("receive", Some(moving)) => moving.receive(client).await.map(|_| done),
                ("finish", Some(moving)) => moving.finish(client).await.map(|_| done),
                ("abort", Some(moving)) => match moving.abort(client).await {
                    Ok(_) => Ok(json!({ "ok": true, "phase": phase, "moved": false })),
                    Err(status) if control::errno(&status) == Some(Errno::EEXIST) => {
                        Ok(json!({ "ok": true, "phase": phase, "moved": true }))
                    }
                    Err(status) => Err(status),
                },
                _ => Ok(transient_reply(format!("MigrateCell({phase:?}) requires its move"))),
            }
        };
        match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, stepped).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                classify_tonic_status(&format!("MigrateCell({phase})"), &status)
            }
            // Timed out: answered as a transient failure, naming the step.
            Err(_) => {
                state.invalidate_control().await;
                transient_reply(format!("MigrateCell({phase}) timeout"))
            }
        }
    }

    async fn op_resize_cell(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        let capacity = req_u64(req, "capacity", 0);
        if cell == 0 || capacity == 0 {
            return transient_reply("ResizeCell requires non-zero cell and capacity");
        }
        let mut client = match state.control_client().await {
            Ok(c) => c,
            Err(e) => return transient_reply(e),
        };
        let grpc_req = proto::ResizeCellRequest { capacity, tenant, cell };
        match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, client.resize_cell(grpc_req)).await {
            Ok(Ok(_)) => json!({ "ok": true, "capacity": capacity }),
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                classify_tonic_status("ResizeCell", &status)
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.invalidate_control().await;
                transient_reply("ResizeCell timeout")
            }
        }
    }

    // -------------------------------------------------------------------------
    // F_DISK pmem-window + GUEST_STREAM(disk=true) + UNMAP discard + online ResizeCell
    // -------------------------------------------------------------------------

    fn open_userfaultfd(wp: bool) -> Result<File> {
        const fn ioc(dir: u64, nr: u64, size: usize) -> u64 {
            (dir << 30) | ((size as u64) << 16) | (0xaa << 8) | nr
        }
        const UFFD_FEATURE_EVENT_REMAP: u64 = 1 << 2;
        const UFFD_FEATURE_WP_HUGETLBFS_SHMEM: u64 = 1 << 12;
        const UFFD_FEATURE_WP_UNPOPULATED: u64 = 1 << 13;
        #[repr(C)]
        struct Api {
            api: u64,
            features: u64,
            ioctls: u64,
        }
        let device = OpenOptions::new().read(true).write(true).open("/dev/userfaultfd")?;
        // SAFETY: `USERFAULTFD_IOC_NEW` creates a new userfaultfd owned exclusively by this process.
        let fd = unsafe {
            libc::ioctl(device.as_raw_fd(), ioc(0, 0, 0) as _, libc::O_CLOEXEC | libc::O_NONBLOCK)
        };
        if fd < 0 {
            bail!("USERFAULTFD_IOC_NEW failed: {}", std::io::Error::last_os_error());
        }
        // SAFETY: `fd` is a freshly created valid descriptor owned by this process.
        let uffd = unsafe { File::from_raw_fd(fd) };
        let features = if wp {
            UFFD_FEATURE_EVENT_REMAP | UFFD_FEATURE_WP_HUGETLBFS_SHMEM | UFFD_FEATURE_WP_UNPOPULATED
        } else {
            0
        };
        let mut api = Api { api: 0xaa, features, ioctls: 0 };
        // SAFETY: `UFFDIO_API` operates on a valid mutable `Api` struct on the open uffd.
        let rc =
            unsafe { libc::ioctl(fd, ioc(3, 0x3f, std::mem::size_of::<Api>()) as _, &mut api) };
        if rc != 0 {
            bail!("UFFDIO_API failed: {}", std::io::Error::last_os_error());
        }
        Ok(uffd)
    }

    fn reserve_memory(size: u64) -> Result<NonNull<u8>> {
        // SAFETY: Reserves an anonymous private address range owned exclusively by this process.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            bail!("mmap({size}) failed: {}", std::io::Error::last_os_error());
        }
        NonNull::new(base.cast()).context("mmap returned null")
    }

    struct MultiRegionVmm {
        regions: Vec<(NonNull<u8>, u64)>,
        uffd: Option<File>,
        wp: bool,
        stream: UnixStream,
        send_lock: std::sync::Mutex<()>,
        saw_file_entry: AtomicBool,
    }

    // SAFETY: `regions` point to process-owned mmaps coordinated over `stream` for the lifetime of
    // `MultiRegionVmm`; `send_lock` serializes writes to `stream`.
    unsafe impl Send for MultiRegionVmm {}
    // SAFETY: As above.
    unsafe impl Sync for MultiRegionVmm {}

    impl Drop for MultiRegionVmm {
        fn drop(&mut self) {
            for (base, size) in &self.regions {
                // SAFETY: Each `(base, size)` was mapped by `reserve_memory(*size)`.
                unsafe {
                    let _rc = libc::munmap(base.as_ptr().cast(), *size as usize);
                }
            }
        }
    }

    impl MultiRegionVmm {
        fn apply(&self, id: u64, region: usize, entries: &[Entry], fds: &[File]) -> Result<()> {
            let (base, size) =
                *self.regions.get(region).with_context(|| format!("unknown region {region}"))?;
            const MISSING: u64 = 1;
            const WP: u64 = 2;
            const MINOR: u64 = 4;
            let tracked = if self.wp && region > 0 { WP } else { 0 };
            for entry in entries {
                let (offset, len, fd, file_offset, mode, open) = match *entry {
                    Entry::File { fd, file_offset, offset, len } => {
                        self.saw_file_entry.store(true, Ordering::Release);
                        (
                            offset,
                            len,
                            fds[fd].as_raw_fd(),
                            file_offset,
                            Some(MISSING | MINOR | tracked),
                            true,
                        )
                    }
                    Entry::Zeros { offset, len } => (offset, len, -1, 0, None, true),
                    Entry::None { offset, len } => (offset, len, -1, 0, None, false),
                    Entry::Lazy { offset, len } => {
                        (offset, len, -1, 0, Some(MISSING | tracked), true)
                    }
                };
                if offset + len > size {
                    bail!(
                        "CORRUPT map {offset}..{} past region {region} size {size}",
                        offset + len
                    );
                }
                let mode = mode.filter(|_| self.uffd.is_some());
                let addr = base.as_ptr() as u64 + offset;
                let anonymous = if fd < 0 { libc::MAP_ANONYMOUS } else { 0 };
                let prot = if open && mode.is_none() {
                    libc::PROT_READ | libc::PROT_WRITE
                } else {
                    libc::PROT_NONE
                };
                // SAFETY: Replaces a subrange inside our reserved region mapping.
                let mapped = unsafe {
                    libc::mmap(
                        addr as *mut libc::c_void,
                        len as usize,
                        prot,
                        libc::MAP_PRIVATE | libc::MAP_FIXED | libc::MAP_NORESERVE | anonymous,
                        fd,
                        file_offset as libc::off_t,
                    )
                };
                if mapped == libc::MAP_FAILED {
                    bail!("mmap failed: {}", std::io::Error::last_os_error());
                }
                if let Some(mode) = mode {
                    #[repr(C)]
                    struct Register {
                        start: u64,
                        len: u64,
                        mode: u64,
                        ioctls: u64,
                    }
                    let mut register = Register { start: addr, len, mode, ioctls: 0 };
                    let request = (3u64 << 30)
                        | ((std::mem::size_of::<Register>() as u64) << 16)
                        | (0xaa << 8);
                    let uffd_fd = self.uffd.as_ref().context("missing uffd")?.as_raw_fd();
                    // SAFETY: Registers the freshly mapped subrange on our uffd.
                    let done = unsafe { libc::ioctl(uffd_fd, request as _, &mut register) };
                    if done != 0 {
                        bail!("UFFDIO_REGISTER failed: {}", std::io::Error::last_os_error());
                    }
                }
                if open && mode.is_some() {
                    // SAFETY: Opens the newly registered subrange for guest reads/writes.
                    let opened = unsafe {
                        libc::mprotect(
                            addr as *mut libc::c_void,
                            len as usize,
                            libc::PROT_READ | libc::PROT_WRITE,
                        )
                    };
                    if opened != 0 {
                        bail!("mprotect failed: {}", std::io::Error::last_os_error());
                    }
                }
            }
            let _guard = self.send_lock.lock().expect("send_lock");
            mem_proto::send(&self.stream, &FromVmm::Mapped { id }, &[])
                .map_err(|err| anyhow!("sending Mapped({id}): {err}"))
        }
    }

    fn fdisk_doc4_req(type_: u32, flags: u32, unique: u64, args: &[u8], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(16 + args.len() + data.len());
        out.extend_from_slice(&type_.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&unique.to_le_bytes());
        out.extend_from_slice(args);
        out.extend_from_slice(data);
        out
    }

    fn fdisk_send(s: &mut UnixStream, tag: u64, readable: &[u8], writable: u32) -> Result<()> {
        let mut hdr = [0u8; 16];
        hdr[0..8].copy_from_slice(&tag.to_le_bytes());
        hdr[8..12].copy_from_slice(&(readable.len() as u32).to_le_bytes());
        hdr[12..16].copy_from_slice(&writable.to_le_bytes());
        s.write_all(&hdr)?;
        s.write_all(readable)?;
        Ok(())
    }

    fn fdisk_recv(s: &mut UnixStream) -> Result<(u64, Vec<u8>, u32)> {
        let mut hdr = [0u8; 16];
        s.read_exact(&mut hdr)?;
        let tag = u64::from_le_bytes(hdr[0..8].try_into().expect("8 bytes"));
        let wlen = u32::from_le_bytes(hdr[8..12].try_into().expect("4 bytes")) as usize;
        let mut body = vec![0u8; wlen];
        s.read_exact(&mut body)?;
        if body.len() < 8 {
            bail!("CORRUPT short fdisk reply len={wlen}");
        }
        let status =
            u32::from_le_bytes(body[body.len() - 8..body.len() - 4].try_into().expect("4 bytes"));
        body.truncate(body.len() - 8);
        Ok((tag, body, status))
    }

    enum FdiskOutcome {
        Ok { final_size: u64, resized: bool, discard_page: u64, tail_page: Option<(u64, u64)> },
        Transient(String),
        Fatal { kind: &'static str, msg: String },
    }

    async fn op_block_discard_and_resize(state: &Arc<AgentState>, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        if cell == 0 {
            return transient_reply("BlockDiscardAndResize requires non-zero cell");
        }
        let req_new_size = req_u64(req, "new_size", 0);
        let expected_min_size = req_u64(req, "expected_min_size", 0);
        let strict_min = req_bool(req, "strict_min", false);
        let seed = req_u64(req, "seed", 1);
        let discard_page = req_u64(req, "discard_page", 1);
        let verify_reopen = req_bool(req, "verify_reopen", true);
        let verify_only = req_bool(req, "verify_only", false);
        let expected_seed = req_u64(req, "expected_seed", 0);
        let expected_discard_page = req_u64(req, "expected_discard_page", 1);
        let expected_tail_page = req_opt_u64(req, "expected_tail_page");
        let expected_tail_seed = req_opt_u64(req, "expected_tail_seed");

        let key = (tenant, cell);
        let io_lock = state.cell_io_lock(key).await;
        let _guard = io_lock.lock().await;
        // Whether it was open: closed now either way; no error.
        let _ = state.close_cell_now(key).await;

        let mut control = match state.control_client().await {
            Ok(c) => c,
            Err(e) => return transient_reply(e),
        };
        let stat = match tokio::time::timeout(
            DEFAULT_RPC_TIMEOUT,
            control.stat_cell(proto::StatCellRequest { tenant, cell }),
        )
        .await
        {
            Ok(Ok(r)) => r.into_inner(),
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                return classify_tonic_status("BlockDiscardAndResize.stat", &status);
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.invalidate_control().await;
                return transient_reply("BlockDiscardAndResize.stat timeout");
            }
        };
        if strict_min && stat.capacity < expected_min_size {
            return fatal_reply(
                "size_regression",
                format!(
                    "DATA_LOSS size regression on fdisk cell {tenant}/{cell}: stat={} < expected_min={}",
                    stat.capacity, expected_min_size
                ),
            );
        }

        let ps = page_size();
        let ram_bytes = (256 * 1024u64).max(4 * ps).next_multiple_of(ps);
        // `StatCell.capacity` on an initialized `Kind::Disk` cell is its CoW-padded storage quota
        // (`disk_cell_capacity`, ~9x + 320 MiB; boards 15833, 15947), not its logical BlockDevice
        // size. Compute the target logical disk size and window from `expected_min_size` /
        // `req_new_size` clamped to `MAX_FDISK_CAPACITY` so repeated calls never feed the 9x
        // padded quota back into `ResizeCell`.
        let logical_base = expected_min_size
            .max(DEFAULT_FDISK_CAPACITY)
            .min(MAX_FDISK_CAPACITY)
            .next_multiple_of(ps);
        let target_size = if verify_only {
            logical_base
        } else if req_new_size > logical_base {
            req_new_size.min(MAX_FDISK_CAPACITY).next_multiple_of(ps)
        } else if logical_base < MAX_FDISK_CAPACITY {
            (logical_base + (64 * 1024u64).max(ps)).min(MAX_FDISK_CAPACITY).next_multiple_of(ps)
        } else {
            logical_base
        };
        let window_bytes = target_size
            .max(logical_base)
            .max(DEFAULT_FDISK_CAPACITY)
            .min(MAX_FDISK_CAPACITY)
            .next_multiple_of(ps);

        // Create temporary ephemeral memory cell to host the ServeMemory pmem window.
        let mem_resp = match tokio::time::timeout(
            DEFAULT_RPC_TIMEOUT,
            control.create_cell(proto::CreateCellRequest {
                capacity: ram_bytes,
                token: None,
                tenant: 0,
                cell: 0,
                kind: proto::CellKind::Memory as i32,
                fsync: proto::FsyncLevel::Ordered as i32,
                upload_interval_ms: None,
                ephemeral: true,
                force_drop_wal: false,
            }),
        )
        .await
        {
            Ok(Ok(r)) => r.into_inner(),
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                return classify_tonic_status("BlockDiscardAndResize.create_mem", &status);
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.invalidate_control().await;
                return transient_reply("BlockDiscardAndResize.create_mem timeout");
            }
        };
        let mem_cid = (mem_resp.tenant, mem_resp.cell);

        let uniq = state.tmp_seq.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let mem_sock = PathBuf::from(format!("/tmp/chaos-mem-{pid}-{uniq}.sock"));
        let stream_sock = PathBuf::from(format!("/tmp/chaos-fdisk-{pid}-{uniq}.sock"));
        // Cleanup: a socket path gone already, or left in /tmp, harms no later run.
        let _ = std::fs::remove_file(&mem_sock);
        // Cleanup: a socket path gone already, or left in /tmp, harms no later run.
        let _ = std::fs::remove_file(&stream_sock);

        let serve_res = tokio::time::timeout(
            DEFAULT_RPC_TIMEOUT,
            control.serve_memory(proto::ServeMemoryRequest {
                tenant: mem_cid.0,
                cell: mem_cid.1,
                socket: mem_sock.to_string_lossy().into_owned(),
                persist_deadline_ms: 15_000,
                uid: None,
                gid: None,
                connect_deadline_ms: 15_000,
                diff_files: Vec::new(),
            }),
        )
        .await;
        // Failed (timed out, or refused, given on below): its socket and cell cleaned up first.
        if let Err(_) | Ok(Err(_)) = &serve_res {
            // Cleanup: a socket path gone already, or left in /tmp, harms no later run.
            let _ = std::fs::remove_file(&mem_sock);
            // Cleanup, best effort: a temporary cell left is swept with its host.
            let _ = tokio::time::timeout(
                Duration::from_millis(800),
                control
                    .delete_cell(proto::DeleteCellRequest { tenant: mem_cid.0, cell: mem_cid.1 }),
            )
            .await;
            return match serve_res {
                Ok(Err(status)) => {
                    if is_transport_status(&status) {
                        state.invalidate_control().await;
                    }
                    classify_tonic_status("BlockDiscardAndResize.serve_memory", &status)
                }
                _ => {
                    state.invalidate_control().await;
                    transient_reply("BlockDiscardAndResize.serve_memory timeout")
                }
            };
        }

        let vms_sock = state.vms_sock.clone();
        let mem_sock_c = mem_sock.clone();
        let stream_sock_c = stream_sock.clone();
        let resize_control = control.clone();
        let rt_handle = tokio::runtime::Handle::current();

        let outcome = tokio::task::spawn_blocking(move || -> FdiskOutcome {
            let (uffd, wp) = match open_userfaultfd(true) {
                Ok(fd) => (Some(fd), true),
                // No write-protect userfaultfd here: a plain one, then none (below).
                Err(_) => match open_userfaultfd(false) {
                    Ok(fd) => (Some(fd), false),
                    // No userfaultfd here (its kernel or rights): the eager path, which the client
                    // covers too.
                    Err(_) => (None, false),
                },
            };
            let ram_base = match reserve_memory(ram_bytes) {
                Ok(b) => b,
                Err(e) => return FdiskOutcome::Transient(format!("reserve ram: {e:#}")),
            };
            let disk_base = match reserve_memory(window_bytes) {
                Ok(b) => b,
                Err(e) => {
                    // SAFETY: `ram_base` was just mapped with `ram_bytes`.
                    unsafe {
                        // Unmapping what it mapped: fails only for a range not mapped.
                        let _ = libc::munmap(ram_base.as_ptr().cast(), ram_bytes as usize);
                    }
                    return FdiskOutcome::Transient(format!("reserve disk: {e:#}"));
                }
            };
            let stream = match UnixStream::connect(&mem_sock_c) {
                Ok(s) => s,
                Err(e) => {
                    // SAFETY: Both `ram_base` and `disk_base` were mapped above.
                    unsafe {
                        // Unmapping what it mapped: fails only for a range not mapped.
                        let _ = libc::munmap(ram_base.as_ptr().cast(), ram_bytes as usize);
                        // Unmapping what it mapped: fails only for a range not mapped.
                        let _ = libc::munmap(disk_base.as_ptr().cast(), window_bytes as usize);
                    }
                    return FdiskOutcome::Transient(format!("connect mem_sock: {e}"));
                }
            };
            // Not zero: can't fail.
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            // Not zero: can't fail.
            let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

            let regions = vec![
                GuestRegion {
                    base_host_virt_addr: ram_base.as_ptr() as u64,
                    size: ram_bytes as usize,
                    offset: 0,
                    page_size: ps as usize,
                    pmem_id: None,
                    guest_phys_addr: None,
                },
                GuestRegion {
                    base_host_virt_addr: disk_base.as_ptr() as u64,
                    size: window_bytes as usize,
                    offset: 0,
                    page_size: ps as usize,
                    pmem_id: Some("disk0".to_owned()),
                    guest_phys_addr: None,
                },
            ];
            let fds: Vec<_> = uffd.iter().map(File::as_raw_fd).collect();
            let vmm = Arc::new(MultiRegionVmm {
                regions: vec![(ram_base, ram_bytes), (disk_base, window_bytes)],
                uffd,
                wp,
                stream,
                send_lock: std::sync::Mutex::new(()),
                saw_file_entry: AtomicBool::new(false),
            });
            if let Err(e) = mem_proto::send(&vmm.stream, &FromVmm::Handshake { regions }, &fds) {
                return FdiskOutcome::Transient(format!("mem handshake send: {e}"));
            }
            loop {
                match mem_proto::recv::<ToVmm>(&vmm.stream) {
                    Ok((ToVmm::Map { id, region, entries }, fds)) => {
                        if let Err(e) = vmm.apply(id, region, &entries, &fds) {
                            return FdiskOutcome::Transient(format!("mem handshake apply: {e:#}"));
                        }
                    }
                    Ok((ToVmm::Ready, _)) => break,
                    Ok((ToVmm::Persisted { .. }, _)) => {
                        return FdiskOutcome::Transient("unexpected Persisted before Ready".into());
                    }
                    Ok((
                        ToVmm::CommitQueueAttached { .. }
                        | ToVmm::CommitQueueRefused { .. }
                        | ToVmm::CommitQueueState { .. },
                        _,
                    )) => {}
                    Err(e) => return FdiskOutcome::Transient(format!("mem handshake recv: {e}")),
                }
            }
            let vmm_reader = Arc::clone(&vmm);
            let reader_thread = std::thread::spawn(move || {
                while let Ok((msg, fds)) = mem_proto::recv::<ToVmm>(&vmm_reader.stream) {
                    if let ToVmm::Map { id, region, entries } = msg
                        && vmm_reader.apply(id, region, &entries, &fds).is_err()
                    {
                        break;
                    }
                }
            });

            let result = (|| -> FdiskOutcome {
                let cid = CellId { tenant, id: cell };
                let cell_client = match CellClient::connect_cell(&vms_sock, cid) {
                    Ok(c) => c,
                    Err(e) => return FdiskOutcome::Transient(format!("connect_cell: {e:#}")),
                };
                let listener = match UnixListener::bind(&stream_sock_c) {
                    Ok(l) => l,
                    Err(e) => return FdiskOutcome::Transient(format!("bind stream_sock: {e}")),
                };
                let mut token = [0u8; doc4::STREAM_TOKEN_LEN];
                for (idx, b) in token.iter_mut().enumerate() {
                    *b = ((seed.wrapping_add(idx as u64 * 29)) & 0xff) as u8;
                }
                if let Err(errno) = cell_client.guest_stream(
                    false,
                    false,
                    token,
                    Some("disk0"),
                    true,
                    false,
                    listener.as_fd(),
                ) {
                    if is_fatal_errno(errno) {
                        return FdiskOutcome::Fatal {
                            kind: "extent_corrupt",
                            msg: format!("guest_stream fatal errno {errno:?}"),
                        };
                    }
                    return FdiskOutcome::Transient(format!("guest_stream: {errno:?}"));
                }
                drop(listener);

                let mut gs = match UnixStream::connect(&stream_sock_c) {
                    Ok(s) => s,
                    Err(e) => return FdiskOutcome::Transient(format!("connect stream_sock: {e}")),
                };
                // Not zero: can't fail.
                let _ = gs.set_read_timeout(Some(Duration::from_secs(3)));
                // Not zero: can't fail.
                let _ = gs.set_write_timeout(Some(Duration::from_secs(3)));
                if let Err(e) = gs.write_all(&token) {
                    return FdiskOutcome::Transient(format!("write token: {e}"));
                }

                // 1. INFO -> verify attached disk size.
                let info_req = fdisk_doc4_req(doc4::VIRTIO_EXTENT_T_INFO, 0, 1, &[], &[]);
                if let Err(e) = fdisk_send(&mut gs, 1, &info_req, 48 + 8) {
                    return FdiskOutcome::Transient(format!("INFO send: {e:#}"));
                }
                let (_, body, status) = match fdisk_recv(&mut gs) {
                    Ok(r) => r,
                    Err(e) => return FdiskOutcome::Transient(format!("INFO recv: {e:#}")),
                };
                if status != 0 || body.len() != 48 {
                    let errno = Errno::from_raw(status as i32);
                    if is_fatal_errno(errno) {
                        return FdiskOutcome::Fatal {
                            kind: "extent_corrupt",
                            msg: format!("CORRUPT fdisk INFO status={status} len={}", body.len()),
                        };
                    }
                    return FdiskOutcome::Transient(format!(
                        "INFO status={status} len={}",
                        body.len()
                    ));
                }
                let disk_size = u64::from_le_bytes(body[0..8].try_into().expect("8 bytes"));
                if disk_size == 0 || disk_size > window_bytes {
                    return FdiskOutcome::Fatal {
                        kind: "size_regression",
                        msg: format!(
                            "CORRUPT fdisk attached size={disk_size} window={window_bytes}"
                        ),
                    };
                }
                if strict_min && disk_size < expected_min_size {
                    return FdiskOutcome::Fatal {
                        kind: "size_regression",
                        msg: format!(
                            "DATA_LOSS fdisk size regression: attached {disk_size} < expected_min {expected_min_size}"
                        ),
                    };
                }

                let read_win_page = |page: u64| -> Vec<u8> {
                    let off = (page * ps) as usize;
                    let mut out = vec![0u8; ps as usize];
                    for (k, slot) in out.iter_mut().enumerate() {
                        // SAFETY: `off + k < window_bytes` inside `disk_base`.
                        *slot = unsafe { disk_base.as_ptr().add(off + k).read_volatile() };
                    }
                    out
                };

                let write_win_page = |page: u64, pseed: u64| -> Vec<u8> {
                    let mut buf = vec![0u8; ps as usize];
                    fill_fdisk_page(&mut buf, cell, page, pseed);
                    let off = (page * ps) as usize;
                    for (k, &b) in buf.iter().enumerate() {
                        // SAFETY: `off + k < window_bytes` inside `disk_base`.
                        unsafe { disk_base.as_ptr().add(off + k).write_volatile(b) };
                    }
                    buf
                };

                if verify_only {
                    let check_pages = (disk_size / ps).min(4);
                    if expected_seed != 0 && check_pages >= 2 {
                        let dp = expected_discard_page % check_pages;
                        let got_dp = read_win_page(dp);
                        if got_dp.iter().any(|&b| b != 0) {
                            return FdiskOutcome::Fatal {
                                kind: "discard_corrupt",
                                msg: format!(
                                    "DISCARD_CORRUPT cell {tenant}/{cell} page {dp} non-zero on reopen"
                                ),
                            };
                        }
                        let live_p = if dp == 0 { 1 } else { 0 };
                        let got_live = read_win_page(live_p);
                        if let Err(e) = verify_fdisk_page(
                            &got_live,
                            cell,
                            live_p,
                            expected_seed.wrapping_add(live_p),
                        ) {
                            return FdiskOutcome::Fatal {
                                kind: "extent_corrupt",
                                msg: format!("reopen verify cell {tenant}/{cell}: {e:#}"),
                            };
                        }
                        if let (Some(tail_page), Some(tail_seed)) =
                            (expected_tail_page, expected_tail_seed)
                            && (tail_page + 1).saturating_mul(ps) <= disk_size
                        {
                            let got_tail = read_win_page(tail_page);
                            if let Err(e) = verify_fdisk_page(&got_tail, cell, tail_page, tail_seed)
                            {
                                return FdiskOutcome::Fatal {
                                    kind: "extent_corrupt",
                                    msg: format!("reopen tail verify cell {tenant}/{cell}: {e:#}"),
                                };
                            }
                        }
                    }
                    return FdiskOutcome::Ok {
                        final_size: disk_size,
                        resized: false,
                        discard_page: expected_discard_page,
                        tail_page: None,
                    };
                }

                // 2. Write deterministic pages 0..check_pages and COMMIT_DIRTY.
                let check_pages = (disk_size / ps).min(4).max(1);
                let mut shadow = vec![0u8; (check_pages * ps) as usize];
                for p in 0..check_pages {
                    let data = write_win_page(p, seed.wrapping_add(p));
                    shadow[(p * ps) as usize..((p + 1) * ps) as usize].copy_from_slice(&data);
                }
                let mut dirty_runs = Vec::with_capacity(16);
                dirty_runs.extend_from_slice(&0u64.to_le_bytes());
                dirty_runs.extend_from_slice(&(check_pages * ps).to_le_bytes());
                let cargs = [0u8; 8];
                let c_dirty = fdisk_doc4_req(
                    doc4::VIRTIO_EXTENT_T_COMMIT,
                    doc4::VIRTIO_EXTENT_COMMIT_DIRTY,
                    2,
                    &cargs,
                    &dirty_runs,
                );
                if let Err(e) = fdisk_send(&mut gs, 2, &c_dirty, 8) {
                    return FdiskOutcome::Transient(format!("COMMIT_DIRTY send: {e:#}"));
                }
                let (_, _, st) = match fdisk_recv(&mut gs) {
                    Ok(r) => r,
                    Err(e) => return FdiskOutcome::Transient(format!("COMMIT_DIRTY recv: {e:#}")),
                };
                if st != 0 {
                    let errno = Errno::from_raw(st as i32);
                    if is_fatal_errno(errno) {
                        return FdiskOutcome::Fatal {
                            kind: "extent_corrupt",
                            msg: format!("COMMIT_DIRTY fatal status={st}"),
                        };
                    }
                    return FdiskOutcome::Transient(format!("COMMIT_DIRTY status={st}"));
                }

                // 3. UNMAP (discard_disk) on page `dp` and verify immediate zeros!
                let dp = discard_page % check_pages;
                let mut uargs = [0u8; 16];
                uargs[0..8].copy_from_slice(&(dp * ps).to_le_bytes());
                uargs[8..16].copy_from_slice(&ps.to_le_bytes());
                let ureq = fdisk_doc4_req(doc4::VIRTIO_EXTENT_T_UNMAP, 0, 3, &uargs, &[]);
                if let Err(e) = fdisk_send(&mut gs, 3, &ureq, 8) {
                    return FdiskOutcome::Transient(format!("UNMAP send: {e:#}"));
                }
                let (_, _, st) = match fdisk_recv(&mut gs) {
                    Ok(r) => r,
                    Err(e) => return FdiskOutcome::Transient(format!("UNMAP recv: {e:#}")),
                };
                if st != 0 {
                    let errno = Errno::from_raw(st as i32);
                    if is_fatal_errno(errno) {
                        return FdiskOutcome::Fatal {
                            kind: "extent_corrupt",
                            msg: format!("UNMAP fatal status={st}"),
                        };
                    }
                    return FdiskOutcome::Transient(format!("UNMAP status={st}"));
                }
                shadow[(dp * ps) as usize..((dp + 1) * ps) as usize].fill(0);
                let got_dp = read_win_page(dp);
                if got_dp.iter().any(|&b| b != 0) {
                    return FdiskOutcome::Fatal {
                        kind: "discard_corrupt",
                        msg: format!(
                            "DISCARD_CORRUPT page {dp} of cell {tenant}/{cell} not zero after UNMAP"
                        ),
                    };
                }

                // 4. Online gRPC ResizeCell (`resize_disk`) while F_DISK window is attached!
                let mut final_size = disk_size;
                let mut resized = false;
                let mut tail_expected: Option<(u64, Vec<u8>)> = None;
                if target_size > disk_size {
                    let mut rc = resize_control;
                    let resize_res = rt_handle.block_on(tokio::time::timeout(
                        Duration::from_millis(2000),
                        rc.resize_cell(proto::ResizeCellRequest {
                            capacity: target_size,
                            tenant,
                            cell,
                        }),
                    ));
                    match resize_res {
                        Ok(Ok(_)) => {
                            final_size = target_size;
                            resized = true;
                            let tail_page = (final_size / ps) - 1;
                            let tail_data = write_win_page(tail_page, seed.wrapping_add(99));
                            let mut tdirty = Vec::with_capacity(16);
                            tdirty.extend_from_slice(&(tail_page * ps).to_le_bytes());
                            tdirty.extend_from_slice(&ps.to_le_bytes());
                            let c_tail = fdisk_doc4_req(
                                doc4::VIRTIO_EXTENT_T_COMMIT,
                                doc4::VIRTIO_EXTENT_COMMIT_DIRTY,
                                4,
                                &cargs,
                                &tdirty,
                            );
                            if let Err(e) = fdisk_send(&mut gs, 4, &c_tail, 8) {
                                return FdiskOutcome::Transient(format!("tail COMMIT send: {e:#}"));
                            }
                            let (_, _, st) = match fdisk_recv(&mut gs) {
                                Ok(r) => r,
                                Err(e) => {
                                    return FdiskOutcome::Transient(format!(
                                        "tail COMMIT recv: {e:#}"
                                    ));
                                }
                            };
                            if st != 0 {
                                return FdiskOutcome::Transient(format!(
                                    "tail COMMIT status={st}"
                                ));
                            }
                            tail_expected = Some((tail_page, tail_data));
                        }
                        Ok(Err(status)) => {
                            let errno = control::errno(&status);
                            if errno.is_some_and(is_fatal_errno)
                                || is_fatal_message(status.message())
                            {
                                return FdiskOutcome::Fatal {
                                    kind: "internal_invariant",
                                    msg: format!("ResizeCell fatal: {status}"),
                                };
                            }
                        }
                        // Timed out under faults: this check skipped; a fatal answer is checked
                        // above.
                        Err(_) => {}
                    }
                }

                // 5. Full COMMIT_UPLOADED (flushes discards + dirty pages durably).
                let c_full = fdisk_doc4_req(
                    doc4::VIRTIO_EXTENT_T_COMMIT,
                    doc4::VIRTIO_EXTENT_COMMIT_UPLOADED,
                    5,
                    &cargs,
                    &[],
                );
                if let Err(e) = fdisk_send(&mut gs, 5, &c_full, 8) {
                    return FdiskOutcome::Transient(format!("full COMMIT send: {e:#}"));
                }
                let (_, _, st) = match fdisk_recv(&mut gs) {
                    Ok(r) => r,
                    Err(e) => return FdiskOutcome::Transient(format!("full COMMIT recv: {e:#}")),
                };
                if st != 0 {
                    let errno = Errno::from_raw(st as i32);
                    if is_fatal_errno(errno) {
                        return FdiskOutcome::Fatal {
                            kind: "extent_corrupt",
                            msg: format!("full COMMIT fatal status={st}"),
                        };
                    }
                    return FdiskOutcome::Transient(format!("full COMMIT status={st}"));
                }

                // 6. Verify all pages in live window match shadow + grown tail.
                for p in 0..check_pages {
                    let got = read_win_page(p);
                    let exp = &shadow[(p * ps) as usize..((p + 1) * ps) as usize];
                    if got.as_slice() != exp {
                        return FdiskOutcome::Fatal {
                            kind: "extent_corrupt",
                            msg: format!(
                                "CORRUPT fdisk cell {tenant}/{cell} page {p} mismatch after commit"
                            ),
                        };
                    }
                }
                if let Some((tail_page, ref exp_tail)) = tail_expected {
                    let got_tail = read_win_page(tail_page);
                    if got_tail.as_slice() != exp_tail.as_slice() {
                        return FdiskOutcome::Fatal {
                            kind: "extent_corrupt",
                            msg: format!(
                                "CORRUPT fdisk cell {tenant}/{cell} tail page {tail_page} mismatch after resize+commit"
                            ),
                        };
                    }
                }

                let written_tail = tail_expected.as_ref().map(|(p, _)| (*p, seed.wrapping_add(99)));
                FdiskOutcome::Ok { final_size, resized, discard_page: dp, tail_page: written_tail }
            })();

            // Its peer gone already: shut either way.
            let _ = vmm.stream.shutdown(std::net::Shutdown::Both);
            // Closing: a reader's panic was printed; its replies are read already.
            let _ = reader_thread.join();
            result
        })
        .await;

        // Clean up temp sockets & temp ephemeral memory cell.
        let _ = std::fs::remove_file(&mem_sock);
        // Cleanup: a socket path gone already, or left in /tmp, harms no later run.
        let _ = std::fs::remove_file(&stream_sock);
        // Cleanup, best effort: a temporary cell left is swept with its host.
        let _ = tokio::time::timeout(
            Duration::from_millis(800),
            control.delete_cell(proto::DeleteCellRequest { tenant: mem_cid.0, cell: mem_cid.1 }),
        )
        .await;

        let (final_size, resized, dp, tail_page) = match outcome {
            Ok(FdiskOutcome::Ok { final_size, resized, discard_page, tail_page }) => {
                (final_size, resized, discard_page, tail_page)
            }
            Ok(FdiskOutcome::Transient(msg)) => return transient_reply(msg),
            Ok(FdiskOutcome::Fatal { kind, msg }) => return fatal_reply(kind, msg),
            Err(e) => return transient_reply(format!("BlockDiscardAndResize join: {e}")),
        };

        // Reopen & verify persisted size immediately (catches board 15661 class regressions!).
        if !verify_only && verify_reopen {
            match tokio::time::timeout(
                DEFAULT_RPC_TIMEOUT,
                control.stat_cell(proto::StatCellRequest { tenant, cell }),
            )
            .await
            {
                Ok(Ok(r)) => {
                    let got_cap = r.into_inner().capacity;
                    if got_cap < final_size {
                        return fatal_reply(
                            "resize_lost_on_reopen",
                            format!(
                                "DATA_LOSS resize lost on reopen (StatCell) for cell {tenant}/{cell}: got {got_cap} < committed {final_size}"
                            ),
                        );
                    }
                }
                Ok(Err(status)) => {
                    if is_transport_status(&status) {
                        state.invalidate_control().await;
                    }
                    let v = classify_tonic_status("BlockDiscardAndResize.reopen_stat", &status);
                    if v.get("fatal").and_then(Value::as_bool) == Some(true) {
                        return v;
                    }
                }
                // Timed out under faults: this check skipped; a fatal answer is checked above.
                Err(_) => {}
            }

            let vms_sock2 = state.vms_sock.clone();
            let cid = CellId { tenant, id: cell };
            let reopen = tokio::task::spawn_blocking(move || {
                let c = CellClient::connect_cell(&vms_sock2, cid)?;
                let info = c.info().map_err(cladefs::Error::new)?;
                Ok::<u64, cladefs::Error>(info.capacity)
            })
            .await;
            if let Ok(Ok(reopen_cap)) = reopen
                && reopen_cap < final_size
            {
                return fatal_reply(
                    "resize_lost_on_reopen",
                    format!(
                        "DATA_LOSS resize lost on reopen (CellClient.info) for cell {tenant}/{cell}: got {reopen_cap} < committed {final_size}"
                    ),
                );
            }
        }

        json!({
            "ok": true,
            "size": final_size,
            "resized": resized,
            "discard_page": dp,
            "seed": seed,
            "tail_page": tail_page.map(|(p, _)| p),
            "tail_seed": tail_page.map(|(_, s)| s),
            "verified_reopen": verify_reopen && !verify_only,
        })
    }

    // -------------------------------------------------------------------------
    // MultiVmBurst & out-of-process `vm-session` child runner (high-density stress)
    // -------------------------------------------------------------------------

    fn run_vm_session(args: &[String]) -> Result<()> {
        let mut spec_raw: Option<String> = None;
        let mut i = 0;
        while i < args.len() {
            let arg = args[i].as_str();
            if let Some(val) = arg.strip_prefix("--spec=") {
                spec_raw = Some(val.to_owned());
                i += 1;
            } else if arg == "--spec" {
                spec_raw = Some(args.get(i + 1).context("--spec requires JSON")?.clone());
                i += 2;
            } else {
                bail!("unexpected vm-session argument {arg:?}");
            }
        }
        let spec_str = spec_raw.context("vm-session requires --spec JSON")?;
        let spec: Value = serde_json::from_str(&spec_str).context("parsing vm-session spec")?;
        let reply = match req_str(&spec, "mode").unwrap_or("") {
            "eager_seed" => vm_session_eager_seed(&spec),
            "eager_disconnect" => vm_session_eager_disconnect(&spec),
            "fdisk_uffd" => vm_session_fdisk_uffd(&spec),
            "fdisk_verify_post_resize" => vm_session_fdisk_verify_post_resize(&spec),
            other => transient_reply(format!("unknown vm-session mode {other:?}")),
        };
        println!("{}", serde_json::to_string(&reply)?);
        // No one reads stdout: the agent serves all the same.
        let _ = std::io::stdout().flush();
        Ok(())
    }

    fn read_mapped_page(base: NonNull<u8>, page: u64, ps: u64) -> Vec<u8> {
        let off = (page * ps) as usize;
        let mut out = vec![0u8; ps as usize];
        for (k, slot) in out.iter_mut().enumerate() {
            // SAFETY: Caller guarantees `(page + 1) * ps <= region_size` inside `base`.
            *slot = unsafe { base.as_ptr().add(off + k).read_volatile() };
        }
        out
    }

    fn write_mapped_page(base: NonNull<u8>, page: u64, ps: u64, data: &[u8]) {
        let off = (page * ps) as usize;
        for (k, &b) in data.iter().enumerate() {
            // SAFETY: Caller guarantees `(page + 1) * ps <= region_size` inside `base`.
            unsafe { base.as_ptr().add(off + k).write_volatile(b) };
        }
    }

    fn vm_session_eager_seed(spec: &Value) -> Value {
        let Some(mem_sock) = req_str(spec, "mem_sock") else {
            return transient_reply("eager_seed missing mem_sock");
        };
        let ps = page_size();
        let ram_bytes = req_u64(spec, "ram_bytes", 64 * 1024).max(4 * ps).next_multiple_of(ps);
        let cell = req_u64(spec, "cell", 1);
        let seed = req_u64(spec, "seed", 1);

        let ram_base = match reserve_memory(ram_bytes) {
            Ok(b) => b,
            Err(e) => return transient_reply(format!("eager_seed reserve: {e:#}")),
        };
        let stream = match UnixStream::connect(mem_sock) {
            Ok(s) => s,
            Err(e) => {
                // SAFETY: `ram_base` was just mapped with `ram_bytes`.
                unsafe {
                    // Unmapping what it mapped: fails only for a range not mapped.
                    let _ = libc::munmap(ram_base.as_ptr().cast(), ram_bytes as usize);
                }
                return transient_reply(format!("eager_seed connect: {e}"));
            }
        };
        // Not zero: can't fail.
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        // Not zero: can't fail.
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

        let regions = vec![GuestRegion {
            base_host_virt_addr: ram_base.as_ptr() as u64,
            size: ram_bytes as usize,
            offset: 0,
            page_size: ps as usize,
            pmem_id: None,
            guest_phys_addr: None,
        }];
        let vmm = Arc::new(MultiRegionVmm {
            regions: vec![(ram_base, ram_bytes)],
            uffd: None,
            wp: false,
            stream,
            send_lock: std::sync::Mutex::new(()),
            saw_file_entry: AtomicBool::new(false),
        });
        if let Err(e) = mem_proto::send(&vmm.stream, &FromVmm::Handshake { regions }, &[]) {
            return transient_reply(format!("eager_seed handshake send: {e}"));
        }
        loop {
            match mem_proto::recv::<ToVmm>(&vmm.stream) {
                Ok((ToVmm::Map { id, region, entries }, fds)) => {
                    if let Err(e) = vmm.apply(id, region, &entries, &fds) {
                        return transient_reply(format!("eager_seed apply: {e:#}"));
                    }
                }
                Ok((ToVmm::Ready, _)) => break,
                Ok((ToVmm::Persisted { .. }, _)) => {
                    return transient_reply("eager_seed unexpected Persisted before Ready");
                }
                Ok((
                    ToVmm::CommitQueueAttached { .. }
                    | ToVmm::CommitQueueRefused { .. }
                    | ToVmm::CommitQueueState { .. },
                    _,
                )) => {}
                Err(e) => return transient_reply(format!("eager_seed handshake recv: {e}")),
            }
        }

        let (persisted_tx, persisted_rx) = std::sync::mpsc::channel::<Value>();
        let vmm_reader = Arc::clone(&vmm);
        let reader_thread = std::thread::spawn(move || {
            while let Ok((msg, fds)) = mem_proto::recv::<ToVmm>(&vmm_reader.stream) {
                match msg {
                    ToVmm::Map { id, region, entries } => {
                        if vmm_reader.apply(id, region, &entries, &fds).is_err() {
                            break;
                        }
                    }
                    ToVmm::Persisted { result, .. } => {
                        // Its waiter gone: the session is over.
                        let _ = persisted_tx.send(result);
                    }
                    ToVmm::Ready
                    | ToVmm::CommitQueueAttached { .. }
                    | ToVmm::CommitQueueRefused { .. }
                    | ToVmm::CommitQueueState { .. } => {}
                }
            }
        });

        let seed_pages = (ram_bytes / ps).min(4);
        let mut page_buf = vec![0u8; ps as usize];
        for p in 0..seed_pages {
            fill_fdisk_page(&mut page_buf, cell, p, seed.wrapping_add(p));
            write_mapped_page(ram_base, p, ps, &page_buf);
        }

        let priv_path = format!("/tmp/chaos-priv-{}-{cell}-{seed}.bin", std::process::id());
        let priv_file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&priv_path)
        {
            Ok(f) => {
                // Cleanup: a socket path gone already, or left in /tmp, harms no later run.
                let _ = std::fs::remove_file(&priv_path);
                f
            }
            Err(e) => {
                // Its peer gone already: shut either way.
                let _ = vmm.stream.shutdown(std::net::Shutdown::Both);
                // Closing: a reader's panic was printed; its replies are read already.
                let _ = reader_thread.join();
                return transient_reply(format!("eager_seed open priv file: {e}"));
            }
        };
        let run = 0u64..(seed_pages * ps);
        let pages =
            match mem_proto::write_private(&priv_file, std::slice::from_ref(&run), ps, |run| {
                // SAFETY: `run` lies inside `0..ram_bytes` of our exclusively owned `ram_base`.
                unsafe {
                    std::slice::from_raw_parts(
                        ram_base.as_ptr().add(run.start as usize),
                        (run.end - run.start) as usize,
                    )
                }
            }) {
                Ok(p) => p,
                Err(e) => {
                    // Its peer gone already: shut either way.
                    let _ = vmm.stream.shutdown(std::net::Shutdown::Both);
                    // Closing: a reader's panic was printed; its replies are read already.
                    let _ = reader_thread.join();
                    return transient_reply(format!("eager_seed write_private: {e}"));
                }
            };

        let send_res = {
            let _guard = vmm.send_lock.lock().expect("send_lock");
            mem_proto::send(
                &vmm.stream,
                &FromVmm::Persist { id: None, private: Some(pages) },
                &[priv_file.as_raw_fd()],
            )
        };
        let reply = if let Err(e) = send_res {
            transient_reply(format!("eager_seed persist send: {e}"))
        } else {
            match persisted_rx.recv_timeout(Duration::from_secs(3)) {
                Ok(res) => {
                    if let Some(err) = res.get("error").and_then(Value::as_str) {
                        if is_fatal_message(err) {
                            fatal_reply("extent_corrupt", format!("eager_seed persist: {err}"))
                        } else {
                            transient_reply(format!("eager_seed persist error: {err}"))
                        }
                    } else {
                        json!({ "ok": true, "seeded": true })
                    }
                }
                // Timed out: answered as a transient failure, naming the call.
                Err(_) => transient_reply("eager_seed persist timeout"),
            }
        };

        // Its peer gone already: shut either way.
        let _ = vmm.stream.shutdown(std::net::Shutdown::Both);
        // Closing: a reader's panic was printed; its replies are read already.
        let _ = reader_thread.join();
        reply
    }

    fn vm_session_eager_disconnect(spec: &Value) -> Value {
        let Some(mem_sock) = req_str(spec, "mem_sock") else {
            return transient_reply("eager_disconnect missing mem_sock");
        };
        let ps = page_size();
        let ram_bytes = req_u64(spec, "ram_bytes", 64 * 1024).max(4 * ps).next_multiple_of(ps);
        let cell = req_u64(spec, "cell", 1);
        let seed = req_u64(spec, "seed", 1);
        let hold_ms = req_u64(spec, "hold_ms", 30).min(200);

        let ram_base = match reserve_memory(ram_bytes) {
            Ok(b) => b,
            Err(e) => return transient_reply(format!("eager_disconnect reserve: {e:#}")),
        };
        let stream = match UnixStream::connect(mem_sock) {
            Ok(s) => s,
            Err(e) => {
                // SAFETY: `ram_base` was just mapped with `ram_bytes`.
                unsafe {
                    // Unmapping what it mapped: fails only for a range not mapped.
                    let _ = libc::munmap(ram_base.as_ptr().cast(), ram_bytes as usize);
                }
                return transient_reply(format!("eager_disconnect connect: {e}"));
            }
        };
        // Not zero: can't fail.
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        // Not zero: can't fail.
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

        let regions = vec![GuestRegion {
            base_host_virt_addr: ram_base.as_ptr() as u64,
            size: ram_bytes as usize,
            offset: 0,
            page_size: ps as usize,
            pmem_id: None,
            guest_phys_addr: None,
        }];
        let vmm = Arc::new(MultiRegionVmm {
            regions: vec![(ram_base, ram_bytes)],
            uffd: None,
            wp: false,
            stream,
            send_lock: std::sync::Mutex::new(()),
            saw_file_entry: AtomicBool::new(false),
        });
        if let Err(e) = mem_proto::send(&vmm.stream, &FromVmm::Handshake { regions }, &[]) {
            return transient_reply(format!("eager_disconnect handshake send: {e}"));
        }
        loop {
            match mem_proto::recv::<ToVmm>(&vmm.stream) {
                Ok((ToVmm::Map { id, region, entries }, fds)) => {
                    if let Err(e) = vmm.apply(id, region, &entries, &fds) {
                        return transient_reply(format!("eager_disconnect apply: {e:#}"));
                    }
                }
                Ok((ToVmm::Ready, _)) => break,
                Ok((ToVmm::Persisted { .. }, _)) => {
                    return transient_reply("eager_disconnect unexpected Persisted before Ready");
                }
                Ok((
                    ToVmm::CommitQueueAttached { .. }
                    | ToVmm::CommitQueueRefused { .. }
                    | ToVmm::CommitQueueState { .. },
                    _,
                )) => {}
                Err(e) => return transient_reply(format!("eager_disconnect handshake recv: {e}")),
            }
        }

        // Verify page 0 before disconnect, leaving page 1 unfaulted so it minor-faults from the
        // pinned arena memfd only AFTER we disconnect and ShrinkMemory(0) fires concurrently!
        let got0 = read_mapped_page(ram_base, 0, ps);
        if let Err(e) = verify_fdisk_page(&got0, cell, 0, seed) {
            return fatal_reply(
                "extent_corrupt",
                format!("eager_disconnect pre-disconnect page 0 cell={cell}: {e:#}"),
            );
        }

        // Abruptly disconnect `mem_sock` while retaining our `MAP_PRIVATE` arena mapping.
        let _ = vmm.stream.shutdown(std::net::Shutdown::Both);
        std::thread::sleep(Duration::from_millis(hold_ms));

        let got0_after = read_mapped_page(ram_base, 0, ps);
        if let Err(e) = verify_fdisk_page(&got0_after, cell, 0, seed) {
            return fatal_reply(
                "extent_corrupt",
                format!("eager_disconnect post-fence page 0 cell={cell}: {e:#}"),
            );
        }
        let got1_after = read_mapped_page(ram_base, 1, ps);
        if let Err(e) = verify_fdisk_page(&got1_after, cell, 1, seed.wrapping_add(1)) {
            return fatal_reply(
                "extent_corrupt",
                format!("eager_disconnect post-fence unfaulted page 1 cell={cell}: {e:#}"),
            );
        }
        let saw_file = vmm.saw_file_entry.load(Ordering::Acquire);
        json!({
            "ok": true,
            "disconnected": true,
            "saw_file_entry": saw_file,
        })
    }

    fn do_child_grpc_resize(
        control_sock: &str,
        tenant: u64,
        cell: u64,
        capacity: u64,
    ) -> std::result::Result<(), Value> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| transient_reply(format!("resize rt: {e}")))?;
        rt.block_on(async move {
            let mut client = tokio::time::timeout(
                Duration::from_millis(600),
                control::connect(Path::new(control_sock)),
            )
            .await
            .map_err(|_| transient_reply("resize control connect timeout"))?
            .map_err(|e| transient_reply(format!("resize control connect: {e}")))?;
            match tokio::time::timeout(
                Duration::from_millis(2000),
                client.resize_cell(proto::ResizeCellRequest { capacity, tenant, cell }),
            )
            .await
            {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(status)) => Err(classify_tonic_status("MultiVmBurst.ResizeCell", &status)),
                Err(_) => Err(transient_reply("MultiVmBurst.ResizeCell timeout")),
            }
        })
    }

    fn vm_session_fdisk_uffd(spec: &Value) -> Value {
        let Some(control_sock) = req_str(spec, "control_sock") else {
            return transient_reply("fdisk_uffd missing control_sock");
        };
        let Some(vms_sock) = req_str(spec, "vms_sock") else {
            return transient_reply("fdisk_uffd missing vms_sock");
        };
        let Some(mem_sock) = req_str(spec, "mem_sock") else {
            return transient_reply("fdisk_uffd missing mem_sock");
        };
        let Some(stream_sock) = req_str(spec, "stream_sock") else {
            return transient_reply("fdisk_uffd missing stream_sock");
        };
        let tenant = req_u64(spec, "tenant", 0);
        let cell = req_u64(spec, "cell", 0);
        if cell == 0 {
            return transient_reply("fdisk_uffd requires non-zero cell");
        }
        let ps = page_size();
        let ram_bytes = req_u64(spec, "ram_bytes", 64 * 1024).max(4 * ps).next_multiple_of(ps);
        let window_bytes = req_u64(spec, "window_bytes", DEFAULT_FDISK_CAPACITY)
            .max(DEFAULT_FDISK_CAPACITY)
            .next_multiple_of(ps);
        let target_size = req_u64(spec, "target_size", DEFAULT_FDISK_CAPACITY).next_multiple_of(ps);
        let expected_min_size = req_u64(spec, "expected_min_size", 0);
        let strict_min = req_bool(spec, "strict_min", false);
        let seed = req_u64(spec, "seed", 1);
        let discard_page = req_u64(spec, "discard_page", 1);
        let disconnect_stage = req_str(spec, "disconnect_stage").unwrap_or("none");

        let (uffd, wp) = match open_userfaultfd(true) {
            Ok(fd) => (fd, true),
            // No write-protect userfaultfd here: a plain one, then none (below).
            Err(_) => match open_userfaultfd(false) {
                Ok(fd) => (fd, false),
                Err(e) => return transient_reply(format!("fdisk_uffd open_userfaultfd: {e:#}")),
            },
        };
        let ram_base = match reserve_memory(ram_bytes) {
            Ok(b) => b,
            Err(e) => return transient_reply(format!("fdisk_uffd reserve ram: {e:#}")),
        };
        let disk_base = match reserve_memory(window_bytes) {
            Ok(b) => b,
            Err(e) => {
                // SAFETY: `ram_base` was just mapped with `ram_bytes`.
                unsafe {
                    // Unmapping what it mapped: fails only for a range not mapped.
                    let _ = libc::munmap(ram_base.as_ptr().cast(), ram_bytes as usize);
                }
                return transient_reply(format!("fdisk_uffd reserve disk: {e:#}"));
            }
        };
        let stream = match UnixStream::connect(mem_sock) {
            Ok(s) => s,
            Err(e) => {
                // SAFETY: Both `ram_base` and `disk_base` were mapped above.
                unsafe {
                    // Unmapping what it mapped: fails only for a range not mapped.
                    let _ = libc::munmap(ram_base.as_ptr().cast(), ram_bytes as usize);
                    // Unmapping what it mapped: fails only for a range not mapped.
                    let _ = libc::munmap(disk_base.as_ptr().cast(), window_bytes as usize);
                }
                return transient_reply(format!("fdisk_uffd connect mem_sock: {e}"));
            }
        };
        // Not zero: can't fail.
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        // Not zero: can't fail.
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

        let regions = vec![
            GuestRegion {
                base_host_virt_addr: ram_base.as_ptr() as u64,
                size: ram_bytes as usize,
                offset: 0,
                page_size: ps as usize,
                pmem_id: None,
                guest_phys_addr: None,
            },
            GuestRegion {
                base_host_virt_addr: disk_base.as_ptr() as u64,
                size: window_bytes as usize,
                offset: 0,
                page_size: ps as usize,
                pmem_id: Some("disk0".to_owned()),
                guest_phys_addr: None,
            },
        ];
        let uffd_raw = uffd.as_raw_fd();
        let vmm = Arc::new(MultiRegionVmm {
            regions: vec![(ram_base, ram_bytes), (disk_base, window_bytes)],
            uffd: Some(uffd),
            wp,
            stream,
            send_lock: std::sync::Mutex::new(()),
            saw_file_entry: AtomicBool::new(false),
        });
        if let Err(e) = mem_proto::send(&vmm.stream, &FromVmm::Handshake { regions }, &[uffd_raw]) {
            return transient_reply(format!("fdisk_uffd handshake send: {e}"));
        }
        loop {
            match mem_proto::recv::<ToVmm>(&vmm.stream) {
                Ok((ToVmm::Map { id, region, entries }, fds)) => {
                    if let Err(e) = vmm.apply(id, region, &entries, &fds) {
                        return transient_reply(format!("fdisk_uffd handshake apply: {e:#}"));
                    }
                }
                Ok((ToVmm::Ready, _)) => break,
                Ok((ToVmm::Persisted { .. }, _)) => {
                    return transient_reply("fdisk_uffd unexpected Persisted before Ready");
                }
                Ok((
                    ToVmm::CommitQueueAttached { .. }
                    | ToVmm::CommitQueueRefused { .. }
                    | ToVmm::CommitQueueState { .. },
                    _,
                )) => {}
                Err(e) => return transient_reply(format!("fdisk_uffd handshake recv: {e}")),
            }
        }
        let vmm_reader = Arc::clone(&vmm);
        let reader_thread = std::thread::spawn(move || {
            while let Ok((msg, fds)) = mem_proto::recv::<ToVmm>(&vmm_reader.stream) {
                if let ToVmm::Map { id, region, entries } = msg
                    && vmm_reader.apply(id, region, &entries, &fds).is_err()
                {
                    break;
                }
            }
        });

        let reply = (|| -> Value {
            let cid = CellId { tenant, id: cell };
            let cell_client = match CellClient::connect_cell(Path::new(vms_sock), cid) {
                Ok(c) => c,
                Err(e) => return transient_reply(format!("fdisk_uffd connect_cell: {e:#}")),
            };
            let listener = match UnixListener::bind(stream_sock) {
                Ok(l) => l,
                Err(e) => return transient_reply(format!("fdisk_uffd bind stream_sock: {e}")),
            };
            let mut token = [0u8; doc4::STREAM_TOKEN_LEN];
            for (idx, b) in token.iter_mut().enumerate() {
                *b = ((seed.wrapping_add(idx as u64 * 31)) & 0xff) as u8;
            }
            if let Err(errno) = cell_client.guest_stream(
                false,
                false,
                token,
                Some("disk0"),
                true,
                false,
                listener.as_fd(),
            ) {
                return classify_errno("fdisk_uffd.guest_stream", errno);
            }
            drop(listener);

            let mut gs = match UnixStream::connect(stream_sock) {
                Ok(s) => s,
                Err(e) => return transient_reply(format!("fdisk_uffd connect stream_sock: {e}")),
            };
            // Not zero: can't fail.
            let _ = gs.set_read_timeout(Some(Duration::from_secs(3)));
            // Not zero: can't fail.
            let _ = gs.set_write_timeout(Some(Duration::from_secs(3)));
            if let Err(e) = gs.write_all(&token) {
                return transient_reply(format!("fdisk_uffd write token: {e}"));
            }

            // 1. INFO -> verify attached disk size.
            let info_req = fdisk_doc4_req(doc4::VIRTIO_EXTENT_T_INFO, 0, 1, &[], &[]);
            if let Err(e) = fdisk_send(&mut gs, 1, &info_req, 48 + 8) {
                return transient_reply(format!("fdisk_uffd INFO send: {e:#}"));
            }
            let (_, body, status) = match fdisk_recv(&mut gs) {
                Ok(r) => r,
                Err(e) => return transient_reply(format!("fdisk_uffd INFO recv: {e:#}")),
            };
            if status != 0 || body.len() != 48 {
                let errno = Errno::from_raw(status as i32);
                if is_fatal_errno(errno) {
                    return fatal_reply(
                        "extent_corrupt",
                        format!("CORRUPT fdisk_uffd INFO status={status} len={}", body.len()),
                    );
                }
                return transient_reply(format!(
                    "fdisk_uffd INFO status={status} len={}",
                    body.len()
                ));
            }
            let disk_size = u64::from_le_bytes(body[0..8].try_into().expect("8 bytes"));
            if disk_size == 0 || disk_size > window_bytes {
                return fatal_reply(
                    "size_regression",
                    format!("CORRUPT fdisk_uffd attached size={disk_size} window={window_bytes}"),
                );
            }
            if strict_min && disk_size < expected_min_size {
                return fatal_reply(
                    "size_regression",
                    format!(
                        "DATA_LOSS fdisk_uffd size regression cell {tenant}/{cell}: attached {disk_size} < expected_min {expected_min_size}"
                    ),
                );
            }

            let cargs = [0u8; 8];
            let total_pages = (disk_size / ps).max(1);
            let base_pages = total_pages.min(4);

            // 2a. Spread page writes across the disk to stress `block_device` radix-tree `node_pool`.
            let mut spread_pages: Vec<u64> = (0..base_pages).collect();
            if total_pages > base_pages {
                spread_pages.push(total_pages / 2);
                spread_pages.push(total_pages - 1);
            }
            spread_pages.sort_unstable();
            spread_pages.dedup();
            let mut spread_runs = Vec::with_capacity(spread_pages.len() * 16);
            let mut scratch = vec![0u8; ps as usize];
            for &p in &spread_pages {
                fill_fdisk_page(&mut scratch, cell, p, seed.wrapping_add(p).wrapping_add(0x1000));
                write_mapped_page(disk_base, p, ps, &scratch);
                spread_runs.extend_from_slice(&(p * ps).to_le_bytes());
                spread_runs.extend_from_slice(&ps.to_le_bytes());
            }
            let c_spread = fdisk_doc4_req(
                doc4::VIRTIO_EXTENT_T_COMMIT,
                doc4::VIRTIO_EXTENT_COMMIT_DIRTY,
                2,
                &cargs,
                &spread_runs,
            );
            if let Err(e) = fdisk_send(&mut gs, 2, &c_spread, 8) {
                return transient_reply(format!("fdisk_uffd spread COMMIT_DIRTY send: {e:#}"));
            }
            let (_, _, st) = match fdisk_recv(&mut gs) {
                Ok(r) => r,
                Err(e) => {
                    return transient_reply(format!("fdisk_uffd spread COMMIT_DIRTY recv: {e:#}"));
                }
            };
            if st != 0 {
                return classify_errno("fdisk_uffd.spread_commit", Errno::from_raw(st as i32));
            }

            // 2b. Overwrite base pages 0..base_pages with `seed + p` and commit.
            let mut shadow = vec![0u8; (base_pages * ps) as usize];
            for p in 0..base_pages {
                fill_fdisk_page(&mut scratch, cell, p, seed.wrapping_add(p));
                write_mapped_page(disk_base, p, ps, &scratch);
                shadow[(p * ps) as usize..((p + 1) * ps) as usize].copy_from_slice(&scratch);
            }
            if disconnect_stage == "after_resize" {
                // Durably commit `0..base_pages` before issuing the uncommitted `UNMAP` + online
                // `ResizeCell` so post-disconnect reopen can verify atomic non-leaking discard.
                let c_base = fdisk_doc4_req(
                    doc4::VIRTIO_EXTENT_T_COMMIT,
                    doc4::VIRTIO_EXTENT_COMMIT_UPLOADED,
                    3,
                    &cargs,
                    &[],
                );
                if let Err(e) = fdisk_send(&mut gs, 3, &c_base, 8) {
                    return transient_reply(format!("fdisk_uffd base COMMIT_UPLOADED send: {e:#}"));
                }
                let (_, _, st) = match fdisk_recv(&mut gs) {
                    Ok(r) => r,
                    Err(e) => {
                        return transient_reply(format!(
                            "fdisk_uffd base COMMIT_UPLOADED recv: {e:#}"
                        ));
                    }
                };
                if st != 0 {
                    return classify_errno("fdisk_uffd.base_commit", Errno::from_raw(st as i32));
                }
            } else {
                let mut base_runs = Vec::with_capacity(16);
                base_runs.extend_from_slice(&0u64.to_le_bytes());
                base_runs.extend_from_slice(&(base_pages * ps).to_le_bytes());
                let c_base = fdisk_doc4_req(
                    doc4::VIRTIO_EXTENT_T_COMMIT,
                    doc4::VIRTIO_EXTENT_COMMIT_DIRTY,
                    3,
                    &cargs,
                    &base_runs,
                );
                if let Err(e) = fdisk_send(&mut gs, 3, &c_base, 8) {
                    return transient_reply(format!("fdisk_uffd base COMMIT_DIRTY send: {e:#}"));
                }
                let (_, _, st) = match fdisk_recv(&mut gs) {
                    Ok(r) => r,
                    Err(e) => {
                        return transient_reply(format!(
                            "fdisk_uffd base COMMIT_DIRTY recv: {e:#}"
                        ));
                    }
                };
                if st != 0 {
                    return classify_errno("fdisk_uffd.base_commit", Errno::from_raw(st as i32));
                }
            }

            // 3. UNMAP (discard_disk) on page `dp` and verify immediate zeros in the window.
            let dp = discard_page % base_pages;
            let mut uargs = [0u8; 16];
            uargs[0..8].copy_from_slice(&(dp * ps).to_le_bytes());
            uargs[8..16].copy_from_slice(&ps.to_le_bytes());
            let ureq = fdisk_doc4_req(doc4::VIRTIO_EXTENT_T_UNMAP, 0, 4, &uargs, &[]);
            if let Err(e) = fdisk_send(&mut gs, 4, &ureq, 8) {
                return transient_reply(format!("fdisk_uffd UNMAP send: {e:#}"));
            }
            let (_, _, st) = match fdisk_recv(&mut gs) {
                Ok(r) => r,
                Err(e) => return transient_reply(format!("fdisk_uffd UNMAP recv: {e:#}")),
            };
            if st != 0 {
                return classify_errno("fdisk_uffd.unmap", Errno::from_raw(st as i32));
            }
            let got_dp = read_mapped_page(disk_base, dp, ps);
            if got_dp.iter().any(|&b| b != 0) {
                return fatal_reply(
                    "discard_corrupt",
                    format!(
                        "DISCARD_CORRUPT fdisk_uffd page {dp} of cell {tenant}/{cell} not zero after UNMAP"
                    ),
                );
            }

            // 4. Branch by disconnect stage.
            if disconnect_stage == "after_commit_dirty" {
                // Fire COMMIT_UPLOADED onto the wire and abruptly drop both sockets mid-flight!
                let c_full = fdisk_doc4_req(
                    doc4::VIRTIO_EXTENT_T_COMMIT,
                    doc4::VIRTIO_EXTENT_COMMIT_UPLOADED,
                    5,
                    &cargs,
                    &[],
                );
                // Fired, then dropped mid-flight on purpose: the daemon must survive a commit cut
                // off, landed or not.
                let _ = fdisk_send(&mut gs, 5, &c_full, 8);
                // Its peer gone already: shut either way.
                let _ = gs.shutdown(std::net::Shutdown::Both);
                // Its peer gone already: shut either way.
                let _ = vmm.stream.shutdown(std::net::Shutdown::Both);
                return json!({
                    "ok": true,
                    "size": disk_size,
                    "resized": false,
                    "disconnected": true,
                    "disconnected_after_resize": false,
                    "uploaded": false,
                    "discard_page": dp,
                    "seed": seed,
                });
            }

            if disconnect_stage == "after_resize" && target_size > disk_size {
                // Dirty a neighbor page in guest RAM (uncommitted) alongside the uncommitted UNMAP,
                // run online `ResizeCell`, and abruptly disconnect WITHOUT `COMMIT_UPLOADED`.
                let live_page = if base_pages >= 2 {
                    let lp = (dp + 1) % base_pages;
                    fill_fdisk_page(&mut scratch, cell, lp, seed.wrapping_add(0x5555));
                    write_mapped_page(disk_base, lp, ps, &scratch);
                    Some(lp)
                } else {
                    None
                };
                match do_child_grpc_resize(control_sock, tenant, cell, target_size) {
                    Ok(()) => {
                        // Its peer gone already: shut either way.
                        let _ = gs.shutdown(std::net::Shutdown::Both);
                        // Its peer gone already: shut either way.
                        let _ = vmm.stream.shutdown(std::net::Shutdown::Both);
                        return json!({
                            "ok": true,
                            "size": target_size,
                            "resized": true,
                            "disconnected": true,
                            "disconnected_after_resize": true,
                            "uploaded": false,
                            "discard_page": dp,
                            "live_page": live_page,
                            "seed": seed,
                        });
                    }
                    Err(err_val) => {
                        if err_val.get("fatal").and_then(Value::as_bool) == Some(true) {
                            return err_val;
                        }
                        // Its peer gone already: shut either way.
                        let _ = gs.shutdown(std::net::Shutdown::Both);
                        // Its peer gone already: shut either way.
                        let _ = vmm.stream.shutdown(std::net::Shutdown::Both);
                        return json!({
                            "ok": true,
                            "size": disk_size,
                            "resized": false,
                            "disconnected": true,
                            "disconnected_after_resize": false,
                            "uploaded": false,
                            "discard_page": dp,
                            "seed": seed,
                        });
                    }
                }
            }

            // Clean full path: online ResizeCell + tail write + COMMIT_UPLOADED + byte-exact verify.
            shadow[(dp * ps) as usize..((dp + 1) * ps) as usize].fill(0);
            let mut final_size = disk_size;
            let mut resized = false;
            let mut tail_expected: Option<(u64, u64, Vec<u8>)> = None;
            if target_size > disk_size {
                match do_child_grpc_resize(control_sock, tenant, cell, target_size) {
                    Ok(()) => {
                        final_size = target_size;
                        resized = true;
                        let tail_page = (final_size / ps) - 1;
                        let tail_seed = seed.wrapping_add(99);
                        let mut tail_data = vec![0u8; ps as usize];
                        fill_fdisk_page(&mut tail_data, cell, tail_page, tail_seed);
                        write_mapped_page(disk_base, tail_page, ps, &tail_data);
                        let mut tdirty = Vec::with_capacity(16);
                        tdirty.extend_from_slice(&(tail_page * ps).to_le_bytes());
                        tdirty.extend_from_slice(&ps.to_le_bytes());
                        let c_tail = fdisk_doc4_req(
                            doc4::VIRTIO_EXTENT_T_COMMIT,
                            doc4::VIRTIO_EXTENT_COMMIT_DIRTY,
                            5,
                            &cargs,
                            &tdirty,
                        );
                        if let Err(e) = fdisk_send(&mut gs, 5, &c_tail, 8) {
                            return transient_reply(format!("fdisk_uffd tail COMMIT send: {e:#}"));
                        }
                        let (_, _, st) = match fdisk_recv(&mut gs) {
                            Ok(r) => r,
                            Err(e) => {
                                return transient_reply(format!(
                                    "fdisk_uffd tail COMMIT recv: {e:#}"
                                ));
                            }
                        };
                        if st != 0 {
                            return classify_errno(
                                "fdisk_uffd.tail_commit",
                                Errno::from_raw(st as i32),
                            );
                        }
                        tail_expected = Some((tail_page, tail_seed, tail_data));
                    }
                    Err(err_val) => {
                        if err_val.get("fatal").and_then(Value::as_bool) == Some(true) {
                            return err_val;
                        }
                    }
                }
            }

            let c_full = fdisk_doc4_req(
                doc4::VIRTIO_EXTENT_T_COMMIT,
                doc4::VIRTIO_EXTENT_COMMIT_UPLOADED,
                6,
                &cargs,
                &[],
            );
            if let Err(e) = fdisk_send(&mut gs, 6, &c_full, 8) {
                return transient_reply(format!("fdisk_uffd full COMMIT send: {e:#}"));
            }
            let (_, _, st) = match fdisk_recv(&mut gs) {
                Ok(r) => r,
                Err(e) => return transient_reply(format!("fdisk_uffd full COMMIT recv: {e:#}")),
            };
            if st != 0 {
                return classify_errno("fdisk_uffd.full_commit", Errno::from_raw(st as i32));
            }

            for p in 0..base_pages {
                let got = read_mapped_page(disk_base, p, ps);
                let exp = &shadow[(p * ps) as usize..((p + 1) * ps) as usize];
                if got.as_slice() != exp {
                    return fatal_reply(
                        "extent_corrupt",
                        format!(
                            "CORRUPT fdisk_uffd cell {tenant}/{cell} page {p} mismatch after commit"
                        ),
                    );
                }
            }
            if let Some((tail_page, _, ref exp_tail)) = tail_expected {
                let got_tail = read_mapped_page(disk_base, tail_page, ps);
                if got_tail.as_slice() != exp_tail.as_slice() {
                    return fatal_reply(
                        "extent_corrupt",
                        format!(
                            "CORRUPT fdisk_uffd cell {tenant}/{cell} tail page {tail_page} mismatch after resize+commit"
                        ),
                    );
                }
            }

            json!({
                "ok": true,
                "size": final_size,
                "resized": resized,
                "disconnected": false,
                "disconnected_after_resize": false,
                "uploaded": true,
                "discard_page": dp,
                "seed": seed,
                "tail_page": tail_expected.as_ref().map(|(p, _, _)| *p),
                "tail_seed": tail_expected.as_ref().map(|(_, s, _)| *s),
            })
        })();

        // Its peer gone already: shut either way.
        let _ = vmm.stream.shutdown(std::net::Shutdown::Both);
        // Closing: a reader's panic was printed; its replies are read already.
        let _ = reader_thread.join();
        reply
    }

    fn vm_session_fdisk_verify_post_resize(spec: &Value) -> Value {
        let Some(vms_sock) = req_str(spec, "vms_sock") else {
            return transient_reply("verify_post_resize missing vms_sock");
        };
        let Some(mem_sock) = req_str(spec, "mem_sock") else {
            return transient_reply("verify_post_resize missing mem_sock");
        };
        let Some(stream_sock) = req_str(spec, "stream_sock") else {
            return transient_reply("verify_post_resize missing stream_sock");
        };
        let tenant = req_u64(spec, "tenant", 0);
        let cell = req_u64(spec, "cell", 0);
        let ps = page_size();
        let ram_bytes = req_u64(spec, "ram_bytes", 64 * 1024).max(4 * ps).next_multiple_of(ps);
        let expected_min_size = req_u64(spec, "expected_min_size", DEFAULT_FDISK_CAPACITY);
        let window_bytes = expected_min_size.max(DEFAULT_FDISK_CAPACITY).next_multiple_of(ps);
        let dp = req_u64(spec, "discard_page", 0);
        let live_page = req_opt_u64(spec, "live_page");
        let seed = req_u64(spec, "seed", 1);

        let (uffd, wp) = match open_userfaultfd(true) {
            Ok(fd) => (fd, true),
            // No write-protect userfaultfd here: a plain one, then none (below).
            Err(_) => match open_userfaultfd(false) {
                Ok(fd) => (fd, false),
                Err(e) => return transient_reply(format!("verify_post_resize uffd: {e:#}")),
            },
        };
        let ram_base = match reserve_memory(ram_bytes) {
            Ok(b) => b,
            Err(e) => return transient_reply(format!("verify_post_resize reserve ram: {e:#}")),
        };
        let disk_base = match reserve_memory(window_bytes) {
            Ok(b) => b,
            Err(e) => {
                // SAFETY: `ram_base` was just mapped with `ram_bytes`.
                unsafe {
                    // Unmapping what it mapped: fails only for a range not mapped.
                    let _ = libc::munmap(ram_base.as_ptr().cast(), ram_bytes as usize);
                }
                return transient_reply(format!("verify_post_resize reserve disk: {e:#}"));
            }
        };
        let stream = match UnixStream::connect(mem_sock) {
            Ok(s) => s,
            Err(e) => {
                // SAFETY: Both `ram_base` and `disk_base` were mapped above.
                unsafe {
                    // Unmapping what it mapped: fails only for a range not mapped.
                    let _ = libc::munmap(ram_base.as_ptr().cast(), ram_bytes as usize);
                    // Unmapping what it mapped: fails only for a range not mapped.
                    let _ = libc::munmap(disk_base.as_ptr().cast(), window_bytes as usize);
                }
                return transient_reply(format!("verify_post_resize connect mem_sock: {e}"));
            }
        };
        // Not zero: can't fail.
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        // Not zero: can't fail.
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

        let regions = vec![
            GuestRegion {
                base_host_virt_addr: ram_base.as_ptr() as u64,
                size: ram_bytes as usize,
                offset: 0,
                page_size: ps as usize,
                pmem_id: None,
                guest_phys_addr: None,
            },
            GuestRegion {
                base_host_virt_addr: disk_base.as_ptr() as u64,
                size: window_bytes as usize,
                offset: 0,
                page_size: ps as usize,
                pmem_id: Some("disk0".to_owned()),
                guest_phys_addr: None,
            },
        ];
        let uffd_raw = uffd.as_raw_fd();
        let vmm = Arc::new(MultiRegionVmm {
            regions: vec![(ram_base, ram_bytes), (disk_base, window_bytes)],
            uffd: Some(uffd),
            wp,
            stream,
            send_lock: std::sync::Mutex::new(()),
            saw_file_entry: AtomicBool::new(false),
        });
        if let Err(e) = mem_proto::send(&vmm.stream, &FromVmm::Handshake { regions }, &[uffd_raw]) {
            return transient_reply(format!("verify_post_resize handshake send: {e}"));
        }
        loop {
            match mem_proto::recv::<ToVmm>(&vmm.stream) {
                Ok((ToVmm::Map { id, region, entries }, fds)) => {
                    if let Err(e) = vmm.apply(id, region, &entries, &fds) {
                        return transient_reply(format!("verify_post_resize apply: {e:#}"));
                    }
                }
                Ok((ToVmm::Ready, _)) => break,
                Ok((ToVmm::Persisted { .. }, _)) => {
                    return transient_reply("verify_post_resize unexpected Persisted");
                }
                Ok((
                    ToVmm::CommitQueueAttached { .. }
                    | ToVmm::CommitQueueRefused { .. }
                    | ToVmm::CommitQueueState { .. },
                    _,
                )) => {}
                Err(e) => {
                    return transient_reply(format!("verify_post_resize handshake recv: {e}"));
                }
            }
        }
        let vmm_reader = Arc::clone(&vmm);
        let reader_thread = std::thread::spawn(move || {
            while let Ok((msg, fds)) = mem_proto::recv::<ToVmm>(&vmm_reader.stream) {
                if let ToVmm::Map { id, region, entries } = msg
                    && vmm_reader.apply(id, region, &entries, &fds).is_err()
                {
                    break;
                }
            }
        });

        let reply = (|| -> Value {
            let cid = CellId { tenant, id: cell };
            let cell_client = match CellClient::connect_cell(Path::new(vms_sock), cid) {
                Ok(c) => c,
                Err(e) => {
                    return transient_reply(format!("verify_post_resize connect_cell: {e:#}"));
                }
            };
            let listener = match UnixListener::bind(stream_sock) {
                Ok(l) => l,
                Err(e) => return transient_reply(format!("verify_post_resize bind: {e}")),
            };
            let mut token = [0u8; doc4::STREAM_TOKEN_LEN];
            for (idx, b) in token.iter_mut().enumerate() {
                *b = ((seed.wrapping_add(idx as u64 * 37)) & 0xff) as u8;
            }
            if let Err(errno) = cell_client.guest_stream(
                false,
                false,
                token,
                Some("disk0"),
                true,
                false,
                listener.as_fd(),
            ) {
                return classify_errno("verify_post_resize.guest_stream", errno);
            }
            drop(listener);

            let mut gs = match UnixStream::connect(stream_sock) {
                Ok(s) => s,
                Err(e) => return transient_reply(format!("verify_post_resize connect gs: {e}")),
            };
            // Not zero: can't fail.
            let _ = gs.set_read_timeout(Some(Duration::from_secs(3)));
            // Not zero: can't fail.
            let _ = gs.set_write_timeout(Some(Duration::from_secs(3)));
            if let Err(e) = gs.write_all(&token) {
                return transient_reply(format!("verify_post_resize token: {e}"));
            }

            let info_req = fdisk_doc4_req(doc4::VIRTIO_EXTENT_T_INFO, 0, 1, &[], &[]);
            if let Err(e) = fdisk_send(&mut gs, 1, &info_req, 48 + 8) {
                return transient_reply(format!("verify_post_resize INFO send: {e:#}"));
            }
            let (_, body, status) = match fdisk_recv(&mut gs) {
                Ok(r) => r,
                Err(e) => return transient_reply(format!("verify_post_resize INFO recv: {e:#}")),
            };
            if status != 0 || body.len() != 48 {
                return classify_errno("verify_post_resize.info", Errno::from_raw(status as i32));
            }
            let disk_size = u64::from_le_bytes(body[0..8].try_into().expect("8 bytes"));
            if disk_size < expected_min_size {
                return fatal_reply(
                    "resize_lost_on_reopen",
                    format!(
                        "DATA_LOSS resize lost after abrupt disconnect on cell {tenant}/{cell}: got {disk_size} < expected_min {expected_min_size}"
                    ),
                );
            }

            // Uncommitted UNMAP on `dp` MUST NOT have been committed by `resize_disk`.
            if (dp + 1).saturating_mul(ps) <= disk_size {
                let got_dp = read_mapped_page(disk_base, dp, ps);
                if let Err(e) = verify_fdisk_page(&got_dp, cell, dp, seed.wrapping_add(dp)) {
                    return fatal_reply(
                        "discard_corrupt",
                        format!(
                            "DISCARD_CORRUPT uncommitted UNMAP leaked across resize_disk on cell {tenant}/{cell} page {dp}: {e:#}"
                        ),
                    );
                }
            }
            // Uncommitted dirty neighbor `lp` must hold either its pre-dirty committed bytes or its
            // post-dirty bytes — never zeros or torn garbage.
            if let Some(lp) = live_page
                && (lp + 1).saturating_mul(ps) <= disk_size
            {
                let got_lp = read_mapped_page(disk_base, lp, ps);
                let ok_old = verify_fdisk_page(&got_lp, cell, lp, seed.wrapping_add(lp)).is_ok();
                let ok_new =
                    verify_fdisk_page(&got_lp, cell, lp, seed.wrapping_add(0x5555)).is_ok();
                if !ok_old && !ok_new {
                    return fatal_reply(
                        "extent_corrupt",
                        format!(
                            "CORRUPT cell {tenant}/{cell} neighbor page {lp} corrupted after resize_disk + abrupt disconnect"
                        ),
                    );
                }
            }
            json!({ "ok": true, "size": disk_size })
        })();

        // Its peer gone already: shut either way.
        let _ = vmm.stream.shutdown(std::net::Shutdown::Both);
        // Closing: a reader's panic was printed; its replies are read already.
        let _ = reader_thread.join();
        reply
    }

    fn spawn_vm_session_child(spec: Value, timeout: Duration) -> Value {
        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => return transient_reply(format!("current_exe: {e}")),
        };
        let spec_str = match serde_json::to_string(&spec) {
            Ok(s) => s,
            Err(e) => return transient_reply(format!("serialize vm-session spec: {e}")),
        };
        let mut child = match std::process::Command::new(exe)
            .arg("vm-session")
            .arg("--spec")
            .arg(&spec_str)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => return transient_reply(format!("spawn vm-session: {e}")),
        };
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        // Exited already: nothing to kill; answered as a timeout.
                        let _ = child.kill();
                        // Reaped already, or killed just now: answered as a timeout.
                        let _ = child.wait();
                        return transient_reply("vm-session timeout");
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    // Exited already: nothing to kill; answered as a timeout.
                    let _ = child.kill();
                    // Reaped already, or killed just now: answered as a timeout.
                    let _ = child.wait();
                    return transient_reply(format!("vm-session try_wait: {e}"));
                }
            }
        };
        let mut out = String::new();
        if let Some(mut stdout) = child.stdout.take() {
            // Its output cut short: no reply line in it, answered as such below.
            let _ = stdout.read_to_string(&mut out);
        }
        for line in out.lines().rev() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                return val;
            }
        }
        if is_fatal_message(&out) {
            return fatal_reply("extent_corrupt", format!("vm-session fatal output: {out}"));
        }
        // A panic (Rust's exit code 101) is the client's bug: fatal, never a pass. Killed by a
        // signal (a SIGBUS once its daemon is gone, as chaos makes it) or exited otherwise
        // without a reply: transient, its status named.
        if status.code() == Some(101) {
            return harness_panic(format!("vm-session panicked: {status}"));
        }
        transient_reply(format!("vm-session exited without JSON reply: {status}"))
    }

    async fn serve_memory_with_retry(
        state: &AgentState,
        control: &mut CladefsdClient<Channel>,
        tenant: u64,
        cell: u64,
        mem_sock: &Path,
    ) -> std::result::Result<(), (bool, Value)> {
        let mut last_not_found = false;
        for attempt in 0..5 {
            let res = tokio::time::timeout(
                DEFAULT_RPC_TIMEOUT,
                control.serve_memory(proto::ServeMemoryRequest {
                    tenant,
                    cell,
                    socket: mem_sock.to_string_lossy().into_owned(),
                    persist_deadline_ms: 15_000,
                    uid: None,
                    gid: None,
                    connect_deadline_ms: 15_000,
                    diff_files: Vec::new(),
                }),
            )
            .await;
            match res {
                Ok(Ok(_)) => return Ok(()),
                Ok(Err(status)) => {
                    if is_transport_status(&status) {
                        state.invalidate_control().await;
                    }
                    let errno = control::errno(&status);
                    if matches!(errno, Some(Errno::EBUSY)) && attempt < 4 {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        continue;
                    }
                    if matches!(errno, Some(Errno::ENOENT)) || status.code() == Code::NotFound {
                        last_not_found = true;
                    }
                    return Err((
                        last_not_found,
                        classify_tonic_status("MultiVmBurst.serve_memory", &status),
                    ));
                }
                // Timed out: answered as a transient failure, naming the call.
                Err(_) => {
                    state.invalidate_control().await;
                    return Err((false, transient_reply("MultiVmBurst.serve_memory timeout")));
                }
            }
        }
        Err((last_not_found, transient_reply("MultiVmBurst.serve_memory busy")))
    }

    async fn ensure_seeded_eager_cell(
        state: &Arc<AgentState>,
        slot: usize,
        seed: u64,
    ) -> std::result::Result<(u64, u64, u64), Value> {
        if let Some(existing) = state.seeded_eager_cells.lock().await[slot] {
            return Ok(existing);
        }
        let ps = page_size();
        let ram_bytes = (64 * 1024u64).max(4 * ps).next_multiple_of(ps);
        let mut control = state.control_client().await.map_err(transient_reply)?;
        let created = match tokio::time::timeout(
            DEFAULT_RPC_TIMEOUT,
            control.create_cell(proto::CreateCellRequest {
                capacity: ram_bytes,
                token: None,
                tenant: 0,
                cell: 0,
                kind: proto::CellKind::Memory as i32,
                fsync: proto::FsyncLevel::Ordered as i32,
                upload_interval_ms: None,
                ephemeral: true,
                force_drop_wal: false,
            }),
        )
        .await
        {
            Ok(Ok(r)) => r.into_inner(),
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                return Err(classify_tonic_status("MultiVmBurst.create_eager_mem", &status));
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.invalidate_control().await;
                return Err(transient_reply("MultiVmBurst.create_eager_mem timeout"));
            }
        };
        let (tenant, cell) = (created.tenant, created.cell);
        let uniq = state.tmp_seq.fetch_add(1, Ordering::Relaxed);
        let mem_sock =
            PathBuf::from(format!("/tmp/chaos-eseed-{}-{uniq}.sock", std::process::id()));
        // Cleanup: a socket path gone already, or left in /tmp, harms no later run.
        let _ = std::fs::remove_file(&mem_sock);
        if let Err((_, err_val)) =
            serve_memory_with_retry(state, &mut control, tenant, cell, &mem_sock).await
        {
            // Cleanup: a socket path gone already, or left in /tmp, harms no later run.
            let _ = std::fs::remove_file(&mem_sock);
            // Cleanup, best effort: a temporary cell left is swept with its host.
            let _ = tokio::time::timeout(
                Duration::from_millis(800),
                control.delete_cell(proto::DeleteCellRequest { tenant, cell }),
            )
            .await;
            return Err(err_val);
        }
        let spec = json!({
            "mode": "eager_seed",
            "mem_sock": mem_sock.to_string_lossy(),
            "ram_bytes": ram_bytes,
            "cell": cell,
            "seed": seed,
        });
        let res = tokio::task::spawn_blocking(move || {
            spawn_vm_session_child(spec, Duration::from_secs(5))
        })
        .await
        // A panic of its blocking task: a fatal answer naming it (harness_panic).
        .unwrap_or_else(|e| harness_panic(format!("eager_seed join: {e}")));
        // Cleanup: a socket path gone already, or left in /tmp, harms no later run.
        let _ = std::fs::remove_file(&mem_sock);
        if res.get("ok").and_then(Value::as_bool) != Some(true) {
            // Cleanup, best effort: a temporary cell left is swept with its host.
            let _ = tokio::time::timeout(
                Duration::from_millis(800),
                control.delete_cell(proto::DeleteCellRequest { tenant, cell }),
            )
            .await;
            return Err(res);
        }
        state.seeded_eager_cells.lock().await[slot] = Some((tenant, cell, seed));
        Ok((tenant, cell, seed))
    }

    async fn op_multi_vm_burst(state: &Arc<AgentState>, req: &Value) -> Value {
        let seed = req_u64(req, "seed", 1);
        let shrink_rounds = req_u64(req, "shrink_rounds", 3).clamp(1, 6);
        let ps = page_size();
        let ram_bytes = (64 * 1024u64).max(4 * ps).next_multiple_of(ps);

        #[derive(Clone)]
        struct BurstCellReq {
            tenant: u64,
            cell: u64,
            new_size: u64,
            expected_min_size: u64,
            strict_min: bool,
            discard_page: u64,
            tracked: bool,
        }

        let mut requested_cells: Vec<BurstCellReq> = Vec::new();
        if let Some(arr) = req.get("cells").and_then(Value::as_array) {
            for item in arr.iter().take(4) {
                let tenant = req_u64(item, "tenant", 0);
                let cell = req_u64(item, "cell", 0);
                if cell != 0 {
                    requested_cells.push(BurstCellReq {
                        tenant,
                        cell,
                        new_size: req_u64(item, "new_size", 0),
                        expected_min_size: req_u64(item, "expected_min_size", 0),
                        strict_min: req_bool(item, "strict_min", false),
                        discard_page: req_u64(item, "discard_page", 1),
                        tracked: true,
                    });
                }
            }
        }
        requested_cells.sort_by_key(|c| (c.tenant, c.cell));
        requested_cells.dedup_by_key(|c| (c.tenant, c.cell));

        // Lock tracked cells in canonical `(tenant, cell)` order and drop any cached `CellClient`.
        let mut _io_guards = Vec::with_capacity(requested_cells.len());
        for c in &requested_cells {
            let lock = state.cell_io_lock((c.tenant, c.cell)).await;
            _io_guards.push(lock.lock_owned().await);
            // Whether it was open: closed now either way; no error.
            let _ = state.close_cell_now((c.tenant, c.cell)).await;
        }

        let mut control = match state.control_client().await {
            Ok(c) => c,
            Err(e) => return transient_reply(e),
        };

        // Always aim for 4 concurrent UFFD F_DISK sessions + 2 concurrent Eager ServeMemory sessions
        // (= 6 simultaneous VM sessions on this host!).
        let mut temp_cells: Vec<(u64, u64)> = Vec::new();
        let mut temp_socks: Vec<PathBuf> = Vec::new();

        struct PreparedUffd {
            req: BurstCellReq,
            spec: Value,
        }
        struct PreparedEager {
            spec: Value,
        }

        let mut uffd_sessions: Vec<PreparedUffd> = Vec::new();
        let mut eager_sessions: Vec<PreparedEager> = Vec::new();

        // Fill up to 4 F_DISK slots using temporary ephemeral disk cells if fewer tracked cells
        // currently reside on this host.
        let mut fdisk_candidates = requested_cells;
        while fdisk_candidates.len() < 4 {
            match tokio::time::timeout(
                DEFAULT_RPC_TIMEOUT,
                control.create_cell(proto::CreateCellRequest {
                    capacity: DEFAULT_FDISK_CAPACITY,
                    token: None,
                    tenant: 0,
                    cell: 0,
                    kind: proto::CellKind::Disk as i32,
                    fsync: proto::FsyncLevel::Ordered as i32,
                    upload_interval_ms: None,
                    ephemeral: true,
                    force_drop_wal: false,
                }),
            )
            .await
            {
                Ok(Ok(resp)) => {
                    let r = resp.into_inner();
                    temp_cells.push((r.tenant, r.cell));
                    fdisk_candidates.push(BurstCellReq {
                        tenant: r.tenant,
                        cell: r.cell,
                        new_size: DEFAULT_FDISK_CAPACITY + (256 * 1024),
                        expected_min_size: DEFAULT_FDISK_CAPACITY,
                        strict_min: false,
                        discard_page: (fdisk_candidates.len() as u64) % 4,
                        tracked: false,
                    });
                }
                Ok(Err(status)) => {
                    if is_transport_status(&status) {
                        state.invalidate_control().await;
                    }
                    let v = classify_tonic_status("MultiVmBurst.create_temp_disk", &status);
                    if v.get("fatal").and_then(Value::as_bool) == Some(true) {
                        return v;
                    }
                    break;
                }
                // Timed out: the control channel remade; this step of the burst ends early.
                Err(_) => {
                    state.invalidate_control().await;
                    break;
                }
            }
        }

        // Prepare ServeMemory sockets for all 4 UFFD F_DISK sessions before launching children so
        // all 6 VMs connect and hammer `cladefsd` simultaneously!
        for (idx, cand) in fdisk_candidates.into_iter().enumerate() {
            let stat = match tokio::time::timeout(
                DEFAULT_RPC_TIMEOUT,
                control.stat_cell(proto::StatCellRequest { tenant: cand.tenant, cell: cand.cell }),
            )
            .await
            {
                Ok(Ok(r)) => r.into_inner(),
                Ok(Err(status)) => {
                    if is_transport_status(&status) {
                        state.invalidate_control().await;
                    }
                    let v = classify_tonic_status("MultiVmBurst.stat", &status);
                    if v.get("fatal").and_then(Value::as_bool) == Some(true) {
                        return v;
                    }
                    continue;
                }
                // Timed out: the control channel remade; this step of the burst ends early.
                Err(_) => {
                    state.invalidate_control().await;
                    continue;
                }
            };
            if cand.strict_min && stat.capacity < cand.expected_min_size {
                return fatal_reply(
                    "size_regression",
                    format!(
                        "DATA_LOSS size regression on density fdisk cell {}/{}: stat={} < expected_min={}",
                        cand.tenant, cand.cell, stat.capacity, cand.expected_min_size
                    ),
                );
            }
            let cur_cap = stat.capacity.max(ps).next_multiple_of(ps);
            let target_size = if cand.new_size > cur_cap {
                cand.new_size.min(MAX_FDISK_CAPACITY).next_multiple_of(ps)
            } else if cur_cap < MAX_FDISK_CAPACITY {
                (cur_cap + (256 * 1024u64).max(ps)).min(MAX_FDISK_CAPACITY).next_multiple_of(ps)
            } else {
                cur_cap
            };
            let window_bytes =
                target_size.max(cur_cap).max(DEFAULT_FDISK_CAPACITY).next_multiple_of(ps);

            let mem_resp = match tokio::time::timeout(
                DEFAULT_RPC_TIMEOUT,
                control.create_cell(proto::CreateCellRequest {
                    capacity: ram_bytes,
                    token: None,
                    tenant: 0,
                    cell: 0,
                    kind: proto::CellKind::Memory as i32,
                    fsync: proto::FsyncLevel::Ordered as i32,
                    upload_interval_ms: None,
                    ephemeral: true,
                    force_drop_wal: false,
                }),
            )
            .await
            {
                Ok(Ok(r)) => r.into_inner(),
                Ok(Err(status)) => {
                    if is_transport_status(&status) {
                        state.invalidate_control().await;
                    }
                    let v = classify_tonic_status("MultiVmBurst.create_mem", &status);
                    if v.get("fatal").and_then(Value::as_bool) == Some(true) {
                        return v;
                    }
                    continue;
                }
                // Timed out: the control channel remade; this step of the burst ends early.
                Err(_) => {
                    state.invalidate_control().await;
                    continue;
                }
            };
            let mem_cid = (mem_resp.tenant, mem_resp.cell);
            temp_cells.push(mem_cid);

            let uniq = state.tmp_seq.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let mem_sock = PathBuf::from(format!("/tmp/chaos-dmem-{pid}-{uniq}.sock"));
            let stream_sock = PathBuf::from(format!("/tmp/chaos-dfdisk-{pid}-{uniq}.sock"));
            // Cleanup: a socket path gone already, or left in /tmp, harms no later run.
            let _ = std::fs::remove_file(&mem_sock);
            // Cleanup: a socket path gone already, or left in /tmp, harms no later run.
            let _ = std::fs::remove_file(&stream_sock);
            temp_socks.push(mem_sock.clone());
            temp_socks.push(stream_sock.clone());

            if let Err((_, err_val)) =
                serve_memory_with_retry(state, &mut control, mem_cid.0, mem_cid.1, &mem_sock).await
            {
                if err_val.get("fatal").and_then(Value::as_bool) == Some(true) {
                    return err_val;
                }
                continue;
            }

            let disconnect_stage = match idx {
                0 => "none",
                1 => "after_resize",
                2 => {
                    if seed.is_multiple_of(2) {
                        "after_commit_dirty"
                    } else {
                        "none"
                    }
                }
                _ => {
                    if seed.is_multiple_of(3) {
                        "after_resize"
                    } else {
                        "none"
                    }
                }
            };
            let cell_seed = seed.wrapping_add((idx as u64 + 1) * 0x10001).max(1);
            let spec = json!({
                "mode": "fdisk_uffd",
                "control_sock": state.control_sock.to_string_lossy(),
                "vms_sock": state.vms_sock.to_string_lossy(),
                "mem_sock": mem_sock.to_string_lossy(),
                "stream_sock": stream_sock.to_string_lossy(),
                "tenant": cand.tenant,
                "cell": cand.cell,
                "ram_bytes": ram_bytes,
                "window_bytes": window_bytes,
                "target_size": target_size,
                "expected_min_size": cand.expected_min_size,
                "strict_min": cand.strict_min,
                "seed": cell_seed,
                "discard_page": cand.discard_page,
                "disconnect_stage": disconnect_stage,
            });
            uffd_sessions.push(PreparedUffd { req: cand, spec });
        }

        // Prepare 2 concurrent Eager ServeMemory sessions to hammer `16cce816b` eager-VM exit
        // fencing under concurrent `ShrinkMemory(0)` governor pressure!
        for slot in 0..2 {
            let eager_seed = seed.wrapping_add((slot as u64 + 1) * 997).max(1);
            let (e_tenant, e_cell, e_seed) =
                match ensure_seeded_eager_cell(state, slot, eager_seed).await {
                    Ok(triple) => triple,
                    Err(err_val) => {
                        if err_val.get("fatal").and_then(Value::as_bool) == Some(true) {
                            return err_val;
                        }
                        continue;
                    }
                };
            let uniq = state.tmp_seq.fetch_add(1, Ordering::Relaxed);
            let mem_sock =
                PathBuf::from(format!("/tmp/chaos-deager-{}-{uniq}.sock", std::process::id()));
            // Cleanup: a socket path gone already, or left in /tmp, harms no later run.
            let _ = std::fs::remove_file(&mem_sock);
            temp_socks.push(mem_sock.clone());
            match serve_memory_with_retry(state, &mut control, e_tenant, e_cell, &mem_sock).await {
                Ok(()) => {}
                Err((not_found, err_val)) => {
                    if not_found {
                        state.seeded_eager_cells.lock().await[slot] = None;
                    }
                    if err_val.get("fatal").and_then(Value::as_bool) == Some(true) {
                        return err_val;
                    }
                    continue;
                }
            }
            let spec = json!({
                "mode": "eager_disconnect",
                "mem_sock": mem_sock.to_string_lossy(),
                "ram_bytes": ram_bytes,
                "cell": e_cell,
                "seed": e_seed,
                "hold_ms": 25 + ((seed + slot as u64 * 17) % 35),
            });
            eager_sessions.push(PreparedEager { spec });
        }

        let uffd_count = uffd_sessions.len() as u64;
        let eager_count = eager_sessions.len() as u64;
        let vms_started = uffd_count + eager_count;

        // Launch all UFFD + Eager child VM sessions simultaneously alongside ShrinkMemory(0) pressure!
        let mut uffd_handles = Vec::with_capacity(uffd_sessions.len());
        for s in uffd_sessions {
            let req_meta = s.req;
            let spec = s.spec;
            uffd_handles.push(tokio::spawn(async move {
                let res = tokio::task::spawn_blocking(move || {
                    spawn_vm_session_child(spec, Duration::from_secs(6))
                })
                .await
                // A panic of its blocking task: a fatal answer naming it (harness_panic).
                .unwrap_or_else(|e| harness_panic(format!("uffd child join: {e}")));
                (req_meta, res)
            }));
        }

        let mut eager_handles = Vec::with_capacity(eager_sessions.len());
        for s in eager_sessions {
            let spec = s.spec;
            eager_handles.push(tokio::spawn(async move {
                tokio::task::spawn_blocking(move || {
                    spawn_vm_session_child(spec, Duration::from_secs(5))
                })
                .await
                // A panic of its blocking task: a fatal answer naming it (harness_panic).
                .unwrap_or_else(|e| harness_panic(format!("eager child join: {e}")))
            }));
        }

        // Concurrent governor pressure task firing ShrinkMemory(0) while all 6 VMs are active!
        let shrink_state = Arc::clone(state);
        let shrink_handle = tokio::spawn(async move {
            let mut completed = 0u64;
            let mut fatal_err: Option<Value> = None;
            for r in 0..shrink_rounds {
                tokio::time::sleep(Duration::from_millis(12)).await;
                let Ok(mut c) = shrink_state.control_client().await else {
                    continue;
                };
                let target_bytes = if r.is_multiple_of(2) { 0 } else { 4 * 1024 * 1024 };
                match tokio::time::timeout(
                    Duration::from_millis(1500),
                    c.shrink_memory(proto::ShrinkMemoryRequest { tenant: None, target_bytes }),
                )
                .await
                {
                    Ok(Ok(_)) => completed += 1,
                    Ok(Err(status)) => {
                        if is_transport_status(&status) {
                            shrink_state.invalidate_control().await;
                        }
                        let v = classify_tonic_status("MultiVmBurst.ShrinkMemory", &status);
                        if v.get("fatal").and_then(Value::as_bool) == Some(true) {
                            fatal_err = Some(v);
                            break;
                        }
                    }
                    // Timed out: the control channel remade; the next round tries again.
                    Err(_) => {
                        shrink_state.invalidate_control().await;
                    }
                }
            }
            (completed, fatal_err)
        });

        let mut uffd_results = Vec::with_capacity(uffd_handles.len());
        let mut uffd_panic = None;
        for h in uffd_handles {
            match h.await {
                Ok(pair) => uffd_results.push(pair),
                // Its panic fails the burst, after any fatal answer (below).
                Err(err) => uffd_panic = Some(harness_panic(format!("uffd child task: {err}"))),
            }
        }
        let mut eager_results = Vec::with_capacity(eager_handles.len());
        for h in eager_handles {
            eager_results.push(match h.await {
                Ok(res) => res,
                // Its panic answered as a failed reply, naming it, as the uffd children's are.
                Err(err) => harness_panic(format!("eager child task: {err}")),
            });
        }
        let (shrinks_done, shrink_fatal, shrink_panic) = match shrink_handle.await {
            Ok((done, fatal)) => (done, fatal, None),
            // Its panic fails the burst, after any fatal answer of the VMs' (below).
            Err(err) => (0, None, Some(harness_panic(format!("MultiVmBurst shrink task: {err}")))),
        };

        // Clean up temp sockets right away; keep temp cells until post-burst reopen checks finish.
        for sock in &temp_socks {
            // Cleanup: a socket path gone already, or left in /tmp, harms no later run.
            let _ = std::fs::remove_file(sock);
        }

        // Propagate any fatal answer, ShrinkMemory's or a VM's, immediately; then a task's panic,
        // a fatal answer too.
        let is_fatal = |res: &&Value| res.get("fatal").and_then(Value::as_bool) == Some(true);
        let is_found =
            |res: &&Value| is_fatal(res) && req_str(res, "kind") != Some("harness_panic");
        let vm_results = || eager_results.iter().chain(uffd_results.iter().map(|(_, res)| res));
        let failed = shrink_fatal
            .or_else(|| vm_results().find(is_found).cloned())
            .or_else(|| vm_results().find(is_fatal).cloned())
            .or(uffd_panic)
            .or(shrink_panic);
        if let Some(failed) = failed {
            for &(t, c) in &temp_cells {
                // Cleanup, best effort: a temporary cell left is swept with its host.
                let _ = tokio::time::timeout(
                    Duration::from_millis(400),
                    control.delete_cell(proto::DeleteCellRequest { tenant: t, cell: c }),
                )
                .await;
            }
            return failed;
        }

        let mut disconnects = 0u64;
        let mut resizes = 0u64;
        for res in &eager_results {
            if res.get("ok").and_then(Value::as_bool) == Some(true)
                && req_bool(res, "disconnected", false)
            {
                disconnects += 1;
            }
        }

        let mut cell_summaries: Vec<Value> = Vec::new();
        for (req_meta, res) in uffd_results {
            if res.get("ok").and_then(Value::as_bool) != Some(true) {
                continue;
            }
            let final_size = req_u64(&res, "size", req_meta.expected_min_size);
            let resized = req_bool(&res, "resized", false);
            let disconnected = req_bool(&res, "disconnected", false);
            let disconnected_after_resize = req_bool(&res, "disconnected_after_resize", false);
            let mut uploaded = req_bool(&res, "uploaded", false);
            let dp = req_u64(&res, "discard_page", req_meta.discard_page);
            let cell_seed = req_u64(&res, "seed", seed);
            let live_page = req_opt_u64(&res, "live_page");
            if disconnected {
                disconnects += 1;
            }
            if resized {
                resizes += 1;
            }

            // Immediate reopen durability + atomicity verification after online `ResizeCell`
            // (including across abrupt mid-flight disconnect without `COMMIT_UPLOADED`!).
            if resized {
                match tokio::time::timeout(
                    DEFAULT_RPC_TIMEOUT,
                    control.stat_cell(proto::StatCellRequest {
                        tenant: req_meta.tenant,
                        cell: req_meta.cell,
                    }),
                )
                .await
                {
                    Ok(Ok(r)) => {
                        let got_cap = r.into_inner().capacity;
                        if got_cap < final_size {
                            return fatal_reply(
                                "resize_lost_on_reopen",
                                format!(
                                    "DATA_LOSS density resize lost on reopen (StatCell) cell {}/{}: got {got_cap} < committed {final_size}",
                                    req_meta.tenant, req_meta.cell
                                ),
                            );
                        }
                    }
                    Ok(Err(status)) => {
                        if is_transport_status(&status) {
                            state.invalidate_control().await;
                        }
                        let v = classify_tonic_status("MultiVmBurst.reopen_stat", &status);
                        if v.get("fatal").and_then(Value::as_bool) == Some(true) {
                            return v;
                        }
                    }
                    // Timed out under faults: this check skipped; a fatal answer is checked above.
                    Err(_) => {}
                }

                let vms_sock2 = state.vms_sock.clone();
                let cid = CellId { tenant: req_meta.tenant, id: req_meta.cell };
                let reopen = tokio::task::spawn_blocking(move || {
                    let c = CellClient::connect_cell(&vms_sock2, cid)?;
                    let info = c.info().map_err(cladefs::Error::new)?;
                    Ok::<u64, cladefs::Error>(info.capacity)
                })
                .await;
                if let Ok(Ok(reopen_cap)) = reopen
                    && reopen_cap < final_size
                {
                    return fatal_reply(
                        "resize_lost_on_reopen",
                        format!(
                            "DATA_LOSS density resize lost on reopen (CellClient.info) cell {}/{}: got {reopen_cap} < committed {final_size}",
                            req_meta.tenant, req_meta.cell
                        ),
                    );
                }

                if disconnected_after_resize && req_meta.tracked {
                    // Verify via fresh UFFD F_DISK reopen that uncommitted UNMAP did not leak
                    // across `resize_disk` and grown size persisted atomically.
                    if let Ok(Ok(vmem)) = tokio::time::timeout(
                        DEFAULT_RPC_TIMEOUT,
                        control.create_cell(proto::CreateCellRequest {
                            capacity: ram_bytes,
                            token: None,
                            tenant: 0,
                            cell: 0,
                            kind: proto::CellKind::Memory as i32,
                            fsync: proto::FsyncLevel::Ordered as i32,
                            upload_interval_ms: None,
                            ephemeral: true,
                            force_drop_wal: false,
                        }),
                    )
                    .await
                    {
                        let vr = vmem.into_inner();
                        let uniq = state.tmp_seq.fetch_add(1, Ordering::Relaxed);
                        let pid = std::process::id();
                        let v_msock = PathBuf::from(format!("/tmp/chaos-dvmem-{pid}-{uniq}.sock"));
                        let v_ssock = PathBuf::from(format!("/tmp/chaos-dvstr-{pid}-{uniq}.sock"));
                        // Cleanup: a socket path gone already, or left in /tmp, harms no later run.
                        let _ = std::fs::remove_file(&v_msock);
                        // Cleanup: a socket path gone already, or left in /tmp, harms no later run.
                        let _ = std::fs::remove_file(&v_ssock);
                        if serve_memory_with_retry(
                            state,
                            &mut control,
                            vr.tenant,
                            vr.cell,
                            &v_msock,
                        )
                        .await
                        .is_ok()
                        {
                            let vspec = json!({
                                "mode": "fdisk_verify_post_resize",
                                "vms_sock": state.vms_sock.to_string_lossy(),
                                "mem_sock": v_msock.to_string_lossy(),
                                "stream_sock": v_ssock.to_string_lossy(),
                                "tenant": req_meta.tenant,
                                "cell": req_meta.cell,
                                "ram_bytes": ram_bytes,
                                "expected_min_size": final_size,
                                "discard_page": dp,
                                "live_page": live_page,
                                "seed": cell_seed,
                            });
                            let vres = tokio::task::spawn_blocking(move || {
                                spawn_vm_session_child(vspec, Duration::from_secs(5))
                            })
                            .await
                            // A panic of its blocking task: a fatal answer naming it (harness_panic).
                            .unwrap_or_else(|e| {
                                harness_panic(format!("verify_post_resize join: {e}"))
                            });
                            // Cleanup: a socket path gone already, or left in /tmp, harms no later
                            // run.
                            let _ = std::fs::remove_file(&v_msock);
                            // Cleanup: a socket path gone already, or left in /tmp, harms no later
                            // run.
                            let _ = std::fs::remove_file(&v_ssock);
                            // Cleanup, best effort: a temporary cell left is swept with its host.
                            let _ = tokio::time::timeout(
                                Duration::from_millis(800),
                                control.delete_cell(proto::DeleteCellRequest {
                                    tenant: vr.tenant,
                                    cell: vr.cell,
                                }),
                            )
                            .await;
                            if vres.get("fatal").and_then(Value::as_bool) == Some(true) {
                                return vres;
                            }
                        } else {
                            // Cleanup: a socket path gone already, or left in /tmp, harms no later
                            // run.
                            let _ = std::fs::remove_file(&v_msock);
                            // Cleanup: a socket path gone already, or left in /tmp, harms no later
                            // run.
                            let _ = std::fs::remove_file(&v_ssock);
                            // Cleanup, best effort: a temporary cell left is swept with its host.
                            let _ = tokio::time::timeout(
                                Duration::from_millis(800),
                                control.delete_cell(proto::DeleteCellRequest {
                                    tenant: vr.tenant,
                                    cell: vr.cell,
                                }),
                            )
                            .await;
                        }
                    }

                    // Upload resized root + capacity to S3 so cross-host failover & audit see it!
                    if let Ok(Ok(_)) = tokio::time::timeout(
                        DEFAULT_RPC_TIMEOUT,
                        control.sync_cell(proto::SyncCellRequest {
                            tenant: req_meta.tenant,
                            cell: req_meta.cell,
                        }),
                    )
                    .await
                    {
                        uploaded = true;
                    }
                }
            }

            if req_meta.tracked {
                cell_summaries.push(json!({
                    "tenant": req_meta.tenant,
                    "cell": req_meta.cell,
                    "ok": true,
                    "size": final_size,
                    "resized": resized,
                    "disconnected": disconnected,
                    "uploaded": uploaded,
                    "discard_page": dp,
                    "seed": cell_seed,
                    "tail_page": req_opt_u64(&res, "tail_page"),
                    "tail_seed": req_opt_u64(&res, "tail_seed"),
                }));
            }
        }

        // Delete all temporary ephemeral memory and disk cells created for this burst.
        for (t, c) in temp_cells {
            // Cleanup, best effort: a temporary cell left is swept with its host.
            let _ = tokio::time::timeout(
                Duration::from_millis(800),
                control.delete_cell(proto::DeleteCellRequest { tenant: t, cell: c }),
            )
            .await;
        }

        // Catch any `OpenCell::drop` or daemon panics immediately after the burst tears down!
        if let Some(panic_line) = state.check_panic().await {
            return json!({
                "ok": false,
                "fatal": true,
                "kind": "cladefsd_panic",
                "status": "panic",
                "error": panic_line,
            });
        }

        json!({
            "ok": true,
            "vms_started": vms_started,
            "uffd_vms": uffd_count,
            "eager_vms": eager_count,
            "disconnects": disconnects,
            "resizes": resizes,
            "shrinks": shrinks_done,
            "cells": cell_summaries,
        })
    }

    // -------------------------------------------------------------------------
    // CancelMidRpc: mid-flight future drop / Unix socket close cancellation
    // -------------------------------------------------------------------------

    async fn op_cancel_mid_rpc(state: &Arc<AgentState>, req: &Value) -> Value {
        let target_rpc = req_str(req, "target_rpc").unwrap_or("warm_version");
        let delay_ms = req_u64(req, "delay_ms", 5).min(15);
        let close_socket = req_bool(req, "close_socket", false);
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        let version = req_u64(req, "version", 1);
        let token = req_u64(req, "token", 2);
        let peer = req_str(req, "peer").unwrap_or("10.0.0.3:7000").to_owned();
        let capacity = req_u64(req, "capacity", DEFAULT_CELL_CAPACITY);
        let seed = req_u64(req, "seed", 1);

        if target_rpc == "vms_write" {
            if cell == 0 {
                return json!({ "ok": true, "cancelled": false, "rpc": "vms_write" });
            }
            let vms_sock = state.vms_sock.clone();
            let cid = CellId { tenant, id: cell };
            let opened = tokio::task::spawn_blocking(move || {
                DaemonConnection::connect(&vms_sock)?.open_cell(cid)
            })
            .await;
            let Ok(Ok(client)) = opened else {
                return json!({ "ok": true, "cancelled": false, "rpc": "vms_write" });
            };
            let seq =
                match tokio::time::timeout(Duration::from_millis(300), client.info_async()).await {
                    Ok(Ok(info)) => info.next_sequence.max(info.sequence_floor) + 64 + (seed % 32),
                    _ => 999_000 + (seed % 1000),
                };
            let payload = build_extent_payload(client.cell(), seq, 4, seed);
            let write_fut = async {
                // Cancelled mid-flight on purpose: its outcome is not the check; the reopen after
                // is.
                let _ = client
                    .write_with_barriers_async(
                        ExtentId { cell: client.cell(), sequence: seq },
                        0,
                        &[VolatileSlice::from(payload.as_slice())],
                        WriteBarriers::default(),
                    )
                    .await;
                // Cancelled mid-flight on purpose: its outcome is not the check; the reopen after
                // is.
                let _ = client.commit_async(None, Commit::Uploaded).await;
            };
            let cancelled = tokio::select! {
                () = write_fut => false,
                () = tokio::time::sleep(Duration::from_millis(delay_ms)) => true,
            };
            // Drop `client` immediately to close the Unix socket mid-flight!
            let _ = tokio::task::spawn_blocking(move || drop(client)).await;
            return json!({
                "ok": true,
                "cancelled": cancelled,
                "rpc": "vms_write",
                "delay_ms": delay_ms,
            });
        }

        // Either open a dedicated Unix socket channel (to drop/close socket mid-RPC) or clone the
        // persistent multiplexed channel (to emit HTTP/2 RST_STREAM mid-RPC).
        let mut client = if close_socket {
            match tokio::time::timeout(
                Duration::from_millis(500),
                control::connect(&state.control_sock),
            )
            .await
            {
                Ok(Ok(c)) => c,
                _ => return transient_reply("CancelMidRpc connect failed"),
            }
        } else {
            match state.control_client().await {
                Ok(c) => c,
                Err(e) => return transient_reply(e),
            }
        };

        let sleep = tokio::time::sleep(Duration::from_millis(delay_ms));
        tokio::pin!(sleep);

        let result: Option<std::result::Result<(), Status>> = match target_rpc {
            "warm_version" => tokio::select! {
                r = client.warm_version(proto::WarmVersionRequest {
                    tenant,
                    cell: cell.max(1),
                    version: version.max(1),
                    target_tenant: None,
                }) => Some(r.map(|_| ())),
                () = &mut sleep => None,
            },
            "place_cell" => tokio::select! {
                r = client.place_cell(proto::PlaceCellRequest {
                    token,
                    tenant,
                    cell: cell.max(1),
                    require_fsync: None,
                }) => {
                    Some(r.map(|_| ()))
                }
                () = &mut sleep => None,
            },
            // Offered to a host that doesn't take it, the offer given up half-way and taken back.
            "migrate" => {
                let source = cell_move::incarnation(&mut client).await;
                // Of no daemon's incarnation, the offer is refused, which is an answer too.
                let source = source.map_or(0, |source| source.into_inner());
                let offered = cladefs::CellId { tenant, id: cell.max(1) };
                let mut moving = CellMove::new(offered, (source, &peer), source ^ 1);
                let started = tokio::select! {
                    r = moving.start(&mut client) => Some(r.map(|_| ())),
                    () = &mut sleep => None,
                };
                // Refused of a cell that isn't this host's; whoever opens it here ends the offer.
                let _ = tokio::time::timeout(DEFAULT_RPC_TIMEOUT, moving.abort(&mut client)).await;
                started
            }
            "create_cell" => tokio::select! {
                r = client.create_cell(proto::CreateCellRequest {
                    capacity,
                    token: Some(token),
                    tenant,
                    cell,
                    kind: proto::CellKind::Disk as i32,
                    fsync: parse_fsync_level(req),
                    upload_interval_ms: None,
                    ephemeral: false,
                    force_drop_wal: false,
                }) => Some(r.map(|_| ())),
                () = &mut sleep => None,
            },
            "fork" => {
                let freq = proto::ForkCellRequest {
                    version: version.max(1),
                    tenant,
                    cell: cell.max(1),
                    target_tenant: None,
                    persistent: Some(false),
                    warm: Some(true),
                    token: None,
                    capacity: None,
                    fsync: 0,
                };
                tokio::select! {
                    r = client.fork_cell(freq) => Some(r.map(|_| ())),
                    () = &mut sleep => None,
                }
            }
            "upload" => tokio::select! {
                r = client.sync_cell(proto::SyncCellRequest { tenant, cell: cell.max(1) }) => {
                    Some(r.map(|_| ()))
                }
                () = &mut sleep => None,
            },
            "resize" => tokio::select! {
                r = client.resize_cell(proto::ResizeCellRequest {
                    capacity: capacity.max(DEFAULT_FDISK_CAPACITY),
                    tenant,
                    cell: cell.max(1),
                }) => Some(r.map(|_| ())),
                () = &mut sleep => None,
            },
            "shrink_memory" => tokio::select! {
                r = client.shrink_memory(proto::ShrinkMemoryRequest {
                    tenant: None,
                    target_bytes: 0,
                }) => Some(r.map(|_| ())),
                () = &mut sleep => None,
            },
            _ => None,
        };

        // Explicitly drop `client` (closing the dedicated Unix socket if `close_socket`).
        drop(client);

        if let Some(Err(ref status)) = result {
            let classified = classify_tonic_status("CancelMidRpc", &status);
            if classified.get("fatal").and_then(Value::as_bool) == Some(true) {
                return classified;
            }
        }
        json!({
            "ok": true,
            "cancelled": result.is_none(),
            "rpc": target_rpc,
            "delay_ms": delay_ms,
            "close_socket": close_socket,
        })
    }

    // -------------------------------------------------------------------------
    // SetDiskGovernance: live disk cap / cache_cap / dirty_budget / headroom updates
    // Exercises `disks.rs::update_governance` (`disk_pool_governance_update`).
    // -------------------------------------------------------------------------

    async fn op_set_disk_governance(state: &Arc<AgentState>, req: &Value) -> Value {
        let id = req_str(req, "disk_id").unwrap_or("disk-0").to_owned();
        let cap_bytes = req.get("cap_bytes").and_then(Value::as_u64);
        let clear_cap = req_bool(req, "clear_cap", false);
        let cache_cap_bytes = req.get("cache_cap_bytes").and_then(Value::as_u64);
        let clear_cache_cap = req_bool(req, "clear_cache_cap", false);
        let dirty_budget_bytes = req.get("dirty_budget_bytes").and_then(Value::as_u64);
        let clear_dirty_budget = req_bool(req, "clear_dirty_budget", false);
        // Past a u32: no headroom percent, as if none asked.
        let headroom_percent =
            req.get("headroom_percent").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok());
        let clear_headroom = req_bool(req, "clear_headroom", false);
        let placement = match req_str(req, "placement") {
            None => None,
            Some("drain") => Some(proto::DiskPlacementMode::DiskPlacementDrain as i32),
            Some("read_only") => Some(proto::DiskPlacementMode::DiskPlacementReadOnly as i32),
            Some("read_write") => Some(proto::DiskPlacementMode::DiskPlacementReadWrite as i32),
            Some(other) => {
                return transient_reply(format!("SetDiskGovernance unknown placement {other:?}"));
            }
        };

        let mut client = match state.control_client().await {
            Ok(c) => c,
            Err(e) => return transient_reply(e),
        };
        let grpc_req = proto::SetDiskGovernanceRequest {
            id: id.clone(),
            cap_bytes,
            clear_cap,
            cache_cap_bytes,
            clear_cache_cap,
            headroom_bytes: None,
            headroom_percent,
            clear_headroom,
            dirty_budget_bytes,
            clear_dirty_budget,
            placement,
        };
        match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, client.set_disk_governance(grpc_req)).await
        {
            Ok(Ok(_)) => json!({ "ok": true, "disk_id": id }),
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                if status.code() == Code::NotFound {
                    return transient_reply(format!("SetDiskGovernance disk {id} not found"));
                }
                classify_tonic_status("SetDiskGovernance", &status)
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.invalidate_control().await;
                transient_reply("SetDiskGovernance timeout")
            }
        }
    }

    // -------------------------------------------------------------------------
    // StreamAbuse: exercise doc-4 guest Unix stream error/supersede/backpressure paths
    // (`stream_bounds_err`, `stream_supersede`, `stream_credit_wait`, `stream_partial_write`).
    // -------------------------------------------------------------------------

    async fn op_stream_abuse(state: &Arc<AgentState>, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        let seed = req_u64(req, "seed", 1);
        if cell == 0 {
            return transient_reply("StreamAbuse requires non-zero cell");
        }
        let vms_sock = state.vms_sock.clone();
        let pid = std::process::id();
        static ABUSE_SEQ: AtomicU64 = AtomicU64::new(1);
        let seq = ABUSE_SEQ.fetch_add(1, Ordering::Relaxed);
        let stream_sock = PathBuf::from(format!("/tmp/cladefs-stream-abuse-{pid}-{seq}.sock"));

        let res = tokio::task::spawn_blocking(move || -> Value {
            // Cleanup: a socket path gone already, or left in /tmp, harms no later run.
            let _ = std::fs::remove_file(&stream_sock);
            let cid = CellId { tenant, id: cell };
            let cell_client = match CellClient::connect_cell(&vms_sock, cid) {
                Ok(c) => c,
                Err(e) => return transient_reply(format!("StreamAbuse connect_cell: {e:#}")),
            };
            let listener = match UnixListener::bind(&stream_sock) {
                Ok(l) => l,
                Err(e) => return transient_reply(format!("StreamAbuse bind: {e}")),
            };
            let mut token = [0u8; doc4::STREAM_TOKEN_LEN];
            for (idx, b) in token.iter_mut().enumerate() {
                *b = ((seed.wrapping_add((idx as u64).wrapping_mul(31))) & 0xff) as u8;
            }
            if let Err(errno) = cell_client.guest_stream(
                false,
                false,
                token,
                None,
                false,
                false,
                listener.as_fd(),
            ) {
                // Cleanup: a socket path gone already, or left in /tmp, harms no later run.
                let _ = std::fs::remove_file(&stream_sock);
                if is_fatal_errno(errno) {
                    return json!({
                        "ok": false,
                        "fatal": true,
                        "kind": "extent_corrupt",
                        "error": format!("StreamAbuse guest_stream fatal errno {errno:?}"),
                    });
                }
                return transient_reply(format!("StreamAbuse guest_stream: {errno:?}"));
            }
            drop(listener);

            let info_req = fdisk_doc4_req(doc4::VIRTIO_EXTENT_T_INFO, 0, 1, &[], &[]);
            let mut bounds_closed = false;
            let mut superseded = false;
            let mut pipelined_ok = 0u64;

            // 1. Out-of-bounds StreamRequest header -> `stream_bounds_err`.
            if let Ok(mut s1) = UnixStream::connect(&stream_sock) {
                // Not zero: can't fail.
                let _ = s1.set_read_timeout(Some(Duration::from_secs(2)));
                // Not zero: can't fail.
                let _ = s1.set_write_timeout(Some(Duration::from_secs(2)));
                if s1.write_all(&token).is_ok() {
                    let mut bad_hdr = [0u8; 16];
                    bad_hdr[0..8].copy_from_slice(&1u64.to_le_bytes());
                    // readable=0, writable=0 -> violates `size_of::<RequestHeader>()..=MAX_READABLE`.
                    let _ = s1.write_all(&bad_hdr);
                    let mut probe_buf = [0u8; 16];
                    match s1.read(&mut probe_buf) {
                        // No answer within its timeout: inconclusive, not counted as closed.
                        Err(err) if is_timeout(&err) => {}
                        // Closed or reset: the daemon refused the out-of-bounds request, as it
                        // should.
                        Ok(0) | Err(_) => bounds_closed = true,
                        Ok(n) => {
                            // Cleanup: a socket path gone already, or left in /tmp, harms no later
                            // run.
                            let _ = std::fs::remove_file(&stream_sock);
                            return json!({
                                "ok": false,
                                "fatal": true,
                                "kind": "protocol_violation",
                                "error": format!("StreamAbuse expected EOF on out-of-bounds header, got {n} bytes"),
                            });
                        }
                    }
                }
            }

            // 2. Concurrent second authenticated stream -> `stream_supersede`.
            if let Ok(mut s2) = UnixStream::connect(&stream_sock) {
                // Not zero: can't fail.
                let _ = s2.set_read_timeout(Some(Duration::from_secs(2)));
                // Not zero: can't fail.
                let _ = s2.set_write_timeout(Some(Duration::from_secs(2)));
                if s2.write_all(&token).is_ok()
                    && fdisk_send(&mut s2, 2, &info_req, 48 + 8).is_ok()
                    && matches!(fdisk_recv(&mut s2), Ok((_, ref b, 0)) if b.len() == 48)
                {
                    // Keep `s2` open while opening `s3` with the same token to supersede `s2`.
                    if let Ok(mut s3) = UnixStream::connect(&stream_sock) {
                        // Not zero: can't fail.
                        let _ = s3.set_read_timeout(Some(Duration::from_secs(3)));
                        // Not zero: can't fail.
                        let _ = s3.set_write_timeout(Some(Duration::from_secs(3)));
                        if s3.write_all(&token).is_ok()
                            && fdisk_send(&mut s3, 3, &info_req, 48 + 8).is_ok()
                            && matches!(fdisk_recv(&mut s3), Ok((_, ref b, 0)) if b.len() == 48)
                        {
                            let mut eof_buf = [0u8; 16];
                            // Superseded only if the old stream was closed or reset; an answer,
                            // or none within its timeout, leaves it unconfirmed.
                            superseded = match s2.read(&mut eof_buf) {
                                Ok(n) => n == 0,
                                Err(err) => !is_timeout(&err),
                            };
                            drop(s2);

                            // 3. Shrink client SO_RCVBUF and pipeline INFO requests with large
                            //    declared `writable` (512 KiB each; 280 * 512 KiB = 140 MiB >
                            //    STREAM_BYTES 64 MiB and 280 > STREAM_REQUESTS 256) before
                            //    draining replies -> `stream_partial_write` + `stream_credit_wait`.
                            let small_buf: libc::c_int = 4096;
                            // SAFETY: `s3` is a valid open UnixStream fd and `small_buf` is a
                            // properly initialized `c_int` of size `size_of::<libc::c_int>()`.
                            let _ = unsafe {
                                libc::setsockopt(
                                    s3.as_raw_fd(),
                                    libc::SOL_SOCKET,
                                    libc::SO_RCVBUF,
                                    (&raw const small_buf).cast(),
                                    size_of::<libc::c_int>() as libc::socklen_t,
                                )
                            };
                            let burst: u64 = 280;
                            let mut sent: u64 = 0;
                            for k in 0..burst {
                                let req_bytes = fdisk_doc4_req(
                                    doc4::VIRTIO_EXTENT_T_INFO,
                                    0,
                                    100 + k,
                                    &[],
                                    &[],
                                );
                                if fdisk_send(&mut s3, 100 + k, &req_bytes, 512 * 1024).is_err() {
                                    break;
                                }
                                sent += 1;
                            }
                            std::thread::sleep(Duration::from_millis(25));
                            for _ in 0..sent {
                                match fdisk_recv(&mut s3) {
                                    Ok((_, body, 0)) if body.len() == 48 => {
                                        pipelined_ok += 1;
                                    }
                                    Ok((_, body, status)) => {
                                        let errno = Errno::from_raw(status as i32);
                                        if is_fatal_errno(errno) {
                                            // Cleanup: a socket path gone already, or left in /tmp,
                                            // harms no later run.
                                            let _ = std::fs::remove_file(&stream_sock);
                                            return json!({
                                                "ok": false,
                                                "fatal": true,
                                                "kind": "extent_corrupt",
                                                "error": format!("StreamAbuse pipelined INFO fatal status={status} len={}", body.len()),
                                            });
                                        }
                                        break;
                                    }
                                    // The connection broken: the pipeline ends; what it got is
                                    // checked below.
                                    Err(_) => break,
                                }
                            }
                        }
                    }
                }
            }

            // Cleanup: a socket path gone already, or left in /tmp, harms no later run.
            let _ = std::fs::remove_file(&stream_sock);
            drop(cell_client);
            json!({
                "ok": true,
                "bounds_closed": bounds_closed,
                "superseded": superseded,
                "pipelined_ok": pipelined_ok,
            })
        })
        .await;

        match res {
            Ok(v) => v,
            Err(e) => transient_reply(format!("StreamAbuse task join: {e}")),
        }
    }

    async fn op_set_scoped_peers(state: &AgentState, req: &Value) -> Value {
        let mut client = match state.control_client().await {
            Ok(c) => c,
            Err(e) => return transient_reply(e),
        };
        let peers: Vec<proto::PeerEndpoint> = req
            .get("peers")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        let address = item.get("address").and_then(Value::as_str)?.to_owned();
                        let zone =
                            item.get("zone").and_then(Value::as_str).unwrap_or_default().to_owned();
                        let site = item.get("site").and_then(Value::as_str).map(str::to_owned);
                        Some(proto::PeerEndpoint { address, site, zone })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let count = peers.len();
        match tokio::time::timeout(
            DEFAULT_RPC_TIMEOUT,
            client.set_scoped_peers(proto::SetScopedPeersRequest { peers }),
        )
        .await
        {
            Ok(Ok(_)) => json!({ "ok": true, "peers": count }),
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                classify_tonic_status("SetScopedPeers", &status)
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.invalidate_control().await;
                transient_reply("SetScopedPeers timeout")
            }
        }
    }

    async fn op_decommission_host(state: &AgentState, req: &Value) -> Value {
        let incarnation = req_u64(req, "incarnation", 0);
        if incarnation == 0 {
            return transient_reply("DecommissionHost requires non-zero incarnation");
        }
        let none_ok = req_bool(req, "none_ok", true);
        let mut client = match state.control_client().await {
            Ok(c) => c,
            Err(e) => return transient_reply(e),
        };
        match tokio::time::timeout(
            DEFAULT_RPC_TIMEOUT,
            client.decommission_host(proto::DecommissionHostRequest { incarnation, none_ok }),
        )
        .await
        {
            Ok(Ok(_)) => json!({ "ok": true, "incarnation": incarnation }),
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                classify_tonic_status("DecommissionHost", &status)
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.invalidate_control().await;
                transient_reply("DecommissionHost timeout")
            }
        }
    }

    async fn op_get_incarnation(state: &AgentState) -> Value {
        let mut client = match state.control_client().await {
            Ok(c) => c,
            Err(e) => return transient_reply(e),
        };
        match tokio::time::timeout(
            DEFAULT_RPC_TIMEOUT,
            client.get_stats(proto::GetStatsRequest {
                wait_ms: 0,
                leave_out_histograms: true,
                leave_out_guests: true,
                leave_out_vms: true,
            }),
        )
        .await
        {
            Ok(Ok(resp)) => {
                let r = resp.into_inner();
                json!({
                    "ok": true,
                    "incarnation": r.incarnation,
                })
            }
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                classify_tonic_status("GetIncarnation", &status)
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.invalidate_control().await;
                transient_reply("GetIncarnation timeout")
            }
        }
    }

    async fn op_drain_host(state: &AgentState, req: &Value) -> Value {
        let wipe_disk = req_bool(req, "wipe_disk", true);
        let timeout_ms = req_u64(req, "timeout_ms", 6000).clamp(500, 30_000);

        // Close all agent-held CellClient connections before SIGTERM (simulating VMs already
        // migrated/stopped by sandbox-host).
        let closed = state.close_all_cells().await;
        let _closed_readers = state.close_all_version_readers().await;

        let mut drained_incarnation = 0u64;
        if let Ok(mut client) = state.control_client().await
            && let Ok(Ok(resp)) = tokio::time::timeout(
                Duration::from_millis(800),
                client.get_stats(proto::GetStatsRequest {
                    wait_ms: 0,
                    leave_out_histograms: true,
                    leave_out_guests: true,
                    leave_out_vms: true,
                }),
            )
            .await
        {
            drained_incarnation = resp.into_inner().incarnation;
        }
        state.invalidate_control().await;

        let pid_path = Path::new("/run/cladefsd/cladefsd.pid");
        let Ok(pid_str) = std::fs::read_to_string(pid_path) else {
            return transient_reply("DrainHost: cladefsd.pid absent");
        };
        let Ok(pid) = pid_str.trim().parse::<i32>() else {
            return transient_reply(format!("DrainHost: invalid pid {pid_str:?}"));
        };
        if pid <= 1 {
            return transient_reply(format!("DrainHost: refusing pid {pid}"));
        }

        let wipe_marker = Path::new("/tmp/pod-wipe-on-restart");
        if wipe_disk {
            if let Err(e) = std::fs::write(wipe_marker, b"1\n") {
                return transient_reply(format!("DrainHost: writing wipe marker: {e}"));
            }
        }

        // SAFETY: `pid` was parsed as a positive process ID (> 1) from `/run/cladefsd/cladefsd.pid`.
        let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
        if rc != 0 {
            // Marker cleanup on failed signal: best-effort, harmless if already absent.
            let _ = std::fs::remove_file(wipe_marker);
            return transient_reply(format!(
                "DrainHost: kill({pid}, SIGTERM) failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut exited = false;
        while Instant::now() < deadline {
            if let Some(panic_line) = state.check_panic().await {
                return fatal_reply("cladefsd_panic", panic_line);
            }
            // SAFETY: signal 0 only checks process existence without delivering a signal.
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            if !alive {
                exited = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        if let Some(panic_line) = state.check_panic().await {
            return fatal_reply("cladefsd_panic", panic_line);
        }
        if !exited {
            // Marker cleanup when drain timed out under partition/load so a later clean restart
            // does not unexpectedly wipe the disk.
            let _ = std::fs::remove_file(wipe_marker);
            return transient_reply(format!(
                "DrainHost: pid {pid} still alive after {timeout_ms}ms"
            ));
        }

        json!({
            "ok": true,
            "pid": pid,
            "closed_cells": closed,
            "drained_incarnation": drained_incarnation,
            "wiped": wipe_disk,
        })
    }

    async fn op_stop_daemon(state: &AgentState, req: &Value) -> Value {
        let timeout_ms = req_u64(req, "timeout_ms", 4000).clamp(500, 15_000);
        let closed = state.close_all_cells().await;
        let _closed_readers = state.close_all_version_readers().await;
        let mut stopped_incarnation = 0u64;
        if let Ok(mut client) = state.control_client().await
            && let Ok(Ok(resp)) = tokio::time::timeout(
                Duration::from_millis(500),
                client.get_stats(proto::GetStatsRequest {
                    wait_ms: 0,
                    leave_out_histograms: true,
                    leave_out_guests: true,
                    leave_out_vms: true,
                }),
            )
            .await
        {
            stopped_incarnation = resp.into_inner().incarnation;
        }
        state.invalidate_control().await;

        let pid_path = Path::new("/run/cladefsd/cladefsd.pid");
        let Ok(pid_str) = std::fs::read_to_string(pid_path) else {
            return transient_reply("StopDaemon: cladefsd.pid absent");
        };
        let Ok(pid) = pid_str.trim().parse::<i32>() else {
            return transient_reply(format!("StopDaemon: invalid pid {pid_str:?}"));
        };
        if pid <= 1 {
            return transient_reply(format!("StopDaemon: refusing pid {pid}"));
        }

        let kill_marker = Path::new("/tmp/intentional-kill");
        if let Err(e) = std::fs::write(kill_marker, b"1\n") {
            return transient_reply(format!("StopDaemon: writing intentional-kill marker: {e}"));
        }

        // SAFETY: `pid` was parsed as a positive process ID (> 1) from `/run/cladefsd/cladefsd.pid`.
        let rc = unsafe { libc::kill(pid, libc::SIGKILL) };
        if rc != 0 {
            // Marker cleanup on failed signal: best-effort, harmless if already absent.
            let _ = std::fs::remove_file(kill_marker);
            return transient_reply(format!(
                "StopDaemon: kill({pid}, SIGKILL) failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut exited = false;
        while Instant::now() < deadline {
            if let Some(panic_line) = state.check_panic().await {
                return fatal_reply("cladefsd_panic", panic_line);
            }
            // SAFETY: signal 0 only checks process existence without delivering a signal.
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            if !alive {
                exited = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if !exited {
            return transient_reply(format!(
                "StopDaemon: pid {pid} still alive after {timeout_ms}ms"
            ));
        }
        json!({
            "ok": true,
            "pid": pid,
            "closed_cells": closed,
            "stopped_incarnation": stopped_incarnation,
        })
    }

    async fn op_read_version(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        let version = req_u64(req, "version", 0);
        let offset = req_u64(req, "offset", 0);
        let len = u32::try_from(req_u64(req, "len", 0)).unwrap_or(0);
        if cell == 0 || version == 0 {
            return transient_reply("ReadVersion requires non-zero cell and version");
        }
        let mut client = match state.control_client().await {
            Ok(c) => c,
            Err(e) => return transient_reply(e),
        };
        let grpc_req = proto::ReadVersionRequest { tenant, cell, version, offset, len };
        match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, client.read_version(grpc_req)).await {
            Ok(Ok(resp)) => {
                let inner = resp.into_inner();
                json!({
                    "ok": true,
                    "capacity": inner.capacity,
                    "data_hex": encode_hex(&inner.data),
                })
            }
            Ok(Err(status)) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                classify_tonic_status("ReadVersion", &status)
            }
            // Timed out: answered as a transient failure, naming the call.
            Err(_) => {
                state.invalidate_control().await;
                transient_reply("ReadVersion timeout")
            }
        }
    }

    async fn op_model_init_block_image(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        let capacity = req_u64(req, "capacity", 64 * 1024);
        let uploaded = req_bool(req, "uploaded", true);
        if cell == 0 {
            return transient_reply("ModelInitBlockImage requires non-zero cell");
        }
        let Some(hex_str) = req_str(req, "data_hex") else {
            return transient_reply("ModelInitBlockImage requires data_hex");
        };
        let data = match decode_hex(hex_str) {
            Ok(d) => d,
            Err(e) => return transient_reply(format!("ModelInitBlockImage hex: {e:#}")),
        };
        let key = (tenant, cell);
        let io_lock = state.cell_io_lock(key).await;
        let _guard = io_lock.lock().await;
        // Close any existing cached handle so block attach starts cleanly and leaves no open writer.
        let _ = state.close_cell_now(key).await;

        let vms_sock = state.vms_sock.clone();
        let cid = CellId { tenant, id: cell };
        let opened = tokio::task::spawn_blocking(move || {
            DaemonConnection::connect(&vms_sock)?.open_cell(cid)
        })
        .await;
        let client = match opened {
            Ok(Ok(c)) => c,
            Ok(Err(err)) => return classify_cladefs_error("ModelInitBlockImage.open", &err),
            Err(e) => return transient_reply(format!("ModelInitBlockImage.open join: {e}")),
        };
        let res = async {
            tokio::time::timeout(DEFAULT_RPC_TIMEOUT, client.block_attach_async())
                .await
                .map_err(|_| Errno::ETIMEDOUT)??;
            let runs = [cladefs_wire::codec::BlockRun { offset: 0, len: data.len() as u64 }];
            let bufs = [VolatileSlice::from(data.as_slice())];
            tokio::time::timeout(
                DEFAULT_RPC_TIMEOUT,
                client.block_commit_async(&runs, &bufs, Some(capacity), true, uploaded, false),
            )
            .await
            .map_err(|_| Errno::ETIMEDOUT)??;
            Ok::<_, Errno>(())
        }
        .await;
        // Close the temporary block-image guest handle before returning so MakeVersion can proceed.
        let _ = tokio::task::spawn_blocking(move || drop(client)).await;
        match res {
            Ok(()) => json!({ "ok": true, "capacity": capacity }),
            Err(errno) => classify_errno("ModelInitBlockImage", errno),
        }
    }

    async fn op_model_open_version_reader(state: &AgentState, req: &Value) -> Value {
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        let version = req_u64(req, "version", 0);
        let kind = req_str(req, "kind").unwrap_or("disk").to_owned();
        if cell == 0 || version == 0 {
            return transient_reply("ModelOpenVersionReader requires non-zero cell and version");
        }
        let vms_sock = state.vms_sock.clone();
        let cid = CellId { tenant, id: cell };
        let opened = tokio::task::spawn_blocking(move || {
            let conn = DaemonConnection::connect(&vms_sock)?;
            if kind == "sqlite" {
                conn.open_sqlite_version(cid, version)
            } else {
                let target = cid.to_string();
                conn.open_disk_version(Path::new(&target), version)
            }
        })
        .await;
        match opened {
            Ok(Ok(client)) => {
                let reader_id = state.next_reader_id.fetch_add(1, Ordering::Relaxed);
                state.version_readers.lock().await.insert(reader_id, Arc::new(client));
                json!({ "ok": true, "reader_id": reader_id })
            }
            Ok(Err(err)) => classify_cladefs_error("ModelOpenVersionReader", &err),
            Err(e) => transient_reply(format!("ModelOpenVersionReader join: {e}")),
        }
    }

    async fn op_model_read_version_extents(state: &AgentState, req: &Value) -> Value {
        let reader_id = req_u64(req, "reader_id", 0);
        let Some(extents) = req.get("extents").and_then(Value::as_array) else {
            return transient_reply("ModelReadVersionExtents requires extents array");
        };
        let client = {
            let guard = state.version_readers.lock().await;
            guard.get(&reader_id).cloned()
        };
        let Some(client) = client else {
            return transient_reply(format!(
                "ModelReadVersionExtents unknown reader_id {reader_id}"
            ));
        };
        let mut results = Vec::with_capacity(extents.len());
        for entry in extents {
            let ext_cell = req_u64(entry, "cell", client.cell());
            let ext_seq = req_u64(entry, "seq", 0);
            let len = usize::try_from(req_u64(entry, "len", 4096)).unwrap_or(4096);
            let mut buf = vec![0u8; len];
            let read_res = {
                let mut slices = [VolatileSliceMut::from(buf.as_mut_slice())];
                tokio::time::timeout(
                    DEFAULT_RPC_TIMEOUT,
                    client.read_async(
                        ExtentId { cell: ext_cell, sequence: ext_seq },
                        0,
                        &mut slices,
                    ),
                )
                .await
            };
            match read_res {
                Ok(Ok(())) => results.push(json!({
                    "cell": ext_cell,
                    "seq": ext_seq,
                    "status": "ok",
                    "data_hex": encode_hex(&buf),
                })),
                Ok(Err(Errno::ENOENT)) => results.push(json!({
                    "cell": ext_cell,
                    "seq": ext_seq,
                    "status": "enoent",
                    "errno": "ENOENT",
                    "raw_errno": Errno::ENOENT.raw(),
                })),
                Ok(Err(errno)) => {
                    if is_fatal_errno(errno) {
                        return classify_errno("ModelReadVersionExtents.read", errno);
                    }
                    results.push(json!({
                        "cell": ext_cell,
                        "seq": ext_seq,
                        "status": "err",
                        "errno": errno.name().unwrap_or("UNKNOWN"),
                        "raw_errno": errno.raw(),
                    }));
                }
                // Timed out: report ETIMEDOUT to the independent driver oracle.
                Err(_) => results.push(json!({
                    "cell": ext_cell,
                    "seq": ext_seq,
                    "status": "err",
                    "errno": "ETIMEDOUT",
                    "raw_errno": Errno::ETIMEDOUT.raw(),
                })),
            }
        }
        json!({ "ok": true, "results": results })
    }

    async fn op_model_close_version_reader(state: &AgentState, req: &Value) -> Value {
        let reader_id = req_u64(req, "reader_id", 0);
        let removed = state.version_readers.lock().await.remove(&reader_id);
        let closed = removed.is_some();
        if let Some(client) = removed {
            // A panic in its drop was printed by the hook; closed either way.
            let _ = tokio::task::spawn_blocking(move || drop(client)).await;
        }
        json!({ "ok": true, "closed": closed })
    }

    fn parse_handover_plan(req: &Value) -> Result<proto::CellHandover, String> {
        let secret_hex = req_str(req, "secret_hex")
            .ok_or_else(|| "ModelHandover requires secret_hex".to_owned())?;
        let secret =
            decode_hex(secret_hex).map_err(|e| format!("ModelHandover secret_hex: {e:#}"))?;
        let tenant = req_u64(req, "tenant", 0);
        let cell = req_u64(req, "cell", 0);
        if cell == 0 {
            return Err("ModelHandover requires non-zero cell".to_owned());
        }
        let hc = proto::HandoverCell {
            cell,
            source_token: req_u64(req, "source_token", 0),
            target_token: req_u64(req, "target_token", 0),
            committed: req_u64(req, "committed", 0),
            writer_epoch: req_u64(req, "writer_epoch", 0),
            source_incarnation: req_u64(req, "source_incarnation", 0),
            target_incarnation: req_u64(req, "target_incarnation", 0),
        };
        Ok(proto::CellHandover { secret, tenant, cells: vec![hc] })
    }

    async fn op_model_handover(state: &AgentState, req: &Value) -> Value {
        let phase = req_str(req, "phase").unwrap_or("");
        let plan = match parse_handover_plan(req) {
            Ok(p) => p,
            Err(e) => return transient_reply(e),
        };
        let tenant = plan.tenant;
        let cell = plan.cells[0].cell;
        let mut client = match state.control_client().await {
            Ok(c) => c,
            Err(e) => return transient_reply(e),
        };
        let res: Result<Value, Status> = match phase {
            "allow" => tokio::time::timeout(
                DEFAULT_RPC_TIMEOUT,
                client.allow_cell_pre_copy(proto::AllowCellPreCopyRequest { plan: Some(plan) }),
            )
            .await
            .map_or_else(
                |_| Ok(transient_reply("ModelHandover(allow) timeout")),
                |r| r.map(|_| json!({ "ok": true, "phase": phase })),
            ),
            "cancel" => tokio::time::timeout(
                DEFAULT_RPC_TIMEOUT,
                client.cancel_cell_pre_copy(proto::CancelCellPreCopyRequest { plan: Some(plan) }),
            )
            .await
            .map_or_else(
                |_| Ok(transient_reply("ModelHandover(cancel) timeout")),
                |r| r.map(|_| json!({ "ok": true, "phase": phase })),
            ),
            "pre-copy" => {
                let peer = req_str(req, "peer").unwrap_or_default().to_owned();
                let max_rounds = u32::try_from(req_u64(req, "max_rounds", 2)).unwrap_or(2);
                let stop_below_bytes = req_u64(req, "stop_below_bytes", 0);
                tokio::time::timeout(
                    DEFAULT_RPC_TIMEOUT,
                    client.pre_copy_cell_handover(proto::PreCopyCellHandoverRequest {
                        plan: Some(plan),
                        peer,
                        max_rounds,
                        stop_below_bytes,
                    }),
                )
                .await
                .map_or_else(
                    |_| Ok(transient_reply("ModelHandover(pre-copy) timeout")),
                    |r| {
                        r.map(|resp| {
                            let inner = resp.into_inner();
                            json!({
                                "ok": true,
                                "phase": phase,
                                "rounds": inner.rounds,
                                "transferred_bytes": inner.transferred_bytes,
                            })
                        })
                    },
                )
            }
            "quiesce" => {
                let source_token = plan.cells[0].source_token;
                tokio::time::timeout(
                    DEFAULT_RPC_TIMEOUT,
                    client.quiesce_cell_handover(proto::QuiesceCellHandoverRequest {
                        tenant,
                        cell,
                        source_token,
                    }),
                )
                .await
                .map_or_else(
                    |_| Ok(transient_reply("ModelHandover(quiesce) timeout")),
                    |r| match r {
                        Ok(resp) => {
                            let inner = resp.into_inner();
                            Ok(json!({
                                "ok": true,
                                "phase": phase,
                                "committed": inner.committed,
                                "writer_epoch": inner.writer_epoch,
                            }))
                        }
                        Err(status) if control::errno(&status) == Some(Errno::ENOENT) => {
                            Ok(json!({
                                "ok": true,
                                "phase": phase,
                                "committed": 0,
                                "writer_epoch": 0,
                            }))
                        }
                        Err(status) => Err(status),
                    },
                )
            }
            "start" => {
                // Close any agent-held guest handle before StartCellHandover so start does not EBUSY.
                let _ = state.close_cell_now((tenant, cell)).await;
                tokio::time::timeout(
                    DEFAULT_RPC_TIMEOUT,
                    client
                        .start_cell_handover(proto::StartCellHandoverRequest { plan: Some(plan) }),
                )
                .await
                .map_or_else(
                    |_| Ok(transient_reply("ModelHandover(start) timeout")),
                    |r| {
                        r.map(|resp| {
                            let inner = resp.into_inner();
                            let digests_hex: Vec<String> =
                                inner.digests.iter().map(|d| encode_hex(d)).collect();
                            let offers: Vec<Value> = inner
                                .offers
                                .iter()
                                .map(|o| {
                                    json!({
                                        "copy": o.copy,
                                        "swaps": o.swaps,
                                        "whole_through": o.whole_through,
                                        "epoch": o.epoch,
                                    })
                                })
                                .collect();
                            json!({
                                "ok": true,
                                "phase": phase,
                                "digests_hex": digests_hex,
                                "offers": offers,
                            })
                        })
                    },
                )
            }
            "receive" => {
                let peer = req_str(req, "peer").unwrap_or_default().to_owned();
                let mut digests = Vec::new();
                if let Some(arr) = req.get("digests_hex").and_then(Value::as_array) {
                    for item in arr {
                        let Some(h) = item.as_str() else {
                            return transient_reply("ModelHandover(receive) non-string digest");
                        };
                        match decode_hex(h) {
                            Ok(bytes) => digests.push(bytes),
                            Err(e) => {
                                return transient_reply(format!(
                                    "ModelHandover(receive) digest: {e:#}"
                                ));
                            }
                        }
                    }
                }
                let mut offers = Vec::new();
                if let Some(arr) = req.get("offers").and_then(Value::as_array) {
                    for item in arr {
                        offers.push(proto::CellOffer {
                            copy: req_u64(item, "copy", 0),
                            swaps: req_u64(item, "swaps", 0),
                            whole_through: req_opt_u64(item, "whole_through"),
                            epoch: req_u64(item, "epoch", 0),
                        });
                    }
                }
                tokio::time::timeout(
                    DEFAULT_RPC_TIMEOUT,
                    client.receive_cell_handover(proto::ReceiveCellHandoverRequest {
                        plan: Some(plan),
                        peer,
                        digests,
                        offers,
                    }),
                )
                .await
                .map_or_else(
                    |_| Ok(transient_reply("ModelHandover(receive) timeout")),
                    |r| r.map(|_| json!({ "ok": true, "phase": phase })),
                )
            }
            "finish" => tokio::time::timeout(
                DEFAULT_RPC_TIMEOUT,
                client.finish_cell_handover(proto::FinishCellHandoverRequest { plan: Some(plan) }),
            )
            .await
            .map_or_else(
                |_| Ok(transient_reply("ModelHandover(finish) timeout")),
                |r| r.map(|_| json!({ "ok": true, "phase": phase })),
            ),
            "abort" => tokio::time::timeout(
                DEFAULT_RPC_TIMEOUT,
                client.abort_cell_handover(proto::AbortCellHandoverRequest { plan: Some(plan) }),
            )
            .await
            .map_or_else(
                |_| Ok(transient_reply("ModelHandover(abort) timeout")),
                |r| match r {
                    Ok(_) => Ok(json!({ "ok": true, "phase": phase, "moved": false })),
                    Err(status) if control::errno(&status) == Some(Errno::EEXIST) => {
                        Ok(json!({ "ok": true, "phase": phase, "moved": true }))
                    }
                    Err(status) => Err(status),
                },
            ),
            other => Ok(transient_reply(format!("ModelHandover unknown phase {other:?}"))),
        };
        match res {
            Ok(reply) => reply,
            Err(status) => {
                if is_transport_status(&status) {
                    state.invalidate_control().await;
                }
                classify_tonic_status(&format!("ModelHandover({phase})"), &status)
            }
        }
    }

    fn run_orchestrate(args: &[String]) -> Result<()> {
        let (opts, model_out) =
            falsim_harness::chaos_client::parse_orchestrate_cli_args(args, usage())?;
        falsim_harness::chaos_client::orchestrate_to_file(opts, &model_out)
    }
}
