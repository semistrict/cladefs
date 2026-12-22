// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! An outstanding reservation for a group of cells. The group identifies one
//! decision shared by the cells. A reservation never authorizes the receiver to
//! write, nor does its presence authorize dropping the source's WAL.

use super::{CellId, Record};
use crate::{Error, cell::Kind};
use serde::{Deserialize, Serialize};

/// Outcome recorded once, on the first member. Never infer abort from
/// a missing reply or an unreachable receiver.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Decision {
    Abort,
    Accept,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Transfer {
    group: [u8; 16],
    // (cell number, pre-reservation swap counter), sorted in one tenant.
    members: Vec<(u64, u64)>,
    decision: Option<Decision>,
    holder: u64,
    token: u64,
}

/// The most cells one hand-over's group has.
const MAX_MEMBERS: usize = 64;

impl Transfer {
    pub(crate) fn new(group: [u8; 16], members: Vec<(u64, u64)>, holder: u64, token: u64) -> Self {
        Self { group, members, decision: None, holder, token }
    }

    pub fn members(&self) -> &[(u64, u64)] {
        &self.members
    }

    pub fn decision(&self) -> Option<Decision> {
        self.decision
    }

    pub(crate) fn decided(&self, decision: Decision) -> Self {
        Self { decision: Some(decision), ..self.clone() }
    }

    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub(crate) fn check_cell(&self, cell: CellId, swaps: u64) -> Result<(), Error> {
        let Some((index, &(_, before))) =
            self.members().iter().enumerate().find(|(_, m)| m.0 == cell.id)
        else {
            return Err(Error::Corrupt("cell outside hand-over".into()));
        };
        if swaps <= before || (index != 0 && self.decision().is_some()) {
            return Err(Error::Corrupt("invalid hand-over decision or swap count".into()));
        }
        Ok(())
    }

    pub fn group(&self) -> [u8; 16] {
        self.group
    }

    /// The destination: its writer's holder, and its placement's fencing token.
    pub fn target(&self) -> (u64, u64) {
        (self.holder, self.token)
    }

    /// Destination host incarnation for an ephemeral or promoting cell hand-over.
    pub fn target_incarnation(&self) -> u64 {
        self.holder
    }

    pub(super) fn check(&self, record: &Record) -> Result<(), Error> {
        let common_invalid = self.members.is_empty()
            || self.members.len() > MAX_MEMBERS
            || !self.members.is_sorted_by(|a, b| a.0 < b.0)
            || self.members.iter().any(|&(id, swaps)| id == 0 || swaps >= u64::MAX - 4)
            || record.deleted()
            || record.shredded
            || !matches!(record.kind, Some(Kind::Disk | Kind::Memory | Kind::Sqlite))
            || self.group == [0; 16]
            || self.holder == 0
            || matches!(record.made, crate::record::Made::Forking { .. });
        let mode_invalid = if let Some(owner_inc) = record.ephemeral_owner.or(record.promoting) {
            owner_inc == 0
                || self.holder == owner_inc
                || self.token != 0
                || record.wal_peer.is_some()
        } else {
            record.epoch == 0
                || record.epoch >= super::Head::FINAL - 2
                || record.holder == 0
                || self.holder == record.holder
                || self.token <= record.token
        };
        if common_invalid || mode_invalid {
            return Err(Error::Corrupt("invalid pending hand-over".into()));
        }
        Ok(())
    }
}
