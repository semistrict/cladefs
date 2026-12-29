#!/usr/bin/env python3
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Incremental CladeFS ext4 rootfs publisher over Hotbed's in-VM Falsim bridge.

Talks to `$HOTBED_FALSIM_URL/rootfs/{plan,commit}` using only the Python 3 standard library:
  1. Walks a staged rootfs directory and computes a deterministic file/dir/symlink manifest.
  2. Calls `POST $HOTBED_FALSIM_URL/rootfs/plan` to diff against the latest snapshot for `(project, name)`.
  3. On an exact manifest match (`up_to_date: true`), returns the existing `cladefs-snap://...` ref
     with zero bytes uploaded.
  4. Otherwise packs an uncompressed POSIX tar containing ONLY `upload_paths` and streams a
     multipart `meta` + `tar` request to `POST $HOTBED_FALSIM_URL/rootfs/commit`.

Also supports publishing a raw `.erofs` or `.ext4` image via `--raw-image PATH --raw-format ...`.
"""

from __future__ import annotations

import argparse
import hashlib
import http.client
import io
import json
import os
import stat
import sys
import tarfile
import tempfile
import urllib.parse
import uuid
from pathlib import Path
from typing import Any, BinaryIO

CHUNK_BYTES = 1024 * 1024


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(CHUNK_BYTES)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def _raise_walk_error(err: OSError) -> None:
    raise err


def build_manifest(stage_dir: Path) -> list[dict[str, Any]]:
    """Builds a deterministic sorted manifest matching Hotbed's bridgeRootfsEntry schema."""
    root = stage_dir.resolve()
    if not root.is_dir():
        raise RuntimeError(f"stage directory does not exist: {stage_dir}")

    entries: list[dict[str, Any]] = []
    for dirpath, dirnames, filenames in os.walk(
        root, topdown=True, onerror=_raise_walk_error, followlinks=False
    ):
        dirnames.sort()
        filenames.sort()
        cur_dir = Path(dirpath)
        rel_dir = cur_dir.relative_to(root)
        if rel_dir != Path("."):
            st = os.lstat(cur_dir)
            entries.append(
                {
                    "path": rel_dir.as_posix(),
                    "mode": stat.S_IMODE(st.st_mode),
                    "is_dir": True,
                }
            )
        # os.walk puts symlinks-to-directories into dirnames when followlinks=False.
        real_dirs: list[str] = []
        for name in dirnames:
            full = cur_dir / name
            st = os.lstat(full)
            if stat.S_ISLNK(st.st_mode):
                entries.append(
                    {
                        "path": full.relative_to(root).as_posix(),
                        "symlink": os.readlink(full),
                    }
                )
            elif stat.S_ISDIR(st.st_mode):
                real_dirs.append(name)
            else:
                raise RuntimeError(f"unsupported file type in stage dir: {full}")
        dirnames[:] = real_dirs

        for name in filenames:
            full = cur_dir / name
            rel = full.relative_to(root).as_posix()
            st = os.lstat(full)
            if stat.S_ISLNK(st.st_mode):
                entries.append({"path": rel, "symlink": os.readlink(full)})
            elif stat.S_ISREG(st.st_mode):
                entries.append(
                    {
                        "path": rel,
                        "sha256": sha256_file(full),
                        "mode": stat.S_IMODE(st.st_mode),
                        "size": st.st_size,
                    }
                )
            else:
                raise RuntimeError(f"unsupported special file in stage dir: {full} (mode={oct(st.st_mode)})")

    entries.sort(key=lambda e: e["path"])
    return entries


class _HashingReader:
    """File-like wrapper that hashes and counts the exact bytes streamed into a tar archive."""

    def __init__(self, inner: BinaryIO) -> None:
        self._inner = inner
        self._hash = hashlib.sha256()
        self.bytes_read = 0

    def read(self, size: int = -1) -> bytes:
        chunk = self._inner.read(size)
        if chunk:
            self._hash.update(chunk)
            self.bytes_read += len(chunk)
        return chunk

    def hexdigest(self) -> str:
        return self._hash.hexdigest()


def build_delta_tar(
    stage_dir: Path,
    upload_paths: list[str],
    out_file: BinaryIO,
    expected_manifest: dict[str, dict[str, Any]] | None = None,
) -> int:
    """Packs ONLY `upload_paths` into a deterministic uncompressed POSIX tar.

    When `expected_manifest` is supplied (mapping relative path -> planned manifest entry),
    verifies every archived entry's type, mode, symlink target, byte length, and streamed SHA-256
    against the planned manifest so concurrent edits cannot register a stale digest.
    """
    root = stage_dir.resolve()
    unique_paths = sorted({p.lstrip("/") for p in upload_paths if p and p.lstrip("/")})
    count = 0
    with tarfile.open(fileobj=out_file, mode="w", format=tarfile.PAX_FORMAT) as tf:
        for rel in unique_paths:
            expected = expected_manifest.get(rel) if expected_manifest is not None else None
            if expected_manifest is not None and expected is None:
                raise RuntimeError(f"upload path {rel!r} is missing from planned manifest")

            full = root / rel
            st = os.lstat(full)
            info = tarfile.TarInfo(name=rel)
            info.uid = 0
            info.gid = 0
            info.uname = "root"
            info.gname = "root"
            info.mtime = 0
            if stat.S_ISDIR(st.st_mode):
                mode = stat.S_IMODE(st.st_mode)
                if expected is not None and (not expected.get("is_dir") or expected.get("mode") != mode):
                    raise RuntimeError(
                        f"staged directory {rel!r} changed after planning "
                        f"(expected={expected!r}, actual_mode={oct(mode)})"
                    )
                info.type = tarfile.DIRTYPE
                info.mode = mode
                info.size = 0
                tf.addfile(info)
            elif stat.S_ISLNK(st.st_mode):
                target = os.readlink(full)
                if expected is not None and (expected.get("symlink") != target or expected.get("is_dir")):
                    raise RuntimeError(
                        f"staged symlink {rel!r} changed after planning "
                        f"(expected={expected!r}, actual_target={target!r})"
                    )
                info.type = tarfile.SYMTYPE
                info.linkname = target
                info.mode = 0o777
                info.size = 0
                tf.addfile(info)
            elif stat.S_ISREG(st.st_mode):
                mode = stat.S_IMODE(st.st_mode)
                if expected is not None and (
                    expected.get("is_dir")
                    or expected.get("symlink")
                    or expected.get("mode") != mode
                ):
                    raise RuntimeError(
                        f"staged file {rel!r} metadata changed after planning "
                        f"(expected={expected!r}, actual_mode={oct(mode)})"
                    )
                info.type = tarfile.REGTYPE
                info.mode = mode
                with full.open("rb") as f:
                    fst = os.fstat(f.fileno())
                    if not stat.S_ISREG(fst.st_mode):
                        raise RuntimeError(f"staged file {rel!r} is no longer a regular file")
                    expected_size = expected["size"] if expected is not None else fst.st_size
                    if fst.st_size != expected_size:
                        raise RuntimeError(
                            f"staged file {rel!r} size changed after planning "
                            f"(expected={expected_size}, actual={fst.st_size})"
                        )
                    info.size = fst.st_size
                    reader = _HashingReader(f)
                    tf.addfile(info, reader)
                    if reader.bytes_read != info.size:
                        raise RuntimeError(
                            f"staged file {rel!r} truncated during read "
                            f"(expected={info.size}, read={reader.bytes_read})"
                        )
                    if expected is not None and reader.hexdigest() != expected.get("sha256"):
                        raise RuntimeError(
                            f"staged file {rel!r} content changed after planning "
                            f"(expected={expected.get('sha256')}, actual={reader.hexdigest()})"
                        )
            else:
                raise RuntimeError(f"unsupported file type for delta tar: {full}")
            count += 1
    return count


def _open_http_connection(url: str, timeout_s: int) -> tuple[http.client.HTTPConnection, str]:
    parsed = urllib.parse.urlsplit(url)
    if parsed.scheme not in ("http", "https"):
        raise RuntimeError(f"unsupported bridge URL scheme in {url!r}")
    if not parsed.hostname:
        raise RuntimeError(f"bridge URL has no host: {url!r}")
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


def _read_json_response(resp: http.client.HTTPResponse, what: str) -> dict[str, Any]:
    raw = resp.read()
    text = raw.decode("utf-8", errors="replace")
    if resp.status < 200 or resp.status >= 300:
        detail = text.strip()
        try:
            err_obj = json.loads(text)
            if isinstance(err_obj, dict) and err_obj.get("error"):
                detail = str(err_obj["error"])
        except Exception:
            pass
        raise RuntimeError(f"{what} failed (HTTP {resp.status}): {detail}")
    try:
        parsed = json.loads(text)
    except Exception as exc:
        raise RuntimeError(f"{what} returned invalid JSON: {exc}: {text[:400]}") from exc
    if not isinstance(parsed, dict):
        raise RuntimeError(f"{what} returned non-object JSON: {type(parsed).__name__}")
    return parsed


def _post_json(url: str, payload: dict[str, Any], timeout_s: int, what: str) -> dict[str, Any]:
    body = json.dumps(payload, separators=(",", ":")).encode("utf-8")
    conn, path = _open_http_connection(url, timeout_s)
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
        return _read_json_response(conn.getresponse(), what)
    finally:
        conn.close()


def _post_multipart_file(
    url: str,
    meta: dict[str, Any],
    file_field: str,
    file_name: str,
    file_content_type: str,
    file_path: Path,
    timeout_s: int,
    what: str,
) -> dict[str, Any]:
    boundary = f"hotbed-falsim-{uuid.uuid4().hex}"
    meta_bytes = json.dumps(meta, separators=(",", ":")).encode("utf-8")
    file_size = file_path.stat().st_size

    prefix = (
        f"--{boundary}\r\n"
        f'Content-Disposition: form-data; name="meta"\r\n'
        f"Content-Type: application/json\r\n"
        f"\r\n"
    ).encode("utf-8")
    mid = (
        f"\r\n--{boundary}\r\n"
        f'Content-Disposition: form-data; name="{file_field}"; filename="{file_name}"\r\n'
        f"Content-Type: {file_content_type}\r\n"
        f"\r\n"
    ).encode("utf-8")
    suffix = f"\r\n--{boundary}--\r\n".encode("utf-8")

    total_len = len(prefix) + len(meta_bytes) + len(mid) + file_size + len(suffix)
    conn, path = _open_http_connection(url, timeout_s)
    try:
        conn.putrequest("POST", path)
        conn.putheader("Content-Type", f"multipart/form-data; boundary={boundary}")
        conn.putheader("Content-Length", str(total_len))
        conn.endheaders()
        conn.send(prefix)
        conn.send(meta_bytes)
        conn.send(mid)
        with file_path.open("rb") as f:
            while True:
                chunk = f.read(CHUNK_BYTES)
                if not chunk:
                    break
                conn.send(chunk)
        conn.send(suffix)
        return _read_json_response(conn.getresponse(), what)
    finally:
        conn.close()


def _validate_snapshot_result(res: dict[str, Any], what: str) -> None:
    root_ref = res.get("root_ref")
    if not isinstance(root_ref, str) or not root_ref.startswith("cladefs-snap://"):
        raise RuntimeError(f"{what} returned invalid root_ref: {res!r}")


def sync_rootfs_dir(
    bridge_url: str,
    name: str,
    stage_dir: Path,
    size_mib: int = 512,
    timeout_s: int = 900,
) -> dict[str, Any]:
    """Incrementally syncs `stage_dir` into a CladeFS ext4 rootfs snapshot via the Hotbed bridge."""
    base_url = bridge_url.rstrip("/")
    files = build_manifest(stage_dir)
    plan = _post_json(
        f"{base_url}/rootfs/plan",
        {"name": name, "size_mib": size_mib, "files": files},
        timeout_s=min(timeout_s, 120),
        what=f"rootfs/plan ({name})",
    )
    if plan.get("up_to_date"):
        _validate_snapshot_result(plan, f"rootfs/plan ({name})")
        return {
            "snapshot_id": plan.get("snapshot_id", ""),
            "root_ref": plan["root_ref"],
            "root_hash": plan.get("root_hash", ""),
            "manifest_sha256": plan.get("manifest_sha256", ""),
            "up_to_date": True,
            "uploaded_files": 0,
            "deleted_files": 0,
            "tar_bytes": 0,
        }

    upload_paths = list(plan.get("upload_paths") or [])
    delete_paths = list(plan.get("delete_paths") or [])
    base_snapshot_id = str(plan.get("base_snapshot_id") or "")
    manifest_sha256 = str(plan.get("manifest_sha256") or "")

    expected_by_path = {entry["path"]: entry for entry in files}
    with tempfile.NamedTemporaryFile(prefix="falsim-rootfs-delta-", suffix=".tar", delete=False) as tf:
        tar_path = Path(tf.name)
        try:
            archived = build_delta_tar(
                stage_dir, upload_paths, tf, expected_manifest=expected_by_path
            )
        except Exception:
            tf.close()
            tar_path.unlink(missing_ok=True)
            raise
    try:
        tar_bytes = tar_path.stat().st_size
        meta = {
            "name": name,
            "size_mib": size_mib,
            "base_snapshot_id": base_snapshot_id,
            "files": files,
            "delete_paths": delete_paths,
            "manifest_sha256": manifest_sha256,
        }
        commit = _post_multipart_file(
            f"{base_url}/rootfs/commit",
            meta=meta,
            file_field="tar",
            file_name=f"{name}.tar",
            file_content_type="application/x-tar",
            file_path=tar_path,
            timeout_s=timeout_s,
            what=f"rootfs/commit ({name})",
        )
    finally:
        tar_path.unlink(missing_ok=True)

    _validate_snapshot_result(commit, f"rootfs/commit ({name})")
    commit["up_to_date"] = False
    commit["base_snapshot_id"] = base_snapshot_id
    commit["manifest_sha256"] = manifest_sha256
    commit["uploaded_files"] = archived
    commit["deleted_files"] = len(delete_paths)
    commit["tar_bytes"] = tar_bytes
    return commit


def publish_raw_image(
    bridge_url: str,
    name: str,
    image_path: Path,
    raw_format: str,
    size_mib: int = 0,
    timeout_s: int = 900,
) -> dict[str, Any]:
    """Publishes a raw `.erofs` or `.ext4` rootfs image into an immutable CladeFS snapshot."""
    if raw_format not in ("erofs", "ext4"):
        raise ValueError(f"unsupported raw image format: {raw_format!r}")
    if not image_path.is_file():
        raise RuntimeError(f"raw image does not exist: {image_path}")
    img_bytes = image_path.stat().st_size
    if size_mib <= 0:
        size_mib = max(64, (img_bytes + (1 << 20) - 1) >> 20)
    img_sha = sha256_file(image_path)
    meta = {
        "name": name,
        "size_mib": size_mib,
        "base_snapshot_id": "",
        "files": [],
        "delete_paths": [],
        "manifest_sha256": img_sha,
        "raw_image_format": raw_format,
    }
    commit = _post_multipart_file(
        f"{bridge_url.rstrip('/')}/rootfs/commit",
        meta=meta,
        file_field="image",
        file_name=image_path.name,
        file_content_type="application/octet-stream",
        file_path=image_path,
        timeout_s=timeout_s,
        what=f"rootfs/commit raw ({name})",
    )
    _validate_snapshot_result(commit, f"rootfs/commit raw ({name})")
    commit["up_to_date"] = False
    commit["manifest_sha256"] = img_sha
    commit["tar_bytes"] = img_bytes
    return commit


def _atomic_write(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f".{path.name}.{os.getpid()}.tmp")
    tmp.write_text(content, encoding="utf-8")
    os.replace(tmp, path)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--bridge-url", default=os.environ.get("HOTBED_FALSIM_URL"), help="Hotbed Falsim bridge URL (default: $HOTBED_FALSIM_URL)")
    p.add_argument("--name", required=True, help="Rootfs snapshot variant name (e.g. falsim-x86_64)")
    src = p.add_mutually_exclusive_group(required=True)
    src.add_argument("--stage-dir", type=Path, help="Staged rootfs directory to sync incrementally")
    src.add_argument("--raw-image", type=Path, help="Raw .erofs or .ext4 image file to publish")
    p.add_argument("--raw-format", choices=["erofs", "ext4"], default=None, help="Format of --raw-image")
    p.add_argument("--size-mib", type=int, default=512, help="Target CladeFS ext4 cell size in MiB (default: 512)")
    p.add_argument("--timeout-s", type=int, default=900, help="HTTP timeout in seconds (default: 900)")
    p.add_argument("--out-ref", type=Path, default=None, help="Write root_ref (cladefs-snap://...) to this file")
    p.add_argument("--out-json", type=Path, default=None, help="Write full snapshot metadata JSON to this file")
    return p.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if not args.bridge_url:
        print("error: --bridge-url or HOTBED_FALSIM_URL is required", file=sys.stderr)
        return 2

    if args.raw_image is not None:
        raw_fmt = args.raw_format
        if not raw_fmt:
            raw_fmt = "erofs" if args.raw_image.suffix == ".erofs" else "ext4"
        res = publish_raw_image(
            args.bridge_url,
            args.name,
            args.raw_image,
            raw_format=raw_fmt,
            size_mib=args.size_mib,
            timeout_s=args.timeout_s,
        )
    else:
        res = sync_rootfs_dir(
            args.bridge_url,
            args.name,
            args.stage_dir,
            size_mib=args.size_mib,
            timeout_s=args.timeout_s,
        )

    if args.out_ref is not None:
        _atomic_write(args.out_ref, f"{res['root_ref']}\n")
    if args.out_json is not None:
        _atomic_write(args.out_json, json.dumps(res, indent=2, sort_keys=True) + "\n")

    if res.get("up_to_date"):
        print(
            f"CladeFS rootfs {args.name}: up to date -> {res['root_ref']} "
            f"(0 bytes uploaded)"
        )
    else:
        mode = "incremental" if res.get("base_snapshot_id") else "cold"
        mib = res.get("tar_bytes", 0) / (1024 * 1024)
        print(
            f"CladeFS rootfs {args.name}: {mode} commit -> {res['root_ref']} "
            f"(uploaded={res.get('uploaded_files', 0)} files / {mib:.2f} MiB, "
            f"deleted={res.get('deleted_files', 0)})"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
