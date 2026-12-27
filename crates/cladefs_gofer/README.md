# `cladefs-gofer`

A per-sandbox gVisor gofer (LISAFS over a Unix socket, `flipcall` channels) that attaches the ext4 of a cladefs cell to an unmodified gVisor (`runsc`) sandbox.
It needs no change to `cladefsd` or to gVisor's Sentry.

## Architecture

1. **Tenant boundary and GPL-2.0 isolation, as with Firecracker:** `cladefs-gofer` is a BSD-3-Clause host process, one per sandbox, that spawns the standalone GPL-2.0 helper `cladefs-unkernel-dax` (`//gpl:cladefs-unkernel-dax`, built from `gpl/unkernel` and `gpl/wabt`).
   In the helper, `ExternalDaxDisk` connects to `cladefsd`'s tenant VM socket (`cladefs_wire::CellClient` with a `CustomStage`) and maps the tenant's sealed slab arenas zero-copy into its 1 TiB linear memory (`WASM_RT_DAX`), up to `cladefs_core::protocol::MAX_WINDOW` (512 GiB).
2. **A fused guest, no initramfs:** the in-guest LISAFS server (`cladefs-guest lisafsd`, Rust compiled for wasm64) is linked into the unkernel kernel and compiled with it by `wasm2c`.
   The helper boots straight into `cladefs-guest lisafsd --dax-disk /dev/kwdax0` on its CPUs (`--cpus`, each a thread of the helper), mounts the ext4 `dax=always`, grows it to `/dev/kwdax0`'s capacity when mounted read-write (as Firecracker guests run `resize2fs` on `/dev/vext0`), and serves LISAFS over `AF_VSOCK`.
3. **Host-side `FIEMAP` direct reads:** the gofer caches verified `STATX_ATTR_DAX` physical extent maps (`FS_IOC_FIEMAP`) per inode, 131,072 extents (about 4 MiB) at most in all, and serves regular files' `PRead`s from the helper's zero-copy DAX mapping (`--dax-read-fd`) without entering the guest kernel.
   The ext4 in the guest stays the single source of truth for metadata, writes and `fsync`.
4. **One atomic commit per `fsync`:** `ExternalDaxDisk` advertises `DAX_F_ATOMIC_COMMIT`, so that `kwdax` coalesces the `REQ_PREFLUSH | REQ_FUA` writes of ext4's journal into one `cladefsd` commit per `fsync`.

## Building

```sh
# 1. The host gofer (BSD-3-Clause)
bazel build --config=release //crates/cladefs_gofer:cladefs-gofer

# 2. The GPL-2.0 DAX helper, with the in-guest LISAFS server fused into its kernel
git submodule update --init gpl/unkernel gpl/wabt
bazel build //gpl:cladefs-unkernel-dax

# 3. End-to-end VM test (fails hard if cladefs-unkernel-dax or e2fsprogs is missing)
bazel test --config=release //crates/cladefs_gofer:gofer_vm_e2e_test
```

## Running

```sh
# Serve a cell's ext4 over a LISAFS Unix socket (or pass --io-fd N for a pre-connected socketpair)
cladefs-gofer \
  --vm-socket /run/cladefsd/vm.sock \
  --cell 0000000000000000/cell-id \
  --kernel bazel-bin/gpl/cladefs-unkernel-dax \
  --listen /run/sandbox/cladefs-data.sock
```

`--cell TENANT/CELL@VERSION` serves a version of the cell, and requires `--read-only`.

The gofer confines itself once its endpoint is open and its helper is running (see "Confinement" below).

Attach the socket to unmodified `runsc` (`--platform=systrap --directfs=false`) by passing the connected client end of `/run/sandbox/cladefs-data.sock` in `sandbox.Args.IOFiles` alongside `lisafs:none` in `GoferMountConfs`, `runsc`'s standard gofer mount convention.

Set `CLADEFS_GOFER_STATS=1` to log cold-boot stage timings (`vm_init_ms`, `guest_ready_ms`) and `FIEMAP` bypass counters on exit.

## Confinement

The gofer parses what a tenant controls: LISAFS from its client (the sandbox's Sentry), LISAFS from `cladefs-guest lisafsd` in a guest that a crafted ext4 can take over, and `FIEMAP` extent maps that drive its DAX reads.
So it confines itself, as its helper does, and a compromised gofer reaches neither another tenant's sandbox nor the host:

1. **First, before it opens anything**, it closes every descriptor it was handed except `--io-fd` and the helper's binary, if `--kernel` names it as a descriptor (`/proc/self/fd/N` or `/dev/fd/N`), which it closes once the helper is spawned.
2. **Once its endpoint is open** (`--listen` bound, or `--io-fd` taken) **and its helper is spawned**, before the guest mounts the tenant's disk and speaks, every thread of it is held for good to a seccomp allowlist (`confine::Role::Gofer`, `crates/confine`), with `PR_SET_NO_NEW_PRIVS` set.
   The allowlist covers I/O on what it holds, sealed shared memory, its own threads, `accept` on its listener alone, signalling its helper through the pidfd it opened when it spawned it (never by pid, which a recycled pid would aim at another process), and reaping its own children.
   Everything else fails with `EPERM`:
   - opening or `stat`ing a path, `connect`, `bind`
   - any socket except an `AF_UNIX` stream or sequenced-packet pair (a datagram socket sends to whatever socket an address names)
   - `execve`, a process or a namespace
   - `ptrace` and `process_vm_readv`
   - signals to another process, `F_SETOWN`, `io_uring`, and any `ioctl` except asking a descriptor's terminal mode or size and making it non-blocking

   A call of another architecture kills it.
   A refused call is reported once on its standard error (`confine: refused system call N`): a call the allowlist misses on a rare path then fails there, not the whole sandbox, and is seen.
   Tests run it strict (`CLADEFS_CONFINE_STRICT=1`), so that such a call kills it.
3. **Its helper**, `cladefs-unkernel-dax`, is spawned with an environment of diagnostics alone, no descriptor except those its flags name, and no new privileges.
   It is killed when the gofer dies, and confines itself (`confine::Role::DaxHelper`) before its guest boots.

If confinement fails, the gofer stops its helper and exits 1.
It never serves unconfined.
Confinement needs no privilege: no capability, no user namespace.
It works as the jailer's unprivileged user, so a host need not hand the gofer pre-made namespaces or descriptors.
It only needs a Linux kernel with seccomp filters and `close_range` with `CLOSE_RANGE_CLOEXEC` (5.11 or later).

`--unconfined` skips the seccomp step for a test or a debugging session alone, and says so loudly on every start.
`--root DIR` serves a host directory from the gofer itself, which it can't confine to that directory, so it needs `--unconfined`: it is for tests of gVisor interop, never for a tenant.

`--io-fd` must be a connected stream socket: the gofer refuses any other.

What a launcher still owes it: an environment without credentials.
The gofer can't scrub what it was started with from its own memory.
It hands its helper none of it.

## Memory bounds and cgroup `memory.max`

The gofer and its helper bound each large consumer of a sandbox's memory:

| Component | Default bound | Notes |
| --- | ---: | --- |
| Guest RAM (`--memory-mib`) | 256 MiB | Paged in on demand (typically 15–40 MiB) |
| Private DAX pages (`--dax-private-mib`) | 64 MiB | Clean private pages and uncommitted dirty bytes together. Past the cap, clean pages are reclaimed first, off the `fsync` path (a read faults them in again zero-copy from `cladefsd`'s shared arenas), and dirty bursts are flushed and reclaimed down to 75% of it. `0` disables reclaim |
| DAX metadata (`state_table`, `dirty_list`, `commit_pfns`) | Lazy `alloc_zeroed` | Disk capacity never touched costs no RSS |
| Host transport and caches | <= 48 MiB | `flipcall` 4×1 MiB, `FIEMAP` cache <= 4 MiB, `cladefs_wire`'s 32 MiB transfer budget. Shared arena pages are read-only file-backed mappings charged to `cladefsd`'s cgroup, not the gofer's |

Set the sandbox's cgroup to at least (`cladefs-gofer --help` says the same):

```text
memory.max >= memory_mib + dax_private_mib + 320 MiB
```

The 320 MiB covers the helper's compiled guest and runtime, the transport and caches, a single turn's burst of writes before reclaim runs, the DAX metadata and the kernel's page tables.

- Default flags (`--memory-mib 256 --dax-private-mib 64`): **`memory.max = 640 MiB`**.
- Compact sandboxes (`--memory-mib 128 --dax-private-mib 64`): **`memory.max = 512 MiB`**.
