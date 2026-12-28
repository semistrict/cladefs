// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Trace validation for Stateright protocol models (Specular / OmniLink style).
//!
//! Validates real implementation execution traces against any [`stateright::Model`]:
//! - **Category A ([`check_trace`])**: totally ordered event sequence (e.g., deterministic
//!   `madsim` or Shuttle runs), matching each event to enabled model actions and checking every
//!   observable post-state field against the implementation snapshot.
//! - **Category B ([`check_timebox_trace`])**: per-thread `[start, end]` interval traces for
//!   lock-free / multithreaded code without mutex probe effects; explores all linearizations
//!   permitted by `ViablePIDs` partial-order intervals.
//! - **Bounded silent actions**: bridges unobserved internal/environmental transitions while
//!   checking every step against `Model::actions` and `Model::properties` (`Always` invariants),
//!   catching both spec drift and real implementation defects.
//! - **[`TraceCoverage`]**: tracks which model actions with code counterparts are actually hit
//!   by accepted traces (distinguishing real observed emissions from silent steps).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::{self, Debug, Display};
use std::hash::Hash;

use stateright::{Expectation, Model, Property};

/// Maps recorded implementation events onto a Stateright [`Model`] and validates observable
/// post-state fields on every transition.
pub trait TraceAdapter<M: Model> {
    type Event: Debug;

    /// Initial model states for this trace (defaults to `model.init_states()`).
    fn init_states(&self, model: &M) -> Vec<M::State> {
        model.init_states()
    }

    /// Emits candidate model actions that could correspond to `event` from `state`.
    ///
    /// Every candidate is checked against `model.actions(state, ...)` so an adapter can never
    /// bypass the base model's preconditions.
    fn match_event(
        &self,
        model: &M,
        state: &M::State,
        event: &Self::Event,
        candidates: &mut Vec<M::Action>,
    );

    /// Validates every observable post-state field modified by `action` against the snapshot
    /// captured from the real implementation in `event`.
    fn validate_post_state(
        &self,
        model: &M,
        prev: &M::State,
        action: &M::Action,
        next: &M::State,
        event: &Self::Event,
    ) -> Result<(), String>;

    /// Optional constrained silent actions (unobserved internal or environmental transitions)
    /// allowed before consuming `next_event` (`None` once all observed events are consumed).
    ///
    /// Every silent action is checked against `model.actions(state, ...)` and capped by
    /// [`Self::max_silent_per_event`].
    fn silent_actions(
        &self,
        _model: &M,
        _state: &M::State,
        _next_event: Option<&Self::Event>,
        _actions: &mut Vec<M::Action>,
    ) {
    }

    /// Maximum consecutive silent steps allowed between two observed events.
    fn max_silent_per_event(&self) -> usize {
        4
    }

    /// Maximum distinct `(state, cursor)` nodes explored before aborting a trace search.
    fn max_states(&self) -> usize {
        100_000
    }

    /// Stable human-readable label for `action` used by [`TraceCoverage`] and diagnostics.
    fn action_label(&self, _action: &M::Action) -> &'static str {
        "unknown"
    }
}

/// One transition along a validated (or partial) trace path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Step<S, A> {
    /// Index of the observed event consumed (`None` for a silent step).
    pub event_index: Option<usize>,
    /// Thread ID for Category B timebox traces (`None` for Category A).
    pub tid: Option<usize>,
    pub action: A,
    pub silent: bool,
    pub state: S,
}

/// Result of a trace accepted from its first event through its last.
#[derive(Clone, Debug)]
pub struct TraceReport<S, A> {
    pub steps: Vec<Step<S, A>>,
    pub final_state: S,
    pub states_explored: usize,
    pub silent_steps: usize,
    pub events_matched: usize,
}

/// Why one candidate action failed at the high-water mark of a rejected trace.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AttemptFailure<A> {
    InitInvariantViolated { property: &'static str },
    NoCandidates,
    NotEnabled { action: A },
    NextStateNone { action: A },
    OutOfBoundary { action: A },
    PostStateMismatch { action: A, reason: String },
    InvariantViolated { action: A, property: &'static str },
    SearchBudgetExceeded { limit: usize },
}

/// Diagnostic report when no valid execution of `model` consumes the entire trace.
#[derive(Clone, Debug)]
pub struct TraceMismatch<S, A> {
    /// Highest number of observed events consumed by any path (`0..=trace_len`).
    pub failed_at: usize,
    pub trace_len: usize,
    pub event_debug: String,
    pub states_explored: usize,
    /// Distinct model states that reached `failed_at`.
    pub frontier_states: Vec<S>,
    /// Detailed failure reasons recorded at `failed_at`.
    pub failures: Vec<AttemptFailure<A>>,
    /// One concrete path reaching `failed_at`.
    pub best_path: Vec<Step<S, A>>,
}

impl<S: Debug, A: Debug> Display for TraceMismatch<S, A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "trace mismatch at event {}/{} (explored {} states):",
            self.failed_at, self.trace_len, self.states_explored
        )?;
        writeln!(f, "  event: {}", self.event_debug)?;
        writeln!(f, "  frontier states ({}):", self.frontier_states.len())?;
        for (i, state) in self.frontier_states.iter().take(3).enumerate() {
            writeln!(f, "    [{i}] {state:?}")?;
        }
        writeln!(f, "  failures ({}):", self.failures.len())?;
        for fail in self.failures.iter().take(8) {
            writeln!(f, "    - {fail:?}")?;
        }
        writeln!(f, "  path to high-water mark ({} steps):", self.best_path.len())?;
        for (i, step) in self.best_path.iter().enumerate() {
            let kind = if step.silent { "silent" } else { "event" };
            writeln!(f, "    [{i}] {kind}({:?}): {:?}", step.event_index, step.action)?;
        }
        Ok(())
    }
}

impl<S: Debug, A: Debug> std::error::Error for TraceMismatch<S, A> {}

/// Checks all `Expectation::Always` properties registered on `model`.
fn check_always_properties<M: Model>(
    model: &M,
    props: &[Property<M>],
    state: &M::State,
) -> Result<(), &'static str> {
    for prop in props {
        if prop.expectation == Expectation::Always && !(prop.condition)(model, state) {
            return Err(prop.name);
        }
    }
    Ok(())
}

/// Validates a totally ordered Category A trace against `model` using `adapter`.
///
/// Explores all enabled transitions matching each trace event (plus bounded silent steps) via
/// BFS, checking every post-state with [`TraceAdapter::validate_post_state`] and every
/// `Expectation::Always` safety invariant of `model`. Returns `Ok(TraceReport)` only when an
/// execution consumes every event in `trace`.
pub fn check_trace<M, A>(
    model: &M,
    adapter: &A,
    trace: &[A::Event],
) -> Result<TraceReport<M::State, M::Action>, TraceMismatch<M::State, M::Action>>
where
    M: Model,
    M::State: Clone + Debug + Eq + Hash,
    M::Action: Clone + Debug + PartialEq,
    A: TraceAdapter<M>,
{
    let props = model.properties();
    let max_silent = adapter.max_silent_per_event();
    let max_states = adapter.max_states();

    struct Node<S, Act> {
        state: S,
        cursor: usize,
        silent_run: usize,
        parent: Option<usize>,
        via: Option<Step<S, Act>>,
    }

    let mut nodes: Vec<Node<M::State, M::Action>> = Vec::new();
    let mut visited: HashSet<(M::State, usize)> = HashSet::new();
    let mut queue: VecDeque<usize> = VecDeque::new();

    for init in adapter.init_states(model) {
        if let Err(property) = check_always_properties(model, &props, &init) {
            return Err(TraceMismatch {
                failed_at: 0,
                trace_len: trace.len(),
                event_debug: trace.first().map_or_else(|| "<empty>".into(), |e| format!("{e:?}")),
                states_explored: 1,
                frontier_states: vec![init],
                failures: vec![AttemptFailure::InitInvariantViolated { property }],
                best_path: Vec::new(),
            });
        }
        if visited.insert((init.clone(), 0)) {
            let idx = nodes.len();
            nodes.push(Node { state: init, cursor: 0, silent_run: 0, parent: None, via: None });
            queue.push_back(idx);
        }
    }

    let reconstruct = |nodes: &[Node<M::State, M::Action>], mut idx: usize| {
        let mut steps = Vec::new();
        while let Some(parent) = nodes[idx].parent {
            if let Some(step) = nodes[idx].via.clone() {
                steps.push(step);
            }
            idx = parent;
        }
        steps.reverse();
        steps
    };

    let mut max_cursor: usize = 0;
    let mut best_node: usize = 0;
    let mut frontier_states: Vec<M::State> = Vec::new();
    let mut failures: Vec<AttemptFailure<M::Action>> = Vec::new();
    let mut budget_hit = false;

    let mut enabled_buf = Vec::new();
    let mut cand_buf = Vec::new();
    let mut silent_buf = Vec::new();

    while let Some(idx) = queue.pop_front() {
        let cursor = nodes[idx].cursor;
        let silent_run = nodes[idx].silent_run;
        let state = nodes[idx].state.clone();

        if cursor == trace.len() {
            let steps = reconstruct(&nodes, idx);
            let silent_steps = steps.iter().filter(|s| s.silent).count();
            return Ok(TraceReport {
                steps,
                final_state: state,
                states_explored: nodes.len(),
                silent_steps,
                events_matched: trace.len(),
            });
        }

        if cursor > max_cursor {
            max_cursor = cursor;
            best_node = idx;
            frontier_states.clear();
            failures.clear();
        }
        if cursor == max_cursor && !frontier_states.contains(&state) {
            frontier_states.push(state.clone());
        }

        enabled_buf.clear();
        model.actions(&state, &mut enabled_buf);

        // 1. Try matching trace[cursor].
        let event = &trace[cursor];
        cand_buf.clear();
        adapter.match_event(model, &state, event, &mut cand_buf);
        if cand_buf.is_empty() && cursor == max_cursor {
            failures.push(AttemptFailure::NoCandidates);
        }
        for action in cand_buf.iter().cloned() {
            if !enabled_buf.contains(&action) {
                if cursor == max_cursor {
                    failures.push(AttemptFailure::NotEnabled { action });
                }
                continue;
            }
            let Some(next) = model.next_state(&state, action.clone()) else {
                if cursor == max_cursor {
                    failures.push(AttemptFailure::NextStateNone { action });
                }
                continue;
            };
            if !model.within_boundary(&next) {
                if cursor == max_cursor {
                    failures.push(AttemptFailure::OutOfBoundary { action });
                }
                continue;
            }
            if let Err(reason) = adapter.validate_post_state(model, &state, &action, &next, event) {
                if cursor == max_cursor {
                    failures.push(AttemptFailure::PostStateMismatch { action, reason });
                }
                continue;
            }
            if let Err(property) = check_always_properties(model, &props, &next) {
                if cursor == max_cursor {
                    failures.push(AttemptFailure::InvariantViolated { action, property });
                }
                continue;
            }
            let next_cursor = cursor + 1;
            if visited.insert((next.clone(), next_cursor)) {
                if nodes.len() >= max_states {
                    budget_hit = true;
                    break;
                }
                let next_idx = nodes.len();
                let step = Step {
                    event_index: Some(cursor),
                    tid: None,
                    action,
                    silent: false,
                    state: next.clone(),
                };
                nodes.push(Node {
                    state: next,
                    cursor: next_cursor,
                    silent_run: 0,
                    parent: Some(idx),
                    via: Some(step),
                });
                queue.push_back(next_idx);
            }
        }
        if budget_hit {
            break;
        }

        // 2. Try bounded silent actions without advancing cursor.
        if silent_run < max_silent {
            silent_buf.clear();
            adapter.silent_actions(model, &state, Some(event), &mut silent_buf);
            for action in silent_buf.iter().cloned() {
                if !enabled_buf.contains(&action) {
                    continue;
                }
                let Some(next) = model.next_state(&state, action.clone()) else {
                    continue;
                };
                if !model.within_boundary(&next) {
                    continue;
                }
                if check_always_properties(model, &props, &next).is_err() {
                    continue;
                }
                if visited.insert((next.clone(), cursor)) {
                    if nodes.len() >= max_states {
                        budget_hit = true;
                        break;
                    }
                    let next_idx = nodes.len();
                    let step = Step {
                        event_index: None,
                        tid: None,
                        action,
                        silent: true,
                        state: next.clone(),
                    };
                    nodes.push(Node {
                        state: next,
                        cursor,
                        silent_run: silent_run + 1,
                        parent: Some(idx),
                        via: Some(step),
                    });
                    queue.push_back(next_idx);
                }
            }
        }
        if budget_hit {
            break;
        }
    }

    if budget_hit {
        failures.push(AttemptFailure::SearchBudgetExceeded { limit: max_states });
    }
    let event_debug =
        trace.get(max_cursor).map_or_else(|| "<end of trace>".into(), |e| format!("{e:?}"));
    let best_path = if nodes.is_empty() { Vec::new() } else { reconstruct(&nodes, best_node) };
    Err(TraceMismatch {
        failed_at: max_cursor,
        trace_len: trace.len(),
        event_debug,
        states_explored: nodes.len(),
        frontier_states,
        failures,
        best_path,
    })
}

/// One timebox-stamped event emitted by a single thread (Category B / OmniLink pattern).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TimedEvent<E> {
    pub tid: usize,
    /// Monotonic or cycle-counter timestamp recorded just BEFORE the critical operation.
    pub start: u64,
    /// Monotonic or cycle-counter timestamp recorded just AFTER the critical operation (before
    /// reading post-state fields, keeping `[start, end]` tight).
    pub end: u64,
    pub event: E,
}

/// Compresses raw timestamps across per-thread traces into dense `1..=K` integers preserving all
/// strict ordering (`<`) and interval-overlap relations.
///
/// Returns `(max_compressed_ts, cross_thread_overlapping_pairs)` so tests can assert genuine
/// cross-thread concurrency (Specular's Category B trace quality check).
pub fn compress_timestamps<E>(per_thread: &mut [Vec<TimedEvent<E>>]) -> (u64, usize) {
    let mut ts: Vec<u64> = Vec::new();
    for thread in per_thread.iter() {
        for ev in thread {
            debug_assert!(
                ev.start <= ev.end,
                "timed event start ({}) > end ({}) on tid {}",
                ev.start,
                ev.end,
                ev.tid
            );
            ts.push(ev.start);
            ts.push(ev.end);
        }
    }
    ts.sort_unstable();
    ts.dedup();
    let map: HashMap<u64, u64> = ts.iter().enumerate().map(|(i, &v)| (v, (i + 1) as u64)).collect();
    for thread in per_thread.iter_mut() {
        for ev in thread.iter_mut() {
            ev.start = map[&ev.start];
            ev.end = map[&ev.end];
        }
    }
    let mut overlaps = 0usize;
    for t1 in 0..per_thread.len() {
        for t2 in (t1 + 1)..per_thread.len() {
            for e1 in &per_thread[t1] {
                for e2 in &per_thread[t2] {
                    if e1.start <= e2.end && e2.start <= e1.end {
                        overlaps += 1;
                    }
                }
            }
        }
    }
    (ts.len() as u64, overlaps)
}

/// Computes `ViablePIDs` for Category B timebox validation: threads `t` with an unconsumed event
/// such that no other thread `t2` has a pending event that completed strictly before `t`'s next
/// event started (`t2.end < t.start`).
pub fn viable_tids<E>(per_thread: &[Vec<TimedEvent<E>>], pc: &[usize]) -> Vec<usize> {
    let mut out = Vec::new();
    for t in 0..per_thread.len() {
        if pc[t] >= per_thread[t].len() {
            continue;
        }
        let start = per_thread[t][pc[t]].start;
        let blocked = (0..per_thread.len()).any(|t2| {
            t2 != t && pc[t2] < per_thread[t2].len() && per_thread[t2][pc[t2]].end < start
        });
        if !blocked {
            out.push(t);
        }
    }
    out
}

/// Validates a Category B per-thread timebox trace against `model`, searching all linearizations
/// consistent with `[start, end]` intervals (`ViablePIDs`).
pub fn check_timebox_trace<M, A>(
    model: &M,
    adapter: &A,
    per_thread: &[Vec<TimedEvent<A::Event>>],
) -> Result<TraceReport<M::State, M::Action>, TraceMismatch<M::State, M::Action>>
where
    M: Model,
    M::State: Clone + Debug + Eq + Hash,
    M::Action: Clone + Debug + PartialEq,
    A: TraceAdapter<M>,
{
    let props = model.properties();
    let max_silent = adapter.max_silent_per_event();
    let max_states = adapter.max_states();
    let total_events: usize = per_thread.iter().map(Vec::len).sum();

    struct Node<S, Act> {
        state: S,
        pc: Vec<usize>,
        consumed: usize,
        silent_run: usize,
        parent: Option<usize>,
        via: Option<Step<S, Act>>,
    }

    let mut nodes: Vec<Node<M::State, M::Action>> = Vec::new();
    let mut visited: HashSet<(M::State, Vec<usize>)> = HashSet::new();
    let mut queue: VecDeque<usize> = VecDeque::new();

    let init_pc = vec![0usize; per_thread.len()];
    for init in adapter.init_states(model) {
        if check_always_properties(model, &props, &init).is_err() {
            continue;
        }
        if visited.insert((init.clone(), init_pc.clone())) {
            let idx = nodes.len();
            nodes.push(Node {
                state: init,
                pc: init_pc.clone(),
                consumed: 0,
                silent_run: 0,
                parent: None,
                via: None,
            });
            queue.push_back(idx);
        }
    }

    let reconstruct = |nodes: &[Node<M::State, M::Action>], mut idx: usize| {
        let mut steps = Vec::new();
        while let Some(parent) = nodes[idx].parent {
            if let Some(step) = nodes[idx].via.clone() {
                steps.push(step);
            }
            idx = parent;
        }
        steps.reverse();
        steps
    };

    let mut max_consumed = 0usize;
    let mut best_node = 0usize;
    let mut frontier_states: Vec<M::State> = Vec::new();
    let mut failures: Vec<AttemptFailure<M::Action>> = Vec::new();
    let mut budget_hit = false;

    let mut enabled_buf = Vec::new();
    let mut cand_buf = Vec::new();
    let mut silent_buf = Vec::new();

    while let Some(idx) = queue.pop_front() {
        let consumed = nodes[idx].consumed;
        let silent_run = nodes[idx].silent_run;
        let state = nodes[idx].state.clone();
        let pc = nodes[idx].pc.clone();

        if consumed == total_events {
            let steps = reconstruct(&nodes, idx);
            let silent_steps = steps.iter().filter(|s| s.silent).count();
            return Ok(TraceReport {
                steps,
                final_state: state,
                states_explored: nodes.len(),
                silent_steps,
                events_matched: total_events,
            });
        }

        if consumed > max_consumed {
            max_consumed = consumed;
            best_node = idx;
            frontier_states.clear();
            failures.clear();
        }
        if consumed == max_consumed && !frontier_states.contains(&state) {
            frontier_states.push(state.clone());
        }

        enabled_buf.clear();
        model.actions(&state, &mut enabled_buf);

        for tid in viable_tids(per_thread, &pc) {
            let ev_idx = pc[tid];
            let timed = &per_thread[tid][ev_idx];
            cand_buf.clear();
            adapter.match_event(model, &state, &timed.event, &mut cand_buf);
            if cand_buf.is_empty() && consumed == max_consumed {
                failures.push(AttemptFailure::NoCandidates);
            }
            for action in cand_buf.iter().cloned() {
                if !enabled_buf.contains(&action) {
                    if consumed == max_consumed {
                        failures.push(AttemptFailure::NotEnabled { action });
                    }
                    continue;
                }
                let Some(next) = model.next_state(&state, action.clone()) else {
                    if consumed == max_consumed {
                        failures.push(AttemptFailure::NextStateNone { action });
                    }
                    continue;
                };
                if !model.within_boundary(&next) {
                    if consumed == max_consumed {
                        failures.push(AttemptFailure::OutOfBoundary { action });
                    }
                    continue;
                }
                if let Err(reason) =
                    adapter.validate_post_state(model, &state, &action, &next, &timed.event)
                {
                    if consumed == max_consumed {
                        failures.push(AttemptFailure::PostStateMismatch { action, reason });
                    }
                    continue;
                }
                if let Err(property) = check_always_properties(model, &props, &next) {
                    if consumed == max_consumed {
                        failures.push(AttemptFailure::InvariantViolated { action, property });
                    }
                    continue;
                }
                let mut next_pc = pc.clone();
                next_pc[tid] += 1;
                if visited.insert((next.clone(), next_pc.clone())) {
                    if nodes.len() >= max_states {
                        budget_hit = true;
                        break;
                    }
                    let next_idx = nodes.len();
                    let step = Step {
                        event_index: Some(ev_idx),
                        tid: Some(tid),
                        action,
                        silent: false,
                        state: next.clone(),
                    };
                    nodes.push(Node {
                        state: next,
                        pc: next_pc,
                        consumed: consumed + 1,
                        silent_run: 0,
                        parent: Some(idx),
                        via: Some(step),
                    });
                    queue.push_back(next_idx);
                }
            }
            if budget_hit {
                break;
            }
        }
        if budget_hit {
            break;
        }

        if silent_run < max_silent {
            silent_buf.clear();
            adapter.silent_actions(model, &state, None, &mut silent_buf);
            for action in silent_buf.iter().cloned() {
                if !enabled_buf.contains(&action) {
                    continue;
                }
                let Some(next) = model.next_state(&state, action.clone()) else {
                    continue;
                };
                if !model.within_boundary(&next) {
                    continue;
                }
                if check_always_properties(model, &props, &next).is_err() {
                    continue;
                }
                if visited.insert((next.clone(), pc.clone())) {
                    if nodes.len() >= max_states {
                        budget_hit = true;
                        break;
                    }
                    let next_idx = nodes.len();
                    let step = Step {
                        event_index: None,
                        tid: None,
                        action,
                        silent: true,
                        state: next.clone(),
                    };
                    nodes.push(Node {
                        state: next,
                        pc: pc.clone(),
                        consumed,
                        silent_run: silent_run + 1,
                        parent: Some(idx),
                        via: Some(step),
                    });
                    queue.push_back(next_idx);
                }
            }
        }
        if budget_hit {
            break;
        }
    }

    if budget_hit {
        failures.push(AttemptFailure::SearchBudgetExceeded { limit: max_states });
    }
    let best_pc = nodes.get(best_node).map(|n| n.pc.clone()).unwrap_or_default();
    let event_debug = format!("pc={best_pc:?}, viable={:?}", viable_tids(per_thread, &best_pc));
    let best_path = if nodes.is_empty() { Vec::new() } else { reconstruct(&nodes, best_node) };
    Err(TraceMismatch {
        failed_at: max_consumed,
        trace_len: total_events,
        event_debug,
        states_explored: nodes.len(),
        frontier_states,
        failures,
        best_path,
    })
}

/// Wraps a [`Model`] and a Category A trace as a native [`stateright::Model`], allowing
/// inspection via Stateright's `Checker` (including `Property::sometimes("TraceMatched", ...)`).
pub struct TraceModel<M: Model, A: TraceAdapter<M>> {
    pub inner: M,
    pub adapter: A,
    pub trace: Vec<A::Event>,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct TraceState<S> {
    pub inner: S,
    pub cursor: usize,
    pub silent_run: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum TraceAction<Act> {
    Observed(Act),
    Silent(Act),
}

impl<M, A> Model for TraceModel<M, A>
where
    M: Model,
    M::State: Clone + Debug + Eq + Hash,
    M::Action: Clone + Debug + PartialEq,
    A: TraceAdapter<M>,
{
    type State = TraceState<M::State>;
    type Action = TraceAction<M::Action>;

    fn init_states(&self) -> Vec<Self::State> {
        self.adapter
            .init_states(&self.inner)
            .into_iter()
            .map(|inner| TraceState { inner, cursor: 0, silent_run: 0 })
            .collect()
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        if state.cursor >= self.trace.len() {
            return;
        }
        let mut enabled = Vec::new();
        self.inner.actions(&state.inner, &mut enabled);

        let event = &self.trace[state.cursor];
        let mut cands = Vec::new();
        self.adapter.match_event(&self.inner, &state.inner, event, &mut cands);
        for act in cands {
            if enabled.contains(&act) {
                actions.push(TraceAction::Observed(act));
            }
        }
        if state.silent_run < self.adapter.max_silent_per_event() {
            let mut silent = Vec::new();
            self.adapter.silent_actions(&self.inner, &state.inner, Some(event), &mut silent);
            for act in silent {
                if enabled.contains(&act) {
                    actions.push(TraceAction::Silent(act));
                }
            }
        }
    }

    fn next_state(&self, last: &Self::State, action: Self::Action) -> Option<Self::State> {
        match action {
            TraceAction::Observed(act) => {
                let event = self.trace.get(last.cursor)?;
                let next = self.inner.next_state(&last.inner, act.clone())?;
                if !self.inner.within_boundary(&next) {
                    return None;
                }
                // Post-state mismatch prunes this candidate branch from TraceModel's search.
                self.adapter
                    .validate_post_state(&self.inner, &last.inner, &act, &next, event)
                    .ok()?;
                Some(TraceState { inner: next, cursor: last.cursor + 1, silent_run: 0 })
            }
            TraceAction::Silent(act) => {
                let next = self.inner.next_state(&last.inner, act)?;
                if !self.inner.within_boundary(&next) {
                    return None;
                }
                Some(TraceState {
                    inner: next,
                    cursor: last.cursor,
                    silent_run: last.silent_run + 1,
                })
            }
        }
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![Property::sometimes("TraceMatched", |m: &Self, s: &Self::State| {
            s.cursor == m.trace.len()
        })]
    }
}

/// Real action coverage accumulator across accepted traces (Specular `trace-coverage` discipline).
#[derive(Clone, Debug, Default)]
pub struct TraceCoverage {
    pub traces_accepted: usize,
    pub observed_counts: BTreeMap<&'static str, usize>,
    pub silent_counts: BTreeMap<&'static str, usize>,
}

impl TraceCoverage {
    /// Records every step of an accepted [`TraceReport`].
    pub fn record<M, A>(&mut self, report: &TraceReport<M::State, M::Action>, adapter: &A)
    where
        M: Model,
        A: TraceAdapter<M>,
    {
        self.traces_accepted += 1;
        for step in &report.steps {
            let label = adapter.action_label(&step.action);
            if step.silent {
                *self.silent_counts.entry(label).or_default() += 1;
            } else {
                *self.observed_counts.entry(label).or_default() += 1;
            }
        }
    }

    /// Returns `(covered_observed, denominator, missing)` against the list of model actions that
    /// have a real code counterpart. Only non-silent observed actions count as real coverage.
    pub fn against<'a>(
        &self,
        denominator: &'a [&'static str],
    ) -> (usize, usize, Vec<&'static str>) {
        let mut missing = Vec::new();
        let mut covered = 0usize;
        let seen: BTreeSet<&'static str> = self.observed_counts.keys().copied().collect();
        for &action in denominator {
            if seen.contains(action) {
                covered += 1;
            } else {
                missing.push(action);
            }
        }
        (covered, denominator.len(), missing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stateright::Checker;

    /// Minimal two-counter model for testing post-state rejection, invariant violations, silent
    /// steps, and Category B timebox linearization.
    #[derive(Clone, Copy)]
    struct CounterModel {
        allow_negative_bug: bool,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    struct CounterState {
        val: i32,
        pending_flush: bool,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    enum CounterAction {
        Add(i32),
        SilentFlush,
    }

    impl Model for CounterModel {
        type State = CounterState;
        type Action = CounterAction;

        fn init_states(&self) -> Vec<Self::State> {
            vec![CounterState { val: 0, pending_flush: false }]
        }

        fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
            actions.push(CounterAction::Add(1));
            actions.push(CounterAction::Add(2));
            if self.allow_negative_bug {
                actions.push(CounterAction::Add(-5));
            }
            if state.pending_flush {
                actions.push(CounterAction::SilentFlush);
            }
        }

        fn next_state(&self, last: &Self::State, action: Self::Action) -> Option<Self::State> {
            match action {
                CounterAction::Add(d) => Some(CounterState {
                    val: last.val + d,
                    pending_flush: d == 2 || last.pending_flush,
                }),
                CounterAction::SilentFlush => {
                    if last.pending_flush {
                        Some(CounterState { val: last.val, pending_flush: false })
                    } else {
                        None
                    }
                }
            }
        }

        fn properties(&self) -> Vec<Property<Self>> {
            vec![Property::always("NonNegative", |_, s: &CounterState| s.val >= 0)]
        }
    }

    #[derive(Clone, Copy, Debug)]
    struct CounterEvent {
        delta: i32,
        post_val: i32,
        expect_flushed: bool,
    }

    struct CounterAdapter;

    impl TraceAdapter<CounterModel> for CounterAdapter {
        type Event = CounterEvent;

        fn match_event(
            &self,
            _model: &CounterModel,
            _state: &CounterState,
            event: &CounterEvent,
            candidates: &mut Vec<CounterAction>,
        ) {
            candidates.push(CounterAction::Add(event.delta));
        }

        fn validate_post_state(
            &self,
            _model: &CounterModel,
            _prev: &CounterState,
            _action: &CounterAction,
            next: &CounterState,
            event: &CounterEvent,
        ) -> Result<(), String> {
            if next.val != event.post_val {
                return Err(format!("val: model={} impl={}", next.val, event.post_val));
            }
            if event.expect_flushed && next.pending_flush {
                return Err("expected silent flush before this event".into());
            }
            Ok(())
        }

        fn silent_actions(
            &self,
            _model: &CounterModel,
            state: &CounterState,
            _next_event: Option<&CounterEvent>,
            actions: &mut Vec<CounterAction>,
        ) {
            if state.pending_flush {
                actions.push(CounterAction::SilentFlush);
            }
        }

        fn action_label(&self, action: &CounterAction) -> &'static str {
            match action {
                CounterAction::Add(_) => "Add",
                CounterAction::SilentFlush => "SilentFlush",
            }
        }
    }

    #[test]
    fn post_state_mismatch_rejects_feasible_action_sequence() {
        let model = CounterModel { allow_negative_bug: false };
        let trace = vec![
            CounterEvent { delta: 1, post_val: 1, expect_flushed: false },
            // Action Add(1) is enabled, but impl reported post_val=99!
            CounterEvent { delta: 1, post_val: 99, expect_flushed: false },
        ];
        let err = check_trace(&model, &CounterAdapter, &trace).unwrap_err();
        assert_eq!(err.failed_at, 1);
        assert!(matches!(
            err.failures.as_slice(),
            [AttemptFailure::PostStateMismatch { action: CounterAction::Add(1), .. }]
        ));
    }

    #[test]
    fn silent_action_bridges_unobserved_flush_and_trace_model_agrees() {
        let model = CounterModel { allow_negative_bug: false };
        let trace = vec![
            CounterEvent { delta: 2, post_val: 2, expect_flushed: false },
            // Requires SilentFlush between event 0 and event 1 so pending_flush == false!
            CounterEvent { delta: 1, post_val: 3, expect_flushed: true },
        ];
        let report = check_trace(&model, &CounterAdapter, &trace).expect("trace must pass");
        assert_eq!(report.silent_steps, 1);
        assert_eq!(report.final_state, CounterState { val: 3, pending_flush: false });

        let mut cov = TraceCoverage::default();
        cov.record(&report, &CounterAdapter);
        assert_eq!(cov.against(&["Add"]), (1, 1, vec![]));

        let tm = TraceModel { inner: model, adapter: CounterAdapter, trace };
        let checker = tm.checker().spawn_bfs().join();
        assert!(checker.discovery("TraceMatched").is_some());
    }

    #[test]
    fn invariant_violation_caught_as_code_defect() {
        let model = CounterModel { allow_negative_bug: true };
        let trace = vec![CounterEvent { delta: -5, post_val: -5, expect_flushed: false }];
        let err = check_trace(&model, &CounterAdapter, &trace).unwrap_err();
        assert_eq!(err.failed_at, 0);
        assert!(matches!(
            err.failures.as_slice(),
            [AttemptFailure::InvariantViolated { property: "NonNegative", .. }]
        ));
    }

    #[test]
    fn timebox_finds_valid_linearization_for_overlapping_threads_and_rejects_inverted_order() {
        let model = CounterModel { allow_negative_bug: false };
        // Thread 0 adds 1 (seeing val=3 because Thread 1's Add(2) linearized first inside
        // overlapping interval [10, 50] vs [20, 40]).
        let mut overlapping = vec![
            vec![TimedEvent {
                tid: 0,
                start: 10,
                end: 50,
                event: CounterEvent { delta: 1, post_val: 3, expect_flushed: false },
            }],
            vec![TimedEvent {
                tid: 1,
                start: 20,
                end: 40,
                event: CounterEvent { delta: 2, post_val: 2, expect_flushed: false },
            }],
        ];
        let (_, overlaps) = compress_timestamps(&mut overlapping);
        assert_eq!(overlaps, 1);
        let report = check_timebox_trace(&model, &CounterAdapter, &overlapping)
            .expect("overlapping intervals permit Thread 1 -> Thread 0 linearization");
        assert_eq!(report.final_state.val, 3);

        // Non-overlapping: Thread 0 finished at 15 before Thread 1 started at 20, so Thread 0
        // CANNOT observe val=3!
        let mut disjoint = vec![
            vec![TimedEvent {
                tid: 0,
                start: 10,
                end: 15,
                event: CounterEvent { delta: 1, post_val: 3, expect_flushed: false },
            }],
            vec![TimedEvent {
                tid: 1,
                start: 20,
                end: 40,
                event: CounterEvent { delta: 2, post_val: 2, expect_flushed: false },
            }],
        ];
        let (_, overlaps) = compress_timestamps(&mut disjoint);
        assert_eq!(overlaps, 0);
        assert!(check_timebox_trace(&model, &CounterAdapter, &disjoint).is_err());
    }
}
