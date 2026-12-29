// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! TASK-685.3: under madsim, a wait on another task's work fails at once, naming itself
//! (`local_cell::blocks!`), rather than stopping the simulation's one thread for good. Built with
//! `RUSTFLAGS="--cfg madsim"`.
//!
//! And a cell's framings on a disk in trouble while commits wait for a flush (board 19668): they are
//! tried for as long as those commits aren't local, and what waits for one is told so.

#![cfg(madsim)]

use extent_device::ExtentId;
use local_cell::{CellId, Description, Host, HostDir, LocalCell, Options};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const CELL: CellId = CellId { tenant: 0, id: 7 };

/// Of segments that fill soon.
const OPTIONS: Options = Options {
    max_extent: 48 << 10,
    segment_size: 16 << 10,
    segment_age: Duration::from_secs(3600),
    large_extent: 24 << 10,
    open_files: 3,
    held_most: 8 << 10,
};

/// An extent that fills a segment, which its commit then closes.
const FILLING: usize = 16 << 10;

/// One that doesn't.
const SMALL: usize = 4 << 10;

/// Longer than a cell tries a framing that its disk refuses before what waits for it is told.
const PATIENCE: Duration = Duration::from_secs(5);

/// Longer than until its next try, before which a wait is told what the last met.
const PAST_A_TRY: Duration = Duration::from_secs(1);

/// A cell on a host whose disk fails as its test says, with no daemon to flush it.
struct Cell {
    cell: Arc<LocalCell<HostDir>>,
    node: madsim::task::NodeId,
    dir: PathBuf,
    written: u64,
    /// Which its cell is on.
    _host: Arc<Host>,
}

impl Cell {
    fn new(node: madsim::task::NodeId) -> Self {
        let dir = Path::new("/disk/cell").to_owned();
        let host = Host::new();
        let cell = host_fs::may_block(|| {
            host_fs::create_dir_all(&dir).unwrap();
            let description = Description { cell: CELL, block_size: 4096, capacity: 64 << 20 };
            LocalCell::create(HostDir::new_on(&host, &dir).unwrap(), description, OPTIONS).unwrap()
        });
        Self { cell: Arc::new(cell), node, dir, written: 0, _host: host }
    }

    /// Writes `extents` more of `len` bytes each, and commits them, not local yet.
    async fn commit(&mut self, extents: u64, len: usize) {
        for sequence in self.written..self.written + extents {
            let extent = ExtentId { cell: CELL.id, sequence };
            self.cell.write(extent, 0, &vec![sequence as u8; len]).await.unwrap();
        }
        self.written += extents;
        self.cell.commit_ordered(None).await.unwrap();
        assert!(self.cell.flush_pending());
    }

    /// Closes the open segment, its framing to go on behind, begun as its test next waits.
    async fn close_segment(&self) {
        let mut closing = std::pin::pin!(self.cell.close_now());
        assert!(futures::poll!(closing.as_mut()).is_pending());
        assert_eq!(self.cell.framing().len(), 1);
    }

    fn disk_fails_at(&self, name: &str, errno: i32) {
        host_fs::faults::fail_disk(self.node, &self.dir.join(name), errno);
    }

    fn disk_recovers_at(&self, name: &str) {
        host_fs::faults::revive_disk(self.node, &self.dir.join(name));
    }
}

/// Runs `test` on a simulated host.
fn on_a_host<F: std::future::Future<Output = ()> + Send + 'static>(
    test: impl FnOnce(madsim::task::NodeId) -> F,
) {
    let runtime = madsim::runtime::Runtime::new();
    let host = runtime.create_node().name("host");
    let host = host.ip(std::net::Ipv4Addr::new(10, 0, 0, 1).into()).build();
    runtime.block_on(host.spawn(test(host.id()))).unwrap();
}

async fn promptly<T>(wait: impl std::future::Future<Output = T>) -> T {
    madsim::time::timeout(PATIENCE, wait).await.expect("it waits for good")
}

fn refused(error: &anyhow::Error, errno: i32) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .any(|error| error.raw_os_error() == Some(errno))
}

/// A commit closes more segments than may wait to be made durable: the framer waits for what makes
/// them durable, a task of the same simulated host's.
#[test]
fn a_commit_of_many_segments_is_framed() {
    on_a_host(async |node| {
        let mut cell = Cell::new(node);
        cell.commit(40, FILLING).await;
        assert!(cell.cell.framing().len() > 4, "{:?}", cell.cell.framing());
        promptly(cell.cell.wait_framed()).await.unwrap();
        cell.cell.close().await.unwrap();
    });
}

/// The uploader's wait for a segment whose framed file the disk refuses, a commit after it not local
/// yet: it is told, and its next finds the segment, once the disk takes it.
#[test]
fn a_wait_for_a_framing_refused_for_long_says_so() {
    on_a_host(async |node| {
        let mut cell = Cell::new(node);
        cell.commit(1, SMALL).await;
        cell.cell.flush().await.unwrap();
        cell.disk_fails_at("segments", libc::EIO);
        cell.close_segment().await;
        cell.commit(1, SMALL).await;
        let error = promptly(cell.cell.closed(1)).await.err().expect("the segment is framed");
        assert!(refused(&error, libc::EIO), "{error:#}");
        cell.disk_recovers_at("segments");
        madsim::time::sleep(PAST_A_TRY).await;
        assert_eq!(promptly(cell.cell.closed(1)).await.unwrap().len(), 1);
        cell.cell.close().await.unwrap();
    });
}

/// The same with every commit local, of a disk full or failing: what waits may be what keeps a disk
/// full, as the flusher of a cell to be deleted is, which its connection's end waits for. The cell
/// goes on once the disk does: it doesn't fail for it, however long that took, as a daemon's queue
/// may have answered for commits the cell has yet to take (board 19855).
#[test]
fn a_cell_outlasts_a_disk_that_refuses_its_framings() {
    for errno in [libc::ENOSPC, libc::EIO] {
        on_a_host(async move |node| {
            let mut cell = Cell::new(node);
            cell.commit(1, SMALL).await;
            cell.cell.flush().await.unwrap();
            cell.disk_fails_at("segments", errno);
            cell.close_segment().await;
            let error = promptly(cell.cell.closed(1)).await.err().expect("the segment is framed");
            assert!(refused(&error, errno), "{error:#}");
            madsim::time::sleep(PATIENCE).await;
            cell.disk_recovers_at("segments");
            madsim::time::sleep(PAST_A_TRY).await;
            assert_eq!(promptly(cell.cell.closed(1)).await.unwrap().len(), 1);
            cell.commit(1, SMALL).await;
            cell.cell.close().await.unwrap();
        });
    }
}

/// Segments framed that the disk refuses to make durable, as many as may wait for that, so that the
/// framer waits too: what waits for them, as a flush does before it checkpoints, is told, rather than
/// keep the next flush waiting, which alone would make the commit after them local.
#[test]
fn a_wait_for_framed_segments_never_made_durable_says_so() {
    on_a_host(async |node| {
        let mut cell = Cell::new(node);
        cell.commit(1, SMALL).await;
        // Where the segment's framed file goes once durable.
        let first = PathBuf::from("segments")
            .join(base32_id::Padded(CELL.id).to_string())
            .join(base32_id::Padded(0).to_string());
        cell.disk_fails_at(first.to_str().unwrap(), libc::EIO);
        cell.close_segment().await;
        cell.commit(40, FILLING).await;
        assert!(cell.cell.framing().len() > 4, "{:?}", cell.cell.framing());
        let error = promptly(cell.cell.wait_framed()).await.expect_err("they are durable");
        assert!(refused(&error, libc::EIO), "{error:#}");
        assert!(cell.cell.flush_pending());
        cell.disk_recovers_at(first.to_str().unwrap());
        madsim::time::sleep(PAST_A_TRY).await;
        cell.cell.flush().await.unwrap();
        promptly(cell.cell.wait_framed()).await.unwrap();
        cell.cell.close().await.unwrap();
    });
}

/// A directory of a cell's removed while its disk fails now and then, again and again, as whoever
/// removes one tries, then by a host that loses power: whatever still reads as a cell is whole. A
/// removal's first step may have landed and its sync failed, and the next must not take it as done.
#[test]
fn a_directory_removed_in_part_reads_as_no_cell() {
    type Removal = fn(&Host, &Path) -> bool;
    let removals: [Removal; 3] = [
        |host, dir| local_cell::remove_left_dir_on(host, dir).is_ok(),
        |host, dir| local_cell::remove_cell_dir_on(host, dir).is_ok(),
        |host, dir| local_cell::remove_unmade_local_only_force_on(host, dir).is_ok(),
    ];
    let whole = || -> Vec<PathBuf> {
        let dir = Path::new("/disk/cell");
        ["store", "wal-start", "segments/1", "segments/2", "logs/3"].map(|f| dir.join(f)).into()
    };
    let there = |path: &PathBuf| host_fs::exists(path).unwrap();
    let (mut tried_again, mut brought_back) = (0, 0);
    for seed in 0..900 {
        let config = madsim::Config::default();
        let runtime = madsim::runtime::Runtime::with_seed_and_config(seed, config);
        let node = runtime.create_node().name("host").build();
        let removal = removals[seed as usize % removals.len()];
        let unmade = seed % 3 == 2;
        let tries = node.spawn(async move {
            host_fs::may_block(|| {
                let dir = Path::new("/disk/cell");
                for sub in ["segments", "logs"] {
                    host_fs::create_dir_all(dir.join(sub)).unwrap();
                }
                let marker = unmade.then(|| dir.join("unmade"));
                for path in whole().into_iter().chain(marker) {
                    host_fs::write(&path, b"held").unwrap();
                    host_fs::File::open(&path).unwrap().sync_all().unwrap();
                }
                for synced in ["/disk/cell/segments", "/disk/cell/logs", "/disk/cell", "/disk", "/"]
                {
                    host_fs::sync_dir(synced).unwrap();
                }
                let host = Host::new();
                host_fs::faults::set(host_fs::faults::Odds { fail: 0.3, reads: 0.0 });
                let tries = 1 + madsim::rand::random::<u64>() % 4;
                let gone = (1..=tries).find(|_| removal(&host, dir));
                host_fs::faults::set(host_fs::faults::Odds::NONE);
                (gone.unwrap_or(tries), whole().into_iter().filter(there).count())
            })
        });
        let (tries, before) = runtime.block_on(tries).unwrap();
        tried_again += (tries > 1) as u64;
        // Its disk as a power loss leaves it: madsim's own restart leaves it as it was.
        let id = node.id();
        runtime.block_on(async move { node_local::restart(id).await });
        let node = runtime.handle().get_node(node.id()).expect("the host, started again");
        let left = node.spawn(async move {
            host_fs::may_block(|| {
                let dir = Path::new("/disk/cell");
                let reads = there(&dir.join("store")) && !there(&dir.join("unmade"));
                let (held, gone): (Vec<_>, Vec<_>) = whole().into_iter().partition(there);
                // An unmade one says it is until the last of it goes.
                let broken = reads && (unmade || !gone.is_empty());
                (held.len(), broken.then_some(gone))
            })
        });
        let (after, broken) = runtime.block_on(left).unwrap();
        brought_back += (after > before) as u64;
        assert_eq!(broken, None, "seed {seed}: what is gone of what reads as a cell");
    }
    assert!(tried_again > 100, "{tried_again} removals were tried again");
    assert!(brought_back > 100, "{brought_back} power losses brought files back");
}

/// What tries of a client's wasted, the disk refusing them, is taken back by a commit without a root:
/// the cell is not at rest then, no version to be made of it, whose forks would hold for good extents
/// that no root names, until its client's next commit sets one.
#[test]
fn a_cell_is_not_at_rest_until_a_root_names_what_it_holds() {
    on_a_host(async |node| {
        let cell = Cell::new(node).cell;
        cell.commit(Some(b"before")).await.unwrap();
        let commits = cell.last_commit().unwrap();
        while cell.last_commit().unwrap() == commits {
            cell.write(ExtentId { cell: CELL.id, sequence: 0 }, 0, &[1; FILLING]).await.unwrap();
            cell.take_back_waste().await.unwrap();
        }
        assert_eq!((cell.root().unwrap(), cell.at_rest().unwrap()), (b"before".to_vec(), false));
        cell.commit_ordered(None).await.unwrap();
        assert!(!cell.at_rest().unwrap());
        cell.commit(Some(b"after")).await.unwrap();
        assert!(cell.at_rest().unwrap());
        cell.close().await.unwrap();
    });
}

/// The bucket runtime's `block_on`, which the daemon's paths are rid of step by step (doc-24).
#[test]
#[should_panic(expected = "would block the simulation's one thread: upload::block_on")]
fn blocking_on_the_bucket_runtime_fails_in_the_simulation() {
    let _ = local_cell::upload::block_on(std::future::ready(()));
}

/// An unaligned direct write whose trailing `set_len` fails transiently leaves `i_size` padded to a
/// 4 KiB block boundary on disk: `size()` must keep reporting the true logical length, and the next
/// retry (`write_at`, aligned `write_at`, `aio::write_at`, or `sync`) must finish truncating the
/// padding instead of preserving it forever.
#[test]
fn a_failed_direct_set_len_retries_truncation_and_hides_padding() {
    use local_cell::{Dir as _, File as _};

    const LOGICAL: usize = 16_697;
    const PADDED: u64 = 20_480;
    let payload: Vec<u8> = (0..LOGICAL).map(|i| (i % 251) as u8).collect();

    let runtime = madsim::runtime::Runtime::with_seed_and_config(1, madsim::Config::default());
    let host = runtime.create_node().name("host").build();
    let payload_for_node = payload.clone();
    runtime
        .block_on(host.spawn(async move {
            let dir_path = Path::new("/disk/direct");
            let host_ctx = Host::new();
            let dir = host_fs::may_block(|| {
                host_fs::create_dir_all(dir_path).unwrap();
                HostDir::new_on(&host_ctx, dir_path).unwrap()
            });

            // Helper: repeatedly write `payload_for_node` to a fresh `HostFile` under transient disk
            // faults until `write_all_at` succeeds and the trailing `set_len(LOGICAL)` fails.
            let trigger_set_len_failure = |prefix: &str| {
                host_fs::may_block(|| {
                    for attempt in 0..200 {
                        let name = format!("{prefix}-{attempt}");
                        host_fs::faults::set(host_fs::faults::Odds::NONE);
                        let file = dir.create(&name, true).unwrap();
                        host_fs::faults::set(host_fs::faults::Odds { fail: 0.5, reads: 0.0 });
                        let res = file.write_at(&payload_for_node, 0);
                        let wb = if res.is_ok() { file.write_back(0, PADDED) } else { res };
                        host_fs::faults::set(host_fs::faults::Odds::NONE);
                        if wb.is_err() && file.host_file().metadata().unwrap().len() == PADDED {
                            return file;
                        }
                    }
                    panic!("never hit a direct write_at trailing set_len failure for {prefix}");
                })
            };

            // 1. Retrying the unaligned write finishes truncation; size() never exposes PADDED.
            let f1 = trigger_set_len_failure("unaligned");
            host_fs::may_block(|| {
                assert_eq!(f1.host_file().metadata().unwrap().len(), PADDED);
                assert_eq!(f1.size().unwrap(), LOGICAL as u64);
                f1.write_back(0, PADDED).unwrap();
                assert_eq!(f1.host_file().metadata().unwrap().len(), LOGICAL as u64);
                assert_eq!(f1.size().unwrap(), LOGICAL as u64);
                let mut got = vec![0u8; LOGICAL];
                f1.read_at(&mut got, 0).unwrap();
                assert_eq!(got, payload_for_node);
            });

            // 2. Direct DiskFile::sync() without another write still flushes pending truncation.
            let f2 = trigger_set_len_failure("sync");
            host_fs::may_block(|| {
                assert_eq!(f2.host_file().metadata().unwrap().len(), PADDED);
                assert_eq!(f2.size().unwrap(), LOGICAL as u64);
                f2.under().under().sync().unwrap();
                assert_eq!(f2.host_file().metadata().unwrap().len(), LOGICAL as u64);
                assert_eq!(f2.size().unwrap(), LOGICAL as u64);
            });

            // 3. A subsequent block-aligned direct write below the logical end still trims PADDED.
            let f3 = trigger_set_len_failure("aligned");
            host_fs::may_block(|| {
                assert_eq!(f3.host_file().metadata().unwrap().len(), PADDED);
                f3.under().under().write_at(&payload_for_node[..4096], 0).unwrap();
                assert_eq!(f3.host_file().metadata().unwrap().len(), LOGICAL as u64);
                assert_eq!(f3.size().unwrap(), LOGICAL as u64);
            });

            // 3b. A block-aligned direct write reaching/extending past pending EOF clears
            // pending_len immediately without calling metadata(), so a later sync() preserves
            // the newly written bytes instead of truncating back to LOGICAL.
            let f3_ext = trigger_set_len_failure("aligned-extend");
            let tail_block = vec![0xABu8; 4096];
            host_fs::may_block(|| {
                assert_eq!(f3_ext.host_file().metadata().unwrap().len(), PADDED);
            });
            host_fs::faults::set_latency(host_fs::faults::Latency {
                meta_us: (100_000, 100_000),
                ..host_fs::faults::Latency::NONE
            });
            let before = madsim::time::Instant::now();
            host_fs::blocking_async(|| f3_ext.under().under().write_at(&tail_block, 16_384))
                .await
                .unwrap();
            let elapsed = before.elapsed();
            host_fs::faults::set_latency(host_fs::faults::Latency::NONE);
            assert_eq!(
                elapsed,
                Duration::ZERO,
                "aligned write extending past pending_len must not call File::metadata()"
            );
            host_fs::may_block(|| {
                assert_eq!(f3_ext.size().unwrap(), PADDED);
                f3_ext.under().under().sync().unwrap();
                assert_eq!(f3_ext.host_file().metadata().unwrap().len(), PADDED);
                let mut got = vec![0u8; 4096];
                f3_ext.under().under().read_at(&mut got, 16_384).unwrap();
                assert_eq!(got, tail_block);
            });

            // 4. Async `direct::aio::write_at` mirrors the same pending truncation retry.
            let mut aio_hit = false;
            for attempt in 0..200 {
                let path = dir_path.join(format!("aio-{attempt}"));
                host_fs::faults::set(host_fs::faults::Odds::NONE);
                let file = host_fs::aio::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&path)
                    .await
                    .unwrap();
                let mut tail = bucket_cell::direct::Tail::default();
                host_fs::faults::set(host_fs::faults::Odds { fail: 0.5, reads: 0.0 });
                let res =
                    bucket_cell::direct::aio::write_at(&file, &mut tail, &payload_for_node, 0)
                        .await;
                host_fs::faults::set(host_fs::faults::Odds::NONE);
                if res.is_err() && file.metadata().await.unwrap().len() == PADDED {
                    assert_eq!(tail.logical_len(PADDED), LOGICAL as u64);
                    bucket_cell::direct::aio::write_at(&file, &mut tail, &payload_for_node, 0)
                        .await
                        .unwrap();
                    assert_eq!(file.metadata().await.unwrap().len(), LOGICAL as u64);
                    aio_hit = true;
                    break;
                }
            }
            assert!(aio_hit, "never hit a direct::aio::write_at trailing set_len failure");
        }))
        .unwrap();
}
