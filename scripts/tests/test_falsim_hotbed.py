#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Tests for tools/falsim Hotbed L0 bridge & incremental CladeFS snapshot rootfs sync."""

from __future__ import annotations

import email.parser
import email.policy
import hashlib
import http.server
import importlib.util
import io
import json
import os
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


def _parse_multipart(content_type: str, body: bytes) -> dict[str, bytes]:
    raw = f"Content-Type: {content_type}\r\nMIME-Version: 1.0\r\n\r\n".encode("utf-8") + body
    msg = email.parser.BytesParser(policy=email.policy.default).parsebytes(raw)
    parts: dict[str, bytes] = {}
    for part in msg.iter_parts():
        name = part.get_param("name", header="content-disposition")
        if name:
            parts[name] = part.get_payload(decode=True) or b""
    return parts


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


class FalsimRunnerScriptsTest(unittest.TestCase):
    def test_run_kvm_explore_is_thin_vitest_wrapper_using_npm_falsim(self) -> None:
        runner = (TOOLS_FALSIM / "run_kvm_explore.sh").read_text(encoding="utf-8")
        self.assertIn("bazel run //tools/falsim:vitest", runner)
        for forbidden in (
            "PINNED_FALSIM_REV",
            "git clone",
            "cargo build",
            "nix build",
            "prebuilt.py",
            "explore.py",
            "run_suites.ts",
            "sdk/python",
            "uv run",
        ):
            self.assertNotIn(forbidden, runner)
        self.assertFalse((TOOLS_FALSIM / "explore.py").exists())
        self.assertFalse((TOOLS_FALSIM / "prebuilt.py").exists())
        self.assertFalse((TOOLS_FALSIM / "run_suites.ts").exists())
        self.assertFalse((TOOLS_FALSIM / "kvm.test.ts").exists())
        self.assertTrue((TOOLS_FALSIM / "explore.ts").is_file())
        self.assertTrue((TOOLS_FALSIM / "explore.test.ts").is_file())

    def test_ci_falsim_smoke_runs_vitest_with_npm_release_cache_and_no_nix(self) -> None:
        ci_text = (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
        marker = "\n  falsim-smoke:\n"
        self.assertIn(marker, ci_text)
        job = ci_text.split(marker, 1)[1].split("\n  musl-release:\n", 1)[0]
        self.assertNotIn("nix-bin", job)
        self.assertNotIn("prebuilt.py", job)
        self.assertNotIn("src/target/release", job)
        self.assertIn("falsim-v3-", job)
        self.assertIn("tools/falsim/package.json", job)
        self.assertIn("tools/falsim/pnpm-lock.yaml", job)
        self.assertIn("bazel run //tools/falsim:vitest -- --run -t uffd_commit_vq", job)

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
