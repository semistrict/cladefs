// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A backup peer's streams over gRPC itself, whose streams end as the simulation's don't: a
//! response that ends leaves its request open.

use cladefs_core::CellId;
use local_cell::peer_wal::{PeerWalDisk, PeerWalError, PeerWalStore, ReplicaRecord};
use std::sync::Arc;
use std::time::Duration;

/// How long the test waits for what must come.
const SOON: Duration = Duration::from_secs(10);

/// How long it watches that what must not come doesn't.
const A_WHILE: Duration = Duration::from_millis(500);

/// What a cell's peer holds at most here.
const LIMIT: u64 = 64 << 10;

async fn soon(what: &str, done: impl Fn() -> bool) {
    let waiting = async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(SOON, waiting).await.unwrap_or_else(|_| panic!("never {what}"));
}

/// A peer that refuses a record has a live writer still, however long the bucket takes to have what
/// the peer holds, and drops what the writer says it may; the writer gone, it is a lost one's.
#[test]
fn a_writer_refused_a_record_is_not_lost_until_its_stream_ends() {
    let daemon = crate::Daemon::process();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_owned();
    daemon.set_recovery_limit_for_test(LIMIT);
    daemon.configure_disks(&[root.join("disk")]).unwrap();
    let parts = root.join("parts");
    std::fs::create_dir(&parts).unwrap();
    daemon.configure_part_cache(&[parts], crate::storage::DEFAULT_PART_CACHE_BYTES).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let host_disk = bucket_cell::host_disk::HostDisk::of(&root).unwrap();
    daemon.block_on(async {
        let disks = vec![PeerWalDisk { root, host_disk: Arc::clone(&host_disk) }];
        let store = PeerWalStore::open(disks, LIMIT).await.unwrap();
        daemon.set_peer_wal_store(Arc::clone(&store));
        crate::peers::start_on(daemon, &addr, listener, Vec::<String>::new()).await.unwrap();
        let client = daemon.peer_wal_client().unwrap();
        let cell = CellId { tenant: 1, id: 7 };
        let stream = client.open_stream(cell, 1, 0, &addr).await.unwrap();
        let append = |commit_seq| {
            stream.append(Arc::new(ReplicaRecord {
                commit_seq,
                segment: commit_seq,
                log_header: Vec::new(),
                framed_record: vec![7; 4096],
                own_extents: Vec::new(),
                completes_commit: true,
            }))
        };
        let mut taken = 0;
        let refused = loop {
            match append(taken + 1).await {
                Ok(()) => taken += 1,
                Err(refused) => break refused,
            }
        };
        assert_eq!(host_disk.wal.get(), LIMIT, "refused {refused} with {taken} records held");
        assert!(refused.to_string().contains(&LIMIT.to_string()), "{refused}");
        // The refusal ends the peer's answers, and later appends at once, not its reading.
        let again = tokio::time::timeout(A_WHILE, append(taken + 2)).await;
        assert!(matches!(again, Ok(Err(PeerWalError::Unavailable(_)))), "{again:?}");
        tokio::time::sleep(A_WHILE).await;
        assert!(!store.is_disconnected(cell, 1), "the peer takes a live writer for lost");
        assert!(stream.trim(taken));
        soon("trimmed", || host_disk.wal.get() == 0).await;
        assert!(!store.is_disconnected(cell, 1), "the peer takes a live writer for lost");
        drop(stream);
        soon("found lost", || store.is_disconnected(cell, 1)).await;
    });
}
