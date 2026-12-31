#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Tests for tools/falsim/prebuilt.py, run_kvm_explore.sh prebuilt wiring, and ci.yml falsim-smoke."""

from __future__ import annotations

import concurrent.futures
import hashlib
import http.server
import importlib.util
import json
import os
import stat
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
TOOLS_FALSIM = REPO_ROOT / "tools" / "falsim"
CI_YML = REPO_ROOT / ".github" / "workflows" / "ci.yml"


def _load_module(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


prebuilt = _load_module("falsim_prebuilt", TOOLS_FALSIM / "prebuilt.py")


def _make_release_files(
    *,
    tag: str,
    commit: str,
    bin_bytes: bytes = b"#!/bin/sh\necho fake-falsim\n",
    kernel_bytes: bytes = b"FAKE-VMLINUX-DATA" * 16,
    initrd_bytes: bytes = b"FAKE-INITRD-DATA" * 16,
    extra_sums_lines: tuple[str, ...] = (),
) -> dict[str, bytes]:
    assets_data = {
        "falsim-linux-amd64": bin_bytes,
        "vmlinux-linux-amd64": kernel_bytes,
        "initrd-linux-amd64": initrd_bytes,
    }
    manifest_assets = {}
    sums_lines = []
    for name, data in assets_data.items():
        digest = hashlib.sha256(data).hexdigest()
        manifest_assets[name] = {"sha256": digest, "size": len(data)}
        sums_lines.append(f"{digest}  {name}")
    # Include arm64 and archive entries like real Falsim releases to verify subset verification.
    arm_digest = hashlib.sha256(b"arm64-placeholder").hexdigest()
    manifest_assets["falsim-linux-arm64"] = {"sha256": arm_digest, "size": 17}
    sums_lines.append(f"{arm_digest}  falsim-linux-arm64")
    sums_lines.extend(extra_sums_lines)

    manifest = {
        "schema_version": 1,
        "mode": "snapshot" if tag.startswith("sha-") else "release",
        "tag": tag,
        "version": "0.2.0",
        "commit": commit,
        "short_commit": commit[:12],
        "assets": manifest_assets,
    }
    files = dict(assets_data)
    files["SHA256SUMS"] = ("\n".join(sums_lines) + "\n").encode("utf-8")
    files["manifest.json"] = json.dumps(manifest, indent=2).encode("utf-8")
    return files


class _MockReleaseServer:
    """In-process HTTP server mimicking GitHub Releases `/<tag>/<asset>`."""

    def __init__(self) -> None:
        self.routes: dict[str, tuple[int, bytes] | list[tuple[int, bytes]]] = {}
        self.requests: list[str] = []
        self._lock = threading.Lock()
        server_ref = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args) -> None:  # noqa: A002
                pass

            def do_GET(self) -> None:  # noqa: N802
                with server_ref._lock:
                    server_ref.requests.append(self.path)
                    entry = server_ref.routes.get(self.path)
                    if isinstance(entry, list):
                        code, body = entry.pop(0) if len(entry) > 1 else entry[0]
                    elif entry is not None:
                        code, body = entry
                    else:
                        code, body = 404, b"not found"
                self.send_response(code)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        self._httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.base_url = f"http://127.0.0.1:{self._httpd.server_address[1]}"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)

    def add_release(self, tag: str, files: dict[str, bytes]) -> None:
        for name, data in files.items():
            self.routes[f"/{tag}/{name}"] = (200, data)

    def __enter__(self) -> "_MockReleaseServer":
        self._thread.start()
        return self

    def __exit__(self, *args) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()
        self._thread.join(timeout=5)


class TestPrebuiltFalsim(unittest.TestCase):
    def _run_cli(
        self,
        *,
        rev: str,
        cache_dir: Path,
        base_url: str | None,
        git_url: str = "https://github.com/semistrict/falsim.git",
        retries: int = 1,
    ) -> subprocess.CompletedProcess[str]:
        cmd = [
            sys.executable,
            str(TOOLS_FALSIM / "prebuilt.py"),
            "--rev",
            rev,
            "--cache-dir",
            str(cache_dir),
            "--git-url",
            git_url,
            "--retries",
            str(retries),
        ]
        if base_url is not None:
            cmd.extend(["--release-base-url", base_url])
        return subprocess.run(cmd, capture_output=True, text=True, check=False)

    def test_download_verify_stage_and_cache_hit_by_commit_sha(self) -> None:
        commit = "3bbcff25f8a615534fd0df42b4025972bbe6f1df"
        tag = f"sha-{commit[:12]}"
        files = _make_release_files(tag=tag, commit=commit)
        with _MockReleaseServer() as srv, tempfile.TemporaryDirectory() as tmp:
            srv.add_release(tag, files)
            cache = Path(tmp) / "cache"

            # First call downloads and stages atomically (also checks uppercase SHA normalization).
            proc = self._run_cli(rev=commit.upper(), cache_dir=cache, base_url=srv.base_url)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            lines = proc.stdout.strip().splitlines()
            self.assertEqual(len(lines), 5)
            bin_path, kernel_path, initrd_path, out_commit, out_tag = lines
            self.assertEqual(out_commit, commit)
            self.assertEqual(out_tag, tag)
            self.assertEqual(Path(bin_path).read_bytes(), files["falsim-linux-amd64"])
            self.assertEqual(Path(kernel_path).read_bytes(), files["vmlinux-linux-amd64"])
            self.assertEqual(Path(initrd_path).read_bytes(), files["initrd-linux-amd64"])
            self.assertEqual(stat.S_IMODE(Path(bin_path).stat().st_mode), 0o755)
            self.assertEqual(len(srv.requests), 5)
            self.assertEqual(list((cache / "prebuilt").glob(".stage-*")), [])

            # Second call is a pure cache hit with zero HTTP requests.
            srv.requests.clear()
            proc2 = self._run_cli(rev=commit, cache_dir=cache, base_url=srv.base_url)
            self.assertEqual(proc2.returncode, 0, proc2.stderr)
            self.assertEqual(proc2.stdout, proc.stdout)
            self.assertEqual(srv.requests, [])
            self.assertIn("Reusing prebuilt Falsim", proc2.stderr)

    def test_version_tag_and_sha_tag_resolution(self) -> None:
        commit = "aa11bb22cc33dd44ee55ff6677889900aabbccdd"
        with _MockReleaseServer() as srv, tempfile.TemporaryDirectory() as tmp:
            srv.add_release("v0.3.0", _make_release_files(tag="v0.3.0", commit=commit))
            srv.add_release(
                f"sha-{commit[:12]}",
                _make_release_files(tag=f"sha-{commit[:12]}", commit=commit),
            )
            cache = Path(tmp) / "cache"

            for rev in ("v0.3.0", f"sha-{commit[:12]}"):
                proc = self._run_cli(rev=rev, cache_dir=cache, base_url=srv.base_url)
                self.assertEqual(proc.returncode, 0, f"{rev}: {proc.stderr}")
                lines = proc.stdout.strip().splitlines()
                self.assertEqual(lines[3], commit)
                self.assertEqual(lines[4], rev)

    def test_main_resolves_via_git_ls_remote(self) -> None:
        with _MockReleaseServer() as srv, tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "fake-falsim-git"
            repo.mkdir()
            env = {
                **os.environ,
                "GIT_AUTHOR_NAME": "test",
                "GIT_AUTHOR_EMAIL": "test@example.com",
                "GIT_COMMITTER_NAME": "test",
                "GIT_COMMITTER_EMAIL": "test@example.com",
            }
            subprocess.run(["git", "init", "-q", "-b", "main"], cwd=repo, check=True)
            (repo / "README.md").write_text("hi\n", encoding="utf-8")
            subprocess.run(["git", "add", "README.md"], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=repo, env=env, check=True)
            head = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=repo, text=True
            ).strip()

            tag = f"sha-{head[:12]}"
            srv.add_release(tag, _make_release_files(tag=tag, commit=head))

            proc = self._run_cli(
                rev="main",
                cache_dir=Path(tmp) / "cache",
                base_url=srv.base_url,
                git_url=str(repo),
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            lines = proc.stdout.strip().splitlines()
            self.assertEqual(lines[3], head)
            self.assertEqual(lines[4], tag)

    def test_fallback_exit_10_on_404_or_non_release_rev_or_custom_git_url(self) -> None:
        commit = "41e27b3b8d1ad2fd784c492aeeb4116698930f9c"
        with _MockReleaseServer() as srv, tempfile.TemporaryDirectory() as tmp:
            cache = Path(tmp) / "cache"

            # 404 on manifest.json -> clean fallback (exit 10), no leftover stage dirs.
            proc = self._run_cli(rev=commit, cache_dir=cache, base_url=srv.base_url)
            self.assertEqual(proc.returncode, prebuilt.EXIT_FALLBACK_NOT_AVAILABLE, proc.stderr)
            self.assertEqual(list((cache / "prebuilt").glob(".stage-*")), [])

            # Branch name / short SHA -> clean fallback without hitting network.
            srv.requests.clear()
            for rev in ("feature/custom-branch", "41e27b3b", "v2/experiment"):
                proc = self._run_cli(rev=rev, cache_dir=cache, base_url=srv.base_url)
                self.assertEqual(
                    proc.returncode, prebuilt.EXIT_FALLBACK_NOT_AVAILABLE, f"{rev}: {proc.stderr}"
                )
            self.assertEqual(srv.requests, [])

            # Custom FALSIM_GIT_URL without FALSIM_RELEASE_BASE_URL -> clean fallback.
            proc = self._run_cli(
                rev=commit,
                cache_dir=cache,
                base_url=None,
                git_url="https://github.com/someone-else/falsim-fork.git",
            )
            self.assertEqual(proc.returncode, prebuilt.EXIT_FALLBACK_NOT_AVAILABLE, proc.stderr)

    def test_hard_fail_on_tampering_mismatch_incomplete_release_and_non_404(self) -> None:
        commit = "1111222233334444555566667777888899990000"
        other_commit = "111122223333ffffffffffffffffffffffffffff"
        tag = f"sha-{commit[:12]}"

        with tempfile.TemporaryDirectory() as tmp:
            # 1. Manifest commit mismatch (prefix collision) fails before fetching binaries.
            with _MockReleaseServer() as srv:
                srv.add_release(tag, _make_release_files(tag=tag, commit=other_commit))
                cache = Path(tmp) / "c1"
                proc = self._run_cli(rev=commit, cache_dir=cache, base_url=srv.base_url)
                self.assertEqual(proc.returncode, prebuilt.EXIT_ERROR)
                self.assertIn("commit mismatch", proc.stderr)
                self.assertEqual(srv.requests, [f"/{tag}/manifest.json"])

            # 2. Corrupted binary bytes fail checksum loudly and never promote to cache.
            with _MockReleaseServer() as srv:
                files = _make_release_files(tag=tag, commit=commit)
                files["falsim-linux-amd64"] = b"X" * len(files["falsim-linux-amd64"])
                srv.add_release(tag, files)
                cache = Path(tmp) / "c2"
                proc = self._run_cli(rev=commit, cache_dir=cache, base_url=srv.base_url)
                self.assertEqual(proc.returncode, prebuilt.EXIT_ERROR)
                self.assertIn("SHA-256 mismatch", proc.stderr)
                self.assertFalse((cache / "prebuilt" / commit).exists())
                self.assertEqual(list((cache / "prebuilt").glob(".stage-*")), [])

            # 3. SHA256SUMS missing a required asset fails loudly.
            with _MockReleaseServer() as srv:
                files = _make_release_files(tag=tag, commit=commit)
                filtered = [
                    line
                    for line in files["SHA256SUMS"].decode().splitlines()
                    if "falsim-linux-amd64" not in line
                ]
                files["SHA256SUMS"] = ("\n".join(filtered) + "\n").encode()
                srv.add_release(tag, files)
                cache = Path(tmp) / "c3"
                proc = self._run_cli(rev=commit, cache_dir=cache, base_url=srv.base_url)
                self.assertEqual(proc.returncode, prebuilt.EXIT_ERROR)
                self.assertIn("missing required asset", proc.stderr)

            # 4. SHA256SUMS with path traversal filename fails loudly.
            with _MockReleaseServer() as srv:
                files = _make_release_files(
                    tag=tag,
                    commit=commit,
                    extra_sums_lines=(f"{'0' * 64}  ../escape",),
                )
                srv.add_release(tag, files)
                cache = Path(tmp) / "c4"
                proc = self._run_cli(rev=commit, cache_dir=cache, base_url=srv.base_url)
                self.assertEqual(proc.returncode, prebuilt.EXIT_ERROR)
                self.assertIn("unsafe filename", proc.stderr)

            # 5. Incomplete release (manifest 200, asset 404) fails loudly instead of falling back.
            with _MockReleaseServer() as srv:
                files = _make_release_files(tag=tag, commit=commit)
                del files["initrd-linux-amd64"]
                srv.add_release(tag, files)
                cache = Path(tmp) / "c5"
                proc = self._run_cli(rev=commit, cache_dir=cache, base_url=srv.base_url)
                self.assertEqual(proc.returncode, prebuilt.EXIT_ERROR)
                self.assertIn("HTTP 404", proc.stderr)

            # 6. Non-404 HTTP error (500) fails loudly instead of falling back.
            with _MockReleaseServer() as srv:
                srv.routes[f"/{tag}/manifest.json"] = (500, b"boom")
                cache = Path(tmp) / "c6"
                proc = self._run_cli(rev=commit, cache_dir=cache, base_url=srv.base_url)
                self.assertEqual(proc.returncode, prebuilt.EXIT_ERROR)
                self.assertIn("HTTP 500", proc.stderr)

            # 7. Path traversal in FALSIM_REV fails loudly.
            proc = self._run_cli(
                rev="sha-../evil", cache_dir=Path(tmp) / "c7", base_url="http://127.0.0.1:1"
            )
            self.assertEqual(proc.returncode, prebuilt.EXIT_ERROR)

    def test_tampered_cache_entry_fails_loudly_and_transient_503_retries(self) -> None:
        commit = "abcdef0123456789abcdef0123456789abcdef01"
        tag = f"sha-{commit[:12]}"
        files = _make_release_files(tag=tag, commit=commit)
        with _MockReleaseServer() as srv, tempfile.TemporaryDirectory() as tmp:
            srv.add_release(tag, files)
            # First request to manifest.json returns transient 503, second returns 200.
            srv.routes[f"/{tag}/manifest.json"] = [(503, b"try again"), (200, files["manifest.json"])]
            cache = Path(tmp) / "cache"

            res = prebuilt.ensure_prebuilt(
                rev=commit,
                cache_dir=cache,
                git_url="https://github.com/semistrict/falsim.git",
                release_base_url=srv.base_url,
                retries=2,
            )
            self.assertFalse(res.cache_hit)
            self.assertEqual(res.commit, commit)

            # Tamper with cached binary on disk -> next call MUST fail loudly.
            res.falsim_bin.write_bytes(b"T" * res.falsim_bin.stat().st_size)
            with self.assertRaises(prebuilt.PrebuiltError):
                prebuilt.ensure_prebuilt(
                    rev=commit,
                    cache_dir=cache,
                    git_url="https://github.com/semistrict/falsim.git",
                    release_base_url=srv.base_url,
                    retries=1,
                )

    def test_concurrent_staging_race_is_safe(self) -> None:
        commit = "deadbeefcafebabedeadbeefcafebabedeadbeef"
        tag = f"sha-{commit[:12]}"
        files = _make_release_files(tag=tag, commit=commit)
        with _MockReleaseServer() as srv, tempfile.TemporaryDirectory() as tmp:
            srv.add_release(tag, files)
            cache = Path(tmp) / "cache"

            def worker() -> prebuilt.PrebuiltResult:
                return prebuilt.ensure_prebuilt(
                    rev=commit,
                    cache_dir=cache,
                    git_url="https://github.com/semistrict/falsim.git",
                    release_base_url=srv.base_url,
                    retries=1,
                )

            with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
                results = [fut.result() for fut in [pool.submit(worker) for _ in range(4)]]
            for res in results:
                self.assertEqual(res.commit, commit)
                self.assertTrue(res.falsim_bin.is_file())
                self.assertTrue(res.kernel.is_file())
                self.assertTrue(res.initrd.is_file())
            self.assertEqual(list((cache / "prebuilt").glob(".stage-*")), [])

    def test_ci_falsim_smoke_avoids_upfront_nix_and_keys_cache_on_npm_lock(self) -> None:
        ci_text = CI_YML.read_text(encoding="utf-8")
        marker = "\n  falsim-smoke:\n"
        self.assertIn(marker, ci_text)
        job = ci_text.split(marker, 1)[1].split("\n  musl-release:\n", 1)[0]
        self.assertNotIn("nix-bin", job.split("packages:", 1)[1].splitlines()[0])
        cache_key = next(line for line in job.splitlines() if "key: falsim-v3-" in line)
        self.assertIn("tools/falsim/package-lock.json", cache_key)
        self.assertIn("tools/falsim/run_kvm_explore.sh", cache_key)

        proc = subprocess.run(
            ["bash", "-n", str(TOOLS_FALSIM / "run_kvm_explore.sh")],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)


if __name__ == "__main__":
    unittest.main()
