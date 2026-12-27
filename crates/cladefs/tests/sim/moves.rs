// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Hand-overs: of ephemeral cells, and of a plan's cells of either kind.
//!
//! A hand-over may stay under way while later steps run ([`Beside`]): hosts crash or lose their
//! disks, links are cut, another call asks for the same or for its end. Nothing is assumed of such
//! a cell until it is settled: its answer, or the abort that `docs/operating.md` prescribes when
//! there is none, says where it is, and the cell's head must agree.

use super::cluster::{Cluster, peer};
use super::config::BucketFaultLevel;
use super::executor::{ExecCtx, OpFuture, STEP_RPC_TIMEOUT, answer, told, verify_extents_on_guest};
use super::heal::{AGAIN_AFTER, HEALED_WITHIN};
use super::model::{CellModel, Crash, Migrating};
use super::observer::Outcome;
use super::ops::{Beside, During, HandoverAction, NetFaultKind};
use bucket_cell::layout::{CellId, Head};
use cladefs::cladefsd::control::errno;
use cladefs::cladefsd::control::proto::{
    AbortCellHandoverRequest, AbortEphemeralMigrationRequest, AbortEphemeralPromotionRequest,
    AllowCellPreCopyRequest, CancelCellPreCopyRequest, CellHandover, DecommissionHostRequest,
    DropCellRequest, HandOverEphemeralCellRequest, HandoverCell, MigrateEphemeralCellRequest,
    PreCopyCellHandoverRequest, PromoteEphemeralCellRequest, QuiesceCellHandoverRequest,
    ReceiveCellHandoverRequest, StartCellHandoverRequest, WaitEphemeralHandOverRequest,
};
use cladefs::cladefsd::guest::Guest;
use cladefs_core::Errno;
use madsim::rand::Rng as _;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a hand-over's caller waits for its answer.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a healed cluster has to do what it must: past the time a target keeps what a
/// migration it hears no more of left on it (`CLADEFSD_MIGRATION_IDLE`, and its reaper's rounds).
const HEALED_TIMEOUT: Duration = Duration::from_secs(420);

/// What a call that was asked beside other steps answered: `None` if nothing in time.
type Answered = Option<Result<(), Refused>>;

/// A refusal: its errno, if it carries one, and what it says.
#[derive(Clone, Debug)]
pub(super) struct Refused(Option<Errno>, String);

impl From<tonic::Status> for Refused {
    fn from(status: tonic::Status) -> Self {
        Self(errno(&status), status.message().to_owned())
    }
}

/// A hand-over not settled: its cells may be at either host.
pub(super) struct Move {
    pub(super) cells: Vec<usize>,
    src: u8,
    /// The source's incarnation as it was asked: another answers for a disk it doesn't have.
    src_incarnation: Option<u64>,
    dst: u8,
    dst_incarnation: Option<u64>,
    /// Boots of the destination, and losses of its disk, as it was asked.
    dst_boots: u64,
    dst_losses: u64,
    /// The plan, or `None` of a migration's hand-over (`HandOverEphemeralCell`).
    plan: Option<CellHandover>,
    /// Its answer to come, unless its caller gave up on it.
    answer: Option<madsim::task::JoinHandle<Answered>>,
    /// Whether it was asked for twice, so that a refusal of one says nothing of the other.
    twice: bool,
    /// Losses of the source's disk as it was asked: past one, only the heads are left to say.
    src_losses: u64,
    /// What each answer to its caller said, all of them true of where the cells end up.
    told: Vec<Said>,
    /// Whether one of them ended it.
    over: bool,
    /// The cells, and their tokens at whichever of the two hosts drained cleanly since, with their
    /// heads out of reach: it answered for those that turn out to be its own.
    drained: BTreeSet<(usize, u64)>,
}

impl Move {
    /// Notes the answer to the hand-over itself.
    fn heard(&mut self, answered: Answered) {
        let one = self.plan.is_none();
        match answered {
            Some(Ok(())) => self.ended(Said::Target),
            Some(Err(Refused(Some(Errno::EEXIST), _))) if one => self.ended(Said::Away),
            // It can't be told of which of the two calls that is.
            _ if self.twice => {}
            Some(Err(Refused(Some(Errno::EAGAIN), _))) if one => self.ended(Said::Source),
            // Open there still, its migration going on.
            Some(Err(Refused(Some(Errno::EBUSY), _))) if one => self.told.push(Said::Source),
            _ => {}
        }
    }

    fn ended(&mut self, said: Said) {
        self.told.push(said);
        self.over = true;
    }
}

/// A disk taken out of a host.
pub(super) struct DiskOut {
    host: u8,
    /// Its directory of cells.
    cells: PathBuf,
    /// Boots of the host as it went.
    boots: u64,
}

/// What the answers to a hand-over's caller say of its cells.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Said {
    /// All on the source, and none can move any more.
    Source,
    /// All at the destination.
    Target,
    /// Not on the source: at the destination, unless another took it first, or since.
    Away,
    /// Those that this message names moved, the others didn't.
    Named(String),
    /// No migration is known: the head says where it is.
    Nothing,
}

/// Whether the answer to a plan's abort says that `cell` left its source.
fn names(message: &str, cell: u64) -> bool {
    let named = message.rsplit_once(": ").map_or("", |(_, named)| named);
    let short = base32_id::Short(cell).to_string();
    named.split(", ").any(|name| name == short)
}

/// Where a hand-over left a cell, as its head says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum At {
    Source,
    Target,
    /// Taken, or deleted, by a call that its caller got no answer to: before, or since.
    Taken,
}

/// Where a cell is, as its head says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Place {
    /// An ephemeral cell of this host's.
    Here(u8),
    /// An ephemeral cell of a host whose disk was lost.
    Lost(u8),
    /// A persistent cell, at this token.
    Persistent { token: u64 },
    /// It has no head, or a deleted one's.
    Gone,
}

impl ExecCtx {
    /// `host`'s incarnation, if its daemon is up.
    pub(super) fn incarnation(&self, host: u8) -> Option<u64> {
        let daemon = self.cluster.state.daemon(host)?;
        cladefs::ephemeral_host::host_on(daemon.host()).ok().map(|e| e.incarnation())
    }

    /// Notes whose each incarnation is, while its host is up to say so.
    pub(super) fn note_incarnations(&mut self) {
        for host in 1..=self.host_count() {
            if let Some(incarnation) = self.incarnation(host) {
                self.incarnations.insert(incarnation, host);
            }
        }
    }

    pub(super) fn is_moving(&self, idx: usize) -> bool {
        self.moves.iter().any(|m| m.cells.contains(&idx))
    }

    pub(super) fn cell_of(&self, idx: usize) -> CellId {
        let c = &self.model.cells[idx];
        CellId { tenant: c.tenant, id: c.cell }
    }

    /// The head of the cell, or `None` if the bucket doesn't say.
    pub(super) async fn head_of(&self, idx: usize) -> Option<Option<Head>> {
        if self.bucket_fault_level == BucketFaultLevel::BlackHole {
            return None;
        }
        let cell = self.cell_of(idx);
        for _ in 0..20 {
            let read = bucket_cell::head::get(&*self.cluster.bucket, cell);
            if let Ok(Ok(head)) = madsim::time::timeout(Duration::from_millis(500), read).await {
                return Some(head);
            }
            madsim::time::sleep(Duration::from_millis(20)).await;
        }
        None
    }

    /// Where the head of the cell has it, or `None` if the bucket doesn't say.
    pub(super) async fn place_of(&mut self, idx: usize) -> Option<Place> {
        let head = self.head_of(idx).await?;
        self.note_incarnations();
        let Some(head) = head.filter(|head| !head.deleted()) else { return Some(Place::Gone) };
        // One being promoted is its host's until the promotion is whole.
        let Some(owner) = head.ephemeral_owner.or(head.promoting) else {
            return Some(Place::Persistent { token: head.token });
        };
        let host = *self.incarnations.get(&owner).unwrap_or_else(|| {
            panic!("the head of cell {:?} names a host that never was: {owner:#x}", head)
        });
        let lost = self.cluster.lost_ephemeral_incarnations.contains(&owner);
        Some(if lost { Place::Lost(host) } else { Place::Here(host) })
    }

    pub(super) fn op_migrate_ephemeral(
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
            self.migrate(idx, dst).await
        })
    }

    async fn migrate(&mut self, idx: usize, dst: u8) -> Outcome {
        let CellId { tenant, id: cell } = self.cell_of(idx);
        let Ok(mut cli) = self.connect_on_manager(self.model.cells[idx].owner).await else {
            return Outcome::GaveUp;
        };
        let req = MigrateEphemeralCellRequest { peer: peer(dst).to_string(), tenant, cell };
        match madsim::time::timeout(STEP_RPC_TIMEOUT, cli.migrate_ephemeral_cell(req)).await {
            Ok(Ok(_)) => {
                self.note_migrating(idx, Migrating::To(dst));
                self.observer().milestone("ephemeral_migration_started");
                Outcome::Done
            }
            Ok(Err(st)) => Outcome::refused(&st),
            // Its source goes on with it, whether or not anyone waits (board 19956).
            Err(_) => {
                self.note_migrating(idx, Migrating::Maybe);
                self.observer().milestone("ephemeral_migration_unsure");
                Outcome::GaveUp
            }
        }
    }

    fn note_migrating(&mut self, idx: usize, migrating: Migrating) {
        if let Some(eph) = self.model.cells[idx].ephemeral.as_mut() {
            eph.migrating = migrating;
        }
    }

    /// Ends the cell's migration, if one may be under way, as its manager must that gives it up:
    /// whether its source said so. `last` once everything is healed, when it must.
    pub(super) async fn abort_migration(&mut self, idx: usize, last: bool) -> bool {
        let src = self.model.cells[idx].owner;
        let dst = match self.model.cells[idx].migrating() {
            Migrating::No => return true,
            Migrating::To(dst) => dst,
            // To any: nobody asked for its hand-over, so the cell is on its source still.
            Migrating::Maybe => self.pick_other_host(src, 0),
        };
        let asked = self.asked(vec![idx], (src, dst), None);
        self.begun(asked, Beside::WAIT).await;
        self.settle_by(idx, last, true).await
    }

    pub(super) fn op_hand_over_ephemeral(
        &mut self,
        target_cell: Option<usize>,
        target_host: u8,
        beside: Beside,
    ) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if !self.schedule.config.peers || !self.settle(idx, false).await {
                return Outcome::Skipped;
            }
            if self.model.cells[idx].deleted {
                return Outcome::Skipped;
            }
            // One that may be under way, to a host its manager was never told, is ended first.
            if self.model.cells[idx].migrating() == Migrating::Maybe
                && !self.abort_migration(idx, false).await
            {
                return Outcome::GaveUp;
            }
            let c = &self.model.cells[idx];
            if c.deleted || !c.is_ephemeral() {
                return Outcome::Skipped;
            }
            // One begins with its migration, if none is under way.
            if c.migrating() == Migrating::No {
                let src = self.model.cells[idx].owner;
                let dst = self.pick_other_host(src, target_host);
                if self.is_host_down(src) || self.is_host_down(dst) {
                    return Outcome::Skipped;
                }
                let migrated = self.migrate(idx, dst).await;
                if migrated != Outcome::Done {
                    return migrated;
                }
            }
            let Migrating::To(dst) = self.model.cells[idx].migrating() else {
                return Outcome::Skipped;
            };
            let Some(asked) = self.hand_over(idx, dst).await else { return Outcome::GaveUp };
            self.begun(asked, beside).await;
            if beside != Beside::WAIT {
                return Outcome::Done;
            }
            // Also exercise WaitEphemeralHandOver on the destination daemon!
            if !self.settle(idx, false).await {
                return Outcome::GaveUp;
            }
            let CellId { tenant, id: cell } = self.cell_of(idx);
            let moved = self.model.cells[idx].owner == dst;
            if moved && let Ok(mut dst_cli) = self.connect_on_manager(dst).await {
                let req = WaitEphemeralHandOverRequest { tenant, cell, migration: 0 };
                let _ =
                    madsim::time::timeout(STEP_RPC_TIMEOUT, dst_cli.wait_ephemeral_hand_over(req))
                        .await;
            }
            Outcome::Done
        })
    }

    /// Asks for the hand-over of a cell that migrates to `dst`, closed first.
    async fn hand_over(&mut self, idx: usize, dst: u8) -> Option<Move> {
        let CellId { tenant, id: cell } = self.cell_of(idx);
        let src = self.model.cells[idx].owner;
        self.close_open_guest_for_cell(cell).await;
        let mut cli = self.connect_on_manager(src).await.ok()?;
        let asked = self.asked(vec![idx], (src, dst), None);
        let answer = self.cluster.manager_handle().spawn(async move {
            let req = HandOverEphemeralCellRequest { tenant, cell };
            let asked = cli.hand_over_ephemeral_cell(req);
            let answered = madsim::time::timeout(ANSWER_TIMEOUT, asked).await.ok()?;
            Some(answered.map(drop).map_err(Refused::from))
        });
        Some(Move { answer: Some(answer), ..asked })
    }

    fn asked(&self, cells: Vec<usize>, (src, dst): (u8, u8), plan: Option<CellHandover>) -> Move {
        Move {
            cells,
            src,
            src_incarnation: self.incarnation(src),
            dst,
            dst_incarnation: self.incarnation(dst),
            dst_boots: self.cluster.state.boots(dst),
            dst_losses: self.disk_losses(dst),
            plan,
            answer: None,
            twice: false,
            src_losses: self.disk_losses(src),
            told: Vec::new(),
            over: false,
            drained: BTreeSet::new(),
        }
    }

    /// Has the hand-over be under way, and what `beside` says happen meanwhile.
    async fn begun(&mut self, asked: Move, Beside { after, during }: Beside) {
        let (src, dst) = (asked.src, asked.dst);
        let idx = asked.cells[0];
        for &cell in &asked.cells {
            self.model.cells[cell].begins_to_move();
        }
        self.moves.push(asked);
        if after != 0 {
            // From a quarter of a millisecond to half a second, any length of either as likely.
            madsim::time::sleep(Duration::from_micros(250 << (after % 12))).await;
        }
        // Down for a while now and then, and its caller gone with it.
        let restart_now = after % 4 != 3;
        let disturbed = match during {
            During::Nothing => false,
            During::CrashSource => self.crash(src, false, restart_now).await,
            During::CrashTarget => self.crash(dst, false, restart_now).await,
            During::LoseSource => self.crash(src, true, true).await,
            During::LoseTarget => self.crash(dst, true, true).await,
            During::StopSource => self.stop_process(src).await,
            During::StopTarget => self.stop_process(dst).await,
            During::SourceDiskOut => self.take_disk_out(src, idx),
            During::TargetDiskOut => self.take_disk_out(dst, idx),
            During::CutPeers => {
                let cut = NetFaultKind::Shifting { host_a: src, host_b: dst };
                self.op_network_fault(cut).await == Outcome::Done
            }
            During::Abort => {
                let settled = self.settle_by(idx, false, true).await;
                if settled {
                    self.observer().milestone("hand_over_settled_by_abort");
                }
                settled
            }
            During::Again => self.ask_again(idx).await,
            During::OpenOnSource => self.open_on_source(idx, src).await,
            During::OpenOnTarget => self.open_on_target(idx, dst).await,
            During::DecommissionTarget => self.decommission_target(idx, src, dst).await,
        };
        if disturbed {
            self.observer().milestone("hand_over_disturbed");
        }
    }

    /// Asks once more for the hand-over of an ephemeral cell under way: whether it was asked.
    async fn ask_again(&mut self, idx: usize) -> bool {
        let CellId { tenant, id: cell } = self.cell_of(idx);
        let Some(at) = self.moves.iter().position(|m| m.plan.is_none() && m.cells == [idx]) else {
            return false;
        };
        let Ok(mut cli) = self.connect_on_manager(self.moves[at].src).await else { return false };
        self.moves[at].twice = true;
        let again = cli.hand_over_ephemeral_cell(HandOverEphemeralCellRequest { tenant, cell });
        let answered = madsim::time::timeout(STEP_RPC_TIMEOUT, again).await.ok();
        self.moves[at].heard(answered.map(|said| said.map(drop).map_err(Refused::from)));
        true
    }

    /// Opens the cell on `src`, which gets the cell or an error, never a stale copy
    /// (`docs/operating.md`): whether it was answered.
    async fn open_on_source(&mut self, idx: usize, src: u8) -> bool {
        let guest = match self.open_guest_on_cell(idx).await {
            Ok(guest) => guest,
            Err(_) => return !self.is_host_down(src),
        };
        // While the guest has it, and a stale copy is there to be seen.
        let place = self.place_of(idx).await;
        let c = &self.model.cells[idx];
        let owned = match place {
            Some(Place::Here(host) | Place::Lost(host)) => host == src,
            Some(Place::Persistent { token }) => {
                c.is_ephemeral() || token == c.token || c.takes_asked.contains(&token)
            }
            Some(Place::Gone) => false,
            None => true,
        };
        assert!(owned, "cell {} opened on host {src}, which it left: it is {place:?}", c.cell);
        self.read_on(idx, guest).await;
        self.observer().milestone("offered_cell_opened_on_source");
        true
    }

    /// Opens the cell on `dst`, where only its head puts it: a copy there is no cell's before.
    /// Whether it was answered.
    async fn open_on_target(&mut self, idx: usize, dst: u8) -> bool {
        let cell = self.cell_of(idx);
        let mut opened = self.open_as_it_comes(idx, dst).await;
        // Held up perhaps, with a whole copy that is no cell's: its daemon stops, and finds it.
        if opened.is_err() && self.stop_process(dst).await {
            opened = self.open_as_it_comes(idx, dst).await;
            if matches!(opened, Err(Errno::ENOENT)) && self.has_staged(dst, idx) {
                self.observer().milestone("staged_copy_is_no_cell");
            }
        }
        let Ok(guest) = opened else { return !self.is_host_down(dst) };
        // While the guest has it: no move lands on a directory in use.
        let place = self.place_of(idx).await;
        let node = Cluster::node_handle(self.cluster.host_node(dst));
        drop(node.spawn(async move { guest.close() }).await);
        let there = match place {
            Some(Place::Here(host) | Place::Lost(host)) => host == dst,
            Some(Place::Persistent { token }) => token != self.model.cells[idx].token,
            Some(Place::Gone) => false,
            None => return true,
        };
        assert!(there, "cell {} opened on host {dst}, which it wasn't moved to", cell.id);
        self.observer().milestone("moved_cell_opened_on_target");
        true
    }

    /// Opens the cell on `dst`, again and again while the copy comes, for half a second.
    async fn open_as_it_comes(&mut self, idx: usize, dst: u8) -> Result<Guest, Errno> {
        let mut opened = self.open_guest_on(idx, dst).await;
        for wait in 0..11 {
            if opened.is_ok() {
                break;
            }
            madsim::time::sleep(Duration::from_micros(250 << wait)).await;
            opened = self.open_guest_on(idx, dst).await;
        }
        opened
    }

    /// Decommissions `dst`, which `src` hands cells over to, and loses it with its disk: a move
    /// asked for in between never lands. One under way as it was decommissioned may.
    async fn decommission_target(&mut self, idx: usize, src: u8, dst: u8) -> bool {
        let Some(incarnation) = self.incarnation(dst) else { return false };
        let Ok(mut cli) = self.connect_on_manager(src).await else { return false };
        self.decommissioned.insert(incarnation);
        let request = DecommissionHostRequest { incarnation, none_ok: true };
        let asked = cli.decommission_host(request);
        let decommissioned =
            matches!(madsim::time::timeout(STEP_RPC_TIMEOUT, asked).await, Ok(Ok(_)));
        if decommissioned && self.settle_by(idx, false, true).await {
            let c = &self.model.cells[idx];
            let stayed = !c.deleted && c.is_ephemeral() && c.owner == src;
            if stayed
                && self.migrate(idx, dst).await == Outcome::Done
                && let Some(asked) = self.hand_over(idx, dst).await
            {
                self.model.cells[idx].begins_to_move();
                self.moves.push(asked);
                if self.settle(idx, false).await {
                    let c = &self.model.cells[idx];
                    let (cell, moved) = (c.cell, c.owner == dst);
                    assert!(!moved, "cell {cell} moved to host {dst}, decommissioned before");
                    self.observer().milestone("move_to_decommissioned_refused");
                }
            }
        }
        self.crash(dst, true, true).await;
        decommissioned
    }

    async fn crash(&mut self, host: u8, lose_disk: bool, restart_now: bool) -> bool {
        self.op_crash_host(host, lose_disk, restart_now).await == Outcome::Done
    }

    /// Kills `host`'s daemon alone, its kernel and so what it wrote staying, and starts another.
    pub(super) async fn stop_process(&mut self, host: u8) -> bool {
        if self.is_host_down(host) {
            return false;
        }
        let node = self.cluster.host_node(host);
        self.forget_guests_on_host(host);
        node_local::kill_now(node);
        host_fs::copy_disk(node, node);
        self.cluster.restart_host(host).await;
        // What the daemon said was ordered was in its memory.
        self.model.on_host_crash(host, Crash::Stopped, 0);
        self.model.on_host_restart(host);
        self.observer().milestone("daemon_stopped");
        true
    }

    /// The directories of the cell on `host`'s disks.
    fn dirs_of(&self, host: u8, idx: usize) -> Vec<PathBuf> {
        let c = &self.model.cells[idx];
        let tenant = base32_id::Padded(c.tenant).to_string();
        let unnamed = base32_id::Padded(c.cell).to_string();
        let disk = host_fs::walk_disk(self.cluster.host_node(host));
        let named = |path: &Path| {
            let part = |path: Option<&Path>| Some(path?.file_name()?.to_str()?.to_owned());
            let of_tenant = part(path.parent()).is_some_and(|name| name == tenant)
                && part(path.parent().and_then(Path::parent)).is_some_and(|name| name == "cells");
            let name = part(Some(path)).unwrap_or_default();
            let copy = cladefs_core::copies::parse(&name);
            of_tenant && (name == unnamed || copy.is_some_and(|(cell, _)| cell == c.cell))
        };
        disk.into_keys().filter(|path| named(path)).map(|path| Path::new("/").join(path)).collect()
    }

    /// Whether a directory of the cell on `host`'s disks is one that a hand-over staged there.
    fn has_staged(&self, host: u8, idx: usize) -> bool {
        let disk = host_fs::walk_disk(self.cluster.host_node(host));
        let staged = |dir: &PathBuf| {
            let marker = dir.join(cladefs_core::cell_dir::STAGED);
            disk.keys().any(|path| Path::new("/").join(path) == marker)
        };
        self.dirs_of(host, idx).iter().any(staged)
    }

    /// Takes the disk of `host`'s that has the cell out, or its first if none has.
    fn take_disk_out(&mut self, host: u8, idx: usize) -> bool {
        let cells = self.dirs_of(host, idx).first().and_then(|dir| dir.ancestors().nth(2)).map_or(
            self.cluster.host_roots[usize::from(host - 1)].join(
                if self.schedule.config.extra_rw_disks > 0 { "disk0/cells" } else { "cells" },
            ),
            Path::to_path_buf,
        );
        host_fs::faults::kill_disk(self.cluster.host_node(host), &cells);
        for cell in self.model.cells.iter_mut().filter(|c| c.owner == host && c.is_moving()) {
            cell.closing_refused = true;
        }
        self.disks_out.push(DiskOut { host, cells, boots: self.cluster.state.boots(host) });
        self.observer().milestone("disk_taken_out");
        true
    }

    /// The cell's disk goes out from under its guest, which has it open from before.
    pub(super) fn op_take_disk_out(&mut self, target_cell: Option<usize>) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            let CellModel { cell, owner, needs_reopen, .. } = self.model.cells[idx];
            if needs_reopen || self.is_host_down(owner) || self.disk_is_out(owner) {
                return Outcome::Skipped;
            }
            if !self.open_guests.contains_key(&cell) {
                let opened = self.op_guest_open(target_cell).await;
                if opened != Outcome::Done {
                    return opened;
                }
            }
            self.take_disk_out(owner, idx);
            Outcome::Done
        })
    }

    /// Whether a disk of `host`'s is out.
    pub(super) fn disk_is_out(&self, host: u8) -> bool {
        self.disks_out.iter().any(|out| out.host == host)
    }

    /// Has every disk taken out serve again.
    pub(super) async fn bring_disks_back(&mut self) {
        for DiskOut { host, cells, boots } in std::mem::take(&mut self.disks_out) {
            host_fs::faults::revive_disk(self.cluster.host_node(host), &cells);
            // board 19699: a daemon that started without a disk of several never looks for it again.
            if self.schedule.config.extra_rw_disks > 0 && self.cluster.state.boots(host) != boots {
                self.stop_process(host).await;
                self.observer().milestone("daemon_restarted_for_its_disk");
            }
        }
    }

    /// `host` drained, and said that the bucket has all it answered for: also of a persistent cell
    /// whose hand-over isn't settled, if the cell's head says that it is `host`'s, whatever becomes
    /// of the hand-over and of `host`'s disk after.
    pub(super) async fn note_moving_drained(&mut self, host: u8) {
        let mut its = Vec::new();
        for m in &self.moves {
            let kept = |at: u8, losses: u64| at == host && self.disk_losses(host) == losses;
            let planned = m.plan.iter().flat_map(|plan| &plan.cells);
            for (idx, planned) in m.cells.iter().zip(planned) {
                let c = &self.model.cells[*idx];
                debug_assert_eq!(c.cell, planned.cell);
                let whole = !c.contested && !c.disk_lost && !c.on_left_copy && c.crash.is_none();
                if kept(m.src, m.src_losses) && c.owner == host && whole {
                    its.push((*idx, c.token));
                }
                if kept(m.dst, m.dst_losses) && self.cluster.state.boots(host) == m.dst_boots {
                    its.push((*idx, planned.target_token));
                }
            }
        }
        for (idx, token) in its {
            match self.place_of(idx).await {
                Some(place) if token > 0 && place == (Place::Persistent { token }) => {
                    self.model.cells[idx].drained();
                    self.observer().milestone("moving_cells_host_drained");
                }
                Some(_) => {}
                None => {
                    let of = |m: &&mut Move| m.cells.contains(&idx);
                    if let Some(m) = self.moves.iter_mut().find(of) {
                        m.drained.insert((idx, token));
                    }
                }
            }
        }
    }

    /// Whether a flush on `host` may fail.
    pub(super) fn disk_in_trouble(&self, host: u8) -> bool {
        self.disk_faults_on || self.disk_is_out(host)
    }

    /// Learns where the cell is, if it is being handed over: whether it is known now. `last` once
    /// everything is healed, when it must be.
    pub(super) async fn settle(&mut self, idx: usize, last: bool) -> bool {
        let abort_at_once = !last && madsim::rand::thread_rng().gen_bool(0.3);
        self.settle_by(idx, last, abort_at_once).await
    }

    async fn settle_by(&mut self, idx: usize, last: bool, abort_at_once: bool) -> bool {
        let Some(at) = self.moves.iter().position(|m| m.cells.contains(&idx)) else {
            return true;
        };
        let mut m = self.moves.remove(at);
        if !abort_at_once && let Some(answer) = m.answer.take() {
            m.heard(answer.await.ok().flatten());
        }
        if !m.over {
            let Some(said) = self.ask_to_abort(&m, last).await else {
                assert!(!last, "nobody says where cells {:?} are, every fault healed", m.cells);
                self.moves.push(m);
                return false;
            };
            // Of a source that lost its disk, only the heads are left to say.
            let lost = self.disk_losses(m.src) != m.src_losses;
            m.ended(if lost { Said::Nothing } else { said });
        }
        // The hand-over that the abort ended says so too, or nothing by its caller's own bound.
        if let Some(answer) = m.answer.take() {
            m.heard(answer.await.ok().flatten());
        }
        let mut places = Vec::with_capacity(m.cells.len());
        for &cell in &m.cells {
            match self.place_of(cell).await {
                // Its host was given up, and the collector ended what it had.
                Some(Place::Gone) if self.model.cells[cell].is_ephemeral() => {
                    places.push(self.given_up(&m).map_or(Place::Gone, Place::Lost));
                }
                Some(place) => places.push(place),
                None => {
                    assert!(!last, "the bucket doesn't say where cell {cell} is, healed");
                    self.moves.push(m);
                    return false;
                }
            }
        }
        self.agrees(&m, &places);
        for (&cell, place) in m.cells.iter().zip(places) {
            self.settled(&m, cell, place);
            self.model.cells[cell].moving = None;
        }
        if m.plan.is_some() {
            self.last_plan = Some(m);
        }
        true
    }

    /// Now and then asks either host of the last plan settled to abort it once more, as a manager
    /// that lost its answer would, however late: what is said is as true of its cells as before,
    /// wherever they were used since.
    pub(super) async fn abort_late(&mut self) {
        let late = self.last_plan.take_if(|_| madsim::rand::thread_rng().gen_bool(0.3));
        let Some(Move { cells, src, dst, plan: Some(plan), .. }) = late else { return };
        let host = if madsim::rand::thread_rng().gen_bool(0.5) { src } else { dst };
        let before = self.left_by(&cells, &plan).await;
        let Ok(mut cli) = self.connect_on_manager(host).await else { return };
        let asked = cli.abort_cell_handover(AbortCellHandoverRequest { plan: Some(plan.clone()) });
        let Ok(answered) = madsim::time::timeout(STEP_RPC_TIMEOUT, asked).await else { return };
        let message = match answered.map(drop).map_err(Refused::from) {
            Ok(()) => String::new(),
            Err(Refused(Some(Errno::EEXIST), message)) => message,
            Err(_) => return,
        };
        let after = self.left_by(&cells, &plan).await;
        for ((idx, before), after) in cells.into_iter().zip(before).zip(after) {
            let cell = self.model.cells[idx].cell;
            let said = names(&message, cell);
            assert!(
                before != after || before.is_none_or(|left| left == said),
                "host {host} says of cell {cell}, asked late to abort its hand-over from {src} to \
                 {dst}, {message:?}: its head says that it left: {before:?}"
            );
        }
        self.observer().milestone("plan_aborted_late");
    }

    /// Whether each of the cells of `plan` left its source, as its head says; `None` if that doesn't
    /// tell, or the bucket doesn't say.
    async fn left_by(&self, cells: &[usize], plan: &CellHandover) -> Vec<Option<bool>> {
        let mut left = Vec::with_capacity(cells.len());
        for &idx in cells {
            let cell = self.model.cells[idx].cell;
            let head = self.head_of(idx).await.flatten().filter(|head| !head.deleted());
            let planned = plan.cells.iter().find(|planned| planned.cell == cell);
            left.push(head.zip(planned).and_then(|(head, planned)| {
                match head.ephemeral_owner.or(head.promoting) {
                    // For the target, or further since.
                    Some(host) => Some(host != planned.source_incarnation),
                    None if head.token == planned.source_token => Some(false),
                    None if head.token == planned.target_token => Some(true),
                    // Promoted, or taken at another token, by any host.
                    None => None,
                }
            }));
        }
        left
    }

    /// The host of the hand-over's that was decommissioned since, if any.
    fn given_up(&self, m: &Move) -> Option<u8> {
        let gone = |inc: Option<u64>| inc.is_some_and(|inc| self.decommissioned.contains(&inc));
        let mut hosts = [(m.dst_incarnation, m.dst), (m.src_incarnation, m.src)];
        // Of both, the one that the answers name.
        if m.told.contains(&Said::Source) {
            hosts.reverse();
        }
        hosts.into_iter().find_map(|(incarnation, host)| gone(incarnation).then_some(host))
    }

    /// Asks the source to end the hand-over until it says where the cells are, or for a while if
    /// not `last`.
    async fn ask_to_abort(&mut self, m: &Move, last: bool) -> Option<Said> {
        let deadline =
            madsim::time::Instant::now() + if last { HEALED_TIMEOUT } else { STEP_RPC_TIMEOUT };
        let mut answered = None;
        while madsim::time::Instant::now() < deadline {
            let Ok(mut cli) = self.connect_on_manager(m.src).await else {
                if last {
                    continue;
                }
                return None;
            };
            answered = match &m.plan {
                Some(plan) => {
                    let req = AbortCellHandoverRequest { plan: Some(plan.clone()) };
                    let asked = cli.abort_cell_handover(req);
                    let answered = madsim::time::timeout(STEP_RPC_TIMEOUT, asked).await.ok();
                    answered.map(|answered| answered.map(drop).map_err(Refused::from))
                }
                None => {
                    let CellId { tenant, id: cell } = self.cell_of(m.cells[0]);
                    let req = AbortEphemeralMigrationRequest { tenant, cell };
                    let asked = cli.abort_ephemeral_migration(req);
                    let answered = madsim::time::timeout(STEP_RPC_TIMEOUT, asked).await.ok();
                    answered.map(|answered| answered.map(drop).map_err(Refused::from))
                }
            };
            match (&answered, &m.plan) {
                (Some(Ok(())), Some(_)) => {
                    self.observer().milestone("handover_taken_back");
                    return Some(Said::Source);
                }
                (Some(Ok(())), None) => {
                    let migrating = self.model.cells[m.cells[0]].migrating();
                    self.observer().milestone(match migrating {
                        Migrating::Maybe => "ephemeral_migration_unsure_aborted",
                        Migrating::No | Migrating::To(_) => "ephemeral_migration_aborted",
                    });
                    return Some(Said::Source);
                }
                (Some(Err(Refused(Some(Errno::EEXIST), message))), Some(_)) => {
                    self.observer().milestone("handover_moved_unanswered");
                    return Some(Said::Named(message.clone()));
                }
                (Some(Err(Refused(Some(Errno::EEXIST), _))), None) => {
                    self.observer().milestone("ephemeral_moved_unanswered");
                    return Some(Said::Away);
                }
                (Some(Err(Refused(Some(Errno::EAGAIN), _))), None) => {
                    self.observer().milestone("ephemeral_offer_withdrawn");
                    return Some(Said::Source);
                }
                (Some(Err(Refused(Some(Errno::ENOENT), _))), None) => return Some(Said::Nothing),
                // Its disk is out: brought back now and then, as an operator would.
                (Some(Err(Refused(Some(Errno::EIO), _))), _)
                    if madsim::rand::thread_rng().gen_bool(0.5) =>
                {
                    self.bring_disks_back().await;
                }
                _ => {}
            }
            madsim::time::sleep(Duration::from_millis(100)).await;
        }
        log::info!("sim: the source of {:?} says {answered:?} still", m.cells);
        None
    }

    /// Where `place` is, of the hand-over's hosts: fails if it is none of them.
    fn at(&self, m: &Move, idx: usize, place: Place) -> At {
        let c = &self.model.cells[idx];
        let planned = m.plan.iter().flat_map(|plan| &plan.cells).find(|p| p.cell == c.cell);
        match place {
            Place::Here(host) | Place::Lost(host) if host == m.src => At::Source,
            Place::Here(host) | Place::Lost(host) if host == m.dst => At::Target,
            // Its owner promoted it, where it is.
            Place::Persistent { .. } if c.is_ephemeral() => At::Source,
            Place::Persistent { token } if token == c.token => At::Source,
            Place::Persistent { token } if planned.is_some_and(|p| p.target_token == token) => {
                At::Target
            }
            Place::Persistent { token } if c.takes_asked.contains(&token) => At::Taken,
            Place::Gone if c.maybe_deleted => At::Taken,
            _ => panic!(
                "cell {}, handed over from host {} to {} ({:?}), is {place:?}",
                c.cell, m.src, m.dst, m.told
            ),
        }
    }

    /// Fails if the heads have a cell elsewhere than any answer said.
    fn agrees(&self, m: &Move, places: &[Place]) {
        for (&idx, &place) in m.cells.iter().zip(places) {
            let at = self.at(m, idx, place);
            let cell = self.model.cells[idx].cell;
            for said in &m.told {
                let agreed = match said {
                    Said::Source => at != At::Target,
                    Said::Target => at != At::Source,
                    Said::Away => at != At::Source,
                    Said::Named(message) => match names(message, cell) {
                        true => at != At::Source,
                        false => at != At::Target,
                    },
                    Said::Nothing => true,
                };
                assert!(
                    agreed,
                    "cell {cell}, handed over from host {} to {}, is told {said:?} of {:?}, its \
                     head has it {place:?}",
                    m.src, m.dst, m.told
                );
            }
        }
    }

    /// The cell is at `place`, and its hand-over over.
    fn settled(&mut self, m: &Move, idx: usize, place: Place) {
        self.note_migrating(idx, Migrating::No);
        match place {
            Place::Here(host) if host == self.model.cells[idx].owner => {
                self.model.cells[idx].settle_crash();
            }
            Place::Here(host) => self.note_ephemeral_moved(idx, host),
            Place::Lost(_) => {
                self.model.cells[idx].lost_with_its_disk();
                self.observer().milestone("ephemeral_lost_with_its_disk");
            }
            // A deletion that gave no answer landed.
            Place::Gone if self.model.cells[idx].maybe_deleted => {
                self.model.cells[idx].deleted = true;
            }
            Place::Gone => {
                let owner = self.model.cells[idx].owner;
                panic!("cell {} of host {owner} is gone", self.model.cells[idx].cell);
            }
            Place::Persistent { token } if self.model.cells[idx].is_ephemeral() => {
                self.note_promoted(idx, token);
            }
            Place::Persistent { token } => {
                let planned = m.plan.iter().flat_map(|plan| &plan.cells);
                let cell = self.model.cells[idx].cell;
                let moved =
                    planned.clone().any(|p| p.cell == cell && p.target_token == token && token > 0);
                // Nobody used it since, nor has a move landed once either host was gone.
                if token > 0 && m.drained.contains(&(idx, token)) {
                    self.model.cells[idx].drained();
                    self.observer().milestone(match moved {
                        true => "moved_cells_host_drained_unread",
                        false => "unmoved_cells_host_drained_unread",
                    });
                }
                if !moved {
                    self.model.cells[idx].settle_crash();
                    return;
                }
                let since = if self.disk_losses(m.dst) != m.dst_losses {
                    Some(Crash::DiskLost)
                } else {
                    let rebooted = self.cluster.state.boots(m.dst) != m.dst_boots;
                    rebooted.then_some(Crash::PowerLost)
                };
                // Live handover transfers the local WAL peer-to-peer to `dst`'s local disk without
                // necessarily uploading to the cold bucket, so keep `ordered_pending` local rather
                // than falsely promoting it to cold `durable`.
                self.model.cells[idx].handed_over(m.dst, token, since);
                self.observer().milestone("handover_committed");
            }
        }
        if m.plan.as_ref().is_some_and(|plan| plan.cells.len() > 1) {
            self.observer().milestone("group_handover_settled");
        }
    }

    /// An ephemeral cell is `dst`'s from here on: whole, and on its disk.
    pub(super) fn note_ephemeral_moved(&mut self, idx: usize, dst: u8) {
        let incarnation = self.incarnation(dst).unwrap_or(0);
        self.model.cells[idx].ephemeral_handed_over(dst, incarnation);
        // The last check's own apart, which says nothing of what the steps reach.
        let milestone = if self.healed { "healed_cell_moved" } else { "ephemeral_handed_over" };
        self.observer().milestone(milestone);
    }

    /// An ephemeral cell is persistent from here on, all it holds in the bucket, as its head says:
    /// its host may have to be asked again to finish.
    pub(super) fn note_promoted(&mut self, idx: usize, token: u64) {
        self.model.cells[idx].promoted(token);
        self.observer().milestone("ephemeral_promoted");
    }

    /// Learns what the crashes since took of the cells whose promotion got no answer as their host
    /// crashed.
    pub(super) async fn settle_crashes(&mut self) {
        for idx in 0..self.model.cells.len() {
            let c = &self.model.cells[idx];
            if c.deleted || c.is_moving() || c.crash.is_none() {
                continue;
            }
            match self.place_of(idx).await {
                None => {}
                Some(Place::Persistent { token }) => {
                    self.note_promoted(idx, token);
                    self.observer().milestone("promoted_cell_outlived_its_host");
                }
                Some(_) => self.model.cells[idx].settle_crash(),
            }
        }
    }

    pub(super) fn op_abort_ephemeral_migration(
        &mut self,
        target_cell: Option<usize>,
        on_host: u8,
        try_handover_first: bool,
    ) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if self.is_moving(idx) {
                return match self.settle_by(idx, false, true).await {
                    true => Outcome::Done,
                    false => Outcome::GaveUp,
                };
            }
            let migrating = self.model.cells[idx].migrating();
            if migrating == Migrating::No {
                return self.stray_abort(idx, self.pick_host(on_host)).await;
            }
            let ended = if try_handover_first
                && let Migrating::To(dst) = migrating
                && let Some(mut handing) = self.hand_over(idx, dst).await
            {
                if let Some(answer) = handing.answer.as_mut()
                    && let Ok(answered) =
                        madsim::time::timeout(Duration::from_secs(2), answer).await
                {
                    handing.answer = None;
                    handing.heard(answered.ok().flatten());
                }
                self.begun(handing, Beside::WAIT).await;
                self.settle_by(idx, false, true).await
            } else {
                self.abort_migration(idx, false).await
            };
            if ended { Outcome::Done } else { Outcome::GaveUp }
        })
    }

    /// An abort where there is nothing to end changes nothing, and claims no cell that another
    /// host has.
    async fn stray_abort(&mut self, idx: usize, host: u8) -> Outcome {
        let CellId { tenant, id: cell } = self.cell_of(idx);
        let Ok(mut cli) = self.connect_on_manager(host).await else {
            return Outcome::GaveUp;
        };
        let req = AbortEphemeralMigrationRequest { tenant, cell };
        let asked = cli.abort_ephemeral_migration(req);
        let Ok(answered) = madsim::time::timeout(STEP_RPC_TIMEOUT, asked).await else {
            return Outcome::GaveUp;
        };
        let owner = self.model.cells[idx].owner;
        let answered = answered.map(drop).map_err(Refused::from);
        let claimed = matches!(answered, Ok(()) | Err(Refused(Some(Errno::EAGAIN), _)));
        assert!(
            !claimed || host == owner,
            "host {host} says cell {cell} is its own ({answered:?}), which is host {owner}'s"
        );
        if let Some(Place::Here(at)) = self.place_of(idx).await {
            assert_eq!(at, owner, "cell {cell} moved by an abort on host {host} ({answered:?})");
        }
        self.observer().milestone("stray_abort_changed_nothing");
        Outcome::Done
    }

    pub(super) fn op_handover_cell(
        &mut self,
        target_cell: Option<usize>,
        target_host: u8,
        action: HandoverAction,
        with_others: bool,
        beside: Beside,
    ) -> OpFuture<'_> {
        Box::pin(async move {
            let Some(idx) = target_cell else { return Outcome::Skipped };
            if !self.schedule.config.peers || self.model.cells[idx].needs_reopen {
                return Outcome::Skipped;
            }
            let src = self.model.cells[idx].owner;
            let dst = self.pick_other_host(src, target_host);
            if self.is_host_down(src) || self.is_host_down(dst) {
                return Outcome::Skipped;
            }
            let mut cells = vec![idx];
            if with_others {
                let tenant = self.model.cells[idx].tenant;
                let goes = |i: &usize| {
                    let c = &self.model.cells[*i];
                    let there = !c.deleted && c.owner == src && c.tenant == tenant;
                    *i != idx
                        && there
                        && !c.needs_reopen
                        && c.surely_its_owners()
                        && c.crash.is_none()
                };
                cells.extend((0..self.model.cells.len()).filter(goes).take(3));
            }
            for &idx in &cells {
                if !self.end_migration(idx).await {
                    return Outcome::GaveUp;
                }
            }
            self.hand_over_plan(cells, (src, dst), action, beside).await
        })
    }

    /// Ends the migration of a cell that a plan is to move, as its manager must, but for now and
    /// then, when the plan is refused: whether the cell is its host's still.
    async fn end_migration(&mut self, idx: usize) -> bool {
        let src = self.model.cells[idx].owner;
        let migrating = self.model.cells[idx].migrating() != Migrating::No;
        if !migrating || !madsim::rand::thread_rng().gen_bool(0.7) {
            return true;
        }
        let ended = self.abort_migration(idx, false).await;
        let c = &self.model.cells[idx];
        if ended && !c.deleted && c.owner == src {
            self.observer().milestone("migration_ended_for_a_plan");
            return true;
        }
        false
    }

    async fn hand_over_plan(
        &mut self,
        mut cells: Vec<usize>,
        (src, dst): (u8, u8),
        action: HandoverAction,
        beside: Beside,
    ) -> Outcome {
        let Ok(mut src_cli) = self.connect_on_manager(src).await else {
            return Outcome::GaveUp;
        };
        let Ok(mut dst_cli) = self.connect_on_manager(dst).await else {
            return Outcome::GaveUp;
        };
        cells.sort_by_key(|&idx| self.model.cells[idx].cell);
        let tenant = self.model.cells[cells[0]].tenant;
        let salt = self.model.alloc_token();
        let secret = (0u8..32).map(|i| (salt as u8).wrapping_add(i)).collect();
        let mut planned = Vec::with_capacity(cells.len());
        for &idx in &cells {
            let cell = self.model.cells[idx].cell;
            // Named by its tokens, or if it is ephemeral, by its hosts' incarnations.
            let (tokens, incarnations) = if self.model.cells[idx].is_ephemeral() {
                let (Some(source), Some(target)) = (self.incarnation(src), self.incarnation(dst))
                else {
                    return Outcome::Skipped;
                };
                ((0, 0), (source, target))
            } else {
                ((self.model.cells[idx].token, self.model.alloc_token()), (0, 0))
            };
            planned.push(HandoverCell {
                cell,
                source_token: tokens.0,
                target_token: tokens.1,
                committed: 0,
                writer_epoch: 0,
                source_incarnation: incarnations.0,
                target_incarnation: incarnations.1,
            });
        }
        let mut plan = CellHandover { secret, tenant, cells: planned, source_memory_cell: 0 };

        // A copy `dst` has of a cell, from before it left there, is in the way: nothing if none.
        for &idx in &cells {
            let c = &mut self.model.cells[idx];
            if c.is_ephemeral() || c.contested {
                continue;
            }
            c.copy_in_doubt(dst);
            let dropping = DropCellRequest { tenant, cell: c.cell };
            if told(dst_cli.drop_cell(dropping)).await.is_ok() {
                c.copy_gone(dst);
                self.observer().milestone("stale_copy_dropped");
            }
        }

        if matches!(action, HandoverAction::PreCopyAndCommit | HandoverAction::PreCopyAndCancel) {
            let req = AllowCellPreCopyRequest { plan: Some(plan.clone()) };
            let allowed = src_cli.allow_cell_pre_copy(req);
            if let Ok(Err(st)) = madsim::time::timeout(STEP_RPC_TIMEOUT, allowed).await {
                return Outcome::refused(&st);
            }
            let req = PreCopyCellHandoverRequest {
                plan: Some(plan.clone()),
                peer: peer(src).to_string(),
                max_rounds: 2,
                stop_below_bytes: 0,
            };
            // Copied ahead or not, the hand-over copies what is left.
            if answer(dst_cli.pre_copy_cell_handover(req)).await.is_ok() {
                self.observer().milestone("handover_precopied");
            }
            if action == HandoverAction::PreCopyAndCancel {
                let cancelling = CancelCellPreCopyRequest { plan: Some(plan) };
                if let Err(outcome) = answer(src_cli.cancel_cell_pre_copy(cancelling)).await {
                    return outcome;
                }
                self.observer().milestone("handover_precopy_cancelled");
                return Outcome::Done;
            }
        }

        // Quiesce if a guest is open, then close the guest handle before StartCellHandover.
        for part in &mut plan.cells {
            if !self.open_guests.contains_key(&part.cell) {
                continue;
            }
            if part.source_token != 0 {
                let req = QuiesceCellHandoverRequest {
                    tenant,
                    cell: part.cell,
                    source_token: part.source_token,
                };
                let quiesced = src_cli.quiesce_cell_handover(req);
                if let Ok(Ok(q)) = madsim::time::timeout(STEP_RPC_TIMEOUT, quiesced).await {
                    let q = q.into_inner();
                    part.committed = q.committed;
                    part.writer_epoch = q.writer_epoch;
                }
            }
            self.close_open_guest_for_cell(part.cell).await;
        }

        let idx = cells[0];
        let asked = self.asked(cells, (src, dst), Some(plan.clone()));
        let req = StartCellHandoverRequest { plan: Some(plan.clone()), transfer: Vec::new() };
        let started = src_cli.start_cell_handover(req);
        let started = match madsim::time::timeout(STEP_RPC_TIMEOUT, started).await {
            Ok(Ok(started)) => Ok(started.into_inner()),
            Ok(Err(st)) => {
                assert_ne!(
                    errno(&st),
                    Some(Errno::EINVAL),
                    "a plan like no other: {:?}",
                    asked.plan
                );
                let migrating = |&idx: &usize| self.model.cells[idx].migrating() != Migrating::No;
                if errno(&st) == Some(Errno::EBUSY) && asked.cells.iter().any(migrating) {
                    self.observer().milestone("plan_refused_a_migrating_cell");
                }
                Err(Outcome::refused(&st))
            }
            Err(_) => Err(Outcome::GaveUp),
        };
        // Refused, it may have closed some of its cells all the same.
        let started = match started {
            Ok(started) if action != HandoverAction::StartAndAbort => started,
            ended => {
                self.begun(asked, Beside::WAIT).await;
                let settled = self.settle_by(idx, false, true).await;
                return match ended {
                    Ok(_) if settled => {
                        self.observer().milestone("handover_aborted");
                        Outcome::Done
                    }
                    Ok(_) => Outcome::GaveUp,
                    Err(outcome) => outcome,
                };
            }
        };
        let answer = self.cluster.manager_handle().spawn(async move {
            let received = dst_cli.receive_cell_handover(ReceiveCellHandoverRequest {
                plan: Some(plan),
                peer: peer(src).to_string(),
                digests: started.digests,
                offers: started.offers,
            });
            let answered = madsim::time::timeout(ANSWER_TIMEOUT, received).await.ok()?;
            Some(answered.map(drop).map_err(Refused::from))
        });
        self.begun(Move { answer: Some(answer), ..asked }, beside).await;
        if beside == Beside::WAIT && !self.settle(idx, false).await {
            return Outcome::GaveUp;
        }
        Outcome::Done
    }

    /// Reads all the cell was told committed on its owner, through `guest`, and closes it.
    async fn read_on(&mut self, idx: usize, guest: Guest) {
        let c = &self.model.cells[idx];
        let sound = self.fault_free(c.owner);
        let node = Cluster::node_handle(self.cluster.host_node(c.owner));
        let (expected, freed) = (c.must_read_extents(true), c.must_be_freed(true));
        let (cell, unsure) = (c.cell, c.unsure.clone());
        let read = verify_extents_on_guest(&node, guest, cell, expected, freed, unsure, sound);
        if let Some(read) = read.await {
            // A host that died meanwhile took its guest with it.
            drop(node.spawn(async move { read.guest.close() }).await);
        }
    }

    /// Everything healed: asks again for a promotion that landed unanswered, which must succeed.
    pub(super) async fn finish_promotion(&mut self, idx: usize) {
        let CellId { tenant, id: cell } = self.cell_of(idx);
        let (owner, token) = (self.model.cells[idx].owner, self.model.cells[idx].token);
        let healing = madsim::time::Instant::now();
        loop {
            let mut cli = self.connect_on_manager(owner).await.expect("a healed host answers");
            let req = PromoteEphemeralCellRequest { tenant, cell, token };
            let asked = cli.promote_ephemeral_cell(req);
            let answered = madsim::time::timeout(ANSWER_TIMEOUT, asked).await;
            if matches!(answered, Ok(Ok(_))) {
                break;
            }
            // A deletion that gave no answer landed meanwhile.
            if self.model.cells[idx].maybe_deleted && self.place_of(idx).await == Some(Place::Gone)
            {
                return;
            }
            // It may fail once it is all there (`buggify!`), and is asked for again.
            assert!(
                healing.elapsed() < HEALED_WITHIN,
                "the promotion of cell {cell}, which landed, can't be finished, healed: \
                 {answered:?}"
            );
            madsim::time::sleep(AGAIN_AFTER).await;
        }
        self.model.cells[idx].promotion_unfinished = false;
        self.observer().milestone("landed_promotion_finished");
    }

    /// Everything healed: an ephemeral cell is where its head says, whole; it can move once more,
    /// and is whole there; and no other host has a copy of it left.
    pub(super) async fn verify_ephemeral_cell(&mut self, idx: usize) {
        self.end_promotion(idx).await;
        let place = self.place_of(idx).await.expect("a healed bucket answers");
        let (cell, owner) = (self.model.cells[idx].cell, self.model.cells[idx].owner);
        match place {
            Place::Here(host) => assert_eq!(host, owner, "cell {cell} is elsewhere"),
            Place::Persistent { token } => return self.note_promoted(idx, token),
            // An answer lost: it was deleted as asked.
            Place::Gone if self.model.cells[idx].maybe_deleted => return,
            Place::Lost(_) | Place::Gone => panic!("cell {cell} of host {owner} is {place:?}"),
        }
        self.read_healed(idx, "healed").await;
        if self.schedule.config.peers {
            self.move_healed(idx).await;
            self.read_healed(idx, "handed over once healed").await;
        }
        self.no_copy_left(idx).await;
        self.observer().milestone("final_ephemeral_cell_verified");
    }

    /// Everything healed: opens the ephemeral cell where it is, which must succeed, and reads it
    /// whole.
    async fn read_healed(&mut self, idx: usize, when: &str) {
        let opened = self.open_healed(idx).await;
        let guest = opened.unwrap_or_else(|errno| {
            panic!("ephemeral cell opens not, {when} ({errno:?}): {:?}", self.model.cells[idx])
        });
        self.verify_healed(idx, guest).await;
    }

    /// Ends a promotion that a step prepared, or whose answer it didn't get: at the host the cell
    /// is on, where it may have moved since. One that a crash cut short goes with the cell, which
    /// opens nowhere until it is finished; one only prepared doesn't, and there is none to end.
    pub(super) async fn end_promotion(&mut self, idx: usize) {
        let Some(eph) = self.model.cells[idx].ephemeral.clone() else { return };
        if !eph.promotion_prepared && !eph.promotion_unanswered {
            return;
        }
        self.promotion_ended(idx, &eph).await;
        // It is asked for once: the cell may move next, to a host that knows of none.
        if let Some(eph) = self.model.cells[idx].ephemeral.as_mut() {
            (eph.promotion_prepared, eph.promotion_unanswered) = (false, false);
        }
    }

    async fn promotion_ended(&mut self, idx: usize, eph: &super::model::EphemeralModel) {
        let CellId { tenant, id: cell } = self.cell_of(idx);
        let owner = self.model.cells[idx].owner;
        let deadline = madsim::time::Instant::now() + HEALED_TIMEOUT;
        loop {
            let token = self.model.alloc_token();
            let mut said = "the host can't be reached".to_owned();
            if let Ok(mut cli) = self.connect_on_manager(owner).await {
                // A cell that migrates isn't promoted, and a step may have left it migrating.
                let req = AbortEphemeralMigrationRequest { tenant, cell };
                let aborted = cli.abort_ephemeral_migration(req);
                drop(madsim::time::timeout(STEP_RPC_TIMEOUT, aborted).await);
                let ended = if eph.promotion_unanswered {
                    let req = PromoteEphemeralCellRequest { tenant, cell, token };
                    let asked = cli.promote_ephemeral_cell(req);
                    madsim::time::timeout(STEP_RPC_TIMEOUT, asked).await.map(|r| r.map(drop))
                } else {
                    let req = AbortEphemeralPromotionRequest { tenant, cell };
                    let asked = cli.abort_ephemeral_promotion(req);
                    madsim::time::timeout(STEP_RPC_TIMEOUT, asked).await.map(|r| r.map(drop))
                };
                said = format!("{ended:?}");
                match ended {
                    Ok(Ok(())) => return,
                    // None is prepared there, or its end landed, unanswered.
                    Ok(Err(status))
                        if !eph.promotion_unanswered && status.code() == tonic::Code::NotFound =>
                    {
                        return;
                    }
                    _ => {}
                }
            }
            match self.place_of(idx).await {
                // It landed, unanswered.
                Some(Place::Persistent { .. }) => return,
                // So did a deletion of the cell.
                Some(Place::Gone) if self.model.cells[idx].maybe_deleted => return,
                _ => {}
            }
            let late = madsim::time::Instant::now() >= deadline;
            assert!(!late, "the promotion of cell {cell} can't be ended, healed: {said}");
            madsim::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// Everything healed: moves the cell to another host, which must succeed.
    async fn move_healed(&mut self, idx: usize) {
        let (cell, src) = (self.model.cells[idx].cell, self.model.cells[idx].owner);
        let deadline = madsim::time::Instant::now() + HEALED_TIMEOUT;
        let mut selector = 0;
        while self.model.cells[idx].owner == src {
            let dst = self.pick_other_host(src, selector + 1);
            selector = (selector + 1) % self.host_count();
            let migrated = self.migrate(idx, dst).await;
            let asked = match migrated {
                Outcome::Done => self.hand_over(idx, dst).await,
                // One to another host may be under way, begun unanswered: it ends first.
                _ => Some(self.asked(vec![idx], (src, dst), None)),
            };
            if let Some(asked) = asked {
                self.begun(asked, Beside::WAIT).await;
                assert!(self.settle(idx, true).await, "a healed hand-over is settled");
            }
            let late = madsim::time::Instant::now() >= deadline;
            assert!(!late, "cell {cell} can't leave host {src}, healed: migrating {migrated:?}");
            if self.model.cells[idx].owner == src {
                madsim::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }

    /// Everything healed: its owner alone has the cell on its disks, soon.
    async fn no_copy_left(&mut self, idx: usize) {
        let owner = self.model.cells[idx].owner;
        let deadline = madsim::time::Instant::now() + HEALED_TIMEOUT;
        loop {
            let hosts = 1..=self.host_count();
            let left: Vec<_> = hosts.map(|host| (host, self.dirs_of(host, idx))).collect();
            let as_expected =
                left.iter().all(|(host, dirs)| dirs.len() == usize::from(*host == owner));
            if as_expected {
                return;
            }
            let late = madsim::time::Instant::now() >= deadline;
            assert!(!late, "cell {idx} is host {owner}'s, and copies are left: {left:?}");
            madsim::time::sleep(Duration::from_secs(2)).await;
        }
    }
}
