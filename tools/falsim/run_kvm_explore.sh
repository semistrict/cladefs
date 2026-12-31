#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# Falsim coverage-guided exploration of cladefs on Linux x86_64: the nightly hotbed schedule
# `falsim-explore-nightly` runs it, and so can `hotbed run --arch amd64` or GitHub Actions.
#
# Two execution backends (`FALSIM_BACKEND`):
#   hotbed  Builds `//:falsim_bins` inside the cached Firecracker workspace VM, syncs an
#           incremental CladeFS ext4 rootfs snapshot via `$HOTBED_FALSIM_URL/rootfs/{plan,commit}`,
#           and dispatches `falsim explore` directly to Hotbed's managed bare-metal L0 KVM workers
#           (no local `/dev/kvm`, no cloning/compiling Falsim, no Nix kernel/initrd build, no
#           `.erofs` repacking). Supports multi-node sharding (`EXPLORE_SHARDS`) and per-run
#           managed artifact overrides (`FALSIM_OVERRIDE_*`).
#   local   Installs the published Falsim CLI and SDK from npm. The CLI verifies and unpacks
#           the runtime and guest image. Development revisions and custom repositories use
#           the Git checkout instead. Packs .erofs and runs Falsim on local /dev/kvm.
#   auto    Selects `hotbed` when `$HOTBED_FALSIM_URL` is set and no custom local `FALSIM_REV`
#           was requested, else `local` (default).
#
# Usage:
#   tools/falsim/run_kvm_explore.sh
#   EXPLORE_SUITES="full_chaos same_path_crash" EXPLORE_BUDGET_S=60 tools/falsim/run_kvm_explore.sh
#   EXPLORE_SHARDS=2 EXPLORE_SUITES="full_chaos" tools/falsim/run_kvm_explore.sh
#
# Environment:
#   FALSIM_BACKEND     auto | hotbed | local (default auto)
#   EXPLORE_SHARDS     number of L0 Hotbed worker shards per suite in `hotbed` mode (default 1)
#   EXPLORE_NODE       optional L0 Hotbed worker hostname to pin exploration to (e.g. for A/B)
#   FALSIM_OVERRIDE_FALSIM / FALSIM_OVERRIDE_KERNEL / FALSIM_OVERRIDE_INITRD
#                      optional managed artifact override (`URL#SHA256` or JSON) for `hotbed` mode
#   FALSIM_CACHE_DIR   npm packages, runtime and development checkouts (default /work/.hotbed/falsim)
#   FALSIM_GIT_URL     Falsim's remote (`local` mode; default https://github.com/semistrict/falsim.git)
#   FALSIM_RELEASE_BASE_URL
#                      optional override for GitHub Releases download base URL (`local` mode)
#   FALSIM_REV         Falsim commit SHA, `v*` / `sha-*` release tag, or `main` (`local` mode;
#                      setting this explicitly with FALSIM_BACKEND=auto forces `local` mode unless
#                      FALSIM_OVERRIDE_* is set)
#   FALSIM_REBUILD     1 to skip prebuilt releases and rebuild Falsim and its guest from source
#                      (`local` mode; default 0)
#   FALSIM_KERNEL      a guest kernel to use instead of building one (`local` mode; with FALSIM_INITRD)
#   FALSIM_INITRD      a guest initrd to use instead of building one (`local` mode; with FALSIM_KERNEL)
#   SKIP_ROOTFS_BUILD  1 to reuse an existing rootfs image or `.snapshot` ref (default 0)
#   SANCOV             1 for the SanCov rootfs (--config=falsim-sancov-x86_64; default 1)
#   EXPLORE_SUITES     suites to run, space or comma separated (default: the chaos client's six, and
#                      vm_crash, which boots cladefs's own Firecracker and guest kernel)
#   EXPLORE_BUDGET_S   each suite's --time-budget-s: when it stops starting branches (default 600)
#   EXPLORE_BRANCHES   each suite's --branches (default 2000)
#   EXPLORE_JOBS       each suite's --jobs, a cluster of 4 VMs (~1.4 GiB) each
#                      (default nproc/4, 1..12)
#   EXPLORE_VM_JOBS    --jobs for vm_* suites running nested KVM (default min(EXPLORE_JOBS, 4))
#   EXPLORE_WALL_TIMEOUT_S  each branch's --wall-timeout-s (default 300: a branch of today's
#                      cladefs takes 30-100 s of wall time, more with many beside it)
#   EXPLORE_EXTRA_ARGS more arguments for explore.ts
set -euo pipefail

export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$REPO_ROOT"

if [ "$(uname -s)" != "Linux" ] || [ "$(uname -m)" != "x86_64" ]; then
    echo "error: run_kvm_explore.sh requires Linux x86_64 (found $(uname -s) $(uname -m))" >&2
    exit 1
fi

# Capture explicit user overrides before applying defaults.
USER_FALSIM_REV="${FALSIM_REV:-}"
FALSIM_BACKEND="${FALSIM_BACKEND:-auto}"
EXPLORE_SHARDS="${EXPLORE_SHARDS:-1}"
EXPLORE_NODE="${EXPLORE_NODE:-}"
FALSIM_OVERRIDE_FALSIM="${FALSIM_OVERRIDE_FALSIM:-}"
FALSIM_OVERRIDE_KERNEL="${FALSIM_OVERRIDE_KERNEL:-}"
FALSIM_OVERRIDE_INITRD="${FALSIM_OVERRIDE_INITRD:-}"

if [ "$FALSIM_BACKEND" = "auto" ]; then
    if [ -n "${HOTBED_FALSIM_URL:-}" ] \
        && { [ -z "$USER_FALSIM_REV" ] || [ -n "$FALSIM_OVERRIDE_FALSIM" ] || [ -n "$FALSIM_OVERRIDE_KERNEL" ] || [ -n "$FALSIM_OVERRIDE_INITRD" ]; }; then
        FALSIM_BACKEND=hotbed
    else
        FALSIM_BACKEND=local
    fi
fi
case "$FALSIM_BACKEND" in
    hotbed)
        if [ -z "${HOTBED_FALSIM_URL:-}" ]; then
            echo "error: FALSIM_BACKEND=hotbed requires HOTBED_FALSIM_URL to be set" >&2
            exit 1
        fi
        ;;
    local)
        if [ ! -r /dev/kvm ] || [ ! -w /dev/kvm ]; then
            echo "error: /dev/kvm is missing or not read-writable by $(id -un)" >&2
            exit 1
        fi
        ;;
    *)
        echo "error: invalid FALSIM_BACKEND=$FALSIM_BACKEND (expected auto, hotbed, or local)" >&2
        exit 1
        ;;
esac

FALSIM_CACHE_DIR="${FALSIM_CACHE_DIR:-/work/.hotbed/falsim}"
FALSIM_GIT_URL="${FALSIM_GIT_URL:-https://github.com/semistrict/falsim.git}"
FALSIM_REBUILD="${FALSIM_REBUILD:-0}"
SKIP_ROOTFS_BUILD="${SKIP_ROOTFS_BUILD:-0}"
SANCOV="${SANCOV:-1}"
EXPLORE_RUN_ALL="${EXPLORE_RUN_ALL:-1}"
EXPLORE_MAX_GROUPS="${EXPLORE_MAX_GROUPS:-8}"
EXPLORE_MINIMIZE="${EXPLORE_MINIMIZE:-1}"
EXPLORE_MINIMIZE_BUDGET_MS="${EXPLORE_MINIMIZE_BUDGET_MS:-90000}"
EXPLORE_EDGE_PAUSE_PPM="${EXPLORE_EDGE_PAUSE_PPM:-1000}"
# Steady-state io_error_ppm and nemesis disk_error_ppm default to 0 because raw block-device
# write EIO can abort ext4's journal and fail post-crash superblock mount (cladefs injects
# file-level EIO/ENOSPC via buggify, and cladefs-falsim-s3 injects S3 500/503/truncated faults).
# Unprotected cladefsd hosts still receive transient virtio-blk stalls (StallDisk) with
# arm_after_mount=True, and callers can opt into EXPLORE_IO_ERROR_PPM>0 or --disk-error-ppm>0
# safely across reboots.
EXPLORE_IO_ERROR_PPM="${EXPLORE_IO_ERROR_PPM:-0}"

CORE_SUITES="k8s_rolling_churn online_sweep full_chaos multi_vm_density concurrent_control same_path_crash discard_resize uffd_commit_vq vm_crash vm_handover"
EXTRA_SUITES="pressure_reclaim_gc mixed ephemeral memory fencing deep multibucket stream_block import_fuzz storage_chaos uffd_memory fdisk_window hostile_fuzz security_drain crash_emfile fdisk_race tamper_fuzz two_bucket_outage toml_jbod warm_hydrator kms_rotate lifecycle_acl"

# Default nightly set: the core suites plus a day-of-week rotating slice (4 suites/night) of the
# 22 extra suites so every suite in explore.ts runs every week. Pass EXPLORE_SUITES=all or =extra
# to run every suite in one invocation.
if [ -z "${EXPLORE_SUITES:-}" ] || [ "${EXPLORE_SUITES:-}" = "nightly" ]; then
    read -r -a _EXTRA_ARR <<< "$EXTRA_SUITES"
    _DOW=$(( $(date -u +%j | sed 's/^0*//') % 6 ))
    _SLICE=""
    for _i in 0 1 2 3; do
        _idx=$(( (_DOW * 4 + _i) % ${#_EXTRA_ARR[@]} ))
        _SLICE="$_SLICE ${_EXTRA_ARR[$_idx]}"
    done
    EXPLORE_SUITES="$CORE_SUITES$_SLICE"
elif [ "$EXPLORE_SUITES" = "all" ]; then
    EXPLORE_SUITES="$CORE_SUITES $EXTRA_SUITES"
elif [ "$EXPLORE_SUITES" = "extra" ]; then
    EXPLORE_SUITES="$EXTRA_SUITES"
fi
read -r -a SUITES <<< "${EXPLORE_SUITES//,/ }"
EXPLORE_BUDGET_S="${EXPLORE_BUDGET_S:-600}"
EXPLORE_BRANCHES="${EXPLORE_BRANCHES:-2000}"
EXPLORE_WALL_TIMEOUT_S="${EXPLORE_WALL_TIMEOUT_S:-300}"
EXPLORE_EXTRA_ARGS="${EXPLORE_EXTRA_ARGS:-}"
if [ -z "${EXPLORE_JOBS:-}" ]; then
    EXPLORE_JOBS=$(( $(nproc) / 4 ))
    [ "$EXPLORE_JOBS" -lt 1 ] && EXPLORE_JOBS=1
    # Inside an L1 VM (nested KVM), >4 concurrent 4-VM clusters thrash the L0 hypervisor's
    # kvm->mmu_lock and regress throughput; keep the higher cap for bare-metal L0 hosts.
    if grep -qw hypervisor /proc/cpuinfo 2>/dev/null; then
        [ "$EXPLORE_JOBS" -gt 4 ] && EXPLORE_JOBS=4
    else
        [ "$EXPLORE_JOBS" -gt 12 ] && EXPLORE_JOBS=12
    fi
fi
if [ -z "${EXPLORE_VM_JOBS:-}" ]; then
    EXPLORE_VM_JOBS="$EXPLORE_JOBS"
    [ "$EXPLORE_VM_JOBS" -gt 4 ] && EXPLORE_VM_JOBS=4
fi

if ! command -v node >/dev/null 2>&1; then
    echo "error: node (>= 22.18) is required to run tools/falsim/explore.ts" >&2
    exit 1
fi
if ! node -e 'const [maj, min] = process.versions.node.split(".").map(Number); process.exit(maj > 22 || (maj === 22 && min >= 18) ? 0 : 1)'; then
    echo "error: node >= 22.18 is required for native TypeScript execution (found $(node -v))" >&2
    exit 1
fi
NODE=(node)

# The npm CLI installs a checksummed archive on first use. Use the native binary
# directly so the SDK can manage the server process and its signals.
install_npm_release() {
    local prefix="$FALSIM_CACHE_DIR/npm/$FALSIM_REV"
    local runtime="$FALSIM_CACHE_DIR/releases/$FALSIM_REV/linux-x64"
    local mirror="${FALSIM_RELEASE_BASE_URL:-}"
    mkdir -p "$prefix"
    # Concurrent seeds share both the package tree and the runtime download.
    (
        flock -x 9
        if [ "$FALSIM_REV" = "$PINNED_FALSIM_REV" ]; then
            if ! cmp -s tools/falsim/package-lock.json "$prefix/.installed-lock" \
                || [ ! -x "$prefix/node_modules/.bin/falsim" ]; then
                cp tools/falsim/package{,-lock}.json "$prefix/"
                npm ci --prefix "$prefix" --ignore-scripts --no-audit --no-fund
                cp tools/falsim/package-lock.json "$prefix/.installed-lock"
            fi
        elif [ ! -x "$prefix/node_modules/.bin/falsim" ]; then
            npm install --prefix "$prefix" --ignore-scripts --no-audit --no-fund \
                --no-save "falsim@${FALSIM_REV#v}"
        fi
        # The CLI expects a tag-specific mirror URL.
        FALSIM_CACHE_DIR="$FALSIM_CACHE_DIR" FALSIM_RELEASE_BASE_URL="${mirror:+${mirror%/}/$FALSIM_REV}" \
            "$prefix/node_modules/.bin/falsim" --version
    ) 9>"$prefix/.install.lock"
    TS_SDK_ENTRY="$prefix/node_modules/falsim/sdk/host/index.js"
    FALSIM_BIN="$runtime/bin/falsim"
    if [ "$USER_GAVE_GUEST" != 1 ]; then
        FALSIM_KERNEL="$runtime/share/falsim/vmlinux"
        FALSIM_INITRD="$runtime/share/falsim/initrd"
    fi
}

install_development_revision() {
    FALSIM_REPO="$FALSIM_CACHE_DIR/src"
    FALSIM_RELEASE_BASE_URL="${FALSIM_RELEASE_BASE_URL:-}"
    USED_PREBUILT=0
    CUR_REV=""
    if [ "$FALSIM_REBUILD" != 1 ]; then
        PREBUILT_CMD=(
            python3 "$REPO_ROOT/tools/falsim/prebuilt.py"
            --rev "$FALSIM_REV"
            --cache-dir "$FALSIM_CACHE_DIR"
            --git-url "$FALSIM_GIT_URL"
        )
        if [ -n "$FALSIM_RELEASE_BASE_URL" ]; then
            PREBUILT_CMD+=(--release-base-url "$FALSIM_RELEASE_BASE_URL")
        fi
        set +e
        PREBUILT_OUT="$("${PREBUILT_CMD[@]}")"
        PREBUILT_RC=$?
        set -e
        if [ "$PREBUILT_RC" -eq 0 ]; then
            {
                IFS= read -r FALSIM_BIN
                IFS= read -r PREBUILT_KERNEL
                IFS= read -r PREBUILT_INITRD
                IFS= read -r CUR_REV
                IFS= read -r _PREBUILT_TAG
            } <<< "$PREBUILT_OUT"
            if [ "$USER_GAVE_GUEST" = 1 ]; then
                echo "=== Using the given FALSIM_KERNEL and FALSIM_INITRD ==="
            else
                FALSIM_KERNEL="$PREBUILT_KERNEL"
                FALSIM_INITRD="$PREBUILT_INITRD"
            fi
            USED_PREBUILT=1
        elif [ "$PREBUILT_RC" -ne 10 ]; then
            echo "error: prebuilt Falsim fetch/verification failed (exit $PREBUILT_RC)" >&2
            exit "$PREBUILT_RC"
        fi
    fi

    if [ "$USED_PREBUILT" = 1 ]; then
        # Lightweight sparse checkout of sdk/ts/sdk + cluster.proto at the exact commit verified in manifest.json.
        if [ ! -d "$FALSIM_REPO/.git" ]; then
            echo "=== Fetching Falsim TypeScript SDK (${CUR_REV:0:12}) into $FALSIM_REPO ==="
            rm -rf "$FALSIM_REPO"
            mkdir -p "$(dirname "$FALSIM_REPO")"
            if ! git clone --quiet --filter=blob:none --no-checkout --sparse "$FALSIM_GIT_URL" "$FALSIM_REPO" 2>/dev/null; then
                rm -rf "$FALSIM_REPO"
                git clone --quiet --no-checkout --sparse "$FALSIM_GIT_URL" "$FALSIM_REPO"
            fi
        fi
        if [ ! -f "$FALSIM_REPO/sdk/ts/sdk/package.json" ] \
            || [ ! -f "$FALSIM_REPO/proto/falsim/cluster/v1/cluster.proto" ]; then
            git -C "$FALSIM_REPO" sparse-checkout set --no-cone \
                /package.json \
                /pnpm-workspace.yaml \
                /pnpm-lock.yaml \
                /tsconfig.base.json \
                /proto/falsim/cluster/v1/cluster.proto \
                /sdk/ts/sdk/
        fi
        if ! git -C "$FALSIM_REPO" cat-file -e "$CUR_REV^{commit}" 2>/dev/null; then
            git -C "$FALSIM_REPO" fetch --quiet --tags origin
            if ! git -C "$FALSIM_REPO" cat-file -e "$CUR_REV^{commit}" 2>/dev/null; then
                git -C "$FALSIM_REPO" fetch --quiet origin "$CUR_REV"
            fi
        fi
        # Not to the commit it is at already: runs side by side in one workspace, a seed each,
        # would meet at git's lock, and all but one end there.
        if [ "$(git -C "$FALSIM_REPO" rev-parse HEAD 2>/dev/null || true)" != "$CUR_REV" ] \
            || [ ! -f "$FALSIM_REPO/sdk/ts/sdk/package.json" ]; then
            git -C "$FALSIM_REPO" checkout --quiet --detach "$CUR_REV"
        fi
    else
        # Fallback: clone/build Falsim and its Nix guest kernel/initrd from source at FALSIM_REV.
        if [ ! -d "$FALSIM_REPO/.git" ]; then
            echo "=== Cloning Falsim into $FALSIM_REPO ==="
            rm -rf "$FALSIM_REPO"
            mkdir -p "$(dirname "$FALSIM_REPO")"
            git clone --quiet "$FALSIM_GIT_URL" "$FALSIM_REPO"
        fi
        if [ "$(git -C "$FALSIM_REPO" config --bool core.sparseCheckout 2>/dev/null || echo false)" = "true" ]; then
            git -C "$FALSIM_REPO" sparse-checkout disable
        fi
        if [ "$FALSIM_REV" = main ] || ! git -C "$FALSIM_REPO" cat-file -e "$FALSIM_REV^{commit}" 2>/dev/null; then
            git -C "$FALSIM_REPO" fetch --quiet --tags origin
        fi
        # Not to the commit it is at already: runs side by side in one workspace, a seed each, would meet at
        # git's lock, and all but one end there.
        if [ "$FALSIM_REV" = main ]; then
            TARGET_REV="$(git -C "$FALSIM_REPO" rev-parse origin/main^{commit})"
        else
            TARGET_REV="$(git -C "$FALSIM_REPO" rev-parse "$FALSIM_REV^{commit}")"
        fi
        if [ "$(git -C "$FALSIM_REPO" rev-parse HEAD 2>/dev/null || true)" != "$TARGET_REV" ] \
            || [ ! -f "$FALSIM_REPO/Cargo.toml" ]; then
            git -C "$FALSIM_REPO" checkout --quiet --detach "$TARGET_REV"
        fi
        CUR_REV="$(git -C "$FALSIM_REPO" rev-parse HEAD)"

        FALSIM_BIN="$FALSIM_REPO/target/release/falsim"
        BUILT_REV_FILE="$FALSIM_REPO/target/release/.falsim-built-rev"
        if [ ! -x "$FALSIM_BIN" ] || [ "$CUR_REV" != "$(cat "$BUILT_REV_FILE" 2>/dev/null)" ] || [ "$FALSIM_REBUILD" = 1 ]; then
            # Falsim is its own project, built its own way (cladefs's Bazel-only rule is for cladefs).
            echo "=== Building Falsim ${CUR_REV:0:12} ==="
            (cd "$FALSIM_REPO" && cargo build --release --locked --bin falsim)
            printf '%s\n' "$CUR_REV" > "$BUILT_REV_FILE"
        else
            echo "=== Reusing Falsim ${CUR_REV:0:12} ($FALSIM_BIN) ==="
        fi

        # 2. Falsim's x86_64 guest kernel and initrd, built by its flake at the same commit.
        if [ "$USER_GAVE_GUEST" = 1 ]; then
            echo "=== Using the given FALSIM_KERNEL and FALSIM_INITRD ==="
        else
            GUEST_DIR="$FALSIM_CACHE_DIR/guest-x86_64"
            GUEST_REV_FILE="$GUEST_DIR/.guest-built-rev"
            FALSIM_KERNEL="$GUEST_DIR/vmlinux"
            FALSIM_INITRD="$GUEST_DIR/initrd"
            if [ ! -f "$FALSIM_KERNEL" ] || [ ! -f "$FALSIM_INITRD" ] \
                || [ "$CUR_REV" != "$(cat "$GUEST_REV_FILE" 2>/dev/null)" ] || [ "$FALSIM_REBUILD" = 1 ]; then
                if ! command -v nix >/dev/null 2>&1; then
                    sudo apt-get update -qq
                    sudo apt-get install -y -qq --no-install-recommends nix-bin ca-certificates xz-utils >/dev/null
                fi
                sudo mkdir -p /nix/var/nix /nix/store
                sudo chown -R "$(id -u):$(id -g)" /nix
                # Use Nix's cache and Falsim's public Cachix cache (where Falsim CI pushes main's
                # prebuilt guest kernel and initramfs) so cold runs download instead of compiling Linux.
                export NIX_CONFIG='extra-experimental-features = nix-command flakes
sandbox = false
substituters = https://cache.nixos.org https://falsim.cachix.org
extra-trusted-public-keys = falsim.cachix.org-1:+n9joRvdEo7M4Yxs7zy2JjxEk2p/MAdKpaCUplkFoDs='
                echo "=== Building Falsim's x86_64 guest kernel and initrd (${CUR_REV:0:12}) ==="
                mkdir -p "$GUEST_DIR"
                (
                    cd "$FALSIM_REPO"
                    nix build --no-write-lock-file .#kernel -o "$GUEST_DIR/kernel-out"
                    nix build --no-write-lock-file .#initrd -o "$GUEST_DIR/initrd-out"
                )
                first_file() {
                    local dir="$1" pat
                    shift
                    for pat in "$@"; do
                        find -L "$dir" -maxdepth 4 -type f -name "$pat" 2>/dev/null | sort | head -n 1
                    done | head -n 1
                }
                BUILT_K="$(first_file "$GUEST_DIR/kernel-out" vmlinux bzImage 'vmlinuz*')"
                BUILT_I="$(first_file "$GUEST_DIR/initrd-out" initrd initrd.img 'initrd.*' 'initramfs*')"
                if [ -z "$BUILT_K" ] || [ -z "$BUILT_I" ]; then
                    echo "error: Falsim's nix build gave no kernel or initrd under $GUEST_DIR" >&2
                    ls -la "$GUEST_DIR/kernel-out" "$GUEST_DIR/initrd-out" >&2 || true
                    exit 1
                fi
                cp -fL "$BUILT_K" "$FALSIM_KERNEL"
                cp -fL "$BUILT_I" "$FALSIM_INITRD"
                printf '%s\n' "$CUR_REV" > "$GUEST_REV_FILE"
            else
                echo "=== Reusing Falsim's guest kernel and initrd (${CUR_REV:0:12}) ==="
            fi
        fi
    fi
    # 3. Build the Falsim TypeScript SDK once per commit (cached in $FALSIM_CACHE_DIR).
    TS_SDK_ENTRY="$FALSIM_REPO/sdk/ts/sdk/dist/index.js"
    TS_SDK_REV_FILE="$FALSIM_REPO/sdk/ts/sdk/dist/.ts-sdk-built-rev"
    build_ts_sdk() {
        if [ -f "$TS_SDK_ENTRY" ] && [ "$CUR_REV" = "$(cat "$TS_SDK_REV_FILE" 2>/dev/null)" ] \
            && [ "$FALSIM_REBUILD" != 1 ]; then
            return 0
        fi
        local pnpm_cmd=()
        if command -v pnpm >/dev/null 2>&1; then
            pnpm_cmd=(pnpm)
        elif command -v corepack >/dev/null 2>&1; then
            mkdir -p "$HOME/.local/bin"
            COREPACK_ENABLE_DOWNLOAD_PROMPT=0 corepack enable --install-directory "$HOME/.local/bin" pnpm
            pnpm_cmd=(pnpm)
        else
            echo "=== Installing pnpm into $HOME/.local ==="
            mkdir -p "$HOME/.local/bin"
            npm install --prefix "$HOME/.local" --no-save pnpm@10.34.10 >/dev/null
            pnpm_cmd=("$HOME/.local/node_modules/.bin/pnpm")
        fi
        echo "=== Building Falsim TypeScript SDK (${CUR_REV:0:12}) ==="
        (
            cd "$FALSIM_REPO"
            COREPACK_ENABLE_DOWNLOAD_PROMPT=0 "${pnpm_cmd[@]}" install --filter falsim-sdk --frozen-lockfile --ignore-scripts
            COREPACK_ENABLE_DOWNLOAD_PROMPT=0 "${pnpm_cmd[@]}" --filter falsim-sdk build
        )
        printf '%s\n' "$CUR_REV" > "$TS_SDK_REV_FILE"
    }
    if [ ! -f "$TS_SDK_ENTRY" ] || [ "$CUR_REV" != "$(cat "$TS_SDK_REV_FILE" 2>/dev/null)" ] \
        || [ "$FALSIM_REBUILD" = 1 ]; then
        if command -v flock >/dev/null 2>&1; then
            (
                flock -x 9
                build_ts_sdk
            ) 9>"$FALSIM_REPO/.ts-sdk-build.lock"
        else
            build_ts_sdk
        fi
    fi
}

if [ "$FALSIM_BACKEND" = "hotbed" ]; then
    echo "=== Hotbed L0 Falsim runner active (bridge=${HOTBED_FALSIM_URL}, shards=${EXPLORE_SHARDS}${EXPLORE_NODE:+, node=${EXPLORE_NODE}}) ==="
    FALSIM_INITRD="${FALSIM_INITRD:-}"
else
    PINNED_FALSIM_REV="v$(node -p 'require("./tools/falsim/package.json").dependencies.falsim')"
    FALSIM_REV="${FALSIM_REV:-$PINNED_FALSIM_REV}"
    FALSIM_CACHE_DIR="$(realpath -m "$FALSIM_CACHE_DIR")"
    USER_GAVE_GUEST=0
    if [ -n "${FALSIM_KERNEL:-}" ] && [ -n "${FALSIM_INITRD:-}" ]; then
        USER_GAVE_GUEST=1
    fi

    if [[ "$FALSIM_REBUILD" != 1 && "$FALSIM_REV" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ \
        && "$FALSIM_GIT_URL" = https://github.com/semistrict/falsim.git ]]; then
        install_npm_release
    else
        install_development_revision
    fi
    [ -x "$FALSIM_BIN" ] || { echo "error: $FALSIM_BIN is missing or not executable" >&2; exit 1; }
    for f in "$FALSIM_KERNEL" "$FALSIM_INITRD"; do
        [ -f "$f" ] || { echo "error: $f does not exist" >&2; exit 1; }
    done
    echo "=== Falsim binary: $FALSIM_BIN | Guest kernel: $FALSIM_KERNEL | initrd: $FALSIM_INITRD ==="

    [ -f "$TS_SDK_ENTRY" ] || { echo "error: Falsim TypeScript SDK entry $TS_SDK_ENTRY is missing" >&2; exit 1; }
    export FALSIM_TS_SDK="$TS_SDK_ENTRY"
fi

# 4. The cladefs rootfs (CladeFS snapshot in `hotbed` mode, standalone EROFS in `local` mode).
ARTIFACTS_DIR="$REPO_ROOT/target/falsim-artifacts"
if [ "$FALSIM_BACKEND" = "hotbed" ]; then
    ROOTFS_TARGET=hotbed
    if [ "$SANCOV" = 1 ]; then
        ROOTFS="$ARTIFACTS_DIR/cladefs-rootfs-sancov-x86_64.snapshot"
        VM_ROOTFS="$ARTIFACTS_DIR/cladefs-rootfs-vm-sancov-x86_64.snapshot"
    else
        ROOTFS="$ARTIFACTS_DIR/cladefs-rootfs-falsim-x86_64.snapshot"
        VM_ROOTFS="$ARTIFACTS_DIR/cladefs-rootfs-vm-x86_64.snapshot"
    fi
else
    ROOTFS_TARGET=erofs
    if [ "$SANCOV" = 1 ]; then
        ROOTFS="$ARTIFACTS_DIR/cladefs-rootfs-sancov-x86_64.erofs"
        VM_ROOTFS="$ARTIFACTS_DIR/cladefs-rootfs-vm-sancov-x86_64.erofs"
    else
        ROOTFS="$ARTIFACTS_DIR/cladefs-rootfs-falsim-x86_64.erofs"
        VM_ROOTFS="$ARTIFACTS_DIR/cladefs-rootfs-vm-x86_64.erofs"
    fi
fi
# The vm_* suites boot cladefs's own Firecracker and guest kernel, from an image that holds them.
VM=0
for suite in "${SUITES[@]}"; do
    case "$suite" in vm_*) VM=1 ;; esac
done
if [ "$SKIP_ROOTFS_BUILD" != 1 ] || [ ! -f "$ROOTFS" ] || { [ "$VM" = 1 ] && [ ! -f "$VM_ROOTFS" ]; }; then
    ROOTFS_TARGET="$ROOTFS_TARGET" VM="$VM" SANCOV="$SANCOV" FALSIM_INITRD="$FALSIM_INITRD" OUT_DIR="$ARTIFACTS_DIR" \
        "$REPO_ROOT/tools/falsim/build_rootfs.sh"
else
    echo "=== Reusing $ROOTFS (SKIP_ROOTFS_BUILD=1) ==="
fi

# 5. Each suite, its report kept. Falsim's explore sometimes never returns (board 17626): a
# suite gets its budget, bounded minimization budget, one branch's wall timeout, and a margin,
# then its whole process group (the SDK, its server, the workers) is killed and counted HUNG.
MINIMIZE_LIMIT_S=0
if [ "$EXPLORE_MINIMIZE" = "1" ]; then
    MINIMIZE_LIMIT_S=$(( (EXPLORE_MINIMIZE_BUDGET_MS + 999) / 1000 ))
fi
SUITE_LIMIT_S=$(( EXPLORE_BUDGET_S + MINIMIZE_LIMIT_S + EXPLORE_WALL_TIMEOUT_S + 180 ))
# setsid takes a suite out of this script's process group, so an interrupt (a terminal's Ctrl-C)
# would not reach it: whatever ends this script ends the running suite and its watchdog too.
BOUNDED_GROUPS=""
kill_bounded() {
    local g
    for g in $BOUNDED_GROUPS; do
        kill -KILL -- "-$g" 2>/dev/null || true
    done
}
trap kill_bounded EXIT
trap 'kill_bounded; exit 130' INT TERM
bounded() {
    local limit="$1" pid watchdog rc fired
    shift
    fired="$(mktemp -u)"
    setsid "$@" &
    pid=$!
    # The watchdog has a process group of its own, so that it goes whole when the suite ends first.
    setsid bash -c 'sleep "$1"; touch "$2"; kill -TERM -- "-$3"; sleep 30; kill -KILL -- "-$3"' \
        watchdog "$limit" "$fired" "$pid" </dev/null >/dev/null 2>&1 &
    watchdog=$!
    BOUNDED_GROUPS="$pid $watchdog"
    wait "$pid"
    rc=$?
    kill -KILL -- "-$watchdog" 2>/dev/null || true
    wait "$watchdog" 2>/dev/null || true
    # Whatever the suite left in its group (a server, a worker) goes with it, so nothing outlives it.
    kill -KILL -- "-$pid" 2>/dev/null || true
    BOUNDED_GROUPS=""
    if [ -e "$fired" ]; then
        rm -f "$fired"
        echo "=== HUNG: still running after ${limit}s; killed its process group ===" >&2
        rc=124
    fi
    return "$rc"
}
EXTRA_ARGS=()
[ -n "$EXPLORE_EXTRA_ARGS" ] && read -r -a EXTRA_ARGS <<< "$EXPLORE_EXTRA_ARGS"

SUITE_RESULTS=()
for suite in "${SUITES[@]}"; do
    REPORT_PATH="$ARTIFACTS_DIR/kvm-${suite}-report.json"
    REPORT_HTML="$ARTIFACTS_DIR/kvm-${suite}-report.html"
    REPRO_PATH="$ARTIFACTS_DIR/kvm-${suite}-repro.json"
    rm -f "$REPORT_PATH" "$REPORT_HTML" "$REPRO_PATH"
    SUITE_ROOTFS="$ROOTFS"
    SUITE_JOBS="$EXPLORE_JOBS"
    SUITE_FLAGS=()
    if [ "$EXPLORE_RUN_ALL" = "1" ]; then
        SUITE_FLAGS+=(--run-all --max-failure-groups "$EXPLORE_MAX_GROUPS")
    else
        SUITE_FLAGS+=(--no-run-all)
    fi
    if [ "$EXPLORE_MINIMIZE" = "1" ]; then
        SUITE_FLAGS+=(--minimize --minimize-budget-ms "$EXPLORE_MINIMIZE_BUDGET_MS")
    fi
    if [ "$SANCOV" = "1" ]; then
        SUITE_FLAGS+=(--sancov-nodes hosts --edge-buckets presence)
    fi
    case "$suite" in
        vm_*)
            SUITE_ROOTFS="$VM_ROOTFS"
            SUITE_JOBS="$EXPLORE_VM_JOBS"
            ;;
        *)
            SUITE_FLAGS+=(
                --edge-pause-ppm "$EXPLORE_EDGE_PAUSE_PPM"
                --edge-pause-mode adaptive
                --io-error-ppm "$EXPLORE_IO_ERROR_PPM"
            )
            ;;
    esac
    BACKEND_FLAGS=(--backend "$FALSIM_BACKEND")
    if [ "$FALSIM_BACKEND" = "hotbed" ]; then
        BACKEND_FLAGS+=(--shards "$EXPLORE_SHARDS")
        [ -n "$EXPLORE_NODE" ] && BACKEND_FLAGS+=(--node "$EXPLORE_NODE")
        [ -n "$FALSIM_OVERRIDE_FALSIM" ] && BACKEND_FLAGS+=(--override-falsim "$FALSIM_OVERRIDE_FALSIM")
        [ -n "$FALSIM_OVERRIDE_KERNEL" ] && BACKEND_FLAGS+=(--override-kernel "$FALSIM_OVERRIDE_KERNEL")
        [ -n "$FALSIM_OVERRIDE_INITRD" ] && BACKEND_FLAGS+=(--override-initrd "$FALSIM_OVERRIDE_INITRD")
    else
        BACKEND_FLAGS+=(--falsim-bin "$FALSIM_BIN" --kernel "$FALSIM_KERNEL" --initrd "$FALSIM_INITRD")
        if [ -n "${EXPLORE_CORPUS_DIR:-}" ]; then
            mkdir -p "$EXPLORE_CORPUS_DIR"
            CORPUS_FILE="$EXPLORE_CORPUS_DIR/${suite}.json"
            [ -f "$CORPUS_FILE" ] && BACKEND_FLAGS+=(--corpus-in "$CORPUS_FILE")
            BACKEND_FLAGS+=(--corpus-out "$CORPUS_FILE")
        fi
    fi
    echo ""
    echo "=== Suite ${suite} (backend=${FALSIM_BACKEND}, budget=${EXPLORE_BUDGET_S}s, branches=${EXPLORE_BRANCHES}, jobs=${SUITE_JOBS}, limit=${SUITE_LIMIT_S}s) ==="
    set +e
    bounded "$SUITE_LIMIT_S" "${NODE[@]}" "$REPO_ROOT/tools/falsim/explore.ts" \
        --suite "$suite" \
        "${BACKEND_FLAGS[@]}" \
        --rootfs "$SUITE_ROOTFS" \
        --time-budget-s "$EXPLORE_BUDGET_S" \
        --branches "$EXPLORE_BRANCHES" \
        --jobs "$SUITE_JOBS" \
        --wall-timeout-s "$EXPLORE_WALL_TIMEOUT_S" \
        --report-out "$REPORT_PATH" \
        --report-html "$REPORT_HTML" \
        --repro-out "$REPRO_PATH" \
        "${SUITE_FLAGS[@]}" \
        ${EXTRA_ARGS[@]+"${EXTRA_ARGS[@]}"}
    RC=$?
    set -e
    SUITE_RESULTS+=("${suite}:${RC}:${REPORT_PATH}")
done

# 6. The summary; non-zero when a suite failed to run or found a failure.
echo ""
echo "=== KVM exploration summary ==="
node - "${SUITE_RESULTS[@]}" <<'JSEOF'
const fs = require("node:fs");

const headers = [
  "suite", "branches", "passed", "real_failures", "max_depth", "bps",
  "ops_s", "features", "state_pairs", "sched_ev", "sys_feat", "sys_drop", "probes", "buggify",
];
const rows = [];
let anyFailure = false;
for (const item of process.argv.slice(2)) {
  const firstColon = item.indexOf(":");
  const secondColon = item.indexOf(":", firstColon + 1);
  const suite = item.slice(0, firstColon);
  const rc = Number.parseInt(item.slice(firstColon + 1, secondColon), 10);
  const reportPath = item.slice(secondColon + 1);
  if (!fs.existsSync(reportPath)) {
    anyFailure = true;
    rows.push([suite, "-", "-", rc === 124 ? "HUNG" : `ERR(rc=${rc})`, ...Array(10).fill("-")]);
    continue;
  }
  const report = JSON.parse(fs.readFileSync(reportPath, "utf8"));
  const outcomes = Array.isArray(report.outcomes) ? report.outcomes : [];
  const realFailures = Number(report.real_failures_count ?? 0);
  // explore.ts's status covers a suite that explored nothing, whatever its branches reported.
  if (realFailures || rc !== 0) {
    anyFailure = true;
  }
  const maxDepth = outcomes.reduce((acc, o) => Math.max(acc, Number(o.depth ?? 0)), 0);
  rows.push([
    suite,
    String(report.total_branches ?? 0),
    String(report.passed ?? 0),
    String(realFailures),
    String(maxDepth),
    Number(report.branches_per_sec ?? 0).toFixed(2),
    Number(report.chaos_ops_per_sec ?? 0).toFixed(1),
    String(report.features ?? 0),
    String(report.cross_node_state_pairs ?? 0),
    String(report.sched_fuzz_events ?? 0),
    String(report.syscall_features ?? 0),
    String(report.syscalls_dropped ?? 0),
    String(Array.isArray(report.probes) ? report.probes.length : 0),
    String(report.buggify_sites ?? 0),
  ]);
}

const widths = headers.map((h, i) => Math.max(h.length, ...rows.map((r) => r[i].length)));
const fmt = (cols) =>
  cols.map((c, i) => (i === 0 ? c.padEnd(widths[i]) : c.padStart(widths[i]))).join("  ");
console.log(fmt(headers));
console.log(widths.map((w) => "-".repeat(w)).join("  "));
for (const r of rows) {
  console.log(fmt(r));
}
process.exit(anyFailure ? 1 : 0);
JSEOF
