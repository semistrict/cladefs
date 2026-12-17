// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Pinned versions are immutable names for uploaded origins. A collector needs
//! only the key. A fork keeps the complete UUID in its pending record so it
//! can recheck that same name after a crash, even with several pins at one cut.

use crate::layout::{self, CellId, Origin, PinKey};
use crate::{Bucket, Error, bucket};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum VersionId {
    Writer(u64),
    Pinned([u8; 16]),
}

impl From<u64> for VersionId {
    fn from(value: u64) -> Self {
        Self::Writer(value)
    }
}

impl std::str::FromStr for VersionId {
    type Err = &'static str;

    fn from_str(id: &str) -> Result<Self, Self::Err> {
        if let Some(uuid) = layout::parse_uuid_v7(id) {
            return Ok(Self::Pinned(uuid));
        }
        match u64::from_str_radix(id, 16) {
            Ok(n) if n != 0 => Ok(Self::Writer(n)),
            _ => Err("expected a nonzero hexadecimal version or a pinned version UUIDv7"),
        }
    }
}

impl std::fmt::LowerHex for VersionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Writer(id) => write!(f, "{id:x}"),
            Self::Pinned(id) => f.write_str(&layout::format_uuid(*id)),
        }
    }
}

impl VersionId {
    pub fn parts(self) -> (u64, Option<[u8; 16]>) {
        match self {
            Self::Writer(id) => (id, None),
            Self::Pinned(id) => (0, Some(id)),
        }
    }

    pub fn wire(self) -> (u64, Option<String>) {
        let (version, pin) = self.parts();
        (version, pin.map(layout::format_uuid))
    }

    pub fn parse(version: u64, pin: Option<&str>) -> Option<Self> {
        match (version, pin) {
            (_, None) => Some(Self::Writer(version)),
            (0, Some(uuid)) => layout::parse_uuid_v7(uuid).map(Self::Pinned),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinnedVersion {
    pub origin: Origin,
    pub id: [u8; 16],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Publication {
    Staging,
    Standing,
    Abandoned,
    Dropped,
}

impl Publication {
    pub(crate) fn reapable(self) -> bool {
        matches!(self, Self::Dropped | Self::Abandoned)
    }
}

impl PinnedVersion {
    pub(crate) fn key(self) -> String {
        let Origin { parent, at, epoch } = self.origin;
        layout::pinned_version(parent, at, epoch, self.id)
    }

    pub(crate) fn decision(self) -> String {
        let Origin { parent, at, epoch } = self.origin;
        layout::version_decision(parent, at, epoch, self.id)
    }

    pub(crate) fn keeper(key: &str) -> Option<Self> {
        let (parent, at, PinKey::Pinned { epoch, id }) = layout::pin_key(key)? else { return None };
        let pin = Self { origin: Origin { parent, at, epoch }, id };
        (pin.key() == key).then_some(pin)
    }

    // LIST may have missed a concurrent publication. Only the conditional
    // decision below authorizes deletion, never the listing alone.
    pub(crate) fn publication(
        self,
        bucket: &impl Bucket,
        keeper: &bucket::Meta,
        objects: &std::collections::BTreeMap<String, bucket::Meta>,
    ) -> Publication {
        Self::classify(bucket, keeper, objects.get(&self.decision()))
    }

    pub(crate) async fn recheck(
        self,
        bucket: &impl Bucket,
        keeper: &bucket::Meta,
    ) -> Result<Publication, Error> {
        let decision = bucket::head(bucket, &self.decision()).await?;
        Ok(Self::classify(bucket, keeper, decision.as_ref()))
    }

    fn classify(
        bucket: &impl Bucket,
        keeper: &bucket::Meta,
        decision: Option<&bucket::Meta>,
    ) -> Publication {
        match decision {
            Some(name) if name.size == 0 => Publication::Dropped,
            Some(_) => Publication::Standing,
            None if keeper.modified.saturating_add(crate::reader_pin::PIN_STALE) < bucket.now() => {
                Publication::Abandoned
            }
            None => Publication::Staging,
        }
    }

    pub(crate) async fn retire_if_unpublished(self, bucket: &impl Bucket) -> Result<bool, Error> {
        Self::check_storage(bucket, self.origin.parent).await?;
        Ok(matches!(
            bucket::create(bucket, &self.decision(), Vec::new()).await?,
            bucket::Created::Created(_)
        ))
    }

    pub async fn exists(self, bucket: &impl Bucket) -> Result<bool, Error> {
        Ok(bucket::head(bucket, &self.decision()).await?.is_some_and(|meta| meta.size == 1))
    }

    pub async fn check_storage(bucket: &impl Bucket, cell: CellId) -> Result<u32, Error> {
        let gated = bucket.storage_for(cell).await?;
        let needed = layout::STORAGE_PINNED_VERSIONS;
        if gated < needed {
            return Err(Error::FormatGated { family: "storage", needed, gated });
        }
        Ok(gated)
    }

    /// Protect an anonymous writer cut while it uploads. The writer
    /// publishes its epoch state before the UUID can become visible.
    #[cfg(feature = "full")]
    pub async fn from_writer<E: From<Error>>(
        bucket: &impl Bucket,
        origin: Origin,
        upload: impl Future<Output = Result<(), E>>,
    ) -> Result<Self, E> {
        let pin = Self::stage(bucket, origin).await?;
        // A collector reads the state before listing keepers. If a newer
        // state was already visible before this PUT, the cut might already
        // have been collected, unless an existing version still protects it.
        let Origin { parent, at, epoch } = origin;
        let head = crate::states::trusted_waiting(bucket, parent).await?.ok_or(Error::Stale)?;
        if head.deleted()
            || head.shredded
            || (head.end > at.saturating_add(1)
                && !head.versions.iter().any(|v| v.at == at && v.epoch == epoch))
        {
            return Err(Error::Stale.into());
        }
        upload.await?;
        // Crash after the epoch state lands, before the UUID is visible.
        fail::fail_point!("pinned::uploaded");
        // A takeover during upload could have reused this segment number.
        let head = crate::states::trusted_waiting(bucket, parent).await?.ok_or(Error::Stale)?;
        if head.deleted() || head.shredded || head.epoch_of(at) != Some(epoch) {
            return Err(Error::Stale.into());
        }
        pin.commit(bucket).await?;
        Ok(pin)
    }

    /// A staged keeper protects its origin but is invisible to clients.
    #[cfg(feature = "full")]
    pub(crate) async fn stage(bucket: &impl Bucket, origin: Origin) -> Result<Self, Error> {
        let storage = Self::check_storage(bucket, origin.parent).await?;
        let pin = Self { origin, id: layout::new_uuid_v7() };
        let value =
            layout::Reference::of_format(bucket.random_u64(), layout::format_for_storage(storage));
        match bucket::create(bucket, &pin.key(), layout::encode(&value)).await? {
            bucket::Created::Created(_) => Ok(pin),
            _ => Err(Error::Read(format!(
                "duplicate pinned version {}",
                layout::format_uuid(pin.id)
            ))),
        }
    }

    /// Publish only after verifying the uploaded segment.
    /// A collector may already have fenced a stalled creator with an empty object.
    #[cfg(feature = "full")]
    pub(crate) async fn commit(self, bucket: &impl Bucket) -> Result<(), Error> {
        match bucket::create(bucket, &self.decision(), vec![1]).await? {
            bucket::Created::Created(_) => Ok(()),
            bucket::Created::Exists(_) => Err(Error::Deleted),
        }
    }

    #[cfg(feature = "full")]
    pub async fn list(bucket: &impl Bucket, cell: CellId) -> Result<Vec<Self>, Error> {
        Self::check_storage(bucket, cell).await?;
        let mut pins = std::collections::BTreeMap::new();
        for meta in bucket::list(bucket, &layout::version_decisions(cell)).await? {
            if meta.size == 0 {
                continue;
            }
            if let Some((parent, at, epoch, id)) = layout::decision_key(&meta.key) {
                let origin = Origin { parent, at, epoch };
                let pin = Self { id, origin };
                if parent != cell
                    || at == u64::MAX
                    || meta.size != 1
                    || pin.decision() != meta.key
                    || pins.insert(id, pin).is_some()
                {
                    return Err(Error::Corrupt(format!(
                        "invalid or duplicate pinned version in {cell}"
                    )));
                }
            }
        }
        Ok(pins.into_values().collect())
    }

    #[cfg(feature = "full")]
    pub async fn find(
        bucket: &impl Bucket,
        cell: CellId,
        id: [u8; 16],
    ) -> Result<Option<Self>, Error> {
        Ok(Self::list(bucket, cell).await?.into_iter().find(|pin| pin.id == id))
    }

    #[cfg(feature = "full")]
    pub async fn delete(self, bucket: &impl Bucket) -> Result<(), Error> {
        Self::check_storage(bucket, self.origin.parent).await?;
        // An old in-flight create must never republish a dropped UUID.
        let decision = self.decision();
        bucket.rewritable(&decision).await;
        bucket::overwrite(bucket, &decision, Default::default()).await?;
        Ok(bucket::delete(bucket, &self.key()).await?)
    }
}

/// Resolve an exact cut after publishing the child's reference. Pinned versions
/// are private to the source tenant. They have no share bit on the writer's head.
pub(crate) async fn named(
    bucket: &impl Bucket,
    head: Option<&layout::Head>,
    origin: Origin,
    version: u64,
    pin: Option<[u8; 16]>,
) -> Result<Option<layout::Version>, Error> {
    let Some(head) = head else { return Ok(None) };
    if let Some(id) = pin {
        let pinned = PinnedVersion { id, origin };
        return Ok(pinned.exists(bucket).await?.then_some(layout::Version {
            id: 0,
            at: origin.at,
            epoch: origin.epoch,
            shared: false,
        }));
    }
    if head.deleted() {
        return Ok(None);
    }
    Ok(head.version(version).copied().filter(|v| v.at == origin.at && v.epoch == origin.epoch))
}
