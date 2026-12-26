// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Stateright model for ephemeral-to-bucket promotion.
//!
//! Every ephemeral cell has a `<child>head` record (`ephemeral_owner = Some(inc)`) and one
//! permanent `<parent>refs/<at>/<child>` written at fork. Promotion is a single CAS moving
//! `ephemeral_owner -> promoting` (which kills a hand-over's plan), followed by `PROMOTING_MARKER`,
//! upload + head swap (`promoting -> None, end > 0`), and local directory flip. Live handover of a
//! staged-promoting cell is one CAS of the head as it was when the cell was offered (`handover`), and
//! `collector::abandon` checks `<child>head` alone.

use stateright::{Model, Property};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Rules {
    pub upload_before_flip: bool,
    pub marker_before_upload: bool,
    pub incarnation_match: bool,
    pub transfer_head_on_migrate: bool,
    pub move_checks_head: bool,
}

impl Rules {
    pub const ALL: Self = Self {
        upload_before_flip: true,
        marker_before_upload: true,
        incarnation_match: true,
        transfer_head_on_migrate: true,
        move_checks_head: true,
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
    Committing,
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
    /// of the closed cell.
    pub offer_inc: u8,
    pub offer_head: HeadState,
    pub offer_log: u8,
    pub hlog: u8,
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
    PromoteUpload,
    PromoteFlip,
    Crash,
    Start,
    LoseDisk,
    MigrateOffer,
    MigrateAccept,
    MigrateAbort,
    DecommissionWriteTombstone(u8),
    ChildGcAbandon,
}

impl State {
    fn end_offer(&mut self) {
        self.offer_inc = 0;
        self.offer_head = HeadState::Ephemeral;
        self.offer_log = 0;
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
        let promoted_ok =
            !(self.lst == LocalState::Bucket || self.head == HeadState::Uploaded) || self.data;
        ephem_ok && promoted_ok
    }

    pub fn promoted_loses_nothing(&self) -> bool {
        self.lst != LocalState::Bucket
            || (self.head == HeadState::Uploaded && self.hlog >= self.told)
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
            hlog: 0,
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
        if s.phase == Phase::Serving
            && matches!(s.lst, LocalState::Ephemeral | LocalState::Committing)
            && !s.is_decomm(s.inc)
            && s.head == HeadState::Ephemeral
            && s.head_inc == s.inc
        {
            actions.push(Action::PromoteStage);
        }
        if s.phase == Phase::Serving
            && s.lst == LocalState::Ephemeral
            && s.head == HeadState::Promoting
            && s.head_inc == s.inc
        {
            actions.push(Action::PromoteMark);
        }
        if s.phase == Phase::Serving
            && s.head == HeadState::Promoting
            && s.head_inc == s.inc
            && if self.rules.marker_before_upload {
                s.lst == LocalState::Committing
            } else {
                matches!(s.lst, LocalState::Ephemeral | LocalState::Committing)
            }
        {
            actions.push(Action::PromoteUpload);
        }
        if s.phase == Phase::Serving {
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
            && s.lst == LocalState::Ephemeral
            && matches!(s.head, HeadState::Ephemeral | HeadState::Promoting)
            && s.offer_inc == 0
            && !s.is_decomm(s.inc)
        {
            actions.push(Action::MigrateOffer);
        }
        if s.offer_inc != 0 {
            // The promotion's writes and the collector's change the head, which ends the plan.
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
        if matches!(s.head, HeadState::Ephemeral | HeadState::Promoting)
            && if self.rules.incarnation_match { s.is_decomm(s.head_inc) } else { s.decomm != 0 }
        {
            actions.push(Action::ChildGcAbandon);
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
            Action::PromoteStage => s.head = HeadState::Promoting,
            Action::PromoteMark => s.lst = LocalState::Committing,
            Action::PromoteUpload => {
                s.head = HeadState::Uploaded;
                s.head_inc = 0;
                s.hlog = last.llog;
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
                s.end_offer();
                s.transferred = last.transferred
                    || (last.head == HeadState::Promoting && s.head_inc == last.offer_inc);
                s.lst = LocalState::Ephemeral;
            }
            Action::DecommissionWriteTombstone(k) => s.decomm |= 1u8 << k,
            Action::ChildGcAbandon => {
                s.head = HeadState::Deleted;
                s.head_inc = 0;
                s.cref = false;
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
            "PromotedLosesNothing",
            |_, s| s.promoted_loses_nothing(),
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
}
