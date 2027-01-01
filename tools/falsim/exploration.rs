// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host discovery and guest execution use the same libtest cases.
mod fixture;

use anyhow::{Context, Result, ensure};
use falsim_test::sim;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::process::Command;
use std::time::Duration;

fn ready(ip: Ipv4Addr) -> Result<()> {
    let health = || -> Result<String> {
        let timeout = Duration::from_secs(2);
        let mut socket = TcpStream::connect_timeout(&(ip, 9100).into(), timeout)?;
        socket.set_read_timeout(Some(timeout))?;
        socket.set_write_timeout(Some(timeout))?;
        socket.write_all(b"HEALTH\n")?;
        let mut response = String::new();
        BufReader::new(socket.take(4096)).read_line(&mut response)?;
        Ok(response)
    };
    for _ in 0..60 {
        // The host agent starts concurrently with this test. Refused connections
        // during boot are expected, but a reported daemon panic is terminal.
        if let Ok(response) = health() {
            ensure!(!response.starts_with("PANIC"), "{ip}: {response}");
            if response.starts_with("OK") {
                return Ok(());
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    anyhow::bail!("host {ip} never became healthy")
}

fn script(path: &str) -> Result<()> {
    let status =
        Command::new("/bin/sh").arg(path).status().with_context(|| format!("starting {path}"))?;
    ensure!(status.success(), "{path} exited with {status}");
    Ok(())
}

fn run(command: &mut Command) -> Result<()> {
    let status = command.status().with_context(|| format!("starting {command:?}"))?;
    ensure!(status.success(), "{command:?} exited with {status}");
    Ok(())
}

fn workload(case: &str, fast: bool) -> Result<()> {
    use std::os::unix::fs::FileTypeExt;
    ensure!(
        std::fs::metadata("/dev/falsim")?.file_type().is_char_device(),
        "missing Falsim device"
    );
    ensure!(std::fs::metadata("/dev/falsim-cov")?.len() > 0, "empty coverage region");
    let hosts = std::env::var("CHAOS_HOST_IPS")?;
    let hosts =
        hosts.split_whitespace().map(str::parse::<Ipv4Addr>).collect::<Result<Vec<_>, _>>()?;
    ensure!(!hosts.is_empty(), "missing hosts");
    for host in &hosts {
        ready(*host)?;
    }
    sim::checkpoint()?;

    if !fast {
        return run(Command::new("/app/bin/cladefs-falsim-driver")
            .arg("chaos-oracle")
            .args(hosts.iter().map(|h| format!("{h}:9100")))
            .args(["--ops", "36", "--suite", case, "--budget-ms", "3000"]));
    }

    const MODEL: &str = "/tmp/chaos-model.json";
    if case == "uffd_commit_vq" {
        script("/app/guest/uffd_commit_vq.sh")?;
        // UFFD can observe a transient create failure before any cells exist.
        if !std::path::Path::new(MODEL).try_exists()? {
            std::fs::write(MODEL, br#"{"cells":{}}"#)?;
        }
    } else {
        let mut client = Command::new("/app/bin/cladefs-chaos-client");
        client.arg("orchestrate").args(hosts.iter().map(|h| format!("{h}:9101")));
        if case == "k8s_rolling_churn" {
            client.args(["--zones", "zone-a,zone-b,zone-c"]);
        }
        run(client.args([
            "--suite",
            case,
            "--workers",
            "4",
            "--budget-ms",
            &std::env::var("CHAOS_BUDGET_MS")?,
            "--model-out",
            MODEL,
        ]))?;
    }
    let agents = hosts.iter().map(|h| format!("{h}:9100")).collect::<Vec<_>>().join(",");
    run(Command::new("/app/bin/cladefs-cluster-audit").args([
        "cluster",
        "--s3",
        "http://10.0.0.1:9000",
        "--bucket",
        "cladefs",
        "--model",
        MODEL,
        "--hosts",
        &agents,
        "--check-drain-ms",
        "3000",
    ]))
}

macro_rules! workloads {
    ($fast:literal, $($case:ident),+ $(,)?) => {$(
        #[falsim_test::test(fixture::suite(stringify!($case)).expect("configuring the cluster"))]
        fn $case() -> Result<()> {
            workload(stringify!($case), $fast)
        }
    )+};
}

// Concurrent clients produce a model for the independent post-run audit.
workloads!(
    true,
    k8s_rolling_churn,
    online_sweep,
    full_chaos,
    multi_vm_density,
    concurrent_control,
    same_path_crash,
    discard_resize,
    uffd_commit_vq,
    pressure_reclaim_gc,
);

// The chaos oracle checks each operation against its in-process model.
workloads!(
    false,
    mixed,
    ephemeral,
    memory,
    fencing,
    deep,
    multibucket,
    stream_block,
    import_fuzz,
    storage_chaos,
    uffd_memory,
    fdisk_window,
    hostile_fuzz,
    security_drain,
    crash_emfile,
    fdisk_race,
    tamper_fuzz,
    two_bucket_outage,
    toml_jbod,
    warm_hydrator,
    kms_rotate,
    lifecycle_acl,
);

// The nested VM workloads already signal setup after formatting the disk.
#[falsim_test::test(fixture::suite("vm_crash").expect("configuring the VM host"))]
fn vm_crash() -> Result<()> {
    script("/app/guest/vm_host.sh")
}

#[falsim_test::test(fixture::suite("vm_handover").expect("configuring the VM hosts"))]
fn vm_handover() -> Result<()> {
    script("/app/guest/vm_handover_driver.sh")?;
    if std::path::Path::new("/tmp/handover-received").try_exists()? {
        falsim_test::sdk::probe!("vm_handover_verified");
    }
    Ok(())
}
