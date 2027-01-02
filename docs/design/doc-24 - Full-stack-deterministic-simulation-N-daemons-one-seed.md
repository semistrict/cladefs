---
id: doc-24
title: 'Full-stack deterministic simulation: N daemons, one seed'
type: specification
created_date: '2026-11-20 03:31'
updated_date: '2026-12-24 12:00'
---
# Full-stack deterministic simulation

The simulator runs whole `cladefsd` daemons in one process, on one thread, under one seed.
The network, the disks, the bucket and time are simulated, faults are injected, and a seed replays exactly.
The approach is FoundationDB's.

## Goal

N daemons share a simulated bucket and a simulated network.
Guests drive them through what a VM process asks.
Daemons are killed, their disks kept (crashed: unsynced writes kept, lost, torn or garbage) or lost, and restarted with none of the cells they had.
The network between them is partitioned, delayed and lossy; the bucket is slow, failing or out of reach.
Every step is checked against what each guest was told at each durability level.
A seed that fails replays, request for request.

It exists because hand-written tests find what they look for and nothing else.
What breaks a storage system is a combination nobody thought to write down: a take while an upload is in flight and the bucket is down.

## The parts

- `crates/cladefs/tests/sim/`: the engine.
  It holds the cluster, its configuration, the operations, the model that checks them, and the corpus.
- `crates/cladefs/tests/madsim.rs`: seeds of the engine's profiles, and in `tests/madsim/` the scenarios that need a harness of their own (reopening, cold bases, version readers, post-copy migration, the `BlockDevice`, SQLite, the Peer WAL, storage-version gates).
- `crates/cladefs/tests/madsim_fuzz.rs`: the same engine, driven by coverage.
- Smaller `madsim_test` targets in `node_local`, `host_fs`, `bucket_cell` and `local_cell`, for what one crate can check alone.

One run of the engine is a `Schedule`: madsim's seed, BUGGIFY's salt, a cluster configuration and a list of operations.
A schedule comes from a seed, through a profile, or from a tape of bytes, which is what the fuzzer mutates.
Any bytes decode to a valid schedule, so no mutation is wasted on a parser's refusals.

A cluster is two to four hosts, each a real daemon booted from a configuration value, with a node for the VM manager, a node running the real collector, and the bucket.
The configuration varies what an operator can: peers and zones, the part cache, extra disks, compression, inline cleanup, the storage version an older build left the bucket at, and when it is ratcheted.

## The boundary

Inside is everything of `cladefsd`'s above the kernel.
What a simulation can't run is replaced at the protocol the daemon already speaks.

| What | In the simulation |
|---|---|
| Control API (tonic over a Unix socket) | tonic over the simulated network's TCP: madsim has no Unix sockets |
| Peers (tonic over TCP, TLS) | as is, over the simulated network; madsim's tonic ignores TLS and connector settings |
| VM processes (the VM socket, memfds, userfaultfd, the DAX window) | a guest in process (`cladefsd::guest::Guest`) that sends the wire's requests through the daemon's own decoding and handling, for the tenant it runs for; no window, no stage operations, no tenants' sockets (`TenantControl` is refused) |
| The host's disk | `host_fs`: a disk in memory per host, with a crash model |
| Object storage | a bucket in memory behind a queue that delays and fails its requests, or a simulated Cloud Storage server (regional or zonal) that the production gRPC client talks to |
| Time and randomness | madsim's, from the seed |

Not simulated, and tested by other tools: FUSE, VM sockets and descriptor passing, userfaultfd, DAX, the guest's kernel, the 9P and NFS exports, the HTTP endpoints (metrics, z-pages), image import, the KMS backends' HTTP, and `file://` buckets.
`sim/rpc_inventory.rs` lists every RPC as simulated or out of scope, with where it is tested instead.

The scenarios move the boundary where they need to: post-copy migration replaces only the guest memory's address space and its userfaultfd installer, and the SQLite scenarios run the real VFS.

## The runtime

[madsim](https://github.com/madsim-rs/madsim) swaps tokio and tonic for simulated ones under `--cfg madsim`, by renaming the packages in the manifests.
A normal build gets tokio and tonic themselves.

Why madsim:

- **Time and randomness** are intercepted at the libc level (`clock_gettime`, `getrandom` and their kin), so `Instant`, `SystemTime`, `HashMap`'s seeds and `rand` all follow the seed.
- **Nodes** have an address of their own, and are killed and restarted as hosts are.
- **The network** cuts links one way or both, and loses and delays packets.
  TCP streams stall while cut rather than lose data.

turmoil simulates the network, but neither time, randomness nor threads.
A scheduler of our own over real threads, as Shuttle is, would have needed a network and a clock of our own as well.
Simulating the async layers alone would have left out the request path.

madsim runs one thread, which decides the daemon's shape:

- **The daemon is async down to its waits.**
  A task that blocks on a condvar would stop the whole simulation, because the task that would wake it never runs.
- **One code path** (the user, 2026-11-20).
  A simulation is worth what it shares with production, so production runs the code the simulation runs.
  A wait on the daemon's paths has one form, async, with no blocking twin and no `block_on`.
  Only callers outside the daemon block, at their outermost entry point.
  Under madsim a blocking wait panics (`local_cell::blocks!`).
- **Threads go through one seam** ([run.rs](../../crates/cladefsd/src/run.rs)): a thread in production, a task under madsim.
  Disk work runs inline.
- **Each host's state is its own.**
  Simulated hosts share a process, so state kept in a static would leak between them and outlive a host's kill.
  It lives on `Daemon` and the crates' `Host` values.
  `crates/node_local` holds what a real process gets from its operating system: its environment, its exit, its restart.

madsim's own file system has no crash model, so it is not used.
tokio's `watch` picks a waiter's queue by tokio's own random numbers, which madsim doesn't seed, so it is patched to take turns (`tools/bazel/patches/tokio-madsim-determinism.patch`).

## The disk

`host_fs` is `std::fs` in a normal build, inlined, so production pays nothing.
Under madsim each host's disk is in memory, and a host started again finds it crashed at its first call.

**What is durable.**
A file's bytes as of its last sync.
A directory's entries as of its last sync.
A directory newly made, once anything on the disk syncs, because ext4 and XFS commit it with their journal.
FoundationDB's model is stricter: a directory is durable only once its parent is synced.
That made a fork take 2.5 times as long in the test of failing forks, for no file system cladefs runs on.

**What a crash does to the rest.**
Each unsynced change is kept or lost on its own, so changes reorder.
Each 512-byte sector of a write lands whole, not at all, as garbage, or torn at a random offset with its left or its right part written.
Garbage falls only in the bytes the write changed: cladefs assumes powersafe overwrite of its disks ([decision-3](<../decisions/decision-3 - cladefs-assumes-powersafe-overwrite.md>)).
The host's file locks go with the crash.
The same model (`host_fs::crash`) crashes `local_cell`'s disks in memory.

**Faults.**
Calls that fail at given odds, reads among them; a disk that dies and comes back; an NVMe drive's latency, a slow disk and a stalled one.
A crash cut: a host's process dies right after one of its own disk calls, in the middle of a protocol of several.

**Not modelled.**
Bit flips in synced data: a cell with one copy can only refuse them, so they need a profile that expects the refusal.
A full disk: a simulated disk always reports a terabyte free, so disk pressure comes only from limits the daemon is given.

## Faults and BUGGIFY

- **Hosts** are killed with their disk kept or lost, restarted at once or later, paused (a zombie writer), drained, and decommissioned.
  Either way the daemon that comes up has none of the cells of the one before: a disk that is kept brings back its part cache, and the boot directories to delete.
  One host always stays alive, but for the moments after a crash cut.
- **The disks** of every host fail calls, and cut their hosts' processes short (`Op::DiskFault`).
  `Swarm` and the profiles that draw from its operations draw it now and then, `Cutting` and `EphemeralDisk` in nearly every schedule.
  A host that died unasked, by a crash cut or as its boot failed, is a crash to the model as any other.
- **The network** cuts a host off both ways or one way, cuts a pair of hosts, cuts a host off from the bucket but not from its peers, and loses and delays packets.
- **The bucket** answers out of order, late, or with an error before or after the request landed, and goes out of reach.
  It can enforce Cloud Storage's one write a second to one key.
- **Operations** race each other: takes elsewhere, stale requests from a VM manager, peers changed, versions dropped under their readers, a collector killed in the middle of a pass.

**BUGGIFY** ([buggify.rs](../../crates/bucket_cell/src/buggify.rs)) is code in production paths that misbehaves legally in a simulation, and is compiled out elsewhere.
It works at FoundationDB's two levels: a site is switched on for a whole run with probability 1/4, and then fires with its own probability each time it is reached.
So a run has a few sites misbehaving often, not every site a little.
A site is chosen by a hash of the seed, its file and its line, so that a change elsewhere moves no kept seed.
It is on in four seeds of five.
Most sites hold a request, to open a race's window.
A test that gives cladefs's work a time to finish in takes it from `sim::Bound` (or `sim::within`), whose clock stops while anything is held: a fixed deadline fails on the rare seed that draws every hold on the path.
`buggify::violated` reports a broken protocol rule from where only the code can see it.

## Profiles and rule searches

A profile (`SeedProfile`) draws a schedule from a seed.
`Swarm` draws every operation and every configuration.
The others aim at one area, as most seeds of a swarm reach any one race seldom.
Each has a test, and draws what no other does.

A rule search turns a protocol rule off and runs seeds until one loses what a guest was told.
It shows that the rule is needed and that the oracle would notice.
A seed counts only if the same schedule passes with every rule on.
One rule has a standing search, `wal_follows`, whose profile builds the diverging log by hand.
For the others there is `search_named_rule`, run by hand with a rule and a profile.
The reason is measured: over 2,000 seeds a rule, faults that know nothing of the protocol's state never reached most rules' races.
Those rules are shown needed by spec mutations in `crates/spec_models`.

## Coverage-guided fuzzing

Random seeds repeat what is easy to reach.
The fuzzer ([fuzz_engine](../../crates/fuzz_engine)) keeps a schedule that did something new, and mutates it.
Under `--config=madsim` every cladefs crate is instrumented, and what counts as new is:

- **an edge** of the code (LLVM SanCov);
- **a comparison** closer to holding (CmpLog), whose operand is also written into the tape, which gets past checks for one exact value;
- **a state tuple** or a transition between two (`StateTrace`): the protocol's state as the harness and the `buggify` probes see it.
  Edges alone can't tell a take in the middle of an upload from a take, when both run the same lines.

Mutations insert, delete, swap and splice whole operations, and a failing schedule is minimised an operation at a time.
An operation that turned out impossible gives no state tuple, so the fuzzer isn't rewarded for schedules that do nothing.

The corpus starts from hand-written schedules, one for each mode that has to be reached.
`sim_corpus_reaches_all_modes_and_buggify_sites` fails if they stop reaching one.
It goes by milestones, so a milestone is recorded where something was checked or a fault was met, never where an operation was only asked for.
A schedule that makes cells and gets none fails too, whatever the others reached.

## The oracles

The model ([model.rs](../../crates/cladefs_model/src/model.rs)) holds, for each block, what its guest was told, by durability level.
A fault lowers what may be expected by exactly what the level promises:

- told `Uploaded`: reads back exactly, whatever was lost;
- told `Wal`: reads back unless the writer's daemon and its backup's both ended.
  Then the cell refuses every host, its writer's own too, until the operator declares the loss.
  Declared while the writer's daemon is up, the cell is all there, and must be given back;
- told `Ordered`: may be lost as its daemon ends;
- a commit whose answer never came: its exact bytes or nothing, and never anything else;
- freed: must read as absent.

Three things look like more than they tell (board 20040):

- What a host reads of an extent whose fate is unsure holds on that host.
  A host the cell left goes on from its own log if it gets the cell back, as long as no later owner's commit is in the bucket (rule `wal_follows`), and brings back what that log holds.
  So a sync with nothing to upload seals no read of an extent while another host's log may hold a commit of it.
  A commit of the owner's own in the bucket ends every other log, and a version is one, whether the guest changed anything or not.
- An answer comes from the daemon that is up as it is given.
  If the host died of a crash cut after the step before, that daemon has none of its cells, and the model hears of the crash before the answer.
- A call whose daemon dies has no answer, as one that times out: all of it may be done, or nothing.
  A take told to drop the Peer WAL that is refused leaves it as it was only if the cell's head did not move, which the simulator reads from the bucket's objects.

A model that excuses too much finds nothing, and no test goes red of it.
So a schedule written for one of these says which milestones it must reach (`corpus::Aimed`), those of what the model held to be certain after it among them.

Versions and version readers open at the time keep their contents.
An error that says data was lost fails the seed, whichever operation it came from.

At the end the faults stop and everything heals ([heal.rs](../../crates/cladefs/tests/sim/heal.rs)), after which nothing may fail for good.
Every host serves again.
Every cell opens where the model has it, or is taken, on another host if its daemon ended, and is read whole.
A Peer WAL whose writer and backup are both lost must refuse the take; only then is the loss declared.
Every persistent cell then syncs, and leaves no Peer WAL behind.
Every hand-over settles, its cells where their heads and its caller's answers have them, and an ephemeral cell can still move once more.
Every boot ID that ended is decommissioned, which ends the heads of the ephemeral cells lost with its daemon and of no other.
No host keeps the directory of a making or a hand-over that failed, nor an earlier daemon's boot directory.
A cell the model can't decide (never told uploaded and its daemon ended, or a deletion that gave no answer) is counted by a milestone of its own, `final_cell_*`, not passed over.

Some schedules then hold the collector to both its promises.
Every host drains and stops, and the collector sweeps until it finds nothing more.
What is left must be needed by a live cell (`bucket_cell::testing::uncollected`), and every cell and version must still read back.
A `buggify::violated` from anywhere in the run fails it.

### Reopening anywhere

One class of bug needs an oracle of its own: an error, retry or resume leaves memory differing from what is stored, and nothing heals it (boards 14755, 14767, 14773, 14819).
The rule is that memory says what the bucket will once everything is uploaded, whatever failed on the way.
[reopen.rs](../../crates/cladefs/tests/madsim/reopen.rs) checks it on one host under a workload of its own, and `Op::CheckReopenEquivalence` on any host of a cluster, with the same comparison ([reopening.rs](../../crates/cladefs/tests/sim/reopening.rs)).
At one instant, with nothing awaited between, it copies the host's disk as a kill of the process would leave it, the bucket's objects, and what the live daemon holds of them.
It boots a second daemon on the copies and compares the two.
The second daemon has its part cache from the disk, and its cells from the bucket alone.
So a cell's contents are compared only if its last commit was told uploaded; what the bucket says of the cell otherwise is checked against the model alone.
The live daemon runs on.

Progress is not compared (uploads still to do, the epoch), nor what a fresh daemon starts empty and fills, nor what the control API's callers set again after a restart.
The module's documentation has the list.
In a cluster the second daemon is cut off from every host, as it would fence them.
So a cell with a Peer WAL attached, one between two hosts, and one another host may have taken are left out, each counted by a milestone.

## Seeds, corpora and CI

`scripts/madsim-seeds.py` runs each test at each seed in a process of its own: first the kept seeds (`crates/cladefs/tests/madsim-seeds`), each from a bug, then fresh ones.
It runs each test's first fresh seed twice and compares every random draw.
With `CLADEFS_SIM_STEPS=1` in its environment a test prints its schedule, each step with its outcome, and the milestones reached.
A failure fails the run unless `crates/cladefs/tests/madsim-known` lists its test and message with the open bug's task.

| Where | Seeds |
|---|---|
| A pull request | 20 fresh |
| `main` | 200 fresh, and the rule searches |
| Nightly, GitHub | 2,000 fresh; the fuzzer 30 s a harness |
| Nightly, hotbed | 20,000 others; the fuzzer an hour a harness, its corpus carried over |

The nightly sizes come from `scripts/hunt-scale.py`.
`scripts/sim-coverage.sh` reports nightly which branches of the crates it builds the seeds never took, file by file.

A kept seed is a regression test only of the code of its day: a change that adds one random draw sends it down another path.
So a bug's test is the generator, oracle or BUGGIFY site that finds its class, with the seed on top.
Seeds also differ between Linux and macOS.

## Limits

Against FoundationDB's simulation, and what its history says found its bugs (12,001 changes read on 2026-11-20: simulation seeds found the most, sanitizers run on those seeds came second, and hangs were about a fifth of what the seeds found), these are missing:

- **Faults aimed at the protocol's state**, such as a kill between a state's write and the read that counts it.
  This is what the rule searches lack.
- **Limits shrunk under BUGGIFY.**
  Segments close and checkpoints are written at any size, but queues and budgets run at production sizes unless the configuration sets them, so the code at their bounds is seldom reached.
- **A bounded heal.**
  A healed cluster has a few simulated minutes to serve, take, open and sync each cell: a bound for hangs, not for how fast it heals.
- **Every error that wasn't injected failing the seed.**
  Only errors that speak of loss do.
- **Sanitizers over the simulation's seeds.**
- **A determinism check on more than one seed of a test**, and **reseeding from a step**, to measure how likely a failure is from there.
- **Short reads and writes.**

## Costs

- A second build of the workspace, with its own flags and instrumentation.
- About 23 vCPU-seconds for one seed of all 107 tests on GitHub's runners (1,040 seeds in 101 minutes on 4 vCPUs, 2026-12-14).
- A dependency on madsim's shims, which follow tokio's and tonic's versions at their own pace.
- Every new thread, static and file call in the daemon has to use the seams above.
  `scripts/rust-rules.py` refuses those that don't.
