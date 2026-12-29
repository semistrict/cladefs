#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Downloads, SHA-256-verifies, and atomically caches prebuilt Falsim release artifacts.

Implements the downstream contract documented in `semistrict/falsim` `docs/releases.md`:
  - Download URL layout: `https://github.com/semistrict/falsim/releases/download/<tag>/<asset>`
  - Linux `x86_64` assets: `falsim-linux-amd64`, `vmlinux-linux-amd64`, `initrd-linux-amd64`,
    plus `SHA256SUMS` and `manifest.json` (`schema_version == 1`).

Exit codes:
  0   Prebuilt artifacts are verified and ready in the cache. Prints 5 lines to stdout:
        1. path to `falsim-linux-amd64` (mode 0755)
        2. path to `vmlinux-linux-amd64`
        3. path to `initrd-linux-amd64`
        4. full 40-char commit SHA from `manifest.json`
        5. resolved release tag
  10  Prebuilt release is unavailable for this revision (HTTP 404 on `manifest.json`,
      non-release `FALSIM_REV`, or non-default `FALSIM_GIT_URL` without an explicit
      `--release-base-url`). Callers should fall back to building from source.
  1   Verification failure, corrupted checksum, manifest commit/tag mismatch, incomplete
      release, or non-404 network error. Callers MUST fail loudly without falling back.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Callable

EXIT_OK = 0
EXIT_ERROR = 1
EXIT_FALLBACK_NOT_AVAILABLE = 10

DEFAULT_GIT_URLS = frozenset({
    "https://github.com/semistrict/falsim.git",
    "https://github.com/semistrict/falsim",
    "git@github.com:semistrict/falsim.git",
    "git@github.com:semistrict/falsim",
})
DEFAULT_RELEASE_BASE_URL = "https://github.com/semistrict/falsim/releases/download"

ASSETS_X86_64 = (
    "falsim-linux-amd64",
    "vmlinux-linux-amd64",
    "initrd-linux-amd64",
)

MAX_META_BYTES = 1 * 1024 * 1024
MAX_ASSET_BYTES = 512 * 1024 * 1024
DOWNLOAD_CHUNK_BYTES = 256 * 1024
DEFAULT_TIMEOUT_S = 60.0
DEFAULT_RETRIES = 3
RETRYABLE_HTTP_CODES = frozenset({429, 500, 502, 503, 504})

SHA40_RE = re.compile(r"^[0-9a-f]{40}$")
SHA64_RE = re.compile(r"^[0-9a-f]{64}$")
SHA_TAG_RE = re.compile(r"^sha-([0-9a-f]{12})$")
VERSION_TAG_RE = re.compile(r"^v[0-9][A-Za-z0-9._+-]*$")
SHA256SUM_LINE_RE = re.compile(r"^([0-9a-f]{64}) [ *](.+)$")


class PrebuiltError(RuntimeError):
    """Hard failure (tampering, checksum/commit mismatch, incomplete release, network error)."""


class PrebuiltUnavailable(RuntimeError):
    """Legitimate absence of a prebuilt release (caller may fall back to source build)."""


@dataclass(frozen=True)
class ReleaseTarget:
    tag: str
    expected_commit: str | None
    cache_key: str


@dataclass(frozen=True)
class PrebuiltResult:
    falsim_bin: Path
    kernel: Path
    initrd: Path
    commit: str
    tag: str
    cache_hit: bool


def resolve_release_base_url(git_url: str, release_base_url: str | None) -> str | None:
    """Returns the GitHub Releases base URL, or None if git_url points elsewhere."""
    if release_base_url and release_base_url.strip():
        return release_base_url.strip().rstrip("/")
    normalized = git_url.strip().rstrip("/")
    if normalized in DEFAULT_GIT_URLS:
        return DEFAULT_RELEASE_BASE_URL
    return None


def resolve_main_commit(git_url: str) -> str:
    """Resolves `refs/heads/main` at `git_url` to a 40-char lowercase hex commit SHA."""
    proc = subprocess.run(
        ["git", "ls-remote", "--", git_url, "refs/heads/main"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        detail = proc.stderr.strip() or proc.stdout.strip() or f"exit {proc.returncode}"
        raise PrebuiltError(f"git ls-remote failed for {git_url} refs/heads/main: {detail}")
    for line in proc.stdout.splitlines():
        parts = line.split()
        if len(parts) >= 2 and parts[1] == "refs/heads/main":
            sha = parts[0].strip().lower()
            if SHA40_RE.fullmatch(sha):
                return sha
            raise PrebuiltError(f"git ls-remote returned invalid SHA for main: {parts[0]!r}")
    raise PrebuiltError(f"git ls-remote found no refs/heads/main at {git_url}")


def resolve_target(
    rev: str,
    git_url: str,
    *,
    main_resolver: Callable[[str], str] = resolve_main_commit,
) -> ReleaseTarget:
    """Maps `FALSIM_REV` to a release tag, optional expected commit, and cache key."""
    raw = rev.strip()
    if not raw:
        raise PrebuiltUnavailable("empty FALSIM_REV")
    if ".." in raw:
        raise PrebuiltError(f"invalid FALSIM_REV containing '..': {raw!r}")

    if raw == "main":
        sha = main_resolver(git_url).strip().lower()
        if not SHA40_RE.fullmatch(sha):
            raise PrebuiltError(f"resolved main commit is not a 40-char hex SHA: {sha!r}")
        return ReleaseTarget(tag=f"sha-{sha[:12]}", expected_commit=sha, cache_key=sha)

    lower = raw.lower()
    if SHA40_RE.fullmatch(lower):
        return ReleaseTarget(tag=f"sha-{lower[:12]}", expected_commit=lower, cache_key=lower)

    if SHA_TAG_RE.fullmatch(raw) or VERSION_TAG_RE.fullmatch(raw):
        return ReleaseTarget(tag=raw, expected_commit=None, cache_key=raw)

    raise PrebuiltUnavailable(
        f"FALSIM_REV={raw!r} is not a 40-char commit SHA, v* tag, sha-* tag, or 'main'"
    )


def parse_and_validate_manifest(
    raw: bytes,
    *,
    tag: str,
    expected_commit: str | None,
) -> dict:
    """Parses and validates `manifest.json` against the requested tag and optional commit SHA."""
    try:
        data = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise PrebuiltError(f"invalid manifest.json: {exc}") from exc

    if not isinstance(data, dict):
        raise PrebuiltError("manifest.json must be a JSON object")
    if data.get("schema_version") != 1:
        raise PrebuiltError(
            f"unsupported manifest.json schema_version: {data.get('schema_version')!r} (expected 1)"
        )
    if data.get("tag") != tag:
        raise PrebuiltError(
            f"manifest.json tag mismatch: got {data.get('tag')!r}, expected {tag!r}"
        )

    commit = data.get("commit")
    if not isinstance(commit, str) or not SHA40_RE.fullmatch(commit):
        raise PrebuiltError(f"manifest.json has invalid commit: {commit!r}")
    if expected_commit is not None and commit != expected_commit:
        raise PrebuiltError(
            f"manifest.json commit mismatch for tag {tag}: got {commit}, expected {expected_commit}"
        )
    sha_match = SHA_TAG_RE.fullmatch(tag)
    if sha_match and not commit.startswith(sha_match.group(1)):
        raise PrebuiltError(
            f"manifest.json commit {commit} does not match snapshot tag prefix {tag}"
        )

    assets = data.get("assets")
    if not isinstance(assets, dict):
        raise PrebuiltError("manifest.json is missing an 'assets' object")
    for name in ASSETS_X86_64:
        entry = assets.get(name)
        if not isinstance(entry, dict):
            raise PrebuiltError(f"manifest.json is missing asset entry {name!r}")
        sha256 = entry.get("sha256")
        size = entry.get("size")
        if not isinstance(sha256, str) or not SHA64_RE.fullmatch(sha256):
            raise PrebuiltError(f"manifest.json has invalid sha256 for {name!r}: {sha256!r}")
        if not isinstance(size, int) or isinstance(size, bool) or size <= 0 or size > MAX_ASSET_BYTES:
            raise PrebuiltError(f"manifest.json has invalid size for {name!r}: {size!r}")

    return data


def parse_sha256sums(raw: bytes) -> dict[str, str]:
    """Parses GNU `SHA256SUMS`, rejecting malformed lines, duplicates, or missing required assets."""
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise PrebuiltError(f"SHA256SUMS is not valid UTF-8: {exc}") from exc

    entries: dict[str, str] = {}
    for lineno, line in enumerate(text.splitlines(), start=1):
        if not line.strip():
            continue
        m = SHA256SUM_LINE_RE.fullmatch(line)
        if not m:
            raise PrebuiltError(f"malformed SHA256SUMS line {lineno}: {line!r}")
        digest, filename = m.group(1), m.group(2)
        if "/" in filename or "\\" in filename or filename in (".", ".."):
            raise PrebuiltError(f"unsafe filename in SHA256SUMS line {lineno}: {filename!r}")
        if filename in entries:
            raise PrebuiltError(f"duplicate SHA256SUMS entry for {filename!r}")
        entries[filename] = digest

    for name in ASSETS_X86_64:
        if name not in entries:
            raise PrebuiltError(f"SHA256SUMS is missing required asset {name!r}")
    return entries


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(DOWNLOAD_CHUNK_BYTES)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def _gnu_sha256sum_supports_ignore_missing() -> bool:
    exe = shutil.which("sha256sum")
    if not exe:
        return False
    proc = subprocess.run([exe, "--help"], capture_output=True, text=True, check=False)
    return "--ignore-missing" in (proc.stdout + proc.stderr)


def verify_directory(
    directory: Path,
    *,
    tag: str,
    expected_commit: str | None,
    run_sha256sum_cli: bool = True,
) -> dict:
    """Verifies `manifest.json`, `SHA256SUMS`, file sizes, and SHA-256 digests in `directory`."""
    manifest_path = directory / "manifest.json"
    sums_path = directory / "SHA256SUMS"
    if not manifest_path.is_file():
        raise PrebuiltError(f"missing {manifest_path}")
    if not sums_path.is_file():
        raise PrebuiltError(f"missing {sums_path}")

    manifest = parse_and_validate_manifest(
        manifest_path.read_bytes(),
        tag=tag,
        expected_commit=expected_commit,
    )
    sums = parse_sha256sums(sums_path.read_bytes())

    for name in ASSETS_X86_64:
        asset_path = directory / name
        if not asset_path.is_file():
            raise PrebuiltError(f"missing required asset {asset_path}")
        expected_sha = manifest["assets"][name]["sha256"]
        expected_size = manifest["assets"][name]["size"]
        if sums[name] != expected_sha:
            raise PrebuiltError(
                f"checksum mismatch between SHA256SUMS ({sums[name]}) and manifest.json "
                f"({expected_sha}) for {name}"
            )
        actual_size = asset_path.stat().st_size
        if actual_size != expected_size:
            raise PrebuiltError(
                f"size mismatch for {name}: got {actual_size} bytes, expected {expected_size}"
            )
        actual_sha = _sha256_file(asset_path)
        if actual_sha != expected_sha:
            raise PrebuiltError(
                f"SHA-256 mismatch for {name}: got {actual_sha}, expected {expected_sha}"
            )

    if run_sha256sum_cli and _gnu_sha256sum_supports_ignore_missing():
        proc = subprocess.run(
            ["sha256sum", "-c", "--ignore-missing", "SHA256SUMS"],
            cwd=directory,
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode != 0:
            detail = (proc.stderr or proc.stdout).strip()
            raise PrebuiltError(f"sha256sum -c --ignore-missing SHA256SUMS failed: {detail}")

    return manifest


def _http_opener() -> urllib.request.OpenerDirector:
    """HTTP/HTTPS-only opener (refuses file:// or ftp:// redirects)."""
    return urllib.request.build_opener(
        urllib.request.ProxyHandler(),
        urllib.request.HTTPHandler(),
        urllib.request.HTTPSHandler(),
        urllib.request.HTTPRedirectHandler(),
        urllib.request.HTTPErrorProcessor(),
        urllib.request.HTTPDefaultErrorHandler(),
    )


def _fetch_url_to_path(
    url: str,
    dest: Path,
    *,
    max_bytes: int,
    timeout_s: float = DEFAULT_TIMEOUT_S,
    retries: int = DEFAULT_RETRIES,
    allow_404_unavailable: bool = False,
) -> None:
    """Streams `url` to `dest` with bounded retries on transient errors."""
    if not url.startswith(("http://", "https://")):
        raise PrebuiltError(f"refusing non-HTTP(S) release URL: {url!r}")
    opener = _http_opener()
    last_exc: Exception | None = None
    for attempt in range(1, max(1, retries) + 1):
        req = urllib.request.Request(
            url,
            headers={"User-Agent": "cladefs-falsim-prebuilt/1"},
        )
        try:
            with opener.open(req, timeout=timeout_s) as resp:
                total = 0
                with dest.open("wb") as out:
                    while True:
                        chunk = resp.read(DOWNLOAD_CHUNK_BYTES)
                        if not chunk:
                            break
                        total += len(chunk)
                        if total > max_bytes:
                            raise PrebuiltError(
                                f"download {url} exceeded limit of {max_bytes} bytes"
                            )
                        out.write(chunk)
            return
        except urllib.error.HTTPError as exc:
            if exc.code == 404 and allow_404_unavailable:
                raise PrebuiltUnavailable(f"HTTP 404 for {url}") from exc
            last_exc = exc
            if exc.code not in RETRYABLE_HTTP_CODES or attempt == retries:
                raise PrebuiltError(f"HTTP {exc.code} downloading {url}: {exc.reason}") from exc
        except (urllib.error.URLError, TimeoutError, OSError) as exc:
            last_exc = exc
            if attempt == retries:
                raise PrebuiltError(f"network error downloading {url}: {exc}") from exc

        dest.unlink(missing_ok=True)
        time.sleep(min(2.0 * attempt, 5.0))

    raise PrebuiltError(f"failed to download {url}: {last_exc}")


def ensure_prebuilt(
    *,
    rev: str,
    cache_dir: Path,
    git_url: str,
    release_base_url: str | None = None,
    timeout_s: float = DEFAULT_TIMEOUT_S,
    retries: int = DEFAULT_RETRIES,
    main_resolver: Callable[[str], str] = resolve_main_commit,
    run_sha256sum_cli: bool = True,
) -> PrebuiltResult:
    """Ensures verified prebuilt Falsim binaries exist in `cache_dir/prebuilt/<key>`."""
    base_url = resolve_release_base_url(git_url, release_base_url)
    if base_url is None:
        raise PrebuiltUnavailable(
            f"custom FALSIM_GIT_URL={git_url!r} without FALSIM_RELEASE_BASE_URL"
        )

    target = resolve_target(rev, git_url, main_resolver=main_resolver)
    prebuilt_root = cache_dir / "prebuilt"
    cache_entry = prebuilt_root / target.cache_key

    if cache_entry.exists():
        manifest = verify_directory(
            cache_entry,
            tag=target.tag,
            expected_commit=target.expected_commit,
            run_sha256sum_cli=run_sha256sum_cli,
        )
        falsim_bin = cache_entry / "falsim-linux-amd64"
        if not (falsim_bin.stat().st_mode & stat.S_IXUSR):
            os.chmod(falsim_bin, 0o755)
        return PrebuiltResult(
            falsim_bin=falsim_bin,
            kernel=cache_entry / "vmlinux-linux-amd64",
            initrd=cache_entry / "initrd-linux-amd64",
            commit=manifest["commit"],
            tag=target.tag,
            cache_hit=True,
        )

    prebuilt_root.mkdir(parents=True, exist_ok=True)
    stage_dir = Path(tempfile.mkdtemp(prefix=f".stage-{target.cache_key}-", dir=prebuilt_root))
    promoted = False
    try:
        tag_url = f"{base_url}/{target.tag}"
        manifest_path = stage_dir / "manifest.json"
        _fetch_url_to_path(
            f"{tag_url}/manifest.json",
            manifest_path,
            max_bytes=MAX_META_BYTES,
            timeout_s=timeout_s,
            retries=retries,
            allow_404_unavailable=True,
        )
        # Validate manifest before downloading large binaries so a commit/tag mismatch fails fast.
        manifest = parse_and_validate_manifest(
            manifest_path.read_bytes(),
            tag=target.tag,
            expected_commit=target.expected_commit,
        )

        # Once manifest.json succeeded, a missing SHA256SUMS or binary is a broken release, not a 404 fallback.
        _fetch_url_to_path(
            f"{tag_url}/SHA256SUMS",
            stage_dir / "SHA256SUMS",
            max_bytes=MAX_META_BYTES,
            timeout_s=timeout_s,
            retries=retries,
            allow_404_unavailable=False,
        )
        for name in ASSETS_X86_64:
            _fetch_url_to_path(
                f"{tag_url}/{name}",
                stage_dir / name,
                max_bytes=MAX_ASSET_BYTES,
                timeout_s=timeout_s,
                retries=retries,
                allow_404_unavailable=False,
            )

        os.chmod(stage_dir / "falsim-linux-amd64", 0o755)
        os.chmod(stage_dir / "vmlinux-linux-amd64", 0o644)
        os.chmod(stage_dir / "initrd-linux-amd64", 0o644)

        verify_directory(
            stage_dir,
            tag=target.tag,
            expected_commit=target.expected_commit,
            run_sha256sum_cli=run_sha256sum_cli,
        )

        try:
            os.rename(stage_dir, cache_entry)
            promoted = True
        except OSError:
            if not cache_entry.exists():
                raise
            # A parallel process promoted the same cache entry first; verify its contents.
            manifest = verify_directory(
                cache_entry,
                tag=target.tag,
                expected_commit=target.expected_commit,
                run_sha256sum_cli=run_sha256sum_cli,
            )
            falsim_bin = cache_entry / "falsim-linux-amd64"
            if not (falsim_bin.stat().st_mode & stat.S_IXUSR):
                os.chmod(falsim_bin, 0o755)
            return PrebuiltResult(
                falsim_bin=falsim_bin,
                kernel=cache_entry / "vmlinux-linux-amd64",
                initrd=cache_entry / "initrd-linux-amd64",
                commit=manifest["commit"],
                tag=target.tag,
                cache_hit=True,
            )

        return PrebuiltResult(
            falsim_bin=cache_entry / "falsim-linux-amd64",
            kernel=cache_entry / "vmlinux-linux-amd64",
            initrd=cache_entry / "initrd-linux-amd64",
            commit=manifest["commit"],
            tag=target.tag,
            cache_hit=False,
        )
    finally:
        if not promoted:
            shutil.rmtree(stage_dir, ignore_errors=True)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description="Fetch and verify prebuilt Falsim release artifacts.")
    p.add_argument("--rev", required=True, help="FALSIM_REV (40-char SHA, v* tag, sha-* tag, or main)")
    p.add_argument("--cache-dir", required=True, help="FALSIM_CACHE_DIR root")
    p.add_argument("--git-url", default="https://github.com/semistrict/falsim.git")
    p.add_argument("--release-base-url", default=None)
    p.add_argument("--timeout-s", type=float, default=DEFAULT_TIMEOUT_S)
    p.add_argument("--retries", type=int, default=DEFAULT_RETRIES)
    return p.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        res = ensure_prebuilt(
            rev=args.rev,
            cache_dir=Path(args.cache_dir),
            git_url=args.git_url,
            release_base_url=args.release_base_url,
            timeout_s=args.timeout_s,
            retries=args.retries,
        )
    except PrebuiltUnavailable as exc:
        print(
            f"=== Prebuilt Falsim unavailable ({exc}); falling back to source build ===",
            file=sys.stderr,
        )
        return EXIT_FALLBACK_NOT_AVAILABLE
    except PrebuiltError as exc:
        print(f"error: prebuilt Falsim verification/download failed: {exc}", file=sys.stderr)
        return EXIT_ERROR

    verb = "Reusing" if res.cache_hit else "Downloaded and verified"
    print(f"=== {verb} prebuilt Falsim {res.tag} ({res.commit[:12]}) ===", file=sys.stderr)
    print(res.falsim_bin)
    print(res.kernel)
    print(res.initrd)
    print(res.commit)
    print(res.tag)
    return EXIT_OK


if __name__ == "__main__":
    sys.exit(main())
