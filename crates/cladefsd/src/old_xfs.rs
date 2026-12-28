// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the warning that a disk cell holds an XFS, as disks did until 2026-12-26. Those go on
//! working, but nothing tests them, and the guest kernel no longer has the patches that kept files
//! sharing extents right under DAX (`dead-ends/xfs-reflink-disks.md`).
//!
//! Telling takes a read of the disk's first block, maybe from the bucket, which no opening waits
//! for: whoever opens a disk has it done in the background, and cuts it short as the disk goes, or
//! does it as the guest first reads that block.

use block_device::BlockDevice;
use cladefs_core::CellId;
use std::sync::Arc;

/// Logs a warning if `blocks`, `cell`'s image just opened, holds an XFS.
pub(crate) async fn warn(cell: CellId, blocks: &BlockDevice) {
    let mut magic = [0; 4];
    match blocks.read_async(0, &mut magic).await {
        Ok(_) if magic == *b"XFSB" => log::warn!(
            "cladefsd: {cell}'s disk is an XFS, which cladefs no longer makes or tests: files in it \
             that share extents (cp --reflink) may lose data under DAX; copy it to an ext4 disk"
        ),
        Ok(_) => {}
        // Only the warning is lost: whoever mounts the disk reads this block too, and is told.
        Err(err) => log::debug!("cladefsd: looking for an XFS in {cell}'s disk: {err:#}"),
    }
}

/// [`warn`] in the background, cut short once dropped.
pub(crate) struct Look(tokio::task::JoinHandle<()>);

impl Look {
    pub(crate) fn start(daemon: &crate::Daemon, cell: CellId, blocks: Arc<BlockDevice>) -> Self {
        Self(daemon.spawn(async move { warn(cell, &blocks).await }))
    }

    /// Cuts it short, and waits until it has let go of the disk.
    pub(crate) async fn stop(mut self) {
        self.0.abort();
        // Cut short or not, it is over: only the warning may be lost.
        let _ = (&mut self.0).await;
    }
}

impl Drop for Look {
    fn drop(&mut self) {
        self.0.abort();
    }
}
