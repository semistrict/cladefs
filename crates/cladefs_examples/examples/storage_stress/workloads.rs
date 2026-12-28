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
            // ~2-3x compressible structured pattern (resembles ext4/source/JSON data), differing
            // per seed and per block so deduplication does not collapse distinct writes.
            let s = seed as u8;
            for (i, b) in buf.iter_mut().enumerate() {
                let blk = (i / BLOCK_SIZE as usize) as u8;
                *b = b'a' + (((i % 16) as u8 ^ s ^ blk) & 0x0f);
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

    fn live_bytes(&self) -> u64 {
        self.blocks.len() as u64 * BLOCK_SIZE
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

/// Pre-fills `working_set` in 64 KiB sequential chunks, then drains to the bucket so the seed
/// phase is cleanly excluded from steady-state stress metrics.
fn prefill_cell(
    env: &StressEnv,
    disk: &OpenedDiskCell,
    cfg: &Config,
    seed: u64,
    tracker: &mut LiveTracker,
    oracle: &mut Option<Oracle>,
) -> Result<()> {
    let chunk_size = (64 << 10).min(cfg.working_set as usize);
    let mut buf = vec![0u8; chunk_size];
    let chunks = cfg.working_set / chunk_size as u64;
    for i in 0..chunks {
        let off = i * chunk_size as u64;
        fill_payload(&mut buf, cfg.data_kind, seed.wrapping_add(i * 31 + 7));
        disk.blocks.write(off, &buf)?;
        tracker.set_range(off, chunk_size as u64, true);
        if let Some(o) = oracle.as_mut() {
            o.record_write(off, &buf);
        }
        if (i + 1) % 64 == 0 || i + 1 == chunks {
            disk.blocks.flush()?;
        }
    }
    env.drain_cell(&disk.open_cell)?;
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
        env.drain_cell(&disk.open_cell)?;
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
        WorkloadKind::SmallSync => cfg.ops_limit.unwrap_or_else(|| default_write_ops.min(512)),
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
            // Drive enough total ops so writes still hit `total_ops` (unless `--ops` was explicit).
            let mixed_ops = if cfg.ops_limit.is_some() {
                total_ops
            } else {
                let write_frac = (1.0 - cfg.read_ratio).max(0.10);
                ((total_ops as f64) / write_frac).ceil() as usize
            };
            for op in 0..mixed_ops {
                if rng.f64() < cfg.read_ratio {
                    let slot = rng.range(slots);
                    let off = slot * io_size as u64;
                    let n = disk.blocks.read(off, &mut rbuf)?;
                    ensure!(n == io_size, "short read in mixed-rw: {n}");
                    out.read_ops += 1;
                    out.logical_read_bytes += io_size as u64;
                } else {
                    let slot = if rng.f64() < 0.80 || hot_slots == slots {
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
                    if unflushed >= ops_per_flush {
                        do_flush(env, disk, cfg, &mut out.flush_latencies)?;
                        out.flushes += 1;
                        unflushed = 0;
                        if out.flushes.is_multiple_of(8) {
                            sample_disk(&mut out, &disk.cell_dir);
                        }
                    }
                }
                if op + 1 == mixed_ops && unflushed > 0 {
                    do_flush(env, disk, cfg, &mut out.flush_latencies)?;
                    out.flushes += 1;
                    unflushed = 0;
                    sample_disk(&mut out, &disk.cell_dir);
                }
            }
        }
        WorkloadKind::ChurnDiscard => {
            // Alternating cycles: write a batch across working_set, flush, discard half, flush.
            let batch_ops = ops_per_flush.max(8);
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

                // Discard every other slot written in this batch to stress sparse extents + frees.
                for i in (0..this_batch).step_by(2) {
                    let slot = (batch_start + i as u64) % slots;
                    let off = slot * io_size as u64;
                    disk.blocks.discard(off, io_size as u64)?;
                    tracker.set_range(off, io_size as u64, false);
                    if let Some(o) = oracle.as_mut() {
                        o.record_discard(off, io_size as u64);
                    }
                    out.discard_ops += 1;
                    out.logical_discarded_bytes += io_size as u64;
                }
                do_flush(env, disk, cfg, &mut out.flush_latencies)?;
                out.flushes += 1;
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

    out.live_logical_bytes =
        oracle.as_ref().map_or_else(|| tracker.live_bytes(), Oracle::live_bytes);
    out.oracle = oracle;
    Ok(out)
}

pub fn run_workload(
    cfg: &Config,
    workload: WorkloadKind,
    cell_base: u64,
) -> Result<WorkloadReport> {
    let cells_n = cfg.effective_cells(workload);
    let io_size = cfg.effective_io_size(workload);
    let ops_per_flush = cfg.effective_ops_per_flush(workload);
    let run_tag = format!("stress-{}-{}", workload.name(), cell_base);
    let env = Arc::new(StressEnv::new(cfg, &run_tag)?);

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
                &env,
                &disk,
                cfg,
                cfg.seed ^ ((i as u64 + 1) * 1_000_003),
                &mut tracker,
                &mut oracle,
            )?;
        }
        cells.push(disk);
        trackers.push(tracker);
        oracles.push(oracle);
    }

    // For `cold-read`, close all pre-filled cells and reopen them strictly from the bucket on
    // fresh hosts before taking the "before" metric snapshots.
    let mut cold_hosts: Vec<Arc<cladefs_core::Host>> = Vec::new();
    if workload == WorkloadKind::ColdRead {
        let mut reopened = Vec::with_capacity(cells_n);
        for (i, disk) in cells.into_iter().enumerate() {
            let cell_id = disk.cell_id;
            StressEnv::close_disk_cell(&env.host, disk)?;
            let (cold_host, cold_disk) = env.reopen_cold_disk_cell(
                cfg,
                cell_id,
                &format!("cold-{}", cell_id.id),
                500_000 + cell_base + i as u64,
                cfg.part_cache_size > 0,
            )?;
            cold_hosts.push(cold_host);
            reopened.push(cold_disk);
        }
        cells = reopened;
    }

    // Snapshot all instrumentation counters AFTER prefill (and cold reopen, if applicable).
    let dev_before: Vec<DeviceSnapshot> = cells.iter().map(|c| c.counters.snapshot()).collect();
    let bd_before: Vec<block_device::FlushStats> =
        cells.iter().map(|c| c.blocks.flush_stats()).collect();
    let s3_before = env.bucket_stats();
    let written_before = local_cell::written();
    let reloc_before = local_cell::relocations_committed();
    let upload_before = env.upload_metrics();

    // Execute the stress phase across all cells concurrently.
    let wall_t0 = Instant::now();
    let worker_results: Vec<WorkerResult> =
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(cells_n);
            for ((i, disk), (tracker, oracle)) in
                cells.iter().enumerate().zip(trackers.into_iter().zip(oracles.into_iter()))
            {
                let env_ref = &env;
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

    // Drain remaining uploads to object storage and close every cell so all coalesced segments,
    // checkpoints, relocations, and inline cleanups finish cleanly before snapshotting S3 stats.
    let drain_t0 = Instant::now();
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
    if workload == WorkloadKind::ColdRead {
        for (cold_host, disk) in cold_hosts.into_iter().zip(cells.into_iter()) {
            StressEnv::close_disk_cell(&cold_host, disk)?;
        }
    } else {
        for disk in cells {
            StressEnv::close_disk_cell(&env.host, disk)?;
        }
    }
    let drain = drain_t0.elapsed();

    // Snapshot end counters BEFORE inspecting bucket inventory or running GC/verification.
    let s3_after = env.bucket_stats();
    let written_after = local_cell::written();
    let reloc_after = local_cell::relocations_committed();
    let upload_after = env.upload_metrics();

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
        block_to_extent_wa: ratio(dev_delta.write_bytes, logical_written_bytes),
        local_disk_wa: ratio(local.total_written_bytes, logical_written_bytes),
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
        bucket_inventory,
        gc,
        verified,
    })
}
