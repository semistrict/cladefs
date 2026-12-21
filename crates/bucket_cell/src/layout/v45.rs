// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Protobuf wire codecs (`prost::Message` with `#[prost(unknown_fields)]`) for `bucket layout`
//! v45+ (`STORAGE_KEEP_UNKNOWN_FIELDS`).
//!
//! Every object keeps its 4-byte LE format version prefix followed by a Protobuf message. Untrusted
//! input is size-capped before `prost::Message::decode`, then validated once at the boundary
//! (collection limits, duplicate IDs, exact fixed-array sizes, known enum values, and non-colliding
//! unknown tags). Writers enforce the same limits.

use super::{
    ActiveWal, CellId, EpochState, FastWal, Fsync, Location, MAX_VERSIONS, Mirror, MirrorState,
    Origin, Record, Reference, Retired, SharedWal, SharedWalKey, Transfer, Version, WalPeer,
};
use crate::Error;
use crate::cell::Kind as CellKind;
use crate::identity::{Details, Entry, Identity, Registry};
use crate::keys::{Dek, InheritedDek, Kek};
use crate::passed::{CollectorLease, Passed, Sum, Usage};
use crate::record::Made;
use crate::recovery::{Begun, State};
use extent_device::ExtentId;
use extent_frame::UnknownFields;
use extent_frame::spent::Spent;
use extent_frame::table::TableFooterLeftovers;
use extent_keys::Wrapped;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

/// First bucket layout version using Protobuf wire encoding so fields added by newer builds are
/// preserved across rewrites and copies.
pub const PROTO_MIN_VERSION: u32 = 45;

// ---------------------------------------------------------------------------
// Single-pointer boxed wire leftovers (`Option<Box<...>>`, 8 B when empty)
// ---------------------------------------------------------------------------

/// Discriminant of a [`Made`] variant that carries variant-specific unknown fields (`ProtoEmpty`
/// or `ProtoForking`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MadeVariantKind {
    Root,
    Own,
    Forking,
}

impl MadeVariantKind {
    fn of(made: Made) -> Option<Self> {
        match made {
            Made::Root => Some(Self::Root),
            Made::Own => Some(Self::Own),
            Made::Forking { .. } => Some(Self::Forking),
            Made::Clone(_) => None,
        }
    }
}

fn made_origin(made: Made) -> Option<Origin> {
    match made {
        Made::Forking { origin, .. } | Made::Clone(origin) => Some(origin),
        Made::Root | Made::Own => None,
    }
}

/// Boxed wire leftovers for [`Record`] and its nested `ProtoMade` / `ProtoOrigin` / `ProtoWalPeer`
/// sub-messages. Costs one pointer (`8` bytes) and allocates nothing when empty. Nested
/// sub-message leftovers are bound to their owning value so replacing or clearing `wal_peer`,
/// `made`, or `origin` never leaks stale unknown fields onto a replacement or blocks pre-v45
/// encoding.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct RecordLeftovers(Option<Box<RecordLeftoversInner>>);

const _: () = assert!(std::mem::size_of::<RecordLeftovers>() == std::mem::size_of::<usize>());

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct RecordLeftoversInner {
    record: prost::UnknownFieldList,
    made: prost::UnknownFieldList,
    made_variant: Option<(MadeVariantKind, prost::UnknownFieldList)>,
    origin: Option<(Origin, prost::UnknownFieldList)>,
    wal_peer: Option<(WalPeer, prost::UnknownFieldList)>,
}

impl RecordLeftoversInner {
    fn is_empty(&self) -> bool {
        self.record.is_empty()
            && self.made.is_empty()
            && self.made_variant.is_none()
            && self.origin.is_none()
            && self.wal_peer.is_none()
    }
}

impl RecordLeftovers {
    pub const fn new() -> Self {
        Self(None)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    fn from_parts(
        record: prost::UnknownFieldList,
        made: prost::UnknownFieldList,
        made_variant: Option<(MadeVariantKind, prost::UnknownFieldList)>,
        origin: Option<(Origin, prost::UnknownFieldList)>,
        wal_peer: Option<(WalPeer, prost::UnknownFieldList)>,
    ) -> Self {
        let inner = RecordLeftoversInner {
            record,
            made,
            made_variant: made_variant.filter(|(_, u)| !u.is_empty()),
            origin: origin.filter(|(_, u)| !u.is_empty()),
            wal_peer: wal_peer.filter(|(_, u)| !u.is_empty()),
        };
        if inner.is_empty() { Self(None) } else { Self(Some(Box::new(inner))) }
    }

    fn normalize(&mut self) {
        if self.0.as_ref().is_some_and(|i| i.is_empty()) {
            self.0 = None;
        }
    }

    fn inner_mut(&mut self) -> &mut RecordLeftoversInner {
        self.0.get_or_insert_with(|| Box::new(RecordLeftoversInner::default()))
    }

    pub(crate) fn has_for(&self, made: Made, wal_peer: Option<&WalPeer>) -> bool {
        let Some(i) = self.0.as_deref() else {
            return false;
        };
        !i.record.is_empty()
            || !i.made.is_empty()
            || self.made_variant_fields_for(made).is_some()
            || self.origin_fields_for(made).is_some()
            || self.wal_peer_fields_for(wal_peer).is_some()
    }

    pub(crate) fn prune_for(&mut self, made: Made, wal_peer: Option<&WalPeer>) {
        if let Some(i) = self.0.as_deref_mut() {
            if i.made_variant.as_ref().is_some_and(|(k, _)| MadeVariantKind::of(made) != Some(*k)) {
                i.made_variant = None;
            }
            if i.origin.as_ref().is_some_and(|(o, _)| made_origin(made) != Some(*o)) {
                i.origin = None;
            }
            if i.wal_peer.as_ref().is_some_and(|(p, _)| wal_peer != Some(p)) {
                i.wal_peer = None;
            }
            self.normalize();
        }
    }

    pub(crate) fn pruned_for(&self, made: Made, wal_peer: Option<&WalPeer>) -> Self {
        let mut copy = self.clone();
        copy.prune_for(made, wal_peer);
        copy
    }

    pub fn with_record(mut self, list: prost::UnknownFieldList) -> Self {
        if !list.is_empty() || self.0.is_some() {
            self.inner_mut().record = list;
            self.normalize();
        }
        self
    }

    pub fn with_made(mut self, list: prost::UnknownFieldList) -> Self {
        if !list.is_empty() || self.0.is_some() {
            self.inner_mut().made = list;
            self.normalize();
        }
        self
    }

    pub fn with_made_variant(mut self, made: Made, list: prost::UnknownFieldList) -> Self {
        match (MadeVariantKind::of(made), list.is_empty()) {
            (Some(kind), false) => {
                self.inner_mut().made_variant = Some((kind, list));
            }
            _ => {
                if let Some(i) = self.0.as_deref_mut() {
                    i.made_variant = None;
                    self.normalize();
                }
            }
        }
        self
    }

    pub fn with_origin(mut self, origin: Origin, list: prost::UnknownFieldList) -> Self {
        if list.is_empty() {
            if let Some(i) = self.0.as_deref_mut() {
                i.origin = None;
                self.normalize();
            }
        } else {
            self.inner_mut().origin = Some((origin, list));
        }
        self
    }

    pub fn with_wal_peer(mut self, peer: WalPeer, list: prost::UnknownFieldList) -> Self {
        if list.is_empty() {
            if let Some(i) = self.0.as_deref_mut() {
                i.wal_peer = None;
                self.normalize();
            }
        } else {
            self.inner_mut().wal_peer = Some((peer, list));
        }
        self
    }

    pub fn record_fields(&self) -> Option<&prost::UnknownFieldList> {
        self.0.as_deref().map(|i| &i.record).filter(|u| !u.is_empty())
    }

    pub fn made_fields(&self) -> Option<&prost::UnknownFieldList> {
        self.0.as_deref().map(|i| &i.made).filter(|u| !u.is_empty())
    }

    pub fn made_variant_fields_for(&self, made: Made) -> Option<&prost::UnknownFieldList> {
        let kind = MadeVariantKind::of(made)?;
        self.0
            .as_deref()
            .and_then(|i| i.made_variant.as_ref())
            .filter(|(k, u)| *k == kind && !u.is_empty())
            .map(|(_, u)| u)
    }

    pub fn origin_fields_for(&self, made: Made) -> Option<&prost::UnknownFieldList> {
        let origin = made_origin(made)?;
        self.0
            .as_deref()
            .and_then(|i| i.origin.as_ref())
            .filter(|(o, u)| *o == origin && !u.is_empty())
            .map(|(_, u)| u)
    }

    pub fn wal_peer_fields_for(&self, peer: Option<&WalPeer>) -> Option<&prost::UnknownFieldList> {
        let peer = peer?;
        self.0
            .as_deref()
            .and_then(|i| i.wal_peer.as_ref())
            .filter(|(p, u)| p == peer && !u.is_empty())
            .map(|(_, u)| u)
    }
}

impl std::fmt::Debug for RecordLeftovers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RecordLeftovers").field(&self.0).finish()
    }
}

/// Boxed wire leftovers for [`EpochState`] and its nested `ProtoCheckpointRef`, `ProtoVersion`,
/// `ProtoFastWal`, `ProtoActiveWal`, `ProtoSharedWal`, and `ProtoSharedWalKey` sub-messages.
/// Nested sub-message leftovers are bound to their owning coordinates so replacing or clearing
/// `checkpoint`, `versions`, or `fast_wal` drops stale leftovers cleanly.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct EpochStateLeftovers(Option<Box<EpochStateLeftoversInner>>);

const _: () = assert!(std::mem::size_of::<EpochStateLeftovers>() == std::mem::size_of::<usize>());

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct EpochStateLeftoversInner {
    state: prost::UnknownFieldList,
    checkpoint: Option<((u64, u64), prost::UnknownFieldList)>,
    versions: BTreeMap<u64, prost::UnknownFieldList>,
    fast_wal: Option<(Fsync, prost::UnknownFieldList)>,
    active_wal: Option<((u64, String), prost::UnknownFieldList)>,
    shared_wal: Option<((u64, u64, u64), prost::UnknownFieldList)>,
    shared_wal_key: Option<((u32, [u8; extent_keys::WRAPPED_LEN]), prost::UnknownFieldList)>,
}

impl EpochStateLeftoversInner {
    fn is_empty(&self) -> bool {
        self.state.is_empty()
            && self.checkpoint.is_none()
            && self.versions.is_empty()
            && self.fast_wal.is_none()
            && self.active_wal.is_none()
            && self.shared_wal.is_none()
            && self.shared_wal_key.is_none()
    }
}

impl EpochStateLeftovers {
    pub const fn new() -> Self {
        Self(None)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    #[allow(clippy::too_many_arguments)]
    fn from_parts(
        state: prost::UnknownFieldList,
        checkpoint: Option<((u64, u64), prost::UnknownFieldList)>,
        mut versions: BTreeMap<u64, prost::UnknownFieldList>,
        fast_wal: Option<(Fsync, prost::UnknownFieldList)>,
        active_wal: Option<((u64, String), prost::UnknownFieldList)>,
        shared_wal: Option<((u64, u64, u64), prost::UnknownFieldList)>,
        shared_wal_key: Option<((u32, [u8; extent_keys::WRAPPED_LEN]), prost::UnknownFieldList)>,
    ) -> Self {
        versions.retain(|_, u| !u.is_empty());
        let inner = EpochStateLeftoversInner {
            state,
            checkpoint: checkpoint.filter(|(_, u)| !u.is_empty()),
            versions,
            fast_wal: fast_wal.filter(|(_, u)| !u.is_empty()),
            active_wal: active_wal.filter(|(_, u)| !u.is_empty()),
            shared_wal: shared_wal.filter(|(_, u)| !u.is_empty()),
            shared_wal_key: shared_wal_key.filter(|(_, u)| !u.is_empty()),
        };
        if inner.is_empty() { Self(None) } else { Self(Some(Box::new(inner))) }
    }

    fn normalize(&mut self) {
        if self.0.as_ref().is_some_and(|i| i.is_empty()) {
            self.0 = None;
        }
    }

    fn inner_mut(&mut self) -> &mut EpochStateLeftoversInner {
        self.0.get_or_insert_with(|| Box::new(EpochStateLeftoversInner::default()))
    }

    pub(crate) fn has_for(
        &self,
        checkpoint: Option<(u64, u64)>,
        versions: &[Version],
        fast_wal: Option<&FastWal>,
    ) -> bool {
        let Some(i) = self.0.as_deref() else {
            return false;
        };
        if !i.state.is_empty()
            || self.checkpoint_fields_for(checkpoint).is_some()
            || self.fast_wal_fields_for(fast_wal).is_some()
            || self.active_wal_fields_for(fast_wal).is_some()
            || self.shared_wal_fields_for(fast_wal).is_some()
            || self.shared_wal_key_fields_for(fast_wal).is_some()
        {
            return true;
        }
        versions.iter().any(|v| i.versions.contains_key(&v.id))
    }

    pub(crate) fn prune_for(
        &mut self,
        checkpoint: Option<(u64, u64)>,
        versions: &[Version],
        fast_wal: Option<&FastWal>,
    ) {
        if let Some(i) = self.0.as_deref_mut() {
            if i.checkpoint.as_ref().is_some_and(|(c, _)| checkpoint != Some(*c)) {
                i.checkpoint = None;
            }
            if !i.versions.is_empty() {
                i.versions.retain(|&id, _| versions.iter().any(|v| v.id == id));
            }
            let fw_fsync = fast_wal.map(|fw| fw.fsync);
            if i.fast_wal.as_ref().is_some_and(|(f, _)| fw_fsync != Some(*f)) {
                i.fast_wal = None;
            }
            let aw = fast_wal.and_then(|fw| fw.active.as_ref());
            if i.active_wal
                .as_ref()
                .is_some_and(|((ep, bkt), _)| aw.is_none_or(|a| a.epoch != *ep || a.bucket != *bkt))
            {
                i.active_wal = None;
            }
            let sh = aw.and_then(|a| a.shared.as_ref());
            if i.shared_wal.as_ref().is_some_and(|((inc, se, ss), _)| {
                sh.is_none_or(|s| {
                    s.host_incarnation != *inc || s.stream_epoch != *se || s.start_seg != *ss
                })
            }) {
                i.shared_wal = None;
            }
            let key = sh.and_then(|s| s.key.as_ref());
            if i.shared_wal_key.as_ref().is_some_and(|((dek_gen, wrapped), _)| {
                key.is_none_or(|k| k.dek_generation != *dek_gen || k.wrapped != *wrapped)
            }) {
                i.shared_wal_key = None;
            }
            self.normalize();
        }
    }

    pub(crate) fn pruned_for(
        &self,
        checkpoint: Option<(u64, u64)>,
        versions: &[Version],
        fast_wal: Option<&FastWal>,
    ) -> Self {
        let mut copy = self.clone();
        copy.prune_for(checkpoint, versions, fast_wal);
        copy
    }

    pub(crate) fn clear_versions(&mut self) {
        if let Some(i) = self.0.as_deref_mut() {
            i.versions.clear();
            self.normalize();
        }
    }

    pub(crate) fn remove_version(&mut self, id: u64) {
        if let Some(i) = self.0.as_deref_mut() {
            i.versions.remove(&id);
            self.normalize();
        }
    }

    pub(crate) fn retain_versions(&mut self, mut keep: impl FnMut(u64) -> bool) {
        if let Some(i) = self.0.as_deref_mut() {
            i.versions.retain(|&id, _| keep(id));
            self.normalize();
        }
    }

    pub fn with_state(mut self, list: prost::UnknownFieldList) -> Self {
        if !list.is_empty() || self.0.is_some() {
            self.inner_mut().state = list;
            self.normalize();
        }
        self
    }

    pub fn with_checkpoint(mut self, coord: (u64, u64), list: prost::UnknownFieldList) -> Self {
        if list.is_empty() {
            if let Some(i) = self.0.as_deref_mut() {
                i.checkpoint = None;
                self.normalize();
            }
        } else {
            self.inner_mut().checkpoint = Some((coord, list));
        }
        self
    }

    pub fn with_version(mut self, id: u64, list: prost::UnknownFieldList) -> Self {
        if list.is_empty() {
            self.remove_version(id);
        } else {
            self.inner_mut().versions.insert(id, list);
        }
        self
    }

    pub fn with_fast_wal(mut self, fsync: Fsync, list: prost::UnknownFieldList) -> Self {
        if list.is_empty() {
            if let Some(i) = self.0.as_deref_mut() {
                i.fast_wal = None;
                self.normalize();
            }
        } else {
            self.inner_mut().fast_wal = Some((fsync, list));
        }
        self
    }

    pub fn with_active_wal(
        mut self,
        epoch: u64,
        bucket: String,
        list: prost::UnknownFieldList,
    ) -> Self {
        if list.is_empty() {
            if let Some(i) = self.0.as_deref_mut() {
                i.active_wal = None;
                self.normalize();
            }
        } else {
            self.inner_mut().active_wal = Some(((epoch, bucket), list));
        }
        self
    }

    pub fn with_shared_wal(mut self, shared: &SharedWal, list: prost::UnknownFieldList) -> Self {
        if list.is_empty() {
            if let Some(i) = self.0.as_deref_mut() {
                i.shared_wal = None;
                self.normalize();
            }
        } else {
            self.inner_mut().shared_wal =
                Some(((shared.host_incarnation, shared.stream_epoch, shared.start_seg), list));
        }
        self
    }

    pub fn with_shared_wal_key(
        mut self,
        key: &SharedWalKey,
        list: prost::UnknownFieldList,
    ) -> Self {
        if list.is_empty() {
            if let Some(i) = self.0.as_deref_mut() {
                i.shared_wal_key = None;
                self.normalize();
            }
        } else {
            self.inner_mut().shared_wal_key = Some(((key.dek_generation, key.wrapped), list));
        }
        self
    }

    pub fn state_fields(&self) -> Option<&prost::UnknownFieldList> {
        self.0.as_deref().map(|i| &i.state).filter(|u| !u.is_empty())
    }

    pub fn checkpoint_fields_for(
        &self,
        coord: Option<(u64, u64)>,
    ) -> Option<&prost::UnknownFieldList> {
        let coord = coord?;
        self.0
            .as_deref()
            .and_then(|i| i.checkpoint.as_ref())
            .filter(|(c, u)| *c == coord && !u.is_empty())
            .map(|(_, u)| u)
    }

    pub fn version_fields(&self, id: u64) -> Option<&prost::UnknownFieldList> {
        self.0.as_deref().and_then(|i| i.versions.get(&id))
    }

    pub fn fast_wal_fields_for(&self, fw: Option<&FastWal>) -> Option<&prost::UnknownFieldList> {
        let fw = fw?;
        self.0
            .as_deref()
            .and_then(|i| i.fast_wal.as_ref())
            .filter(|(f, u)| *f == fw.fsync && !u.is_empty())
            .map(|(_, u)| u)
    }

    pub fn active_wal_fields_for(&self, fw: Option<&FastWal>) -> Option<&prost::UnknownFieldList> {
        let aw = fw?.active.as_ref()?;
        self.0
            .as_deref()
            .and_then(|i| i.active_wal.as_ref())
            .filter(|((ep, bkt), u)| *ep == aw.epoch && *bkt == aw.bucket && !u.is_empty())
            .map(|(_, u)| u)
    }

    pub fn shared_wal_fields_for(&self, fw: Option<&FastWal>) -> Option<&prost::UnknownFieldList> {
        let sh = fw?.active.as_ref()?.shared.as_ref()?;
        self.0
            .as_deref()
            .and_then(|i| i.shared_wal.as_ref())
            .filter(|((inc, se, ss), u)| {
                *inc == sh.host_incarnation
                    && *se == sh.stream_epoch
                    && *ss == sh.start_seg
                    && !u.is_empty()
            })
            .map(|(_, u)| u)
    }

    pub fn shared_wal_key_fields_for(
        &self,
        fw: Option<&FastWal>,
    ) -> Option<&prost::UnknownFieldList> {
        let k = fw?.active.as_ref()?.shared.as_ref()?.key.as_ref()?;
        self.0
            .as_deref()
            .and_then(|i| i.shared_wal_key.as_ref())
            .filter(|((dek_gen, wrapped), u)| {
                *dek_gen == k.dek_generation && *wrapped == k.wrapped && !u.is_empty()
            })
            .map(|(_, u)| u)
    }
}

impl std::fmt::Debug for EpochStateLeftovers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("EpochStateLeftovers").field(&self.0).finish()
    }
}

/// Boxed wire leftovers carried by [`super::Head`] for both its taking [`Record`] and its newest
/// [`EpochState`]. Costs one pointer (`8` bytes) and allocates nothing when empty.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct HeadLeftovers(Option<Box<HeadLeftoversInner>>);

const _: () = assert!(std::mem::size_of::<HeadLeftovers>() == std::mem::size_of::<usize>());

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct HeadLeftoversInner {
    record: RecordLeftovers,
    state: EpochStateLeftovers,
}

impl HeadLeftovers {
    pub const fn new() -> Self {
        Self(None)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    pub fn from_parts(record: RecordLeftovers, state: EpochStateLeftovers) -> Self {
        if record.is_empty() && state.is_empty() {
            Self(None)
        } else {
            Self(Some(Box::new(HeadLeftoversInner { record, state })))
        }
    }

    fn normalize(&mut self) {
        if self.0.as_ref().is_some_and(|i| i.record.is_empty() && i.state.is_empty()) {
            self.0 = None;
        }
    }

    pub fn record(&self) -> RecordLeftovers {
        self.0.as_deref().map(|i| i.record.clone()).unwrap_or_default()
    }

    pub fn state(&self) -> EpochStateLeftovers {
        self.0.as_deref().map(|i| i.state.clone()).unwrap_or_default()
    }

    pub(crate) fn prune_for(
        &mut self,
        made: Made,
        wal_peer: Option<&WalPeer>,
        checkpoint: Option<(u64, u64)>,
        versions: &[Version],
        fast_wal: Option<&FastWal>,
    ) {
        if let Some(i) = self.0.as_deref_mut() {
            i.record.prune_for(made, wal_peer);
            i.state.prune_for(checkpoint, versions, fast_wal);
            self.normalize();
        }
    }

    pub(crate) fn remove_version(&mut self, id: u64) {
        if let Some(i) = self.0.as_deref_mut() {
            i.state.remove_version(id);
            self.normalize();
        }
    }

    pub(crate) fn retain_versions(&mut self, keep: impl FnMut(u64) -> bool) {
        if let Some(i) = self.0.as_deref_mut() {
            i.state.retain_versions(keep);
            self.normalize();
        }
    }
}

impl std::fmt::Debug for HeadLeftovers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("HeadLeftovers").field(&self.0).finish()
    }
}

/// Boxed wire leftovers for [`State`] (`recovery::State`, its enclosing checkpoint
/// `TableFooter`/`Appendix`, and its `ProtoCheckpointAppendix` payload). `Begun` owns its own
/// 8-byte `UnknownFields` so clearing or starting a new `Begun` never inherits stale leftovers.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct StateLeftovers(Option<Box<StateLeftoversInner>>);

const _: () = assert!(std::mem::size_of::<StateLeftovers>() == std::mem::size_of::<usize>());

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct StateLeftoversInner {
    state: prost::UnknownFieldList,
    table_footer: TableFooterLeftovers,
    appendix: prost::UnknownFieldList,
}

impl StateLeftoversInner {
    fn is_empty(&self) -> bool {
        self.state.is_empty() && self.table_footer.is_empty() && self.appendix.is_empty()
    }
}

impl StateLeftovers {
    pub const fn new() -> Self {
        Self(None)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    fn normalize(&mut self) {
        if self.0.as_ref().is_some_and(|i| i.is_empty()) {
            self.0 = None;
        }
    }

    fn inner_mut(&mut self) -> &mut StateLeftoversInner {
        self.0.get_or_insert_with(|| Box::new(StateLeftoversInner::default()))
    }

    fn from_state_list(state: prost::UnknownFieldList) -> Self {
        if state.is_empty() {
            Self(None)
        } else {
            Self(Some(Box::new(StateLeftoversInner {
                state,
                table_footer: TableFooterLeftovers::new(),
                appendix: prost::UnknownFieldList::new(),
            })))
        }
    }

    #[cfg(feature = "full")]
    pub(crate) fn has_state_unknown(&self) -> bool {
        self.0.as_deref().is_some_and(|i| !i.state.is_empty())
    }

    pub(crate) fn set_table_footer(&mut self, table_footer: TableFooterLeftovers) {
        if !table_footer.is_empty() || self.0.is_some() {
            self.inner_mut().table_footer = table_footer;
            self.normalize();
        }
    }

    pub(crate) fn set_appendix(&mut self, appendix: prost::UnknownFieldList) {
        if !appendix.is_empty() || self.0.is_some() {
            self.inner_mut().appendix = appendix;
            self.normalize();
        }
    }

    pub fn with_state(mut self, list: prost::UnknownFieldList) -> Self {
        if !list.is_empty() || self.0.is_some() {
            self.inner_mut().state = list;
            self.normalize();
        }
        self
    }

    pub fn with_table_footer(mut self, table_footer: TableFooterLeftovers) -> Self {
        self.set_table_footer(table_footer);
        self
    }

    pub fn with_appendix(mut self, list: prost::UnknownFieldList) -> Self {
        self.set_appendix(list);
        self
    }

    pub fn state_fields(&self) -> Option<&prost::UnknownFieldList> {
        self.0.as_deref().map(|i| &i.state).filter(|u| !u.is_empty())
    }

    pub fn table_footer(&self) -> Option<&TableFooterLeftovers> {
        self.0.as_deref().map(|i| &i.table_footer).filter(|t| !t.is_empty())
    }

    pub fn appendix_fields(&self) -> Option<&prost::UnknownFieldList> {
        self.0.as_deref().map(|i| &i.appendix).filter(|u| !u.is_empty())
    }
}

impl std::fmt::Debug for StateLeftovers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("StateLeftovers").field(&self.0).finish()
    }
}

/// Boxed wire leftovers owned directly by [`Passed`] (holding unknown fields for `Passed`, its
/// nested `Usage`, and its `ProtoKindSum` entries). Owned by `Passed` so replacing or clearing
/// `CollectorLease::passed` never attaches old pass leftovers to a new pass.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct PassedLeftovers(Option<Box<PassedLeftoversInner>>);

const _: () = assert!(std::mem::size_of::<PassedLeftovers>() == std::mem::size_of::<usize>());

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PassedLeftoversInner {
    passed: prost::UnknownFieldList,
    usage: prost::UnknownFieldList,
    usage_kinds: BTreeMap<String, prost::UnknownFieldList>,
}

impl PassedLeftoversInner {
    fn is_empty(&self) -> bool {
        self.passed.is_empty() && self.usage.is_empty() && self.usage_kinds.is_empty()
    }
}

impl PassedLeftovers {
    pub const fn new() -> Self {
        Self(None)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    pub(crate) fn has_for(&self, usage: &Usage) -> bool {
        let Some(i) = self.0.as_deref() else {
            return false;
        };
        !i.passed.is_empty()
            || !i.usage.is_empty()
            || usage.kinds.keys().any(|k| i.usage_kinds.contains_key(k))
    }

    fn from_parts(
        passed: prost::UnknownFieldList,
        usage: prost::UnknownFieldList,
        mut usage_kinds: BTreeMap<String, prost::UnknownFieldList>,
    ) -> Self {
        usage_kinds.retain(|_, u| !u.is_empty());
        let inner = PassedLeftoversInner { passed, usage, usage_kinds };
        if inner.is_empty() { Self(None) } else { Self(Some(Box::new(inner))) }
    }

    fn normalize(&mut self) {
        if self.0.as_ref().is_some_and(|i| i.is_empty()) {
            self.0 = None;
        }
    }

    fn inner_mut(&mut self) -> &mut PassedLeftoversInner {
        self.0.get_or_insert_with(|| Box::new(PassedLeftoversInner::default()))
    }

    pub fn with_passed(mut self, list: prost::UnknownFieldList) -> Self {
        if !list.is_empty() || self.0.is_some() {
            self.inner_mut().passed = list;
            self.normalize();
        }
        self
    }

    pub fn with_usage(mut self, list: prost::UnknownFieldList) -> Self {
        if !list.is_empty() || self.0.is_some() {
            self.inner_mut().usage = list;
            self.normalize();
        }
        self
    }

    pub fn with_usage_kind(
        mut self,
        kind: impl Into<String>,
        list: prost::UnknownFieldList,
    ) -> Self {
        let kind = kind.into();
        if list.is_empty() {
            if let Some(i) = self.0.as_deref_mut() {
                i.usage_kinds.remove(&kind);
                self.normalize();
            }
        } else {
            self.inner_mut().usage_kinds.insert(kind, list);
        }
        self
    }

    pub fn passed_fields(&self) -> Option<&prost::UnknownFieldList> {
        self.0.as_deref().map(|i| &i.passed).filter(|u| !u.is_empty())
    }

    pub fn usage_fields(&self) -> Option<&prost::UnknownFieldList> {
        self.0.as_deref().map(|i| &i.usage).filter(|u| !u.is_empty())
    }

    pub fn usage_kind_fields(&self, kind: &str) -> Option<&prost::UnknownFieldList> {
        self.0.as_deref().and_then(|i| i.usage_kinds.get(kind))
    }
}

impl std::fmt::Debug for PassedLeftovers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PassedLeftovers").field(&self.0).finish()
    }
}

/// Boxed wire leftovers for [`Registry`] and its nested [`Entry`] and [`Details`] sub-messages
/// (keyed by bucket `number`).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct RegistryLeftovers(Option<Box<RegistryLeftoversInner>>);

const _: () = assert!(std::mem::size_of::<RegistryLeftovers>() == std::mem::size_of::<usize>());

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct EntryLeftovers {
    entry: prost::UnknownFieldList,
    details: prost::UnknownFieldList,
}

impl EntryLeftovers {
    fn is_empty(&self) -> bool {
        self.entry.is_empty() && self.details.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct RegistryLeftoversInner {
    registry: prost::UnknownFieldList,
    entries: BTreeMap<u16, EntryLeftovers>,
}

impl RegistryLeftoversInner {
    fn is_empty(&self) -> bool {
        self.registry.is_empty() && self.entries.is_empty()
    }
}

impl RegistryLeftovers {
    pub const fn new() -> Self {
        Self(None)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    fn from_parts(
        registry: prost::UnknownFieldList,
        mut entries: BTreeMap<u16, EntryLeftovers>,
    ) -> Self {
        entries.retain(|_, e| !e.is_empty());
        let inner = RegistryLeftoversInner { registry, entries };
        if inner.is_empty() { Self(None) } else { Self(Some(Box::new(inner))) }
    }

    fn normalize(&mut self) {
        if self.0.as_ref().is_some_and(|i| i.is_empty()) {
            self.0 = None;
        }
    }

    fn inner_mut(&mut self) -> &mut RegistryLeftoversInner {
        self.0.get_or_insert_with(|| Box::new(RegistryLeftoversInner::default()))
    }

    pub fn with_registry(mut self, list: prost::UnknownFieldList) -> Self {
        if !list.is_empty() || self.0.is_some() {
            self.inner_mut().registry = list;
            self.normalize();
        }
        self
    }

    pub fn with_entry(mut self, number: u16, list: prost::UnknownFieldList) -> Self {
        if list.is_empty() {
            if let Some(i) = self.0.as_deref_mut()
                && let Some(e) = i.entries.get_mut(&number)
            {
                e.entry = prost::UnknownFieldList::new();
                if e.is_empty() {
                    i.entries.remove(&number);
                }
                self.normalize();
            }
        } else {
            self.inner_mut().entries.entry(number).or_default().entry = list;
        }
        self
    }

    pub fn with_entry_details(mut self, number: u16, list: prost::UnknownFieldList) -> Self {
        if list.is_empty() {
            if let Some(i) = self.0.as_deref_mut()
                && let Some(e) = i.entries.get_mut(&number)
            {
                e.details = prost::UnknownFieldList::new();
                if e.is_empty() {
                    i.entries.remove(&number);
                }
                self.normalize();
            }
        } else {
            self.inner_mut().entries.entry(number).or_default().details = list;
        }
        self
    }

    pub fn registry_fields(&self) -> Option<&prost::UnknownFieldList> {
        self.0.as_deref().map(|i| &i.registry).filter(|u| !u.is_empty())
    }

    pub fn entry_fields(&self, number: u16) -> Option<&prost::UnknownFieldList> {
        self.0
            .as_deref()
            .and_then(|i| i.entries.get(&number))
            .map(|e| &e.entry)
            .filter(|u| !u.is_empty())
    }

    pub fn entry_details_fields(&self, number: u16) -> Option<&prost::UnknownFieldList> {
        self.0
            .as_deref()
            .and_then(|i| i.entries.get(&number))
            .map(|e| &e.details)
            .filter(|u| !u.is_empty())
    }
}

impl std::fmt::Debug for RegistryLeftovers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RegistryLeftovers").field(&self.0).finish()
    }
}

pub(crate) const MAX_RECORD_BYTES: usize = 4 << 20;
pub(crate) const MAX_STATE_BYTES: usize = 4 << 20;
/// Checkpoint `recovery::State` wire limit matches v44's `extent_frame::MAX_FOOTER_LEN` (64 MiB).
/// Spent runs are packed delta-encoded varints so every `Spent` set that fit inside v44's 64 MiB
/// fixint bincode footer (up to 4,194,304 runs) encodes strictly smaller in v45 (worst-case
/// <= 50.3 MiB across `0..=u64::MAX`, and ~2–4 B/run for typical fragmented cells).
pub(crate) const MAX_CHECKPOINT_STATE_BYTES: usize = extent_frame::MAX_FOOTER_LEN as usize;
pub(crate) const MAX_LEASE_BYTES: usize = 1 << 20;
pub(crate) const MAX_REGISTRY_BYTES: usize = 1 << 20;
pub(crate) const MAX_SMALL_BYTES: usize = 64 << 10;
/// Checkpoint appendix lives in table data (not the footer), bounded by `MAX_PARTS * PART` as in
/// v44 rather than `MAX_FOOTER_LEN` or an artificial entry cap.
pub(crate) const MAX_APPENDIX_BYTES: u64 = extent_frame::MAX_PARTS * extent_frame::PART;
#[cfg(feature = "full")]
pub(crate) const MAX_EVIDENCE_BYTES: usize = 16 << 20;

pub(crate) const MAX_KEKS: usize = 1024;
pub(crate) const MAX_DEKS: usize = 1024;
pub(crate) const MAX_INHERITED: usize = 4096;
pub(crate) const MAX_RUNS: usize = 65_536;
pub(crate) const MAX_DROPPED: usize = 65_536;
pub(crate) const MAX_USAGE_KINDS: usize = 1024;
pub(crate) const MAX_REGISTRY_BUCKETS: usize = 4096;
/// Consistent with `MAX_CHECKPOINT_STATE_BYTES` (2 B/run minimum for packed delta varints); the
/// byte cap above is the hard wire bound.
pub(crate) const MAX_SPENT_RUNS: usize = MAX_CHECKPOINT_STATE_BYTES / 2;
pub(crate) const MAX_BEGUN_RUNS: usize = MAX_CHECKPOINT_STATE_BYTES / 16;

fn corrupt(what: &str, why: impl std::fmt::Display) -> Error {
    Error::Corrupt(format!("{what}: {why}"))
}

fn check_len(what: &str, len: usize, max: usize) -> Result<(), Error> {
    if len > max {
        return Err(corrupt(what, format!("{len} bytes exceeds limit of {max}")));
    }
    Ok(())
}

pub(crate) fn check_unknown_tags(
    what: &str,
    unknown: &prost::UnknownFieldList,
    known: &[u32],
) -> Result<(), Error> {
    for (tag, _) in unknown.iter() {
        if known.contains(&tag) {
            return Err(corrupt(what, format!("unknown_fields collides with known tag {tag}")));
        }
    }
    Ok(())
}

fn reject_tuple_unknown(what: &str, unknown: &prost::UnknownFieldList) -> Result<(), Error> {
    if !unknown.is_empty() {
        return Err(corrupt(what, "unexpected unknown fields on fixed tuple"));
    }
    Ok(())
}

fn finish_encode<M: prost::Message>(
    what: &str,
    format: u32,
    msg: &M,
    max: usize,
) -> Result<Vec<u8>, Error> {
    let body_len = msg.encoded_len();
    let total = 4usize.saturating_add(body_len);
    check_len(what, total, max)?;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&format.to_le_bytes());
    msg.encode(&mut out).expect("Vec<u8> has unbounded capacity");
    Ok(out)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn decode_body<M: prost::Message + Default>(
    what: &str,
    full_bytes: &[u8],
    max: usize,
) -> Result<M, Error> {
    check_len(what, full_bytes.len(), max)?;
    let rest = full_bytes.get(4..).ok_or_else(|| corrupt(what, "missing version"))?;
    M::decode(rest).map_err(|err| corrupt(what, format!("protobuf decode: {err}")))
}

fn cell_kind_to_u32(kind: CellKind) -> u32 {
    match kind {
        CellKind::RemovedFxfs => 0,
        CellKind::Sqlite => 1,
        CellKind::Memory => 2,
        CellKind::Disk => 3,
    }
}

fn cell_kind_from_u32(val: u32) -> Result<CellKind, Error> {
    match val {
        0 => Ok(CellKind::RemovedFxfs),
        1 => Ok(CellKind::Sqlite),
        2 => Ok(CellKind::Memory),
        3 => Ok(CellKind::Disk),
        other => Err(corrupt("record", format!("unknown cell kind {other}"))),
    }
}

fn fsync_to_u32(fsync: Fsync) -> u32 {
    match fsync {
        Fsync::Ordered => 0,
        Fsync::Replicated => 1,
        Fsync::FastWal => 2,
        Fsync::Wal => 3,
    }
}

fn fsync_from_u32(val: u32) -> Result<Fsync, Error> {
    match val {
        0 => Ok(Fsync::Ordered),
        1 => Ok(Fsync::Replicated),
        2 => Ok(Fsync::FastWal),
        3 => Ok(Fsync::Wal),
        other => Err(corrupt("fsync", format!("unknown fsync level {other}"))),
    }
}

// ---------------------------------------------------------------------------
// Record & EpochState
// ---------------------------------------------------------------------------

// Fixed tuple wire wrappers (`ProtoRunPair`, `ProtoBegunRun`, `ProtoEvidenceUnit`) capture
// unknown fields only to refuse them loudly as `Corrupt` on decode so the non-extensible contract
// never silently drops fields. Every structured domain message and nested sub-message below
// preserves unknown fields verbatim across rewrites and copies.

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoEmpty {
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoOrigin {
    #[prost(uint64, tag = "1")]
    parent_tenant: u64,
    #[prost(uint64, tag = "2")]
    parent_id: u64,
    #[prost(uint64, tag = "3")]
    at: u64,
    #[prost(uint64, tag = "4")]
    epoch: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoForking {
    #[prost(message, optional, tag = "1")]
    origin: Option<ProtoOrigin>,
    #[prost(uint64, tag = "2")]
    version: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Oneof)]
enum ProtoMadeKind {
    #[prost(message, tag = "1")]
    Root(ProtoEmpty),
    #[prost(message, tag = "2")]
    Own(ProtoEmpty),
    #[prost(message, tag = "3")]
    Forking(ProtoForking),
    #[prost(message, tag = "4")]
    Clone(ProtoOrigin),
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoMade {
    #[prost(oneof = "ProtoMadeKind", tags = "1, 2, 3, 4")]
    kind: Option<ProtoMadeKind>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoKek {
    #[prost(uint32, tag = "1")]
    generation: u32,
    #[prost(bytes = "vec", tag = "2")]
    wrapped: Vec<u8>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoDek {
    #[prost(uint32, tag = "1")]
    generation: u32,
    #[prost(uint32, tag = "2")]
    kek: u32,
    #[prost(bytes = "vec", tag = "3")]
    wrapped: Vec<u8>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoInheritedDek {
    #[prost(uint64, tag = "1")]
    cell_tenant: u64,
    #[prost(uint64, tag = "2")]
    cell_id: u64,
    #[prost(message, optional, tag = "3")]
    dek: Option<ProtoDek>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoWalPeer {
    #[prost(uint64, tag = "1")]
    epoch: u64,
    #[prost(bytes = "vec", tag = "2")]
    incarnation: Vec<u8>,
    #[prost(string, tag = "3")]
    addr: String,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoRunPair {
    #[prost(uint64, tag = "1")]
    from: u64,
    #[prost(uint64, tag = "2")]
    epoch: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoCheckpointRef {
    #[prost(uint64, tag = "1")]
    segment: u64,
    #[prost(uint64, tag = "2")]
    epoch: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoVersion {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(uint64, tag = "2")]
    at: u64,
    #[prost(uint64, tag = "3")]
    epoch: u64,
    #[prost(bool, tag = "4")]
    shared: bool,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoSharedWalKey {
    #[prost(uint32, tag = "1")]
    dek_generation: u32,
    #[prost(bytes = "vec", tag = "2")]
    wrapped: Vec<u8>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoSharedWal {
    #[prost(uint64, tag = "1")]
    host_incarnation: u64,
    #[prost(uint64, tag = "2")]
    stream_epoch: u64,
    #[prost(uint64, tag = "3")]
    start_seg: u64,
    #[prost(message, optional, tag = "4")]
    key: Option<ProtoSharedWalKey>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoActiveWal {
    #[prost(uint64, tag = "1")]
    epoch: u64,
    #[prost(string, tag = "2")]
    bucket: String,
    #[prost(message, optional, tag = "3")]
    shared: Option<ProtoSharedWal>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoFastWal {
    #[prost(uint32, tag = "1")]
    fsync: u32,
    #[prost(message, optional, tag = "2")]
    active: Option<ProtoActiveWal>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoEpochState {
    #[prost(uint64, tag = "1")]
    epoch: u64,
    #[prost(uint64, tag = "2")]
    n: u64,
    #[prost(uint64, tag = "3")]
    end: u64,
    #[prost(message, repeated, tag = "4")]
    runs: Vec<ProtoRunPair>,
    #[prost(uint64, tag = "5")]
    closed_end: u64,
    #[prost(message, optional, tag = "6")]
    checkpoint: Option<ProtoCheckpointRef>,
    #[prost(message, repeated, tag = "7")]
    versions: Vec<ProtoVersion>,
    #[prost(uint64, repeated, tag = "8")]
    dropped: Vec<u64>,
    #[prost(message, optional, tag = "9")]
    fast_wal: Option<ProtoFastWal>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoRecord {
    #[prost(uint64, tag = "1")]
    owner: u64,
    #[prost(message, optional, tag = "2")]
    made: Option<ProtoMade>,
    #[prost(uint32, optional, tag = "3")]
    kind: Option<u32>,
    #[prost(message, repeated, tag = "4")]
    keks: Vec<ProtoKek>,
    #[prost(bool, tag = "5")]
    shredded: bool,
    #[prost(message, repeated, tag = "6")]
    deks: Vec<ProtoDek>,
    #[prost(message, repeated, tag = "7")]
    inherited: Vec<ProtoInheritedDek>,
    #[prost(uint64, tag = "8")]
    epoch: u64,
    #[prost(uint64, tag = "9")]
    holder: u64,
    #[prost(uint64, tag = "10")]
    token: u64,
    #[prost(uint64, tag = "11")]
    swaps: u64,
    #[prost(uint64, optional, tag = "12")]
    promoting: Option<u64>,
    #[prost(uint64, optional, tag = "13")]
    opened: Option<u64>,
    #[prost(message, optional, tag = "14")]
    legacy: Option<ProtoEpochState>,
    #[prost(uint64, tag = "15")]
    paths_from: u64,
    #[prost(uint64, optional, tag = "16")]
    origin_paths_from: Option<u64>,
    #[prost(uint32, optional, tag = "17")]
    level: Option<u32>,
    #[prost(bytes = "vec", optional, tag = "18")]
    wal: Option<Vec<u8>>,
    #[prost(string, optional, tag = "19")]
    transfer_json: Option<String>,
    #[prost(uint64, optional, tag = "20")]
    ephemeral_owner: Option<u64>,
    #[prost(message, optional, tag = "21")]
    wal_peer: Option<ProtoWalPeer>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

const RECORD_KNOWN_TAGS: &[u32] =
    &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21];
const MADE_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4];
const FORKING_KNOWN_TAGS: &[u32] = &[1, 2];
const ORIGIN_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4];
const KEK_KNOWN_TAGS: &[u32] = &[1, 2];
const DEK_KNOWN_TAGS: &[u32] = &[1, 2, 3];
const INHERITED_DEK_KNOWN_TAGS: &[u32] = &[1, 2, 3];
const WAL_PEER_KNOWN_TAGS: &[u32] = &[1, 2, 3];
const EPOCH_STATE_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4, 5, 6, 7, 8, 9];
const CHECKPOINT_REF_KNOWN_TAGS: &[u32] = &[1, 2];
const VERSION_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4];
const FAST_WAL_KNOWN_TAGS: &[u32] = &[1, 2];
const ACTIVE_WAL_KNOWN_TAGS: &[u32] = &[1, 2, 3];
const SHARED_WAL_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4];
const SHARED_WAL_KEY_KNOWN_TAGS: &[u32] = &[1, 2];

fn origin_to_proto(o: Origin, unknown: &prost::UnknownFieldList) -> ProtoOrigin {
    ProtoOrigin {
        parent_tenant: o.parent.tenant,
        parent_id: o.parent.id,
        at: o.at,
        epoch: o.epoch,
        unknown_fields: unknown.clone(),
    }
}

fn origin_from_proto(o: ProtoOrigin) -> (Origin, prost::UnknownFieldList) {
    (
        Origin {
            parent: CellId { tenant: o.parent_tenant, id: o.parent_id },
            at: o.at,
            epoch: o.epoch,
        },
        o.unknown_fields,
    )
}

fn state_to_proto(s: &EpochState) -> Result<ProtoEpochState, Error> {
    validate_epoch_state_collections(s)?;
    let leftovers = s.unknown.0.as_deref();
    Ok(ProtoEpochState {
        epoch: s.epoch,
        n: s.n,
        end: s.end,
        runs: s
            .runs
            .iter()
            .map(|&(from, epoch)| ProtoRunPair {
                from,
                epoch,
                unknown_fields: prost::UnknownFieldList::new(),
            })
            .collect(),
        closed_end: s.closed_end,
        checkpoint: s.checkpoint.map(|(segment, epoch)| ProtoCheckpointRef {
            segment,
            epoch,
            unknown_fields: s
                .unknown
                .checkpoint_fields_for(Some((segment, epoch)))
                .cloned()
                .unwrap_or_default(),
        }),
        versions: s
            .versions
            .iter()
            .map(|v| ProtoVersion {
                id: v.id,
                at: v.at,
                epoch: v.epoch,
                shared: v.shared,
                unknown_fields: s.unknown.version_fields(v.id).cloned().unwrap_or_default(),
            })
            .collect(),
        dropped: s.dropped.clone(),
        fast_wal: s.fast_wal.as_ref().map(|fw| ProtoFastWal {
            fsync: fsync_to_u32(fw.fsync),
            active: fw.active.as_ref().map(|a| ProtoActiveWal {
                epoch: a.epoch,
                bucket: a.bucket.clone(),
                shared: a.shared.map(|sh| ProtoSharedWal {
                    host_incarnation: sh.host_incarnation,
                    stream_epoch: sh.stream_epoch,
                    start_seg: sh.start_seg,
                    key: sh.key.map(|k| ProtoSharedWalKey {
                        dek_generation: k.dek_generation,
                        wrapped: k.wrapped.to_vec(),
                        unknown_fields: s
                            .unknown
                            .shared_wal_key_fields_for(Some(fw))
                            .cloned()
                            .unwrap_or_default(),
                    }),
                    unknown_fields: s
                        .unknown
                        .shared_wal_fields_for(Some(fw))
                        .cloned()
                        .unwrap_or_default(),
                }),
                unknown_fields: s
                    .unknown
                    .active_wal_fields_for(Some(fw))
                    .cloned()
                    .unwrap_or_default(),
            }),
            unknown_fields: s.unknown.fast_wal_fields_for(Some(fw)).cloned().unwrap_or_default(),
        }),
        unknown_fields: leftovers.map(|l| l.state.clone()).unwrap_or_default(),
    })
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn state_from_proto(format: u32, p: ProtoEpochState) -> Result<EpochState, Error> {
    let mut fast_wal_unknown = None;
    let mut active_wal_unknown = None;
    let mut shared_wal_unknown = None;
    let mut shared_wal_key_unknown = None;
    let fast_wal = match p.fast_wal {
        None => None,
        Some(fw) => {
            let fsync = fsync_from_u32(fw.fsync)?;
            if !fw.unknown_fields.is_empty() {
                fast_wal_unknown = Some((fsync, fw.unknown_fields));
            }
            let active = match fw.active {
                None => None,
                Some(a) => {
                    if !a.unknown_fields.is_empty() {
                        active_wal_unknown = Some(((a.epoch, a.bucket.clone()), a.unknown_fields));
                    }
                    let shared = match a.shared {
                        None => None,
                        Some(sh) => {
                            if !sh.unknown_fields.is_empty() {
                                shared_wal_unknown = Some((
                                    (sh.host_incarnation, sh.stream_epoch, sh.start_seg),
                                    sh.unknown_fields,
                                ));
                            }
                            let key = match sh.key {
                                None => None,
                                Some(k) => {
                                    let wrapped: [u8; extent_keys::WRAPPED_LEN] =
                                        k.wrapped.try_into().map_err(|v: Vec<u8>| {
                                            corrupt(
                                                "epoch state",
                                                format!("shared WAL key length {}", v.len()),
                                            )
                                        })?;
                                    if !k.unknown_fields.is_empty() {
                                        shared_wal_key_unknown =
                                            Some(((k.dek_generation, wrapped), k.unknown_fields));
                                    }
                                    Some(SharedWalKey { dek_generation: k.dek_generation, wrapped })
                                }
                            };
                            Some(SharedWal {
                                host_incarnation: sh.host_incarnation,
                                stream_epoch: sh.stream_epoch,
                                start_seg: sh.start_seg,
                                key,
                            })
                        }
                    };
                    Some(ActiveWal { epoch: a.epoch, bucket: a.bucket, shared })
                }
            };
            Some(FastWal { fsync, active })
        }
    };
    let (checkpoint, checkpoint_unknown) = match p.checkpoint {
        None => (None, None),
        Some(c) => {
            let coord = (c.segment, c.epoch);
            let unk = (!c.unknown_fields.is_empty()).then_some((coord, c.unknown_fields));
            (Some(coord), unk)
        }
    };
    let mut versions = Vec::with_capacity(p.versions.len());
    let mut versions_unknown = BTreeMap::new();
    for v in p.versions {
        if !v.unknown_fields.is_empty() {
            versions_unknown.insert(v.id, v.unknown_fields);
        }
        versions.push(Version { id: v.id, at: v.at, epoch: v.epoch, shared: v.shared });
    }
    let mut runs = Vec::with_capacity(p.runs.len());
    for r in p.runs {
        reject_tuple_unknown("epoch state run", &r.unknown_fields)?;
        runs.push((r.from, r.epoch));
    }
    let state = EpochState {
        format,
        epoch: p.epoch,
        n: p.n,
        end: p.end,
        runs,
        closed_end: p.closed_end,
        checkpoint,
        versions,
        dropped: p.dropped,
        fast_wal,
        unknown: EpochStateLeftovers::from_parts(
            p.unknown_fields,
            checkpoint_unknown,
            versions_unknown,
            fast_wal_unknown,
            active_wal_unknown,
            shared_wal_unknown,
            shared_wal_key_unknown,
        ),
    };
    validate_epoch_state_collections(&state)?;
    Ok(state)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn validate_epoch_state_collections(s: &EpochState) -> Result<(), Error> {
    if let Some(u) = s.unknown.state_fields() {
        check_unknown_tags("epoch state", u, EPOCH_STATE_KNOWN_TAGS)?;
    }
    if let Some(u) = s.unknown.checkpoint_fields_for(s.checkpoint) {
        check_unknown_tags("checkpoint ref", u, CHECKPOINT_REF_KNOWN_TAGS)?;
    }
    if let Some(u) = s.unknown.fast_wal_fields_for(s.fast_wal.as_ref()) {
        check_unknown_tags("fast_wal", u, FAST_WAL_KNOWN_TAGS)?;
    }
    if let Some(u) = s.unknown.active_wal_fields_for(s.fast_wal.as_ref()) {
        check_unknown_tags("active_wal", u, ACTIVE_WAL_KNOWN_TAGS)?;
    }
    if let Some(u) = s.unknown.shared_wal_fields_for(s.fast_wal.as_ref()) {
        check_unknown_tags("shared_wal", u, SHARED_WAL_KNOWN_TAGS)?;
    }
    if let Some(u) = s.unknown.shared_wal_key_fields_for(s.fast_wal.as_ref()) {
        check_unknown_tags("shared_wal_key", u, SHARED_WAL_KEY_KNOWN_TAGS)?;
    }
    if s.runs.len() > MAX_RUNS {
        return Err(corrupt("epoch state", format!("{} runs exceeds {MAX_RUNS}", s.runs.len())));
    }
    if s.versions.len() > MAX_VERSIONS {
        return Err(corrupt(
            "epoch state",
            format!("{} versions exceeds {MAX_VERSIONS}", s.versions.len()),
        ));
    }
    let mut version_ids = HashSet::with_capacity(s.versions.len());
    for v in &s.versions {
        if !version_ids.insert(v.id) {
            return Err(corrupt("epoch state", format!("duplicate version id {}", v.id)));
        }
        if let Some(u) = s.unknown.version_fields(v.id) {
            check_unknown_tags("version", u, VERSION_KNOWN_TAGS)?;
        }
    }
    if s.dropped.len() > MAX_DROPPED {
        return Err(corrupt(
            "epoch state",
            format!("{} dropped versions exceeds {MAX_DROPPED}", s.dropped.len()),
        ));
    }
    Ok(())
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn validate_record_collections(r: &Record) -> Result<(), Error> {
    if let Some(u) = r.unknown.record_fields() {
        check_unknown_tags("record", u, RECORD_KNOWN_TAGS)?;
    }
    if let Some(u) = r.unknown.made_fields() {
        check_unknown_tags("made", u, MADE_KNOWN_TAGS)?;
    }
    match r.made {
        Made::Forking { .. } => {
            if let Some(u) = r.unknown.made_variant_fields_for(r.made) {
                check_unknown_tags("made forking", u, FORKING_KNOWN_TAGS)?;
            }
            if let Some(u) = r.unknown.origin_fields_for(r.made) {
                check_unknown_tags("origin", u, ORIGIN_KNOWN_TAGS)?;
            }
        }
        Made::Clone(_) => {
            if let Some(u) = r.unknown.origin_fields_for(r.made) {
                check_unknown_tags("origin", u, ORIGIN_KNOWN_TAGS)?;
            }
        }
        Made::Root | Made::Own => {}
    }
    if let Some(u) = r.unknown.wal_peer_fields_for(r.wal_peer.as_ref()) {
        check_unknown_tags("wal_peer", u, WAL_PEER_KNOWN_TAGS)?;
    }
    if r.keks.len() > MAX_KEKS {
        return Err(corrupt("record", format!("{} keks exceeds {MAX_KEKS}", r.keks.len())));
    }
    let mut kek_gens = HashSet::with_capacity(r.keks.len());
    for k in &r.keks {
        if let Some(u) = k.unknown.as_list() {
            check_unknown_tags("kek", u, KEK_KNOWN_TAGS)?;
        }
        if !kek_gens.insert(k.generation) {
            return Err(corrupt("record", format!("duplicate KEK generation {}", k.generation)));
        }
    }
    if r.deks.len() > MAX_DEKS {
        return Err(corrupt("record", format!("{} deks exceeds {MAX_DEKS}", r.deks.len())));
    }
    let mut dek_gens = HashSet::with_capacity(r.deks.len());
    for d in &r.deks {
        if let Some(u) = d.unknown.as_list() {
            check_unknown_tags("dek", u, DEK_KNOWN_TAGS)?;
        }
        if !dek_gens.insert(d.generation) {
            return Err(corrupt("record", format!("duplicate DEK generation {}", d.generation)));
        }
    }
    if r.inherited.len() > MAX_INHERITED {
        return Err(corrupt(
            "record",
            format!("{} inherited DEKs exceeds {MAX_INHERITED}", r.inherited.len()),
        ));
    }
    let mut inh_keys = HashSet::with_capacity(r.inherited.len());
    for inh in &r.inherited {
        if let Some(u) = inh.unknown.as_list() {
            check_unknown_tags("inherited dek", u, INHERITED_DEK_KNOWN_TAGS)?;
        }
        if let Some(u) = inh.dek.unknown.as_list() {
            check_unknown_tags("inherited dek inner", u, DEK_KNOWN_TAGS)?;
        }
        if !inh_keys.insert((inh.cell, inh.dek.generation)) {
            return Err(corrupt(
                "record",
                format!("duplicate inherited DEK ({}, gen {})", inh.cell, inh.dek.generation),
            ));
        }
    }
    if let Some(legacy) = &r.legacy {
        validate_epoch_state_collections(legacy)?;
    }
    Ok(())
}

pub(crate) fn encode_record(r: &Record, format: u32) -> Result<Vec<u8>, Error> {
    validate_record_collections(r)?;
    let empty_list = prost::UnknownFieldList::new();
    let origin_u = r.unknown.origin_fields_for(r.made).unwrap_or(&empty_list);
    let made_var_u = r.unknown.made_variant_fields_for(r.made).cloned().unwrap_or_default();
    let made = ProtoMade {
        kind: Some(match r.made {
            Made::Root => ProtoMadeKind::Root(ProtoEmpty { unknown_fields: made_var_u }),
            Made::Own => ProtoMadeKind::Own(ProtoEmpty { unknown_fields: made_var_u }),
            Made::Forking { origin, version } => ProtoMadeKind::Forking(ProtoForking {
                origin: Some(origin_to_proto(origin, origin_u)),
                version,
                unknown_fields: made_var_u,
            }),
            Made::Clone(origin) => ProtoMadeKind::Clone(origin_to_proto(origin, origin_u)),
        }),
        unknown_fields: r.unknown.made_fields().cloned().unwrap_or_default(),
    };
    let transfer_json = r.transfer.as_ref().map(Transfer::to_json).transpose()?;
    let legacy = r.legacy.as_ref().map(state_to_proto).transpose()?;
    let proto = ProtoRecord {
        owner: r.owner,
        made: Some(made),
        kind: r.kind.map(cell_kind_to_u32),
        keks: r
            .keks
            .iter()
            .map(|k| ProtoKek {
                generation: k.generation,
                wrapped: k.wrapped.0.clone(),
                unknown_fields: k.unknown.to_list(),
            })
            .collect(),
        shredded: r.shredded,
        deks: r
            .deks
            .iter()
            .map(|d| ProtoDek {
                generation: d.generation,
                kek: d.kek,
                wrapped: d.wrapped.0.clone(),
                unknown_fields: d.unknown.to_list(),
            })
            .collect(),
        inherited: r
            .inherited
            .iter()
            .map(|inh| ProtoInheritedDek {
                cell_tenant: inh.cell.tenant,
                cell_id: inh.cell.id,
                dek: Some(ProtoDek {
                    generation: inh.dek.generation,
                    kek: inh.dek.kek,
                    wrapped: inh.dek.wrapped.0.clone(),
                    unknown_fields: inh.dek.unknown.to_list(),
                }),
                unknown_fields: inh.unknown.to_list(),
            })
            .collect(),
        epoch: r.epoch,
        holder: r.holder,
        token: r.token,
        swaps: r.swaps,
        promoting: r.promoting,
        opened: r.opened,
        legacy,
        paths_from: r.paths_from,
        origin_paths_from: r.origin_paths_from,
        level: r.level.map(fsync_to_u32),
        wal: r.wal.map(|w| w.to_vec()),
        transfer_json,
        ephemeral_owner: r.ephemeral_owner,
        wal_peer: r.wal_peer.as_ref().map(|p| ProtoWalPeer {
            epoch: p.epoch,
            incarnation: p.incarnation.to_vec(),
            addr: p.addr.clone(),
            unknown_fields: r.unknown.wal_peer_fields_for(Some(p)).cloned().unwrap_or_default(),
        }),
        unknown_fields: r.unknown.record_fields().cloned().unwrap_or_default(),
    };
    finish_encode("record", format, &proto, MAX_RECORD_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_record(format: u32, bytes: &[u8]) -> Result<Record, Error> {
    let p: ProtoRecord = decode_body("record", bytes, MAX_RECORD_BYTES)?;
    let made_msg = p.made.ok_or_else(|| corrupt("record", "missing made"))?;
    let made_unknown = made_msg.unknown_fields;
    let mut made_variant_unknown = None;
    let mut origin_unknown = None;
    let made = match made_msg.kind {
        Some(ProtoMadeKind::Root(e)) => {
            if !e.unknown_fields.is_empty() {
                made_variant_unknown = Some((MadeVariantKind::Root, e.unknown_fields));
            }
            Made::Root
        }
        Some(ProtoMadeKind::Own(e)) => {
            if !e.unknown_fields.is_empty() {
                made_variant_unknown = Some((MadeVariantKind::Own, e.unknown_fields));
            }
            Made::Own
        }
        Some(ProtoMadeKind::Forking(f)) => {
            if !f.unknown_fields.is_empty() {
                made_variant_unknown = Some((MadeVariantKind::Forking, f.unknown_fields));
            }
            let proto_origin =
                f.origin.ok_or_else(|| corrupt("record", "missing Forking origin"))?;
            let (origin, ou) = origin_from_proto(proto_origin);
            if !ou.is_empty() {
                origin_unknown = Some((origin, ou));
            }
            Made::Forking { origin, version: f.version }
        }
        Some(ProtoMadeKind::Clone(proto_origin)) => {
            let (origin, ou) = origin_from_proto(proto_origin);
            if !ou.is_empty() {
                origin_unknown = Some((origin, ou));
            }
            Made::Clone(origin)
        }
        None => return Err(corrupt("record", "missing made variant")),
    };
    let kind = p.kind.map(cell_kind_from_u32).transpose()?;
    let level = p.level.map(fsync_from_u32).transpose()?;
    let wal = match p.wal {
        None => None,
        Some(w) => {
            let arr: [u8; 16] = w
                .try_into()
                .map_err(|v: Vec<u8>| corrupt("record", format!("WAL UUID length {}", v.len())))?;
            Some(arr)
        }
    };
    let transfer = p.transfer_json.as_deref().map(Transfer::from_json).transpose()?;
    let mut wal_peer_unknown = None;
    let wal_peer = match p.wal_peer {
        None => None,
        Some(wp) => {
            let inc: [u8; 16] = wp.incarnation.try_into().map_err(|v: Vec<u8>| {
                corrupt("record", format!("wal_peer incarnation length {}", v.len()))
            })?;
            let peer = WalPeer { epoch: wp.epoch, incarnation: inc, addr: wp.addr };
            if !wp.unknown_fields.is_empty() {
                wal_peer_unknown = Some((peer.clone(), wp.unknown_fields));
            }
            Some(peer)
        }
    };
    let legacy = p.legacy.map(|s| state_from_proto(format, s)).transpose()?;
    let mut inherited = Vec::with_capacity(p.inherited.len());
    for inh in p.inherited {
        let dek = inh.dek.ok_or_else(|| corrupt("record", "missing inherited DEK"))?;
        inherited.push(InheritedDek {
            cell: CellId { tenant: inh.cell_tenant, id: inh.cell_id },
            dek: Dek {
                generation: dek.generation,
                kek: dek.kek,
                wrapped: Wrapped(dek.wrapped),
                unknown: UnknownFields::from_list(dek.unknown_fields),
            },
            unknown: UnknownFields::from_list(inh.unknown_fields),
        });
    }
    let record = Record {
        format,
        owner: p.owner,
        made,
        kind,
        keks: p
            .keks
            .into_iter()
            .map(|k| Kek {
                generation: k.generation,
                wrapped: Wrapped(k.wrapped),
                unknown: UnknownFields::from_list(k.unknown_fields),
            })
            .collect(),
        shredded: p.shredded,
        deks: p
            .deks
            .into_iter()
            .map(|d| Dek {
                generation: d.generation,
                kek: d.kek,
                wrapped: Wrapped(d.wrapped),
                unknown: UnknownFields::from_list(d.unknown_fields),
            })
            .collect(),
        inherited,
        epoch: p.epoch,
        holder: p.holder,
        token: p.token,
        swaps: p.swaps,
        promoting: p.promoting,
        opened: p.opened,
        legacy,
        paths_from: p.paths_from,
        origin_paths_from: p.origin_paths_from,
        level,
        wal,
        transfer,
        ephemeral_owner: p.ephemeral_owner,
        wal_peer,
        unknown: RecordLeftovers::from_parts(
            p.unknown_fields,
            made_unknown,
            made_variant_unknown,
            origin_unknown,
            wal_peer_unknown,
        ),
    };
    validate_record_collections(&record)?;
    Ok(record)
}

pub(crate) fn encode_epoch_state(s: &EpochState, format: u32) -> Result<Vec<u8>, Error> {
    let proto = state_to_proto(s)?;
    finish_encode("epoch state", format, &proto, MAX_STATE_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_epoch_state(format: u32, bytes: &[u8]) -> Result<EpochState, Error> {
    let proto: ProtoEpochState = decode_body("epoch state", bytes, MAX_STATE_BYTES)?;
    state_from_proto(format, proto)
}

// ---------------------------------------------------------------------------
// CollectorLease
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoKindSum {
    #[prost(string, tag = "1")]
    kind: String,
    #[prost(uint64, tag = "2")]
    objects: u64,
    #[prost(uint64, tag = "3")]
    bytes: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoUsage {
    #[prost(uint64, tag = "1")]
    measured: u64,
    #[prost(message, repeated, tag = "2")]
    kinds: Vec<ProtoKindSum>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoPassed {
    #[prost(bytes = "vec", optional, tag = "1")]
    listing: Option<Vec<u8>>,
    #[prost(message, optional, tag = "2")]
    usage: Option<ProtoUsage>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoCollectorLease {
    #[prost(uint64, tag = "1")]
    epoch: u64,
    #[prost(uint64, tag = "2")]
    holder: u64,
    #[prost(uint64, tag = "3")]
    until: u64,
    #[prost(uint64, tag = "4")]
    ended: u64,
    #[prost(message, optional, tag = "5")]
    passed: Option<ProtoPassed>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

const LEASE_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4, 5];
const PASSED_KNOWN_TAGS: &[u32] = &[1, 2];
const USAGE_KNOWN_TAGS: &[u32] = &[1, 2];
const KIND_SUM_KNOWN_TAGS: &[u32] = &[1, 2, 3];

pub(crate) fn encode_collector_lease(l: &CollectorLease, format: u32) -> Result<Vec<u8>, Error> {
    if let Some(u) = l.unknown.as_list() {
        check_unknown_tags("collector lease", u, LEASE_KNOWN_TAGS)?;
    }
    let passed = match &l.passed {
        None => None,
        Some(p) => {
            if let Some(u) = p.unknown.passed_fields() {
                check_unknown_tags("collector lease passed", u, PASSED_KNOWN_TAGS)?;
            }
            if let Some(u) = p.unknown.usage_fields() {
                check_unknown_tags("collector lease usage", u, USAGE_KNOWN_TAGS)?;
            }
            if p.usage.kinds.len() > MAX_USAGE_KINDS {
                return Err(corrupt(
                    "collector lease",
                    format!("{} usage kinds exceeds {MAX_USAGE_KINDS}", p.usage.kinds.len()),
                ));
            }
            for k in p.usage.kinds.keys() {
                if let Some(u) = p.unknown.usage_kind_fields(k) {
                    check_unknown_tags("collector lease kind sum", u, KIND_SUM_KNOWN_TAGS)?;
                }
            }
            Some(ProtoPassed {
                listing: p.listing.map(|h| h.to_vec()),
                usage: Some(ProtoUsage {
                    measured: p.usage.measured,
                    kinds: p
                        .usage
                        .kinds
                        .iter()
                        .map(|(k, s)| ProtoKindSum {
                            kind: k.clone(),
                            objects: s.objects,
                            bytes: s.bytes,
                            unknown_fields: p
                                .unknown
                                .usage_kind_fields(k)
                                .cloned()
                                .unwrap_or_default(),
                        })
                        .collect(),
                    unknown_fields: p.unknown.usage_fields().cloned().unwrap_or_default(),
                }),
                unknown_fields: p.unknown.passed_fields().cloned().unwrap_or_default(),
            })
        }
    };
    let proto = ProtoCollectorLease {
        epoch: l.epoch,
        holder: l.holder,
        until: l.until,
        ended: l.ended,
        passed,
        unknown_fields: l.unknown.to_list(),
    };
    finish_encode("collector lease", format, &proto, MAX_LEASE_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_collector_lease(format: u32, bytes: &[u8]) -> Result<CollectorLease, Error> {
    let p: ProtoCollectorLease = decode_body("collector lease", bytes, MAX_LEASE_BYTES)?;
    check_unknown_tags("collector lease", &p.unknown_fields, LEASE_KNOWN_TAGS)?;
    let passed = match p.passed {
        None => None,
        Some(pp) => {
            check_unknown_tags("collector lease passed", &pp.unknown_fields, PASSED_KNOWN_TAGS)?;
            let listing = match pp.listing {
                None => None,
                Some(v) => {
                    let arr: [u8; 32] = v.try_into().map_err(|bad: Vec<u8>| {
                        corrupt("collector lease", format!("listing digest length {}", bad.len()))
                    })?;
                    Some(arr)
                }
            };
            let pu = pp.usage.unwrap_or_default();
            check_unknown_tags("collector lease usage", &pu.unknown_fields, USAGE_KNOWN_TAGS)?;
            if pu.kinds.len() > MAX_USAGE_KINDS {
                return Err(corrupt(
                    "collector lease",
                    format!("{} usage kinds exceeds {MAX_USAGE_KINDS}", pu.kinds.len()),
                ));
            }
            let mut kinds = BTreeMap::new();
            let mut kind_unknown = BTreeMap::new();
            for ks in pu.kinds {
                check_unknown_tags(
                    "collector lease kind sum",
                    &ks.unknown_fields,
                    KIND_SUM_KNOWN_TAGS,
                )?;
                if !ks.unknown_fields.is_empty() {
                    kind_unknown.insert(ks.kind.clone(), ks.unknown_fields);
                }
                if kinds
                    .insert(ks.kind.clone(), Sum { objects: ks.objects, bytes: ks.bytes })
                    .is_some()
                {
                    return Err(corrupt(
                        "collector lease",
                        format!("duplicate usage kind {:?}", ks.kind),
                    ));
                }
            }
            Some(Passed {
                listing,
                usage: Usage { measured: pu.measured, kinds },
                unknown: PassedLeftovers::from_parts(
                    pp.unknown_fields,
                    pu.unknown_fields,
                    kind_unknown,
                ),
            })
        }
    };
    Ok(CollectorLease {
        format,
        epoch: p.epoch,
        holder: p.holder,
        until: p.until,
        ended: p.ended,
        passed,
        unknown: UnknownFields::from_list(p.unknown_fields),
    })
}

// ---------------------------------------------------------------------------
// Identity & Registry
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoIdentity {
    #[prost(uint32, tag = "1")]
    number: u32,
    #[prost(uint64, tag = "2")]
    id: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoDetails {
    #[prost(string, optional, tag = "1")]
    provider: Option<String>,
    #[prost(string, optional, tag = "2")]
    region: Option<String>,
    #[prost(string, optional, tag = "3")]
    url: Option<String>,
    #[prost(string, optional, tag = "4")]
    endpoint: Option<String>,
    #[prost(string, optional, tag = "5")]
    kms: Option<String>,
    #[prost(string, optional, tag = "6")]
    master_key_id: Option<String>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoRegistryEntry {
    #[prost(uint32, tag = "1")]
    number: u32,
    #[prost(uint64, tag = "2")]
    id: u64,
    #[prost(message, optional, tag = "3")]
    details: Option<ProtoDetails>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoRegistry {
    #[prost(uint64, tag = "1")]
    version: u64,
    #[prost(message, repeated, tag = "2")]
    buckets: Vec<ProtoRegistryEntry>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

const IDENTITY_KNOWN_TAGS: &[u32] = &[1, 2];
const DETAILS_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4, 5, 6];
const ENTRY_KNOWN_TAGS: &[u32] = &[1, 2, 3];
const REGISTRY_KNOWN_TAGS: &[u32] = &[1, 2];

pub(crate) fn encode_identity(id: &Identity, format: u32) -> Result<Vec<u8>, Error> {
    if let Some(u) = id.unknown.as_list() {
        check_unknown_tags("identity", u, IDENTITY_KNOWN_TAGS)?;
    }
    let proto = ProtoIdentity {
        number: u32::from(id.number),
        id: id.id,
        unknown_fields: id.unknown.to_list(),
    };
    finish_encode("identity", format, &proto, MAX_SMALL_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_identity(format: u32, bytes: &[u8]) -> Result<Identity, Error> {
    let p: ProtoIdentity = decode_body("identity", bytes, MAX_SMALL_BYTES)?;
    check_unknown_tags("identity", &p.unknown_fields, IDENTITY_KNOWN_TAGS)?;
    let number = u16::try_from(p.number)
        .map_err(|_| corrupt("identity", format!("bucket number {} past u16::MAX", p.number)))?;
    Ok(Identity { format, number, id: p.id, unknown: UnknownFields::from_list(p.unknown_fields) })
}

pub(crate) fn encode_registry(reg: &Registry, format: u32) -> Result<Vec<u8>, Error> {
    let leftovers = reg.unknown.0.as_deref();
    if let Some(inner) = leftovers {
        check_unknown_tags("registry", &inner.registry, REGISTRY_KNOWN_TAGS)?;
        for e in inner.entries.values() {
            check_unknown_tags("registry entry", &e.entry, ENTRY_KNOWN_TAGS)?;
            check_unknown_tags("registry details", &e.details, DETAILS_KNOWN_TAGS)?;
        }
    }
    if reg.buckets.len() > MAX_REGISTRY_BUCKETS {
        return Err(corrupt(
            "registry",
            format!("{} buckets exceeds {MAX_REGISTRY_BUCKETS}", reg.buckets.len()),
        ));
    }
    let mut seen = HashSet::with_capacity(reg.buckets.len());
    let mut buckets = Vec::with_capacity(reg.buckets.len());
    for entry in &reg.buckets {
        if !seen.insert(entry.number) {
            return Err(corrupt("registry", format!("duplicate bucket number {}", entry.number)));
        }
        let el = leftovers.and_then(|inner| inner.entries.get(&entry.number));
        buckets.push(ProtoRegistryEntry {
            number: u32::from(entry.number),
            id: entry.id,
            details: Some(ProtoDetails {
                provider: entry.details.provider.clone(),
                region: entry.details.region.clone(),
                url: entry.details.url.clone(),
                endpoint: entry.details.endpoint.clone(),
                kms: entry.details.kms.clone(),
                master_key_id: entry.details.master_key_id.clone(),
                unknown_fields: el.map(|e| e.details.clone()).unwrap_or_default(),
            }),
            unknown_fields: el.map(|e| e.entry.clone()).unwrap_or_default(),
        });
    }
    let proto = ProtoRegistry {
        version: reg.version,
        buckets,
        unknown_fields: leftovers.map(|i| i.registry.clone()).unwrap_or_default(),
    };
    finish_encode("registry", format, &proto, MAX_REGISTRY_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_registry(format: u32, bytes: &[u8]) -> Result<Registry, Error> {
    let p: ProtoRegistry = decode_body("registry", bytes, MAX_REGISTRY_BYTES)?;
    check_unknown_tags("registry", &p.unknown_fields, REGISTRY_KNOWN_TAGS)?;
    if p.buckets.len() > MAX_REGISTRY_BUCKETS {
        return Err(corrupt(
            "registry",
            format!("{} buckets exceeds {MAX_REGISTRY_BUCKETS}", p.buckets.len()),
        ));
    }
    let mut seen = HashSet::with_capacity(p.buckets.len());
    let mut buckets = Vec::with_capacity(p.buckets.len());
    let mut entries_unknown = BTreeMap::new();
    for entry in p.buckets {
        check_unknown_tags("registry entry", &entry.unknown_fields, ENTRY_KNOWN_TAGS)?;
        let number = u16::try_from(entry.number).map_err(|_| {
            corrupt("registry", format!("bucket number {} past u16::MAX", entry.number))
        })?;
        if !seen.insert(number) {
            return Err(corrupt("registry", format!("duplicate bucket number {number}")));
        }
        let d = entry.details.unwrap_or_default();
        check_unknown_tags("registry details", &d.unknown_fields, DETAILS_KNOWN_TAGS)?;
        if !entry.unknown_fields.is_empty() || !d.unknown_fields.is_empty() {
            entries_unknown.insert(
                number,
                EntryLeftovers { entry: entry.unknown_fields, details: d.unknown_fields },
            );
        }
        buckets.push(Entry {
            number,
            id: entry.id,
            details: Details {
                provider: d.provider,
                region: d.region,
                url: d.url,
                endpoint: d.endpoint,
                kms: d.kms,
                master_key_id: d.master_key_id,
            },
        });
    }
    Ok(Registry {
        format,
        version: p.version,
        buckets,
        unknown: RegistryLeftovers::from_parts(p.unknown_fields, entries_unknown),
    })
}

// ---------------------------------------------------------------------------
// Small objects: Reference, Retired, Mirror, BlockTaker, OwnExtent, Evidence
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoReference {
    #[prost(uint64, tag = "1")]
    owner: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoRetired {
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoMirror {
    #[prost(uint32, tag = "1")]
    state_kind: u32,
    #[prost(uint64, optional, tag = "2")]
    owner: Option<u64>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[cfg(feature = "full")]
#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoBlockTaker {
    #[prost(uint64, tag = "1")]
    taker: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoOwnExtent {
    #[prost(uint64, tag = "1")]
    cell: u64,
    #[prost(uint64, tag = "2")]
    sequence: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[cfg(feature = "full")]
#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoEvidenceFooter {
    #[prost(string, tag = "1")]
    key: String,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[cfg(feature = "full")]
#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoEvidenceUnit {
    #[prost(uint64, tag = "1")]
    cell: u64,
    #[prost(uint64, tag = "2")]
    sequence: u64,
    #[prost(uint64, tag = "3")]
    mib: u64,
    #[prost(uint32, tag = "4")]
    first: u32,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[cfg(feature = "full")]
#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoEvidenceUnits {
    #[prost(message, repeated, tag = "1")]
    units: Vec<ProtoEvidenceUnit>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

pub(crate) fn encode_reference(r: &Reference, format: u32) -> Result<Vec<u8>, Error> {
    if let Some(u) = r.unknown.as_list() {
        check_unknown_tags("reference", u, &[1])?;
    }
    let proto = ProtoReference { owner: r.owner, unknown_fields: r.unknown.to_list() };
    finish_encode("reference", format, &proto, MAX_SMALL_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_reference(format: u32, bytes: &[u8]) -> Result<Reference, Error> {
    let p: ProtoReference = decode_body("reference", bytes, MAX_SMALL_BYTES)?;
    check_unknown_tags("reference", &p.unknown_fields, &[1])?;
    Ok(Reference { format, owner: p.owner, unknown: UnknownFields::from_list(p.unknown_fields) })
}

pub(crate) fn encode_retired(r: &Retired, format: u32) -> Result<Vec<u8>, Error> {
    let proto = ProtoRetired { unknown_fields: r.unknown.to_list() };
    finish_encode("retired", format, &proto, MAX_SMALL_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_retired(format: u32, bytes: &[u8]) -> Result<Retired, Error> {
    let p: ProtoRetired = decode_body("retired", bytes, MAX_SMALL_BYTES)?;
    Ok(Retired { format, unknown: UnknownFields::from_list(p.unknown_fields) })
}

pub(crate) fn encode_mirror(m: &Mirror, format: u32) -> Result<Vec<u8>, Error> {
    if let Some(u) = m.unknown.as_list() {
        check_unknown_tags("mirror", u, &[1, 2])?;
    }
    let (state_kind, owner) = match m.state {
        MirrorState::Copying { owner } => (0, Some(owner)),
        MirrorState::Marked => (1, None),
    };
    let proto = ProtoMirror { state_kind, owner, unknown_fields: m.unknown.to_list() };
    finish_encode("mirror", format, &proto, MAX_SMALL_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_mirror(format: u32, bytes: &[u8]) -> Result<Mirror, Error> {
    let p: ProtoMirror = decode_body("mirror", bytes, MAX_SMALL_BYTES)?;
    check_unknown_tags("mirror", &p.unknown_fields, &[1, 2])?;
    let state = match (p.state_kind, p.owner) {
        (0, Some(owner)) => MirrorState::Copying { owner },
        (0, None) => return Err(corrupt("mirror", "Copying missing owner")),
        (1, None) => MirrorState::Marked,
        (1, Some(_)) => return Err(corrupt("mirror", "Marked cannot carry owner")),
        (other, _) => return Err(corrupt("mirror", format!("unknown mirror state {other}"))),
    };
    Ok(Mirror { format, state, unknown: UnknownFields::from_list(p.unknown_fields) })
}

#[cfg(feature = "full")]
pub(crate) fn encode_block_taker(
    b: &crate::objectid::BlockTaker,
    format: u32,
) -> Result<Vec<u8>, Error> {
    if let Some(u) = b.unknown.as_list() {
        check_unknown_tags("block taker", u, &[1])?;
    }
    let proto = ProtoBlockTaker { taker: b.taker, unknown_fields: b.unknown.to_list() };
    finish_encode("block taker", format, &proto, MAX_SMALL_BYTES)
}

#[cfg(feature = "full")]
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_block_taker(
    format: u32,
    bytes: &[u8],
) -> Result<crate::objectid::BlockTaker, Error> {
    let p: ProtoBlockTaker = decode_body("block taker", bytes, MAX_SMALL_BYTES)?;
    check_unknown_tags("block taker", &p.unknown_fields, &[1])?;
    Ok(crate::objectid::BlockTaker {
        format,
        taker: p.taker,
        unknown: UnknownFields::from_list(p.unknown_fields),
    })
}

pub(crate) fn encode_own_extent_footer(extent: ExtentId, format: u32) -> Vec<u8> {
    encode_own_extent_footer_with_unknown(extent, &prost::UnknownFieldList::new(), format)
        .expect("own extent footer within limit")
}

pub(crate) fn encode_own_extent_footer_with_unknown(
    extent: ExtentId,
    unknown: &prost::UnknownFieldList,
    format: u32,
) -> Result<Vec<u8>, Error> {
    check_unknown_tags("own extent footer", unknown, &[1, 2])?;
    let proto = ProtoOwnExtent {
        cell: extent.cell,
        sequence: extent.sequence,
        unknown_fields: unknown.clone(),
    };
    finish_encode("own extent footer", format, &proto, MAX_SMALL_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_own_extent_footer(bytes: &[u8]) -> Result<ExtentId, Error> {
    decode_own_extent_footer_with_unknown(bytes).map(|(extent, _)| extent)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_own_extent_footer_with_unknown(
    bytes: &[u8],
) -> Result<(ExtentId, prost::UnknownFieldList), Error> {
    let p: ProtoOwnExtent = decode_body("own extent footer", bytes, MAX_SMALL_BYTES)?;
    check_unknown_tags("own extent footer", &p.unknown_fields, &[1, 2])?;
    Ok((ExtentId::new(p.cell, p.sequence), p.unknown_fields))
}

#[cfg(feature = "full")]
pub(crate) fn encode_evidence_footer(
    f: &crate::evidence::Footer,
    format: u32,
) -> Result<Vec<u8>, Error> {
    if let Some(u) = f.unknown.as_list() {
        check_unknown_tags("evidence footer", u, &[1])?;
    }
    let proto = ProtoEvidenceFooter { key: f.key.clone(), unknown_fields: f.unknown.to_list() };
    finish_encode("evidence footer", format, &proto, MAX_SMALL_BYTES)
}

#[cfg(feature = "full")]
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_evidence_footer(
    format: u32,
    bytes: &[u8],
) -> Result<crate::evidence::Footer, Error> {
    let p: ProtoEvidenceFooter = decode_body("evidence footer", bytes, MAX_SMALL_BYTES)?;
    check_unknown_tags("evidence footer", &p.unknown_fields, &[1])?;
    Ok(crate::evidence::Footer {
        format,
        key: p.key,
        unknown: UnknownFields::from_list(p.unknown_fields),
    })
}

#[cfg(feature = "full")]
pub(crate) fn encode_evidence_units(units: &[crate::evidence::Unit]) -> Vec<u8> {
    let proto = ProtoEvidenceUnits {
        units: units
            .iter()
            .map(|u| ProtoEvidenceUnit {
                cell: u.extent.cell,
                sequence: u.extent.sequence,
                mib: u.mib,
                first: u.first,
                unknown_fields: prost::UnknownFieldList::new(),
            })
            .collect(),
        unknown_fields: prost::UnknownFieldList::new(),
    };
    prost::Message::encode_to_vec(&proto)
}

#[cfg(feature = "full")]
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_evidence_units(bytes: &[u8]) -> Result<Vec<crate::evidence::Unit>, Error> {
    check_len("evidence units", bytes.len(), MAX_EVIDENCE_BYTES)?;
    let p: ProtoEvidenceUnits = prost::Message::decode(bytes)
        .map_err(|err| corrupt("evidence units", format!("protobuf decode: {err}")))?;
    check_unknown_tags("evidence units", &p.unknown_fields, &[1])?;
    let mut out = Vec::with_capacity(p.units.len());
    for u in p.units {
        reject_tuple_unknown("evidence unit", &u.unknown_fields)?;
        out.push(crate::evidence::Unit {
            extent: ExtentId::new(u.cell, u.sequence),
            mib: u.mib,
            first: u.first,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Checkpoint State & Appendix
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoBegunRun {
    #[prost(uint64, tag = "1")]
    cell: u64,
    #[prost(uint64, tag = "2")]
    sequence: u64,
    #[prost(string, tag = "3")]
    key: String,
    #[prost(uint64, tag = "4")]
    offset: u64,
    #[prost(uint64, tag = "5")]
    len: u64,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoBegun {
    #[prost(uint64, tag = "1")]
    commit: u64,
    #[prost(message, repeated, tag = "2")]
    runs: Vec<ProtoBegunRun>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoRecoveryState {
    #[prost(uint64, tag = "1")]
    cell_tenant: u64,
    #[prost(uint64, tag = "2")]
    cell_id: u64,
    #[prost(uint64, tag = "3")]
    next_sequence: u64,
    #[prost(bytes = "vec", optional, tag = "4")]
    root: Option<Vec<u8>>,
    #[prost(uint64, optional, tag = "5")]
    last_commit: Option<u64>,
    #[prost(uint64, optional, tag = "6")]
    through: Option<u64>,
    /// Packed delta-encoded spent runs: `[start_0, len_0, gap_1, len_1, ...]` where `len_i = end_i
    /// - start_i >= 1` and `gap_i = start_i - end_{i-1} >= 1`.
    #[prost(uint64, repeated, tag = "7")]
    spent_deltas: Vec<u64>,
    #[prost(uint64, optional, tag = "8")]
    capacity: Option<u64>,
    #[prost(message, optional, tag = "9")]
    begun: Option<ProtoBegun>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
struct ProtoCheckpointAppendix {
    /// Packed triples `[segment_0, epoch_0, len_0, segment_1, epoch_1, len_1, ...]`.
    #[prost(uint64, repeated, tag = "1")]
    entries: Vec<u64>,
    #[prost(unknown_fields)]
    unknown_fields: prost::UnknownFieldList,
}

const RECOVERY_STATE_KNOWN_TAGS: &[u32] = &[1, 2, 3, 4, 5, 6, 7, 8, 9];
const BEGUN_KNOWN_TAGS: &[u32] = &[1, 2];

#[cfg(any(feature = "full", test))]
pub(crate) fn encode_recovery_state(state: &State, format: u32) -> Result<Vec<u8>, Error> {
    if let Some(u) = state.unknown.state_fields() {
        check_unknown_tags("checkpoint state", u, RECOVERY_STATE_KNOWN_TAGS)?;
    }
    if let Some(b) = &state.begun
        && let Some(u) = b.unknown.as_list()
    {
        check_unknown_tags("checkpoint begun", u, BEGUN_KNOWN_TAGS)?;
    }
    let run_count = state.spent.len();
    if run_count > MAX_SPENT_RUNS {
        return Err(corrupt(
            "checkpoint state",
            format!("{run_count} spent runs exceeds {MAX_SPENT_RUNS}"),
        ));
    }
    let mut spent_deltas = Vec::with_capacity(run_count.saturating_mul(2));
    let mut prev_end = 0u64;
    for (idx, (start, end)) in state.spent.runs().enumerate() {
        let gap = if idx == 0 { start } else { start.saturating_sub(prev_end) };
        let len = end.saturating_sub(start);
        spent_deltas.push(gap);
        spent_deltas.push(len);
        prev_end = end;
    }
    let begun = match &state.begun {
        None => None,
        Some(b) => {
            if b.runs.len() > MAX_BEGUN_RUNS {
                return Err(corrupt(
                    "checkpoint state",
                    format!("{} begun runs exceeds {MAX_BEGUN_RUNS}", b.runs.len()),
                ));
            }
            Some(ProtoBegun {
                commit: b.commit,
                runs: b
                    .runs
                    .iter()
                    .map(|(id, loc)| ProtoBegunRun {
                        cell: id.cell,
                        sequence: id.sequence,
                        key: loc.key.to_string(),
                        offset: loc.offset,
                        len: loc.len,
                        unknown_fields: prost::UnknownFieldList::new(),
                    })
                    .collect(),
                unknown_fields: b.unknown.to_list(),
            })
        }
    };
    let proto = ProtoRecoveryState {
        cell_tenant: state.cell.tenant,
        cell_id: state.cell.id,
        next_sequence: state.next_sequence,
        root: state.root.clone(),
        last_commit: state.last_commit,
        through: state.through,
        spent_deltas,
        capacity: state.capacity,
        begun,
        unknown_fields: state.unknown.state_fields().cloned().unwrap_or_default(),
    };
    finish_encode("checkpoint state", format, &proto, MAX_CHECKPOINT_STATE_BYTES)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_recovery_state(bytes: &[u8]) -> Result<State, Error> {
    let p: ProtoRecoveryState = decode_body("checkpoint state", bytes, MAX_CHECKPOINT_STATE_BYTES)?;
    check_unknown_tags("checkpoint state", &p.unknown_fields, RECOVERY_STATE_KNOWN_TAGS)?;
    if p.spent_deltas.len().checked_rem(2) != Some(0) {
        return Err(corrupt("checkpoint state", "odd spent_deltas length"));
    }
    let run_count = p.spent_deltas.len().checked_div(2).unwrap_or(0);
    if run_count > MAX_SPENT_RUNS {
        return Err(corrupt(
            "checkpoint state",
            format!("{run_count} spent runs exceeds {MAX_SPENT_RUNS}"),
        ));
    }
    let mut spent = Spent::default();
    let mut prev_end = 0u64;
    let mut it = p.spent_deltas.into_iter();
    let mut first = true;
    while let Some(gap) = it.next() {
        let Some(len) = it.next() else {
            return Err(corrupt("checkpoint state", "odd spent_deltas length"));
        };
        let start = if first {
            first = false;
            gap
        } else {
            if gap == 0 {
                return Err(corrupt("checkpoint state", "non-increasing spent run gap"));
            }
            prev_end
                .checked_add(gap)
                .ok_or_else(|| corrupt("checkpoint state", "spent run start overflow"))?
        };
        if len == 0 {
            return Err(corrupt("checkpoint state", "empty spent run"));
        }
        let end = start
            .checked_add(len)
            .ok_or_else(|| corrupt("checkpoint state", "spent run end overflow"))?;
        spent.insert_run(start, end);
        prev_end = end;
    }
    let begun = match p.begun {
        None => None,
        Some(b) => {
            check_unknown_tags("checkpoint begun", &b.unknown_fields, BEGUN_KNOWN_TAGS)?;
            if b.runs.len() > MAX_BEGUN_RUNS {
                return Err(corrupt(
                    "checkpoint state",
                    format!("{} begun runs exceeds {MAX_BEGUN_RUNS}", b.runs.len()),
                ));
            }
            let mut runs = Vec::with_capacity(b.runs.len());
            for r in b.runs {
                reject_tuple_unknown("checkpoint begun run", &r.unknown_fields)?;
                runs.push((
                    ExtentId::new(r.cell, r.sequence),
                    Location { key: Arc::from(r.key), offset: r.offset, len: r.len },
                ));
            }
            Some(Begun {
                commit: b.commit,
                runs,
                unknown: UnknownFields::from_list(b.unknown_fields),
            })
        }
    };
    let mut state = State::new(CellId { tenant: p.cell_tenant, id: p.cell_id });
    state.next_sequence = p.next_sequence;
    state.root = p.root;
    state.last_commit = p.last_commit;
    state.through = p.through;
    state.spent = spent;
    state.capacity = p.capacity;
    state.begun = begun;
    state.unknown = StateLeftovers::from_state_list(p.unknown_fields);
    Ok(state)
}

#[cfg(feature = "full")]
pub(crate) fn encode_checkpoint_appendix(
    numbered: &[(u64, u64, u64)],
    unknown: &prost::UnknownFieldList,
    format: u32,
) -> Result<Vec<u8>, Error> {
    check_unknown_tags("checkpoint appendix", unknown, &[1])?;
    let mut entries = Vec::with_capacity(numbered.len().saturating_mul(3));
    for &(segment, epoch, len) in numbered {
        entries.push(segment);
        entries.push(epoch);
        entries.push(len);
    }
    let proto = ProtoCheckpointAppendix { entries, unknown_fields: unknown.clone() };
    let body_len = prost::Message::encoded_len(&proto);
    let total = (body_len as u64).saturating_add(4);
    if total > MAX_APPENDIX_BYTES {
        return Err(corrupt(
            "checkpoint appendix",
            format!("{total} bytes exceeds limit of {MAX_APPENDIX_BYTES}"),
        ));
    }
    let mut out = Vec::with_capacity(4usize.saturating_add(body_len));
    out.extend_from_slice(&format.to_le_bytes());
    prost::Message::encode(&proto, &mut out).expect("Vec<u8> has unbounded capacity");
    Ok(out)
}

#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_checkpoint_appendix(
    bytes: &[u8],
) -> Result<(Vec<(u64, u64, u64)>, prost::UnknownFieldList), Error> {
    if (bytes.len() as u64) > MAX_APPENDIX_BYTES {
        return Err(corrupt(
            "checkpoint appendix",
            format!("{} bytes exceeds limit of {MAX_APPENDIX_BYTES}", bytes.len()),
        ));
    }
    let rest = bytes.get(4..).ok_or_else(|| corrupt("checkpoint appendix", "missing version"))?;
    let p: ProtoCheckpointAppendix = prost::Message::decode(rest)
        .map_err(|err| corrupt("checkpoint appendix", format!("protobuf decode: {err}")))?;
    check_unknown_tags("checkpoint appendix", &p.unknown_fields, &[1])?;
    if p.entries.len().checked_rem(3) != Some(0) {
        return Err(corrupt("checkpoint appendix", "entries length not a multiple of 3"));
    }
    let mut out = Vec::with_capacity(p.entries.len().checked_div(3).unwrap_or(0));
    let mut it = p.entries.into_iter();
    while let Some(segment) = it.next() {
        let (Some(epoch), Some(len)) = (it.next(), it.next()) else {
            return Err(corrupt("checkpoint appendix", "entries length not a multiple of 3"));
        };
        out.push((segment, epoch, len));
    }
    Ok((out, p.unknown_fields))
}
