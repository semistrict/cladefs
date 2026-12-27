// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A cell's reservation for the target of a hand-over, which `group` names. It never authorizes the
//! receiver to write, nor does its presence authorize dropping the source's WAL.
//!
//! Builds before 2026-12-28 reserved up to 64 cells by one hand-over, its decision for all on the
//! first. This one reserves a cell alone ([`Transfer::alone`]), and reads those all the same.

use super::{CellId, Record};
use crate::{Error, cell::Kind};
use formats::TypeFingerprint;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// How a hand-over ended. Never infer abort from a missing reply or an unreachable receiver. Only
/// builds before 2026-12-28 wrote it: a cell's reservation goes as it is decided.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Decision {
    Abort,
    Accept,
}

/// Encoded as JSON, in a string of its record: a newer build adds a field to it with no new
/// version of the record's format, and this one keeps it as it decides the hand-over.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Transfer(Fields);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Fields {
    group: [u8; 16],
    // (cell number, pre-reservation swap counter), sorted in one tenant.
    members: Vec<(u64, u64)>,
    decision: Option<Decision>,
    holder: u64,
    token: u64,
    /// The fields of builds newer than this one, which it keeps as it found them.
    #[serde(flatten)]
    unknown: BTreeMap<String, serde_json::Value>,
}

/// The most bytes of JSON it is encoded in, untrusted: none is decoded past it.
const MAX_BYTES: usize = 4096;

/// The most cells one hand-over of an earlier build has.
const MAX_MEMBERS: usize = 64;

impl Transfer {
    pub(crate) fn new(group: [u8; 16], members: Vec<(u64, u64)>, holder: u64, token: u64) -> Self {
        let unknown = BTreeMap::new();
        Self(Fields { group, members, decision: None, holder, token, unknown })
    }

    fn members(&self) -> &[(u64, u64)] {
        &self.0.members
    }

    /// Whether the hand-over is of this cell alone, not of several by one decision, as a build before
    /// made them.
    pub fn alone(&self) -> bool {
        self.members().len() == 1
    }

    pub fn decision(&self) -> Option<Decision> {
        self.0.decision
    }

    pub(crate) fn decided(&self, decision: Decision) -> Self {
        Self(Fields { decision: Some(decision), ..self.0.clone() })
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
        self.0.group
    }

    /// The destination: its writer's holder, and its placement's fencing token.
    pub fn target(&self) -> (u64, u64) {
        (self.0.holder, self.0.token)
    }

    /// Destination host incarnation for an ephemeral cell's hand-over.
    pub fn target_incarnation(&self) -> u64 {
        self.0.holder
    }

    pub(super) fn check(&self, record: &Record) -> Result<(), Error> {
        let target = &self.0;
        let common_invalid = target.members.is_empty()
            || target.members.len() > MAX_MEMBERS
            || !target.members.is_sorted_by(|a, b| a.0 < b.0)
            || target.members.iter().any(|&(id, swaps)| id == 0 || swaps >= u64::MAX - 4)
            || record.deleted()
            || record.shredded
            || !matches!(record.kind, Some(Kind::Disk | Kind::Memory | Kind::Sqlite))
            || target.group == [0; 16]
            || target.holder == 0
            || matches!(record.made, crate::record::Made::Forking { .. });
        let mode_invalid = if let Some(owner_inc) = record.ephemeral_owner.or(record.promoting) {
            owner_inc == 0
                || target.holder == owner_inc
                || target.token != 0
                || record.wal_peer.is_some()
        } else {
            record.epoch == 0
                || record.epoch >= super::Head::FINAL - 2
                || record.holder == 0
                || target.holder == record.holder
                || target.token <= record.token
        };
        if common_invalid || mode_invalid {
            return Err(Error::Corrupt("invalid pending hand-over".into()));
        }
        // Its bytes checked before the CAS that writes them, with those of either decision to come:
        // one must stay readable once it has overwritten the only copy of the reservation.
        let mut encodings = vec![self.clone()];
        if self.decision().is_none() {
            encodings.extend([Decision::Accept, Decision::Abort].map(|made| self.decided(made)));
        }
        for transfer in encodings {
            let json = transfer.json().map_err(|err| Error::Corrupt(err.to_string()))?;
            if json.len() > MAX_BYTES {
                return Err(Error::Corrupt("oversized hand-over".into()));
            }
        }
        Ok(())
    }

    fn json(&self) -> serde_json::Result<String> {
        serde_json::to_string(&self.0)
    }
}

impl Serialize for Transfer {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.json().map_err(serde::ser::Error::custom)?)
    }
}

impl<'de> Deserialize<'de> for Transfer {
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        let json = <&str>::deserialize(deserializer)?;
        if json.len() > MAX_BYTES {
            return Err(D::Error::custom("oversized hand-over"));
        }
        serde_json::from_str(json).map(Self).map_err(D::Error::custom)
    }
}

impl TypeFingerprint for Transfer {
    /// A string, whatever its JSON's fields: its readers keep those they don't know.
    fn fingerprint() -> String {
        String::fingerprint()
    }
}
