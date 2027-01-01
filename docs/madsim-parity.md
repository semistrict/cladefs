# What Falsim must prove before replacing a MadSim check

MadSim still runs every gate.
Use `scripts/madsim-seeds.py parity > target/madsim-parity.json` after creating `target/` to inventory the current checkout.
It builds the five seed-runner targets and the separate fuzz target with Bazel, lists their libtest cases including ignored cases, resolves historical selectors across binaries and reads the guards used in CI.
The [Rust exporter](../crates/cladefs_model/examples/corpus_inventory.rs) generates `guards.corpus` from the same schedules MadSim replays.
A successful inventory says nothing about whether an execution reached a bug.

At `0a77494a5` there were 112 distinct regression seeds and 121 pairs of seed and target.
The five runner binaries listed 277 cases and the fuzz binary listed six more, including four ignored cases across the six binaries.
The guards covered 48 operations, 65 required milestones among 120 emitted names, 24 Peer WAL core actions, nine enum matches, six config sections, 35 rule switches and 67 RPCs.
Of those RPCs, 43 control and six peer calls were mapped to operations, with reasons recorded for the other 18.
Use the generated lists for later revisions.

## Evidence for a replacement

Keep one record per historical bug and target, even when several records share a reproducer.
Start with the bug description and tests in `regressions` and the relevant checks in `guards`.
A seed names a historical MadSim run whose paths may already have changed.
The same number in Falsim has no evidentiary value.

1. Identify the violated promise and the original fix or a narrow mutation that reintroduces the defect.
   Separate harness bugs from daemon bugs and test the faulty oracle or harness for the former.
2. Show the state that made the defect possible, including the ordered operations that actually succeeded, ambiguous replies, fault sites, host identities and which disks survived.
   Keep an individual witness for each condition that must occur together.
3. Save the Falsim test, configuration, exact typed input, VM images and build revisions, faults, probe occurrences and scheduling decisions with the replay artifact.
   Reproduce the specific oracle failure with the defect present, then pass the same workload and fault conditions on the intact build.
   Require a fresh replay and keep the witness and failure identity through minimization.
   An unrelated panic, timeout, a skipped operation or a failed setup proves nothing.
4. Compare discovery at equal CPU budgets across fresh runs, separately from replay.
   Report trials reaching the state, trials detecting the defect, time to first detection, CPU and wall time, memory and replay success for both engines.
   Keep any gap open when a result is missing or discovery regresses.
   Retain a lower-level test if its contract belongs to a simulator implementation that the VM cannot exercise.

## What the executors share

[cladefs_model](../crates/cladefs_model/src/lib.rs) supplies the operations, cluster configuration, seeded profiles, corpus, expected cell state and protocol observations.
Generate a `Schedule` with `SeedProfile::generate` or decode one of `corpus::all_seeds()` and `corpus::rare_seeds()` with `tape::decode_schedule`.
Group inputs by setup before a Falsim checkpoint and supply the resulting `Vec<Op>` values as typed alternatives.
With [Falsim #91](https://github.com/semistrict/falsim/pull/91), the call to `sim::operations` takes the checkpoint, so finish deterministic setup first.
Keep `report.json` for the original schedule in `first_failure.lineage` and the full input in `first_failure.lineage[0].operations`, alongside `repro.json` for the minimized run.
Give each invariant a distinct `sdk::always!` identifier such as `lost-durable-extent`.
Shrinking matches the node and assertion identifier, so verify that the required conditions still hold even if the failing step changes.
Keep the original schedule for replay because the bounded fuzz tape can truncate seeds, operations and arguments.
The executor must implement the chosen operations and always run recovery checks, even after shrinking to an empty sequence.

Use a separate `ClusterModel` per run and supply the executor's backup identifier type.
Advance it from observed acknowledgements and failures, including uncertain outcomes, rather than copying the daemon's recovered state into the expected result.
Compare bytes, required absences, versions, fencing and losses against the model after healing.
Keep the distinction between an unanswered operation and a refusal.
Feed actual outcomes and before/after states into `CoverageReport::record_step`.
The MadSim executor still owns RPCs, fault injection, time, production probe collection, recovery and comparison with actual reads.
The [ordinary Rust test](../crates/cladefs_model/tests/replay.rs) exercises serialization and the old-log ambiguity without starting either simulator.

## Workloads that need witnesses

The `tests` inventory gives exact names and phases.
`simulated` runs per seed, `once` covers cold bases and corpus checks, and `searches` is the runner's name-based selection of every `_needs_` test.
Only the cases in `mutations` deliberately break a production protocol rule.
The seed runner checks that both tests are present and active even on shards that skip the searches.
The ignored named search supports investigation of other rules.
Preserve targeted regression replay, full-suite sweeps, fresh deterministic reruns, known-failure matching and per-test isolation.

| MadSim family | Required Falsim witness or remaining gap |
|---|---|
| `node_local` | Kill and restart paused and supervised nodes, isolate environments and boot identities, and keep the in-process isolation checks while that runtime exists. |
| `host_fs` | Cut a disk operation inside a syscall or asynchronous sequence, retry partial directory creation, preserve synced bytes, and demonstrate alignment, locks, latency, stalls and deterministic faults. |
| `bucket_cell` | Race conditional head changes, recover a cold shard, account for direct writes and reject unreadable layouts under budget pressure. |
| `local_cell` | Observe partial framing, delayed or refused durability, partial removal, truncation retry, publication and runtime blocking. |
| `cladefs` seeded profiles and top-level scenarios | Run the shared operations under bucket, disk and network faults, including GCS spacing, stale writers, pressure, forks, cleanup and crash cuts during creation and removal. |
| `cold_base`, `read_only`, `sqlite`, `close_flush`, `reopen` | Compare acknowledged data and versions through cold reads, flush, crash and reopen, including the independent reopen comparison. |
| `handover`, `post_copy`, `rolling`, `host_lease`, `unopened`, `gates` | Observe fencing, late or lost answers, migration, drain and upgrade boundaries, and recover on another host after permanent disk loss. |
| `wal`, `wal_trace` | Reconstruct normalized Peer WAL actions and post-states, including double loss, handoff, orphan drain and recovery, and run the independent trace validator. |
| `madsim_fuzz` | Exercise the swarm, Peer WAL, hand-over and GC corpora with live guidance, preserve late-version checks and prove repeated runs release memory. |

## Coverage gates

- Keep the [RPC inventory](../crates/cladefs/tests/sim/rpc_inventory.rs), [production matches](../crates/cladefs/tests/sim/coverage_guards.rs), [mode choices](../crates/cladefs_model/src/coverage_guards.rs), explicit request fields and [CI checks](../scripts/tests/test_sim_exhaustiveness.py).
  A mapped RPC still needs a successful execution witness.
  Retain every documented exclusion with its reason.
  A matched rule or config field alone proves no runtime coverage.
- Keep the [corpus test](../crates/cladefs/tests/madsim.rs) and its [per-schedule checks](../crates/cladefs/tests/sim/mod.rs).
  Require every active mode, kind, backend and completed operation except the already excluded tenant socket, every required milestone and live SanCov coverage above 2,000 edges when active.
  Each schedule that asks to create a cell must succeed at least once.
  Each `Aimed` input must meet its own aims and each `Sought` family must meet all its aims in one of 2,000 attempts.
  Each of the 15 `aimed` records contains the exact decoded input.
  Each of the 12 `sought` records gives the family index in `corpus::sought()` at that revision and its first input.
  Use the generator with seeds 1 through `sought_among` to find a witness for the whole `reaches` list in a single run.
  Keep separate records when the same goal applies to different bucket backends.
  Report skipped, refused and failed operations separately.
- Retain the 40-seed reachability floors for each ephemeral profile, five staged-copy witnesses within 400 seeds and at least 18 observed Peer WAL core actions.
  Compare protocol transitions and BUGGIFY sites asked and fired as well as edges and comparison feedback.
  Keep the workload decoder and oracle outside SanCov so their branches cannot admit a fuzz input or satisfy the edge floor.
  Raw edge IDs change between builds.
  Neither a count of operations requested nor pooled milestones can replace these checks.

## A paired protocol defect

Run the standing negative search and inspect the step outcomes.

```sh
bazel test --config=madsim //crates/cladefs:madsim_test \
  --test_env=CLADEFS_SIM_STEPS=1 --test_output=all \
  --test_arg=--exact --test_arg=logs_need_to_follow_needs_wal_follows --test_arg=--nocapture
```

On main at `0a77494a5`, the first `WalFollows` schedule (seed 1) reproduced the defect.
Host A uploaded two extents on an Ordered disk cell, then acknowledged a local free and write with the bucket blackholed.
A crashed with its disk retained.
After the bucket healed, B took the cell, verified its contents and uploaded its own change.
A restarted, took the cell back and uploaded again.
With [the rebase rule](../crates/bucket_cell/src/wal.rs) disabled, the next read reported `LOST DURABLE EXTENT` with `Errno(ENOENT)`.
The identical schedule passed with all rules enabled.
The [search](../crates/cladefs/tests/sim/rules.rs) tracks the locally freed extent and requires the failure on A's first read after taking the cell back.
The intact replay must verify that same extent without faults at that step.
An unrelated panic or a later recovery read cannot satisfy the check.
The complementary control in the shared model keeps the old log possible after a sync that uploaded no change (board 20040).

The VM equivalent now lives in [tools/falsim/model_exploration.rs](../tools/falsim/model_exploration.rs) (`//tools/falsim:model_exploration`), driving `cladefs_model` directly through Falsim `v0.10.0` `Explore::operations()` / `sim::operations(...)` and named probe ordering against real `cladefsd` hosts and `cladefs-falsim-s3`.
Under `--config=falsim*` on Linux only (never compiled into production builds), `CLADEFS_FALSIM_DISABLE_RULE=wal_follows` disables only the rebase guard inside the guest daemon while keeping the driver's `ClusterModel` oracle intact.
Under the same `--config=falsim*` Linux-only gate, `CLADEFS_FALSIM_DISABLE_RULE=wal_preserve_on_take` disables only the backup-peer preservation rule during `head::take`, while `CLADEFS_PEER_WAL_TRACE_ADDR` streams real `bucket_cell::spec_trace::PeerWalEvent` post-states over TCP to [tools/falsim/model_wal_trace.rs](../tools/falsim/model_wal_trace.rs).
The trace collector orders events by per-process FIFO sequence (`proc_id`, `seq`) plus indexed physical cross-VM send-to-receive causality without reordering protocol safety edges (`PeerAppend` vs `AckViaPeer`, `FenceAndRead` vs `FinishRecovery`, or `DropReplica`), fails hard on prefix/internal sequence gaps, sender drops, parse/framing errors, collector overflow, or cycles, waits for explicit per-operation terminal events (`Take`, `FinishRecovery`, `FinishDetach`, `FinishFailover`), and normalizes events with the same mapping as `crates/cladefs/tests/madsim/wal_trace.rs`.
`wal_preserve_on_take_intact`, `wal_preserve_on_take_mutant_needs_rule`, and `peer_wal_trace_coverage` validate every trace against `spec_models::peer_wal_trace::validate_peer_wal_trace`; `model_profiles_and_corpus` uses the collector only to track live backup attachments under nemesis rather than validating full Peer WAL traces.
For `wal_preserve_on_take`, the VM emits the actual head after takeover so the intact trace model rejects the missing `head_peer` (`PostStateMismatch` on `Action::Take`) at the exact same trace index where the mutated trace model confirms `InvariantViolated("AckedNeverLost")`.
A named ordering alone proves neither defect.

### Measured real-VM parity on Hotbed L0 (`v0.10.0`, no overrides)

All runs below executed on `vultr-ord-b92f` (`amd64`, `SANCOV=1`, `EXPLORE_JOBS=2`, `EXPLORE_SEED=1`, `EXPLORE_MINIMIZE=1`) with the managed Hotbed Falsim `v0.10.0` (`852fd1954a03`) runtime and `cladefs-snap://fsnap-d3729ba9384d00e7`.

| Test case | Hotbed run ID | Result | Branches | Features | Probe orders / forks | Notes |
|---|---|---|---:|---:|---:|---|
| `wal_follows_intact` | `fsim-d552315c8e0f3f29` | Passed | 8 / 8 | 19,073 | 68 / 2 | Intact `cladefsd` rejects the diverged local WAL with `ESTALE` on `OpenCell`, drops the stale local copy, recovers from the bucket, and verifies the designated post-take-back witness read (`wal-follows-lost-durable-extent`: 2/2 true, `wal-follows-witness-verified`: 2 hits). |
| `wal_follows_mutant_needs_rule` | `fsim-bce332b788482806` | Failed (expected) | 3 (2 failed) | 18,002 | 55 / — | With `CLADEFS_FALSIM_DISABLE_RULE=wal_follows`, `seed=4` fails specifically on `always "wal-follows-lost-durable-extent"` (`WAL_FOLLOWS WITNESS LOST DURABLE EXTENT ... sequence: 1099511627776: Errno(ENOENT)`) during the explicit post-take-back `Op::GuestReadVerify` on host A, and `seed=3` shrinks from 16 to 13 ops while preserving `CrashHost(lose_disk: false)` through the final `GuestReadVerify` (`LOST DURABLE EXTENT ... sequence: 4398046511104: Errno(ENOENT)`). |
| `wal_follows` paired shrunk 13-op replay | `fsim-53503c0b2ee94e15` / `fsim-0f4692f2bdce1d47` | Mutant reproduced / Intact passed | 1 / 1 | — | — | Replaying the identical minimized 13-op `repro.json` (`seed=3, schedule=2`) reproduces `LOST DURABLE EXTENT ... sequence: 4398046511104: Errno(ENOENT)` in 2,285 ms with `wal_follows` disabled (`fsim-53503c0b2ee94e15`) and passes cleanly on the intact daemon (`fsim-0f4692f2bdce1d47`). |
| `wal_follows` paired 16-op witness replay | `fsim-bd2554d7118383a8` / `fsim-8bc13d87c31b5c7c` | Mutant reproduced / Intact passed | 1 / 1 | — | — | Replaying the identical 16-op `seed=4, schedule=3` tape reproduces `always "wal-follows-lost-durable-extent"` (`WAL_FOLLOWS WITNESS LOST DURABLE EXTENT ... sequence: 1099511627776: Errno(ENOENT)`) in 2,291 ms with `wal_follows` disabled (`fsim-bd2554d7118383a8`) and passes cleanly on the intact daemon (`fsim-8bc13d87c31b5c7c`). |
| `wal_preserve_on_take_intact` | `fsim-744bf65898bf36e5` | Passed | 8 / 8 | 21,061 | 46 / 2 | 3-host Peer WAL cluster with intact `cladefsd` passes full `spec_models::peer_wal_trace` validation (`wal-preserve-on-take` true 8/8) and witnesses remote backup recovery (`wal-preserve-on-take-recovered` true 8/8). |
| `wal_preserve_on_take_mutant_needs_rule` | `fsim-81b7499cf5011756` | Failed (expected) | 2 (2 failed) | 9,291 | 6 / — | With `CLADEFS_FALSIM_DISABLE_RULE=wal_preserve_on_take`, `always "wal-preserve-on-take"` fails after intact trace validation rejects `Take head_peer: model=Some(...) impl=None` (`PostStateMismatch`) and the mutated model catches `InvariantViolated("AckedNeverLost")` at the same `Take` event (recorded run `ceaaf7bbc91daf8d`); `repro.json` shrinks the 9-op seed to 5 minimal ops. |
| `wal_preserve_on_take` paired shrunk 5-op replay | `fsim-ce6c1e652e16f11a` / `fsim-4b2fad404f46e48b` | Mutant reproduced / Intact passed | 1 / 1 | — | — | Fresh `hotbed falsim replay-repro` of the identical minimized 5-op `repro.json` reproduces the exact `wal-preserve-on-take` failure in 874 ms wall time and 461 ms virtual time with `wal_preserve_on_take` disabled (`fsim-ce6c1e652e16f11a`, `reproduced: true`) and passes cleanly on the intact daemon (`fsim-4b2fad404f46e48b`, `passed: true`, 2,895 ms wall / 704 ms virtual). |
| `peer_wal_trace_coverage` | `fsim-8b5acc95edbfd250` | Passed | 4 / 4 | 29,283 | 40 / 1 | Validates all six Peer WAL lifecycle scenarios (steady attach/detach, zero-pause drain handoff under S3 BlackHole, writer crash recovery, backup crash failover, orphan self-drain, and double-loss `declare-wal-lost`) with 23 / 24 `PEER_WAL_CORE_ACTIONS` observed (95.8%, above the 18 / 24 floor; only `SweepReplica` unobserved). |
| `fencing_probe_ordering` | `fsim-1cf14e23340c7147` | Passed | 16 / 16 | 16,423 | 215 / 6 | Concurrent upload conditional head publish vs forced takeover ownership CAS reached `bucket_head_count_check`, `bucket_head_swap_cas`, `bucket_head_take_cas`, `bucket_head_fenced`, `upload_fail_fenced`, and `wal_recover` with 6 synchronous probe-ordering forks (`HDR_POINT_PROBES`), strict protocol fencing (`rival-upload-fenced`: 11/11 true on `EROFS`/`ESTALE`, `stale-writer-fenced`: 16/16 true, `stale-token-accepted`: 1/1 true), and zero invariant violations. |
| `model_corpus_ops` | `fsim-3f54d6e4ba8347e0` | Passed | 12 / 12 | 22,819 | 236 / 4 | Structured exploration seeded from decoded `cladefs_model::corpus` tapes and `SeedProfile::{Plain, Zombies}` under nemesis and disk faults passed with full final open + extent recovery verification. |
| `model_profiles_and_corpus` | `fsim-cb1f05121aff63e8` | Passed | 16 / 16 | 39,222 | 345 / 1 | Expanded `cladefs_model` executor seeded from `SeedProfile::{PeerWal, Bases, Ephemeral, Swarm}`, `corpus::all_seeds()`, `corpus::rare_seeds()`, `corpus::aimed_seeds()`, and `corpus::sought()` under nemesis and disk faults recorded 18 / 48 completed `Op` variants, 14 milestones (11 / 65 `REQUIRED_MILESTONES`), and 250 total steps (194 effective — 168 succeeded, 11 refused, 15 failed — plus 56 skipped) via `CoverageReport::record_step`. |

Against the `scripts/madsim-seeds.py parity` baseline inventory (48 operations, 65 required milestones, 24 Peer WAL core actions), real-VM `model_exploration` now closes both paired protocol defects (`wal_follows` and `wal_preserve_on_take`) with paired mutant-and-intact shrunk deterministic `replay-repro` artifacts and reaches 23 / 24 Peer WAL core actions (exceeding the 18 / 24 floor).
Remaining gaps before MadSim retirement are sweeping the remaining 30 `Op` variants (including VM-side `DiskFault`, `CheckReopenEquivalence`, disk placement actions, and concurrent handover or GC interleavings) and 54 `REQUIRED_MILESTONES` across broader seed budgets (including the 15 `Aimed` and 12 `Sought` corpus families, 40-seed ephemeral reachability floors, and staged-copy witnesses), exercising `SweepReplica` in Peer WAL trace coverage, enabling full Peer WAL trace validation (with cross-VM `DropReplica` correlation) under general nemesis profiles, and measuring equal-CPU-budget discovery rates against MadSim.

## Cost sample

Measured on shared Linux x86-64 at `0a77494a5`, with seeds 1 through 10 per profile in the existing [benchmark](../crates/cladefs/tests/madsim/bench.rs).
The times are means per seed, excluding the build.
Peak heap is the maximum live delta in the sample.
These short measurements describe this machine and do not set a performance threshold.

| Profile | Wall ms | CPU ms | Peak MiB |
|---|---:|---:|---:|
| Plain | 97.5 | 96.6 | 49.84 |
| PeerWal | 59.2 | 59.0 | 8.67 |
| Bases | 135.0 | 134.3 | 64.36 |
| Ephemeral | 81.4 | 81.4 | 8.93 |
| Swarm | 163.9 | 163.4 | 76.07 |

```sh
bazel test --config=madsim //crates/cladefs:madsim_test \
  --test_env=CLADEFS_MADSIM_BENCH_SEEDS=10 --test_env=RUST_LOG=off \
  --test_arg=--ignored --test_arg=bench::madsim_perf_baseline --test_arg=--nocapture
grep '^|' bazel-testlogs/crates/cladefs/madsim_test/test.log
```
