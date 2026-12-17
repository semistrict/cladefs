// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Pinned versions are immutable names for uploaded origins. A collector needs
//! only the key. A fork keeps the complete UUID in its pending record so it
//! can recheck that same name after a crash, even with several pins at one cut.

use crate::layout::{self, Origin};
#[cfg(feature = "full")]
use crate::layout::{CellId, PinKey};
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

impl PinnedVersion {
    fn key(self) -> String {
        let Origin { parent, at, epoch } = self.origin;
        layout::pinned_version(parent, at, epoch, self.id)
    }

    pub async fn exists(self, bucket: &impl Bucket) -> Result<bool, Error> {
        Ok(bucket::head(bucket, &self.key()).await?.is_some())
    }

    #[cfg(feature = "full")]
    pub async fn check_storage(bucket: &impl Bucket, cell: CellId) -> Result<u32, Error> {
        let gated = bucket.storage_for(cell).await?;
        let needed = layout::STORAGE_PINNED_VERSIONS;
        if gated < needed {
            return Err(Error::FormatGated { family: "storage", needed, gated });
        }
        Ok(gated)
    }

    /// The caller holds an admitted reader for this origin through publication.
    #[cfg(feature = "full")]
    pub async fn publish(bucket: &impl Bucket, origin: Origin) -> Result<Self, Error> {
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

    #[cfg(feature = "full")]
    pub async fn list(bucket: &impl Bucket, cell: CellId) -> Result<Vec<Self>, Error> {
        Self::check_storage(bucket, cell).await?;
        let mut pins = std::collections::BTreeMap::new();
        for meta in bucket::list(bucket, &layout::references(cell)).await? {
            if let Some((parent, at, PinKey::Pinned { epoch, id })) = layout::pin_key(&meta.key) {
                let origin = Origin { parent, at, epoch };
                let pin = Self { id, origin };
                if parent != cell
                    || at == u64::MAX
                    || pin.key() != meta.key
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
    Ok(head.version(version).copied().filter(|v| v.at == origin.at && v.epoch == origin.epoch))
}
