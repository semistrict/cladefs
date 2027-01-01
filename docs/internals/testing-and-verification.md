# Testing, Simulation, and Verification Stack

## No trivial unit tests: an end-to-end or simulation test covers it, or nothing

The user's rule (2026-11-21): no test is better than a trivial one.
Behaviour an end-to-end test (a daemon, a control API, a mount) or a simulation test (`tests/madsim.rs`, Shuttle, Stateright) already exercises gets no unit test of its own: that is the default.
A unit test earns its place only by reaching what those can't reach, or reach only by luck: a pure function's edge cases, a parser's malformed inputs, an interleaving.
A unit test restating its code (a map's insert and remove, a getter, a constant) is never written; one found is deleted, saying so in a `Weakens-tests:` line.

## Simulation: use both MadSim and Falsim

Use both simulators together because they cover complementary layers:

- **MadSim (`crates/cladefs/tests/sim/`, `--config=madsim`, shared by `crates/cladefs/tests/madsim_fuzz.rs` and `crates/cladefs/tests/madsim.rs`, doc-24):** Fast deterministic multi-host in-process simulation running real `cladefsd` daemons under one seed with always-on LLVM SanCov + CmpLog + protocol `StateTrace` (`local_cell::sim` has been retired and deleted).
  - **Impossible to bypass:** Every distributed enum (`Fsync`, `FsyncLevel`, `Kind`, `CellKind`, `Commit`, `gcs_server::Layout`, `RatchetPolicy`, `DiskPlacement`, `DrainMode`, `Decision`), daemon config section (`BucketConfig`, `DaemonConfig`, `DiskDefaultsConfig`, `DiskEntryConfig`, `MemoryConfig`, `PeersConfig`), and `bucket_cell::Rules` entry is exhaustively matched in `crates/cladefs/tests/sim/coverage_guards.rs` (`#[deny(clippy::wildcard_enum_match_arm)]`).
    Every proto RPC in `cladefsd.proto` and `peer.proto` is inventoried in `crates/cladefs/tests/sim/rpc_inventory.rs` (checked in CI by `scripts/tests/test_sim_exhaustiveness.py` and `scripts/test-weakening.py`).
    Request builders in `sim/rpc.rs` ban `..Default::default()` (`scripts/rust-rules.py`'s `sim-no-default-request`), and `sim_corpus_reaches_all_modes_and_buggify_sites` asserts at runtime that every active mode, config family, Peer WAL phase, and live SanCov edge coverage is hit.
- **Falsim (`--config=falsim-x86_64`, `falsim-sancov-x86_64`, `//:falsim_bins`, `tools/falsim/`):** Full-VM deterministic record/replay exploration over a real Linux kernel (`userfaultfd`, `O_DIRECT`, `F_COMMIT_VQ`, VirtIO disk power-loss, and nested Firecracker `vm_crash`), catching kernel/syscall/VM-boundary bugs that in-process simulation cannot see.
- A rare interleaving comes from a `BUGGIFY` site in production code (`bucket_cell::buggify`, `buggify::maybe_yield`, `buggify::probe`, `buggify_fault!`), never from a harness faking it; seeds and coverage-guided mutations cost compute and run in parallel.

## Testing and verification infrastructure

Every tool below runs through Bazel (never raw `cargo`):

- **Compact local pre-push check (`scripts/check-changed.py --compact`):** Wraps `scripts/ci-matrix.py` to run fast static checks (`rust-rules.py`, `format-freeze.py`, `test-weakening.py`, `check-exclusions.py`, `check-prose.py`, `check-agent-context-budget.py`, `markdown.sh`) plus targeted Bazel `rustfmt`/`clippy`/script tests for changed files, extracting a compact ~40-line diagnostic window around the first failure.
- **Automated bug-fix proof (`scripts/prove-fix.py <bazel_test_target> [--filter ...] --base origin/main`):** Applies only the test diff onto a clean worktree at `base`, verifies it builds and fails specifically on a test assertion (distinct exit codes for compile error vs assertion failure vs empty filter), and confirms it passes on `head`.

- **Unified Coverage-Guided MadSim + BUGGIFY (`bazel test --config=madsim //crates/cladefs:madsim_test //crates/cladefs:madsim_fuzz_test`):** Single deterministic multi-host simulator (`crates/cladefs/tests/sim/`) running real `cladefsd` daemons, collectors, Peer WAL, ephemeral migrations, persistent handovers, GCS regional/zonal servers, and bucket/disk/network faults under one seed with always-on LLVM SanCov 8-bit edge counters + CmpLog + protocol `StateTrace` (`//crates/fuzz_engine:sancov_rt`).
  Inject rare interleavings in production code with `bucket_cell::buggify!` / `buggify::hold(...)` (enabled via `buggify::enable(seed)`), and record protocol violations with `buggify::violated(...)`.
- **Stateright (`bazel test //crates/spec_models:all_specs` or `//crates/spec_models:<name>_spec_test`):** Model-checked protocol specs in `crates/spec_models/` (with `SYMMETRY`/`VIEW` reduction via `Representative` and exact `WF`/`SF` liveness checking in `liveness.rs`).
  Every rule/guard must ship with a failing mutation (`check_mutation`) and reachability witness (`check_reaches`).
- **Shuttle (`bazel test //:shuttle_loom_unit_tests`, `bazel test --config=sim //crates/local_cell:shuttle_test`):** Deterministic thread-interleaving explorer for concurrent lock, lifecycle, and drain state machines without requiring special kernel devices.
- **Loom (`//crates/...:*_loom_test`, `scripts/loom-mutants.sh --check`):** Exhaustive atomic memory ordering verification for lock-free / atomic hot paths.
- **Hand mutants (`crates/*/mutants.sh --check`):** Intentional bug patches pinned to specific killer tests so regressions stay caught (`scripts/test.sh` validates patch syntax).
- **Fault injection & crash testing (`host_fs::Fs`, `fault_injection`, `bucket_cell::fault_proxy`):** Seccomp syscall faults/stalls (`cladefsd`'s `tests::transient`), S3 proxy outages/5xx/resets, and `host_fs::crash` power-loss recovery.
- **Proptest & hostile bounds:** Edge-heavy (`0`, `1`, `MAX`, `MAX+1`, corrupt) fuzzing of every trust boundary, plus `cladefs_core::heap::Bounded` memory-budget checks.
- **Falsim (`--config=falsim-x86_64`, `falsim-sancov-x86_64`):** Full-VM deterministic record/replay exploration; place `buggify::maybe_yield`, `buggify::probe`, and `buggify_fault!` at async/branch seams (zero-cost no-ops in normal builds).
  The Hotbed schedule `falsim-explore-nightly` selects individual Rust tests in `//tools/falsim:exploration`.
  The same static libtest binary selects the test on the host and runs its body on the guest alongside `//:falsim_bins`.
  Run `FALSIM_BACKEND=hotbed EXPLORE_SUITES=mixed EXPLORE_BRANCHES=8 tools/falsim/run_kvm_explore.sh` on a signed-in Linux x86_64 workstation or inside a Hotbed workspace.
  Hotbed syncs the stable base OS image (`cladefs-rootfs-os-x86_64`) and mounts the built application runtime tree (`FALSIM_RUNTIME_DIR`) plus the test executable read-only at `/app`.
  Inside a workspace the SDK uses the built-in bridge.
  On a workstation it uses the signed-in CLI with `HOTBED_PROJECT` defaulting to `cladefs`.
  Use `EXPLORE_SHARDS` for multiple Hotbed workers and `EXPLORE_JOBS` for concurrent branches per worker.
  Use `FALSIM_BACKEND=local` on a KVM machine to fetch the checksum-verified prebuilt runtime for the pinned `vendor/falsim` commit, or set `FALSIM_BIN`, `FALSIM_KERNEL` and `FALSIM_INITRD` together.
  The Rust framework crates (`falsim-sdk`, `falsim-trace`, `falsim-test`) build directly from the `vendor/falsim` submodule so both repositories can evolve together.
  List cases with `bazel run --config=musl-x86_64 //tools/falsim:exploration -- --list` (or run `bazel-bin/tools/falsim/exploration --list` after the first build).
  To rerun one test directly, set `HOTBED_PROJECT=cladefs FALSIM_BACKEND=hotbed FALSIM_ROOTFS=target/falsim-artifacts/cladefs-rootfs-os-x86_64.snapshot FALSIM_RUNTIME_DIR=target/falsim-artifacts/runtime-falsim-sancov-x86_64` and run `bazel-bin/tools/falsim/exploration --exact mixed --nocapture`.
  Use `runtime-falsim-sancov-x86_64-vm` for `vm_*` tests.
  Use `SKIP_ROOTFS_BUILD=1` to skip rebuilding the shared OS image when only application binaries or test code changed.
  Each attempt saves its report and any failure reproducer under `target/falsim-artifacts/<test>/`.
  Readiness precedes `sim::checkpoint()`.
  A branch that started the selected test and failed solely by exhausting virtual time counts as inconclusive.
  At least one branch must finish successfully, all required probes must fire, and any assertion, worker failure or host timeout fails the test.
  The saved engine report keeps the original verdict and outcomes, including inconclusive branches.
  A short run can miss required coverage, especially in `online_sweep` and `k8s_rolling_churn`.
  Its suite `vm_crash` runs the guest side too: our Firecracker and guest kernel on nested KVM, killed in the midst of ext4 writes on a disk cell; one vCPU a VM, as an inner guest that spins stops Falsim's clock.
- **Guest / VMM end-to-end:** Firecracker KVM tests on Linux (`test (firecracker)`), HVF/libmachine guest tests on macOS, and extension tests (`//crates/sqlite_cladefs_ext:...`).
- **CI and nightly hunters (`ci.yml`, `release.yml`, `nightly.yml`, `hunt.yml`):** `ci.yml` and `release.yml` run on GitHub Actions only: do not register them on hotbed or duplicate GitHub CI checks on hotbed.
  Hotbed runs only the Hotbed-scaled nightly hunters with disjoint seeds (`hunt.yml`, plus `nightly.yml`'s `plan`/`madsim-build`/`madsim-soak` with the 9 non-scaled GitHub-run jobs excluded), sized by `scripts/hunt-scale.py` (madsim seeds, fuzz seconds and corpus, soak, hostile cases, F_DISK seeds, proptests).
  A new hunter takes its size from the plan, not a constant; hotbed's schedule runs the copy registered, so re-register `nightly`/`hunt` after a change to them lands (hotbed board 17505).

## New subsystems ship with the verification stack

Any new daemon subsystem, storage path, or kernel interface ships with its verification layers in the same change, never deferred to follow-up tasks (reviews 500–501):

- **All daemon storage goes through `host_fs::Fs`.**
  Keep persistent and cache file I/O on `host_fs::Fs` (never raw `std::fs`) so `host_fs::crash` and `fault_injection` cover it automatically, and run blocking filesystem work off async workers and outside locks.
- **No whole-file lint exemptions.**
  Exempt individual items with a justifying comment in `scripts/rust-rules.py` rather than excluding an entire file.
- **Fault, crash, and simulation.**
  Wire new multi-host or bucket-backed subsystems into the `madsim` world (`crates/cladefs/tests/madsim.rs`) with `bucket_cell::fault_proxy` outage windows, `SetScopedPeers` churn, crash/restart, and `SIGTERM` drain oracles.
- **Concurrency and drain interleavings.**
  Put kernel/OS backends behind a trait so `shuttle` tests exercise concurrent lifecycle calls, error paths (`ENOSPC`/partial failures), and `SIGTERM` drain deterministically without requiring special host devices.
- **Hostile bounds, budgets, and integrity.**
  Add writer↔decoder edge `proptest`s (`0`, `1`, `MAX`, `MAX+1`, duplicates, corrupt/byzantine peers, disk bit-flips, key collisions), sparse/oversized recovery checks under `cladefs_core::heap::Bounded`, and a tight-cap density test (small RAM, disk, and `RLIMIT_NOFILE`) asserting `O(1)` open FDs and post-eviction fallback.
- **Kernel/`unsafe` I/O lifetimes.**
  Tie kernel-borrowed buffers (e.g. `io_uring` payloads) to completion in types (prefer `PollAdd` over raw pointer reads) and exercise `unsafe` kernel paths under ASan with signal-interrupt stress.

## Never write a test around a bug

The user's rule (2026-11-12): when a test only passes by steering clear of what the code under test gets wrong (inputs picked so the bug can't show, a bound loosened to match it, a check left out), that is a bug found.
File it as a task first, and name the task in a comment at the workaround.
A test bent around a bug with no task merges never.
The workaround goes when the bug is fixed.
Found by TASK-293: the collector never compacted compressed segments, as it measured live bytes against their compressed size.
TASK-175's compaction test had fed it incompressible bytes "so that the objects' sizes are their extents'" a week before, with no task filed.

A commit that weakens a check (an assertion gone, a test ignored or removed, a bound loosened, a count of cases or seeds lowered, an invariant or mutant dropped, or a lint/rule suppression added or broadened) says why in a `Weakens-tests:` line of its message: the bug's task, or why it is no weaker.
CI's `test-weakening` job fails a push without one (`scripts/test-weakening.py`; `git config core.hooksPath scripts/hooks` checks at commit).
A pull request's squash lands with its description for message, not its commits': the line goes in the description too, which CI's `Squash message` workflow checks (so does a `Breaks-format:` line).
