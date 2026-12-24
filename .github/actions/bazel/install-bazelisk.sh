#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

# Installs pinned Bazelisk v1.31.0 (verified by SHA-256), reusing the copy kept inside
# ~/.cache/bazelisk when its checksum matches so warm CI jobs make zero GitHub release downloads,
# and retrying transient HTTP/TLS failures on cold caches.
set -euo pipefail

version=v1.31.0
os="${CLADEFS_BAZELISK_OS:-$(uname -s | tr '[:upper:]' '[:lower:]')}"
raw_arch="${CLADEFS_BAZELISK_ARCH:-$(uname -m)}"
case "$raw_arch" in
  x86_64|amd64) arch=amd64 ;;
  aarch64|arm64) arch=arm64 ;;
  *) echo "unsupported arch: $raw_arch" >&2; exit 1 ;;
esac

if [[ -n ${CLADEFS_BAZELISK_SHA256:-} ]]; then
  expected="$CLADEFS_BAZELISK_SHA256"
else
  case "${os}-${arch}" in
    linux-amd64)  expected=37c6c243a5a0d2cb6a16a74012c108c47ae9eb5c0455251881e66e7f393a4ce1 ;;
    linux-arm64)  expected=202bd85dfd6b427187ffa0cf4892dbae7796ddd37a66f69c75519260492c4aaf ;;
    darwin-arm64) expected=c3e737c6728970d967a9b0a06d1314fe1b829224f13ffc2360b9b97dae8db0d8 ;;
    darwin-amd64) expected=27d346ae674aed387a9b6b8f3b6ebd2aca43af9cf0f751b9544def0c95aeda67 ;;
    *) echo "unsupported platform: ${os}-${arch}" >&2; exit 1 ;;
  esac
fi

verify_sha256() {
  local file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    echo "${expected}  ${file}" | sha256sum -c -
  else
    echo "${expected}  ${file}" | shasum -a 256 -c -
  fi
}

cache_dir="${CLADEFS_BAZELISK_CACHE_DIR:-$HOME/.cache/bazelisk}"
bin_dir="${CLADEFS_BAZELISK_BIN_DIR:-$HOME/.local/bin}"
cached_bin="${cache_dir}/bin/bazelisk-${version}-${os}-${arch}"

mkdir -p "${cache_dir}/bin" "$bin_dir"

if [[ -x "$cached_bin" ]] && verify_sha256 "$cached_bin" >/dev/null 2>&1; then
  install -m 0755 "$cached_bin" "$bin_dir/bazel"
elif [[ ! -x "$bin_dir/bazel" ]] || ! verify_sha256 "$bin_dir/bazel" >/dev/null 2>&1; then
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  url="${CLADEFS_BAZELISK_URL:-https://github.com/bazelbuild/bazelisk/releases/download/${version}/bazelisk-${os}-${arch}}"
  # Omit --retry-delay so curl uses exponential backoff (1, 2, 4, 8, 16, 32, 64s = 127s)
  # rather than a fixed short interval that exhausts retries during a ~60s GitHub 502/503/504 blip.
  curl -fsSL --retry 7 --retry-all-errors --retry-max-time 180 --connect-timeout 15 --max-time 120 \
    "$url" -o "$tmp/bazelisk"
  verify_sha256 "$tmp/bazelisk"
  install -m 0755 "$tmp/bazelisk" "$cached_bin"
  install -m 0755 "$cached_bin" "$bin_dir/bazel"
else
  install -m 0755 "$bin_dir/bazel" "$cached_bin"
fi

# Hotbed CI installs this binary ahead of step 150's wrapper. Reuse its
# output tree even on retries without the worker action cache (board 17873).
if [[ ${HOTBED_CI:-} == true && $OSTYPE == linux* ]]; then
  source "$(dirname "$0")/../../../.hotbed/build-resources.sh"
  # CI guests can each see the whole worker (board 18592). At 15 builds
  # on 48 cores and 167.5 GiB, each share is 3.2 cores and 11.2 GiB.
  # After 4 GiB heap and 2 GiB overhead, two 2 GiB actions fit.
  bazel_resources 2
  {
    echo "startup --host_jvm_args=-Xmx${heap_gib}g"
    echo "build --jobs=$jobs"
    if [[ -n ${XDG_CACHE_HOME:-} && -d $XDG_CACHE_HOME/bazel ]]; then
      echo "startup --output_user_root=$XDG_CACHE_HOME/bazel"
    fi
  } >> "$HOME/.bazelrc"
  # Export the effective job cap so later steps (such as hunt-scale.py) size
  # test waves against Bazel's actual concurrency rather than raw nproc.
  if [[ -n ${GITHUB_ENV:-} ]]; then
    echo "CLADEFS_BAZEL_JOBS=$jobs" >> "$GITHUB_ENV"
  fi

  # Later steps start new shells. Carry this shell's allowed CPUs into
  # every Bazel server they start, including after a shutdown.
  if (( jobs < ncpu )); then
    cpus=$(awk '/^Cpus_allowed_list:/ {print $2}' /proc/self/status)
    mv "$bin_dir/bazel" "$bin_dir/bazelisk"
    cat > "$bin_dir/bazel" <<EOF
#!/usr/bin/env bash
exec taskset -c "$cpus" "\${0%/*}/bazelisk" "\$@"
EOF
    chmod +x "$bin_dir/bazel"
  fi
fi

if [[ -n ${GITHUB_PATH:-} ]]; then
  echo "$bin_dir" >> "$GITHUB_PATH"
fi
