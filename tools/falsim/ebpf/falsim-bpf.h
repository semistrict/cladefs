/* SPDX-License-Identifier: MIT */
/*
 * Falsim eBPF kfunc SDK header for tracing, kprobe, uprobe, tracepoint, and
 * raw_tp BPF programs running inside a Falsim guest kernel.
 *
 * Vendored from semistrict/falsim `sdk/c/falsim-bpf.h` (commit 993d89a8270c).
 */
#ifndef FALSIM_BPF_H
#define FALSIM_BPF_H

#ifndef __ksym
#define __ksym __attribute__((section(".ksyms")))
#endif

/* Number of semantic state slots in /dev/falsim-cov (0..31). */
#define FALSIM_BPF_STATE_SLOTS 32U

/* Maximum probe name length in bytes; longer names return -ENAMETOOLONG. */
#define FALSIM_BPF_NAME_MAX 256U

/* Maximum emitted invariant ID length (longer IDs get a 16-hex FNV-1a suffix). */
#define FALSIM_BPF_FAIL_ID_MAX 64U

/* Maximum detail message length emitted by bpf_falsim_fail* (truncated past 160). */
#define FALSIM_BPF_FAIL_MSG_MAX 160U

extern int bpf_falsim_probe(const char *name__str) __ksym;
extern int bpf_falsim_probe_buf(const char *name, unsigned int name__sz) __ksym;
extern int bpf_falsim_probe_max(const char *name__str,
				unsigned long long val) __ksym;
extern int bpf_falsim_probe_max_buf(const char *name, unsigned int name__sz,
				    unsigned long long val) __ksym;
extern int bpf_falsim_state_set(unsigned int slot,
				unsigned long long val) __ksym;
extern int bpf_falsim_state_clear(unsigned int slot) __ksym;
extern int bpf_falsim_fail(const char *id__str, const char *msg__str) __ksym;
extern int bpf_falsim_fail_buf(const char *id__str, const char *msg,
			       unsigned int msg__sz) __ksym;
extern int bpf_falsim_point(void) __ksym;

#endif /* FALSIM_BPF_H */
