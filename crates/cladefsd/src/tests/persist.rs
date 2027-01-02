// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The VM side of ServeMemory for a VM process that has no userfaultfd: it sends its private pages
//! with each persist.

use crate::memory_backend::{self, Limits, Listening};
use cladefs_core::test_data::noise;
use cladefs_wire::memory_backend::{FromVmm, GuestRegion, ToVmm, recv, send, write_private};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};

const RAM: usize = 16 << 20;
/// Many times what the image frees at once (`block_device`'s `DYING_KEPT`), a few extents a save.
const SAVES: u64 = 200;

/// Every save of a paused VM's memory succeeds, whatever its image freed after the commit before: a
/// batch of the extents it no longer names, every so many saves, which failed that save with
/// `EBUSY`, "changes since the last commit are uncommitted". Of a persistent cell, a version each;
/// of an ephemeral one, which a move saves, a commit.
#[test]
fn every_save_of_a_vms_memory_succeeds() {
    super::host();
    let failed = [true, false].map(|ephemeral| {
        let saved = saves(ephemeral).into_iter().enumerate();
        saved
            .filter(|(_, saved)| saved.get("error").is_some() || saved["ephemeral"] != ephemeral)
            .collect::<Vec<_>>()
    });
    assert!(failed.iter().all(Vec::is_empty), "[ephemeral, persistent]: {failed:?}");
}

/// What the daemon answers each of [`SAVES`] saves of a VM's memory.
fn saves(ephemeral: bool) -> Vec<serde_json::Value> {
    let dir = tempfile::tempdir().unwrap();
    let daemon = crate::Daemon::process();
    let tenant = super::default_tenant().unwrap();
    let memory = dir.path().join("memory");
    let cell = daemon.block_on(async {
        let making = (None, bucket_cell::cell::Kind::Memory, None, ephemeral);
        crate::cells::create(
            daemon,
            memory.clone(),
            RAM as u64,
            cladefs_core::CellOf::New(0),
            making,
        )
        .await
        .unwrap();
        crate::embedded::embed_at(daemon, &memory, tenant.memory_arena().clone()).await.unwrap()
    });
    let socket = dir.path().join("memory.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let listening = Listening { listener, socket: socket.clone() };
    let served = memory_backend::serve(listening, tenant, cell, Limits::default());

    let ps = super::page_size();
    let vm = UnixStream::connect(socket).unwrap();
    let ram = GuestRegion {
        base_host_virt_addr: super::memory(RAM / ps as usize).as_ptr() as u64,
        size: RAM,
        offset: 0,
        page_size: ps as usize,
        pmem_id: None,
        guest_phys_addr: None,
    };
    send(&vm, &FromVmm::Handshake { regions: vec![ram] }, &[]).unwrap();
    // It reads nothing back, so what the daemon has it map, it says it did.
    let answer = || loop {
        match recv::<ToVmm>(&vm).unwrap().0 {
            ToVmm::Map { id, .. } => send(&vm, &FromVmm::Mapped { id }, &[]).unwrap(),
            answer => return answer,
        }
    };
    assert!(matches!(answer(), ToVmm::Ready));
    let mut saved = Vec::new();
    for save in 0..SAVES {
        // Pages far apart, others each time: each in an extent that a later save rewrites.
        let page = |n: u64| n * (RAM as u64 / 4) + save % 8 * ps;
        let runs: Vec<_> = (0..4).map(|n| page(n)..page(n) + ps).collect();
        let data = noise(save, ps as usize);
        let file = tempfile::tempfile().unwrap();
        let private = write_private(&file, &runs, ps, |_| &data).unwrap();
        let persist = FromVmm::Persist { id: Some(save), private: Some(private) };
        send(&vm, &persist, &[file.as_raw_fd()]).unwrap();
        match answer() {
            ToVmm::Persisted { id, result } => {
                assert_eq!(id, Some(save));
                saved.push(result);
            }
            other => panic!("save {save} answered {other:?}"),
        }
    }
    drop(vm);
    served.join().unwrap().unwrap();
    saved
}
