// Copyright 2027 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Export the actual inputs replayed by MadSim, including choices made in loops and closures.

use cladefs_model::{corpus, tape};
use serde_json::json;

fn inventory() -> serde_json::Value {
    let aimed: Vec<_> = corpus::aimed_seeds()
        .into_iter()
        .map(|case| json!({"input": tape::decode_schedule(&case.tape), "reaches": case.reaches}))
        .collect();
    let sought: Vec<_> = corpus::sought()
        .into_iter()
        .enumerate()
        .map(|(index, case)| {
            json!({
                "family_index": index,
                "first_input": tape::decode_schedule(&(case.schedule)(1)),
                "reaches": case.reaches,
            })
        })
        .collect();
    json!({"aimed": aimed, "sought": sought, "sought_among": corpus::SOUGHT_AMONG})
}

fn main() {
    println!("{}", inventory());
}

#[test]
fn repeated_and_joint_goals_stay_separate() {
    let report = inventory();
    assert_eq!(report["aimed"].as_array().unwrap().len(), corpus::aimed_seeds().len());
    let searches = report["sought"].as_array().unwrap();
    assert_eq!(searches.len(), corpus::sought().len());
    let backends: std::collections::BTreeSet<_> = searches
        .iter()
        .filter(|case| case["reaches"] == json!(["wal_kept_by_a_refused_drop"]))
        .map(|case| case["first_input"]["config"]["bucket"].as_str().unwrap())
        .collect();
    assert_eq!(backends, ["InMemory", "GcsRegional", "GcsZonal"].into());
    assert!(searches.iter().any(|case| {
        case["reaches"] == json!(["wal_dropped_by_a_refused_take", "settled_by_a_sync"])
    }));
}
