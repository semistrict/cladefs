// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![cfg(target_os = "linux")]

use std::process::Command;

fn refuses(bin: &str, args: &[&str], code: i32, reason: &str) {
    let output = Command::new(bin).args(args).output().unwrap();
    assert_eq!(output.status.code(), Some(code), "{bin}: {output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains(reason), "{bin}: {output:?}");
}

#[test]
fn malformed_arguments_are_rejected_before_startup() {
    for server in [
        env!("CARGO_BIN_EXE_cladefs-9pd"),
        env!("CARGO_BIN_EXE_cladefs-lisafsd"),
        env!("CARGO_BIN_EXE_cladefs-nfsd"),
        env!("CARGO_BIN_EXE_cladefs-gofer"),
    ] {
        refuses(server, &["--invalid"], 2, "unknown argument: --invalid");
    }
    refuses(env!("CARGO_BIN_EXE_machined"), &["--invalid"], 2, "unexpected argument");
    refuses(env!("CARGO_BIN_EXE_libmachine-agent"), &["--port", "4294967296"], 2, "usage:");
    refuses(env!("CARGO_BIN_EXE_cladefs-setup"), &["format"], 1, "expected probe|format DIR");
    refuses(env!("CARGO_BIN_EXE_cladefs-gets"), &["unused", "-1"], 1, "usage:");
    refuses(env!("CARGO_BIN_EXE_cladefs-gc-fill"), &["unused", "1", "0", "1"], 1, "usage:");
    // RewindVM exploration's harness (tools/rewind): its guests start these by hand, so a renamed
    // subcommand must fail here, not as a night of branches that never start.
    for harness in [
        env!("CARGO_BIN_EXE_cladefs-rewind-driver"),
        env!("CARGO_BIN_EXE_cladefs-chaos-client"),
        env!("CARGO_BIN_EXE_cladefs-memory-driver"),
        env!("CARGO_BIN_EXE_cladefs-cluster-audit"),
    ] {
        refuses(harness, &["--invalid"], 1, "unknown subcommand \"--invalid\"");
    }
    refuses(
        env!("CARGO_BIN_EXE_cladefs-rewind-s3"),
        &["--invalid"],
        1,
        "unknown argument \"--invalid\"",
    );
}
