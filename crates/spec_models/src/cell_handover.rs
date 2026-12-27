// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The hand-over of a cell to another host: its source gives it up at a commit, closed, and its
//! target copies it, syncs the copy, takes the cell by one write of its head, and installs the copy.
//! Its source removes the copy it left once the hand-over is finished.
//! A hand-over is of one cell, and shares nothing with another's, so that one cell is all there is to
//! model of a VM's.

use stateright::{Model, Property};

use crate::check::{check_intact, check_mutation, check_reaches};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Rule {
    /// The cell is reserved from the writer that was quiesced.
    Writer,
    /// Its closed log reaches the quiesced commit.
    Commit,
    /// The target takes it with all its files.
    Complete,
    /// What pre-copy left is checked against the closed cell.
    Recheck,
    /// No file of an earlier round lands once the copy was checked.
    Serial,
    /// The copy is synced before the target takes the cell.
    Synced,
    /// The target installs only a cell that is its own.
    Accepted,
    /// A cell that is the target's opens there once its stage is installed.
    Staged,
    /// The source removes its copy only of a cell that is the target's.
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

/// How far the hand-over is. [`Phase::Accepted`] and [`Phase::Aborted`] are one write of the cell's
/// head each, which decides the hand-over and says whose the cell is.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Phase {
    Running,
    Quiesced,
    Reserved,
    Accepted,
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
    /// The last commit the closed cell's log reaches: 1 is the quiesced one.
    pub recovered: u8,
    /// Another writer took it since it was quiesced.
    pub taken: bool,
    pub copied: CopyState,
    pub synced: bool,
    pub installed: bool,
    /// Opened on the target.
    pub opened: bool,
    /// The source removed its copy.
    pub finished: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Action {
    PreCopy(CopyState),
    Late,
    Quiesce,
    Take,
    Reserve,
    Copy,
    Sync,
    Accept,
    Abort,
    Restart,
    Install,
    Open,
    Finish,
}

impl State {
    /// Nothing the cell had answered for is lost as it is given up.
    pub fn continuity(&self) -> bool {
        matches!(self.phase, Phase::Running | Phase::Quiesced)
            || (!self.taken && self.recovered >= 1)
    }

    /// The target has all of the cell once it is its own.
    pub fn durable(&self) -> bool {
        self.phase != Phase::Accepted || (self.synced && self.copied == CopyState::Current)
    }

    pub fn exclusive(&self) -> bool {
        !self.installed || self.phase == Phase::Accepted
    }

    /// The target opens no cell without what it staged of it: the bucket lacks what the source had
    /// not uploaded.
    pub fn opens_whole(&self) -> bool {
        !self.opened || self.installed
    }

    /// The source has the cell for as long as it is its own.
    pub fn kept(&self) -> bool {
        !self.finished || self.phase == Phase::Accepted
    }
}

impl Model for CellHandoverModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<Self::State> {
        (0u8..=2)
            .map(|recovered| State {
                phase: Phase::Running,
                recovered,
                taken: false,
                copied: CopyState::Missing,
                synced: false,
                installed: false,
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
                if (!self.on(Rule::Writer) || !s.taken)
                    && (!self.on(Rule::Commit) || s.recovered >= 1)
                {
                    actions.push(Action::Reserve);
                }
            }
            Phase::Reserved => {
                match s.synced {
                    false => actions.push(Action::Copy),
                    true if !self.on(Rule::Serial) => actions.push(Action::Late),
                    true => {}
                }
                let complete = s.copied != CopyState::Missing;
                if complete && (!self.on(Rule::Recheck) || s.copied == CopyState::Current) {
                    actions.push(Action::Sync);
                }
                if (!self.on(Rule::Complete) || complete)
                    && (!self.on(Rule::Synced) || !complete || s.synced)
                {
                    actions.push(Action::Accept);
                }
                actions.push(Action::Abort);
            }
            Phase::Accepted => {
                if !self.on(Rule::Staged) || s.installed {
                    actions.push(Action::Open);
                }
            }
            Phase::Aborted => {}
        }
        if !self.on(Rule::Accepted) || s.phase == Phase::Accepted {
            actions.push(Action::Install);
        }
        let begun = !matches!(s.phase, Phase::Running | Phase::Quiesced);
        if begun && (!self.on(Rule::Finished) || s.phase == Phase::Accepted) {
            actions.push(Action::Finish);
        }
        actions.push(Action::Restart);
    }

    fn next_state(&self, last: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut s = *last;
        match action {
            Action::PreCopy(state) => s.copied = state,
            Action::Late => s.copied = CopyState::Stale,
            Action::Quiesce => s.phase = Phase::Quiesced,
            Action::Take => s.taken = true,
            Action::Reserve => s.phase = Phase::Reserved,
            Action::Copy => s.copied = CopyState::Current,
            Action::Sync => s.synced = true,
            Action::Accept => s.phase = Phase::Accepted,
            Action::Abort => s.phase = Phase::Aborted,
            // Of the target, which keeps what it synced alone.
            Action::Restart if !s.synced => s.copied = CopyState::Missing,
            Action::Restart => {}
            Action::Install => s.installed = true,
            Action::Open => s.opened = true,
            Action::Finish => s.finished = true,
        }
        Some(s)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("Continuity", |_, s: &State| s.continuity()),
            Property::always("Durable", |_, s: &State| s.durable()),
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
        ("cell-handover/NoAccepted", Rule::Accepted, "Exclusive", |_, s| s.exclusive()),
        ("cell-handover/NoCommit", Rule::Commit, "Continuity", |_, s| s.continuity()),
        ("cell-handover/NoComplete", Rule::Complete, "Durable", |_, s| s.durable()),
        ("cell-handover/NoFinished", Rule::Finished, "Kept", |_, s| s.kept()),
        ("cell-handover/NoRecheck", Rule::Recheck, "Durable", |_, s| s.durable()),
        ("cell-handover/NoSerial", Rule::Serial, "Durable", |_, s| s.durable()),
        ("cell-handover/NoStaged", Rule::Staged, "OpensWhole", |_, s| s.opens_whole()),
        ("cell-handover/NoSynced", Rule::Synced, "Durable", |_, s| s.durable()),
        ("cell-handover/NoWriter", Rule::Writer, "Continuity", |_, s| s.continuity()),
    ];
    for &(label, rule, prop, pred) in mutations {
        check_mutation(label, CellHandoverModel { omit: Some(rule) }, prop, pred, threads);
    }

    let witnesses: &[(&str, &'static str, fn(&CellHandoverModel, &State) -> bool)] = &[
        ("cell-handover/ReachesAbort", "ReachesAbort", |_, s| s.phase == Phase::Aborted),
        ("cell-handover/ReachesAdvance", "ReachesAdvance", |_, s| {
            s.phase == Phase::Accepted && s.recovered == 2
        }),
        // Before the target installed its copy, too, which is on its disk by then.
        ("cell-handover/ReachesFinish", "ReachesFinish", |_, s| s.finished && !s.installed),
        ("cell-handover/ReachesOpening", "ReachesOpening", |_, s| s.opened),
        ("cell-handover/ReachesStaleStage", "ReachesStaleStage", |_, s| {
            s.phase == Phase::Reserved && s.copied == CopyState::Stale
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
