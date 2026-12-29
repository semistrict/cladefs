/* SPDX-License-Identifier: BSD-3-Clause */
/*
 * Copyright 2026 The cladefs Authors. All rights reserved.
 * Use of this source code is governed by a BSD-style license that can be
 * found in the LICENSE file.
 *
 * Pre-snapshot guest kernel eBPF detectors for cladefs Falsim exploration.
 *
 * Loaded and attached once by `cladefs-falsim-ebpf` before `setup_complete` so
 * every snapshot rewind keeps the JIT'd programs and ftrace trampolines active
 * with zero per-branch BPF load overhead.
 *
 * Semantic state slots (disjoint from userspace slots 0..5 in
 * `crates/bucket_cell/src/buggify.rs::state_slot`):
 *   16 = EBPF_IO      (1=ext4 DIO, 2=ext4 buffered write, 3=ext4 buffered read)
 *   17 = EBPF_EXT4    (1=punch_hole, 2=sync_file, 3=blkdev_flush, 4=error/abort)
 *   18 = EBPF_KVM_MMU (1=kvm_pf, 2=mmu_inval, 3=tdp_retry, 4=pre_fault)
 *   19 = EBPF_UFFD    (1=handle_userfault, 2=mwriteprotect_range, 3=madv/split)
 */
#include "falsim-bpf.h"

#define SEC(name) __attribute__((section(name), used))
#define __always_inline inline __attribute__((always_inline))

static unsigned long long (*bpf_get_current_pid_tgid)(void) = (void *)14;
static long (*bpf_get_current_comm)(void *buf, unsigned int size_of_buf) =
	(void *)16;
static long (*bpf_snprintf)(char *str, unsigned int str_size, const char *fmt,
			    unsigned long long *data, unsigned int data_len) =
	(void *)165;

/* Semantic state slots reserved for kernel eBPF detectors. */
#define SLOT_EBPF_IO 16U
#define SLOT_EBPF_EXT4 17U
#define SLOT_EBPF_KVM_MMU 18U
#define SLOT_EBPF_UFFD 19U

/* Linux arch/x86/kvm/mmu/mmu_internal.h RET_PF_* constants (verified on Linux 7.4). */
#define RET_PF_CONTINUE 0
#define RET_PF_RETRY 1
#define RET_PF_EMULATE 2
#define RET_PF_WRITE_PROTECTED 3
#define RET_PF_FIXED 5
#define RET_PF_SPURIOUS 6

/*
 * Shared configuration and live counters in `.data` (non-zero initializer
 * guarantees `.data` placement so the loader can configure fields before
 * attaching). Keep field order and types in sync with `cladefs-falsim-ebpf.rs`.
 */
struct cladefs_ebpf_cfg {
	unsigned int enabled;
	unsigned int fail_on_ext4_buffered_write;
	unsigned int buffered_write_fail_min_bytes;
	unsigned int fail_on_ext4_buffered_read;
	unsigned int fail_on_kvm_retry_storm;
	unsigned int kvm_retry_storm_threshold;
	unsigned int fail_on_journal_abort;
	unsigned int cladefsd_tgid;

	/* Storage / O_DIRECT counters */
	unsigned int dio_rw_hits;
	unsigned int ext4_buf_write_hits;
	unsigned int ext4_buf_read_hits;
	unsigned int ext4_dirty_folio_hits;

	/* ext4 punch-hole / fsync / journal counters */
	unsigned int ext4_punch_hole_inflight;
	unsigned int ext4_punch_hole_hits;
	unsigned int ext4_sync_file_inflight;
	unsigned int ext4_sync_file_hits;
	unsigned int blkdev_flush_hits;
	unsigned int journal_abort_hits;
	unsigned int ext4_error_hits;

	/* KVM + UFFD + MMU-notifier counters */
	unsigned int mmu_inval_inflight;
	unsigned int mmu_inval_hits;
	unsigned int kvm_pf_inflight;
	unsigned int kvm_pf_hits;
	unsigned int kvm_tdp_map_hits;
	unsigned int kvm_tdp_retry_hits;
	unsigned int kvm_tdp_retry_streak;
	unsigned int kvm_pre_fault_inflight;
	unsigned int kvm_pre_fault_hits;
	unsigned int uffd_inflight;
	unsigned int uffd_hits;
	unsigned int uffd_wp_inflight;
	unsigned int uffd_wp_hits;
	unsigned int madv_dontneed_hits;
	unsigned int huge_split_hits;
};

struct cladefs_ebpf_cfg cfg = {
	.enabled = 1,
	.buffered_write_fail_min_bytes = 512,
	.kvm_retry_storm_threshold = 256,
};

static __always_inline int is_cladefsd_comm(void)
{
	char comm[16];

	if (bpf_get_current_comm(comm, sizeof(comm)) != 0)
		return 0;
	return comm[0] == 'c' && comm[1] == 'l' && comm[2] == 'a' &&
	       comm[3] == 'd' && comm[4] == 'e' && comm[5] == 'f' &&
	       comm[6] == 's' && comm[7] == 'd' && comm[8] == '\0';
}

/*
 * Matches any thread belonging to the running `cladefsd` process (including
 * Tokio worker/blocking pool threads whose thread `comm` is `tokio-runtime-w`).
 * `raw_tp/sched_process_exec` tracks `cfg.cladefsd_tgid` across restarts.
 */
static __always_inline int is_cladefsd(void)
{
	unsigned int tgid = (unsigned int)(bpf_get_current_pid_tgid() >> 32);
	unsigned int tracked = cfg.cladefsd_tgid;

	if (tracked && tgid == tracked)
		return 1;
	if (is_cladefsd_comm()) {
		cfg.cladefsd_tgid = tgid;
		return 1;
	}
	return 0;
}

static __always_inline unsigned int dec_saturating(unsigned int *counter)
{
	unsigned int prev = __sync_fetch_and_add(counter, 0);

	if (prev == 0)
		return 0;
	return __sync_fetch_and_sub(counter, 1) - 1;
}

SEC("raw_tp/sched_process_exec")
int on_sched_process_exec(unsigned long long *ctx)
{
	(void)ctx;
	if (!cfg.enabled)
		return 0;
	if (is_cladefsd_comm()) {
		unsigned int tgid =
			(unsigned int)(bpf_get_current_pid_tgid() >> 32);

		cfg.cladefsd_tgid = tgid;
		bpf_falsim_probe("ebpf_cladefsd_exec");
	}
	return 0;
}

/* Group A: O_DIRECT and single-memory-budget detectors (`local_cell`). */

SEC("fentry/ext4_dio_read_iter")
int on_ext4_dio_read_iter(unsigned long long *ctx)
{
	(void)ctx;
	if (!cfg.enabled || !is_cladefsd())
		return 0;

	__sync_fetch_and_add(&cfg.dio_rw_hits, 1);
	bpf_falsim_probe("ebpf_cladefsd_ext4_dio_read");
	bpf_falsim_state_set(SLOT_EBPF_IO, 1);
	if (cfg.ext4_punch_hole_inflight > 0)
		bpf_falsim_probe("ebpf_dio_read_vs_punch_hole");
	return 0;
}

SEC("fentry/ext4_dio_write_end_io")
int on_ext4_dio_write_end_io(unsigned long long *ctx)
{
	(void)ctx;
	if (!cfg.enabled)
		return 0;
	/* DIO write completions may run in kworker/softirq context, so check cladefsd activity. */
	if (cfg.cladefsd_tgid == 0)
		return 0;

	__sync_fetch_and_add(&cfg.dio_rw_hits, 1);
	bpf_falsim_probe("ebpf_cladefsd_ext4_dio_write");
	bpf_falsim_state_set(SLOT_EBPF_IO, 1);
	if (cfg.ext4_punch_hole_inflight > 0)
		bpf_falsim_probe("ebpf_dio_write_vs_punch_hole");
	return 0;
}

/*
 * `ext4_buffered_write_iter(struct kiocb *iocb, struct iov_iter *from)` takes
 * 2 arguments and returns `ssize_t` bytes written in `ctx[2]`. Tiny metadata
 * markers (such as `.unmade.new`, < 512 B) are recorded as probes while larger
 * buffered writes by `cladefsd` violate the `O_DIRECT` single-memory-budget
 * invariant and fail the branch when `fail_on_ext4_buffered_write` is armed.
 */
SEC("fexit/ext4_buffered_write_iter")
int on_ext4_buffered_write_iter(unsigned long long *ctx)
{
	long long written;
	unsigned int hits;

	if (!cfg.enabled || !is_cladefsd())
		return 0;

	written = (long long)ctx[2];
	if (written <= 0)
		return 0;

	hits = __sync_fetch_and_add(&cfg.ext4_buf_write_hits, 1) + 1;
	bpf_falsim_probe("ebpf_cladefsd_ext4_buffered_write");
	bpf_falsim_probe_max("ebpf_cladefsd_ext4_buffered_writes",
			     (unsigned long long)hits);
	bpf_falsim_probe_max("ebpf_cladefsd_ext4_buffered_write_bytes",
			     (unsigned long long)written);
	bpf_falsim_state_set(SLOT_EBPF_IO, 2);

	if (cfg.fail_on_ext4_buffered_write &&
	    (unsigned long long)written >=
		    (unsigned long long)cfg.buffered_write_fail_min_bytes) {
		char msg[96];
		unsigned long long args[3];

		args[0] = (unsigned long long)cfg.cladefsd_tgid;
		args[1] = (unsigned long long)written;
		args[2] = (unsigned long long)hits;
		bpf_snprintf(
			msg, sizeof(msg),
			"cladefsd ext4 buffered write: tgid=%llu bytes=%llu hits=%llu",
			args, sizeof(args));
		bpf_falsim_fail_buf("ebpf_cladefsd_ext4_buffered_write", msg,
				    sizeof(msg));
	}
	return 0;
}

SEC("fentry/ext4_iomap_read_folio")
int on_ext4_iomap_read_folio(unsigned long long *ctx)
{
	unsigned int hits;

	(void)ctx;
	if (!cfg.enabled || !is_cladefsd())
		return 0;

	hits = __sync_fetch_and_add(&cfg.ext4_buf_read_hits, 1) + 1;
	bpf_falsim_probe("ebpf_cladefsd_ext4_buffered_read");
	bpf_falsim_probe_max("ebpf_cladefsd_ext4_buffered_reads",
			     (unsigned long long)hits);
	bpf_falsim_state_set(SLOT_EBPF_IO, 3);

	if (cfg.fail_on_ext4_buffered_read) {
		char msg[80];
		unsigned long long args[2];

		args[0] = (unsigned long long)cfg.cladefsd_tgid;
		args[1] = (unsigned long long)hits;
		bpf_snprintf(msg, sizeof(msg),
			     "cladefsd ext4 buffered read: tgid=%llu hits=%llu",
			     args, sizeof(args));
		bpf_falsim_fail_buf("ebpf_cladefsd_ext4_buffered_read", msg,
				    sizeof(msg));
	}
	return 0;
}

SEC("fentry/ext4_dirty_folio")
int on_ext4_dirty_folio(unsigned long long *ctx)
{
	unsigned int hits;

	(void)ctx;
	if (!cfg.enabled || !is_cladefsd())
		return 0;

	hits = __sync_fetch_and_add(&cfg.ext4_dirty_folio_hits, 1) + 1;
	bpf_falsim_probe("ebpf_cladefsd_ext4_dirty_folio");
	bpf_falsim_probe_max("ebpf_cladefsd_ext4_dirty_folios",
			     (unsigned long long)hits);
	return 0;
}

/* Group B: ext4 punch-hole, minimal-fsync, and journal-health detectors. */

SEC("fentry/ext4_punch_hole")
int on_ext4_punch_hole_enter(unsigned long long *ctx)
{
	unsigned int inflight;

	(void)ctx;
	if (!cfg.enabled || !is_cladefsd())
		return 0;

	inflight = __sync_fetch_and_add(&cfg.ext4_punch_hole_inflight, 1) + 1;
	__sync_fetch_and_add(&cfg.ext4_punch_hole_hits, 1);
	bpf_falsim_probe("ebpf_ext4_punch_hole");
	bpf_falsim_probe_max("ebpf_ext4_punch_hole_inflight",
			     (unsigned long long)inflight);
	bpf_falsim_state_set(SLOT_EBPF_EXT4, 1);
	if (cfg.ext4_sync_file_inflight > 0)
		bpf_falsim_probe("ebpf_ext4_punch_hole_vs_fsync");
	return 0;
}

SEC("fexit/ext4_punch_hole")
int on_ext4_punch_hole_exit(unsigned long long *ctx)
{
	(void)ctx;
	if (!cfg.enabled || !is_cladefsd())
		return 0;

	if (dec_saturating(&cfg.ext4_punch_hole_inflight) == 0 &&
	    cfg.ext4_sync_file_inflight == 0)
		bpf_falsim_state_clear(SLOT_EBPF_EXT4);
	return 0;
}

SEC("fentry/ext4_sync_file")
int on_ext4_sync_file_enter(unsigned long long *ctx)
{
	unsigned int inflight;

	(void)ctx;
	if (!cfg.enabled || !is_cladefsd())
		return 0;

	inflight = __sync_fetch_and_add(&cfg.ext4_sync_file_inflight, 1) + 1;
	__sync_fetch_and_add(&cfg.ext4_sync_file_hits, 1);
	bpf_falsim_probe("ebpf_ext4_sync_file");
	bpf_falsim_probe_max("ebpf_ext4_sync_inflight",
			     (unsigned long long)inflight);
	bpf_falsim_state_set(SLOT_EBPF_EXT4, 2);
	if (cfg.ext4_punch_hole_inflight > 0)
		bpf_falsim_probe("ebpf_ext4_fsync_vs_punch_hole");
	return 0;
}

SEC("fexit/ext4_sync_file")
int on_ext4_sync_file_exit(unsigned long long *ctx)
{
	(void)ctx;
	if (!cfg.enabled || !is_cladefsd())
		return 0;

	if (dec_saturating(&cfg.ext4_sync_file_inflight) == 0 &&
	    cfg.ext4_punch_hole_inflight == 0)
		bpf_falsim_state_clear(SLOT_EBPF_EXT4);
	return 0;
}

SEC("fentry/blkdev_issue_flush")
int on_blkdev_issue_flush(unsigned long long *ctx)
{
	(void)ctx;
	if (!cfg.enabled)
		return 0;

	__sync_fetch_and_add(&cfg.blkdev_flush_hits, 1);
	bpf_falsim_probe("ebpf_blkdev_issue_flush");
	if (cfg.ext4_sync_file_inflight > 0) {
		bpf_falsim_probe("ebpf_flush_during_cladefsd_fsync");
		bpf_falsim_state_set(SLOT_EBPF_EXT4, 3);
	}
	return 0;
}

SEC("fentry/jbd2_journal_abort")
int on_jbd2_journal_abort(unsigned long long *ctx)
{
	unsigned int hits;

	(void)ctx;
	if (!cfg.enabled)
		return 0;

	hits = __sync_fetch_and_add(&cfg.journal_abort_hits, 1) + 1;
	bpf_falsim_probe("ebpf_jbd2_journal_abort");
	bpf_falsim_probe_max("ebpf_jbd2_journal_aborts",
			     (unsigned long long)hits);
	bpf_falsim_state_set(SLOT_EBPF_EXT4, 4);

	if (cfg.fail_on_journal_abort)
		bpf_falsim_fail("ebpf_jbd2_journal_abort",
				"ext4 jbd2 journal aborted");
	return 0;
}

SEC("raw_tp/ext4_error")
int on_ext4_error(unsigned long long *ctx)
{
	unsigned int hits;

	(void)ctx;
	if (!cfg.enabled)
		return 0;

	hits = __sync_fetch_and_add(&cfg.ext4_error_hits, 1) + 1;
	bpf_falsim_probe("ebpf_ext4_error");
	bpf_falsim_probe_max("ebpf_ext4_errors", (unsigned long long)hits);
	bpf_falsim_state_set(SLOT_EBPF_EXT4, 4);
	return 0;
}

/* Group C: KVM + UFFD + MMU-notifier collision and retry-storm detectors. */

SEC("fentry/kvm_mmu_invalidate_start")
int on_kvm_mmu_invalidate_start(unsigned long long *ctx)
{
	unsigned int inflight;

	(void)ctx;
	if (!cfg.enabled)
		return 0;

	inflight = __sync_fetch_and_add(&cfg.mmu_inval_inflight, 1) + 1;
	__sync_fetch_and_add(&cfg.mmu_inval_hits, 1);
	bpf_falsim_probe("ebpf_kvm_mmu_invalidate_start");
	bpf_falsim_probe_max("ebpf_kvm_mmu_inval_depth",
			     (unsigned long long)inflight);
	bpf_falsim_state_set(SLOT_EBPF_KVM_MMU, 2);

	if (cfg.kvm_pf_inflight > 0)
		bpf_falsim_probe("ebpf_kvm_mmu_inval_vs_pf");
	if (cfg.uffd_inflight > 0)
		bpf_falsim_probe("ebpf_kvm_mmu_inval_vs_uffd");
	if (cfg.uffd_wp_inflight > 0)
		bpf_falsim_probe("ebpf_kvm_mmu_inval_vs_uffd_wp");
	return 0;
}

SEC("fentry/kvm_mmu_invalidate_end")
int on_kvm_mmu_invalidate_end(unsigned long long *ctx)
{
	(void)ctx;
	if (!cfg.enabled)
		return 0;

	if (dec_saturating(&cfg.mmu_inval_inflight) == 0 &&
	    cfg.kvm_pf_inflight == 0 && cfg.kvm_pre_fault_inflight == 0)
		bpf_falsim_state_clear(SLOT_EBPF_KVM_MMU);
	return 0;
}

SEC("fentry/kvm_mmu_page_fault")
int on_kvm_mmu_page_fault_enter(unsigned long long *ctx)
{
	unsigned int inflight;

	(void)ctx;
	if (!cfg.enabled)
		return 0;

	inflight = __sync_fetch_and_add(&cfg.kvm_pf_inflight, 1) + 1;
	__sync_fetch_and_add(&cfg.kvm_pf_hits, 1);
	bpf_falsim_probe("ebpf_kvm_mmu_page_fault");
	bpf_falsim_probe_max("ebpf_kvm_pf_inflight",
			     (unsigned long long)inflight);
	bpf_falsim_state_set(SLOT_EBPF_KVM_MMU, 1);

	if (cfg.mmu_inval_inflight > 0)
		bpf_falsim_probe("ebpf_kvm_pf_during_mmu_inval");
	if (cfg.uffd_inflight > 0)
		bpf_falsim_probe("ebpf_kvm_pf_during_uffd");
	if (cfg.uffd_wp_inflight > 0)
		bpf_falsim_probe("ebpf_kvm_pf_during_uffd_wp");
	return 0;
}

SEC("fexit/kvm_mmu_page_fault")
int on_kvm_mmu_page_fault_exit(unsigned long long *ctx)
{
	(void)ctx;
	if (!cfg.enabled)
		return 0;

	if (dec_saturating(&cfg.kvm_pf_inflight) == 0 &&
	    cfg.mmu_inval_inflight == 0 && cfg.kvm_pre_fault_inflight == 0)
		bpf_falsim_state_clear(SLOT_EBPF_KVM_MMU);
	return 0;
}

SEC("fentry/kvm_tdp_mmu_map")
int on_kvm_tdp_mmu_map_enter(unsigned long long *ctx)
{
	(void)ctx;
	if (!cfg.enabled)
		return 0;

	__sync_fetch_and_add(&cfg.kvm_tdp_map_hits, 1);
	bpf_falsim_probe("ebpf_kvm_tdp_mmu_map");
	if (cfg.mmu_inval_inflight > 0)
		bpf_falsim_probe("ebpf_kvm_tdp_map_during_mmu_inval");
	if (cfg.uffd_wp_inflight > 0)
		bpf_falsim_probe("ebpf_kvm_tdp_map_during_uffd_wp");
	return 0;
}

/*
 * `kvm_tdp_mmu_map(struct kvm_vcpu *vcpu, struct kvm_page_fault *fault)` takes
 * 2 arguments and returns `int` (`RET_PF_*`), so `ctx[2]` holds the return value.
 */
SEC("fexit/kvm_tdp_mmu_map")
int on_kvm_tdp_mmu_map_exit(unsigned long long *ctx)
{
	int ret;

	if (!cfg.enabled)
		return 0;

	ret = (int)ctx[2];
	if (ret == RET_PF_RETRY) {
		unsigned int streak =
			__sync_fetch_and_add(&cfg.kvm_tdp_retry_streak, 1) + 1;
		unsigned int total =
			__sync_fetch_and_add(&cfg.kvm_tdp_retry_hits, 1) + 1;
		unsigned int thresh = cfg.kvm_retry_storm_threshold;

		bpf_falsim_probe("ebpf_kvm_tdp_mmu_retry");
		bpf_falsim_probe_max("ebpf_kvm_tdp_retry_streak",
				     (unsigned long long)streak);
		bpf_falsim_state_set(SLOT_EBPF_KVM_MMU, 3);

		if (cfg.fail_on_kvm_retry_storm && thresh > 0 &&
		    streak >= thresh) {
			char msg[80];
			unsigned long long args[2];

			args[0] = (unsigned long long)streak;
			args[1] = (unsigned long long)total;
			bpf_snprintf(
				msg, sizeof(msg),
				"kvm_tdp_mmu_map RET_PF_RETRY storm: streak=%llu total=%llu",
				args, sizeof(args));
			bpf_falsim_fail_buf("ebpf_kvm_tdp_retry_storm", msg,
					    sizeof(msg));
		}
	} else {
		cfg.kvm_tdp_retry_streak = 0;
		if (ret == RET_PF_WRITE_PROTECTED)
			bpf_falsim_probe("ebpf_kvm_tdp_mmu_wp");
		else if (ret == RET_PF_SPURIOUS)
			bpf_falsim_probe("ebpf_kvm_tdp_mmu_spurious");
	}
	return 0;
}

SEC("fentry/kvm_arch_vcpu_pre_fault_memory")
int on_kvm_pre_fault_enter(unsigned long long *ctx)
{
	(void)ctx;
	if (!cfg.enabled)
		return 0;

	__sync_fetch_and_add(&cfg.kvm_pre_fault_inflight, 1);
	__sync_fetch_and_add(&cfg.kvm_pre_fault_hits, 1);
	bpf_falsim_probe("ebpf_kvm_pre_fault_memory");
	bpf_falsim_state_set(SLOT_EBPF_KVM_MMU, 4);

	if (cfg.uffd_inflight > 0)
		bpf_falsim_probe("ebpf_kvm_pre_fault_vs_uffd");
	if (cfg.uffd_wp_inflight > 0)
		bpf_falsim_probe("ebpf_kvm_pre_fault_vs_uffd_wp");
	return 0;
}

SEC("fexit/kvm_arch_vcpu_pre_fault_memory")
int on_kvm_pre_fault_exit(unsigned long long *ctx)
{
	(void)ctx;
	if (!cfg.enabled)
		return 0;

	if (dec_saturating(&cfg.kvm_pre_fault_inflight) == 0 &&
	    cfg.kvm_pf_inflight == 0 && cfg.mmu_inval_inflight == 0)
		bpf_falsim_state_clear(SLOT_EBPF_KVM_MMU);
	return 0;
}

SEC("fentry/handle_userfault")
int on_handle_userfault_enter(unsigned long long *ctx)
{
	unsigned int inflight;

	(void)ctx;
	if (!cfg.enabled)
		return 0;

	inflight = __sync_fetch_and_add(&cfg.uffd_inflight, 1) + 1;
	__sync_fetch_and_add(&cfg.uffd_hits, 1);
	bpf_falsim_probe("ebpf_handle_userfault");
	bpf_falsim_probe_max("ebpf_uffd_inflight",
			     (unsigned long long)inflight);
	bpf_falsim_state_set(SLOT_EBPF_UFFD, 1);

	if (cfg.kvm_pf_inflight > 0)
		bpf_falsim_probe("ebpf_uffd_during_kvm_pf");
	if (cfg.kvm_pre_fault_inflight > 0)
		bpf_falsim_probe("ebpf_uffd_during_kvm_pre_fault");
	if (cfg.mmu_inval_inflight > 0)
		bpf_falsim_probe("ebpf_uffd_during_mmu_inval");
	return 0;
}

SEC("fexit/handle_userfault")
int on_handle_userfault_exit(unsigned long long *ctx)
{
	(void)ctx;
	if (!cfg.enabled)
		return 0;

	if (dec_saturating(&cfg.uffd_inflight) == 0 &&
	    cfg.uffd_wp_inflight == 0)
		bpf_falsim_state_clear(SLOT_EBPF_UFFD);
	return 0;
}

SEC("fentry/mwriteprotect_range")
int on_mwriteprotect_range_enter(unsigned long long *ctx)
{
	unsigned int inflight;

	(void)ctx;
	if (!cfg.enabled)
		return 0;

	inflight = __sync_fetch_and_add(&cfg.uffd_wp_inflight, 1) + 1;
	__sync_fetch_and_add(&cfg.uffd_wp_hits, 1);
	bpf_falsim_probe("ebpf_uffd_writeprotect");
	bpf_falsim_probe_max("ebpf_uffd_wp_inflight",
			     (unsigned long long)inflight);
	bpf_falsim_state_set(SLOT_EBPF_UFFD, 2);

	if (cfg.kvm_pf_inflight > 0)
		bpf_falsim_probe("ebpf_uffd_wp_during_kvm_pf");
	if (cfg.uffd_inflight > 0)
		bpf_falsim_probe("ebpf_uffd_wp_during_uffd");
	return 0;
}

SEC("fexit/mwriteprotect_range")
int on_mwriteprotect_range_exit(unsigned long long *ctx)
{
	(void)ctx;
	if (!cfg.enabled)
		return 0;

	if (dec_saturating(&cfg.uffd_wp_inflight) == 0 &&
	    cfg.uffd_inflight == 0)
		bpf_falsim_state_clear(SLOT_EBPF_UFFD);
	return 0;
}

SEC("fentry/madvise_dontneed_free_valid_vma")
int on_madvise_dontneed(unsigned long long *ctx)
{
	(void)ctx;
	if (!cfg.enabled)
		return 0;
	if (!is_cladefsd() && cfg.uffd_hits == 0 && cfg.kvm_pf_hits == 0)
		return 0;

	__sync_fetch_and_add(&cfg.madv_dontneed_hits, 1);
	bpf_falsim_probe("ebpf_madvise_dontneed");
	if (cfg.kvm_pf_inflight > 0)
		bpf_falsim_probe("ebpf_madv_dontneed_vs_kvm_pf");
	if (cfg.uffd_inflight > 0)
		bpf_falsim_probe("ebpf_madv_dontneed_vs_uffd");
	if (cfg.uffd_wp_inflight > 0)
		bpf_falsim_probe("ebpf_madv_dontneed_vs_uffd_wp");
	bpf_falsim_state_set(SLOT_EBPF_UFFD, 3);
	return 0;
}

SEC("fentry/__split_huge_pmd")
int on_split_huge_pmd(unsigned long long *ctx)
{
	(void)ctx;
	if (!cfg.enabled)
		return 0;
	if (!is_cladefsd() && cfg.uffd_hits == 0 && cfg.kvm_pf_hits == 0)
		return 0;

	__sync_fetch_and_add(&cfg.huge_split_hits, 1);
	bpf_falsim_probe("ebpf_split_huge_pmd");
	if (cfg.uffd_wp_inflight > 0)
		bpf_falsim_probe("ebpf_split_huge_pmd_vs_uffd_wp");
	if (cfg.uffd_inflight > 0)
		bpf_falsim_probe("ebpf_split_huge_pmd_vs_uffd");
	if (cfg.kvm_pf_inflight > 0)
		bpf_falsim_probe("ebpf_split_huge_pmd_vs_kvm_pf");
	return 0;
}

char LICENSE[] SEC("license") = "GPL";
