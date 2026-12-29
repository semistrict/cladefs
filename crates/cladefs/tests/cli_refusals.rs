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
    // The fused guest program (board 18848): each server by its subcommand, and none without one.
    let guest = env!("CARGO_BIN_EXE_cladefs-guest");
    for server in ["lisafsd", "9pd", "nfsd"] {
        refuses(guest, &[server, "--invalid"], 2, "unknown argument: --invalid");
    }
    refuses(guest, &["--invalid"], 2, "usage: cladefs-guest");
    refuses(env!("CARGO_BIN_EXE_cladefs-gofer"), &["--invalid"], 2, "unknown argument: --invalid");
    // The gofer runs confined but for an explicit opt-out (board 17799): serving a host directory,
    // which it can't confine itself to, needs it.
    let gofer = env!("CARGO_BIN_EXE_cladefs-gofer");
    refuses(gofer, &["--root", "/", "--io-fd", "3"], 2, "--root serves a host directory");
    refuses(env!("CARGO_BIN_EXE_machined"), &["--invalid"], 2, "unexpected argument");
    refuses(env!("CARGO_BIN_EXE_libmachine-agent"), &["--port", "4294967296"], 2, "usage:");
    refuses(env!("CARGO_BIN_EXE_cladefs-setup"), &["format"], 1, "expected probe|format DIR");
    refuses(env!("CARGO_BIN_EXE_cladefs-gets"), &["unused", "-1"], 1, "usage:");
    refuses(env!("CARGO_BIN_EXE_cladefs-gc-fill"), &["unused", "1", "0", "1"], 1, "usage:");
    // The fused guest build's localizer (board 18847) names what is missing before reading an object.
    let localize = env!("CARGO_BIN_EXE_fused-guest-localize");
    refuses(localize, &["in.o", "out.o", "ctors.S"], 1, "missing --runner SYMBOL");
    refuses(localize, &["--runner", "r", "in.o"], 1, "usage: fused-guest-localize");
    // Falsim exploration's harness (tools/falsim): its guests start these by hand, so a renamed
    // subcommand or flag must fail here, not as a night of branches that never start. Each call
    // tools/falsim/guest/*.sh makes is made here with the flags it passes, then a bad one: the
    // refusal must name the bad one, which it would not if an earlier flag had been renamed.
    // chaos-oracle (the falsim driver's one-at-a-time suites, not the nightly's) reads its flags
    // by name and ignores others, so only its subcommand is held.
    let driver = env!("CARGO_BIN_EXE_cladefs-falsim-driver");
    let chaos = env!("CARGO_BIN_EXE_cladefs-chaos-client");
    let memory = env!("CARGO_BIN_EXE_cladefs-memory-driver");
    let audit = env!("CARGO_BIN_EXE_cladefs-cluster-audit");
    let s3 = env!("CARGO_BIN_EXE_cladefs-falsim-s3");
    for harness in [driver, chaos, memory, audit] {
        refuses(harness, &["--invalid"], 1, "unknown subcommand \"--invalid\"");
    }
    // The driver's unknown-subcommand error prints its usage too: this is missing arguments'.
    for subcommand in ["s3-init", "chaos-agent", "chaos-oracle"] {
        refuses(driver, &[subcommand], 1, "DRIVER_FATAL: usage:");
    }
    #[rustfmt::skip]
    let agent = ["agent", "--listen", "0.0.0.0:9101", "--control", "/run/cladefsd/control.sock",
        "--vms", "/run/cladefsd/vms.sock", "--data-root", "/data", "--invalid"];
    refuses(chaos, &agent, 1, "unexpected agent argument \"--invalid\"");
    #[rustfmt::skip]
    let orchestrate = ["orchestrate", "10.0.0.2:9101", "10.0.0.3:9101", "--suite", "full_chaos",
        "--workers", "6", "--budget-ms", "4000", "--model-out", "/tmp/chaos-model.json",
        "--invalid"];
    refuses(chaos, &orchestrate, 1, "unknown orchestrate flag \"--invalid\"");
    refuses(memory, &["create-ephemeral-memory"], 1, "usage: create-ephemeral-memory");
    refuses(memory, &["move", "start"], 1, "usage: move incarnation GRPC_SOCK");
    #[rustfmt::skip]
    let stress = ["commit-vq-stress", "--vms", "/run/cladefsd/vms.sock", "--control",
        "/run/cladefsd/control.sock", "--rounds", "10", "--threads", "4", "--seed", "99",
        "--reclaim-nodes", "4", "--invalid"];
    refuses(memory, &stress, 1, "unknown flag \"--invalid\"; usage: commit-vq-stress");
    // --cell takes a cell's ID, which a test can't make up: its own error is a missing value.
    refuses(memory, &["commit-vq-stress", "--cell"], 1, "missing value for --cell");
    #[rustfmt::skip]
    let cluster = ["cluster", "--s3", "http://10.0.0.1:9000", "--bucket", "cladefs", "--model",
        "/tmp/chaos-model.json", "--hosts", "10.0.0.2:9100,10.0.0.3:9100", "--check-drain-ms",
        "3000", "--invalid"];
    refuses(audit, &cluster, 1, "unknown cluster flag \"--invalid\"");
    #[rustfmt::skip]
    let bucket = ["--listen", "0.0.0.0:9000", "--data-dir", "/data/s3", "--bucket", "cladefs",
        "--faults", "--invalid"];
    refuses(s3, &bucket, 1, "unknown argument \"--invalid\"");
    let vm_crash = env!("CARGO_BIN_EXE_cladefs-vm-crash");
    refuses(vm_crash, &["--invalid"], 1, "expected role 'host', 'host-round', or 'draw-seed'");
    refuses(vm_crash, &["host", "control.sock"], 1, "usage: cladefs-vm-crash host");
    #[rustfmt::skip]
    let host = ["host", "/run/cladefsd/control.sock", "/run/cladefsd/vms.sock", "/vm", "/run/vm",
        "--rounds", "3", "--steps", "24", "--vcpus", "2", "--daemon-log", "/tmp/logs/cladefsd.log",
        "--invalid"];
    refuses(vm_crash, &host, 1, "unexpected [\"--invalid\"]");
    refuses(vm_crash, &["host-round", "control.sock"], 1, "usage: cladefs-vm-crash host-round");
    #[rustfmt::skip]
    let host_round = ["host-round", "/run/cladefsd/control.sock", "/run/cladefsd/vms.sock", "/vm",
        "/run/vm", "--cell", "0/a3d81g0000", "--seed", "1", "--durable", "0", "--steps", "12",
        "--vcpus", "2", "--format", "--kill", "--may-lose", "--daemon-log",
        "/tmp/logs/cladefsd.log", "--invalid"];
    refuses(vm_crash, &host_round, 1, "unexpected flag \"--invalid\"");
    let ebpf = env!("CARGO_BIN_EXE_cladefs-falsim-ebpf");
    #[rustfmt::skip]
    let ebpf_args = ["--obj", "/lib/cladefs_detectors.bpf.o", "--ready", "/run/falsim-ebpf.ready",
        "--fail-buffered-write", "--buffered-write-fail-min-bytes", "512", "--fail-buffered-read",
        "--fail-kvm-retry-storm", "--kvm-retry-storm-threshold", "256", "--invalid"];
    refuses(ebpf, &ebpf_args, 1, "unknown argument \"--invalid\"");
}

#[test]
fn cladefs_gofer_keeps_handed_binary_fds() {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;

    unsafe extern "C" {
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }
    const F_SETFD: i32 = 2;

    let gofer = env!("CARGO_BIN_EXE_cladefs-gofer");
    let guest = env!("CARGO_BIN_EXE_cladefs-guest");
    let dir = std::env::temp_dir().join(format!("cladefs-gofer-fds-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = std::fs::File::open(guest).unwrap();
    let fd = file.as_raw_fd();
    let fd_path = format!("/proc/self/fd/{fd}");
    let vm_sock = dir.join("vm.sock");

    // Passing `--kernel` as `/proc/self/fd/N` or `/dev/fd/N` (as an unprivileged launcher does
    // when handing open binaries over ExtraFiles) must survive `close_inherited`: the gofer must
    // execute the handed ELF binary (`cladefs-guest`, which rejects `--mem` with its usage line)
    // rather than reporting the descriptor missing.
    for (i, prefix) in ["/proc/self/fd", "/dev/fd"].into_iter().enumerate() {
        let fd_path = format!("{prefix}/{fd}");
        let listen = dir.join(format!("gofer-{i}.sock"));
        let mut cmd = Command::new(gofer);
        cmd.args([
            "--vm-socket",
            vm_sock.to_str().unwrap(),
            "--cell",
            "0/1",
            "--kernel",
            &fd_path,
            "--listen",
            listen.to_str().unwrap(),
        ]);
        // SAFETY: clears FD_CLOEXEC on `fd` in the forked child before exec.
        unsafe {
            cmd.pre_exec(move || {
                if fcntl(fd, F_SETFD, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let output = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{prefix}: {stderr}");
        assert!(
            !stderr.contains("binary not found") && !stderr.contains("No such file or directory"),
            "{prefix}: gofer closed handed binary fd before spawning it: {stderr}"
        );
        assert!(
            stderr.contains("usage: cladefs-guest"),
            "{prefix}: expected handed ELF binary to execute, got: {stderr}"
        );
    }

    // `--io-fd` cannot collide with a `/proc/self/fd/N` binary argument.
    let fd_str = fd.to_string();
    refuses(
        gofer,
        &[
            "--vm-socket",
            vm_sock.to_str().unwrap(),
            "--cell",
            "0/1",
            "--kernel",
            &fd_path,
            "--io-fd",
            &fd_str,
        ],
        2,
        "cannot also be passed as",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
