// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Stateright model for ephemeral-to-bucket promotion.
//!
//! Every ephemeral cell has a `<child>head` record (`ephemeral_owner = Some(inc)`) and one
//! permanent `<parent>refs/<at>/<child>` written at fork. A promotion is:
//!
//! 1. a CAS of the record moving `ephemeral_owner -> promoting` ([`Action::PromoteStage`]);
//! 2. `PROMOTING_MARKER`, from when on nothing writes the cell's directory ([`Action::PromoteMark`]);
//! 3. the cut-over's two writes: the cell's state, which names all of its data (`end > 0`,
//!    [`Action::PromoteLand`]), then a CAS of the record, `promoting -> None`
//!    ([`Action::PromoteClear`]);
//! 4. the flip of the directory ([`Action::PromoteFlip`]).
//!
//! A hand-over moves a staged cell by one CAS of the record as it was when the cell was offered
//! (`handover`). The cut-over's first write is no write of the record, so it would not end an offer:
//! the cell would move, be written there, and the second write then publish what it held before. So
//! no step of a promotion is made while the cell is offered (`Rules::offer_excludes_promotion`), and
//! a marked directory is marked where it moves to (`Rules::marker_moves`), which may finish the
//! promotion.
//!
//! Once the host that the record names is decommissioned, the collector settles the cell
//! (`lifecycle::without_its_host`). It looks at the record and for the state
//! ([`Action::CollectorLook`]), and then writes the record by a CAS: it makes the cut-over's second
//! write if it saw the first ([`Action::CollectorFinish`]), and ends the cell otherwise
//! ([`Action::CollectorEnd`]). A state that lands between the two doesn't fail the CAS, so the look
//! at a cell being promoted follows the tombstone of its host (`Rules::look_after_tombstone`), after
//! which that host lands none.
//!
//! A decommissioned host is gone, here. In the bucket, a write that it had sent may still arrive
//! after the look: that state ends with its cell. No one was told that the cell was promoted, and it
//! is given up on with its host, as one that was never promoted is.

use crate::liveness::{Fairness, StateGraph};
use stateright::{Model, Property};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Rules {
    pub upload_before_flip: bool,
    pub marker_before_upload: bool,
    pub incarnation_match: bool,
    pub transfer_head_on_migrate: bool,
    pub move_checks_head: bool,
    /// A promotion does nothing to a cell that is offered.
    pub offer_excludes_promotion: bool,
    /// `PROMOTING_MARKER` goes with the directory to the host that the cell moves to.
    pub marker_moves: bool,
    /// The collector ends no cell whose promotion's state it saw.
    pub end_checks_state: bool,
    /// The collector looks for the state of a cell being promoted once its host is decommissioned.
    pub look_after_tombstone: bool,
    /// The collector makes the second write of a cut-over whose host is gone.
    pub collector_finishes: bool,
}

impl Rules {
    pub const ALL: Self = Self {
        upload_before_flip: true,
        marker_before_upload: true,
        incarnation_match: true,
        transfer_head_on_migrate: true,
        move_checks_head: true,
        offer_excludes_promotion: true,
        marker_moves: true,
        end_checks_state: true,
        look_after_tombstone: true,
        collector_finishes: true,
    };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct PromoteModel {
    pub max_commits: u8,
    pub max_crashes: u8,
    pub max_losses: u8,
    pub max_passes: u8,
    pub rules: Rules,
}

impl PromoteModel {
    pub const DEFAULT: Self =
        Self { max_commits: 2, max_crashes: 2, max_losses: 1, max_passes: 2, rules: Rules::ALL };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Phase {
    Serving,
    Down,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum LocalState {
    Ephemeral,
    /// Marked: nothing writes it from here on.
    Committing,
    /// Marked, both writes of the cut-over known to have landed.
    Uploaded,
    Bucket,
    Lost,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum HeadState {
    Ephemeral,
    Promoting,
    Uploaded,
    Deleted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum GPhase {
    Idle,
    Read,
    Listed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct State {
    pub named: bool,
    pub data: bool,
    pub cref: bool,
    pub decomm: u8,
    pub inc: u8,
    pub phase: Phase,
    pub lst: LocalState,
    pub llog: u8,
    pub told: u8,
    pub head: HeadState,
    pub head_inc: u8,
    /// The hand-over offered: its target's incarnation (0: none), the head it is bound to, and the log
    /// of the closed cell, and whether that is marked.
    pub offer_inc: u8,
    pub offer_head: HeadState,
    pub offer_log: u8,
    pub offer_marked: bool,
    /// Whether the promotion's state landed, and the log it names.
    pub landed: bool,
    pub hlog: u8,
    /// Whether the collector saw the state when it looked at the cell, if it did since the record's
    /// last write: its CAS fails after any.
    pub look: Option<bool>,
    pub gphase: GPhase,
    pub gnamed: bool,
    pub grefs: bool,
    pub passes: u8,
    pub crashes: u8,
    pub losses: u8,
    pub migrations: u8,
    pub transferred: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Action {
    Drop,
    GcRead,
    GcList,
    GcDelete,
    Commit,
    PromoteStage,
    PromoteMark,
    PromoteLand,
    PromoteClear,
    PromoteFlip,
    Crash,
    Start,
    LoseDisk,
    MigrateOffer,
    MigrateAccept,
    MigrateAbort,
    DecommissionWriteTombstone(u8),
    CollectorLook,
    CollectorEnd,
    CollectorFinish,
}

impl State {
    fn end_offer(&mut self) {
        self.offer_inc = 0;
        self.offer_head = HeadState::Ephemeral;
        self.offer_log = 0;
        self.offer_marked = false;
    }

    fn is_decomm(&self, k: u8) -> bool {
        (self.decomm & (1u8 << k)) != 0
    }

    pub fn nothing_needed_gone(&self) -> bool {
        let ephem_ok = !(matches!(
            self.lst,
            LocalState::Ephemeral | LocalState::Committing | LocalState::Uploaded
        ) && !self.is_decomm(self.inc))
            || self.data;
        let in_bucket =
            self.lst == LocalState::Bucket || self.landed || self.head == HeadState::Uploaded;
        let promoted_ok = !in_bucket || self.data;
        ephem_ok && promoted_ok
    }

    pub fn promoted_loses_nothing(&self) -> bool {
        let flipped_early = self.lst == LocalState::Bucket && self.head != HeadState::Uploaded;
        !flipped_early && (self.head != HeadState::Uploaded || self.hlog >= self.told)
    }

    /// A cell whose data is all in the bucket is not ended by its host's loss.
    pub fn landed_not_ended(&self) -> bool {
        !(self.landed && self.head == HeadState::Deleted)
    }

    /// Whether only a host that is decommissioned may finish the cell's promotion, or give it up.
    pub fn stranded(&self) -> bool {
        self.head == HeadState::Promoting && self.is_decomm(self.head_inc)
    }

    pub fn live_promotion_not_deleted(&self) -> bool {
        !(matches!(self.lst, LocalState::Ephemeral | LocalState::Committing)
            && !self.is_decomm(self.inc))
            || self.head != HeadState::Deleted
    }
}

impl Model for PromoteModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<Self::State> {
        vec![State {
            named: true,
            data: true,
            cref: true,
            decomm: 0,
            inc: 1,
            phase: Phase::Serving,
            lst: LocalState::Ephemeral,
            llog: 0,
            told: 0,
            head: HeadState::Ephemeral,
            head_inc: 1,
            offer_inc: 0,
            offer_head: HeadState::Ephemeral,
            offer_log: 0,
            offer_marked: false,
            landed: false,
            hlog: 0,
            look: None,
            gphase: GPhase::Idle,
            gnamed: true,
            grefs: false,
            passes: 0,
            crashes: 0,
            losses: 0,
            migrations: 0,
            transferred: false,
        }]
    }

    fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
        if s.named {
            actions.push(Action::Drop);
        }
        if s.gphase == GPhase::Idle && s.passes < self.max_passes && s.data {
            actions.push(Action::GcRead);
        }
        if s.gphase == GPhase::Read {
            actions.push(Action::GcList);
        }
        if s.gphase == GPhase::Listed {
            actions.push(Action::GcDelete);
        }
        if s.phase == Phase::Serving
            && s.lst == LocalState::Ephemeral
            && s.offer_inc == 0
            && s.llog < self.max_commits
        {
            actions.push(Action::Commit);
        }
        let promotes =
            s.phase == Phase::Serving && (s.offer_inc == 0 || !self.rules.offer_excludes_promotion);
        if promotes
            && matches!(s.lst, LocalState::Ephemeral | LocalState::Committing)
            && !s.is_decomm(s.inc)
            && s.head == HeadState::Ephemeral
            && s.head_inc == s.inc
        {
            actions.push(Action::PromoteStage);
        }
        if promotes
            && s.lst == LocalState::Ephemeral
            && s.head == HeadState::Promoting
            && s.head_inc == s.inc
        {
            actions.push(Action::PromoteMark);
        }
        if promotes
            && s.head == HeadState::Promoting
            && s.head_inc == s.inc
            && if self.rules.marker_before_upload {
                s.lst == LocalState::Committing
            } else {
                matches!(s.lst, LocalState::Ephemeral | LocalState::Committing)
            }
        {
            // Asked again after a crash between the two, it makes both anew: the same log landed
            // again changes nothing.
            actions.push(if s.landed { Action::PromoteClear } else { Action::PromoteLand });
        }
        if promotes {
            let can_flip = if self.rules.upload_before_flip {
                s.lst == LocalState::Uploaded
                    || (matches!(s.lst, LocalState::Ephemeral | LocalState::Committing)
                        && s.head == HeadState::Uploaded)
            } else {
                matches!(
                    s.lst,
                    LocalState::Ephemeral | LocalState::Committing | LocalState::Uploaded
                )
            };
            if can_flip {
                actions.push(Action::PromoteFlip);
            }
        }
        if s.phase == Phase::Serving && s.crashes < self.max_crashes {
            actions.push(Action::Crash);
        }
        if s.phase == Phase::Down
            && !(s.is_decomm(s.inc)
                && matches!(s.lst, LocalState::Ephemeral | LocalState::Committing))
        {
            actions.push(Action::Start);
        }
        if s.losses < self.max_losses {
            actions.push(Action::LoseDisk);
        }
        if s.phase == Phase::Serving
            && s.migrations < 1
            && matches!(s.lst, LocalState::Ephemeral | LocalState::Committing)
            && matches!(s.head, HeadState::Ephemeral | HeadState::Promoting)
            && s.offer_inc == 0
            && !s.is_decomm(s.inc)
        {
            actions.push(Action::MigrateOffer);
        }
        if s.offer_inc != 0 {
            // The collector's write of the head ends the offer, as any would.
            if s.phase == Phase::Serving && (!self.rules.move_checks_head || s.head == s.offer_head)
            {
                actions.push(Action::MigrateAccept);
            }
            actions.push(Action::MigrateAbort);
        }
        for k in 1..s.inc {
            if !s.is_decomm(k) {
                actions.push(Action::DecommissionWriteTombstone(k));
            }
        }
        if matches!(s.head, HeadState::Ephemeral | HeadState::Promoting) {
            let host_gone =
                if self.rules.incarnation_match { s.is_decomm(s.head_inc) } else { s.decomm != 0 };
            match s.look {
                None => {
                    let early = s.head == HeadState::Ephemeral || !self.rules.look_after_tombstone;
                    if host_gone || early {
                        actions.push(Action::CollectorLook);
                    }
                }
                Some(landed) if host_gone => {
                    if !landed || !self.rules.end_checks_state {
                        actions.push(Action::CollectorEnd);
                    }
                    if landed && self.rules.collector_finishes {
                        actions.push(Action::CollectorFinish);
                    }
                }
                Some(_) => {}
            }
        }
    }

    fn next_state(&self, last: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut s = *last;
        match action {
            Action::Drop => s.named = false,
            Action::GcRead => {
                s.gphase = GPhase::Read;
                s.gnamed = last.named;
                s.passes += 1;
            }
            Action::GcList => {
                s.gphase = GPhase::Listed;
                s.grefs = last.cref;
            }
            Action::GcDelete => {
                s.data = last.data && (last.gnamed || last.grefs);
                s.gphase = GPhase::Idle;
            }
            Action::Commit => {
                s.llog += 1;
                s.told += 1;
            }
            Action::PromoteStage => {
                s.head = HeadState::Promoting;
                s.look = None;
            }
            Action::PromoteMark => s.lst = LocalState::Committing,
            Action::PromoteLand => {
                s.landed = true;
                s.hlog = last.llog;
            }
            Action::PromoteClear => {
                s.head = HeadState::Uploaded;
                s.head_inc = 0;
                s.look = None;
                s.lst = LocalState::Uploaded;
            }
            Action::PromoteFlip => s.lst = LocalState::Bucket,
            Action::Crash => {
                s.crashes += 1;
                s.phase = Phase::Down;
                s.lst = match last.lst {
                    LocalState::Bucket | LocalState::Lost | LocalState::Committing => last.lst,
                    LocalState::Uploaded if self.rules.marker_before_upload => {
                        LocalState::Committing
                    }
                    _ => LocalState::Ephemeral,
                };
            }
            Action::Start => s.phase = Phase::Serving,
            Action::LoseDisk => {
                s.losses += 1;
                s.inc += 1;
                s.phase = Phase::Down;
                s.lst = LocalState::Lost;
            }
            Action::MigrateOffer => {
                s.offer_inc = last.inc + 1;
                s.offer_head = last.head;
                s.offer_log = last.llog;
                s.offer_marked = last.lst == LocalState::Committing;
            }
            Action::MigrateAbort => s.end_offer(),
            Action::MigrateAccept => {
                s.migrations += 1;
                s.inc = last.offer_inc;
                s.llog = last.offer_log;
                if matches!(last.head, HeadState::Ephemeral | HeadState::Promoting)
                    && self.rules.transfer_head_on_migrate
                {
                    s.head_inc = last.offer_inc;
                }
                s.lst = match last.offer_marked && self.rules.marker_moves {
                    true => LocalState::Committing,
                    false => LocalState::Ephemeral,
                };
                s.end_offer();
                s.look = None;
                s.transferred = last.transferred
                    || (last.head == HeadState::Promoting && s.head_inc == last.offer_inc);
            }
            Action::DecommissionWriteTombstone(k) => s.decomm |= 1u8 << k,
            Action::CollectorLook => s.look = Some(last.landed),
            Action::CollectorEnd => {
                s.head = HeadState::Deleted;
                s.head_inc = 0;
                s.look = None;
                s.cref = false;
            }
            Action::CollectorFinish => {
                s.head = HeadState::Uploaded;
                s.head_inc = 0;
                s.look = None;
            }
        }
        Some(s)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("NothingNeededGone", |_, s: &State| s.nothing_needed_gone()),
            Property::always("PromotedLosesNothing", |_, s: &State| s.promoted_loses_nothing()),
            Property::always("LivePromotionNotDeleted", |_, s: &State| {
                s.live_promotion_not_deleted()
            }),
            Property::always("LandedNotEnded", |_, s: &State| s.landed_not_ended()),
        ]
    }
}

pub fn run_all(threads: usize) {
    use crate::check::{check_intact, check_mutation, check_reaches};

    let (unique, _) = check_intact(PromoteModel::DEFAULT, threads);
    assert!(unique > 0);

    let mutations: &[(&str, Rules, &'static str, fn(&PromoteModel, &State) -> bool)] = &[
        (
            "promote/NoUploadBeforeFlip",
            Rules { upload_before_flip: false, ..Rules::ALL },
            "PromotedLosesNothing",
            |_, s| s.promoted_loses_nothing(),
        ),
        (
            "promote/NoMarkerBeforeUpload",
            Rules { marker_before_upload: false, ..Rules::ALL },
            "PromotedLosesNothing",
            |_, s| s.promoted_loses_nothing(),
        ),
        (
            "promote/NoIncarnationMatch",
            Rules { incarnation_match: false, ..Rules::ALL },
            "LivePromotionNotDeleted",
            |_, s| s.live_promotion_not_deleted(),
        ),
        (
            "promote/NoTransferHeadOnMigrate",
            Rules { transfer_head_on_migrate: false, ..Rules::ALL },
            "LivePromotionNotDeleted",
            |_, s| s.live_promotion_not_deleted(),
        ),
        (
            "promote/NoMoveChecksHead",
            Rules { move_checks_head: false, ..Rules::ALL },
            "LivePromotionNotDeleted",
            |_, s| s.live_promotion_not_deleted(),
        ),
        (
            "promote/NoOfferExcludesPromotion",
            Rules { offer_excludes_promotion: false, ..Rules::ALL },
            "PromotedLosesNothing",
            |_, s| s.promoted_loses_nothing(),
        ),
        (
            "promote/NoMarkerMoves",
            Rules { marker_moves: false, ..Rules::ALL },
            "PromotedLosesNothing",
            |_, s| s.promoted_loses_nothing(),
        ),
        (
            "promote/NoEndChecksState",
            Rules { end_checks_state: false, ..Rules::ALL },
            "LandedNotEnded",
            |_, s| s.landed_not_ended(),
        ),
        (
            "promote/NoLookAfterTombstone",
            Rules { look_after_tombstone: false, ..Rules::ALL },
            "LandedNotEnded",
            |_, s| s.landed_not_ended(),
        ),
    ];
    for &(label, rules, prop, pred) in mutations {
        check_mutation(label, PromoteModel { rules, ..PromoteModel::DEFAULT }, prop, pred, threads);
    }

    check_reaches(
        "promote/ReachesPromotedAfterDrop",
        PromoteModel::DEFAULT,
        "PromotedAfterDrop",
        |_, s| s.lst == LocalState::Bucket && !s.named && s.cref && s.data,
        threads,
    );
    check_reaches(
        "promote/ReachesTransferAndDecomm",
        PromoteModel::DEFAULT,
        "TransferAndDecomm",
        |_, s| {
            s.transferred
                && s.head == HeadState::Promoting
                && s.head_inc == 2
                && s.is_decomm(1)
                && s.lst == LocalState::Ephemeral
        },
        threads,
    );
    check_reaches(
        "promote/ReachesDeadStagedAbandon",
        PromoteModel::DEFAULT,
        "DeadStagedAbandon",
        |_, s| s.lst == LocalState::Lost && s.head == HeadState::Deleted && !s.cref,
        threads,
    );
    check_reaches(
        "promote/ReachesLostBetweenCutOverWrites",
        PromoteModel::DEFAULT,
        "LostBetweenCutOverWrites",
        |_, s| s.lst == LocalState::Lost && s.landed && s.told > 0 && s.stranded(),
        threads,
    );
    check_reaches(
        "promote/ReachesMovedBetweenCutOverWrites",
        PromoteModel::DEFAULT,
        "MovedBetweenCutOverWrites",
        |_, s| s.transferred && s.landed && s.told > 0 && s.lst == LocalState::Bucket,
        threads,
    );
    check_reaches(
        "promote/ReachesLookedAfterTombstone",
        PromoteModel::DEFAULT,
        "LookedAfterTombstone",
        |_, s| s.stranded() && s.told > 0 && s.look == Some(true),
        threads,
    );
    check_reaches(
        "promote/ReachesFinishedForItsHost",
        PromoteModel::DEFAULT,
        "FinishedForItsHost",
        |_, s| {
            s.lst == LocalState::Lost
                && s.head == HeadState::Uploaded
                && s.told > 0
                && s.is_decomm(1)
                && !s.named
        },
        threads,
    );

    // Board 19664: the collector settles every cell of a decommissioned host's, one way or the
    // other. Leaving alone those whose state landed, it stranded them for good.
    let settles = |model: &PromoteModel| {
        let fairness = Fairness::new().wf(|_: &State, action: &Action| {
            matches!(action, Action::CollectorLook | Action::CollectorEnd | Action::CollectorFinish)
        });
        StateGraph::build(model, &fairness).check_leads_to(State::stranded, |s| !s.stranded())
    };
    let settled = settles(&PromoteModel::DEFAULT);
    assert!(!settled.violated, "a promotion is stranded with its host");
    let left = Rules { collector_finishes: false, ..Rules::ALL };
    let left = settles(&PromoteModel { rules: left, ..PromoteModel::DEFAULT });
    assert!(left.violated, "promote/NoCollectorFinishes strands no promotion");
}
