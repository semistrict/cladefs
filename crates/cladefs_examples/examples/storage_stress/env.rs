// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Storage-stack test environment: sets up `Host`, `ObjectBucket`, optional `Cache` (part cache),
//! optional `PeerWal`, `OpenCell`, `CountingDevice`, `BlockDevice`, and `Collector`.

use crate::storage_stress::config::{BLOCK_SIZE, Config, FsyncMode};
use crate::storage_stress::metrics::{
    BucketInventory, CountingDevice, DeviceCounters, GcReport, S3Delta, ratio,
};
use anyhow::{Context as _, Result, anyhow, ensure};
use block_device::BlockDevice;
use bucket_cell::bucket::{Bucket as _, DELETE_BATCH};
use bucket_cell::cache::Cache;
use bucket_cell::collector::Collector;
use bucket_cell::object_bucket::{ObjectBucket, Stats as BucketStats};
use cladefs_core::host_cell::Opened;
use cladefs_core::{Host, OpenCell, Opening};
use cladefs_fs::OpenCellDevice;
use extent_device::DeviceHolder;
use local_cell::peer_wal::{
    InProcessPeerWalClient, MAX_RECOVERY_BYTES, PeerWalClient, PeerWalDisk, PeerWalStore,
};
use local_cell::{CellId, Description, HeldParts, HostDir, LocalCell, Options as LocalOptions};
use object_store::ObjectStore;
use object_store::memory::InMemory;
use object_store::throttle::{ThrottleConfig, ThrottledStore};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub const TENANT: u64 = 1;

// Process-wide unique run counter to prevent prefix collisions on persistent --bucket-url runs.
static RUN_NONCE: AtomicU64 = AtomicU64::new(1);

fn unique_run_tag(base_tag: &str) -> String {
    let millis = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    // Monotonic nonce unique within this process.
    let nonce = RUN_NONCE.fetch_add(1, Ordering::Relaxed);
    format!("{base_tag}-{millis}-{}-{nonce}", std::process::id())
}

pub struct OpenedDiskCell {
    pub cell_id: CellId,
    pub cell_dir: PathBuf,
    pub open_cell: Arc<OpenCell>,
    pub blocks: Arc<BlockDevice>,
    pub counters: DeviceCounters,
}

pub struct StressEnv {
    pub host: Arc<Host>,
    pub bucket: Arc<ObjectBucket>,
    bucket_label: String,
    persistent_bucket: bool,
    file_bucket_dir: Option<PathBuf>,
    keep_bucket: bool,
    upload: local_cell::upload::Runtime,
    cache: Option<Arc<Cache>>,
    peer_wal: Option<Arc<dyn PeerWalClient>>,
    held: Arc<HeldParts>,
    root_dir: PathBuf,
    _tempdir: Option<tempfile::TempDir>,
}

impl StressEnv {
    pub fn new(cfg: &Config, run_tag: &str) -> Result<Self> {
        let host = Host::new();
        let rt = local_cell::upload::bucket_runtime_on(host.local())?;

        let (root_dir, tempdir) = match &cfg.dir {
            Some(base) => {
                std::fs::create_dir_all(base)?;
                let td = tempfile::tempdir_in(base)?;
                (td.path().to_path_buf(), Some(td))
            }
            None => {
                let td = match std::env::var_os("CLADEFS_BENCH_DIR") {
                    Some(dir) => tempfile::tempdir_in(dir)?,
                    None => tempfile::tempdir()?,
                };
                (td.path().to_path_buf(), Some(td))
            }
        };

        let unique_tag = unique_run_tag(run_tag);
        let (bucket, bucket_label, persistent_bucket, file_bucket_dir) = match &cfg.bucket_url {
            Some(url) => {
                let trimmed = url.trim_end_matches('/');
                let scoped = format!("{trimmed}/{unique_tag}");
                let file_dir = scoped.strip_prefix("file://").map(PathBuf::from);
                let b = ObjectBucket::from_url(&scoped)
                    .map_err(|e| anyhow!("opening bucket {scoped}: {e}"))?;
                (Arc::new(b), scoped, true, file_dir)
            }
            None => {
                let mem = Arc::new(InMemory::new());
                let rtt = cfg.s3_rtt();
                let objects: Arc<dyn ObjectStore> = if rtt.is_zero() {
                    mem
                } else {
                    Arc::new(ThrottledStore::new(
                        mem,
                        ThrottleConfig {
                            wait_put_per_call: rtt,
                            wait_get_per_call: rtt,
                            wait_list_per_call: rtt,
                            wait_delete_per_call: rtt,
                            ..ThrottleConfig::default()
                        },
                    ))
                };
                (
                    Arc::new(ObjectBucket::new(objects, "")),
                    format!("memory:///{unique_tag}"),
                    false,
                    None,
                )
            }
        };

        let kms_dir = root_dir.join("kms");
        let local_kms = extent_keys::kms::LocalKms::open(&kms_dir)
            .with_context(|| format!("opening LocalKms at {}", kms_dir.display()))?;
        local_kms.create(TENANT).context("creating tenant key in LocalKms")?;
        cladefs_core::bucket::set_kms_on(&host, Arc::new(local_kms))
            .map_err(|e| anyhow!("setting host KMS: {e}"))?;
        let upload = cladefs_core::bucket::runtime_on(&host)?;

        let cache = if cfg.part_cache_size > 0 {
            let cache_dir = root_dir.join("part-cache");
            std::fs::create_dir_all(&cache_dir)?;
            let c =
                rt.block_on(Cache::open_on(host.bucket_host(), &cache_dir, cfg.part_cache_size))?;
            Some(Arc::new(c))
        } else {
            None
        };

        let peer_wal = if cfg.fsync == FsyncMode::Wal {
            let wal_dir = root_dir.join("peer-wal");
            std::fs::create_dir_all(&wal_dir)?;
            let host_disk = bucket_cell::host_disk::HostDisk::of(&wal_dir)?;
            let store = rt.block_on(PeerWalStore::open(
                vec![PeerWalDisk { root: wal_dir, host_disk }],
                MAX_RECOVERY_BYTES,
            ))?;
            let client: Arc<dyn PeerWalClient> =
                InProcessPeerWalClient::new("in-process:stress", store);
            Some(client)
        } else {
            None
        };

        Ok(Self {
            host,
            bucket,
            bucket_label,
            persistent_bucket,
            file_bucket_dir,
            keep_bucket: cfg.keep_bucket,
            upload,
            cache,
            peer_wal,
            held: HeldParts::new(),
            root_dir,
            _tempdir: tempdir,
        })
    }

    pub fn bucket_label(&self) -> &str {
        &self.bucket_label
    }

    /// Removes every object created under this run's scoped persistent bucket prefix (and for
    /// `file://` buckets, removes the run-owned subdirectory including `.lock` files).
    /// No-op for in-memory buckets or when `--keep-bucket` was requested.
    pub fn cleanup_bucket(&self) -> Result<()> {
        if !self.persistent_bucket || self.keep_bucket {
            return Ok(());
        }
        let rt = local_cell::upload::bucket_runtime_on(self.host.local())?;
        rt.block_on(async {
            let metas = self
                .bucket
                .list("")
                .await
                .map_err(|e| anyhow!("listing {} for cleanup: {e}", self.bucket_label))?;
            let keys: Vec<String> = metas.into_iter().map(|m| m.key).collect();
            for chunk in keys.chunks(DELETE_BATCH) {
                let refs: Vec<&str> = chunk.iter().map(String::as_str).collect();
                self.bucket
                    .delete_batch(&refs)
                    .await
                    .map_err(|e| anyhow!("deleting batch under {}: {e}", self.bucket_label))?;
            }
            Result::<()>::Ok(())
        })?;
        if let Some(dir) = &self.file_bucket_dir {
            match std::fs::remove_dir_all(dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("removing file:// run directory {}", dir.display())
                    });
                }
            }
        }
        Ok(())
    }

    pub fn sum_upload_metrics(hosts: &[&Host]) -> local_cell::UploadHostStats {
        let mut total = local_cell::UploadHostStats::default();
        for host in hosts {
            let m = host.local().upload_metrics();
            total.lag_wait_ns += m.lag_wait_ns;
            for (dst, src) in
                total.framing_duration_buckets.iter_mut().zip(m.framing_duration_buckets)
            {
                *dst += src;
            }
            total.framing_duration_count += m.framing_duration_count;
            total.framing_duration_ns += m.framing_duration_ns;
            total.framings_in_place += m.framings_in_place;
            total.framings_copy += m.framings_copy;
            total.framing_bytes_in_place += m.framing_bytes_in_place;
            total.framing_bytes_copy += m.framing_bytes_copy;
            total.sealed_extents_new += m.sealed_extents_new;
            total.sealed_extents_copied += m.sealed_extents_copied;
            total.sealed_bytes_new += m.sealed_bytes_new;
            total.sealed_bytes_copied += m.sealed_bytes_copied;
            total.cleanup_rounds += m.cleanup_rounds;
            total.cleanup_deleted_objects += m.cleanup_deleted_objects;
            total.cleanup_list_errors += m.cleanup_list_errors;
            total.cleanup_unrecognized_refs += m.cleanup_unrecognized_refs;
            total.cleanup_origin_errors += m.cleanup_origin_errors;
            total.cleanup_delete_errors += m.cleanup_delete_errors;
        }
        total
    }

    pub fn bucket_stats(&self) -> BucketStats {
        self.bucket.stats()
    }

    fn upload_options(&self, cfg: &Config) -> local_cell::upload::Options {
        let fsync = match cfg.fsync {
            FsyncMode::Ordered => bucket_cell::layout::Fsync::Ordered,
            FsyncMode::Wal => bucket_cell::layout::Fsync::Wal,
        };
        let fetching = Some(cladefs_core::bucket::fetching_on(&self.host));
        local_cell::upload::Options {
            interval: cfg.upload_interval(),
            ack_coalesce: cfg.ack_coalesce(),
            upload_closed: cfg.upload_closed,
            checkpoint_every: cfg.checkpoint_every,
            relocate: cfg.relocate,
            inline_cleanup: cfg.inline_cleanup,
            held: Some(Arc::clone(&self.held)),
            cache: self.cache.clone(),
            fetching,
            peer_wal: self.peer_wal.clone(),
            fsync,
            ..Default::default()
        }
    }

    fn local_options(cfg: &Config) -> LocalOptions {
        LocalOptions {
            segment_size: cfg.segment_size,
            large_extent: cfg.large_extent,
            ..LocalOptions::default()
        }
    }

    /// Creates a brand-new disk cell in the bucket + local directory, opens `BlockDevice` with
    /// production `F_DISK` geometry (`max_extent_blocks`, `sparse_denom`, capacity headroom), and
    /// initializes it to `cfg.disk_size`.
    pub fn create_disk_cell(&self, cfg: &Config, id: u64, subdir: &str) -> Result<OpenedDiskCell> {
        let cell_id = CellId { tenant: TENANT, id };
        let cell_dir = self.root_dir.join(subdir);
        let cell_capacity =
            cladefs_core::memory::disk_cell_capacity(cfg.disk_size).max(cfg.disk_size);
        let description =
            Description { block_size: BLOCK_SIZE as u32, capacity: cell_capacity, cell: cell_id };
        let kind = bucket_cell::cell::Kind::Disk;
        let uploading = self.upload_options(cfg);
        let local_opts = Self::local_options(cfg);
        let rt = local_cell::upload::bucket_runtime_on(self.host.local())?;

        let open_cell = rt.block_on(async {
            let created = bucket_cell::lifecycle::create(&*self.bucket, cell_id, id).await?;
            ensure!(
                created,
                "cell {cell_id} already exists under bucket prefix {}",
                self.bucket_label
            );
            let dir_for_make = cell_dir.clone();
            let bucket_label = self.bucket_label.clone();
            let local_host = Arc::clone(self.host.local());
            let recovering = host_fs::blocking_async(move || {
                std::fs::create_dir_all(&dir_for_make)?;
                let dir = HostDir::new_on(&local_host, &dir_for_make)?;
                LocalCell::make(&dir, description, Some(&bucket_label), Some(kind))?;
                LocalCell::recover_unmade(dir)
            })
            .await?;

            let (local, uploader) = local_cell::upload::open(
                recovering,
                local_opts,
                Arc::clone(&self.bucket),
                (id, uploading.clone()),
                &self.upload,
            )
            .await?;
            let local_made = Arc::clone(&local);
            host_fs::blocking_async(move || local_made.made()).await?;

            let opened = Opened {
                local,
                bucket: Arc::clone(&self.bucket),
                uploader,
                owned_bucket_child: false,
                created_dir_inode: None,
                holder: id,
                token: 1,
            };
            let arena = cladefs_core::pages::Arena::new_on(&self.host)?;
            let opening = Opening::keeping_on(
                Arc::clone(&self.host),
                uploading,
                cladefs_core::ArenaChoice::Tenant(arena),
            )
            .for_host();
            OpenCell::new(&cell_dir, opened, opening).await.map_err(anyhow::Error::from)
        })?;

        let open_cell = Arc::new(open_cell);
        let (counting, counters) =
            CountingDevice::new(OpenCellDevice::new_cached(Arc::clone(&open_cell), None)?);
        let blocks = BlockDevice::open(
            DeviceHolder::new(counting),
            block_device::Options { max_extent_blocks: cfg.max_extent_blocks },
        )?;
        blocks.set_sparse_denom(cfg.sparse_denom);
        blocks.resize(cfg.disk_size)?;
        blocks.flush()?;

        Ok(OpenedDiskCell { cell_id, cell_dir, open_cell, blocks, counters })
    }

    /// Opens an existing bucket-backed cell into a brand-new empty local directory (and fresh
    /// `Host`, so extent cache & local page cache are completely cold!).
    pub fn reopen_cold_disk_cell(
        &self,
        cfg: &Config,
        cell_id: CellId,
        subdir: &str,
        holder: u64,
        with_part_cache: bool,
    ) -> Result<(Arc<Host>, OpenedDiskCell)> {
        let cold_host = Host::new();
        let rt = local_cell::upload::bucket_runtime_on(cold_host.local())?;
        let kms_dir = self.root_dir.join("kms");
        let local_kms = extent_keys::kms::LocalKms::open(&kms_dir)?;
        cladefs_core::bucket::set_kms_on(&cold_host, Arc::new(local_kms))
            .map_err(|e| anyhow!("setting cold host KMS: {e}"))?;
        let upload = cladefs_core::bucket::runtime_on(&cold_host)?;

        let cold_cache = if with_part_cache && cfg.part_cache_size > 0 {
            let cache_dir = self.root_dir.join(format!("{subdir}-cache"));
            std::fs::create_dir_all(&cache_dir)?;
            Some(Arc::new(rt.block_on(Cache::open_on(
                cold_host.bucket_host(),
                &cache_dir,
                cfg.part_cache_size,
            ))?))
        } else {
            None
        };

        let cell_dir = self.root_dir.join(subdir);
        let cell_capacity =
            cladefs_core::memory::disk_cell_capacity(cfg.disk_size).max(cfg.disk_size);
        let description =
            Description { block_size: BLOCK_SIZE as u32, capacity: cell_capacity, cell: cell_id };
        let kind = bucket_cell::cell::Kind::Disk;
        let fsync = match cfg.fsync {
            FsyncMode::Ordered => bucket_cell::layout::Fsync::Ordered,
            FsyncMode::Wal => bucket_cell::layout::Fsync::Wal,
        };
        let uploading = local_cell::upload::Options {
            interval: cfg.upload_interval(),
            ack_coalesce: cfg.ack_coalesce(),
            upload_closed: cfg.upload_closed,
            checkpoint_every: cfg.checkpoint_every,
            relocate: cfg.relocate,
            inline_cleanup: cfg.inline_cleanup,
            held: Some(HeldParts::new()),
            cache: cold_cache,
            fetching: Some(cladefs_core::bucket::fetching_on(&cold_host)),
            peer_wal: self.peer_wal.clone(),
            fsync,
            ..Default::default()
        };
        let local_opts = Self::local_options(cfg);

        let open_cell = rt.block_on(async {
            let dir_for_make = cell_dir.clone();
            let bucket_label = self.bucket_label.clone();
            let local_host = Arc::clone(cold_host.local());
            let recovering = host_fs::blocking_async(move || {
                std::fs::create_dir_all(&dir_for_make)?;
                let dir = HostDir::new_on(&local_host, &dir_for_make)?;
                LocalCell::make(&dir, description, Some(&bucket_label), Some(kind))?;
                LocalCell::recover_unmade(dir)
            })
            .await?;
            let (local, uploader) = local_cell::upload::open(
                recovering,
                local_opts,
                Arc::clone(&self.bucket),
                (holder, uploading.clone()),
                &upload,
            )
            .await?;
            let local_made = Arc::clone(&local);
            host_fs::blocking_async(move || local_made.made()).await?;
            let opened = Opened {
                local,
                bucket: Arc::clone(&self.bucket),
                uploader,
                owned_bucket_child: false,
                created_dir_inode: None,
                holder,
                token: 2,
            };
            let arena = cladefs_core::pages::Arena::new_on(&cold_host)?;
            let opening = Opening::keeping_on(
                Arc::clone(&cold_host),
                uploading,
                cladefs_core::ArenaChoice::Tenant(arena),
            )
            .for_host();
            OpenCell::new(&cell_dir, opened, opening).await.map_err(anyhow::Error::from)
        })?;

        let open_cell = Arc::new(open_cell);
        let (counting, counters) =
            CountingDevice::new(OpenCellDevice::new_cached(Arc::clone(&open_cell), None)?);
        let blocks = BlockDevice::open_read_only(
            DeviceHolder::new(counting),
            block_device::Options { max_extent_blocks: cfg.max_extent_blocks },
        )?;

        Ok((cold_host, OpenedDiskCell { cell_id, cell_dir, open_cell, blocks, counters }))
    }

    /// Waits until all already-committed epochs on `cell` are uploaded and acknowledged in the
    /// bucket without injecting an additional empty commit.
    pub fn wait_uploaded(&self, cell: &OpenCell) -> Result<()> {
        let rt = local_cell::upload::bucket_runtime_on(self.host.local())?;
        rt.block_on(cell.wait_uploaded())?;
        Ok(())
    }

    /// Drops the `BlockDevice` handle and cleanly closes `OpenCell` (waiting for any remaining
    /// uploads/clean-close checkpoint without synthesizing an extra `OpenCellDevice::close` commit).
    pub fn close_disk_cell(host: &Host, disk: OpenedDiskCell) -> Result<()> {
        let rt = local_cell::upload::bucket_runtime_on(host.local())?;
        drop(disk.blocks);
        let owned = Arc::try_unwrap(disk.open_cell)
            .map_err(|_| anyhow!("OpenCell still has extra references on close"))?;
        rt.block_on(owned.close())?;
        Ok(())
    }

    /// Lists all objects currently stored in the bucket under the given cell IDs.
    /// Call AFTER snapshotting workload `bucket_stats()` so this inspection doesn't skew workload
    /// `list` counts.
    pub fn inspect_bucket(&self, cells: &[CellId]) -> Result<BucketInventory> {
        let rt = local_cell::upload::bucket_runtime_on(self.host.local())?;
        let mut inv = BucketInventory::default();
        rt.block_on(async {
            for &cell in cells {
                let prefix = cell.prefix();
                let metas = self
                    .bucket
                    .list(&prefix)
                    .await
                    .map_err(|e| anyhow!("listing bucket prefix {prefix}: {e}"))?;
                for m in metas {
                    inv.record(&m.key, m.size);
                }
            }
            Result::<()>::Ok(())
        })?;
        Ok(inv)
    }

    /// Runs `Collector` GC passes over each cell and reports GC S3 ops and post-GC bucket size.
    pub fn run_gc(&self, cells: &[CellId], live_logical_bytes: u64) -> Result<GcReport> {
        let rt = local_cell::upload::bucket_runtime_on(self.host.local())?;
        let s3_before = self.bucket_stats();
        let t0 = Instant::now();
        let mut deleted_objects = 0usize;
        let mut deleted_bytes = 0u64;
        rt.block_on(async {
            let collector = Collector::new();
            for (i, &cell) in cells.iter().enumerate() {
                let holder = 900_000 + i as u64;
                let report = collector.collect_cell(&*self.bucket, cell, holder).await?;
                deleted_objects += report.deleted;
                deleted_bytes += report.deleted_bytes;
            }
            Result::<()>::Ok(())
        })?;
        let wall_ms = t0.elapsed().as_secs_f64() * 1e3;
        let s3_after = self.bucket_stats();
        let s3 = S3Delta::between(&s3_before, &s3_after);
        let post_gc_inventory = self.inspect_bucket(cells)?;
        let post_gc_space_amp = ratio(post_gc_inventory.total_bytes, live_logical_bytes);

        Ok(GcReport {
            deleted_objects,
            deleted_bytes,
            wall_ms,
            s3,
            post_gc_inventory,
            post_gc_space_amp,
        })
    }

    pub fn cell_dirs_disk_usage(dirs: &[&Path]) -> (u64, u64) {
        let mut alloc = 0u64;
        let mut logical = 0u64;
        for dir in dirs {
            alloc += crate::storage_stress::metrics::allocated_bytes(dir);
            logical += crate::storage_stress::metrics::logical_bytes(dir);
        }
        (alloc, logical)
    }
}
