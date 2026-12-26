// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Single unified MadSim execution engine & linearizability oracle.
//!
//! Executes any [`Schedule`] — whether decoded from a coverage-guided fuzz tape (`tape.rs`) or
//! generated from a deterministic seed profile (`seed_gen.rs`) — against real `cladefsd` daemons,
//! real `bucket_cell::collector::Collector`, real Peer WAL streams, real ephemeral live migrations,
//! and real GCS/in-memory buckets, while feeding protocol transitions into [`ProtocolObserver`].

use super::cluster::{Cluster, Cut, SCHEDULE_DISK_FAULTS, cells_marked, control, peer};
use super::config::BucketFaultLevel;
use super::coverage_guards::{SimCellKind, SimCommit, SimFsync};
use super::model::{
    BlockSpec, CellModel, ClusterModel, Ending, Handing, Migrating, Offer, PinnedReader,
    Publicness, VersionSnapshot, is_loss_error, says_wal_held,
};
use super::observer::{
    ActiveFaults, CoverageReport, Outcome, ProtocolObserver, StepObservation, WalPhase, steps_told,
};
use super::ops::{
    DiskGovAction, HandoverAction, NetFaultKind, Op, PressureAction, Schedule, StaleAsk,
};
use super::reopening::ObjectsCopy;
use super::rpc::{
    CreateSpec, ForkSpec, TakeSpec, create_cell_req, fork_cell_req, set_disk_governance_req,
    set_scoped_peers_req, take_cell_req,
};
use super::tape;
use bucket_cell::object_bucket::ObjectBucket;
use cladefs::cladefsd::Daemon;
use cladefs::cladefsd::control::proto::cladefsd_client::CladefsdClient;
use cladefs::cladefsd::control::proto::{
    AbortCellHandoverRequest, AbortEphemeralMigrationRequest, AbortEphemeralPromotionRequest,
    AllowCellPreCopyRequest, CancelCellPreCopyRequest, CellHandover, CreateCellRequest,
    DecommissionHostRequest, DeleteCellRequest, DiskPlacementMode, DropCellRequest,
    DropVersionsRequest, ForgetTenantKeysRequest, GetCellDiskUsageRequest, GetCountersRequest,
    GetStatsRequest, GetTenantDiskRequest, GrantRequest, HandOverEphemeralCellRequest,
    HandoverCell, ListCellsRequest, ListDisksRequest, ListEphemeralHostsRequest,
    ListVersionsRequest, MakePublicRequest, MakeVersionRequest, MigrateEphemeralCellRequest,
    PlaceCellRequest, PreCopyCellHandoverRequest, PrepareEphemeralPromotionRequest,
    PromoteEphemeralCellRequest, QuiesceCellHandoverRequest, ReceiveCellHandoverRequest,
    ResizeCellRequest, RevokeRequest, SetDiskLimitRequest, SetDiskWeightRequest,
    SetMemoryLimitRequest, SetMemoryWeightRequest, SetTenantInFlightRequest, ShareVersionRequest,
    ShredCellRequest, ShrinkMemoryRequest, StartCellHandoverRequest, StatCellRequest,
    SyncCellRequest, WaitEphemeralHandOverRequest, WarmVersionRequest,
};
use cladefs::cladefsd::guest::Guest;
use cladefs_core::{CellId, Errno, ExtentId};
use fuzz_engine::StateTrace;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tonic::transport::Channel;

const STEP_RPC_TIMEOUT: Duration = Duration::from_secs(8);
/// How long a collector's pass may take, in a bucket that may be failing.
const COLLECTED_WITHIN: Duration = Duration::from_secs(8);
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
        host_fs::faults::set_crash_cut(host_fs::faults::CrashCut::NONE);
        bucket_cell::buggify::disable();
        host_fs::clear_thread_state();
        node_local::prune_dead_runtimes();
    }
}

/// Live open guest handle held across steps on a host (`GuestOpen` / `GuestClose`).
pub(super) struct OpenGuest {
    pub(super) host: u8,
    pub(super) guest: Guest,
}

/// What a guest's burst of commits told.
#[derive(Default)]
struct Burst {
    /// The writes of each commit told done, in order.
    told: Vec<(SimCommit, Vec<(ExtentId, BlockSpec)>)>,
    /// Those asked for since the last one.
    asked: Vec<(ExtentId, BlockSpec)>,
}

impl Burst {
    /// A commit of `commit` was told, of all asked for before it.
    fn told(&mut self, commit: SimCommit) {
        self.told.push((commit, std::mem::take(&mut self.asked)));
    }
}

/// Live open `VersionReader` guest handle pinned across mutations/GC.
pub(super) struct LiveReader {
    pub(super) meta: PinnedReader,
    pub(super) guest: Guest,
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

type OpFuture<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = Outcome> + Send + 'a>>;

pub(super) struct ExecCtx {
    pub(super) schedule: Schedule,
    pub(super) cluster: Cluster,
    pub(super) model: ClusterModel,
    pub(super) observer_trace: StateTrace,
    pub(super) observer_last: Option<StepObservation>,
    pub(super) report: CoverageReport,
    pub(super) open_guests: BTreeMap<u64, OpenGuest>,
    pub(super) live_readers: Vec<LiveReader>,
    pub(super) active_cuts: Vec<Cut>,
    pub(super) bucket_fault_level: BucketFaultLevel,
    pub(super) net_partitioned: bool,
    pub(super) disk_faults_on: bool,
    pub(super) crash_cuts_on: bool,
    /// How many of the crash cuts armed last fired, as far as the model was told.
    pub(super) crash_cuts_met: usize,
    pub(super) nvme_latency_on: bool,
    pub(super) collector_holder: u64,
    /// How many reopening checks ran, each its shadow at an address of its own.
    pub(super) reopened: usize,
    pub(super) large_extents_written: usize,
    /// The hosts whose daemon was started during the last call ([`ExecCtx::ask`]).
    pub(super) rebooted: BTreeSet<u8>,
    /// Whether the last call's daemon was gone before it answered, not only slow to.
    pub(super) hung_up: bool,
}

/// Why a cell was not taken ([`ExecCtx::take_or_place`]).
#[derive(Debug)]
pub(super) struct NotTaken {
    /// What refused it; `None` if a call gave no answer.
    pub refused: Option<tonic::Status>,
    /// Whether a taking may have begun: not if a call before it failed.
    pub begun: bool,
}

impl NotTaken {
    fn before(refused: Option<tonic::Status>) -> NotTaken {
        NotTaken { refused, begun: false }
    }

    fn taking(refused: Option<tonic::Status>) -> NotTaken {
        NotTaken { refused, begun: true }
    }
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

    fn pick_host(&self, selector: u8) -> u8 {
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
            let h = (selector % n + offset) % n + 1;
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

    /// Whether nothing now excuses a read that fails. Packets lost or slow don't, nor NVMe latency:
    /// a read within [`STEP_RPC_TIMEOUT`] outlasts them. Crash cuts armed do: they kill the host.
    fn fault_free(&self) -> bool {
        self.bucket_fault_level == BucketFaultLevel::Healthy
            && !self.net_partitioned
            && !self.disk_faults_on
            && !self.crash_cuts_on
    }

    /// Starts `host`, down, with its disk as it is.
    pub(super) async fn start_host(&mut self, host: u8) {
        self.cluster.restart_host(host).await;
        self.model.on_host_restart(host);
    }

    /// Tells the model of the hosts whose process died unasked since the last step: by a crash cut
    /// amid a system call, or as its boot failed. Each lost what it had not synced, as in
    /// [`Op::CrashHost`] with its disk kept, and is started again at once.
    pub(super) async fn note_unasked_crashes(&mut self) {
        let met = host_fs::faults::crash_cut_hits();
        for _ in self.crash_cuts_met..met {
            self.observer().milestone("disk_crash_cut");
        }
        self.crash_cuts_met = met;
        // Another may die while one is started.
        loop {
            self.note_reboots();
            let exited = (1..=self.host_count()).find(|&h| {
                let node = self.cluster.host_node(h);
                !self.is_host_down(h) && madsim::runtime::Handle::current().is_exit(node)
            });
            let Some(h) = exited else { return };
            self.note_unasked_crash(h);
            self.start_host(h).await;
        }
    }

    /// Tells the model of the hosts that died unasked and are up again by themselves: those that did
    /// since it was told last.
    fn note_reboots(&mut self) -> BTreeSet<u8> {
        let mut rebooted = BTreeSet::new();
        for h in 1..=self.host_count() {
            if self.cluster.state.take_unasked_boot(h) && !self.is_host_down(h) {
                self.note_unasked_crash(h);
                self.model.on_host_restart(h);
                rebooted.insert(h);
            }
        }
        rebooted
    }

    fn note_unasked_crash(&mut self, host: u8) {
        self.close_all_guests_on_host(host);
        self.model.on_host_crash(host, false, 0);
        self.observer().milestone("host_died_unasked");
    }

    /// What `call`, an RPC of a step's, answered; `Err(None)` if nothing in a step's time, or its
    /// daemon died with it: asked, it may have done all of it, or nothing.
    ///
    /// The model hears first of every daemon started since: what answers is the daemon that is up,
    /// which has of its cells what the crash before it left, not what the one before was told.
    async fn ask<T>(
        &mut self,
        call: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
    ) -> Result<T, Option<tonic::Status>> {
        let answered = madsim::time::timeout(STEP_RPC_TIMEOUT, call).await;
        self.rebooted = self.note_reboots();
        let gone = |status: &tonic::Status| status.code() == tonic::Code::Unavailable;
        self.hung_up = matches!(&answered, Ok(Err(status)) if gone(status));
        match answered {
            Ok(Ok(answer)) => Ok(answer.into_inner()),
            // No daemon says so: the connection does, once its host is gone.
            Ok(Err(_)) if self.hung_up => Err(None),
            Ok(Err(status)) => Err(Some(status)),
            Err(_) => Err(None),
        }
    }

    /// What `call`, as [`Self::ask`] asks it, answered; or the step's outcome.
    async fn answer<T>(
        &mut self,
        call: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
    ) -> Result<T, Outcome> {
        self.ask(call).await.map_err(not_done)
    }

    /// Has `host` drop the copy it has of cell `idx`, whose owner another is or is to be anew.
    async fn drop_copy(
        &mut self,
        cli: &mut CladefsdClient<Channel>,
        idx: usize,
        host: u8,
    ) -> Result<(), Option<tonic::Status>> {
        let cell = &mut self.model.cells[idx];
        cell.copy_in_doubt(host);
        let dropping = DropCellRequest { tenant: cell.tenant, cell: cell.cell };
        self.ask(cli.drop_cell(dropping)).await?;
        self.model.cells[idx].copy_gone(host);
        Ok(())
    }

    /// Whether cell `idx`'s head is at `token` or past it: a taking with it landed.
    async fn landed(&self, idx: usize, token: u64) -> bool {
        let cell = &self.model.cells[idx];
        let id = CellId { tenant: cell.tenant, id: cell.cell };
        let bucket = self.bucket_beneath_faults().await;
        let head = bucket_cell::head::get(&*bucket, id).await;
        head.expect("a bucket of no faults reads").is_some_and(|head| head.token >= token)
    }

    /// The bucket's objects as they are, whatever its faults.
    async fn bucket_beneath_faults(&self) -> Arc<ObjectBucket> {
        let ObjectsCopy { bucket, writing } = self.cluster.copy_objects();
        writing.await;
        bucket
    }

    /// Tells the model of a Peer WAL of cell `idx` that the next host to take it recovers nothing of:
    /// its head names none, the cell's commits uploaded or a take told to drop it landed whenever it
    /// did, or it was declared lost.
    async fn note_peer_wal(&mut self, idx: usize) {
        let cell = &self.model.cells[idx];
        if !cell.logs.in_peer_wal() {
            return;
        }
        let id = CellId { tenant: cell.tenant, id: cell.cell };
        let bucket = self.bucket_beneath_faults().await;
        let head = bucket_cell::head::get(&*bucket, id).await.expect("a bucket of no faults reads");
        let Some(head) = head else { return };
        let lost = bucket_cell::head::peer_lost(&*bucket, &head).await;
        if head.wal_peer.is_none() || lost.expect("a bucket of no faults reads") {
            self.model.cells[idx].logs.peer_wal_gone();
        }
    }

    /// Tells the model of a take of cell `idx` with `token`, told to drop its Peer WAL, that ended as
    /// `why` says: the WAL is as it was only if the take surely never got to it.
    async fn forced_take_failed(&mut self, idx: usize, token: u64, why: &NotTaken) {
        if !why.begun {
            return;
        }
        let landed = self.landed(idx, token).await;
        // Refused, its daemon asks the bucket no more, unless it gave up waiting for it.
        let over = why.refused.as_ref().is_some_and(|status| {
            !matches!(status.code(), tonic::Code::DeadlineExceeded | tonic::Code::Cancelled)
        });
        if over && !landed {
            return self.observer().milestone("wal_kept_by_a_refused_drop");
        }
        self.model.cells[idx].forced_take_unsure();
        if landed && why.refused.is_some() {
            self.observer().milestone("wal_dropped_by_a_refused_take");
        } else if landed && self.hung_up {
            self.observer().milestone("wal_dropped_by_a_dying_daemon");
        }
    }

    fn is_host_down(&self, host: u8) -> bool {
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

    async fn connect_on_manager(&self, host: u8) -> Result<CladefsdClient<Channel>, String> {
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

    /// The incarnation `host` holds ephemeral cells as, though it be down or booting; 0 if it never
    /// had one on its disk.
    pub(super) fn ephemeral_incarnation(&self, host: u8) -> u64 {
        self.cluster.state.incarnation(host).unwrap_or(0)
    }

    async fn connect_guest_for(&self, host: u8, tenant: u64) -> Result<Guest, Errno> {
        if self.is_host_down(host) {
            return Err(Errno::EIO);
        }
        let Some(daemon) = self.cluster.state.daemon(host).filter(|d| d.serving()) else {
            return Err(Errno::EIO);
        };
        let node = Cluster::node_handle(self.cluster.host_node(host));
        match node.spawn(async move { connect_guest_of(&daemon, tenant).await }).await {
            Ok(res) => res,
            Err(_) => Err(Errno::EIO),
        }
    }

    /// Opens cell `idx` to write on `host`, its owner or not.
    async fn open_guest_on(&self, idx: usize, host: u8) -> Result<Guest, Errno> {
        let cell = &self.model.cells[idx];
        let (tenant, kind) = (cell.tenant, cell.kind);
        let id = CellId { tenant, id: cell.cell };
        let guest = self.connect_guest_for(host, tenant).await?;
        let node = Cluster::node_handle(self.cluster.host_node(host));
        let opening = node.spawn(async move {
            let open = open_cell_of(&guest, id, kind);
            let opened = madsim::time::timeout(STEP_RPC_TIMEOUT, open).await;
            match opened.unwrap_or(Err(Errno::ETIMEDOUT)) {
                Ok(()) => Ok(guest),
                Err(errno) => {
                    guest.close();
                    Err(errno)
                }
            }
        });
        // Its host died meanwhile, or the opening was cut off.
        opening.await.unwrap_or(Err(Errno::EIO))
    }

    pub(super) async fn open_guest_on_cell(&mut self, cell_idx: usize) -> Result<Guest, Errno> {
        let owner = self.model.cells[cell_idx].owner;
        let mut opened = self.open_guest_on(cell_idx, owner).await;
        // It moved on from the copy it was placed on, which only the opening compares with the
        // bucket: its manager drops the copy, as when the placing itself is refused.
        if matches!(opened, Err(Errno::ESTALE)) && self.model.cells[cell_idx].on_left_copy {
            let token = self.model.alloc_token();
            let made = self.make_again(cell_idx, owner, token, false).await;
            let cell = &mut self.model.cells[cell_idx];
            cell.maybe_dropped();
            if made.is_ok() {
                cell.taken(owner, token, false);
                opened = self.open_guest_on(cell_idx, owner).await;
            }
        }
        // A public base opens to no writer, on the host that made it one, and nothing else does so.
        let cell = &mut self.model.cells[cell_idx];
        if opened.is_ok() {
            (cell.opened_by_owner, cell.on_left_copy) = (true, false);
        }
        let refused = matches!(opened, Err(Errno::EPERM));
        assert!(
            match cell.public() {
                Publicness::Yes => opened.is_err(),
                Publicness::Maybe => true,
                Publicness::No => !refused,
            },
            "opened to write: {:?}; public as told: {cell:?}",
            opened.as_ref().map(|_| ())
        );
        opened
    }

    pub(super) async fn close_open_guest_for_cell(&mut self, cell_id: u64) {
        if let Some(og) = self.open_guests.remove(&cell_id) {
            if !self.is_host_down(og.host) {
                let node = Cluster::node_handle(self.cluster.host_node(og.host));
                let _ = node.spawn(async move { og.guest.close() }).await;
            }
            if let Some(c) = self.model.cells.iter_mut().find(|c| c.cell == cell_id) {
                c.guest_open = false;
            }
        }
    }

    pub(super) fn close_all_guests_on_host(&mut self, host: u8) {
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

    async fn bucket_head_get(
        &self,
        cell_id: bucket_cell::layout::CellId,
    ) -> Option<bucket_cell::layout::Head> {
        if self.bucket_fault_level == BucketFaultLevel::BlackHole {
            return None;
        }
        let b = self.cluster.bucket.clone();
        madsim::time::timeout(Duration::from_millis(500), bucket_cell::head::get(&*b, cell_id))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
    }

    async fn inspect_wal_peer(&mut self, cell_idx: usize) {
        let cell = &self.model.cells[cell_idx];
        if !cell.is_wal() {
            return;
        }
        let cell_id = bucket_cell::layout::CellId { tenant: cell.tenant, id: cell.cell };
        let owner = cell.owner;
        if let Some(head) = self.bucket_head_get(cell_id).await {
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
            | Op::CollectPass { cell_idx, .. }
            | Op::RivalTake { cell_idx, .. } => self.model.pick_live_cell(cell_idx),
            Op::DeclareWalLost { cell_idx } => self.model.pick_wal_cell(cell_idx),
            Op::MigrateEphemeral { cell_idx, .. }
            | Op::HandOverEphemeral { cell_idx }
            | Op::AbortEphemeralMigration { cell_idx, .. }
            | Op::PrepareEphemeralPromotion { cell_idx }
            | Op::PromoteEphemeral { cell_idx }
            | Op::AbortEphemeralPromotion { cell_idx } => self.model.pick_ephemeral_cell(cell_idx),
            _ => None,
        };
        let before = target_cell.map(|i| self.model.cells[i].abstract_state());

        let outcome = self.exec_op(op, target_cell).await;
        if steps_told() {
            let cell = target_cell.map(|i| self.model.cells[i].cell);
            let (at, host) =
                (madsim::time::Instant::now(), target_cell.map(|i| self.model.cells[i].owner));
            eprintln!("{at:?}: {op:?} of cell {cell:x?} on host {host:?}: {outcome:?}");
        }
        self.note_unasked_crashes().await;
        if faults.disk_faults || self.disk_faults_on {
            // An ordered commit is told before it is at rest: a disk failing its write loses it,
            // its host still up.
            for cell in self.model.cells.iter_mut().filter(|cell| !cell.deleted) {
                cell.demote_ordered_to_unsure();
            }
        }

        let after =
            target_cell.and_then(|i| self.model.cells.get(i)).map(CellModel::abstract_state);
        self.observer()
            .record_step(&op, StepObservation { op_tag: op.tag(), outcome, before, after, faults });
        self.observer().drain_production_guidance();

        // Continuous Antithesis/Falsim numeric guidance watermarks & `sometimes!` goals so the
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
            let local_dirty = cell.local_dirty() as u64;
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
            Op::HandOverEphemeral { .. } => self.op_hand_over_ephemeral(target_cell),
            Op::AbortEphemeralMigration { try_handover_first, .. } => {
                self.op_abort_ephemeral_migration(target_cell, try_handover_first)
            }
            Op::PrepareEphemeralPromotion { .. } => {
                self.op_prepare_ephemeral_promotion(target_cell)
            }
            Op::PromoteEphemeral { .. } => self.op_promote_ephemeral(target_cell),
            Op::AbortEphemeralPromotion { .. } => self.op_abort_ephemeral_promotion(target_cell),
            Op::DecommissionHost { inc_idx } => self.op_decommission_host(inc_idx),
            Op::HandoverCell { target_host, action, .. } => {
                self.op_handover_cell(target_cell, target_host, action)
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
            Op::CollectPass { cell_idx: _, one_cell, kill_midway } => {
                self.op_collect_pass(target_cell, one_cell, kill_midway)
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
            match self.ask(cli.create_cell(req)).await {
                Ok(resp) => {
                    let cell_id = resp.cell;
                    let eph_inc =
                        if use_ephemeral { Some(self.ephemeral_incarnation(h)) } else { None };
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
                    if use_ephemeral {
                        self.observer().milestone("ephemeral_created");
                    } else if effective_fsync == SimFsync::Wal {
                        self.observer().milestone("wal_cell_created");
                    }
                    Outcome::Done
                }
                Err(Some(st)) => {
                    assert!(
                        !is_loss_error(st.message()),
                        "CreateCell reported data loss/corruption: {st}"
                    );
                    Outcome::refused(&st)
                }
                Err(None) => Outcome::GaveUp,
            }
        })
    }

    /// Takes cell `idx` on `host` with `token`. A host that has its directory still, as one started
    /// again with its disk does, is told to place it instead: its local WAL stays, for its next
    /// opening to go on from or refuse (`Wal::rebase`). A copy the cell left, which answers
    /// `ESTALE`, is dropped and the cell made there again, as CreateCell's `ALREADY_EXISTS` asks.
    /// Any hand-over of the cell is settled before ([`Self::settle_handing`]).
    pub(super) async fn take_or_place(
        &mut self,
        idx: usize,
        host: u8,
        token: u64,
        force_drop_wal: bool,
    ) -> Result<(), NotTaken> {
        let connected = self.connect_on_manager(host).await;
        let mut cli = connected.map_err(|_| NotTaken::before(None))?;
        let cell = &self.model.cells[idx];
        assert!(cell.handing.is_none(), "taken with its hand-over unsettled: {cell:?}");
        self.note_peer_wal(idx).await;
        let cell = &self.model.cells[idx];
        let (owner, left) = (cell.owner, host != cell.owner || cell.contested);
        let placing =
            PlaceCellRequest { tenant: cell.tenant, cell: cell.cell, token, require_fsync: None };
        let taking = taking(cell, token, force_drop_wal);
        match self.ask(cli.create_cell(taking)).await {
            Err(Some(st)) if st.code() == tonic::Code::AlreadyExists => {
                if host == owner && force_drop_wal {
                    return Err(NotTaken::before(Some(st)));
                }
            }
            taken => {
                taken.map_err(NotTaken::taking)?;
                // Made there, it had no files there to go on from.
                let cell = &mut self.model.cells[idx];
                cell.copy_gone(host);
                cell.on_left_copy = false;
                return Ok(());
            }
        }
        if !force_drop_wal {
            match self.ask(cli.place_cell(placing)).await {
                Err(Some(st)) if left && st.message().contains("ESTALE") => {
                    // Its owner's, for all the model knows: another host may have the cell.
                    if host == owner {
                        let cell = &mut self.model.cells[idx];
                        cell.demote_ordered_to_unsure();
                        cell.owner_files_left();
                    }
                }
                // What a drop cut short left of it (its host's disk failed), in the way until
                // dropped again. An owner's files gone with no drop of them asked is a loss.
                Err(Some(st)) if left && st.code() == tonic::Code::NotFound => {
                    self.observer().milestone("cut_short_drop_finished");
                }
                placed => {
                    placed.map_err(NotTaken::taking)?;
                    self.model.cells[idx].on_left_copy |= left;
                    return Ok(());
                }
            }
        }
        self.make_again(idx, host, token, force_drop_wal).await
    }

    /// Drops the copy of cell `idx` that it left on `host`, and has the cell made there again.
    pub(super) async fn make_again(
        &mut self,
        idx: usize,
        host: u8,
        token: u64,
        force_drop_wal: bool,
    ) -> Result<(), NotTaken> {
        let connected = self.connect_on_manager(host).await;
        let mut cli = connected.map_err(|_| NotTaken::before(None))?;
        self.drop_copy(&mut cli, idx, host).await.map_err(NotTaken::before)?;
        self.note_peer_wal(idx).await;
        let taking = taking(&self.model.cells[idx], token, force_drop_wal);
        self.ask(cli.create_cell(taking)).await.map_err(NotTaken::taking)?;
        self.model.cells[idx].on_left_copy = false;
        self.observer().milestone("stale_copy_dropped");
        Ok(())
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
            // Unsettled, its taking is not asked, and leaves no doubt of its own.
            if self.settle_handing(idx).await.is_err() {
                return Outcome::GaveUp;
            }
            let cell_id = self.model.cells[idx].cell;
            let old_owner = self.model.cells[idx].owner;
            let expected_inc = self.model.cells[idx].wal.attached_incarnation;

            if old_owner != dst || self.model.cells[idx].needs_reopen {
                self.close_open_guest_for_cell(cell_id).await;
            }
            let new_token = self.model.alloc_token();
            let take_outcome = self.take_or_place(idx, dst, new_token, force_drop_wal).await;
            if let Err(why) = &take_outcome
                && force_drop_wal
            {
                self.forced_take_failed(idx, new_token, why).await;
            }
            match take_outcome.map_err(|why| why.refused) {
                Ok(()) => {
                    let c = &mut self.model.cells[idx];
                    let recovered =
                        !force_drop_wal && c.is_wal() && c.wal.phase == WalPhase::WriterLostLocal;
                    // A take of a cell whose writer and backup are both lost may succeed only if all
                    // was uploaded before: its WAL's commits are still expected, and read back.
                    c.taken(dst, new_token, force_drop_wal);
                    c.head_durable = true;
                    if force_drop_wal {
                        self.observer().milestone("wal_force_dropped");
                    }
                    // Recovered once all its lost writer was told reads back.
                    if recovered && self.op_guest_read_verify(Some(idx)).await == Outcome::Done {
                        self.observer().milestone("wal_remote_recovered");
                    }
                    Outcome::Done
                }
                Err(Some(st)) => {
                    let c = &mut self.model.cells[idx];
                    c.contested = true;
                    assert!(
                        !is_loss_error(st.message()),
                        "TakeCell reported data loss/corruption: {st}"
                    );
                    if self.model.cells[idx].is_wal()
                        && !force_drop_wal
                        && expected_inc.is_some_and(|inc| says_wal_held(&st, inc))
                    {
                        self.observer().milestone("wal_held_refused_naming_incarnation");
                        return Outcome::WalHeldRefused;
                    }
                    Outcome::refused(&st)
                }
                Err(None) => {
                    // It may have landed before `dst` died of it, or, still in flight, may once
                    // faults heal: fencing `old_owner`.
                    let c = &mut self.model.cells[idx];
                    c.contested = true;
                    if old_owner != dst {
                        c.demote_ordered_to_unsure();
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
            match self.ask(cli.place_cell(req)).await {
                Ok(_) => {
                    let old = self.model.cells[idx].token;
                    self.model.cells[idx].stale_tokens.push(old);
                    self.model.cells[idx].fenced(new_token);
                    Outcome::Done
                }
                Err(refused) => {
                    self.model.cells[idx].contested = true;
                    not_done(refused)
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
            match self.ask(cli.drop_cell(DropCellRequest { tenant, cell: cell_id })).await {
                Ok(_) => {
                    let c = &mut self.model.cells[idx];
                    c.needs_reopen = true;
                    c.dropped();
                    Outcome::Done
                }
                Err(refused) => {
                    self.model.cells[idx].maybe_dropped();
                    not_done(refused)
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
            match self.ask(cli.delete_cell(DeleteCellRequest { tenant, cell: cell_id })).await {
                Ok(_) => {
                    self.model.cells[idx].deleted = true;
                    Outcome::Done
                }
                Err(refused) => {
                    let cell = &mut self.model.cells[idx];
                    match &refused {
                        Some(_) => cell.maybe_deleted = true,
                        None => cell.ending_unanswered(Ending::Delete),
                    }
                    not_done(refused)
                }
            }
        })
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
            match self.ask(cli.resize_cell(req)).await {
                Ok(_) => {
                    self.model.cells[idx].capacity = new_cap;
                    Outcome::Done
                }
                Err(refused) => {
                    self.model.cells[idx].capacity_told = false;
                    not_done(refused)
                }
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
            match self.ask(cli.stat_cell(req)).await {
                Ok(resp) => {
                    let stat = resp;
                    let c = &self.model.cells[idx];
                    assert_eq!((stat.tenant, stat.cell), (c.tenant, c.cell));
                    if c.capacity_told {
                        assert_eq!(stat.capacity, c.capacity, "StatCell of {:x}: {stat:?}", c.cell);
                    }
                    if c.public() != Publicness::Maybe {
                        let public = c.public() == Publicness::Yes;
                        assert_eq!(stat.public, public, "StatCell of {:x}: {stat:?}", c.cell);
                    }
                    Outcome::Done
                }
                Err(Some(st)) => {
                    assert!(!is_loss_error(st.message()), "StatCell loss error: {st}");
                    Outcome::refused(&st)
                }
                Err(None) => Outcome::GaveUp,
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
            match self.ask(cli.sync_cell(req)).await {
                Ok(_) => {
                    if self.model.cells[idx].promote_all_to_cold() {
                        self.observer().milestone("settled_by_a_sync");
                    }
                    if self.rebooted.contains(&h) {
                        self.observer().milestone("synced_since_a_reboot");
                    }
                    if !self.model.cells[idx].settled.is_empty() {
                        self.observer().milestone("synced_beside_a_left_log");
                    }
                    Outcome::Done
                }
                Err(Some(st)) => {
                    assert!(!is_loss_error(st.message()), "SyncCell loss error: {st}");
                    Outcome::refused(&st)
                }
                Err(None) => Outcome::GaveUp,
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
            let req = MakePublicRequest {
                tenant: self.model.cells[idx].tenant,
                cell: self.model.cells[idx].cell,
            };
            match self.ask(cli.make_public(req)).await {
                Ok(_) => {
                    self.model.cells[idx].made_public();
                    Outcome::Done
                }
                Err(refused) => {
                    self.model.cells[idx].maybe_made_public();
                    not_done(refused)
                }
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
            match self.ask(cli.make_version(req)).await {
                Ok(resp) => {
                    let made = resp.version;
                    if self.model.cells[idx].version_made(made, keep_last % 4) {
                        self.observer().milestone("settled_by_a_version");
                    }
                    self.observer().milestone("version_made");
                    if self.rebooted.contains(&h) {
                        self.observer().milestone("version_made_since_a_reboot");
                    }
                    Outcome::Done
                }
                Err(Some(st)) => {
                    assert!(!is_loss_error(st.message()), "MakeVersion loss error: {st}");
                    self.model.cells[idx].version_maybe_made(keep_last % 4);
                    Outcome::refused(&st)
                }
                Err(None) => {
                    self.model.cells[idx].version_maybe_made(keep_last % 4);
                    Outcome::GaveUp
                }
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
            let listed = match self.answer(cli.list_versions(req)).await {
                Ok(listed) => listed.versions,
                Err(outcome) => return outcome,
            };
            // Whichever host lists them, those the cell's head names are among them.
            let c = &self.model.cells[idx];
            for v in &c.versions {
                let there = listed.iter().any(|listed| listed.id == v.id && listed.uploaded);
                assert!(
                    there != v.dropped || v.maybe_dropped,
                    "version {} of cell {:x}, dropped: {}, listed on host {h}: {listed:?}",
                    v.id,
                    c.cell,
                    v.dropped,
                );
            }
            self.observer().milestone("versions_listed");
            Outcome::Done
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
            match self.ask(cli.drop_versions(req)).await {
                Ok(_) => {
                    self.model.cells[idx].versions[vi].dropped = true;
                    Outcome::Done
                }
                Err(refused) => {
                    self.model.cells[idx].versions[vi].maybe_dropped = true;
                    not_done(refused)
                }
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
            match self.ask(cli.share_version(req)).await {
                Ok(_) => {
                    self.model.cells[idx].versions[vi].shared = shared;
                    Outcome::Done
                }
                Err(refused) => not_done(refused),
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
            match self.ask(cli.warm_version(req)).await {
                Ok(_) => Outcome::Done,
                Err(refused) => not_done(refused),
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
            match self.ask(cli.fork_cell(req)).await {
                Ok(resp) => {
                    let child_id = resp.cell;
                    let eph_inc =
                        if !use_persistent { Some(self.ephemeral_incarnation(dst)) } else { None };
                    let cross_host = dst != self.model.cells[idx].owner;
                    let cross_tenant = dst_tenant != parent_tenant;
                    let eff_fsync = if use_persistent { fsync } else { SimFsync::Ordered };
                    let child_model = self.model.cells[idx]
                        .fork_from(&ver, child_id, dst_tenant, dst, token, eff_fsync, eph_inc);
                    self.model.cells.push(child_model);
                    self.observer().milestone("fork_created");
                    Outcome::Forked { cross_host, ephemeral: !use_persistent, cross_tenant }
                }
                Err(Some(st)) => {
                    assert!(!is_loss_error(st.message()), "ForkCell loss error: {st}");
                    Outcome::refused(&st)
                }
                Err(None) => Outcome::GaveUp,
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
            match self.open_version_on(h, idx, &ver).await {
                Ok(reader) => {
                    self.model.readers.push(reader.meta.clone());
                    self.live_readers.push(reader);
                    self.observer().milestone("version_reader_pinned");
                    Outcome::Done
                }
                Err(e) => Outcome::Failed { at_commit: false, errno: e.raw() },
            }
        })
    }

    /// Opens version `ver` of cell `idx` read-only on `host`.
    pub(super) async fn open_version_on(
        &mut self,
        host: u8,
        idx: usize,
        ver: &VersionSnapshot,
    ) -> Result<LiveReader, Errno> {
        let cell = &self.model.cells[idx];
        let (kind, version) = (cell.kind, ver.id);
        let meta = PinnedReader {
            tenant: cell.tenant,
            cell_id: cell.cell,
            version_id: version,
            host,
            expected_durable: ver.durable.clone(),
            expected_unsure: ver.unsure.clone(),
        };
        let cell = CellId { tenant: meta.tenant, id: meta.cell_id };
        let guest = self.connect_guest_for(host, cell.tenant).await?;
        let node = Cluster::node_handle(self.cluster.host_node(host));
        let opening = node.spawn(async move {
            let open = async {
                match kind {
                    SimCellKind::Sqlite => guest.open_sqlite_version(cell, version).await.map(drop),
                    SimCellKind::Disk | SimCellKind::Memory => {
                        guest.open_disk_version(cell, version).await.map(drop)
                    }
                }
            };
            let opened = madsim::time::timeout(STEP_RPC_TIMEOUT, open).await;
            match opened.unwrap_or(Err(Errno::ETIMEDOUT)) {
                Ok(()) => Ok(guest),
                Err(errno) => {
                    guest.close();
                    Err(errno)
                }
            }
        });
        // The host died as it opened it.
        let guest = opening.await.unwrap_or(Err(Errno::EIO))?;
        Ok(LiveReader { meta, guest })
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
            let fault_free = self.fault_free();
            if !verify_live_reader(&self.cluster, lr, fault_free).await {
                return Outcome::GaveUp;
            }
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
            let reader = match self.open_version_on(h, idx, &ver).await {
                Ok(reader) => reader,
                Err(e) => return Outcome::Failed { at_commit: false, errno: e.raw() },
            };
            let fault_free = self.fault_free();
            match verify_live_reader(&self.cluster, reader, fault_free).await {
                true => Outcome::Done,
                false => Outcome::GaveUp,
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
            // Bound 4 MiB LargeExtent volume per schedule so repeated mutations cannot fill
            // the in-memory ObjectStore + MemDir past the 512 MiB per-input fuzz heap cap.
            let is_large = size == super::ops::WriteSize::LargeExtent;
            if is_large && self.large_extents_written >= MAX_LARGE_EXTENTS_PER_SCHEDULE {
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
            let is_eph = self.model.cells[idx].is_ephemeral();
            // Ephemeral cells don't upload to bucket — always use Commit::Ordered.
            let eff_commit = if is_eph { SimCommit::Ordered } else { commit };
            let count = if is_large { 1 } else { burst_len.clamp(1, 4) };
            if is_large {
                self.large_extents_written = self.large_extents_written.saturating_add(1);
            }
            let byte_len = size.byte_len();
            self.model.cells[idx].at_rest = false;
            let node = Cluster::node_handle(self.cluster.host_node(owner));
            // Kept here, not on the host: what it told before it died, it told.
            let burst = Arc::new(Mutex::new(Burst::default()));
            let telling = burst.clone();
            let run_res = node
                .spawn(async move {
                    for i in 0..count {
                        let seq = match madsim::time::timeout(STEP_RPC_TIMEOUT, g.next_sequence())
                            .await
                        {
                            Ok(Ok(s)) => s,
                            Ok(Err(e)) => return (g, Err((false, e))),
                            Err(_) => return (g, Err((false, Errno::ETIMEDOUT))),
                        };
                        let ext = ExtentId { cell: cell_id, sequence: seq };
                        let spec = BlockSpec {
                            cell: cell_id,
                            sequence: seq,
                            len: byte_len,
                            salt: salt.wrapping_add(i),
                        };
                        telling.lock().unwrap().asked.push((ext, spec));
                        let payload = spec.bytes();
                        match madsim::time::timeout(STEP_RPC_TIMEOUT, g.write(ext, 0, &payload))
                            .await
                        {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => return (g, Err((false, e))),
                            Err(_) => return (g, Err((false, Errno::ETIMEDOUT))),
                        }
                        // Commit each burst item when burst > 1 so WAL/local pipeline queues multiple commits.
                        let is_last = i + 1 == count;
                        let commit = if is_last { eff_commit } else { SimCommit::Ordered };
                        let committing = g.commit(commit.to_commit());
                        match madsim::time::timeout(STEP_RPC_TIMEOUT, committing).await {
                            Ok(Ok(())) => telling.lock().unwrap().told(commit),
                            Ok(Err(e)) => return (g, Err((true, e))),
                            Err(_) => return (g, Err((true, Errno::ETIMEDOUT))),
                        }
                    }
                    (g, Ok(()))
                })
                .await;
            let c = &mut self.model.cells[idx];
            let Burst { told, asked } = std::mem::take(&mut *burst.lock().unwrap());
            let last = told.iter().flat_map(|(_, written)| written).chain(&asked).next_back();
            if let Some((extent, _)) = last {
                c.next_seq = c.next_seq.max(extent.sequence + 1);
            }
            // An uploaded commit, the last of a burst if any is, takes all before it to the bucket.
            let uploaded = told.last().is_some_and(|(last, _)| *last == SimCommit::Uploaded);
            for (commit, written) in told {
                let commit = if uploaded { SimCommit::Uploaded } else { commit };
                for (extent, spec) in written {
                    c.write_acknowledged(extent, spec, commit);
                }
                c.commit_acknowledged(commit);
            }
            // Its commit may have landed all the same.
            c.maybe_written(asked);

            match run_res {
                Ok((g, Ok(()))) => {
                    if had_open {
                        self.open_guests.insert(cell_id, OpenGuest { host: owner, guest: g });
                    } else {
                        let _ = node.spawn(async move { g.close() }).await;
                    }
                    let c = &self.model.cells[idx];
                    let (kind, fsync, of_tenant) = (c.kind, c.fsync, c.tenant != 0);
                    self.observer().note_committed(kind, fsync);
                    if of_tenant {
                        self.observer().milestone("tenant_cell_committed");
                    }
                    if is_wal {
                        self.inspect_wal_peer(idx).await;
                        if byte_len >= 96 * 1024 {
                            self.observer().milestone("wal_multipart_commit");
                        }
                    }
                    Outcome::Committed { uploaded: eff_commit == SimCommit::Uploaded, wal: is_wal }
                }
                Ok((g, Err((at_commit, errno)))) => {
                    if had_open {
                        self.open_guests.insert(cell_id, OpenGuest { host: owner, guest: g });
                    } else {
                        let _ = node.spawn(async move { g.close() }).await;
                    }
                    Outcome::Failed { at_commit, errno: errno.raw() }
                }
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
            let cell = &self.model.cells[idx];
            let settled = cell.settled.iter().filter(|(_, settled)| settled.there);
            let victim = cell
                .durable
                .keys()
                .chain(cell.wal_durable.keys())
                .chain(cell.ordered_pending.keys())
                .chain(settled.map(|(extent, _)| extent))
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
            let is_eph = self.model.cells[idx].is_ephemeral();
            let eff_commit = if is_eph { SimCommit::Ordered } else { commit };
            self.model.cells[idx].at_rest = false;
            let node = Cluster::node_handle(self.cluster.host_node(owner));
            let run_res = node
                .spawn(async move {
                    match madsim::time::timeout(STEP_RPC_TIMEOUT, g.free(ext)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => return (g, Err((false, e))),
                        Err(_) => return (g, Err((false, Errno::ETIMEDOUT))),
                    }
                    match madsim::time::timeout(STEP_RPC_TIMEOUT, g.commit(eff_commit.to_commit()))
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
                    if had_open {
                        self.open_guests.insert(cell_id, OpenGuest { host: owner, guest: g });
                    } else {
                        let _ = node.spawn(async move { g.close() }).await;
                    }
                    let c = &mut self.model.cells[idx];
                    c.free_acknowledged(ext, eff_commit);
                    c.commit_acknowledged(eff_commit);
                    Outcome::Committed { uploaded: eff_commit == SimCommit::Uploaded, wal: is_wal }
                }
                Ok((g, Err((at_commit, errno)))) => {
                    if had_open {
                        self.open_guests.insert(cell_id, OpenGuest { host: owner, guest: g });
                    } else {
                        let _ = node.spawn(async move { g.close() }).await;
                    }
                    self.model.cells[idx].free_interrupted(ext);
                    Outcome::Failed { at_commit, errno: errno.raw() }
                }
                // Its host died, the free told or not.
                Err(_) => {
                    let c = &mut self.model.cells[idx];
                    c.guest_open = false;
                    c.free_interrupted(ext);
                    Outcome::GaveUp
                }
            }
        })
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
            let fault_free = self.fault_free();
            let expected = self.model.cells[idx].must_read_extents(true);
            let freed = self.model.cells[idx].must_be_freed(true);
            let unsure = self.model.cells[idx].unsure.clone();
            let node = Cluster::node_handle(self.cluster.host_node(owner));
            let verifying =
                verify_extents_on_guest(&node, g, cell_id, expected, freed, unsure, fault_free);
            let Some(Verified { guest: g, settled_present, settled_absent }) = verifying.await
            else {
                self.model.cells[idx].guest_open = false;
                return Outcome::GaveUp;
            };
            if fault_free && self.model.cells[idx].head_durable {
                if self.model.cells[idx].settle(settled_present, settled_absent) {
                    self.observer().milestone("left_log_went_on");
                }
            }
            if had_open {
                self.open_guests.insert(cell_id, OpenGuest { host: owner, guest: g });
            } else {
                let _ = node.spawn(async move { g.close() }).await;
            }
            Outcome::Done
        })
    }

    fn op_migrate_ephemeral(
        &mut self,
        target_cell: Option<usize>,
        target_host: u8,
    ) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if !self.schedule.config.peers || !self.model.cells[idx].is_ephemeral() {
                return Outcome::Skipped;
            }
            let src = self.model.cells[idx].owner;
            let dst = self.pick_other_host(src, target_host);
            if self.is_host_down(src) || self.is_host_down(dst) {
                return Outcome::Skipped;
            }
            let Ok(mut cli) = self.connect_on_manager(src).await else {
                return Outcome::GaveUp;
            };
            let req = MigrateEphemeralCellRequest {
                peer: peer(dst).to_string(),
                tenant: self.model.cells[idx].tenant,
                cell: self.model.cells[idx].cell,
            };
            let lost_before = self.model.lost_incarnations.len();
            match self.ask(cli.migrate_ephemeral_cell(req)).await {
                Ok(_) => {
                    let incarnation = self.cluster.state.incarnation(dst);
                    let offer = Offer { host: dst, incarnation, lost_before };
                    self.model.cells[idx].ephemeral_migrating(offer);
                    self.observer().milestone("ephemeral_migration_started");
                    Outcome::Done
                }
                Err(Some(st)) => Outcome::refused(&st),
                // Its source goes on with it, whether or not anyone waits (board 19956).
                Err(None) => {
                    let offer = Offer { host: dst, incarnation: None, lost_before };
                    self.model.cells[idx].ephemeral_maybe_migrating(offer);
                    self.observer().milestone("ephemeral_migration_unsure");
                    Outcome::GaveUp
                }
            }
        })
    }

    /// Waits on host `dst` for the hand-over of `cell` to it, which its source said is done. A
    /// connection that a lost packet ended ([`Self::fault_free`]) is made again, and the host asked
    /// again, for as long as a step may take.
    async fn wait_handed_over(&mut self, dst: u8, tenant: u64, cell: u64) -> Result<(), Outcome> {
        let asking = madsim::time::Instant::now();
        loop {
            let (waited, unheard) = match self.connect_on_manager(dst).await {
                Ok(mut cli) => {
                    let waiting = WaitEphemeralHandOverRequest { tenant, cell, migration: 0 };
                    let waited = self.answer(cli.wait_ephemeral_hand_over(waiting)).await;
                    (waited.map(drop), self.hung_up)
                }
                Err(_) => (Err(Outcome::GaveUp), true),
            };
            if !unheard || asking.elapsed() >= STEP_RPC_TIMEOUT {
                return waited;
            }
            madsim::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn op_hand_over_ephemeral(&mut self, target_cell: Option<usize>) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            let Migrating::To(dst) = self.model.cells[idx].migrating() else {
                return Outcome::Skipped;
            };
            let src = self.model.cells[idx].owner;
            let cell_id = self.model.cells[idx].cell;
            let tenant = self.model.cells[idx].tenant;
            self.close_open_guest_for_cell(cell_id).await;
            let Ok(mut cli) = self.connect_on_manager(src).await else {
                return Outcome::GaveUp;
            };
            let req = HandOverEphemeralCellRequest { tenant, cell: cell_id };
            match self.ask(cli.hand_over_ephemeral_cell(req)).await {
                Ok(_) => {
                    // Also exercise WaitEphemeralHandOver on the destination daemon!
                    let waited = self.wait_handed_over(dst, tenant, cell_id).await;
                    assert!(
                        waited.is_ok() || !self.fault_free(),
                        "cell {cell_id:x} handed over, host {dst} says: {waited:?}"
                    );
                    let incarnation = self.ephemeral_incarnation(dst);
                    self.model.cells[idx].ephemeral_handed_over(dst, incarnation);
                    self.observer().milestone("ephemeral_handed_over");
                    Outcome::Done
                }
                // It stays, and serves again.
                Err(Some(st)) if st.message().contains("EAGAIN") => {
                    self.model.cells[idx].ephemeral_stayed();
                    self.observer().milestone("ephemeral_hand_over_refused");
                    Outcome::refused(&st)
                }
                Err(refused) => {
                    self.model.cells[idx].maybe_handed_over(dst);
                    not_done(refused)
                }
            }
        })
    }

    pub(super) fn op_abort_ephemeral_migration(
        &mut self,
        target_cell: Option<usize>,
        try_handover_first: bool,
    ) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            let migrating = self.model.cells[idx].migrating();
            if migrating == Migrating::No {
                return Outcome::Skipped;
            }
            let src = self.model.cells[idx].owner;
            let cell_id = self.model.cells[idx].cell;
            let tenant = self.model.cells[idx].tenant;
            let Ok(mut cli) = self.connect_on_manager(src).await else {
                return Outcome::GaveUp;
            };
            if try_handover_first && let Migrating::To(dst) = migrating {
                // Whatever it answers, the abort tells: done, the cell stayed.
                self.model.cells[idx].maybe_handed_over(dst);
                let _ = madsim::time::timeout(
                    Duration::from_secs(2),
                    cli.hand_over_ephemeral_cell(HandOverEphemeralCellRequest {
                        tenant,
                        cell: cell_id,
                    }),
                )
                .await;
            }
            let req = AbortEphemeralMigrationRequest { tenant, cell: cell_id };
            match self.ask(cli.abort_ephemeral_migration(req)).await {
                Ok(_) => {
                    self.model.cells[idx].ephemeral_stayed();
                    self.observer().milestone(match migrating {
                        Migrating::Maybe => "ephemeral_migration_unsure_aborted",
                        Migrating::No | Migrating::To(_) => "ephemeral_migration_aborted",
                    });
                    Outcome::Done
                }
                Err(Some(st)) => {
                    // Its source knows of none: the start that gave no answer came to nothing. Or
                    // the cell was promoted since, as none is while one is under way.
                    let errno = cladefs::cladefsd::control::errno(&st);
                    if errno == Some(Errno::ENOTSUP)
                        || errno == Some(Errno::ENOENT) && migrating == Migrating::Maybe
                    {
                        self.model.cells[idx].ephemeral_migrating_none();
                    }
                    Outcome::refused(&st)
                }
                Err(None) => Outcome::GaveUp,
            }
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
            match self.ask(cli.prepare_ephemeral_promotion(req)).await {
                Ok(_) => {
                    if let Some(eph) = self.model.cells[idx].ephemeral.as_mut() {
                        eph.promotion_prepared = true;
                    }
                    self.model.cells[idx].token = token;
                    self.observer().milestone("ephemeral_promotion_prepared");
                    Outcome::Done
                }
                Err(refused) => not_done(refused),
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
            match self.ask(cli.promote_ephemeral_cell(req)).await {
                Ok(_) => {
                    let c = &mut self.model.cells[idx];
                    c.ephemeral = None;
                    c.token = token;
                    c.promote_all_to_cold();
                    self.observer().milestone("ephemeral_promoted");
                    Outcome::Done
                }
                Err(refused) => {
                    self.model.cells[idx].contested = true;
                    not_done(refused)
                }
            }
        })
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
            match self.ask(cli.abort_ephemeral_promotion(req)).await {
                Ok(_) => {
                    if let Some(eph) = self.model.cells[idx].ephemeral.as_mut() {
                        eph.promotion_prepared = false;
                    }
                    self.observer().milestone("ephemeral_promotion_aborted");
                    Outcome::Done
                }
                Err(refused) => not_done(refused),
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
            let request = |none_ok| DecommissionHostRequest { incarnation: inc, none_ok };
            let mut decommissioned = self.ask(cli.decommission_host(request(false))).await;
            // A host lost before any cell's head named it, which an operator says it was.
            if matches!(&decommissioned, Err(Some(st)) if st.code() == tonic::Code::NotFound) {
                self.observer().milestone("host_decommission_refused_unnamed");
                decommissioned = self.ask(cli.decommission_host(request(true))).await;
            }
            match decommissioned {
                Ok(_) => {
                    self.observer().milestone("host_decommissioned");
                    Outcome::Done
                }
                Err(refused) => not_done(refused),
            }
        })
    }

    fn op_handover_cell(
        &mut self,
        target_cell: Option<usize>,
        target_host: u8,
        action: HandoverAction,
    ) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if !self.schedule.config.peers
                || self.model.cells[idx].is_ephemeral()
                || self.model.cells[idx].needs_reopen
            {
                return Outcome::Skipped;
            }
            if self.settle_handing(idx).await.is_err() {
                return Outcome::GaveUp;
            }
            let src = self.model.cells[idx].owner;
            let dst = self.pick_other_host(src, target_host);
            if self.is_host_down(src) || self.is_host_down(dst) {
                return Outcome::Skipped;
            }
            self.exec_handover_cell(idx, src, dst, action).await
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
            self.close_all_guests_on_host(h);
            let res = self.cluster.drain_host(h, Duration::from_secs(6)).await;
            self.cluster.crash_host(h, false, restart_after).await;
            let inc = 0;
            self.model.on_host_crash(h, false, inc);
            if restart_after {
                self.model.on_host_restart(h);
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
                let cid = bucket_cell::layout::CellId {
                    tenant: self.model.cells[idx].tenant,
                    id: self.model.cells[idx].cell,
                };
                if let Some(head) = self.bucket_head_get(cid).await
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
            match self.ask(cli.set_scoped_peers(set_scoped_peers_req(site, scoped))).await {
                Ok(_) => Outcome::Done,
                Err(refused) => not_done(refused),
            }
        })
    }

    fn op_disk_governance(&mut self, host: u8, action: DiskGovAction) -> OpFuture<'_> {
        Box::pin(async move {
            let h = self.pick_host(host);
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let Ok(listed) = self.ask(cli.list_disks(ListDisksRequest {})).await else {
                return Outcome::GaveUp;
            };
            let disks = listed.disks;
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
            match self.ask(cli.set_disk_governance(req)).await {
                Ok(_) => Outcome::Done,
                Err(refused) => not_done(refused),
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
                    match self
                        .ask(cli.set_memory_limit(SetMemoryLimitRequest {
                            tenant: None,
                            bytes: Some(bytes),
                        }))
                        .await
                    {
                        Ok(_) => Outcome::Done,
                        Err(refused) => not_done(refused),
                    }
                }
                PressureAction::ShrinkMemory => {
                    match self
                        .ask(cli.shrink_memory(ShrinkMemoryRequest {
                            tenant: None,
                            target_bytes: 4 << 20,
                        }))
                        .await
                    {
                        Ok(_) => Outcome::Done,
                        Err(refused) => not_done(refused),
                    }
                }
                PressureAction::TightDisk { mib } => {
                    let bytes = u64::from(mib.max(16)) << 20;
                    match self
                        .ask(cli.set_disk_limit(SetDiskLimitRequest {
                            tenant: None,
                            bytes: Some(bytes),
                        }))
                        .await
                    {
                        Ok(_) => Outcome::Done,
                        Err(refused) => not_done(refused),
                    }
                }
                PressureAction::WeightsAndInFlight => {
                    let in_flight =
                        SetTenantInFlightRequest { tenant: None, bytes: Some(64 << 20) };
                    let set = async {
                        let memory = SetMemoryWeightRequest { tenant: 1, weight: 2 };
                        self.answer(cli.set_memory_weight(memory)).await?;
                        let disk = SetDiskWeightRequest { tenant: 1, weight: 2 };
                        self.answer(cli.set_disk_weight(disk)).await?;
                        self.answer(cli.set_tenant_in_flight(in_flight)).await
                    };
                    set.await.map_or_else(|outcome| outcome, |_| Outcome::Done)
                }
                PressureAction::LiftAll => {
                    let lifted = async {
                        let memory = SetMemoryLimitRequest { tenant: None, bytes: None };
                        self.answer(cli.set_memory_limit(memory)).await?;
                        let disk = SetDiskLimitRequest { tenant: None, bytes: None };
                        self.answer(cli.set_disk_limit(disk)).await
                    };
                    lifted.await.map_or_else(|outcome| outcome, |_| Outcome::Done)
                }
            }
        })
    }

    /// Grants a tenant its VM socket, or revokes it. The socket is the real host's, outside the
    /// simulation, so that both are refused there: its guests connect without it
    /// ([`connect_guest_of`]).
    fn op_tenant_control(&mut self, host: u8, tenant: u8, grant: bool) -> OpFuture<'_> {
        Box::pin(async move {
            let h = self.pick_host(host);
            let tenant = u64::from((tenant % 2) + 1);
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let answered = if grant {
                self.answer(cli.grant(GrantRequest { tenant, uid: None, gid: None }))
                    .await
                    .map(drop)
            } else {
                self.answer(cli.revoke(RevokeRequest { tenant })).await.map(drop)
            };
            answered.map_or_else(|outcome| outcome, |()| Outcome::Done)
        })
    }

    fn op_inspect_host(&mut self, host: u8) -> OpFuture<'_> {
        Box::pin(async move {
            let h = self.pick_host(host);
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            let owned = self.model.cells.iter().find(|c| !c.deleted && c.owner == h);
            let usage = owned.map(|c| GetCellDiskUsageRequest { tenant: c.tenant, cell: c.cell });
            let stats = GetStatsRequest {
                wait_ms: 200,
                leave_out_histograms: true,
                leave_out_guests: false,
                leave_out_vms: false,
            };
            let inspected = async {
                let listed = self.answer(cli.list_cells(ListCellsRequest {})).await?;
                self.answer(cli.get_counters(GetCountersRequest {})).await?;
                self.answer(cli.get_stats(stats)).await?;
                self.answer(cli.get_tenant_disk(GetTenantDiskRequest { tenant: None })).await?;
                self.answer(cli.list_ephemeral_hosts(ListEphemeralHostsRequest {})).await?;
                if let Some(usage) = usage {
                    self.answer(cli.get_cell_disk_usage(usage)).await?;
                }
                Ok(listed.stores)
            };
            let listed = match inspected.await {
                Ok(listed) => listed,
                Err(outcome) => return outcome,
            };
            for (cell, _) in self.open_guests.iter().filter(|(_, open)| open.host == h) {
                let known =
                    self.model.cells.iter().any(|c| c.cell == *cell && c.surely_its_owners());
                assert!(
                    !known || listed.iter().any(|listed| listed.cell == *cell),
                    "cell {cell:x}, a guest's on host {h}, isn't among those it serves: {listed:?}"
                );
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
            match self.ask(cli.shred_cell(ShredCellRequest { tenant, cell: cell_id })).await {
                Ok(_) => {
                    self.model.cells[idx].deleted = true;
                    self.model.cells[idx].shredded = true;
                    self.forget_shredded(cell_id).await;
                    self.observer().milestone("cell_shredded");
                    Outcome::Done
                }
                Err(refused) => {
                    let cell = &mut self.model.cells[idx];
                    match &refused {
                        Some(_) => cell.maybe_deleted = true,
                        None => cell.ending_unanswered(Ending::Shred),
                    }
                    self.forget_shredded(cell_id).await;
                    not_done(refused)
                }
            }
        })
    }

    /// Takes from the model what `cell_id`'s shredding, told or maybe done, makes unreadable.
    pub(super) async fn forget_shredded(&mut self, cell_id: u64) {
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
            c.forget_extents_of(cell_id);
        }
    }

    fn op_forget_tenant_keys(&mut self, host: u8, tenant: u8) -> OpFuture<'_> {
        Box::pin(async move {
            let h = self.pick_host(host);
            let tid = u64::from(tenant % 3);
            let Ok(mut cli) = self.connect_on_manager(h).await else {
                return Outcome::GaveUp;
            };
            match self
                .ask(cli.forget_tenant_keys(ForgetTenantKeysRequest {
                    tenant: tid,
                    why: "sim-forget".to_owned(),
                }))
                .await
            {
                Ok(_) => {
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
                Err(refused) => not_done(refused),
            }
        })
    }

    /// A pass of a collector of its own: over the cell picked, or a sweep over all.
    fn op_collect_pass(
        &mut self,
        target_cell: Option<usize>,
        one_cell: bool,
        kill_midway: bool,
    ) -> OpFuture<'_> {
        Box::pin(async move {
            let only = match (one_cell, target_cell) {
                (false, _) => None,
                (true, None) => return Outcome::Skipped,
                (true, Some(idx)) => {
                    let cell = &self.model.cells[idx];
                    Some(bucket_cell::layout::CellId { tenant: cell.tenant, id: cell.cell })
                }
            };
            self.collector_holder += 1;
            let holder = self.collector_holder;
            let bucket = self.cluster.bucket.clone();
            let task = self.cluster.collector_handle().spawn(async move {
                let mut gc = bucket_cell::collector::Collector::new();
                match only {
                    Some(cell) => gc.collect_cell(&*bucket, cell, holder).await,
                    None => gc.collect(&*bucket, holder).await,
                }
            });
            if kill_midway {
                madsim::time::sleep(Duration::from_millis(50)).await;
                if !task.is_finished() {
                    task.abort();
                    self.observer().milestone("collector_killed_midway");
                    return Outcome::Done;
                }
            }
            let abort = task.abort_handle();
            match madsim::time::timeout(COLLECTED_WITHIN, task).await {
                Ok(passed) => match passed.expect("the collector's node lives") {
                    Ok(_) => {
                        let passed =
                            if one_cell { "collector_cell_pass" } else { "collector_pass" };
                        self.observer().milestone(passed);
                        Outcome::Done
                    }
                    // Its cell another pass's, which it leaves, or the bucket failing it.
                    Err(bucket_cell::Error::Left(_)) => Outcome::GaveUp,
                    Err(err) => {
                        assert!(
                            self.bucket_fault_level != BucketFaultLevel::Healthy
                                || self.net_partitioned
                                || self.schedule.config.buggify,
                            "a collector's pass failed, its bucket healthy: {err}"
                        );
                        Outcome::GaveUp
                    }
                },
                Err(_) => {
                    abort.abort();
                    Outcome::GaveUp
                }
            }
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
            if self.is_host_down(h) {
                return Outcome::Skipped;
            }
            // What a daemon holds of a cell is seen while it is open: a guest is let in to each
            // settled one that none has open.
            let settled = self.model.cells.iter().enumerate().filter(|(_, cell)| {
                cell.owner == h
                    && cell.at_rest
                    && !(cell.deleted || cell.maybe_deleted || cell.needs_reopen)
                    && cell.public() == Publicness::No
                    && !self.open_guests.contains_key(&cell.cell)
            });
            let settled: Vec<usize> = settled.map(|(idx, _)| idx).collect();
            let mut let_in = Vec::new();
            for idx in settled {
                match self.open_guest_on_cell(idx).await {
                    Ok(guest) => let_in.push(guest),
                    Err(_) => self.observer().milestone("reopen_left_out_unopened"),
                }
            }
            let outcome = self.check_reopened(h).await;
            let node = Cluster::node_handle(self.cluster.host_node(h));
            for guest in let_in {
                // A host that died meanwhile took its guests with it.
                let _ = node.spawn(async move { guest.close() }).await;
            }
            outcome
        })
    }

    fn op_crash_host(&mut self, host: u8, lose_disk: bool, restart_now: bool) -> OpFuture<'_> {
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
            let eph_inc = self.ephemeral_incarnation(h);
            self.close_all_guests_on_host(h);
            self.cluster.crash_host(h, lose_disk, restart_now).await;
            self.model.on_host_crash(h, lose_disk, eph_inc);
            if lose_disk {
                self.observer().milestone("host_crashed_disk_lost");
            } else {
                self.observer().milestone("host_crashed");
            }
            if restart_now {
                self.model.on_host_restart(h);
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
            self.start_host(h).await;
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
                    // Done or refused, it tells nothing of the cell its owner has.
                    if let Err(outcome) =
                        self.answer(cli.sync_cell(SyncCellRequest { tenant, cell: cell_id })).await
                    {
                        return outcome;
                    }
                }
                StaleAsk::Delete => {
                    // Only send stale delete against an older token / non-owning host via DropCell.
                    if let Err(refused) = self.drop_copy(&mut cli, idx, h).await {
                        return not_done(refused);
                    }
                }
                StaleAsk::TakeBackOldToken => {
                    let Some(&stale_tok) = self.model.cells[idx].stale_tokens.first() else {
                        return Outcome::Skipped;
                    };
                    let req = take_cell_req(TakeSpec {
                        tenant,
                        cell: cell_id,
                        capacity: self.model.cells[idx].capacity,
                        kind: self.model.cells[idx].kind,
                        fsync: self.model.cells[idx].fsync,
                        token: stale_tok,
                        force_drop_wal: false,
                    });
                    let asked = self.ask(cli.create_cell(req)).await.map(drop);
                    let copied = matches!(&asked, Err(Some(st))
                        if st.code() == tonic::Code::AlreadyExists);
                    let fenced = if copied {
                        // Its copy is there still: a manager of its time places it. Told so or
                        // not, the later taking keeps the cell: the copy opens to no writer.
                        let placing = PlaceCellRequest {
                            tenant,
                            cell: cell_id,
                            token: stale_tok,
                            require_fsync: None,
                        };
                        if let Err(outcome) = self.answer(cli.place_cell(placing)).await {
                            return outcome;
                        }
                        match self.open_guest_on(idx, h).await {
                            Ok(_) => false,
                            Err(Errno::ESTALE) => true,
                            Err(e) => return Outcome::Failed { at_commit: false, errno: e.raw() },
                        }
                    } else {
                        match asked {
                            Ok(()) => false,
                            Err(Some(st)) if st.message().contains("ESTALE") => true,
                            Err(Some(st)) => return Outcome::refused(&st),
                            Err(None) => return Outcome::GaveUp,
                        }
                    };
                    let cell = &mut self.model.cells[idx];
                    if !fenced {
                        cell.contested = true;
                        assert!(
                            !cell.head_durable,
                            "stale token {stale_tok} stole durable cell {cell_id} from token {}",
                            cell.token
                        );
                    } else if cell.handing.is_none() {
                        // Not by a hand-over under way, which fences every take.
                        self.observer().milestone("stale_token_fenced");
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
            if self.settle_handing(idx).await.is_err() {
                return Outcome::GaveUp;
            }
            let owner = self.model.cells[idx].owner;
            let rival = self.pick_other_host(owner, rival_host);
            if self.is_host_down(rival) {
                return Outcome::Skipped;
            }
            let new_tok = self.model.alloc_token();
            let taken = self.take_or_place(idx, rival, new_tok, false).await;
            match taken.map_err(|why| why.refused) {
                Ok(()) => {
                    let cell_id = self.model.cells[idx].cell;
                    self.close_open_guest_for_cell(cell_id).await;
                    self.model.cells[idx].taken(rival, new_tok, false);
                    self.observer().milestone("rival_take_succeeded");
                    Outcome::Done
                }
                Err(Some(st)) => {
                    self.model.cells[idx].contested = true;
                    Outcome::refused(&st)
                }
                Err(None) => {
                    self.model.cells[idx].contested = true;
                    self.model.cells[idx].demote_ordered_to_unsure();
                    Outcome::GaveUp
                }
            }
        })
    }

    fn op_network_fault(&mut self, kind: NetFaultKind) -> OpFuture<'_> {
        Box::pin(async move {
            match kind {
                NetFaultKind::Heal => {
                    self.active_cuts.clear();
                    self.cluster.heal_network();
                    assert!(!self.cluster.is_lossy(), "a healed network loses or slows packets");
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
                    let slowest = Duration::from_millis(u64::from(latency_ms.max(2)));
                    let loss = f64::from(rate_pct.min(15)) / 100.0;
                    self.cluster.lossy(loss, Duration::from_millis(1)..slowest);
                    self.observer().milestone("network_lossy");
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
            host_fs::faults::set(if io_faults {
                SCHEDULE_DISK_FAULTS
            } else {
                host_fs::faults::Odds::NONE
            });
            host_fs::faults::set_latency(if nvme_latency {
                host_fs::faults::Latency::NVME
            } else {
                host_fs::faults::Latency::NONE
            });
            // Arming them again counts their hits afresh.
            if crash_cut || self.crash_cuts_on {
                self.cluster.arm_crash_cuts(crash_cut);
                self.crash_cuts_on = crash_cut;
                self.crash_cuts_met = host_fs::faults::crash_cut_hits();
            }
            if crash_cut {
                self.observer().milestone("disk_crash_cuts_armed");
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

    pub(super) async fn do_declare_wal_lost(&mut self, idx: usize, inc: [u8; 16]) -> Outcome {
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
                        c.backup_declared_lost();
                    }
                }
                self.observer().milestone("wal_declared_lost");
                Outcome::Done
            }
            Ok(Err(_)) | Err(_) => Outcome::GaveUp,
        }
    }

    async fn exec_handover_cell(
        &mut self,
        idx: usize,
        src: u8,
        dst: u8,
        action: HandoverAction,
    ) -> Outcome {
        let tenant = self.model.cells[idx].tenant;
        let cell_id = self.model.cells[idx].cell;
        let source_token = self.model.cells[idx].token;
        let target_token = self.model.alloc_token();
        let mut secret = vec![0u8; 32];
        for (i, b) in secret.iter_mut().enumerate() {
            *b = ((cell_id as u8).wrapping_add(target_token as u8)).wrapping_add(i as u8);
        }
        let Ok(mut src_cli) = self.connect_on_manager(src).await else {
            return Outcome::GaveUp;
        };
        let Ok(mut dst_cli) = self.connect_on_manager(dst).await else {
            return Outcome::GaveUp;
        };
        let base_plan = CellHandover {
            secret,
            tenant,
            cells: vec![HandoverCell {
                cell: cell_id,
                source_token,
                target_token,
                committed: 0,
                writer_epoch: 0,
                source_incarnation: 0,
                target_incarnation: 0,
            }],
            source_memory_cell: 0,
        };

        // A copy `dst` has of the cell, from before it left there, is in the way: nothing if none.
        if !self.model.cells[idx].contested && self.drop_copy(&mut dst_cli, idx, dst).await.is_ok()
        {
            self.observer().milestone("stale_copy_dropped");
        }

        if matches!(action, HandoverAction::PreCopyAndCommit | HandoverAction::PreCopyAndCancel) {
            if let Err(Some(st)) = self
                .ask(
                    src_cli.allow_cell_pre_copy(AllowCellPreCopyRequest {
                        plan: Some(base_plan.clone()),
                    }),
                )
                .await
            {
                return Outcome::refused(&st);
            }
            // Copied ahead or not, the hand-over copies what is left.
            let copying = PreCopyCellHandoverRequest {
                plan: Some(base_plan.clone()),
                peer: peer(src).to_string(),
                max_rounds: 2,
                stop_below_bytes: 0,
            };
            if self.answer(dst_cli.pre_copy_cell_handover(copying)).await.is_ok() {
                self.observer().milestone("handover_precopied");
            }
            if action == HandoverAction::PreCopyAndCancel {
                let cancelling = src_cli
                    .cancel_cell_pre_copy(CancelCellPreCopyRequest { plan: Some(base_plan) });
                return match self.ask(cancelling).await {
                    Ok(_) => {
                        self.observer().milestone("handover_precopy_cancelled");
                        Outcome::Done
                    }
                    Err(refused) => not_done(refused),
                };
            }
        }

        // Quiesce if a guest is open, then close the guest handle before StartCellHandover.
        let mut plan = base_plan;
        if self.open_guests.contains_key(&cell_id) {
            if let Ok(q) = self
                .ask(src_cli.quiesce_cell_handover(QuiesceCellHandoverRequest {
                    tenant,
                    cell: cell_id,
                    source_token,
                }))
                .await
            {
                plan.cells[0].committed = q.committed;
                plan.cells[0].writer_epoch = q.writer_epoch;
            }
            self.close_open_guest_for_cell(cell_id).await;
        }

        // From its start on, until its target tells it received or its source aborted, neither
        // host's for sure, and no other's.
        self.model.cells[idx].handing = Some(Box::new(Handing {
            plan: plan.clone(),
            target: dst,
            started: None,
            target_lost: false,
            public: self.model.cells[idx].public(),
        }));
        let starting = StartCellHandoverRequest { plan: Some(plan.clone()), transfer: Vec::new() };
        let digests = match self.answer(src_cli.start_cell_handover(starting)).await {
            Ok(started) => started.digests,
            Err(outcome) => return outcome,
        };
        self.model.cells[idx].handing_started(digests.clone());

        if action == HandoverAction::StartAndAbort {
            let aborting = AbortCellHandoverRequest { plan: Some(plan) };
            return match self.answer(src_cli.abort_cell_handover(aborting)).await {
                Ok(_) => {
                    self.handing_aborted(idx);
                    self.observer().milestone("handover_aborted");
                    Outcome::Done
                }
                Err(outcome) => outcome,
            };
        }

        let receiving =
            ReceiveCellHandoverRequest { plan: Some(plan), peer: peer(src).to_string(), digests };
        match self.answer(dst_cli.receive_cell_handover(receiving)).await {
            Ok(_) => {
                self.model.cells[idx].handed_over(true);
                self.observer().milestone("handover_committed");
                Outcome::Done
            }
            Err(outcome) => outcome,
        }
    }

    /// The hand-over of cell `idx` ended with nothing moved.
    fn handing_aborted(&mut self, idx: usize) {
        let cell = &mut self.model.cells[idx];
        cell.handing_aborted();
        // A drop asked meanwhile, and not told done, went far enough that no guest opens the cell on
        // its source, whose description (`store`) went first (board 19981).
        if !cell.needs_reopen {
            let id = CellId { tenant: cell.tenant, id: cell.cell };
            let source = self.cluster.host_node(cell.owner);
            if !cells_marked(source, local_cell::DESCRIPTION).contains_key(&id) {
                self.observer().milestone("handover_aborted_half_dropped");
            }
        }
    }

    /// Settles the hand-over cell `idx` is under, if any, as its manager must before any host takes
    /// the cell: received on its target, asked again, or aborted. Why not, if it can't yet.
    pub(super) async fn settle_handing(&mut self, idx: usize) -> Result<(), String> {
        let cell = &self.model.cells[idx];
        let Some(handing) = cell.handing.clone() else { return Ok(()) };
        let id = CellId { tenant: cell.tenant, id: cell.cell };
        let (source, target) = (cell.owner, handing.target);
        let mut refused = String::new();
        if let Some(started) = handing.started {
            let mut cli = self.connect_on_manager(target).await?;
            let receiving = ReceiveCellHandoverRequest {
                plan: Some(handing.plan.clone()),
                peer: peer(source).to_string(),
                digests: started.digests,
            };
            match self.ask(cli.receive_cell_handover(receiving)).await {
                Ok(_) => {
                    self.model.cells[idx].handed_over(true);
                    self.observer().milestone("handover_received_again");
                    return Ok(());
                }
                Err(status) => refused = format!("receiving: {status:?}; "),
            }
        }
        let mut cli = self.connect_on_manager(source).await?;
        let aborting = AbortCellHandoverRequest { plan: Some(handing.plan.clone()) };
        match self.ask(cli.abort_cell_handover(aborting)).await {
            Ok(_) => {
                self.handing_aborted(idx);
                self.observer().milestone("handover_aborted_late");
                return Ok(());
            }
            Err(None) => return Err(refused + "aborting: no answer"),
            Err(Some(status)) => refused += &format!("aborting: {status}"),
        }
        // Refused, the source has nothing of it to abort: settled before, or never begun.
        let reading = bucket_cell::head::get(&*self.cluster.bucket, id);
        let head = madsim::time::timeout(STEP_RPC_TIMEOUT, reading).await;
        let head = head.map_err(|_| format!("{refused}; its head: no answer"))?;
        let head = head.map_err(|err| format!("{refused}; its head: {err}"))?;
        let target_token = handing.plan.cells[0].target_token;
        match head {
            Some(head) if head.transfer.is_some() => Err(format!("{refused}; {head:?}")),
            Some(head) if head.token == target_token => {
                // Excused while board 19633 is open: a target that lost its disk since accepts still.
                if !handing.target_lost {
                    return Err(format!("{refused}, its target placed: {head:?}"));
                }
                self.model.cells[idx].handed_over(false);
                Ok(())
            }
            _ => {
                self.handing_aborted(idx);
                Ok(())
            }
        }
    }
}

/// A cell read through `guest`, and which of its unsure extents are there, or not.
pub(super) struct Verified {
    pub(super) guest: Guest,
    settled_present: Vec<(ExtentId, BlockSpec)>,
    settled_absent: Vec<ExtentId>,
}

/// Reads every extent the model knows of `cell_id` through `g`. None if its host died meanwhile:
/// only by a crash cut, or as the harness kills it. `fault_free` if no read may fail.
pub(super) async fn verify_extents_on_guest(
    node: &madsim::runtime::NodeHandle,
    g: Guest,
    cell_id: u64,
    expected: BTreeMap<ExtentId, BlockSpec>,
    freed: BTreeSet<ExtentId>,
    unsure: BTreeMap<ExtentId, BlockSpec>,
    fault_free: bool,
) -> Option<Verified> {
    node.spawn(async move {
        let mut settled_present = Vec::new();
        let mut settled_absent = Vec::new();
        for (ext, spec) in expected {
            match madsim::time::timeout(STEP_RPC_TIMEOUT, g.read(ext, 0, spec.len as u64)).await {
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
                Ok(Err(e)) => {
                    assert!(!fault_free, "freed extent {ext:?} of cell {cell_id} reads {e:?}");
                }
                Err(_) => {
                    assert!(!fault_free, "TIMED OUT reading freed {ext:?} of cell {cell_id}");
                }
            }
        }
        for (ext, spec) in unsure {
            match madsim::time::timeout(STEP_RPC_TIMEOUT, g.read(ext, 0, spec.len as u64)).await {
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
                Ok(Err(e)) => {
                    assert!(!fault_free, "unsure extent {ext:?} of cell {cell_id} reads {e:?}");
                }
                Err(_) => {
                    assert!(!fault_free, "TIMED OUT reading unsure {ext:?} of cell {cell_id}");
                }
            }
        }
        Verified { guest: g, settled_present, settled_absent }
    })
    .await
    // A task's panic ends the simulation: one that ends otherwise went with its node.
    .ok()
}

/// Reads all a pinned version holds, and closes it: whether its host lived to the end of it.
pub(super) async fn verify_live_reader(
    cluster: &Cluster,
    lr: LiveReader,
    fault_free: bool,
) -> bool {
    let node = Cluster::node_handle(cluster.host_node(lr.meta.host));
    let PinnedReader { cell_id, expected_durable, expected_unsure, .. } = lr.meta;
    let verified = verify_extents_on_guest(
        &node,
        lr.guest,
        cell_id,
        expected_durable,
        BTreeSet::new(),
        expected_unsure,
        fault_free,
    )
    .await;
    let Some(verified) = verified else { return false };
    node.spawn(async move { verified.guest.close() }).await.is_ok()
}

/// A guest of `tenant`'s connected to `daemon`, on its node.
pub(super) async fn connect_guest_of(daemon: &Arc<Daemon>, tenant: u64) -> Result<Guest, Errno> {
    match tenant {
        cladefs_core::host_cell::DEFAULT_TENANT => Guest::connect(daemon),
        _ => Guest::connect_tenant(daemon, tenant).await,
    }
}

/// Opens `cell`, of `kind`, to write through `guest`, as a guest of that kind does.
pub(super) async fn open_cell_of(
    guest: &Guest,
    cell: CellId,
    kind: SimCellKind,
) -> Result<(), Errno> {
    let opened = match kind {
        SimCellKind::Disk => guest.open_cell(cell).await,
        SimCellKind::Memory => guest.open_memory_cell(cell).await,
        SimCellKind::Sqlite => guest.open_sqlite_cell(cell).await,
    };
    // Refused as it means nothing: no fault answers so, and a step that took it for one's would
    // never open a cell of its kind.
    assert_ne!(opened, Err(Errno::EINVAL), "opening cell {cell}, a {kind:?} cell");
    opened.map(drop)
}

/// The outcome of a step whose call was refused, or gave no answer ([`ExecCtx::ask`]).
fn not_done(refused: Option<tonic::Status>) -> Outcome {
    refused.as_ref().map_or(Outcome::GaveUp, Outcome::refused)
}

/// The request that takes `cell` with `token`, wherever it is asked.
fn taking(cell: &CellModel, token: u64, force_drop_wal: bool) -> CreateCellRequest {
    take_cell_req(TakeSpec {
        tenant: cell.tenant,
        cell: cell.cell,
        capacity: cell.capacity,
        kind: cell.kind,
        fsync: cell.fsync,
        token,
        force_drop_wal,
    })
}

async fn execute_schedule(
    schedule: Schedule,
    mut trace: StateTrace,
) -> (CoverageReport, StateTrace) {
    if steps_told() {
        eprintln!("schedule of seed {}: {:?}", schedule.madsim_seed, schedule.config);
    }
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
                observer_trace: trace,
                observer_last: last,
                report,
                open_guests: BTreeMap::new(),
                live_readers: Vec::new(),
                active_cuts: Vec::new(),
                bucket_fault_level: initial_bucket_faults,
                net_partitioned: false,
                disk_faults_on: false,
                crash_cuts_on: false,
                crash_cuts_met: 0,
                nvme_latency_on: nvme_latency,
                collector_holder: 1,
                reopened: 0,
                large_extents_written: 0,
                rebooted: BTreeSet::new(),
                hung_up: false,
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
