// SPDX-License-Identifier: GPL-2.0 OR BSD-3-Clause
// Copyright 2026 The cladefs Authors. All rights reserved.

// Concurrency and edge-case tests for gpl/host/park.c's wait/notify parking slots:
//   1. Two uk_unpark(count=1) calls cannot claim the same parked CPU and strand a second waiter.
//   2. A waiter whose deadline expires as uk_unpark(count=1) arrives cannot absorb the wakeup and
//      return timed-out (2) while another waiter remains asleep.
//   3. A delayed seq_wake from an earlier wait does not spuriously wake or spin the next wait.
//   4. uk_unpark_all wakes parked CPUs when the VM ends.
#if defined(__APPLE__)
#define _XOPEN_SOURCE 700
#define _DARWIN_C_SOURCE 1
#else
#define _GNU_SOURCE
#endif

#include <pthread.h>
#include <setjmp.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

// Suppress gpl/host/host.h so park.c compiles standalone without the unkernel/wabt submodules.
#define CLADEFS_UK_HOST_INTERNAL_H

#define KW_W2C_MAX_CPUS 32
#define UK_NOT_PARKED UINT64_MAX
#define WASM_RT_TRAP_UNREACHABLE 1

typedef struct {
	uint8_t *data;
} wasm_rt_shared_memory_t;

typedef uint32_t (*det_wait32_fn)(wasm_rt_shared_memory_t *, uint64_t, uint32_t, int64_t);
typedef uint32_t (*det_wait64_fn)(wasm_rt_shared_memory_t *, uint64_t, uint64_t, int64_t);
typedef uint32_t (*det_notify_fn)(wasm_rt_shared_memory_t *, uint64_t, uint32_t);

struct kw_w2c_vm;
struct uk_cpu;

struct w2c_env {
	wasm_rt_shared_memory_t mem;
	struct kw_w2c_vm *vm;
};

struct uk_cpu {
	struct kw_w2c_vm *vm;
	uint32_t id;
	_Atomic uint64_t park_addr;
	_Atomic uint32_t park_seq;
	sigjmp_buf leave;
};

struct kw_w2c_vm {
	struct w2c_env env;
	uint32_t num_cpus;
	struct uk_cpu *cpus[KW_W2C_MAX_CPUS];
	_Atomic int ending;
};

static _Thread_local struct uk_cpu *uk_this_cpu;

static inline bool uk_vm_ending(const struct kw_w2c_vm *vm) {
	return atomic_load_explicit(&vm->ending, memory_order_seq_cst) != 0;
}

static _Noreturn void uk_cpu_leave(struct uk_cpu *cpu) {
	siglongjmp(cpu->leave, 1);
}

static inline void uk_cpu_check_end(struct uk_cpu *cpu) {
	if (uk_vm_ending(cpu->vm))
		uk_cpu_leave(cpu);
}

static _Noreturn void wasm_rt_trap(int code) {
	(void)code;
	abort();
}

static void wasm_rt_set_det_atomic_hooks(det_wait32_fn w32, det_wait64_fn w64, det_notify_fn n) {
	(void)w32;
	(void)w64;
	(void)n;
}

// Deterministic hook for clock_gettime inside park.c: allows tests to inject uk_unpark right at
// the deadline check without relying on wall-clock scheduling luck.
static void (*g_clock_hook)(struct timespec *ts);

static int test_clock_gettime(clockid_t clk, struct timespec *ts) {
	if (g_clock_hook) {
		g_clock_hook(ts);
		return 0;
	}
	return clock_gettime(clk, ts);
}

#define clock_gettime test_clock_gettime
#include "gpl/host/park.c"
#undef clock_gettime

#define CHECK(expr)                                                           \
	do {                                                                  \
		if (!(expr)) {                                                \
			fprintf(stderr, "line %d: %s failed\n", __LINE__, #expr); \
			return 1;                                             \
		}                                                             \
	} while (0)

static void init_vm(struct kw_w2c_vm *vm, uint8_t *mem, struct uk_cpu *cpus, uint32_t n) {
	memset(vm, 0, sizeof(*vm));
	vm->env.mem.data = mem;
	vm->env.vm = vm;
	vm->num_cpus = n;
	for (uint32_t i = 0; i < n; i++) {
		memset(&cpus[i], 0, sizeof(cpus[i]));
		cpus[i].vm = vm;
		cpus[i].id = i;
		atomic_store(&cpus[i].park_addr, UK_NOT_PARKED);
		atomic_store(&cpus[i].park_seq, 0);
		vm->cpus[i] = &cpus[i];
	}
}

// 1. Two uk_unpark(count=1) calls must claim distinct parked CPUs, never double-waking CPU 0
// while stranding CPU 1.
static int test_distinct_unpark_claims(void) {
	uint8_t mem[64] = {0};
	struct kw_w2c_vm vm;
	struct uk_cpu cpus[2];
	init_vm(&vm, mem, cpus, 2);

	const uint64_t addr = 0;
	atomic_store(&cpus[0].park_addr, addr);
	atomic_store(&cpus[1].park_addr, addr);

	uint32_t w1 = uk_unpark(&vm, addr, 1);
	uint32_t w2 = uk_unpark(&vm, addr, 1);
	uint32_t w3 = uk_unpark(&vm, addr, 1);

	CHECK(w1 == 1);
	CHECK(w2 == 1);
	CHECK(w3 == 0);
	CHECK(atomic_load(&cpus[0].park_seq) == 1);
	CHECK(atomic_load(&cpus[1].park_seq) == 1);
	CHECK(atomic_load(&cpus[0].park_addr) == UK_NOT_PARKED);
	CHECK(atomic_load(&cpus[1].park_addr) == UK_NOT_PARKED);
	return 0;
}

// 2. Deterministic timeout-vs-notify race: CPU 0 hits now >= deadline while uk_unpark(count=1)
// arrives concurrently. CPU 0 must never return 2 (timed out) if uk_unpark counted it as woken
// while leaving CPU 1 asleep.
static struct kw_w2c_vm *g_race_vm;
static uint64_t g_race_addr;
static int g_race_clock_calls;
static uint32_t g_race_woken;

static void timeout_race_clock_hook(struct timespec *ts) {
	int call = ++g_race_clock_calls;
	if (call == 1) {
		// Initial start timestamp in uk_park.
		ts->tv_sec = 10;
		ts->tv_nsec = 0;
		return;
	}
	// Second call is inside the loop: inject uk_unpark(count=1) right as the deadline expires.
	if (call == 2)
		g_race_woken = uk_unpark(g_race_vm, g_race_addr, 1);
	ts->tv_sec = 10;
	ts->tv_nsec = 500000;
}

static int test_timeout_cannot_absorb_notify(void) {
	uint8_t mem[64] = {0};
	struct kw_w2c_vm vm;
	struct uk_cpu cpus[2];
	init_vm(&vm, mem, cpus, 2);

	const uint64_t addr = 8;
	// CPU 1 is already parked on addr; CPU 0 enters uk_park with a 100us timeout.
	atomic_store(&cpus[1].park_addr, addr);

	g_race_vm = &vm;
	g_race_addr = addr;
	g_race_clock_calls = 0;
	g_race_woken = 0;
	g_clock_hook = timeout_race_clock_hook;

	uint32_t res = uk_park(&cpus[0], addr, 0, false, 100000);
	g_clock_hook = NULL;

	CHECK(g_race_woken == 1);
	// Either CPU 0 received the notify (res == 0) OR CPU 1 was woken (park_seq == 1).
	// Returning 2 (timed out) while CPU 1 stays asleep means the notify was lost.
	bool cpu0_notified = (res == 0);
	bool cpu1_notified = (atomic_load(&cpus[1].park_seq) == 1);
	CHECK(cpu0_notified || cpu1_notified);
	CHECK(!(cpu0_notified && cpu1_notified));
	CHECK(atomic_load(&cpus[0].park_addr) == UK_NOT_PARKED);
	return 0;
}

// 3. Real multi-threaded stress: two waiters park on addr while two threads concurrently call
// uk_unpark(count=1). Every round must wake both waiters with total woken == 2.
struct stress_ctx {
	struct kw_w2c_vm *vm;
	struct uk_cpu *cpu;
	uint64_t addr;
	uint32_t result;
};

static void *waiter_thread(void *arg) {
	struct stress_ctx *c = arg;
	c->result = uk_park(c->cpu, c->addr, 0, false, 5000000000LL);
	return NULL;
}

#if defined(__APPLE__)
// Minimal barrier for macOS, which lacks pthread_barrier_t.
struct simple_barrier {
	pthread_mutex_t mu;
	pthread_cond_t cv;
	int count;
	int waiting;
};
static void sb_init(struct simple_barrier *b, int n) {
	pthread_mutex_init(&b->mu, NULL);
	pthread_cond_init(&b->cv, NULL);
	b->count = n;
	b->waiting = 0;
}
static void sb_wait(struct simple_barrier *b) {
	pthread_mutex_lock(&b->mu);
	if (++b->waiting == b->count) {
		b->waiting = 0;
		pthread_cond_broadcast(&b->cv);
	} else {
		pthread_cond_wait(&b->cv, &b->mu);
	}
	pthread_mutex_unlock(&b->mu);
}
static void sb_destroy(struct simple_barrier *b) {
	pthread_mutex_destroy(&b->mu);
	pthread_cond_destroy(&b->cv);
}
#define TEST_BARRIER_T struct simple_barrier
#define TEST_BARRIER_INIT sb_init
#define TEST_BARRIER_WAIT sb_wait
#define TEST_BARRIER_DESTROY sb_destroy
#else
#define TEST_BARRIER_T pthread_barrier_t
#define TEST_BARRIER_INIT(b, n) pthread_barrier_init((b), NULL, (unsigned)(n))
#define TEST_BARRIER_WAIT(b) pthread_barrier_wait((b))
#define TEST_BARRIER_DESTROY(b) pthread_barrier_destroy((b))
#endif

struct notify_arg {
	struct kw_w2c_vm *vm;
	uint64_t addr;
	TEST_BARRIER_T *bar;
	uint32_t woken;
};

static void *notifier_thread(void *arg) {
	struct notify_arg *n = arg;
	TEST_BARRIER_WAIT(n->bar);
	n->woken = uk_unpark(n->vm, n->addr, 1);
	return NULL;
}

static int test_concurrent_notifiers_wake_both(void) {
	uint8_t mem[64] = {0};
	struct kw_w2c_vm vm;
	struct uk_cpu cpus[2];
	init_vm(&vm, mem, cpus, 2);
	const uint64_t addr = 16;

	TEST_BARRIER_T bar;
	TEST_BARRIER_INIT(&bar, 2);

	for (int round = 0; round < 100; round++) {
		struct stress_ctx w0 = {.vm = &vm, .cpu = &cpus[0], .addr = addr, .result = 99};
		struct stress_ctx w1 = {.vm = &vm, .cpu = &cpus[1], .addr = addr, .result = 99};
		pthread_t tw0, tw1, tn0, tn1;
		CHECK(pthread_create(&tw0, NULL, waiter_thread, &w0) == 0);
		CHECK(pthread_create(&tw1, NULL, waiter_thread, &w1) == 0);

		// Wait until both CPUs have published park_addr == addr.
		while (atomic_load(&cpus[0].park_addr) != addr ||
		       atomic_load(&cpus[1].park_addr) != addr) {
			struct timespec tiny = {.tv_sec = 0, .tv_nsec = 10000};
			nanosleep(&tiny, NULL);
		}

		struct notify_arg n0 = {.vm = &vm, .addr = addr, .bar = &bar, .woken = 0};
		struct notify_arg n1 = {.vm = &vm, .addr = addr, .bar = &bar, .woken = 0};
		CHECK(pthread_create(&tn0, NULL, notifier_thread, &n0) == 0);
		CHECK(pthread_create(&tn1, NULL, notifier_thread, &n1) == 0);

		CHECK(pthread_join(tn0, NULL) == 0);
		CHECK(pthread_join(tn1, NULL) == 0);
		CHECK(pthread_join(tw0, NULL) == 0);
		CHECK(pthread_join(tw1, NULL) == 0);

		CHECK(n0.woken + n1.woken == 2);
		CHECK(w0.result == 0);
		CHECK(w1.result == 0);
	}

	TEST_BARRIER_DESTROY(&bar);
	return 0;
}

// 4. Stale seq_wake from an earlier wakeup must not spuriously return 0 on the next wait.
struct delayed_wake_arg {
	struct uk_cpu *cpu;
	uint64_t addr;
};

static void *stale_seq_wake_thread(void *arg) {
	struct delayed_wake_arg *d = arg;
	while (atomic_load(&d->cpu->park_addr) != d->addr) {
		struct timespec tiny = {.tv_sec = 0, .tv_nsec = 10000};
		nanosleep(&tiny, NULL);
	}
	// Simulate a delayed seq_wake from an earlier call: park_seq bumps without clearing park_addr.
	seq_wake(&d->cpu->park_seq);
	return NULL;
}

static int test_stale_seq_wake_does_not_spuriously_wake(void) {
	uint8_t mem[64] = {0};
	struct kw_w2c_vm vm;
	struct uk_cpu cpus[1];
	init_vm(&vm, mem, cpus, 1);
	const uint64_t addr = 24;

	struct delayed_wake_arg d = {.cpu = &cpus[0], .addr = addr};
	pthread_t th;
	CHECK(pthread_create(&th, NULL, stale_seq_wake_thread, &d) == 0);

	// 15ms timeout: stale seq_wake must NOT make uk_park return 0; it must time out cleanly (2).
	uint32_t res = uk_park(&cpus[0], addr, 0, false, 15000000LL);
	CHECK(pthread_join(th, NULL) == 0);
	CHECK(res == 2);
	CHECK(atomic_load(&cpus[0].park_addr) == UK_NOT_PARKED);
	return 0;
}

// 5. uk_unpark_all wakes a sleeping CPU when vm->ending becomes 1.
static void *ending_waiter_thread(void *arg) {
	struct stress_ctx *c = arg;
	if (sigsetjmp(c->cpu->leave, 1) == 0) {
		(void)uk_park(c->cpu, c->addr, 0, false, -1);
		c->result = 99;
	} else {
		c->result = 42;
	}
	return NULL;
}

static int test_unpark_all_on_vm_end(void) {
	uint8_t mem[64] = {0};
	struct kw_w2c_vm vm;
	struct uk_cpu cpus[1];
	init_vm(&vm, mem, cpus, 1);
	const uint64_t addr = 32;

	struct stress_ctx w = {.vm = &vm, .cpu = &cpus[0], .addr = addr, .result = 0};
	pthread_t tw;
	CHECK(pthread_create(&tw, NULL, ending_waiter_thread, &w) == 0);

	while (atomic_load(&cpus[0].park_addr) != addr) {
		struct timespec tiny = {.tv_sec = 0, .tv_nsec = 10000};
		nanosleep(&tiny, NULL);
	}
	atomic_store_explicit(&vm.ending, 1, memory_order_seq_cst);
	uk_unpark_all(&vm);

	CHECK(pthread_join(tw, NULL) == 0);
	CHECK(w.result == 42);
	CHECK(atomic_load(&cpus[0].park_addr) == UK_NOT_PARKED);
	return 0;
}

int main(void) {
	if (test_distinct_unpark_claims() != 0)
		return 1;
	if (test_timeout_cannot_absorb_notify() != 0)
		return 1;
	if (test_concurrent_notifiers_wake_both() != 0)
		return 1;
	if (test_stale_seq_wake_does_not_spuriously_wake() != 0)
		return 1;
	if (test_unpark_all_on_vm_end() != 0)
		return 1;
	return 0;
}
