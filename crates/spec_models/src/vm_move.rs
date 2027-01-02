// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Stateright model for a VM manager that moves a VM's cells at the same time, by a plan each.
//!
//! No write moves several cells, nor does one wait for another, so a move that stops part way leaves some on each host. The manager
//! then goes on, or brings the moved ones back, as `docs/operating.md` tells it to. What this model
//! holds is that either way ends, and that the VM never runs with its cells on two hosts. `handover`
//! has what makes each cell's own move safe; here it is one step.
//!
//! A daemon that ends has none of its cells left, whatever the heads say. The manager takes the
//! persistent ones from the bucket, on the host it brings the rest to. The ephemeral one, unless it was
//! staged on the other host and still moves there, is lost, and the VM over with it.

use stateright::{Model, Property};

use crate::check::{check_intact, check_mutation, check_reaches};
use crate::liveness::{Fairness, StateGraph};

const CELLS: usize = 3;
/// The VM's ephemeral cell, as its memory is. The others are persistent.
const EPHEMERAL: usize = 0;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Rules {
    /// The VM starts only where every head says that its cell is.
    pub starts_where_all_are: bool,
    /// A manager that starts again reads the heads, rather than take the move for not begun.
    pub reads_heads: bool,
    /// A persistent cell whose daemon ended is taken from the bucket, not waited for.
    pub takes_what_ended: bool,
}

impl Rules {
    pub const ALL: Self =
        Self { starts_where_all_are: true, reads_heads: true, takes_what_ended: true };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct VmMoveModel {
    pub max_failures: u8,
    pub max_restarts: u8,
    /// Daemons that end, each with another after it.
    pub max_ends: u8,
    pub rules: Rules,
}

impl VmMoveModel {
    pub const DEFAULT: Self =
        Self { max_failures: 2, max_restarts: 2, max_ends: 1, rules: Rules::ALL };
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
    /// The daemon there has it: not one after the daemon that the head names.
    pub held: bool,
    /// Offered, with its copy staged on the other host.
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
    pub ends: u8,
}

impl State {
    fn split(&self) -> bool {
        self.cells.iter().any(|c| c.at != self.cells[0].at)
    }

    /// Whether the cells are all with the daemon on `side`.
    fn all_at(&self, side: Side) -> bool {
        self.cells.iter().all(|c| c.at == side && c.held)
    }

    /// Whether the VM's ephemeral cell is on no host, nor comes to be on one.
    fn over(&self) -> bool {
        !self.cells[EPHEMERAL].held && !self.cells[EPHEMERAL].staged
    }

    pub fn never_runs_split(&self) -> bool {
        self.runs.is_none_or(|side| self.all_at(side))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Action {
    /// The manager stops the VM to move it, or goes on with a move it finds part way.
    Decide(Side),
    Stage(usize),
    Move(usize),
    /// A cell's plan dies: its source has it back, or a copy or a write failed.
    Fail(usize),
    /// A persistent cell whose daemon ended is taken on the host the manager brings the cells to.
    Take(usize),
    DaemonEnds(Side),
    ManagerRestarts,
    StartVm(Side),
}

impl Model for VmMoveModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<State> {
        vec![State {
            cells: [Cell { at: Side::Source, held: true, staged: false }; CELLS],
            toward: None,
            runs: Some(Side::Source),
            failures: 0,
            restarts: 0,
            ends: 0,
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
                for (c, cell) in s.cells.iter().enumerate() {
                    if !cell.staged {
                        if cell.held && cell.at != to {
                            actions.push(Action::Stage(c));
                        }
                        if !cell.held && c != EPHEMERAL && self.rules.takes_what_ended {
                            actions.push(Action::Take(c));
                        }
                        continue;
                    }
                    actions.push(Action::Move(c));
                    if s.failures < self.max_failures {
                        actions.push(Action::Fail(c));
                    }
                }
                if s.all_at(to) || !self.rules.starts_where_all_are {
                    actions.push(Action::StartVm(to));
                }
            }
        }
        if s.restarts < self.max_restarts {
            actions.push(Action::ManagerRestarts);
        }
        if s.ends < self.max_ends {
            actions.extend([Side::Source, Side::Target].map(Action::DaemonEnds));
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
                s.cells[c] = Cell { at: s.cells[c].at.other(), held: true, staged: false };
            }
            Action::Fail(c) => {
                s.failures += 1;
                s.cells[c].staged = false;
            }
            Action::Take(c) => s.cells[c] = Cell { at: s.toward?, held: true, staged: false },
            Action::DaemonEnds(side) => {
                s.ends += 1;
                s.runs = s.runs.filter(|&runs| runs != side);
                for c in &mut s.cells {
                    if c.at == side {
                        c.held = false;
                    } else {
                        c.staged = false;
                    }
                }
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
        vec![Property::always("NeverRunsSplit", |_, s: &State| s.never_runs_split())]
    }
}

/// The manager is started again and finishes what it finds; it doesn't change its mind for ever.
fn manager() -> Fairness<State, Action> {
    Fairness::new()
        .wf(|_, a| matches!(a, Action::Decide(_)))
        .wf(|_, a| matches!(a, Action::Stage(_)))
        .wf(|_, a| matches!(a, Action::Move(_)))
        .wf(|_, a| matches!(a, Action::Take(_)))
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
    ] {
        // No daemon ends: a VM started on a host that lost its cells would be found before a split one.
        let model = VmMoveModel { rules, max_ends: 0, ..DEFAULT };
        check_mutation(label, model, name, holds, threads);
    }

    let witnesses: [(&str, &'static str, fn(&VmMoveModel, &State) -> bool); 4] = [
        ("vm_move/ReachesForwardAfterFailure", "ForwardAfterFailure", |_, s| {
            s.failures > 0 && s.restarts > 0 && s.runs == Some(Side::Target)
        }),
        ("vm_move/ReachesSplitTowardSource", "SplitTowardSource", |_, s| {
            s.split() && s.toward == Some(Side::Source)
        }),
        ("vm_move/ReachesForwardOnceSourceEnded", "ForwardOnceSourceEnded", |_, s| {
            s.ends > 0 && s.runs == Some(Side::Target)
        }),
        ("vm_move/ReachesOverWhileSplit", "OverWhileSplit", |_, s| s.split() && s.over()),
    ];
    for (label, name, witness) in witnesses {
        check_reaches(label, DEFAULT, name, witness, threads);
    }

    let settled = |s: &State| s.runs.is_some() || s.over();
    let graph = StateGraph::build(&DEFAULT, &manager());
    for (from, runs) in [("forward", Side::Target), ("back", Side::Source)] {
        let result = graph.check_leads_to(move |s| s.split() && s.toward == Some(runs), settled);
        assert!(!result.violated, "vm_move: a split VM reconciled {from} must run again");
    }
    let waits = Rules { takes_what_ended: false, ..Rules::ALL };
    let waits = StateGraph::build(&VmMoveModel { rules: waits, ..DEFAULT }, &manager());
    assert!(
        waits.check_leads_to(State::split, settled).violated,
        "mutation vm_move/WaitsForAnEndedDaemon must leave a split VM so"
    );
    let abandoned = StateGraph::build(&DEFAULT, &Fairness::new());
    assert!(abandoned.check_leads_to(State::split, |s| s.runs.is_some()).violated);
}
