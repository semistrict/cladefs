// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! TASK-43: one extent daemon serves every tenant, each in an arena of its physical memory
//! of its own: a tenant's VM processes hold their tenant's arena, and the default one, whose pages
//! are public bases', read-only, and nothing of another tenant's. This is defence in depth, for a
//! VM process escaped from its guest; guest isolation is the security boundary.
//!
//! The daemon serves on threads of this process: a listener for each tenant.

#![cfg(target_os = "linux")]

mod common;

use cladefs::cladefsd::{Tenant, serve, serve_tenant};
use cladefs::{CellClient, Errno, ExtentId, OpenCell};
use common::{cache, copies, holds, memory, pattern};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A tenant of the ID `id` in the bucket (TASK-364), whose cells are in the directory `name` in
/// `dir`.
fn tenant(dir: &Path, name: &str, id: u64) -> Arc<Tenant> {
    std::fs::create_dir(dir.join(name)).unwrap();
    Tenant::new(id, dir.join(name)).unwrap()
}

/// A daemon's listener at `name` in `dir`, serving `tenant`'s VM processes, or those of none.
fn listen(dir: &Path, name: &str, tenant: Option<Arc<Tenant>>) -> PathBuf {
    common::host();
    let daemon = cladefs::cladefsd::Daemon::process();
    if daemon.wal().is_none() {
        let wal_dir = dir.join("wal");
        // Configure WAL on a plain OS thread so `#[tokio::test]` callers never nest `block_on`.
        std::thread::scope(|s| {
            s.spawn(|| daemon.configure_wal(&wal_dir, 64 << 10, 1).unwrap()).join().unwrap();
        });
    }
    let socket = dir.join(format!("{name}.sock"));
    let listener = UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || match tenant {
        Some(tenant) => serve_tenant(listener, tenant),
        None => serve(listener),
    });
    socket
}

/// Two tenants' VM processes each hold their own tenant's cached pages, and not the other's.
#[test]
fn tenants_hold_their_own_pages() {
    let dir = tempfile::tempdir().unwrap();
    let one = listen(dir.path(), "one", Some(tenant(dir.path(), "one", 1)));
    let two = listen(dir.path(), "two", Some(tenant(dir.path(), "two", 2)));
    let ours = CellClient::connect(&one, dir.path().join("one/ours"), 1 << 24).unwrap();
    let theirs = CellClient::connect(&two, dir.path().join("two/theirs"), 1 << 24).unwrap();
    let (our_bytes, their_bytes) = (pattern(1), pattern(2));
    cache(&ours, &our_bytes);
    cache(&theirs, &their_bytes);

    assert_eq!(copies(ours.physical_memory(), &our_bytes), 1, "our pages, once, in ours");
    assert!(!holds(ours.physical_memory(), &their_bytes), "their pages are in our memory");
    assert_eq!(copies(theirs.physical_memory(), &their_bytes), 1, "theirs, once, in theirs");
    assert!(!holds(theirs.physical_memory(), &our_bytes), "our pages are in theirs");
    // Nor in the default arena, which both hold.
    let public = ours.public_memory();
    assert!(!holds(public, &our_bytes) && !holds(public, &their_bytes));
}

/// Forks of a public base in two tenants read its pages from the default arena, one copy, which
/// neither VM process can write, and neither opens the base itself.
#[tokio::test(flavor = "multi_thread")]
async fn public_bases_are_shared_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let one = listen(dir.path(), "one", Some(tenant(dir.path(), "one", 1)));
    let two = listen(dir.path(), "two", Some(tenant(dir.path(), "two", 2)));
    let base_path = dir.path().join("base");
    let base = OpenCell::create(&base_path, 1 << 24).await.unwrap();
    let base_bytes = pattern(3);
    let extent = ExtentId { cell: base.cell().id, sequence: 1 };
    base.write(extent, 0, &[cladefs::VolatileSlice::from(&base_bytes[..])]).await.unwrap();
    base.commit(None).await.unwrap();
    host_fs::may_block(|| base.make_public().unwrap());
    drop(base);
    let forks = [dir.path().join("one/fork"), dir.path().join("two/fork")];
    // A fork is the bucket's (TASK-165.7), made by the uploader its opening took the cell with.
    let base = OpenCell::open(&base_path).await.unwrap();
    for (fork, tenant) in forks.iter().zip(1..) {
        // Each a cell of its tenant's (TASK-364).
        base.fork(fork, tenant).await.unwrap();
    }
    drop(base);

    // Not in its directory, nor a tenant's to open were it there.
    let refused = CellClient::connect(&one, &base_path, 1 << 24);
    assert_eq!(refused.err().and_then(|error| error.errno()), Some(Errno::EACCES));
    let base_in_one = dir.path().join("one/base");
    // Of a cell of its own (TASK-364), refused as public.
    let cell = cladefs::Opening::here()
        .unwrap()
        .create(&base_in_one, 1 << 24, cladefs::CellOf::New(1))
        .await
        .unwrap();
    host_fs::may_block(|| cell.make_public().unwrap());
    drop(cell);
    let refused = CellClient::connect(&one, &base_in_one, 1 << 24);
    assert_eq!(refused.err().and_then(|error| error.errno()), Some(Errno::EPERM));

    let mut clients = Vec::new();
    for (socket, fork) in [(&one, &forks[0]), (&two, &forks[1])] {
        let client = CellClient::connect(socket, fork, 1 << 24).unwrap();
        let pages = base_bytes.len() / cladefs::pages::page_size() as usize;
        let window = memory(pages);
        // SAFETY: The memory is this test's, which it leaks: the window maps it while the process
        // lives.
        unsafe {
            client.create_dax_window_in_host_memory(window, base_bytes.len() as u64, None, 1)
        }
        .unwrap();
        client.map(extent, 0, base_bytes.len() as u64, 0).unwrap();
        // SAFETY: The window's memory, whose faults its cell serves.
        let mapped = unsafe { std::slice::from_raw_parts(window.as_ptr(), base_bytes.len()) };
        assert!(mapped == base_bytes, "the fork maps other bytes");
        assert!(!holds(client.physical_memory(), &base_bytes), "the base's pages are a tenant's");
        clients.push(client);
    }
    let public = clients[0].public_memory();
    assert_eq!(copies(public, &base_bytes), 1, "the base's pages, once, in the default arena");

    // Neither tenant's VM process can map the default arena writably.
    let size = cladefs::pages::page_size() as usize;
    // SAFETY: An attempt at a shared, writable mapping of the read-only descriptor.
    let mapped = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            public.as_raw_fd(),
            0,
        )
    };
    assert_eq!(mapped, libc::MAP_FAILED);
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EACCES));
}

/// TASK-79.17: the default tenant's VM processes hold an arena of their own, as a tenant's do, not
/// the default arena, whose pages are public bases', which every tenant's VM processes hold: no
/// granted tenant's reaches the default tenant's pages; and they hold the default arena read-only,
/// as a tenant's do.
#[test]
fn the_default_tenants_pages_are_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let default = listen(dir.path(), "default", None);
    let one = listen(dir.path(), "one", Some(tenant(dir.path(), "one", 1)));
    let ours = CellClient::connect(&default, dir.path().join("ours"), 1 << 24).unwrap();
    let theirs = CellClient::connect(&one, dir.path().join("one/theirs"), 1 << 24).unwrap();
    let our_bytes = pattern(4);
    cache(&ours, &our_bytes);

    assert_eq!(copies(ours.physical_memory(), &our_bytes), 1, "our pages, once, in ours");
    let public = theirs.public_memory();
    assert!(!holds(public, &our_bytes), "the default tenant's pages are in every tenant's memory");
    let public = ours.public_memory();
    let size = cladefs::pages::page_size() as usize;
    // SAFETY: An attempt at a shared, writable mapping of the read-only descriptor.
    let mapped = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            public.as_raw_fd(),
            0,
        )
    };
    assert_eq!(mapped, libc::MAP_FAILED);
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EACCES));
}
