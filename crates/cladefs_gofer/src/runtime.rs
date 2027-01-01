// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `unkernel` guest lifecycle for `cladefs-gofer` (board 16864): spawns the standalone GPL-2.0
//! `cladefs-unkernel-dax` AOT `wasm2c` subprocess over `cladefsd`'s tenant VM socket, mounts the
//! cell's ext4 at `/mnt/cell` with `cladefs-lisafsd --dax-disk --shared-session`, and provides a
//! [`VsockRpcBackend`] for [`crate::transport`] (with `FIEMAP` direct-read bypass over
//! `--dax-read-fd`).

use crate::external_dax::{
    DEFAULT_DAX_PRIVATE_MIB, DaxHostReader, DaxRuntimeStats, SubprocessDaxReader,
};
use crate::fiemap_cache::{FiemapInterceptChannel, FiemapSessionState, FiemapStats};
use crate::message_limit::NegotiatedLimit;
use crate::transport::{RpcBackend, RpcChannel, RpcConnection};
use anyhow::{Context, Result, bail};
use cladefs_core::CellId;
use cladefs_lisafs_guest::DEFAULT_VSOCK_PORT;
use cladefs_lisafs_guest::wire::{
    Cursor, ErrorResp, MAX_ALLOWED_MESSAGE_SIZE, MID_ERROR, MID_INTERNAL_PREAD_SHM,
    MID_INTERNAL_PWRITE_SHM, MID_INTERNAL_SHUTDOWN, MID_MOUNT, MID_PREAD, MID_PWRITE, Mid,
    MountResp, SOCK_HEADER_LEN, ShmIoReq, SockHeader, Writer,
};
use std::io::{self, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use unkernel_host::{ShmBacking, ShmSlotPool, VsockStream, W2cDaxProcessConfig, W2cProcessVm};

/// Minimum read/write payload size routed through `kwshm` bulk slots instead of inline vsock.
const GOFER_SHM_MIN_TRANSFER: usize = 32 * 1024;

const READY_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CONSOLE_TAIL: usize = 8192;

/// Configuration for booting a cell's ext4 inside `cladefs-unkernel-dax` and running its fused
/// `cladefs-guest lisafsd`.
#[derive(Clone, Debug)]
pub struct GoferVmConfig {
    /// Path to the standalone GPL-2.0 `cladefs-unkernel-dax` executable: the unkernel kernel with
    /// `cladefs-guest` fused into it.
    pub kernel: PathBuf,
    pub memory_mib: u64,
    /// The guest's CPUs, each a thread of the helper.
    pub cpus: u32,
    /// Cap (in MiB) on anonymous/private DAX pages retained in the helper before clean private
    /// pages are reclaimed back to `PROT_NONE` (board 17007). Defaults to `64` MiB (`0` disables
    /// reclaim).
    pub dax_private_mib: u64,
    pub read_only: bool,
    /// Optional immutable uploaded version of the cell to open strictly read-only via
    /// `Opening::DiskVersion` (requires `read_only = true` and a non-zero version).
    pub version: Option<u64>,
    pub vsock_port: u32,
    /// Negotiate `/dev/kwshm` sealed-memfd bulk slots at boot (default `true`). When enabled,
    /// setup failures fail hard instead of silently falling back to inline vsock.
    pub enable_shm: bool,
    #[cfg(test)]
    pub(crate) init_extra_args: Vec<String>,
    #[cfg(test)]
    pub(crate) ready_timeout: Option<Duration>,
}

impl GoferVmConfig {
    pub fn new(kernel: PathBuf) -> Self {
        Self {
            kernel,
            memory_mib: 256,
            cpus: 2,
            dax_private_mib: DEFAULT_DAX_PRIVATE_MIB,
            read_only: false,
            version: None,
            vsock_port: DEFAULT_VSOCK_PORT,
            enable_shm: false,
            #[cfg(test)]
            init_extra_args: Vec::new(),
            #[cfg(test)]
            ready_timeout: None,
        }
    }
}

/// Boot timing telemetry for `CLADEFS_GOFER_STATS=1` diagnostics.
#[derive(Clone, Copy, Debug)]
pub struct GoferBootStats {
    pub total_ms: f64,
    pub vm_init_ms: f64,
    pub guest_ready_ms: f64,
}

/// Running `cladefs-unkernel-dax` subprocess mounting a cell's ext4 and serving `cladefs-lisafsd`
/// over `AF_VSOCK`.
pub struct GoferVm {
    vm: Arc<W2cProcessVm>,
    vsock_port: u32,
    next_generation: Arc<AtomicU64>,
    dax_reader: Option<Arc<dyn DaxHostReader>>,
    shm_pool: Option<Arc<ShmSlotPool>>,
    boot_stats: GoferBootStats,
}

/// A `cladefs-unkernel-dax` spawned for a [`GoferVm`], whose guest is booting: what a gofer
/// confines itself with ([`Self::helper_pidfd`]) before its guest mounts the cell and speaks
/// ([`Self::ready`]). Dropped, it stops the helper.
pub struct StartingGoferVm {
    vm: Arc<W2cProcessVm>,
    ready_signal: Arc<ConsoleReadySignal>,
    ready_timeout: Duration,
    host_reader: Arc<dyn DaxHostReader>,
    vsock_port: u32,
    boot_t0: Instant,
    vm_init_ms: f64,
}

impl StartingGoferVm {
    /// A pidfd of the helper: the one process a confined gofer signals
    /// (`confine::Role::Gofer`).
    pub fn helper_pidfd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.vm.pidfd()
    }

    /// Waits for `cladefs-lisafsd` in the guest to be ready.
    pub fn ready(self) -> Result<GoferVm> {
        let ready_t0 = Instant::now();
        if let Err(err) = self.ready_signal.wait(&self.vm, self.ready_timeout) {
            // Returning the primary setup error; best-effort VM teardown without commit.
            let _ = self.vm.stop();
            return Err(err);
        }
        let guest_ready_ms = ready_t0.elapsed().as_secs_f64() * 1000.0;
        let total_ms = self.boot_t0.elapsed().as_secs_f64() * 1000.0;
        let vm_init_ms = self.vm_init_ms;
        let boot_stats = GoferBootStats { total_ms, vm_init_ms, guest_ready_ms };
        Ok(GoferVm {
            vm: self.vm,
            vsock_port: self.vsock_port,
            next_generation: Arc::new(AtomicU64::new(1)),
            dax_reader: Some(self.host_reader),
            shm_pool: None,
            boot_stats,
        })
    }
}

impl GoferVm {
    /// Spawns `cladefs-unkernel-dax` connected to `cladefsd`'s VM socket at `vm_socket`, opens
    /// `cell`, mounts its ext4, and starts `cladefs-lisafsd --dax-disk --shared-session`.
    pub fn start_external(
        vm_socket: &std::path::Path,
        cell: CellId,
        cfg: &GoferVmConfig,
    ) -> Result<Self> {
        Self::spawn_external(vm_socket, cell, cfg)?.ready()
    }

    /// Spawns `cladefs-unkernel-dax` as [`Self::start_external`] does, and returns while its guest
    /// boots, before it mounts the cell.
    pub fn spawn_external(
        vm_socket: &std::path::Path,
        cell: CellId,
        cfg: &GoferVmConfig,
    ) -> Result<StartingGoferVm> {
        let boot_t0 = Instant::now();

        let (parent_dax_stream, child_dax_stream) =
            UnixStream::pair().context("creating --dax-read-fd socketpair")?;
        let host_reader: Arc<dyn DaxHostReader> =
            Arc::new(SubprocessDaxReader::new(OwnedFd::from(parent_dax_stream)));
        let child_dax_fd = OwnedFd::from(child_dax_stream);

        let ready_signal = Arc::new(ConsoleReadySignal::new(format!(
            "cladefs-lisafsd: ready vsock:{}",
            cfg.vsock_port
        )));

        // The cell may have grown since its ext4 was last mounted.
        let mode = if cfg.read_only { "--read-only" } else { "--grow" };
        let cmdline = format!(
            "console=hvc0 kw.smp=boot -- lisafsd --dax-disk /dev/kwdax0 --root /mnt/cell --vsock {} --shared-session {mode}",
            cfg.vsock_port
        );
        #[cfg(test)]
        let cmdline = {
            let mut cmdline = cmdline;
            for extra in &cfg.init_extra_args {
                cmdline.push(' ');
                cmdline.push_str(extra);
            }
            cmdline
        };
        #[cfg(test)]
        let ready_timeout = cfg.ready_timeout.unwrap_or(READY_TIMEOUT);
        #[cfg(not(test))]
        let ready_timeout = READY_TIMEOUT;

        let cell_arg = match cfg.version {
            Some(0) => bail!("version must be non-zero"),
            Some(version) => {
                if !cfg.read_only {
                    bail!("opening a version ({cell}@{version}) requires read_only = true");
                }
                format!("{cell}@{version}")
            }
            None => cell.to_string(),
        };
        let mut proc_cfg = W2cDaxProcessConfig::for_vm_socket(
            cfg.kernel.clone(),
            vm_socket.to_path_buf(),
            cell_arg,
        );
        proc_cfg.read_only = cfg.read_only;
        proc_cfg.read_only_cell = cfg.version.is_some();
        proc_cfg.memory_mib = cfg.memory_mib;
        proc_cfg.dax_private_mib = cfg.dax_private_mib;
        proc_cfg.cpus = cfg.cpus;
        proc_cfg.cmdline = Some(cmdline);
        proc_cfg.dax_read_fd = Some(child_dax_fd);
        let sig = Arc::clone(&ready_signal);
        proc_cfg.console_sink = Some(Arc::new(move |chunk| sig.push(chunk)));
        // The helper's own messages (a storage fault, a call its confinement refused), on a pipe
        // of their own that no guest writes, go to the gofer's standard error, its log: in the
        // guest's console they were seen only if the guest never came up (board 17799).
        proc_cfg.diagnostics_sink = Some(Arc::new(|chunk| {
            // Diagnostics have nowhere else to go if the gofer's own standard error is gone.
            let _ = std::io::stderr().lock().write_all(chunk);
        }));

        let vm =
            Arc::new(W2cProcessVm::boot_dax(proc_cfg).context("booting cladefs-unkernel-dax")?);
        let vm_init_ms = boot_t0.elapsed().as_secs_f64() * 1000.0;
        Ok(StartingGoferVm {
            vm,
            ready_signal,
            ready_timeout,
            host_reader,
            vsock_port: cfg.vsock_port,
            boot_t0,
            vm_init_ms,
        })
    }

    /// Returns cold-boot stage timing telemetry for this VM instance.
    pub fn boot_stats(&self) -> GoferBootStats {
        self.boot_stats
    }

    /// Returns live DAX reclaim and commit counters from `cladefs-unkernel-dax`.
    pub fn dax_stats(&self) -> Option<DaxRuntimeStats> {
        self.dax_reader.as_ref().and_then(|r| r.dax_stats())
    }

    /// Returns `true` when `/dev/kwshm` bulk slots were negotiated with `cladefs-lisafsd`.
    pub fn shm_enabled(&self) -> bool {
        self.shm_pool.is_some()
    }

    /// Returns an [`RpcBackend`] that opens `AF_VSOCK` streams to `cladefs-lisafsd` inside this VM.
    pub fn rpc_backend(&self) -> Arc<VsockRpcBackend> {
        Arc::new(VsockRpcBackend {
            vm: Arc::clone(&self.vm),
            port: self.vsock_port,
            active_client: Arc::new(AtomicBool::new(false)),
            next_generation: Arc::clone(&self.next_generation),
            dax_reader: self.dax_reader.clone(),
            shm_pool: self.shm_pool.clone(),
            last_fiemap: Mutex::new(None),
        })
    }

    /// Cleanly stops `cladefs-lisafsd`, syncs and unmounts `/mnt/cell`, and commits dirty DAX pages.
    /// Always tears down the helper process and returns the first failure from drain/unmount or stop.
    pub fn stop(self) -> Result<()> {
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let guest_res = shutdown_guest_rpc(&self.vm, self.vsock_port, generation);
        drop(self.dax_reader);
        let vm_res = self.vm.stop().context("stopping cladefs-unkernel-dax");
        match (guest_res, vm_res) {
            (Err(err), _) => Err(err),
            (Ok(()), Err(err)) => Err(err),
            (Ok(()), Ok(_)) => Ok(()),
        }
    }

    /// Simulates a sudden crash (`SIGKILL`) of `cladefs-unkernel-dax` without unmounting its ext4 or
    /// sending `MID_INTERNAL_SHUTDOWN`, leaving only already-fsynced/committed DAX writes on the
    /// cell for journal-replay recovery.
    #[cfg(test)]
    pub(crate) fn kill_unclean(self) -> Result<()> {
        use std::os::fd::AsRawFd as _;

        drop(self.dax_reader);
        // Signal via the helper's pidfd rather than a numeric PID so the concurrent reaper cannot
        // cause PID reuse to target an unrelated process.
        // SAFETY: `self.vm.pidfd()` is a live pidfd owned by `self.vm`; `siginfo` is NULL and
        // `flags` is 0 per `pidfd_send_signal(2)`.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.vm.pidfd().as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error())
                .context("pidfd_send_signal(SIGKILL) cladefs-unkernel-dax");
        }
        // Reap the killed helper via `stop()` and verify it actually died from SIGKILL rather than
        // exiting earlier on its own.
        let exit =
            self.vm.stop().context("reaping killed cladefs-unkernel-dax")?.ok_or_else(|| {
                anyhow::anyhow!("cladefs-unkernel-dax missing exit status after SIGKILL")
            })?;
        let expected_code = 128u32 + u32::try_from(libc::SIGKILL).expect("SIGKILL fits in u32");
        anyhow::ensure!(
            matches!(exit.kind, unkernel_host::ExitKind::Fatal) && exit.code == expected_code,
            "expected SIGKILL termination (Fatal/{expected_code}), got {exit:?}"
        );
        Ok(())
    }
}

/// [`RpcBackend`] opening `AF_VSOCK` streams to `cladefs-lisafsd` running inside
/// `cladefs-unkernel-dax`.
///
/// Enforces a single active LISAFS client connection at a time and stamps every stream with a
/// strictly increasing non-zero connection generation (8-byte LE prefix) so `cladefs-lisafsd
/// --shared-session` starts a fresh `Session` immediately on reconnect without racing delayed EOF
/// on the previous client's streams.
pub struct VsockRpcBackend {
    vm: Arc<W2cProcessVm>,
    port: u32,
    active_client: Arc<AtomicBool>,
    next_generation: Arc<AtomicU64>,
    dax_reader: Option<Arc<dyn DaxHostReader>>,
    shm_pool: Option<Arc<ShmSlotPool>>,
    last_fiemap: Mutex<Option<Arc<FiemapSessionState>>>,
}

impl VsockRpcBackend {
    /// Returns the FIEMAP direct-read bypass counters from the most recent client connection.
    pub fn last_fiemap_stats(&self) -> Option<FiemapStats> {
        let guard = self.last_fiemap.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().map(|s| s.stats())
    }
}

pub struct VsockRpcConnection {
    vm: Arc<W2cProcessVm>,
    port: u32,
    generation: u64,
    active_client: Arc<AtomicBool>,
    fiemap: Option<Arc<FiemapSessionState>>,
    shm_pool: Option<Arc<ShmSlotPool>>,
    max_message_size: Arc<NegotiatedLimit>,
}

impl Drop for VsockRpcConnection {
    fn drop(&mut self) {
        self.active_client.store(false, Ordering::Release);
    }
}

struct RawVsockRpcChannel {
    stream: VsockStream,
    tx_buf: Vec<u8>,
    shm: Option<Arc<ShmSlotPool>>,
    max_message_size: Arc<NegotiatedLimit>,
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn try_pwrite_shm_with<B, F>(
    pool: &ShmSlotPool<B>,
    payload: &[u8],
    mut call_raw: F,
) -> Option<io::Result<(Mid, Vec<u8>)>>
where
    B: ShmBacking,
    F: FnMut(Mid, &[u8]) -> io::Result<(Mid, Vec<u8>)>,
{
    let mut c = Cursor::new(payload);
    let (Ok(offset), Ok(fd), Ok(count_u32)) = (c.u64(), c.u64(), c.u32()) else {
        return None;
    };
    let Ok(count) = usize::try_from(count_u32) else {
        return None;
    };
    if count < GOFER_SHM_MIN_TRANSFER || c.remaining() != count {
        return None;
    }
    let Ok(data) = c.take(count) else {
        return None;
    };
    let mut lease = match pool.acquire() {
        Ok(l) => l,
        Err(err) => return Some(Err(err)),
    };
    let slot_cap = pool.slot_size();
    let mut total_written: usize = 0;
    while total_written < data.len() {
        let Some(rem) = data.len().checked_sub(total_written) else {
            return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
        };
        let chunk_len = rem.min(slot_cap);
        let Some(end) = total_written.checked_add(chunk_len) else {
            return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
        };
        let Some(chunk) = data.get(total_written..end) else {
            return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
        };
        let Ok(written_u64) = u64::try_from(total_written) else {
            return Some(Err(io::Error::from_raw_os_error(libc::EFBIG)));
        };
        let Some(off) = offset.checked_add(written_u64) else {
            return Some(Err(io::Error::from_raw_os_error(libc::EFBIG)));
        };
        let Ok(chunk_u32) = u32::try_from(chunk_len) else {
            return Some(Err(io::Error::from_raw_os_error(libc::EMSGSIZE)));
        };
        if let Err(err) = lease.write_from(chunk) {
            return Some(Err(err));
        }
        let mut w = Writer::with_capacity(ShmIoReq::WIRE_SIZE);
        ShmIoReq { offset: off, fd, count: chunk_u32, slot_idx: lease.slot_idx() }.encode(&mut w);
        lease.mark_in_flight();
        let (resp_mid, resp_body) = match call_raw(MID_INTERNAL_PWRITE_SHM, w.as_slice()) {
            Ok(r) => {
                lease.mark_idle();
                r
            }
            Err(err) => return Some(Err(err)),
        };
        if resp_mid != MID_INTERNAL_PWRITE_SHM {
            if total_written > 0 {
                break;
            }
            return Some(Ok((resp_mid, resp_body)));
        }
        let Ok(written_u64) = Cursor::new(&resp_body).u64() else {
            return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
        };
        let Ok(written) = usize::try_from(written_u64) else {
            return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
        };
        if written > chunk_len {
            return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
        }
        let Some(next_total) = total_written.checked_add(written) else {
            return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
        };
        total_written = next_total;
        if written < chunk_len {
            break;
        }
    }
    let Ok(total_u64) = u64::try_from(total_written) else {
        return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
    };
    let mut w = Writer::with_capacity(8);
    w.u64(total_u64);
    Some(Ok((MID_PWRITE, w.into_vec())))
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn try_pread_shm_with<B, F>(
    pool: &ShmSlotPool<B>,
    max_msg: u32,
    payload: &[u8],
    mut call_raw: F,
) -> Option<io::Result<(Mid, Vec<u8>)>>
where
    B: ShmBacking,
    F: FnMut(Mid, &[u8]) -> io::Result<(Mid, Vec<u8>)>,
{
    let mut c = Cursor::new(payload);
    let (Ok(offset), Ok(fd), Ok(count_u32), Ok(_pad)) = (c.u64(), c.u64(), c.u32(), c.u32()) else {
        return None;
    };
    let Ok(count) = usize::try_from(count_u32) else {
        return None;
    };
    if c.remaining() != 0 || count < GOFER_SHM_MIN_TRANSFER {
        return None;
    }
    let Some(wire_resp_len) = u64::from(count_u32).checked_add(8) else {
        return None;
    };
    if wire_resp_len > u64::from(max_msg) {
        return None;
    }
    let Some(out_cap) = count.checked_add(8) else {
        return None;
    };
    let mut lease = match pool.acquire() {
        Ok(l) => l,
        Err(err) => return Some(Err(err)),
    };
    let slot_cap = pool.slot_size();
    let mut out = vec![0u8; out_cap];
    let mut total_read: usize = 0;
    while total_read < count {
        let Some(rem) = count.checked_sub(total_read) else {
            return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
        };
        let chunk_len = rem.min(slot_cap);
        let Ok(read_u64) = u64::try_from(total_read) else {
            return Some(Err(io::Error::from_raw_os_error(libc::EINVAL)));
        };
        let Some(off) = offset.checked_add(read_u64) else {
            return Some(Err(io::Error::from_raw_os_error(libc::EINVAL)));
        };
        let Ok(chunk_u32) = u32::try_from(chunk_len) else {
            return Some(Err(io::Error::from_raw_os_error(libc::EMSGSIZE)));
        };
        let mut w = Writer::with_capacity(ShmIoReq::WIRE_SIZE);
        ShmIoReq { offset: off, fd, count: chunk_u32, slot_idx: lease.slot_idx() }.encode(&mut w);
        lease.mark_in_flight();
        let (resp_mid, resp_body) = match call_raw(MID_INTERNAL_PREAD_SHM, w.as_slice()) {
            Ok(r) => {
                lease.mark_idle();
                r
            }
            Err(err) => return Some(Err(err)),
        };
        if resp_mid != MID_INTERNAL_PREAD_SHM {
            if total_read > 0 {
                break;
            }
            return Some(Ok((resp_mid, resp_body)));
        }
        let Ok(got_u64) = Cursor::new(&resp_body).u64() else {
            return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
        };
        let Ok(got) = usize::try_from(got_u64) else {
            return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
        };
        if got > chunk_len {
            return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
        }
        if got > 0 {
            let Some(dst_start) = total_read.checked_add(8) else {
                return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
            };
            let Some(dst_end) = dst_start.checked_add(got) else {
                return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
            };
            let Some(dst) = out.get_mut(dst_start..dst_end) else {
                return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
            };
            if let Err(err) = lease.read_into(dst) {
                return Some(Err(err));
            }
        }
        let Some(next_total) = total_read.checked_add(got) else {
            return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
        };
        total_read = next_total;
        if got < chunk_len {
            break;
        }
    }
    let Some(final_len) = total_read.checked_add(8) else {
        return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
    };
    let Ok(total_u64) = u64::try_from(total_read) else {
        return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
    };
    out.truncate(final_len);
    let Some(hdr_dst) = out.get_mut(..8) else {
        return Some(Err(io::Error::from_raw_os_error(libc::EIO)));
    };
    hdr_dst.copy_from_slice(&total_u64.to_le_bytes());
    Some(Ok((MID_PREAD, out)))
}

impl RawVsockRpcChannel {
    fn call_raw(&mut self, mid: Mid, payload: &[u8]) -> io::Result<(Mid, Vec<u8>)> {
        let len = u32::try_from(payload.len())
            .map_err(|_| io::Error::from_raw_os_error(libc::EMSGSIZE))?;
        let hdr = SockHeader { payload_len: len, mid }.encode();
        // Coalesce header + payload into one `write_all` so `unkernel_host::vsock` emits a
        // single vsock packet and a single `IRQ_VSOCK` interrupt per RPC.
        self.tx_buf.clear();
        self.tx_buf.reserve(SOCK_HEADER_LEN + payload.len());
        self.tx_buf.extend_from_slice(&hdr);
        self.tx_buf.extend_from_slice(payload);
        self.stream.write_all(&self.tx_buf)?;
        let mut resp_hdr = [0u8; SOCK_HEADER_LEN];
        self.stream.read_exact(&mut resp_hdr)?;
        let decoded = SockHeader::decode(&resp_hdr);
        if decoded.payload_len > MAX_ALLOWED_MESSAGE_SIZE {
            return Err(io::Error::from_raw_os_error(libc::EMSGSIZE));
        }
        let mut resp_body = vec![0u8; decoded.payload_len as usize];
        if !resp_body.is_empty() {
            self.stream.read_exact(&mut resp_body)?;
        }
        Ok((decoded.mid, resp_body))
    }
}

impl RpcChannel for RawVsockRpcChannel {
    fn call(&mut self, mid: Mid, payload: &[u8]) -> io::Result<(Mid, Vec<u8>)> {
        if let Some(pool) = self.shm.clone() {
            match mid {
                MID_PWRITE => {
                    if let Some(res) =
                        try_pwrite_shm_with(&pool, payload, |m, p| self.call_raw(m, p))
                    {
                        return res;
                    }
                }
                MID_PREAD => {
                    let max_msg = self.max_message_size.bytes();
                    if let Some(res) =
                        try_pread_shm_with(&pool, max_msg, payload, |m, p| self.call_raw(m, p))
                    {
                        return res;
                    }
                }
                _ => {}
            }
        }
        let res = self.call_raw(mid, payload)?;
        if mid == MID_MOUNT
            && res.0 == MID_MOUNT
            && let Ok(mount) = MountResp::decode(&mut Cursor::new(&res.1))
        {
            self.max_message_size.set(mount.max_message_size);
        }
        Ok(res)
    }
}

enum VsockRpcChannelInner {
    Raw(RawVsockRpcChannel),
    Fiemap(FiemapInterceptChannel<RawVsockRpcChannel>),
}

pub struct VsockRpcChannel(VsockRpcChannelInner);

impl RpcBackend for VsockRpcBackend {
    type Connection = VsockRpcConnection;

    fn open_connection(&self) -> io::Result<Self::Connection> {
        if self
            .active_client
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let fiemap = self.dax_reader.as_ref().map(|r| FiemapSessionState::new(Arc::clone(r)));
        if let Some(session) = &fiemap {
            *self.last_fiemap.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(session));
        }
        Ok(VsockRpcConnection {
            vm: Arc::clone(&self.vm),
            port: self.port,
            generation,
            active_client: Arc::clone(&self.active_client),
            fiemap,
            shm_pool: self.shm_pool.clone(),
            max_message_size: Arc::new(NegotiatedLimit::new()),
        })
    }
}

impl RpcConnection for VsockRpcConnection {
    type Channel = VsockRpcChannel;

    fn open_channel(&self) -> io::Result<Self::Channel> {
        let mut stream = self.vm.connect_vsock(self.port, CONNECT_TIMEOUT).map_err(|err| {
            io::Error::other(format!("vsock connect port {}: {err:#}", self.port))
        })?;
        stream.write_all(&self.generation.to_le_bytes())?;
        let raw = RawVsockRpcChannel {
            stream,
            tx_buf: Vec::with_capacity(4096),
            shm: self.shm_pool.clone(),
            max_message_size: Arc::clone(&self.max_message_size),
        };
        match &self.fiemap {
            Some(session) => Ok(VsockRpcChannel(VsockRpcChannelInner::Fiemap(
                FiemapInterceptChannel::new(raw, Arc::clone(session)),
            ))),
            None => Ok(VsockRpcChannel(VsockRpcChannelInner::Raw(raw))),
        }
    }
}

impl RpcChannel for VsockRpcChannel {
    fn call(&mut self, mid: Mid, payload: &[u8]) -> io::Result<(Mid, Vec<u8>)> {
        match &mut self.0 {
            VsockRpcChannelInner::Raw(ch) => ch.call(mid, payload),
            VsockRpcChannelInner::Fiemap(ch) => ch.call(mid, payload),
        }
    }
}

struct ConsoleReadyState {
    ready: bool,
    tail: String,
}

struct ConsoleReadySignal {
    needle: String,
    state: Mutex<ConsoleReadyState>,
    cv: Condvar,
}

impl ConsoleReadySignal {
    fn new(needle: String) -> Self {
        Self {
            needle,
            state: Mutex::new(ConsoleReadyState { ready: false, tail: String::new() }),
            cv: Condvar::new(),
        }
    }

    fn push(&self, chunk: &[u8]) {
        let text = String::from_utf8_lossy(chunk);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.tail.push_str(&text);
        if st.tail.len() > MAX_CONSOLE_TAIL {
            let mut cut = st.tail.len() - MAX_CONSOLE_TAIL;
            while !st.tail.is_char_boundary(cut) {
                cut += 1;
            }
            st.tail.drain(..cut);
        }
        if !st.ready && st.tail.contains(&self.needle) {
            st.ready = true;
            self.cv.notify_all();
        }
    }

    fn wait(&self, vm: &W2cProcessVm, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.ready {
                return Ok(());
            }
            if let Some(ex) = vm.exit_result() {
                let tail = st.tail.clone();
                drop(st);
                bail!(
                    "guest kernel exited before cladefs-lisafsd ready ({:?}: {}): {}",
                    ex.kind,
                    ex.reason,
                    tail.trim()
                );
            }
            let now = Instant::now();
            if now >= deadline {
                let tail = st.tail.clone();
                drop(st);
                bail!("cladefs-lisafsd did not report ready within {timeout:?}: {}", tail.trim());
            }
            let slice = deadline.saturating_duration_since(now).min(Duration::from_millis(10));
            let (guard, _) = self.cv.wait_timeout(st, slice).unwrap_or_else(|e| e.into_inner());
            st = guard;
        }
    }
}

fn read_exact_vsock_timeout(
    stream: &VsockStream,
    mut buf: &mut [u8],
    deadline: Instant,
) -> io::Result<()> {
    while !buf.is_empty() {
        let n = stream.read_timeout(buf, Some(deadline))?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "vsock stream closed before completing read",
            ));
        }
        buf = &mut buf[n..];
    }
    Ok(())
}

fn shutdown_guest_rpc(vm: &W2cProcessVm, port: u32, generation: u64) -> Result<()> {
    let deadline = Instant::now() + STOP_TIMEOUT;
    let stream = vm
        .connect_vsock(port, CONNECT_TIMEOUT.min(STOP_TIMEOUT))
        .with_context(|| format!("connecting to cladefs-lisafsd vsock:{port} for shutdown"))?;
    stream
        .write_all_timeout(&generation.to_le_bytes(), Some(deadline))
        .context("writing shutdown generation")?;
    let hdr = SockHeader { payload_len: 0, mid: MID_INTERNAL_SHUTDOWN }.encode();
    stream.write_all_timeout(&hdr, Some(deadline)).context("sending MID_INTERNAL_SHUTDOWN")?;

    let mut resp_hdr = [0u8; SOCK_HEADER_LEN];
    read_exact_vsock_timeout(&stream, &mut resp_hdr, deadline)
        .context("reading MID_INTERNAL_SHUTDOWN reply header")?;
    let decoded = SockHeader::decode(&resp_hdr);
    if decoded.payload_len > MAX_ALLOWED_MESSAGE_SIZE {
        bail!("oversized MID_INTERNAL_SHUTDOWN reply ({} bytes)", decoded.payload_len);
    }
    let mut body = vec![0u8; decoded.payload_len as usize];
    if !body.is_empty() {
        read_exact_vsock_timeout(&stream, &mut body, deadline)
            .context("reading MID_INTERNAL_SHUTDOWN reply body")?;
    }
    match decoded.mid {
        MID_INTERNAL_SHUTDOWN => Ok(()),
        MID_ERROR => {
            let errno = ErrorResp::decode(&mut Cursor::new(&body))
                .map(|e| e.errno as i32)
                .unwrap_or(libc::EIO);
            bail!(
                "cladefs-lisafsd clean shutdown/umount failed: {}",
                io::Error::from_raw_os_error(errno)
            );
        }
        other => bail!("unexpected reply mid {other:#x} to MID_INTERNAL_SHUTDOWN"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::serve_unix_listener;
    use block_device::BlockDevice;
    use cladefs_lisafs_guest::wire::{
        CreateCommon, Cursor, Inode, MID_CLOSE, MID_FSTAT_FS, MID_FSYNC, MID_MOUNT, MID_OPEN_AT,
        MID_OPEN_CREATE_AT, MID_PREAD, MID_PWRITE, MID_WALK, MountResp, NO_GID, NO_UID,
        SOCK_HEADER_LEN, SockHeader, StatFs, WALK_SUCCESS, Writer,
    };
    use cladefs_wire::{DaemonConnection, DaemonDevice};
    use extent_device::DeviceHolder;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::process::Command;

    fn send_lisafs_sock(sock: &mut UnixStream, mid: Mid, payload: &[u8]) -> (Mid, Vec<u8>) {
        let hdr = SockHeader { payload_len: payload.len() as u32, mid }.encode();
        sock.write_all(&hdr).unwrap();
        if !payload.is_empty() {
            sock.write_all(payload).unwrap();
        }
        let mut resp_hdr = [0u8; SOCK_HEADER_LEN];
        sock.read_exact(&mut resp_hdr).unwrap();
        let decoded = SockHeader::decode(&resp_hdr);
        let mut body = vec![0u8; decoded.payload_len as usize];
        if !body.is_empty() {
            sock.read_exact(&mut body).unwrap();
        }
        (decoded.mid, body)
    }

    fn find_artifact(rel_paths: &[&str]) -> Option<PathBuf> {
        let mut bases: Vec<PathBuf> = Vec::new();
        for var in ["RUNFILES_DIR", "TEST_SRCDIR"] {
            if let Ok(dir) = std::env::var(var) {
                let d = PathBuf::from(dir);
                bases.push(d.join("_main"));
                bases.push(d);
            }
        }
        for base in &bases {
            for rel in rel_paths {
                let p = base.join(rel);
                if p.exists() {
                    return Some(p);
                }
            }
        }
        for rel in rel_paths {
            let p = PathBuf::from(rel);
            if p.exists() {
                return Some(p);
            }
        }
        None
    }

    /// `cladefs-unkernel-dax` (`UNKERNEL_DAX_BIN`, or Bazel's output), with `cladefs-guest` fused
    /// into it.
    fn resolve_unkernel_artifacts() -> Option<PathBuf> {
        if let Ok(k) =
            std::env::var("UNKERNEL_DAX_BIN").or_else(|_| std::env::var("UNKERNEL_KERNEL"))
        {
            let p = PathBuf::from(k);
            return p.exists().then_some(p);
        }
        find_artifact(&[
            "gpl/cladefs-unkernel-dax",
            "bazel-bin/gpl/cladefs-unkernel-dax",
            "../../bazel-bin/gpl/cladefs-unkernel-dax",
        ])
    }

    /// A tool of e2fsprogs's, which a user's `PATH` may leave out.
    fn e2fs_tool(name: &str) -> Option<PathBuf> {
        ["", "/sbin/", "/usr/sbin/"]
            .into_iter()
            .map(|dir| format!("{dir}{name}"))
            .find(|bin| Command::new(bin).arg("-V").output().is_ok())
            .map(PathBuf::from)
    }

    /// The artifacts of an end-to-end test, or nothing where it may skip itself for want of one:
    /// anywhere but where `CLADEFS_REQUIRE_GOFER_E2E=1`.
    fn e2e_artifacts<const N: usize>(
        artifacts: [(&str, Option<PathBuf>); N],
    ) -> Option<[PathBuf; N]> {
        let required = std::env::var("CLADEFS_REQUIRE_GOFER_E2E").as_deref() == Ok("1");
        for (name, found) in &artifacts {
            if found.is_none() {
                assert!(!required, "CLADEFS_REQUIRE_GOFER_E2E=1 but {name} not found");
                eprintln!("skipping a gofer VM's end-to-end test: {name} not found");
                return None;
            }
        }
        Some(artifacts.map(|(_, found)| found.expect("each was found")))
    }

    /// Makes a cell with an empty ext4 of `initial_size`, laid out as a tenant's disk, and grows
    /// the cell to `grown_size`, as a `ResizeCell` before the gofer mounts it does.
    fn make_ext4_cell(
        vm_sock: &std::path::Path,
        mke2fs: &std::path::Path,
        initial_size: u64,
        grown_size: u64,
    ) -> CellId {
        let img = tempfile::NamedTempFile::new().unwrap();
        img.as_file().set_len(initial_size).unwrap();
        let status = Command::new(mke2fs)
            .args(["-q", "-F"])
            .args(ext4_layout::mke2fs_args(initial_size, 0))
            .arg(img.path())
            .status()
            .unwrap();
        assert!(status.success(), "mke2fs failed: {status}");
        seed_image_into_cell(vm_sock, img.path(), initial_size, grown_size)
    }

    fn seed_image_into_cell(
        vm_sock: &std::path::Path,
        img: &std::path::Path,
        initial_size: u64,
        grown_size: u64,
    ) -> CellId {
        let seed_conn = DaemonConnection::connect(vm_sock).unwrap();
        let seed_client = Arc::new(seed_conn.create_cell(0, grown_size * 2).unwrap());
        let cell_id = CellId { tenant: seed_client.tenant(), id: seed_client.cell() };
        {
            let dev = DaemonDevice::new(Arc::clone(&seed_client)).unwrap();
            let blocks = BlockDevice::open(
                DeviceHolder::new(dev),
                block_device::Options { max_extent_blocks: 512 },
            )
            .unwrap();
            blocks.resize(initial_size).unwrap();
            let mut f = std::fs::File::open(img).unwrap();
            let mut buf = vec![0u8; 1024 * 1024];
            let mut off = 0u64;
            while off < initial_size {
                let n = f.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                if buf[..n].iter().any(|&b| b != 0) {
                    blocks.write(off, &buf[..n]).unwrap();
                }
                off += n as u64;
            }
            blocks.resize(grown_size).unwrap();
            blocks.flush().unwrap();
            blocks.close().unwrap();
        }
        cell_id
    }

    /// End-to-end verification of boards 17006, 17007 and 17008 against a real `cladefsd`
    /// VM socket, real `unkernel` DAX kernel, and real `cladefs-lisafsd --dax-disk`:
    /// - 17006: 320 MiB ext4 cell grown to 640 MiB is auto-grown on mount (`MID_FSTAT_FS`).
    /// - 17007: writing 48 MiB with `dax_private_mib = 32` triggers private DAX page reclaim
    ///   while keeping all written data intact.
    /// - 17008: single-commit `fsync` + host `FIEMAP` direct-read bypass on reopen.
    #[test]
    fn gofer_vm_grow_reclaim_cache_and_fsync_e2e() {
        let Some([kernel, mke2fs]) = e2e_artifacts([
            ("cladefs-unkernel-dax", resolve_unkernel_artifacts()),
            ("mke2fs", e2fs_tool("mke2fs")),
        ]) else {
            return;
        };

        let dir = tempfile::tempdir().unwrap();
        let initial_size: u64 = 320 * 1024 * 1024;
        let grown_size: u64 = 640 * 1024 * 1024;
        let vm_sock = crate::test_vm_socket();
        let cell_id = make_ext4_cell(vm_sock, &mke2fs, initial_size, grown_size);

        let mut vm_cfg = GoferVmConfig::new(kernel);
        vm_cfg.dax_private_mib = 32;

        // 1. RW boot: ext4 must auto-grow 320 MiB -> 640 MiB, survive private-DAX reclaim past
        //    32 MiB.
        let payload_mib = 48usize;
        let chunk_len = 512 * 1024usize;
        {
            let gofer_vm = GoferVm::start_external(vm_sock, cell_id, &vm_cfg).unwrap();
            let boot1 = gofer_vm.boot_stats();
            eprintln!("gofer_vm E2E boot1: {boot1:?}");

            let backend = gofer_vm.rpc_backend();
            let sock_path = dir.path().join("gofer-rw.sock");
            let listener = UnixListener::bind(&sock_path).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_s = Arc::clone(&stop);
            let srv = std::thread::spawn(move || {
                serve_unix_listener(OwnedFd::from(listener), backend, stop_s).unwrap();
            });

            let mut client = UnixStream::connect(&sock_path).unwrap();
            let (mid, body) = send_lisafs_sock(&mut client, MID_MOUNT, &[]);
            assert_eq!(mid, MID_MOUNT);
            let root_fd = MountResp::decode(&mut Cursor::new(&body)).unwrap().root.control_fd;

            // Verify #17006: the mounted ext4 grew to ~613 MiB (640 MiB without its journal and
            // inode tables, vs ~298 MiB before).
            let mut w = Writer::new();
            w.u64(root_fd);
            let (mid, body) = send_lisafs_sock(&mut client, MID_FSTAT_FS, w.as_slice());
            assert_eq!(mid, MID_FSTAT_FS);
            let stfs = StatFs::decode(&mut Cursor::new(&body)).unwrap();
            let fs_bytes = stfs.blocks.saturating_mul(stfs.block_size as u64);
            eprintln!(
                "gofer_vm E2E statfs after grow: blocks={} bsize={} total={} MiB",
                stfs.blocks,
                stfs.block_size,
                fs_bytes / (1024 * 1024)
            );
            assert!(
                fs_bytes >= 600 * 1024 * 1024,
                "expected ext4 to grow to ~613 MiB, got {} MiB",
                fs_bytes / (1024 * 1024)
            );

            // Create file and write 48 MiB (> 32 MiB dax_private_mib) with fsyncs to exercise
            // private-page reclaim (board 17007) and coalesced fsync (board 17008).
            let mut w = Writer::new();
            CreateCommon { dir_fd: root_fd, uid: NO_UID, gid: NO_GID, mode: 0o644 }.encode(&mut w);
            w.u32(libc::O_RDWR as u32);
            w.sized_bytes(b"big.bin").unwrap();
            let (mid, body) = send_lisafs_sock(&mut client, MID_OPEN_CREATE_AT, w.as_slice());
            assert_eq!(mid, MID_OPEN_CREATE_AT);
            let mut c = Cursor::new(&body);
            let _inode = Inode::decode(&mut c).unwrap();
            let open_fd = c.u64().unwrap();

            let total_bytes = payload_mib * 1024 * 1024;
            let mut off = 0u64;
            let mut chunk = vec![0u8; chunk_len];
            while (off as usize) < total_bytes {
                let tag = ((off / chunk_len as u64) as u8).wrapping_mul(37).wrapping_add(11);
                chunk.fill(tag);
                let mut w = Writer::with_capacity(20 + chunk_len);
                w.u64(off);
                w.u64(open_fd);
                w.u32(chunk_len as u32);
                w.bytes(&chunk);
                let (mid, _) = send_lisafs_sock(&mut client, MID_PWRITE, w.as_slice());
                assert_eq!(mid, MID_PWRITE);
                if (off / chunk_len as u64).is_multiple_of(8) {
                    let mut w = Writer::new();
                    w.fd_array(&[open_fd]).unwrap();
                    let (mid, _) = send_lisafs_sock(&mut client, MID_FSYNC, w.as_slice());
                    assert_eq!(mid, MID_FSYNC);
                }
                off += chunk_len as u64;
            }
            let mut w = Writer::new();
            w.fd_array(&[open_fd]).unwrap();
            let (mid, _) = send_lisafs_sock(&mut client, MID_FSYNC, w.as_slice());
            assert_eq!(mid, MID_FSYNC);

            // Verify #17007: private DAX reclaim actually ran and kept retained private pages
            // within the configured 32 MiB cap.
            let dax_after_burst = gofer_vm.dax_stats().expect("ExternalDaxDisk stats available");
            eprintln!("gofer_vm E2E dax_stats after 48 MiB write burst: {dax_after_burst:?}");
            assert!(
                dax_after_burst.reclaimed_pages > 0,
                "expected private DAX reclaim to evict pages after 48 MiB burst (> 32 MiB cap), got {dax_after_burst:?}"
            );
            let retained_bytes =
                dax_after_burst.private_pages.saturating_mul(dax_after_burst.host_page_size);
            assert!(
                retained_bytes <= vm_cfg.dax_private_mib * 1024 * 1024,
                "expected retained private DAX bytes ({retained_bytes}) <= {} MiB",
                vm_cfg.dax_private_mib
            );

            // Verify #17008: in-place 4 KiB overwrite + fsync executes 1 host commit per fsync
            // (KWDAX_F_ATOMIC_COMMIT coalescing REQ_PREFLUSH | REQ_FUA), not 2. Measure per-fsync
            // deltas so a single asynchronous ext4 jbd2 background checkpoint / journal-tail
            // superblock `REQ_FUA` commit from the preceding 48 MiB burst (observed under slow
            // 4-CPU `unkernel-debug` runs) cannot cause a false failure, while broken coalescing
            // (2 commits per fsync, 0/8 single-commit fsyncs, 16 total) fails immediately.
            let commits_before = gofer_vm.dax_stats().unwrap().commits;
            let small_page = vec![0xA5u8; 4096];
            let fsync_base_off = (chunk_len / 2) as u64;
            let fsync_iters = 8u64;
            let mut per_iter = Vec::with_capacity(fsync_iters as usize);
            let mut iter_before = commits_before;
            for i in 0..fsync_iters {
                let mut w = Writer::with_capacity(20 + 4096);
                w.u64(fsync_base_off + i * 4096);
                w.u64(open_fd);
                w.u32(4096);
                w.bytes(&small_page);
                let (mid, _) = send_lisafs_sock(&mut client, MID_PWRITE, w.as_slice());
                assert_eq!(mid, MID_PWRITE);

                let mut w = Writer::new();
                w.fd_array(&[open_fd]).unwrap();
                let (mid, _) = send_lisafs_sock(&mut client, MID_FSYNC, w.as_slice());
                assert_eq!(mid, MID_FSYNC);

                let iter_after = gofer_vm.dax_stats().unwrap().commits;
                let delta = iter_after.saturating_sub(iter_before);
                assert!(delta >= 1, "expected >= 1 host commit for fsync {i}, got {delta}");
                per_iter.push(delta);
                iter_before = iter_after;
            }
            let commits_after = iter_before;
            let commit_delta = commits_after.saturating_sub(commits_before);
            let single_commits = per_iter.iter().filter(|&&d| d == 1).count() as u64;
            eprintln!(
                "gofer_vm E2E fsync commit count: {commit_delta} commits across {fsync_iters} fsyncs (per_iter={per_iter:?})"
            );
            assert!(
                single_commits >= fsync_iters - 1 && commit_delta <= fsync_iters + 1,
                "expected ~1 host commit per fsync with KWDAX_F_ATOMIC_COMMIT (at most 1 background jbd2 checkpoint commit), got {commit_delta} total (per_iter={per_iter:?}) for {fsync_iters} fsyncs"
            );

            // Spot-check early chunk (reclaimed and re-faulted from cladefsd) and last chunk.
            for idx in [0u64, 1, (total_bytes / chunk_len - 1) as u64] {
                let expected = (idx as u8).wrapping_mul(37).wrapping_add(11);
                let mut w = Writer::new();
                w.u64(idx * chunk_len as u64);
                w.u64(open_fd);
                w.u32(4096);
                w.u32(0);
                let (mid, body) = send_lisafs_sock(&mut client, MID_PREAD, w.as_slice());
                assert_eq!(mid, MID_PREAD);
                let mut c = Cursor::new(&body);
                let n = c.u64().unwrap() as usize;
                assert_eq!(n, 4096);
                assert!(c.take(n).unwrap().iter().all(|&b| b == expected));
            }

            drop(client);
            stop.store(true, Ordering::Release);
            srv.join().unwrap();
            gofer_vm.stop().unwrap();
        }

        // 2. Reopen read-only: verify grown size persisted, data integrity across unmount/reopen,
        //    and FIEMAP direct-read bypass hits.
        vm_cfg.read_only = true;
        {
            let gofer_vm = GoferVm::start_external(vm_sock, cell_id, &vm_cfg).unwrap();
            let boot2 = gofer_vm.boot_stats();
            eprintln!("gofer_vm E2E boot2: {boot2:?}");

            let backend = gofer_vm.rpc_backend();
            let backend_stats = Arc::clone(&backend);
            let sock_path = dir.path().join("gofer-ro.sock");
            let listener = UnixListener::bind(&sock_path).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_s = Arc::clone(&stop);
            let srv = std::thread::spawn(move || {
                serve_unix_listener(OwnedFd::from(listener), backend, stop_s).unwrap();
            });

            let mut client = UnixStream::connect(&sock_path).unwrap();
            let (mid, body) = send_lisafs_sock(&mut client, MID_MOUNT, &[]);
            assert_eq!(mid, MID_MOUNT);
            let root_fd = MountResp::decode(&mut Cursor::new(&body)).unwrap().root.control_fd;

            let mut w = Writer::new();
            w.u64(root_fd);
            let (mid, body) = send_lisafs_sock(&mut client, MID_FSTAT_FS, w.as_slice());
            assert_eq!(mid, MID_FSTAT_FS);
            let stfs = StatFs::decode(&mut Cursor::new(&body)).unwrap();
            assert!(stfs.blocks.saturating_mul(stfs.block_size as u64) >= 560 * 1024 * 1024);

            let mut w = Writer::new();
            w.u64(root_fd);
            w.string_array(&[b"big.bin"]).unwrap();
            let (mid, body) = send_lisafs_sock(&mut client, MID_WALK, w.as_slice());
            assert_eq!(mid, MID_WALK);
            let mut c = Cursor::new(&body);
            assert_eq!(c.u8().unwrap(), WALK_SUCCESS);
            assert_eq!(c.u16().unwrap(), 1);
            let inode = Inode::decode(&mut c).unwrap();

            let mut w = Writer::new();
            w.u64(inode.control_fd);
            w.u32(libc::O_RDONLY as u32);
            w.u32(0);
            let (mid, body) = send_lisafs_sock(&mut client, MID_OPEN_AT, w.as_slice());
            assert_eq!(mid, MID_OPEN_AT);
            let open_fd = Cursor::new(&body).u64().unwrap();

            for idx in [0u64, 15, (payload_mib * 1024 * 1024 / chunk_len - 1) as u64] {
                let expected = (idx as u8).wrapping_mul(37).wrapping_add(11);
                let mut w = Writer::new();
                w.u64(idx * chunk_len as u64);
                w.u64(open_fd);
                w.u32(4096);
                w.u32(0);
                let (mid, body) = send_lisafs_sock(&mut client, MID_PREAD, w.as_slice());
                assert_eq!(mid, MID_PREAD);
                let mut c = Cursor::new(&body);
                let n = c.u64().unwrap() as usize;
                assert_eq!(n, 4096);
                assert!(c.take(n).unwrap().iter().all(|&b| b == expected));
            }

            drop(client);
            stop.store(true, Ordering::Release);
            srv.join().unwrap();
            let stats = backend_stats.last_fiemap_stats().expect("fiemap bypass enabled");
            assert!(
                stats.pread_bypass_hits >= 1,
                "expected host FIEMAP direct-read bypass hit, got {stats:?}"
            );
            gofer_vm.stop().unwrap();
        }
    }

    /// A `cladefs-gofer` process this test started, its standard error kept; killed and reaped if
    /// the test ends before it exits.
    struct GoferProcess {
        child: std::process::Child,
        stderr: Arc<Mutex<String>>,
        reader: Option<std::thread::JoinHandle<()>>,
    }

    impl GoferProcess {
        /// Starts `gofer` with `args` as a sandbox's launcher would: handing it `io` (`--io-fd`),
        /// leaking it `stray` beside (open across `exec`, as a careless launcher leaves one), a
        /// credential in its environment, and strict (`CLADEFS_CONFINE_STRICT`), so that a call
        /// its allowlist misses kills it.
        fn start(
            gofer: &std::path::Path,
            args: &[String],
            io: Option<&OwnedFd>,
            stray: &OwnedFd,
        ) -> Self {
            use std::os::fd::{AsRawFd as _, FromRawFd as _};
            // Copies that stay open across `exec` (`dup` leaves `FD_CLOEXEC` off), closed here
            // once the child has them. This test binary's e2e tests run one at a time, so no
            // other test's child takes them too.
            // SAFETY: `dup` of an open descriptor; the copy is this test's.
            let leak = |fd: &OwnedFd| unsafe { OwnedFd::from_raw_fd(libc::dup(fd.as_raw_fd())) };
            let io = io.map(leak);
            let stray = leak(stray);
            let mut command = Command::new(gofer);
            command.args(args);
            if let Some(io) = &io {
                command.args(["--io-fd".to_owned(), io.as_raw_fd().to_string()]);
            }
            let mut child = command
                .env(confine::STRICT_ENV, "1")
                .env(GOFER_TEST_SECRET.0, GOFER_TEST_SECRET.1)
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            drop((io, stray));
            let stderr = Arc::new(Mutex::new(String::new()));
            let (pipe, sink) = (child.stderr.take().unwrap(), Arc::clone(&stderr));
            let reader = std::thread::spawn(move || {
                use std::io::BufRead as _;
                for line in std::io::BufReader::new(pipe).lines().map_while(Result::ok) {
                    eprintln!("[gofer] {line}");
                    let mut kept = sink.lock().unwrap();
                    kept.push_str(&line);
                    kept.push('\n');
                }
            });
            Self { child, stderr, reader: Some(reader) }
        }

        fn pid(&self) -> libc::pid_t {
            self.child.id() as libc::pid_t
        }

        fn stderr(&self) -> String {
            self.stderr.lock().unwrap().clone()
        }

        /// Its exit, waited for up to a minute, and everything it wrote.
        fn wait(mut self) -> (std::process::ExitStatus, String) {
            let deadline = Instant::now() + Duration::from_secs(60);
            let status = loop {
                if let Some(status) = self.child.try_wait().unwrap() {
                    break status;
                }
                assert!(Instant::now() < deadline, "the gofer did not exit: {}", self.stderr());
                std::thread::sleep(Duration::from_millis(50));
            };
            self.reader.take().unwrap().join().unwrap();
            (status, self.stderr())
        }

        /// Asserts it runs confined: its seccomp filter on, no new privileges, no descriptor of
        /// `stray`'s path open, and its helper given none of its environment's credential.
        fn assert_confined(&self, stray: &std::path::Path) {
            let status = std::fs::read_to_string(format!("/proc/{}/status", self.pid())).unwrap();
            let field = |name: &str| {
                status.lines().find_map(|l| l.strip_prefix(name)).map(str::trim).unwrap_or("")
            };
            assert_eq!(field("Seccomp:"), "2", "{status}");
            assert_eq!(field("NoNewPrivs:"), "1", "{status}");
            for entry in std::fs::read_dir(format!("/proc/{}/fd", self.pid())).unwrap() {
                let target = std::fs::read_link(entry.unwrap().path()).unwrap_or_default();
                assert_ne!(target, stray, "the gofer kept a descriptor its launcher leaked");
            }
            // Its children: the processes whose parent (`/proc/N/stat`'s fourth field, after the
            // command's parenthesized name) it is. A process gone meanwhile is skipped.
            let helpers: Vec<libc::pid_t> = std::fs::read_dir("/proc")
                .unwrap()
                .filter_map(|e| e.unwrap().file_name().to_str()?.parse::<libc::pid_t>().ok())
                .filter(|pid| {
                    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                        stat.rsplit_once(") ")
                            .and_then(|(_, rest)| rest.split_whitespace().nth(1))
                            .is_some_and(|ppid| ppid == self.pid().to_string())
                    })
                })
                .collect();
            assert_eq!(helpers.len(), 1, "the gofer's children: {helpers:?}");
            let environ = std::fs::read(format!("/proc/{}/environ", helpers[0])).unwrap();
            let secret = GOFER_TEST_SECRET.1.as_bytes();
            assert!(!environ.windows(secret.len()).any(|w| w == secret), "the helper's env");
        }
    }

    impl Drop for GoferProcess {
        fn drop(&mut self) {
            // Killing and reaping a process this test started, which may have exited already.
            let _ = self.child.kill();
            // As above.
            let _ = self.child.wait();
        }
    }

    /// A credential in the launcher's environment, as a host's daemon holds its bucket's.
    const GOFER_TEST_SECRET: (&str, &str) = ("AWS_SECRET_ACCESS_KEY", "GOFER_SENTINEL_17799");

    /// The body of a reply that is `want`, failing with the errno of one that is an error.
    fn expect(reply: (Mid, Vec<u8>), want: Mid) -> Vec<u8> {
        let (mid, body) = reply;
        if mid == MID_ERROR {
            let errno = ErrorResp::decode(&mut Cursor::new(&body)).map(|e| e.errno);
            panic!("wanted reply {want}, got an error: errno {errno:?}");
        }
        assert_eq!(mid, want);
        body
    }

    /// Creates `name` under `dir_fd`, writes `data` to it in 256 KiB writes, `fsync`s it, and
    /// reads it back (over the FIEMAP bypass once synced).
    fn write_and_check(sock: &mut UnixStream, dir_fd: u64, name: &[u8], data: &[u8]) {
        let mut w = Writer::new();
        CreateCommon { dir_fd, uid: NO_UID, gid: NO_GID, mode: 0o644 }.encode(&mut w);
        w.u32(libc::O_RDWR as u32);
        w.sized_bytes(name).unwrap();
        let body =
            expect(send_lisafs_sock(sock, MID_OPEN_CREATE_AT, w.as_slice()), MID_OPEN_CREATE_AT);
        let mut c = Cursor::new(&body);
        let _inode = Inode::decode(&mut c).unwrap();
        let open_fd = c.u64().unwrap();
        for (i, chunk) in data.chunks(256 * 1024).enumerate() {
            let mut w = Writer::with_capacity(20 + chunk.len());
            w.u64((i * 256 * 1024) as u64);
            w.u64(open_fd);
            w.u32(chunk.len() as u32);
            w.bytes(chunk);
            expect(send_lisafs_sock(sock, MID_PWRITE, w.as_slice()), MID_PWRITE);
        }
        let mut w = Writer::new();
        w.fd_array(&[open_fd]).unwrap();
        expect(send_lisafs_sock(sock, MID_FSYNC, w.as_slice()), MID_FSYNC);
        assert_eq!(read_file(sock, open_fd, data.len()), data);
    }

    /// Reads `len` bytes of the open file `open_fd` from its start, 64 KiB at a time.
    fn read_file(sock: &mut UnixStream, open_fd: u64, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let want = (len - out.len()).min(64 * 1024);
            let mut w = Writer::new();
            w.u64(out.len() as u64);
            w.u64(open_fd);
            w.u32(want as u32);
            w.u32(0);
            let body = expect(send_lisafs_sock(sock, MID_PREAD, w.as_slice()), MID_PREAD);
            let mut c = Cursor::new(&body);
            let n = c.u64().unwrap() as usize;
            assert!(n > 0, "short read at {}", out.len());
            out.extend_from_slice(c.take(n).unwrap());
        }
        out
    }

    /// Walks to `name` under `dir_fd`, opens it read-only and reads `len` bytes of it.
    fn read_named(sock: &mut UnixStream, dir_fd: u64, name: &[u8], len: usize) -> Vec<u8> {
        let mut w = Writer::new();
        w.u64(dir_fd);
        w.string_array(&[name]).unwrap();
        let body = expect(send_lisafs_sock(sock, MID_WALK, w.as_slice()), MID_WALK);
        let mut c = Cursor::new(&body);
        assert_eq!(c.u8().unwrap(), WALK_SUCCESS);
        assert_eq!(c.u16().unwrap(), 1);
        let inode = Inode::decode(&mut c).unwrap();
        let mut w = Writer::new();
        w.u64(inode.control_fd);
        w.u32(libc::O_RDONLY as u32);
        w.u32(0);
        let body = expect(send_lisafs_sock(sock, MID_OPEN_AT, w.as_slice()), MID_OPEN_AT);
        read_file(sock, Cursor::new(&body).u64().unwrap(), len)
    }

    fn mount(sock: &mut UnixStream) -> u64 {
        let body = expect(send_lisafs_sock(sock, MID_MOUNT, &[]), MID_MOUNT);
        MountResp::decode(&mut Cursor::new(&body)).unwrap().root.control_fd
    }

    /// Board 17799: the shipped `cladefs-gofer` runs confined (seccomp on every thread, no new
    /// privileges, what its launcher leaked closed, its helper given no credential) and does its
    /// work under the filter, strict, so that a call its allowlist misses fails this test: LISAFS
    /// writes, `fsync`s and reads (the FIEMAP bypass among them), a message it does not know, and
    /// both ways it stops, each committing what it wrote: its client's end closing (`--io-fd`),
    /// and `SIGTERM` (`--listen`, `accept` on its listener alone).
    #[test]
    fn gofer_vm_binary_runs_confined_and_commits_on_shutdown_e2e() {
        let Some([kernel, gofer, mke2fs]) = e2e_artifacts([
            ("cladefs-unkernel-dax", resolve_unkernel_artifacts()),
            ("CLADEFS_GOFER_BIN", std::env::var_os("CLADEFS_GOFER_BIN").map(PathBuf::from)),
            ("mke2fs", e2fs_tool("mke2fs")),
        ]) else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let size: u64 = 320 * 1024 * 1024;
        let vm_sock = crate::test_vm_socket();
        let cell = make_ext4_cell(vm_sock, &mke2fs, size, size);
        let path = |p: &std::path::Path| p.to_str().unwrap().to_owned();
        let base = vec![
            "--vm-socket".to_owned(),
            path(vm_sock),
            "--cell".to_owned(),
            cell.to_string(),
            "--kernel".to_owned(),
            path(&kernel),
        ];
        let stray_path = dir.path().join("leaked-by-the-launcher");
        let stray = OwnedFd::from(std::fs::File::create(&stray_path).unwrap());
        let first: Vec<u8> = (0..1024 * 1024u32).map(|i| (i % 251) as u8).collect();
        let second: Vec<u8> = (0..512 * 1024u32).map(|i| (i % 241) as u8 ^ 0x5a).collect();

        // 1. `--io-fd`: writes, then its client's end closes, and it stops on its own.
        {
            let (mut client, served) = UnixStream::pair().unwrap();
            let served = OwnedFd::from(served);
            let gofer_proc = GoferProcess::start(&gofer, &base, Some(&served), &stray);
            drop(served);
            let root = mount(&mut client);
            gofer_proc.assert_confined(&stray_path);
            write_and_check(&mut client, root, b"first.bin", &first);
            // A message it does not know is refused, and it serves on.
            let (mid, _) = send_lisafs_sock(&mut client, 0x7fff, &[]);
            assert_eq!(mid, MID_ERROR);
            assert_eq!(read_named(&mut client, root, b"first.bin", first.len()), first);
            drop(client);
            let (status, stderr) = gofer_proc.wait();
            assert!(status.success(), "{status}: {stderr}");
            assert!(!stderr.contains(confine::REFUSAL_MARKER), "{stderr}");
        }

        // 2. `--listen`: reads what the first committed, writes, then stops on `SIGTERM`.
        {
            let sock_path = dir.path().join("gofer.sock");
            let mut args = base.clone();
            args.extend(["--listen".to_owned(), path(&sock_path)]);
            let gofer_proc = GoferProcess::start(&gofer, &args, None, &stray);
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut client = loop {
                match UnixStream::connect(&sock_path) {
                    Ok(client) => break client,
                    Err(err) => {
                        assert!(Instant::now() < deadline, "{err}: {}", gofer_proc.stderr());
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            };
            let root = mount(&mut client);
            gofer_proc.assert_confined(&stray_path);
            assert_eq!(read_named(&mut client, root, b"first.bin", first.len()), first);
            write_and_check(&mut client, root, b"second.bin", &second);
            // SAFETY: Signals the gofer this test started, which has not been reaped.
            assert_eq!(unsafe { libc::kill(gofer_proc.pid(), libc::SIGTERM) }, 0);
            let (status, stderr) = gofer_proc.wait();
            assert!(status.success(), "{status}: {stderr}");
            assert!(!stderr.contains(confine::REFUSAL_MARKER), "{stderr}");
        }

        // 3. In this process, unconfined: both files were committed.
        let mut vm_cfg = GoferVmConfig::new(kernel);
        vm_cfg.read_only = true;
        let gofer_vm = GoferVm::start_external(vm_sock, cell, &vm_cfg).unwrap();
        let backend = gofer_vm.rpc_backend();
        let sock_path = dir.path().join("check.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_s = Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            serve_unix_listener(OwnedFd::from(listener), backend, stop_s).unwrap();
        });
        let mut client = UnixStream::connect(&sock_path).unwrap();
        let root = mount(&mut client);
        assert_eq!(read_named(&mut client, root, b"first.bin", first.len()), first);
        assert_eq!(read_named(&mut client, root, b"second.bin", second.len()), second);
        drop(client);
        stop.store(true, Ordering::Release);
        srv.join().unwrap();
        gofer_vm.stop().unwrap();
    }

    /// End-to-end verification of board 17016: `cladefs-gofer` boots `unkernel`, grows its ext4,
    /// and serves reads/writes/fsyncs on a cell larger than the old 12 GiB DAX / 16 GiB Wasm64
    /// ceiling (24 GiB cell -> 28 GiB linear memory = 458,752 Wasm pages > old 262,144 limit)
    /// while staying within the default 256 MiB guest RAM cap.
    #[test]
    fn gofer_vm_large_cell_gt_16gib_e2e() {
        let Some([kernel, mke2fs]) = e2e_artifacts([
            ("cladefs-unkernel-dax", resolve_unkernel_artifacts()),
            ("mke2fs", e2fs_tool("mke2fs")),
        ]) else {
            return;
        };

        let dir = tempfile::tempdir().unwrap();
        let initial_size: u64 = 320 * 1024 * 1024;
        // 24 GiB cell -> 28 GiB total linear memory (458,752 Wasm pages > old 16 GiB / 262,144
        // page ceiling, and 192 SPARSEMEM sections = 384 MiB of struct pages > 256 MiB guest RAM
        // if kwdax eagerly memremapped bio-only accesses).
        let grown_size: u64 = 24 * 1024 * 1024 * 1024;
        let vm_sock = crate::test_vm_socket();
        let cell_id = make_ext4_cell(vm_sock, &mke2fs, initial_size, grown_size);

        let mut vm_cfg = GoferVmConfig::new(kernel);
        vm_cfg.memory_mib = 256;
        vm_cfg.dax_private_mib = 32;

        let gofer_vm = GoferVm::start_external(vm_sock, cell_id, &vm_cfg).unwrap();
        let backend = gofer_vm.rpc_backend();
        let sock_path = dir.path().join("gofer-24g.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_s = Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            serve_unix_listener(OwnedFd::from(listener), backend, stop_s).unwrap();
        });

        let mut client = UnixStream::connect(&sock_path).unwrap();
        let (mid, body) = send_lisafs_sock(&mut client, MID_MOUNT, &[]);
        assert_eq!(mid, MID_MOUNT);
        let root_fd = MountResp::decode(&mut Cursor::new(&body)).unwrap().root.control_fd;

        let mut w = Writer::new();
        w.u64(root_fd);
        let (mid, body) = send_lisafs_sock(&mut client, MID_FSTAT_FS, w.as_slice());
        assert_eq!(mid, MID_FSTAT_FS);
        let stfs = StatFs::decode(&mut Cursor::new(&body)).unwrap();
        let fs_bytes = stfs.blocks.saturating_mul(stfs.block_size as u64);
        eprintln!(
            "gofer_vm 24 GiB E2E statfs after grow: blocks={} bsize={} total={} GiB",
            stfs.blocks,
            stfs.block_size,
            fs_bytes / (1024 * 1024 * 1024)
        );
        assert!(
            fs_bytes >= 23 * 1024 * 1024 * 1024,
            "expected ext4 to grow to ~23.6 GiB, got {} MiB",
            fs_bytes / (1024 * 1024)
        );

        // Create, write, fsync, and read back a file on the 24 GiB filesystem.
        let mut w = Writer::new();
        CreateCommon { dir_fd: root_fd, uid: NO_UID, gid: NO_GID, mode: 0o644 }.encode(&mut w);
        w.u32(libc::O_RDWR as u32);
        w.sized_bytes(b"large-cell.txt").unwrap();
        let (mid, body) = send_lisafs_sock(&mut client, MID_OPEN_CREATE_AT, w.as_slice());
        assert_eq!(mid, MID_OPEN_CREATE_AT);
        let mut c = Cursor::new(&body);
        let _inode = Inode::decode(&mut c).unwrap();
        let open_fd = c.u64().unwrap();

        let payload = b"board-17016-gt-16gib-cell-ok";
        let mut w = Writer::with_capacity(20 + payload.len());
        w.u64(0);
        w.u64(open_fd);
        w.u32(payload.len() as u32);
        w.bytes(payload);
        let (mid, _) = send_lisafs_sock(&mut client, MID_PWRITE, w.as_slice());
        assert_eq!(mid, MID_PWRITE);

        let mut w = Writer::new();
        w.fd_array(&[open_fd]).unwrap();
        let (mid, _) = send_lisafs_sock(&mut client, MID_FSYNC, w.as_slice());
        assert_eq!(mid, MID_FSYNC);

        let mut w = Writer::new();
        w.u64(0);
        w.u64(open_fd);
        w.u32(payload.len() as u32);
        w.u32(0);
        let (mid, body) = send_lisafs_sock(&mut client, MID_PREAD, w.as_slice());
        assert_eq!(mid, MID_PREAD);
        let mut c = Cursor::new(&body);
        let n = c.u64().unwrap() as usize;
        assert_eq!(c.take(n).unwrap(), payload);

        drop(client);
        stop.store(true, Ordering::Release);
        srv.join().unwrap();
        gofer_vm.stop().unwrap();
    }

    /// ext4 zeroes the inode tables of the block groups a growth adds, 2 MiB for each 128 MiB.
    /// None of those zeros becomes the cell's data.
    #[test]
    fn gofer_vm_growth_stores_no_inode_tables_e2e() {
        let Some([kernel, mke2fs]) = e2e_artifacts([
            ("cladefs-unkernel-dax", resolve_unkernel_artifacts()),
            ("mke2fs", e2fs_tool("mke2fs")),
        ]) else {
            return;
        };
        const ADDED_GROUPS: u64 = 28;
        const GROUP: u64 = 128 << 20;
        const INODE_TABLE: u64 = 2 << 20;

        let vm_sock = crate::test_vm_socket();
        let initial_size = 4 * GROUP;
        let grown_size = initial_size + ADDED_GROUPS * GROUP;
        let cell_id = make_ext4_cell(vm_sock, &mke2fs, initial_size, grown_size);
        let mut vm_cfg = GoferVmConfig::new(kernel);
        vm_cfg.ready_timeout = Some(Duration::from_secs(150));
        vm_cfg.init_extra_args = vec!["--selftest inode-tables".to_owned()];

        let gofer_vm = GoferVm::start_external(vm_sock, cell_id, &vm_cfg).unwrap();
        let stats = gofer_vm.dax_stats().expect("ExternalDaxDisk stats available");
        let stored = (stats.private_pages + stats.reclaimed_pages) * stats.host_page_size;
        eprintln!("gofer_vm growth E2E: {stored} bytes stored, {stats:?}");
        // What a growth does write: the groups' descriptors, bitmaps and the journal.
        assert!(
            stored < ADDED_GROUPS * INODE_TABLE / 4,
            "a growth by {ADDED_GROUPS} block groups stored {stored} bytes: {stats:?}"
        );
        gofer_vm.stop().unwrap();
    }

    fn lisafs_pread_page(client: &mut UnixStream, fd: u64, offset: u64) -> Vec<u8> {
        let mut w = Writer::new();
        w.u64(offset);
        w.u64(fd);
        w.u32(4096);
        w.u32(0);
        let (mid, body) = send_lisafs_sock(client, MID_PREAD, w.as_slice());
        assert_eq!(mid, MID_PREAD);
        let mut c = Cursor::new(&body);
        let n = c.u64().unwrap() as usize;
        assert_eq!(n, 4096);
        c.take(n).unwrap().to_vec()
    }

    fn lisafs_pwrite_page(client: &mut UnixStream, fd: u64, offset: u64, fill: u8) {
        let data = vec![fill; 4096];
        let mut w = Writer::with_capacity(20 + 4096);
        w.u64(offset);
        w.u64(fd);
        w.u32(4096);
        w.bytes(&data);
        let (mid, body) = send_lisafs_sock(client, MID_PWRITE, w.as_slice());
        assert_eq!(mid, MID_PWRITE);
        assert_eq!(Cursor::new(&body).u64().unwrap(), 4096);
    }

    fn lisafs_walk_path_open(
        client: &mut UnixStream,
        root_fd: u64,
        rel_path: &str,
        flags: u32,
    ) -> (Vec<u64>, u64) {
        let components: Vec<&[u8]> =
            rel_path.split('/').filter(|s| !s.is_empty()).map(str::as_bytes).collect();
        assert!(!components.is_empty(), "empty rel_path");
        let mut w = Writer::new();
        w.u64(root_fd);
        w.string_array(&components).unwrap();
        let (mid, body) = send_lisafs_sock(client, MID_WALK, w.as_slice());
        assert_eq!(mid, MID_WALK, "MID_WALK failed for {rel_path}");
        let mut c = Cursor::new(&body);
        assert_eq!(c.u8().unwrap(), WALK_SUCCESS, "walk {rel_path}");
        let count = c.u16().unwrap() as usize;
        assert_eq!(count, components.len(), "walk count for {rel_path}");
        let mut ctrl_fds = Vec::with_capacity(count);
        for _ in 0..count {
            let inode = Inode::decode(&mut c).unwrap();
            ctrl_fds.push(inode.control_fd);
        }
        let target_ctrl = *ctrl_fds.last().unwrap();

        let mut w = Writer::new();
        w.u64(target_ctrl);
        w.u32(flags);
        w.u32(0);
        let (mid, body) = send_lisafs_sock(client, MID_OPEN_AT, w.as_slice());
        assert_eq!(mid, MID_OPEN_AT, "MID_OPEN_AT failed for {rel_path}");
        let open_fd = Cursor::new(&body).u64().unwrap();
        (ctrl_fds, open_fd)
    }

    fn lisafs_close_fds(client: &mut UnixStream, fds: &[u64]) {
        if fds.is_empty() {
            return;
        }
        let mut w = Writer::new();
        w.fd_array(fds).unwrap();
        let (mid, _) = send_lisafs_sock(client, MID_CLOSE, w.as_slice());
        assert_eq!(mid, MID_CLOSE);
    }

    fn lisafs_read_all(client: &mut UnixStream, fd: u64, expected_len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(expected_len);
        let chunk = 256 * 1024usize;
        let mut off = 0usize;
        while off < expected_len {
            let want = (expected_len - off).min(chunk);
            let mut w = Writer::new();
            w.u64(off as u64);
            w.u64(fd);
            w.u32(want as u32);
            w.u32(0);
            let (mid, body) = send_lisafs_sock(client, MID_PREAD, w.as_slice());
            assert_eq!(mid, MID_PREAD);
            let mut c = Cursor::new(&body);
            let n = c.u64().unwrap() as usize;
            assert!(n > 0, "unexpected EOF reading at offset {off} of {expected_len}");
            out.extend_from_slice(c.take(n).unwrap());
            off += n;
        }
        // Confirm EOF immediately after expected_len.
        let mut w = Writer::new();
        w.u64(expected_len as u64);
        w.u64(fd);
        w.u32(4096);
        w.u32(0);
        let (mid, body) = send_lisafs_sock(client, MID_PREAD, w.as_slice());
        assert_eq!(mid, MID_PREAD);
        let n = Cursor::new(&body).u64().unwrap();
        assert_eq!(n, 0, "file longer than expected {expected_len} bytes (extra read {n})");
        out
    }

    fn dump_cell_to_sparse_file(
        vm_sock: &std::path::Path,
        cell_id: CellId,
        disk_size: u64,
        out_path: &std::path::Path,
    ) {
        use std::os::unix::fs::FileExt as _;

        let conn = DaemonConnection::connect(vm_sock).unwrap();
        let client = Arc::new(conn.open_cell(cell_id).unwrap());
        let dev = DaemonDevice::new(Arc::clone(&client)).unwrap();
        let blocks = BlockDevice::open(
            DeviceHolder::new(dev),
            block_device::Options { max_extent_blocks: 512 },
        )
        .unwrap();
        let out = std::fs::File::create(out_path).unwrap();
        out.set_len(disk_size).unwrap();
        let mut buf = vec![0u8; 1024 * 1024];
        let mut off = 0u64;
        while off < disk_size {
            let take = ((disk_size - off) as usize).min(buf.len());
            blocks.read(off, &mut buf[..take]).unwrap();
            if buf[..take].iter().any(|&b| b != 0) {
                out.write_all_at(&buf[..take], off).unwrap();
            }
            off += take as u64;
        }
        out.sync_all().unwrap();
        blocks.close().unwrap();
    }

    /// Every way a file's bytes change, on the ext4 of a real cell inside `unkernel`
    /// (`cladefs-unkernel-dax`, over a real `cladefsd` VM socket), read back over the gofer:
    ///
    /// 1. A cell's 512 MiB ext4 grows to 768 MiB, on a boot that keeps few private DAX pages.
    /// 2. The guest runs `cladefs_lisafs_guest::file_stress` on it, `dax=always`: writes and
    ///    mappings' stores at every edge, into holes and unwritten extents, `copy_file_range`,
    ///    `fallocate`'s modes and `ftruncate`, threads that read and write the same files, and
    ///    random operations on a few files against a model (`CLADEFS_STRESS_SEED` and
    ///    `CLADEFS_STRESS_OPS`).
    /// 3. Private pages were reclaimed; every file reads over LISAFS as its model says, by the
    ///    host's own reads of the DAX window; and writes over LISAFS, in place, into a hole and
    ///    past the end, keep or drop the extents the gofer cached.
    /// 4. A second boot runs a new round of the model and `fsync`s it, and the helper is killed.
    ///    A third replays the journal and verifies every byte. A fourth, read-only, verifies those
    ///    and the files LISAFS wrote to. `e2fsck -fn` then finds nothing wrong with the cell.
    #[test]
    fn gofer_vm_file_stress_e2e() {
        use cladefs_lisafs_guest::file_stress::{StressConfig, expected_full_suite_files};

        let Some([kernel, mke2fs, e2fsck]) = e2e_artifacts([
            ("cladefs-unkernel-dax", resolve_unkernel_artifacts()),
            ("mke2fs", e2fs_tool("mke2fs")),
            ("e2fsck", e2fs_tool("e2fsck")),
        ]) else {
            return;
        };

        let seed: u64 = std::env::var("CLADEFS_STRESS_SEED")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.strip_prefix("0x")
                    .map(|hex| u64::from_str_radix(hex, 16))
                    .unwrap_or_else(|| s.parse::<u64>())
                    .expect("invalid CLADEFS_STRESS_SEED")
            })
            .unwrap_or(0x6669_6c65_7374_7201);
        let ops: usize = std::env::var("CLADEFS_STRESS_OPS")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| s.parse::<usize>().expect("invalid CLADEFS_STRESS_OPS"))
            .unwrap_or(80);
        let crash_seed = seed.wrapping_add(0x101);
        let crash_ops = (ops / 2).max(32);

        let dir = tempfile::tempdir().unwrap();
        let initial_size: u64 = 512 * 1024 * 1024;
        let grown_size: u64 = 768 * 1024 * 1024;
        let vm_sock = crate::test_vm_socket();
        let cell_id = make_ext4_cell(vm_sock, &mke2fs, initial_size, grown_size);

        let stress_cfg = StressConfig::unkernel(seed, ops);
        let mut expected = expected_full_suite_files(&stress_cfg, &[(seed, ops)]);

        // Boot 1: the whole stress inside unkernel on 4 CPUs under tight private-DAX reclaim (8
        // MiB), then every file, and live writes, over LISAFS and the host's reads.
        {
            let mut vm_cfg = GoferVmConfig::new(kernel.clone());
            vm_cfg.cpus = 4;
            vm_cfg.memory_mib = 384;
            vm_cfg.dax_private_mib = 8;
            vm_cfg.ready_timeout = Some(Duration::from_secs(300));
            vm_cfg.init_extra_args = vec![format!("--selftest run:stress:{seed:#x}:{ops}")];

            let gofer_vm = GoferVm::start_external(vm_sock, cell_id, &vm_cfg).unwrap();
            let dax_stats_boot = gofer_vm.dax_stats().expect("ExternalDaxDisk stats available");
            eprintln!("gofer_vm_file_stress_e2e boot1 post-selftest dax_stats={dax_stats_boot:?}");

            let backend = gofer_vm.rpc_backend();
            let backend_stats = Arc::clone(&backend);
            let sock_path = dir.path().join("file-stress-1.sock");
            let listener = UnixListener::bind(&sock_path).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_s = Arc::clone(&stop);
            let srv = std::thread::spawn(move || {
                serve_unix_listener(OwnedFd::from(listener), backend, stop_s).unwrap();
            });

            let mut client = UnixStream::connect(&sock_path).unwrap();
            let (mid, body) = send_lisafs_sock(&mut client, MID_MOUNT, &[]);
            assert_eq!(mid, MID_MOUNT);
            let root_fd = MountResp::decode(&mut Cursor::new(&body)).unwrap().root.control_fd;

            // Every file, by LISAFS and the host's own reads.
            for (rel, want) in &expected {
                let full_rel = format!("stress/{rel}");
                let (mut fds, open_fd) =
                    lisafs_walk_path_open(&mut client, root_fd, &full_rel, libc::O_RDONLY as u32);
                let got = lisafs_read_all(&mut client, open_fd, want.len());
                assert_eq!(got.len(), want.len(), "LISAFS length mismatch for {full_rel}");
                if got != *want {
                    let first = got.iter().zip(want.iter()).position(|(a, b)| a != b).unwrap_or(0);
                    panic!(
                        "LISAFS data mismatch for {full_rel} at offset {first:#x}: \
                         got={:#04x} want={:#04x}",
                        got[first], want[first]
                    );
                }
                fds.push(open_fd);
                lisafs_close_fds(&mut client, &fds);
            }

            // Writes over LISAFS: in place, which leaves the extents the gofer cached as they are,
            // into a hole, and past the end, which don't.
            const PAGE: usize = 4096;
            let writes = [
                ("directed/edges_mmap.bin", 128 * 1024usize, 0xC3u8),
                ("directed/hole_pwrite.bin", 128 * 1024, 0x5D),
                ("directed/trunc.bin", 512 * 1024, 0x7E),
            ];
            let mut written = Vec::new();
            for (rel, off, fill) in writes {
                let (fds, fd) = lisafs_walk_path_open(
                    &mut client,
                    root_fd,
                    &format!("stress/{rel}"),
                    libc::O_RDWR as u32,
                );
                // Caches its extents.
                let _ = lisafs_pread_page(&mut client, fd, 0);
                lisafs_pwrite_page(&mut client, fd, off as u64, fill);
                let want = expected.get_mut(rel).unwrap();
                want.resize(want.len().max(off + PAGE), 0);
                want[off..off + PAGE].fill(fill);
                let first = off - PAGE;
                for at in [first, off] {
                    assert_eq!(
                        lisafs_pread_page(&mut client, fd, at as u64),
                        want[at..at + PAGE],
                        "{rel} at {at:#x} after a write at {off:#x}"
                    );
                }
                written.push((fds, fd));
            }

            let mut w = Writer::new();
            w.fd_array(&written.iter().map(|&(_, fd)| fd).collect::<Vec<_>>()).unwrap();
            let (mid, _) = send_lisafs_sock(&mut client, MID_FSYNC, w.as_slice());
            assert_eq!(mid, MID_FSYNC);

            // Reclaim runs between VM event-loop turns (off the `fsync` reply path), so by the
            // time these reads, writes and `MID_FSYNC` complete, `ExternalDaxDisk` must have
            // reclaimed private pages from the >20 MiB workload (> 8 MiB cap).
            let dax_stats = gofer_vm.dax_stats().expect("ExternalDaxDisk stats available");
            eprintln!("gofer_vm_file_stress_e2e boot1 post-lisafs dax_stats={dax_stats:?}");
            assert!(
                dax_stats.reclaimed_pages > 0,
                "expected private DAX reclaim during the stress (>8 MiB cap), got {dax_stats:?}"
            );

            for (mut fds, fd) in written {
                fds.push(fd);
                lisafs_close_fds(&mut client, &fds);
            }

            drop(client);
            stop.store(true, Ordering::Release);
            srv.join().unwrap();

            let stats = backend_stats.last_fiemap_stats().expect("fiemap bypass enabled");
            eprintln!("gofer_vm_file_stress_e2e boot1 fiemap_stats={stats:?}");
            assert!(stats.pread_bypass_hits >= 20, "expected host bypass hits, got {stats:?}");
            assert_eq!(
                (stats.pwrite_inplace_preserved, stats.pwrite_invalidations),
                (1, 2),
                "the write in place keeps the file's extents, the others drop them: {stats:?}"
            );
            gofer_vm.stop().unwrap();
        }

        // Boot 2: a new round of the model into `crash/`, `fsync`ed, then the helper killed
        // (`SIGKILL`) with the ext4 mounted.
        {
            let mut vm_cfg = GoferVmConfig::new(kernel.clone());
            vm_cfg.memory_mib = 384;
            vm_cfg.dax_private_mib = 16;
            vm_cfg.ready_timeout = Some(Duration::from_secs(300));
            vm_cfg.init_extra_args =
                vec![format!("--selftest model-run:crash:{crash_seed:#x}:{crash_ops}")];

            let gofer_vm = GoferVm::start_external(vm_sock, cell_id, &vm_cfg).unwrap();
            gofer_vm.kill_unclean().unwrap();
        }

        // Boot 3: RW journal-replay boot verifying every fsynced post-crash file in `crash/` via
        // both pread and MAP_SHARED inside unkernel, then cleanly unmounting.
        {
            let mut vm_cfg = GoferVmConfig::new(kernel.clone());
            vm_cfg.memory_mib = 384;
            vm_cfg.ready_timeout = Some(Duration::from_secs(300));
            vm_cfg.init_extra_args =
                vec![format!("--selftest model-verify:crash:{crash_seed:#x}:{crash_ops}")];

            let gofer_vm = GoferVm::start_external(vm_sock, cell_id, &vm_cfg).unwrap();
            gofer_vm.stop().unwrap();
        }

        // Boot 4: Cold read-only reopen verifying both `crash/` in-guest and Boot 1's mutated
        // `stress/` files through LISAFS + host FIEMAP bypass.
        {
            let mut vm_cfg = GoferVmConfig::new(kernel);
            vm_cfg.read_only = true;
            vm_cfg.memory_mib = 384;
            vm_cfg.ready_timeout = Some(Duration::from_secs(300));
            vm_cfg.init_extra_args =
                vec![format!("--selftest model-verify:crash:{crash_seed:#x}:{crash_ops}")];

            let gofer_vm = GoferVm::start_external(vm_sock, cell_id, &vm_cfg).unwrap();
            let backend = gofer_vm.rpc_backend();
            let backend_stats = Arc::clone(&backend);
            let sock_path = dir.path().join("file-stress-ro.sock");
            let listener = UnixListener::bind(&sock_path).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_s = Arc::clone(&stop);
            let srv = std::thread::spawn(move || {
                serve_unix_listener(OwnedFd::from(listener), backend, stop_s).unwrap();
            });

            let mut client = UnixStream::connect(&sock_path).unwrap();
            let (mid, body) = send_lisafs_sock(&mut client, MID_MOUNT, &[]);
            assert_eq!(mid, MID_MOUNT);
            let root_fd = MountResp::decode(&mut Cursor::new(&body)).unwrap().root.control_fd;

            for rel in [
                "directed/edges_pwrite.bin",
                "directed/edges_mmap.bin",
                "directed/unwritten_mmap.bin",
                "directed/hole_pwrite.bin",
                "directed/hole_mmap.bin",
                "directed/cfr_src.bin",
                "directed/cfr_aligned.bin",
                "directed/cfr_unaligned.bin",
                "directed/falloc.bin",
                "directed/trunc.bin",
                "directed/grow_inplace.bin",
                "directed/frag_b.bin",
                "model/file_00.bin",
                "model/file_01.bin",
            ] {
                let want = &expected[rel];
                let full_rel = format!("stress/{rel}");
                let (mut fds, open_fd) =
                    lisafs_walk_path_open(&mut client, root_fd, &full_rel, libc::O_RDONLY as u32);
                let got = lisafs_read_all(&mut client, open_fd, want.len());
                assert_eq!(got, *want, "cold RO reopen mismatch for {full_rel}");
                fds.push(open_fd);
                lisafs_close_fds(&mut client, &fds);
            }

            drop(client);
            stop.store(true, Ordering::Release);
            srv.join().unwrap();
            let stats = backend_stats.last_fiemap_stats().expect("fiemap bypass enabled");
            eprintln!("gofer_vm_file_stress_e2e boot4 ro fiemap_stats={stats:?}");
            assert!(stats.pread_bypass_hits >= 14, "expected RO host bypass hits, got {stats:?}");
            gofer_vm.stop().unwrap();
        }

        // The committed cell, as cladefsd gives it back.
        let verify_img = dir.path().join("file-stress-verify.ext4");
        dump_cell_to_sparse_file(vm_sock, cell_id, grown_size, &verify_img);
        let out = Command::new(e2fsck).arg("-fn").arg(&verify_img).output().unwrap();
        assert!(
            out.status.success(),
            "e2fsck -fn failed after the stress ({}):\nstdout={}\nstderr={}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }

    #[derive(Clone)]
    struct MockShmRegion {
        bytes: Arc<Mutex<Vec<u8>>>,
    }

    impl MockShmRegion {
        fn new(size: usize) -> Self {
            Self { bytes: Arc::new(Mutex::new(vec![0u8; size])) }
        }
    }

    impl ShmBacking for MockShmRegion {
        fn shm_read_slice(&self, _export_id: u32, offset: usize, dst: &mut [u8]) -> io::Result<()> {
            let mem = self.bytes.lock().unwrap();
            dst.copy_from_slice(&mem[offset..offset + dst.len()]);
            Ok(())
        }

        fn shm_write_slice(&self, _export_id: u32, offset: usize, src: &[u8]) -> io::Result<()> {
            let mut mem = self.bytes.lock().unwrap();
            mem[offset..offset + src.len()].copy_from_slice(src);
            Ok(())
        }
    }

    #[test]
    fn gofer_shm_pread_pwrite_roundtrip_bounds_and_quarantine() {
        let slot_size = 64 * 1024usize;
        let num_slots = 2u32;
        let region = MockShmRegion::new(slot_size * num_slots as usize);
        let pool = ShmSlotPool::new(region.clone(), 7, slot_size, num_slots).unwrap();

        // Backing simulated file for guest PWRITE_SHM / PREAD_SHM.
        let file_buf = Mutex::new(vec![0u8; 256 * 1024]);

        // 1. Sub-threshold transfer (< 32 KiB) returns None so inline path handles it.
        let mut small_w = Writer::with_capacity(64);
        small_w.u64(0);
        small_w.u64(1);
        small_w.u32(4096);
        small_w.bytes(&vec![0xAA; 4096]);
        assert!(try_pwrite_shm_with(&pool, small_w.as_slice(), |_, _| unreachable!()).is_none());

        // 2. Multi-slot PWrite (150 KiB across 3 x 64 KiB chunks) + PRead round-trip.
        let payload: Vec<u8> =
            (0..150 * 1024usize).map(|i| (i.wrapping_mul(37) & 0xFF) as u8).collect();
        let mut pw_req = Writer::with_capacity(20 + payload.len());
        pw_req.u64(1024);
        pw_req.u64(42);
        pw_req.u32(payload.len() as u32);
        pw_req.bytes(&payload);

        let mut pwrite_chunks = 0usize;
        let (mid, body) = try_pwrite_shm_with(&pool, pw_req.as_slice(), |m, req_bytes| {
            assert_eq!(m, MID_INTERNAL_PWRITE_SHM);
            let req = ShmIoReq::decode(&mut Cursor::new(req_bytes)).unwrap();
            assert_eq!(req.fd, 42);
            pwrite_chunks += 1;
            let slot_off = req.slot_idx as usize * slot_size;
            let mem = region.bytes.lock().unwrap();
            let mut file = file_buf.lock().unwrap();
            let off = req.offset as usize;
            let len = req.count as usize;
            file[off..off + len].copy_from_slice(&mem[slot_off..slot_off + len]);
            let mut w = Writer::with_capacity(8);
            w.u64(u64::from(req.count));
            Ok((MID_INTERNAL_PWRITE_SHM, w.into_vec()))
        })
        .unwrap()
        .unwrap();
        assert_eq!(mid, MID_PWRITE);
        assert_eq!(pwrite_chunks, 3);
        assert_eq!(Cursor::new(&body).u64().unwrap(), payload.len() as u64);
        assert_eq!(pool.live_slots(), 2);

        // Multi-slot PRead + EOF truncation (request 200 KiB from 1024 when file has 256 KiB;
        // return short read at 150 KiB).
        let mut pr_req = Writer::with_capacity(24);
        pr_req.u64(1024);
        pr_req.u64(42);
        pr_req.u32(200 * 1024);
        pr_req.u32(0);
        let eof_limit = 1024 + payload.len();
        let (mid, body) =
            try_pread_shm_with(&pool, 512 * 1024, pr_req.as_slice(), |m, req_bytes| {
                assert_eq!(m, MID_INTERNAL_PREAD_SHM);
                let req = ShmIoReq::decode(&mut Cursor::new(req_bytes)).unwrap();
                let off = req.offset as usize;
                let avail = eof_limit.saturating_sub(off).min(req.count as usize);
                let slot_off = req.slot_idx as usize * slot_size;
                let file = file_buf.lock().unwrap();
                let mut mem = region.bytes.lock().unwrap();
                mem[slot_off..slot_off + avail].copy_from_slice(&file[off..off + avail]);
                let mut w = Writer::with_capacity(8);
                w.u64(avail as u64);
                Ok((MID_INTERNAL_PREAD_SHM, w.into_vec()))
            })
            .unwrap()
            .unwrap();
        assert_eq!(mid, MID_PREAD);
        let mut c = Cursor::new(&body);
        assert_eq!(c.u64().unwrap(), payload.len() as u64);
        assert_eq!(c.take(payload.len()).unwrap(), payload.as_slice());
        assert_eq!(pool.live_slots(), 2);

        // 3. Negotiated max_message_size enforcement: count exceeding negotiated limit (even though
        //    under MAX_ALLOWED_MESSAGE_SIZE) returns None so inline path enforces ENOBUFS.
        assert!(
            try_pread_shm_with(&pool, 128 * 1024, pr_req.as_slice(), |_, _| unreachable!())
                .is_none()
        );

        // 4. Hostile guest reply claiming got > chunk_len fails with EIO, while still releasing
        //    the slot (guest sent a complete reply frame).
        let err = try_pread_shm_with(&pool, 512 * 1024, pr_req.as_slice(), |_, _| {
            let mut w = Writer::with_capacity(8);
            w.u64((slot_size as u64) + 1);
            Ok((MID_INTERNAL_PREAD_SHM, w.into_vec()))
        })
        .unwrap()
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        assert_eq!(pool.live_slots(), 2);

        // 5. Protocol MID_ERROR reply propagates and returns the slot to the free list.
        let (mid, body) = try_pread_shm_with(&pool, 512 * 1024, pr_req.as_slice(), |_, _| {
            let mut w = Writer::with_capacity(4);
            ErrorResp { errno: libc::EBADF as u32 }.encode(&mut w);
            Ok((MID_ERROR, w.into_vec()))
        })
        .unwrap()
        .unwrap();
        assert_eq!(mid, MID_ERROR);
        assert_eq!(ErrorResp::decode(&mut Cursor::new(&body)).unwrap().errno, libc::EBADF as u32);
        assert_eq!(pool.live_slots(), 2);

        // 6. Transport I/O error mid-RPC quarantines the slot so a stale guest worker cannot race.
        let err = try_pread_shm_with(&pool, 512 * 1024, pr_req.as_slice(), |_, _| {
            Err(io::Error::new(io::ErrorKind::ConnectionReset, "generation superseded"))
        })
        .unwrap()
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
        assert_eq!(pool.live_slots(), 1, "transport error must quarantine in-flight slot");
    }
}
