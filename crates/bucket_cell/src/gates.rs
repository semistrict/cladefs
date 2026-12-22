// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: a bucket's storage version (doc-28, [`formats::gates`]): read by each host opening the
//! bucket into the bucket's own [`Ratchet`] ([`Bucket::ratchet`]), which says what its writers
//! write, and raised by [`ratchet`].
//!
//! It is kept in the bucket's metadata ([`Metadata`], board 17383), written before any other
//! object of the bucket ([`ensure_formatted`]). A bucket holding cladefs's objects and no metadata
//! is one a build from before it formatted: at [`UNRECORDED`], which no build writes, until
//! ratcheted. A bucket holding objects that aren't cladefs's is refused ([`Refusal::Foreign`]).
//!
//! A bucket older builds wrote to is opened with a warning, never refused for what it holds: each
//! object says the version of its own format, and one of a version this build doesn't read is
//! refused by name where it is met (the user, 2026-12-22, hotbed question 742).

use crate::bucket::{self, Bucket, Created, IfChanged, Updated, Version};
use crate::metadata::{Metadata, Refusal, UNRECORDED};
use crate::{Error, identity, layout};
pub use formats::Ratchet;
use formats::gates::{
    CURRENT_STORAGE, OLDEST_WRITABLE_STORAGE, check_ratchet, check_writable_storage,
};

/// How a bucket is asked: until it answers, or once, so that one out of reach holds up nothing
/// (board 15226, board 16544).
#[derive(Clone, Copy, Debug)]
enum Ask {
    UntilAnswered,
    Once,
}

impl Ask {
    /// The object at `key` in `bucket`: `None` if it has none.
    async fn get(self, bucket: &impl Bucket, key: &str) -> Result<Option<bucket::Object>, Error> {
        match self {
            Self::UntilAnswered => Ok(bucket::get(bucket, key).await?),
            Self::Once => match bucket.get(key).await {
                Ok(object) => Ok(Some(object)),
                Err(bucket::Error::NotFound) => Ok(None),
                Err(err) => Err(failed(key, err)),
            },
        }
    }

    /// Whether `bucket` holds nothing.
    async fn empty(self, bucket: &impl Bucket) -> Result<bool, Error> {
        let holds =
            |listed: &bucket::Listing| !listed.objects.is_empty() || !listed.prefixes.is_empty();
        match self {
            Self::UntilAnswered => Ok(!holds(&bucket::list_delimited(bucket, "").await?)),
            Self::Once => {
                let mut after: Option<String> = None;
                loop {
                    let page = bucket::Page { after: after.as_deref(), max: 1 };
                    let listed =
                        bucket.list_delimited("", page).await.map_err(|err| failed("", err))?;
                    if holds(&listed) {
                        return Ok(false);
                    }
                    match listed.next {
                        Some(next) => after = Some(next),
                        None => return Ok(true),
                    }
                }
            }
        }
    }
}

/// `err`, a request's of `key` made once.
fn failed(key: &str, err: bucket::Error) -> Error {
    match err {
        bucket::Error::Refused(refusal) => bucket::Refused::of(key, refusal).into(),
        err => Error::Read(format!("{key}: {err}")),
    }
}

/// What a bucket says of itself, as a host finds it.
enum Found {
    /// Its metadata, at this version of its object.
    Stored(Metadata, Version),
    /// None, in a bucket of cladefs's by its identity: one a build from before it formatted.
    Unrecorded,
    /// None, in an empty bucket.
    Empty,
}

impl Found {
    /// Its metadata, if it holds anything.
    fn metadata(self) -> Option<Metadata> {
        match self {
            Self::Stored(metadata, _) => Some(metadata),
            Self::Unrecorded => Some(Metadata::at(UNRECORDED)),
            Self::Empty => None,
        }
    }
}

/// The most [`found`]'s BUGGIFY site holds its listing back.
#[cfg(feature = "full")]
const FOUND_HOLD: std::time::Duration = std::time::Duration::from_millis(200);

/// `bucket`'s metadata and the version of its object, if it has any.
async fn stored(bucket: &impl Bucket, ask: Ask) -> Result<Option<(Metadata, Version)>, Error> {
    let Some(object) = ask.get(bucket, layout::METADATA).await? else { return Ok(None) };
    Ok(Some((Metadata::decode(&object.bytes)?, object.meta.version)))
}

/// What `bucket` says of itself. A writer writes a bucket's metadata before any other object of it
/// ([`ensure_formatted`]), so an object listed beside none is another's or an older build's, unless
/// it is a formatting's that landed between the read and the listing: the metadata is read again
/// once the listing shows objects, so that one host formatting a bucket never makes another booting
/// beside it refuse the bucket as foreign (board 16149).
async fn found(bucket: &impl Bucket, ask: Ask) -> Result<Found, Error> {
    if let Some((metadata, version)) = stored(bucket, ask).await? {
        return Ok(Found::Stored(metadata, version));
    }
    // cladefs: BUGGIFY (board 16149): the listing made long after the read, as a slow network or a
    // paused process makes it, so that another host's formatting, and its first objects, land
    // between them.
    #[cfg(feature = "full")]
    if crate::buggify!(0.3) {
        crate::buggify::hold(FOUND_HOLD).await;
    }
    if ask.empty(bucket).await? {
        return Ok(Found::Empty);
    }
    if let Some((metadata, version)) = stored(bucket, ask).await? {
        return Ok(Found::Stored(metadata, version));
    }
    match ask.get(bucket, layout::IDENTITY).await? {
        Some(object) => {
            identity::parse(&object.bytes)?;
            Ok(Found::Unrecorded)
        }
        None => Err(Refusal::Foreign.into()),
    }
}

/// `bucket`'s metadata (`cladefsctl formats`), or what stands for that of a bucket an older build
/// formatted without any; `None` if it is empty.
pub async fn metadata(bucket: &impl Bucket) -> Result<Option<Metadata>, Error> {
    Ok(found(bucket, Ask::UntilAnswered).await?.metadata())
}

/// Reads the storage version `bucket` is at into its ratchet, writing nothing, for what only reads
/// it: whether this build still writes at that version is not asked, but one past this build's is
/// refused. Warns of what it may hold that this build doesn't read. Returns it, or `None` of an
/// empty bucket.
pub async fn load(bucket: &impl Bucket) -> Result<Option<u32>, Error> {
    load_as(bucket, Ask::UntilAnswered).await
}

/// [`load`], each request made once: for a bucket opened by its URL, perhaps one out of reach
/// (`host_cell::bucket_on`, board 15226).
pub async fn load_once(bucket: &impl Bucket) -> Result<Option<u32>, Error> {
    load_as(bucket, Ask::Once).await
}

async fn load_as(bucket: &impl Bucket, ask: Ask) -> Result<Option<u32>, Error> {
    let Some(metadata) = found(bucket, ask).await?.metadata() else { return Ok(None) };
    metadata.warn_of_unread();
    bucket.ratchet().raise(metadata.storage)?;
    Ok(Some(metadata.storage))
}

/// [`load`], for what is about to write to `bucket` (a collector's sweep, a shred, an update of
/// the registry): refuses, too, a bucket at a version this build doesn't write.
pub async fn load_for_writer(bucket: &impl Bucket) -> Result<Option<u32>, Error> {
    let loaded = load(bucket).await?;
    bucket.ratchet().check_writable()?;
    Ok(loaded)
}

/// Checks that this build writes `bucket`, opened before, at its storage version. A version only
/// rises, so a handle at one this build writes asks the bucket nothing. One below that, or not read
/// yet, is read, once, and the write goes by what it says: a bucket ratcheted since it was opened is
/// written with no restart.
pub async fn check_writable_or_reread(bucket: &impl Bucket) -> Result<(), Error> {
    let ratchet = bucket.ratchet();
    if ratchet.read().is_none_or(|storage| storage < OLDEST_WRITABLE_STORAGE)
        && let Some((metadata, _)) = stored(bucket, Ask::Once).await?
    {
        ratchet.raise(metadata.storage)?;
    }
    ratchet.check_writable()?;
    Ok(())
}

/// What [`ratchet`] found a bucket at, and left it at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ratcheted {
    /// The storage version it was at; of an empty bucket, the one it was to be formatted at.
    pub from: u32,
    /// The one it is at now.
    pub to: u32,
    /// Whether this wrote that, rather than finding it so.
    pub wrote: bool,
}

/// Moves `bucket` to the storage version `next` makes of the one it is at (`empty`, of an empty
/// one), by compare-and-swap from what other hosts and operators write meanwhile: every write of a
/// bucket's metadata is this. The version moved to joins those it may hold objects of in the same
/// write, so that it never holds objects of one they lack; `bucket`'s ratchet takes it in.
async fn update(
    bucket: &impl Bucket,
    empty: u32,
    next: impl Fn(u32) -> Result<u32, Error>,
) -> Result<Ratcheted, Error> {
    loop {
        let (metadata, version) = match found(bucket, Ask::UntilAnswered).await? {
            Found::Stored(metadata, version) => (metadata, Some(version)),
            unformatted => (unformatted.metadata().unwrap_or_else(|| Metadata::at(empty)), None),
        };
        let from = metadata.storage;
        let to = next(from)?;
        if version.is_some() && to == from {
            metadata.warn_of_unread();
            bucket.ratchet().raise(to)?;
            return Ok(Ratcheted { from, to, wrote: false });
        }
        let moved = metadata.moved_to(to);
        let bytes = moved.encode()?;
        let landed = match version {
            Some(version) => {
                let updated = bucket::update(bucket, layout::METADATA, bytes, &version).await?;
                matches!(updated, Updated::Updated(_))
            }
            None => {
                let created = bucket::create(bucket, layout::METADATA, bytes).await?;
                matches!(created, Created::Created(_))
            }
        };
        // Another host's write landed first if not: what it left is read anew.
        if landed {
            moved.warn_of_unread();
            bucket.ratchet().raise(to)?;
            return Ok(Ratcheted { from, to, wrote: true });
        }
    }
}

/// Formats `bucket` at this build's storage version if it is empty, before anything else is
/// written to it, and else checks that this build writes it at the version it is at, which it
/// returns: raising that is [`ratchet`]'s alone.
///
/// A host that wrote another object to an empty bucket first would make it one every other host
/// takes for foreign (board 16149).
pub async fn ensure_formatted(bucket: &impl Bucket) -> Result<u32, Error> {
    #[cfg(not(all(test, feature = "full")))]
    let empty = CURRENT_STORAGE;
    // This crate's own tests format a bucket at the version its hosts write (board 16382).
    #[cfg(all(test, feature = "full"))]
    let empty = crate::object_bucket::default_ratchet().storage();
    let formatted = update(bucket, empty, |storage| {
        check_writable_storage(storage)?;
        Ok(storage)
    });
    Ok(formatted.await?.to)
}

/// Raises `bucket` to `storage`: never lowers it, nor moves it to a version this build doesn't
/// write. Every host of the bucket must read `storage` by then: one of an older build refuses, from
/// here on, what is written to it.
pub async fn ratchet(bucket: &impl Bucket, storage: u32) -> Result<Ratcheted, Error> {
    let ratcheted = update(bucket, CURRENT_STORAGE, |from| {
        check_ratchet(from, storage)?;
        Ok(storage)
    });
    ratcheted.await
}

/// Asks a bucket for its storage version time after time, of its metadata's changes alone
/// (`If-None-Match`), so that a host follows a ratchet with no restart.
#[derive(Clone, Debug, Default)]
pub struct Poller {
    /// The version of its metadata's object last read.
    read: Option<Version>,
}

impl Poller {
    pub fn new() -> Self {
        Self::default()
    }

    /// The storage version `bucket` is at, if its metadata changed since it was last asked: for its
    /// caller to raise a ratchet to.
    pub async fn poll(&mut self, bucket: &impl Bucket) -> Result<Option<u32>, Error> {
        let changed = bucket::get_if_changed(bucket, layout::METADATA, self.read.as_ref()).await?;
        self.changed(changed)
    }

    /// [`Poller::poll`], the bucket asked once, so that one out of reach holds up none of the
    /// others a host polls (review 290 finding 1663).
    pub async fn poll_once(&mut self, bucket: &impl Bucket) -> Result<Option<u32>, Error> {
        let asked = match &self.read {
            Some(version) => (bucket.get_if_changed(layout::METADATA, version).await)
                .map(|changed| changed.map_or(IfChanged::Unchanged, IfChanged::Changed)),
            None => bucket.get(layout::METADATA).await.map(IfChanged::Changed),
        };
        match asked {
            Ok(changed) => self.changed(changed),
            Err(bucket::Error::NotFound) => self.changed(IfChanged::Missing),
            Err(err) => Err(failed(layout::METADATA, err)),
        }
    }

    fn changed(&mut self, changed: IfChanged) -> Result<Option<u32>, Error> {
        let IfChanged::Changed(object) = changed else { return Ok(None) };
        let metadata = Metadata::decode(&object.bytes)?;
        self.read = Some(object.meta.version);
        Ok(Some(metadata.storage))
    }
}

#[cfg(all(test, feature = "full"))]
mod tests {
    use super::*;
    use crate::object_bucket::ObjectBucket;
    use formats::GateError;
    use object_store::memory::InMemory;
    use std::collections::BTreeSet;
    use std::sync::Arc;

    fn memory() -> ObjectBucket {
        ObjectBucket::new(Arc::new(InMemory::new()), "")
    }

    fn block_on<T>(future: impl Future<Output = T>) -> T {
        futures::executor::block_on(future)
    }

    async fn held(bucket: &ObjectBucket) -> Metadata {
        stored(bucket, Ask::UntilAnswered).await.unwrap().unwrap().0
    }

    /// A bucket older builds left opens for readers, whatever storage versions it may hold objects
    /// of, and is written only once ratcheted, when none of them is lost, nor any field.
    #[test]
    fn a_bucket_of_older_storage_versions_is_read_then_ratcheted_then_written() {
        block_on(async {
            let store = Arc::new(InMemory::new());
            let open = || ObjectBucket::new(store.clone(), "");
            let bucket = open();
            let older = br#"{"format": 1, "storage": 9, "fxfs": 66, "storage_versions": [6, 9]}"#;
            bucket::create(&bucket, layout::METADATA, older.to_vec()).await.unwrap();
            let before = held(&bucket).await;
            assert_eq!(before.unread().collect::<Vec<_>>(), [6, 9]);
            assert_eq!(load_once(&bucket).await.unwrap(), Some(9));
            assert_eq!(load(&bucket).await.unwrap(), Some(9));
            assert_eq!(bucket.ratchet().storage(), 9);
            for refused in [
                load_for_writer(&bucket).await.map(drop),
                ensure_formatted(&bucket).await.map(drop),
                check_writable_or_reread(&bucket).await,
            ] {
                let Err(Error::Gates(GateError::BelowWriteFloor { gated: 9 })) = refused else {
                    panic!("{refused:?}");
                };
            }
            assert_eq!(held(&bucket).await, before, "none of them writes");

            let to = CURRENT_STORAGE;
            let ratcheted = Ratcheted { from: 9, to, wrote: true };
            // By another process, of a handle of its own.
            assert_eq!(ratchet(&open(), to).await.unwrap(), ratcheted);
            let after = held(&bucket).await;
            assert_eq!((after.storage, &after.unknown), (to, &before.unknown));
            assert_eq!(after.storage_versions, BTreeSet::from([6, 9, to]));
            assert_eq!(bucket.ratchet().storage(), 9);
            check_writable_or_reread(&bucket).await.unwrap();
            assert_eq!(bucket.ratchet().storage(), to, "with no reopening");
            assert_eq!(ensure_formatted(&bucket).await.unwrap(), to);
            let again = Ratcheted { from: to, to, wrote: false };
            assert_eq!(ratchet(&bucket, to).await.unwrap(), again);
        });
    }

    /// An empty bucket is formatted by a writer alone; one with an identity and no metadata is a
    /// build's from before it, and is ratcheted; one holding anything else is refused, untouched.
    #[test]
    fn a_bucket_with_no_metadata_is_formatted_unless_foreign() {
        block_on(async {
            let empty = memory();
            assert_eq!(load(&empty).await.unwrap(), None);
            assert_eq!(load_once(&empty).await.unwrap(), None);
            assert!(metadata(&empty).await.unwrap().is_none());
            let storage = ensure_formatted(&empty).await.unwrap();
            assert_eq!(held(&empty).await, Metadata::at(storage));

            let older = memory();
            let identity = identity::Identity { format: 39, number: identity::ROOT, id: 7 };
            let bytes = layout::encode(&identity);
            bucket::create(&older, layout::IDENTITY, bytes).await.unwrap();
            assert_eq!(load(&older).await.unwrap(), Some(UNRECORDED));
            assert!(matches!(
                ensure_formatted(&older).await,
                Err(Error::Gates(GateError::BelowWriteFloor { gated: UNRECORDED }))
            ));
            ratchet(&older, CURRENT_STORAGE).await.unwrap();
            // Kept for the hosts that open it later, which find its metadata there.
            assert_eq!(held(&older).await.unread().collect::<Vec<_>>(), [UNRECORDED]);

            let foreign = memory();
            bucket::create(&foreign, "photos/cat.jpg", b"cat".to_vec()).await.unwrap();
            for refused in [
                load(&foreign).await.map(drop),
                load_once(&foreign).await.map(drop),
                ensure_formatted(&foreign).await.map(drop),
                ratchet(&foreign, CURRENT_STORAGE).await.map(drop),
            ] {
                assert!(matches!(refused, Err(Error::Metadata(Refusal::Foreign))), "{refused:?}");
            }
            assert!(stored(&foreign, Ask::Once).await.unwrap().is_none());
        });
    }

    /// A bucket ratcheted past this build is refused, but for a look at its metadata, and never
    /// lowered.
    #[test]
    fn a_bucket_ahead_of_the_build_is_refused() {
        block_on(async {
            let bucket = memory();
            let ahead = Metadata::at(CURRENT_STORAGE + 1);
            bucket::create(&bucket, layout::METADATA, ahead.encode().unwrap()).await.unwrap();
            assert_eq!(metadata(&bucket).await.unwrap(), Some(ahead.clone()));
            for refused in [
                load(&bucket).await.map(drop),
                load_once(&bucket).await.map(drop),
                load_for_writer(&bucket).await.map(drop),
                ensure_formatted(&bucket).await.map(drop),
                ratchet(&bucket, CURRENT_STORAGE).await.map(drop),
            ] {
                let Err(Error::Gates(GateError::AheadOfBuild { .. })) = refused else {
                    panic!("{refused:?}");
                };
            }
            assert_eq!(held(&bucket).await, ahead);
        });
    }

    #[test]
    fn a_poller_tells_of_changes_alone() {
        block_on(async {
            let bucket = memory();
            let (mut poller, mut once) = (Poller::new(), Poller::new());
            assert_eq!(poller.poll(&bucket).await.unwrap(), None);
            assert_eq!(once.poll_once(&bucket).await.unwrap(), None);
            for storage in [CURRENT_STORAGE, CURRENT_STORAGE + 1] {
                let bytes = Metadata::at(storage).encode().unwrap();
                bucket
                    .put(layout::METADATA, bytes.into(), bucket::PutMode::Overwrite)
                    .await
                    .unwrap();
                assert_eq!(poller.poll(&bucket).await.unwrap(), Some(storage));
                assert_eq!(poller.poll(&bucket).await.unwrap(), None);
                assert_eq!(once.poll_once(&bucket).await.unwrap(), Some(storage));
                assert_eq!(once.poll_once(&bucket).await.unwrap(), None);
            }
        });
    }

    /// Metadata that fits, but wouldn't with another version added and indented, stays as it is:
    /// no host is left with one too large to read.
    #[test]
    fn an_update_past_the_limit_is_refused_unwritten() {
        block_on(async {
            let bucket = memory();
            let mut metadata = Metadata::at(1_000_000);
            metadata.storage_versions.extend((1_000_000..).take(7_000));
            metadata.storage = 0;
            metadata.storage_versions.insert(0);
            let compact = serde_json::to_vec(&metadata).unwrap();
            assert!(compact.len() <= crate::metadata::MAX_BYTES);
            bucket::create(&bucket, layout::METADATA, compact).await.unwrap();
            let refused = ratchet(&bucket, CURRENT_STORAGE).await;
            assert!(matches!(refused, Err(Error::Metadata(Refusal::TooLarge(_)))), "{refused:?}");
            assert_eq!(held(&bucket).await, metadata);
        });
    }

    /// Two reads of a bucket's metadata are under way as it is ratcheted: the one answered before
    /// is read last, and must lower nothing the other raised, or the handle's users write the older
    /// version into a bucket ratcheted past it (review 1464).
    #[test]
    fn an_old_answer_read_late_lowers_no_handle() {
        use crate::bucket::PutMode;
        use crate::testing::{Fault, SimBucket, ratchet_at};
        use std::task::{Context, Poll};

        // Opened below the floor, so that each write reads its metadata again.
        let sim = SimBucket::new().with_ratchet(ratchet_at(OLDEST_WRITABLE_STORAGE - 2));
        let gated = |storage| crate::Bytes::from(Metadata::at(storage).encode().unwrap());
        let put = |storage| sim.put(layout::METADATA, gated(storage), PutMode::Overwrite);
        sim.served(put(OLDEST_WRITABLE_STORAGE - 1)).0.unwrap();

        // Asked and answered below the floor, its answer not yet read.
        let mut context = Context::from_waker(futures::task::noop_waker_ref());
        let mut late = std::pin::pin!(check_writable_or_reread(&*sim));
        assert!(late.as_mut().poll(&mut context).is_pending());
        sim.complete(0, Fault::None);

        // The bucket is ratcheted, and a second read finds it so.
        sim.served(put(CURRENT_STORAGE)).0.unwrap();
        sim.served(check_writable_or_reread(&*sim)).0.unwrap();
        assert_eq!(sim.ratchet().storage(), CURRENT_STORAGE);

        // The first, read now, lowers nothing, and so refuses nothing.
        let Poll::Ready(late) = late.as_mut().poll(&mut context) else {
            panic!("its request was answered")
        };
        late.unwrap();
        assert_eq!(sim.ratchet().storage(), CURRENT_STORAGE);
    }
}
