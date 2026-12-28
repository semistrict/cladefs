// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Instrumentation, amplification calculations, and Markdown/JSON reporting for `storage-stress`.

use crate::storage_stress::config::{WorkloadKind, fmt_bytes};
use anyhow::Error;
use bucket_cell::layout::{self, Kind as ObjKind};
use bucket_cell::object_bucket::{Request, Stats as BucketStats, Upload};
use cladefs_fs::OpenCellDevice;
use extent_device::buffer::{BufferFuture, BufferRef, MutableBufferRef};
use extent_device::{Device, DeviceFuture, DurableCallback, ExtentId, WriteOptions};
use serde::Serialize;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Transparent `Device` wrapper counting every extent-layer read, write, free, and root commit
/// issued by `BlockDevice` onto `OpenCellDevice`.
pub struct CountingDevice {
    inner: OpenCellDevice,
    counters: DeviceCounters,
}

impl CountingDevice {
    pub fn new(inner: OpenCellDevice) -> (Self, DeviceCounters) {
        let counters = DeviceCounters::default();
        (Self { inner, counters: counters.clone() }, counters)
    }
}

#[derive(Clone, Default)]
pub struct DeviceCounters {
    write_bytes: Arc<AtomicU64>,
    write_ops: Arc<AtomicU64>,
    read_bytes: Arc<AtomicU64>,
    read_ops: Arc<AtomicU64>,
    freed_extents: Arc<AtomicU64>,
    root_commits: Arc<AtomicU64>,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct DeviceSnapshot {
    pub write_bytes: u64,
    pub write_ops: u64,
    pub read_bytes: u64,
    pub read_ops: u64,
    pub freed_extents: u64,
    pub root_commits: u64,
}

impl DeviceCounters {
    pub fn snapshot(&self) -> DeviceSnapshot {
        // Independent diagnostic counters read at workload phase boundaries.
        DeviceSnapshot {
            write_bytes: self.write_bytes.load(Ordering::Relaxed),
            write_ops: self.write_ops.load(Ordering::Relaxed),
            read_bytes: self.read_bytes.load(Ordering::Relaxed),
            read_ops: self.read_ops.load(Ordering::Relaxed),
            freed_extents: self.freed_extents.load(Ordering::Relaxed),
            root_commits: self.root_commits.load(Ordering::Relaxed),
        }
    }
}

impl DeviceSnapshot {
    pub fn saturating_sub(self, earlier: Self) -> Self {
        Self {
            write_bytes: self.write_bytes.saturating_sub(earlier.write_bytes),
            write_ops: self.write_ops.saturating_sub(earlier.write_ops),
            read_bytes: self.read_bytes.saturating_sub(earlier.read_bytes),
            read_ops: self.read_ops.saturating_sub(earlier.read_ops),
            freed_extents: self.freed_extents.saturating_sub(earlier.freed_extents),
            root_commits: self.root_commits.saturating_sub(earlier.root_commits),
        }
    }

    pub fn add_assign(&mut self, other: Self) {
        self.write_bytes += other.write_bytes;
        self.write_ops += other.write_ops;
        self.read_bytes += other.read_bytes;
        self.read_ops += other.read_ops;
        self.freed_extents += other.freed_extents;
        self.root_commits += other.root_commits;
    }
}

impl Device for CountingDevice {
    fn allocate_buffer(&self, size: usize) -> BufferFuture<'_> {
        self.inner.allocate_buffer(size)
    }

    fn block_size(&self) -> u32 {
        self.inner.block_size()
    }

    fn block_count(&self) -> u64 {
        self.inner.block_count()
    }

    fn read<'a>(
        &'a self,
        extent: ExtentId,
        offset: u64,
        buffer: MutableBufferRef<'a>,
    ) -> DeviceFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let len = buffer.len() as u64;
            let res = self.inner.read(extent, offset, buffer).await;
            if res.is_ok() {
                // Independent diagnostic read counters.
                self.counters.read_bytes.fetch_add(len, Ordering::Relaxed);
                self.counters.read_ops.fetch_add(1, Ordering::Relaxed);
            }
            res
        })
    }

    fn read_no_fill<'a>(
        &'a self,
        extent: ExtentId,
        offset: u64,
        buffer: MutableBufferRef<'a>,
    ) -> DeviceFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let len = buffer.len() as u64;
            let res = self.inner.read_no_fill(extent, offset, buffer).await;
            if res.is_ok() {
                // Independent diagnostic read counters.
                self.counters.read_bytes.fetch_add(len, Ordering::Relaxed);
                self.counters.read_ops.fetch_add(1, Ordering::Relaxed);
            }
            res
        })
    }

    fn write_with_opts<'a>(
        &'a self,
        extent: ExtentId,
        offset: u64,
        buffer: BufferRef<'a>,
        write_opts: WriteOptions<'a>,
    ) -> DeviceFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let len = buffer.len() as u64;
            // Independent diagnostic write counters.
            self.counters.write_bytes.fetch_add(len, Ordering::Relaxed);
            self.counters.write_ops.fetch_add(1, Ordering::Relaxed);
            if write_opts.root.is_some() {
                self.counters.root_commits.fetch_add(1, Ordering::Relaxed);
            }
            self.inner.write_with_opts(extent, offset, buffer, write_opts).await
        })
    }

    fn write_slices_with_opts<'a>(
        &'a self,
        extent: ExtentId,
        offset: u64,
        slices: &'a [&'a [u8]],
        write_opts: WriteOptions<'a>,
    ) -> DeviceFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let len: u64 = slices.iter().map(|s| s.len() as u64).sum();
            // Independent diagnostic write counters.
            self.counters.write_bytes.fetch_add(len, Ordering::Relaxed);
            self.counters.write_ops.fetch_add(1, Ordering::Relaxed);
            if write_opts.root.is_some() {
                self.counters.root_commits.fetch_add(1, Ordering::Relaxed);
            }
            self.inner.write_slices_with_opts(extent, offset, slices, write_opts).await
        })
    }

    fn write_slices_with_post_durable<'a>(
        &'a self,
        extent: ExtentId,
        offset: u64,
        slices: &'a [&'a [u8]],
        write_opts: WriteOptions<'a>,
        on_durable: Option<DurableCallback<'a>>,
    ) -> DeviceFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            let len: u64 = slices.iter().map(|s| s.len() as u64).sum();
            // Independent diagnostic write counters.
            self.counters.write_bytes.fetch_add(len, Ordering::Relaxed);
            self.counters.write_ops.fetch_add(1, Ordering::Relaxed);
            if write_opts.root.is_some() {
                self.counters.root_commits.fetch_add(1, Ordering::Relaxed);
            }
            self.inner
                .write_slices_with_post_durable(extent, offset, slices, write_opts, on_durable)
                .await
        })
    }

    fn cell(&self) -> u64 {
        self.inner.cell()
    }

    fn next_sequence(&self) -> DeviceFuture<'_, Result<u64, Error>> {
        self.inner.next_sequence()
    }

    fn sequence_floor(&self) -> DeviceFuture<'_, Result<u64, Error>> {
        self.inner.sequence_floor()
    }

    fn supports_exact_orphan_scan(&self) -> bool {
        self.inner.supports_exact_orphan_scan()
    }

    fn live_extents_since(
        &self,
        since: u64,
    ) -> DeviceFuture<'_, Result<Option<Vec<ExtentId>>, Error>> {
        self.inner.live_extents_since(since)
    }

    fn free(&self, extent: ExtentId) -> DeviceFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            // Independent diagnostic free counter.
            self.counters.freed_extents.fetch_add(1, Ordering::Relaxed);
            self.inner.free(extent).await
        })
    }

    fn root(&self) -> DeviceFuture<'_, Result<Vec<u8>, Error>> {
        self.inner.root()
    }

    fn commit_root<'a>(&'a self, root: &'a [u8]) -> DeviceFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            // Independent diagnostic root-commit counter.
            self.counters.root_commits.fetch_add(1, Ordering::Relaxed);
            self.inner.commit_root(root).await
        })
    }

    fn commit_root_with_capacity<'a>(
        &'a self,
        root: &'a [u8],
        capacity: u64,
    ) -> DeviceFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            // Independent diagnostic root-commit counter.
            self.counters.root_commits.fetch_add(1, Ordering::Relaxed);
            self.inner.commit_root_with_capacity(root, capacity).await
        })
    }

    fn close(&self) -> DeviceFuture<'_, Result<(), Error>> {
        self.inner.close()
    }

    fn flush(&self) -> DeviceFuture<'_, Result<(), Error>> {
        self.inner.flush()
    }

    fn atomic_commits(&self) -> bool {
        self.inner.atomic_commits()
    }

    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }
}

/// Exact S3/object-storage request and byte delta over a measurement window.
#[derive(Clone, Debug, Default, Serialize)]
pub struct S3Delta {
    pub get: u64,
    pub get_range: u64,
    pub head: u64,
    pub list: u64,
    pub list_delimited: u64,
    pub create: u64,
    pub update: u64,
    pub overwrite: u64,
    pub delete: u64,
    pub delete_batch: u64,
    pub total_ops: u64,
    pub total_puts: u64,
    pub total_gets: u64,
    pub total_lists: u64,
    pub total_deletes: u64,
    pub failures: u64,

    pub uploaded_segments_bytes: u64,
    pub uploaded_extents_bytes: u64,
    pub uploaded_checkpoints_bytes: u64,
    pub uploaded_other_bytes: u64,
    pub uploaded_total_bytes: u64,
    pub downloaded_bytes: u64,
    pub total_request_ms: f64,
}

impl S3Delta {
    pub fn between(before: &BucketStats, after: &BucketStats) -> Self {
        let req = |r: Request| after.requests(r).saturating_sub(before.requests(r));
        let up = |u: Upload| after.uploaded(u).saturating_sub(before.uploaded(u));
        let get = req(Request::Get);
        let get_range = req(Request::GetRange);
        let head = req(Request::Head);
        let list = req(Request::List);
        let list_delimited = req(Request::ListDelimited);
        let create = req(Request::Create);
        let update = req(Request::Update);
        let overwrite = req(Request::Overwrite);
        let delete = req(Request::Delete);
        let delete_batch = req(Request::DeleteBatch);
        let total_puts = create + update + overwrite;
        let total_gets = get + get_range + head;
        let total_lists = list + list_delimited;
        let total_deletes = delete + delete_batch;
        let total_ops = total_puts + total_gets + total_lists + total_deletes;
        let failures = Request::ALL
            .iter()
            .map(|&r| after.failures(r).saturating_sub(before.failures(r)))
            .sum();
        let total_request_ns: u64 = Request::ALL
            .iter()
            .map(|&r| after.request_ns(r).saturating_sub(before.request_ns(r)))
            .sum();
        let uploaded_segments_bytes = up(Upload::Segments);
        let uploaded_extents_bytes = up(Upload::Extents);
        let uploaded_checkpoints_bytes = up(Upload::Checkpoints);
        let uploaded_other_bytes = up(Upload::Other);
        let uploaded_total_bytes = uploaded_segments_bytes
            + uploaded_extents_bytes
            + uploaded_checkpoints_bytes
            + uploaded_other_bytes;
        let downloaded_bytes = after.downloaded.saturating_sub(before.downloaded);

        Self {
            get,
            get_range,
            head,
            list,
            list_delimited,
            create,
            update,
            overwrite,
            delete,
            delete_batch,
            total_ops,
            total_puts,
            total_gets,
            total_lists,
            total_deletes,
            failures,
            uploaded_segments_bytes,
            uploaded_extents_bytes,
            uploaded_checkpoints_bytes,
            uploaded_other_bytes,
            uploaded_total_bytes,
            downloaded_bytes,
            total_request_ms: total_request_ns as f64 / 1e6,
        }
    }
}

/// Live objects remaining in the bucket under the workload's cell prefix(es).
#[derive(Clone, Debug, Default, Serialize)]
pub struct BucketInventory {
    pub total_objects: u64,
    pub total_bytes: u64,
    pub segment_objects: u64,
    pub segment_bytes: u64,
    pub extent_objects: u64,
    pub extent_bytes: u64,
    pub checkpoint_objects: u64,
    pub checkpoint_bytes: u64,
    pub state_objects: u64,
    pub state_bytes: u64,
    pub other_objects: u64,
    pub other_bytes: u64,
}

impl BucketInventory {
    pub fn record(&mut self, key: &str, size: u64) {
        self.total_objects += 1;
        self.total_bytes += size;
        match layout::kind(key) {
            ObjKind::Segment { .. } => {
                self.segment_objects += 1;
                self.segment_bytes += size;
            }
            ObjKind::Extent { .. } => {
                self.extent_objects += 1;
                self.extent_bytes += size;
            }
            ObjKind::Checkpoint { .. } => {
                self.checkpoint_objects += 1;
                self.checkpoint_bytes += size;
            }
            ObjKind::State { .. } => {
                self.state_objects += 1;
                self.state_bytes += size;
            }
            _ => {
                self.other_objects += 1;
                self.other_bytes += size;
            }
        }
    }
}

/// Local disk writes, framing, relocation, and inline cleanup stats over a measurement window.
#[derive(Clone, Debug, Default, Serialize)]
pub struct LocalStats {
    pub raw_bytes: u64,
    pub copied_bytes: u64,
    pub framed_bytes: u64,
    pub own_bytes: u64,
    pub log_bytes: u64,
    pub relocated_bytes: u64,
    pub total_written_bytes: u64,
    pub write_calls: u64,
    pub relocations_committed: u64,
    pub framings_in_place: u64,
    pub framings_copy: u64,
    pub framing_bytes_in_place: u64,
    pub framing_bytes_copy: u64,
    pub lag_wait_ms: f64,
    pub cleanup_rounds: u64,
    pub cleanup_deleted_objects: u64,
    pub peak_disk_alloc_bytes: u64,
    pub peak_disk_logical_bytes: u64,
}

impl LocalStats {
    pub fn from_deltas(
        w_before: local_cell::Written,
        w_after: local_cell::Written,
        reloc_before: u64,
        reloc_after: u64,
        u_before: local_cell::UploadHostStats,
        u_after: local_cell::UploadHostStats,
        peak_disk_alloc_bytes: u64,
        peak_disk_logical_bytes: u64,
    ) -> Self {
        let raw_bytes = w_after.raw.saturating_sub(w_before.raw);
        let copied_bytes = w_after.copied.saturating_sub(w_before.copied);
        let framed_bytes = w_after.framed.saturating_sub(w_before.framed);
        let own_bytes = w_after.own.saturating_sub(w_before.own);
        let log_bytes = w_after.log.saturating_sub(w_before.log);
        let relocated_bytes = w_after.relocated.saturating_sub(w_before.relocated);
        let total_written_bytes =
            raw_bytes + copied_bytes + framed_bytes + own_bytes + log_bytes + relocated_bytes;
        Self {
            raw_bytes,
            copied_bytes,
            framed_bytes,
            own_bytes,
            log_bytes,
            relocated_bytes,
            total_written_bytes,
            write_calls: w_after.writes.saturating_sub(w_before.writes),
            relocations_committed: reloc_after.saturating_sub(reloc_before),
            framings_in_place: u_after.framings_in_place.saturating_sub(u_before.framings_in_place),
            framings_copy: u_after.framings_copy.saturating_sub(u_before.framings_copy),
            framing_bytes_in_place: u_after
                .framing_bytes_in_place
                .saturating_sub(u_before.framing_bytes_in_place),
            framing_bytes_copy: u_after
                .framing_bytes_copy
                .saturating_sub(u_before.framing_bytes_copy),
            lag_wait_ms: u_after.lag_wait_ns.saturating_sub(u_before.lag_wait_ns) as f64 / 1e6,
            cleanup_rounds: u_after.cleanup_rounds.saturating_sub(u_before.cleanup_rounds),
            cleanup_deleted_objects: u_after
                .cleanup_deleted_objects
                .saturating_sub(u_before.cleanup_deleted_objects),
            peak_disk_alloc_bytes,
            peak_disk_logical_bytes,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct BlockDeviceDelta {
    pub flushes: u64,
    pub journal_flushes: u64,
    pub sparse_chunks: u64,
    pub plan_sparse_ms: f64,
    pub plan_rest_ms: f64,
    pub write_commit_ms: f64,
    pub free_ms: f64,
}

impl BlockDeviceDelta {
    pub fn from_flush_stats(stats: block_device::FlushStats) -> Self {
        Self {
            flushes: stats.flushes,
            journal_flushes: stats.journal_flushes,
            sparse_chunks: stats.sparse_chunks,
            plan_sparse_ms: stats.plan_sparse_ns as f64 / 1e6,
            plan_rest_ms: stats.plan_rest_ns as f64 / 1e6,
            write_commit_ms: stats.write_commit_ns as f64 / 1e6,
            free_ms: stats.free_ns as f64 / 1e6,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct GcReport {
    pub deleted_objects: usize,
    pub deleted_bytes: u64,
    pub wall_ms: f64,
    pub s3: S3Delta,
    pub post_gc_inventory: BucketInventory,
    pub post_gc_space_amp: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct WorkloadReport {
    pub workload: WorkloadKind,
    pub cells: usize,
    pub io_size: usize,
    pub ops_per_flush: usize,
    pub bucket_prefix: String,
    pub bucket_retained: bool,

    pub wall_ms: f64,
    pub drain_ms: f64,
    pub write_ops: u64,
    pub read_ops: u64,
    pub discard_ops: u64,
    pub flushes: u64,

    pub logical_written_bytes: u64,
    pub logical_read_bytes: u64,
    pub logical_discarded_bytes: u64,
    pub live_logical_bytes: u64,

    pub write_mib_s: f64,
    pub read_mib_s: f64,
    pub flush_p50_us: f64,
    pub flush_p99_us: f64,
    pub flush_max_us: f64,

    // Key amplification ratios and measurement layer metadata.
    pub ops_layer: &'static str,
    pub block_to_extent_wa: f64,
    pub cell_file_wa: f64,
    pub s3_upload_wa: f64,
    pub s3_data_wa: f64,
    pub s3_read_amp: f64,
    pub s3_space_amp: f64,
    pub s3_ops_per_mib_written: f64,
    pub s3_ops_per_flush: f64,
    pub s3_puts_per_flush: f64,

    pub device: DeviceSnapshot,
    pub block_device: BlockDeviceDelta,
    pub local: LocalStats,
    pub s3: S3Delta,
    pub teardown_s3: S3Delta,
    pub bucket_inventory: BucketInventory,
    pub gc: Option<GcReport>,
    pub verified: Option<bool>,
}

pub fn latency_percentiles_us(latencies: &mut [Duration]) -> (f64, f64, f64) {
    if latencies.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    latencies.sort_unstable();
    let at = |q: f64| {
        let idx = ((latencies.len() - 1) as f64 * q) as usize;
        latencies[idx].as_secs_f64() * 1e6
    };
    (at(0.50), at(0.99), latencies[latencies.len() - 1].as_secs_f64() * 1e6)
}

pub fn ratio(num: u64, den: u64) -> f64 {
    if den == 0 { 0.0 } else { num as f64 / den as f64 }
}

/// Allocated disk bytes under `path` (`st_blocks * 512`), reflecting sparse hole-punching.
pub fn allocated_bytes(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt as _;
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        // Unreadable or removed temp file during concurrent polling: treat as 0 for monitoring.
        return 0;
    };
    if !meta.is_dir() {
        return meta.blocks() * 512;
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        // Directory may have been removed or raced during polling: treat as 0 for monitoring.
        return 0;
    };
    entries
        .filter_map(|e| match e {
            Ok(entry) => Some(entry),
            // Transient directory entry race during polling: skip for monitoring sample.
            Err(_) => None,
        })
        .map(|e| allocated_bytes(&e.path()))
        .sum()
}

/// Logical file lengths under `path`.
pub fn logical_bytes(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        // Unreadable or removed temp file during concurrent polling: treat as 0 for monitoring.
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        // Directory may have been removed or raced during polling: treat as 0 for monitoring.
        return 0;
    };
    entries
        .filter_map(|e| match e {
            Ok(entry) => Some(entry),
            // Transient directory entry race during polling: skip for monitoring sample.
            Err(_) => None,
        })
        .map(|e| logical_bytes(&e.path()))
        .sum()
}

pub fn print_summary_table(reports: &[WorkloadReport]) {
    println!(
        "| {:<14} | {:>5} | {:>9} | {:>7} | {:>7} | {:>7} | {:>7} | {:>7} | {:>7} | {:>7} | {:>8} | {:>8} |",
        "workload",
        "cells",
        "written",
        "Obj ops",
        "PUTs",
        "GETs",
        "DELs",
        "Ext WA",
        "Cell WA",
        "S3 WA",
        "Spc Amp",
        "Rd Amp",
    );
    println!(
        "|{:-<16}|{:-<7}|{:-<11}|{:-<9}|{:-<9}|{:-<9}|{:-<9}|{:-<9}|{:-<9}|{:-<9}|{:-<10}|{:-<10}|",
        "", "", "", "", "", "", "", "", "", "", "", ""
    );
    for r in reports {
        let written_str = if r.logical_written_bytes > 0 {
            fmt_bytes(r.logical_written_bytes)
        } else {
            format!("R {}", fmt_bytes(r.logical_read_bytes))
        };
        let ext_wa = if r.logical_written_bytes > 0 {
            format!("{:.2}x", r.block_to_extent_wa)
        } else {
            "-".into()
        };
        let cell_wa = if r.logical_written_bytes > 0 {
            format!("{:.2}x", r.cell_file_wa)
        } else {
            "-".into()
        };
        let s3_wa = if r.logical_written_bytes > 0 {
            format!("{:.2}x", r.s3_upload_wa)
        } else {
            "-".into()
        };
        let spc_amp =
            if r.live_logical_bytes > 0 { format!("{:.2}x", r.s3_space_amp) } else { "-".into() };
        let rd_amp =
            if r.logical_read_bytes > 0 { format!("{:.2}x", r.s3_read_amp) } else { "-".into() };
        println!(
            "| {:<14} | {:>5} | {:>9} | {:>7} | {:>7} | {:>7} | {:>7} | {:>7} | {:>7} | {:>7} | {:>8} | {:>8} |",
            r.workload.name(),
            r.cells,
            written_str,
            r.s3.total_ops,
            r.s3.total_puts,
            r.s3.total_gets,
            r.s3.total_deletes,
            ext_wa,
            cell_wa,
            s3_wa,
            spc_amp,
            rd_amp,
        );
    }
    println!(
        "\nNote: Obj ops are ObjectBucket-level requests (S3 multipart Create >= 16 MiB = 1 create; retries excluded)."
    );
    println!(
        "      Cell WA = LocalCell file writes / logical written (excludes Peer WAL and part-cache I/O)."
    );
}

pub fn print_detail(r: &WorkloadReport) {
    println!(
        "\n### {} (cells={}, io={}, ops/flush={})",
        r.workload.name(),
        r.cells,
        fmt_bytes(r.io_size as u64),
        r.ops_per_flush,
    );
    println!(
        "  workload: wall={:.1}ms drain={:.1}ms  writes={} ({}, {:.1} MiB/s)  reads={} ({}, {:.1} MiB/s)  discards={} ({})  flushes={} (p50={:.0}us p99={:.0}us max={:.0}us)",
        r.wall_ms,
        r.drain_ms,
        r.write_ops,
        fmt_bytes(r.logical_written_bytes),
        r.write_mib_s,
        r.read_ops,
        fmt_bytes(r.logical_read_bytes),
        r.read_mib_s,
        r.discard_ops,
        fmt_bytes(r.logical_discarded_bytes),
        r.flushes,
        r.flush_p50_us,
        r.flush_p99_us,
        r.flush_max_us,
    );
    println!(
        "  obj ops:  total={} [{}] (create={} update={} overwrite={} get={} get-range={} head={} list={} list-delim={} del={} del-batch={} fail={})  ops/MiB={:.2}  ops/flush={:.2}  puts/flush={:.2}",
        r.s3.total_ops,
        r.ops_layer,
        r.s3.create,
        r.s3.update,
        r.s3.overwrite,
        r.s3.get,
        r.s3.get_range,
        r.s3.head,
        r.s3.list,
        r.s3.list_delimited,
        r.s3.delete,
        r.s3.delete_batch,
        r.s3.failures,
        r.s3_ops_per_mib_written,
        r.s3_ops_per_flush,
        r.s3_puts_per_flush,
    );
    println!(
        "  s3 bytes: uploaded={} (seg={} ext={} ckpt={} other={})  downloaded={}  req_time={:.1}ms",
        fmt_bytes(r.s3.uploaded_total_bytes),
        fmt_bytes(r.s3.uploaded_segments_bytes),
        fmt_bytes(r.s3.uploaded_extents_bytes),
        fmt_bytes(r.s3.uploaded_checkpoints_bytes),
        fmt_bytes(r.s3.uploaded_other_bytes),
        fmt_bytes(r.s3.downloaded_bytes),
        r.s3.total_request_ms,
    );
    println!(
        "  amp:      block->extent={:.2}x  cell-file={:.2}x  s3-upload={:.2}x (data={:.2}x)  s3-read={:.2}x  s3-space={:.2}x (live={} bucket={})",
        r.block_to_extent_wa,
        r.cell_file_wa,
        r.s3_upload_wa,
        r.s3_data_wa,
        r.s3_read_amp,
        r.s3_space_amp,
        fmt_bytes(r.live_logical_bytes),
        fmt_bytes(r.bucket_inventory.total_bytes),
    );
    println!(
        "  blockdev: extent_writes={} ({})  extent_reads={} ({})  freed_extents={}  root_commits={}  journal_flushes={}/{}  sparse_chunks={}",
        r.device.write_ops,
        fmt_bytes(r.device.write_bytes),
        r.device.read_ops,
        fmt_bytes(r.device.read_bytes),
        r.device.freed_extents,
        r.device.root_commits,
        r.block_device.journal_flushes,
        r.block_device.flushes,
        r.block_device.sparse_chunks,
    );
    println!(
        "  local:    written={} (raw={} copied={} framed={} own={} log={} reloc={})  writes={}  framings(in_place={} copy={})  relocs={}  inline_cleanup(rounds={} del={})  peak_disk(alloc={} logical={})  lag_wait={:.1}ms",
        fmt_bytes(r.local.total_written_bytes),
        fmt_bytes(r.local.raw_bytes),
        fmt_bytes(r.local.copied_bytes),
        fmt_bytes(r.local.framed_bytes),
        fmt_bytes(r.local.own_bytes),
        fmt_bytes(r.local.log_bytes),
        fmt_bytes(r.local.relocated_bytes),
        r.local.write_calls,
        r.local.framings_in_place,
        r.local.framings_copy,
        r.local.relocations_committed,
        r.local.cleanup_rounds,
        r.local.cleanup_deleted_objects,
        fmt_bytes(r.local.peak_disk_alloc_bytes),
        fmt_bytes(r.local.peak_disk_logical_bytes),
        r.local.lag_wait_ms,
    );
    println!(
        "  bucket:   objects={} ({}) [seg={} ({}) ext={} ({}) ckpt={} ({}) state={} ({}) other={} ({})]",
        r.bucket_inventory.total_objects,
        fmt_bytes(r.bucket_inventory.total_bytes),
        r.bucket_inventory.segment_objects,
        fmt_bytes(r.bucket_inventory.segment_bytes),
        r.bucket_inventory.extent_objects,
        fmt_bytes(r.bucket_inventory.extent_bytes),
        r.bucket_inventory.checkpoint_objects,
        fmt_bytes(r.bucket_inventory.checkpoint_bytes),
        r.bucket_inventory.state_objects,
        fmt_bytes(r.bucket_inventory.state_bytes),
        r.bucket_inventory.other_objects,
        fmt_bytes(r.bucket_inventory.other_bytes),
    );
    if r.teardown_s3.total_ops > 0 {
        println!(
            "  teardown: obj_ops={} (put={} get={} del={})  uploaded={}",
            r.teardown_s3.total_ops,
            r.teardown_s3.total_puts,
            r.teardown_s3.total_gets,
            r.teardown_s3.total_deletes,
            fmt_bytes(r.teardown_s3.uploaded_total_bytes),
        );
    }
    if r.bucket_retained {
        println!(
            "  retained: {} (temporary local tenant KMS key is discarded on exit)",
            r.bucket_prefix
        );
    }
    if let Some(gc) = &r.gc {
        println!(
            "  gc:       wall={:.1}ms  deleted={} ({})  gc_s3_ops={} (get={} list={} list-delim={} put={} del={} del-batch={})  post_gc_bucket={} ({} objs, space_amp={:.2}x)",
            gc.wall_ms,
            gc.deleted_objects,
            fmt_bytes(gc.deleted_bytes),
            gc.s3.total_ops,
            gc.s3.total_gets,
            gc.s3.list,
            gc.s3.list_delimited,
            gc.s3.total_puts,
            gc.s3.delete,
            gc.s3.delete_batch,
            fmt_bytes(gc.post_gc_inventory.total_bytes),
            gc.post_gc_inventory.total_objects,
            gc.post_gc_space_amp,
        );
    }
    if let Some(verified) = r.verified {
        println!("  verify:   {}", if verified { "PASSED" } else { "FAILED" });
    }
}
