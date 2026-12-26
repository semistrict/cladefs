// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The end of a schedule: every fault healed, every cell and pinned reader held against the model,
//! the collector's last sweeps held to leave no garbage.
//!
//! Nothing here gives up quietly. Once healed, a host that does not come back, a cell that does
//! not open, a take, a sync or a sweep that fails is a finding, and each cell the model can't
//! decide ends in a milestone (`final_cell_*`) that says why.

use super::cluster::{Cluster, STARTED_WITHIN, cells_marked, cells_on};
use super::config::BucketFaultLevel;
use super::executor::{ExecCtx, verify_extents_on_guest, verify_live_reader};
use super::model::{Ending, Migrating, Publicness, is_loss_error, says_wal_held};
use super::observer::{CoverageReport, Outcome};
use super::reopening::is_staging;
use bucket_cell::layout::{CellId, Head, WalPeer};
use cladefs::cladefsd::control::proto::cladefsd_client::CladefsdClient;
use cladefs::cladefsd::control::proto::{
    AbortEphemeralMigrationRequest, AbortEphemeralPromotionRequest, DeleteCellRequest,
    DropCellRequest, HandOverEphemeralCellRequest, ListDisksRequest, PromoteEphemeralCellRequest,
    SetDiskLimitRequest, SetMemoryLimitRequest, ShredCellRequest, SyncCellRequest,
};
use cladefs::cladefsd::guest::Guest;
use cladefs_core::Errno;
use fuzz_engine::StateTrace;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

/// How long anything may take once every fault is healed: well past a take's wait for a lease of a
/// host that died, and the hold of a request the bucket may still get from one
/// ([`bucket_cell::object_bucket::ZOMBIE_HOLD`]).
const HEALED_WITHIN: Duration =
    Duration::from_secs(3 * bucket_cell::object_bucket::ZOMBIE_HOLD.as_secs() + 60);
/// How long a host may keep a staging directory, healed: a pre-copy's whose source is gone it keeps
/// for as long as the source may come back, and looks four times in that.
const STAGED_WITHIN: Duration =
    Duration::from_secs(cladefs::cladefsd::migration::IDLE.as_secs() * 5 / 4 + 60);
/// How long between tries.
const AGAIN_AFTER: Duration = Duration::from_millis(200);
/// How long a host's drain may take before the last sweeps.
const DRAINED_WITHIN: Duration = Duration::from_secs(60);

/// A take or an opening refused, as the Peer WAL that holds the cell's last commits is out of
/// reach.
struct WalHeld;

/// `cell`'s head, which `cluster`'s bucket, healed, gives.
pub async fn head_healed(cluster: &Cluster, cell: CellId) -> Option<Head> {
    let healing = madsim::time::Instant::now();
    loop {
        match bucket_cell::head::get(&*cluster.bucket, cell).await {
            Ok(head) => return head,
            Err(err) => assert!(
                healing.elapsed() < HEALED_WITHIN,
                "cell {cell}'s head reads not, healed: {err}"
            ),
        }
        madsim::time::sleep(AGAIN_AFTER).await;
    }
}

/// What became of the makings that crashes cut short ([`cut_short_settled`]).
pub struct CutShort {
    /// Those whose directory is there still: a persistent cell's, whose maker may ask again.
    pub kept: usize,
    /// Those with neither directory nor head.
    pub retired: usize,
}

/// Waits for `cluster`, healed, to settle each making that a crash cut short, but of the cells
/// `told` to a caller: it leaves no head once its directory is gone, which alone said that the head
/// is nobody's (board 19787). But for a persistent cell's whose marker the crash emptied, as that is
/// all an attach's says of its cell too (board 19834).
pub async fn cut_short_settled(cluster: &Cluster, told: &BTreeSet<CellId>) -> CutShort {
    let mut settled = CutShort { kept: 0, retired: 0 };
    let healing = madsim::time::Instant::now();
    for ((h, cell), emptied) in cluster.state.cut_short() {
        if told.contains(&cell) {
            continue;
        }
        loop {
            // Its directory first: it goes only after its head.
            if cells_marked(cluster.host_node(h), "unmade").contains_key(&cell) {
                settled.kept += 1;
                break;
            }
            let head = head_healed(cluster, cell).await;
            if head.as_ref().is_none_or(|head| head.deleted()) {
                settled.retired += 1;
                break;
            }
            // Board 19834: a marker emptied says not whether a persistent cell was made here.
            let persistent = |head: &Head| head.ephemeral_owner.or(head.promoting).is_none();
            if emptied && head.as_ref().is_some_and(persistent) {
                break;
            }
            assert!(
                healing.elapsed() < STAGED_WITHIN,
                "host {h}, healed, cleared cell {cell}'s directory and left its head: {head:?}"
            );
            madsim::time::sleep(AGAIN_AFTER).await;
        }
    }
    settled
}

/// The cells that `cluster`'s bucket, healed, has a head of, live or ended.
pub async fn headed(cluster: &Cluster) -> BTreeSet<CellId> {
    use bucket_cell::Bucket as _;
    let listed = cluster.bucket.list("tenants/").await.unwrap();
    let headed = listed.iter().filter_map(|listed| match bucket_cell::layout::kind(&listed.key) {
        bucket_cell::layout::Kind::Head { cell } => Some(cell),
        _ => None,
    });
    headed.collect()
}

/// The cells but those `told` to a caller that `cluster`'s bucket, healed, has a live head of.
pub async fn untold_headed(cluster: &Cluster, told: &BTreeSet<CellId>) -> BTreeSet<CellId> {
    let mut live = BTreeSet::new();
    for cell in &headed(cluster).await - told {
        if head_healed(cluster, cell).await.is_some_and(|head| !head.deleted()) {
            live.insert(cell);
        }
    }
    live
}

/// Waits for `host` of `cluster`, healed, to clear every new cell whose making failed: it keeps the
/// directory of no cell but those `told` to a caller, nor one a cell was staged in, and the bucket
/// no live head of any other (board 19989).
pub async fn untold_cleared(cluster: &Cluster, host: u8, told: &BTreeSet<CellId>) {
    let healing = madsim::time::Instant::now();
    let node = cluster.host_node(host);
    loop {
        let kept = &cells_on(node) - told;
        let staged = staged_on(node);
        let headed = untold_headed(cluster, told).await;
        if kept.is_empty() && staged.is_empty() && headed.is_empty() {
            return;
        }
        let kept = files_of(node, &kept);
        assert!(
            healing.elapsed() < STAGED_WITHIN,
            "host {host}, healed, told nobody of the cells it keeps ({kept:?}), staged or not \
             ({staged:?}), nor of those the bucket has a live head of ({headed:?})"
        );
        madsim::time::sleep(AGAIN_AFTER).await;
    }
}

/// The files in the directories of `cells` on `node`'s disk, by cell.
fn files_of(
    node: madsim::task::NodeId,
    cells: &BTreeSet<CellId>,
) -> BTreeMap<CellId, Vec<std::path::PathBuf>> {
    let mut files: BTreeMap<_, _> = cells.iter().map(|&cell| (cell, Vec::new())).collect();
    for (path, stat) in host_fs::walk_disk(node) {
        let of = path.ancestors().find_map(super::cluster::cell_named);
        if let Some(files) = of.and_then(|cell| files.get_mut(&cell))
            && !stat.dir
        {
            files.push(path);
        }
    }
    files
}

/// The staging directories on `node`'s disk.
pub fn staged_on(node: madsim::task::NodeId) -> Vec<std::path::PathBuf> {
    host_fs::walk_disk(node).into_keys().filter(|path| is_staging(path)).collect()
}

impl ExecCtx {
    /// Heals every fault, then verifies every pinned reader, every cell and, if the schedule says
    /// so, that the collector leaves no garbage and takes nothing live.
    pub(super) async fn heal_and_verify(mut self) -> (Cluster, CoverageReport, StateTrace) {
        self.heal().await;
        // First of all: what still lands takes a cell from under whatever reads it.
        for idx in 0..self.model.cells.len() {
            Box::pin(self.settle_ending(idx)).await;
        }
        // Before anything is closed: what a daemon's memory got wrong goes with the cell's closing.
        for h in 1..=self.host_count() {
            self.check_reopened(h).await;
        }

        let readers = std::mem::take(&mut self.live_readers);
        for lr in readers {
            let (host, cell) = (lr.meta.host, lr.meta.cell_id);
            let served = verify_live_reader(&self.cluster, lr, true).await;
            assert!(served, "host {host} died, healed, under a pinned reader of cell {cell}");
        }
        let open: Vec<u64> = self.open_guests.keys().copied().collect();
        for cell in open {
            self.close_open_guest_for_cell(cell).await;
        }
        for idx in 0..self.model.cells.len() {
            Box::pin(self.verify_surviving_cell(idx)).await;
            Box::pin(self.verify_versions(idx)).await;
        }

        for idx in 0..self.model.cells.len() {
            self.end_migration(idx).await;
        }
        self.verify_nothing_staged().await;
        self.verify_cut_short_settled().await;

        self.cluster.stop_collecting();
        if self.schedule.verify_gc_quiet {
            Box::pin(self.verify_gc_quiet()).await;
        }

        let violations = bucket_cell::buggify::violations();
        assert!(
            violations.is_empty(),
            "production BUGGIFY protocol violations recorded: {violations:?}"
        );
        (self.cluster, self.report, self.observer_trace)
    }

    /// Ends every fault, starts every host that is down, and lifts every host's limits.
    async fn heal(&mut self) {
        self.active_cuts.clear();
        self.cluster.heal_faults();
        self.bucket_fault_level = BucketFaultLevel::Healthy;
        self.net_partitioned = false;
        self.disk_faults_on = false;
        self.nvme_latency_on = false;
        self.crash_cuts_on = false;
        self.note_unasked_crashes().await;
        // Turned on is not met: a window with no disk call in it fails nothing.
        if host_fs::faults::failed_calls() > 0 {
            self.observer().milestone("disk_call_failed");
        }
        let down: Vec<u8> = self.cluster.down_hosts.iter().copied().collect();
        for h in down {
            self.start_host(h).await;
        }
        for h in 1..=self.host_count() {
            self.bring_disks_back(h).await;
            let mut cli = self.control_healed(h).await;
            let memory = SetMemoryLimitRequest { tenant: None, bytes: None };
            cli.set_memory_limit(memory).await.expect("lifting a healed host's memory limit");
            let disk = SetDiskLimitRequest { tenant: None, bytes: None };
            cli.set_disk_limit(disk).await.expect("lifting a healed host's disk limit");
        }
    }

    /// Starts `host` again if it booted without one of its disks, as its operator must: a daemon that
    /// found a disk failing as it started never looks for it again (board 19699), and answers `EIO`
    /// for each cell it doesn't find on the others. One that failed since comes back by itself.
    async fn bring_disks_back(&mut self, host: u8) {
        let mut cli = self.control_healed(host).await;
        let disks =
            cli.list_disks(ListDisksRequest {}).await.expect("listing a healed host's disks");
        // One that never opened is of no device.
        if disks.into_inner().disks.iter().all(|disk| !disk.device.is_empty()) {
            return;
        }
        self.close_all_guests_on_host(host);
        self.cluster.crash_host(host, false, true).await;
        self.model.on_host_crash(host, false, 0);
        self.model.on_host_restart(host);
        self.observer().milestone("daemon_restarted_for_its_disk");
    }

    /// Ends the migration of ephemeral cell `idx`, if one is still under way, as its caller would who
    /// gives it up: its rounds go on for as long as nobody does. A source started since knows of
    /// none. One whose start gave no answer may be starting still (`EBUSY`), and is ended once it
    /// has.
    async fn end_migration(&mut self, idx: usize) {
        const OVER: Outcome = Outcome::Refused(tonic::Code::NotFound as i32);
        const BUSY: Outcome = Outcome::Refused(tonic::Code::FailedPrecondition as i32);
        let ending = madsim::time::Instant::now();
        loop {
            let unsure = self.model.cells[idx].migrating() == Migrating::Maybe;
            let ended = self.op_abort_ephemeral_migration(Some(idx), false).await;
            let settled = self.model.cells[idx].migrating() == Migrating::No;
            if settled || matches!(ended, Outcome::Done | Outcome::Skipped | OVER) {
                break;
            }
            assert!(
                ended == BUSY && unsure && ending.elapsed() < HEALED_WITHIN,
                "a migration ends not, healed ({ended:?}): {:?}",
                self.model.cells[idx]
            );
            madsim::time::sleep(AGAIN_AFTER).await;
        }
    }

    /// No host keeps what a making or a hand-over that failed left on its disk: healed, each clears
    /// it with no restart (board 19734).
    async fn verify_nothing_staged(&self) {
        let healing = madsim::time::Instant::now();
        for h in 1..=self.host_count() {
            loop {
                let staged = staged_on(self.cluster.host_node(h));
                if staged.is_empty() {
                    break;
                }
                let waited = healing.elapsed();
                assert!(waited < STAGED_WITHIN, "host {h}, healed, keeps {staged:?}");
                madsim::time::sleep(AGAIN_AFTER).await;
            }
        }
    }

    /// `host`'s control API, which a healed host serves.
    async fn control_healed(&self, host: u8) -> CladefsdClient<tonic::transport::Channel> {
        let healing = madsim::time::Instant::now();
        loop {
            match self.cluster.connect(host).await {
                Ok(cli) => return cli,
                Err(err) => assert!(
                    healing.elapsed() < STARTED_WITHIN,
                    "host {host} serves not, healed: {err}"
                ),
            }
        }
    }

    /// Each making that a crash cut short is settled ([`cut_short_settled`]).
    async fn verify_cut_short_settled(&mut self) {
        let told = |cell: &super::model::CellModel| CellId { tenant: cell.tenant, id: cell.cell };
        let told = self.model.cells.iter().map(told).collect();
        let settled = cut_short_settled(&self.cluster, &told).await;
        if settled.kept > 0 {
            self.observer().milestone("cut_short_making_kept");
        }
        if settled.retired > 0 {
            self.observer().milestone("cut_short_making_retired");
        }
    }

    /// `cell`'s head, which a healed bucket gives.
    async fn head_healed(&self, cell: CellId) -> Option<Head> {
        head_healed(&self.cluster, cell).await
    }

    /// Asks a deletion or a shredding of cell `idx` that gave no answer again, as its manager must:
    /// its host went on with it, and answers this one once that one is over.
    async fn settle_ending(&mut self, idx: usize) {
        let Some(ending) = self.model.cells[idx].ending.take() else { return };
        if self.model.cells[idx].deleted {
            return;
        }
        self.settle_handing_healed(idx).await;
        let cell = self.model.cells[idx].clone();
        if cell.deleted {
            return;
        }
        self.close_open_guest_for_cell(cell.cell).await;
        let mut cli = self.control_healed(cell.owner).await;
        let healing = madsim::time::Instant::now();
        loop {
            let (tenant, cell_id) = (cell.tenant, cell.cell);
            let asked = match ending {
                Ending::Delete => {
                    let deleting = DeleteCellRequest { tenant, cell: cell_id };
                    cli.delete_cell(deleting).await.map(drop)
                }
                Ending::Shred => {
                    let shredding = ShredCellRequest { tenant, cell: cell_id };
                    cli.shred_cell(shredding).await.map(drop)
                }
            };
            let refused = match asked {
                Ok(()) => break,
                // Over, and its host has the cell no more; or it never began, and the cell is
                // elsewhere. Its head says which.
                Err(status) if status.code() == tonic::Code::NotFound => {
                    return self.observer().milestone("final_ending_over");
                }
                Err(status) => status,
            };
            // The cell is another host's, or another token's, by its head: neither this call nor the
            // one before it ends it. A shredding is of any token's.
            let deleting = ending == Ending::Delete;
            if deleting && cell.contested && refused.message().contains("ESTALE") {
                return self.observer().milestone("final_ending_fenced");
            }
            // An ephemeral cell on its way to another host is not deleted from under it. Nor is one
            // whose promotion is prepared, for all its manager was told: that is given up first.
            let moving = cell.migrating() != Migrating::No
                || cell.ephemeral.as_ref().is_some_and(|e| e.maybe_on.is_some());
            if cell.is_ephemeral() && !moving {
                let aborting = AbortEphemeralPromotionRequest { tenant, cell: cell_id };
                // Refused if none is prepared. The next deletion tells whether one was in the way.
                if cli.abort_ephemeral_promotion(aborting).await.is_ok()
                    && let Some(ephemeral) = self.model.cells[idx].ephemeral.as_mut()
                {
                    ephemeral.promotion_prepared = false;
                }
            }
            if healing.elapsed() >= HEALED_WITHIN {
                // Moving, or its promotion cut short: by now the call before this one is over as
                // well, and the cell is held against the model as it is.
                let underway = cell.is_ephemeral() && (moving || cell.contested);
                let excused = deleting && underway && refused.message().contains("EBUSY");
                assert!(excused, "{ending:?} answers not, healed ({refused}): {cell:?}");
                return self.observer().milestone("final_ending_refused");
            }
            madsim::time::sleep(AGAIN_AFTER).await;
        }
        self.model.cells[idx].deleted = true;
        match ending {
            Ending::Delete => self.observer().milestone("final_deletion_settled"),
            Ending::Shred => {
                self.model.cells[idx].shredded = true;
                // What was written, or forked from it, since it was first asked.
                self.forget_shredded(cell.cell).await;
                self.observer().milestone("final_shredding_settled");
            }
        }
    }

    /// Settles the hand-over cell `idx` is under, if any, trying a while; or finds it stranded.
    async fn settle_handing_healed(&mut self, idx: usize) {
        let healing = madsim::time::Instant::now();
        while let Err(why) = self.settle_handing(idx).await {
            if healing.elapsed() >= HEALED_WITHIN {
                assert!(
                    self.stranded(idx, &why).await,
                    "a hand-over settles not, healed ({why}): {:?}",
                    self.model.cells[idx]
                );
                self.model.cells[idx].handing_stranded();
                self.observer().milestone("handover_stranded");
                break;
            }
            madsim::time::sleep(AGAIN_AFTER).await;
        }
    }

    /// Holds cell `idx` against the model: everything told durable reads back, everything told
    /// freed stays so, and it syncs, which leaves nothing in a Peer WAL.
    async fn verify_surviving_cell(&mut self, idx: usize) {
        self.settle_handing_healed(idx).await;
        let cell = self.model.cells[idx].clone();
        let id = CellId { tenant: cell.tenant, id: cell.cell };
        let head = self.head_healed(id).await;
        if cell.lost {
            // On its host's disk alone, which was lost: only the decommissioning of its host ends
            // its head. Or its hand-over stranded, which its settling told.
            return self.observer().milestone("final_ephemeral_lost");
        }
        let gone = head.as_ref().is_none_or(|head| head.deleted() || head.shredded);
        if cell.deleted {
            assert!(gone, "cell {id} was told deleted, its head lives: {head:?}");
            return self.observer().milestone("final_cell_deleted");
        }
        // A promotion whose outcome is unknown may have made it a persistent one.
        let promoted = head.as_ref().is_some_and(|head| {
            !gone && head.ephemeral_owner.is_none() && head.promoting.is_none()
        });
        if cell.is_ephemeral() && !promoted {
            return self.verify_surviving_ephemeral(idx).await;
        }
        if gone {
            if cell.maybe_deleted {
                return self.observer().milestone("final_cell_maybe_deleted");
            }
            assert!(!cell.told_durable(), "LOST CELL {id}: told durable, its head is {head:?}");
            if cell.needs_reopen || !cell.surely_its_owners() {
                // Its host lost, or its taking unsure, before anything told it durable.
                return self.observer().milestone("final_cell_never_durable");
            }
        }
        if cell.is_ephemeral() {
            self.model.cells[idx].ephemeral = None;
        }
        self.verify_persistent(idx).await;
    }

    /// Holds cell `idx`, which the bucket has, against the model.
    async fn verify_persistent(&mut self, idx: usize) {
        let guest = self.reopen_healed(idx).await;
        self.verify_healed(idx, guest).await;
        self.sync_healed(idx).await;
        self.observer().milestone("final_cell_verified");
    }

    /// Whether the hand-over of cell `idx`, which settles not for `why` though its target was asked
    /// again and again with nothing failing, is stranded: accepted by a target whose disk, lost
    /// since it began, held the only copy of what it was to install. Excused while board 19887 is
    /// open.
    async fn stranded(&self, idx: usize, why: &str) -> bool {
        let cell = &self.model.cells[idx];
        let id = bucket_cell::layout::CellId { tenant: cell.tenant, id: cell.cell };
        let target_lost = cell.handing.as_ref().is_some_and(|handing| handing.target_lost);
        let head = self.head_healed(id).await;
        let decision = head.and_then(|head| head.transfer?.decision());
        target_lost
            && decision == Some(bucket_cell::layout::Decision::Accept)
            && why.contains("No such file or directory")
    }

    /// Holds an ephemeral cell against the model: on its host's disk alone.
    async fn verify_surviving_ephemeral(&mut self, idx: usize) {
        let handed = self.model.cells[idx].ephemeral.as_ref().is_some_and(|e| e.maybe_on.is_some());
        self.settle_hand_over(idx).await;
        let cell = self.model.cells[idx].clone();
        if cell.lost {
            return self.observer().milestone("final_ephemeral_lost");
        }
        let id = CellId { tenant: cell.tenant, id: cell.cell };
        let healing = madsim::time::Instant::now();
        let guest = loop {
            // Asked for, and cut short past the point where it can be given up: no host opens the
            // cell until its manager has the promotion finished. Or done just now, its caller gone:
            // asked for again it answers so. It has all that the cell was told, as nothing wrote
            // to it since.
            let marked = cells_marked(self.cluster.host_node(cell.owner), "promoting");
            if marked.contains_key(&id) || self.promoted(idx).await {
                assert!(cell.contested, "nobody asked to promote cell {id}: {cell:?}");
                if self.finish_promotion(idx).await {
                    if handed {
                        self.observer().milestone("final_promotion_beside_hand_over");
                    }
                    // Its owner's files first, which finishing it left; then, another host taking
                    // it, what the bucket has.
                    let opened = self.open_healed(idx).await;
                    let guest = opened.unwrap_or_else(|errno| {
                        panic!("cell {id}, promoted, opens not on its owner ({errno:?}): {cell:?}")
                    });
                    self.verify_healed(idx, guest).await;
                    self.verify_persistent(idx).await;
                }
                return;
            }
            match self.open_guest_on_cell(idx).await {
                Ok(guest) => break guest,
                Err(_) if healing.elapsed() < HEALED_WITHIN => {
                    madsim::time::sleep(AGAIN_AFTER).await;
                }
                Err(_) if cell.maybe_deleted => {
                    return self.observer().milestone("final_cell_maybe_deleted");
                }
                Err(errno) => panic!(
                    "ephemeral cell opens not, healed ({errno:?}): {cell:?}, its head {:?}",
                    self.head_healed(id).await
                ),
            }
        };
        self.verify_healed(idx, guest).await;
        self.observer().milestone("final_ephemeral_verified");
    }

    /// Asks for the promotion of ephemeral cell `idx`, cut short on its owner, until it is done, as
    /// its caller must: it is a persistent cell then. False if the cell was deleted instead.
    async fn finish_promotion(&mut self, idx: usize) -> bool {
        // No cell is promoted while it migrates (`EBUSY`). Its head swapped, none is under way, and an
        // abort would take the cell for one that moved, and delete its directory (board 19657).
        if !self.promoted(idx).await {
            self.end_migration(idx).await;
        }
        let (tenant, cell) = (self.model.cells[idx].tenant, self.model.cells[idx].cell);
        let mut cli = self.control_healed(self.model.cells[idx].owner).await;
        let healing = madsim::time::Instant::now();
        loop {
            let token = self.model.alloc_token();
            let asking = PromoteEphemeralCellRequest { tenant, cell, token };
            let Err(status) = cli.promote_ephemeral_cell(asking).await else {
                // By the token of whichever asking swapped its head: an earlier one may have.
                let head = self.head_healed(CellId { tenant, id: cell }).await;
                let swapped = head.filter(|head| {
                    !head.deleted() && head.ephemeral_owner.or(head.promoting).is_none()
                });
                let token = swapped.expect("a promoted cell's head is the bucket's alone").token;
                let known = &mut self.model.cells[idx];
                (known.ephemeral, known.token) = (None, token);
                known.promote_all_to_cold();
                self.observer().milestone("final_promotion_finished");
                return true;
            };
            if healing.elapsed() >= HEALED_WITHIN {
                let known = &self.model.cells[idx];
                assert!(
                    known.maybe_deleted,
                    "a promotion cut short finishes not, healed ({status}): {known:?}"
                );
                self.observer().milestone("final_cell_maybe_deleted");
                return false;
            }
            madsim::time::sleep(AGAIN_AFTER).await;
        }
    }

    /// Whether cell `idx`, ephemeral for all its manager was told, is the bucket's by its head: a
    /// promotion asked for, whose outcome is unknown, made it a persistent one.
    async fn promoted(&self, idx: usize) -> bool {
        let cell = &self.model.cells[idx];
        let head = self.head_healed(CellId { tenant: cell.tenant, id: cell.cell }).await;
        let promoted = head.is_some_and(|head| {
            !head.deleted() && head.ephemeral_owner.is_none() && head.promoting.is_none()
        });
        assert!(!promoted || cell.contested, "nobody asked to promote {cell:?}");
        promoted
    }

    /// Asks a hand-over of ephemeral cell `idx` that gave no sure answer again, as its caller
    /// must: it answers as it did. Or the cell was promoted since, its source having forgotten the
    /// hand-over: it stayed, and its promotion is to be finished.
    async fn settle_hand_over(&mut self, idx: usize) {
        let cell = &self.model.cells[idx];
        let (tenant, id, source) = (cell.tenant, cell.cell, cell.owner);
        let Some(target) = cell.ephemeral.as_ref().and_then(|e| e.maybe_on) else { return };
        let mut cli = self.control_healed(source).await;
        let healing = madsim::time::Instant::now();
        let moved = loop {
            let asking = HandOverEphemeralCellRequest { tenant, cell: id };
            let refused = match cli.hand_over_ephemeral_cell(asking).await {
                Ok(_) => break true,
                // It stays, and serves again.
                Err(status) if status.message().contains("EAGAIN") => break false,
                // None under way, on this host: refused, aborted or done before, or forgotten by its
                // restart (board 19639).
                Err(status) if status.code() == tonic::Code::NotFound => {
                    return self.give_hand_over_up(idx).await;
                }
                Err(_) if self.promoted(idx).await => {
                    return self.model.cells[idx].ephemeral_stayed();
                }
                // Its target took it, and lost it with its disk: it can answer nothing else.
                Err(_) if self.on_lost_disk(idx).await => {
                    self.observer().milestone("final_hand_over_refused_by_lost_target");
                    return self.give_hand_over_up(idx).await;
                }
                Err(status) => status,
            };
            assert!(
                healing.elapsed() < HEALED_WITHIN,
                "a hand-over to host {target} settles not, healed ({refused}): {:?}",
                self.model.cells[idx]
            );
            madsim::time::sleep(AGAIN_AFTER).await;
        };
        if !moved {
            self.model.cells[idx].ephemeral_stayed();
        } else if self.model.cells[idx].migrating() == Migrating::Maybe {
            // A later start gave no answer: that one may be what was handed over, to a host its
            // manager was never told.
            let settled = match self.handed_over_by_head(idx, CellId { tenant, id }).await {
                true => "final_hand_over_of_unsure_migration_lost",
                false => "final_hand_over_of_unsure_migration",
            };
            self.observer().milestone(settled);
        } else {
            let incarnation = self.ephemeral_incarnation(target);
            self.model.cells[idx].ephemeral_handed_over(target, incarnation);
        }
        self.observer().milestone("final_hand_over_settled");
    }

    /// The host, but its source, that `head` has ephemeral cell `idx` on, its incarnation there, and
    /// whether that is one of before the host lost its disk (board 19633). None if no migration of it
    /// that may have moved it was offered to that incarnation.
    fn handed_to(&self, idx: usize, head: Option<&Head>) -> Option<(u8, u64, bool)> {
        let owner = head.and_then(|head| head.ephemeral_owner.or(head.promoting))?;
        let cell = &self.model.cells[idx];
        let ephemeral = cell.ephemeral.as_ref()?;
        ephemeral.offers.iter().find_map(|offer| {
            let lost_since = &self.model.lost_incarnations[offer.lost_before..];
            let lost = lost_since.contains(&(offer.host, owner));
            let had = lost || self.ephemeral_incarnation(offer.host) == owner;
            let offered = offer.incarnation.is_none_or(|incarnation| incarnation == owner);
            (had && offered).then_some((offer.host, owner, lost))
        })
    }

    /// Whether ephemeral cell `idx` was handed over to a host that lost its disk since.
    async fn on_lost_disk(&self, idx: usize) -> bool {
        let cell = &self.model.cells[idx];
        let head = self.head_healed(CellId { tenant: cell.tenant, id: cell.cell }).await;
        self.handed_to(idx, head.as_ref()).is_some_and(|(_, _, lost)| lost)
    }

    /// Gives up the hand-over of ephemeral cell `idx`, which can't be asked for again, on its source,
    /// as its caller must: whatever that knows of it, the cell's head then says who has the cell. A
    /// head left reserved, no host opens it.
    async fn give_hand_over_up(&mut self, idx: usize) {
        let (tenant, cell) = (self.model.cells[idx].tenant, self.model.cells[idx].cell);
        let id = CellId { tenant, id: cell };
        let mut cli = self.control_healed(self.model.cells[idx].owner).await;
        let healing = madsim::time::Instant::now();
        let head = loop {
            let head = self.head_healed(id).await.filter(|head| !head.deleted());
            let owner = head.as_ref().and_then(|head| head.ephemeral_owner.or(head.promoting));
            // Deleted or promoted: nobody's to hand over. An abort would take a promoted cell for
            // one that moved, and delete its directory (board 19657).
            let Some(owner) = owner else { break head };
            let ending = AbortEphemeralMigrationRequest { tenant, cell };
            let ended = cli.abort_ephemeral_migration(ending).await.map(drop);
            let errno = ended.as_ref().err().and_then(cladefs::cladefsd::control::errno);
            let answered = ended.is_ok()
                || matches!(errno, Some(Errno::EAGAIN | Errno::EEXIST | Errno::ENOENT));
            let now = self.head_healed(id).await;
            let settled = now.as_ref().is_some_and(|now| {
                now.transfer.is_none() && now.ephemeral_owner.or(now.promoting) == Some(owner)
            });
            if answered && settled {
                break now;
            }
            assert!(
                healing.elapsed() < HEALED_WITHIN,
                "a hand-over can't be given up, healed ({ended:?}): {:?}, its head {now:?}",
                self.model.cells[idx]
            );
            madsim::time::sleep(AGAIN_AFTER).await;
        };
        let known = &mut self.model.cells[idx];
        let ephemeral = known.ephemeral.as_ref().expect("an ephemeral cell's hand-over");
        let (source, target_lost) = (ephemeral.owner_incarnation, ephemeral.target_lost);
        match head.map(|head| head.ephemeral_owner.or(head.promoting)) {
            Some(Some(owner)) if owner == source => {
                known.ephemeral_stayed();
                self.observer().milestone("final_hand_over_given_up");
            }
            Some(Some(_)) => {
                let settled = match self.handed_over_by_head(idx, id).await {
                    true => "final_hand_over_unanswered_lost",
                    false => "final_hand_over_unanswered",
                };
                self.observer().milestone(settled);
            }
            // Ended with the host that had it, which was decommissioned.
            None if target_lost && !known.maybe_deleted => {
                (known.deleted, known.lost) = (true, true);
                known.ephemeral_stayed();
                self.observer().milestone("final_hand_over_decommissioned");
            }
            Some(None) => {
                assert!(known.contested, "nobody asked to promote {known:?}");
                known.ephemeral_stayed();
            }
            None => {}
        }
    }

    /// Has ephemeral cell `idx`, handed over, on the host its head names. Whether it is lost
    /// there: if that is one's incarnation of before it lost its disk (board 19633).
    async fn handed_over_by_head(&mut self, idx: usize, cell: CellId) -> bool {
        let head = self.head_healed(cell).await;
        let (host, incarnation, lost) = self.handed_to(idx, head.as_ref()).unwrap_or_else(|| {
            panic!(
                "cell {cell} is handed over, and to no host it was to go to: {:?}, its head {head:?}",
                self.model.cells[idx]
            )
        });
        let known = &mut self.model.cells[idx];
        if let Some(ephemeral) = known.ephemeral.as_mut() {
            ephemeral.target_lost = lost;
        }
        known.ephemeral_handed_over(host, incarnation);
        known.lost
    }

    /// Reads all the model knows of cell `idx` through `guest`, and closes it.
    async fn verify_healed(&mut self, idx: usize, guest: Guest) {
        let cell = self.model.cells[idx].clone();
        let node = Cluster::node_handle(self.cluster.host_node(cell.owner));
        let verified = verify_extents_on_guest(
            &node,
            guest,
            cell.cell,
            cell.must_read_extents(!cell.needs_reopen),
            cell.must_be_freed(!cell.needs_reopen),
            cell.unsure.clone(),
            true,
        )
        .await;
        let verified = verified.expect("a healed host dies not as its cells are read");
        node.spawn(async move { verified.guest.close() }).await.expect("a healed host closes");
    }

    /// Opens cell `idx` on its owner, trying a while: a kept instance closing, a lease a dead
    /// writer's.
    async fn open_healed(&mut self, idx: usize) -> Result<Guest, Errno> {
        let healing = madsim::time::Instant::now();
        loop {
            match self.open_guest_on_cell(idx).await {
                Ok(guest) => return Ok(guest),
                Err(errno) if healing.elapsed() > HEALED_WITHIN => return Err(errno),
                Err(_) => madsim::time::sleep(AGAIN_AFTER).await,
            }
        }
    }

    /// Opens cell `idx` where the model says it is, or, its owner lost or unsure, takes it: on
    /// another host if it can, so that what is read back came from the bucket and the Peer WAL,
    /// not from the owner's files.
    async fn reopen_healed(&mut self, idx: usize) -> Guest {
        let cell = self.model.cells[idx].clone();
        let its_owners = !cell.needs_reopen && cell.surely_its_owners();
        if its_owners && cell.public() != Publicness::Yes {
            match self.open_healed(idx).await {
                Ok(guest) => return guest,
                // Made one after all.
                Err(Errno::EPERM) if cell.public() == Publicness::Maybe => {
                    self.model.cells[idx].made_public();
                }
                // Up since it told what its log holds, the owner is refused all the same: board 19745.
                // Declared, it must have it all.
                Err(Errno::EBUSY) if self.dead_peer(idx).await.is_some() => {
                    self.observer().milestone("final_wal_held_from_live_owner");
                    return self.reopen_declared_lost(idx, cell.owner).await;
                }
                Err(errno) => {
                    let daemon = self.cluster.state.daemon(cell.owner).expect("a healed host");
                    let failed = daemon.held().failed;
                    panic!(
                        "cell opens not on its owner, healed ({errno:?}; failed there: \
                         {failed:?}): {cell:?}"
                    )
                }
            }
        }
        if its_owners && self.model.cells[idx].public() == Publicness::Yes {
            // No writer opens a public base where it is one, which opening it asserts.
            assert!(self.open_guest_on_cell(idx).await.is_err());
            self.sync_healed(idx).await;
            self.observer().milestone("final_public_base");
        }
        let elsewhere = match cell.wal.sole_copy {
            // Its backup declared lost: taken by another host, it goes on from the bucket.
            true => cell.owner,
            false => self.pick_other_host(cell.owner, cell.owner),
        };
        if let Ok(guest) = self.take_healed(idx, elsewhere).await {
            return guest;
        }
        // The backup peer that kept its last commits is gone. Its owner is refused as well, whatever
        // its files hold: what a crash left of them may lack what was told.
        self.observer().milestone("final_wal_held");
        if !cell.disk_lost
            && let Ok(guest) = self.take_healed(idx, cell.owner).await
        {
            return guest;
        }
        // Its owner's files go on from what they hold, all that was told if it was up since.
        let holding = if cell.disk_lost { elsewhere } else { cell.owner };
        self.reopen_declared_lost(idx, holding).await
    }

    /// Declares the backup of cell `idx` lost, as its operator may once no host serves it and only
    /// then, and takes the cell on `host`.
    async fn reopen_declared_lost(&mut self, idx: usize, host: u8) -> Guest {
        let cell = self.model.cells[idx].clone();
        let peer = self.dead_peer(idx).await;
        let peer = peer.unwrap_or_else(|| panic!("WAL-held by no backup that is dead: {cell:?}"));
        let declared = self.do_declare_wal_lost(idx, peer.incarnation).await;
        assert_eq!(declared, Outcome::Done, "declaring a dead backup lost, healed: {cell:?}");
        self.observer().milestone("final_wal_declared_lost");
        let taken = self.take_healed(idx, host).await;
        taken.unwrap_or_else(|WalHeld| panic!("WAL-held after its loss was declared: {cell:?}"))
    }

    /// Takes cell `idx` on `host` and opens it there, trying a while: what else has the cell for now
    /// (a take that its caller gave up on, a connection closing) lets go of it. [`WalHeld`] as soon
    /// as a take says so, naming the Peer WAL. An opening's refusal is an errno alone, `EBUSY` for
    /// both, so that one is taken for a hold only once it has outlasted all that passes.
    async fn take_healed(&mut self, idx: usize, host: u8) -> Result<Guest, WalHeld> {
        let healing = madsim::time::Instant::now();
        loop {
            let token = self.model.alloc_token();
            let taken = self.take_or_place(idx, host, token, false).await;
            let refused = match taken.map_err(|why| why.refused) {
                Ok(()) => {
                    self.model.cells[idx].taken(host, token, false);
                    match self.open_guest_on_cell(idx).await {
                        Ok(guest) => return Ok(guest),
                        Err(Errno::EBUSY)
                            if healing.elapsed() >= HEALED_WITHIN
                                && self.dead_peer(idx).await.is_some() =>
                        {
                            return Err(WalHeld);
                        }
                        // Placed on a copy that is a public base, which no writer opens: its
                        // manager, who wants it written, drops the copy and has the cell made there
                        // again. All that an owner's copy holds is uploaded before.
                        Err(Errno::EPERM) if self.model.cells[idx].public() != Publicness::No => {
                            if !self.model.cells[idx].on_left_copy {
                                self.sync_healed(idx).await;
                            }
                            let token = self.model.alloc_token();
                            let made = self.make_again(idx, host, token, false).await;
                            let cell = &mut self.model.cells[idx];
                            cell.maybe_dropped();
                            if made.is_ok() {
                                cell.taken(host, token, false);
                            }
                            self.observer().milestone("final_public_copy_dropped");
                            format!("a public base, made again: {made:?}")
                        }
                        Err(errno) => format!("opening: {errno:?}"),
                    }
                }
                Err(Some(status)) => {
                    let said = status.message();
                    assert!(!is_loss_error(said), "taking a cell, healed: {status}");
                    if status.code() == tonic::Code::FailedPrecondition
                        && let Some(peer) = self.dead_peer(idx).await
                    {
                        if says_wal_held(&status, peer.incarnation) {
                            return Err(WalHeld);
                        }
                        self.observer().milestone("final_take_refused_beside_dead_backup");
                    }
                    format!("taking: {status}")
                }
                Err(None) => "taking: no answer".to_owned(),
            };
            assert!(
                healing.elapsed() < HEALED_WITHIN,
                "cell not taken on host {host}, healed ({refused}): {:?}",
                self.model.cells[idx]
            );
            madsim::time::sleep(AGAIN_AFTER).await;
        }
    }

    /// The Peer WAL that cell `idx`'s head names, if no running host keeps it. That it names one
    /// makes no refusal of the cell the hold's: only the refusal says so ([`says_wal_held`]).
    async fn dead_peer(&self, idx: usize) -> Option<WalPeer> {
        let cell = &self.model.cells[idx];
        let id = CellId { tenant: cell.tenant, id: cell.cell };
        let peer = self.head_healed(id).await?.wal_peer?;
        let kept = (1..=self.host_count()).any(|h| {
            let daemon = self.cluster.state.daemon(h);
            daemon.and_then(|d| d.peer_wal_incarnation()) == Some(peer.incarnation)
        });
        (!kept).then_some(peer)
    }

    /// Syncs cell `idx`, closed: all it holds is in the bucket, and nothing of it in a Peer WAL.
    async fn sync_healed(&mut self, idx: usize) {
        let (tenant, id) = (self.model.cells[idx].tenant, self.model.cells[idx].cell);
        let mut cli = self.control_healed(self.model.cells[idx].owner).await;
        let healing = madsim::time::Instant::now();
        while let Err(status) = cli.sync_cell(SyncCellRequest { tenant, cell: id }).await {
            assert!(
                healing.elapsed() < HEALED_WITHIN,
                "cell syncs not, healed ({status}): {:?}",
                self.model.cells[idx]
            );
            madsim::time::sleep(AGAIN_AFTER).await;
        }
        self.model.cells[idx].promote_all_to_cold();
        let cell = CellId { tenant, id };
        let healing = madsim::time::Instant::now();
        loop {
            let head = self.head_healed(cell).await.expect("a synced cell has a head");
            let Some(peer) = head.wal_peer else { return };
            assert!(
                healing.elapsed() < HEALED_WITHIN,
                "cell {cell}, closed and synced, still has Peer WAL {peer:?}: {:?}",
                self.model.cells[idx]
            );
            madsim::time::sleep(AGAIN_AFTER).await;
        }
    }

    /// Holds the collector to its two promises, the cluster quiet: its sweeps leave nothing that no
    /// live cell needs ([`bucket_cell::testing::uncollected`]), and every cell and version reads
    /// back after them.
    async fn verify_gc_quiet(&mut self) {
        for idx in 0..self.model.cells.len() {
            self.drop_left_copies(idx).await;
        }
        // No writer left, nor anything of one in flight: each host drained, then down.
        for h in 1..=self.host_count() {
            let drained = self.cluster.drain_host(h, DRAINED_WITHIN).await;
            drained.unwrap_or_else(|err| panic!("host {h} drains not, healed: {err}"));
            self.cluster.crash_host(h, false, false).await;
            self.model.on_host_crash(h, false, 0);
        }
        let bucket = self.cluster.bucket.clone();
        let sweeping = self.cluster.collector_handle().spawn(async move {
            // The pins of readers that died with their hosts, which go stale by the clock.
            let listed = bucket_cell::bucket::list(&*bucket, "").await;
            let pinned = listed.expect("listing a healed bucket").iter().any(|meta| {
                let kind = bucket_cell::layout::kind(&meta.key);
                matches!(kind, bucket_cell::layout::Kind::ReaderPin { .. })
            });
            if pinned {
                let stale = Duration::from_millis(bucket_cell::reader_pin::PIN_STALE + 1);
                madsim::time::sleep(stale).await;
            }
            let swept = bucket_cell::testing::collect_until_quiet(&*bucket).await;
            swept.expect("the collector's last sweeps, the bucket healed");
            bucket_cell::testing::uncollected(&*bucket).await
        });
        let left = sweeping.await.expect("the collector's node lives");
        assert!(left.is_empty(), "the collector's last sweeps left garbage: {left:#?}");

        for h in 1..=self.host_count() {
            self.start_host(h).await;
        }
        for idx in 0..self.model.cells.len() {
            self.verify_surviving_cell(idx).await;
            self.verify_versions(idx).await;
        }
        self.observer().milestone("gc_quiet_verified");
    }

    /// Drops what cell `idx` left on hosts it is on no more, as its manager must: a host drains
    /// only once the bucket has every commit on its disk, which it will never take from a copy that
    /// the cell moved on from.
    async fn drop_left_copies(&mut self, idx: usize) {
        let cell = self.model.cells[idx].clone();
        if cell.is_ephemeral() {
            return;
        }
        for h in (1..=self.host_count()).filter(|&h| cell.deleted || h != cell.owner) {
            let mut cli = self.control_healed(h).await;
            let healing = madsim::time::Instant::now();
            loop {
                let dropping = DropCellRequest { tenant: cell.tenant, cell: cell.cell };
                match cli.drop_cell(dropping).await {
                    Ok(_) => {
                        self.model.cells[idx].copy_gone(h);
                        break self.observer().milestone("final_left_copy_dropped");
                    }
                    Err(status) if status.code() == tonic::Code::NotFound => break,
                    Err(status) => {
                        assert!(
                            healing.elapsed() < HEALED_WITHIN,
                            "host {h} drops not the copy left there, healed ({status}): {cell:?}"
                        );
                        // One of when the cell was ephemeral, whose source died as it handed it
                        // over: ending the migration tells the source, and removes the copy. The
                        // next drop tells whether it did.
                        let ending =
                            AbortEphemeralMigrationRequest { tenant: cell.tenant, cell: cell.cell };
                        let _ = cli.abort_ephemeral_migration(ending).await;
                    }
                }
                madsim::time::sleep(AGAIN_AFTER).await;
            }
        }
    }

    /// Reads every version of cell `idx` the model knows is there.
    async fn verify_versions(&mut self, idx: usize) {
        let cell = self.model.cells[idx].clone();
        // A Memory cell's versions are opened by forking them, not by a reader.
        if cell.deleted || cell.maybe_deleted || cell.kind == super::SimCellKind::Memory {
            return;
        }
        for version in cell.versions.iter().filter(|v| !v.dropped && !v.maybe_dropped) {
            let healing = madsim::time::Instant::now();
            let reader = loop {
                match self.open_version_on(cell.owner, idx, version).await {
                    Ok(reader) => break reader,
                    // Its bucket may hold a request for longer than an opening is given.
                    Err(Errno::ETIMEDOUT) if healing.elapsed() < HEALED_WITHIN => {}
                    Err(errno) => panic!(
                        "version {} of cell {} opens not, healed: {errno:?}",
                        version.id, cell.cell
                    ),
                }
            };
            let served = verify_live_reader(&self.cluster, reader, true).await;
            assert!(served, "a healed host died as a version was read");
            self.observer().milestone("final_version_verified");
        }
    }
}
