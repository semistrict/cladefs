// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: how an open cell's close goes about its last commits ([`LastCommits`], board 19668):
//! those answered for and not yet local, which nothing makes local once the cell is closed.
//!
//! While the cell is open, its daemon's flusher tries again as long as the host's disk refuses
//! them, full or failing for a moment. Its close does the same, holding the cell's commits and its
//! directory, so that no trouble of the disk's that passes loses a commit answered for, however
//! close to the VM's going it comes. They come first, before its uploader stops and the framing of its
//! segments with it, whose failing for good would fail the cell with its commits unmade. Meanwhile
//! what waits for the cell is told why it can't have it
//! ([`crate::cell_table::SaysClosed::when_stuck`]), as is a call that let it go last, whose close goes
//! on behind it ([`super::OpenCell::close_stuck`]).
//!
//! A VM's daemon may have commits it answered for that the cell doesn't have yet, on a block image's
//! queue. It tries them again as the close does its own, before it lets the cell go
//! ([`super::OpenCell::tries_again`], board 19753).
//!
//! It gives up only as the cell is deleted, which may be how a full disk gets room, or once the
//! disk's error is none that passes. The commits are lost then, and the cell's host says so of its
//! directory ([`local_cell::Host::lost_commits`]).

use crate::Errno;
use local_cell::{HostDir, LastFlushError, LocalCell};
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

/// The tries of commits someone was answered for that a cell's disk refuses, from the first refused.
pub struct Tries {
    began: tokio::time::Instant,
    wait: Duration,
}

impl Tries {
    /// Refused just now, once.
    #[expect(clippy::new_without_default, reason = "it starts a clock")]
    pub fn new() -> Self {
        Self { began: tokio::time::Instant::now(), wait: FLUSH_RETRY_FIRST }
    }

    /// Whether that is past a blip of the disk's, and what waits for them is to be told.
    pub fn are_stuck(&self) -> bool {
        self.began.elapsed() >= STUCK_AFTER
    }
}

/// What of an open cell's close its last commits hold up.
#[derive(Clone, Copy)]
enum Step {
    /// All of it: they are made local.
    MakeLocal,
    /// Its local cell's close, which makes local any left.
    Close,
}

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
    when_stuck: OnceLock<Stuck>,
    /// Why the close was stuck first, once it was, which `said_stuck` wakes for.
    stuck: OnceLock<Errno>,
    said_stuck: event_listener::Event,
}

impl LastCommits {
    /// They are answered for from now on.
    pub(super) fn answered(&self) {
        self.answered.store(true, Ordering::Release);
    }

    fn are_answered(&self) -> bool {
        self.answered.load(Ordering::Acquire)
    }

    /// Has the close, should the disk refuse them, close without them.
    pub(super) fn give_up(&self) {
        self.given_up.store(true, Ordering::Release);
        self.woken.notify(usize::MAX);
    }

    /// Has `stuck` called, with why, as the close can't end for now.
    pub(super) fn when_stuck(&self, stuck: Stuck) {
        let set = self.when_stuck.set(stuck);
        debug_assert!(set.is_ok(), "an open cell's close says it is stuck to one table");
    }

    /// Returns why the close can't end for now, once it can't.
    pub(super) async fn stuck(&self) -> Errno {
        loop {
            // Listened for before the look, so that no saying so is missed.
            let said = self.said_stuck.listen();
            if let Some(&errno) = self.stuck.get() {
                return errno;
            }
            said.await;
        }
    }

    pub(super) fn say_stuck(&self, errno: Errno) {
        self.stuck.get_or_init(|| errno);
        self.said_stuck.notify(usize::MAX);
        if let Some(when_stuck) = self.when_stuck.get() {
            when_stuck(errno);
        }
    }

    /// Makes `local`'s last commits local, if someone was answered for them, before anything else
    /// of its close. What it couldn't, [`LastCommits::close`] says.
    pub(super) async fn make_local(&self, local: &LocalCell<HostDir>) {
        if self.are_answered()
            && let Err(error) = self.until_done(Step::MakeLocal, local).await
        {
            log::error!("cladefs: making a closing cell's last commits local: {error:#}");
        }
    }

    /// Closes `local`, its last commits local, its host remembering those that aren't if someone was
    /// answered for them.
    pub(super) async fn close(&self, local: &LocalCell<HostDir>) -> Result<(), anyhow::Error> {
        match self.are_answered() {
            true => self.until_done(Step::Close, local).await,
            false => local.close().await,
        }
    }

    /// How long to wait before trying again what the disk refused, for `refused`, saying that the
    /// close is stuck once it is, if the cell is `closing`. None once it is to be given up.
    pub(super) fn again_after(
        &self,
        tries: &mut Tries,
        refused: Errno,
        closing: bool,
    ) -> Option<Duration> {
        if self.given_up.load(Ordering::Acquire) {
            return None;
        }
        if closing && tries.are_stuck() {
            self.say_stuck(refused);
        }
        let wait = tries.wait;
        tries.wait = (wait * 2).min(FLUSH_RETRY_MOST);
        Some(wait)
    }

    /// [`LastCommits::again_after`], waited for, or until it is to be given up: false then.
    pub(super) async fn again(&self, tries: &mut Tries, refused: Errno, closing: bool) -> bool {
        // Listened for before the look, so that giving up is never missed.
        let woken = self.woken.listen();
        let Some(wait) = self.again_after(tries, refused, closing) else {
            return false;
        };
        // Woken or not, it looks again.
        let _ = tokio::time::timeout(wait, woken).await;
        !self.given_up.load(Ordering::Acquire)
    }

    /// Does `step` with `local`, trying again as long as its disk refuses its last commits as it
    /// may for a moment, unless it is to give them up.
    async fn until_done(
        &self,
        step: Step,
        local: &LocalCell<HostDir>,
    ) -> Result<(), anyhow::Error> {
        let mut tries = None;
        while !self.given_up.load(Ordering::Acquire) {
            let done = match step {
                Step::MakeLocal => local.flush_commits().await,
                Step::Close => local.try_close().await,
            };
            let refused = match done {
                Ok(()) => return Ok(()),
                Err(LastFlushError::Failed(error)) => return Err(error),
                Err(LastFlushError::NotYet(error)) => error,
            };
            let tries = tries.get_or_insert_with(|| {
                log::warn!(
                    "cladefs: cell {}'s last commits are not local, and its close tries again: \
                     {refused:#}",
                    local.description().cell
                );
                Tries::new()
            });
            let errno = match super::full_disk(&refused) {
                true => Errno::ENOSPC,
                false => Errno::EIO,
            };
            if !self.again(tries, errno, true).await {
                break;
            }
        }
        match step {
            Step::MakeLocal => Ok(()),
            Step::Close => local.close_without().await,
        }
    }

    /// [`LastCommits::close`], tried once, on the dropping thread's time, of a cell dropped unclosed.
    pub(super) async fn close_once(&self, local: &LocalCell<HostDir>) -> Result<(), anyhow::Error> {
        match self.are_answered() {
            true => local.close_without().await,
            false => local.close().await,
        }
    }
}
