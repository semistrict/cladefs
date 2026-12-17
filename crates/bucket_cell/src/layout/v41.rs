// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Frozen taking record shared by layouts 40 and 41.
use super::*;

#[derive(Clone, Debug, Serialize, Deserialize, TypeFingerprint)]
pub(crate) struct Record {
    pub format: u32,
    pub owner: u64,
    pub made: crate::record::Made,
    pub kind: Option<crate::cell::Kind>,
    pub keks: Vec<crate::keys::Kek>,
    pub shredded: bool,
    pub deks: Vec<crate::keys::Dek>,
    pub inherited: Vec<crate::keys::InheritedDek>,
    pub epoch: u64,
    pub holder: u64,
    pub token: u64,
    pub swaps: u64,
    pub promoting: Option<u64>,
    pub opened: Option<u64>,
    pub legacy: Option<EpochState>,
    pub paths_from: u64,
    pub origin_paths_from: Option<u64>,
    pub level: Option<Fsync>,
    pub wal: Option<[u8; 16]>,
}

impl Record {
    pub fn of(record: &super::Record, format: u32) -> Self {
        Self {
            format,
            owner: record.owner,
            made: record.made,
            kind: record.kind,
            keks: record.keks.clone(),
            shredded: record.shredded,
            deks: record.deks.clone(),
            inherited: record.inherited.clone(),
            epoch: record.epoch,
            holder: record.holder,
            token: record.token,
            swaps: record.swaps,
            promoting: record.promoting,
            opened: record.opened,
            legacy: record.legacy.clone(),
            paths_from: record.paths_from,
            origin_paths_from: record.origin_paths_from,
            level: record.level,
            wal: record.wal,
        }
    }
}

impl From<Record> for super::Record {
    fn from(record: Record) -> Self {
        Self {
            format: record.format,
            owner: record.owner,
            made: record.made,
            kind: record.kind,
            keks: record.keks,
            shredded: record.shredded,
            deks: record.deks,
            inherited: record.inherited,
            epoch: record.epoch,
            holder: record.holder,
            token: record.token,
            swaps: record.swaps,
            promoting: record.promoting,
            opened: record.opened,
            legacy: record.legacy,
            paths_from: record.paths_from,
            origin_paths_from: record.origin_paths_from,
            level: record.level,
            wal: record.wal,
            fork_pin: None,
        }
    }
}
