# cladefs Operator and Integrator Manual

This manual covers running, configuring, observing, and upgrading `cladefsd` hosts, and integrating a VM manager or host storage consumer with `cladefsd`.
In production [a host is a pod](#production-a-host-is-a-pod) of a Kubernetes Deployment, replaced often and never repaired; the manual assumes that unless it says **fixed host**.
The systemd, cgroup, KVM and Firecracker instructions apply to Linux.
On Apple Silicon, see [DAX on macOS](architecture.md#dax-on-macos) for the libmachine path.

- Control API reference (every RPC, field, and errno): [`crates/cladefs_proto/proto/cladefs/cladefsd/v1/cladefsd.proto`](../crates/cladefs_proto/proto/cladefs/cladefsd/v1/cladefsd.proto) (Go package: `go/cladefsd/v1`).
- Example unified configuration: [`docs/cladefs.example.toml`](cladefs.example.toml).
- Reference Deployment and Prometheus alerts: [`docs/examples/cladefsd-deployment.yaml`](examples/cladefsd-deployment.yaml) and [`docs/examples/cladefsd-alerts.yml`](examples/cladefsd-alerts.yml).
- Reference systemd unit, for a fixed host: [`docs/examples/cladefsd.service`](examples/cladefsd.service).
- Internals, testing, and tracing: [`docs/architecture.md`](architecture.md), [`docs/testing.md`](testing.md), [`docs/tracing.md`](tracing.md), and [`docs/glossary.md`](glossary.md).

---

## Contents

- [Part I: Host Setup & Configuration](#part-i-host-setup--configuration)
  - [Production: a host is a pod](#production-a-host-is-a-pod)
  - [Configuration (three-tier model)](#configuration-three-tier-model)
  - [Building and installing release binaries](#building-and-installing-release-binaries)
  - [Host prerequisites and `cladefsd --doctor`](#host-prerequisites-and-cladefsd---doctor)
  - [Disk import host dependencies](#disk-import-host-dependencies)
  - [Access to `/dev/userfaultfd`](#access-to-devuserfaultfd)
  - [A fixed host, under systemd](#a-fixed-host-under-systemd)
- [Part II: Resource Governance, Storage & Security](#part-ii-resource-governance-storage--security)
  - [The daemon's memory](#the-daemons-memory)
  - [The host's disk and JBOD pool](#the-hosts-disk-and-jbod-pool)
  - [Multi-node buckets, placements, and fencing tokens](#multi-node-buckets-placements-and-fencing-tokens)
  - [Durability and Peer WAL](#durability-and-peer-wal)
  - [Encryption, KMS backends, and shredding](#encryption-kms-backends-and-shredding)
  - [Peer networking and sites](#peer-networking-and-sites)
- [Part III: Integrator Guide](#part-iii-integrator-guide)
  - [LangSmith sandbox persistence](#langsmith-sandbox-persistence)
  - [Per-host VM manager setup and isolation](#per-host-vm-manager-setup-and-isolation)
  - [Booting a VM: memory cell, extent-device streams, and DAX pmem windows](#booting-a-vm-memory-cell-extent-device-streams-and-dax-pmem-windows)
  - [Snapshotting and restoring across hosts](#snapshotting-and-restoring-across-hosts)
  - [Forking a base on any number of hosts at once](#forking-a-base-on-any-number-of-hosts-at-once)
  - [Ephemeral cells](#ephemeral-cells)
  - [Live migration of bucket-backed cells](#live-migration-of-bucket-backed-cells)
  - [Starting a stopped VM on another host](#starting-a-stopped-vm-on-another-host)
  - [Host and remote storage interfaces](#host-and-remote-storage-interfaces)
  - [Limits and sizing](#limits-and-sizing)
  - [How a VM process exits](#how-a-vm-process-exits)
- [Part IV: Operations, Observability & Upgrades](#part-iv-operations-observability--upgrades)
  - [Observing the daemon](#observing-the-daemon)
  - [Prometheus alerts](#prometheus-alerts)
  - [`cladefsctl`: the control API from a shell](#cladefsctl-the-control-api-from-a-shell)
  - [Explaining collection](#explaining-collection)
  - [Upgrading and rolling back](#upgrading-and-rolling-back)

---

# Part I: Host Setup & Configuration

## Production: a host is a pod

A production host is one pod of a Kubernetes Deployment.
The pod holds `sandbox-host`, which is the VM manager and starts the VM processes, `cladefsd`, and the disk they share.
They start together and end together.
Rollouts, scale-downs and node drains end pods all the time, and the pod that comes instead is another host: it has none of the cells of the one before, its address is new, and it knows nothing of it.

The **control plane** is a separate service that outlives every host.
It sets how many hosts there are and decides which VM runs on which.
`cladefsd`'s control API is a Unix socket in the pod, so the control plane reaches a daemon through that pod's `sandbox-host`.

**Nothing may count on a host coming back.**
What has to outlive a host is in the bucket, on a Peer WAL backup, moved to another host before the pod ends, or in the control plane's own records.

### What a host's end takes with it

| What | The pod ended after its VMs moved | The pod was lost |
|---|---|---|
| Uploaded commits | kept | kept |
| `WAL` commits not yet uploaded | moved with their cell, or uploaded by the drain | read back from the backup peer by the next host to take the cell |
| `ORDERED` commits not yet uploaded | moved with their cell, or uploaded by the drain | **lost** |
| Ephemeral cells | moved by a hand-over | **lost** |
| Guest RAM | moved by post-copy | **lost**, but for a snapshot already uploaded |
| Part cache | kept on the node, for the next host there ([the disk](#what-is-on-a-disk)) | the same, if the node is still there |
| Grants, peers, limits and weights | in the daemon's memory: set again on each new host | the same |

Use [`FSYNC_LEVEL_WAL`](#durability-and-peer-wal) for any cell whose acknowledged writes must survive the loss of its host.
**A `cladefsd` that starts again is a new host too,** in the same pod or not.
No daemon reads what an earlier one left of its cells on a disk: after a crash, a cell goes on from the bucket, and a `WAL` cell from its backup peer too.
The VMs are gone then (they exit 158 or 160).
Once `cladefsd` serves again, call `Grant` for each tenant, place each cell with `CreateCell`, and start the VMs from them, here or on another host.

### What the control plane keeps and does

- **Fencing tokens.**
  Give every placement a token of its own, greater than the cell's last, in `CreateCell.token`, `ForkCell.token`, `PlaceCell` or the hand-over's plan.
  `[daemon].token` is the same in every pod of a Deployment, and the bucket lets a host take a cell at a token equal to its holder's: two pods left to that default can take a cell from each other.
- **Hand-over records.**
  Plans, RAM tickets, digests and offers must be saved outside the pod before the call that uses them.
  Either host can be gone at the next step, and only the same request can be retried.
- **Peers.**
  Send every daemon the current hosts with `SetScopedPeers`, each with its `zone`, whenever a host starts or ends, and to each daemon as it starts.
  `[peers].peers` can't name pods that don't exist yet.
  A lone host has no backup peer, and its `WAL` commits wait for the bucket.
- **Lost hosts.**
  Every start of `cladefsd` is a new ephemeral incarnation, on the same disk too, and the ephemeral cells of the one before are lost.
  Record `GetStatsResponse.incarnation` of each host that keeps ephemeral cells, again after each restart of its daemon.
  Once a pod is certainly gone, not just unreachable, or its daemon has restarted, have any live daemon `DecommissionHost` the old incarnation, or the collector keeps its ephemeral cells' data for good.
  `ENOENT` means that no cell names it, so there is nothing to do.
- **Per-host settings.**
  `Grant`, `SetDiskLimit`, `SetDiskWeight`, `SetMemoryLimit` and `SetMemoryWeight` start from nothing on each host.

### How a host ends

**`cladefsd` moves nothing when it gets `SIGTERM`.**
Its drain refuses new calls, hand-overs included, disconnects the VMs still there, and uploads what their cells hold.
So the VMs must have moved before the signal reaches it.

1. **The control plane stops placing VMs on the host.**
   To scale down, it moves the VMs off the hosts it picked first, then lowers `replicas`.
   The Deployment chooses which pods end: `controller.kubernetes.io/pod-deletion-cost` on the empty ones tells it which you prefer, but promises nothing.
   So any host must be ready for step 2 with its VMs still running.
2. **`sandbox-host` gets `SIGTERM`** and tells the control plane, which picks destinations.
   Each VM moves as in [Moving a host's VMs](#moving-a-hosts-vms), a few at a time, while the rest keep running.
3. **At its own deadline, `sandbox-host` stops the VMs that are left.**
   That deadline is `terminationGracePeriodSeconds`, less `[daemon].drain_secs`, less a margin.
   Those VMs lose their RAM, and the control plane [starts them elsewhere from their disks](#starting-a-stopped-vm-on-another-host) once the drain has uploaded them.
   It settles the moves still under way [as below](#a-move-cut-short), without waiting for a peer that doesn't answer: the time that is left is the drain's, for every other VM's disks.
4. **`sandbox-host` exits, and only then does `cladefsd` get `SIGTERM`.**
   It drains within `drain_secs` and exits, and the pod goes, its disk too.

If the grace period runs out, Kubernetes kills what is left, and the host counts as lost.
The same goes for a forced deletion, a node that dies, and a pod evicted for going past its disk limit.

**An exit status of `1` can't be repaired afterwards.**
The commits were in the daemon that exited, and no other reads them from its disk.
The daemon's log names the cells (`draining: commits of cells ... are on this host's disk alone`): a `WAL` cell's next host reads the tail from its backup peer, and an `ORDERED` cell goes on from its last upload.
Other failures name no cell: a commit lost earlier (`draining: ...` lines of their own), a replica not released, or a connection left past the bound.
So ship the logs off the pod, those of level `info` too, and alert on every ended host whose last `cladefsd` container never logged `drained in ...: every cell closed`.
That is the one sign of a clean drain, and its absence also covers a daemon killed before it could say anything.
Look at the last container alone: one that drained and was started again in the same pod says nothing of the next.

### A move cut short

Each of a VM's cells moves on its own, by the one write that `ReceiveCellHandover` ends with, and the VM's RAM only later.
At the deadline, some of an unfinished move's cells may be the destination's already and others still the source's.
The control plane finds out which, cell by cell, each by its own plan.

1. **A cell whose `StartCellHandover` was never called** is the source's.
   Cancel its pre-copy.
2. **For any other, call `AbortCellHandover` on the source,** and go by its answer:
   - Success: the cell is the source's, and no late move can land.
   - `EEXIST`: the cell is the destination's.
   - `ENOENT`: the cell was deleted.
   - Anything else says neither: ask again, or retry the same `ReceiveCellHandover` on the destination, whose success also says that the cell is the destination's.
3. **Stop the VM,** unless every one of its cells is the destination's and `WaitMemoryPostCopy` has succeeded there: then nothing is left to move, only [the source's copies to remove](#moving-a-hosts-vms).
   RAM that hasn't all arrived goes with the source.
4. **Clean up on the source:**
   - For each cell that moved (`EEXIST` from `AbortCellHandover`, or a `ReceiveCellHandover` that succeeded), call `FinishCellHandover` on the source with its plan so its old copy doesn't make the drain exit `1`.
   - For each persistent cell that stayed on the source, call `SyncCell` there before starting the VM elsewhere, or wait for the source's clean drain to upload it.
     A cell quiesced by `QuiesceCellHandover` uploads nothing for 5 minutes (or until the daemon drains), which leaves it to a retry of the hand-over: calling `SyncCell` uploads it at once so another host can take it right away.
     Leave time for it before `sandbox-host` exits, and treat a cell it fails for as one whose host was lost.
5. **Start the VM from its disks, as after a crash:** on the destination, if any of its cells is there, which then [takes the others as a stopped VM's](#starting-a-stopped-vm-on-another-host).
   Never start it on the source again once one of its cells has left.

An ephemeral cell that stayed on the source ends with it, unless a fresh plan still moves it in time.

If a cell gets no such answer, as with the bucket out of reach, nobody knows where it is.
Start the VM nowhere, keep the cell's plan, digest and offer, and let the source end.

Once the source is gone, settle such a cell on the destination.
Retry `ReceiveCellHandover` first: it succeeds if the cell had moved, which needs nothing more of the source.
If it doesn't, call `AbortCellHandover` on the destination until it succeeds, or fails with `EEXIST`: the cell is the destination's then.
Its success says that the cell never moved, and brings back nothing: any host can then take it as a lost host's, with what the bucket and a `WAL` cell's backup peer have.

### The reference Deployment

[`docs/examples/cladefsd-deployment.yaml`](examples/cladefsd-deployment.yaml) sets the following.

- **`cladefsd` is a sidecar container** (an init container with `restartPolicy: Always`).
  Kubernetes starts it before `sandbox-host`, and sends it `SIGTERM` only once `sandbox-host` has exited.
  Two plain containers get the signal together, and the drain then cuts off the VMs being moved.
- **`terminationGracePeriodSeconds`** covers the whole of the host's end.
  There is no built-in bound on how long moving a VM takes: size it from moves you have measured on your largest cells, with as many at a time as you allow.
- **`sandbox-host` is ready only once VMs can move to it:** registered with the control plane, its `cladefsd` told its peers.
  Kubernetes takes a container without a readiness probe for ready as soon as it runs, and then ends an old host whose VMs have nowhere to go.
  The probe's path and port are the example's: `sandbox-host` must serve them.
- **`maxUnavailable: 0`** with a surge, so that new hosts are up before old ones end.
  A PodDisruptionBudget limits node drains and other evictions, not a rollout.
- **One pod a node.**
  A writer and its backup peer on one machine are lost together.
  Two daemons on a node would also each count its free disk and memory as their own.
  A surge then needs a node to go to.
- **`shareProcessNamespace: true`**, as `cladefsd` serves a VM process only if it may signal it.
- **The `cladefs.toml` is a pod's**, not the fixed host's of [`docs/cladefs.example.toml`](cladefs.example.toml): one disk on the pod's volume, no peers named, and `[peers].address` the pod's IP, written in as the pod starts, which the daemon binds and peers know it by.
- **The disk is a `hostPath` directory on the node's local NVMe,** the same for one pod after another, so that each starts with the part cache of the one before.
  Nothing else of it is used again: `cladefsd` deletes what earlier daemons left of their cells ([what is on a disk](#what-is-on-a-disk)).
  Give it a drive or a partition of its own: a `hostPath` has no `sizeLimit`, so `[[disks]].cap` and the headroom are all that bound it.
  A new daemon refuses to start while the old one still holds the disk, and Kubernetes starts its container again until the old one has gone.
  An `emptyDir` works too, and each new pod then starts with no part cache: set each `[[disks]].cap` well under its `sizeLimit`, as Kubernetes evicts a pod past the limit.
- **Memory is requested, never limited,** for `cladefsd` and `sandbox-host` alike.
  `cladefsd` has the kernel move cold memory, its own and the VMs', [to zram](#the-memory-governor), and a memory limit on either would take hot memory from one while the other's lies cold.
  A kubelet lets pods use no swap by default: set `failSwapOn: false` and `memorySwap.swapBehavior: LimitedSwap` on the node.
  Each container then gets the part of the node's swap that its request is of the node's memory, and one that requests nothing gets none: so request nearly all of the node between the two.
  Leave the `MemoryQoS` feature off, which turns a request into `memory.min`.
- **`sandbox-host` runs each VM in a cgroup of its own,** and both containers are privileged, which also has containerd show them the node's cgroups.
  Without either, cold VM memory isn't reclaimed.
  Check with `cladefsd --doctor --daemon PID --vm PID` in the pod, with a VM running.
- **The node** meets the [host prerequisites](#host-prerequisites-and-cladefsd---doctor): set them up in the node's image or with `cladefsd --setup-host` on the node, and check them with `cladefsd --doctor` in the pod.

### Known limits

- VMs move live only between builds with the same `VIRTIO_EXTENT_VERSION`.
  A rollout that changes it must [stop them and boot them again](#rolling-out-a-build).

## Configuration (three-tier model)

Configuration is strictly separated into three tiers (`crates/cladefs_config/src/lib.rs`):

1. **Bucket (at format time):** bucket-wide invariants whose accidental mismatch across nodes could corrupt data or render keys unreadable live in the bucket itself (`identity`, the `buckets` registry including the bucket's pinned `kms` or `master_key_id`, and the `metadata.json` storage-version ratchet).
   `cladefsctl format-bucket` records them, and `cladefsd` enforces the bucket's pinned KMS and settles its ratchet at boot.
2. **TOML (`cladefs.toml`):** all host-local daemon, CLI, and GC settings live in a single TOML file passed via `--config PATH` / `-c PATH` or `CLADEFS_CONFIG=PATH` (strictly validated with `#[serde(deny_unknown_fields)]` so typos fail hard on boot).
   See [`docs/cladefs.example.toml`](cladefs.example.toml) for every section and option.
3. **Environment variables:** strictly reserved for external ecosystem standards (`AWS_*`, `GOOGLE_*`, `AZURE_*`, `OTEL_*`, `SSL_CERT_FILE`, HTTP proxies), secret/credential injection (`CLADEFS_MASTER_KEY`, `CLADEFS_MASTER_KEY_FILE`, `CLADEFS_KMS_OPENBAO_TOKEN`, `CLADEFS_KMS_OPENBAO_TOKEN_FILE`, `CLADEFS_KMS_GCP_TOKEN`, `CLADEFS_KMS_AZURE_TOKEN`), bootstrap (`CLADEFS_CONFIG`, `CLADEFSD_TOKEN`), and test/chaos hooks (`FAILPOINTS`, `CLADEFS_FAULT_SEED`, `CLADEFS_BUCKET_LATENCY_MS`, `CLADEFS_BUCKET_LATENCY_MODEL`, `CLADEFS_BUCKET_FAULTS`).

```sh
cladefsd --config /etc/cladefs/cladefs.toml
cladefsctl --config /etc/cladefs/cladefs.toml disks
cladefs-gc --config /etc/cladefs/cladefs.toml
```

In `cladefs.toml`, `[[disks]]` declares the host's managed disk pool:

```toml
[[disks]]
id = "nvme0"
path = "/mnt/nvme0/cladefs"
cap = "1TiB"                 # optional hard byte cap on this disk
headroom = "5%"              # bytes or percentage kept free (overrides [disk].headroom)
cache_cap = "512GiB"         # optional cap on this disk's part-cache shard
dirty_budget = "256MiB"      # optional per-disk cell page-cache dirty budget
placement = "read_write"     # read_write | drain | read_only
```

`cladefsd` owns [what is on each disk](#what-is-on-a-disk) and chooses which disk holds each new cell based on placement mode, health state, and remaining spare capacity.
Control RPCs identify cells by `(tenant, cell)`.
Paths for other resources, such as an import's source image or a VM's memory socket, must be accessible on the daemon's host.

## Building and installing release binaries

A Linux host runs a static `musl` release build of one commit, built with the Rust toolchain pinned in `rust-toolchain.toml`.
Linux release builds of `cladefsd`, `cladefsctl`, and `cladefs-gc` are `musl`-only (non-`musl` Linux release builds fail at compile time) so one static binary per architecture runs across Ubuntu, Debian, Fedora Asahi (16 KiB pages), etc.
with zero glibc version coupling:

```sh
git submodule update --init

# Preferred (Bazel hermetic static musl release bundle: cladefsd, cladefsctl, cladefs-gc, machined):
bazel build --config=musl-x86_64 //:release_bins
bazel build --config=musl-aarch64 //:release_bins

# To verify the static binaries and copy them to a staging directory, choose one target.
scripts/build-musl.sh                  # native $(uname -m)-unknown-linux-musl
scripts/build-musl.sh --target x86_64-unknown-linux-musl --out dist/x86_64
scripts/build-musl.sh --target aarch64-unknown-linux-musl --out dist/aarch64
```

Key release build properties:

- **Allocator (`mimalloc`):** `musl`'s default `mallocng` allocator contends heavily under multi-threaded allocation; `musl` builds use `mimalloc` as `#[global_allocator]` with runtime OS page-size detection (one `aarch64-unknown-linux-musl` binary runs on both 4 KiB and 16 KiB kernels).
  At startup, `cladefsd::memory::return_large_allocations()` tunes `mimalloc` so freed segment buffers and 1 MiB parts return to the OS promptly (`RssAnon` stays within its budget).
  The allocator asks for no transparent huge pages (`no_thp`): with them it gives back only what is free of a whole 2 MiB, and the daemon holds about twice the memory.
  Only the daemon's page cache asks for them, so leave the host's `/sys/kernel/mm/transparent_hugepage/enabled` at `madvise`, and each `hugepages-*/enabled` beside it at `inherit` or `madvise`; on a host kernel older than 6.18, `always` in any of them puts the allocator's memory in huge pages too.
- **Static ELF + `.debug_line`:** Release builds keep line-table debuginfo (`-Cdebuginfo=1`, unstripped, zlib-compressed debug sections via `crates/cladefs/build.rs` and `crates/bucket_cell/build.rs`), panic unwinding (so a cell panic halts that cell cleanly), overflow checks, and frame pointers (`-Cforce-frame-pointers=yes` for `perf` and `/z/pprof`; `crates/cladefs_core/build/stamp.rs` refuses a release build without frame pointers or with test features such as `testing` or `tests-kms`).
  `scripts/build-musl.sh` verifies with `readelf` that each binary has no `PT_INTERP` or `DT_NEEDED` and retains `.debug_line`.
- **Verification:** `cladefsctl --version` and `cladefsd_build_info{commit}` report the commit with no `-dirty` suffix; `readelf -S` lists `.debug_line`; `ldd` reports `not a dynamic executable` (or `statically linked`).

## Host prerequisites and `cladefsd --doctor`

The daemon checks host limits and kernel features in one place at every boot (`crates/cladefsd/src/doctor.rs`), logging every finding before refusing startup so one run reports everything the host lacks.
Run it standalone without starting the daemon:

```sh
cladefsd --doctor [--config PATH]
cladefsd --doctor --daemon <cladefsd-pid> --vm <firecracker-pid|cgroup-path>
```

Example output:

```text
ok       page size: 4096 bytes
ok       open files: 1048576 (room for 4941 cells' files at their most)
ok       SO_PEERPIDFD: supported
warning  vm.max_map_count: 65530, under the 262144 a host of many VMs' windows wants: ...
ok       cachestat: cachestat(2) works
...
```

**Warnings** (the daemon starts, with reduced capacity or degraded telemetry):

- **Open files (`RLIMIT_NOFILE`)** under its own 1,024 plus room for 256 cells' files at their most (212 each, 55,296 total): the daemon serves fewer connections at once.
  Raise via systemd's `LimitNOFILE=` (or `ulimit -Hn`).
- **`vm.max_map_count`** under 262,144: VM processes' windows map fewer runs of pages at once (recommended: `sysctl vm.max_map_count=1048576`).
- **Memory pressure stall information (PSI)** missing (`/proc/pressure/memory`): the governor falls back to watermarks alone and reclaims no cold memory.
- **Swap sizing:** warns if `SwapTotal` is under 50% of `MemTotal` (each idle VM leaves ~30–40 MiB in zram; `cladefsd --setup-host` sizes zstd zram to `MemTotal`).
- **The daemon's own memory limits:** warns if the daemon's cgroup sets `memory.min`, `memory.low`, `memory.high` or `memory.max` (`MemoryMin=`, `MemoryLow=`, `MemoryHigh=`, `MemoryMax=` of its unit).
  Set none of them there: [why](#the-memory-governor).

**Linux host requirements** (the daemon refuses to start if any fails):

- **Linux 6.5 or later (`SO_PEERPIDFD`):** the daemon identifies the process at the far end of a VM socket by its pidfd so it can kill a stalled VM process without PID-reuse races.
- **Page size from 4 KiB to 1 MiB:** required for 1 MiB part slabs.
- **What the memory governor needs:** Linux 6.5+ `cachestat(2)`, MGLRU enabled (`/sys/kernel/mm/lru_gen/enabled != 0`), `SwapTotal >= floor`, swap on zram alone, writable `/sys/fs/cgroup` (cgroup v2), and `CAP_DAC_OVERRIDE` (or `[memory].vm_cgroup_delegated = true` when the cgroup over the daemon and its VMs, and each VM's, is delegated to `cladefsd`'s user).
  Run `cladefsd --config /etc/cladefs/cladefs.toml --setup-host` as root (`ExecStartPre=+`) to enable MGLRU, set `lru_gen/min_ttl_ms=1000`, and provision zstd zram swap automatically.
- **No swap on a disk:** the daemon and `--setup-host` refuse a host with any swap device or file that isn't zram, an encrypted one too, or with a zram that writes back to a disk (`backing_dev`).
  What is swapped out is tenants' data decrypted, the daemon's cache and VMs' RAM: on a disk it would outlive them, and [shredding](#encryption-kms-backends-and-shredding) a tenant's keys would leave it readable.
  Turn it off yourself, as `--setup-host` turns no swap off: `swapoff DEVICE`, then remove its line in `/etc/fstab` or its systemd `.swap` unit, so that it stays off after a reboot.
- **Configuration checks at boot:**
  - At least one disk in `[[disks]]`, each locked exclusively at startup (refusing a second daemon or duplicate path), pointing to an existing directory.
  - A working part cache when `[disk].part_cache = true`: `<disk>/part-cache` on a filesystem that supports bypassing the OS page cache (`O_DIRECT` on Linux, `F_NOCACHE` on macOS).
  - Non-zero placement fencing token (`[daemon].token`, `--token`, or `CLADEFSD_TOKEN`) and `[daemon].vm_socket`.
  - Valid bucket URL, KMS configuration matching the bucket's pinned KMS, and a bucket at a [storage version](#frozen-formats-and-storage-version-ratchets) this build writes, or, under `[bucket] ratchet = "latest"`, one it can raise.
  - Cell directories this build names, on every managed disk: one `<cell>.<copy>` for each copy of a cell.
    A directory of storage version 13's builds (`<cell>` alone, or a hand-over's leftover `.staging-*` or `.handover-*`) is named and refused: see [Converting a bucket of storage version 13](#converting-a-bucket-of-storage-version-13).

**Recommended host and guest kernels for KVM and `userfaultfd`** (not enforced at daemon startup; board 19694):

- **Host kernel:** run a build carrying upstream commits `88b23a2e8286` (nested async-PF `KVM_REQ_EVENT`), `35f7ecd55ce7`, `3afb19d68cc5`, and `4eee9c389b07` (`userfaultfd` unregister VMA locking and waiter wakeups) — for example Ubuntu `7.0.0-56-generic` or later, mainline `7.4+`, or `6.12.y`/`6.18.y` from November 2026 onward.
- **Guest kernel and KVM async PF:** pair that with guest kernel `6.18.65+` (carrying `81d99abe2bd8`, preventing NMI `#PF` from consuming async-PF flags) and keep KVM PV async PF enabled in guests.
  Do **not** pass `no-kvmapf`: host KVM still dispatches `async_pf_execute` kworkers via `KVM_REQ_APF_HALT`, while disabling guest PV async PF degrades 1–2 vCPU p99 interactive latency by 9–18× at 20 ms bucket-fetch latency (4–6× at 50 µs zram/cache latency) and slows 8-thread cold page-in by 12–69% across 50 µs, 1 ms, and 20 ms fault tiers on 1–4 vCPUs (20–47% at 20 ms, up to 59% at 1 ms, up to 69% at 50 µs).

Run `cladefsd --doctor --daemon <cladefsd-pid> --vm <firecracker-pid|cgroup-path>` as `cladefsd`'s service user, with its capabilities (or as root), to verify that a live VM is placed as [shared reclaim](#the-memory-governor) needs it: in its own cgroup v2 leaf (not `/`, `cladefsd`'s cgroup or one over it) with `+memory`, observable `memory.pressure` (PSI) and non-zero effective `memory.swap.max`.
It also checks that the `memory.reclaim` of the VM's cgroup and of the lowest one over the daemon and the VM are writable, and names both.
Without `--daemon` it takes the doctor's own cgroup, your shell's, for the daemon's.

## Disk import host dependencies

- **ext4 (`ImportImage` with `IMPORT_FILESYSTEM_EXT4` / `cladefsctl import --fs ext4`):** builds the filesystem by streaming the image's tree as a tar into `mke2fs -d -`.
  Requires **e2fsprogs 1.47.1 or later** and **libarchive** (`libarchive.so.13`, Debian/Ubuntu `libarchive13t64`, which `e2fsprogs` only suggests).
  Ubuntu 24.04 ships 1.47.0 (too old); Debian 13 ships 1.47.2.
  Before an ext4 import, `cladefsd` checks `mke2fs` on `PATH` (then `/usr/local/sbin`, `/usr/local/bin`, `/usr/sbin`, `/sbin`, `/usr/bin` and `/bin`) and refuses with `ENOTSUP` naming what is missing.
- **Raw sparse disk image (`IMPORT_FILESYSTEM_RAW` / `--fs raw`):** requires no host `mkfs` tools; streams allocated extents directly via `SEEK_DATA`/`SEEK_HOLE` (regular file, non-zero page multiple `<= capacity`, `reference` empty).

### Old XFS disks

Disks were XFS until 2026-12-26.
One made before still opens, in a VM, an export, the gofer and the Mac app, and `cladefsd` logs a warning naming its cell (`... disk is an XFS ...`).
Nothing tests XFS any more, and the guest kernel no longer has the patches for files that share extents: under DAX, a file copied with `cp --reflink`, or its copy, may lose or corrupt data.
Copy what matters to an ext4 disk.
Exports and the gofer don't grow an XFS after `resize`: run `xfs_growfs` in a VM.

## Access to `/dev/userfaultfd`

On Linux, DAX windows and `Mappings` memory backends handle KVM faults through `/dev/userfaultfd` (`vm.unprivileged_userfaultfd=1` does not suffice: only the device is used).
Grant access to the `kvm` group:

```sh
echo 'KERNEL=="userfaultfd", GROUP="kvm", MODE="0660"' |
    sudo tee /etc/udev/rules.d/99-userfaultfd.rules
sudo udevadm control --reload && sudo udevadm trigger --name-match=userfaultfd
```

Both `cladefsd` and any host process loading `libsqlite_cladefs_ext.so` need read/write access to `/dev/userfaultfd`.

## A fixed host, under systemd

A **fixed host** is a machine of its own, such as a test host, a build worker or a developer's machine.
Everything above about losing a host holds for it too, whenever its `cladefsd` ends without a clean drain: a crash, a `SIGKILL`, a power loss.
Its disk keeps the part cache from one daemon to the next, and nothing else.

`cladefsd` expects a supervisor because a panic under a lock shared beyond one cell aborts the daemon.
When systemd restarts `cladefsd`, the VM manager must place the cells again and start new VMs from them.
The [reference unit](examples/cladefsd.service) configures the following settings.

- **`Restart=always`, `RestartSec=2`:** a restart (crash or clean exit) disconnects every VM on the host, causing them to exit 158 (`CladefsdLost`) or 160 (`MemoryBackendLost`).
- **`RuntimeDirectory=cladefsd`:** holds the VM, control, and tenant sockets, removed automatically when the daemon stops so a restarted daemon never collides with stale sockets.
- **`LimitNOFILE=1048576`:** `cladefsd` raises its soft limit to this hard limit and serves at most three-quarters of it divided by a cell's worst-case open files (212 by default: its segments, sealed and open extents, open/full segments, flushes, sockets, and VM pidfd) — 3,709 connections at 1,048,576, 195 at the floor; under 55,296 `--doctor` warns.
- **`KillSignal=SIGTERM`, `TimeoutStopSec=90`:** kept above `[daemon].drain_secs = 60` so systemd never sends `SIGKILL` before a clean drain finishes uploading cells.
- **No `MemoryLow` or `MemoryMax` (nor `MemoryMin`, `MemoryHigh`)**, on the service or on a slice of its own: they set the daemon's memory apart from its VMs', and the kernel then takes hot memory from one side while the other's lies cold ([why](#the-memory-governor)).
  The governor bounds the daemon's memory itself, and keeps `[memory].floor`; `--doctor` warns of any of the four.
  To cap the daemon's caches, set `[memory].bytes`.
- **`OOMScoreAdjust=-900`:** instructs the kernel OOM killer to take individual VMs before the daemon.
- **Capabilities (`CAP_CHOWN`, `CAP_FOWNER`, `CAP_KILL`, `CAP_DAC_OVERRIDE` — and no others):** `CAP_CHOWN` + `CAP_FOWNER` let `Grant` give a tenant's socket to its jails' uid/gid; `CAP_KILL` lets the daemon verify it can signal jailed VM processes (`Peer::connected`); `CAP_DAC_OVERRIDE` lets the memory governor write the `memory.reclaim` of the lowest cgroup over the daemon and its VMs, and of each VM's, which root owns.
  To drop `CAP_DAC_OVERRIDE`, give `User=cladefsd` those files (`chown cladefsd <cgroup>/memory.reclaim`: the one over them at each boot, before the daemon starts, and each VM's as its cgroup is made) and set `[memory].vm_cgroup_delegated = true`.
  Which cgroup is the lowest goes by the VMs connected at the time: with the daemon in `/cladefs/daemon` and VMs in `/cladefs/vms/<vm>` it is always `/cladefs`, while with VMs in `/cladefs/vms/<vm>` and in `/other/<vm>` it is `/cladefs` or the root.
  So have every VM's cgroup branch off from the daemon's at the same cgroup, as in the first case, or delegate each cgroup it can be.
- **`SupplementaryGroups=kvm`, `LoadCredential`, `EnvironmentFile`:** `kvm` grants `/dev/userfaultfd`; pass the bucket KMS master key via `LoadCredential=master-key:...` + `CLADEFS_MASTER_KEY_FILE=%d/master-key`; keep cloud credentials and optional `CLADEFSD_TOKEN` in a root-owned `0600` `EnvironmentFile`.
- **Sandboxing:** `NoNewPrivileges=yes`, `ProtectSystem=strict` (with `ReadWritePaths` covering disk roots, state, runtime, and `/sys/fs/cgroup`), `ProtectHome=yes`, `PrivateTmp=yes`, `RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK`.
  Do **not** attach a seccomp filter or AppArmor profile: blocking an infrequent syscall kills the daemon and every VM on the host.
  On hosts enabling `[fuse].mountpoint` as a non-root user, drop `NoNewPrivileges` so `fusermount3`'s setuid works.

---

# Part II: Resource Governance, Storage & Security

## The daemon's memory

DAX moves guests' file pages out of guest RAM into `cladefsd`'s shared physical memory arenas (1 MiB part slabs, one shared memory arena per tenant plus the default arena for public bases).

### The memory governor

One governor sizes every cache of the daemon's, on every host; nothing turns it off:

- **Headroom and floor:** the governor uses available host/cgroup memory minus `[memory].headroom` (default `max(limit / 16, 1 GiB)`, capped at `limit / 2`), and never shrinks below the shared working-set floor `[memory].floor`, by default an eighth of `limit` (8 GiB on a 64 GiB host), or the ceiling if less.
  `limit` is the host's memory, or the least `memory.max` over the daemon if less; the memory the daemon may have is that, or its ceiling if less.
  A `[memory].floor` over it is refused.
- **Ceiling:** `[memory].bytes`, in whole MiB, is the most the caches may hold, however much memory is free (default: all of the host's); under it the governor works as without it, and finds the host full and reclaims cold memory as early, unless the ceiling is under the floor.
  A daemon with a ceiling under an eighth of `limit` keeps all of it however short the host runs, unless `[memory].floor` is set lower.
  At the ceiling, a page-in that can evict nothing fails (`ENOMEM`), as past a control API limit, since no memory would come to wait for; under it, a page-in waits for the host's.
- **The daemon's work is scaled to the memory it may have** : uploads to `[bucket].upload_memory`, by default a 32nd of it (512 MiB to 4 GiB, but no more than all of it, and 64 MiB at least), its cells' dirty pages to a fifth (8 MiB at least), and its tenants' bytes in flight to a quarter of what the governor allows (a 64 MiB payload at least).
- **Pressure response:** on a soft `MemAvailable` dip without kernel PSI pressure, the governor sheds derived caches, spare slabs, and idle (unmapped) extents and stops growing without evicting actively mapped DAX extents.
  It shrinks mapped extents at once past the ceiling, and otherwise gradually, only under own-cgroup limits, real Linux PSI pressure, or emergency shortage (`< headroom / 4`), backing off above emergency if refault thrashing is detected.
- **Shared reclaim:** as the host runs short, the governor has the kernel swap cold memory out to zram, the daemon's cache or its VMs' own RAM, whichever is the coldest.
  Only the kernel sees both used: VMs use the cache's pages directly, without the daemon.
  - **When:** the host's own `MemAvailable` is under `headroom` (plus what the daemon lacks while it holds less than 1.25 × its floor), and swap has room above its reserve (`max(SwapTotal / 8, 256 MiB)`).
    It stops 128 MiB past that, as a host found full refuses VMs until it is back there.
  - **From where:** by the `memory.reclaim` (`swappiness=max`) of two kinds of cgroup, side by side.
    The lowest cgroup over the daemon and every connected VM is asked for a sample of 16 MiB, the coldest memory of them all, which shows whose that is.
    Each VM's own cgroup is asked for its portion of the rest, by what the VM gave of the last sample.
    If most of a sample was the daemon's, such as a cache that VMs no longer use, its portion of the rest is asked of the first cgroup again.
    The kernel takes a fraction of a second over a sample, and many seconds on a host with its CPUs busy, during which it goes on by the last one.
    A VM in a cgroup the daemon can't see, as when the daemon runs in a cgroup namespace of its own, stops it for all of them, as an error.
    With the daemon in `system.slice` and the VMs elsewhere the cgroup over them is the root, so some cold memory of the host's other services is swapped out too.
    To keep them out of it, put the daemon's slice and the VMs' in one parent slice of their own; to keep one service's memory in place, set `MemorySwapMax=0` on it, but never on the daemon.
  - **How much:** at most the shortage, 512 MiB a second, and an eighth of each VM's resident memory (64 MiB at most), counting only VMs in a cgroup of their own that don't stall on memory (PSI `some avg10 < 1%`, `full avg10 == 0`).
    Put nothing but the VM in its cgroup: whatever else stalls there counts as the VM stalling.
    If every VM stalls, nothing is reclaimed so.
  - **When what was taken is used again:** if more than half of what a VM gave is back in memory by the next time, a second or more later, it was in use, and the VM isn't asked for 2 s, twice as long each time in a row, up to 32 s.
    So too one that gave less than it was asked for, and the daemon.
    Nobody is asked for more in its place.
    A full host with nothing cold left still moves some memory out to zram and back, mostly the samples: some 10 MiB/s on a host of 12 GiB (`cladefsd_vm_reclaim_bytes_total`).
  - The cache doesn't grow for 5 s after a reclaim.
- **Cold cache is evicted for good:** while the host is under memory pressure or has less than twice `headroom` available, the governor evicts every 5 s the cache's parts (1 MiB each) at least half swapped out, 512 MiB at most a time, never while the cache thrashes.
  Their data is in the part cache or the bucket, so keeping them in zram would only cost memory.
- **Set no `memory.min`, `memory.low`, `memory.high` or `memory.max` on the daemon's cgroup:** each splits what must be weighed together.
  Measured with four VMs beside a cache they used (Linux 6.18): asked of all together, the kernel took only cold memory (over 99%), whichever side was cold.
  With the cache cold and the VMs' RAM hot, protecting the daemon with `memory.low` made everything taken hot RAM, and so did asking each VM's cgroup alone, as cladefs did before.
  With the cache hot and the VMs' RAM cold, limiting the daemon with `memory.max` made everything taken hot cache, and a pass over it in a guest went from 5.5 ms to 42 s.
- **Linux private DAX reclaim target:** `[memory].disk_private_bytes` (default `2 GiB`; `0` reclaims eagerly after every commit) sets a target for clean private pages under host or VM-cgroup memory pressure.
  Private memory can exceed it.

### Runtime tenant controls

- `SetMemoryLimit` / `SetMemoryWeight` bound and weight each tenant's arena and the total cache at runtime.
  Past a tenant's limit, the daemon evicts that tenant's least-recently-used clean pages; past the total limit, any tenant's.
  If nothing can be evicted, allocations fail with `ENOMEM` (an I/O error in the guest) and the daemon continues running.
- `ShrinkMemory` evicts pages down to a target immediately.
- Under cgroup v2, arena `memfd`s are shmem charged to the cgroup of the process that first faults each page — `cladefsd`.
  Give `cladefsd` its own cgroup, and limit individual tenants through the control API rather than cgroups.
  Set no `memory.max` there ([why](#the-memory-governor)); beside its caches, the daemon holds its heap (`cladefsd_process_anon_budget_bytes`: its uploads' memory, framings, fetches, open-cell metadata and connection buffers).

## The host's disk and JBOD pool

Every filesystem holding cell directories or part-cache shards is governed (never relying on the OS page cache — data files use `O_DIRECT` on Linux / `F_NOCACHE` on macOS, buffered through `local_cell::pages` under the daemon's memory budget).

### What is on a disk

Each `[[disks]].path` holds two things:

| Directory | What it is | At the next start |
|---|---|---|
| `part-cache/` | Copies of the bucket's objects, each checked as it is read | Used again |
| `boot-<BOOT ID>/` | One daemon's **boot directory**: the files of its cells (`cells/`), and what it holds as a backup peer (`peer-wal/`) | Deleted |

- **Each start makes a boot directory of its own,** empty, named by the daemon's new boot ID.
  The daemon serves from it at once, and deletes those of earlier daemons in the background.
  Until they are gone they count against the disk's `cap`.
  One that can't be deleted yet is tried again, and logged.
- **A cell's files mean nothing without the daemon that wrote them.**
  Only its memory says what is where in them, so they can't be moved, copied or read by any other.
  Nothing waits for them to be synced to the disk.
- **One daemon at a time has a disk,** which it locks.
- `[disk].part_cache_dirs` puts the part cache elsewhere.
  Uploaded segments can't be moved into a cache on another mount: they are written a second time, from memory.

### Disk governor and JBOD (`[[disks]]`)

Declare each independent NVMe filesystem as a `[[disks]]` entry (no RAID0 required).
The disk governor samples each filesystem every 100 ms (`fstatvfs`) and immediately on any refused write:

- **Allowance:** `cells + cache + free - headroom - unlanded`, bounded by any configured `cap`.
- **Headroom:** `[disk].headroom` or per-disk `[[disks]].headroom` (bytes or `"N%"`; default on Linux is `max(5%, 4 GiB)` capped at 50%; on macOS `min(8 GiB, 50%)`).
- **Caps:** `[[disks]].cap` caps total cladefs footprint + part cache on that disk.
  If only global `[disk].cap` is set, it is apportioned across disks proportionally to each disk's effective capacity.
- **Part-cache shards (`[disk].part_cache = true`):** keeps one `<path>/part-cache/` shard per managed disk, capped by `[disk].cache_cap` / `[[disks]].cache_cap`.
  Cells always take priority: the part cache uses spare allowance and evicts LRU immediately when cells need space.
  Having a part-cache shard on every JBOD disk lets the daemon move acknowledged cell segments into the part cache by zero-copy `rename(2)` without `EXDEV`.
  Bucket fetches distribute across healthy shards by weighted rendezvous hashing proportional to effective capacity (`min(fs_size, cap)`).
- **Per-disk dirty budget:** `[[disks]].dirty_budget` (or `[disk].dirty_budget`) caps dirty `PageCache` pages on that disk's dedicated flusher thread.
- **Placement modes and health:** `placement` is `read_write` (new cells + writes + part-cache fills), `drain` (no new cells; existing cells and fills continue), or `read_only` (writes and fills refused with `ENOSPC`; reads continue).
  Runtime health (`online` / `suspect` / `offline` / `returning`) tracks consecutive I/O failures and automatically isolates failing drives without stalling healthy ones.
- **A disk that fails at boot:** of several `[[disks]]`, one that fails with `EIO` as `cladefsd` opens it, or that is read-only then, as ext4 leaves a disk whose journal it aborted, doesn't keep `cladefsd` from starting: the others serve.
  It is `offline` in `cladefsctl disks`, counted by the metric `cladefsd_disks_offline_at_boot`, and named with its error in the log.
  No cell or backup is placed on it, and no cell is missed for it, as each daemon takes its cells from the bucket.
  Repair or remount it, then restart `cladefsd`.
  A disk that fails later in the boot, once `cladefsd` opened it, can still end the boot; the next one finds it read-only.
  A `path` that doesn't exist and can't be made for a read-only file system above it is refused, as configured wrong, but an empty mount point there counts as a disk that failed.
- **Runtime control:** inspect with `cladefsctl disks` (`ListDisks`) and adjust caps, headroom, dirty budget, or placement live with `cladefsctl set-disk ID ...` (`SetDiskGovernance`).
- **Ephemeral cells:** `[disk].ephemeral_journal` turns them on.
  It names a directory, in which nothing is kept any more.

### Footprint accounting, write admission, and tenant limits

- **Accounting:** each file in a cell directory is counted by its length rounded up to 4 KiB (once, regardless of hard links; punched holes on ephemeral cells use allocated blocks), counted as the cell page cache accepts writes.
  No periodic directory walk is done.
- **Reserves & admission:** before accepting a write, a cell admits both the write and the reserve its own background work (commits, logs, framing copies) may still add so commits and framing never fail with `ENOSPC`.
  For a bucket-backed cell, reserve is 1× its unframed bytes plus 2× its open extents, up to 256 KiB for what its log records hold and 64 KiB per open cell — so data weighs 4× until committed, 2× until framed, and 1× until uploaded.
  An ephemeral cell frames in place: it reserves 1× its open extents and 1/16 of its unframed bytes.
  Commits and frees proceed even when a disk is full so data can finish uploading and free space.
- **Pressure and tenant bounds:** within `headroom` of the allowance, the disk enters pressure: uploaders close and upload open segments immediately, each tenant's writes are bounded to its weighted share (`SetDiskWeight`, default 1), and commits of a tenant past its share wait for its uploads.
  Past the allowance (or past a tenant's hard `SetDiskLimit`), writes fail with `ENOSPC` (seen by the guest as a full disk) while the daemon and all cells continue running.
  Size tenant disk limits for the backlog a slow or unreachable bucket may build up, plus each active cell's open segment and reserve.
  Do **not** use filesystem directory quotas: they refuse background framing/flush writes rather than admitting guest writes up front.

### A disk that fails for a while

A host's disk that refuses writes, full (`ENOSPC`) or failing (`EIO`), ends nothing that works again once it does: no cell needs opening again, nor `cladefsd` a restart.

- **Commits already answered** are tried again until the disk takes them, for as long as the VM has the disk.
  A guest's next commits wait meanwhile.
  Once it is gone, or hung up the disk, those the cell has yet to take are dropped if refused, as in a crash of the host.
  Another VM's, on a disk that works, don't, though they may go one at a time if what waits takes up the memory for commits.
- **Opening a cell** that is closing on such a disk fails with the disk's error (`ENOSPC`, `EIO`) until its last commits are made.
- **Making a version** of a cell with a commit half made on such a disk fails with `EBUSY` until that commit is made.
- **Uploads** go on once the disk does.
  A disk failing with `EIO` for more than about a second has what waits for an upload (`SyncCell`, a drain, a commit past its lag) fail with `EIO`; ask again once it works.
  One that fails only the reads of what is to be uploaded has them fail after a minute or more, each time it fails one again, and `cladefsd` logs `reading upload body for` with the object's key.
  It goes on trying for as long as it has the cell, whether or not a VM does, and the bucket acknowledges no commit from the one that can't be read on.
  If the disk never answers, `DropCell` gives the cell up, and a drain does at its deadline: it then goes on from what the bucket has, as after the loss of its host.
  On a full disk they wait, as uploads are what makes room.
  A disk that refuses the record of an upload alone holds nothing up at first; past 1024 segments uploaded and not recorded so, uploads wait for it.

## Multi-node buckets, placements, and fencing tokens

A bucket-backed cell keeps its uploaded state in an object-storage bucket (`[bucket].url`).
The standalone daemon requires a bucket URL and a non-zero placement fencing token (`[daemon].token`, `--token`, or `CLADEFSD_TOKEN`).
For local development or tests, use `file:///DIR` (persists across restarts and is shared with `cladefsctl` / `cladefs-gc`) or `memory:///NAME` (process-local; acknowledged segments leave the cell directory and disappear when the process exits).

### Placement fencing tokens

A bucket-backed cell has **one writer at a time**, enforced by conditional writes on `<C>head` (its **taking record**):

- Every placement of a cell on a host carries a monotonic non-zero `u64` **fencing token** from the control plane (either the daemon's configured `[daemon].token`, or a per-cell token set via `PlaceCell` / `CreateCell.token` / `ForkCell.token`).
- When a host takes `<C>head` to write, the bucket check requires `token >= head.token` (`bucket_cell::head::check_takeable`):
  - If `token < head.token`, the take fails with `ESTALE` (`Error::Stale`).
  - If `token >= head.token`, the host advances `head.epoch` and writes its `token` into the head, fencing any earlier placement with a lower token so a partitioned host can never reclaim or delete the cell.
  - Because `>=` is allowed, the same placement can open its cell again after a VM restart, and be made again after a daemon restart, with the same token; moving a cell to another host requires a strictly greater token.
  - A daemon keeps its placements in memory alone.
    After it restarts, make each again with `CreateCell`.
  - For the same reason hosts must not share a token.
    Every pod of a Deployment has the same `[daemon].token`, which only places cells given none of their own: [give each placement its own](#what-the-control-plane-keeps-and-does).
- `PlaceCell` never takes a copy back to an earlier placement: with a token lower than the one this host has the cell by, it fails with `ESTALE` and changes nothing.
  A copy that no call gave a token is at the daemon's own `[daemon].token`.
  Only a new fork may start lower: `ForkCell.token` is its first placement.
- `PlaceCell` of a cell that is [still in its daemon's memory](#choosing-what-a-guest-flush-waits-for) keeps it as it is, with the commits that the bucket lacks.
  The daemon puts the new token into the cell's head, and goes on uploading.
  If another host took the cell meanwhile, what only this one had of it is gone, and the cell goes on from the bucket.
- `StatCell` reports `placement_token` (this host's placement token for the cell, whether open or closed) and `taken_token` (the token currently held by an active uploader).

### Formatting a bucket

Each bucket carries an identity (bucket `1`, the root bucket), a registry recording its KMS or master-key pin, and `metadata.json`, which holds its storage-version ratchet:

```sh
cladefsctl format-bucket s3://ROOT --region us-east-1 --kms aws-kms://us-east-1   # prints 1
cladefsctl buckets s3://ROOT       # prints registry version and bucket entry
```

- `format-bucket` initializes an unformatted bucket as root bucket `1` (recording identity, registry, KMS/master-key pin, and initial `metadata.json`).
- Non-retryable bucket errors (rejected credentials, invalid key) fail immediately with `EACCES` or `EIO`.

### GCS buckets (gRPC)

`gs://` buckets use Cloud Storage's gRPC API for both regional and zonal buckets:

- Credentials follow `object_store` conventions (`GOOGLE_APPLICATION_CREDENTIALS`, `GOOGLE_SERVICE_ACCOUNT`, GCE metadata server; scope `devstorage.read_write`).
- The daemon queries `storage.buckets.get` once to detect zonal buckets; if the credential only has object permissions, set `GOOGLE_ZONAL=true` or `false`.
- On zonal buckets, objects are staged under `.cladefs-staging/` at the bucket root and moved into place (`storage.objects.move`).
  Configure a bucket lifecycle rule deleting `.cladefs-staging/` objects older than 1 day to clean up objects left behind by crashed hosts.
- `GOOGLE_BASE_URL` overrides the API endpoint (default `https://storage.googleapis.com`; supports `http://HOST:PORT` for emulators).

## Durability and Peer WAL

### Choosing what a guest flush waits for

Set `fsync` on `CreateCell` or `ForkCell`.
The CLI accepts `--fsync ordered` or `--fsync wal` on `create` and `take`.
Check the effective policy in `cladefsctl stat --json TENANT/CELL`.
An existing Wal cell retains its recorded policy when reopened.

| Policy | When the daemon can reply | Recovery |
|---|---|---|
| `FSYNC_LEVEL_ORDERED` (default) | Once the daemon has captured the changes in order. On Linux the block device flush can still be queued. | A crash of the daemon, or the loss of its host, loses all that were not uploaded. |
| `FSYNC_LEVEL_WAL` | Once the commit is replicated to one backup peer's process-scoped local NVMe (`Record::wal_peer`) — or uploaded to object storage if no backup peer is available. | Survives the crash or loss of either host with zero StatefulSets or persistent disks, but not of both before the upload. Controlled backup shutdown hands off `B1 -> B2` with zero `fsync` pause. |

Ephemeral cells accept only Ordered and never upload their changes.
A resize, a version that a guest's VM process makes, and the `fsync` of a [FUSE disk file](#host-and-remote-storage-interfaces) are answered on the same condition as the cell's guest's `fsync`.
No level promises that a commit outlives its daemon on the host's own disk.

**Uploaded** means the bucket has acknowledged the commit.
**A cell closes once the bucket has all of it.**
When its VM goes, the daemon keeps the cell open, goes on uploading it, and closes it only then, deleting its files.
A VM that opens the cell before that attaches to it as it is, and waits for no upload.
One that opens it later starts from the bucket, with what the part cache has of it.
So a bucket that can't be reached keeps the cells of stopped VMs in the daemon's memory until it is back.
A cell that failed, as when its memory and its disk no longer agree, is attached to by nobody: the daemon uploads what it had committed before that, closes it, and a VM then opens it from the bucket.
A cell that another host took since is never taken back to upload it.
A cell quiesced for a hand-over (`QuiesceCellHandover`) goes with the hand-over: its host goes on uploading it only if it is still there, neither moved nor opened, 5 minutes after it was quiesced or its hand-over given up, or once the host drains.
A Wal cell's backup peer uploads what it holds of one a minute after its writer closed.
Past either upload, a plan with the old `writer_epoch` is refused (`ESTALE`): have the VM go on at the source, and quiesce again.
The `F_DISK` driver sends dirty runs without the upload flag.
Guest `fsync`, `sync`, `syncfs` and unmount cannot substitute for `SyncCell` (`cladefsctl sync TENANT/CELL`).
That RPC waits for existing cell commits.
Before moving a snapshot, pause and capture the VM, then sync each persistent cell as described [below](#snapshotting-and-restoring-across-hosts).

### Distributed Peer WAL (`FSYNC_LEVEL_WAL`) placement and recovery

`FSYNC_LEVEL_WAL` removes object-storage writes from the fast `fsync` commit path without requiring Kubernetes StatefulSets, EBS/PD volumes, or any external consensus cluster (see [docs/design/peer-wal.md](design/peer-wal.md)).
Compute nodes run purely on stateless ephemeral local NVMe over the existing mTLS peer network:

- **Process-scoped backup scratch:** on every startup, `cladefsd` mints a fresh random [boot ID](glossary.md), its Peer WAL incarnation (`GetStatsResponse.wal_id`, as a UUID) and keeps replicas in its own [boot directory](#what-is-on-a-disk), which no later daemon reads.
  Backup replicas are written with `O_DIRECT` (no `fdatasync`), keeping the simplicity of RAM with the capacity of local NVMe and no persisted on-disk replica format.
  A host needs `[peers].address` to create, take or fork a cell at this level (`ENOTSUP` otherwise).
  An ephemeral cell can't use it (`EINVAL`).
- **Failure-domain placement (`[peers].zone`):** configure each host's availability zone or rack under `[peers]`, and give every peer's `zone` in `SetScopedPeers`, so that writers prefer a backup peer in a different zone.
  `cladefsctl set-peers` and `[peers].peers` give no zone, so writers can't prefer among the peers they name.
  Two pods on one node are one failure domain, whatever their zones: [run one a node](#the-reference-deployment).

```toml
[[disks]]
id = "nvme0"
path = "/var/lib/cladefsd/nvme0"  # ordinary ephemeral local NVMe holding cells/ and peer-wal/
cap = "200GiB"
headroom = "16GiB"

[peers]
zone = "us-east-1a"               # optional failure-domain hint for cross-AZ backup selection
```

- **Controlled shutdown (`SIGTERM`) has zero `fsync` pause:** when a backup peer `B1` receives `SIGTERM`, it marks itself draining and pushes a `DrainRequested` signal on all active `PeerWalStream`s before stopping its peer gRPC server.
  Each writer performs a make-before-break handoff to a healthy peer `B2` (attaching `B2`, waiting for `B1`'s segments to upload, atomically swapping `<C>head.wal_peer` from `B1` to `B2`, and dropping `B1`), while `B1` also self-drains any orphaned replicas from crashed writers to object storage before exiting cleanly.
- **Uncontrolled single-node loss:**
  - If the **writer** crashes, the replacement host reads `<C>head.wal_peer`, verifies `B1`'s incarnation via `PeerWalCheck`, takes `<C>head`, fences and streams the replicated tail from `B1` via `PeerWalFenceAndRead`, verifies all MACs, applies the tail to the cell as it opens it from the bucket, uploads it, clears `wal_peer`, and drops `B1`.
    A `cladefsd` that restarted does the same for its own cells: it has nothing of them any more.
    A host that got the cell by a hand-over has all of it, and needs no `B1`.
  - If the **backup peer** crashes while the writer is alive, the writer transparently falls back to object storage for in-flight commits, drains its tail, clears the dead peer, and attaches a fresh backup peer `B2`.

A backup peer holds at most 1 GiB of a cell that object storage lacks.
A replacement host reads it a record at a time.
A cell that commits faster than its bucket takes its uploads slows to the bucket's speed once that far ahead.
What a peer holds counts against its disk's `cap`, but never takes the disk's `headroom`, which is left to the peer's own cells.
It does make the tenants' weighted shares smaller while the disk is under pressure, so that a tenant past its share is refused writes sooner.
A writer whose peer has no more room than that waits for object storage instead, its `fsync`s slower but none failing, until it finds a peer with room: to keep them fast through a slow or unreachable bucket, give a disk room for 1 GiB for each cell that may be that far behind at once.

#### Permanent double-node loss (`declare-wal-lost`)

If **both** the writer and its backup peer are permanently lost simultaneously before the tail reached object storage, takeover safely refuses with `FAILED_PRECONDITION` (`WalHeld` when the peer is unreachable, or `WalRestarted` when it restarted with a fresh incarnation) naming the lost backup peer's incarnation UUID.

**Irreversible across all tenants.**
Confirm that both the writer and the named backup incarnation are permanently dead and fenced before declaring loss.
The writer counts for as long as the daemon that had the cell runs, as does one that the cell moved to: it has every commit, and uploads them itself once it reaches the bucket.
Once that daemon has ended, the commits that neither the bucket nor the backup peer has are gone: what is left of the cell on its host's disk can't be read.
So a crash of both daemons at about the same time loses them, even if neither host lost its disk.
Restrict writes and deletes under `lost-wal-volumes/` to the recovery operator via bucket IAM and exclude it from lifecycle expiry.

```sh
cladefsctl declare-wal-lost "$ROOT_BUCKET_URL" "$WAL_INC_UUID" "simultaneous writer + backup loss"
```

The command creates one immutable JSON object at `lost-wal-volumes/<uuid>` in the formatted root bucket.
Its first timestamp and optional reason (up to 512 bytes) survive retries.
When another host takes an affected cell, the daemon warns, clears `wal_peer` in the conditional head write, and recovers from the latest uploaded object-storage state.

- **Per-cell disaster recovery (`--force-drop-wal`):** for a single cell whose writer and backup incarnation are confirmed permanently lost, you may alternatively take the cell with a higher fencing token:
  ```sh
  cladefsctl take --force-drop-wal CAPACITY TENANT/CELL TOKEN
  ```
  This explicitly drops the unrecoverable tail and resumes from the latest uploaded state.

## Encryption, KMS backends, and shredding

Every cell is always encrypted at rest (in the bucket, cell directories, and part cache) under a cell DEK wrapped by its cell KEK, wrapped by its tenant KEK.
`cladefsd` takes its KMS from `[kms].url`, or from a bucket KMS master key (`[kms].master_key_file`, `CLADEFS_MASTER_KEY`, or `CLADEFS_MASTER_KEY_FILE`).
With neither, it uses the external KMS the bucket's registry pins, if the [trust allowlists](#kms-trust-allowlists) let it, and otherwise refuses to start.
It also refuses to start if the configuration contradicts the bucket's pinned `kms` / `master_key_id` recorded at `format-bucket` time.
A tenant with no KEK in the KMS gets no cell (`EACCES`).

### KMS backends

- **Bucket KMS (default when `[kms].url` is unset):** supply a 32-byte master key via `[kms].master_key_file` / `CLADEFS_MASTER_KEY_FILE` (32 raw bytes or 64 hex chars, e.g. from `openssl rand -hex 32`) or `CLADEFS_MASTER_KEY`.
  Each tenant's KEK is created on first use and stored wrapped in the bucket at `tenants/<tenant>/kek`.
  Every process opening cells (`cladefsd`, and `cladefs-gc --rotate-master-key`) must share the master key.
  Not BYOK — tenants holding their own keys use an external KMS below.
  - **Rotating the master key:** supply `NEW,OLD` (comma- or newline-separated, newest first: first wraps, any unwraps) to every host, run `cladefs-gc URL --rotate-master-key` (rewraps every tenant KEK under `NEW` and updates `master_key_id` in the registry), then drop `OLD` from every host.
- **OpenBao Transit:** `[kms].url = "openbao://HOST[:PORT]/MOUNT?key=cladefs-tenant-{tenant}"` (`openbaos://` for TLS; `&ca=FILE`, `&namespace=NS`, `&keys=FILE`).
  `{tenant}` expands to the tenant ID in Crockford base 32.
  Token comes from `CLADEFS_KMS_OPENBAO_TOKEN`, `CLADEFS_KMS_OPENBAO_TOKEN_FILE`, or `[kms].openbao_token_file` (re-read automatically on auth refusal when OpenBao Agent renews it).
  Grant `update` on `MOUNT/encrypt/*` and `MOUNT/decrypt/*`, `read` on `MOUNT/keys/*` and on `auth/token/lookup-self` — never `create`.
- **AWS KMS:** `[kms].url = "aws-kms://REGION?key=alias/cladefs-tenant-{tenant}"` (`&keys=FILE` with `TENANT KEY_ARN` lines for BYOK; `&endpoint=URL` for VPC endpoints or `local-kms`).
  Uses the standard AWS credential chain; requires `kms:Encrypt` and `kms:Decrypt` only.
  Every call carries encryption context `cladefs-tenant=<tenant base32>` for key-policy binding.
  Key rotation is transparent.
- **Google Cloud KMS:** `[kms].url = "gcp-kms://projects/P/locations/L/keyRings/R?key=cladefs-tenant-{tenant}"` (symmetric `ENCRYPT_DECRYPT`, tenant bound as AAD; `&keys=FILE` for BYOK).
  Uses Application Default Credentials (`CLADEFS_KMS_GCP_TOKEN` for development); grant `roles/cloudkms.cryptoKeyEncrypterDecrypter` per tenant key.
  Keep old key versions enabled across rotations so existing cells continue to unwrap.
- **Azure Key Vault:** `[kms].url = "azure-kv://myvault.vault.azure.net?key=cladefs-tenant-{tenant}"` (`RSA-OAEP-256` by default; `&alg=A256KW` for Managed HSM AES keys; `&keys=FILE`; `&endpoint=` for emulators).
  Vault hosts must be `*.vault.azure.net` / `*.managedhsm.azure.net` (including sovereign clouds).
  Uses workload identity (`AZURE_FEDERATED_TOKEN_FILE`), service principal, or managed identity (`CLADEFS_KMS_AZURE_TOKEN` for development); grant `wrapKey` and `unwrapKey` (`Key Vault Crypto Service Encryption User`).
- **Local fake KMS (dev/test only):** `local:///DIR`.

### KMS trust allowlists

Because KMS URLs read from the bucket registry are treated as untrusted (`Origin::Recorded`), they cannot name host files (`keys=FILE`, `ca=FILE`), and are restricted by `[kms]` allowlists: `allowed_hosts` (OpenBao / Azure Key Vault / custom AWS endpoints; cleartext OpenBao loopback only), `allowed_gcp_projects`, `allowed_aws_accounts`, and `allow_local` (default `false`).

### Live KMS reload and shredding

- **Live reload (`cladefsctl kms reload` / `ReloadKms`):** reloads `&keys=FILE` overrides and `[kms].master_key_file` / `CLADEFS_MASTER_KEY_FILE` atomically with no restart.
  Fails cleanly on syntax errors (`EINVAL`) or if renaming an active tenant's key or dropping a master key still referenced by a KEK object or registry (`EBUSY`).
  Changing `[kms].url` or `CLADEFS_MASTER_KEY` requires a restart.
- **Shredding a cell (`cladefsctl shred-cell TENANT/CELL` / `ShredCell`):** removes all wrapped KEK generations from `<C>head`, marks it shredded and publishes the event other daemons forget the cell's keys on.
  Run it once, against one host's daemon or with `--bucket URL`: the others read the bucket's events every 20 s (`[daemon].events_poll_ms`).
- **Shredding a tenant:**
  - *External KMS:* destroy/schedule-delete the tenant's KEK in the KMS, then run `cladefsctl forget-tenant-keys TENANT` (`ForgetTenantKeys`) on every host.
  - *Bucket KMS:* run `cladefsctl shred-tenant TENANT` (`ShredTenant`) once, against one host's daemon.
    This replaces `tenants/<tenant>/kek` with a tombstone (retry if the bucket was unreachable for 30 s), forgets the tenant's keys there, and publishes the event the other daemons forget them on.
    It is refused under an external KMS (`ENOTSUP`) and for tenant 0 (`EINVAL`).
- **Effect on open cells:** forgetting or shredding halts open cells (`EACCES`) and drops their keys and cached pages (halted cells release their in-memory keys once their VM process closes).
- **Bucket versioning note:** shredding a cell (`<C>head`) or bucket-KMS tenant (`tenants/<tenant>/kek`) is only final once non-current object versions are gone.
  On versioned S3 buckets configure `NoncurrentVersionExpiration`; on GCS either disable versioning or expire non-current versions (`isLive: false` / `daysSinceNoncurrentTime`).

## Peer networking and sites

Hosts sharing a bucket can serve cached parts to one another (`GetPart`) and move cells to one another over `[peers]`:

- **`[peers].address`:** this host's `HOST:PORT` bind/advertised address.
  Omit on standalone hosts for zero listening socket / zero ingress.
- **Mutual TLS (`[peers].tls_dir`):** directory containing `ca.crt`, `peer.crt`, and `peer.key`.
  Every peer certificate must be signed by the cluster CA for SAN `cladefs-peer`.
  On a fully trusted private network, `[peers].insecure_disable_mtls = true` disables mTLS (must be set consistently on every host sharing the bucket).
- **Peer sites (`[peers].site`):** optional locality label (1–64 ASCII chars `[A-Za-z0-9._-]`, e.g. `"vultr-cdg"`, `"home-lan"`; empty = default unscoped site).
  Direct TCP peering is strictly intra-site; hosts in different sites sharing a bucket exchange data through the bucket alone.
  Update peer lists dynamically with `SetScopedPeers`, which names each peer's `site` and keeps those of the daemon's own, or with `cladefsctl set-peers`, whose addresses are all of the site of the daemon it asks.
- **`[peers].migration_idle_secs`:** seconds before an idle incoming live copy is timed out and cleaned up (default 300).

---

# Part III: Integrator Guide

This part is for whoever writes the VM manager, the control plane or a host service talking to `cladefsd`.
The VM manager is trusted; VM processes are untrusted (treat any VM process as potentially compromised).

Go clients use `go/cladefsd/v1` from the same commit as `cladefsd`, whose `NewClient` attaches the daemon's errno to returned errors (`errors.Is(err, syscall.ENOENT)`):

```sh
go get "github.com/semistrict/cladefs/go@${CLADEFS_COMMIT:?set the daemon commit}"
```

## LangSmith sandbox persistence

For a normal LangSmith sandbox, **the disk persists across stops.
Saving RAM is opt-in.**
`sandbox-host` chooses whether to save memory when it stops the VM.
It can use a bucket-backed memory cell with `ServeMemory` in either case.

| Operation | What happens to the disk and RAM |
| --- | --- |
| Run | Disk writes follow the cell's configured durability and upload in the background. Guest writes to RAM stay private to the VM process. Serving memory does not stream those writes to the bucket. |
| Stop (default) | Keep the disk. Skip the memory snapshot and discard the VM's RAM. The next start boots from the disk with fresh RAM. |
| Stop and save memory | Pause the VM, [take a persistent snapshot](#snapshotting-and-restoring-across-hosts) and keep the Firecracker state file. Wait for `SyncCell` on both disk and memory before relying on the bucket for restore. |
| Live migration (required behavior) | Resume the same running VM on a peer. Transfer live RAM directly between hosts. Migration alone must never cause a RAM upload, even after resume. Disk uploads can continue in the background. |

[Moving a host's VMs](#moving-a-hosts-vms) is the live migration row.
Its pause has no established bound.

The `cladefsd` memory governor budgets the shared pages that back guest mappings.
Private pages count against the VM process.
Allow for both when sizing a host.

With LangSmith `persistent=false`, both the sandbox's disk changes and its RAM stay local.
The `ephemeral` flag on `CreateCell` applies to one cell.
An [ephemeral cell](#ephemeral-cells) ends with its VM, so a VM that has one can't be suspended, only moved or deleted.

## Per-host VM manager setup and isolation

The VM manager is the program on the host that runs its VMs, `sandbox-host` in production.
It ends with the host, so what must outlive the host is the [control plane's to keep](#what-the-control-plane-keeps-and-does).

1. Start `cladefsd --config /etc/cladefs/cladefs.toml` with `[[disks]]` and `[daemon].control_socket`.
   Keep the control socket out of all jails — it is mode `0600`, owned by `cladefsd`'s user (run the VM manager as that user or root).
2. For each tenant, call `Grant(tenant, uid, gid)`.
   `cladefsd` automatically scopes the tenant across its managed `[[disks]]` pool and returns a per-tenant VM socket path.
3. Bind-mount **only that tenant's socket** into the tenant's jails.
   Never mount `[daemon].vm_socket` (the default VM socket) into a jail: it can open any cell by ID.
4. Run jails with Firecracker's `jailer` under a uid other than `cladefsd`'s.
   The default VM socket is mode `0600` owned by `cladefsd`, providing defense in depth against misconfigured bind-mounts.
5. Start Firecracker with `--enable-pci` on both x86-64 and aarch64: extent devices attach over virtio-PCI alone (MMIO is refused).

**Addressing cells:** callers never pass host paths.
Control RPCs take `(tenant, cell)`.
On the VM socket (`OPEN`), Firecracker passes `"TENANT/CELL"` in Crockford base 32 to open an existing cell, or `"TENANT/0"` / `"0/0"` to let the daemon create/fork a new cell on the best managed disk.
On a granted tenant's socket, `"0/0"` belongs to that tenant and any other tenant's cell is refused with `EACCES`.
Raw host paths are refused with `EINVAL`.

**Restarts:** grants do not survive a `cladefsd` restart, and a new host has none.
After any restart, call `Grant` again for each tenant and bind-mount the new socket.

## Booting a VM: memory cell, extent-device streams, and DAX pmem windows

For this Linux Firecracker configuration, serve guest RAM as a **memory cell** (`CELL_KIND_MEMORY`) through Firecracker's `Mappings` memory backend: cached pages are mapped private and shared across every VM restored from the same snapshot on the host, with copy-on-write on first guest store.
Pages are 4 KiB (`machine-config`'s `huge_pages` other than `None` is refused).

### 1. Memory cell (`Mappings` memory backend)

Before `InstanceStart`:

1. Create a memory cell sized to the VM's RAM (`mem_size_mib << 20` bytes):
   ```text
   CreateCell(tenant, capacity = mem_size_mib << 20, kind = CELL_KIND_MEMORY, ephemeral = false)
   ```
   Set `ephemeral = true` for a VM whose RAM is never to be saved ([ephemeral cells](#ephemeral-cells)).
   Memory cells outlive VMs: call `DeleteCell` once the VM is gone and nothing restores from it.
2. Serve the memory cell on a per-VM Unix socket reachable from the jail:
   ```text
   ServeMemory(tenant, cell, socket = "<vm-mem.sock>", uid = <jail_uid>, gid = <jail_gid>)
   ```
   `socket` must not already exist (`EEXIST`); `cladefsd` unlinks it once Firecracker connects (or when `connect_deadline_ms` elapses).
   Non-default tenants require an active `Grant`.
3. Configure Firecracker's memory backend via `PUT /memory-backend`:
   ```json
   { "backend_type": "Mappings", "backend_path": "<vm-mem.sock>" }
   ```

### 2. Extent devices: vsock `stream` per device

The guest driver uses a virtio-vsock stream for requests such as `INFO`, discard (`UNMAP`) and dirty commits.
When the driver negotiates `F_COMMIT_VQ`, Firecracker attaches queue 0 directly to the daemon's memory backend for dirty commits that fit.
The stream is still required.
Disk reads and writes access the window itself.
Attach a `vsock` device (`PUT /vsock`, `{ "guest_cid": 3, "uds_path": "<vm.vsock>" }`), and give each `PUT /cladefs/{id}` device its own vsock port and matching host listener path `<uds_path>_<port>`:

```json
{
  "id": "disk",
  "tag": "disk",
  "path_on_host": "<TENANT>/<CELL>",
  "capacity": 1073741824,
  "cladefsd_socket": "<tenant.sock>",
  "disk": true,
  "stream": { "port": 1180172288, "listener": "<vm.vsock>_1180172288" }
}
```

Use a distinct port per extent device (the test suite starts at `0x4658_0000`).
On snapshot restore (`PUT /snapshot/load`), set `vsock_override.uds_path` to the restored VM's vsock UDS and pass each device's matching `stream` in `cladefs_overrides`.

### 3. DAX windows via backend-served `pmem` (`F_DISK` and `F_PMEM_WINDOW`)

To expose a `CELL_KIND_DISK` cell (ext4 or raw image) as `/dev/vextN` with DAX in the guest, pair `PUT /cladefs/{id}` (`"disk": true`, **no `dax_window_size`** — legacy PCI-BAR `dax_window_size` is refused by Firecracker) with a backend-served `virtio-pmem` device of the **same `id`**.
Send `PUT /pmem/disk` with this body.

```json
{ "id": "disk", "size_mib": 1024 }
```

- Use a positive even `size_mib` large enough for the disk and any planned growth.
  The example pairs a 1 GiB disk with a 1 GiB window.
  Omit `path_on_host`, `read_only` and `root_device` on the pmem device.
- Firecracker allocates the pmem region in guest physical memory and passes it to `cladefsd`'s `Mappings` backend tagged with `pmem_id = "disk"`, and `cladefsd` maps sealed extents into that window directly.

#### Attach an uploaded disk version read-only

Use `"path_on_host": "<TENANT>/<CELL>@<VERSION>"` on the extent device.
Keep the usual base32 tenant and cell IDs and append the decimal ID returned by `MakeVersion`, which returns once the version is uploaded, so any host can attach it.
Keep `disk` true and supply the matching pmem device as above.
The version determines the disk size.
Firecracker marks the pmem slots read-only and the guest registers a read-only disk.
Mount a clean filesystem read-only.

On a `ServeVmCells` socket, set `version_cell` to the source cell ID, leave `cell` zero and send `read_only: true` with the same nonzero `version`.
This grant allows only that version.
Omitting `version` grants the live cell, whose bytes can change.
VMs on the host share the version reader.
Dropping the version prevents new opens while existing readers keep their bytes until disconnect.
No fork or cleanup RPC is needed.
VM snapshot and migration are unavailable while a version disk is attached.

> **Firecracker snapshot format versions:** snapshots containing a backend-served pmem device (`size_mib`) or any extent device are written in Firecracker snapshot format `13.0.0`, and restoring one with a backend-served pmem device requires `mem_backend.backend_type` of `"Mappings"` or `"Uffd"`.
> Snapshots with only file-backed pmem devices (and no extent devices) are written in format `12.0.0`, and those with virtio-fs devices in `13.1.0`.
> Firecracker loads `12.x`, `13.0.x` and `13.1.x`.

## Snapshotting and restoring across hosts

A persistent, versioned VM snapshot makes an immutable **version** of each of the VM's persistent cells (disk and memory) plus the Firecracker state file.
Any number of hosts can restore from those versions concurrently: each restore forks the version into a new cell for the restoring VM's tenant.
A tenant can restore versions of its own cells, or another tenant's cell only while shared (`ShareVersion`); otherwise restore fails with `PERMISSION_DENIED` (`EACCES`).

### 1. Creating a persistent snapshot

There are two ways to capture the memory cell version:

1. **Directly from Firecracker (`PUT /snapshot/create`, preferred):** pause the VM (`PATCH /vm` `{"state": "Paused"}`) and omit `mem_file_path` with `"snapshot_type": "Full"`:
   ```json
   {
     "snapshot_type": "Full",
     "snapshot_path": "<dir>/vm.state"
   }
   ```
   For `F_DISK`, pausing suffices.
   The daemon commits dirty pages and pending discards to the disk cell and records its version.
   The memory backend persists private RAM pages to the memory cell.
   For a full versioned snapshot with backend-served pmem, Firecracker rejects `mem_file_path`.
   - `PUT /snapshot/create` returns `200 OK` with `cladefsd`'s JSON reply:
     - Persistent memory cell: `{"tenant": <u64>, "cell": <u64>, "version": <u64>, "ephemeral": false}`.
     - Ephemeral memory cell, in a snapshot `for_migration` alone: `{"tenant": <u64>, "cell": <u64>, "version": 0, "ephemeral": true}`.
     - Persist error inside `cladefsd`: `200 OK` with `{"error": "<message>"}`.
       **Always check for the `"error"` key** before treating the snapshot as persisted.
   - **A VM with an ephemeral cell, a disk's or its memory's, can't be suspended:** the request fails before anything of the VM changes or a file is written, and the VM can be resumed.
     Give the VM persistent cells alone, or move it with a snapshot `for_migration`.
     Its extent devices find this, so a VM with none is not refused: never suspend one whose memory cell is ephemeral.
   - To take a sparse `Diff` memory file from a `Mappings` VM, pass `"snapshot_type": "Diff"` with `"mem_file_path": "<diff.mem>"`.
2. **Importing an existing Firecracker memory file (`ImportMemory` / `cladefsctl import-memory`):** call `ImportMemory(file, tenant, make_version=true)` (zero pages are discarded as holes).

### 2. Before restoring on another host

The versions a snapshot or an `ImportMemory` makes are created locally and uploaded in the background (only `MakeVersion` waits for the upload).
Before restoring on any other host, call `SyncCell` on each snapshotted cell (both disk and memory):

```text
SyncCell(tenant, cell)
```

Once `SyncCell` returns, the version is durable in the bucket for all hosts.

### 3. Restoring (`PUT /snapshot/load`)

1. Fork the snapshot's memory cell version on the target host and serve it:
   ```text
   fork = ForkCell(tenant, cell, version)
   ServeMemory(fork.tenant, fork.cell, socket = "<restore-mem.sock>", uid, gid)
   ```
   If overlaying sparse `Diff` memory files (`snapshot_type: "Diff"`), pass `diff_files = ["<diff0>", "<diff1>", ...]` (oldest to newest) in `ServeMemoryRequest`: `cladefsd` overlays only allocated ranges onto the forked memory cell (later files win; dirty zero pages shadow base pages as holes; unallocated holes stay shared) and commits once before listening.
2. Call `PUT /snapshot/load` with `mem_backend: { "backend_type": "Mappings", "backend_path": "<restore-mem.sock>" }`, `vsock_override`, and `cladefs_overrides`:

| `cladefs_overrides` field | Value |
|---|---|
| `id` | Extent-store device ID |
| `path_on_host` | Optional: `"<TENANT>/0"` (or `"0/0"` on a granted tenant's socket) to fork into a new daemon-placed cell, or `"<TENANT>/<CELL>"` to reopen an existing cell; omit to reopen the snapshotted VM's own cell in place (fails `EEXIST` if it diverged) |
| `cladefsd_socket` | Optional: tenant VM socket path as the jail sees it |
| `stream` | `{ "port": <u32>, "listener": "<vsock_uds>_<port>" }` for this restored VM's vsock device |

Pass `"track_dirty_pages": true` to enable KVM dirty-page tracking on the restored VM (unmodified shared pages stay read-only and clean; COW and subsequent private-page writes are tracked).

### 4. Retiring a snapshot (`DropVersions`)

When a snapshot is no longer needed anywhere, call `DropVersions(tenant, cell, [version])`.
Already restored VMs keep running and retain all inherited data; new restores fail with `NOT_FOUND` (`ENOENT`).

### 5. Guest vsock connections across a restore

A restored VM inherits none of the snapshotted VM's vsock connections: Firecracker resets them all (requiring cladefs's Firecracker series `cladefs-v1.18.0-r1+`, which queues an RST behind in-flight RX responses).
Every guest agent talking over vsock must:

- Make a new connection per exchange (never hold a persistent vsock connection across a snapshot).
- Treat `ECONNRESET`, `EPIPE`, `ENOTCONN`, `ESHUTDOWN`, or premature EOF as "reconnect", and retry only idempotent requests.

## Forking a base on any number of hosts at once

A fork is always of a version: `ForkCell` without one is refused (`EINVAL`).
To fork a base image concurrently on many hosts, make a version once and fork it on each.
`MakeVersion` returns once the version is uploaded:

```text
# On the base's host, once nothing has it open:
version = MakeVersion(tenant, cell).version

# Then, concurrently on any number of hosts:
ForkCell(tenant=tenant, cell=cell, version=version)
```

Or from a shell: `cladefsctl version TENANT/CELL`, then `cladefsctl fork TENANT/CELL VERSION`.
`WarmVersion` can pre-warm a version's read prediction on a host ahead of forks.

## Ephemeral cells

Ephemeral cells (`ForkCell(..., persistent: false)` or standalone `CreateCell(..., ephemeral: true)` / `ImportMemory(..., ephemeral: true)`) live on one host alone, with zero bucket uploads.
A cell is ephemeral or persistent from its creation to its deletion: to keep an ephemeral cell's data in the bucket, write it to a persistent cell, such as a persistent fork of the same parent version.

**An ephemeral cell belongs to one VM, and ends with it.**
There is no suspending, stopping or restarting a VM and going on with its ephemeral cells:

- **The VM runs:** the cell is its own, and no other VM process can open it.
- **The VM moves to another host:** its cells move with it, [as below](#peer-live-migration-of-ephemeral-cells).
  The VM process, paused on the source, can take them back if the move is given up.
- **The VM process exited,** whatever the reason: call `DeleteCell` for each of its ephemeral cells.
  Nothing else is to be done with them: what they held is kept for no other VM.
- **The daemon or its host ended:** they are lost ([what the control plane does](#what-the-control-plane-keeps-and-does)).

To stop a VM and go on later, give it persistent cells, and [save its RAM as a version](#snapshotting-and-restoring-across-hosts) if that is to be kept.

### Peer live migration of ephemeral cells

Ephemeral cells, disk and memory, forked or standalone, move directly between same-site peers sharing a bucket (`[peers]`), by the same calls that move bucket-backed cells between hosts ([Moving a host's VMs](#moving-a-hosts-vms)).
A plan moves one cell.
Move a VM's cells at the same time, each by a plan of its own, and start the VM on the target only once every one of them has arrived.
An ephemeral cell's entry names its hosts instead of its tokens: `source_incarnation` and `target_incarnation`, which `GetStats` on each host returns as `incarnation`, with both tokens zero.
A VM's memory cell, if it is ephemeral, moves as any other of its cells.

1. **While the guest runs:** `AllowCellPreCopy(plan)` on the source, then `PreCopyCellHandover(plan, peer)` on the target, `peer` being the source's peer address.
   This is optional: it makes the pause shorter.
   `CancelCellPreCopy(plan)` on each gives it up.
2. **At cutover, once the paused VM has released its cells:** `StartCellHandover(plan)` on the source offers the cell.
   Keep the VM process until the move is over: if it exits, its cells can only be deleted.
   An ephemeral cell needs no `QuiesceCellHandover`, which refuses it.
3. `ReceiveCellHandover(plan, peer, digests, offers)` on the target moves it, `digests` and `offers` being what `StartCellHandover` returned.
4. `FinishCellHandover(plan)` on the source, once the target has the cell, removes the source's copy of it.
   Keep which host the source is: a persistent cell's plan doesn't name it, and any host with no copy of the cell answers that it has none, which is success.

To give a hand-over up instead, or if its outcome isn't known, call `AbortCellHandover(plan)` on the source, at any time: it ends the hand-over and says where the cell is.

If one of a VM's cells can't move, see [When only some cells of a VM moved](#when-only-some-cells-of-a-vm-moved).

**One write of the cell's head in the bucket moves it.**
The source stops the cell's writes and uploads and offers it, the target gets its files and its index, and only then does the target write the head, naming itself.
The **index** is what the source's memory has of the cell: what it holds and where in its files that is.
The target goes on from the index as it came, and works nothing out from the files.
Before that write the cell is the source's, and after it the target's: there is no state between, and no crash of either host leaves the cell to both.
An ephemeral cell ends with the daemon that has it at the time, as at any other time.
If the head was written since the offer (the source took its cell back), the target's write fails.

What to do with each outcome:

| Answer | Where the cell is | Do |
|---|---|---|
| `StartCellHandover` fails with `EBUSY` | On the source: a VM has it still, or another plan offered it | Have the VM release it, or abort the other plan, then ask again. |
| `PreCopyCellHandover` or `ReceiveCellHandover` fails with `ESTALE` | As its head says: the offer ended, or a `CreateCell` or another plan brought the cell to the target, or the plan names another host's `target_incarnation`, as when the call went to the source, or the target's daemon restarted and is a new host | Call `AbortCellHandover` on the source, then move the cell by a fresh plan. |
| `ReceiveCellHandover` succeeds | On the target | Open it there, and call `FinishCellHandover` on the source. |
| `FinishCellHandover` succeeds | Where `ReceiveCellHandover` put it, or a later move since, which may be back to the source; the copy that this plan left is gone for good | Nothing more: the move is over. |
| `FinishCellHandover` fails with `EBUSY` | On the source: it has yet to move | Call `ReceiveCellHandover` until it succeeds, then ask again. |
| `FinishCellHandover` fails with `EAGAIN` | No longer on the source, whose copy is in use for a moment | Ask again. |
| `FinishCellHandover` fails with `ESTALE` | As its head says. The host asked has no copy that this plan left, and the cell didn't move by this plan, or is back on that host, or the call went to the target; or the host that got it was decommissioned, and the source keeps its copy | Nothing: no copy that this plan left is in the way. |
| `FinishCellHandover` fails otherwise, or never answers | As its head says; the source may still have the copy that this plan left | Ask again. |
| `StartCellHandover`, `PreCopyCellHandover` or `ReceiveCellHandover` fails otherwise, or never answers | As its head says | Ask again with the same arguments, or call `AbortCellHandover` on the source, as often as it takes to get one of the answers below. |
| `AbortCellHandover` succeeds | On the source, and no late move can land; on no host if the source's daemon restarted since the plan was made | Open it on the source, or move it by a fresh plan. If the daemon restarted, place a persistent cell again with `CreateCell`, on any host; an ephemeral one is lost, and opening it fails with `ENOENT`. |
| `AbortCellHandover` fails with `EEXIST` | No longer on the source: on the target, or where another plan moved it, or a `CreateCell` took it | Open it there, and call `FinishCellHandover` on the source; if a `CreateCell` took it, read what that leaves behind first, below. `ReceiveCellHandover`, asked again, succeeds only while the cell is where this plan moved it. |
| `AbortCellHandover` fails with `ENOENT` | Nowhere: it was deleted | Nothing. |
| `AbortCellHandover` fails with `EIO` | On the source, on a disk that can't be read, and may move yet | Bring the disk back, then ask again. |

- **A cell that a `CreateCell` took has what the bucket had of it, and what its Peer WAL backup did**, unlike one that a plan moved, which has all.
  Other commits, which the source never uploaded, are in the source's copy alone, and the cell can't have them back.
  They go with that copy, which the source drops once it finds the cell taken.
- **An offer ends with its daemon,** as the cell's files do.
  If the source's daemon ended before the cell moved, an ephemeral cell is lost, and a persistent one is [taken from the bucket](#starting-a-stopped-vm-on-another-host).
  Abort the hand-over on the source all the same: it then makes sure that no late move lands.
  A target that restarts has lost the cells that moved to it, and refuses plans that name its last incarnation.
- **Opening the cell on its source takes it back too**, with a write of the head first.
  A VM manager that starts the guest on the source before it knows the outcome gets the cell or an error, never a stale copy.
- **One offer of a cell at a time.**
  Another plan's is refused with `EBUSY` until the first moved the cell or was aborted.
  A copy made ahead by another plan is no offer: it stops nothing, and is dropped.

`FinishCellHandover` is how the source's copy goes at a time you know: once it succeeds, the copy is gone.
The source removes its copy by itself too, once the head names another, at the latest a quarter of `[peers].migration_idle_secs` later.
However late it is asked, `FinishCellHandover` removes the directory that its own plan left and no other, so that it never harms a cell that came back.
If the source was lost before the cell moved, the target keeps the copy it made until the hand-over is aborted, something else writes the cell's head, or the target drains.

`ENOTCONN` says that a call between the two daemons, either way, failed or went unanswered, as when one of them has just restarted and the connection to it ended.
It doesn't say whether the target took the cell.
Ask again: a hand-over the target did take answers as it did.
A target whose daemon ended once the cell was its own has lost it, as a host that ends loses any cell.

A VM's `Ordered` commits are answered from memory, and written to the cell's files moments later.
A hand-over takes them all, or fails:

- **While the VM is paused:** `PUT /snapshot/create` with `"for_migration": true` and the release of the VM's cells first write its commits, and fail if the disk refuses them.
  The VM's memory is whole then: resume it, or try again once the disk works.
- **Once the VM has let go of the cell:** `cladefsd` keeps trying to write its last commits for as long as the disk refuses them (`ENOSPC`, `EIO`).
  Until they are written, every call that needs the cell, and every VM that opens it, fails with that errno after about a second.
  Free or repair the disk, then ask again.
  A deletion doesn't wait for them.
  Commits of a VM's disk that the cell has yet to take aren't among them: refused as the VM goes, they are dropped, as in a crash of the host, and the cell moves without them.
- **If they were lost** (the disk failed for good, or a deletion had the cell close and then failed itself): `StartCellHandover` fails with `DATA_LOSS`, naming the last commit answered and the last the disk holds; pre-copy and work on the cell fail with `EIO`; and a drain exits `1`.
  Never resume the VM's memory on such a cell.
  A VM booted on it goes on from what the disk holds, as after a crash of the host, and the cell can be moved again.

When a pod that held ephemeral cells is gone, or its `cladefsd` restarted, call `DecommissionHost(incarnation)` (discoverable via `ListEphemeralHosts`, which counts the cells each owns) to write its tombstone in the bucket so the collector abandons its ephemeral cells.
An incarnation no cell names is refused with `ENOENT`, as it is most likely mistyped; `--none-ok` (`none_ok`) tombstones it anyway, for a host that may have made none.
The daemon's own incarnation is refused with `EINVAL`.

## Live migration of bucket-backed cells

A running VM moves straight from its host to another, and no step waits for an upload.
Commits the bucket doesn't have yet go from host to host with the disk, and the new host uploads them later.
The bucket must still be reachable, as it holds the record of who owns each cell.
Both hosts must share a bucket and a [peer site](#peer-networking-and-sites), and run Linux.

This is the only way to move a running VM.
One that can't move so, as to another peer site, is stopped and [started there from its disks](#starting-a-stopped-vm-on-another-host).

A move takes a VM's cells at the same time, each by a hand-over of its own, and one write of a cell's record in the bucket moves it.
Until every one of a VM's cells has moved, keep the source paused.
A timeout leaves the outcome unknown: [ask again, or settle it](#when-only-some-cells-of-a-vm-moved).

### Transferring live RAM

This needs the post-copy Firecracker build.
It moves RAM alone: [Moving a host's VMs](#moving-a-hosts-vms) has the whole order, with the disks and SQLite cells.
Use mTLS for guest data.
Anyone able to observe an insecure peer connection can read RAM and the transfer ticket.

1. Prepare a fresh, empty memory cell for the same tenant on the destination.
   Keep the source `ServeMemory` session open.
2. Pause the source and send `PUT /snapshot/create` with `{"snapshot_type":"Full","snapshot_path":"vm.state","for_migration":true,"post_copy":true}`.
   Omit `mem_file_path`.
   This captures CPU and device state and leaves RAM in the paused VM.
   Call `StartMemoryPostCopy(tenant, cell)` on its daemon.
   Treat the returned ticket as a secret.
   Release each disk's cell with `PATCH /cladefs/{id}` and `{"state": "Released"}`, once quiesced.
   The VM process stays, and refuses to resume or take a snapshot while any cell is released.
3. Call `ServePostCopyMemory` on the destination with the new cell's `ServeMemoryRequest`, the source peer address and the ticket.
   Omit diff files.
   Once the disks are installed there, load the state file with the new Mappings socket, `cladefs_overrides` naming each disk's `"TENANT/CELL"`, and `vsock_override`.
   Resume the destination.
   Leave the source paused.
4. Call `WaitMemoryPostCopy` on the destination with its cell and the ticket.
   The destination actively copies every region while serving faults, including pages the guest never touches.
   The source checks every RAM block and omits zero blocks from the payload.
   The fresh receiver reconstructs those locally.
   Nonzero pages still travel over the peer connection even if a saved memory version contains the same bytes.
   Block host termination on this wait for every VM and on completion of every disk and SQLite hand-over.
   Do this before sending SIGTERM to the source daemon.
   Resume alone is insufficient.
   Until the wait succeeds, missing pages depend on the paused source.
   A lost source or prolonged peer outage can lose the running VM.
   A failed wait never authorizes resuming the old VM after cutover.
   Once the wait succeeds, `EndMemoryPostCopy` on the source ends the export, and the source VM can stop.
   The transferred pages remain volatile.
   Only an explicit memory save persists them.

To abort **before taking any disk and before starting the destination**, discard the destination listener and cell, revoke the ticket with `EndMemoryPostCopy`, reopen the released disks and resume the source.
Retry a busy revoke while the source remains paused.
A new attempt needs a new ticket and a fresh target cell.

### Moving a host's VMs

This is how every host ends in production, so expect to run it many times a day.
See [How a host ends](#how-a-host-ends) for when it starts and what bounds it.

The control plane fences scheduling on the source first.
Keep that fence until the pod is gone, a restart of its daemon included.
Inventory every running VM, its writable disks and its SQLite cell.
cladefs moves cells and RAM, and has no notion of a VM.
Only the control plane and the VM manager know which cells and which RAM are one VM's, which VMs are to leave the host, and so when each has.
Drain any independent workloads separately.
Keep each destination up until the VMs it is receiving have arrived.
A destination is a pod too: never pick one that is ending, or about to.
Use peers in the same site and bucket with mTLS.
Setting `insecure_disable_mtls` exposes live data and capabilities to the network.

Limit how many VMs migrate at once.
For example, on a host with 1,000 VMs and four slots, start four moves.
Whenever one finishes, stop its source VM and start the next move immediately.
A stalled VM occupies only its own slot.
Keep queued VMs running.
Each slot covers pre-copy through RAM completion, so the limit also bounds the number of paused sources.
Choose the limit for the available network, disk and memory capacity, and for all the hosts ending at once in a rollout.

For **each VM**, use the following sequence.

1. Record a `CellHandover` plan for each of this VM's writable disks and SQLite cells in the control plane's durable inventory, not on either host.
   No two plans may claim the same cell.
   Use a fresh secret of 32 random bytes in each.
   A persistent cell's names its current placement token and a strictly higher target token, and should name the destination as `target_incarnation` (`GetStats` there returns it as `boot_id`, whether or not that host keeps ephemeral cells).
   The destination may be the backup peer of a `WAL` cell, and a source that can't tell has to [wait for uploads](#a-cell-never-moves-onto-its-only-backup).
   An ephemeral cell's names the two hosts' incarnations instead, with both tokens zero ([Peer live migration of ephemeral cells](#peer-live-migration-of-ephemeral-cells)).
   Keep secrets and tickets out of logs.
   Give all plans of the VM to one destination, and no plan to another.
   Make each of the calls below for all of them at the same time.
2. **While the VM is running**, call `AllowCellPreCopy` on the source with each plan.
   Leave `committed` and `writer_epoch` zero for now.
   Call `PreCopyCellHandover` on the destination with the same plans, the source peer address, `max_rounds` (1–16) and `stop_below_bytes`.
   Each round writes the ordered commits to the cell's files, then copies new or changed 1 MiB chunks directly from the source.
   The VM and SQLite can keep writing.
   The source remains the sole writer and its normal uploads continue.

   A round stops the loop if its new payload is at most the threshold.
   `transferred_bytes` counts all payload sent in the call.
   Compare `last_round_bytes` and `reused_bytes` to decide whether to pause, run more rounds or defer the move.
   Wait for every call to finish before pausing.
   Pre-copy is optional.
   Skipping it means sending all that the bucket lacks during the pause.
3. Prepare fresh memory, pause, capture state with `post_copy` and start the RAM export as above.
   Stop writes to SQLite.
   **Before releasing each open persistent cell**, call `QuiesceCellHandover` on the source with its tenant, ID and current token.
   Put both `committed` and `writer_epoch` in its plan.
   Use zeros only for a cell that was already closed, and for an ephemeral one, which `QuiesceCellHandover` refuses: releasing it is enough.
   If the writer has yet to acquire the cell, retry `EAGAIN` before release.
   The barrier writes the last commit to the cell's files and stops its uploads: the destination uploads what the bucket lacks, from when the cell moves.
   Release disks with `PATCH /cladefs/{id}` and close SQLite.
   Even on cancellation, release and open quiesced cells again before allowing writes: that attaches to the cell as it is, and its uploads go on.
4. Save the final plans durably, then pass each to `StartCellHandover` on the source.
   It returns the digest of the cell's files and index, and an **offer** of it.
   The cell must hold at least the quiesced commit, and every commit it answered (`DATA_LOSS` otherwise).
   A change of writer invalidates the plan even if the placement token stayed the same and all commits uploaded.
   It waits for the cell's uploads if the destination may be [the cell's backup peer](#a-cell-never-moves-onto-its-only-backup).
   Save each digest and offer with its plan.
   An offer is good for one move: opening the cell on the source, or any other write of its head, ends it.
   A cell has one offer at a time; another plan's is refused with `EBUSY` until the first is aborted.
   Keep the source paused and its memory export live.
5. Send each plan, its digest, its offer and the source peer address to `ReceiveCellHandover` on the destination.
   The receiver asks for chunks it lacks or whose contents changed, including writes captured at the pause.
   It removes files that disappeared during upload, gets the cell's index, and verifies both against the source's digest.
   Then it moves the cell with one write of its head, whatever the VM's other cells do.
   The source has the cell until that write, and the destination has it from then on.
   No `SyncCell` or `CreateCell` is needed for those disks.
   Existing bucket data stays in the bucket.
   The call doesn't wait for the commits that the bucket lacks: the destination uploads them behind it, with no need of the source or of its backup peer, and a drain of the destination waits for them.
   The receive response reports transferred and reused payload for this attempt.
   An already completed retry succeeds with zero bytes.
6. Go on only once every `ReceiveCellHandover` has succeeded.
   Set up `ServePostCopyMemory`, load the captured state and resume on the destination as above.
   Wait for `WaitMemoryPostCopy` to succeed.
7. Once every cell and the RAM are on the destination, call `EndMemoryPostCopy` on the source with the ticket, and again if a read is in flight (`EBUSY`).
   Record completion and stop this paused source VM.
   Other VMs can still be running or copying.
8. Remove the source's old copies of the cells.
   Call `FinishCellHandover` on the source with each cell's plan, until it succeeds: the copy is gone.
   A persistent cell's old copy may hold commits that the bucket lacks and only the destination uploads now: left there, it makes the source's drain fail.
   Don't use `DropCell` for this: it names no plan, and one that arrives late would remove the cell itself if it has come back.

After the last of its VMs has left, `sandbox-host` exits, which has Kubernetes send `cladefsd` its `SIGTERM`.
The daemon exits cleanly if the bucket has all it had answered for.
It can't tell which VMs were to leave it: that is the control plane's inventory, kept off both hosts.
What every host needs before `sandbox-host` exits is that its VM processes have exited, no VM can be placed there any more, and each unfinished move is [settled](#a-move-cut-short).

**To cancel while the VM is still running**, stop scheduling rounds and call `CancelCellPreCopy` on the source and then the destination with each original plan.
This revokes the grant and discards what was copied without changing the bucket head.
Live grants and temporary files expire after `[peers].migration_idle_secs` of inactivity (five minutes by default) or a daemon restart.
Repeat pre-copy with a fresh grant before pausing if the copy was lost.
Use the same secret, cell and tokens when filling in the writer barriers.

If a receive fails or times out, retry the same receive with the original plan, digest and offer before opening any cells.
The destination goes on with what it had copied whole, and a cell that already moved stays moved.
If the destination's daemon restarted, it is [a new host](#what-a-hosts-end-takes-with-it): it refuses a plan that names its last incarnation (`ESTALE`), so abort that on the source and move the cell by a fresh plan.
A persistent cell whose plan names no incarnation can still be received there, all of it copied again.
One that had moved is lost with its host.

#### A cell never moves onto its only backup

A `WAL` cell's answered commits are in two daemons' memory until the bucket has them: the source's and its backup peer's.
Moved to the backup peer's host, they would be in one, whose end would lose them.
So the source uploads them first, and `StartCellHandover` answers only once the bucket has all of the cell:

- **if the plan's `target_incarnation` is the backup peer's;**
- **if the plan names none,** as the source can't tell then.

During a bucket outage such a call waits, with the VM paused.
Name the destination in every plan, and give a VM with `WAL` cells another destination than their backup peer's host, if there is one, to keep the pause short.
An `ORDERED` cell has no backup, and never waits.

#### When only some cells of a VM moved

The cells of a VM **do not move together**.
Each has its own plan and its own write, so a lost destination, a bucket outage or an ended offer can leave some cells on the destination and the rest on the source.
No cell is lost or in two places, but the VM's cells are.
The VM manager then brings the VM together again, forward or back:

1. **Keep the VM paused on both sides.**
   Starting it with a part of its cells isn't safe.
2. **Forward, if the destination answers:** retry `ReceiveCellHandover` of each cell that hasn't moved, with the same plan, digest and offer.
   If its offer has ended (`ESTALE`), call `StartCellHandover` on the source again with the same plan, and receive the cell by the digest and offer it returns now.
   Once every one has succeeded, go on as if nothing had happened.
3. **Otherwise, settle where each cell is:** call `AbortCellHandover` on the source with each plan, retried until it answers.
   - Success: the cell is on the source, and no late move can land.
   - `EEXIST`: the cell moved, and the destination has it.
   - `ENOENT`: the cell was deleted.
   - `EIO`: a disk of the source's that may have the cell can't be read, so that a move may land yet.
     Bring the disk back and ask again.
4. **Then bring the moved ones back**, with the VM still paused: hand each over by a fresh plan that lists the destination as source.
   Once they are there, revoke the RAM export, reopen the source cells and resume the source.
   Another move of the VM then takes a new RAM ticket and fresh plans.
5. If the destination is lost for good, its bucket-backed cells can be taken at a higher token as after any host's loss, up to the commits that reached the bucket or a Peer WAL backup.
   Its ephemeral cells go with it: `DecommissionHost`.

`StatCell` on the destination confirms which cells it has.

`AbortCellHandover` on the destination removes what it copied of a cell that has not moved.
Its daemon does so by itself too, once the offer has ended.
To resume the source after aborts that found every cell there, revoke the RAM export, reopen the source cells and resume.
Use fresh plans, with fresh secrets, for another move.
Never force-drop the WAL to unblock migration.

`DropCell` of a cell that is offered and hasn't moved is refused with `EBUSY`: abort its hand-over first.

The bucket must be reachable for metadata operations.
The pause includes reading and hashing the cell's files, sending changed chunks and the index, checking them on the destination and switching ownership.
A large final write burst, dirty guest pages first committed at pause, or a lost pre-copy can make this expensive.
The previous round's byte count is only an estimate.
RAM transfer continues after resume, so losing the source before the last page arrives can lose the running VM.
No bound on either interval has been established.
A normal stop discards live RAM unless you explicitly save it.
With `persistent=false`, both disk and memory are local.
Move them by the same calls, as [ephemeral cells](#peer-live-migration-of-ephemeral-cells).

## Starting a stopped VM on another host

A stopped VM's persistent (bucket-backed) disks and SQLite cells open on any host that shares the bucket, whatever its peer site.
An ephemeral cell lives on its host alone and can't be taken from the bucket (`ESTALE`): move it by a hand-over while its source is still up, or treat it as lost when the host's daemon ends.
The VM boots anew: its RAM is gone, unless it was [saved as a snapshot](#snapshotting-and-restoring-across-hosts).

1. **Have the old host upload, if it is still there.**
   Once the VM is stopped, call `SyncCell` there for each persistent cell, or wait for the daemon's clean drain.
   A lost host can't: a `WAL` cell's last commits then come from its backup peer, and an `ORDERED` cell goes on from its last upload.
2. **Take each cell on the new host.**
   Call `CreateCell` with the cell's tenant, ID, capacity and kind, and a `token` greater than its last.
   If that host already has a copy of the cell (`EEXIST`), call `PlaceCell` with that token instead.
   The old host is fenced once the cell opens here.
3. **Boot the VM with those disks.**
4. **If the old host is still up, call `DropCell` there** for each cell, which leaves the bucket's copy alone.

Never do this with a VM that is still running, or in place of [settling a move cut short](#a-move-cut-short).

## Host and remote storage interfaces

These interfaces give programs outside a VM access to a cell.

### 1. Disk cells as files (FUSE, `[fuse]`)

On Linux hosts (including containers without kernel block devices), set `[fuse].mountpoint` in `cladefs.toml` to expose every local `CELL_KIND_DISK` cell as:

```text
<mountpoint>/<TENANT>/<CELL>/volume.img   the cell's disk image (its capacity in bytes)
<mountpoint>/<TENANT>/<CELL>/cell.json    tenant, cell, kind, capacity, committed, uploaded,
                                          placement_token, ephemeral, writer, writable
```

- Opening `volume.img` opens the cell as its writer (`EBUSY` while a VM or another writer holds it; additional read-only opens share it).
  `fsync(2)` waits for `[fuse].fsync`: `"cell"`, the default, for what the cell's own policy says ([durability](#choosing-what-a-guest-flush-waits-for)), or `"uploaded"` for the bucket to have it.
  Under `"cell"`, the `fsync` of an Ordered cell's file promises order alone: a crash of the daemon can lose what it answered for.
  Ephemeral cells have no uploader: `"uploaded"` refuses to open them for writing.
  Hole punching (`fstrim` / loop discard) frees blocks.
  Closing the last open fd (detaching the loop device) lets go of the cell, which closes once it is uploaded.
  `ResizeCell` fails with `EBUSY` while open.
- Ownership and mode are set uniformly via `[fuse].uid`, `gid`, `mode` (octal, default `"0644"`), and `allow_other` (requires `user_allow_other` in `/etc/fuse.conf` if non-root, and dropping `NoNewPrivileges` in systemd).

### 2. Remote 9P2000.L and NFSv4 exports (`[serve_9p]`, `[serve_nfs]`)

Expose a `CELL_KIND_DISK` cell (live writable, live read-only, or an immutable version) over 9P2000.L (`Serve9p` / `Stop9p` / `List9pExports`) or NFSv4 (`ServeNfs` / `StopNfs` / `ListNfsExports`).
Each export is a sandboxed helper process of its own, `cladefs-unkernel-dax` (a Linux kernel and its file server, compiled ahead of time from WebAssembly), sharing the daemon's DAX page cache.
Configure `[serve_9p]` / `[serve_nfs]`: `enabled = true`; `kernel`, the helper binary's path (required: without it an export fails with `ENOTSUP`); and optionally `listen`, mTLS `tls_dir`, `max_connections`, the guest's `memory_mib` (default 256) and `cpus` (default 2), and for NFS `threads`.
CLI commands: `cladefsctl serve-9p|stop-9p|list-9p|mount-9p` and `serve-nfs|stop-nfs|list-nfs|mount-nfs`.

A named version is always read-only.
Mounts, 9P and NFS exports share one [version reader](design/version-readers.md) per host backed by an expiring `ReaderPin` refreshed in the background.
Dropping the name prevents new opens; existing readers can still fetch untouched blocks while their pin lease remains live, and halt with `ESTALE` if the bucket is unreachable past the 9-minute local lease deadline.
Closing the last reader deletes the pin, and `cladefs-gc` automatically reaps orphaned pins after 10 minutes on crash (no reader journal or `DecommissionHost` is required).

### 3. SQLite loadable extension (`libsqlite_cladefs_ext.so`)

Build with `bazel build //crates/sqlite_cladefs_ext`.
Any host program can load it into SQLite (Linux, SQLite >= 3.21; requires `/dev/userfaultfd` access and same build as `cladefsd`, as the intra-build wire requires an exact version match and mismatches fail with `EPROTONOSUPPORT`):

- **Capability grants:** call `sqlite_cladefs_grant(socket, "TENANT/CELL", name, len)` (`crates/sqlite_cladefs_ext/include/sqlite_cladefs.h`) to mint a random 128-bit (26 base-32 char) capability name, then open `file:NAME?vfs=cladefs`.
  SQL cannot guess or forge names (`ATTACH` / `VACUUM INTO` to arbitrary cells opens nothing); `sqlite_cladefs_revoke(name)` prevents future opens.
  Only `CELL_KIND_SQLITE` cells are permitted; SQLite WAL journal mode is refused (rollback journals live in memory because every transaction commits atomically as one extent-store flush).
- **Writer opens:** while open, the process is the cell's writer (`EBUSY` to other writers); connections in the same process share one open cell (set `SetConnMaxIdleTime(0)` to avoid remapping the window).
  Closing waits for no upload — always call `SyncCell` after the last close before moving the cell to another host.
- **C control API (no gRPC, board 16891):** the same header exports blocking control calls against `[daemon].control_socket` (never call on an async runtime thread; each returns `0` or an errno): `sqlite_cladefs_create(control, tenant, capacity, flags, cell, len)`, `sqlite_cladefs_take(control, cell, token, capacity, flags)` (callers must assign a strictly greater fencing token per distinct placement; strictly smaller tokens `<` fail with `ESTALE`, while equal tokens `==` are accepted as idempotent retries; taking an existing non-WAL local copy with `SQLITE_CLADEFS_WAL` fails with `ENOTSUP`), `sqlite_cladefs_fork(control, cell, token, flags, fork, len)`, `sqlite_cladefs_sync`, `sqlite_cladefs_drop` (this host's copy alone), and `sqlite_cladefs_delete`.
  `SQLITE_CLADEFS_WAL` waits for commits to reach Peer WAL (`[peers].address`).
  `SQLITE_CLADEFS_DROP_WAL` takes over from what the bucket holds when another host's WAL is lost.
  Move a cell by syncing on the old host (closing waits for no upload), then taking at a later token on the new host; drop a stale local copy only if taking/holding refuses `ESTALE`.
- **Placement-free read-only opens:** call `sqlite_cladefs_grant_readonly(socket, "TENANT/CELL@VERSION", name, len)`, with the decimal ID of a version as `MakeVersion` returns it (`cladefsctl` prints it in hexadecimal), and open `file:NAME?vfs=cladefs&mode=ro`.
  Requires no `CreateCell`, no `PlaceCell`, no fencing token, no local cell directory, and no write to `<C>head`; any number of hosts can read concurrently while a writer keeps writing.
  Any write statement fails with `SQLITE_READONLY`.
  The database is that version for good: to see newer commits, make a version and grant that.
  While open, `cladefsd` maintains an expiring GC pin (`<C>refs/<at>/reader-pins/<run>`, 10-minute bucket-clock TTL, refreshed every ~3m20s, deleted on close).
  If refresh cannot be confirmed within the 9-minute safety deadline or the pin is reaped, the daemon halts that open (`ESTALE`); close and reopen.
- **A daemon in the program's own process (Linux):** `sqlite_cladefs_boot` starts one, and `sqlite_cladefs_grant_embedded`, `_durable`, `_hold` and `_release` open its cells and wait for their commits.
  The header is their manual.

## Limits and sizing

- **Linux VM memory and cgroups.**
  The VM process's cgroup accounts for private DAX pages until reclaimed, including clean private pages retained across flushes.
  Size each VM's cgroup for guest RAM + private pages together, leave `memory.swap.max` non-zero (e.g. `max`) so that [shared reclaim](#the-memory-governor) can move its cold RAM to zram as the host runs short.
  Give each VM a cgroup of its own, with no other service in it: the governor goes by that cgroup's size and memory pressure as the VM's.
  A VM in the daemon's cgroup has none of its own, and adds nothing to what is reclaimed.
- **Free page reporting: not always on.**
  With Firecracker's virtio-balloon `free_page_reporting`, the guest reports the memory it frees about 2 s later and Firecracker discards it, so the guest's next touch of each page faults on the host (about 22 µs, against about 2 µs for a fault the guest takes alone).
  A guest that frees and reuses memory, such as one running builds, pays that on every reuse: one deployment measured 38–40 s, against 4–7 s with reporting off, to touch 6 GiB on a 16 GiB guest.
  It is untested in cladefs (no measurement in `profiles/`, board 18689), and a DAX guest keeps file data out of its page cache, so what it could give back is mostly memory its workload allocates and frees.
  Leave reporting off, or keep it paused while the VM works: cladefs's guest kernel (its patch 0021) pauses it when booted with `page_reporting.page_reporting_order=11`, and writing `9` to `/sys/module/page_reporting/parameters/page_reporting_order` in the guest when the VM goes idle reports its free 2 MiB blocks at once (`11` again before work resumes).
  A kernel without the patch refuses `11` and keeps reporting on.
  machined's `balloon` still turns reporting on for good.
  Never use `free_page_hinting`: a hinting round can lose a guest's write (Firecracker's `docs/ballooning.md`).
- **Linux disk windows.**
  The memory backend uses `[memory].disk_private_bytes` for reclaim.
  The extent device's `dax_private_max_bytes` field does not set this target.
- **Apple Silicon disk windows.**
  libmachine uses the extent device's own `dax_window_size` and `F_DAX`.
  For a disk, `dax_private_max_bytes` defaults to the whole window.
  An explicit limit must cover at least one host page, be page-aligned and fit the window.
- **Per-extent daemon memory:** `cladefsd` holds ~220–470 bytes of heap per extent (own + inherited) for each open cell.
  Check `StatCell`'s `own_extents` and `inherited_extents` (`cladefsctl stat`) before sizing high-density fork hosts.
  Note that `StatCell` on a closed cell opens it to read its metadata.
- **gRPC answer size limit (64 MiB):** `control::MAX_MESSAGE_BYTES` caps control responses at 64 MiB (`RESOURCE_EXHAUSTED` / `EMSGSIZE`).
  For large hosts, pass `--leave-out histograms|guests|vms` to `GetStats`, call `StatCell` individually instead of `ListCells`, drop old versions (`ListVersions`), or decommission dead ephemeral hosts (`ListEphemeralHosts`).

## How a VM process exits

Firecracker exit statuses (`vendor/firecracker/src/vmm/src/lib.rs`, `FcExitCode`):

| Status | Name | Whose it is |
|---|---|---|
| 0 | `Ok` | Guest shut down or reset. |
| 1 | `GenericError` | VMM failure not listed below. |
| 2 | `UnexpectedError` | VMM bug (unreachable if logic is sound). |
| 148 | `BadSyscall` | VMM bug or compromised VMM: seccomp stopped a syscall. |
| 149–151, 154–156 | `SIGBUS`, `SIGSEGV`, `SIGXFSZ`, `SIGXCPU`, `SIGPIPE`, `SIGHUP` | Caught fatal signal (bug or host resource limit). |
| 152, 153 | `BadConfiguration`, `ArgParsing` | Invalid VM configuration or CLI arguments. |
| 157 | `SIGILL` | VMM bug or CPU feature mismatch. |
| 158 | `CladefsdLost` | Storage: `cladefsd` disconnected or exited; committed data stands per the cell's fsync level. |
| 160 | `MemoryBackendLost` | Storage/memory: the `Mappings` memory backend disconnected or failed a mapping; guest memory faults can no longer be served. |
| Killed by `SIGABRT` | Panic | VMM bug (Firecracker panics abort). |

*(In `libmachine` / macOS HVF VMs, an unrecoverable DAX window fault or write past `private_max` surfaces as `libmachine::Error::AccessRefused`.)*

---

# Part IV: Operations, Observability & Upgrades

## Observing the daemon

### Metrics and z-pages

`[telemetry].metrics = "HOST:PORT"` serves Prometheus metrics at `/metrics` and, unless separated by `[telemetry].zpages`, operator z-pages under `/z/` (`/z/pprof/profile?seconds=N`, `/z/pprof/flamegraph?seconds=N`, `/z/log`).
Separate them so scrapers cannot profile the daemon or change its log level:

| `[telemetry].zpages` | `/metrics` | `/z/` |
|---|---|---|
| unset | on `[telemetry].metrics` | on `[telemetry].metrics` too |
| `"off"` | on `[telemetry].metrics` | disabled |
| `"HOST:PORT"` | on `[telemetry].metrics` alone | on `[telemetry].zpages` alone |

Bind both to localhost or an operator-only network.
Only one CPU profile runs at a time (`409 Conflict` while one is active); hanging up cancels the profile.

**Metric conventions (`crates/cladefsd/src/metrics.rs`):**

- Per-cell families (`cladefsd_vm_*`, `cladefsd_vm_build_info`, `cladefsd_upload_*`, `cladefsd_cell_disk_*`) label cells uniformly as `cell="TENANT/CELL"` in Crockford base 32 so they join cleanly.
  Because forks come and go, aggregate them with `sum without (cell)` or recording rules rather than retaining high-cardinality series.
  `cladefsd_vm_reclaim_*` and `cladefsd_vm_processes_wedged` are the host's, with no `cell`.
  No family is per connection, and unknown gRPC methods collapse to `method="unknown"`.
- `cladefsd_process_*` gauges are sampled on every scrape from boot; object-storage and part-cache families report 0 until a cell opens them.

Key metric families present from boot:

| Family | What |
|---|---|
| `cladefsd_grpc_server_calls_total`, `_errors_total`, `_duration_seconds` | Control (`cladefs.cladefsd.v1.Cladefsd`) and peer (`cladefs.peer.v1.Peer`) gRPC calls, errors (including drain `UNAVAILABLE`), and full-lifecycle durations by `service` and `method`. |
| `cladefsd_grpc_client_calls_total`, `_errors_total`, `_duration_seconds` | Outbound peer gRPC calls (parts, migrations). |
| `cladefsd_migrations{state}`, `cladefsd_migrations_total{outcome}`, `cladefsd_migration_rounds_total`, `cladefsd_migration_sent_bytes_total`, `cladefsd_migration_taken_bytes_total` | Hand-overs of cells of either kind: cells being taken from other hosts (`taking`), outcomes (`offered`, `taken_back`, `moved_here`), rounds of live copies, and bytes transferred. |
| `cladefsd_page_cache_bytes`, `_dirty_bytes`, `_writeback_bytes`, `_stuck_bytes`, `_limit_bytes`, `_dirty_limit_bytes`, `_flush_stalls_total`, `_flush_stalled_seconds_total`, `_flusher_died` | Cell page cache residency, dirty/writeback/stuck bytes, limits, writer stalls, and flusher health. |
| `cladefsd_memory_full`, `_pressure`, `_thrashing`, `_full_entered_total`, `_refaults_total`, `_refaults_per_second`, `_floor_bytes`, `_target_bytes`, `_psi_some_avg10_bps`, `_psi_full_avg10_bps`, `_kernel_cold_harvested_bytes_total`, `cladefsd_vm_reclaim_bytes_total`, `_attempts_total`, `_errors_total` | Memory governor state, floor/target, PSI (basis points), refaults, cold cache evicted once half swapped out (`_kernel_cold_harvested_`), and shared reclaim: the cold memory of the daemon and its VMs together the kernel took as asked, the requests made, and those refused (`cladefsd_vm_reclaim_*`; also returned by `GetStats`). |
| `cladefsd_host_disk_*_bytes{device}`, `cladefsd_host_disk_pressure`, `_cap_bytes`, `_cache_cap_bytes`, `_state`, `_placement`, `cladefsd_part_cache_shard_state` | Per-disk (`MAJOR:MINOR`) size, free, headroom, allowance, cells/unframed/reserved/pledged/cache/spare/other bytes, pressure, caps, health state, placement mode, and part-cache shard health. |
| `cladefsd_peer_wal_info{incarnation}`, `cladefsd_peer_wal_active_replicas` | Process-scoped Peer WAL incarnation UUID and count of active backup replicas held on local NVMe (byte usage is accounted under `cladefsd_host_disk_wal_bytes{device}`). |
| `cladefsd_otel_spans_exported_total`, `_dropped_total`, `_failed_total` | OTLP span export counters (enable via `[telemetry].otlp = true`; see [`docs/tracing.md`](tracing.md)). |

### Logging and signals

Logs go to stderr, configured via `[telemetry].log_format` (`"text"` default, or `"json"`) and `[telemetry].log_level` (default `"info"`).
Text records start with RFC 3339 UTC timestamps, escape control characters, and include `trace_id`/`span_id` inside spans.
Change log levels live without restarting:

```sh
curl -X POST 'http://ZPAGES/z/log?level=info,bucket_cell::object_bucket=debug'
curl http://ZPAGES/z/log            # inspect current filter
curl -X POST http://ZPAGES/z/log    # reset to startup filter
```

**Signals:**

- `SIGTERM`, `SIGINT`, `SIGHUP`: initiate a clean drain within `[daemon].drain_secs` (default 60 s) and exit.
  The drain moves no VM and disconnects those left: [move them first](#how-a-host-ends).
  A second signal during drain is ignored.
  One that comes as the daemon starts waits, within the same bound, for it to have started if its disks have cells, whose commits it then uploads as any drain does; with no cells it exits at once.
- `SIGQUIT` (Linux): dumps every thread's stack to the log via `eu-stack` (bounded to 30 s).
- `SIGKILL`: terminates immediately (unclean; VMs exit 158/160).

## Prometheus alerts

[`docs/examples/cladefsd-alerts.yml`](examples/cladefsd-alerts.yml) provides ready-to-use rules for the `cladefsd` scrape job, validated in CI by `scripts/check-alerts.sh` (`promtool`) and `scripts/tests/test_ops_examples.py`:

| Alert | Severity | When |
|---|---|---|
| `CladefsdDown` | critical | Scrape fails for 1m: the host's VMs have exited 158. |
| `CladefsdRestarted` | warning | `cladefsd_process_cpu_seconds_total` reset in 15m: daemon restarted and VMs exited 158. |
| `CladefsdCommitsStalled` | critical | `cladefsd_upload_stalls_total` increased in 5m: commits wait for uploads, the disk under pressure and the tenant past its share of it. |
| `CladefsdUploadsBehind` | warning | `cladefsd_upload_oldest_pending_seconds > 60` for 5m. |
| `CladefsdBucketFailing` | warning | `cladefsd_object_storage_failures_total` rising for 10m. |
| `CladefsdMemoryExhausted` | critical | `cladefsd_memory_exhausted_arenas > 0` for 5m: reads failing with `ENOMEM`. |
| `CladefsdMemoryLeaked` | warning | `cladefsd_memory_leaked_bytes > 0`: daemon bug. |
| `CladefsdMemoryThrashing` | warning | `cladefsd_memory_thrashing == 1` for 5m: DAX extent cache refault-thrashing under pressure. |
| `CladefsdVmReclaimFailing` | warning | `cladefsd_vm_reclaim_errors_total` rising for 10m: the kernel refuses shared reclaim; the daemon's log names the `memory.reclaim` it can't write. |
| `CladefsdHeapOverBudget` | warning | `cladefsd_process_anon_over_budget_total` increased in 15m: heap exceeded budget. |
| `CladefsdVmProcessesWedged` | warning | `cladefsd_vm_processes_wedged > 0` for 15m: killed VM processes have not exited. |
| `CladefsdDiskPressure` | warning | `cladefsd_host_disk_pressure == 1` for 10m: uploads urged, tenants held to weighted shares. |
| `CladefsdDiskFull` | critical | `cladefsd_host_disk_free_bytes < cladefsd_host_disk_headroom_bytes` for 5m: writes risk `ENOSPC`. |
| `CladefsdUnqualifiedBuild` | warning | `cladefsd_build_info` reports a `-dirty` or `unknown` commit. |
| `CladefsdBuildsDiffer` | warning | Hosts run more than one `cladefsd_build_info{commit}` for 24h (incomplete rollout). |

A pod that ended leaves no target to scrape, so `CladefsdDown` says nothing of it: it fires for a daemon down in a pod that still runs.
Whether a host ended with VMs or commits left is in its last log lines and the control plane's records.

## `cladefsctl`: the control API from a shell

`cladefsctl` finds `cladefsd`'s control socket with `--socket PATH`, or in the config given by `--config PATH` or `CLADEFS_CONFIG` (`[ctl].control_socket`, else `[daemon].control_socket`).
Prefix any daemon command with `--timeout SECONDS` (or set `[ctl].timeout_secs`) to bound connection + RPC latency (fails with `ETIMEDOUT`; the daemon still finishes the operation in the background).
There is no timeout unless one is set, because `sync`, `import`, and `fork` can take minutes: a `timeout_secs` in the config bounds those too, so pass them a longer `--timeout`.

Every tenant and cell ID is in Crockford base 32 (`TENANT/CELL`).
Version IDs are in hexadecimal, as `version` and `versions` print them.
`CAP` and `BYTES` are plain byte counts; only `set-disk` takes units (`500GiB`, and `10%` for `--headroom`).
Commands that accept `--json` emit JSON; otherwise `name value` lines.

| Category | Commands |
|---|---|
| Cell lifecycle | `create [--tenant T] [--kind disk\|sqlite\|memory] [--fsync ordered\|wal] CAP`, `take [--kind ...] [--fsync ordered\|wal] [--force-drop-wal] CAP T/C [TOKEN]`, `place T/C TOKEN`, `sync T/C`, `resize T/C CAP`, `delete T/C`, `drop T/C`, `public T/C`, `stat [--json] T/C` |
| Images & versions | `import [--fs ext4\|raw] [--version] [--ephemeral] [--tenant T] CAP IMAGE [REF]`, `import-memory [--version] [--tenant T] FILE`, `fork [--ephemeral] [--tenant T] T/C VER`, `version T/C`, `versions T/C`, `drop-versions T/C VER...`, `share T/C VER`, `unshare T/C VER` |
| Host & tenant inspection/limits | `stats [--json] [--wait S] [--leave-out histograms\|guests\|vms]...`, `cells [--json]`, `counters [--json]`, `disks [--json]`, `set-disk ID [--cap ...] [--cache-cap ...] [--headroom ...] [--dirty-budget ...] [--placement read_write\|drain\|read_only]`, `memory-limit [--tenant T] BYTES\|none`, `memory-weight T WEIGHT`, `in-flight [--tenant T] BYTES\|default`, `shrink-memory [--tenant T] TARGET`, `disk-limit [--tenant T] BYTES\|none`, `disk-weight T WEIGHT`, `tenant-disk [--tenant T] [--json]` |
| Tenants, peers & KMS | `grant T [UID [GID]]`, `revoke T`, `set-peers [--bucket URL] [ADDR...]`, `kms reload`, `shred-cell [--bucket URL] T/C`, `forget-tenant-keys T`, `shred-tenant [--bucket URL] T` |
| Ephemeral cells | `ephemeral-hosts`, `decommission-host [--none-ok] INCARNATION` |
| Mounts & exports | `serve-9p [--ro] [--listen ADDR] T/C [VER]`, `stop-9p [--force] T/C [VER]`, `list-9p [--json]`, `mount-9p [--ro] [--tls-dir DIR] [--server-name NAME] ADDR MOUNTPOINT`, `serve-nfs [--ro] [--listen ADDR] T/C [VER]`, `stop-nfs [--force] T/C [VER]`, `list-nfs [--json]`, `mount-nfs [--ro] [--vers 4\|4.0\|4.1\|4.2] [--tls-dir DIR] [--server-name NAME] ADDR MOUNTPOINT` |
| Bucket admin (no daemon required) | `format-bucket URL [--region R] [--endpoint URL] [--kms URL] [--master-key-id ID]`, `buckets URL`, `formats URL`, `ratchet URL [--storage N]`, `declare-wal-lost URL UUID [REASON]` |

## Explaining collection

Live cell writers delete their own dead data objects (segments, own extents, checkpoints, and superseded per-epoch states) inline during checkpoint rounds and clear predecessor leftovers after a take by default (`[bucket].inline_cleanup = true`; set `inline_cleanup = false` under `[bucket]` to defer all deletion to the collector).
`cladefs-gc` sweeps (every `[gc].every_secs`; the Cloudflare Worker in `workers/cladefs-gc`, every 6 hours) continue as a backstop for deleted cells, unmounted bases, expired reader pins, retired references, and any dead candidates exceeding a writer's in-memory tracking cap.

Run against the bucket with bucket operator read credentials.
Cell IDs use Crockford base 32.
Copy the hexadecimal ID of an uploaded version from `cladefsctl versions`.

```sh
cladefs-gc URL --explain 1/2f
cladefs-gc URL --explain 1/2f --drop-version a
```

Both commands are read-only.
The second models removing just the name `a`.
Neither command contacts the writer, takes a collector lease, writes a probe, or sweeps.
Each prints one JSON object.
To find what keeps a segment, look up its key under `objects`.

- `data` names the states with live extents there.
  `recovery` shows which states need the object for recovery.
  `evidence_for` identifies a boot recording's head or named origin.
  A writer may still publish an object marked `in_flight`.
- Match a source such as `{"origin":7}` to `states` for all version names at that segment and to `references` with the selected cell as `parent` and `at` equal to 7.
  Follow `child` to its references for nested forks.
  Even a deleted child can retain its parent through a grandchild.
  A standing reference keeps the whole origin regardless of what its child has since freed.
- A decommissioned host's reference or a reference marked retired still keeps the origin during the pass that retires it.
  Another tenant's child is shown as `other tenant` and its descendants are omitted.
  Another tenant's recording has a null key.
- `capacity_bytes` is the configured limit when recorded.
  `logical_bytes` sums live extent lengths, including `inherited_logical_bytes`, without charging sparse holes.
  The physical totals cover this cell's own objects once each.
  Inherited objects belong to their ancestors' passes.

In `drop`, `reclaimable_bytes` sums the stored sizes of objects newly marked `reclaimable`, including checkpoints and read evidence.
`already_collectible` objects would go anyway.
Publishing a drop can supersede a writer state (`replaced_state`), whose replacement also costs space.
Neither contributes to the savings.
`shared_physical_bytes` counts objects that still contain live extents.
`recovery_only_physical_bytes` counts the version's data objects kept solely for replay.
Another name for the same origin can keep all the data (`origin_kept` is true).

A segment with even one surviving extent stays whole.
`compaction_logical_bytes` is the newly dead payload in those segments.
Only a writer relocating the surviving extents can make that space collectible while they live.
`recovery_only_logical_bytes` needs a later checkpoint instead.
These logical counts cannot predict compressed sizes or be added to physical savings.

The estimate assumes one unrestricted pass at the observed roots.
There is no atomic snapshot across listings.
Concurrent uploads, expiry, subsequent retirements and local changes can alter the result.
The command fails without an estimate on a detected change to the cell's listing, an unsettled take, a missing version, a required read failure, more than 4096 cells in the visible fork traversal, or a read phase exceeding two minutes.
Retry at a quiet cut.
Detailed recovery reads more checkpoint data than a normal dry run.

## Upgrading and rolling back

### Why a drain

**Each VM must stay connected to the same `cladefsd` process it started with.**
That process owns the VM's shared memory, open cells and connections.
The VM cannot reconnect after a restart, even if the new process uses the same binary and socket path.

So no daemon is ever upgraded under its VMs: they move to a host of the new build, or stop and boot there.
If the daemon exits unexpectedly, connected Firecracker processes exit with `158` (`CladefsdLost`) or `160` (`MemoryBackendLost`).
Start new VM processes from their cells or snapshots after recovery.

### Frozen formats and storage-version ratchets

Every persistent on-disk and bucket format is **frozen** ([doc-28](<design/doc-28 - Frozen-formats-every-later-build-reads-every-frozen-version.md>)): a later build reads every version from the format's oldest to its current, and refuses any other by name.
The oldest are the versions of 2026-12-24 (storage version 14); what builds before wrote is not read, but for a bucket of storage version 13, which is [converted once](#converting-a-bucket-of-storage-version-13).

One number, the **storage version**, covers them all.
A bucket's `metadata.json` holds the one its hosts write (`storage`, its **ratchet**), and `storage_versions`, every one it may hold objects of.
A build writes its current storage version and, from 15 on, the one before it, and reads all from its oldest.
This build's oldest and current are both 14.

```sh
cladefsctl formats s3://ROOT             # where the bucket is, and what this build reads and writes
cladefsctl ratchet s3://ROOT             # raise it to this build's current (or --storage N)
```

- **Who raises it** is `[bucket] ratchet` in `cladefs.toml`:
  - `"manual"` (the default): only `cladefsctl ratchet` does.
    A new build goes on writing the version the bucket is at, so old and new hosts run side by side, and a host can go back to the build before, until the operator ratchets.
  - `"latest"`: each `cladefsd` raises its bucket to its build's current as it boots, and says so in its log.
    Hosts of an older build then can't read what is written, so upgrade all of a bucket's hosts at once.
- **It only rises.**
  Running hosts follow a ratchet within seconds, with no restart.
- **Refused:** writing to a bucket below what the build writes, by `cladefsd`, `cladefs-gc` or `cladefsctl` alike, until it is ratcheted; and any use of one past the build's current.
  Read-only commands (`cladefs-gc --dry-run`, `cladefsctl formats`) work below it.
- **A bucket at a version this build doesn't read is refused** at boot, untouched, by a ratchet too.
  One at 13 is [converted](#converting-a-bucket-of-storage-version-13).
  One at a version it reads but no longer writes is ratcheted once, with every host of an older build stopped (or boot with `ratchet = "latest"`).
- **Old objects in it start with a warning.**
  If `storage_versions` lists a version this build doesn't read, though the bucket is past it, the daemon logs a warning and starts.
  New cells work; an old cell is refused by name when it is read, and `cladefs-gc` leaves it alone.

**Formats of this build (storage version 14):**

| Format | Versions | On a mismatch |
|---|---|---|
| VM process ↔ daemon wire (`cladefs_wire::VERSION`) | `45` (not frozen, exact) | Upgrade `cladefsd`, Firecracker, and `libsqlite_cladefs_ext.so` together. A mismatch fails `OPEN` with `EPROTONOSUPPORT`. |
| Virtio device protocol (`VIRTIO_EXTENT_VERSION`) | `10` (not frozen, exact) | Guest `virtio_extent` driver and Firecracker must match, and restored snapshots must match the VMM's protocol version. |
| Bucket layout (`bucket_cell::layout::FORMAT`) | Frozen from `46` | Refused by name (`ENOTSUP`). |
| Bucket metadata (`bucket_cell::metadata::FORMAT`) | Frozen from `1` | Refused at open. Unknown fields are read past and kept. |
| Bucket events (`bucket_cell::events::FORMAT`) | Frozen from `1` | Global control-plane bucket events. |
| WAL loss declarations (`bucket_cell::wal_loss::FORMAT`) | Frozen from `2` | The declaration authorizes nothing. |
| Cell directories (`local_cell::layout::FORMAT`) | Frozen from `22` | WAL slots, segment logs, local checkpoints, ephemeral keys. Refused with `ENOTSUP`. |
| Extent frames (`extent_frame::FORMAT`) | Frozen from `3` | Framed object trailers (`cladefs3`). |
| Block devices (`block_device::format::FORMAT`) | Frozen from `3` | Disk, SQLite, and memory cell B-trees. |
| KMS objects & wrapped keys (`extent_keys::kms`) | Frozen from `bucket` 1, `bucket wrapped` 2, `local`/`real`/`aws`/`openbao` 1 | Refused as unauthentic before calling external KMS. |
| Ephemeral host journal (`cladefs_core::ephemeral_host::FORMAT`) | Frozen from `2` | The `incarnation` an earlier build kept in `[disk].ephemeral_journal`. The daemon removes it at boot, unread. |
| Firecracker snapshot extent state (`virtio_extent::persist::FORMAT`) | Frozen from `3` | The restore is refused. One that names an ephemeral cell, which earlier builds wrote, is read, and its restore refused (`ENOTSUP`). |
| Machine snapshot metadata (`machined`) | Frozen from `2` | The restore is refused. |
| Peer service (`peer.proto`, `cladefsd::peers`) | Each family's range read and version written | Hosts of two builds work together while each reads what the other writes. An ephemeral live migration or a Peer WAL session is refused with `ENOTSUP` otherwise. |

### Converting a bucket of storage version 13

Storage version 14 names the one local directory that is each cell, and dropped the record of a pending hand-over.
This build neither reads nor writes 13, so there is **no rolling upgrade** from it: every host and collector of the bucket stops, and each bucket is converted once, in place.

1. **With the old build, bring every cell into the bucket.**
   Finish or abort each hand-over and promotion.
   A host that crashed as it received a cell has it installed only once that build started there again, so start it on every such host.
   Then no disk of any host has a directory `<disk>/cells/*/.handover-*`: one left holds commits that the bucket may lack.
   Promote or delete every ephemeral cell; `ListEphemeralHosts` lists the hosts that have some.
   Only a build from before 2026-12-26 can promote one (`PromoteEphemeralCell`).
   Then stop every VM, and every `cladefsd` with `SIGTERM`: each must exit `0`, which says that all its commits are uploaded, those with a backup peer among them.
2. **Stop `cladefs-gc`** and its schedule.
3. **See what it would do**, writing nothing, with the environment and `--config` of a host, whose KMS it needs:

   ```sh
   cladefsctl sweep-storage s3://ROOT --dry-run
   ```

   It lists the cells it can't convert, and why: ephemeral, being promoted, being handed over, or with commits at a backup peer.
   For those, start the old build again and go back to step 1.
   It also lists what is left of shredded cells and tenants that no fork reads any more, whose keys are gone: run the old build's `cladefs-gc` until it has deleted that.
   A damaged object, or a KMS that doesn't answer, is listed too: nothing is converted until that object is restored, or deleted with its cell by the old build.
4. **Convert it**, with the same:

   ```sh
   cladefsctl sweep-storage s3://ROOT
   ```

   It stamps each object with the new version and reads it back before writing it, leaving the data and its keys as they are.
   It converts everything once without writing first, as the dry run does, and writes nothing if a single cell or object is blocked: so it reads the whole bucket twice.
   If it is stopped or fails, run it again: it goes on with what is left, and until it is done neither build opens the bucket.
   Convert the root bucket and every other bucket of the system.
5. **Leave each host's disks as they are.**
   The daemon deletes the old build's cell directories (`<disk>/cells`) as it boots, so make sure first that everything in them is in the bucket.
   The part caches (`<disk>/part-cache`) can stay: the daemon drops the old build's objects from them as it boots.
6. **Start the new build** on every host, then `cladefs-gc`.
   Take each cell again as after any host change (`CreateCell` at a higher token).

There is **no way back** to a build of storage version 13 once a conversion has begun writing.
Copy the bucket first if you may need one.

### Sweeping a bucket online (storage 14 to 15)

Storage version 15 (bucket layout 47, WAL loss v3) unifies per-process host identity onto a single odd non-zero 64-bit **boot ID** (`bucket_cell::Host::boot_id`, fresh on every daemon startup and never persisted across restarts) shared across host leases, Peer WAL backups, and ephemeral cells.
Persistent cells record the opening extent daemon's boot ID in `Record::open_host`, clear it to `None` on clean close after all durable commits upload, and answer challenger-writes host leases (`hosts/<id>/{ping,pong}`) so an operator can sweep old storage-14 objects out of a bucket while hosts remain online.

1. **Upgrade all hosts and `cladefs-gc`** to a storage-15 build while the bucket stays at storage 14 (`[bucket] ratchet = "manual"`).
2. **Ratchet the bucket to storage 15:**

   ```sh
   cladefsctl ratchet s3://ROOT
   ```

   Wait until every online daemon has observed storage 15 (new openings write layout 47 with `open_host` set, live pre-ratchet writers wake on the ratchet raise to stamp `open_host`, and `cladefsd` runs an independent per-bucket `HEAD hosts/<id>/ping` loop with zero steady-state PUTs).
3. **Run the online sweeper** (repeat until it exits `0` with `done 1`):

   ```sh
   cladefsctl sweep-storage s3://ROOT --lease-wait 45
   ```

   For each cell whose `<C>head` has `open_host` set, the sweeper sends one challenge to `hosts/<id>/ping` and waits up to `--lease-wait` seconds (default 45, minimum 15) for `hosts/<id>/pong`.
   To protect live pre-ratchet daemons that have not yet observed storage 15 and stamped `open_host`, the sweeper also skips layout-46 heads with `open_host = None` until `metadata.json` is older than `--ratchet-settle` seconds (default 60; set `--ratchet-settle 0` only after confirming every daemon has observed storage 15 or restarted).
   Browser/Worker `cladefs_wasm` clients do not run a background lease poller, so a `cladefs_wasm` writer holding a cell with a layout-46 head or a layout-46 active checkpoint during a sweep will be cleanly fenced, at the end of its open or on its next commit, and must reopen (a `cladefs_wasm` open that has not written its first state yet is skipped).
   Cells confirmed open by a live daemon (including cells with commits yet to upload), together with all of their fork ancestors (and cells with active `ReaderPin`s, `wal_peer`, `ephemeral_owner`, or an in-flight take/handover), are skipped without fencing any live writer.
   Cells whose host timed out (crashed) are reclaimed by bumping their epoch, freezing the crashed epoch, and clearing `open_host`.
   Closed layout-46 cells and cells with active layout-46 checkpoints convert under a conditional CAS on their snapshotted head ETag (fencing delayed pre-ratchet writes and migrating active checkpoints to new immutable keys).
   While any cell is skipped, blocked, or failed, `sweep-storage` leaves `storage_versions` unchanged (`[14, 15]`) and exits non-zero; once all cells close and zero layout-46 objects remain, it shrinks `storage_versions` to `[15]` and exits `0`.
   **A sweep that is killed or fails midway** may leave a cell with its take unfinished: until that take is over, forks of the cell fail and `cladefs-gc` leaves it alone.
   Run the sweep again: the cell's `open_host` names the sweep that stopped, which answers no challenge, so the new run waits `--lease-wait` once and finishes the cell.
   Run one sweep at a time.
   Two at once lose no data: one may take a cell over from the other, which then reports it skipped.
   But if one is killed midway just as the other finishes the bucket, later sweeps exit `0` at once and never see the cell it left: open that cell for writing once and close it.
   A cell reported as `mid-take, and its head does not say by whom` is never finished by a sweep, because a live browser client's take or a hand-over in progress looks the same.
   Builds before 2027-01 left such a cell when their sweep was killed.
   If a cell stays so, open it for writing once, close it, and sweep again.
   `cladefs-gc` skips hosts still named in any cell's `open_host` and reaps unmodified `hosts/<id>/{ping,pong}` objects older than 24 hours once every lease object for that host is stale.

### Running two builds side by side

Under `"manual"`, before the ratchet, old and new hosts work together over `[peers]` (ensure matching mTLS CA or matching `insecure_disable_mtls` on all hosts):

- `GetPart` works across builds transparently.
- A bucket-backed cell that its old host uploaded opens on hosts of either build (VMs restoring snapshots require matching `VIRTIO_EXTENT_VERSION`).
- A hand-over checks that the target reads the index that the source writes, and is refused with `ENOTSUP` otherwise.
  Then move the VM to a host of the same build, or stop it, have its persistent cells uploaded, and delete its ephemeral ones before their host ends.

### What a drain does

On `SIGTERM` the daemon drains (`crates/cladefsd/src/drain.rs`) within `[daemon].drain_secs` (default 60 s):

- health service reports `NOT_SERVING` (bounded to 1 s);
- if this host holds any Peer WAL backup replicas for remote writers, it signals `DrainRequested` on every active `PeerWalStream` (so writers perform zero-pause `B1 -> B2` handoff) and self-drains any orphaned replicas from crashed writers to object storage; its peer gRPC service answers Peer WAL calls alone until the last replica is gone, beside the steps below, which don't wait for it;
- VM sockets and the control API (`UNAVAILABLE`) stop accepting new work, then remote exports (`Serve9p`/`ServeNfs`) and FUSE disk files flush and close;
- any remaining VM connections are closed (VMs exit 158/160), in-flight requests and control and peer calls finish;
- copies of cells this host pulls from another end at once, answering `UNAVAILABLE`, as do live copies it sends, whose stream just ends: none of those cells has moved yet, so they stay with their sources, where the hand-over is aborted, or tried again once this host is back;
- every locally open cell's uploader finishes uploading local commits to object storage, checkpoints if due, clears `Record::wal_peer = None`, drops its backup peer replica, and stops;
- so does that of every cell still open with no VM, one just moved here or quiesced for a hand-over that didn't take it among them, tried again until the deadline if the bucket fails;
- once both are done, clean completion logs `drained in ...: every cell closed` and exits `0`: every commit is in the bucket.
  Timeout logs what remained and exits `1`, as for a replica that no writer releases, whatever became of the host's own cells; so does a cell with commits still not uploaded, named in the log, a cell that closed without its last commits, unless a VM opened it since, and an export or FUSE disk file that didn't close.
  Those commits are gone, on a fixed host too: see [How a host ends](#how-a-host-ends).

### Rolling out a build

A new build is a new pod template, and each host ends and is replaced as [any other](#how-a-host-ends).

1. **Build one image set from one commit:** `cladefsd`, `cladefsctl`, Firecracker and, if used, `libsqlite_cladefs_ext.so`, as [the wire between them](#frozen-formats-and-storage-version-ratchets) is exact.
   Containers of one pod are replaced together, so they never mix.
2. **Compare `VIRTIO_EXTENT_VERSION` with the running build's.**
   If it changed, no VM can move live from an old host to a new one.
   `sandbox-host` must then stop each VM and boot it on a new host from its persistent disks, with the new guest driver, and its RAM is lost.
   Any ephemeral disk must still be handed over while the old host is up, or discarded explicitly, as a new host can't take it from the bucket.
   The same goes for a build that can't take a cell from the running one: `ReceiveCellHandover` then fails with `ENOTSUP`, and the cell stays with its source.
   Builds of before 2027-01 send a cell's files without its index, so no cell or VM moves between them and a later one.
3. **Leave `[bucket] ratchet` at `"manual"`,** the default: old and new hosts run side by side for the whole rollout.
   Under `"latest"`, the first new pod cuts off every old host.
4. **Apply the template and watch:** `cladefsd_build_info{commit="..."}` on each new host, the VMs left on old ones, and any host whose drain failed.
   Kubernetes doesn't wait for a host that is ending: it goes on to the next as soon as the replacement is ready, so many can be moving their VMs at once, past `maxSurge`.
   The control plane has to limit the moves across all of them, and the nodes need room for the old hosts and the new.
   Move VMs only to hosts of the new build: any other is about to end too.
5. **Upgrade `cladefs-gc`** to the same build.
6. **Ratchet:** once every host and `cladefs-gc` runs the new build, `CladefsdBuildsDiffer` is clear and you no longer need to go back, run `cladefsctl ratchet <BUCKET_URL>`.

A build whose notes say that it can't share a bucket with the one before needs every old host gone before the first new one starts.
That is a `Recreate` rollout: stop every VM first.

### Upgrading a fixed host

Host by host if every host has `[bucket] ratchet = "manual"`, the default; under `"latest"`, or to a build whose notes say so, all hosts and `cladefs-gc` together.

1. **Cordon the host:** stop the scheduler from placing new VMs on it.
2. **Move or stop its VMs:** live, as in [Moving a host's VMs](#moving-a-hosts-vms), or stop them and [start them elsewhere from their disks](#starting-a-stopped-vm-on-another-host).
   Confirm `/metrics` reports `cladefsd_connections 0`.
3. **Stop `cladefsd` with `SIGTERM`** and wait for its drain.
   **Go on only if it exited `0`.**
   The new daemon deletes what the old one left of its cells, commits that the bucket lacks included.
   If an older build, of before 2027-01, exited `1`, start that build again and drain it once more: it alone still reads its cells from the disk.
4. **Bring the host to what the new build requires** (once, coming from a build without shared reclaim, whose `--doctor` takes no `--daemon`, or on a host whose config sets `[memory].bytes`, which older builds took for a reason to check none of it):
   - Turn every swap off but zram's ([how](#host-prerequisites-and-cladefsd---doctor)): the new daemon refuses to start beside one on a disk.
   - Remove `MemoryLow=`, `MemoryMin=`, `MemoryHigh=` and `MemoryMax=` from the daemon's unit, its drop-ins and its slice, then `systemctl daemon-reload`.
   - If `[memory].vm_cgroup_delegated = true`, give the daemon's user the `memory.reclaim` of the lowest cgroup over the daemon and its VMs too, beside each VM's own, which was enough before.
   - If that cgroup is the root (the new build's `cladefsd --doctor --daemon PID --vm PID` names it, beside the old daemon too), set `MemorySwapMax=0` on any other service of the host whose memory must not be swapped out.
5. **Install the new binaries in lockstep:** upgrade `cladefsd`, `cladefsctl`, `cladefs-gc`, `libsqlite_cladefs_ext.so` (if used), and Firecracker together from the same build commit using your deployment system.
   Boot new VMs with a matching guest driver.
6. **Start `cladefsd` and verify:** run `cladefsd --doctor` with the daemon's config, check health (`SERVING`), `cladefsd_build_info{commit="..."} 1` on `/metrics`, and `cladefsctl formats <BUCKET_URL>`.
   Re-issue `Grant` for every tenant (grants do not persist across restarts).
7. **Uncordon the host** and migrate/schedule VMs back (`cladefsd_vm_build_info` confirms VMs are running on the new Firecracker build).
8. **Ratchet (under `"manual"`):** once **every** host and `cladefs-gc` runs the new build, `CladefsdBuildsDiffer` is clear and you no longer need to go back, run `cladefsctl ratchet <BUCKET_URL>`.

### Rolling back

- **Before the bucket is ratcheted:** roll out the previous build in the same way, as it reads everything the new one wrote.
- **After:** a build whose current storage version is below the bucket's refuses it at boot.
  Under `ratchet = "latest"` that is as soon as the new build has booted once.
