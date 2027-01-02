// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! What an `Fsync::Wal` cell answers while its backup peer and its bucket come and go: a commit it
//! answered is one another host that takes the cell finds, and one it can't answer waits, or fails
//! once nothing will answer it. Its open cells, its uploader and the peer's store are the
//! daemon's; the peer is reached in this process.
//!
//! An open cell of these tests is never closed, as one of a host that dies isn't.

use super::tests::{Gated, idle, kept_in, pattern, reopened, write};
use crate::heap::Snapshot;
use crate::{CellId, Errno, Error, ExtentId, OpenCell, VolatileSliceMut};
use bucket_cell::host_disk::HostDisk;
use bucket_cell::layout::{Fsync, WalPeer};
use bucket_cell::object_bucket::ObjectBucket;
use futures::future::BoxFuture;
use futures::stream::{self, StreamExt as _, TryStreamExt as _};
use host_fs::aio;
use local_cell::peer_wal::{
    InProcessPeerWalClient, MAX_RECOVERY_BYTES, MAX_RECOVERY_BYTES_AT_ONCE, PeerWalClient,
    PeerWalDisk, PeerWalError, PeerWalStore, PeerWalStream, RecoveryLimit, ReplicaRecords,
};
use object_store::memory::InMemory;
use std::ffi::OsString;
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::timeout;

const BLOCK: usize = OpenCell::BLOCK_SIZE as usize;

/// How long a test waits for an answer that must come.
const SOON: Duration = Duration::from_secs(30);

/// How long it waits for one that must not.
const A_WHILE: Duration = Duration::from_secs(1);

/// A recovery limit reached with little data, and more commits than a peer may hold under it, each
/// taking a block of its extent and one of its record.
const LOW: u64 = 32 * BLOCK as u64;
const ENOUGH: u8 = 40;

/// The other host's peer WAL store, which no writer finds while it is away.
struct Peer {
    client: Arc<InProcessPeerWalClient>,
    away: AtomicBool,
    /// The commit whose last record the peer never got, its writer lost as it sent it; zero, none.
    cut_short: AtomicU64,
    /// It answers whoever reads the cell off it that it can't.
    garbled: AtomicBool,
    /// How many records it gives whoever reads the cell off it before its host is lost; zero, all.
    lost_after: AtomicUsize,
    /// Which of the next to read the cell off it finds it holding nothing; zero, none.
    empty_for: AtomicUsize,
    /// Who next asks whether it has the cell's replica says so, and waits to be let go on.
    held_check: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    /// The most memory it and whoever read the cell off it last took meanwhile.
    peak: Arc<AtomicU64>,
}

const GARBLED: &str = "what it holds is garbled";

impl PeerWalClient for Peer {
    fn recovery_limit(&self) -> u64 {
        self.client.recovery_limit()
    }

    fn pick_peer(&self, exclude: &[String]) -> Option<String> {
        if self.away.load(Relaxed) { None } else { self.client.pick_peer(exclude) }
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

    fn check_peer(
        &self,
        cell: CellId,
        peer: &WalPeer,
    ) -> BoxFuture<'static, Result<bool, PeerWalError>> {
        let (client, peer) = (self.client.clone(), peer.clone());
        let held = self.held_check.lock().unwrap().take();
        Box::pin(async move {
            if let Some((asked, go_on)) = held {
                asked.send(()).unwrap();
                go_on.await.unwrap();
            }
            client.check_peer(cell, &peer).await
        })
    }

    fn fence_and_read(
        &self,
        cell: CellId,
        new_epoch: u64,
        peer: &WalPeer,
    ) -> BoxFuture<'static, Result<ReplicaRecords, PeerWalError>> {
        if self.garbled.load(Relaxed) {
            return Box::pin(async { Err(PeerWalError::Invalid(GARBLED.into())) });
        }
        let reading = self.client.fence_and_read(cell, new_epoch, peer);
        let cut_short = self.cut_short.load(Relaxed);
        let lost_after = self.lost_after.load(Relaxed);
        let empty_for = self.empty_for.load(Relaxed);
        self.empty_for.store(empty_for.saturating_sub(1), Relaxed);
        let peak = self.peak.clone();
        Box::pin(async move {
            let heap = Snapshot::start();
            let records = reading.await?;
            if empty_for == 1 {
                return Ok(stream::empty().boxed());
            }
            if cut_short != 0 {
                let mut records: Vec<_> = records.try_collect().await?;
                records.retain(|record| record.commit_seq != cut_short || !record.completes_commit);
                let part = records.iter().any(|record| record.commit_seq == cut_short);
                assert!(part, "commit {cut_short} was sent in one record");
                return Ok(stream::iter(records.into_iter().map(Ok)).boxed());
            }
            if lost_after != 0 {
                let lost =
                    stream::iter([Err(PeerWalError::Unavailable("its host is lost".into()))]);
                return Ok(records.take(lost_after).chain(lost).boxed());
            }
            let ended = stream::once(async move { peak.store(heap.elapsed().peak_delta, Relaxed) });
            Ok(records.chain(ended.filter_map(async |()| None)).boxed())
        })
    }

    fn drop_replica(
        &self,
        cell: CellId,
        peer: &WalPeer,
    ) -> BoxFuture<'static, Result<(), PeerWalError>> {
        self.client.drop_replica(cell, peer)
    }
}

/// A bucket, a backup peer, and the directories of the hosts that open a cell of theirs. Commit
/// `n` of the cell writes extent `n`, and its root is `n`.
struct Cluster {
    dir: tempfile::TempDir,
    gated: Arc<Gated>,
    bucket: Arc<ObjectBucket>,
    peer: Arc<Peer>,
    /// The peer's.
    disk: Arc<HostDisk>,
    cell: CellId,
}

impl Cluster {
    async fn new() -> Self {
        Self::recovering(MAX_RECOVERY_BYTES).await
    }

    /// One whose peer holds at most `limit` bytes of a cell.
    async fn recovering(limit: impl Into<RecoveryLimit>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let of = dir.path().to_owned();
        let disk = host_fs::blocking_async(move || HostDisk::of(&of)).await.unwrap();
        Self::kept_on(dir, disk, limit).await
    }

    /// One whose peer has `disk`, and is held to `limit`.
    async fn kept_on(
        dir: tempfile::TempDir,
        disk: Arc<HostDisk>,
        limit: impl Into<RecoveryLimit>,
    ) -> Self {
        let gated = Arc::new(Gated::over(Arc::new(InMemory::new())));
        let bucket = Arc::new(ObjectBucket::new(gated.clone(), "peer-wal"));
        let root = dir.path().join("peer");
        aio::create_dir(&root).await.unwrap();
        let disks = vec![PeerWalDisk { root, host_disk: disk.clone() }];
        let boot_id = bucket_cell::Host::new().boot_id();
        let store = PeerWalStore::open(boot_id, disks, limit).await.unwrap();
        let client = InProcessPeerWalClient::new("peer:1", store);
        let peer = Arc::new(Peer {
            client,
            away: false.into(),
            cut_short: 0.into(),
            garbled: false.into(),
            lost_after: 0.into(),
            empty_for: 0.into(),
            held_check: Mutex::default(),
            peak: Arc::default(),
        });
        Self { dir, gated, bucket, peer, disk, cell: crate::host_cell::new_alone() }
    }

    fn keeping(&self) -> local_cell::upload::Options {
        local_cell::upload::Options {
            peer_wal: Some(self.peer.clone()),
            fsync: Fsync::Wal,
            ..idle()
        }
    }

    /// The cell, opened by a host that has none of it, named `host`.
    async fn opened_by(&self, host: &str) -> Result<ManuallyDrop<OpenCell>, Error> {
        let path = self.dir.path().join(host);
        let of = (1 << 30, Some(self.cell));
        Ok(ManuallyDrop::new(kept_in(path, of, &self.bucket, self.keeping()).await?))
    }

    /// The cell as the first host has it, with commit 1 in the bucket, and commit 2 on that host's
    /// disk alone: made while no peer was to be found and the bucket took no segments, it was
    /// answered to nobody, and who asked gave up. The peer is back since; the bucket isn't.
    async fn with_commit_2_on_its_host_alone(&self) -> ManuallyDrop<OpenCell> {
        let open = self.opened_by("first").await.unwrap();
        write(&open, 1, &pattern(1, BLOCK)).await;
        open.commit(Some(&[1])).await.unwrap();
        self.peer.away.store(true, Relaxed);
        self.gated.no_segments.store(true, Relaxed);
        let answer = timeout(A_WHILE, commit(&open, 2)).await;
        assert!(answer.is_err(), "answered with no peer and no bucket: {answer:?}");
        self.peer.away.store(false, Relaxed);
        open
    }

    /// The cell opened again by the first host's next daemon, from what the last one, killed, left
    /// on its disk.
    async fn restarted(&self, killed: ManuallyDrop<OpenCell>) -> ManuallyDrop<OpenCell> {
        let to = self.dir.path().join("restarted");
        // A copy: the killed daemon's open cell, in this process still, holds the directory's lock.
        host_fs::blocking_async(|| local_cell::pages::shared().write_back_all()).await.unwrap();
        copy_dir(killed.path().to_owned(), to.clone()).await;
        ManuallyDrop::new(reopened(to, self.keeping()).await.unwrap())
    }

    /// Commits on after commit 2, which `open`'s host alone has. No commit is answered until the
    /// bucket has that one, whatever the peer has; then the peer's word is enough again, and a host
    /// that takes the cell finds it all.
    async fn commits_past_commit_2(&self, open: ManuallyDrop<OpenCell>) {
        if let Ok(answer) = timeout(A_WHILE, commit(&open, 3)).await {
            let taken = self.opened_by("taker").await.map(|taken| taken.root());
            panic!(
                "commit 3 answered {answer:?}, commit 2 on its host alone: a taker has {taken:?}"
            );
        }
        self.gated.no_segments.store(false, Relaxed);
        timeout(SOON, open.wait_uploaded()).await.unwrap().unwrap();

        self.gated.no_segments.store(true, Relaxed);
        timeout(SOON, commit(&open, 4)).await.unwrap().unwrap();
        self.a_taker_finds(4).await;
    }

    /// Another host takes the cell, and finds commit `last` its last, and all those before it.
    async fn a_taker_finds(&self, last: u8) {
        let taken = self.opened_by("taker").await.unwrap();
        assert_eq!(taken.root(), Ok(vec![last]));
        for n in 1..=last {
            let mut data = vec![0; BLOCK];
            let extent = ExtentId { cell: self.cell.id, sequence: n.into() };
            taken.read(extent, 0, &mut [VolatileSliceMut::from(&mut data[..])]).await.unwrap();
            assert_eq!(data, pattern(n, BLOCK));
        }
    }

    /// The cell as the first host has it, commit 1 in the bucket, which takes no segments since,
    /// and as many commits after it as the peer answers, up to `ENOUGH`: with the last of them.
    async fn ahead_of_its_bucket(&self) -> (ManuallyDrop<OpenCell>, u8) {
        let open = self.opened_by("first").await.unwrap();
        write(&open, 1, &pattern(1, BLOCK)).await;
        open.commit(Some(&[1])).await.unwrap();
        self.gated.no_segments.store(true, Relaxed);
        let mut last = 1;
        while last < ENOUGH
            && let Ok(answer) = timeout(A_WHILE, commit(&open, last + 1)).await
        {
            answer.unwrap();
            last += 1;
        }
        (open, last)
    }
}

/// Commit `n` of `open`, as its guest's `fsync` asks for it.
async fn commit(open: &OpenCell, n: u8) -> Result<(), Errno> {
    write(open, n.into(), &pattern(n, BLOCK)).await;
    open.commit_ordered(Some(&[n])).await
}

async fn copy_dir(from: PathBuf, to: PathBuf) {
    let mut dirs = vec![(from, to)];
    while let Some((from, to)) = dirs.pop() {
        aio::create_dir(&to).await.unwrap();
        let mut entries = aio::read_dir(&from).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            let to = to.join(entry.file_name());
            if entry.file_type().await.unwrap().is_dir() {
                dirs.push((entry.path(), to));
            } else {
                aio::copy(entry.path(), to).await.unwrap();
            }
        }
    }
}

/// A commit the daemon recovered from its host's disk was never sent to a peer.
#[tokio::test(flavor = "multi_thread")]
async fn no_peer_answers_past_a_commit_recovered_from_the_disk() {
    let cluster = Cluster::new().await;
    let killed = cluster.with_commit_2_on_its_host_alone().await;
    let open = cluster.restarted(killed).await;
    cluster.commits_past_commit_2(open).await;
}

/// A commit whose `fsync` gave up waiting was taken to be sent to a peer, and never was.
#[tokio::test(flavor = "multi_thread")]
async fn no_peer_answers_past_a_commit_given_up_on() {
    let cluster = Cluster::new().await;
    let open = cluster.with_commit_2_on_its_host_alone().await;
    cluster.commits_past_commit_2(open).await;
}

/// A commit waits for the bucket, no peer to be found, and meanwhile `stops` has the cell's
/// uploader stop for good once the bucket takes its segment: what the commit is answered.
async fn waiting_as_the_uploader_stops<T>(
    cluster: &Cluster,
    stops: impl Future<Output = T>,
) -> Result<(), Errno> {
    let open = cluster.opened_by("first").await.unwrap();
    cluster.peer.away.store(true, Relaxed);
    cluster.gated.no_segments.store(true, Relaxed);
    let stops = async {
        // Refused, commit 1's segment is what the commit waits for.
        while cluster.gated.segments_refused.load(Relaxed) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let stopped = stops.await;
        cluster.gated.no_segments.store(false, Relaxed);
        stopped
    };
    let both = futures::future::join(commit(&open, 1), stops);
    timeout(SOON, both).await.expect("the commit waits for good").0
}

/// The uploader finds that another host took the cell.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_waiting_for_the_bucket_fails_as_the_cell_is_taken() {
    let cluster = Cluster::new().await;
    let taken = async { cluster.opened_by("taker").await.unwrap() };
    assert_eq!(waiting_as_the_uploader_stops(&cluster, taken).await, Err(Errno::EROFS));
}

/// The uploader panics, before it acknowledges the segment.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_waiting_for_the_bucket_fails_as_the_uploader_panics() {
    let cluster = Cluster::new().await;
    let panics = async { fail::cfg("upload::turn", "panic").unwrap() };
    assert_eq!(waiting_as_the_uploader_stops(&cluster, panics).await, Err(Errno::EIO));
}

/// A writer lost as it sent its peer a commit in two records leaves the first alone: a commit
/// answered to nobody, which the host that takes the cell drops, and doesn't wait for as it closes.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_the_peer_has_a_part_of_is_dropped_and_not_waited_for() {
    const MIB: usize = 1 << 20;
    let cluster = Cluster::new().await;
    let open = cluster.opened_by("first").await.unwrap();
    write(&open, 1, &pattern(1, BLOCK)).await;
    open.commit(Some(&[1])).await.unwrap();
    // The bucket has neither commit 2, which nearly fills a segment, nor commit 3, which starts in
    // that segment and ends in the next. A commit starting a segment and going on past it would
    // have a first record larger than a peer takes (board 19614).
    cluster.gated.no_segments.store(true, Relaxed);
    let options = crate::host_cell::options();
    let mut sequence = 2;
    for _ in 1..options.segment_size / MIB as u64 {
        write(&open, sequence, &pattern(2, MIB)).await;
        sequence += 1;
    }
    timeout(SOON, open.commit_ordered(Some(&[2]))).await.expect("commit 2 has its peer").unwrap();
    for _ in 0..=options.max_extent / (3 * MIB as u64) {
        write(&open, sequence, &pattern(3, 3 * MIB)).await;
        sequence += 1;
    }
    timeout(SOON, open.commit_ordered(Some(&[3]))).await.expect("commit 3 has its peer").unwrap();
    cluster.peer.cut_short.store(open.local().last_commit().unwrap(), Relaxed);

    let taken = ManuallyDrop::into_inner(cluster.opened_by("taker").await.unwrap());
    assert_eq!(taken.root(), Ok(vec![2]));
    cluster.gated.no_segments.store(false, Relaxed);
    // A task of its own, let go of if it hangs: dropped, the close would wait here in its place.
    let closing = tokio::spawn(taken.close());
    timeout(SOON, closing).await.expect("the close waits for good").unwrap().unwrap();
}

/// Board 19613: a writer goes no further ahead of its bucket than every taker can read off its
/// peer.
#[tokio::test(flavor = "multi_thread")]
async fn a_taker_finds_every_commit_answered_however_far_behind_the_bucket_is() {
    let cluster = Cluster::recovering(LOW).await;
    let (_open, last) = cluster.ahead_of_its_bucket().await;
    cluster.a_taker_finds(last).await;
}

/// A commit the peer has no room for, with no host taking the cell, waits for the bucket, and the
/// commits after it are the peer's again.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_waiting_for_room_goes_on_once_the_bucket_takes_segments() {
    let cluster = Cluster::recovering(LOW).await;
    let (open, last) = cluster.ahead_of_its_bucket().await;
    assert!(last < ENOUGH, "the peer answered {last} commits, past what it may hold");
    // Commit `last + 1` waits still, though its `fsync` gave up; another waits behind it.
    let mut waiting = std::pin::pin!(commit(&open, last + 2));
    let answer = timeout(A_WHILE, &mut waiting).await;
    assert!(answer.is_err(), "answered with no room on the peer and no bucket: {answer:?}");
    cluster.gated.no_segments.store(false, Relaxed);
    timeout(SOON, waiting).await.expect("the commit waits for good").unwrap();

    timeout(SOON, open.wait_uploaded()).await.unwrap().unwrap();
    cluster.gated.no_segments.store(true, Relaxed);
    timeout(SOON, commit(&open, last + 3)).await.expect("the peer has room again").unwrap();
    cluster.a_taker_finds(last + 3).await;
}

/// A peer whose disk is nearly full takes no more of a writer's commits, which wait for the bucket
/// and fail none, and leaves its own cells what they slow down in as their disk fills.
#[tokio::test(flavor = "multi_thread")]
async fn a_writer_waits_for_the_bucket_and_leaves_its_peers_cells_their_headroom() {
    // The peer's alone: the writer's cell is on the filesystem's.
    let disk = HostDisk::in_memory(Default::default);
    disk.govern(2 * LOW, LOW, false);
    let dir = tempfile::tempdir().unwrap();
    let cluster = Cluster::kept_on(dir, disk, MAX_RECOVERY_BYTES).await;
    let (open, last) = cluster.ahead_of_its_bucket().await;
    assert!(1 < last && last < ENOUGH, "the peer answered {last} commits");
    let spare = cluster.disk.spare();
    assert!(spare >= LOW, "{spare} bytes left the peer's own cells, of {LOW}");
    let mut waiting = std::pin::pin!(commit(&open, last + 2));
    let answer = timeout(A_WHILE, &mut waiting).await;
    assert!(answer.is_err(), "answered with no room on the peer and no bucket: {answer:?}");

    cluster.gated.no_segments.store(false, Relaxed);
    timeout(SOON, waiting).await.expect("the commit waits for good").unwrap();
    timeout(SOON, open.wait_uploaded()).await.unwrap().unwrap();
    cluster.a_taker_finds(last + 2).await;
}

/// A host reads off the cell's head which peer backs it, and asks that one only once the writer has
/// had the bucket take it all and let go of the peer: it takes the cell, as nothing is lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_taker_goes_on_if_the_writer_lets_go_of_its_peer_meanwhile() {
    let cluster = Cluster::new().await;
    let open = cluster.opened_by("first").await.unwrap();
    write(&open, 1, &pattern(1, BLOCK)).await;
    open.commit(Some(&[1])).await.unwrap();
    cluster.gated.no_segments.store(true, Relaxed);
    timeout(SOON, commit(&open, 2)).await.unwrap().unwrap();

    let ((asked, is_asked), (go_on, told)) = (oneshot::channel(), oneshot::channel());
    *cluster.peer.held_check.lock().unwrap() = Some((asked, told));
    let letting_go = async {
        is_asked.await.unwrap();
        cluster.gated.no_segments.store(false, Relaxed);
        open.wait_uploaded().await.unwrap();
        open.detach_wal_if_caught_up().await.unwrap();
        go_on.send(()).unwrap();
    };
    let both = async { tokio::join!(cluster.a_taker_finds(2), letting_go) };
    timeout(SOON, both).await.unwrap();
}

/// A commit larger than a peer may hold is the bucket's alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_larger_than_a_taker_reads_goes_to_the_bucket() {
    let cluster = Cluster::recovering(LOW).await;
    let open = cluster.opened_by("first").await.unwrap();
    write(&open, 1, &pattern(1, 2 * LOW as usize)).await;
    timeout(SOON, open.commit_ordered(Some(&[1]))).await.expect("it waits for good").unwrap();
    timeout(SOON, commit(&open, 2)).await.unwrap().unwrap();
    let taken = cluster.opened_by("taker").await.unwrap();
    assert_eq!(taken.root(), Ok(vec![2]));
}

/// A host refused the cell, as its peer can't read what it holds, is told that, and not to
/// wait for a peer that is there.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_taker_is_told_what_the_peer_answered() {
    let cluster = Cluster::new().await;
    let open = cluster.opened_by("first").await.unwrap();
    write(&open, 1, &pattern(1, BLOCK)).await;
    open.commit(Some(&[1])).await.unwrap();
    cluster.gated.no_segments.store(true, Relaxed);
    commit(&open, 2).await.unwrap();
    cluster.peer.garbled.store(true, Relaxed);
    let refused = cluster.opened_by("taker").await.map(|_| ()).unwrap_err();
    assert_eq!(refused.errno(), Some(Errno::EBUSY));
    let said = format!("{refused:?}");
    assert!(said.contains(GARBLED) && !said.contains("come back"), "{said}");
}

/// `len` bytes that no compression makes fewer, those of `seed`.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15 ^ (seed << 32);
    let mut bytes = vec![0; len];
    // A word at a time: an iterator over the bytes took most of a test's time, unoptimized.
    for word in bytes.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        word.copy_from_slice(&state.to_le_bytes()[..word.len()]);
    }
    bytes
}

/// A host takes a cell whose peer has more of it than the host may hold in memory, and more than
/// it could once read off a peer at all: a bucket at storage 14 lets its writer go on past that.
#[tokio::test(flavor = "multi_thread")]
async fn a_takeover_takes_no_more_memory_the_more_its_peer_has() {
    const COMMIT: usize = 4 << 20;
    const COMMITS: u64 = MAX_RECOVERY_BYTES_AT_ONCE / COMMIT as u64 + 8;
    let ratcheted = RecoveryLimit::Of(Arc::new(formats::Ratchet::at(14)));
    let cluster = Cluster::recovering(ratcheted).await;
    let open = cluster.opened_by("first").await.unwrap();
    write(&open, 1, &pattern(1, BLOCK)).await;
    open.commit(Some(&[1])).await.unwrap();
    cluster.gated.no_segments.store(true, Relaxed);
    for n in 2..2 + COMMITS {
        write(&open, n, &noise(n, COMMIT)).await;
        timeout(SOON, open.commit_ordered(Some(&[n as u8]))).await.unwrap().unwrap();
    }
    let held = cluster.disk.wal.get();
    assert!(held > MAX_RECOVERY_BYTES_AT_ONCE, "the peer has but {} MiB", held >> 20);
    let taken = cluster.opened_by("taker").await.unwrap();
    assert_eq!(taken.root(), Ok(vec![1 + COMMITS as u8]));
    let mut data = vec![0; COMMIT];
    for n in 2..2 + COMMITS {
        let extent = ExtentId { cell: cluster.cell.id, sequence: n };
        taken.read(extent, 0, &mut [VolatileSliceMut::from(&mut data[..])]).await.unwrap();
        assert!(data == noise(n, COMMIT), "commit {n} is not what was written");
    }
    // A few copies of a record, on their way from the peer's disk to the taker's.
    let peak = cluster.peer.peak.load(Relaxed);
    assert!(0 < peak && peak < 12 * COMMIT as u64, "{} MiB", peak >> 20);
}

/// The peer's host is lost to the taker as it reads: the taker has none of the cell, and finds it
/// whole once the peer is back.
#[tokio::test(flavor = "multi_thread")]
async fn a_taker_whose_peer_goes_away_midway_finds_all_of_the_cell_later() {
    let cluster = Cluster::new().await;
    let (_open, last) = cluster.ahead_of_its_bucket().await;
    for records in [1, 7, usize::from(last) - 2] {
        cluster.peer.lost_after.store(records, Relaxed);
        let refused = cluster.opened_by("taker").await.map(|_| ()).unwrap_err();
        assert_eq!(refused.errno(), Some(Errno::EBUSY), "after {records} records: {refused:?}");
    }
    cluster.peer.lost_after.store(0, Relaxed);
    cluster.a_taker_finds(last).await;
}

/// The names in the directory of `cell`'s files of `kind` in `dir`, a host's of the cell, but the
/// spare logs it keeps, which hold nothing.
async fn listed(dir: &Path, kind: &str, cell: CellId) -> Vec<OsString> {
    let of = dir.join(kind).join(base32_id::Padded(cell.id).to_string());
    let (mut entries, mut names) = (aio::read_dir(of).await.unwrap(), Vec::new());
    while let Some(entry) = entries.next_entry().await.unwrap() {
        names.push(entry.file_name());
    }
    names.retain(|name| !name.as_encoded_bytes().starts_with(b"spare-"));
    names
}

/// A host whose own log of the cell ends before its peer's, as one it lost and got back would,
/// goes by its peer's; and keeps its own until it has read all of that. The peer must give it all
/// again then, and a takeover that ends before leaves nothing of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_whose_log_is_behind_its_peers_reads_its_peers() {
    let cluster = Cluster::new().await;
    let open = cluster.opened_by("first").await.unwrap();
    write(&open, 1, &pattern(1, BLOCK)).await;
    open.commit(Some(&[1])).await.unwrap();
    cluster.gated.no_segments.store(true, Relaxed);
    for n in 2..=4 {
        commit(&open, n).await.unwrap();
    }
    let behind = cluster.dir.path().join("behind");
    host_fs::blocking_async(|| local_cell::pages::shared().write_back_all()).await.unwrap();
    copy_dir(open.path().to_owned(), behind.clone()).await;
    // Large enough for a file of its own.
    write(&open, 5, &pattern(5, 4 << 20)).await;
    open.commit_ordered(Some(&[5])).await.unwrap();
    assert_ne!(listed(open.path(), "extents", cluster.cell).await, [""; 0]);
    for n in 6..=9 {
        commit(&open, n).await.unwrap();
    }
    cluster.peer.lost_after.store(3, Relaxed);
    let refused = reopened(behind.clone(), cluster.keeping()).await.map(|_| ()).unwrap_err();
    assert_eq!(refused.errno(), Some(Errno::EBUSY), "{refused:?}");
    assert_ne!(listed(&behind, "logs", cluster.cell).await, [""; 0], "its own log is gone");

    cluster.peer.lost_after.store(0, Relaxed);
    cluster.peer.empty_for.store(2, Relaxed);
    let taken = reopened(behind.clone(), cluster.keeping()).await.map(|open| open.root());
    assert!(taken.is_err(), "taken at {taken:?}, commit 9 seen on its peer");

    // As a crash left it of a takeover before.
    let extents = behind.join("extents").join(base32_id::Padded(cluster.cell.id).to_string());
    aio::write(extents.join(base32_id::Padded(900).to_string()), b"stopped").await.unwrap();
    cluster.peer.lost_after.store(7, Relaxed);
    reopened(behind.clone(), cluster.keeping()).await.map(|_| ()).unwrap_err();
    for kind in ["logs", "open-segments", "extents"] {
        assert_eq!(listed(&behind, kind, cluster.cell).await, [""; 0], "{kind}");
    }

    cluster.peer.lost_after.store(0, Relaxed);
    let found = ManuallyDrop::new(reopened(behind, cluster.keeping()).await.unwrap());
    assert_eq!(found.root(), Ok(vec![9]));
}
