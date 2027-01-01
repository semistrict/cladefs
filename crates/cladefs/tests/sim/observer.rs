// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Feed the shared protocol observations to MadSim's coverage-guided fuzzer.

use super::config::{BucketFaultLevel, ClusterConfig};
use super::coverage_guards::{SimCellKind, SimFsync};
use super::ops::Op;
pub use cladefs_model::observer::*;
use fuzz_engine::StateTrace;
use std::hash::Hash;

/// Whether a run says each step it takes and what came of it, for reading a red seed.
pub fn steps_told() -> bool {
    std::env::var_os("CLADEFS_SIM_STEPS").is_some()
}

pub fn refusal(status: &tonic::Status) -> Outcome {
    log::info!("sim: refused: {status}");
    Outcome::Refused(status.code() as i32)
}

pub struct ProtocolObserver<'a> {
    trace: &'a mut StateTrace,
    last: &'a mut Option<StepObservation>,
    pub report: &'a mut CoverageReport,
}

impl<'a> ProtocolObserver<'a> {
    pub fn init(
        trace: &'a mut StateTrace,
        last: &'a mut Option<StepObservation>,
        report: &'a mut CoverageReport,
        config: &ClusterConfig,
    ) -> Self {
        report.bucket_backends.insert(config.bucket);
        trace.observe(("config", config.state_key()));
        Self { trace, last, report }
    }

    pub fn from_parts(
        trace: &'a mut StateTrace,
        last: &'a mut Option<StepObservation>,
        report: &'a mut CoverageReport,
    ) -> Self {
        Self { trace, last, report }
    }

    pub fn observe(&mut self, tuple: impl Hash) {
        self.trace.observe(tuple);
    }

    pub fn milestone(&mut self, name: &'static str) {
        if steps_told() {
            eprintln!("  {name}");
        }
        self.report.milestone(name);
        self.trace.observe(("milestone", name));
    }

    /// A commit told of a cell of `kind`, whose commits wait for `fsync`.
    pub fn note_committed(&mut self, kind: SimCellKind, fsync: SimFsync) {
        self.report.cell_kinds.insert(kind);
        self.report.fsync_modes.insert(fsync);
    }

    pub fn note_wal_phase(&mut self, phase: WalPhase) {
        self.report.wal_phases.insert(phase);
    }

    pub fn record_step(&mut self, op: &Op, step: StepObservation) {
        if !self.report.record_step(op, step) {
            return;
        }
        // Compact, high-signal protocol observations (Antithesis/Falsim discipline):
        // Avoid Cartesian `(prev_op, curr_op)` pairs across all op tags (which explode to millions
        // of trivial tuples and bloat the corpus to >50% admission). Instead observe:
        // 1. `(op_tag, outcome)` — every distinct operation outcome reached;
        // 2. `(op_tag, fault_flags)` — effective ops executed under active faults;
        // 3. `after` cell abstract state under fault regime;
        // 4. `before -> after` transitions ONLY when the cell's abstract state actually changed.
        let blackholed = step.faults.bucket == BucketFaultLevel::BlackHole;
        let has_down = step.faults.down_hosts > 0;
        self.trace.observe(("op_outcome", step.op_tag, step.outcome));
        if blackholed || has_down || step.faults.net_partitioned || step.faults.disk_faults {
            self.trace.observe((
                "op_under_fault",
                step.op_tag,
                blackholed,
                has_down,
                step.faults.net_partitioned,
                step.faults.disk_faults,
            ));
        }
        if let Some(after) = step.after {
            self.trace.observe(("cell_state", after, blackholed, has_down));
            if let Some(before) = step.before
                && before != after
            {
                self.trace.observe_transition(
                    (before.wal_phase, before.bits & 0x3f),
                    (after.wal_phase, after.bits & 0x3f, blackholed, has_down),
                );
            }
        }
        let _ = self.last.replace(step);
    }

    /// Forwards production `bucket_cell::buggify` probes, `probe_max` watermarks, and `sometimes!`
    /// evaluations collected since the previous step into `fuzz_engine::StateTrace` at the current
    /// step index.
    pub fn drain_production_guidance(&mut self) {
        let (counts, max_values, sometimes) = bucket_cell::buggify::drain_guidance();
        for (name, count) in counts {
            if name == "peer_wal.waited_for_room" {
                self.milestone("wal_waited_for_room");
            }
            self.trace.observe_probe(("prod_probe", name), count);
        }
        for (name, val) in max_values {
            self.trace.observe_max(("prod_max", name), val);
        }
        for (id, _reached, passed) in sometimes {
            self.trace.observe_sometimes(id, passed);
        }
    }
}
