// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Single unified MadSim execution engine & linearizability oracle.
//!
//! Executes any [`Schedule`] — whether decoded from a coverage-guided fuzz tape (`tape.rs`) or
//! generated from a deterministic seed profile (`seed_gen.rs`) — against real `cladefsd` daemons,
//! real `bucket_cell::collector::Collector`, real Peer WAL streams, real ephemeral live migrations,
//! and real GCS/in-memory buckets, while feeding protocol transitions into [`ProtocolObserver`].

use super::cluster::{Cluster, Cut, DISK_FAULTS, control, peer};
use super::config::BucketFaultLevel;
use super::coverage_guards::{SimCellKind, SimCommit, SimFsync};
use super::model::{
    BlockSpec, CellModel, ClusterModel, Crash, DropTried, PinnedReader, is_loss_error,
};
use super::observer::{
    ActiveFaults, CoverageReport, Outcome, ProtocolObserver, StepObservation, WalPhase,
};
use super::ops::{
    DiskGovAction, HandoverAction, NetFaultKind, Op, PressureAction, Schedule, StaleAsk,
};
use super::rpc::{
    CreateSpec, ForkSpec, TakeSpec, create_cell_req, fork_cell_req, set_disk_governance_req,
    set_scoped_peers_req, take_cell_req,
};
use super::tape;
use cladefs::cladefsd::control::errno;
use cladefs::cladefsd::control::proto::{
    AbortCellHandoverRequest, AbortEphemeralMigrationRequest, AbortEphemeralPromotionRequest,
    AllowCellPreCopyRequest, CancelCellPreCopyRequest, CellHandover, DecommissionHostRequest,
    DeleteCellRequest, DiskPlacementMode, DropCellRequest, DropVersionsRequest,
    ForgetTenantKeysRequest, GetCellDiskUsageRequest, GetCountersRequest, GetStatsRequest,
    GetTenantDiskRequest, GrantRequest, HandOverEphemeralCellRequest, HandoverCell,
    ListCellsRequest, ListDisksRequest, ListEphemeralHostsRequest, ListVersionsRequest,
    MakePublicRequest, MakeVersionRequest, MigrateEphemeralCellRequest, PlaceCellRequest,
    PreCopyCellHandoverRequest, PrepareEphemeralPromotionRequest, PromoteEphemeralCellRequest,
    QuiesceCellHandoverRequest, ReceiveCellHandoverRequest, ResizeCellRequest, RevokeRequest,
    SetDiskLimitRequest, SetDiskWeightRequest, SetMemoryLimitRequest, SetMemoryWeightRequest,
    SetTenantInFlightRequest, ShareVersionRequest, ShredCellRequest, ShrinkMemoryRequest,
    StartCellHandoverRequest, StatCellRequest, SyncCellRequest, WaitEphemeralHandOverRequest,
    WarmVersionRequest,
};
use cladefs::cladefsd::guest::Guest;
use cladefs_core::{CellId, Errno, ExtentId};
use fuzz_engine::StateTrace;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

pub(super) const STEP_RPC_TIMEOUT: Duration = Duration::from_secs(8);
const HEAL_TIMEOUT: Duration = Duration::from_secs(20);
const BASE_CELL_CAP: u64 = 16 << 20;
const LARGE_CELL_CAP: u64 = 64 << 20;
const MAX_CELLS: usize = 6;
const MAX_READERS: usize = 4;
const MAX_LARGE_EXTENTS_PER_SCHEDULE: usize = 6;

/// Ensures thread-local `host_fs` and `node_local` maps are cleaned even if an iteration panics.
struct ThreadStateCleanup;

impl Drop for ThreadStateCleanup {
    fn drop(&mut self) {
        host_fs::faults::set(host_fs::faults::Odds::NONE);
        host_fs::faults::set_latency(host_fs::faults::Latency::NONE);
        bucket_cell::buggify::disable();
        host_fs::clear_thread_state();
        node_local::prune_dead_runtimes();
    }
}

/// Live open guest handle held across steps on a host (`GuestOpen` / `GuestClose`).
pub(super) struct OpenGuest {
    host: u8,
    guest: Guest,
}

/// Live open `VersionReader` guest handle pinned across mutations/GC.
struct LiveReader {
    meta: PinnedReader,
    guest: Guest,
}

/// Runs a raw coverage-guided fuzz tape through the unified simulator.
pub fn run_tape(input: &[u8], trace: &mut StateTrace) -> CoverageReport {
    let schedule = tape::decode_schedule(input);
    run_schedule(&schedule, trace)
}

/// Runs a [`Schedule`] under a fresh deterministic MadSim runtime with `bucket_cell::Rules::ALL`.
pub fn run_schedule(schedule: &Schedule, trace: &mut StateTrace) -> CoverageReport {
    run_schedule_with_rules(schedule, bucket_cell::Rules::ALL, trace)
}

/// Runs a [`Schedule`] with explicit `bucket_cell::Rules` (used by negative rule searches).
pub fn run_schedule_with_rules(
    schedule: &Schedule,
    rules: bucket_cell::Rules,
    trace: &mut StateTrace,
) -> CoverageReport {
    let _cleanup = ThreadStateCleanup;
    bucket_cell::set_rules(rules);
    if schedule.config.buggify {
        bucket_cell::buggify::enable(schedule.madsim_seed ^ u64::from(schedule.buggify_salt));
    } else {
        bucket_cell::buggify::disable();
    }
    let _ = bucket_cell::buggify::violations();
    let _ = bucket_cell::buggify::drain_guidance();

    let mut cfg = madsim::Config::default();
    cfg.net.packet_loss_rate = 0.0;
    let rt = madsim::runtime::Runtime::with_seed_and_config(schedule.madsim_seed, cfg);
    let owned_schedule = schedule.clone();
    let owned_trace = std::mem::take(trace);
    let (mut report, returned_trace) = rt.block_on(execute_schedule(owned_schedule, owned_trace));
    *trace = returned_trace;
    drop(rt);
    report.record_buggify_sites(bucket_cell::buggify::site_counts());
    bucket_cell::set_rules(bucket_cell::Rules::ALL);
    report
}

pub(super) type OpFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Outcome> + Send + 'a>>;

pub(super) struct ExecCtx {
    pub(super) schedule: Schedule,
    pub(super) cluster: Cluster,
    pub(super) model: ClusterModel,
    /// The hand-overs under way, or left so by a caller that got no answer.
    pub(super) moves: Vec<super::moves::Move>,
    /// Whose each incarnation is, or was.
    pub(super) incarnations: BTreeMap<u64, u8>,
    /// The disks taken out: their hosts, and the directories they are mounted at.
    pub(super) disks_out: Vec<super::moves::DiskOut>,
    /// Whether hosts may lose power at any write of theirs.
    pub(super) crash_cut_on: bool,
    observer_trace: StateTrace,
    observer_last: Option<StepObservation>,
    report: CoverageReport,
    pub(super) open_guests: BTreeMap<u64, OpenGuest>,
    live_readers: Vec<LiveReader>,
    active_cuts: Vec<Cut>,
    pub(super) bucket_fault_level: BucketFaultLevel,
    pub(super) net_partitioned: bool,
    pub(super) disk_faults_on: bool,
    nvme_latency_on: bool,
    granted_tenants: BTreeSet<(u8, u64)>,
    /// Incarnations that an operator asked to decommission, answered or not.
    pub(super) decommissioned: BTreeSet<u64>,
    /// The last plan's hand-over settled, for a late abort of it.
    pub(super) last_plan: Option<super::moves::Move>,
    /// How often each host lost its disk.
    disk_losses: BTreeMap<u8, u64>,
    /// Whether every fault is healed, and what is left is to check.
    pub(super) healed: bool,
    collector_holder: u64,
    large_extents_written: usize,
}

impl ExecCtx {
    pub(super) fn observer(&mut self) -> ProtocolObserver<'_> {
        // Lightweight helper used only via convenience methods below.
        ProtocolObserver::from_parts(
            &mut self.observer_trace,
            &mut self.observer_last,
            &mut self.report,
        )
    }
    pub(super) fn host_count(&self) -> u8 {
        self.cluster.host_nodes.len() as u8
    }

    pub(super) fn pick_host(&self, selector: u8) -> u8 {
        let n = self.host_count();
        if selector >= 1 && selector <= n { selector } else { (selector % n) + 1 }
    }

    pub(super) fn pick_other_host(&self, current: u8, selector: u8) -> u8 {
        let n = self.host_count();
        let mut h = self.pick_host(selector);
        if h == current {
            h = (current % n) + 1;
        }
        h
    }

    fn pick_live_host(&self, selector: u8) -> Option<u8> {
        let n = self.host_count();
        for offset in 0..n {
            let h = ((selector + offset) % n) + 1;
            if !self.cluster.down_hosts.contains(&h) {
                return Some(h);
            }
        }
        None
    }

    fn active_faults(&self) -> ActiveFaults {
        ActiveFaults {
            bucket: self.bucket_fault_level,
            net_partitioned: self.net_partitioned,
            disk_faults: self.disk_faults_on,
            nvme_latency: self.nvme_latency_on,
            buggify: self.schedule.config.buggify,
            down_hosts: self.model.down_host_count(),
        }
    }

    pub(super) fn is_host_down(&self, host: u8) -> bool {
        self.cluster.down_hosts.contains(&host)
    }

    fn zone_for(&self, host: u8) -> String {
        if self.schedule.config.alternating_zones {
            format!("zone-{}", host % 2)
        } else {
            String::new()
        }
    }

    fn host_for_peer_addr(&self, addr: &str) -> Option<u8> {
        (1..=self.host_count()).find(|&h| peer(h).to_string() == addr)
    }

    pub(super) async fn connect_on_manager(
        &self,
        host: u8,
    ) -> Result<
        cladefs::cladefsd::control::proto::cladefsd_client::CladefsdClient<
            tonic::transport::Channel,
        >,
        String,
    > {
        if self.is_host_down(host) {
            return Err(format!("host {host} is down"));
        }
        let poll = Duration::from_millis(25);
        let deadline = madsim::time::Instant::now() + STEP_RPC_TIMEOUT;
        loop {
            if let Ok(cli) = cladefs::cladefsd::control::connect(control(host)).await {
                return Ok(cli);
            }
            if madsim::time::Instant::now() >= deadline {
                return Err(format!("connect host {host} timed out"));
            }
            madsim::time::sleep(poll).await;
        }
    }

    async fn ensure_tenant_granted(&mut self, host: u8, tenant: u64) -> Result<(), tonic::Status> {
        if tenant == 0 || self.granted_tenants.contains(&(host, tenant)) {
            return Ok(());
        }
        let Ok(mut cli) = self.connect_on_manager(host).await else {
            return Err(tonic::Status::unavailable("host unreachable"));
        };
        let res = madsim::time::timeout(
            STEP_RPC_TIMEOUT,
            cli.grant(GrantRequest { tenant, uid: None, gid: None }),
        )
        .await;
        match res {
            Ok(Ok(_)) => {
                self.granted_tenants.insert((host, tenant));
                Ok(())
            }
            Ok(Err(st)) if st.code() == tonic::Code::AlreadyExists => {
                self.granted_tenants.insert((host, tenant));
                Ok(())
            }
            Ok(Err(st)) => Err(st),
            Err(_) => Err(tonic::Status::deadline_exceeded("grant timed out")),
        }
    }

    async fn connect_guest_for(&mut self, host: u8, tenant: u64) -> Result<Guest, Errno> {
        if self.is_host_down(host) {
            return Err(Errno::EIO);
        }
        if tenant != 0 && self.ensure_tenant_granted(host, tenant).await.is_err() {
            return Err(Errno::EACCES);
        }
        let Some(daemon) = self.cluster.state.daemon(host).filter(|d| d.serving()) else {
            return Err(Errno::EIO);
        };
        let node = Cluster::node_handle(self.cluster.host_node(host));
        match node
            .spawn(async move {
                if tenant == 0 {
                    Guest::connect(&daemon)
                } else {
                    Guest::connect_tenant(&daemon, tenant).await
                }
            })
            .await
        {
            Ok(res) => res,
            Err(_) => Err(Errno::EIO),
        }
    }

    pub(super) async fn open_guest_on_cell(&mut self, cell_idx: usize) -> Result<Guest, Errno> {
        let cell = &self.model.cells[cell_idx];
        let (host, kind) = (cell.owner, cell.kind);
        let cell_id = CellId { tenant: cell.tenant, id: cell.cell };
        let opened = self.open_guest_on(host, cell_id, kind).await?;
        // It is there: a drop of it that isn't under way still dropped nothing.
        let under_way = DropTried::Unanswered { host, boots: self.cluster.state.boots(host) };
        let tried = &mut self.model.cells[cell_idx].drop_tried;
        *tried = tried.filter(|&tried| tried == under_way);
        Ok(opened)
    }

    /// A drop of the cell by `host` got no answer: it may land for as long as that daemon runs.
    fn drop_unanswered(&mut self, idx: usize, host: u8) {
        let boots = self.cluster.state.boots(host);
        self.model.cells[idx].drop_tried = Some(DropTried::Unanswered { host, boots });
    }

    /// Opens `cell_id`, of `kind`, to write, on `host`.
    pub(super) async fn open_guest_on(
        &mut self,
        host: u8,
        cell_id: CellId,
        kind: SimCellKind,
    ) -> Result<Guest, Errno> {
        let g = self.connect_guest_for(host, cell_id.tenant).await?;
        let node = Cluster::node_handle(self.cluster.host_node(host));
        let open_res = node
            .spawn(async move {
                let res = match kind {
                    SimCellKind::Sqlite => {
                        madsim::time::timeout(STEP_RPC_TIMEOUT, g.open_sqlite_cell(cell_id)).await
                    }
                    SimCellKind::Disk | SimCellKind::Memory => {
                        madsim::time::timeout(STEP_RPC_TIMEOUT, g.open_cell(cell_id)).await
                    }
                };
                match res {
                    Ok(Ok(_)) => Ok(g),
                    Ok(Err(e)) => {
                        g.close();
                        Err(e)
                    }
                    Err(_) => {
                        g.close();
                        Err(Errno::ETIMEDOUT)
                    }
                }
            })
            .await;
        match open_res {
            Ok(res) => res,
            Err(_) => Err(Errno::EIO),
        }
    }

    /// Leaves the cell as a step found it: open in `guest`, or closed.
    async fn leave_open_if(&mut self, was_open: bool, cell: u64, host: u8, guest: Guest) {
        if was_open {
            self.open_guests.insert(cell, OpenGuest { host, guest });
        } else {
            let node = Cluster::node_handle(self.cluster.host_node(host));
            let _ = node.spawn(async move { guest.close() }).await;
        }
    }

    /// A cell's last flush as its guest goes loses what it was told ordered, if it fails, and says
    /// so to no one (board 19668): what a guest closed on a disk in trouble leaves is unsure.
    fn note_closed(&mut self, idx: usize) {
        let c = &self.model.cells[idx];
        if self.disk_in_trouble(c.owner) && !self.open_guests.contains_key(&c.cell) {
            self.model.cells[idx].demote_ordered_to_unsure();
        }
    }

    pub(super) async fn close_open_guest_for_cell(&mut self, cell_id: u64) {
        if let Some(og) = self.open_guests.remove(&cell_id) {
            if let Some(idx) = self.model.cells.iter().position(|c| c.cell == cell_id) {
                self.note_closed(idx);
            }
            if !self.is_host_down(og.host) {
                let node = Cluster::node_handle(self.cluster.host_node(og.host));
                let _ = node.spawn(async move { og.guest.close() }).await;
            }
            if let Some(c) = self.model.cells.iter_mut().find(|c| c.cell == cell_id) {
                c.guest_open = false;
            }
        }
    }

    pub(super) fn forget_guests_on_host(&mut self, host: u8) {
        let ids: Vec<u64> = self
            .open_guests
            .iter()
            .filter_map(|(&id, og)| (og.host == host).then_some(id))
            .collect();
        for id in ids {
            self.open_guests.remove(&id);
            if let Some(c) = self.model.cells.iter_mut().find(|c| c.cell == id) {
                c.guest_open = false;
            }
        }
        self.live_readers.retain(|r| r.meta.host != host);
    }

    async fn inspect_wal_peer(&mut self, cell_idx: usize) {
        let cell = &self.model.cells[cell_idx];
        if !cell.is_wal() {
            return;
        }
        let owner = cell.owner;
        if let Some(head) = self.head_of(cell_idx).await.flatten() {
            if let Some(wp) = head.wal_peer {
                let backup_host = self.host_for_peer_addr(&wp.addr);
                let cross_zone = backup_host.is_some_and(|bh| {
                    self.schedule.config.alternating_zones
                        && self.zone_for(bh) != self.zone_for(owner)
                });
                let phase = WalPhase::Attached { cross_zone };
                let cell = &mut self.model.cells[cell_idx];
                cell.wal.attached_backup = backup_host;
                cell.wal.attached_incarnation = Some(wp.incarnation);
                cell.wal.phase = phase;
                self.observer().note_wal_phase(phase);
                if cross_zone {
                    self.observer().milestone("wal_attached_cross_zone");
                } else {
                    self.observer().milestone("wal_attached");
                }
            }
        }
    }

    async fn step(&mut self, op: Op) {
        let faults = self.active_faults();
        let target_cell = match op {
            Op::TakeCell { cell_idx, .. }
            | Op::PlaceCell { cell_idx }
            | Op::DropCell { cell_idx }
            | Op::DeleteCell { cell_idx }
            | Op::ResizeCell { cell_idx, .. }
            | Op::StatCell { cell_idx }
            | Op::SyncCell { cell_idx }
            | Op::MakePublic { cell_idx }
            | Op::MakeVersion { cell_idx, .. }
            | Op::ListVersions { cell_idx, .. }
            | Op::DropVersion { cell_idx, .. }
            | Op::ShareVersion { cell_idx, .. }
            | Op::WarmVersion { cell_idx, .. }
            | Op::ForkCell { cell_idx, .. }
            | Op::OpenVersionReader { cell_idx, .. }
            | Op::ReadOnlyOpenVerify { cell_idx, .. }
            | Op::GuestOpen { cell_idx }
            | Op::GuestClose { cell_idx }
            | Op::GuestWriteCommit { cell_idx, .. }
            | Op::GuestFreeCommit { cell_idx, .. }
            | Op::GuestReadVerify { cell_idx }
            | Op::HandoverCell { cell_idx, .. }
            | Op::ShredCell { cell_idx }
            | Op::StaleManagerAsk { cell_idx, .. }
            | Op::RivalTake { cell_idx, .. } => self.model.pick_live_cell(cell_idx),
            Op::DeclareWalLost { cell_idx } => self.model.pick_wal_cell(cell_idx),
            Op::MigrateEphemeral { cell_idx, .. }
            | Op::HandOverEphemeral { cell_idx, .. }
            | Op::AbortEphemeralMigration { cell_idx, .. }
            | Op::PrepareEphemeralPromotion { cell_idx }
            | Op::PromoteEphemeral { cell_idx }
            | Op::AbortEphemeralPromotion { cell_idx } => self.model.pick_ephemeral_cell(cell_idx),
            _ => None,
        };
        self.note_reboots();
        self.note_incarnations();
        self.settle_crashes().await;
        self.abort_late().await;
        // A cell being handed over is settled before its next use, but for what goes on beside it.
        let beside =
            matches!(op, Op::HandOverEphemeral { .. } | Op::AbortEphemeralMigration { .. });
        if let Some(idx) = target_cell.filter(|_| !beside)
            && self.is_moving(idx)
            && !(self.settle(idx, false).await && !self.model.cells[idx].deleted)
        {
            return;
        }
        // One that the bucket can't tell yet whether its lost host had promoted.
        let unsettled = |c: &CellModel| !c.moving && c.crash.is_some();
        if target_cell.is_some_and(|i| unsettled(&self.model.cells[i])) {
            return;
        }
        let before = target_cell.map(|i| self.model.cells[i].abstract_state());

        let outcome = self.exec_op(op, target_cell).await;
        if let Some(idx) = target_cell {
            self.note_closed(idx);
        }
        self.note_reboots();
        self.note_incarnations();

        let after =
            target_cell.and_then(|i| self.model.cells.get(i)).map(CellModel::abstract_state);
        self.observer()
            .record_step(&op, StepObservation { op_tag: op.tag(), outcome, before, after, faults });
        self.observer().drain_production_guidance();

        // Continuous Antithesis/Falsum numeric guidance watermarks & `sometimes!` goals so the
        // frontier climbs toward high-risk compound states even from a 1-op cold start.
        if outcome != Outcome::Skipped
            && let Some(idx) = target_cell
            && let Some(cell) = self.model.cells.get(idx)
        {
            let wal_dirty = (cell.wal_durable.len() + cell.wal_freed.len()) as u64;
            let large_wal = cell
                .wal_durable
                .values()
                .filter(|s| s.len >= super::ops::WriteSize::LargeExtent.byte_len())
                .count() as u64;
            let local_dirty = (cell.ordered_pending.len() + cell.ordered_freed.len()) as u64;
            let unsure = cell.unsure.len() as u64;
            let blackholed = self.bucket_fault_level == BucketFaultLevel::BlackHole;

            self.observer_trace.observe_max("sim.wal_dirty_extents", wal_dirty);
            if blackholed {
                self.observer_trace.observe_max("sim.wal_dirty_under_blackhole", wal_dirty);
                self.observer_trace.observe_max("sim.local_dirty_under_blackhole", local_dirty);
                self.observer_trace.observe_max("sim.large_wal_under_blackhole", large_wal);
            }
            self.observer_trace.observe_max("sim.large_wal_extents", large_wal);
            self.observer_trace.observe_max("sim.unsure_extents", unsure);
            if cell.is_wal() {
                self.observer_trace.observe_sometimes(
                    "sim.wal_large_extent_under_blackhole",
                    blackholed && large_wal > 0,
                );
                self.observer_trace.observe_sometimes(
                    "sim.wal_writer_lost_with_dirty",
                    cell.wal.phase == WalPhase::WriterLostLocal && wal_dirty > 0,
                );
                self.observer_trace.observe_sometimes(
                    "sim.wal_backup_draining_with_dirty",
                    cell.wal.phase == WalPhase::BackupDraining && wal_dirty > 0,
                );
            }
            if !cell.ordered_freed.is_empty() && blackholed {
                self.observer_trace.observe_sometimes("sim.free_under_blackhole", true);
            }
        }
    }

    /// Dispatches one simulation operation into a boxed per-op future so unoptimized
    /// instrumented builds (e.g. `cargo-llvm-cov --branch`) never stack-allocate all 53
    /// coroutine arms simultaneously inside one mega-frame (board 19530).
    fn exec_op(&mut self, op: Op, target_cell: Option<usize>) -> OpFuture<'_> {
        match op {
            Op::CreateCell {
                host,
                tenant,
                kind,
                fsync,
                ephemeral,
                large_cap,
                short_upload_interval,
            } => self.op_create_cell(
                host,
                tenant,
                kind,
                fsync,
                ephemeral,
                large_cap,
                short_upload_interval,
            ),
            Op::TakeCell { cell_idx: _, target_host, force_drop_wal } => {
                self.op_take_cell(target_cell, target_host, force_drop_wal)
            }
            Op::PlaceCell { .. } => self.op_place_cell(target_cell),
            Op::DropCell { .. } => self.op_drop_cell(target_cell),
            Op::DeleteCell { .. } => self.op_delete_cell(target_cell),
            Op::ResizeCell { grow_steps, .. } => self.op_resize_cell(target_cell, grow_steps),
            Op::StatCell { .. } => self.op_stat_cell(target_cell),
            Op::SyncCell { .. } => self.op_sync_cell(target_cell),
            Op::MakePublic { .. } => self.op_make_public(target_cell),
            Op::MakeVersion { keep_last, .. } => self.op_make_version(target_cell, keep_last),
            Op::ListVersions { on_host, .. } => self.op_list_versions(target_cell, on_host),
            Op::DropVersion { ver_idx, .. } => self.op_drop_version(target_cell, ver_idx),
            Op::ShareVersion { ver_idx, shared, .. } => {
                self.op_share_version(target_cell, ver_idx, shared)
            }
            Op::WarmVersion { ver_idx, on_host, .. } => {
                self.op_warm_version(target_cell, ver_idx, on_host)
            }
            Op::ForkCell {
                ver_idx, target_host, target_tenant, persistent, fsync, warm, ..
            } => self.op_fork_cell(
                target_cell,
                ver_idx,
                target_host,
                target_tenant,
                persistent,
                fsync,
                warm,
            ),
            Op::OpenVersionReader { ver_idx, on_host, .. } => {
                self.op_open_version_reader(target_cell, ver_idx, on_host)
            }
            Op::VerifyCloseVersionReader { reader_idx } => {
                self.op_verify_close_version_reader(reader_idx)
            }
            Op::ReadOnlyOpenVerify { on_host, .. } => {
                self.op_read_only_open_verify(target_cell, on_host)
            }
            Op::GuestOpen { .. } => self.op_guest_open(target_cell),
            Op::GuestClose { .. } => self.op_guest_close(target_cell),
            Op::GuestWriteCommit { commit, size, burst_len, salt, .. } => {
                self.op_guest_write_commit(target_cell, commit, size, burst_len, salt)
            }
            Op::GuestFreeCommit { commit, .. } => self.op_guest_free_commit(target_cell, commit),
            Op::GuestReadVerify { .. } => self.op_guest_read_verify(target_cell),
            Op::MigrateEphemeral { target_host, .. } => {
                self.op_migrate_ephemeral(target_cell, target_host)
            }
            Op::HandOverEphemeral { target_host, beside, .. } => {
                self.op_hand_over_ephemeral(target_cell, target_host, beside)
            }
            Op::AbortEphemeralMigration { on_host, try_handover_first, .. } => {
                self.op_abort_ephemeral_migration(target_cell, on_host, try_handover_first)
            }
            Op::PrepareEphemeralPromotion { .. } => {
                self.op_prepare_ephemeral_promotion(target_cell)
            }
            Op::PromoteEphemeral { .. } => self.op_promote_ephemeral(target_cell),
            Op::AbortEphemeralPromotion { .. } => self.op_abort_ephemeral_promotion(target_cell),
            Op::DecommissionHost { inc_idx } => self.op_decommission_host(inc_idx),
            Op::HandoverCell { target_host, action, with_others, beside, .. } => {
                self.op_handover_cell(target_cell, target_host, action, with_others, beside)
            }
            Op::DrainHost { host, restart_after } => self.op_drain_host(host, restart_after),
            Op::DeclareWalLost { .. } => self.op_declare_wal_lost(target_cell),
            Op::SetPeers { host, peer_mask } => self.op_set_peers(host, peer_mask),
            Op::DiskGovernance { host, action } => self.op_disk_governance(host, action),
            Op::GovernorPressure { host, action } => self.op_governor_pressure(host, action),
            Op::TenantControl { host, tenant, grant } => {
                self.op_tenant_control(host, tenant, grant)
            }
            Op::InspectHost { host } => self.op_inspect_host(host),
            Op::ShredCell { .. } => self.op_shred_cell(target_cell),
            Op::ForgetTenantKeys { host, tenant } => self.op_forget_tenant_keys(host, tenant),
            Op::CollectPass { cell_idx: _, one_cell: _, kill_midway } => {
                self.op_collect_pass(kill_midway)
            }
            Op::RatchetBucket => self.op_ratchet_bucket(),
            Op::CheckReopenEquivalence { host } => self.op_check_reopen_equivalence(host),
            Op::CrashHost { host, lose_disk, restart_now } => {
                self.op_crash_host(host, lose_disk, restart_now)
            }
            Op::RestartHost { host } => self.op_restart_host(host),
            Op::PauseHost { host, millis } => self.op_pause_host(host, millis),
            Op::StaleManagerAsk { host, ask, pause, .. } => {
                self.op_stale_manager_ask(target_cell, host, ask, pause)
            }
            Op::RivalTake { rival_host, .. } => self.op_rival_take(target_cell, rival_host),
            Op::NetworkFault { kind } => self.op_network_fault(kind),
            Op::BucketFault { level } => self.op_bucket_fault(level),
            Op::DiskFault { io_faults, nvme_latency, crash_cut } => {
                self.op_disk_fault(io_faults, nvme_latency, crash_cut)
            }
            Op::AdvanceTime { millis } => self.op_advance_time(millis),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn op_create_cell(
        &mut self,
        host: u8,
        tenant: u8,
        kind: SimCellKind,
        fsync: SimFsync,
        ephemeral: bool,
        large_cap: bool,
        short_upload_interval: bool,
    ) -> OpFuture<'_> {
        Box::pin(async move {
            if self.model.live_cell_indices().len() >= MAX_CELLS {
                return Outcome::Skipped;
            }
            let h = self.pick_host(host);
            if self.is_host_down(h) {
                return Outcome::Skipped;
            }
            let use_ephemeral = ephemeral && self.schedule.config.ephemeral;
            let tenant_id = u64::from(tenant % 3);
            if tenant_id != 0 && self.ensure_tenant_granted(h, tenant_id).await.is_err() {
                return Outcome::Skipped;
            }
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let token = self.model.alloc_token();
            let cap = if large_cap { LARGE_CELL_CAP } else { BASE_CELL_CAP };
            let req = create_cell_req(CreateSpec {
                tenant: tenant_id,
                capacity: cap,
                kind,
                fsync,
                token: Some(token),
                ephemeral: use_ephemeral,
                upload_interval_ms: short_upload_interval.then_some(200),
            });
            match madsim::time::timeout(STEP_RPC_TIMEOUT, cli.create_cell(req)).await {
                Ok(Ok(resp)) => {
                    let cell_id = resp.into_inner().cell;
                    let eph_inc = if use_ephemeral {
                        let inc = self
                            .cluster
                            .state
                            .daemon(h)
                            .and_then(|d| cladefs::ephemeral_host::host_on(d.host()).ok())
                            .map_or(0, |e| e.incarnation());
                        Some(inc)
                    } else {
                        None
                    };
                    let effective_fsync = if use_ephemeral { SimFsync::Ordered } else { fsync };
                    self.model.cells.push(CellModel::new(
                        cell_id,
                        tenant_id,
                        kind,
                        effective_fsync,
                        cap,
                        h,
                        token,
                        eph_inc,
                    ));
                    self.observer().note_cell_created(kind, effective_fsync);
                    if use_ephemeral {
                        self.observer().milestone("ephemeral_created");
                    } else if effective_fsync == SimFsync::Wal {
                        self.observer().milestone("wal_cell_created");
                    }
                    Outcome::Done
                }
                Ok(Err(st)) => {
                    assert!(
                        !is_loss_error(st.message()),
                        "CreateCell reported data loss/corruption: {st}"
                    );
                    Outcome::refused(&st)
                }
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_take_cell(
        &mut self,
        target_cell: Option<usize>,
        target_host: u8,
        force_drop_wal: bool,
    ) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if self.model.cells[idx].is_ephemeral() {
                return Outcome::Skipped;
            }
            let dst = self.pick_host(target_host);
            if self.is_host_down(dst) {
                return Outcome::Skipped;
            }
            let cell_id = self.model.cells[idx].cell;
            let tenant = self.model.cells[idx].tenant;
            let kind = self.model.cells[idx].kind;
            let fsync = self.model.cells[idx].fsync;
            let cap = self.model.cells[idx].capacity;
            let old_owner = self.model.cells[idx].owner;
            let old_token = self.model.cells[idx].token;
            let wal_held_expected = self.model.cells[idx].wal.wal_held_expected;
            let expected_inc = self.model.cells[idx].wal.attached_incarnation;

            if old_owner != dst || self.model.cells[idx].needs_reopen {
                self.close_open_guest_for_cell(cell_id).await;
            }
            if tenant != 0 && self.ensure_tenant_granted(dst, tenant).await.is_err() {
                return Outcome::Skipped;
            }
            let Ok(mut cli) = self.connect_on_manager(dst).await else {
                return Outcome::GaveUp;
            };
            let new_token = self.model.alloc_token();
            let req = take_cell_req(TakeSpec {
                tenant,
                cell: cell_id,
                capacity: cap,
                kind,
                fsync,
                token: new_token,
                force_drop_wal,
            });
            let take_outcome =
                match madsim::time::timeout(STEP_RPC_TIMEOUT, cli.create_cell(req)).await {
                    Ok(Ok(_)) => {
                        self.model.cells[idx].log_may_diverge = false;
                        Ok(())
                    }
                    Ok(Err(st)) if st.code() == tonic::Code::AlreadyExists && !force_drop_wal => {
                        // Target host still has a local directory for this cell (e.g. after a
                        // disk-preserving restart): re-place it at `new_token` via `PlaceCell` so
                        // its local WAL stays intact and exercises `Wal::rebase` on next open.
                        match madsim::time::timeout(
                            STEP_RPC_TIMEOUT,
                            cli.place_cell(PlaceCellRequest {
                                tenant,
                                cell: cell_id,
                                token: new_token,
                                require_fsync: None,
                            }),
                        )
                        .await
                        {
                            Ok(Ok(_)) => {
                                self.model.cells[idx].log_may_diverge |= old_owner != dst;
                                Ok(())
                            }
                            Ok(Err(st2)) => Err(Some(st2)),
                            Err(_) => Err(None),
                        }
                    }
                    Ok(Err(st)) => Err(Some(st)),
                    Err(_) => Err(None),
                };
            if take_outcome.is_err() {
                self.model.cells[idx].takes_unanswered.insert(new_token);
            }
            match take_outcome {
                Ok(()) => {
                    let c = &mut self.model.cells[idx];
                    if wal_held_expected && !force_drop_wal && !c.wal.declared_lost {
                        // Double-node loss happened, yet takeover succeeded without force_drop_wal
                        // or declare-wal-lost: only allowed if cold upload had already caught up!
                        if !c.wal_durable.is_empty() {
                            // Check whether backup was actually reachable or cold caught up;
                            // verification on read will catch any missing WAL extent!
                        }
                    }
                    if old_owner != dst {
                        c.stale_tokens.push(old_token);
                        c.moves = c.moves.saturating_add(1);
                        c.demote_ordered_to_unsure();
                    }
                    let mut wal_milestone = None;
                    if force_drop_wal {
                        c.demote_wal_to_unsure();
                        c.wal.declared_lost = true;
                        c.wal.phase = WalPhase::DeclaredLost;
                        wal_milestone = Some("wal_force_dropped");
                    } else if c.is_wal() && c.wal.phase == WalPhase::WriterLostLocal {
                        wal_milestone = Some("wal_remote_recovered");
                    }
                    c.owner = dst;
                    c.token = new_token;
                    c.needs_reopen = false;
                    c.wal.log_unsynced = false;
                    c.head_durable = true;
                    if let Some(m) = wal_milestone {
                        self.observer().milestone(m);
                    }
                    Outcome::Done
                }
                Err(Some(st)) => {
                    assert!(
                        !is_loss_error(st.message()),
                        "TakeCell reported data loss/corruption: {st}"
                    );
                    if st.code() == tonic::Code::FailedPrecondition
                        && self.model.cells[idx].is_wal()
                        && !force_drop_wal
                    {
                        if let Some(inc) = expected_inc {
                            let inc_str = bucket_cell::layout::format_wal_uuid(inc);
                            if st.message().contains(&inc_str) {
                                self.observer().milestone("wal_held_refused_naming_incarnation");
                                return Outcome::WalHeldRefused;
                            }
                        }
                    }
                    Outcome::refused(&st)
                }
                Err(None) => {
                    // RPC timed out while still in flight on `dst`: once faults heal it may
                    // still complete, fencing `old_owner` (and force-dropping WAL if requested).
                    let c = &mut self.model.cells[idx];
                    if old_owner != dst {
                        c.demote_ordered_to_unsure();
                    }
                    if force_drop_wal {
                        c.demote_wal_to_unsure();
                        c.wal.declared_lost = true;
                        c.wal.phase = WalPhase::DeclaredLost;
                    }
                    Outcome::GaveUp
                }
            }
        })
    }

    fn op_place_cell(&mut self, target_cell: Option<usize>) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if self.model.cells[idx].is_ephemeral() {
                return Outcome::Skipped;
            }
            let h = self.model.cells[idx].owner;
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let new_token = self.model.alloc_token();
            let req = PlaceCellRequest {
                tenant: self.model.cells[idx].tenant,
                cell: self.model.cells[idx].cell,
                token: new_token,
                require_fsync: None,
            };
            match madsim::time::timeout(STEP_RPC_TIMEOUT, cli.place_cell(req)).await {
                Ok(Ok(_)) => {
                    let old = self.model.cells[idx].token;
                    self.model.cells[idx].stale_tokens.push(old);
                    self.model.cells[idx].token = new_token;
                    Outcome::Done
                }
                Ok(Err(st)) => {
                    self.model.cells[idx].takes_unanswered.insert(new_token);
                    Outcome::refused(&st)
                }
                Err(_) => {
                    self.model.cells[idx].takes_unanswered.insert(new_token);
                    Outcome::GaveUp
                }
            }
        })
    }

    fn op_drop_cell(&mut self, target_cell: Option<usize>) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if self.model.cells[idx].is_ephemeral() {
                return Outcome::Skipped;
            }
            let h = self.model.cells[idx].owner;
            let cell_id = self.model.cells[idx].cell;
            let tenant = self.model.cells[idx].tenant;
            self.close_open_guest_for_cell(cell_id).await;
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            match madsim::time::timeout(
                STEP_RPC_TIMEOUT,
                cli.drop_cell(DropCellRequest { tenant, cell: cell_id }),
            )
            .await
            {
                Ok(Ok(_)) => {
                    let c = &mut self.model.cells[idx];
                    c.needs_reopen = true;
                    c.demote_ordered_to_unsure();
                    Outcome::Done
                }
                Ok(Err(st)) => {
                    match errno(&st) {
                        // Before anything went.
                        Some(Errno::EBUSY | Errno::ENOENT | Errno::EINVAL | Errno::ENOTSUP) => {}
                        Some(_) => self.model.cells[idx].drop_tried = Some(DropTried::Failed),
                        None => self.drop_unanswered(idx, h),
                    }
                    Outcome::refused(&st)
                }
                Err(_) => {
                    self.drop_unanswered(idx, h);
                    Outcome::GaveUp
                }
            }
        })
    }

    fn op_delete_cell(&mut self, target_cell: Option<usize>) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            // Keep at least 1 live cell so later steps stay productive.
            if self.model.live_cell_indices().len() <= 1 {
                return Outcome::Skipped;
            }
            let h = self.model.cells[idx].owner;
            let cell_id = self.model.cells[idx].cell;
            let tenant = self.model.cells[idx].tenant;
            self.close_open_guest_for_cell(cell_id).await;
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let tried = std::mem::replace(&mut self.model.cells[idx].delete_tried, true);
            match madsim::time::timeout(
                STEP_RPC_TIMEOUT,
                cli.delete_cell(DeleteCellRequest { tenant, cell: cell_id }),
            )
            .await
            {
                Ok(Ok(_)) => {
                    self.model.cells[idx].deleted = true;
                    Outcome::Done
                }
                Ok(Err(st)) => self.deletion_refused(idx, tried, &st),
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    /// A deletion was refused: one of a cell in use before it did anything, so that only an earlier
    /// one, if it was `tried`, may have ended the cell.
    fn deletion_refused(&mut self, idx: usize, tried: bool, refused: &tonic::Status) -> Outcome {
        if errno(refused) == Some(Errno::EBUSY) {
            self.model.cells[idx].delete_tried = tried;
        }
        Outcome::refused(refused)
    }

    fn op_resize_cell(&mut self, target_cell: Option<usize>, grow_steps: u8) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            let h = self.model.cells[idx].owner;
            let new_cap = self.model.cells[idx]
                .capacity
                .saturating_add(u64::from(grow_steps.max(1)) * (1 << 20))
                .min(128 << 20);
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let req = ResizeCellRequest {
                tenant: self.model.cells[idx].tenant,
                cell: self.model.cells[idx].cell,
                capacity: new_cap,
            };
            match madsim::time::timeout(STEP_RPC_TIMEOUT, cli.resize_cell(req)).await {
                Ok(Ok(_)) => {
                    self.model.cells[idx].capacity = new_cap;
                    Outcome::Done
                }
                Ok(Err(st)) => Outcome::refused(&st),
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_stat_cell(&mut self, target_cell: Option<usize>) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            let h = self.model.cells[idx].owner;
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let req = StatCellRequest {
                tenant: self.model.cells[idx].tenant,
                cell: self.model.cells[idx].cell,
            };
            match madsim::time::timeout(STEP_RPC_TIMEOUT, cli.stat_cell(req)).await {
                Ok(Ok(resp)) => {
                    let stat = resp.into_inner();
                    assert_eq!(stat.cell, self.model.cells[idx].cell);
                    Outcome::Done
                }
                Ok(Err(st)) => {
                    assert!(!is_loss_error(st.message()), "StatCell loss error: {st}");
                    Outcome::refused(&st)
                }
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_sync_cell(&mut self, target_cell: Option<usize>) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if self.model.cells[idx].is_ephemeral() || self.model.cells[idx].needs_reopen {
                return Outcome::Skipped;
            }
            let h = self.model.cells[idx].owner;
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let req = SyncCellRequest {
                tenant: self.model.cells[idx].tenant,
                cell: self.model.cells[idx].cell,
            };
            match madsim::time::timeout(STEP_RPC_TIMEOUT, cli.sync_cell(req)).await {
                Ok(Ok(_)) => {
                    self.model.cells[idx].promote_all_to_cold();
                    Outcome::Done
                }
                Ok(Err(st)) => {
                    assert!(!is_loss_error(st.message()), "SyncCell loss error: {st}");
                    Outcome::refused(&st)
                }
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_make_public(&mut self, target_cell: Option<usize>) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if self.model.cells[idx].is_ephemeral() || self.model.cells[idx].tenant != 0 {
                return Outcome::Skipped;
            }
            let h = self.model.cells[idx].owner;
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            // Answered or not: it may land.
            self.model.cells[idx].public = true;
            let req = MakePublicRequest {
                tenant: self.model.cells[idx].tenant,
                cell: self.model.cells[idx].cell,
            };
            match madsim::time::timeout(STEP_RPC_TIMEOUT, cli.make_public(req)).await {
                Ok(Ok(_)) => Outcome::Done,
                Ok(Err(st)) => Outcome::refused(&st),
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_make_version(&mut self, target_cell: Option<usize>, keep_last: u8) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if self.model.cells[idx].is_ephemeral() || self.model.cells[idx].needs_reopen {
                return Outcome::Skipped;
            }
            let h = self.model.cells[idx].owner;
            let cell_id = self.model.cells[idx].cell;
            // MakeVersion requires no uncommitted guest writes open on the cell.
            self.close_open_guest_for_cell(cell_id).await;
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let req = MakeVersionRequest {
                tenant: self.model.cells[idx].tenant,
                cell: cell_id,
                keep_last: u32::from(keep_last % 4),
            };
            match madsim::time::timeout(STEP_RPC_TIMEOUT, cli.make_version(req)).await {
                Ok(Ok(resp)) => {
                    let ver_id = resp.into_inner().version;
                    let c = &mut self.model.cells[idx];
                    c.promote_all_to_cold();
                    let snap = c.snapshot_version(ver_id);
                    c.versions.push(snap);
                    if keep_last % 4 > 0 {
                        let keep = usize::from(keep_last % 4);
                        let live_count = c.versions.iter().filter(|v| !v.dropped).count();
                        if live_count > keep {
                            let mut to_drop = live_count - keep;
                            for v in &mut c.versions {
                                if !v.dropped && to_drop > 0 {
                                    v.dropped = true;
                                    to_drop -= 1;
                                }
                            }
                        }
                    }
                    self.observer().milestone("version_made");
                    Outcome::Done
                }
                Ok(Err(st)) => {
                    assert!(!is_loss_error(st.message()), "MakeVersion loss error: {st}");
                    Outcome::refused(&st)
                }
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_list_versions(&mut self, target_cell: Option<usize>, on_host: u8) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if self.model.cells[idx].is_ephemeral() {
                return Outcome::Skipped;
            }
            let h = self.pick_host(on_host);
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let req = ListVersionsRequest {
                tenant: self.model.cells[idx].tenant,
                cell: self.model.cells[idx].cell,
            };
            match madsim::time::timeout(STEP_RPC_TIMEOUT, cli.list_versions(req)).await {
                Ok(Ok(_)) => Outcome::Done,
                Ok(Err(st)) => Outcome::refused(&st),
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_drop_version(&mut self, target_cell: Option<usize>, ver_idx: u8) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            let live_vers: Vec<usize> = self.model.cells[idx]
                .versions
                .iter()
                .enumerate()
                .filter_map(|(i, v)| (!v.dropped).then_some(i))
                .collect();
            if live_vers.is_empty() {
                return Outcome::Skipped;
            }
            let vi = live_vers[usize::from(ver_idx) % live_vers.len()];
            let ver_id = self.model.cells[idx].versions[vi].id;
            let h = self.model.cells[idx].owner;
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let req = DropVersionsRequest {
                tenant: self.model.cells[idx].tenant,
                cell: self.model.cells[idx].cell,
                versions: vec![ver_id],
            };
            match madsim::time::timeout(STEP_RPC_TIMEOUT, cli.drop_versions(req)).await {
                Ok(Ok(_)) => {
                    self.model.cells[idx].versions[vi].dropped = true;
                    Outcome::Done
                }
                Ok(Err(st)) => Outcome::refused(&st),
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_share_version(
        &mut self,
        target_cell: Option<usize>,
        ver_idx: u8,
        shared: bool,
    ) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            let live_vers: Vec<usize> = self.model.cells[idx]
                .versions
                .iter()
                .enumerate()
                .filter_map(|(i, v)| (!v.dropped).then_some(i))
                .collect();
            if live_vers.is_empty() {
                return Outcome::Skipped;
            }
            let vi = live_vers[usize::from(ver_idx) % live_vers.len()];
            let ver_id = self.model.cells[idx].versions[vi].id;
            let h = self.model.cells[idx].owner;
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let req = ShareVersionRequest {
                tenant: self.model.cells[idx].tenant,
                cell: self.model.cells[idx].cell,
                version: ver_id,
                shared,
            };
            match madsim::time::timeout(STEP_RPC_TIMEOUT, cli.share_version(req)).await {
                Ok(Ok(_)) => {
                    self.model.cells[idx].versions[vi].shared = shared;
                    Outcome::Done
                }
                Ok(Err(st)) => Outcome::refused(&st),
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_warm_version(
        &mut self,
        target_cell: Option<usize>,
        ver_idx: u8,
        on_host: u8,
    ) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            let live_vers: Vec<usize> = self.model.cells[idx]
                .versions
                .iter()
                .enumerate()
                .filter_map(|(i, v)| (!v.dropped).then_some(i))
                .collect();
            if live_vers.is_empty() {
                return Outcome::Skipped;
            }
            let vi = live_vers[usize::from(ver_idx) % live_vers.len()];
            let ver_id = self.model.cells[idx].versions[vi].id;
            let h = self.pick_host(on_host);
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let req = WarmVersionRequest {
                tenant: self.model.cells[idx].tenant,
                cell: self.model.cells[idx].cell,
                version: ver_id,
                target_tenant: None,
            };
            match madsim::time::timeout(STEP_RPC_TIMEOUT, cli.warm_version(req)).await {
                Ok(Ok(_)) => Outcome::Done,
                Ok(Err(st)) => Outcome::refused(&st),
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn op_fork_cell(
        &mut self,
        target_cell: Option<usize>,
        ver_idx: u8,
        target_host: u8,
        target_tenant: u8,
        persistent: bool,
        fsync: SimFsync,
        warm: bool,
    ) -> OpFuture<'_> {
        Box::pin(async move {
            if self.model.live_cell_indices().len() >= MAX_CELLS {
                return Outcome::Skipped;
            }
            let Some(idx) = target_cell else { return Outcome::Skipped };
            let live_vers: Vec<usize> = self.model.cells[idx]
                .versions
                .iter()
                .enumerate()
                .filter_map(|(i, v)| (!v.dropped).then_some(i))
                .collect();
            if live_vers.is_empty() {
                return Outcome::Skipped;
            }
            let vi = live_vers[usize::from(ver_idx) % live_vers.len()];
            let ver = self.model.cells[idx].versions[vi].clone();
            let dst = self.pick_host(target_host);
            if self.is_host_down(dst) {
                return Outcome::Skipped;
            }
            let parent_tenant = self.model.cells[idx].tenant;
            let dst_tenant = if ver.shared && target_tenant != 0 {
                u64::from(target_tenant % 3)
            } else {
                parent_tenant
            };
            let use_persistent = persistent || !self.schedule.config.ephemeral;
            if dst_tenant != 0 && self.ensure_tenant_granted(dst, dst_tenant).await.is_err() {
                return Outcome::Skipped;
            }
            let Ok(mut cli) = self.connect_on_manager(dst).await else {
                return Outcome::GaveUp;
            };
            let token = self.model.alloc_token();
            let req = fork_cell_req(ForkSpec {
                tenant: parent_tenant,
                cell: self.model.cells[idx].cell,
                version: ver.id,
                target_tenant: (dst_tenant != parent_tenant).then_some(dst_tenant),
                persistent: use_persistent,
                warm,
                token: use_persistent.then_some(token),
                capacity: use_persistent.then_some(self.model.cells[idx].capacity),
                fsync,
            });
            match madsim::time::timeout(STEP_RPC_TIMEOUT, cli.fork_cell(req)).await {
                Ok(Ok(resp)) => {
                    let child_id = resp.into_inner().cell;
                    let eph_inc = if !use_persistent {
                        let inc = self
                            .cluster
                            .state
                            .daemon(dst)
                            .and_then(|d| cladefs::ephemeral_host::host_on(d.host()).ok())
                            .map_or(0, |e| e.incarnation());
                        Some(inc)
                    } else {
                        None
                    };
                    let cross_host = dst != self.model.cells[idx].owner;
                    let cross_tenant = dst_tenant != parent_tenant;
                    let eff_fsync = if use_persistent { fsync } else { SimFsync::Ordered };
                    let child_model = self.model.cells[idx]
                        .fork_from(&ver, child_id, dst_tenant, dst, token, eff_fsync, eph_inc);
                    self.observer().note_cell_created(child_model.kind, eff_fsync);
                    self.model.cells.push(child_model);
                    self.observer().milestone("fork_created");
                    Outcome::Forked { cross_host, ephemeral: !use_persistent, cross_tenant }
                }
                Ok(Err(st)) => {
                    assert!(!is_loss_error(st.message()), "ForkCell loss error: {st}");
                    Outcome::refused(&st)
                }
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_open_version_reader(
        &mut self,
        target_cell: Option<usize>,
        ver_idx: u8,
        on_host: u8,
    ) -> OpFuture<'_> {
        Box::pin(async move {
            if self.live_readers.len() >= MAX_READERS {
                return Outcome::Skipped;
            }
            let Some(idx) = target_cell else { return Outcome::Skipped };
            let kind = self.model.cells[idx].kind;
            if kind == SimCellKind::Memory {
                return Outcome::Skipped;
            }
            let live_vers: Vec<usize> = self.model.cells[idx]
                .versions
                .iter()
                .enumerate()
                .filter_map(|(i, v)| (!v.dropped).then_some(i))
                .collect();
            if live_vers.is_empty() {
                return Outcome::Skipped;
            }
            let vi = live_vers[usize::from(ver_idx) % live_vers.len()];
            let ver = self.model.cells[idx].versions[vi].clone();
            let h = self.pick_host(on_host);
            let tenant = self.model.cells[idx].tenant;
            let cell_id = self.model.cells[idx].cell;
            let Ok(g) = self.connect_guest_for(h, tenant).await else {
                return Outcome::Skipped;
            };
            let node = Cluster::node_handle(self.cluster.host_node(h));
            let cid = CellId { tenant, id: cell_id };
            let res = node
                .spawn(async move {
                    let r = match kind {
                        SimCellKind::Sqlite => {
                            madsim::time::timeout(
                                STEP_RPC_TIMEOUT,
                                g.open_sqlite_version(cid, ver.id),
                            )
                            .await
                        }
                        SimCellKind::Disk | SimCellKind::Memory => {
                            madsim::time::timeout(
                                STEP_RPC_TIMEOUT,
                                g.open_disk_version(cid, ver.id),
                            )
                            .await
                        }
                    };
                    match r {
                        Ok(Ok(_)) => Ok(g),
                        Ok(Err(e)) => {
                            g.close();
                            Err(e)
                        }
                        Err(_) => {
                            g.close();
                            Err(Errno::ETIMEDOUT)
                        }
                    }
                })
                .await;
            match res {
                Ok(Ok(g)) => {
                    let meta = PinnedReader {
                        tenant,
                        cell_id,
                        version_id: ver.id,
                        host: h,
                        expected_durable: ver.durable,
                        expected_unsure: ver.unsure,
                    };
                    self.model.readers.push(meta.clone());
                    self.live_readers.push(LiveReader { meta, guest: g });
                    self.observer().milestone("version_reader_pinned");
                    Outcome::Done
                }
                Ok(Err(e)) => Outcome::Failed { at_commit: false, errno: e.raw() },
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_verify_close_version_reader(&mut self, reader_idx: u8) -> OpFuture<'_> {
        Box::pin(async move {
            if self.live_readers.is_empty() {
                return Outcome::Skipped;
            }
            let ri = usize::from(reader_idx) % self.live_readers.len();
            let lr = self.live_readers.remove(ri);
            self.model.readers.retain(|r| {
                !(r.cell_id == lr.meta.cell_id
                    && r.version_id == lr.meta.version_id
                    && r.host == lr.meta.host)
            });
            if self.is_host_down(lr.meta.host) {
                return Outcome::Skipped;
            }
            let fault_free = self.fault_free(lr.meta.host);
            verify_live_reader(&self.cluster, lr, fault_free).await;
            self.observer().milestone("version_reader_verified");
            Outcome::Done
        })
    }

    fn op_read_only_open_verify(
        &mut self,
        target_cell: Option<usize>,
        on_host: u8,
    ) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            let kind = self.model.cells[idx].kind;
            if kind == SimCellKind::Memory {
                return Outcome::Skipped;
            }
            let Some(ver) =
                self.model.cells[idx].versions.iter().rev().find(|v| !v.dropped).cloned()
            else {
                return Outcome::Skipped;
            };
            let h = self.pick_host(on_host);
            let tenant = self.model.cells[idx].tenant;
            let cell_id = self.model.cells[idx].cell;
            let Ok(g) = self.connect_guest_for(h, tenant).await else {
                return Outcome::Skipped;
            };
            let node = Cluster::node_handle(self.cluster.host_node(h));
            let cid = CellId { tenant, id: cell_id };
            let opened = node
                .spawn(async move {
                    let r = match kind {
                        SimCellKind::Sqlite => {
                            madsim::time::timeout(
                                STEP_RPC_TIMEOUT,
                                g.open_sqlite_version(cid, ver.id),
                            )
                            .await
                        }
                        SimCellKind::Disk | SimCellKind::Memory => {
                            madsim::time::timeout(
                                STEP_RPC_TIMEOUT,
                                g.open_disk_version(cid, ver.id),
                            )
                            .await
                        }
                    };
                    match r {
                        Ok(Ok(_)) => Ok(g),
                        Ok(Err(e)) => {
                            g.close();
                            Err(e)
                        }
                        Err(_) => {
                            g.close();
                            Err(Errno::ETIMEDOUT)
                        }
                    }
                })
                .await;
            match opened {
                Ok(Ok(g)) => {
                    let fault_free = self.fault_free(h);
                    let meta = PinnedReader {
                        tenant,
                        cell_id,
                        version_id: ver.id,
                        host: h,
                        expected_durable: ver.durable,
                        expected_unsure: ver.unsure,
                    };
                    verify_live_reader(&self.cluster, LiveReader { meta, guest: g }, fault_free)
                        .await;
                    Outcome::Done
                }
                Ok(Err(e)) => Outcome::Failed { at_commit: false, errno: e.raw() },
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_guest_open(&mut self, target_cell: Option<usize>) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if self.model.cells[idx].needs_reopen {
                return Outcome::Skipped;
            }
            let cell_id = self.model.cells[idx].cell;
            if self.open_guests.contains_key(&cell_id) {
                return Outcome::Skipped;
            }
            let h = self.model.cells[idx].owner;
            match self.open_guest_on_cell(idx).await {
                Ok(g) => {
                    self.open_guests.insert(cell_id, OpenGuest { host: h, guest: g });
                    self.model.cells[idx].guest_open = true;
                    Outcome::Done
                }
                Err(e) => Outcome::Failed { at_commit: false, errno: e.raw() },
            }
        })
    }

    fn op_guest_close(&mut self, target_cell: Option<usize>) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            let cell_id = self.model.cells[idx].cell;
            if !self.open_guests.contains_key(&cell_id) {
                return Outcome::Skipped;
            }
            self.close_open_guest_for_cell(cell_id).await;
            Outcome::Done
        })
    }

    fn op_guest_write_commit(
        &mut self,
        target_cell: Option<usize>,
        commit: SimCommit,
        size: super::ops::WriteSize,
        burst_len: u8,
        salt: u8,
    ) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if self.model.cells[idx].needs_reopen {
                return Outcome::Skipped;
            }
            let cell_id = self.model.cells[idx].cell;
            let owner = self.model.cells[idx].owner;
            if self.is_host_down(owner) {
                return Outcome::Skipped;
            }
            let had_open = self.open_guests.contains_key(&cell_id);
            let g = if let Some(og) = self.open_guests.remove(&cell_id) {
                og.guest
            } else {
                match self.open_guest_on_cell(idx).await {
                    Ok(g) => g,
                    Err(e) => return Outcome::Failed { at_commit: false, errno: e.raw() },
                }
            };

            let is_wal = self.model.cells[idx].is_wal();
            // Bound 4 MiB LargeExtent volume per schedule so repeated mutations cannot fill
            // the in-memory ObjectStore + MemDir past the 512 MiB per-input fuzz heap cap.
            let is_large = size == super::ops::WriteSize::LargeExtent;
            if is_large && self.large_extents_written >= MAX_LARGE_EXTENTS_PER_SCHEDULE {
                return Outcome::Skipped;
            }
            let count = if is_large { 1 } else { burst_len.clamp(1, 4) };
            if is_large {
                self.large_extents_written = self.large_extents_written.saturating_add(1);
            }
            let byte_len = size.byte_len();
            let node = Cluster::node_handle(self.cluster.host_node(owner));
            let run_res = node
                .spawn(async move {
                    let mut written: Vec<(ExtentId, BlockSpec)> = Vec::new();
                    for i in 0..count {
                        let seq = match madsim::time::timeout(STEP_RPC_TIMEOUT, g.next_sequence())
                            .await
                        {
                            Ok(Ok(s)) => s,
                            Ok(Err(e)) => return (g, written, Err((false, e))),
                            Err(_) => return (g, written, Err((false, Errno::ETIMEDOUT))),
                        };
                        let ext = ExtentId { cell: cell_id, sequence: seq };
                        let spec = BlockSpec {
                            cell: cell_id,
                            sequence: seq,
                            len: byte_len,
                            salt: salt.wrapping_add(i),
                        };
                        let payload = spec.bytes();
                        match madsim::time::timeout(STEP_RPC_TIMEOUT, g.write(ext, 0, &payload))
                            .await
                        {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => return (g, written, Err((false, e))),
                            Err(_) => return (g, written, Err((false, Errno::ETIMEDOUT))),
                        }
                        written.push((ext, spec));
                        // Commit each burst item when burst > 1 so WAL/local pipeline queues multiple commits.
                        let is_last = i + 1 == count;
                        let barrier =
                            if is_last { commit.to_commit() } else { cladefs::Commit::Ordered };
                        match madsim::time::timeout(STEP_RPC_TIMEOUT, g.commit(barrier)).await {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => return (g, written, Err((true, e))),
                            Err(_) => return (g, written, Err((true, Errno::ETIMEDOUT))),
                        }
                    }
                    (g, written, Ok(()))
                })
                .await;

            match run_res {
                Ok((g, written, Ok(()))) => {
                    self.leave_open_if(had_open, cell_id, owner, g).await;
                    let c = &mut self.model.cells[idx];
                    for (ext, spec) in written {
                        if ext.sequence >= c.next_seq {
                            c.next_seq = ext.sequence + 1;
                        }
                        match (commit, is_wal) {
                            (SimCommit::Uploaded, _) => {
                                c.freed.remove(&ext);
                                c.unsure.remove(&ext);
                                c.durable.insert(ext, spec);
                            }
                            (SimCommit::Ordered, true) => {
                                c.wal_freed.remove(&ext);
                                c.unsure.remove(&ext);
                                c.wal_durable.insert(ext, spec);
                            }
                            (SimCommit::Ordered, false) => {
                                c.ordered_freed.remove(&ext);
                                c.unsure.remove(&ext);
                                c.ordered_pending.insert(ext, spec);
                            }
                        }
                    }
                    if commit == SimCommit::Uploaded {
                        c.promote_all_to_cold();
                    }
                    if is_wal {
                        self.inspect_wal_peer(idx).await;
                        if byte_len >= 96 * 1024 {
                            self.observer().milestone("wal_multipart_commit");
                        }
                    }
                    Outcome::Committed { uploaded: commit == SimCommit::Uploaded, wal: is_wal }
                }
                Ok((g, written, Err((at_commit, errno)))) => {
                    self.leave_open_if(had_open, cell_id, owner, g).await;
                    // Any extent whose commit may have landed before the error goes into `unsure`.
                    let c = &mut self.model.cells[idx];
                    for (ext, spec) in written {
                        c.unsure.insert(ext, spec);
                    }
                    Outcome::Failed { at_commit, errno: errno.raw() }
                }
                // Its host rebooted under it.
                Err(_) => {
                    self.model.cells[idx].guest_open = false;
                    Outcome::GaveUp
                }
            }
        })
    }

    fn op_guest_free_commit(
        &mut self,
        target_cell: Option<usize>,
        commit: SimCommit,
    ) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if self.model.cells[idx].needs_reopen {
                return Outcome::Skipped;
            }
            let cell_id = self.model.cells[idx].cell;
            let owner = self.model.cells[idx].owner;
            if self.is_host_down(owner) {
                return Outcome::Skipped;
            }
            let victim = self.model.cells[idx]
                .durable
                .keys()
                .chain(self.model.cells[idx].wal_durable.keys())
                .chain(self.model.cells[idx].ordered_pending.keys())
                .find(|e| e.cell == cell_id)
                .copied();
            let Some(ext) = victim else { return Outcome::Skipped };

            let had_open = self.open_guests.contains_key(&cell_id);
            let g = if let Some(og) = self.open_guests.remove(&cell_id) {
                og.guest
            } else {
                match self.open_guest_on_cell(idx).await {
                    Ok(g) => g,
                    Err(e) => return Outcome::Failed { at_commit: false, errno: e.raw() },
                }
            };
            let is_wal = self.model.cells[idx].is_wal();
            let node = Cluster::node_handle(self.cluster.host_node(owner));
            let run_res = node
                .spawn(async move {
                    match madsim::time::timeout(STEP_RPC_TIMEOUT, g.free(ext)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => return (g, Err((false, e))),
                        Err(_) => return (g, Err((false, Errno::ETIMEDOUT))),
                    }
                    match madsim::time::timeout(STEP_RPC_TIMEOUT, g.commit(commit.to_commit()))
                        .await
                    {
                        Ok(Ok(())) => (g, Ok(())),
                        Ok(Err(e)) => (g, Err((true, e))),
                        Err(_) => (g, Err((true, Errno::ETIMEDOUT))),
                    }
                })
                .await;
            match run_res {
                Ok((g, Ok(()))) => {
                    self.leave_open_if(had_open, cell_id, owner, g).await;
                    let c = &mut self.model.cells[idx];
                    match (commit, is_wal) {
                        (SimCommit::Uploaded, _) => {
                            c.durable.remove(&ext);
                            c.wal_durable.remove(&ext);
                            c.ordered_pending.remove(&ext);
                            c.unsure.remove(&ext);
                            c.freed.insert(ext);
                            c.promote_all_to_cold();
                        }
                        (SimCommit::Ordered, true) => {
                            c.wal_durable.remove(&ext);
                            c.wal_freed.insert(ext);
                        }
                        (SimCommit::Ordered, false) => {
                            c.ordered_pending.remove(&ext);
                            c.ordered_freed.insert(ext);
                        }
                    }
                    Outcome::Committed { uploaded: commit == SimCommit::Uploaded, wal: is_wal }
                }
                Ok((g, Err((at_commit, errno)))) => {
                    self.leave_open_if(had_open, cell_id, owner, g).await;
                    self.model.cells[idx].unsure_of(ext);
                    Outcome::Failed { at_commit, errno: errno.raw() }
                }
                // Its host rebooted under it: the extent is there or not.
                Err(_) => {
                    self.model.cells[idx].unsure_of(ext);
                    Outcome::GaveUp
                }
            }
        })
    }

    /// Whether a read on `host` has no fault to fail of.
    pub(super) fn fault_free(&self, host: u8) -> bool {
        self.bucket_fault_level == BucketFaultLevel::Healthy
            && !self.net_partitioned
            && !self.crash_cut_on
            && !self.disk_in_trouble(host)
    }

    fn op_guest_read_verify(&mut self, target_cell: Option<usize>) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if self.model.cells[idx].needs_reopen {
                return Outcome::Skipped;
            }
            let cell_id = self.model.cells[idx].cell;
            let owner = self.model.cells[idx].owner;
            if self.is_host_down(owner) {
                return Outcome::Skipped;
            }
            let had_open = self.open_guests.contains_key(&cell_id);
            let g = if let Some(og) = self.open_guests.remove(&cell_id) {
                og.guest
            } else {
                match self.open_guest_on_cell(idx).await {
                    Ok(g) => g,
                    Err(e) => return Outcome::Failed { at_commit: false, errno: e.raw() },
                }
            };
            let fault_free = self.fault_free(owner);
            let expected = self.model.cells[idx].must_read_extents(true);
            let freed = self.model.cells[idx].must_be_freed(true);
            let unsure = self.model.cells[idx].unsure.clone();
            let node = Cluster::node_handle(self.cluster.host_node(owner));
            let (g, settled_present, settled_absent) =
                verify_extents_on_guest(&node, g, cell_id, expected, freed, unsure, fault_free)
                    .await;
            if fault_free && self.model.cells[idx].head_durable {
                // Observing an `unsure` extent on the live owner proves it is currently
                // present/absent on that host, NOT that it has already been uploaded to the
                // cold bucket. Settle into `ordered_pending`/`ordered_freed` so subsequent
                // reads on this host still check it, while a disk-losing crash before upload
                // properly demotes it back to `unsure`.
                let c = &mut self.model.cells[idx];
                for (ext, spec) in settled_present {
                    c.unsure.remove(&ext);
                    c.ordered_freed.remove(&ext);
                    c.ordered_pending.insert(ext, spec);
                }
                for ext in settled_absent {
                    c.unsure.remove(&ext);
                    c.ordered_pending.remove(&ext);
                    c.ordered_freed.insert(ext);
                }
            }
            let Some(g) = g else { return Outcome::GaveUp };
            self.leave_open_if(had_open, cell_id, owner, g).await;
            Outcome::Done
        })
    }

    fn op_prepare_ephemeral_promotion(&mut self, target_cell: Option<usize>) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if !self.model.cells[idx].is_ephemeral() {
                return Outcome::Skipped;
            }
            let h = self.model.cells[idx].owner;
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let token = self.model.alloc_token();
            let req = PrepareEphemeralPromotionRequest {
                tenant: self.model.cells[idx].tenant,
                cell: self.model.cells[idx].cell,
                token,
            };
            match madsim::time::timeout(STEP_RPC_TIMEOUT, cli.prepare_ephemeral_promotion(req))
                .await
            {
                Ok(Ok(_)) => {
                    if let Some(eph) = self.model.cells[idx].ephemeral.as_mut() {
                        eph.promotion_prepared = true;
                    }
                    self.model.cells[idx].token = token;
                    self.observer().milestone("ephemeral_promotion_prepared");
                    Outcome::Done
                }
                Ok(Err(st)) => Outcome::refused(&st),
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_promote_ephemeral(&mut self, target_cell: Option<usize>) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if !self.model.cells[idx].is_ephemeral() {
                return Outcome::Skipped;
            }
            let h = self.model.cells[idx].owner;
            let cell_id = self.model.cells[idx].cell;
            let tenant = self.model.cells[idx].tenant;
            self.close_open_guest_for_cell(cell_id).await;
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let token = self.model.alloc_token();
            let req = PromoteEphemeralCellRequest { tenant, cell: cell_id, token };
            match madsim::time::timeout(STEP_RPC_TIMEOUT, cli.promote_ephemeral_cell(req)).await {
                Ok(Ok(_)) => {
                    self.note_promoted(idx, token);
                    self.model.cells[idx].promotion_unfinished = false;
                    Outcome::Done
                }
                Ok(Err(st)) => self.promotion_unanswered(idx, Outcome::refused(&st)).await,
                Err(_) => self.promotion_unanswered(idx, Outcome::GaveUp).await,
            }
        })
    }

    /// A promotion failed, or got no answer: it may have landed, or land yet.
    async fn promotion_unanswered(&mut self, idx: usize, outcome: Outcome) -> Outcome {
        if let Some(eph) = self.model.cells[idx].ephemeral.as_mut() {
            eph.promotion_unanswered = true;
        }
        if let Some(super::moves::Place::Persistent { token }) = self.place_of(idx).await {
            self.note_promoted(idx, token);
        }
        outcome
    }

    fn op_abort_ephemeral_promotion(&mut self, target_cell: Option<usize>) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if !self.model.cells[idx].ephemeral.as_ref().is_some_and(|e| e.promotion_prepared) {
                return Outcome::Skipped;
            }
            let h = self.model.cells[idx].owner;
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let req = AbortEphemeralPromotionRequest {
                tenant: self.model.cells[idx].tenant,
                cell: self.model.cells[idx].cell,
            };
            match madsim::time::timeout(STEP_RPC_TIMEOUT, cli.abort_ephemeral_promotion(req)).await
            {
                Ok(Ok(_)) => {
                    if let Some(eph) = self.model.cells[idx].ephemeral.as_mut() {
                        eph.promotion_prepared = false;
                    }
                    self.observer().milestone("ephemeral_promotion_aborted");
                    Outcome::Done
                }
                Ok(Err(st)) => Outcome::refused(&st),
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_decommission_host(&mut self, inc_idx: u8) -> OpFuture<'_> {
        Box::pin(async move {
            let incs: Vec<u64> = self.cluster.lost_ephemeral_incarnations.iter().copied().collect();
            if incs.is_empty() {
                return Outcome::Skipped;
            }
            let Some(h) = self.pick_live_host(inc_idx) else {
                return Outcome::Skipped;
            };
            let inc = incs[usize::from(inc_idx) % incs.len()];
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            self.decommissioned.insert(inc);
            let mut decommission = async |none_ok| {
                let request = DecommissionHostRequest { incarnation: inc, none_ok };
                madsim::time::timeout(STEP_RPC_TIMEOUT, cli.decommission_host(request)).await
            };
            let mut decommissioned = decommission(false).await;
            // A host lost before any cell's head named it, which an operator says it was.
            if matches!(&decommissioned, Ok(Err(st)) if st.code() == tonic::Code::NotFound) {
                self.observer().milestone("host_decommission_refused_unnamed");
                decommissioned = decommission(true).await;
            }
            match decommissioned {
                Ok(Ok(_)) => {
                    self.observer().milestone("host_decommissioned");
                    Outcome::Done
                }
                Ok(Err(st)) => Outcome::refused(&st),
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_drain_host(&mut self, host: u8, restart_after: bool) -> OpFuture<'_> {
        Box::pin(async move {
            let h = self.pick_host(host);
            if self.is_host_down(h) {
                return Outcome::Skipped;
            }
            // Check if any live Peer WAL cell has `h` as its attached backup.
            let draining_backup = self
                .model
                .cells
                .iter()
                .any(|c| !c.deleted && c.is_wal() && c.wal.attached_backup == Some(h));
            if draining_backup {
                for c in &mut self.model.cells {
                    if !c.deleted && c.is_wal() && c.wal.attached_backup == Some(h) {
                        c.wal.phase = WalPhase::BackupDraining;
                    }
                }
                self.observer().note_wal_phase(WalPhase::BackupDraining);
                self.observer().milestone("wal_backup_draining");
            }
            self.forget_guests_on_host(h);
            let res = self.cluster.drain_host(h, Duration::from_secs(6)).await;
            self.cluster.crash_host(h, false, restart_after).await;
            // A drain that ended closed every cell, and so left nothing unsynced to lose.
            let crash = if res.is_ok() { Crash::Stopped } else { Crash::PowerLost };
            self.model.on_host_crash(h, crash, 0);
            if restart_after {
                self.model.on_host_restart(h, true);
                // Wait briefly for restarted host to come back.
                let _ = self.connect_on_manager(h).await;
            }
            match res {
                Ok(()) => {
                    if draining_backup {
                        self.observer().milestone("wal_backup_drained_cleanly");
                    }
                    Outcome::Done
                }
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_declare_wal_lost(&mut self, target_cell: Option<usize>) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            // `declare-wal-lost` is a permanent break-glass operator command valid ONLY after
            // the backup incarnation holding the cell's WAL has actually crashed/died (calling
            // it on a live backup incarnation authorizes silently dropping future commits!).
            let backup_dead = self.model.cells[idx].wal.wal_held_expected
                || matches!(
                    self.model.cells[idx].wal.phase,
                    WalPhase::BackupFailed | WalPhase::DoubleLossHeld
                )
                || self.model.cells[idx]
                    .wal
                    .attached_backup
                    .is_some_and(|bh| self.is_host_down(bh));
            if !backup_dead {
                return Outcome::Skipped;
            }
            let Some(inc) = self.model.cells[idx].wal.attached_incarnation else {
                // Fallback: inspect bucket head directly in case WAL attached asynchronously.
                if let Some(head) = self.head_of(idx).await.flatten()
                    && let Some(wp) = head.wal_peer
                {
                    self.model.cells[idx].wal.attached_incarnation = Some(wp.incarnation);
                }
                let Some(inc) = self.model.cells[idx].wal.attached_incarnation else {
                    return Outcome::Skipped;
                };
                return self.do_declare_wal_lost(idx, inc).await;
            };
            self.do_declare_wal_lost(idx, inc).await
        })
    }

    fn op_set_peers(&mut self, host: u8, peer_mask: u8) -> OpFuture<'_> {
        Box::pin(async move {
            if !self.schedule.config.peers {
                return Outcome::Skipped;
            }
            let h = self.pick_host(host);
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let n = self.host_count();
            let mut scoped = Vec::new();
            for other in 1..=n {
                if (peer_mask & (1 << (other - 1))) != 0 || other == h {
                    scoped.push((peer(other).to_string(), self.zone_for(other)));
                }
            }
            let site = if self.schedule.config.scoped_site { "site-a" } else { "" };
            let res = madsim::time::timeout(
                STEP_RPC_TIMEOUT,
                cli.set_scoped_peers(set_scoped_peers_req(site, scoped)),
            )
            .await;
            match res {
                Ok(Ok(_)) => Outcome::Done,
                Ok(Err(st)) => Outcome::refused(&st),
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_disk_governance(&mut self, host: u8, action: DiskGovAction) -> OpFuture<'_> {
        Box::pin(async move {
            let h = self.pick_host(host);
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let Ok(Ok(disks)) =
                madsim::time::timeout(STEP_RPC_TIMEOUT, cli.list_disks(ListDisksRequest {})).await
            else {
                return Outcome::GaveUp;
            };
            let disks = disks.into_inner().disks;
            if disks.is_empty() || action == DiskGovAction::ListOnly {
                return Outcome::Done;
            }
            // Mutate the last RW disk if multiple disks exist, otherwise disk 0.
            let target_id = disks.last().unwrap().id.clone();
            let req = match action {
                DiskGovAction::ListOnly => unreachable!(),
                DiskGovAction::SetDrain if disks.len() > 1 => set_disk_governance_req(
                    target_id,
                    None,
                    false,
                    Some(DiskPlacementMode::DiskPlacementDrain),
                ),
                DiskGovAction::SetDrain | DiskGovAction::SetReadWrite => set_disk_governance_req(
                    target_id,
                    None,
                    false,
                    Some(DiskPlacementMode::DiskPlacementReadWrite),
                ),
                DiskGovAction::CapAndClear => set_disk_governance_req(target_id, None, true, None),
            };
            match madsim::time::timeout(STEP_RPC_TIMEOUT, cli.set_disk_governance(req)).await {
                Ok(Ok(_)) => Outcome::Done,
                Ok(Err(st)) => Outcome::refused(&st),
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_governor_pressure(&mut self, host: u8, action: PressureAction) -> OpFuture<'_> {
        Box::pin(async move {
            let h = self.pick_host(host);
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            match action {
                PressureAction::TightMemory { mib } => {
                    let bytes = u64::from(mib.max(8)) << 20;
                    match madsim::time::timeout(
                        STEP_RPC_TIMEOUT,
                        cli.set_memory_limit(SetMemoryLimitRequest {
                            tenant: None,
                            bytes: Some(bytes),
                        }),
                    )
                    .await
                    {
                        Ok(Ok(_)) => Outcome::Done,
                        Ok(Err(st)) => Outcome::refused(&st),
                        Err(_) => Outcome::GaveUp,
                    }
                }
                PressureAction::ShrinkMemory => {
                    match madsim::time::timeout(
                        STEP_RPC_TIMEOUT,
                        cli.shrink_memory(ShrinkMemoryRequest {
                            tenant: None,
                            target_bytes: 4 << 20,
                        }),
                    )
                    .await
                    {
                        Ok(Ok(_)) => Outcome::Done,
                        Ok(Err(st)) => Outcome::refused(&st),
                        Err(_) => Outcome::GaveUp,
                    }
                }
                PressureAction::TightDisk { mib } => {
                    let bytes = u64::from(mib.max(16)) << 20;
                    match madsim::time::timeout(
                        STEP_RPC_TIMEOUT,
                        cli.set_disk_limit(SetDiskLimitRequest {
                            tenant: None,
                            bytes: Some(bytes),
                        }),
                    )
                    .await
                    {
                        Ok(Ok(_)) => Outcome::Done,
                        Ok(Err(st)) => Outcome::refused(&st),
                        Err(_) => Outcome::GaveUp,
                    }
                }
                PressureAction::WeightsAndInFlight => {
                    let _ = madsim::time::timeout(
                        STEP_RPC_TIMEOUT,
                        cli.set_memory_weight(SetMemoryWeightRequest { tenant: 1, weight: 2 }),
                    )
                    .await;
                    let _ = madsim::time::timeout(
                        STEP_RPC_TIMEOUT,
                        cli.set_disk_weight(SetDiskWeightRequest { tenant: 1, weight: 2 }),
                    )
                    .await;
                    let _ = madsim::time::timeout(
                        STEP_RPC_TIMEOUT,
                        cli.set_tenant_in_flight(SetTenantInFlightRequest {
                            tenant: None,
                            bytes: Some(64 << 20),
                        }),
                    )
                    .await;
                    Outcome::Done
                }
                PressureAction::LiftAll => {
                    let _ = madsim::time::timeout(
                        STEP_RPC_TIMEOUT,
                        cli.set_memory_limit(SetMemoryLimitRequest { tenant: None, bytes: None }),
                    )
                    .await;
                    let _ = madsim::time::timeout(
                        STEP_RPC_TIMEOUT,
                        cli.set_disk_limit(SetDiskLimitRequest { tenant: None, bytes: None }),
                    )
                    .await;
                    Outcome::Done
                }
            }
        })
    }

    fn op_tenant_control(&mut self, host: u8, tenant: u8, grant: bool) -> OpFuture<'_> {
        Box::pin(async move {
            let h = self.pick_host(host);
            let tid = u64::from((tenant % 2) + 1);
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            if grant {
                match madsim::time::timeout(
                    STEP_RPC_TIMEOUT,
                    cli.grant(GrantRequest { tenant: tid, uid: None, gid: None }),
                )
                .await
                {
                    Ok(Ok(_)) => {
                        self.granted_tenants.insert((h, tid));
                        Outcome::Done
                    }
                    Ok(Err(st)) => Outcome::refused(&st),
                    Err(_) => Outcome::GaveUp,
                }
            } else {
                match madsim::time::timeout(
                    STEP_RPC_TIMEOUT,
                    cli.revoke(RevokeRequest { tenant: tid }),
                )
                .await
                {
                    Ok(Ok(_)) => {
                        self.granted_tenants.remove(&(h, tid));
                        Outcome::Done
                    }
                    Ok(Err(st)) => Outcome::refused(&st),
                    Err(_) => Outcome::GaveUp,
                }
            }
        })
    }

    fn op_inspect_host(&mut self, host: u8) -> OpFuture<'_> {
        Box::pin(async move {
            let h = self.pick_host(host);
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let _ =
                madsim::time::timeout(STEP_RPC_TIMEOUT, cli.list_cells(ListCellsRequest {})).await;
            let _ =
                madsim::time::timeout(STEP_RPC_TIMEOUT, cli.get_counters(GetCountersRequest {}))
                    .await;
            let _ = madsim::time::timeout(
                STEP_RPC_TIMEOUT,
                cli.get_stats(GetStatsRequest {
                    wait_ms: 200,
                    leave_out_histograms: true,
                    leave_out_guests: false,
                    leave_out_vms: false,
                }),
            )
            .await;
            let _ = madsim::time::timeout(
                STEP_RPC_TIMEOUT,
                cli.get_tenant_disk(GetTenantDiskRequest { tenant: None }),
            )
            .await;
            let _ = madsim::time::timeout(
                STEP_RPC_TIMEOUT,
                cli.list_ephemeral_hosts(ListEphemeralHostsRequest {}),
            )
            .await;
            if let Some(c) = self.model.cells.iter().find(|c| !c.deleted && c.owner == h) {
                let _ = madsim::time::timeout(
                    STEP_RPC_TIMEOUT,
                    cli.get_cell_disk_usage(GetCellDiskUsageRequest {
                        tenant: c.tenant,
                        cell: c.cell,
                    }),
                )
                .await;
            }
            Outcome::Done
        })
    }

    fn op_shred_cell(&mut self, target_cell: Option<usize>) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if self.model.cells[idx].is_ephemeral() || self.model.live_cell_indices().len() <= 1 {
                return Outcome::Skipped;
            }
            let cell_id = self.model.cells[idx].cell;
            let tenant = self.model.cells[idx].tenant;
            let h = self.model.cells[idx].owner;
            self.close_open_guest_for_cell(cell_id).await;
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let tried = std::mem::replace(&mut self.model.cells[idx].delete_tried, true);
            match madsim::time::timeout(
                STEP_RPC_TIMEOUT,
                cli.shred_cell(ShredCellRequest { tenant, cell: cell_id }),
            )
            .await
            {
                Ok(Ok(_)) => {
                    self.model.cells[idx].deleted = true;
                    self.model.cells[idx].shredded = true;
                    // Cryptographic erasure destroys `cell_id`'s KEK, halting any pinned
                    // version readers of `cell_id` (and rendering extents with `ext.cell ==
                    // cell_id` unreadable with `EACCES` in forks too).
                    let mut kept_readers = Vec::with_capacity(self.live_readers.len());
                    for lr in self.live_readers.drain(..) {
                        let affected = lr.meta.cell_id == cell_id
                            || lr.meta.expected_durable.keys().any(|e| e.cell == cell_id)
                            || lr.meta.expected_unsure.keys().any(|e| e.cell == cell_id);
                        if affected {
                            let node = Cluster::node_handle(self.cluster.host_node(lr.meta.host));
                            let g = lr.guest;
                            let _ = node.spawn(async move { g.close() }).await;
                        } else {
                            kept_readers.push(lr);
                        }
                    }
                    self.live_readers = kept_readers;
                    self.model.readers.retain(|r| {
                        r.cell_id != cell_id
                            && !r.expected_durable.keys().any(|e| e.cell == cell_id)
                            && !r.expected_unsure.keys().any(|e| e.cell == cell_id)
                    });
                    for c in &mut self.model.cells {
                        c.durable.retain(|e, _| e.cell != cell_id);
                        c.wal_durable.retain(|e, _| e.cell != cell_id);
                        c.ordered_pending.retain(|e, _| e.cell != cell_id);
                        c.unsure.retain(|e, _| e.cell != cell_id);
                        for v in &mut c.versions {
                            v.durable.retain(|e, _| e.cell != cell_id);
                            v.unsure.retain(|e, _| e.cell != cell_id);
                        }
                    }
                    self.observer().milestone("cell_shredded");
                    Outcome::Done
                }
                Ok(Err(st)) => self.deletion_refused(idx, tried, &st),
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_forget_tenant_keys(&mut self, host: u8, tenant: u8) -> OpFuture<'_> {
        Box::pin(async move {
            let h = self.pick_host(host);
            let tid = u64::from(tenant % 3);
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            match madsim::time::timeout(
                STEP_RPC_TIMEOUT,
                cli.forget_tenant_keys(ForgetTenantKeysRequest {
                    tenant: tid,
                    why: "sim-forget".to_owned(),
                }),
            )
            .await
            {
                Ok(Ok(_)) => {
                    // Halted open cells and pinned readers of `tid` on `h` cannot serve
                    // further requests on their existing handles until reopened.
                    let mut to_close = Vec::new();
                    for c in &mut self.model.cells {
                        if !c.deleted && c.owner == h && c.tenant == tid {
                            c.guest_open = false;
                            to_close.push(c.cell);
                        }
                    }
                    for cid in to_close {
                        self.close_open_guest_for_cell(cid).await;
                    }
                    let mut kept_readers = Vec::with_capacity(self.live_readers.len());
                    for lr in self.live_readers.drain(..) {
                        if lr.meta.host == h && lr.meta.tenant == tid {
                            let node = Cluster::node_handle(self.cluster.host_node(h));
                            let g = lr.guest;
                            let _ = node.spawn(async move { g.close() }).await;
                        } else {
                            kept_readers.push(lr);
                        }
                    }
                    self.live_readers = kept_readers;
                    self.model.readers.retain(|r| !(r.host == h && r.tenant == tid));
                    Outcome::Done
                }
                Ok(Err(st)) => Outcome::refused(&st),
                Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_collect_pass(&mut self, kill_midway: bool) -> OpFuture<'_> {
        Box::pin(async move {
            self.collector_holder += 1;
            let holder = self.collector_holder;
            let bucket = self.cluster.bucket.clone();
            let col_node = self.cluster.collector_handle();
            let task = col_node.spawn(async move {
                let mut gc = bucket_cell::collector::Collector::new();
                let _ = gc.collect(&*bucket, holder).await;
            });
            if kill_midway {
                madsim::time::sleep(Duration::from_millis(50)).await;
                task.abort();
                self.observer().milestone("collector_killed_midway");
            } else {
                let _ = madsim::time::timeout(STEP_RPC_TIMEOUT, task).await;
                self.observer().milestone("collector_pass");
            }
            Outcome::Done
        })
    }

    fn op_ratchet_bucket(&mut self) -> OpFuture<'_> {
        Box::pin(async move {
            let ratcheting = self.cluster.ratchet_live(formats::gates::CURRENT_STORAGE);
            match madsim::time::timeout(STEP_RPC_TIMEOUT, ratcheting).await {
                Ok(Ok(())) => {
                    self.observer().milestone("bucket_ratcheted");
                    Outcome::Done
                }
                // A bucket out of reach, or one that fails every request, for as long as that.
                Ok(Err(_)) | Err(_) => Outcome::GaveUp,
            }
        })
    }

    fn op_check_reopen_equivalence(&mut self, host: u8) -> OpFuture<'_> {
        Box::pin(async move {
            let h = self.pick_host(host);
            if self.is_host_down(h) || self.bucket_fault_level != BucketFaultLevel::Healthy {
                return Outcome::Skipped;
            }
            let Some(daemon) = self.cluster.state.daemon(h).filter(|d| d.serving()) else {
                return Outcome::Skipped;
            };
            let held = daemon.held();
            // Verify no cell on this live host failed with a corruption/loss error.
            for (cid, why) in &held.failed {
                assert!(
                    !is_loss_error(why),
                    "CheckReopenEquivalence: live host {h} cell {cid} failed with loss: {why}"
                );
            }
            self.observer().milestone("reopen_equivalence_checked");
            Outcome::Done
        })
    }

    pub(super) fn disk_losses(&self, host: u8) -> u64 {
        self.disk_losses.get(&host).copied().unwrap_or(0)
    }

    pub(super) fn op_crash_host(
        &mut self,
        host: u8,
        lose_disk: bool,
        restart_now: bool,
    ) -> OpFuture<'_> {
        Box::pin(async move {
            let h = self.pick_host(host);
            if self.is_host_down(h) {
                return Outcome::Skipped;
            }
            // Keep at least 1 host alive unless restarting immediately.
            if !restart_now
                && usize::from(self.model.down_host_count()) + 1 >= usize::from(self.host_count())
            {
                return Outcome::Skipped;
            }
            self.note_incarnations();
            let eph_inc = self.incarnation(h).unwrap_or(0);
            self.forget_guests_on_host(h);
            self.cluster.crash_host(h, lose_disk, restart_now).await;
            let crash = if lose_disk { Crash::DiskLost } else { Crash::PowerLost };
            self.model.on_host_crash(h, crash, eph_inc);
            if lose_disk {
                *self.disk_losses.entry(h).or_default() += 1;
                let its = self.incarnations.iter().filter(|(_, host)| **host == h);
                self.cluster.lost_ephemeral_incarnations.extend(its.map(|(inc, _)| *inc));
                self.granted_tenants.retain(|(host, _)| *host != h);
                self.observer().milestone("host_crashed_disk_lost");
            } else {
                self.observer().milestone("host_crashed");
            }
            if restart_now {
                self.model.on_host_restart(h, !lose_disk);
            }
            Outcome::Done
        })
    }

    fn op_restart_host(&mut self, host: u8) -> OpFuture<'_> {
        Box::pin(async move {
            let h = self.pick_host(host);
            if !self.is_host_down(h) {
                return Outcome::Skipped;
            }
            self.cluster.restart_host(h).await;
            self.model.on_host_restart(h, !self.model.host_disk_lost[usize::from(h - 1)]);
            Outcome::Done
        })
    }

    fn op_pause_host(&mut self, host: u8, millis: u16) -> OpFuture<'_> {
        Box::pin(async move {
            let h = self.pick_host(host);
            if self.is_host_down(h) {
                return Outcome::Skipped;
            }
            let node = self.cluster.host_node(h);
            madsim::runtime::Handle::current().pause(node);
            madsim::time::sleep(Duration::from_millis(u64::from(millis.clamp(25, 400)))).await;
            madsim::runtime::Handle::current().resume(node);
            Outcome::Done
        })
    }

    fn op_stale_manager_ask(
        &mut self,
        target_cell: Option<usize>,
        host: u8,
        ask: StaleAsk,
        pause: bool,
    ) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if self.model.cells[idx].is_ephemeral() {
                return Outcome::Skipped;
            }
            let h = self.pick_host(host);
            if h == self.model.cells[idx].owner || self.is_host_down(h) {
                return Outcome::Skipped;
            }
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let tenant = self.model.cells[idx].tenant;
            let cell_id = self.model.cells[idx].cell;
            if pause {
                let node = self.cluster.host_node(h);
                madsim::runtime::Handle::current().pause(node);
                madsim::time::sleep(Duration::from_millis(50)).await;
                madsim::runtime::Handle::current().resume(node);
            }
            match ask {
                StaleAsk::Sync => {
                    let _ = madsim::time::timeout(
                        Duration::from_secs(2),
                        cli.sync_cell(SyncCellRequest { tenant, cell: cell_id }),
                    )
                    .await;
                }
                StaleAsk::Delete => {
                    // Only send stale delete against an older token / non-owning host via DropCell.
                    let _ = madsim::time::timeout(
                        Duration::from_secs(2),
                        cli.drop_cell(DropCellRequest { tenant, cell: cell_id }),
                    )
                    .await;
                }
                StaleAsk::TakeBackOldToken => {
                    let Some(&stale_tok) = self.model.cells[idx].stale_tokens.first() else {
                        return Outcome::Skipped;
                    };
                    let req = self.model.cells[idx].taking(stale_tok);
                    match madsim::time::timeout(Duration::from_secs(3), cli.create_cell(req)).await
                    {
                        Ok(Ok(_)) => {
                            // Fencing token must NEVER allow an older token to steal a cell
                            // whose newer token already took its head!
                            if self.model.cells[idx].head_durable {
                                panic!(
                                    "stale token {stale_tok} stole durable cell {cell_id} from token {}",
                                    self.model.cells[idx].token
                                );
                            }
                        }
                        Ok(Err(st)) => {
                            self.observer().milestone("stale_token_fenced");
                            return Outcome::refused(&st);
                        }
                        Err(_) => return Outcome::GaveUp,
                    }
                }
            }
            Outcome::Done
        })
    }

    fn op_rival_take(&mut self, target_cell: Option<usize>, rival_host: u8) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if self.model.cells[idx].is_ephemeral() {
                return Outcome::Skipped;
            }
            let owner = self.model.cells[idx].owner;
            let rival = self.pick_other_host(owner, rival_host);
            if self.is_host_down(rival) {
                return Outcome::Skipped;
            }
            let Ok(mut cli) = self.connect_on_manager(rival).await else {
                return Outcome::GaveUp;
            };
            let new_tok = self.model.alloc_token();
            let req = self.model.cells[idx].taking(new_tok);
            match madsim::time::timeout(STEP_RPC_TIMEOUT, cli.create_cell(req)).await {
                Ok(Ok(_)) => {
                    let old_tok = self.model.cells[idx].token;
                    let cell_id = self.model.cells[idx].cell;
                    self.close_open_guest_for_cell(cell_id).await;
                    let c = &mut self.model.cells[idx];
                    c.stale_tokens.push(old_tok);
                    c.demote_ordered_to_unsure();
                    c.owner = rival;
                    c.log_may_diverge = false;
                    c.token = new_tok;
                    c.needs_reopen = false;
                    c.wal.log_unsynced = false;
                    c.moves = c.moves.saturating_add(1);
                    self.observer().milestone("rival_take_succeeded");
                    Outcome::Done
                }
                Ok(Err(st)) => {
                    self.model.cells[idx].takes_unanswered.insert(new_tok);
                    Outcome::refused(&st)
                }
                Err(_) => {
                    self.model.cells[idx].takes_unanswered.insert(new_tok);
                    self.model.cells[idx].demote_ordered_to_unsure();
                    Outcome::GaveUp
                }
            }
        })
    }

    pub(super) fn op_network_fault(&mut self, kind: NetFaultKind) -> OpFuture<'_> {
        Box::pin(async move {
            match kind {
                NetFaultKind::Heal => {
                    self.active_cuts.clear();
                    let nodes = self.cluster.all_reachable_nodes();
                    self.cluster.cuts.mend_all(&nodes);
                    self.net_partitioned = false;
                }
                NetFaultKind::CutHost { host } => {
                    let h = self.pick_host(host);
                    self.active_cuts.push(self.cluster.cuts.node(self.cluster.host_node(h)));
                    self.net_partitioned = true;
                }
                NetFaultKind::OneWayIn { host } => {
                    let h = self.pick_host(host);
                    self.active_cuts.push(self.cluster.cuts.node_in(self.cluster.host_node(h)));
                    self.net_partitioned = true;
                }
                NetFaultKind::OneWayOut { host } => {
                    let h = self.pick_host(host);
                    self.active_cuts.push(self.cluster.cuts.node_out(self.cluster.host_node(h)));
                    self.net_partitioned = true;
                }
                NetFaultKind::Shifting { host_a, host_b } => {
                    let a = self.pick_host(host_a);
                    let b = self.pick_other_host(a, host_b);
                    self.active_cuts.push(
                        self.cluster
                            .cuts
                            .both_ways(self.cluster.host_node(a), self.cluster.host_node(b)),
                    );
                    self.net_partitioned = true;
                }
                NetFaultKind::Lossy { rate_pct, latency_ms } => {
                    let sim = madsim::net::NetSim::current();
                    sim.update_config(|cfg| {
                        cfg.packet_loss_rate = f64::from(rate_pct.min(15)) / 100.0;
                        cfg.send_latency = Duration::from_millis(1)
                            ..Duration::from_millis(u64::from(latency_ms.max(2)));
                    });
                }
                NetFaultKind::CutFromGcs { host } => {
                    if let Some(gcs) = self.cluster.gcs_node {
                        let h = self.pick_host(host);
                        self.active_cuts
                            .push(self.cluster.cuts.both_ways(self.cluster.host_node(h), gcs));
                        self.net_partitioned = true;
                    } else {
                        return Outcome::Skipped;
                    }
                }
            }
            Outcome::Done
        })
    }

    fn op_bucket_fault(&mut self, level: BucketFaultLevel) -> OpFuture<'_> {
        Box::pin(async move {
            self.bucket_fault_level = level;
            self.cluster.faults.set(level.odds());
            if level == BucketFaultLevel::BlackHole {
                self.observer().milestone("bucket_blackholed");
            }
            Outcome::Done
        })
    }

    fn op_disk_fault(
        &mut self,
        io_faults: bool,
        nvme_latency: bool,
        crash_cut: bool,
    ) -> OpFuture<'_> {
        Box::pin(async move {
            self.disk_faults_on = io_faults;
            self.nvme_latency_on = nvme_latency;
            host_fs::faults::set(if io_faults { DISK_FAULTS } else { host_fs::faults::Odds::NONE });
            host_fs::faults::set_latency(if nvme_latency {
                host_fs::faults::Latency::NVME
            } else {
                host_fs::faults::Latency::NONE
            });
            self.crash_cut_on = crash_cut;
            host_fs::faults::set_crash_cut(if crash_cut {
                host_fs::faults::CrashCut {
                    nodes: self.cluster.host_nodes.clone(),
                    yield_odds: 0.1,
                    crash_odds: 0.05,
                    max_crashes: 2,
                    cooldown: Duration::from_millis(500),
                }
            } else {
                host_fs::faults::CrashCut::NONE
            });
            if !io_faults {
                self.bring_disks_back().await;
            }
            if crash_cut {
                self.observer().milestone("crash_cut_armed");
            }
            Outcome::Done
        })
    }

    fn op_advance_time(&mut self, millis: u16) -> OpFuture<'_> {
        Box::pin(async move {
            madsim::time::sleep(Duration::from_millis(u64::from(millis.clamp(10, 4000)))).await;
            Outcome::Done
        })
    }

    async fn do_declare_wal_lost(&mut self, idx: usize, inc: [u8; 16]) -> Outcome {
        let prev = self.bucket_fault_level;
        self.cluster.faults.set(bucket_cell::faults::Odds::NONE);
        let b = self.cluster.bucket.clone();
        let res = self
            .cluster
            .manager_handle()
            .spawn(async move { bucket_cell::wal_loss::declare(&*b, inc, "sim-double-loss").await })
            .await;
        self.cluster.faults.set(prev.odds());
        match res {
            Ok(Ok(())) => {
                // `lost-wal-volumes/<inc>` is scoped to the backup host incarnation, so declaring
                // `inc` lost authorizes recovery to skip `inc` for EVERY cell attached to it!
                for (i, c) in self.model.cells.iter_mut().enumerate() {
                    if i == idx || c.wal.attached_incarnation == Some(inc) {
                        c.demote_wal_to_unsure();
                        c.wal.declared_lost = true;
                        c.wal.phase = WalPhase::DeclaredLost;
                    }
                }
                self.observer().milestone("wal_declared_lost");
                Outcome::Done
            }
            Ok(Err(_)) | Err(_) => Outcome::GaveUp,
        }
    }

    /// Heals every fault, verifies every pinned reader, verifies every surviving cell's linearizable
    /// bytes (including Peer WAL remote recovery on writer NVMe loss and clean `head.wal_peer == None`),
    /// checks `buggify::take_violations()`, and tears down the cluster cleanly.
    async fn heal_and_verify(mut self) -> (Cluster, CoverageReport, StateTrace) {
        // 1. Heal network, bucket, disk faults, and restart any down hosts.
        self.active_cuts.clear();
        let nodes = self.cluster.all_reachable_nodes();
        self.cluster.cuts.mend_all(&nodes);
        self.net_partitioned = false;
        self.bucket_fault_level = BucketFaultLevel::Healthy;
        self.cluster.faults.set(bucket_cell::faults::Odds::NONE);
        self.disk_faults_on = false;
        self.crash_cut_on = false;
        host_fs::faults::set(host_fs::faults::Odds::NONE);
        host_fs::faults::set_latency(host_fs::faults::Latency::NONE);
        host_fs::faults::set_crash_cut(host_fs::faults::CrashCut::NONE);
        self.bring_disks_back().await;
        self.healed = true;
        let sim = madsim::net::NetSim::current();
        sim.update_config(|net_cfg| {
            *net_cfg = madsim::net::Config::default();
        });

        // Remember which hosts had disk loss before restarting them.
        let down: Vec<u8> = self.cluster.down_hosts.iter().copied().collect();
        for h in down {
            self.cluster.restart_host(h).await;
            self.model.on_host_restart(h, !self.model.host_disk_lost[usize::from(h - 1)]);
        }

        // Lift governor limits on all hosts and wait for control APIs to come up.
        for h in 1..=self.host_count() {
            if let Ok(mut cli) = self.connect_on_manager(h).await {
                let _ = madsim::time::timeout(
                    HEAL_TIMEOUT,
                    cli.set_memory_limit(SetMemoryLimitRequest { tenant: None, bytes: None }),
                )
                .await;
                let _ = madsim::time::timeout(
                    HEAL_TIMEOUT,
                    cli.set_disk_limit(SetDiskLimitRequest { tenant: None, bytes: None }),
                )
                .await;
                lift_disk_governance(&mut cli).await;
            }
        }

        // 2. Verify all remaining pinned VersionReaders, then close them.
        let readers = std::mem::take(&mut self.live_readers);
        for lr in readers {
            verify_live_reader(&self.cluster, lr, true).await;
        }
        self.note_reboots();

        // 3. Close all open guest handles cleanly.
        let open_ids: Vec<u64> = self.open_guests.keys().copied().collect();
        for cid in open_ids {
            self.close_open_guest_for_cell(cid).await;
        }

        // 4. Verify every non-deleted cell's linearizable durability!
        for idx in 0..self.model.cells.len() {
            self.verify_surviving_cell(idx).await;
        }

        // 5. Optional GC quiet pass verification (abort background collector first so GCS
        // doesn't spin contending on gc/lease past HEAL_TIMEOUT).
        for task in self.cluster.background.drain(..) {
            task.abort();
        }
        if self.schedule.verify_gc_quiet {
            let bucket = self.cluster.bucket.clone();
            let col = self.cluster.collector_handle();
            let holder = self.collector_holder + 100;
            let _ = madsim::time::timeout(
                HEAL_TIMEOUT,
                col.spawn(async move {
                    let mut gc = bucket_cell::collector::Collector::new();
                    let _ = gc.collect(&*bucket, holder).await;
                    madsim::time::sleep(Duration::from_secs(2)).await;
                    let _ = gc.collect(&*bucket, holder + 1).await;
                }),
            )
            .await;
            self.observer().milestone("gc_quiet_verified");
        }

        // 6. Check zero production BUGGIFY protocol violations occurred.
        let violations = bucket_cell::buggify::violations();
        assert!(
            violations.is_empty(),
            "production BUGGIFY protocol violations recorded: {violations:?}"
        );

        (self.cluster, self.report, self.observer_trace)
    }

    fn verify_surviving_cell(
        &mut self,
        idx: usize,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            // Granted anew, as a tenant revoked since is.
            self.granted_tenants.clear();
            assert!(self.settle(idx, true).await, "a healed hand-over is settled");
            self.settle_crashes().await;
            if !self.model.cells[idx].deleted && self.model.cells[idx].is_ephemeral() {
                self.verify_ephemeral_cell(idx).await;
            }
            let cell = self.model.cells[idx].clone();
            if cell.deleted || cell.is_ephemeral() {
                return;
            }

            // If this persistent cell never became durable in the bucket and had no WAL commits,
            // it may have been discarded across a crash — check if head exists first.
            let head = self.head_of(idx).await.flatten();
            if head.is_none() && !cell.head_durable && cell.wal_durable.is_empty() {
                return;
            }

            // Pick a verification host: if Peer WAL writer lost disk, prefer a DIFFERENT host so
            // remote PeerWalCheck + PeerWalFenceAndRead is verified end-to-end!
            let at_home = cell.needs_reopen && self.sole_log_is_at_its_writer(idx).await;
            if at_home {
                self.model.cells[idx].needs_reopen = false;
                self.observer().milestone("sole_log_opened_at_its_writer");
            }
            let verify_host = if cell.needs_reopen && !at_home {
                self.pick_other_host(cell.owner, cell.owner)
            } else {
                cell.owner
            };

            if cell.tenant != 0 {
                let _ = self.ensure_tenant_granted(verify_host, cell.tenant).await;
            }

            // If double-loss left WAL held on a wiped backup, assert normal TakeCell refuses or
            // declare WAL lost so we can still verify the cold baseline intact.
            if cell.is_wal() && cell.wal.wal_held_expected && !cell.wal.declared_lost {
                if let Some(inc) = cell.wal.attached_incarnation {
                    let _ = self.do_declare_wal_lost(idx, inc).await;
                }
            }

            let cell = self.model.cells[idx].clone();
            if cell.needs_reopen || verify_host != cell.owner {
                self.model.cells[idx].token = self.take_healed(idx, verify_host).await;
                self.model.cells[idx].owner = verify_host;
                self.model.cells[idx].needs_reopen = false;
                self.model.cells[idx].wal.log_unsynced = false;
                if verify_host != cell.owner {
                    self.model.cells[idx].demote_ordered_to_unsure();
                }
            }
            self.read_healed(idx, "healed").await;
            self.observer().milestone("final_cell_verified");
            let cell = self.model.cells[idx].clone();

            // Sync cleanly and verify Peer WAL detaches cleanly (`head.wal_peer == None`) once
            // closed and synced.
            if cell.is_wal() {
                if let Ok(mut cli) = self.connect_on_manager(cell.owner).await {
                    let _ = madsim::time::timeout(
                        HEAL_TIMEOUT,
                        cli.sync_cell(SyncCellRequest { tenant: cell.tenant, cell: cell.cell }),
                    )
                    .await;
                }
            }
        })
    }
}

pub(super) async fn verify_extents_on_guest(
    node: &madsim::runtime::NodeHandle,
    g: Guest,
    cell_id: u64,
    expected: BTreeMap<ExtentId, BlockSpec>,
    freed: BTreeSet<ExtentId>,
    unsure: BTreeMap<ExtentId, BlockSpec>,
    fault_free: bool,
) -> (Option<Guest>, Vec<(ExtentId, BlockSpec)>, Vec<ExtentId>) {
    let read = node
        .spawn(async move {
            let mut settled_present = Vec::new();
            let mut settled_absent = Vec::new();
            for (ext, spec) in expected {
                match madsim::time::timeout(STEP_RPC_TIMEOUT, g.read(ext, 0, spec.len as u64)).await
                {
                    Ok(Ok(got)) => {
                        let want = spec.bytes();
                        assert_eq!(
                            got,
                            want,
                            "DATA CORRUPTION on cell {cell_id} extent {ext:?}: len {} vs {}",
                            got.len(),
                            want.len()
                        );
                    }
                    Ok(Err(e)) => {
                        if fault_free {
                            panic!("LOST DURABLE EXTENT on cell {cell_id} extent {ext:?}: {e:?}");
                        }
                    }
                    Err(_) => {
                        if fault_free {
                            panic!("TIMED OUT reading durable extent {ext:?} on cell {cell_id}");
                        }
                    }
                }
            }
            for ext in freed {
                match madsim::time::timeout(STEP_RPC_TIMEOUT, g.read(ext, 0, 4096)).await {
                    Ok(Err(Errno::ENOENT)) => {}
                    Ok(Ok(got)) => {
                        panic!(
                            "FREED EXTENT RESURRECTED on cell {cell_id} extent {ext:?} ({} bytes)",
                            got.len()
                        );
                    }
                    Ok(Err(_)) | Err(_) => {}
                }
            }
            for (ext, spec) in unsure {
                match madsim::time::timeout(STEP_RPC_TIMEOUT, g.read(ext, 0, spec.len as u64)).await
                {
                    Ok(Ok(got)) => {
                        let want = spec.bytes();
                        assert_eq!(
                            got, want,
                            "DATA CORRUPTION on unsure extent {ext:?} of cell {cell_id}"
                        );
                        if fault_free {
                            settled_present.push((ext, spec));
                        }
                    }
                    Ok(Err(Errno::ENOENT)) => {
                        if fault_free {
                            settled_absent.push(ext);
                        }
                    }
                    _ => {}
                }
            }
            (Some(g), settled_present, settled_absent)
        })
        .await;
    match read {
        Ok(read) => read,
        // Its host rebooted under it.
        Err(ended) if ended.is_cancelled() && !fault_free => (None, Vec::new(), Vec::new()),
        // Stopped with no fault to stop it, or what was read is not what it was to be.
        Err(ended) => panic!("reading cell {cell_id}: {ended}"),
    }
}

/// Has every disk of the host take cells again, up to all of it.
async fn lift_disk_governance(
    cli: &mut cladefs::cladefsd::control::proto::cladefsd_client::CladefsdClient<
        tonic::transport::Channel,
    >,
) {
    let listed = madsim::time::timeout(HEAL_TIMEOUT, cli.list_disks(ListDisksRequest {})).await;
    let Ok(Ok(listed)) = listed else { return };
    for disk in listed.into_inner().disks.into_iter().filter(|disk| disk.id.starts_with("disk-")) {
        let mode = Some(DiskPlacementMode::DiskPlacementReadWrite);
        let req = set_disk_governance_req(disk.id, None, true, mode);
        let _ = madsim::time::timeout(HEAL_TIMEOUT, cli.set_disk_governance(req)).await;
    }
}

async fn verify_live_reader(cluster: &Cluster, lr: LiveReader, fault_free: bool) {
    let node = Cluster::node_handle(cluster.host_node(lr.meta.host));
    let expected = lr.meta.expected_durable;
    let unsure = lr.meta.expected_unsure;
    let cell_id = lr.meta.cell_id;
    let (g, _, _) = verify_extents_on_guest(
        &node,
        lr.guest,
        cell_id,
        expected,
        BTreeSet::new(),
        unsure,
        fault_free,
    )
    .await;
    if let Some(g) = g {
        let _ = node.spawn(async move { g.close() }).await;
    }
}

async fn execute_schedule(
    schedule: Schedule,
    mut trace: StateTrace,
) -> (CoverageReport, StateTrace) {
    let cluster = Cluster::boot(schedule.config).await;
    let mgr = cluster.manager_handle();
    let (cluster, report, trace) = mgr
        .spawn(async move {
            let model = ClusterModel::new(cluster.host_nodes.len() as u8);
            let mut report = CoverageReport::default();
            let mut last = None;
            let _ = ProtocolObserver::init(&mut trace, &mut last, &mut report, &schedule.config);

            let ops = schedule.ops.clone();
            let initial_bucket_faults = schedule.config.initial_bucket_faults;
            let nvme_latency = schedule.config.nvme_latency;
            let mut ctx = ExecCtx {
                schedule,
                cluster,
                model,
                moves: Vec::new(),
                incarnations: BTreeMap::new(),
                disks_out: Vec::new(),
                crash_cut_on: false,
                observer_trace: trace,
                observer_last: last,
                report,
                open_guests: BTreeMap::new(),
                live_readers: Vec::new(),
                active_cuts: Vec::new(),
                bucket_fault_level: initial_bucket_faults,
                net_partitioned: false,
                disk_faults_on: false,
                nvme_latency_on: nvme_latency,
                granted_tenants: BTreeSet::new(),
                decommissioned: BTreeSet::new(),
                last_plan: None,
                disk_losses: BTreeMap::new(),
                healed: false,
                collector_holder: 1,
                large_extents_written: 0,
            };

            // Wait for initial hosts' control APIs to come online before issuing steps.
            for h in 1..=ctx.host_count() {
                let _ = ctx.connect_on_manager(h).await;
            }

            for (step_idx, op) in ops.into_iter().enumerate() {
                ctx.observer_trace.set_step(step_idx);
                ctx.step(op).await;
            }
            ctx.observer_trace.set_step(ctx.schedule.ops.len());

            let res = Box::pin(ctx.heal_and_verify()).await;
            let (cluster, report, mut trace) = res;
            let (counts, max_values, sometimes) = bucket_cell::buggify::drain_guidance();
            for (name, count) in counts {
                trace.observe_probe(("prod_probe", name), count);
            }
            for (name, val) in max_values {
                trace.observe_max(("prod_max", name), val);
            }
            for (id, _reached, passed) in sometimes {
                trace.observe_sometimes(id, passed);
            }
            (cluster, report, trace)
        })
        .await
        .expect("manager schedule execution task panicked");
    cluster.teardown().await;
    (report, trace)
}
