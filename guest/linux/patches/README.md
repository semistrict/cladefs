# Guest kernel patch series

Patches applied on top of the pinned Amazon Linux 6.18 kernel release (`scripts/lib/guest-kernel-release.sh`) when building the cladefs guest kernel.

The apply order is duplicated in two places and checked against this table by `scripts/tests/test_build_guest_kernel.py`:

- `scripts/build-guest-kernel.sh` (native / hotbed kernel builds)
- `tools/bazel/guest_kernel.bzl` (Bazel kernel target)

## Origins

- **`project`** — cladefs-specific kernel subsystems (`virtio_extent`) and simulation patches (Falsim).
- **`cladefs-generic`** — generic Linux kernel fixes written by cladefs; not yet upstream.
- **`upstream`** — backports of commits already in mainline Linux (and/or 6.18 stable), carried only until the pinned Amazon Linux release includes them.

## Series

| Patch | Origin | Upstream / Tracking | Summary |
|---|---|---|---|
| `0003-virtio-extent.patch` | `project` | doc-4 | Wires in `drivers/virtio_extent` and `include/linux/virtio_extent.h` (cladefs extent-store virtio device). |
| `0016-dax-ops-flush-hook.patch` | `cladefs-generic` | F_DISK dirty tracking | Adds optional `dax_operations->flush` hook invoked by `dax_flush()` and `dax_copy_from_iter()`, and flushes copy-around/unshare destinations in `fs/dax.c`, which only an old XFS disk reaches. |
| `0017-dax-flush-dirty-entries-before-layout-break-delete.patch` | `cladefs-generic` | board 17386 | Flushes dirty DAX entries before `dax_delete_mapping_range()` in `dax_break_layout()` and `dax_break_layout_final()` so `fallocate`/`ftruncate`/eviction never drop `dax_flush()` dirty tracking for `MAP_SHARED` writes. |
| `0021-mm-page-reporting-let-nr-page-orders-pause-reporting.patch` | `cladefs-generic` | board 18689; not yet sent (`Fixes: aebb02ce8b36`) | Lets `page_reporting_order` be `NR_PAGE_ORDERS` again, as kernel-parameters.txt documents, which pauses free page reporting, and starts a pass when the order is lowered, so a guest booted paused reports its free memory only when the host has it lower the order (an idle VM). Drop once upstream and in the base kernel. |
| `0024-fs-dax-recheck-a-pinned-folio-that-was-mapped-again.patch` | `cladefs-generic` | board 17980; not yet sent (`Fixes: 38607c62b34b`) | Bounds each sleep on a referenced folio in `dax_break_layout()` by `DAX_BUSY_RECHECK`, after which the waiter unmaps the folio again and looks again: a mapping holds a reference too, so once another task has mapped a pinned folio again, the last pin's put wakes nobody, and a truncate or `fallocate` slept for as long as that task ran. Mainline hangs the same way. XFS's and ext4's callbacks are bounded; fuse's, which no cladefs guest uses for DAX, still sleeps unbounded. Drop once upstream and in the base kernel. |
| `0025-mm-filemap-annotate-lockless-reads-of-mapping-nrpages.patch` | `cladefs-generic` | board 19678; upstream lore v3 `Reviewed-by: Jan Kara` (dropped from `mm-new` as `[to-be-updated]`, not yet in mainline or 6.18 stable) | Uses `READ_ONCE(mapping->nrpages)` in `mapping_needs_writeback()` and annotates its two lockless hint callers (`filemap_write_and_wait_range()`, `file_write_and_wait_range()`) with `data_race()` so KCSAN does not flag benign races with `xa_lock`-protected updates such as `fs/dax.c:grab_mapping_entry()`. Drop once upstream and in the base kernel. |
| `0028-ext4-zero-the-block-past-the-old-end-before-an-appending-dax-write.patch` | `upstream` | board 20298; mainline `3f60efd65412` (7.1), not in 6.18 stable | Zeroes the rest of a file's last block before a DAX `write(2)` that starts past its end: a store through a mapping past the end of the file, in that block, otherwise became the file's data (generic/363, generic/794). The DAX path alone, as 6.18's buffered writes zero it already. Drop once the base kernel has it (7.1 or later, or a 6.18 that took it). |
| `0029-ext4-zero-the-block-past-the-end-before-a-dax-shift.patch` | `cladefs-generic` | board 20298; not yet sent, mainline 7.4 lacks it | Zeroes the rest of a file's last block before `FALLOC_FL_COLLAPSE_RANGE` and `FALLOC_FL_INSERT_RANGE` move it, on a DAX file, which has no writeback to do so: a store through a mapping past the end of the file, in that block, otherwise moved along and showed in every mapping made since (generic/363). Drop once upstream and in the base kernel. |
| `0030-x86-fpu-mark-x87-and-sse-in-use-for-falsim.patch` | `project` | board 20363; `semistrict/falsim` `guest/linux/falsim-xstate.patch` | Marks x87 and SSE as in use in `init_fpstate` and in every `os_xsave()` call, filling in their init values when omitted, so cladefs VMs inside Falsim replay identically on Intel hosts where `XINUSE` can differ across runs and core types. |

## What tests them

`dax-disk-faults` (`guest/tests/test_cases/src/test_dax_disk_faults.rs`) runs a truncate that waits for a pin (0024), stores into a 2 MiB entry, and fsyncs racing faults (0025).
`dax-disk-dirty-tracking` and `dax-disk-go-link` check 0016 and 0017, and xfstests' generic/363 and generic/794 0028 and 0029.

## Patches that went with XFS

Eight patches more kept XFS's shared extents (reflinks) right under DAX, or its log: they went when disks became ext4, which shares no extents (`dead-ends/xfs-reflink-disks.md`).
The kernel still has XFS, for the disks made before, and nothing tests it: a file there that shares extents with another (`cp --reflink`) can lose or corrupt data under DAX.
A filesystem that is to share extents under DAX needs them back.

## Maintaining this series

When adding, removing, or reordering a patch:

1. Update the `commit` list in `scripts/build-guest-kernel.sh`.
2. Update the patch loop in `tools/bazel/guest_kernel.bzl`.
3. Update the **Series** table above (including the upstream commit and drop condition for `upstream` backports).
4. Run `bazel test //scripts/tests:test_build_guest_kernel` to verify all lists match.
