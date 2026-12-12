// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Pure-Rust headless `unkernel.wasm` host over in-process patched V8 (`v8_wasm`, board 16258).
//!
//! Runs Linux 7.3 (`unkernel.wasm`) in-process on a dedicated V8 isolate thread with:
//! - Zero Node.js, zero `.mjs` glue, zero JS parsing (`v8::Script::Compile` never called)
//! - Zero-copy `memory64` `kwdax` block devices (`/dev/kwdaxN`)
//! - `kwemu` JIT tier backed by V8's in-instance `WasmJitPool`
//! - `kwvsock` (`AF_VSOCK`) streams with Linux `eventfd` poll descriptors
//! - `kwtty` guest command execution (`exec`) and guest loopback TCP connect (`connect_guest_tcp`)

pub mod block;
pub mod cpio;
pub mod dax;
pub mod jit;
pub mod kernel;
pub mod tty;
pub mod vsock;
pub mod w2c;
pub mod w2c_lib;
pub mod wasi;
pub mod wasm_cache;

pub use block::BlockDisk;
pub use cpio::{CpioBuilder, concat_initrd};
pub use dax::{
    DAX_DEFAULT_BASE, DAX_MAX_LINEAR_BYTES, DAX_PAGE_SIZE, DAX_SECTION_SIZE, DAX_SUBSECTION_SIZE,
    DaxDevice, DaxMemoryLayout, MemoryDaxDisk,
};
pub use kernel::{ExitKind, ExitResult, UnkernelVm, VmConfig};
pub use tty::ExecOutput;
pub use vsock::VsockStream;
pub use w2c::{
    SandboxMode, W2cDiskSpec, W2cProcessConfig, W2cProcessVm, is_native_executable_magic,
    is_native_w2c_binary, is_process_already_sandboxed,
};
pub use w2c_lib::{W2cLibConfig, W2cLibVm};
pub use wasi::ConsoleSink;
