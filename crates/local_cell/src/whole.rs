// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the closed cells of a host whose logs it knows to be whole ([`WholeLogs`]): each log
//! holds every commit answered for that its bucket lacks, so that nothing of the cell's is with its
//! backup peer alone, and the cell opens and uploads without that peer
//! (`spec_models::peer_wal`'s rule `skip_peer_only_if_whole`).
//!
//! A log on a disk doesn't say so itself. A commit of a `Wal` cell is answered for once its backup
//! peer has it, which may be before it is local, so a log that a crash left may lack commits that
//! the peer has, and reads the same. The host that closed the cell knows: its opening began with
//! all there was of the cell, the peer's included, and it closed with all it committed local. So it
//! remembers, until the cell opens again or its directory goes, and tells the host that a hand-over
//! gives the log to ([`bucket_cell::head::handover::Offer::whole_through`]).
//!
//! In memory alone: whether a cell closed so is what a crash of its host leaves in doubt.
//!
//! A log is whole only as long as no other directory's writer took the cell since. The cell's head
//! says so: it names the directory still, and either its epoch is at most one past the one the log
//! was whole at (a taking for this very directory which never got to open the cell, or the move
//! that brought it), or `head.wal_peer` still names the same writer epoch this closed log ended at
//! (one or more orphan self-drain attempts by the cell's own backup peer, which keep `head.copy`
//! unchanged and commit nothing beyond what this closed log already holds).

use crate::by_dir::ByDir;
use bucket_cell::layout::Head;
use std::path::Path;

/// What a host knows of a cell's log.
#[derive(Clone, Copy)]
enum Log {
    /// Its cell is open, or was when its process last had it, begun with all there was of the cell,
    /// by the writer of `epoch`.
    Open { epoch: u64 },
    /// Its cell is closed, and with the bucket it holds every commit of the cell's up to `through`,
    /// the last of any writer's up to that of `epoch`. When closed locally, `wal_epoch` remembers
    /// that writer's epoch so repeated orphan self-drain takes by its own backup peer (which keep
    /// `head.copy` and `head.wal_peer.epoch == wal_epoch`) never disown this complete local log.
    Whole { through: u64, epoch: u64, wal_epoch: Option<u64> },
}

/// The logs of a host's cells known to be whole, by their directories. See the module docs.
#[derive(Default)]
pub(crate) struct WholeLogs(ByDir<Log>);

impl WholeLogs {
    /// The cell in the directory of the key `dir` opened with all there was of it, for the writer of
    /// `epoch`.
    pub(crate) fn opened(&self, dir: &Path, epoch: u64) {
        self.0.set(dir, Log::Open { epoch });
    }

    /// The cell in the directory of the key `dir` closed, every commit it made local, the last of
    /// them `through`. Says nothing of one that no writer opened.
    pub(crate) fn closed(&self, dir: &Path, through: u64) {
        self.0.update(dir, |log| match log {
            Log::Open { epoch } => Log::Whole { through, epoch, wal_epoch: Some(epoch) },
            whole @ Log::Whole { .. } => whole,
        });
    }

    /// The log a hand-over is bringing to the directory of the key `dir` is whole up to `through`,
    /// at `epoch`. Of a cell that opened here since, what its opening says holds.
    pub(crate) fn brought(&self, dir: &Path, through: u64, epoch: u64) {
        self.0.set_if_none(dir, Log::Whole { through, epoch, wal_epoch: None });
    }

    pub(crate) fn remove(&self, dir: &Path) {
        self.0.remove(dir);
    }

    /// The last commit of the log in the directory of the key `dir`, which is `copy`, if the log is
    /// whole by `head`, its cell's.
    pub(crate) fn through(&self, dir: &Path, copy: Option<u64>, head: &Head) -> Option<u64> {
        let Some(Log::Whole { through, epoch, wal_epoch }) = self.0.get(dir) else { return None };
        let taken_once = epoch.checked_add(1).is_some_and(|next| head.epoch <= next);
        let same_wal_epoch =
            wal_epoch.is_some_and(|we| head.wal_peer.as_ref().is_some_and(|peer| peer.epoch == we));
        if !head.is_in(copy) || head.epoch < epoch || !(taken_once || same_wal_epoch) {
            return None;
        }
        // Whole at that taking too, which committed nothing: so that several in a row that fail to
        // open the cell, their bucket's trouble passing, don't leave it in doubt.
        self.0.update(dir, |log| match log {
            Log::Whole { through, wal_epoch, .. } => {
                Log::Whole { through, epoch: head.epoch, wal_epoch }
            }
            open @ Log::Open { .. } => open,
        });
        Some(through)
    }
}
