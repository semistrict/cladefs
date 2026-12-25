// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! VM-process wire protocol, codec, client, and the memory backend's protocol for cladefsd.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod client;
pub mod codec;
pub mod device;
// cladefs: the protocol of cladefsd's memory backend, which serves a VM process's memory, spoken
// by both ends (board 15017).
#[cfg(unix)]
pub mod memory_backend;
pub mod scm;
pub mod wire;

pub use client::{CellClient, CustomStage, DaemonConnection, spawn_on_replies};
pub use codec::{BlockAttached, BlockRun};
pub use device::DaemonDevice;
