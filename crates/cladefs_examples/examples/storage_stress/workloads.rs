// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Deterministic storage workloads and optional end-to-end block verification oracle.

use crate::storage_stress::config::{BLOCK_SIZE, Config, DataKind, WorkloadKind};
use crate::storage_stress::env::{OpenedDiskCell, StressEnv};
use crate::storage_stress::metrics::{
    BlockDeviceDelta, DeviceSnapshot, LocalStats, S3Delta, WorkloadReport, latency_percentiles_us,
    ratio,
};
use anyhow::{Result, bail, ensure};
use block_device::BlockDevice;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Fast deterministic SplitMix64 PRNG so A/B stress runs replay identical access patterns.
struct Rng {
    state: u64,
}

impl Rng {
    fn new(seed: u64) -> Self {
        Self { state: if seed == 0 { 0x9e37_79b9_7f4a_7c15 } else { seed } }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: u64) -> u64 {
        if upper <= 1 { 0 } else { self.next_u64() % upper }
    }

    fn f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / ((1u64 << 53) as f64))
    }
}

fn fill_payload(buf: &mut [u8], kind: DataKind, seed: u64) {
    match kind {
        DataKind::Zero => buf.fill(0),
        DataKind::Incompressible => {
            let mut rng = Rng::new(seed);
            for chunk in buf.chunks_exact_mut(8) {
                chunk.copy_from_slice(&rng.next_u64().to_le_bytes());
            }
        }
        DataKind::Compressible => {
            // Structured ~2.5-3x compressible text/JSON-like records carrying unique per-block
            // 64-bit `(seed, block_idx)` salt so every write is distinct for verification while
            // compressing realistically under zstd.
            const TOKENS: &[&[u8]] = &[
                b"{\"kind\":\"record\",\"status\":\"committed\",\"tenant\":",
                b",\"path\":\"/var/lib/cladefs/segments/chunk\",\"flags\":\"sync\",",
                b"\"payload\":\"alpha-beta-gamma-delta-epsilon\",\"seq\":",
                b",\"region\":\"us-east-1\",\"tier\":\"hot\"}\n",
            ];
            let mut rng = Rng::new(seed);
            for (blk_idx, block) in buf.chunks_mut(BLOCK_SIZE as usize).enumerate() {
                let mut pos = 0usize;
                if block.len() >= 16 {
                    block[..8].copy_from_slice(&seed.to_le_bytes());
                    block[8..16].copy_from_slice(&(blk_idx as u64).to_le_bytes());
                    pos = 16;
                }
                while pos < block.len() {
                    let tok = TOKENS[(rng.next_u64() as usize) % TOKENS.len()];
                    let copy_len = tok.len().min(block.len() - pos);
                    block[pos..pos + copy_len].copy_from_slice(&tok[..copy_len]);
                    pos += copy_len;
                    if pos + 4 <= block.len() {
                        // Mix a short 4-byte seeded hex digit tag between phrases.
                        let v = rng.next_u64();
                        let hex = [
                            b"0123456789abcdef"[(v & 0xf) as usize],
                            b"0123456789abcdef"[((v >> 4) & 0xf) as usize],
                            b"0123456789abcdef"[((v >> 8) & 0xf) as usize],
                            b"0123456789abcdef"[((v >> 12) & 0xf) as usize],
                        ];
                        block[pos..pos + 4].copy_from_slice(&hex);
                        pos += 4;
                    }
                }
            }
        }
        DataKind::Mixed => {
            let half = buf.len() / 2;
            fill_payload(&mut buf[..half], DataKind::Compressible, seed);
            fill_payload(&mut buf[half..], DataKind::Incompressible, seed.wrapping_add(1));
        }
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Per-4KiB-block content hash oracle for optional `--verify` end-to-end bucket reopen checks.
#[derive(Default)]
struct Oracle {
    /// Block index -> FNV-1a 64-bit hash of the 4 KiB block (absent = all zeros).
    blocks: HashMap<u64, u64>,
}

impl Oracle {
    fn record_write(&mut self, offset: u64, data: &[u8]) {
        let zero_hash = fnv1a64(&[0u8; BLOCK_SIZE as usize]);
        let start_blk = offset / BLOCK_SIZE;
        for (i, chunk) in data.chunks_exact(BLOCK_SIZE as usize).enumerate() {
            let h = fnv1a64(chunk);
            let idx = start_blk + i as u64;
            if h == zero_hash {
                self.blocks.remove(&idx);
            } else {
                self.blocks.insert(idx, h);
            }
        }
    }

    fn record_discard(&mut self, offset: u64, len: u64) {
        let start_blk = offset / BLOCK_SIZE;
        let count = len / BLOCK_SIZE;
        for idx in start_blk..start_blk + count {
            self.blocks.remove(&idx);
        }
    }

    fn verify(&self, blocks: &BlockDevice, max_offset: u64) -> Result<()> {
        let zero_hash = fnv1a64(&[0u8; BLOCK_SIZE as usize]);
        let mut buf = vec![0u8; BLOCK_SIZE as usize];
        let total_blks = max_offset / BLOCK_SIZE;
        for idx in 0..total_blks {
            let read = blocks.read(idx * BLOCK_SIZE, &mut buf)?;
            ensure!(read == BLOCK_SIZE as usize, "short read at block {idx}: {read}");
            let got = fnv1a64(&buf);
            let expected = self.blocks.get(&idx).copied().unwrap_or(zero_hash);
            if got != expected {
                bail!(
                    "verification mismatch at block {idx} (offset {}): got hash {got:#018x}, \
                     expected {expected:#018x}",
                    idx * BLOCK_SIZE
                );
            }
        }
        Ok(())
    }
}

/// Tracks which 4 KiB blocks are logically live (written and not discarded) so `s3_space_amp`
/// always divides bucket bytes by real live logical data bytes even when `--verify` is off.
struct LiveTracker {
    bits: Vec<u64>,
    live_blocks: u64,
}

impl LiveTracker {
    fn new(max_bytes: u64) -> Self {
        let blocks = (max_bytes / BLOCK_SIZE) as usize;
        Self { bits: vec![0u64; blocks.div_ceil(64)], live_blocks: 0 }
    }

    fn set_range(&mut self, offset: u64, len: u64, live: bool) {
        let start = (offset / BLOCK_SIZE) as usize;
        let count = (len / BLOCK_SIZE) as usize;
        for idx in start..start + count {
            let word = idx / 64;
            let mask = 1u64 << (idx % 64);
            let was = (self.bits[word] & mask) != 0;
            if live && !was {
                self.bits[word] |= mask;
                self.live_blocks += 1;
            } else if !live && was {
                self.bits[word] &= !mask;
                self.live_blocks -= 1;
            }
        }
    }

    fn live_bytes(&self) -> u64 {
        self.live_blocks * BLOCK_SIZE
    }
}

#[derive(Default)]
struct WorkerResult {
    write_ops: u64,
    read_ops: u64,
    discard_ops: u64,
    flushes: u64,
    logical_written_bytes: u64,
    logical_read_bytes: u64,
    logical_discarded_bytes: u64,
    live_logical_bytes: u64,
    flush_latencies: Vec<Duration>,
    peak_disk_alloc_bytes: u64,
    peak_disk_logical_bytes: u64,
    oracle: Option<Oracle>,
}

/// Pre-fills `working_set` in up to 64 KiB sequential chunks (including any trailing 4 KiB-aligned
/// partial chunk), then waits for upload so the seed phase is excluded from stress metrics.
fn prefill_cell(
    env: &StressEnv,
    disk: &OpenedDiskCell,
    cfg: &Config,
    seed: u64,
    tracker: &mut LiveTracker,
    oracle: &mut Option<Oracle>,
) -> Result<()> {
    let max_chunk = (64 << 10).min(cfg.working_set as usize);
    let mut buf = vec![0u8; max_chunk];
    let mut off = 0u64;
    let mut chunk_idx = 0u64;
    while off < cfg.working_set {
        let len = max_chunk.min((cfg.working_set - off) as usize);
        let slice = &mut buf[..len];
        fill_payload(slice, cfg.data_kind, seed.wrapping_add(chunk_idx * 31 + 7));
        disk.blocks.write(off, slice)?;
        tracker.set_range(off, len as u64, true);
        if let Some(o) = oracle.as_mut() {
            o.record_write(off, slice);
        }
        off += len as u64;
        chunk_idx += 1;
        if chunk_idx.is_multiple_of(64) || off == cfg.working_set {
            disk.blocks.flush()?;
        }
    }
    env.wait_uploaded(&disk.open_cell)?;
    Ok(())
}

fn do_flush(
    env: &StressEnv,
    disk: &OpenedDiskCell,
    cfg: &Config,
    flush_lats: &mut Vec<Duration>,
) -> Result<()> {
    let f0 = Instant::now();
    disk.blocks.flush()?;
    if cfg.sync_bucket {
        env.wait_uploaded(&disk.open_cell)?;
    }
    flush_lats.push(f0.elapsed());
    let pace = cfg.pace();
    if !pace.is_zero() {
        std::thread::sleep(pace);
    }
    Ok(())
}

fn run_cell_worker(
    env: &StressEnv,
    disk: &OpenedDiskCell,
    cfg: &Config,
    workload: WorkloadKind,
    worker_idx: usize,
    mut tracker: LiveTracker,
    mut oracle: Option<Oracle>,
) -> Result<WorkerResult> {
    let io_size = cfg.effective_io_size(workload);
    let ops_per_flush = cfg.effective_ops_per_flush(workload);
    let slots = (cfg.working_set / io_size as u64).max(1);
    let mut rng =
        Rng::new(cfg.seed ^ ((worker_idx as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15)));
    let mut wbuf = vec![0u8; io_size];
    let mut rbuf = vec![0u8; io_size];

    let mut out = WorkerResult::default();
    let sample_disk = |out: &mut WorkerResult, dir: &Path| {
        let (alloc, logical) = StressEnv::cell_dirs_disk_usage(&[dir]);
        out.peak_disk_alloc_bytes = out.peak_disk_alloc_bytes.max(alloc);
        out.peak_disk_logical_bytes = out.peak_disk_logical_bytes.max(logical);
    };
    sample_disk(&mut out, &disk.cell_dir);

    let default_write_ops = (cfg.total_write / io_size as u64).max(1) as usize;
    let total_ops = match workload {
        WorkloadKind::SmallSync => {
            if let Some(limit) = cfg.ops_limit {
                limit
            } else if cfg.total_write_explicit {
                default_write_ops
            } else {
                default_write_ops.min(512)
            }
        }
        WorkloadKind::ColdRead => cfg
            .ops_limit
            .unwrap_or_else(|| ((cfg.working_set / io_size as u64) as usize).clamp(64, 4096)),
        _ => cfg.ops_limit.unwrap_or(default_write_ops),
    };

    let effective_kind = match workload {
        WorkloadKind::MultiCell => {
            // Mix realistic tenant patterns across concurrent cells.
            match worker_idx % 4 {
                0 => WorkloadKind::HotOverwrite,
                1 => WorkloadKind::RandWrite,
                2 => WorkloadKind::MixedRw,
                _ => WorkloadKind::ChurnDiscard,
            }
        }
        other => other,
    };

    let mut unflushed = 0usize;
    match effective_kind {
        WorkloadKind::SeqWrite => {
            for op in 0..total_ops {
                let slot = (op as u64) % slots;
                let off = slot * io_size as u64;
                fill_payload(&mut wbuf, cfg.data_kind, rng.next_u64());
                disk.blocks.write(off, &wbuf)?;
                tracker.set_range(off, io_size as u64, true);
                if let Some(o) = oracle.as_mut() {
                    o.record_write(off, &wbuf);
                }
                out.write_ops += 1;
                out.logical_written_bytes += io_size as u64;
                unflushed += 1;
                if unflushed >= ops_per_flush || op + 1 == total_ops {
                    do_flush(env, disk, cfg, &mut out.flush_latencies)?;
                    out.flushes += 1;
                    unflushed = 0;
                    sample_disk(&mut out, &disk.cell_dir);
                }
            }
        }
        WorkloadKind::RandWrite | WorkloadKind::SmallSync => {
            for op in 0..total_ops {
                let slot = rng.range(slots);
                let off = slot * io_size as u64;
                fill_payload(&mut wbuf, cfg.data_kind, rng.next_u64());
                disk.blocks.write(off, &wbuf)?;
                tracker.set_range(off, io_size as u64, true);
                if let Some(o) = oracle.as_mut() {
                    o.record_write(off, &wbuf);
                }
                out.write_ops += 1;
                out.logical_written_bytes += io_size as u64;
                unflushed += 1;
                if unflushed >= ops_per_flush || op + 1 == total_ops {
                    do_flush(env, disk, cfg, &mut out.flush_latencies)?;
                    out.flushes += 1;
                    unflushed = 0;
                    if out.flushes.is_multiple_of(8) || op + 1 == total_ops {
                        sample_disk(&mut out, &disk.cell_dir);
                    }
                }
            }
        }
        WorkloadKind::HotOverwrite => {
            let hot_slots = ((slots as f64 * cfg.hot_fraction).round() as u64).clamp(1, slots);
            for op in 0..total_ops {
                let slot = if rng.f64() < 0.90 || hot_slots == slots {
                    rng.range(hot_slots)
                } else {
                    hot_slots + rng.range(slots - hot_slots)
                };
                let off = slot * io_size as u64;
                fill_payload(&mut wbuf, cfg.data_kind, rng.next_u64());
                disk.blocks.write(off, &wbuf)?;
                tracker.set_range(off, io_size as u64, true);
                if let Some(o) = oracle.as_mut() {
                    o.record_write(off, &wbuf);
                }
                out.write_ops += 1;
                out.logical_written_bytes += io_size as u64;
                unflushed += 1;
                if unflushed >= ops_per_flush || op + 1 == total_ops {
                    do_flush(env, disk, cfg, &mut out.flush_latencies)?;
                    out.flushes += 1;
                    unflushed = 0;
                    if out.flushes.is_multiple_of(8) || op + 1 == total_ops {
                        sample_disk(&mut out, &disk.cell_dir);
                    }
                }
            }
        }
        WorkloadKind::MixedRw => {
            let hot_slots = ((slots as f64 * cfg.hot_fraction).round() as u64).clamp(1, slots);
            let run_read = |out: &mut WorkerResult, rng: &mut Rng, rbuf: &mut [u8]| -> Result<()> {
                let slot = rng.range(slots);
                let off = slot * io_size as u64;
                let n = disk.blocks.read(off, rbuf)?;
                ensure!(n == io_size, "short read in mixed-rw: {n}");
                out.read_ops += 1;
                out.logical_read_bytes += io_size as u64;
                Ok(())
            };
            let mut run_write = |out: &mut WorkerResult,
                                 rng: &mut Rng,
                                 wbuf: &mut [u8],
                                 unflushed: &mut usize|
             -> Result<()> {
                let slot = if rng.f64() < 0.80 || hot_slots == slots {
                    rng.range(hot_slots)
                } else {
                    hot_slots + rng.range(slots - hot_slots)
                };
                let off = slot * io_size as u64;
                fill_payload(wbuf, cfg.data_kind, rng.next_u64());
                disk.blocks.write(off, wbuf)?;
                tracker.set_range(off, io_size as u64, true);
                if let Some(o) = oracle.as_mut() {
                    o.record_write(off, wbuf);
                }
                out.write_ops += 1;
                out.logical_written_bytes += io_size as u64;
                *unflushed += 1;
                if *unflushed >= ops_per_flush {
                    do_flush(env, disk, cfg, &mut out.flush_latencies)?;
                    out.flushes += 1;
                    *unflushed = 0;
                    if out.flushes.is_multiple_of(8) {
                        sample_disk(out, &disk.cell_dir);
                    }
                }
                Ok(())
            };

            if let Some(explicit_ops) = cfg.ops_limit {
                for _ in 0..explicit_ops {
                    if rng.f64() < cfg.read_ratio {
                        run_read(&mut out, &mut rng, &mut rbuf)?;
                    } else {
                        run_write(&mut out, &mut rng, &mut wbuf, &mut unflushed)?;
                    }
                }
            } else if cfg.read_ratio >= 1.0 {
                // Pure-read case: run `total_ops` reads across the pre-filled working set.
                for _ in 0..total_ops {
                    run_read(&mut out, &mut rng, &mut rbuf)?;
                }
            } else {
                // Run until the requested write volume (`total_ops` writes) is reached while
                // sampling reads at the exact configured `--read-ratio`.
                while (out.write_ops as usize) < total_ops {
                    if rng.f64() < cfg.read_ratio {
                        run_read(&mut out, &mut rng, &mut rbuf)?;
                    } else {
                        run_write(&mut out, &mut rng, &mut wbuf, &mut unflushed)?;
                    }
                }
            }
            if unflushed > 0 {
                do_flush(env, disk, cfg, &mut out.flush_latencies)?;
                out.flushes += 1;
                sample_disk(&mut out, &disk.cell_dir);
            }
        }
        WorkloadKind::ChurnDiscard => {
            // Alternating cycles respecting `--ops-per-flush` verbatim: write `ops_per_flush`
            // slots, flush, discard every even-indexed slot written in the batch, and flush.
            let batch_ops = ops_per_flush;
            let mut written_ops = 0usize;
            let mut cursor = 0u64;
            while written_ops < total_ops {
                let this_batch = (total_ops - written_ops).min(batch_ops);
                let batch_start = cursor;
                for _ in 0..this_batch {
                    let slot = cursor % slots;
                    let off = slot * io_size as u64;
                    fill_payload(&mut wbuf, cfg.data_kind, rng.next_u64());
                    disk.blocks.write(off, &wbuf)?;
                    tracker.set_range(off, io_size as u64, true);
                    if let Some(o) = oracle.as_mut() {
                        o.record_write(off, &wbuf);
                    }
                    out.write_ops += 1;
                    out.logical_written_bytes += io_size as u64;
                    cursor += 1;
                    written_ops += 1;
                }
                do_flush(env, disk, cfg, &mut out.flush_latencies)?;
                out.flushes += 1;

                let mut discarded_any = false;
                for idx in batch_start..batch_start + this_batch as u64 {
                    if idx.is_multiple_of(2) {
                        let slot = idx % slots;
                        let off = slot * io_size as u64;
                        disk.blocks.discard(off, io_size as u64)?;
                        tracker.set_range(off, io_size as u64, false);
                        if let Some(o) = oracle.as_mut() {
                            o.record_discard(off, io_size as u64);
                        }
                        out.discard_ops += 1;
                        out.logical_discarded_bytes += io_size as u64;
                        discarded_any = true;
                    }
                }
                if discarded_any {
                    do_flush(env, disk, cfg, &mut out.flush_latencies)?;
                    out.flushes += 1;
                }
                sample_disk(&mut out, &disk.cell_dir);
            }
        }
        WorkloadKind::ColdRead => {
            // First half sequential reads across working set, second half uniform random reads.
            let seq_ops = total_ops / 2;
            let rand_ops = total_ops - seq_ops;
            for i in 0..seq_ops {
                let slot = (i as u64) % slots;
                let off = slot * io_size as u64;
                let n = disk.blocks.read(off, &mut rbuf)?;
                ensure!(n == io_size, "short seq cold read: {n}");
                out.read_ops += 1;
                out.logical_read_bytes += io_size as u64;
            }
            for _ in 0..rand_ops {
                let slot = rng.range(slots);
                let off = slot * io_size as u64;
                let n = disk.blocks.read(off, &mut rbuf)?;
                ensure!(n == io_size, "short rand cold read: {n}");
                out.read_ops += 1;
                out.logical_read_bytes += io_size as u64;
            }
            sample_disk(&mut out, &disk.cell_dir);
        }
        WorkloadKind::MultiCell => unreachable!("dispatched above"),
    }

    out.live_logical_bytes = tracker.live_bytes();
    out.oracle = oracle;
    Ok(out)
}

pub fn run_workload(
    cfg: &Config,
    workload: WorkloadKind,
    cell_base: u64,
) -> Result<WorkloadReport> {
    let run_tag = format!("stress-{}-{}", workload.name(), cell_base);
    let env = Arc::new(StressEnv::new(cfg, &run_tag)?);
    let result = run_workload_inner(&env, cfg, workload, cell_base);
    let cleanup = env.cleanup_bucket();
    match (result, cleanup) {
        (Ok(report), Ok(())) => Ok(report),
        (Ok(_), Err(clean_err)) => Err(clean_err.context(format!(
            "workload {} succeeded but failed to clean up bucket prefix {}",
            workload.name(),
            env.bucket_label()
        ))),
        (Err(run_err), Ok(())) => Err(run_err),
        (Err(run_err), Err(clean_err)) => Err(run_err.context(format!(
            "additionally failed to clean up bucket prefix {}: {clean_err:#}",
            env.bucket_label()
        ))),
    }
}

fn run_workload_inner(
    env: &Arc<StressEnv>,
    cfg: &Config,
    workload: WorkloadKind,
    cell_base: u64,
) -> Result<WorkloadReport> {
    let cells_n = cfg.effective_cells(workload);
    let io_size = cfg.effective_io_size(workload);
    let ops_per_flush = cfg.effective_ops_per_flush(workload);

    let needs_prefill = matches!(
        workload,
        WorkloadKind::RandWrite
            | WorkloadKind::HotOverwrite
            | WorkloadKind::SmallSync
            | WorkloadKind::MixedRw
            | WorkloadKind::ColdRead
            | WorkloadKind::MultiCell
    );

    let mut cells = Vec::with_capacity(cells_n);
    let mut trackers = Vec::with_capacity(cells_n);
    let mut oracles: Vec<Option<Oracle>> = Vec::with_capacity(cells_n);

    for i in 0..cells_n {
        let id = cell_base + i as u64;
        let disk = env.create_disk_cell(cfg, id, &format!("cell-{id}"))?;
        let mut tracker = LiveTracker::new(cfg.disk_size);
        let mut oracle = cfg.verify.then(Oracle::default);
        if needs_prefill {
            prefill_cell(
                env,
                &disk,
                cfg,
                cfg.seed ^ ((i as u64 + 1) * 1_000_003),
                &mut tracker,
                &mut oracle,
            )?;
        } else {
            env.wait_uploaded(&disk.open_cell)?;
        }
        // Close setup cells so all setup uploads, local acks, and any periodic/clean-close
        // prefill checkpoints settle 100% before the measured workload baseline.
        let cell_id = disk.cell_id;
        let cell_dir = disk.cell_dir.clone();
        StressEnv::close_disk_cell(&env.host, disk)?;
        cells.push((cell_id, cell_dir));
        trackers.push(tracker);
        oracles.push(oracle);
    }

    // Reopen cells cleanly for the measured workload phase.
    let mut cold_hosts: Vec<Arc<cladefs_core::Host>> = Vec::new();
    let mut active_cells = Vec::with_capacity(cells_n);
    for (i, (cell_id, cell_dir)) in cells.into_iter().enumerate() {
        if workload == WorkloadKind::ColdRead {
            let (cold_host, cold_disk) = env.reopen_cold_disk_cell(
                cfg,
                cell_id,
                &format!("cold-{}", cell_id.id),
                500_000 + cell_base + i as u64,
                2,
                cfg.part_cache_size > 0,
            )?;
            cold_hosts.push(cold_host);
            active_cells.push(cold_disk);
        } else {
            let warm_disk = env.reopen_warm_disk_cell(
                cfg,
                cell_id,
                cell_dir,
                200_000 + cell_base + i as u64,
                2,
            )?;
            active_cells.push(warm_disk);
        }
    }
    let cells = active_cells;

    let active_upload_metrics = |cold_hosts: &[Arc<cladefs_core::Host>]| {
        if workload == WorkloadKind::ColdRead {
            let refs: Vec<&cladefs_core::Host> = cold_hosts.iter().map(Arc::as_ref).collect();
            StressEnv::sum_upload_metrics(&refs)
        } else {
            StressEnv::sum_upload_metrics(&[env.host.as_ref()])
        }
    };

    // Snapshot all instrumentation counters AFTER prefill/setup drain (and cold reopen).
    let dev_before: Vec<DeviceSnapshot> = cells.iter().map(|c| c.counters.snapshot()).collect();
    let bd_before: Vec<block_device::FlushStats> =
        cells.iter().map(|c| c.blocks.flush_stats()).collect();
    let s3_before = env.bucket_stats();
    let written_before = local_cell::written();
    let reloc_before = local_cell::relocations_committed();
    let upload_before = active_upload_metrics(&cold_hosts);

    // Execute the stress phase across all cells concurrently.
    let wall_t0 = Instant::now();
    let worker_results: Vec<WorkerResult> =
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(cells_n);
            for ((i, disk), (tracker, oracle)) in
                cells.iter().enumerate().zip(trackers.into_iter().zip(oracles.into_iter()))
            {
                let env_ref = env;
                handles.push(scope.spawn(move || {
                    run_cell_worker(env_ref, disk, cfg, workload, i, tracker, oracle)
                }));
            }
            let mut out = Vec::with_capacity(cells_n);
            for h in handles {
                let res = h.join().expect("workload worker thread panicked")?;
                out.push(res);
            }
            Result::<Vec<WorkerResult>>::Ok(out)
        })?;
    let wall = wall_t0.elapsed();

    let mut dev_delta = DeviceSnapshot::default();
    let mut bd_total = block_device::FlushStats::default();
    for (i, disk) in cells.iter().enumerate() {
        dev_delta.add_assign(disk.counters.snapshot().saturating_sub(dev_before[i]));
        let d = disk.blocks.flush_stats().saturating_sub(bd_before[i]);
        bd_total.flushes += d.flushes;
        bd_total.journal_flushes += d.journal_flushes;
        bd_total.sparse_chunks += d.sparse_chunks;
        bd_total.plan_sparse_ns += d.plan_sparse_ns;
        bd_total.plan_rest_ns += d.plan_rest_ns;
        bd_total.write_commit_ns += d.write_commit_ns;
        bd_total.free_ns += d.free_ns;
        bd_total.apply_ns += d.apply_ns;
    }

    let cell_ids: Vec<_> = cells.iter().map(|c| c.cell_id).collect();
    let drain_t0 = Instant::now();
    // Explicitly wait for all workload commits to upload and propagate any terminal upload error
    // BEFORE closing (Uploader::close does not return upload errors).
    if workload != WorkloadKind::ColdRead {
        for disk in &cells {
            env.wait_uploaded(&disk.open_cell)?;
        }
    }
    let drain = drain_t0.elapsed();

    // Snapshot end counters AFTER upload barrier and BEFORE teardown close so clean-close
    // checkpoints and WAL detach are tracked separately in `teardown_s3` instead of skewing
    // workload totals.
    let s3_after = env.bucket_stats();
    let written_after = local_cell::written();
    let reloc_after = local_cell::relocations_committed();
    let upload_after = active_upload_metrics(&cold_hosts);

    if workload == WorkloadKind::ColdRead {
        for (cold_host, disk) in cold_hosts.into_iter().zip(cells.into_iter()) {
            StressEnv::close_disk_cell(&cold_host, disk)?;
        }
    } else {
        for disk in cells {
            StressEnv::close_disk_cell(&env.host, disk)?;
        }
    }
    let s3_after_teardown = env.bucket_stats();
    let teardown_s3 = S3Delta::between(&s3_after, &s3_after_teardown);

    let mut write_ops = 0u64;
    let mut read_ops = 0u64;
    let mut discard_ops = 0u64;
    let mut flushes = 0u64;
    let mut logical_written_bytes = 0u64;
    let mut logical_read_bytes = 0u64;
    let mut logical_discarded_bytes = 0u64;
    let mut live_logical_bytes = 0u64;
    let mut peak_disk_alloc_bytes = 0u64;
    let mut peak_disk_logical_bytes = 0u64;
    let mut flush_lats = Vec::new();
    let mut final_oracles = Vec::new();

    for w in worker_results {
        write_ops += w.write_ops;
        read_ops += w.read_ops;
        discard_ops += w.discard_ops;
        flushes += w.flushes;
        logical_written_bytes += w.logical_written_bytes;
        logical_read_bytes += w.logical_read_bytes;
        logical_discarded_bytes += w.logical_discarded_bytes;
        live_logical_bytes += w.live_logical_bytes;
        peak_disk_alloc_bytes += w.peak_disk_alloc_bytes;
        peak_disk_logical_bytes += w.peak_disk_logical_bytes;
        flush_lats.extend(w.flush_latencies);
        final_oracles.push(w.oracle);
    }

    let (flush_p50_us, flush_p99_us, flush_max_us) = latency_percentiles_us(&mut flush_lats);
    let s3 = S3Delta::between(&s3_before, &s3_after);
    let local = LocalStats::from_deltas(
        written_before,
        written_after,
        reloc_before,
        reloc_after,
        upload_before,
        upload_after,
        peak_disk_alloc_bytes,
        peak_disk_logical_bytes,
    );
    let bucket_inventory = env.inspect_bucket(&cell_ids)?;

    let gc = if cfg.run_gc { Some(env.run_gc(&cell_ids, live_logical_bytes)?) } else { None };

    let verified = if cfg.verify {
        for (i, (&cell_id, oracle_opt)) in cell_ids.iter().zip(final_oracles.iter()).enumerate() {
            if let Some(oracle) = oracle_opt {
                let (v_host, v_disk) = env.reopen_cold_disk_cell(
                    cfg,
                    cell_id,
                    &format!("verify-{}", cell_id.id),
                    700_000 + cell_base + i as u64,
                    3,
                    false,
                )?;
                oracle.verify(&v_disk.blocks, cfg.working_set)?;
                StressEnv::close_disk_cell(&v_host, v_disk)?;
            }
        }
        Some(true)
    } else {
        None
    };

    let secs = wall.as_secs_f64().max(1e-9);
    let mib_written = logical_written_bytes as f64 / (1024.0 * 1024.0);
    let write_mib_s = mib_written / secs;
    let read_mib_s = (logical_read_bytes as f64 / (1024.0 * 1024.0)) / secs;

    Ok(WorkloadReport {
        workload,
        cells: cells_n,
        io_size,
        ops_per_flush,
        bucket_prefix: env.bucket_label().to_owned(),
        bucket_retained: env.bucket_retained(),
        wall_ms: wall.as_secs_f64() * 1e3,
        drain_ms: drain.as_secs_f64() * 1e3,
        write_ops,
        read_ops,
        discard_ops,
        flushes,
        logical_written_bytes,
        logical_read_bytes,
        logical_discarded_bytes,
        live_logical_bytes,
        write_mib_s,
        read_mib_s,
        flush_p50_us,
        flush_p99_us,
        flush_max_us,
        ops_layer: "object_bucket",
        block_to_extent_wa: ratio(dev_delta.write_bytes, logical_written_bytes),
        cell_file_wa: ratio(local.total_written_bytes, logical_written_bytes),
        s3_upload_wa: ratio(s3.uploaded_total_bytes, logical_written_bytes),
        s3_data_wa: ratio(
            s3.uploaded_segments_bytes + s3.uploaded_extents_bytes,
            logical_written_bytes,
        ),
        s3_read_amp: ratio(s3.downloaded_bytes, logical_read_bytes),
        s3_space_amp: ratio(bucket_inventory.total_bytes, live_logical_bytes),
        s3_ops_per_mib_written: if mib_written > 0.0 {
            s3.total_ops as f64 / mib_written
        } else {
            0.0
        },
        s3_ops_per_flush: if flushes > 0 { s3.total_ops as f64 / flushes as f64 } else { 0.0 },
        s3_puts_per_flush: if flushes > 0 { s3.total_puts as f64 / flushes as f64 } else { 0.0 },
        device: dev_delta,
        block_device: BlockDeviceDelta::from_flush_stats(bd_total),
        local,
        s3,
        teardown_s3,
        bucket_inventory,
        gc,
        verified,
    })
}
