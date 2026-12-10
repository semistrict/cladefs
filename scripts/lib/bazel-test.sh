# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

# Shared helper for building Bazel Rust test targets and running a regex-filtered subset of their
# tests directly (used by scripts/test.sh's firecracker/guest parts and scripts/test-{rustfs,
# azurite,local-kms,openbao}.sh).
#
# Usage:
#   bazel_run_filtered_tests [OPTIONS] REGEX TARGET...
#
# Options:
#   --config CFG       Pass `--config=CFG` to bazel build / cquery (repeatable)
#   --ignored-only     List and run only `#[ignore]` tests
#   --include-ignored  List and run both normal and `#[ignore]` tests
#   --sudo             Execute matched test binaries under `sudo --preserve-env`
#   --sequential       Run matched tests one at a time (default: parallel)
#   --allow-empty      Do not fail if REGEX matches zero tests
bazel_run_filtered_tests() {
    local -a bazel_configs=()
    local ignored_mode="normal"
    local use_sudo=0
    local sequential=0
    local allow_empty=0
    while [[ $# -gt 0 ]]; do
        case "$1" in
            --config)
                bazel_configs+=("--config=$2")
                shift 2
                ;;
            --config=*)
                bazel_configs+=("$1")
                shift
                ;;
            --ignored-only)
                ignored_mode="only"
                shift
                ;;
            --include-ignored)
                ignored_mode="all"
                shift
                ;;
            --sudo)
                use_sudo=1
                shift
                ;;
            --sequential)
                sequential=1
                shift
                ;;
            --allow-empty)
                allow_empty=1
                shift
                ;;
            --)
                shift
                break
                ;;
            -*)
                echo "bazel_run_filtered_tests: unknown option $1" >&2
                return 2
                ;;
            *)
                break
                ;;
        esac
    done
    local regex="$1"
    shift
    local -a targets=("$@")
    if (( ${#targets[@]} == 0 )); then
        echo "bazel_run_filtered_tests: no Bazel targets provided" >&2
        return 2
    fi

    bazel build ${bazel_configs[@]+"${bazel_configs[@]}"} "${targets[@]}"

    local -a bins=()
    local target bin
    for target in "${targets[@]}"; do
        bin="$(bazel cquery ${bazel_configs[@]+"${bazel_configs[@]}"} --output=files "$target" 2>/dev/null | head -n 1)"
        if [[ -z $bin || ! -x $bin ]]; then
            echo "bazel_run_filtered_tests: failed to locate executable for $target (got '$bin')" >&2
            return 1
        fi
        bins+=("$bin")
    done

    python3 - "$regex" "$ignored_mode" "$use_sudo" "$sequential" "$allow_empty" "${bins[@]}" <<'PY'
import os, re, subprocess, sys
from concurrent.futures import ThreadPoolExecutor, as_completed

regex = re.compile(sys.argv[1])
ignored_mode = sys.argv[2]
use_sudo = sys.argv[3] == "1"
sequential = sys.argv[4] == "1"
allow_empty = sys.argv[5] == "1"
bins = sys.argv[6:]

env = dict(os.environ)
env.setdefault("CLADEFSD_HEADROOM", "0")
env.setdefault("CLADEFSD_PEER_TLS", "crates/cladefs/tests/peer-tls")

list_flags = ["--list", "--format", "terse"]
run_flags = ["--exact", "--nocapture"]
if ignored_mode == "only":
    list_flags.append("--ignored")
    run_flags.append("--ignored")
elif ignored_mode == "all":
    list_flags.append("--include-ignored")
    run_flags.append("--include-ignored")

matched = []
for b in bins:
    listed = subprocess.run([b, *list_flags], capture_output=True, text=True, check=False)
    if listed.returncode != 0:
        sys.stderr.write(listed.stdout + listed.stderr)
        sys.exit(listed.returncode)
    for line in listed.stdout.splitlines():
        if line.endswith(": test"):
            name = line[:-len(": test")]
            if regex.search(name):
                matched.append((b, name))

if not matched:
    if allow_empty:
        print(f"bazel_run_filtered_tests: 0 tests matched /{regex.pattern}/ (allowed)", file=sys.stderr)
        sys.exit(0)
    print(f"bazel_run_filtered_tests: 0 tests matched /{regex.pattern}/ across {bins}", file=sys.stderr)
    sys.exit(1)

def run_one(item):
    b, name = item
    abs_bin = os.path.abspath(b)
    runfiles_main = f"{abs_bin}.runfiles/_main"
    cwd = runfiles_main if os.path.isdir(runfiles_main) else os.getcwd()
    cmd = [abs_bin, *run_flags, name]
    if use_sudo and os.geteuid() != 0:
        cmd = ["sudo", "--preserve-env", "env", f"PATH={env.get('PATH', '')}", f"HOME={env.get('HOME', '')}", *cmd]
    proc = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True, check=False)
    return b, name, proc.returncode, proc.stdout, proc.stderr

workers = 1 if sequential else max(1, min(len(matched), os.cpu_count() or 4))
failures = []
with ThreadPoolExecutor(max_workers=workers) as pool:
    for fut in as_completed([pool.submit(run_one, item) for item in matched]):
        b, name, rc, out, err = fut.result()
        if rc != 0:
            failures.append((b, name, rc, out, err))

for b, name, rc, out, err in sorted(failures):
    print(f"FAIL {b} {name} (exit {rc}):", file=sys.stderr)
    if out:
        sys.stderr.write(out)
    if err:
        sys.stderr.write(err)

print(f"bazel_run_filtered_tests: {len(matched) - len(failures)}/{len(matched)} passed", file=sys.stderr)
sys.exit(1 if failures else 0)
PY
}
