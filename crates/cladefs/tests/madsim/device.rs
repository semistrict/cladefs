// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::sync::Arc;

/// Minimal `extent_device::Device` adapter over MadSim's in-memory `cladefsd::guest::Guest`,
/// enabling real `block_device::BlockDevice` workloads directly inside deterministic MadSim runs
/// with zero VMs or mocks (board 17309).
pub(super) struct MadsimGuestDevice {
    pub(super) guest: Arc<cladefs::cladefsd::guest::Guest>,
    cell_id: u64,
    block_size: u32,
    block_count: u64,
    allocator: extent_device::buffer::TransferBudget,
    raw_written: Arc<std::sync::atomic::AtomicU64>,
    read_only: bool,
}

impl MadsimGuestDevice {
    pub(super) fn new(
        guest: impl Into<Arc<cladefs::cladefsd::guest::Guest>>,
        cell_id: u64,
        disk_bytes: u64,
        raw_written: Arc<std::sync::atomic::AtomicU64>,
        read_only: bool,
    ) -> Self {
        let block_size = 4096u32;
        Self {
            guest: guest.into(),
            cell_id,
            block_size,
            block_count: disk_bytes / u64::from(block_size),
            allocator: extent_device::buffer::TransferBudget::new(block_size as usize, 4 << 20),
            raw_written,
            read_only,
        }
    }
}

impl extent_device::Device for MadsimGuestDevice {
    fn allocate_buffer(&self, size: usize) -> extent_device::buffer::BufferFuture<'_> {
        self.allocator.allocate_buffer(size)
    }

    fn block_size(&self) -> u32 {
        self.block_size
    }

    fn block_count(&self) -> u64 {
        self.block_count
    }

    fn read<'a>(
        &'a self,
        extent: extent_device::ExtentId,
        offset: u64,
        mut buffer: extent_device::buffer::MutableBufferRef<'a>,
    ) -> extent_device::DeviceFuture<'a, Result<(), anyhow::Error>> {
        Box::pin(async move {
            let len = buffer.len() as u64;
            let bytes = self.guest.read(extent, offset, len).await.map_err(|e| match e {
                cladefs::Errno::ENOENT => anyhow::Error::new(extent_device::NoExtent(extent)),
                other => anyhow::anyhow!("guest read {extent:?} at {offset}: {other:?}"),
            })?;
            buffer.as_mut_slice().copy_from_slice(&bytes);
            Ok(())
        })
    }

    fn write_with_opts<'a>(
        &'a self,
        extent: extent_device::ExtentId,
        offset: u64,
        buffer: extent_device::buffer::BufferRef<'a>,
        write_opts: extent_device::WriteOptions<'a>,
    ) -> extent_device::DeviceFuture<'a, Result<(), anyhow::Error>> {
        Box::pin(async move {
            let data = buffer.as_slice();
            self.raw_written.fetch_add(data.len() as u64, std::sync::atomic::Ordering::Relaxed);
            let barriers = cladefs::WriteBarriers {
                before: write_opts.flags.contains(extent_device::WriteFlags::PRE_BARRIER),
                after: write_opts
                    .flags
                    .contains(extent_device::WriteFlags::POST_BARRIER)
                    .then_some(cladefs::Commit::Ordered),
                root: write_opts.root,
            };
            self.guest
                .write_barriers(extent, offset, data, barriers)
                .await
                .map_err(|e| anyhow::anyhow!("guest write {extent:?} at {offset}: {e:?}"))
        })
    }

    fn cell(&self) -> u64 {
        self.cell_id
    }

    fn next_sequence(&self) -> extent_device::DeviceFuture<'_, Result<u64, anyhow::Error>> {
        Box::pin(async move {
            self.guest
                .next_sequence()
                .await
                .map_err(|e| anyhow::anyhow!("guest next_sequence: {e:?}"))
        })
    }

    fn sequence_floor(&self) -> extent_device::DeviceFuture<'_, Result<u64, anyhow::Error>> {
        Box::pin(async move {
            self.guest
                .sequence_floor()
                .await
                .map_err(|e| anyhow::anyhow!("guest sequence_floor: {e:?}"))
        })
    }

    fn free(
        &self,
        extent: extent_device::ExtentId,
    ) -> extent_device::DeviceFuture<'_, Result<(), anyhow::Error>> {
        Box::pin(async move {
            self.guest
                .free(extent)
                .await
                .map_err(|e| anyhow::anyhow!("guest free {extent:?}: {e:?}"))
        })
    }

    fn root(&self) -> extent_device::DeviceFuture<'_, Result<Vec<u8>, anyhow::Error>> {
        Box::pin(async move {
            self.guest.root().await.map_err(|e| anyhow::anyhow!("guest root: {e:?}"))
        })
    }

    fn commit_root<'a>(
        &'a self,
        root: &'a [u8],
    ) -> extent_device::DeviceFuture<'a, Result<(), anyhow::Error>> {
        Box::pin(async move {
            self.guest
                .commit_root(cladefs::Commit::Ordered, root)
                .await
                .map_err(|e| anyhow::anyhow!("guest commit_root: {e:?}"))
        })
    }

    fn close(&self) -> extent_device::DeviceFuture<'_, Result<(), anyhow::Error>> {
        Box::pin(async move { Ok(()) })
    }

    fn flush(&self) -> extent_device::DeviceFuture<'_, Result<(), anyhow::Error>> {
        Box::pin(async move {
            self.guest
                .commit(cladefs::Commit::Ordered)
                .await
                .map_err(|e| anyhow::anyhow!("guest flush: {e:?}"))
        })
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }
}
