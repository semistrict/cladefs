// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Read-only legacy decoders for bucket layouts `31..=38` (`storage` 1–5) and `31..=44` metadata
//! objects, used strictly by [`super`] (`cladefsctl sweep-storage`) so the upgrade sweeper can
//! rewrite pre-39 buckets to [`crate::layout::FORMAT`]'s current version without loosening normal
//! daemon/GC refusal of pre-39 buckets.

use crate::cell::Kind;
use crate::layout::{self, ActiveWal, CellId, FORMAT, FastWal, Fsync, Head, Mirror, MirrorState, Reference, Retired, SharedWal, Version};
use crate::passed::CollectorLease;
use crate::{Error, identity, objectid};
use serde::{Deserialize, Serialize};

/// Oldest frozen bucket layout version readable by the upgrade sweeper.
pub const LEGACY_OLDEST_LAYOUT: u32 = 31;

/// Newest pre-states bucket layout version (last format storing progress directly in `<C>head`).
pub const PRE_STATES_LAST_LAYOUT: u32 = 38;

/// Checks that `format` lies in `LEGACY_OLDEST_LAYOUT..=FORMAT.current`.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn check_legacy_or_current(format: u32) -> Result<u32, Error> {
    if (LEGACY_OLDEST_LAYOUT..=FORMAT.current).contains(&format) {
        Ok(format)
    } else {
        Err(Error::BucketFormat(format))
    }
}

/// Peeks the leading little-endian `u32` format version of a bincode bucket object.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn leading_format(bytes: &[u8]) -> Option<u32> {
    let prefix = bytes.first_chunk::<4>()?;
    Some(u32::from_le_bytes(*prefix))
}

/// Decodes `identity` across bucket layouts `31..=current`.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_identity(bytes: &[u8]) -> Result<identity::Identity, Error> {
    let format = leading_format(bytes).ok_or_else(|| Error::Corrupt("identity: no format".into()))?;
    check_legacy_or_current(format)?;
    let id: identity::Identity = layout::decode(bytes)?;
    if !identity::given(id.number) {
        return Err(Error::Corrupt(format!("{}: invalid bucket number {}", layout::IDENTITY, id.number)));
    }
    Ok(id)
}

/// Decodes `buckets` across bucket layouts `31..=current`.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_registry(bytes: &[u8]) -> Result<identity::Registry, Error> {
    let format = leading_format(bytes).ok_or_else(|| Error::Corrupt("buckets: no format".into()))?;
    check_legacy_or_current(format)?;
    let reg: identity::Registry = layout::decode(bytes)?;
    if reg.version == u64::MAX {
        return Err(Error::Corrupt(format!("{}: registry version exhausted", layout::BUCKETS)));
    }
    Ok(reg)
}

/// Decodes `objectid/*` across bucket layouts `31..=current`.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_objectid(bytes: &[u8]) -> Result<objectid::BlockTaker, Error> {
    let format = leading_format(bytes).ok_or_else(|| Error::Corrupt("objectid: no format".into()))?;
    check_legacy_or_current(format)?;
    layout::decode(bytes)
}

/// Decodes `<C>gc/lease` across bucket layouts `31..=current`.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_collector_lease(cell: CellId, bytes: &[u8]) -> Result<CollectorLease, Error> {
    let format = leading_format(bytes)
        .ok_or_else(|| Error::Corrupt(format!("{cell}'s collector lease: no format")))?;
    if !(LEGACY_OLDEST_LAYOUT..=FORMAT.current).contains(&format) {
        return Err(Error::Format { cell, format });
    }
    let lease: CollectorLease = layout::decode(bytes)?;
    if lease.epoch == u64::MAX {
        return Err(Error::Corrupt(format!("{cell}'s collector lease: epoch exhausted")));
    }
    Ok(lease)
}

/// Decodes `<C>refs/*` (`Reference`, `Pin`, `Hold`, `ReaderPin`) across bucket layouts `31..=current`.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_reference(bytes: &[u8]) -> Result<Reference, Error> {
    let format = leading_format(bytes).ok_or_else(|| Error::Corrupt("reference: no format".into()))?;
    check_legacy_or_current(format)?;
    layout::decode(bytes)
}

/// Decodes `<C>retired/*` across bucket layouts `31..=current`.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_retired(bytes: &[u8]) -> Result<Retired, Error> {
    let format = leading_format(bytes).ok_or_else(|| Error::Corrupt("retired: no format".into()))?;
    check_legacy_or_current(format)?;
    layout::decode(bytes)
}

/// Decodes `<C>mirrors/*` across bucket layouts `31..=current`, returning `(on_disk_format, Mirror)`.
/// Layouts `31..=33` stored a 4-byte format-only marker which decodes as [`MirrorState::Marked`].
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_mirror(bytes: &[u8]) -> Result<(u32, Mirror), Error> {
    let format = leading_format(bytes).ok_or_else(|| Error::Corrupt("mirror: no format".into()))?;
    check_legacy_or_current(format)?;
    match format {
        31..=33 => {
            let marker: v33::Mirror = layout::decode(bytes)?;
            Ok((marker.format, Mirror { format: marker.format, state: MirrorState::Marked }))
        }
        34.. => {
            let mirror: Mirror = layout::decode(bytes)?;
            Ok((mirror.format, mirror))
        }
        _ => Err(Error::BucketFormat(format)),
    }
}

/// Decodes a pre-39 `<C>head` (`format` in `31..=38`) into [`Head`], validating all untrusted
/// wire invariants at the decode boundary.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_head(cell: CellId, bytes: &[u8]) -> Result<Head, Error> {
    let format = leading_format(bytes)
        .ok_or_else(|| Error::Corrupt(format!("{cell}'s head: no format")))?;
    let head = match format {
        31 => layout::decode::<v31::Head>(bytes)?.into_head(cell),
        32..=34 => layout::decode::<v32::Head>(bytes)?.into_head(),
        35 => layout::decode::<v35::Head>(bytes)?.into_head(),
        36 => layout::decode::<v36::Head>(bytes)?.into_head(),
        37 => layout::decode::<v37::Head>(bytes)?.into_head(),
        38 => layout::decode::<v38::Head>(bytes)?.into_head(),
        _ => return Err(Error::Format { cell, format }),
    };

    // Runs name every segment in 0..end, strictly ascending in both segment offset and writer epoch,
    // and every run's writer epoch is within 1..=head.epoch (for non-deleted heads).
    let from_zero = head.runs.first().is_none_or(|&(from, _)| from == 0);
    let ascending = head
        .runs
        .windows(2)
        .all(|pair| matches!(pair, [(a, e), (b, f)] if a < b && e < f));
    let within = head.runs.iter().all(|&(from, run)| {
        from < head.end && run > 0 && (head.deleted() || run <= head.epoch)
    });
    let named = head.end == 0 || !head.runs.is_empty();
    if !(from_zero && ascending && within && named) {
        return Err(Error::Corrupt(format!(
            "{cell}'s head: runs {:?} not naming every segment to {}, in order",
            head.runs, head.end
        )));
    }
    if head.promoting.is_some() && (head.end > 0 || head.deleted()) {
        return Err(Error::Corrupt(format!(
            "{cell}'s head: promoting {:?} with end {} and epoch {}",
            head.promoting, head.end, head.epoch
        )));
    }
    if head.epoch == Head::FINAL.saturating_sub(1) {
        return Err(Error::Corrupt(format!(
            "{cell}'s head: live epoch {} exhausted (adjacent to FINAL)",
            head.epoch
        )));
    }
    if head.swaps == u64::MAX {
        return Err(Error::Corrupt(format!("{cell}'s head: swaps counter exhausted")));
    }
    if head.end == u64::MAX {
        return Err(Error::Corrupt(format!("{cell}'s head: segment end exhausted")));
    }
    if head.checkpoint.is_some_and(|(seg, _)| seg >= head.end) {
        return Err(Error::Corrupt(format!(
            "{cell}'s head: checkpoint {:?} past end {}",
            head.checkpoint, head.end
        )));
    }
    if head.versions.iter().any(|v| v.at >= head.end) {
        return Err(Error::Corrupt(format!(
            "{cell}'s head: version past end {}",
            head.end
        )));
    }
    if head.origin().is_some_and(|origin| origin.parent == cell) {
        return Err(Error::Corrupt(format!("{cell}'s head names the cell itself as its origin")));
    }
    if let Some(shared) =
        head.fast_wal.as_ref().and_then(|fw| fw.active.as_ref()).and_then(|a| a.shared)
        && (shared.host_incarnation == 0
            || shared.stream_epoch == 0
            || shared.start_seg == u64::MAX)
    {
        return Err(Error::Corrupt(format!(
            "{cell}'s head has invalid shared fast WAL coordinates {shared:?}"
        )));
    }
    Ok(head)
}

/// Frozen `Kind` enum as serialized in `bucket layout` v31..=v36 heads (before `Kind::Disk` was
/// added at `storage` v3 / v37).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum KindV1 {
    Fxfs,
    Sqlite,
    Memory,
}

impl KindV1 {
    fn into_current(self) -> Kind {
        match self {
            Self::Fxfs => Kind::RemovedFxfs,
            Self::Sqlite => Kind::Sqlite,
            Self::Memory => Kind::Memory,
        }
    }

    #[cfg(any(test, feature = "testing"))]
    fn try_from_current(kind: Kind) -> Option<Self> {
        match kind {
            Kind::RemovedFxfs => Some(Self::Fxfs),
            Kind::Sqlite => Some(Self::Sqlite),
            Kind::Memory => Some(Self::Memory),
            Kind::Disk => None,
        }
    }
}

/// Retired peer replication configuration carried in v31..=v38 heads (dropped on conversion to
/// layout 39+ taking records, as `Record` does not carry `replication`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Member {
    address: String,
    incarnation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Configuration {
    number: u64,
    epoch: u64,
    f: u8,
    members: Vec<Member>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum FsyncV39 {
    Ordered,
    Replicated,
    FastWal,
}

impl FsyncV39 {
    fn into_current(self) -> Fsync {
        match self {
            Self::Ordered => Fsync::Ordered,
            Self::Replicated => Fsync::Replicated,
            Self::FastWal => Fsync::FastWal,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct WishV39 {
    f: u8,
    fsync: FsyncV39,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ReplicationV39 {
    wish: WishV39,
    configuration: Option<Configuration>,
}

mod v31 {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    enum FsyncV31 {
        Ordered,
        Local,
        Replicated,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct Wish {
        f: u8,
        fsync: FsyncV31,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct Replication {
        wish: Wish,
        configuration: Option<Configuration>,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub(super) struct Head {
        pub(super) format: u32,
        pub(super) owner: u64,
        pub(super) made: crate::record::Made,
        pub(super) kind: Option<KindV1>,
        pub(super) keks: Vec<crate::keys::Kek>,
        pub(super) shredded: bool,
        pub(super) deks: Vec<crate::keys::Dek>,
        pub(super) inherited: Vec<crate::keys::InheritedDek>,
        pub(super) epoch: u64,
        pub(super) holder: u64,
        pub(super) token: u64,
        pub(super) end: u64,
        pub(super) swaps: u64,
        pub(super) runs: Vec<(u64, u64)>,
        pub(super) checkpoint: Option<(u64, u64)>,
        pub(super) versions: Vec<Version>,
        replication: Option<Replication>,
    }

    impl Head {
        pub(super) fn into_head(self, cell: CellId) -> layout::Head {
            if self.replication.as_ref().is_some_and(|r| r.wish.fsync == FsyncV31::Local) {
                log::warn!(
                    "cladefs: cell {cell}'s format 31 head uses removed Fsync::Local; \
                     treating as Fsync::Ordered"
                );
            }
            layout::Head {
                format: self.format,
                owner: self.owner,
                made: self.made,
                kind: self.kind.map(KindV1::into_current),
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
                ..layout::Head::default()
            }
        }
    }
}

mod v32 {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    enum FsyncV32 {
        Ordered,
        Replicated,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct Wish {
        f: u8,
        fsync: FsyncV32,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct Replication {
        wish: Wish,
        configuration: Option<Configuration>,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub(super) struct Head {
        pub(super) format: u32,
        pub(super) owner: u64,
        pub(super) made: crate::record::Made,
        pub(super) kind: Option<KindV1>,
        pub(super) keks: Vec<crate::keys::Kek>,
        pub(super) shredded: bool,
        pub(super) deks: Vec<crate::keys::Dek>,
        pub(super) inherited: Vec<crate::keys::InheritedDek>,
        pub(super) epoch: u64,
        pub(super) holder: u64,
        pub(super) token: u64,
        pub(super) end: u64,
        pub(super) swaps: u64,
        pub(super) runs: Vec<(u64, u64)>,
        pub(super) checkpoint: Option<(u64, u64)>,
        pub(super) versions: Vec<Version>,
        replication: Option<Replication>,
    }

    impl Head {
        pub(super) fn into_head(self) -> layout::Head {
            layout::Head {
                format: self.format,
                owner: self.owner,
                made: self.made,
                kind: self.kind.map(KindV1::into_current),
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
                ..layout::Head::default()
            }
        }
    }
}

mod v33 {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub(super) struct Mirror {
        pub(super) format: u32,
    }
}

mod v37 {
    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub(super) struct ActiveWal {
        pub(super) epoch: u64,
        pub(super) bucket: String,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub(super) struct FastWal {
        pub(super) fsync: FsyncV39,
        pub(super) active: Option<ActiveWal>,
    }

    impl FastWal {
        pub(super) fn into_current(self) -> layout::FastWal {
            layout::FastWal {
                fsync: self.fsync.into_current(),
                active: self.active.map(|a| layout::ActiveWal {
                    epoch: a.epoch,
                    bucket: a.bucket,
                    shared: None,
                }),
            }
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub(super) struct Head {
        pub(super) format: u32,
        pub(super) owner: u64,
        pub(super) made: crate::record::Made,
        pub(super) kind: Option<Kind>,
        pub(super) keks: Vec<crate::keys::Kek>,
        pub(super) shredded: bool,
        pub(super) deks: Vec<crate::keys::Dek>,
        pub(super) inherited: Vec<crate::keys::InheritedDek>,
        pub(super) epoch: u64,
        pub(super) holder: u64,
        pub(super) token: u64,
        pub(super) end: u64,
        pub(super) swaps: u64,
        pub(super) runs: Vec<(u64, u64)>,
        pub(super) checkpoint: Option<(u64, u64)>,
        pub(super) versions: Vec<Version>,
        pub(super) replication: Option<ReplicationV39>,
        pub(super) fast_wal: Option<FastWal>,
        pub(super) promoting: Option<u64>,
    }

    impl Head {
        pub(super) fn into_head(self) -> layout::Head {
            layout::Head {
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
                fast_wal: self.fast_wal.map(FastWal::into_current),
                promoting: self.promoting,
                ..layout::Head::default()
            }
        }
    }
}

mod v35 {
    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub(super) struct Head {
        pub(super) format: u32,
        pub(super) owner: u64,
        pub(super) made: crate::record::Made,
        pub(super) kind: Option<KindV1>,
        pub(super) keks: Vec<crate::keys::Kek>,
        pub(super) shredded: bool,
        pub(super) deks: Vec<crate::keys::Dek>,
        pub(super) inherited: Vec<crate::keys::InheritedDek>,
        pub(super) epoch: u64,
        pub(super) holder: u64,
        pub(super) token: u64,
        pub(super) end: u64,
        pub(super) swaps: u64,
        pub(super) runs: Vec<(u64, u64)>,
        pub(super) checkpoint: Option<(u64, u64)>,
        pub(super) versions: Vec<Version>,
        pub(super) replication: Option<ReplicationV39>,
        pub(super) fast_wal: Option<v37::FastWal>,
    }

    impl Head {
        pub(super) fn into_head(self) -> layout::Head {
            layout::Head {
                format: self.format,
                owner: self.owner,
                made: self.made,
                kind: self.kind.map(KindV1::into_current),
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
                fast_wal: self.fast_wal.map(v37::FastWal::into_current),
                promoting: None,
                ..layout::Head::default()
            }
        }
    }
}

mod v36 {
    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub(super) struct Head {
        pub(super) format: u32,
        pub(super) owner: u64,
        pub(super) made: crate::record::Made,
        pub(super) kind: Option<KindV1>,
        pub(super) keks: Vec<crate::keys::Kek>,
        pub(super) shredded: bool,
        pub(super) deks: Vec<crate::keys::Dek>,
        pub(super) inherited: Vec<crate::keys::InheritedDek>,
        pub(super) epoch: u64,
        pub(super) holder: u64,
        pub(super) token: u64,
        pub(super) end: u64,
        pub(super) swaps: u64,
        pub(super) runs: Vec<(u64, u64)>,
        pub(super) checkpoint: Option<(u64, u64)>,
        pub(super) versions: Vec<Version>,
        pub(super) replication: Option<ReplicationV39>,
        pub(super) fast_wal: Option<v37::FastWal>,
        pub(super) promoting: Option<u64>,
    }

    impl Head {
        pub(super) fn into_head(self) -> layout::Head {
            layout::Head {
                format: self.format,
                owner: self.owner,
                made: self.made,
                kind: self.kind.map(KindV1::into_current),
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
                fast_wal: self.fast_wal.map(v37::FastWal::into_current),
                promoting: self.promoting,
                ..layout::Head::default()
            }
        }
    }
}

mod v38 {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct SharedWalV38 {
        host_incarnation: u64,
        stream_epoch: u64,
        start_seg: u64,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct ActiveWalV38 {
        epoch: u64,
        bucket: String,
        shared: Option<SharedWalV38>,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct FastWalV38 {
        fsync: FsyncV39,
        active: Option<ActiveWalV38>,
    }

    impl FastWalV38 {
        fn into_current(self) -> FastWal {
            FastWal {
                fsync: self.fsync.into_current(),
                active: self.active.map(|active| ActiveWal {
                    epoch: active.epoch,
                    bucket: active.bucket,
                    shared: active.shared.map(|shared| SharedWal {
                        host_incarnation: shared.host_incarnation,
                        stream_epoch: shared.stream_epoch,
                        start_seg: shared.start_seg,
                        key: None,
                    }),
                }),
            }
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub(super) struct Head {
        pub(super) format: u32,
        pub(super) owner: u64,
        pub(super) made: crate::record::Made,
        pub(super) kind: Option<Kind>,
        pub(super) keks: Vec<crate::keys::Kek>,
        pub(super) shredded: bool,
        pub(super) deks: Vec<crate::keys::Dek>,
        pub(super) inherited: Vec<crate::keys::InheritedDek>,
        pub(super) epoch: u64,
        pub(super) holder: u64,
        pub(super) token: u64,
        pub(super) end: u64,
        pub(super) swaps: u64,
        pub(super) runs: Vec<(u64, u64)>,
        pub(super) checkpoint: Option<(u64, u64)>,
        pub(super) versions: Vec<Version>,
        replication: Option<ReplicationV39>,
        fast_wal: Option<FastWalV38>,
        pub(super) promoting: Option<u64>,
    }

    impl Head {
        pub(super) fn into_head(self) -> layout::Head {
            layout::Head {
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
                fast_wal: self.fast_wal.map(FastWalV38::into_current),
                promoting: self.promoting,
                ..layout::Head::default()
            }
        }
    }
}

/// Test helpers for constructing authentic pre-39 bucket objects (layouts 31..=38) and older
/// layout `39..=43` records when verifying the upgrade sweeper.
#[cfg(any(test, feature = "testing"))]
pub mod encode_legacy {
    use super::*;

    /// Encodes `head` as a layout 35 (`storage` v1) head object.
    pub fn head_v35(head: &layout::Head) -> Vec<u8> {
        let kind = head.kind.map(|k| KindV1::try_from_current(k).expect("v35 kind"));
        layout::encode(&v35::Head {
            format: 35,
            owner: head.owner,
            made: head.made,
            kind,
            keks: head.keks.clone(),
            shredded: head.shredded,
            deks: head.deks.clone(),
            inherited: head.inherited.clone(),
            epoch: head.epoch,
            holder: head.holder,
            token: head.token,
            end: head.end,
            swaps: head.swaps,
            runs: head.runs.clone(),
            checkpoint: head.checkpoint,
            versions: head.versions.clone(),
            replication: None,
            fast_wal: None,
        })
    }

    /// Encodes `head` as a layout 37 (`storage` v3) head object.
    pub fn head_v37(head: &layout::Head) -> Vec<u8> {
        layout::encode(&v37::Head {
            format: 37,
            owner: head.owner,
            made: head.made,
            kind: head.kind,
            keks: head.keks.clone(),
            shredded: head.shredded,
            deks: head.deks.clone(),
            inherited: head.inherited.clone(),
            epoch: head.epoch,
            holder: head.holder,
            token: head.token,
            end: head.end,
            swaps: head.swaps,
            runs: head.runs.clone(),
            checkpoint: head.checkpoint,
            versions: head.versions.clone(),
            replication: None,
            fast_wal: None,
            promoting: head.promoting,
        })
    }

    /// Encodes a layout 31..=33 4-byte legacy mirror marker.
    pub fn mirror_v31(format: u32) -> Vec<u8> {
        assert!((31..=33).contains(&format));
        layout::encode(&v33::Mirror { format })
    }

    /// Encodes a layout 41 (`storage` v8/v9) taking record using frozen `v41::Record`.
    pub fn record_v41(record: &layout::Record) -> Vec<u8> {
        layout::encode(&crate::layout::v41::Record {
            format: 41,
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
        })
    }

    /// Encodes a layout 43 (`storage` v11) taking record using frozen `v43::Record`.
    pub fn record_v43(record: &layout::Record) -> Vec<u8> {
        layout::encode(&crate::layout::v43::Record::for_storage(record, 43))
    }

    /// Encodes a layout 41 (`storage` v8/v9) `EpochState`.
    pub fn state_v41(state: &layout::EpochState) -> Vec<u8> {
        layout::encode(&layout::EpochState { format: 41, ..state.clone() })
    }
}
