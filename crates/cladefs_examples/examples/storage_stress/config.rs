// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! CLI configuration and argument parsing for `storage-stress`.

use anyhow::{Context as _, Result, bail, ensure};
use serde::Serialize;
use std::path::PathBuf;
use std::time::Duration;

pub const BLOCK_SIZE: u64 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkloadKind {
    SeqWrite,
    RandWrite,
    HotOverwrite,
    SmallSync,
    MixedRw,
    ChurnDiscard,
    ColdRead,
    MultiCell,
}

impl WorkloadKind {
    pub const ALL: [Self; 8] = [
        Self::SeqWrite,
        Self::RandWrite,
        Self::HotOverwrite,
        Self::SmallSync,
        Self::MixedRw,
        Self::ChurnDiscard,
        Self::ColdRead,
        Self::MultiCell,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::SeqWrite => "seq-write",
            Self::RandWrite => "rand-write",
            Self::HotOverwrite => "hot-overwrite",
            Self::SmallSync => "small-sync",
            Self::MixedRw => "mixed-rw",
            Self::ChurnDiscard => "churn-discard",
            Self::ColdRead => "cold-read",
            Self::MultiCell => "multi-cell",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "seq-write" => Ok(Self::SeqWrite),
            "rand-write" => Ok(Self::RandWrite),
            "hot-overwrite" => Ok(Self::HotOverwrite),
            "small-sync" => Ok(Self::SmallSync),
            "mixed-rw" => Ok(Self::MixedRw),
            "churn-discard" => Ok(Self::ChurnDiscard),
            "cold-read" => Ok(Self::ColdRead),
            "multi-cell" => Ok(Self::MultiCell),
            other => bail!(
                "unknown workload {other:?} (expected one of: seq-write, rand-write, \
                 hot-overwrite, small-sync, mixed-rw, churn-discard, cold-read, multi-cell, all)"
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DataKind {
    Incompressible,
    Compressible,
    Zero,
    Mixed,
}

impl DataKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Incompressible => "incompressible",
            Self::Compressible => "compressible",
            Self::Zero => "zero",
            Self::Mixed => "mixed",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "incompressible" | "random" => Ok(Self::Incompressible),
            "compressible" | "text" => Ok(Self::Compressible),
            "zero" | "zeros" => Ok(Self::Zero),
            "mixed" => Ok(Self::Mixed),
            other => bail!(
                "unknown data pattern {other:?} (expected: incompressible, compressible, zero, mixed)"
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum FsyncMode {
    Ordered,
    Wal,
}

impl FsyncMode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Ordered => "ordered",
            Self::Wal => "wal",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "ordered" => Ok(Self::Ordered),
            "wal" => Ok(Self::Wal),
            other => bail!("unknown fsync mode {other:?} (expected: ordered, wal)"),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Config {
    pub workloads: Vec<WorkloadKind>,
    pub disk_size: u64,
    pub working_set: u64,
    pub total_write: u64,
    pub total_write_explicit: bool,
    pub io_size: usize,
    pub io_size_explicit: bool,
    pub ops_per_flush: usize,
    pub ops_per_flush_explicit: bool,
    pub ops_limit: Option<usize>,
    pub cells: usize,
    pub cells_explicit: bool,
    pub read_ratio: f64,
    pub hot_fraction: f64,
    pub data_kind: DataKind,
    pub seed: u64,

    // Storage layer knobs (defaults match production F_DISK in cladefsd/src/disk_image.rs).
    pub fsync: FsyncMode,
    pub sync_bucket: bool,
    pub segment_size: u64,
    pub large_extent: u64,
    pub max_extent_blocks: u32,
    pub sparse_denom: u64,
    pub upload_interval_ms: u64,
    pub ack_coalesce_ms: u64,
    pub checkpoint_every: u64,
    pub relocate: bool,
    pub inline_cleanup: bool,
    pub upload_closed: bool,
    pub part_cache_size: u64,

    // Bucket & pacing knobs.
    pub bucket_url: Option<String>,
    pub keep_bucket: bool,
    pub s3_rtt_ms: u64,
    pub pace_ms: u64,
    pub dir: Option<PathBuf>,

    // Post-run checks & output.
    pub run_gc: bool,
    pub verify: bool,
    pub json_out: Option<String>,
    pub quiet: bool,
}

pub enum ParseOutcome {
    Help,
    Run(Config),
}

impl Default for Config {
    fn default() -> Self {
        Self {
            workloads: WorkloadKind::ALL.to_vec(),
            disk_size: 256 << 20,
            working_set: 16 << 20,
            total_write: 32 << 20,
            total_write_explicit: false,
            io_size: 4096,
            io_size_explicit: false,
            ops_per_flush: 32,
            ops_per_flush_explicit: false,
            ops_limit: None,
            cells: 1,
            cells_explicit: false,
            read_ratio: 0.70,
            hot_fraction: 0.10,
            data_kind: DataKind::Incompressible,
            seed: 0x51a7_cafe_1234_5678,
            fsync: FsyncMode::Ordered,
            sync_bucket: false,
            segment_size: local_cell::Options::default().segment_size,
            large_extent: local_cell::Options::default().large_extent,
            max_extent_blocks: 512,
            sparse_denom: 8,
            upload_interval_ms: 1000,
            ack_coalesce_ms: local_cell::upload::ACK_COALESCE.as_millis() as u64,
            checkpoint_every: local_cell::upload::CHECKPOINT_EVERY,
            relocate: true,
            inline_cleanup: true,
            upload_closed: true,
            part_cache_size: 0,
            bucket_url: None,
            keep_bucket: false,
            s3_rtt_ms: 0,
            pace_ms: 0,
            dir: None,
            run_gc: false,
            verify: false,
            json_out: None,
            quiet: false,
        }
    }
}

impl Config {
    pub fn usage() -> &'static str {
        "\
Usage: storage-stress [OPTIONS] [WORKLOAD...]

Stress-test cladefs's storage stack (BlockDevice -> OpenCell -> LocalCell -> Uploader -> Bucket)
and report ObjectBucket request counts, write/read/space amplification, framing, relocation, and GC.

Note on operation counts: reported bucket ops are measured at the ObjectBucket layer (an S3
multipart Create >= 16 MiB counts as 1 create, and hidden backend retries are excluded). Cell WA
measures logical bytes submitted to LocalCell files (excluding Peer WAL and part-cache writes).

Workloads (default: all):
  seq-write       Sequential streaming writes with periodic flushes
  rand-write      Uniform random overwrites across a pre-filled working set
  hot-overwrite   Skewed overwrites (90% of writes hit --hot-fraction of working set)
  small-sync      Frequent tiny synchronous flushes (default: 1 write/flush, capped at 512 ops unless
                  --ops or --total-write is set)
  mixed-rw        Mixed reads and writes (--read-ratio reads; runs until --total-write is written,
                  or --ops total ops, or --total-write/--io-size pure reads when --read-ratio=1.0)
  churn-discard   Repeated write -> flush -> discard (TRIM) -> overwrite cycles
  cold-read       Reopen cell read-only from bucket in empty local dir and run seq + random reads
  multi-cell      Concurrent mixed overwrite/sync stress across multiple cells (default 4)
  all             Run all workloads above

Workload scale & pattern:
  --workload LIST         Comma-separated workloads (alternative to positional args)
  --disk-size SIZE        Logical disk capacity per cell (default: 256M)
  --working-set SIZE      Active pre-filled region per cell (default: 16M)
  --total-write SIZE      Total logical bytes written per cell in stress phase (default: 32M)
  --io-size SIZE          Block I/O size, multiple of 4K (default: 4K; seq-write uses 64K,
                          churn-discard uses 32K if unset)
  --ops-per-flush N       Writes per BlockDevice::flush (default: 32; small-sync uses 1 if unset)
  --ops N                 Explicit operation count override for the stress phase
  --cells N               Concurrent cells per workload (default: 1; multi-cell defaults to 4)
  --read-ratio F          Read fraction for mixed-rw, 0.0..=1.0 (default: 0.70)
  --hot-fraction F        Hot working-set fraction for hot-overwrite, 0.01..1.0 (default: 0.10)
  --data KIND             incompressible|compressible|zero|mixed (default: incompressible)
  --seed N                Deterministic PRNG seed (default: 0x51a7cafe12345678)

Storage-layer tuning:
  --fsync MODE            ordered|wal (default: ordered; wal uses in-process Peer WAL)
  --sync-bucket           Wait for bucket upload acknowledgement on every flush
  --segment-size SIZE     LocalCell segment_size threshold (default: 32M)
  --large-extent SIZE     LocalCell large_extent threshold (default: 4M)
  --max-extent-blocks N   BlockDevice max_extent_blocks (default: 512 = 2M)
  --sparse-denom N        BlockDevice sparse compaction denominator 2..=u32::MAX (default: 8)
  --upload-interval-ms MS Uploader interval in ms (default: 1000)
  --ack-coalesce-ms MS    Uploader ack_coalesce in ms (default: 1500)
  --checkpoint-every N    Segments between checkpoints (default: 64)
  --no-relocate           Disable writer sparse-segment relocation rounds
  --no-inline-cleanup     Disable writer inline dead-object deletion
  --no-upload-closed      Disable immediate upload of closed segments before interval
  --part-cache-size SIZE  Enable host disk part cache of SIZE bytes (default: 0 = disabled)

Bucket & environment:
  --bucket-url URL        Use real object store URL (s3://, file://, gs://); default: InMemory.
                          Creates a unique per-run prefix and cleans it up on exit unless --keep-bucket
  --keep-bucket           Keep objects created under --bucket-url after the run finishes
                          (prints retained prefix; note the temporary local KMS key is discarded)
  --s3-rtt-ms MS          Simulated per-call S3 PUT/GET RTT on InMemory store (default: 0)
  --pace-ms MS            Sleep MS between flushes to span upload intervals (default: 0)
  --dir PATH              Local directory for cell files (overrides CLADEFS_BENCH_DIR/tempdir)

Checks & output:
  --gc                    Run Collector GC sweep after each workload and report GC ops/reclaim
  --verify                Reopen cell strictly from bucket and verify every block against oracle
  --json PATH             Write JSON report to PATH (or '-' for stdout)
  --quiet                 Suppress Markdown tables (useful with --json -)
  -h, --help              Show this help
"
    }

    pub fn from_args(args: impl IntoIterator<Item = String>) -> Result<ParseOutcome> {
        let mut cfg = Self::default();
        let mut selected: Vec<WorkloadKind> = Vec::new();
        let mut iter = args.into_iter();
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "-h" | "--help" => return Ok(ParseOutcome::Help),
                "--workload" | "-w" => {
                    let v = next_val(&mut iter, &arg)?;
                    push_workloads(&mut selected, &v)?;
                }
                "--disk-size" => cfg.disk_size = parse_size(&next_val(&mut iter, &arg)?)?,
                "--working-set" => cfg.working_set = parse_size(&next_val(&mut iter, &arg)?)?,
                "--total-write" => {
                    cfg.total_write = parse_size(&next_val(&mut iter, &arg)?)?;
                    cfg.total_write_explicit = true;
                }
                "--io-size" => {
                    cfg.io_size = usize::try_from(parse_size(&next_val(&mut iter, &arg)?)?)
                        .context("--io-size overflows usize")?;
                    cfg.io_size_explicit = true;
                }
                "--ops-per-flush" => {
                    cfg.ops_per_flush = parse_usize(&next_val(&mut iter, &arg)?, &arg)?;
                    cfg.ops_per_flush_explicit = true;
                }
                "--ops" => {
                    cfg.ops_limit = Some(parse_usize(&next_val(&mut iter, &arg)?, &arg)?);
                }
                "--cells" => {
                    cfg.cells = parse_usize(&next_val(&mut iter, &arg)?, &arg)?;
                    cfg.cells_explicit = true;
                }
                "--read-ratio" => {
                    cfg.read_ratio = next_val(&mut iter, &arg)?
                        .parse()
                        .with_context(|| format!("invalid float for {arg}"))?;
                }
                "--hot-fraction" => {
                    cfg.hot_fraction = next_val(&mut iter, &arg)?
                        .parse()
                        .with_context(|| format!("invalid float for {arg}"))?;
                }
                "--data" => cfg.data_kind = DataKind::parse(&next_val(&mut iter, &arg)?)?,
                "--seed" => {
                    let raw = next_val(&mut iter, &arg)?;
                    cfg.seed = if let Some(hex) = raw.strip_prefix("0x") {
                        u64::from_str_radix(hex, 16)
                    } else {
                        raw.parse()
                    }
                    .with_context(|| format!("invalid seed {raw:?}"))?;
                }
                "--fsync" => cfg.fsync = FsyncMode::parse(&next_val(&mut iter, &arg)?)?,
                "--sync-bucket" => cfg.sync_bucket = true,
                "--segment-size" => cfg.segment_size = parse_size(&next_val(&mut iter, &arg)?)?,
                "--large-extent" => cfg.large_extent = parse_size(&next_val(&mut iter, &arg)?)?,
                "--max-extent-blocks" => {
                    cfg.max_extent_blocks = next_val(&mut iter, &arg)?
                        .parse()
                        .with_context(|| format!("invalid integer for {arg}"))?;
                }
                "--sparse-denom" => {
                    cfg.sparse_denom = next_val(&mut iter, &arg)?
                        .parse()
                        .with_context(|| format!("invalid integer for {arg}"))?;
                }
                "--upload-interval-ms" => {
                    cfg.upload_interval_ms = next_val(&mut iter, &arg)?
                        .parse()
                        .with_context(|| format!("invalid integer for {arg}"))?;
                }
                "--ack-coalesce-ms" => {
                    cfg.ack_coalesce_ms = next_val(&mut iter, &arg)?
                        .parse()
                        .with_context(|| format!("invalid integer for {arg}"))?;
                }
                "--checkpoint-every" => {
                    cfg.checkpoint_every = next_val(&mut iter, &arg)?
                        .parse()
                        .with_context(|| format!("invalid integer for {arg}"))?;
                }
                "--no-relocate" => cfg.relocate = false,
                "--no-inline-cleanup" => cfg.inline_cleanup = false,
                "--no-upload-closed" => cfg.upload_closed = false,
                "--part-cache-size" => {
                    cfg.part_cache_size = parse_size(&next_val(&mut iter, &arg)?)?;
                }
                "--bucket-url" => cfg.bucket_url = Some(next_val(&mut iter, &arg)?),
                "--keep-bucket" => cfg.keep_bucket = true,
                "--s3-rtt-ms" => {
                    cfg.s3_rtt_ms = next_val(&mut iter, &arg)?
                        .parse()
                        .with_context(|| format!("invalid integer for {arg}"))?;
                }
                "--pace-ms" => {
                    cfg.pace_ms = next_val(&mut iter, &arg)?
                        .parse()
                        .with_context(|| format!("invalid integer for {arg}"))?;
                }
                "--dir" => cfg.dir = Some(PathBuf::from(next_val(&mut iter, &arg)?)),
                "--gc" => cfg.run_gc = true,
                "--verify" => cfg.verify = true,
                "--json" => cfg.json_out = Some(next_val(&mut iter, &arg)?),
                "--quiet" => cfg.quiet = true,
                other if other.starts_with('-') => {
                    bail!("unknown flag {other:?} (pass --help for usage)");
                }
                positional => push_workloads(&mut selected, positional)?,
            }
        }

        if !selected.is_empty() {
            cfg.workloads = selected;
        }
        cfg.validate()?;
        Ok(ParseOutcome::Run(cfg))
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.disk_size >= BLOCK_SIZE && self.disk_size.is_multiple_of(BLOCK_SIZE),
            "--disk-size ({}) must be a non-zero multiple of {BLOCK_SIZE}",
            self.disk_size
        );
        ensure!(
            self.working_set >= BLOCK_SIZE && self.working_set.is_multiple_of(BLOCK_SIZE),
            "--working-set ({}) must be a non-zero multiple of {BLOCK_SIZE}",
            self.working_set
        );
        ensure!(
            self.working_set <= self.disk_size,
            "--working-set ({}) must not exceed --disk-size ({})",
            self.working_set,
            self.disk_size
        );
        ensure!(
            self.io_size >= BLOCK_SIZE as usize && (self.io_size as u64).is_multiple_of(BLOCK_SIZE),
            "--io-size ({}) must be a non-zero multiple of {BLOCK_SIZE}",
            self.io_size
        );
        ensure!(
            (self.io_size as u64) <= self.working_set,
            "--io-size ({}) must not exceed --working-set ({})",
            self.io_size,
            self.working_set
        );
        ensure!(self.total_write >= BLOCK_SIZE, "--total-write must be at least {BLOCK_SIZE}");
        if self.ops_limit.is_none() {
            for &w in &self.workloads {
                if w == WorkloadKind::ColdRead {
                    continue;
                }
                let eff_io = self.effective_io_size(w) as u64;
                ensure!(
                    self.total_write >= eff_io && self.total_write.is_multiple_of(eff_io),
                    "--total-write ({}) must be a non-zero multiple of workload {}'s io_size ({}); \
                     pass --io-size or --ops",
                    fmt_bytes(self.total_write),
                    w.name(),
                    fmt_bytes(eff_io),
                );
            }
        }
        ensure!(self.ops_per_flush >= 1, "--ops-per-flush must be >= 1");
        ensure!(self.cells >= 1, "--cells must be >= 1");
        ensure!(
            (0.0..=1.0).contains(&self.read_ratio),
            "--read-ratio ({}) must be in 0.0..=1.0",
            self.read_ratio
        );
        ensure!(
            self.hot_fraction > 0.0 && self.hot_fraction <= 1.0,
            "--hot-fraction ({}) must be in (0.0, 1.0]",
            self.hot_fraction
        );
        ensure!(self.max_extent_blocks >= 1, "--max-extent-blocks must be >= 1");
        ensure!(
            (2..=u32::MAX as u64).contains(&self.sparse_denom),
            "--sparse-denom ({}) must be in 2..={}",
            self.sparse_denom,
            u32::MAX
        );
        ensure!(self.segment_size >= BLOCK_SIZE, "--segment-size must be >= {BLOCK_SIZE}");
        ensure!(self.large_extent >= BLOCK_SIZE, "--large-extent must be >= {BLOCK_SIZE}");
        ensure!(self.checkpoint_every >= 1, "--checkpoint-every must be >= 1");
        if self.bucket_url.is_some() && self.s3_rtt_ms > 0 {
            bail!("--s3-rtt-ms only applies to the default InMemory bucket, not --bucket-url");
        }
        Ok(())
    }

    pub fn upload_interval(&self) -> Duration {
        Duration::from_millis(self.upload_interval_ms)
    }

    pub fn ack_coalesce(&self) -> Duration {
        Duration::from_millis(self.ack_coalesce_ms)
    }

    pub fn s3_rtt(&self) -> Duration {
        Duration::from_millis(self.s3_rtt_ms)
    }

    pub fn pace(&self) -> Duration {
        Duration::from_millis(self.pace_ms)
    }

    pub fn effective_cells(&self, workload: WorkloadKind) -> usize {
        if self.cells_explicit {
            self.cells
        } else if workload == WorkloadKind::MultiCell {
            4
        } else {
            self.cells
        }
    }

    pub fn effective_io_size(&self, workload: WorkloadKind) -> usize {
        if self.io_size_explicit {
            self.io_size
        } else {
            match workload {
                WorkloadKind::SeqWrite => (64 << 10).min(self.working_set as usize),
                WorkloadKind::ChurnDiscard => (32 << 10).min(self.working_set as usize),
                _ => self.io_size,
            }
        }
    }

    pub fn effective_ops_per_flush(&self, workload: WorkloadKind) -> usize {
        if self.ops_per_flush_explicit {
            self.ops_per_flush
        } else {
            match workload {
                WorkloadKind::SmallSync => 1,
                WorkloadKind::SeqWrite => {
                    let io = self.effective_io_size(workload) as u64;
                    ((self.working_set / io) as usize).clamp(1, 64)
                }
                _ => self.ops_per_flush,
            }
        }
    }

    pub fn print_banner(&self) {
        let backend = match &self.bucket_url {
            Some(url) => format!("url={url}"),
            None if self.s3_rtt_ms > 0 => format!("in-memory (rtt={}ms)", self.s3_rtt_ms),
            None => "in-memory (rtt=0ms)".to_owned(),
        };
        println!("cladefs storage-stress");
        println!(
            "  scale:   disk={} working_set={} total_write={} io_size={} ops/flush={} data={} seed=0x{:x}",
            fmt_bytes(self.disk_size),
            fmt_bytes(self.working_set),
            fmt_bytes(self.total_write),
            fmt_bytes(self.io_size as u64),
            self.ops_per_flush,
            self.data_kind.name(),
            self.seed,
        );
        println!(
            "  storage: fsync={} sync_bucket={} seg={} large_ext={} max_ext_blks={} sparse_denom={} \
             interval={}ms ack_coalesce={}ms ckpt_every={} relocate={} inline_cleanup={} part_cache={}",
            self.fsync.name(),
            self.sync_bucket,
            fmt_bytes(self.segment_size),
            fmt_bytes(self.large_extent),
            self.max_extent_blocks,
            self.sparse_denom,
            self.upload_interval_ms,
            self.ack_coalesce_ms,
            self.checkpoint_every,
            self.relocate,
            self.inline_cleanup,
            if self.part_cache_size > 0 { fmt_bytes(self.part_cache_size) } else { "off".into() },
        );
        println!(
            "  bucket:  {backend}  pace={}ms  gc={}  verify={}",
            self.pace_ms, self.run_gc, self.verify,
        );
        println!();
    }
}

fn next_val(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    iter.next().with_context(|| format!("missing value for {flag}"))
}

fn parse_usize(s: &str, flag: &str) -> Result<usize> {
    s.parse().with_context(|| format!("invalid integer {s:?} for {flag}"))
}

fn push_workloads(out: &mut Vec<WorkloadKind>, spec: &str) -> Result<()> {
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if part == "all" {
            for w in WorkloadKind::ALL {
                if !out.contains(&w) {
                    out.push(w);
                }
            }
        } else {
            out.push(WorkloadKind::parse(part)?);
        }
    }
    Ok(())
}

/// Parses human-readable byte sizes such as `4096`, `4K`, `64KiB`, `32M`, `1GiB`.
pub fn parse_size(raw: &str) -> Result<u64> {
    let s = raw.trim();
    ensure!(!s.is_empty(), "empty byte size");
    let upper = s.to_ascii_uppercase();
    let (num_str, mult): (&str, u64) = if let Some(n) = upper.strip_suffix("TIB") {
        (n, 1u64 << 40)
    } else if let Some(n) = upper.strip_suffix("TB") {
        (n, 1u64 << 40)
    } else if let Some(n) = upper.strip_suffix('T') {
        (n, 1u64 << 40)
    } else if let Some(n) = upper.strip_suffix("GIB") {
        (n, 1u64 << 30)
    } else if let Some(n) = upper.strip_suffix("GB") {
        (n, 1u64 << 30)
    } else if let Some(n) = upper.strip_suffix('G') {
        (n, 1u64 << 30)
    } else if let Some(n) = upper.strip_suffix("MIB") {
        (n, 1u64 << 20)
    } else if let Some(n) = upper.strip_suffix("MB") {
        (n, 1u64 << 20)
    } else if let Some(n) = upper.strip_suffix('M') {
        (n, 1u64 << 20)
    } else if let Some(n) = upper.strip_suffix("KIB") {
        (n, 1u64 << 10)
    } else if let Some(n) = upper.strip_suffix("KB") {
        (n, 1u64 << 10)
    } else if let Some(n) = upper.strip_suffix('K') {
        (n, 1u64 << 10)
    } else if let Some(n) = upper.strip_suffix('B') {
        (n, 1)
    } else {
        (upper.as_str(), 1)
    };
    let value: u64 =
        num_str.trim().parse().with_context(|| format!("invalid byte size {raw:?}"))?;
    value.checked_mul(mult).with_context(|| format!("byte size overflows u64: {raw:?}"))
}

pub fn fmt_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}
