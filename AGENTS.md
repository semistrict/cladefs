# Working on cladefs

## Words: docs/glossary.md

`docs/glossary.md` is the project's glossary: one word per concept, and the words to avoid.
Use its terms in new code, docs and tasks; where it lists a word as ambiguous, say the qualified form.
A new term of art, or one that changed meaning, goes into it with the change.

## Production: a host is a pod, and none comes back

How production runs (the user, 2026-12-26): `cladefsd` and the sandbox host are in one Kubernetes Deployment, not a StatefulSet.
Their pods are ended often, the VMs moved to other hosts first; a separate control plane outlives them all and sets how many there are ([docs/operating.md](docs/operating.md#production-a-host-is-a-pod)).
What follows for design, code and tests:

- **A host's end is the ordinary case,** not a fault: moving every VM off and draining clean is a path to test and measure, many times over.
- **Nothing may need a host, its disk or its address to come back.**
  "The next daemon on this host will finish it" holds only for a daemon that crashed in a pod still there; what a pod's end leaves half done, another host must be able to finish from the bucket.
- **No remedy may ask for a lost host's disk,** and none may wait for an operator where the control plane could act.
- A **fixed host** (a test host, a Mac) keeps its disk: never take what works there as proof for production.

## Markdown: a line per sentence

The user's rule (2026-12-24): every Markdown file keeps each sentence on a line of its own, however long, so that a diff shows the sentences that changed.
`scripts/markdown.sh --fix` rewraps, with rumdl (`.rumdl.toml`), and CI's `markdown` job fails on a file that isn't.
After a merge conflict over wrapping, take either side's text and run it again.

## Crate names: underscores

A crate of cladefs's own is named in lower case with underscores (`bucket_cell`, `local_cell`), and lives in the directory of that name in `crates/`: the name Rust code says (`use bucket_cell::Bucket`), so that one spelling finds a crate in code, manifests, Bazel labels and scripts (the user asked for a convention, 2026-11-27).
Commands keep their hyphens, whatever crate builds them: binaries (`cladefs-gc`) and examples.

`scripts/tests/test_crate_names.py` holds every cladefs crate to this convention (`HYPHENATED` is empty; no hyphenated crate may be added).

## Always use Bazel: never build, test, or lint with Cargo

The user's rule (2026-12-07): **always use `bazel`** for building, testing, running, and linting (`bazel build`, `bazel test`, `bazel run`, `bazel build --config=clippy-cladefs`).
Direct `cargo` invocations (`cargo build`, `cargo check`, `cargo test`, `cargo nextest`, `cargo clippy`, `cargo run`) are banned.

Keep `Cargo.toml`/`Cargo.lock` and `BUILD.bazel`/`MODULE.bazel` in sync whenever adding or moving a crate, binary, test, or dependency (`_MEMBER_MANIFESTS` in `MODULE.bazel` for new workspace crates), since Bazel's `crate_universe` resolves Rust dependencies from `Cargo.toml`/`Cargo.lock`.
Common configs live in `.bazelrc` (`--config=clippy-cladefs`, `--config=madsim`, `--config=sim`, `--config=release`, `--config=musl-x86_64`, `--config=musl-aarch64`) and top-level bundles in `BUILD.bazel` (`//:release_bins`, `//:vmm_bins`, `//crates/...`, `//go/...`, `//scripts/...`); a setting a build needs goes into `.bazelrc`, not a command line.

**Linkers (2026-12-09):** every Linux build (glibc, static musl `x86_64`/`aarch64`, `madsim`, and `rewind`/`rewind-sancov`) links with **`lld`** — via `//tools/bazel:rust_lld` (`LINUX_LLD_LINK_DEPS`, which exposes `@rules_rust`'s hermetic `gcc-ld/ld.lld` to both glibc GCC and `toolchains_musl` cross-GCC) plus `build:linux --host_linkopt=-fuse-ld=lld` for Linux exec tools/proc-macros, which takes the system's `ld.lld`: `scripts/host-packages.txt` installs it on hotbed and the test hosts, and in CI `.github/actions/bazel` alone does, for every Bazel job (no job lists it; board 17457).
GNU `ld.bfd` is single-threaded and OOMs constrained hosts (2–3 GiB RSS, >60 s per large link; board 16820), while `mold` does not support the `SECTIONS` linker script (`tools/bazel/rewind-cov.ld`) needed by `--config=rewind-sancov`; `lld` is fast, uniform across every Linux target, and bundled hermetically with `rustc`.
macOS stays on Apple `ld`.

## NEVER accidentally revert `vendor/firecracker` when committing

**WARNING:** `vendor/firecracker` is a git submodule.
When another session advances it on `main` and you pull, merge, or rebase in an older worktree, git updates the branch's pointer to the new commit but leaves the submodule checkout on disk at its old commit—so `git status` shows `modified: vendor/firecracker`.
Running `git add -A`, `git add .`, or `git commit -a` then **silently reverts `vendor/firecracker`** back to the stale commit (this broke `main` in `b781ff302` / TASK-166 and `dc265368e` / board 10879).

- **Never use `git add -A`, `git add .`, or `git commit -a`.**
  Stage explicit file paths only.
- **Check `git diff --cached -- vendor/firecracker`** before every commit and push: unless you intentionally updated the Firecracker series, `vendor/firecracker` must not appear in your diff.
- If `vendor/firecracker` shows modified after a pull, merge, or rebase, sync it to `HEAD` with `git submodule update --init vendor/firecracker`—never `git add vendor/firecracker`.
- Intentional Firecracker series updates must also update `.gitmodules` and `vendor/firecracker.rewrites` (when rewriting a series), and pass `scripts/firecracker-forward.sh origin/main HEAD`.
- The series' tip builds both ways against cladefs's crates as they are (`scripts/firecracker-series-check.sh`, CI's `firecracker-series`); the commits below it are not held to today's crates (the user's call, 2026-12-05, after board 16100's rewrite to r9).
  A change to what the `cladefs` feature takes of `crates/virtio_extent` or `crates/cladefs` may go on top of the series as a commit of its own; a rewrite (`cladefs-v1.18.0-rN+1`, its line in `vendor/firecracker.rewrites`) is for when the series itself should read cleanly.

## workerd: built only when asked, never in a normal build or CI

workerd's cluster runs on SQLite cells (board 16889) from `vendor/workerd`, a submodule of `semistrict/workerd`, branch `cladefs`, always based on Cloudflare's latest main (the user, 2026-12-08: it must never slow down a normal build, nor CI).
Its `update = none` keeps every `git submodule update --init [--recursive]` (CI's checkouts, hotbed's bases) from cloning it, and `.bazelignore` keeps `//...` out of it.
workerd's `MODULE.bazel` uses `include()`, which only a root module may, so workerd builds as a workspace of its own, never as a `bazel_dep`.

- **Build it:** `bazel run //tools/workerd [-- BAZEL_ARGS...]` checks the submodule out at its pinned commit and builds `//src/workerd/server:workerd` with workerd's Bazel.
  Nothing else may depend on it.
- **Test it on cells:** `bazel run //tools/workerd:test [-- BAZEL_ARGS...]` (Linux) builds this tree's `cladefsd` and `libsqlite_cladefs_ext.so` and runs workerd's cluster suite with each node beside a cladefsd of its own, its objects' databases in SQLite cells (`ClusterConfig.cells`; `--test_filter=RE` narrows it).
  The process running it needs `/dev/userfaultfd`.
  `bazel run //tools/workerd:test -- --multithreaded` selects the two-node worker pool suite.
  Append `--test_env=CLUSTER_CELLS_EMBEDDED=1` to run either suite with an embedded daemon per node.
- **Change workerd:** in a worktree of semistrict/workerd, on `cladefs` rebased onto Cloudflare's main.
  Every commit pinned gets a permanent tag in the fork, `cladefs-pin-<first 12 of its SHA>`, pushed before the pin moves: a rebase force-pushes `cladefs`, and the pin's fetch by SHA (`--depth 1`) needs the commit kept on a tag for every older cladefs commit to build.
  Move the pin with `git -C vendor/workerd checkout <commit>`, then `git add vendor/workerd` by name.
- **A stale checkout:** after the pin moves, a worktree that built workerd once shows `modified: vendor/workerd`.
  `git submodule update --init` skips it (`update = none`): resync with `git submodule update --checkout vendor/workerd` (or another `bazel run //tools/workerd`), never `git add -A`.

## Frozen formats and storage-version ratchets: old versions stay readable, new versions wait for the ratchet

The user's rule (2026-11-23, updated 2026-12-24; doc-28): every persistent on-disk and bucket format family (bucket layout, bucket events, bucket metadata, WAL loss declarations, cell directories, cell records, ephemeral hosts, extent frames, block devices, all KMS backends, Firecracker snapshot extent state, and machine snapshot metadata) is pinned by its golden corpus under `formats/<family>/`, while upgrade gating uses a single monotonic ratchet number stored in each bucket's metadata (`metadata.json`: `storage`, what its hosts write; `storage_versions`, every version the bucket may hold objects of).

**The baseline is 2026-12-24.**
cladefs was not in production yet, so every version before 2026-12-22's was dropped, once (hotbed question 742), and then storage version 13 for 14 (hotbed question 744): each family's `oldest` is its version of that day, and `OLDEST_STORAGE` is 14.
A bucket at 13 is converted, with its hosts stopped, by `cladefsctl sweep-storage` (`bucket_cell::upgrade`), the only code that reads it, which goes with the next storage version.
Everything below holds from there on; that a format is young, or that "nothing uses it yet", is no reason to drop another version.

- **A field added is a new version of its family.**
  Moving every format to keep the fields it doesn't know was dropped (the user, 2026-12-23; `dead-ends/unknown-fields-kept-by-every-format.md`): don't start it again.
  Only the JSON of bucket metadata and WAL loss declarations keeps them (`#[serde(flatten)] unknown`), so a field is added there without a bump; keep that as it is.
  Bucket events are protobuf, but an older build drops what it doesn't know when it publishes, so a field there is a new version too.
- **Do not discourage new storage versions when they are the best design — just ask the user for confirmation.**
  If bumping a storage version is the cleanest way to solve a problem, recommend it and ask the user directly in conversation for confirmation before making the change (never decide it on your own).
- **Old versions are ALWAYS readable.**
  Every later build must read every version from each family's frozen `oldest` through `current` (`oldest..=current` of its `formats::Format`, through `Format::check`) and refuse any other by name.
  Never make backwards-incompatible changes: stored data from every frozen version must remain readable indefinitely, with old types and decoders preserved and converted on read (e.g., `From<V46> for V47`).
  Nothing is rewritten in place to convert it.
- **New versions wait for the ratchet, and writing has a floor (the user, 2026-12-17; board 18791).**
  `format-bucket` starts a bucket at this build's `CURRENT_STORAGE`; `[bucket] ratchet = "manual"` (the default) leaves raising a bucket to `cladefsctl ratchet`, and `"latest"` raises the home bucket at each boot.
  A build reads `OLDEST_STORAGE..=CURRENT_STORAGE` and writes `CURRENT_STORAGE` and the one before it (`formats::gates::OLDEST_WRITABLE_STORAGE`), which keeps rolling upgrades and one-step rollbacks safe while mixed old and new hosts run side by side.
  It refuses, hard and by name, to write to a bucket below that floor (`GateError::BelowWriteFloor`, naming `cladefsctl ratchet`) or past its current (`GateError::AheadOfBuild`).
  Writers ask `formats::Ratchet` which version to write only where a format differs between the two; the per-format version numbers stay private to each format's decoder.
  When adding a new `storage` version `N+1`, keep the `N` encoder working, delete the `N-1` writer path in the same change, and fail hard (`ENOTSUP`) if a caller explicitly requests an `N+1`-only feature before the bucket is ratcheted.
  Upgrading across several storage versions goes through the last build that writes each, or ratchets first.
- **A bucket holding versions this build doesn't read opens with a warning (the user, 2026-12-22).**
  One still at such a version is refused (`GateError::Unread`).
  If one past it lists any in `storage_versions`, the daemon logs a warning and starts: new cells work, and an old cell is refused by name (`formats::Refused`) when something reads it.
- **The corpus is append-only.**
  An approved new version adds its cases (`CLADEFS_FORMATS_WRITE=1` on the family's corpus test writes the missing ones) and never edits, deletes or moves an old case, nor raises `oldest`.
  `scripts/format-freeze.py` refuses corpus edits, deletions, and raised `oldest` bounds in the commit-msg hook and in CI.
  The only way past it is a `Breaks-format:` line naming the hotbed question in which the user agreed to that break.
- **Protocols between builds only grow.**
  The control, peer and machined APIs are held to the last build's by `buf breaking` (CI's `formats` job, `go/compat.sh`): a field is added, never changed or reused.
  Peers tell each other the range of versions they read and the one they write.
- **Enforce ratchets at compile time and test upgrade boundaries.**
  `Bucket::ratchet()` has no default implementation (wrappers must explicitly delegate or load the bucket's), and production encoders must take an explicit format/storage version rather than defaulting to `FORMAT.current` (default-to-current helpers stay `#[cfg(any(test, feature = "testing"))]`).
  Every format bump must test: (a) mixed-version / storage-`N` rollback readability across all writers, (b) in-flight crash recovery across an upgrade from `N` to `N+1`, and (c) `decode` rejecting illegal combinations of newly added fields.
  Any new protocol model rule/guard must ship with both a reachability witness (`check_reaches`) and a failing mutation (`check_mutation`).

Only what doc-28 explicitly leaves unfrozen (the VM process and daemon's intra-build wire, rebuildable caches, and diagnostics) stays unfrozen and exact (refused unless it is this build's).

## Trust boundaries: check untrusted input once, where it enters

The user's rule (2026-11-21, board 5702).
These are untrusted, whoever made them: a VM process's requests (the extent daemon's wire, `cladefsd::codec`); a guest's virtio chains (the VMM, `virtio_extent`); a peer's replica logs, migration files and parts; what the host's own disk holds when read back (logs, frames, descriptions, journals), and a bucket's objects before their MACs are checked; an image's layers; a snapshot's state; and, in the guest, a disk image or a shared version another tenant may have crafted.
A compromised or buggy sender must never panic, wrap, hang or exhaust what reads them, as one daemon serves every tenant on its host.

On production hosts and in architectural design, cladefs has full root / `CAP_SYS_ADMIN` / host-kernel configuration access: only guests and jailed VM processes are untrusted.

- **Decode once, at the boundary, into values that mean something.**
  The decoder refuses (`EINVAL`, or the format's error) what means nothing: a flag its kind doesn't know (one mask per kind, checked before any handler acts), an extent of the last sequence, a range whose end is past a u64 or past the largest window, a path that leaves its directory, a size or depth past what the format allows.
  Past the decoder, code may rely on that; it never re-derives or skips the check.
- **No unchecked arithmetic or indexing on raw input.**
  A function that parses untrusted bytes reads them through a checked cursor (`local_cell::untrusted::Cursor`, or `get`, `split_at_checked`, `checked_add`) and says so with `#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]`, so that a slip doesn't compile.
- **Bound the work an input can ask for** by the protocol's limits (the most a request returns, a path's length, a payload's size), never by what its length field fits in.
- **Generators reach the edges.**
  A hostile test's values include 0, 1, the limits and their neighbours, and `u64::MAX`, drawn as often as random ones: `any::<u64>()` alone almost never draws them.
  Its oracle checks the refusals, not only that something answered.

## No silent fallbacks to a costlier path: fail hard

The user's rule (2026-11-11): when the cheap way of doing something can't work, fail hard (refuse to start or open, return the error) so the setup gets fixed.
Never fall back, silently or with only a log line, to a way that costs vastly more: a copy where a rename failed, the bucket where a local file was meant to serve, a slow path on an unexpected error.
Check such a precondition up front where it can be checked (two directories on one filesystem, a cache usable), and treat an existing warn-and-carry-on path that degrades performance as a bug.
Found by TASK-350: the host cache's rename of uploaded WAL segments failed across filesystems (EXDEV), a warning hid it, and every read past the daemon's memory went to the bucket, ~30 ms each.

Nor fall back from an error to a value: an `Err(_)` arm that carries on, a `.ok()`, a `let _ =` on a call takes the failure for an answer, and some such answers stick (board 6908: a bucket's default head-slot count kept for good, a member's failed listing taken for an empty one, an unreadable acceptance record taken for none, which a crash then turned into a lost cell).
`scripts/rust-rules.py`'s `silent-fallback` rule finds each in cladefs's own crates' code: say on the line, or in the comment over the statement, why dropping the error is right, or let it fail.
"Not found" alone is usually an answer; an error reading what is there is not.

## Never rely on the OS page cache for substantial data: one memory budget

The user's rule (2026-11-15, TASK-433): cladefs holds what it caches in memory of its own, under one budget, which the extent daemon's governor bounds (`cladefs::cladefsd::memory`, `governor`): the extent cache's arenas, held parts, fetches' parts and tails, uploads, and the open cells' page cache (`local_cell::pages`).
The host's page cache is a second memory, counted as free by the governor, unbudgeted by cladefs, holding the same bytes again: two budgets of one memory end badly.
So every file holding a cell's data, or a cache's, is read and written bypassing it (`O_DIRECT` on Linux, `F_NOCACHE` on macOS; `bucket_cell::direct`, `local_cell::HostDir`).
What the host's page cache gave (write-behind, reads of what was just written, batching into large writes), get from `local_cell::pages`, which does it under the budget; a new data path that needs caching or buffering uses it, or a budgeted holder of its own the governor counts, never the host's.
Small metadata (a lock file, a description) may go through it; data, never.
A file system that can't bypass it fails the opening (`HostDir`, the part cache: `bucket_cell::direct::bypass` returns an error, and no read or write takes a `direct: bool`), never falling back; tests refuse it with the `direct::bypass` failpoint.
Every directory a cell opens holds its data files in the page cache (`local_cell::CachedDir`: `HostDir` in the process's, `MemDir` in a small one of its own with no flusher), so that no test, crash rounds and Shuttle schedules included, runs a cell around it.
Tests that read a cell's files behind its back write the page cache back first (`pages::shared().write_back_all()`, or a `MemDir`'s `files()`).

## Keep `fsync` minimal: do only what its guarantees require

The user's rule (2026-12-06, after board 16619): `fsync` (`VIRTIO_EXTENT_COMMIT_DIRTY` on `F_DISK`, and the FUSE/9P/NFS sync paths) does the minimum work needed to satisfy its ordering or durability guarantee—nothing else.
Keep the commit reply path limited to capturing dirty data and enforcing the requested barrier (`Ordered` copies and enqueues; stronger durability levels wait for their barrier); move housekeeping and non-barrier work (private-page reclaim, RSS scans, discard flushing, large-commit writeback, compaction, verification) onto background threads or tasks so it never stalls guest `fsync` replies.

## No trivial unit tests: an end-to-end or simulation test covers it, or nothing

The user's rule (2026-11-21): no test is better than a trivial one.
Behaviour an end-to-end test (a daemon, a control API, a mount) or a simulation test (tests/madsim.rs, Shuttle, Stateright) already exercises gets no unit test of its own: that is the default.
A unit test earns its place only by reaching what those can't reach, or reach only by luck: a pure function's edge cases, a parser's malformed inputs, an interleaving.
A unit test restating its code (a map's insert and remove, a getter, a constant) is never written; one found is deleted, saying so in a `Weakens-tests:` line.

## One simulator: the unified coverage-guided madsim world

The user's rule (2026-11-27, board 14493; unified 2026-12-20), FoundationDB's way: cladefs has one simulator, the unified coverage-guided MadSim world (`crates/cladefs/tests/sim/`, shared by `crates/cladefs/tests/madsim_fuzz.rs` and `crates/cladefs/tests/madsim.rs`, doc-24), which runs real `cladefsd` daemons under one seed with always-on LLVM SanCov + CmpLog + protocol `StateTrace` (`--config=madsim`; `local_cell::sim` has been retired and deleted).

- **Impossible to bypass:** Every distributed enum (`Fsync`, `FsyncLevel`, `Kind`, `CellKind`, `Commit`, `gcs_server::Layout`, `RatchetPolicy`, `DiskPlacement`, `DrainMode`, `Decision`), daemon config section (`BucketConfig`, `DaemonConfig`, `DiskDefaultsConfig`, `DiskEntryConfig`, `MemoryConfig`, `PeersConfig`), and `bucket_cell::Rules` entry is exhaustively matched in `crates/cladefs/tests/sim/coverage_guards.rs` (`#[deny(clippy::wildcard_enum_match_arm)]`); every proto RPC in `cladefsd.proto` and `peer.proto` is inventoried in `crates/cladefs/tests/sim/rpc_inventory.rs` (checked in CI by `scripts/tests/test_sim_exhaustiveness.py` and `scripts/test-weakening.py`); request builders in `sim/rpc.rs` ban `..Default::default()` (`scripts/rust-rules.py`'s `sim-no-default-request`); and `sim_corpus_reaches_all_modes_and_buggify_sites` asserts at runtime that every active mode, config family, Peer WAL phase, and live SanCov edge coverage is hit.
- A rare interleaving comes from a `BUGGIFY` site in production code (`bucket_cell::buggify`), never from a harness faking it; seeds and coverage-guided mutations cost compute, run in parallel, not a cheaper simulator.

## A daemon's state lives on Host/Daemon, not in statics (or say why)

madsim runs every simulated host in one process, on one thread (doc-24): a mutable `static`, a `thread_local!`'s among them, is shared by all of them, and a host's state kept in one leaks to the others and outlives the host's kill (board 5450's part cache; board 7451's replicator, whose tasks ran on the process's bucket runtime after their host was lost).
`scripts/rust-rules.py`'s `process-wide-static` rule finds each static in the crates the simulation runs: keep per-host state on an explicit `Host`/`Daemon` context instead (`bucket_cell::Host`, `local_cell::Host`, `cladefs::Host`, `cladefsd::Daemon`; board 10774, board 10962), or say over it why it is the process's (a count of the whole process's, a fact of the hardware, a pool of spare buffers, outside the simulation).

## Transient faults: a moment of trouble must not break anything for good

A host's trouble passes: its descriptors run out, its disk fills or stalls, its bucket's link drops, then they come back.
cladefs must work again then, with no restart, and say the right error meanwhile (`ENOSPC` stays `ENOSPC`).
Test that with fault windows (board 15000): `fault_injection` fails or stalls a test's system calls through seccomp (`syscalls::Injector`, the daemon's threads alone, the test's exempt), and `bucket_cell::fault_proxy` stands between a daemon and its S3 server (black-holed, reset, 5xx/429, stalled).
cladefsd's `tests::transient` is the oracle; a new path of the daemon's (a listener, a cell's I/O, a client of a service) gets a path in its `Rig`.

## Testing and verification infrastructure

Every tool below runs through Bazel (never raw `cargo`):

- **Unified Coverage-Guided MadSim + BUGGIFY (`bazel test --config=madsim //crates/cladefs:madsim_test //crates/cladefs:madsim_fuzz_test`):** Single deterministic multi-host simulator (`crates/cladefs/tests/sim/`) running real `cladefsd` daemons, collectors, Peer WAL, ephemeral migrations, persistent handovers, GCS regional/zonal servers, and bucket/disk/network faults under one seed with always-on LLVM SanCov 8-bit edge counters + CmpLog + protocol `StateTrace` (`//crates/fuzz_engine:sancov_rt`).
  Inject rare interleavings in production code with `bucket_cell::buggify!` / `buggify::hold(...)` (enabled via `buggify::enable(seed)`), and record protocol violations with `buggify::violated(...)`.
- **Stateright (`bazel test //crates/spec_models:all_specs` or `//crates/spec_models:<name>_spec_test`):** Model-checked protocol specs in `crates/spec_models/` (with `SYMMETRY`/`VIEW` reduction via `Representative` and exact `WF`/`SF` liveness checking in `liveness.rs`).
  Every rule/guard must ship with a failing mutation (`check_mutation`) and reachability witness (`check_reaches`).
- **Shuttle (`bazel test //:shuttle_loom_unit_tests`, `bazel test --config=sim //crates/local_cell:shuttle_test`):** Deterministic thread-interleaving explorer for concurrent lock, lifecycle, and drain state machines without requiring special kernel devices.
- **Loom (`//crates/...:*_loom_test`, `scripts/loom-mutants.sh --check`):** Exhaustive atomic memory ordering verification for lock-free / atomic hot paths.
- **Hand mutants (`crates/*/mutants.sh --check`):** Intentional bug patches pinned to specific killer tests so regressions stay caught (`scripts/test.sh` validates patch syntax).
- **Fault injection & crash testing (`host_fs::Fs`, `fault_injection`, `bucket_cell::fault_proxy`):** Seccomp syscall faults/stalls (`cladefsd`'s `tests::transient`), S3 proxy outages/5xx/resets, and `host_fs::crash` power-loss recovery.
- **Proptest & hostile bounds:** Edge-heavy (`0`, `1`, `MAX`, `MAX+1`, corrupt) fuzzing of every trust boundary, plus `cladefs_core::heap::Bounded` memory-budget checks.
- **Falsim (`--config=rewind-x86_64`, `rewind-sancov-x86_64`):** Full-VM deterministic record/replay exploration; place `buggify::maybe_yield`, `buggify::probe`, and `buggify_fault!` at async/branch seams (zero-cost no-ops in normal builds).
  `tools/rewind/run_kvm_explore.sh` runs it on a KVM host (hotbed schedule `rewind-explore-nightly`); its guests run `//:rewind_bins`, so a change that breaks a harness binary breaks CI's build.
  Its suite `vm_crash` runs the guest side too: our Firecracker and guest kernel on nested KVM, killed in the midst of ext4 writes on a disk cell; one vCPU a VM, as an inner guest that spins stops Falsim's clock.
- **Guest / VMM end-to-end:** Firecracker KVM tests on Linux (`test (firecracker)`), HVF/libmachine guest tests on macOS, and extension tests (`//crates/sqlite_cladefs_ext:...`).
- **CI and nightly hunters (`ci.yml`, `release.yml`, `nightly.yml`, `hunt.yml`):** `ci.yml` and `release.yml` run on GitHub Actions only — do not register them on hotbed or duplicate GitHub CI checks on hotbed.
  Hotbed runs only the Hotbed-scaled nightly hunters with disjoint seeds (`hunt.yml`, plus `nightly.yml`'s `plan`/`madsim-build`/`madsim-soak` with the 9 non-scaled GitHub-run jobs excluded), sized by `scripts/hunt-scale.py` (madsim seeds, fuzz seconds and corpus, soak, hostile cases, F_DISK seeds, proptests).
  A new hunter takes its size from the plan, not a constant; hotbed's schedule runs the copy registered, so re-register `nightly`/`hunt` after a change to them lands (hotbed board 17505).

## New subsystems ship with the verification stack

Any new daemon subsystem, storage path, or kernel interface ships with its verification layers in the same change—never deferred to follow-up tasks (reviews 500–501):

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
  Tie kernel-borrowed buffers (e.g. `io_uring` payloads) to completion in types—prefer `PollAdd` over raw pointer reads—and exercise `unsafe` kernel paths under ASan with signal-interrupt stress.

## Never write a test around a bug

The user's rule (2026-11-12): when a test only passes by steering clear of what the code under test gets wrong (inputs picked so the bug can't show, a bound loosened to match it, a check left out), that is a bug found.
File it as a task first, and name the task in a comment at the workaround.
A test bent around a bug with no task merges never.
The workaround goes when the bug is fixed.
Found by TASK-293: the collector never compacted compressed segments, as it measured live bytes against their compressed size.
TASK-175's compaction test had fed it incompressible bytes "so that the objects' sizes are their extents'" a week before, with no task filed.

A commit that weakens a check (an assertion gone, a test ignored or removed, a bound loosened, a count of cases or seeds lowered, an invariant or mutant dropped) says why in a `Weakens-tests:` line of its message: the bug's task, or why it is no weaker.
CI's `test-weakening` job fails a push without one (`scripts/test-weakening.py`; `git config core.hooksPath scripts/hooks` checks at commit).
A pull request's squash lands with its description for message, not its commits': the line goes in the description too, which CI's `Squash message` workflow checks (so does a `Breaks-format:` line).

## Agents check agents: split roles and hotbed reviews

Models make tests and code agree by weakening the tests, and approve their own work (doc-17).
So:

- **Split roles** when one agent writes the failing test and another the fix (a bug's reproducer, best-of-N): each session writes its role, `implement` or `test`, to `.agent-role` at its worktree's root before anything else, and `scripts/agent-role-guard.py` (a hook in `.claude/settings.json`) holds it to its side: an implementer can't touch tests, specs, mutants or known failures, nor take an assertion out of code; a test writer can't touch code.
- **Use standard hotbed reviews.**
  Follow the `hotbed-reviews` skill.
  Before running a reviewer, pin the exact change with `hotbed review request`.
  Use the configured reviewer and follow `prs-with-hotbed-review` if it cannot complete the review.
  - Record `hotbed review start <id>`, `findings`, then `finish` or `fail` for each pass.
    The caller records these for network-isolated read-only reviewers.
    Accept or dismiss every finding as you act on it and share `hotbed review link <id>` with the user.
  - Keep fixes in separate commits between rounds.
    Review only the new commits, with at most four rounds in total.
  - Load-bearing changes (`virtio_extent` and the `fs/dax.c` patches, the Peer WAL and `BlockDevice` journal, the extent store's and bucket's commit paths, frozen formats/ratchets, unsafe code, atomics) must pass review before landing.
    A finding counts once its reproducer is written and red.

## Every bug exposes a blind spot: close it, then look around it

A bug or crash, however it was found and whoever caused it, shows code the tests don't exercise or don't check.
The fix is half the work.
For each one:

1. **Name the blind spot:** why the tests stayed green.
   The path never ran; it ran and nothing checked the result; a fake differs from the real thing; an assertion is off in that build; the failure needs two things no test combines.
2. **Add the test for the class, not the instance:** extend a generator, an oracle, a fake or an invariant, so that it finds this bug and its kin.
   Put the bug back and see the test go red.
   A seed pinned as a regression test is on top of this, not instead of it.
3. **Look around it:** find the same blind spot elsewhere.
   Search for code sharing the pattern, and use coverage (`scripts/sim-coverage.sh` and `scripts/coverage-branches.py` for protocol code, or `CLADEFS_GUEST_KERNEL_BUILD=coverage` for the guest kernel) to list what near the bug no test runs.
   Each place found gets a test or a task.
4. **Record it** in the fix's task notes: how it was found, the blind spot, the test added, and what step 3 turned up.
   Testing too large for the fix goes in a task under TASK-149, ranked by how likely it is to find bugs.

It is done when those notes exist and the test went red with the bug back.

## Every bug questions the structure: could this class be made impossible?

Before fixing a bug, think hard about the structure of the code around it, at every level up to the architecture.
Could the code have been shaped so that this whole class of bug can't happen: a type that can't hold the bad state, one owner of what two places keep in step, an interface with no wrong order to call it in?
Is anything about how it's structured suboptimal, even at a very high level?
Look across past bugs too: the board's `type=bug` tasks of the area, `dead-ends/` and `git log` show whether this one is a repeat.

- **A small structural problem:** refactor first, in a commit of its own, then fix the bug on top.
- **A fundamental or architectural reason, above all one a pattern of bugs points to:** bring it to the user's attention, with the bugs it explains and what you'd change.
  Don't restructure on your own, and don't let the fix hide it: fix the bug as it stands if that can't wait.

Say what you concluded in the fix's task notes, even if the structure is fine.

## Dead ends: check them before you try, add to them when you stop

`dead-ends/` holds every approach that was tried and given up on, a file each, kept for good, so that nothing is tried again blind.

- Before designing or trying an approach, read `dead-ends/` for it (`rg` the directory for the subsystem and the idea).
  If it is there, say so, and go on only with what is different this time.
- When you give up on an approach, or a measurement shows it isn't worth landing, add its file in the same change that records the decision, whether or not any code of it survives.
- A wrong theory that cost real time counts, as does an experiment that worked but can't land.
- Keep the files true: if a dead end's "Reopen if" comes about and it then works, update its file to say so rather than delete it.
  Don't delete files.

Each file is `dead-ends/<short-kebab-name>.md`, short, with these parts:

```markdown
# <the approach, in a line>

**Tried:** date, tasks, branches or commits it lives on.
**Idea:** why it looked right.
**Result:** what happened, with the numbers and the runs that show it.
**Why it's dead:** the reason, not the symptom.
**Reopen if:** what would have to change.
```

## Structured profiling store (`profiles/`): record, evolve, and migrate every old run

The user's rule (2026-12-08): profiling and benchmark results live in the repository under `profiles/runs/<id>.json` in a strict, machine-comparable structured format (`profiles/schema.json`, documented in `profiles/SCHEMA.md` and managed by `scripts/profiles.py`), rather than only as prose or ad-hoc markdown tables.

- **Record baselines and after-optimization runs in `profiles/runs/`.**
  Whenever you benchmark, profile CPU/allocations/phase latency, or measure an A/B performance change, save both the baseline and candidate runs as structured JSON records with `source.baseline_id` linking them, and compare them via `scripts/profiles.py compare <baseline> <candidate>`.
- **Evolve the schema as profiling needs grow.**
  Unlike `formats/` (which is frozen), the profiling schema is intentionally **living**: when a new kind of profiling or measurement (e.g., flamegraph trees, hardware PMU counters, lock contention, multi-node cluster timelines, memory timelines, bpftrace histograms) does not fit cleanly into the current schema, **evolve the schema** rather than dumping structured data into `notes` or loosening validation.
  Bump `CURRENT_SCHEMA_VERSION` in `scripts/profiles.py`, update `profiles/schema.json` and `profiles/SCHEMA.md` (with a changelog entry), and update `scripts/profiles.py` validation and comparison logic.
- **Always rewrite ALL old records when evolving the schema.**
  In the same commit that bumps `CURRENT_SCHEMA_VERSION`, migrate **every** existing file in `profiles/runs/*.json` to the new schema version losslessly so there is only ever one schema version in the repository and all historical runs remain directly comparable.
  Never leave old-version records behind or add multi-version compatibility branches to `scripts/profiles.py validate`.
- **Validate before committing:** `python3 scripts/profiles.py validate` and `bazel test //scripts/tests:test_profiles` enforce schema conformance and cross-run links in CI.

## unkernel guests: pure Wasm64, fused with the kernel, never kwemu

The user's rule (2026-12-17, board 18844): no guest program of cladefs's runs under unkernel's aarch64 emulator, `kwemu`, neither its interpreter nor its JIT.
Every unkernel helper (`cladefs-unkernel-dax`, `unkernel-fs-hardened`) runs a **fused guest** (`docs/glossary.md`), built the way semistrict/rekernel builds its unikernels:

1. the program is compiled to `wasm64-unknown-linux-musl` against `gpl/unkernel`'s wasm64 musl (`unikernel/`); Rust's std for that target is built from the toolchain's own rust-src (`//tools/rust_wasm64`, `tools/bazel/rust_wasm64.bzl`);
2. it is linked into the Linux `arch/wasm` kernel in its unikernel mode (`CONFIG_KW_UNIKERNEL`, SMP), so a system call is a direct call to `kw_sys_<name>` (with lazy `libuk_dynsys.a` fallback only for runtime-variable `syscall(nr, ...)`);
3. `wasm2c` compiles the fused module ahead of time, with ThinLTO and PGO, and cladefs's host (`gpl/host`) runs it, each CPU a thread with an instance of its own over the one memory.

The one guest program is `cladefs-guest` (`crates/cladefs_guest`): `lisafsd`, `9pd` and `nfsd` are its subcommands, each a crate's `daemon::run`, so that one kernel serves all three (`//gpl:cladefs-guest-wasm`).
Nothing builds kwemu; `scripts/tests/test_no_kwemu.py` refuses its return to a build rule, a configuration, CI or a script.

An emulator costs every operation a tenant makes an Arm interpreter's work, and a JIT would generate code at run time inside the process meant to hold a compromised guest.

- **No aarch64 guest.**
  Don't build a guest program with `--config=musl-aarch64`, give a helper an initramfs, or enable kwemu in a kernel config.
  A guest that needs a program gets it compiled for wasm64 and fused in, as a subcommand of `cladefs-guest` or a program of its own.
- **No tool binaries in a guest.**
  Guests serve ext4 (the user, 2026-12-26: everything is ext4), as a VM's disks are.
  XFS disks made before still open, in VMs and exports, with a warning in the daemon's log, but nothing tests them and no patch is kept for them (the user, 2026-12-28).
  An ext4 is made by stamping a template on the host (`crates/cladefs_fskit/src/ext4_seed.bin`, which `scripts/ext4-seed.py` makes) and growing it in the guest (`EXT4_IOC_RESIZE_FS`), as rekernel does with XFS, never by `mke2fs`.
- **A bump is checked under the sanitizers.**
  Each `--config=unkernel-*` compiles the fused module differently, so a change to `gpl/`, its submodules or their toolchain runs `//gpl:fused_diff_test` and `//gpl:fused_ext4_fuzz_test` under `unkernel-tsan` and `unkernel-asan` (CI's `unkernel-sanitizers`), never `unkernel-fast` alone.
- **A guest's threads run on every CPU.**
  unkernel's unikernel pins a program's threads to their creator's CPU only when `__uk_cow_start` is defined (for rekernel's process-per-CPU COW fork); cladefs's host runs a thread per CPU over shared memory and leaves `__uk_cow_start` undefined, so `gpl/unkernel` spreads new threads over all online CPUs with a per-CPU `kw_uk_tls` global.

## libmachine: the library VMM for the Mac beside Firecracker

`crates/libmachine` (with `libmachine_agent`, `libmachine_firecracker` and `machined`) is a VMM linked into its caller's process on Hypervisor.framework, imported from semistrict/libmachine on 2026-11-26 (board 13054) and cut down on 2026-11-27 (the user, board 14519) to what the Mac path needs: cladefs's guests on an Apple Silicon Mac (`crates/libmachine_firecracker`, a Firecracker-compatible VMM on libmachine, which cladefs's guest tests run as `CLADEFS_FIRECRACKER`; DAX included), and a Mac build worker's VMM (`crates/machined`, whose calls its client makes are CreateMachine, StartMachine, GetMachine, ListMachines, DeleteMachine and StreamConsole).
The KVM and x86-64 backend, suspension, the `Sandbox` layer and the Python bindings are gone: Firecracker is the production VMM on Linux, and what the two share lives once, in crates of this workspace (`virtio_extent`, the guest kernel).
Its architecture (doc-30) and the decisions it made before (doc-31) are retired documents, which `docs/design/README.md` says how to read.
Its tasks are `tag.libmachine=yes` on the board; those from its Backlog carry `libmachine=TASK-N`, never cited as `TASK-N` (cladefs's own numbers): cite them by board ID.

- **Formats are not frozen** (the user, 2026-11-26): libmachine's snapshot files and its agent's wire protocol stay outside `formats/`.
  Each changes outright when the design is better, with its version bumped; the new code refuses every other version by name, with no migration, conversion or dual reader.
  machined's API is held to its client's by `go/compat.sh`.
- **Guest code in tests is assembly, never raw bytes:** Rust tests and examples use dynasm.
- **Guests.**
  Its tests boot cladefs's arm64 kernel and a small initramfs with libmachine's agent (`crates/libmachine/scripts/arm64-guest.sh` builds both on Linux and fetches them into `target/arm64-guest`); a test that needs the guest skips itself with a note, and `scripts/test.sh`'s `hvf` part fails on any such note.
- **Tests run on a Mac:** Bazel signs each executable that uses the hypervisor with its entitlement (`hvf_entitlement = True`, `tools/bazel/rust.bzl`).
  A process has one HVF VM, so the tests take turns.
- **Tenancy.**
  One libmachine process may run VMs for several tenants (doc-30, "Security and tenancy"), unlike Firecracker's one jailed VM per process: an accepted risk, its callers' choice.
