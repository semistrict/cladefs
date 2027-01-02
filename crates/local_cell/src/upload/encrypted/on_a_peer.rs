// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Cells whose commits a backup peer has before their bucket: a host that takes one finds each commit
//! that the peer answered, whatever it has of the cell itself, and whatever the writer gave back of its
//! disk meanwhile.

use super::*;
use crate::peer_wal::{
    InProcessPeerWalClient, MAX_RECOVERY_BYTES, PeerWalClient, PeerWalDisk, PeerWalError,
    PeerWalStore, PeerWalStream, ReplicaRecords,
};
use bucket_cell::host_disk::HostDisk;
use bucket_cell::layout::WalPeer;
use futures::future::BoxFuture;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

const MIB: usize = 1 << 20;

/// The cells' backup peer, which may be out of reach of who reads a cell off it, past its check.
struct Peer {
    client: Arc<InProcessPeerWalClient>,
    unread: AtomicBool,
    _root: tempfile::TempDir,
}

impl Peer {
    async fn new() -> Arc<Self> {
        let root = tempfile::tempdir().unwrap();
        let host_disk = HostDisk::in_memory(Default::default);
        let disks = vec![PeerWalDisk { root: root.path().to_owned(), host_disk }];
        let store = PeerWalStore::open(42, disks, MAX_RECOVERY_BYTES).await.unwrap();
        let client = InProcessPeerWalClient::new("peer:1", store);
        Arc::new(Self { client, unread: false.into(), _root: root })
    }
}

impl PeerWalClient for Peer {
    fn recovery_limit(&self) -> u64 {
        self.client.recovery_limit()
    }

    fn pick_peer(&self, exclude: &[String]) -> Option<String> {
        self.client.pick_peer(exclude)
    }

    fn check_peer(
        &self,
        cell: CellId,
        peer: &WalPeer,
    ) -> BoxFuture<'static, Result<bool, PeerWalError>> {
        self.client.check_peer(cell, peer)
    }

    fn fence_and_read(
        &self,
        cell: CellId,
        new_epoch: u64,
        peer: &WalPeer,
    ) -> BoxFuture<'static, Result<ReplicaRecords, PeerWalError>> {
        if self.unread.load(SeqCst) {
            return Box::pin(async { Err(PeerWalError::Unavailable("out of reach".into())) });
        }
        self.client.fence_and_read(cell, new_epoch, peer)
    }

    fn open_stream(
        &self,
        cell: CellId,
        writer_epoch: u64,
        base_commit: u64,
        addr: &str,
    ) -> BoxFuture<'static, Result<Arc<dyn PeerWalStream>, PeerWalError>> {
        self.client.open_stream(cell, writer_epoch, base_commit, addr)
    }

    fn drop_replica(
        &self,
        cell: CellId,
        peer: &WalPeer,
    ) -> BoxFuture<'static, Result<(), PeerWalError>> {
        self.client.drop_replica(cell, peer)
    }
}

/// A cell open on `host`, its uploader uploading nothing that nobody waits for.
struct Open<'a> {
    world: &'a World,
    host: Host,
    cell: Arc<LocalCell<MemDir>>,
    uploader: Uploader<MemDir>,
}

impl<'a> Open<'a> {
    /// [`CELL`], in `dir`, the directory `copy`, opened by the host of placement `token`.
    async fn by(
        world: &'a World,
        peer: &Arc<Peer>,
        token: u64,
        (dir, copy): (&MemDir, u64),
    ) -> Result<Self, Failure> {
        let options = Options {
            interval: Duration::from_secs(3600),
            upload_closed: false,
            copy: Some(copy),
            peer_wal: Some(peer.clone()),
            fsync: layout::Fsync::Wal,
            ..Options::default()
        };
        let host = world.host(token);
        let (cell, uploader) = open_with(world, &host, (CELL, dir), options).await?;
        Ok(Self { world, host, cell, uploader })
    }

    /// Writes `data` to extent `sequence`, and commits: returns the commit's number.
    async fn committed(&self, sequence: u64, data: &[u8]) -> u64 {
        self.cell.write(ExtentId::new(CELL.id, sequence), 0, data).await.unwrap();
        self.cell.commit(None).await.unwrap();
        self.cell.last_commit().unwrap()
    }

    /// As [`Open::committed`], answered by a peer of this writer's: in extent `sequence`, or, until the
    /// writer let go of the peer of the one before it, in one after. Returns which.
    async fn answered(&self, mut sequence: u64, data: &[u8]) -> u64 {
        loop {
            let commit = self.committed(sequence, data).await;
            self.uploader.make_wal_durable(commit).await.unwrap();
            let peer = self.uploader.wal_peer();
            if peer.is_some_and(|peer| Some(peer.epoch) == self.uploader.writer_epoch()) {
                return sequence;
            }
            sequence += 1;
        }
    }

    /// Its host closes it with what its bucket lacks, as one does that can't upload it for now.
    async fn closed_behind(self) {
        self.uploader.cut_short();
        self.uploader.stop().await;
        self.cell.close().await.unwrap();
    }

    async fn holds(&self, sequence: u64, data: &[u8]) {
        let Self { world, host, cell, .. } = self;
        let read = read(world, host, cell, ExtentId::new(CELL.id, sequence), data.len()).await;
        assert!(read.unwrap() == data, "extent {sequence} is not what was written");
    }
}

/// A host that closed a cell with commits its bucket lacked gets the cell back once another went on
/// from them, and can't read that one's backup peer at first: its taking stands, the head naming its
/// directory again, but what it closed with is not all there is of the cell, then or later.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_gets_a_cell_back_with_what_another_wrote_however_often_its_peer_is_lost() {
    let (world, peer) = (World::new(), Peer::new().await);
    let (here, elsewhere) = (made(CELL), made(CELL));
    let [first, second] = [1, 2].map(|seed| noise(seed, 4096));
    let open = Open::by(&world, &peer, 5, (&here, 2)).await.unwrap();
    open.answered(1, &first).await;
    open.closed_behind().await;
    assert!(here.index().is_some(), "it closed with nothing its bucket lacks");
    let open = Open::by(&world, &peer, 6, (&elsewhere, 3)).await.unwrap();
    open.holds(1, &first).await;
    let last = open.answered(2, &second).await;
    open.closed_behind().await;

    peer.unread.store(true, SeqCst);
    for _ in 0..2 {
        assert!(Open::by(&world, &peer, 7, (&here, 2)).await.is_err(), "opened without its peer");
        assert_eq!(world.head(CELL).await.copy, Some(2), "the taking stands");
    }
    peer.unread.store(false, SeqCst);
    let open = Open::by(&world, &peer, 7, (&here, 2)).await.unwrap();
    open.holds(1, &first).await;
    open.holds(last, &second).await;
}

/// A commit's data is freed by a later one, and both wait for their backup peer as the disk gives back
/// what is dead in the segments closed: the peer gets the first commit as it was made, which is the
/// last there is of the cell should its writer be lost then.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_gets_what_a_commit_wrote_though_a_later_one_freed_it() {
    let (world, peer) = (World::new(), Peer::new().await);
    let (dir, data) = (made(CELL), noise(3, MIB));
    let open = Open::by(&world, &peer, 5, (&dir, 2)).await.unwrap();
    // Segments closed while others wait for their upload are framed so that parts of them can go.
    open.answered(1, &noise(1, 4096)).await;
    open.cell.close_segment().unwrap();
    open.answered(2, &noise(2, 4096)).await;
    open.cell.wait_framed().await.unwrap();
    open.cell.punch_dead_local_segments().await.unwrap();

    open.cell.close_segment().unwrap();
    let written = open.committed(3, &data).await;
    open.cell.free(ExtentId::new(CELL.id, 3)).unwrap();
    open.cell.close_segment().unwrap();
    open.committed(4, &noise(4, 4096)).await;
    open.cell.close_segment().unwrap();
    let last = open.committed(5, &noise(5, 4096)).await;
    open.cell.wait_framed().await.unwrap();
    assert_eq!(open.cell.punch_dead_local_segments().await.unwrap(), 0, "before the peer had it");
    open.uploader.make_wal_durable(written).await.unwrap();

    let taken = Open::by(&world, &peer, 6, (&made(CELL), 3)).await.unwrap();
    assert_eq!(taken.cell.last_commit().unwrap(), written);
    taken.holds(3, &data).await;

    // And goes once the records of both are made.
    open.cell.capture(last).await.unwrap();
    assert_eq!(open.cell.punch_dead_local_segments().await.unwrap(), MIB as u64);
}
