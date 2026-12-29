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
  - a nemesis (symmetric/asymmetric partitions, heals, interface clogging, pauses, dynamic clock
    steps/drift, hard crashes and cold restarts)
  - crash-consistent `virtio-blk` disk faults (torn writes, partial flushes on crash, latency/jitter)
  - failure recording and lineage minimization

tools/falsim/run_kvm_explore.sh builds everything and runs this once a suite; run by hand, either:
  - on Hotbed's managed L0 KVM runner (no local `/dev/kvm`, no Falsim SDK required):
      python3 -u tools/falsim/explore.py --backend hotbed --rootfs cladefs-snap://fsnap-... \\
          --suite full_chaos --time-budget-s 90 --branches 500
  - or locally against a Falsim binary, guest kernel, initrd and rootfs:
      uv run --directory "$FALSIM_REPO/sdk/python" python -u tools/falsim/explore.py \\
          --suite full_chaos --time-budget-s 90 --branches 500
"""

from __future__ import annotations

import argparse
import asyncio
import http.client
import json
import os
import struct
import sys
import time
import urllib.parse
from pathlib import Path
from typing import Any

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
    "k8s_rolling_churn",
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


def resolve_backend(args: argparse.Namespace) -> str:
    """Resolves execution backend ('hotbed' vs 'local')."""
    choice = (args.backend or os.environ.get("FALSIM_BACKEND") or "auto").strip().lower()
    if choice in ("hotbed", "local"):
        return choice
    if choice != "auto":
        raise SystemExit(f"explore.py: invalid --backend {choice!r} (expected auto, hotbed, or local)")
    hotbed_url = args.hotbed_url or os.environ.get("HOTBED_FALSIM_URL")
    raw_rootfs = args.rootfs or os.environ.get("FALSIM_ROOTFS") or ""
    if hotbed_url or raw_rootfs.startswith("cladefs-snap://") or raw_rootfs.endswith((".snapshot", ".snapshot.json")):
        return "hotbed"
    return "local"


def _resolve_rootfs_ref(
    raw: str, root_hash: str | None, backend: str, flag_name: str
) -> tuple[str, str | None, str]:
    """Resolves a rootfs path, `.snapshot`/`.snapshot.json` file, or URI to `(ref, hash, label)`."""
    if raw.startswith(("cladefs-snap://", "nbd+unix://")):
        if backend == "local" and raw.startswith("cladefs-snap://"):
            raise SystemExit(
                f"explore.py: {flag_name} {raw} is a CladeFS snapshot ref and requires --backend hotbed"
            )
        return raw, root_hash, raw

    path = Path(raw).expanduser()
    if not path.exists():
        raise SystemExit(f"explore.py: {flag_name} {path} does not exist")

    if path.name.endswith(".snapshot.json"):
        meta = json.loads(path.read_text(encoding="utf-8"))
        ref = str(meta.get("root_ref") or "").strip()
        if not ref:
            raise SystemExit(f"explore.py: {path} has no root_ref field")
        if not root_hash and meta.get("root_hash"):
            root_hash = str(meta["root_hash"]).strip()
        if backend == "local" and ref.startswith("cladefs-snap://"):
            raise SystemExit(
                f"explore.py: {path} references {ref} which requires --backend hotbed"
            )
        return ref, root_hash, f"{path.name}({ref})"

    if path.suffix == ".snapshot":
        ref = path.read_text(encoding="utf-8").strip()
        if not ref:
            raise SystemExit(f"explore.py: {path} is empty")
        sibling_meta = Path(f"{path}.json")
        if not root_hash and sibling_meta.is_file():
            try:
                meta = json.loads(sibling_meta.read_text(encoding="utf-8"))
                if isinstance(meta, dict) and meta.get("root_hash"):
                    root_hash = str(meta["root_hash"]).strip()
            except Exception as exc:
                raise SystemExit(f"explore.py: invalid snapshot metadata {sibling_meta}: {exc}") from exc
        if backend == "local" and ref.startswith("cladefs-snap://"):
            raise SystemExit(
                f"explore.py: {path} references {ref} which requires --backend hotbed"
            )
        return ref, root_hash, f"{path.name}({ref})"

    return str(path), root_hash, path.name


def resolve_rootfs(args: argparse.Namespace, backend: str) -> tuple[str, str | None, str]:
    """Resolves `--rootfs` / `$FALSIM_ROOTFS` to `(root_ref, root_hash, display_name)`.

    Accepts a direct `cladefs-snap://...` or `nbd+unix://...` URI, a `.snapshot` / `.snapshot.json`
    file emitted by `build_rootfs.sh` (`ROOTFS_TARGET=hotbed`), or a local rootfs path.
    """
    raw = args.rootfs or os.environ.get("FALSIM_ROOTFS")
    if not raw:
        raise SystemExit("explore.py: no rootfs: pass --rootfs or set FALSIM_ROOTFS")
    root_hash = args.root_hash or os.environ.get("FALSIM_ROOT_HASH") or None
    return _resolve_rootfs_ref(raw, root_hash, backend, "rootfs")


def resolve_host_b_rootfs(
    args: argparse.Namespace, backend: str
) -> tuple[str | None, str | None, str | None]:
    """Resolves optional `--host-b-rootfs` / `$FALSIM_HOST_B_ROOTFS` for mixed-version clusters."""
    raw = args.host_b_rootfs or os.environ.get("FALSIM_HOST_B_ROOTFS")
    if not raw:
        return None, None, None
    root_hash = args.host_b_root_hash or os.environ.get("FALSIM_HOST_B_ROOT_HASH") or None
    return _resolve_rootfs_ref(raw, root_hash, backend, "--host-b-rootfs")


def extract_probe_sites_from_elf(path: Path) -> list[str]:
    """Extracts unique sorted Falsim probe names (kind == 1) from an ELF64 `falsim_sites` section."""
    data = path.read_bytes()
    if len(data) < 64 or data[:4] != b"\x7fELF":
        raise SystemExit(f"explore.py: --sites-from {path} is not an ELF binary")
    ei_class, ei_data = data[4], data[5]
    if ei_class != 2 or ei_data not in (1, 2):
        raise SystemExit(f"explore.py: --sites-from {path} must be a 64-bit ELF binary")
    endian = "<" if ei_data == 1 else ">"
    e_shoff, = struct.unpack_from(f"{endian}Q", data, 40)
    e_shentsize, e_shnum, e_shstrndx = struct.unpack_from(f"{endian}HHH", data, 58)
    if e_shoff == 0 or e_shnum == 0 or e_shentsize < 64 or e_shstrndx >= e_shnum:
        return []

    def section_hdr(idx: int) -> tuple[int, int, int]:
        off = e_shoff + idx * e_shentsize
        if off + 64 > len(data):
            raise SystemExit(f"explore.py: truncated ELF section header in {path}")
        sh_name, = struct.unpack_from(f"{endian}I", data, off)
        sh_offset, sh_size = struct.unpack_from(f"{endian}QQ", data, off + 24)
        return sh_name, sh_offset, sh_size

    _, shstr_off, shstr_size = section_hdr(e_shstrndx)
    shstr = data[shstr_off : shstr_off + shstr_size]

    probes: set[str] = set()
    for idx in range(e_shnum):
        sh_name, sh_offset, sh_size = section_hdr(idx)
        end = shstr.find(b"\x00", sh_name)
        name_bytes = shstr[sh_name : end if end != -1 else len(shstr)]
        if name_bytes != b"falsim_sites":
            continue
        sec = data[sh_offset : sh_offset + sh_size]
        pos = 0
        while pos < len(sec):
            nul = sec.find(b"\x00", pos)
            if nul == -1:
                break
            rec = sec[pos:nul]
            pos = nul + 1
            if len(rec) >= 2 and rec[0] == 1:
                probes.add(rec[1:].decode("utf-8", errors="replace"))
    return sorted(probes)


def parse_override_artifact(raw: str | None, label: str) -> dict[str, str] | None:
    """Parses a Hotbed ManagedArtifact override from JSON or `URL#SHA256` shorthand."""
    if not raw:
        return None
    text = raw.strip()
    if not text:
        return None
    if text.startswith("{"):
        try:
            obj = json.loads(text)
        except Exception as exc:
            raise SystemExit(f"explore.py: invalid JSON for {label}: {exc}") from exc
        if not isinstance(obj, dict) or not str(obj.get("sha256", "")).strip():
            raise SystemExit(f"explore.py: {label} JSON must include non-empty 'sha256'")
        return {str(k): str(v) for k, v in obj.items() if v is not None}
    if "#" not in text:
        raise SystemExit(f"explore.py: {label} must be JSON or URL#SHA256 (got {raw!r})")
    url, sha = text.rsplit("#", 1)
    url = url.strip()
    sha = sha.strip().lower()
    if not url or len(sha) != 64 or any(c not in "0123456789abcdef" for c in sha):
        raise SystemExit(f"explore.py: {label} requires a valid URL and 64-hex SHA-256 (got {raw!r})")
    return {"url": url, "sha256": sha}


def _node_spec(
    name: str,
    command: list[str],
    *,
    ip: str,
    role: str,
    root: str,
    root_hash: str | None = None,
    mem_mib: int | None = None,
    disk_mib: int | None = None,
    disk_mount: str | None = None,
    nested_kvm: bool = False,
    clock_skew_ms: int = 0,
    clock_drift_ppm: int = 0,
    files: dict[str, str] | None = None,
    env: dict[str, str] | None = None,
) -> dict[str, Any]:
    node: dict[str, Any] = {
        "name": name,
        "ip": ip,
        "role": role,
        "root": root,
        "command": list(command),
        "env": [f"{k}={v}" for k, v in sorted((env or {}).items())],
        "files": [{"path": p, "contents": c} for p, c in sorted((files or {}).items())],
    }
    if root_hash:
        node["root_hash"] = root_hash
    if mem_mib is not None:
        node["mem_mib"] = mem_mib
    if disk_mib is not None:
        node["disk_mib"] = disk_mib
    if disk_mount is not None:
        node["disk_mount"] = disk_mount
    if nested_kvm:
        node["nested_kvm"] = True
    if clock_skew_ms:
        node["clock_skew_ms"] = clock_skew_ms
    if clock_drift_ppm:
        node["clock_drift_ppm"] = clock_drift_ppm
    return node


def parse_sancov_selection(raw: str) -> tuple[str, list[str] | None]:
    spec = raw.strip()
    lower = spec.lower()
    if lower in ("all", "services", "service", "hosts", "none"):
        return ("services" if lower == "service" else lower, None)
    nodes = [part.strip() for part in spec.split(",") if part.strip()]
    if not nodes:
        raise ValueError(
            f"invalid --sancov-nodes {raw!r}: expected comma-separated node names or 'all'|'services'|'hosts'|'none'"
        )
    return ("all", nodes)


def resolve_sancov_selection(raw: str, spec: dict[str, Any]) -> tuple[str, list[str] | None]:
    """Resolves `--sancov-nodes` against a built cluster spec (`hosts` selects only cladefsd host VMs)."""
    sancov_filter, sancov_nodes = parse_sancov_selection(raw)
    if sancov_filter == "hosts":
        host_names = [
            node["name"]
            for node in spec.get("nodes", [])
            if node.get("name") == "vm-host" or str(node.get("name", "")).startswith("host-")
        ]
        if not host_names:
            return ("services", None)
        return ("all", host_names)
    return (sancov_filter, sancov_nodes)


def peer_tls_files() -> dict[str, str]:
    return {
        "/tmp/peer-tls/ca.crt": (PEER_TLS_DIR / "ca.crt").read_text(),
        "/tmp/peer-tls/peer.crt": (PEER_TLS_DIR / "peer.crt").read_text(),
        "/tmp/peer-tls/peer.key": (PEER_TLS_DIR / "peer.key").read_text(),
    }


def guest_script(name: str) -> str:
    return (GUEST_DIR / name).read_text()


def configure_local_env(args: argparse.Namespace) -> None:
    """Checks local Falsim artifacts and points the SDK's Cluster at the hypervisor and its guest."""
    falsim_bin = artifact(args.falsim_bin, "FALSIM_BIN", "Falsim binary")
    kernel = artifact(args.kernel, "FALSIM_KERNEL", "guest kernel")
    initrd = artifact(args.initrd, "FALSIM_INITRD", "guest initrd")
    os.environ["FALSIM_BIN"] = str(falsim_bin)
    os.environ["FALSIM_KERNEL"] = str(kernel)
    os.environ["FALSIM_INITRD"] = str(initrd)


def build_vm_cluster_spec(
    args: argparse.Namespace,
    root_ref: str,
    root_hash: str | None = None,
    root_label: str | None = None,
) -> dict[str, Any]:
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
        f"=== cladefs-explore-{args.suite} (rootfs={root_label or root_ref}, rounds={rounds}, "
        f"steps={args.vm_steps}, vcpus={args.vm_vcpus}, max_virtual_ms={max_virtual_ms}, "
        f"mem_mib={args.vm_host_mem_mib}) ==="
    )
    spec: dict[str, Any] = {
        "name": f"cladefs-explore-{args.suite}",
        "mem_mib": args.vm_host_mem_mib,
        "stop_when": "driver",
        "max_virtual_ms": max_virtual_ms,
        "network": {},
        "nodes": [
            _node_spec(
                "vm-host",
                ["/bin/sh", "/tmp/vm_host.sh"],
                ip="10.0.0.2",
                role="driver",
                root=root_ref,
                root_hash=root_hash,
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
        ],
    }
    if args.sched_fuzz_ppm > 0:
        spec["sched_fuzz_ppm"] = args.sched_fuzz_ppm
    return spec


def build_vm_handover_cluster_spec(
    args: argparse.Namespace,
    root_ref: str,
    root_hash: str | None = None,
    root_label: str | None = None,
    host_b_root_ref: str | None = None,
    host_b_root_hash: str | None = None,
) -> dict[str, Any]:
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
        f"=== cladefs-explore-{args.suite} (rootfs={root_label or root_ref}, rounds={rounds}, "
        f"steps={steps}, vcpus={args.vm_vcpus}, max_virtual_ms={max_virtual_ms}, "
        f"mem_mib={args.vm_host_mem_mib}) ==="
    )
    nemesis = {
        "tick_ms": max(args.tick_ms, 250),
        "partition_prob_ppm": args.partition_ppm // 2,
        "asymmetric_partition_prob_ppm": args.asymmetric_partition_ppm // 2,
        "clog_prob_ppm": args.clog_ppm // 2,
        "heal_prob_ppm": max(args.heal_ppm, 500_000),
        "pause_prob_ppm": args.pause_ppm // 2,
        "clock_step_prob_ppm": args.clock_step_ppm // 2,
        "max_clock_step_ms": args.max_clock_step_ms,
        "clock_drift_prob_ppm": args.clock_drift_change_ppm // 2,
        "max_clock_drift_ppm": args.max_clock_drift_ppm,
        "crash_prob_ppm": 0,
        "restart_prob_ppm": args.restart_ppm,
        "replace_prob_ppm": 0,
        "disk_stall_prob_ppm": args.disk_stall_ppm // 2,
        "max_disk_stall_ms": args.max_disk_stall_ms,
        "disk_error_prob_ppm": 0,
        "max_disk_error_ms": args.max_disk_error_ms,
        "disk_error_io_ppm": args.disk_error_io_ppm,
        "max_crashed": 0,
        "protect_nodes": ["driver", "bucket"],
    }
    tls_files = peer_tls_files()
    ca_pem = tls_files["/tmp/peer-tls/ca.crt"]
    nodes: list[dict[str, Any]] = [
        _node_spec(
            "bucket",
            ["/bin/sh", "/tmp/bucket.sh"],
            ip="10.0.0.1",
            role="service",
            root=root_ref,
            root_hash=root_hash,
            mem_mib=args.bucket_mem_mib,
            disk_mib=args.bucket_disk_mib,
            disk_mount="/data",
            files={"/tmp/bucket.sh": guest_script("bucket.sh"), "/tmp/ca.pem": ca_pem},
            env={"S3_FAULTS": "0" if args.no_s3_faults else "1", "S3_NO_SYNC": "1"},
        )
    ]
    host_script = guest_script("host_explore.sh")
    for idx, (name, ip, token) in enumerate(
        [("host-a", "10.0.0.2", "1"), ("host-b", "10.0.0.3", "1")]
    ):
        files = dict(tls_files)
        files["/tmp/host_explore.sh"] = host_script
        files["/tmp/ca.pem"] = ca_pem
        nodes.append(
            _node_spec(
                name,
                ["/bin/sh", "/tmp/host_explore.sh"],
                ip=ip,
                role="service",
                root=host_b_root_ref if (idx == 1 and host_b_root_ref) else root_ref,
                root_hash=host_b_root_hash if (idx == 1 and host_b_root_ref) else root_hash,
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
        )
    nodes.append(
        _node_spec(
            "driver",
            ["/bin/sh", "/tmp/vm_handover_driver.sh"],
            ip="10.0.0.10",
            role="driver",
            root=root_ref,
            root_hash=root_hash,
            mem_mib=128,
            files={"/tmp/vm_handover_driver.sh": guest_script("vm_handover_driver.sh")},
            env={
                "VM_ROUNDS": str(rounds),
                "VM_STEPS": str(steps),
                "VM_VCPUS": str(args.vm_vcpus),
            },
        )
    )
    spec: dict[str, Any] = {
        "name": f"cladefs-explore-{args.suite}",
        "mem_mib": 256,
        "stop_when": "driver",
        "max_virtual_ms": max_virtual_ms,
        "network": {
            "latency_us": 500,
            "jitter_us": 300,
            "drop_ppm": args.drop_ppm,
            "duplicate_ppm": args.duplicate_ppm,
        },
        "nemesis": nemesis,
        "nodes": nodes,
    }
    if args.sched_fuzz_ppm > 0:
        spec["sched_fuzz_ppm"] = args.sched_fuzz_ppm
    return spec


def build_cluster_spec(
    args: argparse.Namespace,
    root_ref: str,
    root_hash: str | None = None,
    root_label: str | None = None,
    host_b_root_ref: str | None = None,
    host_b_root_hash: str | None = None,
) -> tuple[dict[str, Any], dict[str, Any]]:
    """Declarative `ClusterSpecFile` dict for the suite and where exploration forks its branches.

    Shared verbatim by both the Hotbed L0 bridge and the local Falsim SDK backend so the two paths
    can never drift.
    """
    if args.suite == "vm_crash":
        # cladefs-vm-crash's buggify::setup_complete().
        return build_vm_cluster_spec(args, root_ref, root_hash, root_label), {
            "warm_until_signal": "setup_complete"
        }
    if args.suite == "vm_handover":
        return (
            build_vm_handover_cluster_spec(
                args,
                root_ref,
                root_hash,
                root_label,
                host_b_root_ref=host_b_root_ref,
                host_b_root_hash=host_b_root_hash,
            ),
            {"warm_until_signal": "setup_complete"},
        )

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
        "asymmetric_partition_prob_ppm": args.asymmetric_partition_ppm,
        "clog_prob_ppm": args.clog_ppm,
        "heal_prob_ppm": args.heal_ppm,
        "pause_prob_ppm": args.pause_ppm,
        "clock_step_prob_ppm": args.clock_step_ppm,
        "max_clock_step_ms": args.max_clock_step_ms,
        "clock_drift_prob_ppm": args.clock_drift_change_ppm,
        "max_clock_drift_ppm": args.max_clock_drift_ppm,
        "crash_prob_ppm": args.crash_ppm,
        "restart_prob_ppm": args.restart_ppm,
        "replace_prob_ppm": args.replace_ppm,
        "disk_stall_prob_ppm": args.disk_stall_ppm,
        "max_disk_stall_ms": args.max_disk_stall_ms,
        "disk_error_prob_ppm": args.disk_error_ppm,
        "max_disk_error_ms": args.max_disk_error_ms,
        "disk_error_io_ppm": args.disk_error_io_ppm,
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
    k8s_rolling_churn = args.suite == "k8s_rolling_churn"
    s3_faults = not args.no_s3_faults
    fast_driver = chaos_client_suite if args.fast_driver is None else args.fast_driver
    run_audit = chaos_client_suite if args.audit is None else args.audit
    budget_ms = (
        args.budget_ms
        if args.budget_ms is not None
        else (5000 if (online_sweep or k8s_rolling_churn) else 1500 if fast_driver else 2000)
    )
    max_virtual_ms = (
        args.max_virtual_ms
        if args.max_virtual_ms is not None
        else (35_000 if (online_sweep or k8s_rolling_churn) else 20_000)
    )
    use_setup_signal = args.warm_ms is None
    fork_at: dict[str, Any] = (
        {"warm_until_signal": "setup_complete"} if use_setup_signal else {"warm_ms": args.warm_ms}
    )
    workers = args.workers if args.workers is not None else 4

    host_mem_mib = (
        args.host_mem_mib
        if args.host_mem_mib is not None
        else (384 if args.sancov_nodes.strip().lower() != "none" else 256)
    )
    bucket_mem_mib = args.bucket_mem_mib
    bucket_disk_mib = args.bucket_disk_mib
    driver_mem_mib = (
        args.driver_mem_mib
        if args.driver_mem_mib is not None
        else (max(160, bucket_mem_mib + 32) if args.colocate_driver else 128)
    )

    cluster_name = f"cladefs-explore-{args.suite}"
    warm_desc = "signal:setup_complete" if use_setup_signal else f"warm_ms={args.warm_ms}"
    print(
        f"=== {cluster_name} (rootfs={root_label or root_ref}, ops={args.ops}, {warm_desc}, "
        f"max_virtual_ms={max_virtual_ms}, s3_faults={s3_faults}, fast_driver={fast_driver}, "
        f"colocate_driver={args.colocate_driver}, workers={workers}, budget_ms={budget_ms}, "
        f"clock_skew_ms={args.clock_skew_ms}, drop_ppm={args.drop_ppm}, "
        f"mem_mib=host:{host_mem_mib}/bucket:{bucket_mem_mib}/driver:{driver_mem_mib}, "
        f"disk_mib=host:{args.host_disk_mib}/bucket:{bucket_disk_mib}, audit={run_audit}) ==="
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

    nodes: list[dict[str, Any]] = []
    if two_bucket_nodes:
        bucket_env["REMOTE_BUCKET_SPEC"] = "cladefs-b@10.0.0.4:9000"
        bucket_env["CLADEFSD_BUCKET_1_AWS_ENDPOINT"] = "http://10.0.0.1:9000"
        bucket_env["CLADEFSD_BUCKET_2_AWS_ENDPOINT"] = "http://10.0.0.4:9000"
        nodes.append(
            _node_spec(
                "bucket-b",
                ["/bin/sh", "/tmp/bucket.sh"],
                ip="10.0.0.4",
                role="service",
                root=root_ref,
                root_hash=root_hash,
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
        )
    if not args.colocate_driver:
        nodes.append(
            _node_spec(
                "bucket",
                ["/bin/sh", "/tmp/bucket.sh"],
                ip="10.0.0.1",
                role="service",
                root=root_ref,
                root_hash=root_hash,
                mem_mib=bucket_mem_mib,
                disk_mib=bucket_disk_mib,
                disk_mount="/data",
                files={"/tmp/bucket.sh": bucket_script, "/tmp/ca.pem": ca_pem},
                env=bucket_env,
            )
        )
    pressure = args.pressure or args.suite == "pressure_reclaim_gc"
    host_defs = [
        ("host-a", "10.0.0.2", "1", "zone-a"),
        ("host-b", "10.0.0.3", "1", "zone-b"),
    ]
    if k8s_rolling_churn:
        host_defs.append(("host-c", "10.0.0.5" if two_bucket_nodes else "10.0.0.4", "1", "zone-c"))
    static_peers = "" if k8s_rolling_churn else ",".join(f"{ip}:7000" for _, ip, _, _ in host_defs)
    for idx, (name, ip, token, zone) in enumerate(host_defs):
        files = dict(tls_files)
        files["/tmp/host_explore.sh"] = host_script
        files["/tmp/ca.pem"] = ca_pem
        env_map = {
            "NODE_NAME": name,
            "CLADEFSD_TOKEN": token,
            "CLADEFSD_PEER_ADDRESS": f"{ip}:7000",
            "CLADEFSD_PEERS": static_peers,
            "CLADEFSD_PEER_TLS": "/tmp/peer-tls",
        }
        if k8s_rolling_churn:
            env_map["CLADEFSD_ZONE"] = zone
        if nofile:
            env_map["CLADEFSD_NOFILE"] = str(nofile)
        if args.live_gc or pressure or online_sweep or k8s_rolling_churn:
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
        nodes.append(
            _node_spec(
                name,
                ["/bin/sh", "/tmp/host_explore.sh"],
                ip=ip,
                role="service",
                root=host_b_root_ref if (idx == 1 and host_b_root_ref) else root_ref,
                root_hash=host_b_root_hash if (idx == 1 and host_b_root_ref) else root_hash,
                mem_mib=host_mem_mib,
                disk_mib=args.host_disk_mib,
                disk_mount="/data",
                clock_skew_ms=args.clock_skew_ms if idx == 1 else 0,
                clock_drift_ppm=args.clock_drift_ppm if idx == 1 else 0,
                files=files,
                env=env_map,
            )
        )
    driver_env = {
        "CHAOS_OPS": str(args.ops),
        "CHAOS_SUITE": args.suite,
        "SIGNAL_SETUP_COMPLETE": "1" if use_setup_signal else "0",
        "CHAOS_HOST_IPS": " ".join(ip for _, ip, _, _ in host_defs),
    }
    if k8s_rolling_churn:
        driver_env["CHAOS_ZONES"] = ",".join(zone for _, _, _, zone in host_defs)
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
        nodes.append(
            _node_spec(
                "driver",
                ["/bin/sh", "/tmp/colocated_bucket_driver.sh"],
                ip="10.0.0.1",
                role="driver",
                root=root_ref,
                root_hash=root_hash,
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
        )
    else:
        nodes.append(
            _node_spec(
                "driver",
                ["/bin/sh", "/tmp/driver_explore.sh"],
                ip="10.0.0.10",
                role="driver",
                root=root_ref,
                root_hash=root_hash,
                mem_mib=driver_mem_mib,
                files={"/tmp/driver_explore.sh": driver_script, "/tmp/ca.pem": ca_pem},
                env=driver_env,
            )
        )
    spec: dict[str, Any] = {
        "name": cluster_name,
        "mem_mib": 256,
        "stop_when": "driver",
        "max_virtual_ms": max_virtual_ms,
        "network": {
            "latency_us": 500,
            "jitter_us": 300,
            "drop_ppm": args.drop_ppm,
            "duplicate_ppm": args.duplicate_ppm,
        },
        "nemesis": nemesis,
        "nodes": nodes,
    }
    if args.sched_fuzz_ppm > 0:
        spec["sched_fuzz_ppm"] = args.sched_fuzz_ppm
    return spec, fork_at


def cluster_from_spec(spec: dict[str, Any], **cluster_kwargs: Any) -> Any:
    """Instantiates a local Falsim SDK `Cluster` from a declarative `ClusterSpecFile` dict."""
    from falsim import Cluster

    net = spec.get("network") or {}
    kwargs: dict[str, Any] = {
        "mem_mib": spec.get("mem_mib", 256),
        "stop_when": spec.get("stop_when", "driver"),
        "max_virtual_ms": spec.get("max_virtual_ms"),
        "epoch": EPOCH_NOV_2026,
    }
    for net_key in ("latency_us", "jitter_us", "drop_ppm", "duplicate_ppm"):
        if net_key in net and net[net_key] is not None:
            kwargs[net_key] = net[net_key]
    if spec.get("nemesis") is not None:
        kwargs["nemesis"] = spec["nemesis"]
    if spec.get("sched_fuzz_ppm"):
        kwargs["sched_fuzz_ppm"] = int(spec["sched_fuzz_ppm"])
    kwargs.update(cluster_kwargs)

    c = Cluster(spec["name"], **kwargs)
    for node in spec["nodes"]:
        env_dict = {}
        for item in node.get("env", []):
            k, _, v = item.partition("=")
            env_dict[k] = v
        files_dict = {f["path"]: f["contents"] for f in node.get("files", [])}
        node_kwargs: dict[str, Any] = {
            "ip": node.get("ip"),
            "role": node.get("role", "service"),
            "root": node["root"],
            "files": files_dict,
            "env": env_dict,
        }
        for opt_key in ("mem_mib", "disk_mib", "disk_mount", "nested_kvm", "clock_skew_ms", "clock_drift_ppm"):
            if opt_key in node and node[opt_key] is not None:
                node_kwargs[opt_key] = node[opt_key]
        c.add_node(node["name"], node["command"], **node_kwargs)
    return c


def build_explore_options(
    args: argparse.Namespace,
    fork_at: dict[str, Any],
    sancov_filter: str,
    sancov_nodes: list[str] | None,
    trigger_probes: list[str] | None = None,
) -> dict[str, Any]:
    """Builds the `options` JSON object for Hotbed's `POST $HOTBED_FALSIM_URL/explore`."""
    opts: dict[str, Any] = {
        "mode": args.mode,
        "branches": args.branches,
        "sample_ms": args.sample_ms,
        "edge_buckets": args.edge_buckets,
        "sancov": sancov_filter,
        "seed": args.seed,
        "jobs": args.jobs,
        "epoch": EPOCH_NOV_2026,
        "nemesis_enabled": not args.no_nemesis,
        "buggify": not args.no_buggify,
        "all": args.run_all,
        "strict_properties": args.strict_properties,
        "edge_pause_ppm": args.edge_pause_ppm,
        "edge_pause_mode": args.edge_pause_mode,
        "record_failure": True,
        "record_max_groups": args.record_max_groups,
        "minimize": args.minimize,
    }
    opts.update(fork_at)
    if args.sched_fuzz_ppm > 0:
        opts["sched_fuzz_ppm"] = args.sched_fuzz_ppm
    if trigger_probes:
        opts["trigger_probes"] = list(trigger_probes)
    if args.time_budget_s:
        opts["time_budget_ms"] = args.time_budget_s * 1000
    if sancov_nodes:
        opts["sancov_nodes"] = sancov_nodes
    if args.disk_faults:
        df: dict[str, Any] = {
            "read_latency_us": args.disk_read_latency_us,
            "write_latency_us": args.disk_write_latency_us,
            "flush_latency_us": args.disk_flush_latency_us,
            "jitter_us": args.disk_jitter_us,
            "torn_write_on_crash_ppm": args.torn_ppm,
            "partial_flush_on_crash_ppm": args.partial_flush_ppm,
            "io_error_ppm": args.io_error_ppm,
        }
        if args.disk_arm_after_mount:
            df["arm_after_mount"] = True
        if args.disk_fail_writes_only:
            df["fail_writes_only"] = True
        opts["disk_faults"] = df
    if args.run_all:
        opts["max_failure_groups"] = args.max_failure_groups
    if args.minimize:
        opts["minimize_max_trials"] = args.minimize_max_trials
        opts["minimize_budget_ms"] = args.minimize_budget_ms
    if args.wall_timeout_s:
        opts["wall_timeout_ms"] = args.wall_timeout_s * 1000
    return opts


def _build_override_payload(args: argparse.Namespace) -> dict[str, Any] | None:
    falsim_ov = parse_override_artifact(
        args.override_falsim or os.environ.get("FALSIM_OVERRIDE_FALSIM"), "--override-falsim"
    )
    kernel_ov = parse_override_artifact(
        args.override_kernel or os.environ.get("FALSIM_OVERRIDE_KERNEL"), "--override-kernel"
    )
    initrd_ov = parse_override_artifact(
        args.override_initrd or os.environ.get("FALSIM_OVERRIDE_INITRD"), "--override-initrd"
    )
    ov: dict[str, Any] = {}
    if falsim_ov:
        ov["falsim"] = falsim_ov
    if kernel_ov:
        ov["kernel"] = kernel_ov
    if initrd_ov:
        ov["initrd"] = initrd_ov
    return ov or None


def _open_http(url: str, timeout_s: float | None) -> tuple[http.client.HTTPConnection, str]:
    parsed = urllib.parse.urlsplit(url)
    if parsed.scheme not in ("http", "https") or not parsed.hostname:
        raise RuntimeError(f"invalid URL: {url!r}")
    if parsed.scheme == "https":
        conn: http.client.HTTPConnection = http.client.HTTPSConnection(
            parsed.hostname, parsed.port or 443, timeout=timeout_s
        )
    else:
        conn = http.client.HTTPConnection(
            parsed.hostname, parsed.port or 80, timeout=timeout_s
        )
    path = parsed.path or "/"
    if parsed.query:
        path = f"{path}?{parsed.query}"
    return conn, path


def _emit_hotbed_progress(status: str, percent: int | None = None) -> None:
    url = os.environ.get("HOTBED_PROGRESS_URL")
    if not url:
        return
    body_obj: dict[str, Any] = {"status": status}
    if percent is not None:
        body_obj["percent"] = max(0, min(100, int(percent)))
    body = json.dumps(body_obj).encode("utf-8")
    try:
        conn, path = _open_http(url, timeout_s=2.0)
        try:
            conn.request(
                "POST",
                path,
                body=body,
                headers={"Content-Type": "application/json", "Content-Length": str(len(body))},
            )
            conn.getresponse().read()
        finally:
            conn.close()
    except Exception:
        # Progress updates are purely advisory; never fail exploration if telemetry drops.
        pass


def _download_bridge_artifact(bridge_url: str, run_id: str, name: str, dest: Path, timeout_s: int = 300) -> None:
    url = f"{bridge_url.rstrip('/')}/runs/{urllib.parse.quote(run_id, safe='')}/artifacts/{urllib.parse.quote(name, safe='')}"
    conn, path = _open_http(url, timeout_s=timeout_s)
    try:
        conn.request("GET", path)
        resp = conn.getresponse()
        data = resp.read()
        if resp.status < 200 or resp.status >= 300:
            raise RuntimeError(
                f"download artifact {name} for run {run_id} failed (HTTP {resp.status}): "
                f"{data.decode('utf-8', errors='replace').strip()}"
            )
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(data)
    finally:
        conn.close()


def _stream_hotbed_bridge(
    bridge_url: str,
    endpoint: str,
    payload: dict[str, Any],
    suite: str,
    budget_s: int | None,
) -> tuple[str, dict[str, Any], dict[str, str]]:
    """POSTs to `$HOTBED_FALSIM_URL/{explore|run}` and streams NDJSON until `result` or `error`."""
    url = f"{bridge_url.rstrip('/')}/{endpoint.lstrip('/')}"
    body = json.dumps(payload, separators=(",", ":")).encode("utf-8")
    conn, path = _open_http(url, timeout_s=None)
    try:
        conn.request(
            "POST",
            path,
            body=body,
            headers={
                "Content-Type": "application/json",
                "Content-Length": str(len(body)),
            },
        )
        resp = conn.getresponse()
        if resp.status < 200 or resp.status >= 300:
            err_body = resp.read().decode("utf-8", errors="replace").strip()
            try:
                err_json = json.loads(err_body)
                if isinstance(err_json, dict) and err_json.get("error"):
                    err_body = str(err_json["error"])
            except Exception:
                pass
            raise RuntimeError(f"Hotbed Falsim /{endpoint} failed (HTTP {resp.status}): {err_body}")

        run_id = ""
        last_log_t = 0.0
        while True:
            raw_line = resp.readline()
            if not raw_line:
                break
            line = raw_line.decode("utf-8", errors="replace").strip()
            if not line:
                continue
            event = json.loads(line)
            ev_type = event.get("type")
            if ev_type == "started":
                run_id = str(event.get("run_id") or "")
                shards = event.get("shards") or []
                placement = ", ".join(
                    f"shard#{s.get('shard', 0)}@{s.get('node', '?')}" for s in shards
                )
                print(
                    f"=== Hotbed L0 run {run_id} started ({placement or 'scheduled'}) ===",
                    flush=True,
                )
                _emit_hotbed_progress(f"falsim {suite}: started ({run_id})", 0)
            elif ev_type == "progress":
                now = time.monotonic()
                branches = event.get("branches", 0)
                passed = event.get("passed", 0)
                failed = event.get("failed", 0)
                bps = float(event.get("branches_per_sec", 0.0) or 0.0)
                features = event.get("features", 0)
                elapsed_ms = int(event.get("elapsed_ms", 0) or 0)
                status_text = event.get("status") or "running"
                if now - last_log_t >= 10.0:
                    last_log_t = now
                    print(
                        f"  [L0 {run_id}] branches={branches} passed={passed} failed={failed} "
                        f"bps={bps:.2f} features={features} elapsed={elapsed_ms/1000:.1f}s ({status_text})",
                        flush=True,
                    )
                    pct = None
                    if budget_s and budget_s > 0:
                        pct = min(99, int((elapsed_ms / (budget_s * 1000)) * 100))
                    _emit_hotbed_progress(
                        f"falsim {suite}: {branches} branches ({bps:.1f}/s, {features} feat)",
                        pct,
                    )
            elif ev_type == "result":
                res_run_id = str(event.get("run_id") or run_id)
                report = event.get("report")
                if not isinstance(report, dict):
                    raise RuntimeError(f"Hotbed Falsim /{endpoint} returned non-object report: {report!r}")
                artifacts = {str(k): str(v) for k, v in (event.get("artifacts") or {}).items()}
                _emit_hotbed_progress(f"falsim {suite}: completed ({res_run_id})", 100)
                return res_run_id, report, artifacts
            elif ev_type == "error":
                err_run_id = str(event.get("run_id") or run_id)
                code = event.get("code") or "failed"
                msg = event.get("message") or "unknown error"
                raise RuntimeError(f"Hotbed L0 run {err_run_id} {code}: {msg}")

        raise RuntimeError(f"Hotbed Falsim /{endpoint} stream ended before delivering a result (run_id={run_id})")
    finally:
        conn.close()


def estimate_hotbed_mem_bytes(spec: dict[str, Any], jobs: int) -> int:
    """Estimates the cgroup MemoryHigh reservation for a Hotbed L0 Falsim shard.

    Each worker holds guest RAM, RAM-backed /data disks, warm-root snapshot state, and CoW pages;
    undersizing causes cgroup v2 `memory.high` throttling without OOM-killing.
    """
    default_mem = int(spec.get("mem_mib") or 256)
    per_worker_mib = 0
    for node in spec.get("nodes") or []:
        per_worker_mib += int(node.get("mem_mib") or default_mem)
        per_worker_mib += int(node.get("disk_mib") or 0)
    effective_jobs = max(1, int(jobs or 1))
    est_mib = (per_worker_mib * effective_jobs * 3) // 2 + 1024
    return max(4 << 30, min(32 << 30, est_mib << 20))


def estimate_hotbed_timeout_seconds(args: argparse.Namespace) -> int | None:
    """Sizes the whole-shard Hotbed deadline for exploration runs.

    `args.wall_timeout_s` bounds a single branch, whereas Hotbed applies `timeout_seconds` to the
    entire shard (staging + exploration budget + minimization + one in-flight branch + upload).
    Matches `run_kvm_explore.sh`'s `SUITE_LIMIT_S`, and omits the cap for branch-count-only runs
    (`time_budget_s == 0`) so Hotbed does not clamp them to a single branch timeout.
    """
    budget_s = int(args.time_budget_s or 0)
    if budget_s <= 0:
        return None
    minimize_s = (
        (int(args.minimize_budget_ms) + 999) // 1000
        if args.minimize and args.minimize_budget_ms
        else 0
    )
    branch_s = int(args.wall_timeout_s) if args.wall_timeout_s else 300
    return budget_s + minimize_s + branch_s + 180


def run_hotbed_explore(
    args: argparse.Namespace,
    spec: dict[str, Any],
    fork_at: dict[str, Any],
    sancov_filter: str,
    sancov_nodes: list[str] | None,
    trigger_probes: list[str] | None = None,
) -> dict[str, Any]:
    bridge_url = args.hotbed_url or os.environ.get("HOTBED_FALSIM_URL")
    if not bridge_url:
        raise SystemExit("explore.py: --backend hotbed requires --hotbed-url or HOTBED_FALSIM_URL")

    known_probes: set[str] = set(args.known_probe or [])
    for site_path in args.sites_from or []:
        known_probes.update(extract_probe_sites_from_elf(Path(site_path).expanduser()))

    options = build_explore_options(
        args, fork_at, sancov_filter, sancov_nodes, trigger_probes=trigger_probes
    )
    jobs = max(1, int(args.jobs or 1))
    payload: dict[str, Any] = {
        "spec": spec,
        "options": options,
        "known_probes": sorted(known_probes),
        "shards": max(1, int(args.shards)),
        "arch": args.arch,
        "mem_bytes": estimate_hotbed_mem_bytes(spec, jobs),
        "cpus": jobs,
        "want_report_html": bool(args.report_html),
        "want_repro": bool(args.repro_out),
    }
    shard_timeout_s = estimate_hotbed_timeout_seconds(args)
    if shard_timeout_s is not None:
        payload["timeout_seconds"] = shard_timeout_s
    if args.node:
        payload["node"] = args.node
    override = _build_override_payload(args)
    if override:
        payload["override"] = override

    run_id, report, artifacts = _stream_hotbed_bridge(
        bridge_url,
        "explore",
        payload,
        suite=args.suite,
        budget_s=args.time_budget_s,
    )
    if args.report_html and "report.html" in artifacts:
        _download_bridge_artifact(bridge_url, run_id, "report.html", Path(args.report_html).expanduser())
    if args.repro_out and "repro.json" in artifacts:
        repro_dest = Path(args.repro_out).expanduser()
        if repro_dest.is_dir():
            repro_dest = repro_dest / "repro.json"
        _download_bridge_artifact(bridge_url, run_id, "repro.json", repro_dest)
    return report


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

# Critical protocol transitions watched by Falsim's probe-triggered fault/fork frontier.
DEFAULT_TRIGGER_PROBES = (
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
    "ebpf_ext4_punch_hole",
    "ebpf_kvm_tdp_map_during_mmu_inval",
    "ebpf_uffd_during_kvm_pf",
    "ebpf_uffd_wp_during_kvm_pf",
    "ebpf_madv_dontneed_vs_uffd",
)


def resolve_trigger_probes(args: argparse.Namespace) -> list[str]:
    """Returns the deduplicated probe/syscall trigger patterns for `Cluster.explore`."""
    raw: list[str] = []
    if not args.no_default_trigger_probes and args.suite != "vm_crash":
        raw.extend(DEFAULT_TRIGGER_PROBES)
    raw.extend(args.trigger_probe or [])
    seen: set[str] = set()
    out: list[str] = []
    for item in raw:
        name = item.strip()
        if name and name not in seen:
            seen.add(name)
            out.append(name)
    return out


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
    if suite == "k8s_rolling_churn":
        reached = set(report.get("probes", []))
        required = (
            "peer_set_peers",
            "k8s_host_added",
            "k8s_cell_migrated",
            "k8s_ephemeral_migrated",
            "k8s_host_removed",
            "k8s_host_drained",
            "k8s_host_decommissioned",
        )
        missing = [probe for probe in required if probe not in reached]
        if missing:
            reasons.append(f"k8s_rolling_churn missed required probes: {', '.join(missing)}")
    if report.get("aborted_reason"):
        reasons.append(f"Falsim stopped it early: {report['aborted_reason']}")
    return reasons


def aggregate_branch_max_probes(outcomes: list[dict[str, Any]]) -> dict[str, int]:
    """Sums per-branch `max_probes` values across all exploration outcomes."""
    totals: dict[str, int] = {}
    for outcome in outcomes:
        per_branch = outcome.get("max_probes")
        if not isinstance(per_branch, dict):
            continue
        for name, val in per_branch.items():
            if isinstance(val, (int, float)) and not isinstance(val, bool):
                totals[name] = totals.get(name, 0) + int(val)
    return dict(sorted(totals.items()))


async def run_explore(args: argparse.Namespace) -> int:
    backend = resolve_backend(args)
    if backend == "hotbed" and (args.corpus_in or args.corpus_out):
        raise SystemExit(
            "explore.py: --corpus-in/--corpus-out are only supported with --backend local"
        )
    parse_sancov_selection(args.sancov_nodes)
    trigger_probes = resolve_trigger_probes(args)
    root_ref, root_hash, root_label = resolve_rootfs(args, backend)
    host_b_root_ref, host_b_root_hash, host_b_root_label = resolve_host_b_rootfs(args, backend)
    spec, fork_at = build_cluster_spec(
        args,
        root_ref,
        root_hash=root_hash,
        root_label=root_label,
        host_b_root_ref=host_b_root_ref,
        host_b_root_hash=host_b_root_hash,
    )
    sancov_filter, sancov_nodes = resolve_sancov_selection(args.sancov_nodes, spec)
    sancov_desc = ",".join(sancov_nodes) if sancov_nodes else sancov_filter
    host_b_desc = f", host_b_rootfs={host_b_root_label}" if host_b_root_label else ""
    print(
        f"=== {args.mode} exploration ({backend}): branches={args.branches}, budget={args.time_budget_s}s, "
        f"jobs={args.jobs}, shards={args.shards if backend == 'hotbed' else 1}, "
        f"all={args.run_all}, max_groups={args.max_failure_groups}, "
        f"minimize={args.minimize}, disk_faults={args.disk_faults}, io_error_ppm={args.io_error_ppm}, "
        f"disk_arm_after_mount={args.disk_arm_after_mount}, "
        f"disk_stall_ppm={args.disk_stall_ppm}({args.max_disk_stall_ms}ms), "
        f"disk_error_ppm={args.disk_error_ppm}({args.max_disk_error_ms}ms@{args.disk_error_io_ppm}ppm), "
        f"disk_lat_us={args.disk_read_latency_us}/{args.disk_write_latency_us}/{args.disk_flush_latency_us}"
        f"+-{args.disk_jitter_us}, asym_part_ppm={args.asymmetric_partition_ppm}, "
        f"clog_ppm={args.clog_ppm}, replace_ppm={args.replace_ppm}, "
        f"clock_step_ppm={args.clock_step_ppm}({args.max_clock_step_ms}ms), "
        f"clock_drift_change_ppm={args.clock_drift_change_ppm}({args.max_clock_drift_ppm}ppm), "
        f"sched_fuzz_ppm={args.sched_fuzz_ppm}, trigger_probes={len(trigger_probes)}, "
        f"edge_pause_ppm={args.edge_pause_ppm}({args.edge_pause_mode}), "
        f"edge_buckets={args.edge_buckets}, sancov_nodes={sancov_desc}{host_b_desc} ==="
    )

    if backend == "hotbed":
        report = run_hotbed_explore(
            args, spec, fork_at, sancov_filter, sancov_nodes, trigger_probes=trigger_probes
        )
    else:
        from falsim import DiskFaults

        configure_local_env(args)
        c = cluster_from_spec(spec)
        disk_faults = (
            DiskFaults(
                read_latency_us=args.disk_read_latency_us,
                write_latency_us=args.disk_write_latency_us,
                flush_latency_us=args.disk_flush_latency_us,
                jitter_us=args.disk_jitter_us,
                torn_write_on_crash_ppm=args.torn_ppm,
                partial_flush_on_crash_ppm=args.partial_flush_ppm,
                io_error_ppm=args.io_error_ppm,
                arm_after_mount=args.disk_arm_after_mount,
                fail_writes_only=args.disk_fail_writes_only,
            )
            if args.disk_faults
            else None
        )
        sites_from = [str(Path(p).expanduser()) for p in args.sites_from] if args.sites_from else None
        extra_explore_kwargs: dict[str, Any] = {}
        if args.corpus_in:
            extra_explore_kwargs["corpus_in"] = str(Path(args.corpus_in).expanduser())
        if args.corpus_out:
            extra_explore_kwargs["corpus_out"] = str(Path(args.corpus_out).expanduser())
        if args.sched_fuzz_ppm > 0:
            extra_explore_kwargs["sched_fuzz_ppm"] = args.sched_fuzz_ppm
        if trigger_probes:
            extra_explore_kwargs["trigger_probes"] = trigger_probes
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
                **extra_explore_kwargs,
            )

    outcomes = report.get("outcomes", [])
    failures = [o for o in outcomes if not o.get("passed", True)]
    timeout_failures = [o for o in failures if only_ran_out_of_virtual_time(o)]
    real_failures = [o for o in failures if not only_ran_out_of_virtual_time(o)]
    agg_max_probes = aggregate_branch_max_probes(outcomes)
    elapsed_ms = report.get("elapsed_ms") or 0
    total_chaos_ops = agg_max_probes.get("chaos_ops_completed", 0)
    chaos_ops_per_sec = (
        round(total_chaos_ops / (elapsed_ms / 1000.0), 2)
        if elapsed_ms > 0 and total_chaos_ops > 0
        else 0.0
    )
    report["real_failures_count"] = len(real_failures)  # For run_kvm_explore.sh's summary.
    report["aggregate_max_probes"] = agg_max_probes
    report["total_chaos_ops"] = total_chaos_ops
    report["chaos_ops_per_sec"] = chaos_ops_per_sec

    out_path = (
        Path(args.report_out).expanduser()
        if args.report_out
        else REPO_ROOT / "target" / "falsim-artifacts" / f"explore-{args.suite}-report.json"
    )
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(report, indent=2))
    print(f"\n=== Report saved to {out_path} ===")

    corpus = report.get("corpus", [])
    properties_failed = bool(report.get("properties_failed"))
    unmet_properties = report.get("unmet_properties") or []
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
        "properties_failed": properties_failed,
        "unmet_properties": unmet_properties,
        "max_depth": max((o.get("depth", 0) for o in outcomes), default=0),
        "elapsed_ms": report.get("elapsed_ms"),
        "branches_per_sec": round(report.get("branches_per_sec", 0.0), 2),
        "avg_rewind_ms": round(report.get("avg_rewind_ms", 0.0), 2),
        "features": report.get("features"),
        "points": report.get("points"),
        "syscall_features": report.get("syscall_features"),
        "syscalls_dropped": report.get("syscalls_dropped"),
        "corpus_size": report.get("corpus_size"),
        "corpus_loaded": report.get("corpus_loaded", 0),
        "corpus_dropped": report.get("corpus_dropped", 0),
        "corpus_out_path": report.get("corpus_out_path"),
        "corpus_with_new_syscalls": sum(1 for entry in corpus if entry.get("new_syscalls")),
        "cross_node_pairs": report.get("cross_node_pairs"),
        "state_features": report.get("state_features", 0),
        "cross_node_state_pairs": report.get("cross_node_state_pairs", 0),
        "sched_fuzz_events": report.get("sched_fuzz_events", 0),
        "trigger_probes": report.get("trigger_probes", []),
        "switch_features": report.get("switch_features"),
        "sancov": report.get("sancov", {}),
        "buggify_sites": report.get("buggify_sites", 0),
        "aborted_reason": report.get("aborted_reason"),
        "probes_reached": len(report.get("probes", [])),
        "probes": report.get("probes", []),
        "unreached_probes": report.get("unreached_probes", []),
        "max_probes": report.get("max_probes", {}),
        "aggregate_max_probes": agg_max_probes,
        "total_chaos_ops": total_chaos_ops,
        "chaos_ops_per_sec": chaos_ops_per_sec,
        "failure_groups": report.get("failure_groups", []),
        "recorded_run_id": report.get("recorded_run_id"),
        "real_failures": real_failures[:10],
        "first_failure": report.get("first_failure"),
    }
    print(json.dumps(summary, indent=2))
    unexplored = why_unexplored(report, args.suite, buggify=not args.no_buggify)
    for reason in unexplored:
        print(f"explore.py: {args.suite} did not explore cladefs: {reason}", file=sys.stderr)
    if properties_failed:
        print(
            f"explore.py: {args.suite} failed strict properties"
            + (f": {', '.join(str(p) for p in unmet_properties)}" if unmet_properties else ""),
            file=sys.stderr,
        )
    if real_failures or unexplored or properties_failed or (args.fail_on_timeout and timeout_failures):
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
    hosts = ["host-a", "host-b", "host-c"] if args.suite == "k8s_rolling_churn" else ["host-a", "host-b"]
    return names + hosts + ["driver"]


async def run_once(args: argparse.Namespace) -> int:
    """One branch, no exploration: runs a single deterministic branch and reports its outcome.

    In `local` mode, steps virtual seconds interactively and dumps every node's console and log
    files; in `hotbed` mode, submits the spec to `$HOTBED_FALSIM_URL/run`.
    """
    backend = resolve_backend(args)
    root_ref, root_hash, root_label = resolve_rootfs(args, backend)
    host_b_root_ref, host_b_root_hash, _ = resolve_host_b_rootfs(args, backend)
    spec, _ = build_cluster_spec(
        args,
        root_ref,
        root_hash=root_hash,
        root_label=root_label,
        host_b_root_ref=host_b_root_ref,
        host_b_root_hash=host_b_root_hash,
    )
    if backend == "hotbed":
        bridge_url = args.hotbed_url or os.environ.get("HOTBED_FALSIM_URL")
        if not bridge_url:
            raise SystemExit("explore.py: --backend hotbed requires --hotbed-url or HOTBED_FALSIM_URL")
        options: dict[str, Any] = {
            "seed": args.seed,
            "epoch": EPOCH_NOV_2026,
            "nemesis_enabled": not args.no_nemesis,
            "buggify": not args.no_buggify,
        }
        if args.sched_fuzz_ppm > 0:
            options["sched_fuzz_ppm"] = args.sched_fuzz_ppm
        if spec.get("max_virtual_ms"):
            options["max_virtual_ms"] = spec["max_virtual_ms"]
        if args.wall_timeout_s:
            options["wall_timeout_ms"] = args.wall_timeout_s * 1000
        payload: dict[str, Any] = {
            "spec": spec,
            "options": options,
            "arch": args.arch,
            "mem_bytes": estimate_hotbed_mem_bytes(spec, 1),
            "cpus": 1,
        }
        if args.wall_timeout_s:
            payload["timeout_seconds"] = int(args.wall_timeout_s) + 120
        if args.node:
            payload["node"] = args.node
        override = _build_override_payload(args)
        if override:
            payload["override"] = override
        _, result, _ = _stream_hotbed_bridge(
            bridge_url, "run", payload, suite=args.suite, budget_s=args.wall_timeout_s
        )
        print(json.dumps(result, indent=2))
        verdict = result.get("verdict")
        if not (isinstance(verdict, dict) and verdict.get("state") == "passed"):
            print(f"explore.py: Hotbed run-once did not pass (verdict={verdict!r})", file=sys.stderr)
            return 1
        return 0

    configure_local_env(args)
    c = cluster_from_spec(
        spec,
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


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--suite", choices=sorted(CHAOS_CLIENT_SUITES | VM_SUITES) + list(ORACLE_SUITES), default="full_chaos")
    p.add_argument(
        "--backend",
        choices=["auto", "hotbed", "local"],
        default=os.environ.get("FALSIM_BACKEND", "auto"),
        help="Execution backend: 'hotbed' L0 bridge, 'local' KVM, or 'auto' (default: $FALSIM_BACKEND or auto)",
    )
    p.add_argument(
        "--hotbed-url",
        default=None,
        help="Hotbed in-VM Falsim bridge base URL (default: $HOTBED_FALSIM_URL)",
    )
    p.add_argument(
        "--shards",
        type=int,
        default=int(os.environ.get("EXPLORE_SHARDS", "1")),
        help="Number of L0 Hotbed shards for --backend hotbed (default: $EXPLORE_SHARDS or 1)",
    )
    p.add_argument(
        "--node",
        default=os.environ.get("EXPLORE_NODE") or None,
        help="Optional target Hotbed L0 worker hostname (default: $EXPLORE_NODE)",
    )
    p.add_argument(
        "--arch",
        default="amd64",
        help="Target Hotbed L0 architecture (default: amd64)",
    )
    p.add_argument(
        "--override-falsim",
        default=None,
        help="Hotbed L0 falsim binary override (URL#SHA256 or ManagedArtifact JSON)",
    )
    p.add_argument(
        "--override-kernel",
        default=None,
        help="Hotbed L0 guest kernel override (URL#SHA256 or ManagedArtifact JSON)",
    )
    p.add_argument(
        "--override-initrd",
        default=None,
        help="Hotbed L0 guest initrd override (URL#SHA256 or ManagedArtifact JSON)",
    )
    p.add_argument(
        "--known-probe",
        action="append",
        default=[],
        help="Explicit known probe name to report in unreached_probes (repeatable)",
    )
    p.add_argument("--falsim-bin", default=None, help="Falsim binary (local mode; default: $FALSIM_BIN)")
    p.add_argument("--kernel", default=None, help="Falsim guest kernel (local mode; default: $FALSIM_KERNEL)")
    p.add_argument("--initrd", default=None, help="Falsim guest initrd (local mode; default: $FALSIM_INITRD)")
    p.add_argument(
        "--rootfs",
        default=None,
        help="cladefs rootfs (.erofs/.ext4 path, .snapshot/.snapshot.json file, or cladefs-snap:// URI; default: $FALSIM_ROOTFS)",
    )
    p.add_argument(
        "--root-hash",
        default=None,
        help="Optional immutable rootfs identity hash (default: $FALSIM_ROOT_HASH or sibling .snapshot.json)",
    )
    p.add_argument(
        "--host-b-rootfs",
        default=None,
        help="Optional separate rootfs for host-b (mixed-version rolling-upgrade clusters; default: $FALSIM_HOST_B_ROOTFS or --rootfs)",
    )
    p.add_argument(
        "--host-b-root-hash",
        default=None,
        help="Optional immutable rootfs identity hash for --host-b-rootfs (default: $FALSIM_HOST_B_ROOT_HASH)",
    )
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
        help="Comma-separated node names for SanCov collection, or 'all', 'services', 'hosts' (cladefsd hosts only, excluding bucket), or 'none' (default: none)",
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
    p.add_argument(
        "--host-mem-mib",
        type=int,
        default=None,
        help="Guest RAM per cladefsd host VM in MiB (default: 384 with SanCov, 256 without)",
    )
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
    p.add_argument("--partition-ppm", type=int, default=35_000)
    p.add_argument(
        "--asymmetric-partition-ppm",
        type=int,
        default=15_000,
        help="Per-tick probability (ppm) of a one-way or bridge partition (default: 15000)",
    )
    p.add_argument(
        "--clog-ppm",
        type=int,
        default=15_000,
        help="Per-tick probability (ppm) to clog an eligible node's network interface (default: 15000)",
    )
    p.add_argument("--heal-ppm", type=int, default=350_000)
    p.add_argument("--pause-ppm", type=int, default=30_000)
    p.add_argument(
        "--clock-step-ppm",
        type=int,
        default=15_000,
        help="Per-tick probability (ppm) of a forward clock jump on an eligible node (default: 15000)",
    )
    p.add_argument(
        "--max-clock-step-ms",
        type=int,
        default=500,
        help="Upper bound in ms for nemesis forward clock jumps (default: 500)",
    )
    p.add_argument(
        "--clock-drift-change-ppm",
        type=int,
        default=10_000,
        help="Per-tick probability (ppm) of changing an eligible node's dynamic clock drift (default: 10000)",
    )
    p.add_argument(
        "--max-clock-drift-ppm",
        type=int,
        default=2_000,
        help="Max absolute dynamic clock drift in ppm for nemesis drift changes (default: 2000)",
    )
    p.add_argument("--crash-ppm", type=int, default=30_000)
    p.add_argument("--restart-ppm", type=int, default=450_000)
    p.add_argument(
        "--replace-ppm",
        type=int,
        default=10_000,
        help="Per-tick probability (ppm) of permanently replacing an eligible host with a wiped /data disk (default: 10000)",
    )
    p.add_argument(
        "--disk-stall-ppm",
        type=int,
        default=15_000,
        help="Per-tick probability (ppm) of transiently stalling virtio-blk completions on an eligible host (default: 15000)",
    )
    p.add_argument(
        "--max-disk-stall-ms",
        type=int,
        default=250,
        help="Upper bound in ms for a transient nemesis disk stall (default: 250)",
    )
    p.add_argument(
        "--disk-error-ppm",
        type=int,
        default=0,
        help=(
            "Per-tick probability (ppm) of a transient raw block-device EIO burst on an eligible host "
            "(default: 0; raw block write EIO can abort ext4's journal and fail post-crash superblock "
            "mount, while cladefs injects file-level EIO/ENOSPC via buggify)"
        ),
    )
    p.add_argument(
        "--max-disk-error-ms",
        type=int,
        default=250,
        help="Upper bound in ms for a transient nemesis disk EIO burst (default: 250)",
    )
    p.add_argument(
        "--disk-error-io-ppm",
        type=int,
        default=100_000,
        help="Per-I/O EIO probability (ppm) during a transient nemesis disk EIO burst (default: 100000)",
    )
    p.add_argument(
        "--sched-fuzz-ppm",
        type=int,
        default=100_000,
        help="Guest-kernel deterministic futex/epoll/userfaultfd perturbation rate in ppm (0 disables; default: 100000)",
    )
    p.add_argument(
        "--trigger-probe",
        action="append",
        default=[],
        help="Additional probe name, '*' glob, or 'syscall:<name>' pattern for probe-triggered faults/forks (repeatable)",
    )
    p.add_argument(
        "--no-default-trigger-probes",
        action="store_true",
        help="Disable DEFAULT_TRIGGER_PROBES (only use probes passed via --trigger-probe)",
    )
    p.add_argument(
        "--disk-read-latency-us",
        type=int,
        default=20,
        help="Deterministic virtual read latency added per disk read in us (default: 20)",
    )
    p.add_argument(
        "--disk-write-latency-us",
        type=int,
        default=50,
        help="Deterministic virtual write latency added per disk write in us (default: 50)",
    )
    p.add_argument(
        "--disk-flush-latency-us",
        type=int,
        default=200,
        help="Deterministic virtual flush latency added per disk flush in us (default: 200)",
    )
    p.add_argument(
        "--disk-jitter-us",
        type=int,
        default=50,
        help="Deterministic uniform [0, jitter_us] latency jitter per disk op in us (default: 50)",
    )
    p.add_argument("--torn-ppm", type=int, default=400_000)
    p.add_argument("--partial-flush-ppm", type=int, default=400_000)
    p.add_argument("--io-error-ppm", type=int, default=0)
    p.add_argument(
        "--disk-arm-after-mount",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="Arm disk EIO faults only after falsim-init mounts /dev/vda on boot and crash-restart (default: on)",
    )
    p.add_argument(
        "--disk-fail-writes-only",
        action=argparse.BooleanOptionalAction,
        default=False,
        help="Restrict injected disk EIO to write/flush requests only (default: off)",
    )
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
    p.add_argument(
        "--corpus-in",
        default=None,
        help="Load a persisted exploration corpus JSON file to seed guided exploration (--backend local)",
    )
    p.add_argument(
        "--corpus-out",
        default=None,
        help="Save the portable exploration corpus JSON atomically for future runs (--backend local)",
    )
    p.add_argument("--wall-timeout-s", type=int, default=35)
    p.add_argument(
        "--run-all",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="Keep exploring after the first failure up to --max-failure-groups (default: on)",
    )
    p.add_argument("--max-failure-groups", type=int, default=8)
    p.add_argument("--record-max-groups", type=int, default=4)
    return p.parse_args(argv)


def main() -> None:
    args = parse_args()
    sys.exit(asyncio.run(run_once(args) if args.run_once else run_explore(args)))


if __name__ == "__main__":
    main()
