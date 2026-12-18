// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Frozen format 40/41 bincode wire types (doc-28, board 17516): preserved verbatim so
//! `bucket layout` versions `31..=41` stay readable, buckets gated below
//! [`super::STORAGE_KEEP_UNKNOWN_FIELDS`] (`storage < 10`) keep writing exact v40/v41 bincode,
//! and frozen [`TypeFingerprint`]s / `.txt` golden snapshots for versions `31..=41` never change.

use super::{CellId, FastWal, Fsync, Location, MirrorState, Version};
use crate::cell::Kind as CellKind;
use crate::identity;
use crate::keys::{Dek, InheritedDek, Kek};
use crate::passed::{self, Sum};
use crate::record::Made;
use crate::recovery::{Begun, Extents};
use extent_device::ExtentId;
use extent_frame::spent::Spent;
use formats::TypeFingerprint;
use formats::proto::UnknownFields;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Frozen v40/v41 [`super::Record`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub(crate) struct Record {
    pub format: u32,
    pub owner: u64,
    pub made: Made,
    pub kind: Option<CellKind>,
    pub keks: Vec<Kek>,
    pub shredded: bool,
    pub deks: Vec<Dek>,
    pub inherited: Vec<InheritedDek>,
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
    pub(crate) fn into_current(self) -> super::Record {
        super::Record {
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
            swaps: self.swaps,
            promoting: self.promoting,
            opened: self.opened,
            legacy: self.legacy.map(EpochState::into_current),
            paths_from: self.paths_from,
            origin_paths_from: self.origin_paths_from,
            level: self.level,
            wal: self.wal,
            unknown: UnknownFields::new(),
            nested_unknown: None,
        }
    }

    pub(crate) fn try_from_current(r: &super::Record, format: u32) -> Option<Self> {
        if r.has_unknown() {
            return None;
        }
        let legacy = match &r.legacy {
            Some(state) => Some(EpochState::try_from_current(state, state.format.min(format))?),
            None => None,
        };
        Some(Self {
            format,
            owner: r.owner,
            made: r.made,
            kind: r.kind,
            keks: r.keks.clone(),
            shredded: r.shredded,
            deks: r.deks.clone(),
            inherited: r.inherited.clone(),
            epoch: r.epoch,
            holder: r.holder,
            token: r.token,
            swaps: r.swaps,
            promoting: r.promoting,
            opened: r.opened,
            legacy,
            paths_from: r.paths_from,
            origin_paths_from: r.origin_paths_from,
            level: r.level,
            wal: r.wal,
        })
    }
}

/// Frozen v40/v41 [`super::EpochState`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub(crate) struct EpochState {
    pub format: u32,
    pub epoch: u64,
    pub n: u64,
    pub end: u64,
    pub runs: Vec<(u64, u64)>,
    pub closed_end: u64,
    pub checkpoint: Option<(u64, u64)>,
    pub versions: Vec<Version>,
    pub dropped: Vec<u64>,
    pub fast_wal: Option<FastWal>,
}

impl EpochState {
    pub(crate) fn into_current(self) -> super::EpochState {
        super::EpochState {
            format: self.format,
            epoch: self.epoch,
            n: self.n,
            end: self.end,
            runs: self.runs,
            closed_end: self.closed_end,
            checkpoint: self.checkpoint,
            versions: self.versions,
            dropped: self.dropped,
            fast_wal: self.fast_wal,
            unknown: UnknownFields::new(),
            nested_unknown: None,
        }
    }

    pub(crate) fn try_from_current(s: &super::EpochState, format: u32) -> Option<Self> {
        if s.has_unknown() {
            return None;
        }
        Some(Self {
            format,
            epoch: s.epoch,
            n: s.n,
            end: s.end,
            runs: s.runs.clone(),
            closed_end: s.closed_end,
            checkpoint: s.checkpoint,
            versions: s.versions.clone(),
            dropped: s.dropped.clone(),
            fast_wal: s.fast_wal.clone(),
        })
    }
}

/// Frozen v31..=v41 [`super::Reference`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub(crate) struct Reference {
    pub format: u32,
    pub owner: u64,
}

impl From<Reference> for super::Reference {
    fn from(v: Reference) -> Self {
        Self { format: v.format, owner: v.owner, unknown: UnknownFields::new() }
    }
}

/// Frozen v34..=v41 [`super::Mirror`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub(crate) struct Mirror {
    pub format: u32,
    pub state: MirrorState,
}

impl From<Mirror> for super::Mirror {
    fn from(v: Mirror) -> Self {
        Self { format: v.format, state: v.state, unknown: UnknownFields::new() }
    }
}

/// Frozen v31..=v41 [`super::Retired`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub(crate) struct Retired {
    pub format: u32,
}

impl From<Retired> for super::Retired {
    fn from(v: Retired) -> Self {
        Self { format: v.format, unknown: UnknownFields::new() }
    }
}

/// Frozen v31..=v41 [`passed::Usage`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub(crate) struct Usage {
    pub measured: u64,
    pub kinds: BTreeMap<String, Sum>,
}

impl From<Usage> for passed::Usage {
    fn from(v: Usage) -> Self {
        Self { measured: v.measured, kinds: v.kinds, unknown: UnknownFields::new() }
    }
}

/// Frozen v31..=v41 [`passed::Passed`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub(crate) struct Passed {
    pub listing: Option<[u8; 32]>,
    pub usage: Usage,
}

impl From<Passed> for passed::Passed {
    fn from(v: Passed) -> Self {
        Self { listing: v.listing, usage: v.usage.into(), unknown: UnknownFields::new() }
    }
}

/// Frozen v31..=v41 [`passed::CollectorLease`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub(crate) struct CollectorLease {
    pub format: u32,
    pub epoch: u64,
    pub holder: u64,
    pub until: u64,
    pub ended: u64,
    pub passed: Option<Passed>,
}

impl From<CollectorLease> for passed::CollectorLease {
    fn from(v: CollectorLease) -> Self {
        Self {
            format: v.format,
            epoch: v.epoch,
            holder: v.holder,
            until: v.until,
            ended: v.ended,
            passed: v.passed.map(Into::into),
            unknown: UnknownFields::new(),
        }
    }
}

impl CollectorLease {
    pub(crate) fn try_from_current(l: &passed::CollectorLease, format: u32) -> Option<Self> {
        if l.has_unknown() {
            return None;
        }
        Some(Self {
            format,
            epoch: l.epoch,
            holder: l.holder,
            until: l.until,
            ended: l.ended,
            passed: l.passed.as_ref().map(|p| Passed {
                listing: p.listing,
                usage: Usage { measured: p.usage.measured, kinds: p.usage.kinds.clone() },
            }),
        })
    }
}

/// Frozen v31..=v41 [`identity::Identity`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub(crate) struct Identity {
    pub format: u32,
    pub number: u16,
    pub id: u64,
}

impl From<Identity> for identity::Identity {
    fn from(v: Identity) -> Self {
        Self { format: v.format, number: v.number, id: v.id, unknown: UnknownFields::new() }
    }
}

/// Frozen v31..=v41 [`identity::Details`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub(crate) struct Details {
    pub provider: Option<String>,
    pub region: Option<String>,
    pub url: Option<String>,
    pub endpoint: Option<String>,
    pub kms: Option<String>,
    pub master_key_id: Option<String>,
}

impl From<Details> for identity::Details {
    fn from(v: Details) -> Self {
        Self {
            provider: v.provider,
            region: v.region,
            url: v.url,
            endpoint: v.endpoint,
            kms: v.kms,
            master_key_id: v.master_key_id,
            unknown: UnknownFields::new(),
        }
    }
}

/// Frozen v31..=v41 [`identity::Entry`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub(crate) struct Entry {
    pub number: u16,
    pub id: u64,
    pub details: Details,
}

impl From<Entry> for identity::Entry {
    fn from(v: Entry) -> Self {
        Self {
            number: v.number,
            id: v.id,
            details: v.details.into(),
            unknown: UnknownFields::new(),
        }
    }
}

/// Frozen v31..=v41 [`identity::Registry`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub(crate) struct Registry {
    pub format: u32,
    pub version: u64,
    pub buckets: Vec<Entry>,
}

impl From<Registry> for identity::Registry {
    fn from(v: Registry) -> Self {
        Self {
            format: v.format,
            version: v.version,
            buckets: v.buckets.into_iter().map(Into::into).collect(),
            unknown: UnknownFields::new(),
        }
    }
}

impl Registry {
    pub(crate) fn try_from_current(r: &identity::Registry, format: u32) -> Option<Self> {
        if r.has_unknown() {
            return None;
        }
        Some(Self {
            format,
            version: r.version,
            buckets: r
                .buckets
                .iter()
                .map(|e| Entry {
                    number: e.number,
                    id: e.id,
                    details: Details {
                        provider: e.details.provider.clone(),
                        region: e.details.region.clone(),
                        url: e.details.url.clone(),
                        endpoint: e.details.endpoint.clone(),
                        kms: e.details.kms.clone(),
                        master_key_id: e.details.master_key_id.clone(),
                    },
                })
                .collect(),
        })
    }
}

/// Frozen v31..=v41 [`crate::objectid::BlockTaker`].
#[cfg(feature = "full")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub(crate) struct BlockTaker {
    pub format: u32,
    pub taker: u64,
}

#[cfg(feature = "full")]
impl From<BlockTaker> for crate::objectid::BlockTaker {
    fn from(v: BlockTaker) -> Self {
        Self { format: v.format, taker: v.taker, unknown: UnknownFields::new() }
    }
}

/// Frozen v31..=v41 [`crate::evidence::Footer`].
#[cfg(feature = "full")]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TypeFingerprint)]
pub(crate) struct Footer {
    pub format: u32,
    pub key: String,
}

#[cfg(feature = "full")]
impl From<Footer> for crate::evidence::Footer {
    fn from(v: Footer) -> Self {
        Self { format: v.format, key: v.key, unknown: UnknownFields::new() }
    }
}

/// Frozen v31..=v41 [`crate::recovery::State`] (bincode wire layout for checkpoint footers).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct State<P = Extents> {
    pub cell: CellId,
    pub extents: P,
    pub next_sequence: u64,
    pub root: Option<Vec<u8>>,
    pub last_commit: Option<u64>,
    pub through: Option<u64>,
    pub spent: Spent,
    pub capacity: Option<u64>,
    pub begun: Option<Begun>,
    #[serde(skip)]
    pub lengths: crate::recovery::Lengths,
}

impl TypeFingerprint for State {
    fn fingerprint() -> String {
        format!(
            "struct {{cell:{},extents:OrdMap<{},{}>,next_sequence:{},root:{},last_commit:{},through:{},spent:{},capacity:{},begun:{}}}",
            CellId::fingerprint(),
            ExtentId::fingerprint(),
            Location::fingerprint(),
            u64::fingerprint(),
            Option::<Vec<u8>>::fingerprint(),
            Option::<u64>::fingerprint(),
            Option::<u64>::fingerprint(),
            Spent::fingerprint(),
            Option::<u64>::fingerprint(),
            Option::<Begun>::fingerprint(),
        )
    }
}

impl State<BTreeMap<ExtentId, Location>> {
    pub(crate) fn into_current(self) -> crate::recovery::State {
        crate::recovery::State {
            cell: self.cell,
            extents: self.extents.into_iter().collect(),
            next_sequence: self.next_sequence,
            root: self.root,
            last_commit: self.last_commit,
            through: self.through,
            spent: self.spent,
            capacity: self.capacity,
            begun: self.begun,
            lengths: self.lengths,
            unknown: UnknownFields::new(),
            footer_unknown: UnknownFields::new(),
        }
    }
}

#[cfg(feature = "full")]
impl State<Extents> {
    pub(crate) fn try_from_current(s: &crate::recovery::State) -> Option<Self> {
        if !s.unknown.is_empty() || !s.footer_unknown.is_empty() {
            return None;
        }
        Some(Self {
            cell: s.cell,
            extents: s.extents.clone(),
            next_sequence: s.next_sequence,
            root: s.root.clone(),
            last_commit: s.last_commit,
            through: s.through,
            spent: s.spent.clone(),
            capacity: s.capacity,
            begun: s.begun.clone(),
            lengths: s.lengths.clone(),
        })
    }
}
