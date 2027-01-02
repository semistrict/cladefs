// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Native Rust (`aya-ebpf`) guest-kernel eBPF detectors for cladefs Falsim exploration.
//!
//! Declared directly with [`falsim_test::ebpf`] in default hermetic `source` mode (zero
//! `rustup`, nightly Rust, or `bpf-linker` required inside the Bazel build sandbox). Falsim
//! compiles each module once on the host or Hotbed L0 worker, caches the deterministic ELF64
//! object by content hash, and auto-attaches every hook inside `falsim-init` before the guest
//! workload starts and before warm root snapshots are taken.
//!
//! Semantic state slots (disjoint from userspace slots `0..5` in
//! `crates/bucket_cell/src/buggify.rs::state_slot`):
//! - `16` = `EBPF_IO` (`1` = ext4 DIO, `2` = ext4 buffered write, `3` = ext4 buffered read)
//! - `17` = `EBPF_EXT4` (`1` = `punch_hole`, `2` = `sync_file`, `3` = `blkdev_flush`, `4` = error/abort)
//! - `18` = `EBPF_KVM_MMU` (`1` = `kvm_pf`, `2` = `mmu_inval`, `3` = `tdp_retry`, `4` = `pre_fault`)
//! - `19` = `EBPF_UFFD` (`1` = `handle_userfault`, `2` = `mwriteprotect_range`, `3` = `madv`/`split`)

use falsim_test::ebpf::EbpfSpec;

/// Returns the native Aya eBPF detector specs attached to every `cladefsd` host node.
///
/// When `enforce_direct_io` is true (all S3-backed suites), attaches both the general
/// kernel/ext4/KVM/UFFD detector suite and the strict `O_DIRECT` guard that synchronously fails
/// any `cladefsd` ext4 buffered write or read (`filemap_read` on ext4, covering cold reads,
/// readahead, and warm page-cache hits) of at least 512 bytes. Set `enforce_direct_io` false for
/// `vm_crash`, whose local `file:///data/bucket` intentionally uses buffered ext4 I/O.
pub fn host_detectors(enforce_direct_io: bool) -> Vec<EbpfSpec> {
    if enforce_direct_io {
        vec![cladefs_kernel_detectors(), cladefs_direct_io_guard()]
    } else {
        vec![cladefs_kernel_detectors()]
    }
}

#[falsim_test::ebpf(track_procs = ["cladefsd"])]
mod cladefs_direct_io_guard {
    use core::ffi::c_void;

    use aya_ebpf::{macros::fexit, programs::FExitContext};
    use falsim_ebpf::{
        btf_field_exists, btf_type_exists, core_read, current_tgid, fail_fmt, fexit_retval,
        is_tracked_proc,
    };

    // Linux include/uapi/linux/magic.h EXT4_SUPER_MAGIC.
    const EXT4_SUPER_MAGIC: u64 = 0xEF53;
    // Linux include/linux/fs.h __FMODE_EXEC (`0x20`): set exclusively by kernel `do_open_execat`
    // in `file->f_flags` on files opened for `execve` (e.g. `load_elf_binary` reading `/bin/mke2fs`
    // or `/bin/debugfs` phdrs from Hotbed L0's ext4 rootfs in a forked `cladefsd` child before
    // `sched_process_exec` untags the child TGID). `build_open_flags` strips `__FMODE_EXEC` on
    // userspace `open(2)`.
    const FMODE_EXEC: u32 = 0x20;
    // Allows tiny metadata markers (21 B `.unmade.new`, small key files) while failing any
    // buffered cell/WAL/cache read or write.
    const BUFFERED_IO_FAIL_MIN_BYTES: i64 = 512;

    #[fexit(function = "ext4_buffered_write_iter")]
    pub fn on_ext4_buffered_write(ctx: FExitContext) -> u32 {
        if !is_tracked_proc() {
            return 0;
        }
        let Ok(written) = fexit_retval::<i64>(&ctx) else {
            return 0;
        };
        if written < BUFFERED_IO_FAIL_MIN_BYTES {
            return 0;
        }

        let mut ino: u64 = 0;
        if btf_type_exists!("kiocb")
            && btf_field_exists!("kiocb", "ki_filp")
            && btf_field_exists!("file", "f_inode")
            && btf_field_exists!("inode", "i_ino")
        {
            let iocb: *const c_void = ctx.arg::<*const c_void>(0);
            let file: *const c_void =
                unsafe { core_read!(iocb, "kiocb", "ki_filp").unwrap_or(core::ptr::null()) };
            let inode: *const c_void =
                unsafe { core_read!(file, "file", "f_inode").unwrap_or(core::ptr::null()) };
            if !inode.is_null() {
                ino = unsafe { core_read!(inode, "inode", "i_ino", u64).unwrap_or(0) };
            }
        }

        let tgid = current_tgid();
        fail_fmt(
            c"ebpf_cladefsd_ext4_buffered_write",
            c"cladefsd ext4 buffered write: tgid=%llu bytes=%lld ino=%llu",
            &[tgid as u64, written as u64, ino],
        );
        0
    }

    // Hook `filemap_read` (used by default ext4 buffered reads on cold miss, readahead, and warm
    // page-cache hits; bypassed completely by `O_DIRECT` via `ext4_dio_read_iter`), scoped to
    // ext4 superblocks via BTF CO-RE (`kiocb -> ki_filp -> f_inode -> i_sb -> s_magic`).
    #[fexit(function = "filemap_read")]
    pub fn on_ext4_buffered_read(ctx: FExitContext) -> u32 {
        if !is_tracked_proc() {
            return 0;
        }
        let Ok(read_bytes) = fexit_retval::<i64>(&ctx) else {
            return 0;
        };
        if read_bytes < BUFFERED_IO_FAIL_MIN_BYTES {
            return 0;
        }
        if !btf_type_exists!("kiocb")
            || !btf_field_exists!("kiocb", "ki_filp")
            || !btf_field_exists!("file", "f_inode")
            || !btf_field_exists!("inode", "i_sb")
            || !btf_field_exists!("super_block", "s_magic")
        {
            return 0;
        }
        let iocb: *const c_void = ctx.arg::<*const c_void>(0);
        let file: *const c_void =
            unsafe { core_read!(iocb, "kiocb", "ki_filp").unwrap_or(core::ptr::null()) };
        if btf_field_exists!("file", "f_flags") {
            let f_flags = unsafe { core_read!(file, "file", "f_flags", u32).unwrap_or(0) };
            if (f_flags & FMODE_EXEC) != 0 {
                return 0;
            }
        }
        let inode: *const c_void =
            unsafe { core_read!(file, "file", "f_inode").unwrap_or(core::ptr::null()) };
        let sb: *const c_void =
            unsafe { core_read!(inode, "inode", "i_sb").unwrap_or(core::ptr::null()) };
        let magic = unsafe { core_read!(sb, "super_block", "s_magic", u64).unwrap_or(0) };
        if magic != EXT4_SUPER_MAGIC {
            return 0;
        }

        let mut ino: u64 = 0;
        if btf_field_exists!("inode", "i_ino") {
            ino = unsafe { core_read!(inode, "inode", "i_ino", u64).unwrap_or(0) };
        }
        let tgid = current_tgid();
        fail_fmt(
            c"ebpf_cladefsd_ext4_buffered_read",
            c"cladefsd ext4 buffered read: tgid=%llu bytes=%lld ino=%llu",
            &[tgid as u64, read_bytes as u64, ino],
        );
        0
    }
}

#[falsim_test::ebpf(track_procs = ["cladefsd"])]
mod cladefs_kernel_detectors {
    use core::ffi::c_void;

    use aya_ebpf::{
        macros::{fentry, fexit, map, raw_tracepoint},
        maps::{Array, HashMap},
        programs::{FEntryContext, FExitContext, RawTracePointContext},
    };
    use falsim_ebpf::{
        btf_field_exists, btf_type_exists, core_read, fail_fmt, fexit_retval, is_tracked_proc,
        probe, probe_max, state_clear, state_set,
    };

    const SLOT_EBPF_IO: u32 = 16;
    const SLOT_EBPF_EXT4: u32 = 17;
    const SLOT_EBPF_KVM_MMU: u32 = 18;
    const SLOT_EBPF_UFFD: u32 = 19;

    // Linux include/uapi/linux/magic.h EXT4_SUPER_MAGIC.
    const EXT4_SUPER_MAGIC: u64 = 0xEF53;
    // Linux include/linux/fs.h FMODE_EXEC (kernel `execve` binary/interpreter reads).
    const FMODE_EXEC: u32 = 0x20;

    // Linux include/uapi/asm-generic/mman-common.h MADV_DONTNEED*.
    const MADV_DONTNEED: i32 = 4;
    const MADV_DONTNEED_LOCKED: i32 = 24;

    // Linux arch/x86/kvm/mmu/mmu_internal.h RET_PF_* constants.
    const RET_PF_RETRY: i64 = 1;
    const RET_PF_WRITE_PROTECTED: i64 = 3;
    const RET_PF_SPURIOUS: i64 = 6;
    const KVM_RETRY_STORM_THRESHOLD: u64 = 256;

    // Counter indices inside COUNTERS.
    const IDX_EXT4_BUF_WRITE_HITS: u32 = 0;
    const IDX_EXT4_BUF_READ_HITS: u32 = 1;
    const IDX_EXT4_DIRTY_FOLIO_HITS: u32 = 2;
    const IDX_EXT4_PUNCH_HOLE_INFLIGHT: u32 = 3;
    const IDX_EXT4_SYNC_FILE_INFLIGHT: u32 = 4;
    const IDX_JOURNAL_ABORT_HITS: u32 = 5;
    const IDX_EXT4_ERROR_HITS: u32 = 6;
    const IDX_MMU_INVAL_INFLIGHT: u32 = 7;
    const IDX_KVM_PF_INFLIGHT: u32 = 8;
    const IDX_KVM_PRE_FAULT_INFLIGHT: u32 = 9;
    const IDX_KVM_TDP_RETRY_STREAK: u32 = 10;
    const IDX_KVM_TDP_RETRY_HITS: u32 = 11;
    const IDX_UFFD_INFLIGHT: u32 = 12;
    const IDX_UFFD_WP_INFLIGHT: u32 = 13;

    #[map]
    static COUNTERS: Array<u64> = Array::with_max_entries(16, 0);

    #[map]
    static BUF_WRITE_BY_INODE: HashMap<u64, u64> = HashMap::with_max_entries(256, 0);

    #[inline(never)]
    fn counter_get(idx: u32) -> u64 {
        match COUNTERS.get(idx) {
            Some(v) => *v,
            None => 0,
        }
    }

    #[inline(never)]
    fn counter_inc(idx: u32) -> u64 {
        if let Some(slot) = COUNTERS.get_ptr_mut(idx) {
            unsafe {
                let next = (*slot).saturating_add(1);
                *slot = next;
                return next;
            }
        }
        0
    }

    #[inline(never)]
    fn counter_dec_saturating(idx: u32) -> u64 {
        if let Some(slot) = COUNTERS.get_ptr_mut(idx) {
            unsafe {
                let next = (*slot).saturating_sub(1);
                *slot = next;
                return next;
            }
        }
        0
    }

    #[inline(never)]
    fn counter_set(idx: u32, value: u64) {
        if let Some(slot) = COUNTERS.get_ptr_mut(idx) {
            unsafe {
                *slot = value;
            }
        }
    }

    #[inline(never)]
    fn mm_active_or_cladefsd() -> bool {
        is_tracked_proc()
            || counter_get(IDX_UFFD_INFLIGHT) > 0
            || counter_get(IDX_UFFD_WP_INFLIGHT) > 0
            || counter_get(IDX_KVM_PF_INFLIGHT) > 0
    }

    // Group A: O_DIRECT and single-memory-budget detectors (`local_cell`).

    #[fentry(function = "ext4_dio_read_iter")]
    pub fn on_ext4_dio_read(_ctx: FEntryContext) -> u32 {
        if !is_tracked_proc() {
            return 0;
        }
        probe(c"ebpf_cladefsd_ext4_dio_read");
        state_set(SLOT_EBPF_IO, 1);
        if counter_get(IDX_EXT4_PUNCH_HOLE_INFLIGHT) > 0 {
            probe(c"ebpf_dio_read_vs_punch_hole");
        }
        0
    }

    // DIO write completions may run in kworker/softirq context rather than cladefsd's thread.
    #[fentry(function = "ext4_dio_write_end_io")]
    pub fn on_ext4_dio_write_end_io(_ctx: FEntryContext) -> u32 {
        probe(c"ebpf_cladefsd_ext4_dio_write");
        state_set(SLOT_EBPF_IO, 1);
        if counter_get(IDX_EXT4_PUNCH_HOLE_INFLIGHT) > 0 {
            probe(c"ebpf_dio_write_vs_punch_hole");
        }
        0
    }

    #[fexit(function = "ext4_buffered_write_iter")]
    pub fn on_ext4_buffered_write(ctx: FExitContext) -> u32 {
        if !is_tracked_proc() {
            return 0;
        }
        let Ok(written) = fexit_retval::<i64>(&ctx) else {
            return 0;
        };
        if written <= 0 {
            return 0;
        }

        // Exercise BTF CO-RE traversal from `struct kiocb *` -> `file` -> `dentry`/`inode`.
        if btf_type_exists!("kiocb")
            && btf_field_exists!("kiocb", "ki_filp")
            && btf_field_exists!("file", "f_path.dentry")
            && btf_field_exists!("file", "f_inode")
            && btf_field_exists!("inode", "i_ino")
        {
            let iocb: *const c_void = ctx.arg::<*const c_void>(0);
            let file: *const c_void =
                unsafe { core_read!(iocb, "kiocb", "ki_filp").unwrap_or(core::ptr::null()) };
            let dentry: *const c_void =
                unsafe { core_read!(file, "file", "f_path.dentry").unwrap_or(core::ptr::null()) };
            let inode: *const c_void =
                unsafe { core_read!(file, "file", "f_inode").unwrap_or(core::ptr::null()) };
            if !dentry.is_null() && !inode.is_null() {
                probe(c"ebpf_core_ext4_file_chain");
                let ino = unsafe { core_read!(inode, "inode", "i_ino", u64).unwrap_or(0) };
                if ino != 0 {
                    let prev = unsafe { BUF_WRITE_BY_INODE.get(&ino).copied().unwrap_or(0) };
                    let next = prev.saturating_add(1);
                    if BUF_WRITE_BY_INODE.insert(&ino, &next, 0).is_ok() {
                        probe_max(c"ebpf_cladefsd_ext4_buffered_write_inode_hits", next);
                    }
                }
            }
        }

        let hits = counter_inc(IDX_EXT4_BUF_WRITE_HITS);
        probe(c"ebpf_cladefsd_ext4_buffered_write");
        probe_max(c"ebpf_cladefsd_ext4_buffered_writes", hits);
        probe_max(c"ebpf_cladefsd_ext4_buffered_write_bytes", written as u64);
        state_set(SLOT_EBPF_IO, 2);
        0
    }

    #[fexit(function = "filemap_read")]
    pub fn on_ext4_buffered_read(ctx: FExitContext) -> u32 {
        if !is_tracked_proc() {
            return 0;
        }
        let Ok(read_bytes) = fexit_retval::<i64>(&ctx) else {
            return 0;
        };
        if read_bytes <= 0 {
            return 0;
        }
        if !btf_type_exists!("kiocb")
            || !btf_field_exists!("kiocb", "ki_filp")
            || !btf_field_exists!("file", "f_inode")
            || !btf_field_exists!("inode", "i_sb")
            || !btf_field_exists!("super_block", "s_magic")
        {
            return 0;
        }
        let iocb: *const c_void = ctx.arg::<*const c_void>(0);
        let file: *const c_void =
            unsafe { core_read!(iocb, "kiocb", "ki_filp").unwrap_or(core::ptr::null()) };
        if btf_field_exists!("file", "f_flags") {
            let f_flags = unsafe { core_read!(file, "file", "f_flags", u32).unwrap_or(0) };
            if (f_flags & FMODE_EXEC) != 0 {
                return 0;
            }
        }
        let inode: *const c_void =
            unsafe { core_read!(file, "file", "f_inode").unwrap_or(core::ptr::null()) };
        let sb: *const c_void =
            unsafe { core_read!(inode, "inode", "i_sb").unwrap_or(core::ptr::null()) };
        let magic = unsafe { core_read!(sb, "super_block", "s_magic", u64).unwrap_or(0) };
        if magic != EXT4_SUPER_MAGIC {
            return 0;
        }

        let hits = counter_inc(IDX_EXT4_BUF_READ_HITS);
        probe(c"ebpf_cladefsd_ext4_buffered_read");
        probe_max(c"ebpf_cladefsd_ext4_buffered_reads", hits);
        probe_max(c"ebpf_cladefsd_ext4_buffered_read_bytes", read_bytes as u64);
        state_set(SLOT_EBPF_IO, 3);
        0
    }

    #[fentry(function = "ext4_dirty_folio")]
    pub fn on_ext4_dirty_folio(_ctx: FEntryContext) -> u32 {
        if !is_tracked_proc() {
            return 0;
        }
        let hits = counter_inc(IDX_EXT4_DIRTY_FOLIO_HITS);
        probe(c"ebpf_cladefsd_ext4_dirty_folio");
        probe_max(c"ebpf_cladefsd_ext4_dirty_folios", hits);
        0
    }

    // Group B: ext4 punch-hole, minimal-fsync, and journal-health detectors.

    #[fentry(function = "ext4_punch_hole")]
    pub fn on_ext4_punch_hole_enter(_ctx: FEntryContext) -> u32 {
        if !is_tracked_proc() {
            return 0;
        }
        let inflight = counter_inc(IDX_EXT4_PUNCH_HOLE_INFLIGHT);
        probe(c"ebpf_ext4_punch_hole");
        probe_max(c"ebpf_ext4_punch_hole_inflight", inflight);
        state_set(SLOT_EBPF_EXT4, 1);
        if counter_get(IDX_EXT4_SYNC_FILE_INFLIGHT) > 0 {
            probe(c"ebpf_ext4_punch_hole_vs_fsync");
        }
        0
    }

    #[fexit(function = "ext4_punch_hole")]
    pub fn on_ext4_punch_hole_exit(_ctx: FExitContext) -> u32 {
        if !is_tracked_proc() {
            return 0;
        }
        let inflight = counter_dec_saturating(IDX_EXT4_PUNCH_HOLE_INFLIGHT);
        if inflight == 0 && counter_get(IDX_EXT4_SYNC_FILE_INFLIGHT) == 0 {
            state_clear(SLOT_EBPF_EXT4);
        }
        0
    }

    #[fentry(function = "ext4_sync_file")]
    pub fn on_ext4_sync_file_enter(_ctx: FEntryContext) -> u32 {
        if !is_tracked_proc() {
            return 0;
        }
        let inflight = counter_inc(IDX_EXT4_SYNC_FILE_INFLIGHT);
        probe(c"ebpf_ext4_sync_file");
        probe_max(c"ebpf_ext4_sync_inflight", inflight);
        state_set(SLOT_EBPF_EXT4, 2);
        if counter_get(IDX_EXT4_PUNCH_HOLE_INFLIGHT) > 0 {
            probe(c"ebpf_ext4_fsync_vs_punch_hole");
        }
        0
    }

    #[fexit(function = "ext4_sync_file")]
    pub fn on_ext4_sync_file_exit(_ctx: FExitContext) -> u32 {
        if !is_tracked_proc() {
            return 0;
        }
        let inflight = counter_dec_saturating(IDX_EXT4_SYNC_FILE_INFLIGHT);
        if inflight == 0 && counter_get(IDX_EXT4_PUNCH_HOLE_INFLIGHT) == 0 {
            state_clear(SLOT_EBPF_EXT4);
        }
        0
    }

    #[fentry(function = "blkdev_issue_flush")]
    pub fn on_blkdev_issue_flush(_ctx: FEntryContext) -> u32 {
        probe(c"ebpf_blkdev_issue_flush");
        if counter_get(IDX_EXT4_SYNC_FILE_INFLIGHT) > 0 {
            probe(c"ebpf_flush_during_cladefsd_fsync");
            state_set(SLOT_EBPF_EXT4, 3);
        }
        0
    }

    #[fentry(function = "jbd2_journal_abort")]
    pub fn on_jbd2_journal_abort(_ctx: FEntryContext) -> u32 {
        let hits = counter_inc(IDX_JOURNAL_ABORT_HITS);
        probe(c"ebpf_jbd2_journal_abort");
        probe_max(c"ebpf_jbd2_journal_aborts", hits);
        state_set(SLOT_EBPF_EXT4, 4);
        0
    }

    #[raw_tracepoint(tracepoint = "ext4_error")]
    pub fn on_ext4_error(_ctx: RawTracePointContext) -> u32 {
        let hits = counter_inc(IDX_EXT4_ERROR_HITS);
        probe(c"ebpf_ext4_error");
        probe_max(c"ebpf_ext4_errors", hits);
        state_set(SLOT_EBPF_EXT4, 4);
        0
    }

    // Group C: KVM + UFFD + MMU-notifier collision and retry-storm detectors.

    #[fentry(function = "kvm_mmu_invalidate_start")]
    pub fn on_kvm_mmu_inval_start(_ctx: FEntryContext) -> u32 {
        let depth = counter_inc(IDX_MMU_INVAL_INFLIGHT);
        probe(c"ebpf_kvm_mmu_invalidate_start");
        probe_max(c"ebpf_kvm_mmu_inval_depth", depth);
        state_set(SLOT_EBPF_KVM_MMU, 2);
        if counter_get(IDX_KVM_PF_INFLIGHT) > 0 {
            probe(c"ebpf_kvm_mmu_inval_vs_pf");
        }
        if counter_get(IDX_UFFD_INFLIGHT) > 0 {
            probe(c"ebpf_kvm_mmu_inval_vs_uffd");
        }
        if counter_get(IDX_UFFD_WP_INFLIGHT) > 0 {
            probe(c"ebpf_kvm_mmu_inval_vs_uffd_wp");
        }
        0
    }

    #[fentry(function = "kvm_mmu_invalidate_end")]
    pub fn on_kvm_mmu_inval_end(_ctx: FEntryContext) -> u32 {
        let depth = counter_dec_saturating(IDX_MMU_INVAL_INFLIGHT);
        if depth == 0
            && counter_get(IDX_KVM_PF_INFLIGHT) == 0
            && counter_get(IDX_KVM_PRE_FAULT_INFLIGHT) == 0
        {
            state_clear(SLOT_EBPF_KVM_MMU);
        }
        0
    }

    #[fentry(function = "kvm_mmu_page_fault")]
    pub fn on_kvm_mmu_pf_enter(_ctx: FEntryContext) -> u32 {
        let inflight = counter_inc(IDX_KVM_PF_INFLIGHT);
        probe(c"ebpf_kvm_mmu_page_fault");
        probe_max(c"ebpf_kvm_pf_inflight", inflight);
        state_set(SLOT_EBPF_KVM_MMU, 1);
        if counter_get(IDX_MMU_INVAL_INFLIGHT) > 0 {
            probe(c"ebpf_kvm_pf_during_mmu_inval");
        }
        if counter_get(IDX_UFFD_INFLIGHT) > 0 {
            probe(c"ebpf_kvm_pf_during_uffd");
        }
        if counter_get(IDX_UFFD_WP_INFLIGHT) > 0 {
            probe(c"ebpf_kvm_pf_during_uffd_wp");
        }
        0
    }

    #[fexit(function = "kvm_mmu_page_fault")]
    pub fn on_kvm_mmu_pf_exit(_ctx: FExitContext) -> u32 {
        let inflight = counter_dec_saturating(IDX_KVM_PF_INFLIGHT);
        if inflight == 0
            && counter_get(IDX_MMU_INVAL_INFLIGHT) == 0
            && counter_get(IDX_KVM_PRE_FAULT_INFLIGHT) == 0
        {
            state_clear(SLOT_EBPF_KVM_MMU);
        }
        0
    }

    #[fentry(function = "kvm_tdp_mmu_map")]
    pub fn on_kvm_tdp_map_enter(_ctx: FEntryContext) -> u32 {
        probe(c"ebpf_kvm_tdp_mmu_map");
        if counter_get(IDX_MMU_INVAL_INFLIGHT) > 0 {
            probe(c"ebpf_kvm_tdp_map_during_mmu_inval");
        }
        if counter_get(IDX_UFFD_WP_INFLIGHT) > 0 {
            probe(c"ebpf_kvm_tdp_map_during_uffd_wp");
        }
        0
    }

    #[fexit(function = "kvm_tdp_mmu_map")]
    pub fn on_kvm_tdp_map_exit(ctx: FExitContext) -> u32 {
        let Ok(ret) = fexit_retval::<i64>(&ctx) else {
            return 0;
        };
        if ret == RET_PF_RETRY {
            let streak = counter_inc(IDX_KVM_TDP_RETRY_STREAK);
            let total = counter_inc(IDX_KVM_TDP_RETRY_HITS);
            probe(c"ebpf_kvm_tdp_mmu_retry");
            probe_max(c"ebpf_kvm_tdp_retry_streak", streak);
            state_set(SLOT_EBPF_KVM_MMU, 3);
            if streak >= KVM_RETRY_STORM_THRESHOLD {
                fail_fmt(
                    c"ebpf_kvm_tdp_retry_storm",
                    c"kvm_tdp_mmu_map RET_PF_RETRY storm: streak=%llu total=%llu",
                    &[streak, total],
                );
            }
        } else {
            counter_set(IDX_KVM_TDP_RETRY_STREAK, 0);
            if ret == RET_PF_WRITE_PROTECTED {
                probe(c"ebpf_kvm_tdp_mmu_wp");
            } else if ret == RET_PF_SPURIOUS {
                probe(c"ebpf_kvm_tdp_mmu_spurious");
            }
        }
        0
    }

    #[fentry(function = "kvm_arch_vcpu_pre_fault_memory")]
    pub fn on_kvm_pre_fault_enter(_ctx: FEntryContext) -> u32 {
        let _ = counter_inc(IDX_KVM_PRE_FAULT_INFLIGHT);
        probe(c"ebpf_kvm_pre_fault_memory");
        state_set(SLOT_EBPF_KVM_MMU, 4);
        if counter_get(IDX_UFFD_INFLIGHT) > 0 {
            probe(c"ebpf_kvm_pre_fault_vs_uffd");
        }
        if counter_get(IDX_UFFD_WP_INFLIGHT) > 0 {
            probe(c"ebpf_kvm_pre_fault_vs_uffd_wp");
        }
        0
    }

    #[fexit(function = "kvm_arch_vcpu_pre_fault_memory")]
    pub fn on_kvm_pre_fault_exit(_ctx: FExitContext) -> u32 {
        let inflight = counter_dec_saturating(IDX_KVM_PRE_FAULT_INFLIGHT);
        if inflight == 0
            && counter_get(IDX_KVM_PF_INFLIGHT) == 0
            && counter_get(IDX_MMU_INVAL_INFLIGHT) == 0
        {
            state_clear(SLOT_EBPF_KVM_MMU);
        }
        0
    }

    #[fentry(function = "handle_userfault")]
    pub fn on_handle_userfault_enter(_ctx: FEntryContext) -> u32 {
        let inflight = counter_inc(IDX_UFFD_INFLIGHT);
        probe(c"ebpf_handle_userfault");
        probe_max(c"ebpf_uffd_inflight", inflight);
        state_set(SLOT_EBPF_UFFD, 1);
        if counter_get(IDX_KVM_PF_INFLIGHT) > 0 {
            probe(c"ebpf_uffd_during_kvm_pf");
        }
        if counter_get(IDX_KVM_PRE_FAULT_INFLIGHT) > 0 {
            probe(c"ebpf_uffd_during_kvm_pre_fault");
        }
        if counter_get(IDX_MMU_INVAL_INFLIGHT) > 0 {
            probe(c"ebpf_uffd_during_mmu_inval");
        }
        0
    }

    #[fexit(function = "handle_userfault")]
    pub fn on_handle_userfault_exit(_ctx: FExitContext) -> u32 {
        let inflight = counter_dec_saturating(IDX_UFFD_INFLIGHT);
        if inflight == 0 && counter_get(IDX_UFFD_WP_INFLIGHT) == 0 {
            state_clear(SLOT_EBPF_UFFD);
        }
        0
    }

    #[fentry(function = "mwriteprotect_range")]
    pub fn on_uffd_wp_enter(_ctx: FEntryContext) -> u32 {
        let inflight = counter_inc(IDX_UFFD_WP_INFLIGHT);
        probe(c"ebpf_uffd_writeprotect");
        probe_max(c"ebpf_uffd_wp_inflight", inflight);
        state_set(SLOT_EBPF_UFFD, 2);
        if counter_get(IDX_KVM_PF_INFLIGHT) > 0 {
            probe(c"ebpf_uffd_wp_during_kvm_pf");
        }
        if counter_get(IDX_UFFD_INFLIGHT) > 0 {
            probe(c"ebpf_uffd_wp_during_uffd");
        }
        0
    }

    #[fexit(function = "mwriteprotect_range")]
    pub fn on_uffd_wp_exit(_ctx: FExitContext) -> u32 {
        let inflight = counter_dec_saturating(IDX_UFFD_WP_INFLIGHT);
        if inflight == 0 && counter_get(IDX_UFFD_INFLIGHT) == 0 {
            state_clear(SLOT_EBPF_UFFD);
        }
        0
    }

    // Hook `do_madvise(mm, start, len_in, behavior)` on exit so `MADV_FREE`, zero-length no-ops,
    // and rejected calls never emit `MADV_DONTNEED` collision triggers.
    #[fexit(function = "do_madvise")]
    pub fn on_madvise_dontneed(ctx: FExitContext) -> u32 {
        let len_in = ctx.arg::<u64>(2);
        let behavior = ctx.arg::<i32>(3);
        if len_in == 0 || (behavior != MADV_DONTNEED && behavior != MADV_DONTNEED_LOCKED) {
            return 0;
        }
        let Ok(ret) = fexit_retval::<i32>(&ctx) else {
            return 0;
        };
        if ret != 0 || !mm_active_or_cladefsd() {
            return 0;
        }
        probe(c"ebpf_madvise_dontneed");
        if counter_get(IDX_KVM_PF_INFLIGHT) > 0 {
            probe(c"ebpf_madv_dontneed_vs_kvm_pf");
        }
        if counter_get(IDX_UFFD_INFLIGHT) > 0 {
            probe(c"ebpf_madv_dontneed_vs_uffd");
        }
        if counter_get(IDX_UFFD_WP_INFLIGHT) > 0 {
            probe(c"ebpf_madv_dontneed_vs_uffd_wp");
        }
        state_set(SLOT_EBPF_UFFD, 3);
        0
    }

    #[fentry(function = "__split_huge_pmd")]
    pub fn on_split_huge_pmd(_ctx: FEntryContext) -> u32 {
        if !mm_active_or_cladefsd() {
            return 0;
        }
        probe(c"ebpf_split_huge_pmd");
        if counter_get(IDX_UFFD_WP_INFLIGHT) > 0 {
            probe(c"ebpf_split_huge_pmd_vs_uffd_wp");
        }
        if counter_get(IDX_UFFD_INFLIGHT) > 0 {
            probe(c"ebpf_split_huge_pmd_vs_uffd");
        }
        if counter_get(IDX_KVM_PF_INFLIGHT) > 0 {
            probe(c"ebpf_split_huge_pmd_vs_kvm_pf");
        }
        0
    }
}
