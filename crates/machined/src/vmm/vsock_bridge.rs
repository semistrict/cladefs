// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A Firecracker VM's vsock as `machined` serves it from outside the VM's jail: the host's
//! connections to the guest through a link to the jail's socket, and the guest's connections to
//! the host ports its VM manager declared relayed out of the jail.

use std::ffi::OsString;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::watch;
use tonic::Status;

/// Bridges Firecracker's jailed vsock UDS (`<jail>/r/run/v`) to the host-side `vsock_socket`
/// (`<state>/vsock/<n>`) and enforces `vsock_listen_ports` without exposing `<state>/vsock/`
/// inside the VM's `pivot_root` jail:
/// - `public_vsock` (`<state>/vsock/<n>`) -> relative symlink `../fc/<seq>/r/run/v` (host-to-guest
///   `CONNECT <port>\n` resolved by host callers in `machined`'s mount namespace).
/// - For each declared port in `vsock_listen_ports`, `machined` binds a Unix listener at
///   `<jail>/r/run/v_<port>` (`0600`, owned by `(vm_uid, vm_gid)`), verifies `SO_PEERCRED.uid ==
///   vm_uid` on accept, and relays connections to `<state>/vsock/<n>_<port>` on the host (which
///   the VM manager may bind before or after `StartMachine`). Any undeclared port has no socket
///   inside the jail and fails in Firecracker with `ENOENT` -> vsock RST.
pub(super) struct VsockBridge {
    public_vsock: PathBuf,
    port_sockets: Vec<PathBuf>,
    stop: watch::Sender<bool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

fn symlink_target_from(link_path: &Path, target_path: &Path) -> Result<PathBuf, Status> {
    let link_parent = link_path.parent().ok_or_else(|| {
        Status::internal(format!("vsock path {} has no parent directory", link_path.display()))
    })?;
    let target_parent = target_path.parent().ok_or_else(|| {
        Status::internal(format!("vsock path {} has no parent directory", target_path.display()))
    })?;
    let target_name = target_path.file_name().ok_or_else(|| {
        Status::internal(format!("vsock path {} has no file name", target_path.display()))
    })?;
    if link_parent == target_parent {
        return Ok(PathBuf::from(target_name));
    }
    if let Some(common) = link_parent.parent()
        && let Ok(rel) = target_path.strip_prefix(common)
    {
        return Ok(PathBuf::from("..").join(rel));
    }
    let abs_parent = std::fs::canonicalize(target_parent).map_err(|e| {
        Status::internal(format!("canonicalizing vsock dir {}: {e}", target_parent.display()))
    })?;
    Ok(abs_parent.join(target_name))
}

impl VsockBridge {
    pub(super) fn create(
        public_vsock: PathBuf,
        private_vsock: &Path,
        listen_ports: &[u32],
        vm_uid: u32,
        vm_gid: u32,
    ) -> Result<Self, Status> {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::PermissionsExt as _;

        // Cleanup only. The path may already be gone.
        let _ = std::fs::remove_file(&public_vsock);
        let public_target = symlink_target_from(&public_vsock, private_vsock)?;
        symlink(&public_target, &public_vsock).map_err(|e| {
            Status::internal(format!(
                "creating vsock symlink {} -> {}: {e}",
                public_vsock.display(),
                public_target.display()
            ))
        })?;

        let (stop, _) = watch::channel(false);
        let mut bridge = Self { public_vsock, port_sockets: Vec::new(), stop, tasks: Vec::new() };

        for &port in listen_ports {
            let mut host_os = OsString::from(bridge.public_vsock.as_os_str());
            host_os.push(format!("_{port}"));
            let host_target = PathBuf::from(host_os);

            let mut jail_os = OsString::from(private_vsock.as_os_str());
            jail_os.push(format!("_{port}"));
            let jail_sock = PathBuf::from(jail_os);

            // Cleanup only. The path may already be gone.
            let _ = std::fs::remove_file(&jail_sock);
            let listener = tokio::net::UnixListener::bind(&jail_sock).map_err(|e| {
                Status::internal(format!(
                    "binding jailed vsock port proxy {}: {e}",
                    jail_sock.display()
                ))
            })?;
            let c_sock =
                std::ffi::CString::new(jail_sock.as_os_str().as_bytes()).map_err(|_| {
                    Status::internal(format!(
                        "vsock proxy path contains NUL: {}",
                        jail_sock.display()
                    ))
                })?;
            // SAFETY: valid NUL-terminated path to the socket we just bound in our exclusive dir.
            if unsafe { libc::lchown(c_sock.as_ptr(), vm_uid, vm_gid) } < 0 {
                let err = std::io::Error::last_os_error();
                // Cleanup only. The path may already be gone.
                let _ = std::fs::remove_file(&jail_sock);
                return Err(Status::internal(format!(
                    "chown jailed vsock port proxy {}: {err}",
                    jail_sock.display()
                )));
            }
            if let Err(e) =
                std::fs::set_permissions(&jail_sock, std::fs::Permissions::from_mode(0o600))
            {
                // Cleanup only. The path may already be gone.
                let _ = std::fs::remove_file(&jail_sock);
                return Err(Status::internal(format!(
                    "chmod jailed vsock port proxy {}: {e}",
                    jail_sock.display()
                )));
            }

            let mut stop_rx = bridge.stop.subscribe();
            let task = tokio::spawn(async move {
                loop {
                    let accepted = tokio::select! {
                        biased;
                        res = stop_rx.changed() => {
                            if res.is_err() || *stop_rx.borrow() {
                                return;
                            }
                            continue;
                        }
                        res = listener.accept() => res,
                    };
                    let Ok((mut from_fc, _)) = accepted else {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    };
                    // No credentials means the connection is refused.
                    let allowed = from_fc.peer_cred().ok().is_some_and(|cred| cred.uid() == vm_uid);
                    if !allowed {
                        continue;
                    }
                    let target = host_target.clone();
                    let mut conn_stop = stop_rx.clone();
                    tokio::spawn(async move {
                        let Ok(mut to_host) = tokio::net::UnixStream::connect(&target).await else {
                            return;
                        };
                        tokio::select! {
                            biased;
                            _ = conn_stop.wait_for(|&stopped| stopped) => {}
                            _ = tokio::io::copy_bidirectional(&mut from_fc, &mut to_host) => {}
                        }
                    });
                }
            });
            bridge.port_sockets.push(jail_sock);
            bridge.tasks.push(task);
        }

        Ok(bridge)
    }
}

impl Drop for VsockBridge {
    fn drop(&mut self) {
        // The worker may already have stopped.
        let _ = self.stop.send(true);
        for task in &self.tasks {
            task.abort();
        }
        for sock in &self.port_sockets {
            // Cleanup only. The path may already be gone.
            let _ = std::fs::remove_file(sock);
        }
        // Cleanup only. The path may already be gone.
        let _ = std::fs::remove_file(&self.public_vsock);
    }
}
