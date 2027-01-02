// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Hand-overs: of a cell of either kind by a plan, and of a virtual machine's at the same time, by a
//! plan each.
//!
//! A hand-over may stay under way while later steps run ([`Beside`]): hosts crash or lose their
//! disks, links are cut, another call asks for the same or for its end. Nothing is assumed of such
//! a cell until it is settled: its answer, or the abort that `docs/operating.md` prescribes when
//! there is none, says where it is, and the cell's head must agree.

use super::cluster::{self, Cluster, peer};
use super::config::BucketFaultLevel;
use super::coverage_guards::SimCommit;
use super::executor::{ExecCtx, OpFuture, STEP_RPC_TIMEOUT, taking, verify_extents_on_guest};
use super::heal::{AGAIN_AFTER, HEALED_WITHIN};
use super::model::{CellModel, Ending};
use super::observer::Outcome;
use super::ops::{Beside, During, HandoverAction, NetFaultKind, WriteSize};
use bucket_cell::layout::{CellId, Head};
use cladefs::cladefsd::control::errno;
use cladefs::cladefsd::control::proto::{
    AbortCellHandoverRequest, AllowCellPreCopyRequest, CancelCellPreCopyRequest, CellHandover,
    DecommissionHostRequest, DeleteCellRequest, FinishCellHandoverRequest, HandoverCell,
    PreCopyCellHandoverRequest, QuiesceCellHandoverRequest, ReceiveCellHandoverRequest,
    StartCellHandoverRequest, StartCellHandoverResponse,
};
use cladefs::cladefsd::guest::Guest;
use cladefs_core::Errno;
use local_cell::Stage;
use madsim::rand::Rng as _;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a hand-over's caller waits for its answer.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a healed cluster has to do what it must: past the time a target keeps what a
/// hand-over it hears no more of left on it (`CLADEFSD_MIGRATION_IDLE`, and its reaper's rounds).
const HEALED_TIMEOUT: Duration = Duration::from_secs(420);

/// What a call that was asked beside other steps answered: `None` if nothing in time.
type Answered = Option<Result<(), Refused>>;

/// A refusal: its errno, if it carries one, and what it says, for a failure to show.
#[derive(Clone, Debug)]
pub(super) struct Refused(Option<Errno>, String);

impl From<tonic::Status> for Refused {
    fn from(status: tonic::Status) -> Self {
        Self(errno(&status), status.message().to_owned())
    }
}

/// A hand-over not settled: its cell may be at either host.
pub(super) struct Move {
    pub(super) cell: usize,
    src: u8,
    src_incarnation: Option<u64>,
    /// Boots of the source as it was asked: the daemon of a later one has nothing of the cell, and
    /// only the head is left to say where that is.
    src_boots: u64,
    dst: u8,
    dst_incarnation: Option<u64>,
    /// Boots of the destination as it was asked.
    dst_boots: u64,
    plan: CellHandover,
    /// Its answer to come, unless its caller gave up on it.
    answer: Option<madsim::task::JoinHandle<Answered>>,
    /// What asks for the move, once its source has offered the cell.
    offered: Option<ReceiveCellHandoverRequest>,
    /// Whether the cell was taken on the target meanwhile, at the token that the move would give it.
    taken: Take,
    /// Whether the move had landed there by then, and the daemon that had the cell by it ended: what
    /// was taken is the cell that moved, as its bucket had it.
    landed_before: bool,
    /// What each answer to its caller said, all of them true of where the cell ends up.
    told: Vec<Said>,
    /// Whether one of them ended it.
    over: bool,
    /// The cell's tokens at whichever of the two hosts drained cleanly since, with its head out of
    /// reach: it answered for the cell if that turns out to be its own.
    drained: BTreeSet<u64>,
    /// If set, this move was issued AFTER this target incarnation had already been decommissioned
    /// (`decommission_target`): enforced on every settlement (immediate OR delayed after requeue;
    /// review #2133 #8586).
    forbidden_target_incarnation: Option<u64>,
}

impl Move {
    /// Notes the answer to the hand-over itself: a refusal says nothing of where the cell is.
    fn heard(&mut self, answered: Answered) {
        if let Some(Ok(())) = answered {
            self.ended(Said::Target);
        }
    }

    fn ended(&mut self, said: Said) {
        self.told.push(said);
        self.over = true;
    }

    /// The token that a persistent cell is at once moved.
    fn target_token(&self) -> u64 {
        self.plan.cells[0].target_token
    }

    /// Whether the cell, at the target's token, is there by a take, for all its caller was told.
    fn was_taken(&self) -> bool {
        match self.taken {
            Take::No => false,
            Take::Unsure => !self.told.contains(&Said::Target),
            Take::Landed => true,
        }
    }
}

/// What came of a take asked for beside a hand-over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Take {
    /// None was asked for, or it was refused before it did anything.
    No,
    /// It failed otherwise, or gave no answer.
    Unsure,
    Landed,
}

/// A disk taken out of a host.
pub(super) struct DiskOut {
    host: u8,
    /// The directory that fails.
    at: PathBuf,
    /// Boots of the host as it went.
    boots: u64,
}

/// What the answers to a hand-over's caller say of its cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Said {
    /// On the source, and it can't move any more.
    Source,
    /// At the destination.
    Target,
    /// Not on the source any more.
    Left,
    /// Deleted.
    Deleted,
    /// The source lost its disk, and what it knew: the head says where it is.
    Nothing,
}

/// The target's part of the hand-over by `plan`, which `src` answered its start with.
fn receiving(
    plan: CellHandover,
    src: u8,
    StartCellHandoverResponse { digests, offers }: StartCellHandoverResponse,
) -> ReceiveCellHandoverRequest {
    ReceiveCellHandoverRequest { plan: Some(plan), peer: peer(src).to_string(), digests, offers }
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
    /// The incarnation that `host`'s disk has it hold ephemeral cells as, though it be down or
    /// booting; none if no daemon opened a journal there.
    pub(super) fn incarnation(&self, host: u8) -> Option<u64> {
        self.cluster.state.incarnation(host)
    }

    /// Notes whose each incarnation is, before its host's disk is lost.
    pub(super) fn note_incarnations(&mut self) {
        for host in 1..=self.host_count() {
            for past in self.cluster.state.past_incarnations(host) {
                self.incarnations.insert(past, host);
            }
            if let Some(incarnation) = self.incarnation(host) {
                self.incarnations.insert(incarnation, host);
            }
        }
    }

    pub(super) fn is_moving(&self, idx: usize) -> bool {
        self.moves.iter().any(|m| m.cell == idx)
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

    /// Where the head of the cell has it, and its `ephemeral_owner` (if any), or `None` if the
    /// bucket doesn't say.
    async fn place_of_with_incarnation(&mut self, idx: usize) -> Option<(Place, Option<u64>)> {
        let head = self.head_of(idx).await?;
        self.note_incarnations();
        let Some(head) = head.filter(|head| !head.deleted()) else {
            return Some((Place::Gone, None));
        };
        let ephemeral = self.model.cells[idx].is_ephemeral();
        assert_eq!(
            head.ephemeral_owner.is_some(),
            ephemeral,
            "a cell stays ephemeral, or persistent, for good: {head:?}"
        );
        let Some(owner) = head.ephemeral_owner else {
            return Some((Place::Persistent { token: head.token }, None));
        };
        let host = *self.incarnations.get(&owner).unwrap_or_else(|| {
            panic!("the head of cell {:?} names a host that never was: {owner:#x}", head)
        });
        let lost = self.cluster.lost_ephemeral_incarnations.contains(&owner);
        Some((if lost { Place::Lost(host) } else { Place::Here(host) }, Some(owner)))
    }

    /// Where the head of the cell has it, or `None` if the bucket doesn't say.
    pub(super) async fn place_of(&mut self, idx: usize) -> Option<Place> {
        self.place_of_with_incarnation(idx).await.map(|(place, _)| place)
    }

    fn asked(&self, cell: usize, (src, dst): (u8, u8), plan: CellHandover) -> Move {
        Move {
            cell,
            src,
            src_incarnation: self.incarnation(src),
            src_boots: self.cluster.state.boots(src),
            dst,
            dst_incarnation: self.incarnation(dst),
            dst_boots: self.cluster.state.boots(dst),
            plan,
            answer: None,
            offered: None,
            taken: Take::No,
            landed_before: false,
            told: Vec::new(),
            over: false,
            drained: BTreeSet::new(),
            forbidden_target_incarnation: None,
        }
    }

    /// What `call` answered, as a [`Move`] hears it.
    async fn answered<T>(
        &mut self,
        call: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
    ) -> Answered {
        match self.ask(call).await {
            Ok(_) => Some(Ok(())),
            Err(refused) => refused.map(|status| Err(Refused::from(status))),
        }
    }

    /// The cell may be at either host from now on, if it wasn't before.
    fn begins_to_move(&mut self, idx: usize) {
        let cell = &mut self.model.cells[idx];
        if !cell.is_moving() {
            cell.begins_to_move();
        }
    }

    /// Has the hand-over be under way, and what `beside` says happen meanwhile.
    async fn begun(&mut self, asked: Move, Beside { after, during }: Beside) {
        let Move { cell: idx, src, dst, .. } = asked;
        self.begins_to_move(idx);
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
            During::DeleteOnSource => self.delete_on_source(idx, src).await,
            During::TakeOnTarget => self.take_on_target(idx, dst).await,
            During::DecommissionTarget => self.decommission_target(idx, src, dst).await,
        };
        if disturbed {
            self.observer().milestone("hand_over_disturbed");
        }
    }

    /// Asks once more for the hand-over under way, by the same plan, as a caller that lost its first
    /// answers would: whether it was asked.
    async fn ask_again(&mut self, idx: usize) -> bool {
        let Some(at) = self.moves.iter().position(|m| m.cell == idx) else {
            return false;
        };
        let Move { src, dst, .. } = self.moves[at];
        let plan = self.moves[at].plan.clone();
        let Ok(mut src_cli) = self.connect_on_manager(src).await else { return false };
        let Ok(mut dst_cli) = self.connect_on_manager(dst).await else { return false };
        let req = StartCellHandoverRequest { plan: Some(plan.clone()) };
        // Refused once the cell has moved, or their source is gone: the first call says.
        if let Ok(started) = self.ask(src_cli.start_cell_handover(req)).await {
            let received = dst_cli.receive_cell_handover(receiving(plan, src, started));
            let answered = self.answered(received).await;
            self.moves[at].heard(answered);
        }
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

    /// Deletes the cell on `src`, from under its hand-over: it is gone then, or if that is refused,
    /// whole on the host that has it. Whether it was answered.
    async fn delete_on_source(&mut self, idx: usize, src: u8) -> bool {
        // Later steps need a cell.
        if self.model.live_cell_indices().len() <= 1 {
            return false;
        }
        let Ok(mut cli) = self.connect_on_manager(src).await else { return false };
        let CellId { tenant, id: cell } = self.cell_of(idx);
        match self.ask(cli.delete_cell(DeleteCellRequest { tenant, cell })).await {
            Ok(_) => {
                // Its hand-over, settled, finds it gone.
                self.model.cells[idx].deletion_unsure();
                let place = self.place_of(idx).await;
                let gone = matches!(place, Some(Place::Gone) | None);
                assert!(gone, "cell {cell} was told deleted on host {src}, and is {place:?}");
                self.observer().milestone("deleted_while_handed_over");
                true
            }
            // In use, before it did anything.
            Err(Some(refused)) if errno(&refused) == Some(Errno::EBUSY) => true,
            Err(Some(_)) => {
                self.model.cells[idx].deletion_unsure();
                true
            }
            Err(None) => {
                self.model.cells[idx].ending_unanswered(Ending::Delete);
                false
            }
        }
    }

    /// Takes the persistent cell on `dst` by its ID, at the token that its hand-over would have it at,
    /// then asks for the move once more, late. The cell taken lacks what its source alone had, so
    /// that nobody may say that it moved ([`Self::agrees`]). Whether it was taken.
    async fn take_on_target(&mut self, idx: usize, dst: u8) -> bool {
        if self.model.cells[idx].is_ephemeral() {
            return false;
        }
        let mut taken = self.take_at_target(idx, dst).await;
        // The move under way has the cell's name there perhaps: it ends with its daemon.
        let mut landed_before = false;
        if taken == Take::No && self.stop_process(dst).await {
            let token = self.moves.iter().find(|m| m.cell == idx).map(Move::target_token);
            let place = self.place_of(idx).await;
            landed_before = place == token.map(|token| Place::Persistent { token });
            taken = self.take_at_target(idx, dst).await;
        }
        let boots = self.cluster.state.boots(dst);
        let Some(m) = self.moves.iter_mut().find(|m| m.cell == idx) else { return false };
        m.taken = taken;
        m.landed_before = landed_before;
        if taken == Take::Unsure {
            let cell = &mut self.model.cells[idx];
            cell.contested = true;
            cell.demote_ordered_to_unsure();
        }
        if taken != Take::Landed {
            return false;
        }
        // Its files are there from now on, for a crash to take.
        m.dst_boots = boots;
        let offered = m.offered.clone();
        self.observer().milestone("taken_beside_its_hand_over");
        let Ok(mut cli) = self.connect_on_manager(dst).await else { return true };
        if let Some(offered) = offered {
            let answered = self.answered(cli.receive_cell_handover(offered)).await;
            if matches!(&answered, Some(Err(Refused(Some(Errno::ESTALE), _)))) {
                self.observer().milestone("move_of_a_taken_cell_refused");
            }
            if let Some(m) = self.moves.iter_mut().find(|m| m.cell == idx) {
                m.heard(answered);
            }
        }
        true
    }

    async fn take_at_target(&mut self, idx: usize, dst: u8) -> Take {
        let Some(token) = self.moves.iter().find(|m| m.cell == idx).map(Move::target_token) else {
            return Take::No;
        };
        let Ok(mut cli) = self.connect_on_manager(dst).await else { return Take::No };
        self.model.cells[idx].takes_asked.insert(token);
        let taking = taking(&self.model.cells[idx], token, false);
        match self.ask(cli.create_cell(taking)).await {
            Ok(_) => Take::Landed,
            // In the midst of its move, or there by it. Exclude `WalHeld`/`WalUnreadable`,
            // which also map to `Errno::EBUSY` ("backup peer") AFTER `head::take` has already
            // claimed `target_token` in the bucket.
            Err(Some(refused))
                if errno(&refused) == Some(Errno::EEXIST)
                    || (errno(&refused) == Some(Errno::EBUSY)
                        && !refused.message().contains("backup peer")) =>
            {
                Take::No
            }
            Err(_) => Take::Unsure,
        }
    }

    /// Opens the cell on `dst`, where only its head puts it: a copy there is no cell's before.
    /// Whether it was answered.
    async fn open_on_target(&mut self, idx: usize, dst: u8) -> bool {
        let cell = self.cell_of(idx);
        let mut opened = self.open_as_it_comes(idx, dst).await;
        if matches!(opened, Err(Errno::ENOENT)) && self.has_staged(dst, idx) {
            self.observer().milestone("staged_copy_is_no_cell");
        }
        // Held up perhaps, with a whole copy that is no cell's, which goes with its daemon.
        if opened.is_err() && self.stop_process(dst).await {
            opened = self.open_as_it_comes(idx, dst).await;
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

    /// Decommissions `dst`, which `src` hands a cell over to, and loses it with its disk: a move
    /// asked for in between never lands. One under way as it was decommissioned may.
    async fn decommission_target(&mut self, idx: usize, src: u8, dst: u8) -> bool {
        // Down, it would start again as the host that was decommissioned.
        if self.is_host_down(dst) {
            return false;
        }
        let Some(incarnation) = self.incarnation(dst) else { return false };
        let Ok(mut cli) = self.connect_on_manager(src).await else { return false };
        self.decommissioned.insert(incarnation);
        let request = DecommissionHostRequest { incarnation, none_ok: true };
        let decommissioned = self.ask(cli.decommission_host(request)).await.is_ok();
        if decommissioned && self.settle_by(idx, false, true).await {
            let c = &self.model.cells[idx];
            let stayed = !c.deleted && c.is_ephemeral() && c.owner == src;
            // Only assert refusal if `dst` is still running the decommissioned `boot_id` (if
            // `dst` crashed and rebooted during `settle_by`, its new `boot_id` is healthy).
            let same_target_boot = self.incarnation(dst) == Some(incarnation);
            let action = HandoverAction::CommitWithoutPreCopy;
            if stayed && same_target_boot {
                let _ = self
                    .hand_over_plan_forbidding(
                        idx,
                        (src, dst),
                        action,
                        Beside::WAIT,
                        Some(incarnation),
                    )
                    .await;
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
        self.note_incarnations();
        let eph_inc = self.incarnation(host).unwrap_or(0);
        if eph_inc != 0 {
            self.cluster.lost_ephemeral_incarnations.insert(eph_inc);
        }
        let node = self.cluster.host_node(host);
        self.forget_guests_on_host(host);
        node_local::kill_now(node);
        self.cluster.state.forget(host);
        host_fs::copy_disk(node, node);
        self.cluster.restart_host(host).await;
        self.model.on_host_crash(host, eph_inc);
        self.model.on_host_restart(host);
        self.observer().milestone("daemon_stopped");
        true
    }

    /// The directories of the cell on `host`'s disks.
    fn dirs_of(&self, host: u8, idx: usize) -> Vec<PathBuf> {
        cluster::dirs_of(self.cluster.host_node(host), self.cell_of(idx))
    }

    /// Those of [`Self::dirs_of`] that may have the cell: not one that `host`'s daemon is removing,
    /// which is no cell's any more, and goes later should the disk fail to remove it now.
    fn copies_of(&self, host: u8, idx: usize) -> Vec<PathBuf> {
        let dirs = self.cluster.state.daemon(host).map(|daemon| daemon.cell_dirs());
        let removing = |(dir, stage)| matches!(stage, Stage::Removing { .. }).then_some(dir);
        let removed: Vec<_> = dirs.into_iter().flatten().filter_map(removing).collect();
        let mut copies = self.dirs_of(host, idx);
        copies.retain(|dir| !removed.contains(dir));
        copies
    }

    /// Whether `host` has a copy of the cell, whole, that a hand-over brought and hasn't moved the cell
    /// to.
    fn has_staged(&self, host: u8, idx: usize) -> bool {
        let of = self.cell_of(idx);
        let staged = self.cluster.state.daemon(host).map(|daemon| daemon.staged());
        staged.into_iter().flatten().any(|(cell, _, offered)| cell == of && offered.is_some())
    }

    /// Takes the disk of `host`'s that has the cell out, or its first if none has.
    ///
    /// A host's only disk is its root, where what is on no disk of a real host's is too: what its
    /// daemon writes there fails, and the next daemon finds it working.
    fn take_disk_out(&mut self, host: u8, idx: usize) -> bool {
        let root = &self.cluster.host_roots[usize::from(host - 1)];
        let at = if self.schedule.config.extra_rw_disks > 0 {
            let of_root = |dir: &Path| dir.parent() == Some(root);
            let dirs = self.dirs_of(host, idx);
            let disk = dirs.first().and_then(|dir| dir.ancestors().find(|dir| of_root(dir)));
            disk.map_or(root.join("disk0"), Path::to_path_buf)
        } else {
            let Some(boot_id) = self.cluster.state.daemon(host).map(|daemon| daemon.boot_id())
            else {
                return false;
            };
            root.join(format!("boot-{}", base32_id::Short(boot_id)))
        };
        host_fs::faults::kill_disk(self.cluster.host_node(host), &at);
        for cell in self.model.cells.iter_mut().filter(|c| c.owner == host && c.is_moving()) {
            cell.closing_refused = true;
        }
        self.disks_out.push(DiskOut { host, at, boots: self.cluster.state.boots(host) });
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
        for DiskOut { host, at, boots } in std::mem::take(&mut self.disks_out) {
            host_fs::faults::revive_disk(self.cluster.host_node(host), &at);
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
            // Up since it was asked.
            let same = |at: u8, boots: u64| at == host && self.cluster.state.boots(at) == boots;
            let c = &self.model.cells[m.cell];
            let whole = !c.contested
                && !c.files_gone
                && !c.on_left_copy
                && !c.crashed
                && !c.late_drops.contains(&m.src);
            if same(m.src, m.src_boots) && c.owner == host && whole {
                its.push((m.cell, c.token));
            }
            // One taken there lacks what its source alone had, and that host can't answer for it.
            // A destination with an unanswered `DropCell` in flight may also have lost the local
            // copy before draining, so it cannot vouch for the source's pending commits.
            if same(m.dst, m.dst_boots) && !m.was_taken() && !c.late_drops.contains(&m.dst) {
                its.push((m.cell, m.target_token()));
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
                    if let Some(m) = self.moves.iter_mut().find(|m| m.cell == idx) {
                        m.drained.insert(token);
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
        let Some(at) = self.moves.iter().position(|m| m.cell == idx) else {
            return true;
        };
        let mut m = self.moves.remove(at);
        if !abort_at_once && let Some(answer) = m.answer.take() {
            m.heard(answer.await.ok().flatten());
        }
        if !m.over {
            let Some(said) = self.ask_to_abort(&m, last).await else {
                assert!(!last, "nobody says where cell {idx} is, every fault healed");
                self.moves.push(m);
                return false;
            };
            // Another daemon than the one that was asked has only the head to say it by.
            let ended = self.cluster.state.boots(m.src) != m.src_boots;
            m.ended(if ended { Said::Nothing } else { said });
        }
        // The hand-over that the abort ended says so too, or nothing by its caller's own bound.
        if let Some(answer) = m.answer.take() {
            m.heard(answer.await.ok().flatten());
        }
        // Of a crash since that nobody was told of: note its dead boot ID before asking where the
        // cell is so `place_of` sees any lost ephemeral owner.
        self.note_reboots();
        let (place, landed_incarnation) = match self.place_of_with_incarnation(idx).await {
            // Its host was given up, and the collector ended what it had.
            Some((Place::Gone, _)) if self.model.cells[idx].is_ephemeral() => {
                (self.given_up(&m).map_or(Place::Gone, Place::Lost), None)
            }
            Some((place, inc)) => (place, inc),
            None => {
                assert!(!last, "the bucket doesn't say where cell {idx} is, healed");
                self.moves.push(m);
                return false;
            }
        };
        if let Some(forbidden) = m.forbidden_target_incarnation
            && m.plan.cells[0].target_incarnation == forbidden
        {
            let cell_id = self.model.cells[idx].cell;
            assert!(
                !m.told.contains(&Said::Target),
                "cell {cell_id} receive succeeded on decommissioned host {} (boot {forbidden:x})",
                m.dst
            );
            assert_ne!(
                landed_incarnation,
                Some(forbidden),
                "cell {cell_id} moved to decommissioned host {} (boot {forbidden:x})",
                m.dst
            );
            assert!(
                !matches!(place, Place::Here(h) | Place::Lost(h) if h == m.dst),
                "cell {cell_id} landed on decommissioned host {} (boot {forbidden:x}): {place:?}",
                m.dst
            );
            if matches!(place, Place::Here(h) if h == m.src) {
                self.observer().milestone("move_to_decommissioned_refused");
            }
        }
        self.agrees(&m, place);
        self.settled(&m, place);
        self.model.cells[idx].moving = None;
        // Left out now and then, as by a manager that is gone: the daemon's own sweep removes an
        // ephemeral cell's copy, and `drop_left_copies` a persistent one's.
        if self.model.cells[idx].owner == m.dst && madsim::rand::thread_rng().gen_bool(0.7) {
            self.finish(&m).await;
        }
        self.last_plan = Some(m);
        true
    }

    /// Has the source of `m`, whose cell moved, remove the copy that it left.
    async fn finish(&mut self, m: &Move) {
        let given = m.offered.as_ref().map(|offered| offered.offers[0].copy);
        let mut copies = self.dirs_of(m.src, m.cell);
        copies.retain(|dir| Some(cladefs_core::copies::at(dir)) == given);
        let (cell, ephemeral) = (self.cell_of(m.cell), self.model.cells[m.cell].is_ephemeral());
        match self.ask_to_finish(m.cell, m.src, &m.plan).await {
            Some(Ok(())) => {
                let left = self.copies_of(m.src, m.cell);
                for copy in copies {
                    assert!(
                        !left.contains(&copy),
                        "host {} says that {}, which cell {cell} left, is gone",
                        m.src,
                        copy.display()
                    );
                }
                self.observer().milestone(match ephemeral {
                    true => "ephemeral_source_copy_removed",
                    false => "persistent_source_copy_removed",
                });
            }
            Some(Err(Refused(Some(Errno::EBUSY), said))) => {
                panic!("cell {cell} moved from host {}, which says: {said}", m.src)
            }
            // Failed or unanswered, the copy is in nobody's way.
            _ => {}
        }
    }

    /// What `host` answers the finishing of `plan`, of the cell: `None` if nothing.
    async fn ask_to_finish(&mut self, idx: usize, host: u8, plan: &CellHandover) -> Answered {
        let mut cli = self.connect_on_manager(host).await.ok()?;
        let left = self.model.cells[idx].owner != host;
        if left {
            self.model.cells[idx].copy_in_doubt(host);
        }
        let request = FinishCellHandoverRequest { plan: Some(plan.clone()) };
        let answered = self.answered(cli.finish_cell_handover(request)).await;
        if left && matches!(answered, Some(Ok(()))) && self.dirs_of(host, idx).is_empty() {
            self.model.cells[idx].copy_gone(host);
        }
        answered
    }

    /// Now and then asks either host of the last plan settled to finish or to abort it once more, as
    /// a manager that lost its answer would, however late: what is said is as true of its cell as
    /// before, wherever it was used since, and nothing of it goes.
    pub(super) async fn end_late(&mut self) {
        let late = self.last_plan.take_if(|_| madsim::rand::thread_rng().gen_bool(0.3));
        let Some(Move { cell: idx, src, dst, plan, .. }) = late else { return };
        let host = if madsim::rand::thread_rng().gen_bool(0.5) { src } else { dst };
        let before = self.left_by(idx, &plan).await;
        if madsim::rand::thread_rng().gen_bool(0.5) {
            if let Some(Ok(())) = self.ask_to_finish(idx, host, &plan).await {
                assert!(
                    before != Some(false) || self.left_by(idx, &plan).await != before,
                    "host {host} says that cell {} left host {src} for good by the plan that its \
                     head says it is there by",
                    self.model.cells[idx].cell
                );
                self.observer().milestone("plan_finished_late");
            }
            return;
        }
        let Ok(mut cli) = self.connect_on_manager(host).await else { return };
        let asked = cli.abort_cell_handover(AbortCellHandoverRequest { plan: Some(plan.clone()) });
        let said = match self.answered(asked).await {
            Some(Ok(())) => false,
            Some(Err(Refused(Some(Errno::EEXIST), _))) => true,
            _ => return,
        };
        let after = self.left_by(idx, &plan).await;
        assert!(
            before != after || before.is_none_or(|left| left == said),
            "host {host} says of cell {}, asked late to abort its hand-over from {src} to {dst}, \
             that it left: {said}; its head says so: {before:?}",
            self.model.cells[idx].cell
        );
        self.observer().milestone("plan_aborted_late");
    }

    /// Whether the cell of `plan` left its source, as its head says; `None` if that doesn't tell, or
    /// the bucket doesn't say.
    async fn left_by(&self, idx: usize, plan: &CellHandover) -> Option<bool> {
        let head = self.head_of(idx).await.flatten().filter(|head| !head.deleted())?;
        let [planned] = plan.cells.as_slice() else { unreachable!("a plan of one cell") };
        match head.ephemeral_owner {
            // For the target, or further since.
            Some(host) => Some(host != planned.source_incarnation),
            None if head.token == planned.source_token => Some(false),
            None if head.token == planned.target_token => Some(true),
            // Taken at another token, by any host.
            None => None,
        }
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

    /// Asks the source to end the hand-over until it says where the cell is, or for a while if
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
            let req = AbortCellHandoverRequest { plan: Some(m.plan.clone()) };
            answered = self.answered(cli.abort_cell_handover(req)).await;
            match &answered {
                Some(Ok(())) => {
                    self.observer().milestone("handover_taken_back");
                    return Some(Said::Source);
                }
                Some(Err(Refused(Some(Errno::EEXIST), _))) => {
                    self.observer().milestone("handover_moved_unanswered");
                    return Some(Said::Left);
                }
                Some(Err(Refused(Some(Errno::ENOENT), _))) => return Some(Said::Deleted),
                // Its disk is out: brought back now and then, as an operator would.
                Some(Err(Refused(Some(Errno::EIO), _)))
                    if madsim::rand::thread_rng().gen_bool(0.5) =>
                {
                    self.bring_disks_back().await;
                }
                _ => {}
            }
            madsim::time::sleep(Duration::from_millis(100)).await;
        }
        log::info!("sim: the source of cell {} says {answered:?} still", m.cell);
        None
    }

    /// Where `place` is, of the hand-over's hosts: fails if it is none of them.
    fn at(&self, m: &Move, place: Place) -> At {
        let c = &self.model.cells[m.cell];
        match place {
            Place::Here(host) | Place::Lost(host) if host == m.src => At::Source,
            Place::Here(host) | Place::Lost(host) if host == m.dst => At::Target,
            Place::Persistent { token } if token == c.token => At::Source,
            Place::Persistent { token } if m.target_token() == token && !m.was_taken() => {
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

    /// Fails if the head has the cell elsewhere than any answer said.
    fn agrees(&self, m: &Move, place: Place) {
        let at = self.at(m, place);
        for said in &m.told {
            let agreed = match said {
                Said::Source => at != At::Target && m.taken != Take::Landed,
                Said::Target => at != At::Source && (m.taken != Take::Landed || m.landed_before),
                Said::Left => at != At::Source,
                Said::Deleted => matches!(place, Place::Gone | Place::Lost(_)),
                Said::Nothing => true,
            };
            assert!(
                agreed,
                "cell {}, handed over from host {} to {}, is told {said:?} of {:?}, its head has \
                 it {place:?}, taken there: {:?}",
                self.model.cells[m.cell].cell, m.src, m.dst, m.told, m.taken
            );
        }
    }

    /// The cell is at `place`, and its hand-over over.
    fn settled(&mut self, m: &Move, place: Place) {
        let idx = m.cell;
        if self.at(m, place) == At::Target
            && self.moves.iter().any(|other| (other.src, other.dst) == (m.src, m.dst))
        {
            self.observer().milestone("cells_moved_together");
        }
        match place {
            Place::Here(host) if host == self.model.cells[idx].owner => {
                self.model.cells[idx].settle_crash();
                // The host whose daemon ended is another since, which takes nothing.
                if self.cluster.state.boots(m.dst) != m.dst_boots {
                    self.observer().milestone("ephemeral_kept_from_a_replaced_host");
                }
            }
            Place::Here(host) => self.note_ephemeral_moved(idx, host),
            Place::Lost(_) => {
                self.model.cells[idx].lost_with_its_daemon();
                self.observer().milestone("ephemeral_lost_with_its_daemon");
            }
            // A deletion that gave no answer landed.
            Place::Gone if self.model.cells[idx].maybe_deleted => {
                self.model.cells[idx].deleted = true;
            }
            Place::Gone => {
                let owner = self.model.cells[idx].owner;
                panic!("cell {} of host {owner} is gone", self.model.cells[idx].cell);
            }
            Place::Persistent { token } => {
                let moved = m.target_token() == token && !m.was_taken();
                // Nobody used it since, nor has a move landed once either host was gone.
                if m.drained.contains(&token) && (moved || m.target_token() != token) {
                    self.model.cells[idx].drained();
                    self.observer().milestone(match moved {
                        true => "moved_cells_host_drained_unread",
                        false => "unmoved_cells_host_drained_unread",
                    });
                }
                let ended =
                    self.is_host_down(m.dst) || self.cluster.state.boots(m.dst) != m.dst_boots;
                if m.target_token() == token && m.taken == Take::Landed {
                    self.model.cells[idx].taken_beside(m.dst, token, ended);
                    return;
                }
                if !moved {
                    self.model.cells[idx].settle_crash();
                    return;
                }
                // Live handover transfers the local WAL peer-to-peer to `dst` without necessarily
                // uploading to the cold bucket, so keep `ordered_pending` local rather than falsely
                // taking it for cold, `durable`.
                self.model.cells[idx].handed_over(m.dst, token, ended);
                self.observer().milestone("handover_committed");
            }
        }
    }

    /// An ephemeral cell is `dst`'s from here on: whole.
    pub(super) fn note_ephemeral_moved(&mut self, idx: usize, dst: u8) {
        let incarnation = self.incarnation(dst).unwrap_or(0);
        self.model.cells[idx].ephemeral_handed_over(dst, incarnation);
        // The last check's own apart, which says nothing of what the steps reach.
        let milestone = if self.healed { "healed_cell_moved" } else { "ephemeral_handed_over" };
        self.observer().milestone(milestone);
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
            // An ephemeral cell moves as its host's crash left it, before anything opens it there.
            let c = &self.model.cells[idx];
            if !self.schedule.config.peers || (c.needs_reopen && !c.is_ephemeral()) {
                return Outcome::Skipped;
            }
            let src = self.model.cells[idx].owner;
            let dst = self.pick_other_host(src, target_host);
            if self.is_host_down(src) || self.is_host_down(dst) {
                return Outcome::Skipped;
            }
            let mut others = Vec::new();
            if with_others {
                let tenant = self.model.cells[idx].tenant;
                let goes = |i: &usize| {
                    let c = &self.model.cells[*i];
                    let there = !c.deleted && c.owner == src && c.tenant == tenant;
                    *i != idx && there && !c.needs_reopen && c.surely_its_owners() && !c.crashed
                };
                others.extend((0..self.model.cells.len()).filter(goes).take(3));
            }
            // Under way already as what comes `beside` the cell's own hand-over happens.
            for &other in &others {
                let action = HandoverAction::CommitWithoutPreCopy;
                self.hand_over_plan(other, (src, dst), action, Beside::UNDER_WAY).await;
            }
            let outcome = self.hand_over_plan(idx, (src, dst), action, beside).await;
            if beside == Beside::WAIT {
                for other in others {
                    self.settle(other, false).await;
                }
            }
            outcome
        })
    }

    /// Hands the cell, on `src`, over to `dst` by a plan of its own: `Done` once it is known where it
    /// is, or it is under way.
    fn hand_over_plan(
        &mut self,
        idx: usize,
        hosts: (u8, u8),
        action: HandoverAction,
        beside: Beside,
    ) -> OpFuture<'_> {
        self.hand_over_plan_forbidding(idx, hosts, action, beside, None)
    }

    fn hand_over_plan_forbidding(
        &mut self,
        idx: usize,
        hosts: (u8, u8),
        action: HandoverAction,
        beside: Beside,
        forbidden_target_incarnation: Option<u64>,
    ) -> OpFuture<'_> {
        Box::pin(self.handing_over(idx, hosts, action, beside, forbidden_target_incarnation))
    }

    async fn handing_over(
        &mut self,
        idx: usize,
        (src, dst): (u8, u8),
        action: HandoverAction,
        beside: Beside,
        forbidden_target_incarnation: Option<u64>,
    ) -> Outcome {
        let Ok(mut src_cli) = self.connect_on_manager(src).await else {
            return Outcome::GaveUp;
        };
        let Ok(mut dst_cli) = self.connect_on_manager(dst).await else {
            return Outcome::GaveUp;
        };
        let CellId { tenant, id: cell } = self.cell_of(idx);
        let salt = self.model.alloc_token();
        let secret = (0u8..32).map(|i| (salt as u8).wrapping_add(i)).collect();
        // Named by its tokens, and its target or not; or if it is ephemeral, by its hosts'
        // incarnations.
        let (tokens, incarnations) = if self.model.cells[idx].is_ephemeral() {
            let (Some(source), Some(target)) = (self.incarnation(src), self.incarnation(dst))
            else {
                return Outcome::Skipped;
            };
            // An ephemeral cell whose owning `boot_id` already died on `src` cannot be handed
            // over under `src`'s fresh `boot_id`.
            if self.model.cells[idx]
                .ephemeral
                .as_ref()
                .is_some_and(|e| e.owner_incarnation != 0 && e.owner_incarnation != source)
            {
                return Outcome::Skipped;
            }
            ((0, 0), (source, target))
        } else {
            let named = madsim::rand::thread_rng().gen_bool(0.5);
            let target = self.incarnation(dst).filter(|_| named).unwrap_or(0);
            ((self.model.cells[idx].token, self.model.alloc_token()), (0, target))
        };
        let part = HandoverCell {
            cell,
            source_token: tokens.0,
            target_token: tokens.1,
            committed: 0,
            writer_epoch: 0,
            source_incarnation: incarnations.0,
            target_incarnation: incarnations.1,
        };
        let mut plan = CellHandover { secret, tenant, cells: vec![part] };

        // A copy `dst` has of the cell, from before it left there, is in the way: nothing if none.
        let c = &self.model.cells[idx];
        if !c.is_ephemeral() && !c.contested {
            match self.drop_copy(&mut dst_cli, idx, dst).await {
                Ok(()) => self.observer().milestone("stale_copy_dropped"),
                // Unanswered: `DropCell` names no plan and must not be raced with a hand-over onto
                // `dst` (`docs/operating.md`).
                Err(None) => return Outcome::GaveUp,
                Err(Some(_)) => {}
            }
        }

        if matches!(
            action,
            HandoverAction::PreCopyAndCommit
                | HandoverAction::PreCopyAndCancel
                | HandoverAction::PreCopyAndLeave
        ) {
            let req = AllowCellPreCopyRequest { plan: Some(plan.clone()) };
            let allowed = src_cli.allow_cell_pre_copy(req);
            if let Err(Some(st)) = self.ask(allowed).await {
                return super::observer::refusal(&st);
            }
            let req = PreCopyCellHandoverRequest {
                plan: Some(plan.clone()),
                peer: peer(src).to_string(),
                max_rounds: 2,
                stop_below_bytes: 0,
            };
            // Copied ahead or not, the hand-over copies what is left, or was written meanwhile.
            let copying =
                madsim::time::timeout(STEP_RPC_TIMEOUT, dst_cli.pre_copy_cell_handover(req));
            let (copied, wrote) = if madsim::rand::thread_rng().gen_bool(0.5) {
                let (commit, size) = (SimCommit::Ordered, WriteSize::Block4K);
                let writing = self.op_guest_write_commit(Some(idx), commit, size, 2, salt as u8);
                futures::join!(copying, writing)
            } else {
                (copying.await, Outcome::Skipped)
            };
            let copied = self.said(copied).is_ok();
            if copied {
                if matches!(wrote, Outcome::Committed { .. }) {
                    self.observer().milestone("written_while_precopied");
                }
                self.observer().milestone("handover_precopied");
            }
            if action == HandoverAction::PreCopyAndLeave {
                if copied {
                    self.observer().milestone("handover_precopy_left");
                }
                return Outcome::Done;
            }
            if action == HandoverAction::PreCopyAndCancel {
                let cancelling = CancelCellPreCopyRequest { plan: Some(plan) };
                if let Err(outcome) = self.answer(src_cli.cancel_cell_pre_copy(cancelling)).await {
                    return outcome;
                }
                self.observer().milestone("handover_precopy_cancelled");
                return Outcome::Done;
            }
            // Its guest writes on once it is copied, which the closed cell's copy is to have.
            let (commit, size) = (SimCommit::Ordered, WriteSize::Block4K);
            let writing = self.op_guest_write_commit(Some(idx), commit, size, 1, salt as u8);
            if matches!(writing.await, Outcome::Committed { .. }) && copied {
                self.observer().milestone("handover_written_since_precopy");
            }
        }

        // Quiesce if a guest is open, then close the guest handle before StartCellHandover.
        if self.open_guests.contains_key(&cell) {
            let part = &mut plan.cells[0];
            if part.source_token != 0 {
                let source_token = part.source_token;
                let req = QuiesceCellHandoverRequest { tenant, cell, source_token };
                if let Ok(quiesced) = self.ask(src_cli.quiesce_cell_handover(req)).await {
                    part.committed = quiesced.committed;
                    part.writer_epoch = quiesced.writer_epoch;
                }
            }
            self.close_open_guest_for_cell(cell).await;
        }

        let mut asked = self.asked(idx, (src, dst), plan.clone());
        asked.forbidden_target_incarnation = forbidden_target_incarnation;
        let req = StartCellHandoverRequest { plan: Some(plan.clone()) };
        // It closes it first: a crash of its host's since takes nothing from the copy.
        self.begins_to_move(idx);
        let started = match self.ask(src_cli.start_cell_handover(req)).await {
            Ok(started) => Ok(started),
            Err(Some(st)) => {
                assert_ne!(
                    errno(&st),
                    Some(Errno::EINVAL),
                    "a plan like no other: {:?}",
                    asked.plan
                );
                Err(super::observer::refusal(&st))
            }
            Err(None) => Err(Outcome::GaveUp),
        };
        if action == HandoverAction::StartAndAbort
            && let Ok(started_resp) = &started
        {
            // Finished before its target has it, the source would lose the one copy of the cell —
            // unless a concurrent take or deletion already moved or ended the cell in the bucket
            // (`FinishCellHandover` removes any offered copy that `head` no longer names).
            let [offer] = started_resp.offers.as_slice() else {
                panic!(
                    "start_cell_handover for one cell returned offers {:?}",
                    started_resp.offers
                );
            };
            let given = offer.copy;
            match self.ask_to_finish(idx, src, &plan).await {
                Some(Ok(())) => {
                    let bucket = self.bucket_beneath_faults().await;
                    let head = bucket_cell::head::get(&*bucket, self.cell_of(idx))
                        .await
                        .expect("a bucket of no faults reads")
                        .filter(|head| !head.deleted());
                    let c = &self.model.cells[idx];
                    let taken_or_deleted = match &head {
                        None => c.maybe_deleted,
                        Some(head) if !c.is_ephemeral() => {
                            c.contested
                                && head.token != c.token
                                && c.takes_asked.contains(&head.token)
                                && head.copy != Some(given)
                        }
                        Some(_) => false,
                    };
                    assert!(
                        taken_or_deleted,
                        "finished, never received (given={given}, head={head:?}): {c:?}"
                    );
                    let cell_id = self.cell_of(idx);
                    assert!(
                        !self
                            .copies_of(src, idx)
                            .iter()
                            .any(|dir| cladefs_core::copies::at(dir) == given),
                        "host {src} finished plan for cell {cell_id} while offered copy \
                         {given} remains"
                    );
                    if self.dirs_of(src, idx).is_empty() {
                        self.model.cells[idx].copy_gone(src);
                    }
                }
                Some(Err(Refused(Some(Errno::EBUSY), _))) => {
                    self.observer().milestone("handover_finished_too_soon");
                }
                // Failed or unanswered, as any call.
                _ => {}
            }
        }
        // Refused, it may have closed the cell all the same.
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
        let offered = receiving(plan, src, started);
        let asked = Move { offered: Some(offered.clone()), ..asked };
        let answer = self.cluster.manager_handle().spawn(async move {
            let received = dst_cli.receive_cell_handover(offered);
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

    /// Everything healed: an ephemeral cell is where its head says, whole; it can move once more,
    /// and is whole there; and no other host has a copy of it left.
    pub(super) async fn verify_ephemeral_cell(&mut self, idx: usize) {
        let place = self.place_of(idx).await.expect("a healed bucket answers");
        let (cell, owner) = (self.model.cells[idx].cell, self.model.cells[idx].owner);
        match place {
            Place::Here(host) => {
                assert_eq!(host, owner, "cell {cell} is elsewhere");
                // It must open then, and be whole: its head is ended before its directory is touched.
                if self.model.cells[idx].maybe_deleted {
                    self.observer().milestone("ephemeral_outlived_its_refused_deletion");
                }
            }
            // An answer lost: it was deleted as asked.
            Place::Gone if self.model.cells[idx].maybe_deleted => return,
            Place::Lost(_) | Place::Gone | Place::Persistent { .. } => {
                panic!("cell {cell} of host {owner} is {place:?}")
            }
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

    /// Everything healed: moves the cell to another host, which must succeed.
    async fn move_healed(&mut self, idx: usize) {
        let (cell, src) = (self.model.cells[idx].cell, self.model.cells[idx].owner);
        let deadline = madsim::time::Instant::now() + HEALED_TIMEOUT;
        let mut selector = 0;
        while self.model.cells[idx].owner == src {
            let dst = self.pick_other_host(src, selector + 1);
            selector = (selector + 1) % self.host_count();
            let action = HandoverAction::CommitWithoutPreCopy;
            let asked = self.hand_over_plan(idx, (src, dst), action, Beside::WAIT).await;
            assert!(self.settle(idx, true).await, "a healed hand-over is settled");
            let late = madsim::time::Instant::now() >= deadline;
            assert!(!late, "cell {cell} can't leave host {src}, healed: {asked:?}");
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
