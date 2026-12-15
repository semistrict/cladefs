# The perf nightly

Each night the bench host measures main's DAX paths, compares the night with the one before, and
files a task when a metric got worse past its noise (board 17470). The driver is
[`scripts/perf_nightly.py`](../scripts/perf_nightly.py), its configuration
[`nightly.json`](nightly.json), and its schedule hotbed's `perf-nightly`.

## What it measures

| Suite / case | What | Metrics gated |
|---|---|---|
| `dax-disk-sparse` / `16g`, `64g`, `256g` × `write`, `read` | `dax-disk-profile-*`: 64 sparse direct-I/O pages across a 16, 64 or 256 GiB window, written then synced by one VM and read back by another (the suite the 2026-12-13 ubu1 records measure) | `elapsed_ns`, `flush_ns`, `boot_kernel_ns`, `free_drop_kib`, `made_before`, `made_after`, `make_ns` |
| `guest-bench` / `pgbench-xfs-dax-disk` | PostgreSQL's pgbench (scale 50, five 60 s runs) on XFS with DAX on an `F_DISK` cell | `pgbench.tps` |

Each metric is the median of its samples, kept beside it (`samples`, schema v2): five repeats of
each profile case, pgbench's five runs.

## How it runs

`hotbed schedule perf-nightly` runs `scripts/perf_nightly.py run` under `--bench` on amd64, which
puts it on ubu1's measurement CPUs (the only amd64 node that has them), isolated from other work.
The schedule names that host in `PERF_NIGHTLY_BENCH_HOST`, which `run` requires: a command in a
workspace VM can't yet tell it is a measurement (hotbed board 17533), so the schedule's word is
what says so.

- **What it measures: CI's build.** A measurement builds nothing (`scripts/lib/measurement.sh`),
  and a scheduled command can't build as work before it measures: a workspace has no `hotbed` to
  start a measurement from (hotbed board 17503). So it measures what the GitHub nightly's
  `guest-build` job built for main (its `guest-artifacts`, the runner, guest agent, daemon,
  tools, Firecracker and the guest kernel), downloaded, and drives them with `scripts/test-e2e.sh`
  from a worktree of that commit. The night's commit is that build's; a night whose build is the
  one already measured measures nothing.
- **Its disk: memory.** The cases' results, cells' directories and part cache go on an XFS (as
  the workspace's disk and the earlier ubu1 records' were) on a loop device in a tmpfs of its own,
  which takes `O_DIRECT` as cladefs needs, not the workspace's disk, whose writes stall for seconds
  and drift from run to run; the file bucket is on tmpfs, as test-e2e.sh puts it.
- **Failures.** A case short of a passing repeat fails the night, unrecorded. A check of
  test-e2e.sh's own that fails beyond the cases (its daemons' budgets) leaves the night recorded and
  compared, then fails the run, saying what failed.
- **Comparable nights only.** A night is compared with the newest before it only when both ran on
  one host and CPU, with one build configuration (CI's build, every night; which CI run built it
  is in the record's notes); else it starts a new baseline.

## Where its records go, and why

Every night's record goes to the R2 bucket `cladefs-perf-nightly`, not the repository:
`runs/<id>.json` (the record), `compare/<id>.md` (`scripts/profiles.py compare` against the night
before), `regressions/<id>.md` (a regression's report), `noise/<id>.json` (the records gates were
set from).

A commit a night would make main's history a log of measurements nobody reads, each a PR to
review, since everything lands on main by PR; most nights say nothing new. A night matters when it
regresses: then its task names both nights, and the fix's PR commits the pair into
`profiles/runs` (`scripts/perf_nightly.py fetch BEFORE AFTER`, which links the later to the
earlier by `source.baseline_id`), next to the change that fixed it. The bucket keeps the whole
series for anyone tracing a trend (`scripts/perf_nightly.py list`, `fetch`).

## Gates

A metric regresses when it is worse than the night before's past its gate (`nightly.json`'s
`gates`, keyed `suite/case/metric`): by more than `abs` in its unit and more than `pct` percent of
the night before's value, or, that value 0, by more than `abs` alone. Metrics with no gate are
compared and shown, never filed. A night lacking a configured case, or a gated metric of one,
fails: a metric gone would pass every comparison unseen.

The gates come from measured noise: `scripts/perf_nightly.py run --noise 1 --ci-run RUN` (under
`--bench`, several times, apart) measures one CI build into `noise/`, and `scripts/perf_nightly.py
gates` sets each gate from the spread of its values across those records (their range): `abs`
twice the range, `pct` twice the range over the median, 3% at least. Its output's `noise_runs`
and `gates` go into `nightly.json`, and the records themselves into `profiles/runs` as the gates'
evidence (`scripts/perf_nightly.py fetch --unlinked ID...`).

## When it finds one

It files a board task (`type=perf`, `tag.nightly=yes`) naming both nights and both commits, with
the metrics, their values and gates. Until a workspace can reach the board (hotbed board 17503), it
writes the report to `regressions/<id>.md` and fails its run (status 3), which `hotbed schedule
show perf-nightly` shows; whoever sees it files the task from the report.
