// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Optional in-process C FFI backend linking `unkernel`'s `libunkernel_w2c.a` static archive
//! (`unkernel_w2c.h`).
//!
//! Enabled only when compiled with the `w2c_lib` feature (kept off by default so standard
//! BSD-3-Clause builds do not link GPL-2.0 guest kernel code; prefer [`crate::W2cProcessVm`]
//! whenever a standalone helper binary is available for full two-layer OS process + Seatbelt /
//! seccomp-bpf isolation and GPL-2.0 process separation).
//!
//! Useful when embedding arbitrary [`BlockDisk`] callbacks (such as `CladefsCellBacking` or
//! FSKit `FSBlockDeviceResource`) in-process without JIT / `MAP_JIT`.

use crate::block::BlockDisk;
use crate::kernel::ExitResult;
use crate::vsock::VsockStream;
use crate::wasi::ConsoleSink;
use anyhow::Result;
use std::time::Duration;

/// Configuration for booting an in-process `libunkernel_w2c.a` VM.
pub struct W2cLibConfig {
    /// Optional runtime CPIO initramfs override.
    pub initrd: Option<Vec<u8>>,
    /// Optional Linux kernel command line override.
    pub cmdline: Option<String>,
    /// Linear memory size in MiB (default: 128, minimum: 64).
    pub memory_mib: u64,
    /// Attached host block devices (`/dev/wda`, `/dev/wdb`, ...).
    pub disks: Vec<Box<dyn BlockDisk>>,
    /// Enable `AF_VSOCK` (`kwvsock`). Defaults to `true`.
    pub vsock: bool,
    /// Optional guest console output callback.
    pub console_sink: Option<ConsoleSink>,
}

impl W2cLibConfig {
    pub fn new() -> Self {
        Self {
            initrd: None,
            cmdline: None,
            memory_mib: 128,
            disks: Vec::new(),
            vsock: true,
            console_sink: None,
        }
    }
}

impl Default for W2cLibConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// Returns `true` if `libunkernel_w2c.a` is linked into this binary (`feature = "w2c_lib"`).
pub const fn is_available() -> bool {
    cfg!(feature = "w2c_lib")
}

#[cfg(feature = "w2c_lib")]
mod imp {
    use super::*;
    use crate::kernel::ExitKind;
    use crate::vsock::{VSOCK_HEADER_SIZE, VsockAction, VsockHost};
    use anyhow::{Context, anyhow, bail, ensure};
    use std::collections::VecDeque;
    use std::ffi::{CString, c_char, c_int, c_void};
    use std::io;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::ptr::{self, NonNull};
    use std::slice;
    use std::sync::{Arc, Condvar, Mutex, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::Instant;

    const KW_W2C_MAX_DISKS: usize = 16;
    const KW_W2C_BLK_F_RO: u32 = 1 << 0;
    const KW_W2C_BLK_F_FLUSH: u32 = 1 << 1;
    const KW_W2C_BLK_F_DISCARD: u32 = 1 << 2;
    const KW_W2C_BLK_F_WRITE_ZEROES: u32 = 1 << 3;

    const KW_W2C_ERR_INVALID: c_int = -1;
    const KW_W2C_ERR_TRAP: c_int = -2;
    const KW_W2C_ERR_STOPPED: c_int = -3;

    const KW_EIO: c_int = 5;
    const KW_EAGAIN: c_int = 11;
    const KW_EINVAL: c_int = 22;
    const KW_EROFS: c_int = 30;
    const KW_EOPNOTSUPP: c_int = 95;
    const ZERO_CHUNK_BYTES: usize = 65_536;
    const MAX_GUEST_TX_PAYLOAD: usize = 64 * 1024;
    const MAX_PENDING_GUEST_TX_BYTES: usize = 4 * 1024 * 1024;
    const DELIVER_RETRY_DELAY: Duration = Duration::from_millis(5);

    #[repr(C)]
    struct KwW2cVm {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct KwW2cBlkInfo {
        size: u64,
        flags: u32,
        block_size: u32,
    }

    #[repr(C)]
    struct KwW2cBlkOps {
        ctx: *mut c_void,
        info: KwW2cBlkInfo,
        read: Option<unsafe extern "C" fn(*mut c_void, u64, *mut u8, usize) -> c_int>,
        write: Option<unsafe extern "C" fn(*mut c_void, u64, *const u8, usize) -> c_int>,
        flush: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
        discard: Option<unsafe extern "C" fn(*mut c_void, u64, usize) -> c_int>,
        write_zeroes: Option<unsafe extern "C" fn(*mut c_void, u64, usize) -> c_int>,
    }

    #[repr(C)]
    struct KwW2cVsockOps {
        ctx: *mut c_void,
        on_init: Option<unsafe extern "C" fn(*mut c_void, u32, u32)>,
        on_send: Option<unsafe extern "C" fn(*mut c_void, *const u8, *const u8, u32) -> c_int>,
    }

    #[repr(C)]
    struct KwW2cConfig {
        mem_mib: usize,
        cmdline: *const c_char,
        initrd: *const u8,
        initrd_len: usize,
        disks: *const KwW2cBlkOps,
        num_disks: usize,
        vsock: *const KwW2cVsockOps,
        console_write: Option<unsafe extern "C" fn(*mut c_void, *const u8, usize)>,
        console_ctx: *mut c_void,
        stdin_fd: c_int,
    }

    unsafe extern "C" {
        fn kw_w2c_create(cfg: *const KwW2cConfig) -> *mut KwW2cVm;
        fn kw_w2c_destroy(vm: *mut KwW2cVm);
        fn kw_w2c_run(vm: *mut KwW2cVm) -> c_int;
        fn kw_w2c_vsock_deliver(vm: *mut KwW2cVm, pkt: *const u8, len: u32) -> c_int;
        fn kw_w2c_vsock_notify(vm: *mut KwW2cVm);
        fn kw_w2c_request_stop(vm: *mut KwW2cVm);
        fn kw_w2c_last_trap(vm: *const KwW2cVm) -> c_int;
    }

    struct LiveVmPtr {
        ptr: Mutex<Option<NonNull<KwW2cVm>>>,
    }

    // SAFETY: `kw_w2c_vsock_deliver`, `kw_w2c_vsock_notify`, and `kw_w2c_request_stop` are
    // documented thread-safe in `unkernel_w2c.h`, and `LiveVmPtr`'s mutex prevents
    // `kw_w2c_destroy` from freeing the pointer while another thread is calling them.
    unsafe impl Send for LiveVmPtr {}
    unsafe impl Sync for LiveVmPtr {}

    impl LiveVmPtr {
        fn new() -> Arc<Self> {
            Arc::new(Self { ptr: Mutex::new(None) })
        }

        fn set(&self, ptr: NonNull<KwW2cVm>) {
            *self.ptr.lock().unwrap_or_else(|e| e.into_inner()) = Some(ptr);
        }

        fn take(&self) -> Option<NonNull<KwW2cVm>> {
            self.ptr.lock().unwrap_or_else(|e| e.into_inner()).take()
        }

        fn is_live(&self) -> bool {
            self.ptr.lock().unwrap_or_else(|e| e.into_inner()).is_some()
        }

        fn deliver_vsock(&self, pkt: &[u8]) -> bool {
            let Ok(len) = u32::try_from(pkt.len()) else {
                return false;
            };
            let guard = self.ptr.lock().unwrap_or_else(|e| e.into_inner());
            let Some(vm) = *guard else {
                return false;
            };
            // SAFETY: `vm` is live while `guard` is held and `pkt` is valid for `len` bytes.
            unsafe { kw_w2c_vsock_deliver(vm.as_ptr(), pkt.as_ptr(), len) == 0 }
        }

        fn notify_vsock(&self) {
            let guard = self.ptr.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(vm) = *guard {
                // SAFETY: `vm` is live while `guard` is held.
                unsafe { kw_w2c_vsock_notify(vm.as_ptr()) };
            }
        }

        fn request_stop(&self) {
            let guard = self.ptr.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(vm) = *guard {
                // SAFETY: `vm` is live while `guard` is held.
                unsafe { kw_w2c_request_stop(vm.as_ptr()) };
            }
        }
    }

    enum LibVsockEvent {
        Init { guest_cid: u32, rx_max: u32 },
        GuestPacket { hdr: [u8; VSOCK_HEADER_SIZE], payload: Vec<u8> },
        Connect { port: u32, timeout: Duration, reply: mpsc::Sender<io::Result<VsockStream>> },
        Action(VsockAction),
        Stop,
    }

    struct LibVsockQueueState {
        events: VecDeque<LibVsockEvent>,
        guest_tx_bytes: usize,
        guest_tx_throttled: bool,
        closed: bool,
    }

    /// Non-reentrant event queue feeding the dedicated `cladefs-w2c-lib-vsock` pump thread that
    /// exclusively owns `VsockHost`, runs `poll_timers`, and delivers packets via peek-then-pop.
    struct LibVsockQueue {
        state: Mutex<LibVsockQueueState>,
        cv: Condvar,
    }

    impl LibVsockQueue {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(LibVsockQueueState {
                    events: VecDeque::new(),
                    guest_tx_bytes: 0,
                    guest_tx_throttled: false,
                    closed: false,
                }),
                cv: Condvar::new(),
            })
        }

        fn push(&self, ev: LibVsockEvent) {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.closed {
                drop(ev);
                return;
            }
            st.events.push_back(ev);
            self.cv.notify_one();
        }

        fn push_guest_packet(&self, hdr: [u8; VSOCK_HEADER_SIZE], payload: Vec<u8>) -> c_int {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.closed {
                return -KW_EIO;
            }
            let cost = VSOCK_HEADER_SIZE.saturating_add(payload.len());
            if st.guest_tx_bytes.saturating_add(cost) > MAX_PENDING_GUEST_TX_BYTES {
                st.guest_tx_throttled = true;
                return -KW_EAGAIN;
            }
            st.guest_tx_bytes = st.guest_tx_bytes.saturating_add(cost);
            st.events.push_back(LibVsockEvent::GuestPacket { hdr, payload });
            self.cv.notify_one();
            0
        }

        fn close(&self) {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.closed = true;
            st.events.clear();
            st.guest_tx_bytes = 0;
            self.cv.notify_all();
        }

        fn drain_or_wait(
            &self,
            out: &mut Vec<LibVsockEvent>,
            deadline: Option<Instant>,
        ) -> (bool, bool) {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.events.is_empty() && !st.closed {
                match deadline {
                    Some(dl) => {
                        let now = Instant::now();
                        if now < dl {
                            let wait =
                                dl.saturating_duration_since(now).min(Duration::from_secs(60));
                            let (next, _) =
                                self.cv.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner());
                            st = next;
                        }
                    }
                    None => {
                        let (next, _) = self
                            .cv
                            .wait_timeout(st, Duration::from_secs(1))
                            .unwrap_or_else(|e| e.into_inner());
                        st = next;
                    }
                }
            }
            let mut drained_bytes: usize = 0;
            for ev in st.events.drain(..) {
                if let LibVsockEvent::GuestPacket { ref payload, .. } = ev {
                    drained_bytes = drained_bytes
                        .saturating_add(VSOCK_HEADER_SIZE.saturating_add(payload.len()));
                }
                out.push(ev);
            }
            st.guest_tx_bytes = st.guest_tx_bytes.saturating_sub(drained_bytes);
            let resume_guest_tx =
                st.guest_tx_throttled && st.guest_tx_bytes < MAX_PENDING_GUEST_TX_BYTES / 2;
            if resume_guest_tx {
                st.guest_tx_throttled = false;
            }
            (st.closed, resume_guest_tx)
        }
    }

    fn run_w2c_lib_vsock_pump(queue: Arc<LibVsockQueue>, vm_ptr: Arc<LiveVmPtr>) {
        let notify_q = Arc::clone(&queue);
        let mut host = VsockHost::new(
            true,
            Arc::new(move |action| {
                notify_q.push(LibVsockEvent::Action(action));
            }),
        );

        let mut events: Vec<LibVsockEvent> = Vec::new();
        let mut stopped = false;
        let mut next_wait: Option<Instant> = None;

        while !stopped {
            events.clear();
            let (closed, resume_guest_tx) = queue.drain_or_wait(&mut events, next_wait);
            if resume_guest_tx {
                vm_ptr.notify_vsock();
            }
            for ev in events.drain(..) {
                match ev {
                    LibVsockEvent::Init { guest_cid, rx_max } => {
                        let _ = host.driver_init(guest_cid, rx_max);
                    }
                    LibVsockEvent::GuestPacket { hdr, payload } => {
                        let _ = host.handle_raw_guest_packet(&hdr, &payload);
                    }
                    LibVsockEvent::Connect { port, timeout, reply } => {
                        let _ = host.start_connect(port, timeout, reply);
                    }
                    LibVsockEvent::Action(action) => {
                        let _ = host.handle_action(action);
                    }
                    LibVsockEvent::Stop => {
                        stopped = true;
                        break;
                    }
                }
            }
            if stopped || closed {
                break;
            }

            let (_, timer_deadline) = host.poll_timers(Instant::now());

            // Deliver host -> guest packets via peek-then-pop so delivery backpressure leaves
            // undelivered packets in `VsockHost::to_guest` rather than dropping them.
            let mut deliver_retry: Option<Instant> = None;
            while let Some(pkt) = host.peek_to_guest_packet() {
                if vm_ptr.deliver_vsock(pkt) {
                    let _ = host.pop_to_guest_packet();
                } else {
                    if !vm_ptr.is_live() {
                        stopped = true;
                    } else {
                        deliver_retry = Instant::now().checked_add(DELIVER_RETRY_DELAY);
                    }
                    break;
                }
            }

            next_wait = match (timer_deadline, deliver_retry) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
        }

        queue.close();
        host.abort_all();
    }

    fn io_err_to_kw_errno(err: &std::io::Error) -> c_int {
        match err.raw_os_error() {
            Some(libc::EROFS) => -KW_EROFS,
            Some(libc::EOPNOTSUPP) => -KW_EOPNOTSUPP,
            _ => -KW_EIO,
        }
    }

    unsafe extern "C" fn blk_read_cb(
        ctx: *mut c_void,
        offset: u64,
        buf: *mut u8,
        len: usize,
    ) -> c_int {
        let res = catch_unwind(AssertUnwindSafe(|| {
            if ctx.is_null() || (buf.is_null() && len > 0) {
                return -KW_EIO;
            }
            // SAFETY: `ctx` points to a live `Box<dyn BlockDisk>` owned by the VM thread.
            let disk: &dyn BlockDisk = unsafe { &*ctx.cast::<Box<dyn BlockDisk>>() }.as_ref();
            let dst = if len == 0 {
                &mut []
            } else {
                // SAFETY: `wasm2c-host.c` validated `buf..buf+len` within guest linear memory.
                unsafe { slice::from_raw_parts_mut(buf, len) }
            };
            match disk.read_at(offset, dst) {
                Ok(()) => 0,
                Err(e) => io_err_to_kw_errno(&e),
            }
        }));
        res.unwrap_or(-KW_EIO)
    }

    unsafe extern "C" fn blk_write_cb(
        ctx: *mut c_void,
        offset: u64,
        buf: *const u8,
        len: usize,
    ) -> c_int {
        let res = catch_unwind(AssertUnwindSafe(|| {
            if ctx.is_null() || (buf.is_null() && len > 0) {
                return -KW_EIO;
            }
            // SAFETY: `ctx` points to a live `Box<dyn BlockDisk>` owned by the VM thread.
            let disk: &dyn BlockDisk = unsafe { &*ctx.cast::<Box<dyn BlockDisk>>() }.as_ref();
            if disk.read_only() {
                return -KW_EROFS;
            }
            let src = if len == 0 {
                &[]
            } else {
                // SAFETY: `wasm2c-host.c` validated `buf..buf+len` within guest linear memory.
                unsafe { slice::from_raw_parts(buf, len) }
            };
            match disk.write_at(offset, src) {
                Ok(()) => 0,
                Err(e) => io_err_to_kw_errno(&e),
            }
        }));
        res.unwrap_or(-KW_EIO)
    }

    unsafe extern "C" fn blk_flush_cb(ctx: *mut c_void) -> c_int {
        let res = catch_unwind(AssertUnwindSafe(|| {
            if ctx.is_null() {
                return -KW_EIO;
            }
            // SAFETY: `ctx` points to a live `Box<dyn BlockDisk>` owned by the VM thread.
            let disk: &dyn BlockDisk = unsafe { &*ctx.cast::<Box<dyn BlockDisk>>() }.as_ref();
            match disk.flush() {
                Ok(()) => 0,
                Err(e) => io_err_to_kw_errno(&e),
            }
        }));
        res.unwrap_or(-KW_EIO)
    }

    unsafe extern "C" fn blk_discard_cb(ctx: *mut c_void, offset: u64, len: usize) -> c_int {
        let res = catch_unwind(AssertUnwindSafe(|| {
            if ctx.is_null() {
                return -KW_EIO;
            }
            // SAFETY: `ctx` points to a live `Box<dyn BlockDisk>` owned by the VM thread.
            let disk: &dyn BlockDisk = unsafe { &*ctx.cast::<Box<dyn BlockDisk>>() }.as_ref();
            if disk.read_only() {
                return -KW_EROFS;
            }
            match disk.discard(offset, len as u64) {
                Ok(()) => 0,
                Err(e) => io_err_to_kw_errno(&e),
            }
        }));
        res.unwrap_or(-KW_EIO)
    }

    unsafe extern "C" fn blk_write_zeroes_cb(ctx: *mut c_void, offset: u64, len: usize) -> c_int {
        let res = catch_unwind(AssertUnwindSafe(|| {
            if ctx.is_null() {
                return -KW_EIO;
            }
            // SAFETY: `ctx` points to a live `Box<dyn BlockDisk>` owned by the VM thread.
            let disk: &dyn BlockDisk = unsafe { &*ctx.cast::<Box<dyn BlockDisk>>() }.as_ref();
            if disk.read_only() {
                return -KW_EROFS;
            }
            let zeros = vec![0u8; ZERO_CHUNK_BYTES];
            let mut rem = len;
            let mut cur = offset;
            while rem > 0 {
                let n = rem.min(zeros.len());
                if let Err(e) = disk.write_at(cur, &zeros[..n]) {
                    return io_err_to_kw_errno(&e);
                }
                cur = cur.saturating_add(n as u64);
                rem -= n;
            }
            0
        }));
        res.unwrap_or(-KW_EIO)
    }

    unsafe extern "C" fn vsock_on_init_cb(ctx: *mut c_void, guest_cid: u32, rx_max: u32) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            if ctx.is_null() {
                return;
            }
            // SAFETY: `ctx` points to a live `LibVsockQueue` owned by the VM thread.
            let queue = unsafe { &*ctx.cast::<LibVsockQueue>() };
            queue.push(LibVsockEvent::Init { guest_cid, rx_max });
        }));
    }

    unsafe extern "C" fn vsock_on_send_cb(
        ctx: *mut c_void,
        hdr44: *const u8,
        data: *const u8,
        len: u32,
    ) -> c_int {
        let res = catch_unwind(AssertUnwindSafe(|| {
            if ctx.is_null() || hdr44.is_null() || (data.is_null() && len > 0) {
                return -KW_EINVAL;
            }
            let Ok(payload_len) = usize::try_from(len) else {
                return -KW_EINVAL;
            };
            if payload_len > MAX_GUEST_TX_PAYLOAD {
                return -KW_EINVAL;
            }
            // SAFETY: `ctx` points to a live `LibVsockQueue`; `hdr44` has 44 bytes and `data`
            // has `payload_len` bytes validated by `wasm2c-host.c`.
            let queue = unsafe { &*ctx.cast::<LibVsockQueue>() };
            let mut hdr = [0u8; VSOCK_HEADER_SIZE];
            hdr.copy_from_slice(unsafe { slice::from_raw_parts(hdr44, VSOCK_HEADER_SIZE) });
            let payload = if payload_len == 0 {
                Vec::new()
            } else {
                unsafe { slice::from_raw_parts(data, payload_len) }.to_vec()
            };
            queue.push_guest_packet(hdr, payload)
        }));
        res.unwrap_or(-KW_EIO)
    }

    unsafe extern "C" fn console_write_cb(ctx: *mut c_void, data: *const u8, len: usize) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            if ctx.is_null() || data.is_null() || len == 0 {
                return;
            }
            // SAFETY: `ctx` points to a live `ConsoleSink` owned by the VM thread.
            let sink = unsafe { &*ctx.cast::<ConsoleSink>() };
            let bytes = unsafe { slice::from_raw_parts(data, len) };
            sink(bytes);
        }));
    }

    struct ExitSignal {
        state: Mutex<Option<ExitResult>>,
    }

    impl ExitSignal {
        fn new() -> Arc<Self> {
            Arc::new(Self { state: Mutex::new(None) })
        }

        fn get(&self) -> Option<ExitResult> {
            self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }

        fn set(&self, res: ExitResult) {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if g.is_none() {
                *g = Some(res);
            }
        }
    }

    /// Live in-process `libunkernel_w2c.a` VM running on a dedicated OS thread.
    pub struct W2cLibVm {
        vm_ptr: Arc<LiveVmPtr>,
        vsock_queue: Option<Arc<LibVsockQueue>>,
        exit_signal: Arc<ExitSignal>,
        vsock_thread: Mutex<Option<JoinHandle<()>>>,
        thread: Mutex<Option<JoinHandle<()>>>,
    }

    impl W2cLibVm {
        pub fn boot(config: W2cLibConfig) -> Result<Self> {
            ensure!(
                config.disks.len() <= KW_W2C_MAX_DISKS,
                "too many disks ({} > {KW_W2C_MAX_DISKS})",
                config.disks.len()
            );

            let vm_ptr = LiveVmPtr::new();
            let exit_signal = ExitSignal::new();

            let (vsock_queue, vsock_thread) = if config.vsock {
                let queue = LibVsockQueue::new();
                let q_pump = Arc::clone(&queue);
                let vm_pump = Arc::clone(&vm_ptr);
                // Dedicated pump thread owns `VsockHost` and drives timers + peek-then-pop delivery.
                let pump = thread::Builder::new()
                    .name("cladefs-w2c-lib-vsock".into())
                    .spawn(move || {
                        run_w2c_lib_vsock_pump(q_pump, vm_pump);
                    })
                    .context("spawning cladefs-w2c-lib-vsock thread")?;
                (Some(queue), Some(pump))
            } else {
                (None, None)
            };

            let (boot_tx, boot_rx) = mpsc::channel::<Result<()>>();
            let vm_ptr_t = Arc::clone(&vm_ptr);
            let vsock_t = vsock_queue.clone();
            let exit_t = Arc::clone(&exit_signal);

            // Dedicated thread owns the `kw_w2c_vm_t` lifecycle (outside madsim simulation).
            let handle = thread::Builder::new()
                .name("cladefs-w2c-lib".into())
                .spawn(move || {
                    run_w2c_lib_thread(config, vm_ptr_t, vsock_t, exit_t, boot_tx);
                })
                .context("spawning cladefs-w2c-lib thread")?;

            match boot_rx.recv() {
                Ok(Ok(())) => Ok(Self {
                    vm_ptr,
                    vsock_queue,
                    exit_signal,
                    vsock_thread: Mutex::new(vsock_thread),
                    thread: Mutex::new(Some(handle)),
                }),
                Ok(Err(err)) => {
                    if let Some(q) = &vsock_queue {
                        q.push(LibVsockEvent::Stop);
                    }
                    if let Some(p) = vsock_thread {
                        let _ = p.join();
                    }
                    let _ = handle.join();
                    Err(err)
                }
                Err(_) => {
                    if let Some(q) = &vsock_queue {
                        q.push(LibVsockEvent::Stop);
                    }
                    if let Some(p) = vsock_thread {
                        let _ = p.join();
                    }
                    let _ = handle.join();
                    bail!("cladefs-w2c-lib thread exited before reporting boot status")
                }
            }
        }

        pub fn exit_result(&self) -> Option<ExitResult> {
            self.exit_signal.get()
        }

        pub fn connect_vsock(&self, port: u32, timeout: Duration) -> Result<VsockStream> {
            if let Some(ex) = self.exit_result() {
                bail!("w2c_lib VM already exited ({:?}: {})", ex.kind, ex.reason);
            }
            let queue =
                self.vsock_queue.as_ref().ok_or_else(|| anyhow!("vsock disabled on W2cLibVm"))?;
            let (tx, rx) = mpsc::channel();
            queue.push(LibVsockEvent::Connect { port, timeout, reply: tx });
            match rx.recv_timeout(timeout.saturating_add(Duration::from_secs(1))) {
                Ok(Ok(stream)) => Ok(stream),
                Ok(Err(err)) => Err(err.into()),
                Err(_) => bail!("timed out connecting to w2c_lib guest vsock:{port}"),
            }
        }

        pub fn stop(&self) -> Result<Option<ExitResult>> {
            if let Some(q) = &self.vsock_queue {
                q.push(LibVsockEvent::Stop);
            }
            if self.exit_signal.get().is_none() {
                self.vm_ptr.request_stop();
            }
            if let Some(h) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = h.join();
            }
            if let Some(h) = self.vsock_thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = h.join();
            }
            Ok(self.exit_signal.get())
        }
    }

    impl Drop for W2cLibVm {
        fn drop(&mut self) {
            let _ = self.stop();
        }
    }

    fn run_w2c_lib_thread(
        config: W2cLibConfig,
        vm_ptr: Arc<LiveVmPtr>,
        vsock_queue: Option<Arc<LibVsockQueue>>,
        exit_signal: Arc<ExitSignal>,
        boot_tx: mpsc::Sender<Result<()>>,
    ) {
        let cmdline_c = match config.cmdline {
            Some(ref s) => match CString::new(s.as_str()) {
                Ok(c) => Some(c),
                Err(e) => {
                    let _ = boot_tx.send(Err(anyhow!("cmdline contains NUL byte: {e}")));
                    return;
                }
            },
            None => None,
        };

        // Pin disk boxes on the heap so their addresses remain stable across `kw_w2c_run`.
        let mut disk_boxes: Vec<Box<Box<dyn BlockDisk>>> =
            config.disks.into_iter().map(Box::new).collect();
        let mut blk_ops: Vec<KwW2cBlkOps> = Vec::with_capacity(disk_boxes.len());
        for d in &mut disk_boxes {
            let ro = d.read_only();
            let mut flags = KW_W2C_BLK_F_FLUSH | KW_W2C_BLK_F_DISCARD | KW_W2C_BLK_F_WRITE_ZEROES;
            if ro {
                flags |= KW_W2C_BLK_F_RO;
            }
            blk_ops.push(KwW2cBlkOps {
                ctx: ptr::from_mut::<Box<dyn BlockDisk>>(d.as_mut()).cast::<c_void>(),
                info: KwW2cBlkInfo { size: d.size(), flags, block_size: d.block_size() },
                read: Some(blk_read_cb),
                write: Some(blk_write_cb),
                flush: Some(blk_flush_cb),
                discard: Some(blk_discard_cb),
                write_zeroes: Some(blk_write_zeroes_cb),
            });
        }

        let vsock_ops = vsock_queue.as_ref().map(|q| KwW2cVsockOps {
            ctx: Arc::as_ptr(q).cast_mut().cast::<c_void>(),
            on_init: Some(vsock_on_init_cb),
            on_send: Some(vsock_on_send_cb),
        });

        let console_box = config.console_sink.map(Box::new);
        let initrd = config.initrd;

        let cfg = KwW2cConfig {
            mem_mib: config.memory_mib.max(64) as usize,
            cmdline: cmdline_c.as_ref().map_or(ptr::null(), |c| c.as_ptr()),
            initrd: initrd.as_ref().map_or(ptr::null(), Vec::as_ptr),
            initrd_len: initrd.as_ref().map_or(0, Vec::len),
            disks: if blk_ops.is_empty() { ptr::null() } else { blk_ops.as_ptr() },
            num_disks: blk_ops.len(),
            vsock: vsock_ops.as_ref().map_or(ptr::null(), ptr::from_ref),
            console_write: console_box.as_ref().map(|_| console_write_cb as _),
            console_ctx: console_box.as_ref().map_or(ptr::null_mut(), |b| {
                ptr::from_ref::<ConsoleSink>(b.as_ref()).cast_mut().cast()
            }),
            stdin_fd: -1,
        };

        // SAFETY: All pointers in `cfg` remain valid for the duration of `kw_w2c_run` and until
        // `kw_w2c_destroy` finishes below.
        let raw_vm = unsafe { kw_w2c_create(&cfg) };
        let Some(nn_vm) = NonNull::new(raw_vm) else {
            let _ = boot_tx.send(Err(anyhow!("kw_w2c_create returned NULL")));
            return;
        };

        vm_ptr.set(nn_vm);
        let _ = boot_tx.send(Ok(()));

        // SAFETY: Runs the wasm2c kernel on this dedicated thread until exit, trap, or stop.
        let rc = unsafe { kw_w2c_run(nn_vm.as_ptr()) };
        let trap = if rc == KW_W2C_ERR_TRAP {
            // SAFETY: `nn_vm` is still alive until `kw_w2c_destroy`.
            unsafe { kw_w2c_last_trap(nn_vm.as_ptr()) }
        } else {
            0
        };

        // Clear the shared handle under the lock before freeing `kw_w2c_vm_t` so no concurrent
        // `kw_w2c_vsock_deliver` / `kw_w2c_request_stop` can race with `kw_w2c_destroy`.
        let to_destroy = vm_ptr.take();
        if let Some(q) = &vsock_queue {
            q.push(LibVsockEvent::Stop);
        }
        if let Some(vm) = to_destroy {
            // SAFETY: Exclusive owner after `vm_ptr.take()` returned `Some`.
            unsafe { kw_w2c_destroy(vm.as_ptr()) };
        }

        let res = match rc {
            0 => ExitResult { code: 0, kind: ExitKind::Halt, reason: "guest exited 0".into() },
            KW_W2C_ERR_STOPPED => {
                ExitResult { code: 0, kind: ExitKind::Stopped, reason: "stopped by host".into() }
            }
            KW_W2C_ERR_TRAP => ExitResult {
                code: 254,
                kind: ExitKind::Trap,
                reason: format!("wasm2c trap code {trap}"),
            },
            KW_W2C_ERR_INVALID => ExitResult {
                code: 255,
                kind: ExitKind::Fatal,
                reason: "kw_w2c_run returned KW_W2C_ERR_INVALID".into(),
            },
            other => ExitResult {
                code: u32::try_from(other).unwrap_or(255),
                kind: ExitKind::Panic,
                reason: format!("wasm2c guest exited with code {other}"),
            },
        };
        exit_signal.set(res);
    }
}

#[cfg(not(feature = "w2c_lib"))]
mod imp {
    use super::*;
    use anyhow::bail;

    /// Stub handle when `feature = "w2c_lib"` (`libunkernel_w2c.a`) is not linked in this build.
    pub struct W2cLibVm;

    impl W2cLibVm {
        pub fn boot(_config: W2cLibConfig) -> Result<Self> {
            bail!(
                "in-process libunkernel_w2c.a is not linked in this build (use W2cProcessVm with unkernel-fs-hardened or rebuild with --config=w2c)"
            )
        }

        pub fn exit_result(&self) -> Option<ExitResult> {
            None
        }

        pub fn connect_vsock(&self, _port: u32, _timeout: Duration) -> Result<VsockStream> {
            bail!("w2c_lib is not linked in this build")
        }

        pub fn stop(&self) -> Result<Option<ExitResult>> {
            Ok(None)
        }
    }
}

pub use imp::W2cLibVm;
