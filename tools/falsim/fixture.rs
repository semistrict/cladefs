// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context, Result, ensure};
use falsim_test::{ClusterSpecFile, Coverage, DiskFaults, Explore, Suite};
use serde_json::json;
use std::env;
use std::path::PathBuf;

const GUEST_PATH: &str = "PATH=/app/bin:/bin:/falsim/tools:/falsim/tools/bin";

const MASTER_KEY_FILE_ENV: &[&str] = &[
    "CLADEFS_MASTER_KEY_FILE=/data/master.keys",
    "CLADEFS_MASTER_KEY_INIT=0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20",
];

const TWO_BUCKET_ENDPOINTS: &[&str] = &[
    "CLADEFSD_BUCKET_1_AWS_ENDPOINT=http://10.0.0.1:9000",
    "CLADEFSD_BUCKET_2_AWS_ENDPOINT=http://10.0.0.4:9000",
];

const TRIGGER_PROBES: &[&str] = &[
    "fdisk_commit",
    "fdisk_reclaim_ran",
    "fdisk_discard",
    "wal_recover",
    "bucket_head_fenced",
    "upload_fail_fenced",
    "peer_wal.peer_attached",
    "peer_wal.ack_via_peer",
    "peer_wal.failover_entered",
    "peer_wal.recovery_staged",
    "peer_wal.recovery_with_own_extents",
    "peer_wal.waited_for_room",
    "peer_wal.sent_after_waiting_for_room",
    "peer_wal.handoff_wait_check",
    "sweep_online_cell_converted",
    "host_lease_reaped",
    "writer_cleanup_deleted",
    "s3_express_put",
    "s3_express_directory_list",
    "s3_express_directory_put",
    "ebpf_ext4_punch_hole",
    "ebpf_kvm_tdp_map_during_mmu_inval",
    "ebpf_uffd_during_kvm_pf",
    "ebpf_uffd_wp_during_kvm_pf",
    "ebpf_madv_dontneed_vs_uffd",
];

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

pub fn check(cov: &Coverage, required: &[&str]) -> Result<()> {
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

#[derive(Clone, Copy)]
enum Topology {
    Standard,
    SingleVmHost,
}

/// Composable Falsim cluster fixture declared directly on each test function.
pub struct Cluster {
    name: &'static str,
    topology: Topology,
    third_host_zones: bool,
    secondary_bucket: bool,
    nested_vm_handover: bool,
    s3_express_bucket: Option<&'static str>,
    host_disk_mib: Option<u64>,
    bucket_disk_mib: Option<u64>,
    virtual_ms: u64,
    budget_ms: u64,
    bucket_env: Vec<&'static str>,
    host_env: Vec<&'static str>,
    host_b_env: Vec<&'static str>,
    coverage_check: fn(&Coverage) -> Result<()>,
}

impl Cluster {
    /// Two cladefsd hosts (`host-a`, `host-b`), a primary S3 `bucket`, and a `driver` node.
    pub fn standard(name: &'static str) -> Self {
        Self {
            name,
            topology: Topology::Standard,
            third_host_zones: false,
            secondary_bucket: false,
            nested_vm_handover: false,
            s3_express_bucket: None,
            host_disk_mib: None,
            bucket_disk_mib: None,
            // Multi-host clusters default to Peer WAL, whose clean SIGTERM drain may wait out
            // `DRAIN_ORPHAN_GRACE` (2 s) + orphan tail uploads under S3 faults on both hosts.
            virtual_ms: 30_000,
            budget_ms: 1_500,
            bucket_env: Vec::new(),
            host_env: Vec::new(),
            host_b_env: Vec::new(),
            coverage_check: |c| check(c, &[]),
        }
    }

    /// Single nested-KVM `vm-host` running cladefsd on a local bucket directory plus Firecracker.
    pub fn vm_host(name: &'static str) -> Self {
        Self { topology: Topology::SingleVmHost, ..Self::standard(name) }
    }

    /// Add `host-c`, enable per-host zone labels, and start with empty static peers.
    pub fn third_host_zones(mut self) -> Self {
        self.third_host_zones = true;
        self
    }

    /// Add an independent secondary S3 `bucket-b` (`10.0.0.4`) and point `host-b` to it.
    pub fn secondary_bucket(mut self) -> Self {
        self.secondary_bucket = true;
        self
    }

    /// Enable nested KVM on `host-a`/`host-b` with larger RAM/disk and handover-tuned nemesis.
    pub fn nested_vm_handover(mut self) -> Self {
        self.nested_vm_handover = true;
        self.virtual_ms = 30_000;
        self
    }

    /// Use an S3 Express One Zone directory bucket name (e.g. `cladefs--use1-az4--x-s3`) across
    /// the S3 node, all `cladefsd` hosts, and the cluster auditor.
    pub fn s3_express_bucket(mut self, bucket: &'static str) -> Self {
        self.s3_express_bucket = Some(bucket);
        self
    }

    pub fn host_disk_mib(mut self, mib: u64) -> Self {
        self.host_disk_mib = Some(mib);
        self
    }

    pub fn bucket_disk_mib(mut self, mib: u64) -> Self {
        self.bucket_disk_mib = Some(mib);
        self
    }

    pub fn live_gc(self) -> Self {
        self.host_env(&["CLADEFS_LIVE_GC=1"])
    }

    pub fn toml_jbod(self) -> Self {
        self.host_env(&["CLADEFSD_USE_TOML=1"])
    }

    pub fn master_key_file(self) -> Self {
        self.host_env(MASTER_KEY_FILE_ENV)
    }

    pub fn bucket_env(mut self, vars: &[&'static str]) -> Self {
        self.bucket_env.extend_from_slice(vars);
        self
    }

    pub fn host_env(mut self, vars: &[&'static str]) -> Self {
        self.host_env.extend_from_slice(vars);
        self
    }

    pub fn host_b_env(mut self, vars: &[&'static str]) -> Self {
        self.host_b_env.extend_from_slice(vars);
        self
    }

    pub fn virtual_ms(mut self, ms: u64) -> Self {
        self.virtual_ms = ms;
        self
    }

    pub fn budget_ms(mut self, ms: u64) -> Self {
        self.budget_ms = ms;
        self
    }

    pub fn check_coverage(mut self, check_fn: fn(&Coverage) -> Result<()>) -> Self {
        self.coverage_check = check_fn;
        self
    }

    fn build_spec(&self, root: &str, sancov: bool) -> Result<ClusterSpecFile> {
        if matches!(self.topology, Topology::SingleVmHost) {
            return Ok(serde_json::from_value(json!({
                "name": format!("cladefs-explore-{}", self.name),
                "mem_mib": 768,
                "max_virtual_ms": self.virtual_ms,
                "sched_fuzz_ppm": 100_000,
                "nodes": [{
                    "name": "vm-host",
                    "root": root,
                    "ip": "10.0.0.2",
                    "nested_kvm": true,
                    "disk_mib": 512,
                    "disk_mount": "/data",
                    "env": [GUEST_PATH, "VM_ROUNDS=3", "VM_STEPS=24", "VM_VCPUS=2"],
                }]
            }))?);
        }

        let mut nodes = Vec::new();
        let mut protected = vec!["driver", "bucket"];
        let bucket_disk_mib = self.bucket_disk_mib.unwrap_or(192);
        let bucket = |name: &str, ip: &str, vars: Vec<String>| {
            json!({
                "name": name, "ip": ip, "role": "service", "root": root,
                "command": ["/bin/sh", "/app/guest/bucket.sh"], "env": vars,
                "mem_mib": 128, "disk_mib": bucket_disk_mib, "disk_mount": "/data",
            })
        };

        let mut bucket_vars: Vec<String> =
            [GUEST_PATH, "S3_FAULTS=1", "S3_NO_SYNC=1"].into_iter().map(String::from).collect();
        if self.secondary_bucket {
            protected.push("bucket-b");
            let mut secondary = bucket_vars.clone();
            secondary.extend(
                ["BUCKET_IP=10.0.0.4", "BUCKET_NAME=cladefs-b", "BUCKET_ROLE=secondary"]
                    .map(String::from),
            );
            nodes.push(bucket("bucket-b", "10.0.0.4", secondary));
            bucket_vars.extend(TWO_BUCKET_ENDPOINTS.iter().copied().map(String::from));
            bucket_vars.push("REMOTE_BUCKET_SPEC=cladefs-b@10.0.0.4:9000".into());
        }
        if let Some(express_bucket) = self.s3_express_bucket {
            bucket_vars.push(format!("BUCKET_NAME={express_bucket}"));
        }
        bucket_vars.extend(self.bucket_env.iter().copied().map(String::from));
        nodes.push(bucket("bucket", "10.0.0.1", bucket_vars));

        let mut hosts = vec![("host-a", "10.0.0.2", "zone-a"), ("host-b", "10.0.0.3", "zone-b")];
        if self.third_host_zones {
            hosts.push(("host-c", "10.0.0.4", "zone-c"));
        }
        let vm = self.nested_vm_handover;
        for &(name, ip, zone) in &hosts {
            let peers = if self.third_host_zones { "" } else { "10.0.0.2:7000,10.0.0.3:7000" };
            let mut vars = vec![
                GUEST_PATH.into(),
                format!("NODE_NAME={name}"),
                "CLADEFSD_TOKEN=1".into(),
                format!("CLADEFSD_PEER_ADDRESS={ip}:7000"),
                format!("CLADEFSD_PEERS={peers}"),
                "CLADEFSD_PEER_TLS=/app/peer-tls".into(),
            ];
            if self.third_host_zones {
                vars.push(format!("CLADEFSD_ZONE={zone}"));
            }
            if let Some(express_bucket) = self.s3_express_bucket {
                vars.push(format!("CLADEFSD_BUCKET=s3://{express_bucket}"));
                vars.push(format!("CLADEFSD_INIT_BUCKET={express_bucket}"));
            }
            vars.extend(self.host_env.iter().copied().map(String::from));
            if self.secondary_bucket {
                vars.extend(TWO_BUCKET_ENDPOINTS.iter().copied().map(String::from));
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
            if name == "host-b" {
                vars.extend(self.host_b_env.iter().copied().map(String::from));
            }
            let host_disk_mib = self.host_disk_mib.unwrap_or(if vm { 512 } else { 128 });
            let mut node = json!({
                "name": name, "ip": ip, "role": "service", "root": root,
                "command": ["/bin/sh", "/app/guest/host_explore.sh"], "env": vars,
                "mem_mib": if vm { 768 } else if sancov { 384 } else { 256 },
                "disk_mib": host_disk_mib,
                "disk_mount": "/data",
                "nested_kvm": vm,
            });
            if name == "host-b" {
                node["clock_skew_ms"] = json!(250);
                node["clock_drift_ppm"] = json!(500);
            }
            nodes.push(node);
        }

        let ips = hosts.iter().map(|h| h.1).collect::<Vec<_>>().join(" ");
        let driver = if vm {
            vec![GUEST_PATH.into(), "VM_ROUNDS=2".into(), "VM_STEPS=12".into(), "VM_VCPUS=2".into()]
        } else {
            let mut vars = vec![
                GUEST_PATH.into(),
                format!("CHAOS_HOST_IPS={ips}"),
                format!("CHAOS_BUDGET_MS={}", self.budget_ms),
            ];
            if let Some(express_bucket) = self.s3_express_bucket {
                vars.push(format!("CHAOS_AUDIT_BUCKET={express_bucket}"));
            }
            vars.push(format!("EXPLORE_IO_ERROR_PPM={}", setting("EXPLORE_IO_ERROR_PPM", 0)?));
            vars.extend(
                [
                    "CHAOS_WORKERS=4",
                    "CLADEFS_FALSIM_NO_SANCOV=1",
                    "AWS_ACCESS_KEY_ID=cladefstest",
                    "AWS_SECRET_ACCESS_KEY=cladefstestsecret",
                    "AWS_REGION=us-east-1",
                    "AWS_DEFAULT_REGION=us-east-1",
                    "AWS_ALLOW_HTTP=true",
                    "AWS_ENDPOINT=http://10.0.0.1:9000",
                    "SSL_CERT_FILE=/app/peer-tls/ca.crt",
                    "CLADEFS_MASTER_KEY=0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20",
                ]
                .map(String::from),
            );
            vars
        };
        nodes.push(json!({
            "name": "driver", "ip": "10.0.0.10", "root": root, "mem_mib": 128, "env": driver,
        }));

        // A second fault during a nested VM handover can consume its whole
        // virtual deadline. Keep network faults but leave host kills to the driver.
        let scale = if vm { 2 } else { 1 };
        Ok(serde_json::from_value(json!({
            "name": format!("cladefs-explore-{}", self.name),
            "mem_mib": 256,
            "max_virtual_ms": self.virtual_ms,
            "network": {
                "latency_us": 500, "jitter_us": 300, "drop_ppm": 500, "duplicate_ppm": 500,
            },
            "sched_fuzz_ppm": 100_000,
            "nodes": nodes,
            "nemesis": {
                "tick_ms": if vm { 250 } else { 120 },
                "partition_prob_ppm": 35_000 / scale,
                "asymmetric_partition_prob_ppm": 15_000 / scale,
                "clog_prob_ppm": 15_000 / scale,
                "heal_prob_ppm": if vm { 500_000 } else { 350_000 },
                "pause_prob_ppm": 30_000 / scale,
                "clock_step_prob_ppm": 15_000 / scale,
                "max_clock_step_ms": 500,
                "clock_drift_prob_ppm": 10_000 / scale,
                "max_clock_drift_ppm": 2_000,
                "crash_prob_ppm": if vm { 0 } else { 30_000 },
                "restart_prob_ppm": 450_000,
                "replace_prob_ppm": if vm { 0 } else { 10_000 },
                "disk_stall_prob_ppm": 15_000 / scale,
                "max_disk_stall_ms": 250,
                "disk_error_prob_ppm": 0,
                "max_disk_error_ms": 250,
                "disk_error_io_ppm": 100_000,
                "max_crashed": if vm { 0 } else { 1 },
                "protect_nodes": protected,
            },
        }))?)
    }

    pub fn suite(self) -> Suite {
        self.try_suite().expect("configuring the Falsim cluster")
    }

    fn try_suite(self) -> Result<Suite> {
        let single_vm = matches!(self.topology, Topology::SingleVmHost);
        let vm = single_vm || self.nested_vm_handover;
        let root =
            env::var("FALSIM_ROOTFS").context("set FALSIM_ROOTFS to a prepared guest image")?;
        let sancov = setting("SANCOV", 1)? == 1;
        let mut spec = self.build_spec(&image(root)?, sancov)?;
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
            // A partition may outlast the virtual deadline. Keep the raw outcome,
            // and require a completed test plus the suite's coverage assertions.
            .allow_virtual_timeouts()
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
            .check_coverage(self.coverage_check);
        if !single_vm {
            search = search.trigger_probes(TRIGGER_PROBES.iter().copied());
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
            search = search
                .minimize(32)
                .minimize_budget_ms(setting("EXPLORE_MINIMIZE_BUDGET_MS", 90000)?);
        }
        let budget = setting::<u64>("EXPLORE_BUDGET_S", 90)?;
        if budget > 0 {
            search = search.time_budget_ms(budget.checked_mul(1000).context("budget overflow")?);
        }
        if let Some(dir) = env::var_os("EXPLORE_CORPUS_DIR") {
            let dir = PathBuf::from(dir);
            std::fs::create_dir_all(&dir)?;
            search = search.corpus(dir.join(format!("{}.json", self.name)));
        }
        let artifacts = setting("FALSIM_ARTIFACTS", String::from("target/falsim-artifacts"))?;
        let ebpf_nodes: Vec<String> = if setting("EXPLORE_EBPF", 1)? == 1 {
            spec.nodes
                .iter()
                .filter(|n| n.name.starts_with("host-") || n.name == "vm-host")
                .map(|n| n.name.clone())
                .collect()
        } else {
            Vec::new()
        };
        let mut suite = Suite::new(spec)
            .runtime_dir(
                env::var("FALSIM_RUNTIME_DIR")
                    .context("set FALSIM_RUNTIME_DIR to the built application tree")?,
            )
            .test_node(if single_vm { "vm-host" } else { "driver" })
            .seed(setting("EXPLORE_SEED", 1)?)
            .max_workers(setting("EXPLORE_JOBS", 1)?)
            .wall_timeout_ms(
                setting::<u64>("EXPLORE_WALL_TIMEOUT_S", 300)?
                    .checked_mul(1000)
                    .context("timeout overflow")?,
            );
        if !ebpf_nodes.is_empty() {
            let detectors = crate::ebpf::host_detectors(!single_vm);
            for node in ebpf_nodes {
                for spec in &detectors {
                    suite = suite.node_ebpf(node.clone(), spec.clone());
                }
            }
        }
        Ok(suite.explore(search.artifacts(PathBuf::from(artifacts).join(self.name))))
    }
}
