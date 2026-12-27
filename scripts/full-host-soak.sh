#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

# cladefs: board 19927: fills this host with VMs that work as sandboxes do, holds it full for hours,
# and fails if a VM read back anything but what it wrote, if the governor reclaims memory in use
# over and over, or if the last of the hours is worse than the first
# (guest/tests/test_cases/src/test_cells_per_host/soak.rs). Says how many VMs the host held, and
# each quarter of the hold in figures.
#
#   scripts/full-host-soak.sh [--zygote] [RESULTS]
#
# --zygote restores the VMs of one snapshot, their RAM shared in the daemon's cache until they write
# it, rather than boot each.
#
# Linux with KVM and passwordless sudo, as scripts/test-e2e.sh, which this runs: a hotbed command's
# VM (`hotbed run --kvm`), all of whose memory it fills. CLADEFS_CELLS_HOLD_SECS is how long it holds
# the host (default 7200), CLADEFS_CELLS_MAX the most VMs; CLADEFS_E2E_PREBUILT and
# CLADEFS_E2E_HARNESS another build's daemon under this tree's harness, so that two builds are
# compared at one number of VMs, in two equal VMs at once.
#
# The schedule (hotbed skills get hotbed-schedules):
#
#   hotbed schedule add full-host-soak -r cladefs --cron '0 2 * * *' --arch amd64 --vm-mem 12G \
#       --mem 12G --kind test --hard-limit 5h --queue-limit 90m \
#       -d "Hold a host full of working VMs for two hours (board 19927)" -- scripts/full-host-soak.sh
#
# A failure is a bug: it gets a board task (type=bug, tag.nightly=yes), as the nightly's do.
set -euo pipefail
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
case=cells-per-host-soak
if [ "${1:-}" = --zygote ]; then
    case=cells-per-host-soak-zygote
    shift
fi
mkdir -p "$repo/target"
results=${1:-$(mktemp -d "$repo/target/full-host-soak.XXXXXX")}
mkdir -p "$results"
results=$(cd "$results" && pwd)
status=0
CLADEFS_E2E_RESULTS="$results/e2e" CLADEFS_E2E_REPEATS=1 "$repo/scripts/test-e2e.sh" "$case" || status=1
"$repo/scripts/cells-per-host.py" --case "$case" --json "$results/soak.json" "$results" \
    > "$results/soak.md" || status=1
cat "$results/soak.md"
exit "$status"
