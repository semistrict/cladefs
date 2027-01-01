// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host discovery and guest execution use the same libtest cases.
mod fixture;

use anyhow::{Context, Result, ensure};
use falsim_test::sim;
use fixture::{Cluster, check};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::process::Command;
use std::time::Duration;

const MODEL: &str = "/tmp/chaos-model.json";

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

fn wait_and_checkpoint() -> Result<Vec<Ipv4Addr>> {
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
    Ok(hosts)
}

fn audit_cluster(hosts: &[Ipv4Addr]) -> Result<()> {
    let agents = hosts.iter().map(|h| format!("{h}:9100")).collect::<Vec<_>>().join(",");
    run(Command::new("cladefs-cluster-audit").args([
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

/// Run the concurrent in-process chaos client followed by an independent cluster audit.
fn chaos_client(suite: &str, extra_args: &[&str]) -> Result<()> {
    let hosts = wait_and_checkpoint()?;
    run(Command::new("cladefs-chaos-client")
        .arg("orchestrate")
        .args(hosts.iter().map(|h| format!("{h}:9101")))
        .args(extra_args)
        .args([
            "--suite",
            suite,
            "--workers",
            "4",
            "--budget-ms",
            &std::env::var("CHAOS_BUDGET_MS")?,
            "--model-out",
            MODEL,
        ]))?;
    audit_cluster(&hosts)
}

/// Run the serial chaos oracle, which verifies each operation against its in-process model.
fn chaos_oracle(suite: &str) -> Result<()> {
    let hosts = wait_and_checkpoint()?;
    run(Command::new("cladefs-falsim-driver")
        .arg("chaos-oracle")
        .args(hosts.iter().map(|h| format!("{h}:9100")))
        .args(["--ops", "36", "--suite", suite, "--budget-ms", "3000"]))
}

// ---------------------------------------------------------------------------
// Concurrent chaos-client + independent cluster audit suites
// ---------------------------------------------------------------------------

#[falsim_test::test(
    Cluster::standard("k8s_rolling_churn")
        .third_host_zones()
        .live_gc()
        .virtual_ms(35_000)
        .budget_ms(5_000)
        .check_coverage(|c| check(
            c,
            &[
                "peer_set_peers",
                "k8s_host_added",
                "k8s_cell_migrated",
                "k8s_ephemeral_migrated",
                "k8s_host_removed",
                "k8s_host_drained",
                "k8s_host_decommissioned",
            ],
        ))
        .suite()
)]
fn k8s_rolling_churn() -> Result<()> {
    chaos_client("k8s_rolling_churn", &["--zones", "zone-a,zone-b,zone-c"])
}

#[falsim_test::test(
    Cluster::standard("online_sweep")
        .bucket_env(&["BUCKET_STORAGE=14"])
        .live_gc()
        .host_env(&["CLADEFSD_EVENTS_POLL_MS=200"])
        .virtual_ms(35_000)
        .budget_ms(5_000)
        .check_coverage(|c| check(
            c,
            &[
                "online_sweep_started_v14",
                "online_sweep_ratcheted",
                "online_sweep_pass_ok",
                "online_sweep_final_done",
                "online_sweep_post_verified",
                "host_lease_pong_sent",
                "sweep_online_done",
            ],
        ))
        .suite()
)]
fn online_sweep() -> Result<()> {
    chaos_client("online_sweep", &[])
}

#[falsim_test::test(Cluster::standard("full_chaos").suite())]
fn full_chaos() -> Result<()> {
    chaos_client("full_chaos", &[])
}

#[falsim_test::test(Cluster::standard("multi_vm_density").suite())]
fn multi_vm_density() -> Result<()> {
    chaos_client("multi_vm_density", &[])
}

#[falsim_test::test(Cluster::standard("concurrent_control").suite())]
fn concurrent_control() -> Result<()> {
    chaos_client("concurrent_control", &[])
}

#[falsim_test::test(Cluster::standard("same_path_crash").suite())]
fn same_path_crash() -> Result<()> {
    chaos_client("same_path_crash", &[])
}

#[falsim_test::test(Cluster::standard("discard_resize").suite())]
fn discard_resize() -> Result<()> {
    chaos_client("discard_resize", &[])
}

#[falsim_test::test(
    Cluster::standard("uffd_commit_vq")
        .check_coverage(|c| check(c, &["uffd_vq_commits", "uffd_vq_faults", "uffd_vq_reclaims"]))
        .suite()
)]
fn uffd_commit_vq() -> Result<()> {
    let hosts = wait_and_checkpoint()?;
    script("/app/guest/uffd_commit_vq.sh")?;
    // UFFD can observe a transient create failure before any cells exist.
    if !std::path::Path::new(MODEL).try_exists()? {
        std::fs::write(MODEL, br#"{"cells":{}}"#)?;
    }
    audit_cluster(&hosts)
}

#[falsim_test::test(
    Cluster::standard("pressure_reclaim_gc")
        .live_gc()
        .toml_jbod()
        .host_env(&[
            "DAEMON_MEM_BYTES=16777216",
            "CLADEFSD_PART_CACHE_BYTES=1048576",
            "CLADEFS_DISK_PRIVATE_BYTES=8192",
            "CLADEFS_RSS_SCAN_MS=25",
            "CLADEFSD_JBOD_CAP_MIB=24",
        ])
        .suite()
)]
fn pressure_reclaim_gc() -> Result<()> {
    chaos_client("pressure_reclaim_gc", &[])
}

// ---------------------------------------------------------------------------
// Chaos-oracle suites
// ---------------------------------------------------------------------------

#[falsim_test::test(Cluster::standard("mixed").suite())]
fn mixed() -> Result<()> {
    chaos_oracle("mixed")
}

#[falsim_test::test(Cluster::standard("ephemeral").suite())]
fn ephemeral() -> Result<()> {
    chaos_oracle("ephemeral")
}

#[falsim_test::test(Cluster::standard("memory").suite())]
fn memory() -> Result<()> {
    chaos_oracle("memory")
}

#[falsim_test::test(Cluster::standard("fencing").suite())]
fn fencing() -> Result<()> {
    chaos_oracle("fencing")
}

#[falsim_test::test(Cluster::standard("deep").suite())]
fn deep() -> Result<()> {
    chaos_oracle("deep")
}

#[falsim_test::test(
    Cluster::standard("multibucket")
        .bucket_env(&["EXTRA_BUCKETS=cladefs-extra"])
        .host_b_env(&["CLADEFSD_BUCKET=s3://cladefs-extra"])
        .master_key_file()
        .suite()
)]
fn multibucket() -> Result<()> {
    chaos_oracle("multibucket")
}

#[falsim_test::test(Cluster::standard("stream_block").suite())]
fn stream_block() -> Result<()> {
    chaos_oracle("stream_block")
}

#[falsim_test::test(Cluster::standard("import_fuzz").suite())]
fn import_fuzz() -> Result<()> {
    chaos_oracle("import_fuzz")
}

#[falsim_test::test(Cluster::standard("storage_chaos").toml_jbod().suite())]
fn storage_chaos() -> Result<()> {
    chaos_oracle("storage_chaos")
}

#[falsim_test::test(Cluster::standard("uffd_memory").suite())]
fn uffd_memory() -> Result<()> {
    chaos_oracle("uffd_memory")
}

#[falsim_test::test(Cluster::standard("fdisk_window").suite())]
fn fdisk_window() -> Result<()> {
    chaos_oracle("fdisk_window")
}

#[falsim_test::test(Cluster::standard("hostile_fuzz").suite())]
fn hostile_fuzz() -> Result<()> {
    chaos_oracle("hostile_fuzz")
}

#[falsim_test::test(Cluster::standard("security_drain").suite())]
fn security_drain() -> Result<()> {
    chaos_oracle("security_drain")
}

#[falsim_test::test(Cluster::standard("crash_emfile").host_env(&["CLADEFSD_NOFILE=568"]).suite())]
fn crash_emfile() -> Result<()> {
    chaos_oracle("crash_emfile")
}

#[falsim_test::test(Cluster::standard("fdisk_race").suite())]
fn fdisk_race() -> Result<()> {
    chaos_oracle("fdisk_race")
}

#[falsim_test::test(Cluster::standard("tamper_fuzz").bucket_env(&["BUCKET_AGENT=1"]).suite())]
fn tamper_fuzz() -> Result<()> {
    chaos_oracle("tamper_fuzz")
}

#[falsim_test::test(Cluster::standard("two_bucket_outage").secondary_bucket().suite())]
fn two_bucket_outage() -> Result<()> {
    chaos_oracle("two_bucket_outage")
}

#[falsim_test::test(Cluster::standard("toml_jbod").toml_jbod().suite())]
fn toml_jbod() -> Result<()> {
    chaos_oracle("toml_jbod")
}

#[falsim_test::test(Cluster::standard("warm_hydrator").suite())]
fn warm_hydrator() -> Result<()> {
    chaos_oracle("warm_hydrator")
}

#[falsim_test::test(Cluster::standard("kms_rotate").master_key_file().suite())]
fn kms_rotate() -> Result<()> {
    chaos_oracle("kms_rotate")
}

#[falsim_test::test(Cluster::standard("lifecycle_acl").suite())]
fn lifecycle_acl() -> Result<()> {
    chaos_oracle("lifecycle_acl")
}

// ---------------------------------------------------------------------------
// Nested-KVM Firecracker VM suites (signal setup_complete after disk format)
// ---------------------------------------------------------------------------

#[falsim_test::test(
    Cluster::vm_host("vm_crash")
        .check_coverage(|c| check(c, &["vm_crash_seed_drawn", "vm_crash_steps_checked"]))
        .suite()
)]
fn vm_crash() -> Result<()> {
    script("/app/guest/vm_host.sh")
}

#[falsim_test::test(
    Cluster::standard("vm_handover")
        .nested_vm_handover()
        .check_coverage(|c| check(
            c,
            &["vm_crash_seed_drawn", "vm_crash_steps_checked", "vm_handover_verified"],
        ))
        .suite()
)]
fn vm_handover() -> Result<()> {
    script("/app/guest/vm_handover_driver.sh")?;
    if std::path::Path::new("/tmp/handover-received").try_exists()? {
        falsim_test::sdk::probe!("vm_handover_verified");
    }
    Ok(())
}
