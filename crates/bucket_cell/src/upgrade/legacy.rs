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

/// Decoded pre-39 head plus retired fields that the upgrade sweeper must refuse to silently drop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DecodedHead {
    pub(crate) head: Head,
    /// True when the pre-39 head carried a retired peer-replication (`doc-21`) configuration.
    /// Before layout 39, `head::take` refused any non-deleted head with `replication.is_some()`
    /// because acknowledged commits could sit on peers alone; the sweeper preserves that refusal.
    pub(crate) has_peer_replication: bool,
}

/// Decodes a pre-39 `<C>head` (`format` in `31..=38`) into [`DecodedHead`], validating all
/// untrusted wire invariants at the decode boundary.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub(crate) fn decode_head(cell: CellId, bytes: &[u8]) -> Result<DecodedHead, Error> {
    let format = leading_format(bytes)
        .ok_or_else(|| Error::Corrupt(format!("{cell}'s head: no format")))?;
    let decoded = match format {
        31 => layout::decode::<v31::Head>(bytes)?.into_decoded(cell),
        32..=34 => layout::decode::<v32::Head>(bytes)?.into_decoded(),
        35 => layout::decode::<v35::Head>(bytes)?.into_decoded(),
        36 => layout::decode::<v36::Head>(bytes)?.into_decoded(),
        37 => layout::decode::<v37::Head>(bytes)?.into_decoded(),
        38 => layout::decode::<v38::Head>(bytes)?.into_decoded(),
        _ => return Err(Error::Format { cell, format }),
    };
    let head = &decoded.head;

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
    Ok(decoded)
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
        pub(super) fn into_decoded(self, cell: CellId) -> DecodedHead {
            if self.replication.as_ref().is_some_and(|r| r.wish.fsync == FsyncV31::Local) {
                log::warn!(
                    "cladefs: cell {cell}'s format 31 head uses removed Fsync::Local; \
                     treating as Fsync::Ordered"
                );
            }
            let has_peer_replication = self.replication.is_some();
            DecodedHead {
                head: layout::Head {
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
                },
                has_peer_replication,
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
        pub(super) fn into_decoded(self) -> DecodedHead {
            let has_peer_replication = self.replication.is_some();
            DecodedHead {
                head: layout::Head {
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
                },
                has_peer_replication,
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
        pub(super) fn into_decoded(self) -> DecodedHead {
            let has_peer_replication = self.replication.is_some();
            DecodedHead {
                head: layout::Head {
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
                },
                has_peer_replication,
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
        pub(super) fn into_decoded(self) -> DecodedHead {
            let has_peer_replication = self.replication.is_some();
            DecodedHead {
                head: layout::Head {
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
                },
                has_peer_replication,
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
        pub(super) fn into_decoded(self) -> DecodedHead {
            let has_peer_replication = self.replication.is_some();
            DecodedHead {
                head: layout::Head {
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
                },
                has_peer_replication,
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
        pub(super) fn into_decoded(self) -> DecodedHead {
            let has_peer_replication = self.replication.is_some();
            DecodedHead {
                head: layout::Head {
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
                },
                has_peer_replication,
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

    /// Encodes `head` as a layout 37 (`storage` v3) head carrying retired peer replication so tests
    /// can verify the upgrade sweeper refuses to drop the replication guard.
    pub fn head_v37_with_replication(head: &layout::Head) -> Vec<u8> {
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
            replication: Some(ReplicationV39 {
                wish: WishV39 { f: 1, fsync: FsyncV39::Replicated },
                configuration: Some(Configuration {
                    number: 1,
                    epoch: head.epoch,
                    f: 1,
                    members: vec![Member {
                        address: "10.0.0.1:9000".to_owned(),
                        incarnation: 101,
                    }],
                }),
            }),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{checkpoint, evidence};
    use crate::record::Made;
    use extent_frame::segment::Footer;
    use std::path::PathBuf;

    /// Same golden `CellId` used by the historical `formats/bucket-layout/31..=38` corpus.
    const CELL: CellId = CellId { tenant: 0x2f, id: (3 << 48) | 7 };

    fn corpus_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/legacy_corpus")
    }

    /// Verifies that every single historical `.bin` golden case from `formats/bucket-layout/31..=38`
    /// decodes through the upgrade sweeper's legacy decoders with exact expected field values.
    #[test]
    fn every_historical_pre_39_golden_case_decodes() {
        let root = corpus_dir();
        let mut total_checked = 0usize;
        for version in 31u32..=38 {
            let dir = root.join(version.to_string());
            let mut entries: Vec<_> = std::fs::read_dir(&dir)
                .unwrap_or_else(|e| panic!("missing legacy corpus dir {}: {e}", dir.display()))
                .map(|r| r.unwrap())
                .filter(|e| e.path().extension().is_some_and(|ext| ext == "bin"))
                .collect();
            entries.sort_by_key(|e| e.file_name());
            assert!(!entries.is_empty(), "empty legacy corpus dir {}", dir.display());

            for entry in entries {
                let path = entry.path();
                let stem = path.file_stem().unwrap().to_str().unwrap();
                let bytes = std::fs::read(&path).unwrap();
                total_checked += 1;

                match stem {
                    "head-root" => {
                        let d = decode_head(CELL, &bytes).unwrap_or_else(|e| {
                            panic!("v{version}/{stem}: {e}");
                        });
                        assert_eq!(d.head.format, version, "v{version}/{stem}");
                        assert_eq!(d.head.owner, 0x1234_5678, "v{version}/{stem}");
                        assert_eq!(d.head.made, Made::Root, "v{version}/{stem}");
                        assert_eq!(d.head.kind, Some(Kind::RemovedFxfs), "v{version}/{stem}");
                        assert_eq!(d.head.epoch, 4, "v{version}/{stem}");
                        assert_eq!(d.head.holder, 153, "v{version}/{stem}");
                        assert_eq!(d.head.token, 12, "v{version}/{stem}");
                        assert_eq!(d.head.end, 5, "v{version}/{stem}");
                        assert_eq!(d.head.swaps, 7, "v{version}/{stem}");
                        assert_eq!(d.head.runs, vec![(0, 1), (3, 4)], "v{version}/{stem}");
                        assert_eq!(d.head.checkpoint, Some((3, 4)), "v{version}/{stem}");
                        assert_eq!(d.head.versions.len(), 1, "v{version}/{stem}");
                        assert_eq!(d.head.keks.len(), 1, "v{version}/{stem}");
                        assert_eq!(d.head.deks.len(), 1, "v{version}/{stem}");
                        assert_eq!(d.head.inherited.len(), 1, "v{version}/{stem}");
                        assert!(d.has_peer_replication, "v{version}/{stem} has replication");
                        assert!(d.head.fast_wal.is_none(), "v{version}/{stem}");
                        assert!(d.head.promoting.is_none(), "v{version}/{stem}");
                    }
                    "head-clone" => {
                        let d = decode_head(CELL, &bytes).unwrap_or_else(|e| {
                            panic!("v{version}/{stem}: {e}");
                        });
                        assert_eq!(d.head.format, version);
                        assert!(matches!(d.head.made, Made::Clone(_)));
                        assert!(!d.has_peer_replication);
                    }
                    "head-forking" => {
                        let d = decode_head(CELL, &bytes).unwrap_or_else(|e| {
                            panic!("v{version}/{stem}: {e}");
                        });
                        assert_eq!(d.head.format, version);
                        assert!(matches!(d.head.made, Made::Forking { .. }));
                        assert!(!d.has_peer_replication);
                    }
                    "head-disk" => {
                        let d = decode_head(CELL, &bytes).unwrap_or_else(|e| {
                            panic!("v{version}/{stem}: {e}");
                        });
                        assert_eq!(d.head.format, version);
                        assert_eq!(d.head.kind, Some(Kind::Disk));
                    }
                    "head-promoting" => {
                        let d = decode_head(CELL, &bytes).unwrap_or_else(|e| {
                            panic!("v{version}/{stem}: {e}");
                        });
                        assert_eq!(d.head.format, version);
                        assert!(d.head.promoting.is_some());
                        assert_eq!(d.head.end, 0);
                    }
                    "head-fast-wal" => {
                        let d = decode_head(CELL, &bytes).unwrap_or_else(|e| {
                            panic!("v{version}/{stem}: {e}");
                        });
                        assert_eq!(d.head.format, version);
                        assert!(d.head.fast_wal.is_some());
                        assert!(!d.has_peer_replication);
                    }
                    "head-shared-fast-wal" => {
                        let d = decode_head(CELL, &bytes).unwrap_or_else(|e| {
                            panic!("v{version}/{stem}: {e}");
                        });
                        assert_eq!(d.head.format, version);
                        let shared = d
                            .head
                            .fast_wal
                            .as_ref()
                            .and_then(|fw| fw.active.as_ref())
                            .and_then(|a| a.shared)
                            .expect("shared fast WAL");
                        assert_eq!(shared.host_incarnation, 66);
                        assert_eq!(shared.stream_epoch, 3);
                        assert_eq!(shared.start_seg, 7);
                        assert_eq!(shared.key, None);
                    }
                    "identity" => {
                        let id = decode_identity(&bytes).unwrap();
                        assert_eq!(id.format, version);
                        assert_eq!(id.number, 3);
                        assert_eq!(id.id, 0xdead_beef_cafe_0003);
                    }
                    "registry" => {
                        let reg = decode_registry(&bytes).unwrap();
                        assert_eq!(reg.format, version);
                        assert!(!reg.buckets.is_empty());
                    }
                    "objectid" => {
                        let taker = decode_objectid(&bytes).unwrap();
                        assert_eq!(taker.format, version);
                    }
                    "collector-lease" => {
                        let lease = decode_collector_lease(CELL, &bytes).unwrap();
                        assert_eq!(lease.format, version);
                    }
                    "reference" => {
                        let r = decode_reference(&bytes).unwrap();
                        assert_eq!(r.format, version);
                    }
                    "retired" => {
                        let r = decode_retired(&bytes).unwrap();
                        assert_eq!(r.format, version);
                    }
                    "mirror" => {
                        let (fmt, m) = decode_mirror(&bytes).unwrap();
                        assert_eq!(fmt, version);
                        assert_eq!(m.format, version);
                        assert_eq!(m.state, MirrorState::Marked);
                    }
                    "mirror-copying" => {
                        let (fmt, m) = decode_mirror(&bytes).unwrap();
                        assert_eq!(fmt, version);
                        assert!(matches!(m.state, MirrorState::Copying { .. }));
                    }
                    "segment-footer" => {
                        let f = Footer::decode(&bytes, layout::DATA_FOOTER_FORMAT).unwrap();
                        assert_eq!(f.cell, CELL);
                        assert_eq!(leading_format(&bytes), Some(version));
                    }
                    "own-extent-footer" => {
                        assert_eq!(leading_format(&bytes), Some(version));
                        layout::decode_own_extent_footer(&bytes).unwrap();
                    }
                    "evidence-footer" => {
                        let ef = evidence::Footer::decode(&bytes).unwrap();
                        assert_eq!(ef.format, version);
                    }
                    "checkpoint-footer" => {
                        assert_eq!(leading_format(&bytes), Some(version));
                        checkpoint::Table::decode(&bytes).unwrap();
                    }
                    "checkpoint-appendix" => {
                        assert_eq!(leading_format(&bytes), Some(version));
                        let lengths = checkpoint::decode_appendix(&bytes).unwrap();
                        assert!(!lengths.is_empty());
                    }
                    "evidence-units" => {
                        let units: Vec<evidence::Unit> = layout::decode(&bytes).unwrap();
                        assert!(!units.is_empty());
                    }
                    "keys" => {
                        let text = std::str::from_utf8(&bytes).unwrap();
                        assert!(text.lines().count() > 10);
                        for line in text.lines() {
                            let _ = layout::kind(line);
                        }
                    }
                    other => panic!("unhandled legacy golden fixture v{version}/{other}"),
                }
            }
        }
        assert_eq!(total_checked, 151, "expected all 151 historical 31..=38 golden .bin files");
    }
}
