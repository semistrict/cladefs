// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: a bucket's metadata ([`layout::METADATA`], `metadata.json`, board 17383): every storage
//! version ([`STORAGE`]) whose objects it may hold, as JSON.
//!
//! A build reads and writes one storage version. Each object says the version of its own format, and
//! one of another version is refused by name where it is read. So a bucket older builds wrote to is
//! opened with a warning, never refused: what is made in it now is as good as in any other bucket,
//! and only what they left there is out of reach (the user, 2026-12-22, hotbed question 742).
//!
//! What is refused whole is a bucket holding objects that aren't cladefs's ([`Refusal::Foreign`]).

use crate::bucket::{self, Bucket, Created, Updated, Version};
use crate::{Error, identity, layout};
use formats::STORAGE;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// The format of a bucket's metadata.
pub const FORMAT: formats::Format = formats::Format::new("bucket metadata", 1);

/// The most a bucket's metadata is read of (64 KiB): untrusted bytes, never decoded past it.
pub const MAX_BYTES: usize = 64 << 10;

/// A bucket's metadata, as `metadata.json` holds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Metadata {
    /// [`FORMAT`]'s version.
    pub format: u32,
    /// Every storage version whose objects it may hold: a writer adds its own before it writes
    /// anything else ([`ensure_formatted`]), and none is ever taken out.
    pub storage_versions: BTreeSet<u32>,
}

impl Default for Metadata {
    /// That of a bucket this build formats.
    fn default() -> Self {
        Self { format: FORMAT.version, storage_versions: BTreeSet::from([STORAGE]) }
    }
}

impl Metadata {
    /// It as `metadata.json` holds it: JSON, indented, as an operator reads it in the bucket.
    pub fn encode(&self) -> Vec<u8> {
        // Numbers and a set of them: nothing that fails to encode.
        let mut bytes = serde_json::to_vec_pretty(self).expect("a bucket's metadata encodes");
        bytes.push(b'\n');
        bytes
    }

    /// Decodes `bytes`, untrusted, refusing a format this build doesn't read, and what means
    /// nothing: no storage version, or a version 0.
    #[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn decode(bytes: &[u8]) -> Result<Self, Refusal> {
        if bytes.len() > MAX_BYTES {
            return Err(Refusal::TooLarge(bytes.len()));
        }
        let metadata: Self =
            serde_json::from_slice(bytes).map_err(|err| Refusal::Corrupt(err.to_string()))?;
        FORMAT.check(metadata.format)?;
        match metadata.storage_versions.first() {
            None => Err(Refusal::Corrupt("no storage versions".to_owned())),
            Some(0) => Err(Refusal::Corrupt("a storage version 0".to_owned())),
            Some(_) => Ok(metadata),
        }
    }

    /// The storage versions it may hold objects of that this build doesn't read.
    pub fn unread(&self) -> impl Iterator<Item = u32> {
        self.storage_versions.iter().copied().filter(|version| *version != STORAGE)
    }

    /// Warns of what its bucket may hold that this build doesn't read ([`Metadata::unread`]).
    fn warn_of_unread(&self) {
        let unread: Vec<String> = self.unread().map(|version| version.to_string()).collect();
        if !unread.is_empty() {
            log::warn!(
                "cladefs: the bucket may hold objects of storage versions {}: this build reads \
                 version {STORAGE} alone, and refuses each of the others where it meets one",
                unread.join(", ")
            );
        }
    }
}

/// Why a bucket's metadata, or the bucket for want of any, is refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("{object}: {0} bytes, more than {MAX_BYTES}", object = layout::METADATA)]
    TooLarge(usize),
    #[error("{object}: {0}", object = layout::METADATA)]
    Corrupt(String),
    #[error("{object}: {0}", object = layout::METADATA)]
    Format(#[from] formats::Refused),
    #[error(
        "the bucket holds objects, but neither {} nor {}: it is no bucket of cladefs's",
        layout::METADATA,
        layout::IDENTITY
    )]
    Foreign,
}

/// What a bucket says of itself, as a host finds it.
enum Found {
    /// Its metadata, at this version of its object.
    Stored(Metadata, Version),
    /// None, in a bucket of cladefs's by its identity: one an older build formatted.
    Older,
    /// None, in an empty bucket.
    Empty,
}

/// The most [`found`]'s BUGGIFY site holds its listing back.
#[cfg(feature = "full")]
const FOUND_HOLD: std::time::Duration = std::time::Duration::from_millis(200);

/// `bucket`'s metadata and the version of its object, if it has any.
async fn stored(bucket: &impl Bucket) -> Result<Option<(Metadata, Version)>, Error> {
    let Some(object) = bucket::get(bucket, layout::METADATA).await? else { return Ok(None) };
    Ok(Some((Metadata::decode(&object.bytes)?, object.meta.version)))
}

/// What `bucket` says of itself. A writer writes a bucket's metadata before any other object of it
/// ([`ensure_formatted`]), so an object listed beside none is another's or an older build's, unless
/// it is a formatting's that landed between the read and the listing: the metadata is read again
/// once the listing shows objects, so that one host formatting a bucket never makes another booting
/// beside it refuse the bucket as foreign (board 16149).
async fn found(bucket: &impl Bucket) -> Result<Found, Error> {
    if let Some((metadata, version)) = stored(bucket).await? {
        return Ok(Found::Stored(metadata, version));
    }
    // cladefs: BUGGIFY (board 16149): the listing made long after the read, as a slow network or a
    // paused process makes it, so that another host's formatting, and its first objects, land
    // between them.
    #[cfg(feature = "full")]
    if crate::buggify!(0.3) {
        crate::buggify::hold(FOUND_HOLD).await;
    }
    let listed = bucket::list_delimited(bucket, "").await?;
    if listed.objects.is_empty() && listed.prefixes.is_empty() {
        return Ok(Found::Empty);
    }
    if let Some((metadata, version)) = stored(bucket).await? {
        return Ok(Found::Stored(metadata, version));
    }
    match identity::get(bucket).await? {
        Some(_) => Ok(Found::Older),
        None => Err(Refusal::Foreign.into()),
    }
}

/// `bucket`'s metadata, for what writes nothing to it: none if it is empty, or an older build
/// formatted it without any. Warns of the storage versions it may hold objects of that this build
/// doesn't read; refuses a bucket that isn't cladefs's.
pub async fn check(bucket: &impl Bucket) -> Result<Option<Metadata>, Error> {
    match found(bucket).await? {
        Found::Stored(metadata, _) => {
            metadata.warn_of_unread();
            Ok(Some(metadata))
        }
        Found::Older | Found::Empty => Ok(None),
    }
}

/// [`check`], for what is about to write to `bucket`: its metadata says it may hold objects of this
/// build's storage version once this returns, written first in an empty bucket, and added by
/// compare-and-swap to what older builds, or other hosts meanwhile, left.
pub async fn ensure_formatted(bucket: &impl Bucket) -> Result<(), Error> {
    loop {
        let wrote = match found(bucket).await? {
            Found::Stored(metadata, _) if metadata.storage_versions.contains(&STORAGE) => {
                metadata.warn_of_unread();
                return Ok(());
            }
            Found::Stored(mut metadata, version) => {
                metadata.storage_versions.insert(STORAGE);
                let update =
                    bucket::update(bucket, layout::METADATA, metadata.encode(), &version).await?;
                matches!(update, Updated::Updated(_)).then_some(metadata)
            }
            unformatted => {
                if matches!(unformatted, Found::Older) {
                    log::warn!(
                        "cladefs: an older build formatted the bucket: this build reads storage \
                         version {STORAGE} alone, and refuses what that build left where it meets it"
                    );
                }
                let made = Metadata::default();
                let create = bucket::create(bucket, layout::METADATA, made.encode()).await?;
                matches!(create, Created::Created(_)).then_some(made)
            }
        };
        // Another host's write landed first if none: what it left is read anew.
        if let Some(metadata) = wrote {
            metadata.warn_of_unread();
            return Ok(());
        }
    }
}

#[cfg(all(test, feature = "full"))]
mod tests {
    use super::*;
    use crate::object_bucket::ObjectBucket;
    use object_store::memory::InMemory;
    use std::sync::Arc;

    fn memory() -> ObjectBucket {
        ObjectBucket::new(Arc::new(InMemory::new()), "")
    }

    fn block_on<T>(future: impl Future<Output = T>) -> T {
        futures::executor::block_on(future)
    }

    async fn held(bucket: &ObjectBucket) -> Metadata {
        stored(bucket).await.unwrap().unwrap().0
    }

    /// A bucket older builds, or newer ones, wrote to opens for readers and writers alike, whatever
    /// storage versions it may hold objects of; a writer's is added to them, and none is lost. The
    /// fields earlier builds kept there refuse nothing.
    #[test]
    fn a_bucket_of_other_storage_versions_opens() {
        block_on(async {
            let bucket = memory();
            let older = br#"{"format": 1, "storage": 9, "fxfs": 66, "storage_versions": [6, 9]}"#;
            bucket::create(&bucket, layout::METADATA, older.to_vec()).await.unwrap();
            let read = check(&bucket).await.unwrap().unwrap();
            assert_eq!(read.unread().collect::<Vec<_>>(), [6, 9]);
            assert_eq!(held(&bucket).await, read, "a reader writes nothing");
            ensure_formatted(&bucket).await.unwrap();
            let both = BTreeSet::from([6, 9, STORAGE]);
            assert_eq!(held(&bucket).await.storage_versions, both);
            ensure_formatted(&bucket).await.unwrap();
            assert_eq!(held(&bucket).await.storage_versions, both);
        });
    }

    /// An empty bucket is formatted by a writer alone; one with an identity and no metadata is an
    /// older build's, and is too; one holding anything else is refused by both, untouched.
    #[test]
    fn a_bucket_with_no_metadata_is_formatted_unless_foreign() {
        block_on(async {
            let empty = memory();
            assert_eq!(check(&empty).await.unwrap(), None);
            ensure_formatted(&empty).await.unwrap();
            assert_eq!(held(&empty).await, Metadata::default());

            let older = memory();
            let identity = identity::Identity { format: 39, number: identity::ROOT, id: 7 };
            let bytes = layout::encode(&identity);
            bucket::create(&older, layout::IDENTITY, bytes).await.unwrap();
            assert_eq!(check(&older).await.unwrap(), None);
            ensure_formatted(&older).await.unwrap();
            assert_eq!(held(&older).await, Metadata::default());

            let foreign = memory();
            bucket::create(&foreign, "photos/cat.jpg", b"cat".to_vec()).await.unwrap();
            for refused in [check(&foreign).await.map(drop), ensure_formatted(&foreign).await] {
                assert!(matches!(refused, Err(Error::Metadata(Refusal::Foreign))), "{refused:?}");
            }
            assert!(stored(&foreign).await.unwrap().is_none());
        });
    }

    #[test]
    fn what_means_nothing_is_refused() {
        let json = |format: &str, versions: &str| {
            format!(r#"{{"format":{format},"storage_versions":{versions}}}"#)
        };
        for bad in [
            String::new(),
            "not json".to_owned(),
            "[]".to_owned(),
            r#"{"storage_versions":[1]}"#.to_owned(),
            r#"{"format":1}"#.to_owned(),
            json("0", "[1]"),
            json("2", "[1]"),
            json("4294967296", "[1]"),
            json("1", "[]"),
            json("1", "[0, 1]"),
            json("1", r#"["1"]"#),
            json("1", "[1, -1]"),
            json("1", "[4294967296]"),
        ] {
            assert!(Metadata::decode(bad.as_bytes()).is_err(), "should refuse {bad:?}");
        }
        let unread = Metadata::decode(json("2", "[1]").as_bytes()).unwrap_err();
        assert!(unread.to_string().contains("bucket metadata version 2"), "{unread}");
        let oversized = vec![b' '; MAX_BYTES + 1];
        assert_eq!(Metadata::decode(&oversized), Err(Refusal::TooLarge(MAX_BYTES + 1)));
        formats::adversarial::assert_decoder_survives(
            "bucket metadata",
            &Metadata::default().encode(),
            Metadata::decode,
        );
    }
}
