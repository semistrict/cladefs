// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context, Result, ensure};
use falsim_test::{ClusterSpecFile, Coverage, DiskFaults, Explore, Suite};
use serde_json::{Value, json};
use std::env;
use std::path::PathBuf;

const CA: &str = include_str!("../../crates/cladefs/tests/peer-tls/ca.crt");
const CERT: &str = include_str!("../../crates/cladefs/tests/peer-tls/peer.crt");
const KEY: &str = include_str!("../../crates/cladefs/tests/peer-tls/peer.key");
const DRIVER: &str = "/bin/cladefs-falsim-test";

fn file(name: &str, contents: &str) -> Value {
    json!({"path": format!("/tmp/{name}"), "contents": contents})
}

fn optional(key: &str) -> Result<Option<String>> {
    match env::var(key) {
        Ok(value) if !value.is_empty() => Ok(Some(value)),
        Ok(_) | Err(env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn setting<T: std::str::FromStr>(key: &str, default: T) -> Result<T> {
    match optional(key)? {
        Some(raw) => raw.parse().map_err(|_| anyhow::anyhow!("invalid {key}={raw:?}")),
        None => Ok(default),
    }
}

fn cluster(case: &str, root: &str, sancov: bool) -> Result<ClusterSpecFile> {
    let vm = case.starts_with("vm_");
    let handover = case == "vm_handover";
    let churn = case == "k8s_rolling_churn";
    let sweep = case == "online_sweep";
    let pressure = case == "pressure_reclaim_gc";
    let two = case == "two_bucket_outage";
    if case == "vm_crash" {
        return Ok(serde_json::from_value(json!({
            "name": "cladefs-explore-vm_crash", "mem_mib": 768, "max_virtual_ms": 20000,
            "sched_fuzz_ppm": 100000, "nodes": [{
                "name": "vm-host", "root": root, "ip": "10.0.0.2", "nested_kvm": true,
                "disk_mib": 512, "disk_mount": "/data",
                "files": [file("vm_host.sh", include_str!("guest/vm_host.sh"))],
                "env": ["VM_ROUNDS=3", "VM_STEPS=24", "VM_VCPUS=2"]
            }]
        }))?);
    }

    let mut nodes = Vec::new();
    let mut protected = vec!["driver", "bucket"];
    let endpoints = [
        "CLADEFSD_BUCKET_1_AWS_ENDPOINT=http://10.0.0.1:9000",
        "CLADEFSD_BUCKET_2_AWS_ENDPOINT=http://10.0.0.4:9000",
    ];
    let bucket = |name: &str, ip: &str, vars: Vec<&str>| {
        json!({
            "name": name, "ip": ip, "role": "service", "root": root,
            "command": ["/bin/sh", "/tmp/bucket.sh"], "env": vars,
            "mem_mib": 128, "disk_mib": 192, "disk_mount": "/data",
            "files": [file("bucket.sh", include_str!("guest/bucket.sh")), file("ca.pem",CA)]
        })
    };
    let mut vars = vec!["S3_FAULTS=1", "S3_NO_SYNC=1"];
    if two {
        protected.push("bucket-b");
        let mut secondary = vars.clone();
        secondary.extend(["BUCKET_IP=10.0.0.4", "BUCKET_NAME=cladefs-b", "BUCKET_ROLE=secondary"]);
        nodes.push(bucket("bucket-b", "10.0.0.4", secondary));
        vars.extend(endpoints);
        vars.push("REMOTE_BUCKET_SPEC=cladefs-b@10.0.0.4:9000");
    }
    match case {
        "online_sweep" => vars.push("BUCKET_STORAGE=14"),
        "tamper_fuzz" => vars.push("BUCKET_AGENT=1"),
        "multibucket" => vars.push("EXTRA_BUCKETS=cladefs-extra"),
        _ => {}
    }
    nodes.push(bucket("bucket", "10.0.0.1", vars));
    let mut hosts = vec![("host-a", "10.0.0.2", "zone-a"), ("host-b", "10.0.0.3", "zone-b")];
    if churn {
        hosts.push(("host-c", "10.0.0.4", "zone-c"));
    }
    for &(name, ip, zone) in &hosts {
        let peers = if churn { "" } else { "10.0.0.2:7000,10.0.0.3:7000" };
        let mut vars = vec![
            format!("NODE_NAME={name}"),
            "CLADEFSD_TOKEN=1".into(),
            format!("CLADEFSD_PEER_ADDRESS={ip}:7000"),
            format!("CLADEFSD_PEERS={peers}"),
            "CLADEFSD_PEER_TLS=/tmp/peer-tls".into(),
        ];
        if churn {
            vars.push(format!("CLADEFSD_ZONE={zone}"));
        }
        if churn || sweep || pressure {
            vars.push("CLADEFS_LIVE_GC=1".into());
        }
        if sweep {
            vars.push("CLADEFSD_EVENTS_POLL_MS=200".into());
        }
        if pressure || matches!(case, "toml_jbod" | "storage_chaos") {
            vars.push("CLADEFSD_USE_TOML=1".into());
        }
        if pressure {
            vars.extend(
                [
                    "DAEMON_MEM_BYTES=16777216",
                    "CLADEFSD_PART_CACHE_BYTES=1048576",
                    "CLADEFS_DISK_PRIVATE_BYTES=8192",
                    "CLADEFS_RSS_SCAN_MS=25",
                    "CLADEFSD_JBOD_CAP_MIB=24",
                ]
                .map(String::from),
            );
        }
        if two {
            vars.extend(endpoints.map(String::from));
            if name == "host-b" {
                vars.extend(
                    [
                        "CLADEFSD_BUCKET=s3://cladefs-b",
                        "AWS_ENDPOINT=http://10.0.0.4:9000",
                        "CLADEFSD_INIT_ENDPOINT=10.0.0.4:9000",
                        "CLADEFSD_INIT_BUCKET=cladefs-b",
                    ]
                    .map(String::from),
                );
            }
        }
        if case == "crash_emfile" {
            vars.push("CLADEFSD_NOFILE=568".into());
        }
        if case == "multibucket" && name == "host-b" {
            vars.push("CLADEFSD_BUCKET=s3://cladefs-extra".into());
        }
        if matches!(case, "multibucket" | "kms_rotate") {
            vars.extend(["CLADEFS_MASTER_KEY_FILE=/data/master.keys",
                "CLADEFS_MASTER_KEY_INIT=0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20"].map(String::from));
        }
        let mut node = json!({
            "name": name, "ip": ip, "role": "service", "root": root,
            "command": ["/bin/sh", "/tmp/host_explore.sh"], "env": vars,
            "mem_mib": if vm {768} else if sancov {384} else {256},
            "disk_mib": if vm {512} else {128}, "disk_mount": "/data", "nested_kvm": vm,
            "files": [file("ca.pem",CA), file("peer-tls/ca.crt",CA), file("peer-tls/peer.crt",CERT),
                file("peer-tls/peer.key",KEY), file("host_explore.sh", include_str!("guest/host_explore.sh"))]
        });
        if name == "host-b" {
            node["clock_skew_ms"] = json!(250);
            node["clock_drift_ppm"] = json!(500);
        }
        nodes.push(node);
    }
    let ips = hosts.iter().map(|h| h.1).collect::<Vec<_>>().join(" ");
    let mut files = vec![file("ca.pem", CA)];
    let driver = if handover {
        files.push(file("vm_handover_driver.sh", include_str!("guest/vm_handover_driver.sh")));
        vec!["VM_ROUNDS=2".into(), "VM_STEPS=12".into(), "VM_VCPUS=2".into()]
    } else {
        if case == "uffd_commit_vq" {
            files.push(file("uffd_commit_vq.sh", include_str!("guest/uffd_commit_vq.sh")));
        }
        let budget = if sweep || churn { 5000 } else { 1500 };
        let mut vars = vec![format!("CHAOS_HOST_IPS={ips}"), format!("CHAOS_BUDGET_MS={budget}")];
        vars.extend([
            "CHAOS_WORKERS=4", "CLADEFS_FALSIM_NO_SANCOV=1",
            "AWS_ACCESS_KEY_ID=cladefstest", "AWS_SECRET_ACCESS_KEY=cladefstestsecret",
            "AWS_REGION=us-east-1", "AWS_DEFAULT_REGION=us-east-1", "AWS_ALLOW_HTTP=true",
            "AWS_ENDPOINT=http://10.0.0.1:9000", "SSL_CERT_FILE=/tmp/ca.pem",
            "CLADEFS_MASTER_KEY=0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20",
        ].map(String::from));
        vars
    };
    nodes.push(json!({"name": "driver", "ip": "10.0.0.10", "root": root, "mem_mib": 128,
        "files": files, "env": driver}));
    // A second fault during a nested VM handover can consume its whole
    // virtual deadline. Keep network faults but leave host kills to the driver.
    let scale = if handover { 2 } else { 1 };
    Ok(serde_json::from_value(json!({
        "name": format!("cladefs-explore-{case}"),
        "mem_mib": 256,
        "max_virtual_ms": if handover { 30_000 } else if churn || sweep { 35_000 } else { 20_000 },
        "network": {
            "latency_us": 500, "jitter_us": 300, "drop_ppm": 500, "duplicate_ppm": 500,
        },
        "sched_fuzz_ppm": 100_000,
        "nodes": nodes,
        "nemesis": {
            "tick_ms": if handover { 250 } else { 120 },
            "partition_prob_ppm": 35_000 / scale,
            "asymmetric_partition_prob_ppm": 15_000 / scale,
            "clog_prob_ppm": 15_000 / scale,
            "heal_prob_ppm": if handover { 500_000 } else { 350_000 },
            "pause_prob_ppm": 30_000 / scale,
            "clock_step_prob_ppm": 15_000 / scale,
            "max_clock_step_ms": 500,
            "clock_drift_prob_ppm": 10_000 / scale,
            "max_clock_drift_ppm": 2_000,
            "crash_prob_ppm": if handover { 0 } else { 30_000 },
            "restart_prob_ppm": 450_000,
            "replace_prob_ppm": if handover { 0 } else { 10_000 },
            "disk_stall_prob_ppm": 15_000 / scale,
            "max_disk_stall_ms": 250,
            "disk_error_prob_ppm": 0,
            "max_disk_error_ms": 250,
            "disk_error_io_ppm": 100_000,
            "max_crashed": if handover { 0 } else { 1 },
            "protect_nodes": protected,
        },
    }))?)
}

fn check(cov: &Coverage, required: &[&str]) -> Result<()> {
    const DAEMON: &[&str] = &[
        "disk_pool_governance_update",
        "fdisk_attach",
        "fdisk_commit",
        "import_ext4_start",
        "stream_auth_ok",
        "upload_fail_fenced",
        "upload_fail_other",
        "wal_recover",
    ];
    ensure!(cov.probes.iter().any(|p| DAEMON.contains(&p.as_str())), "no cladefsd probe reached");
    ensure!(cov.buggify_sites > 0, "no BUGGIFY sites reached");
    for probe in required {
        ensure!(cov.probes.iter().any(|p| p == probe), "missing required probe {probe}");
    }
    Ok(())
}

fn image(value: String) -> Result<String> {
    if value.ends_with(".snapshot") {
        let reference = std::fs::read_to_string(&value)?;
        ensure!(
            reference.trim().starts_with("cladefs-snap://fsnap-"),
            "invalid snapshot in {value}"
        );
        return Ok(reference.trim().to_string());
    }
    Ok(value)
}

pub fn suite(case: &str) -> Result<Suite> {
    let vm = case.starts_with("vm_");
    let root = env::var("FALSIM_ROOTFS").context("set FALSIM_ROOTFS to a prepared guest image")?;
    let sancov = setting("SANCOV", 1)? == 1;
    let mut spec = cluster(case, &image(root)?, sancov)?;
    for node in &mut spec.nodes {
        node.root_hash = optional("FALSIM_ROOT_HASH")?;
        if node.name == "host-b"
            && let Some(other) = optional("FALSIM_HOST_B_ROOTFS")?
        {
            node.root = Some(image(other)?.into());
            node.root_hash = optional("FALSIM_HOST_B_ROOT_HASH")?;
        }
    }
    let mut search = Explore::new(setting("EXPLORE_BRANCHES", 500)?)
        .sample_ms(50)
        .epoch(1_795_651_200)
        .buggify()
        .nemesis()
        .disk_faults(DiskFaults {
            read_latency_us: 20,
            write_latency_us: 50,
            flush_latency_us: 200,
            jitter_us: 50,
            partial_flush_on_crash_ppm: 400_000,
            torn_write_on_crash_ppm: 400_000,
            arm_after_mount: true,
            io_error_ppm: setting("EXPLORE_IO_ERROR_PPM", 0)?,
            ..DiskFaults::default()
        })
        .sanitizer_nodes(
            spec.nodes
                .iter()
                .filter(|n| sancov && (n.name.starts_with("host-") || n.name == "vm-host"))
                .map(|n| &n.name),
        )
        .check_coverage(match case {
            "online_sweep" => |c| {
                check(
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
                )
            },
            "k8s_rolling_churn" => |c| {
                check(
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
                )
            },
            "vm_crash" | "vm_handover" => {
                |c| check(c, &["vm_crash_seed_drawn", "vm_crash_steps_checked"])
            }
            _ => |c| check(c, &[]),
        });
    if case != "vm_crash" {
        search = search.trigger_probes([
            "fdisk_commit",
            "fdisk_reclaim_ran",
            "fdisk_discard",
            "wal_recover",
            "bucket_head_fenced",
            "upload_fail_fenced",
            "peer_wal.failover_entered",
            "peer_wal.recovery_staged",
            "peer_wal.handoff_wait_check",
            "sweep_online_cell_converted",
            "host_lease_reaped",
            "writer_cleanup_deleted",
        ]);
    }
    search = if vm {
        search.warm_until_signal("setup_complete")
    } else {
        search.from_checkpoint().adaptive_edge_pauses(setting("EXPLORE_EDGE_PAUSE_PPM", 1000)?)
    };
    if setting("EXPLORE_RUN_ALL", 1)? == 1 {
        search = search.collect_failures(setting("EXPLORE_MAX_GROUPS", 8)?);
    }
    if setting("EXPLORE_MINIMIZE", 1)? == 1 {
        search =
            search.minimize(32).minimize_budget_ms(setting("EXPLORE_MINIMIZE_BUDGET_MS", 90000)?);
    }
    let budget = setting::<u64>("EXPLORE_BUDGET_S", 90)?;
    if budget > 0 {
        search = search.time_budget_ms(budget.checked_mul(1000).context("budget overflow")?);
    }
    if let Some(dir) = env::var_os("EXPLORE_CORPUS_DIR") {
        let dir = PathBuf::from(dir);
        std::fs::create_dir_all(&dir)?;
        search = search.corpus(dir.join(format!("{case}.json")));
    }
    let artifacts = setting("FALSIM_ARTIFACTS", String::from("target/falsim-artifacts"))?;
    let suite = Suite::new(spec)
        .test_node(if case == "vm_crash" { "vm-host" } else { "driver" }, DRIVER)
        .seed(setting("EXPLORE_SEED", 1)?)
        .max_workers(setting("EXPLORE_JOBS", 1)?)
        .wall_timeout_ms(
            setting::<u64>("EXPLORE_WALL_TIMEOUT_S", 300)?
                .checked_mul(1000)
                .context("timeout overflow")?,
        );
    Ok(suite.explore(search.artifacts(PathBuf::from(artifacts).join(case))))
}
