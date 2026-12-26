# Guest kernel patch series

Patches applied on top of the pinned Amazon Linux 6.18 kernel release (`scripts/lib/guest-kernel-release.sh`) when building the cladefs guest kernel.

The apply order is duplicated in two places and checked against this table by `scripts/tests/test_build_guest_kernel.py`:

- `scripts/build-guest-kernel.sh` (native / hotbed kernel builds)
- `tools/bazel/guest_kernel.bzl` (Bazel kernel target)

## Origins

- **`project`** — cladefs-specific kernel subsystems (`virtio_extent`).
- **`cladefs-generic`** — generic Linux kernel fixes written by cladefs; not yet upstream.
- **`upstream`** — backports of commits already in mainline Linux (and/or 6.18 stable), carried only until the pinned Amazon Linux release includes them.

## Series

| Patch | Origin | Upstream / Tracking | Summary |
|---|---|---|---|
| `0003-virtio-extent.patch` | `project` | doc-4 | Wires in `drivers/virtio_extent` and `include/linux/virtio_extent.h` (cladefs extent-store virtio device). |
| `0011-dax-a-folio-put-for-good-keeps-no-share-count.patch` | `cladefs-generic` | TASK-152; upstream 7.1 `59eb73b98ae0` / `3fc3ebf40b5c` (not in 6.18) | Clears `folio->share = 0` before the order-0 early return in `dax_folio_put` (functionally identical to upstream `dax_folio_reset_order()` without the 7.1 `fsdev` refactor). Drop once base kernel >= 7.1 or backported to 6.18. |
| `0016-dax-ops-flush-hook.patch` | `cladefs-generic` | F_DISK dirty tracking | Adds optional `dax_operations->flush` hook invoked by `dax_flush()` and `dax_copy_from_iter()`, and flushes copy-around/unshare destinations in `fs/dax.c`. |
| `0017-dax-flush-dirty-entries-before-layout-break-delete.patch` | `cladefs-generic` | board 17386 | Flushes dirty DAX entries before `dax_delete_mapping_range()` in `dax_break_layout()` and `dax_break_layout_final()` so `fallocate`/`ftruncate`/eviction never drop `dax_flush()` dirty tracking for `MAP_SHARED` writes. |
| `0018-dax-downgrade-pmd-entry-on-pte-cow-write-fault.patch` | `cladefs-generic` | v6 1/3, not yet public (from `dc802643f13e` on v7.4-rc5) | Splits a locked real PMD entry in place (`xas_try_split()`) to a locked order-0 `DAX_EMPTY` before a PTE CoW write fault inserts its entry, so siblings and `nrpages` stay right. Drop once upstream and in the base kernel. |
| `0019-dax-revert-cow-entry-on-fault-failure.patch` | `cladefs-generic` | v6 2/3, not yet public (from `9228e2cc5698` on v7.4-rc5) | Reverts a CoW entry to locked `DAX_EMPTY` when the fault fails after `dax_insert_entry()`, advances the PMD iterator only on `!(ret & VM_FAULT_ERROR)`, hardens `dax_insert_pfn_mkwrite()`. 6.18: `iomap_iter_advance()` takes `&length`. |
| `0020-dax-do-not-replace-existing-shared-entry-on-read-faults.patch` | `cladefs-generic` | v6 3/3, not yet public (from `c93c18bb0788` on v7.4-rc5) | Leaves an existing shared entry and other mappings intact on read faults when it covers iomap's PFN (`dax_entry_covers_pfn()`); replaces (downgrading a PMD) a stale one. TASK-152: reads of shared blocks no longer ping-pong. Needs 0018 and 0019. |
| `0021-mm-page-reporting-let-nr-page-orders-pause-reporting.patch` | `cladefs-generic` | board 18689; not yet sent (`Fixes: aebb02ce8b36`) | Lets `page_reporting_order` be `NR_PAGE_ORDERS` again, as kernel-parameters.txt documents, which pauses free page reporting, and starts a pass when the order is lowered, so a guest booted paused reports its free memory only when the host has it lower the order (an idle VM). Drop once upstream and in the base kernel. |
| `0022-dax-wait-for-folio-idle-before-disassociating.patch` | `cladefs-generic` | board 19256; not yet sent (`Fixes: 38607c62b34b`) | Serializes `folio->mapping`/`folio->share` across reflinked mappings with `dax_folio_locks[]` and atomically checks via `dax_try_disassociate_entry()` before `dax_downgrade_pmd_entry()` or `dax_insert_entry()` disassociates a folio; if live references remain (deferred `mmu_gather` put or GUP pin), aborts iomap, drops DAX/XFS/`mmap_lock` locks, waits interruptibly/killably on `&folio->page`, and returns `VM_FAULT_RETRY` (including via `wp_pfn_shared()`). Drop once upstream and in the base kernel. |
| `0023-xfs-dax-keep-page-faults-out-of-a-cow-write.patch` | `cladefs-generic` | board 17980, board 17906; not yet sent (`Fixes: ea6c49b784f0`, `38607c62b34b`) | Holds `XFS_MMAPLOCK_EXCL` from `iomap_begin` to `iomap_end` of a DAX `write(2)` to an inode that may share extents, with its buffer faulted in beforehand (or bounced), so that no page fault copies the old block over what the write wrote. Unmaps the range before dropping its DAX entries, flushing dirty ones and waiting for pinned folios, and fills the rest of a page a short copy stops in from the source. Needs 0022. Zi Yan's "mm/truncate: unmap DAX entries before invalidating them" (2026-11-06, not merged) covers the unmapping alone. Drop once upstream and in the base kernel. |
| `0024-fs-dax-recheck-a-pinned-folio-that-was-mapped-again.patch` | `cladefs-generic` | board 17980; not yet sent (`Fixes: 38607c62b34b`) | Bounds each sleep on a referenced folio (`dax_break_layout()`, `dax_wait_busy_folio()`, `dax_wait_busy_folio_idle()`) by `DAX_BUSY_RECHECK`, after which the waiter unmaps the folio again and looks again: a mapping holds a reference too, so once another task has mapped a pinned folio again, the last pin's put wakes nobody, and a truncate, `write(2)` or fault slept for as long as that task ran. Mainline hangs the same way in truncate and fallocate. XFS's and ext4's callbacks are bounded; fuse's, which no cladefs guest uses for DAX, still sleeps unbounded. Needs 0023. Drop once upstream and in the base kernel. |
| `0025-mm-filemap-annotate-lockless-reads-of-mapping-nrpages.patch` | `cladefs-generic` | board 19678; upstream lore v3 `Reviewed-by: Jan Kara` (dropped from `mm-new` as `[to-be-updated]`, not yet in mainline or 6.18 stable) | Uses `READ_ONCE(mapping->nrpages)` in `mapping_needs_writeback()` and annotates its two lockless hint callers (`filemap_write_and_wait_range()`, `file_write_and_wait_range()`) with `data_race()` so KCSAN does not flag benign races with `xa_lock`-protected updates such as `fs/dax.c:grab_mapping_entry()`. Drop once upstream and in the base kernel. |
| `0026-xfs-dont-read-ahead-past-the-end-of-the-target-in-log-recovery.patch` | `cladefs-generic` | board 19703; not yet sent | Skips, in `xlog_buf_readahead()`, blocks past the end of the target: recovery reads ahead a growfs transaction's buffers before it replays the superblock's, which is what extends the target, so a crash soon after a grow made the next mount warn and dump stacks (xfs/609). Replay still reads and checks them. Drop once upstream and in the base kernel. |
| `0027-xfs-assert-a-new-size-of-the-data-fork-alone.patch` | `upstream` | board 19761; mainline `e942498385bf`, 6.18 stable `d4e0f75acf26` | Compares the new size with the file's in `xfs_itruncate_extents_flags()` for the data fork alone: 6.18.65 truncates an attribute fork to a block first, which stopped a kernel with `XFS_DEBUG` as it freed a small file with such attributes (generic/051). Release kernels compile the check out. Drop once the base kernel has it (6.18.66 or later). |
| `0028-ext4-zero-the-block-past-the-old-end-before-an-appending-dax-write.patch` | `upstream` | board 20298; mainline `3f60efd65412` (7.1), not in 6.18 stable | Zeroes the rest of a file's last block before a DAX `write(2)` that starts past its end: a store through a mapping past the end of the file, in that block, otherwise became the file's data (generic/363, generic/794). The DAX path alone, as 6.18's buffered writes zero it already. Drop once the base kernel has it (7.1 or later, or a 6.18 that took it). |
| `0029-ext4-zero-the-block-past-the-end-before-a-dax-shift.patch` | `cladefs-generic` | board 20298; not yet sent, mainline 7.4 lacks it | Zeroes the rest of a file's last block before `FALLOC_FL_COLLAPSE_RANGE` and `FALLOC_FL_INSERT_RANGE` move it, on a DAX file, which has no writeback to do so: a store through a mapping past the end of the file, in that block, otherwise moved along and showed in every mapping made since (generic/363). Drop once upstream and in the base kernel. |

### 0018-0020 and `F_DISK` dirty tracking

0018 and 0019 clear an entry's dirty marks without `dax_flush()` when a page of it carries `PageHWPoison`, when the device is dead, or when copy-around failed with `-EIO` (a short `copy_mc_to_kernel()`), recording `-EIO` on the mapping instead.
With 0016's `->flush` hook that would drop the range from `F_DISK`'s dirty tracking, healthy pages included, as 0017's case did.
None of them fires in cladefs's guest: `CONFIG_MEMORY_FAILURE` is off on both architectures, so no page carries `PageHWPoison`, and a short `copy_mc_to_kernel()` needs a machine check in the guest, which Firecracker never injects; a dead device has no disk left to track.
Turning `MEMORY_FAILURE` on, or a VMM that forwards memory errors, makes them reachable: then record the range through the hook where the arch writeback is skipped.

`dax-disk-xfs-cow` (`guest/tests/test_cases/src/test_dax_disk_cow.rs`) runs the series' own test program on `/dev/vext0`: all its cases on the release kernel but for fault injection; on the debug kernel, fault injection (failslab, fail_page_alloc) and, remounted under XFS_DEBUG's `always_cow`, the dirty-entry cases (`--dirty-pmd`), every case required to run.
A second VM checks, from the host's copy, every file the cases keep (`--keep`, `--check-kept`): their last round's, racing and fault-injection cases' included.
`dax-disk-ext4-faults` runs its cases that share no extents (`--unshared`) on ext4: a truncate that waits for a pin (0024), stores into a 2 MiB entry, and fsyncs racing faults (0025).
`--only-invrace` races `write(2)` with page faults on the range it is writing (0023), 200 rounds of each way to lose data; `--rounds N` sets how many, to measure a kernel's rate.

## Maintaining this series

When adding, removing, or reordering a patch:

1. Update the `commit` list in `scripts/build-guest-kernel.sh`.
2. Update the patch loop in `tools/bazel/guest_kernel.bzl`.
3. Update the **Series** table above (including the upstream commit and drop condition for `upstream` backports).
4. Run `bazel test //scripts/tests:test_build_guest_kernel` to verify all lists match.
