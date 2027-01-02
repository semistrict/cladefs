// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The hand-over of a cell to another host: its source offers it at a commit, sealed in its memory,
//! and its target copies it, checks and stages the copy, moves the cell by one write of its head, and
//! has the copy be it. A hand-over is of one cell, and shares nothing with another's, so that one cell
//! is all there is to model of a VM's. `handover` has what either daemon's end does to it.

use stateright::{Model, Property};

use crate::check::{check_intact, check_mutation, check_reaches};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Rule {
    /// The cell is offered as the writer that was quiesced left it.
    Writer,
    /// The index it is offered with reaches the quiesced commit.
    Commit,
    /// The target moves the cell only to a copy that it checked, and staged as whole.
    Checked,
    /// What pre-copy left is checked against the offered cell.
    Recheck,
    /// No file of an earlier round lands once the copy was checked.
    Serial,
    /// The target has a staged copy be the cell only once its head names it.
    Moved,
    /// A cell that is the target's opens there in the copy that its head names, and in no other.
    Staged,
    /// The source drops its copy only of a cell that is the target's.
    Finished,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct CellHandoverModel {
    pub omit: Option<Rule>,
}

impl CellHandoverModel {
    pub const INTACT: Self = Self { omit: None };

    fn on(self, rule: Rule) -> bool {
        self.omit != Some(rule)
    }
}

/// How far the hand-over is. [`Phase::Moved`] and [`Phase::Aborted`] are one write of the cell's head
/// each, which ends the offer and says whose the cell is. An offer writes nothing.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Phase {
    Running,
    Quiesced,
    Offered,
    Moved,
    Aborted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CopyState {
    Missing,
    Stale,
    Current,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct State {
    pub phase: Phase,
    /// The last commit that the index offered reaches: 1 is the quiesced one.
    pub index: u8,
    /// Another writer took it since it was quiesced.
    pub taken: bool,
    pub copied: CopyState,
    /// Its daemon remembers the copy as whole.
    pub staged: bool,
    pub adopted: bool,
    /// Opened on the target.
    pub opened: bool,
    /// The source dropped its copy.
    pub finished: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Action {
    PreCopy(CopyState),
    Late,
    Quiesce,
    Take,
    Offer,
    Copy,
    Stage,
    Move,
    Abort,
    /// The target's daemon ends, and another starts: nothing it had is left.
    TargetEnds,
    Adopt,
    Open,
    Finish,
}

impl State {
    /// Nothing the cell had answered for is lost as it is given up.
    pub fn continuity(&self) -> bool {
        matches!(self.phase, Phase::Running | Phase::Quiesced) || (!self.taken && self.index >= 1)
    }

    /// The target has all of the cell once it is its own.
    pub fn whole(&self) -> bool {
        self.phase != Phase::Moved || (self.staged && self.copied == CopyState::Current)
    }

    pub fn exclusive(&self) -> bool {
        !self.adopted || self.phase == Phase::Moved
    }

    /// The target opens no cell without what it staged of it: the bucket lacks what the source had
    /// not uploaded.
    pub fn opens_whole(&self) -> bool {
        !self.opened || self.adopted
    }

    /// The source has the cell for as long as it is its own.
    pub fn kept(&self) -> bool {
        !self.finished || self.phase == Phase::Moved
    }
}

impl Model for CellHandoverModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<Self::State> {
        (0u8..=2)
            .map(|index| State {
                phase: Phase::Running,
                index,
                taken: false,
                copied: CopyState::Missing,
                staged: false,
                adopted: false,
                opened: false,
                finished: false,
            })
            .collect()
    }

    fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
        match s.phase {
            Phase::Running => {
                for state in [CopyState::Current, CopyState::Stale, CopyState::Missing] {
                    actions.push(Action::PreCopy(state));
                }
                actions.push(Action::Quiesce);
            }
            Phase::Quiesced => {
                actions.push(Action::Take);
                if (!self.on(Rule::Writer) || !s.taken) && (!self.on(Rule::Commit) || s.index >= 1)
                {
                    actions.push(Action::Offer);
                }
            }
            Phase::Offered => {
                match s.staged {
                    false => actions.push(Action::Copy),
                    true if !self.on(Rule::Serial) => actions.push(Action::Late),
                    true => {}
                }
                if s.copied == CopyState::Current
                    || (!self.on(Rule::Recheck) && s.copied == CopyState::Stale)
                {
                    actions.push(Action::Stage);
                }
                if !self.on(Rule::Checked) || s.staged {
                    actions.push(Action::Move);
                }
                actions.push(Action::Abort);
            }
            Phase::Moved => {
                if !self.on(Rule::Staged) || s.adopted {
                    actions.push(Action::Open);
                }
            }
            Phase::Aborted => {}
        }
        if !self.on(Rule::Moved) || s.phase == Phase::Moved {
            actions.push(Action::Adopt);
        }
        let begun = !matches!(s.phase, Phase::Running | Phase::Quiesced);
        if begun && (!self.on(Rule::Finished) || s.phase == Phase::Moved) {
            actions.push(Action::Finish);
        }
        // Once the cell is the target's, its daemon's end is that of any cell's.
        if s.phase != Phase::Moved {
            actions.push(Action::TargetEnds);
        }
    }

    fn next_state(&self, last: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut s = *last;
        match action {
            Action::PreCopy(state) => s.copied = state,
            Action::Late => s.copied = CopyState::Stale,
            Action::Quiesce => s.phase = Phase::Quiesced,
            Action::Take => s.taken = true,
            Action::Offer => s.phase = Phase::Offered,
            Action::Copy => s.copied = CopyState::Current,
            Action::Stage => s.staged = true,
            Action::Move => s.phase = Phase::Moved,
            Action::Abort => s.phase = Phase::Aborted,
            Action::TargetEnds => {
                (s.copied, s.staged, s.adopted) = (CopyState::Missing, false, false);
            }
            Action::Adopt => s.adopted = true,
            Action::Open => s.opened = true,
            Action::Finish => s.finished = true,
        }
        Some(s)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("Continuity", |_, s: &State| s.continuity()),
            Property::always("Whole", |_, s: &State| s.whole()),
            Property::always("Exclusive", |_, s: &State| s.exclusive()),
            Property::always("OpensWhole", |_, s: &State| s.opens_whole()),
            Property::always("Kept", |_, s: &State| s.kept()),
        ]
    }
}

pub fn run_all(threads: usize) {
    let (unique, _) = check_intact(CellHandoverModel::INTACT, threads);
    assert_eq!(unique, 55);

    let mutations: &[(&str, Rule, &'static str, fn(&CellHandoverModel, &State) -> bool)] = &[
        ("cell-handover/NoMoved", Rule::Moved, "Exclusive", |_, s| s.exclusive()),
        ("cell-handover/NoCommit", Rule::Commit, "Continuity", |_, s| s.continuity()),
        ("cell-handover/NoChecked", Rule::Checked, "Whole", |_, s| s.whole()),
        ("cell-handover/NoFinished", Rule::Finished, "Kept", |_, s| s.kept()),
        ("cell-handover/NoRecheck", Rule::Recheck, "Whole", |_, s| s.whole()),
        ("cell-handover/NoSerial", Rule::Serial, "Whole", |_, s| s.whole()),
        ("cell-handover/NoStaged", Rule::Staged, "OpensWhole", |_, s| s.opens_whole()),
        ("cell-handover/NoWriter", Rule::Writer, "Continuity", |_, s| s.continuity()),
    ];
    for &(label, rule, prop, pred) in mutations {
        check_mutation(label, CellHandoverModel { omit: Some(rule) }, prop, pred, threads);
    }

    let witnesses: &[(&str, &'static str, fn(&CellHandoverModel, &State) -> bool)] = &[
        ("cell-handover/ReachesAbort", "ReachesAbort", |_, s| s.phase == Phase::Aborted),
        ("cell-handover/ReachesAdvance", "ReachesAdvance", |_, s| {
            s.phase == Phase::Moved && s.index == 2
        }),
        // Before the target adopted its copy, too, which it has whole by then.
        ("cell-handover/ReachesFinish", "ReachesFinish", |_, s| s.finished && !s.adopted),
        ("cell-handover/ReachesOpening", "ReachesOpening", |_, s| s.opened),
        ("cell-handover/ReachesStaleStage", "ReachesStaleStage", |_, s| {
            s.phase == Phase::Offered && s.copied == CopyState::Stale
        }),
        ("cell-handover/ReachesTake", "ReachesTake", |_, s| s.taken),
    ];
    for &(label, name, pred) in witnesses {
        check_reaches(label, CellHandoverModel::INTACT, name, pred, threads);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_handover_model_and_mutations_hold() {
        run_all(crate::check::default_threads());
    }
}
