// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs workloads and expected results, independent of any executor.
//!
//! Generate a [`Schedule`] or decode one from [`corpus`]. Set up its cluster before exploring
//! [`Op`] sequences. Record observed acknowledgements, ambiguous replies, ownership changes
//! and crashes in [`ClusterModel`], then check reads against the model. The executor supplies
//! the opaque type of a backup incarnation. Only the executor knows how to talk to a daemon.
//!
//! The MadSim tape is a bounded mutation input. For exact replay keep the full typed schedule
//! together with the executor's own fault and scheduling decisions.

pub mod config;
pub mod corpus;
pub mod coverage_guards;
pub mod logs;
pub mod model;
pub mod observer;
pub mod ops;
pub mod seed_gen;
pub mod tape;

pub use model::{CellModel, ClusterModel};
pub use ops::{Op, Schedule};
pub use seed_gen::SeedProfile;
