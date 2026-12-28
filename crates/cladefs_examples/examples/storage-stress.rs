// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Storage-layer stress harness for measuring S3/object-storage operations, write/read/space
//! amplification, framing, relocation, inline cleanup, and GC behavior across workloads without
//! needing VMs, Firecracker, FUSE, or ext4.
//!
//! Exercises the production host storage stack directly in-process:
//! `BlockDevice` → `OpenCellDevice` → `OpenCell` → `LocalCell<HostDir>` → `Uploader` →
//! `ObjectBucket` (plus optional `PeerWal`, disk part `Cache`, and `Collector` GC sweep).
//!
//! Usage:
//! ```sh
//! bazel run --config=release //crates/cladefs_examples:storage-stress -- [OPTIONS] [WORKLOAD...]
//! ```
//!
//! Workloads: `seq-write`, `rand-write`, `hot-overwrite`, `small-sync`, `mixed-rw`,
//! `churn-discard`, `cold-read`, `multi-cell` (default: `all`).

#![deny(clippy::undocumented_unsafe_blocks)]

mod storage_stress;

use anyhow::Result;
use storage_stress::config::{Config, ParseOutcome};
use storage_stress::metrics::{print_detail, print_summary_table};
use storage_stress::workloads::run_workload;

struct StderrLogger;

impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Error
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            eprintln!("[{} {}] {}", record.level(), record.target(), record.args());
        }
    }

    fn flush(&self) {}
}

static LOGGER: StderrLogger = StderrLogger;

fn main() -> Result<()> {
    // Best-effort logger init; ignore if a logger was already registered.
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(log::LevelFilter::Error);

    let config = match Config::from_args(std::env::args().skip(1))? {
        ParseOutcome::Help => {
            print!("{}", Config::usage());
            return Ok(());
        }
        ParseOutcome::Run(config) => config,
    };

    if !config.quiet {
        config.print_banner();
    }

    let mut reports = Vec::with_capacity(config.workloads.len());
    for (idx, &workload) in config.workloads.iter().enumerate() {
        let cell_base = 1000 + (idx as u64) * 100;
        let report = run_workload(&config, workload, cell_base)?;
        reports.push(report);
    }

    if !config.quiet {
        print_summary_table(&reports);
        for report in &reports {
            print_detail(report);
        }
    }

    if let Some(json_out) = &config.json_out {
        let payload = serde_json::to_string_pretty(&reports)?;
        if json_out == "-" {
            println!("{payload}");
        } else {
            std::fs::write(json_out, payload)?;
            if !config.quiet {
                println!("\nWrote JSON report to {json_out}");
            }
        }
    }

    Ok(())
}
