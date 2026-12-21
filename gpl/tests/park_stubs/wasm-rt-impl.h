// SPDX-License-Identifier: GPL-2.0 OR BSD-3-Clause
// Copyright 2026 The cladefs Authors. All rights reserved.
#ifndef CLADEFS_PARK_TEST_WASM_RT_IMPL_H
#define CLADEFS_PARK_TEST_WASM_RT_IMPL_H

#include <stdint.h>

typedef uint32_t wasm_rt_trap_t;
#define WASM_RT_TRAP_UNREACHABLE 1u

typedef struct {
	uint8_t *data;
} wasm_rt_shared_memory_t;

typedef uint32_t (*wasm_rt_det_wait32_fn)(wasm_rt_shared_memory_t *, uint64_t, uint32_t, int64_t);
typedef uint32_t (*wasm_rt_det_wait64_fn)(wasm_rt_shared_memory_t *, uint64_t, uint64_t, int64_t);
typedef uint32_t (*wasm_rt_det_notify_fn)(wasm_rt_shared_memory_t *, uint64_t, uint32_t);

void wasm_rt_trap(wasm_rt_trap_t code);
void wasm_rt_set_det_atomic_hooks(wasm_rt_det_wait32_fn w32, wasm_rt_det_wait64_fn w64,
                                  wasm_rt_det_notify_fn n);

#endif
