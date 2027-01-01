// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Lean driver-side Falsim harness libraries (`sancov = False`) shared between
//! `//tools/falsim:exploration` and the host CLI wrappers without pulling `cladefsd`,
//! `cladefs_core`, `local_cell`, `rusqlite`, or `tonic`.

#![deny(clippy::undocumented_unsafe_blocks)]
#![recursion_limit = "256"]

#[cfg(all(target_os = "linux", not(madsim)))]
pub mod chaos_client;
#[cfg(all(target_os = "linux", not(madsim)))]
pub mod chaos_oracle;
#[cfg(all(target_os = "linux", not(madsim)))]
pub mod cluster_audit;
