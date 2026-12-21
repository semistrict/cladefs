// SPDX-License-Identifier: GPL-2.0 OR BSD-3-Clause
// Copyright 2026 The cladefs Authors. All rights reserved.
// Minimal stub for wasm2c-generated uk.h so park_test includes the real gpl/host/host.h without
// requiring the unkernel/wabt submodules.
#ifndef CLADEFS_PARK_TEST_UK_H
#define CLADEFS_PARK_TEST_UK_H

#include <stdint.h>

typedef uint64_t u64;
typedef uint32_t u32;
typedef uint16_t u16;
typedef struct {
	int unused;
} w2c_uk;

#endif
