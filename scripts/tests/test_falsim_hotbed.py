#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Tests for tools/falsim Hotbed L0 bridge & incremental CladeFS snapshot rootfs sync."""

from __future__ import annotations

import asyncio
import email.parser
import email.policy
import hashlib
import http.server
import importlib.util
import io
import json
import os
import stat
import struct
import subprocess
import tarfile
import tempfile
import threading
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
TOOLS_FALSIM = REPO_ROOT / "tools" / "falsim"


def _load_module(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


hotbed_rootfs = _load_module("hotbed_rootfs", TOOLS_FALSIM / "hotbed_rootfs.py")
explore = _load_module("falsim_explore", TOOLS_FALSIM / "explore.py")


def _parse_multipart(content_type: str, body: bytes) -> dict[str, bytes]:
    raw = f"Content-Type: {content_type}\r\nMIME-Version: 1.0\r\n\r\n".encode("utf-8") + body
    msg = email.parser.BytesParser(policy=email.policy.default).parsebytes(raw)
    parts: dict[str, bytes] = {}
    for part in msg.iter_parts():
        name = part.get_param("name", header="content-disposition")
        if name:
            parts[name] = part.get_payload(decode=True) or b""
    return parts


def _build_minimal_elf64_with_sites(sites_payload: bytes) -> bytes:
    """Builds a minimal little-endian ELF64 binary with a `falsim_sites` section."""
    shstrtab = b"\x00.shstrtab\x00falsim_sites\x00"
    shstr_off = 64
    sites_off = shstr_off + len(shstrtab)
    sh_off = (sites_off + len(sites_payload) + 7) & ~7

    buf = bytearray(sh_off + 3 * 64)
    # e_ident: 64-bit little-endian ELF
    buf[0:6] = b"\x7fELF\x02\x01"
    buf[6] = 1
    struct.pack_into("<Q", buf, 40, sh_off)
    struct.pack_into("<HHH", buf, 58, 64, 3, 1)

    buf[shstr_off : shstr_off + len(shstrtab)] = shstrtab
    buf[sites_off : sites_off + len(sites_payload)] = sites_payload

    # Section 1: .shstrtab
    s1 = sh_off + 64
    struct.pack_into("<I", buf, s1, 1)
    struct.pack_into("<QQ", buf, s1 + 24, shstr_off, len(shstrtab))

    # Section 2: falsim_sites
    s2 = sh_off + 128
    struct.pack_into("<I", buf, s2, shstrtab.index(b"falsim_sites"))
    struct.pack_into("<QQ", buf, s2 + 24, sites_off, len(sites_payload))
    return bytes(buf)


class _MockHotbedBridge:
    """In-process mock of `$HOTBED_FALSIM_URL` implementing rootfs/{plan,commit}, explore, and artifacts."""

    def __init__(self) -> None:
        self.snapshots: dict[str, dict] = {}
        self.latest_by_name: dict[str, str] = {}
        self.plan_calls: list[dict] = []
        self.commit_calls: list[dict] = []
        self.explore_calls: list[dict] = []
        self.run_calls: list[dict] = []
        self.next_snap = 1
        self.explore_report: dict = {}
        self.explore_artifacts: dict[str, bytes] = {}
        self.explore_error: dict | None = None
        self.commit_status = 200

        bridge = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args) -> None:  # noqa: A002
                pass

            def _send_json(self, code: int, obj: dict) -> None:
                raw = json.dumps(obj).encode("utf-8")
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length", "0"))
                body = self.rfile.read(length)
                if self.path.endswith("/rootfs/plan"):
                    req = json.loads(body.decode("utf-8"))
                    bridge.plan_calls.append(req)
                    name = req["name"]
                    files = req["files"]
                    size_mib = req["size_mib"]
                    manifest_sha = hashlib.sha256(
                        json.dumps({"sizeMib": size_mib, "files": files}, sort_keys=True).encode()
                    ).hexdigest()
                    prev_id = bridge.latest_by_name.get(name)
                    if prev_id and bridge.snapshots[prev_id]["manifest_sha256"] == manifest_sha:
                        snap = bridge.snapshots[prev_id]
                        self._send_json(
                            200,
                            {
                                "up_to_date": True,
                                "snapshot_id": snap["snapshot_id"],
                                "root_ref": snap["root_ref"],
                                "root_hash": snap["root_hash"],
                                "manifest_sha256": manifest_sha,
                            },
                        )
                        return
                    prev_files = {
                        e["path"]: e
                        for e in (bridge.snapshots[prev_id]["files"] if prev_id else [])
                    }
                    cur_files = {e["path"]: e for e in files}
                    upload = sorted(p for p, e in cur_files.items() if prev_files.get(p) != e)
                    delete = sorted(p for p in prev_files if p not in cur_files)
                    self._send_json(
                        200,
                        {
                            "up_to_date": False,
                            "base_snapshot_id": prev_id or "",
                            "upload_paths": upload,
                            "delete_paths": delete,
                            "manifest_sha256": manifest_sha,
                        },
                    )
                    return

                if self.path.endswith("/rootfs/commit"):
                    parts = _parse_multipart(self.headers.get("Content-Type", ""), body)
                    meta = json.loads(parts["meta"].decode("utf-8"))
                    tar_bytes = parts.get("tar") or parts.get("image") or b""
                    tar_members: list[str] = []
                    if not meta.get("raw_image_format"):
                        with tarfile.open(fileobj=io.BytesIO(tar_bytes), mode="r:") as tf:
                            for m in tf.getmembers():
                                tar_members.append(m.name)
                    bridge.commit_calls.append(
                        {"meta": meta, "payload_bytes": len(tar_bytes), "tar_members": tar_members}
                    )
                    if bridge.commit_status != 200:
                        self._send_json(bridge.commit_status, {"error": "injected commit failure"})
                        return
                    snap_id = f"fsnap-{bridge.next_snap}"
                    bridge.next_snap += 1
                    snap = {
                        "snapshot_id": snap_id,
                        "root_ref": f"cladefs-snap://{snap_id}",
                        "root_hash": f"sha256:{meta['manifest_sha256']}",
                        "size_bytes": meta["size_mib"] << 20,
                        "cell": {"tenant": 0, "cell": bridge.next_snap, "version": 1},
                        "files": meta["files"],
                        "manifest_sha256": meta["manifest_sha256"],
                    }
                    bridge.snapshots[snap_id] = snap
                    bridge.latest_by_name[meta["name"]] = snap_id
                    self._send_json(
                        200,
                        {
                            "snapshot_id": snap["snapshot_id"],
                            "root_ref": snap["root_ref"],
                            "root_hash": snap["root_hash"],
                            "size_bytes": snap["size_bytes"],
                            "cell": snap["cell"],
                        },
                    )
                    return

                if self.path.endswith("/explore") or self.path.endswith("/run"):
                    req = json.loads(body.decode("utf-8"))
                    if self.path.endswith("/run"):
                        bridge.run_calls.append(req)
                    else:
                        bridge.explore_calls.append(req)
                    events = [
                        {
                            "type": "started",
                            "run_id": "fsim-test-1",
                            "shards": [
                                {"shard": i, "node": req.get("node") or f"worker-{i}", "state": "running"}
                                for i in range(max(1, int(req.get("shards") or 1)))
                            ],
                        },
                        {
                            "type": "progress",
                            "branches": 10,
                            "passed": 10,
                            "failed": 0,
                            "branches_per_sec": 25.5,
                            "features": 42,
                            "elapsed_ms": 400,
                            "status": "exploring",
                        },
                    ]
                    if bridge.explore_error is not None:
                        events.append(bridge.explore_error)
                    else:
                        art_map = {
                            name: f"runs/fsim-test-1/artifacts/{name}"
                            for name in bridge.explore_artifacts
                        }
                        events.append(
                            {
                                "type": "result",
                                "run_id": "fsim-test-1",
                                "report": bridge.explore_report,
                                "artifacts": art_map,
                            }
                        )
                    ndjson = "".join(json.dumps(e) + "\n" for e in events).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/x-ndjson")
                    self.send_header("Content-Length", str(len(ndjson)))
                    self.end_headers()
                    self.wfile.write(ndjson)
                    return

                self._send_json(404, {"error": f"unknown path {self.path}"})

            def do_GET(self) -> None:  # noqa: N802
                prefix = "/bridge/runs/fsim-test-1/artifacts/"
                if self.path.startswith(prefix):
                    name = self.path[len(prefix) :]
                    if name in bridge.explore_artifacts:
                        raw = bridge.explore_artifacts[name]
                        self.send_response(200)
                        self.send_header("Content-Type", "application/octet-stream")
                        self.send_header("Content-Length", str(len(raw)))
                        self.end_headers()
                        self.wfile.write(raw)
                        return
                self._send_json(404, {"error": "artifact not found"})

        self._server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    @property
    def url(self) -> str:
        host, port = self._server.server_address
        return f"http://{host}:{port}/bridge"

    def __enter__(self) -> "_MockHotbedBridge":
        self._thread.start()
        return self

    def __exit__(self, *exc) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5)


class HotbedRootfsTest(unittest.TestCase):
    def test_incremental_sync_plan_commit_up_to_date_and_delta(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, _MockHotbedBridge() as bridge:
            stage = Path(tmp) / "stage"
            (stage / "bin").mkdir(parents=True)
            (stage / "lib").mkdir()
            (stage / "usr" / "lib").mkdir(parents=True)
            (stage / "bin" / "cladefsd").write_bytes(b"daemon-v1")
            os.chmod(stage / "bin" / "cladefsd", 0o755)
            (stage / "bin" / "busybox").write_bytes(b"busybox-static")
            os.chmod(stage / "bin" / "busybox", 0o755)
            os.symlink("busybox", stage / "bin" / "sh")
            # Symlink to directory (matches /lib/x86_64-linux-gnu -> /usr/lib/x86_64-linux-gnu)
            os.symlink("/usr/lib", stage / "lib" / "target")
            (stage / "bin" / "obsolete").write_bytes(b"old")

            ref_file = Path(tmp) / "out.snapshot"
            json_file = Path(tmp) / "out.snapshot.json"

            # 1. Cold build uploads all entries.
            rc = hotbed_rootfs.main(
                [
                    "--bridge-url",
                    bridge.url,
                    "--name",
                    "falsim-x86_64",
                    "--stage-dir",
                    str(stage),
                    "--size-mib",
                    "512",
                    "--out-ref",
                    str(ref_file),
                    "--out-json",
                    str(json_file),
                ]
            )
            self.assertEqual(rc, 0)
            self.assertEqual(ref_file.read_text().strip(), "cladefs-snap://fsnap-1")
            meta1 = json.loads(json_file.read_text())
            self.assertFalse(meta1["up_to_date"])
            self.assertEqual(len(bridge.commit_calls), 1)
            self.assertIn("bin/cladefsd", bridge.commit_calls[0]["tar_members"])
            self.assertIn("bin/sh", bridge.commit_calls[0]["tar_members"])
            self.assertIn("lib/target", bridge.commit_calls[0]["tar_members"])

            # 2. Unchanged rebuild hits up_to_date with zero commit calls.
            rc = hotbed_rootfs.main(
                [
                    "--bridge-url",
                    bridge.url,
                    "--name",
                    "falsim-x86_64",
                    "--stage-dir",
                    str(stage),
                    "--out-ref",
                    str(ref_file),
                    "--out-json",
                    str(json_file),
                ]
            )
            self.assertEqual(rc, 0)
            self.assertEqual(len(bridge.commit_calls), 1)
            meta2 = json.loads(json_file.read_text())
            self.assertTrue(meta2["up_to_date"])
            self.assertEqual(meta2["root_ref"], "cladefs-snap://fsnap-1")
            self.assertEqual(meta2["tar_bytes"], 0)

            # 3. Incremental update: modify only bin/cladefsd and delete bin/obsolete.
            (stage / "bin" / "cladefsd").write_bytes(b"daemon-v2-changed")
            (stage / "bin" / "obsolete").unlink()
            rc = hotbed_rootfs.main(
                [
                    "--bridge-url",
                    bridge.url,
                    "--name",
                    "falsim-x86_64",
                    "--stage-dir",
                    str(stage),
                    "--out-ref",
                    str(ref_file),
                    "--out-json",
                    str(json_file),
                ]
            )
            self.assertEqual(rc, 0)
            self.assertEqual(len(bridge.commit_calls), 2)
            inc = bridge.commit_calls[1]
            self.assertEqual(inc["meta"]["base_snapshot_id"], "fsnap-1")
            self.assertEqual(inc["meta"]["delete_paths"], ["bin/obsolete"])
            self.assertEqual(inc["tar_members"], ["bin/cladefsd"])
            self.assertEqual(ref_file.read_text().strip(), "cladefs-snap://fsnap-2")

    def test_publish_raw_image_and_refuse_fifo(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, _MockHotbedBridge() as bridge:
            raw = Path(tmp) / "img.erofs"
            raw.write_bytes(b"\x00" * 4096)
            res = hotbed_rootfs.publish_raw_image(bridge.url, "raw-test", raw, raw_format="erofs")
            self.assertEqual(res["root_ref"], "cladefs-snap://fsnap-1")
            self.assertEqual(bridge.commit_calls[0]["meta"]["raw_image_format"], "erofs")

            bad_dir = Path(tmp) / "bad"
            bad_dir.mkdir()
            os.mkfifo(bad_dir / "pipe")
            with self.assertRaises(RuntimeError):
                hotbed_rootfs.build_manifest(bad_dir)

    def test_walk_error_and_staged_file_mutation_fail_hard(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            stage = Path(tmp) / "stage"
            (stage / "bin").mkdir(parents=True)
            bin_file = stage / "bin" / "cladefsd"
            bin_file.write_bytes(b"version-A")
            os.chmod(bin_file, 0o755)

            # 1. Directory read failure must abort manifest generation rather than turning into deletions.
            unreadable = stage / "secret"
            unreadable.mkdir()
            (unreadable / "x").write_bytes(b"x")
            os.chmod(unreadable, 0o000)
            try:
                if os.geteuid() != 0:
                    with self.assertRaises(OSError):
                        hotbed_rootfs.build_manifest(stage)
            finally:
                os.chmod(unreadable, 0o755)

            # 2. Same-size content mutation between planning and tar creation must be rejected.
            manifest = hotbed_rootfs.build_manifest(stage)
            expected_by_path = {e["path"]: e for e in manifest}
            bin_file.write_bytes(b"version-B")
            with self.assertRaisesRegex(RuntimeError, "content changed after planning"):
                hotbed_rootfs.build_delta_tar(
                    stage, ["bin/cladefsd"], io.BytesIO(), expected_manifest=expected_by_path
                )

            # 3. Mode change between planning and tar creation must be rejected.
            bin_file.write_bytes(b"version-A")
            os.chmod(bin_file, 0o644)
            with self.assertRaisesRegex(RuntimeError, "metadata changed after planning"):
                hotbed_rootfs.build_delta_tar(
                    stage, ["bin/cladefsd"], io.BytesIO(), expected_manifest=expected_by_path
                )


class ExploreHotbedBridgeTest(unittest.TestCase):
    def test_extract_probe_sites_from_elf_and_overrides(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            elf = Path(tmp) / "cladefsd"
            elf.write_bytes(
                _build_minimal_elf64_with_sites(
                    b"\x01fdisk_commit\x00\x02bug_site\x00\x01fdisk_attach\x00\x01fdisk_commit\x00"
                )
            )
            self.assertEqual(
                explore.extract_probe_sites_from_elf(elf),
                ["fdisk_attach", "fdisk_commit"],
            )

            not_elf = Path(tmp) / "script.sh"
            not_elf.write_text("#!/bin/sh\n")
            with self.assertRaises(SystemExit):
                explore.extract_probe_sites_from_elf(not_elf)

        sha = "a" * 64
        self.assertEqual(
            explore.parse_override_artifact(f"https://example.com/falsim#{sha}", "--override-falsim"),
            {"url": "https://example.com/falsim", "sha256": sha},
        )
        self.assertEqual(
            explore.parse_override_artifact(
                json.dumps({"url": "https://example.com/k", "sha256": sha, "version": "pr-1"}),
                "--override-kernel",
            ),
            {"url": "https://example.com/k", "sha256": sha, "version": "pr-1"},
        )
        with self.assertRaises(SystemExit):
            explore.parse_override_artifact("https://example.com/falsim#short", "--override-falsim")

    def test_build_cluster_spec_shapes_for_all_topologies(self) -> None:
        for suite, expected_nodes in [
            ("full_chaos", ["bucket", "host-a", "host-b", "driver"]),
            ("k8s_rolling_churn", ["bucket", "host-a", "host-b", "host-c", "driver"]),
            ("two_bucket_outage", ["bucket-b", "bucket", "host-a", "host-b", "driver"]),
            ("vm_crash", ["vm-host"]),
            ("vm_handover", ["bucket", "host-a", "host-b", "driver"]),
        ]:
            args = explore.parse_args(["--suite", suite, "--rootfs", "cladefs-snap://fsnap-9"])
            spec, fork_at = explore.build_cluster_spec(
                args, "cladefs-snap://fsnap-9", root_hash="sha256:abcd"
            )
            self.assertEqual(fork_at, {"warm_until_signal": "setup_complete"})
            self.assertEqual([n["name"] for n in spec["nodes"]], expected_nodes)
            for node in spec["nodes"]:
                self.assertEqual(node["root"], "cladefs-snap://fsnap-9")
                self.assertEqual(node["root_hash"], "sha256:abcd")
                self.assertTrue(all("=" in item for item in node["env"]))
                self.assertTrue(all("path" in f and "contents" in f for f in node["files"]))
            if suite in ("vm_crash", "vm_handover"):
                nested = [n["name"] for n in spec["nodes"] if n.get("nested_kvm")]
                self.assertTrue(nested, suite)
            self.assertEqual(spec["sched_fuzz_ppm"], args.sched_fuzz_ppm)
            if suite != "vm_crash":
                nem = spec["nemesis"]
                scale = 2 if suite == "vm_handover" else 1
                self.assertEqual(nem["asymmetric_partition_prob_ppm"], args.asymmetric_partition_ppm // scale)
                self.assertEqual(nem["clog_prob_ppm"], args.clog_ppm // scale)
                self.assertEqual(nem["clock_step_prob_ppm"], args.clock_step_ppm // scale)
                self.assertEqual(nem["max_clock_step_ms"], args.max_clock_step_ms)
                self.assertEqual(nem["clock_drift_prob_ppm"], args.clock_drift_change_ppm // scale)
                self.assertEqual(nem["max_clock_drift_ppm"], args.max_clock_drift_ppm)
                self.assertEqual(nem["replace_prob_ppm"], 0 if suite == "vm_handover" else args.replace_ppm)
                self.assertEqual(nem["disk_stall_prob_ppm"], args.disk_stall_ppm // scale)
                self.assertEqual(nem["max_disk_stall_ms"], args.max_disk_stall_ms)
                self.assertEqual(nem["disk_error_prob_ppm"], 0 if suite == "vm_handover" else args.disk_error_ppm)
                self.assertEqual(nem["max_disk_error_ms"], args.max_disk_error_ms)
                self.assertEqual(nem["disk_error_io_ppm"], args.disk_error_io_ppm)

        # k8s_rolling_churn uses 3 zoned hosts with dynamic SetScopedPeers (empty initial peers)
        # and passes all 3 host IPs + zones to driver_explore.sh.
        k8s_args = explore.parse_args(
            ["--suite", "k8s_rolling_churn", "--rootfs", "cladefs-snap://fsnap-9"]
        )
        k8s_spec, _ = explore.build_cluster_spec(k8s_args, "cladefs-snap://fsnap-9")
        nodes_by_name = {n["name"]: n for n in k8s_spec["nodes"]}
        for hname, expected_zone in [("host-a", "zone-a"), ("host-b", "zone-b"), ("host-c", "zone-c")]:
            env_dict = dict(item.split("=", 1) for item in nodes_by_name[hname]["env"])
            self.assertEqual(env_dict["CLADEFSD_PEERS"], "")
            self.assertEqual(env_dict["CLADEFSD_ZONE"], expected_zone)
            self.assertEqual(env_dict["CLADEFS_LIVE_GC"], "1")
        drv_env = dict(item.split("=", 1) for item in nodes_by_name["driver"]["env"])
        self.assertEqual(drv_env["CHAOS_HOST_IPS"], "10.0.0.2 10.0.0.3 10.0.0.4")
        self.assertEqual(drv_env["CHAOS_ZONES"], "zone-a,zone-b,zone-c")
        missing_k8s = explore.why_unexplored(
            {"passed": 1, "probes": ["fdisk_commit"], "buggify_sites": 1},
            "k8s_rolling_churn",
            buggify=True,
        )
        self.assertTrue(any("k8s_rolling_churn missed required probes" in r for r in missing_k8s))

        # SanCov bumps default host guest RAM to 384 MiB (256 MiB without SanCov) unless overridden.
        sancov_args = explore.parse_args(
            ["--suite", "pressure_reclaim_gc", "--rootfs", "cladefs-snap://fsnap-9", "--sancov-nodes", "hosts"]
        )
        sancov_spec, _ = explore.build_cluster_spec(sancov_args, "cladefs-snap://fsnap-9")
        mem_by_node = {n["name"]: n["mem_mib"] for n in sancov_spec["nodes"]}
        self.assertEqual(mem_by_node["host-a"], 384)
        self.assertEqual(mem_by_node["host-b"], 384)
        self.assertEqual(
            explore.resolve_sancov_selection("hosts", sancov_spec),
            ("all", ["host-a", "host-b"]),
        )
        self.assertEqual(
            explore.resolve_sancov_selection("hosts", k8s_spec),
            ("all", ["host-a", "host-b", "host-c"]),
        )
        vm_args = explore.parse_args(["--suite", "vm_crash", "--rootfs", "cladefs-snap://fsnap-9"])
        vm_spec, _ = explore.build_cluster_spec(vm_args, "cladefs-snap://fsnap-9")
        self.assertEqual(
            explore.resolve_sancov_selection("hosts", vm_spec),
            ("all", ["vm-host"]),
        )

        nosancov_args = explore.parse_args(
            ["--suite", "pressure_reclaim_gc", "--rootfs", "cladefs-snap://fsnap-9", "--sancov-nodes", "none"]
        )
        nosancov_spec, _ = explore.build_cluster_spec(nosancov_args, "cladefs-snap://fsnap-9")
        nosancov_mem = {n["name"]: n["mem_mib"] for n in nosancov_spec["nodes"]}
        self.assertEqual(nosancov_mem["host-a"], 256)

        # Mixed-version per-node rootfs overrides host-b while leaving bucket/host-a/driver on primary.
        mixed_args = explore.parse_args(
            [
                "--suite",
                "full_chaos",
                "--rootfs",
                "cladefs-snap://fsnap-old",
                "--host-b-rootfs",
                "cladefs-snap://fsnap-new",
                "--host-b-root-hash",
                "sha256:newhash",
            ]
        )
        mixed_spec, _ = explore.build_cluster_spec(
            mixed_args,
            "cladefs-snap://fsnap-old",
            root_hash="sha256:oldhash",
            host_b_root_ref="cladefs-snap://fsnap-new",
            host_b_root_hash="sha256:newhash",
        )
        roots_by_node = {n["name"]: (n["root"], n["root_hash"]) for n in mixed_spec["nodes"]}
        self.assertEqual(roots_by_node["host-a"], ("cladefs-snap://fsnap-old", "sha256:oldhash"))
        self.assertEqual(roots_by_node["host-b"], ("cladefs-snap://fsnap-new", "sha256:newhash"))
        self.assertEqual(roots_by_node["bucket"], ("cladefs-snap://fsnap-old", "sha256:oldhash"))

    def test_hotbed_explore_streams_downloads_artifacts_and_validates(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, _MockHotbedBridge() as bridge:
            snap_file = Path(tmp) / "cladefs-rootfs-falsim-x86_64.snapshot"
            snap_file.write_text("cladefs-snap://fsnap-42\n")
            Path(f"{snap_file}.json").write_text(
                json.dumps({"root_ref": "cladefs-snap://fsnap-42", "root_hash": "sha256:deadbeef"})
            )
            elf = Path(tmp) / "cladefsd"
            elf.write_bytes(_build_minimal_elf64_with_sites(b"\x01fdisk_commit\x00\x01extra_probe\x00"))

            report_out = Path(tmp) / "report.json"
            report_html = Path(tmp) / "report.html"
            repro_out = Path(tmp) / "repro.json"

            bridge.explore_report = {
                "name": "cladefs-explore-full_chaos",
                "mode": "guided",
                "workers": 4,
                "total_branches": 20,
                "passed": 20,
                "failed": 0,
                "elapsed_ms": 10000,
                "branches_per_sec": 30.0,
                "avg_rewind_ms": 2.1,
                "features": 100,
                "state_features": 12,
                "cross_node_state_pairs": 7,
                "sched_fuzz_events": 1234,
                "trigger_probes": list(explore.DEFAULT_TRIGGER_PROBES),
                "buggify_sites": 15,
                "probes": ["fdisk_commit"],
                "unreached_probes": ["extra_probe"],
                "outcomes": [
                    {"passed": True, "depth": 3, "max_probes": {"chaos_ops_completed": 150}},
                    {"passed": True, "depth": 2, "max_probes": {"chaos_ops_completed": 250}},
                ],
            }
            bridge.explore_artifacts = {
                "report.html": b"<html>ok</html>",
                "repro.json": b'{"seed":1}',
            }

            sha = "b" * 64
            args = explore.parse_args(
                [
                    "--backend",
                    "hotbed",
                    "--hotbed-url",
                    bridge.url,
                    "--suite",
                    "full_chaos",
                    "--rootfs",
                    str(snap_file),
                    "--shards",
                    "2",
                    "--node",
                    "vultr-ord-b92f",
                    "--sites-from",
                    str(elf),
                    "--known-probe",
                    "manual_probe",
                    "--override-falsim",
                    f"https://example.com/falsim#{sha}",
                    "--report-out",
                    str(report_out),
                    "--report-html",
                    str(report_html),
                    "--repro-out",
                    str(repro_out),
                    "--branches",
                    "20",
                    "--time-budget-s",
                    "30",
                ]
            )
            rc = asyncio.run(explore.run_explore(args))
            self.assertEqual(rc, 0)
            self.assertEqual(len(bridge.explore_calls), 1)
            req = bridge.explore_calls[0]
            self.assertEqual(req["shards"], 2)
            self.assertEqual(req["node"], "vultr-ord-b92f")
            self.assertGreaterEqual(req["mem_bytes"], 4 << 30)
            self.assertGreater(
                explore.estimate_hotbed_mem_bytes(req["spec"], 8),
                explore.estimate_hotbed_mem_bytes(req["spec"], 4),
            )
            self.assertGreater(explore.estimate_hotbed_mem_bytes(req["spec"], 4), 4 << 30)
            # Whole-shard timeout must cover budget + branch wall timeout + margin (not just wall_timeout_s).
            self.assertEqual(req["timeout_seconds"], 30 + args.wall_timeout_s + 180)
            long_args = explore.parse_args(
                [
                    "--backend",
                    "hotbed",
                    "--suite",
                    "full_chaos",
                    "--time-budget-s",
                    "600",
                    "--wall-timeout-s",
                    "300",
                    "--minimize",
                    "--minimize-budget-ms",
                    "45000",
                ]
            )
            self.assertEqual(explore.estimate_hotbed_timeout_seconds(long_args), 600 + 45 + 300 + 180)
            branch_only_args = explore.parse_args(
                ["--backend", "hotbed", "--suite", "full_chaos", "--time-budget-s", "0", "--branches", "50"]
            )
            self.assertIsNone(explore.estimate_hotbed_timeout_seconds(branch_only_args))
            self.assertEqual(req["known_probes"], ["extra_probe", "fdisk_commit", "manual_probe"])
            self.assertEqual(req["override"]["falsim"]["sha256"], sha)
            self.assertEqual(req["spec"]["nodes"][0]["root"], "cladefs-snap://fsnap-42")
            self.assertEqual(req["spec"]["nodes"][0]["root_hash"], "sha256:deadbeef")
            self.assertEqual(req["options"]["epoch"], explore.EPOCH_NOV_2026)
            self.assertEqual(req["options"]["warm_until_signal"], "setup_complete")
            self.assertEqual(req["options"]["sched_fuzz_ppm"], 100_000)
            self.assertEqual(req["options"]["trigger_probes"], list(explore.DEFAULT_TRIGGER_PROBES))
            self.assertEqual(
                req["options"]["disk_faults"],
                {
                    "read_latency_us": 20,
                    "write_latency_us": 50,
                    "flush_latency_us": 200,
                    "jitter_us": 50,
                    "torn_write_on_crash_ppm": 400_000,
                    "partial_flush_on_crash_ppm": 400_000,
                    "io_error_ppm": 0,
                    "arm_after_mount": True,
                },
            )
            custom_args = explore.parse_args(
                [
                    "--suite",
                    "full_chaos",
                    "--sched-fuzz-ppm",
                    "0",
                    "--no-default-trigger-probes",
                    "--trigger-probe",
                    "fdisk_*",
                    "--trigger-probe",
                    "syscall:futex",
                    "--no-disk-arm-after-mount",
                    "--disk-fail-writes-only",
                ]
            )
            custom_triggers = explore.resolve_trigger_probes(custom_args)
            self.assertEqual(custom_triggers, ["fdisk_*", "syscall:futex"])
            custom_opts = explore.build_explore_options(
                custom_args,
                {"warm_until_signal": "setup_complete"},
                "services",
                None,
                trigger_probes=custom_triggers,
            )
            self.assertNotIn("sched_fuzz_ppm", custom_opts)
            self.assertEqual(custom_opts["trigger_probes"], ["fdisk_*", "syscall:futex"])
            self.assertNotIn("arm_after_mount", custom_opts["disk_faults"])
            self.assertTrue(custom_opts["disk_faults"]["fail_writes_only"])
            self.assertEqual(report_html.read_bytes(), b"<html>ok</html>")
            self.assertEqual(repro_out.read_bytes(), b'{"seed":1}')
            saved = json.loads(report_out.read_text())
            self.assertEqual(saved["real_failures_count"], 0)
            self.assertEqual(saved["aggregate_max_probes"], {"chaos_ops_completed": 400})
            self.assertEqual(saved["total_chaos_ops"], 400)
            self.assertEqual(saved["chaos_ops_per_sec"], 40.0)

            # Hotbed backend must refuse --corpus-in/--corpus-out until Hotbed supports corpus I/O.
            corpus_args = explore.parse_args(
                [
                    "--backend",
                    "hotbed",
                    "--hotbed-url",
                    bridge.url,
                    "--suite",
                    "full_chaos",
                    "--rootfs",
                    str(snap_file),
                    "--corpus-out",
                    str(Path(tmp) / "corpus.json"),
                ]
            )
            with self.assertRaises(SystemExit):
                asyncio.run(explore.run_explore(corpus_args))

            # Local backend must refuse cladefs-snap:// refs.
            local_args = explore.parse_args(
                ["--backend", "local", "--rootfs", str(snap_file), "--suite", "full_chaos"]
            )
            with self.assertRaises(SystemExit):
                explore.resolve_rootfs(local_args, "local")

            # Strict property failure must fail exploration even with passing branches.
            bridge.explore_report = dict(
                bridge.explore_report,
                properties_failed=True,
                unmet_properties=["sometimes_rebalance"],
            )
            self.assertEqual(asyncio.run(explore.run_explore(args)), 1)

            # Hotbed --run-once must require ClusterVerdict.state == "passed".
            once_args = explore.parse_args(
                [
                    "--backend",
                    "hotbed",
                    "--hotbed-url",
                    bridge.url,
                    "--suite",
                    "full_chaos",
                    "--rootfs",
                    str(snap_file),
                    "--run-once",
                ]
            )
            for verdict, expected_rc in [
                ({"state": "passed"}, 0),
                ({"state": "failed", "reasons": ["driver exited 1"]}, 1),
                ({"state": "unfinished", "reason": "timeout"}, 1),
                (None, 1),
            ]:
                bridge.explore_report = {"id": "run-1", "verdict": verdict}
                self.assertEqual(asyncio.run(explore.run_once(once_args)), expected_rc, verdict)

    def test_shell_scripts_have_valid_bash_syntax(self) -> None:
        for script in (
            "build_rootfs.sh",
            "run_kvm_explore.sh",
            "guest/host_explore.sh",
            "guest/driver_explore.sh",
            "guest/vm_handover_driver.sh",
        ):
            shell = "sh" if script.startswith("guest/") else "bash"
            proc = subprocess.run(
                [shell, "-n", str(TOOLS_FALSIM / script)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, f"{script}: {proc.stderr}")


if __name__ == "__main__":
    unittest.main()
