# Testing and measurement

Initialize the pinned submodules with `git submodule update --init`.
Run Bazel commands from the repository root.
[scripts/test.sh](../scripts/test.sh) groups the checks used by CI and selects platform-specific parts.
Set `CLADEFS_TEST_PARTS` to run just the parts you need.

## Pick a check

| Question | Command |
|---|---|
| Does the guest harness select and run cases correctly? | `bazel test //guest/tests/runner:runner_test //guest/tests/test_cases:test_cases_host_test` |
| Do script and workflow tags match the guest registry? | `bazel test //scripts/tests:test_guest_tags` |
| Do the operator examples agree with the daemon? | `bazel test //scripts/tests:test_ops_examples` |
| Do real daemons recover under simulated faults? | `bazel test --config=madsim //crates/cladefs:madsim_test` |
| Do the concurrency and memory-ordering models hold? | `bazel test //:shuttle_loom_unit_tests` |
| Do the protocol models and their mutations behave as expected? | `bazel test //crates/spec_models:all_specs` |

The [madsim world](../crates/cladefs/tests/madsim.rs) runs multiple daemons under one seed.
Add new simulation workloads there.
For example, [the WAL workload](../crates/cladefs/tests/madsim/wal.rs) checks recovery across crashes, backup hand-offs and the loss of either host.
[The Stateright suite](../crates/spec_models/BUILD.bazel) includes the [Peer WAL](../crates/spec_models/src/peer_wal.rs) and [ephemeral hand-over](../crates/spec_models/src/ephemeral.rs) models.
See also [memory ordering](memory-ordering.md).

## Guest cases

The harness tests above exercise the test code itself.
To see which cases boot guests, list the suites from [the case registry](../guest/tests/test_cases/src/lib.rs).

```sh
bazel run //guest/tests/runner:runner -- list --tag e2e
bazel run //guest/tests/runner:runner -- list --tag nightly
bazel run //guest/tests/runner:runner -- list --tag manual
```

The runner accepts case names, tags and `--shard K/N` (one-based).
The end-to-end script defaults to `e2e`.
The runner, agent and harness originated in libkrun ([license](../guest/tests/LICENSE.libkrun)).

| Cases | What they exercise |
|---|---|
| [dax-disk](../guest/tests/test_cases/src/test_dax_disk.rs) | ext4 on `/dev/vext0`, DAX writes and mmap, reset, journal replay, e2fsck and readback. |
| `dax-disk-import-xfs`, `dax-disk-import-ext4` | Mount and check host-imported disk images. |
| `dax-disk-resize`, `dax-disk-snapshot`, `dax-disk-stop-and-restore` | Online growth, snapshot/restore, and a VM stopped on one host and started on another. |
| `dax-disk-post-copy` | A running VM moved straight to another host, its disk by a hand-over and its RAM by post-copy, the source daemon killed after. |
| `dax-disk-zeroes` | Zeroed ranges of every size read zeros after a crash, and growing an ext4 commits almost nothing (`dax-disk-zeroes-profile`, manual, measures what they cost). |
| `dax-disk-trim-profile-64g`, `dax-disk-trim-profile-10t` | Manual: what a discard costs by what its range holds, and an ext4's trim, fresh, again and in use. |
| `dax-disk-fio-powerloss-xfs`, `dax-disk-fio-powerloss-ext4` | `fio` `--verify=xxhash --verify_state_save=1` across `mmap`, `psync`, `io_uring`, `direct=0/1`, `fallocate=native`, 4 KiB–8 MiB, `SIGKILL`, cold restore, fsck and `--verify_only`. |
| `dax-disk-lmdb-crash`, `dax-disk-rocksdb-crash` | Nightly real-world `MAP_SHARED` (LMDB) and `mmap`/`O_DIRECT`/compaction/unlink (RocksDB) multi-`SIGKILL` + cold-restore suites on ext4 with DAX. |
| `dax-disk-xfstests-xfs`, `dax-disk-xfstests-ext4` | Nightly [upstream xfstests](../guest/tests/test_cases/src/test_dax_xfstests.rs): the `dax` group, then `fsx` over 2 MiB extents, with a cold boot's fsck and readback. |
| `dax-disk-xfstests-ext4-broad-1` to `-4` | Nightly xfstests groups `auto`, `quick`, `clone`, `log`, `shutdown` and `resize` on ext4 with `dax`, in four parts. |
| `dax-disk-xfstests-xfs-broad-1` to `-4` | Nightly xfstests groups `quick`, `clone`, `log` and `shutdown` on XFS with `dax=always`, in four parts. |
| `dax-disk-xfs-cow`, `dax-disk-ext4-faults` | The guest kernel's DAX patches: copy-on-write faults and writes on XFS; on both, a truncate waiting for a pinned page, stores into 2 MiB entries, and fsyncs racing faults. |
| `extent-guest-other-version` and the `extent-guest-bad-*` cases | Driver refusal of incompatible versions and malformed configuration. |
| `pgbench-ext4-dax-disk` | PostgreSQL on ext4 with DAX. |
| [shared-reclaim](../guest/tests/test_cases/src/test_shared_reclaim.rs) | A governed daemon short of memory takes the cold side, the cache's or the VM's own RAM, whichever that is, and the VM shares the cache it comes back to rather than hold copies of it. |
| `live-migration-ephemeral-multi-hop`, `live-migration-oversized-ram` | Additional migration cases in `nightly`. |
| `ext4-loop-persists` | Nightly virtio-blk baseline on a loop device, checking readback after a guest reset. |

The xfstests cases fail on any failure not in their `KNOWN_FAILURES`, on a listed test that passes, and on a test that skips itself for a reason not in `KNOWN_SKIPS`.
Never list a bug of ours there, nor one we are likely to hit that upstream has a patch for: fix the one, and backport the other's patch into [the guest kernel's series](../guest/linux/patches/README.md).
The nightly runs the broad cases on guest kernels whose filesystem checks itself, too.
The `ext4-debug` kernel's ext4 checks its free space, its extents and its journal as it changes them.
The `xfs-debug` kernel's XFS checks itself (`XFS_DEBUG`) and can check and repair a mounted filesystem (online scrub), which xfstests then does after each test.
To run one so, build the kernel with `scripts/guest-kernel.sh ext4-debug`, name its path in `CLADEFS_GUEST_KERNEL`, and set `CLADEFS_GUEST_KERNEL_BUILD=ext4-debug`.
Set `CLADEFS_XFSTESTS` to run other tests or groups in one of them, such as `CLADEFS_XFSTESTS=generic/013,clone`.

### Linux and KVM

Use a dedicated KVM host with [the daemon prerequisites](operating.md#host-prerequisites-and-cladefsd---doctor), [image import tools](operating.md#disk-import-host-dependencies) and a container engine.
The harness sets up host memory management and VM cgroups and needs root or noninteractive sudo.
The guest uses the [Firecracker disk configuration](operating.md#booting-a-vm-memory-cell-extent-device-streams-and-dax-pmem-windows).

For an x86-64 host with an unpacked guest artifact bundle from the [nightly workflow](../.github/workflows/nightly.yml), run a single case as follows.
Set `GUEST` to the absolute directory containing `vmlinux` and `artifacts/`.

```sh
CLADEFS_GUEST_KERNEL="${GUEST:?}/vmlinux" CLADEFS_E2E_PREBUILT="$GUEST/artifacts" \
  scripts/test-e2e.sh dax-disk
```

The prebuilt directory must include `artifacts.txt`, the runner, guest agent, Firecracker, daemon, CLI and collector.
A jailed run also needs the jailer.
Use matching artifacts and kernel.
The [nightly workflow](../.github/workflows/nightly.yml) runs shards with [scripts/test-e2e-rustfs.sh](../scripts/test-e2e-rustfs.sh) against S3 on RustFS.
For kernel-only builds on Linux, use `bazel build //guest/linux:vmlinux` (x86-64) or `bazel build //guest/linux:Image` (arm64).

### On Intel, as production

Production runs on Intel Xeon 6, while CI's runners and the usual test hosts are AMD.
Run [scripts/intel-checks.py](../scripts/intel-checks.py) for a change to what the CPU's vendor can decide: KVM's use, the VMM, CPU templates, the guest kernel, or encryption and checksums.
It builds the checkout's unit tests, the VMM's own tests and the nightly guest suite on one of hotbed's usual nodes, rents an Intel node on AWS through `hotbed cloud`, runs them there in copies of that workspace, brings back their logs, and deletes the node.
It costs a few dollars at most, and `hotbed cloud offers --provider aws` has the prices.

On an Intel KVM host of your own, run what it runs there with `scripts/test-cpu.sh intel`, which refuses any other vendor's CPU.
[scripts/test-cpu.sh](../scripts/test-cpu.sh) says why each check is in it, and why the simulations, models and lints are not.
A rented node is itself a virtual machine, so its guests are nested a level deeper than production's: it finds failures, but its timings say nothing about production's.

### Apple Silicon and Hypervisor.framework

The HVF part of [scripts/test.sh](../scripts/test.sh) runs libmachine, its Firecracker-compatible VMM and machined tests.
It expects arm64 Linux guest artifacts in `target/arm64-guest/` (`Image`, `initramfs.cpio` and the XFS `rootfs.img` for machined).
The script checks for skipped tests.
With these artifacts in place, run `CLADEFS_TEST_PARTS=hvf scripts/test.sh`.
The Mac disk uses [the HVF second stage](architecture.md#dax-on-macos).

## Host Linux `kselftests/mm` smoke suite

Before upgrading host kernels (`6.18.x` → `6.19` → `7.x`), validate the upstream Linux MM primitives `cladefsd` and Firecracker depend on (`UFFD_FEATURE_EVENT_REMAP`, `UFFD_FEATURE_WP_UNPOPULATED`, `PAGEMAP_SCAN`, `MADV_HUGEPAGE`, and atomic `mremap(MREMAP_FIXED)`) by running [scripts/test-host-mm.sh](../scripts/test-host-mm.sh) directly or via Bazel:

```sh
bazel test //scripts:host_mm_kselftests
```

This builds and runs `uffd-unit-tests` (`anon` and `shmem`), `uffd-stress`, `pagemap_ioctl`, and `mremap_test` from the kernel release pinned in [guest-kernel-release.sh](../scripts/lib/guest-kernel-release.sh).

## Linux FUSE disk files

On a dedicated Linux host with root access, `/dev/fuse`, loop devices, xfsprogs and util-linux, run `scripts/test-fuse-disks.sh` as root.
It runs the [mount tests](../crates/cladefs/tests/fuse.rs) that the ordinary workspace run skips.
They exercise disk image I/O, writer exclusion and loop-mounted XFS through `volume.img`.

## Measurements

The `manual` tag lists additional cases, including benchmarks.
Select a benchmark by name in the prebuilt Linux invocation above.
`pgbench-ext4-dax-disk` is on `F_DISK`; compare it with the `pgbench-ext4-dax-pmem` and virtio-blk cases, on other devices.
Its forked, density, profile, locks and no-fsync variants are separate cases in [test_pgbench.rs](../guest/tests/test_cases/src/test_pgbench.rs).

`cells-per-host-dax` counts the VMs a host holds.
`cells-per-host-soak` fills a host with VMs that work as sandboxes do (Python, a compiler, git, files and RAM of their own, long sleeps), then holds it full for two hours or `CLADEFS_CELLS_HOLD_SECS`.
`cells-per-host-soak-zygote` does so with VMs restored of one snapshot, which share its RAM in the daemon's cache.
Each fails if a VM reads back anything but what it wrote, if the governor reclaims memory in use over and over, or if the last quarter of the hold is worse than the first.
A run that fails with `starved` was denied CPU time by the machine under its host: its VMs hang then, whatever cladefs does, so run it again where there is room.
Run them with [scripts/full-host-soak.sh](../scripts/full-host-soak.sh), the first of which hotbed's schedule `full-host-soak` does each night, on a machine whose memory it may fill.
They run on hotbed alone, never on GitHub Actions, whose `guest` job only compiles them and runs the harness's unit tests.

Set `CLADEFS_E2E_REPEATS` to a positive count for repeated runs.
[guest_results.py](../scripts/guest_results.py) records each repeat in `CASE/repeat-K.json`, the run in `summary.json`, and its host's CPU in `run.json`.
[budgets.py](../scripts/budgets.py) checks daemon memory and write budgets.
Benchmark and profiling runs worth keeping are recorded in [profiles/](../profiles/SCHEMA.md).
