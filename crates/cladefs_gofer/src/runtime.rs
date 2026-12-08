// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `unkernel` guest lifecycle for `cladefs-gofer` (board 16864): boots `UnkernelVm` over an
//! [`ExternalDaxDisk`] (connected to `cladefsd`'s tenant VM socket), mounts the XFS cell at
//! `/mnt/cell`, uploads and starts `cladefs-lisafsd --shared-session` over `AF_VSOCK`, and
//! provides a [`VsockRpcBackend`] for [`crate::transport`].

use crate::external_dax::ExternalDaxDisk;
use crate::transport::{RpcBackend, RpcChannel};
use anyhow::{Context, Result, bail, ensure};
use cladefs_core::CellId;
use cladefs_lisafs_guest::DEFAULT_VSOCK_PORT;
use cladefs_lisafs_guest::wire::{
    MAX_ALLOWED_MESSAGE_SIZE, Mid, SOCK_HEADER_LEN, SockHeader,
};
use std::io::{self, Read as _, Write as _};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use unkernel_host::{DaxDevice, UnkernelVm, VmConfig, VsockStream};

const START_TIMEOUT: Duration = Duration::from_secs(60);
const READY_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Configuration for booting an XFS cell inside `unkernel` and running `cladefs-lisafsd`.
#[derive(Clone, Debug)]
pub struct GoferVmConfig {
    pub kernel: PathBuf,
    pub initrd: Option<PathBuf>,
    pub lisafsd_bin: PathBuf,
    pub memory_mib: u64,
    pub read_only: bool,
    pub vsock_port: u32,
}

impl GoferVmConfig {
    pub fn new(kernel: PathBuf, lisafsd_bin: PathBuf) -> Self {
        Self {
            kernel,
            initrd: None,
            lisafsd_bin,
            memory_mib: 512,
            read_only: false,
            vsock_port: DEFAULT_VSOCK_PORT,
        }
    }
}

/// Running `unkernel` instance mounting an XFS cell and serving `cladefs-lisafsd` over `AF_VSOCK`.
pub struct GoferVm {
    vm: Arc<UnkernelVm>,
    guest_pid: u32,
    vsock_port: u32,
    read_only: bool,
}

impl GoferVm {
    /// Connects to `cladefsd`'s VM socket at `vm_socket`, opens `cell`, boots `unkernel`, mounts
    /// XFS, and starts `cladefs-lisafsd --shared-session`.
    pub fn start_external(
        vm_socket: &std::path::Path,
        cell: CellId,
        cfg: &GoferVmConfig,
    ) -> Result<Self> {
        let disk = ExternalDaxDisk::open(vm_socket, cell, cfg.read_only)?;
        Self::start_with_disk(Box::new(disk), cfg)
    }

    /// Boots `unkernel` with any [`DaxDevice`] (e.g. [`ExternalDaxDisk`] in production or a
    /// [`unkernel_host::MemoryDaxDisk`] XFS image in tests), mounts XFS, and starts
    /// `cladefs-lisafsd --shared-session`.
    pub fn start_with_disk(disk: Box<dyn DaxDevice>, cfg: &GoferVmConfig) -> Result<Self> {
        ensure!(v8_wasm::is_available(), "in-process V8 is not linked in this build");

        let kernel_bytes = std::fs::read(&cfg.kernel)
            .with_context(|| format!("reading unkernel wasm {}", cfg.kernel.display()))?;
        let initrd_bytes = match &cfg.initrd {
            Some(p) => Some(
                std::fs::read(p)
                    .with_context(|| format!("reading unkernel initrd {}", p.display()))?,
            ),
            None => None,
        };
        let bin_bytes = std::fs::read(&cfg.lisafsd_bin)
            .with_context(|| format!("reading cladefs-lisafsd {}", cfg.lisafsd_bin.display()))?;

        let mut vm_cfg = VmConfig::new(kernel_bytes);
        vm_cfg.initrd = initrd_bytes;
        vm_cfg.cmdline = Some("console=hvc0 rdinit=/init".to_owned());
        vm_cfg.memory_mib = cfg.memory_mib;
        vm_cfg.dax.push(disk);

        let vm = Arc::new(UnkernelVm::boot(vm_cfg).context("booting unkernel VM")?);
        match setup_guest(&vm, cfg.read_only, &bin_bytes, cfg.vsock_port) {
            Ok(guest_pid) => Ok(Self {
                vm,
                guest_pid,
                vsock_port: cfg.vsock_port,
                read_only: cfg.read_only,
            }),
            Err(err) => {
                let _ = vm.stop(false);
                Err(err)
            }
        }
    }

    /// Returns an [`RpcBackend`] that opens `AF_VSOCK` streams to `cladefs-lisafsd` inside this VM.
    pub fn rpc_backend(&self) -> Arc<VsockRpcBackend> {
        Arc::new(VsockRpcBackend { vm: Arc::clone(&self.vm), port: self.vsock_port })
    }

    /// Cleanly stops `cladefs-lisafsd`, unmounts `/mnt/cell`, and commits dirty DAX pages.
    pub fn stop(self) -> Result<()> {
        let _ = self.vm.exec(
            "sh",
            &[
                "-c",
                &format!(
                    "kill -TERM {} 2>/dev/null || true; \
                     for i in $(seq 1 50); do kill -0 {} 2>/dev/null || break; sleep 0.05; done; \
                     sync; umount /mnt/cell 2>/dev/null || true",
                    self.guest_pid, self.guest_pid
                ),
            ],
            None,
            Duration::from_secs(15),
        );
        self.vm.stop(!self.read_only).context("stopping unkernel VM")?;
        Ok(())
    }
}

/// [`RpcBackend`] opening `AF_VSOCK` streams to `cladefs-lisafsd` running inside `unkernel`.
pub struct VsockRpcBackend {
    vm: Arc<UnkernelVm>,
    port: u32,
}

pub struct VsockRpcChannel {
    stream: VsockStream,
}

impl RpcBackend for VsockRpcBackend {
    type Channel = VsockRpcChannel;

    fn open_channel(&self) -> io::Result<Self::Channel> {
        let stream = self
            .vm
            .connect_vsock(self.port, CONNECT_TIMEOUT)
            .map_err(|err| io::Error::other(format!("vsock connect port {}: {err:#}", self.port)))?;
        Ok(VsockRpcChannel { stream })
    }
}

impl RpcChannel for VsockRpcChannel {
    fn call(&mut self, mid: Mid, payload: &[u8]) -> io::Result<(Mid, Vec<u8>)> {
        let len = u32::try_from(payload.len())
            .map_err(|_| io::Error::from_raw_os_error(libc::EMSGSIZE))?;
        let hdr = SockHeader { payload_len: len, mid }.encode();
        self.stream.write_all(&hdr)?;
        if !payload.is_empty() {
            self.stream.write_all(payload)?;
        }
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

fn setup_guest(
    vm: &UnkernelVm,
    read_only: bool,
    bin_bytes: &[u8],
    vsock_port: u32,
) -> Result<u32> {
    let mount_opts = if read_only {
        "ro,norecovery,dax=always,nodev,nosuid"
    } else {
        "dax=always,discard,nodev,nosuid"
    };
    exec_checked(
        vm,
        "mount cell xfs",
        "sh",
        &["-c", &format!("mkdir -p /mnt/cell && mount -t xfs -o {mount_opts} /dev/kwdax0 /mnt/cell")],
        None,
        START_TIMEOUT,
    )?;

    let guest_bin = "/opt/cladefs-gofer/cladefs-lisafsd";
    let expected_len = bin_bytes.len();
    let out = exec_checked(
        vm,
        "install cladefs-lisafsd",
        "sh",
        &[
            "-c",
            &format!(
                "mkdir -p /opt/cladefs-gofer && cat > {guest_bin} && chmod 0755 {guest_bin} && wc -c < {guest_bin}"
            ),
        ],
        Some(bin_bytes),
        START_TIMEOUT,
    )?;
    let written: usize = out
        .stdout_lossy()
        .trim()
        .parse()
        .with_context(|| format!("invalid uploaded size {:?}", out.stdout_lossy()))?;
    ensure!(written == expected_len, "truncated upload: wrote {written}, expected {expected_len}");

    let ro_flag = if read_only { " --read-only" } else { "" };
    let cmd = format!(
        "(trap '' HUP; exec {guest_bin} --root /mnt/cell --vsock {vsock_port} --shared-session{ro_flag} </dev/null >/tmp/cladefs-lisafsd.log 2>&1) & echo $!"
    );
    let out = exec_checked(vm, "start cladefs-lisafsd", "sh", &["-c", &cmd], None, START_TIMEOUT)?;
    let pid: u32 = out
        .stdout_lossy()
        .trim()
        .parse()
        .with_context(|| format!("invalid cladefs-lisafsd pid {:?}", out.stdout_lossy()))?;

    wait_for_vsock_ready(vm, vsock_port, pid, READY_TIMEOUT)?;
    Ok(pid)
}

fn wait_for_vsock_ready(vm: &UnkernelVm, port: u32, pid: u32, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let mut last_err = None;
    while Instant::now() < deadline {
        if let Some(ex) = vm.exit_result() {
            bail!("guest kernel exited before cladefs-lisafsd ready ({:?}: {})", ex.kind, ex.reason);
        }
        match vm.connect_vsock(port, Duration::from_secs(2)) {
            Ok(stream) => {
                drop(stream);
                return Ok(());
            }
            Err(err) => {
                last_err = Some(err);
                if let Ok(out) = vm.exec(
                    "sh",
                    &["-c", &format!("kill -0 {pid} 2>/dev/null && echo alive || echo dead")],
                    None,
                    Duration::from_secs(2),
                ) && out.stdout_lossy().trim() == "dead"
                {
                    let log = read_guest_log(vm, "/tmp/cladefs-lisafsd.log");
                    bail!("cladefs-lisafsd exited prematurely: {log}");
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    let log = read_guest_log(vm, "/tmp/cladefs-lisafsd.log");
    bail!(
        "cladefs-lisafsd did not become ready on vsock:{port} within {timeout:?} (last_err={last_err:?}): {log}"
    );
}

fn read_guest_log(vm: &UnkernelVm, path: &str) -> String {
    vm.exec("sh", &["-c", &format!("cat {path} 2>/dev/null || true")], None, Duration::from_secs(2))
        .map(|o| o.stdout_lossy())
        .unwrap_or_default()
}

fn exec_checked(
    vm: &UnkernelVm,
    label: &str,
    program: &str,
    args: &[&str],
    input: Option<&[u8]>,
    timeout: Duration,
) -> Result<unkernel_host::ExecOutput> {
    let out = vm.exec(program, args, input, timeout)?;
    if !out.success() {
        let detail = if !out.stderr.is_empty() { out.stderr_lossy() } else { out.stdout_lossy() };
        bail!(
            "{label} failed (exit={:?}, signal={:?}): {}",
            out.exit_code,
            out.signal,
            detail.trim()
        );
    }
    Ok(out)
}
