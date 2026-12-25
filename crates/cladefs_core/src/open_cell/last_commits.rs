// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: how an open cell's close goes about its last commits ([`LastCommits`], board 19668):
//! those answered for and not yet local, which nothing makes local once the cell is closed.
//!
//! While the cell is open, its daemon's flusher tries again as long as the host's disk refuses
//! them, full or failing for a moment. Its close does the same, holding the cell's commits and its
//! directory, so that no trouble of the disk's that passes loses a commit answered for, however
//! close to the VM's going it comes. Meanwhile what waits for the cell is told why it can't have it
//! ([`crate::cell_table::SaysClosed::when_stuck`]).
//!
//! It gives up only as the cell is deleted, which may be how a full disk gets room, or once the
//! disk's error is none that passes. The commits are lost then, and the cell's host says so of its
//! directory ([`local_cell::Host::lost_commits`]).

use crate::Errno;
use local_cell::{CloseError, HostDir, LocalCell};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How long the first wait is before trying again to make commits local that the host's disk
/// refused: a turn of the daemon's flusher.
pub const FLUSH_RETRY_FIRST: Duration = Duration::from_millis(50);

/// How long the waits grow to, doubling.
pub const FLUSH_RETRY_MOST: Duration = Duration::from_millis(250);

/// How long a close tries before it says it is stuck, to what waits for it: past a blip of the
/// disk's, which they needn't hear of.
const STUCK_AFTER: Duration = Duration::from_secs(1);

type Stuck = Box<dyn Fn(Errno) + Send + Sync>;

/// How an open cell's close goes about its last commits. See the module's docs.
#[derive(Default)]
pub(super) struct LastCommits {
    /// Whether someone was answered for them, as a VM is by its daemon: another's cell, an
    /// import's or a command's, closes at once, and says it failed.
    answered: AtomicBool,
    given_up: AtomicBool,
    /// Wakes the close from its wait to try again, as it is to give up.
    woken: event_listener::Event,
    /// What to call as the close is stuck.
    stuck: OnceLock<Stuck>,
}

impl LastCommits {
    /// They are answered for from now on.
    pub(super) fn answered(&self) {
        self.answered.store(true, Ordering::Release);
    }

    /// Has the close, should the disk refuse them, close without them.
    pub(super) fn give_up(&self) {
        self.given_up.store(true, Ordering::Release);
        self.woken.notify(usize::MAX);
    }

    /// Has `stuck` called, with why, as the close can't end for now.
    pub(super) fn when_stuck(&self, stuck: Stuck) {
        let set = self.stuck.set(stuck);
        debug_assert!(set.is_ok(), "an open cell's close says it is stuck to one table");
    }

    /// Closes `local`, its last commits local, trying again as long as its disk refuses them as it
    /// may for a moment, unless nobody was answered for them, or it is to give them up.
    pub(super) async fn close(&self, local: &LocalCell<HostDir>) -> Result<(), anyhow::Error> {
        let began = tokio::time::Instant::now();
        let mut wait = FLUSH_RETRY_FIRST;
        loop {
            // Listened for before the look, so that giving up is never missed.
            let woken = self.woken.listen();
            if !self.answered.load(Ordering::Acquire) || self.given_up.load(Ordering::Acquire) {
                return local.close().await;
            }
            let refused = match local.try_close().await {
                Ok(()) => return Ok(()),
                Err(CloseError::Closed(error)) => return Err(error),
                Err(CloseError::NotYet(error)) => error,
            };
            if wait == FLUSH_RETRY_FIRST {
                log::warn!(
                    "cladefs: cell {}'s last commits are not local, and its close tries again: \
                     {refused:#}",
                    local.description().cell
                );
            }
            if began.elapsed() >= STUCK_AFTER
                && let Some(stuck) = self.stuck.get()
            {
                stuck(if super::full_disk(&refused) { Errno::ENOSPC } else { Errno::EIO });
            }
            // Woken or not, it looks again.
            let _ = tokio::time::timeout(wait, woken).await;
            wait = (wait * 2).min(FLUSH_RETRY_MOST);
        }
    }
}
