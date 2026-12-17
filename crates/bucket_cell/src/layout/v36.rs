// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Frozen bucket layout 36 types and conversions.

use super::{Version, v37, v39};
use formats::TypeFingerprint;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub(crate) struct Head {
    pub(crate) format: u32,
    pub(crate) owner: u64,
    pub(crate) made: crate::record::Made,
    pub(crate) kind: Option<crate::cell::KindV1>,
    pub(crate) keks: Vec<crate::keys::Kek>,
    pub(crate) shredded: bool,
    pub(crate) deks: Vec<crate::keys::Dek>,
    pub(crate) inherited: Vec<crate::keys::InheritedDek>,
    pub(crate) epoch: u64,
    pub(crate) holder: u64,
    pub(crate) token: u64,
    pub(crate) end: u64,
    pub(crate) swaps: u64,
    pub(crate) runs: Vec<(u64, u64)>,
    pub(crate) checkpoint: Option<(u64, u64)>,
    pub(crate) versions: Vec<Version>,
    pub(crate) replication: Option<v39::Replication>,
    pub(crate) fast_wal: Option<v37::FastWal>,
    pub(crate) promoting: Option<u64>,
}

impl Head {
    pub(crate) fn into_current(self) -> super::Head {
        super::Head {
            format: self.format,
            owner: self.owner,
            made: self.made,
            kind: self.kind.map(crate::cell::KindV1::into_current),
            keks: self.keks,
            shredded: self.shredded,
            deks: self.deks,
            inherited: self.inherited,
            epoch: self.epoch,
            holder: self.holder,
            token: self.token,
            end: self.end,
            swaps: self.swaps,
            runs: self.runs,
            checkpoint: self.checkpoint,
            versions: self.versions,
            replication: self.replication.map(v39::Replication::into_current),
            fast_wal: self.fast_wal.map(v37::FastWal::into_current),
            promoting: self.promoting,
            ..super::Head::default()
        }
    }
}
