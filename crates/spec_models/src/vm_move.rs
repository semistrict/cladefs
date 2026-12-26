// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Stateright model for a VM manager that moves a VM's cells, one independent write each.
//!
//! No write moves several cells, so a move that stops part way leaves some on each host. The manager
//! then goes on, or brings the moved ones back, as `docs/operating.md` tells it to. What this model
//! holds is that either way ends, and that the VM never runs with its cells on two hosts. `handover`
//! has what makes each cell's own move safe; here it is one step.

use stateright::{Model, Property};

use crate::check::{check_intact, check_mutation, check_reaches};
use crate::liveness::{Fairness, StateGraph};

const CELLS: usize = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Rules {
    /// Every cell is staged on the other host before the first one moves.
    pub stages_all_first: bool,
    /// The VM starts only where every head says that its cell is.
    pub starts_where_all_are: bool,
    /// A manager that starts again reads the heads, rather than take the move for not begun.
    pub reads_heads: bool,
}

impl Rules {
    pub const ALL: Self =
        Self { stages_all_first: true, starts_where_all_are: true, reads_heads: true };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct VmMoveModel {
    pub max_failures: u8,
    pub max_restarts: u8,
    pub rules: Rules,
}

impl VmMoveModel {
    pub const DEFAULT: Self = Self { max_failures: 2, max_restarts: 2, rules: Rules::ALL };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Side {
    Source,
    Target,
}

impl Side {
    fn other(self) -> Self {
        match self {
            Self::Source => Self::Target,
            Self::Target => Self::Source,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Cell {
    /// Where its head says it is.
    pub at: Side,
    /// Closed and offered, with its copy staged on the other host.
    pub staged: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct State {
    pub cells: [Cell; CELLS],
    /// Where the manager brings the cells; it forgets this when it stops.
    pub toward: Option<Side>,
    pub runs: Option<Side>,
    pub failures: u8,
    pub restarts: u8,
    /// The first cell moved while another's copy was still to be pulled.
    pub moved_unstaged: bool,
}

impl State {
    fn split(&self) -> bool {
        self.cells.iter().any(|c| c.at != self.cells[0].at)
    }

    pub fn never_runs_split(&self) -> bool {
        self.runs.is_none_or(|side| self.cells.iter().all(|c| c.at == side))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Action {
    /// The manager stops the VM to move it, or goes on with a move it finds part way.
    Decide(Side),
    Stage(usize),
    Move(usize),
    /// A cell's plan dies: its source reopened it, or a copy or a write failed.
    Fail(usize),
    ManagerRestarts,
    StartVm(Side),
}

impl Model for VmMoveModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<State> {
        vec![State {
            cells: [Cell { at: Side::Source, staged: false }; CELLS],
            toward: None,
            runs: Some(Side::Source),
            failures: 0,
            restarts: 0,
            moved_unstaged: false,
        }]
    }

    fn actions(&self, s: &State, actions: &mut Vec<Action>) {
        match s.toward {
            // Forward or back, either will do; a VM that runs is moved off the source once.
            None if s.runs.is_none() => {
                actions.push(Action::Decide(Side::Source));
                actions.push(Action::Decide(Side::Target));
                if !self.rules.reads_heads {
                    actions.push(Action::StartVm(Side::Source));
                }
            }
            None if s.runs == Some(Side::Source) => actions.push(Action::Decide(Side::Target)),
            None => {}
            Some(to) => {
                let left = |c: &Cell| c.at != to;
                for (c, cell) in s.cells.iter().enumerate().filter(|(_, c)| left(c)) {
                    if !cell.staged {
                        actions.push(Action::Stage(c));
                    } else if !self.rules.stages_all_first
                        || s.cells.iter().filter(|c| left(c)).all(|c| c.staged)
                    {
                        actions.push(Action::Move(c));
                    }
                    if cell.staged && s.failures < self.max_failures {
                        actions.push(Action::Fail(c));
                    }
                }
                if !s.cells.iter().any(left) || !self.rules.starts_where_all_are {
                    actions.push(Action::StartVm(to));
                }
            }
        }
        if s.restarts < self.max_restarts {
            actions.push(Action::ManagerRestarts);
        }
    }

    fn next_state(&self, last: &State, action: Action) -> Option<State> {
        let mut s = *last;
        match action {
            Action::Decide(to) => {
                s.toward = Some(to);
                s.runs = None;
                // A copy staged for a move the other way is no plan's.
                for c in s.cells.iter_mut().filter(|c| c.at == to) {
                    c.staged = false;
                }
            }
            Action::Stage(c) => s.cells[c].staged = true,
            Action::Move(c) => {
                let to = s.cells[c].at.other();
                s.moved_unstaged |= s.cells.iter().any(|c| c.at != to && !c.staged);
                s.cells[c] = Cell { at: to, staged: false };
            }
            Action::Fail(c) => {
                s.failures += 1;
                s.cells[c].staged = false;
            }
            Action::ManagerRestarts => {
                s.restarts += 1;
                s.toward = None;
            }
            Action::StartVm(side) => {
                s.toward = None;
                s.runs = Some(side);
            }
        }
        Some(s)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("NeverRunsSplit", |_, s: &State| s.never_runs_split()),
            Property::always("StagedBeforeFirstMove", |_, s: &State| !s.moved_unstaged),
        ]
    }
}

/// The manager is started again and finishes what it finds; it doesn't change its mind for ever.
fn manager() -> Fairness<State, Action> {
    Fairness::new()
        .wf(|_, a| matches!(a, Action::Decide(_)))
        .wf(|_, a| matches!(a, Action::Stage(_)))
        .wf(|_, a| matches!(a, Action::Move(_)))
        .wf(|_, a| matches!(a, Action::StartVm(_)))
}

pub fn run_all(threads: usize) {
    const DEFAULT: VmMoveModel = VmMoveModel::DEFAULT;
    check_intact(DEFAULT, threads);

    let split: fn(&VmMoveModel, &State) -> bool = |_, s| s.never_runs_split();
    for (label, rules, name, holds) in [
        (
            "vm_move/StartsBeforeAllMoved",
            Rules { starts_where_all_are: false, ..Rules::ALL },
            "NeverRunsSplit",
            split,
        ),
        (
            "vm_move/ForgetsMove",
            Rules { reads_heads: false, ..Rules::ALL },
            "NeverRunsSplit",
            split,
        ),
        (
            "vm_move/MovesBeforeAllStaged",
            Rules { stages_all_first: false, ..Rules::ALL },
            "StagedBeforeFirstMove",
            |_, s| !s.moved_unstaged,
        ),
    ] {
        check_mutation(label, VmMoveModel { rules, ..DEFAULT }, name, holds, threads);
    }

    let witnesses: [(&str, &'static str, fn(&VmMoveModel, &State) -> bool); 2] = [
        ("vm_move/ReachesForwardAfterFailure", "ForwardAfterFailure", |_, s| {
            s.failures > 0 && s.restarts > 0 && s.runs == Some(Side::Target)
        }),
        ("vm_move/ReachesSplitTowardSource", "SplitTowardSource", |_, s| {
            s.split() && s.toward == Some(Side::Source)
        }),
    ];
    for (label, name, witness) in witnesses {
        check_reaches(label, DEFAULT, name, witness, threads);
    }

    let graph = StateGraph::build(&DEFAULT, &manager());
    for (from, runs) in [("forward", Side::Target), ("back", Side::Source)] {
        let result = graph
            .check_leads_to(move |s| s.split() && s.toward == Some(runs), |s| s.runs.is_some());
        assert!(!result.violated, "vm_move: a split VM reconciled {from} must run again");
    }
    let abandoned = StateGraph::build(&DEFAULT, &Fairness::new());
    assert!(abandoned.check_leads_to(State::split, |s| s.runs.is_some()).violated);
}
