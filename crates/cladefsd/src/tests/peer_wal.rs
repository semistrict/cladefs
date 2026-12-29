// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A backup peer's streams over gRPC itself, whose streams end as the simulation's don't: a
//! response that ends leaves its request open.

use bucket_cell::host_disk::HostDisk;
use cladefs_core::CellId;
use cladefs_core::heap::Snapshot;
use futures::stream::TryStreamExt as _;
use local_cell::peer_wal::{
    MAX_RECOVERY_BYTES_AT_ONCE, PEER_WAL_SUBDIR, PeerWalClient, PeerWalDisk, PeerWalError,
    PeerWalStore, RecoveryLimit, ReplicaRecord,
};
use std::path::{Path, PathBuf};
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

const CELL: CellId = CellId { tenant: 1, id: 7 };

/// The process's daemon as a backup peer, and as the writer it serves over gRPC.
struct Served {
    dir: tempfile::TempDir,
    host_disk: Arc<HostDisk>,
    store: Arc<PeerWalStore>,
    client: Arc<dyn PeerWalClient>,
    addr: String,
}

/// Runs `test` on a daemon that serves [`Served`], and holds up to [`LIMIT`] of a cell.
fn served<F: Future<Output = ()>>(test: impl FnOnce(Served) -> F) {
    served_up_to(LIMIT, test);
}

/// Runs `test` on a daemon that serves [`Served`], and holds up to `limit` bytes of a cell.
fn served_up_to<F: Future<Output = ()>>(limit: u64, test: impl FnOnce(Served) -> F) {
    super::host();
    let daemon = crate::Daemon::process();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_owned();
    daemon.set_recovery_limit_for_test(limit);
    daemon.configure_disks(&[root.join("disk")]).unwrap();
    let parts = root.join("parts");
    std::fs::create_dir(&parts).unwrap();
    daemon.configure_part_cache(&[parts], crate::storage::DEFAULT_PART_CACHE_BYTES).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    // Another name than the daemon's own, whose store its client asks without gRPC.
    let addr = listener.local_addr().unwrap();
    let own = format!("localhost:{}", addr.port());
    let addr = addr.to_string();
    let host_disk = HostDisk::of(&root).unwrap();
    daemon.block_on(async {
        let disks = vec![PeerWalDisk { root, host_disk: Arc::clone(&host_disk) }];
        let store = PeerWalStore::open(daemon.boot_id(), disks, limit).await.unwrap();
        daemon.set_peer_wal_store(Arc::clone(&store));
        crate::peers::start_on(daemon, &own, listener, Vec::<String>::new()).await.unwrap();
        let client = daemon.peer_wal_client().unwrap();
        test(Served { dir, host_disk, store, client, addr }).await;
    });
}

fn record(commit_seq: u64) -> Arc<ReplicaRecord> {
    Arc::new(ReplicaRecord {
        commit_seq,
        segment: commit_seq,
        log_header: Vec::new(),
        framed_record: vec![7; 4096],
        own_extents: Vec::new(),
        completes_commit: true,
    })
}

/// A peer that refuses a record has a live writer still, however long the bucket takes to have what
/// the peer holds, and drops what the writer says it may; the writer gone, it is a lost one's.
#[test]
fn a_writer_refused_a_record_is_not_lost_until_its_stream_ends() {
    served(|Served { dir: _dir, host_disk, store, client, addr }| async move {
        let stream = client.open_stream(CELL, 1, 0, &addr).await.unwrap();
        let mut taken = 0;
        let refused = loop {
            match stream.append(record(taken + 1)).await {
                Ok(()) => taken += 1,
                Err(refused) => break refused,
            }
        };
        assert_eq!(host_disk.wal.get(), LIMIT, "refused {refused} with {taken} records held");
        assert!(refused.to_string().contains(&LIMIT.to_string()), "{refused}");
        // The refusal ends the peer's answers, and later appends at once, not its reading.
        let again = tokio::time::timeout(A_WHILE, stream.append(record(taken + 2))).await;
        assert!(matches!(again, Ok(Err(PeerWalError::Unavailable(_)))), "{again:?}");
        // Who waits on the stream alone hears of it too.
        let draining = tokio::time::timeout(SOON, stream.drain_requested()).await;
        assert_eq!(draining, Ok(false));
        tokio::time::sleep(A_WHILE).await;
        assert!(!store.is_disconnected(CELL, 1), "the peer takes a live writer for lost");
        assert!(stream.trim(taken));
        soon("trimmed", || host_disk.wal.get() == 0).await;
        assert!(!store.is_disconnected(CELL, 1), "the peer takes a live writer for lost");
        drop(stream);
        soon("found lost", || store.is_disconnected(CELL, 1)).await;
    });
}

/// A taker whose peer is there and can't read what it holds is told that, not to wait for it.
#[test]
fn a_peer_that_cannot_read_its_replica_says_so() {
    fn logs(dir: &Path) -> Vec<PathBuf> {
        let entries = std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().path());
        entries.flat_map(|path| if path.is_dir() { logs(&path) } else { vec![path] }).collect()
    }
    served(|Served { dir, client, addr, .. }| async move {
        let stream = client.open_stream(CELL, 1, 0, &addr).await.unwrap();
        stream.append(record(1)).await.unwrap();
        let logs = logs(&dir.path().join(PEER_WAL_SUBDIR));
        assert_eq!(logs.len(), 1, "{logs:?}");
        std::fs::File::options().write(true).open(&logs[0]).unwrap().set_len(0).unwrap();
        let records = client.fence_and_read(CELL, 2, stream.peer()).await.unwrap();
        let read = records.try_collect::<Vec<_>>().await;
        assert!(matches!(&read, Err(PeerWalError::Io(why)) if why.contains("reading")), "{read:?}");
    });
}

/// What a daemon holds of a cell, and sends a peer of its own, is what the storage version of its
/// bucket allows, as that is ratcheted.
#[test]
fn a_daemon_goes_by_its_buckets_storage_version() {
    let daemon = crate::Daemon::new();
    let limit = daemon.recovery_limit();
    let home = daemon.host.bucket_host().ratchet();
    assert!(matches!(&limit, RecoveryLimit::Of(of) if Arc::ptr_eq(of, home)), "{limit:?}");
}

/// A taker and its peer hold a few records each, on both ends of the connection, however many the
/// peer has: more here than a taker once read at all.
#[test]
fn a_taker_reads_its_peer_a_record_at_a_time() {
    const RECORD: usize = 4 << 20;
    const RECORDS: u64 = MAX_RECOVERY_BYTES_AT_ONCE / RECORD as u64 + 8;
    served_up_to(u64::MAX, |Served { dir: _dir, client, addr, .. }| async move {
        let stream = client.open_stream(CELL, 1, 0, &addr).await.unwrap();
        let sent = |n| ReplicaRecord {
            framed_record: vec![n as u8; RECORD],
            ..Arc::unwrap_or_clone(record(n))
        };
        for n in 1..=RECORDS {
            stream.append(Arc::new(sent(n))).await.unwrap();
        }
        let heap = Snapshot::start();
        let mut records = client.fence_and_read(CELL, 2, stream.peer()).await.unwrap();
        for n in 1..=RECORDS {
            let read = records.try_next().await.unwrap().unwrap();
            assert!(read.commit_seq == n && read.framed_record == vec![n as u8; RECORD], "{n}");
        }
        assert_eq!(records.try_next().await, Ok(None));
        let peak = heap.elapsed().peak_delta;
        assert!(peak < 24 * RECORD as u64, "{} MiB", peak >> 20);
    });
}
