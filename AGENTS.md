# Working on cladefs

This file holds universal invariants, footguns, and routing to subsystem docs.
Read the matching doc under [Internal docs by area](#internal-docs-by-area) before changing code in that area.
Keep this file lean: CI enforces a byte-size ratchet (`scripts/agent-context-budget.json`).

## Words and Markdown

- **Glossary:** [docs/glossary.md](docs/glossary.md) defines one word per concept and words to avoid.
  Use its terms in new code, docs, and tasks, and update it when a term of art is added or changes meaning.
- **Markdown:** Every Markdown file keeps one sentence per line, however long, so diffs show the sentences that changed (user rule, 2026-12-24).
  Run `scripts/markdown.sh --fix` (powered by `rumdl` and `.rumdl.toml`); CI fails on files that drift.
- **Crate names:** Every cladefs crate in `crates/` uses lowercase underscores (`bucket_cell`, `local_cell`) matching its Rust import name; commands keep hyphens (`cladefs-gc`).
  Enforced by `scripts/tests/test_crate_names.py`.

## Production: a host is a pod, and none comes back

`cladefsd` and the sandbox host run in one Kubernetes Deployment, not a StatefulSet ([docs/operating.md](docs/operating.md#production-a-host-is-a-pod)).

- **A host's end is the ordinary case,** not a fault: moving every VM off and draining clean is a path to test and measure repeatedly.
- **Nothing may need a host, its disk, or its address to come back:** whatever a pod's end leaves half done, another host must be able to finish from the bucket.
- **No remedy may ask for a lost host's disk,** and none may wait for an operator where the control plane could act.
- A fixed host (a test host, a Mac) keeps its disk: never take what works there as proof for production.

## Always use Bazel: never build, test, or lint with Cargo

Always use `bazel` (`bazel build`, `bazel test`, `bazel run`, `bazel build --config=clippy-cladefs`); direct `cargo` invocations are banned (user rule, 2026-12-07).
Keep `Cargo.toml`/`Cargo.lock` and `BUILD.bazel`/`MODULE.bazel` (`_MEMBER_MANIFESTS`) in sync, and put shared build settings in `.bazelrc`.
Every Linux target links with `lld` (`//tools/bazel:rust_lld`); see [build-and-bazel.md](docs/internals/build-and-bazel.md).

## NEVER accidentally revert `vendor/firecracker`

`vendor/firecracker` is a git submodule whose checkout can lag behind `HEAD` after a pull, merge, or rebase.

- **Never use `git add -A`, `git add .`, or `git commit -a`.**
  Stage explicit file paths only.
- **Check `git diff --cached -- vendor/firecracker`** before every commit and push.
- Resync a stale checkout with `git submodule update --init vendor/firecracker`, never `git add vendor/firecracker`.
- See [firecracker-and-workerd.md](docs/internals/firecracker-and-workerd.md) for intentional Firecracker series updates and `vendor/workerd` rules (`workerd` is never built in normal builds or CI).

## Frozen formats and storage-version ratchets

Every persistent on-disk and bucket format family is pinned by an append-only golden corpus under `formats/<family>/`, gated by the bucket's monotonic `storage` ratchet (`OLDEST_STORAGE = 14`; 2026-12-24 baseline).

- **Old versions are ALWAYS readable:** never edit or delete golden corpus files or raise `oldest` without user sign-off (`Breaks-format:` trailer naming the hotbed question).
- **Ask the user before bumping a storage version:** recommend a bump when it is the cleanest design, and get direct confirmation first.
- **New versions wait for the ratchet:** production encoders take an explicit format/storage version (`Bucket::ratchet()` has no default), write `CURRENT_STORAGE` and `CURRENT_STORAGE - 1`, and refuse unsupported features with `ENOTSUP` until ratcheted.
- Full rules, write floor, compile-time enforcement, proto compat (`buf breaking`), and upgrade-boundary test requirements live in [frozen-formats.md](docs/internals/frozen-formats.md).

## Core runtime invariants

- **Trust boundaries (board 5702):** VM wire requests, virtio chains, peer logs/parts, host disk reads, unverified bucket objects, image layers, snapshots, and guest disks are untrusted.
  Decode once at the boundary, deny unchecked arithmetic/indexing (`#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]`), and bound work by protocol limits.
- **No silent fallbacks (TASK-350, board 6908):** When a cheap path fails, fail hard rather than falling back to a costlier path.
  Never silently swallow errors with `.ok()`, `Err(_)`, or `let _ =` without an inline justification (`scripts/rust-rules.py`'s `silent-fallback`).
- **One memory budget, no OS page cache (TASK-433):** All cell and cache data bypasses the OS page cache (`O_DIRECT` / `F_NOCACHE`) and lives under the daemon governor (`local_cell::pages`).
- **Minimal `fsync` (board 16619):** `fsync` commit replies do only what ordering/durability requires; move housekeeping and reclaim to background tasks.
- **No process-wide daemon statics (board 10962):** Keep per-host state on `Host`/`Daemon` so MadSim can run multiple hosts in one process (`process-wide-static` rule).
- **Transient faults pass:** Outages, `ENOSPC`, and FD exhaustion must recover without restart.
- Full checklists live in [trust-and-runtime.md](docs/internals/trust-and-runtime.md).

## Testing, verification, and bug-fix discipline

- **No trivial unit tests:** Rely on end-to-end and simulation tests by default; write a unit test only for edge cases, parsers, or interleavings those miss.
- **Simulation (MadSim and Falsim):** Use both the unified coverage-guided MadSim world (`crates/cladefs/tests/sim/`, `--config=madsim`, with exhaustive enum/config/RPC guards in `sim/coverage_guards.rs` and `sim/rpc_inventory.rs`) and full-VM Falsim exploration (`--config=falsim-x86_64`, `//:falsim_bins`) with `BUGGIFY` sites in production code.
- **New subsystems ship with the full verification stack** (`host_fs::Fs`, MadSim faults/drain, Shuttle, hostile edge `proptest`s, tight-cap density tests) in the same change.
- **Never write a test around a bug:** File a task first, cite it in a comment, and explain any weakened check or newly added lint/rule suppression in a `Weakens-tests:` trailer in both commit and PR squash messages (`scripts/test-weakening.py`).
- **Every bug exposes a blind spot and questions the structure:** Name why tests stayed green, add a test for the bug class, put the bug back and confirm the test fails, look around for the same blind spot, and check whether structure can make the class impossible.
- **Check `dead-ends/` before designing** and add a file when abandoning an approach; never delete dead-end files.
- **Agents check agents:** Use `.agent-role` split roles when separating test/fix sessions, and run Hotbed reviews for load-bearing changes.
- See [testing-and-verification.md](docs/internals/testing-and-verification.md) and [review-and-workflow.md](docs/internals/review-and-workflow.md).

## Internal docs by area

Read the matching doc before changing code in that area.

| Area | Read first |
|---|---|
| Vocabulary and naming | [docs/glossary.md](docs/glossary.md) |
| Code layout and request trace | [docs/code.md](docs/code.md), [docs/architecture.md](docs/architecture.md) |
| Bazel, Cargo sync, crate names, `lld` linkers | [docs/internals/build-and-bazel.md](docs/internals/build-and-bazel.md) |
| `vendor/firecracker` series and `vendor/workerd` | [docs/internals/firecracker-and-workerd.md](docs/internals/firecracker-and-workerd.md) |
| Frozen formats, corpus, storage ratchets, proto compat | [docs/internals/frozen-formats.md](docs/internals/frozen-formats.md) |
| Trust boundaries, silent fallbacks, memory budget, `fsync`, statics, transient faults | [docs/internals/trust-and-runtime.md](docs/internals/trust-and-runtime.md) |
| MadSim, Stateright, Shuttle, Loom, Falsim, CI/nightly hunters, verification stack | [docs/internals/testing-and-verification.md](docs/internals/testing-and-verification.md), [docs/testing.md](docs/testing.md) |
| Split roles, Hotbed reviews, bug blind spots, structural fixes, `dead-ends/` | [docs/internals/review-and-workflow.md](docs/internals/review-and-workflow.md) |
| Structured profiling store (`profiles/`) and schema evolution | [docs/internals/profiling.md](docs/internals/profiling.md), [profiles/SCHEMA.md](profiles/SCHEMA.md) |
| Fused Wasm64 `unkernel` guests (`gpl/`, no `kwemu`) | [docs/internals/unkernel-wasm64.md](docs/internals/unkernel-wasm64.md) |
| Apple Silicon `libmachine` / HVF VMM and `machined` | [docs/internals/libmachine.md](docs/internals/libmachine.md) |
| Memory ordering and lock-free atomics | [docs/memory-ordering.md](docs/memory-ordering.md) |
| Production operations, Kubernetes pods, configuration | [docs/operating.md](docs/operating.md) |
