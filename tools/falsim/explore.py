#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Coverage-guided Falsim exploration of unmodified cladefs, one suite a run.

Boots a Falsim cluster (a bucket node running cladefs-falsim-s3, two cladefsd hosts, a driver)
and explores it with `Cluster.explore(mode="guided")`:
  - `/dev/falsim-cov` BUGGIFY wired into cladefs's `bucket_cell::buggify!()` sites (`--config=falsim-x86_64`)
  - named probes, continuous `probe_max` counters, cross-node pairs and switch features
  - optional LLVM SanCov 8-bit edge counters (`--config=falsim-sancov-x86_64`, `--sancov-nodes`)
  - a nemesis (partitions, heals, pauses, hard crashes and cold restarts)
  - crash-consistent `virtio-blk` disk faults (torn writes, partial flushes on crash)
  - failure recording and lineage minimization

tools/falsim/run_kvm_explore.sh builds everything and runs this once a suite; run by hand, give it
the Falsim binary, its guest kernel and initrd, and the rootfs (flags or FALSIM_* variables), from
the Falsim SDK's environment (--run-once runs one branch and prints its nodes' logs instead):

  uv run --directory "$FALSIM_REPO/sdk/python" python -u tools/falsim/explore.py \\
      --suite full_chaos --time-budget-s 90 --branches 500
"""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import sys
import time
from pathlib import Path

from falsim import Cluster, DiskFaults

REPO_ROOT = Path(__file__).resolve().parents[2]
GUEST_DIR = REPO_ROOT / "tools" / "falsim" / "guest"
PEER_TLS_DIR = REPO_ROOT / "crates" / "cladefs" / "tests" / "peer-tls"

# peer-tls cert is valid Nov 23 2026 .. Oct 30 2126.
EPOCH_NOV_2026 = 1795651200

# The chaos client's suites (cladefs-chaos-client orchestrate): its concurrent in-process driver
# and the bucket audit after it are on for them unless the command line says otherwise.
CHAOS_CLIENT_SUITES = frozenset({
    "concurrent_control",
    "same_path_crash",
    "discard_resize",
    "uffd_commit_vq",
    "full_chaos",
    "multi_vm_density",
    "pressure_reclaim_gc",
    "online_sweep",
})

# The falsim driver's suites (cladefs-falsim-driver chaos-oracle), one operation at a time.
ORACLE_SUITES = (
    "mixed",
    "ephemeral",
    "memory",
    "fencing",
    "deep",
    "multibucket",
    "stream_block",
    "import_fuzz",
    "storage_chaos",
    "uffd_memory",
    "fdisk_window",
    "hostile_fuzz",
    "security_drain",
    "crash_emfile",
    "fdisk_race",
    "tamper_fuzz",
    "two_bucket_outage",
    "toml_jbod",
    "warm_hydrator",
    "kms_rotate",
    "lifecycle_acl",
)


# The suites whose nodes run cladefs's own Firecracker and guest kernel, on nested KVM: from the
# rootfs that holds them (build_rootfs.sh's VM=1).
VM_SUITES = frozenset({"vm_crash", "vm_handover"})


def artifact(flag: str | None, env: str, what: str) -> Path:
    raw = flag or os.environ.get(env)
    if not raw:
        raise SystemExit(f"explore.py: no {what}: pass its flag or set {env}")
    path = Path(raw).expanduser()
    if not path.exists():
        raise SystemExit(f"explore.py: {what} {path} does not exist")
    return path


def parse_sancov_selection(raw: str) -> tuple[str, list[str] | None]:
    spec = raw.strip()
    lower = spec.lower()
    if lower in ("all", "services", "service", "none"):
        return ("services" if lower == "service" else lower, None)
    nodes = [part.strip() for part in spec.split(",") if part.strip()]
    if not nodes:
        raise ValueError(
            f"invalid --sancov-nodes {raw!r}: expected comma-separated node names or 'all'|'services'|'none'"
        )
    return ("all", nodes)


def peer_tls_files() -> dict[str, str]:
    return {
        "/tmp/peer-tls/ca.crt": (PEER_TLS_DIR / "ca.crt").read_text(),
        "/tmp/peer-tls/peer.crt": (PEER_TLS_DIR / "peer.crt").read_text(),
        "/tmp/peer-tls/peer.key": (PEER_TLS_DIR / "peer.key").read_text(),
    }


def guest_script(name: str) -> str:
    return (GUEST_DIR / name).read_text()


def rootfs_from_args(args: argparse.Namespace) -> Path:
    """Checks the artifacts and points the SDK's Cluster at the hypervisor and its guest."""
    falsim_bin = artifact(args.falsim_bin, "FALSIM_BIN", "Falsim binary")
    kernel = artifact(args.kernel, "FALSIM_KERNEL", "guest kernel")
    initrd = artifact(args.initrd, "FALSIM_INITRD", "guest initrd")
    rootfs = artifact(args.rootfs, "FALSIM_ROOTFS", "rootfs image")
    os.environ["FALSIM_BIN"] = str(falsim_bin)
    os.environ["FALSIM_KERNEL"] = str(kernel)
    os.environ["FALSIM_INITRD"] = str(initrd)
    return rootfs


def build_vm_cluster(args: argparse.Namespace, rootfs: Path, **cluster_kwargs) -> Cluster:
    """One node with nested KVM, whose cladefsd serves real 2-vCPU Firecracker VMs that
    cladefs-vm-crash kills (with daemon failures enabled, board #19967). Falsim 6076b651 gives the
    fixed CPU model 43 physical address bits so Firecracker's 512 GiB DAX window fits without
    cpu="host", making recordings portable across CPUs."""
    rounds = args.vm_rounds
    if args.warm_ms is not None:
        raise ValueError(f"--warm-ms: {args.suite}'s branches fork once its disk is formatted, at a signal")
    if args.no_buggify:
        raise ValueError(f"--no-buggify: {args.suite} draws its steps and its kills through BUGGIFY")
    max_virtual_ms = args.max_virtual_ms if args.max_virtual_ms is not None else 20_000
    print(
        f"=== cladefs-explore-{args.suite} (rootfs={rootfs.name}, rounds={rounds}, steps={args.vm_steps}, "
        f"vcpus={args.vm_vcpus}, max_virtual_ms={max_virtual_ms}, mem_mib={args.vm_host_mem_mib}) ==="
    )
    c = Cluster(
        f"cladefs-explore-{args.suite}",
        mem_mib=args.vm_host_mem_mib,
        stop_when="driver",
        max_virtual_ms=max_virtual_ms,
        epoch=EPOCH_NOV_2026,
        **cluster_kwargs,
    )
    c.add_node(
        "vm-host",
        ["/bin/sh", "/tmp/vm_host.sh"],
        ip="10.0.0.2",
        role="driver",
        root=str(rootfs),
        disk_mib=args.vm_host_disk_mib,
        disk_mount="/data",
        nested_kvm=True,
        files={"/tmp/vm_host.sh": guest_script("vm_host.sh")},
        env={
            "VM_ROUNDS": str(rounds),
            "VM_STEPS": str(args.vm_steps),
            "VM_VCPUS": str(args.vm_vcpus),
        },
    )
    return c


def build_vm_handover_cluster(args: argparse.Namespace, rootfs: Path, **cluster_kwargs) -> Cluster:
    """Two nested-KVM cladefsd hosts + S3 bucket + driver: boots real Firecracker VMs on host-a
    and host-b, hands the disk cell over across hosts via CellMove, and checks durability under
    network faults and BUGGIFY."""
    if args.warm_ms is not None:
        raise ValueError(f"--warm-ms: {args.suite}'s branches fork once its disk is formatted, at a signal")
    if args.no_buggify:
        raise ValueError(f"--no-buggify: {args.suite} draws its steps and its kills through BUGGIFY")
    rounds = min(args.vm_rounds, 2) if args.vm_rounds == 3 else args.vm_rounds
    steps = min(args.vm_steps, 12) if args.vm_steps == 24 else args.vm_steps
    max_virtual_ms = max(args.max_virtual_ms or 0, 30_000)
    print(
        f"=== cladefs-explore-{args.suite} (rootfs={rootfs.name}, rounds={rounds}, steps={steps}, "
        f"vcpus={args.vm_vcpus}, max_virtual_ms={max_virtual_ms}, mem_mib={args.vm_host_mem_mib}) ==="
    )
    nemesis = {
        "tick_ms": max(args.tick_ms, 250),
        "partition_prob_ppm": args.partition_ppm // 2,
        "heal_prob_ppm": max(args.heal_ppm, 500_000),
        "pause_prob_ppm": args.pause_ppm // 2,
        "crash_prob_ppm": 0,
        "restart_prob_ppm": args.restart_ppm,
        "max_crashed": 0,
        "protect_nodes": ["driver", "bucket"],
    }
    tls_files = peer_tls_files()
    ca_pem = tls_files["/tmp/peer-tls/ca.crt"]
    c = Cluster(
        f"cladefs-explore-{args.suite}",
        latency_us=500,
        jitter_us=300,
        drop_ppm=args.drop_ppm,
        duplicate_ppm=args.duplicate_ppm,
        mem_mib=256,
        stop_when="driver",
        max_virtual_ms=max_virtual_ms,
        epoch=EPOCH_NOV_2026,
        nemesis=nemesis,
        **cluster_kwargs,
    )
    c.add_node(
        "bucket",
        ["/bin/sh", "/tmp/bucket.sh"],
        ip="10.0.0.1",
        role="service",
        root=str(rootfs),
        mem_mib=args.bucket_mem_mib,
        disk_mib=args.bucket_disk_mib,
        disk_mount="/data",
        files={"/tmp/bucket.sh": guest_script("bucket.sh"), "/tmp/ca.pem": ca_pem},
        env={"S3_FAULTS": "0" if args.no_s3_faults else "1", "S3_NO_SYNC": "1"},
    )
    host_script = guest_script("host_explore.sh")
    for idx, (name, ip, token) in enumerate(
        [("host-a", "10.0.0.2", "1"), ("host-b", "10.0.0.3", "1")]
    ):
        files = dict(tls_files)
        files["/tmp/host_explore.sh"] = host_script
        files["/tmp/ca.pem"] = ca_pem
        c.add_node(
            name,
            ["/bin/sh", "/tmp/host_explore.sh"],
            ip=ip,
            role="service",
            root=str(rootfs),
            mem_mib=args.vm_host_mem_mib,
            disk_mib=args.vm_host_disk_mib,
            disk_mount="/data",
            nested_kvm=True,
            clock_skew_ms=args.clock_skew_ms if idx == 1 else 0,
            clock_drift_ppm=args.clock_drift_ppm if idx == 1 else 0,
            files=files,
            env={
                "NODE_NAME": name,
                "CLADEFSD_TOKEN": token,
                "CLADEFSD_PEER_ADDRESS": f"{ip}:7000",
                "CLADEFSD_PEERS": "10.0.0.2:7000,10.0.0.3:7000",
                "CLADEFSD_PEER_TLS": "/tmp/peer-tls",
            },
        )
    c.add_node(
        "driver",
        ["/bin/sh", "/tmp/vm_handover_driver.sh"],
        ip="10.0.0.10",
        role="driver",
        root=str(rootfs),
        mem_mib=128,
        files={"/tmp/vm_handover_driver.sh": guest_script("vm_handover_driver.sh")},
        env={
            "VM_ROUNDS": str(rounds),
            "VM_STEPS": str(steps),
            "VM_VCPUS": str(args.vm_vcpus),
        },
    )
    return c


def build_cluster(args: argparse.Namespace, rootfs: Path, **cluster_kwargs) -> tuple[Cluster, dict]:
    """The suite's cluster, its nodes added, and where explore() forks its branches, as arguments of
    its. Both modes run this same cluster."""
    if args.suite == "vm_crash":
        # cladefs-vm-crash's buggify::setup_complete().
        return build_vm_cluster(args, rootfs, **cluster_kwargs), {"warm_until_signal": "setup_complete"}
    if args.suite == "vm_handover":
        return build_vm_handover_cluster(args, rootfs, **cluster_kwargs), {
            "warm_until_signal": "setup_complete"
        }

    # Auto-enable topology/runtime flags required by specialized suites so every suite works with
    # just `--suite NAME`.
    multi_bucket = args.multi_bucket or args.suite == "multibucket"
    two_bucket_nodes = args.two_bucket_nodes or args.suite == "two_bucket_outage"
    toml_jbod = args.toml_jbod or args.suite in ("toml_jbod", "storage_chaos")
    kms_file = args.kms_file or args.suite in ("kms_rotate", "multibucket")
    bucket_agent = args.bucket_agent or args.suite == "tamper_fuzz"
    # cladefsd's most_connections() = (nofile - nofile/4) / cell_open_files() (212), so < 284
    # intentionally serves 0 connections; 568 allows 2 connections under tight FD pressure.
    nofile = args.nofile if args.nofile else (568 if args.suite == "crash_emfile" else 0)

    if args.colocate_driver and not args.protect_bucket:
        raise ValueError("--colocate-driver cannot be combined with --no-protect-bucket")

    protect = ["driver"]
    if args.protect_bucket:
        if not args.colocate_driver:
            protect.append("bucket")
        if two_bucket_nodes:
            protect.append("bucket-b")
    nemesis = {
        "tick_ms": args.tick_ms,
        "partition_prob_ppm": args.partition_ppm,
        "heal_prob_ppm": args.heal_ppm,
        "pause_prob_ppm": args.pause_ppm,
        "crash_prob_ppm": args.crash_ppm,
        "restart_prob_ppm": args.restart_ppm,
        "max_crashed": 1,
        "protect_nodes": protect,
    }

    tls_files = peer_tls_files()
    ca_pem = tls_files["/tmp/peer-tls/ca.crt"]
    bucket_script = guest_script("bucket.sh")
    host_script = guest_script("host_explore.sh")
    driver_script = guest_script("driver_explore.sh")

    chaos_client_suite = args.suite in CHAOS_CLIENT_SUITES
    online_sweep = args.suite == "online_sweep"
    s3_faults = not args.no_s3_faults
    fast_driver = chaos_client_suite if args.fast_driver is None else args.fast_driver
    run_audit = chaos_client_suite if args.audit is None else args.audit
    budget_ms = args.budget_ms if args.budget_ms is not None else (5000 if online_sweep else 1500 if fast_driver else 2000)
    max_virtual_ms = args.max_virtual_ms if args.max_virtual_ms is not None else (35_000 if online_sweep else 20_000)
    use_setup_signal = args.warm_ms is None
    fork_at = {"warm_until_signal": "setup_complete"} if use_setup_signal else {"warm_ms": args.warm_ms}
    workers = args.workers if args.workers is not None else 4

    bucket_mem_mib = args.bucket_mem_mib
    bucket_disk_mib = args.bucket_disk_mib
    driver_mem_mib = args.driver_mem_mib if args.driver_mem_mib is not None else (
        max(160, bucket_mem_mib + 32) if args.colocate_driver else 128
    )

    cluster_name = f"cladefs-explore-{args.suite}"
    warm_desc = "signal:setup_complete" if use_setup_signal else f"warm_ms={args.warm_ms}"
    print(
        f"=== {cluster_name} (rootfs={rootfs.name}, ops={args.ops}, {warm_desc}, "
        f"max_virtual_ms={max_virtual_ms}, s3_faults={s3_faults}, fast_driver={fast_driver}, "
        f"colocate_driver={args.colocate_driver}, workers={workers}, budget_ms={budget_ms}, "
        f"clock_skew_ms={args.clock_skew_ms}, drop_ppm={args.drop_ppm}, "
        f"mem_mib=host:{args.host_mem_mib}/bucket:{bucket_mem_mib}/driver:{driver_mem_mib}, "
        f"disk_mib=host:{args.host_disk_mib}/bucket:{bucket_disk_mib}, audit={run_audit}) ==="
    )

    c = Cluster(
        cluster_name,
        latency_us=500,
        jitter_us=300,
        drop_ppm=args.drop_ppm,
        duplicate_ppm=args.duplicate_ppm,
        mem_mib=256,
        stop_when="driver",
        max_virtual_ms=max_virtual_ms,
        epoch=EPOCH_NOV_2026,
        nemesis=nemesis,
        **cluster_kwargs,
    )
    bucket_env: dict[str, str] = {
        "S3_FAULTS": "1" if s3_faults else "0",
        # Skip per-PUT/DELETE ext4 fsyncs when the bucket VM is protected from nemesis crashes;
        # keeps atomic temp+rename on /data/s3 without dirtying extra guest RAM pages.
        "S3_NO_SYNC": "1" if args.protect_bucket else "0",
    }
    if online_sweep:
        bucket_env["BUCKET_STORAGE"] = "14"
    if multi_bucket:
        bucket_env["EXTRA_BUCKETS"] = "cladefs-extra"
    if bucket_agent:
        bucket_env["BUCKET_AGENT"] = "1"
    if two_bucket_nodes:
        bucket_env["REMOTE_BUCKET_SPEC"] = "cladefs-b@10.0.0.4:9000"
        bucket_env["CLADEFSD_BUCKET_1_AWS_ENDPOINT"] = "http://10.0.0.1:9000"
        bucket_env["CLADEFSD_BUCKET_2_AWS_ENDPOINT"] = "http://10.0.0.4:9000"
        c.add_node(
            "bucket-b",
            ["/bin/sh", "/tmp/bucket.sh"],
            ip="10.0.0.4",
            role="service",
            root=str(rootfs),
            mem_mib=bucket_mem_mib,
            disk_mib=bucket_disk_mib,
            disk_mount="/data",
            files={"/tmp/bucket.sh": bucket_script, "/tmp/ca.pem": ca_pem},
            env={
                "BUCKET_IP": "10.0.0.4",
                "BUCKET_NAME": "cladefs-b",
                "BUCKET_ROLE": "secondary",
                "S3_FAULTS": bucket_env["S3_FAULTS"],
                "S3_NO_SYNC": bucket_env["S3_NO_SYNC"],
            },
        )
    if not args.colocate_driver:
        c.add_node(
            "bucket",
            ["/bin/sh", "/tmp/bucket.sh"],
            ip="10.0.0.1",
            role="service",
            root=str(rootfs),
            mem_mib=bucket_mem_mib,
            disk_mib=bucket_disk_mib,
            disk_mount="/data",
            files={"/tmp/bucket.sh": bucket_script, "/tmp/ca.pem": ca_pem},
            env=bucket_env,
        )
    pressure = args.pressure or args.suite == "pressure_reclaim_gc"
    for idx, (name, ip, token) in enumerate(
        [("host-a", "10.0.0.2", "1"), ("host-b", "10.0.0.3", "1")]
    ):
        files = dict(tls_files)
        files["/tmp/host_explore.sh"] = host_script
        files["/tmp/ca.pem"] = ca_pem
        env_map = {
            "NODE_NAME": name,
            "CLADEFSD_TOKEN": token,
            "CLADEFSD_PEER_ADDRESS": f"{ip}:7000",
            "CLADEFSD_PEERS": "10.0.0.2:7000,10.0.0.3:7000",
            "CLADEFSD_PEER_TLS": "/tmp/peer-tls",
        }
        if nofile:
            env_map["CLADEFSD_NOFILE"] = str(nofile)
        if args.live_gc or pressure or online_sweep:
            env_map["CLADEFS_LIVE_GC"] = "1"
        if online_sweep:
            env_map["CLADEFSD_EVENTS_POLL_MS"] = "200"
        if toml_jbod or pressure:
            env_map["CLADEFSD_USE_TOML"] = "1"
        if pressure:
            env_map["DAEMON_MEM_BYTES"] = "16777216"
            env_map["CLADEFSD_PART_CACHE_BYTES"] = "1048576"
            env_map["CLADEFS_DISK_PRIVATE_BYTES"] = "8192"
            env_map["CLADEFS_RSS_SCAN_MS"] = "25"
            env_map["CLADEFSD_JBOD_CAP_MIB"] = "24"
        if two_bucket_nodes:
            env_map["CLADEFSD_BUCKET_1_AWS_ENDPOINT"] = "http://10.0.0.1:9000"
            env_map["CLADEFSD_BUCKET_2_AWS_ENDPOINT"] = "http://10.0.0.4:9000"
            if idx == 1:
                env_map["CLADEFSD_BUCKET"] = "s3://cladefs-b"
                env_map["AWS_ENDPOINT"] = "http://10.0.0.4:9000"
                env_map["CLADEFSD_INIT_ENDPOINT"] = "10.0.0.4:9000"
                env_map["CLADEFSD_INIT_BUCKET"] = "cladefs-b"
        elif multi_bucket and idx == 1:
            env_map["CLADEFSD_BUCKET"] = "s3://cladefs-extra"
        if kms_file:
            env_map["CLADEFS_MASTER_KEY_FILE"] = "/data/master.keys"
            env_map["CLADEFS_MASTER_KEY_INIT"] = (
                "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20"
            )
        c.add_node(
            name,
            ["/bin/sh", "/tmp/host_explore.sh"],
            ip=ip,
            role="service",
            root=str(rootfs),
            mem_mib=args.host_mem_mib,
            disk_mib=args.host_disk_mib,
            disk_mount="/data",
            clock_skew_ms=args.clock_skew_ms if idx == 1 else 0,
            clock_drift_ppm=args.clock_drift_ppm if idx == 1 else 0,
            files=files,
            env=env_map,
        )
    driver_env = {
        "CHAOS_OPS": str(args.ops),
        "CHAOS_SUITE": args.suite,
        "SIGNAL_SETUP_COMPLETE": "1" if use_setup_signal else "0",
    }
    if fast_driver:
        driver_env["FAST_DRIVER"] = "1"
        driver_env["CHAOS_WORKERS"] = str(workers)
        driver_env["CHAOS_BUDGET_MS"] = str(budget_ms)
    elif args.budget_ms is not None:
        driver_env["CHAOS_BUDGET_MS"] = str(budget_ms)
    if run_audit:
        driver_env["RUN_AUDIT"] = "1"
        driver_env["CHAOS_AUDIT_DRAIN_MS"] = str(args.audit_drain_ms)
    if args.colocate_driver:
        colocated_env = dict(bucket_env)
        colocated_env.update(driver_env)
        c.add_node(
            "driver",
            ["/bin/sh", "/tmp/colocated_bucket_driver.sh"],
            ip="10.0.0.1",
            role="driver",
            root=str(rootfs),
            mem_mib=driver_mem_mib,
            disk_mib=bucket_disk_mib,
            disk_mount="/data",
            files={
                "/tmp/bucket.sh": bucket_script,
                "/tmp/driver_explore.sh": driver_script,
                "/tmp/colocated_bucket_driver.sh": guest_script("colocated_bucket_driver.sh"),
                "/tmp/ca.pem": ca_pem,
            },
            env=colocated_env,
        )
    else:
        c.add_node(
            "driver",
            ["/bin/sh", "/tmp/driver_explore.sh"],
            ip="10.0.0.10",
            role="driver",
            root=str(rootfs),
            mem_mib=driver_mem_mib,
            files={"/tmp/driver_explore.sh": driver_script, "/tmp/ca.pem": ca_pem},
            env=driver_env,
        )
    return c, fork_at


def only_ran_out_of_virtual_time(outcome: dict) -> bool:
    """Whether a failed branch failed at nothing but finishing in time. One that also broke an
    assertion, or lost a node, on the way there has that node's reason beside the timeout's."""
    return outcome.get("stop") == "max_virtual_time" and not any(
        reason.startswith("node ") for reason in outcome.get("failure_reasons", [])
    )


# Probes that only cladefsd's own code reaches, one of them in every suite: the driver's, the bucket's
# and the audit's say nothing of whether the daemons are instrumented.
DAEMON_PROBES = frozenset({
    "disk_pool_governance_update",
    "fdisk_attach",
    "fdisk_commit",
    "import_ext4_start",
    "stream_auth_ok",
    "upload_fail_fenced",
    "upload_fail_other",
    "wal_recover",
})


def why_unexplored(report: dict, suite: str, buggify: bool) -> list[str]:
    """Why a report says nothing of cladefs, though no branch of it need have failed."""
    reasons = []
    if not report.get("passed"):
        reasons.append("no branch passed: the cluster never came up, or every branch hung")
    # cladefs's shim (bucket_cell::buggify) does without a coverage region it can't open or whose
    # layout it doesn't know, so branches pass without either when its names aren't Falsim's.
    if DAEMON_PROBES.isdisjoint(report.get("probes", [])):
        reasons.append("cladefsd reached none of its probes: it did not find Falsim's coverage region")
    if buggify and not report.get("buggify_sites"):
        reasons.append("no BUGGIFY site was drawn: there were no faults to inject")
    if suite in VM_SUITES:
        if "vm_crash_seed_drawn" not in report.get("probes", []):
            reasons.append("no branch drew a seed of its own: they all took the same steps")
        if "vm_crash_steps_checked" not in report.get("probes", []):
            reasons.append("no VM checked a step after a crash: each was killed before its first")
    if suite == "online_sweep":
        reached = set(report.get("probes", []))
        required = (
            "online_sweep_started_v14",
            "online_sweep_ratcheted",
            "online_sweep_pass_ok",
            "online_sweep_final_done",
            "online_sweep_post_verified",
            "host_lease_pong_sent",
            "sweep_online_done",
        )
        missing = [probe for probe in required if probe not in reached]
        if missing:
            reasons.append(f"online_sweep missed required probes: {', '.join(missing)}")
    if report.get("aborted_reason"):
        reasons.append(f"Falsim stopped it early: {report['aborted_reason']}")
    return reasons


async def run_explore(args: argparse.Namespace) -> int:
    sancov_filter, sancov_nodes = parse_sancov_selection(args.sancov_nodes)
    c, fork_at = build_cluster(args, rootfs_from_args(args))
    disk_faults = (
        DiskFaults(
            torn_write_on_crash_ppm=args.torn_ppm,
            partial_flush_on_crash_ppm=args.partial_flush_ppm,
            io_error_ppm=args.io_error_ppm,
        )
        if args.disk_faults
        else None
    )
    print(
        f"=== {args.mode} exploration: branches={args.branches}, budget={args.time_budget_s}s, "
        f"jobs={args.jobs}, all={args.run_all}, max_groups={args.max_failure_groups}, "
        f"minimize={args.minimize}, disk_faults={args.disk_faults}, io_error_ppm={args.io_error_ppm}, "
        f"edge_pause_ppm={args.edge_pause_ppm}({args.edge_pause_mode}), "
        f"edge_buckets={args.edge_buckets}, sancov_nodes={args.sancov_nodes} ==="
    )
    sites_from = [str(Path(p).expanduser()) for p in args.sites_from] if args.sites_from else None
    async with c:
        report = await c.explore(
            mode=args.mode,
            branches=args.branches,
            time_budget_ms=args.time_budget_s * 1000 if args.time_budget_s else None,
            sample_ms=args.sample_ms,
            **fork_at,
            seed=args.seed,
            jobs=args.jobs,
            nemesis=not args.no_nemesis,
            buggify=not args.no_buggify,
            disk_faults=disk_faults,
            all=args.run_all,
            max_failure_groups=args.max_failure_groups if args.run_all else None,
            strict_properties=args.strict_properties,
            edge_pause_ppm=args.edge_pause_ppm,
            edge_pause_mode=args.edge_pause_mode,
            record_failure=True,
            record_max_groups=args.record_max_groups,
            minimize=args.minimize,
            minimize_max_trials=args.minimize_max_trials if args.minimize else None,
            minimize_budget_ms=args.minimize_budget_ms if args.minimize else None,
            repro_out=args.repro_out,
            report_html=args.report_html,
            wall_timeout_ms=args.wall_timeout_s * 1000 if args.wall_timeout_s else None,
            sites_from=sites_from,
            edge_buckets=args.edge_buckets,
            sancov=sancov_filter,
            sancov_nodes=sancov_nodes,
        )

    outcomes = report.get("outcomes", [])
    failures = [o for o in outcomes if not o.get("passed", True)]
    timeout_failures = [o for o in failures if only_ran_out_of_virtual_time(o)]
    real_failures = [o for o in failures if not only_ran_out_of_virtual_time(o)]
    report["real_failures_count"] = len(real_failures)  # For run_kvm_explore.sh's summary.

    out_path = (
        Path(args.report_out).expanduser()
        if args.report_out
        else REPO_ROOT / "target" / "falsim-artifacts" / f"explore-{args.suite}-report.json"
    )
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(report, indent=2))
    print(f"\n=== Report saved to {out_path} ===")

    corpus = report.get("corpus", [])
    summary = {
        "name": report.get("name"),
        "mode": report.get("mode"),
        "workers": report.get("workers"),
        "warm_ms": report.get("warm_ms"),
        "warm_until_signal": report.get("warm_until_signal"),
        "boot_ms": report.get("boot_ms"),
        "total_branches": report.get("total_branches"),
        "passed": report.get("passed"),
        "failed": report.get("failed"),
        "real_failures_count": len(real_failures),
        "timeout_failures_count": len(timeout_failures),
        "max_depth": max((o.get("depth", 0) for o in outcomes), default=0),
        "elapsed_ms": report.get("elapsed_ms"),
        "branches_per_sec": round(report.get("branches_per_sec", 0.0), 2),
        "avg_rewind_ms": round(report.get("avg_rewind_ms", 0.0), 2),
        "features": report.get("features"),
        "points": report.get("points"),
        "syscall_features": report.get("syscall_features"),
        "syscalls_dropped": report.get("syscalls_dropped"),
        "corpus_size": report.get("corpus_size"),
        "corpus_with_new_syscalls": sum(1 for entry in corpus if entry.get("new_syscalls")),
        "cross_node_pairs": report.get("cross_node_pairs"),
        "switch_features": report.get("switch_features"),
        "sancov": report.get("sancov", {}),
        "buggify_sites": report.get("buggify_sites", 0),
        "aborted_reason": report.get("aborted_reason"),
        "probes_reached": len(report.get("probes", [])),
        "probes": report.get("probes", []),
        "unreached_probes": report.get("unreached_probes", []),
        "max_probes": report.get("max_probes", {}),
        "failure_groups": report.get("failure_groups", []),
        "recorded_run_id": report.get("recorded_run_id"),
        "real_failures": real_failures[:10],
        "first_failure": report.get("first_failure"),
    }
    print(json.dumps(summary, indent=2))
    unexplored = why_unexplored(report, args.suite, buggify=not args.no_buggify)
    for reason in unexplored:
        print(f"explore.py: {args.suite} did not explore cladefs: {reason}", file=sys.stderr)
    if real_failures or unexplored or (args.fail_on_timeout and timeout_failures):
        return 1
    return 0


# Each node's log files, beside its console, for --run-once.
NODE_LOGS = {
    "bucket": ["/tmp/s3-logs/cladefs-falsim-s3.log"],
    "host": [
        "/tmp/logs/cladefsd.log",
        "/tmp/logs/chaos-agent.log",
        "/tmp/logs/chaos-client.log",
        "/tmp/logs/cladefs-gc.log",
        "/run/vm/firecracker.log",
    ],
    "driver": ["/tmp/chaos-client-orch.log", "/tmp/bucket.log"],
    "vm-host": ["/tmp/logs/cladefsd.log", "/run/vm/firecracker.log"],
}


def node_names(args: argparse.Namespace) -> list[str]:
    if args.suite == "vm_crash":
        return ["vm-host"]
    if args.suite == "vm_handover":
        return ["bucket", "host-a", "host-b", "driver"]
    two_bucket_nodes = args.two_bucket_nodes or args.suite == "two_bucket_outage"
    names = []
    if two_bucket_nodes:
        names.append("bucket-b")
    if not args.colocate_driver:
        names.append("bucket")
    return names + ["host-a", "host-b", "driver"]


async def run_once(args: argparse.Namespace) -> int:
    """One branch, no exploration: steps it a virtual second at a time, saying what each cost in
    wall time, then prints every node's console and log files. For when a suite explores nothing
    or a branch's failure needs its nodes' side of the story."""
    c, _ = build_cluster(
        args,
        rootfs_from_args(args),
        seed=args.seed,
        nemesis_enabled=not args.no_nemesis,
        buggify=not args.no_buggify,
    )
    async with c:
        began = time.monotonic()
        print(f"=== started: {json.dumps(await c.start())}", flush=True)
        print(f"=== boot took {time.monotonic() - began:.1f}s of wall time", flush=True)
        max_ms = args.max_virtual_ms if args.max_virtual_ms is not None else (
            28_000 if args.suite == "online_sweep" else 20_000
        )
        for second in range(1, max_ms // 1000 + 1):
            stepped = time.monotonic()
            state = await c.advance(until_ms=second * 1000)
            nodes = " ".join(
                f"{n['name']}:{n['step']}{'(crashed)' if n.get('crashed') else ''}"
                f"{'(exited %s)' % n.get('exit_code') if n.get('exited') else ''}"
                for n in state.get("nodes", [])
            )
            print(
                f"=== virtual {second}s took {time.monotonic() - stepped:.1f}s of wall time "
                f"(stop={state.get('stop')}, steps {nodes})",
                flush=True,
            )
            # "Paused" is advance() reaching the time it was asked for; anything else ends the run.
            if state.get("stop") not in (None, "Paused"):
                print(f"=== stopped: {json.dumps(state)[:2000]}")
                break
        for name in node_names(args):
            print(f"\n##### {name}: console")
            print("\n".join((await c.logs(name))["lines"])[-6000:])
            kind = next(kind for kind in NODE_LOGS if name.startswith(kind))
            for path in NODE_LOGS[kind]:
                print(f"\n##### {name}: {path}")
                try:
                    print((await c.cat(name, path))[-6000:])
                except Exception as err:  # A log its node never wrote is worth a line, not a stop.
                    print(f"(unreadable: {err})")
    return 0


def parse_args() -> argparse.Namespace:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--suite", choices=sorted(CHAOS_CLIENT_SUITES | VM_SUITES) + list(ORACLE_SUITES), default="full_chaos")
    p.add_argument("--falsim-bin", default=None, help="Falsim binary (default: $FALSIM_BIN)")
    p.add_argument("--kernel", default=None, help="Falsim guest kernel (default: $FALSIM_KERNEL)")
    p.add_argument("--initrd", default=None, help="Falsim guest initrd (default: $FALSIM_INITRD)")
    p.add_argument("--rootfs", default=None, help="cladefs EROFS rootfs (default: $FALSIM_ROOTFS)")
    p.add_argument(
        "--report-out",
        default=None,
        help="JSON report path (default: target/falsim-artifacts/explore-<suite>-report.json)",
    )
    p.add_argument(
        "--edge-buckets",
        choices=["presence", "afl"],
        default="presence",
        help="SanCov edge counter bucketing mode for Cluster.explore() (default: presence)",
    )
    p.add_argument(
        "--sancov-nodes",
        default="none",
        help="Comma-separated node names for SanCov collection, or 'all', 'services', or 'none' (default: none)",
    )
    p.add_argument("--no-s3-faults", action="store_true", help="Run cladefs-falsim-s3 without its injected faults")
    p.add_argument(
        "--fast-driver",
        action=argparse.BooleanOptionalAction,
        default=None,
        help="Drive with the concurrent cladefs-chaos-client (default: on for its suites)",
    )
    p.add_argument(
        "--audit",
        action=argparse.BooleanOptionalAction,
        default=None,
        help="Run cladefs-cluster-audit's invariants after the workload (default: on for the chaos client's suites)",
    )
    p.add_argument("--workers", type=int, default=None)
    p.add_argument("--budget-ms", type=int, default=None)
    p.add_argument("--audit-drain-ms", type=int, default=3000)
    p.add_argument("--host-mem-mib", type=int, default=256)
    p.add_argument("--host-disk-mib", type=int, default=128)
    p.add_argument("--bucket-mem-mib", type=int, default=128)
    p.add_argument("--bucket-disk-mib", type=int, default=192)
    p.add_argument("--driver-mem-mib", type=int, default=None)
    p.add_argument(
        "--colocate-driver",
        action="store_true",
        help="Run the bucket and the driver in one VM on 10.0.0.1 (3 VMs instead of 4)",
    )
    p.add_argument(
        "--fail-on-timeout",
        action="store_true",
        help="Exit non-zero if any branch stops on max_virtual_time (useful for deadlock hunting)",
    )
    p.add_argument("--nofile", type=int, default=0)
    p.add_argument("--vm-rounds", type=int, default=3, help="VMs a branch of a VM suite kills (default: 3)")
    p.add_argument("--vm-steps", type=int, default=24, help="Steps each of them may take first (default: 24)")
    p.add_argument("--vm-vcpus", type=int, default=2, help="vCPUs for inner Firecracker VMs (default: 2)")
    p.add_argument("--vm-host-mem-mib", type=int, default=768)
    p.add_argument("--vm-host-disk-mib", type=int, default=512)
    p.add_argument("--clock-skew-ms", type=int, default=250, help="Clock skew on host-b in ms (default: 250)")
    p.add_argument("--clock-drift-ppm", type=int, default=500, help="Clock drift on host-b in ppm (default: 500)")
    p.add_argument("--drop-ppm", type=int, default=500, help="Virtual switch packet drop rate in ppm (default: 500)")
    p.add_argument("--duplicate-ppm", type=int, default=500, help="Virtual switch packet dup rate in ppm (default: 500)")
    p.add_argument("--edge-pause-ppm", type=int, default=0, help="Deterministic edge pause rate in ppm (default: 0)")
    p.add_argument(
        "--edge-pause-mode",
        choices=["uniform", "adaptive"],
        default="adaptive",
        help="Edge pause selection mode (default: adaptive)",
    )
    p.add_argument("--strict-properties", action="store_true", help="Fail if any `sometimes` property is never hit")
    p.add_argument(
        "--sites-from",
        action="append",
        default=[],
        help="Host binary built with Falsim SDK sites to report unreached_probes (repeatable)",
    )
    p.add_argument("--bucket-agent", action="store_true")
    p.add_argument("--two-bucket-nodes", action="store_true")
    p.add_argument(
        "--live-gc",
        action="store_true",
        help="Run concurrent cladefs-gc --lease 2 sweeps on host-a and host-b during chaos",
    )
    p.add_argument("--toml-jbod", action="store_true")
    p.add_argument(
        "--pressure",
        action="store_true",
        help="Tighten daemon RAM (16 MiB), part cache (1 MiB), disk-private cap (8 KiB), JBOD (24 MiB), and enable live GC",
    )
    p.add_argument("--mode", choices=["guided", "flat"], default="guided")
    p.add_argument(
        "--run-once",
        action="store_true",
        help="Run one branch without exploring, then print every node's console and logs",
    )
    p.add_argument("--ops", type=int, default=36)
    p.add_argument("--branches", type=int, default=500)
    p.add_argument("--time-budget-s", type=int, default=90)
    p.add_argument("--warm-ms", type=int, default=None)
    p.add_argument("--max-virtual-ms", type=int, default=None)
    p.add_argument("--sample-ms", type=int, default=50)
    p.add_argument("--seed", type=int, default=1)
    p.add_argument("--jobs", type=int, default=4)
    p.add_argument("--tick-ms", type=int, default=120)
    p.add_argument("--partition-ppm", type=int, default=45_000)
    p.add_argument("--heal-ppm", type=int, default=350_000)
    p.add_argument("--pause-ppm", type=int, default=30_000)
    p.add_argument("--crash-ppm", type=int, default=30_000)
    p.add_argument("--restart-ppm", type=int, default=450_000)
    p.add_argument("--torn-ppm", type=int, default=400_000)
    p.add_argument("--partial-flush-ppm", type=int, default=400_000)
    p.add_argument("--io-error-ppm", type=int, default=0)
    p.add_argument("--no-nemesis", action="store_true")
    p.add_argument("--no-buggify", action="store_true")
    p.add_argument("--no-disk-faults", dest="disk_faults", action="store_false", default=True)
    p.add_argument("--no-protect-bucket", dest="protect_bucket", action="store_false", default=True)
    p.add_argument("--multi-bucket", action="store_true")
    p.add_argument("--kms-file", action="store_true")
    p.add_argument(
        "--minimize",
        action="store_true",
        help="Minimize recorded failure lineages within --minimize-budget-ms / --minimize-max-trials",
    )
    p.add_argument("--minimize-budget-ms", type=int, default=90_000)
    p.add_argument("--minimize-max-trials", type=int, default=32)
    p.add_argument("--repro-out", default=None, help="Directory/path for standalone reproducer bundle")
    p.add_argument("--report-html", default=None, help="Path for Falsim HTML exploration report")
    p.add_argument("--wall-timeout-s", type=int, default=35)
    p.add_argument(
        "--run-all",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="Keep exploring after the first failure up to --max-failure-groups (default: on)",
    )
    p.add_argument("--max-failure-groups", type=int, default=8)
    p.add_argument("--record-max-groups", type=int, default=4)
    return p.parse_args()


def main() -> None:
    args = parse_args()
    sys.exit(asyncio.run(run_once(args) if args.run_once else run_explore(args)))


if __name__ == "__main__":
    main()
