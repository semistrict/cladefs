// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The managed daemon shared by the isolation and recovery suites. Every
//! variant is visited by both suites, with no separate list to keep in sync.
use super::stream::{Failure, TOKEN, guest_at_within};
use super::{BLOCK, pattern, read, write};
use crate::client::CellClient;
use crate::control::proto::{GrantRequest, StatCellRequest};
use crate::testing_control::Control;
use cladefs_core::{CellId, ExtentId};
use std::os::fd::AsFd;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(super) use crate::Surface;

pub(super) struct Services {
    pub socket: PathBuf,
    pub control: PathBuf,
    pub granted: PathBuf,
    pub peer: String,
    pub guest: PathBuf,
    pub disk: PathBuf,
    pub alice: CellId,
    pub client: CellClient,
    _disk: CellClient,
    pub dir: tempfile::TempDir,
}

impl Services {
    pub fn start() -> Self {
        let daemon = crate::Daemon::process();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        daemon.configure_disks(&[root.join("disk")]).unwrap();
        let parts = root.join("parts");
        std::fs::create_dir(&parts).unwrap();
        daemon.configure_part_cache(&[parts], crate::storage::DEFAULT_PART_CACHE_BYTES).unwrap();
        let mut config = cladefs_config::Config::default();
        config.cas.enabled = true;
        daemon.block_on(crate::cas::start_on(daemon, &config)).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = listener.local_addr().unwrap().to_string();
        daemon
            .block_on(crate::peers::start_on(daemon, &peer, listener, Vec::<String>::new()))
            .unwrap();
        let control = root.join("control");
        let tenant_dir = root.join("tenants");
        std::fs::create_dir(&tenant_dir).unwrap();
        let listener = UnixListener::bind(&control).unwrap();
        daemon.serving.send_replace(true);
        std::thread::spawn(move || crate::control::serve_control(listener, tenant_dir).unwrap());
        let socket = root.join("vm");
        let listener = UnixListener::bind(&socket).unwrap();
        std::thread::spawn(move || crate::server::serve(listener));
        let admin = Control::connect(&control).unwrap();
        let grant = |tenant| {
            PathBuf::from(
                admin
                    .call(async |c| c.grant(GrantRequest { tenant, ..Default::default() }).await)
                    .unwrap()
                    .socket,
            )
        };
        let client = CellClient::connect_new(grant(1), 1, 64 << 20).unwrap();
        let alice = CellId { tenant: 1, id: client.cell() };
        let granted = grant(2);
        let guest = root.join("guest");
        attach(&client, &guest, None);
        let disk = root.join("pmem");
        let _window = super::default_tenant().unwrap().memory_windows().test_disk("pmem", 16 << 20);
        let disk_client = CellClient::connect_new(&socket, 0, 16 << 20).unwrap();
        attach(&disk_client, &disk, Some("pmem"));
        Self { socket, control, granted, peer, guest, disk, alice, client, _disk: disk_client, dir }
    }

    pub fn honest(&self, sequence: u64) -> Result<(), Failure> {
        let id = ExtentId { cell: self.alice.id, sequence };
        let data = pattern(sequence as u8, BLOCK);
        write(&self.client, id, 0, &data)?;
        self.client.commit(None)?;
        assert_eq!(read(&self.client, id, 0, BLOCK)?, data);
        Ok(())
    }

    pub fn stat(&self) -> Result<(), Failure> {
        let request = StatCellRequest { tenant: 1, cell: self.alice.id };
        let stat = Control::connect(&self.control)?.call(async |c| c.stat_cell(request).await)?;
        assert_eq!(stat.capacity, 64 << 20);
        Ok(())
    }

    pub fn stream(&self, path: &Path) -> Result<(), Failure> {
        guest_at_within(path, Duration::from_secs(3)).map(drop)
    }

    pub fn peer_part(&self, home: u32) -> Result<(), tonic::Status> {
        let daemon = crate::Daemon::process();
        daemon.block_on(async {
            let (mut client, _channel) =
                crate::peers::client_on(daemon, &self.peer).map_err(tonic::Status::unavailable)?;
            let request = crate::peers::proto::GetPartRequest {
                home,
                bucket: cladefs_core::bucket::Host::from_host(&daemon.host).unwrap().bucket,
                key: bucket_cell::layout::flat::segment(self.alice, u64::MAX, 1),
                site: crate::peers::site_on(daemon).into(),
                ..Default::default()
            };
            client.get_part(request).await.map(drop)
        })
    }

    pub fn cas(&self, sha256: Vec<u8>) -> Result<Vec<crate::cas::proto::Digest>, tonic::Status> {
        use crate::cas::proto::{Digest, FindMissingBlobsRequest};
        let cas = crate::testing_control::Cas::connect(&self.control)
            .map_err(|e| tonic::Status::unavailable(e.to_string()))?;
        let req = FindMissingBlobsRequest { digests: vec![Digest { sha256, size: 1 }] };
        cas.call(async |c| c.find_missing_blobs(req).await).map(|response| response.missing)
    }
}

fn attach(cell: &CellClient, port: &Path, device: Option<&str>) {
    let bound = UnixListener::bind(port).unwrap();
    cell.guest_stream(false, false, TOKEN, device, device.is_some(), false, bound.as_fd()).unwrap();
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Handshake {
    Valid,
    Missing,
    WrongDescriptor,
    Idle,
    WrongRegion,
}

/// The memory service accepts a single VM and unlinks its listener.
/// Keep the backing allocation live until the serving thread has exited.
pub(super) fn memory_session(path: &Path, case: Handshake) -> Result<(), Failure> {
    use crate::memory_backend::{self, Limits, Listening};
    use cladefs_wire::memory_backend::{FromVmm, GuestRegion, ToVmm, recv, send};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    let daemon = crate::Daemon::process();
    let cell =
        daemon.block_on(daemon.create_embedded(0, 16 << 20, crate::embedded::Kind::Memory))?;
    let listener = UnixListener::bind(path).map_err(|e| Failure::Other(e.to_string()))?;
    let limits = Limits { connect: Duration::from_secs(2), ..Default::default() };
    let server = memory_backend::serve(
        Listening { listener, socket: path.into() },
        super::default_tenant()?,
        cell,
        limits,
    );
    let socket = UnixStream::connect(path).map_err(|e| Failure::Other(e.to_string()))?;
    socket.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
    let ps = super::page_size() as usize;
    let ram = vec![0u8; 2 * ps];
    let region = GuestRegion {
        base_host_virt_addr: (ram.as_ptr() as usize).next_multiple_of(ps) as u64,
        size: ps,
        offset: 0,
        page_size: ps,
        pmem_id: None,
        guest_phys_addr: Some(0),
    };
    let hello = FromVmm::Handshake { regions: vec![region] };
    let failure = |e| Failure::Other(format!("{e:?}"));
    match case {
        Handshake::Missing => {
            send(&socket, &FromVmm::Mapped { id: u64::MAX }, &[]).map_err(failure)?
        }
        Handshake::WrongDescriptor => {
            send(&socket, &hello, &[socket.as_raw_fd()]).map_err(failure)?
        }
        Handshake::Idle => {
            // Leave the connection idle past the handshake deadline.
            assert!(server.join().unwrap().unwrap_err().contains("timed out"));
            return Ok(());
        }
        Handshake::WrongRegion | Handshake::Valid => {
            send(&socket, &hello, &[]).map_err(failure)?;
            let (ToVmm::Map { id, .. }, _) = recv::<ToVmm>(&socket).map_err(failure)? else {
                panic!("expected a memory map")
            };
            let id = if case != Handshake::Valid { id.wrapping_add(1) } else { id };
            send(&socket, &FromVmm::Mapped { id }, &[]).map_err(failure)?;
            if case == Handshake::Valid {
                assert!(matches!(recv::<ToVmm>(&socket).map_err(failure)?.0, ToVmm::Ready));
            }
        }
    }
    if case != Handshake::Valid {
        let error = server.join().unwrap().unwrap_err();
        let reason = match case {
            Handshake::Missing => "in place of a handshake",
            Handshake::WrongDescriptor => "in place of a userfaultfd",
            _ => "in answer to listing",
        };
        assert!(error.contains(reason), "{error}");
    } else {
        drop(socket);
        server.join().unwrap().map_err(Failure::Other)?;
    }
    drop(ram);
    Ok(())
}
