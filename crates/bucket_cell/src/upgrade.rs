// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The converter of a bucket from the storage version before this build's
//! (`cladefsctl sweep-storage`): the one place that reads it (the user, 2026-12-24, hotbed question
//! 744). It is run once a bucket, with every host and collector of the bucket stopped.
//!
//! Between bucket layouts 45 and 46 only a cell's record changed: it names a local directory, and
//! no pending hand-over ([`Record45`]). Every other object is the same but for the version it says.
//! So each is stamped with the new one, and read back by the reader every host has, before it is
//! written; a framed one, whose footer says its version, keeps its data's bytes as they are.
//!
//! - **It writes nothing until it knows that it can write everything** ([`Report::blocked`]): it has
//!   converted every object once, whole, to throw away, by the code that then writes them. So it
//!   reads the bucket twice. Once it has written, no host of the build before opens the bucket, to
//!   put right what it lacks.
//!   What only that build's hosts can end is a cell whose data is on a host and not in the bucket,
//!   or being handed over: each is promoted, deleted, or uploaded by a drain.
//! - **It can be stopped and run again.** What it converted it finds converted. The bucket says it
//!   is at the new version ([`layout::METADATA`]) only once a listing after finds nothing of the old
//!   one, and until then no host of either build opens it as whole: this build's refuses its
//!   metadata, the build's before its records.
//! - **A framed object keeps the key it is under**, which its footer is authenticated with too: its
//!   cell's, or, of a cell or a tenant shredded, what the forks that read it inherited. One whose key
//!   none holds any more is the collector's to delete first.

use crate::bucket::{self, Bucket, Meta, Updated, Version};
use crate::identity::{self, Identity, Registry};
use crate::keys::{CachingKms, CellKeys, RingView};
use crate::layout::{self, CellId, EpochState, Head, Joined, Kind, Mirror, Record};
use crate::layout::{Reference, Retired, WalPeer};
use crate::metadata::Metadata;
use crate::objectid::BlockTaker;
use crate::passed::CollectorLease;
use crate::{Error, checkpoint, evidence, object};
use extent_frame::{KeyId, Keys, Secret};
use formats::gates::{CONVERTED_STORAGE, CURRENT_STORAGE};
use futures::stream::{self, StreamExt as _, TryStreamExt as _};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

/// The bucket layout of [`CONVERTED_STORAGE`].
const FROM: formats::Format = formats::Format::new("bucket layout", 45, 45);

const _: () = assert!(
    CONVERTED_STORAGE + 1 == CURRENT_STORAGE && FROM.current + 1 == layout::FORMAT.current,
    "the storage version or the bucket layout changed: convert from the one before, or delete this"
);

/// How [`convert`] goes over a bucket.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Says what it would do, or what blocks it, writing nothing.
    pub dry_run: bool,
    /// How many objects it converts at once: at least 1.
    pub at_once: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self { dry_run: false, at_once: 16 }
    }
}

/// An object it did not convert, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Left {
    pub key: String,
    pub why: String,
}

/// What [`convert`] did, or in a dry run would.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    /// The objects converted, by their kind.
    pub converted: BTreeMap<&'static str, u64>,
    /// Those converted before, by a run that was stopped.
    pub already: u64,
    /// The cells and objects it converts no bucket with. If any, it wrote nothing.
    pub blocked: Vec<Left>,
    /// The objects it could not convert, though nothing blocked it.
    pub failed: Vec<Left>,
    /// The keys that are none of cladefs's, left as they are.
    pub unknown: Vec<String>,
    /// Whether the bucket is at this build's storage version now.
    pub done: bool,
}

/// A cell's record at bucket layout 45: of a pending hand-over, its JSON, which this only tells
/// from none.
#[derive(Deserialize)]
#[cfg_attr(any(test, feature = "testing"), derive(Serialize))]
struct Record45 {
    format: u32,
    owner: u64,
    made: crate::record::Made,
    kind: Option<crate::cell::Kind>,
    keks: Vec<crate::keys::Kek>,
    shredded: bool,
    deks: Vec<crate::keys::Dek>,
    inherited: Vec<crate::keys::InheritedDek>,
    epoch: u64,
    holder: u64,
    token: u64,
    swaps: u64,
    promoting: Option<u64>,
    opened: Option<u64>,
    level: Option<layout::Fsync>,
    transfer: Option<String>,
    ephemeral_owner: Option<u64>,
    wal_peer: Option<WalPeer>,
}

impl Record45 {
    /// Why its cell can't be converted, if it can't: some of it is not in the bucket.
    fn blocked(&self) -> Option<&'static str> {
        if self.epoch == Head::FINAL {
            None
        } else if self.transfer.is_some() {
            Some("it is being handed over: let the hosts of the build before finish or abort that")
        } else if self.ephemeral_owner.is_some() {
            Some("it is ephemeral, on its host alone: promote or delete it with the build before")
        } else if self.promoting.is_some() {
            Some("it is being promoted: finish that, or delete it, with the build before")
        } else if self.wal_peer.is_some() {
            Some(
                "its last commits may be with its backup peer alone: drain its host with the build \
                 before, which uploads them",
            )
        } else {
            None
        }
    }

    /// It at this build's layout. No directory of a host's is named by it yet: whoever takes the
    /// cell next makes one.
    fn converted(self) -> Record {
        Record {
            format: layout::FORMAT.current,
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
            level: self.level,
            copy: None,
            ephemeral_owner: self.ephemeral_owner,
            wal_peer: self.wal_peer,
        }
    }
}

/// The layout version `bytes` say first.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn version(bytes: &[u8]) -> Result<u32, Error> {
    let (version, _) =
        bytes.split_first_chunk::<4>().ok_or_else(|| Error::Corrupt("no version".into()))?;
    Ok(u32::from_le_bytes(*version))
}

/// Whether what says `version` first is to be converted, or is already: an error if of neither
/// layout.
fn is_old(version: u32) -> Result<bool, Error> {
    match version {
        version if version == FROM.current => Ok(true),
        version if version == layout::FORMAT.current => Ok(false),
        version => Err(Error::BucketFormat(version)),
    }
}

/// `bytes`, which say a layout version first, saying `format`.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
fn stamped(bytes: &[u8], format: u32) -> Result<Vec<u8>, Error> {
    let (_, rest) =
        bytes.split_first_chunk::<4>().ok_or_else(|| Error::Corrupt("no version".into()))?;
    Ok([&format.to_le_bytes()[..], rest].concat())
}

/// Reads `bytes`, an object at `key` that isn't framed, as every host does.
fn read_plain(key: &str, bytes: &[u8]) -> Result<(), Error> {
    match layout::kind(key) {
        Kind::Identity => identity::parse(bytes).map(drop),
        Kind::Buckets => identity::parse_registry(bytes).map(drop),
        Kind::ObjectIds { .. } => BlockTaker::decode(bytes).map(drop),
        Kind::Head { cell } => Record::decode(cell, bytes).map(drop),
        Kind::State { cell, epoch, n } => EpochState::decode(cell, epoch, n, bytes).map(drop),
        Kind::CollectorLease { cell } => CollectorLease::decode(cell, bytes).map(drop),
        Kind::Reference { .. } | Kind::Pin { .. } | Kind::ReaderPin { .. } | Kind::Hold { .. } => {
            Reference::decode(bytes).map(drop)
        }
        Kind::Retired { .. } => Retired::decode(bytes).map(drop),
        Kind::Mirror { .. } => Mirror::decode(bytes).map(drop),
        kind => Err(Error::Corrupt(format!("{key}: no plain object, a {}", kind.name()))),
    }
}

/// `bytes`, the framed object at `key`, of the version `from`, at the version `to` under the key it
/// is under now, which `keys` holds.
fn reframed(
    key: &str,
    bytes: &[u8],
    keys: &impl Keys,
    from: formats::Format,
    to: u32,
) -> Result<Vec<u8>, Error> {
    if let Kind::Checkpoint { .. } = layout::kind(key) {
        // Its version is in its table's appendix too, which is of its data: encoded again.
        let (state, id) = checkpoint::decode_of(bytes, keys, from)?;
        let dek = keys.dek(id).ok_or_else(|| Error::Corrupt(format!("{key}: no key {id:?}")))?;
        return Ok(checkpoint::encode_kept_as(&state, (dek, id), to).0);
    }
    let footer = stamped(extent_frame::footer(bytes, keys)?, to)?;
    Ok(extent_frame::restamp(bytes, &footer, keys)?)
}

/// Converts `bytes`, the framed object at `key`, whose key `keys` holds, reading it back as every
/// host does.
fn converted_frame(key: &str, bytes: &[u8], keys: &impl Keys) -> Result<Vec<u8>, Error> {
    let converted = reframed(key, bytes, keys, FROM, layout::FORMAT.current)?;
    let kind = layout::kind(key);
    if let Kind::Checkpoint { .. } = kind {
        let same = checkpoint::decode_under_with_key(&converted, keys)?
            == checkpoint::decode_of(bytes, keys, FROM)?;
        return match same {
            true => Ok(converted),
            false => Err(Error::Corrupt(format!("{key}: another state once converted"))),
        };
    }
    let footer = extent_frame::footer(&converted, keys)?;
    match kind {
        Kind::Segment { .. } => layout::decode_segment_footer(footer).map(drop)?,
        Kind::Extent { .. } => layout::decode_own_extent_footer(footer).map(drop)?,
        Kind::Evidence { .. } => evidence::Footer::decode(footer).map(drop)?,
        kind => return Err(Error::Corrupt(format!("{key}: no framed object, a {}", kind.name()))),
    }
    Ok(converted)
}

/// Whether [`convert`] converts an object, and how.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Form {
    /// Its version first, then what it says.
    Plain,
    /// Framed, its footer saying its version.
    Framed,
    /// Of a family of its own, whose version did not change.
    Same,
    Unknown,
}

fn form(key: &str) -> Form {
    if key == layout::METADATA
        || key == layout::EVENTS
        || bucket::probe(key)
        || key.starts_with(layout::LOST_WAL_VOLUMES)
    {
        return Form::Same;
    }
    match layout::kind(key) {
        Kind::Identity
        | Kind::Buckets
        | Kind::ObjectIds { .. }
        | Kind::Head { .. }
        | Kind::State { .. }
        | Kind::CollectorLease { .. }
        | Kind::Reference { .. }
        | Kind::Retired { .. }
        | Kind::Pin { .. }
        | Kind::ReaderPin { .. }
        | Kind::Hold { .. }
        | Kind::Mirror { .. } => Form::Plain,
        Kind::Segment { .. }
        | Kind::Extent { .. }
        | Kind::Checkpoint { .. }
        | Kind::Evidence { .. } => Form::Framed,
        Kind::Kek { .. } | Kind::Decommissioned { .. } => Form::Same,
        Kind::Unknown => Form::Unknown,
    }
}

/// What became of an object.
enum Outcome {
    Converted,
    Already,
    /// Deleted since it was listed.
    Gone,
}

/// Writes `bytes` over the object at `key`, unless it changed since it was read, at `version`:
/// something else writes to the bucket then.
async fn write(
    bucket: &impl Bucket,
    key: &str,
    bytes: Vec<u8>,
    version: &Version,
) -> Result<Outcome, Error> {
    match bucket::update(bucket, key, bytes, version).await? {
        Updated::Updated(_) => Ok(Outcome::Converted),
        Updated::Changed => {
            Err(Error::Read(format!("{key}: written meanwhile: is every host stopped?")))
        }
    }
}

/// Converts the object at `key`, which isn't framed; or, not to be written, sees that it can be.
async fn convert_plain(bucket: &impl Bucket, key: &str, written: bool) -> Result<Outcome, Error> {
    let Some(object) = bucket::get(bucket, key).await? else { return Ok(Outcome::Gone) };
    if !is_old(version(&object.bytes)?)? {
        read_plain(key, &object.bytes)?;
        return Ok(Outcome::Already);
    }
    let converted = match layout::kind(key) {
        Kind::Head { .. } => {
            let record = layout::decode::<Record45>(&object.bytes)?.converted();
            record.encode_for_storage(CURRENT_STORAGE)?.1
        }
        _ => stamped(&object.bytes, layout::FORMAT.current)?,
    };
    read_plain(key, &converted)?;
    match written {
        true => write(bucket, key, converted, &object.meta.version).await,
        false => Ok(Outcome::Converted),
    }
}

/// What a framed object is found to be by its tail.
enum Framed {
    /// To be converted, under the key it names.
    Old(KeyId),
    Already,
    Gone,
}

async fn framed(bucket: &impl Bucket, key: &str) -> Result<Framed, Error> {
    let Some(tail) = object::tail(bucket, key).await? else { return Ok(Framed::Gone) };
    Ok(match is_old(version(tail.footer())?)? {
        true => Framed::Old(tail.parts.frame.encryption.keyed().0),
        false => Framed::Already,
    })
}

/// Converts the framed object at `key`, found [`Framed::Old`], of a cell whose keys `keys` are; or,
/// not to be written, sees that it can be.
async fn convert_framed(
    bucket: &impl Bucket,
    key: &str,
    keys: &Held,
    written: bool,
) -> Result<Outcome, Error> {
    let Some(object) = bucket::get(bucket, key).await? else { return Ok(Outcome::Gone) };
    let converted = converted_frame(key, &object.bytes, keys)?;
    match written {
        true => write(bucket, key, converted, &object.meta.version).await,
        false => Ok(Outcome::Converted),
    }
}

/// The records of a bucket's cells, and those that keep it from being converted.
async fn records(
    bucket: &impl Bucket,
    listed: &[Meta],
    options: Options,
) -> Result<(HashMap<CellId, Record>, Vec<Left>), Error> {
    let heads = listed.iter().filter_map(|meta| match layout::kind(&meta.key) {
        Kind::Head { cell } => Some((cell, meta.key.as_str())),
        _ => None,
    });
    let read: Vec<Option<(CellId, Result<Record, Left>)>> = stream::iter(heads)
        .map(|(cell, key)| async move {
            let Some(object) = bucket::get(bucket, key).await? else { return Ok(None) };
            let left = |why: String| Left { key: key.to_owned(), why };
            let read = || -> Result<Result<Record, Left>, Error> {
                if !is_old(version(&object.bytes)?)? {
                    return Ok(Ok(Record::decode(cell, &object.bytes)?));
                }
                let record: Record45 = layout::decode(&object.bytes)?;
                FROM.check(record.format).map_err(|_| Error::BucketFormat(record.format))?;
                Ok(match record.blocked() {
                    Some(why) => Err(left(why.to_owned())),
                    None => Ok(record.converted()),
                })
            };
            let record = read().unwrap_or_else(|err| Err(left(err.to_string())));
            Ok::<_, Error>(Some((cell, record)))
        })
        .buffer_unordered(options.at_once.max(1))
        .try_collect()
        .await?;
    let (mut records, mut blocked) = (HashMap::new(), Vec::new());
    for (cell, record) in read.into_iter().flatten() {
        match record {
            Ok(record) => drop(records.insert(cell, record)),
            Err(left) => blocked.push(left),
        }
    }
    blocked.sort_by(|a, b| a.key.cmp(&b.key));
    Ok((records, blocked))
}

/// The keys of one cell's objects, as each record that has some gave them.
#[derive(Default)]
struct Held {
    keys: Vec<RingView>,
    /// Why a record's could not be unwrapped, if any's could not.
    failed: Option<Error>,
}

impl Keys for Held {
    fn dek(&self, id: KeyId) -> Option<&Secret> {
        self.keys.iter().find_map(|keys| keys.dek(id))
    }

    fn encrypted(&self) -> bool {
        true
    }
}

/// The generations of `cell`'s keys that `record`, `holder`'s, has: its own, or inherited.
fn generations(cell: CellId, holder: CellId, record: &Record) -> BTreeSet<u32> {
    let own = record.deks.iter().filter(|_| holder == cell).map(|dek| dek.generation);
    let inherited = record.inherited.iter().filter(|inherited| inherited.cell == cell);
    own.chain(inherited.map(|inherited| inherited.dek.generation)).collect()
}

/// The keys of `cell`'s objects: by its own record; and what that doesn't give, the cell or its
/// tenant being shredded, by those of `heirs`, its forks, that inherited it.
async fn held(
    bucket: &impl Bucket,
    kms: &Arc<CachingKms>,
    records: &HashMap<CellId, Record>,
    heirs: &[CellId],
    cell: CellId,
) -> Held {
    let of = async |holder: CellId, record: &Record| {
        let Joined::Head(head) = Head::joined(holder, record.clone(), None)? else {
            return Err(Error::Corrupt(format!("{holder}: a record behind no state")));
        };
        let keys = CellKeys::of(holder, &head, kms.clone());
        Ok(crate::keys::ring(bucket, &keys, holder, &head, false).await?.of(cell.id))
    };
    let (mut held, mut had) = (Held::default(), BTreeSet::new());
    for holder in std::iter::once(&cell).chain(heirs) {
        let Some(record) = records.get(holder).filter(|record| !record.shredded) else { continue };
        let more = generations(cell, *holder, record);
        if more.is_subset(&had) {
            continue;
        }
        match of(*holder, record).await {
            Ok(keys) => {
                held.keys.push(keys);
                had.extend(more);
            }
            // Another may have the same: one that none gives is missed by the object it is of.
            Err(err) => held.failed = Some(err),
        }
    }
    held
}

/// The cells that inherited keys of each.
fn heirs(records: &HashMap<CellId, Record>) -> HashMap<CellId, Vec<CellId>> {
    let mut heirs: HashMap<CellId, Vec<CellId>> = HashMap::new();
    for (&holder, record) in records {
        let of: BTreeSet<CellId> =
            record.inherited.iter().map(|inherited| inherited.cell).collect();
        for cell in of {
            heirs.entry(cell).or_default().push(holder);
        }
    }
    heirs
}

/// The framed objects of a cell still to be converted, and its keys.
struct Reframing<'a> {
    objects: Vec<(&'a str, KeyId)>,
    keys: Held,
}

/// The framed objects of `listed` still to be converted, by cell, each with the keys of its own:
/// none is written yet. Counts the others in `report`, and says there what blocks these.
async fn reframing<'a>(
    bucket: &impl Bucket,
    kms: impl AsyncFnOnce() -> Result<Arc<CachingKms>, Error>,
    listed: &'a [Meta],
    records: &HashMap<CellId, Record>,
    options: Options,
    report: &mut Report,
) -> Result<BTreeMap<CellId, Reframing<'a>>, Error> {
    let at_once = options.at_once.max(1);
    let of_cells = listed.iter().map(|meta| meta.key.as_str());
    let mut looking = stream::iter(of_cells.filter(|key| form(key) == Form::Framed))
        .map(|key| async move { (key, framed(bucket, key).await) })
        .buffer_unordered(at_once);
    let mut old: BTreeMap<CellId, Vec<(&str, KeyId)>> = BTreeMap::new();
    while let Some((key, found)) = looking.next().await {
        let outcome = match (found, layout::owner(key)) {
            (Ok(Framed::Old(id)), Some(cell)) => {
                old.entry(cell).or_default().push((key, id));
                continue;
            }
            (Ok(Framed::Old(_)), None) => Err(Error::Corrupt("of no cell".into())),
            (Ok(Framed::Already), _) => Ok(Outcome::Already),
            (Ok(Framed::Gone), _) => Ok(Outcome::Gone),
            (Err(err), _) => Err(err),
        };
        count(report, key, outcome);
    }
    drop(looking);
    // Blocked already, by what may be the KMS's to read.
    if old.is_empty() || !report.failed.is_empty() {
        return Ok(BTreeMap::new());
    }

    let (kms, heirs) = (&kms().await?, &heirs(records));
    let found: BTreeMap<CellId, Reframing<'a>> = stream::iter(old)
        .map(|(cell, objects)| async move {
            let heirs = heirs.get(&cell).map_or(&[][..], Vec::as_slice);
            (cell, Reframing { objects, keys: held(bucket, kms, records, heirs, cell).await })
        })
        .buffer_unordered(at_once)
        .collect()
        .await;
    for (cell, Reframing { objects, keys }) in &found {
        let mut lacking = objects.iter().filter(|(_, id)| keys.dek(*id).is_none()).peekable();
        match &keys.failed {
            Some(err) if lacking.peek().is_some() => report.blocked.push(Left {
                key: layout::head(*cell),
                why: format!(
                    "the keys of its objects can't be had: {err}. If its tenant was shredded, have \
                     the collector of the build before delete them"
                ),
            }),
            _ => report.blocked.extend(lacking.map(|&(key, _)| Left {
                key: key.to_owned(),
                why: format!(
                    "no cell has its key any more, {cell} being shredded or gone: have the \
                     collector of the build before delete it"
                ),
            })),
        }
    }
    Ok(found)
}

/// Counts `outcome`, that of `key`'s conversion, in `report`.
fn count(report: &mut Report, key: &str, outcome: Result<Outcome, Error>) {
    match outcome {
        Ok(Outcome::Converted) => {
            *report.converted.entry(layout::kind(key).name()).or_default() += 1;
        }
        Ok(Outcome::Already) => report.already += 1,
        Ok(Outcome::Gone) => {}
        Err(err) => report.failed.push(Left { key: key.to_owned(), why: err.to_string() }),
    }
}

/// Converts `keys`, plain objects, if they are to be `written`, counting each.
async fn convert_all_plain(
    bucket: &impl Bucket,
    keys: impl IntoIterator<Item = &str>,
    written: bool,
    options: Options,
    report: &mut Report,
) {
    let mut converting = stream::iter(keys)
        .map(|key| async move { (key, convert_plain(bucket, key, written).await) })
        .buffer_unordered(options.at_once.max(1));
    while let Some((key, outcome)) = converting.next().await {
        count(report, key, outcome);
    }
}

/// Converts the framed objects of `cells`, if they are to be `written`, counting each.
async fn convert_all_framed(
    bucket: &impl Bucket,
    cells: &BTreeMap<CellId, Reframing<'_>>,
    written: bool,
    options: Options,
    report: &mut Report,
) {
    let objects = cells.values().flat_map(|of| of.objects.iter().map(|&(key, _)| (key, &of.keys)));
    let mut converting = stream::iter(objects)
        .map(|(key, keys)| async move { (key, convert_framed(bucket, key, keys, written).await) })
        .buffer_unordered(options.at_once.max(1));
    while let Some((key, outcome)) = converting.next().await {
        count(report, key, outcome);
    }
}

/// What a bucket's identity and its registry of buckets say, of either layout: which KMS wraps its
/// cells' keys.
pub struct Named {
    pub identity: Option<Identity>,
    pub registry: Option<Registry>,
}

async fn named(bucket: &impl Bucket) -> Result<Named, Error> {
    let read = async |key: &str| {
        let Some(object) = bucket::get(bucket, key).await? else { return Ok(None) };
        is_old(version(&object.bytes)?)?;
        stamped(&object.bytes, layout::FORMAT.current).map(Some)
    };
    let identity = read(layout::IDENTITY).await?.map(|bytes| identity::parse(&bytes));
    let registry = read(layout::BUCKETS).await?.map(|bytes| identity::parse_registry(&bytes));
    Ok(Named { identity: identity.transpose()?, registry: registry.transpose()? })
}

/// Converts `bucket` from [`CONVERTED_STORAGE`] to this build's storage version, its cells' keys
/// unwrapped by `kms`, asked for if it has any to unwrap, before anything is written: what the
/// bucket says of it, the KMS can't read there yet. See the module docs. A bucket at this build's
/// version is left as it is; one at any other is refused.
pub async fn convert(
    bucket: &impl Bucket,
    kms: impl AsyncFnOnce(Named) -> Result<Arc<CachingKms>, Error>,
    options: Options,
) -> Result<Report, Error> {
    let mut report = Report::default();
    let Some(object) = bucket::get(bucket, layout::METADATA).await? else {
        return Err(Error::Read(format!("no {}: no bucket this converts", layout::METADATA)));
    };
    let metadata = Metadata::decode(&object.bytes)?;
    if metadata.storage == CURRENT_STORAGE {
        report.done = true;
        return Ok(report);
    }
    if metadata.storage != CONVERTED_STORAGE {
        formats::gates::check_readable_storage(metadata.storage)?;
    }

    let listed = bucket::list(bucket, "").await?;
    let (records, blocked) = records(bucket, &listed, options).await?;
    if !blocked.is_empty() {
        return Ok(Report { blocked, ..report });
    }

    let of = |wanted: Form| {
        listed.iter().map(|meta| meta.key.as_str()).filter(move |key| form(key) == wanted)
    };
    // Everything is converted once, to throw away, before anything is written.
    let mut would = Report { unknown: of(Form::Unknown).map(str::to_owned).collect(), ..report };
    convert_all_plain(bucket, of(Form::Plain), false, options, &mut would).await;
    let kms = async || kms(named(bucket).await?).await;
    let framed = reframing(bucket, kms, &listed, &records, options, &mut would).await?;
    if would.blocked.is_empty() {
        convert_all_framed(bucket, &framed, false, options, &mut would).await;
    }
    let mut blocked = std::mem::take(&mut would.blocked);
    blocked.append(&mut would.failed);
    if !blocked.is_empty() {
        blocked.sort_by(|a, b| a.key.cmp(&b.key));
        return Ok(Report { blocked, ..Report::default() });
    }
    if options.dry_run {
        return Ok(would);
    }
    let mut report = Report { unknown: would.unknown, ..Report::default() };

    // The records first: a host of the build before still running, which reads none of them from
    // here on, has nothing it writes counted.
    let is_head = |key: &&str| matches!(layout::kind(key), Kind::Head { .. });
    convert_all_plain(bucket, of(Form::Plain).filter(is_head), true, options, &mut report).await;
    let others = of(Form::Plain).filter(|key| !is_head(key));
    convert_all_plain(bucket, others, true, options, &mut report).await;
    let old: usize = framed.values().map(|of| of.objects.len()).sum();
    report.already += of(Form::Framed).count().saturating_sub(old) as u64;
    convert_all_framed(bucket, &framed, true, options, &mut report).await;
    report.failed.sort_by(|a, b| a.key.cmp(&b.key));
    if !report.failed.is_empty() {
        return Ok(report);
    }

    // Nothing was written since but what this wrote, or the bucket is not all converted.
    let before: BTreeSet<&str> = listed.iter().map(|meta| meta.key.as_str()).collect();
    for meta in bucket::list(bucket, "").await? {
        if !before.contains(meta.key.as_str()) && form(&meta.key) != Form::Same {
            let why = "written while the bucket was converted: is every host stopped?".to_owned();
            report.failed.push(Left { key: meta.key, why });
        }
    }
    if !report.failed.is_empty() {
        return Ok(report);
    }
    // At this build's version, holding objects of no other: each was read as this build reads it.
    let converted = Metadata {
        storage: CURRENT_STORAGE,
        storage_versions: [CURRENT_STORAGE].into(),
        ..metadata
    };
    write(bucket, layout::METADATA, converted.encode()?, &object.meta.version).await?;
    report.done = true;
    Ok(report)
}

/// What makes a bucket of this build's one of the build's before it, for tests of its converter.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use super::*;

    /// Turns `bucket` back into one at [`CONVERTED_STORAGE`], as the build before wrote it.
    pub async fn turn_back(bucket: &impl Bucket, kms: &Arc<CachingKms>) {
        let listed = bucket::list(bucket, "").await.unwrap();
        let (records, blocked) = records(bucket, &listed, Options::default()).await.unwrap();
        assert_eq!(blocked, [], "a bucket of this build's");
        let heirs = heirs(&records);
        let mut older = Vec::new();
        for Meta { key, .. } in listed {
            let object = bucket::get(bucket, &key).await.unwrap().unwrap();
            let bytes = match (form(&key), layout::kind(&key)) {
                (Form::Plain, Kind::Head { cell }) => {
                    layout::encode(&Record45::of(records[&cell].clone()))
                }
                (Form::Plain, _) => stamped(&object.bytes, FROM.current).unwrap(),
                (Form::Framed, _) => {
                    let owner = layout::owner(&key).unwrap();
                    let heirs = heirs.get(&owner).map_or(&[][..], Vec::as_slice);
                    let keys = held(bucket, kms, &records, heirs, owner).await;
                    reframed(&key, &object.bytes, &keys, layout::FORMAT, FROM.current).unwrap()
                }
                _ if key == layout::METADATA => Metadata::at(CONVERTED_STORAGE).encode().unwrap(),
                _ => continue,
            };
            older.push((key, bytes));
        }
        // Once all are read, which each reads others to do.
        for (key, bytes) in older {
            bucket.put(&key, bytes.into(), bucket::PutMode::Overwrite).await.unwrap();
        }
    }

    impl Record45 {
        pub(super) fn of(record: Record) -> Self {
            Self {
                format: FROM.current,
                owner: record.owner,
                made: record.made,
                kind: record.kind,
                keks: record.keks,
                shredded: record.shredded,
                deks: record.deks,
                inherited: record.inherited,
                epoch: record.epoch,
                holder: record.holder,
                token: record.token,
                swaps: record.swaps,
                promoting: record.promoting,
                opened: record.opened,
                level: record.level,
                transfer: None,
                ephemeral_owner: record.ephemeral_owner,
                wal_peer: record.wal_peer,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::{self, Dek, FIRST, Kek};
    use crate::object_bucket::ObjectBucket;
    use crate::recovery::State;
    use crate::samples::CELL;

    macro_rules! head45 {
        ($($name:literal),*) => {
            [$(($name, &include_bytes!(concat!("../testdata/layout-45/head-", $name, ".bin"))[..])),*]
        };
    }

    /// The heads the build before froze as its golden cases, each in a bucket of its own: those of
    /// cells whole in the bucket are converted, read by this build and otherwise as they were; the
    /// rest stop the conversion, their bucket untouched.
    #[tokio::test]
    async fn each_head_of_the_build_before_is_converted_or_stops_it() {
        let heads = head45![
            "root",
            "forking",
            "shredded",
            "promoting",
            "peered",
            "transfer",
            "transfer-accepted",
            "ephemeral",
            "ephemeral-transfer"
        ];
        for (name, bytes) in heads {
            let bucket = ObjectBucket::new(Arc::new(object_store::memory::InMemory::new()), "");
            let metadata = Metadata::at(CONVERTED_STORAGE).encode().unwrap();
            bucket::create(&bucket, layout::METADATA, metadata).await.unwrap();
            bucket::create(&bucket, &layout::head(CELL), bytes.to_vec()).await.unwrap();
            let before: Record45 = layout::decode(bytes).unwrap();
            let kms = async |_| panic!("{name}: no keys are needed");
            let dry = Options { dry_run: true, ..Options::default() };
            let would = convert(&bucket, kms, dry).await.unwrap();
            assert!(!would.done, "{name}");
            let report = convert(&bucket, kms, Options::default()).await.unwrap();
            assert_eq!((&report.converted, &report.blocked), (&would.converted, &would.blocked));
            let after = bucket::get(&bucket, &layout::head(CELL)).await.unwrap().unwrap().bytes;
            if matches!(name, "root" | "forking" | "shredded") {
                assert!(report.done, "{name}: {report:?}");
                let record = Record::decode(CELL, &after).unwrap();
                assert_eq!(layout::encode(&Record45::of(record)), bytes, "{name}");
                assert_eq!(crate::gates::load(&bucket).await.unwrap(), Some(CURRENT_STORAGE));
            } else {
                assert!(before.blocked().is_some() && !report.done, "{name}: {report:?}");
                assert_eq!(report.blocked.len(), 1, "{name}");
                assert_eq!(after, bytes, "{name}");
                assert!(crate::gates::load(&bucket).await.is_err(), "{name}: opened unconverted");
            }
        }
    }

    /// What `bucket` holds.
    async fn stored(bucket: &ObjectBucket) -> BTreeMap<String, Vec<u8>> {
        let mut stored = BTreeMap::new();
        for Meta { key, .. } in bucket::list(bucket, "").await.unwrap() {
            let object = bucket::get(bucket, &key).await.unwrap().unwrap();
            stored.insert(key, object.bytes.to_vec());
        }
        stored
    }

    /// What forks read of a cell shredded since, itself or with its tenant, goes on under the key it
    /// was written with, by which each fork that inherited that generation reads it, no fork
    /// holding them all. An object whose key no fork has any more, or that can't be read, stops the
    /// conversion before it writes anything, as a dry run says: it is never left half done.
    #[tokio::test]
    async fn shredded_cells_objects_keep_their_keys_or_stop_it() {
        for with_tenant in [false, true] {
            shredded_cells_objects(with_tenant).await;
        }
    }

    async fn shredded_cells_objects(with_tenant: bool) {
        let bucket = ObjectBucket::new(Arc::new(object_store::memory::InMemory::new()), "");
        let master = Arc::new(extent_keys::testing::MemoryKms::new());
        let kms = CachingKms::new(master.clone());
        let dek = |generation: u8| Secret::from_bytes(&[generation; 32]);
        let deks: BTreeMap<u32, Secret> = [1, 2].map(|n| (u32::from(n), dek(n))).into();
        let id = |generation| KeyId { cell: CELL.id, generation };
        // Each fork, of another tenant, inherited one of them.
        let fork = |generation: u32| CellId {
            tenant: CELL.tenant + 1,
            id: CELL.id + u64::from(generation),
        };
        for (&generation, dek) in &deks {
            let (kek, wrapped) = kms.new_kek(fork(generation)).await.unwrap();
            let inherited =
                keys::wrap_inherited((&kek, FIRST), fork(generation), CELL, generation, dek);
            let own: Dek =
                keys::wrap_dek((&kek, FIRST), fork(generation), FIRST, &Secret::random());
            let head = Head {
                keks: vec![Kek { generation: FIRST, wrapped }],
                deks: vec![own],
                inherited: vec![inherited],
                ..Head::default()
            };
            let record = Record::of(&head).encode().unwrap();
            bucket::create(&bucket, &layout::head(fork(generation)), record).await.unwrap();
        }
        let shredded = if with_tenant {
            // Its record doesn't say so: its tenant's KEK alone goes.
            let (kek, wrapped) = kms.new_kek(CELL).await.unwrap();
            let own = |(&generation, dek)| keys::wrap_dek((&kek, FIRST), CELL, generation, dek);
            Head {
                keks: vec![Kek { generation: FIRST, wrapped }],
                deks: deks.iter().map(own).collect(),
                ..Head::default()
            }
        } else {
            Head { shredded: true, epoch: Head::FINAL, ..Head::default() }
        };
        let shredded = Record::of(&shredded).encode().unwrap();
        bucket::create(&bucket, &layout::head(CELL), shredded).await.unwrap();
        let metadata = Metadata::at(CURRENT_STORAGE).encode().unwrap();
        bucket::create(&bucket, layout::METADATA, metadata).await.unwrap();
        let state = State::new(CELL);
        let mut objects = Vec::new();
        for (&generation, dek) in &deks {
            let segment = u64::from(generation);
            let contents = layout::Contents::default();
            let footer = layout::Footer { cell: CELL, segment, epoch: 1, contents };
            let footer = layout::encode_segment_footer(&footer);
            let framed = extent_frame::framed(b"data", &footer, (dek, id(generation)));
            let checkpoint = checkpoint::encode(&state, (dek, id(generation)));
            objects.push((generation, layout::segment(CELL, segment, 1), framed));
            objects.push((generation, layout::checkpoint(CELL, segment, 1), checkpoint));
        }
        for (_, key, bytes) in &objects {
            bucket::create(&bucket, key, bytes.clone()).await.unwrap();
        }
        testing::turn_back(&bucket, &kms).await;
        if with_tenant {
            master.destroy(CELL.tenant);
        }

        // What keeps it from being converted, by a dry run and by one that would write.
        let blocked = async || {
            let before = stored(&bucket).await;
            let mut said = Vec::new();
            for dry_run in [true, false] {
                let options = Options { dry_run, ..Options::default() };
                let kms = async |_| Ok(CachingKms::new(master.clone()));
                let report = convert(&bucket, kms, options).await.unwrap();
                assert!(!report.done && report.converted.is_empty(), "{report:?}");
                assert!(stored(&bucket).await == before, "written, blocked");
                said.push(report.blocked.into_iter().map(|left| left.key).collect::<Vec<_>>());
            }
            assert_eq!(said[0], said[1], "a dry run says otherwise");
            said.remove(0)
        };
        let second = layout::head(fork(2));
        let kept = bucket::get(&bucket, &second).await.unwrap().unwrap().bytes.to_vec();
        bucket.delete(&second).await.unwrap();
        let mut lost: Vec<String> = match with_tenant {
            true => vec![layout::head(CELL)],
            false => {
                let lost = objects.iter().filter(|(generation, ..)| *generation == 2);
                lost.map(|(_, key, _)| key.clone()).collect()
            }
        };
        lost.sort();
        assert_eq!(blocked().await, lost);
        bucket::create(&bucket, &second, kept).await.unwrap();
        for key in [layout::segment(CELL, 9, 1), layout::IDENTITY.to_owned()] {
            let torn = [&FROM.current.to_le_bytes()[..], b"torn"].concat();
            bucket::create(&bucket, &key, torn).await.unwrap();
            assert_eq!(blocked().await, [key.as_str()]);
            bucket.delete(&key).await.unwrap();
        }
        // Whatever byte of whatever object is damaged, it converts all of the bucket or none.
        let whole = stored(&bucket).await;
        let (mut finished, mut stopped) = (0, BTreeSet::new());
        for (key, bytes) in &whole {
            for at in (0..bytes.len()).step_by(5).chain([bytes.len() - 1]) {
                let mut damaged = bytes.clone();
                damaged[at] ^= 1;
                bucket.put(key, damaged.into(), bucket::PutMode::Overwrite).await.unwrap();
                let before = stored(&bucket).await;
                let kms = async |_| Ok(CachingKms::new(master.clone()));
                if convert(&bucket, kms, Options::default()).await.is_ok_and(|report| report.done) {
                    finished += 1;
                } else {
                    assert!(stored(&bucket).await == before, "{key}, byte {at}: half converted");
                    stopped.insert(layout::kind(key).name());
                }
                for (key, bytes) in &whole {
                    let bytes = bytes.clone().into();
                    bucket.put(key, bytes, bucket::PutMode::Overwrite).await.unwrap();
                }
            }
        }
        let kinds =
            [layout::head(CELL), layout::segment(CELL, 1, 1), layout::checkpoint(CELL, 1, 1)];
        assert!(finished > 0 && kinds.iter().all(|key| stopped.contains(layout::kind(key).name())));

        let kms = async |_| Ok(CachingKms::new(master.clone()));
        let report = convert(&bucket, kms, Options::default()).await.unwrap();
        assert!(report.done, "{report:?}");
        for (generation, key, _) in &objects {
            let holds = HashMap::from([(id(*generation), dek(*generation as u8))]);
            let bytes = bucket::get(&bucket, key).await.unwrap().unwrap().bytes;
            match layout::kind(key) {
                Kind::Checkpoint { .. } => {
                    assert_eq!(checkpoint::decode_under(&bytes, &holds).unwrap(), state, "{key}");
                }
                _ => {
                    let footer = extent_frame::footer(&bytes, &holds).unwrap();
                    layout::decode_segment_footer(footer).unwrap();
                }
            }
        }
    }
}
