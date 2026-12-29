// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Explicit-state Stateright protocol models for cladefs.
//!
//! Each module models one protocol along with its intact configurations,
//! rule-removal mutations (`No*`), reachability witnesses (`Reaches*`), and
//! (where applicable) exact TLA+ `WF`/`SF` liveness properties.
//!
//! Most were translated from TLA+ specs, whose names for models, rules and invariants their
//! comments keep (`specs/<module>/*.tla` and `*.cfg`, deleted in `7b5cd1d39`).

pub mod bucket;
pub mod cell_handover;
pub mod check;
pub mod dax_revocation;
pub mod ephemeral;
pub mod fdisk_reclaim;
pub mod handover;
pub mod host_lease;
pub mod liveness;
pub mod part_slabs;
pub mod peer_wal;
pub mod peer_wal_trace;
pub mod placed_parts;
pub mod reader_pins;
pub mod trace;
pub mod vm_move;

pub const ALL_SPECS: &[&str] = &[
    "placed-parts",
    "fdisk-reclaim",
    "cell-handover",
    "part-slabs",
    "dax-revocation",
    "peer-wal",
    "reader-pins",
    "ephemeral",
    "handover",
    "host-lease",
    "vm-move",
    "bucket",
];

pub fn run_spec(name: &str, threads: usize) {
    match name {
        "placed-parts" => placed_parts::run_all(threads),
        "fdisk-reclaim" => fdisk_reclaim::run_all(threads),
        "cell-handover" => cell_handover::run_all(threads),
        "part-slabs" => part_slabs::run_all(threads),
        "dax-revocation" => dax_revocation::run_all(threads),
        "peer-wal" => peer_wal::run_all(threads),
        "reader-pins" => reader_pins::run_all(threads),
        "ephemeral" => ephemeral::run_all(threads),
        "handover" => handover::run_all(threads),
        "host-lease" => host_lease::run_all(threads),
        "vm-move" => vm_move::run_all(threads),
        "bucket" => bucket::run_all(threads),
        other => panic!("unknown spec {other:?}; expected one of {ALL_SPECS:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placed_parts_model_and_mutations_hold() {
        placed_parts::run_all(check::default_threads());
    }
}
