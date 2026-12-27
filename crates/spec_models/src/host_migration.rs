// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Moving the VMs of a host that is to retire: each of a VM's cells by a hand-over of its own, all
//! at the same time, its RAM by post-copy, and the host retired once every VM has moved. The first
//! of the two VMs has two cells, modeled step by step, and the second's are one step.

use stateright::{Model, Property, Representative};

use crate::check::{check_intact_sym, check_mutation, check_reaches};

const NUM_CELLS: usize = 2;
const NUM_VMS: u8 = 2;

const VM1: u8 = 1 << 0;
const VM2: u8 = 1 << 1;
const VM3: u8 = 1 << 2;
const ALL_VMS: u8 = VM1 | VM2;

const fn vm_bit(v: u8) -> u8 {
    1u8 << v
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Rule {
    /// A VM is finished by its own receipt.
    Own,
    /// A cell is reserved from the writer that was quiesced.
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
    /// A cell's move is finished once it is installed.
    Installed,
    /// A VM has moved once each of its cells' moves is finished.
    EachCell,
    /// A receipt is given for the RAM received.
    Bound,
    AllRam,
    Sealed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct HostMigrationModel {
    pub omit: Option<Rule>,
}

impl HostMigrationModel {
    pub const INTACT: Self = Self { omit: None };

    fn on(self, rule: Rule) -> bool {
        self.omit != Some(rule)
    }
}

/// How far a cell's hand-over is. [`Phase::Accepted`] and [`Phase::Aborted`] are one write of its
/// head each, which decides the hand-over and says whose the cell is.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub enum Phase {
    Running,
    Quiesced,
    Reserved,
    Accepted,
    Aborted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub enum CopyState {
    Missing,
    Stale,
    Current,
}

/// One of the first VM's cells.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct Cell {
    pub phase: Phase,
    /// Another writer took it since it was quiesced.
    pub taken: bool,
    pub copied: CopyState,
    pub synced: bool,
    pub installed: bool,
    /// Opened on the target.
    pub opened: bool,
    /// `FinishVmMigration` was answered for it.
    pub finished: bool,
}

impl Cell {
    const RUNNING: Self = Self {
        phase: Phase::Running,
        taken: false,
        copied: CopyState::Missing,
        synced: false,
        installed: false,
        opened: false,
        finished: false,
    };

    /// Whether the target has all of it.
    fn whole(&self) -> bool {
        self.synced && self.copied == CopyState::Current
    }

    fn moved(&self) -> bool {
        self.phase == Phase::Accepted && self.installed && self.whole()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct State {
    pub cells: [Cell; NUM_CELLS],
    /// The last commit the closed cells' logs reach: 1 is the quiesced one.
    pub recovered: u8,
    pub ram: u8,
    pub receipts: u8,
    /// The second VM's cells are installed.
    pub ready: bool,
    pub done: u8,
    pub sealed: bool,
    pub retired: bool,
    pub live: u8,
}

/// The cells differ in nothing.
impl Representative for State {
    fn representative(&self) -> Self {
        let mut cells = self.cells;
        cells.sort_unstable();
        Self { cells, ..*self }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Action {
    PreCopy(usize, CopyState),
    Late(usize),
    Quiesce(usize),
    Take(usize),
    Reserve(usize),
    Copy(usize),
    Sync(usize),
    Accept(usize),
    Abort(usize),
    Restart,
    Install(usize),
    Open(usize),
    Drain(u8),
    Receipt(u8),
    SecondInstall,
    FinishCell(usize),
    FinishSecond,
    Stop(u8),
    Finish,
    Admit,
}

impl State {
    pub fn continuity(&self) -> bool {
        self.cells.iter().all(|cell| {
            matches!(cell.phase, Phase::Running | Phase::Quiesced)
                || (!cell.taken && self.recovered >= 1)
        })
    }

    pub fn durable(&self) -> bool {
        self.cells.iter().all(|cell| cell.phase != Phase::Accepted || cell.whole())
    }

    pub fn exclusive(&self) -> bool {
        self.cells.iter().all(|cell| !cell.installed || cell.phase == Phase::Accepted)
    }

    /// The target opens no cell without what it staged of it: the bucket lacks what the source had
    /// not uploaded.
    pub fn opens_whole(&self) -> bool {
        self.cells.iter().all(|cell| !cell.opened || cell.installed)
    }

    pub fn independent(&self) -> bool {
        (self.done & !self.ram) == 0
            && ((self.done & VM1) == 0 || self.cells.iter().all(Cell::moved))
            && ((self.done & VM2) == 0 || self.ready)
            && (!self.retired || (self.done == ALL_VMS && self.live == 0))
    }
}

impl Model for HostMigrationModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<Self::State> {
        (0u8..=2)
            .map(|recovered| State {
                cells: [Cell::RUNNING; NUM_CELLS],
                recovered,
                ram: 0,
                receipts: 0,
                ready: false,
                done: 0,
                sealed: false,
                retired: false,
                live: ALL_VMS,
            })
            .collect()
    }

    fn actions(&self, s: &Self::State, actions: &mut Vec<Self::Action>) {
        let has_receipt = |v: u8| match self.on(Rule::Own) {
            true => (s.receipts & vm_bit(v)) != 0,
            false => s.receipts != 0,
        };
        for (c, cell) in s.cells.iter().enumerate() {
            match cell.phase {
                Phase::Running => {
                    for state in [CopyState::Current, CopyState::Stale, CopyState::Missing] {
                        actions.push(Action::PreCopy(c, state));
                    }
                    actions.push(Action::Quiesce(c));
                }
                Phase::Quiesced => {
                    actions.push(Action::Take(c));
                    if (!self.on(Rule::Writer) || !cell.taken)
                        && (!self.on(Rule::Commit) || s.recovered >= 1)
                    {
                        actions.push(Action::Reserve(c));
                    }
                }
                Phase::Reserved => {
                    match cell.synced {
                        false => actions.push(Action::Copy(c)),
                        true if !self.on(Rule::Serial) => actions.push(Action::Late(c)),
                        true => {}
                    }
                    if cell.copied != CopyState::Missing
                        && (!self.on(Rule::Recheck) || cell.copied == CopyState::Current)
                    {
                        actions.push(Action::Sync(c));
                    }
                    let complete = cell.copied != CopyState::Missing;
                    if (!self.on(Rule::Complete) || complete)
                        && (!self.on(Rule::Synced) || !complete || cell.synced)
                    {
                        actions.push(Action::Accept(c));
                    }
                    actions.push(Action::Abort(c));
                }
                Phase::Accepted => {
                    if !self.on(Rule::Staged) || cell.installed {
                        actions.push(Action::Open(c));
                    }
                }
                Phase::Aborted => {}
            }
            if !self.on(Rule::Accepted) || cell.phase == Phase::Accepted {
                actions.push(Action::Install(c));
            }
            let installed = cell.phase == Phase::Accepted && cell.installed;
            if (s.live & VM1) != 0 && has_receipt(0) && (!self.on(Rule::Installed) || installed) {
                actions.push(Action::FinishCell(c));
            }
        }

        actions.push(Action::Restart);
        actions.push(Action::SecondInstall);
        if s.done != 0 && (!self.on(Rule::AllRam) || (s.live == 0 && s.done == ALL_VMS)) {
            actions.push(Action::Finish);
        }
        if !s.sealed {
            actions.push(Action::Admit);
        }
        if (s.live & VM2) != 0 && has_receipt(1) && (!self.on(Rule::Installed) || s.ready) {
            actions.push(Action::FinishSecond);
        }
        for v in 0..NUM_VMS {
            actions.push(Action::Drain(v));
            if !self.on(Rule::Bound) || (s.ram & vm_bit(v)) != 0 {
                actions.push(Action::Receipt(v));
            }
            if (s.done & vm_bit(v)) != 0 {
                actions.push(Action::Stop(v));
            }
        }
    }

    fn next_state(&self, last: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut s = *last;
        match action {
            Action::PreCopy(c, state) => s.cells[c].copied = state,
            Action::Late(c) => s.cells[c].copied = CopyState::Stale,
            Action::Quiesce(c) => s.cells[c].phase = Phase::Quiesced,
            Action::Take(c) => s.cells[c].taken = true,
            Action::Reserve(c) => s.cells[c].phase = Phase::Reserved,
            Action::Copy(c) => s.cells[c].copied = CopyState::Current,
            Action::Sync(c) => s.cells[c].synced = true,
            Action::Accept(c) => s.cells[c].phase = Phase::Accepted,
            Action::Abort(c) => s.cells[c].phase = Phase::Aborted,
            Action::Restart => {
                for cell in s.cells.iter_mut().filter(|cell| !cell.synced) {
                    cell.copied = CopyState::Missing;
                }
            }
            Action::Install(c) => s.cells[c].installed = true,
            Action::Open(c) => s.cells[c].opened = true,
            Action::Drain(v) => s.ram |= vm_bit(v),
            Action::Receipt(v) => s.receipts |= vm_bit(v),
            Action::SecondInstall => s.ready = true,
            Action::FinishCell(c) => {
                s.cells[c].finished = true;
                if !self.on(Rule::EachCell) || s.cells.iter().all(|cell| cell.finished) {
                    s.done |= VM1;
                }
            }
            Action::FinishSecond => s.done |= VM2,
            Action::Stop(v) => s.live &= !vm_bit(v),
            Action::Finish => {
                s.sealed = self.on(Rule::Sealed);
                s.retired = true;
            }
            Action::Admit => s.live |= VM3,
        }
        Some(s)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("Continuity", |_, s: &State| s.continuity()),
            Property::always("Durable", |_, s: &State| s.durable()),
            Property::always("Exclusive", |_, s: &State| s.exclusive()),
            Property::always("OpensWhole", |_, s: &State| s.opens_whole()),
            Property::always("Independent", |_, s: &State| s.independent()),
        ]
    }
}

pub fn run_all(threads: usize) {
    let (unique, _) = check_intact_sym(HostMigrationModel::INTACT, threads);
    assert_eq!(unique, 23_798);

    let mutations: &[(&str, Rule, &'static str, fn(&HostMigrationModel, &State) -> bool)] = &[
        ("host-migration/NoAccepted", Rule::Accepted, "Exclusive", |_, s| s.exclusive()),
        ("host-migration/NoAllRAM", Rule::AllRam, "Independent", |_, s| s.independent()),
        ("host-migration/NoBound", Rule::Bound, "Independent", |_, s| s.independent()),
        ("host-migration/NoCommit", Rule::Commit, "Continuity", |_, s| s.continuity()),
        ("host-migration/NoComplete", Rule::Complete, "Durable", |_, s| s.durable()),
        ("host-migration/NoEachCell", Rule::EachCell, "Independent", |_, s| s.independent()),
        ("host-migration/NoInstalled", Rule::Installed, "Independent", |_, s| s.independent()),
        ("host-migration/NoOwn", Rule::Own, "Independent", |_, s| s.independent()),
        ("host-migration/NoRecheck", Rule::Recheck, "Durable", |_, s| s.durable()),
        ("host-migration/NoSealed", Rule::Sealed, "Independent", |_, s| s.independent()),
        ("host-migration/NoSerial", Rule::Serial, "Durable", |_, s| s.durable()),
        ("host-migration/NoStaged", Rule::Staged, "OpensWhole", |_, s| s.opens_whole()),
        ("host-migration/NoSynced", Rule::Synced, "Durable", |_, s| s.durable()),
        ("host-migration/NoWriter", Rule::Writer, "Continuity", |_, s| s.continuity()),
    ];
    for &(label, rule, prop, pred) in mutations {
        check_mutation(label, HostMigrationModel { omit: Some(rule) }, prop, pred, threads);
    }

    let witnesses: &[(&str, &'static str, fn(&HostMigrationModel, &State) -> bool)] = &[
        ("host-migration/ReachesAbort", "ReachesAbort", |_, s| {
            s.cells.iter().all(|cell| cell.phase == Phase::Aborted)
        }),
        ("host-migration/ReachesAdvance", "ReachesAdvance", |_, s| s.retired && s.recovered == 2),
        ("host-migration/ReachesEarlyRelease", "ReachesEarlyRelease", |_, s| {
            s.done == VM1 && s.live == VM2 && s.ram == VM1 && !s.ready
        }),
        ("host-migration/ReachesOpening", "ReachesOpening", |_, s| s.cells[0].opened),
        ("host-migration/ReachesOtherRelease", "ReachesOtherRelease", |_, s| {
            s.done == VM2
                && s.live == VM1
                && s.ram == VM2
                && s.cells.iter().all(|cell| cell.phase == Phase::Running)
        }),
        // A VM left with a cell on each host, which its manager moves back.
        ("host-migration/ReachesParted", "ReachesParted", |_, s| {
            s.cells[0].finished && s.cells[1].phase == Phase::Aborted && (s.done & VM1) == 0
        }),
        ("host-migration/ReachesRetirement", "ReachesRetirement", |_, s| s.retired),
        ("host-migration/ReachesStaleStage", "ReachesStaleStage", |_, s| {
            s.cells[1].phase == Phase::Reserved && s.cells[1].copied == CopyState::Stale
        }),
        ("host-migration/ReachesTake", "ReachesTake", |_, s| s.cells[0].taken),
        // One cell whole on the target, or its own already, the other's copy not begun.
        ("host-migration/ReachesVerifiedPrefix", "ReachesVerifiedPrefix", |_, s| {
            s.cells.iter().all(|cell| cell.phase == Phase::Reserved)
                && s.cells[0].synced
                && s.cells[1].copied == CopyState::Missing
        }),
    ];
    for &(label, name, pred) in witnesses {
        check_reaches(label, HostMigrationModel::INTACT, name, pred, threads);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_migration_model_and_mutations_hold() {
        run_all(crate::check::default_threads());
    }
}
