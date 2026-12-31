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
use super::executor::{ExecCtx, STEP_RPC_TIMEOUT, verify_extents_on_guest, verify_live_reader};
use super::model::{CellModel, Ending, Publicness, VersionSnapshot, is_loss_error, says_wal_held};
use super::moves::Place;
use super::observer::{CoverageReport, Outcome};
use super::reopening::left_over_except;
use bucket_cell::layout::{CellId, Head, WalPeer};
use cladefs::cladefsd::control::proto::cladefsd_client::CladefsdClient;
use cladefs::cladefsd::control::proto::{
    DecommissionHostRequest, DeleteCellRequest, DropCellRequest, ListDisksRequest,
    SetDiskLimitRequest, SetMemoryLimitRequest, ShredCellRequest, SyncCellRequest,
};
use cladefs::cladefsd::guest::Guest;
use cladefs_core::Errno;
use fuzz_engine::StateTrace;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

/// How long anything may take once every fault is healed: well past a take's wait for a lease of a
/// host that died, and the hold of a request the bucket may still get from one
/// ([`bucket_cell::object_bucket::ZOMBIE_HOLD`]).
pub(super) const HEALED_WITHIN: Duration =
    Duration::from_secs(3 * bucket_cell::object_bucket::ZOMBIE_HOLD.as_secs() + 60);
/// How long a host may keep the directory of a cell that was not made or not moved there, healed: a
/// pre-copy's whose source is gone it keeps for as long as the source may come back, and looks four
/// times in that.
const LEFT_WITHIN: Duration =
    Duration::from_secs(cladefs::cladefsd::migration::IDLE.as_secs() * 5 / 4 + 60);
/// How long between tries.
pub(super) const AGAIN_AFTER: Duration = Duration::from_millis(200);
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
            let persistent = |head: &Head| head.ephemeral_owner.is_none();
            if emptied && head.as_ref().is_some_and(persistent) {
                break;
            }
            assert!(
                healing.elapsed() < LEFT_WITHIN,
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
/// directory of no cell but those `told` to a caller, and the bucket no live head of any other
/// (board 19989).
pub async fn untold_cleared(cluster: &Cluster, host: u8, told: &BTreeSet<CellId>) {
    let healing = madsim::time::Instant::now();
    let node = cluster.host_node(host);
    loop {
        let kept = &cells_on(node) - told;
        let headed = untold_headed(cluster, told).await;
        if kept.is_empty() && headed.is_empty() {
            return;
        }
        let kept = files_of(node, &kept);
        assert!(
            healing.elapsed() < LEFT_WITHIN,
            "host {host}, healed, told nobody of the cells it keeps ({kept:?}), nor of those the \
             bucket has a live head of ({headed:?})"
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

impl ExecCtx {
    /// Heals every fault, then verifies every pinned reader, every cell and, if the schedule says
    /// so, that the collector leaves no garbage and takes nothing live.
    pub(super) async fn heal_and_verify(mut self) -> (Cluster, CoverageReport, StateTrace) {
        self.heal().await;
        // First of all: what still lands takes a cell from under whatever reads it.
        for idx in 0..self.model.cells.len() {
            Box::pin(self.settle_ending(idx)).await;
        }
        // Wait for every live host's `events` poller to observe every published `CellShredded`
        // event before the healed reopen check runs with no unpolled-shred allowance.
        self.wait_shred_propagated().await;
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
        Box::pin(self.evacuate()).await;
        self.decommission_lost_hosts().await;
        for idx in 0..self.model.cells.len() {
            Box::pin(self.verify_surviving_cell(idx)).await;
            Box::pin(self.verify_versions(idx)).await;
        }

        self.verify_nothing_left_over().await;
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
        self.bring_disks_back().await;
        self.healed = true;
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
            self.restart_short_of_a_disk(h).await;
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
    async fn restart_short_of_a_disk(&mut self, host: u8) {
        let mut cli = self.control_healed(host).await;
        let disks =
            cli.list_disks(ListDisksRequest {}).await.expect("listing a healed host's disks");
        // One that never opened is of no device.
        if disks.into_inner().disks.iter().all(|disk| !disk.device.is_empty()) {
            return;
        }
        self.stop_process(host).await;
        self.observer().milestone("daemon_restarted_for_its_disk");
    }

    /// Ends some of the hosts as a rolling update ends pods, one after another: drained, and their
    /// disks gone with them if they drained cleanly, new ones in their places. Before anything syncs
    /// the cells, or opens those that nobody opened since they moved: what the bucket lacks of them
    /// is the hosts' to upload.
    async fn evacuate(&mut self) {
        // A take that its caller gave up on may be under way still: what a host answers beside it is
        // to be seen as the cells are read back.
        if self.model.cells.iter().any(|cell| !cell.deleted && cell.contested) {
            return;
        }
        for idx in 0..self.model.cells.len() {
            assert!(self.settle(idx, true).await, "a healed hand-over is settled");
        }
        // Decommission already-lost boot IDs and end their ephemeral heads before checking
        // leftovers: a target with a staged copy waits while the head still names the dead boot.
        if !self.cluster.lost_ephemeral_incarnations.is_empty() {
            self.decommission_lost_hosts().await;
            if !self.cluster.is_collecting() {
                self.collected().await;
            }
        }
        // Before any host's disk is wiped: each clears what failed makings left with no restart.
        // Persistent cells whose source lost its disk have not been taken yet (taking happens in
        // `verify_surviving_cell`), so ONLY a genuinely still-pending offer (`staged.swaps >=
        // head.swaps`, matching `copies::fate`'s `Fate::Wait`) may remain until taken. Preserve
        // any host holding such a pending copy through evacuation so the final strict
        // `verify_nothing_left_over()` verifies cleanup on the running daemon without restart
        // (review #2118 #8485).
        let lost_disk_cells: Vec<CellId> = self
            .model
            .cells
            .iter()
            .filter(|c| !c.deleted && !c.is_ephemeral() && c.disk_lost)
            .map(|c| CellId { tenant: c.tenant, id: c.cell })
            .collect();
        let mut pending_heads = BTreeMap::new();
        for cell in lost_disk_cells {
            if let Some(head) = self.head_healed(cell).await
                && !head.deleted()
            {
                pending_heads.insert(cell, head.swaps);
            }
        }
        let hosts_with_pending_staged = self.verify_nothing_left_over_except(&pending_heads).await;
        for h in 1..=self.host_count() {
            // An ephemeral cell goes with its host's disk, and would be read back no more.
            let mut cells = self.model.cells.iter().filter(|cell| !cell.deleted);
            let has_ephemeral = cells.any(|cell| cell.is_ephemeral() && cell.owner == h);
            if has_ephemeral
                || hosts_with_pending_staged.contains(&h)
                || madsim::rand::random::<bool>()
            {
                continue;
            }
            // One that can't upload all it has says so, healed or not: a cell's commits lost as it
            // closed, or left in a Peer WAL that is.
            let drained = self.drain_and_stop(h, DRAINED_WITHIN, true, false).await;
            self.observer().milestone(match drained {
                Ok(()) => "final_host_evacuated",
                Err(_) => "final_host_kept_its_disk",
            });
            self.start_host(h).await;
            self.serving_healed(h).await;
        }
    }

    /// Decommissions each host lost with its disk, as its operator must: that ends the heads of the
    /// ephemeral cells lost with it, and of no other cell, each of which is read back after this.
    async fn decommission_lost_hosts(&mut self) {
        for incarnation in self.cluster.lost_ephemeral_incarnations.clone() {
            self.decommissioned.insert(incarnation);
            let healing = madsim::time::Instant::now();
            loop {
                let request = DecommissionHostRequest { incarnation, none_ok: true };
                match self.control_healed(1).await.decommission_host(request).await {
                    Ok(_) => break,
                    Err(err) => assert!(
                        healing.elapsed() < HEALED_WITHIN,
                        "incarnation {incarnation:x} is decommissioned not, healed: {err}"
                    ),
                }
                madsim::time::sleep(AGAIN_AFTER).await;
            }
        }
    }

    /// Whether cell `idx`, taken for lost with its host's disk, moved after all: its target had a
    /// whole copy by then, and finished without its source. Its host decommissioned, its head ends
    /// unless it moved before, and either is for good.
    async fn moved_after_all(&mut self, idx: usize) -> bool {
        let healing = madsim::time::Instant::now();
        loop {
            let place = self.place_of(idx).await;
            match place {
                Some(Place::Gone) => {
                    self.observer().milestone("final_ephemeral_lost");
                    return false;
                }
                Some(Place::Here(host)) => {
                    self.model.cells[idx].moved_from_a_lost_disk();
                    self.note_ephemeral_moved(idx, host);
                    self.observer().milestone("final_moved_from_a_lost_disk");
                    return true;
                }
                _ => {}
            }
            if healing.elapsed() >= HEALED_WITHIN {
                let head = self.head_of(idx).await;
                panic!(
                    "cell {idx}, its host decommissioned, has a head still: {place:?}, {head:?}"
                );
            }
            if !self.cluster.is_collecting() {
                self.collected().await;
            }
            madsim::time::sleep(AGAIN_AFTER).await;
        }
    }

    /// A pass of the collector, beside whatever the hosts do.
    async fn collected(&self) {
        let bucket = self.cluster.bucket.clone();
        let pass = self.cluster.collector_handle().spawn(async move {
            bucket_cell::collector::Collector::new().collect(&*bucket, 1).await.map(drop)
        });
        let passed = pass.await.expect("the collector's node lives");
        passed.expect("a pass of the collector, the bucket healed");
    }

    /// No host keeps what a making or a hand-over that failed left on its disks: healed, each clears
    /// it with no restart (board 19734).
    async fn verify_nothing_left_over(&mut self) {
        self.verify_nothing_left_over_except(&BTreeMap::new()).await;
    }

    async fn verify_nothing_left_over_except(
        &mut self,
        pending_heads: &BTreeMap<CellId, u64>,
    ) -> BTreeSet<u8> {
        let healing = madsim::time::Instant::now();
        let mut hosts_with_pending_staged = BTreeSet::new();
        for h in 1..=self.host_count() {
            let node = Cluster::node_handle(self.cluster.host_node(h));
            let host_boot_id = self.incarnation(h).unwrap_or(0);
            let mut kept = false;
            loop {
                let (left, had_exempted) = left_over_except(&node, pending_heads, host_boot_id)
                    .await
                    .unwrap_or_else(|err| panic!("host {h}: {err}"));
                if left.is_empty() {
                    if kept && !self.cluster.config.peers {
                        self.observer().milestone("final_leftover_swept_without_peers");
                    }
                    if had_exempted {
                        hosts_with_pending_staged.insert(h);
                    }
                    break;
                }
                kept = true;
                let waited = healing.elapsed();
                assert!(waited < LEFT_WITHIN, "host {h}, healed, keeps {left:#?}");
                madsim::time::sleep(AGAIN_AFTER).await;
            }
        }
        hosts_with_pending_staged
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

    /// Waits for `host`, healed, to serve VM processes: one just started boots first.
    async fn serving_healed(&self, host: u8) {
        let healing = madsim::time::Instant::now();
        while !self.cluster.state.daemon(host).is_some_and(|daemon| daemon.serving()) {
            assert!(healing.elapsed() < STARTED_WITHIN, "host {host} serves no VM, healed");
            madsim::time::sleep(AGAIN_AFTER).await;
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
        self.close_open_guest_for_cell(self.model.cells[idx].cell).await;
        // A cell on its way to another host is not deleted from under it: that is ended first.
        assert!(self.settle(idx, true).await, "a healed hand-over is settled");
        let cell = self.model.cells[idx].clone();
        if cell.deleted {
            if ending == Ending::Shred {
                self.forget_shredded(cell.cell).await;
            }
            if !cell.lost {
                self.observer().milestone("final_ending_landed");
            }
            return;
        }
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
                    if ending == Ending::Shred {
                        self.model.cells[idx].shred_unsure = true;
                    }
                    return self.observer().milestone("final_ending_over");
                }
                Err(status) => status,
            };
            // The cell is another host's, or another token's, by its head: neither this call nor the
            // one before it ends it. A shredding is of any token's.
            let fenced = cell.contested && refused.message().contains("ESTALE");
            if ending == Ending::Delete && fenced {
                return self.observer().milestone("final_ending_fenced");
            }
            assert!(
                healing.elapsed() < HEALED_WITHIN,
                "{ending:?} answers not, healed ({refused}): {cell:?}"
            );
            madsim::time::sleep(AGAIN_AFTER).await;
        }
        match ending {
            Ending::Delete => {
                self.model.cells[idx].deleted = true;
                self.observer().milestone("final_deletion_settled");
            }
            Ending::Shred => {
                self.on_shred_acknowledged(idx, cell.owner);
                // What was written, or forked from it, since it was first asked.
                self.forget_shredded(cell.cell).await;
                self.observer().milestone("final_shredding_settled");
            }
        }
    }

    /// Waits for every live host to drop KEKs of every cell whose shredding was published
    /// (`cell.shredded`), bounding `events` propagation after faults heal.
    async fn wait_shred_propagated(&self) {
        let published: BTreeSet<CellId> = self
            .model
            .cells
            .iter()
            .filter(|c| c.shredded)
            .map(|c| CellId { tenant: c.tenant, id: c.cell })
            .collect();
        if published.is_empty() {
            return;
        }
        const EVENTS_PROPAGATE_WITHIN: Duration = Duration::from_secs(15);
        let waiting = madsim::time::Instant::now();
        loop {
            let mut still_kept = Vec::new();
            for h in 1..=self.host_count() {
                let Some(daemon) = self.cluster.state.daemon(h).filter(|d| d.serving()) else {
                    continue;
                };
                for (cell, generation, _) in daemon.held().keks {
                    if published.contains(&cell) {
                        still_kept.push((h, cell, generation));
                    }
                }
            }
            if still_kept.is_empty() {
                return;
            }
            assert!(
                waiting.elapsed() < EVENTS_PROPAGATE_WITHIN,
                "healed hosts kept KEKs of published shredded cells past \
                 {EVENTS_PROPAGATE_WITHIN:?}: {still_kept:?}"
            );
            madsim::time::sleep(AGAIN_AFTER).await;
        }
    }

    /// Holds cell `idx` against the model: everything told durable reads back, everything told
    /// freed stays so, and it syncs, which leaves nothing in a Peer WAL.
    async fn verify_surviving_cell(&mut self, idx: usize) {
        assert!(self.settle(idx, true).await, "a healed hand-over is settled");
        if self.model.cells[idx].lost && !self.moved_after_all(idx).await {
            return;
        }
        if !self.model.cells[idx].deleted && self.model.cells[idx].is_ephemeral() {
            self.verify_ephemeral_cell(idx).await;
        }
        let cell = self.model.cells[idx].clone();
        let id = CellId { tenant: cell.tenant, id: cell.cell };
        let head = self.head_healed(id).await;
        let gone = head.as_ref().is_none_or(|head| head.deleted() || head.shredded);
        if cell.deleted {
            assert!(gone, "cell {id} was told deleted, its head lives: {head:?}");
            return self.observer().milestone("final_cell_deleted");
        }
        if gone && cell.maybe_deleted {
            return self.observer().milestone("final_cell_maybe_deleted");
        }
        if cell.is_ephemeral() {
            return assert!(!gone, "LOST CELL {id}, ephemeral: its head is {head:?}");
        }
        if gone {
            assert!(!cell.told_durable(), "LOST CELL {id}: told durable, its head is {head:?}");
            if cell.needs_reopen || !cell.surely_its_owners() {
                // Its host lost, or its taking unsure, before anything told it durable.
                return self.observer().milestone("final_cell_never_durable");
            }
        }
        let guest = self.reopen_healed(idx).await;
        self.verify_healed(idx, guest).await;
        self.sync_healed(idx).await;
        self.observer().milestone("final_cell_verified");
    }

    /// Reads all the model knows of cell `idx` through `guest`, and closes it.
    pub(super) async fn verify_healed(&mut self, idx: usize, guest: Guest) {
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
    pub(super) async fn open_healed(&mut self, idx: usize) -> Result<Guest, Errno> {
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
        // Track continuous `EBUSY` openings so a dead backup peer hold is recognized only after
        // outlasting the full `HEALED_WITHIN` window, resetting on any concrete non-`EBUSY` error
        // while tolerating a transient `no answer` timeout at the end of a busy streak.
        let mut busy_since: Option<madsim::time::Instant> = None;
        loop {
            let token = self.model.alloc_token();
            let taken = self.take_or_place(idx, host, token, false).await;
            let refused = match taken.map_err(|why| why.refused) {
                Ok(()) => {
                    self.model.cells[idx].taken(host, token, false);
                    match self.open_guest_on_cell(idx).await {
                        Ok(guest) => return Ok(guest),
                        Err(Errno::EBUSY) => {
                            let since = *busy_since.get_or_insert_with(madsim::time::Instant::now);
                            if since.elapsed() >= HEALED_WITHIN
                                && self.dead_peer(idx).await.is_some()
                            {
                                return Err(WalHeld);
                            }
                            format!("opening: {:?}", Errno::EBUSY)
                        }
                        // Placed on a copy that is a public base, which no writer opens: its
                        // manager, who wants it written, drops the copy and has the cell made there
                        // again. All that an owner's copy holds is uploaded before.
                        Err(Errno::EPERM) if self.model.cells[idx].public() != Publicness::No => {
                            busy_since = None;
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
                        Err(errno) => {
                            busy_since = None;
                            format!("opening: {errno:?}")
                        }
                    }
                }
                Err(Some(status)) => {
                    busy_since = None;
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
            if let Some(since) = busy_since {
                if since.elapsed() >= HEALED_WITHIN && self.dead_peer(idx).await.is_some() {
                    return Err(WalHeld);
                }
                // Give a continuous `EBUSY` streak enough room past `HEALED_WITHIN` to complete
                // its full `HEALED_WITHIN` duration even if it began after an earlier retry.
                let busy_budget = HEALED_WITHIN + STEP_RPC_TIMEOUT;
                assert!(
                    since.elapsed() < busy_budget && healing.elapsed() < HEALED_WITHIN * 2,
                    "cell not taken on host {host}, healed ({refused}): {:?}",
                    self.model.cells[idx]
                );
            } else {
                assert!(
                    healing.elapsed() < HEALED_WITHIN,
                    "cell not taken on host {host}, healed ({refused}): {:?}",
                    self.model.cells[idx]
                );
            }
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
        // The hosts that dropped one go on, with whatever they remember of it.
        for idx in 0..self.model.cells.len() {
            self.verify_versions(idx).await;
        }
        // No writer left, nor anything of one in flight: each host drained, then down.
        for h in 1..=self.host_count() {
            let drained = self.drain_and_stop(h, DRAINED_WITHIN, false, false).await;
            drained.unwrap_or_else(|err| panic!("host {h} drains not, healed: {err}"));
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
        for h in 1..=self.host_count() {
            self.serving_healed(h).await;
        }
        // Stopping every host above ended their per-boot IDs, so decommission them before
        // `verify_surviving_cell` waits for any lost ephemeral heads to be collected.
        self.decommission_lost_hosts().await;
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
                    Err(status) => assert!(
                        healing.elapsed() < HEALED_WITHIN,
                        "host {h} drops not the copy left there, healed ({status}): {cell:?}"
                    ),
                }
                madsim::time::sleep(AGAIN_AFTER).await;
            }
        }
    }

    /// Reads every version of cell `idx` that its manager was told of and its head names, once the
    /// head names all it must, on every host: the bucket has it, and those the cell was on once must
    /// not look for it in a directory gone since (board 19968).
    async fn verify_versions(&mut self, idx: usize) {
        let cell = self.model.cells[idx].clone();
        // A Memory cell's versions are opened by forking them, not by a reader.
        if cell.deleted || cell.maybe_deleted || cell.kind == super::SimCellKind::Memory {
            return;
        }
        let named = self.versions_named(&cell).await;
        let told = |id: &u64| cell.versions.iter().any(|version| version.id == *id);
        let pruned = |version: &VersionSnapshot| {
            version.maybe_pruned.is_some() && !version.maybe_dropped && !named.contains(&version.id)
        };
        // The making that dropped it left a version, which its manager never heard of.
        if cell.late_keeps.contains_key(&cell.owner)
            && cell.versions.iter().any(pruned)
            && !named.iter().all(told)
        {
            self.observer().milestone("told_version_dropped_late");
        }
        let there = cell.versions.iter().filter(|version| named.contains(&version.id));
        let hosts = 1..=self.host_count();
        for (version, host) in there.flat_map(|v| hosts.clone().map(move |host| (v, host))) {
            self.serving_healed(host).await;
            let healing = madsim::time::Instant::now();
            let reader = loop {
                match self.open_version_on(host, idx, version).await {
                    Ok(reader) => break Some(reader),
                    // Its bucket may hold a request for longer than an opening is given.
                    Err(Errno::ETIMEDOUT) if healing.elapsed() < HEALED_WITHIN => {}
                    Err(errno) => {
                        // A drop that gave no answer may land only now.
                        let named = self.versions_named(&cell).await;
                        assert!(
                            !named.contains(&version.id),
                            "version {} of cell {} opens not on host {host}, healed: {errno:?}; its \
                             head names {named:?}",
                            version.id,
                            cell.cell
                        );
                        break None;
                    }
                }
            };
            let Some(reader) = reader else { continue };
            let served = verify_live_reader(&self.cluster, reader, true).await;
            assert!(served, "a healed host died as a version was read");
            self.observer().milestone("final_version_verified");
        }
    }

    /// The versions that `cell`'s head names, which what became of the cell must explain.
    async fn versions_named(&self, cell: &CellModel) -> Vec<u64> {
        let head = self.head_healed(CellId { tenant: cell.tenant, id: cell.cell }).await;
        let versions = head.map(|head| head.versions).unwrap_or_default();
        let named: Vec<u64> = versions.iter().map(|version| version.id).collect();
        if let Some(why) = cell.versions_unexplained(&named) {
            panic!(
                "cell {}'s head, healed: {why}: {versions:?}, of {:?}",
                cell.cell, cell.versions
            );
        }
        named
    }
}
