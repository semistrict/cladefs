// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Unified coverage-guided MadSim simulation engine, model, corpus, and exhaustiveness guards.
//!
//! Shared by both `crates/cladefs/tests/madsim_fuzz.rs` (coverage-guided LLVM SanCov + CmpLog +
//! `StateTrace` fuzzer) and `crates/cladefs/tests/madsim.rs` (deterministic seed sweeps, negative
//! rule searches, corpus reachability self-check, and specialized scenario suites).

#![allow(
    dead_code,
    unused_imports,
    reason = "shared simulator harness compiled into both madsim and madsim_fuzz binaries"
)]

pub mod bound;
pub mod cluster;
pub mod config;
pub mod corpus;
pub mod coverage_guards;
pub mod executor;
pub mod heal;
pub mod logs;
pub mod model;
mod moves;
pub mod observer;
pub mod ops;
pub mod reopening;
pub mod rpc;
pub mod rpc_inventory;
pub mod rules;
pub mod seed_gen;
pub mod tape;

pub use bound::{Bound, within};
pub use cluster::{
    CONTROL, Cluster, Cut, Cuts, DISK_FAULTS, GCS_ADDRESS, HARNESS_IP, Home, Kept, ODDS, PEERS,
    ROOTS, SCHEDULED_EVERY, STARTED_WITHIN, Seat, boot, boot_at, connect, connect_with, control,
    current_daemon, daemon_on, fence_host, forget_daemon, host_ip, hosts_keeping, kill_down,
    master_key, metadata_at, peer, restart_host, world,
};
pub use config::{BucketFaultLevel, ClusterConfig};
pub use coverage_guards::{BucketBackend, SimCellKind, SimCommit, SimFsync};
pub use executor::{run_schedule, run_schedule_with_rules, run_tape};
pub use observer::{CoverageReport, WalPhase};
pub use ops::{Op, Schedule};
pub use seed_gen::SeedProfile;

use fuzz_engine::{FuzzConfig, StateTrace};
use std::collections::BTreeMap;
use std::time::Duration;

/// Builds the canonical [`FuzzConfig`] for unified MadSim coverage-guided harnesses, pre-configured
/// with record-aligned mutation (`HEADER_LEN = 12`, `RECORD_LEN = 6`) so mutations insert, delete,
/// swap, duplicate, and splice whole operations without corrupting framing.
pub fn fuzz_config(name: &str, seeds: Vec<Vec<u8>>, default_smoke_iters: usize) -> FuzzConfig {
    let mut cfg = FuzzConfig::new(name)
        .max_len(tape::HEADER_LEN + tape::MAX_TAPE_OPS * tape::RECORD_LEN)
        .heap_limit_bytes(512 * 1024 * 1024)
        .input_timeout(Duration::from_secs(60))
        .record_layout(tape::HEADER_LEN, tape::RECORD_LEN)
        .dictionary(corpus::op_dictionary())
        .seeds(seeds);
    if std::env::var_os("CLADEFS_FUZZ_SECS").is_none()
        && std::env::var_os("CLADEFS_FUZZ_ITERS").is_none()
    {
        cfg = cfg.max_iters(Some(default_smoke_iters as u64));
    }
    cfg
}

/// The most seeds that [`replay_corpus_and_report`] tries a [`corpus::Sought`] schedule with. One in
/// a hundred reaches what the rarest is for, a run of which takes some 30 ms.
const SOUGHT_AMONG: u64 = 2000;

/// What replaying the seed corpus came to.
pub struct Replayed {
    pub report: CoverageReport,
    pub covered_edges: usize,
    /// The schedules that reached not what they are for, each with what it missed.
    pub astray: Vec<String>,
}

/// Replays the entire programmatic seed corpus through the unified simulator, measuring live LLVM
/// SanCov edge coverage, and merges what its schedules report.
pub fn replay_corpus_and_report() -> Replayed {
    let mut cov = fuzz_engine::CoverageMap::new();
    let mut merged = CoverageReport::default();
    let mut astray = Vec::new();
    let mut replay = |tape: &[u8]| {
        let report = run_tape(tape, &mut StateTrace::default());
        let _ = cov.harvest();
        report
    };
    let missed = |report: &CoverageReport, aims: &[&'static str]| -> Vec<&'static str> {
        aims.iter().copied().filter(|aim| !report.milestones.contains(aim)).collect()
    };
    let aims: BTreeMap<_, _> =
        corpus::aimed_seeds().into_iter().map(|aimed| (aimed.tape, aimed.reaches)).collect();
    for seed in corpus::all_seeds().into_iter().chain(corpus::rare_seeds()) {
        let report = replay(&seed);
        // The ops of a schedule whose cell was never made are skipped, one and all, and another
        // schedule's may hide that in what they reach together.
        let schedule = tape::decode_schedule(&seed);
        let creating = schedule.ops.iter().find(|op| matches!(op, ops::Op::CreateCell { .. }));
        assert!(
            creating.is_none_or(|op| report.ops_done.contains(&op.tag())),
            "the corpus's schedule of seed {} made no cell",
            schedule.madsim_seed
        );
        let missed = missed(&report, aims.get(&seed).copied().unwrap_or_default());
        if !missed.is_empty() {
            astray.push(format!("seed {}: {missed:?}: {:?}", schedule.madsim_seed, schedule.ops));
        }
        merged.merge(&report);
    }
    for sought in corpus::sought() {
        let mut reports = (1..=SOUGHT_AMONG).map(|seed| replay(&(sought.schedule)(seed)));
        match reports.find(|report| missed(report, sought.reaches).is_empty()) {
            Some(report) => merged.merge(&report),
            None => astray.push(format!("each of {SOUGHT_AMONG} seeds: {:?}", sought.reaches)),
        }
    }
    Replayed { report: merged, covered_edges: cov.covered_edges(), astray }
}
