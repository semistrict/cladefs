# `cladefs-gofer`

Per-sandbox gVisor LISAFS/flipcall gofer attaching a CladeFS XFS cell to an unmodified gVisor (`runsc`) sandbox with zero changes to `cladefsd` or gVisor's Sentry.

## Architecture

1. **Tenant boundary (same as Firecracker):** `cladefs-gofer` runs as a per-sandbox host process connecting to `cladefsd`'s existing tenant VM socket (`cladefs_wire::CellClient` + `CustomStage`), mapping sealed tenant slab arenas zero-copy into `v8_wasm`'s `memory64` DAX window (`ExternalDaxDisk`).
2. **Self-contained minimal PID 1 `unkernel` guest:** `cladefs-gofer` synthesizes an in-memory `newc` CPIO initramfs containing only `/init` (`cladefs-lisafsd` static `musl-aarch64` binary), boots `unkernel` directly into `cladefs-lisafsd --init-xfs /dev/kwdax0`, mounts XFS `dax=always`, automatically grows the XFS to `/dev/kwdax0`'s capacity when mounted RW (matching Firecracker guests' `xfs_growfs` on `/dev/vext0`; board 17006), and serves LISAFS over `AF_VSOCK`. No `base.cpio` or busybox image is required.
3. **Host-side `FIEMAP` direct-read bypass:** `cladefs-gofer` caches verified `STATX_ATTR_DAX` physical extent maps (`FS_IOC_FIEMAP`) per inode (globally bounded to 131,072 extents / ~4 MiB) and satisfies regular-file `PRead`s directly from host DAX memory across all CPUs (~98.6% hit rate), while XFS inside `unkernel` remains the single source of truth for metadata, writes, and `fsync`.
4. **Single-commit atomic `fsync`:** `ExternalDaxDisk` advertises `DAX_F_ATOMIC_COMMIT` so `kwdax` coalesces XFS's `REQ_PREFLUSH | REQ_FUA` iclog writes into one atomic `cladefsd` commit per `fsync` (board 17008).

## Building

```sh
# 1. Static in-guest LISAFS server (runs inside unkernel's aarch64 Wasm64 guest)
bazel build --config=musl-aarch64 //crates/cladefs_lisafs_guest:cladefs-lisafsd

# 2. Host gofer binary with in-process V8
bazel build --config=release --config=v8 //crates/cladefs_gofer:cladefs-gofer

# 3. unkernel Wasm64 DAX kernel (hermetic Bazel build — caches Linux 7.3.4, LLVM 22.1.8, Zig 0.16.0, and patched wasm-ld)
bazel build //gpl:unkernel-vmlinux-dax
```

## Running

```sh
# Serve a CladeFS XFS cell over a LISAFS Unix socket (or pass --io-fd N for a pre-connected socketpair)
cladefs-gofer \
  --vm-socket /run/cladefsd/vm.sock \
  --cell 0000000000000000/cell-id \
  --kernel bazel-bin/gpl/out/vmlinux-dax/vmlinux \
  --lisafsd-bin bazel-bin/crates/cladefs_lisafs_guest/cladefs-lisafsd \
  --wasm-cache /var/cache/cladefs-gofer/unkernel.v8cache \
  --listen /run/sandbox/cladefs-data.sock
```

Attach the socket to unmodified `runsc` (`--platform=systrap --directfs=false`) by passing the connected client end of `/run/sandbox/cladefs-data.sock` in `sandbox.Args.IOFiles` alongside `lisafs:none` in `GoferMountConfs` (matching `runsc`'s standard gofer mount convention).

Set `CLADEFS_GOFER_STATS=1` to log cold-boot stage timings (`vm_init_ms`, `guest_ready_ms`, `wasm_cache_hit`) and `FIEMAP` bypass counters on exit.

## Shared `--wasm-cache` concurrency (board 17010)

Multiple concurrent `cladefs-gofer` processes — including per-sandbox gofers running in separate Linux PID namespaces — can safely share a single `--wasm-cache PATH` file:

- **Atomic publish:** writes go to a uniquely named sibling temp file created with OS random entropy (`getrandom(2)`) and `O_CREAT | O_EXCL` (`create_new(true)`), flushed via `sync_all()`, and atomically moved into place with POSIX `rename()`.
- **Tolerant readers:** concurrent readers see either the previous complete inode or the newly renamed complete inode (never a partial write). Every load validates the `CLDWASM1` header (`wire_sha256`, `wire_len`, `v8_version`) and the SHA-256 digest of the serialized native-code payload; any missing, truncated, corrupt, or mismatched cache file cleanly falls back to fresh V8 compilation.
- **Early population:** the first cold gofer populates a missing cache file asynchronously right after guest readiness (not only on shutdown), so subsequent sandboxes on the same host hit the cache immediately even while the first sandbox stays running.

## Memory bounds and cgroup `memory.max` (board 17007)

`cladefs-gofer` bounds every major per-sandbox memory consumer internally:

| Component | Default bound | Notes |
| --- | ---: | --- |
| Base process + V8 runtime + compiled `unkernel` Wasm + `WasmJitPool` | ~110–140 MiB | V8 JS heap capped at 64 MiB (`ConfigureDefaultsFromHeapSize`); Wasm code space ~50–80 MiB |
| Guest RAM (`--memory-mib`) | 256 MiB | Demand-paged lazily (~15–40 MiB typical; hard ceiling = `--memory-mib`) |
| Anonymous/private DAX pages (`--dax-private-mib`) | 64 MiB | Clean private COW/zero DAX pages are reclaimed back to `PROT_NONE` off the `fsync` path (re-faulted zero-copy from `cladefsd`'s shared read-only arenas on read); uncommitted dirty bursts past the cap flush and reclaim automatically (`0` disables reclaim) |
| DAX metadata (`state_table`, `dirty_list`, `commit_pfns`) | Lazy `alloc_zeroed` | Untouched disk capacity consumes 0 bytes RSS |
| Host transport & caches (`flipcall` 4×1 MiB, `FIEMAP` cache <= 4 MiB, `cladefs_wire` 32 MiB transfer budget) | <= 48 MiB | Shared `cladefsd` arena pages are read-only file-backed mappings charged to `cladefsd`'s cgroup, not the gofer's |

**Recommended host cgroup `memory.max`:**

```text
memory.max >= memory_mib + dax_private_mib + 256 MiB
```

- Default flags (`--memory-mib 256 --dax-private-mib 64`): **`memory.max = 576 MiB`** (or `640 MiB` with extra headroom).
- Compact sandboxes (`--memory-mib 128 --dax-private-mib 64`): **`memory.max = 448 MiB`** (or `512 MiB` with extra headroom).
