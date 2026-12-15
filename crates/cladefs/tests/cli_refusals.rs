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
    // subcommand or flag must fail here, not as a night of branches that never start. Each
    // subcommand and flag tools/rewind/guest/*.sh calls is refused for a missing or bad argument
    // by its own error: a renamed one would answer "unknown subcommand" (or argument) instead.
    let driver = env!("CARGO_BIN_EXE_cladefs-rewind-driver");
    let chaos = env!("CARGO_BIN_EXE_cladefs-chaos-client");
    let memory = env!("CARGO_BIN_EXE_cladefs-memory-driver");
    let audit = env!("CARGO_BIN_EXE_cladefs-cluster-audit");
    let s3 = env!("CARGO_BIN_EXE_cladefs-rewind-s3");
    for harness in [driver, chaos, memory, audit] {
        refuses(harness, &["--invalid"], 1, "unknown subcommand \"--invalid\"");
    }
    for subcommand in ["s3-init", "chaos-agent", "chaos-oracle"] {
        refuses(driver, &[subcommand], 1, "DRIVER_FATAL: usage:");
    }
    refuses(chaos, &["agent", "--listen"], 1, "--listen requires ADDR");
    refuses(chaos, &["orchestrate", "--invalid"], 1, "unknown orchestrate flag \"--invalid\"");
    refuses(memory, &["create-ephemeral-memory"], 1, "usage: create-ephemeral-memory");
    refuses(memory, &["commit-vq-stress", "--invalid"], 1, "usage: commit-vq-stress");
    refuses(audit, &["cluster", "--invalid"], 1, "unknown cluster flag \"--invalid\"");
    for flag in ["--listen", "--data-dir", "--bucket"] {
        refuses(s3, &[flag], 1, &format!("missing value for {flag}"));
    }
    refuses(s3, &["--faults", "--invalid"], 1, "unknown argument \"--invalid\"");
}
