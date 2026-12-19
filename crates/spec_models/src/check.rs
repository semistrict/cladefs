// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared Stateright verification helpers for intact models, single-invariant
//! mutations, and reachability witnesses.

use std::fmt::Debug;
use std::hash::Hash;

use stateright::{Checker, Model, Property, Representative};

/// Wraps a `Model` so only a single property is registered.
///
/// For mutations (`Property::always`) and reachability witnesses (`Property::sometimes`),
/// registering only the target property lets Stateright stop immediately on the first
/// discovery instead of exhausting the rest of the state space.
pub struct SingleProp<M: Model> {
    pub inner: M,
    pub prop: fn() -> Property<Self>,
}

impl<M: Model> Model for SingleProp<M> {
    type State = M::State;
    type Action = M::Action;

    fn init_states(&self) -> Vec<Self::State> {
        self.inner.init_states()
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        self.inner.actions(state, actions);
    }

    fn next_state(&self, last_state: &Self::State, action: Self::Action) -> Option<Self::State> {
        self.inner.next_state(last_state, action)
    }

    fn within_boundary(&self, state: &Self::State) -> bool {
        self.inner.within_boundary(state)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![(self.prop)()]
    }
}

/// Dynamic single-property wrapper for closures / parameterized checks.
pub struct DynSingleProp<M: Model, F> {
    pub inner: M,
    pub name: &'static str,
    pub is_sometimes: bool,
    pub pred: F,
}

impl<M, F> Model for DynSingleProp<M, F>
where
    M: Model,
    F: Fn(&M, &M::State) -> bool + Send + Sync + 'static,
{
    type State = M::State;
    type Action = M::Action;

    fn init_states(&self) -> Vec<Self::State> {
        self.inner.init_states()
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        self.inner.actions(state, actions);
    }

    fn next_state(&self, last_state: &Self::State, action: Self::Action) -> Option<Self::State> {
        self.inner.next_state(last_state, action)
    }

    fn within_boundary(&self, state: &Self::State) -> bool {
        self.inner.within_boundary(state)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        if self.is_sometimes {
            vec![Property::sometimes(self.name, |m: &Self, s| (m.pred)(&m.inner, s))]
        } else {
            vec![Property::always(self.name, |m: &Self, s| (m.pred)(&m.inner, s))]
        }
    }
}

pub fn default_threads() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1)
}

/// Exhaustively checks all invariants of an intact model using BFS and returns `(unique, total)`.
pub fn check_intact<M>(model: M, threads: usize) -> (usize, usize)
where
    M: Model + Send + Sync + 'static,
    M::State: Clone + Debug + PartialEq + Hash + Send + Sync + 'static,
    M::Action: Clone + Debug + PartialEq + Send + Sync + 'static,
{
    let checker = model.checker().threads(threads).spawn_bfs().join();
    checker.assert_properties();
    (checker.unique_state_count(), checker.state_count())
}

/// Exhaustively checks all invariants of an intact model with symmetry reduction (`Representative`).
pub fn check_intact_sym<M>(model: M, threads: usize) -> (usize, usize)
where
    M: Model + Send + Sync + 'static,
    M::State: Clone + Debug + PartialEq + Hash + Representative + Send + Sync + 'static,
    M::Action: Clone + Debug + PartialEq + Send + Sync + 'static,
{
    let checker = model.checker().symmetry().threads(threads).spawn_bfs().join();
    checker.assert_properties();
    (checker.unique_state_count(), checker.state_count())
}

/// Verifies that a mutated model violates `expected_invariant`, stopping on first discovery.
pub fn check_mutation<M, F>(
    label: &str,
    model: M,
    expected_invariant: &'static str,
    invariant: F,
    threads: usize,
) where
    M: Model + Send + Sync + 'static,
    M::State: Clone + Debug + PartialEq + Hash + Send + Sync + 'static,
    M::Action: Clone + Debug + PartialEq + Send + Sync + 'static,
    F: Fn(&M, &M::State) -> bool + Send + Sync + 'static,
{
    let wrapped = DynSingleProp {
        inner: model,
        name: expected_invariant,
        is_sometimes: false,
        pred: invariant,
    };
    let checker = wrapped.checker().threads(threads).spawn_bfs().join();
    assert!(
        checker.discovery(expected_invariant).is_some(),
        "mutation {label} must violate {expected_invariant}"
    );
}

/// Verifies that a mutated model with symmetry reduction violates `expected_invariant`.
pub fn check_mutation_sym<M, F>(
    label: &str,
    model: M,
    expected_invariant: &'static str,
    invariant: F,
    threads: usize,
) where
    M: Model + Send + Sync + 'static,
    M::State: Clone + Debug + PartialEq + Hash + Representative + Send + Sync + 'static,
    M::Action: Clone + Debug + PartialEq + Send + Sync + 'static,
    F: Fn(&M, &M::State) -> bool + Send + Sync + 'static,
{
    let wrapped = DynSingleProp {
        inner: model,
        name: expected_invariant,
        is_sometimes: false,
        pred: invariant,
    };
    let checker = wrapped.checker().symmetry().threads(threads).spawn_bfs().join();
    assert!(
        checker.discovery(expected_invariant).is_some(),
        "mutation {label} must violate {expected_invariant}"
    );
}

/// Verifies that an intact model reaches a witness predicate, stopping on first discovery.
pub fn check_reaches<M, F>(
    label: &str,
    model: M,
    witness_name: &'static str,
    witness: F,
    threads: usize,
) where
    M: Model + Send + Sync + 'static,
    M::State: Clone + Debug + PartialEq + Hash + Send + Sync + 'static,
    M::Action: Clone + Debug + PartialEq + Send + Sync + 'static,
    F: Fn(&M, &M::State) -> bool + Send + Sync + 'static,
{
    let wrapped =
        DynSingleProp { inner: model, name: witness_name, is_sometimes: true, pred: witness };
    let checker = wrapped.checker().threads(threads).spawn_bfs().join();
    assert!(
        checker.discovery(witness_name).is_some(),
        "reachability witness {label} ({witness_name}) was never reached"
    );
}

/// Verifies that an intact model with symmetry reduction reaches a witness predicate.
pub fn check_reaches_sym<M, F>(
    label: &str,
    model: M,
    witness_name: &'static str,
    witness: F,
    threads: usize,
) where
    M: Model + Send + Sync + 'static,
    M::State: Clone + Debug + PartialEq + Hash + Representative + Send + Sync + 'static,
    M::Action: Clone + Debug + PartialEq + Send + Sync + 'static,
    F: Fn(&M, &M::State) -> bool + Send + Sync + 'static,
{
    let wrapped =
        DynSingleProp { inner: model, name: witness_name, is_sometimes: true, pred: witness };
    let checker = wrapped.checker().symmetry().threads(threads).spawn_bfs().join();
    assert!(
        checker.discovery(witness_name).is_some(),
        "reachability witness {label} ({witness_name}) was never reached"
    );
}
