// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Frozen bucket layout 37 types and conversions.

use super::{Version, v39};
use formats::TypeFingerprint;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub(crate) struct ActiveWal {
    pub(crate) epoch: u64,
    pub(crate) bucket: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub(crate) struct FastWal {
    pub(crate) fsync: v39::Fsync,
    pub(crate) active: Option<ActiveWal>,
}

impl FastWal {
    pub(crate) fn into_current(self) -> super::FastWal {
        super::FastWal {
            fsync: self.fsync.into_current(),
            active: self.active.map(|a| super::ActiveWal {
                epoch: a.epoch,
                bucket: a.bucket,
                shared: None,
            }),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub(crate) struct Head {
    pub(crate) format: u32,
    pub(crate) owner: u64,
    pub(crate) made: crate::record::Made,
    pub(crate) kind: Option<crate::cell::Kind>,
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
    pub(crate) fast_wal: Option<FastWal>,
    pub(crate) promoting: Option<u64>,
}

impl Head {
    pub(crate) fn into_current(self) -> super::Head {
        super::Head {
            format: self.format,
            owner: self.owner,
            made: self.made,
            kind: self.kind,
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
            fast_wal: self.fast_wal.map(FastWal::into_current),
            promoting: self.promoting,
            ..super::Head::default()
        }
    }
}
